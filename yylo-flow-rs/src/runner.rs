//! Native zero-dependency task loop, parallel worktree worker pool, and DAG workflow runner.
//!
//! Replaces legacy v2 shell runners (`run_until_completion.sh`, `parallel_runner.sh`, and
//! `workflow_runner.sh` — 9,852 LOC combined) with a sub-millisecond in-process Rust engine
//! using `std::thread` + `Condvar` (zero polling sleeps, zero external crates).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::cli::{
    append_sparse_paths, finish_task_in_process, parse_format_flag, short_sha,
    start_task_in_process, FinishOutcome,
};
use crate::config;
use crate::git;
use crate::json;
use crate::ledger::{self, LedgerTaskSummary};
use crate::lock;
use crate::merge;
use crate::receipt;
use crate::types::{FlowConfig, FlowSurface, MergeOutcomeKind, RepoContext};
use crate::workflow::{self, ExecutionPlan, StepSpec};

const DEFAULT_MAX_TURNS: u32 = 5;
const MAX_CAPTURED_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_WORKFLOW_FILE_BYTES: u64 = 4 * 1024 * 1024;
const PIPE_DRAIN_IDLE_GRACE: Duration = Duration::from_millis(500);
const PIPE_DRAIN_MAX_WAIT: Duration = Duration::from_millis(2000);
static RUN_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
const SIGINT: i32 = 2;
#[cfg(unix)]
const SIGTERM: i32 = 15;
#[cfg(unix)]
const SIGKILL: i32 = 9;
#[cfg(unix)]
const SIG_ERR: usize = usize::MAX;

#[cfg(unix)]
extern "C" {
    fn setpgid(pid: i32, pgid: i32) -> i32;
    fn getpgrp() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
}

#[cfg(unix)]
static GLOBAL_SIGNAL_CANCELLED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
struct SignalGuardState {
    depth: usize,
    prev_int: usize,
    prev_term: usize,
}

#[cfg(unix)]
static SIGNAL_GUARD_STATE: Mutex<SignalGuardState> = Mutex::new(SignalGuardState {
    depth: 0,
    prev_int: SIG_ERR,
    prev_term: SIG_ERR,
});

#[cfg(unix)]
extern "C" fn handle_termination_signal(_sig: i32) {
    GLOBAL_SIGNAL_CANCELLED.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn own_pgid() -> i32 {
    // SAFETY: `getpgrp(2)` is always safe and has no failure mode.
    unsafe { getpgrp() }
}

struct SignalGuard {
    #[cfg(unix)]
    active: bool,
}

impl SignalGuard {
    fn install() -> Self {
        #[cfg(unix)]
        {
            let mut st = SIGNAL_GUARD_STATE
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if st.depth == 0 {
                GLOBAL_SIGNAL_CANCELLED.store(false, Ordering::SeqCst);
                let handler = handle_termination_signal as *const () as usize;
                // SAFETY: Installing a pure async-signal-safe atomic-store signal handler.
                unsafe {
                    st.prev_int = signal(SIGINT, handler);
                    st.prev_term = signal(SIGTERM, handler);
                }
            }
            st.depth += 1;
            Self { active: true }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            if self.active {
                self.active = false;
                let mut st = SIGNAL_GUARD_STATE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if st.depth > 0 {
                    st.depth -= 1;
                    if st.depth == 0 {
                        // SAFETY: Restoring previously installed signal handlers.
                        unsafe {
                            if st.prev_int != SIG_ERR {
                                let _ = signal(SIGINT, st.prev_int);
                            }
                            if st.prev_term != SIG_ERR {
                                let _ = signal(SIGTERM, st.prev_term);
                            }
                        }
                        st.prev_int = SIG_ERR;
                        st.prev_term = SIG_ERR;
                        GLOBAL_SIGNAL_CANCELLED.store(false, Ordering::SeqCst);
                    }
                }
            }
        }
    }
}

/// Coordinates graceful cancellation across worker threads and active child process groups.
struct CancelController {
    cancelled: AtomicBool,
    #[cfg(unix)]
    active_pgids: Mutex<Vec<i32>>,
}

impl CancelController {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(false),
            #[cfg(unix)]
            active_pgids: Mutex::new(Vec::new()),
        })
    }

    fn is_cancelled(&self) -> bool {
        if self.cancelled.load(Ordering::SeqCst) {
            return true;
        }
        #[cfg(unix)]
        {
            if GLOBAL_SIGNAL_CANCELLED.load(Ordering::SeqCst) {
                self.trigger();
                return true;
            }
        }
        false
    }

    fn trigger(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        #[cfg(unix)]
        {
            let self_pgid = own_pgid();
            let pgids = self
                .active_pgids
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for &pgid in pgids.iter() {
                if pgid > 1 && pgid != self_pgid {
                    // SAFETY: `-pgid` targets the child's own process group (`setpgid(0, 0)`).
                    unsafe {
                        let _ = kill(-pgid, SIGKILL);
                        let _ = kill(pgid, SIGKILL);
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    fn register_pgid(&self, pgid: i32) {
        let self_pgid = own_pgid();
        if pgid <= 1 || pgid == self_pgid {
            return;
        }
        let mut pgids = self
            .active_pgids
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        pgids.push(pgid);
        if self.cancelled.load(Ordering::SeqCst) || GLOBAL_SIGNAL_CANCELLED.load(Ordering::SeqCst) {
            self.cancelled.store(true, Ordering::SeqCst);
            // SAFETY: `-pgid` targets the child's own process group while unreaped.
            unsafe {
                let _ = kill(-pgid, SIGKILL);
                let _ = kill(pgid, SIGKILL);
            }
        }
    }

    #[cfg(unix)]
    fn unregister_pgid(&self, pgid: i32) {
        let mut pgids = self
            .active_pgids
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = pgids.iter().position(|&p| p == pgid) {
            pgids.swap_remove(pos);
        }
    }

    /// Kill `pgid` ONLY if it is still registered (unreaped), preventing PID-reuse kills.
    #[cfg(unix)]
    fn kill_registered_pgid(&self, pgid: i32) {
        let self_pgid = own_pgid();
        if pgid <= 1 || pgid == self_pgid {
            return;
        }
        let pgids = self
            .active_pgids
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pgids.contains(&pgid) {
            // SAFETY: `pgid` is still active/unreaped and belongs to its own process group.
            unsafe {
                let _ = kill(-pgid, SIGKILL);
                let _ = kill(pgid, SIGKILL);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub task_id: Option<String>,
    pub tasks: Vec<String>,
    pub tag: Option<String>,
    pub limit: Option<usize>,
    pub workflow: Option<PathBuf>,
    pub vars: BTreeMap<String, String>,
    pub from_step: Option<String>,
    pub through_step: Option<String>,
    pub parallel: Option<usize>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub cmd: Option<String>,
    pub max_turns: Option<u32>,
    pub timeout_secs: Option<u64>,
    pub base_ref: Option<String>,
    pub sparse_paths: Vec<String>,
    pub auto_finish: bool,
    pub auto_land: bool,
    pub clean_on_land: bool,
    pub drop_on_fail: bool,
    pub skip_checks: bool,
    pub no_hydrate: bool,
    pub dry_run: bool,
    pub continue_on_error: bool,
    pub json_mode: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            task_id: None,
            tasks: Vec::new(),
            tag: None,
            limit: None,
            workflow: None,
            vars: BTreeMap::new(),
            from_step: None,
            through_step: None,
            parallel: None,
            harness: None,
            model: None,
            prompt: None,
            cmd: None,
            max_turns: None,
            timeout_secs: None,
            base_ref: None,
            sparse_paths: Vec::new(),
            auto_finish: true,
            auto_land: false,
            clean_on_land: false,
            drop_on_fail: false,
            skip_checks: false,
            no_hydrate: false,
            dry_run: false,
            continue_on_error: false,
            json_mode: false,
        }
    }
}

#[derive(Debug, Clone)]
struct RunItemResult {
    id: String,
    status: &'static str, // "succeeded" | "failed" | "skipped"
    turns: u32,
    exit_code: i32,
    duration_ms: u64,
    worktree: Option<String>,
    branch: Option<String>,
    commit: Option<String>,
    land_outcome: Option<String>,
    log_path: Option<String>,
    output: String,
    error: Option<String>,
}

/// CLI entry point for `yy task run ...` / `yylo-flow run ...`.
pub fn cmd_run(
    surface: FlowSurface,
    args: &[String],
    cwd: &Path,
    initial_json: bool,
) -> Result<u8, String> {
    let opts = match parse_run_args(surface, args, initial_json)? {
        Some(opts) => opts,
        None => return Ok(0), // --help printed
    };

    if opts.workflow.is_some() {
        run_workflow_mode(&opts, cwd)
    } else if !opts.tasks.is_empty() || opts.tag.is_some() {
        run_parallel_tasks_mode(&opts, cwd)
    } else if opts.task_id.is_some() {
        run_single_task_mode(&opts, cwd)
    } else {
        Err(format!(
            "specify <TASK_ID>, --tasks <A,B,...>, --tag <TAG>, or --workflow <file.toml>; run '{} run --help'",
            surface.as_str()
        ))
    }
}

fn parse_run_args(
    surface: FlowSurface,
    args: &[String],
    initial_json: bool,
) -> Result<Option<RunOptions>, String> {
    let mut opts = RunOptions {
        json_mode: initial_json,
        ..RunOptions::default()
    };

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                print_run_help(surface);
                return Ok(None);
            }
            "--json" => opts.json_mode = true,
            "-f" | "--format" => {
                i += 1;
                let fmt = args
                    .get(i)
                    .ok_or_else(|| "missing value after --format".to_string())?;
                opts.json_mode = parse_format_flag(fmt)?;
            }
            s if s.starts_with("--format=") => {
                opts.json_mode = parse_format_flag(&s["--format=".len()..])?;
            }
            s if s.starts_with("-f=") => {
                opts.json_mode = parse_format_flag(&s["-f=".len()..])?;
            }
            "-s" | "--harness" => {
                i += 1;
                opts.harness = Some(validate_cli_token(&require_arg(args, i, a)?, a)?);
            }
            s if s.starts_with("--harness=") => {
                opts.harness = Some(validate_cli_token(&s["--harness=".len()..], "--harness")?);
            }
            "-m" | "--model" => {
                i += 1;
                opts.model = Some(validate_cli_token(&require_arg(args, i, a)?, a)?);
            }
            s if s.starts_with("--model=") => {
                opts.model = Some(validate_cli_token(&s["--model=".len()..], "--model")?);
            }
            "-p" | "--prompt" => {
                i += 1;
                opts.prompt = Some(require_arg(args, i, a)?);
            }
            s if s.starts_with("--prompt=") => {
                opts.prompt = Some(s["--prompt=".len()..].to_string());
            }
            "--cmd" => {
                i += 1;
                opts.cmd = Some(require_non_empty(&require_arg(args, i, a)?, a)?);
            }
            s if s.starts_with("--cmd=") => {
                opts.cmd = Some(require_non_empty(&s["--cmd=".len()..], "--cmd")?);
            }
            "-j" | "--parallel" => {
                i += 1;
                opts.parallel = Some(parse_positive_usize(&require_arg(args, i, a)?, a)?);
            }
            s if s.starts_with("--parallel=") => {
                opts.parallel = Some(parse_positive_usize(&s["--parallel=".len()..], "--parallel")?);
            }
            "--max-turns" => {
                i += 1;
                opts.max_turns = Some(parse_positive_u32(&require_arg(args, i, a)?, a)?);
            }
            s if s.starts_with("--max-turns=") => {
                opts.max_turns = Some(parse_positive_u32(&s["--max-turns=".len()..], "--max-turns")?);
            }
            "--timeout" | "--timeout-secs" => {
                i += 1;
                opts.timeout_secs = Some(parse_positive_u64(&require_arg(args, i, a)?, a)?);
            }
            s if s.starts_with("--timeout=") => {
                opts.timeout_secs = Some(parse_positive_u64(&s["--timeout=".len()..], "--timeout")?);
            }
            s if s.starts_with("--timeout-secs=") => {
                opts.timeout_secs = Some(parse_positive_u64(
                    &s["--timeout-secs=".len()..],
                    "--timeout-secs",
                )?);
            }
            "--tag" => {
                i += 1;
                opts.tag = Some(validate_cli_token(&require_arg(args, i, a)?, a)?);
            }
            s if s.starts_with("--tag=") => {
                opts.tag = Some(validate_cli_token(&s["--tag=".len()..], "--tag")?);
            }
            "--limit" => {
                i += 1;
                opts.limit = Some(parse_positive_usize(&require_arg(args, i, a)?, a)?);
            }
            s if s.starts_with("--limit=") => {
                opts.limit = Some(parse_positive_usize(&s["--limit=".len()..], "--limit")?);
            }
            "--tasks" => {
                i += 1;
                append_task_ids(&require_arg(args, i, a)?, &mut opts.tasks)?;
            }
            s if s.starts_with("--tasks=") => {
                append_task_ids(&s["--tasks=".len()..], &mut opts.tasks)?;
            }
            "-w" | "--workflow" => {
                i += 1;
                opts.workflow = Some(PathBuf::from(require_non_empty(
                    &require_arg(args, i, a)?,
                    a,
                )?));
            }
            s if s.starts_with("--workflow=") => {
                opts.workflow = Some(PathBuf::from(require_non_empty(
                    &s["--workflow=".len()..],
                    "--workflow",
                )?));
            }
            "--var" => {
                i += 1;
                parse_var_assignment(&require_arg(args, i, a)?, &mut opts.vars)?;
            }
            s if s.starts_with("--var=") => {
                parse_var_assignment(&s["--var=".len()..], &mut opts.vars)?;
            }
            "--from" => {
                i += 1;
                opts.from_step = Some(require_non_empty(&require_arg(args, i, a)?, a)?);
            }
            s if s.starts_with("--from=") => {
                opts.from_step = Some(require_non_empty(&s["--from=".len()..], "--from")?);
            }
            "--through" => {
                i += 1;
                opts.through_step = Some(require_non_empty(&require_arg(args, i, a)?, a)?);
            }
            s if s.starts_with("--through=") => {
                opts.through_step = Some(require_non_empty(
                    &s["--through=".len()..],
                    "--through",
                )?);
            }
            "--base" => {
                i += 1;
                opts.base_ref = Some(require_non_empty(&require_arg(args, i, a)?, a)?);
            }
            s if s.starts_with("--base=") => {
                opts.base_ref = Some(require_non_empty(&s["--base=".len()..], "--base")?);
            }
            "--paths" | "--path" => {
                i += 1;
                append_sparse_paths(&require_arg(args, i, a)?, &mut opts.sparse_paths)?;
            }
            s if s.starts_with("--paths=") => {
                append_sparse_paths(&s["--paths=".len()..], &mut opts.sparse_paths)?;
            }
            s if s.starts_with("--path=") => {
                append_sparse_paths(&s["--path=".len()..], &mut opts.sparse_paths)?;
            }
            "--land" | "--auto-land" => opts.auto_land = true,
            "--auto-finish" => opts.auto_finish = true,
            "--no-finish" => opts.auto_finish = false,
            "--clean" => opts.clean_on_land = true,
            "--drop-on-fail" => opts.drop_on_fail = true,
            "--skip-checks" => opts.skip_checks = true,
            "--no-hydrate" => opts.no_hydrate = true,
            "--dry-run" => opts.dry_run = true,
            "--continue-on-error" => opts.continue_on_error = true,
            s if s.starts_with('-') => {
                return Err(format!("unknown flag '{s}' for run"));
            }
            _ => {
                if opts.task_id.is_some() {
                    return Err(format!("unexpected extra argument '{a}' for run"));
                }
                opts.task_id = Some(lock::validate_task_id(a)?);
            }
        }
        i += 1;
    }

    // Validate mutually exclusive execution modes.
    let mode_count = usize::from(opts.workflow.is_some())
        + usize::from(opts.task_id.is_some())
        + usize::from(!opts.tasks.is_empty() || opts.tag.is_some());
    if mode_count > 1 {
        return Err(
            "choose exactly one mode: <TASK_ID>, --tasks/--tag, or --workflow <file.toml>"
                .to_string(),
        );
    }
    if !opts.tasks.is_empty() && opts.tag.is_some() {
        return Err("cannot specify both --tasks and --tag".to_string());
    }
    if opts.workflow.is_none() && (opts.from_step.is_some() || opts.through_step.is_some()) {
        return Err("--from and --through require --workflow <file.toml>".to_string());
    }

    Ok(Some(opts))
}

fn require_arg(args: &[String], idx: usize, flag: &str) -> Result<String, String> {
    args.get(idx)
        .cloned()
        .ok_or_else(|| format!("missing value after {flag}"))
}

fn require_non_empty(raw: &str, flag: &str) -> Result<String, String> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(format!("invalid empty or NUL value for {flag}"));
    }
    Ok(raw.to_string())
}

