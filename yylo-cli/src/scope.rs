use std::env;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::git::fnv1a_hex;
use crate::types::{Harness, ProjectContext, ScopePointer};

/// Environment variables checked in strict priority order to identify the active terminal scope.
const SCOPE_ENV_KEYS: &[&str] = &[
    "YYLO_SCOPE",
    "TMUX_PANE",
    "WEZTERM_PANE",
    "KITTY_WINDOW_ID",
    "TERM_SESSION_ID",
    "WT_SESSION",
    "ZELLIJ_PANE_ID",
    "SSH_TTY",
];

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns the current Unix timestamp in whole seconds.
pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Resolves the active session scope key and its source identifier using environment
/// variables or a direct POSIX `getppid(2)` syscall (zero `ps` subprocesses).
pub fn resolve_scope_key() -> (String, String) {
    resolve_scope_key_from(|k| env::var(k).ok(), current_parent_pid)
}

fn resolve_scope_key_from<F, P>(lookup: F, ppid_fn: P) -> (String, String)
where
    F: Fn(&str) -> Option<String>,
    P: Fn() -> i32,
{
    for &key in SCOPE_ENV_KEYS {
        if let Some(val) = lookup(key) {
            if !val.trim().is_empty() {
                let hash = fnv1a_hex(&format!("{key}={val}"));
                return (format!("s_{hash}"), key.to_string());
            }
        }
    }
    let ppid = ppid_fn();
    (format!("ppid_{ppid}"), "ppid".to_string())
}

#[cfg(unix)]
fn current_parent_pid() -> i32 {
    extern "C" {
        fn getppid() -> i32;
    }
    // SAFETY: POSIX `getppid(2)` takes no pointers, has no preconditions, is thread-safe,
    // and infallibly returns the calling process's parent PID as `pid_t` (`i32` on Unix).
    unsafe { getppid() }
}

#[cfg(not(unix))]
fn current_parent_pid() -> i32 {
    std::process::id() as i32
}

/// Returns the pointer file path for a scope key: `<state_dir>/scopes/<scope_key>`.
pub fn scope_file_path(ctx: &ProjectContext, scope_key: &str) -> PathBuf {
    ctx.state_dir.join("scopes").join(scope_key)
}

/// Validates and normalizes a named session ref (stripping an optional single leading `@`).
///
/// Rules:
/// - Length 1..=64 bytes after stripping optional leading `@`
/// - Every byte must match `[A-Za-z0-9._-]`
/// - Rejects `.`, `..`, embedded `..`, leading `.` or `-`, trailing `.`, `.lock` suffix,
///   path separators, NUL, and control characters (strictly compatible with `git check-ref-format`)
pub fn validate_ref_name(name: &str) -> Result<String, String> {
    let stripped = name.strip_prefix('@').unwrap_or(name);

    if stripped.is_empty() {
        return Err("ref name cannot be empty".to_string());
    }
    if stripped.len() > 64 {
        return Err(format!(
            "ref name exceeds maximum length of 64 characters: {}",
            stripped.len()
        ));
    }
    if stripped == "." || stripped == ".." || stripped.contains("..") {
        return Err(format!("invalid ref name: {name:?}"));
    }
    if stripped.starts_with('.') || stripped.starts_with('-') {
        return Err(format!(
            "ref name cannot start with '.' or '-': {name:?}"
        ));
    }
    if stripped.ends_with('.') || stripped.to_ascii_lowercase().ends_with(".lock") {
        return Err(format!(
            "ref name cannot end with '.' or '.lock': {name:?}"
        ));
    }
    if !stripped
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
    {
        return Err(format!(
            "ref name contains invalid characters (allowed: [A-Za-z0-9._-]): {name:?}"
        ));
    }

    Ok(stripped.to_string())
}

/// Returns the pointer file path for a validated ref name: `<state_dir>/refs/<ref_name>`.
pub fn ref_file_path(ctx: &ProjectContext, ref_name: &str) -> Result<PathBuf, String> {
    let validated = validate_ref_name(ref_name)?;
    Ok(ctx.state_dir.join("refs").join(validated))
}

