use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use crate::types::SafeguardsConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafeguardDecision {
    Allow,
    Confirm(String),
    Deny(String),
}

/// Checks whether `path` matches any denied glob pattern in `cfg.deny_paths`.
/// Matches against both the normalized full path and the basename.
/// On case-insensitive platforms (macOS APFS / Windows NTFS), matching is ASCII case-insensitive.
pub fn check_path(path: &str, cfg: &SafeguardsConfig) -> SafeguardDecision {
    let normalized = normalize_path(path);
    let basename = normalized
        .rsplit('/')
        .next()
        .unwrap_or(normalized.as_str());

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let (norm_cmp, base_cmp) = (
        normalized.to_ascii_lowercase(),
        basename.to_ascii_lowercase(),
    );
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let (norm_cmp, base_cmp) = (normalized.as_str(), basename);

    for pattern in &cfg.deny_paths {
        let norm_pat = normalize_path(pattern);
        if norm_pat.is_empty() {
            continue;
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let pat_cmp = norm_pat.to_ascii_lowercase();
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let pat_cmp = norm_pat.as_str();

        if glob_match(&pat_cmp, &norm_cmp) || glob_match(&pat_cmp, &base_cmp) {
            return SafeguardDecision::Deny(format!(
                "path '{path}' matches denied pattern '{pattern}'"
            ));
        }
    }

    SafeguardDecision::Allow
}

/// Checks a shell command against `deny_commands` (checked first) and `confirm_commands`
/// using POSIX-aware segment splitting, quote-aware tokenization, recursive subshell/eval
/// inspection, boundary-aware matching, and dangerous-flag variant detection.
pub fn check_command(cmd: &str, cfg: &SafeguardsConfig) -> SafeguardDecision {
    if cmd.trim().is_empty() {
        return SafeguardDecision::Allow;
    }

    let segments = collect_command_segments(cmd, 0);
    if segments.is_empty() {
        return SafeguardDecision::Allow;
    }

    for rule in &cfg.deny_commands {
        let norm_rule = normalize_ws(rule);
        if !norm_rule.is_empty() && segments_match_rule(&segments, &norm_rule) {
            return SafeguardDecision::Deny(format!(
                "command matches denied rule '{rule}'"
            ));
        }
    }

    if let Some(reason) = check_command_denied_paths(cmd, cfg) {
        return SafeguardDecision::Deny(reason);
    }

    for rule in &cfg.confirm_commands {
        let norm_rule = normalize_ws(rule);
        if !norm_rule.is_empty() && segments_match_rule(&segments, &norm_rule) {
            return SafeguardDecision::Confirm(format!(
                "command matches confirmation rule '{rule}'"
            ));
        }
    }

    SafeguardDecision::Allow
}

/// Caps bulky tool output to `max_bytes` while preserving the full output on disk at `receipt_path`.
///
/// - If `output.len() <= max_bytes`, returns `output` untouched without creating a file.
/// - Otherwise writes the full `output` to `receipt_path` and returns a UTF-8-safe head + tail
///   summary pointing to `receipt_path`, guaranteed to be `<= max_bytes` bytes long.
pub fn truncate_output_to_receipt(
    output: &str,
    max_bytes: usize,
    receipt_path: &Path,
) -> Result<String, String> {
    if output.len() <= max_bytes {
        return Ok(output.to_string());
    }

    if let Some(parent) = receipt_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                format!("failed to create receipt dir '{}': {e}", parent.display())
            })?;
        }
    }
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(receipt_path)
            .map_err(|e| format!("failed to create receipt '{}': {e}", receipt_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Use FD-based fchmod on the already-open file handle to avoid path/symlink TOCTOU.
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        file.write_all(output.as_bytes())
            .map_err(|e| format!("failed to write receipt '{}': {e}", receipt_path.display()))?;
    }

    // Compute worst-case marker length (when `omitted` has as many digits as `output.len()`).
    let worst_marker = format!(
        "\n... [truncated {} bytes; full output ({} bytes) saved to {}] ...\n",
        output.len(),
        output.len(),
        receipt_path.display()
    );

    if max_bytes <= worst_marker.len() {
        let compact = format!("... [truncated; full output saved to {}]", receipt_path.display());
        if compact.len() <= max_bytes {
            return Ok(compact);
        }
        let cut = floor_char_boundary(&compact, max_bytes);
        return Ok(compact[..cut].to_string());
    }

    let budget = max_bytes - worst_marker.len();
    let head_budget = (budget * 3) / 5;
    let tail_budget = budget - head_budget;

    let head_end = floor_char_boundary(output, head_budget.min(output.len()));
    let tail_start = ceil_char_boundary(output, output.len().saturating_sub(tail_budget));

    let head = &output[..head_end];
    let tail = if tail_start > head_end {
        &output[tail_start..]
    } else {
        ""
    };
    let omitted = output.len().saturating_sub(head.len() + tail.len());

    let result = format!(
        "{head}\n... [truncated {omitted} bytes; full output ({} bytes) saved to {}] ...\n{tail}",
        output.len(),
        receipt_path.display()
    );
    debug_assert!(result.len() <= max_bytes);
    Ok(result)
}