fn validate_cli_token(raw: &str, flag: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed
            .bytes()
            .any(|b| b == 0 || b < 0x20 || b == 0x7f)
    {
        return Err(format!("invalid value for {flag}: {raw:?}"));
    }
    Ok(trimmed.to_string())
}

fn parse_positive_usize(raw: &str, flag: &str) -> Result<usize, String> {
    let n = raw
        .parse::<usize>()
        .map_err(|_| format!("invalid integer for {flag}: {raw:?}"))?;
    if n == 0 {
        return Err(format!("{flag} must be >= 1"));
    }
    Ok(n)
}

fn parse_positive_u32(raw: &str, flag: &str) -> Result<u32, String> {
    let n = raw
        .parse::<u32>()
        .map_err(|_| format!("invalid integer for {flag}: {raw:?}"))?;
    if n == 0 {
        return Err(format!("{flag} must be >= 1"));
    }
    Ok(n)
}

fn parse_positive_u64(raw: &str, flag: &str) -> Result<u64, String> {
    let n = raw
        .parse::<u64>()
        .map_err(|_| format!("invalid integer for {flag}: {raw:?}"))?;
    if n == 0 {
        return Err(format!("{flag} must be >= 1"));
    }
    Ok(n)
}

fn append_task_ids(raw: &str, dest: &mut Vec<String>) -> Result<(), String> {
    let mut parsed_any = false;
    for piece in raw.split(',') {
        let trimmed = piece.trim();
        if trimmed.is_empty() {
            continue;
        }
        let valid = lock::validate_task_id(trimmed)?;
        parsed_any = true;
        if !dest.contains(&valid) {
            dest.push(valid);
        }
    }
    if !parsed_any {
        return Err("--tasks requires at least one task id".to_string());
    }
    Ok(())
}

fn parse_var_assignment(raw: &str, vars: &mut BTreeMap<String, String>) -> Result<(), String> {
    let (k, v) = raw
        .split_once('=')
        .ok_or_else(|| format!("invalid --var {raw:?}; expected KEY=VALUE"))?;
    let key = k.trim();
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(format!("invalid --var key {key:?}"));
    }
    vars.insert(key.to_string(), v.to_string());
    Ok(())
}

// ---------------------------------------------------------------------------
// Mode 1: Single-task loop (replaces run_until_completion.sh)
// ---------------------------------------------------------------------------

fn run_single_task_mode(opts: &RunOptions, cwd: &Path) -> Result<u8, String> {
    let task_id = opts.task_id.as_deref().expect("single mode has task_id");
    let ctx = git::discover_repo(cwd)?;
    let cfg = config::load_config(&ctx)?;

    if opts.dry_run {
        return emit_tasks_dry_run("single", &[task_id.to_string()], 1, &cfg, opts);
    }

    let _sig = SignalGuard::install();
    let cancel = CancelController::new();
    let run_id = allocate_run_id();
    let started = Instant::now();
    let started_at = json::format_utc_iso(json::unix_now_secs());
    let runs_dir = ctx.flow_dir.join("runs");
    let run_log_dir = runs_dir.join(&run_id);
    lock::create_private_dir_all(&run_log_dir)?;

    let land_lock = Arc::new(Mutex::new(()));
    let ledger_info = ledger::get_task_info(&ctx, task_id);
    let item = execute_single_task(
        &ctx,
        &cfg,
        task_id,
        ledger_info.as_ref(),
        opts,
        &run_id,
        &run_log_dir,
        &cancel,
        &land_lock,
        (1, 1),
        false,
    );

    let duration_ms = started.elapsed().as_millis() as u64;
    let ok = item.status == "succeeded";
    let receipt_path = runs_dir.join(format!("{run_id}.json"));
    let report = format_run_report_json(
        &run_id,
        "single",
        ok,
        &started_at,
        duration_ms,
        1,
        Some(&cfg.target),
        &receipt_path,
        std::slice::from_ref(&item),
    );
    lock::write_atomic_private(&receipt_path, report.as_bytes())?;
    emit_run_summary("single", ok, duration_ms, &receipt_path, &[item], &report, opts.json_mode);
    Ok(if ok { 0 } else { 1 })
}

// ---------------------------------------------------------------------------
// Mode 2: Parallel task worker pool (replaces parallel_runner.sh)
// ---------------------------------------------------------------------------

