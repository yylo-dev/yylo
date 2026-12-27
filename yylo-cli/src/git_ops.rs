use std::env;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::harness::handoff::{self, JsonVal};
use crate::harness::pi::format_unix_utc;
use crate::safeguards::{self, SafeguardDecision};
use crate::scope;
use crate::types::{Harness, ProjectContext, SafeguardsConfig, ScopePointer};
use crate::uuidv7;

pub const YYLO_HOOK_MARKER: &str = "# yylo-managed-hook";
const SYNC_MAX_TAIL_BYTES: usize = 4096;
const CHECKPOINT_REF_PREFIX: &str = "refs/yylo/checkpoints";
const SESSION_SYNC_REF_PREFIX: &str = "refs/yylo/sessions";

static SYNC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    pub raw: String,
}

impl GitVersion {
    /// `git merge-tree --write-tree` (zero-checkout conflict detection) requires Git >= 2.38.
    pub fn supports_merge_tree_write_tree(&self) -> bool {
        (self.major, self.minor) >= (2, 38)
    }
}

/// Detects the installed `git --version`. Returns `None` if `git` is missing or unparseable.
pub fn detect_git_version() -> Option<GitVersion> {
    let out = Command::new("git").arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    parse_git_version(&raw)
}

/// Parses a `git --version` output string such as `"git version 2.39.5 (Apple Git-154)"`.
pub fn parse_git_version(raw: &str) -> Option<GitVersion> {
    let trimmed = raw.trim();
    for tok in trimmed.split_whitespace() {
        let mut parts = tok.split('.');
        let major_str = parts.next()?;
        if !major_str.bytes().all(|b| b.is_ascii_digit()) || major_str.is_empty() {
            continue;
        }
        let Some(minor_str) = parts.next() else {
            continue;
        };
        let minor_digits: String = minor_str
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if minor_digits.is_empty() {
            continue;
        }
        let patch: u32 = parts
            .next()
            .map(|p| {
                let d: String = p.chars().take_while(|c| c.is_ascii_digit()).collect();
                d.parse::<u32>().unwrap_or(0)
            })
            .unwrap_or(0);
        let major = major_str.parse::<u32>().ok()?;
        let minor = minor_digits.parse::<u32>().ok()?;
        return Some(GitVersion {
            major,
            minor,
            patch,
            raw: trimmed.to_string(),
        });
    }
    None
}

fn require_git_repo(ctx: &ProjectContext) -> Result<&Path, String> {
    ctx.git_common_dir
        .as_deref()
        .ok_or_else(|| "not inside a git repository".to_string())
}

fn git_cmd_clean(repo_root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_root);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

/// Preserves `GIT_INDEX_FILE` / `GIT_DIR` when invoked inside a live Git hook
/// (so `git commit --only` / `git commit -a` inspects the exact staged transaction).
fn git_cmd_in_hook(repo_root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_root);
    cmd
}

