use std::collections::BTreeSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::types::{Config, Harness};

static TMP_CONFIG_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
enum TomlValue {
    Str(String),
    Int(u64),
    Array(Vec<String>),
    /// Forward-compatible opaque value (booleans, signed ints, floats, inline tables,
    /// or non-string arrays) so unknown/future keys never discard the rest of `config.toml`.
    Other,
}

/// Parses a subset of TOML sufficient for YYLO configuration and merges values into `cfg`.
///
/// Supported sections:
/// - `[defaults]` (`harness`, `model`)
/// - `[models]` (`pi`, `codex`, `agy`)
/// - `[tiers.<harness>]` (e.g. `fast`, `smart`, `max`, `code`)
/// - `[safeguards]` (`deny_paths`, `deny_commands`, `confirm_commands`,
///   `max_tool_output_bytes`, `rules_max_tokens`)
pub fn parse_toml(src: &str, cfg: &mut Config) -> Result<(), String> {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let mut section = String::new();
    let mut defaults_model: Option<String> = None;
    let mut explicit_models: BTreeSet<String> = BTreeSet::new();

    let lines: Vec<&str> = src.lines().collect();
    let mut idx = 0usize;

    while idx < lines.len() {
        let line_no = idx + 1;
        let stripped = strip_comment(lines[idx]).trim();
        idx += 1;

        if stripped.is_empty() {
            continue;
        }

        if stripped.starts_with('[') {
            if !stripped.ends_with(']') {
                return Err(format!("line {line_no}: unterminated section header"));
            }
            let inner = stripped[1..stripped.len() - 1].trim();
            if inner.is_empty() {
                return Err(format!("line {line_no}: empty section header"));
            }
            // Reject malformed multi-header lines like `[defaults] [models]` while still allowing
            // TOML `[[array_of_tables]]` headers.
            let check_inner = if stripped.starts_with("[[") && stripped.ends_with("]]") {
                stripped[2..stripped.len() - 2].trim()
            } else {
                inner
            };
            if check_inner.is_empty()
                || find_unquoted_char(check_inner, '[').is_some()
                || find_unquoted_char(check_inner, ']').is_some()
            {
                return Err(format!("line {line_no}: malformed section header '{stripped}'"));
            }
            section = normalize_section(check_inner);
            continue;
        }

        let eq_pos = find_unquoted_char(stripped, '=')
            .ok_or_else(|| format!("line {line_no}: expected 'key = value'"))?;
        let raw_key = stripped[..eq_pos].trim();
        let key = unquote_key(raw_key, line_no)?;
        let mut raw_val = stripped[eq_pos + 1..].trim().to_string();

        // Support multi-line arrays `[...]` and inline tables `{...}` by consuming lines
        // until brackets/braces balance outside strings.
        if raw_val.starts_with('[') && !has_balanced_delims(&raw_val, '[', ']') {
            while idx < lines.len() {
                let next_stripped = strip_comment(lines[idx]).trim();
                idx += 1;
                if !next_stripped.is_empty() {
                    raw_val.push(' ');
                    raw_val.push_str(next_stripped);
                }
                if has_balanced_delims(&raw_val, '[', ']') {
                    break;
                }
            }
            if !has_balanced_delims(&raw_val, '[', ']') {
                return Err(format!("line {line_no}: unterminated array for key '{key}'"));
            }
        } else if raw_val.starts_with('{') && !has_balanced_delims(&raw_val, '{', '}') {
            while idx < lines.len() {
                let next_stripped = strip_comment(lines[idx]).trim();
                idx += 1;
                if !next_stripped.is_empty() {
                    raw_val.push(' ');
                    raw_val.push_str(next_stripped);
                }
                if has_balanced_delims(&raw_val, '{', '}') {
                    break;
                }
            }
            if !has_balanced_delims(&raw_val, '{', '}') {
                return Err(format!(
                    "line {line_no}: unterminated inline table for key '{key}'"
                ));
            }
        }

        let value = parse_value(&raw_val, line_no)?;
        apply_entry(
            &section,
            &key,
            value,
            line_no,
            cfg,
            &mut defaults_model,
            &mut explicit_models,
        )?;
    }

    if let Some(model) = defaults_model {
        let harness_key = cfg.default_harness.as_str().to_string();
        if !explicit_models.contains(&harness_key) {
            cfg.default_models.insert(harness_key, model);
        }
    }

    Ok(())
}

