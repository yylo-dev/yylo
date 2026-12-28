use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use yylo_flow::{git, json, lock};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_yylo-flow"))
}

struct TestRepo {
    root: PathBuf,
    repo: PathBuf,
    wt_root: PathBuf,
    cache_root: PathBuf,
    state_dir: PathBuf,
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = lock::remove_dir_all_writable(&self.root);
    }
}

impl TestRepo {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "yylo-flow-it-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        let repo = root.join("repo");
        let wt_root = root.join("worktrees");
        let cache_root = root.join("cache");
        let state_dir = root.join("state");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state_dir).unwrap();

        run_git(&repo, &["init", "-b", "main"]);
        fs::write(repo.join("README.md"), "base\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "-m", "initial"]);

        // Write flow.toml targeting refs/heads/target (not checked out by main repo).
        let yylo_dir = repo.join(".yylo");
        fs::create_dir_all(&yylo_dir).unwrap();
        let toml = format!(
            "target = \"refs/heads/target\"\nworktree_root = {}\ncache_root = {}\nbranch_prefix = \"task/\"\nauto_clean = false\n",
            json::escape(&wt_root.display().to_string()),
            json::escape(&cache_root.display().to_string()),
        );
        fs::write(yylo_dir.join("flow.toml"), toml).unwrap();
        run_git(&repo, &["add", ".yylo/flow.toml"]);
        run_git(&repo, &["commit", "-m", "configure flow"]);
        run_git(&repo, &["branch", "target", "main"]);

        Self {
            root,
            repo,
            wt_root,
            cache_root,
            state_dir,
        }
    }

    fn cmd(&self, exe: &Path, cwd: &Path, args: &[&str]) -> Output {
        Command::new(exe)
            .current_dir(cwd)
            .args(args)
            .env("YYLO_STATE_DIR", &self.state_dir)
            .env("YYLO_LEDGER_BIN", "")
            .env("GIT_AUTHOR_NAME", "Integration Tester")
            .env("GIT_AUTHOR_EMAIL", "it@example.com")
            .env("GIT_COMMITTER_NAME", "Integration Tester")
            .env("GIT_COMMITTER_EMAIL", "it@example.com")
            .output()
            .expect("spawn yylo-flow")
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Integration Tester")
        .env("GIT_AUTHOR_EMAIL", "it@example.com")
        .env("GIT_COMMITTER_NAME", "Integration Tester")
        .env("GIT_COMMITTER_EMAIL", "it@example.com")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed in {}:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Strict pure-Rust RFC 8259 JSON syntax validator ensuring `--json` stdout is
/// strictly ONE single valid JSON object with ZERO extra lines or trailing garbage.
fn assert_single_json_object(stdout_bytes: &[u8]) -> String {
    let text = String::from_utf8(stdout_bytes.to_vec()).expect("stdout must be valid UTF-8");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "expected strictly 1 JSON line on stdout, got {} lines:\n{text}",
        lines.len()
    );
    let trimmed = lines[0].trim();
    assert!(
        trimmed.starts_with('{') && trimmed.ends_with('}'),
        "expected JSON object, got: {trimmed}"
    );
    validate_json_strict(trimmed).unwrap_or_else(|e| panic!("invalid JSON: {e}\nraw: {trimmed}"));
    trimmed.to_string()
}

fn validate_json_strict(s: &str) -> Result<(), String> {
    struct Parser<'a> {
        b: &'a [u8],
        i: usize,
    }
    impl<'a> Parser<'a> {
        fn ws(&mut self) {
            while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
                self.i += 1;
            }
        }
        fn value(&mut self) -> Result<(), String> {
            self.ws();
            if self.i >= self.b.len() {
                return Err("unexpected EOF".into());
            }
            match self.b[self.i] {
                b'{' => self.object(),
                b'[' => self.array(),
                b'"' => self.string(),
                b't' => self.literal(b"true"),
                b'f' => self.literal(b"false"),
                b'n' => self.literal(b"null"),
                b'-' | b'0'..=b'9' => self.number(),
                c => Err(format!("unexpected byte 0x{c:02x} at {}", self.i)),
            }
        }
        fn literal(&mut self, lit: &[u8]) -> Result<(), String> {
            if self.b[self.i..].starts_with(lit) {
                self.i += lit.len();
                Ok(())
            } else {
                Err(format!("invalid literal at {}", self.i))
            }
        }
        fn string(&mut self) -> Result<(), String> {
            if self.b.get(self.i) != Some(&b'"') {
                return Err("expected '\"'".into());
            }
            self.i += 1;
            while self.i < self.b.len() {
                match self.b[self.i] {
                    b'"' => {
                        self.i += 1;
                        return Ok(());
                    }
                    b'\\' => {
                        self.i += 1;
                        if self.i >= self.b.len() {
                            return Err("unterminated escape".into());
                        }
                        match self.b[self.i] {
                            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => self.i += 1,
                            b'u' => {
                                if self.i + 5 > self.b.len()
                                    || !self.b[self.i + 1..self.i + 5]
                                        .iter()
                                        .all(|c| c.is_ascii_hexdigit())
                                {
                                    return Err("invalid \\u escape".into());
                                }
                                self.i += 5;
                            }
                            _ => return Err("unknown escape".into()),
                        }
                    }
                    0x00..=0x1f => return Err("unescaped control char in string".into()),
                    _ => self.i += 1,
                }
            }
            Err("unterminated string".into())
        }
        fn number(&mut self) -> Result<(), String> {
            if self.b.get(self.i) == Some(&b'-') {
                self.i += 1;
            }
            let start = self.i;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
            if self.i == start {
                return Err("invalid number".into());
            }
            if self.b.get(self.i) == Some(&b'.') {
                self.i += 1;
                let fs = self.i;
                while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                    self.i += 1;
                }
                if self.i == fs {
                    return Err("invalid fraction".into());
                }
            }
            Ok(())
        }
        fn object(&mut self) -> Result<(), String> {
            self.i += 1;
            self.ws();
            if self.b.get(self.i) == Some(&b'}') {
                self.i += 1;
                return Ok(());
            }
            loop {
                self.ws();
                self.string()?;
                self.ws();
                if self.b.get(self.i) != Some(&b':') {
                    return Err(format!("expected ':' at {}", self.i));
                }
                self.i += 1;
                self.value()?;
                self.ws();
                match self.b.get(self.i) {
                    Some(&b',') => self.i += 1,
                    Some(&b'}') => {
                        self.i += 1;
                        return Ok(());
                    }
                    _ => return Err(format!("expected ',' or '}}' at {}", self.i)),
                }
            }
        }
        fn array(&mut self) -> Result<(), String> {
            self.i += 1;
            self.ws();
            if self.b.get(self.i) == Some(&b']') {
                self.i += 1;
                return Ok(());
            }
            loop {
                self.value()?;
                self.ws();
                match self.b.get(self.i) {
                    Some(&b',') => self.i += 1,
                    Some(&b']') => {
                        self.i += 1;
                        return Ok(());
                    }
                    _ => return Err(format!("expected ',' or ']' at {}", self.i)),
                }
            }
        }
    }
    let mut p = Parser {
        b: s.as_bytes(),
        i: 0,
    };
    p.value()?;
    p.ws();
    if p.i != p.b.len() {
        return Err(format!("trailing bytes at {}", p.i));
    }
    Ok(())
}

#[test]
fn multicall_binaries_and_json_flags_before_and_after_subcommands() {
    let fx = TestRepo::new("multicall-json");
    let flow_bin = bin_path();

    #[cfg(unix)]
    let (task_bin, merge_bin) = {
        use std::os::unix::fs::symlink;
        let alias_dir = fx.root.join("aliases");
        fs::create_dir_all(&alias_dir).unwrap();
        let tb = alias_dir.join("yylo-task");
        let mb = alias_dir.join("yylo-merge");
        symlink(&flow_bin, &tb).unwrap();
        symlink(&flow_bin, &mb).unwrap();
        (tb, mb)
    };
    #[cfg(not(unix))]
    let (task_bin, merge_bin) = (flow_bin.clone(), flow_bin.clone());

    // 1. Global `--json` and `-f json` BEFORE subcommand on all 3 surfaces!
    let ver_out = fx.cmd(&flow_bin, &fx.repo, &["--json", "--version"]);
    assert!(ver_out.status.success());
    let ver_json = assert_single_json_object(&ver_out.stdout);
    assert_eq!(json::extract_string_field(&ver_json, "surface").as_deref(), Some("yylo-flow"));

    let st_pre = fx.cmd(&flow_bin, &fx.repo, &["-f", "json", "task", "status"]);
    assert!(st_pre.status.success(), "stderr: {}", String::from_utf8_lossy(&st_pre.stderr));
    let _ = assert_single_json_object(&st_pre.stdout);

    let st_mid = fx.cmd(&flow_bin, &fx.repo, &["task", "--json", "status"]);
    assert!(st_mid.status.success());
    let _ = assert_single_json_object(&st_mid.stdout);

    // 2. Start two tasks: T-LAND (will commit + land via FF) and T-IDLE (0 commits).
    let start1 = fx.cmd(&task_bin, &fx.repo, &["--json", "start", "T-LAND", "--no-hydrate"]);
    assert!(start1.status.success(), "stderr: {}", String::from_utf8_lossy(&start1.stderr));
    let j_start1 = assert_single_json_object(&start1.stdout);
    let wt_land = PathBuf::from(json::extract_string_field(&j_start1, "worktree").unwrap());
    assert!(wt_land.join(".git").is_file());

    let start2 = fx.cmd(&task_bin, &fx.repo, &["-f=json", "start", "T-IDLE", "--no-hydrate"]);
    assert!(start2.status.success());
    let _ = assert_single_json_object(&start2.stdout);

    // 3. Commit in T-LAND, finish with `-f json` BEFORE subcommand, and land via yylo-merge!
    fs::write(wt_land.join("landed.txt"), "ok\n").unwrap();
    run_git(&wt_land, &["add", "landed.txt"]);
    run_git(&wt_land, &["commit", "-m", "implement T-LAND"]);

    let fin = fx.cmd(&task_bin, &fx.repo, &["-f", "json", "finish", "T-LAND", "--skip-checks"]);
    assert!(fin.status.success(), "stderr: {}", String::from_utf8_lossy(&fin.stderr));
    let j_fin = assert_single_json_object(&fin.stdout);
    assert_eq!(json::extract_bool_field(&j_fin, "ready"), Some(true));

    let land = fx.cmd(&merge_bin, &fx.repo, &["--json", "land", "T-LAND", "--skip-checks"]);
    assert!(land.status.success(), "stderr: {}", String::from_utf8_lossy(&land.stderr));
    let j_land = assert_single_json_object(&land.stdout);
    assert_eq!(json::extract_string_field(&j_land, "outcome").as_deref(), Some("fast_forward"));

    // 4. Verify status accuracy after FastForward land:
    //    - T-LAND (HEAD == target) MUST report "merged" (not "working"!)
    //    - T-IDLE (0 commits, HEAD == old base < target) MUST report "working" (not "merged"!)
    let st_land = fx.cmd(&task_bin, &fx.repo, &["status", "T-LAND", "--json"]);
    assert!(st_land.status.success());
    let j_st_land = assert_single_json_object(&st_land.stdout);
    assert_eq!(
        json::extract_string_field(&j_st_land, "state").as_deref(),
        Some("merged"),
        "FastForward-landed task must report state=merged, got {j_st_land}"
    );

    let st_idle = fx.cmd(&task_bin, &fx.repo, &["status", "T-IDLE", "--json"]);
    assert!(st_idle.status.success());
    let j_st_idle = assert_single_json_object(&st_idle.stdout);
    assert_eq!(
        json::extract_string_field(&j_st_idle, "state").as_deref(),
        Some("working"),
        "0-commit task after target advance must remain working, got {j_st_idle}"
    );

    // 5. Attempting `task finish T-IDLE` (0 commits since start) MUST be refused even though target moved!
    let fin_idle = fx.cmd(&task_bin, &fx.repo, &["finish", "T-IDLE", "--skip-checks", "--json"]);
    assert!(!fin_idle.status.success(), "0-commit task finish must fail");
    let j_fin_idle = assert_single_json_object(&fin_idle.stdout);
    assert_eq!(json::extract_bool_field(&j_fin_idle, "ready"), Some(false));

    // 6. Doctor with symlinked /tmp worktree_root MUST report 0 false-positive orphaned worktrees!
    let doc = fx.cmd(&flow_bin, &fx.repo, &["--json", "doctor"]);
    assert!(doc.status.success());
    let j_doc = assert_single_json_object(&doc.stdout);
    assert_eq!(
        json::extract_bool_field(&j_doc, "ok"),
        Some(true),
        "doctor must be ok with no false-positive orphans: {j_doc}"
    );
}