fn run_parallel_tasks_mode(opts: &RunOptions, cwd: &Path) -> Result<u8, String> {
    let ctx = git::discover_repo(cwd)?;
    let cfg = config::load_config(&ctx)?;

    let from_tag_discovery = opts.tag.is_some();
    let mut task_infos: BTreeMap<String, LedgerTaskSummary> = BTreeMap::new();
    let task_ids: Vec<String> = if let Some(ref tag) = opts.tag {
        let ready = ledger::list_ready_tasks(&ctx, Some(tag), opts.limit)?;
        let mut ids = Vec::with_capacity(ready.len());
        for rec in ready {
            let valid = lock::validate_task_id(&rec.id)?;
            if !ids.contains(&valid) {
                ids.push(valid.clone());
                task_infos.insert(valid, rec);
            }
        }
        ids
    } else {
        let mut ids = opts.tasks.clone();
        if let Some(lim) = opts.limit {
            ids.truncate(lim);
        }
        ids
    };

    let parallel = opts.parallel.unwrap_or(4).max(1);
    if opts.dry_run {
        return emit_tasks_dry_run("parallel", &task_ids, parallel, &cfg, opts);
    }

    let run_id = allocate_run_id();
    let started = Instant::now();
    let started_at = json::format_utc_iso(json::unix_now_secs());
    let runs_dir = ctx.flow_dir.join("runs");
    let receipt_path = runs_dir.join(format!("{run_id}.json"));

    if task_ids.is_empty() {
        let report = format_run_report_json(
            &run_id,
            "parallel",
            true,
            &started_at,
            started.elapsed().as_millis() as u64,
            parallel,
            Some(&cfg.target),
            &receipt_path,
            &[],
        );
        lock::write_atomic_private(&receipt_path, report.as_bytes())?;
        emit_run_summary("parallel", true, 0, &receipt_path, &[], &report, opts.json_mode);
        return Ok(0);
    }

    let _sig = SignalGuard::install();
    let cancel = CancelController::new();
    let run_log_dir = runs_dir.join(&run_id);
    lock::create_private_dir_all(&run_log_dir)?;

    let total = task_ids.len();
    let worker_count = parallel.min(total).max(1);
    let queue = Arc::new(Mutex::new(
        task_ids
            .iter()
            .enumerate()
            .map(|(idx, id)| (idx + 1, id.clone()))
            .collect::<VecDeque<(usize, String)>>(),
    ));
    let results_map = Arc::new(Mutex::new(BTreeMap::<String, RunItemResult>::new()));
    let land_lock = Arc::new(Mutex::new(()));
    let task_infos = Arc::new(task_infos);

    struct ParallelTaskGuard {
        task_id: String,
        results_map: Arc<Mutex<BTreeMap<String, RunItemResult>>>,
        cancel: Arc<CancelController>,
        continue_on_error: bool,
        started: Instant,
        disarmed: bool,
    }

    impl Drop for ParallelTaskGuard {
        fn drop(&mut self) {
            if !self.disarmed {
                let mut map = self
                    .results_map
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                map.entry(self.task_id.clone()).or_insert_with(|| {
                    failed_item(&self.task_id, self.started, "worker thread panicked")
                });
                if !self.continue_on_error {
                    self.cancel.trigger();
                }
            }
        }
    }

    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let ctx = ctx.clone();
        let cfg = cfg.clone();
        let opts = opts.clone();
        let run_id = run_id.clone();
        let run_log_dir = run_log_dir.clone();
        let cancel = Arc::clone(&cancel);
        let queue = Arc::clone(&queue);
        let results_map = Arc::clone(&results_map);
        let land_lock = Arc::clone(&land_lock);
        let task_infos = Arc::clone(&task_infos);

        handles.push(thread::spawn(move || loop {
            let next = {
                let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                q.pop_front()
            };
            let Some((ordinal, task_id)) = next else {
                break;
            };
            if cancel.is_cancelled() {
                let mut map = results_map.lock().unwrap_or_else(|e| e.into_inner());
                map.insert(
                    task_id.clone(),
                    skipped_item(&task_id, "aborted due to fail-fast cancellation"),
                );
                continue;
            }
            let mut panic_guard = ParallelTaskGuard {
                task_id: task_id.clone(),
                results_map: Arc::clone(&results_map),
                cancel: Arc::clone(&cancel),
                continue_on_error: opts.continue_on_error,
                started: Instant::now(),
                disarmed: false,
            };
            let info = task_infos
                .get(&task_id)
                .cloned()
                .or_else(|| ledger::get_task_info(&ctx, &task_id));
            let res = execute_single_task(
                &ctx,
                &cfg,
                &task_id,
                info.as_ref(),
                &opts,
                &run_id,
                &run_log_dir,
                &cancel,
                &land_lock,
                (ordinal, total),
                from_tag_discovery,
            );
            let failed = res.status == "failed";
            {
                let mut map = results_map.lock().unwrap_or_else(|e| e.into_inner());
                map.insert(task_id, res);
            }
            panic_guard.disarmed = true;
            if failed && !opts.continue_on_error {
                cancel.trigger();
            }
        }));
    }

    for h in handles {
        let _ = h.join();
    }

    let map = results_map.lock().unwrap_or_else(|e| e.into_inner());
    let ordered_items: Vec<RunItemResult> = task_ids
        .iter()
        .map(|id| {
            map.get(id)
                .cloned()
                .unwrap_or_else(|| skipped_item(id, "not executed"))
        })
        .collect();
    drop(map);

    let duration_ms = started.elapsed().as_millis() as u64;
    let ok = ordered_items.iter().all(|r| r.status == "succeeded")
        || (from_tag_discovery
            && !ordered_items.is_empty()
            && ordered_items.iter().all(|r| {
                r.status == "succeeded"
                    || r.error
                        .as_deref()
                        .is_some_and(|e| e.contains("already claimed"))
            })
            && ordered_items.iter().any(|r| r.status == "succeeded"));
    let report = format_run_report_json(
        &run_id,
        "parallel",
        ok,
        &started_at,
        duration_ms,
        worker_count,
        Some(&cfg.target),
        &receipt_path,
        &ordered_items,
    );
    lock::write_atomic_private(&receipt_path, report.as_bytes())?;
    emit_run_summary(
        "parallel",
        ok,
        duration_ms,
        &receipt_path,
        &ordered_items,
        &report,
        opts.json_mode,
    );
    Ok(if ok { 0 } else { 1 })
}

/// Restores a claimed Ledger task back to its prior ready status (`todo`/`backlog`) if the
/// executing worker panics or is cancelled before completion.
struct LedgerClaimGuard<'a> {
    ctx: &'a RepoContext,
    task_id: String,
    rollback_status: Option<String>,
    armed: bool,
}

impl<'a> LedgerClaimGuard<'a> {
    fn new(ctx: &'a RepoContext, task_id: &str, ledger_info: Option<&LedgerTaskSummary>, from_tag: bool) -> Self {
        let rollback_status = match ledger_info.map(|i| i.status.to_ascii_lowercase()) {
            Some(ref s) if s == "todo" || s == "backlog" => Some(s.clone()),
            _ if from_tag => Some("todo".to_string()),
            _ => None,
        };
        Self {
            ctx,
            task_id: task_id.to_string(),
            rollback_status,
            armed: false,
        }
    }

