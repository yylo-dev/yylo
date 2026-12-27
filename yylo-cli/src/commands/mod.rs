use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::cli;
use crate::config;
use crate::git;
use crate::git_ops::{self, HookStatus};
use crate::harness;
use crate::migrate::{self, MigrateOptions};
use crate::models;
use crate::plugin;
use crate::rules;
use crate::scope;
use crate::types::{
    CommandAction, Config, Harness, HookAction, InitMode, LaunchSurface, ProjectContext,
    ScopePointer, SyncAction, VERSION,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProjectKind {
    Rust,
    Node { lockfile: &'static str, install: &'static [&'static str], test_cmd: &'static str },
    Python,
    Go,
    Generic,
}

/// Top-level CLI entry point dispatching every `CommandAction`.
pub fn run(argv: &[String]) -> Result<u8, String> {
    let surface = LaunchSurface::from_argv0(argv.first().map(String::as_str).unwrap_or("yy"));
    let action = cli::parse_args(argv)?;

    match action {
        CommandAction::Version => {
            println!("yylo {VERSION} ({})", surface.as_str());
            Ok(0)
        }
        CommandAction::Help { topic } => {
            print!("{}", render_help(surface, topic.as_deref()));
            Ok(0)
        }
        CommandAction::Init {
            mode,
            git_hooks,
            force,
        } => cmd_init(mode, git_hooks, force),
        CommandAction::Doctor { deps_only } => cmd_doctor(deps_only),
        CommandAction::Info => cmd_info(false),
        CommandAction::Where => cmd_info(true),
        CommandAction::ListSessions => cmd_list_sessions(),
        CommandAction::Use { harness, model } => cmd_use(harness, model),
        CommandAction::PiAuth { args } => harness::pi::exec_pi_auth(&args),
        CommandAction::Checkpoint { label, json } => cmd_checkpoint(label.as_deref(), json),
        CommandAction::Undo {
            list,
            apply,
            target_ref,
        } => cmd_undo(list, apply, target_ref.as_deref()),
        CommandAction::Diff { stat } => cmd_diff(stat),
        CommandAction::Sync(sync_action) => cmd_sync(sync_action),
        CommandAction::Hook(hook_action) => cmd_hook(hook_action),
        CommandAction::Migrate {
            apply,
            include_ledger,
            force,
            json,
        } => {
            let cwd = current_dir()?;
            migrate::run_v2_to_v3(
                &cwd,
                &MigrateOptions {
                    apply,
                    include_ledger,
                    force,
                    json,
                },
            )
        }
        CommandAction::Plugin { name, args } => plugin::exec_plugin(&name, &args),
        CommandAction::Launch(req) => {
            if let Some(ref raw_ref) = req.ref_name {
                scope::validate_ref_name(raw_ref)?;
            }
            let cwd = current_dir()?;
            let ctx = git::discover_project(&cwd);
            let cfg = config::load_config(&ctx.project_root);
            harness::prepare_and_exec(&req, &cfg, &ctx)
        }
    }
}

fn current_dir() -> Result<PathBuf, String> {
    env::current_dir().map_err(|e| format!("failed to determine current directory: {e}"))
}

#[cfg(unix)]
fn stdin_and_stdout_are_tty() -> bool {
    extern "C" {
        fn isatty(fd: i32) -> i32;
    }
    // SAFETY: POSIX `isatty(3)` takes plain integer fds (0=stdin, 1=stdout), dereferences
    // no pointers, is thread-safe, and returns 1 for a terminal or 0 otherwise.
    unsafe { isatty(0) == 1 && isatty(1) == 1 }
}

#[cfg(not(unix))]
fn stdin_and_stdout_are_tty() -> bool {
    false
}

fn resolve_init_mode(explicit: Option<InitMode>) -> InitMode {
    if let Some(mode) = explicit {
        return mode;
    }
    if !stdin_and_stdout_are_tty() {
        return InitMode::Simple;
    }

    println!("Choose YYLO setup mode:");
    println!("  [1] simple   - minimal .yylo/config.toml + <=200-token AGENTS.md (default)");
    println!("  [2] advanced - controller + parallel worktrees (.yylo/flow.toml)");
    print!("Select [1/2] (default 1): ");
    let _ = io::stdout().flush();

    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_ok() {
        match line.trim().to_ascii_lowercase().as_str() {
            "2" | "advanced" | "controller" => return InitMode::Advanced,
            _ => {}
        }
    }
    InitMode::Simple
}

fn detect_project_kind(project_root: &Path) -> ProjectKind {
    if project_root.join("Cargo.toml").is_file() {
        return ProjectKind::Rust;
    }
    if project_root.join("package.json").is_file() {
        if project_root.join("pnpm-lock.yaml").is_file() {
            return ProjectKind::Node {
                lockfile: "pnpm-lock.yaml",
                install: &["pnpm", "install", "--frozen-lockfile"],
                test_cmd: "pnpm test",
            };
        }
        if project_root.join("yarn.lock").is_file() {
            return ProjectKind::Node {
                lockfile: "yarn.lock",
                install: &["yarn", "install", "--frozen-lockfile"],
                test_cmd: "yarn test",
            };
        }
        return ProjectKind::Node {
            lockfile: "package-lock.json",
            install: &["npm", "ci"],
            test_cmd: "npm test",
        };
    }
    if project_root.join("pyproject.toml").is_file()
        || project_root.join("requirements.txt").is_file()
    {
        return ProjectKind::Python;
    }
    if project_root.join("go.mod").is_file() {
        return ProjectKind::Go;
    }
    ProjectKind::Generic
}

fn render_agents_md(mode: InitMode, kind: &ProjectKind) -> String {
    let (build_cmd, test_cmd) = match kind {
        ProjectKind::Rust => ("cargo build", "cargo test"),
        ProjectKind::Node { test_cmd, .. } => ("npm run build", *test_cmd),
        ProjectKind::Python => ("python3 -m py_compile", "pytest"),
        ProjectKind::Go => ("go build ./...", "go test ./..."),
        ProjectKind::Generic => ("<fill in build command>", "<fill in fast test command>"),
    };

    let flow_line = match mode {
        InitMode::Simple => "",
        InitMode::Advanced => "- Parallel worktrees & checks are configured in `.yylo/flow.toml` (`yy task`, `yy merge`).\n",
    };

    format!(
        "# Project Rules (AGENTS.md)\n\n\
         Keep this file concise (<= 500 tokens). Single source of truth for all harnesses (`pi`, `codex`, `agy`).\n\n\
         ## Build & Test\n\
         - Build: `{build_cmd}`\n\
         - Test: `{test_cmd}`\n\n\
         ## Conventions\n\
         - Prefer small, focused edits with unit tests.\n\
         - Never commit secrets (`.env`, `*.pem`, `*.key`).\n\
         - Ask before destructive git operations (`git push --force`, `git reset --hard`).\n\
         {flow_line}"
    )
}

fn detect_default_target_branch(ctx: &ProjectContext) -> String {
    if let Some(ref common) = ctx.git_common_dir {
        if let Ok(head) = fs::read_to_string(common.join("HEAD")) {
            if let Some(branch) = head.trim().strip_prefix("ref: refs/heads/") {
                let clean = branch.trim();
                if !clean.is_empty() && !clean.bytes().any(|b| b < 0x20 || b == 0x7f) {
                    return clean.to_string();
                }
            }
        }
        // Detached HEAD fallback: check origin/HEAD, then local main vs master refs.
        if let Ok(origin_head) =
            fs::read_to_string(common.join("refs").join("remotes").join("origin").join("HEAD"))
        {
            if let Some(branch) = origin_head.trim().strip_prefix("ref: refs/remotes/origin/") {
                let clean = branch.trim();
                if !clean.is_empty() && !clean.bytes().any(|b| b < 0x20 || b == 0x7f) {
                    return clean.to_string();
                }
            }
        }
        let heads = common.join("refs").join("heads");
        if heads.join("main").is_file() {
            return "main".to_string();
        }
        if heads.join("master").is_file() {
            return "master".to_string();
        }
    }
    "main".to_string()
}

fn toml_quote_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn render_flow_toml(target: &str, kind: &ProjectKind) -> String {
    let quoted_target = toml_quote_str(target);
    let (detected_label, examples) = match kind {
        ProjectKind::Rust => (
            "Rust (Cargo.toml)",
            concat!(
                "# [[check]]\n",
                "# id = \"cargo-test\"\n",
                "# cwd = \".\"\n",
                "# argv = [\"cargo\", \"test\"]\n",
                "# input_paths = [\"Cargo.toml\", \"Cargo.lock\", \"src\"]\n",
                "# timeout_secs = 300\n",
            ),
        ),
        ProjectKind::Node {
            lockfile,
            install,
            test_cmd,
        } => {
            let install_arr = install
                .iter()
                .map(|s| format!("\"{s}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let test_argv = test_cmd
                .split_whitespace()
                .map(|s| format!("\"{s}\""))
                .collect::<Vec<_>>()
                .join(", ");
            return format!(
                "# YYLO Flow configuration (.yylo/flow.toml) — detected: Node.js (package.json)\n\
                 # Parallel task worktrees, lockfile hydration, and content-addressed checks.\n\n\
                 target = {quoted_target}\n\
                 branch_prefix = \"task/\"\n\
                 auto_clean = false\n\n\
                 # Uncomment to hydrate dependencies automatically in task worktrees:\n\
                 # [[hydrate]]\n\
                 # cwd = \".\"\n\
                 # lockfile = \"{lockfile}\"\n\
                 # dir = \"node_modules\"\n\
                 # install = [{install_arr}]\n\n\
                 # Uncomment to enforce deterministic checks before merge:\n\
                 # [[check]]\n\
                 # id = \"test\"\n\
                 # cwd = \".\"\n\
                 # argv = [{test_argv}]\n\
                 # input_paths = [\"package.json\", \"{lockfile}\", \"src\"]\n\
                 # timeout_secs = 300\n"
            );
        }
        ProjectKind::Python => (
            "Python (pyproject.toml / requirements.txt)",
            concat!(
                "# [[hydrate]]\n",
                "# cwd = \".\"\n",
                "# lockfile = \"pyproject.toml\"\n",
                "# dir = \".venv\"\n",
                "# install = [\"python3\", \"-m\", \"pip\", \"install\", \"-e\", \".\"]\n\n",
                "# [[check]]\n",
                "# id = \"pytest\"\n",
                "# cwd = \".\"\n",
                "# argv = [\"pytest\", \"-q\"]\n",
                "# input_paths = [\"pyproject.toml\", \"src\", \"tests\"]\n",
                "# timeout_secs = 300\n",
            ),
        ),
        ProjectKind::Go => (
            "Go (go.mod)",
            concat!(
                "# [[check]]\n",
                "# id = \"go-test\"\n",
                "# cwd = \".\"\n",
                "# argv = [\"go\", \"test\", \"./...\"]\n",
                "# input_paths = [\"go.mod\", \"go.sum\"]\n",
                "# timeout_secs = 300\n",
            ),
        ),
        ProjectKind::Generic => (
            "Generic project",
            concat!(
                "# [[hydrate]]\n",
                "# cwd = \".\"\n",
                "# lockfile = \"package-lock.json\"\n",
                "# dir = \"node_modules\"\n",
                "# install = [\"npm\", \"ci\"]\n\n",
                "# [[check]]\n",
                "# id = \"test\"\n",
                "# cwd = \".\"\n",
                "# argv = [\"make\", \"test\"]\n",
                "# input_paths = [\"src\"]\n",
                "# timeout_secs = 300\n",
            ),
        ),
    };

    format!(
        "# YYLO Flow configuration (.yylo/flow.toml) — detected: {detected_label}\n\
         # Parallel task worktrees, lockfile hydration, and content-addressed checks.\n\n\
         target = {quoted_target}\n\
         branch_prefix = \"task/\"\n\
         auto_clean = false\n\n\
         # Uncomment and customize checks / hydration for your repository:\n\
         {examples}"
    )
}

fn cmd_init(explicit_mode: Option<InitMode>, git_hooks: bool, force: bool) -> Result<u8, String> {
    let cwd = current_dir()?;
    let ctx = git::discover_project(&cwd);
    let mode = resolve_init_mode(explicit_mode);

    println!("Initializing YYLO ({} mode) in {}", mode.as_str(), ctx.project_root.display());
    init_in_dir(&ctx, mode, git_hooks, force)?;

    println!();
    print_init_readiness_summary(mode);
    Ok(0)
}

fn write_file_atomic_no_symlink(path: &Path, content: &[u8]) -> Result<(), String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create '{}': {e}", parent.display()))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let pid = std::process::id();
    for seq in 0..64u32 {
        let tmp = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
        match fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(content).and_then(|()| f.flush()) {
                    drop(f);
                    let _ = fs::remove_file(&tmp);
                    return Err(format!("failed to write '{}': {e}", tmp.display()));
                }
                drop(f);
                return fs::rename(&tmp, path).map_err(|e| {
                    let _ = fs::remove_file(&tmp);
                    format!("failed to write '{}': {e}", path.display())
                });
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!("failed to create temp file '{}': {e}", tmp.display()));
            }
        }
    }
    Err(format!("exhausted temp file names while writing '{}'", path.display()))
}

