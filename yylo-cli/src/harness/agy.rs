use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::harness::pi;
use crate::types::{Config, ExecSpec, LaunchRequest, ProjectContext};

/// Build a direct-execve `ExecSpec` for Antigravity (`agy` native CLI or Pi-UI `ygl` mode).
#[allow(clippy::too_many_arguments)]
pub fn build_exec_spec(
    req: &LaunchRequest,
    cfg: &Config,
    ctx: &ProjectContext,
    session_path: &str,
    resume_id: Option<&str>,
    continue_last: bool,
    model: Option<&str>,
    thinking: Option<&str>,
    prompt: Option<&str>,
    scope_path: &Path,
    ref_path: Option<&Path>,
) -> Result<ExecSpec, String> {
    if req.pi_ui {
        build_pi_ui_exec_spec(
            req,
            cfg,
            ctx,
            session_path,
            resume_id,
            model,
            thinking,
            prompt,
            scope_path,
            ref_path,
        )
    } else {
        build_direct_agy_exec_spec(
            req,
            ctx,
            resume_id,
            continue_last,
            model,
            thinking,
            prompt,
            scope_path,
            ref_path,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn build_direct_agy_exec_spec(
    req: &LaunchRequest,
    ctx: &ProjectContext,
    resume_id: Option<&str>,
    continue_last: bool,
    model: Option<&str>,
    thinking: Option<&str>,
    prompt: Option<&str>,
    scope_path: &Path,
    ref_path: Option<&Path>,
) -> Result<ExecSpec, String> {
    let program = env::var("YYLO_AGY_BIN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "agy".to_string());

    let mut args: Vec<String> = Vec::new();

    if let Some(m) = model
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        args.push("--model".to_string());
        args.push(m.to_string());
    }

    if let Some(t) = thinking.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--effort".to_string());
        args.push(t.to_string());
    }

    if let Some(id) = resume_id.map(str::trim).filter(|s| !s.is_empty()) {
        if id.starts_with('-') {
            args.push(format!("--conversation={id}"));
        } else {
            args.push("--conversation".to_string());
            args.push(id.to_string());
        }
    } else if continue_last {
        args.push("-c".to_string());
    }

    let has_double_dash = req.extra_args.iter().any(|a| a == "--");
    let non_empty_prompt = prompt.filter(|s| !s.is_empty());

    let push_agy_prompt = |args: &mut Vec<String>, live: bool, p: &str| {
        let flag = if live { "-i" } else { "-p" };
        // Real `agy 1.6.4` misparses separate flag-like prompt tokens (e.g. `agy -p "--help"`,
        // `agy -p "-h"`) as CLI flags; binding via `-p=<prompt>` / `-i=<prompt>` passes it safely.
        if p.starts_with('-') {
            args.push(format!("{flag}={p}"));
        } else {
            args.push(flag.to_string());
            args.push(p.to_string());
        }
    };

    if has_double_dash {
        if let Some(p) = non_empty_prompt {
            push_agy_prompt(&mut args, req.live, p);
        }
        args.extend(req.extra_args.iter().cloned());
    } else {
        args.extend(req.extra_args.iter().cloned());
        if let Some(p) = non_empty_prompt {
            push_agy_prompt(&mut args, req.live, p);
        }
    }

    let mut env_set = vec![(
        "YYLO_SCOPE_FILE".to_string(),
        scope_path.to_string_lossy().into_owned(),
    )];
    if let Some(rp) = ref_path {
        env_set.push((
            "YYLO_REF_FILE".to_string(),
            rp.to_string_lossy().into_owned(),
        ));
    }

    Ok(ExecSpec {
        program,
        args,
        env_set,
        env_remove: Vec::new(),
        cwd: ctx.cwd.clone(),
    })
}

#[allow(clippy::too_many_arguments)]
fn build_pi_ui_exec_spec(
    req: &LaunchRequest,
    cfg: &Config,
    ctx: &ProjectContext,
    session_path: &str,
    resume_id: Option<&str>,
    model: Option<&str>,
    thinking: Option<&str>,
    prompt: Option<&str>,
    scope_path: &Path,
    ref_path: Option<&Path>,
) -> Result<ExecSpec, String> {
    let ext_path = resolve_antigravity_extension()?;
    let (program, mut args, mut env_set) = pi::resolve_pi_binary();
    let mut env_remove: Vec<String> = Vec::new();

    args.extend([
        "--no-extensions".to_string(),
        "--no-skills".to_string(),
        "--no-prompt-templates".to_string(),
        "--no-tools".to_string(),
        "-e".to_string(),
        ext_path.to_string_lossy().into_owned(),
    ]);

    if !req.no_hooks {
        if let Some(sync_asset) = pi::resolve_pi_sync_asset() {
            args.push("-e".to_string());
            args.push(sync_asset.to_string_lossy().into_owned());
        }
    }

    args.extend([
        "--provider".to_string(),
        "yylo-antigravity".to_string(),
        "--model".to_string(),
        "auto".to_string(),
    ]);

    if !session_path.is_empty() {
        args.push("--session".to_string());
        args.push(session_path.to_string());
    }

    if let Some(t) = thinking.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--thinking".to_string());
        args.push(t.to_string());
    }

    let has_double_dash = req.extra_args.iter().any(|a| a == "--");
    let has_print_flag = req
        .extra_args
        .iter()
        .any(|a| a == "-p" || a == "--print");
    let non_empty_prompt = prompt.filter(|s| !s.is_empty());
    let emit_print_before_extra = !req.live
        && !has_print_flag
        && (has_double_dash || (non_empty_prompt.is_none() && !req.extra_args.is_empty()));
    if emit_print_before_extra {
        args.push("-p".to_string());
    }
    args.extend(req.extra_args.iter().cloned());

    if let Some(p) = non_empty_prompt {
        if !req.live && !has_print_flag && !emit_print_before_extra {
            args.push("-p".to_string());
        }
        let safe_prompt = if p.starts_with('@') {
            format!(" {p}")
        } else {
            p.to_string()
        };
        if safe_prompt.starts_with('-') && !has_double_dash {
            args.push("--".to_string());
        }
        args.push(safe_prompt);
    }

    if req.live {
        env_remove.push("YYLO_ANTIGRAVITY_AUTO_EXIT".to_string());
    } else {
        env_set.push(("YYLO_ANTIGRAVITY_AUTO_EXIT".to_string(), "1".to_string()));
    }

    env_set.push((
        "YYLO_SCOPE_FILE".to_string(),
        scope_path.to_string_lossy().into_owned(),
    ));
    if let Some(rp) = ref_path {
        env_set.push((
            "YYLO_REF_FILE".to_string(),
            rp.to_string_lossy().into_owned(),
        ));
    }
    if !req.no_hooks {
        env_set.push((
            "YYLO_MAX_TOOL_OUTPUT_BYTES".to_string(),
            cfg.safeguards.max_tool_output_bytes.to_string(),
        ));
        if !cfg.safeguards.deny_commands.is_empty() {
            env_set.push((
                "YYLO_DENY_COMMANDS".to_string(),
                cfg.safeguards.deny_commands.join("\n"),
            ));
        }
        if !cfg.safeguards.confirm_commands.is_empty() {
            env_set.push((
                "YYLO_CONFIRM_COMMANDS".to_string(),
                cfg.safeguards.confirm_commands.join("\n"),
            ));
        }
        if !cfg.safeguards.deny_paths.is_empty() {
            env_set.push((
                "YYLO_DENY_PATHS".to_string(),
                cfg.safeguards.deny_paths.join("\n"),
            ));
        }
    }
    if let Some(m) = model
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        env_set.push(("YYLO_ANTIGRAVITY_MODEL".to_string(), m.to_string()));
    }
    if let Some(id) = resume_id.map(str::trim).filter(|s| !s.is_empty()) {
        env_set.push(("YYLO_ANTIGRAVITY_SESSION".to_string(), id.to_string()));
    }

    Ok(ExecSpec {
        program,
        args,
        env_set,
        env_remove,
        cwd: ctx.cwd.clone(),
    })
}