#[test]
fn ten_way_concurrent_merge_land_race_stress_test() {
    let fx = TestRepo::new("race-10way");
    let flow_bin = bin_path();
    let count = 10usize;
    let mut tips = Vec::with_capacity(count);

    for i in 1..=count {
        let id = format!("RACE-{i:02}");
        let start = fx.cmd(&flow_bin, &fx.repo, &["start", &id, "--no-hydrate", "--json"]);
        assert!(start.status.success(), "start {id} failed");
        let j = assert_single_json_object(&start.stdout);
        let wt = PathBuf::from(json::extract_string_field(&j, "worktree").unwrap());

        let fname = format!("file_{i:02}.txt");
        fs::write(wt.join(&fname), format!("content from {id}\n")).unwrap();
        run_git(&wt, &["add", &fname]);
        run_git(&wt, &["commit", "-m", &format!("add {fname}")]);
        let tip = run_git(&wt, &["rev-parse", "HEAD"]);
        tips.push((id.clone(), fname, tip));

        let fin = fx.cmd(&flow_bin, &fx.repo, &["finish", &id, "--skip-checks", "--json"]);
        assert!(fin.status.success(), "finish {id} failed");
    }

    // Release 10 OS processes simultaneously to stress CAS ref updates & ref-lock contention!
    let barrier = Arc::new(Barrier::new(count));
    let mut handles = Vec::with_capacity(count);
    for (id, _, _) in &tips {
        let b = Arc::clone(&barrier);
        let bin = flow_bin.clone();
        let repo = fx.repo.clone();
        let state = fx.state_dir.clone();
        let task_id = id.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            let out = Command::new(&bin)
                .current_dir(&repo)
                .args(["merge", "land", &task_id, "--skip-checks", "--json"])
                .env("YYLO_STATE_DIR", &state)
                .env("YYLO_LEDGER_BIN", "")
                .env("GIT_AUTHOR_NAME", "Race Tester")
                .env("GIT_AUTHOR_EMAIL", "race@example.com")
                .env("GIT_COMMITTER_NAME", "Race Tester")
                .env("GIT_COMMITTER_EMAIL", "race@example.com")
                .output()
                .expect("spawn land");
            (task_id, out)
        }));
    }

    let mut landed_commits: Vec<(String, String)> = Vec::with_capacity(count);
    for h in handles {
        let (id, out) = h.join().expect("thread join");
        assert!(
            out.status.success(),
            "concurrent merge land {id} failed!\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let j = assert_single_json_object(&out.stdout);
        let outcome = json::extract_string_field(&j, "outcome").unwrap_or_default();
        assert!(
            matches!(outcome.as_str(), "fast_forward" | "merged"),
            "unexpected outcome for {id}: {j}"
        );
        let commit = json::extract_string_field(&j, "commit").expect("landed commit sha");
        landed_commits.push((id, commit));
    }

    // Verify 0 lost commits AND 0 dropped provenance notes under 10-way concurrency!
    let ctx = git::discover_repo(&fx.repo).unwrap();
    let target_sha = git::rev_parse(&ctx.git_common_dir, "refs/heads/target")
        .unwrap()
        .unwrap();
    let tree_files = run_git(&fx.repo, &["ls-tree", "--name-only", &target_sha]);

    for (id, fname, tip) in &tips {
        assert!(
            git::is_ancestor(&ctx.git_common_dir, tip, &target_sha).unwrap(),
            "task {id} commit {tip} is NOT an ancestor of target {target_sha}!"
        );
        assert!(
            tree_files.lines().any(|l| l == fname),
            "file {fname} from {id} missing in target tree!"
        );
    }
    for (id, commit) in &landed_commits {
        let note = git::read_provenance_note(&ctx.git_common_dir, commit)
            .unwrap()
            .unwrap_or_else(|| panic!("provenance note dropped for concurrently landed {id} ({commit})"));
        assert_eq!(
            json::extract_string_field(&note, "task_id").as_deref(),
            Some(id.as_str())
        );
    }
}

