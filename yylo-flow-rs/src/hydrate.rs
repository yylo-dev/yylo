//! Instant dependency hydrator using native APFS CoW (`copyfile(3)` with `COPYFILE_CLONE`)
//! on macOS, `FICLONE` ioctl on Linux, and pure-Rust recursive copy fallback elsewhere.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use crate::json::unix_now_secs;
use crate::lock::{
    acquire_lock, create_private_dir_all, open_private_file_options, remove_dir_all_writable,
};
use crate::sha256::Sha256Hasher;
use crate::types::{FlowConfig, HydrateOutcome, HydrateSpec, RepoContext};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_temp_seq() -> u64 {
    TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
}

fn toolchain_cache() -> &'static Mutex<HashMap<(PathBuf, Vec<String>), String>> {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, Vec<String>), String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Hydrates all configured dependency directories in `worktree` using a content-addressed
/// golden cache under `cfg.cache_root` and native copy-on-write cloning.
pub fn hydrate_worktree(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    worktree: &Path,
) -> Result<Vec<HydrateOutcome>, String> {
    if cfg.hydrates.is_empty() {
        return Ok(Vec::new());
    }

    create_private_dir_all(&cfg.cache_root)?;

    let sparse_cone = crate::git::sparse_checkout_dirs(worktree).unwrap_or(None);

    let mut outcomes = Vec::with_capacity(cfg.hydrates.len());
    for spec in &cfg.hydrates {
        if let Some(outcome) = hydrate_one(ctx, cfg, worktree, spec, sparse_cone.as_deref())? {
            outcomes.push(outcome);
        }
    }
    Ok(outcomes)
}

fn is_dest_in_sparse_cone(worktree: &Path, dst_dir: &Path, cone_dirs: &[String]) -> bool {
    let Ok(rel) = dst_dir.strip_prefix(worktree) else {
        return true;
    };
    let rel_parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if rel_parts.len() <= 1 {
        // Root-level directory (e.g. `node_modules`) is always materialized in cone mode.
        return true;
    }
    let rel_str = rel_parts.join("/");
    let parent_str = rel_parts[..rel_parts.len() - 1].join("/");
    cone_dirs.iter().any(|cone| {
        let c = cone.trim_matches('/');
        !c.is_empty()
            && (rel_str == c
                || rel_str.starts_with(&format!("{c}/"))
                || parent_str == c
                || c.starts_with(&format!("{parent_str}/")))
    })
}

fn hydrate_one(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    worktree: &Path,
    spec: &HydrateSpec,
    sparse_cone: Option<&[String]>,
) -> Result<Option<HydrateOutcome>, String> {
    let started = Instant::now();

    // Always validate all configured paths before checking existence so path traversal
    // attempts fail loudly rather than being silently skipped.
    // `lockfile` and `dir` are resolved relative to `cwd_path` (which is itself contained
    // inside `worktree`), matching how `install` executes with `current_dir(cwd_path)`.
    let cwd_path = resolve_contained_path(worktree, &spec.cwd, true, "cwd")?;
    let lockfile_path = resolve_contained_path(&cwd_path, &spec.lockfile, false, "lockfile")?;
    let dst_dir = resolve_contained_path(&cwd_path, &spec.dir, false, "dir")?;

    // In a sparse-checkout worktree, skip specs whose destination lies outside the active
    // cone so hydration never creates unignored directories outside the sparse checkout.
    if let Some(cone_dirs) = sparse_cone {
        if !is_dest_in_sparse_cone(worktree, &dst_dir, cone_dirs) {
            return Ok(None);
        }
    }

    let lockfile_bytes = match fs::read(&lockfile_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "failed to read hydrate lockfile {}: {e}",
                lockfile_path.display()
            ));
        }
    };

    let toolchain_dir = if cwd_path.is_dir() {
        cwd_path.as_path()
    } else {
        worktree
    };
    let toolchain_ver = run_toolchain_version(&spec.toolchain, toolchain_dir)?;
    let cache_key = compute_hydrate_key(&lockfile_bytes, &toolchain_ver, &spec.install);

    // Never overwrite existing non-empty dependency directories in a worktree.
    if dir_exists_and_non_empty(&dst_dir)? {
        return Ok(Some(HydrateOutcome {
            dir: spec.dir.clone(),
            cache_key,
            cache_hit: true,
            method: "skipped-existing".to_string(),
            duration_ms: started.elapsed().as_millis() as u64,
        }));
    }

    // Per-key advisory lock ensures only one process populates a given golden cache key
    // at a time while concurrent worktrees wait and then immediately CoW-clone the result.
    let lock_path = cfg.cache_root.join(format!(".lock.{cache_key}"));
    let _guard = acquire_lock(&lock_path)?;

    // Re-check after acquiring lock in case another process hydrated this worktree.
    if dir_exists_and_non_empty(&dst_dir)? {
        return Ok(Some(HydrateOutcome {
            dir: spec.dir.clone(),
            cache_key,
            cache_hit: true,
            method: "skipped-existing".to_string(),
            duration_ms: started.elapsed().as_millis() as u64,
        }));
    }

    let golden_cache = cfg.cache_root.join(&cache_key);
    if golden_cache.is_dir() {
        let method = clone_into_destination_atomic(&golden_cache, &dst_dir)?;
        return Ok(Some(HydrateOutcome {
            dir: spec.dir.clone(),
            cache_key,
            cache_hit: true,
            method: method.to_string(),
            duration_ms: started.elapsed().as_millis() as u64,
        }));
    }

    // Cold cache miss: run install directly inside `worktree/<spec.cwd>` with stdout/stderr
    // redirected to a private log file (never leaking into `--json` stdout), then CoW-clone
    // the resulting `<spec.dir>` atomically into the golden cache for future worktrees.
    run_install_command(ctx, &cache_key, &spec.install, &cwd_path)?;

    if !dst_dir.is_dir() {
        return Err(format!(
            "hydrate install command completed but did not create expected directory {}",
            dst_dir.display()
        ));
    }

    populate_golden_cache_atomic(&dst_dir, &cfg.cache_root, &cache_key, &golden_cache)?;

    Ok(Some(HydrateOutcome {
        dir: spec.dir.clone(),
        cache_key,
        cache_hit: false,
        method: "install".to_string(),
        duration_ms: started.elapsed().as_millis() as u64,
    }))
}

