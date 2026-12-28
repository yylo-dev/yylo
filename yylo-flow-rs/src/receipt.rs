//! Merkle path-closure validation receipts for O(1) zero-revalidation merges.
//!
//! Each check is keyed by a deterministic SHA-256 hash over its command, working directory,
//! toolchain version, and the exact Git blob/tree OIDs of its declared `input_paths`
//! (computed in a single batched `git cat-file --batch-check` call). When a merge produces
//! a new tree whose OIDs for `input_paths` match an already-validated tree, validation
//! completes in 0 ms via a local receipt cache hit.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::git;
use crate::hydrate::parse_toolchain_commands;
use crate::json::unix_now_secs;
use crate::ledger::{read_local_receipt, write_local_receipt};
use crate::lock::{create_private_dir_all, open_private_file_options, validate_task_id};
use crate::sha256::Sha256Hasher;
use crate::types::{CheckReceipt, CheckSpec, RepoContext, ValidationSummary};

const MAX_FAILURE_TAIL_LINES: usize = 25;
const MAX_FAILURE_TAIL_BYTES: usize = 1536; // 1.5 KiB

static LOG_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
const SIGKILL: i32 = 9;

#[cfg(unix)]
extern "C" {
    fn setpgid(pid: i32, pgid: i32) -> i32;
    fn getpgrp() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
}

fn toolchain_cache() -> &'static Mutex<HashMap<Vec<String>, String>> {
    static CACHE: OnceLock<Mutex<HashMap<Vec<String>, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn hash_u64(hasher: &mut Sha256Hasher, value: u64) {
    hasher.update(&value.to_le_bytes());
}

fn hash_str(hasher: &mut Sha256Hasher, value: &str) {
    hash_u64(hasher, value.len() as u64);
    hasher.update(value.as_bytes());
}