#[cfg(unix)]
#[test]
fn speculative_daemon_batch_bisect_ancestry_and_sigterm_clean_shutdown() {
    use std::os::unix::fs::PermissionsExt;

    let fx = TestRepo::new("daemon-bisect");
    let flow_bin = bin_path();

    // Queue 5 tasks: D-1 modifies README.md, D-2/D-4/D-5 are disjoint, D-3 conflicts with D-1 on README.md!
    let specs = [
        ("D-1", "README.md", "edit by D-1\n"),
        ("D-2", "d2.txt", "d2\n"),
        ("D-3", "README.md", "conflicting edit by D-3\n"),
        ("D-4", "d4.txt", "d4\n"),
        ("D-5", "d5.txt", "d5\n"),
    ];
    let mut tips = Vec::new();
    for (id, file, content) in specs {
        let s = fx.cmd(&flow_bin, &fx.repo, &["start", id, "--no-hydrate", "--json"]);
        assert!(s.status.success());
        let wt = PathBuf::from(
            json::extract_string_field(&assert_single_json_object(&s.stdout), "worktree").unwrap(),
        );
        fs::write(wt.join(file), content).unwrap();
        run_git(&wt, &["add", file]);
        run_git(&wt, &["commit", "-m", &format!("task {id}")]);
        tips.push((id.to_string(), run_git(&wt, &["rev-parse", "HEAD"])));
        assert!(fx.cmd(&flow_bin, &fx.repo, &["finish", id, "--skip-checks"]).status.success());
    }

    // Run --daemon-once --json: D-1, D-2, D-4, D-5 MUST land via bisect while D-3 conflicts!
    let once = fx.cmd(&flow_bin, &fx.repo, &["merge", "land", "--daemon-once", "--skip-checks", "--json"]);
    assert_eq!(once.status.code(), Some(1), "batch with 1 conflict should exit 1");
    let j_once = assert_single_json_object(&once.stdout);
    assert_eq!(json::extract_u64_field(&j_once, "landed"), Some(4));
    assert_eq!(json::extract_u64_field(&j_once, "failed"), Some(1));

    let ctx = git::discover_repo(&fx.repo).unwrap();
    let target_sha = git::rev_parse(&ctx.git_common_dir, "refs/heads/target").unwrap().unwrap();
    for (id, tip) in &tips {
        let anc = git::is_ancestor(&ctx.git_common_dir, tip, &target_sha).unwrap();
        if id == "D-3" {
            assert!(!anc, "conflicting D-3 must NOT be in target");
            assert!(git::rev_parse(&ctx.git_common_dir, "refs/yylo/conflict/D-3").unwrap().is_some());
            assert!(
                git::rev_parse(&ctx.git_common_dir, "refs/yylo/ready/D-3").unwrap().is_none(),
                "conflicting task must be removed from ready queue"
            );
        } else {
            assert!(anc, "healthy landed task {id} tip {tip} MUST be an ancestor of target!");
        }
    }

    // Launch persistent `--daemon` process and test:
    //   1. Socket creation + 0o600 permissions
    //   2. Second `--daemon` fails fast without stealing socket
    //   3. Live wake-ping auto-landing via `task finish`
    //   4. Clean SIGTERM exit + socket unlinked!
    let mut daemon_child = Command::new(&flow_bin)
        .current_dir(&fx.repo)
        .args(["merge", "land", "--daemon", "--skip-checks"])
        .env("YYLO_STATE_DIR", &fx.state_dir)
        .env("YYLO_LEDGER_BIN", "")
        .env("GIT_AUTHOR_NAME", "Daemon Tester")
        .env("GIT_AUTHOR_EMAIL", "daemon@example.com")
        .env("GIT_COMMITTER_NAME", "Daemon Tester")
        .env("GIT_COMMITTER_EMAIL", "daemon@example.com")
        .spawn()
        .expect("spawn daemon");

    let sock = yylo_flow::daemon::socket_path(&ctx);
    let wait_start = Instant::now();
    while !sock.exists() && wait_start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(sock.exists(), "daemon socket {} never appeared", sock.display());
    let sock_mode = fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(sock_mode, 0o600, "daemon socket must be 0o600");

    // Duplicate daemon MUST fail fast without touching live socket!
    let dup = fx.cmd(&flow_bin, &fx.repo, &["merge", "land", "--daemon", "--skip-checks"]);
    assert!(!dup.status.success(), "duplicate daemon must fail fast");
    assert!(sock.exists(), "duplicate daemon must NOT unlink live daemon socket");

    // Start + commit + finish T-WAKE -> wake ping lands it automatically!
    let sw = fx.cmd(&flow_bin, &fx.repo, &["start", "T-WAKE", "--no-hydrate", "--json"]);
    assert!(sw.status.success());
    let wt_wake = PathBuf::from(
        json::extract_string_field(&assert_single_json_object(&sw.stdout), "worktree").unwrap(),
    );
    fs::write(wt_wake.join("wake.txt"), "hello daemon\n").unwrap();
    run_git(&wt_wake, &["add", "wake.txt"]);
    run_git(&wt_wake, &["commit", "-m", "wake task"]);
    let wake_tip = run_git(&wt_wake, &["rev-parse", "HEAD"]);
    assert!(fx.cmd(&flow_bin, &fx.repo, &["finish", "T-WAKE", "--skip-checks"]).status.success());

    let land_wait = Instant::now();
    let mut landed = false;
    while land_wait.elapsed() < Duration::from_secs(5) {
        if let Ok(Some(t)) = git::rev_parse(&ctx.git_common_dir, "refs/heads/target") {
            if git::is_ancestor(&ctx.git_common_dir, &wake_tip, &t).unwrap_or(false) {
                landed = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(landed, "persistent daemon did not auto-land T-WAKE on wake ping");

    // Send SIGTERM and verify clean exit + socket removal!
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGTERM: i32 = 15;
    unsafe {
        kill(daemon_child.id() as i32, SIGTERM);
    }
    let exit_status = daemon_child.wait().expect("wait daemon");
    assert!(
        exit_status.success(),
        "daemon should exit cleanly on SIGTERM, got {exit_status:?}"
    );
    assert!(
        !sock.exists(),
        "daemon socket {} must be cleanly unlinked on SIGTERM",
        sock.display()
    );
}

#[test]
fn apfs_cow_2500_file_hydration_write_isolation_and_cold_json_stdout_purity() {
    let fx = TestRepo::new("cow-2500");
    let flow_bin = bin_path();

    // Commit a subdirectory `web/deps.lock` and configure `[[hydrate]]` with noisy stdout
    // install that builds 2,500 files + 0o555 read-only dir + relative symlink in `.bin/tool`.
    fs::create_dir_all(fx.repo.join("web")).unwrap();
    fs::write(fx.repo.join("web/deps.lock"), "pkg-grid@2.5.0\n").unwrap();

    let install_script = r#"
echo "NOISY_INSTALL_STDOUT_MUST_NOT_LEAK_INTO_JSON"
echo "NOISY_INSTALL_STDERR_TOO" >&2
mkdir -p node_modules/.bin node_modules/ro_pkg
i=0
while [ $i -lt 25 ]; do
  d="node_modules/pkg_$i"
  mkdir -p "$d"
  j=0
  while [ $j -lt 100 ]; do
    printf 'export const v = %d;\n' "$((i * 100 + j))" > "$d/f_$j.js"
    j=$((j + 1))
  done
  i=$((i + 1))
done
printf 'immutable-pkg\n' > node_modules/ro_pkg/const.txt
chmod 444 node_modules/ro_pkg/const.txt
chmod 555 node_modules/ro_pkg
ln -s ../pkg_0/f_0.js node_modules/.bin/tool
"#;

    let toml = format!(
        r#"target = "refs/heads/target"
worktree_root = {}
cache_root = {}
branch_prefix = "task/"

[[hydrate]]
cwd = "web"
lockfile = "deps.lock"
dir = "node_modules"
install = ["sh", "-c", {}]
toolchain = ["echo node-22.0.0", "echo pnpm-9.1.0"]
"#,
        json::escape(&fx.wt_root.display().to_string()),
        json::escape(&fx.cache_root.display().to_string()),
        json::escape(install_script),
    );
    fs::write(fx.repo.join(".yylo/flow.toml"), toml).unwrap();
    run_git(&fx.repo, &["add", "."]);
    run_git(&fx.repo, &["commit", "-m", "add 2500-file hydrate spec"]);
    run_git(&fx.repo, &["branch", "-f", "target", "main"]);

    // 1. Cold-cache `task start H-1 --json` MUST emit strictly pure JSON with ZERO stdout leakage!
    let out1 = fx.cmd(&flow_bin, &fx.repo, &["task", "start", "H-1", "--json"]);
    assert!(
        out1.status.success(),
        "cold hydrate failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );
    let j1 = assert_single_json_object(&out1.stdout);
    assert!(!j1.contains("NOISY_INSTALL_STDOUT"));
    let wt1 = PathBuf::from(json::extract_string_field(&j1, "worktree").unwrap());
    assert!(wt1.join("web/node_modules/pkg_24/f_99.js").is_file());
    assert_eq!(
        fs::read_to_string(wt1.join("web/node_modules/ro_pkg/const.txt")).unwrap(),
        "immutable-pkg\n"
    );

    // 2. Warm-cache `task start H-2 --json` clones 2,500 files via APFS CoW!
    let t0 = Instant::now();
    let out2 = fx.cmd(&flow_bin, &fx.repo, &["task", "start", "H-2", "--json"]);
    let elapsed = t0.elapsed();
    assert!(
        out2.status.success(),
        "warm hydrate failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let j2 = assert_single_json_object(&out2.stdout);
    assert_eq!(json::extract_bool_field(&j2, "cache_hit"), Some(true));
    #[cfg(target_os = "macos")]
    assert_eq!(
        json::extract_string_field(&j2, "method").as_deref(),
        Some("apfs-copyfile-clone")
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "warm CoW hydration of 2500 files should be fast, took {elapsed:?}"
    );

    let wt2 = PathBuf::from(json::extract_string_field(&j2, "worktree").unwrap());
    assert!(wt2.join("web/node_modules/pkg_24/f_99.js").is_file());
    assert_eq!(
        fs::read_to_string(wt2.join("web/node_modules/ro_pkg/const.txt")).unwrap(),
        "immutable-pkg\n"
    );

    #[cfg(unix)]
    {
        let link = wt2.join("web/node_modules/.bin/tool");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("../pkg_0/f_0.js"));
    }

    // 3. Verify strict APFS CoW write isolation: mutating H-2 MUST NOT mutate H-1!
    fs::write(wt2.join("web/node_modules/pkg_0/f_0.js"), "MUTATED_IN_H2\n").unwrap();
    assert_eq!(
        fs::read_to_string(wt1.join("web/node_modules/pkg_0/f_0.js")).unwrap(),
        "export const v = 0;\n"
    );
}

#[test]
fn dirty_unmerged_locked_main_repo_and_checked_out_target_safety() {
    let fx = TestRepo::new("safety");
    let flow_bin = bin_path();

    // 1. Start T-SAFE, add untracked file -> finish MUST refuse!
    let s1 = fx.cmd(&flow_bin, &fx.repo, &["start", "T-SAFE", "--no-hydrate", "--json"]);
    assert!(s1.status.success());
    let wt_safe = PathBuf::from(
        json::extract_string_field(&assert_single_json_object(&s1.stdout), "worktree").unwrap(),
    );
    fs::write(wt_safe.join("untracked.tmp"), "wip\n").unwrap();
    let f_dirty = fx.cmd(&flow_bin, &fx.repo, &["finish", "T-SAFE", "--skip-checks", "--json"]);
    assert!(!f_dirty.status.success());
    assert_eq!(
        json::extract_bool_field(&assert_single_json_object(&f_dirty.stdout), "ready"),
        Some(false)
    );

    // Commit and finish, then test clean --apply refuses unmerged!
    run_git(&wt_safe, &["add", "untracked.tmp"]);
    run_git(&wt_safe, &["commit", "-m", "commit T-SAFE"]);
    assert!(fx.cmd(&flow_bin, &fx.repo, &["finish", "T-SAFE", "--skip-checks"]).status.success());

    let c_unmerged = fx.cmd(&flow_bin, &fx.repo, &["clean", "T-SAFE", "--apply", "--json"]);
    assert!(c_unmerged.status.success());
    let j_unm = assert_single_json_object(&c_unmerged.stdout);
    assert_eq!(json::extract_u64_field(&j_unm, "removed"), Some(0));
    assert!(wt_safe.exists(), "unmerged worktree must NEVER be removed");

    // 2. Checked-out target refusal: switch target to refs/heads/main (checked out at fx.repo).
    let main_toml = format!(
        "target = \"refs/heads/main\"\nworktree_root = {}\ncache_root = {}\n",
        json::escape(&fx.wt_root.display().to_string()),
        json::escape(&fx.cache_root.display().to_string()),
    );
    fs::write(fx.repo.join(".yylo/flow.toml"), &main_toml).unwrap();
    let refused = fx.cmd(&flow_bin, &fx.repo, &["merge", "land", "T-SAFE", "--skip-checks", "--json"]);
    assert!(!refused.status.success());
    let j_ref = assert_single_json_object(&refused.stdout);
    assert_eq!(json::extract_string_field(&j_ref, "outcome").as_deref(), Some("refused"));

    // Restore target = refs/heads/target and land T-SAFE!
    let target_toml = format!(
        "target = \"refs/heads/target\"\nworktree_root = {}\ncache_root = {}\n",
        json::escape(&fx.wt_root.display().to_string()),
        json::escape(&fx.cache_root.display().to_string()),
    );
    fs::write(fx.repo.join(".yylo/flow.toml"), &target_toml).unwrap();
    assert!(fx.cmd(&flow_bin, &fx.repo, &["merge", "land", "T-SAFE", "--skip-checks"]).status.success());

    // 3. Even after merge, dirty worktree (untracked file) MUST NOT be removed by clean --apply!
    fs::write(wt_safe.join("keep-me.txt"), "unsaved notes\n").unwrap();
    let c_dirty = fx.cmd(&flow_bin, &fx.repo, &["clean", "T-SAFE", "--apply", "--json"]);
    assert!(c_dirty.status.success());
    assert!(wt_safe.exists(), "dirty merged worktree must NEVER be removed");
    fs::remove_file(wt_safe.join("keep-me.txt")).unwrap();

    // 4. `T-SAFE` was auto-locked with `yylo:T-SAFE` on start. First verify a manually locked
    //    worktree is PRESERVED by `clean --apply`, then re-lock as `yylo:T-SAFE` and verify
    //    `clean --apply` unlocks and removes it cleanly (while NEVER touching main repo root)!
    run_git(&fx.repo, &["worktree", "unlock", &wt_safe.display().to_string()]);
    run_git(
        &fx.repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "manual-hold",
            &wt_safe.display().to_string(),
        ],
    );
    let c_manual = fx.cmd(&flow_bin, &fx.repo, &["clean", "T-SAFE", "--apply", "--json"]);
    assert!(c_manual.status.success());
    let j_manual = assert_single_json_object(&c_manual.stdout);
    assert_eq!(json::extract_u64_field(&j_manual, "removed"), Some(0));
    assert_eq!(json::extract_u64_field(&j_manual, "skipped"), Some(1));
    assert!(
        j_manual.contains("worktree manually locked"),
        "expected manual lock skip reason, got: {j_manual}"
    );
    assert!(wt_safe.exists(), "manually locked worktree must NEVER be removed");

    run_git(&fx.repo, &["worktree", "unlock", &wt_safe.display().to_string()]);
    run_git(
        &fx.repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "yylo:T-SAFE",
            &wt_safe.display().to_string(),
        ],
    );
    let c_locked = fx.cmd(&flow_bin, &fx.repo, &["clean", "T-SAFE", "--apply", "--json"]);
    assert!(c_locked.status.success());
    let j_locked = assert_single_json_object(&c_locked.stdout);
    assert_eq!(json::extract_u64_field(&j_locked, "removed"), Some(1));
    assert!(!wt_safe.exists(), "yylo-locked clean+merged worktree should unlock and remove");
    assert!(fx.repo.join(".git").is_dir(), "main repo root must NEVER be removed");

    // 5. Manually delete a worktree directory -> `task start` must prune & recreate cleanly!
    let s_rec = fx.cmd(&flow_bin, &fx.repo, &["start", "T-RECREATE", "--no-hydrate", "--json"]);
    assert!(s_rec.status.success());
    let wt_rec = PathBuf::from(
        json::extract_string_field(&assert_single_json_object(&s_rec.stdout), "worktree").unwrap(),
    );
    fs::remove_dir_all(&wt_rec).unwrap();
    let s_rec2 = fx.cmd(&flow_bin, &fx.repo, &["start", "T-RECREATE", "--no-hydrate", "--json"]);
    assert!(
        s_rec2.status.success(),
        "recreating manually deleted worktree failed: {}",
        String::from_utf8_lossy(&s_rec2.stderr)
    );
    let j_rec2 = assert_single_json_object(&s_rec2.stdout);
    assert_eq!(json::extract_bool_field(&j_rec2, "reused"), Some(false));
    assert!(wt_rec.join(".git").is_file());

    // 6. Cyclic symlink inside cache_root must NOT hang `doctor`!
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        fs::create_dir_all(fx.cache_root.join("cycle")).unwrap();
        symlink("..", fx.cache_root.join("cycle/loop")).unwrap();
        let doc = fx.cmd(&flow_bin, &fx.repo, &["doctor", "--json"]);
        assert!(doc.status.success());
        let _ = assert_single_json_object(&doc.stdout);
    }
}

#[test]
fn superpower_1_conflict_radar_and_zero_checkout_review() {
    let fx = TestRepo::new("sp1-radar-review");
    let flow_bin = bin_path();

    // Start 3 active tasks: T1 & T2 overlap on README.md; T3 is disjoint (src/feature.rs).
    let s1 = fx.cmd(&flow_bin, &fx.repo, &["task", "start", "T1", "--no-hydrate", "--json"]);
    let s2 = fx.cmd(&flow_bin, &fx.repo, &["task", "start", "T2", "--no-hydrate", "--json"]);
    let s3 = fx.cmd(&flow_bin, &fx.repo, &["task", "start", "T3", "--no-hydrate", "--json"]);
    assert!(s1.status.success() && s2.status.success() && s3.status.success());

    let wt1 = PathBuf::from(
        json::extract_string_field(&assert_single_json_object(&s1.stdout), "worktree").unwrap(),
    );
    let wt2 = PathBuf::from(
        json::extract_string_field(&assert_single_json_object(&s2.stdout), "worktree").unwrap(),
    );
    let wt3 = PathBuf::from(
        json::extract_string_field(&assert_single_json_object(&s3.stdout), "worktree").unwrap(),
    );

    fs::write(wt1.join("README.md"), "change from T1\n").unwrap();
    run_git(&wt1, &["commit", "-am", "T1 edits README"]);

    fs::write(wt2.join("README.md"), "change from T2\n").unwrap();
    run_git(&wt2, &["commit", "-am", "T2 edits README"]);

    fs::create_dir_all(wt3.join("src")).unwrap();
    fs::write(wt3.join("src/feature.rs"), "pub fn feature() -> i32 { 42 }\n").unwrap();
    run_git(&wt3, &["add", "src/feature.rs"]);
    run_git(&wt3, &["commit", "-m", "T3 adds feature"]);

    let ctx = git::discover_repo(&fx.repo).unwrap();
    let wts_before = git::worktree_list(&ctx.git_common_dir).unwrap().len();

    // 1. Pairwise conflict radar in JSON mode detects T1 <-> T2 on README.md with 0 disk checkouts.
    let radar_json = fx.cmd(
        &flow_bin,
        &fx.repo,
        &["task", "status", "--conflicts", "--json"],
    );
    assert!(radar_json.status.success());
    let j_radar = assert_single_json_object(&radar_json.stdout);
    assert!(j_radar.contains("\"conflicts\":[{\"task_a\":\"T1\",\"task_b\":\"T2\",\"files\":[\"README.md\"]}]"), "unexpected radar json: {j_radar}");

    // Table mode also prints the conflict radar clearly.
    let radar_text = fx.cmd(&flow_bin, &fx.repo, &["task", "status", "--conflicts"]);
    assert!(radar_text.status.success());
    let t_radar = String::from_utf8_lossy(&radar_text.stdout);
    assert!(t_radar.contains("T1 <-> T2: README.md"), "got:\n{t_radar}");

    // 2. Zero-checkout `merge review T3` emits clean unified diff directly to stdout!
    let rev_raw = fx.cmd(&flow_bin, &fx.repo, &["merge", "review", "T3"]);
    assert!(rev_raw.status.success());
    let diff_str = String::from_utf8_lossy(&rev_raw.stdout);
    assert!(diff_str.contains("+pub fn feature() -> i32 { 42 }"), "got:\n{diff_str}");

    // Alias `merge preview T3 --stat` emits diffstat!
    let rev_stat = fx.cmd(&flow_bin, &fx.repo, &["merge", "preview", "T3", "--stat"]);
    assert!(rev_stat.status.success());
    let stat_str = String::from_utf8_lossy(&rev_stat.stdout);
    assert!(stat_str.contains("src/feature.rs"), "got:\n{stat_str}");

    // `merge review T3 --json` includes risk metadata and diff.
    let rev_json = fx.cmd(&flow_bin, &fx.repo, &["merge", "review", "T3", "--json"]);
    assert!(rev_json.status.success());
    let j_rev = assert_single_json_object(&rev_json.stdout);
    assert_eq!(json::extract_string_field(&j_rev, "outcome").as_deref(), Some("clean"));
    assert_eq!(json::extract_string_field(&j_rev, "risk_level").as_deref(), Some("standard"));
    assert_eq!(json::extract_u64_field(&j_rev, "recommended_reviews"), Some(1));
    assert_eq!(json::extract_u64_field(&j_rev, "changed_files_count"), Some(1));

    // 3. Land T1, then `merge review T2` detects conflict in memory and exits non-zero!
    assert!(fx.cmd(&flow_bin, &fx.repo, &["task", "finish", "T1", "--skip-checks"]).status.success());
    assert!(fx.cmd(&flow_bin, &fx.repo, &["merge", "land", "T1", "--skip-checks"]).status.success());

    let rev_conf = fx.cmd(&flow_bin, &fx.repo, &["merge", "review", "T2", "--json"]);
    assert!(!rev_conf.status.success(), "conflicting review must exit non-zero");
    let j_conf = assert_single_json_object(&rev_conf.stdout);
    assert_eq!(json::extract_string_field(&j_conf, "outcome").as_deref(), Some("conflict"));
    assert!(j_conf.contains("\"files\":[\"README.md\"]"), "got: {j_conf}");

    let wts_after = git::worktree_list(&ctx.git_common_dir).unwrap().len();
    assert_eq!(wts_before, wts_after, "zero candidate worktrees created during radar/review");
}

#[test]
fn superpower_2_sparse_checkout_scoped_worktrees() {
    let fx = TestRepo::new("sp2-sparse");
    let flow_bin = bin_path();

    // Populate multiple top-level packages on main & target.
    fs::create_dir_all(fx.repo.join("packages/api")).unwrap();
    fs::create_dir_all(fx.repo.join("packages/shared")).unwrap();
    fs::create_dir_all(fx.repo.join("packages/web")).unwrap();
    fs::create_dir_all(fx.repo.join("docs")).unwrap();
    fs::write(fx.repo.join("packages/api/mod.rs"), "pub fn api() {}\n").unwrap();
    fs::write(fx.repo.join("packages/shared/lib.rs"), "pub fn shared() {}\n").unwrap();
    fs::write(fx.repo.join("packages/web/app.tsx"), "export const App = () => null;\n").unwrap();
    fs::write(fx.repo.join("docs/guide.md"), "# Guide\n").unwrap();
    run_git(&fx.repo, &["add", "."]);
    run_git(&fx.repo, &["commit", "-m", "add monorepo packages"]);
    run_git(&fx.repo, &["branch", "-f", "target", "main"]);

    // Invalid paths must be rejected cleanly before touching git worktrees!
    for bad in ["../escape", "/etc/passwd", "-flag", "packages/../web"] {
        let rej = fx.cmd(
            &flow_bin,
            &fx.repo,
            &["task", "start", "T-BAD", "--paths", bad, "--no-hydrate"],
        );
        assert!(!rej.status.success(), "expected --paths {bad:?} to be rejected");
    }

    // Start sparse task scoped to packages/api,packages/shared and repeatable --path docs.
    let start = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "start",
            "T-SPARSE",
            "--paths",
            "packages/api,packages/shared",
            "--path",
            "docs",
            "--no-hydrate",
            "--json",
        ],
    );
    assert!(
        start.status.success(),
        "sparse start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let j = assert_single_json_object(&start.stdout);
    assert!(
        j.contains("\"sparse_paths\":[\"packages/api\",\"packages/shared\",\"docs\"]"),
        "expected sparse_paths in JSON, got: {j}"
    );
    let wt = PathBuf::from(json::extract_string_field(&j, "worktree").unwrap());

    assert!(wt.join("packages/api/mod.rs").is_file());
    assert!(wt.join("packages/shared/lib.rs").is_file());
    assert!(wt.join("docs/guide.md").is_file());
    assert!(
        !wt.join("packages/web").exists(),
        "unrelated packages/web MUST NOT be materialized on disk!"
    );
}