/// Creates a directory (and any missing parents) with owner-only `0o700` permissions on Unix
/// at creation time (zero TOCTOU window).
pub(crate) fn create_private_dir_all(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// Allocates a 2-level hex-sharded JSONL path for `session_id` and creates its parent directory.
///
/// Path layout: `<state_dir>/s/<aa>/<bb>/<session_id>.jsonl`, where `aa`/`bb` are the first
/// two hex bytes of `fnv1a_hex(session_id)`.
pub fn allocate_sharded_session_path(
    ctx: &ProjectContext,
    session_id: &str,
) -> Result<PathBuf, String> {
    validate_session_id(session_id)?;

    let hash = fnv1a_hex(session_id);
    let aa = &hash[0..2];
    let bb = &hash[2..4];

    let shard_dir = ctx.state_dir.join("s").join(aa).join(bb);
    create_private_dir_all(&shard_dir).map_err(|e| {
        format!(
            "failed to create session shard directory {}: {e}",
            shard_dir.display()
        )
    })?;

    Ok(shard_dir.join(format!("{session_id}.jsonl")))
}

fn validate_session_id(session_id: &str) -> Result<(), String> {
    if session_id.is_empty() {
        return Err("session_id cannot be empty".to_string());
    }
    if session_id == "."
        || session_id == ".."
        || session_id.contains("..")
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains('\0')
        || session_id.contains('\n')
        || session_id.contains('\r')
    {
        return Err(format!(
            "session_id contains forbidden path or control characters: {session_id:?}"
        ));
    }

    let mut comps = Path::new(session_id).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(format!(
            "session_id must be a single path component: {session_id:?}"
        )),
    }
}

/// Reads a compact `key=value` pointer file. Returns `Ok(None)` if the file does not exist.
/// Unknown keys are ignored for forward compatibility.
pub fn read_pointer(path: &Path) -> Result<Option<ScopePointer>, String> {
    let raw = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("failed to read pointer {}: {e}", path.display())),
    };

    let mut harness: Option<Harness> = None;
    let mut session_id: Option<String> = None;
    let mut session_path = String::new();
    let mut model: Option<String> = None;
    let mut thinking: Option<String> = None;
    let mut live = false;
    let mut pi_ui = false;
    let mut updated_at: u64 = 0;
    let mut ref_name: Option<String> = None;

    for raw_line in raw.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };

        match key {
            "harness" => {
                harness = Some(
                    Harness::parse(val)
                        .ok_or_else(|| format!("unknown harness value {val:?} in {}", path.display()))?,
                );
            }
            "session_id" => {
                if !val.is_empty() {
                    session_id = Some(val.to_string());
                }
            }
            "session_path" => {
                session_path = val.to_string();
            }
            "model" => {
                model = if val.is_empty() {
                    None
                } else {
                    Some(val.to_string())
                };
            }
            "thinking" => {
                thinking = if val.is_empty() {
                    None
                } else {
                    Some(val.to_string())
                };
            }
            "live" => {
                live = parse_bool(val)
                    .ok_or_else(|| format!("invalid bool for live {val:?} in {}", path.display()))?;
            }
            "pi_ui" => {
                pi_ui = parse_bool(val)
                    .ok_or_else(|| format!("invalid bool for pi_ui {val:?} in {}", path.display()))?;
            }
            "updated_at" => {
                updated_at = val.parse::<u64>().map_err(|e| {
                    format!("invalid updated_at {val:?} in {}: {e}", path.display())
                })?;
            }
            "ref_name" => {
                ref_name = if val.is_empty() {
                    None
                } else {
                    Some(val.to_string())
                };
            }
            _ => {
                // Ignore unknown keys for forward compatibility.
            }
        }
    }

    let harness = harness
        .ok_or_else(|| format!("missing required key 'harness' in {}", path.display()))?;
    let session_id = session_id
        .ok_or_else(|| format!("missing required key 'session_id' in {}", path.display()))?;

    Ok(Some(ScopePointer {
        harness,
        session_id,
        session_path,
        model,
        thinking,
        live,
        pi_ui,
        updated_at,
        ref_name,
    }))
}