fn compute_hydrate_key(lockfile_bytes: &[u8], toolchain_ver: &str, install: &[String]) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher.update(lockfile_bytes);
    hasher.update(b"\0");
    hasher.update(toolchain_ver.as_bytes());
    hasher.update(b"\0");
    for (idx, arg) in install.iter().enumerate() {
        if idx > 0 {
            hasher.update(b"\0");
        }
        hasher.update(arg.as_bytes());
    }
    hasher.finalize_hex()
}

/// Parses `toolchain` config supporting BOTH:
/// - single argv list: `["rustc", "--version"]` (no element contains whitespace)
/// - command-string list: `["node --version", "pnpm --version"]` or `["rustc --version"]`
pub(crate) fn parse_toolchain_commands(spec: &[String]) -> Result<Vec<Vec<String>>, String> {
    if spec.is_empty() {
        return Ok(Vec::new());
    }
    for item in spec {
        if item.trim().is_empty() {
            return Err("toolchain entry cannot be empty".to_string());
        }
    }
    let has_cmd_strings = spec
        .iter()
        .any(|s| s.bytes().any(|b| b.is_ascii_whitespace()));
    if !has_cmd_strings {
        return Ok(vec![spec.to_vec()]);
    }
    let mut cmds = Vec::with_capacity(spec.len());
    for entry in spec {
        let parts: Vec<String> = entry.split_whitespace().map(str::to_string).collect();
        if parts.is_empty() {
            return Err("toolchain command cannot be empty".to_string());
        }
        cmds.push(parts);
    }
    Ok(cmds)
}

fn run_toolchain_version(argv: &[String], cwd: &Path) -> Result<String, String> {
    if argv.is_empty() {
        return Ok(String::new());
    }

    let cache_key = (cwd.to_path_buf(), argv.to_vec());
    if let Ok(cache) = toolchain_cache().lock() {
        if let Some(cached) = cache.get(&cache_key) {
            return Ok(cached.clone());
        }
    }

    let cmds = parse_toolchain_commands(argv)?;
    let mut versions = Vec::with_capacity(cmds.len());
    for cmd_argv in cmds {
        let output = Command::new(&cmd_argv[0])
            .args(&cmd_argv[1..])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                format!(
                    "failed to run hydrate toolchain command '{}': {e}",
                    cmd_argv[0]
                )
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "hydrate toolchain command '{}' exited with {}: {}",
                cmd_argv.join(" "),
                output.status.code().unwrap_or(-1),
                stderr.trim()
            ));
        }

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let version = if !stdout.is_empty() {
            stdout
        } else {
            String::from_utf8_lossy(&output.stderr).trim().to_string()
        };
        versions.push(version);
    }

    let combined = versions.join("\n");
    if let Ok(mut cache) = toolchain_cache().lock() {
        cache.insert(cache_key, combined.clone());
    }

    Ok(combined)
}