#[test]
fn superpower_3_7_8a_provenance_notes_worktree_lock_rerere_and_risk_classification() {
    let fx = TestRepo::new("sp3-7-8a");
    let flow_bin = bin_path();

    // Start 3 tasks representing docs (0), standard (1), and high (2) risk levels!
    let s_docs = fx.cmd(&flow_bin, &fx.repo, &["task", "start", "T-DOCS", "--no-hydrate", "--json"]);
    let s_std = fx.cmd(&flow_bin, &fx.repo, &["task", "start", "T-STD", "--no-hydrate", "--json"]);
    let s_high = fx.cmd(
        &flow_bin,
        &fx.repo,
        &["task", "start", "T-HIGH", "--rerere", "--no-hydrate", "--json"],
    );
    assert!(s_docs.status.success() && s_std.status.success() && s_high.status.success());

    let wt_docs = PathBuf::from(
        json::extract_string_field(&assert_single_json_object(&s_docs.stdout), "worktree").unwrap(),
    );
    let wt_std = PathBuf::from(
        json::extract_string_field(&assert_single_json_object(&s_std.stdout), "worktree").unwrap(),
    );
    let wt_high = PathBuf::from(
        json::extract_string_field(&assert_single_json_object(&s_high.stdout), "worktree").unwrap(),
    );

    // Superpower #7: Verify auto worktree lock (`yylo:<id>`) and shared rerere setup!
    let ctx = git::discover_repo(&fx.repo).unwrap();
    let wts = git::worktree_list(&ctx.git_common_dir).unwrap();
    for (id, path) in [("T-DOCS", &wt_docs), ("T-STD", &wt_std), ("T-HIGH", &wt_high)] {
        let info = wts.iter().find(|w| git::same_path(&w.path, path)).unwrap();
        assert!(info.locked, "{id} should be auto-locked on start");
        assert_eq!(info.lock_reason.as_deref(), Some(format!("yylo:{id}").as_str()));
    }
    assert!(ctx.git_common_dir.join("rr-cache").is_dir());
    let rerere_cfg = run_git(&fx.repo, &["config", "--get", "rerere.enabled"]);
    assert_eq!(rerere_cfg, "true");

    // Commit changes for each risk level:
    fs::create_dir_all(wt_docs.join("docs")).unwrap();
    fs::write(wt_docs.join("docs/notes.md"), "# Notes\n").unwrap();
    run_git(&wt_docs, &["add", "docs/notes.md"]);
    run_git(&wt_docs, &["commit", "-m", "docs update"]);

    fs::create_dir_all(wt_std.join("src")).unwrap();
    fs::write(wt_std.join("src/widget.rs"), "pub fn widget() {}\n").unwrap();
    run_git(&wt_std, &["add", "src/widget.rs"]);
    run_git(&wt_std, &["commit", "-m", "add widget"]);

    fs::create_dir_all(wt_high.join("src/auth")).unwrap();
    fs::write(wt_high.join("src/auth/token.rs"), "pub fn verify() -> bool { true }\n").unwrap();
    run_git(&wt_high, &["add", "src/auth/token.rs"]);
    run_git(&wt_high, &["commit", "-m", "add auth token verifier"]);

    // Superpower #8a: Verify risk classification on `task finish --json`!
    let f_docs = assert_single_json_object(
        &fx.cmd(&flow_bin, &fx.repo, &["task", "finish", "T-DOCS", "--skip-checks", "--json"]).stdout,
    );
    assert_eq!(json::extract_string_field(&f_docs, "risk_level").as_deref(), Some("docs"));
    assert_eq!(json::extract_u64_field(&f_docs, "recommended_reviews"), Some(0));
    assert_eq!(json::extract_u64_field(&f_docs, "changed_files_count"), Some(1));

    let f_std = assert_single_json_object(
        &fx.cmd(&flow_bin, &fx.repo, &["task", "finish", "T-STD", "--skip-checks", "--json"]).stdout,
    );
    assert_eq!(json::extract_string_field(&f_std, "risk_level").as_deref(), Some("standard"));
    assert_eq!(json::extract_u64_field(&f_std, "recommended_reviews"), Some(1));

    let f_high = assert_single_json_object(
        &fx.cmd(&flow_bin, &fx.repo, &["task", "finish", "T-HIGH", "--skip-checks", "--json"]).stdout,
    );
    assert_eq!(json::extract_string_field(&f_high, "risk_level").as_deref(), Some("high"));
    assert_eq!(json::extract_u64_field(&f_high, "recommended_reviews"), Some(2));

    // Also surfaced in `task status <id> --json`!
    let st_high = assert_single_json_object(
        &fx.cmd(&flow_bin, &fx.repo, &["task", "status", "T-HIGH", "--json"]).stdout,
    );
    assert_eq!(json::extract_string_field(&st_high, "risk_level").as_deref(), Some("high"));
    assert_eq!(json::extract_u64_field(&st_high, "recommended_reviews"), Some(2));

    // Superpower #3: Land T-DOCS via FF (remember its exact tip SHA before landing!)
    let tip_docs = run_git(&wt_docs, &["rev-parse", "HEAD"]);
    let l_docs = fx.cmd(
        &flow_bin,
        &fx.repo,
        &["merge", "land", "T-DOCS", "--skip-checks", "--clean", "--json"],
    );
    assert!(l_docs.status.success());
    let j_ldocs = assert_single_json_object(&l_docs.stdout);
    assert_eq!(json::extract_string_field(&j_ldocs, "commit").as_deref(), Some(tip_docs.as_str()));
    // `--clean` unlocked the `yylo:T-DOCS` lock and removed wt_docs!
    assert_eq!(json::extract_bool_field(&j_ldocs, "cleaned"), Some(true));
    assert!(!wt_docs.exists());

    // Read provenance note by task ID AND by commit SHA (commit SHA was NEVER mutated!)
    let p_by_id = fx.cmd(&flow_bin, &fx.repo, &["task", "provenance", "T-DOCS", "--json"]);
    assert!(p_by_id.status.success());
    let j_pid = assert_single_json_object(&p_by_id.stdout);
    assert_eq!(json::extract_bool_field(&j_pid, "found"), Some(true));
    assert_eq!(json::extract_string_field(&j_pid, "commit").as_deref(), Some(tip_docs.as_str()));
    assert_eq!(json::extract_string_field(&j_pid, "risk_level").as_deref(), Some("docs"));
    assert_eq!(json::extract_string_field(&j_pid, "outcome").as_deref(), Some("fast_forward"));

    let p_by_sha = fx.cmd(&flow_bin, &fx.repo, &["merge", "provenance", &tip_docs]);
    assert!(p_by_sha.status.success());
    let p_text = String::from_utf8_lossy(&p_by_sha.stdout);
    assert!(p_text.contains("task_id:     T-DOCS"), "got:\n{p_text}");
    assert!(p_text.contains("risk_level:  docs"), "got:\n{p_text}");

    // Speculative batch land T-STD and T-HIGH via `--daemon-once` and verify provenance notes on both!
    // First manually lock T-HIGH so `--clean` MUST skip it while cleaning T-STD!
    run_git(&fx.repo, &["worktree", "unlock", &wt_high.display().to_string()]);
    run_git(
        &fx.repo,
        &["worktree", "lock", "--reason", "keep-for-debug", &wt_high.display().to_string()],
    );

    let batch = fx.cmd(
        &flow_bin,
        &fx.repo,
        &["merge", "land", "--daemon-once", "--skip-checks", "--clean", "--json"],
    );
    assert!(batch.status.success());
    let _ = assert_single_json_object(&batch.stdout);
    assert!(!wt_std.exists(), "yylo-locked T-STD should be cleaned after batch land");
    assert!(wt_high.exists(), "manually locked T-HIGH must NOT be cleaned by --clean");

    let p_high = fx.cmd(&flow_bin, &fx.repo, &["task", "provenance", "T-HIGH", "--json"]);
    assert!(p_high.status.success());
    let j_phigh = assert_single_json_object(&p_high.stdout);
    assert_eq!(json::extract_string_field(&j_phigh, "task_id").as_deref(), Some("T-HIGH"));
    assert_eq!(json::extract_string_field(&j_phigh, "risk_level").as_deref(), Some("high"));
    assert_eq!(json::extract_string_field(&j_phigh, "outcome").as_deref(), Some("merged"));
}

