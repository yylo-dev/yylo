use std::fs::OpenOptions;
use std::io::Write;

use crate::scope::{create_private_dir_all, unix_now_secs};
use crate::types::{ProjectContext, ScopePointer};

/// Appends one compact JSON event line to `<state_dir>/history.jsonl` using POSIX
/// `O_APPEND` with a single `write_all` call (zero full-file reads or rewrites).
pub fn append_event(
    ctx: &ProjectContext,
    scope_key: &str,
    ptr: &ScopePointer,
    action: &str,
) -> Result<(), String> {
    create_private_dir_all(&ctx.state_dir).map_err(|e| {
        format!(
            "failed to create state directory {}: {e}",
            ctx.state_dir.display()
        )
    })?;

    let path = ctx.state_dir.join("history.jsonl");
    let line = format_event_line(unix_now_secs(), action, scope_key, ptr);

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&path)
        .map_err(|e| format!("failed to open history WAL {}: {e}", path.display()))?;

    file.write_all(line.as_bytes())
        .map_err(|e| format!("failed to append to history WAL {}: {e}", path.display()))?;

    Ok(())
}

fn format_event_line(ts: u64, action: &str, scope_key: &str, ptr: &ScopePointer) -> String {
    let mut out = String::with_capacity(256);
    out.push_str("{\"ts\":");
    out.push_str(&ts.to_string());
    out.push_str(",\"action\":");
    push_json_str(&mut out, action);
    out.push_str(",\"scope\":");
    push_json_str(&mut out, scope_key);
    out.push_str(",\"harness\":");
    push_json_str(&mut out, ptr.harness.as_str());
    out.push_str(",\"session_id\":");
    push_json_str(&mut out, &ptr.session_id);
    out.push_str(",\"session_path\":");
    push_json_str(&mut out, &ptr.session_path);
    out.push_str(",\"model\":");
    push_json_opt_str(&mut out, ptr.model.as_deref());
    out.push_str(",\"ref\":");
    push_json_opt_str(&mut out, ptr.ref_name.as_deref());
    out.push_str("}\n");
    out
}

fn push_json_opt_str(out: &mut String, val: Option<&str>) {
    match val {
        Some(s) => push_json_str(out, s),
        None => out.push_str("null"),
    }
}

/// Appends a valid RFC 8259 JSON string literal to `out`.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Harness;
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static HISTORY_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempCtx {
        root: PathBuf,
        ctx: ProjectContext,
    }

    impl TempCtx {
        fn new(label: &str) -> Self {
            let seq = HISTORY_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let root = env::temp_dir().join(format!("yylo-history-test-{label}-{pid}-{seq}"));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let state_dir = root.join("state").join("p").join("abcdef0123456789");
            let ctx = ProjectContext {
                cwd: root.clone(),
                project_root: root.clone(),
                git_common_dir: None,
                project_hash: "abcdef0123456789".to_string(),
                state_dir,
            };
            Self { root, ctx }
        }
    }

    impl Drop for TempCtx {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn json_string_escaping_covers_special_and_control_chars() {
        let mut s = String::new();
        push_json_str(&mut s, "a\"b\\c\nd\re\tf\x08g\x0ch\x01i");
        assert_eq!(s, "\"a\\\"b\\\\c\\nd\\re\\tf\\bg\\fh\\u0001i\"");
    }

    #[test]
    fn append_event_wal_appends_compact_escaped_lines() {
        let tc = TempCtx::new("wal");

        let ptr1 = ScopePointer {
            harness: Harness::Pi,
            session_id: "0195a1b2-c3d4-7000-8000-000000000001".to_string(),
            session_path: "/tmp/path with \"quotes\"\\and\nnewline/s1.jsonl".to_string(),
            model: Some("claude-sonnet-4".to_string()),
            thinking: Some("medium".to_string()),
            live: true,
            pi_ui: false,
            updated_at: 1_750_000_001,
            ref_name: Some("feat-auth".to_string()),
        };

        let ptr2 = ScopePointer {
            harness: Harness::Agy,
            session_id: "0195a1b2-c3d4-7000-8000-000000000002".to_string(),
            session_path: "/tmp/s2.jsonl".to_string(),
            model: None,
            thinking: None,
            live: false,
            pi_ui: false,
            updated_at: 1_750_000_002,
            ref_name: None,
        };

        append_event(&tc.ctx, "s_0123456789abcdef", &ptr1, "launch").unwrap();
        append_event(&tc.ctx, "ppid_42", &ptr2, "resume").unwrap();

        let wal_path = tc.ctx.state_dir.join("history.jsonl");
        let content = fs::read_to_string(&wal_path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);

        // First line checks
        let l1 = lines[0];
        assert!(l1.starts_with("{\"ts\":"));
        assert!(l1.contains("\"action\":\"launch\""));
        assert!(l1.contains("\"scope\":\"s_0123456789abcdef\""));
        assert!(l1.contains("\"harness\":\"pi\""));
        assert!(l1.contains("\"session_id\":\"0195a1b2-c3d4-7000-8000-000000000001\""));
        assert!(l1.contains(
            "\"session_path\":\"/tmp/path with \\\"quotes\\\"\\\\and\\nnewline/s1.jsonl\""
        ));
        assert!(l1.contains("\"model\":\"claude-sonnet-4\""));
        assert!(l1.ends_with(",\"ref\":\"feat-auth\"}"));

        // Second line checks (nulls for optional model & ref)
        let l2 = lines[1];
        assert!(l2.contains("\"action\":\"resume\""));
        assert!(l2.contains("\"scope\":\"ppid_42\""));
        assert!(l2.contains("\"harness\":\"agy\""));
        assert!(l2.contains("\"model\":null"));
        assert!(l2.ends_with(",\"ref\":null}"));
    }

    #[test]
    fn append_event_concurrent_threads_preserve_all_complete_lines() {
        use std::sync::Arc;
        use std::thread;

        let tc = Arc::new(TempCtx::new("concurrent"));
        let mut handles = Vec::new();

        for t in 0..8 {
            let tc_clone = Arc::clone(&tc);
            handles.push(thread::spawn(move || {
                for i in 0..25 {
                    let ptr = ScopePointer {
                        harness: Harness::Codex,
                        session_id: format!("t{t}-s{i}"),
                        session_path: format!("/tmp/t{t}/s{i}.jsonl"),
                        model: Some("gpt-5.4".to_string()),
                        thinking: None,
                        live: false,
                        pi_ui: false,
                        updated_at: 1000 + i as u64,
                        ref_name: None,
                    };
                    append_event(&tc_clone.ctx, &format!("scope_{t}"), &ptr, "launch").unwrap();
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let wal_path = tc.ctx.state_dir.join("history.jsonl");
        let content = fs::read_to_string(&wal_path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 200);
        for line in lines {
            assert!(line.starts_with("{\"ts\":") && line.ends_with('}'));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&wal_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "history.jsonl must be 0600, got {:o}", mode);
        }
    }
}