fn init_in_dir(
    ctx: &ProjectContext,
    mode: InitMode,
    git_hooks: bool,
    force: bool,
) -> Result<(), String> {
    let project_root = &ctx.project_root;
    if git_hooks && ctx.git_common_dir.is_none() {
        return Err("cannot install git hooks: not inside a git repository".to_string());
    }
    let yylo_dir = project_root.join(".yylo");
    if let Ok(meta) = fs::symlink_metadata(&yylo_dir) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to write into symlinked directory '{}'",
                yylo_dir.display()
            ));
        }
    }

    let kind = detect_project_kind(project_root);

    let cfg_path = config::project_config_path(project_root);
    let cfg_exists = fs::symlink_metadata(&cfg_path).is_ok();
    if force || !cfg_exists {
        config::write_project_config(project_root, &Config::default())?;
        println!("wrote {}", cfg_path.display());
    } else {
        println!("kept  {} (use --force to overwrite)", cfg_path.display());
    }

    let agents_path = project_root.join("AGENTS.md");
    let agents_body = render_agents_md(mode, &kind);
    let agents_exists = fs::symlink_metadata(&agents_path).is_ok();
    if force || !agents_exists {
        write_file_atomic_no_symlink(&agents_path, agents_body.as_bytes())?;
        println!(
            "wrote {} (~{} tokens)",
            agents_path.display(),
            agents_body.len() / 4
        );
    } else {
        println!("kept  {} (use --force to overwrite)", agents_path.display());
    }

    if mode == InitMode::Advanced {
        let flow_path = yylo_dir.join("flow.toml");
        let flow_exists = fs::symlink_metadata(&flow_path).is_ok();
        if force || !flow_exists {
            let target = detect_default_target_branch(ctx);
            let flow_body = render_flow_toml(&target, &kind);
            write_file_atomic_no_symlink(&flow_path, flow_body.as_bytes())?;
            println!("wrote {}", flow_path.display());
        } else {
            println!("kept  {} (use --force to overwrite)", flow_path.display());
        }
    }

    if git_hooks {
        let report = git_ops::install_git_hooks(ctx, force)?;
        print_hook_install_report(&report);
    }

    Ok(())
}