    fn arm(&mut self) {
        self.armed = true;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn rollback_now(&mut self) {
        if self.armed {
            self.armed = false;
            if let Some(ref st) = self.rollback_status {
                let _ = ledger::mark_task_status(self.ctx, &self.task_id, st, None);
            }
        }
    }
}

impl Drop for LedgerClaimGuard<'_> {
    fn drop(&mut self) {
        self.rollback_now();
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_single_task(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    task_id: &str,
    ledger_info: Option<&LedgerTaskSummary>,
    opts: &RunOptions,
    run_id: &str,
    run_log_dir: &Path,
    cancel: &Arc<CancelController>,
    land_lock: &Arc<Mutex<()>>,
    progress: (usize, usize),
    from_tag_discovery: bool,
) -> RunItemResult {
    let started = Instant::now();
    if cancel.is_cancelled() {
        return skipped_item(task_id, "cancelled");
    }

    // Acquire a non-blocking per-task runner claim lock so two concurrent `yy task run`
    // invocations (e.g. two `--tag` workers) never double-claim or clobber the same worktree.
    let locks_dir = ctx.flow_dir.join("locks");
    let _runner_claim = match lock::create_private_dir_all(&locks_dir)
        .and_then(|()| lock::try_acquire_lock(&locks_dir.join(format!("run-{task_id}.lock"))))
    {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            if from_tag_discovery {
                return skipped_item(task_id, "already claimed by another runner");
            }
            return failed_item(
                task_id,
                started,
                &format!("task '{task_id}' is already being executed by another runner"),
            );
        }
        Err(err) => {
            return failed_item(task_id, started, &err);
        }
    };

    if !opts.json_mode {
        eprintln!("[run] [{}/{}] START {}", progress.0, progress.1, task_id);
    }

    let mut ledger_guard = LedgerClaimGuard::new(ctx, task_id, ledger_info, from_tag_discovery);

    let started_wt = match start_task_in_process(
        ctx,
        cfg,
        task_id,
        opts.base_ref.as_deref(),
        &opts.sparse_paths,
        opts.no_hydrate,
        false,
        false,
    ) {
        Ok(wt) => wt,
        Err(err) => {
            let _ = ledger::mark_task_status(ctx, task_id, "blocked", None);
            if !opts.json_mode {
                eprintln!("[run] [{}/{}] FAIL  {} ({})", progress.0, progress.1, task_id, err);
            }
            return RunItemResult {
                id: task_id.to_string(),
                status: "failed",
                turns: 0,
                exit_code: 1,
                duration_ms: started.elapsed().as_millis() as u64,
                worktree: None,
                branch: None,
                commit: None,
                land_outcome: None,
                log_path: None,
                output: String::new(),
                error: Some(err),
            };
        }
    };
    if started_wt.ledger_projected {
        ledger_guard.arm();
    }

    let wt_path = started_wt.worktree.clone();
    let wt_str = wt_path.display().to_string();
    let branch = started_wt.branch.clone();
    let max_turns = opts.max_turns.unwrap_or(DEFAULT_MAX_TURNS);
    let mut last_error: Option<String> = None;
    let mut last_exit = 0i32;
    let mut last_output = String::new();
    let mut last_log_path: Option<String> = None;
    let mut turns_ran = 0u32;
    let mut finished_tip: Option<String> = None;
    let mut ready_published = false;
    let mut was_cancelled = false;
    let mut succeeded = false;

    for turn in 1..=max_turns {
        if cancel.is_cancelled() {
            last_error = Some("cancelled".to_string());
            last_exit = 130;
            was_cancelled = true;
            break;
        }
        turns_ran = turn;

        let mut tmpl_vars = BTreeMap::new();
        tmpl_vars.insert("task_id".to_string(), task_id.to_string());
        tmpl_vars.insert("worktree".to_string(), wt_str.clone());
        tmpl_vars.insert("repo_root".to_string(), ctx.repo_root.display().to_string());
        tmpl_vars.insert("run_id".to_string(), run_id.to_string());
        tmpl_vars.insert("turn".to_string(), turn.to_string());
        for (k, v) in &opts.vars {
            tmpl_vars.insert(format!("vars.{k}"), v.clone());
        }

        let prompt_text = build_task_prompt(task_id, &wt_str, ledger_info, opts.prompt.as_deref(), &tmpl_vars);
        let log_file = run_log_dir.join(format!("{task_id}-turn{turn}.log"));
        let mut extra_env = BTreeMap::new();
        extra_env.insert("YYLO_TASK_ID".to_string(), task_id.to_string());
        extra_env.insert("YYLO_WORKTREE".to_string(), wt_str.clone());
        extra_env.insert("YYLO_RUN_ID".to_string(), run_id.to_string());
        extra_env.insert("YYLO_TURN".to_string(), turn.to_string());
        if let Some(ref prev_err) = last_error {
            extra_env.insert("YYLO_LAST_ERROR".to_string(), prev_err.clone());
        }

        let cmd_spec = match resolve_exec_spec(
            opts.cmd.as_deref(),
            &[],
            opts.harness.as_deref(),
            opts.model.as_deref(),
            Some(prompt_text.as_str()),
            &tmpl_vars,
        ) {
            Ok(spec) => spec,
            Err(e) => {
                last_error = Some(e);
                last_exit = 127;
                break;
            }
        };

        let exec_res = match run_command_captured(
            &cmd_spec,
            &wt_path,
            &extra_env,
            &log_file,
            opts.timeout_secs,
            cancel,
        ) {
            Ok(r) => r,
            Err(e) => {
                last_error = Some(e);
                last_exit = 1;
                break;
            }
        };

        last_exit = exec_res.exit_code;
        last_output = exec_res.stdout.trim().to_string();
        last_log_path = Some(log_file.display().to_string());

        if exec_res.timed_out {
            last_error = Some(format!(
                "turn {turn} timed out after {}s",
                opts.timeout_secs.unwrap_or(0)
            ));
            continue;
        }
        if exec_res.cancelled {
            last_error = Some("cancelled".to_string());
            was_cancelled = true;
            break;
        }
        if exec_res.exit_code != 0 {
            last_error = Some(format!(
                "turn {turn} exited with code {}",
                exec_res.exit_code
            ));
            continue;
        }

        // Command exited 0 — evaluate completion criteria.
        let live_ledger = ledger::get_task_info(ctx, task_id);
        let ledger_done = live_ledger
            .as_ref()
            .is_some_and(|info| info.status.eq_ignore_ascii_case("done"));

        let wt_clean = git::is_worktree_clean(&wt_path).unwrap_or(false);
        let head_oid = merge::worktree_head_oid(&wt_path).ok().flatten();
        let target_sha = git::rev_parse(&ctx.git_common_dir, &cfg.target).ok().flatten();
        let has_commits = match (&head_oid, &target_sha) {
            (Some(h), Some(t)) => h != t && h != &started_wt.base_sha,
            _ => false,
        };

        if opts.auto_finish && wt_clean && has_commits {
            match finish_task_in_process(ctx, cfg, task_id, opts.skip_checks) {
                Ok(FinishOutcome::Ready { tip, .. }) => {
                    finished_tip = Some(tip);
                    ready_published = true;
                    last_error = None;
                    succeeded = true;
                    break;
                }
                Ok(FinishOutcome::ChecksFailed {
                    failure_summary, ..
                }) => {
                    last_error = Some(failure_summary);
                    last_exit = 1;
                    continue;
                }
                Ok(FinishOutcome::Refused { reason, .. }) => {
                    last_error = Some(reason);
                    last_exit = 1;
                    continue;
                }
                Err(e) => {
                    last_error = Some(e);
                    last_exit = 1;
                    continue;
                }
            }
        }

        if ledger_done && (!opts.auto_land || (wt_clean && ready_published)) {
            finished_tip = head_oid;
            last_error = None;
            succeeded = true;
            break;
        }

        // If Ledger explicitly tracks this task as still open (in_progress/todo) and no new commits
        // were produced yet, keep iterating up to `max_turns`.
        let ledger_still_open = live_ledger.as_ref().is_some_and(|info| {
            matches!(
                info.status.to_ascii_lowercase().as_str(),
                "in_progress" | "todo" | "backlog"
            )
        });
        if ledger_still_open && !has_commits && turn < max_turns {
            last_error = Some(format!(
                "turn {turn} completed but task '{task_id}' is still '{}' in ledger",
                live_ledger.as_ref().map(|i| i.status.as_str()).unwrap_or("")
            ));
            continue;
        }

        // If the task has uncommitted edits when auto_land is requested, retry if turns remain
        // or fail cleanly on the final turn (never land a stale ready ref over dirty edits!).
        if opts.auto_land && !wt_clean {
            last_error = Some("worktree has uncommitted changes; commit before landing".to_string());
            last_exit = 1;
            if turn < max_turns {
                continue;
            }
            break;
        }

        finished_tip = head_oid;
        last_error = None;
        succeeded = true;
        break;
    }

    let mut land_outcome: Option<String> = None;
    let mut final_commit = finished_tip.clone();

    if succeeded && opts.auto_land {
        if ready_published
            && git::rev_parse(&ctx.git_common_dir, &merge::ready_ref(task_id))
                .ok()
                .flatten()
                .is_some()
        {
            let _guard = land_lock.lock().unwrap_or_else(|e| e.into_inner());
            match merge::land_task(ctx, cfg, task_id, opts.skip_checks, opts.clean_on_land) {
                Ok(res) => {
                    land_outcome = Some(res.outcome.as_str().to_string());
                    if let Some(sha) = res.commit {
                        final_commit = Some(sha);
                    }
                    if !matches!(
                        res.outcome,
                        MergeOutcomeKind::FastForward
                            | MergeOutcomeKind::Merged
                            | MergeOutcomeKind::AlreadyMerged
                    ) {
                        succeeded = false;
                        last_exit = 1;
                        last_error = res
                            .detail
                            .or_else(|| Some(format!("land failed: {}", res.outcome.as_str())));
                    }
                }
                Err(e) => {
                    succeeded = false;
                    last_exit = 1;
                    last_error = Some(format!("land error: {e}"));
                }
            }
        } else {
            succeeded = false;
            last_exit = 1;
            last_error = Some(format!(
                "cannot --land task '{task_id}': no committed changes published to ready ref"
            ));
        }
    } else if succeeded {
        let _ = ledger::mark_task_status(ctx, task_id, "done", final_commit.as_deref());
    }

    if succeeded {
        ledger_guard.disarm();
    } else if was_cancelled {
        ledger_guard.rollback_now();
    } else {
        ledger_guard.disarm();
        let _ = ledger::mark_task_status(ctx, task_id, "blocked", None);
        if opts.drop_on_fail {
            drop_failed_task_worktree(ctx, cfg, task_id, &wt_path);
        }
    }

    let duration_ms = started.elapsed().as_millis() as u64;
    if !opts.json_mode {
        if succeeded {
            let land_note = land_outcome
                .as_deref()
                .map(|o| format!(", {o}"))
                .unwrap_or_default();
            eprintln!(
                "[run] [{}/{}] DONE  {} ({} turn(s), {}ms{})",
                progress.0, progress.1, task_id, turns_ran, duration_ms, land_note
            );
        } else {
            eprintln!(
                "[run] [{}/{}] FAIL  {} ({} turn(s), {}ms): {}",
                progress.0,
                progress.1,
                task_id,
                turns_ran,
                duration_ms,
                last_error.as_deref().unwrap_or("failed")
            );
        }
    }

    RunItemResult {
        id: task_id.to_string(),
        status: if succeeded { "succeeded" } else { "failed" },
        turns: turns_ran,
        exit_code: last_exit,
        duration_ms,
        worktree: Some(wt_str),
        branch: Some(branch),
        commit: final_commit,
        land_outcome,
        log_path: last_log_path,
        output: last_output,
        error: last_error,
    }
}

fn drop_failed_task_worktree(ctx: &RepoContext, cfg: &FlowConfig, task_id: &str, wt_path: &Path) {
    if !wt_path.exists()
        || !git::is_linked_worktree(wt_path)
        || git::same_path(wt_path, &ctx.repo_root)
    {
        return;
    }
    let project_dir = git::canonical_or_raw(&merge::project_worktree_dir(ctx, cfg));
    let canon_wt = git::canonical_or_raw(wt_path);
    if !canon_wt.starts_with(&project_dir) {
        return;
    }
    let locks_dir = ctx.flow_dir.join("locks");
    let _ = lock::create_private_dir_all(&locks_dir);
    let _task_lock = lock::acquire_lock(&locks_dir.join(format!("{task_id}.lock"))).ok();
    if let Ok(wts) = git::worktree_list(&ctx.git_common_dir) {
        if let Some(wt) = wts.iter().find(|w| git::same_path(&w.path, wt_path)) {
            if wt.locked {
                if !git::is_yylo_locked_for_task(wt, task_id) {
                    return;
                }
                let _ = git::worktree_unlock(&ctx.git_common_dir, wt_path);
            }
        }
    }
    let _ = git::worktree_remove_force_scratch(&ctx.git_common_dir, wt_path);
    if wt_path.exists() {
        let _ = lock::remove_dir_all_writable(wt_path);
    }
    let _ = git::worktree_prune(&ctx.git_common_dir);
}

// ---------------------------------------------------------------------------
// Mode 3: Declarative TOML DAG workflow runner (replaces workflow_runner.sh)
// ---------------------------------------------------------------------------

struct DagState {
    ready: VecDeque<String>,
    running: BTreeSet<String>,
    remaining_deps: BTreeMap<String, usize>,
    dependents: BTreeMap<String, Vec<String>>,
    outcomes: BTreeMap<String, RunItemResult>,
    in_flight: usize,
    total: usize,
    finished: usize,
    completed_order: usize,
}

impl DagState {
    fn from_plan(plan: &ExecutionPlan) -> Self {
        let mut remaining_deps = BTreeMap::new();
        let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut ready = VecDeque::new();

        for id in &plan.order {
            let step = &plan.steps[id];
            remaining_deps.insert(id.clone(), step.depends_on.len());
            dependents.entry(id.clone()).or_default();
            if step.depends_on.is_empty() {
                ready.push_back(id.clone());
            }
        }
        for (id, step) in &plan.steps {
            for dep in &step.depends_on {
                dependents.entry(dep.clone()).or_default().push(id.clone());
            }
        }

        Self {
            ready,
            running: BTreeSet::new(),
            remaining_deps,
            dependents,
            outcomes: BTreeMap::new(),
            in_flight: 0,
            total: plan.order.len(),
            finished: 0,
            completed_order: 0,
        }
    }

    fn mark_skipped_one(&mut self, id: &str, reason: &str) {
        if self.outcomes.contains_key(id) || self.running.contains(id) {
            return;
        }
        self.outcomes.insert(id.to_string(), skipped_item(id, reason));
        self.finished += 1;
    }

    fn skip_transitive_dependents(&mut self, failed_id: &str) {
        let reason = format!("dependency '{failed_id}' failed");
        let mut q = VecDeque::new();
        if let Some(children) = self.dependents.get(failed_id) {
            for c in children {
                q.push_back(c.clone());
            }
        }
        let mut seen = BTreeSet::new();
        while let Some(cur) = q.pop_front() {
            if !seen.insert(cur.clone()) {
                continue;
            }
            self.mark_skipped_one(&cur, &reason);
            if let Some(children) = self.dependents.get(&cur) {
                for c in children {
                    q.push_back(c.clone());
                }
            }
        }
    }

