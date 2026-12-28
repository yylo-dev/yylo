use std::collections::HashMap;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::git;
use crate::lock;
use crate::merge::{
    self, cas_backoff, commit_tree_oid, finalize_landed, land_task, land_task_locked,
    validate_tree_for_landing,
};
use crate::types::{FlowConfig, MergeOutcomeKind, MergeResult, RepoContext};

const READY_REF_PREFIX: &str = "refs/yylo/ready/";
const MAX_BATCH_CAS_ATTEMPTS: usize = 16;
const DAEMON_POLL_FALLBACK: Duration = Duration::from_secs(2);
const DAEMON_ACCEPT_SLEEP: Duration = Duration::from_millis(20);

const MAX_UNIX_SOCK_LEN: usize = 96;

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

static DAEMON_STOP: AtomicBool = AtomicBool::new(false);

extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
}

extern "C" fn handle_daemon_stop_signal(_sig: i32) {
    DAEMON_STOP.store(true, Ordering::SeqCst);
}

fn install_stop_signal_handlers() {
    DAEMON_STOP.store(false, Ordering::SeqCst);
    let handler = handle_daemon_stop_signal as *const () as usize;
    // SAFETY: `handle_daemon_stop_signal` only performs an async-signal-safe atomic store.
    unsafe {
        let _ = signal(SIGINT, handler);
        let _ = signal(SIGTERM, handler);
    }
}

/// Return the Unix domain socket path for the speculative auto-lander daemon.
///
/// Uses `ctx.flow_dir.join("lander.sock")` whenever it fits safely inside POSIX `SUN_LEN`
/// (104 bytes on macOS), falling back to a UID-scoped `0o700` per-project path under `/tmp`
/// for deeply nested repositories.
pub fn socket_path(ctx: &RepoContext) -> PathBuf {
    let preferred = ctx.flow_dir.join("lander.sock");
    if preferred.as_os_str().len() <= MAX_UNIX_SOCK_LEN {
        return preferred;
    }
    #[cfg(unix)]
    {
        let uid = lock::current_euid();
        PathBuf::from(format!(
            "/tmp/yylo-flow-{uid}-{}/lander.sock",
            ctx.project_hash
        ))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir()
            .join(format!("yylo-flow-{}", ctx.project_hash))
            .join("lander.sock")
    }
}

/// Non-blocking wake ping to the auto-lander daemon (`b"W"`).
///
/// Silently ignores `NotFound` / `ConnectionRefused` / `WouldBlock` so `task finish`
/// adds negligible overhead (<0.05 ms) when no daemon is running.
pub fn notify_daemon_nonblocking(ctx: &RepoContext) {
    #[cfg(unix)]
    {
        let path = socket_path(ctx);
        let Ok(mut stream) = UnixStream::connect(&path) else {
            return;
        };
        let _ = stream.set_nonblocking(true);
        let _ = stream.set_write_timeout(Some(Duration::from_millis(50)));
        let _ = stream.write_all(b"W");
    }
    #[cfg(not(unix))]
    {
        let _ = ctx;
    }
}

#[cfg(unix)]
struct SocketGuard {
    path: PathBuf,
}

#[cfg(unix)]
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Collect all queued ready `(task_id, tip)` pairs sorted deterministically by `task_id`.
fn list_ready_tasks(ctx: &RepoContext) -> Result<Vec<(String, String)>, String> {
    let refs = git::list_refs_prefix(&ctx.git_common_dir, READY_REF_PREFIX)?;
    let mut ready: Vec<(String, String)> = refs
        .into_iter()
        .filter_map(|(refname, oid)| {
            refname
                .strip_prefix(READY_REF_PREFIX)
                .map(|id| (id.to_string(), oid))
        })
        .collect();
    ready.sort_by(|a, b| a.0.cmp(&b.0));
    ready.dedup_by(|a, b| a.0 == b.0);
    Ok(ready)
}

