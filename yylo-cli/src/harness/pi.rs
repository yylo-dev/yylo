use std::env;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::scope::create_private_dir_all;
use crate::types::{Config, ExecSpec, LaunchRequest, ProjectContext};

static FORK_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Resolve the Pi executable with negative-overhead managed-install bypass.
///
/// Order of resolution:
/// 1. `YYLO_PI_BIN` env override (if non-empty).
/// 2. Managed Pi install at `$HOME/.pi/agent/install/current-version` -> invoke `node <cli.js>`
///    directly, bypassing the `/bin/sh` wrapper script and extra `readlink` forks.
/// 3. Fallback to `("pi", vec![], vec![])`.
pub fn resolve_pi_binary() -> (String, Vec<String>, Vec<(String, String)>) {
    let pi_bin_override = env::var("YYLO_PI_BIN").ok();
    let home = env::var_os("HOME").map(PathBuf::from);
    let xdg_data_home = env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    let current_path = env::var("PATH").ok();

    resolve_pi_binary_with_env(
        pi_bin_override.as_deref(),
        home.as_deref(),
        xdg_data_home.as_deref(),
        current_path.as_deref(),
    )
}

pub(crate) fn resolve_pi_binary_with_env(
    pi_bin_override: Option<&str>,
    home: Option<&Path>,
    xdg_data_home: Option<&Path>,
    current_path: Option<&str>,
) -> (String, Vec<String>, Vec<(String, String)>) {
    if let Some(bin) = pi_bin_override.map(str::trim).filter(|s| !s.is_empty()) {
        return (bin.to_string(), Vec::new(), Vec::new());
    }

    let Some(home_dir) = home else {
        return ("pi".to_string(), Vec::new(), Vec::new());
    };

    let install_root = home_dir.join(".pi").join("agent").join("install");
    let current_version_file = install_root.join("current-version");

    // 1 syscall read of current-version.
    let Ok(raw_ver) = fs::read_to_string(&current_version_file) else {
        return ("pi".to_string(), Vec::new(), Vec::new());
    };
    let ver = raw_ver.trim();
    if !is_valid_managed_version(ver) {
        return ("pi".to_string(), Vec::new(), Vec::new());
    }

    let release_dir = install_root.join("releases").join(ver);
    let bundle_cli = release_dir
        .join("node_modules")
        .join("@earendil-works")
        .join("pi-coding-agent")
        .join("dist")
        .join("bundle")
        .join("cli.js");

    let cli_js = if bundle_cli.is_file() {
        bundle_cli
    } else {
        let bin_pi = release_dir.join("node_modules").join(".bin").join("pi");
        match fs::canonicalize(&bin_pi) {
            Ok(resolved) if resolved.is_file() => resolved,
            _ => return ("pi".to_string(), Vec::new(), Vec::new()),
        }
    };

    let data_dir = xdg_data_home
        .filter(|p| !p.as_os_str().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".local").join("share"));

    let pi_node_bin_dir = data_dir.join("pi-node").join("current").join("bin");
    let pi_node_exe = pi_node_bin_dir.join("node");

    let mut extra_env = vec![(
        "PI_MANAGED_INSTALL_ROOT".to_string(),
        install_root.to_string_lossy().into_owned(),
    )];

    let program = if is_executable_file(&pi_node_exe) {
        let dir_str = pi_node_bin_dir.to_string_lossy().into_owned();
        let new_path = match current_path {
            Some(existing) if !existing.is_empty() => {
                if existing.split(':').next() == Some(dir_str.as_str()) {
                    existing.to_string()
                } else {
                    format!("{dir_str}:{existing}")
                }
            }
            _ => dir_str,
        };
        extra_env.push(("PATH".to_string(), new_path));
        pi_node_exe.to_string_lossy().into_owned()
    } else {
        "node".to_string()
    };

    (
        program,
        vec![cli_js.to_string_lossy().into_owned()],
        extra_env,
    )
}

pub(crate) fn is_valid_managed_version(ver: &str) -> bool {
    if ver.is_empty() || ver == "." || ver == ".." {
        return false;
    }
    ver.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-')
    })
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

/// Locate the companion `yylo-pi-sync.mjs` asset unless disabled via `YYLO_NO_PI_SYNC=1`.
pub(crate) fn resolve_pi_sync_asset() -> Option<PathBuf> {
    if env::var("YYLO_NO_PI_SYNC").as_deref() == Ok("1") {
        return None;
    }
    let assets_dir = env::var_os("YYLO_ASSETS_DIR").map(PathBuf::from);
    let exe_path = env::current_exe().ok();
    resolve_pi_sync_asset_with(assets_dir.as_deref(), exe_path.as_deref())
}