/// Computes the deterministic SHA-256 Merkle path-closure receipt key for `check` at `tree_oid`.
///
/// - If `check.input_paths` is empty (or contains `.`), hashes `tree_oid` directly so the
///   check runs per whole tree.
/// - Otherwise sorts & deduplicates `check.input_paths`, resolves every path's Git OID in
///   ONE single batched `git::batch_tree_oids` call, captures `check.toolchain` (cached
///   in-process), and hashes the canonical tuple `(id, cwd, argv, toolchain_ver, path_oids)`.
pub fn compute_closure_key(
    common_dir: &Path,
    tree_oid: &str,
    check: &CheckSpec,
) -> Result<String, String> {
    if tree_oid.is_empty()
        || tree_oid.starts_with('-')
        || tree_oid.bytes().any(|b| b.is_ascii_whitespace() || b == 0)
    {
        return Err(format!("invalid tree_oid: {tree_oid:?}"));
    }

    let mut normalized_paths = Vec::with_capacity(check.input_paths.len());
    let mut use_whole_tree = check.input_paths.is_empty();

    for raw in &check.input_paths {
        if raw.contains('\0') || raw.contains('\n') || raw.contains('\r') {
            return Err(format!(
                "check '{}' input_path contains control character",
                check.id
            ));
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "." {
            use_whole_tree = true;
            continue;
        }
        if trimmed.starts_with('/') {
            return Err(format!(
                "check '{}' input_path '{}' must be repo-relative",
                check.id, raw
            ));
        }
        let cleaned = trimmed
            .trim_start_matches("./")
            .trim_end_matches('/');
        if cleaned.is_empty() || cleaned == "." {
            use_whole_tree = true;
            continue;
        }
        for comp in Path::new(cleaned).components() {
            if matches!(
                comp,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) {
                return Err(format!(
                    "check '{}' input_path '{}' escapes repository root",
                    check.id, raw
                ));
            }
        }
        normalized_paths.push(cleaned.to_string());
    }

    let (path_oids, canonical_whole_tree) = if use_whole_tree {
        // Resolve `tree_oid^{tree}` so callers passing a commit OID (e.g. `tip`) and
        // callers passing its tree OID (e.g. `merged_tree`) always produce identical keys.
        let pairs = git::batch_tree_oids(common_dir, tree_oid, &[".".to_string()])?;
        let resolved = pairs
            .into_iter()
            .next()
            .map(|(_, oid)| oid)
            .filter(|oid| oid != "MISSING")
            .ok_or_else(|| format!("tree or commit '{tree_oid}' does not exist"))?;
        (Vec::new(), resolved)
    } else {
        // Include "." in the SAME single `batch_tree_oids` call to validate `tree_oid`
        // with zero extra git subprocesses!
        normalized_paths.push(".".to_string());
        normalized_paths.sort();
        normalized_paths.dedup();
        let pairs = git::batch_tree_oids(common_dir, tree_oid, &normalized_paths)?;
        let mut root_ok = false;
        let mut filtered = Vec::with_capacity(pairs.len());
        for (path, oid) in pairs {
            if path == "." {
                root_ok = oid != "MISSING";
            } else {
                filtered.push((path, oid));
            }
        }
        if !root_ok {
            return Err(format!("tree or commit '{tree_oid}' does not exist"));
        }
        filtered.sort_by(|a, b| a.0.cmp(&b.0));
        (filtered, String::new())
    };

    let toolchain_ver = resolve_toolchain_version(&check.toolchain)?;

    let mut hasher = Sha256Hasher::new();
    hasher.update(b"yylo-flow-closure-v1\0");
    hash_str(&mut hasher, &check.id);
    hash_str(&mut hasher, &check.cwd);
    hash_u64(&mut hasher, check.argv.len() as u64);
    for arg in &check.argv {
        hash_str(&mut hasher, arg);
    }
    hash_str(&mut hasher, &toolchain_ver);

    if use_whole_tree {
        hasher.update(b"T\0");
        hash_str(&mut hasher, &canonical_whole_tree);
    } else {
        hasher.update(b"P\0");
        hash_u64(&mut hasher, path_oids.len() as u64);
        for (path, oid) in &path_oids {
            hash_str(&mut hasher, path);
            hash_str(&mut hasher, oid);
        }
    }

    Ok(hasher.finalize_hex())
}

fn resolve_toolchain_version(argv: &[String]) -> Result<String, String> {
    if argv.is_empty() {
        return Ok(String::new());
    }

    if let Ok(cache) = toolchain_cache().lock() {
        if let Some(cached) = cache.get(argv) {
            return Ok(cached.clone());
        }
    }

    let cmds = parse_toolchain_commands(argv)?;
    let mut versions = Vec::with_capacity(cmds.len());
    for cmd_argv in cmds {
        let output = Command::new(&cmd_argv[0])
            .args(&cmd_argv[1..])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                format!(
                    "failed to run check toolchain command '{}': {e}",
                    cmd_argv[0]
                )
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "check toolchain command '{}' failed (exit {}): {}",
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
        cache.insert(argv.to_vec(), combined.clone());
    }

    Ok(combined)
}

/// Pure O(1) read-only check lookup used by `merge land` for 0 ms re-validation when a
/// merged tree has the exact same path-closure OIDs as an already-validated tip.
///
/// Returns `(cached_passing_receipts, uncached_checks)` without spawning any check commands
/// or writing any files.
pub fn check_cached_receipts_only(
    ctx: &RepoContext,
    tree_oid: &str,
    checks: &[CheckSpec],
) -> Result<(Vec<CheckReceipt>, Vec<CheckSpec>), String> {
    let mut cached_passing = Vec::new();
    let mut uncached = Vec::new();

    for check in checks {
        let key = compute_closure_key(&ctx.git_common_dir, tree_oid, check)?;
        if let Some(mut receipt) = read_local_receipt(ctx, &key) {
            if receipt.passed {
                receipt.cached = true;
                cached_passing.push(receipt);
                continue;
            }
        }
        uncached.push(check.clone());
    }

    Ok((cached_passing, uncached))
}

/// Runs uncached checks in `workdir`, reusing passing cached receipts where closure keys
/// match, capturing stdout+stderr into private `0o600` log files under `<ctx.flow_dir>/logs/`,
/// and persisting passing receipts via `write_local_receipt`.
pub fn run_and_record_checks(
    ctx: &RepoContext,
    workdir: &Path,
    tree_oid: &str,
    checks: &[CheckSpec],
    task_id: &str,
    skip_checks: bool,
) -> Result<ValidationSummary, String> {
    if skip_checks || checks.is_empty() {
        return Ok(ValidationSummary {
            passed: true,
            ran: 0,
            cached: 0,
            failed: 0,
            receipts: Vec::new(),
            failure_summary: None,
        });
    }

    let safe_task_id = validate_task_id(task_id)?;
    let logs_dir = ctx.flow_dir.join("logs");
    create_private_dir_all(&logs_dir)?;

    let mut receipts = Vec::with_capacity(checks.len());
    let mut ran = 0usize;
    let mut cached = 0usize;
    let mut failed = 0usize;
    let mut failure_parts = Vec::new();

    for check in checks {
        let key = compute_closure_key(&ctx.git_common_dir, tree_oid, check)?;

        if let Some(mut rec) = read_local_receipt(ctx, &key) {
            if rec.passed {
                rec.cached = true;
                cached += 1;
                receipts.push(rec);
                continue;
            }
        }

        let (receipt, timed_out) = execute_single_check(
            workdir,
            &logs_dir,
            &safe_task_id,
            tree_oid,
            &key,
            check,
        )?;
        ran += 1;

        if receipt.passed {
            write_local_receipt(ctx, &receipt)?;
        } else {
            failed += 1;
            let tail = read_log_tail(
                Path::new(&receipt.log_path),
                MAX_FAILURE_TAIL_LINES,
                MAX_FAILURE_TAIL_BYTES,
            );
            let timeout_note = if timed_out {
                format!(", timed out after {}s", check.timeout_secs)
            } else {
                String::new()
            };
            let mut msg = format!(
                "check '{}' failed (exit {}{}, {}ms)\nlog: {}",
                check.id, receipt.exit_code, timeout_note, receipt.duration_ms, receipt.log_path
            );
            if !tail.is_empty() {
                msg.push('\n');
                msg.push_str(&tail);
            }
            failure_parts.push(msg);
        }

        receipts.push(receipt);
    }

    let failure_summary = if failure_parts.is_empty() {
        None
    } else {
        Some(failure_parts.join("\n---\n"))
    };

    Ok(ValidationSummary {
        passed: failed == 0,
        ran,
        cached,
        failed,
        receipts,
        failure_summary,
    })
}

fn execute_single_check(
    workdir: &Path,
    logs_dir: &Path,
    safe_task_id: &str,
    tree_oid: &str,
    key: &str,
    check: &CheckSpec,
) -> Result<(CheckReceipt, bool), String> {
    if check.argv.is_empty() {
        return Err(format!("check '{}' argv cannot be empty", check.id));
    }

    let check_cwd = resolve_check_cwd(workdir, &check.cwd, &check.id)?;
    let ts = unix_now_secs();
    let seq = LOG_SEQ.fetch_add(1, Ordering::Relaxed);
    let safe_check_id = sanitize_filename_component(&check.id);
    let log_path = logs_dir.join(format!(
        "{safe_task_id}-{safe_check_id}-{ts}-{}-{seq}.log",
        std::process::id()
    ));

    let mut log_file = open_private_file_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&log_path)
        .map_err(|e| format!("failed to create check log {}: {e}", log_path.display()))?;

    let stdout_file = log_file
        .try_clone()
        .map_err(|e| format!("failed to clone check log handle: {e}"))?;
    let stderr_file = log_file
        .try_clone()
        .map_err(|e| format!("failed to clone check log handle: {e}"))?;

    let started = Instant::now();
    let mut cmd = Command::new(&check.argv[0]);
    cmd.args(&check.argv[1..])
        .current_dir(&check_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    // Place child in its own process group so timeout termination kills ALL descendants
    // (e.g. grandchild test runners holding log FDs) instead of leaving orphans alive.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.1-2008 and allocates nothing.
        unsafe {
            cmd.pre_exec(|| {
                if setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let _ = writeln!(
                log_file,
                "[yylo-flow] failed to spawn '{}': {e}",
                check.argv[0]
            );
            let receipt = CheckReceipt {
                key: key.to_string(),
                check_id: check.id.clone(),
                tree_oid: tree_oid.to_string(),
                passed: false,
                exit_code: 127,
                duration_ms: started.elapsed().as_millis() as u64,
                log_path: log_path.to_string_lossy().into_owned(),
                created_at: unix_now_secs(),
                cached: false,
            };
            return Ok((receipt, false));
        }
    };

    let timeout = if check.timeout_secs > 0 {
        Some(Duration::from_secs(check.timeout_secs))
    } else {
        None
    };

    let (exit_code, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status.code().unwrap_or(-1), false),
            Ok(None) => {
                if let Some(limit) = timeout {
                    if started.elapsed() >= limit {
                        kill_process_tree(&mut child);
                        let _ = writeln!(
                            log_file,
                            "\n[yylo-flow] check '{}' timed out after {}s",
                            check.id, check.timeout_secs
                        );
                        break (124, true);
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                kill_process_tree(&mut child);
                return Err(format!("failed while waiting for check '{}': {e}", check.id));
            }
        }
    };

    let receipt = CheckReceipt {
        key: key.to_string(),
        check_id: check.id.clone(),
        tree_oid: tree_oid.to_string(),
        passed: !timed_out && exit_code == 0,
        exit_code,
        duration_ms: started.elapsed().as_millis() as u64,
        log_path: log_path.to_string_lossy().into_owned(),
        created_at: unix_now_secs(),
        cached: false,
    };

    Ok((receipt, timed_out))
}

fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        if let Ok(pid) = i32::try_from(child.id()) {
            // SAFETY: `getpgrp(2)` has no failure mode; guard against ever signaling our own group.
            let own_pgid = unsafe { getpgrp() };
            if pid > 1 && pid != own_pgid {
                // SAFETY: `-pid` targets the child's own process group established via `setpgid(0, 0)`.
                unsafe {
                    let _ = kill(-pid, SIGKILL);
                }
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn resolve_check_cwd(workdir: &Path, cwd: &str, check_id: &str) -> Result<PathBuf, String> {
    if cwd.contains('\0') {
        return Err(format!("check '{check_id}' cwd contains NUL byte"));
    }
    if cwd.is_empty() || cwd == "." {
        return Ok(workdir.to_path_buf());
    }
    let rel = Path::new(cwd);
    if rel.is_absolute() {
        return Err(format!(
            "check '{check_id}' cwd '{cwd}' must be relative to workdir"
        ));
    }
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(p) => clean.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "check '{check_id}' cwd '{cwd}' escapes workdir"
                ));
            }
        }
    }
    let full = workdir.join(clean);
    if !full.is_dir() {
        return Err(format!(
            "check '{check_id}' working directory does not exist: {}",
            full.display()
        ));
    }
    if let (Ok(canon_root), Ok(canon_full)) = (std::fs::canonicalize(workdir), std::fs::canonicalize(&full)) {
        if !canon_full.starts_with(&canon_root) {
            return Err(format!(
                "check '{check_id}' cwd '{cwd}' escapes workdir via symlink"
            ));
        }
    }
    Ok(full)
}