fn run_git_capture(mut cmd: Command, desc: &str) -> Result<String, String> {
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run git ({desc}): {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("exit status {}", out.status)
        } else {
            stderr
        };
        return Err(format!("git {desc} failed: {detail}"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run_git_with_stdin(mut cmd: Command, input: &[u8], desc: &str) -> Result<String, String> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn git ({desc}): {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input)
            .map_err(|e| format!("failed to write stdin to git ({desc}): {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("failed to wait on git ({desc}): {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("exit status {}", out.status)
        } else {
            stderr
        };
        return Err(format!("git {desc} failed: {detail}"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn sanitize_scope_component(scope_key: &str) -> String {
    let cleaned: String = scope_key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "default".to_string()
    } else {
        cleaned
    }
}

fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(10)]
}

// ---------------------------------------------------------------------------
// #4 Instant Agent Time-Travel / Undo (checkpoint, undo, diff)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointInfo {
    pub ref_name: String,
    pub sha: String,
    pub timestamp: u64,
    pub subject: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointResult {
    pub ref_name: String,
    pub sha: String,
    pub scope_key: String,
    pub timestamp: u64,
    pub clean: bool,
    pub label: Option<String>,
}

fn apply_fallback_git_identity(cmd: &mut Command, repo_root: &Path) {
    let has_author_name = env::var_os("GIT_AUTHOR_NAME").is_some()
        || run_git_capture(
            {
                let mut c = git_cmd_clean(repo_root);
                c.args(["config", "--get", "user.name"]);
                c
            },
            "config user.name",
        )
        .is_ok_and(|s| !s.trim().is_empty());

    let has_author_email = env::var_os("GIT_AUTHOR_EMAIL").is_some()
        || run_git_capture(
            {
                let mut c = git_cmd_clean(repo_root);
                c.args(["config", "--get", "user.email"]);
                c
            },
            "config user.email",
        )
        .is_ok_and(|s| !s.trim().is_empty());

    if !has_author_name {
        cmd.env("GIT_AUTHOR_NAME", "yylo");
        if env::var_os("GIT_COMMITTER_NAME").is_none() {
            cmd.env("GIT_COMMITTER_NAME", "yylo");
        }
    }
    if !has_author_email {
        cmd.env("GIT_AUTHOR_EMAIL", "yylo@local");
        if env::var_os("GIT_COMMITTER_EMAIL").is_none() {
            cmd.env("GIT_COMMITTER_EMAIL", "yylo@local");
        }
    }
}

/// Creates a zero-disruption working-tree snapshot via `git stash create` (never modifying
/// `HEAD`, the index, or `git stash list`) and pins it at
/// `refs/yylo/checkpoints/<scope_key>/<unix_ts>`.
/// If the tracked working tree is clean, pins `HEAD` cleanly with `clean = true`.
pub fn create_checkpoint(
    ctx: &ProjectContext,
    scope_key: &str,
    label: Option<&str>,
) -> Result<CheckpointResult, String> {
    require_git_repo(ctx)?;
    let root = &ctx.project_root;

    let head_sha = run_git_capture(
        {
            let mut c = git_cmd_clean(root);
            c.args(["rev-parse", "--verify", "HEAD"]);
            c
        },
        "rev-parse HEAD",
    )
    .map_err(|_| "cannot create checkpoint before the initial commit (HEAD does not exist)".to_string())?
    .trim()
    .to_string();

    let clean_label = label
        .map(|s| s.trim().replace(['\n', '\r', '\0'], " "))
        .filter(|s| !s.is_empty());

    let stash_msg = match clean_label.as_deref() {
        Some(l) => format!("yylo checkpoint: {l}"),
        None => "yylo checkpoint".to_string(),
    };

    let stash_out = run_git_capture(
        {
            let mut c = git_cmd_clean(root);
            c.args(["stash", "create", &stash_msg]);
            apply_fallback_git_identity(&mut c, root);
            c
        },
        "stash create",
    )?;
    let stash_sha = stash_out.trim();

    let (sha, clean) = if stash_sha.is_empty() {
        (head_sha, true)
    } else {
        (stash_sha.to_string(), false)
    };

    let scope_comp = sanitize_scope_component(scope_key);
    let existing = list_checkpoints(ctx, &scope_comp)?;
    let mut ts = scope::unix_now_secs();
    if let Some(latest) = existing.first() {
        if ts <= latest.timestamp {
            ts = latest.timestamp.saturating_add(1);
        }
    }

    // Use atomic create-only `update-ref <ref> <sha> ""` (empty oldvalue works for both SHA-1
    // and SHA-256 repos) so concurrent or same-second checkpoint creations never overwrite a ref.
    let mut full_ref = String::new();
    let mut last_err = String::new();
    let mut created = false;
    for _ in 0..32 {
        full_ref = format!("{CHECKPOINT_REF_PREFIX}/{scope_comp}/{ts}");
        match run_git_capture(
            {
                let mut c = git_cmd_clean(root);
                c.args(["update-ref", "-m", &stash_msg, &full_ref, &sha, ""]);
                c
            },
            "update-ref checkpoint",
        ) {
            Ok(_) => {
                created = true;
                break;
            }
            Err(e) => {
                last_err = e;
                ts = ts.saturating_add(1);
            }
        }
    }
    if !created {
        return Err(last_err);
    }

    Ok(CheckpointResult {
        ref_name: full_ref,
        sha,
        scope_key: scope_comp,
        timestamp: ts,
        clean,
        label: clean_label,
    })
}

/// Lists saved checkpoints for `scope_key`, sorted newest-first.
pub fn list_checkpoints(
    ctx: &ProjectContext,
    scope_key: &str,
) -> Result<Vec<CheckpointInfo>, String> {
    require_git_repo(ctx)?;
    let scope_comp = sanitize_scope_component(scope_key);
    let prefix = format!("{CHECKPOINT_REF_PREFIX}/{scope_comp}/");

    let out = run_git_capture(
        {
            let mut c = git_cmd_clean(&ctx.project_root);
            c.args([
                "for-each-ref",
                "--format=%(refname)\t%(objectname)\t%(committerdate:unix)\t%(subject)",
                &prefix,
            ]);
            c
        },
        "for-each-ref checkpoints",
    )?;

    let mut items = Vec::new();
    for line in out.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut cols = line.splitn(4, '\t');
        let ref_name = cols.next().unwrap_or("").trim().to_string();
        let sha = cols.next().unwrap_or("").trim().to_string();
        let commit_ts = cols
            .next()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let subject = cols.next().unwrap_or("").trim().to_string();
        if ref_name.is_empty() || sha.is_empty() {
            continue;
        }
        let ts = ref_name
            .rsplit('/')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(commit_ts);
        items.push(CheckpointInfo {
            ref_name,
            sha,
            timestamp: ts,
            subject,
        });
    }

    items.sort_by(|a, b| {
        b.timestamp
            .cmp(&a.timestamp)
            .then_with(|| b.ref_name.cmp(&a.ref_name))
    });
    Ok(items)
}

fn is_safe_checkpoint_component(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.starts_with('-')
        && !s.starts_with('.')
        && !s.ends_with('.')
        && !s.to_ascii_lowercase().ends_with(".lock")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn resolve_target_checkpoint(
    ctx: &ProjectContext,
    scope_key: &str,
    target_ref: Option<&str>,
) -> Result<CheckpointInfo, String> {
    let scope_comp = sanitize_scope_component(scope_key);
    if let Some(raw) = target_ref {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || trimmed.starts_with('/')
            || trimmed.contains("..")
            || trimmed.contains("@{")
            || trimmed.bytes().any(|b| {
                b < 0x20
                    || b == 0x7f
                    || b.is_ascii_whitespace()
                    || matches!(b, b'^' | b'~' | b':' | b'*' | b'?' | b'[' | b'\\')
            })
        {
            return Err(format!("invalid checkpoint ref '{raw}'"));
        }

        // Strict checkpoint namespace enforcement: `--ref` may ONLY resolve an actual checkpoint
        // pinned under `refs/yylo/checkpoints/` (never arbitrary branches, `HEAD~1`, or other refs).
        let candidate_ref: Option<String> = if let Some(rest) =
            trimmed.strip_prefix(&format!("{CHECKPOINT_REF_PREFIX}/"))
        {
            let mut parts = rest.split('/');
            match (parts.next(), parts.next(), parts.next()) {
                (Some(sc), Some(ts), None)
                    if is_safe_checkpoint_component(sc)
                        && !ts.is_empty()
                        && ts.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    Some(trimmed.to_string())
                }
                _ => {
                    return Err(format!(
                        "invalid checkpoint ref '{raw}': expected {CHECKPOINT_REF_PREFIX}/<scope>/<timestamp>"
                    ));
                }
            }
        } else if trimmed.starts_with("refs/") {
            return Err(format!(
                "invalid checkpoint ref '{raw}': must be under '{CHECKPOINT_REF_PREFIX}/'"
            ));
        } else if trimmed.bytes().all(|b| b.is_ascii_digit()) {
            Some(format!("{CHECKPOINT_REF_PREFIX}/{scope_comp}/{trimmed}"))
        } else if let Some((sc, ts)) = trimmed.split_once('/') {
            if is_safe_checkpoint_component(sc)
                && !ts.is_empty()
                && ts.bytes().all(|b| b.is_ascii_digit())
            {
                Some(format!("{CHECKPOINT_REF_PREFIX}/{sc}/{ts}"))
            } else {
                return Err(format!(
                    "invalid checkpoint ref '{raw}': expected <timestamp>, <scope>/<timestamp>, or {CHECKPOINT_REF_PREFIX}/<scope>/<timestamp>"
                ));
            }
        } else if (7..=64).contains(&trimmed.len())
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
        {
            // Allow an unambiguous hex SHA prefix ONLY if it matches a real pinned checkpoint ref.
            let lower_prefix = trimmed.to_ascii_lowercase();
            let all_out = run_git_capture(
                {
                    let mut c = git_cmd_clean(&ctx.project_root);
                    c.args([
                        "for-each-ref",
                        "--format=%(refname)\t%(objectname)\t%(committerdate:unix)\t%(subject)",
                        &format!("{CHECKPOINT_REF_PREFIX}/"),
                    ]);
                    c
                },
                "for-each-ref all checkpoints",
            )?;
            let mut matches: Vec<CheckpointInfo> = Vec::new();
            for line in all_out.lines() {
                let mut cols = line.splitn(4, '\t');
                let ref_name = cols.next().unwrap_or("").trim().to_string();
                let sha = cols.next().unwrap_or("").trim().to_string();
                let commit_ts = cols
                    .next()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                let subject = cols.next().unwrap_or("").trim().to_string();
                if sha.to_ascii_lowercase().starts_with(&lower_prefix) {
                    let ts = ref_name
                        .rsplit('/')
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(commit_ts);
                    matches.push(CheckpointInfo {
                        ref_name,
                        sha,
                        timestamp: ts,
                        subject,
                    });
                }
            }
            if matches.is_empty() {
                return Err(format!("checkpoint ref '{raw}' not found"));
            }
            if matches.len() > 1 {
                return Err(format!(
                    "ambiguous checkpoint sha '{raw}': matches {} checkpoints (pass full ref from 'yy undo --list')",
                    matches.len()
                ));
            }
            return Ok(matches.into_iter().next().unwrap());
        } else {
            return Err(format!(
                "invalid checkpoint ref '{raw}': must be a checkpoint ref under '{CHECKPOINT_REF_PREFIX}/' (use 'yy undo --list')"
            ));
        };

        let candidate = candidate_ref.unwrap();
        let sha = run_git_capture(
            {
                let mut c = git_cmd_clean(&ctx.project_root);
                c.args(["show-ref", "--verify", "--hash", "--", &candidate]);
                c
            },
            "show-ref checkpoint",
        )
        .map_err(|_| format!("checkpoint ref '{raw}' not found"))?
        .trim()
        .to_string();

        let subject = run_git_capture(
            {
                let mut c = git_cmd_clean(&ctx.project_root);
                c.args(["log", "-1", "--format=%s", &sha]);
                c
            },
            "log checkpoint subject",
        )
        .unwrap_or_default()
        .trim()
        .to_string();

        let ts = candidate
            .rsplit('/')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        return Ok(CheckpointInfo {
            ref_name: candidate,
            sha,
            timestamp: ts,
            subject,
        });
    }

    let list = list_checkpoints(ctx, &scope_comp)?;
    list.into_iter().next().ok_or_else(|| {
        format!(
            "no checkpoints found for scope '{scope_comp}' (create one with 'yy checkpoint')"
        )
    })
}

/// Previews restoring a checkpoint (`--dry-run`) using `git diff --stat HEAD <checkpoint>`.
pub fn preview_undo(
    ctx: &ProjectContext,
    scope_key: &str,
    target_ref: Option<&str>,
) -> Result<String, String> {
    require_git_repo(ctx)?;
    let ckpt = resolve_target_checkpoint(ctx, scope_key, target_ref)?;
    let root = &ctx.project_root;

    let head_diff = run_git_capture(
        {
            let mut c = git_cmd_clean(root);
            c.args(["diff", "--stat", "HEAD", &ckpt.sha]);
            c
        },
        "diff --stat HEAD checkpoint",
    )?;

    let worktree_diff = run_git_capture(
        {
            let mut c = git_cmd_clean(root);
            c.args(["diff", "--stat", &ckpt.sha]);
            c
        },
        "diff --stat checkpoint worktree",
    )?;

    let mut out = String::new();
    out.push_str(&format!(
        "Dry run — checkpoint {} ({})\n",
        ckpt.ref_name,
        short_sha(&ckpt.sha)
    ));
    out.push_str("\nCheckpoint delta vs HEAD (git diff --stat HEAD <checkpoint>):\n");
    if head_diff.trim().is_empty() {
        out.push_str("  (checkpoint matches HEAD)\n");
    } else {
        out.push_str(&head_diff);
    }

    if !worktree_diff.trim().is_empty() {
        out.push_str("\nCurrent working tree delta vs checkpoint:\n");
        out.push_str(&worktree_diff);
    }
    out.push_str("\nRun 'yy undo --apply' to restore this checkpoint (HEAD stays untouched).\n");
    Ok(out)
}

/// Safely restores a checkpoint's tracked working-tree contents without moving `HEAD`
/// or touching untracked files.
///
/// Uses a 3-step Git plumbing sequence so newly staged files and files deleted in the
/// checkpoint are cleanly removed, deleted/modified worktree files are faithfully restored
/// (even when the index entry already matched `<ckpt>`), and `HEAD` remains untouched.
pub fn apply_undo(
    ctx: &ProjectContext,
    scope_key: &str,
    target_ref: Option<&str>,
) -> Result<CheckpointInfo, String> {
    require_git_repo(ctx)?;
    let ckpt = resolve_target_checkpoint(ctx, scope_key, target_ref)?;
    let root = &ctx.project_root;

    let tree_files = run_git_capture(
        {
            let mut c = git_cmd_clean(root);
            c.args(["ls-tree", "-r", "--name-only", &ckpt.sha]);
            c
        },
        "ls-tree checkpoint",
    )?;

    // 1. Update index + worktree to exact `<ckpt>` tree (removes files staged after checkpoint
    //    and files deleted in `<ckpt>`, handles empty trees, and preserves untracked files).
    run_git_capture(
        {
            let mut c = git_cmd_clean(root);
            c.args(["read-tree", "--reset", "-u", &ckpt.sha]);
            c
        },
        "read-tree --reset -u checkpoint",
    )?;

    // 2. Force-materialize every file in `<ckpt>` into the worktree (catches worktree-only edits
    //    or deletions whose index blob OID already matched `<ckpt>`).
    if !tree_files.trim().is_empty() {
        run_git_capture(
            {
                let mut c = git_cmd_clean(root);
                c.args(["checkout-index", "--all", "--force"]);
                c
            },
            "checkout-index checkpoint",
        )?;
    }

    // 3. Reset index back to HEAD (mixed) so HEAD is untouched and restored edits appear cleanly in worktree.
    run_git_capture(
        {
            let mut c = git_cmd_clean(root);
            c.args(["reset", "--mixed", "--quiet", "HEAD"]);
            c
        },
        "reset --mixed HEAD",
    )?;

    Ok(ckpt)
}

/// Runs `git diff [--stat]` against the latest checkpoint for `scope_key`, or `HEAD` if none exists.
pub fn diff_against_latest_checkpoint(
    ctx: &ProjectContext,
    scope_key: &str,
    stat: bool,
) -> Result<(String, String), String> {
    require_git_repo(ctx)?;
    let latest = list_checkpoints(ctx, scope_key)?.into_iter().next();
    let (base_ref, base_label) = match latest {
        Some(c) => (c.sha, c.ref_name),
        None => {
            run_git_capture(
                {
                    let mut c = git_cmd_clean(&ctx.project_root);
                    c.args(["rev-parse", "--verify", "HEAD"]);
                    c
                },
                "rev-parse HEAD",
            )
            .map_err(|_| {
                "cannot diff before the initial commit (HEAD does not exist)".to_string()
            })?;
            ("HEAD".to_string(), "HEAD".to_string())
        }
    };

    let diff_out = run_git_capture(
        {
            let mut c = git_cmd_clean(&ctx.project_root);
            c.arg("diff");
            if stat {
                c.arg("--stat");
            }
            c.arg(&base_ref);
            c
        },
        "diff",
    )?;

    Ok((base_label, diff_out))
}

pub fn format_checkpoint_json(res: &CheckpointResult) -> String {
    let mut out = String::with_capacity(256);
    out.push('{');
    out.push_str("\"ref\":");
    push_json_str(&mut out, &res.ref_name);
    out.push_str(",\"sha\":");
    push_json_str(&mut out, &res.sha);
    out.push_str(",\"scope\":");
    push_json_str(&mut out, &res.scope_key);
    out.push_str(&format!(",\"timestamp\":{}", res.timestamp));
    out.push_str(&format!(",\"clean\":{}", if res.clean { "true" } else { "false" }));
    out.push_str(",\"label\":");
    match res.label.as_deref() {
        Some(l) => push_json_str(&mut out, l),
        None => out.push_str("null"),
    }
    out.push('}');
    out
}

// ---------------------------------------------------------------------------
// #5 Cross-Machine Parked Session Sync (sync push / sync pull)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPushResult {
    pub ref_name: String,
    pub git_ref: String,
    pub commit_sha: String,
    pub payload_bytes: usize,
    pub pushed_remote: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPullResult {
    pub ref_name: String,
    pub git_ref: String,
    pub synced_path: PathBuf,
    pub pointer: ScopePointer,
    pub fetched_remote: Option<String>,
}

/// Validates a Git remote name against option injection, local path abuse, refspec syntax,
/// glob/rev metacharacters, whitespace, and control chars.
pub fn validate_remote_name(remote: &str) -> Result<(), String> {
    if remote.is_empty() || remote.trim().is_empty() {
        return Err("remote name cannot be empty".to_string());
    }
    if remote.starts_with('-')
        || remote.starts_with('/')
        || remote.starts_with('.')
        || remote.starts_with('~')
    {
        return Err(format!(
            "invalid remote name '{remote}': cannot start with '-', '/', '.', or '~'"
        ));
    }
    if remote.ends_with('/')
        || remote.ends_with('.')
        || remote.to_ascii_lowercase().ends_with(".lock")
    {
        return Err(format!(
            "invalid remote name '{remote}': cannot end with '/', '.', or '.lock'"
        ));
    }
    if remote.contains(':')
        || remote.contains("..")
        || remote.contains("//")
        || remote.contains("@{")
        || remote.bytes().any(|b| {
            b < 0x20
                || b == 0x7f
                || b.is_ascii_whitespace()
                || matches!(b, b'\\' | b'?' | b'*' | b'[' | b']' | b'^' | b'~')
        })
    {
        return Err(format!(
            "invalid remote name '{remote}': contains forbidden characters"
        ));
    }
    Ok(())
}

fn verify_configured_remote(repo_root: &Path, remote: &str) -> Result<(), String> {
    let url = run_git_capture(
        {
            let mut c = git_cmd_clean(repo_root);
            c.args(["remote", "get-url", "--", remote]);
            c
        },
        "remote get-url",
    )
    .map_err(|_| format!("remote '{remote}' is not configured in this repository"))?
    .trim()
    .to_string();

    let lower = url.to_ascii_lowercase();
    if lower.starts_with("ext::") || lower.starts_with("fd::") {
        return Err(format!(
            "refusing to use unsafe remote transport for '{remote}'"
        ));
    }
    Ok(())
}

/// Exports a parked local session `@<name>` into a secret-redacted orphan Git commit pinned at
/// `refs/yylo/sessions/<name>`. Only pushes to `<remote>` when `push_remote == true`.
pub fn sync_push(
    ctx: &ProjectContext,
    raw_ref: &str,
    push_remote: bool,
    remote: &str,
) -> Result<SyncPushResult, String> {
    require_git_repo(ctx)?;
    let name = scope::validate_ref_name(raw_ref)?;
    validate_remote_name(remote)?;

    let ref_path = scope::ref_file_path(ctx, &name)?;
    let ptr = scope::read_pointer(&ref_path)?.ok_or_else(|| {
        format!(
            "parked session '@{name}' not found (park one first with 'yy @{name}' or 'yy fork @{name}')"
        )
    })?;

    if ptr.session_path.is_empty()
        || ptr.session_path == "agy:verified"
        || ptr.session_path == "codex:verified"
    {
        return Err(format!(
            "parked session '@{name}' has no local transcript file to sync"
        ));
    }
    let session_file = Path::new(&ptr.session_path);
    if !session_file.is_file() {
        return Err(format!(
            "parked session '@{name}' transcript file does not exist: {}",
            session_file.display()
        ));
    }

    let root = &ctx.project_root;
    if push_remote {
        verify_configured_remote(root, remote)?;
    }

    let raw_tail = handoff::extract_handoff_tail(session_file, SYNC_MAX_TAIL_BYTES)?;
    // Defensive second pass guarantees zero raw secrets ever reach the Git object DB.
    let safe_tail = handoff::redact_secrets(&raw_tail);
    let payload = build_synced_jsonl(&name, &ptr, &safe_tail);
    let blob_sha = run_git_with_stdin(
        {
            let mut c = git_cmd_clean(root);
            c.args(["hash-object", "-w", "--stdin"]);
            c
        },
        payload.as_bytes(),
        "hash-object",
    )?
    .trim()
    .to_string();

    let tree_entry = format!("100644 blob {blob_sha}\tsession.jsonl\n");
    let tree_sha = run_git_with_stdin(
        {
            let mut c = git_cmd_clean(root);
            c.arg("mktree");
            c
        },
        tree_entry.as_bytes(),
        "mktree",
    )?
    .trim()
    .to_string();

    let commit_msg = format!("yylo sync: @{name}");
    let commit_sha = run_git_capture(
        {
            let mut c = git_cmd_clean(root);
            c.args(["commit-tree", &tree_sha, "-m", &commit_msg]);
            if env::var_os("GIT_AUTHOR_NAME").is_none() {
                c.env("GIT_AUTHOR_NAME", "yylo");
            }
            if env::var_os("GIT_AUTHOR_EMAIL").is_none() {
                c.env("GIT_AUTHOR_EMAIL", "yylo@local");
            }
            if env::var_os("GIT_COMMITTER_NAME").is_none() {
                c.env("GIT_COMMITTER_NAME", "yylo");
            }
            if env::var_os("GIT_COMMITTER_EMAIL").is_none() {
                c.env("GIT_COMMITTER_EMAIL", "yylo@local");
            }
            c
        },
        "commit-tree",
    )?
    .trim()
    .to_string();

    let git_ref = format!("{SESSION_SYNC_REF_PREFIX}/{name}");
    run_git_capture(
        {
            let mut c = git_cmd_clean(root);
            c.args(["update-ref", "-m", &commit_msg, &git_ref, &commit_sha]);
            c
        },
        "update-ref session",
    )?;

    let pushed_remote = if push_remote {
        let refspec = format!("{git_ref}:{git_ref}");
        run_git_capture(
            {
                let mut c = git_cmd_clean(root);
                c.args(["push", "--", remote, &refspec]);
                c
            },
            "push session ref",
        )?;
        Some(remote.to_string())
    } else {
        None
    };

    Ok(SyncPushResult {
        ref_name: name,
        git_ref,
        commit_sha,
        payload_bytes: payload.len(),
        pushed_remote,
    })
}

/// Imports a redacted session snapshot from `refs/yylo/sessions/<name>` (optionally fetching
/// from `<remote>` when `fetch_remote == true`), writes it to a `0o600` file at
/// `<state_dir>/synced/<name>.jsonl`, and atomically writes `refs/<name>`.
pub fn sync_pull(
    ctx: &ProjectContext,
    raw_ref: &str,
    fetch_remote: bool,
    remote: &str,
) -> Result<SyncPullResult, String> {
    require_git_repo(ctx)?;
    let name = scope::validate_ref_name(raw_ref)?;
    validate_remote_name(remote)?;

    let root = &ctx.project_root;
    let git_ref = format!("{SESSION_SYNC_REF_PREFIX}/{name}");

    let fetched_remote = if fetch_remote {
        verify_configured_remote(root, remote)?;
        let refspec = format!("{git_ref}:{git_ref}");
        run_git_capture(
            {
                let mut c = git_cmd_clean(root);
                c.args(["fetch", "--", remote, &refspec]);
                c
            },
            "fetch session ref",
        )?;
        Some(remote.to_string())
    } else {
        None
    };

    let raw_jsonl = run_git_capture(
        {
            let mut c = git_cmd_clean(root);
            c.args(["show", &format!("{git_ref}:session.jsonl")]);
            c
        },
        "show synced session",
    )
    .map_err(|_| {
        format!(
            "synced session ref '{git_ref}' not found locally (pass '--fetch' to fetch from '{remote}')"
        )
    })?;

    let synced_dir = ctx.state_dir.join("synced");
    if let Ok(meta) = fs::symlink_metadata(&synced_dir) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to write synced session through symlinked directory '{}'",
                synced_dir.display()
            ));
        }
    }
    let synced_path = synced_dir.join(format!("{name}.jsonl"));
    write_private_file_atomic(&synced_path, raw_jsonl.as_bytes())?;

    let meta = parse_synced_header(&raw_jsonl);
    let session_id = meta.session_id.unwrap_or_else(uuidv7::new_id);
    let ptr = ScopePointer {
        harness: meta.harness,
        session_id,
        session_path: synced_path.to_string_lossy().into_owned(),
        model: meta.model,
        thinking: meta.thinking,
        live: meta.live,
        pi_ui: meta.pi_ui,
        updated_at: scope::unix_now_secs(),
        ref_name: Some(name.clone()),
    };

    let ref_path = scope::ref_file_path(ctx, &name)?;
    scope::write_pointer_atomic(&ref_path, &ptr)?;

    Ok(SyncPullResult {
        ref_name: name,
        git_ref,
        synced_path,
        pointer: ptr,
        fetched_remote,
    })
}