fn normalize_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let is_abs = replaced.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(&last) = parts.last() {
                    if last != ".." {
                        parts.pop();
                    } else if !is_abs {
                        parts.push("..");
                    }
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else {
        parts.join("/")
    }
}

fn check_command_denied_paths(cmd: &str, cfg: &SafeguardsConfig) -> Option<String> {
    if cfg.deny_paths.is_empty() {
        return None;
    }
    let joined = join_line_continuations(cmd);
    for segment in joined.split(|c| {
        matches!(
            c,
            ';' | '&' | '|' | '(' | ')' | '`' | '\n' | '\r' | '<' | '>' | '{' | '}' | ','
        )
    }) {
        for raw_tok in segment.split_whitespace() {
            // Strip redirection descriptors and surrounding quotes/punctuation
            let stripped = raw_tok
                .trim_start_matches(|c: char| matches!(c, '<' | '>' | '0'..='9' | '&'))
                .trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';'));
            if stripped.is_empty() {
                continue;
            }
            // Also check RHS of `--file=.env` / `if=.env` / `OUT=.env`
            let candidates: [&str; 2] = match stripped.split_once('=') {
                Some((_, rhs)) => [stripped, rhs.trim_matches(|c| c == '"' || c == '\'')],
                None => [stripped, ""],
            };
            for cand in candidates {
                if cand.is_empty() || cand.starts_with('-') {
                    continue;
                }
                if let SafeguardDecision::Deny(reason) = check_path(cand, cfg) {
                    return Some(format!("command accesses denied {reason}"));
                }
            }
        }
    }
    None
}

fn normalize_ws(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Joins POSIX shell line continuations (`\\\n` / `\\\r\n`) while preserving bare newlines
/// as distinct command separators.
fn join_line_continuations(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.peek() {
                Some('\n') => {
                    chars.next();
                    continue;
                }
                Some('\r') => {
                    let mut clone = chars.clone();
                    clone.next();
                    if clone.peek() == Some(&'\n') {
                        chars.next();
                        chars.next();
                        continue;
                    }
                }
                _ => {}
            }
        }
        out.push(ch);
    }
    out
}

#[derive(Debug, Clone)]
struct ParsedSegment {
    raw_norm: String,
    tokens: Vec<String>,
    tokens_joined: String,
}

const MAX_COMMAND_RECURSION: usize = 4;