fn parse_bool(val: &str) -> Option<bool> {
    match val {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

fn sanitize_single_line(value: &str) -> String {
    value
        .chars()
        .filter(|&c| c != '\n' && c != '\r' && c != '\0')
        .collect()
}

fn serialize_pointer(ptr: &ScopePointer) -> String {
    let mut out = String::with_capacity(200);
    out.push_str("harness=");
    out.push_str(ptr.harness.as_str());
    out.push('\n');

    out.push_str("session_id=");
    out.push_str(&sanitize_single_line(&ptr.session_id));
    out.push('\n');

    out.push_str("session_path=");
    out.push_str(&sanitize_single_line(&ptr.session_path));
    out.push('\n');

    if let Some(ref model) = ptr.model {
        let clean = sanitize_single_line(model);
        if !clean.is_empty() {
            out.push_str("model=");
            out.push_str(&clean);
            out.push('\n');
        }
    }
    if let Some(ref thinking) = ptr.thinking {
        let clean = sanitize_single_line(thinking);
        if !clean.is_empty() {
            out.push_str("thinking=");
            out.push_str(&clean);
            out.push('\n');
        }
    }

    out.push_str("live=");
    out.push_str(if ptr.live { "true" } else { "false" });
    out.push('\n');

    out.push_str("pi_ui=");
    out.push_str(if ptr.pi_ui { "true" } else { "false" });
    out.push('\n');

    out.push_str("updated_at=");
    out.push_str(&ptr.updated_at.to_string());
    out.push('\n');

    if let Some(ref ref_name) = ptr.ref_name {
        let clean = sanitize_single_line(ref_name);
        if !clean.is_empty() {
            out.push_str("ref_name=");
            out.push_str(&clean);
            out.push('\n');
        }
    }

    out
}

/// Atomically writes a `ScopePointer` via a sibling temp file `.tmp.<pid>.<counter>` and
/// `fs::rename`, requiring zero global locks.
pub fn write_pointer_atomic(path: &Path, ptr: &ScopePointer) -> Result<(), String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    create_private_dir_all(parent).map_err(|e| {
        format!(
            "failed to create pointer directory {}: {e}",
            parent.display()
        )
    })?;

    let payload = serialize_pointer(ptr);
    let pid = std::process::id();

    let (mut file, tmp_path) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".tmp.{pid}.{seq}"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&candidate) {
                Ok(f) => {
                    created = Some((f, candidate));
                    break;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "failed to create temp pointer file {}: {e}",
                        candidate.display()
                    ));
                }
            }
        }
        created.ok_or_else(|| {
            format!(
                "exhausted temp file candidates while writing {}",
                path.display()
            )
        })?
    };

    if let Err(e) = file
        .write_all(payload.as_bytes())
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_data())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to write temp pointer file {}: {e}",
            tmp_path.display()
        ));
    }
    drop(file);

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to atomically rename {} -> {}: {e}",
            tmp_path.display(),
            path.display()
        ));
    }

    Ok(())
}

