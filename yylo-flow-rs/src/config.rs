//! Configuration loading and zero-dependency TOML parsing for `.yylo/flow.toml`.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::git;
use crate::json;
use crate::types::{CheckSpec, FlowConfig, HydrateSpec, RepoContext};

const DEFAULT_TIMEOUT_SECS: u64 = 300;

pub fn default_state_root() -> PathBuf {
    if let Some(dir) = env_non_empty("YYLO_STATE_DIR") {
        return expand_tilde(&dir);
    }
    if let Some(xdg) = env_non_empty("XDG_STATE_HOME") {
        return expand_tilde(&xdg).join("yylo");
    }
    if let Some(home) = env_non_empty("HOME").or_else(|| env_non_empty("USERPROFILE")) {
        return PathBuf::from(home).join(".local").join("state").join("yylo");
    }
    let suffix = env_non_empty("USER")
        .or_else(|| env_non_empty("USERNAME"))
        .filter(|u| {
            !u.is_empty()
                && u.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        })
        .unwrap_or_else(|| std::process::id().to_string());
    env::temp_dir().join(format!("yylo-state-{suffix}"))
}

pub fn load_config(ctx: &RepoContext) -> Result<FlowConfig, String> {
    let state_root = default_state_root();
    let mut cfg = FlowConfig {
        target: String::new(),
        // Base root without project_hash; `merge::project_worktree_dir` nests `<project_hash>` once.
        worktree_root: state_root.join("task-worktrees"),
        cache_root: state_root.join("cache").join(&ctx.project_hash),
        branch_prefix: "task/".to_string(),
        auto_clean: false,
        enable_rerere: true,
        hydrates: Vec::new(),
        checks: Vec::new(),
    };

    let main_repo_root = ctx.git_common_dir.parent();
    let flow_toml_candidates: Vec<PathBuf> = {
        let mut v = vec![ctx.repo_root.join(".yylo").join("flow.toml")];
        if let Some(main_root) = main_repo_root {
            if !git::same_path(main_root, &ctx.repo_root) {
                v.push(main_root.join(".yylo").join("flow.toml"));
            }
        }
        v
    };
    if let Some(flow_toml) = flow_toml_candidates.into_iter().find(|p| p.is_file()) {
        let src = fs::read_to_string(&flow_toml)
            .map_err(|e| format!("failed to read {}: {e}", flow_toml.display()))?;
        parse_flow_toml(&src, &mut cfg)?;
    }

    // Fall back to `.juno_task/config/task-workspace.json` whenever `target` was not set in flow.toml.
    if cfg.target.trim().is_empty() {
        let mut legacy_candidates = vec![ctx
            .repo_root
            .join(".juno_task")
            .join("config")
            .join("task-workspace.json")];
        if let Some(main_root) = main_repo_root {
            if !git::same_path(main_root, &ctx.repo_root) {
                legacy_candidates.push(
                    main_root
                        .join(".juno_task")
                        .join("config")
                        .join("task-workspace.json"),
                );
            }
        }
        if let Some(legacy_ws) = legacy_candidates.into_iter().find(|p| p.is_file()) {
            if let Ok(raw) = fs::read_to_string(&legacy_ws) {
                if let Some(target_ref) = json::extract_string_field(&raw, "target_ref") {
                    if !target_ref.trim().is_empty() {
                        cfg.target = target_ref;
                    }
                }
            }
        }
    }

    cfg.worktree_root = expand_tilde_path(&cfg.worktree_root);
    cfg.cache_root = expand_tilde_path(&cfg.cache_root);

    if cfg.target.trim().is_empty() {
        cfg.target = git::detect_default_target(&ctx.git_common_dir);
    } else {
        cfg.target = git::normalize_target_ref(&cfg.target)?;
    }

    if cfg.branch_prefix.is_empty() {
        cfg.branch_prefix = "task/".to_string();
    }
    git::validate_branch_prefix(&cfg.branch_prefix)?;

    Ok(cfg)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Root,
    Hydrate(usize),
    Check(usize),
}