fn print_init_readiness_summary(mode: InitMode) {
    println!("Dependency readiness:");
    let mut warnings = 0usize;

    match git_ops::detect_git_version() {
        Some(v) if v.supports_merge_tree_write_tree() => {
            println!("  git:        ok ({})", v.raw);
        }
        Some(v) => {
            warnings += 1;
            println!(
                "  git:        WARN ({} — Git >= 2.38 needed for 'git merge-tree --write-tree'; upgrade: brew install git)",
                v.raw
            );
        }
        None => {
            warnings += 1;
            println!("  git:        WARN (missing — install Git >= 2.38: brew install git)");
        }
    }

    let (pi_ok, codex_ok, agy_ok) = check_harnesses_present();
    let mut found_harnesses = Vec::new();
    let mut missing_harnesses = Vec::new();
    if pi_ok {
        found_harnesses.push("pi");
    } else {
        missing_harnesses.push("pi (npm i -g @mariozechner/pi-coding-agent)");
    }
    if codex_ok {
        found_harnesses.push("codex");
    } else {
        missing_harnesses.push("codex (npm i -g @openai/codex)");
    }
    if agy_ok {
        found_harnesses.push("agy");
    } else {
        missing_harnesses.push("agy (install Antigravity CLI)");
    }

    if found_harnesses.is_empty() {
        warnings += 1;
        println!(
            "  harnesses:  WARN (none found — install at least one: {})",
            missing_harnesses.join(" | ")
        );
    } else if missing_harnesses.is_empty() {
        println!("  harnesses:  ok ({})", found_harnesses.join(", "));
    } else {
        println!(
            "  harnesses:  ok ({}) [optional missing: {}]",
            found_harnesses.join(", "),
            missing_harnesses.join("; ")
        );
    }

    if mode == InitMode::Advanced {
        match plugin::find_plugin_executable("yylo-ledger") {
            Some(p) => println!("  yylo-ledger: ok ({})", canonical_display_path(&p).display()),
            None => {
                warnings += 1;
                println!("  yylo-ledger: WARN (missing — build/link ledger-v1 via 'bash scripts/install-standalone-bins.sh')");
            }
        }
        let flow_bin = plugin::find_plugin_executable("yylo-flow")
            .or_else(|| plugin::find_plugin_executable("yylo-task"));
        match flow_bin {
            Some(p) => println!("  yylo-flow:   ok ({})", canonical_display_path(&p).display()),
            None => {
                warnings += 1;
                println!("  yylo-flow:   WARN (missing — build/link flow-v1 via 'bash scripts/install-standalone-bins.sh' for yy task/merge)");
            }
        }
    }

    if warnings > 0 {
        println!("Hint: {warnings} warning(s) above. Run 'yy doctor --deps' for full install guidance.");
    } else {
        println!("All required dependencies ready. Run 'yy doctor' anytime for a full check.");
    }
}