pub(crate) fn resolve_pi_sync_asset_with(
    assets_dir: Option<&Path>,
    exe_path: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = assets_dir.filter(|p| !p.as_os_str().is_empty()) {
        let candidate = dir.join("yylo-pi-sync.mjs");
        if candidate.is_file() {
            return Some(fs::canonicalize(&candidate).unwrap_or(candidate));
        }
    }

    if let Some(exe) = exe_path {
        let mut base_dirs: Vec<PathBuf> = Vec::new();
        let canon_exe = fs::canonicalize(exe).ok();
        for p in [Some(exe), canon_exe.as_deref()].into_iter().flatten() {
            if let Some(exe_dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
                let pb = exe_dir.to_path_buf();
                if !base_dirs.contains(&pb) {
                    base_dirs.push(pb);
                }
            }
        }
        for exe_dir in base_dirs {
            let candidates = [
                exe_dir.join("yylo-pi-sync.mjs"),
                exe_dir.join("assets").join("yylo-pi-sync.mjs"),
                exe_dir.join("..").join("assets").join("yylo-pi-sync.mjs"),
                exe_dir
                    .join("..")
                    .join("share")
                    .join("yylo")
                    .join("yylo-pi-sync.mjs"),
                exe_dir
                    .join("..")
                    .join("..")
                    .join("assets")
                    .join("yylo-pi-sync.mjs"),
            ];
            for candidate in candidates {
                if candidate.is_file() {
                    return Some(fs::canonicalize(&candidate).unwrap_or(candidate));
                }
            }
        }
    }

    None
}

/// Build an O(1) direct-execve `ExecSpec` for Pi.
#[allow(clippy::too_many_arguments)]
pub fn build_exec_spec(
    req: &LaunchRequest,
    cfg: &Config,
    ctx: &ProjectContext,
    session_path: &str,
    model: Option<&str>,
    thinking: Option<&str>,
    prompt: Option<&str>,
    scope_path: &Path,
    ref_path: Option<&Path>,
) -> Result<ExecSpec, String> {
    let (program, mut args, mut env_set) = resolve_pi_binary();

    if !session_path.is_empty() {
        args.push("--session".to_string());
        args.push(session_path.to_string());
    }

    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--model".to_string());
        args.push(m.to_string());
    }

    if let Some(t) = thinking.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--thinking".to_string());
        args.push(t.to_string());
    }

    if !req.no_hooks {
        if let Some(sync_asset) = resolve_pi_sync_asset() {
            args.push("-e".to_string());
            args.push(sync_asset.to_string_lossy().into_owned());
        }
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
        // Pi 1.10.0 treats any positional arg starting with '@' (even after '--') as a
        // '@file' attachment; prefixing a single space forces Pi to treat it as message text.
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

    Ok(ExecSpec {
        program,
        args,
        env_set,
        env_remove: Vec::new(),
        cwd: ctx.cwd.clone(),
    })
}

/// Direct `pi auth [args...]` passthrough using the managed Pi bypass (`resolve_pi_binary()`).
///
/// Performs ZERO scope, history, or session writes. Honors `YYLO_DRY_RUN_EXEC=1` by printing
/// `{"command":"pi-auth","program":...,"args":...}` to stdout and returning `Ok(0)`.
pub fn exec_pi_auth(args: &[String]) -> Result<u8, String> {
    let (program, mut full_args, env_set) = resolve_pi_binary();
    full_args.push("auth".to_string());
    full_args.extend(args.iter().cloned());

    if env::var("YYLO_DRY_RUN_EXEC").as_deref() == Ok("1") {
        println!("{}", format_pi_auth_dry_run_json(&program, &full_args));
        return Ok(0);
    }

    exec_pi_direct(&program, &full_args, &env_set)
}

pub(crate) fn format_pi_auth_dry_run_json(program: &str, args: &[String]) -> String {
    let mut out = String::with_capacity(128);
    out.push_str("{\"command\":\"pi-auth\",\"program\":");
    push_json_str(&mut out, program);
    out.push_str(",\"args\":[");
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_str(&mut out, arg);
    }
    out.push_str("]}");
    out
}

#[cfg(unix)]
fn exec_pi_direct(
    program: &str,
    args: &[String],
    env_set: &[(String, String)],
) -> Result<u8, String> {
    use std::os::unix::process::CommandExt;

    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    for (k, v) in env_set {
        cmd.env(k, v);
    }
    let err = cmd.exec();
    Err(format!("failed to exec {program}: {err}"))
}

#[cfg(not(unix))]
fn exec_pi_direct(
    program: &str,
    args: &[String],
    env_set: &[(String, String)],
) -> Result<u8, String> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    for (k, v) in env_set {
        cmd.env(k, v);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("failed to spawn {program}: {e}"))?;
    Ok(status.code().unwrap_or(1) as u8)
}