/// Loads merged configuration from global `~/.config/yylo/config.toml` and
/// project-local `<project_root>/.yylo/config.toml`. Missing files are ignored cleanly.
pub fn load_config(project_root: &Path) -> Config {
    let mut cfg = Config::default();

    if let Some(global_path) = global_config_path() {
        merge_file_if_exists(&global_path, &mut cfg);
    }

    let project_path = project_config_path(project_root);
    merge_file_if_exists(&project_path, &mut cfg);

    cfg
}

/// Loads ONLY project-local `<project_root>/.yylo/config.toml` on top of `Config::default()`,
/// without merging user-global `~/.config/yylo/config.toml`.
pub fn load_project_config_only(project_root: &Path) -> Config {
    let mut cfg = Config::default();
    let project_path = project_config_path(project_root);
    merge_file_if_exists(&project_path, &mut cfg);
    cfg
}

/// Strictly loads ONLY project-local `<project_root>/.yylo/config.toml` on top of
/// `Config::default()`, returning `Err` if an existing `.yylo/config.toml` fails to read or parse.
///
/// Used by `yy use` so a syntax error in `.yylo/config.toml` fails cleanly instead of silently
/// overwriting the user's `[safeguards]` and `[tiers]` with defaults!
pub fn load_project_config_strict(project_root: &Path) -> Result<Config, String> {
    let mut cfg = Config::default();
    let project_path = project_config_path(project_root);
    let content = match fs::read_to_string(&project_path) {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(cfg),
        Err(e) => {
            return Err(format!(
                "failed to read project config '{}': {e}",
                project_path.display()
            ));
        }
    };
    parse_toml(&content, &mut cfg).map_err(|err| {
        format!(
            "refusing to overwrite invalid project config '{}': {err} (fix the syntax error first or re-run `yy init --force`)",
            project_path.display()
        )
    })?;
    Ok(cfg)
}

/// Atomically persists `cfg` cleanly to `<project_root>/.yylo/config.toml` using
/// `O_CREAT | O_EXCL` (`create_new(true)`) + `fs::rename`.
pub fn write_project_config(project_root: &Path, cfg: &Config) -> Result<(), String> {
    let dir = project_root.join(".yylo");
    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create '{}': {e}", dir.display()))?;

    let target = dir.join("config.toml");
    let content = render_toml(cfg);
    let pid = std::process::id();

    let (mut file, tmp_path) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = TMP_CONFIG_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!(".config.toml.tmp.{pid}.{seq}"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(f) => {
                    created = Some((f, candidate));
                    break;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "failed to create temp config '{}': {e}",
                        candidate.display()
                    ));
                }
            }
        }
        created.ok_or_else(|| {
            format!(
                "exhausted temp file candidates while writing '{}'",
                target.display()
            )
        })?
    };

    if let Err(e) = file
        .write_all(content.as_bytes())
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_data())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to write '{}': {e}", tmp_path.display()));
    }
    drop(file);

    fs::rename(&tmp_path, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("failed to replace '{}': {e}", target.display())
    })?;

    Ok(())
}

pub fn project_config_path(project_root: &Path) -> PathBuf {
    project_root.join(".yylo").join("config.toml")
}

fn global_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("yylo").join("config.toml"));
        }
    }
    env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|home| PathBuf::from(home).join(".config").join("yylo").join("config.toml"))
}

fn merge_file_if_exists(path: &Path, cfg: &mut Config) {
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    let mut candidate = cfg.clone();
    match parse_toml(&content, &mut candidate) {
        Ok(()) => *cfg = candidate,
        Err(err) => {
            eprintln!(
                "yylo: warning: ignoring invalid config '{}': {err}",
                path.display()
            );
        }
    }
}

