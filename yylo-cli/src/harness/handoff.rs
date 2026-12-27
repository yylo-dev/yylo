use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::types::Harness;

const TAIL_WINDOW_BYTES: u64 = 32_768;
const MAX_TAIL_WINDOW_BYTES: u64 = 262_144;
const MAX_TURNS: usize = 10;

/// Extract recent user/assistant turns from the tail of a Pi or Codex JSONL session file.
///
/// Seeks to `max(0, file_len - 32768)` (expanding once up to a bounded 256 KiB cap only if
/// the trailing entry itself exceeded 32 KiB) so runtime stays O(1) regardless of file size.
/// Drops partial first lines on raw bytes before UTF-8 decoding, redacts secrets/URLs/PEM/JWT,
/// deduplicates consecutive identical turns, and caps output at a UTF-8 char boundary `<= max_bytes`.
pub fn extract_handoff_tail(session_path: &Path, max_bytes: usize) -> Result<String, String> {
    if max_bytes == 0 {
        return Ok(String::new());
    }

    let mut file = File::open(session_path)
        .map_err(|e| format!("failed to open session file {}: {e}", session_path.display()))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("failed to stat session file {}: {e}", session_path.display()))?
        .len();
    if file_len == 0 {
        return Ok(String::new());
    }

    let mut window = TAIL_WINDOW_BYTES;
    loop {
        let seek_pos = file_len.saturating_sub(window);
        let turns = extract_turns_from_offset(&mut file, session_path, file_len, seek_pos)?;
        if !turns.is_empty() || seek_pos == 0 || window >= MAX_TAIL_WINDOW_BYTES {
            if turns.is_empty() {
                return Ok(String::new());
            }
            let start = turns.len().saturating_sub(MAX_TURNS);
            return Ok(pack_recent_turns(&turns[start..], max_bytes));
        }
        window = (window * 4).min(MAX_TAIL_WINDOW_BYTES);
    }
}

fn extract_turns_from_offset(
    file: &mut File,
    session_path: &Path,
    file_len: u64,
    seek_pos: u64,
) -> Result<Vec<String>, String> {
    file.seek(SeekFrom::Start(seek_pos))
        .map_err(|e| format!("failed to seek session file {}: {e}", session_path.display()))?;

    let mut buf = Vec::with_capacity((file_len - seek_pos) as usize);
    file.read_to_end(&mut buf)
        .map_err(|e| format!("failed to read session tail {}: {e}", session_path.display()))?;

    // Drop the potentially truncated first line (and any split multi-byte UTF-8 sequence)
    // on raw bytes BEFORE UTF-8 decoding, since 0x0A never occurs inside a multi-byte char.
    let byte_slice: &[u8] = if seek_pos > 0 {
        match buf.iter().position(|&b| b == b'\n') {
            Some(idx) => &buf[idx + 1..],
            None => return Ok(Vec::new()),
        }
    } else {
        &buf
    };

    let raw = String::from_utf8_lossy(byte_slice);
    let mut turns: Vec<String> = Vec::new();
    let mut prev_turn_key: Option<(&'static str, String)> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        if let Some((role, text)) = parse_jsonl_turn(trimmed) {
            // Redact multi-line PEM private key blocks BEFORE collapsing whitespace.
            let pem_redacted = redact_pem_blocks(&text);
            let compacted = collapse_whitespace(&pem_redacted);
            if compacted.is_empty() {
                continue;
            }
            let redacted = redact_secrets(&compacted);

            // Deduplicate consecutive identical (role, text) turns (e.g. Codex event_msg + response_item).
            if prev_turn_key
                .as_ref()
                .is_some_and(|(pr, pt)| *pr == role && pt == &redacted)
            {
                continue;
            }
            prev_turn_key = Some((role, redacted.clone()));
            turns.push(format!("[{role}] {redacted}"));
        }
    }

    Ok(turns)
}

const HEAD_ACP_SCAN_BYTES: u64 = 65_536;

/// Extracts the latest real Antigravity ACP conversation ID recorded by `antigravity.js`
/// (`{"type":"custom","customType":"yylo-antigravity-session","data":{"sessionId":"..."}}`)
/// from a Pi JSONL session file using strictly O(1) bounded I/O.
///
/// Checks the trailing 256 KiB first (for `/new` or session switches near EOF); if absent on a
/// large session file, falls back to the initial 64 KiB head where `antigravity.js` writes the
/// initial `yylo-antigravity-session` entry right after line 1.
pub(crate) fn extract_antigravity_acp_session_id(session_path: &Path) -> Option<String> {
    let mut file = File::open(session_path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len == 0 {
        return None;
    }

    let seek_pos = file_len.saturating_sub(MAX_TAIL_WINDOW_BYTES);
    file.seek(SeekFrom::Start(seek_pos)).ok()?;
    let mut tail_buf = Vec::with_capacity((file_len - seek_pos) as usize);
    file.read_to_end(&mut tail_buf).ok()?;
    let tail_slice = if seek_pos > 0 {
        tail_buf
            .iter()
            .position(|&b| b == b'\n')
            .map(|idx| &tail_buf[idx + 1..])
            .unwrap_or(&[])
    } else {
        &tail_buf
    };
    if let Some(found) = scan_acp_session_id_in_bytes(tail_slice) {
        return Some(found);
    }

    // Tail window didn't cover the beginning of the file; inspect the initial 64 KiB head.
    if seek_pos > 0 {
        file.seek(SeekFrom::Start(0)).ok()?;
        let head_len = file_len.min(HEAD_ACP_SCAN_BYTES) as usize;
        let mut head_buf = vec![0u8; head_len];
        let n = file.read(&mut head_buf).ok()?;
        head_buf.truncate(n);
        let head_slice = if (n as u64) < file_len {
            head_buf
                .iter()
                .rposition(|&b| b == b'\n')
                .map(|idx| &head_buf[..idx])
                .unwrap_or(&head_buf)
        } else {
            &head_buf
        };
        return scan_acp_session_id_in_bytes(head_slice);
    }

    None
}

fn scan_acp_session_id_in_bytes(slice: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(slice);
    let mut found: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.contains("yylo-antigravity-session") {
            continue;
        }
        if let Some(root) = parse_json(trimmed) {
            if root.get("type").and_then(JsonVal::as_str) == Some("custom")
                && root.get("customType").and_then(JsonVal::as_str)
                    == Some("yylo-antigravity-session")
            {
                if let Some(sid) = root
                    .get("data")
                    .and_then(|d| d.get("sessionId"))
                    .and_then(JsonVal::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    found = Some(sid.to_string());
                }
            }
        }
    }
    found
}