fn collect_command_segments(cmd: &str, depth: usize) -> Vec<ParsedSegment> {
    if depth > MAX_COMMAND_RECURSION {
        return Vec::new();
    }
    let normalized = join_line_continuations(cmd);
    let (raw_segments, nested_substs) = split_shell_segments(&normalized);

    let mut out = Vec::new();
    let mut nested_scripts = nested_substs;

    for seg in raw_segments {
        let raw_norm = normalize_ws(&seg);
        if raw_norm.is_empty() {
            continue;
        }
        let tokens = tokenize_shell_segment(&seg);
        if tokens.is_empty() {
            continue;
        }
        let tokens_joined = tokens.join(" ");

        // Detect nested scripts passed to `sh -c "..."`, `bash -lc '...'`, `eval "..."`, etc.
        let tok_refs: Vec<&str> = tokens.iter().map(String::as_str).collect();
        let stripped = strip_wrapper_prefixes(&tok_refs);
        if let Some(sub_script) = extract_shell_subcommand(stripped) {
            nested_scripts.push(sub_script);
        }

        out.push(ParsedSegment {
            raw_norm,
            tokens,
            tokens_joined,
        });
    }

    for sub in nested_scripts {
        out.extend(collect_command_segments(&sub, depth + 1));
    }

    out
}

/// Splits a shell script on unquoted command separators (`;`, `&`, `|`, `\n`, `\r`, `(`, `)`, `` ` ``,
/// `{`, `}`) while keeping quoted tokens intact (e.g. `rm -rf "/"` stays one segment!) and
/// extracting double-quoted `$(...)` / `` `...` `` command substitutions for recursive inspection.
fn split_shell_segments(input: &str) -> (Vec<String>, Vec<String>) {
    let mut segments = Vec::new();
    let mut nested = Vec::new();
    let mut cur = String::new();

    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            cur.push(ch);
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' && i + 1 < chars.len() {
                cur.push(ch);
                cur.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == '"' {
                in_double = false;
                cur.push(ch);
                i += 1;
                continue;
            }
            // Extract `$(...)` inside double quotes
            if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '(' {
                if let Some((inner, end_idx)) = extract_balanced_paren(&chars, i + 2) {
                    nested.push(inner);
                    for &c in &chars[i..end_idx] {
                        cur.push(c);
                    }
                    i = end_idx;
                    continue;
                }
            }
            // Extract `` `...` `` inside double quotes
            if ch == '`' {
                if let Some((inner, end_idx)) = extract_backtick(&chars, i + 1) {
                    nested.push(inner);
                    for &c in &chars[i..end_idx] {
                        cur.push(c);
                    }
                    i = end_idx;
                    continue;
                }
            }
            cur.push(ch);
            i += 1;
            continue;
        }

        // Outside quotes
        if ch == '\\' && i + 1 < chars.len() {
            cur.push(ch);
            cur.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '\'' {
            in_single = true;
            cur.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            cur.push(ch);
            i += 1;
            continue;
        }
        if matches!(
            ch,
            ';' | '&' | '|' | '\n' | '\r' | '(' | ')' | '`' | '{' | '}'
        ) {
            if !cur.trim().is_empty() {
                segments.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
            i += 1;
            continue;
        }
        cur.push(ch);
        i += 1;
    }

    if !cur.trim().is_empty() {
        segments.push(cur);
    }

    (segments, nested)
}

fn extract_balanced_paren(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut depth = 1usize;
    let mut i = start;
    let mut in_single = false;
    let mut in_double = false;
    let mut inner = String::new();
    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            inner.push(ch);
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' && i + 1 < chars.len() {
                inner.push(ch);
                inner.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == '"' {
                in_double = false;
            }
            inner.push(ch);
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            inner.push(ch);
            inner.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '\'' {
            in_single = true;
            inner.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            inner.push(ch);
            i += 1;
            continue;
        }
        if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            depth -= 1;
            if depth == 0 {
                return Some((inner, i + 1));
            }
        }
        inner.push(ch);
        i += 1;
    }
    if !inner.trim().is_empty() {
        Some((inner, i))
    } else {
        None
    }
}

fn extract_backtick(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut i = start;
    let mut inner = String::new();
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() {
            inner.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '`' {
            return Some((inner, i + 1));
        }
        inner.push(ch);
        i += 1;
    }
    if !inner.trim().is_empty() {
        Some((inner, i))
    } else {
        None
    }
}