    fn skip_all_unstarted(&mut self, plan_order: &[String], reason: &str) {
        while let Some(id) = self.ready.pop_front() {
            self.mark_skipped_one(&id, reason);
        }
        for id in plan_order {
            if !self.outcomes.contains_key(id) && !self.running.contains(id) {
                self.mark_skipped_one(id, reason);
            }
        }
    }
}

fn run_workflow_mode(opts: &RunOptions, cwd: &Path) -> Result<u8, String> {
    let wf_path = opts.workflow.as_ref().expect("workflow mode has path");
    let wf_meta = fs::metadata(wf_path)
        .map_err(|e| format!("failed to inspect workflow {}: {e}", wf_path.display()))?;
    if !wf_meta.is_file() {
        return Err(format!("workflow path is not a regular file: {}", wf_path.display()));
    }
    if wf_meta.len() > MAX_WORKFLOW_FILE_BYTES {
        return Err(format!(
            "workflow file {} exceeds maximum size ({} bytes > {} bytes)",
            wf_path.display(),
            wf_meta.len(),
            MAX_WORKFLOW_FILE_BYTES
        ));
    }
    let raw = fs::read_to_string(wf_path)
        .map_err(|e| format!("failed to read workflow {}: {e}", wf_path.display()))?;
    let spec = workflow::parse_workflow_toml(&raw)?;
    let plan = workflow::build_plan(
        &spec,
        opts.from_step.as_deref(),
        opts.through_step.as_deref(),
    )?;

    let effective_parallel = opts.parallel.or(spec.parallel).unwrap_or(4).max(1);
    let effective_continue = opts.continue_on_error || spec.continue_on_error.unwrap_or(false);
    let default_harness = opts.harness.clone().or(spec.harness.clone());
    let default_model = opts.model.clone().or(spec.model.clone());
    let default_timeout = opts.timeout_secs.or(spec.timeout_secs);

    let mut merged_vars = spec.vars.clone();
    for (k, v) in &opts.vars {
        merged_vars.insert(k.clone(), v.clone());
    }

    if opts.dry_run {
        return emit_workflow_dry_run(&plan, effective_parallel, &merged_vars, opts.json_mode);
    }

    // Discover Git repo if present (required when any step uses `task` or `check = true`).
    let git_ctx = git::discover_repo(cwd).ok();
    let git_cfg = match &git_ctx {
        Some(ctx) => Some(config::load_config(ctx)?),
        None => None,
    };

    let needs_git = plan.steps.values().any(|s| s.task.is_some() || s.check);
    if needs_git && (git_ctx.is_none() || git_cfg.is_none()) {
        return Err(
            "workflow contains steps with 'task' or 'check = true', which requires a Git repository"
                .to_string(),
        );
    }

    let _sig = SignalGuard::install();
    let cancel = CancelController::new();
    let run_id = allocate_run_id();
    let started = Instant::now();
    let started_at = json::format_utc_iso(json::unix_now_secs());

    let runs_dir = match &git_ctx {
        Some(ctx) => ctx.flow_dir.join("runs"),
        None => config::default_state_root().join("runs"),
    };
    let run_log_dir = runs_dir.join(&run_id);
    lock::create_private_dir_all(&run_log_dir)?;
    let receipt_path = runs_dir.join(format!("{run_id}.json"));

    let base_dir = git_ctx
        .as_ref()
        .map(|c| c.repo_root.clone())
        .unwrap_or_else(|| cwd.to_path_buf());

    let shared = Arc::new((Mutex::new(DagState::from_plan(&plan)), Condvar::new()));
    let plan = Arc::new(plan);
    let merged_vars = Arc::new(merged_vars);
    let land_lock = Arc::new(Mutex::new(()));
    let worker_count = effective_parallel.min(plan.order.len()).max(1);

    /// Guarantees `in_flight` is decremented and `Condvar::notify_all()` is fired even if a
    /// workflow worker thread panics mid-step, making Condvar deadlocks impossible.
    struct WorkflowInFlightGuard {
        step_id: String,
        shared: Arc<(Mutex<DagState>, Condvar)>,
        plan: Arc<ExecutionPlan>,
        cancel: Arc<CancelController>,
        effective_continue: bool,
        started: Instant,
        disarmed: bool,
    }

    impl Drop for WorkflowInFlightGuard {
        fn drop(&mut self) {
            if !self.disarmed {
                let (lock, cvar) = &*self.shared;
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                st.in_flight = st.in_flight.saturating_sub(1);
                st.running.remove(&self.step_id);
                if !st.outcomes.contains_key(&self.step_id) {
                    st.outcomes.insert(
                        self.step_id.clone(),
                        failed_item(&self.step_id, self.started, "worker thread panicked"),
                    );
                    st.finished += 1;
                }
                if self.effective_continue && !self.cancel.is_cancelled() {
                    st.skip_transitive_dependents(&self.step_id);
                } else {
                    self.cancel.trigger();
                    st.skip_all_unstarted(
                        &self.plan.order,
                        &format!("aborted due to panic in '{}'", self.step_id),
                    );
                }
                cvar.notify_all();
            }
        }
    }

    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let shared = Arc::clone(&shared);
        let plan = Arc::clone(&plan);
        let merged_vars = Arc::clone(&merged_vars);
        let cancel = Arc::clone(&cancel);
        let land_lock = Arc::clone(&land_lock);
        let git_ctx = git_ctx.clone();
        let git_cfg = git_cfg.clone();
        let opts = opts.clone();
        let run_id = run_id.clone();
        let run_log_dir = run_log_dir.clone();
        let base_dir = base_dir.clone();
        let default_harness = default_harness.clone();
        let default_model = default_model.clone();

        handles.push(thread::spawn(move || loop {
            let next_step: Option<(String, BTreeMap<String, String>)> = {
                let (lock, cvar) = &*shared;
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if cancel.is_cancelled() {
                        st.skip_all_unstarted(&plan.order, "cancelled");
                        cvar.notify_all();
                        break None;
                    }
                    if let Some(id) = st.ready.pop_front() {
                        if st.outcomes.contains_key(&id) {
                            continue;
                        }
                        st.in_flight += 1;
                        st.running.insert(id.clone());
                        let vars_snap = build_step_template_vars(
                            &id,
                            &base_dir,
                            &run_id,
                            &merged_vars,
                            &st.outcomes,
                        );
                        break Some((id, vars_snap));
                    }
                    if st.finished >= st.total || (st.in_flight == 0 && st.ready.is_empty()) {
                        break None;
                    }
                    st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            };

            let Some((step_id, mut tmpl_vars)) = next_step else {
                break;
            };
            let mut panic_guard = WorkflowInFlightGuard {
                step_id: step_id.clone(),
                shared: Arc::clone(&shared),
                plan: Arc::clone(&plan),
                cancel: Arc::clone(&cancel),
                effective_continue,
                started: Instant::now(),
                disarmed: false,
            };
            let step = &plan.steps[&step_id];

            let outcome = execute_workflow_step(
                step,
                &base_dir,
                git_ctx.as_ref(),
                git_cfg.as_ref(),
                &opts,
                default_harness.as_deref(),
                default_model.as_deref(),
                default_timeout,
                &mut tmpl_vars,
                &run_id,
                &run_log_dir,
                &cancel,
                &land_lock,
            );

            let succeeded = outcome.status == "succeeded";
            let (lock, cvar) = &*shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.in_flight = st.in_flight.saturating_sub(1);
            st.running.remove(&step_id);
            st.completed_order += 1;
            if !opts.json_mode {
                let tag = if succeeded { "DONE " } else { "FAIL " };
                eprintln!(
                    "[workflow] [{}/{}] {} {} ({}ms)",
                    st.completed_order, st.total, tag, step_id, outcome.duration_ms
                );
            }
            st.outcomes.insert(step_id.clone(), outcome);
            st.finished += 1;

            if cancel.is_cancelled() {
                st.skip_all_unstarted(&plan.order, "cancelled");
            } else if succeeded {
                let children = st.dependents.get(&step_id).cloned().unwrap_or_default();
                for child in children {
                    if st.outcomes.contains_key(&child) {
                        continue;
                    }
                    if let Some(deg) = st.remaining_deps.get_mut(&child) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            st.ready.push_back(child);
                        }
                    }
                }
            } else if effective_continue {
                st.skip_transitive_dependents(&step_id);
            } else {
                cancel.trigger();
                st.skip_all_unstarted(
                    &plan.order,
                    &format!("aborted due to failure of '{step_id}'"),
                );
            }
            panic_guard.disarmed = true;
            cvar.notify_all();
        }));
    }

    for h in handles {
        let _ = h.join();
    }

    let st = shared.0.lock().unwrap_or_else(|e| e.into_inner());
    let ordered_items: Vec<RunItemResult> = plan
        .order
        .iter()
        .map(|id| {
            st.outcomes
                .get(id)
                .cloned()
                .unwrap_or_else(|| skipped_item(id, "not executed"))
        })
        .collect();
    drop(st);

    let duration_ms = started.elapsed().as_millis() as u64;
    let ok = ordered_items.iter().all(|r| r.status == "succeeded");
    let target_ref = git_cfg.as_ref().map(|c| c.target.as_str());
    let report = format_run_report_json(
        &run_id,
        "workflow",
        ok,
        &started_at,
        duration_ms,
        worker_count,
        target_ref,
        &receipt_path,
        &ordered_items,
    );
    lock::write_atomic_private(&receipt_path, report.as_bytes())?;
    emit_run_summary(
        &plan.workflow_name,
        ok,
        duration_ms,
        &receipt_path,
        &ordered_items,
        &report,
        opts.json_mode,
    );
    Ok(if ok { 0 } else { 1 })
}

fn build_step_template_vars(
    step_id: &str,
    base_dir: &Path,
    run_id: &str,
    vars: &BTreeMap<String, String>,
    outcomes: &BTreeMap<String, RunItemResult>,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    map.insert("step_id".to_string(), step_id.to_string());
    map.insert("repo_root".to_string(), base_dir.display().to_string());
    map.insert("worktree".to_string(), base_dir.display().to_string());
    map.insert("run_id".to_string(), run_id.to_string());
    for (k, v) in vars {
        map.insert(format!("vars.{k}"), v.clone());
    }
    for (prev_id, res) in outcomes {
        map.insert(format!("prev.{prev_id}.output"), res.output.clone());
        map.insert(
            format!("prev.{prev_id}.exit_code"),
            res.exit_code.to_string(),
        );
        map.insert(format!("prev.{prev_id}.status"), res.status.to_string());
        if let Some(ref wt) = res.worktree {
            map.insert(format!("prev.{prev_id}.worktree"), wt.clone());
        }
    }
    map
}