#[test]
fn adversarial_radar_truncation_flag_order_and_review_edge_cases() {
    let fx = TestRepo::new("adv-radar-review");
    let flow_bin = bin_path();

    // Configure hostile git diff settings to verify merge review ignores them!
    run_git(&fx.repo, &["config", "color.ui", "always"]);
    run_git(&fx.repo, &["config", "diff.external", "echo"]);

    // Start A-01 (modifies README.md + binary + non-UTF8 + special chars) and Z-34 (conflicts on README.md).
    let s1 = fx.cmd(&flow_bin, &fx.repo, &["task", "start", "A-01", "--no-hydrate", "--json"]);
    assert!(s1.status.success());
    let wt1 = PathBuf::from(
        json::extract_string_field(&assert_single_json_object(&s1.stdout), "worktree").unwrap(),
    );
    fs::write(wt1.join("README.md"), "A-01 edit\n").unwrap();
    fs::write(wt1.join("bin.dat"), b"\x00\xff\xfe\x01binary\x02").unwrap();
    fs::write(wt1.join("weird\"file\\name.txt"), b"ctrl:\x01\x02 quote:\" slash:\\ raw:\xff\n").unwrap();
    run_git(&wt1, &["add", "."]);
    run_git(&wt1, &["commit", "-m", "A-01 special files"]);

    let s2 = fx.cmd(&flow_bin, &fx.repo, &["task", "start", "Z-34", "--no-hydrate", "--json"]);
    assert!(s2.status.success());
    let wt2 = PathBuf::from(
        json::extract_string_field(&assert_single_json_object(&s2.stdout), "worktree").unwrap(),
    );
    fs::write(wt2.join("README.md"), "Z-34 conflicting edit\n").unwrap();
    run_git(&wt2, &["commit", "-am", "Z-34 edit"]);

    // Add 32 more active task branches so total_active == 34 (> MAX_CONFLICT_RADAR_TASKS = 32)!
    for i in 2..=33 {
        let br = format!("task/M-{i:02}");
        run_git(&fx.repo, &["branch", &br, "target"]);
    }

    // 1. Flag order variations: `--conflicts --json` vs `--json --conflicts` AND `merge status`
    for args in [
        &["task", "status", "--conflicts", "--json"][..],
        &["task", "status", "--json", "--conflicts"][..],
        &["merge", "status", "--conflicts", "--json"][..],
    ] {
        let out = fx.cmd(&flow_bin, &fx.repo, args);
        assert!(out.status.success(), "args {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        let j = assert_single_json_object(&out.stdout);
        assert_eq!(json::extract_bool_field(&j, "conflicts_truncated"), Some(true), "got: {j}");
        assert_eq!(json::extract_u64_field(&j, "conflicts_scanned"), Some(32), "got: {j}");
        assert_eq!(json::extract_u64_field(&j, "conflicts_total_active"), Some(34), "got: {j}");
    }

    // Text mode emits clear truncation warning
    let text_out = fx.cmd(&flow_bin, &fx.repo, &["task", "status", "--conflicts"]);
    assert!(text_out.status.success());
    let txt = String::from_utf8_lossy(&text_out.stdout);
    assert!(txt.contains("WARNING: conflict radar capped at 32 of 34"), "got:\n{txt}");

    // 2. Single-task conflict radar for Z-34 (sorted past index 31!) STILL catches A-01 <-> Z-34!
    let z_radar = fx.cmd(&flow_bin, &fx.repo, &["task", "status", "Z-34", "--conflicts", "--json"]);
    assert!(z_radar.status.success());
    let jz = assert_single_json_object(&z_radar.stdout);
    assert!(
        jz.contains("\"task_a\":\"A-01\",\"task_b\":\"Z-34\",\"files\":[\"README.md\"]"),
        "single-task radar for Z-34 missed conflict past cap: {jz}"
    );

    // 3. `merge review` with hostile git config, binary/non-UTF8/control chars/quotes, and flag order
    for args in [
        &["merge", "review", "--stat", "A-01"][..],
        &["merge", "review", "A-01", "--stat"][..],
    ] {
        let stat_out = fx.cmd(&flow_bin, &fx.repo, args);
        assert!(stat_out.status.success());
        let s = String::from_utf8_lossy(&stat_out.stdout);
        assert!(!s.contains('\x1b'), "ANSI color leaked into review --stat");
        assert!(s.contains("bin.dat"), "missing bin.dat in stat: {s}");
    }

    let rev_json = fx.cmd(&flow_bin, &fx.repo, &["merge", "review", "A-01", "--json"]);
    assert!(rev_json.status.success());
    let jr = assert_single_json_object(&rev_json.stdout);
    let diff = json::extract_string_field(&jr, "diff").unwrap();
    assert!(!diff.contains('\x1b'), "ANSI color leaked into review --json");
    assert!(diff.contains("Binary files /dev/null and b/bin.dat differ"), "got diff:\n{diff}");

    // Option injection rejected cleanly
    let bad_rev = fx.cmd(&flow_bin, &fx.repo, &["merge", "review", "-bad"]);
    assert!(!bad_rev.status.success());

    // Empty diff review (already merged task) reports risk_level = "none", changed_files_count = 0
    assert!(fx.cmd(&flow_bin, &fx.repo, &["task", "finish", "A-01", "--skip-checks"]).status.success());
    assert!(fx.cmd(&flow_bin, &fx.repo, &["merge", "land", "A-01", "--skip-checks"]).status.success());
    let empty_rev = fx.cmd(&flow_bin, &fx.repo, &["merge", "review", "A-01", "--json"]);
    assert!(empty_rev.status.success());
    let j_empty = assert_single_json_object(&empty_rev.stdout);
    assert_eq!(json::extract_string_field(&j_empty, "risk_level").as_deref(), Some("none"));
    assert_eq!(json::extract_u64_field(&j_empty, "changed_files_count"), Some(0));
    assert_eq!(json::extract_string_field(&j_empty, "diff").as_deref(), Some(""));
}

#[test]
fn adversarial_sparse_concurrency_hydration_and_validation() {
    let fx = TestRepo::new("adv-sparse");
    let flow_bin = bin_path();

    fs::create_dir_all(fx.repo.join("packages/api")).unwrap();
    fs::create_dir_all(fx.repo.join("packages/web")).unwrap();
    fs::write(fx.repo.join("root.lock"), "root-v1\n").unwrap();
    fs::write(fx.repo.join("packages/api/api.lock"), "api-v1\n").unwrap();
    fs::write(fx.repo.join("packages/api/mod.rs"), "pub fn api() {}\n").unwrap();
    fs::write(fx.repo.join("packages/web/app.ts"), "export {};\n").unwrap();
    fs::write(fx.repo.join(".gitignore"), "vendor/\n").unwrap();

    let toml = format!(
        r#"target = "refs/heads/target"
worktree_root = {}
cache_root = {}
branch_prefix = "task/"

[[hydrate]]
cwd = "."
lockfile = "root.lock"
dir = "packages/web/node_modules"
install = ["sh", "-c", "mkdir -p packages/web/node_modules && echo out > packages/web/node_modules/x.js"]

[[hydrate]]
cwd = "packages/api"
lockfile = "api.lock"
dir = "vendor"
install = ["sh", "-c", "mkdir -p vendor && echo ok > vendor/dep.rs"]
"#,
        json::escape(&fx.wt_root.display().to_string()),
        json::escape(&fx.cache_root.display().to_string()),
    );
    fs::write(fx.repo.join(".yylo/flow.toml"), toml).unwrap();
    run_git(&fx.repo, &["add", "."]);
    run_git(&fx.repo, &["commit", "-m", "monorepo with sparse hydrate specs"]);
    run_git(&fx.repo, &["branch", "-f", "target", "main"]);

    // 1. Path & flag validation edge cases
    for bad in ["a,,b", ".", ".git", "packages/.git", "does/not/exist", "packages/api/mod.rs"] {
        let rej = fx.cmd(&flow_bin, &fx.repo, &["task", "start", "T-BAD", "--paths", bad, "--no-hydrate"]);
        assert!(!rej.status.success(), "expected --paths {bad:?} to be rejected");
    }
    let ctx = git::discover_repo(&fx.repo).unwrap();
    assert_eq!(
        git::rev_parse(&ctx.git_common_dir, "refs/heads/task/T-BAD").unwrap(),
        None,
        "failed sparse starts must never leave orphaned branch refs"
    );

    // Contradictory --rerere --no-rerere rejected
    let bad_flags = fx.cmd(
        &flow_bin,
        &fx.repo,
        &["task", "start", "T-BAD2", "--rerere", "--no-rerere", "--no-hydrate"],
    );
    assert!(!bad_flags.status.success());

    // 2. Sparse worktree hydration: in-cone `packages/api/vendor` hydrates, out-of-cone
    //    `packages/web/node_modules` is SKIPPED so `packages/web` is never created and status stays clean!
    let sp_hyd = fx.cmd(
        &flow_bin,
        &fx.repo,
        &["task", "start", "T-HYD", "--paths", "./packages/api/", "--json"],
    );
    assert!(
        sp_hyd.status.success(),
        "sparse hydrate start failed: {}",
        String::from_utf8_lossy(&sp_hyd.stderr)
    );
    let j_hyd = assert_single_json_object(&sp_hyd.stdout);
    let wt_hyd = PathBuf::from(json::extract_string_field(&j_hyd, "worktree").unwrap());
    assert!(wt_hyd.join("packages/api/vendor/dep.rs").is_file());
    assert!(
        !wt_hyd.join("packages/web").exists(),
        "out-of-cone hydrate spec must NOT materialize packages/web!"
    );
    assert!(
        git::is_worktree_clean(&wt_hyd).unwrap(),
        "sparse worktree must remain git-clean after hydration"
    );

    // Reusing without --paths reports active sparse_paths accurately!
    let sp_reuse = fx.cmd(&flow_bin, &fx.repo, &["task", "start", "T-HYD", "--no-hydrate", "--json"]);
    assert!(sp_reuse.status.success());
    let j_reuse = assert_single_json_object(&sp_reuse.stdout);
    assert_eq!(json::extract_bool_field(&j_reuse, "reused"), Some(true));
    assert!(j_reuse.contains("\"sparse_paths\":[\"packages/api\"]"), "got: {j_reuse}");

    // 3. 6-way concurrent sparse `task start --paths` on a repo (zero `.git/config.lock` races!)
    let n = 6usize;
    let barrier = Arc::new(Barrier::new(n));
    let mut handles = Vec::with_capacity(n);
    for i in 1..=n {
        let b = Arc::clone(&barrier);
        let bin = flow_bin.clone();
        let repo = fx.repo.clone();
        let state = fx.state_dir.clone();
        let id = format!("SP-CONC-{i}");
        let path = if i % 2 == 0 { "packages/api" } else { "packages/web" };
        handles.push(thread::spawn(move || {
            b.wait();
            let out = Command::new(&bin)
                .current_dir(&repo)
                .args(["task", "start", &id, "--paths", path, "--no-hydrate", "--json"])
                .env("YYLO_STATE_DIR", &state)
                .env("YYLO_LEDGER_BIN", "")
                .output()
                .expect("spawn sparse start");
            (id, out)
        }));
    }
    for h in handles {
        let (id, out) = h.join().unwrap();
        assert!(
            out.status.success(),
            "concurrent sparse start {id} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = assert_single_json_object(&out.stdout);
    }

    // Main repo MUST remain non-sparse with both packages intact!
    assert_eq!(git::sparse_checkout_dirs(&fx.repo).unwrap(), None);
    assert!(fx.repo.join("packages/api/mod.rs").is_file());
    assert!(fx.repo.join("packages/web/app.ts").is_file());
}

#[test]
fn adversarial_provenance_and_worktree_lock_edge_cases() {
    let fx = TestRepo::new("adv-prov-lock");
    let flow_bin = bin_path();
    let ctx = git::discover_repo(&fx.repo).unwrap();

    // Start, commit, finish, and land T-PROV
    let s = fx.cmd(&flow_bin, &fx.repo, &["task", "start", "T-PROV", "--no-hydrate", "--json"]);
    assert!(s.status.success());
    let wt = PathBuf::from(
        json::extract_string_field(&assert_single_json_object(&s.stdout), "worktree").unwrap(),
    );
    fs::write(wt.join("feature.rs"), "pub fn f() {}\n").unwrap();
    run_git(&wt, &["add", "feature.rs"]);
    run_git(&wt, &["commit", "-m", "add feature"]);
    assert!(fx.cmd(&flow_bin, &fx.repo, &["task", "finish", "T-PROV", "--skip-checks"]).status.success());
    let land = fx.cmd(&flow_bin, &fx.repo, &["merge", "land", "T-PROV", "--skip-checks", "--json"]);
    assert!(land.status.success());
    let landed_sha = json::extract_string_field(&assert_single_json_object(&land.stdout), "commit").unwrap();

    // 1. Lock with NO reason (`git worktree lock <wt>`) -> clean --apply MUST skip!
    run_git(&fx.repo, &["worktree", "unlock", &wt.display().to_string()]);
    run_git(&fx.repo, &["worktree", "lock", &wt.display().to_string()]);
    let c_noreason = fx.cmd(&flow_bin, &fx.repo, &["clean", "T-PROV", "--apply", "--json"]);
    assert!(c_noreason.status.success());
    assert_eq!(json::extract_u64_field(&assert_single_json_object(&c_noreason.stdout), "removed"), Some(0));
    assert!(wt.exists(), "worktree locked with no reason must NEVER be removed");

    // 2. Lock with mismatched `yylo:OTHER-TASK` -> clean T-PROV --apply MUST skip!
    run_git(&fx.repo, &["worktree", "unlock", &wt.display().to_string()]);
    run_git(
        &fx.repo,
        &["worktree", "lock", "--reason", "yylo:OTHER-TASK", &wt.display().to_string()],
    );
    let c_other = fx.cmd(&flow_bin, &fx.repo, &["clean", "T-PROV", "--apply", "--json"]);
    assert!(c_other.status.success());
    assert_eq!(json::extract_u64_field(&assert_single_json_object(&c_other.stdout), "removed"), Some(0));
    assert!(wt.exists(), "worktree locked with yylo:OTHER-TASK must NEVER be unlocked for T-PROV");

    // Unlock and remove worktree, then delete BOTH branch AND refs/yylo/merged/T-PROV!
    run_git(&fx.repo, &["worktree", "unlock", &wt.display().to_string()]);
    run_git(&fx.repo, &["worktree", "remove", &wt.display().to_string()]);
    git::delete_ref(&ctx.git_common_dir, "refs/heads/task/T-PROV").unwrap();
    git::delete_ref(&ctx.git_common_dir, "refs/yylo/merged/T-PROV").unwrap();

    // 3. `task provenance T-PROV --json` STILL resolves via provenance note scan!
    let p_deleted = fx.cmd(&flow_bin, &fx.repo, &["task", "provenance", "T-PROV", "--json"]);
    assert!(
        p_deleted.status.success(),
        "provenance lookup after branch+merged ref deletion failed: {}",
        String::from_utf8_lossy(&p_deleted.stderr)
    );
    let j_del = assert_single_json_object(&p_deleted.stdout);
    assert_eq!(json::extract_string_field(&j_del, "commit").as_deref(), Some(landed_sha.as_str()));
    assert_eq!(json::extract_string_field(&j_del, "task_id").as_deref(), Some("T-PROV"));

    // 4. Short SHA (7 chars) and annotated tag both resolve cleanly!
    let short = &landed_sha[..7];
    let p_short = fx.cmd(&flow_bin, &fx.repo, &["task", "provenance", short, "--json"]);
    assert!(p_short.status.success());
    let _ = assert_single_json_object(&p_short.stdout);

    run_git(&fx.repo, &["tag", "-a", "v1.0", "-m", "release v1.0", &landed_sha]);
    let p_tag = fx.cmd(&flow_bin, &fx.repo, &["task", "provenance", "v1.0", "--json"]);
    assert!(p_tag.status.success());
    let j_tag = assert_single_json_object(&p_tag.stdout);
    assert_eq!(json::extract_bool_field(&j_tag, "found"), Some(true));
    assert_eq!(json::extract_string_field(&j_tag, "commit").as_deref(), Some(landed_sha.as_str()));

    // 5. Commit with NO provenance note exits 1 with valid JSON (`found: false`)
    let base_sha = run_git(&fx.repo, &["rev-parse", "main"]);
    let p_none = fx.cmd(&flow_bin, &fx.repo, &["task", "provenance", &base_sha, "--json"]);
    assert!(!p_none.status.success());
    let j_none = assert_single_json_object(&p_none.stdout);
    assert_eq!(json::extract_bool_field(&j_none, "found"), Some(false));

    // 6. Option injection `-flag` rejected cleanly
    let p_flag = fx.cmd(&flow_bin, &fx.repo, &["task", "provenance", "-flag"]);
    assert!(!p_flag.status.success());

    // 7. Malformed/injection note payload MUST NOT break `--json` output!
    git::attach_provenance_note(&ctx.git_common_dir, &base_sha, r#"{"a":1},"evil":true,{}"#).unwrap();
    let p_inj = fx.cmd(&flow_bin, &fx.repo, &["task", "provenance", &base_sha, "--json"]);
    assert!(p_inj.status.success());
    let j_inj = assert_single_json_object(&p_inj.stdout);
    assert!(!j_inj.contains("\"evil\":true"), "JSON injection succeeded: {j_inj}");
    assert_eq!(
        json::extract_string_field(&j_inj, "raw").as_deref(),
        Some(r#"{"a":1},"evil":true,{}"#)
    );
}

#[test]
fn run_workflow_dry_run_slicing_and_error_validation() {
    let fx = TestRepo::new("wf-dry");
    let flow_bin = bin_path();

    let wf_path = fx.root.join("pipeline.toml");
    fs::write(
        &wf_path,
        r#"
name = "ci-diamond"
parallel = 2

[vars]
env = "test"

[[step]]
id = "plan"
cmd = "echo plan {{vars.env}}"

[[step]]
id = "lint"
depends_on = ["plan"]
cmd = "echo lint"

[[step]]
id = "test"
depends_on = ["plan"]
cmd = "echo test"

[[step]]
id = "deploy"
depends_on = ["lint", "test"]
cmd = "echo deploy"
"#,
    )
    .unwrap();

    // 1. Full dry-run validates DAG & prints single-line RFC 8259 JSON plan.
    let out = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "--workflow",
            &wf_path.display().to_string(),
            "--dry-run",
            "--json",
        ],
    );
    assert!(
        out.status.success(),
        "workflow dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let j = assert_single_json_object(&out.stdout);
    assert_eq!(json::extract_bool_field(&j, "dry_run"), Some(true));
    assert_eq!(json::extract_string_field(&j, "workflow").as_deref(), Some("ci-diamond"));
    assert_eq!(json::extract_u64_field(&j, "steps_count"), Some(4));
    assert!(j.contains(r#"["lint","test"]"#), "expected parallel wave: {j}");

    // 2. --through lint slices to [plan, lint].
    let out_through = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "run",
            "--workflow",
            &wf_path.display().to_string(),
            "--through",
            "lint",
            "--dry-run",
            "--json",
        ],
    );
    assert!(out_through.status.success());
    let j_through = assert_single_json_object(&out_through.stdout);
    assert_eq!(json::extract_u64_field(&j_through, "steps_count"), Some(2));
    assert!(!j_through.contains("\"deploy\""), "should exclude deploy: {j_through}");

    // 3. --from test slices to [test, deploy].
    let out_from = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "--workflow",
            &wf_path.display().to_string(),
            "--from",
            "test",
            "--dry-run",
            "--json",
        ],
    );
    assert!(out_from.status.success());
    let j_from = assert_single_json_object(&out_from.stdout);
    assert_eq!(json::extract_u64_field(&j_from, "steps_count"), Some(2));
    assert!(!j_from.contains("\"plan\""), "should exclude plan: {j_from}");

    // 4. Cyclic workflow rejected cleanly.
    let cyclic = fx.root.join("cyclic.toml");
    fs::write(
        &cyclic,
        "[[step]]\nid = \"a\"\ndepends_on = [\"b\"]\ncmd = \"true\"\n[[step]]\nid = \"b\"\ndepends_on = [\"a\"]\ncmd = \"true\"\n",
    )
    .unwrap();
    let out_cyc = fx.cmd(
        &flow_bin,
        &fx.repo,
        &["task", "run", "--workflow", &cyclic.display().to_string(), "--dry-run"],
    );
    assert!(!out_cyc.status.success());
    let err = String::from_utf8_lossy(&out_cyc.stderr);
    assert!(err.contains("cycle"), "expected cycle error, got: {err}");
}

#[cfg(unix)]
#[test]
fn run_single_task_loop_retries_checks_and_timeout() {
    let fx = TestRepo::new("single-loop");
    let flow_bin = bin_path();

    // Configure a Merkle check in .yylo/flow.toml that requires `ok.txt` to contain "GOOD".
    let cfg_path = fx.repo.join(".yylo").join("flow.toml");
    let mut cfg_src = fs::read_to_string(&cfg_path).unwrap();
    cfg_src.push_str(
        "\n[[check]]\nid = \"verify-good\"\ncwd = \".\"\nargv = [\"sh\", \"-c\", \"grep -qx GOOD ok.txt\"]\ninput_paths = [\"ok.txt\"]\ntimeout_secs = 30\n",
    );
    fs::write(&cfg_path, cfg_src).unwrap();
    run_git(&fx.repo, &["add", ".yylo/flow.toml"]);
    run_git(&fx.repo, &["commit", "-m", "add check"]);
    run_git(&fx.repo, &["branch", "-f", "target", "main"]);

    // Turn 1 exits 1 (retry), Turn 2 commits BAD (check fails -> YYLO_LAST_ERROR set),
    // Turn 3 commits GOOD (check passes -> ready ref published & landed!).
    let script = r#"
if [ "$YYLO_TURN" = "1" ]; then
  echo "transient failure" >&2
  exit 1
elif [ "$YYLO_TURN" = "2" ]; then
  echo "BAD" > ok.txt
  git add ok.txt
  git commit -q -m "attempt 2 bad"
  exit 0
else
  test -n "$YYLO_LAST_ERROR"
  echo "GOOD" > ok.txt
  git add ok.txt
  git commit -q -m "attempt 3 good"
  exit 0
fi
"#;
    let out = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "T-LOOP",
            "--max-turns",
            "4",
            "--land",
            "--no-hydrate",
            "--json",
            "--cmd",
            script,
        ],
    );
    assert!(
        out.status.success(),
        "single-task loop failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let j = assert_single_json_object(&out.stdout);
    assert_eq!(json::extract_bool_field(&j, "ok"), Some(true));
    assert_eq!(json::extract_u64_field(&j, "turns"), Some(3));
    assert_eq!(json::extract_u64_field(&j, "landed"), Some(1));
    let receipt_path = json::extract_string_field(&j, "receipt_path").unwrap();
    let receipt_raw = fs::read_to_string(&receipt_path).unwrap();
    assert!(json::is_valid_json_object(&receipt_raw));

    // Verify `ok.txt` landed on refs/heads/target.
    let landed_content = run_git(&fx.repo, &["show", "refs/heads/target:ok.txt"]);
    assert_eq!(landed_content, "GOOD");

    // Timeout enforcement: sleeping child killed cleanly at ~1s with exit_code 124.
    let t0 = Instant::now();
    let out_to = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "T-TIMEOUT",
            "--max-turns",
            "1",
            "--timeout",
            "1",
            "--no-hydrate",
            "--json",
            "--cmd",
            "sleep 15",
        ],
    );
    let elapsed = t0.elapsed();
    assert!(!out_to.status.success(), "timed-out run must exit non-zero");
    assert!(
        elapsed < Duration::from_secs(12),
        "timeout took too long: {elapsed:?}"
    );
    let j_to = assert_single_json_object(&out_to.stdout);
    assert_eq!(json::extract_bool_field(&j_to, "ok"), Some(false));
    assert_eq!(json::extract_i64_field(&j_to, "exit_code"), Some(124));
    let err = json::extract_string_field(&j_to, "error").unwrap_or_default();
    assert!(err.contains("timed out"), "expected timeout error, got: {err}");
}