/// Formats a Unix timestamp (seconds since 1970-01-01T00:00:00Z) as UTC ISO-8601
/// (`YYYY-MM-DDTHH:MM:SSZ`) using Howard Hinnant's proleptic Gregorian algorithm.
pub(crate) fn format_unix_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Atomically pre-seeds a 1-line Pi v3 JSONL session header using `create_new(true)` when the
/// allocated sharded session file does not exist yet on disk.
///
/// This ensures Pi loads our exact UUIDv7 as `sessionManager.getSessionId()` instead of
/// generating a fresh random UUIDv4 — eliminating drift across `history.jsonl`, `scopes/<key>`,
/// filename stem, and `yylo-pi-sync.mjs`.
pub(crate) fn seed_session_header_if_missing(
    session_path: &Path,
    session_id: &str,
    cwd: &Path,
) -> Result<bool, String> {
    if let Some(parent) = session_path.parent() {
        if !parent.as_os_str().is_empty() {
            create_private_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create sharded session dir {}: {e}",
                    parent.display()
                )
            })?;
        }
    }

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = match opts.open(session_path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => {
            return Err(format!(
                "failed to create Pi session header {}: {e}",
                session_path.display()
            ));
        }
    };

    let timestamp = format_unix_utc(crate::scope::unix_now_secs());
    let header = format_session_header_line(session_id, &timestamp, &cwd.to_string_lossy());
    if let Err(e) = file
        .write_all(header.as_bytes())
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_data())
    {
        drop(file);
        let _ = fs::remove_file(session_path);
        return Err(format!(
            "failed to write Pi session header {}: {e}",
            session_path.display()
        ));
    }

    Ok(true)
}

fn format_session_header_line(session_id: &str, timestamp: &str, cwd: &str) -> String {
    let mut out = String::with_capacity(128 + session_id.len() + cwd.len());
    out.push_str("{\"type\":\"session\",\"version\":3,\"id\":");
    push_json_str(&mut out, session_id);
    out.push_str(",\"timestamp\":");
    push_json_str(&mut out, timestamp);
    out.push_str(",\"cwd\":");
    push_json_str(&mut out, cwd);
    out.push_str("}\n");
    out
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

/// Fork a Pi JSONL session file directly to a newly allocated sharded path (O(1), 0 `readdir`).
///
/// Updates the session header's `"id"` field on line 1 to `new_session_id` when present,
/// preserving all transcript lines cleanly. Returns `Ok(true)` if copied, `Ok(false)` if
/// `prior_path` does not exist on disk.
pub(crate) fn fork_session_file(
    prior_path: &Path,
    new_path: &Path,
    new_session_id: &str,
) -> Result<bool, String> {
    if !prior_path.is_file() {
        return Ok(false);
    }

    let raw = fs::read_to_string(prior_path).map_err(|e| {
        format!(
            "failed to read prior Pi session {}: {e}",
            prior_path.display()
        )
    })?;

    // Never clone an empty/whitespace-only prior file; let seed_session_header_if_missing
    // create a fresh valid v3 header instead of leaving a corrupt 0-byte file.
    if raw.trim().is_empty() {
        return Ok(false);
    }

    let parent = match new_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    create_private_dir_all(parent).map_err(|e| {
        format!(
            "failed to create sharded session dir {}: {e}",
            parent.display()
        )
    })?;

    let updated = rewrite_session_header_id(&raw, new_session_id);
    let pid = std::process::id();
    let (mut file, tmp_path) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = FORK_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".fork.tmp.{pid}.{seq}"));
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
                        "failed to create temp forked Pi session {}: {e}",
                        candidate.display()
                    ));
                }
            }
        }
        created.ok_or_else(|| {
            format!(
                "exhausted temp file candidates while forking {}",
                new_path.display()
            )
        })?
    };

    if let Err(e) = file
        .write_all(updated.as_bytes())
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_data())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to write forked Pi session {}: {e}",
            new_path.display()
        ));
    }
    drop(file);

    fs::rename(&tmp_path, new_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "failed to atomically replace forked Pi session {}: {e}",
            new_path.display()
        )
    })?;

    Ok(true)
}

fn rewrite_session_header_id(content: &str, new_id: &str) -> String {
    let Some(newline_idx) = content.find('\n') else {
        return replace_id_in_header_line(content, new_id);
    };
    let first_line = &content[..newline_idx];
    let rest = &content[newline_idx..];
    let rewritten = replace_id_in_header_line(first_line, new_id);
    let mut out = String::with_capacity(rewritten.len() + rest.len());
    out.push_str(&rewritten);
    out.push_str(rest);
    out
}