fn check_harnesses_present() -> (bool, bool, bool) {
    let (pi_prog, _, _) = harness::pi::resolve_pi_binary();
    let pi_ok = plugin::find_in_path(&pi_prog).is_some();

    let codex_bin = env::var("YYLO_CODEX_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "codex".to_string());
    let codex_ok = plugin::find_in_path(&codex_bin).is_some();

    let agy_bin = env::var("YYLO_AGY_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "agy".to_string());
    let agy_ok = plugin::find_in_path(&agy_bin).is_some();

    (pi_ok, codex_ok, agy_ok)
}

fn cmd_doctor(deps_only: bool) -> Result<u8, String> {
    let cwd = current_dir()?;
    let ctx = git::discover_project(&cwd);
    let cfg = config::load_config(&ctx.project_root);
    let (scope_key, scope_source) = scope::resolve_scope_key();

    println!("yylo doctor (v{VERSION})");
    println!();

    // 1. Core system dependencies (git >= 2.38, node)
    println!("Dependencies:");
    match git_ops::detect_git_version() {
        Some(v) if v.supports_merge_tree_write_tree() => {
            println!("  git:   ok ({})", v.raw);
        }
        Some(v) => {
            println!(
                "  git:   warn ({} — Git >= 2.38 required for 'git merge-tree --write-tree'; upgrade: brew install git)",
                v.raw
            );
        }
        None => {
            println!("  git:   missing (required; install Git >= 2.38: brew install git)");
        }
    }
    match plugin::find_in_path("node") {
        Some(path) => println!("  node:  ok ({})", canonical_display_path(&path).display()),
        None => println!(
            "  node:  missing (needed for Pi & JS extensions; install Node.js >= 20: brew install node)"
        ),
    }

    // 2. Harnesses & binaries
    println!();
    println!("Harnesses:");
    let (pi_prog, pi_prefix, pi_env) = harness::pi::resolve_pi_binary();
    let pi_bypass = !pi_prefix.is_empty()
        && pi_env.iter().any(|(k, _)| k == "PI_MANAGED_INSTALL_ROOT");
    let pi_found = plugin::find_in_path(&pi_prog);
    match (pi_bypass, pi_found) {
        (true, Some(path)) => println!(
            "  pi:    ok (managed bypass -> {} {})",
            canonical_display_path(&path).display(),
            canonical_display_path(Path::new(&pi_prefix[0])).display()
        ),
        (true, None) => println!(
            "  pi:    warn (managed bypass points to '{}' not found on PATH; install Node.js >= 20)",
            pi_prog
        ),
        (false, Some(path)) => println!("  pi:    ok ({})", canonical_display_path(&path).display()),
        (false, None) => println!(
            "  pi:    missing ('{pi_prog}' not found on PATH; install: npm i -g @mariozechner/pi-coding-agent)"
        ),
    }

    let codex_bin = env::var("YYLO_CODEX_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "codex".to_string());
    match plugin::find_in_path(&codex_bin) {
        Some(path) => println!("  codex: ok ({})", canonical_display_path(&path).display()),
        None => println!(
            "  codex: missing ('{codex_bin}' not found on PATH; install: npm i -g @openai/codex)"
        ),
    }

    let agy_bin = env::var("YYLO_AGY_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "agy".to_string());
    match plugin::find_in_path(&agy_bin) {
        Some(path) => println!("  agy:   ok ({})", canonical_display_path(&path).display()),
        None => println!(
            "  agy:   missing ('{agy_bin}' not found on PATH; install Antigravity CLI or set YYLO_AGY_BIN)"
        ),
    }

    // 3. Ecosystem plugins (yylo-ledger, yylo-flow)
    println!();
    println!("Plugins:");
    match plugin::find_plugin_executable("yylo-ledger") {
        Some(path) => {
            let kind = if plugin::is_native_binary(&path) {
                "native Rust"
            } else {
                "legacy Python/script"
            };
            println!(
                "  yylo-ledger: ok ({kind} -> {})",
                canonical_display_path(&path).display()
            );
        }
        None => {
            if let Some(override_bin) = plugin::configured_ledger_bin_override() {
                println!(
                    "  yylo-ledger: warn (YYLO_LEDGER_BIN='{override_bin}' not found or not executable)"
                );
            } else {
                println!(
                    "  yylo-ledger: not found (optional for yy ledger/wiki/kanban; run 'bash scripts/install-standalone-bins.sh')"
                );
            }
        }
    }

    let flow_bin = plugin::find_plugin_executable("yylo-flow");
    let task_bin = plugin::find_plugin_executable("yylo-task");
    let merge_bin = plugin::find_plugin_executable("yylo-merge");
    match flow_bin.or(task_bin).or(merge_bin) {
        Some(path) => {
            let kind = if plugin::is_native_binary(&path) {
                "native Rust"
            } else {
                "script"
            };
            println!(
                "  yylo-flow:   ok ({kind} -> {}, yylo-task/yylo-merge)",
                canonical_display_path(&path).display()
            );
        }
        None => {
            println!(
                "  yylo-flow:   not found (optional for advanced/controller yy task/merge; run 'bash scripts/install-standalone-bins.sh')"
            );
        }
    }

    if deps_only {
        return Ok(0);
    }

    // 4. Companion assets, Git hooks & bundled skills
    println!();
    println!("Assets & Hooks:");
    if env::var("YYLO_NO_PI_SYNC").as_deref() == Ok("1") {
        println!("  yylo-pi-sync.mjs: disabled (YYLO_NO_PI_SYNC=1)");
    } else {
        match harness::pi::resolve_pi_sync_asset() {
            Some(path) => println!(
                "  yylo-pi-sync.mjs: ok ({})",
                canonical_display_path(&path).display()
            ),
            None => println!("  yylo-pi-sync.mjs: not found (optional Pi pointer sync)"),
        }
    }

    match harness::agy::resolve_antigravity_extension() {
        Ok(path) if path.is_file() => println!(
            "  antigravity.js:   ok ({})",
            canonical_display_path(&path).display()
        ),
        Ok(path) => println!(
            "  antigravity.js:   warn (configured path missing: {})",
            canonical_display_path(&path).display()
        ),
        Err(_) => println!("  antigravity.js:   not found (required for ygl / --pi-ui)"),
    }

    let hooks_path = codex_hooks_path();
    println!(
        "  codex hooks.json: {}",
        describe_codex_hooks(hooks_path.as_deref())
    );

    match git_ops::inspect_hook_status(&ctx) {
        Some((pre_commit, pre_push, hooks_dir)) => {
            let hint = if pre_commit == HookStatus::Missing || pre_push == HookStatus::Missing {
                " (install with 'yy hook install')"
            } else {
                ""
            };
            println!(
                "  git hooks:        pre-commit={}, pre-push={} [{}]{hint}",
                pre_commit.as_str(),
                pre_push.as_str(),
                canonical_display_path(&hooks_dir).display()
            );
        }
        None => {
            println!("  git hooks:        n/a (not inside a git repository)");
        }
    }

    let (skills_dir, skills) = discover_bundled_skills(&ctx.project_root);
    println!(
        "  v3 skills:        {}",
        format_doctor_skills_line(skills_dir.as_deref(), &skills)
    );

    // 5. Rules budget
    println!();
    println!("Rules:");
    let report = rules::inspect_project_rules(&ctx.project_root, cfg.safeguards.rules_max_tokens);
    match report.agents_md_path {
        Some(path) => {
            let status = if report.over_budget {
                "OVER BUDGET"
            } else {
                "ok"
            };
            println!(
                "  AGENTS.md: {} ({} bytes, ~{} / {} tokens) [{}]",
                status,
                report.bytes,
                report.approx_tokens,
                cfg.safeguards.rules_max_tokens,
                canonical_display_path(&path).display()
            );
        }
        None => {
            println!("  AGENTS.md: not found (run `yy init` to create a <=200-token template)");
        }
    }
    if !report.duplicate_files.is_empty() {
        println!(
            "  duplicates: {} (consolidate into AGENTS.md to avoid drift)",
            report.duplicate_files.join(", ")
        );
    }

    // 6. Safeguards summary
    println!();
    println!("Safeguards:");
    println!(
        "  deny_paths:            {} patterns",
        cfg.safeguards.deny_paths.len()
    );
    println!(
        "  deny_commands:         {} rules",
        cfg.safeguards.deny_commands.len()
    );
    println!(
        "  confirm_commands:      {} rules",
        cfg.safeguards.confirm_commands.len()
    );
    println!(
        "  max_tool_output_bytes: {} bytes",
        cfg.safeguards.max_tool_output_bytes
    );
    println!(
        "  rules_max_tokens:      {} tokens",
        cfg.safeguards.rules_max_tokens
    );

    // 7. Project & scope state
    println!();
    print_project_and_scope(&ctx, &cfg, &scope_key, &scope_source);

    Ok(0)
}

fn discover_bundled_skills(project_root: &Path) -> (Option<PathBuf>, Vec<String>) {
    let mut candidates: Vec<PathBuf> = Vec::new();
    // 1. Project-local skills first so v2 projects with `.agents/skills/` are diagnosed accurately.
    candidates.push(project_root.join(".agents").join("skills"));
    candidates.push(project_root.join("skills"));
    // 2. Global Pi agent skills directory.
    if let Some(home) = env::var_os("HOME").filter(|h| !h.is_empty()) {
        candidates.push(PathBuf::from(home).join(".pi").join("agent").join("skills"));
    }
    // 3. Bundled fallback relative to the `yylo` executable.
    if let Ok(exe) = env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            // Standalone `yylo-cli/bin/yylo` -> `yylo-cli/skills`
            if let Some(pkg_root) = bin_dir.parent() {
                candidates.push(pkg_root.join("skills"));
                // `target/release/yylo` -> `yylo-cli/skills`
                if let Some(grand) = pkg_root.parent() {
                    candidates.push(grand.join("skills"));
                }
            }
        }
    }

    for dir in candidates {
        let names = migrate::list_skills_in_dir(&dir);
        if !names.is_empty() {
            return (Some(dir), names);
        }
    }

    (None, Vec::new())
}

fn format_doctor_skills_line(skills_dir: Option<&Path>, skills: &[String]) -> String {
    let Some(dir) = skills_dir.filter(|_| !skills.is_empty()) else {
        return "none detected locally (optional)".to_string();
    };
    let dir_disp = canonical_display_path(dir).display().to_string();
    let class = migrate::classify_skills(skills);
    let total_core = migrate::V3_CORE_SKILLS.len();
    let core_count = class.v3_core.len();

    if class.missing_v3_core.is_empty() && class.legacy_v2.is_empty() {
        if class.custom.is_empty() {
            format!(
                "ok ({core_count}/{total_core} v3 core: {}) [{dir_disp}]",
                class.v3_core.join(", ")
            )
        } else {
            format!(
                "ok ({core_count}/{total_core} v3 core + {} custom: {}; custom: {}) [{dir_disp}]",
                class.custom.len(),
                class.v3_core.join(", "),
                class.custom.join(", ")
            )
        }
    } else if class.missing_v3_core.is_empty() {
        let core_part = if class.custom.is_empty() {
            format!("{core_count}/{total_core} v3 core")
        } else {
            format!(
                "{core_count}/{total_core} v3 core + {} custom",
                class.custom.len()
            )
        };
        format!(
            "warn ({core_part}; {} legacy v2 skill(s) still present: {}) [{dir_disp}]",
            class.legacy_v2.len(),
            class.legacy_v2.join(", ")
        )
    } else {
        let mut parts = vec![
            format!("{core_count}/{total_core} v3 core"),
            format!("missing: {}", class.missing_v3_core.join(", ")),
        ];
        if !class.legacy_v2.is_empty() {
            parts.push(format!("legacy v2: {}", class.legacy_v2.join(", ")));
        }
        if !class.custom.is_empty() {
            parts.push(format!("custom: {}", class.custom.join(", ")));
        }
        format!("warn ({}) [{dir_disp}]", parts.join("; "))
    }
}

// ---------------------------------------------------------------------------
// Git Superpower Commands (#4 checkpoint/undo/diff, #5 sync, #6 hook)
// ---------------------------------------------------------------------------

fn cmd_checkpoint(label: Option<&str>, json: bool) -> Result<u8, String> {
    let cwd = current_dir()?;
    let ctx = git::discover_project(&cwd);
    let (scope_key, _) = scope::resolve_scope_key();
    let res = git_ops::create_checkpoint(&ctx, &scope_key, label)?;

    if json {
        println!("{}", git_ops::format_checkpoint_json(&res));
    } else {
        let short = &res.sha[..res.sha.len().min(10)];
        let state = if res.clean {
            "clean; pinned HEAD"
        } else {
            "dirty snapshot"
        };
        match res.label.as_deref() {
            Some(l) => println!("checkpoint saved: {} ({short}) [{state}] — {l}", res.ref_name),
            None => println!("checkpoint saved: {} ({short}) [{state}]", res.ref_name),
        }
    }
    Ok(0)
}

fn cmd_undo(list: bool, apply: bool, target_ref: Option<&str>) -> Result<u8, String> {
    let cwd = current_dir()?;
    let ctx = git::discover_project(&cwd);
    let (scope_key, _) = scope::resolve_scope_key();

    if list {
        let items = git_ops::list_checkpoints(&ctx, &scope_key)?;
        if items.is_empty() {
            println!("No checkpoints found for scope '{scope_key}' (create one with 'yy checkpoint').");
        } else {
            println!("Checkpoints for scope '{scope_key}' (newest first):");
            for item in &items {
                let short = &item.sha[..item.sha.len().min(10)];
                let ts = harness::pi::format_unix_utc(item.timestamp);
                println!("  {}  {}  {}  {}", item.ref_name, short, ts, item.subject);
            }
        }
        return Ok(0);
    }

    if apply {
        let ckpt = git_ops::apply_undo(&ctx, &scope_key, target_ref)?;
        let short = &ckpt.sha[..ckpt.sha.len().min(10)];
        println!(
            "restored checkpoint {} ({short}) into working tree (HEAD untouched)",
            ckpt.ref_name
        );
        return Ok(0);
    }

    let preview = git_ops::preview_undo(&ctx, &scope_key, target_ref)?;
    print!("{preview}");
    Ok(0)
}

fn cmd_diff(stat: bool) -> Result<u8, String> {
    let cwd = current_dir()?;
    let ctx = git::discover_project(&cwd);
    let (scope_key, _) = scope::resolve_scope_key();
    let (_base, diff_text) = git_ops::diff_against_latest_checkpoint(&ctx, &scope_key, stat)?;
    print!("{diff_text}");
    Ok(0)
}

fn cmd_sync(action: SyncAction) -> Result<u8, String> {
    let cwd = current_dir()?;
    let ctx = git::discover_project(&cwd);

    match action {
        SyncAction::Push {
            ref_name,
            push_remote,
            remote,
        } => {
            let res = git_ops::sync_push(&ctx, &ref_name, push_remote, &remote)?;
            let short = &res.commit_sha[..res.commit_sha.len().min(10)];
            println!(
                "synced @{} -> {} ({short}, {} bytes, secrets redacted)",
                res.ref_name, res.git_ref, res.payload_bytes
            );
            if let Some(rem) = res.pushed_remote {
                println!("pushed {} to remote '{rem}'", res.git_ref);
            } else {
                println!(
                    "local ref updated (pass '--push' to push {} to '{remote}')",
                    res.git_ref
                );
            }
            Ok(0)
        }
        SyncAction::Pull {
            ref_name,
            fetch_remote,
            remote,
        } => {
            let res = git_ops::sync_pull(&ctx, &ref_name, fetch_remote, &remote)?;
            if let Some(rem) = res.fetched_remote {
                println!("fetched {} from remote '{rem}'", res.git_ref);
            }
            println!(
                "pulled @{} -> {} (0600)",
                res.ref_name,
                res.synced_path.display()
            );
            println!("updated local ref @{} (run 'yy cc @{}' to continue)", res.ref_name, res.ref_name);
            Ok(0)
        }
    }
}

fn cmd_hook(action: HookAction) -> Result<u8, String> {
    let cwd = current_dir()?;
    let ctx = git::discover_project(&cwd);

    match action {
        HookAction::Install { force } => {
            let report = git_ops::install_git_hooks(&ctx, force)?;
            print_hook_install_report(&report);
            Ok(0)
        }
        HookAction::PreCommit => {
            let cfg = config::load_config(&ctx.project_root);
            let violations = git_ops::run_pre_commit(&ctx, &cfg.safeguards)?;
            if violations.is_empty() {
                return Ok(0);
            }
            for v in &violations {
                eprintln!("yylo pre-commit blocked: {v}");
            }
            eprintln!(
                "yylo pre-commit: blocked commit ({} violation(s), 0 prompt tokens).",
                violations.len()
            );
            Ok(1)
        }
        HookAction::PrePush { args } => {
            let cfg = config::load_config(&ctx.project_root);
            let mut stdin_buf = String::new();
            io::stdin()
                .read_to_string(&mut stdin_buf)
                .map_err(|e| format!("failed to read pre-push stdin: {e}"))?;
            let remote_name = args.first().map(String::as_str);
            let violations =
                git_ops::run_pre_push(&ctx, &cfg.safeguards, remote_name, &stdin_buf)?;
            if violations.is_empty() {
                return Ok(0);
            }
            for v in &violations {
                eprintln!("yylo pre-push blocked: {v}");
            }
            eprintln!(
                "yylo pre-push: blocked push ({} violation(s), 0 prompt tokens).",
                violations.len()
            );
            Ok(1)
        }
    }
}

fn print_hook_install_report(report: &git_ops::HookInstallReport) {
    for name in &report.installed {
        println!("installed {}", report.hooks_dir.join(name).display());
    }
    for name in &report.updated {
        println!("updated   {}", report.hooks_dir.join(name).display());
    }
    for name in &report.skipped {
        println!(
            "skipped   {} (existing non-YYLO hook; pass --force to overwrite)",
            report.hooks_dir.join(name).display()
        );
    }
}

fn canonical_display_path(path: &Path) -> PathBuf {
    let is_symlink = fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if is_symlink {
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            if !parent.as_os_str().is_empty() {
                if let Ok(canon_parent) = fs::canonicalize(parent) {
                    return canon_parent.join(name);
                }
            }
        }
        return path.to_path_buf();
    }
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if !parent.as_os_str().is_empty() {
            if let Ok(canon_parent) = fs::canonicalize(parent) {
                return canon_parent.join(name);
            }
        }
    }
    path.to_path_buf()
}