/// Quote-aware POSIX shell segment tokenizer (unquotes `"..."`, `'...'`, and unescaped `\x`).
fn tokenize_shell_segment(segment: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut has_token = false;
    let mut in_single = false;
    let mut in_double = false;

    let chars: Vec<char> = segment.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' && i + 1 < chars.len() {
                let nxt = chars[i + 1];
                if matches!(nxt, '"' | '\\' | '$' | '`') {
                    cur.push(nxt);
                } else {
                    cur.push(ch);
                    cur.push(nxt);
                }
                i += 2;
                continue;
            }
            if ch == '"' {
                in_double = false;
            } else {
                cur.push(ch);
            }
            i += 1;
            continue;
        }

        if ch.is_whitespace() {
            if has_token {
                tokens.push(std::mem::take(&mut cur));
                has_token = false;
            }
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            has_token = true;
            cur.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '\'' {
            has_token = true;
            in_single = true;
            i += 1;
            continue;
        }
        if ch == '"' {
            has_token = true;
            in_double = true;
            i += 1;
            continue;
        }
        has_token = true;
        cur.push(ch);
        i += 1;
    }

    if has_token {
        tokens.push(cur);
    }

    tokens
}

fn extract_shell_subcommand(tokens: &[&str]) -> Option<String> {
    if tokens.len() < 2 {
        return None;
    }
    let bin = tokens[0].rsplit('/').next().unwrap_or(tokens[0]);
    if bin == "eval" {
        let joined = tokens[1..].join(" ");
        return (!joined.trim().is_empty()).then_some(joined);
    }
    if matches!(bin, "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish") {
        let mut i = 1usize;
        while i < tokens.len() {
            let t = tokens[i];
            if t == "--" {
                break;
            }
            if t == "-c"
                || (t.starts_with('-')
                    && !t.starts_with("--")
                    && t.len() > 1
                    && t[1..].contains('c'))
            {
                if i + 1 < tokens.len() {
                    return Some(tokens[i + 1].to_string());
                }
                break;
            }
            if !t.starts_with('-') {
                break;
            }
            i += 1;
        }
    }
    None
}

fn is_cmd_boundary(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '(' | ')' | '`' | '"' | '\'' | '{' | '}')
}

fn command_matches(norm_cmd: &str, norm_rule: &str) -> bool {
    let mut offset = 0usize;
    while let Some(rel_pos) = norm_cmd[offset..].find(norm_rule) {
        let start = offset + rel_pos;
        let end = start + norm_rule.len();

        let left_ok = start == 0
            || norm_cmd[..start]
                .chars()
                .next_back()
                .map(is_cmd_boundary)
                .unwrap_or(true);
        let right_ok = end == norm_cmd.len()
            || norm_cmd[end..]
                .chars()
                .next()
                .map(is_cmd_boundary)
                .unwrap_or(true);

        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
        while offset < norm_cmd.len() && !norm_cmd.is_char_boundary(offset) {
            offset += 1;
        }
        if offset >= norm_cmd.len() {
            break;
        }
    }
    false
}

/// Checks parsed command segments (including recursively extracted subcommands) against `norm_rule`.
fn segments_match_rule(segments: &[ParsedSegment], norm_rule: &str) -> bool {
    let rule_tokens: Vec<&str> = norm_rule.split_whitespace().collect();
    if rule_tokens.is_empty() {
        return false;
    }
    let check_rm_root = norm_rule == "rm -rf /";
    let check_git_force_push = norm_rule == "git push --force";
    let check_git_push = norm_rule == "git push";
    let check_git_reset_hard = norm_rule == "git reset --hard";

    for seg in segments {
        if command_matches(&seg.raw_norm, norm_rule) || command_matches(&seg.tokens_joined, norm_rule)
        {
            return true;
        }

        let tok_refs: Vec<&str> = seg.tokens.iter().map(String::as_str).collect();
        let cmd_tokens = strip_wrapper_prefixes(&tok_refs);
        if cmd_tokens.is_empty() {
            continue;
        }

        if check_rm_root && is_rm_rf_root(cmd_tokens) {
            return true;
        }
        if check_git_force_push && is_git_force_push(cmd_tokens) {
            return true;
        }
        if check_git_push && is_git_subcommand(cmd_tokens, "push").is_some() {
            return true;
        }
        if check_git_reset_hard && is_git_reset_hard(cmd_tokens) {
            return true;
        }
        if matches_basename_rule(cmd_tokens, &rule_tokens) {
            return true;
        }
    }

    false
}