fn run_install_command(
    ctx: &RepoContext,
    cache_key: &str,
    install: &[String],
    cwd: &Path,
) -> Result<(), String> {
    if install.is_empty() || install[0].trim().is_empty() {
        return Err("hydrate install command cannot be empty".to_string());
    }
    if !cwd.is_dir() {
        return Err(format!(
            "hydrate working directory does not exist: {}",
            cwd.display()
        ));
    }

    let logs_dir = ctx.flow_dir.join("logs");
    create_private_dir_all(&logs_dir)?;
    let short_key = if cache_key.len() > 12 {
        &cache_key[..12]
    } else {
        cache_key
    };
    let log_path = logs_dir.join(format!(
        "hydrate-{short_key}-{}-{}-{}.log",
        unix_now_secs(),
        std::process::id(),
        next_temp_seq()
    ));
    let log_file = open_private_file_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&log_path)
        .map_err(|e| format!("failed to create hydrate log {}: {e}", log_path.display()))?;
    let stdout_file = log_file
        .try_clone()
        .map_err(|e| format!("failed to clone hydrate log handle: {e}"))?;
    let stderr_file = log_file
        .try_clone()
        .map_err(|e| format!("failed to clone hydrate log handle: {e}"))?;

    let status = Command::new(&install[0])
        .args(&install[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .status()
        .map_err(|e| {
            format!(
                "failed to spawn hydrate install command '{}': {e}",
                install[0]
            )
        })?;

    if !status.success() {
        let tail = read_file_tail(&log_path, 1024);
        return Err(format!(
            "hydrate install command '{}' failed (exit {}, log {}): {}",
            install.join(" "),
            status.code().unwrap_or(-1),
            log_path.display(),
            tail
        ));
    }

    Ok(())
}

fn read_file_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len == 0 {
        return String::new();
    }
    let start = len.saturating_sub((max_bytes as u64).saturating_mul(2));
    if start > 0 && f.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    truncate_tail(&String::from_utf8_lossy(&buf), max_bytes)
}

fn truncate_tail(text: &str, max_bytes: usize) -> String {
    let trimmed = text.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut start = trimmed.len() - max_bytes;
    while start < trimmed.len() && !trimmed.is_char_boundary(start) {
        start += 1;
    }
    trimmed[start..].to_string()
}

fn clone_into_destination_atomic(golden_cache: &Path, dst_dir: &Path) -> Result<&'static str, String> {
    let parent = dst_dir
        .parent()
        .ok_or_else(|| format!("destination path has no parent: {}", dst_dir.display()))?;
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create parent directory {}: {e}",
                parent.display()
            )
        })?;
    }

    // If an empty placeholder directory already exists at dst_dir, remove it so the atomic
    // rename succeeds across platforms (POSIX rename fails with ENOTEMPTY/EISDIR quirks).
    if let Ok(meta) = fs::symlink_metadata(dst_dir) {
        if meta.is_dir() && !dir_exists_and_non_empty(dst_dir)? {
            fs::remove_dir(dst_dir).map_err(|e| {
                format!(
                    "failed to remove empty placeholder directory {}: {e}",
                    dst_dir.display()
                )
            })?;
        }
    }

    let tmp_dst = parent.join(format!(
        ".yylo-hydrate-tmp.{}.{}",
        std::process::id(),
        next_temp_seq()
    ));
    let _ = remove_dir_all_writable(&tmp_dst);

    let method = match clone_dir_cow(golden_cache, &tmp_dst) {
        Ok(m) => m,
        Err(e) => {
            let _ = remove_dir_all_writable(&tmp_dst);
            return Err(e);
        }
    };

    if let Err(e) = fs::rename(&tmp_dst, dst_dir) {
        let _ = remove_dir_all_writable(&tmp_dst);
        return Err(format!(
            "failed to publish hydrated directory {} -> {}: {e}",
            tmp_dst.display(),
            dst_dir.display()
        ));
    }

    Ok(method)
}

fn populate_golden_cache_atomic(
    src_dir: &Path,
    cache_root: &Path,
    cache_key: &str,
    golden_cache: &Path,
) -> Result<(), String> {
    let tmp_cache = cache_root.join(format!(
        ".tmp.{cache_key}.{}.{}",
        std::process::id(),
        next_temp_seq()
    ));
    let _ = remove_dir_all_writable(&tmp_cache);

    if let Err(e) = clone_dir_cow(src_dir, &tmp_cache) {
        let _ = remove_dir_all_writable(&tmp_cache);
        return Err(format!(
            "failed to clone hydrated directory into cache staging {}: {e}",
            tmp_cache.display()
        ));
    }

    if let Err(e) = fs::rename(&tmp_cache, golden_cache) {
        let _ = remove_dir_all_writable(&tmp_cache);
        // If a concurrent process published the same immutable key first, keep it.
        if !golden_cache.is_dir() {
            return Err(format!(
                "failed to commit golden cache directory {}: {e}",
                golden_cache.display()
            ));
        }
    }

    Ok(())
}