#[cfg(unix)]
#[test]
fn run_parallel_tasks_isolated_worktrees_and_auto_land_with_provenance() {
    let fx = TestRepo::new("par-land");
    let flow_bin = bin_path();

    let cmd_str = r#"
echo "content for $YYLO_TASK_ID" > "${YYLO_TASK_ID}.txt"
git add "${YYLO_TASK_ID}.txt"
git commit -q -m "complete ${YYLO_TASK_ID}"
"#;

    let out = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "--tasks",
            "A,B,C",
            "--parallel",
            "3",
            "--land",
            "--no-hydrate",
            "--skip-checks",
            "--json",
            "--cmd",
            cmd_str,
        ],
    );
    assert!(
        out.status.success(),
        "parallel run --land failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let j = assert_single_json_object(&out.stdout);
    assert_eq!(json::extract_bool_field(&j, "ok"), Some(true));
    assert_eq!(json::extract_u64_field(&j, "total"), Some(3));
    assert_eq!(json::extract_u64_field(&j, "succeeded"), Some(3));
    assert_eq!(json::extract_u64_field(&j, "landed"), Some(3));

    // All 3 files must exist on refs/heads/target with immutable provenance notes!
    for id in ["A", "B", "C"] {
        let content = run_git(&fx.repo, &["show", &format!("refs/heads/target:{id}.txt")]);
        assert_eq!(content, format!("content for {id}"));

        let prov = fx.cmd(&flow_bin, &fx.repo, &["task", "provenance", id, "--json"]);
        assert!(
            prov.status.success(),
            "missing provenance note for {id}: {}",
            String::from_utf8_lossy(&prov.stderr)
        );
        let pj = assert_single_json_object(&prov.stdout);
        assert_eq!(json::extract_bool_field(&pj, "found"), Some(true));
    }
}