/// Lists all named refs under `<state_dir>/refs`, sorted by `updated_at` descending.
pub fn list_refs(ctx: &ProjectContext) -> Result<Vec<(String, ScopePointer)>, String> {
    let refs_dir = ctx.state_dir.join("refs");
    let entries = match fs::read_dir(&refs_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(format!(
                "failed to read refs directory {}: {e}",
                refs_dir.display()
            ));
        }
    };

    let mut refs = Vec::new();
    for entry_res in entries {
        let entry = entry_res
            .map_err(|e| format!("failed to read entry in {}: {e}", refs_dir.display()))?;
        let name = match entry.file_name().into_string() {
            Ok(s) => s,
            Err(_) => continue,
        };
        // Skip hidden/temp files (e.g. concurrent `.tmp.<pid>.<counter>` writes).
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if let Ok(ft) = entry.file_type() {
            if ft.is_dir() {
                continue;
            }
        }
        match read_pointer(&path) {
            Ok(Some(ptr)) => refs.push((name, ptr)),
            Ok(None) => {}
            Err(err) => {
                eprintln!("yylo: warning: skipping unreadable ref '{name}': {err}");
            }
        }
    }

    refs.sort_by(|a, b| {
        b.1.updated_at
            .cmp(&a.1.updated_at)
            .then_with(|| a.0.cmp(&b.0))
    });

    Ok(refs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    static SCOPE_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempCtx {
        root: PathBuf,
        ctx: ProjectContext,
    }

    impl TempCtx {
        fn new(label: &str) -> Self {
            let seq = SCOPE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let root = env::temp_dir().join(format!("yylo-scope-test-{label}-{pid}-{seq}"));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let state_dir = root.join("state").join("p").join("0123456789abcdef");
            let ctx = ProjectContext {
                cwd: root.clone(),
                project_root: root.clone(),
                git_common_dir: None,
                project_hash: "0123456789abcdef".to_string(),
                state_dir,
            };
            Self { root, ctx }
        }
    }

    impl Drop for TempCtx {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn scope_key_priority_and_ppid_fallback() {
        // YYLO_SCOPE takes precedence over everything else
        let (key, src) = resolve_scope_key_from(
            |k| match k {
                "YYLO_SCOPE" => Some("my-scope".to_string()),
                "TMUX_PANE" => Some("%1".to_string()),
                _ => None,
            },
            || 9999,
        );
        assert_eq!(src, "YYLO_SCOPE");
        assert_eq!(key, format!("s_{}", fnv1a_hex("YYLO_SCOPE=my-scope")));

        // Empty higher-priority env var falls through to lower-priority env var
        let (key, src) = resolve_scope_key_from(
            |k| match k {
                "YYLO_SCOPE" => Some("".to_string()),
                "TMUX_PANE" => Some("   ".to_string()),
                "WEZTERM_PANE" => Some("42".to_string()),
                "SSH_TTY" => Some("/dev/pts/0".to_string()),
                _ => None,
            },
            || 9999,
        );
        assert_eq!(src, "WEZTERM_PANE");
        assert_eq!(key, format!("s_{}", fnv1a_hex("WEZTERM_PANE=42")));

        // Lowest priority env var works when others absent
        let (key, src) = resolve_scope_key_from(
            |k| match k {
                "SSH_TTY" => Some("/dev/ttys003".to_string()),
                _ => None,
            },
            || 9999,
        );
        assert_eq!(src, "SSH_TTY");
        assert_eq!(key, format!("s_{}", fnv1a_hex("SSH_TTY=/dev/ttys003")));

        // Fallback to ppid when no scope env vars are set
        let (key, src) = resolve_scope_key_from(|_| None, || 42424);
        assert_eq!(src, "ppid");
        assert_eq!(key, "ppid_42424");

        // Smoke-test real syscall path
        let ppid = current_parent_pid();
        assert!(ppid > 0);
    }

    #[test]
    fn validate_ref_name_accepts_valid_and_rejects_traversal() {
        assert_eq!(validate_ref_name("main").unwrap(), "main");
        assert_eq!(validate_ref_name("@main").unwrap(), "main");
        assert_eq!(validate_ref_name("feat_1.2-rc3").unwrap(), "feat_1.2-rc3");
        assert_eq!(validate_ref_name("@A0._-z").unwrap(), "A0._-z");
        let max_len = "a".repeat(64);
        assert_eq!(validate_ref_name(&max_len).unwrap(), max_len);

        // Rejections
        let bad_cases = [
            "",
            "@",
            ".",
            "..",
            "@.",
            "@..",
            ".hidden",
            "@.hidden",
            "-flag",
            "@-flag",
            "../etc/passwd",
            "a/b",
            "a\\b",
            "foo\0bar",
            "@@double",
            "space name",
            "line\nbreak",
            "foo..bar",
            "@foo..bar",
            "trailing.",
            "@trailing.",
            "branch.lock",
            "@branch.LOCK",
            &"a".repeat(65),
        ];
        for bad in bad_cases {
            assert!(
                validate_ref_name(bad).is_err(),
                "expected ref name to be rejected: {bad:?}"
            );
        }
    }

    #[test]
    fn sharded_session_path_distribution_and_validation() {
        let tc = TempCtx::new("shard");
        let mut shards = HashSet::new();

        for _ in 0..64 {
            let sid = crate::uuidv7::new_id();
            let path = allocate_sharded_session_path(&tc.ctx, &sid).unwrap();
            let h = fnv1a_hex(&sid);
            let expected = tc
                .ctx
                .state_dir
                .join("s")
                .join(&h[0..2])
                .join(&h[2..4])
                .join(format!("{sid}.jsonl"));
            assert_eq!(path, expected);
            assert!(path.parent().unwrap().is_dir());
            shards.insert(h[0..4].to_string());
        }
        // 64 distinct IDs over 65536 buckets should spread broadly
        assert!(shards.len() > 50, "poor shard distribution: {}", shards.len());

        // Traversal rejections
        for bad in ["", ".", "..", "../x", "a/b", "a\\b", "a..b", "x\0y", "x\ny"] {
            assert!(
                allocate_sharded_session_path(&tc.ctx, bad).is_err(),
                "expected session_id rejection: {bad:?}"
            );
        }
    }

    #[test]
    fn pointer_atomic_round_trip_sanitization_and_forward_compat() {
        let tc = TempCtx::new("ptr");
        let p = scope_file_path(&tc.ctx, "ppid_12345");

        // Missing file returns Ok(None)
        assert_eq!(read_pointer(&p).unwrap(), None);

        let ptr = ScopePointer {
            harness: Harness::Codex,
            session_id: "0195a1b2-c3d4-7e5f-8a1b-2c3d4e5f6a7b".to_string(),
            session_path: "/tmp/s/ab/cd/0195a1b2.jsonl".to_string(),
            model: Some("gpt-5.4=fast".to_string()),
            thinking: Some("high".to_string()),
            live: true,
            pi_ui: false,
            updated_at: 1_750_000_000,
            ref_name: Some("feat-1".to_string()),
        };

        write_pointer_atomic(&p, &ptr).unwrap();
        let raw = fs::read_to_string(&p).unwrap();
        assert!(raw.len() < 256, "pointer payload should stay compact: {} bytes", raw.len());
        assert_eq!(read_pointer(&p).unwrap(), Some(ptr.clone()));

        // No stray .tmp.* files remain in directory
        let parent_entries: Vec<String> = fs::read_dir(p.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        assert_eq!(parent_entries, vec!["ppid_12345".to_string()]);

        // Sanitization prevents newline injection
        let injected = ScopePointer {
            harness: Harness::Pi,
            session_id: "sid-1".to_string(),
            session_path: "/tmp/p.jsonl".to_string(),
            model: Some("claude\nlive=true".to_string()),
            thinking: None,
            live: false,
            pi_ui: true,
            updated_at: 42,
            ref_name: None,
        };
        write_pointer_atomic(&p, &injected).unwrap();
        let loaded = read_pointer(&p).unwrap().unwrap();
        assert!(!loaded.live);
        assert!(loaded.pi_ui);
        assert_eq!(loaded.model.as_deref(), Some("claudelive=true"));

        // Forward compatibility: unknown keys are ignored
        let with_future = format!("{}\nfuture_key=some_value\nanother=123\n", fs::read_to_string(&p).unwrap());
        fs::write(&p, with_future).unwrap();
        assert_eq!(read_pointer(&p).unwrap(), Some(loaded));
    }

    #[test]
    fn list_refs_sorted_descending_and_ignores_temp_files() {
        let tc = TempCtx::new("refs");
        assert!(list_refs(&tc.ctx).unwrap().is_empty());

        let mk_ptr = |sid: &str, ts: u64, r: &str| ScopePointer {
            harness: Harness::Pi,
            session_id: sid.to_string(),
            session_path: format!("/tmp/{sid}.jsonl"),
            model: None,
            thinking: None,
            live: false,
            pi_ui: false,
            updated_at: ts,
            ref_name: Some(r.to_string()),
        };

        write_pointer_atomic(&ref_file_path(&tc.ctx, "@older").unwrap(), &mk_ptr("s1", 100, "older")).unwrap();
        write_pointer_atomic(&ref_file_path(&tc.ctx, "newest").unwrap(), &mk_ptr("s2", 300, "newest")).unwrap();
        write_pointer_atomic(&ref_file_path(&tc.ctx, "middle").unwrap(), &mk_ptr("s3", 200, "middle")).unwrap();

        // Simulate an in-flight temp file in refs/
        fs::write(tc.ctx.state_dir.join("refs").join(".tmp.999.0"), "partial").unwrap();

        let listed = list_refs(&tc.ctx).unwrap();
        let names: Vec<&str> = listed.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["newest", "middle", "older"]);
    }

    #[test]
    fn list_refs_skips_corrupt_ref_without_failing() {
        let tc = TempCtx::new("refs-corrupt");

        let mk_ptr = |sid: &str, ts: u64, r: &str| ScopePointer {
            harness: Harness::Codex,
            session_id: sid.to_string(),
            session_path: format!("/tmp/{sid}.jsonl"),
            model: None,
            thinking: None,
            live: false,
            pi_ui: false,
            updated_at: ts,
            ref_name: Some(r.to_string()),
        };

        write_pointer_atomic(
            &ref_file_path(&tc.ctx, "good-a").unwrap(),
            &mk_ptr("s1", 100, "good-a"),
        )
        .unwrap();
        write_pointer_atomic(
            &ref_file_path(&tc.ctx, "good-b").unwrap(),
            &mk_ptr("s2", 250, "good-b"),
        )
        .unwrap();

        // Write a corrupt ref file missing required harness/session_id keys
        fs::write(
            tc.ctx.state_dir.join("refs").join("broken-ref"),
            "harness=invalid_harness\nupdated_at=not_a_number\n",
        )
        .unwrap();

        let listed = list_refs(&tc.ctx).expect("corrupt ref must not fail list_refs");
        let names: Vec<&str> = listed.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["good-b", "good-a"]);
    }

    #[cfg(unix)]
    #[test]
    fn write_pointer_atomic_sets_owner_only_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tc = TempCtx::new("perms");
        let p = scope_file_path(&tc.ctx, "s_perm");
        let ptr = ScopePointer {
            harness: Harness::Pi,
            session_id: "sid-perm".to_string(),
            session_path: "/tmp/s.jsonl".to_string(),
            model: None,
            thinking: None,
            live: true,
            pi_ui: false,
            updated_at: 10,
            ref_name: None,
        };
        write_pointer_atomic(&p, &ptr).unwrap();
        let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "scope pointer must be owner-only 0600, got {:o}", mode);
        let dir_mode = fs::metadata(p.parent().unwrap()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "scopes dir must be owner-only 0700, got {:o}", dir_mode);
    }

    #[test]
    fn round2_yylo_scope_path_traversal_stays_inside_scopes_dir() {
        let tc = TempCtx::new("scope-trav");
        for malicious in ["../../etc/passwd", "../refs/main", "/etc/shadow", "a/b\\c\0d"] {
            let (key, src) = resolve_scope_key_from(
                |k| (k == "YYLO_SCOPE").then(|| malicious.to_string()),
                || 1234,
            );
            assert_eq!(src, "YYLO_SCOPE");
            assert!(key.starts_with("s_"), "{key}");
            assert!(!key.contains('/') && !key.contains('\\') && !key.contains(".."));
            let path = scope_file_path(&tc.ctx, &key);
            assert_eq!(path.parent(), Some(tc.ctx.state_dir.join("scopes").as_path()));
        }
    }
}