fn codex_hooks_path() -> Option<PathBuf> {
    if let Some(codex_home) = env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(codex_home).join("hooks.json"));
    }
    env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex").join("hooks.json"))
}

fn describe_codex_hooks(path: Option<&Path>) -> String {
    let Some(p) = path else {
        return "not found (HOME unset)".to_string();
    };
    let display = canonical_display_path(p);
    let Ok(content) = fs::read_to_string(p) else {
        return format!("not found ({})", display.display());
    };
    let wired = content.contains("YYLO_SCOPE_FILE")
        || content.contains("yylo-codex-hook")
        || content.contains("yylo");
    if wired {
        format!("ok (wired at {})", display.display())
    } else {
        format!("present, unwired ({})", display.display())
    }
}

fn read_pointer_tolerant(path: &Path) -> Option<ScopePointer> {
    match scope::read_pointer(path) {
        Ok(ptr) => ptr,
        Err(err) => {
            eprintln!(
                "yylo: warning: ignoring corrupt pointer '{}': {err}",
                path.display()
            );
            None
        }
    }
}

fn cmd_info(compact_where: bool) -> Result<u8, String> {
    let cwd = current_dir()?;
    let ctx = git::discover_project(&cwd);
    let cfg = config::load_config(&ctx.project_root);
    let (scope_key, scope_source) = scope::resolve_scope_key();

    if compact_where {
        println!("project_root:    {}", ctx.project_root.display());
        println!(
            "git_common_dir:  {}",
            ctx.git_common_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(none)".to_string())
        );
        println!("project_hash:    {}", ctx.project_hash);
        println!("state_dir:       {}", ctx.state_dir.display());
        println!("scope:           {} ({})", scope_key, scope_source);
        println!("default_harness: {}", cfg.default_harness.as_str());
        println!(
            "default_model:   {}",
            format_default_model(cfg.default_harness, &cfg)
        );
    } else {
        println!("yylo {VERSION}");
        print_project_and_scope(&ctx, &cfg, &scope_key, &scope_source);
    }

    Ok(0)
}

fn print_project_and_scope(
    ctx: &ProjectContext,
    cfg: &Config,
    scope_key: &str,
    scope_source: &str,
) {
    let scope_path = scope::scope_file_path(ctx, scope_key);
    let active_ptr = read_pointer_tolerant(&scope_path);

    println!("Project:");
    println!("  root:            {}", ctx.project_root.display());
    println!(
        "  git_common_dir:  {}",
        ctx.git_common_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(none)".to_string())
    );
    println!("  project_hash:    {}", ctx.project_hash);
    println!("  state_dir:       {}", ctx.state_dir.display());
    println!("  scope:           {} (source: {})", scope_key, scope_source);
    println!("  default_harness: {}", cfg.default_harness.as_str());
    println!(
        "  default_model:   {}",
        format_default_model(cfg.default_harness, cfg)
    );
    match active_ptr {
        Some(ptr) => println!("  active_session:  {}", format_active_session(&ptr)),
        None => println!("  active_session:  (none)"),
    }
}

fn format_active_session(ptr: &ScopePointer) -> String {
    let model = ptr
        .model
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("native");
    let ts = harness::pi::format_unix_utc(ptr.updated_at);
    format!(
        "{} {} (model={}, updated_at={})",
        ptr.harness.as_str(),
        ptr.session_id,
        model,
        ts
    )
}

fn format_default_model(harness: Harness, cfg: &Config) -> String {
    match cfg.default_models.get(harness.as_str()) {
        Some(raw) => match models::resolve_model(Some(raw), harness, cfg) {
            Some(resolved) if resolved != *raw => format!("{raw} -> {resolved}"),
            Some(resolved) => resolved,
            None => "(harness native)".to_string(),
        },
        None => "(harness native)".to_string(),
    }
}

fn cmd_list_sessions() -> Result<u8, String> {
    let cwd = current_dir()?;
    let ctx = git::discover_project(&cwd);
    let (scope_key, scope_source) = scope::resolve_scope_key();
    let scope_path = scope::scope_file_path(&ctx, &scope_key);
    let active = read_pointer_tolerant(&scope_path);
    let refs = match scope::list_refs(&ctx) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("yylo: warning: could not read some parked refs: {err}");
            Vec::new()
        }
    };

    println!("Active scope ({scope_key} via {scope_source}):");
    match active {
        Some(ptr) => print_pointer_line("  *", &ptr),
        None => println!("  (no active session in this terminal scope)"),
    }

    println!();
    println!("Parked refs ({}):", refs.len());
    if refs.is_empty() {
        println!("  (none — park a session with `yy @name` or `yy fork @name`)");
    } else {
        for (name, ptr) in &refs {
            print_pointer_line(&format!("  @{name}"), ptr);
        }
    }

    Ok(0)
}