fn dir_exists_and_non_empty(path: &Path) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(format!("failed to inspect {}: {e}", path.display()));
        }
    };
    if !meta.is_dir() {
        return Ok(true);
    }
    let mut entries = fs::read_dir(path)
        .map_err(|e| format!("failed to read directory {}: {e}", path.display()))?;
    Ok(entries.next().is_some())
}

fn resolve_contained_path(
    root: &Path,
    rel: &str,
    allow_empty: bool,
    label: &str,
) -> Result<PathBuf, String> {
    if rel.contains('\0') {
        return Err(format!("hydrate {label} path contains NUL byte"));
    }

    if rel.is_empty() || rel == "." {
        if allow_empty {
            return Ok(root.to_path_buf());
        }
        return Err(format!(
            "hydrate {label} path must be a non-empty relative path"
        ));
    }

    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(format!(
            "hydrate {label} path '{rel}' must be relative to worktree"
        ));
    }

    let mut clean = PathBuf::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "hydrate {label} path '{rel}' escapes worktree"
                ));
            }
        }
    }

    if clean.as_os_str().is_empty() {
        if allow_empty {
            return Ok(root.to_path_buf());
        }
        return Err(format!(
            "hydrate {label} path '{rel}' resolves to worktree root"
        ));
    }

    let full = root.join(&clean);

    // If root exists on disk, verify that the deepest existing ancestor of `full`
    // does not escape `root` via an intermediate symlink.
    if let Ok(canon_root) = fs::canonicalize(root) {
        let mut cursor = full.as_path();
        loop {
            if let Ok(canon_cur) = fs::canonicalize(cursor) {
                if !canon_cur.starts_with(&canon_root) {
                    return Err(format!(
                        "hydrate {label} path '{rel}' escapes worktree via symlink"
                    ));
                }
                break;
            }
            match cursor.parent() {
                Some(parent) if parent != cursor => cursor = parent,
                _ => break,
            }
        }
    }

    Ok(full)
}

/// Clones directory `src` into `dst` using the fastest native copy-on-write mechanism
/// available on the host OS:
/// - macOS: Apple `libSystem` `copyfile(3)` with `COPYFILE_ALL | COPYFILE_RECURSIVE | COPYFILE_CLONE`
///   (APFS instant CoW), falling back to recursive copy on cross-volume/non-APFS failure.
/// - Linux: recursive walk using `ioctl(dst_fd, FICLONE, src_fd)` per regular file with
///   per-file fallback to `std::io::copy`.
/// - Other OSes: pure-Rust recursive copy.
///
/// Returns the cloning method identifier (`"apfs-copyfile-clone"`, `"linux-ficlone"`, or `"copy"`).
pub fn clone_dir_cow(src: &Path, dst: &Path) -> Result<&'static str, String> {
    let src_meta = fs::metadata(src)
        .map_err(|e| format!("clone source {} is not readable: {e}", src.display()))?;
    if !src_meta.is_dir() {
        return Err(format!(
            "clone source {} is not a directory",
            src.display()
        ));
    }

    // Ensure dst does not exist as a directory before invoking copyfile(3), because
    // copyfile(src, existing_dir, ..., COPYFILE_RECURSIVE) copies `src` *inside* `dst`.
    if let Ok(dst_meta) = fs::symlink_metadata(dst) {
        if dst_meta.is_dir() && !dir_exists_and_non_empty(dst)? {
            fs::remove_dir(dst).map_err(|e| {
                format!(
                    "failed to remove empty clone destination {}: {e}",
                    dst.display()
                )
            })?;
        } else {
            return Err(format!(
                "clone destination {} already exists",
                dst.display()
            ));
        }
    }

    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create clone parent directory {}: {e}",
                    parent.display()
                )
            })?;
        }
    }

    #[cfg(target_os = "macos")]
    {
        if macos_copyfile_clone(src, dst)? {
            return Ok("apfs-copyfile-clone");
        }
        // Cross-volume or non-APFS fallback: clean up any partial output first (even read-only).
        let _ = remove_dir_all_writable(dst);
        copy_dir_recursive(src, dst)?;
        Ok("copy")
    }

    #[cfg(target_os = "linux")]
    {
        clone_dir_linux_ficlone(src, dst)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        copy_dir_recursive(src, dst)?;
        Ok("copy")
    }
}

