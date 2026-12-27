use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use crate::git;
use crate::hydrate;
use crate::json;
use crate::ledger;
use crate::lock;
use crate::receipt;
use crate::types::{
    CheckSpec, FlowConfig, MergeOutcomeKind, MergeResult, PairwiseConflict, RepoContext,
    ValidationSummary,
};

pub const MAX_CONFLICT_RADAR_TASKS: usize = 32;
const MAX_CAS_ATTEMPTS: usize = 32;
const MAX_REF_OVERWRITE_ATTEMPTS: usize = 16;
const READY_REF_PREFIX: &str = "refs/yylo/ready/";
const CONFLICT_REF_PREFIX: &str = "refs/yylo/conflict/";
const BASE_REF_PREFIX: &str = "refs/yylo/base/";
const MERGED_REF_PREFIX: &str = "refs/yylo/merged/";

/// Compute the Git branch name (without `refs/heads/`) for a task.
pub fn task_branch_name(cfg: &FlowConfig, task_id: &str) -> String {
    format!("{}{}", cfg.branch_prefix, task_id)
}

/// Compute the per-project worktree container directory without ever double-nesting `project_hash`.
pub fn project_worktree_dir(ctx: &RepoContext, cfg: &FlowConfig) -> PathBuf {
    if cfg.worktree_root.file_name() == Some(OsStr::new(&ctx.project_hash)) {
        cfg.worktree_root.clone()
    } else {
        cfg.worktree_root.join(&ctx.project_hash)
    }
}

/// Compute the deterministic task worktree path for a task in this project.
pub fn task_worktree_path(ctx: &RepoContext, cfg: &FlowConfig, task_id: &str) -> PathBuf {
    project_worktree_dir(ctx, cfg).join(task_id)
}

/// Compute the ready ref name (`refs/yylo/ready/<task_id>`).
pub fn ready_ref(task_id: &str) -> String {
    format!("{READY_REF_PREFIX}{task_id}")
}

/// Compute the conflict ref name (`refs/yylo/conflict/<task_id>`).
pub fn conflict_ref(task_id: &str) -> String {
    format!("{CONFLICT_REF_PREFIX}{task_id}")
}

/// Compute the base ref name recorded at `task start` (`refs/yylo/base/<task_id>`).
pub fn base_ref(task_id: &str) -> String {
    format!("{BASE_REF_PREFIX}{task_id}")
}

/// Compute the merged ref name recorded when a task lands (`refs/yylo/merged/<task_id>`).
pub fn merged_ref(task_id: &str) -> String {
    format!("{MERGED_REF_PREFIX}{task_id}")
}

/// Small deterministic jittered backoff to avoid thundering-herd `ref.lock` collisions under
/// high concurrent `merge land` contention (e.g. 10+ simultaneous processes).
pub(crate) fn cas_backoff(attempt: usize) {
    let pid = std::process::id() as u64;
    let hash = pid
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add((attempt as u64).wrapping_mul(1_442_695_040_888_963_407));
    let jitter_ms = 2 + (hash % 11) + ((attempt as u64).min(8) * 2);
    thread::sleep(Duration::from_millis(jitter_ms));
}

/// Best-effort RAII guard that always removes the temporary scratch check worktree on drop.
pub(crate) struct ScratchWorktreeGuard<'a> {
    git_common_dir: &'a Path,
    path: PathBuf,
    active: bool,
}

impl<'a> ScratchWorktreeGuard<'a> {
    pub(crate) fn create(
        git_common_dir: &'a Path,
        path: PathBuf,
        commit_oid: &str,
    ) -> Result<Self, String> {
        cleanup_scratch_worktree(git_common_dir, &path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create scratch worktree parent {}: {e}",
                    parent.display()
                )
            })?;
        }
        git::worktree_add_detach(git_common_dir, &path, commit_oid)?;
        Ok(Self {
            git_common_dir,
            path,
            active: true,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

fn cleanup_scratch_worktree(git_common_dir: &Path, path: &Path) {
    if path.exists() {
        let _ = git::worktree_remove_force_scratch(git_common_dir, path);
        if path.exists() {
            let _ = lock::remove_dir_all_writable(path);
        }
        let _ = git::worktree_prune(git_common_dir);
    } else {
        // Clear any prunable leftover pointing at this scratch path.
        let _ = git::worktree_prune(git_common_dir);
    }
}

impl Drop for ScratchWorktreeGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            cleanup_scratch_worktree(self.git_common_dir, &self.path);
            self.active = false;
        }
    }
}

/// Atomically set or update a tracking ref (`refs/yylo/ready/*` or `refs/yylo/conflict/*`)
/// regardless of whether the ref already exists.
pub(crate) fn set_ref_overwrite(
    git_common_dir: &Path,
    refname: &str,
    new_oid: &str,
) -> Result<(), String> {
    for attempt in 0..MAX_REF_OVERWRITE_ATTEMPTS {
        let prev = git::rev_parse(git_common_dir, refname)?;
        if git::update_ref_cas(git_common_dir, refname, new_oid, prev.as_deref())? {
            return Ok(());
        }
        cas_backoff(attempt);
    }
    Err(format!(
        "failed to update ref {refname} to {new_oid} after {MAX_REF_OVERWRITE_ATTEMPTS} CAS retries"
    ))
}

/// Resolve `HEAD` inside a working tree directory.
pub(crate) fn worktree_head_oid(workdir: &Path) -> Result<Option<String>, String> {
    let out = git::git_workdir_cmd(workdir)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .map_err(|e| format!("failed to resolve HEAD in {}: {e}", workdir.display()))?;
    if out.status.success() {
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if oid.is_empty() {
            Ok(None)
        } else {
            Ok(Some(oid))
        }
    } else {
        Ok(None)
    }
}

/// Resolve a commit's root tree OID (`<commit>^{tree}`).
pub(crate) fn commit_tree_oid(git_common_dir: &Path, commit_oid: &str) -> Result<String, String> {
    let spec = format!("{commit_oid}^{{tree}}");
    git::rev_parse(git_common_dir, &spec)?
        .ok_or_else(|| format!("unable to resolve tree for commit {commit_oid}"))
}