#[cfg(unix)]
#[test]
fn run_workflow_parallel_fan_out_and_fan_in_timing_proof() {
    let fx = TestRepo::new("wf-dag");
    let flow_bin = bin_path();

    let sync_dir = fx.root.join("barrier");
    fs::create_dir_all(&sync_dir).unwrap();
    let final_out = fx.root.join("final.txt");
    let wf_path = fx.root.join("dag.toml");

    // B and C synchronize via a file barrier: B writes b.go and waits for c.go,
    // C writes c.go and waits for b.go. This is IMPOSSIBLE sequentially and proves
    // true concurrent DAG fan-out; D then fans in and receives both outputs.
    let toml = format!(
        r#"
name = "fan-out-in"
parallel = 2

[vars]
greeting = "hello"
sync_dir = {sync_dir}
final_out = {final_out}

[[step]]
id = "a"
cmd = "printf 'A-%s' '{{{{vars.greeting}}}}'"

[[step]]
id = "b"
depends_on = ["a"]
cmd = """
touch "{{{{vars.sync_dir}}}}/b.go"
i=0
while [ ! -f "{{{{vars.sync_dir}}}}/c.go" ] && [ "$i" -lt 80 ]; do
  sleep 0.05
  i=$((i + 1))
done
test -f "{{{{vars.sync_dir}}}}/c.go"
printf 'B(%s)' '{{{{prev.a.output}}}}'
"""

[[step]]
id = "c"
depends_on = ["a"]
cmd = """
touch "{{{{vars.sync_dir}}}}/c.go"
i=0
while [ ! -f "{{{{vars.sync_dir}}}}/b.go" ] && [ "$i" -lt 80 ]; do
  sleep 0.05
  i=$((i + 1))
done
test -f "{{{{vars.sync_dir}}}}/b.go"
printf 'C(%s)' '{{{{prev.a.output}}}}'
"""

[[step]]
id = "d"
depends_on = ["b", "c"]
cmd = "printf '%s|%s' '{{{{prev.b.output}}}}' '{{{{prev.c.output}}}}' > '{{{{vars.final_out}}}}'"
"#,
        sync_dir = json::escape(&sync_dir.display().to_string()),
        final_out = json::escape(&final_out.display().to_string()),
    );
    fs::write(&wf_path, toml).unwrap();

    let out = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "--workflow",
            &wf_path.display().to_string(),
            "--var",
            "greeting=world",
            "--json",
        ],
    );
    assert!(
        out.status.success(),
        "DAG workflow failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let j = assert_single_json_object(&out.stdout);
    assert_eq!(json::extract_bool_field(&j, "ok"), Some(true));
    assert_eq!(json::extract_u64_field(&j, "succeeded"), Some(4));

    let combined = fs::read_to_string(&final_out).unwrap();
    assert_eq!(combined, "B(A-world)|C(A-world)");
}

#[cfg(unix)]
#[test]
fn run_failure_isolation_continue_on_error_vs_fail_fast_and_drop_on_fail() {
    let fx = TestRepo::new("fail-iso");
    let flow_bin = bin_path();

    let marker = fx.root.join("ok_branch_ran");
    let wf_path = fx.root.join("fail-dag.toml");
    let toml = format!(
        r#"
name = "isolation"
parallel = 2

[[step]]
id = "bad"
cmd = "exit 7"

[[step]]
id = "bad_child"
depends_on = ["bad"]
cmd = "echo should-not-run"

[[step]]
id = "ok_branch"
cmd = {ok_cmd}
"#,
        ok_cmd = json::escape(&format!("sleep 0.15 && touch '{}'", marker.display())),
    );
    fs::write(&wf_path, toml).unwrap();

    // 1. With --continue-on-error: ok_branch succeeds, bad fails, bad_child skipped.
    let out_cont = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "--workflow",
            &wf_path.display().to_string(),
            "--continue-on-error",
            "--json",
        ],
    );
    assert!(!out_cont.status.success());
    let jc = assert_single_json_object(&out_cont.stdout);
    assert_eq!(json::extract_u64_field(&jc, "succeeded"), Some(1));
    assert_eq!(json::extract_u64_field(&jc, "failed"), Some(1));
    assert_eq!(json::extract_u64_field(&jc, "skipped"), Some(1));
    assert!(marker.exists(), "ok_branch must complete under --continue-on-error");

    // 2. Without --continue-on-error (fail-fast): ok_branch cancelled before marker created.
    let _ = fs::remove_file(&marker);
    let out_ff = fx.cmd(
        &flow_bin,
        &fx.repo,
        &["task", "run", "--workflow", &wf_path.display().to_string(), "--json"],
    );
    assert!(!out_ff.status.success());
    let jf = assert_single_json_object(&out_ff.stdout);
    assert_eq!(json::extract_u64_field(&jf, "succeeded"), Some(0));
    assert!(!marker.exists(), "fail-fast should cancel in-flight sibling");

    // 3. Default failed task keeps worktree intact; --drop-on-fail cleans it up.
    let out_keep = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "T-KEEP",
            "--max-turns",
            "1",
            "--no-hydrate",
            "--json",
            "--cmd",
            "exit 1",
        ],
    );
    assert!(!out_keep.status.success());
    let j_keep = assert_single_json_object(&out_keep.stdout);
    let keep_wt = PathBuf::from(json::extract_string_field(&j_keep, "worktree").unwrap());
    assert!(keep_wt.exists(), "failed worktree must remain intact by default");

    let out_drop = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "T-DROP",
            "--max-turns",
            "1",
            "--no-hydrate",
            "--drop-on-fail",
            "--json",
            "--cmd",
            "exit 1",
        ],
    );
    assert!(!out_drop.status.success());
    let j_drop = assert_single_json_object(&out_drop.stdout);
    let drop_wt = PathBuf::from(json::extract_string_field(&j_drop, "worktree").unwrap());
    assert!(!drop_wt.exists(), "--drop-on-fail must remove failed worktree");
}

