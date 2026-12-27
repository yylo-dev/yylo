use crate::plugin;
use crate::types::{
    CommandAction, Harness, HookAction, InitMode, LaunchRequest, LaunchSurface, SyncAction,
};

/// First-class ecosystem plugins that always dispatch even before installation
/// (so missing-plugin hints point the user directly to the right package).
/// All other bare words only dispatch as Git-style plugins when `yylo-<cmd>` exists on `$PATH`.
const ECOSYSTEM_PLUGINS: &[&str] = &["ledger", "kanban", "wiki", "benchmark"];
const MAX_PROMPT_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Parses `argv` (including `argv[0]` for multi-call shortcut detection) into a `CommandAction`.
pub fn parse_args(argv: &[String]) -> Result<CommandAction, String> {
    let argv0 = argv.first().map(String::as_str).unwrap_or("yy");
    let surface = LaunchSurface::from_argv0(argv0);

    let mut req = seed_launch_request(surface);
    let args = if argv.len() > 1 { &argv[1..] } else { &[] };

    if args.is_empty() {
        return Ok(CommandAction::Launch(req));
    }

    let first = args[0].as_str();
    let is_primary = matches!(surface, LaunchSurface::Yy | LaunchSurface::Yylo);

    // Version flag: always on primary; on shortcuts only when passed alone (`ypl -V`).
    if (first == "-V" || first == "--version") && (is_primary || args.len() == 1) {
        return Ok(CommandAction::Version);
    }

    // Help flag: always on primary; on shortcuts only when passed alone (`ypl -h` / `ypl --help`).
    if (first == "-h" || first == "--help") && (is_primary || args.len() == 1) {
        return Ok(CommandAction::Help { topic: None });
    }

    // Primary-only (`yy` / `yylo`) core subcommands & Git-style plugin dispatch.
    // Shortcut surfaces (`ypl`, `ygg`, `ygl`, `ycd`) are never hijacked by prose words
    // like `ypl where is the bug`, `ypl use the new api`, or `ypl codex is broken`.
    if is_primary {
        if first == "help" && args.len() <= 2 {
            return Ok(CommandAction::Help {
                topic: args.get(1).cloned(),
            });
        }

        match first {
            "init" if args.len() == 1 || args[1].starts_with('-') => {
                return parse_init(&args[1..]);
            }
            "doctor" if args.len() == 1 || args[1].starts_with('-') => {
                return parse_doctor(&args[1..]);
            }
            "info" if args.len() == 1 => return Ok(CommandAction::Info),
            "where" if args.len() == 1 => return Ok(CommandAction::Where),
            "ls" | "sessions" | "branches" if args.len() == 1 => {
                return Ok(CommandAction::ListSessions);
            }
            "checkpoint" if args.len() == 1 || args[1].starts_with('-') => {
                return parse_checkpoint(&args[1..]);
            }
            "undo" if args.len() == 1 || args[1].starts_with('-') => {
                return parse_undo(&args[1..]);
            }
            "diff" if args.len() == 1 || args[1].starts_with('-') => {
                return parse_diff(&args[1..]);
            }
            "sync"
                if args.len() == 1
                    || matches!(args[1].as_str(), "push" | "pull" | "-h" | "--help") =>
            {
                return parse_sync(&args[1..]);
            }
            "hook"
                if args.len() == 1
                    || matches!(
                        args[1].as_str(),
                        "install" | "pre-commit" | "pre-push" | "-h" | "--help"
                    ) =>
            {
                return parse_hook(&args[1..]);
            }
            "migrate"
                if args.len() == 1
                    || args[1] == "v2-to-v3"
                    || args[1].starts_with('-') =>
            {
                return parse_migrate(&args[1..]);
            }
            "use" | "switch" => return parse_use(&args[1..]),
            "auth" => {
                return Ok(CommandAction::PiAuth {
                    args: args[1..].to_vec(),
                });
            }
            "pi" if args.get(1).map(String::as_str) == Some("auth") => {
                return Ok(CommandAction::PiAuth {
                    args: args[2..].to_vec(),
                });
            }
            _ => {}
        }

        // Git-style external plugin dispatch on primary `yy` / `yylo` surface
        // (supports both `yy ledger -f json list` and `yy -f json ledger list`).
        if let Some(plugin_action) = try_parse_plugin_dispatch(args) {
            return Ok(plugin_action);
        }
    } else if surface == LaunchSurface::Ypl
        && first == "auth"
        && (args.len() == 1
            || args
                .get(1)
                .is_some_and(|sub| is_pi_auth_subcommand(sub.as_str())))
    {
        return Ok(CommandAction::PiAuth {
            args: args[1..].to_vec(),
        });
    }

    // Parse launch request (leading harness token on primary, leading cc/fork verb, unified flags, @ref, prompt, extra_args)
    let mut idx = 0usize;

    if is_primary {
        if let Some(h) = parse_harness_token(args[idx].as_str()) {
            req.harness = Some(h);
            idx += 1;
        }
    }

    if idx < args.len() {
        match args[idx].as_str() {
            "cc" | "continue" | "cn" => {
                req.continue_session = true;
                idx += 1;
            }
            "fork" | "clone" => {
                req.fork = true;
                req.continue_session = true;
                idx += 1;
            }
            _ => {}
        }
    }

    let mut explicit_live = false;
    let mut has_prompt_flag = false;
    let mut has_prompt_file_flag = false;
    let mut positional: Vec<String> = Vec::new();

    while idx < args.len() {
        let tok = args[idx].as_str();

        if tok == "--" {
            req.extra_args.extend(args[idx + 1..].iter().cloned());
            break;
        }

        // Harness selection: -s / --subagent / --harness
        if tok == "-s" || tok == "--subagent" || tok == "--harness" {
            let val = next_value_non_flag(args, &mut idx, tok)?;
            req.harness = Some(parse_harness_flag(val, tok)?);
            idx += 1;
            continue;
        }
        if let Some(val) = strip_flag_eq(tok, &["-s=", "--subagent=", "--harness="]) {
            req.harness = Some(parse_harness_flag(val, tok)?);
            idx += 1;
            continue;
        }

        // Model selection: -m / --model
        if tok == "-m" || tok == "--model" {
            let val = next_value_non_flag(args, &mut idx, tok)?;
            req.model = Some(val.to_string());
            idx += 1;
            continue;
        }
        if let Some(val) = strip_flag_eq(tok, &["-m=", "--model="]) {
            validate_non_empty_flag_val(val, tok)?;
            req.model = Some(val.to_string());
            idx += 1;
            continue;
        }

        // Thinking / effort level
        if tok == "--thinking" || tok == "--effort" {
            let val = next_value_non_flag(args, &mut idx, tok)?;
            req.thinking = Some(val.to_string());
            idx += 1;
            continue;
        }
        if let Some(val) = strip_flag_eq(tok, &["--thinking=", "--effort="]) {
            validate_non_empty_flag_val(val, tok)?;
            req.thinking = Some(val.to_string());
            idx += 1;
            continue;
        }

        // Mode toggles
        if tok == "--live" {
            req.live = true;
            explicit_live = true;
            idx += 1;
            continue;
        }
        if tok == "--pi-ui" {
            req.pi_ui = true;
            idx += 1;
            continue;
        }
        if tok == "--no-hooks" || tok == "--no-hook" {
            req.no_hooks = true;
            idx += 1;
            continue;
        }
        if tok == "-c" || tok == "--continue" {
            req.continue_session = true;
            idx += 1;
            continue;
        }

        // Explicit resume ID: -r / --resume
        if tok == "-r" || tok == "--resume" {
            let val = next_value_non_flag(args, &mut idx, tok)?;
            req.resume_id = Some(validate_resume_id(val)?);
            idx += 1;
            continue;
        }
        if let Some(val) = strip_flag_eq(tok, &["-r=", "--resume="]) {
            req.resume_id = Some(validate_resume_id(val)?);
            idx += 1;
            continue;
        }

        // One-shot prompt: -p / --prompt / --print (sets live = false unless --live was explicitly passed)
        if tok == "-p" || tok == "--prompt" {
            if has_prompt_file_flag {
                return Err(
                    "cannot combine '-p'/'--prompt' with '-pp'/'--prompt-file'".to_string()
                );
            }
            let val = next_value_any(args, &mut idx, tok)?;
            if val.trim().is_empty() {
                return Err(format!("missing prompt text for '{tok}'"));
            }
            req.prompt = Some(val.to_string());
            has_prompt_flag = true;
            if !explicit_live {
                req.live = false;
            }
            idx += 1;
            continue;
        }
        if let Some(val) = strip_flag_eq(tok, &["-p=", "--prompt=", "--print="]) {
            if has_prompt_file_flag {
                return Err(
                    "cannot combine '-p'/'--prompt' with '-pp'/'--prompt-file'".to_string()
                );
            }
            if val.trim().is_empty() {
                return Err(format!("missing prompt text for '{tok}'"));
            }
            req.prompt = Some(val.to_string());
            has_prompt_flag = true;
            if !explicit_live {
                req.live = false;
            }
            idx += 1;
            continue;
        }
        if tok == "--prompt-file" || tok == "-pp" {
            if has_prompt_flag {
                return Err(
                    "cannot combine '-p'/'--prompt' with '-pp'/'--prompt-file'".to_string()
                );
            }
            let path = next_value_non_flag(args, &mut idx, tok)?;
            validate_prompt_file_path(path, tok)?;
            let contents = read_prompt_file(path)?;
            req.prompt = Some(contents);
            has_prompt_file_flag = true;
            if !explicit_live {
                req.live = false;
            }
            idx += 1;
            continue;
        }
        if let Some(path) = strip_flag_eq(tok, &["--prompt-file=", "-pp="]) {
            if has_prompt_flag {
                return Err(
                    "cannot combine '-p'/'--prompt' with '-pp'/'--prompt-file'".to_string()
                );
            }
            validate_prompt_file_path(path, tok)?;
            let contents = read_prompt_file(path)?;
            req.prompt = Some(contents);
            has_prompt_file_flag = true;
            if !explicit_live {
                req.live = false;
            }
            idx += 1;
            continue;
        }
        if tok == "--print" {
            if !explicit_live {
                req.live = false;
            }
            idx += 1;
            continue;
        }

        // Parked session ref: @<name>
        // Leaves `continue_session` untouched so `yy @newref` creates a fresh parked session
        // if `refs/<name>` does not exist, while `yy cc @name` / `yy fork @name` set it explicitly.
        if let Some(raw_ref) = tok.strip_prefix('@') {
            if positional.is_empty() && req.ref_name.is_none() {
                if raw_ref.is_empty() {
                    return Err("empty session ref name after '@'".to_string());
                }
                req.ref_name = Some(raw_ref.to_string());
                idx += 1;
                continue;
            }
        }

        // Unknown flags pass through cleanly to the underlying harness.
        // Pair known value-taking harness flags with their argument so values are not
        // misclassified as positional prompt words (e.g. `ygg --mode plan`, `ypl --tools read,bash`).
        if tok.starts_with('-') && tok.len() > 1 {
            req.extra_args.push(tok.to_string());
            if !tok.contains('=') {
                if let Some(next_tok) = args.get(idx + 1) {
                    // When `--pi-ui` (`ygl`) is active, the underlying CLI binary is `pi`, not `agy`.
                    let effective_cli_harness = if req.pi_ui {
                        Some(Harness::Pi)
                    } else {
                        req.harness
                    };
                    if !next_tok.starts_with('-')
                        && extra_flag_takes_value(tok, effective_cli_harness, next_tok)
                    {
                        req.extra_args.push(next_tok.clone());
                        idx += 2;
                        continue;
                    }
                }
            }
            idx += 1;
            continue;
        }

        // Positional prompt text
        positional.push(tok.to_string());
        idx += 1;
    }

    if !positional.is_empty() {
        let joined = positional.join(" ");
        match &mut req.prompt {
            Some(existing) if !existing.is_empty() => {
                existing.push(' ');
                existing.push_str(&joined);
            }
            _ => req.prompt = Some(joined),
        }
    }

    Ok(CommandAction::Launch(req))
}

