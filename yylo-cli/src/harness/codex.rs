use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::harness::handoff::{parse_json, JsonVal};
use crate::types::{Config, ExecSpec, LaunchRequest, ProjectContext};

const MAX_INSPECT_FILES: usize = 32;

/// Pure-std O(1) lookup of the latest Codex `.jsonl` session matching `cwd`
/// in `$HOME/.codex/sessions/YYYY/MM/DD/` for today UTC (and yesterday UTC if none found).
///
/// Never opens SQLite and inspects at most 32 newest files per day directory.
pub fn find_latest_codex_session_today(cwd: &Path) -> Option<(String, PathBuf)> {
    let sessions_root = codex_sessions_root()?;
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    find_latest_codex_session_in_root(&sessions_root, cwd, now_secs)
}

fn codex_sessions_root() -> Option<PathBuf> {
    if let Some(codex_home) = env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(codex_home).join("sessions"));
    }
    env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex").join("sessions"))
}

pub(crate) fn find_latest_codex_session_in_root(
    sessions_root: &Path,
    cwd: &Path,
    unix_secs: u64,
) -> Option<(String, PathBuf)> {
    let target_cwd = normalize_path(cwd);
    let today_days = (unix_secs / 86_400) as i64;
    let mut candidates: Vec<(u128, String, PathBuf)> = Vec::new();

    for day_offset in [1i64, 0i64, -1i64] {
        let (y, m, d) = civil_from_days(today_days + day_offset);
        let day_dir = sessions_root
            .join(format!("{y:04}"))
            .join(format!("{m:02}"))
            .join(format!("{d:02}"));

        collect_day_candidates(&day_dir, &mut candidates);
    }

    if candidates.is_empty() {
        return None;
    }

    // Newest first across the entire 3-day window (mtime desc, then filename desc).
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    for (_, _, path) in candidates.into_iter().take(MAX_INSPECT_FILES) {
        if let Some((session_id, session_cwd)) = read_session_meta_first_line(&path) {
            if let Some(scwd) = session_cwd {
                if normalize_path(Path::new(&scwd)) == target_cwd {
                    return Some((session_id, path));
                }
            }
        }
    }

    None
}

fn collect_day_candidates(day_dir: &Path, out: &mut Vec<(u128, String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(day_dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let mtime_nanos = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let name = entry.file_name().to_string_lossy().into_owned();
        out.push((mtime_nanos, name, path));
    }
}

fn read_session_meta_first_line(path: &Path) -> Option<(String, Option<String>)> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut first_line = String::new();
    let n = reader.read_line(&mut first_line).ok()?;
    if n == 0 {
        return None;
    }

    let clean_line = first_line.trim().strip_prefix('\u{feff}').unwrap_or(first_line.trim());
    let root = parse_json(clean_line)?;
    let payload = root.get("payload").unwrap_or(&root);

    // Skip internal Codex subagent / guardian review threads so `ycd cc` always resumes
    // the user's top-level interactive session rather than a background subagent rollout.
    let has_parent_thread = payload
        .get("parent_thread_id")
        .and_then(JsonVal::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let is_subagent = payload
        .get("source")
        .and_then(|s| s.get("subagent"))
        .is_some();
    if has_parent_thread || is_subagent {
        return None;
    }

    // Prefer payload.id (matches rollout thread UUID) over payload.session_id.
    let id = payload
        .get("id")
        .and_then(JsonVal::as_str)
        .or_else(|| payload.get("session_id").and_then(JsonVal::as_str))
        .or_else(|| root.get("id").and_then(JsonVal::as_str))?
        .trim()
        .to_string();

    if id.is_empty() {
        return None;
    }

    let cwd = payload
        .get("cwd")
        .and_then(JsonVal::as_str)
        .or_else(|| root.get("cwd").and_then(JsonVal::as_str))
        .map(|s| s.to_string());

    Some((id, cwd))
}

fn normalize_path(p: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(p) {
        return canon;
    }
    // Canonicalize the deepest existing ancestor so symlinked roots like macOS
    // `/tmp` -> `/private/tmp` still match even when a child directory no longer exists.
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = p;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
        }
        if !parent.as_os_str().is_empty() {
            if let Ok(mut canon) = fs::canonicalize(parent) {
                for part in suffix.into_iter().rev() {
                    canon.push(part);
                }
                return canon;
            }
        }
        cur = parent;
    }
    p.to_path_buf()
}