/// Validate checks for a given commit/tree OID, exploiting receipt cache hits so
/// disjoint changes require ZERO worktree checkouts and ZERO test runs.
///
/// If `reuse_worktree` is `Some(wt_path)` and clean at `commit_oid`, uncached checks
/// run there directly; otherwise a single scratch check worktree at
/// `ctx.flow_dir/check-worktree` is created, CoW-hydrated, tested, and removed.
pub(crate) fn validate_tree_for_landing(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    task_id: &str,
    tree_oid: &str,
    commit_oid: &str,
    reuse_worktree: Option<&Path>,
    skip_checks: bool,
) -> Result<ValidationSummary, String> {
    if skip_checks || cfg.checks.is_empty() {
        return Ok(ValidationSummary {
            passed: true,
            ran: 0,
            cached: 0,
            failed: 0,
            receipts: Vec::new(),
            failure_summary: None,
        });
    }

    let (cached_receipts, uncached_specs) =
        receipt::check_cached_receipts_only(ctx, tree_oid, &cfg.checks)?;

    let cached_count = cached_receipts.len();
    if uncached_specs.is_empty() {
        let failed = cached_receipts.iter().filter(|r| !r.passed).count();
        let failure_summary = if failed > 0 {
            Some(format_cached_failure(&cached_receipts))
        } else {
            None
        };
        return Ok(ValidationSummary {
            passed: failed == 0,
            ran: 0,
            cached: cached_count,
            failed,
            receipts: cached_receipts,
            failure_summary,
        });
    }

    // Some checks are uncached — run ONLY the uncached checks.
    let run_summary = run_uncached_checks(
        ctx,
        cfg,
        task_id,
        tree_oid,
        commit_oid,
        &uncached_specs,
        reuse_worktree,
    )?;

    let mut all_receipts = cached_receipts;
    let cached_failed = all_receipts.iter().filter(|r| !r.passed).count();
    all_receipts.extend(run_summary.receipts);

    let total_failed = cached_failed + run_summary.failed;
    let failure_summary = if total_failed == 0 {
        None
    } else if run_summary.failure_summary.is_some() {
        run_summary.failure_summary
    } else {
        Some(format_cached_failure(&all_receipts))
    };

    Ok(ValidationSummary {
        passed: total_failed == 0,
        ran: run_summary.ran,
        cached: cached_count + run_summary.cached,
        failed: total_failed,
        receipts: all_receipts,
        failure_summary,
    })
}

fn run_uncached_checks(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    task_id: &str,
    tree_oid: &str,
    commit_oid: &str,
    uncached_specs: &[CheckSpec],
    reuse_worktree: Option<&Path>,
) -> Result<ValidationSummary, String> {
    if let Some(wt) = reuse_worktree {
        if wt.exists() {
            if let Ok(Some(wt_head)) = worktree_head_oid(wt) {
                if wt_head == commit_oid && git::is_worktree_clean(wt).unwrap_or(false) {
                    if !cfg.hydrates.is_empty() {
                        hydrate::hydrate_worktree(ctx, cfg, wt)?;
                    }
                    return receipt::run_and_record_checks(
                        ctx,
                        wt,
                        tree_oid,
                        uncached_specs,
                        task_id,
                        false,
                    );
                }
            }
        }
    }

    // Serialize access to the shared scratch check worktree.
    let locks_dir = ctx.flow_dir.join("locks");
    lock::create_private_dir_all(&locks_dir)?;
    let _check_wt_lock = lock::acquire_lock(&locks_dir.join("check-worktree.lock"))?;

    let scratch_path = ctx.flow_dir.join("check-worktree");
    let guard = ScratchWorktreeGuard::create(&ctx.git_common_dir, scratch_path, commit_oid)?;

    // CoW-hydrate the scratch check worktree so dependencies are immediately available.
    if !cfg.hydrates.is_empty() {
        hydrate::hydrate_worktree(ctx, cfg, guard.path())?;
    }

    let summary = receipt::run_and_record_checks(
        ctx,
        guard.path(),
        tree_oid,
        uncached_specs,
        task_id,
        false,
    )?;
    drop(guard);
    Ok(summary)
}

fn format_cached_failure(receipts: &[crate::types::CheckReceipt]) -> String {
    let mut parts = Vec::new();
    for r in receipts.iter().filter(|r| !r.passed) {
        if r.log_path.is_empty() {
            parts.push(format!("check '{}' failed (exit {})", r.check_id, r.exit_code));
        } else {
            parts.push(format!(
                "check '{}' failed (exit {}); log: {}",
                r.check_id, r.exit_code, r.log_path
            ));
        }
    }
    if parts.is_empty() {
        "one or more checks failed".to_string()
    } else {
        parts.join("; ")
    }
}

/// Classify change risk directly from a list of changed file paths (Merkle `git diff-tree`).
///
/// Returns `(risk_level, recommended_reviews)`:
/// - `"none"` (`0`): empty changed-file list (0 files changed).
/// - `"high"` (`2`): ANY changed file touches sensitive structural paths (`.github/workflows/`,
///   `.gitlab-ci.yml`, `.githooks/`, `.husky/`, `CODEOWNERS`, `.env*`, `Cargo.toml`, `Cargo.lock`,
///   `package.json`, lockfiles, `Dockerfile*`, `docker-compose*`, `*.sql`, `*.pem`, `*.key`,
///   `lock.rs`) OR non-prose code/config paths with sensitive tokens (`auth`, `oauth`, `security`,
///   `secret`, `crypto`, `migration`, `safeguards`).
/// - `"docs"` (`0`): ALL changed files are documentation/prose/text (`*.md`, `*.mdx`, `*.txt`,
///   `*.rst`, `*.adoc`, extensionless `LICENSE*`/`CHANGELOG*`/`NOTICE*`/`AUTHORS*`/`CONTRIBUTING*`,
///   or image assets under `docs/`).
/// - `"standard"` (`1`): everything else.
pub fn classify_risk(files: &[String]) -> (&'static str, usize) {
    if files.is_empty() {
        return ("none", 0);
    }
    if files.iter().any(|f| is_high_risk_path(f)) {
        return ("high", 2);
    }
    if files.iter().all(|f| is_docs_path(f)) {
        return ("docs", 0);
    }
    ("standard", 1)
}

fn is_pure_prose_doc(file_lower: &str) -> bool {
    file_lower.ends_with(".md")
        || file_lower.ends_with(".mdx")
        || file_lower.ends_with(".txt")
        || file_lower.ends_with(".rst")
        || file_lower.ends_with(".adoc")
}