const HANDOFF_GROUND_TRUTH_MAX_LINES: usize = 5;
const HANDOFF_GROUND_TRUTH_MAX_BYTES: usize = 350;

/// Collect a fast, bounded ground-truth Git working-tree summary for `cwd`.
///
/// Runs `git -C <cwd> status --short` and `git -C <cwd> diff --stat` with all
/// inherited `GIT_*` override variables cleared. Returns `None` if `cwd` is not
/// inside a Git repository, if `git` fails, or if the working tree is clean.
/// Output is strictly capped to `<= 5` lines and `<= 350` bytes at a UTF-8 boundary.
pub fn collect_git_ground_truth(cwd: &Path) -> Option<String> {
    if crate::git::discover_project(cwd).git_common_dir.is_none() {
        return None;
    }

    let status_out = clean_git_cmd(cwd)
        .args(["-c", "core.quotePath=false", "status", "--short"])
        .output()
        .ok()?;
    if !status_out.status.success() {
        return None;
    }

    let status_text = String::from_utf8_lossy(&status_out.stdout);
    let status_lines: Vec<String> = status_text
        .lines()
        .map(sanitize_ground_truth_line)
        .filter(|l| !l.trim().is_empty())
        .collect();

    let diff_summary: Option<String> = clean_git_cmd(cwd)
        .args(["-c", "core.quotePath=false", "diff", "--no-ext-diff", "--stat"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let text = String::from_utf8_lossy(&o.stdout);
            text.lines()
                .rev()
                .map(sanitize_ground_truth_line)
                .map(|l| l.trim().to_string())
                .find(|l| !l.is_empty())
        });

    if status_lines.is_empty() && diff_summary.is_none() {
        return None;
    }

    let mut out_lines: Vec<String> = Vec::with_capacity(HANDOFF_GROUND_TRUTH_MAX_LINES);
    let max_status_slots = if diff_summary.is_some() {
        HANDOFF_GROUND_TRUTH_MAX_LINES - 1
    } else {
        HANDOFF_GROUND_TRUTH_MAX_LINES
    };

    if status_lines.len() <= max_status_slots {
        for line in &status_lines {
            out_lines.push(line.clone());
        }
    } else {
        let keep = max_status_slots.saturating_sub(1);
        for line in status_lines.iter().take(keep) {
            out_lines.push(line.clone());
        }
        let remaining = status_lines.len() - keep;
        out_lines.push(format!("... (+{remaining} more)"));
    }

    if let Some(summary) = diff_summary {
        if out_lines.len() < HANDOFF_GROUND_TRUTH_MAX_LINES {
            out_lines.push(format!("diff: {summary}"));
        }
    }

    let joined = redact_secrets(&out_lines.join("\n"));
    if joined.trim().is_empty() {
        return None;
    }
    Some(truncate_utf8_with_ellipsis(
        &joined,
        HANDOFF_GROUND_TRUTH_MAX_BYTES,
    ))
}