/// Convert days since Unix epoch (1970-01-01) into UTC (year, month, day).
/// Howard Hinnant's exact civil-from-days algorithm (zero external deps).
pub(crate) fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    (year, m as u32, d as u32)
}

/// Build a direct-execve `ExecSpec` for Codex.
///
/// Never passes `-c notify=...` so the user's Codex notification config is untouched.
/// Passes `YYLO_SCOPE_FILE` and `YYLO_REF_FILE` so Codex's `SessionStart` hook
/// (`assets/yylo-codex-hook.sh`) can atomically update the scope pointer.
#[allow(clippy::too_many_arguments)]
pub fn build_exec_spec(
    req: &LaunchRequest,
    _cfg: &Config,
    ctx: &ProjectContext,
    resume_session_id: Option<&str>,
    continue_last: bool,
    model: Option<&str>,
    thinking: Option<&str>,
    prompt: Option<&str>,
    scope_path: &Path,
    ref_path: Option<&Path>,
) -> Result<ExecSpec, String> {
    let program = env::var("YYLO_CODEX_BIN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "codex".to_string());

    let non_empty_prompt = prompt.filter(|s| !s.is_empty());
    let non_interactive = non_empty_prompt.is_some() && !req.live;
    let sid = resume_session_id.map(str::trim).filter(|s| !s.is_empty());
    let has_target = sid.is_some() || continue_last;
    let mut args: Vec<String> = Vec::new();

    if non_interactive {
        args.push("exec".to_string());
        if req.fork && has_target {
            if sid.is_none() {
                return Err(
                    "codex exec fork requires an explicit session ID (no prior Codex session found for this directory; pass '-r <session_id>' or run interactive 'ycd fork')"
                        .to_string(),
                );
            }
            args.push("fork".to_string());
        } else if has_target {
            args.push("resume".to_string());
        }
    } else if req.fork && has_target {
        args.push("fork".to_string());
    } else if has_target {
        args.push("resume".to_string());
    }

    // Emit options BEFORE `extra_args` (which may contain `--`) and positional [SESSION_ID] [PROMPT].
    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("-m".to_string());
        args.push(m.to_string());
    }

    if let Some(t) = thinking.map(str::trim).filter(|s| !s.is_empty()) {
        if t.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(format!(
                "invalid thinking/effort level {t:?}: cannot contain control characters"
            ));
        }
        let escaped = t.replace('\\', "\\\\").replace('"', "\\\"");
        args.push("-c".to_string());
        args.push(format!("model_reasoning_effort=\"{escaped}\""));
    }

    if has_target && sid.is_none() && continue_last {
        args.push("--last".to_string());
    }

    let mut has_double_dash = req.extra_args.iter().any(|a| a == "--");
    args.extend(req.extra_args.iter().cloned());

    if let Some(id) = sid {
        if id.starts_with('-') && !has_double_dash {
            args.push("--".to_string());
            has_double_dash = true;
        }
        args.push(id.to_string());
    }

    if let Some(p) = non_empty_prompt {
        if p.starts_with('-') && !has_double_dash {
            args.push("--".to_string());
        }
        args.push(p.to_string());
    }

    let mut env_set = vec![(
        "YYLO_SCOPE_FILE".to_string(),
        scope_path.to_string_lossy().into_owned(),
    )];
    if let Some(rp) = ref_path {
        env_set.push((
            "YYLO_REF_FILE".to_string(),
            rp.to_string_lossy().into_owned(),
        ));
    }

    Ok(ExecSpec {
        program,
        args,
        env_set,
        env_remove: Vec::new(),
        cwd: ctx.cwd.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Harness, LaunchSurface};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("yylo_codex_test_{tag}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn base_ctx() -> ProjectContext {
        ProjectContext {
            cwd: PathBuf::from("/tmp/repo"),
            project_root: PathBuf::from("/tmp/repo"),
            git_common_dir: None,
            project_hash: "12345678".to_string(),
            state_dir: PathBuf::from("/tmp/state"),
        }
    }

    fn base_req() -> LaunchRequest {
        LaunchRequest {
            surface: LaunchSurface::Ycd,
            harness: Some(Harness::Codex),
            live: false,
            pi_ui: false,
            no_hooks: false,
            continue_session: false,
            fork: false,
            ref_name: None,
            resume_id: None,
            model: None,
            thinking: None,
            prompt: None,
            extra_args: Vec::new(),
        }
    }

    #[test]
    fn civil_from_days_handles_leap_years_and_epoch() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29)); // 2024 leap day
        assert_eq!(civil_from_days(20_812), (2026, 12, 25));
    }

    #[test]
    fn finds_latest_codex_session_matching_cwd_and_falls_back_to_yesterday() {
        let root = unique_tmp_dir("sessions");
        let project_a = root.join("proj_a");
        let project_b = root.join("proj_b");
        fs::create_dir_all(&project_a).unwrap();
        fs::create_dir_all(&project_b).unwrap();

        // 2026-12-25 12:00:00 UTC -> days = 20812
        let unix_secs = 20_812u64 * 86_400 + 43_200;
        let today_dir = root.join("2026/12/25");
        let yesterday_dir = root.join("2026/12/24");
        fs::create_dir_all(&today_dir).unwrap();
        fs::create_dir_all(&yesterday_dir).unwrap();

        // Today has only project_b
        let f_other = today_dir.join("rollout-2026-12-25T10-00-00-other-id.jsonl");
        fs::write(
            &f_other,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"other-id\",\"cwd\":\"{}\"}}}}\n",
                project_b.display()
            ),
        )
        .unwrap();

        // Yesterday has project_a
        let f_yest = yesterday_dir.join("rollout-2026-12-24T23-59-00-yest-id.jsonl");
        fs::write(
            &f_yest,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"yest-id\",\"cwd\":\"{}\"}}}}\n",
                project_a.display()
            ),
        )
        .unwrap();

        let found = find_latest_codex_session_in_root(&root, &project_a, unix_secs);
        let _ = fs::remove_dir_all(&root);

        let (sid, path) = found.expect("should match yesterday's session for project_a");
        assert_eq!(sid, "yest-id");
        assert_eq!(path, f_yest);
    }

    #[test]
    fn build_exec_spec_never_sets_notify_and_formats_modes() {
        let cfg = Config::default();
        let ctx = base_ctx();

        // 1. Interactive fresh
        let req = base_req();
        let spec = build_exec_spec(
            &req,
            &cfg,
            &ctx,
            None,
            false,
            Some("gpt-5.4"),
            Some("high"),
            None,
            Path::new("/tmp/scope.json"),
            None,
        )
        .unwrap();
        assert!(!spec.args.iter().any(|a| a.contains("notify=")));
        assert_eq!(
            spec.args,
            vec!["-m", "gpt-5.4", "-c", "model_reasoning_effort=\"high\""]
        );

        // 2. Interactive resume with ID: options emitted before positional SESSION_ID
        let spec_res = build_exec_spec(
            &req,
            &cfg,
            &ctx,
            Some("0195-codex-id"),
            false,
            Some("gpt-5.4"),
            None,
            None,
            Path::new("/tmp/scope.json"),
            Some(Path::new("/tmp/ref.json")),
        )
        .unwrap();
        assert_eq!(spec_res.args, vec!["resume", "-m", "gpt-5.4", "0195-codex-id"]);
        assert!(spec_res
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_REF_FILE" && v == "/tmp/ref.json"));

        // 3. Non-interactive exec resume with leading-dash prompt
        let spec_exec = build_exec_spec(
            &req,
            &cfg,
            &ctx,
            Some("0195-codex-id"),
            false,
            Some("gpt-5.4"),
            None,
            Some("-fix build"),
            Path::new("/tmp/scope.json"),
            None,
        )
        .unwrap();
        assert_eq!(
            spec_exec.args,
            vec!["exec", "resume", "-m", "gpt-5.4", "0195-codex-id", "--", "-fix build"]
        );
        assert!(!spec_exec.args.iter().any(|a| a.contains("notify=")));

        // 4. Non-interactive exec fork
        let mut fork_req = base_req();
        fork_req.fork = true;
        let spec_fork = build_exec_spec(
            &fork_req,
            &cfg,
            &ctx,
            Some("0195-codex-id"),
            false,
            Some("gpt-5.4"),
            None,
            Some("try alternative"),
            Path::new("/tmp/scope.json"),
            None,
        )
        .unwrap();
        assert_eq!(
            spec_fork.args,
            vec!["exec", "fork", "-m", "gpt-5.4", "0195-codex-id", "try alternative"]
        );
    }

    #[test]
    fn finds_codex_session_in_utc_plus_one_day_folder() {
        let root = unique_tmp_dir("utc_plus");
        let proj = root.join("proj");
        fs::create_dir_all(&proj).unwrap();

        // 2026-12-25 22:00:00 UTC -> local UTC+4 user already on 2026-12-26
        let unix_secs = 20_812u64 * 86_400 + 22 * 3600;
        let tomorrow_dir = root.join("2026/12/26");
        fs::create_dir_all(&tomorrow_dir).unwrap();
        let f_tmrw = tomorrow_dir.join("rollout-2026-12-26T01-00-00-tz-id.jsonl");
        fs::write(
            &f_tmrw,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"tz-id\",\"cwd\":\"{}\"}}}}\n",
                proj.display()
            ),
        )
        .unwrap();

        let found = find_latest_codex_session_in_root(&root, &proj, unix_secs);
        let _ = fs::remove_dir_all(&root);

        let (sid, path) = found.expect("should check UTC+1 day folder for UTC+ users");
        assert_eq!(sid, "tz-id");
        assert_eq!(path, f_tmrw);
    }

    #[test]
    fn codex_exec_fork_without_session_id_fails_cleanly_instead_of_emitting_invalid_last() {
        let cfg = Config::default();
        let ctx = base_ctx();
        let mut req = base_req();
        req.fork = true;
        req.live = false;

        let err = build_exec_spec(
            &req,
            &cfg,
            &ctx,
            None,
            true,
            None,
            None,
            Some("try plan B"),
            Path::new("/tmp/scope"),
            None,
        )
        .unwrap_err();
        assert!(err.contains("codex exec fork requires an explicit session ID"), "{err}");
    }

    #[test]
    fn skips_codex_subagent_guardian_threads_and_picks_user_session() {
        let root = unique_tmp_dir("subagent_skip");
        let proj = root.join("proj");
        fs::create_dir_all(&proj).unwrap();

        let unix_secs = 20_812u64 * 86_400 + 43_200;
        let today_dir = root.join("2026/12/25");
        fs::create_dir_all(&today_dir).unwrap();

        let user_file = today_dir.join("rollout-2026-12-25T10-00-00-user-sess.jsonl");
        fs::write(
            &user_file,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"user-sess-1\",\"cwd\":\"{}\"}}}}\n",
                proj.display()
            ),
        )
        .unwrap();

        // Newer subagent guardian rollout for the SAME cwd must be skipped
        let guardian_file = today_dir.join("rollout-2026-12-25T23-59-59-guardian.jsonl");
        fs::write(
            &guardian_file,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"session_id\":\"user-sess-1\",\"id\":\"guardian-sub-2\",\"parent_thread_id\":\"user-sess-1\",\"cwd\":\"{}\",\"source\":{{\"subagent\":{{\"other\":\"guardian\"}}}}}}}}\n",
                proj.display()
            ),
        )
        .unwrap();

        let found = find_latest_codex_session_in_root(&root, &proj, unix_secs);
        let _ = fs::remove_dir_all(&root);

        let (sid, path) = found.expect("should select top-level user session");
        assert_eq!(sid, "user-sess-1");
        assert_eq!(path, user_file);
    }

    #[test]
    fn round2_codex_emits_last_before_double_dash_and_guards_thinking_toml_injection() {
        let cfg = Config::default();
        let ctx = base_ctx();

        // 1. `--last` MUST come BEFORE `--` in extra_args
        let mut req = base_req();
        req.extra_args = vec!["--".to_string(), "--raw-arg".to_string()];
        let spec = build_exec_spec(
            &req,
            &cfg,
            &ctx,
            None,
            true,
            None,
            Some("high\"quoted\\val"),
            None,
            Path::new("/tmp/scope"),
            None,
        )
        .unwrap();
        let last_pos = spec.args.iter().position(|a| a == "--last").expect("--last");
        let dd_pos = spec.args.iter().position(|a| a == "--").expect("--");
        assert!(
            last_pos < dd_pos,
            "--last must appear before --: {:?}",
            spec.args
        );
        assert!(spec
            .args
            .contains(&"model_reasoning_effort=\"high\\\"quoted\\\\val\"".to_string()));

        // 2. Control characters in `--thinking` must fail cleanly instead of producing invalid TOML
        let err = build_exec_spec(
            &base_req(),
            &cfg,
            &ctx,
            None,
            false,
            None,
            Some("high\ninjected=true"),
            None,
            Path::new("/tmp/scope"),
            None,
        )
        .unwrap_err();
        assert!(err.contains("control characters"), "{err}");

        // 3. Empty prompt `Some("")` must NOT emit bare `codex exec`
        let spec_empty = build_exec_spec(
            &base_req(),
            &cfg,
            &ctx,
            None,
            false,
            None,
            None,
            Some(""),
            Path::new("/tmp/scope"),
            None,
        )
        .unwrap();
        assert!(!spec_empty.args.contains(&"exec".to_string()));
    }
}
