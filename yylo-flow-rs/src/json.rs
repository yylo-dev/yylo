//! Zero-dependency JSON escaping, field extraction, and UTC timestamp utilities.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn extract_string_field(json: &str, key: &str) -> Option<String> {
    let raw = find_field_value(json, key, false)?;
    let bytes = raw.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let (decoded, _) = parse_json_string(raw, 0)?;
    Some(decoded)
}

/// Strictly extracts a string field from the top-level JSON object (`depth == 1`) only,
/// never falling back into nested objects (e.g. `provenance`).
pub fn extract_top_level_string_field(json: &str, key: &str) -> Option<String> {
    let raw = find_field_value(json, key, true)?;
    let bytes = raw.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let (decoded, _) = parse_json_string(raw, 0)?;
    Some(decoded)
}

pub fn extract_bool_field(json: &str, key: &str) -> Option<bool> {
    let raw = find_field_value(json, key, false)?;
    if let Some(rest) = raw.strip_prefix("true") {
        if is_value_boundary(rest) {
            return Some(true);
        }
    }
    if let Some(rest) = raw.strip_prefix("false") {
        if is_value_boundary(rest) {
            return Some(false);
        }
    }
    None
}

pub fn extract_i64_field(json: &str, key: &str) -> Option<i64> {
    let raw = find_field_value(json, key, false)?;
    let num = take_int_token(raw, true)?;
    num.parse::<i64>().ok()
}

pub fn extract_u64_field(json: &str, key: &str) -> Option<u64> {
    let raw = find_field_value(json, key, false)?;
    let num = take_int_token(raw, false)?;
    num.parse::<u64>().ok()
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Strictly validates that `s` is a single RFC 8259 JSON object (`{ ... }`) with
/// zero trailing garbage, valid UTF-8/escapes, and no unescaped control characters.
pub fn is_valid_json_object(s: &str) -> bool {
    struct Validator<'a> {
        s: &'a str,
        b: &'a [u8],
        i: usize,
        depth: usize,
    }

    impl<'a> Validator<'a> {
        const MAX_DEPTH: usize = 64;

        fn ws(&mut self) {
            while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
                self.i += 1;
            }
        }

        fn value(&mut self) -> bool {
            self.ws();
            if self.i >= self.b.len() {
                return false;
            }
            match self.b[self.i] {
                b'{' => self.object(),
                b'[' => self.array(),
                b'"' => self.string(),
                b't' => self.literal(b"true"),
                b'f' => self.literal(b"false"),
                b'n' => self.literal(b"null"),
                b'-' | b'0'..=b'9' => self.number(),
                _ => false,
            }
        }

        fn literal(&mut self, lit: &[u8]) -> bool {
            if self.b[self.i..].starts_with(lit) {
                self.i += lit.len();
                true
            } else {
                false
            }
        }

        fn string(&mut self) -> bool {
            if self.b.get(self.i) != Some(&b'"') {
                return false;
            }
            // Reject unescaped control chars (0x00..=0x1f) per RFC 8259 §7.
            let mut scan = self.i + 1;
            while scan < self.b.len() {
                match self.b[scan] {
                    b'"' => break,
                    b'\\' => scan += 2,
                    0x00..=0x1f => return false,
                    _ => scan += 1,
                }
            }
            match parse_json_string(self.s, self.i) {
                Some((_, next)) => {
                    self.i = next;
                    true
                }
                None => false,
            }
        }

        fn number(&mut self) -> bool {
            if self.b.get(self.i) == Some(&b'-') {
                self.i += 1;
            }
            match self.b.get(self.i) {
                Some(b'0') => self.i += 1,
                Some(b'1'..=b'9') => {
                    self.i += 1;
                    while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                        self.i += 1;
                    }
                }
                _ => return false,
            }
            if self.b.get(self.i) == Some(&b'.') {
                self.i += 1;
                let frac_start = self.i;
                while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                    self.i += 1;
                }
                if self.i == frac_start {
                    return false;
                }
            }
            if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
                self.i += 1;
                if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                    self.i += 1;
                }
                let exp_start = self.i;
                while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                    self.i += 1;
                }
                if self.i == exp_start {
                    return false;
                }
            }
            true
        }

        fn object(&mut self) -> bool {
            if self.depth >= Self::MAX_DEPTH || self.b.get(self.i) != Some(&b'{') {
                return false;
            }
            self.depth += 1;
            self.i += 1;
            self.ws();
            if self.b.get(self.i) == Some(&b'}') {
                self.i += 1;
                self.depth -= 1;
                return true;
            }
            loop {
                self.ws();
                if !self.string() {
                    return false;
                }
                self.ws();
                if self.b.get(self.i) != Some(&b':') {
                    return false;
                }
                self.i += 1;
                if !self.value() {
                    return false;
                }
                self.ws();
                match self.b.get(self.i) {
                    Some(&b',') => self.i += 1,
                    Some(&b'}') => {
                        self.i += 1;
                        self.depth -= 1;
                        return true;
                    }
                    _ => return false,
                }
            }
        }

        fn array(&mut self) -> bool {
            if self.depth >= Self::MAX_DEPTH || self.b.get(self.i) != Some(&b'[') {
                return false;
            }
            self.depth += 1;
            self.i += 1;
            self.ws();
            if self.b.get(self.i) == Some(&b']') {
                self.i += 1;
                self.depth -= 1;
                return true;
            }
            loop {
                if !self.value() {
                    return false;
                }
                self.ws();
                match self.b.get(self.i) {
                    Some(&b',') => self.i += 1,
                    Some(&b']') => {
                        self.i += 1;
                        self.depth -= 1;
                        return true;
                    }
                    _ => return false,
                }
            }
        }
    }

    let mut v = Validator {
        s,
        b: s.as_bytes(),
        i: 0,
        depth: 0,
    };
    v.ws();
    if !v.object() {
        return false;
    }
    v.ws();
    v.i == v.b.len()
}