/// Drain all ready tasks using speculative batch merging with O(log B) recursive bisect fallback.
///
/// - When `<= 1` task is ready, delegates directly to `merge::land_task`.
/// - When `>= 2` tasks are ready, chains in-memory `git merge-tree --write-tree` across the
///   batch, validates checks once on the combined tree (0 worktrees / 0 test runs on cache hit),
///   and atomically advances `cfg.target` with a single CAS `update-ref`.
/// - If any conflict or check failure occurs in the batch, recursively bisects into
///   `[..mid]` and `[mid..]` so healthy tasks still land immediately while the single
///   conflicting/failing task is isolated cleanly.
pub fn drain_ready_speculative(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    skip_checks: bool,
    force_clean: bool,
) -> Result<Vec<MergeResult>, String> {
    let ready = list_ready_tasks(ctx)?;
    if ready.is_empty() {
        return Ok(Vec::new());
    }
    if ready.len() == 1 {
        let res = land_task(ctx, cfg, &ready[0].0, skip_checks, force_clean)?;
        return Ok(vec![res]);
    }

    // Fail fast if target ref is checked out in any worktree.
    if git::target_checked_out_at(&ctx.git_common_dir, &cfg.target)?.is_some() {
        let mut results = Vec::with_capacity(ready.len());
        for (task_id, _) in &ready {
            results.push(land_task(ctx, cfg, task_id, skip_checks, force_clean)?);
        }
        return Ok(results);
    }

    try_land_batch(ctx, cfg, &ready, skip_checks, force_clean)
}

struct SpeculativeStep {
    task_id: String,
    outcome: MergeOutcomeKind,
    base_commit: String,
    commit: String,
}

