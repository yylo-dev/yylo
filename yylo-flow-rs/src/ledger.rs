//! Optional YYLO Ledger projection bridge and local content-addressed check receipt store.

use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::json;
use crate::lock;
use crate::types::{CheckReceipt, RepoContext};

pub fn find_ledger_binary() -> Option<PathBuf> {
    if let Some(explicit) = env::var_os("YYLO_LEDGER_BIN") {
        if explicit.is_empty() {
            return None;
        }
        let path = PathBuf::from(explicit);
        return is_executable_file(&path).then_some(path);
    }

    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling_candidates: Vec<PathBuf> = ledger_sibling_names()
                .iter()
                .map(|name| dir.join(name))
                .collect();
            if let Some(found) = select_preferred_binary(&sibling_candidates) {
                return Some(found);
            }
        }
    }

    if let Some(path_env) = env::var_os("PATH") {
        // Respect PATH directory precedence while preferring native binaries over
        // legacy `#!` script wrappers within the same directory.
        for dir in env::split_paths(&path_env) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let dir_candidates: Vec<PathBuf> = ledger_path_names()
                .iter()
                .map(|name| dir.join(name))
                .collect();
            if let Some(found) = select_preferred_binary(&dir_candidates) {
                return Some(found);
            }
        }
    }

    None
}

fn ledger_sibling_names() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &[
            "yylo-ledger.exe",
            "yylo-ledger-v1.exe",
            "yl.exe",
            "yylo-ledger",
            "yylo-ledger-v1",
            "yl",
        ]
    }
    #[cfg(not(windows))]
    {
        &["yylo-ledger", "yylo-ledger-v1", "yl"]
    }
}

fn ledger_path_names() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &[
            "yylo-ledger-v1.exe",
            "yylo-ledger.exe",
            "yl.exe",
            "yylo-ledger-v1",
            "yylo-ledger",
            "yl",
        ]
    }
    #[cfg(not(windows))]
    {
        &["yylo-ledger-v1", "yylo-ledger", "yl"]
    }
}

fn select_preferred_binary(candidates: &[PathBuf]) -> Option<PathBuf> {
    let mut script_fallback: Option<PathBuf> = None;
    for candidate in candidates {
        if !is_executable_file(candidate) {
            continue;
        }
        if !is_shebang_script(candidate) {
            return Some(candidate.clone());
        }
        if script_fallback.is_none() {
            script_fallback = Some(candidate.clone());
        }
    }
    script_fallback
}