pub fn format_utc_iso(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn is_value_boundary(rest: &str) -> bool {
    match rest.as_bytes().first() {
        None => true,
        Some(b) => matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']'),
    }
}

fn take_int_token(raw: &str, allow_sign: bool) -> Option<&str> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    if allow_sign && bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    let start_digits = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start_digits {
        return None;
    }
    if !is_value_boundary(&raw[i..]) {
        return None;
    }
    Some(&raw[..i])
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Container {
    Object { expect_key: bool },
    Array,
}

/// Finds the value slice starting at the first non-whitespace byte after `:`
/// for object key `key`. When `top_level_only` is true, only matches depth-1
/// keys; otherwise prefers depth-1 matches and falls back to the first nested match.
fn find_field_value<'a>(json: &'a str, key: &str, top_level_only: bool) -> Option<&'a str> {
    let bytes = json.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut stack: Vec<Container> = Vec::new();
    let mut nested_match: Option<&'a str> = None;

    while i < len {
        i = skip_ws(bytes, i);
        if i >= len {
            break;
        }
        match bytes[i] {
            b'{' => {
                stack.push(Container::Object { expect_key: true });
                i += 1;
            }
            b'[' => {
                stack.push(Container::Array);
                i += 1;
            }
            b'}' | b']' => {
                stack.pop();
                i += 1;
            }
            b',' => {
                if let Some(Container::Object { expect_key }) = stack.last_mut() {
                    *expect_key = true;
                }
                i += 1;
            }
            b':' => {
                i += 1;
            }
            b'"' => {
                let is_key = matches!(stack.last(), Some(Container::Object { expect_key: true }));
                let (s, next) = parse_json_string(json, i)?;
                i = next;
                if is_key {
                    if let Some(Container::Object { expect_key }) = stack.last_mut() {
                        *expect_key = false;
                    }
                    let colon_pos = skip_ws(bytes, i);
                    if bytes.get(colon_pos) == Some(&b':') {
                        let val_start = skip_ws(bytes, colon_pos + 1);
                        if s == key {
                            let val_slice = &json[val_start..];
                            if stack.len() == 1 {
                                return Some(val_slice);
                            }
                            if !top_level_only && nested_match.is_none() {
                                nested_match = Some(val_slice);
                            }
                        }
                        i = colon_pos + 1;
                    }
                }
            }
            _ => {
                // Skip bare literal/number token.
                while i < len
                    && !matches!(
                        bytes[i],
                        b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']' | b':'
                    )
                {
                    i += 1;
                }
            }
        }
    }

    if top_level_only {
        None
    } else {
        nested_match
    }
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn parse_json_string(s: &str, start: usize) -> Option<(String, usize)> {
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
            i += 1;
            if i >= bytes.len() {
                return None;
            }
            match bytes[i] {
                b'"' => {
                    out.push('"');
                    i += 1;
                }
                b'\\' => {
                    out.push('\\');
                    i += 1;
                }
                b'/' => {
                    out.push('/');
                    i += 1;
                }
                b'b' => {
                    out.push('\x08');
                    i += 1;
                }
                b'f' => {
                    out.push('\x0c');
                    i += 1;
                }
                b'n' => {
                    out.push('\n');
                    i += 1;
                }
                b'r' => {
                    out.push('\r');
                    i += 1;
                }
                b't' => {
                    out.push('\t');
                    i += 1;
                }
                b'u' => {
                    if i + 5 > bytes.len()
                        || !bytes[i + 1..i + 5].iter().all(|b| b.is_ascii_hexdigit())
                    {
                        return None;
                    }
                    let hex = &s[i + 1..i + 5];
                    let code = u16::from_str_radix(hex, 16).ok()?;
                    i += 5;
                    if (0xD800..=0xDBFF).contains(&code) {
                        // High surrogate must be followed by \uXXXX low surrogate.
                        if i + 6 <= bytes.len()
                            && &bytes[i..i + 2] == b"\\u"
                            && bytes[i + 2..i + 6].iter().all(|b| b.is_ascii_hexdigit())
                        {
                            let low_hex = &s[i + 2..i + 6];
                            let low = u16::from_str_radix(low_hex, 16).ok()?;
                            if (0xDC00..=0xDFFF).contains(&low) {
                                let combined = 0x10000
                                    + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                out.push(char::from_u32(combined)?);
                                i += 6;
                                continue;
                            }
                        }
                        return None;
                    }
                    out.push(char::from_u32(code as u32)?);
                }
                _ => return None,
            }
        } else {
            let ch = s[i..].chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_special_and_control_chars() {
        assert_eq!(escape("hello"), "\"hello\"");
        assert_eq!(escape("a\"b\\c\nd\re\tf"), "\"a\\\"b\\\\c\\nd\\re\\tf\"");
        assert_eq!(escape("\x00\x01\x1f"), "\"\\u0000\\u0001\\u001f\"");
        assert_eq!(escape("\x08\x0c"), "\"\\b\\f\"");
    }

    #[test]
    fn extract_fields_handles_escapes_numbers_bools() {
        let doc = r#"{
            "fake": "\"name\": \"tricked\"",
            "name": "line1\n\"quoted\"\\path\u0021",
            "passed": true,
            "cached": false,
            "exit_code": -15,
            "duration_ms": 4201,
            "float_val": 3.14
        }"#;
        assert_eq!(
            extract_string_field(doc, "name"),
            Some("line1\n\"quoted\"\\path!".to_string())
        );
        assert_eq!(extract_bool_field(doc, "passed"), Some(true));
        assert_eq!(extract_bool_field(doc, "cached"), Some(false));
        assert_eq!(extract_bool_field(doc, "name"), None);
        assert_eq!(extract_i64_field(doc, "exit_code"), Some(-15));
        assert_eq!(extract_u64_field(doc, "exit_code"), None);
        assert_eq!(extract_u64_field(doc, "duration_ms"), Some(4201));
        assert_eq!(extract_i64_field(doc, "float_val"), None);
        assert_eq!(extract_u64_field(doc, "float_val"), None);
    }

    #[test]
    fn extract_prefers_top_level_and_falls_back_to_nested() {
        let doc = r#"{"nested":{"id":"inner","only_nested":"ok"},"id":"outer"}"#;
        assert_eq!(extract_string_field(doc, "id"), Some("outer".to_string()));
        assert_eq!(
            extract_string_field(doc, "only_nested"),
            Some("ok".to_string())
        );
    }

    #[test]
    fn extract_unicode_surrogate_pair() {
        let doc = r#"{"emoji":"\uD83D\uDE80"}"#;
        assert_eq!(extract_string_field(doc, "emoji"), Some("🚀".to_string()));
    }

    #[test]
    fn malformed_unicode_escape_with_multibyte_utf8_never_panics() {
        // Multi-byte UTF-8 chars right after \u previously panicked on non-char-boundary slicing.
        let doc1 = "{\"bad\":\"\\u1éé\"}";
        assert_eq!(extract_string_field(doc1, "bad"), None);
        let doc2 = "{\"bad\":\"\\uD83D\\u1éé\"}";
        assert_eq!(extract_string_field(doc2, "bad"), None);
    }

    #[test]
    fn format_utc_iso_known_timestamps() {
        assert_eq!(format_utc_iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_iso(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_utc_iso(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(format_utc_iso(1_735_689_600), "2025-01-01T00:00:00Z");
        assert!(unix_now_secs() > 1_700_000_000);
    }

    #[test]
    fn is_valid_json_object_rejects_malformed_and_injection_payloads() {
        assert!(is_valid_json_object("{}"));
        assert!(is_valid_json_object(
            r#"{"task_id":"T-1","count":2,"ok":true,"nil":null,"arr":[1,-2.5e+1,"a\"b"]}"#
        ));
        for bad in [
            "",
            "[]",
            "\"str\"",
            "{bad}",
            r#"{"a":1},"injected":true,{}"#,
            r#"{"a":1,}"#,
            r#"{"a":"unterminated"#,
            "{\"ctrl\":\"\x01\"}",
            r#"{"a":01}"#,
            r#"{"a":1} trailing"#,
        ] {
            assert!(
                !is_valid_json_object(bad),
                "expected is_valid_json_object({bad:?}) to be false"
            );
        }
    }
}
