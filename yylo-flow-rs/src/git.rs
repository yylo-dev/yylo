//! Zero-dependency Git plumbing wrapper and pure-syscall repository discovery.

use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use crate::json;
use crate::lock;
use crate::sha256::fnv1a_hex;
use crate::types::{RepoContext, WorktreeInfo};

pub const PROVENANCE_NOTES_REF: &str = "refs/notes/yylo/provenance";

const GIT_ENV_CLEAR: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

pub fn discover_repo(cwd: &Path) -> Result<RepoContext, String> {
    let canonical_cwd = fs::canonicalize(cwd)
        .map_err(|e| format!("failed to canonicalize {}: {e}", cwd.display()))?;

    let mut cursor: Option<&Path> = Some(canonical_cwd.as_path());
    while let Some(dir) = cursor {
        let dot_git = dir.join(".git");
        if let Ok(meta) = fs::metadata(&dot_git) {
            let git_dir = if meta.is_dir() {
                dot_git
            } else if meta.is_file() {
                parse_gitdir_file(&dot_git, dir)?
            } else {
                cursor = dir.parent();
                continue;
            };

            let git_dir = fs::canonicalize(&git_dir)
                .map_err(|e| format!("failed to canonicalize git dir {}: {e}", git_dir.display()))?;
            let git_common_dir = resolve_common_dir(&git_dir)?;
            let project_hash = fnv1a_hex(&git_common_dir.to_string_lossy());
            let flow_dir = git_common_dir.join("yylo-flow");
            let repo_root = dir.to_path_buf();
            return Ok(RepoContext {
                cwd: canonical_cwd,
                repo_root,
                git_common_dir,
                flow_dir,
                project_hash,
            });
        }
        cursor = dir.parent();
    }

    // Fallback: detect bare repository when invoked inside one.
    let mut bare_cursor: Option<&Path> = Some(canonical_cwd.as_path());
    while let Some(dir) = bare_cursor {
        if dir.join("HEAD").is_file()
            && dir.join("objects").is_dir()
            && dir.join("refs").is_dir()
        {
            let git_common_dir = resolve_common_dir(dir)?;
            let project_hash = fnv1a_hex(&git_common_dir.to_string_lossy());
            let flow_dir = git_common_dir.join("yylo-flow");
            let repo_root = dir.to_path_buf();
            return Ok(RepoContext {
                cwd: canonical_cwd,
                repo_root,
                git_common_dir,
                flow_dir,
                project_hash,
            });
        }
        bare_cursor = dir.parent();
    }

    Err(format!(
        "not inside a git repository: {}",
        canonical_cwd.display()
    ))
}

fn parse_gitdir_file(dot_git: &Path, repo_root: &Path) -> Result<PathBuf, String> {
    let raw = fs::read_to_string(dot_git)
        .map_err(|e| format!("failed to read {}: {e}", dot_git.display()))?;
    let first = raw.lines().next().unwrap_or("").trim();
    let rest = first
        .strip_prefix("gitdir:")
        .ok_or_else(|| format!("malformed .git file {}: missing 'gitdir:'", dot_git.display()))?
        .trim();
    if rest.is_empty() {
        return Err(format!("empty gitdir in {}", dot_git.display()));
    }
    let p = Path::new(rest);
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(repo_root.join(p))
    }
}

fn resolve_common_dir(git_dir: &Path) -> Result<PathBuf, String> {
    let commondir_file = git_dir.join("commondir");
    if commondir_file.is_file() {
        let raw = fs::read_to_string(&commondir_file)
            .map_err(|e| format!("failed to read {}: {e}", commondir_file.display()))?;
        let rel = raw.trim();
        if !rel.is_empty() {
            let p = Path::new(rel);
            let joined = if p.is_absolute() {
                p.to_path_buf()
            } else {
                git_dir.join(p)
            };
            return fs::canonicalize(&joined).map_err(|e| {
                format!(
                    "failed to canonicalize git common dir {}: {e}",
                    joined.display()
                )
            });
        }
    }
    fs::canonicalize(git_dir)
        .map_err(|e| format!("failed to canonicalize git dir {}: {e}", git_dir.display()))
}

pub fn git_cmd(common_dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for var in GIT_ENV_CLEAR {
        cmd.env_remove(var);
    }
    cmd.arg("--git-dir").arg(common_dir);
    cmd
}

pub fn git_workdir_cmd(workdir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for var in GIT_ENV_CLEAR {
        cmd.env_remove(var);
    }
    cmd.arg("-C").arg(workdir);
    cmd
}

pub fn detect_default_target(common_dir: &Path) -> String {
    if let Ok(Some(_)) = rev_parse(common_dir, "refs/heads/main") {
        return "refs/heads/main".to_string();
    }
    if let Ok(Some(_)) = rev_parse(common_dir, "refs/heads/master") {
        return "refs/heads/master".to_string();
    }
    if let Ok(head) = fs::read_to_string(common_dir.join("HEAD")) {
        if let Some(target) = head.trim().strip_prefix("ref:") {
            let trimmed = target.trim();
            if trimmed.starts_with("refs/heads/") {
                return trimmed.to_string();
            }
        }
    }
    if let Ok(out) = git_cmd(common_dir)
        .args(["symbolic-ref", "--quiet", "HEAD"])
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if s.starts_with("refs/heads/") {
                return s;
            }
        }
    }
    "refs/heads/main".to_string()
}

pub fn canonical_or_raw(path: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(path) {
        return c;
    }
    // Canonicalize the deepest existing ancestor so symlinked roots like `/tmp` -> `/private/tmp`
    // match canonicalized paths returned by `git worktree list` even before the leaf exists.
    let mut suffix = Vec::new();
    let mut cursor = path;
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut out = canon_parent;
            for part in suffix.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        if parent == cursor {
            break;
        }
        cursor = parent;
    }
    path.to_path_buf()
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    canonical_or_raw(a) == canonical_or_raw(b)
}

/// Returns true iff `path` is a linked Git worktree (which always has a `.git` FILE,
/// never a `.git` directory like the main repository root).
pub fn is_linked_worktree(path: &Path) -> bool {
    fs::symlink_metadata(path.join(".git"))
        .map(|m| m.is_file())
        .unwrap_or(false)
}

pub fn validate_branch_prefix(prefix: &str) -> Result<(), String> {
    if prefix.is_empty() {
        return Err("branch_prefix must not be empty".to_string());
    }
    let trimmed = prefix.strip_suffix('/').unwrap_or(prefix);
    if trimmed.is_empty() {
        return Err(format!("invalid branch_prefix: {prefix:?}"));
    }
    validate_ref_chars(trimmed)
}

fn validate_rev_arg(rev: &str, label: &str) -> Result<(), String> {
    if rev.is_empty()
        || rev.starts_with('-')
        || rev
            .bytes()
            .any(|b| b == 0 || b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
    {
        return Err(format!("invalid {label}: {rev:?}"));
    }
    Ok(())
}

pub fn normalize_target_ref(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("target ref must not be empty".to_string());
    }
    validate_ref_chars(trimmed)?;
    if trimmed.starts_with("refs/") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("refs/heads/{trimmed}"))
    }
}

fn validate_ref_chars(name: &str) -> Result<(), String> {
    if name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.contains("..")
        || name.contains("//")
        || name.contains("@{")
        || name == "@"
    {
        return Err(format!("invalid git ref name: {name:?}"));
    }
    for ch in name.chars() {
        let code = ch as u32;
        if code < 0x20
            || code == 0x7f
            || ch.is_whitespace()
            || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        {
            return Err(format!("invalid character in git ref name: {name:?}"));
        }
    }
    for part in name.split('/') {
        if part.is_empty() || part.starts_with('.') || part.ends_with(".lock") {
            return Err(format!("invalid path component in git ref name: {name:?}"));
        }
    }
    Ok(())
}