fn matches_basename_rule(cmd_tokens: &[&str], rule_tokens: &[&str]) -> bool {
    if cmd_tokens.len() < rule_tokens.len() {
        return false;
    }
    let cmd_bin = cmd_tokens[0].rsplit('/').next().unwrap_or(cmd_tokens[0]);
    let rule_bin = rule_tokens[0].rsplit('/').next().unwrap_or(rule_tokens[0]);
    if cmd_bin != rule_bin {
        return false;
    }
    cmd_tokens[1..rule_tokens.len()] == rule_tokens[1..]
}

fn strip_wrapper_prefixes<'a>(mut tokens: &'a [&'a str]) -> &'a [&'a str] {
    loop {
        if tokens.is_empty() {
            return tokens;
        }
        let head = tokens[0].rsplit('/').next().unwrap_or(tokens[0]);
        // Skip inline environment variable assignments (`FOO=1 rm -rf /`)
        if head.contains('=') && !head.starts_with('-') && !head.starts_with('=') {
            tokens = &tokens[1..];
            continue;
        }
        match head {
            "sudo" => {
                tokens = &tokens[1..];
                while !tokens.is_empty() {
                    let t = tokens[0];
                    if t == "--" {
                        tokens = &tokens[1..];
                        break;
                    }
                    if matches!(t, "-u" | "-g" | "-C" | "-h" | "-p" | "-r" | "-t" | "-U") {
                        tokens = if tokens.len() >= 2 { &tokens[2..] } else { &[] };
                    } else if t.starts_with('-') || t.contains('=') {
                        tokens = &tokens[1..];
                    } else {
                        break;
                    }
                }
            }
            "env" => {
                tokens = &tokens[1..];
                while !tokens.is_empty() {
                    let t = tokens[0];
                    if t == "--" {
                        tokens = &tokens[1..];
                        break;
                    }
                    if matches!(t, "-u" | "-C" | "-S") {
                        tokens = if tokens.len() >= 2 { &tokens[2..] } else { &[] };
                    } else if t.starts_with('-') || t.contains('=') {
                        tokens = &tokens[1..];
                    } else {
                        break;
                    }
                }
            }
            "command" | "nohup" | "time" | "builtin" => {
                tokens = &tokens[1..];
                while !tokens.is_empty() && tokens[0].starts_with('-') {
                    let is_end = tokens[0] == "--";
                    tokens = &tokens[1..];
                    if is_end {
                        break;
                    }
                }
            }
            "exec" => {
                tokens = &tokens[1..];
                while !tokens.is_empty() && tokens[0].starts_with('-') {
                    if tokens[0] == "-a" {
                        tokens = if tokens.len() >= 2 { &tokens[2..] } else { &[] };
                    } else {
                        let is_end = tokens[0] == "--";
                        tokens = &tokens[1..];
                        if is_end {
                            break;
                        }
                    }
                }
            }
            "nice" => {
                tokens = &tokens[1..];
                while !tokens.is_empty() && tokens[0].starts_with('-') {
                    if tokens[0] == "-n" {
                        tokens = if tokens.len() >= 2 { &tokens[2..] } else { &[] };
                    } else {
                        tokens = &tokens[1..];
                    }
                }
            }
            "timeout" => {
                tokens = &tokens[1..];
                while !tokens.is_empty() && tokens[0].starts_with('-') {
                    if matches!(tokens[0], "-k" | "-s" | "--kill-after" | "--signal") {
                        tokens = if tokens.len() >= 2 { &tokens[2..] } else { &[] };
                    } else {
                        tokens = &tokens[1..];
                    }
                }
                // Skip duration argument
                if !tokens.is_empty() {
                    tokens = &tokens[1..];
                }
            }
            _ => return tokens,
        }
    }
}

fn is_root_target(tok: &str) -> bool {
    let trimmed = tok.trim();
    if !trimmed.starts_with('/') {
        return false;
    }
    let without_star = trimmed.strip_suffix('*').unwrap_or(trimmed);
    let norm = normalize_path(without_star);
    norm == "/"
}

fn is_rm_rf_root(tokens: &[&str]) -> bool {
    let bin = tokens[0].rsplit('/').next().unwrap_or(tokens[0]);
    if bin != "rm" {
        return false;
    }

    let mut has_recursive = false;
    let mut has_force = false;
    let mut targets_root = false;
    let mut after_double_dash = false;

    for &tok in &tokens[1..] {
        if !after_double_dash && tok == "--" {
            after_double_dash = true;
            continue;
        }
        if !after_double_dash && tok.starts_with("--") {
            match tok {
                "--recursive" => has_recursive = true,
                "--force" => has_force = true,
                _ => {}
            }
            continue;
        }
        if !after_double_dash && tok.starts_with('-') && tok.len() > 1 {
            for ch in tok[1..].chars() {
                if ch == 'r' || ch == 'R' {
                    has_recursive = true;
                } else if ch == 'f' {
                    has_force = true;
                }
            }
            continue;
        }

        if is_root_target(tok) {
            targets_root = true;
        }
    }

    has_recursive && has_force && targets_root
}

fn is_git_subcommand<'a>(tokens: &'a [&'a str], subcmd: &str) -> Option<&'a [&'a str]> {
    let bin = tokens[0].rsplit('/').next().unwrap_or(tokens[0]);
    if bin != "git" {
        return None;
    }

    let mut idx = 1usize;
    while idx < tokens.len() && tokens[idx].starts_with('-') {
        let flag = tokens[idx];
        idx += 1;
        // Skip argument of common two-token global git flags like `-C <dir>` / `-c <k=v>`
        if matches!(
            flag,
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env"
        ) && idx < tokens.len()
        {
            idx += 1;
        }
    }

    if idx < tokens.len() && tokens[idx] == subcmd {
        Some(&tokens[idx + 1..])
    } else {
        None
    }
}

fn is_git_force_push(tokens: &[&str]) -> bool {
    let Some(args) = is_git_subcommand(tokens, "push") else {
        return false;
    };

    args.iter().any(|&tok| {
        tok == "-f"
            || tok == "--force"
            || tok.starts_with("--force=")
            || (tok.starts_with('-')
                && !tok.starts_with("--")
                && tok.len() > 1
                && tok[1..].contains('f'))
            || (!tok.starts_with('-') && (tok.starts_with('+') || tok.contains(":+")))
    })
}

fn is_git_reset_hard(tokens: &[&str]) -> bool {
    let Some(args) = is_git_subcommand(tokens, "reset") else {
        return false;
    };
    args.contains(&"--hard")
}

/// Simple wildcard glob matcher supporting `*` (0+ chars) and `?` (1 char).
fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == txt[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }

    pi == pat.len()
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_receipt(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("yylo-safe-{tag}-{}-{nanos}", std::process::id()))
            .join("receipt.txt")
    }

    #[test]
    fn check_path_matches_full_path_basename_repeated_dotslash_and_case() {
        let cfg = SafeguardsConfig::default();

        assert!(matches!(check_path(".env", &cfg), SafeguardDecision::Deny(_)));
        assert!(matches!(
            check_path("././.env", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_path("./config/.env", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_path("deploy/.env.production", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_path("certs/tls-prod.pem", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_path("secrets/private.key", &cfg),
            SafeguardDecision::Deny(_)
        ));

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            assert!(matches!(check_path(".ENV", &cfg), SafeguardDecision::Deny(_)));
            assert!(matches!(
                check_path("certs/SERVER.PEM", &cfg),
                SafeguardDecision::Deny(_)
            ));
        }

        assert_eq!(check_path("src/main.rs", &cfg), SafeguardDecision::Allow);
        assert_eq!(
            check_path("docs/env-example.md", &cfg),
            SafeguardDecision::Allow
        );
    }

    #[test]
    fn check_command_handles_whitespace_quotes_variants_and_precedence() {
        let cfg = SafeguardsConfig::default();

        // Deny takes precedence over confirm (`git push --force` vs `git push`)
        assert!(matches!(
            check_command("git   push   --force origin main", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("git push origin main --force", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("git push -f origin main", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("bash -c 'git push --force'", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("bash -c 'git push -f origin main'", &cfg),
            SafeguardDecision::Deny(_)
        ));

        // rm -rf / variants including quoted subshells
        assert!(matches!(
            check_command("sudo rm  -rf  /", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("rm -fr /", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("rm -r -f /", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("sh -c \"rm -rf /\"", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("sh -c \"rm -fr /\"", &cfg),
            SafeguardDecision::Deny(_)
        ));

        // Does not false-positive on a subpath like /tmp/foo
        assert_eq!(
            check_command("rm -rf /tmp/yylo-test", &cfg),
            SafeguardDecision::Allow
        );
        assert_eq!(
            check_command("rm -fr /tmp/yylo-test", &cfg),
            SafeguardDecision::Allow
        );

        // Confirm rule matches normal git push
        assert!(matches!(
            check_command("git push origin feature", &cfg),
            SafeguardDecision::Confirm(_)
        ));
        assert!(matches!(
            check_command("git   reset  --hard HEAD~1", &cfg),
            SafeguardDecision::Confirm(_)
        ));
        assert_eq!(
            check_command("cargo test --lib", &cfg),
            SafeguardDecision::Allow
        );

        // Regression tests for bypasses: wrapper flags, absolute paths, root aliases,
        // git -C confirm bypasses, force refspecs, and shell access to denied paths
        assert!(matches!(
            check_command("sudo -u root /bin/rm -rf /", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("timeout 10 rm -rf //", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("exec rm -rf /./", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("rm -rf /tmp/..", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("/usr/local/bin/npm publish", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("git -C /repo push origin +main", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("git -C /repo push origin main", &cfg),
            SafeguardDecision::Confirm(_)
        ));
        assert!(matches!(
            check_command("/usr/bin/git -C /repo reset --hard HEAD~1", &cfg),
            SafeguardDecision::Confirm(_)
        ));
        assert!(matches!(
            check_command("cat .env", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("head -n 5 ./config/../.env.production", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_command("cat < secrets/tls.pem", &cfg),
            SafeguardDecision::Deny(_)
        ));
        assert!(matches!(
            check_path("foo/../.env", &cfg),
            SafeguardDecision::Deny(_)
        ));
    }

    #[test]
    fn truncate_output_passthrough_when_within_limit() {
        let receipt = temp_receipt("passthrough");
        let text = "short output";
        let res = truncate_output_to_receipt(text, 128, &receipt).unwrap();
        assert_eq!(res, text);
        assert!(!receipt.exists());
    }

    #[test]
    fn truncate_output_writes_receipt_and_strictly_respects_max_bytes() {
        let receipt = temp_receipt("utf8");
        // Multi-byte UTF-8 characters (4-byte emoji + 3-byte CJK)
        let body = format!("{}{}", "🚀".repeat(120), "漢".repeat(120));

        for max_bytes in [32, 120, 220, 260, 400] {
            let summary = truncate_output_to_receipt(&body, max_bytes, &receipt).unwrap();
            assert!(
                summary.len() <= max_bytes,
                "expected len {} <= max_bytes {max_bytes}: {summary:?}",
                summary.len()
            );
            assert!(receipt.exists());
            assert_eq!(fs::read_to_string(&receipt).unwrap(), body);
        }

        let summary = truncate_output_to_receipt(&body, 320, &receipt).unwrap();
        assert!(summary.len() <= 320);
        assert!(summary.contains("truncated"));
        assert!(summary.contains(&receipt.display().to_string()));
        assert!(summary.starts_with("🚀"));
        assert!(summary.ends_with("漢"));

        if let Some(dir) = receipt.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn round2_blocks_newline_chaining_quoted_args_backslash_eval_and_redir_bypasses() {
        let cfg = SafeguardsConfig::default();

        // 1. Newline / CRLF command chaining bypasses
        for cmd in [
            "echo ok\nrm -rf /",
            "echo ok\nrm -fr /",
            "echo ok\r\ngit push --force origin main",
            "echo ok\r\ngit push -f origin main",
            "echo ok\n/usr/local/bin/npm publish",
            "echo $(\necho hi\nrm -fr /\n)",
            "echo \"$(rm -fr /)\"",
            "echo \"`git push -f`\"",
        ] {
            assert!(
                matches!(check_command(cmd, &cfg), SafeguardDecision::Deny(_)),
                "expected Deny for multi-line/subst command: {cmd:?}"
            );
        }

        // Confirm commands after newline
        for cmd in [
            "echo ok\ngit push origin feat",
            "echo ok\r\ngit -C /repo push origin feat",
            "cd /repo\ngit reset --hard HEAD~1",
        ] {
            assert!(
                matches!(check_command(cmd, &cfg), SafeguardDecision::Confirm(_)),
                "expected Confirm for multi-line command: {cmd:?}"
            );
        }

        // 2. Quoted binary / argument bypasses
        for cmd in [
            "rm -rf \"/\"",
            "rm -fr '/'",
            "\"rm\" -rf /",
            "'npm' publish",
            "git push \"--force\"",
            "git push '-f' origin main",
            "bash -lc \"echo ok\nrm -fr '/'\"",
            "eval rm -fr /",
            "eval \"echo ok; git push -f\"",
            "\\rm -rf /",
            "\\git push --force",
            "rm -rf \\\n /",
            "rm -rf \\\r\n/",
        ] {
            assert!(
                matches!(check_command(cmd, &cfg), SafeguardDecision::Deny(_)),
                "expected Deny for quoted/escaped/eval bypass: {cmd:?}"
            );
        }

        assert!(
            matches!(
                check_command("git \"reset\" \"--hard\" HEAD~1", &cfg),
                SafeguardDecision::Confirm(_)
            ),
            "expected Confirm for quoted git reset --hard"
        );

        // 3. No-space redirection & brace-expansion denied path bypasses
        for cmd in [
            "cat<.env",
            "tee>.env.local",
            "grep SECRET<certs/server.pem",
            "cat {.env,README.md}",
        ] {
            assert!(
                matches!(check_command(cmd, &cfg), SafeguardDecision::Deny(_)),
                "expected Deny for denied-path redirection bypass: {cmd:?}"
            );
        }

        // 4. Benign commands still allowed
        assert_eq!(
            check_command("echo ok\nrm -rf /tmp/yylo-safe-dir", &cfg),
            SafeguardDecision::Allow
        );
        assert_eq!(
            check_command("echo ok\ncargo test --all-targets", &cfg),
            SafeguardDecision::Allow
        );
    }

    #[test]
    fn round2_truncate_output_tiny_max_bytes_with_multibyte_utf8_never_panics() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("yylo-safe-🚀-{}-{nanos}", std::process::id()));
        let receipt = dir.join("receipt-漢.txt");
        let body = format!("{}{}", "🚀".repeat(50), "漢".repeat(50));

        for max_bytes in 0..=64 {
            let res = truncate_output_to_receipt(&body, max_bytes, &receipt).unwrap();
            assert!(
                res.len() <= max_bytes,
                "len {} > max_bytes {max_bytes}: {res:?}",
                res.len()
            );
            assert!(std::str::from_utf8(res.as_bytes()).is_ok());
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