pub fn parse_flow_toml(src: &str, base: &mut FlowConfig) -> Result<(), String> {
    // Parse transactionally into a working copy so errors never leave `base` partially mutated.
    let mut next = base.clone();
    let lines: Vec<&str> = src.lines().collect();
    let mut idx = 0usize;
    let mut section = Section::Root;

    while idx < lines.len() {
        let line_no = idx + 1;
        let stripped = strip_toml_comment(lines[idx]).trim();
        idx += 1;

        if stripped.is_empty() {
            continue;
        }

        if stripped.starts_with("[[") && stripped.ends_with("]]") {
            let name = stripped[2..stripped.len() - 2].trim();
            match name {
                "hydrate" => {
                    next.hydrates.push(HydrateSpec {
                        cwd: ".".to_string(),
                        lockfile: String::new(),
                        dir: String::new(),
                        install: Vec::new(),
                        toolchain: Vec::new(),
                    });
                    section = Section::Hydrate(next.hydrates.len() - 1);
                }
                "check" => {
                    next.checks.push(CheckSpec {
                        id: String::new(),
                        cwd: ".".to_string(),
                        argv: Vec::new(),
                        input_paths: Vec::new(),
                        toolchain: Vec::new(),
                        timeout_secs: DEFAULT_TIMEOUT_SECS,
                    });
                    section = Section::Check(next.checks.len() - 1);
                }
                other => {
                    return Err(format!(
                        "flow.toml line {line_no}: unknown array table [[{other}]]"
                    ));
                }
            }
            continue;
        }

        if stripped.starts_with('[') && stripped.ends_with(']') {
            let name = stripped[1..stripped.len() - 1].trim();
            return Err(format!(
                "flow.toml line {line_no}: unknown section [{name}]"
            ));
        }

        let (raw_key, raw_val_first) = stripped
            .split_once('=')
            .ok_or_else(|| format!("flow.toml line {line_no}: expected 'key = value'"))?;
        let key = raw_key.trim();
        if key.is_empty() {
            return Err(format!("flow.toml line {line_no}: empty key"));
        }

        // Accumulate multi-line array values if brackets are still open.
        let mut val_buf = raw_val_first.trim().to_string();
        if val_buf.starts_with('[') {
            while !is_array_closed(&val_buf) {
                if idx >= lines.len() {
                    return Err(format!(
                        "flow.toml line {line_no}: unterminated array for key '{key}'"
                    ));
                }
                let next_part = strip_toml_comment(lines[idx]).trim();
                idx += 1;
                if !next_part.is_empty() {
                    val_buf.push(' ');
                    val_buf.push_str(next_part);
                }
            }
        }
        let val = val_buf.trim();

        match section {
            Section::Root => match key {
                "target" => next.target = parse_toml_string(val, line_no)?,
                "worktree_root" => {
                    let s = parse_toml_string(val, line_no)?;
                    if s.trim().is_empty() {
                        return Err(format!(
                            "flow.toml line {line_no}: worktree_root must not be empty"
                        ));
                    }
                    next.worktree_root = expand_tilde(&s);
                }
                "cache_root" => {
                    let s = parse_toml_string(val, line_no)?;
                    if s.trim().is_empty() {
                        return Err(format!(
                            "flow.toml line {line_no}: cache_root must not be empty"
                        ));
                    }
                    next.cache_root = expand_tilde(&s);
                }
                "branch_prefix" => {
                    let s = parse_toml_string(val, line_no)?;
                    git::validate_branch_prefix(&s)
                        .map_err(|e| format!("flow.toml line {line_no}: {e}"))?;
                    next.branch_prefix = s;
                }
                "auto_clean" => next.auto_clean = parse_toml_bool(val, line_no)?,
                "enable_rerere" => next.enable_rerere = parse_toml_bool(val, line_no)?,
                _ => {
                    // Validate syntactic value but allow forward-compatible keys.
                    validate_unknown_value(val, line_no)?;
                }
            },
            Section::Hydrate(i) => {
                let spec = &mut next.hydrates[i];
                match key {
                    "cwd" => spec.cwd = parse_toml_string(val, line_no)?,
                    "lockfile" => spec.lockfile = parse_toml_string(val, line_no)?,
                    "dir" => spec.dir = parse_toml_string(val, line_no)?,
                    "install" => spec.install = parse_toml_string_array(val, line_no)?,
                    "toolchain" => spec.toolchain = parse_toml_string_array(val, line_no)?,
                    _ => validate_unknown_value(val, line_no)?,
                }
            }
            Section::Check(i) => {
                let spec = &mut next.checks[i];
                match key {
                    "id" => spec.id = parse_toml_string(val, line_no)?,
                    "cwd" => spec.cwd = parse_toml_string(val, line_no)?,
                    "argv" => spec.argv = parse_toml_string_array(val, line_no)?,
                    "input_paths" => spec.input_paths = parse_toml_string_array(val, line_no)?,
                    "toolchain" => spec.toolchain = parse_toml_string_array(val, line_no)?,
                    "timeout_secs" => {
                        let t = parse_toml_u64(val, line_no)?;
                        if t == 0 {
                            return Err(format!(
                                "flow.toml line {line_no}: timeout_secs must be >= 1"
                            ));
                        }
                        spec.timeout_secs = t;
                    }
                    _ => validate_unknown_value(val, line_no)?,
                }
            }
        }
    }

    validate_parsed_config(&next)?;
    *base = next;
    Ok(())
}

