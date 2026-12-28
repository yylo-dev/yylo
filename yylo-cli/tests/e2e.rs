use std::fs;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

#[cfg(unix)]
fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_yylo"))
}

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("yylo-e2e-{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(unix)]
fn symlink_surface(dir: &Path, name: &str) -> PathBuf {
    let link = dir.join(name);
    let _ = fs::remove_file(&link);
    std::os::unix::fs::symlink(bin_path(), &link).unwrap();
    link
}

#[test]
fn readme_links_terminal_index_badge_to_yylo_listing() {
    let readme = include_str!("../../README.md");
    assert!(readme.contains(
        "[![yylo on The Terminal Index](https://cli.masoko.net/badge/yylo.svg)](https://cli.masoko.net/tools/yylo/)"
    ));
}

#[test]
#[cfg(unix)]
fn multicall_shortcuts_ypl_ygg_ygl_ycd_and_side_by_side_3_suffixes() {
    let root = make_temp_dir("multicall");
    let proj = root.join("proj");
    let state = root.join("state");
    let bins = root.join("bins");
    fs::create_dir_all(proj.join(".git")).unwrap();
    fs::create_dir_all(&bins).unwrap();

    for (alias, expected_harness) in [
        ("ypl", "pi"),
        ("ypl3", "pi"),
        ("ygg", "agy"),
        ("ygg3", "agy"),
        ("ycd", "codex"),
        ("ycd3", "codex"),
    ] {
        let exe = symlink_surface(&bins, alias);
        let out = Command::new(&exe)
            .current_dir(&proj)
            .env("YYLO_STATE_DIR", &state)
            .env("YYLO_SCOPE", format!("scope-{alias}"))
            .env("YYLO_DRY_RUN_EXEC", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{alias} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(&format!("\"harness\":\"{expected_harness}\"")),
            "{alias} unexpected output: {stdout}"
        );
    }

    // ygl / ygl3 uses Agy Pi-UI mode (pass a fake antigravity.js extension so test is host-independent)
    let fake_ext = root.join("antigravity.js");
    fs::write(&fake_ext, "export default function() {}\n").unwrap();
    for alias in ["ygl", "ygl3"] {
        let exe = symlink_surface(&bins, alias);
        let out = Command::new(&exe)
            .current_dir(&proj)
            .env("YYLO_STATE_DIR", &state)
            .env("YYLO_SCOPE", format!("scope-{alias}"))
            .env("YYLO_ANTIGRAVITY_PI_EXTENSION", &fake_ext)
            .env("YYLO_DRY_RUN_EXEC", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{alias} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("\"harness\":\"agy\""), "{stdout}");
        assert!(stdout.contains("yylo-antigravity"), "{stdout}");
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn park_ref_resume_and_cross_harness_handoff_e2e() {
    let root = make_temp_dir("handoff");
    let proj = root.join("proj");
    let state = root.join("state");
    let bins = root.join("bins");
    fs::create_dir_all(proj.join(".git")).unwrap();
    fs::create_dir_all(&bins).unwrap();
    let yy = symlink_surface(&bins, "yy");

    // 1. Start a parked @auth session on Pi
    let out1 = Command::new(&yy)
        .args(["@auth", "-s", "pi", "-m", ":smart"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "term-1")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(out1.status.success(), "{}", String::from_utf8_lossy(&out1.stderr));
    let line1 = String::from_utf8_lossy(&out1.stdout);
    let session_path = extract_json_field(&line1, "session_path").expect("session_path");
    let session_id = extract_json_field(&line1, "session_id").expect("session_id");

    // Simulate Pi writing a transcript with a secret that MUST be redacted on handoff
    fs::write(
        &session_path,
        concat!(
            "{\"type\":\"session\",\"version\":3,\"id\":\"s1\",\"timestamp\":\"2026-12-25T00:00:00Z\",\"cwd\":\"/tmp\"}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"Fix OAuth refresh with token sk-1234567890abcdefghijklmnop\"}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"Updated auth.rs to refresh expired JWTs.\"}}\n"
        ),
    )
    .unwrap();

    // 2. From a DIFFERENT terminal (term-2), resume @auth on Pi -> must hit exact same session_id
    let out2 = Command::new(&yy)
        .args(["cc", "@auth"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "term-2")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    let line2 = String::from_utf8_lossy(&out2.stdout);
    assert_eq!(
        extract_json_field(&line2, "session_id").as_deref(),
        Some(session_id.as_str())
    );
    assert_eq!(
        extract_json_field(&line2, "session_path").as_deref(),
        Some(session_path.as_str())
    );

    // 3. Switch mid-project to Codex (`yy cc @auth -s codex`) -> must trigger handoff & redact secret!
    let out3 = Command::new(&yy)
        .args(["cc", "@auth", "-s", "codex"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "term-2")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(out3.status.success(), "{}", String::from_utf8_lossy(&out3.stderr));
    let line3 = String::from_utf8_lossy(&out3.stdout);
    assert!(line3.contains("\"harness\":\"codex\""), "{line3}");
    assert!(line3.contains("\"handoff_used\":true"), "{line3}");
    assert!(line3.contains("Updated auth.rs"), "{line3}");
    assert!(!line3.contains("sk-1234567890abcdefghijklmnop"), "secret leaked in handoff: {line3}");
    assert!(!line3.contains("notify="), "must never clobber codex notify: {line3}");

    // 4. `yy ls` lists @auth cleanly
    let out_ls = Command::new(&yy)
        .arg("ls")
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "term-2")
        .output()
        .unwrap();
    assert!(out_ls.status.success());
    let ls_txt = String::from_utf8_lossy(&out_ls.stdout);
    assert!(ls_txt.contains("@auth"), "{ls_txt}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn init_doctor_use_and_git_style_plugin_dispatch_e2e() {
    let root = make_temp_dir("ux");
    let proj = root.join("proj");
    let state = root.join("state");
    let bins = root.join("bins");
    fs::create_dir_all(proj.join(".git")).unwrap();
    fs::create_dir_all(&bins).unwrap();
    let yy = symlink_surface(&bins, "yy");

    // yy init creates minimal AGENTS.md (<= 500 tokens) + .yylo/config.toml (NO .venv_juno)
    let out_init = Command::new(&yy)
        .arg("init")
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(out_init.status.success(), "{}", String::from_utf8_lossy(&out_init.stderr));
    assert!(proj.join("AGENTS.md").is_file());
    assert!(proj.join(".yylo/config.toml").is_file());
    assert!(!proj.join(".venv_juno").exists());
    assert!(fs::read_to_string(proj.join("AGENTS.md")).unwrap().len() / 4 <= 500);

    // yy use codex -m :max updates config
    let out_use = Command::new(&yy)
        .args(["use", "codex", "-m", ":max"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(out_use.status.success(), "{}", String::from_utf8_lossy(&out_use.stderr));
    let cfg_txt = fs::read_to_string(proj.join(".yylo/config.toml")).unwrap();
    assert!(cfg_txt.contains("harness = \"codex\""), "{cfg_txt}");

    // yy doctor succeeds and reports AGENTS.md within budget
    let out_doc = Command::new(&yy)
        .arg("doctor")
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(out_doc.status.success());
    let doc_txt = String::from_utf8_lossy(&out_doc.stdout);
    assert!(doc_txt.contains("AGENTS.md"), "{doc_txt}");

    // Git-style plugin dispatch (`yy ledger list --limit 1`)
    let out_plug = Command::new(&yy)
        .args(["ledger", "list", "--limit", "1"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(out_plug.status.success());
    let plug_txt = String::from_utf8_lossy(&out_plug.stdout);
    assert!(plug_txt.contains("yylo-ledger"), "{plug_txt}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn reviewer_regressions_b1_b4_m1_m3_verified_e2e() {
    let root = make_temp_dir("review-regressions");
    let proj = root.join("proj");
    let state = root.join("state");
    let bins = root.join("bins");
    let fake_codex_home = root.join("codex-home");
    fs::create_dir_all(proj.join(".git")).unwrap();
    fs::create_dir_all(&bins).unwrap();
    fs::create_dir_all(&fake_codex_home).unwrap();

    let yy = symlink_surface(&bins, "yy");
    let ypl = symlink_surface(&bins, "ypl");
    let ygg = symlink_surface(&bins, "ygg");
    let ycd = symlink_surface(&bins, "ycd");

    // B1: ygg fresh -> ygg cc MUST use "-c", NOT a synthetic UUIDv7
    let g1 = Command::new(&ygg)
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "b1-ygg")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(g1.status.success());
    let g2 = Command::new(&ygg)
        .arg("cc")
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "b1-ygg")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(g2.status.success());
    let g2_out = String::from_utf8_lossy(&g2.stdout);
    assert!(g2_out.contains("\"-c\""), "ygg cc should use -c: {g2_out}");
    assert!(!g2_out.contains("\"--conversation\""), "ygg cc must not pass synthetic UUID: {g2_out}");

    // B1: ycd fresh -> ycd cc (with empty CODEX_HOME) MUST use "--last", NOT synthetic UUIDv7
    let c1 = Command::new(&ycd)
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "b1-ycd")
        .env("CODEX_HOME", &fake_codex_home)
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(c1.status.success());
    let c2 = Command::new(&ycd)
        .arg("cc")
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "b1-ycd")
        .env("CODEX_HOME", &fake_codex_home)
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(c2.status.success());
    let c2_out = String::from_utf8_lossy(&c2.stdout);
    assert!(c2_out.contains("\"--last\""), "ycd cc should use --last: {c2_out}");

    // B4: empty -r= MUST fail and MUST NOT corrupt scope
    let bad_r = Command::new(&yy)
        .arg("-r=")
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "b4-scope")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(!bad_r.status.success(), "empty -r= must fail");

    // M1: shortcut surface `ypl where is the bug` launches Pi, does NOT hijack to `yy where`
    let m1 = Command::new(&ypl)
        .args(["where", "is", "the", "bug"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "m1-scope")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(m1.status.success());
    let m1_out = String::from_utf8_lossy(&m1.stdout);
    assert!(m1_out.contains("\"harness\":\"pi\""), "{m1_out}");
    assert!(m1_out.contains("where is the bug"), "{m1_out}");

    // M3: plain `yy @brandnew` starts a NEW session instead of aliasing active scope
    let s1 = Command::new(&ypl)
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "m3-scope")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    let sid1 = extract_json_field(&String::from_utf8_lossy(&s1.stdout), "session_id").unwrap();
    let s2 = Command::new(&yy)
        .arg("@brandnew")
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "m3-scope")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(s2.status.success());
    let sid2 = extract_json_field(&String::from_utf8_lossy(&s2.stdout), "session_id").unwrap();
    assert_ne!(sid1, sid2, "plain yy @brandnew must create a fresh parked session");

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn wiki_path_and_plugin_delegation_e2e() {
    let root = make_temp_dir("wiki-path");
    let proj = root.join("proj");
    let nested = proj.join("src").join("nested");
    let state = root.join("state");
    let bins = root.join("bins");
    fs::create_dir_all(proj.join(".git")).unwrap();
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(&bins).unwrap();
    let yy = symlink_surface(&bins, "yy");
    let canon_proj = fs::canonicalize(&proj).unwrap();

    // 1. Default when neither exists inside a git repo -> <git_common_dir>/yylo-ledger/wiki (matches yylo-ledger wiki --path)
    for arg in ["--path", "path"] {
        let out = Command::new(&yy)
            .args(["wiki", arg])
            .current_dir(&nested)
            .env("YYLO_STATE_DIR", &state)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let printed = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            printed.trim(),
            canon_proj.join(".git").join("yylo-ledger").join("wiki").to_string_lossy()
        );
        assert_eq!(printed.lines().count(), 1);
    }

    // 2. Only .yylo/wiki exists -> picks .yylo/wiki
    fs::create_dir_all(proj.join(".yylo").join("wiki")).unwrap();
    let out_yylo = Command::new(&yy)
        .args(["wiki", "--path"])
        .current_dir(&nested)
        .env("YYLO_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(out_yylo.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out_yylo.stdout).trim(),
        canon_proj.join(".yylo").join("wiki").to_string_lossy()
    );

    // 3. Both exist -> prefers .juno_task/wiki
    fs::create_dir_all(proj.join(".juno_task").join("wiki")).unwrap();
    let out_juno = Command::new(&yy)
        .args(["wiki", "--path"])
        .current_dir(&nested)
        .env("YYLO_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(out_juno.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out_juno.stdout).trim(),
        canon_proj.join(".juno_task").join("wiki").to_string_lossy()
    );

    // 4. Other wiki subcommands still delegate to yylo-ledger wiki
    let out_search = Command::new(&yy)
        .args(["wiki", "search", "architecture"])
        .current_dir(&nested)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(out_search.status.success());
    let search_txt = String::from_utf8_lossy(&out_search.stdout);
    assert!(search_txt.contains("\"binary\":\"yylo-ledger\""), "{search_txt}");
    assert!(
        search_txt.contains("\"args\":[\"wiki\",\"search\",\"architecture\"]"),
        "{search_txt}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn preseeded_pi_header_bundled_antigravity_and_doctor_info_sessions_polish_e2e() {
    let root = make_temp_dir("dogfood-polish");
    let proj = root.join("proj");
    let state = root.join("state");
    let bins = root.join("bins");
    fs::create_dir_all(proj.join(".git")).unwrap();
    fs::create_dir_all(&bins).unwrap();
    let yy = symlink_surface(&bins, "yy");
    let ypl = symlink_surface(&bins, "ypl");
    let ygl = symlink_surface(&bins, "ygl");

    // 1. Fresh ypl pre-seeds 1-line Pi v3 JSONL header matching our exact UUIDv7
    let out_ypl = Command::new(&ypl)
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "polish-scope")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(out_ypl.status.success(), "{}", String::from_utf8_lossy(&out_ypl.stderr));
    let ypl_json = String::from_utf8_lossy(&out_ypl.stdout);
    let sid = extract_json_field(&ypl_json, "session_id").unwrap();
    let spath = extract_json_field(&ypl_json, "session_path").unwrap();
    let seeded = fs::read_to_string(&spath).unwrap();
    assert_eq!(seeded.lines().count(), 1, "expected 1-line header: {seeded}");
    assert!(seeded.contains("\"type\":\"session\""));
    assert!(seeded.contains("\"version\":3"));
    assert!(seeded.contains(&format!("\"id\":\"{sid}\"")));
    assert_eq!(
        Path::new(&spath).file_stem().unwrap().to_string_lossy(),
        sid
    );

    // 2. Bundled assets/antigravity/antigravity.js resolves automatically without explicit override
    let out_ygl = Command::new(&ygl)
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "polish-ygl-scope")
        .env_remove("YYLO_ANTIGRAVITY_PI_EXTENSION")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(out_ygl.status.success(), "{}", String::from_utf8_lossy(&out_ygl.stderr));
    let ygl_json = String::from_utf8_lossy(&out_ygl.stdout);
    assert!(
        ygl_json.contains("assets/antigravity/antigravity.js"),
        "expected bundled antigravity.js: {ygl_json}"
    );
    assert!(!ygl_json.contains("/../"), "expected canonical path in ygl args: {ygl_json}");

    // 3. yy doctor, yy info, and yy sessions format UTC ISO-8601 timestamps, model=native, and canonical paths
    for sub in ["doctor", "info", "sessions"] {
        let out = Command::new(&yy)
            .arg(sub)
            .current_dir(&proj)
            .env("YYLO_STATE_DIR", &state)
            .env("YYLO_SCOPE", "polish-scope")
            .env_remove("YYLO_ANTIGRAVITY_PI_EXTENSION")
            .output()
            .unwrap();
        assert!(out.status.success(), "{sub} failed: {}", String::from_utf8_lossy(&out.stderr));
        let txt = String::from_utf8_lossy(&out.stdout);
        assert!(txt.contains("model=native"), "{sub} missing model=native:\n{txt}");
        assert!(txt.contains("Z"), "{sub} missing UTC ISO-8601 timestamp:\n{txt}");
        assert!(
            !txt.contains("model=default"),
            "{sub} should not use model=default:\n{txt}"
        );
        if sub == "doctor" {
            assert!(
                txt.contains("assets/antigravity/antigravity.js"),
                "doctor should resolve bundled antigravity.js:\n{txt}"
            );
            assert!(
                !txt.contains("/../"),
                "doctor should canonicalize paths without '..':\n{txt}"
            );
        }
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn pi_sync_mjs_confirm_commands_and_empty_session_shutdown_cleanup_e2e() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let sync_mjs = manifest_dir.join("assets").join("yylo-pi-sync.mjs");
    let root = make_temp_dir("pi-sync-js");
    let empty_session = root.join("empty.jsonl");
    let nonempty_session = root.join("nonempty.jsonl");
    fs::write(
        &empty_session,
        "{\"type\":\"session\",\"version\":3,\"id\":\"s-empty\",\"timestamp\":\"2026-12-26T00:00:00Z\",\"cwd\":\"/tmp\"}\n",
    )
    .unwrap();
    fs::write(
        &nonempty_session,
        "{\"type\":\"session\",\"version\":3,\"id\":\"s-used\",\"timestamp\":\"2026-12-26T00:00:00Z\",\"cwd\":\"/tmp\"}\n\
         {\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
    )
    .unwrap();

    let script = r#"
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

const mod = await import(pathToFileURL(process.env.SYNC_MJS).href);
const handlers = new Map();
const fakePi = { on: (ev, fn) => handlers.set(ev, fn) };
mod.default(fakePi);

const toolCall = handlers.get('tool_call');
const shutdown = handlers.get('session_shutdown');
assert.ok(toolCall, 'tool_call handler registered');
assert.ok(shutdown, 'session_shutdown handler registered');

// 1. Deny takes priority over confirm (git push --force)
let confirmCalls = 0;
const uiCtxApprove = {
  hasUI: true,
  ui: { confirm: async () => { confirmCalls += 1; return true; } },
};
const deniedRes = await toolCall({ input: { command: 'git   push  --force origin main' } }, uiCtxApprove);
assert.equal(deniedRes?.block, true);
assert.equal(confirmCalls, 0);

// 2. Headless confirm_commands blocks
const headlessRes = await toolCall({ input: { command: 'git   push origin main' } }, { hasUI: false });
assert.equal(headlessRes?.block, true);
assert.match(headlessRes?.reason || '', /confirm_commands requires interactive confirmation/);

// 3. Interactive confirm_commands allows when confirmed
const approvedRes = await toolCall({ input: { command: 'git push origin main' } }, uiCtxApprove);
assert.equal(approvedRes, undefined);
assert.equal(confirmCalls, 1);

// 4. Interactive confirm_commands blocks when declined
const uiCtxDecline = { hasUI: true, ui: { confirm: async () => false } };
const declinedRes = await toolCall({ input: { command: 'git reset --hard HEAD~1' } }, uiCtxDecline);
assert.equal(declinedRes?.block, true);

// 5. Boundary-aware matcher does not false-positive
const benignRes = await toolCall({ input: { command: 'git push-helper --status' } }, { hasUI: false });
assert.equal(benignRes, undefined);

// 6. session_shutdown unlinks <= 1-line empty session file and preserves >= 2-line file
shutdown({ sessionFile: process.env.EMPTY_SESSION }, {});
assert.equal(existsSync(process.env.EMPTY_SESSION), false, 'empty session should be unlinked');

shutdown({ sessionFile: process.env.NONEMPTY_SESSION }, {});
assert.equal(existsSync(process.env.NONEMPTY_SESSION), true, 'non-empty session must be kept');
"#;

    let out = Command::new("node")
        .args(["--input-type=module", "-e", script])
        .env("SYNC_MJS", &sync_mjs)
        .env("EMPTY_SESSION", &empty_session)
        .env("NONEMPTY_SESSION", &nonempty_session)
        .env("YYLO_DENY_COMMANDS", "git push --force\nrm -rf /")
        .env("YYLO_CONFIRM_COMMANDS", "git push\ngit reset --hard")
        .output()
        .unwrap();

    let _ = fs::remove_dir_all(&root);
    assert!(
        out.status.success(),
        "node test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[cfg(unix)]
fn pi_sync_mjs_blocks_command_and_path_bypasses_and_enforces_0600_e2e() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let sync_mjs = manifest_dir.join("assets").join("yylo-pi-sync.mjs");
    let root = make_temp_dir("pi-sync-sec");
    let scope_file = root.join("scopes").join("s_test");

    let script = r#"
import assert from 'node:assert/strict';
import { statSync, unlinkSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

const mod = await import(pathToFileURL(process.env.SYNC_MJS).href);
const handlers = new Map();
const fakePi = { on: (ev, fn) => handlers.set(ev, fn) };
mod.default(fakePi);

const toolCall = handlers.get('tool_call');
const toolResult = handlers.get('tool_result');
const sessionStart = handlers.get('session_start');

// 1. Command bypass regressions
for (const cmd of [
  'rm -fr /',
  'rm -r -f /',
  'rm -rf /*',
  'rm -rf //',
  '/bin/rm -rf /',
  'sudo -u root rm -rf /',
  'command rm -rf /',
  'git push -f origin main',
  'git push origin main --force',
  'git -C /repo push --force',
  'git push origin +main',
  '/usr/local/bin/npm publish',
  'cat .env',
  'head ./config/../.env.production',
  'cat < certs/tls.pem',
]) {
  const res = await toolCall({ input: { command: cmd } }, { hasUI: false });
  assert.equal(res?.block, true, `expected command to be blocked: ${cmd}`);
}

// 2. Confirm bypass regressions (git -C /repo push, git -C /repo reset --hard)
for (const cmd of ['git -C /repo push origin main', '/usr/bin/git -C /repo reset --hard HEAD~1']) {
  const res = await toolCall({ input: { command: cmd } }, { hasUI: false });
  assert.equal(res?.block, true, `expected confirm command blocked headless: ${cmd}`);
  assert.match(res?.reason || '', /confirm_commands/);
}

// 3. Path traversal bypass regression
const pathRes = await toolCall({ input: { path: 'foo/../.env' } }, { hasUI: false });
assert.equal(pathRes?.block, true, 'expected foo/../.env to be blocked');

// 4. Pointer written via session_start must be 0600
sessionStart({ sessionId: 'sid-sec', sessionFile: '/tmp/sid-sec.jsonl' }, {});
const scopeMode = statSync(process.env.YYLO_SCOPE_FILE).mode & 0o777;
assert.equal(scopeMode, 0o600, `expected 0600 scope pointer, got ${scopeMode.toString(8)}`);

// 5. Truncated tool_result receipt in tmpdir must be 0600
const big = 'A'.repeat(2048);
const tr = toolResult({ content: [{ type: 'text', text: big }] });
assert.ok(Array.isArray(tr?.content));
const m = /full output: ([^\]]+)\]/.exec(tr.content[0].text);
assert.ok(m, `receipt path missing in: ${tr.content[0].text}`);
const receiptPath = m[1];
const receiptMode = statSync(receiptPath).mode & 0o777;
assert.equal(receiptMode, 0o600, `expected 0600 receipt, got ${receiptMode.toString(8)}`);
unlinkSync(receiptPath);
"#;

    let out = Command::new("node")
        .args(["--input-type=module", "-e", script])
        .env("SYNC_MJS", &sync_mjs)
        .env("YYLO_SCOPE_FILE", &scope_file)
        .env("YYLO_DENY_COMMANDS", "rm -rf /\ngit push --force\nnpm publish")
        .env("YYLO_CONFIRM_COMMANDS", "git push\ngit reset --hard")
        .env("YYLO_DENY_PATHS", ".env\n.env.*\n*.pem\n*.key")
        .env("YYLO_MAX_TOOL_OUTPUT_BYTES", "256")
        .output()
        .unwrap();

    let _ = fs::remove_dir_all(&root);
    assert!(
        out.status.success(),
        "node security test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[cfg(unix)]
fn codex_hook_handles_tricky_json_preserves_path_and_sets_0600_e2e() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let hook = manifest_dir.join("assets").join("yylo-codex-hook.sh");
    let root = make_temp_dir("codex-hook");
    let scope_file = root.join("scopes").join("s_codex");

    // Payload with "session_id" appearing earlier inside another string value AND escaped quotes in path
    let payload = "{\n  \"cwd\": \"/tmp/dir with \\\"session_id\\\" mention\",\n  \"session_id\": \"0195-real-codex-id\",\n  \"transcript_path\": \"/tmp/my \\\"quoted\\\"/rollout.jsonl\"\n}\n";

    let mut child = Command::new("sh")
        .arg(&hook)
        .env("YYLO_SCOPE_FILE", &scope_file)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(payload.as_bytes()).unwrap();
    let status = child.wait().unwrap();
    assert!(status.success());

    let content = fs::read_to_string(&scope_file).unwrap();
    assert!(content.contains("session_id=0195-real-codex-id\n"), "{content}");
    assert!(
        content.contains("session_path=/tmp/my \"quoted\"/rollout.jsonl\n"),
        "{content}"
    );
    let mode = fs::metadata(&scope_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "codex hook must write 0600 pointer, got {:o}", mode);

    // Second hook invocation without transcript_path must preserve existing session_path!
    let payload2 = "{\"session_id\":\"0195-real-codex-id-2\"}\n";
    let mut child2 = Command::new("sh")
        .arg(&hook)
        .env("YYLO_SCOPE_FILE", &scope_file)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child2.stdin.as_mut().unwrap().write_all(payload2.as_bytes()).unwrap();
    assert!(child2.wait().unwrap().success());

    let content2 = fs::read_to_string(&scope_file).unwrap();
    assert!(content2.contains("session_id=0195-real-codex-id-2\n"), "{content2}");
    assert!(
        content2.contains("session_path=/tmp/my \"quoted\"/rollout.jsonl\n"),
        "missing transcript_path must preserve previous session_path:\n{content2}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn yylo_switch_handles_empty_path_trailing_slashes_and_shadowing_e2e() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let switcher = manifest_dir.join("scripts").join("yylo-switch");
    let root = make_temp_dir("switch-edge");
    let v3_bin = root.join("v3bin");
    let local_bin = root.join("localbin");
    let nvm_bin = root.join("nvmbin");
    fs::create_dir_all(&v3_bin).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::create_dir_all(&nvm_bin).unwrap();

    // Minimal fake executables
    for p in [v3_bin.join("yy"), nvm_bin.join("yy")] {
        fs::write(&p, "#!/bin/sh\necho 'yylo 0.3.1 (yy)'\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // 1. Empty PATH must NOT crash with `entries[@]: unbound variable` or `dirname: No such file`
    let empty_v2 = Command::new("/bin/bash")
        .args([switcher.to_str().unwrap(), "v2"])
        .env("PATH", "")
        .env("YYLO_V3_BIN_DIR", &v3_bin)
        .env("YYLO_LOCAL_BIN", &local_bin)
        .output()
        .unwrap();
    assert!(
        empty_v2.status.success(),
        "empty PATH v2 failed: {}",
        String::from_utf8_lossy(&empty_v2.stderr)
    );

    // 2. Trailing slash in PATH must still be stripped when switching to v2
    let trail_v2 = Command::new("/bin/bash")
        .args([switcher.to_str().unwrap(), "v2"])
        .env("PATH", format!("{}/:/usr/bin:/bin", v3_bin.display()))
        .env("YYLO_V3_BIN_DIR", &v3_bin)
        .env("YYLO_LOCAL_BIN", &local_bin)
        .output()
        .unwrap();
    assert!(trail_v2.status.success());
    let trail_out = String::from_utf8_lossy(&trail_v2.stdout);
    assert!(
        !trail_out.contains(&v3_bin.to_string_lossy().into_owned()),
        "v3 bin dir with trailing slash was not stripped: {trail_out}"
    );

    // 3. `global rust` must not create broken symlinks for absent aliases, must not abort under set -e,
    //    and must warn when an earlier PATH entry (e.g. nvm) shadows $LOCAL_BIN/yy
    let global_out = Command::new("/bin/bash")
        .args([switcher.to_str().unwrap(), "global", "rust"])
        .env(
            "PATH",
            format!("{}:{}:/usr/bin:/bin", nvm_bin.display(), local_bin.display()),
        )
        .env("YYLO_V3_BIN_DIR", &v3_bin)
        .env("YYLO_LOCAL_BIN", &local_bin)
        .output()
        .unwrap();
    assert!(
        global_out.status.success(),
        "global rust failed: {}",
        String::from_utf8_lossy(&global_out.stderr)
    );
    assert!(local_bin.join("yy").exists());
    assert!(
        !local_bin.join("ypl").exists() && fs::symlink_metadata(local_bin.join("ypl")).is_err(),
        "must not create broken symlink for missing ypl"
    );
    let stderr = String::from_utf8_lossy(&global_out.stderr);
    assert!(
        stderr.contains("precedes"),
        "expected PATH shadowing warning in stderr: {stderr}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn v031_cli_meta_passthrough_flag_pairing_and_ledger_override_e2e() {
    let root = make_temp_dir("v031-e2e");
    let proj = root.join("proj");
    let state = root.join("state");
    let bins = root.join("bins");
    fs::create_dir_all(proj.join(".git")).unwrap();
    fs::create_dir_all(&bins).unwrap();

    let yy = symlink_surface(&bins, "yy");
    let ypl = symlink_surface(&bins, "ypl");
    let ygg = symlink_surface(&bins, "ygg");
    let ycd = symlink_surface(&bins, "ycd");

    // 1. `ypl -- --version` must NOT leak any session .jsonl or write scopes/
    let ver = Command::new(&ypl)
        .args(["--", "--version"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "meta-e2e")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(ver.status.success(), "{}", String::from_utf8_lossy(&ver.stderr));
    let ver_out = String::from_utf8_lossy(&ver.stdout);
    assert!(!ver_out.contains("\"--session\""), "{ver_out}");
    assert!(!state.exists(), "meta passthrough must not create state dir");

    // 2. `ygg --mode plan` must NOT turn `plan` into `-i plan`
    let ygg_mode = Command::new(&ygg)
        .args(["--mode", "plan"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "ygg-mode")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(ygg_mode.status.success());
    let ygg_out = String::from_utf8_lossy(&ygg_mode.stdout);
    assert!(ygg_out.contains("\"--mode\",\"plan\""), "{ygg_out}");
    assert!(!ygg_out.contains("\"-i\""), "{ygg_out}");

    // 3. `ycd fork -p "try plan B"` with no prior codex session must fail cleanly (no invalid `--last`)
    let empty_codex_home = root.join("empty-codex");
    fs::create_dir_all(&empty_codex_home).unwrap();
    let bad_fork = Command::new(&ycd)
        .args(["fork", "-p", "try plan B"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "ycd-fork-fail")
        .env("CODEX_HOME", &empty_codex_home)
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(!bad_fork.status.success(), "codex exec fork without session id must fail");
    let fork_err = String::from_utf8_lossy(&bad_fork.stderr);
    assert!(
        fork_err.contains("codex exec fork requires an explicit session ID"),
        "{fork_err}"
    );

    // 4. `yy -f json ledger list` dispatches to yylo-ledger with `-f json list`
    let led = Command::new(&yy)
        .args(["-f", "json", "ledger", "list"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(led.status.success());
    let led_out = String::from_utf8_lossy(&led.stdout);
    assert!(led_out.contains("\"binary\":\"yylo-ledger\""), "{led_out}");
    assert!(led_out.contains("\"args\":[\"-f\",\"json\",\"list\"]"), "{led_out}");

    // 5. Invalid YYLO_LEDGER_BIN must fail with 127 instead of silently falling back
    let bad_led = Command::new(&yy)
        .args(["ledger", "list"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_LEDGER_BIN", "/nonexistent/yylo-ledger-missing")
        .output()
        .unwrap();
    assert_eq!(bad_led.status.code(), Some(127));
    let bad_led_err = String::from_utf8_lossy(&bad_led.stderr);
    assert!(bad_led_err.contains("YYLO_LEDGER_BIN"), "{bad_led_err}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn antigravity_acp_and_extension_respect_yylo_agy_bin_and_new_session_reason_e2e() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let acp_mjs = manifest_dir
        .join("assets")
        .join("antigravity")
        .join("antigravity-acp.mjs");
    let ext_js = manifest_dir
        .join("assets")
        .join("antigravity")
        .join("antigravity.js");

    let script = r#"
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

// 1. antigravity-acp.mjs honors YYLO_AGY_BIN and guards send() when closed
const acpSrc = readFileSync(process.env.ACP_MJS, 'utf8');
assert.match(acpSrc, /process\.env\.YYLO_AGY_BIN/);
const { Antigravity } = await import(pathToFileURL(process.env.ACP_MJS).href);
const client = new Antigravity({});
client.closed = true;
// Must not throw when closed / no child process
client.send({ method: 'ping' });

// 2. antigravity.js only reads YYLO_ANTIGRAVITY_SESSION on startup, NOT on /new
const extSrc = readFileSync(process.env.EXT_JS, 'utf8');
assert.match(extSrc, /!event\?\.reason \|\| event\.reason === 'startup'/);
"#;

    let out = Command::new("node")
        .args(["--input-type=module", "-e", script])
        .env("ACP_MJS", &acp_mjs)
        .env("EXT_JS", &ext_js)
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "antigravity node test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[cfg(unix)]
fn round2_pi_sync_newline_quoted_path_keys_and_tool_result_utf8_e2e() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let sync_mjs = manifest_dir.join("assets").join("yylo-pi-sync.mjs");
    let ext_js = manifest_dir
        .join("assets")
        .join("antigravity")
        .join("antigravity.js");

    let script = r#"
import assert from 'node:assert/strict';
import { readFileSync, unlinkSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

const mod = await import(pathToFileURL(process.env.SYNC_MJS).href);
const handlers = new Map();
mod.default({ on: (ev, fn) => handlers.set(ev, fn) });
const toolCall = handlers.get('tool_call');
const toolResult = handlers.get('tool_result');

// 1. Newline chaining, quoted tokens, backslash escapes, eval, and no-space redirections
for (const cmd of [
  'echo ok\nrm -rf /',
  'echo ok\nrm -fr /',
  'echo ok\r\ngit push -f origin main',
  'rm -rf "/"',
  "rm -fr '/'",
  '"rm" -rf /',
  'git push "--force"',
  '\\rm -rf /',
  'eval "echo hi; rm -fr /"',
  'rm -rf \\\n/',
  'echo "$(rm -fr /)"',
  'cat<.env',
  'cat {.env,README.md}',
]) {
  const res = await toolCall({ input: { command: cmd } }, { hasUI: false });
  assert.equal(res?.block, true, `expected block for command: ${JSON.stringify(cmd)}`);
}

// Confirm commands after newline or quoted tokens
for (const cmd of [
  'echo ok\ngit -C /repo push origin feat',
  'git "reset" "--hard" HEAD~1',
]) {
  const res = await toolCall({ input: { command: cmd } }, { hasUI: false });
  assert.equal(res?.block, true, `expected headless confirm block for: ${JSON.stringify(cmd)}`);
  assert.match(res?.reason || '', /confirm_commands/);
}

// 2. All path-like input keys (including secondary destination when path is safe!)
for (const input of [
  { filePath: 'config/.env' },
  { file: 'certs/prod.pem' },
  { target_file: 'secrets/id.key' },
  { path: 'src/safe.rs', destination: '.env.local' },
  { paths: ['README.md', 'deploy/.env.production'] },
]) {
  const res = await toolCall({ input }, { hasUI: false });
  assert.equal(res?.block, true, `expected denied path block for: ${JSON.stringify(input)}`);
}

// 3. tool_result preserves image blocks and never splits UTF-16 surrogate pairs on emojis
const emojiBody = '🚀'.repeat(200) + '漢'.repeat(200);
const imgBlock = { type: 'image', data: 'AAAA', mimeType: 'image/png' };
const tr = toolResult({ content: [{ type: 'text', text: emojiBody }, imgBlock] });
assert.equal(tr.content.length, 2, 'non-text image block must be preserved');
assert.deepEqual(tr.content[1], imgBlock);
const txt = tr.content[0].text;
assert.ok(Buffer.byteLength(txt, 'utf8') <= 256, `exceeded maxBytes: ${Buffer.byteLength(txt, 'utf8')}`);
assert.equal(txt.isWellFormed ? txt.isWellFormed() : true, true, 'must not contain lone surrogates');
const m = /full output: ([^\]]+)\]/.exec(txt);
if (m) unlinkSync(m[1]);

// 4. antigravity.js diagnostic uses surrogate-safe slicing
const extSrc = readFileSync(process.env.EXT_JS, 'utf8');
assert.match(extSrc, /sliceSafeUtf16/);
"#;

    let out = Command::new("node")
        .args(["--input-type=module", "-e", script])
        .env("SYNC_MJS", &sync_mjs)
        .env("EXT_JS", &ext_js)
        .env("YYLO_DENY_COMMANDS", "rm -rf /\ngit push --force\nnpm publish")
        .env("YYLO_CONFIRM_COMMANDS", "git push\ngit reset --hard")
        .env("YYLO_DENY_PATHS", ".env\n.env.*\n*.pem\n*.key")
        .env("YYLO_MAX_TOOL_OUTPUT_BYTES", "256")
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "round2 node test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[cfg(unix)]
fn round2_codex_hook_unicode_escapes_escaped_slash_and_nested_keys_e2e() {
    use std::io::Write;

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let hook = manifest_dir.join("assets").join("yylo-codex-hook.sh");
    let root = make_temp_dir("codex-hook-r2");
    // Missing deeply nested parent dir must be created automatically
    let scope_file = root.join("nested").join("scopes").join("s_codex_r2");

    // Multi-line JSON with nested session_id, escaped `\/`, `\u0020`, `\u00e9` (é), and surrogate pair emoji `\uD83D\uDE80` (🚀)
    let payload = concat!(
        "{\n",
        "  \"meta\": {\"session_id\": \"nested-wrong-id\", \"transcript_path\": \"/wrong/path\"},\n",
        "  \"session_id\": \"real-top-codex-99\",\n",
        "  \"transcript_path\": \"\\/tmp\\/caf\\u00e9\\u0020\\uD83D\\uDE80\\/rollout.jsonl\"\n",
        "}\n"
    );

    let mut child = Command::new("sh")
        .arg(&hook)
        .env("YYLO_SCOPE_FILE", &scope_file)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(payload.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success());

    let content = fs::read_to_string(&scope_file).unwrap();
    assert!(
        content.contains("session_id=real-top-codex-99\n"),
        "expected top-level session_id, got:\n{content}"
    );
    assert!(
        content.contains("session_path=/tmp/café 🚀/rollout.jsonl\n"),
        "expected decoded \\/ and \\uXXXX path, got:\n{content}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn round2_yylo_switch_spaces_idempotent_backup_and_status_accuracy_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let switcher = manifest_dir.join("scripts").join("yylo-switch");
    let root = make_temp_dir("switch-r2");
    let v3_bin_a = root.join("v3 bin a");
    let v3_bin_b = root.join("v3 bin b");
    let local_bin = root.join("local bin dir");
    fs::create_dir_all(&v3_bin_a).unwrap();
    fs::create_dir_all(&v3_bin_b).unwrap();
    fs::create_dir_all(&local_bin).unwrap();

    // Fake v3 binaries in both dirs with spaces in path
    for dir in [&v3_bin_a, &v3_bin_b] {
        for (name, body) in [
            ("yy", "#!/bin/sh\necho 'yylo 0.3.2 (yy)'\necho 'extra line 2'\n"),
            ("yylo-ledger", "#!/bin/sh\necho 'yylo-ledger 1.0.0'\n"),
        ] {
            let p = dir.join(name);
            fs::write(&p, body).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    // Existing Python v2 yylo-ledger in local_bin
    let py_orig = local_bin.join("yylo-ledger");
    fs::write(&py_orig, "#!/bin/sh\necho 'python-v2-ledger'\n").unwrap();
    fs::set_permissions(&py_orig, fs::Permissions::from_mode(0o755)).unwrap();

    // 1. Run `global rust` twice (second time from a DIFFERENT v3 bin dir) -> backup must NOT be clobbered!
    for dir in [&v3_bin_a, &v3_bin_b] {
        let out = Command::new("/bin/bash")
            .args([switcher.to_str().unwrap(), "global", "rust"])
            .env("PATH", format!("{}:/usr/bin:/bin", local_bin.display()))
            .env("YYLO_V3_BIN_DIR", dir)
            .env("YYLO_LOCAL_BIN", &local_bin)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "global rust failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. `status` with Rust yy printing multiple lines must succeed cleanly without SIGPIPE/unknown
    let st_rust = Command::new("/bin/bash")
        .args([switcher.to_str().unwrap(), "status"])
        .env("PATH", format!("{}:/usr/bin:/bin", local_bin.display()))
        .env("YYLO_V3_BIN_DIR", &v3_bin_b)
        .env("YYLO_LOCAL_BIN", &local_bin)
        .output()
        .unwrap();
    assert!(st_rust.status.success());
    let st_rust_out = String::from_utf8_lossy(&st_rust.stdout);
    assert!(st_rust_out.contains("rust (yylo 0.3.2 (yy))"), "{st_rust_out}");
    assert!(!st_rust_out.contains("unknown"), "{st_rust_out}");

    // 3. `global v2` must restore the ORIGINAL Python v2 ledger (NOT v3_bin_a's Rust symlink!)
    let back = Command::new("/bin/bash")
        .args([switcher.to_str().unwrap(), "global", "v2"])
        .env("PATH", format!("{}:/usr/bin:/bin", local_bin.display()))
        .env("YYLO_V3_BIN_DIR", &v3_bin_b)
        .env("YYLO_LOCAL_BIN", &local_bin)
        .output()
        .unwrap();
    assert!(back.status.success());
    let restored = fs::read_to_string(local_bin.join("yylo-ledger")).unwrap();
    assert!(restored.contains("python-v2-ledger"), "backup was clobbered:\n{restored}");

    // 4. `status` when yy is missing from PATH must NOT say `v2 (legacy)`
    let st_missing = Command::new("/bin/bash")
        .args([switcher.to_str().unwrap(), "status"])
        .env("PATH", "/usr/bin:/bin")
        .env("YYLO_V3_BIN_DIR", &v3_bin_b)
        .env("YYLO_LOCAL_BIN", &local_bin)
        .output()
        .unwrap();
    assert!(st_missing.status.success());
    let st_missing_out = String::from_utf8_lossy(&st_missing.stdout);
    assert!(
        st_missing_out.contains("none (yy not found on PATH)"),
        "expected missing mode, got:\n{st_missing_out}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn round2_ygl_print_auto_exit_list_models_meta_and_use_corrupt_config_e2e() {
    let root = make_temp_dir("r2-cli-e2e");
    let proj = root.join("proj");
    let state = root.join("state");
    let bins = root.join("bins");
    let fake_ext = root.join("antigravity.js");
    fs::create_dir_all(proj.join(".git")).unwrap();
    fs::create_dir_all(&bins).unwrap();
    fs::write(&fake_ext, "export default function() {}\n").unwrap();

    let yy = symlink_surface(&bins, "yy");
    let ygl = symlink_surface(&bins, "ygl");

    // 1. `ygl --list-models gemini` must be treated as meta passthrough (zero state writes!)
    let lm = Command::new(&ygl)
        .args(["--list-models", "gemini"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "r2-ygl-meta")
        .env("YYLO_ANTIGRAVITY_PI_EXTENSION", &fake_ext)
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(lm.status.success(), "{}", String::from_utf8_lossy(&lm.stderr));
    assert!(!state.exists(), "ygl --list-models gemini must not leak state/jsonl");

    // 2. `ygl --print "explain"` must emit `-p` in args (headless mode)
    let pr = Command::new(&ygl)
        .args(["--print", "explain"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "r2-ygl-print")
        .env("YYLO_ANTIGRAVITY_PI_EXTENSION", &fake_ext)
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(pr.status.success(), "{}", String::from_utf8_lossy(&pr.stderr));
    let pr_out = String::from_utf8_lossy(&pr.stdout);
    assert!(pr_out.contains("\"-p\",\"explain\""), "{pr_out}");

    // 3. `yy use` refuses to wipe corrupt `.yylo/config.toml`
    fs::create_dir_all(proj.join(".yylo")).unwrap();
    let corrupt_cfg = "[safeguards]\ndeny_paths = [\".env\", \"keep-me.key\"]\n[unterminated\n";
    fs::write(proj.join(".yylo/config.toml"), corrupt_cfg).unwrap();
    let bad_use = Command::new(&yy)
        .args(["use", "codex"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(!bad_use.status.success(), "yy use must fail on corrupt config");
    assert_eq!(
        fs::read_to_string(proj.join(".yylo/config.toml")).unwrap(),
        corrupt_cfg
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn v033_prompt_file_no_hooks_and_pi_auth_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let root = make_temp_dir("v033-e2e");
    let proj = root.join("proj");
    let state = root.join("state");
    let bins = root.join("bins");
    let assets = root.join("assets");
    fs::create_dir_all(proj.join(".git")).unwrap();
    fs::create_dir_all(&bins).unwrap();
    fs::create_dir_all(&assets).unwrap();

    let fake_sync = assets.join("yylo-pi-sync.mjs");
    fs::write(&fake_sync, "export default function() {}\n").unwrap();
    let fake_ext = assets.join("antigravity.js");
    fs::write(&fake_ext, "export default function() {}\n").unwrap();

    let yy = symlink_surface(&bins, "yy");
    let ypl = symlink_surface(&bins, "ypl");
    let ygg = symlink_surface(&bins, "ygg");
    let ygl = symlink_surface(&bins, "ygl");
    let ycd = symlink_surface(&bins, "ycd");

    // ------------------------------------------------------------------
    // 1. --prompt-file / -pp E2E (valid, missing, empty, conflict, --live, ypl/ygg/ycd)
    // ------------------------------------------------------------------
    let prompt_file = root.join("task.md");
    fs::write(&prompt_file, "Summarize Cargo.toml cleanly").unwrap();
    let empty_file = root.join("empty.md");
    fs::write(&empty_file, "   \n  ").unwrap();
    let missing_file = root.join("missing.md");

    // Valid on ypl (headless -p), ygg (headless -p), ycd (non-interactive exec)
    let pf_ypl = Command::new(&ypl)
        .args(["-pp", prompt_file.to_str().unwrap()])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "v033-pf-ypl")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(pf_ypl.status.success(), "{}", String::from_utf8_lossy(&pf_ypl.stderr));
    let pf_ypl_out = String::from_utf8_lossy(&pf_ypl.stdout);
    assert!(
        pf_ypl_out.contains("\"-p\",\"Summarize Cargo.toml cleanly\""),
        "{pf_ypl_out}"
    );

    let pf_ygg = Command::new(&ygg)
        .args([format!("--prompt-file={}", prompt_file.display())])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "v033-pf-ygg")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(pf_ygg.status.success(), "{}", String::from_utf8_lossy(&pf_ygg.stderr));
    let pf_ygg_out = String::from_utf8_lossy(&pf_ygg.stdout);
    assert!(
        pf_ygg_out.contains("\"-p\",\"Summarize Cargo.toml cleanly\""),
        "{pf_ygg_out}"
    );

    let pf_ycd = Command::new(&ycd)
        .args([format!("-pp={}", prompt_file.display())])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "v033-pf-ycd")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(pf_ycd.status.success(), "{}", String::from_utf8_lossy(&pf_ycd.stderr));
    let pf_ycd_out = String::from_utf8_lossy(&pf_ycd.stdout);
    assert!(pf_ycd_out.contains("\"exec\""), "{pf_ycd_out}");
    assert!(
        pf_ycd_out.contains("\"Summarize Cargo.toml cleanly\""),
        "{pf_ycd_out}"
    );

    // --live override keeps interactive mode on ypl (no -p) and ygg (-i instead of -p)
    let pf_live_ygg = Command::new(&ygg)
        .args(["--prompt-file", prompt_file.to_str().unwrap(), "--live"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "v033-pf-live")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(pf_live_ygg.status.success());
    let pf_live_out = String::from_utf8_lossy(&pf_live_ygg.stdout);
    assert!(
        pf_live_out.contains("\"-i\",\"Summarize Cargo.toml cleanly\""),
        "{pf_live_out}"
    );

    // Error cases: missing file, empty file, conflict with -p
    for bad_args in [
        vec!["-pp", missing_file.to_str().unwrap()],
        vec!["--prompt-file", empty_file.to_str().unwrap()],
        vec!["-p", "inline", "-pp", prompt_file.to_str().unwrap()],
    ] {
        let out = Command::new(&ypl)
            .args(&bad_args)
            .current_dir(&proj)
            .env("YYLO_STATE_DIR", &state)
            .env("YYLO_DRY_RUN_EXEC", "1")
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "expected failure for {bad_args:?}, got stdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // ------------------------------------------------------------------
    // 2. --no-hooks / --no-hook E2E (omits -e yylo-pi-sync.mjs & safeguard envs on ypl and ygl)
    // ------------------------------------------------------------------
    let probe_pi = root.join("probe-pi.sh");
    fs::write(
        &probe_pi,
        "#!/bin/sh\nprintf 'ARGS:'\nfor a in \"$@\"; do printf '[%s]' \"$a\"; done\nprintf '\\n'\nenv\n",
    )
    .unwrap();
    fs::set_permissions(&probe_pi, fs::Permissions::from_mode(0o755)).unwrap();

    // Baseline ypl WITHOUT --no-hooks injects yylo-pi-sync.mjs and safeguard envs
    let ypl_hooks = Command::new(&ypl)
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "v033-hooks-on")
        .env("YYLO_PI_BIN", &probe_pi)
        .env("YYLO_ASSETS_DIR", &assets)
        .env_remove("YYLO_NO_PI_SYNC")
        .env_remove("YYLO_DENY_COMMANDS")
        .env_remove("YYLO_CONFIRM_COMMANDS")
        .env_remove("YYLO_DENY_PATHS")
        .env_remove("YYLO_MAX_TOOL_OUTPUT_BYTES")
        .output()
        .unwrap();
    assert!(ypl_hooks.status.success(), "{}", String::from_utf8_lossy(&ypl_hooks.stderr));
    let ypl_hooks_out = String::from_utf8_lossy(&ypl_hooks.stdout);
    assert!(ypl_hooks_out.contains("yylo-pi-sync.mjs"), "{ypl_hooks_out}");
    assert!(ypl_hooks_out.contains("YYLO_DENY_COMMANDS="), "{ypl_hooks_out}");
    assert!(ypl_hooks_out.contains("YYLO_CONFIRM_COMMANDS="), "{ypl_hooks_out}");
    assert!(ypl_hooks_out.contains("YYLO_DENY_PATHS="), "{ypl_hooks_out}");
    assert!(ypl_hooks_out.contains("YYLO_MAX_TOOL_OUTPUT_BYTES="), "{ypl_hooks_out}");

    // ypl --no-hooks and ygl --no-hook omit yylo-pi-sync.mjs AND safeguard envs
    for (bin, flag, expect_antigravity) in [
        (&ypl, "--no-hooks", false),
        (&ygl, "--no-hook", true),
    ] {
        let out = Command::new(bin)
            .arg(flag)
            .current_dir(&proj)
            .env("YYLO_STATE_DIR", &state)
            .env("YYLO_SCOPE", "v033-no-hooks")
            .env("YYLO_PI_BIN", &probe_pi)
            .env("YYLO_ASSETS_DIR", &assets)
            .env("YYLO_ANTIGRAVITY_PI_EXTENSION", &fake_ext)
            .env_remove("YYLO_NO_PI_SYNC")
            .env_remove("YYLO_DENY_COMMANDS")
            .env_remove("YYLO_CONFIRM_COMMANDS")
            .env_remove("YYLO_DENY_PATHS")
            .env_remove("YYLO_MAX_TOOL_OUTPUT_BYTES")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let txt = String::from_utf8_lossy(&out.stdout);
        assert!(
            !txt.contains("yylo-pi-sync.mjs"),
            "yylo-pi-sync.mjs must be omitted with {flag}:\n{txt}"
        );
        for key in [
            "YYLO_DENY_COMMANDS=",
            "YYLO_CONFIRM_COMMANDS=",
            "YYLO_DENY_PATHS=",
            "YYLO_MAX_TOOL_OUTPUT_BYTES=",
        ] {
            assert!(!txt.contains(key), "{key} must be omitted with {flag}:\n{txt}");
        }
        if expect_antigravity {
            assert!(
                txt.contains("antigravity.js"),
                "ygl --no-hook must still load antigravity.js:\n{txt}"
            );
        }
    }

    // ------------------------------------------------------------------
    // 3. yy pi auth / yy auth / ypl auth <subcmd> vs natural prose + ZERO state writes
    // ------------------------------------------------------------------
    let auth_state = root.join("auth-state");

    let pa1 = Command::new(&yy)
        .args(["pi", "auth", "--help"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &auth_state)
        .env("YYLO_PI_BIN", "/fake/pi")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(pa1.status.success(), "{}", String::from_utf8_lossy(&pa1.stderr));
    assert_eq!(
        String::from_utf8_lossy(&pa1.stdout).trim(),
        r#"{"command":"pi-auth","program":"/fake/pi","args":["auth","--help"]}"#
    );

    let pa2 = Command::new(&yy)
        .args(["auth", "check", "--provider", "openai", "--json"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &auth_state)
        .env("YYLO_PI_BIN", "/fake/pi")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(pa2.status.success(), "{}", String::from_utf8_lossy(&pa2.stderr));
    assert_eq!(
        String::from_utf8_lossy(&pa2.stdout).trim(),
        r#"{"command":"pi-auth","program":"/fake/pi","args":["auth","check","--provider","openai","--json"]}"#
    );

    let pa3 = Command::new(&ypl)
        .args(["auth", "check"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &auth_state)
        .env("YYLO_PI_BIN", "/fake/pi")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(pa3.status.success(), "{}", String::from_utf8_lossy(&pa3.stderr));
    assert_eq!(
        String::from_utf8_lossy(&pa3.stdout).trim(),
        r#"{"command":"pi-auth","program":"/fake/pi","args":["auth","check"]}"#
    );

    // ZERO scope/history/session files created by any `pi auth` invocation!
    assert!(
        !auth_state.exists(),
        "pi auth must NOT create any scope/history/session files in state dir"
    );

    // `ypl auth is broken` must NOT be hijacked by pi auth!
    let prose = Command::new(&ypl)
        .args(["auth", "is", "broken"])
        .current_dir(&proj)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "v033-auth-prose")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(prose.status.success(), "{}", String::from_utf8_lossy(&prose.stderr));
    let prose_out = String::from_utf8_lossy(&prose.stdout);
    assert!(prose_out.contains("\"harness\":\"pi\""), "{prose_out}");
    assert!(prose_out.contains("\"auth is broken\""), "{prose_out}");

    // Version reports current Cargo package version
    let ver = Command::new(&yy).arg("--version").output().unwrap();
    assert!(ver.status.success());
    let expected_ver = format!("yylo {}", env!("CARGO_PKG_VERSION"));
    assert!(
        String::from_utf8_lossy(&ver.stdout).contains(&expected_ver),
        "{}",
        String::from_utf8_lossy(&ver.stdout)
    );

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
fn init_real_git_repo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-C", repo.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q", "-b", "main"]);
    run_git(&["config", "user.name", "YYLO Test"]);
    run_git(&["config", "user.email", "test@yylo.local"]);
    fs::write(repo.join("main.rs"), "fn main() { println!(\"v0\"); }\n").unwrap();
    run_git(&["add", "main.rs"]);
    run_git(&["commit", "-q", "-m", "initial commit"]);
}

#[test]
#[cfg(unix)]
fn v040_checkpoint_undo_diff_e2e() {
    let root = make_temp_dir("v040-ckpt");
    let repo = root.join("repo");
    let state = root.join("state");
    let bins = root.join("bins");
    init_real_git_repo(&repo);
    fs::create_dir_all(&bins).unwrap();
    let yy = symlink_surface(&bins, "yy");

    let head_before = String::from_utf8_lossy(
        &Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();

    // 1. Clean checkpoint
    let c1 = Command::new(&yy)
        .args(["checkpoint", "--label", "baseline", "--json"])
        .current_dir(&repo)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "e2e-ckpt")
        .output()
        .unwrap();
    assert!(c1.status.success(), "{}", String::from_utf8_lossy(&c1.stderr));
    let c1_out = String::from_utf8_lossy(&c1.stdout);
    assert!(c1_out.contains("\"clean\":true"), "{c1_out}");

    // 2. Dirty checkpoint
    fs::write(repo.join("main.rs"), "fn main() { println!(\"v1-good\"); }\n").unwrap();
    let c2 = Command::new(&yy)
        .args(["checkpoint", "--label", "good state", "--json"])
        .current_dir(&repo)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "e2e-ckpt")
        .output()
        .unwrap();
    assert!(c2.status.success(), "{}", String::from_utf8_lossy(&c2.stderr));
    let c2_out = String::from_utf8_lossy(&c2.stdout);
    assert!(c2_out.contains("\"clean\":false"), "{c2_out}");
    assert!(c2_out.contains("refs/yylo/checkpoints/"), "{c2_out}");

    // 3. `yy undo --list` lists checkpoints newest-first
    let list = Command::new(&yy)
        .args(["undo", "--list"])
        .current_dir(&repo)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "e2e-ckpt")
        .output()
        .unwrap();
    assert!(list.status.success());
    let list_out = String::from_utf8_lossy(&list.stdout);
    assert!(list_out.contains("good state"), "{list_out}");

    // 4. Break working tree; `yy diff --stat` and `yy undo` (dry-run) inspect safely
    fs::write(repo.join("main.rs"), "fn main() { panic!(\"broken\"); }\n").unwrap();
    let diff = Command::new(&yy)
        .args(["diff", "--stat"])
        .current_dir(&repo)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "e2e-ckpt")
        .output()
        .unwrap();
    assert!(diff.status.success());
    assert!(String::from_utf8_lossy(&diff.stdout).contains("main.rs"));

    let dry = Command::new(&yy)
        .arg("undo")
        .current_dir(&repo)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "e2e-ckpt")
        .output()
        .unwrap();
    assert!(dry.status.success(), "{}", String::from_utf8_lossy(&dry.stderr));
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("Dry run"), "{dry_out}");
    assert!(dry_out.contains("main.rs"), "{dry_out}");
    assert!(fs::read_to_string(repo.join("main.rs")).unwrap().contains("broken"));

    // 5. `yy undo --apply` restores v1-good without moving HEAD or touching stash list
    let applied = Command::new(&yy)
        .args(["undo", "--apply"])
        .current_dir(&repo)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "e2e-ckpt")
        .output()
        .unwrap();
    assert!(applied.status.success(), "{}", String::from_utf8_lossy(&applied.stderr));
    assert_eq!(
        fs::read_to_string(repo.join("main.rs")).unwrap(),
        "fn main() { println!(\"v1-good\"); }\n"
    );

    let head_after = String::from_utf8_lossy(
        &Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(head_before, head_after);

    let stash_list = String::from_utf8_lossy(
        &Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "stash", "list"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();
    assert!(stash_list.is_empty(), "git stash list must stay empty");

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn v040_sync_push_pull_across_remote_redacts_secrets_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let root = make_temp_dir("v040-sync");
    let bare = root.join("origin.git");
    let machine_a = root.join("machine-a");
    let machine_b = root.join("machine-b");
    let state_a = root.join("state-a");
    let state_b = root.join("state-b");
    let bins = root.join("bins");
    fs::create_dir_all(&bins).unwrap();
    let yy = symlink_surface(&bins, "yy");

    // Create bare remote + clone to Machine A & Machine B
    assert!(Command::new("git")
        .args(["init", "--bare", "-q", "-b", "main", bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    init_real_git_repo(&machine_a);
    assert!(Command::new("git")
        .args(["-C", machine_a.to_str().unwrap(), "remote", "add", "origin", bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["-C", machine_a.to_str().unwrap(), "push", "-q", "origin", "main"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["clone", "-q", bare.to_str().unwrap(), machine_b.to_str().unwrap()])
        .status()
        .unwrap()
        .success());

    // Machine A: park @auth session with embedded secret in transcript
    let park = Command::new(&yy)
        .args(["@auth", "-s", "pi", "-m", ":smart"])
        .current_dir(&machine_a)
        .env("YYLO_STATE_DIR", &state_a)
        .env("YYLO_SCOPE", "term-a")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(park.status.success());
    let spath = extract_json_field(&String::from_utf8_lossy(&park.stdout), "session_path").unwrap();
    fs::write(
        &spath,
        concat!(
            "{\"type\":\"session\",\"version\":3,\"id\":\"s1\",\"timestamp\":\"2026-12-26T00:00:00Z\",\"cwd\":\"/tmp\"}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"Rotate sk-1234567890abcdefghijklmnop in auth middleware\"}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"Replaced static key with KMS lookup.\"}}\n"
        ),
    )
    .unwrap();

    // Machine A: sync push @auth --push --remote origin
    let push = Command::new(&yy)
        .args(["sync", "push", "@auth", "--push", "--remote", "origin"])
        .current_dir(&machine_a)
        .env("YYLO_STATE_DIR", &state_a)
        .output()
        .unwrap();
    assert!(push.status.success(), "{}", String::from_utf8_lossy(&push.stderr));

    // Verify bare remote blob is redacted and has ZERO raw secret!
    let remote_blob = String::from_utf8_lossy(
        &Command::new("git")
            .args([
                "--git-dir",
                bare.to_str().unwrap(),
                "show",
                "refs/yylo/sessions/auth:session.jsonl",
            ])
            .output()
            .unwrap()
            .stdout,
    )
    .into_owned();
    assert!(
        !remote_blob.contains("sk-1234567890abcdefghijklmnop"),
        "raw secret leaked to remote Git ref!\n{remote_blob}"
    );
    assert!(remote_blob.contains("[REDACTED]"), "{remote_blob}");
    assert!(remote_blob.contains("Replaced static key with KMS lookup."), "{remote_blob}");

    // Machine B: sync pull @auth --fetch --remote origin -> writes 0600 synced file & refs/auth
    let pull = Command::new(&yy)
        .args(["sync", "pull", "@auth", "--fetch", "--remote", "origin"])
        .current_dir(&machine_b)
        .env("YYLO_STATE_DIR", &state_b)
        .output()
        .unwrap();
    assert!(pull.status.success(), "{}", String::from_utf8_lossy(&pull.stderr));

    // Machine B: `yy cc @auth` resumes seamlessly using synced/auth.jsonl!
    let resume = Command::new(&yy)
        .args(["cc", "@auth"])
        .current_dir(&machine_b)
        .env("YYLO_STATE_DIR", &state_b)
        .env("YYLO_SCOPE", "term-b")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(resume.status.success(), "{}", String::from_utf8_lossy(&resume.stderr));
    let resume_out = String::from_utf8_lossy(&resume.stdout);
    let synced_path = extract_json_field(&resume_out, "session_path").unwrap();
    assert!(synced_path.ends_with("synced/auth.jsonl"), "{synced_path}");
    let mode = fs::metadata(&synced_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "synced handoff file must be 0600, got {:o}", mode);

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn v040_git_hooks_pre_commit_and_pre_push_safeguards_e2e() {
    let root = make_temp_dir("v040-hooks");
    let bare = root.join("origin.git");
    let repo = root.join("repo");
    let bins = root.join("bins");
    fs::create_dir_all(&bins).unwrap();
    let yy = symlink_surface(&bins, "yy");
    let _yylo = symlink_surface(&bins, "yylo");

    assert!(Command::new("git")
        .args(["init", "--bare", "-q", bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    init_real_git_repo(&repo);
    assert!(Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "remote", "add", "origin", bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());

    // 1. Custom non-YYLO pre-commit hook is NOT overwritten without --force
    let pre_commit_hook = repo.join(".git").join("hooks").join("pre-commit");
    fs::write(&pre_commit_hook, "#!/bin/sh\necho custom-user-hook\n").unwrap();
    let inst1 = Command::new(&yy)
        .args(["hook", "install"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(inst1.status.success());
    assert!(fs::read_to_string(&pre_commit_hook)
        .unwrap()
        .contains("custom-user-hook"));

    // 2. With --force, yylo installs managed pre-commit & pre-push hooks
    let inst2 = Command::new(&yy)
        .args(["hook", "install", "--force"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(inst2.status.success(), "{}", String::from_utf8_lossy(&inst2.stderr));
    assert!(fs::read_to_string(&pre_commit_hook)
        .unwrap()
        .contains("# yylo-managed-hook"));

    let path_with_bins = format!(
        "{}:{}",
        bins.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // 3. Real `git commit` with staged `.env` is BLOCKED by pre-commit hook (0 prompt tokens!)
    fs::write(repo.join(".env"), "PORT=3000\n").unwrap();
    assert!(Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "add", "-f", ".env"])
        .status()
        .unwrap()
        .success());
    let bad_env_commit = Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "commit", "-m", "add env"])
        .env("PATH", &path_with_bins)
        .output()
        .unwrap();
    assert!(!bad_env_commit.status.success(), "staged .env must be blocked");
    let bad_env_err = String::from_utf8_lossy(&bad_env_commit.stderr);
    assert!(bad_env_err.contains(".env"), "{bad_env_err}");
    assert!(bad_env_err.contains("deny_paths"), "{bad_env_err}");

    // Unstage .env
    assert!(Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "reset", "-q", "HEAD", ".env"])
        .status()
        .unwrap()
        .success());
    let _ = fs::remove_file(repo.join(".env"));

    // 4. Real `git commit` with staged `sk-...` secret is BLOCKED by pre-commit hook!
    fs::write(
        repo.join("secret.rs"),
        "pub const API: &str = \"sk-1234567890abcdefghijklmnop\";\n",
    )
    .unwrap();
    assert!(Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "add", "secret.rs"])
        .status()
        .unwrap()
        .success());
    let bad_sec_commit = Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "commit", "-m", "add secret"])
        .env("PATH", &path_with_bins)
        .output()
        .unwrap();
    assert!(!bad_sec_commit.status.success(), "staged secret must be blocked");
    let bad_sec_err = String::from_utf8_lossy(&bad_sec_commit.stderr);
    assert!(bad_sec_err.contains("secret.rs"), "{bad_sec_err}");
    assert!(bad_sec_err.contains("secret detected"), "{bad_sec_err}");

    // 5. Clean file commits & fast-forward pushes succeed; force-push is BLOCKED by pre-push hook!
    fs::write(repo.join("secret.rs"), "pub const OK: u32 = 42;\n").unwrap();
    assert!(Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "add", "secret.rs"])
        .status()
        .unwrap()
        .success());
    let good_commit = Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "commit", "-q", "-m", "clean change"])
        .env("PATH", &path_with_bins)
        .output()
        .unwrap();
    assert!(
        good_commit.status.success(),
        "clean commit failed: {}",
        String::from_utf8_lossy(&good_commit.stderr)
    );

    let ff_push = Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "push", "-q", "origin", "main"])
        .env("PATH", &path_with_bins)
        .output()
        .unwrap();
    assert!(
        ff_push.status.success(),
        "clean push failed: {}",
        String::from_utf8_lossy(&ff_push.stderr)
    );

    // Rewrite history & try `git push --force origin main` -> BLOCKED!
    assert!(Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "commit", "--amend", "-q", "-m", "rewritten"])
        .env("PATH", &path_with_bins)
        .status()
        .unwrap()
        .success());
    let force_push = Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "push", "--force", "origin", "main"])
        .env("PATH", &path_with_bins)
        .output()
        .unwrap();
    assert!(!force_push.status.success(), "force push must be blocked by pre-push hook");
    let fp_err = String::from_utf8_lossy(&force_push.stderr);
    assert!(fp_err.contains("force"), "{fp_err}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn v040_init_modes_doctor_git_version_warning_and_handoff_ground_truth_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let root = make_temp_dir("v040-onboard");
    let simple_repo = root.join("simple-repo");
    let adv_repo = root.join("adv-repo");
    let state = root.join("state");
    let bins = root.join("bins");
    let fake_old_git_dir = root.join("old-git-bin");
    init_real_git_repo(&simple_repo);
    init_real_git_repo(&adv_repo);
    fs::create_dir_all(&bins).unwrap();
    fs::create_dir_all(&fake_old_git_dir).unwrap();
    let yy = symlink_surface(&bins, "yy");

    // 1. `yy init --mode simple`
    let init_simple = Command::new(&yy)
        .args(["init", "--mode", "simple"])
        .current_dir(&simple_repo)
        .env("YYLO_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(init_simple.status.success(), "{}", String::from_utf8_lossy(&init_simple.stderr));
    let simple_out = String::from_utf8_lossy(&init_simple.stdout);
    assert!(simple_out.contains("Dependency readiness:"), "{simple_out}");
    assert!(simple_repo.join(".yylo/config.toml").is_file());
    assert!(simple_repo.join("AGENTS.md").is_file());
    assert!(!simple_repo.join(".yylo/flow.toml").exists());

    // 2. `yy init --mode advanced --git-hooks` in a Node.js repo
    fs::write(adv_repo.join("package.json"), "{\"name\":\"demo\"}\n").unwrap();
    fs::write(adv_repo.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
    let init_adv = Command::new(&yy)
        .args(["init", "--mode", "advanced", "--git-hooks"])
        .current_dir(&adv_repo)
        .env("YYLO_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(init_adv.status.success(), "{}", String::from_utf8_lossy(&init_adv.stderr));
    let flow_toml = fs::read_to_string(adv_repo.join(".yylo/flow.toml")).unwrap();
    assert!(flow_toml.contains("pnpm-lock.yaml"), "{flow_toml}");
    assert!(flow_toml.contains("target = \"main\""), "{flow_toml}");
    assert!(adv_repo.join(".git/hooks/pre-commit").is_file());
    assert!(adv_repo.join(".git/hooks/pre-push").is_file());

    // 3. `yy doctor --deps` warns clearly when git < 2.38 and harnesses/node are missing
    let fake_git = fake_old_git_dir.join("git");
    fs::write(&fake_git, "#!/bin/sh\necho 'git version 2.35.1'\n").unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();

    let doc_deps = Command::new(&yy)
        .args(["doctor", "--deps"])
        .current_dir(&adv_repo)
        .env("PATH", &fake_old_git_dir)
        .env_remove("YYLO_PI_BIN")
        .env_remove("YYLO_CODEX_BIN")
        .env_remove("YYLO_AGY_BIN")
        .output()
        .unwrap();
    assert!(doc_deps.status.success(), "{}", String::from_utf8_lossy(&doc_deps.stderr));
    let doc_out = String::from_utf8_lossy(&doc_deps.stdout);
    assert!(doc_out.contains("2.35.1") && doc_out.contains("2.38"), "{doc_out}");
    assert!(doc_out.contains("node:  missing"), "{doc_out}");
    assert!(doc_out.contains("codex: missing"), "{doc_out}");
    assert!(doc_out.contains("agy:   missing"), "{doc_out}");

    // 4. Cross-harness handoff includes bounded Git ground-truth repo state!
    let p1 = Command::new(&yy)
        .args(["@gt", "-s", "pi"])
        .current_dir(&simple_repo)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "gt-scope")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(p1.status.success());
    let spath = extract_json_field(&String::from_utf8_lossy(&p1.stdout), "session_path").unwrap();
    fs::write(
        &spath,
        concat!(
            "{\"type\":\"session\",\"version\":3,\"id\":\"s1\",\"timestamp\":\"2026-12-26T00:00:00Z\",\"cwd\":\"/tmp\"}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"Refactor main.rs\"}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"Started updating main.rs.\"}}\n"
        ),
    )
    .unwrap();
    fs::write(simple_repo.join("main.rs"), "fn main() { println!(\"dirty-gt\"); }\n").unwrap();

    let p2 = Command::new(&yy)
        .args(["cc", "@gt", "-s", "codex"])
        .current_dir(&simple_repo)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_SCOPE", "gt-scope")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(p2.status.success(), "{}", String::from_utf8_lossy(&p2.stderr));
    let p2_out = String::from_utf8_lossy(&p2.stdout);
    assert!(p2_out.contains("\"handoff_used\":true"), "{p2_out}");
    assert!(p2_out.contains("Repo ground truth:"), "{p2_out}");
    assert!(p2_out.contains("main.rs"), "{p2_out}");

    // 5. Version is 0.4.3
    let ver = Command::new(&yy).arg("--version").output().unwrap();
    assert!(String::from_utf8_lossy(&ver.stdout).contains("yylo 0.4.3"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn v041_migrate_v2_to_v3_cli_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let root = make_temp_dir("v041-migrate-e2e");
    let repo = root.join("repo");
    let state = root.join("state");
    let bins = root.join("bins");
    init_real_git_repo(&repo);
    fs::create_dir_all(&bins).unwrap();
    let yy = symlink_surface(&bins, "yy");

    // 1. Help surfaces work cleanly
    for args in [&["migrate", "--help"][..], &["migrate", "v2-to-v3", "--help"][..]] {
        let out = Command::new(&yy)
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}: {}", args, String::from_utf8_lossy(&out.stderr));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Usage: yy migrate"), "{stdout}");
    }

    // 2. Seed realistic legacy `.juno_task/` layout
    let juno = repo.join(".juno_task");
    fs::create_dir_all(juno.join("config")).unwrap();
    fs::create_dir_all(juno.join("state")).unwrap();
    fs::create_dir_all(juno.join("tasks")).unwrap();

    let cfg_json = r#"{"defaultSubagent":"codex","defaultModels":{"codex":":smart"},"modelShortcuts":{"codex":{":fast":"gpt-5.1-codex-mini"}}}"#;
    let ws_json = r#"{"target_ref":"main","branch_prefix":"refs/heads/juno/task-","hydration_workflow":".juno_task/config/worktree-hydration.yaml","cleanup":{"after_merge":true},"focused_validation":[{"id":"cargo-check","cwd":".","argv":["cargo","check"],"timeout_seconds":120},{"id":"legacy-py","cwd":".juno_task/scripts/tests","argv":["python3","test_legacy.py"],"timeout_seconds":30}]}"#;
    let hyd_yaml = concat!(
        "schema_version: v1\n",
        "steps:\n",
        "  - id: web_deps\n",
        "    dependency_root: web\n",
        "    outputs: [\"web/node_modules\"]\n",
        "  - id: clean_tree\n",
        "    outputs: []\n",
    );
    let cont_json = r#"{"version":2,"branches":{"auth-v2":{"session_id":"sid-v2-001","harness":"pi","updated_at":"2026-12-26T10:30:00+0530"}}}"#;
    let task_md = "# Legacy task T-1\n";
    let tasks_cfg_json = r#"{"version":"1.0","status_workflow":{"enabled":true}}"#;

    fs::write(juno.join("config.json"), cfg_json).unwrap();
    fs::write(juno.join("config/task-workspace.json"), ws_json).unwrap();
    fs::write(juno.join("config/worktree-hydration.yaml"), hyd_yaml).unwrap();
    fs::create_dir_all(repo.join("web")).unwrap();
    fs::write(repo.join("web/pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
    fs::write(juno.join("state/session_continuity.v2.json"), cont_json).unwrap();
    fs::write(juno.join("tasks/T-1.md"), task_md).unwrap();
    fs::write(juno.join("tasks/config.json"), tasks_cfg_json).unwrap();

    // 3. Dry-run makes ZERO filesystem writes and surfaces branch_prefix, hydrate count, and legacy scripts warning
    let dry = Command::new(&yy)
        .args(["migrate", "v2-to-v3", "--dry-run"])
        .current_dir(&repo)
        .env("YYLO_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(dry.status.success(), "{}", String::from_utf8_lossy(&dry.stderr));
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("Dry-run made 0 filesystem writes"), "{dry_out}");
    assert!(dry_out.contains("branch_prefix=juno/task-"), "{dry_out}");
    assert!(dry_out.contains("1 hydrate(s), 2 check(s)"), "{dry_out}");
    assert!(
        dry_out.contains(".juno_task/scripts/") && dry_out.contains("legacy-py"),
        "expected legacy .juno_task/scripts/ warning in dry-run output:\n{dry_out}"
    );
    assert!(!repo.join(".yylo/config.toml").exists());
    assert!(!repo.join(".yylo/flow.toml").exists());

    // 4. `--apply --json` writes v3 config, flow.toml, and refs while keeping `.juno_task/` byte-identical
    let apply = Command::new(&yy)
        .args(["migrate", "v2-to-v3", "--apply", "--json"])
        .current_dir(&repo)
        .env("YYLO_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(apply.status.success(), "{}", String::from_utf8_lossy(&apply.stderr));
    let apply_out = String::from_utf8_lossy(&apply.stdout);
    assert!(apply_out.contains("\"mode\":\"apply\""), "{apply_out}");
    assert!(apply_out.contains("\"status\":\"applied\""), "{apply_out}");
    assert!(apply_out.contains("legacy-py"), "{apply_out}");

    assert!(repo.join(".yylo/config.toml").is_file());
    let flow_txt = fs::read_to_string(repo.join(".yylo/flow.toml")).unwrap();
    assert!(flow_txt.contains("target = \"main\""), "{flow_txt}");
    assert!(flow_txt.contains("branch_prefix = \"juno/task-\""), "{flow_txt}");
    assert!(flow_txt.contains("auto_clean = true"), "{flow_txt}");
    assert!(flow_txt.contains("[[hydrate]]\ncwd = \"web\"\nlockfile = \"pnpm-lock.yaml\"\ndir = \"node_modules\"\ninstall = [\"pnpm\", \"install\", \"--frozen-lockfile\"]\ntoolchain = [\"node --version\", \"pnpm --version\"]"), "{flow_txt}");
    assert!(flow_txt.contains("id = \"cargo-check\""), "{flow_txt}");
    assert!(flow_txt.contains("id = \"legacy-py\""), "{flow_txt}");

    // `.juno_task/` is strictly untouched byte-for-byte
    assert_eq!(fs::read_to_string(juno.join("config.json")).unwrap(), cfg_json);
    assert_eq!(fs::read_to_string(juno.join("config/task-workspace.json")).unwrap(), ws_json);
    assert_eq!(fs::read_to_string(juno.join("config/worktree-hydration.yaml")).unwrap(), hyd_yaml);
    assert_eq!(fs::read_to_string(juno.join("state/session_continuity.v2.json")).unwrap(), cont_json);
    assert_eq!(fs::read_to_string(juno.join("tasks/T-1.md")).unwrap(), task_md);
    assert_eq!(fs::read_to_string(juno.join("tasks/config.json")).unwrap(), tasks_cfg_json);

    // 5. Re-running `--apply --ledger --json` is idempotent on .yylo/ and invokes YYLO_LEDGER_BIN!
    let mock_ledger = bins.join("mock-yylo-ledger");
    fs::write(
        &mock_ledger,
        "#!/bin/sh\necho '{\"imported\":1,\"skipped_existing\":0,\"error_count\":0}'\n",
    )
    .unwrap();
    fs::set_permissions(&mock_ledger, fs::Permissions::from_mode(0o755)).unwrap();

    let apply_ledger = Command::new(&yy)
        .args(["migrate", "v2-to-v3", "--apply", "--ledger", "--json"])
        .current_dir(&repo)
        .env("YYLO_STATE_DIR", &state)
        .env("YYLO_LEDGER_BIN", &mock_ledger)
        .output()
        .unwrap();
    assert!(
        apply_ledger.status.success(),
        "{}",
        String::from_utf8_lossy(&apply_ledger.stderr)
    );
    let ledger_out = String::from_utf8_lossy(&apply_ledger.stdout);
    assert!(ledger_out.contains("imported 1 record(s)"), "{ledger_out}");
    assert!(ledger_out.contains("\"status\":\"skipped\""), "existing .yylo/ must be kept: {ledger_out}");

    // 6. Sparse-controller fallback: hydration_workflow & lockfiles exist ONLY inside `<target_ref>`
    //    (not on disk), AND caller has poisoned `GIT_DIR` env var which must be cleared safely!
    let sparse_repo = root.join("sparse-controller");
    init_real_git_repo(&sparse_repo);
    let sparse_run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-C", sparse_repo.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    sparse_run_git(&["checkout", "-q", "-b", "product-target"]);
    fs::create_dir_all(sparse_repo.join(".juno_task/config")).unwrap();
    fs::create_dir_all(sparse_repo.join("pkg-a")).unwrap();
    fs::create_dir_all(sparse_repo.join("pkg-b")).unwrap();
    fs::write(
        sparse_repo.join(".juno_task/config/worktree-hydration.yaml"),
        concat!(
            "steps:\n",
            "  - id: a_deps\n",
            "    dependency_root: pkg-a\n",
            "    outputs: [\"pkg-a/node_modules\"]\n",
            "  - id: b_deps\n",
            "    dependency_root: pkg-b\n",
            "    outputs: [\"pkg-b/node_modules\"]\n",
        ),
    )
    .unwrap();
    fs::write(sparse_repo.join("pkg-a/package-lock.json"), "{}\n").unwrap();
    fs::write(sparse_repo.join("pkg-b/yarn.lock"), "# yarn\n").unwrap();
    sparse_run_git(&["add", "."]);
    sparse_run_git(&["commit", "-q", "-m", "commit hydration workflow on target ref"]);
    // Switch back to `main` where neither hydration YAML nor pkg-a/pkg-b exist on disk!
    sparse_run_git(&["checkout", "-q", "main"]);
    assert!(!sparse_repo.join(".juno_task/config/worktree-hydration.yaml").exists());
    assert!(!sparse_repo.join("pkg-a").exists());

    fs::create_dir_all(sparse_repo.join(".juno_task/config")).unwrap();
    fs::write(
        sparse_repo.join(".juno_task/config/task-workspace.json"),
        r#"{"target_ref":"refs/heads/product-target","branch_prefix":"refs/heads/juno/task-","hydration_workflow":".juno_task/config/worktree-hydration.yaml","cleanup":{"after_merge":true}}"#,
    )
    .unwrap();

    let sparse_apply = Command::new(&yy)
        .args(["migrate", "v2-to-v3", "--apply"])
        .current_dir(&sparse_repo)
        .env("YYLO_STATE_DIR", &state)
        .env("GIT_DIR", "/nonexistent/poisoned-git-dir")
        .output()
        .unwrap();
    assert!(
        sparse_apply.status.success(),
        "{}",
        String::from_utf8_lossy(&sparse_apply.stderr)
    );
    let sparse_out = String::from_utf8_lossy(&sparse_apply.stdout);
    assert!(sparse_out.contains("branch_prefix=juno/task-"), "{sparse_out}");
    assert!(sparse_out.contains("2 hydrate(s)"), "{sparse_out}");
    let sparse_flow = fs::read_to_string(sparse_repo.join(".yylo/flow.toml")).unwrap();
    assert!(sparse_flow.contains("target = \"refs/heads/product-target\""), "{sparse_flow}");
    assert!(sparse_flow.contains("branch_prefix = \"juno/task-\""), "{sparse_flow}");
    assert!(sparse_flow.contains("cwd = \"pkg-a\"\nlockfile = \"package-lock.json\"\ndir = \"node_modules\"\ninstall = [\"npm\", \"ci\"]\ntoolchain = [\"node --version\", \"npm --version\"]"), "{sparse_flow}");
    assert!(sparse_flow.contains("cwd = \"pkg-b\"\nlockfile = \"yarn.lock\"\ndir = \"node_modules\"\ninstall = [\"yarn\", \"install\", \"--frozen-lockfile\"]\ntoolchain = [\"node --version\", \"yarn --version\"]"), "{sparse_flow}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn v041_undo_sync_codex_hooks_and_prose_adversarial_e2e() {
    let root = make_temp_dir("v041-adv-e2e");
    let bare = root.join("origin.git");
    let machine_a = root.join("machine-a");
    let machine_b = root.join("machine-b");
    let state_a = root.join("state-a");
    let state_b = root.join("state-b");
    let bins = root.join("bins");
    fs::create_dir_all(&bins).unwrap();
    let yy = symlink_surface(&bins, "yy");
    let yylo = symlink_surface(&bins, "yylo");
    let ypl = symlink_surface(&bins, "ypl");
    let _ = yylo;

    assert!(Command::new("git")
        .args(["init", "--bare", "-q", bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    init_real_git_repo(&machine_a);
    assert!(Command::new("git")
        .args(["-C", machine_a.to_str().unwrap(), "remote", "add", "origin", bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["-C", machine_a.to_str().unwrap(), "push", "-q", "origin", "main"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["clone", "-q", bare.to_str().unwrap(), machine_b.to_str().unwrap()])
        .status()
        .unwrap()
        .success());

    // 1. `yy undo --apply` removes staged new files & rejects non-checkpoint `--ref HEAD`
    let ckpt = Command::new(&yy)
        .args(["checkpoint", "--label", "clean-base"])
        .current_dir(&machine_a)
        .env("YYLO_SCOPE", "adv-scope")
        .output()
        .unwrap();
    assert!(ckpt.status.success());

    fs::write(machine_a.join("staged_junk.rs"), "pub fn junk() {}\n").unwrap();
    assert!(Command::new("git")
        .args(["-C", machine_a.to_str().unwrap(), "add", "staged_junk.rs"])
        .status()
        .unwrap()
        .success());
    let bad_ref = Command::new(&yy)
        .args(["undo", "--apply", "--ref", "HEAD"])
        .current_dir(&machine_a)
        .env("YYLO_SCOPE", "adv-scope")
        .output()
        .unwrap();
    assert!(!bad_ref.status.success(), "non-checkpoint --ref HEAD must be rejected");

    let undo = Command::new(&yy)
        .args(["undo", "--apply"])
        .current_dir(&machine_a)
        .env("YYLO_SCOPE", "adv-scope")
        .output()
        .unwrap();
    assert!(undo.status.success(), "{}", String::from_utf8_lossy(&undo.stderr));
    assert!(!machine_a.join("staged_junk.rs").exists(), "staged junk file must be removed");

    // 2. Sync a Codex parked session across machines and verify `yy cc @cdx` injects handoff (NOT foreign UUID!)
    let codex_rollout = root.join("codex-rollout.jsonl");
    fs::write(
        &codex_rollout,
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Debug payment retries\"}}\n\
         {\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"Found backoff bug in retry.rs.\"}}\n",
    )
    .unwrap();
    let p_a = Command::new(&yy)
        .args(["@cdx", "-s", "codex", "-r", "foreign-codex-thread-999"])
        .current_dir(&machine_a)
        .env("YYLO_STATE_DIR", &state_a)
        .env("YYLO_SCOPE", "adv-scope")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(p_a.status.success());
    // Point refs/cdx to the real rollout file
    let scope_file = extract_json_field(&String::from_utf8_lossy(&p_a.stdout), "scope_file").unwrap();
    let ref_file = std::path::Path::new(&scope_file)
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("refs")
        .join("cdx");
    let ref_body = fs::read_to_string(&ref_file).unwrap();
    let updated_ref = ref_body.replace(
        "session_path=codex:verified",
        &format!("session_path={}", codex_rollout.display()),
    );
    fs::write(&ref_file, updated_ref).unwrap();

    let sp = Command::new(&yy)
        .args(["sync", "push", "@cdx", "--push", "--remote", "origin"])
        .current_dir(&machine_a)
        .env("YYLO_STATE_DIR", &state_a)
        .output()
        .unwrap();
    assert!(sp.status.success(), "{}", String::from_utf8_lossy(&sp.stderr));

    let pull = Command::new(&yy)
        .args(["sync", "pull", "@cdx", "--fetch", "--remote", "origin"])
        .current_dir(&machine_b)
        .env("YYLO_STATE_DIR", &state_b)
        .output()
        .unwrap();
    assert!(pull.status.success(), "{}", String::from_utf8_lossy(&pull.stderr));

    let cc_b = Command::new(&yy)
        .args(["cc", "@cdx"])
        .current_dir(&machine_b)
        .env("YYLO_STATE_DIR", &state_b)
        .env("YYLO_SCOPE", "scope-b")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(cc_b.status.success(), "{}", String::from_utf8_lossy(&cc_b.stderr));
    let cc_out = String::from_utf8_lossy(&cc_b.stdout);
    assert!(cc_out.contains("\"handoff_used\":true"), "{cc_out}");
    assert!(cc_out.contains("Found backoff bug in retry.rs."), "{cc_out}");
    assert!(
        !cc_out.contains("foreign-codex-thread-999"),
        "must NOT pass foreign machine codex UUID to codex resume: {cc_out}"
    );

    // 3. `core.hooksPath` + `+++` bypass blocked + harmless Rust/TS code allowed
    assert!(Command::new("git")
        .args(["-C", machine_a.to_str().unwrap(), "config", "core.hooksPath", ".githooks"])
        .status()
        .unwrap()
        .success());
    let hi = Command::new(&yy)
        .args(["hook", "install"])
        .current_dir(&machine_a)
        .output()
        .unwrap();
    assert!(hi.status.success(), "{}", String::from_utf8_lossy(&hi.stderr));
    assert!(machine_a.join(".githooks/pre-commit").is_file());

    let path_with_bins = format!(
        "{}:{}",
        bins.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // Harmless Rust code with `api_key: String` & `env::var` MUST commit cleanly!
    fs::write(
        machine_a.join("safe.rs"),
        "pub struct Cfg { pub api_key: String }\npub fn read_tok() -> String { std::env::var(\"API_KEY\").unwrap_or_default() }\n",
    )
    .unwrap();
    assert!(Command::new("git")
        .args(["-C", machine_a.to_str().unwrap(), "add", "safe.rs"])
        .status()
        .unwrap()
        .success());
    let ok_commit = Command::new("git")
        .args(["-C", machine_a.to_str().unwrap(), "commit", "-q", "-m", "safe code"])
        .env("PATH", &path_with_bins)
        .output()
        .unwrap();
    assert!(
        ok_commit.status.success(),
        "harmless code must not be blocked: {}",
        String::from_utf8_lossy(&ok_commit.stderr)
    );

    // Staged `+++ API_KEY=supersecretvalue123` MUST be blocked (triple-plus bypass fixed!)
    fs::write(machine_a.join("bypass.txt"), "++ API_KEY=supersecretvalue123\n").unwrap();
    assert!(Command::new("git")
        .args(["-C", machine_a.to_str().unwrap(), "add", "bypass.txt"])
        .status()
        .unwrap()
        .success());
    let blocked = Command::new("git")
        .args(["-C", machine_a.to_str().unwrap(), "commit", "-m", "bypass attempt"])
        .env("PATH", &path_with_bins)
        .output()
        .unwrap();
    assert!(!blocked.status.success(), "++ secret line must be blocked by pre-commit hook");

    // 4. Shortcut & primary prose launch cleanly without being hijacked
    let ypl_prose = Command::new(&ypl)
        .args(["undo", "my", "bug"])
        .current_dir(&machine_a)
        .env("YYLO_STATE_DIR", &state_a)
        .env("YYLO_SCOPE", "prose-scope")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(ypl_prose.status.success(), "{}", String::from_utf8_lossy(&ypl_prose.stderr));
    let ypl_out = String::from_utf8_lossy(&ypl_prose.stdout);
    assert!(ypl_out.contains("\"harness\":\"pi\""), "{ypl_out}");
    assert!(ypl_out.contains("undo my bug"), "{ypl_out}");

    let yy_prose = Command::new(&yy)
        .args(["migrate", "the", "database"])
        .current_dir(&machine_a)
        .env("YYLO_STATE_DIR", &state_a)
        .env("YYLO_SCOPE", "prose-scope")
        .env("YYLO_DRY_RUN_EXEC", "1")
        .output()
        .unwrap();
    assert!(yy_prose.status.success(), "{}", String::from_utf8_lossy(&yy_prose.stderr));
    let yy_out = String::from_utf8_lossy(&yy_prose.stdout);
    assert!(yy_out.contains("migrate the database"), "{yy_out}");

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
fn extract_json_field(json_line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = json_line.find(&needle)? + needle.len();
    let rest = &json_line[start..];
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => {
                if let Some(esc) = chars.next() {
                    match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        other => out.push(other),
                    }
                }
            }
            other => out.push(other),
        }
    }
    None
}