/// Strips ANSI CSI/OSC escape sequences and ASCII control characters from a single ground-truth line.
fn sanitize_ground_truth_line(line: &str) -> String {
    let trimmed = line.trim_end();
    let bytes = trimmed.as_bytes();
    let mut out = String::with_capacity(trimmed.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            }
            continue;
        }
        let ch = trimmed[i..].chars().next().unwrap();
        i += ch.len_utf8();
        if ch.is_control() {
            if ch == '\t' {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn clean_git_cmd(cwd: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(cwd);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

/// Build a compact handoff prompt prepending extracted tail context (and bounded Git
/// ground-truth repo state when dirty) from the prior harness.
#[cfg(test)]
pub(crate) fn build_handoff_prompt(
    from_harness: Harness,
    tail: &str,
    user_prompt: Option<&str>,
) -> Option<String> {
    let cwd = std::env::current_dir().ok();
    build_handoff_prompt_with_cwd(from_harness, tail, user_prompt, cwd.as_deref())
}

pub(crate) fn build_handoff_prompt_with_cwd(
    from_harness: Harness,
    tail: &str,
    user_prompt: Option<&str>,
    cwd: Option<&Path>,
) -> Option<String> {
    let clean_tail = tail.trim();
    if clean_tail.is_empty() {
        return user_prompt.map(|s| s.to_string());
    }

    let mut out = format!("[YYLO cross-harness handoff from {}]\n", from_harness.as_str());
    if let Some(git_state) = cwd.and_then(collect_git_ground_truth) {
        out.push_str("Repo ground truth:\n");
        out.push_str(&git_state);
        out.push_str("\n\n");
    }
    out.push_str("Recent conversation context:\n");
    out.push_str(clean_tail);
    out.push('\n');

    match user_prompt.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => {
            out.push_str("\nUser request:\n");
            out.push_str(p);
        }
        None => {
            out.push_str("\nContinue assisting from the context above.");
        }
    }
    Some(out)
}

fn pack_recent_turns(turns: &[String], max_bytes: usize) -> String {
    // Select as many of the newest turns as fit within max_bytes.
    let mut selected: Vec<&str> = Vec::new();
    let mut total_bytes = 0usize;

    for turn in turns.iter().rev() {
        let sep = if selected.is_empty() { 0 } else { 1 };
        let needed = turn.len() + sep;
        if total_bytes + needed <= max_bytes {
            selected.push(turn.as_str());
            total_bytes += needed;
        } else if selected.is_empty() {
            // Even the single newest turn exceeds max_bytes; truncate cleanly at UTF-8 boundary.
            return truncate_utf8_with_ellipsis(turn, max_bytes);
        } else {
            break;
        }
    }

    selected.reverse();
    selected.join("\n")
}

fn truncate_utf8_with_ellipsis(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes <= 3 {
        let end = floor_char_boundary(s, max_bytes);
        return s[..end].to_string();
    }
    let end = floor_char_boundary(s, max_bytes - 3);
    let mut out = String::with_capacity(end + 3);
    out.push_str(&s[..end]);
    out.push_str("...");
    out
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(512));
    let mut prev_ws = true;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Redact multi-line PEM/PGP private key blocks (LF or CRLF) BEFORE whitespace collapsing.
pub(crate) fn redact_pem_blocks(input: &str) -> String {
    const BEGIN_PREFIX: &str = "-----BEGIN ";
    const END_PREFIX: &str = "-----END ";
    const DASHES: &str = "-----";

    if !input.contains(BEGIN_PREFIX) {
        return input.to_string();
    }

    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;

    while let Some(rel_start) = input[cursor..].find(BEGIN_PREFIX) {
        let start = cursor + rel_start;
        let header_slice = &input[start..];
        let header_line_end = header_slice.find('\n').unwrap_or(header_slice.len());
        let header_line = header_slice[..header_line_end].trim_end_matches('\r');

        let is_priv_header = header_line
            .find("PRIVATE KEY")
            .and_then(|pk_pos| {
                header_line[pk_pos..]
                    .find(DASHES)
                    .map(|d| pk_pos + d + DASHES.len())
            });

        if let Some(header_marker_len) = is_priv_header {
            out.push_str(&input[cursor..start]);
            out.push_str("[REDACTED_PRIVATE_KEY]");

            let after_begin = start + header_marker_len;
            let mut search_pos = after_begin;
            let mut found_end = None;
            while let Some(rel_end_prefix) = input[search_pos..].find(END_PREFIX) {
                let end_start = search_pos + rel_end_prefix;
                let end_slice = &input[end_start..];
                let end_line_len = end_slice.find('\n').unwrap_or(end_slice.len());
                let end_line = end_slice[..end_line_len].trim_end_matches('\r');
                if let Some(pk_pos) = end_line.find("PRIVATE KEY") {
                    if let Some(d_pos) = end_line[pk_pos..].find(DASHES) {
                        found_end = Some(end_start + pk_pos + d_pos + DASHES.len());
                        break;
                    }
                }
                search_pos = end_start + END_PREFIX.len();
            }

            if let Some(next_cursor) = found_end {
                cursor = next_cursor;
                continue;
            }
            // Truncated PEM/PGP block without END marker: redact the remainder safely.
            cursor = input.len();
            break;
        } else {
            let advance = start + BEGIN_PREFIX.len();
            out.push_str(&input[cursor..advance]);
            cursor = advance;
        }
    }

    if cursor < input.len() {
        out.push_str(&input[cursor..]);
    }
    out
}

/// Redact secret-like credentials, bearer/basic auth tokens, JWTs, PEM blocks,
/// generic key=value secrets, AWS secrets, and long base64 blobs.
pub(crate) fn redact_secrets(input: &str) -> String {
    let input_owned;
    let input = if input.contains("-----BEGIN ") {
        input_owned = redact_pem_blocks(input);
        input_owned.as_str()
    } else {
        input
    };

    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;

    while i < len {
        // 0. URL userinfo credentials (`https://user:pass@host`, `postgres://:pass@host`)
        if let Some((pass_start, pass_end)) = match_url_credentials(bytes, i) {
            out.push_str(&input[i..pass_start]);
            out.push_str("[REDACTED]");
            i = pass_end;
            continue;
        }

        // 1. Authorization: Basic <token> or Bearer <token> (case-insensitive)
        if let Some((prefix_end, tok_end)) = match_auth_scheme(bytes, i) {
            out.push_str(&input[i..prefix_end]);
            out.push_str("[REDACTED]");
            i = tok_end;
            continue;
        }

        // 2. AWS_SECRET* =/: <value>
        if i + 10 <= len
            && bytes[i..i + 10].eq_ignore_ascii_case(b"aws_secret")
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let mut k = i + 10;
            while k < len && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_') {
                k += 1;
            }
            if let Some((val_start, val_end)) = match_kv_value(bytes, k, 1) {
                out.push_str(&input[i..val_start]);
                out.push_str("[REDACTED]");
                i = val_end;
                continue;
            } else {
                // Bare mention of AWS_SECRET* followed by whitespace and a secret-like token
                let mut val_start = k;
                while val_start < len && (bytes[val_start] == b' ' || bytes[val_start] == b'\t') {
                    val_start += 1;
                }
                let mut val_end = val_start;
                while val_end < len && is_token_char(bytes[val_end]) {
                    val_end += 1;
                }
                if val_end - val_start >= 16 {
                    out.push_str(&input[i..val_start]);
                    out.push_str("[REDACTED]");
                    i = val_end;
                    continue;
                }
            }
        }

        // 3. Generic secret key=value / key: value assignments (api_key, secret, token, password)
        let at_ident_start =
            i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_' || bytes[i - 1] == b'-');
        if at_ident_start && bytes[i].is_ascii_alphabetic() {
            if let Some((val_start, val_end)) = match_generic_secret_kv(bytes, i) {
                out.push_str(&input[i..val_start]);
                out.push_str("[REDACTED]");
                i = val_end;
                continue;
            }
        }

        // 4. Prefixed API keys/tokens and JWTs (must start at token boundary)
        let at_boundary = i == 0 || !is_key_prefix_boundary_blocker(bytes[i - 1]);
        if at_boundary {
            if let Some(end) = match_jwt(bytes, i) {
                out.push_str("[REDACTED_JWT]");
                i = end;
                continue;
            }
            if let Some(end) = match_prefixed_secret(bytes, i) {
                out.push_str("[REDACTED]");
                i = end;
                continue;
            }
        }

        // 5. Long base64 blobs (> 120 contiguous chars of [A-Za-z0-9+/=])
        if is_base64_char(bytes[i]) && (i == 0 || !is_base64_char(bytes[i - 1])) {
            let mut j = i;
            while j < len && is_base64_char(bytes[j]) {
                j += 1;
            }
            if j - i > 120 {
                out.push_str("[REDACTED_BLOB]");
                i = j;
                continue;
            }
        }

        // Advance by one UTF-8 char
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn match_url_credentials(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    // Match `://` where preceded by a URL scheme char (we match starting at `://`).
    let len = bytes.len();
    if i + 3 >= len || &bytes[i..i + 3] != b"://" {
        return None;
    }
    if i == 0 || !bytes[i - 1].is_ascii_alphanumeric() {
        return None;
    }
    let auth_start = i + 3;
    let mut j = auth_start;
    let mut colon_pos: Option<usize> = None;
    while j < len {
        let b = bytes[j];
        if b == b'@' {
            let colon = colon_pos?;
            let pass_start = colon + 1;
            if j > pass_start && !bytes[pass_start..j].starts_with(b"[REDACTED") {
                return Some((pass_start, j));
            }
            return None;
        }
        if b == b':' && colon_pos.is_none() {
            colon_pos = Some(j);
        }
        if b.is_ascii_whitespace()
            || matches!(b, b'/' | b'?' | b'#' | b'"' | b'\'' | b'<' | b'>' | b')' | b']' | b'}')
        {
            return None;
        }
        j += 1;
    }
    None
}

fn match_auth_scheme(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    let len = bytes.len();
    if i > 0 && bytes[i - 1].is_ascii_alphanumeric() {
        return None;
    }

    // `Bearer <token>` (anywhere at word boundary)
    if i + 7 <= len
        && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
        && (bytes[i + 6] == b' ' || bytes[i + 6] == b'\t')
    {
        let mut j = i + 6;
        while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
            j += 1;
        }
        let tok_start = j;
        while j < len && is_token_char(bytes[j]) {
            j += 1;
        }
        if j - tok_start >= 8 {
            return Some((tok_start, j));
        }
    }

    // `Authorization: Basic <token>` (case-insensitive)
    if i + 14 <= len && bytes[i..i + 13].eq_ignore_ascii_case(b"authorization") {
        let mut j = i + 13;
        while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
            j += 1;
        }
        if j < len && (bytes[j] == b':' || bytes[j] == b'=') {
            j += 1;
            while j < len
                && (bytes[j] == b' ' || bytes[j] == b'\t' || bytes[j] == b'"' || bytes[j] == b'\'')
            {
                j += 1;
            }
            if j + 6 <= len
                && bytes[j..j + 5].eq_ignore_ascii_case(b"basic")
                && (bytes[j + 5] == b' ' || bytes[j + 5] == b'\t')
            {
                j += 5;
                while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
                    j += 1;
                }
                let tok_start = j;
                while j < len && is_token_char(bytes[j]) {
                    j += 1;
                }
                if j - tok_start >= 6 {
                    return Some((tok_start, j));
                }
            }
        }
    }

    None
}