fn seed_launch_request(surface: LaunchSurface) -> LaunchRequest {
    let (harness, live, pi_ui) = match surface {
        LaunchSurface::Ypl => (Some(Harness::Pi), true, false),
        LaunchSurface::Ygg => (Some(Harness::Agy), true, false),
        LaunchSurface::Ygl => (Some(Harness::Agy), true, true),
        LaunchSurface::Ycd => (Some(Harness::Codex), true, false),
        LaunchSurface::Yy | LaunchSurface::Yylo => (None, true, false),
    };

    LaunchRequest {
        surface,
        harness,
        live,
        pi_ui,
        no_hooks: false,
        continue_session: false,
        fork: false,
        ref_name: None,
        resume_id: None,
        model: None,
        thinking: None,
        prompt: None,
        extra_args: Vec::new(),
    }
}

fn parse_init(args: &[String]) -> Result<CommandAction, String> {
    let mut mode: Option<InitMode> = None;
    let mut git_hooks = false;
    let mut force = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--force" || arg == "-f" {
            force = true;
            idx += 1;
            continue;
        }
        if arg == "--git-hooks" {
            git_hooks = true;
            idx += 1;
            continue;
        }
        if arg == "--mode" {
            let val = next_value_non_flag(args, &mut idx, arg)?;
            mode = Some(parse_init_mode(val)?);
            idx += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--mode=") {
            validate_non_empty_flag_val(val, "--mode=")?;
            mode = Some(parse_init_mode(val)?);
            idx += 1;
            continue;
        }
        if arg == "-h" || arg == "--help" {
            return Ok(CommandAction::Help {
                topic: Some("init".to_string()),
            });
        }
        return Err(format!("unknown argument for 'init': '{arg}'"));
    }

    Ok(CommandAction::Init {
        mode,
        git_hooks,
        force,
    })
}

fn parse_init_mode(raw: &str) -> Result<InitMode, String> {
    InitMode::parse(raw).ok_or_else(|| {
        format!("invalid mode '{raw}' for 'init' (expected: simple, advanced, controller)")
    })
}

fn parse_doctor(args: &[String]) -> Result<CommandAction, String> {
    let mut deps_only = false;
    for arg in args {
        match arg.as_str() {
            "--deps" => deps_only = true,
            "-h" | "--help" => {
                return Ok(CommandAction::Help {
                    topic: Some("doctor".to_string()),
                });
            }
            other => return Err(format!("unknown argument for 'doctor': '{other}'")),
        }
    }
    Ok(CommandAction::Doctor { deps_only })
}

fn parse_checkpoint(args: &[String]) -> Result<CommandAction, String> {
    let mut label: Option<String> = None;
    let mut json = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "-h" || tok == "--help" {
            return Ok(CommandAction::Help {
                topic: Some("undo".to_string()),
            });
        }
        if tok == "--json" {
            json = true;
            idx += 1;
            continue;
        }
        if tok == "--label" || tok == "-l" {
            let val = next_value_any(args, &mut idx, tok)?;
            validate_non_empty_flag_val(val, tok)?;
            label = Some(val.to_string());
            idx += 1;
            continue;
        }
        if let Some(val) = strip_flag_eq(tok, &["--label=", "-l="]) {
            validate_non_empty_flag_val(val, tok)?;
            label = Some(val.to_string());
            idx += 1;
            continue;
        }
        return Err(format!("unknown argument for 'checkpoint': '{tok}'"));
    }

    Ok(CommandAction::Checkpoint { label, json })
}

fn parse_undo(args: &[String]) -> Result<CommandAction, String> {
    let mut list = false;
    let mut apply = false;
    let mut dry_run = false;
    let mut target_ref: Option<String> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "-h" || tok == "--help" {
            return Ok(CommandAction::Help {
                topic: Some("undo".to_string()),
            });
        }
        if tok == "--list" {
            list = true;
            idx += 1;
            continue;
        }
        if tok == "--dry-run" {
            dry_run = true;
            idx += 1;
            continue;
        }
        if tok == "--apply" {
            apply = true;
            idx += 1;
            continue;
        }
        if tok == "--ref" {
            let val = next_value_non_flag(args, &mut idx, tok)?;
            target_ref = Some(val.to_string());
            idx += 1;
            continue;
        }
        if let Some(val) = tok.strip_prefix("--ref=") {
            validate_non_empty_flag_val(val, "--ref=")?;
            target_ref = Some(val.to_string());
            idx += 1;
            continue;
        }
        return Err(format!("unknown argument for 'undo': '{tok}'"));
    }

    if apply && dry_run {
        return Err("cannot combine '--dry-run' and '--apply' for 'undo'".to_string());
    }
    if list && (apply || dry_run || target_ref.is_some()) {
        return Err(
            "cannot combine '--list' with '--apply', '--dry-run', or '--ref' for 'undo'".to_string(),
        );
    }

    Ok(CommandAction::Undo {
        list,
        apply,
        target_ref,
    })
}

