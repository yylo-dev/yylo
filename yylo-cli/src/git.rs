use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use crate::types::ProjectContext;

const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Computes a 64-bit FNV-1a hash encoded as 16 lowercase hexadecimal characters.
pub fn fnv1a_hex(input: &str) -> String {
    let mut hash = FNV1A_OFFSET_BASIS;
    for &b in input.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    format!("{hash:016x}")
}

/// Resolves the root directory for YYLO persistent state.
///
/// Precedence:
/// 1. `YYLO_STATE_DIR`
/// 2. `$XDG_STATE_HOME/yylo`
/// 3. `$HOME/.local/state/yylo`
/// 4. `/tmp/yylo-state-<USER|pid>`
pub fn default_state_root() -> PathBuf {
    resolve_state_root_from(|k| env::var_os(k))
}

fn resolve_state_root_from<F>(lookup: F) -> PathBuf
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(dir) = non_empty_os(&lookup, "YYLO_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = non_empty_os(&lookup, "XDG_STATE_HOME") {
        return PathBuf::from(xdg).join("yylo");
    }
    if let Some(home) = non_empty_os(&lookup, "HOME") {
        return PathBuf::from(home).join(".local").join("state").join("yylo");
    }
    let suffix = non_empty_os(&lookup, "USER")
        .and_then(|u| u.into_string().ok())
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty() && !u.contains('/') && !u.contains('\\') && !u.contains('\0'))
        .unwrap_or_else(|| std::process::id().to_string());
    PathBuf::from(format!("/tmp/yylo-state-{suffix}"))
}

fn non_empty_os<F>(lookup: &F, key: &str) -> Option<OsString>
where
    F: Fn(&str) -> Option<OsString>,
{
    let val = lookup(key)?;
    if val.is_empty() {
        return None;
    }
    // Treat whitespace-only UTF-8 values as unset.
    if let Some(s) = val.to_str() {
        if s.trim().is_empty() {
            return None;
        }
    }
    Some(val)
}

/// Discovers the project root, git common directory, and state namespace for `cwd`
/// using pure filesystem syscalls (zero `git` subprocesses).
pub fn discover_project(cwd: &Path) -> ProjectContext {
    discover_project_with_state_root(cwd, default_state_root())
}

fn discover_project_with_state_root(cwd: &Path, state_root: PathBuf) -> ProjectContext {
    let canonical_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());

    let start_dir = match fs::metadata(&canonical_cwd) {
        Ok(meta) if meta.is_file() => canonical_cwd.parent().unwrap_or(canonical_cwd.as_path()),
        _ => canonical_cwd.as_path(),
    };

    let mut found_root: Option<PathBuf> = None;
    let mut git_common_dir: Option<PathBuf> = None;

    let mut cur: Option<&Path> = Some(start_dir);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if let Ok(meta) = fs::metadata(&dot_git) {
            if meta.is_dir() {
                let common = fs::canonicalize(&dot_git).unwrap_or(dot_git);
                found_root = Some(dir.to_path_buf());
                git_common_dir = Some(common);
                break;
            } else if meta.is_file() {
                if let Some(common) = resolve_git_file(dir, &dot_git) {
                    found_root = Some(dir.to_path_buf());
                    git_common_dir = Some(common);
                    break;
                }
            }
        }
        cur = dir.parent();
    }

    let project_root = match found_root {
        Some(root) => fs::canonicalize(&root).unwrap_or(root),
        None => start_dir.to_path_buf(),
    };

    let project_hash = fnv1a_hex(&project_root.to_string_lossy());
    let state_dir = state_root.join("p").join(&project_hash);

    ProjectContext {
        cwd: canonical_cwd,
        project_root,
        git_common_dir,
        project_hash,
        state_dir,
    }
}

/// Parses a `.git` file (`gitdir: <path>`) used by linked worktrees and submodules,
/// resolving its `<gitdir>/commondir` if present to obtain the canonical common git dir.
fn resolve_git_file(project_root: &Path, dot_git: &Path) -> Option<PathBuf> {
    let content = fs::read_to_string(dot_git).ok()?;
    let raw_gitdir = parse_gitdir_line(&content)?;

    let gitdir_path = Path::new(raw_gitdir);
    let resolved_gitdir = if gitdir_path.is_absolute() {
        gitdir_path.to_path_buf()
    } else {
        project_root.join(gitdir_path)
    };
    let canonical_gitdir = fs::canonicalize(&resolved_gitdir).unwrap_or(resolved_gitdir);

    let commondir_path = canonical_gitdir.join("commondir");
    if let Ok(common_raw) = fs::read_to_string(&commondir_path) {
        let rel = common_raw
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        if !rel.is_empty() {
            let candidate = Path::new(rel);
            let resolved_common = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                canonical_gitdir.join(candidate)
            };
            return Some(fs::canonicalize(&resolved_common).unwrap_or(resolved_common));
        }
    }

    Some(canonical_gitdir)
}