#[allow(clippy::too_many_arguments)]
fn execute_workflow_step(
    step: &StepSpec,
    base_dir: &Path,
    git_ctx: Option<&RepoContext>,
    git_cfg: Option<&FlowConfig>,
    opts: &RunOptions,
    default_harness: Option<&str>,
    default_model: Option<&str>,
    default_timeout: Option<u64>,
    tmpl_vars: &mut BTreeMap<String, String>,
    run_id: &str,
    run_log_dir: &Path,
    cancel: &Arc<CancelController>,
    land_lock: &Arc<Mutex<()>>,
) -> RunItemResult {
    let started = Instant::now();
    if !opts.json_mode {
        eprintln!("[workflow] START {}", step.id);
    }

    let mut worktree_path = base_dir.to_path_buf();
    let mut branch: Option<String> = None;
    let mut started_base_sha: Option<String> = None;
    let mut _task_claim_lock: Option<lock::FileLock> = None;
    let mut ledger_guard: Option<LedgerClaimGuard<'_>> = None;

    if let Some(ref task_id) = step.task {
        let Some(ctx) = git_ctx else {
            return failed_item(&step.id, started, "step 'task' requires a Git repository");
        };
        let Some(cfg) = git_cfg else {
            return failed_item(&step.id, started, "step 'task' requires loaded FlowConfig");
        };
        let locks_dir = ctx.flow_dir.join("locks");
        match lock::create_private_dir_all(&locks_dir)
            .and_then(|()| lock::try_acquire_lock(&locks_dir.join(format!("run-{task_id}.lock"))))
        {
            Ok(Some(guard)) => _task_claim_lock = Some(guard),
            Ok(None) => {
                return failed_item(
                    &step.id,
                    started,
                    &format!("task '{task_id}' is already being executed by another runner"),
                );
            }
            Err(e) => return failed_item(&step.id, started, &e),
        }
        let prior_info = ledger::get_task_info(ctx, task_id);
        let mut lg = LedgerClaimGuard::new(ctx, task_id, prior_info.as_ref(), false);
        let paths = if !step.paths.is_empty() {
            step.paths.as_slice()
        } else {
            opts.sparse_paths.as_slice()
        };
        match start_task_in_process(
            ctx,
            cfg,
            task_id,
            opts.base_ref.as_deref(),
            paths,
            opts.no_hydrate,
            false,
            false,
        ) {
            Ok(started_wt) => {
                if started_wt.ledger_projected {
                    lg.arm();
                }
                ledger_guard = Some(lg);
                worktree_path = started_wt.worktree;
                branch = Some(started_wt.branch);
                started_base_sha = Some(started_wt.base_sha);
                tmpl_vars.insert("task_id".to_string(), task_id.clone());
                tmpl_vars.insert("worktree".to_string(), worktree_path.display().to_string());
            }
            Err(e) => {
                return failed_item(&step.id, started, &e);
            }
        }
    }

    let step_cwd = match resolve_step_cwd(&worktree_path, step.cwd.as_deref()) {
        Ok(p) => p,
        Err(e) => return failed_item(&step.id, started, &e),
    };

    let effective_timeout = step.timeout_secs.or(default_timeout);
    let effective_harness = step.harness.as_deref().or(default_harness);
    let effective_model = step.model.as_deref().or(default_model);
    let max_attempts = step.retries.saturating_add(1);

    let mut attempts_ran = 0u32;
    let mut last_exit = 0i32;
    let mut last_output = String::new();
    let mut last_log_path: Option<String> = None;
    let mut last_error: Option<String> = None;
    let mut was_cancelled = false;
    let mut succeeded = false;

    for attempt in 1..=max_attempts {
        if cancel.is_cancelled() {
            last_error = Some("cancelled".to_string());
            last_exit = 130;
            was_cancelled = true;
            break;
        }
        attempts_ran = attempt;

        let default_prompt = step.task.as_ref().map(|tid| {
            format!(
                "Execute workflow step '{}' for task '{}' in worktree '{}'.",
                step.id,
                tid,
                worktree_path.display()
            )
        });
        let prompt_opt = step.prompt.as_deref().or(default_prompt.as_deref());

        let cmd_spec = match resolve_exec_spec(
            step.cmd.as_deref(),
            &step.argv,
            effective_harness,
            effective_model,
            prompt_opt,
            tmpl_vars,
        ) {
            Ok(spec) => spec,
            Err(e) => {
                last_error = Some(e);
                last_exit = 127;
                break;
            }
        };

        let log_file = run_log_dir.join(format!("step-{}-attempt{attempt}.log", step.id));
        let mut extra_env = BTreeMap::new();
        extra_env.insert("YYLO_RUN_ID".to_string(), run_id.to_string());
        extra_env.insert("YYLO_STEP_ID".to_string(), step.id.clone());
        extra_env.insert("YYLO_WORKTREE".to_string(), worktree_path.display().to_string());
        extra_env.insert("YYLO_ATTEMPT".to_string(), attempt.to_string());
        if let Some(ref tid) = step.task {
            extra_env.insert("YYLO_TASK_ID".to_string(), tid.clone());
        }
        if let Some(ref prev_err) = last_error {
            extra_env.insert("YYLO_LAST_ERROR".to_string(), prev_err.clone());
        }

        let exec_res = match run_command_captured(
            &cmd_spec,
            &step_cwd,
            &extra_env,
            &log_file,
            effective_timeout,
            cancel,
        ) {
            Ok(r) => r,
            Err(e) => {
                last_error = Some(e);
                last_exit = 1;
                break;
            }
        };

        last_exit = exec_res.exit_code;
        last_output = exec_res.stdout.trim().to_string();
        last_log_path = Some(log_file.display().to_string());

        if exec_res.timed_out {
            last_error = Some(format!(
                "step '{}' timed out after {}s",
                step.id,
                effective_timeout.unwrap_or(0)
            ));
            continue;
        }
        if exec_res.cancelled {
            last_error = Some("cancelled".to_string());
            was_cancelled = true;
            break;
        }
        if exec_res.exit_code != 0 {
            last_error = Some(format!(
                "step '{}' exited with code {}",
                step.id, exec_res.exit_code
            ));
            continue;
        }

        // Optional Merkle check gate on step completion.
        // Strictly refuse dirty working trees so uncommitted changes can NEVER silently
        // receive a false cache hit from stale HEAD^{tree} or poison Merkle receipts!
        if step.check && !opts.skip_checks {
            if let (Some(ctx), Some(cfg)) = (git_ctx, git_cfg) {
                match git::is_worktree_clean(&worktree_path) {
                    Ok(false) => {
                        last_exit = 1;
                        last_error = Some(format!(
                            "step '{}' has uncommitted changes in {}; commit changes before check=true gate",
                            step.id,
                            worktree_path.display()
                        ));
                        continue;
                    }
                    Err(e) => {
                        last_exit = 1;
                        last_error = Some(e);
                        continue;
                    }
                    Ok(true) => {}
                }
                if !cfg.checks.is_empty() {
                    let oid = match merge::worktree_head_oid(&worktree_path) {
                        Ok(Some(oid)) => oid,
                        Ok(None) => {
                            last_exit = 1;
                            last_error = Some(format!(
                                "step '{}' cannot run check=true gate: unable to resolve HEAD in {}",
                                step.id,
                                worktree_path.display()
                            ));
                            continue;
                        }
                        Err(e) => {
                            last_exit = 1;
                            last_error = Some(e);
                            continue;
                        }
                    };
                    match merge::commit_tree_oid(&ctx.git_common_dir, &oid).and_then(|tree| {
                        receipt::run_and_record_checks(
                            ctx,
                            &worktree_path,
                            &tree,
                            &cfg.checks,
                            step.task.as_deref().unwrap_or(&step.id),
                            false,
                        )
                    }) {
                        Ok(summary) if !summary.passed => {
                            last_exit = 1;
                            last_error = summary
                                .failure_summary
                                .or_else(|| Some("checks failed".to_string()));
                            continue;
                        }
                        Err(e) => {
                            last_exit = 1;
                            last_error = Some(e);
                            continue;
                        }
                        Ok(_) => {}
                    }
                }
            }
        }

        last_error = None;
        succeeded = true;
        break;
    }

    let mut commit: Option<String> = None;
    let mut land_outcome: Option<String> = None;

    if let (Some(task_id), Some(ctx), Some(cfg)) = (&step.task, git_ctx, git_cfg) {
        if succeeded {
            let wt_clean = git::is_worktree_clean(&worktree_path).unwrap_or(false);
            let head_oid = merge::worktree_head_oid(&worktree_path).ok().flatten();
            let target_sha = git::rev_parse(&ctx.git_common_dir, &cfg.target).ok().flatten();
            let has_commits = match (&head_oid, &target_sha) {
                (Some(h), Some(t)) => {
                    h != t && started_base_sha.as_deref().is_none_or(|b| h != b)
                }
                _ => false,
            };

            if opts.auto_land && !wt_clean {
                succeeded = false;
                last_exit = 1;
                last_error = Some(format!(
                    "step '{}' worktree for task '{task_id}' has uncommitted changes; commit before landing",
                    step.id
                ));
            } else if opts.auto_finish && wt_clean && (has_commits || opts.auto_land) {
                match finish_task_in_process(ctx, cfg, task_id, opts.skip_checks) {
                    Ok(FinishOutcome::Ready { tip, .. }) => {
                        commit = Some(tip);
                        if opts.auto_land {
                            let _guard = land_lock.lock().unwrap_or_else(|e| e.into_inner());
                            match merge::land_task(
                                ctx,
                                cfg,
                                task_id,
                                opts.skip_checks,
                                opts.clean_on_land,
                            ) {
                                Ok(res) => {
                                    land_outcome = Some(res.outcome.as_str().to_string());
                                    if let Some(sha) = res.commit {
                                        commit = Some(sha);
                                    }
                                    if !matches!(
                                        res.outcome,
                                        MergeOutcomeKind::FastForward
                                            | MergeOutcomeKind::Merged
                                            | MergeOutcomeKind::AlreadyMerged
                                    ) {
                                        succeeded = false;
                                        last_exit = 1;
                                        last_error = res.detail.or_else(|| {
                                            Some(format!("land failed: {}", res.outcome.as_str()))
                                        });
                                    }
                                }
                                Err(e) => {
                                    succeeded = false;
                                    last_exit = 1;
                                    last_error = Some(format!("land error: {e}"));
                                }
                            }
                        } else {
                            let _ = ledger::mark_task_status(ctx, task_id, "done", commit.as_deref());
                        }
                    }
                    Ok(FinishOutcome::ChecksFailed {
                        failure_summary, ..
                    }) => {
                        succeeded = false;
                        last_exit = 1;
                        last_error = Some(failure_summary);
                    }
                    Ok(FinishOutcome::Refused { reason, .. }) => {
                        succeeded = false;
                        last_exit = 1;
                        last_error = Some(reason);
                    }
                    Err(e) => {
                        succeeded = false;
                        last_exit = 1;
                        last_error = Some(e);
                    }
                }
            } else if opts.auto_land {
                succeeded = false;
                last_exit = 1;
                last_error = Some(format!(
                    "cannot --land task '{task_id}' for step '{}': auto-finish disabled or no ready commit",
                    step.id
                ));
            }
        }

        if let Some(ref mut lg) = ledger_guard {
            if succeeded {
                lg.disarm();
            } else if was_cancelled {
                lg.rollback_now();
            } else {
                lg.disarm();
                let _ = ledger::mark_task_status(ctx, task_id, "blocked", None);
            }
        }
        if !succeeded && !was_cancelled && opts.drop_on_fail {
            drop_failed_task_worktree(ctx, cfg, task_id, &worktree_path);
        }
    }

    RunItemResult {
        id: step.id.clone(),
        status: if succeeded { "succeeded" } else { "failed" },
        turns: attempts_ran,
        exit_code: last_exit,
        duration_ms: started.elapsed().as_millis() as u64,
        worktree: Some(worktree_path.display().to_string()),
        branch,
        commit,
        land_outcome,
        log_path: last_log_path,
        output: last_output,
        error: last_error,
    }
}

fn resolve_step_cwd(base: &Path, raw: Option<&str>) -> Result<PathBuf, String> {
    let Some(rel) = raw else {
        return Ok(base.to_path_buf());
    };
    let trimmed = rel.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(base.to_path_buf());
    }
    if trimmed.contains('\0') {
        return Err("step cwd contains NUL byte".to_string());
    }
    let p = Path::new(trimmed);
    if p.is_absolute() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(format!(
            "step cwd '{trimmed}' must be relative to workspace"
        ));
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("step cwd '{trimmed}' escapes workspace"));
            }
        }
    }
    let full = base.join(clean);
    if !full.is_dir() {
        return Err(format!("step cwd does not exist: {}", full.display()));
    }
    if let (Ok(canon_base), Ok(canon_full)) = (fs::canonicalize(base), fs::canonicalize(&full)) {
        if !canon_full.starts_with(&canon_base) {
            return Err(format!("step cwd '{trimmed}' escapes workspace via symlink"));
        }
    }
    Ok(full)
}

// ---------------------------------------------------------------------------
// Command resolution & event-driven child execution with timeout + cancel
// ---------------------------------------------------------------------------

enum ExecSpec {
    Shell(String),
    Argv(Vec<String>),
}

fn build_task_prompt(
    task_id: &str,
    worktree: &str,
    ledger_info: Option<&LedgerTaskSummary>,
    explicit_prompt: Option<&str>,
    tmpl_vars: &BTreeMap<String, String>,
) -> String {
    if let Some(p) = explicit_prompt {
        return workflow::render_template(p, tmpl_vars);
    }
    match ledger_info {
        Some(info) if !info.title.trim().is_empty() => format!(
            "Complete task {task_id} ({}) in worktree {worktree}. Commit your verified changes.",
            info.title.trim()
        ),
        _ => format!(
            "Complete task {task_id} in worktree {worktree}. Commit your verified changes."
        ),
    }
}

fn resolve_exec_spec(
    cmd: Option<&str>,
    argv: &[String],
    harness: Option<&str>,
    model: Option<&str>,
    prompt: Option<&str>,
    tmpl_vars: &BTreeMap<String, String>,
) -> Result<ExecSpec, String> {
    if let Some(c) = cmd {
        let trimmed = c.trim();
        if !trimmed.is_empty() {
            return Ok(ExecSpec::Shell(workflow::render_template(trimmed, tmpl_vars)));
        }
    }
    if !argv.is_empty() {
        let rendered: Vec<String> = argv
            .iter()
            .map(|a| workflow::render_template(a, tmpl_vars))
            .collect();
        return Ok(ExecSpec::Argv(rendered));
    }

    let bin = find_runner_binary()?;
    let mut full = vec![bin.display().to_string()];
    if let Some(h) = harness {
        if !h.trim().is_empty() {
            let clean = validate_cli_token(h, "--harness")?;
            full.push("-s".to_string());
            full.push(clean);
        }
    }
    if let Some(m) = model {
        if !m.trim().is_empty() {
            let clean = validate_cli_token(m, "--model")?;
            full.push("-m".to_string());
            full.push(clean);
        }
    }
    if let Some(p) = prompt {
        let rendered = workflow::render_template(p, tmpl_vars);
        if !rendered.trim().is_empty() {
            full.push("-p".to_string());
            full.push(rendered);
        }
    }
    Ok(ExecSpec::Argv(full))
}