fn sanitize_filename_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() {
        "check".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Reads the last `max_lines` lines capped to at most `max_bytes` bytes from `log_path`,
/// seeking near EOF so multi-megabyte check logs never get loaded into memory.
fn read_log_tail(log_path: &Path, max_lines: usize, max_bytes: usize) -> String {
    let mut file = match File::open(log_path) {
        Ok(f) => f,
        Err(_) => return String::new(),
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len == 0 {
        return String::new();
    }

    // Read a bounded window at the end of the log (at most 4x max_bytes) to avoid OOM on huge logs.
    let window = (max_bytes as u64).saturating_mul(4);
    let start_pos = len.saturating_sub(window);
    if start_pos > 0 && file.seek(SeekFrom::Start(start_pos)).is_err() {
        return String::new();
    }

    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }

    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().collect();
    let keep_from = lines.len().saturating_sub(max_lines);
    let joined = lines[keep_from..].join("\n");

    if joined.len() <= max_bytes {
        return joined;
    }

    let mut cut = joined.len() - max_bytes;
    while cut < joined.len() && !joined.is_char_boundary(cut) {
        cut += 1;
    }
    joined[cut..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn make_temp_repo(label: &str) -> (PathBuf, RepoContext) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "yylo-flow-receipt-test-{label}-{}-{nanos}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).expect("create temp repo dir");

        run_git(&root, &["init", "-q", "-b", "main"]);
        run_git(&root, &["config", "user.name", "Test"]);
        run_git(&root, &["config", "user.email", "test@example.com"]);

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("src/lib.rs"), b"pub fn answer() -> u32 { 42 }\n").unwrap();
        fs::write(root.join("docs/readme.md"), b"# Docs v1\n").unwrap();

        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-q", "-m", "initial"]);

        let ctx = RepoContext {
            cwd: root.clone(),
            repo_root: root.clone(),
            git_common_dir: root.join(".git"),
            flow_dir: root.join(".git/yylo-flow"),
            project_hash: "abcdef0123456789".to_string(),
        };
        (root, ctx)
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn head_tree(dir: &Path) -> String {
        run_git(dir, &["rev-parse", "HEAD^{tree}"])
    }

    #[test]
    fn closure_key_hits_across_unrelated_edits_and_busts_on_single_byte_edit() {
        let (root, ctx) = make_temp_repo("closure");
        let tree_1 = head_tree(&root);

        let check = CheckSpec {
            id: "unit".to_string(),
            cwd: ".".to_string(),
            argv: vec!["true".to_string()],
            input_paths: vec!["src".to_string()],
            toolchain: vec![],
            timeout_secs: 30,
        };

        let key_1 = compute_closure_key(&ctx.git_common_dir, &tree_1, &check).unwrap();
        assert_eq!(key_1.len(), 64);

        // Order & duplicates in input_paths must produce the exact same key.
        let check_dup = CheckSpec {
            input_paths: vec!["./src/".to_string(), "src".to_string()],
            ..check.clone()
        };
        let key_dup = compute_closure_key(&ctx.git_common_dir, &tree_1, &check_dup).unwrap();
        assert_eq!(key_1, key_dup);

        // Edit an UNRELATED file outside `input_paths` (`docs/readme.md`) -> new tree, SAME key!
        fs::write(root.join("docs/readme.md"), b"# Docs v2 (unrelated)\n").unwrap();
        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-q", "-m", "docs edit"]);
        let tree_2 = head_tree(&root);
        assert_ne!(tree_1, tree_2);

        let key_2 = compute_closure_key(&ctx.git_common_dir, &tree_2, &check).unwrap();
        assert_eq!(
            key_1, key_2,
            "unrelated edit outside input_paths must keep identical closure key"
        );

        // Now make a 1-BYTE edit inside `src/lib.rs` -> closure key MUST bust!
        fs::write(root.join("src/lib.rs"), b"pub fn answer() -> u32 { 43 }\n").unwrap();
        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-q", "-m", "1-byte src edit"]);
        let tree_3 = head_tree(&root);
        assert_ne!(tree_2, tree_3);

        let key_3 = compute_closure_key(&ctx.git_common_dir, &tree_3, &check).unwrap();
        assert_ne!(
            key_2, key_3,
            "1-byte edit inside input_paths must bust closure key"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn run_and_record_checks_caches_across_unrelated_tree_and_busts_on_edit() {
        let (root, ctx) = make_temp_repo("cache-hit");
        let tree_1 = head_tree(&root);
        let counter_file = root.join(".run-counter");

        let check = CheckSpec {
            id: "test-suite".to_string(),
            cwd: ".".to_string(),
            argv: vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("echo ran >> '{}'", counter_file.display()),
            ],
            input_paths: vec!["src".to_string()],
            toolchain: vec![],
            timeout_secs: 30,
        };

        // 0. skip_checks returns immediately without executing anything.
        let skipped =
            run_and_record_checks(&ctx, &root, &tree_1, &[check.clone()], "task_01", true)
                .unwrap();
        assert!(skipped.passed);
        assert_eq!(skipped.ran, 0);
        assert_eq!(skipped.cached, 0);
        assert!(!counter_file.exists());

        // 1. Before running, read-only cache check reports 0 cached, 1 uncached.
        let (cached_before, uncached_before) =
            check_cached_receipts_only(&ctx, &tree_1, &[check.clone()]).unwrap();
        assert!(cached_before.is_empty());
        assert_eq!(uncached_before.len(), 1);

        // 2. First run executes check, creates private log, writes receipt.
        let first =
            run_and_record_checks(&ctx, &root, &tree_1, &[check.clone()], "task_01", false)
                .unwrap();
        assert!(first.passed);
        assert_eq!(first.ran, 1);
        assert_eq!(first.cached, 0);
        assert_eq!(first.failed, 0);
        assert_eq!(first.receipts.len(), 1);
        assert!(!first.receipts[0].cached);
        assert_eq!(
            fs::read_to_string(&counter_file).unwrap().lines().count(),
            1
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&first.receipts[0].log_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "check log file must be 0o600 private");
        }

        // 3. Unrelated commit changes tree OID, but closure key matches -> 0 ms cache hit!
        fs::write(root.join("docs/readme.md"), b"# Docs v2\n").unwrap();
        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-q", "-m", "docs only"]);
        let tree_2 = head_tree(&root);
        assert_ne!(tree_1, tree_2);

        let (cached_after, uncached_after) =
            check_cached_receipts_only(&ctx, &tree_2, &[check.clone()]).unwrap();
        assert_eq!(cached_after.len(), 1);
        assert!(cached_after[0].cached);
        assert!(uncached_after.is_empty());

        let second =
            run_and_record_checks(&ctx, &root, &tree_2, &[check.clone()], "task_01", false)
                .unwrap();
        assert!(second.passed);
        assert_eq!(second.ran, 0);
        assert_eq!(second.cached, 1);
        assert!(second.receipts[0].cached);
        // Command MUST NOT have executed a second time!
        assert_eq!(
            fs::read_to_string(&counter_file).unwrap().lines().count(),
            1
        );

        // 4. 1-byte edit in `src/lib.rs` busts cache and re-runs check!
        fs::write(root.join("src/lib.rs"), b"pub fn answer() -> u32 { 44 }\n").unwrap();
        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-q", "-m", "src 1-byte edit"]);
        let tree_3 = head_tree(&root);

        let third =
            run_and_record_checks(&ctx, &root, &tree_3, &[check.clone()], "task_01", false)
                .unwrap();
        assert!(third.passed);
        assert_eq!(third.ran, 1);
        assert_eq!(third.cached, 0);
        assert_eq!(
            fs::read_to_string(&counter_file).unwrap().lines().count(),
            2
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failing_check_caps_tail_and_does_not_cache_pass() {
        let (root, ctx) = make_temp_repo("fail-tail");
        let tree = head_tree(&root);

        // Emit 100 verbose lines (> 5 KiB) then exit 2.
        let check = CheckSpec {
            id: "noisy-fail".to_string(),
            cwd: ".".to_string(),
            argv: vec![
                "sh".to_string(),
                "-c".to_string(),
                "i=1; while [ $i -le 100 ]; do echo \"line-$i: xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"; i=$((i+1)); done; exit 2".to_string(),
            ],
            input_paths: vec!["src".to_string()],
            toolchain: vec![],
            timeout_secs: 30,
        };

        let summary =
            run_and_record_checks(&ctx, &root, &tree, &[check.clone()], "task_fail", false)
                .unwrap();
        assert!(!summary.passed);
        assert_eq!(summary.ran, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.cached, 0);
        assert_eq!(summary.receipts[0].exit_code, 2);

        let fail_msg = summary.failure_summary.expect("failure_summary must be set");
        assert!(fail_msg.contains("noisy-fail"));
        assert!(fail_msg.contains("exit 2"));
        assert!(fail_msg.contains(&summary.receipts[0].log_path));
        assert!(fail_msg.contains("line-100:"));
        assert!(
            !fail_msg.contains("line-1:"),
            "early lines should be trimmed from compact failure tail"
        );
        // Header + log path + capped 1.5 KiB tail must stay compact.
        assert!(fail_msg.len() <= MAX_FAILURE_TAIL_BYTES + 512);

        // Failed check must NOT be treated as a cached pass.
        let (cached, uncached) = check_cached_receipts_only(&ctx, &tree, &[check]).unwrap();
        assert!(cached.is_empty());
        assert_eq!(uncached.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn check_timeout_kills_process_and_reports_failure() {
        let (root, ctx) = make_temp_repo("timeout");
        let tree = head_tree(&root);

        let check = CheckSpec {
            id: "hang".to_string(),
            cwd: ".".to_string(),
            argv: vec!["sleep".to_string(), "30".to_string()],
            input_paths: vec!["src".to_string()],
            toolchain: vec![],
            timeout_secs: 1,
        };

        let started = Instant::now();
        let summary =
            run_and_record_checks(&ctx, &root, &tree, &[check], "task_to", false).unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(!summary.passed);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.receipts[0].exit_code, 124);
        assert!(summary
            .failure_summary
            .as_deref()
            .unwrap_or("")
            .contains("timed out"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn commit_oid_and_tree_oid_produce_identical_closure_keys() {
        let (root, ctx) = make_temp_repo("commit-vs-tree");
        let commit_oid = run_git(&root, &["rev-parse", "HEAD"]);
        let tree_oid = head_tree(&root);
        assert_ne!(commit_oid, tree_oid);

        let whole_tree_check = CheckSpec {
            id: "whole".to_string(),
            cwd: ".".to_string(),
            argv: vec!["true".to_string()],
            input_paths: vec![],
            toolchain: vec![],
            timeout_secs: 30,
        };
        let k_commit_whole =
            compute_closure_key(&ctx.git_common_dir, &commit_oid, &whole_tree_check).unwrap();
        let k_tree_whole =
            compute_closure_key(&ctx.git_common_dir, &tree_oid, &whole_tree_check).unwrap();
        assert_eq!(
            k_commit_whole, k_tree_whole,
            "commit OID and its tree OID must produce identical whole-tree closure keys"
        );

        let scoped_check = CheckSpec {
            id: "scoped".to_string(),
            cwd: ".".to_string(),
            argv: vec!["true".to_string()],
            input_paths: vec!["src".to_string()],
            toolchain: vec![],
            timeout_secs: 30,
        };
        let k_commit_scoped =
            compute_closure_key(&ctx.git_common_dir, &commit_oid, &scoped_check).unwrap();
        let k_tree_scoped =
            compute_closure_key(&ctx.git_common_dir, &tree_oid, &scoped_check).unwrap();
        assert_eq!(
            k_commit_scoped, k_tree_scoped,
            "commit OID and its tree OID must produce identical scoped closure keys"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn check_timeout_kills_grandchild_process_group_and_rejects_invalid_tree_oid() {
        let (root, ctx) = make_temp_repo("pgid-kill");
        let tree = head_tree(&root);
        let pid_file = root.join("grandchild.pid");

        // Reject bogus tree OID loudly instead of hashing a fake key!
        let probe = CheckSpec {
            id: "probe".to_string(),
            cwd: ".".to_string(),
            argv: vec!["true".to_string()],
            input_paths: vec!["src".to_string()],
            toolchain: vec!["echo rustc-1.101".to_string()],
            timeout_secs: 10,
        };
        assert!(compute_closure_key(&ctx.git_common_dir, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef", &probe).is_err());
        assert!(compute_closure_key(&ctx.git_common_dir, &tree, &probe).is_ok());

        // Spawn a shell that spawns a long-lived grandchild `sleep 30`, records its PID, and waits.
        let check = CheckSpec {
            id: "hang-pgid".to_string(),
            cwd: ".".to_string(),
            argv: vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("sleep 30 & echo $! > '{}'; wait", pid_file.display()),
            ],
            input_paths: vec!["src".to_string()],
            toolchain: vec![],
            timeout_secs: 1,
        };

        let summary = run_and_record_checks(&ctx, &root, &tree, &[check], "task_pg", false).unwrap();
        assert!(!summary.passed);
        assert_eq!(summary.receipts[0].exit_code, 124);

        // Give OS a brief moment to reap the killed grandchild, then verify kill(pid, 0) fails (ESRCH)!
        thread::sleep(Duration::from_millis(80));
        if let Ok(raw_pid) = fs::read_to_string(&pid_file) {
            if let Ok(gpid) = raw_pid.trim().parse::<i32>() {
                // SAFETY: `kill(pid, 0)` checks process existence without delivering a signal.
                let alive = unsafe { kill(gpid, 0) } == 0;
                assert!(!alive, "grandchild pid {gpid} survived process-group timeout kill!");
            }
        }
        let _ = fs::remove_dir_all(&root);
    }
}