/// Safely rewrites ONLY the top-level `"id"` string value of a Pi `"type":"session"` JSON header
/// line using a proper JSON token scanner (BOM/CRLF aware, escape-aware, ignores `"id"` inside
/// `"cwd"` or nested objects, and JSON-escapes `new_id`).
fn replace_id_in_header_line(line: &str, new_id: &str) -> String {
    let no_bom = line.strip_prefix('\u{feff}').unwrap_or(line);
    let has_cr = no_bom.ends_with('\r');
    let trimmed_cr = if has_cr {
        &no_bom[..no_bom.len() - 1]
    } else {
        no_bom
    };

    let bytes = trimmed_cr.as_bytes();
    let mut pos = skip_json_ws(bytes, 0);
    if bytes.get(pos) != Some(&b'{') {
        return line.to_string();
    }
    pos += 1;

    let mut is_session_header = false;
    let mut id_val_span: Option<(usize, usize)> = None;

    loop {
        pos = skip_json_ws(bytes, pos);
        match bytes.get(pos) {
            Some(&b'}') | None => break,
            Some(&b',') => {
                pos += 1;
                continue;
            }
            Some(&b'"') => {}
            _ => return line.to_string(),
        }

        let Some((key, next_pos)) = scan_json_string(trimmed_cr, pos) else {
            return line.to_string();
        };
        pos = skip_json_ws(bytes, next_pos);
        if bytes.get(pos) != Some(&b':') {
            return line.to_string();
        }
        pos = skip_json_ws(bytes, pos + 1);
        let val_start = pos;

        if bytes.get(pos) == Some(&b'"') {
            let Some((val_str, val_end)) = scan_json_string(trimmed_cr, pos) else {
                return line.to_string();
            };
            if key == "type" && val_str == "session" {
                is_session_header = true;
            } else if key == "id" {
                id_val_span = Some((val_start, val_end));
            }
            pos = val_end;
        } else {
            let Some(val_end) = skip_json_non_string_value(bytes, pos) else {
                return line.to_string();
            };
            pos = val_end;
        }
    }

    if !is_session_header {
        return line.to_string();
    }
    let Some((val_start, val_end)) = id_val_span else {
        return line.to_string();
    };

    let mut escaped_new_id = String::with_capacity(new_id.len() + 2);
    push_json_str(&mut escaped_new_id, new_id);

    let mut out = String::with_capacity(trimmed_cr.len() + escaped_new_id.len() + 1);
    out.push_str(&trimmed_cr[..val_start]);
    out.push_str(&escaped_new_id);
    out.push_str(&trimmed_cr[val_end..]);
    if has_cr {
        out.push('\r');
    }
    out
}

fn skip_json_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\r' | b'\n') {
        pos += 1;
    }
    pos
}

fn scan_json_string(s: &str, start: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Some((out, i + 1));
        }
        if b == b'\\' {
            if i + 1 >= bytes.len() {
                return None;
            }
            match bytes[i + 1] {
                b'"' => {
                    out.push('"');
                    i += 2;
                }
                b'\\' => {
                    out.push('\\');
                    i += 2;
                }
                b'/' => {
                    out.push('/');
                    i += 2;
                }
                b'b' => {
                    out.push('\x08');
                    i += 2;
                }
                b'f' => {
                    out.push('\x0c');
                    i += 2;
                }
                b'n' => {
                    out.push('\n');
                    i += 2;
                }
                b'r' => {
                    out.push('\r');
                    i += 2;
                }
                b't' => {
                    out.push('\t');
                    i += 2;
                }
                b'u' => {
                    if i + 6 > bytes.len() {
                        return None;
                    }
                    let hex = std::str::from_utf8(&bytes[i + 2..i + 6]).ok()?;
                    let code = u16::from_str_radix(hex, 16).ok()?;
                    if let Some(ch) = char::from_u32(u32::from(code)) {
                        out.push(ch);
                    }
                    i += 6;
                }
                _ => return None,
            }
        } else {
            let chunk_start = i;
            while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'\\' {
                i += 1;
            }
            out.push_str(std::str::from_utf8(&bytes[chunk_start..i]).ok()?);
        }
    }
    None
}