fn try_land_batch(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    batch: &[(String, String)],
    skip_checks: bool,
    force_clean: bool,
) -> Result<Vec<MergeResult>, String> {
    if batch.is_empty() {
        return Ok(Vec::new());
    }
    if batch.len() == 1 {
        let res = land_task(ctx, cfg, &batch[0].0, skip_checks, force_clean)?;
        return Ok(vec![res]);
    }

    // Validate all task IDs in the batch first.
    for (task_id, _) in batch {
        if lock::validate_task_id(task_id).is_err() {
            return bisect_batch(ctx, cfg, batch, skip_checks, force_clean);
        }
    }

    let locks_dir = ctx.flow_dir.join("locks");
    lock::create_private_dir_all(&locks_dir)?;

    // Acquire all per-task locks in deterministic sorted task_id order to prevent deadlock.
    let mut guards = Vec::with_capacity(batch.len());
    for (task_id, _) in batch {
        guards.push(lock::acquire_lock(
            &locks_dir.join(format!("{task_id}.lock")),
        )?);
    }

    // Re-read current ready tips under lock (skip any task whose ready ref was concurrently
    // removed unless it is already merged into target).
    let target_now = git::rev_parse(&ctx.git_common_dir, &cfg.target)?;
    let mut active_batch: Vec<(String, String)> = Vec::with_capacity(batch.len());
    for (task_id, original_tip) in batch {
        match git::rev_parse(&ctx.git_common_dir, &merge::ready_ref(task_id))? {
            Some(tip) => active_batch.push((task_id.clone(), tip)),
            None => {
                if let Some(ref t_sha) = target_now {
                    if git::is_ancestor(&ctx.git_common_dir, original_tip, t_sha)? {
                        active_batch.push((task_id.clone(), original_tip.clone()));
                    }
                }
            }
        }
    }
    if active_batch.is_empty() {
        return Ok(Vec::new());
    }

    for attempt in 0..MAX_BATCH_CAS_ATTEMPTS {
        if git::target_checked_out_at(&ctx.git_common_dir, &cfg.target)?.is_some() {
            drop(guards);
            return bisect_batch(ctx, cfg, batch, skip_checks, force_clean);
        }
        let Some(old_target) = git::rev_parse(&ctx.git_common_dir, &cfg.target)? else {
            drop(guards);
            return bisect_batch(ctx, cfg, batch, skip_checks, force_clean);
        };

        let mut cur_commit = old_target.clone();
        let mut steps: Vec<SpeculativeStep> = Vec::with_capacity(active_batch.len());
        let mut had_conflict = false;

        for (task_id, tip) in &active_batch {
            let step_base = cur_commit.clone();
            if git::is_ancestor(&ctx.git_common_dir, tip, &cur_commit)? {
                steps.push(SpeculativeStep {
                    task_id: task_id.clone(),
                    outcome: MergeOutcomeKind::AlreadyMerged,
                    base_commit: step_base,
                    commit: tip.clone(),
                });
            } else if git::is_ancestor(&ctx.git_common_dir, &cur_commit, tip)? {
                cur_commit = tip.clone();
                steps.push(SpeculativeStep {
                    task_id: task_id.clone(),
                    outcome: MergeOutcomeKind::FastForward,
                    base_commit: step_base,
                    commit: tip.clone(),
                });
            } else {
                match git::merge_tree_write_tree(&ctx.git_common_dir, &cur_commit, tip)? {
                    Err(_conflicts) => {
                        had_conflict = true;
                        break;
                    }
                    Ok(merged_tree) => {
                        let merge_commit = git::commit_tree(
                            &ctx.git_common_dir,
                            &merged_tree,
                            &[&cur_commit, tip],
                            &format!("Merge task {task_id}"),
                        )?;
                        cur_commit = merge_commit.clone();
                        steps.push(SpeculativeStep {
                            task_id: task_id.clone(),
                            outcome: MergeOutcomeKind::Merged,
                            base_commit: step_base,
                            commit: merge_commit,
                        });
                    }
                }
            }
        }

        if had_conflict {
            drop(guards);
            return bisect_batch(ctx, cfg, batch, skip_checks, force_clean);
        }

        // Validate checks ONCE on the final combined batch tree (unless all already merged).
        let needs_ref_move = cur_commit != old_target;
        let (checks_ran, checks_cached, receipt_keys) = if needs_ref_move {
            let final_tree = commit_tree_oid(&ctx.git_common_dir, &cur_commit)?;
            let validation = validate_tree_for_landing(
                ctx,
                cfg,
                "speculative-batch",
                &final_tree,
                &cur_commit,
                None,
                skip_checks,
            )?;
            if !validation.passed {
                drop(guards);
                return bisect_batch(ctx, cfg, batch, skip_checks, force_clean);
            }
            let keys: Vec<String> = validation.receipts.iter().map(|r| r.key.clone()).collect();
            (validation.ran, validation.cached, keys)
        } else {
            (0, 0, Vec::new())
        };

        // Atomically advance target ref for the entire batch with one CAS update.
        let cas_ok = if needs_ref_move {
            git::update_ref_cas(&ctx.git_common_dir, &cfg.target, &cur_commit, Some(&old_target))?
        } else {
            true
        };

        if cas_ok {
            let mut results = Vec::with_capacity(steps.len());
            let last_idx = steps.len().saturating_sub(1);
            for (idx, step) in steps.into_iter().enumerate() {
                // Report amortized batch check counts on the final commit in the batch
                // (so summing checks_ran across results reflects actual runs performed).
                let (ran, cached) = if idx == last_idx {
                    (checks_ran, checks_cached)
                } else {
                    (0, 0)
                };
                results.push(finalize_landed(
                    ctx,
                    cfg,
                    &step.task_id,
                    step.outcome,
                    step.commit,
                    Some(&step.base_commit),
                    ran,
                    cached,
                    &receipt_keys,
                    force_clean,
                )?);
            }
            return Ok(results);
        }
        // Concurrent mover won CAS; jittered backoff then retry speculative batch against fresh target.
        cas_backoff(attempt);
    }

    // Fallback after exhausting batch CAS retries: land each task individually under held locks.
    let mut results = Vec::with_capacity(active_batch.len());
    for (task_id, _) in &active_batch {
        results.push(land_task_locked(ctx, cfg, task_id, skip_checks, force_clean)?);
    }
    Ok(results)
}