fn match_generic_secret_kv(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    let len = bytes.len();
    let mut k = i;
    while k < len && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_' || bytes[k] == b'-') {
        k += 1;
    }
    let key_len = k - i;
    if !(5..=48).contains(&key_len) {
        return None;
    }

    let key_norm: String = bytes[i..k]
        .iter()
        .map(|&b| {
            let c = (b as char).to_ascii_lowercase();
            if c == '-' { '_' } else { c }
        })
        .collect();
    let is_sensitive_key = matches!(
        key_norm.as_str(),
        "api_key"
            | "apikey"
            | "secret"
            | "token"
            | "password"
            | "passwd"
            | "client_secret"
            | "access_token"
            | "refresh_token"
            | "private_key"
            | "auth_token"
    ) || key_norm.ends_with("_api_key")
        || key_norm.ends_with("_apikey")
        || key_norm.ends_with("_secret")
        || key_norm.ends_with("_token")
        || key_norm.ends_with("_password")
        || key_norm.ends_with("_private_key");

    if !is_sensitive_key {
        return None;
    }

    let (val_start, val_end) = match_kv_value(bytes, k, 6)?;
    // Skip values that are already redacted placeholders.
    if bytes[val_start..val_end].starts_with(b"[REDACTED") {
        return None;
    }
    Some((val_start, val_end))
}

fn match_kv_value(bytes: &[u8], after_key: usize, min_len: usize) -> Option<(usize, usize)> {
    let len = bytes.len();
    let mut sep = after_key;
    while sep < len && (bytes[sep] == b' ' || bytes[sep] == b'\t') {
        sep += 1;
    }
    // Also support JSON-quoted key `"password": "..."` where `"` precedes `:`
    if sep < len && (bytes[sep] == b'"' || bytes[sep] == b'\'') {
        sep += 1;
        while sep < len && (bytes[sep] == b' ' || bytes[sep] == b'\t') {
            sep += 1;
        }
    }
    if sep >= len || (bytes[sep] != b'=' && bytes[sep] != b':') {
        return None;
    }
    // Do not treat `==` equality comparisons as secret assignments.
    if bytes[sep] == b'=' && bytes.get(sep + 1) == Some(&b'=') {
        return None;
    }

    // Handle typed variable assignments such as:
    //   `const API_KEY: &str = "secret123"`
    //   `const api_key: string = "secret123"`
    //   `api_key: str = "secret123"`
    //   `let api_key: Option<String> = "secret123"`
    if bytes[sep] == b':' {
        if let Some(eq_pos) = find_typed_assignment_eq(bytes, sep + 1) {
            sep = eq_pos;
        }
    }

    sep += 1;
    while sep < len
        && (bytes[sep] == b' ' || bytes[sep] == b'\t' || bytes[sep] == b'"' || bytes[sep] == b'\'')
    {
        sep += 1;
    }
    let val_start = sep;
    let mut val_end = val_start;
    while val_end < len
        && !bytes[val_end].is_ascii_whitespace()
        && !matches!(
            bytes[val_end],
            b'"' | b'\'' | b',' | b';' | b'}' | b']' | b')' | b'&' | b'#'
        )
    {
        val_end += 1;
    }
    if val_end - val_start >= min_len {
        Some((val_start, val_end))
    } else {
        None
    }
}

/// If `bytes[after_colon..]` starts with an unquoted type annotation (e.g. `&str`, `string`,
/// `Option<String>`, `str`) followed by `=` (and not `==`), returns the byte offset of `=`.
fn find_typed_assignment_eq(bytes: &[u8], after_colon: usize) -> Option<usize> {
    let len = bytes.len();
    let mut j = after_colon;
    while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
        j += 1;
    }
    if j >= len || bytes[j] == b'"' || bytes[j] == b'\'' {
        return None;
    }
    let type_start = j;
    while j < len && j - type_start <= 48 {
        let b = bytes[j];
        if b == b' ' || b == b'\t' || b == b'=' {
            break;
        }
        let is_type_char = b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'&' | b'<' | b'>' | b'[' | b']' | b'|' | b'?' | b'.' | b':');
        if !is_type_char {
            return None;
        }
        j += 1;
    }
    if j == type_start {
        return None;
    }
    let had_ws_before_eq = j < len && (bytes[j] == b' ' || bytes[j] == b'\t');
    while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
        j += 1;
    }
    if j < len && bytes[j] == b'=' && bytes.get(j + 1) != Some(&b'=') {
        let mut after_eq = j + 1;
        while after_eq < len && (bytes[after_eq] == b' ' || bytes[after_eq] == b'\t') {
            after_eq += 1;
        }
        let quoted_rhs = after_eq < len && (bytes[after_eq] == b'"' || bytes[after_eq] == b'\'');
        if had_ws_before_eq || quoted_rhs {
            return Some(j);
        }
    }
    None
}