fn find_runner_binary() -> Result<PathBuf, String> {
    if let Some(explicit) = env::var_os("YYLO_RUNNER_BIN") {
        if !explicit.is_empty() {
            let p = PathBuf::from(explicit);
            if is_executable_file(&p) {
                return Ok(p);
            }
            return Err(format!(
                "YYLO_RUNNER_BIN '{}' is not an executable file",
                p.display()
            ));
        }
    }

    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in runner_bin_names() {
                let candidate = dir.join(name);
                if is_executable_file(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }

    if let Some(path_env) = env::var_os("PATH") {
        for dir in env::split_paths(&path_env) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            for name in runner_bin_names() {
                let candidate = dir.join(name);
                if is_executable_file(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }

    Err("could not find 'yy' or 'yylo' binary on PATH (set YYLO_RUNNER_BIN or pass --cmd)".to_string())
}

fn runner_bin_names() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &["yy.exe", "yylo.exe", "yy", "yylo"]
    }
    #[cfg(not(windows))]
    {
        &["yy", "yylo"]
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

struct CapturedExec {
    exit_code: i32,
    timed_out: bool,
    cancelled: bool,
    stdout: String,
}

fn run_command_captured(
    spec: &ExecSpec,
    cwd: &Path,
    extra_env: &BTreeMap<String, String>,
    log_path: &Path,
    timeout_secs: Option<u64>,
    cancel: &Arc<CancelController>,
) -> Result<CapturedExec, String> {
    if cancel.is_cancelled() {
        return Ok(CapturedExec {
            exit_code: 130,
            timed_out: false,
            cancelled: true,
            stdout: String::new(),
        });
    }

    let mut cmd = match spec {
        ExecSpec::Shell(script) => {
            #[cfg(unix)]
            {
                let mut c = Command::new("sh");
                c.args(["-c", script]);
                c
            }
            #[cfg(not(unix))]
            {
                let mut c = Command::new("cmd");
                c.args(["/C", script]);
                c
            }
        }
        ExecSpec::Argv(argv) => {
            let mut c = Command::new(&argv[0]);
            c.args(&argv[1..]);
            c
        }
    };

    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Strip legacy continuity variables so parallel workers never collide on session state.
        .env_remove("YYLO_LAST_SESSION_ID")
        .env_remove("YYLO_LAST_EXECUTION_SETTINGS");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.1-2008 and allocates nothing.
        // Failing `pre_exec` on error guarantees we never leave a child in our own process group.
        unsafe {
            cmd.pre_exec(|| {
                if setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn command in {}: {e}", cwd.display()))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_capture = spawn_pipe_reader(stdout_pipe, MAX_CAPTURED_OUTPUT_BYTES);
    let err_capture = spawn_pipe_reader(stderr_pipe, MAX_CAPTURED_OUTPUT_BYTES);

    let (status_opt, timed_out, cancelled) = wait_child_event_driven(child, timeout_secs, cancel)?;

    let drain_grace = if timed_out || cancelled {
        Duration::from_millis(200)
    } else {
        PIPE_DRAIN_IDLE_GRACE
    };
    let (out_bytes, out_total) = collect_pipe_output(&out_capture, drain_grace, PIPE_DRAIN_MAX_WAIT);
    let (err_bytes, err_total) = collect_pipe_output(&err_capture, drain_grace, PIPE_DRAIN_MAX_WAIT);

    // Persist private 0o600 step log with bounded tail output.
    if let Ok(mut f) = lock::open_private_file_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(log_path)
    {
        if out_total > out_bytes.len() as u64 {
            let _ = writeln!(
                f,
                "[yylo-flow] stdout truncated: kept last {} of {} bytes",
                out_bytes.len(),
                out_total
            );
        }
        let _ = f.write_all(&out_bytes);
        if !err_bytes.is_empty() {
            if !out_bytes.is_empty() && !out_bytes.ends_with(b"\n") {
                let _ = f.write_all(b"\n");
            }
            if err_total > err_bytes.len() as u64 {
                let _ = writeln!(
                    f,
                    "[yylo-flow] stderr truncated: kept last {} of {} bytes",
                    err_bytes.len(),
                    err_total
                );
            }
            let _ = f.write_all(&err_bytes);
        }
        if timed_out {
            let _ = writeln!(
                f,
                "\n[yylo-flow] timed out after {}s",
                timeout_secs.unwrap_or(0)
            );
        }
    }

    let exit_code = if timed_out {
        124
    } else if cancelled {
        130
    } else {
        status_opt.and_then(|s| s.code()).unwrap_or(-1)
    };

    Ok(CapturedExec {
        exit_code,
        timed_out,
        cancelled,
        stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
    })
}

struct PipeCaptureState {
    buf: Vec<u8>,
    total_bytes: u64,
    last_activity: Instant,
    eof: bool,
}

type PipeCaptureHandle = Arc<(Mutex<PipeCaptureState>, Condvar)>;

/// Spawns a background reader that drains `pipe` to EOF while keeping at most the final
/// `limit` bytes in memory (peak <= 2 * limit) so noisy 500 MB commands can never OOM or
/// block on a full OS pipe.
fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>, limit: usize) -> PipeCaptureHandle {
    let state = Arc::new((
        Mutex::new(PipeCaptureState {
            buf: Vec::new(),
            total_bytes: 0,
            last_activity: Instant::now(),
            eof: pipe.is_none(),
        }),
        Condvar::new(),
    ));
    let Some(mut reader) = pipe else {
        return state;
    };
    let shared = Arc::clone(&state);
    thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        let compact_threshold = limit.saturating_mul(2).max(8192);
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => {
                    let (lock, cvar) = &*shared;
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    trim_tail_utf8_safe(&mut st.buf, limit);
                    st.eof = true;
                    cvar.notify_all();
                    break;
                }
                Ok(n) => {
                    let (lock, cvar) = &*shared;
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    st.total_bytes = st.total_bytes.saturating_add(n as u64);
                    st.last_activity = Instant::now();
                    if limit > 0 {
                        st.buf.extend_from_slice(&chunk[..n]);
                        if st.buf.len() > compact_threshold {
                            let drop_len = st.buf.len() - limit;
                            st.buf.drain(..drop_len);
                        }
                    }
                    cvar.notify_all();
                }
            }
        }
    });
    state
}

fn trim_tail_utf8_safe(buf: &mut Vec<u8>, limit: usize) {
    if buf.len() <= limit {
        return;
    }
    let mut cut = buf.len() - limit;
    // Avoid splitting a multi-byte UTF-8 sequence when slicing the tail.
    while cut < buf.len() && (buf[cut] & 0b1100_0000) == 0b1000_0000 {
        cut += 1;
    }
    buf.drain(..cut);
}

/// Waits for `handle` to hit EOF immediately via Condvar, or returns the bounded snapshot
/// if a detached grandchild process holds the write end of the pipe open past `idle_grace`.
fn collect_pipe_output(
    handle: &PipeCaptureHandle,
    idle_grace: Duration,
    max_wait: Duration,
) -> (Vec<u8>, u64) {
    let (lock, cvar) = &**handle;
    let start = Instant::now();
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !st.eof {
        let elapsed_total = start.elapsed();
        if elapsed_total >= max_wait {
            break;
        }
        let idle = st.last_activity.elapsed();
        if idle >= idle_grace {
            break;
        }
        let wait_for = (idle_grace - idle).min(max_wait - elapsed_total);
        let (g, _) = cvar
            .wait_timeout(st, wait_for)
            .unwrap_or_else(|e| e.into_inner());
        st = g;
    }
    trim_tail_utf8_safe(&mut st.buf, MAX_CAPTURED_OUTPUT_BYTES);
    (st.buf.clone(), st.total_bytes)
}

#[cfg(unix)]
fn wait_child_event_driven(
    mut child: std::process::Child,
    timeout_secs: Option<u64>,
    cancel: &Arc<CancelController>,
) -> Result<(Option<ExitStatus>, bool, bool), String> {
    let pgid = i32::try_from(child.id())
        .ok()
        .filter(|&p| p > 1 && p != own_pgid());
    if let Some(p) = pgid {
        cancel.register_pgid(p);
    }

    let done = Arc::new((Mutex::new(None::<std::io::Result<ExitStatus>>), Condvar::new()));
    let done_waiter = Arc::clone(&done);
    let cancel_waiter = Arc::clone(cancel);
    let waiter = thread::spawn(move || {
        let res = child.wait();
        // Unregister IMMEDIATELY upon reap to prevent any PID-reuse signal hazard.
        if let Some(p) = pgid {
            cancel_waiter.unregister_pgid(p);
        }
        let (lock, cvar) = &*done_waiter;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
        cvar.notify_all();
    });

    let deadline = timeout_secs.and_then(|s| Instant::now().checked_add(Duration::from_secs(s)));
    let mut timed_out = false;
    let mut cancelled = false;

    let (lock, cvar) = &*done;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if guard.is_some() {
            break;
        }
        if cancel.is_cancelled() {
            cancelled = true;
            if let Some(p) = pgid {
                cancel.kill_registered_pgid(p);
            }
            break;
        }
        if let Some(dl) = deadline {
            let now = Instant::now();
            if now >= dl {
                timed_out = true;
                if let Some(p) = pgid {
                    cancel.kill_registered_pgid(p);
                }
                break;
            }
            let slice = dl.saturating_duration_since(now).min(Duration::from_millis(100));
            let (g, _) = cvar
                .wait_timeout(guard, slice)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        } else {
            let (g, _) = cvar
                .wait_timeout(guard, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }
    drop(guard);

    let _ = waiter.join();
    if let Some(p) = pgid {
        cancel.unregister_pgid(p);
    }

    let status_res = lock.lock().unwrap_or_else(|e| e.into_inner()).take();
    match status_res {
        Some(Ok(status)) => Ok((Some(status), timed_out, cancelled)),
        Some(Err(e)) => Err(format!("failed waiting on child process: {e}")),
        None => Ok((None, timed_out, cancelled)),
    }
}

#[cfg(not(unix))]
fn wait_child_event_driven(
    mut child: std::process::Child,
    timeout_secs: Option<u64>,
    cancel: &Arc<CancelController>,
) -> Result<(Option<ExitStatus>, bool, bool), String> {
    let deadline = timeout_secs.and_then(|s| Instant::now().checked_add(Duration::from_secs(s)));
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok((Some(status), false, false)),
            Ok(None) => {
                if cancel.is_cancelled() {
                    let _ = child.kill();
                    let status = child.wait().ok();
                    return Ok((status, false, true));
                }
                if let Some(dl) = deadline {
                    if Instant::now() >= dl {
                        let _ = child.kill();
                        let status = child.wait().ok();
                        return Ok((status, true, false));
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed waiting on child process: {e}"));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Formatting, Dry-Run, Receipts & Help
// ---------------------------------------------------------------------------

fn allocate_run_id() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let ts = dur.as_secs();
    let sub_ms = dur.subsec_millis();
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("run-{ts}-{sub_ms:03}-{}-{seq}", std::process::id())
}

fn skipped_item(id: &str, reason: &str) -> RunItemResult {
    RunItemResult {
        id: id.to_string(),
        status: "skipped",
        turns: 0,
        exit_code: 0,
        duration_ms: 0,
        worktree: None,
        branch: None,
        commit: None,
        land_outcome: None,
        log_path: None,
        output: String::new(),
        error: Some(reason.to_string()),
    }
}

fn failed_item(id: &str, started: Instant, err: &str) -> RunItemResult {
    RunItemResult {
        id: id.to_string(),
        status: "failed",
        turns: 0,
        exit_code: 1,
        duration_ms: started.elapsed().as_millis() as u64,
        worktree: None,
        branch: None,
        commit: None,
        land_outcome: None,
        log_path: None,
        output: String::new(),
        error: Some(err.to_string()),
    }
}

fn emit_tasks_dry_run(
    mode: &str,
    task_ids: &[String],
    parallel: usize,
    cfg: &FlowConfig,
    opts: &RunOptions,
) -> Result<u8, String> {
    if opts.json_mode {
        let tasks_json: Vec<String> = task_ids.iter().map(|t| json::escape(t)).collect();
        println!(
            "{{\"dry_run\":true,\"mode\":{},\"target\":{},\"parallel\":{},\"auto_land\":{},\"max_turns\":{},\"tasks\":[{}]}}",
            json::escape(mode),
            json::escape(&cfg.target),
            parallel.min(task_ids.len().max(1)),
            opts.auto_land,
            opts.max_turns.unwrap_or(DEFAULT_MAX_TURNS),
            tasks_json.join(","),
        );
    } else {
        println!(
            "DRY-RUN ({mode}) target={} parallel={} auto_land={} tasks={}",
            cfg.target,
            parallel.min(task_ids.len().max(1)),
            opts.auto_land,
            task_ids.len()
        );
        for (idx, tid) in task_ids.iter().enumerate() {
            println!("  {}. {}", idx + 1, tid);
        }
    }
    Ok(0)
}

fn emit_workflow_dry_run(
    plan: &ExecutionPlan,
    parallel: usize,
    vars: &BTreeMap<String, String>,
    json_mode: bool,
) -> Result<u8, String> {
    if json_mode {
        let waves_json: Vec<String> = plan
            .waves
            .iter()
            .map(|w| {
                let items: Vec<String> = w.iter().map(|s| json::escape(s)).collect();
                format!("[{}]", items.join(","))
            })
            .collect();
        let steps_json: Vec<String> = plan
            .order
            .iter()
            .map(|id| {
                let s = &plan.steps[id];
                let deps: Vec<String> = s.depends_on.iter().map(|d| json::escape(d)).collect();
                format!(
                    "{{\"id\":{},\"depends_on\":[{}],\"task\":{},\"retries\":{},\"check\":{}}}",
                    json::escape(&s.id),
                    deps.join(","),
                    jopt(s.task.as_deref()),
                    s.retries,
                    s.check,
                )
            })
            .collect();
        println!(
            "{{\"dry_run\":true,\"mode\":\"workflow\",\"workflow\":{},\"parallel\":{},\"steps_count\":{},\"waves\":[{}],\"steps\":[{}]}}",
            json::escape(&plan.workflow_name),
            parallel,
            plan.order.len(),
            waves_json.join(","),
            steps_json.join(","),
        );
    } else {
        println!(
            "DRY-RUN workflow '{}' (parallel: {}, steps: {}, waves: {}, vars: {})",
            plan.workflow_name,
            parallel,
            plan.order.len(),
            plan.waves.len(),
            vars.len()
        );
        for (idx, wave) in plan.waves.iter().enumerate() {
            println!("  wave {}: {}", idx + 1, wave.join(", "));
            for id in wave {
                let s = &plan.steps[id];
                let deps = if s.depends_on.is_empty() {
                    "-".to_string()
                } else {
                    s.depends_on.join(",")
                };
                println!(
                    "    - {} (deps: {}, retries: {}{})",
                    s.id,
                    deps,
                    s.retries,
                    s.task
                        .as_deref()
                        .map(|t| format!(", task: {t}"))
                        .unwrap_or_default()
                );
            }
        }
    }
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn format_run_report_json(
    run_id: &str,
    mode: &str,
    ok: bool,
    started_at: &str,
    duration_ms: u64,
    parallel: usize,
    target: Option<&str>,
    receipt_path: &Path,
    items: &[RunItemResult],
) -> String {
    let succeeded = items.iter().filter(|i| i.status == "succeeded").count();
    let failed = items.iter().filter(|i| i.status == "failed").count();
    let skipped = items.iter().filter(|i| i.status == "skipped").count();
    let landed = items
        .iter()
        .filter(|i| {
            matches!(
                i.land_outcome.as_deref(),
                Some("fast_forward" | "merged" | "already_merged")
            )
        })
        .count();

    let items_json: Vec<String> = items
        .iter()
        .map(|it| {
            format!(
                "{{\"id\":{},\"status\":{},\"turns\":{},\"exit_code\":{},\"duration_ms\":{},\"worktree\":{},\"branch\":{},\"commit\":{},\"land_outcome\":{},\"log_path\":{},\"error\":{}}}",
                json::escape(&it.id),
                json::escape(it.status),
                it.turns,
                it.exit_code,
                it.duration_ms,
                jopt(it.worktree.as_deref()),
                jopt(it.branch.as_deref()),
                jopt(it.commit.as_deref()),
                jopt(it.land_outcome.as_deref()),
                jopt(it.log_path.as_deref()),
                jopt(it.error.as_deref()),
            )
        })
        .collect();

    format!(
        "{{\"run_id\":{},\"mode\":{},\"ok\":{},\"started_at\":{},\"duration_ms\":{},\"parallel\":{},\"target\":{},\"receipt_path\":{},\"summary\":{{\"total\":{},\"succeeded\":{},\"failed\":{},\"skipped\":{},\"landed\":{}}},\"items\":[{}]}}",
        json::escape(run_id),
        json::escape(mode),
        ok,
        json::escape(started_at),
        duration_ms,
        parallel,
        jopt(target),
        json::escape(&receipt_path.display().to_string()),
        items.len(),
        succeeded,
        failed,
        skipped,
        landed,
        items_json.join(","),
    )
}

fn emit_run_summary(
    label: &str,
    ok: bool,
    duration_ms: u64,
    receipt_path: &Path,
    items: &[RunItemResult],
    report_json: &str,
    json_mode: bool,
) {
    if json_mode {
        println!("{report_json}");
        return;
    }

    let succeeded = items.iter().filter(|i| i.status == "succeeded").count();
    let failed = items.iter().filter(|i| i.status == "failed").count();
    let skipped = items.iter().filter(|i| i.status == "skipped").count();

    println!(
        "RUN {} ({label}) — {succeeded} succeeded, {failed} failed, {skipped} skipped ({duration_ms} ms)",
        if ok { "OK" } else { "FAILED" }
    );
    for it in items {
        let sha = it.commit.as_deref().map(short_sha).unwrap_or("-");
        let land = it
            .land_outcome
            .as_deref()
            .map(|o| format!(" [{o}]"))
            .unwrap_or_default();
        println!(
            "  {:<20} {:<10} turns={} exit={} {}ms commit={}{}",
            it.id, it.status, it.turns, it.exit_code, it.duration_ms, sha, land
        );
        if let Some(ref err) = it.error {
            println!("    error: {err}");
        }
    }
    println!("  receipt: {}", receipt_path.display());
}

fn jopt(val: Option<&str>) -> String {
    match val {
        Some(s) => json::escape(s),
        None => "null".to_string(),
    }
}

pub(crate) fn print_run_help(surface: FlowSurface) {
    let bin = surface.as_str();
    println!(
        "USAGE:\n\
         \t{bin} run <TASK_ID> [OPTIONS]\n\
         \t{bin} run --tasks <A,B,C> [--parallel <N>] [OPTIONS]\n\
         \t{bin} run --tag <TAG> [--parallel <N>] [--limit <N>] [OPTIONS]\n\
         \t{bin} run --workflow <file.toml> [--parallel <N>] [--var k=v] [--from <step>] [--through <step>] [OPTIONS]\n\
         \n\
         Native zero-dependency runner for single-task loops, parallel CoW worktree worker pools,\n\
         and declarative TOML DAG workflows.\n\
         \n\
         OPTIONS:\n\
         \t-s, --harness <name>   Agent harness for yy invocation (pi|codex|antigravity)\n\
         \t-m, --model <model>    Model id or tier override (e.g. :fast, :pro)\n\
         \t-p, --prompt <text>    Prompt template (supports {{{{task_id}}}}, {{{{worktree}}}}, {{{{vars.k}}}})\n\
         \t--cmd <shell_cmd>      Run custom shell command instead of yy harness\n\
         \t-j, --parallel <N>     Max concurrent workers (default: 4)\n\
         \t--max-turns <N>        Max turns for single-task loop (default: 5)\n\
         \t--timeout <secs>       Per-step / per-turn timeout in seconds\n\
         \t--tasks <A,B,C>        Explicit comma-separated task IDs (repeatable)\n\
         \t--tag <TAG>            Pull ready tasks matching tag from yylo-ledger (yl ready)\n\
         \t--limit <N>            Max tasks to fetch from ledger --tag query\n\
         \t-w, --workflow <file>  Run declarative TOML DAG workflow file\n\
         \t--var <k=v>            Override or pass workflow variable (repeatable)\n\
         \t--from <step>          Run workflow starting from <step> and its dependents\n\
         \t--through <step>       Run workflow up through <step> and its dependencies\n\
         \t--paths <dir1,dir2>    Scope task worktrees with cone-mode sparse-checkout\n\
         \t--base <ref>           Base ref for newly created task worktrees\n\
         \t--land                 Serialize auto-land of finished tasks via in-memory merge-tree\n\
         \t--clean                Remove clean merged worktrees after --land\n\
         \t--no-finish            Do not auto-run task finish after turn completion\n\
         \t--skip-checks          Skip Merkle validation checks during finish/land\n\
         \t--no-hydrate           Skip dependency CoW hydration\n\
         \t--drop-on-fail         Remove failed task worktree (default: keep for inspection)\n\
         \t--continue-on-error    Continue independent tasks/steps after a failure\n\
         \t--dry-run              Validate DAG/tasks and print execution plan without running\n\
         \t--json                 Emit single-line JSON output (-f json)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parse_run_args_rejects_empty_values_and_flag_injection() {
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
        for bad in [
            vec!["T-1", "--cmd="],
            vec!["T-1", "--cmd", "   "],
            vec!["T-1", "--harness=-evil"],
            vec!["T-1", "--model=-evil"],
            vec!["--tag", "-evil"],
            vec!["--tag="],
            vec!["--tasks", "A", "--tasks", ""],
            vec!["--workflow="],
            vec!["--workflow", "a.toml", "--from="],
            vec!["--workflow", "a.toml", "--through", "   "],
        ] {
            assert!(
                parse_run_args(FlowSurface::Task, &s(&bad), false).is_err(),
                "expected error for args {bad:?}"
            );
        }
        // Models starting with `:` (tier aliases like `:fast`) remain valid.
        let ok = parse_run_args(FlowSurface::Task, &s(&["T-1", "-m", ":fast"]), false)
            .unwrap()
            .unwrap();
        assert_eq!(ok.model.as_deref(), Some(":fast"));
    }

    #[test]
    fn pipe_capture_bounds_memory_preserves_utf8_tail_and_respects_idle_grace() {
        // 1. Feed > 1 MiB into bounded tail reader -> capped to MAX_CAPTURED_OUTPUT_BYTES with tail intact.
        let mut payload = "é".repeat(600_000); // 1.2 MB multi-byte UTF-8
        payload.push_str("TAIL_SENTINEL_OK");
        let total_expected = payload.len() as u64;

        let handle =
            spawn_pipe_reader(Some(Cursor::new(payload.into_bytes())), MAX_CAPTURED_OUTPUT_BYTES);
        let (bytes, total) =
            collect_pipe_output(&handle, Duration::from_secs(2), Duration::from_secs(5));
        assert_eq!(total, total_expected);
        assert!(bytes.len() <= MAX_CAPTURED_OUTPUT_BYTES);
        let text = String::from_utf8(bytes).expect("trimmed tail must remain valid UTF-8");
        assert!(text.ends_with("TAIL_SENTINEL_OK"));

        // 2. Simulate leaked grandchild keeping pipe open without EOF -> returns promptly after idle grace.
        struct BlockingReader;
        impl Read for BlockingReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                thread::sleep(Duration::from_secs(10));
                Ok(0)
            }
        }
        let t0 = Instant::now();
        let leaked = spawn_pipe_reader(Some(BlockingReader), 1024);
        let (_b, _tot) =
            collect_pipe_output(&leaked, Duration::from_millis(80), Duration::from_millis(300));
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "leaked pipe reader must not hang: {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn cancel_controller_and_huge_timeout_never_panic_or_signal_self() {
        let _g1 = SignalGuard::install();
        let _g2 = SignalGuard::install();
        let cancel = CancelController::new();

        #[cfg(unix)]
        {
            // Registering invalid pgids (0, 1, own_pgid) must be ignored and never signal self.
            cancel.register_pgid(0);
            cancel.register_pgid(1);
            cancel.register_pgid(own_pgid());
            cancel.kill_registered_pgid(0);
            cancel.kill_registered_pgid(own_pgid());
        }
        cancel.trigger();
        assert!(cancel.is_cancelled());

        // Huge timeout (u64::MAX) must NOT overflow Instant + Duration!
        let fresh_cancel = CancelController::new();
        #[cfg(unix)]
        let child = Command::new("true").spawn().unwrap();
        #[cfg(not(unix))]
        let child = Command::new("cmd").args(["/C", "exit 0"]).spawn().unwrap();
        let (status, timed_out, cancelled) =
            wait_child_event_driven(child, Some(u64::MAX), &fresh_cancel).unwrap();
        assert!(!timed_out);
        assert!(!cancelled);
        assert!(status.unwrap().success());
    }
}