fn skip_json_non_string_value(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    match *bytes.get(i)? {
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut in_str = false;
            while i < bytes.len() {
                let b = bytes[i];
                if in_str {
                    if b == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b == b'"' {
                        in_str = false;
                    }
                } else {
                    match b {
                        b'"' => in_str = true,
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                return Some(i + 1);
                            }
                        }
                        _ => {}
                    }
                }
                i += 1;
            }
            None
        }
        _ => {
            while i < bytes.len()
                && !matches!(bytes[i], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
            {
                i += 1;
            }
            (i > start).then_some(i)
        }
    }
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
        let dir = env::temp_dir().join(format!("yylo_pi_test_{tag}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolve_pi_binary_respects_override() {
        let (prog, args, env_set) =
            resolve_pi_binary_with_env(Some("/custom/bin/pi"), None, None, None);
        assert_eq!(prog, "/custom/bin/pi");
        assert!(args.is_empty());
        assert!(env_set.is_empty());
    }

    #[test]
    fn resolve_pi_binary_bypasses_managed_wrapper() {
        let root = unique_tmp_dir("managed");
        let install_root = root.join(".pi/agent/install");
        let bundle_dir = install_root
            .join("releases/1.10.0/node_modules/@earendil-works/pi-coding-agent/dist/bundle");
        fs::create_dir_all(&bundle_dir).unwrap();
        let cli_js = bundle_dir.join("cli.js");
        fs::write(&cli_js, "// cli").unwrap();
        fs::write(install_root.join("current-version"), "1.10.0\n").unwrap();

        let xdg = root.join("xdg");
        let pi_node_bin = xdg.join("pi-node/current/bin");
        fs::create_dir_all(&pi_node_bin).unwrap();
        let pi_node = pi_node_bin.join("node");
        fs::write(&pi_node, "#!/bin/sh").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&pi_node, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let (prog, args, env_set) = resolve_pi_binary_with_env(
            None,
            Some(&root),
            Some(&xdg),
            Some("/usr/bin:/bin"),
        );

        let _ = fs::remove_dir_all(&root);

        assert_eq!(prog, pi_node.to_string_lossy());
        assert_eq!(args, vec![cli_js.to_string_lossy().into_owned()]);
        assert!(env_set
            .iter()
            .any(|(k, v)| k == "PI_MANAGED_INSTALL_ROOT" && v == &install_root.to_string_lossy()));
        assert!(env_set
            .iter()
            .any(|(k, v)| k == "PATH" && v.starts_with(&pi_node_bin.to_string_lossy().into_owned())));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_pi_binary_ignores_non_executable_pi_node() {
        use std::os::unix::fs::PermissionsExt;
        let root = unique_tmp_dir("nonexec_node");
        let install_root = root.join(".pi/agent/install");
        let bundle_dir = install_root
            .join("releases/1.10.0/node_modules/@earendil-works/pi-coding-agent/dist/bundle");
        fs::create_dir_all(&bundle_dir).unwrap();
        fs::write(bundle_dir.join("cli.js"), "// cli").unwrap();
        fs::write(install_root.join("current-version"), "1.10.0\n").unwrap();

        let xdg = root.join("xdg");
        let pi_node_bin = xdg.join("pi-node/current/bin");
        fs::create_dir_all(&pi_node_bin).unwrap();
        let pi_node = pi_node_bin.join("node");
        fs::write(&pi_node, "#!/bin/sh").unwrap();
        fs::set_permissions(&pi_node, fs::Permissions::from_mode(0o644)).unwrap();

        let (prog, args, _) = resolve_pi_binary_with_env(None, Some(&root), Some(&xdg), None);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(prog, "node");
        assert_eq!(args.len(), 1);
    }

    #[test]
    fn build_exec_spec_inserts_double_dash_before_leading_dash_prompt() {
        let cfg = Config::default();
        let ctx = ProjectContext {
            cwd: PathBuf::from("/tmp/proj"),
            project_root: PathBuf::from("/tmp/proj"),
            git_common_dir: None,
            project_hash: "abcd1234".to_string(),
            state_dir: PathBuf::from("/tmp/state"),
        };
        let req = LaunchRequest {
            surface: LaunchSurface::Yy,
            harness: Some(Harness::Pi),
            live: true,
            pi_ui: false,
            no_hooks: false,
            continue_session: false,
            fork: false,
            ref_name: None,
            resume_id: None,
            model: None,
            thinking: None,
            prompt: Some("-v explain this flag".to_string()),
            extra_args: vec!["--verbose".to_string()],
        };

        let spec = build_exec_spec(
            &req,
            &cfg,
            &ctx,
            "/tmp/s.jsonl",
            None,
            None,
            Some("-v explain this flag"),
            Path::new("/tmp/scope"),
            None,
        )
        .unwrap();

        let tail = &spec.args[spec.args.len() - 3..];
        assert_eq!(tail, ["--verbose", "--", "-v explain this flag"]);
    }

    #[test]
    fn resolve_pi_binary_rejects_path_traversal_version() {
        let root = unique_tmp_dir("badver");
        let install_root = root.join(".pi/agent/install");
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("current-version"), "../../evil\n").unwrap();

        let (prog, args, env_set) =
            resolve_pi_binary_with_env(None, Some(&root), None, None);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(prog, "pi");
        assert!(args.is_empty());
        assert!(env_set.is_empty());
    }

    #[test]
    fn build_exec_spec_includes_sharded_session_and_env() {
        let cfg = Config::default();
        let ctx = ProjectContext {
            cwd: PathBuf::from("/tmp/proj"),
            project_root: PathBuf::from("/tmp/proj"),
            git_common_dir: None,
            project_hash: "abcd1234".to_string(),
            state_dir: PathBuf::from("/tmp/state"),
        };
        let req = LaunchRequest {
            surface: LaunchSurface::Yy,
            harness: Some(Harness::Pi),
            live: false,
            pi_ui: false,
            no_hooks: false,
            continue_session: false,
            fork: false,
            ref_name: None,
            resume_id: None,
            model: Some("sonnet".to_string()),
            thinking: Some("high".to_string()),
            prompt: Some("fix tests".to_string()),
            extra_args: vec!["--verbose".to_string()],
        };

        let spec = build_exec_spec(
            &req,
            &cfg,
            &ctx,
            "/tmp/state/sessions/ab/0195.jsonl",
            Some("claude-sonnet-4-6"),
            Some("high"),
            Some("fix tests"),
            Path::new("/tmp/state/scopes/tty.json"),
            Some(Path::new("/tmp/state/refs/feat.json")),
        )
        .unwrap();

        assert!(spec
            .args
            .windows(2)
            .any(|w| w == ["--session", "/tmp/state/sessions/ab/0195.jsonl"]));
        assert!(spec
            .args
            .windows(2)
            .any(|w| w == ["--model", "claude-sonnet-4-6"]));
        assert!(spec.args.windows(2).any(|w| w == ["--thinking", "high"]));
        assert!(spec.args.windows(2).any(|w| w == ["-p", "fix tests"]));
        assert!(spec.args.contains(&"--verbose".to_string()));
        assert!(spec
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_SCOPE_FILE" && v == "/tmp/state/scopes/tty.json"));
        assert!(spec
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_REF_FILE" && v == "/tmp/state/refs/feat.json"));
        assert!(spec
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_MAX_TOOL_OUTPUT_BYTES" && v == "12288"));
        assert!(spec
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_CONFIRM_COMMANDS" && v == "git push\ngit reset --hard"));
    }

    #[test]
    fn format_unix_utc_handles_epoch_leap_year_and_modern_dates() {
        assert_eq!(format_unix_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_utc(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(format_unix_utc(1_709_251_200), "2024-03-01T00:00:00Z");
        assert_eq!(format_unix_utc(1_798_243_200), "2026-12-26T00:00:00Z");
    }

    #[test]
    fn seed_session_header_creates_v3_header_and_does_not_overwrite_existing() {
        let dir = unique_tmp_dir("seed_header");
        let path = dir.join("ab/cd/0195a1b2-c3d4-7000-8000-000000000001.jsonl");
        let sid = "0195a1b2-c3d4-7000-8000-000000000001";
        let cwd = PathBuf::from("/tmp/my \"proj\"\\dir");

        let created = seed_session_header_if_missing(&path, sid, &cwd).unwrap();
        assert!(created);

        let body = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("{\"type\":\"session\",\"version\":3,\"id\":\"0195a1b2-c3d4-7000-8000-000000000001\",\"timestamp\":\""));
        assert!(lines[0].contains("T"));
        assert!(lines[0].contains("Z\",\"cwd\":\"/tmp/my \\\"proj\\\"\\\\dir\"}"));

        // Second call must NOT overwrite existing file
        let created_again = seed_session_header_if_missing(&path, "other-id", &cwd).unwrap();
        assert!(!created_again);
        assert_eq!(fs::read_to_string(&path).unwrap(), body);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_pi_sync_asset_canonicalizes_relative_dotdot_paths() {
        let dir = unique_tmp_dir("sync_canon");
        let bin_dir = dir.join("bin");
        let assets_dir = dir.join("assets");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&assets_dir).unwrap();
        let sync = assets_dir.join("yylo-pi-sync.mjs");
        fs::write(&sync, "export default function() {}\n").unwrap();
        let fake_exe = bin_dir.join("yylo");

        let found = resolve_pi_sync_asset_with(None, Some(&fake_exe)).unwrap();
        assert_eq!(found, fs::canonicalize(&sync).unwrap());
        assert!(!found.to_string_lossy().contains(".."));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fork_session_file_rewrites_header_id() {
        let dir = unique_tmp_dir("fork");
        let prior = dir.join("old.jsonl");
        let forked = dir.join("ab/new.jsonl");
        fs::write(
            &prior,
            "{\"type\":\"session\",\"version\":3,\"id\":\"old-id\",\"cwd\":\"/tmp\"}\n{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
        )
        .unwrap();

        let copied = fork_session_file(&prior, &forked, "new-uuidv7-id").unwrap();
        let body = fs::read_to_string(&forked).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert!(copied);
        assert!(body.contains("\"id\":\"new-uuidv7-id\""));
        assert!(body.contains("\"content\":\"hi\""));
    }

    #[test]
    fn build_exec_spec_protects_at_prefixed_prompt_and_double_dash_print_mode() {
        let cfg = Config::default();
        let ctx = ProjectContext {
            cwd: PathBuf::from("/tmp/proj"),
            project_root: PathBuf::from("/tmp/proj"),
            git_common_dir: None,
            project_hash: "abcd1234".to_string(),
            state_dir: PathBuf::from("/tmp/state"),
        };
        let req = LaunchRequest {
            surface: LaunchSurface::Ypl,
            harness: Some(Harness::Pi),
            live: false,
            pi_ui: false,
            no_hooks: false,
            continue_session: false,
            fork: false,
            ref_name: None,
            resume_id: None,
            model: None,
            thinking: None,
            prompt: Some("@alice check auth".to_string()),
            extra_args: vec!["--".to_string(), "extra".to_string()],
        };

        let spec = build_exec_spec(
            &req,
            &cfg,
            &ctx,
            "/tmp/s.jsonl",
            None,
            None,
            Some("@alice check auth"),
            Path::new("/tmp/scope"),
            None,
        )
        .unwrap();

        let p_pos = spec.args.iter().position(|a| a == "-p").expect("-p present");
        let dd_pos = spec.args.iter().position(|a| a == "--").expect("-- present");
        assert!(p_pos < dd_pos, "-p must come before --: {:?}", spec.args);
        assert_eq!(spec.args.last().map(String::as_str), Some(" @alice check auth"));
    }

    #[cfg(unix)]
    #[test]
    fn seeded_and_forked_pi_sessions_have_owner_only_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = unique_tmp_dir("perms");
        let seeded = dir.join("s1.jsonl");
        let forked = dir.join("s2.jsonl");
        seed_session_header_if_missing(&seeded, "sid-1", &dir).unwrap();
        let seeded_mode = fs::metadata(&seeded).unwrap().permissions().mode() & 0o777;
        assert_eq!(seeded_mode, 0o600);

        fork_session_file(&seeded, &forked, "sid-2").unwrap();
        let forked_mode = fs::metadata(&forked).unwrap().permissions().mode() & 0o777;
        assert_eq!(forked_mode, 0o600);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn round2_fork_session_header_handles_cwd_containing_id_bom_crlf_spacing_and_empty_source() {
        let dir = unique_tmp_dir("fork_tricky");

        // 1. `"id"` inside `cwd`, nested object `"id"`, UTF-8 BOM, CRLF, and spaces around `:`
        let prior = dir.join("tricky.jsonl");
        let forked = dir.join("forked.jsonl");
        let tricky = "\u{feff}{\"type\" : \"session\", \"cwd\": \"/Users/foo/\\\"id\\\":\\\"fake\\\"/proj\", \"meta\": {\"id\": \"nested-id\"}, \"id\" : \"old-\\\"quoted\\\"-id\"}\r\n{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\r\n";
        fs::write(&prior, tricky).unwrap();

        assert!(fork_session_file(&prior, &forked, "new-uuidv7-999").unwrap());
        let body = fs::read_to_string(&forked).unwrap();
        let first_line = body.lines().next().unwrap();
        // cwd and nested meta.id MUST be untouched, while top-level id MUST be rewritten!
        assert!(
            first_line.contains("\"cwd\": \"/Users/foo/\\\"id\\\":\\\"fake\\\"/proj\""),
            "cwd was corrupted: {first_line}"
        );
        assert!(
            first_line.contains("\"meta\": {\"id\": \"nested-id\"}"),
            "nested id was corrupted: {first_line}"
        );
        assert!(
            first_line.contains("\"id\" : \"new-uuidv7-999\""),
            "top-level id was not rewritten: {first_line}"
        );
        assert!(!first_line.contains("old-"), "old id remained: {first_line}");
        assert!(body.contains("\"content\":\"hello\""));

        // 2. Empty prior file must return Ok(false) and NOT write a corrupt 0-byte file
        let empty = dir.join("empty.jsonl");
        let dest_from_empty = dir.join("from_empty.jsonl");
        fs::write(&empty, "   \n").unwrap();
        assert!(!fork_session_file(&empty, &dest_from_empty, "new-id").unwrap());
        assert!(!dest_from_empty.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v033_no_hooks_omits_pi_sync_and_safeguard_envs() {
        let _guard = crate::harness::tests::ENV_LOCK.lock().unwrap();
        let dir = unique_tmp_dir("no_hooks");
        let sync_ext = dir.join("yylo-pi-sync.mjs");
        fs::write(&sync_ext, "export default function() {}\n").unwrap();

        let prev_assets = env::var_os("YYLO_ASSETS_DIR");
        let prev_no_sync = env::var_os("YYLO_NO_PI_SYNC");
        env::set_var("YYLO_ASSETS_DIR", &dir);
        env::remove_var("YYLO_NO_PI_SYNC");

        let cfg = Config::default();
        let ctx = ProjectContext {
            cwd: PathBuf::from("/tmp/proj"),
            project_root: PathBuf::from("/tmp/proj"),
            git_common_dir: None,
            project_hash: "abcd1234".to_string(),
            state_dir: PathBuf::from("/tmp/state"),
        };
        let mut req = LaunchRequest {
            surface: LaunchSurface::Ypl,
            harness: Some(Harness::Pi),
            live: true,
            pi_ui: false,
            no_hooks: false,
            continue_session: false,
            fork: false,
            ref_name: None,
            resume_id: None,
            model: None,
            thinking: None,
            prompt: Some("hello".to_string()),
            extra_args: Vec::new(),
        };

        let spec_with_hooks = build_exec_spec(
            &req,
            &cfg,
            &ctx,
            "/tmp/s.jsonl",
            None,
            None,
            Some("hello"),
            Path::new("/tmp/scope"),
            None,
        )
        .unwrap();

        req.no_hooks = true;
        let spec_no_hooks = build_exec_spec(
            &req,
            &cfg,
            &ctx,
            "/tmp/s.jsonl",
            None,
            None,
            Some("hello"),
            Path::new("/tmp/scope"),
            None,
        )
        .unwrap();

        match prev_assets {
            Some(v) => env::set_var("YYLO_ASSETS_DIR", v),
            None => env::remove_var("YYLO_ASSETS_DIR"),
        }
        match prev_no_sync {
            Some(v) => env::set_var("YYLO_NO_PI_SYNC", v),
            None => env::remove_var("YYLO_NO_PI_SYNC"),
        }
        let canon_sync = fs::canonicalize(&sync_ext).unwrap();
        let _ = fs::remove_dir_all(&dir);

        // Baseline with hooks enabled includes -e yylo-pi-sync.mjs and all 4 safeguard envs
        assert!(spec_with_hooks
            .args
            .windows(2)
            .any(|w| w == ["-e", canon_sync.to_str().unwrap()]));
        for key in [
            "YYLO_MAX_TOOL_OUTPUT_BYTES",
            "YYLO_DENY_COMMANDS",
            "YYLO_CONFIRM_COMMANDS",
            "YYLO_DENY_PATHS",
        ] {
            assert!(
                spec_with_hooks.env_set.iter().any(|(k, _)| k == key),
                "expected {key} when no_hooks=false"
            );
        }

        // With no_hooks=true: NO -e yylo-pi-sync.mjs and NO safeguard envs (scope file remains)
        assert!(
            !spec_no_hooks.args.iter().any(|a| a.contains("yylo-pi-sync.mjs")),
            "yylo-pi-sync.mjs must be omitted with --no-hooks: {:?}",
            spec_no_hooks.args
        );
        assert!(!spec_no_hooks.args.contains(&"-e".to_string()));
        for key in [
            "YYLO_MAX_TOOL_OUTPUT_BYTES",
            "YYLO_DENY_COMMANDS",
            "YYLO_CONFIRM_COMMANDS",
            "YYLO_DENY_PATHS",
        ] {
            assert!(
                !spec_no_hooks.env_set.iter().any(|(k, _)| k == key),
                "{key} must NOT be injected when no_hooks=true"
            );
        }
        assert!(spec_no_hooks
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_SCOPE_FILE" && v == "/tmp/scope"));
    }

    #[test]
    fn v033_pi_auth_dry_run_json_and_exec() {
        let json = format_pi_auth_dry_run_json(
            "/opt/node",
            &[
                "/path/cli.js".to_string(),
                "auth".to_string(),
                "check".to_string(),
                "--provider".to_string(),
                "openai".to_string(),
                "--json".to_string(),
            ],
        );
        assert_eq!(
            json,
            r#"{"command":"pi-auth","program":"/opt/node","args":["/path/cli.js","auth","check","--provider","openai","--json"]}"#
        );

        let _guard = crate::harness::tests::ENV_LOCK.lock().unwrap();
        let prev_dry = env::var_os("YYLO_DRY_RUN_EXEC");
        let prev_bin = env::var_os("YYLO_PI_BIN");
        env::set_var("YYLO_DRY_RUN_EXEC", "1");
        env::set_var("YYLO_PI_BIN", "/custom/pi");

        let code = exec_pi_auth(&["--help".to_string()]).unwrap();
        assert_eq!(code, 0);

        match prev_dry {
            Some(v) => env::set_var("YYLO_DRY_RUN_EXEC", v),
            None => env::remove_var("YYLO_DRY_RUN_EXEC"),
        }
        match prev_bin {
            Some(v) => env::set_var("YYLO_PI_BIN", v),
            None => env::remove_var("YYLO_PI_BIN"),
        }
    }
}