/// Locate the `antigravity.js` Pi extension for `ygl` / `--pi-ui` mode.
pub fn resolve_antigravity_extension() -> Result<PathBuf, String> {
    let explicit = env::var("YYLO_ANTIGRAVITY_PI_EXTENSION").ok();
    let assets_dir = env::var_os("YYLO_ASSETS_DIR").map(PathBuf::from);
    let argv0_path = env::args_os().next().map(PathBuf::from);
    let exe_path = env::current_exe().ok();
    let home = env::var_os("HOME").map(PathBuf::from);
    let path_env = env::var("PATH").ok();

    resolve_antigravity_extension_with(
        explicit.as_deref(),
        assets_dir.as_deref(),
        argv0_path.as_deref(),
        exe_path.as_deref(),
        home.as_deref(),
        path_env.as_deref(),
    )
}

pub(crate) fn resolve_antigravity_extension_with(
    explicit: Option<&str>,
    assets_dir: Option<&Path>,
    argv0_path: Option<&Path>,
    exe_path: Option<&Path>,
    home: Option<&Path>,
    path_env: Option<&str>,
) -> Result<PathBuf, String> {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(raw);
        return Ok(fs::canonicalize(&p).unwrap_or(p));
    }

    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(dir) = assets_dir.filter(|p| !p.as_os_str().is_empty()) {
        candidates.push(dir.join("antigravity").join("antigravity.js"));
        candidates.push(dir.join("antigravity.js"));
        candidates.push(dir.join("pi").join("antigravity.js"));
    }

    // Check bundled `assets/antigravity/antigravity.js` adjacent to `argv[0]` (`bin/`),
    // `current_exe()`, and canonicalized `current_exe()` (resolves symlinks on macOS) FIRST.
    let mut base_dirs: Vec<PathBuf> = Vec::new();
    let canon_exe = exe_path.and_then(|p| fs::canonicalize(p).ok());
    for p in [argv0_path, exe_path, canon_exe.as_deref()]
        .into_iter()
        .flatten()
    {
        if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
            let pb = parent.to_path_buf();
            if !base_dirs.contains(&pb) {
                base_dirs.push(pb);
            }
        }
    }

    for base_dir in &base_dirs {
        candidates.push(
            base_dir
                .join("assets")
                .join("antigravity")
                .join("antigravity.js"),
        );
        candidates.push(
            base_dir
                .join("..")
                .join("assets")
                .join("antigravity")
                .join("antigravity.js"),
        );
        candidates.push(
            base_dir
                .join("..")
                .join("..")
                .join("assets")
                .join("antigravity")
                .join("antigravity.js"),
        );
        candidates.push(
            base_dir
                .join("..")
                .join("share")
                .join("yylo")
                .join("antigravity")
                .join("antigravity.js"),
        );
        candidates.push(base_dir.join("antigravity").join("antigravity.js"));
        candidates.push(base_dir.join("antigravity.js"));
        candidates.push(base_dir.join("assets").join("antigravity.js"));
        candidates.push(base_dir.join("..").join("assets").join("antigravity.js"));
        candidates.push(
            base_dir
                .join("..")
                .join("..")
                .join("assets")
                .join("antigravity.js"),
        );
        candidates.push(
            base_dir
                .join("..")
                .join("share")
                .join("yylo")
                .join("antigravity.js"),
        );
    }

    if let Some(h) = home {
        candidates.push(
            h.join(".local")
                .join("share")
                .join("yylo")
                .join("extensions")
                .join("pi")
                .join("antigravity.js"),
        );
    }

    // Fallback: inspect installed @yylo/cli package reachable via PATH (`ygl` or `yy`).
    if let Some(path_str) = path_env {
        for dir in env::split_paths(path_str) {
            for bin_name in ["ygl", "yy"] {
                let candidate_bin = dir.join(bin_name);
                if let Ok(resolved) = fs::canonicalize(&candidate_bin) {
                    // e.g. .../@yylo/cli/dist/bin/ygl.sh -> climb to dist/
                    if let Some(bin_dir) = resolved.parent() {
                        if let Some(dist_dir) = bin_dir.parent() {
                            candidates.push(
                                dist_dir
                                    .join("templates")
                                    .join("extensions")
                                    .join("pi")
                                    .join("antigravity.js"),
                            );
                        }
                    }
                }
            }
        }
    }

    for prefix in ["/opt/homebrew/lib/node_modules", "/usr/local/lib/node_modules"] {
        candidates.push(
            PathBuf::from(prefix)
                .join("@yylo")
                .join("cli")
                .join("dist")
                .join("templates")
                .join("extensions")
                .join("pi")
                .join("antigravity.js"),
        );
    }

    for candidate in candidates {
        if candidate.is_file() {
            return Ok(fs::canonicalize(&candidate).unwrap_or(candidate));
        }
    }

    Err(
        "could not locate antigravity.js Pi extension; set YYLO_ANTIGRAVITY_PI_EXTENSION"
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Harness, LaunchSurface};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("yylo_agy_test_{tag}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn base_ctx() -> ProjectContext {
        ProjectContext {
            cwd: PathBuf::from("/tmp/repo"),
            project_root: PathBuf::from("/tmp/repo"),
            git_common_dir: None,
            project_hash: "87654321".to_string(),
            state_dir: PathBuf::from("/tmp/state"),
        }
    }

    #[test]
    fn direct_agy_skips_auto_model_and_uses_conversation_or_dash_c() {
        let cfg = Config::default();
        let ctx = base_ctx();
        let req = LaunchRequest {
            surface: LaunchSurface::Ygg,
            harness: Some(Harness::Agy),
            live: false,
            pi_ui: false,
            no_hooks: false,
            continue_session: true,
            fork: false,
            ref_name: None,
            resume_id: None,
            model: Some("auto".to_string()),
            thinking: Some("high".to_string()),
            prompt: Some("summarize diff".to_string()),
            extra_args: vec!["--sandbox".to_string()],
        };

        // Case 1: continuing with no cached ID -> `-c`, skips `--model auto`
        let spec_c = build_exec_spec(
            &req,
            &cfg,
            &ctx,
            "",
            None,
            true,
            Some("auto"),
            Some("high"),
            Some("summarize diff"),
            Path::new("/tmp/scope.json"),
            None,
        )
        .unwrap();
        assert!(!spec_c.args.contains(&"--model".to_string()));
        assert!(spec_c.args.contains(&"-c".to_string()));
        assert!(spec_c.args.windows(2).any(|w| w == ["--effort", "high"]));
        assert!(spec_c
            .args
            .windows(2)
            .any(|w| w == ["-p", "summarize diff"]));
        assert!(spec_c.args.contains(&"--sandbox".to_string()));

        // Case 2: resuming known ID + concrete model
        let spec_id = build_exec_spec(
            &req,
            &cfg,
            &ctx,
            "",
            Some("conv-123"),
            false,
            Some("gemini-2.5-pro"),
            None,
            None,
            Path::new("/tmp/scope.json"),
            Some(Path::new("/tmp/ref.json")),
        )
        .unwrap();
        assert!(spec_id
            .args
            .windows(2)
            .any(|w| w == ["--model", "gemini-2.5-pro"]));
        assert!(spec_id
            .args
            .windows(2)
            .any(|w| w == ["--conversation", "conv-123"]));
        assert!(spec_id
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_REF_FILE" && v == "/tmp/ref.json"));
    }

    #[test]
    fn resolve_antigravity_extension_finds_bundled_assets_and_explicit_override() {
        let dir = unique_tmp_dir("ext");
        let bundled_dir = dir.join("assets").join("antigravity");
        let bin_dir = dir.join("bin");
        fs::create_dir_all(&bundled_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        let bundled_ext = bundled_dir.join("antigravity.js");
        fs::write(&bundled_ext, "export default function() {}").unwrap();
        let fake_argv0 = bin_dir.join("ygl");

        // Adjacent to bin/ (`../assets/antigravity/antigravity.js`) resolves first and is canonicalized
        let from_bin = resolve_antigravity_extension_with(
            None,
            None,
            Some(&fake_argv0),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(from_bin, fs::canonicalize(&bundled_ext).unwrap());
        assert!(!from_bin.to_string_lossy().contains(".."));

        // YYLO_ASSETS_DIR prefers `antigravity/antigravity.js`
        let from_assets = resolve_antigravity_extension_with(
            None,
            Some(&dir.join("assets")),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(from_assets, fs::canonicalize(&bundled_ext).unwrap());

        let from_explicit = resolve_antigravity_extension_with(
            Some("/custom/antigravity.js"),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(from_explicit, PathBuf::from("/custom/antigravity.js"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_ui_mode_passes_isolated_pi_flags_and_antigravity_env() {
        let _guard = crate::harness::tests::ENV_LOCK.lock().unwrap();
        let dir = unique_tmp_dir("piui");
        let ext = dir.join("antigravity.js");
        fs::write(&ext, "export default function() {}").unwrap();

        let sync_ext = dir.join("yylo-pi-sync.mjs");
        fs::write(&sync_ext, "export default function() {}").unwrap();

        // Use explicit env vars for deterministic extension & asset resolution
        let prev_ext = env::var_os("YYLO_ANTIGRAVITY_PI_EXTENSION");
        let prev_assets = env::var_os("YYLO_ASSETS_DIR");
        let prev_no_sync = env::var_os("YYLO_NO_PI_SYNC");
        env::set_var("YYLO_ANTIGRAVITY_PI_EXTENSION", &ext);
        env::set_var("YYLO_ASSETS_DIR", &dir);
        env::remove_var("YYLO_NO_PI_SYNC");

        let cfg = Config::default();
        let ctx = base_ctx();
        let live_req = LaunchRequest {
            surface: LaunchSurface::Ygl,
            harness: Some(Harness::Agy),
            live: true,
            pi_ui: true,
            no_hooks: false,
            continue_session: false,
            fork: false,
            ref_name: None,
            resume_id: None,
            model: Some("gemini-2.5-pro".to_string()),
            thinking: None,
            prompt: Some("-v hello".to_string()),
            extra_args: Vec::new(),
        };

        let spec_live = build_exec_spec(
            &live_req,
            &cfg,
            &ctx,
            "/tmp/state/sessions/ab/0195.jsonl",
            Some("agy-sess-9"),
            false,
            Some("gemini-2.5-pro"),
            None,
            Some("-v hello"),
            Path::new("/tmp/scope.json"),
            None,
        )
        .unwrap();

        let mut headless_req = live_req.clone();
        headless_req.live = false;
        let spec_headless = build_exec_spec(
            &headless_req,
            &cfg,
            &ctx,
            "/tmp/state/sessions/ab/0195.jsonl",
            None,
            false,
            Some("gemini-2.5-pro"),
            None,
            Some("summarize"),
            Path::new("/tmp/scope.json"),
            None,
        )
        .unwrap();

        let mut no_hooks_req = live_req.clone();
        no_hooks_req.no_hooks = true;
        let spec_no_hooks = build_exec_spec(
            &no_hooks_req,
            &cfg,
            &ctx,
            "/tmp/state/sessions/ab/0195.jsonl",
            None,
            false,
            Some("gemini-2.5-pro"),
            None,
            Some("summarize"),
            Path::new("/tmp/scope.json"),
            None,
        )
        .unwrap();

        match prev_ext {
            Some(v) => env::set_var("YYLO_ANTIGRAVITY_PI_EXTENSION", v),
            None => env::remove_var("YYLO_ANTIGRAVITY_PI_EXTENSION"),
        }
        match prev_assets {
            Some(v) => env::set_var("YYLO_ASSETS_DIR", v),
            None => env::remove_var("YYLO_ASSETS_DIR"),
        }
        match prev_no_sync {
            Some(v) => env::set_var("YYLO_NO_PI_SYNC", v),
            None => env::remove_var("YYLO_NO_PI_SYNC"),
        }
        let canon_ext = fs::canonicalize(&ext).unwrap();
        let canon_sync = fs::canonicalize(&sync_ext).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert!(spec_live.args.contains(&"--no-extensions".to_string()));
        assert!(spec_live.args.contains(&"--no-skills".to_string()));
        assert!(spec_live.args.contains(&"--no-prompt-templates".to_string()));
        assert!(spec_live.args.contains(&"--no-tools".to_string()));
        assert!(spec_live
            .args
            .windows(2)
            .any(|w| w == ["--provider", "yylo-antigravity"]));
        assert!(spec_live.args.windows(2).any(|w| w == ["--model", "auto"]));
        assert!(spec_live
            .args
            .windows(2)
            .any(|w| w == ["-e", canon_ext.to_str().unwrap()]));
        assert!(spec_live
            .args
            .windows(2)
            .any(|w| w == ["-e", canon_sync.to_str().unwrap()]));
        assert!(spec_live
            .args
            .windows(2)
            .any(|w| w == ["--", "-v hello"]));
        assert!(spec_live
            .env_remove
            .contains(&"YYLO_ANTIGRAVITY_AUTO_EXIT".to_string()));
        assert!(!spec_live
            .env_set
            .iter()
            .any(|(k, _)| k == "YYLO_ANTIGRAVITY_AUTO_EXIT"));
        assert!(spec_live
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_ANTIGRAVITY_MODEL" && v == "gemini-2.5-pro"));
        assert!(spec_live
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_ANTIGRAVITY_SESSION" && v == "agy-sess-9"));
        assert!(spec_live
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_SCOPE_FILE" && v == "/tmp/scope.json"));
        assert!(spec_live
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_CONFIRM_COMMANDS" && v == "git push\ngit reset --hard"));

        // Headless mode sets YYLO_ANTIGRAVITY_AUTO_EXIT=1 and omits YYLO_ANTIGRAVITY_SESSION when resume_id is None
        assert!(spec_headless
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_ANTIGRAVITY_AUTO_EXIT" && v == "1"));
        assert!(!spec_headless
            .env_set
            .iter()
            .any(|(k, _)| k == "YYLO_ANTIGRAVITY_SESSION"));

        // no_hooks=true keeps antigravity.js extension, omits yylo-pi-sync.mjs and safeguard envs
        assert!(spec_no_hooks
            .args
            .windows(2)
            .any(|w| w == ["-e", canon_ext.to_str().unwrap()]));
        assert!(
            !spec_no_hooks
                .args
                .iter()
                .any(|a| a.contains("yylo-pi-sync.mjs")),
            "yylo-pi-sync.mjs must be omitted when no_hooks=true: {:?}",
            spec_no_hooks.args
        );
        for key in [
            "YYLO_MAX_TOOL_OUTPUT_BYTES",
            "YYLO_DENY_COMMANDS",
            "YYLO_CONFIRM_COMMANDS",
            "YYLO_DENY_PATHS",
        ] {
            assert!(
                !spec_no_hooks.env_set.iter().any(|(k, _)| k == key),
                "{key} must NOT be injected in ygl when no_hooks=true"
            );
        }
    }

    #[test]
    fn round2_direct_agy_binds_leading_dash_prompts_and_ids_with_equals() {
        let cfg = Config::default();
        let ctx = base_ctx();
        let req_headless = LaunchRequest {
            surface: LaunchSurface::Ygg,
            harness: Some(Harness::Agy),
            live: false,
            pi_ui: false,
            no_hooks: false,
            continue_session: false,
            fork: false,
            ref_name: None,
            resume_id: None,
            model: None,
            thinking: None,
            prompt: Some("--help".to_string()),
            extra_args: Vec::new(),
        };
        let spec_p = build_exec_spec(
            &req_headless,
            &cfg,
            &ctx,
            "",
            Some("-conv-1"),
            false,
            None,
            None,
            Some("--help"),
            Path::new("/tmp/scope"),
            None,
        )
        .unwrap();
        assert!(
            spec_p.args.contains(&"-p=--help".to_string()),
            "leading-dash prompt must bind with '=': {:?}",
            spec_p.args
        );
        assert!(
            spec_p.args.contains(&"--conversation=-conv-1".to_string()),
            "leading-dash conversation id must bind with '=': {:?}",
            spec_p.args
        );

        let mut req_live = req_headless;
        req_live.live = true;
        let spec_i = build_exec_spec(
            &req_live,
            &cfg,
            &ctx,
            "",
            None,
            false,
            None,
            None,
            Some("-h explain"),
            Path::new("/tmp/scope"),
            None,
        )
        .unwrap();
        assert!(
            spec_i.args.contains(&"-i=-h explain".to_string()),
            "leading-dash interactive prompt must bind with '=': {:?}",
            spec_i.args
        );
    }
}