fn parse_diff(args: &[String]) -> Result<CommandAction, String> {
    let mut stat = false;
    for arg in args {
        match arg.as_str() {
            "--stat" => stat = true,
            "-h" | "--help" => {
                return Ok(CommandAction::Help {
                    topic: Some("undo".to_string()),
                });
            }
            other => return Err(format!("unknown argument for 'diff': '{other}'")),
        }
    }
    Ok(CommandAction::Diff { stat })
}

fn parse_sync(args: &[String]) -> Result<CommandAction, String> {
    if args.is_empty() {
        return Err(
            "usage: yy sync <push|pull> @<name> [--push|--fetch] [--remote <origin>]".to_string(),
        );
    }
    let sub = args[0].as_str();
    if sub == "-h" || sub == "--help" {
        return Ok(CommandAction::Help {
            topic: Some("sync".to_string()),
        });
    }
    let is_push = match sub {
        "push" => true,
        "pull" => false,
        other => {
            return Err(format!(
                "unknown 'sync' subcommand '{other}' (expected: push, pull)"
            ));
        }
    };

    let mut ref_name: Option<String> = None;
    let mut remote_transfer = false;
    let mut remote = "origin".to_string();
    let mut idx = 1usize;

    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "-h" || tok == "--help" {
            return Ok(CommandAction::Help {
                topic: Some("sync".to_string()),
            });
        }
        if is_push && tok == "--push" {
            remote_transfer = true;
            idx += 1;
            continue;
        }
        if !is_push && tok == "--fetch" {
            remote_transfer = true;
            idx += 1;
            continue;
        }
        if tok == "--remote" {
            let val = next_value_non_flag(args, &mut idx, tok)?;
            remote = val.to_string();
            idx += 1;
            continue;
        }
        if let Some(val) = tok.strip_prefix("--remote=") {
            validate_non_empty_flag_val(val, "--remote=")?;
            remote = val.to_string();
            idx += 1;
            continue;
        }
        if tok.starts_with('-') {
            return Err(format!("unknown argument for 'sync {sub}': '{tok}'"));
        }
        if ref_name.is_none() {
            ref_name = Some(tok.to_string());
            idx += 1;
            continue;
        }
        return Err(format!("unexpected argument for 'sync {sub}': '{tok}'"));
    }

    let Some(raw_ref) = ref_name else {
        return Err(format!(
            "missing session ref for 'sync {sub}' (usage: yy sync {sub} @<name>)"
        ));
    };

    if is_push {
        Ok(CommandAction::Sync(SyncAction::Push {
            ref_name: raw_ref,
            push_remote: remote_transfer,
            remote,
        }))
    } else {
        Ok(CommandAction::Sync(SyncAction::Pull {
            ref_name: raw_ref,
            fetch_remote: remote_transfer,
            remote,
        }))
    }
}

fn parse_hook(args: &[String]) -> Result<CommandAction, String> {
    if args.is_empty() {
        return Err("usage: yy hook <install [--force]|pre-commit|pre-push>".to_string());
    }
    match args[0].as_str() {
        "-h" | "--help" => Ok(CommandAction::Help {
            topic: Some("hook".to_string()),
        }),
        "install" => {
            let mut force = false;
            for arg in &args[1..] {
                match arg.as_str() {
                    "--force" | "-f" => force = true,
                    "-h" | "--help" => {
                        return Ok(CommandAction::Help {
                            topic: Some("hook".to_string()),
                        });
                    }
                    other => return Err(format!("unknown argument for 'hook install': '{other}'")),
                }
            }
            Ok(CommandAction::Hook(HookAction::Install { force }))
        }
        "pre-commit" => {
            if matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
                return Ok(CommandAction::Help {
                    topic: Some("hook".to_string()),
                });
            }
            Ok(CommandAction::Hook(HookAction::PreCommit))
        }
        "pre-push" => {
            if matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
                return Ok(CommandAction::Help {
                    topic: Some("hook".to_string()),
                });
            }
            Ok(CommandAction::Hook(HookAction::PrePush {
                args: args[1..].to_vec(),
            }))
        }
        other => Err(format!(
            "unknown 'hook' subcommand '{other}' (expected: install, pre-commit, pre-push)"
        )),
    }
}

fn parse_migrate(args: &[String]) -> Result<CommandAction, String> {
    let mut apply = false;
    let mut dry_run = false;
    let mut include_ledger = false;
    let mut force = false;
    let mut json = false;
    let mut idx = 0usize;

    if matches!(args.first().map(String::as_str), Some("v2-to-v3")) {
        idx = 1;
    }

    while idx < args.len() {
        let tok = args[idx].as_str();
        match tok {
            "-h" | "--help" => {
                return Ok(CommandAction::Help {
                    topic: Some("migrate".to_string()),
                });
            }
            "--dry-run" => dry_run = true,
            "--apply" => apply = true,
            "--ledger" => include_ledger = true,
            "--force" => force = true,
            "--json" => json = true,
            "-f" | "--format" => {
                let val = next_value_non_flag(args, &mut idx, tok)?;
                if val.eq_ignore_ascii_case("json") {
                    json = true;
                } else if !val.eq_ignore_ascii_case("text") {
                    return Err(format!(
                        "invalid format '{val}' for 'migrate' (expected: text, json)"
                    ));
                }
            }
            other => {
                if let Some(val) = strip_flag_eq(other, &["-f=", "--format="]) {
                    if val.eq_ignore_ascii_case("json") {
                        json = true;
                    } else if !val.eq_ignore_ascii_case("text") {
                        return Err(format!(
                            "invalid format '{val}' for 'migrate' (expected: text, json)"
                        ));
                    }
                } else {
                    return Err(format!("unknown argument for 'migrate': '{other}'"));
                }
            }
        }
        idx += 1;
    }

    if apply && dry_run {
        return Err("cannot combine '--dry-run' and '--apply' for 'migrate'".to_string());
    }

    Ok(CommandAction::Migrate {
        apply,
        include_ledger,
        force,
        json,
    })
}

fn parse_use(args: &[String]) -> Result<CommandAction, String> {
    let mut harness: Option<Harness> = None;
    let mut model: Option<String> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "-h" || tok == "--help" {
            return Ok(CommandAction::Help {
                topic: Some("use".to_string()),
            });
        }
        if tok == "-m" || tok == "--model" {
            let val = next_value_non_flag(args, &mut idx, tok)?;
            model = Some(val.to_string());
            idx += 1;
            continue;
        }
        if let Some(val) = strip_flag_eq(tok, &["-m=", "--model="]) {
            validate_non_empty_flag_val(val, tok)?;
            model = Some(val.to_string());
            idx += 1;
            continue;
        }
        if tok == "-s" || tok == "--subagent" || tok == "--harness" {
            if harness.is_some() {
                return Err("duplicate harness specified for 'use' (pass at most one harness)".to_string());
            }
            let val = next_value_non_flag(args, &mut idx, tok)?;
            harness = Some(parse_harness_flag(val, tok)?);
            idx += 1;
            continue;
        }
        if let Some(val) = strip_flag_eq(tok, &["-s=", "--subagent=", "--harness="]) {
            if harness.is_some() {
                return Err("duplicate harness specified for 'use' (pass at most one harness)".to_string());
            }
            harness = Some(parse_harness_flag(val, tok)?);
            idx += 1;
            continue;
        }
        if harness.is_none() {
            if let Some(h) = Harness::parse(tok) {
                harness = Some(h);
                idx += 1;
                continue;
            }
        }
        return Err(format!(
            "unexpected argument for 'use': '{tok}' (usage: yy use [pi|codex|agy] [-m <model|:tier>])"
        ));
    }

    if harness.is_none() && model.is_none() {
        return Err("usage: yy use [pi|codex|agy] [-m <model|:tier>]".to_string());
    }

    Ok(CommandAction::Use { harness, model })
}