fn build_synced_jsonl(name: &str, ptr: &ScopePointer, safe_tail: &str) -> String {
    let ts_iso = format_unix_utc(ptr.updated_at);
    let mut out = String::with_capacity(safe_tail.len() + 256);

    // Line 1: Pi v3 compatible session header + compact yylo_sync metadata
    out.push_str("{\"type\":\"session\",\"version\":3,\"id\":");
    push_json_str(&mut out, &ptr.session_id);
    out.push_str(",\"timestamp\":");
    push_json_str(&mut out, &ts_iso);
    out.push_str(",\"cwd\":\"synced\",\"yylo_sync\":{\"version\":1,\"ref\":");
    push_json_str(&mut out, name);
    out.push_str(",\"harness\":");
    push_json_str(&mut out, ptr.harness.as_str());
    out.push_str(",\"model\":");
    match ptr.model.as_deref() {
        Some(m) if !m.is_empty() => push_json_str(&mut out, m),
        _ => out.push_str("null"),
    }
    out.push_str(",\"thinking\":");
    match ptr.thinking.as_deref() {
        Some(t) if !t.is_empty() => push_json_str(&mut out, t),
        _ => out.push_str("null"),
    }
    out.push_str(&format!(
        ",\"live\":{},\"pi_ui\":{},\"updated_at\":{}",
        if ptr.live { "true" } else { "false" },
        if ptr.pi_ui { "true" } else { "false" },
        ptr.updated_at
    ));
    out.push_str("}}\n");

    // Subsequent lines: valid Pi v3 tree message turns (with unique `id`, chained `parentId`,
    // ISO-8601 `timestamp`, and assistant content block arrays) so both `pi 1.10.0 --session`
    // and cross-harness `extract_handoff_tail` reconstruct every single turn seamlessly.
    let ts_ms = ptr.updated_at.saturating_mul(1000);
    let mut prev_id: Option<String> = None;
    let mut seq = 0usize;
    for line in safe_tail.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        seq += 1;
        let entry_id = format!("s{seq:04}");
        let (role, content) = if let Some(rest) = trimmed.strip_prefix("[user] ") {
            ("user", rest)
        } else if let Some(rest) = trimmed.strip_prefix("[assistant] ") {
            ("assistant", rest)
        } else {
            ("user", trimmed)
        };
        out.push_str("{\"type\":\"message\",\"id\":");
        push_json_str(&mut out, &entry_id);
        out.push_str(",\"parentId\":");
        match prev_id.as_deref() {
            Some(pid) => push_json_str(&mut out, pid),
            None => out.push_str("null"),
        }
        out.push_str(",\"timestamp\":");
        push_json_str(&mut out, &ts_iso);
        out.push_str(",\"message\":{\"role\":");
        push_json_str(&mut out, role);
        out.push_str(",\"content\":");
        if role == "assistant" {
            out.push_str("[{\"type\":\"text\",\"text\":");
            push_json_str(&mut out, content);
            out.push_str("}]");
        } else {
            push_json_str(&mut out, content);
        }
        out.push_str(&format!(",\"timestamp\":{ts_ms}}}}}\n"));
        prev_id = Some(entry_id);
    }

    out
}

struct SyncedHeaderMeta {
    harness: Harness,
    session_id: Option<String>,
    model: Option<String>,
    thinking: Option<String>,
    live: bool,
    pi_ui: bool,
}

fn parse_synced_header(jsonl: &str) -> SyncedHeaderMeta {
    let mut meta = SyncedHeaderMeta {
        harness: Harness::Pi,
        session_id: None,
        model: None,
        thinking: None,
        live: true,
        pi_ui: false,
    };

    let Some(first_line) = jsonl.lines().find(|l| !l.trim().is_empty()) else {
        return meta;
    };
    let Some(root) = handoff::parse_json(first_line) else {
        return meta;
    };

    if let Some(id) = root
        .get("id")
        .and_then(JsonVal::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('\\'))
    {
        meta.session_id = Some(id.to_string());
    }
    if let Some(sync) = root.get("yylo_sync") {
        if let Some(h) = sync
            .get("harness")
            .and_then(JsonVal::as_str)
            .and_then(Harness::parse)
        {
            meta.harness = h;
        }
        if let Some(m) = sync
            .get("model")
            .and_then(JsonVal::as_str)
            .filter(|s| !s.is_empty())
        {
            meta.model = Some(m.to_string());
        }
        if let Some(t) = sync
            .get("thinking")
            .and_then(JsonVal::as_str)
            .filter(|s| !s.is_empty())
        {
            meta.thinking = Some(t.to_string());
        }
        if let Some(live) = sync.get("live").and_then(JsonVal::as_bool) {
            meta.live = live;
        }
        if let Some(pi_ui) = sync.get("pi_ui").and_then(JsonVal::as_bool) {
            meta.pi_ui = pi_ui;
        }
    }

    meta
}