fn render_toml(cfg: &Config) -> String {
    let mut out = String::new();
    out.push_str("# YYLO v0.3 project configuration\n\n");
    out.push_str("[defaults]\n");
    out.push_str(&format!(
        "harness = {}\n",
        toml_quote(cfg.default_harness.as_str())
    ));

    if !cfg.default_models.is_empty() {
        out.push_str("\n[models]\n");
        for (harness, model) in &cfg.default_models {
            let key = render_key(harness);
            out.push_str(&format!("{key} = {}\n", toml_quote(model)));
        }
    }

    for (harness, tiers) in &cfg.tiers {
        if tiers.is_empty() {
            continue;
        }
        let section_harness = render_key(harness);
        out.push_str(&format!("\n[tiers.{section_harness}]\n"));
        for (alias, model) in tiers {
            let key = render_key(alias);
            out.push_str(&format!("{key} = {}\n", toml_quote(model)));
        }
    }

    out.push_str("\n[safeguards]\n");
    out.push_str(&format!(
        "deny_paths = {}\n",
        render_string_array(&cfg.safeguards.deny_paths)
    ));
    out.push_str(&format!(
        "deny_commands = {}\n",
        render_string_array(&cfg.safeguards.deny_commands)
    ));
    out.push_str(&format!(
        "confirm_commands = {}\n",
        render_string_array(&cfg.safeguards.confirm_commands)
    ));
    out.push_str(&format!(
        "max_tool_output_bytes = {}\n",
        cfg.safeguards.max_tool_output_bytes
    ));
    out.push_str(&format!(
        "rules_max_tokens = {}\n",
        cfg.safeguards.rules_max_tokens
    ));

    out
}

fn render_string_array(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|s| toml_quote(s)).collect();
    format!("[{}]", quoted.join(", "))
}

fn toml_quote(s: &str) -> String {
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

fn render_key(s: &str) -> String {
    if is_bare_key(s) {
        s.to_string()
    } else {
        toml_quote(s)
    }
}

fn is_bare_key(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn apply_entry(
    section: &str,
    key: &str,
    value: TomlValue,
    line_no: usize,
    cfg: &mut Config,
    defaults_model: &mut Option<String>,
    explicit_models: &mut BTreeSet<String>,
) -> Result<(), String> {
    match section {
        "" | "defaults" => match key {
            "harness" => {
                let raw = expect_str(value, key, line_no)?;
                cfg.default_harness = Harness::parse(&raw)
                    .ok_or_else(|| format!("line {line_no}: unknown harness '{raw}'"))?;
            }
            "model" => {
                let raw = expect_str(value, key, line_no)?;
                if !raw.trim().is_empty() {
                    *defaults_model = Some(raw);
                }
            }
            _ => {}
        },
        "models" => {
            let raw = expect_str(value, key, line_no)?;
            let norm_key = Harness::parse(key)
                .map(|h| h.as_str().to_string())
                .unwrap_or_else(|| key.to_ascii_lowercase());
            explicit_models.insert(norm_key.clone());
            if raw.trim().is_empty() {
                cfg.default_models.remove(&norm_key);
            } else {
                cfg.default_models.insert(norm_key, raw);
            }
        }
        "safeguards" => match key {
            "deny_paths" => {
                cfg.safeguards.deny_paths = expect_array(value, key, line_no)?;
            }
            "deny_commands" => {
                cfg.safeguards.deny_commands = expect_array(value, key, line_no)?;
            }
            "confirm_commands" => {
                cfg.safeguards.confirm_commands = expect_array(value, key, line_no)?;
            }
            "max_tool_output_bytes" => {
                cfg.safeguards.max_tool_output_bytes = expect_usize(value, key, line_no)?;
            }
            "rules_max_tokens" => {
                cfg.safeguards.rules_max_tokens = expect_usize(value, key, line_no)?;
            }
            _ => {}
        },
        other => {
            if let Some(rest) = other.strip_prefix("tiers.") {
                let norm_harness = Harness::parse(rest)
                    .map(|h| h.as_str().to_string())
                    .unwrap_or_else(|| rest.to_ascii_lowercase());
                let raw = expect_str(value, key, line_no)?;
                cfg.tiers
                    .entry(norm_harness)
                    .or_default()
                    .insert(key.to_string(), raw);
            }
        }
    }
    Ok(())
}

fn expect_str(val: TomlValue, key: &str, line_no: usize) -> Result<String, String> {
    match val {
        TomlValue::Str(s) => Ok(s),
        _ => Err(format!("line {line_no}: expected string for '{key}'")),
    }
}

fn expect_array(val: TomlValue, key: &str, line_no: usize) -> Result<Vec<String>, String> {
    match val {
        TomlValue::Array(arr) => Ok(arr),
        _ => Err(format!("line {line_no}: expected string array for '{key}'")),
    }
}

fn expect_usize(val: TomlValue, key: &str, line_no: usize) -> Result<usize, String> {
    match val {
        TomlValue::Int(n) => {
            usize::try_from(n).map_err(|_| format!("line {line_no}: integer overflow for '{key}'"))
        }
        _ => Err(format!("line {line_no}: expected integer for '{key}'")),
    }
}

fn normalize_section(raw: &str) -> String {
    raw.split('.')
        .map(|part| {
            let p = part.trim();
            let unquoted = p
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| p.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(p);
            unquoted.to_ascii_lowercase()
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn unquote_key(raw: &str, line_no: usize) -> Result<String, String> {
    if raw.is_empty() {
        return Err(format!("line {line_no}: empty key"));
    }
    if raw.starts_with('"') || raw.starts_with('\'') {
        return parse_string(raw, line_no);
    }
    Ok(raw.to_string())
}

fn strip_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for (i, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..i],
                _ => {}
            }
        }
    }
    line
}

fn find_unquoted_char(s: &str, target: char) -> Option<usize> {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for (i, ch) in s.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\'' {
            in_single = true;
        } else if ch == target {
            return Some(i);
        }
    }
    None
}