fn parse_gitdir_line(content: &str) -> Option<&str> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("gitdir:") {
            let path = rest.trim();
            if !path.is_empty() {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let dir = env::temp_dir().join(format!("yylo-git-test-{label}-{pid}-{seq}"));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp test dir");
            let canonical = fs::canonicalize(&dir).unwrap_or(dir);
            Self { path: canonical }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn fnv1a_known_vectors_and_format() {
        assert_eq!(fnv1a_hex(""), "cbf29ce484222325");
        assert_eq!(fnv1a_hex("a"), "af63dc4c8601ec8c");
        assert_eq!(fnv1a_hex("foobar"), "85944171f73967e8");

        let h = fnv1a_hex("/Users/example/project");
        assert_eq!(h.len(), 16);
        assert!(h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    }

    #[test]
    fn state_root_precedence() {
        let yylo = resolve_state_root_from(|k| match k {
            "YYLO_STATE_DIR" => Some(OsString::from("/custom/yylo")),
            "XDG_STATE_HOME" => Some(OsString::from("/xdg/state")),
            "HOME" => Some(OsString::from("/home/user")),
            _ => None,
        });
        assert_eq!(yylo, PathBuf::from("/custom/yylo"));

        let xdg = resolve_state_root_from(|k| match k {
            "YYLO_STATE_DIR" => Some(OsString::from("")),
            "XDG_STATE_HOME" => Some(OsString::from("/xdg/state")),
            "HOME" => Some(OsString::from("/home/user")),
            _ => None,
        });
        assert_eq!(xdg, PathBuf::from("/xdg/state/yylo"));

        let home = resolve_state_root_from(|k| match k {
            "XDG_STATE_HOME" => Some(OsString::from("   ")),
            "HOME" => Some(OsString::from("/home/user")),
            _ => None,
        });
        assert_eq!(home, PathBuf::from("/home/user/.local/state/yylo"));

        let user_fallback = resolve_state_root_from(|k| match k {
            "USER" => Some(OsString::from("alice")),
            _ => None,
        });
        assert_eq!(user_fallback, PathBuf::from("/tmp/yylo-state-alice"));

        let pid_fallback = resolve_state_root_from(|_| None);
        assert_eq!(
            pid_fallback,
            PathBuf::from(format!("/tmp/yylo-state-{}", std::process::id()))
        );
    }

    #[test]
    fn discover_standard_git_repo_from_nested_subdir() {
        let tmp = TempDir::new("stdrepo");
        let repo = tmp.path.join("my-repo");
        let dot_git = repo.join(".git");
        let nested = repo.join("crates").join("core").join("src");
        fs::create_dir_all(&dot_git).unwrap();
        fs::create_dir_all(&nested).unwrap();

        let state_root = tmp.path.join("state");
        let ctx = discover_project_with_state_root(&nested, state_root.clone());

        assert_eq!(ctx.cwd, nested);
        assert_eq!(ctx.project_root, repo);
        assert_eq!(ctx.git_common_dir, Some(dot_git));
        assert_eq!(ctx.project_hash, fnv1a_hex(&repo.to_string_lossy()));
        assert_eq!(ctx.state_dir, state_root.join("p").join(&ctx.project_hash));
    }

    #[test]
    fn discover_linked_worktree_with_relative_gitdir_and_commondir() {
        let tmp = TempDir::new("worktree");
        let main_repo = tmp.path.join("main-repo");
        let main_git = main_repo.join(".git");
        let wt_gitdir = main_git.join("worktrees").join("feature-a");
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();

        let worktree = tmp.path.join("wt-feature-a");
        let worktree_sub = worktree.join("apps").join("cli");
        fs::create_dir_all(&worktree_sub).unwrap();
        fs::write(
            worktree.join(".git"),
            "gitdir: ../main-repo/.git/worktrees/feature-a\n",
        )
        .unwrap();

        let state_root = tmp.path.join("state");
        let main_ctx = discover_project_with_state_root(&main_repo, state_root.clone());
        let wt_ctx = discover_project_with_state_root(&worktree_sub, state_root.clone());

        assert_eq!(wt_ctx.cwd, worktree_sub);
        assert_eq!(wt_ctx.project_root, worktree);
        assert_eq!(wt_ctx.git_common_dir, Some(main_git.clone()));
        assert_eq!(main_ctx.git_common_dir, Some(main_git));

        // Main repo and linked worktree share git_common_dir, but get distinct state namespaces.
        assert_ne!(wt_ctx.project_hash, main_ctx.project_hash);
        assert_ne!(wt_ctx.state_dir, main_ctx.state_dir);
        assert_eq!(
            wt_ctx.state_dir,
            state_root.join("p").join(&wt_ctx.project_hash)
        );
    }

    #[test]
    fn discover_linked_worktree_with_absolute_gitdir() {
        let tmp = TempDir::new("abs-wt");
        let main_git = tmp.path.join("bare.git");
        let wt_gitdir = main_git.join("worktrees").join("wt1");
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::write(wt_gitdir.join("commondir"), "../..\r\n").unwrap();

        let worktree = tmp.path.join("wt1");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\r\n", wt_gitdir.display()),
        )
        .unwrap();

        let ctx = discover_project_with_state_root(&worktree, tmp.path.join("state"));
        assert_eq!(ctx.project_root, worktree);
        assert_eq!(ctx.git_common_dir, Some(main_git));
    }

    #[test]
    fn discover_non_git_directory_falls_back_to_cwd() {
        let tmp = TempDir::new("nogit");
        let plain = tmp.path.join("scratch");
        fs::create_dir_all(&plain).unwrap();

        // Only verify fallback when temp_dir itself has no ancestor .git; otherwise verify consistency.
        let ctx = discover_project_with_state_root(&plain, tmp.path.join("state"));
        assert_eq!(ctx.cwd, plain);
        assert_eq!(ctx.project_hash, fnv1a_hex(&ctx.project_root.to_string_lossy()));
        if ctx.git_common_dir.is_none() {
            assert_eq!(ctx.project_root, plain);
        }
    }
}