fn bisect_batch(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    batch: &[(String, String)],
    skip_checks: bool,
    force_clean: bool,
) -> Result<Vec<MergeResult>, String> {
    let mid = batch.len() / 2;
    let mut results = try_land_batch(ctx, cfg, &batch[..mid], skip_checks, force_clean)?;
    results.extend(try_land_batch(
        ctx,
        cfg,
        &batch[mid..],
        skip_checks,
        force_clean,
    )?);
    Ok(results)
}

/// Check whether a batch of `MergeResult`s had any unhealthy outcome.
pub(crate) fn has_landing_failure(results: &[MergeResult]) -> bool {
    results.iter().any(|r| {
        matches!(
            r.outcome,
            MergeOutcomeKind::Conflict
                | MergeOutcomeKind::CheckFailed
                | MergeOutcomeKind::Refused
        )
    })
}

/// Run the speculative auto-lander daemon.
///
/// - When `once == true`: drains all ready tasks once via `drain_ready_speculative` and returns
///   cleanly (`0` if all landed or queue empty, `1` if any task conflicted/failed/was refused).
/// - When `once == false`: acquires the per-repo daemon lock, binds a Unix stream socket inside
///   `0o700` `flow_dir` (`lander.sock`), drains any queued ready tasks, then blocks accepting
///   wake pings with a 2-second poll fallback.
pub fn run_daemon(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    once: bool,
    skip_checks: bool,
    force_clean: bool,
) -> Result<u8, String> {
    if once {
        let results = drain_ready_speculative(ctx, cfg, skip_checks, force_clean)?;
        return Ok(if has_landing_failure(&results) { 1 } else { 0 });
    }

    lock::create_private_dir_all(&ctx.flow_dir)?;
    let locks_dir = ctx.flow_dir.join("locks");
    lock::create_private_dir_all(&locks_dir)?;
    let Some(_daemon_lock) = lock::try_acquire_lock(&locks_dir.join("lander-daemon.lock"))? else {
        return Err("lander daemon is already running for this repository".to_string());
    };

    #[cfg(unix)]
    let (listener, _sock_guard) = {
        let sock_path = socket_path(ctx);
        if let Some(parent) = sock_path.parent() {
            lock::ensure_private_dir_secure(parent)?;
        }

        if let Ok(meta) = fs::symlink_metadata(&sock_path) {
            if !meta.file_type().is_socket() {
                return Err(format!(
                    "refusing to remove non-socket path at {}",
                    sock_path.display()
                ));
            }
            if UnixStream::connect(&sock_path).is_ok() {
                return Err(format!(
                    "lander daemon socket {} is already active",
                    sock_path.display()
                ));
            }
            let _ = fs::remove_file(&sock_path);
        }

        let listener = UnixListener::bind(&sock_path).map_err(|e| {
            format!(
                "failed to bind lander daemon socket {}: {e}",
                sock_path.display()
            )
        })?;
        let sock_guard = SocketGuard {
            path: sock_path.clone(),
        };
        let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("failed to configure daemon socket nonblocking: {e}"))?;
        (listener, sock_guard)
    };

    install_stop_signal_handlers();

    // Track (task_id -> tip) that failed checks so polling does not spin-loop on an
    // unchanged failing commit until a wake ping arrives or the task tip changes.
    let mut failed_tips: HashMap<String, String> = HashMap::new();

    // Drain any tasks already waiting before entering the wake loop.
    drain_daemon_pass(ctx, cfg, skip_checks, force_clean, &mut failed_tips, true);

    let mut last_drain = Instant::now();
    while !DAEMON_STOP.load(Ordering::Relaxed) {
        #[allow(unused_mut)]
        let mut woke = false;
        #[cfg(unix)]
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = [0u8; 16];
                    let _ = stream.set_nonblocking(true);
                    let _ = stream.read(&mut buf);
                    woke = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {
                    if DAEMON_STOP.load(Ordering::Relaxed) {
                        break;
                    }
                    continue;
                }
                Err(e) => {
                    return Err(format!("lander daemon accept error: {e}"));
                }
            }
        }

        if DAEMON_STOP.load(Ordering::Relaxed) {
            break;
        }

        if woke || last_drain.elapsed() >= DAEMON_POLL_FALLBACK {
            drain_daemon_pass(ctx, cfg, skip_checks, force_clean, &mut failed_tips, woke);
            last_drain = Instant::now();
        } else {
            thread::sleep(DAEMON_ACCEPT_SLEEP);
        }
    }

    Ok(0)
}

