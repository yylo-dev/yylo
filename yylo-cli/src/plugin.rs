use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Searches `$PATH` (or checks a direct path containing `/`) for an executable file named `bin`.
pub fn find_in_path(bin: &str) -> Option<PathBuf> {
    if bin.is_empty() {
        return None;
    }

    if bin.contains('/') || bin.contains('\\') {
        let p = PathBuf::from(bin);
        return is_executable_file(&p).then_some(p);
    }

    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(bin);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Maps a plugin subcommand name to its target binary and any leading subcommand arguments.
///
/// Returns `(static_binary, prefix_args, owned_binary)`:
/// - Known built-in mappings populate `static_binary` and set `owned_binary = None`:
///   - `ledger` -> `("yylo-ledger", [], None)`
///   - `kanban` -> `("yylo-ledger", [], None)`
///   - `wiki` -> `("yylo-ledger", ["wiki"], None)`
///   - `benchmark` -> `("yylo-benchmark", [], None)`
/// - Any other plugin `<name>` resolves dynamically to `("", [], Some("yylo-<name>"))`.
pub fn resolve_plugin_binary(name: &str) -> (&'static str, Vec<String>, Option<String>) {
    match name {
        "ledger" | "kanban" => ("yylo-ledger", Vec::new(), None),
        "wiki" => ("yylo-ledger", vec!["wiki".to_string()], None),
        "benchmark" => ("yylo-benchmark", Vec::new(), None),
        other => ("", Vec::new(), Some(format!("yylo-{other}"))),
    }
}

/// Resolves the project wiki directory for `cwd` without delegating to an external binary,
/// matching `yylo-ledger wiki --path` precedence 100%:
/// 1. `<project_root>/.juno_task/wiki` if it exists
/// 2. `<project_root>/.yylo/wiki` if it exists
/// 3. `<git_common_dir>/yylo-ledger/wiki` if inside a Git repository
/// 4. `<project_root>/.yylo/ledger/wiki` outside a Git repository
pub fn resolve_wiki_path(cwd: &Path) -> PathBuf {
    let ctx = crate::git::discover_project(cwd);
    resolve_wiki_path_for_ctx(&ctx)
}

fn resolve_wiki_path_for_ctx(ctx: &crate::types::ProjectContext) -> PathBuf {
    let root = fs::canonicalize(&ctx.project_root).unwrap_or_else(|_| ctx.project_root.clone());
    let juno_wiki = root.join(".juno_task").join("wiki");
    if juno_wiki.exists() {
        return fs::canonicalize(&juno_wiki).unwrap_or(juno_wiki);
    }
    let yylo_wiki = root.join(".yylo").join("wiki");
    if yylo_wiki.exists() {
        return fs::canonicalize(&yylo_wiki).unwrap_or(yylo_wiki);
    }
    if let Some(ref git_common) = ctx.git_common_dir {
        let canon_git = fs::canonicalize(git_common).unwrap_or_else(|_| git_common.clone());
        return canon_git.join("yylo-ledger").join("wiki");
    }
    root.join(".yylo").join("ledger").join("wiki")
}

/// Resolves the actual executable path for a plugin binary.
///
/// For `yylo-ledger`:
/// 1. If `YYLO_LEDGER_BIN` is set and non-empty, strictly honor it (return `None` if missing
///    or non-executable — NEVER silently fall back to a different binary!).
/// 2. Sibling `yylo-ledger` or `yylo-ledger-v1` adjacent to the current `yylo` binary (`bin/`).
/// 3. `yylo-ledger-v1` on `$PATH`.
/// 4. `yylo-ledger` on `$PATH`.
pub fn find_plugin_executable(bin: &str) -> Option<PathBuf> {
    if bin == "yylo-ledger" {
        if let Some(override_bin) = configured_ledger_bin_override() {
            return find_in_path(&override_bin);
        }
        // Check sibling binaries next to the invoked argv[0] / current_exe dir (standalone bundle)
        if let Some(found) =
            find_in_sibling_dirs(&sibling_bin_dirs(), &["yylo-ledger", "yylo-ledger-v1"])
        {
            return Some(found);
        }
        if let Some(found) = find_in_path("yylo-ledger-v1") {
            return Some(found);
        }
    }
    if matches!(bin, "yylo-task" | "yylo-merge" | "yylo-flow") {
        if let Some(found) = find_in_sibling_dirs(&sibling_bin_dirs(), &[bin]) {
            return Some(found);
        }
    }
    find_in_path(bin)
}

pub fn configured_ledger_bin_override() -> Option<String> {
    env::var("YYLO_LEDGER_BIN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn find_in_sibling_dirs(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    // Pass 1: prefer native compiled binaries over legacy `#!` script wrappers
    // (e.g. in ~/.local/bin where `yylo-ledger` is legacy Python and `yylo-ledger-v1` is native Rust).
    for base_dir in dirs {
        for candidate_name in names {
            let candidate = base_dir.join(candidate_name);
            if is_executable_file(&candidate) && is_native_binary(&candidate) {
                return Some(candidate);
            }
        }
    }
    // Pass 2: fall back to any executable script in sibling dirs.
    for base_dir in dirs {
        for candidate_name in names {
            let candidate = base_dir.join(candidate_name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn sibling_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    // Check argv[0] directory first (preserves standalone `bin/` symlink directory!)
    if let Some(argv0) = env::args_os().next() {
        let p = PathBuf::from(argv0);
        if let Some(parent) = p.parent() {
            if !parent.as_os_str().is_empty() {
                dirs.push(parent.to_path_buf());
            }
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            let pb = parent.to_path_buf();
            if !dirs.contains(&pb) {
                dirs.push(pb);
            }
        }
    }
    dirs
}

/// Returns true if the resolved executable is a native compiled binary (not a `#!` script wrapper).
pub fn is_native_binary(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    use std::io::Read;
    let mut magic = [0u8; 4];
    let Ok(n) = f.read(&mut magic) else {
        return false;
    };
    if n < 2 {
        return false;
    }
    // Reject shebang scripts (`#!`); native Mach-O / ELF / PE binaries start with binary magic
    !(magic[0] == b'#' && magic[1] == b'!')
}

/// Dispatches an external Git-style plugin (`yylo-<name>`) directly via `execve`.
///
/// Honors `YYLO_DRY_RUN_EXEC=1` by printing a JSON dispatch payload to stdout and returning `Ok(0)`.
/// Returns `Ok(127)` with an actionable hint if the plugin binary is not found on `$PATH`.
pub fn exec_plugin(name: &str, args: &[String]) -> Result<u8, String> {
    if name == "wiki" && matches!(args, [arg] if arg == "--path" || arg == "path") {
        let cwd = env::current_dir()
            .map_err(|e| format!("failed to determine current directory: {e}"))?;
        let wiki_path = resolve_wiki_path(&cwd);
        println!("{}", wiki_path.display());
        return Ok(0);
    }

    let (static_bin, mut full_args, owned_bin) = resolve_plugin_binary(name);
    let bin = owned_bin.as_deref().unwrap_or(static_bin);
    full_args.extend(args.iter().cloned());

    if env::var("YYLO_DRY_RUN_EXEC").ok().as_deref() == Some("1") {
        let resolved = find_plugin_executable(bin);
        println!(
            "{}",
            format_dry_run_json(name, bin, resolved.as_deref(), &full_args)
        );
        return Ok(0);
    }

    let Some(bin_path) = find_plugin_executable(bin) else {
        if bin == "yylo-ledger" {
            if let Some(override_bin) = configured_ledger_bin_override() {
                eprintln!(
                    "YYLO_LEDGER_BIN='{override_bin}' not found or not executable (unset YYLO_LEDGER_BIN or point it to a valid yylo-ledger binary)."
                );
                return Ok(127);
            }
        }
        eprintln!(
            "Plugin '{bin}' not found on PATH. Install '{bin}' or run v2 @yylo/cli for legacy commands."
        );
        return Ok(127);
    };

    exec_binary(&bin_path, bin, &full_args)
}

#[cfg(unix)]
fn exec_binary(bin_path: &Path, display_bin: &str, args: &[String]) -> Result<u8, String> {
    use std::os::unix::process::CommandExt;

    let err = Command::new(bin_path).args(args).exec();
    Err(format!("failed to exec plugin '{display_bin}': {err}"))
}

#[cfg(not(unix))]
fn exec_binary(bin_path: &Path, display_bin: &str, args: &[String]) -> Result<u8, String> {
    let status = Command::new(bin_path)
        .args(args)
        .status()
        .map_err(|e| format!("failed to run plugin '{display_bin}': {e}"))?;
    Ok(status.code().unwrap_or(1) as u8)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn format_dry_run_json(
    name: &str,
    bin: &str,
    resolved: Option<&Path>,
    args: &[String],
) -> String {
    let args_json: Vec<String> = args.iter().map(|a| json_escape(a)).collect();
    let resolved_json = match resolved {
        Some(p) => json_escape(&p.display().to_string()),
        None => "null".to_string(),
    };
    format!(
        "{{\"plugin\":{},\"binary\":{},\"resolved\":{},\"args\":[{}]}}",
        json_escape(name),
        json_escape(bin),
        resolved_json,
        args_json.join(",")
    )
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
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
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_builtin_and_generic_plugin_binaries() {
        assert_eq!(resolve_plugin_binary("ledger"), ("yylo-ledger", vec![], None));
        assert_eq!(resolve_plugin_binary("kanban"), ("yylo-ledger", vec![], None));
        assert_eq!(
            resolve_plugin_binary("wiki"),
            ("yylo-ledger", vec!["wiki".to_string()], None)
        );
        assert_eq!(
            resolve_plugin_binary("benchmark"),
            ("yylo-benchmark", vec![], None)
        );
        assert_eq!(
            resolve_plugin_binary("task"),
            ("", vec![], Some("yylo-task".to_string()))
        );
    }

    #[test]
    fn formats_dry_run_json_cleanly() {
        let json = format_dry_run_json(
            "wiki",
            "yylo-ledger",
            Some(Path::new("/usr/local/bin/yylo-ledger")),
            &["wiki".to_string(), "search".to_string(), "auth \"v3\"".to_string()],
        );
        assert_eq!(
            json,
            r#"{"plugin":"wiki","binary":"yylo-ledger","resolved":"/usr/local/bin/yylo-ledger","args":["wiki","search","auth \"v3\""]}"#
        );
    }

    #[test]
    fn find_in_path_locates_standard_binary_and_rejects_missing() {
        assert!(find_in_path("sh").is_some());
        assert!(find_in_path("yylo-definitely-does-not-exist-xyz-999").is_none());
        assert!(find_in_path("").is_none());
    }

    #[test]
    fn missing_plugin_returns_127_without_dry_run() {
        // Only run if YYLO_DRY_RUN_EXEC is not forced externally
        if env::var("YYLO_DRY_RUN_EXEC").ok().as_deref() != Some("1") {
            let code = exec_plugin("nonexistent-plugin-xyz-999", &[]).unwrap();
            assert_eq!(code, 127);
        }
    }

    #[test]
    fn resolve_wiki_path_respects_juno_task_yylo_and_default_precedence() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!("yylo-wiki-path-{}-{nanos}", std::process::id()));
        let nested = root.join("packages").join("app");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        let canon_root = fs::canonicalize(&root).unwrap();

        // 1. Neither exists inside a git repo -> defaults to <git_common_dir>/yylo-ledger/wiki
        assert_eq!(
            resolve_wiki_path(&nested),
            canon_root.join(".git").join("yylo-ledger").join("wiki")
        );

        // 2. Only .yylo/wiki exists -> picks <project_root>/.yylo/wiki
        fs::create_dir_all(root.join(".yylo").join("wiki")).unwrap();
        assert_eq!(
            resolve_wiki_path(&nested),
            canon_root.join(".yylo").join("wiki")
        );

        // 3. Both exist -> prefers <project_root>/.juno_task/wiki
        fs::create_dir_all(root.join(".juno_task").join("wiki")).unwrap();
        assert_eq!(
            resolve_wiki_path(&nested),
            canon_root.join(".juno_task").join("wiki")
        );

        // 4. Outside a git repo (when no ancestor .git exists) -> <project_root>/.yylo/ledger/wiki
        let no_git_ctx = crate::types::ProjectContext {
            cwd: canon_root.clone(),
            project_root: canon_root.clone(),
            git_common_dir: None,
            project_hash: "0".to_string(),
            state_dir: canon_root.join("state"),
        };
        let _ = fs::remove_dir_all(root.join(".juno_task"));
        let _ = fs::remove_dir_all(root.join(".yylo"));
        assert_eq!(
            resolve_wiki_path_for_ctx(&no_git_ctx),
            canon_root.join(".yylo").join("ledger").join("wiki")
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn invalid_yylo_ledger_bin_override_never_silently_falls_back() {
        let prev = env::var_os("YYLO_LEDGER_BIN");
        env::set_var("YYLO_LEDGER_BIN", "/nonexistent/yylo-ledger-does-not-exist");
        let resolved = find_plugin_executable("yylo-ledger");
        match prev {
            Some(v) => env::set_var("YYLO_LEDGER_BIN", v),
            None => env::remove_var("YYLO_LEDGER_BIN"),
        }
        assert_eq!(
            resolved, None,
            "invalid YYLO_LEDGER_BIN must not silently fall back to sibling/PATH binary"
        );
    }

    #[test]
    fn sibling_ledger_prefers_yylo_ledger_over_yylo_ledger_v1() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("yylo-sibling-bin-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let v1 = dir.join("yylo-ledger-v1");
        let clean = dir.join("yylo-ledger");
        fs::write(&v1, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&v1, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Only yylo-ledger-v1 exists -> falls back to yylo-ledger-v1
        assert_eq!(
            find_in_sibling_dirs(&[dir.clone()], &["yylo-ledger", "yylo-ledger-v1"]),
            Some(v1.clone())
        );

        // Both exist -> prefers clean yylo-ledger
        fs::write(&clean, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&clean, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(
            find_in_sibling_dirs(&[dir.clone()], &["yylo-ledger", "yylo-ledger-v1"]),
            Some(clean.clone())
        );

        // When yylo-ledger is a `#!` script and yylo-ledger-v1 is a native binary, prefer native v1
        fs::write(&v1, b"\xCF\xFA\xED\xFEnative-macho-stub").unwrap();
        assert_eq!(
            find_in_sibling_dirs(&[dir.clone()], &["yylo-ledger", "yylo-ledger-v1"]),
            Some(v1)
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