fn is_high_risk_path(path: &str) -> bool {
    let norm = path.replace('\\', "/");
    let lower = norm.to_ascii_lowercase();
    let file_name = norm.rsplit('/').next().unwrap_or(&norm);
    let file_lower = file_name.to_ascii_lowercase();

    // Structural high-risk paths apply unconditionally (even inside `docs/`).
    let structural = lower.starts_with(".github/workflows/")
        || lower.contains("/.github/workflows/")
        || lower.starts_with(".githooks/")
        || lower.contains("/.githooks/")
        || lower.starts_with(".husky/")
        || lower.contains("/.husky/")
        || file_lower == ".gitlab-ci.yml"
        || file_lower == ".gitlab-ci.yaml"
        || file_lower == "codeowners"
        || file_lower == ".env"
        || file_lower.starts_with(".env.")
        || file_lower == "cargo.toml"
        || file_lower == "cargo.lock"
        || file_lower == "package.json"
        || file_lower == "package-lock.json"
        || file_lower == "pnpm-lock.yaml"
        || file_lower == "yarn.lock"
        || file_lower == "bun.lock"
        || file_lower == "bun.lockb"
        || file_lower == "poetry.lock"
        || file_lower == "uv.lock"
        || file_lower == "go.mod"
        || file_lower == "go.sum"
        || file_lower == "gemfile.lock"
        || file_lower == "dockerfile"
        || file_lower.starts_with("dockerfile.")
        || file_lower == "docker-compose.yml"
        || file_lower == "docker-compose.yaml"
        || file_lower == "compose.yml"
        || file_lower == "compose.yaml"
        || file_lower.ends_with(".sql")
        || file_lower.ends_with(".pem")
        || file_lower.ends_with(".key")
        || file_lower == "lock.rs";
    if structural {
        return true;
    }

    // Prose documentation files (e.g. `docs/security/auth.md`) are not executable code/config.
    if is_pure_prose_doc(&file_lower) {
        return false;
    }

    lower.split(|c: char| matches!(c, '/' | '_' | '-' | '.')).any(|tok| {
        matches!(
            tok,
            "auth"
                | "authn"
                | "authz"
                | "oauth"
                | "oauth2"
                | "authenticate"
                | "authentication"
                | "authorize"
                | "authorization"
                | "security"
                | "secret"
                | "secrets"
                | "crypto"
                | "cryptography"
                | "migration"
                | "migrations"
                | "safeguard"
                | "safeguards"
        )
    })
}

fn is_docs_path(path: &str) -> bool {
    let norm = path.replace('\\', "/");
    let lower = norm.to_ascii_lowercase();
    let file_name = norm.rsplit('/').next().unwrap_or(&norm);
    let file_lower = file_name.to_ascii_lowercase();

    if is_pure_prose_doc(&file_lower) {
        return true;
    }

    // Extensionless standard documentation files (e.g. LICENSE, LICENSE-MIT, CHANGELOG, NOTICE).
    if !file_lower.contains('.') {
        if let Some(prefix) = file_lower.split('-').next() {
            if matches!(
                prefix,
                "license" | "licence" | "changelog" | "notice" | "authors" | "contributing"
            ) {
                return true;
            }
        }
    }

    // Static documentation image assets under `docs/`.
    let under_docs = lower.starts_with("docs/") || lower.contains("/docs/");
    if under_docs {
        if let Some((_, ext)) = file_lower.rsplit_once('.') {
            if matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "svg" | "webp") {
                return true;
            }
        }
    }

    false
}

fn check_pair_conflict(
    common_dir: &Path,
    task_a: &str,
    tip_a: &str,
    task_b: &str,
    tip_b: &str,
) -> Result<Option<PairwiseConflict>, String> {
    if tip_a == tip_b {
        return Ok(None);
    }
    match git::merge_tree_write_tree(common_dir, tip_a, tip_b) {
        Ok(Ok(_)) => Ok(None),
        Ok(Err(files)) => Ok(Some(PairwiseConflict {
            task_a: task_a.to_string(),
            task_b: task_b.to_string(),
            files,
        })),
        Err(msg) if msg.to_ascii_lowercase().contains("unrelated histories") => {
            Ok(Some(PairwiseConflict {
                task_a: task_a.to_string(),
                task_b: task_b.to_string(),
                files: vec!["<unrelated histories>".to_string()],
            }))
        }
        Err(e) => Err(e),
    }
}

/// Detect pairwise merge conflicts across up to `MAX_CONFLICT_RADAR_TASKS` active task tips
/// using purely in-memory `git merge-tree --write-tree --name-only -z` (0 disk checkouts!).
pub fn detect_pairwise_conflicts(
    common_dir: &Path,
    active_tasks: &[(String, String)],
) -> Result<Vec<PairwiseConflict>, String> {
    let capped = &active_tasks[..active_tasks.len().min(MAX_CONFLICT_RADAR_TASKS)];
    let mut conflicts = Vec::new();
    for i in 0..capped.len() {
        for j in (i + 1)..capped.len() {
            let (ref task_a, ref tip_a) = capped[i];
            let (ref task_b, ref tip_b) = capped[j];
            if let Some(conflict) = check_pair_conflict(common_dir, task_a, tip_a, task_b, tip_b)? {
                conflicts.push(conflict);
            }
        }
    }
    Ok(conflicts)
}

/// O(N) conflict radar for a single target task against all active peer tasks (never drops
/// `target_task` even when > `MAX_CONFLICT_RADAR_TASKS` active tasks exist).
pub fn detect_conflicts_for_task(
    common_dir: &Path,
    target_task: &str,
    target_tip: &str,
    peers: &[(String, String)],
) -> Result<Vec<PairwiseConflict>, String> {
    let mut conflicts = Vec::new();
    for (peer_id, peer_tip) in peers.iter().take(MAX_CONFLICT_RADAR_TASKS) {
        if peer_id == target_task {
            continue;
        }
        let (a_id, a_tip, b_id, b_tip) = if target_task <= peer_id.as_str() {
            (target_task, target_tip, peer_id.as_str(), peer_tip.as_str())
        } else {
            (peer_id.as_str(), peer_tip.as_str(), target_task, target_tip)
        };
        if let Some(conflict) = check_pair_conflict(common_dir, a_id, a_tip, b_id, b_tip)? {
            conflicts.push(conflict);
        }
    }
    Ok(conflicts)
}

/// Compute the files changed by a task commit relative to its merge-base with `target_sha`
/// (falling back to `fallback_base`, or `git diff-tree --root` for orphan/root commits).
pub(crate) fn task_changed_files(
    common_dir: &Path,
    target_sha: &str,
    tip: &str,
    fallback_base: Option<&str>,
) -> Result<Vec<String>, String> {
    if let Some(base) = git::merge_base(common_dir, target_sha, tip)?
        .or_else(|| fallback_base.map(str::to_string))
    {
        if base == tip {
            return Ok(Vec::new());
        }
        git::changed_files(common_dir, &base, tip)
    } else {
        git::changed_files_root(common_dir, tip)
    }
}