fn write_private_file_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    scope::create_private_dir_all(parent).map_err(|e| {
        format!(
            "failed to create directory {}: {e}",
            parent.display()
        )
    })?;

    let pid = std::process::id();
    let (mut file, tmp_path) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = SYNC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".tmp.sync.{pid}.{seq}"));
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
                        "failed to create temp file {}: {e}",
                        candidate.display()
                    ));
                }
            }
        }
        created.ok_or_else(|| format!("exhausted temp file names for {}", path.display()))?
    };

    if let Err(e) = file
        .write_all(content)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_data())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to write {}: {e}", tmp_path.display()));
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

// ---------------------------------------------------------------------------
// #6 Native Git Hooks as Zero-Token Deterministic Safeguards
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookStatus {
    Managed,
    Custom,
    Missing,
}

impl HookStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "ok (yylo-managed)",
            Self::Custom => "custom (unmanaged)",
            Self::Missing => "not installed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookInstallReport {
    pub hooks_dir: PathBuf,
    pub installed: Vec<String>,
    pub updated: Vec<String>,
    pub skipped: Vec<String>,
}

/// Resolves the effective Git hooks directory, respecting linked worktrees AND `core.hooksPath`
/// (local or global) via `git rev-parse --git-path hooks`, falling back to `<git_common_dir>/hooks`.
pub fn resolve_hooks_dir(ctx: &ProjectContext) -> Option<PathBuf> {
    let common = ctx.git_common_dir.as_deref()?;
    if let Ok(raw) = run_git_capture(
        {
            let mut c = git_cmd_clean(&ctx.project_root);
            c.args(["rev-parse", "--git-path", "hooks"]);
            c
        },
        "rev-parse --git-path hooks",
    ) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            return Some(if p.is_absolute() {
                p
            } else {
                ctx.project_root.join(p)
            });
        }
    }
    Some(common.join("hooks"))
}

/// Inspects effective Git `pre-commit` and `pre-push` hook status (honoring `core.hooksPath`).
pub fn inspect_hook_status(ctx: &ProjectContext) -> Option<(HookStatus, HookStatus, PathBuf)> {
    let hooks_dir = resolve_hooks_dir(ctx)?;
    let pre_commit = classify_hook_file(&hooks_dir.join("pre-commit"));
    let pre_push = classify_hook_file(&hooks_dir.join("pre-push"));
    Some((pre_commit, pre_push, hooks_dir))
}

fn classify_hook_file(path: &Path) -> HookStatus {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return HookStatus::Missing;
    };
    if meta.file_type().is_symlink() {
        return HookStatus::Custom;
    }
    match fs::read_to_string(path) {
        Ok(content) => {
            if content.contains(YYLO_HOOK_MARKER) {
                HookStatus::Managed
            } else {
                HookStatus::Custom
            }
        }
        Err(_) => HookStatus::Custom,
    }
}

fn write_hook_file_atomic(hook_path: &Path, content: &[u8]) -> Result<(), String> {
    let parent = match hook_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let pid = std::process::id();
    let (mut file, tmp_path) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = SYNC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".tmp.yylo-hook.{pid}.{seq}"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o755);
            }
            match opts.open(&candidate) {
                Ok(f) => {
                    created = Some((f, candidate));
                    break;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "failed to create temp hook '{}': {e}",
                        candidate.display()
                    ));
                }
            }
        }
        created.ok_or_else(|| format!("exhausted temp file names for '{}'", hook_path.display()))?
    };

    if let Err(e) = file
        .write_all(content)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_data())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to write git hook '{}': {e}", tmp_path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = file.set_permissions(fs::Permissions::from_mode(0o755)) {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "failed to chmod +x git hook '{}': {e}",
                tmp_path.display()
            ));
        }
    }
    drop(file);

    // Atomic rename replaces even an existing symlink cleanly without writing through its target.
    if let Err(e) = fs::rename(&tmp_path, hook_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to install git hook '{}': {e}",
            hook_path.display()
        ));
    }
    Ok(())
}

/// Installs thin executable `pre-commit` and `pre-push` hooks under the repo's effective
/// Git hooks directory (respecting linked worktrees and `core.hooksPath`).
/// Never overwrites an existing non-YYLO hook or symlink unless `force == true`.
pub fn install_git_hooks(ctx: &ProjectContext, force: bool) -> Result<HookInstallReport, String> {
    require_git_repo(ctx)?;
    let hooks_dir = resolve_hooks_dir(ctx)
        .ok_or_else(|| "not inside a git repository".to_string())?;
    fs::create_dir_all(&hooks_dir).map_err(|e| {
        format!(
            "failed to create hooks directory '{}': {e}",
            hooks_dir.display()
        )
    })?;

    let fallback_exe = env::current_exe()
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok())
        .filter(|s| !s.is_empty() && !s.bytes().any(|b| b < 0x20 || b == 0x7f));

    let mut report = HookInstallReport {
        hooks_dir: hooks_dir.clone(),
        installed: Vec::new(),
        updated: Vec::new(),
        skipped: Vec::new(),
    };

    for hook_name in ["pre-commit", "pre-push"] {
        let hook_path = hooks_dir.join(hook_name);
        let meta = fs::symlink_metadata(&hook_path).ok();
        let existed = meta.is_some();
        if let Some(m) = meta {
            let is_managed = !m.file_type().is_symlink()
                && fs::read_to_string(&hook_path)
                    .map(|c| c.contains(YYLO_HOOK_MARKER))
                    .unwrap_or(false);
            if !is_managed && !force {
                report.skipped.push(hook_name.to_string());
                continue;
            }
        }

        let script = render_hook_script(hook_name, fallback_exe.as_deref());
        write_hook_file_atomic(&hook_path, script.as_bytes())?;

        if existed {
            report.updated.push(hook_name.to_string());
        } else {
            report.installed.push(hook_name.to_string());
        }
    }

    Ok(report)
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn render_hook_script(hook_name: &str, fallback_exe: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str("#!/bin/sh\n");
    out.push_str(&format!("{YYLO_HOOK_MARKER} ({hook_name})\n"));
    out.push_str("set -e\n");
    out.push_str("if command -v yylo >/dev/null 2>&1; then\n");
    out.push_str(&format!("    exec yylo hook {hook_name} \"$@\"\n"));
    if let Some(exe) = fallback_exe {
        let q = shell_single_quote(exe);
        out.push_str(&format!("elif [ -x {q} ]; then\n"));
        out.push_str(&format!("    exec {q} hook {hook_name} \"$@\"\n"));
    }
    out.push_str("elif command -v yy >/dev/null 2>&1; then\n");
    out.push_str(&format!("    exec yy hook {hook_name} \"$@\"\n"));
    out.push_str("else\n");
    out.push_str(&format!(
        "    echo \"yylo: warning: 'yylo' not found on PATH; skipping {hook_name} safeguard\" >&2\n"
    ));
    out.push_str("    exit 0\n");
    out.push_str("fi\n");
    out
}

/// Scans staged file paths against `cfg.deny_paths` and staged added lines for secrets.
/// Returns a list of human-readable violation strings (empty means commit is allowed).
pub fn run_pre_commit(ctx: &ProjectContext, cfg: &SafeguardsConfig) -> Result<Vec<String>, String> {
    require_git_repo(ctx)?;
    let root = &ctx.project_root;
    let mut violations: Vec<String> = Vec::new();

    // 1. Check staged file names (Added/Copied/Modified/Renamed) against deny_paths.
    let staged_out = git_cmd_in_hook(root)
        .args(["diff", "--cached", "--name-only", "--diff-filter=ACMR", "-z"])
        .output()
        .map_err(|e| format!("failed to run git diff --cached --name-only: {e}"))?;
    if !staged_out.status.success() {
        let err = String::from_utf8_lossy(&staged_out.stderr).trim().to_string();
        return Err(format!("git diff --cached --name-only failed: {err}"));
    }
    for raw_path in staged_out.stdout.split(|&b| b == 0) {
        if raw_path.is_empty() {
            continue;
        }
        let path = String::from_utf8_lossy(raw_path);
        if let SafeguardDecision::Deny(reason) = safeguards::check_path(&path, cfg) {
            violations.push(format!("{path}: deny_paths ({reason})"));
        }
    }

    // 2. Scan staged added lines for secrets (0 prompt tokens!).
    // Force canonical unified diff output immune to user `diff.external`, `diff.mnemonicPrefix`,
    // `diff.noprefix`, and `core.quotePath` settings.
    let diff_out = git_cmd_in_hook(root)
        .args([
            "-c",
            "core.quotePath=false",
            "diff",
            "--cached",
            "--no-ext-diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--unified=0",
            "--no-color",
            "--diff-filter=ACMR",
        ])
        .output()
        .map_err(|e| format!("failed to run git diff --cached: {e}"))?;
    if !diff_out.status.success() {
        let err = String::from_utf8_lossy(&diff_out.stderr).trim().to_string();
        return Err(format!("git diff --cached failed: {err}"));
    }

    let diff_text = String::from_utf8_lossy(&diff_out.stdout);
    violations.extend(scan_unified_diff_for_secrets(&diff_text));

    Ok(violations)
}

/// Parses `+start[,count]` from a unified diff hunk header (`@@ -a[,b] +c[,d] @@ ...`).
fn parse_hunk_new_range(hunk_line: &str) -> Option<(usize, usize)> {
    let plus_pos = hunk_line.find('+')?;
    let after_plus = &hunk_line[plus_pos + 1..];
    let range_tok = after_plus.split_whitespace().next()?;
    let (start_str, count_str) = match range_tok.split_once(',') {
        Some((s, c)) => (s, Some(c)),
        None => (range_tok, None),
    };
    let start: usize = start_str.parse().ok()?;
    let count: usize = match count_str {
        Some(c) => c.parse().ok()?,
        None => 1,
    };
    Some((start, count))
}

/// Scans unified diff output (`git diff --cached --unified=0`) for secrets in added lines.
/// Tracks exact hunk line counts so staged content starting with `++`, `+++ `, `@@ `, or
/// `diff --git ` can NEVER be misclassified as diff headers or bypass secret scanning.
pub fn scan_unified_diff_for_secrets(diff_text: &str) -> Vec<String> {
    let mut violations = Vec::new();
    let mut current_file = String::from("<staged>");
    let mut current_line: usize = 0;
    let mut hunk_remaining_new: usize = 0;

    for line in diff_text.lines() {
        if hunk_remaining_new > 0 {
            if let Some(added) = line.strip_prefix('+') {
                let line_no = current_line;
                current_line = current_line.saturating_add(1);
                hunk_remaining_new -= 1;
                if current_file != "/dev/null" {
                    if let Some(rule) = detect_secret_in_line(added) {
                        violations.push(format!("{current_file}:{line_no}: secret detected ({rule})"));
                    }
                }
                continue;
            }
            if line.starts_with(' ') {
                current_line = current_line.saturating_add(1);
                hunk_remaining_new -= 1;
                continue;
            }
            if line.starts_with('-') || line.starts_with('\\') {
                continue;
            }
            // Unexpected non-hunk line (e.g. truncated diff): reset hunk state and parse as header.
            hunk_remaining_new = 0;
        }

        if let Some(rest) = line.strip_prefix("+++ ") {
            let clean = rest.trim().trim_matches('"');
            if clean == "/dev/null" {
                current_file = String::from("/dev/null");
            } else {
                current_file = clean.strip_prefix("b/").unwrap_or(clean).to_string();
            }
            continue;
        }
        if line.starts_with("@@ ") {
            if let Some((start, count)) = parse_hunk_new_range(line) {
                current_line = start;
                hunk_remaining_new = count;
            }
            continue;
        }
    }

    violations
}