fn match_jwt(bytes: &[u8], i: usize) -> Option<usize> {
    let rest = &bytes[i..];
    if !rest.starts_with(b"eyJ") {
        return None;
    }
    let mut j = i;
    let mut seg_lens = [0usize; 3];
    let mut seg = 0usize;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'.' {
            if seg == 2 || seg_lens[seg] < 4 {
                return None;
            }
            seg += 1;
            j += 1;
            continue;
        }
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            seg_lens[seg] += 1;
            j += 1;
        } else {
            break;
        }
    }
    if seg == 2 && seg_lens[0] >= 4 && seg_lens[1] >= 4 && seg_lens[2] >= 4 {
        Some(j)
    } else {
        None
    }
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=' | b'~')
}

fn is_base64_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')
}

fn is_key_prefix_boundary_blocker(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn match_prefixed_secret(bytes: &[u8], i: usize) -> Option<usize> {
    let rest = &bytes[i..];
    let (prefix_len, min_tail, allow_dash_underscore) = if rest.starts_with(b"sk-") {
        (3, 12, true)
    } else if rest.starts_with(b"ghp_")
        || rest.starts_with(b"gho_")
        || rest.starts_with(b"ghu_")
        || rest.starts_with(b"ghs_")
        || rest.starts_with(b"ghr_")
        || rest.starts_with(b"npm_")
    {
        (4, 12, false)
    } else if rest.starts_with(b"github_pat_") {
        (11, 12, true)
    } else if rest.starts_with(b"glpat-") {
        (6, 12, true)
    } else if rest.len() >= 5
        && rest.starts_with(b"xox")
        && matches!(rest[3], b'b' | b'p' | b'o' | b'r')
        && rest[4] == b'-'
    {
        (5, 10, true)
    } else if rest.starts_with(b"AIza") {
        (4, 16, true)
    } else if rest.starts_with(b"AKIA") || rest.starts_with(b"ASIA") {
        (4, 16, false)
    } else {
        return None;
    };

    let mut j = i + prefix_len;
    while j < bytes.len() {
        let b = bytes[j];
        let ok = b.is_ascii_alphanumeric() || (allow_dash_underscore && (b == b'-' || b == b'_'));
        if !ok {
            break;
        }
        j += 1;
    }

    if j - (i + prefix_len) >= min_tail {
        Some(j)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency JSON parser for JSONL session entries
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) enum JsonVal {
    Null,
    Bool(bool),
    Num,
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(Vec<(String, JsonVal)>),
}

impl JsonVal {
    pub(crate) fn get(&self, key: &str) -> Option<&JsonVal> {
        match self {
            JsonVal::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            JsonVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub(crate) fn as_bool(&self) -> Option<bool> {
        match self {
            JsonVal::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub(crate) fn as_arr(&self) -> Option<&[JsonVal]> {
        match self {
            JsonVal::Arr(v) => Some(v.as_slice()),
            _ => None,
        }
    }
}

pub(crate) fn parse_json(input: &str) -> Option<JsonVal> {
    let mut parser = JsonParser::new(input);
    let val = parser.parse_value()?;
    Some(val)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn parse_value(&mut self) -> Option<JsonVal> {
        self.skip_ws();
        if self.depth > 64 || self.pos >= self.bytes.len() {
            return None;
        }
        match self.bytes[self.pos] {
            b'{' => self.parse_obj(),
            b'[' => self.parse_arr(),
            b'"' => self.parse_str().map(JsonVal::Str),
            b't' => self.consume_lit(b"true", JsonVal::Bool(true)),
            b'f' => self.consume_lit(b"false", JsonVal::Bool(false)),
            b'n' => self.consume_lit(b"null", JsonVal::Null),
            b'-' | b'0'..=b'9' => self.parse_num(),
            _ => None,
        }
    }

    fn consume_lit(&mut self, lit: &[u8], val: JsonVal) -> Option<JsonVal> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Some(val)
        } else {
            None
        }
    }

    fn parse_num(&mut self) -> Option<JsonVal> {
        let start = self.pos;
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'-' {
            self.pos += 1;
        }
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'.' {
            self.pos += 1;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        if self.pos < self.bytes.len()
            && (self.bytes[self.pos] == b'e' || self.bytes[self.pos] == b'E')
        {
            self.pos += 1;
            if self.pos < self.bytes.len()
                && (self.bytes[self.pos] == b'+' || self.bytes[self.pos] == b'-')
            {
                self.pos += 1;
            }
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        if self.pos > start {
            Some(JsonVal::Num)
        } else {
            None
        }
    }

    fn parse_str(&mut self) -> Option<String> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Some(out);
            }
            if b == b'\\' {
                self.pos += 1;
                if self.pos >= self.bytes.len() {
                    return None;
                }
                let esc = self.bytes[self.pos];
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            let saved_pos = self.pos;
                            if self.pos + 6 <= self.bytes.len()
                                && self.bytes[self.pos] == b'\\'
                                && self.bytes[self.pos + 1] == b'u'
                            {
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    let cp = 0x10000
                                        + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                    if let Some(ch) = char::from_u32(cp) {
                                        out.push(ch);
                                    }
                                } else {
                                    // Lone high surrogate followed by non-low escape: rewind so next loop parses it.
                                    self.pos = saved_pos;
                                }
                            }
                        } else if let Some(ch) = char::from_u32(code as u32) {
                            out.push(ch);
                        }
                    }
                    _ => return None,
                }
            } else {
                let start = self.pos;
                while self.pos < self.bytes.len()
                    && self.bytes[self.pos] != b'"'
                    && self.bytes[self.pos] != b'\\'
                {
                    self.pos += 1;
                }
                let chunk = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
                out.push_str(chunk);
            }
        }
        None
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        if self.pos + 4 > self.bytes.len() {
            return None;
        }
        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4]).ok()?;
        let val = u16::from_str_radix(hex, 16).ok()?;
        self.pos += 4;
        Some(val)
    }

    fn parse_arr(&mut self) -> Option<JsonVal> {
        self.pos += 1;
        self.depth += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            self.depth -= 1;
            return Some(JsonVal::Arr(items));
        }
        loop {
            let v = self.parse_value()?;
            items.push(v);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => {
                    self.pos += 1;
                }
                Some(&b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Some(JsonVal::Arr(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_obj(&mut self) -> Option<JsonVal> {
        self.pos += 1;
        self.depth += 1;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Some(JsonVal::Obj(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_str()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return None;
            }
            self.pos += 1;
            let val = self.parse_value()?;
            entries.push((key, val));
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => {
                    self.pos += 1;
                }
                Some(&b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Some(JsonVal::Obj(entries));
                }
                _ => return None,
            }
        }
    }
}

fn parse_jsonl_turn(line: &str) -> Option<(&'static str, String)> {
    let root = parse_json(line)?;
    let entry_type = root.get("type").and_then(JsonVal::as_str);

    // 1. Pi format: {"type":"message","message":{"role":"user"|"assistant","content":...}}
    if entry_type == Some("message") {
        if let Some(msg) = root.get("message") {
            let role = normalize_role(msg.get("role").and_then(JsonVal::as_str)?)?;
            let text = extract_content_text(msg.get("content")?)?;
            return Some((role, text));
        }
    }

    // 2. Codex response_item: {"type":"response_item","payload":{"type":"message","role":"...","content":[...]}}
    if entry_type == Some("response_item") {
        if let Some(payload) = root.get("payload") {
            if payload.get("type").and_then(JsonVal::as_str) == Some("message") {
                let role = normalize_role(payload.get("role").and_then(JsonVal::as_str)?)?;
                let text = extract_content_text(payload.get("content")?)?;
                return Some((role, text));
            }
        }
    }

    // 3. Codex event_msg: {"type":"event_msg","payload":{"type":"user_message"|"agent_message","message":"..."}}
    if entry_type == Some("event_msg") {
        if let Some(payload) = root.get("payload") {
            let role = match payload.get("type").and_then(JsonVal::as_str) {
                Some("user_message") => "user",
                Some("agent_message") => "assistant",
                _ => return None,
            };
            if let Some(msg) = payload.get("message").and_then(JsonVal::as_str) {
                if !msg.trim().is_empty() {
                    return Some((role, msg.to_string()));
                }
            }
        }
    }

    // 4. Generic flat format: {"role":"user"|"assistant","content":...}
    if let (Some(role_raw), Some(content)) = (
        root.get("role").and_then(JsonVal::as_str),
        root.get("content"),
    ) {
        let role = normalize_role(role_raw)?;
        let text = extract_content_text(content)?;
        return Some((role, text));
    }

    None
}

fn normalize_role(role: &str) -> Option<&'static str> {
    match role {
        "user" => Some("user"),
        "assistant" => Some("assistant"),
        _ => None,
    }
}

fn extract_content_text(val: &JsonVal) -> Option<String> {
    if let Some(s) = val.as_str() {
        return if s.trim().is_empty() {
            None
        } else {
            Some(s.to_string())
        };
    }
    if let Some(arr) = val.as_arr() {
        let mut parts = Vec::new();
        for item in arr {
            let part_type = item.get("type").and_then(JsonVal::as_str);
            let is_text_block = matches!(
                part_type,
                Some("text" | "input_text" | "output_text") | None
            );
            if is_text_block {
                if let Some(t) = item.get("text").and_then(JsonVal::as_str) {
                    if !t.trim().is_empty() {
                        parts.push(t);
                    }
                }
            }
        }
        if !parts.is_empty() {
            return Some(parts.join(" "));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_file(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("yylo_handoff_{name}_{nanos}.jsonl"))
    }

    #[test]
    fn extracts_pi_jsonl_and_ignores_system_messages() {
        let path = temp_file("pi");
        let content = concat!(
            "{\"type\":\"session\",\"id\":\"s1\"}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"system\",\"content\":\"secret sys\"}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"Fix the parser\"}]}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Updated src/parser.rs\"}]}}\n",
        );
        fs::write(&path, content).unwrap();

        let tail = extract_handoff_tail(&path, 2048).unwrap();
        let _ = fs::remove_file(&path);

        assert!(!tail.contains("secret sys"));
        assert!(tail.contains("[user] Fix the parser"));
        assert!(tail.contains("[assistant] Updated src/parser.rs"));
    }

    #[test]
    fn extracts_and_deduplicates_codex_event_msg_and_response_item_pairs() {
        let path = temp_file("codex_dedup");
        let content = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"c1\",\"cwd\":\"/tmp\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"developer\",\"content\":[{\"type\":\"input_text\",\"text\":\"dev prompt\"}]}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"Run tests\"}]}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"Run tests\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"All 12 tests passed\"}]}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"agent_message\",\"message\":\"All 12 tests passed\"}}\n",
        );
        fs::write(&path, content).unwrap();

        let tail = extract_handoff_tail(&path, 2048).unwrap();
        let _ = fs::remove_file(&path);

        assert!(!tail.contains("dev prompt"));
        assert_eq!(tail.matches("[user] Run tests").count(), 1);
        assert_eq!(tail.matches("[assistant] All 12 tests passed").count(), 1);
    }

    #[test]
    fn seeks_tail_on_large_file_o1() {
        let path = temp_file("large");
        let mut big = String::new();
        for i in 0..800 {
            big.push_str(&format!(
                "{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"old entry {i:04} padding padding padding padding padding padding padding\"}}}}\n"
            ));
        }
        big.push_str("{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"final question\"}}\n");
        big.push_str("{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"final answer\"}}\n");
        fs::write(&path, &big).unwrap();

        let tail = extract_handoff_tail(&path, 2048).unwrap();
        let _ = fs::remove_file(&path);

        assert!(tail.contains("[user] final question"));
        assert!(tail.contains("[assistant] final answer"));
        assert!(!tail.contains("old entry 0000"));
    }

    #[test]
    fn redacts_pem_jwt_basic_auth_kv_and_extended_prefixes() {
        let long_b64 = "A".repeat(130);
        let pem = "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA12345\nline2secret\n-----END RSA PRIVATE KEY-----\nafter";
        let pem_out = redact_pem_blocks(pem);
        assert!(!pem_out.contains("MIIEpAIBAAKCAQEA12345"));
        assert!(pem_out.contains("[REDACTED_PRIVATE_KEY]"));
        assert!(pem_out.contains("before"));
        assert!(pem_out.contains("after"));

        // Synthetic secret fixtures constructed dynamically so static secret scanners do not false-alert.
        let tok_ant = ["sk-ant-", "api03-1234567890abcdef"].concat();
        let tok_ghp = ["ghp_", "1234567890abcdef1234"].concat();
        let tok_ghs = ["ghs_", "abcdef1234567890"].concat();
        let tok_ghr = ["ghr_", "abcdef1234567890"].concat();
        let tok_aiza = ["AIza", "SyA1234567890abcdef12345"].concat();
        let tok_asia = ["ASIA", "IOSFODNN7EXAMPLE"].concat();
        let tok_slack = ["xoxb", "-1234567890-abcdef"].concat();
        let tok_npm = ["npm_", "1234567890abcdef"].concat();
        let tok_gl = ["glpat-", "abcdef1234567890"].concat();
        let auth_hdr = ["Authorization: ", "Basic ", "dXNlcjpwYXNzd29yZA=="].concat();
        let bearer_hdr = ["Bearer ", "tok_abcdef123456"].concat();
        let jwt_tok = ["eyJhbGciOiJIUzI1NiJ9", ".eyJzdWIiOiIxMjM0In0.", "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"].concat();
        let kv_api = ["api_key", "=", "mySuperSecret123"].concat();
        let kv_pw = ["password", "=\"", "hunter2222\""].concat();
        let kv_aws = ["AWS_SECRET_ACCESS_KEY", "=", "wJalrXUtnFEMI/K7MDENG"].concat();
        let input = format!(
            "{tok_ant} {tok_ghp} {tok_ghs} {tok_ghr} \
             {tok_aiza} {tok_asia} {tok_slack} {tok_npm} \
             {tok_gl} {auth_hdr} {bearer_hdr} \
             jwt={jwt_tok} \
             {kv_api} {kv_pw} {kv_aws} blob={long_b64}"
        );
        let redacted = redact_secrets(&input);

        for secret in [
            tok_ant.as_str(),
            tok_ghp.as_str(),
            tok_ghs.as_str(),
            tok_ghr.as_str(),
            tok_aiza.as_str(),
            tok_asia.as_str(),
            tok_slack.as_str(),
            tok_npm.as_str(),
            tok_gl.as_str(),
            "dXNlcjpwYXNzd29yZA==",
            "tok_abcdef123456",
            "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            "mySuperSecret123",
            "hunter2222",
            "wJalrXUtnFEMI",
            long_b64.as_str(),
        ] {
            assert!(
                !redacted.contains(secret),
                "expected secret {secret:?} to be redacted in: {redacted}"
            );
        }
        assert!(redacted.contains("Authorization: Basic [REDACTED]"));
        assert!(redacted.contains("Bearer [REDACTED]"));
        assert!(redacted.contains("[REDACTED_JWT]"));
        assert!(redacted.contains("[REDACTED_BLOB]"));
    }

    #[test]
    fn caps_output_at_utf8_char_boundary() {
        let path = temp_file("utf8");
        let text = "こんにちは世界".repeat(40);
        let line = format!(
            "{{\"type\":\"message\",\"message\":{{\"role\":\"assistant\",\"content\":\"{text}\"}}}}\n"
        );
        fs::write(&path, line).unwrap();

        let tail = extract_handoff_tail(&path, 50).unwrap();
        let _ = fs::remove_file(&path);

        assert!(tail.len() <= 50);
        assert!(std::str::from_utf8(tail.as_bytes()).is_ok());
    }

    #[test]
    fn redacts_url_credentials_and_handles_oversized_trailing_entry_and_utf8_seek() {
        let redacted = redact_secrets(
            "clone https://alice:SuperSecretPass123@github.com/org/repo.git and postgres://admin:p4ssw0rd@db.internal:5432/prod and redis://:cacheSecret@127.0.0.1:6379",
        );
        assert!(!redacted.contains("SuperSecretPass123"), "{redacted}");
        assert!(!redacted.contains("p4ssw0rd"), "{redacted}");
        assert!(!redacted.contains("cacheSecret"), "{redacted}");
        assert!(redacted.contains("https://alice:[REDACTED]@github.com/org/repo.git"), "{redacted}");
        assert!(redacted.contains("postgres://admin:[REDACTED]@db.internal:5432/prod"), "{redacted}");
        assert!(redacted.contains("redis://:[REDACTED]@127.0.0.1:6379"), "{redacted}");

        // Large trailing tool entry (> 32 KiB) preceded by valid UTF-8 turns must still extract context
        let path = temp_file("oversized_tail");
        let mut content = String::new();
        content.push_str(&format!(
            "{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"Fix {} bug\"}}}}\n",
            "🚀".repeat(20)
        ));
        content.push_str("{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"Patched the parser\"}}\n");
        let giant_tool = "x".repeat(40_000);
        content.push_str(&format!(
            "{{\"type\":\"tool_result\",\"output\":\"{giant_tool}\"}}\n"
        ));
        fs::write(&path, &content).unwrap();

        let tail = extract_handoff_tail(&path, 2048).unwrap();
        let _ = fs::remove_file(&path);
        assert!(tail.contains("Patched the parser"), "expected turn before >32KB tool entry: {tail}");
    }

    #[test]
    fn round2_redacts_query_string_and_hyphenated_headers_crlf_pem_and_large_ygl_acp_head() {
        // 1. Query-string secrets preserve non-secret params and redact ALL secret params cleanly
        let url_out = redact_secrets(
            "fetch https://api.example.com/v1?api_key=superSecretKey9&page=2&access_token=tokSecret888#done",
        );
        assert!(!url_out.contains("superSecretKey9"), "{url_out}");
        assert!(!url_out.contains("tokSecret888"), "{url_out}");
        assert!(
            url_out.contains("?api_key=[REDACTED]&page=2&access_token=[REDACTED]#done"),
            "{url_out}"
        );

        // 2. Hyphenated HTTP header secrets (`X-API-Key`, `X-Auth-Token`, `client-secret`)
        let hdr_out = redact_secrets(
            "X-API-Key: myHeaderKey123 X-Auth-Token: myAuthTok456 client-secret=myClientSec789",
        );
        assert!(!hdr_out.contains("myHeaderKey123"), "{hdr_out}");
        assert!(!hdr_out.contains("myAuthTok456"), "{hdr_out}");
        assert!(!hdr_out.contains("myClientSec789"), "{hdr_out}");
        assert!(hdr_out.contains("X-API-Key: [REDACTED]"), "{hdr_out}");
        assert!(hdr_out.contains("X-Auth-Token: [REDACTED]"), "{hdr_out}");

        // 3. CRLF PEM and PGP private key blocks
        let crlf_pem = "pre\r\n-----BEGIN PGP PRIVATE KEY BLOCK-----\r\nlQOYBGsecret123\r\n-----END PGP PRIVATE KEY BLOCK-----\r\npost";
        let pem_out = redact_pem_blocks(crlf_pem);
        assert!(!pem_out.contains("lQOYBGsecret123"), "{pem_out}");
        assert!(pem_out.contains("[REDACTED_PRIVATE_KEY]"), "{pem_out}");
        assert!(pem_out.contains("pre") && pem_out.contains("post"), "{pem_out}");

        // 4. JsonParser lone high surrogate followed by valid escape must not drop the next char
        let parsed = parse_json(r#"{"s":"a\uD800\u0041b\/c"}"#).unwrap();
        assert_eq!(parsed.get("s").and_then(JsonVal::as_str), Some("aAb/c"));

        // 5. Large `ygl` JSONL (> 300 KiB) where yylo-antigravity-session was written on line 2
        let path = temp_file("large_ygl_acp");
        let mut big = String::new();
        big.push_str("{\"type\":\"session\",\"version\":3,\"id\":\"pi-sid-1\"}\n");
        big.push_str("{\"type\":\"custom\",\"customType\":\"yylo-antigravity-session\",\"data\":{\"sessionId\":\"acp-head-conv-42\"}}\n");
        for i in 0..900 {
            big.push_str(&format!(
                "{{\"type\":\"message\",\"message\":{{\"role\":\"assistant\",\"content\":\"turn {i:04} {}\"}}}}\n",
                "x".repeat(350)
            ));
        }
        assert!(big.len() > 300_000);
        fs::write(&path, &big).unwrap();
        let found = extract_antigravity_acp_session_id(&path);
        let _ = fs::remove_file(&path);
        assert_eq!(found.as_deref(), Some("acp-head-conv-42"));

        // 6. build_handoff_prompt with whitespace-only prompt still emits continuation hint
        let hp = build_handoff_prompt(Harness::Pi, "[user] hi", Some("   ")).unwrap();
        assert!(hp.contains("Continue assisting from the context above."), "{hp}");
    }

    #[test]
    fn collect_git_ground_truth_bounds_lines_and_bytes_and_skips_clean_or_non_git() {
        use std::process::Command;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "yylo-handoff-gt-{}-{nanos}",
            std::process::id()
        ));
        let plain = root.join("plain");
        let repo = root.join("repo");
        fs::create_dir_all(&plain).unwrap();
        fs::create_dir_all(&repo).unwrap();

        // Non-git directory -> None (when temp_dir has no ancestor .git)
        if crate::git::discover_project(&plain).git_common_dir.is_none() {
            assert_eq!(collect_git_ground_truth(&plain), None);
        }

        // Real git repo: clean -> None
        let init_ok = Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "init", "-q"])
            .status()
            .unwrap()
            .success();
        assert!(init_ok);
        fs::write(repo.join("base.txt"), "hello\n").unwrap();
        assert!(Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "add", "base.txt"])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args([
                "-C",
                repo.to_str().unwrap(),
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@local",
                "commit",
                "-q",
                "-m",
                "init",
            ])
            .status()
            .unwrap()
            .success());
        assert_eq!(collect_git_ground_truth(&repo), None);

        // Dirty repo with many files -> capped to <= 5 lines and <= 350 bytes
        fs::write(repo.join("base.txt"), "hello\nworld\n").unwrap();
        for i in 0..12 {
            fs::write(
                repo.join(format!("long_untracked_file_name_for_bounds_check_{i:02}.txt")),
                "data\n",
            )
            .unwrap();
        }
        let gt = collect_git_ground_truth(&repo).expect("dirty repo must produce ground truth");
        assert!(gt.lines().count() <= 5, "exceeded 5 lines:\n{gt}");
        assert!(gt.len() <= 350, "exceeded 350 bytes ({}):\n{gt}", gt.len());
        assert!(gt.contains("base.txt"), "{gt}");

        // Included cleanly inside build_handoff_prompt_with_cwd
        let prompt = build_handoff_prompt_with_cwd(
            Harness::Pi,
            "[user] fix auth",
            Some("continue"),
            Some(&repo),
        )
        .unwrap();
        assert!(prompt.contains("Repo ground truth:\n"), "{prompt}");
        assert!(prompt.contains("base.txt"), "{prompt}");
        assert!(prompt.contains("[user] fix auth"), "{prompt}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn v041_typed_secret_assignments_json_bool_and_ground_truth_sanitization() {
        // Typed secret assignments in Rust, TypeScript, and Python must redact the secret value (NOT leak it!)
        let rs = redact_secrets(r#"const API_KEY: &str = "super_secret_rust_99";"#);
        assert!(!rs.contains("super_secret_rust_99"), "{rs}");
        assert!(rs.contains("[REDACTED]"), "{rs}");

        let ts = redact_secrets(r#"const api_key: string = "super_secret_ts_88";"#);
        assert!(!ts.contains("super_secret_ts_88"), "{ts}");
        assert!(ts.contains("string"), "type annotation must not be mistakenly redacted: {ts}");
        assert!(ts.contains("[REDACTED]"), "{ts}");

        let py = redact_secrets(r#"api_key: str = "super_secret_py_77""#);
        assert!(!py.contains("super_secret_py_77"), "{py}");
        assert!(py.contains("[REDACTED]"), "{py}");

        // Equality checks must not be misread as secret assignments
        let eq = redact_secrets(r#"if token == "expected_val""#);
        assert_eq!(eq, r#"if token == "expected_val""#);

        // JsonVal::as_bool parses true/false properly
        let parsed = parse_json(r#"{"live": false, "pi_ui": true, "name": "\"live\":false"}"#).unwrap();
        assert_eq!(parsed.get("live").and_then(JsonVal::as_bool), Some(false));
        assert_eq!(parsed.get("pi_ui").and_then(JsonVal::as_bool), Some(true));
        assert_eq!(parsed.get("name").and_then(JsonVal::as_bool), None);

        // ANSI escape sequences & control chars stripped from ground-truth lines
        let clean = sanitize_ground_truth_line(" M \x1b[31msrc/app.rs\x1b[0m\r\x07");
        assert_eq!(clean, " M src/app.rs");

        // Multibyte UTF-8 truncation at <= 350 bytes never panics
        let utf8_long = "🚀".repeat(120); // 480 bytes
        let capped = truncate_utf8_with_ellipsis(&utf8_long, HANDOFF_GROUND_TRUTH_MAX_BYTES);
        assert!(capped.len() <= HANDOFF_GROUND_TRUTH_MAX_BYTES);
        assert!(capped.ends_with("..."));
    }
}