fn format_pointer_line(label: &str, ptr: &ScopePointer) -> String {
    let mode = if ptr.pi_ui {
        "pi-ui"
    } else if ptr.live {
        "live"
    } else {
        "headless"
    };
    let model = ptr
        .model
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("native");
    let ts = harness::pi::format_unix_utc(ptr.updated_at);
    format!(
        "{label:<18} {:<5} {:<8} id={} model={} ts={}",
        ptr.harness.as_str(),
        mode,
        ptr.session_id,
        model,
        ts
    )
}

fn print_pointer_line(label: &str, ptr: &ScopePointer) {
    println!("{}", format_pointer_line(label, ptr));
}

fn cmd_use(harness: Option<Harness>, model: Option<String>) -> Result<u8, String> {
    let cwd = current_dir()?;
    let ctx = git::discover_project(&cwd);
    let summary = apply_use_in_dir(&ctx.project_root, harness, model)?;
    println!("{summary}");
    Ok(0)
}

fn apply_use_in_dir(
    project_root: &Path,
    harness: Option<Harness>,
    model: Option<String>,
) -> Result<String, String> {
    let mut cfg = config::load_project_config_strict(project_root)?;

    if let Some(h) = harness {
        cfg.default_harness = h;
    }
    let target_harness = harness.unwrap_or(cfg.default_harness);

    if let Some(m) = model {
        cfg.default_models
            .insert(target_harness.as_str().to_string(), m);
    }

    config::write_project_config(project_root, &cfg)?;
    Ok(format!(
        "updated {} -> harness={}, model={}",
        config::project_config_path(project_root).display(),
        cfg.default_harness.as_str(),
        format_default_model(target_harness, &cfg)
    ))
}