/// Remove a task's worktree only if it is a linked worktree (never the main repo),
/// strictly clean, NOT manually locked (or locked by another task), AND its current HEAD
/// is verified merged into `cfg.target`.
pub(crate) fn maybe_clean_task_worktree(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    task_id: &str,
    force_clean: bool,
) -> bool {
    if !(cfg.auto_clean || force_clean) {
        return false;
    }
    let wt_path = task_worktree_path(ctx, cfg, task_id);
    if !wt_path.exists()
        || !git::is_linked_worktree(&wt_path)
        || git::same_path(&wt_path, &ctx.repo_root)
    {
        return false;
    }
    // Verify cleanliness and ancestry BEFORE touching any worktree lock so dirty or
    // unmerged worktrees never lose their `yylo:<task_id>` lock protection!
    let Ok(true) = git::is_worktree_clean(&wt_path) else {
        return false;
    };
    let Ok(Some(wt_head)) = worktree_head_oid(&wt_path) else {
        return false;
    };
    let Ok(Some(target_sha)) = git::rev_parse(&ctx.git_common_dir, &cfg.target) else {
        return false;
    };
    if !git::is_ancestor(&ctx.git_common_dir, &wt_head, &target_sha).unwrap_or(false) {
        return false;
    }

    let mut was_yylo_locked = false;
    let Ok(wts) = git::worktree_list(&ctx.git_common_dir) else {
        return false;
    };
    if let Some(wt) = wts.iter().find(|w| git::same_path(&w.path, &wt_path)) {
        if wt.locked {
            if !git::is_yylo_locked_for_task(wt, task_id) {
                return false;
            }
            if git::worktree_unlock(&ctx.git_common_dir, &wt_path).is_err() {
                return false;
            }
            was_yylo_locked = true;
        }
    }

    if git::worktree_remove(&ctx.git_common_dir, &wt_path).is_ok() {
        true
    } else {
        if was_yylo_locked {
            let _ = git::worktree_lock(&ctx.git_common_dir, &wt_path, &format!("yylo:{task_id}"));
        }
        false
    }
}

/// Resolve the task tip commit from `refs/yylo/ready/<task_id>`, falling back to `refs/heads/<branch>`.
pub(crate) fn resolve_task_tip(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    task_id: &str,
) -> Result<Option<String>, String> {
    if let Some(oid) = git::rev_parse(&ctx.git_common_dir, &ready_ref(task_id))? {
        return Ok(Some(oid));
    }
    let branch_ref = format!("refs/heads/{}", task_branch_name(cfg, task_id));
    git::rev_parse(&ctx.git_common_dir, &branch_ref)
}

fn refused_result(task_id: &str, target: &str, detail: String) -> MergeResult {
    MergeResult {
        task_id: task_id.to_string(),
        outcome: MergeOutcomeKind::Refused,
        target: target.to_string(),
        commit: None,
        conflicts: Vec::new(),
        checks_ran: 0,
        checks_cached: 0,
        ledger_projected: false,
        cleaned: false,
        detail: Some(detail),
    }
}

/// Land a single task into `cfg.target` using zero-checkout in-memory `git merge-tree --write-tree`
/// and lock-free CAS ref updates (`git update-ref`).
pub fn land_task(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    task_id: &str,
    skip_checks: bool,
    force_clean: bool,
) -> Result<MergeResult, String> {
    lock::validate_task_id(task_id)?;

    let locks_dir = ctx.flow_dir.join("locks");
    lock::create_private_dir_all(&locks_dir)?;
    let _task_lock = lock::acquire_lock(&locks_dir.join(format!("{task_id}.lock")))?;

    land_task_locked(ctx, cfg, task_id, skip_checks, force_clean)
}