fn has_balanced_delims(s: &str, open: char, close: char) -> bool {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    let mut depth = 0i32;

    for ch in s.chars() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                c if c == open => depth += 1,
                c if c == close => {
                    depth -= 1;
                    if depth == 0 {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

fn parse_value(raw: &str, line_no: usize) -> Result<TomlValue, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("line {line_no}: missing value"));
    }
    if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        return Ok(TomlValue::Str(parse_string(trimmed, line_no)?));
    }
    if trimmed.starts_with('[') {
        return match parse_string_array(trimmed, line_no) {
            Ok(arr) => Ok(TomlValue::Array(arr)),
            Err(_) if trimmed.ends_with(']') => Ok(TomlValue::Other),
            Err(e) => Err(e),
        };
    }
    if trimmed.starts_with('{') {
        if !trimmed.ends_with('}') {
            return Err(format!("line {line_no}: unterminated inline table"));
        }
        return Ok(TomlValue::Other);
    }
    if trimmed == "true" || trimmed == "false" {
        return Ok(TomlValue::Other);
    }
    let clean_num: String = trimmed.chars().filter(|&c| c != '_').collect();
    if let Ok(n) = clean_num.parse::<u64>() {
        return Ok(TomlValue::Int(n));
    }
    if clean_num.parse::<i64>().is_ok() || clean_num.parse::<f64>().is_ok() {
        return Ok(TomlValue::Other);
    }
    Err(format!("line {line_no}: unsupported value '{trimmed}'"))
}

fn parse_string(raw: &str, line_no: usize) -> Result<String, String> {
    if let Some(rest) = raw.strip_prefix('\'') {
        let end = rest
            .strip_suffix('\'')
            .ok_or_else(|| format!("line {line_no}: unterminated single-quoted string"))?;
        if end.contains('\'') {
            return Err(format!(
                "line {line_no}: unexpected quote inside single-quoted string"
            ));
        }
        return Ok(end.to_string());
    }

    if let Some(rest) = raw.strip_prefix('"') {
        let mut out = String::with_capacity(rest.len());
        let mut chars = rest.chars();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    let esc = chars
                        .next()
                        .ok_or_else(|| format!("line {line_no}: incomplete escape sequence"))?;
                    match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        'b' => out.push('\x08'),
                        'f' => out.push('\x0c'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let ch = parse_unicode_escape(&mut chars, 4, line_no)?;
                            out.push(ch);
                        }
                        'U' => {
                            let ch = parse_unicode_escape(&mut chars, 8, line_no)?;
                            out.push(ch);
                        }
                        other => {
                            return Err(format!("line {line_no}: unsupported escape '\\{other}'"));
                        }
                    }
                }
                '"' => {
                    closed = true;
                    break;
                }
                c => out.push(c),
            }
        }
        if !closed || !chars.as_str().trim().is_empty() {
            return Err(format!("line {line_no}: invalid double-quoted string"));
        }
        return Ok(out);
    }

    Err(format!("line {line_no}: expected quoted string"))
}

