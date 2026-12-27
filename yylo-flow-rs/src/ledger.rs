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

    let mut candidates = Vec::new();
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["yylo-ledger", "yylo-ledger-v1"] {
                candidates.push(dir.join(name));
            }
        }
    }

    if let Some(path_env) = env::var_os("PATH") {
        for name in ["yylo-ledger-v1", "yylo-ledger"] {
            for dir in env::split_paths(&path_env) {
                candidates.push(dir.join(name));
            }
        }
    }

    select_preferred_binary(&candidates)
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
}