fn next_value_any<'a>(args: &'a [String], idx: &mut usize, flag: &str) -> Result<&'a str, String> {
    let next = *idx + 1;
    if next >= args.len() {
        return Err(format!("missing value for '{flag}'"));
    }
    *idx = next;
    Ok(args[next].as_str())
}

fn validate_non_empty_flag_val(val: &str, flag: &str) -> Result<(), String> {
    if val.trim().is_empty() {
        return Err(format!("missing value for '{flag}'"));
    }
    if val.chars().any(|c| matches!(c, '\n' | '\r' | '\0')) {
        return Err(format!(
            "invalid value for '{flag}': cannot contain newline or NUL characters"
        ));
    }
    Ok(())
}

fn next_value_non_flag<'a>(
    args: &'a [String],
    idx: &mut usize,
    flag: &str,
) -> Result<&'a str, String> {
    let next = *idx + 1;
    if next >= args.len() {
        return Err(format!("missing value for '{flag}'"));
    }
    let val = args[next].as_str();
    if val.starts_with('-') {
        return Err(format!(
            "missing value for '{flag}' (got flag '{val}'; use '{flag}={val}' if intentional)"
        ));
    }
    validate_non_empty_flag_val(val, flag)?;
    *idx = next;
    Ok(val)
}

fn try_parse_plugin_dispatch(args: &[String]) -> Option<CommandAction> {
    if args.is_empty() {
        return None;
    }
    let mut idx = 0usize;
    while idx < args.len() {
        let tok = args[idx].as_str();
        if !tok.starts_with('-') {
            break;
        }
        match tok {
            "-f" | "--format" | "-d" | "--dir" => {
                if idx + 1 >= args.len() {
                    return None;
                }
                idx += 2;
            }
            "--json" | "--raw" | "-q" | "--quiet" => {
                idx += 1;
            }
            _ if tok.starts_with("--format=")
                || tok.starts_with("-f=")
                || tok.starts_with("--dir=")
                || tok.starts_with("-d=") =>
            {
                idx += 1;
            }
            _ => return None,
        }
    }
    let cmd = args.get(idx)?.as_str();
    if !is_plugin_candidate(cmd) || is_launch_verb(cmd) || parse_harness_token(cmd).is_some() {
        return None;
    }
    let is_ecosystem = ECOSYSTEM_PLUGINS.contains(&cmd);
    let on_path = is_ecosystem || plugin::find_in_path(&format!("yylo-{cmd}")).is_some();
    if !on_path {
        return None;
    }
    let mut forwarded = Vec::with_capacity(args.len().saturating_sub(1));
    forwarded.extend_from_slice(&args[..idx]);
    forwarded.extend_from_slice(&args[idx + 1..]);
    Some(CommandAction::Plugin {
        name: cmd.to_string(),
        args: forwarded,
    })
}

fn extra_flag_takes_value(flag: &str, harness: Option<Harness>, next_tok: &str) -> bool {
    // Harness-specific flags whose arity differs between pi, codex, and agy.
    match flag {
        "--sandbox" => {
            return match harness {
                Some(Harness::Codex) => true,
                Some(Harness::Agy) | Some(Harness::Pi) => false,
                None => matches!(
                    next_tok,
                    "read-only" | "workspace-write" | "danger-full-access"
                ),
            };
        }
        "-a" => {
            return match harness {
                Some(Harness::Codex) => true,
                Some(Harness::Pi) | Some(Harness::Agy) => false,
                None => matches!(
                    next_tok,
                    "on-request" | "never" | "untrusted" | "on-failure"
                ),
            };
        }
        "--print" => {
            return matches!(harness, Some(Harness::Agy));
        }
        "--list-models" => {
            return matches!(harness, Some(Harness::Pi) | None);
        }
        _ => {}
    }

    matches!(
        flag,
        // Shared / Pi 1.10.0 value flags
        "--provider"
            | "--api-key"
            | "--system-prompt"
            | "--append-system-prompt"
            | "--mode"
            | "--session"
            | "--session-id"
            | "--fork"
            | "--session-dir"
            | "--agent-dir"
            | "--name"
            | "-n"
            | "--models"
            | "--tools"
            | "-t"
            | "--exclude-tools"
            | "-xt"
            | "--extension"
            | "-e"
            | "--skill"
            | "--prompt-template"
            | "--theme"
            | "--use-theme"
            | "--export"
            | "--tui-mode"
            // Codex 0.166.0 value flags
            | "--config"
            | "--enable"
            | "--disable"
            | "-i"
            | "--image"
            | "--local-provider"
            | "--profile"
            | "-C"
            | "--cd"
            | "--add-dir"
            | "--ask-for-approval"
            | "--remote"
            | "--remote-auth-token-env"
            | "--thread-source"
            | "--cyber-access-program"
            | "--output-schema"
            | "-o"
            | "--output-last-message"
            // Agy 1.6.4 value flags
            | "--agent"
            | "--conversation"
            | "--hub-port"
            | "--prompt-interactive"
            | "--input-format"
            | "--json-schema"
            | "--log-file"
            | "--output-format"
            | "--print-timeout"
            | "--project"
            | "--settings"
    )
}

fn validate_resume_id(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Err("resume session id cannot be empty or whitespace-only".to_string());
    }
    if raw.chars().any(|c| matches!(c, '\n' | '\r' | '\0')) {
        return Err("resume session id cannot contain newline or NUL characters".to_string());
    }
    Ok(raw.to_string())
}

fn strip_flag_eq<'a>(tok: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    for p in prefixes {
        if let Some(rest) = tok.strip_prefix(p) {
            return Some(rest);
        }
    }
    None
}

fn parse_harness_token(tok: &str) -> Option<Harness> {
    match tok {
        "pi" => Some(Harness::Pi),
        "codex" => Some(Harness::Codex),
        "agy" | "antigravity" => Some(Harness::Agy),
        _ => None,
    }
}

fn parse_harness_flag(raw: &str, flag: &str) -> Result<Harness, String> {
    Harness::parse(raw)
        .ok_or_else(|| format!("unknown harness '{raw}' for '{flag}' (expected: pi, codex, agy)"))
}

fn is_launch_verb(tok: &str) -> bool {
    matches!(tok, "cc" | "continue" | "cn" | "fork" | "clone")
}

fn is_pi_auth_subcommand(tok: &str) -> bool {
    matches!(
        tok,
        "login"
            | "logout"
            | "print-api-key"
            | "print-bearer-token"
            | "check"
            | "-h"
            | "--help"
    )
}

fn validate_prompt_file_path(val: &str, flag: &str) -> Result<(), String> {
    if val.trim().is_empty() {
        return Err(format!("missing prompt file path for '{flag}'"));
    }
    if val.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!(
            "invalid prompt file path for '{flag}': cannot contain control characters"
        ));
    }
    Ok(())
}