fn validate_parsed_config(cfg: &FlowConfig) -> Result<(), String> {
    if !cfg.branch_prefix.is_empty() {
        git::validate_branch_prefix(&cfg.branch_prefix)?;
    }

    for (idx, h) in cfg.hydrates.iter().enumerate() {
        if h.dir.trim().is_empty() {
            return Err(format!("flow.toml: [[hydrate]] #{idx} missing non-empty 'dir'"));
        }
        if h.lockfile.trim().is_empty() {
            return Err(format!(
                "flow.toml: [[hydrate]] #{idx} missing non-empty 'lockfile'"
            ));
        }
        if h.install.is_empty() || h.install[0].trim().is_empty() {
            return Err(format!(
                "flow.toml: [[hydrate]] #{idx} missing non-empty 'install' command"
            ));
        }
    }

    let mut seen_check_ids = BTreeSet::new();
    for (idx, c) in cfg.checks.iter().enumerate() {
        if c.id.trim().is_empty()
            || c.id
                .bytes()
                .any(|b| b == 0 || b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
        {
            return Err(format!(
                "flow.toml: [[check]] #{idx} has invalid or empty 'id'"
            ));
        }
        if !seen_check_ids.insert(c.id.as_str()) {
            return Err(format!("flow.toml: duplicate [[check]] id {:?}", c.id));
        }
        if c.argv.is_empty() || c.argv[0].trim().is_empty() {
            return Err(format!(
                "flow.toml: [[check]] '{}' missing non-empty 'argv'",
                c.id
            ));
        }
        if c.timeout_secs == 0 {
            return Err(format!(
                "flow.toml: [[check]] '{}' timeout_secs must be >= 1",
                c.id
            ));
        }
    }

    Ok(())
}

fn env_non_empty(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = env_non_empty("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = env_non_empty("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn expand_tilde_path(path: &Path) -> PathBuf {
    match path.to_str() {
        Some(s) => expand_tilde(s),
        None => path.to_path_buf(),
    }
}

pub(crate) fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' => return &line[..i],
                _ => {}
            }
        }
    }
    line
}