fn render_help(surface: LaunchSurface, topic: Option<&str>) -> String {
    if let Some(t) = topic {
        match t.to_ascii_lowercase().as_str() {
            "use" | "switch" => {
                return "Usage: yy use [pi|codex|agy] [-m <model|:tier>]\n\n\
                        Persists default harness and/or model into .yylo/config.toml.\n\
                        Examples:\n  \
                          yy use codex\n  \
                          yy use pi -m :max\n  \
                          yy use -m :fast\n"
                    .to_string();
            }
            "init" => {
                return "Usage: yy init [--mode simple|advanced|controller] [--git-hooks] [--force]\n\n\
                        Initializes YYLO in a project folder and prints a dependency readiness summary.\n\n\
                        Modes:\n  \
                          simple               Minimal .yylo/config.toml + <=200-token AGENTS.md (default)\n  \
                          advanced|controller  Adds .yylo/flow.toml tailored to Cargo/Node/Python/Go repos\n\n\
                        Options:\n  \
                          --git-hooks          Install zero-token pre-commit & pre-push safeguard hooks\n  \
                          --force, -f          Overwrite existing config, AGENTS.md, flow.toml, or hooks\n\n\
                        When --mode is omitted in an interactive terminal, prompts for [1] simple or [2] advanced.\n\
                        In non-interactive scripts/CI, defaults immediately to simple.\n"
                    .to_string();
            }
            "doctor" => {
                return "Usage: yy doctor [--deps]\n\n\
                        Diagnoses Git (>= 2.38), Node.js, harnesses (pi/codex/agy), ecosystem plugins\n\
                        (yylo-ledger, yylo-flow), Git hooks, v3 skills, AGENTS.md token budget & scope state.\n\n\
                        Options:\n  \
                          --deps               Check only dependencies, harnesses, and plugin binaries\n"
                    .to_string();
            }
            "undo" | "checkpoint" | "diff" => {
                return "Usage:\n  \
                          yy checkpoint [--label <text>] [--json]\n  \
                          yy undo [--list] [--dry-run] [--apply] [--ref <ref>]\n  \
                          yy diff [--stat]\n\n\
                        Instant agent time-travel using `git stash create` pinned under\n\
                        `refs/yylo/checkpoints/<scope>/<ts>` (never modifies HEAD, index, or stash list).\n\n\
                        Examples:\n  \
                          yy checkpoint --label \"before refactor\"\n  \
                          yy diff --stat\n  \
                          yy undo --list\n  \
                          yy undo                 # dry-run preview (git diff --stat HEAD <ckpt>)\n  \
                          yy undo --apply         # restore checkpoint working tree safely\n"
                    .to_string();
            }
            "sync" => {
                return "Usage:\n  \
                          yy sync push @<name> [--push] [--remote <origin>]\n  \
                          yy sync pull @<name> [--fetch] [--remote <origin>]\n\n\
                        Syncs parked @<name> sessions across machines via secret-redacted orphan Git\n\
                        commits pinned at `refs/yylo/sessions/<name>` (<= 4 KiB, zero raw secrets).\n\n\
                        Network transfers are strictly opt-in: pass `--push` / `--fetch` explicitly.\n\
                        Pulled sessions are written `0600` to `<state_dir>/synced/<name>.jsonl` so\n\
                        `yy cc @<name>` continues seamlessly on another machine.\n"
                    .to_string();
            }
            "hook" | "hooks" => {
                return "Usage:\n  \
                          yy hook install [--force]\n  \
                          yy hook pre-commit\n  \
                          yy hook pre-push [remote] [url]\n\n\
                        Zero-token deterministic Git safeguard hooks installed under `<git_common_dir>/hooks/`.\n\
                        - `install` preserves existing non-YYLO hooks unless `--force` is passed.\n\
                        - `pre-commit` blocks staged `deny_paths` (e.g. `.env`, `*.pem`) and leaked secrets.\n\
                        - `pre-push` blocks force-pushes and protected branch violations per `.yylo/config.toml`.\n"
                    .to_string();
            }
            "flow" | "task" | "merge" => {
                return "Usage:\n  \
                          yy task start|finish|list|status ...\n  \
                          yy merge status|land|cleanup ...\n  \
                          yy flow [args...]\n\n\
                        Dispatches to native `yylo-flow` for parallel isolated task worktrees,\n\
                        lockfile hydration, content-addressed checks, and zero-checkout\n\
                        `git merge-tree --write-tree` merge verification (Git >= 2.38).\n\
                        Configure with `yy init --mode advanced` (`.yylo/flow.toml`).\n"
                    .to_string();
            }
            "wiki" => {
                return "Usage: yy wiki [--path | path | <subcommand> [args...]]\n\n\
                        `yy wiki --path` (or `yy wiki path`) prints the project wiki directory.\n\
                        Other `wiki` subcommands delegate to `yylo-ledger wiki`.\n"
                    .to_string();
            }
            "auth" => {
                return "Usage: yy auth [args...] | yy pi auth [args...] | ypl auth <subcmd> [args...]\n\n\
                        Directly executes `pi auth` via the managed Pi binary with zero session/history writes.\n\
                        Examples:\n  \
                          yy auth login\n  \
                          yy pi auth check --provider openai --json\n  \
                          ypl auth check\n"
                    .to_string();
            }
            "migrate" => {
                return "Usage: yy migrate [v2-to-v3] [--dry-run|--apply] [--ledger] [--force] [--json]\n\n\
                        Losslessly migrates a v2 controller (`.juno_task/`) to v3 (`.yylo/config.toml`,\n\
                        `.yylo/flow.toml`, O(1) scope/ref pointers, and optionally native `yylo-ledger`).\n\n\
                        Safety guarantees:\n  \
                          - `.juno_task/` is 100% read-only (never modified or deleted)\n  \
                          - `--dry-run` is the default (zero filesystem writes)\n  \
                          - `--apply` preserves existing `.yylo/` files unless `--force` is passed\n  \
                          - `--ledger` also runs `yylo-ledger import-legacy --from .juno_task --apply`\n"
                    .to_string();
            }
            _ => {}
        }
    }

    format!(
        "yylo {VERSION} ({}) — Zero-dep native multi-harness launcher, O(1) sessions & Git superpowers\n\n\
         SHORTCUTS:  yy/yylo (default) | ypl (pi) | ygg (agy) | ygl (agy+pi-ui) | ycd (codex)\n\n\
         SESSIONS & SETUP:\n  \
           cc | fork [@name] | @<name>   Continue, fork, or resume/park a named session\n  \
           ls | use [h] [-m m] | auth    List sessions, set project defaults, or run `yy pi auth`/`yy auth`\n  \
           init [--mode simple|advanced] [--git-hooks] [--force]   Scaffold config, AGENTS.md & flow.toml\n  \
           migrate [v2-to-v3] [--dry-run|--apply] [--ledger]       Losslessly migrate .juno_task/ to v3\n  \
           doctor [--deps] | info | where   Check Git/Node/harnesses/plugins/hooks/rules or show scope\n\n\
         GIT SUPERPOWERS:\n  \
           checkpoint [--label t] [--json]   Snapshot dirty tree to refs/yylo/checkpoints (HEAD untouched)\n  \
           undo [--list|--dry-run|--apply] [--ref r]   Preview or restore a checkpoint safely\n  \
           diff [--stat]                     Diff working tree against latest checkpoint (or HEAD)\n  \
           sync push|pull @<name> [--push|--fetch] [--remote r]   Secret-redacted session sync via Git\n  \
           hook install [--force] | pre-commit | pre-push         Zero-token Git safeguard hooks\n\n\
         UNIFIED FLAGS:\n  \
           -s/--harness <pi|codex|agy>   -m/--model <id|:tier>   --thinking/--effort <lvl>\n  \
           --live | --pi-ui | -c | -r <id> | -p <text> | -pp/--prompt-file <path> | --no-hooks | -- <args>\n\n\
         PLUGINS (Git-style dispatch to yylo-<cmd>):\n  \
           yy ledger | yy kanban | yy wiki --path | yy wiki <subcmd> (yylo-ledger wiki)\n  \
           yy task | yy merge | yy flow (yylo-flow) | yy <cmd> (any yylo-<cmd> on $PATH)\n\n\
         TOPICS:  yy help <init|migrate|undo|sync|hook|flow|auth|wiki|use|doctor>\n",
        surface.as_str()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("yylo-cmd-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_ctx(dir: &Path) -> ProjectContext {
        ProjectContext {
            cwd: dir.to_path_buf(),
            project_root: dir.to_path_buf(),
            git_common_dir: None,
            project_hash: "0123456789abcdef".to_string(),
            state_dir: dir.join(".state"),
        }
    }

    #[test]
    fn agents_md_template_is_under_200_tokens() {
        for mode in [InitMode::Simple, InitMode::Advanced] {
            for kind in [
                ProjectKind::Rust,
                ProjectKind::Node {
                    lockfile: "package-lock.json",
                    install: &["npm", "ci"],
                    test_cmd: "npm test",
                },
                ProjectKind::Python,
                ProjectKind::Go,
                ProjectKind::Generic,
            ] {
                let body = render_agents_md(mode, &kind);
                assert!(
                    body.len() / 4 <= 200,
                    "AGENTS.md exceeded 200 tokens for {mode:?}/{kind:?}: {} tokens",
                    body.len() / 4
                );
            }
        }
    }

    #[test]
    fn init_creates_config_and_agents_md_without_venv_or_controller() {
        let dir = temp_dir("init");
        let ctx = fake_ctx(&dir);
        init_in_dir(&ctx, InitMode::Simple, false, false).unwrap();

        assert!(dir.join(".yylo/config.toml").is_file());
        assert!(dir.join("AGENTS.md").is_file());
        assert!(!dir.join(".yylo/flow.toml").exists());
        assert!(!dir.join(".venv_juno").exists());

        let report = rules::inspect_project_rules(&dir, 200);
        assert!(!report.over_budget);
        assert!(report.duplicate_files.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn init_advanced_scaffolds_flow_toml_with_project_detection() {
        let dir = temp_dir("init-adv");
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        let ctx = fake_ctx(&dir);
        init_in_dir(&ctx, InitMode::Advanced, false, false).unwrap();

        assert!(dir.join(".yylo/config.toml").is_file());
        assert!(dir.join("AGENTS.md").is_file());
        let flow = fs::read_to_string(dir.join(".yylo/flow.toml")).unwrap();
        assert!(flow.contains("target = \"main\""), "{flow}");
        assert!(flow.contains("branch_prefix = \"task/\""), "{flow}");
        assert!(flow.contains("cargo-test"), "{flow}");

        let agents = fs::read_to_string(dir.join("AGENTS.md")).unwrap();
        assert!(agents.contains("cargo test"), "{agents}");
        assert!(agents.contains(".yylo/flow.toml"), "{agents}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn use_updates_project_config_only_and_resolves_tier() {
        let dir = temp_dir("use");
        let msg = apply_use_in_dir(&dir, Some(Harness::Codex), Some(":fast".to_string())).unwrap();
        assert!(msg.contains("harness=codex"));
        assert!(msg.contains("gpt-5.1-codex-mini"));

        let reloaded = config::load_project_config_only(&dir);
        assert_eq!(reloaded.default_harness, Harness::Codex);
        assert_eq!(
            reloaded.default_models.get("codex").map(String::as_str),
            Some(":fast")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_pointer_tolerant_degrades_gracefully_on_corrupt_file() {
        let dir = temp_dir("corrupt-ptr");
        let ptr_path = dir.join("bad_scope");
        fs::write(&ptr_path, "harness=bogus_harness\nlive=notabool\n").unwrap();

        assert_eq!(read_pointer_tolerant(&ptr_path), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn describe_codex_hooks_detects_missing_unwired_and_wired() {
        let dir = temp_dir("hooks");
        let hooks = dir.join("hooks.json");

        assert!(describe_codex_hooks(Some(&hooks)).starts_with("not found"));

        fs::write(&hooks, r#"{"hooks": []}"#).unwrap();
        assert!(describe_codex_hooks(Some(&hooks)).starts_with("present, unwired"));

        fs::write(&hooks, r#"{"hooks": [{"command": "yylo-codex-hook"}]}"#).unwrap();
        assert!(describe_codex_hooks(Some(&hooks)).starts_with("ok (wired"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_and_help_actions_succeed() {
        let code = run(&["ypl".to_string(), "--version".to_string()]).unwrap();
        assert_eq!(code, 0);

        let help_code = run(&["yy".to_string(), "help".to_string()]).unwrap();
        assert_eq!(help_code, 0);

        let help_txt = render_help(LaunchSurface::Yy, None);
        assert!(help_txt.contains("yy ledger"));
        assert!(help_txt.contains("yy kanban"));
        assert!(help_txt.contains("yy wiki --path"));
        assert!(help_txt.contains("yylo-ledger wiki"));
        assert!(help_txt.contains("yylo-<cmd>"));
        assert!(help_txt.contains("--prompt-file"));
        assert!(help_txt.contains("-pp"));
        assert!(help_txt.contains("--no-hooks"));
        assert!(help_txt.contains("yy pi auth"));
        assert!(help_txt.contains("yy auth"));
        assert!(help_txt.contains("checkpoint"));
        assert!(help_txt.contains("undo"));
        assert!(help_txt.contains("sync push|pull"));
        assert!(help_txt.contains("hook install"));

        // All topic help pages render concisely
        for topic in [
            "init", "migrate", "undo", "sync", "hook", "flow", "auth", "wiki", "use", "doctor",
        ] {
            let t = render_help(LaunchSurface::Yy, Some(topic));
            assert!(t.contains("Usage:"), "missing Usage for topic '{topic}':\n{t}");
        }
    }

    #[test]
    fn session_formatting_uses_utc_iso8601_and_native_model_label() {
        let ptr = ScopePointer {
            harness: Harness::Pi,
            session_id: "0195a1b2-c3d4-7000-8000-000000000001".to_string(),
            session_path: "/tmp/s.jsonl".to_string(),
            model: None,
            thinking: None,
            live: true,
            pi_ui: false,
            updated_at: 1_798_243_200,
            ref_name: None,
        };

        let active = format_active_session(&ptr);
        assert!(active.contains("model=native"), "{active}");
        assert!(active.contains("updated_at=2026-12-26T00:00:00Z"), "{active}");

        let line = format_pointer_line("  *", &ptr);
        assert!(line.contains("model=native"), "{line}");
        assert!(line.contains("ts=2026-12-26T00:00:00Z"), "{line}");
    }

    #[test]
    fn canonical_display_path_cleans_dotdot_and_preserves_symlink_name() {
        let dir = temp_dir("canon-disp");
        let bin_dir = dir.join("bin");
        let assets_dir = dir.join("assets");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&assets_dir).unwrap();

        let asset = assets_dir.join("yylo-pi-sync.mjs");
        fs::write(&asset, "// sync\n").unwrap();
        let ugly = bin_dir.join("..").join("assets").join("yylo-pi-sync.mjs");
        let clean = canonical_display_path(&ugly);
        assert_eq!(clean, fs::canonicalize(&asset).unwrap());
        assert!(!clean.to_string_lossy().contains(".."));

        #[cfg(unix)]
        {
            let target = dir.join("real-ledger-bin");
            fs::write(&target, "#!/bin/sh\n").unwrap();
            let link = bin_dir.join("yylo-ledger");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let ugly_link = assets_dir.join("..").join("bin").join("yylo-ledger");
            let clean_link = canonical_display_path(&ugly_link);
            assert_eq!(
                clean_link,
                fs::canonicalize(&bin_dir).unwrap().join("yylo-ledger")
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn round2_use_refuses_to_overwrite_corrupt_project_config() {
        let dir = temp_dir("use-corrupt");
        fs::create_dir_all(dir.join(".yylo")).unwrap();
        let corrupt = "[safeguards]\ndeny_paths = [\".env\", \"custom-secret.txt\"]\n[broken_header\n";
        let cfg_path = dir.join(".yylo/config.toml");
        fs::write(&cfg_path, corrupt).unwrap();

        let err = apply_use_in_dir(&dir, Some(Harness::Codex), Some(":max".to_string())).unwrap_err();
        assert!(err.contains("refusing to overwrite invalid project config"), "{err}");
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), corrupt);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v041_init_handles_master_branch_escaping_non_git_hooks_and_symlinks() {
        let dir = temp_dir("v041-init");

        // 1. `--git-hooks` in non-git dir fails BEFORE writing partial files
        let non_git_ctx = fake_ctx(&dir);
        let err = init_in_dir(&non_git_ctx, InitMode::Simple, true, false).unwrap_err();
        assert!(err.contains("not inside a git repository"), "{err}");
        assert!(!dir.join(".yylo/config.toml").exists());
        assert!(!dir.join("AGENTS.md").exists());

        // 2. `detect_default_target_branch` detects `master` on detached HEAD
        let fake_git = dir.join(".git");
        fs::create_dir_all(fake_git.join("refs/heads")).unwrap();
        fs::write(fake_git.join("HEAD"), "0123456789abcdef0123456789abcdef01234567\n").unwrap();
        fs::write(fake_git.join("refs/heads/master"), "0123456789abcdef0123456789abcdef01234567\n")
            .unwrap();
        let mut git_ctx = fake_ctx(&dir);
        git_ctx.git_common_dir = Some(fake_git);
        assert_eq!(detect_default_target_branch(&git_ctx), "master");

        // 3. `render_flow_toml` properly escapes quotes & backslashes in target
        let flow = render_flow_toml(r#"weird\"branch"#, &ProjectKind::Rust);
        assert!(flow.contains(r#"target = "weird\\\"branch""#), "{flow}");

        // 4. Symlinked `.yylo` directory is refused; dangling `AGENTS.md` symlink is NOT followed!
        #[cfg(unix)]
        {
            let outside = dir.join("outside");
            fs::create_dir_all(&outside).unwrap();
            let victim = outside.join("victim.md");
            std::os::unix::fs::symlink(&victim, dir.join("AGENTS.md")).unwrap();

            init_in_dir(&non_git_ctx, InitMode::Simple, false, false).unwrap();
            assert!(!victim.exists(), "dangling AGENTS.md symlink must NOT be followed!");

            // With --force, symlink is replaced atomically without writing to victim
            init_in_dir(&non_git_ctx, InitMode::Simple, false, true).unwrap();
            assert!(!victim.exists(), "--force must NOT write through symlink target!");
            assert!(!fs::symlink_metadata(dir.join("AGENTS.md"))
                .unwrap()
                .file_type()
                .is_symlink());

            // Symlinked `.yylo` is rejected outright
            let dir2 = temp_dir("v041-init-symlink-dir");
            std::os::unix::fs::symlink(&outside, dir2.join(".yylo")).unwrap();
            let err2 = init_in_dir(&fake_ctx(&dir2), InitMode::Simple, false, true).unwrap_err();
            assert!(err2.contains("symlink"), "{err2}");
            assert!(!outside.join("config.toml").exists());
            let _ = fs::remove_dir_all(&dir2);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v043_doctor_skills_classification_avoids_false_positive_on_legacy_v2_skills() {
        let dir = temp_dir("v043-skills-doctor");
        let skills_dir = dir.join(".agents").join("skills");

        // 0. None detected
        assert_eq!(
            format_doctor_skills_line(None, &[]),
            "none detected locally (optional)"
        );

        // 1. Legacy v2 + custom skills ONLY -> MUST report `warn`, NEVER `ok`!
        let legacy_only = vec![
            "artifact-yylo".to_string(),
            "benchmark-yylo".to_string(),
            "experiment-log-yylo".to_string(),
            "study-tutor".to_string(),
            "wiki-yylo".to_string(),
        ];
        let legacy_line = format_doctor_skills_line(Some(&skills_dir), &legacy_only);
        assert!(legacy_line.starts_with("warn (0/4 v3 core;"), "{legacy_line}");
        assert!(legacy_line.contains("missing: yylo-v3-workflow, yylo-ledger-v1, yylo-flow, yylo-v2-to-v3-migration"), "{legacy_line}");
        assert!(legacy_line.contains("legacy v2: artifact-yylo, benchmark-yylo, wiki-yylo"), "{legacy_line}");
        assert!(legacy_line.contains("custom: experiment-log-yylo, study-tutor"), "{legacy_line}");

        // 2. All 4 v3 core skills + custom skills, 0 legacy -> `ok`
        let clean_v3 = vec![
            "yylo-v3-workflow".to_string(),
            "yylo-ledger-v1".to_string(),
            "yylo-flow".to_string(),
            "yylo-v2-to-v3-migration".to_string(),
            "study-tutor".to_string(),
            "yylo-publishing".to_string(),
        ];
        let ok_line = format_doctor_skills_line(Some(&skills_dir), &clean_v3);
        assert!(ok_line.starts_with("ok (4/4 v3 core + 2 custom:"), "{ok_line}");
        assert!(ok_line.contains("study-tutor, yylo-publishing"), "{ok_line}");

        // 3. All 4 v3 core skills only (no custom, no legacy) -> `ok`
        let pure_v3: Vec<String> = migrate::V3_CORE_SKILLS.iter().map(|s| (*s).to_string()).collect();
        let pure_ok = format_doctor_skills_line(Some(&skills_dir), &pure_v3);
        assert!(pure_ok.starts_with("ok (4/4 v3 core:"), "{pure_ok}");
        assert!(!pure_ok.contains("custom"), "{pure_ok}");

        // 4. All 4 v3 core skills + legacy v2 still present -> `warn`
        let mixed = vec![
            "yylo-v3-workflow".to_string(),
            "yylo-ledger-v1".to_string(),
            "yylo-flow".to_string(),
            "yylo-v2-to-v3-migration".to_string(),
            "ralph-loop-yylo".to_string(),
            "workflow-yylo".to_string(),
        ];
        let mixed_line = format_doctor_skills_line(Some(&skills_dir), &mixed);
        assert!(mixed_line.starts_with("warn (4/4 v3 core; 2 legacy v2 skill(s) still present:"), "{mixed_line}");
        assert!(mixed_line.contains("ralph-loop-yylo, workflow-yylo"), "{mixed_line}");

        // 5. Partial v3 core skills (2/4) -> `warn`
        let partial = vec![
            "yylo-v3-workflow".to_string(),
            "yylo-ledger-v1".to_string(),
        ];
        let partial_line = format_doctor_skills_line(Some(&skills_dir), &partial);
        assert!(partial_line.starts_with("warn (2/4 v3 core; missing: yylo-flow, yylo-v2-to-v3-migration)"), "{partial_line}");

        // 6. `discover_bundled_skills` prefers project `.agents/skills/` over bundled fallback
        for name in ["artifact-yylo", "study-tutor"] {
            let sdir = skills_dir.join(name);
            fs::create_dir_all(&sdir).unwrap();
            fs::write(sdir.join("SKILL.md"), "# skill\n").unwrap();
        }
        let (found_dir, found_names) = discover_bundled_skills(&dir);
        assert_eq!(found_dir.as_deref(), Some(skills_dir.as_path()));
        assert_eq!(found_names, vec!["artifact-yylo".to_string(), "study-tutor".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }
}