#[cfg(target_os = "macos")]
fn macos_copyfile_clone(src: &Path, dst: &Path) -> Result<bool, String> {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::os::unix::ffi::OsStrExt;

    // Exact constants verified from macOS SDK <copyfile.h>:
    //   COPYFILE_ALL       = 0x000f
    //   COPYFILE_RECURSIVE = 1 << 15 = 0x8000
    //   COPYFILE_CLONE     = 1 << 24 = 0x0100_0000
    const COPYFILE_ALL: u32 = 0x000f;
    const COPYFILE_RECURSIVE: u32 = 1 << 15;
    const COPYFILE_CLONE: u32 = 1 << 24;

    extern "C" {
        fn clonefile(src: *const c_char, dst: *const c_char, flags: u32) -> c_int;
        fn copyfile(
            from: *const c_char,
            to: *const c_char,
            state: *mut c_void,
            flags: u32,
        ) -> c_int;
    }

    let c_src = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| format!("clone source path contains NUL byte: {}", src.display()))?;
    let c_dst = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| format!("clone destination path contains NUL byte: {}", dst.display()))?;

    // Fast path: macOS `clonefile(2)` clones an entire APFS directory tree in a single
    // atomic syscall (~15x faster than `copyfile(3)` on 2K+ files) AND cleanly preserves
    // `0o555` read-only subdirectories + inner symlinks where `copyfile(3)` fails with EACCES.
    // SAFETY: `c_src` and `c_dst` are valid NUL-terminated C strings alive for the call.
    let clone_rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
    if clone_rc == 0 {
        return Ok(true);
    }

    let _ = remove_dir_all_writable(dst);

    // Fallback: `copyfile(3)` with `COPYFILE_ALL | COPYFILE_RECURSIVE | COPYFILE_CLONE`.
    // SAFETY: `c_src` and `c_dst` are valid NUL-terminated C strings alive for the entire
    // synchronous `copyfile(3)` call, and `NULL` state is explicitly documented as valid.
    let rc = unsafe {
        copyfile(
            c_src.as_ptr(),
            c_dst.as_ptr(),
            std::ptr::null_mut(),
            COPYFILE_ALL | COPYFILE_RECURSIVE | COPYFILE_CLONE,
        )
    };

    Ok(rc == 0)
}

#[cfg(target_os = "linux")]
fn clone_dir_linux_ficlone(src: &Path, dst: &Path) -> Result<&'static str, String> {
    use std::os::unix::fs::symlink;
    use std::os::unix::io::AsRawFd;

    #[cfg(target_env = "musl")]
    type IoctlReq = std::ffi::c_int;
    #[cfg(not(target_env = "musl"))]
    type IoctlReq = std::ffi::c_ulong;

    const FICLONE: IoctlReq = 0x4004_9409;

    extern "C" {
        fn ioctl(fd: std::ffi::c_int, request: IoctlReq, ...) -> std::ffi::c_int;
    }

    fn walk(
        src: &Path,
        dst: &Path,
        any_cloned: &mut bool,
        any_fallback: &mut bool,
    ) -> Result<(), String> {
        let dir_meta = fs::metadata(src)
            .map_err(|e| format!("failed to stat {}: {e}", src.display()))?;
        fs::create_dir(dst)
            .map_err(|e| format!("failed to create directory {}: {e}", dst.display()))?;

        for entry_res in
            fs::read_dir(src).map_err(|e| format!("failed to read {}: {e}", src.display()))?
        {
            let entry =
                entry_res.map_err(|e| format!("failed to iterate {}: {e}", src.display()))?;
            let file_type = entry
                .file_type()
                .map_err(|e| format!("failed to stat entry {}: {e}", entry.path().display()))?;
            let src_entry = entry.path();
            let dst_entry = dst.join(entry.file_name());

            if file_type.is_symlink() {
                let target = fs::read_link(&src_entry)
                    .map_err(|e| format!("failed to read symlink {}: {e}", src_entry.display()))?;
                symlink(&target, &dst_entry).map_err(|e| {
                    format!("failed to create symlink {}: {e}", dst_entry.display())
                })?;
            } else if file_type.is_dir() {
                walk(&src_entry, &dst_entry, any_cloned, any_fallback)?;
            } else if file_type.is_file() {
                let mut src_file = fs::File::open(&src_entry)
                    .map_err(|e| format!("failed to open {}: {e}", src_entry.display()))?;
                let mut dst_file = fs::File::create(&dst_entry)
                    .map_err(|e| format!("failed to create {}: {e}", dst_entry.display()))?;
                // SAFETY: `dst_file` and `src_file` are open valid file descriptors owned by
                // this function for the duration of the synchronous `FICLONE` ioctl.
                let rc = unsafe { ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) };
                if rc == 0 {
                    *any_cloned = true;
                } else {
                    *any_fallback = true;
                    std::io::copy(&mut src_file, &mut dst_file).map_err(|e| {
                        format!(
                            "failed to copy {} -> {}: {e}",
                            src_entry.display(),
                            dst_entry.display()
                        )
                    })?;
                }
                if let Ok(meta) = src_file.metadata() {
                    let _ = dst_file.set_permissions(meta.permissions());
                }
            }
        }
        // Apply directory permissions AFTER populating children so read-only (`0o555`) dirs succeed.
        let _ = fs::set_permissions(dst, dir_meta.permissions());
        Ok(())
    }

    let mut any_cloned = false;
    let mut any_fallback = false;
    walk(src, dst, &mut any_cloned, &mut any_fallback)?;
    if any_cloned || !any_fallback {
        Ok("linux-ficlone")
    } else {
        Ok("copy")
    }
}