fn read_prompt_file(path: &str) -> Result<String, String> {
    use std::io::Read;

    let file = std::fs::File::open(path)
        .map_err(|e| format!("failed to open prompt file '{path}': {e}"))?;
    let mut buf = Vec::new();
    file.take(MAX_PROMPT_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read prompt file '{path}': {e}"))?;
    if buf.len() as u64 > MAX_PROMPT_FILE_BYTES {
        return Err(format!(
            "prompt file '{path}' exceeds maximum size of 16 MiB"
        ));
    }
    let text = String::from_utf8(buf)
        .map_err(|e| format!("prompt file '{path}' is not valid UTF-8: {e}"))?;
    if text.trim().is_empty() {
        return Err(format!("prompt file '{path}' is empty or whitespace-only"));
    }
    Ok(text)
}

fn is_plugin_candidate(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn shortcuts_preseed_surface_defaults() {
        let cases = [
            ("ypl", LaunchSurface::Ypl, Some(Harness::Pi), true, false),
            ("ygg", LaunchSurface::Ygg, Some(Harness::Agy), true, false),
            ("ygl", LaunchSurface::Ygl, Some(Harness::Agy), true, true),
            ("ycd", LaunchSurface::Ycd, Some(Harness::Codex), true, false),
            (
                "/usr/local/bin/ygl3",
                LaunchSurface::Ygl,
                Some(Harness::Agy),
                true,
                true,
            ),
            ("yy", LaunchSurface::Yy, None, true, false),
        ];

        for (bin, surface, harness, live, pi_ui) in cases {
            let action = parse_args(&sv(&[bin])).unwrap();
            match action {
                CommandAction::Launch(req) => {
                    assert_eq!(req.surface, surface);
                    assert_eq!(req.harness, harness);
                    assert_eq!(req.live, live);
                    assert_eq!(req.pi_ui, pi_ui);
                }
                other => panic!("expected Launch for {bin}, got {other:?}"),
            }
        }
    }

    #[test]
    fn shortcut_cc_and_fork_work_everywhere() {
        for bin in ["ypl", "ygg", "ygl", "ycd", "yy"] {
            let cc = parse_args(&sv(&[bin, "cc", "-m", ":max"])).unwrap();
            match cc {
                CommandAction::Launch(req) => {
                    assert!(req.continue_session);
                    assert!(!req.fork);
                    assert_eq!(req.model.as_deref(), Some(":max"));
                }
                other => panic!("expected Launch for {bin} cc, got {other:?}"),
            }

            let fork = parse_args(&sv(&[bin, "fork", "@exp"])).unwrap();
            match fork {
                CommandAction::Launch(req) => {
                    assert!(req.continue_session);
                    assert!(req.fork);
                    assert_eq!(req.ref_name.as_deref(), Some("exp"));
                }
                other => panic!("expected Launch for {bin} fork, got {other:?}"),
            }
        }
    }

    #[test]
    fn shortcuts_are_not_hijacked_by_core_subcommands_or_harness_names() {
        let cases = [
            (&["ypl", "where", "is", "the", "bug"][..], Harness::Pi, "where is the bug"),
            (&["ypl", "use", "the", "new", "api"][..], Harness::Pi, "use the new api"),
            (&["ypl", "codex", "is", "broken"][..], Harness::Pi, "codex is broken"),
            (&["ycd", "doctor", "check"][..], Harness::Codex, "doctor check"),
            (&["ygg", "help", "me", "refactor"][..], Harness::Agy, "help me refactor"),
            (&["ygl", "init", "a", "repo"][..], Harness::Agy, "init a repo"),
        ];

        for (argv, expected_harness, expected_prompt) in cases {
            match parse_args(&sv(argv)).unwrap() {
                CommandAction::Launch(req) => {
                    assert_eq!(req.harness, Some(expected_harness));
                    assert_eq!(req.prompt.as_deref(), Some(expected_prompt));
                }
                other => panic!("expected Launch for {argv:?}, got {other:?}"),
            }
        }

        // Single `-V` / `-h` still works on shortcuts
        assert_eq!(
            parse_args(&sv(&["ypl", "-V"])).unwrap(),
            CommandAction::Version
        );
        assert_eq!(
            parse_args(&sv(&["ypl", "--help"])).unwrap(),
            CommandAction::Help { topic: None }
        );
    }

    #[test]
    fn primary_multi_word_prompts_do_not_collide_with_zero_arg_subcommands() {
        match parse_args(&sv(&["yy", "where", "is", "the", "bug"])).unwrap() {
            CommandAction::Launch(req) => {
                assert_eq!(req.prompt.as_deref(), Some("where is the bug"));
            }
            other => panic!("expected Launch, got {other:?}"),
        }

        match parse_args(&sv(&["yy", "test", "auth", "flow"])).unwrap() {
            CommandAction::Launch(req) => {
                assert_eq!(req.prompt.as_deref(), Some("test auth flow"));
            }
            other => panic!("expected Launch for `yy test auth flow`, got {other:?}"),
        }

        match parse_args(&sv(&["yy", "init", "the", "database"])).unwrap() {
            CommandAction::Launch(req) => {
                assert_eq!(req.prompt.as_deref(), Some("init the database"));
            }
            other => panic!("expected Launch for `yy init the database`, got {other:?}"),
        }
    }

    #[test]
    fn prompt_flag_switches_to_headless_unless_live_passed() {
        let headless = parse_args(&sv(&["yy", "-p", "explain Cargo.toml"])).unwrap();
        match headless {
            CommandAction::Launch(req) => {
                assert!(!req.live);
                assert_eq!(req.prompt.as_deref(), Some("explain Cargo.toml"));
            }
            other => panic!("expected Launch, got {other:?}"),
        }

        let live_after = parse_args(&sv(&["yy", "-p", "explain", "--live"])).unwrap();
        match live_after {
            CommandAction::Launch(req) => assert!(req.live),
            other => panic!("expected Launch, got {other:?}"),
        }

        let live_before = parse_args(&sv(&["yy", "--live", "-p", "explain"])).unwrap();
        match live_before {
            CommandAction::Launch(req) => assert!(req.live),
            other => panic!("expected Launch, got {other:?}"),
        }
    }

    #[test]
    fn core_subcommands_and_use_parsing() {
        assert_eq!(
            parse_args(&sv(&["yy", "--version"])).unwrap(),
            CommandAction::Version
        );
        assert_eq!(
            parse_args(&sv(&["yy", "help", "use"])).unwrap(),
            CommandAction::Help {
                topic: Some("use".to_string())
            }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "init", "--force"])).unwrap(),
            CommandAction::Init {
                mode: None,
                git_hooks: false,
                force: true,
            }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "doctor"])).unwrap(),
            CommandAction::Doctor { deps_only: false }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "info"])).unwrap(),
            CommandAction::Info
        );
        assert_eq!(
            parse_args(&sv(&["yy", "where"])).unwrap(),
            CommandAction::Where
        );
        assert_eq!(
            parse_args(&sv(&["yy", "ls"])).unwrap(),
            CommandAction::ListSessions
        );
        assert_eq!(
            parse_args(&sv(&["yy", "use", "codex"])).unwrap(),
            CommandAction::Use {
                harness: Some(Harness::Codex),
                model: None,
            }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "use", "pi", "-m", ":max"])).unwrap(),
            CommandAction::Use {
                harness: Some(Harness::Pi),
                model: Some(":max".to_string()),
            }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "use", "-m", ":fast"])).unwrap(),
            CommandAction::Use {
                harness: None,
                model: Some(":fast".to_string()),
            }
        );
    }

    #[test]
    fn nested_harness_verb_ref_unknown_flags_and_double_dash() {
        let act = parse_args(&sv(&[
            "yy",
            "pi",
            "cc",
            "@auth",
            "--thinking",
            "high",
            "--no-tools",
            "fix login",
            "--",
            "--raw-flag",
            "value",
        ]))
        .unwrap();

        match act {
            CommandAction::Launch(req) => {
                assert_eq!(req.harness, Some(Harness::Pi));
                assert!(req.continue_session);
                assert_eq!(req.ref_name.as_deref(), Some("auth"));
                assert_eq!(req.thinking.as_deref(), Some("high"));
                assert_eq!(req.prompt.as_deref(), Some("fix login"));
                assert_eq!(req.extra_args, vec!["--no-tools", "--raw-flag", "value"]);
            }
            other => panic!("expected Launch, got {other:?}"),
        }
    }

    #[test]
    fn ref_without_cc_or_fork_leaves_continue_session_false() {
        let act = parse_args(&sv(&["yy", "@refactor", "-s", "agy", "--pi-ui"])).unwrap();
        match act {
            CommandAction::Launch(req) => {
                assert_eq!(req.ref_name.as_deref(), Some("refactor"));
                assert!(!req.continue_session);
                assert!(!req.fork);
                assert_eq!(req.harness, Some(Harness::Agy));
                assert!(req.pi_ui);
            }
            other => panic!("expected Launch, got {other:?}"),
        }
    }

    #[test]
    fn plugin_dispatch_distinguishes_ecosystem_plugins_from_prompts() {
        assert_eq!(
            parse_args(&sv(&["yy", "ledger", "list", "--status", "todo"])).unwrap(),
            CommandAction::Plugin {
                name: "ledger".to_string(),
                args: sv(&["list", "--status", "todo"]),
            }
        );
        assert_eq!(
            parse_args(&sv(&["yylo", "wiki", "search", "auth"])).unwrap(),
            CommandAction::Plugin {
                name: "wiki".to_string(),
                args: sv(&["search", "auth"]),
            }
        );

        // Sentence with spaces is a positional prompt, NOT a plugin
        let prompt = parse_args(&sv(&["yy", "fix the bug"])).unwrap();
        match prompt {
            CommandAction::Launch(req) => {
                assert_eq!(req.prompt.as_deref(), Some("fix the bug"));
                assert!(req.live);
            }
            other => panic!("expected Launch for prompt, got {other:?}"),
        }

        // Unknown bare word not on PATH is also treated as a positional prompt
        let single_word = parse_args(&sv(&["yy", "hello"])).unwrap();
        match single_word {
            CommandAction::Launch(req) => {
                assert_eq!(req.prompt.as_deref(), Some("hello"));
            }
            other => panic!("expected Launch for single-word prompt, got {other:?}"),
        }

        // Shortcut surfaces do not intercept plugin names — they forward as prompt
        let shortcut_word = parse_args(&sv(&["ypl", "ledger"])).unwrap();
        match shortcut_word {
            CommandAction::Launch(req) => {
                assert_eq!(req.harness, Some(Harness::Pi));
                assert_eq!(req.prompt.as_deref(), Some("ledger"));
            }
            other => panic!("expected Launch on shortcut, got {other:?}"),
        }
    }

    #[test]
    fn rejects_invalid_resume_ids_and_flag_swallowing() {
        // B4: empty, whitespace-only, or control-char resume IDs must fail fast
        assert!(parse_args(&sv(&["yy", "-r", ""])).is_err());
        assert!(parse_args(&sv(&["yy", "-r", "   "])).is_err());
        assert!(parse_args(&sv(&["yy", "-r="])).is_err());
        assert!(parse_args(&sv(&["yy", "--resume="])).is_err());
        assert!(parse_args(&sv(&["yy", "--resume=abc\ndef"])).is_err());
        assert!(parse_args(&sv(&["yy", "-r", "abc\rdef"])).is_err());
        assert!(parse_args(&sv(&["yy", "-r", "abc\0def"])).is_err());

        // B4: flag-like values after -m/-s/--thinking/-r must fail fast unless passed via `--flag=val`
        assert!(parse_args(&sv(&["yy", "-m", "--thinking", "high"])).is_err());
        assert!(parse_args(&sv(&["yy", "-s", "--live"])).is_err());
        assert!(parse_args(&sv(&["yy", "--thinking", "-m", ":fast"])).is_err());
        assert!(parse_args(&sv(&["yy", "-r", "--live"])).is_err());

        // Explicit `--flag=val` still works
        let act = parse_args(&sv(&[
            "yy",
            "--harness=codex",
            "--model=:smart",
            "--effort=xhigh",
            "-r",
            "01950000-0000-7000-8000-000000000001",
            "-c",
        ]))
        .unwrap();

        match act {
            CommandAction::Launch(req) => {
                assert_eq!(req.harness, Some(Harness::Codex));
                assert_eq!(req.model.as_deref(), Some(":smart"));
                assert_eq!(req.thinking.as_deref(), Some("xhigh"));
                assert_eq!(
                    req.resume_id.as_deref(),
                    Some("01950000-0000-7000-8000-000000000001")
                );
                assert!(req.continue_session);
            }
            other => panic!("expected Launch, got {other:?}"),
        }

        assert!(parse_args(&sv(&["yy", "use"])).is_err());
        assert!(parse_args(&sv(&["yy", "@"])).is_err());
        assert!(parse_args(&sv(&["yy", "-m"])).is_err());
        assert!(parse_args(&sv(&["yy", "-s", "bogus"])).is_err());
        assert!(parse_args(&sv(&["yy", "-m", ""])).is_err());
        assert!(parse_args(&sv(&["yy", "-m", "   "])).is_err());
        assert!(parse_args(&sv(&["yy", "--thinking", ""])).is_err());
        assert!(parse_args(&sv(&["yy", "use", "-m", ""])).is_err());
        assert!(parse_args(&sv(&["yy", "use", "-m", "bad\nval"])).is_err());
        assert!(parse_args(&sv(&["yy", "init", "--unknown"])).is_err());
    }

    #[test]
    fn pairs_unknown_value_taking_harness_flags_without_corrupting_prompt() {
        // Agy value flags
        match parse_args(&sv(&["ygg", "--mode", "plan"])).unwrap() {
            CommandAction::Launch(req) => {
                assert_eq!(req.extra_args, vec!["--mode", "plan"]);
                assert_eq!(req.prompt, None);
            }
            other => panic!("expected Launch, got {other:?}"),
        }
        match parse_args(&sv(&["ygg", "--agent", "reviewer", "audit src"])).unwrap() {
            CommandAction::Launch(req) => {
                assert_eq!(req.extra_args, vec!["--agent", "reviewer"]);
                assert_eq!(req.prompt.as_deref(), Some("audit src"));
            }
            other => panic!("expected Launch, got {other:?}"),
        }
        // Agy --sandbox is boolean, so following text stays prompt
        match parse_args(&sv(&["ygg", "--sandbox", "audit src"])).unwrap() {
            CommandAction::Launch(req) => {
                assert_eq!(req.extra_args, vec!["--sandbox"]);
                assert_eq!(req.prompt.as_deref(), Some("audit src"));
            }
            other => panic!("expected Launch, got {other:?}"),
        }

        // Codex --sandbox takes a value
        match parse_args(&sv(&["ycd", "--sandbox", "read-only", "-p", "check tests"])).unwrap() {
            CommandAction::Launch(req) => {
                assert_eq!(req.extra_args, vec!["--sandbox", "read-only"]);
                assert_eq!(req.prompt.as_deref(), Some("check tests"));
                assert!(!req.live);
            }
            other => panic!("expected Launch, got {other:?}"),
        }

        // Pi value flags
        match parse_args(&sv(&["ypl", "--tools", "read,bash", "--provider", "openai", "hi"]))
            .unwrap()
        {
            CommandAction::Launch(req) => {
                assert_eq!(
                    req.extra_args,
                    vec!["--tools", "read,bash", "--provider", "openai"]
                );
                assert_eq!(req.prompt.as_deref(), Some("hi"));
            }
            other => panic!("expected Launch, got {other:?}"),
        }
    }

    #[test]
    fn leading_global_plugin_flags_dispatch_to_plugin() {
        assert_eq!(
            parse_args(&sv(&["yy", "-f", "json", "ledger", "list"])).unwrap(),
            CommandAction::Plugin {
                name: "ledger".to_string(),
                args: sv(&["-f", "json", "list"]),
            }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "--json", "wiki", "--path"])).unwrap(),
            CommandAction::Plugin {
                name: "wiki".to_string(),
                args: sv(&["--json", "--path"]),
            }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "ledger", "-f", "json", "list"])).unwrap(),
            CommandAction::Plugin {
                name: "ledger".to_string(),
                args: sv(&["-f", "json", "list"]),
            }
        );
    }

    #[test]
    fn round2_print_flag_ygl_flag_arity_empty_prompt_and_duplicate_use_harness() {
        // 1. `--print` switches `ypl` and `ygl` to headless (`live = false`)
        for bin in ["ypl", "ygl", "ygg", "ycd"] {
            match parse_args(&sv(&[bin, "--print", "hello world"])).unwrap() {
                CommandAction::Launch(req) => {
                    assert!(!req.live, "{bin} --print must set live = false");
                    assert_eq!(req.prompt.as_deref(), Some("hello world"));
                    assert!(!req.extra_args.contains(&"--print".to_string()));
                }
                other => panic!("expected Launch for {bin} --print, got {other:?}"),
            }
        }
        // `ypl --print -m :fast "hello"` works even with a flag right after `--print`
        match parse_args(&sv(&["ypl", "--print", "-m", ":fast", "hello"])).unwrap() {
            CommandAction::Launch(req) => {
                assert!(!req.live);
                assert_eq!(req.model.as_deref(), Some(":fast"));
                assert_eq!(req.prompt.as_deref(), Some("hello"));
            }
            other => panic!("expected Launch, got {other:?}"),
        }

        // 2. `ygl --list-models gemini` pairs `gemini` with `--list-models` (Pi CLI arity, not Agy!)
        match parse_args(&sv(&["ygl", "--list-models", "gemini"])).unwrap() {
            CommandAction::Launch(req) => {
                assert!(req.pi_ui);
                assert_eq!(req.extra_args, vec!["--list-models", "gemini"]);
                assert_eq!(req.prompt, None);
            }
            other => panic!("expected Launch for ygl --list-models, got {other:?}"),
        }

        // 3. Empty `-p ""`, `-p=`, `--prompt=`, `--model=`, `--thinking=`, `-s=` rejected cleanly
        for bad in [
            &["yy", "-p", ""][..],
            &["yy", "-p", "   "][..],
            &["yy", "-p="][..],
            &["yy", "--prompt="][..],
            &["yy", "--print="][..],
            &["yy", "--model="][..],
            &["yy", "--thinking="][..],
            &["yy", "-s="][..],
            &["yy", "use", "pi", "codex"][..],
            &["yy", "use", "pi", "-s", "codex"][..],
            &["yy", "use", "-s", "pi", "-s", "codex"][..],
        ] {
            assert!(
                parse_args(&sv(bad)).is_err(),
                "expected parse error for {bad:?}"
            );
        }
    }

    #[test]
    fn v033_prompt_file_and_pp_validation_headless_live_and_exclusivity() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "yylo-cli-prompt-file-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let valid_file = dir.join("prompt.md");
        std::fs::write(&valid_file, "Refactor parser\nKeep zero deps.\n").unwrap();
        let valid_path = valid_file.to_string_lossy().into_owned();

        let empty_file = dir.join("empty.txt");
        std::fs::write(&empty_file, "   \n\t  ").unwrap();
        let empty_path = empty_file.to_string_lossy().into_owned();

        let bad_utf8_file = dir.join("bad.bin");
        std::fs::write(&bad_utf8_file, [0xffu8, 0xfe, 0x00, 0x80]).unwrap();
        let bad_utf8_path = bad_utf8_file.to_string_lossy().into_owned();

        let huge_file = dir.join("huge.txt");
        {
            let f = std::fs::File::create(&huge_file).unwrap();
            f.set_len(MAX_PROMPT_FILE_BYTES + 1).unwrap();
        }
        let huge_path = huge_file.to_string_lossy().into_owned();

        let missing_path = dir.join("does-not-exist.txt").to_string_lossy().into_owned();

        // 1. All 4 flag spellings work and switch to headless (`live = false`)
        let eq_long = format!("--prompt-file={valid_path}");
        let eq_short = format!("-pp={valid_path}");
        for argv in [
            vec!["yy", "--prompt-file", &valid_path],
            vec!["ypl", "-pp", &valid_path],
            vec!["ygg", &eq_long],
            vec!["ycd", &eq_short],
        ] {
            match parse_args(&sv(&argv)).unwrap() {
                CommandAction::Launch(req) => {
                    assert!(!req.live, "expected headless for {argv:?}");
                    assert_eq!(
                        req.prompt.as_deref(),
                        Some("Refactor parser\nKeep zero deps.\n")
                    );
                }
                other => panic!("expected Launch for {argv:?}, got {other:?}"),
            }
        }

        // 2. `--live` before or after `-pp` overrides back to interactive live mode
        for argv in [
            vec!["ypl", "--live", "-pp", &valid_path],
            vec!["ypl", "-pp", &valid_path, "--live"],
        ] {
            match parse_args(&sv(&argv)).unwrap() {
                CommandAction::Launch(req) => {
                    assert!(req.live, "expected live for {argv:?}");
                    assert_eq!(
                        req.prompt.as_deref(),
                        Some("Refactor parser\nKeep zero deps.\n")
                    );
                }
                other => panic!("expected Launch for {argv:?}, got {other:?}"),
            }
        }

        // 3. Mutually exclusive with `-p` / `--prompt` / `--print=`
        for conflict in [
            vec!["yy", "-p", "hi", "-pp", &valid_path],
            vec!["yy", "-pp", &valid_path, "-p", "hi"],
            vec!["yy", "--prompt=hi", &eq_long],
            vec!["yy", &eq_short, "--prompt=hi"],
            vec!["yy", "--print=hi", "-pp", &valid_path],
            vec!["yy", "-pp", &valid_path, "--print=hi"],
        ] {
            let err = parse_args(&sv(&conflict)).unwrap_err();
            assert!(
                err.contains("cannot combine"),
                "expected mutual-exclusivity error for {conflict:?}, got: {err}"
            );
        }

        // 4. Error cases: missing, empty, non-UTF-8, oversized, control-char, flag-like, empty path
        for bad in [
            vec!["yy", "-pp"],
            vec!["yy", "--prompt-file"],
            vec!["yy", "-pp", ""],
            vec!["yy", "-pp", "   "],
            vec!["yy", "-pp="],
            vec!["yy", "--prompt-file="],
            vec!["yy", "-pp", "--live"],
            vec!["yy", "-pp", "bad\npath.txt"],
            vec!["yy", "-pp", "bad\0path.txt"],
            vec!["yy", "-pp", "bad\tpath.txt"],
            vec!["yy", "-pp", &missing_path],
            vec!["yy", "-pp", &empty_path],
            vec!["yy", "-pp", &bad_utf8_path],
            vec!["yy", "-pp", &huge_path],
        ] {
            assert!(
                parse_args(&sv(&bad)).is_err(),
                "expected error for {bad:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v033_no_hooks_and_no_hook_alias_parse_across_surfaces_and_verbs() {
        for argv in [
            &["yy", "--no-hooks"][..],
            &["yy", "--no-hook"][..],
            &["ypl", "--no-hooks", "fix tests"][..],
            &["ygg", "--no-hook"][..],
            &["ygl", "--no-hooks"][..],
            &["ycd", "--no-hook"][..],
            &["yy", "cc", "--no-hooks"][..],
            &["ypl", "fork", "@exp", "--no-hook"][..],
            &["yy", "@ref", "--no-hooks"][..],
        ] {
            match parse_args(&sv(argv)).unwrap() {
                CommandAction::Launch(req) => {
                    assert!(req.no_hooks, "expected no_hooks=true for {argv:?}");
                }
                other => panic!("expected Launch for {argv:?}, got {other:?}"),
            }
        }

        match parse_args(&sv(&["ypl", "hello"])).unwrap() {
            CommandAction::Launch(req) => assert!(!req.no_hooks),
            other => panic!("expected Launch, got {other:?}"),
        }
    }

    #[test]
    fn v033_pi_auth_routing_on_primary_and_unambiguous_ypl() {
        // Primary `yy` / `yylo`: `auth ...` and `pi auth ...` forward verbatim
        assert_eq!(
            parse_args(&sv(&["yy", "auth"])).unwrap(),
            CommandAction::PiAuth { args: vec![] }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "auth", "--help"])).unwrap(),
            CommandAction::PiAuth {
                args: sv(&["--help"]),
            }
        );
        assert_eq!(
            parse_args(&sv(&[
                "yy",
                "auth",
                "check",
                "--provider",
                "openai",
                "--json"
            ]))
            .unwrap(),
            CommandAction::PiAuth {
                args: sv(&["check", "--provider", "openai", "--json"]),
            }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "pi", "auth", "--help"])).unwrap(),
            CommandAction::PiAuth {
                args: sv(&["--help"]),
            }
        );
        assert_eq!(
            parse_args(&sv(&["yylo", "pi", "auth", "login", "--provider", "anthropic"])).unwrap(),
            CommandAction::PiAuth {
                args: sv(&["login", "--provider", "anthropic"]),
            }
        );

        // `ypl auth` and `ypl auth <subcmd> ...`
        assert_eq!(
            parse_args(&sv(&["ypl", "auth"])).unwrap(),
            CommandAction::PiAuth { args: vec![] }
        );
        for sub in [
            "login",
            "logout",
            "print-api-key",
            "print-bearer-token",
            "check",
            "-h",
            "--help",
        ] {
            assert_eq!(
                parse_args(&sv(&["ypl", "auth", sub, "--json"])).unwrap(),
                CommandAction::PiAuth {
                    args: sv(&[sub, "--json"]),
                },
                "ypl auth {sub} must route to PiAuth"
            );
        }

        // Natural prose on `ypl` MUST NOT be hijacked
        match parse_args(&sv(&["ypl", "auth", "is", "broken"])).unwrap() {
            CommandAction::Launch(req) => {
                assert_eq!(req.harness, Some(Harness::Pi));
                assert_eq!(req.prompt.as_deref(), Some("auth is broken"));
            }
            other => panic!("expected Launch for `ypl auth is broken`, got {other:?}"),
        }

        // Non-Pi shortcuts MUST NOT hijack `auth check`
        for (bin, expected_harness) in [
            ("ygg", Harness::Agy),
            ("ygl", Harness::Agy),
            ("ycd", Harness::Codex),
        ] {
            match parse_args(&sv(&[bin, "auth", "check"])).unwrap() {
                CommandAction::Launch(req) => {
                    assert_eq!(req.harness, Some(expected_harness));
                    assert_eq!(req.prompt.as_deref(), Some("auth check"));
                }
                other => panic!("expected Launch for `{bin} auth check`, got {other:?}"),
            }
        }
    }

    #[test]
    fn v040_git_superpowers_and_onboarding_cli_parsing() {
        // init modes & flags
        assert_eq!(
            parse_args(&sv(&["yy", "init", "--mode", "simple"])).unwrap(),
            CommandAction::Init {
                mode: Some(InitMode::Simple),
                git_hooks: false,
                force: false,
            }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "init", "--mode=controller", "--git-hooks", "--force"])).unwrap(),
            CommandAction::Init {
                mode: Some(InitMode::Advanced),
                git_hooks: true,
                force: true,
            }
        );
        assert!(parse_args(&sv(&["yy", "init", "--mode", "bogus"])).is_err());

        // doctor --deps
        assert_eq!(
            parse_args(&sv(&["yy", "doctor", "--deps"])).unwrap(),
            CommandAction::Doctor { deps_only: true }
        );

        // checkpoint / undo / diff
        assert_eq!(
            parse_args(&sv(&["yy", "checkpoint", "--label", "before refactor", "--json"])).unwrap(),
            CommandAction::Checkpoint {
                label: Some("before refactor".to_string()),
                json: true,
            }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "undo"])).unwrap(),
            CommandAction::Undo {
                list: false,
                apply: false,
                target_ref: None,
            }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "undo", "--list"])).unwrap(),
            CommandAction::Undo {
                list: true,
                apply: false,
                target_ref: None,
            }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "undo", "--apply", "--ref=1700000000"])).unwrap(),
            CommandAction::Undo {
                list: false,
                apply: true,
                target_ref: Some("1700000000".to_string()),
            }
        );
        assert!(parse_args(&sv(&["yy", "undo", "--dry-run", "--apply"])).is_err());
        assert_eq!(
            parse_args(&sv(&["yy", "diff", "--stat"])).unwrap(),
            CommandAction::Diff { stat: true }
        );

        // sync push / pull
        assert_eq!(
            parse_args(&sv(&["yy", "sync", "push", "@auth", "--push", "--remote", "upstream"])).unwrap(),
            CommandAction::Sync(SyncAction::Push {
                ref_name: "@auth".to_string(),
                push_remote: true,
                remote: "upstream".to_string(),
            })
        );
        assert_eq!(
            parse_args(&sv(&["yy", "sync", "pull", "@auth", "--fetch"])).unwrap(),
            CommandAction::Sync(SyncAction::Pull {
                ref_name: "@auth".to_string(),
                fetch_remote: true,
                remote: "origin".to_string(),
            })
        );
        assert!(parse_args(&sv(&["yy", "sync", "push"])).is_err());

        // hook install / pre-commit / pre-push (with git's trailing remote args)
        assert_eq!(
            parse_args(&sv(&["yy", "hook", "install", "--force"])).unwrap(),
            CommandAction::Hook(HookAction::Install { force: true })
        );
        assert_eq!(
            parse_args(&sv(&["yy", "hook", "pre-commit"])).unwrap(),
            CommandAction::Hook(HookAction::PreCommit)
        );
        assert_eq!(
            parse_args(&sv(&["yylo", "hook", "pre-push", "origin", "/tmp/bare.git"])).unwrap(),
            CommandAction::Hook(HookAction::PrePush {
                args: sv(&["origin", "/tmp/bare.git"]),
            })
        );

        // Prose sentences starting with sync / hook / undo / diff / checkpoint remain prompts!
        for prose in [
            &["yy", "sync", "the", "database"][..],
            &["yy", "hook", "up", "auth"][..],
            &["yy", "undo", "my", "last", "sentence"][..],
            &["yy", "diff", "these", "two", "files"][..],
            &["yy", "checkpoint", "the", "state"][..],
        ] {
            assert!(
                matches!(parse_args(&sv(prose)).unwrap(), CommandAction::Launch(_)),
                "expected prose Launch for {prose:?}"
            );
        }
    }

    #[test]
    fn v041_shortcut_and_primary_prose_safety_and_undo_flag_conflicts() {
        // Conflicting undo flags must error cleanly instead of silently ignoring flags
        assert!(parse_args(&sv(&["yy", "undo", "--list", "--apply"])).is_err());
        assert!(parse_args(&sv(&["yy", "undo", "--list", "--dry-run"])).is_err());
        assert!(parse_args(&sv(&["yy", "undo", "--list", "--ref", "12345"])).is_err());

        // Migrate help forms
        assert_eq!(
            parse_args(&sv(&["yy", "migrate", "--help"])).unwrap(),
            CommandAction::Help {
                topic: Some("migrate".to_string())
            }
        );
        assert_eq!(
            parse_args(&sv(&["yy", "migrate", "v2-to-v3", "--help"])).unwrap(),
            CommandAction::Help {
                topic: Some("migrate".to_string())
            }
        );

        // Shortcut surface (`ypl`) MUST NEVER be hijacked by any v0.4.0 subcommand word
        for (argv, expected_prompt) in [
            (&["ypl", "undo", "my", "bug"][..], "undo my bug"),
            (&["ypl", "sync", "the", "data"][..], "sync the data"),
            (&["ypl", "migrate", "the", "db"][..], "migrate the db"),
            (&["ypl", "hook", "this", "up"][..], "hook this up"),
            (&["ypl", "checkpoint", "this"][..], "checkpoint this"),
            (&["ypl", "diff", "these", "files"][..], "diff these files"),
            (&["ypl", "init", "the", "project"][..], "init the project"),
            (&["ypl", "doctor", "said", "what"][..], "doctor said what"),
        ] {
            match parse_args(&sv(argv)).unwrap() {
                CommandAction::Launch(req) => {
                    assert_eq!(req.harness, Some(Harness::Pi), "argv={argv:?}");
                    assert_eq!(req.prompt.as_deref(), Some(expected_prompt), "argv={argv:?}");
                }
                other => panic!("expected Launch for {argv:?}, got {other:?}"),
            }
        }

        // Primary surface (`yy`) multi-word prose MUST launch default harness with full prompt
        for (argv, expected_prompt) in [
            (&["yy", "undo", "my", "changes"][..], "undo my changes"),
            (&["yy", "migrate", "the", "database"][..], "migrate the database"),
            (&["yy", "sync", "my", "calendar"][..], "sync my calendar"),
            (&["yy", "hook", "up", "the", "router"][..], "hook up the router"),
            (&["yy", "diff", "these", "files"][..], "diff these files"),
            (&["yy", "checkpoint", "my", "thought"][..], "checkpoint my thought"),
            (&["yy", "init", "the", "project"][..], "init the project"),
            (&["yy", "doctor", "said", "what"][..], "doctor said what"),
        ] {
            match parse_args(&sv(argv)).unwrap() {
                CommandAction::Launch(req) => {
                    assert_eq!(req.harness, None, "argv={argv:?}");
                    assert_eq!(req.prompt.as_deref(), Some(expected_prompt), "argv={argv:?}");
                }
                other => panic!("expected Launch for {argv:?}, got {other:?}"),
            }
        }
    }
}