fn is_shebang_script(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut header = [0u8; 2];
    match f.read_exact(&mut header) {
        Ok(()) => &header == b"#!",
        Err(_) => false,
    }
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
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn mark_task_status(
    ctx: &RepoContext,
    task_id: &str,
    status: &str,
    commit: Option<&str>,
) -> Result<bool, String> {
    lock::validate_task_id(task_id)?;
    let Some(bin) = find_ledger_binary() else {
        return Ok(false);
    };

    let mut cmd = Command::new(bin);
    cmd.current_dir(&ctx.repo_root)
        .stdin(Stdio::null())
        .args(["mark", task_id, status]);
    if let Some(sha) = commit {
        let trimmed = sha.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with('-')
            && !trimmed.bytes().any(|b| b.is_ascii_whitespace() || b == 0)
        {
            cmd.args(["--commit", trimmed]);
        }
    }

    match cmd.output() {
        Ok(out) => Ok(out.status.success()),
        Err(_) => Ok(false),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerTaskSummary {
    pub id: String,
    pub status: String,
    pub title: String,
    pub content: String,
}

/// Query unblocked ready tasks from `yylo-ledger` (`yl ready [--tag <TAG>] --json`).
pub fn list_ready_tasks(
    ctx: &RepoContext,
    tag: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<LedgerTaskSummary>, String> {
    let bin = find_ledger_binary().ok_or_else(|| {
        "no yylo-ledger (yl) binary found on PATH or YYLO_LEDGER_BIN; pass --tasks <A,B,C> or install yylo-ledger".to_string()
    })?;

    let mut cmd = Command::new(&bin);
    cmd.current_dir(&ctx.repo_root)
        .stdin(Stdio::null())
        .arg("ready");
    if let Some(t) = tag {
        let trimmed = t.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.contains('\0') {
            return Err(format!("invalid --tag value {t:?}"));
        }
        cmd.args(["--tag", trimmed]);
    }
    if let Some(lim) = limit {
        cmd.args(["--limit", &lim.to_string()]);
    }
    cmd.arg("--json");

    let out = cmd
        .output()
        .map_err(|e| format!("failed to run {} ready: {e}", bin.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = if stderr.trim().is_empty() {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            stderr.trim().to_string()
        };
        return Err(format!(
            "ledger ready failed (exit {}): {detail}",
            out.status.code().unwrap_or(-1),
        ));
    }

    let raw = String::from_utf8_lossy(&out.stdout);
    parse_ready_tasks_json(&raw)
}

/// Best-effort lookup of a single task's status/title/content from `yylo-ledger`.
pub fn get_task_info(ctx: &RepoContext, task_id: &str) -> Option<LedgerTaskSummary> {
    if lock::validate_task_id(task_id).is_err() {
        return None;
    }
    let bin = find_ledger_binary()?;
    let out = Command::new(bin)
        .current_dir(&ctx.repo_root)
        .stdin(Stdio::null())
        .args(["get", task_id, "--json"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let id =
        json::extract_top_level_string_field(&raw, "id").unwrap_or_else(|| task_id.to_string());
    let status = json::extract_top_level_string_field(&raw, "status").unwrap_or_default();
    let title = json::extract_top_level_string_field(&raw, "title").unwrap_or_default();
    let content = json::extract_top_level_string_field(&raw, "content").unwrap_or_default();
    Some(LedgerTaskSummary {
        id,
        status,
        title,
        content,
    })
}

/// Parse `yylo-ledger ready --json` payloads:
/// - `{"count": N, "records": [{"id": "...", "status": "...", "title": "..."}, ...]}`
/// - `[{"id": "...", ...}, ...]`
/// - `["T-1", "T-2"]`
pub fn parse_ready_tasks_json(raw: &str) -> Result<Vec<LedgerTaskSummary>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    // Locate the array slice: either top-level `[...]` or the `"records"` / `"tasks"` array.
    let array_slice = if trimmed.starts_with('[') {
        trimmed
    } else if let Some(arr) = find_json_array_for_key(trimmed, "records")
        .or_else(|| find_json_array_for_key(trimmed, "tasks"))
    {
        arr
    } else {
        return Err("unexpected ledger ready --json payload (expected JSON array or {\"records\":[...]})".to_string());
    };

    let elements = split_json_array_elements(array_slice)?;
    let mut out = Vec::with_capacity(elements.len());
    for elem in elements {
        let e = elem.trim();
        if e.is_empty() {
            continue;
        }
        if e.starts_with('{') {
            if let Some(id) = json::extract_top_level_string_field(e, "id") {
                if !id.trim().is_empty() {
                    out.push(LedgerTaskSummary {
                        id,
                        status: json::extract_top_level_string_field(e, "status")
                            .unwrap_or_default(),
                        title: json::extract_top_level_string_field(e, "title")
                            .unwrap_or_default(),
                        content: json::extract_top_level_string_field(e, "content")
                            .unwrap_or_default(),
                    });
                }
            }
        } else if e.starts_with('"') {
            let wrapped = format!("{{\"id\":{e}}}");
            if let Some(id) = json::extract_top_level_string_field(&wrapped, "id") {
                if !id.trim().is_empty() {
                    out.push(LedgerTaskSummary {
                        id,
                        status: String::new(),
                        title: String::new(),
                        content: String::new(),
                    });
                }
            }
        }
    }
    Ok(out)
}

fn find_json_array_for_key<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let bytes = s.as_bytes();
    let needle = format!("\"{key}\"");
    let mut i = 0;
    let mut stack: Vec<u8> = Vec::new();
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                stack.push(b'}');
                i += 1;
            }
            b'[' => {
                stack.push(b']');
                i += 1;
            }
            b'}' | b']' => {
                if stack.pop() != Some(bytes[i]) {
                    return None;
                }
                i += 1;
            }
            b'"' => {
                let start = i;
                i = skip_json_string(bytes, i)?;
                if stack.len() == 1 && stack[0] == b'}' && &s[start..i] == needle {
                    let mut j = i;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b':') {
                        j += 1;
                        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if bytes.get(j) == Some(&b'[') {
                            return Some(&s[j..]);
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn skip_json_string(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                let esc = *bytes.get(i + 1)?;
                if !esc.is_ascii() {
                    return None;
                }
                i += 2;
            }
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

fn split_json_array_elements(array_slice: &str) -> Result<Vec<&str>, String> {
    let bytes = array_slice.as_bytes();
    if bytes.first() != Some(&b'[') {
        return Err("expected '[' at start of JSON array".to_string());
    }
    let mut out = Vec::new();
    let mut i = 1;
    let mut stack: Vec<u8> = vec![b']'];
    let mut elem_start: Option<usize> = None;

    while i < bytes.len() && !stack.is_empty() {
        let b = bytes[i];
        if stack.len() == 1 && elem_start.is_none() && !b.is_ascii_whitespace() && b != b']' && b != b',' {
            elem_start = Some(i);
        }
        match b {
            b'"' => {
                i = skip_json_string(bytes, i)
                    .ok_or_else(|| "unterminated or invalid string in ledger JSON array".to_string())?;
                continue;
            }
            b'[' => stack.push(b']'),
            b'{' => stack.push(b'}'),
            b']' | b'}' => {
                if stack.pop() != Some(b) {
                    return Err("mismatched bracket in ledger JSON array".to_string());
                }
                if stack.is_empty() {
                    if let Some(start) = elem_start.take() {
                        out.push(&array_slice[start..i]);
                    }
                    break;
                }
            }
            b',' if stack.len() == 1 => {
                if let Some(start) = elem_start.take() {
                    out.push(&array_slice[start..i]);
                }
            }
            _ => {}
        }
        i += 1;
    }

    if !stack.is_empty() {
        return Err("unterminated JSON array in ledger output".to_string());
    }
    Ok(out)
}

pub fn receipt_path(ctx: &RepoContext, key: &str) -> PathBuf {
    let shard = if key.len() >= 2 && key.is_char_boundary(2) {
        &key[0..2]
    } else {
        "00"
    };
    ctx.flow_dir
        .join("receipts")
        .join(shard)
        .join(format!("{key}.json"))
}

pub fn read_local_receipt(ctx: &RepoContext, key: &str) -> Option<CheckReceipt> {
    if !is_safe_receipt_key(key) {
        return None;
    }
    let path = receipt_path(ctx, key);
    let raw = fs::read_to_string(&path).ok()?;

    let parsed_key = json::extract_string_field(&raw, "key")?;
    if parsed_key != key {
        return None;
    }
    let check_id = json::extract_string_field(&raw, "check_id")?;
    let tree_oid = json::extract_string_field(&raw, "tree_oid")?;
    let passed = json::extract_bool_field(&raw, "passed")?;
    let exit_code_i64 = json::extract_i64_field(&raw, "exit_code")?;
    let exit_code = i32::try_from(exit_code_i64).ok()?;
    let duration_ms = json::extract_u64_field(&raw, "duration_ms")?;
    let log_path = json::extract_string_field(&raw, "log_path").unwrap_or_default();
    let created_at = json::extract_u64_field(&raw, "created_at")?;
    let cached = json::extract_bool_field(&raw, "cached").unwrap_or(true);

    Some(CheckReceipt {
        key: parsed_key,
        check_id,
        tree_oid,
        passed,
        exit_code,
        duration_ms,
        log_path,
        created_at,
        cached,
    })
}

pub fn write_local_receipt(ctx: &RepoContext, receipt: &CheckReceipt) -> Result<(), String> {
    if !is_safe_receipt_key(&receipt.key) {
        return Err(format!("invalid receipt key: {:?}", receipt.key));
    }
    let body = format!(
        "{{\n  \"key\": {},\n  \"check_id\": {},\n  \"tree_oid\": {},\n  \"passed\": {},\n  \"exit_code\": {},\n  \"duration_ms\": {},\n  \"log_path\": {},\n  \"created_at\": {},\n  \"cached\": {}\n}}\n",
        json::escape(&receipt.key),
        json::escape(&receipt.check_id),
        json::escape(&receipt.tree_oid),
        receipt.passed,
        receipt.exit_code,
        receipt.duration_ms,
        json::escape(&receipt.log_path),
        receipt.created_at,
        receipt.cached,
    );
    let path = receipt_path(ctx, &receipt.key);
    lock::write_atomic_private(&path, body.as_bytes())
}

fn is_safe_receipt_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && !key.contains("..")
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_test_ctx(tag: &str) -> (PathBuf, RepoContext) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "yylo-flow-ledger-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let common = root.join(".git");
        let flow = common.join("yylo-flow");
        fs::create_dir_all(&flow).unwrap();
        let ctx = RepoContext {
            cwd: root.clone(),
            repo_root: root.clone(),
            git_common_dir: common,
            flow_dir: flow,
            project_hash: "0123456789abcdef".to_string(),
        };
        (root, ctx)
    }

    #[test]
    fn receipt_roundtrip_and_sharding() {
        let (root, ctx) = make_test_ctx("receipt");
        let key = "ab1234567890fedcba";
        let expected_path = ctx
            .flow_dir
            .join("receipts")
            .join("ab")
            .join(format!("{key}.json"));
        assert_eq!(receipt_path(&ctx, key), expected_path);
        assert_eq!(read_local_receipt(&ctx, key), None);

        let receipt = CheckReceipt {
            key: key.to_string(),
            check_id: "cargo-test".to_string(),
            tree_oid: "deadbeef".to_string(),
            passed: true,
            exit_code: 0,
            duration_ms: 842,
            log_path: "/tmp/logs/check \"1\".log".to_string(),
            created_at: 1_735_689_600,
            cached: false,
        };
        write_local_receipt(&ctx, &receipt).unwrap();

        let loaded = read_local_receipt(&ctx, key).unwrap();
        assert_eq!(loaded, receipt);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&expected_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ledger_binary_and_mark_task_status_best_effort() {
        let (root, ctx) = make_test_ctx("mark");
        let prev = env::var_os("YYLO_LEDGER_BIN");

        // Strict YYLO_LEDGER_BIN pointing to nonexistent file disables fallback
        env::set_var("YYLO_LEDGER_BIN", root.join("nonexistent-ledger"));
        assert_eq!(find_ledger_binary(), None);
        assert_eq!(mark_task_status(&ctx, "T-1", "done", None).unwrap(), false);
        assert!(mark_task_status(&ctx, "../bad", "done", None).is_err());

        // Fake executable ledger binary returning exit 0
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let fake_bin = root.join("fake-ledger.sh");
            let record_file = root.join("args.txt");
            fs::write(
                &fake_bin,
                format!("#!/bin/sh\necho \"$@\" >> \"{}\"\nexit 0\n", record_file.display()),
            )
            .unwrap();
            let mut perms = fs::metadata(&fake_bin).unwrap().permissions();
            perms.set_mode(0o700);
            fs::set_permissions(&fake_bin, perms).unwrap();

            env::set_var("YYLO_LEDGER_BIN", &fake_bin);
            assert_eq!(find_ledger_binary(), Some(fake_bin.clone()));
            assert_eq!(
                mark_task_status(&ctx, "T-42", "done", Some("abc1234")).unwrap(),
                true
            );
            let recorded = fs::read_to_string(&record_file).unwrap();
            assert!(
                recorded
                    .lines()
                    .any(|l| l.trim() == "mark T-42 done --commit abc1234"),
                "expected T-42 invocation in log, got:\n{recorded}"
            );
        }

        match prev {
            Some(v) => env::set_var("YYLO_LEDGER_BIN", v),
            None => env::remove_var("YYLO_LEDGER_BIN"),
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn select_preferred_binary_prefers_native_over_shebang_script() {
        use std::os::unix::fs::PermissionsExt;
        let (root, _ctx) = make_test_ctx("native-pref");
        let script = root.join("yylo-ledger");
        let native = root.join("yylo-ledger-v1");
        fs::write(&script, b"#!/bin/sh\necho legacy\n").unwrap();
        // Mach-O / ELF magic bytes (non-shebang binary)
        fs::write(&native, b"\xcf\xfa\xed\xfe\x00\x00\x00\x00").unwrap();
        for p in [&script, &native] {
            let mut perms = fs::metadata(p).unwrap().permissions();
            perms.set_mode(0o700);
            fs::set_permissions(p, perms).unwrap();
        }
        let chosen = select_preferred_binary(&[script.clone(), native.clone()]);
        assert_eq!(chosen, Some(native));
        let fallback = select_preferred_binary(&[script.clone()]);
        assert_eq!(fallback, Some(script));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_ready_tasks_json_handles_records_objects_and_strings() {
        let payload = r#"{"count":2,"records":[{"id":"T-1","status":"todo","title":"First \"quoted\" [item]"},{"id":"T-2","status":"backlog","title":"Second"}]}"#;
        let tasks = parse_ready_tasks_json(payload).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].id, "T-1");
        assert_eq!(tasks[0].status, "todo");
        assert_eq!(tasks[0].title, "First \"quoted\" [item]");
        assert_eq!(tasks[1].id, "T-2");

        let arr = parse_ready_tasks_json(r#"["A","B"]"#).unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0].id, "A");
        assert_eq!(arr[1].id, "B");

        assert!(parse_ready_tasks_json(r#"{"count":0,"records":[]}"#).unwrap().is_empty());
        assert!(parse_ready_tasks_json("{\"other\":1}").is_err());
    }

    #[test]
    fn parse_ready_tasks_json_handles_real_yl_nested_objects_and_malformed_escapes() {
        // Mirrors real `yl ready --json` shape with nested objects/arrays and omitted `content`.
        let real_like = r#"{"count":2,"records":[
            {"id":"Z5RjO0","kind":"task","title":"Real \"task\"","status":"todo","tags":["P0","YYLO"],"blocked_by":[],"provenance":{"id":"WRONG_NESTED","status":"done","content":"EVIL_NESTED"}},
            {"id":"NLkh98","kind":"task","title":"Second","status":"backlog","tags":[],"blocked_by":[]}
        ]}"#;
        let tasks = parse_ready_tasks_json(real_like).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].id, "Z5RjO0");
        assert_eq!(tasks[0].status, "todo");
        assert_eq!(tasks[0].title, "Real \"task\"");
        assert_eq!(
            tasks[0].content, "",
            "nested provenance.content must NOT leak into top-level task summary"
        );
        assert_eq!(tasks[1].id, "NLkh98");
        assert_eq!(tasks[1].status, "backlog");

        // Malformed backslash followed by multi-byte UTF-8 must error cleanly without panicking.
        assert!(parse_ready_tasks_json("{\"records\":[\"\\é\"]}").is_err());
        // Mismatched brackets must error cleanly.
        assert!(parse_ready_tasks_json(r#"[{"id":"T-1"}}]"#).is_err());
    }
}