/// Detects secret patterns in a single added source line by reusing `handoff::redact_secrets`,
/// while avoiding false positives on harmless source code constructs (type annotations, env-var
/// lookups, and template variables).
/// Returns a concise rule label when a secret is matched, or `None` when clean.
pub fn detect_secret_in_line(line: &str) -> Option<&'static str> {
    if line.trim().is_empty() {
        return None;
    }

    // PEM / PGP private key header line (handles single-line detection inside unified diff).
    if line.contains("-----BEGIN ")
        && line.contains("PRIVATE KEY")
        && line.contains("-----")
    {
        return Some("PEM private key");
    }

    let redacted = handoff::redact_secrets(line);
    if redacted == line {
        return None;
    }

    if redacted.contains("[REDACTED_PRIVATE_KEY]") {
        return Some("PEM private key");
    }
    if redacted.contains("[REDACTED_JWT]") {
        return Some("JWT token");
    }
    if redacted.contains("[REDACTED]") {
        // High-confidence URL embedded credential (`scheme://user:pass@host`)
        if line.contains("://")
            && line.contains('@')
            && (redacted.contains(":[REDACTED]@") || redacted.contains("://[REDACTED]@"))
        {
            return Some("URL embedded credential");
        }
        // High-confidence prefixed API keys/tokens (`sk-...`, `ghp_...`, `AKIA...`, etc.)
        if has_known_secret_prefix(line) && !has_known_secret_prefix(&redacted) {
            return Some("prefixed API key/token");
        }

        // Recover each exact substring replaced with `[REDACTED]` so harmless source code
        // (e.g. `api_key: String`, `token = env::var(...)`, `API_KEY=${VAR}`) does not false-positive
        // while real hardcoded literals (`const API_KEY: &str = "secret123"`, `API_KEY=secret123`)
        // are always caught!
        let spans = extract_redacted_spans(line, &redacted);
        let has_real_secret = spans
            .iter()
            .any(|span| !is_harmless_source_code_value(span.value, span.quoted, span.after_colon));
        if !has_real_secret {
            return None;
        }

        let lower = line.to_ascii_lowercase();
        if lower.contains("bearer ") || lower.contains("authorization") {
            return Some("Bearer/Basic auth credential");
        }
        if lower.contains("aws_secret") {
            return Some("AWS_SECRET credential");
        }
        if has_known_secret_prefix(line) {
            return Some("prefixed API key/token");
        }
        return Some("secret key/value assignment");
    }

    // Ignore purely length-based `[REDACTED_BLOB]` unless an explicit secret matched above,
    // avoiding false positives on lockfile hashes or long non-secret identifiers.
    None
}

struct RedactedSpan<'a> {
    value: &'a str,
    quoted: bool,
    after_colon: bool,
}

fn extract_redacted_spans<'a>(orig: &'a str, redacted: &str) -> Vec<RedactedSpan<'a>> {
    const MARKER: &str = "[REDACTED]";
    let mut spans = Vec::new();
    let mut o_pos = 0usize;
    let mut r_pos = 0usize;

    while let Some(rel_marker) = redacted[r_pos..].find(MARKER) {
        let prefix = &redacted[r_pos..r_pos + rel_marker];
        if !orig[o_pos..].starts_with(prefix) {
            // Fallback: if alignment broke (e.g. nested markers), treat whole line conservatively.
            spans.push(RedactedSpan {
                value: orig,
                quoted: true,
                after_colon: false,
            });
            return spans;
        }
        o_pos += prefix.len();
        r_pos += rel_marker + MARKER.len();

        let before = &orig[..o_pos];
        let trimmed_before = before.trim_end_matches([' ', '\t']);
        let (quoted, before_quote) = if let Some(b) = trimmed_before.strip_suffix('"') {
            (true, b.trim_end_matches([' ', '\t']))
        } else if let Some(b) = trimmed_before.strip_suffix('\'') {
            (true, b.trim_end_matches([' ', '\t']))
        } else {
            (false, trimmed_before)
        };
        let after_colon = before_quote.ends_with(':');

        // Find where the literal segment after this `[REDACTED]` resumes in `orig`.
        let next_literal_end = redacted[r_pos..]
            .find(MARKER)
            .map(|rel| r_pos + rel)
            .unwrap_or(redacted.len());
        let next_literal = &redacted[r_pos..next_literal_end];

        let val_end = if next_literal.is_empty() {
            orig.len()
        } else if let Some(rel_next) = orig[o_pos..].find(next_literal) {
            o_pos + rel_next
        } else {
            orig.len()
        };

        spans.push(RedactedSpan {
            value: &orig[o_pos..val_end],
            quoted,
            after_colon,
        });
        o_pos = val_end;
    }

    spans
}

fn is_harmless_source_code_value(val: &str, quoted: bool, after_colon: bool) -> bool {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return true;
    }

    // Template / env interpolation placeholders (safe even inside quotes)
    if (trimmed.starts_with("${") && trimmed.ends_with('}'))
        || (trimmed.starts_with("{{") && trimmed.ends_with("}}"))
        || (trimmed.starts_with('<') && trimmed.ends_with('>') && !trimmed.contains(' '))
        || trimmed.starts_with("$ENV")
    {
        return true;
    }

    if !quoted {
        // Unquoted shell env expansion (`API_KEY=$MY_KEY` or `Bearer $TOKEN`)
        if trimmed.starts_with('$') {
            return true;
        }
        // Unquoted code expressions (function calls, indexing, Rust paths, arrow/closure syntax)
        if trimmed.contains('(')
            || trimmed.contains('[')
            || trimmed.contains("::")
            || trimmed.contains("->")
            || trimmed.contains("=>")
        {
            return true;
        }
        // Common env/config/object property lookups in Rust, JS/TS, Python, Go
        let lower = trimmed.to_ascii_lowercase();
        for prefix in [
            "process.env.",
            "import.meta.env.",
            "os.environ",
            "os.getenv",
            "env.",
            "config.",
            "cfg.",
            "self.",
            "this.",
            "ctx.",
            "req.",
            "args.",
            "opts.",
            "params.",
            "settings.",
            "headers.",
            "secrets.",
        ] {
            if lower.starts_with(prefix) {
                return true;
            }
        }
        // Type annotations after `:` (e.g. `api_key: String,`, `api_key: string;`, `token: Option<String>`)
        if after_colon {
            let type_head = trimmed
                .trim_start_matches('&')
                .split(['<', '['])
                .next()
                .unwrap_or(trimmed);
            if matches!(
                type_head,
                "String"
                    | "string"
                    | "str"
                    | "Option"
                    | "Optional"
                    | "Result"
                    | "Vec"
                    | "Box"
                    | "Arc"
                    | "Rc"
                    | "Cow"
                    | "Secret"
                    | "SecretString"
                    | "Bytes"
                    | "bytes"
                    | "bool"
                    | "boolean"
                    | "number"
                    | "int"
                    | "None"
                    | "null"
                    | "undefined"
                    | "any"
                    | "unknown"
                    | "readonly"
            ) || trimmed.contains('<')
            {
                return true;
            }
        }
    }

    false
}

fn has_known_secret_prefix(line: &str) -> bool {
    [
        "sk-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "npm_",
        "xoxb-",
        "xoxp-",
        "xoxo-",
        "xoxr-",
        "AIza",
        "AKIA",
        "ASIA",
    ]
    .iter()
    .any(|p| line.contains(p))
}