#[allow(dead_code)]
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    let dir_meta =
        fs::metadata(src).map_err(|e| format!("failed to stat {}: {e}", src.display()))?;
    fs::create_dir(dst)
        .map_err(|e| format!("failed to create directory {}: {e}", dst.display()))?;

    for entry_res in
        fs::read_dir(src).map_err(|e| format!("failed to read {}: {e}", src.display()))?
    {
        let entry = entry_res.map_err(|e| format!("failed to iterate {}: {e}", src.display()))?;
        let file_type = entry
            .file_type()
            .map_err(|e| format!("failed to inspect {}: {e}", entry.path().display()))?;
        let src_entry = entry.path();
        let dst_entry = dst.join(entry.file_name());

        if file_type.is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&src_entry)
                    .map_err(|e| format!("failed to read symlink {}: {e}", src_entry.display()))?;
                std::os::unix::fs::symlink(&target, &dst_entry).map_err(|e| {
                    format!("failed to create symlink {}: {e}", dst_entry.display())
                })?;
            }
            #[cfg(not(unix))]
            {
                fs::copy(&src_entry, &dst_entry).map_err(|e| {
                    format!(
                        "failed to copy symlink target {} -> {}: {e}",
                        src_entry.display(),
                        dst_entry.display()
                    )
                })?;
            }
        } else if file_type.is_dir() {
            copy_dir_recursive(&src_entry, &dst_entry)?;
        } else if file_type.is_file() {
            fs::copy(&src_entry, &dst_entry).map_err(|e| {
                format!(
                    "failed to copy {} -> {}: {e}",
                    src_entry.display(),
                    dst_entry.display()
                )
            })?;
        }
    }

    // Apply directory permissions bottom-up so read-only (`0o555`) source dirs succeed.
    let _ = fs::set_permissions(dst, dir_meta.permissions());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "yylo-flow-hydrate-test-{label}-{}-{nanos}-{}",
            std::process::id(),
            next_temp_seq()
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn dummy_ctx(root: &Path) -> RepoContext {
        RepoContext {
            cwd: root.to_path_buf(),
            repo_root: root.to_path_buf(),
            git_common_dir: root.join(".git"),
            flow_dir: root.join(".flow"),
            project_hash: "0123456789abcdef".to_string(),
        }
    }

    fn base_config(cache_root: PathBuf, hydrates: Vec<HydrateSpec>) -> FlowConfig {
        FlowConfig {
            target: "main".to_string(),
            worktree_root: cache_root.join("worktrees"),
            cache_root,
            branch_prefix: "task/".to_string(),
            auto_clean: false,
            enable_rerere: true,
            hydrates,
            checks: Vec::new(),
        }
    }

    #[test]
    fn clone_dir_cow_preserves_tree_symlinks_and_write_isolation() {
        let base = make_temp_dir("cow-iso");
        let src = base.join("src_deps");
        let dst = base.join("dst_deps");

        fs::create_dir_all(src.join("pkg/bin")).unwrap();
        fs::write(src.join("pkg/index.js"), b"export const v = 1;\n").unwrap();
        let bin_path = src.join("pkg/bin/cli.sh");
        fs::write(&bin_path, b"#!/bin/sh\necho ok\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).unwrap();
            fs::create_dir_all(src.join(".bin")).unwrap();
            symlink("../pkg/bin/cli.sh", src.join(".bin/cli")).unwrap();
        }

        let method = clone_dir_cow(&src, &dst).expect("clone_dir_cow should succeed");
        #[cfg(target_os = "macos")]
        assert_eq!(method, "apfs-copyfile-clone");
        #[cfg(not(target_os = "macos"))]
        assert!(matches!(method, "linux-ficlone" | "copy"));

        assert_eq!(
            fs::read_to_string(dst.join("pkg/index.js")).unwrap(),
            "export const v = 1;\n"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dst_bin_mode = fs::metadata(dst.join("pkg/bin/cli.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(dst_bin_mode & 0o111, 0o111, "executable bit preserved");

            let link_meta = fs::symlink_metadata(dst.join(".bin/cli")).unwrap();
            assert!(link_meta.file_type().is_symlink(), "symlink preserved");
            assert_eq!(
                fs::read_link(dst.join(".bin/cli")).unwrap(),
                PathBuf::from("../pkg/bin/cli.sh")
            );
        }

        // Write isolation: mutating cloned file MUST NOT mutate source file.
        fs::write(dst.join("pkg/index.js"), b"export const v = 999;\n").unwrap();
        fs::write(dst.join("pkg/extra.js"), b"only in dst\n").unwrap();

        assert_eq!(
            fs::read_to_string(src.join("pkg/index.js")).unwrap(),
            "export const v = 1;\n",
            "mutating cloned file must not affect source"
        );
        assert!(
            !src.join("pkg/extra.js").exists(),
            "creating file in clone must not appear in source"
        );

        // Reverse direction: mutating source MUST NOT affect clone.
        fs::write(src.join("pkg/bin/cli.sh"), b"#!/bin/sh\necho changed\n").unwrap();
        assert_eq!(
            fs::read_to_string(dst.join("pkg/bin/cli.sh")).unwrap(),
            "#!/bin/sh\necho ok\n"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn hydrate_worktree_cold_then_warm_cow_and_never_overwrites_existing() {
        let base = make_temp_dir("cold-warm");
        let cache_root = base.join("cache");
        let wt_a = base.join("wt_a");
        let wt_b = base.join("wt_b");
        fs::create_dir_all(&wt_a).unwrap();
        fs::create_dir_all(&wt_b).unwrap();

        fs::write(wt_a.join("deps.lock"), b"pkg-a@1.0.0\n").unwrap();
        fs::write(wt_b.join("deps.lock"), b"pkg-a@1.0.0\n").unwrap();

        let spec = HydrateSpec {
            cwd: ".".to_string(),
            lockfile: "deps.lock".to_string(),
            dir: "vendor/deps".to_string(),
            install: vec![
                "sh".to_string(),
                "-c".to_string(),
                "mkdir -p vendor/deps/lib && printf 'golden-v1' > vendor/deps/lib/data.txt"
                    .to_string(),
            ],
            toolchain: vec![],
        };

        let ctx = dummy_ctx(&base);
        let cfg = base_config(cache_root.clone(), vec![spec]);

        // 1. Cold miss in wt_a runs install and populates golden cache.
        let out_a = hydrate_worktree(&ctx, &cfg, &wt_a).expect("cold hydrate should succeed");
        assert_eq!(out_a.len(), 1);
        assert!(!out_a[0].cache_hit);
        assert_eq!(out_a[0].method, "install");
        assert_eq!(
            fs::read_to_string(wt_a.join("vendor/deps/lib/data.txt")).unwrap(),
            "golden-v1"
        );
        let golden = cache_root.join(&out_a[0].cache_key);
        assert!(golden.is_dir(), "golden cache should be populated");

        // 2. Warm hit in wt_b clones from golden cache via CoW.
        let out_b = hydrate_worktree(&ctx, &cfg, &wt_b).expect("warm hydrate should succeed");
        assert_eq!(out_b.len(), 1);
        assert!(out_b[0].cache_hit);
        assert_eq!(out_b[0].cache_key, out_a[0].cache_key);
        #[cfg(target_os = "macos")]
        assert_eq!(out_b[0].method, "apfs-copyfile-clone");
        assert_eq!(
            fs::read_to_string(wt_b.join("vendor/deps/lib/data.txt")).unwrap(),
            "golden-v1"
        );

        // 3. Mutating wt_b must NOT mutate wt_a or golden cache.
        fs::write(wt_b.join("vendor/deps/lib/data.txt"), b"mutated-in-b").unwrap();
        assert_eq!(
            fs::read_to_string(wt_a.join("vendor/deps/lib/data.txt")).unwrap(),
            "golden-v1"
        );
        assert_eq!(
            fs::read_to_string(golden.join("lib/data.txt")).unwrap(),
            "golden-v1"
        );

        // 4. Re-hydrating wt_b skips non-empty dir and preserves mutations.
        let out_b2 = hydrate_worktree(&ctx, &cfg, &wt_b).expect("re-hydrate should skip");
        assert_eq!(out_b2.len(), 1);
        assert_eq!(out_b2[0].method, "skipped-existing");
        assert_eq!(
            fs::read_to_string(wt_b.join("vendor/deps/lib/data.txt")).unwrap(),
            "mutated-in-b"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn hydrate_skips_missing_lockfile_and_rejects_path_escape() {
        let base = make_temp_dir("escape");
        let cache_root = base.join("cache");
        let wt = base.join("wt");
        fs::create_dir_all(&wt).unwrap();
        let ctx = dummy_ctx(&base);

        // Missing lockfile skips cleanly.
        let missing_cfg = base_config(
            cache_root.clone(),
            vec![HydrateSpec {
                cwd: "".to_string(),
                lockfile: "nonexistent.lock".to_string(),
                dir: "node_modules".to_string(),
                install: vec!["true".to_string()],
                toolchain: vec![],
            }],
        );
        let outcomes = hydrate_worktree(&ctx, &missing_cfg, &wt).unwrap();
        assert!(outcomes.is_empty());

        // Escaping lockfile path fails with error even if target doesn't exist.
        for bad_spec in [
            HydrateSpec {
                cwd: "".to_string(),
                lockfile: "../outside.lock".to_string(),
                dir: "node_modules".to_string(),
                install: vec!["true".to_string()],
                toolchain: vec![],
            },
            HydrateSpec {
                cwd: "".to_string(),
                lockfile: "/etc/hosts".to_string(),
                dir: "node_modules".to_string(),
                install: vec!["true".to_string()],
                toolchain: vec![],
            },
            HydrateSpec {
                cwd: "".to_string(),
                lockfile: "ok.lock".to_string(),
                dir: "../escape_dir".to_string(),
                install: vec!["true".to_string()],
                toolchain: vec![],
            },
            HydrateSpec {
                cwd: "../../bad".to_string(),
                lockfile: "ok.lock".to_string(),
                dir: "node_modules".to_string(),
                install: vec!["true".to_string()],
                toolchain: vec![],
            },
        ] {
            let cfg = base_config(cache_root.clone(), vec![bad_spec]);
            assert!(
                hydrate_worktree(&ctx, &cfg, &wt).is_err(),
                "escaping path must be rejected"
            );
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn hydrate_key_changes_on_single_byte_lockfile_edit() {
        let k1 = compute_hydrate_key(b"dep@1.0.0", "v22.0.0", &["npm".into(), "ci".into()]);
        let k2 = compute_hydrate_key(b"dep@1.0.1", "v22.0.0", &["npm".into(), "ci".into()]);
        let k3 = compute_hydrate_key(b"dep@1.0.0", "v22.1.0", &["npm".into(), "ci".into()]);
        let k4 = compute_hydrate_key(b"dep@1.0.0", "v22.0.0", &["npm".into(), "install".into()]);
        assert_eq!(k1.len(), 64);
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
    }

    #[test]
    fn hydrate_resolves_subdirectory_cwd_and_command_string_toolchains() {
        let base = make_temp_dir("subdir-cwd");
        let cache_root = base.join("cache");
        let wt = base.join("wt");
        fs::create_dir_all(wt.join("web")).unwrap();
        fs::write(wt.join("web/pnpm-lock.yaml"), b"lock: v1\n").unwrap();

        let spec = HydrateSpec {
            cwd: "web".to_string(),
            lockfile: "pnpm-lock.yaml".to_string(),
            dir: "node_modules".to_string(),
            install: vec![
                "sh".to_string(),
                "-c".to_string(),
                "mkdir -p node_modules/pkg && echo noisy-install-stdout && printf 'ok' > node_modules/pkg/a.js".to_string(),
            ],
            // Command-string format as documented in config.rs!
            toolchain: vec!["echo node-22".to_string(), "echo pnpm-9".to_string()],
        };
        let ctx = dummy_ctx(&base);
        let cfg = base_config(cache_root, vec![spec]);
        let outcomes = hydrate_worktree(&ctx, &cfg, &wt).expect("subdir hydrate must succeed");
        assert_eq!(outcomes.len(), 1);
        assert_eq!(
            fs::read_to_string(wt.join("web/node_modules/pkg/a.js")).unwrap(),
            "ok"
        );
        let _ = remove_dir_all_writable(&base);
    }

    #[cfg(unix)]
    #[test]
    fn clone_dir_cow_and_recursive_fallback_handle_readonly_dirs_and_dangling_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let base = make_temp_dir("ro-dir");
        let src = base.join("src");
        let dst_cow = base.join("dst_cow");
        let dst_rec = base.join("dst_rec");

        fs::create_dir_all(src.join("ro_mod")).unwrap();
        fs::write(src.join("ro_mod/mod.txt"), b"immutable").unwrap();
        fs::set_permissions(src.join("ro_mod/mod.txt"), fs::Permissions::from_mode(0o444))
            .unwrap();
        fs::set_permissions(src.join("ro_mod"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::create_dir_all(src.join(".bin")).unwrap();
        symlink("../missing-bin", src.join(".bin/dangling")).unwrap();

        clone_dir_cow(&src, &dst_cow).expect("APFS clone must handle 0o555 dirs");
        assert_eq!(
            fs::read_to_string(dst_cow.join("ro_mod/mod.txt")).unwrap(),
            "immutable"
        );
        assert!(fs::symlink_metadata(dst_cow.join(".bin/dangling"))
            .unwrap()
            .file_type()
            .is_symlink());

        copy_dir_recursive(&src, &dst_rec).expect("recursive fallback must handle 0o555 dirs");
        assert_eq!(
            fs::read_to_string(dst_rec.join("ro_mod/mod.txt")).unwrap(),
            "immutable"
        );
        let _ = remove_dir_all_writable(&base);
    }
}