pub(crate) fn is_array_closed(s: &str) -> bool {
    let mut depth = 0i32;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for b in s.bytes() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth <= 0 {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

pub(crate) fn parse_toml_string(val: &str, line_no: usize) -> Result<String, String> {
    let (parsed, rest) = consume_toml_string(val, line_no)?;
    if !rest.trim().is_empty() {
        return Err(format!(
            "flow.toml line {line_no}: unexpected trailing tokens after string: {rest:?}"
        ));
    }
    Ok(parsed)
}

fn consume_toml_string(s: &str, line_no: usize) -> Result<(String, &str), String> {
    let s = s.trim_start();
    if let Some(body) = s.strip_prefix('\'') {
        let end = body
            .find('\'')
            .ok_or_else(|| format!("flow.toml line {line_no}: unterminated literal string"))?;
        return Ok((body[..end].to_string(), &body[end + 1..]));
    }
    if let Some(body) = s.strip_prefix('"') {
        let bytes = body.as_bytes();
        let mut i = 0;
        let mut out = String::new();
        while i < bytes.len() {
            match bytes[i] {
                b'"' => return Ok((out, &body[i + 1..])),
                b'\\' => {
                    i += 1;
                    if i >= bytes.len() {
                        return Err(format!(
                            "flow.toml line {line_no}: unterminated escape sequence"
                        ));
                    }
                    match bytes[i] {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\x08'),
                        b'f' => out.push('\x0c'),
                        _ => {
                            let bad = body[i..].chars().next().unwrap_or('?');
                            return Err(format!(
                                "flow.toml line {line_no}: unsupported escape '\\{bad}'"
                            ));
                        }
                    }
                    i += 1;
                }
                _ => {
                    let ch = body[i..]
                        .chars()
                        .next()
                        .ok_or_else(|| format!("flow.toml line {line_no}: invalid utf-8"))?;
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
        }
        return Err(format!(
            "flow.toml line {line_no}: unterminated basic string"
        ));
    }
    Err(format!(
        "flow.toml line {line_no}: expected quoted string, found {s:?}"
    ))
}

pub(crate) fn parse_toml_string_array(val: &str, line_no: usize) -> Result<Vec<String>, String> {
    let inner = val
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| format!("flow.toml line {line_no}: expected array [...]"))?;

    let mut out = Vec::new();
    let mut rest = inner.trim();
    while !rest.is_empty() {
        let (item, after) = consume_toml_string(rest, line_no)?;
        out.push(item);
        rest = after.trim_start();
        if rest.is_empty() {
            break;
        }
        if let Some(after_comma) = rest.strip_prefix(',') {
            rest = after_comma.trim_start();
        } else {
            return Err(format!(
                "flow.toml line {line_no}: expected ',' between array items near {rest:?}"
            ));
        }
    }
    Ok(out)
}

pub(crate) fn parse_toml_bool(val: &str, line_no: usize) -> Result<bool, String> {
    match val {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!(
            "flow.toml line {line_no}: expected boolean 'true' or 'false', found {val:?}"
        )),
    }
}

pub(crate) fn parse_toml_u64(val: &str, line_no: usize) -> Result<u64, String> {
    let cleaned = val.replace('_', "");
    cleaned.parse::<u64>().map_err(|_| {
        format!("flow.toml line {line_no}: expected unsigned integer, found {val:?}")
    })
}

fn validate_unknown_value(val: &str, line_no: usize) -> Result<(), String> {
    if val.is_empty() {
        return Err(format!("flow.toml line {line_no}: missing value"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn empty_config() -> FlowConfig {
        FlowConfig {
            target: String::new(),
            worktree_root: PathBuf::from("/tmp/wt"),
            cache_root: PathBuf::from("/tmp/cache"),
            branch_prefix: "task/".to_string(),
            auto_clean: false,
            enable_rerere: true,
            hydrates: Vec::new(),
            checks: Vec::new(),
        }
    }

    #[test]
    fn parse_full_flow_toml_including_multiline_arrays_and_comments() {
        let toml = r#"
# Top-level settings
target = "main" # inline comment
worktree_root = "~/my-worktrees"
cache_root = '~/my-cache'
branch_prefix = "feat/"
auto_clean = true

[[hydrate]]
cwd = "web"
lockfile = "pnpm-lock.yaml"
dir = "node_modules"
install = [
    "pnpm",
    "install", # trailing comment
    "--frozen-lockfile",
]
toolchain = ["node --version", "pnpm --version"]

[[check]]
id = "rust-test"
cwd = "."
argv = ["cargo", "test", "--quiet"]
input_paths = ["Cargo.toml", "src"]
toolchain = ["rustc --version"]
timeout_secs = 1_200
"#;
        let mut cfg = empty_config();
        parse_flow_toml(toml, &mut cfg).unwrap();

        assert_eq!(cfg.target, "main");
        assert_eq!(cfg.branch_prefix, "feat/");
        assert!(cfg.auto_clean);
        if let Ok(home) = env::var("HOME") {
            assert_eq!(cfg.worktree_root, PathBuf::from(&home).join("my-worktrees"));
            assert_eq!(cfg.cache_root, PathBuf::from(&home).join("my-cache"));
        }

        assert_eq!(cfg.hydrates.len(), 1);
        assert_eq!(cfg.hydrates[0].cwd, "web");
        assert_eq!(cfg.hydrates[0].lockfile, "pnpm-lock.yaml");
        assert_eq!(cfg.hydrates[0].dir, "node_modules");
        assert_eq!(
            cfg.hydrates[0].install,
            vec!["pnpm", "install", "--frozen-lockfile"]
        );
        assert_eq!(
            cfg.hydrates[0].toolchain,
            vec!["node --version", "pnpm --version"]
        );

        assert_eq!(cfg.checks.len(), 1);
        assert_eq!(cfg.checks[0].id, "rust-test");
        assert_eq!(cfg.checks[0].argv, vec!["cargo", "test", "--quiet"]);
        assert_eq!(cfg.checks[0].input_paths, vec!["Cargo.toml", "src"]);
        assert_eq!(cfg.checks[0].timeout_secs, 1200);
    }

    #[test]
    fn parse_flow_toml_rejects_malformed_input_and_is_transactional() {
        let mut cfg = empty_config();
        let snapshot = cfg.clone();
        assert!(parse_flow_toml("auto_clean = maybe", &mut cfg).is_err());
        assert!(parse_flow_toml("[[unknown]]\na = \"b\"", &mut cfg).is_err());
        assert!(parse_flow_toml("target = \"unterminated", &mut cfg).is_err());
        assert!(parse_flow_toml("[[check]]\nid = \"c\"\nargv = [\"true\"]\ntimeout_secs = -5", &mut cfg).is_err());
        assert!(parse_flow_toml("[[check]]\nid = \"c\"\nargv = [\"a\" \"b\"]", &mut cfg).is_err());
        assert!(parse_flow_toml("[[check]]\nid = \"c\"\nargv = [\"true\"]\ntimeout_secs = 0", &mut cfg).is_err());
        assert!(parse_flow_toml("[[check]]\nid = \"\"\nargv = [\"true\"]", &mut cfg).is_err());
        assert!(parse_flow_toml("[[check]]\nid = \"c\"\nargv = []", &mut cfg).is_err());
        assert!(parse_flow_toml("[[hydrate]]\ndir = \"\"\nlockfile = \"a\"\ninstall = [\"true\"]", &mut cfg).is_err());
        assert!(parse_flow_toml("branch_prefix = \"-bad/\"", &mut cfg).is_err());
        // Transactional: failed parse with valid earlier lines must NOT mutate `cfg`.
        assert!(parse_flow_toml("auto_clean = true\n[[check]]\nid = \"bad\"\nargv = []", &mut cfg).is_err());
        assert_eq!(cfg, snapshot);
    }

    #[test]
    fn load_config_falls_back_to_task_workspace_json_and_auto_detects() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "yylo-flow-cfg-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        assert!(git::git_workdir_cmd(&dir)
            .args(["init", "-b", "trunk"])
            .status()
            .unwrap()
            .success());
        fs::write(dir.join("README.md"), "hi\n").unwrap();
        assert!(git::git_workdir_cmd(&dir)
            .args(["add", "."])
            .status()
            .unwrap()
            .success());
        assert!(git::git_workdir_cmd(&dir)
            .args(["commit", "-m", "init"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success());

        let ctx = git::discover_repo(&dir).unwrap();
        // Auto-detects trunk from HEAD when no config exists AND does NOT double-nest project_hash!
        let auto_cfg = load_config(&ctx).unwrap();
        assert_eq!(auto_cfg.target, "refs/heads/trunk");
        let wt_path = crate::merge::task_worktree_path(&ctx, &auto_cfg, "T-1");
        let wt_str = wt_path.to_string_lossy();
        let doubled = format!("{}/{}", ctx.project_hash, ctx.project_hash);
        assert!(
            !wt_str.contains(&doubled),
            "worktree path must not double-nest project_hash: {wt_str}"
        );

        // Fallback to .juno_task/config/task-workspace.json
        let juno_cfg = dir.join(".juno_task").join("config");
        fs::create_dir_all(&juno_cfg).unwrap();
        fs::write(
            juno_cfg.join("task-workspace.json"),
            r#"{"target_ref":"release/2.0"}"#,
        )
        .unwrap();
        let legacy_cfg = load_config(&ctx).unwrap();
        assert_eq!(legacy_cfg.target, "refs/heads/release/2.0");

        // .yylo/flow.toml without `target` still falls back to legacy task-workspace.json!
        let yylo_dir = dir.join(".yylo");
        fs::create_dir_all(&yylo_dir).unwrap();
        fs::write(yylo_dir.join("flow.toml"), "auto_clean = true\n").unwrap();
        let partial_cfg = load_config(&ctx).unwrap();
        assert_eq!(partial_cfg.target, "refs/heads/release/2.0");
        assert!(partial_cfg.auto_clean);

        // .yylo/flow.toml with `target` takes precedence over legacy fallback
        fs::write(yylo_dir.join("flow.toml"), "target = \"main\"\nauto_clean = true\n").unwrap();
        let toml_cfg = load_config(&ctx).unwrap();
        assert_eq!(toml_cfg.target, "refs/heads/main");
        assert!(toml_cfg.auto_clean);

        let _ = fs::remove_dir_all(&dir);
    }
}