fn is_valid_git_oid(sha: &str) -> bool {
    (40..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_zero_sha(sha: &str) -> bool {
    is_valid_git_oid(sha) && sha.bytes().all(|b| b == b'0')
}

fn is_protected_branch_ref(remote_ref: &str) -> bool {
    matches!(remote_ref, "refs/heads/main" | "refs/heads/master")
}

/// Evaluates Git `pre-push` hook stdin lines (`<local_ref> <local_sha> <remote_ref> <remote_sha>`)
/// against `cfg` safeguards, blocking force-pushes and protected branch deletions/violations.
pub fn run_pre_push(
    ctx: &ProjectContext,
    cfg: &SafeguardsConfig,
    remote_name: Option<&str>,
    stdin_text: &str,
) -> Result<Vec<String>, String> {
    require_git_repo(ctx)?;
    let root = &ctx.project_root;
    let remote = remote_name.unwrap_or("origin");

    evaluate_pre_push_lines(cfg, remote, stdin_text, |ancestor, descendant| {
        if !is_valid_git_oid(ancestor) || !is_valid_git_oid(descendant) {
            return false;
        }
        git_cmd_in_hook(root)
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

fn is_force_push_denied(cfg: &SafeguardsConfig, remote: &str, short_branch: &str) -> bool {
    let candidates = [
        "git push --force".to_string(),
        "git push -f".to_string(),
        "git push --force-with-lease".to_string(),
        format!("git push --force {remote} {short_branch}"),
    ];
    candidates.iter().any(|cmd| {
        matches!(
            safeguards::check_command(cmd, cfg),
            SafeguardDecision::Deny(_)
        )
    })
}

fn evaluate_pre_push_lines<F>(
    cfg: &SafeguardsConfig,
    remote: &str,
    stdin_text: &str,
    is_ancestor: F,
) -> Result<Vec<String>, String>
where
    F: Fn(&str, &str) -> bool,
{
    let mut violations = Vec::new();

    for raw_line in stdin_text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let (_local_ref, local_sha, remote_ref, remote_sha) = (cols[0], cols[1], cols[2], cols[3]);
        if !is_valid_git_oid(local_sha) || !is_valid_git_oid(remote_sha) {
            violations.push(format!(
                "{remote_ref}: malformed pre-push SHA pair rejected for safety"
            ));
            continue;
        }
        let short_branch = remote_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(remote_ref);

        // 1. Deleting a branch/ref (local_sha is all zeros)
        if is_zero_sha(local_sha) {
            if is_protected_branch_ref(remote_ref) {
                violations.push(format!(
                    "{remote_ref}: deleting protected branch '{short_branch}' is blocked"
                ));
                continue;
            }
            for del_cmd in [
                format!("git push {remote} --delete {short_branch}"),
                format!("git push {remote} :{short_branch}"),
                format!("git push {remote} {short_branch}"),
            ] {
                if let SafeguardDecision::Deny(reason) = safeguards::check_command(&del_cmd, cfg) {
                    violations.push(format!(
                        "{remote_ref}: branch delete push blocked by safeguards ({reason})"
                    ));
                    break;
                }
            }
            continue;
        }

        // 2. Non-fast-forward (force-push) detection
        if !is_zero_sha(remote_sha) && local_sha != remote_sha && !is_ancestor(remote_sha, local_sha)
        {
            if is_force_push_denied(cfg, remote, short_branch)
                || is_protected_branch_ref(remote_ref)
            {
                violations.push(format!(
                    "{remote_ref}: non-fast-forward (force) push blocked by safeguards (git push --force)"
                ));
                continue;
            }
        }

        // 3. Explicit deny_commands matching this push target (e.g. `git push` or `git push origin main`)
        let synthetic_cmd = format!("git push {remote} {short_branch}");
        if let SafeguardDecision::Deny(reason) = safeguards::check_command(&synthetic_cmd, cfg) {
            violations.push(format!("{remote_ref}: push blocked by safeguards ({reason})"));
        }
    }

    Ok(violations)
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_git_repo(tag: &str) -> (PathBuf, ProjectContext) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!(
            "yylo-gitops-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let repo = root.join("repo");
        let state = root.join("state");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state).unwrap();

        assert!(git_cmd_clean(&repo)
            .args(["init", "-q", "-b", "main"])
            .status()
            .unwrap()
            .success());
        fs::write(repo.join("app.rs"), "fn main() { println!(\"v0\"); }\n").unwrap();
        assert!(git_cmd_clean(&repo)
            .args(["add", "app.rs"])
            .status()
            .unwrap()
            .success());
        assert!(git_cmd_clean(&repo)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@local",
                "commit",
                "-q",
                "-m",
                "initial commit",
            ])
            .status()
            .unwrap()
            .success());

        let canon_repo = fs::canonicalize(&repo).unwrap();
        let ctx = ProjectContext {
            cwd: canon_repo.clone(),
            project_root: canon_repo.clone(),
            git_common_dir: Some(canon_repo.join(".git")),
            project_hash: "0123456789abcdef".to_string(),
            state_dir: state,
        };
        (root, ctx)
    }

    #[test]
    fn parse_git_version_handles_standard_apple_and_below_238() {
        let v1 = parse_git_version("git version 2.39.5 (Apple Git-154)").unwrap();
        assert_eq!((v1.major, v1.minor, v1.patch), (2, 39, 5));
        assert!(v1.supports_merge_tree_write_tree());

        let v2 = parse_git_version("git version 2.37.9").unwrap();
        assert_eq!((v2.major, v2.minor, v2.patch), (2, 37, 9));
        assert!(!v2.supports_merge_tree_write_tree());

        let v3 = parse_git_version("git version 2.38.0.windows.1").unwrap();
        assert_eq!((v3.major, v3.minor, v3.patch), (2, 38, 0));
        assert!(v3.supports_merge_tree_write_tree());

        assert!(parse_git_version("not a git output").is_none());
    }

    #[test]
    fn checkpoint_undo_diff_preserves_head_and_stash_list() {
        let (root, ctx) = make_temp_git_repo("ckpt");
        let head_before = run_git_capture(
            {
                let mut c = git_cmd_clean(&ctx.project_root);
                c.args(["rev-parse", "HEAD"]);
                c
            },
            "rev-parse",
        )
        .unwrap();

        // 1. Clean checkpoint pins HEAD cleanly
        let c1 = create_checkpoint(&ctx, "s_test", Some("clean start")).unwrap();
        assert!(c1.clean);
        assert_eq!(c1.sha, head_before.trim());

        // 2. Dirty checkpoint snapshots edits without touching HEAD or git stash list
        fs::write(
            ctx.project_root.join("app.rs"),
            "fn main() { println!(\"v1-good\"); }\n",
        )
        .unwrap();
        let c2 = create_checkpoint(&ctx, "s_test", Some("before refactor")).unwrap();
        assert!(!c2.clean);
        assert_ne!(c2.sha, head_before.trim());

        let stash_list = run_git_capture(
            {
                let mut c = git_cmd_clean(&ctx.project_root);
                c.args(["stash", "list"]);
                c
            },
            "stash list",
        )
        .unwrap();
        assert!(stash_list.trim().is_empty(), "git stash list must remain empty");

        // 3. List checkpoints newest-first
        let listed = list_checkpoints(&ctx, "s_test").unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].ref_name, c2.ref_name);
        assert_eq!(listed[1].ref_name, c1.ref_name);

        // 4. Agent breaks file; diff shows delta against latest checkpoint (v1-good -> v2-broken)
        fs::write(
            ctx.project_root.join("app.rs"),
            "fn main() { panic!(\"broken\"); }\n",
        )
        .unwrap();
        let (base, diff_txt) = diff_against_latest_checkpoint(&ctx, "s_test", false).unwrap();
        assert_eq!(base, c2.ref_name);
        assert!(diff_txt.contains("v1-good"), "{diff_txt}");
        assert!(diff_txt.contains("broken"), "{diff_txt}");

        // 5. Dry-run preview does not alter working tree
        let preview = preview_undo(&ctx, "s_test", None).unwrap();
        assert!(preview.contains("app.rs"), "{preview}");
        assert!(fs::read_to_string(ctx.project_root.join("app.rs"))
            .unwrap()
            .contains("broken"));

        // 6. Apply undo restores v1-good without moving HEAD
        apply_undo(&ctx, "s_test", None).unwrap();
        assert_eq!(
            fs::read_to_string(ctx.project_root.join("app.rs")).unwrap(),
            "fn main() { println!(\"v1-good\"); }\n"
        );
        let head_after = run_git_capture(
            {
                let mut c = git_cmd_clean(&ctx.project_root);
                c.args(["rev-parse", "HEAD"]);
                c
            },
            "rev-parse",
        )
        .unwrap();
        assert_eq!(head_before, head_after);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_push_and_pull_redacts_secrets_and_validates_remote() {
        let (root, ctx) = make_temp_git_repo("sync");

        // Remote name validation
        assert!(validate_remote_name("origin").is_ok());
        assert!(validate_remote_name("upstream-1").is_ok());
        for bad in ["", "  ", "-u", "--upload-pack=sh", "origin:main", "bad remote", "a\nb"] {
            assert!(
                validate_remote_name(bad).is_err(),
                "expected invalid remote: {bad:?}"
            );
        }

        // Seed a local parked session @feature with an embedded secret
        let sid = uuidv7::new_id();
        let session_path = scope::allocate_sharded_session_path(&ctx, &sid).unwrap();
        fs::write(
            &session_path,
            concat!(
                "{\"type\":\"session\",\"version\":3,\"id\":\"s1\",\"timestamp\":\"2026-12-26T00:00:00Z\",\"cwd\":\"/tmp\"}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"Use key sk-1234567890abcdefghijklmnop for test\"}}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"Implemented OAuth refresh safely.\"}}\n"
            ),
        )
        .unwrap();

        let ptr = ScopePointer {
            harness: Harness::Pi,
            session_id: sid.clone(),
            session_path: session_path.to_string_lossy().into_owned(),
            model: Some(":smart".to_string()),
            thinking: Some("high".to_string()),
            live: true,
            pi_ui: false,
            updated_at: 1_798_243_200,
            ref_name: Some("feature".to_string()),
        };
        scope::write_pointer_atomic(&scope::ref_file_path(&ctx, "feature").unwrap(), &ptr)
            .unwrap();

        // Sync push locally (no remote push)
        let pushed = sync_push(&ctx, "@feature", false, "origin").unwrap();
        assert_eq!(pushed.git_ref, "refs/yylo/sessions/feature");
        assert!(pushed.pushed_remote.is_none());

        // Inspect Git blob directly: MUST NOT contain raw secret, MUST contain safe context!
        let blob = run_git_capture(
            {
                let mut c = git_cmd_clean(&ctx.project_root);
                c.args(["show", "refs/yylo/sessions/feature:session.jsonl"]);
                c
            },
            "show synced blob",
        )
        .unwrap();
        assert!(
            !blob.contains("sk-1234567890abcdefghijklmnop"),
            "raw secret leaked into git ref!\n{blob}"
        );
        assert!(blob.contains("[REDACTED]"), "{blob}");
        assert!(blob.contains("Implemented OAuth refresh safely."), "{blob}");

        // Simulate Machine B with a completely fresh state dir pulling the session
        let machine_b_ctx = ProjectContext {
            cwd: ctx.cwd.clone(),
            project_root: ctx.project_root.clone(),
            git_common_dir: ctx.git_common_dir.clone(),
            project_hash: ctx.project_hash.clone(),
            state_dir: root.join("machine-b-state"),
        };
        let pulled = sync_pull(&machine_b_ctx, "@feature", false, "origin").unwrap();
        assert!(pulled.synced_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&pulled.synced_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "synced file must be 0600, got {:o}", mode);
        }
        let loaded_ref = scope::read_pointer(&scope::ref_file_path(&machine_b_ctx, "feature").unwrap())
            .unwrap()
            .expect("refs/feature written on machine B");
        assert_eq!(loaded_ref.harness, Harness::Pi);
        assert_eq!(loaded_ref.model.as_deref(), Some(":smart"));
        assert_eq!(
            loaded_ref.session_path,
            pulled.synced_path.to_string_lossy()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hooks_install_respects_custom_hooks_and_pre_commit_blocks_env_and_secrets() {
        let (root, ctx) = make_temp_git_repo("hooks");
        let hooks_dir = ctx.git_common_dir.as_ref().unwrap().join("hooks");
        fs::create_dir_all(&hooks_dir).unwrap();

        // Pre-existing custom pre-commit hook MUST NOT be overwritten without --force
        let custom_hook = "#!/bin/sh\necho custom-hook\n";
        fs::write(hooks_dir.join("pre-commit"), custom_hook).unwrap();

        let rep1 = install_git_hooks(&ctx, false).unwrap();
        assert_eq!(rep1.skipped, vec!["pre-commit".to_string()]);
        assert_eq!(rep1.installed, vec!["pre-push".to_string()]);
        assert_eq!(
            fs::read_to_string(hooks_dir.join("pre-commit")).unwrap(),
            custom_hook
        );

        // With --force, custom hook IS replaced with yylo-managed hook
        let rep2 = install_git_hooks(&ctx, true).unwrap();
        assert!(rep2.updated.contains(&"pre-commit".to_string()));
        assert!(fs::read_to_string(hooks_dir.join("pre-commit"))
            .unwrap()
            .contains(YYLO_HOOK_MARKER));

        // Pre-commit blocks staged .env AND staged sk-... secret
        let cfg = SafeguardsConfig::default();
        fs::write(ctx.project_root.join(".env"), "DB=local\n").unwrap();
        fs::write(
            ctx.project_root.join("app.rs"),
            "const KEY: &str = \"sk-1234567890abcdefghijklmnop\";\n",
        )
        .unwrap();
        assert!(git_cmd_clean(&ctx.project_root)
            .args(["add", "-f", ".env", "app.rs"])
            .status()
            .unwrap()
            .success());

        let violations = run_pre_commit(&ctx, &cfg).unwrap();
        assert!(
            violations.iter().any(|v| v.contains(".env") && v.contains("deny_paths")),
            "expected .env violation: {violations:?}"
        );
        assert!(
            violations.iter().any(|v| v.contains("app.rs") && v.contains("secret detected")),
            "expected secret violation: {violations:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pre_push_blocks_force_push_and_protected_branch_delete_and_allows_ff() {
        let cfg = SafeguardsConfig::default();
        let sha_a = "1111111111111111111111111111111111111111";
        let sha_b = "2222222222222222222222222222222222222222";
        let zeros = "0000000000000000000000000000000000000000";

        // Fast-forward push -> allowed
        let ff_line = format!("refs/heads/feat {sha_b} refs/heads/feat {sha_a}\n");
        let ff = evaluate_pre_push_lines(&cfg, "origin", &ff_line, |_, _| true).unwrap();
        assert!(ff.is_empty(), "fast-forward should pass: {ff:?}");

        // Non-fast-forward (force) push -> blocked
        let force = evaluate_pre_push_lines(&cfg, "origin", &ff_line, |_, _| false).unwrap();
        assert_eq!(force.len(), 1);
        assert!(force[0].contains("force"), "{force:?}");

        // Deleting protected main branch -> blocked
        let del_main = format!("(delete) {zeros} refs/heads/main {sha_a}\n");
        let del = evaluate_pre_push_lines(&cfg, "origin", &del_main, |_, _| true).unwrap();
        assert_eq!(del.len(), 1);
        assert!(del[0].contains("protected branch 'main'"), "{del:?}");
    }

    #[test]
    fn v041_undo_handles_staged_new_files_deleted_files_clean_checkpoint_and_rejects_non_ckpt_refs() {
        let (root, ctx) = make_temp_git_repo("v041-undo");

        // Add a second tracked file and commit so we can test deletion/restoration in checkpoints
        fs::write(ctx.project_root.join("keep.rs"), "pub fn keep() {}\n").unwrap();
        assert!(git_cmd_clean(&ctx.project_root)
            .args(["add", "keep.rs"])
            .status()
            .unwrap()
            .success());
        assert!(git_cmd_clean(&ctx.project_root)
            .args(["-c", "user.name=T", "-c", "user.email=t@l", "commit", "-q", "-m", "add keep"])
            .status()
            .unwrap()
            .success());

        let head_sha = run_git_capture(
            {
                let mut c = git_cmd_clean(&ctx.project_root);
                c.args(["rev-parse", "HEAD"]);
                c
            },
            "rev-parse HEAD",
        )
        .unwrap();

        // 1. Clean checkpoint pinning HEAD
        let c_clean = create_checkpoint(&ctx, "s_undo", Some("clean")).unwrap();
        assert!(c_clean.clean);

        // 2. Untracked file must be preserved across undo
        fs::write(ctx.project_root.join("untracked_notes.txt"), "keep me\n").unwrap();

        // 3. Modify app.rs in BOTH index and worktree, delete keep.rs, and stage a brand-new file
        fs::write(ctx.project_root.join("app.rs"), "staged v2\n").unwrap();
        fs::write(ctx.project_root.join("newly_staged.rs"), "bad new file\n").unwrap();
        assert!(git_cmd_clean(&ctx.project_root)
            .args(["add", "app.rs", "newly_staged.rs"])
            .status()
            .unwrap()
            .success());
        fs::write(ctx.project_root.join("app.rs"), "worktree v3\n").unwrap();
        fs::remove_file(ctx.project_root.join("keep.rs")).unwrap();

        // Undo to clean checkpoint -> removes newly_staged.rs, restores app.rs & keep.rs, preserves untracked!
        apply_undo(&ctx, "s_undo", Some(&c_clean.ref_name)).unwrap();
        assert!(!ctx.project_root.join("newly_staged.rs").exists(), "newly staged file must be removed");
        assert_eq!(
            fs::read_to_string(ctx.project_root.join("app.rs")).unwrap(),
            "fn main() { println!(\"v0\"); }\n"
        );
        assert_eq!(
            fs::read_to_string(ctx.project_root.join("keep.rs")).unwrap(),
            "pub fn keep() {}\n"
        );
        assert_eq!(
            fs::read_to_string(ctx.project_root.join("untracked_notes.txt")).unwrap(),
            "keep me\n"
        );
        let head_after = run_git_capture(
            {
                let mut c = git_cmd_clean(&ctx.project_root);
                c.args(["rev-parse", "HEAD"]);
                c
            },
            "rev-parse HEAD",
        )
        .unwrap();
        assert_eq!(head_sha, head_after);

        // 4. Checkpoint where keep.rs was deleted -> recreate keep.rs -> undo deletes it again!
        assert!(git_cmd_clean(&ctx.project_root)
            .args(["rm", "-q", "keep.rs"])
            .status()
            .unwrap()
            .success());
        let c_del = create_checkpoint(&ctx, "s_undo", Some("deleted keep")).unwrap();
        assert!(!c_del.clean);
        // Same-second consecutive checkpoint gets distinct timestamp ref
        let c_del2 = create_checkpoint(&ctx, "s_undo", Some("same second")).unwrap();
        assert_ne!(c_del.ref_name, c_del2.ref_name);

        // Restore keep.rs in worktree & index
        assert!(git_cmd_clean(&ctx.project_root)
            .args(["checkout", "HEAD", "--", "keep.rs"])
            .status()
            .unwrap()
            .success());
        assert!(ctx.project_root.join("keep.rs").exists());

        apply_undo(&ctx, "s_undo", Some(&c_del.ref_name)).unwrap();
        assert!(
            !ctx.project_root.join("keep.rs").exists(),
            "file deleted in checkpoint must be deleted again on undo"
        );

        // 5. Reject non-checkpoint refs, option injection, and traversal
        for bad in [
            "HEAD",
            "HEAD~1",
            "main",
            "refs/heads/main",
            "refs/yylo/sessions/foo",
            "refs/yylo/checkpoints/s_undo/../../heads/main",
            "--all",
            "a..b",
            "s_undo/notanumber",
        ] {
            assert!(
                resolve_target_checkpoint(&ctx, "s_undo", Some(bad)).is_err(),
                "expected non-checkpoint ref to be rejected: {bad:?}"
            );
        }

        // 6. Unborn HEAD (0 commits) errors cleanly on checkpoint & diff
        let unborn_dir = root.join("unborn");
        fs::create_dir_all(&unborn_dir).unwrap();
        assert!(git_cmd_clean(&unborn_dir)
            .args(["init", "-q", "-b", "main"])
            .status()
            .unwrap()
            .success());
        let canon_unborn = fs::canonicalize(&unborn_dir).unwrap();
        let unborn_ctx = ProjectContext {
            cwd: canon_unborn.clone(),
            project_root: canon_unborn.clone(),
            git_common_dir: Some(canon_unborn.join(".git")),
            project_hash: "abcdef0123456789".to_string(),
            state_dir: root.join("unborn-state"),
        };
        assert!(create_checkpoint(&unborn_ctx, "s_u", None).is_err());
        assert!(diff_against_latest_checkpoint(&unborn_ctx, "s_u", false).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn v041_sync_push_pull_validates_remotes_emits_pi_v3_tree_and_redacts_all_secret_types() {
        let (root, ctx) = make_temp_git_repo("v041-sync");

        // Strict remote validation blocks local paths, ext::, globs, traversal, .lock
        for bad in [
            "",
            "-u",
            "/tmp/evil",
            "./local",
            "../parent",
            "~user/repo",
            "ext::sh -c id",
            "fd::1",
            "file:///tmp/x",
            "origin.lock",
            "origin/",
            "origin.",
            "a//b",
            "origin*",
            "origin?1",
            "origin[0]",
        ] {
            assert!(
                validate_remote_name(bad).is_err(),
                "expected malicious remote to be rejected: {bad:?}"
            );
        }

        // Seed parked session with missing file -> sync_push fails cleanly instead of pushing empty
        let missing_ptr = ScopePointer {
            harness: Harness::Pi,
            session_id: uuidv7::new_id(),
            session_path: root.join("nonexistent.jsonl").to_string_lossy().into_owned(),
            model: None,
            thinking: None,
            live: true,
            pi_ui: false,
            updated_at: 1_798_243_200,
            ref_name: Some("missing".to_string()),
        };
        scope::write_pointer_atomic(&scope::ref_file_path(&ctx, "missing").unwrap(), &missing_ptr)
            .unwrap();
        assert!(sync_push(&ctx, "@missing", false, "origin").is_err());

        // Seed parked session containing EVERY secret type: PEM, JWT, sk-, ghp_, AKIA, basic auth URL, API_KEY=
        let sid = uuidv7::new_id();
        let session_path = scope::allocate_sharded_session_path(&ctx, &sid).unwrap();
        let pem = [
            "-----BEGIN RSA ",
            "PRIVATE KEY-----\\nMIIEpAIBAAKCAQEAsecretpembody\\n-----END RSA ",
            "PRIVATE KEY-----",
        ]
        .concat();
        let jwt = [
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            ".eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            ".dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
        ]
        .concat();
        let akia = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
        let ghp = ["ghp_", "1234567890abcdef123456"].concat();
        let sk = ["sk-", "1234567890abcdefghijklmnop"].concat();
        let url_cred = ["https://", "admin", ":", "s3cr3tPass", "@db.internal/app"].concat();
        let kv_pair = ["API_KEY", "=", "supersecretvalue99"].concat();
        fs::write(
            &session_path,
            format!(
                concat!(
                    "{{\"type\":\"session\",\"version\":3,\"id\":\"s1\",\"timestamp\":\"2026-12-26T00:00:00Z\",\"cwd\":\"/tmp\"}}\n",
                    "{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"Secrets: {pem} {jwt} {sk} {ghp} {akia} {url_cred} {kv_pair}\"}}}}\n",
                    "{{\"type\":\"message\",\"message\":{{\"role\":\"assistant\",\"content\":\"Safe assistant summary line.\"}}}}\n"
                ),
                pem = pem,
                jwt = jwt,
                sk = sk,
                ghp = ghp,
                akia = akia,
                url_cred = url_cred,
                kv_pair = kv_pair,
            ),
        )
        .unwrap();

        let ptr = ScopePointer {
            harness: Harness::Pi,
            session_id: sid.clone(),
            session_path: session_path.to_string_lossy().into_owned(),
            // Put tricky substring `"live":false` inside model to prove real JSON bool parsing!
            model: Some("custom-\"live\":false".to_string()),
            thinking: Some("medium".to_string()),
            live: true,
            pi_ui: false,
            updated_at: 1_798_243_200,
            ref_name: Some("sec".to_string()),
        };
        scope::write_pointer_atomic(&scope::ref_file_path(&ctx, "sec").unwrap(), &ptr).unwrap();

        // Pushing to an unconfigured remote fails cleanly
        assert!(sync_push(&ctx, "@sec", true, "nonexistent-remote").is_err());

        // Local sync push succeeds and redacts ALL secrets
        sync_push(&ctx, "@sec", false, "origin").unwrap();
        let blob = run_git_capture(
            {
                let mut c = git_cmd_clean(&ctx.project_root);
                c.args(["show", "refs/yylo/sessions/sec:session.jsonl"]);
                c
            },
            "show synced blob",
        )
        .unwrap();

        for secret in [
            "MIIEpAIBAAKCAQEAsecretpembody",
            jwt.as_str(),
            sk.as_str(),
            ghp.as_str(),
            akia.as_str(),
            "s3cr3tPass",
            "supersecretvalue99",
        ] {
            assert!(!blob.contains(secret), "SECRET LEAKED: {secret}\n{blob}");
        }

        // Verify Pi v3 tree structure (sequential id, chained parentId, timestamp, assistant content array)
        let lines: Vec<&str> = blob.lines().collect();
        assert_eq!(lines.len(), 3, "header + 2 turns expected:\n{blob}");
        let m1 = handoff::parse_json(lines[1]).unwrap();
        let m2 = handoff::parse_json(lines[2]).unwrap();
        assert_eq!(m1.get("id").and_then(JsonVal::as_str), Some("s0001"));
        assert!(matches!(m1.get("parentId"), Some(JsonVal::Null)));
        assert_eq!(m2.get("id").and_then(JsonVal::as_str), Some("s0002"));
        assert_eq!(m2.get("parentId").and_then(JsonVal::as_str), Some("s0001"));
        assert!(
            m2.get("message")
                .and_then(|m| m.get("content"))
                .and_then(JsonVal::as_arr)
                .is_some(),
            "assistant content must be Pi v3 block array:\n{}",
            lines[2]
        );

        // Verify parse_synced_header parses JSON booleans cleanly (not fooled by model substring)
        let meta = parse_synced_header(&blob);
        assert!(meta.live, "live=true must not be corrupted by substring in model");
        assert!(!meta.pi_ui);

        // Verify sync_pull refuses symlinked synced/ directory
        #[cfg(unix)]
        {
            let b_state = root.join("b-state");
            let outside = root.join("outside");
            fs::create_dir_all(&b_state).unwrap();
            fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, b_state.join("synced")).unwrap();
            let b_ctx = ProjectContext {
                cwd: ctx.cwd.clone(),
                project_root: ctx.project_root.clone(),
                git_common_dir: ctx.git_common_dir.clone(),
                project_hash: ctx.project_hash.clone(),
                state_dir: b_state,
            };
            let err = sync_pull(&b_ctx, "@sec", false, "origin").unwrap_err();
            assert!(err.contains("symlink"), "{err}");
            assert!(!outside.join("sec.jsonl").exists());
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn v041_hooks_respect_core_hooks_path_no_symlink_follow_and_shell_escaping() {
        let (root, ctx) = make_temp_git_repo("v041-hookspath");

        // Configure custom core.hooksPath
        assert!(git_cmd_clean(&ctx.project_root)
            .args(["config", "core.hooksPath", ".githooks"])
            .status()
            .unwrap()
            .success());

        let rep = install_git_hooks(&ctx, false).unwrap();
        assert_eq!(rep.hooks_dir, ctx.project_root.join(".githooks"));
        assert!(ctx.project_root.join(".githooks/pre-commit").is_file());
        assert!(ctx.project_root.join(".githooks/pre-push").is_file());
        assert!(!ctx.project_root.join(".git/hooks/pre-commit").exists());

        let (pc, pp, dir) = inspect_hook_status(&ctx).unwrap();
        assert_eq!(pc, HookStatus::Managed);
        assert_eq!(pp, HookStatus::Managed);
        assert_eq!(dir, ctx.project_root.join(".githooks"));

        // Symlinked hook must NOT be followed even with --force
        #[cfg(unix)]
        {
            let victim = root.join("victim.txt");
            fs::write(&victim, "DO NOT OVERWRITE").unwrap();
            let pc_path = ctx.project_root.join(".githooks/pre-commit");
            fs::remove_file(&pc_path).unwrap();
            std::os::unix::fs::symlink(&victim, &pc_path).unwrap();

            // Without --force: skipped
            let r1 = install_git_hooks(&ctx, false).unwrap();
            assert_eq!(r1.skipped, vec!["pre-commit".to_string()]);
            assert_eq!(fs::read_to_string(&victim).unwrap(), "DO NOT OVERWRITE");

            // With --force: symlink replaced atomically, victim untouched!
            let r2 = install_git_hooks(&ctx, true).unwrap();
            assert!(r2.updated.contains(&"pre-commit".to_string()));
            assert_eq!(fs::read_to_string(&victim).unwrap(), "DO NOT OVERWRITE");
            assert!(!fs::symlink_metadata(&pc_path).unwrap().file_type().is_symlink());
        }

        // Shell escaping with spaces, single quotes, $, and backticks
        let tricky = "/tmp/o'reilly $HOME `id`/bin/yylo";
        let script = render_hook_script("pre-commit", Some(tricky));
        assert!(
            script.contains("'/tmp/o'\\''reilly $HOME `id`/bin/yylo'"),
            "{script}"
        );
        // fallback_exe comes BEFORE bare `yy` so side-by-side v2 `yy` does not hijack hooks
        let fallback_pos = script.find("o'\\''reilly").unwrap();
        let yy_pos = script.find("command -v yy ").unwrap();
        assert!(fallback_pos < yy_pos, "{script}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn v041_pre_commit_blocks_triple_plus_bypass_unborn_head_and_avoids_code_false_positives() {
        let (root, ctx) = make_temp_git_repo("v041-precommit");
        let cfg = SafeguardsConfig::default();

        // 1. Direct scan: lines starting with `++` / `+++` MUST NOT bypass secret detection!
        let sneaky_diff = concat!(
            "diff --git a/sneaky.txt b/sneaky.txt\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/sneaky.txt\n",
            "@@ -0,0 +1,4 @@\n",
            "+++ const KEY = \"sk-1234567890abcdefghijklmnop\"\n",
            "++++ API_KEY=supersecretvalue123\n",
            "+-----BEGIN PGP PRIVATE KEY BLOCK-----\n",
            "+const API_KEY: &str = \"typed_secret_value_99\";\n",
        );
        let found = scan_unified_diff_for_secrets(sneaky_diff);
        assert_eq!(found.len(), 4, "all 4 secrets must be caught: {found:?}");

        // 2. Harmless source code must produce ZERO false positives!
        let clean_code = [
            "pub api_key: String,",
            "api_key: string;",
            "pub access_token: Option<String>,",
            "let token = env::var(\"API_KEY\")?;",
            "const apiKey = process.env.API_KEY;",
            "password = os.environ[\"PASSWORD\"]",
            "let p = req.password.trim();",
            "API_KEY=${PROD_API_KEY}",
            "if token == \"expected_keyword\" {",
        ];
        for line in clean_code {
            assert_eq!(
                detect_secret_in_line(line),
                None,
                "false positive on harmless code: {line:?}"
            );
        }

        // 3. Staged deletions, binary files, tricky filenames, sub/.env, .env.local, keys/prod.pem
        fs::create_dir_all(ctx.project_root.join("sub")).unwrap();
        fs::create_dir_all(ctx.project_root.join("keys")).unwrap();
        fs::write(ctx.project_root.join("sub/.env"), "X=1\n").unwrap();
        fs::write(ctx.project_root.join(".env.local"), "Y=2\n").unwrap();
        fs::write(ctx.project_root.join("keys/prod.pem"), "cert\n").unwrap();
        fs::write(ctx.project_root.join("bin.dat"), [0u8, 0xff, 0xfe, 0x00, 0x80]).unwrap();
        fs::write(ctx.project_root.join("-weird file.rs"), "pub fn ok() {}\n").unwrap();
        assert!(git_cmd_clean(&ctx.project_root)
            .args(["rm", "-q", "app.rs"])
            .status()
            .unwrap()
            .success());
        assert!(git_cmd_clean(&ctx.project_root)
            .args([
                "add",
                "-f",
                "--",
                "sub/.env",
                ".env.local",
                "keys/prod.pem",
                "bin.dat",
                "-weird file.rs",
            ])
            .status()
            .unwrap()
            .success());

        let viols = run_pre_commit(&ctx, &cfg).unwrap();
        assert!(viols.iter().any(|v| v.contains("sub/.env")), "{viols:?}");
        assert!(viols.iter().any(|v| v.contains(".env.local")), "{viols:?}");
        assert!(viols.iter().any(|v| v.contains("keys/prod.pem")), "{viols:?}");
        assert!(!viols.iter().any(|v| v.contains("bin.dat")), "{viols:?}");
        assert!(!viols.iter().any(|v| v.contains("-weird file.rs")), "{viols:?}");

        // 4. Unborn HEAD (initial commit with 0 commits) works cleanly in pre-commit!
        let unborn = root.join("unborn-pc");
        fs::create_dir_all(&unborn).unwrap();
        assert!(git_cmd_clean(&unborn)
            .args(["init", "-q", "-b", "main"])
            .status()
            .unwrap()
            .success());
        let unborn_tok = ["const TOKEN: &str = \"", "ghp_", "1234567890abcdef123456\";\n"].concat();
        fs::write(unborn.join("init.rs"), unborn_tok)
            .unwrap();
        assert!(git_cmd_clean(&unborn)
            .args(["add", "init.rs"])
            .status()
            .unwrap()
            .success());
        let canon_unborn = fs::canonicalize(&unborn).unwrap();
        let unborn_ctx = ProjectContext {
            cwd: canon_unborn.clone(),
            project_root: canon_unborn.clone(),
            git_common_dir: Some(canon_unborn.join(".git")),
            project_hash: "1122334455667788".to_string(),
            state_dir: root.join("unborn-pc-state"),
        };
        let unborn_viols = run_pre_commit(&unborn_ctx, &cfg).unwrap();
        assert!(
            unborn_viols.iter().any(|v| v.contains("init.rs") && v.contains("secret detected")),
            "pre-commit must work on unborn HEAD: {unborn_viols:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn v041_pre_push_blocks_malformed_shas_branch_delete_deny_rules_and_sha256_zeros() {
        let mut cfg = SafeguardsConfig::default();
        let sha_a = "1111111111111111111111111111111111111111";
        let sha_b = "2222222222222222222222222222222222222222";
        let zeros_sha256 = "0".repeat(64);
        let sha256_a = "a".repeat(64);

        // 1. Malformed / flag-injecting SHAs rejected safely
        let bad_sha = format!("refs/heads/feat --all refs/heads/feat {sha_a}\n");
        let bad_res = evaluate_pre_push_lines(&cfg, "origin", &bad_sha, |_, _| true).unwrap();
        assert_eq!(bad_res.len(), 1);
        assert!(bad_res[0].contains("malformed"), "{bad_res:?}");

        // 2. SHA-256 64-zero new branch push allowed; 64-zero protected delete blocked
        let new_256 = format!("refs/heads/feat {sha256_a} refs/heads/feat {zeros_sha256}\n");
        assert!(evaluate_pre_push_lines(&cfg, "origin", &new_256, |_, _| false)
            .unwrap()
            .is_empty());
        let del_256 = format!("(delete) {zeros_sha256} refs/heads/master {sha256_a}\n");
        assert_eq!(
            evaluate_pre_push_lines(&cfg, "origin", &del_256, |_, _| true)
                .unwrap()
                .len(),
            1
        );

        // 3. Non-protected branch deletion still honors explicit deny_commands!
        cfg.deny_commands = vec![
            "git push -f".to_string(),
            "git push origin --delete release".to_string(),
        ];
        let del_rel = format!("(delete) {} refs/heads/release {sha_a}\n", "0".repeat(40));
        let del_res = evaluate_pre_push_lines(&cfg, "origin", &del_rel, |_, _| true).unwrap();
        assert_eq!(del_res.len(), 1, "delete must honor deny_commands: {del_res:?}");

        // 4. Custom `git push -f` rule also blocks non-FF push
        let nff = format!("refs/heads/feat {sha_b} refs/heads/feat {sha_a}\n");
        let nff_res = evaluate_pre_push_lines(&cfg, "origin", &nff, |_, _| false).unwrap();
        assert_eq!(nff_res.len(), 1, "git push -f deny rule must block non-FF: {nff_res:?}");

        // 5. Empty stdin & pushing new tag allowed
        assert!(evaluate_pre_push_lines(&cfg, "origin", "", |_, _| true)
            .unwrap()
            .is_empty());
        let new_tag = format!("refs/tags/v1.0 {sha_a} refs/tags/v1.0 {}\n", "0".repeat(40));
        assert!(evaluate_pre_push_lines(&cfg, "origin", &new_tag, |_, _| true)
            .unwrap()
            .is_empty());
    }
}