#[cfg(unix)]
#[test]
fn run_tag_discovery_with_mock_yl_in_path() {
    use std::os::unix::fs::PermissionsExt;

    let fx = TestRepo::new("tag-yl");
    let flow_bin = bin_path();

    let mock_bin_dir = fx.root.join("mock-bin");
    fs::create_dir_all(&mock_bin_dir).unwrap();
    let mark_log = fx.root.join("yl-marks.log");
    let mock_yl = mock_bin_dir.join("yl");
    fs::write(
        &mock_yl,
        format!(
            r#"#!/bin/sh
if [ "$1" = "ready" ]; then
  printf '{{"count":2,"records":[{{"id":"L-1","status":"todo","title":"First task"}},{{"id":"L-2","status":"todo","title":"Second task"}}]}}'
  exit 0
elif [ "$1" = "mark" ]; then
  echo "$@" >> "{}"
  exit 0
elif [ "$1" = "get" ]; then
  exit 1
fi
exit 0
"#,
            mark_log.display()
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&mock_yl).unwrap().permissions();
    perms.set_mode(0o700);
    fs::set_permissions(&mock_yl, perms).unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{}:{orig_path}", mock_bin_dir.display());
    let commit_cmd = r#"
echo "done $YYLO_TASK_ID" > "${YYLO_TASK_ID}.md"
git add "${YYLO_TASK_ID}.md"
git commit -q -m "finish $YYLO_TASK_ID"
"#;

    let out = Command::new(&flow_bin)
        .current_dir(&fx.repo)
        .args([
            "task",
            "run",
            "--tag",
            "sprint1",
            "--parallel",
            "2",
            "--land",
            "--no-hydrate",
            "--skip-checks",
            "--json",
            "--cmd",
            commit_cmd,
        ])
        .env("PATH", new_path)
        .env_remove("YYLO_LEDGER_BIN")
        .env("YYLO_STATE_DIR", &fx.state_dir)
        .env("GIT_AUTHOR_NAME", "Integration Tester")
        .env("GIT_AUTHOR_EMAIL", "it@example.com")
        .env("GIT_COMMITTER_NAME", "Integration Tester")
        .env("GIT_COMMITTER_EMAIL", "it@example.com")
        .output()
        .expect("spawn yylo-flow");

    assert!(
        out.status.success(),
        "tag run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let j = assert_single_json_object(&out.stdout);
    assert_eq!(json::extract_bool_field(&j, "ok"), Some(true));
    assert_eq!(json::extract_u64_field(&j, "succeeded"), Some(2));
    assert_eq!(json::extract_u64_field(&j, "landed"), Some(2));

    let marks = fs::read_to_string(&mark_log).unwrap();
    assert!(marks.contains("mark L-1 in_progress"), "marks:\n{marks}");
    assert!(marks.contains("mark L-2 in_progress"), "marks:\n{marks}");
    assert!(marks.contains("mark L-1 done --commit"), "marks:\n{marks}");
    assert!(marks.contains("mark L-2 done --commit"), "marks:\n{marks}");
}

#[cfg(unix)]
#[test]
fn run_adversarial_dirty_check_gate_noisy_output_grandchild_reap_and_parallel_8() {
    use std::os::unix::fs::PermissionsExt;

    let fx = TestRepo::new("adv-runner");
    let flow_bin = bin_path();

    // Seed a passing `ok.txt = GOOD` commit and Merkle check so stale base HEAD would pass!
    let cfg_path = fx.repo.join(".yylo").join("flow.toml");
    let mut cfg_src = fs::read_to_string(&cfg_path).unwrap();
    cfg_src.push_str(
        "\n[[check]]\nid = \"verify-good\"\ncwd = \".\"\nargv = [\"sh\", \"-c\", \"grep -qx GOOD ok.txt\"]\ninput_paths = [\"ok.txt\"]\ntimeout_secs = 30\n",
    );
    fs::write(&cfg_path, cfg_src).unwrap();
    fs::write(fx.repo.join("ok.txt"), "GOOD\n").unwrap();
    run_git(&fx.repo, &["add", ".yylo/flow.toml", "ok.txt"]);
    run_git(&fx.repo, &["commit", "-m", "add passing check baseline"]);
    run_git(&fx.repo, &["branch", "-f", "target", "main"]);

    // 1. Dirty worktree + `check = true` + `task = "..."` MUST FAIL (never falsely pass on stale HEAD!).
    let dirty_wf = fx.root.join("dirty-check.toml");
    fs::write(
        &dirty_wf,
        r#"
name = "dirty-check-gate"

[[step]]
id = "mutate_uncommitted"
task = "T-DIRTY-WF"
check = true
cmd = "echo BAD > ok.txt"
"#,
    )
    .unwrap();
    let out_dirty = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "--workflow",
            &dirty_wf.display().to_string(),
            "--no-hydrate",
            "--json",
        ],
    );
    assert!(
        !out_dirty.status.success(),
        "dirty worktree with check=true must fail!\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_dirty.stdout),
        String::from_utf8_lossy(&out_dirty.stderr)
    );
    let j_dirty = assert_single_json_object(&out_dirty.stdout);
    assert_eq!(json::extract_bool_field(&j_dirty, "ok"), Some(false));
    let dirty_err = json::extract_string_field(&j_dirty, "error").unwrap_or_default();
    assert!(
        dirty_err.contains("uncommitted"),
        "expected uncommitted changes refusal, got: {dirty_err}"
    );

    // 2. Stale ready ref + dirty worktree on `--land` MUST FAIL (never land stale ready ref!).
    let out_seed = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "T-STALE",
            "--max-turns",
            "1",
            "--no-hydrate",
            "--skip-checks",
            "--json",
            "--cmd",
            "echo v1 > stale.txt && git add stale.txt && git commit -q -m v1",
        ],
    );
    assert!(out_seed.status.success());
    let out_stale_dirty = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "T-STALE",
            "--max-turns",
            "1",
            "--land",
            "--no-hydrate",
            "--skip-checks",
            "--json",
            "--cmd",
            "echo uncommitted > stale.txt",
        ],
    );
    assert!(
        !out_stale_dirty.status.success(),
        "dirty final turn with --land must NOT land stale ready ref"
    );
    let j_stale = assert_single_json_object(&out_stale_dirty.stdout);
    assert_eq!(json::extract_u64_field(&j_stale, "landed"), Some(0));

    // 3. Noisy stdout flood (~2 MiB) bounded tail capture without OOM; log contains tail sentinel.
    let noisy_wf = fx.root.join("noisy.toml");
    fs::write(
        &noisy_wf,
        r#"
name = "noisy-tail"

[[step]]
id = "flood"
cmd = "yes 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef | head -n 35000; echo FINAL_TAIL_SENTINEL"
"#,
    )
    .unwrap();
    let out_noisy = fx.cmd(
        &flow_bin,
        &fx.repo,
        &["task", "run", "--workflow", &noisy_wf.display().to_string(), "--json"],
    );
    assert!(
        out_noisy.status.success(),
        "noisy flood step failed: {}",
        String::from_utf8_lossy(&out_noisy.stderr)
    );
    let j_noisy = assert_single_json_object(&out_noisy.stdout);
    let noisy_log = json::extract_string_field(&j_noisy, "log_path").unwrap();
    let log_meta = fs::metadata(&noisy_log).unwrap();
    assert!(
        log_meta.len() <= 270 * 1024,
        "step log must be bounded to ~256 KiB, got {} bytes",
        log_meta.len()
    );
    let log_text = fs::read_to_string(&noisy_log).unwrap();
    assert!(log_text.contains("stdout truncated"));
    assert!(log_text.contains("FINAL_TAIL_SENTINEL"));

    // 4. Grandchild reaping on timeout + non-hanging pipe collection on leaked background child.
    let gpid_file = fx.root.join("grandchild.pid");
    let timeout_cmd = format!(
        "sleep 30 & echo $! > '{}' ; wait",
        gpid_file.display()
    );
    let t_to = Instant::now();
    let out_gto = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "T-GRANDCHILD-TO",
            "--max-turns",
            "1",
            "--timeout",
            "1",
            "--no-hydrate",
            "--skip-checks",
            "--json",
            "--cmd",
            &timeout_cmd,
        ],
    );
    assert!(!out_gto.status.success());
    assert!(
        t_to.elapsed() < Duration::from_secs(12),
        "grandchild timeout took too long: {:?}",
        t_to.elapsed()
    );
    if let Ok(raw_pid) = fs::read_to_string(&gpid_file) {
        if let Ok(gpid) = raw_pid.trim().parse::<i32>() {
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            let mut dead = false;
            for _ in 0..30 {
                // SAFETY: `kill(pid, 0)` probes liveness without sending a signal.
                if unsafe { kill(gpid, 0) } != 0 {
                    dead = true;
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            assert!(dead, "timed-out grandchild PID {gpid} must be reaped!");
        }
    }

    // Background child inheriting stdout/stderr while parent exits 0 must NOT hang 15s.
    let leaked_wf = fx.root.join("leaked-pipe.toml");
    let leaked_pid = fx.root.join("leaked.pid");
    fs::write(
        &leaked_wf,
        format!(
            "name = \"leaked\"\n[[step]]\nid = \"bg\"\ncmd = \"echo quick-ok; (sleep 15 & echo $! > '{}')\"\n",
            leaked_pid.display()
        ),
    )
    .unwrap();
    let t_leak = Instant::now();
    let out_leak = fx.cmd(
        &flow_bin,
        &fx.repo,
        &["task", "run", "--workflow", &leaked_wf.display().to_string(), "--json"],
    );
    let leak_elapsed = t_leak.elapsed();
    if let Ok(raw_pid) = fs::read_to_string(&leaked_pid) {
        if let Ok(pid) = raw_pid.trim().parse::<i32>() {
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            unsafe {
                let _ = kill(pid, 9);
            }
        }
    }
    assert!(
        out_leak.status.success(),
        "leaked-pipe step failed: {}",
        String::from_utf8_lossy(&out_leak.stderr)
    );
    assert!(
        leak_elapsed < Duration::from_secs(5),
        "leaked pipe FD hung instead of returning after grace period: {leak_elapsed:?}"
    );

    // 5. High parallelism (`--parallel 8`) across 8 tasks with `--land` (worktree + CAS stress!).
    let par8_cmd = r#"
echo "p8 $YYLO_TASK_ID" > "${YYLO_TASK_ID}.txt"
git add "${YYLO_TASK_ID}.txt"
git commit -q -m "p8 ${YYLO_TASK_ID}"
"#;
    let out_p8 = fx.cmd(
        &flow_bin,
        &fx.repo,
        &[
            "task",
            "run",
            "--tasks",
            "P1,P2,P3,P4,P5,P6,P7,P8",
            "--parallel",
            "8",
            "--land",
            "--no-hydrate",
            "--skip-checks",
            "--json",
            "--cmd",
            par8_cmd,
        ],
    );
    assert!(
        out_p8.status.success(),
        "8-way parallel run --land failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_p8.stdout),
        String::from_utf8_lossy(&out_p8.stderr)
    );
    let j_p8 = assert_single_json_object(&out_p8.stdout);
    assert_eq!(json::extract_u64_field(&j_p8, "succeeded"), Some(8));
    assert_eq!(json::extract_u64_field(&j_p8, "landed"), Some(8));
    for i in 1..=8 {
        let id = format!("P{i}");
        let content = run_git(&fx.repo, &["show", &format!("refs/heads/target:{id}.txt")]);
        assert_eq!(content, format!("p8 {id}"));
    }

    // 6. `--tag` double-claim skip (holding `run-L-LOCKED.lock`) + SIGTERM status rollback to `todo`.
    let ctx = git::discover_repo(&fx.repo).unwrap();
    let locks_dir = ctx.flow_dir.join("locks");
    lock::create_private_dir_all(&locks_dir).unwrap();
    let _held_claim = lock::try_acquire_lock(&locks_dir.join("run-L-LOCKED.lock"))
        .unwrap()
        .expect("lock L-LOCKED");

    let mock_bin_dir = fx.root.join("mock-yl-bin");
    fs::create_dir_all(&mock_bin_dir).unwrap();
    let mark_log = fx.root.join("tag-marks.log");
    let mock_yl = mock_bin_dir.join("yl");
    fs::write(
        &mock_yl,
        format!(
            r#"#!/bin/sh
if [ "$1" = "ready" ]; then
  printf '{{"count":2,"records":[{{"id":"L-LOCKED","status":"todo","title":"Locked"}},{{"id":"L-FREE","status":"todo","title":"Free"}}]}}'
  exit 0
elif [ "$1" = "mark" ]; then
  echo "$@" >> "{}"
  exit 0
fi
exit 1
"#,
            mark_log.display()
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&mock_yl).unwrap().permissions();
    perms.set_mode(0o700);
    fs::set_permissions(&mock_yl, perms).unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{}:{orig_path}", mock_bin_dir.display());
    let out_claim = Command::new(&flow_bin)
        .current_dir(&fx.repo)
        .args([
            "task",
            "run",
            "--tag",
            "batch",
            "--parallel",
            "2",
            "--no-hydrate",
            "--skip-checks",
            "--json",
            "--cmd",
            "echo free > free.txt && git add free.txt && git commit -q -m free",
        ])
        .env("PATH", &new_path)
        .env_remove("YYLO_LEDGER_BIN")
        .env("YYLO_STATE_DIR", &fx.state_dir)
        .env("GIT_AUTHOR_NAME", "Integration Tester")
        .env("GIT_AUTHOR_EMAIL", "it@example.com")
        .env("GIT_COMMITTER_NAME", "Integration Tester")
        .env("GIT_COMMITTER_EMAIL", "it@example.com")
        .output()
        .expect("spawn tag claim test");
    assert!(
        out_claim.status.success(),
        "tag run with 1 locked + 1 free should succeed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_claim.stdout),
        String::from_utf8_lossy(&out_claim.stderr)
    );
    let j_claim = assert_single_json_object(&out_claim.stdout);
    assert_eq!(json::extract_u64_field(&j_claim, "succeeded"), Some(1));
    assert_eq!(json::extract_u64_field(&j_claim, "skipped"), Some(1));
    let marks = fs::read_to_string(&mark_log).unwrap();
    assert!(
        !marks.contains("L-LOCKED"),
        "already-claimed L-LOCKED must NOT have its ledger status mutated:\n{marks}"
    );
    assert!(marks.contains("mark L-FREE in_progress"));
    assert!(marks.contains("mark L-FREE done"));
    drop(_held_claim);

    // SIGTERM on running `--tag` task rolls back Ledger status from `in_progress` back to `todo`!
    let _ = fs::remove_file(&mark_log);
    let ready_marker = fx.root.join("sigterm-ready");
    let mut sig_child = Command::new(&flow_bin)
        .current_dir(&fx.repo)
        .args([
            "task",
            "run",
            "--tag",
            "batch",
            "--limit",
            "1",
            "--parallel",
            "1",
            "--no-hydrate",
            "--skip-checks",
            "--json",
            "--cmd",
            &format!("touch '{}' && sleep 30", ready_marker.display()),
        ])
        .env("PATH", &new_path)
        .env_remove("YYLO_LEDGER_BIN")
        .env("YYLO_STATE_DIR", &fx.state_dir)
        .env("GIT_AUTHOR_NAME", "Integration Tester")
        .env("GIT_AUTHOR_EMAIL", "it@example.com")
        .env("GIT_COMMITTER_NAME", "Integration Tester")
        .env("GIT_COMMITTER_EMAIL", "it@example.com")
        .spawn()
        .expect("spawn sigterm test");

    let wait_t = Instant::now();
    while !ready_marker.exists() && wait_t.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(ready_marker.exists(), "child task never started");
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        unsafe {
            let _ = kill(sig_child.id() as i32, 15);
        }
    }
    let sig_status = sig_child.wait().expect("wait sigterm child");
    assert!(!sig_status.success(), "cancelled run must exit non-zero");
    let sig_marks = fs::read_to_string(&mark_log).unwrap_or_default();
    assert!(
        sig_marks.contains("mark L-LOCKED in_progress"),
        "expected in_progress mark:\n{sig_marks}"
    );
    assert!(
        sig_marks.contains("mark L-LOCKED todo"),
        "SIGTERM cancellation must roll back ledger status to todo instead of stale in_progress/blocked:\n{sig_marks}"
    );
    assert!(
        !sig_marks.contains("mark L-LOCKED blocked"),
        "SIGTERM cancellation must NOT mark task blocked:\n{sig_marks}"
    );
}