fn parse_unicode_escape(
    chars: &mut std::str::Chars<'_>,
    digits: usize,
    line_no: usize,
) -> Result<char, String> {
    let mut hex = String::with_capacity(digits);
    for _ in 0..digits {
        let Some(c) = chars.next() else {
            return Err(format!("line {line_no}: incomplete unicode escape"));
        };
        hex.push(c);
    }
    let code = u32::from_str_radix(&hex, 16)
        .map_err(|_| format!("line {line_no}: invalid unicode escape '\\u{hex}'"))?;
    char::from_u32(code)
        .ok_or_else(|| format!("line {line_no}: invalid unicode scalar value U+{code:04X}"))
}

fn parse_string_array(raw: &str, line_no: usize) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return Err(format!("line {line_no}: malformed array"));
    }
    let inner = trimmed[1..trimmed.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }

    let mut items = Vec::new();
    let mut start = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for (i, ch) in inner.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                ',' => {
                    let token = inner[start..i].trim();
                    if !token.is_empty() {
                        items.push(parse_string(token, line_no)?);
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
    }

    let tail = inner[start..].trim();
    if !tail.is_empty() {
        items.push(parse_string(tail, line_no)?);
    }

    Ok(items)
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
            std::env::temp_dir().join(format!("yylo-cfg-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_all_sections_comments_and_multiline_arrays() {
        let toml = r#"
# Top comment
[defaults]
model = ":smart" # model before harness should still bind to default harness
harness = "codex"

[models]
pi = "gpt-6-astra"
agy = 'gemini-4-neon-high'

[tiers.pi]
fast = "gemini-4-carbon"
max = "gpt-6-astra:xhigh"

[tiers.agy]
fast = "gemini-4-carbon-low"

[safeguards]
deny_paths = [
    ".env", # inline comment with # inside
    ".env.*",
    '*.pem',
    "certs/#prod.key",
]
deny_commands = ["rm -rf /", "git push --force"]
confirm_commands = [
    "git push",
    "git reset --hard",
]
max_tool_output_bytes = 16_384
rules_max_tokens = 420
"#;
        let mut cfg = Config::default();
        parse_toml(toml, &mut cfg).unwrap();

        assert_eq!(cfg.default_harness, Harness::Codex);
        assert_eq!(
            cfg.default_models.get("codex").map(String::as_str),
            Some(":smart")
        );
        assert_eq!(
            cfg.default_models.get("pi").map(String::as_str),
            Some("gpt-6-astra")
        );
        assert_eq!(
            cfg.default_models.get("agy").map(String::as_str),
            Some("gemini-4-neon-high")
        );
        assert_eq!(cfg.tiers["pi"]["max"], "gpt-6-astra:xhigh");
        assert_eq!(cfg.tiers["agy"]["fast"], "gemini-4-carbon-low");
        assert_eq!(
            cfg.safeguards.deny_paths,
            vec![".env", ".env.*", "*.pem", "certs/#prod.key"]
        );
        assert_eq!(
            cfg.safeguards.deny_commands,
            vec!["rm -rf /", "git push --force"]
        );
        assert_eq!(
            cfg.safeguards.confirm_commands,
            vec!["git push", "git reset --hard"]
        );
        assert_eq!(cfg.safeguards.max_tool_output_bytes, 16_384);
        assert_eq!(cfg.safeguards.rules_max_tokens, 420);
    }

    #[test]
    fn forward_compatible_with_booleans_floats_signed_ints_and_inline_tables() {
        let toml = r#"
[defaults]
harness = "agy"
live = true
telemetry = false
timeout_secs = -1
temperature = 0.25
inline_opts = { retry = 3, strict = true }
ports = [8080, 9090]

[future_section]
nested = { a = "b", c = [1, 2] }
enabled = true

[safeguards]
deny_paths = [".env", "*.key"]
rules_max_tokens = 300
"#;
        let mut cfg = Config::default();
        parse_toml(toml, &mut cfg).unwrap();

        assert_eq!(cfg.default_harness, Harness::Agy);
        assert_eq!(cfg.safeguards.deny_paths, vec![".env", "*.key"]);
        assert_eq!(cfg.safeguards.rules_max_tokens, 300);
    }

    #[test]
    fn write_and_reload_roundtrips_cleanly() {
        let dir = temp_dir("roundtrip");
        let mut cfg = Config::default();
        cfg.default_harness = Harness::Agy;
        cfg.default_models
            .insert("agy".to_string(), ":neon".to_string());
        cfg.default_models
            .insert("pi".to_string(), "gpt-6-astra".to_string());
        cfg.tiers
            .entry("pi".to_string())
            .or_default()
            .insert("fast".to_string(), "gemini-4-carbon".to_string());
        cfg.safeguards.max_tool_output_bytes = 8192;
        cfg.safeguards.rules_max_tokens = 350;

        write_project_config(&dir, &cfg).unwrap();
        let written = fs::read_to_string(dir.join(".yylo/config.toml")).unwrap();
        let mut parsed = Config::default();
        parse_toml(&written, &mut parsed).unwrap();

        assert_eq!(parsed, cfg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_harness_or_unterminated_array() {
        let mut cfg = Config::default();
        assert!(parse_toml("[defaults]\nharness = \"unknown\"\n", &mut cfg).is_err());
        assert!(parse_toml("[safeguards]\ndeny_paths = [\".env\"\n", &mut cfg).is_err());
    }

    #[test]
    fn load_config_ignores_missing_files() {
        let dir = temp_dir("missing");
        let cfg = load_config(&dir);
        assert_eq!(cfg.safeguards.max_tool_output_bytes, 12_288);
        assert_eq!(cfg.safeguards.rules_max_tokens, 500);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_config_file_is_transactional_and_never_half_mutates() {
        let dir = temp_dir("transactional");
        fs::create_dir_all(dir.join(".yylo")).unwrap();
        // Valid lines before an invalid line must NOT mutate cfg when parse fails!
        fs::write(
            dir.join(".yylo/config.toml"),
            "[defaults]\nharness = \"codex\"\n\n[safeguards]\ndeny_commands = []\n\n[broken\n",
        )
        .unwrap();

        let cfg = load_project_config_only(&dir);
        assert_eq!(cfg.default_harness, Harness::Pi);
        assert!(!cfg.safeguards.deny_commands.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn toml_roundtrips_quotes_backslashes_control_chars_and_unicode_escapes() {
        let dir = temp_dir("escapes");
        let mut cfg = Config::default();
        cfg.safeguards.deny_commands = vec![
            "sh -c \"rm -rf /\"".to_string(),
            "C:\\Windows\\System32\\cmd.exe".to_string(),
            "line1\nline2\t\x08\x0c\x1b".to_string(),
        ];
        write_project_config(&dir, &cfg).unwrap();
        let written = fs::read_to_string(dir.join(".yylo/config.toml")).unwrap();
        let mut parsed = Config::default();
        parse_toml(&written, &mut parsed).unwrap();
        assert_eq!(parsed.safeguards.deny_commands, cfg.safeguards.deny_commands);

        // Also parse \uXXXX and \UXXXXXXXX and CRLF input
        let crlf_toml = "[defaults]\r\nharness = \"agy\"\r\n[models]\r\nagy = \"model-\\u0031-\\U00000032\"\r\n";
        let mut crlf_cfg = Config::default();
        parse_toml(crlf_toml, &mut crlf_cfg).unwrap();
        assert_eq!(crlf_cfg.default_harness, Harness::Agy);
        assert_eq!(
            crlf_cfg.default_models.get("agy").map(String::as_str),
            Some("model-1-2")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn round2_strict_loader_rejects_corrupt_toml_and_malformed_section_headers() {
        let dir = temp_dir("strict");
        // Missing file succeeds with defaults
        let fresh = load_project_config_strict(&dir).unwrap();
        assert_eq!(fresh.default_harness, Harness::Pi);

        // Corrupt file fails cleanly
        fs::create_dir_all(dir.join(".yylo")).unwrap();
        let bad = "[safeguards] # inline comment ok\r\ndeny_paths = [\".env\" # missing close\r\n";
        fs::write(dir.join(".yylo/config.toml"), bad).unwrap();
        let err = load_project_config_strict(&dir).unwrap_err();
        assert!(err.contains("refusing to overwrite invalid project config"), "{err}");

        // Malformed double section header on one line must error
        let mut cfg = Config::default();
        assert!(parse_toml("[defaults] [models]\nharness = \"codex\"\n", &mut cfg).is_err());

        // Valid section header with inline comment + CRLF succeeds
        let mut ok_cfg = Config::default();
        parse_toml(
            "[safeguards] # comment\r\ndeny_paths = [\".env\", \"a#b\"] # end\r\n",
            &mut ok_cfg,
        )
        .unwrap();
        assert_eq!(ok_cfg.safeguards.deny_paths, vec![".env", "a#b"]);

        let _ = fs::remove_dir_all(&dir);
    }
}