/// Internal landing helper assuming the caller already holds the per-task lock.
pub(crate) fn land_task_locked(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    task_id: &str,
    skip_checks: bool,
    force_clean: bool,
) -> Result<MergeResult, String> {
    let tip = match resolve_task_tip(ctx, cfg, task_id)? {
        Some(t) => t,
        None => {
            return Ok(refused_result(
                task_id,
                &cfg.target,
                format!(
                    "no ready ref ({}) or branch ({}) found for task {task_id}",
                    ready_ref(task_id),
                    task_branch_name(cfg, task_id)
                ),
            ));
        }
    };

    // Preserve strict checked-out-target safety invariant.
    if let Some(checked_out_path) = git::target_checked_out_at(&ctx.git_common_dir, &cfg.target)? {
        return Ok(refused_result(
            task_id,
            &cfg.target,
            format!(
                "target ref {} is checked out at {}; detach or switch it before landing",
                cfg.target,
                checked_out_path.display()
            ),
        ));
    }

    let wt_path = task_worktree_path(ctx, cfg, task_id);

    for attempt in 0..MAX_CAS_ATTEMPTS {
        let old_target = match git::rev_parse(&ctx.git_common_dir, &cfg.target)? {
            Some(oid) => oid,
            None => {
                return Ok(refused_result(
                    task_id,
                    &cfg.target,
                    format!("target ref {} does not exist", cfg.target),
                ));
            }
        };

        // Case 1: Task tip is already an ancestor of target -> AlreadyMerged.
        if git::is_ancestor(&ctx.git_common_dir, &tip, &old_target)? {
            let _ = set_ref_overwrite(&ctx.git_common_dir, &merged_ref(task_id), &tip);
            let _ = git::delete_ref(&ctx.git_common_dir, &ready_ref(task_id));
            let _ = git::delete_ref(&ctx.git_common_dir, &conflict_ref(task_id));
            let ledger_projected =
                ledger::mark_task_status(ctx, task_id, "done", Some(&tip)).unwrap_or(false);
            let cleaned = maybe_clean_task_worktree(ctx, cfg, task_id, force_clean);
            return Ok(MergeResult {
                task_id: task_id.to_string(),
                outcome: MergeOutcomeKind::AlreadyMerged,
                target: cfg.target.clone(),
                commit: Some(tip),
                conflicts: Vec::new(),
                checks_ran: 0,
                checks_cached: 0,
                ledger_projected,
                cleaned,
                detail: Some("task commit is already an ancestor of target".to_string()),
            });
        }

        // Case 2: Target is an ancestor of tip -> Fast-Forward!
        if git::is_ancestor(&ctx.git_common_dir, &old_target, &tip)? {
            let tip_tree = commit_tree_oid(&ctx.git_common_dir, &tip)?;
            let validation = validate_tree_for_landing(
                ctx,
                cfg,
                task_id,
                &tip_tree,
                &tip,
                Some(wt_path.as_path()),
                skip_checks,
            )?;
            if !validation.passed {
                return Ok(MergeResult {
                    task_id: task_id.to_string(),
                    outcome: MergeOutcomeKind::CheckFailed,
                    target: cfg.target.clone(),
                    commit: None,
                    conflicts: Vec::new(),
                    checks_ran: validation.ran,
                    checks_cached: validation.cached,
                    ledger_projected: false,
                    cleaned: false,
                    detail: validation
                        .failure_summary
                        .or_else(|| Some("validation checks failed".to_string())),
                });
            }

            if git::update_ref_cas(&ctx.git_common_dir, &cfg.target, &tip, Some(&old_target))? {
                let receipt_keys: Vec<String> =
                    validation.receipts.iter().map(|r| r.key.clone()).collect();
                return finalize_landed(
                    ctx,
                    cfg,
                    task_id,
                    MergeOutcomeKind::FastForward,
                    tip,
                    Some(&old_target),
                    validation.ran,
                    validation.cached,
                    &receipt_keys,
                    force_clean,
                );
            }
            // Concurrent mover won CAS; jittered backoff then retry with fresh old_target.
            cas_backoff(attempt);
            continue;
        }

        // Case 3: Diverged histories -> Zero-checkout in-memory 3-way merge!
        match git::merge_tree_write_tree(&ctx.git_common_dir, &old_target, &tip)? {
            Err(conflicts) => {
                let _ = set_ref_overwrite(&ctx.git_common_dir, &conflict_ref(task_id), &tip);
                // Transition out of ready queue so persistent daemon does not spin on conflict.
                let _ = git::delete_ref(&ctx.git_common_dir, &ready_ref(task_id));
                let detail = format!(
                    "merge conflict in {} file(s); resolve in {}",
                    conflicts.len(),
                    wt_path.display()
                );
                return Ok(MergeResult {
                    task_id: task_id.to_string(),
                    outcome: MergeOutcomeKind::Conflict,
                    target: cfg.target.clone(),
                    commit: None,
                    conflicts,
                    checks_ran: 0,
                    checks_cached: 0,
                    ledger_projected: false,
                    cleaned: false,
                    detail: Some(detail),
                });
            }
            Ok(merged_tree) => {
                let merge_msg = format!("Merge task {task_id}");
                let merge_commit = git::commit_tree(
                    &ctx.git_common_dir,
                    &merged_tree,
                    &[&old_target, &tip],
                    &merge_msg,
                )?;

                // Validate merged tree (0 worktrees / 0 test runs if cached!).
                let validation = validate_tree_for_landing(
                    ctx,
                    cfg,
                    task_id,
                    &merged_tree,
                    &merge_commit,
                    None,
                    skip_checks,
                )?;
                if !validation.passed {
                    return Ok(MergeResult {
                        task_id: task_id.to_string(),
                        outcome: MergeOutcomeKind::CheckFailed,
                        target: cfg.target.clone(),
                        commit: None,
                        conflicts: Vec::new(),
                        checks_ran: validation.ran,
                        checks_cached: validation.cached,
                        ledger_projected: false,
                        cleaned: false,
                        detail: validation
                            .failure_summary
                            .or_else(|| Some("validation checks failed on merged tree".to_string())),
                    });
                }

                if git::update_ref_cas(
                    &ctx.git_common_dir,
                    &cfg.target,
                    &merge_commit,
                    Some(&old_target),
                )? {
                    let receipt_keys: Vec<String> =
                        validation.receipts.iter().map(|r| r.key.clone()).collect();
                    return finalize_landed(
                        ctx,
                        cfg,
                        task_id,
                        MergeOutcomeKind::Merged,
                        merge_commit,
                        Some(&old_target),
                        validation.ran,
                        validation.cached,
                        &receipt_keys,
                        force_clean,
                    );
                }
                // Concurrent mover won CAS; jittered backoff then retry with fresh old_target.
                cas_backoff(attempt);
            }
        }
    }

    Ok(refused_result(
        task_id,
        &cfg.target,
        format!(
            "target ref {} moved concurrently across {MAX_CAS_ATTEMPTS} CAS attempts; retry landing",
            cfg.target
        ),
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_landed(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    task_id: &str,
    outcome: MergeOutcomeKind,
    commit: String,
    base_commit: Option<&str>,
    checks_ran: usize,
    checks_cached: usize,
    receipt_keys: &[String],
    force_clean: bool,
) -> Result<MergeResult, String> {
    if matches!(
        outcome,
        MergeOutcomeKind::FastForward | MergeOutcomeKind::Merged
    ) {
        let (risk_level, changed_count) = match base_commit {
            Some(base) => match git::changed_files(&ctx.git_common_dir, base, &commit) {
                Ok(files) => {
                    let (lvl, _) = classify_risk(&files);
                    (lvl, files.len())
                }
                Err(_) => ("standard", 0),
            },
            None => ("standard", 0),
        };
        let receipt_json: Vec<String> = receipt_keys.iter().map(|k| json::escape(k)).collect();
        let landed_at = json::format_utc_iso(json::unix_now_secs());
        let note_payload = format!(
            "{{\"task_id\":{},\"target\":{},\"outcome\":{},\"risk_level\":{},\"changed_files_count\":{},\"checks_ran\":{},\"checks_cached\":{},\"receipt_keys\":[{}],\"landed_at\":{}}}",
            json::escape(task_id),
            json::escape(&cfg.target),
            json::escape(outcome.as_str()),
            json::escape(risk_level),
            changed_count,
            checks_ran,
            checks_cached,
            receipt_json.join(","),
            json::escape(&landed_at),
        );
        // Best-effort immutable provenance note: never fail a landed merge if git notes fails.
        let _ = git::attach_provenance_note(&ctx.git_common_dir, &commit, &note_payload);
    }

    let _ = set_ref_overwrite(&ctx.git_common_dir, &merged_ref(task_id), &commit);
    let _ = git::delete_ref(&ctx.git_common_dir, &ready_ref(task_id));
    let _ = git::delete_ref(&ctx.git_common_dir, &conflict_ref(task_id));
    let ledger_projected =
        ledger::mark_task_status(ctx, task_id, "done", Some(&commit)).unwrap_or(false);
    let cleaned = maybe_clean_task_worktree(ctx, cfg, task_id, force_clean);
    Ok(MergeResult {
        task_id: task_id.to_string(),
        outcome,
        target: cfg.target.clone(),
        commit: Some(commit),
        conflicts: Vec::new(),
        checks_ran,
        checks_cached,
        ledger_projected,
        cleaned,
        detail: None,
    })
}

/// Land all tasks currently queued under `refs/yylo/ready/*` in deterministic sorted task-ID order.
pub fn land_all_ready(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    skip_checks: bool,
    force_clean: bool,
) -> Result<Vec<MergeResult>, String> {
    let ready = git::list_refs_prefix(&ctx.git_common_dir, READY_REF_PREFIX)?;
    let mut task_ids: Vec<String> = ready
        .into_iter()
        .filter_map(|(refname, _)| refname.strip_prefix(READY_REF_PREFIX).map(str::to_string))
        .collect();
    task_ids.sort();
    task_ids.dedup();

    let mut results = Vec::with_capacity(task_ids.len());
    for task_id in task_ids {
        results.push(land_task(ctx, cfg, &task_id, skip_checks, force_clean)?);
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    pub(crate) struct TempGitFixture {
        pub root: PathBuf,
        pub repo: PathBuf,
        pub ctx: RepoContext,
        pub cfg: FlowConfig,
    }

    impl Drop for TempGitFixture {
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
            "git {:?} failed in {}:\nstdout: {}\nstderr: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn setup_fixture(label: &str) -> TempGitFixture {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("yylo-flow-merge-test-{label}-{pid}-{nanos}"));
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();

        run_git(&repo, &["init", "-b", "main"]);
        fs::write(repo.join("README.md"), "initial\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "-m", "initial commit"]);

        // Create a detached target ref `refs/heads/target` so main can stay checked out without
        // blocking target landing (unless a test explicitly checks out target).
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
        TempGitFixture {
            root,
            repo,
            ctx,
            cfg,
        }
    }

    fn make_task_commit(
        fx: &TempGitFixture,
        task_id: &str,
        base_ref: &str,
        file: &str,
        content: &str,
    ) -> String {
        let wt = task_worktree_path(&fx.ctx, &fx.cfg, task_id);
        fs::create_dir_all(wt.parent().unwrap()).unwrap();
        let branch = task_branch_name(&fx.cfg, task_id);
        let base_sha = git::rev_parse(&fx.ctx.git_common_dir, base_ref)
            .unwrap()
            .unwrap();
        git::worktree_add(&fx.ctx.git_common_dir, &wt, &branch, &base_sha).unwrap();
        let target_file = wt.join(file);
        if let Some(p) = target_file.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(&target_file, content).unwrap();
        run_git(&wt, &["add", file]);
        run_git(&wt, &["commit", "-m", &format!("task {task_id} change")]);
        let tip = run_git(&wt, &["rev-parse", "HEAD"]);
        git::update_ref_cas(&fx.ctx.git_common_dir, &ready_ref(task_id), &tip, None).unwrap();
        tip
    }

    #[test]
    fn fast_forward_land_and_already_merged_idempotency() {
        let fx = setup_fixture("ff");
        let tip = make_task_commit(&fx, "TASK-1", "refs/heads/target", "a.txt", "hello\n");

        let res = land_task(&fx.ctx, &fx.cfg, "TASK-1", true, false).unwrap();
        assert_eq!(res.outcome, MergeOutcomeKind::FastForward);
        assert_eq!(res.commit.as_deref(), Some(tip.as_str()));
        assert_eq!(
            git::rev_parse(&fx.ctx.git_common_dir, "refs/heads/target").unwrap(),
            Some(tip.clone())
        );
        // ready ref deleted after landing
        assert_eq!(
            git::rev_parse(&fx.ctx.git_common_dir, &ready_ref("TASK-1")).unwrap(),
            None
        );

        // Landing again falls back to branch ref and returns AlreadyMerged idempotently.
        let res2 = land_task(&fx.ctx, &fx.cfg, "TASK-1", true, true).unwrap();
        assert_eq!(res2.outcome, MergeOutcomeKind::AlreadyMerged);
        assert!(res2.cleaned);
        assert!(!task_worktree_path(&fx.ctx, &fx.cfg, "TASK-1").exists());
    }

    #[test]
    fn three_way_in_memory_merge_zero_candidate_worktree() {
        let fx = setup_fixture("3way");
        let _t1 = make_task_commit(&fx, "TASK-A", "refs/heads/target", "a.txt", "from A\n");
        let _t2 = make_task_commit(&fx, "TASK-B", "refs/heads/target", "b.txt", "from B\n");

        // Land A first (FF)
        let r1 = land_task(&fx.ctx, &fx.cfg, "TASK-A", true, false).unwrap();
        assert_eq!(r1.outcome, MergeOutcomeKind::FastForward);

        // Record worktrees before landing B
        let wts_before = git::worktree_list(&fx.ctx.git_common_dir).unwrap().len();

        // Land B (diverged from target -> 3-way in-memory merge!)
        let r2 = land_task(&fx.ctx, &fx.cfg, "TASK-B", true, false).unwrap();
        assert_eq!(r2.outcome, MergeOutcomeKind::Merged);
        assert!(r2.commit.is_some());

        let wts_after = git::worktree_list(&fx.ctx.git_common_dir).unwrap().len();
        assert_eq!(wts_before, wts_after, "no candidate worktree left behind");

        // Verify both a.txt and b.txt exist in the merged target tree
        let target_sha = git::rev_parse(&fx.ctx.git_common_dir, "refs/heads/target")
            .unwrap()
            .unwrap();
        let files = run_git(&fx.repo, &["ls-tree", "--name-only", &target_sha]);
        assert!(files.contains("a.txt"));
        assert!(files.contains("b.txt"));
    }

    #[test]
    fn conflict_detection_sets_conflict_ref_with_zero_candidate_worktrees() {
        let fx = setup_fixture("conflict");
        let _t1 = make_task_commit(
            &fx,
            "TASK-C1",
            "refs/heads/target",
            "README.md",
            "version from C1\n",
        );
        let t2 = make_task_commit(
            &fx,
            "TASK-C2",
            "refs/heads/target",
            "README.md",
            "version from C2\n",
        );

        let r1 = land_task(&fx.ctx, &fx.cfg, "TASK-C1", true, false).unwrap();
        assert_eq!(r1.outcome, MergeOutcomeKind::FastForward);

        let wts_before = git::worktree_list(&fx.ctx.git_common_dir).unwrap().len();
        let r2 = land_task(&fx.ctx, &fx.cfg, "TASK-C2", true, false).unwrap();
        assert_eq!(r2.outcome, MergeOutcomeKind::Conflict);
        assert!(r2.conflicts.iter().any(|c| c == "README.md"));
        assert!(r2.detail.as_deref().unwrap_or("").contains("TASK-C2"));

        // conflict ref recorded at tip of C2
        assert_eq!(
            git::rev_parse(&fx.ctx.git_common_dir, &conflict_ref("TASK-C2")).unwrap(),
            Some(t2)
        );
        let wts_after = git::worktree_list(&fx.ctx.git_common_dir).unwrap().len();
        assert_eq!(wts_before, wts_after);
    }

    #[test]
    fn refuses_when_target_ref_is_checked_out() {
        let mut fx = setup_fixture("checkedout");
        // main IS checked out at fx.repo!
        fx.cfg.target = "refs/heads/main".to_string();
        let _tip = make_task_commit(&fx, "TASK-X", "refs/heads/main", "x.txt", "x\n");

        let res = land_task(&fx.ctx, &fx.cfg, "TASK-X", true, false).unwrap();
        assert_eq!(res.outcome, MergeOutcomeKind::Refused);
        assert!(res
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("is checked out at"));
    }

    #[test]
    fn land_all_ready_lands_in_sorted_order() {
        let fx = setup_fixture("all");
        make_task_commit(&fx, "TASK-02", "refs/heads/target", "f2.txt", "2\n");
        make_task_commit(&fx, "TASK-01", "refs/heads/target", "f1.txt", "1\n");

        let results = land_all_ready(&fx.ctx, &fx.cfg, true, false).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].task_id, "TASK-01");
        assert_eq!(results[0].outcome, MergeOutcomeKind::FastForward);
        assert_eq!(results[1].task_id, "TASK-02");
        assert_eq!(results[1].outcome, MergeOutcomeKind::Merged);
    }

    #[test]
    fn three_way_merge_reuses_disjoint_receipt_cache_with_zero_test_runs() {
        let mut fx = setup_fixture("cache-hit");
        let counter_file = fx.root.join("check-runs.log");
        fx.cfg.checks.push(CheckSpec {
            id: "pkg-a-check".to_string(),
            cwd: ".".to_string(),
            argv: vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("echo run >> '{}'", counter_file.display()),
            ],
            input_paths: vec!["pkg_a".to_string()],
            toolchain: Vec::new(),
            timeout_secs: 15,
        });

        let tip_a = make_task_commit(&fx, "TASK-A", "refs/heads/target", "pkg_a/a.txt", "a\n");
        let _tip_b = make_task_commit(&fx, "TASK-B", "refs/heads/target", "pkg_b/b.txt", "b\n");

        // Record receipt for TASK-A at finish time.
        let wt_a = task_worktree_path(&fx.ctx, &fx.cfg, "TASK-A");
        let tree_a = commit_tree_oid(&fx.ctx.git_common_dir, &tip_a).unwrap();
        let val =
            receipt::run_and_record_checks(&fx.ctx, &wt_a, &tree_a, &fx.cfg.checks, "TASK-A", false)
                .unwrap();
        assert!(val.passed);
        assert_eq!(val.ran, 1);

        // Land TASK-B first (target advances on disjoint pkg_b).
        let rb = land_task(&fx.ctx, &fx.cfg, "TASK-B", true, false).unwrap();
        assert_eq!(rb.outcome, MergeOutcomeKind::FastForward);

        // Land TASK-A via 3-way merge WITHOUT skip_checks: pkg_a tree OID is identical -> 0 runs!
        let ra = land_task(&fx.ctx, &fx.cfg, "TASK-A", false, false).unwrap();
        assert_eq!(ra.outcome, MergeOutcomeKind::Merged);
        assert_eq!(ra.checks_ran, 0);
        assert_eq!(ra.checks_cached, 1);
        assert!(!fx.ctx.flow_dir.join("check-worktree").exists());

        // Confirm check script ran strictly ONCE total (during TASK-A finish, never during land).
        let runs = fs::read_to_string(&counter_file).unwrap();
        assert_eq!(runs.lines().count(), 1);
    }

    #[test]
    fn three_way_merge_fails_cleanly_on_uncached_check_failure_and_removes_scratch_wt() {
        let mut fx = setup_fixture("check-fail");
        fx.cfg.checks.push(CheckSpec {
            id: "always-fail".to_string(),
            cwd: ".".to_string(),
            argv: vec![
                "sh".to_string(),
                "-c".to_string(),
                "echo intentional failure >&2; exit 2".to_string(),
            ],
            input_paths: Vec::new(),
            toolchain: Vec::new(),
            timeout_secs: 15,
        });

        make_task_commit(&fx, "TASK-1", "refs/heads/target", "a.txt", "a\n");
        make_task_commit(&fx, "TASK-2", "refs/heads/target", "b.txt", "b\n");

        // Land TASK-1 skipping checks so TASK-2 triggers a 3-way merge.
        let r1 = land_task(&fx.ctx, &fx.cfg, "TASK-1", true, false).unwrap();
        assert_eq!(r1.outcome, MergeOutcomeKind::FastForward);
        let target_before = git::rev_parse(&fx.ctx.git_common_dir, "refs/heads/target").unwrap();

        let r2 = land_task(&fx.ctx, &fx.cfg, "TASK-2", false, false).unwrap();
        assert_eq!(r2.outcome, MergeOutcomeKind::CheckFailed);
        assert_eq!(r2.checks_ran, 1);
        assert!(r2.detail.as_deref().unwrap_or("").contains("log:"));
        // Target unchanged and scratch check worktree cleaned up!
        assert_eq!(
            git::rev_parse(&fx.ctx.git_common_dir, "refs/heads/target").unwrap(),
            target_before
        );
        assert!(!fx.ctx.flow_dir.join("check-worktree").exists());
    }

    #[test]
    fn classify_risk_distinguishes_docs_standard_and_high() {
        assert_eq!(
            classify_risk(&[
                "README.md".to_string(),
                "docs/architecture.rst".to_string(),
                "CHANGELOG.txt".to_string(),
                "LICENSE-MIT".to_string(),
            ]),
            ("docs", 0)
        );
        assert_eq!(
            classify_risk(&["src/app.rs".to_string(), "README.md".to_string()]),
            ("standard", 1)
        );
        for sensitive in [
            "src/auth/login.rs",
            "pkg/security.go",
            "config/secret.yaml",
            "lib/crypto/hash.rs",
            "db/migrations/001.rs",
            ".github/workflows/ci.yml",
            "Cargo.toml",
            "Cargo.lock",
            "web/package.json",
            "web/package-lock.json",
            "Dockerfile",
            "db/schema.sql",
            "src/safeguards.rs",
            "src/lock.rs",
        ] {
            assert_eq!(
                classify_risk(&["README.md".to_string(), sensitive.to_string()]),
                ("high", 2),
                "expected high risk for {sensitive}"
            );
        }
    }

    #[test]
    fn pairwise_conflict_radar_and_land_provenance_notes() {
        let fx = setup_fixture("radar-prov");
        let tip1 = make_task_commit(&fx, "TASK-1", "refs/heads/target", "README.md", "one\n");
        let tip2 = make_task_commit(&fx, "TASK-2", "refs/heads/target", "README.md", "two\n");
        let tip3 = make_task_commit(&fx, "TASK-3", "refs/heads/target", "src/auth.rs", "auth\n");

        let pairs = detect_pairwise_conflicts(
            &fx.ctx.git_common_dir,
            &[
                ("TASK-1".to_string(), tip1.clone()),
                ("TASK-2".to_string(), tip2.clone()),
                ("TASK-3".to_string(), tip3.clone()),
            ],
        )
        .unwrap();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].task_a, "TASK-1");
        assert_eq!(pairs[0].task_b, "TASK-2");
        assert_eq!(pairs[0].files, vec!["README.md".to_string()]);

        // Land TASK-1 (FF, docs risk) and TASK-3 (3-way merge, high risk) and verify notes!
        let r1 = land_task(&fx.ctx, &fx.cfg, "TASK-1", true, false).unwrap();
        let c1 = r1.commit.unwrap();
        let n1 = git::read_provenance_note(&fx.ctx.git_common_dir, &c1)
            .unwrap()
            .expect("FF provenance note");
        assert_eq!(json::extract_string_field(&n1, "task_id").as_deref(), Some("TASK-1"));
        assert_eq!(json::extract_string_field(&n1, "risk_level").as_deref(), Some("docs"));
        assert_eq!(json::extract_u64_field(&n1, "changed_files_count"), Some(1));

        let r3 = land_task(&fx.ctx, &fx.cfg, "TASK-3", true, false).unwrap();
        let c3 = r3.commit.unwrap();
        let n3 = git::read_provenance_note(&fx.ctx.git_common_dir, &c3)
            .unwrap()
            .expect("3-way merge provenance note");
        assert_eq!(json::extract_string_field(&n3, "task_id").as_deref(), Some("TASK-3"));
        assert_eq!(json::extract_string_field(&n3, "outcome").as_deref(), Some("merged"));
        assert_eq!(json::extract_string_field(&n3, "risk_level").as_deref(), Some("high"));
    }

    #[test]
    fn classify_risk_handles_empty_docs_code_bypass_author_false_positive_and_new_high_patterns() {
        // Empty changed files -> "none" (NOT vacuous-truth "docs"!)
        assert_eq!(classify_risk(&[]), ("none", 0));

        // Pure prose docs (case-insensitive, including security/auth markdown docs) -> "docs"
        assert_eq!(
            classify_risk(&[
                "README.MD".to_string(),
                "docs/security/auth.md".to_string(),
                "docs/diagram.svg".to_string(),
            ]),
            ("docs", 0)
        );

        // Code inside `docs/` or `license.rs` MUST NOT bypass review as "docs"!
        for non_doc in [
            "docs/deploy.sh",
            "docs/server.rs",
            "src/docs/handler.ts",
            "src/license.rs",
            "src/author.rs",
        ] {
            assert_eq!(
                classify_risk(&[non_doc.to_string()]),
                ("standard", 1),
                "expected standard risk for {non_doc}"
            );
        }

        // Structural high-risk files (even inside docs/ or nested!)
        for high in [
            ".env",
            "apps/web/.env.production",
            "docs/.env",
            "docs/schema.sql",
            "docs/Dockerfile",
            "web/pnpm-lock.yaml",
            "web/yarn.lock",
            "go.mod",
            "go.sum",
            ".gitlab-ci.yml",
            ".husky/pre-commit",
            ".githooks/pre-push",
            "CODEOWNERS",
            "certs/server.pem",
            "certs/private.key",
            "docker-compose.yml",
        ] {
            assert_eq!(
                classify_risk(&[high.to_string()]),
                ("high", 2),
                "expected high risk for {high}"
            );
        }
    }

    #[test]
    fn conflict_radar_handles_same_commit_unrelated_histories_and_single_task_past_cap() {
        let fx = setup_fixture("radar-edge");
        let tip1 = make_task_commit(&fx, "A-01", "refs/heads/target", "README.md", "from A-01\n");
        let tip2 = make_task_commit(&fx, "Z-99", "refs/heads/target", "README.md", "from Z-99\n");

        // Identical commits must never report conflict
        let same = detect_pairwise_conflicts(
            &fx.ctx.git_common_dir,
            &[
                ("SAME-1".to_string(), tip1.clone()),
                ("SAME-2".to_string(), tip1.clone()),
            ],
        )
        .unwrap();
        assert!(same.is_empty());

        // Create an orphan/unrelated commit (no merge-base with target!)
        let tree_oid = commit_tree_oid(&fx.ctx.git_common_dir, &tip1).unwrap();
        let orphan_sha = git::commit_tree(&fx.ctx.git_common_dir, &tree_oid, &[], "orphan root")
            .unwrap();
        let orphan_pairs = detect_pairwise_conflicts(
            &fx.ctx.git_common_dir,
            &[
                ("A-01".to_string(), tip1.clone()),
                ("ORPHAN".to_string(), orphan_sha.clone()),
            ],
        )
        .unwrap();
        assert_eq!(orphan_pairs.len(), 1);
        assert_eq!(orphan_pairs[0].files, vec!["<unrelated histories>".to_string()]);

        // Orphan commit task_changed_files uses git diff-tree --root instead of diffing target!
        let target_sha = git::rev_parse(&fx.ctx.git_common_dir, "refs/heads/target")
            .unwrap()
            .unwrap();
        let orphan_files =
            task_changed_files(&fx.ctx.git_common_dir, &target_sha, &orphan_sha, None).unwrap();
        assert!(orphan_files.contains(&"README.md".to_string()));

        // Single-task O(N) conflict radar detects A-01 <-> Z-99 even with 35 peers!
        let mut peers = vec![("A-01".to_string(), tip1.clone())];
        for i in 2..=34 {
            peers.push((format!("M-{i:02}"), target_sha.clone()));
        }
        let single =
            detect_conflicts_for_task(&fx.ctx.git_common_dir, "Z-99", &tip2, &peers).unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].task_a, "A-01");
        assert_eq!(single[0].task_b, "Z-99");
        assert_eq!(single[0].files, vec!["README.md".to_string()]);
    }

    #[test]
    fn maybe_clean_preserves_lock_when_dirty_and_refuses_other_task_lock() {
        let fx = setup_fixture("clean-lock-order");
        let _tip = make_task_commit(&fx, "TASK-1", "refs/heads/target", "f.txt", "ok\n");
        let wt = task_worktree_path(&fx.ctx, &fx.cfg, "TASK-1");
        git::worktree_lock(&fx.ctx.git_common_dir, &wt, "yylo:TASK-1").unwrap();

        // Land TASK-1 without clean, then dirty the worktree.
        let r = land_task(&fx.ctx, &fx.cfg, "TASK-1", true, false).unwrap();
        assert_eq!(r.outcome, MergeOutcomeKind::FastForward);
        fs::write(wt.join("dirty.tmp"), "unsaved\n").unwrap();

        // Attempting clean MUST return false AND MUST NOT strip the yylo:TASK-1 lock!
        assert!(!maybe_clean_task_worktree(&fx.ctx, &fx.cfg, "TASK-1", true));
        assert!(wt.exists());
        let wts = git::worktree_list(&fx.ctx.git_common_dir).unwrap();
        let info = wts.iter().find(|w| git::same_path(&w.path, &wt)).unwrap();
        assert!(
            git::is_yylo_locked_for_task(info, "TASK-1"),
            "dirty worktree must keep its yylo:TASK-1 lock intact!"
        );

        // Clean the dirty file, switch lock to yylo:OTHER-TASK -> MUST refuse to unlock!
        fs::remove_file(wt.join("dirty.tmp")).unwrap();
        git::worktree_unlock(&fx.ctx.git_common_dir, &wt).unwrap();
        git::worktree_lock(&fx.ctx.git_common_dir, &wt, "yylo:OTHER-TASK").unwrap();
        assert!(!maybe_clean_task_worktree(&fx.ctx, &fx.cfg, "TASK-1", true));
        assert!(wt.exists(), "worktree locked by yylo:OTHER-TASK must NOT be cleaned for TASK-1");
    }
}