pub fn rev_parse(common_dir: &Path, rev: &str) -> Result<Option<String>, String> {
    validate_rev_arg(rev, "git revision")?;
    let out = git_cmd(common_dir)
        .args(["rev-parse", "--verify", "--quiet", rev])
        .output()
        .map_err(|e| format!("failed to run git rev-parse: {e}"))?;
    if out.status.success() {
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if oid.is_empty() {
            Ok(None)
        } else {
            Ok(Some(oid))
        }
    } else if out.status.code() == Some(1) || out.stderr.is_empty() {
        Ok(None)
    } else {
        Err(format!(
            "git rev-parse {rev} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub fn is_ancestor(common_dir: &Path, ancestor: &str, descendant: &str) -> Result<bool, String> {
    validate_rev_arg(ancestor, "ancestor revision")?;
    validate_rev_arg(descendant, "descendant revision")?;
    let out = git_cmd(common_dir)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .output()
        .map_err(|e| format!("failed to run git merge-base: {e}"))?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!(
            "git merge-base --is-ancestor failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

/// Acquire the repository-wide worktree metadata lock to serialize all `git worktree *`
/// operations against Git's upstream `.git/worktrees/*/commondir` enumeration race.
fn acquire_worktree_meta_lock(common_dir: &Path) -> Result<lock::FileLock, String> {
    let locks_dir = common_dir.join("yylo-flow").join("locks");
    lock::create_private_dir_all(&locks_dir)?;
    lock::acquire_lock(&locks_dir.join("worktree-add.lock"))
}

pub fn worktree_list(common_dir: &Path) -> Result<Vec<WorktreeInfo>, String> {
    let _wt_lock = acquire_worktree_meta_lock(common_dir)?;
    worktree_list_unlocked(common_dir)
}

fn worktree_list_unlocked(common_dir: &Path) -> Result<Vec<WorktreeInfo>, String> {
    let out = git_cmd(common_dir)
        .args(["worktree", "list", "--porcelain", "-z"])
        .output()
        .map_err(|e| format!("failed to run git worktree list: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git worktree list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(parse_worktree_porcelain_z(&out.stdout))
}

fn parse_worktree_porcelain_z(bytes: &[u8]) -> Vec<WorktreeInfo> {
    let mut results = Vec::new();
    let mut current: Option<WorktreeInfo> = None;

    for raw_field in bytes.split(|&b| b == 0) {
        if raw_field.is_empty() {
            if let Some(wt) = current.take() {
                results.push(wt);
            }
            continue;
        }
        let field = String::from_utf8_lossy(raw_field);
        if let Some(path) = field.strip_prefix("worktree ") {
            if let Some(wt) = current.take() {
                results.push(wt);
            }
            current = Some(WorktreeInfo {
                path: PathBuf::from(path),
                head: String::new(),
                branch: None,
                bare: false,
                detached: false,
                locked: false,
                lock_reason: None,
                prunable: false,
            });
        } else if let Some(wt) = current.as_mut() {
            if let Some(head) = field.strip_prefix("HEAD ") {
                wt.head = head.trim().to_string();
            } else if let Some(branch) = field.strip_prefix("branch ") {
                wt.branch = Some(branch.trim().to_string());
            } else if field == "bare" {
                wt.bare = true;
            } else if field == "detached" {
                wt.detached = true;
            } else if let Some(reason) = field.strip_prefix("locked ") {
                wt.locked = true;
                wt.lock_reason = if reason.trim().is_empty() {
                    None
                } else {
                    Some(reason.to_string())
                };
            } else if field == "locked" {
                wt.locked = true;
                wt.lock_reason = None;
            } else if field == "prunable" || field.starts_with("prunable ") {
                wt.prunable = true;
            }
        }
    }
    if let Some(wt) = current {
        results.push(wt);
    }
    results
}

#[cfg(test)]
fn unquote_git_c_string(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return trimmed.to_string();
    };
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0c),
                b'v' => out.push(0x0b),
                b'a' => out.push(0x07),
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'0'..=b'3' if i + 2 < bytes.len()
                    && matches!(bytes[i + 1], b'0'..=b'7')
                    && matches!(bytes[i + 2], b'0'..=b'7') =>
                {
                    let val = ((bytes[i] - b'0') << 6)
                        | ((bytes[i + 1] - b'0') << 3)
                        | (bytes[i + 2] - b'0');
                    out.push(val);
                    i += 2;
                }
                other => out.push(other),
            }
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
fn parse_worktree_porcelain(text: &str) -> Vec<WorktreeInfo> {
    let mut results = Vec::new();
    let mut current: Option<WorktreeInfo> = None;

    for line in text.lines() {
        if line.trim().is_empty() {
            if let Some(wt) = current.take() {
                results.push(wt);
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(wt) = current.take() {
                results.push(wt);
            }
            current = Some(WorktreeInfo {
                path: PathBuf::from(path),
                head: String::new(),
                branch: None,
                bare: false,
                detached: false,
                locked: false,
                lock_reason: None,
                prunable: false,
            });
        } else if let Some(wt) = current.as_mut() {
            if let Some(head) = line.strip_prefix("HEAD ") {
                wt.head = head.trim().to_string();
            } else if let Some(branch) = line.strip_prefix("branch ") {
                wt.branch = Some(branch.trim().to_string());
            } else if line == "bare" {
                wt.bare = true;
            } else if line == "detached" {
                wt.detached = true;
            } else if let Some(reason) = line.strip_prefix("locked ") {
                wt.locked = true;
                let unquoted = unquote_git_c_string(reason);
                wt.lock_reason = if unquoted.trim().is_empty() {
                    None
                } else {
                    Some(unquoted)
                };
            } else if line == "locked" {
                wt.locked = true;
                wt.lock_reason = None;
            } else if line == "prunable" || line.starts_with("prunable ") {
                wt.prunable = true;
            }
        }
    }
    if let Some(wt) = current {
        results.push(wt);
    }
    results
}

pub fn worktree_prune(common_dir: &Path) -> Result<(), String> {
    let _wt_lock = acquire_worktree_meta_lock(common_dir)?;
    worktree_prune_unlocked(common_dir)
}

fn worktree_prune_unlocked(common_dir: &Path) -> Result<(), String> {
    let out = git_cmd(common_dir)
        .args(["worktree", "prune"])
        .output()
        .map_err(|e| format!("failed to run git worktree prune: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git worktree prune failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Returns true iff the worktree is locked by yylo with a valid `yylo:<task_id>` lock reason.
pub fn is_yylo_locked(wt: &WorktreeInfo) -> bool {
    wt.locked
        && wt.lock_reason.as_deref().is_some_and(|r| {
            r.strip_prefix("yylo:")
                .is_some_and(|id| lock::validate_task_id(id).is_ok())
        })
}

/// Returns true iff the worktree is locked specifically by yylo for `task_id` (`locked yylo:<task_id>`).
/// Manual locks (with or without reason) and locks belonging to another task (`yylo:<other>`) return false.
pub fn is_yylo_locked_for_task(wt: &WorktreeInfo, task_id: &str) -> bool {
    if !wt.locked {
        return false;
    }
    wt.lock_reason
        .as_deref()
        .and_then(|r| r.strip_prefix("yylo:"))
        .is_some_and(|locked_id| locked_id == task_id)
}

pub fn worktree_lock(common_dir: &Path, path: &Path, reason: &str) -> Result<(), String> {
    if reason.trim().is_empty()
        || reason.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
    {
        return Err(format!("invalid worktree lock reason: {reason:?}"));
    }
    let _wt_lock = acquire_worktree_meta_lock(common_dir)?;
    let resolved = canonical_or_raw(path);
    let out = git_cmd(common_dir)
        .args(["worktree", "lock", "--reason", reason, "--"])
        .arg(&resolved)
        .output()
        .map_err(|e| format!("failed to run git worktree lock: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git worktree lock {} failed: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub fn worktree_unlock(common_dir: &Path, path: &Path) -> Result<(), String> {
    let _wt_lock = acquire_worktree_meta_lock(common_dir)?;
    worktree_unlock_unlocked(common_dir, path)
}

fn worktree_unlock_unlocked(common_dir: &Path, path: &Path) -> Result<(), String> {
    let resolved = canonical_or_raw(path);
    let out = git_cmd(common_dir)
        .args(["worktree", "unlock", "--"])
        .arg(&resolved)
        .output()
        .map_err(|e| format!("failed to run git worktree unlock: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git worktree unlock {} failed: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn prune_stale_worktree_entry_unlocked(
    common_dir: &Path,
    path: &Path,
    short_branch: &str,
    full_ref: &str,
) {
    if let Ok(wts) = worktree_list_unlocked(common_dir) {
        let dir_name = path.file_name().and_then(|n| n.to_str());
        let branch_leaf = short_branch.rsplit('/').next();
        let mut has_stale = false;
        for wt in &wts {
            let matches_target = same_path(&wt.path, path)
                || wt.branch.as_deref() == Some(full_ref)
                || wt.branch.as_deref() == Some(short_branch);
            if matches_target && (wt.prunable || !wt.path.exists()) {
                // Only unlock missing worktrees whose exact `yylo:<id>` lock belongs to this task.
                let owns_lock = dir_name.is_some_and(|id| is_yylo_locked_for_task(wt, id))
                    || branch_leaf.is_some_and(|id| is_yylo_locked_for_task(wt, id));
                if owns_lock && !wt.path.exists() {
                    let _ = worktree_unlock_unlocked(common_dir, &wt.path);
                }
                has_stale = true;
            }
        }
        if has_stale {
            let _ = worktree_prune_unlocked(common_dir);
        }
    }
}

pub fn validate_sparse_path(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("sparse path must not be empty".to_string());
    }
    if s.starts_with('-') {
        return Err(format!("invalid sparse path (leading '-'): {raw:?}"));
    }
    if s.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(format!("invalid control character in sparse path: {raw:?}"));
    }
    if s.starts_with('/') || s.starts_with('\\') || Path::new(s).is_absolute() {
        return Err(format!(
            "sparse path must be relative to repository root: {raw:?}"
        ));
    }
    if s.contains('\\') {
        return Err(format!("invalid backslash in sparse path: {raw:?}"));
    }
    let mut parts = Vec::new();
    for comp in Path::new(s).components() {
        match comp {
            Component::Normal(p) => {
                let part = p.to_string_lossy();
                if part.starts_with('-') && parts.is_empty() {
                    return Err(format!("invalid sparse path (leading '-'): {raw:?}"));
                }
                if part.eq_ignore_ascii_case(".git") {
                    return Err(format!(
                        "sparse path must not reference .git metadata: {raw:?}"
                    ));
                }
                parts.push(part.into_owned());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("sparse path escapes repository root: {raw:?}"));
            }
        }
    }
    if parts.is_empty() {
        return Err(format!(
            "sparse path must name a directory inside repository: {raw:?}"
        ));
    }
    Ok(parts.join("/"))
}

/// Batch-verify via a single `git cat-file --batch-check=%(objecttype)` call that every
/// requested cone-mode sparse path resolves to an existing directory (`tree`) in `rev`.
/// Rejects typos (missing paths), regular files (`blob`), and Git symlinks (`blob` mode 120000).
fn verify_sparse_paths_are_trees(
    common_dir: &Path,
    rev: &str,
    paths: &[String],
) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    validate_rev_arg(rev, "sparse base revision")?;

    let mut input = String::new();
    for path in paths {
        input.push_str(rev);
        input.push(':');
        input.push_str(path);
        input.push('\n');
    }

    let mut child = git_cmd(common_dir)
        .args(["cat-file", "--batch-check=%(objecttype)"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn git cat-file --batch-check: {e}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "failed to open stdin for git cat-file".to_string())?;
    let write_handle = thread::spawn(move || -> std::io::Result<()> {
        stdin.write_all(input.as_bytes())?;
        stdin.flush()?;
        Ok(())
    });

    let out = child
        .wait_with_output()
        .map_err(|e| format!("failed to wait for git cat-file: {e}"))?;
    let _ = write_handle.join();

    if !out.status.success() {
        return Err(format!(
            "git cat-file --batch-check failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    if lines.len() != paths.len() {
        return Err(format!(
            "git cat-file returned {} lines for {} sparse path(s)",
            lines.len(),
            paths.len()
        ));
    }

    for (path, line) in paths.iter().zip(lines) {
        let trimmed = line.trim();
        if trimmed == "tree" {
            continue;
        }
        if trimmed.ends_with(" missing") || trimmed.is_empty() {
            return Err(format!(
                "sparse path '{path}' does not exist in target/base revision {rev}"
            ));
        }
        return Err(format!(
            "sparse path '{path}' is a {trimmed}, not a directory (cone-mode sparse-checkout requires directory paths)"
        ));
    }
    Ok(())
}

/// Enable `extensions.worktreeConfig = true` in `<common_dir>/config` under a repo-level flock
/// so per-worktree `git sparse-checkout set` writes only to each worktree's private `config.worktree`
/// without racing on `.git/config.lock` or mutating the main repo's `core.sparseCheckout`.
fn ensure_worktree_config_enabled(common_dir: &Path) -> Result<(), String> {
    let config_file = common_dir.join("config");
    if let Ok(out) = git_cmd(common_dir)
        .arg("config")
        .arg("--file")
        .arg(&config_file)
        .args(["--bool", "--get", "extensions.worktreeConfig"])
        .output()
    {
        if out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true" {
            return Ok(());
        }
    }

    let locks_dir = common_dir.join("yylo-flow").join("locks");
    lock::create_private_dir_all(&locks_dir)?;
    let _cfg_lock = lock::acquire_lock(&locks_dir.join("git-config.lock"))?;

    if let Ok(out) = git_cmd(common_dir)
        .arg("config")
        .arg("--file")
        .arg(&config_file)
        .args(["--bool", "--get", "extensions.worktreeConfig"])
        .output()
    {
        if out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true" {
            return Ok(());
        }
    }

    let out = git_cmd(common_dir)
        .arg("config")
        .arg("--file")
        .arg(&config_file)
        .args(["extensions.worktreeConfig", "true"])
        .output()
        .map_err(|e| format!("failed to enable extensions.worktreeConfig: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git config extensions.worktreeConfig true failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Return active sparse-checkout cone directories if `workdir` has `core.sparseCheckout = true`,
/// or `Ok(None)` for ordinary non-sparse worktrees.
pub fn sparse_checkout_dirs(workdir: &Path) -> Result<Option<Vec<String>>, String> {
    let check = git_workdir_cmd(workdir)
        .args(["config", "--bool", "--get", "core.sparseCheckout"])
        .output()
        .map_err(|e| format!("failed to inspect core.sparseCheckout: {e}"))?;
    if !check.status.success() || String::from_utf8_lossy(&check.stdout).trim() != "true" {
        return Ok(None);
    }
    let list = git_workdir_cmd(workdir)
        .args(["sparse-checkout", "list"])
        .output()
        .map_err(|e| format!("failed to run git sparse-checkout list: {e}"))?;
    if !list.status.success() {
        return Ok(None);
    }
    let dirs: Vec<String> = String::from_utf8_lossy(&list.stdout)
        .lines()
        .map(|l| l.trim().trim_matches('/').to_string())
        .filter(|l| !l.is_empty())
        .collect();
    Ok(Some(dirs))
}

fn sparse_checkout_set_raw(workdir: &Path, validated: &[String]) -> Result<(), String> {
    let out = git_workdir_cmd(workdir)
        .args(["sparse-checkout", "set", "--cone", "--"])
        .args(validated)
        .output()
        .map_err(|e| format!("failed to run git sparse-checkout set: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git sparse-checkout set in {} failed: {}",
            workdir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub fn sparse_checkout_set(workdir: &Path, sparse_paths: &[String]) -> Result<(), String> {
    let mut validated = Vec::with_capacity(sparse_paths.len());
    for raw in sparse_paths {
        let clean = validate_sparse_path(raw)?;
        if !validated.contains(&clean) {
            validated.push(clean);
        }
    }
    if validated.is_empty() {
        return Err("sparse-checkout requires at least one valid path".to_string());
    }
    let ctx = discover_repo(workdir)?;
    let head_out = git_workdir_cmd(workdir)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .map_err(|e| format!("failed to resolve HEAD in {}: {e}", workdir.display()))?;
    if head_out.status.success() {
        let head = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
        if !head.is_empty() {
            verify_sparse_paths_are_trees(&ctx.git_common_dir, &head, &validated)?;
        }
    }
    ensure_worktree_config_enabled(&ctx.git_common_dir)?;
    sparse_checkout_set_raw(workdir, &validated)
}

pub fn worktree_add(
    common_dir: &Path,
    path: &Path,
    branch: &str,
    base_sha: &str,
) -> Result<(), String> {
    let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    validate_ref_chars(short_branch)?;
    validate_rev_arg(base_sha, "base revision")?;
    let full_ref = format!("refs/heads/{short_branch}");

    let _wt_lock = acquire_worktree_meta_lock(common_dir)?;

    prune_stale_worktree_entry_unlocked(common_dir, path, short_branch, &full_ref);

    let mut cmd = git_cmd(common_dir);
    if rev_parse(common_dir, &full_ref)?.is_some() {
        cmd.args(["worktree", "add", "--"]).arg(path).arg(short_branch);
    } else {
        cmd.args(["worktree", "add", "-b", short_branch, "--"])
            .arg(path)
            .arg(base_sha);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run git worktree add: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git worktree add {} failed: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn rollback_new_worktree(common_dir: &Path, path: &Path, full_ref: &str, created_branch: bool) {
    let _ = worktree_remove_force_scratch(common_dir, path);
    if path.exists() {
        let _ = lock::remove_dir_all_writable(path);
    }
    let _ = worktree_prune(common_dir);
    if created_branch {
        let _ = delete_ref(common_dir, full_ref);
    }
}

pub fn worktree_add_sparse(
    common_dir: &Path,
    path: &Path,
    branch: &str,
    base_sha: &str,
    sparse_paths: &[String],
) -> Result<(), String> {
    if sparse_paths.is_empty() {
        return worktree_add(common_dir, path, branch, base_sha);
    }
    let mut validated = Vec::with_capacity(sparse_paths.len());
    for raw in sparse_paths {
        let clean = validate_sparse_path(raw)?;
        if !validated.contains(&clean) {
            validated.push(clean);
        }
    }

    let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    validate_ref_chars(short_branch)?;
    validate_rev_arg(base_sha, "base revision")?;
    let full_ref = format!("refs/heads/{short_branch}");

    let branch_oid = rev_parse(common_dir, &full_ref)?;
    let branch_existed = branch_oid.is_some();
    let effective_rev = branch_oid.as_deref().unwrap_or(base_sha);

    // Validate that all sparse paths exist as directories in the target commit BEFORE
    // creating any worktree or branch so typos/files/symlinks fail fast with 0 leftovers.
    verify_sparse_paths_are_trees(common_dir, effective_rev, &validated)?;
    ensure_worktree_config_enabled(common_dir)?;

    let _wt_lock = acquire_worktree_meta_lock(common_dir)?;

    prune_stale_worktree_entry_unlocked(common_dir, path, short_branch, &full_ref);

    let mut cmd = git_cmd(common_dir);
    if branch_existed {
        cmd.args(["worktree", "add", "--no-checkout", "--"])
            .arg(path)
            .arg(short_branch);
    } else {
        cmd.args(["worktree", "add", "--no-checkout", "-b", short_branch, "--"])
            .arg(path)
            .arg(base_sha);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run git worktree add --no-checkout: {e}"))?;
    drop(_wt_lock);
    if !out.status.success() {
        return Err(format!(
            "git worktree add --no-checkout {} failed: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    if let Err(e) = sparse_checkout_set_raw(path, &validated) {
        rollback_new_worktree(common_dir, path, &full_ref, !branch_existed);
        return Err(e);
    }

    let checkout_out = match git_workdir_cmd(path).args(["checkout"]).output() {
        Ok(out) => out,
        Err(e) => {
            rollback_new_worktree(common_dir, path, &full_ref, !branch_existed);
            return Err(format!("failed to run git checkout in sparse worktree: {e}"));
        }
    };
    if !checkout_out.status.success() {
        rollback_new_worktree(common_dir, path, &full_ref, !branch_existed);
        return Err(format!(
            "git checkout in sparse worktree {} failed: {}",
            path.display(),
            String::from_utf8_lossy(&checkout_out.stderr).trim()
        ));
    }
    Ok(())
}

/// Ensure `<common_dir>/rr-cache` exists as a secure non-symlink `0o700` directory and enable
/// shared `rerere.enabled = true` in `<common_dir>/config` unless explicitly disabled
/// (`rerere.enabled = false` and `force == false`).
pub fn ensure_shared_rerere(common_dir: &Path, force: bool) -> Result<bool, String> {
    let rr_cache = common_dir.join("rr-cache");
    lock::ensure_private_dir_secure(&rr_cache)?;

    let config_file = common_dir.join("config");
    let is_false_val = |v: &str| matches!(v, "false" | "no" | "0" | "off");
    let is_true_val = |v: &str| matches!(v, "true" | "yes" | "1" | "on");

    // Fast path without taking config lock: if already configured in repo-common config.
    if let Ok(out) = git_cmd(common_dir)
        .arg("config")
        .arg("--file")
        .arg(&config_file)
        .args(["--get", "rerere.enabled"])
        .output()
    {
        if out.status.success() {
            let local_val = String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase();
            if !force && is_false_val(&local_val) {
                return Ok(false);
            }
            if is_true_val(&local_val) {
                return Ok(true);
            }
        }
    }

    if !force {
        if let Ok(out) = git_cmd(common_dir)
            .args(["config", "--get", "rerere.enabled"])
            .output()
        {
            if out.status.success() {
                let current = String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase();
                if is_false_val(&current) {
                    return Ok(false);
                }
            }
        }
    }

    let locks_dir = common_dir.join("yylo-flow").join("locks");
    lock::create_private_dir_all(&locks_dir)?;
    let _cfg_lock = lock::acquire_lock(&locks_dir.join("git-config.lock"))?;

    // Re-check under lock to avoid redundant rewrites across concurrent `task start` processes.
    if let Ok(out) = git_cmd(common_dir)
        .arg("config")
        .arg("--file")
        .arg(&config_file)
        .args(["--get", "rerere.enabled"])
        .output()
    {
        if out.status.success() {
            let local_val = String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase();
            if !force && is_false_val(&local_val) {
                return Ok(false);
            }
            if is_true_val(&local_val) {
                return Ok(true);
            }
        }
    }

    let out = git_cmd(common_dir)
        .arg("config")
        .arg("--file")
        .arg(&config_file)
        .args(["rerere.enabled", "true"])
        .output()
        .map_err(|e| format!("failed to set git config rerere.enabled: {e}"))?;
    if out.status.success() {
        Ok(true)
    } else {
        Err(format!(
            "git config rerere.enabled true failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub fn worktree_add_detach(
    common_dir: &Path,
    path: &Path,
    commit_or_tree: &str,
) -> Result<(), String> {
    validate_rev_arg(commit_or_tree, "commit or tree")?;

    // If caller passed a raw tree OID (e.g. from merge_tree_write_tree), wrap it
    // in an unreferenced commit object so `git worktree add --detach` can check it out.
    let target_commit = match object_type(common_dir, commit_or_tree)? {
        Some(t) if t == "tree" => {
            commit_tree(common_dir, commit_or_tree, &[], "yylo-flow ephemeral check")?
        }
        _ => commit_or_tree.to_string(),
    };

    let _wt_lock = acquire_worktree_meta_lock(common_dir)?;

    let out = git_cmd(common_dir)
        .args(["worktree", "add", "--detach", "--"])
        .arg(path)
        .arg(&target_commit)
        .output()
        .map_err(|e| format!("failed to run git worktree add --detach: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git worktree add --detach {} failed: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn object_type(common_dir: &Path, oid: &str) -> Result<Option<String>, String> {
    validate_rev_arg(oid, "object id")?;
    let out = git_cmd(common_dir)
        .args(["cat-file", "-t", oid])
        .output()
        .map_err(|e| format!("failed to run git cat-file -t: {e}"))?;
    if out.status.success() {
        Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_string()))
    } else {
        Ok(None)
    }
}

pub fn worktree_remove(common_dir: &Path, path: &Path) -> Result<(), String> {
    let _wt_lock = acquire_worktree_meta_lock(common_dir)?;
    let resolved = canonical_or_raw(path);
    let out = git_cmd(common_dir)
        .args(["worktree", "remove", "--"])
        .arg(&resolved)
        .output()
        .map_err(|e| format!("failed to run git worktree remove: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git worktree remove {} failed: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Force-removes an ephemeral scratch worktree (ONLY for internal scratch check worktrees,
/// never for user task worktrees!).
pub(crate) fn worktree_remove_force_scratch(common_dir: &Path, path: &Path) -> Result<(), String> {
    let _wt_lock = acquire_worktree_meta_lock(common_dir)?;
    let resolved = canonical_or_raw(path);
    let _ = worktree_unlock_unlocked(common_dir, &resolved);
    let out = git_cmd(common_dir)
        .args(["worktree", "remove", "--force", "--"])
        .arg(&resolved)
        .output()
        .map_err(|e| format!("failed to run git worktree remove --force: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git worktree remove --force {} failed: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub fn is_worktree_clean(workdir: &Path) -> Result<bool, String> {
    if !workdir.join(".git").exists() {
        return Err(format!(
            "{} is not a git worktree (missing .git)",
            workdir.display()
        ));
    }
    let out = git_workdir_cmd(workdir)
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .output()
        .map_err(|e| format!("failed to run git status: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git status in {} failed: {}",
            workdir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

pub fn list_refs_prefix(common_dir: &Path, prefix: &str) -> Result<Vec<(String, String)>, String> {
    if prefix.starts_with('-') {
        return Err(format!("invalid ref prefix: {prefix:?}"));
    }
    let mut cmd = git_cmd(common_dir);
    cmd.args(["for-each-ref", "--format=%(refname) %(objectname)"]);
    if !prefix.is_empty() {
        cmd.arg(prefix);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run git for-each-ref: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git for-each-ref failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let mut refs = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some((name, oid)) = line.trim().split_once(' ') {
            refs.push((name.to_string(), oid.trim().to_string()));
        }
    }
    Ok(refs)
}

pub fn update_ref_cas(
    common_dir: &Path,
    refname: &str,
    new_oid: &str,
    old_oid: Option<&str>,
) -> Result<bool, String> {
    validate_ref_chars(refname)?;
    validate_rev_arg(new_oid, "new oid")?;
    if let Some(old) = old_oid {
        if !old.is_empty() {
            validate_rev_arg(old, "old oid")?;
        }
    }
    let expected_old = old_oid.unwrap_or("");
    let out = git_cmd(common_dir)
        .args(["update-ref", "--", refname, new_oid, expected_old])
        .output()
        .map_err(|e| format!("failed to run git update-ref: {e}"))?;
    if out.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("cannot lock ref")
        || lower.contains("but expected")
        || lower.contains("reference already exists")
        || lower.contains("is at ")
    {
        return Ok(false);
    }
    Err(format!(
        "git update-ref {refname} failed: {}",
        stderr.trim()
    ))
}

pub fn delete_ref(common_dir: &Path, refname: &str) -> Result<(), String> {
    validate_ref_chars(refname)?;
    let out = git_cmd(common_dir)
        .args(["update-ref", "-d", "--", refname])
        .output()
        .map_err(|e| format!("failed to run git update-ref -d: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git update-ref -d {refname} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub fn merge_tree_write_tree(
    common_dir: &Path,
    base_or_target: &str,
    tip: &str,
) -> Result<Result<String, Vec<String>>, String> {
    validate_rev_arg(base_or_target, "merge-tree base revision")?;
    validate_rev_arg(tip, "merge-tree tip revision")?;
    let out = git_cmd(common_dir)
        .args([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            "--",
            base_or_target,
            tip,
        ])
        .output()
        .map_err(|e| format!("failed to run git merge-tree: {e}"))?;

    match out.status.code() {
        Some(0) => {
            let first_field = out
                .stdout
                .split(|&b| b == 0)
                .next()
                .map(|b| String::from_utf8_lossy(b).trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "git merge-tree returned empty tree OID".to_string())?;
            Ok(Ok(first_field))
        }
        Some(1) => {
            // With `-z`: `<tree-oid>\0<path1>\0<path2>\0\0<informational messages...>`
            // Paths are raw unquoted UTF-8 (spaces, quotes, non-ASCII preserved verbatim).
            let mut conflicts = Vec::new();
            let mut fields = out.stdout.split(|&b| b == 0);
            let _tree_oid = fields.next();
            for raw_field in fields {
                if raw_field.is_empty() {
                    break;
                }
                let path = String::from_utf8_lossy(raw_field).into_owned();
                if !conflicts.iter().any(|c| c == &path) {
                    conflicts.push(path);
                }
            }
            if conflicts.is_empty() {
                // Fallback if git emitted only informational messages without name list.
                let text = String::from_utf8_lossy(&out.stdout);
                for field in text.split('\0') {
                    if field.starts_with("CONFLICT") {
                        conflicts.push(field.trim().to_string());
                    }
                }
            }
            Ok(Err(conflicts))
        }
        _ => Err(format!(
            "git merge-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

fn apply_git_ident_fallbacks(cmd: &mut Command, force_fallback: bool) {
    for (key, fallback) in [
        ("GIT_AUTHOR_NAME", "yylo-flow"),
        ("GIT_AUTHOR_EMAIL", "yylo-flow@local"),
        ("GIT_COMMITTER_NAME", "yylo-flow"),
        ("GIT_COMMITTER_EMAIL", "yylo-flow@local"),
    ] {
        match std::env::var(key) {
            Ok(v) if !v.trim().is_empty() => {}
            Ok(_) => {
                cmd.env(key, fallback);
            }
            Err(_) if force_fallback => {
                cmd.env(key, fallback);
            }
            Err(_) => {}
        }
    }
}

fn is_ident_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("identity unknown")
        || lower.contains("empty ident")
        || lower.contains("unable to auto-detect")
        || lower.contains("please tell me who you are")
}

pub fn commit_tree(
    common_dir: &Path,
    tree_oid: &str,
    parents: &[&str],
    message: &str,
) -> Result<String, String> {
    validate_rev_arg(tree_oid, "tree oid")?;
    for p in parents {
        validate_rev_arg(p, "parent oid")?;
    }

    let run = |force_fallback: bool| -> Result<std::process::Output, String> {
        let mut cmd = git_cmd(common_dir);
        cmd.arg("commit-tree").arg(tree_oid);
        for parent in parents {
            cmd.arg("-p").arg(parent);
        }
        cmd.arg("-m").arg(message);
        apply_git_ident_fallbacks(&mut cmd, force_fallback);
        cmd.output()
            .map_err(|e| format!("failed to run git commit-tree: {e}"))
    };

    let out = run(false)?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }

    let stderr = String::from_utf8_lossy(&out.stderr);
    if is_ident_error(&stderr) {
        let retry = run(true)?;
        if retry.status.success() {
            return Ok(String::from_utf8_lossy(&retry.stdout).trim().to_string());
        }
        return Err(format!(
            "git commit-tree failed: {}",
            String::from_utf8_lossy(&retry.stderr).trim()
        ));
    }

    Err(format!("git commit-tree failed: {}", stderr.trim()))
}

fn is_ref_lock_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("cannot lock ref")
        || lower.contains("unable to create")
        || lower.contains(".lock': file exists")
        || lower.contains("could not lock")
}

/// Attach or replace an immutable provenance note under `refs/notes/yylo/provenance`
/// without ever mutating `commit_sha`. Serialized via a repo-level flock (plus bounded
/// ref-lock retries) so concurrent `merge land` processes never drop provenance notes.
pub fn attach_provenance_note(
    common_dir: &Path,
    commit_sha: &str,
    json_payload: &str,
) -> Result<(), String> {
    validate_rev_arg(commit_sha, "commit sha")?;
    let notes_ref_arg = format!("--ref={PROVENANCE_NOTES_REF}");

    let locks_dir = common_dir.join("yylo-flow").join("locks");
    lock::create_private_dir_all(&locks_dir)?;
    let _notes_lock = lock::acquire_lock(&locks_dir.join("provenance-notes.lock"))?;

    let run = |force_fallback: bool| -> Result<std::process::Output, String> {
        let mut cmd = git_cmd(common_dir);
        cmd.args([
            "notes",
            &notes_ref_arg,
            "add",
            "-f",
            "-m",
            json_payload,
            "--",
            commit_sha,
        ]);
        apply_git_ident_fallbacks(&mut cmd, force_fallback);
        cmd.output()
            .map_err(|e| format!("failed to run git notes add: {e}"))
    };

    const MAX_NOTES_RETRIES: usize = 8;
    let mut last_err = String::new();
    for attempt in 0..MAX_NOTES_RETRIES {
        let out = run(false)?;
        if out.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if is_ident_error(&stderr) {
            let retry = run(true)?;
            if retry.status.success() {
                return Ok(());
            }
            let retry_err = String::from_utf8_lossy(&retry.stderr).into_owned();
            if is_ref_lock_error(&retry_err) && attempt + 1 < MAX_NOTES_RETRIES {
                last_err = retry_err;
                thread::sleep(Duration::from_millis(5 * (attempt as u64 + 1)));
                continue;
            }
            return Err(format!("git notes add failed: {}", retry_err.trim()));
        }

        if is_ref_lock_error(&stderr) && attempt + 1 < MAX_NOTES_RETRIES {
            last_err = stderr;
            thread::sleep(Duration::from_millis(5 * (attempt as u64 + 1)));
            continue;
        }

        return Err(format!("git notes add failed: {}", stderr.trim()));
    }

    Err(format!("git notes add failed: {}", last_err.trim()))
}

/// Read the provenance note attached to `rev` under `refs/notes/yylo/provenance`.
pub fn read_provenance_note(common_dir: &Path, rev: &str) -> Result<Option<String>, String> {
    validate_rev_arg(rev, "note revision")?;
    let notes_ref_arg = format!("--ref={PROVENANCE_NOTES_REF}");
    let out = git_cmd(common_dir)
        .args(["notes", &notes_ref_arg, "show", "--", rev])
        .output()
        .map_err(|e| format!("failed to run git notes show: {e}"))?;
    if out.status.success() {
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if text.is_empty() {
            Ok(None)
        } else {
            Ok(Some(text))
        }
    } else if out.status.code() == Some(1) {
        Ok(None)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.to_ascii_lowercase().contains("no note found") {
            Ok(None)
        } else {
            Err(format!("git notes show {rev} failed: {}", stderr.trim()))
        }
    }
}

/// Scan `refs/notes/yylo/provenance` to locate the landed commit for `task_id` even after
/// the task's branch and `refs/yylo/merged/<task_id>` ref have been deleted.
pub fn find_commit_by_provenance_task_id(
    common_dir: &Path,
    task_id: &str,
) -> Result<Option<String>, String> {
    let notes_ref_arg = format!("--ref={PROVENANCE_NOTES_REF}");
    let list_out = git_cmd(common_dir)
        .args(["notes", &notes_ref_arg, "list"])
        .output()
        .map_err(|e| format!("failed to run git notes list: {e}"))?;
    if !list_out.status.success() {
        return Ok(None);
    }

    let mut pairs: Vec<(String, String)> = Vec::new();
    for line in String::from_utf8_lossy(&list_out.stdout).lines() {
        let trimmed = line.trim();
        if let Some((note_blob, commit_oid)) = trimmed.split_once(' ') {
            let nb = note_blob.trim();
            let co = commit_oid.trim();
            if !nb.is_empty() && !co.is_empty() {
                pairs.push((nb.to_string(), co.to_string()));
            }
        }
    }
    if pairs.is_empty() {
        return Ok(None);
    }

    let mut input = String::new();
    for (note_blob, _) in &pairs {
        input.push_str(note_blob);
        input.push('\n');
    }

    let mut child = git_cmd(common_dir)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn git cat-file --batch: {e}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "failed to open stdin for git cat-file --batch".to_string())?;
    let write_handle = thread::spawn(move || -> std::io::Result<()> {
        stdin.write_all(input.as_bytes())?;
        stdin.flush()?;
        Ok(())
    });

    let out = child
        .wait_with_output()
        .map_err(|e| format!("failed to wait for git cat-file --batch: {e}"))?;
    let _ = write_handle.join();
    if !out.status.success() {
        return Ok(None);
    }

    let bytes = &out.stdout;
    let mut pos = 0usize;
    let mut best: Option<(String, String)> = None; // (landed_at, commit_oid)
    for (_, commit_oid) in &pairs {
        if pos >= bytes.len() {
            break;
        }
        let Some(nl_rel) = bytes[pos..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let header = String::from_utf8_lossy(&bytes[pos..pos + nl_rel]);
        pos += nl_rel + 1;

        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() < 3 || parts[1] == "missing" {
            continue;
        }
        let Ok(size) = parts[2].parse::<usize>() else {
            break;
        };
        if pos + size > bytes.len() {
            break;
        }
        let body = String::from_utf8_lossy(&bytes[pos..pos + size]);
        pos += size;
        if pos < bytes.len() && bytes[pos] == b'\n' {
            pos += 1;
        }

        if json::extract_string_field(&body, "task_id").as_deref() == Some(task_id) {
            let landed_at = json::extract_string_field(&body, "landed_at").unwrap_or_default();
            match &best {
                Some((prev_ts, _)) if landed_at < *prev_ts => {}
                _ => best = Some((landed_at, commit_oid.clone())),
            }
        }
    }

    Ok(best.map(|(_, oid)| oid))
}

/// Compute the merge-base commit OID between two revisions.
pub fn merge_base(common_dir: &Path, rev_a: &str, rev_b: &str) -> Result<Option<String>, String> {
    validate_rev_arg(rev_a, "merge-base revision a")?;
    validate_rev_arg(rev_b, "merge-base revision b")?;
    let out = git_cmd(common_dir)
        .args(["merge-base", rev_a, rev_b])
        .output()
        .map_err(|e| format!("failed to run git merge-base: {e}"))?;
    match out.status.code() {
        Some(0) => {
            let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if oid.is_empty() {
                Ok(None)
            } else {
                Ok(Some(oid))
            }
        }
        Some(1) => Ok(None),
        _ => Err(format!(
            "git merge-base failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

fn parse_nul_file_list(bytes: &[u8]) -> Vec<String> {
    let mut files = Vec::new();
    for raw in bytes.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let path = String::from_utf8_lossy(raw).into_owned();
        if !files.iter().any(|existing| existing == &path) {
            files.push(path);
        }
    }
    files
}

/// Return verbatim changed file paths between `base` and `tip` using fast tree-only `git diff-tree`.
pub fn changed_files(common_dir: &Path, base: &str, tip: &str) -> Result<Vec<String>, String> {
    validate_rev_arg(base, "diff-tree base")?;
    validate_rev_arg(tip, "diff-tree tip")?;
    let out = git_cmd(common_dir)
        .args([
            "diff-tree",
            "--no-commit-id",
            "--no-renames",
            "--name-only",
            "-r",
            "-z",
            base,
            tip,
            "--",
        ])
        .output()
        .map_err(|e| format!("failed to run git diff-tree: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git diff-tree {base} {tip} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(parse_nul_file_list(&out.stdout))
}

/// Return verbatim file paths introduced by a root/orphan commit using `git diff-tree --root`.
pub fn changed_files_root(common_dir: &Path, commit: &str) -> Result<Vec<String>, String> {
    validate_rev_arg(commit, "diff-tree root commit")?;
    let out = git_cmd(common_dir)
        .args([
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--no-renames",
            "--name-only",
            "-r",
            "-z",
            commit,
            "--",
        ])
        .output()
        .map_err(|e| format!("failed to run git diff-tree --root: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git diff-tree --root {commit} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(parse_nul_file_list(&out.stdout))
}

/// Compute a zero-checkout diff (or `--stat`) between two commits/trees directly from the object DB.
/// Disables external diff tools, textconv, and ANSI colors so output is always clean and deterministic.
pub fn diff_trees(
    common_dir: &Path,
    base: &str,
    tree_or_commit: &str,
    stat: bool,
) -> Result<Vec<u8>, String> {
    validate_rev_arg(base, "diff base")?;
    validate_rev_arg(tree_or_commit, "diff target")?;
    let mut cmd = git_cmd(common_dir);
    cmd.args(["diff", "--no-ext-diff", "--no-textconv", "--no-color"]);
    if stat {
        cmd.arg("--stat");
    }
    cmd.args([base, tree_or_commit, "--"]);
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run git diff: {e}"))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(format!(
            "git diff {base} {tree_or_commit} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub fn batch_tree_oids(
    common_dir: &Path,
    tree_or_commit: &str,
    paths: &[String],
) -> Result<Vec<(String, String)>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    validate_rev_arg(tree_or_commit, "tree_or_commit")?;

    let mut sorted: Vec<String> = Vec::with_capacity(paths.len());
    for raw in paths {
        if raw.contains('\0') || raw.contains('\n') || raw.contains('\r') {
            return Err(format!("invalid path in batch_tree_oids: {raw:?}"));
        }
        let trimmed = raw.trim();
        let mut parts: Vec<String> = Vec::new();
        for comp in Path::new(trimmed).components() {
            match comp {
                Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(format!("path escapes tree root: {raw:?}"));
                }
            }
        }
        if parts.is_empty() {
            sorted.push(".".to_string());
        } else {
            sorted.push(parts.join("/"));
        }
    }
    sorted.sort();
    sorted.dedup();

    let mut input = String::new();
    for path in &sorted {
        if path == "." {
            input.push_str(tree_or_commit);
            input.push_str("^{tree}\n");
        } else {
            input.push_str(tree_or_commit);
            input.push(':');
            input.push_str(path);
            input.push('\n');
        }
    }

    let mut child = git_cmd(common_dir)
        .args(["cat-file", "--batch-check=%(objectname)"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn git cat-file --batch-check: {e}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "failed to open stdin for git cat-file".to_string())?;

    let write_handle = std::thread::spawn(move || -> std::io::Result<()> {
        stdin.write_all(input.as_bytes())?;
        stdin.flush()?;
        Ok(())
    });

    let out = child
        .wait_with_output()
        .map_err(|e| format!("failed to wait for git cat-file: {e}"))?;
    let _ = write_handle.join();

    if !out.status.success() {
        return Err(format!(
            "git cat-file --batch-check failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    if lines.len() != sorted.len() {
        return Err(format!(
            "git cat-file returned {} lines for {} paths",
            lines.len(),
            sorted.len()
        ));
    }

    let mut results = Vec::with_capacity(sorted.len());
    for (path, line) in sorted.into_iter().zip(lines) {
        let trimmed = line.trim();
        let oid = if trimmed.ends_with(" missing")
            || trimmed.is_empty()
            || !trimmed.bytes().all(|b| b.is_ascii_hexdigit())
        {
            "MISSING".to_string()
        } else {
            trimmed.to_string()
        };
        results.push((path, oid));
    }
    Ok(results)
}

pub fn target_checked_out_at(
    common_dir: &Path,
    target_ref: &str,
) -> Result<Option<PathBuf>, String> {
    let norm = normalize_target_ref(target_ref)?;
    let list = worktree_list(common_dir)?;
    Ok(list
        .into_iter()
        .find(|wt| wt.branch.as_deref() == Some(norm.as_str()))
        .map(|wt| wt.path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_repo(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "yylo-flow-git-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();

        let status = git_workdir_cmd(&dir)
            .args(["init", "-b", "main"])
            .status()
            .unwrap();
        assert!(status.success());

        fs::write(dir.join("a.txt"), "base\n").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/b.txt"), "hello\n").unwrap();

        assert!(git_workdir_cmd(&dir)
            .args(["add", "."])
            .status()
            .unwrap()
            .success());
        assert!(git_workdir_cmd(&dir)
            .args(["commit", "-m", "initial"])
            .env("GIT_AUTHOR_NAME", "tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .status()
            .unwrap()
            .success());
        dir
    }

    #[test]
    fn normalize_target_ref_validates_and_prefixes() {
        assert_eq!(normalize_target_ref("main").unwrap(), "refs/heads/main");
        assert_eq!(
            normalize_target_ref("release/v1").unwrap(),
            "refs/heads/release/v1"
        );
        assert_eq!(
            normalize_target_ref("refs/heads/dev").unwrap(),
            "refs/heads/dev"
        );
        for bad in ["", "-main", "a..b", "a@{0}", "a b", "a\x01b", "a//b", "a.lock"] {
            assert!(normalize_target_ref(bad).is_err(), "expected err for {bad:?}");
        }
    }

    #[test]
    fn discover_repo_worktrees_merge_tree_cas_and_batch_oids() {
        let repo = make_temp_repo("full");
        let ctx = discover_repo(&repo.join("sub")).unwrap();
        assert_eq!(ctx.repo_root, fs::canonicalize(&repo).unwrap());
        assert_eq!(ctx.flow_dir, ctx.git_common_dir.join("yylo-flow"));
        assert_eq!(ctx.project_hash.len(), 16);
        assert_eq!(detect_default_target(&ctx.git_common_dir), "refs/heads/main");

        let base_sha = rev_parse(&ctx.git_common_dir, "refs/heads/main")
            .unwrap()
            .unwrap();
        assert_eq!(rev_parse(&ctx.git_common_dir, "refs/heads/nope").unwrap(), None);

        // Checked out target detection
        let checked = target_checked_out_at(&ctx.git_common_dir, "main").unwrap();
        assert_eq!(checked, Some(fs::canonicalize(&repo).unwrap()));

        // Create worktree for task branch
        let wt1 = repo.parent().unwrap().join(format!("wt1-{}", ctx.project_hash));
        worktree_add(&ctx.git_common_dir, &wt1, "task/t1", &base_sha).unwrap();
        assert!(is_worktree_clean(&wt1).unwrap());

        // Discover repo from inside linked worktree resolves same common_dir & project_hash!
        let wt_ctx = discover_repo(&wt1).unwrap();
        assert_eq!(wt_ctx.git_common_dir, ctx.git_common_dir);
        assert_eq!(wt_ctx.project_hash, ctx.project_hash);

        // Commit a clean change on task/t1
        fs::write(wt1.join("c.txt"), "new file\n").unwrap();
        assert!(!is_worktree_clean(&wt1).unwrap());
        assert!(git_workdir_cmd(&wt1)
            .args(["add", "c.txt"])
            .status()
            .unwrap()
            .success());
        assert!(git_workdir_cmd(&wt1)
            .args(["commit", "-m", "add c"])
            .env("GIT_AUTHOR_NAME", "tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .status()
            .unwrap()
            .success());
        assert!(is_worktree_clean(&wt1).unwrap());

        let tip1 = rev_parse(&ctx.git_common_dir, "refs/heads/task/t1")
            .unwrap()
            .unwrap();
        assert!(is_ancestor(&ctx.git_common_dir, &base_sha, &tip1).unwrap());
        assert!(!is_ancestor(&ctx.git_common_dir, &tip1, &base_sha).unwrap());

        // In-memory clean merge + commit_tree + detached tree checkout
        let merged_tree = merge_tree_write_tree(&ctx.git_common_dir, &base_sha, &tip1)
            .unwrap()
            .unwrap();
        let merge_commit = commit_tree(
            &ctx.git_common_dir,
            &merged_tree,
            &[&base_sha, &tip1],
            "merge t1",
        )
        .unwrap();

        let detach_wt = repo
            .parent()
            .unwrap()
            .join(format!("wt-detach-{}", ctx.project_hash));
        worktree_add_detach(&ctx.git_common_dir, &detach_wt, &merged_tree).unwrap();
        assert!(detach_wt.join("c.txt").is_file());
        worktree_remove(&ctx.git_common_dir, &detach_wt).unwrap();

        // Batch tree OIDs
        let oids = batch_tree_oids(
            &ctx.git_common_dir,
            &merge_commit,
            &[
                "sub/b.txt".to_string(),
                "a.txt".to_string(),
                "does-not-exist.txt".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(oids.len(), 3);
        assert_eq!(oids[0].0, "a.txt");
        assert_ne!(oids[0].1, "MISSING");
        assert_eq!(oids[1].0, "does-not-exist.txt");
        assert_eq!(oids[1].1, "MISSING");
        assert_eq!(oids[2].0, "sub/b.txt");
        assert_ne!(oids[2].1, "MISSING");

        // CAS ref create, mismatch, update, list, delete
        let test_ref = "refs/yylo-flow/test-cas";
        assert!(update_ref_cas(&ctx.git_common_dir, test_ref, &tip1, None).unwrap());
        assert!(!update_ref_cas(&ctx.git_common_dir, test_ref, &merge_commit, None).unwrap());
        assert!(!update_ref_cas(&ctx.git_common_dir, test_ref, &merge_commit, Some(&base_sha)).unwrap());
        assert!(update_ref_cas(&ctx.git_common_dir, test_ref, &merge_commit, Some(&tip1)).unwrap());

        let listed = list_refs_prefix(&ctx.git_common_dir, "refs/yylo-flow/").unwrap();
        assert_eq!(listed, vec![(test_ref.to_string(), merge_commit.clone())]);

        delete_ref(&ctx.git_common_dir, test_ref).unwrap();
        assert_eq!(rev_parse(&ctx.git_common_dir, test_ref).unwrap(), None);

        // Conflict test with merge-tree
        fs::write(repo.join("a.txt"), "main-edit\n").unwrap();
        assert!(git_workdir_cmd(&repo)
            .args(["commit", "-am", "main edit"])
            .env("GIT_AUTHOR_NAME", "tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .status()
            .unwrap()
            .success());
        fs::write(wt1.join("a.txt"), "task-edit\n").unwrap();
        assert!(git_workdir_cmd(&wt1)
            .args(["commit", "-am", "task edit"])
            .env("GIT_AUTHOR_NAME", "tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .status()
            .unwrap()
            .success());
        let conflict = merge_tree_write_tree(
            &ctx.git_common_dir,
            "refs/heads/main",
            "refs/heads/task/t1",
        )
        .unwrap();
        assert_eq!(conflict, Err(vec!["a.txt".to_string()]));

        // Safe worktree_remove succeeds on clean worktree
        worktree_remove(&ctx.git_common_dir, &wt1).unwrap();
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn merge_tree_parses_spaces_quotes_add_add_and_modify_delete_conflicts_verbatim() {
        let repo = make_temp_repo("conflicts-z");
        let ctx = discover_repo(&repo).unwrap();

        fs::write(repo.join("file with space.txt"), "base\n").unwrap();
        fs::write(repo.join("quoted\"file.txt"), "base\n").unwrap();
        fs::write(repo.join("delmod.txt"), "base\n").unwrap();
        assert!(git_workdir_cmd(&repo).args(["add", "."]).status().unwrap().success());
        assert!(git_workdir_cmd(&repo)
            .args(["commit", "-m", "add special files"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success());
        let base = rev_parse(&ctx.git_common_dir, "refs/heads/main").unwrap().unwrap();

        assert!(git_workdir_cmd(&repo).args(["checkout", "-b", "side1"]).status().unwrap().success());
        fs::write(repo.join("file with space.txt"), "s1\n").unwrap();
        fs::write(repo.join("quoted\"file.txt"), "s1\n").unwrap();
        fs::remove_file(repo.join("delmod.txt")).unwrap();
        fs::write(repo.join("addadd.txt"), "s1\n").unwrap();
        assert!(git_workdir_cmd(&repo).args(["add", "-A"]).status().unwrap().success());
        assert!(git_workdir_cmd(&repo)
            .args(["commit", "-m", "side1"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success());

        assert!(git_workdir_cmd(&repo)
            .args(["checkout", "-b", "side2", &base])
            .status()
            .unwrap()
            .success());
        fs::write(repo.join("file with space.txt"), "s2\n").unwrap();
        fs::write(repo.join("quoted\"file.txt"), "s2\n").unwrap();
        fs::write(repo.join("delmod.txt"), "s2 modified\n").unwrap();
        fs::write(repo.join("addadd.txt"), "s2\n").unwrap();
        assert!(git_workdir_cmd(&repo).args(["add", "-A"]).status().unwrap().success());
        assert!(git_workdir_cmd(&repo)
            .args(["commit", "-m", "side2"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success());

        let mut conflicts = merge_tree_write_tree(&ctx.git_common_dir, "refs/heads/side1", "refs/heads/side2")
            .unwrap()
            .unwrap_err();
        conflicts.sort();
        assert_eq!(
            conflicts,
            vec![
                "addadd.txt".to_string(),
                "delmod.txt".to_string(),
                "file with space.txt".to_string(),
                "quoted\"file.txt".to_string(),
            ]
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn stale_deleted_worktree_is_pruned_and_recreated_cleanly() {
        let repo = make_temp_repo("stale-wt");
        let ctx = discover_repo(&repo).unwrap();
        let base = rev_parse(&ctx.git_common_dir, "refs/heads/main").unwrap().unwrap();
        let wt = repo.parent().unwrap().join(format!("wt-stale-{}", ctx.project_hash));
        worktree_add(&ctx.git_common_dir, &wt, "task/stale1", &base).unwrap();
        assert!(is_linked_worktree(&wt));
        assert!(!is_linked_worktree(&repo));

        // Manually delete worktree dir without telling git
        fs::remove_dir_all(&wt).unwrap();
        let list = worktree_list(&ctx.git_common_dir).unwrap();
        assert!(list.iter().any(|w| same_path(&w.path, &wt) && w.prunable));

        // worktree_add automatically prunes and recreates!
        worktree_add(&ctx.git_common_dir, &wt, "task/stale1", &base).unwrap();
        assert!(wt.join(".git").is_file());
        worktree_remove(&ctx.git_common_dir, &wt).unwrap();
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn sparse_path_validation_rejects_traversal_absolute_flags_and_nul() {
        assert_eq!(validate_sparse_path("packages/api").unwrap(), "packages/api");
        assert_eq!(validate_sparse_path("./packages/api/").unwrap(), "packages/api");
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../outside",
            "packages/../escape",
            "/etc/passwd",
            "-flag",
            "--cone",
            "a\0b",
            "a\\b",
        ] {
            assert!(
                validate_sparse_path(bad).is_err(),
                "expected validate_sparse_path({bad:?}) to fail"
            );
        }
    }

    #[test]
    fn sparse_worktree_notes_lock_reason_rerere_and_changed_files() {
        let repo = make_temp_repo("superpowers");
        fs::create_dir_all(repo.join("packages/api")).unwrap();
        fs::create_dir_all(repo.join("packages/web")).unwrap();
        fs::write(repo.join("packages/api/server.rs"), "fn main() {}\n").unwrap();
        fs::write(repo.join("packages/web/index.ts"), "export {};\n").unwrap();
        assert!(git_workdir_cmd(&repo).args(["add", "."]).status().unwrap().success());
        assert!(git_workdir_cmd(&repo)
            .args(["commit", "-m", "add packages"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success());

        let ctx = discover_repo(&repo).unwrap();
        let base = rev_parse(&ctx.git_common_dir, "refs/heads/main").unwrap().unwrap();

        // 1. Sparse worktree only materializes packages/api, NOT packages/web!
        let wt = repo.parent().unwrap().join(format!("wt-sparse-{}", ctx.project_hash));
        worktree_add_sparse(
            &ctx.git_common_dir,
            &wt,
            "task/sp1",
            &base,
            &["packages/api".to_string()],
        )
        .unwrap();
        assert!(wt.join("packages/api/server.rs").is_file());
        assert!(
            !wt.join("packages/web").exists(),
            "unrelated packages/web must NOT be materialized in sparse worktree"
        );

        // 2. Worktree lock reason parsing distinguishes yylo:<id> vs manual lock
        worktree_lock(&ctx.git_common_dir, &wt, "yylo:sp1").unwrap();
        let list = worktree_list(&ctx.git_common_dir).unwrap();
        let info = list.iter().find(|w| same_path(&w.path, &wt)).unwrap();
        assert!(info.locked);
        assert_eq!(info.lock_reason.as_deref(), Some("yylo:sp1"));
        assert!(is_yylo_locked(info));
        worktree_unlock(&ctx.git_common_dir, &wt).unwrap();

        // 3. Shared rerere setup creates 0o700 rr-cache and respects explicit false unless forced
        assert!(ensure_shared_rerere(&ctx.git_common_dir, false).unwrap());
        assert!(ctx.git_common_dir.join("rr-cache").is_dir());
        assert!(git_cmd(&ctx.git_common_dir)
            .args(["config", "rerere.enabled", "false"])
            .status()
            .unwrap()
            .success());
        assert!(!ensure_shared_rerere(&ctx.git_common_dir, false).unwrap());
        assert!(ensure_shared_rerere(&ctx.git_common_dir, true).unwrap());

        // 4. Commit a file in sparse worktree and verify changed_files + diff_trees + provenance notes
        fs::write(wt.join("packages/api/new file.rs"), "pub fn ok() {}\n").unwrap();
        assert!(git_workdir_cmd(&wt).args(["add", "."]).status().unwrap().success());
        assert!(git_workdir_cmd(&wt)
            .args(["commit", "-m", "add api file"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success());
        let tip = rev_parse(&ctx.git_common_dir, "refs/heads/task/sp1").unwrap().unwrap();
        let files = changed_files(&ctx.git_common_dir, &base, &tip).unwrap();
        assert_eq!(files, vec!["packages/api/new file.rs".to_string()]);
        let diff = String::from_utf8(diff_trees(&ctx.git_common_dir, &base, &tip, false).unwrap()).unwrap();
        assert!(diff.contains("pub fn ok() {}"));

        assert_eq!(read_provenance_note(&ctx.git_common_dir, &tip).unwrap(), None);
        let note_json = r#"{"task_id":"sp1","outcome":"fast_forward"}"#;
        attach_provenance_note(&ctx.git_common_dir, &tip, note_json).unwrap();
        assert_eq!(
            rev_parse(&ctx.git_common_dir, "refs/heads/task/sp1").unwrap().as_deref(),
            Some(tip.as_str()),
            "attaching provenance note must never mutate commit SHA"
        );
        assert_eq!(
            read_provenance_note(&ctx.git_common_dir, &tip).unwrap().as_deref(),
            Some(note_json)
        );

        worktree_remove(&ctx.git_common_dir, &wt).unwrap();
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn worktree_porcelain_and_lock_reason_parsing_all_edge_cases() {
        let porcelain_z = concat!(
            "worktree /tmp/main\0HEAD 1111\0branch refs/heads/main\0\0",
            "worktree /tmp/wt-noreason\0HEAD 2222\0branch refs/heads/task/t1\0locked\0\0",
            "worktree /tmp/wt-yylo\0HEAD 3333\0branch refs/heads/task/t2\0locked yylo:t2\0\0",
            "worktree /tmp/wt-manual\0HEAD 4444\0branch refs/heads/task/t3\0locked manual reason with spaces\0\0",
            "worktree /tmp/wt-other\0HEAD 5555\0branch refs/heads/task/t4\0locked yylo:other_task\0\0",
            "worktree /tmp/wt-multiline\0HEAD 6666\0branch refs/heads/task/t5\0locked yylo:t5\nkeep me \"safe\"\0\0",
        );
        let parsed = parse_worktree_porcelain_z(porcelain_z.as_bytes());
        assert_eq!(parsed.len(), 6);

        // locked with NO reason -> manual lock, NEVER yylo-locked
        assert!(parsed[1].locked);
        assert_eq!(parsed[1].lock_reason, None);
        assert!(!is_yylo_locked(&parsed[1]));
        assert!(!is_yylo_locked_for_task(&parsed[1], "t1"));

        // locked yylo:t2 -> matches ONLY t2, NOT other tasks
        assert!(parsed[2].locked);
        assert_eq!(parsed[2].lock_reason.as_deref(), Some("yylo:t2"));
        assert!(is_yylo_locked(&parsed[2]));
        assert!(is_yylo_locked_for_task(&parsed[2], "t2"));
        assert!(!is_yylo_locked_for_task(&parsed[2], "t3"));

        // manual reason with spaces
        assert!(parsed[3].locked);
        assert_eq!(
            parsed[3].lock_reason.as_deref(),
            Some("manual reason with spaces")
        );
        assert!(!is_yylo_locked(&parsed[3]));
        assert!(!is_yylo_locked_for_task(&parsed[3], "t3"));

        // yylo:other_task mismatch -> MUST NOT unlock for t4!
        assert!(parsed[4].locked);
        assert!(is_yylo_locked(&parsed[4]));
        assert!(!is_yylo_locked_for_task(&parsed[4], "t4"));
        assert!(is_yylo_locked_for_task(&parsed[4], "other_task"));

        // multiline reason starting with yylo:t5\n... -> NOT exact yylo:t5 lock!
        assert!(parsed[5].locked);
        assert_eq!(
            parsed[5].lock_reason.as_deref(),
            Some("yylo:t5\nkeep me \"safe\"")
        );
        assert!(!is_yylo_locked(&parsed[5]));
        assert!(!is_yylo_locked_for_task(&parsed[5], "t5"));

        // Line-based C-quoted porcelain unquoting
        let line_porcelain = "worktree /tmp/wt-q\nHEAD 7777\nbranch refs/heads/task/t6\nlocked \"line1\\nline2 \\\"quoted\\\"\"\n\n";
        let line_parsed = parse_worktree_porcelain(line_porcelain);
        assert_eq!(line_parsed.len(), 1);
        assert!(line_parsed[0].locked);
        assert_eq!(
            line_parsed[0].lock_reason.as_deref(),
            Some("line1\nline2 \"quoted\"")
        );
        assert!(!is_yylo_locked(&line_parsed[0]));
    }

    #[test]
    fn sparse_validation_rejects_dot_git_nonexistent_file_symlink_and_preserves_main_repo() {
        assert!(validate_sparse_path(".git").is_err());
        assert!(validate_sparse_path("packages/.git").is_err());
        assert!(validate_sparse_path("./-bad").is_err());

        let repo = make_temp_repo("sparse-edge");
        fs::create_dir_all(repo.join("packages/my api")).unwrap();
        fs::create_dir_all(repo.join("packages/web")).unwrap();
        fs::write(repo.join("packages/my api/a.rs"), "pub fn a() {}\n").unwrap();
        fs::write(repo.join("packages/web/w.ts"), "export {};\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("my api", repo.join("packages/symdir")).unwrap();
        }
        assert!(git_workdir_cmd(&repo).args(["add", "."]).status().unwrap().success());
        assert!(git_workdir_cmd(&repo)
            .args(["commit", "-m", "add edge dirs"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success());

        let ctx = discover_repo(&repo).unwrap();
        let base = rev_parse(&ctx.git_common_dir, "refs/heads/main").unwrap().unwrap();
        let wt_bad = repo.parent().unwrap().join(format!("wt-bad-{}", ctx.project_hash));

        // Non-existent dir -> fails fast with ZERO orphaned branch or worktree!
        let err_missing = worktree_add_sparse(
            &ctx.git_common_dir,
            &wt_bad,
            "task/missing-dir",
            &base,
            &["does/not/exist".to_string()],
        )
        .unwrap_err();
        assert!(err_missing.contains("does not exist"), "got: {err_missing}");
        assert!(!wt_bad.exists());
        assert_eq!(rev_parse(&ctx.git_common_dir, "refs/heads/task/missing-dir").unwrap(), None);

        // Regular file -> fails fast with ZERO orphaned branch or worktree!
        let err_file = worktree_add_sparse(
            &ctx.git_common_dir,
            &wt_bad,
            "task/file-path",
            &base,
            &["packages/my api/a.rs".to_string()],
        )
        .unwrap_err();
        assert!(err_file.contains("not a directory"), "got: {err_file}");
        assert_eq!(rev_parse(&ctx.git_common_dir, "refs/heads/task/file-path").unwrap(), None);

        // Git symlink (blob mode 120000) -> fails fast!
        #[cfg(unix)]
        {
            let err_sym = worktree_add_sparse(
                &ctx.git_common_dir,
                &wt_bad,
                "task/sym-path",
                &base,
                &["packages/symdir".to_string()],
            )
            .unwrap_err();
            assert!(err_sym.contains("not a directory"), "got: {err_sym}");
            assert_eq!(rev_parse(&ctx.git_common_dir, "refs/heads/task/sym-path").unwrap(), None);
        }

        // Valid path with spaces works AND main repo remains non-sparse!
        let wt_ok = repo.parent().unwrap().join(format!("wt-space-{}", ctx.project_hash));
        worktree_add_sparse(
            &ctx.git_common_dir,
            &wt_ok,
            "task/space-ok",
            &base,
            &["packages/my api".to_string()],
        )
        .unwrap();
        assert!(wt_ok.join("packages/my api/a.rs").is_file());
        assert!(!wt_ok.join("packages/web").exists());
        assert_eq!(
            sparse_checkout_dirs(&wt_ok).unwrap(),
            Some(vec!["packages/my api".to_string()])
        );
        // Main repo MUST remain non-sparse!
        assert_eq!(sparse_checkout_dirs(&repo).unwrap(), None);
        assert!(repo.join("packages/web/w.ts").is_file());

        worktree_remove(&ctx.git_common_dir, &wt_ok).unwrap();
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn diff_trees_ignores_color_always_and_ext_diff_and_root_changed_files_works() {
        let repo = make_temp_repo("diff-plumbing");
        let ctx = discover_repo(&repo).unwrap();
        let root_sha = rev_parse(&ctx.git_common_dir, "refs/heads/main").unwrap().unwrap();

        // Root commit changed_files_root lists exact files in root commit!
        let mut root_files = changed_files_root(&ctx.git_common_dir, &root_sha).unwrap();
        root_files.sort();
        assert_eq!(root_files, vec!["a.txt".to_string(), "sub/b.txt".to_string()]);

        // Configure hostile porcelain diff settings in repo config!
        assert!(git_workdir_cmd(&repo)
            .args(["config", "color.ui", "always"])
            .status()
            .unwrap()
            .success());
        assert!(git_workdir_cmd(&repo)
            .args(["config", "diff.external", "echo"])
            .status()
            .unwrap()
            .success());

        fs::write(repo.join("a.txt"), "updated\n").unwrap();
        assert!(git_workdir_cmd(&repo)
            .args(["commit", "-am", "update a"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success());
        let tip = rev_parse(&ctx.git_common_dir, "refs/heads/main").unwrap().unwrap();

        let diff = String::from_utf8(diff_trees(&ctx.git_common_dir, &root_sha, &tip, false).unwrap())
            .unwrap();
        assert!(!diff.contains('\x1b'), "ANSI escape leaked into diff: {diff:?}");
        assert!(diff.contains("+updated"), "diff.external hijacked output: {diff:?}");
        assert!(diff.contains("--- a/a.txt"), "expected unified diff header: {diff:?}");

        let _ = fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_shared_rerere_rejects_symlink_rr_cache() {
        use std::os::unix::fs::symlink;
        let repo = make_temp_repo("rerere-sym");
        let ctx = discover_repo(&repo).unwrap();
        let outside = repo.parent().unwrap().join(format!("outside-rr-{}", ctx.project_hash));
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, ctx.git_common_dir.join("rr-cache")).unwrap();

        let err = ensure_shared_rerere(&ctx.git_common_dir, true).unwrap_err();
        assert!(err.contains("symlink"), "expected symlink refusal, got: {err}");

        let _ = fs::remove_dir_all(&outside);
        let _ = fs::remove_dir_all(&repo);
    }
}