fn drain_daemon_pass(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    skip_checks: bool,
    force_clean: bool,
    failed_tips: &mut HashMap<String, String>,
    retry_failed: bool,
) {
    let Ok(ready) = list_ready_tasks(ctx) else {
        return;
    };
    if retry_failed {
        failed_tips.clear();
    }
    let eligible: Vec<(String, String)> = ready
        .into_iter()
        .filter(|(id, tip)| failed_tips.get(id).map(String::as_str) != Some(tip.as_str()))
        .collect();
    if eligible.is_empty() {
        return;
    }
    if let Ok(results) = try_land_batch(ctx, cfg, &eligible, skip_checks, force_clean) {
        let tip_map: HashMap<&str, &str> = eligible
            .iter()
            .map(|(id, tip)| (id.as_str(), tip.as_str()))
            .collect();
        for res in results {
            match res.outcome {
                MergeOutcomeKind::CheckFailed => {
                    if let Some(&tip) = tip_map.get(res.task_id.as_str()) {
                        failed_tips.insert(res.task_id, tip.to_string());
                    }
                }
                MergeOutcomeKind::FastForward
                | MergeOutcomeKind::Merged
                | MergeOutcomeKind::AlreadyMerged
                | MergeOutcomeKind::Conflict => {
                    failed_tips.remove(&res.task_id);
                }
                MergeOutcomeKind::Refused => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::{conflict_ref, ready_ref, task_branch_name, task_worktree_path};
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct DaemonTestFixture {
        root: PathBuf,
        repo: PathBuf,
        ctx: RepoContext,
        cfg: FlowConfig,
    }

    impl Drop for DaemonTestFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("failed to execute git");
        assert!(
            out.status.success(),
            "git {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn setup_fixture(label: &str) -> DaemonTestFixture {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let root =
            std::env::temp_dir().join(format!("yylo-flow-daemon-test-{label}-{pid}-{nanos}"));
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();

        run_git(&repo, &["init", "-b", "main"]);
        fs::write(repo.join("shared.txt"), "base line\n").unwrap();
        run_git(&repo, &["add", "shared.txt"]);
        run_git(&repo, &["commit", "-m", "base commit"]);
        run_git(&repo, &["branch", "target", "main"]);

        let ctx = git::discover_repo(&repo).expect("discover_repo");
        let cfg = FlowConfig {
            target: "refs/heads/target".to_string(),
            worktree_root: root.join("worktrees"),
            cache_root: root.join("cache"),
            branch_prefix: "task/".to_string(),
            auto_clean: false,
            enable_rerere: true,
            hydrates: Vec::new(),
            checks: Vec::new(),
        };
        DaemonTestFixture {
            root,
            repo,
            ctx,
            cfg,
        }
    }

    fn queue_task(fx: &DaemonTestFixture, task_id: &str, file: &str, content: &str) -> String {
        let wt = task_worktree_path(&fx.ctx, &fx.cfg, task_id);
        fs::create_dir_all(wt.parent().unwrap()).unwrap();
        let branch = task_branch_name(&fx.cfg, task_id);
        let base_sha = git::rev_parse(&fx.ctx.git_common_dir, "refs/heads/target")
            .unwrap()
            .unwrap();
        git::worktree_add(&fx.ctx.git_common_dir, &wt, &branch, &base_sha).unwrap();
        fs::write(wt.join(file), content).unwrap();
        run_git(&wt, &["add", file]);
        run_git(&wt, &["commit", "-m", &format!("commit {task_id}")]);
        let tip = run_git(&wt, &["rev-parse", "HEAD"]);
        git::update_ref_cas(&fx.ctx.git_common_dir, &ready_ref(task_id), &tip, None).unwrap();
        tip
    }

    #[test]
    fn notify_daemon_nonblocking_ignores_missing_socket() {
        let fx = setup_fixture("noop-ping");
        let start = Instant::now();
        notify_daemon_nonblocking(&fx.ctx);
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[cfg(unix)]
    #[test]
    fn notify_daemon_nonblocking_delivers_wake_byte() {
        let fx = setup_fixture("live-ping");
        let sock = socket_path(&fx.ctx);
        if let Some(parent) = sock.parent() {
            lock::create_private_dir_all(parent).unwrap();
        }
        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        let ctx_clone = fx.ctx.clone();
        let sender = thread::spawn(move || {
            notify_daemon_nonblocking(&ctx_clone);
        });

        let (mut conn, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4];
        let n = conn.read(&mut buf).unwrap();
        sender.join().unwrap();
        let _ = fs::remove_file(&sock);

        assert_eq!(&buf[..n], b"W");

        // Also verify short flow_dir uses ctx.flow_dir/lander.sock directly.
        let mut short_ctx = fx.ctx.clone();
        short_ctx.flow_dir = PathBuf::from("/tmp/yylo-short");
        assert_eq!(socket_path(&short_ctx), PathBuf::from("/tmp/yylo-short/lander.sock"));
    }

    #[cfg(unix)]
    #[test]
    fn speculative_bisect_isolates_check_failure_while_landing_healthy_task() {
        let mut fx = setup_fixture("bisect-check");
        fx.cfg.checks.push(crate::types::CheckSpec {
            id: "no-bad-marker".to_string(),
            cwd: ".".to_string(),
            argv: vec![
                "sh".to_string(),
                "-c".to_string(),
                "test ! -f bad.txt".to_string(),
            ],
            input_paths: Vec::new(),
            toolchain: Vec::new(),
            timeout_secs: 15,
        });

        queue_task(&fx, "T-1-GOOD", "good.txt", "ok\n");
        queue_task(&fx, "T-2-BAD", "bad.txt", "fail\n");

        let results = drain_ready_speculative(&fx.ctx, &fx.cfg, false, false).unwrap();
        assert_eq!(results.len(), 2);
        let good = results.iter().find(|r| r.task_id == "T-1-GOOD").unwrap();
        let bad = results.iter().find(|r| r.task_id == "T-2-BAD").unwrap();
        assert_eq!(good.outcome, MergeOutcomeKind::FastForward);
        assert_eq!(bad.outcome, MergeOutcomeKind::CheckFailed);
        assert!(!fx.ctx.flow_dir.join("check-worktree").exists());
    }

    #[test]
    fn speculative_batch_lands_multiple_disjoint_tasks_cleanly() {
        let fx = setup_fixture("batch-ok");
        let tip1 = queue_task(&fx, "T-1", "f1.txt", "one\n");
        let tip2 = queue_task(&fx, "T-2", "f2.txt", "two\n");
        let tip3 = queue_task(&fx, "T-3", "f3.txt", "three\n");

        let results = drain_ready_speculative(&fx.ctx, &fx.cfg, true, false).unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].outcome, MergeOutcomeKind::FastForward);
        assert_eq!(results[1].outcome, MergeOutcomeKind::Merged);
        assert_eq!(results[2].outcome, MergeOutcomeKind::Merged);

        let target_sha = git::rev_parse(&fx.ctx.git_common_dir, "refs/heads/target")
            .unwrap()
            .unwrap();
        // EVERY task tip in the speculative batch MUST be a true Git ancestor of target!
        for tip in [&tip1, &tip2, &tip3] {
            assert!(
                git::is_ancestor(&fx.ctx.git_common_dir, tip, &target_sha).unwrap(),
                "speculative batch lost ancestry for commit {tip}"
            );
        }
        let tree_files = run_git(&fx.repo, &["ls-tree", "--name-only", &target_sha]);
        assert!(tree_files.contains("f1.txt"));
        assert!(tree_files.contains("f2.txt"));
        assert!(tree_files.contains("f3.txt"));
    }

    #[test]
    fn fallback_socket_path_includes_euid_and_second_daemon_refuses_to_steal_lock() {
        let fx = setup_fixture("sock-sec");
        let mut long_ctx = fx.ctx.clone();
        long_ctx.flow_dir = PathBuf::from(format!("/tmp/{}", "a".repeat(120)));
        let fallback = socket_path(&long_ctx);
        #[cfg(unix)]
        {
            let uid_prefix = format!("/tmp/yylo-flow-{}-", lock::current_euid());
            assert!(
                fallback.to_string_lossy().starts_with(&uid_prefix),
                "fallback socket path must be UID-scoped: {}",
                fallback.display()
            );
        }
        #[cfg(not(unix))]
        {
            assert!(fallback.to_string_lossy().contains(&long_ctx.project_hash));
        }

        #[cfg(unix)]
        {
            // Hold daemon lock and verify second `run_daemon` fails fast instead of blocking/stealing!
            let locks_dir = fx.ctx.flow_dir.join("locks");
            lock::create_private_dir_all(&locks_dir).unwrap();
            let _held = lock::try_acquire_lock(&locks_dir.join("lander-daemon.lock"))
                .unwrap()
                .unwrap();
            let err = run_daemon(&fx.ctx, &fx.cfg, false, true, false).unwrap_err();
            assert!(err.contains("already running"));
        }
    }

    #[test]
    fn speculative_bisect_isolates_single_conflict_while_landing_healthy_tasks() {
        let fx = setup_fixture("bisect");
        // T-1 modifies shared.txt (lands first in left half)
        queue_task(&fx, "T-1", "shared.txt", "edit by T-1\n");
        // T-2 is disjoint
        queue_task(&fx, "T-2", "f2.txt", "disjoint T-2\n");
        // T-3 conflicts with T-1 on shared.txt!
        let tip3 = queue_task(&fx, "T-3", "shared.txt", "conflicting edit by T-3\n");
        // T-4 is disjoint
        queue_task(&fx, "T-4", "f4.txt", "disjoint T-4\n");

        let results = drain_ready_speculative(&fx.ctx, &fx.cfg, true, false).unwrap();
        assert_eq!(results.len(), 4);

        let by_id = |id: &str| results.iter().find(|r| r.task_id == id).unwrap();
        assert_eq!(by_id("T-1").outcome, MergeOutcomeKind::FastForward);
        assert_eq!(by_id("T-2").outcome, MergeOutcomeKind::Merged);
        assert_eq!(by_id("T-3").outcome, MergeOutcomeKind::Conflict);
        assert!(by_id("T-3").conflicts.iter().any(|c| c == "shared.txt"));
        assert_eq!(by_id("T-4").outcome, MergeOutcomeKind::Merged);

        // Verify conflict ref recorded for T-3 and all 3 healthy tasks exist on target.
        assert_eq!(
            git::rev_parse(&fx.ctx.git_common_dir, &conflict_ref("T-3")).unwrap(),
            Some(tip3)
        );
        let target_sha = git::rev_parse(&fx.ctx.git_common_dir, "refs/heads/target")
            .unwrap()
            .unwrap();
        let tree_files = run_git(&fx.repo, &["ls-tree", "--name-only", &target_sha]);
        assert!(tree_files.contains("f2.txt"));
        assert!(tree_files.contains("f4.txt"));
    }

    #[test]
    fn run_daemon_once_drains_and_exits_cleanly() {
        let fx = setup_fixture("once");
        queue_task(&fx, "T-A", "a.txt", "alpha\n");
        queue_task(&fx, "T-B", "b.txt", "beta\n");

        let code = run_daemon(&fx.ctx, &fx.cfg, true, true, false).unwrap();
        assert_eq!(code, 0);
        // Queue is now empty.
        assert!(list_ready_tasks(&fx.ctx).unwrap().is_empty());
    }
}
