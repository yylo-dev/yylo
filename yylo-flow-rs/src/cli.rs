use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::config;
use crate::daemon;
use crate::git;
use crate::hydrate;
use crate::json;
use crate::ledger;
use crate::lock;
use crate::merge;
use crate::receipt;
use crate::runner;
use crate::types::{
    FlowConfig, FlowSurface, HydrateOutcome, MergeOutcomeKind, MergeResult, PairwiseConflict,
    RepoContext, TaskLifecycleState, WorktreeInfo, VERSION,
};

const READY_REF_PREFIX: &str = "refs/yylo/ready/";
const CONFLICT_REF_PREFIX: &str = "refs/yylo/conflict/";
const BASE_REF_PREFIX: &str = "refs/yylo/base/";
const MERGED_REF_PREFIX: &str = "refs/yylo/merged/";

/// Entry point for the multi-call `yylo-flow` / `yylo-task` / `yylo-merge` CLI.
pub fn run(argv: &[String]) -> Result<u8, String> {
    let cwd = env::current_dir().map_err(|e| format!("failed to read current directory: {e}"))?;
    run_in_dir(argv, &cwd)
}

fn strip_leading_format_flags<'a>(
    args: &'a [String],
    mut json_mode: bool,
) -> Result<(bool, &'a [String]), String> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--json" => {
                json_mode = true;
                i += 1;
            }
            "-f" | "--format" => {
                let fmt = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value after --format".to_string())?;
                json_mode = parse_format_flag(fmt)?;
                i += 2;
            }
            s if s.starts_with("--format=") => {
                json_mode = parse_format_flag(&s["--format=".len()..])?;
                i += 1;
            }
            s if s.starts_with("-f=") => {
                json_mode = parse_format_flag(&s["-f=".len()..])?;
                i += 1;
            }
            _ => break,
        }
    }
    Ok((json_mode, &args[i..]))
}

pub(crate) fn run_in_dir(argv: &[String], cwd: &Path) -> Result<u8, String> {
    let argv0 = argv.first().map(String::as_str).unwrap_or("yylo-flow");
    let surface = FlowSurface::from_argv0(argv0);
    let raw_args = if argv.len() > 1 { &argv[1..] } else { &[] };
    let (json_mode, args) = strip_leading_format_flags(raw_args, false)?;

    if args.is_empty() {
        print_root_help(surface);
        return Ok(0);
    }

    let first = args[0].as_str();
    match first {
        "-h" | "--help" => {
            print_root_help(surface);
            return Ok(0);
        }
        "-V" | "--version" | "version" => {
            if json_mode {
                println!(
                    "{{\"version\":{},\"surface\":{}}}",
                    json::escape(VERSION),
                    json::escape(surface.as_str())
                );
            } else {
                println!("yylo-flow {VERSION} ({})", surface.as_str());
            }
            return Ok(0);
        }
        "help" => {
            if let Some(sub) = args.get(1) {
                print_subcommand_help(surface, sub)?;
            } else {
                print_root_help(surface);
            }
            return Ok(0);
        }
        _ => {}
    }

    match surface {
        FlowSurface::Task => dispatch_task(surface, first, &args[1..], cwd, json_mode),
        FlowSurface::Merge => dispatch_merge(surface, first, &args[1..], cwd, json_mode),
        FlowSurface::Flow => dispatch_flow(surface, first, &args[1..], cwd, json_mode),
    }
}

fn dispatch_flow(
    surface: FlowSurface,
    cmd: &str,
    rest: &[String],
    cwd: &Path,
    json_mode: bool,
) -> Result<u8, String> {
    match cmd {
        "task" => {
            let (json_mode, rest) = strip_leading_format_flags(rest, json_mode)?;
            let Some(sub) = rest.first().map(String::as_str) else {
                print_root_help(FlowSurface::Task);
                return Ok(0);
            };
            if matches!(sub, "-h" | "--help" | "help") {
                if let Some(target) = rest.get(1) {
                    print_subcommand_help(FlowSurface::Task, target)?;
                } else {
                    print_root_help(FlowSurface::Task);
                }
                return Ok(0);
            }
            dispatch_task(surface, sub, &rest[1..], cwd, json_mode)
        }
        "merge" => {
            let (json_mode, rest) = strip_leading_format_flags(rest, json_mode)?;
            let Some(sub) = rest.first().map(String::as_str) else {
                print_root_help(FlowSurface::Merge);
                return Ok(0);
            };
            if matches!(sub, "-h" | "--help" | "help") {
                if let Some(target) = rest.get(1) {
                    print_subcommand_help(FlowSurface::Merge, target)?;
                } else {
                    print_root_help(FlowSurface::Merge);
                }
                return Ok(0);
            }
            dispatch_merge(surface, sub, &rest[1..], cwd, json_mode)
        }
        "start" => cmd_start(surface, rest, cwd, json_mode),
        "finish" => cmd_finish(surface, rest, cwd, json_mode),
        "run" => runner::cmd_run(surface, rest, cwd, json_mode),
        "status" => cmd_status(surface, rest, cwd, json_mode),
        "land" => cmd_land(surface, rest, cwd, json_mode),
        "review" | "preview" => cmd_review(surface, rest, cwd, json_mode),
        "provenance" => cmd_provenance(surface, rest, cwd, json_mode),
        "clean" | "cleanup" => cmd_clean(surface, rest, cwd, json_mode),
        "doctor" => cmd_doctor(surface, rest, cwd, json_mode),
        _ => Err(format!(
            "unknown command '{cmd}'; run '{} --help' for usage",
            surface.as_str()
        )),
    }
}

fn dispatch_task(
    surface: FlowSurface,
    cmd: &str,
    rest: &[String],
    cwd: &Path,
    json_mode: bool,
) -> Result<u8, String> {
    match cmd {
        "start" => cmd_start(surface, rest, cwd, json_mode),
        "finish" => cmd_finish(surface, rest, cwd, json_mode),
        "run" => runner::cmd_run(surface, rest, cwd, json_mode),
        "status" => cmd_status(surface, rest, cwd, json_mode),
        "provenance" => cmd_provenance(surface, rest, cwd, json_mode),
        "clean" | "cleanup" => cmd_clean(surface, rest, cwd, json_mode),
        "doctor" => cmd_doctor(surface, rest, cwd, json_mode),
        "task" => {
            let (json_mode, rest) = strip_leading_format_flags(rest, json_mode)?;
            if let Some(sub) = rest.first() {
                dispatch_task(surface, sub, &rest[1..], cwd, json_mode)
            } else {
                print_root_help(FlowSurface::Task);
                Ok(0)
            }
        }
        _ => Err(format!(
            "unknown task subcommand '{cmd}'; run '{} --help' for usage",
            surface.as_str()
        )),
    }
}

fn dispatch_merge(
    surface: FlowSurface,
    cmd: &str,
    rest: &[String],
    cwd: &Path,
    json_mode: bool,
) -> Result<u8, String> {
    match cmd {
        "land" => cmd_land(surface, rest, cwd, json_mode),
        "review" | "preview" => cmd_review(surface, rest, cwd, json_mode),
        "provenance" => cmd_provenance(surface, rest, cwd, json_mode),
        "status" => cmd_status(surface, rest, cwd, json_mode),
        "cleanup" | "clean" => cmd_clean(surface, rest, cwd, json_mode),
        "doctor" => cmd_doctor(surface, rest, cwd, json_mode),
        "merge" => {
            let (json_mode, rest) = strip_leading_format_flags(rest, json_mode)?;
            if let Some(sub) = rest.first() {
                dispatch_merge(surface, sub, &rest[1..], cwd, json_mode)
            } else {
                print_root_help(FlowSurface::Merge);
                Ok(0)
            }
        }
        _ => Err(format!(
            "unknown merge subcommand '{cmd}'; run '{} --help' for usage",
            surface.as_str()
        )),
    }
}

// ---------------------------------------------------------------------------
// Command 1: task start <id> [--base <ref>] [--no-hydrate] [--json]
// ---------------------------------------------------------------------------

pub(crate) fn append_sparse_paths(raw: &str, dest: &mut Vec<String>) -> Result<(), String> {
    for piece in raw.split(',') {
        let clean = git::validate_sparse_path(piece)?;
        if !dest.contains(&clean) {
            dest.push(clean);
        }
    }
    Ok(())
}

fn cmd_start(
    surface: FlowSurface,
    args: &[String],
    cwd: &Path,
    initial_json: bool,
) -> Result<u8, String> {
    let mut task_id: Option<String> = None;
    let mut base_ref: Option<String> = None;
    let mut sparse_paths: Vec<String> = Vec::new();
    let mut no_hydrate = false;
    let mut rerere_flag = false;
    let mut no_rerere = false;
    let mut json_mode = initial_json;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                print_subcommand_help(surface, "start")?;
                return Ok(0);
            }
            "--no-hydrate" => no_hydrate = true,
            "--rerere" => rerere_flag = true,
            "--no-rerere" => no_rerere = true,
            "--json" => json_mode = true,
            "-f" | "--format" => {
                i += 1;
                let fmt = args
                    .get(i)
                    .ok_or_else(|| "missing value after --format".to_string())?;
                json_mode = parse_format_flag(fmt)?;
            }
            s if s.starts_with("--format=") => {
                json_mode = parse_format_flag(&s["--format=".len()..])?;
            }
            s if s.starts_with("-f=") => {
                json_mode = parse_format_flag(&s["-f=".len()..])?;
            }
            "--base" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing ref after --base".to_string())?;
                base_ref = Some(val.clone());
            }
            s if s.starts_with("--base=") => {
                base_ref = Some(s["--base=".len()..].to_string());
            }
            "--paths" | "--path" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| format!("missing path list after {a}"))?;
                append_sparse_paths(val, &mut sparse_paths)?;
            }
            s if s.starts_with("--paths=") => {
                append_sparse_paths(&s["--paths=".len()..], &mut sparse_paths)?;
            }
            s if s.starts_with("--path=") => {
                append_sparse_paths(&s["--path=".len()..], &mut sparse_paths)?;
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown flag '{s}' for start"));
            }
            _ => {
                if task_id.is_some() {
                    return Err(format!("unexpected extra argument '{a}' for start"));
                }
                task_id = Some(a.to_string());
            }
        }
        i += 1;
    }

    if rerere_flag && no_rerere {
        return Err("cannot specify both --rerere and --no-rerere".to_string());
    }

    let task_id = task_id.ok_or_else(|| {
        format!(
            "missing <id>; usage: {} start <id> [--base <ref>] [--paths <dir1,dir2>] [--rerere] [--no-hydrate] [--json]",
            surface.as_str()
        )
    })?;

    let ctx = git::discover_repo(cwd)?;
    let cfg = config::load_config(&ctx)?;
    let res = start_task_in_process(
        &ctx,
        &cfg,
        &task_id,
        base_ref.as_deref(),
        &sparse_paths,
        no_hydrate,
        rerere_flag,
        no_rerere,
    )?;

    if json_mode {
        let hydrate_json = format_hydrate_outcomes_json(&res.hydrate_outcomes);
        println!(
            "{{\"task\":{},\"worktree\":{},\"branch\":{},\"base_sha\":{},\"sparse_paths\":{},\"hydrated\":{},\"reused\":{},\"ledger_projected\":{},\"hydrate_results\":{},\"duration_ms\":{}}}",
            json::escape(&res.task_id),
            json::escape(&res.worktree.display().to_string()),
            json::escape(&res.branch),
            json::escape(&res.base_sha),
            jstr_vec(&res.sparse_paths),
            res.hydrated,
            res.reused,
            res.ledger_projected,
            hydrate_json,
            res.duration_ms,
        );
    } else {
        println!(
            "TASK {} {}",
            res.task_id,
            if res.reused { "reused" } else { "started" }
        );
        println!("  worktree: {}", res.worktree.display());
        println!("  branch:   {}", res.branch);
        println!("  base:     {}", short_sha(&res.base_sha));
        if !res.sparse_paths.is_empty() {
            println!("  sparse:   {}", res.sparse_paths.join(", "));
        }
        println!(
            "  hydrated: {} ({} spec(s))",
            if res.hydrated { "yes" } else { "skipped" },
            res.hydrate_outcomes.len()
        );
        println!("  elapsed:  {} ms", res.duration_ms);
    }
    Ok(0)
}

pub(crate) struct StartedTask {
    pub task_id: String,
    pub worktree: PathBuf,
    pub branch: String,
    pub base_sha: String,
    pub sparse_paths: Vec<String>,
    pub hydrated: bool,
    pub reused: bool,
    pub ledger_projected: bool,
    pub hydrate_outcomes: Vec<HydrateOutcome>,
    pub duration_ms: u64,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_task_in_process(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    raw_task_id: &str,
    base_ref: Option<&str>,
    initial_sparse_paths: &[String],
    no_hydrate: bool,
    rerere_flag: bool,
    no_rerere: bool,
) -> Result<StartedTask, String> {
    let task_id = lock::validate_task_id(raw_task_id)?;
    let mut sparse_paths = initial_sparse_paths.to_vec();
    let started = Instant::now();

    let locks_dir = ctx.flow_dir.join("locks");
    lock::create_private_dir_all(&locks_dir)?;
    let _task_lock = lock::acquire_lock(&locks_dir.join(format!("{task_id}.lock")))?;

    let base_sha = resolve_base_sha(ctx, cfg, base_ref)?;
    let branch = merge::task_branch_name(cfg, &task_id);
    let full_branch_ref = format!("refs/heads/{branch}");
    let expected_wt = merge::task_worktree_path(ctx, cfg, &task_id);

    let existing_wts = git::worktree_list(&ctx.git_common_dir)?;
    let matched_wt = find_task_worktree(&existing_wts, &expected_wt, &branch);
    let (wt_path, reused) = match matched_wt {
        Some(wt) if !wt.prunable && wt.path.join(".git").exists() => (wt.path.clone(), true),
        Some(wt) => {
            if git::is_yylo_locked_for_task(wt, &task_id) && !wt.path.exists() {
                let _ = git::worktree_unlock(&ctx.git_common_dir, &wt.path);
            }
            let _ = git::worktree_prune(&ctx.git_common_dir);
            (expected_wt, false)
        }
        None if expected_wt.join(".git").exists() => (expected_wt, true),
        None => (expected_wt, false),
    };

    if !reused {
        let branch_existed_before =
            git::rev_parse(&ctx.git_common_dir, &full_branch_ref)?.is_some();
        if let Some(parent) = wt_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create worktree root {}: {e}",
                    parent.display()
                )
            })?;
        }
        if sparse_paths.is_empty() {
            git::worktree_add(&ctx.git_common_dir, &wt_path, &branch, &base_sha)?;
        } else {
            git::worktree_add_sparse(
                &ctx.git_common_dir,
                &wt_path,
                &branch,
                &base_sha,
                &sparse_paths,
            )?;
        }
        if let Err(e) = git::worktree_lock(&ctx.git_common_dir, &wt_path, &format!("yylo:{task_id}"))
        {
            let _ = git::worktree_remove_force_scratch(&ctx.git_common_dir, &wt_path);
            if wt_path.exists() {
                let _ = lock::remove_dir_all_writable(&wt_path);
            }
            let _ = git::worktree_prune(&ctx.git_common_dir);
            if !branch_existed_before {
                let _ = git::delete_ref(&ctx.git_common_dir, &full_branch_ref);
            }
            return Err(e);
        }
        if let Ok(Some(start_head)) = merge::worktree_head_oid(&wt_path) {
            let _ = merge::set_ref_overwrite(
                &ctx.git_common_dir,
                &merge::base_ref(&task_id),
                &start_head,
            );
        } else {
            let _ = merge::set_ref_overwrite(
                &ctx.git_common_dir,
                &merge::base_ref(&task_id),
                &base_sha,
            );
        }
        let _ = git::delete_ref(&ctx.git_common_dir, &merge::merged_ref(&task_id));
    } else if !sparse_paths.is_empty() {
        git::sparse_checkout_set(&wt_path, &sparse_paths)?;
    } else if let Ok(Some(existing_sparse)) = git::sparse_checkout_dirs(&wt_path) {
        sparse_paths = existing_sparse;
    }

    if rerere_flag {
        git::ensure_shared_rerere(&ctx.git_common_dir, true)?;
    } else if !no_rerere && cfg.enable_rerere {
        let _ = git::ensure_shared_rerere(&ctx.git_common_dir, false);
    }

    let hydrate_outcomes: Vec<HydrateOutcome> = if no_hydrate || cfg.hydrates.is_empty() {
        Vec::new()
    } else {
        hydrate::hydrate_worktree(ctx, cfg, &wt_path)?
    };
    let hydrated = !no_hydrate;

    let ledger_projected =
        ledger::mark_task_status(ctx, &task_id, "in_progress", None).unwrap_or(false);
    let duration_ms = started.elapsed().as_millis() as u64;

    Ok(StartedTask {
        task_id,
        worktree: wt_path,
        branch,
        base_sha,
        sparse_paths,
        hydrated,
        reused,
        ledger_projected,
        hydrate_outcomes,
        duration_ms,
    })
}

fn resolve_base_sha(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    base_opt: Option<&str>,
) -> Result<String, String> {
    if let Some(raw) = base_opt {
        if let Some(oid) = git::rev_parse(&ctx.git_common_dir, raw)? {
            return Ok(oid);
        }
        let normalized = git::normalize_target_ref(raw)?;
        if let Some(oid) = git::rev_parse(&ctx.git_common_dir, &normalized)? {
            return Ok(oid);
        }
        return Err(format!("base ref '{raw}' could not be resolved"));
    }

    git::rev_parse(&ctx.git_common_dir, &cfg.target)?
        .ok_or_else(|| format!("target ref '{}' does not exist", cfg.target))
}

// ---------------------------------------------------------------------------
// Command 2: task finish <id> [--skip-checks] [--json]
// ---------------------------------------------------------------------------

fn cmd_finish(
    surface: FlowSurface,
    args: &[String],
    cwd: &Path,
    initial_json: bool,
) -> Result<u8, String> {
    let mut task_id: Option<String> = None;
    let mut skip_checks = false;
    let mut json_mode = initial_json;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                print_subcommand_help(surface, "finish")?;
                return Ok(0);
            }
            "--skip-checks" => skip_checks = true,
            "--json" => json_mode = true,
            "-f" | "--format" => {
                i += 1;
                let fmt = args
                    .get(i)
                    .ok_or_else(|| "missing value after --format".to_string())?;
                json_mode = parse_format_flag(fmt)?;
            }
            s if s.starts_with("--format=") => {
                json_mode = parse_format_flag(&s["--format=".len()..])?;
            }
            s if s.starts_with("-f=") => {
                json_mode = parse_format_flag(&s["-f=".len()..])?;
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown flag '{s}' for finish"));
            }
            _ => {
                if task_id.is_some() {
                    return Err(format!("unexpected extra argument '{a}' for finish"));
                }
                task_id = Some(a.to_string());
            }
        }
        i += 1;
    }

    let task_id = task_id.ok_or_else(|| {
        format!(
            "missing <id>; usage: {} finish <id> [--skip-checks] [--json]",
            surface.as_str()
        )
    })?;

    let ctx = git::discover_repo(cwd)?;
    let cfg = config::load_config(&ctx)?;

    match finish_task_in_process(&ctx, &cfg, &task_id, skip_checks)? {
        FinishOutcome::Refused {
            task_id,
            worktree,
            reason,
        } => finish_refuse(&task_id, &reason, worktree.as_deref(), json_mode),
        FinishOutcome::ChecksFailed {
            task_id,
            tip,
            risk_level,
            recommended_reviews,
            changed_files_count,
            checks_ran,
            checks_cached,
            checks_failed,
            failure_summary,
            log_path,
            duration_ms,
        } => {
            if json_mode {
                println!(
                    "{{\"task\":{},\"ready\":false,\"tip\":{},\"risk_level\":{},\"recommended_reviews\":{},\"changed_files_count\":{},\"checks_ran\":{},\"checks_cached\":{},\"checks_failed\":{},\"failure_summary\":{},\"log_path\":{},\"duration_ms\":{}}}",
                    json::escape(&task_id),
                    json::escape(&tip),
                    json::escape(risk_level),
                    recommended_reviews,
                    changed_files_count,
                    checks_ran,
                    checks_cached,
                    checks_failed,
                    json::escape(&failure_summary),
                    jopt(log_path.as_deref()),
                    duration_ms,
                );
            } else {
                eprintln!("FAIL task {task_id}: {failure_summary}");
                if let Some(lp) = log_path {
                    eprintln!("  log: {lp}");
                }
            }
            Ok(1)
        }
        FinishOutcome::Ready {
            task_id,
            already_merged,
            tip,
            worktree,
            risk_level,
            recommended_reviews,
            changed_files_count,
            checks_ran,
            checks_cached,
            duration_ms,
        } => {
            if json_mode {
                println!(
                    "{{\"task\":{},\"ready\":true,\"already_merged\":{},\"tip\":{},\"target\":{},\"worktree\":{},\"risk_level\":{},\"recommended_reviews\":{},\"changed_files_count\":{},\"checks_ran\":{},\"checks_cached\":{},\"duration_ms\":{}}}",
                    json::escape(&task_id),
                    already_merged,
                    json::escape(&tip),
                    json::escape(&cfg.target),
                    json::escape(&worktree.display().to_string()),
                    json::escape(risk_level),
                    recommended_reviews,
                    changed_files_count,
                    checks_ran,
                    checks_cached,
                    duration_ms,
                );
            } else {
                println!(
                    "READY {} ({}) risk: {} ({} review(s), {} file(s)) checks: {} ran, {} cached ({} ms)",
                    task_id,
                    short_sha(&tip),
                    risk_level,
                    recommended_reviews,
                    changed_files_count,
                    checks_ran,
                    checks_cached,
                    duration_ms
                );
                if already_merged {
                    println!("  note: commit is already an ancestor of {}", cfg.target);
                }
            }
            Ok(0)
        }
    }
}

pub(crate) enum FinishOutcome {
    Ready {
        task_id: String,
        already_merged: bool,
        tip: String,
        worktree: PathBuf,
        risk_level: &'static str,
        recommended_reviews: usize,
        changed_files_count: usize,
        checks_ran: usize,
        checks_cached: usize,
        duration_ms: u64,
    },
    ChecksFailed {
        task_id: String,
        tip: String,
        risk_level: &'static str,
        recommended_reviews: usize,
        changed_files_count: usize,
        checks_ran: usize,
        checks_cached: usize,
        checks_failed: usize,
        failure_summary: String,
        log_path: Option<String>,
        duration_ms: u64,
    },
    Refused {
        task_id: String,
        worktree: Option<PathBuf>,
        reason: String,
    },
}

pub(crate) fn finish_task_in_process(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    raw_task_id: &str,
    skip_checks: bool,
) -> Result<FinishOutcome, String> {
    let task_id = lock::validate_task_id(raw_task_id)?;
    let started = Instant::now();

    let locks_dir = ctx.flow_dir.join("locks");
    lock::create_private_dir_all(&locks_dir)?;
    let _task_lock = lock::acquire_lock(&locks_dir.join(format!("{task_id}.lock")))?;

    let branch = merge::task_branch_name(cfg, &task_id);
    let expected_wt = merge::task_worktree_path(ctx, cfg, &task_id);
    let worktrees = git::worktree_list(&ctx.git_common_dir)?;
    let wt_path = match find_task_worktree(&worktrees, &expected_wt, &branch) {
        Some(wt) if !wt.prunable && wt.path.exists() => wt.path.clone(),
        _ if expected_wt.join(".git").exists() => expected_wt,
        _ => {
            return Ok(FinishOutcome::Refused {
                task_id: task_id.clone(),
                worktree: None,
                reason: format!(
                    "worktree not found for task '{task_id}' (expected {}); run start first",
                    expected_wt.display()
                ),
            });
        }
    };

    if !git::is_worktree_clean(&wt_path)? {
        return Ok(FinishOutcome::Refused {
            task_id,
            worktree: Some(wt_path.clone()),
            reason: format!(
                "worktree {} has uncommitted changes; commit or discard before finishing",
                wt_path.display()
            ),
        });
    }

    let tip = merge::worktree_head_oid(&wt_path)?
        .ok_or_else(|| format!("unable to resolve HEAD in {}", wt_path.display()))?;

    let target_sha = git::rev_parse(&ctx.git_common_dir, &cfg.target)?
        .ok_or_else(|| format!("target ref '{}' does not exist", cfg.target))?;

    if tip == target_sha {
        return Ok(FinishOutcome::Refused {
            task_id: task_id.clone(),
            worktree: Some(wt_path),
            reason: format!(
                "task '{task_id}' has no commits ahead of target '{}' ({})",
                cfg.target,
                short_sha(&target_sha)
            ),
        });
    }

    let base_ref_sha = git::rev_parse(&ctx.git_common_dir, &merge::base_ref(&task_id))?;
    if let Some(ref base_sha) = base_ref_sha {
        if tip == *base_sha {
            return Ok(FinishOutcome::Refused {
                task_id: task_id.clone(),
                worktree: Some(wt_path),
                reason: format!(
                    "task '{task_id}' has no commits since start (HEAD equals base commit {})",
                    short_sha(base_sha)
                ),
            });
        }
    }

    let already_merged = git::is_ancestor(&ctx.git_common_dir, &tip, &target_sha)?;
    let (risk_level, recommended_reviews, changed_files_count) = match merge::task_changed_files(
        &ctx.git_common_dir,
        &target_sha,
        &tip,
        base_ref_sha.as_deref(),
    ) {
        Ok(files) => {
            let (lvl, reviews) = merge::classify_risk(&files);
            (lvl, reviews, files.len())
        }
        Err(_) => ("standard", 1, 0),
    };

    let (checks_ran, checks_cached) = if skip_checks || cfg.checks.is_empty() {
        (0, 0)
    } else {
        let tip_tree = merge::commit_tree_oid(&ctx.git_common_dir, &tip)?;
        let summary = receipt::run_and_record_checks(
            ctx,
            &wt_path,
            &tip_tree,
            &cfg.checks,
            &task_id,
            false,
        )?;
        if !summary.passed {
            let log_path = summary
                .receipts
                .iter()
                .find(|r| !r.passed && !r.log_path.is_empty())
                .map(|r| r.log_path.clone());
            let failure_summary = summary
                .failure_summary
                .unwrap_or_else(|| "one or more validation checks failed".to_string());
            return Ok(FinishOutcome::ChecksFailed {
                task_id,
                tip,
                risk_level,
                recommended_reviews,
                changed_files_count,
                checks_ran: summary.ran,
                checks_cached: summary.cached,
                checks_failed: summary.failed,
                failure_summary,
                log_path,
                duration_ms: started.elapsed().as_millis() as u64,
            });
        }
        (summary.ran, summary.cached)
    };

    merge::set_ref_overwrite(&ctx.git_common_dir, &merge::ready_ref(&task_id), &tip)?;
    let _ = git::delete_ref(&ctx.git_common_dir, &merge::conflict_ref(&task_id));
    if !already_merged {
        let _ = git::delete_ref(&ctx.git_common_dir, &merge::merged_ref(&task_id));
    }

    daemon::notify_daemon_nonblocking(ctx);

    Ok(FinishOutcome::Ready {
        task_id,
        already_merged,
        tip,
        worktree: wt_path,
        risk_level,
        recommended_reviews,
        changed_files_count,
        checks_ran,
        checks_cached,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

fn finish_refuse(
    task_id: &str,
    msg: &str,
    worktree: Option<&Path>,
    json_mode: bool,
) -> Result<u8, String> {
    if json_mode {
        let wt_str = worktree.map(|p| p.display().to_string());
        println!(
            "{{\"task\":{},\"ready\":false,\"worktree\":{},\"error\":{}}}",
            json::escape(task_id),
            jopt(wt_str.as_deref()),
            json::escape(msg),
        );
        Ok(1)
    } else {
        Err(msg.to_string())
    }
}

// ---------------------------------------------------------------------------
// Command 3: task status [<id>] [--json]  (also merge status)
// ---------------------------------------------------------------------------

struct TaskStatusRow {
    task_id: String,
    state: TaskLifecycleState,
    branch: String,
    head: Option<String>,
    worktree: Option<PathBuf>,
    ready_sha: Option<String>,
    conflict_sha: Option<String>,
    risk_level: &'static str,
    recommended_reviews: usize,
    changed_files_count: usize,
}

fn cmd_status(
    surface: FlowSurface,
    args: &[String],
    cwd: &Path,
    initial_json: bool,
) -> Result<u8, String> {
    let mut filter_id: Option<String> = None;
    let mut check_conflicts = false;
    let mut json_mode = initial_json;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                print_subcommand_help(surface, "status")?;
                return Ok(0);
            }
            "--conflicts" => check_conflicts = true,
            "--json" => json_mode = true,
            "-f" | "--format" => {
                i += 1;
                let fmt = args
                    .get(i)
                    .ok_or_else(|| "missing value after --format".to_string())?;
                json_mode = parse_format_flag(fmt)?;
            }
            s if s.starts_with("--format=") => {
                json_mode = parse_format_flag(&s["--format=".len()..])?;
            }
            s if s.starts_with("-f=") => {
                json_mode = parse_format_flag(&s["-f=".len()..])?;
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown flag '{s}' for status"));
            }
            _ => {
                if filter_id.is_some() {
                    return Err(format!("unexpected extra argument '{a}' for status"));
                }
                filter_id = Some(lock::validate_task_id(a)?);
            }
        }
        i += 1;
    }

    let ctx = git::discover_repo(cwd)?;
    let cfg = config::load_config(&ctx)?;
    let target_sha = git::rev_parse(&ctx.git_common_dir, &cfg.target)?;

    let rows = collect_task_statuses(&ctx, &cfg, target_sha.as_deref(), filter_id.as_deref())?;

    struct ConflictRadarReport {
        conflicts: Vec<PairwiseConflict>,
        scanned: usize,
        total_active: usize,
        truncated: bool,
    }

    let radar_report: Option<ConflictRadarReport> = if check_conflicts {
        let source_rows = if filter_id.is_some() {
            collect_task_statuses(&ctx, &cfg, target_sha.as_deref(), None)?
        } else {
            Vec::new()
        };
        let active_source: &[TaskStatusRow] = if filter_id.is_some() {
            &source_rows
        } else {
            &rows
        };
        let active_pairs: Vec<(String, String)> = active_source
            .iter()
            .filter(|r| {
                matches!(
                    r.state,
                    TaskLifecycleState::Working
                        | TaskLifecycleState::Ready
                        | TaskLifecycleState::Conflict
                )
            })
            .filter_map(|r| r.head.as_ref().map(|h| (r.task_id.clone(), h.clone())))
            .collect();

        if let Some(ref fid) = filter_id {
            let total_active = active_pairs.len();
            if let Some((_, target_tip)) = active_pairs.iter().find(|(id, _)| id == fid) {
                let peers: Vec<(String, String)> = active_pairs
                    .iter()
                    .filter(|(id, _)| id != fid)
                    .cloned()
                    .collect();
                let scanned_peers = peers.len().min(merge::MAX_CONFLICT_RADAR_TASKS);
                let truncated = peers.len() > merge::MAX_CONFLICT_RADAR_TASKS;
                let detected = merge::detect_conflicts_for_task(
                    &ctx.git_common_dir,
                    fid,
                    target_tip,
                    &peers,
                )?;
                Some(ConflictRadarReport {
                    conflicts: detected,
                    scanned: scanned_peers + 1,
                    total_active,
                    truncated,
                })
            } else {
                Some(ConflictRadarReport {
                    conflicts: Vec::new(),
                    scanned: 0,
                    total_active,
                    truncated: false,
                })
            }
        } else {
            let total_active = active_pairs.len();
            let scanned = total_active.min(merge::MAX_CONFLICT_RADAR_TASKS);
            let truncated = total_active > merge::MAX_CONFLICT_RADAR_TASKS;
            let detected = merge::detect_pairwise_conflicts(&ctx.git_common_dir, &active_pairs)?;
            Some(ConflictRadarReport {
                conflicts: detected,
                scanned,
                total_active,
                truncated,
            })
        }
    } else {
        None
    };

    if json_mode {
        if let Some(_single_id) = filter_id {
            let row = rows
                .first()
                .expect("single-task status always returns 1 row");
            if let Some(ref radar) = radar_report {
                println!(
                    "{{\"target\":{},\"target_sha\":{},\"task\":{},\"conflicts\":{},\"conflicts_scanned\":{},\"conflicts_total_active\":{},\"conflicts_truncated\":{}}}",
                    json::escape(&cfg.target),
                    jopt(target_sha.as_deref()),
                    format_status_row_json(row),
                    format_pairwise_conflicts_json(&radar.conflicts),
                    radar.scanned,
                    radar.total_active,
                    radar.truncated,
                );
            } else {
                println!(
                    "{{\"target\":{},\"target_sha\":{},\"task\":{}}}",
                    json::escape(&cfg.target),
                    jopt(target_sha.as_deref()),
                    format_status_row_json(row),
                );
            }
        } else {
            let items: Vec<String> = rows.iter().map(format_status_row_json).collect();
            if let Some(ref radar) = radar_report {
                println!(
                    "{{\"target\":{},\"target_sha\":{},\"count\":{},\"tasks\":[{}],\"conflicts\":{},\"conflicts_scanned\":{},\"conflicts_total_active\":{},\"conflicts_truncated\":{}}}",
                    json::escape(&cfg.target),
                    jopt(target_sha.as_deref()),
                    rows.len(),
                    items.join(","),
                    format_pairwise_conflicts_json(&radar.conflicts),
                    radar.scanned,
                    radar.total_active,
                    radar.truncated,
                );
            } else {
                println!(
                    "{{\"target\":{},\"target_sha\":{},\"count\":{},\"tasks\":[{}]}}",
                    json::escape(&cfg.target),
                    jopt(target_sha.as_deref()),
                    rows.len(),
                    items.join(","),
                );
            }
        }
    } else if rows.is_empty() {
        println!(
            "No active tasks (target: {} {})",
            cfg.target,
            target_sha.as_deref().map(short_sha).unwrap_or("missing")
        );
        if let Some(ref radar) = radar_report {
            print_pairwise_conflicts_text(
                &radar.conflicts,
                radar.scanned,
                radar.total_active,
                radar.truncated,
            );
        }
    } else {
        println!(
            "TARGET {} ({})",
            cfg.target,
            target_sha.as_deref().map(short_sha).unwrap_or("missing")
        );
        println!(
            "{:<20} {:<10} {:<10} {:<12} WORKTREE",
            "TASK", "STATE", "RISK", "HEAD"
        );
        for row in &rows {
            let head_col = row.head.as_deref().map(short_sha).unwrap_or("-");
            let wt_col = row
                .worktree
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "-".to_string());
            println!(
                "{:<20} {:<10} {:<10} {:<12} {}",
                row.task_id,
                row.state.as_str(),
                row.risk_level,
                head_col,
                wt_col
            );
        }
        if let Some(ref radar) = radar_report {
            print_pairwise_conflicts_text(
                &radar.conflicts,
                radar.scanned,
                radar.total_active,
                radar.truncated,
            );
        }
    }
    Ok(0)
}

fn format_pairwise_conflicts_json(conflicts: &[PairwiseConflict]) -> String {
    let items: Vec<String> = conflicts
        .iter()
        .map(|c| {
            format!(
                "{{\"task_a\":{},\"task_b\":{},\"files\":{}}}",
                json::escape(&c.task_a),
                json::escape(&c.task_b),
                jstr_vec(&c.files),
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn print_pairwise_conflicts_text(
    conflicts: &[PairwiseConflict],
    scanned_active: usize,
    total_active: usize,
    truncated: bool,
) {
    if conflicts.is_empty() {
        println!("CONFLICTS: none detected across {scanned_active} active task(s)");
    } else {
        println!(
            "CONFLICTS ({} pair(s) across {scanned_active} active task(s)):",
            conflicts.len()
        );
        for c in conflicts {
            println!("  {} <-> {}: {}", c.task_a, c.task_b, c.files.join(", "));
        }
    }
    if truncated {
        let skipped = total_active.saturating_sub(scanned_active);
        println!(
            "WARNING: conflict radar capped at {scanned_active} of {total_active} active task(s) ({skipped} not scanned)"
        );
    }
}

fn collect_task_statuses(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    target_sha: Option<&str>,
    filter_id: Option<&str>,
) -> Result<Vec<TaskStatusRow>, String> {
    let worktrees = git::worktree_list(&ctx.git_common_dir)?;
    let ready_map: BTreeMap<String, String> =
        git::list_refs_prefix(&ctx.git_common_dir, READY_REF_PREFIX)?
            .into_iter()
            .filter_map(|(r, oid)| r.strip_prefix(READY_REF_PREFIX).map(|id| (id.to_string(), oid)))
            .collect();
    let conflict_map: BTreeMap<String, String> =
        git::list_refs_prefix(&ctx.git_common_dir, CONFLICT_REF_PREFIX)?
            .into_iter()
            .filter_map(|(r, oid)| {
                r.strip_prefix(CONFLICT_REF_PREFIX)
                    .map(|id| (id.to_string(), oid))
            })
            .collect();
    let base_map: BTreeMap<String, String> =
        git::list_refs_prefix(&ctx.git_common_dir, BASE_REF_PREFIX)?
            .into_iter()
            .filter_map(|(r, oid)| {
                r.strip_prefix(BASE_REF_PREFIX)
                    .map(|id| (id.to_string(), oid))
            })
            .collect();
    let merged_map: BTreeMap<String, String> =
        git::list_refs_prefix(&ctx.git_common_dir, MERGED_REF_PREFIX)?
            .into_iter()
            .filter_map(|(r, oid)| {
                r.strip_prefix(MERGED_REF_PREFIX)
                    .map(|id| (id.to_string(), oid))
            })
            .collect();

    let branch_ref_prefix = format!("refs/heads/{}", cfg.branch_prefix);
    let branch_map: BTreeMap<String, String> =
        git::list_refs_prefix(&ctx.git_common_dir, &branch_ref_prefix)?
            .into_iter()
            .filter_map(|(r, oid)| {
                r.strip_prefix(&branch_ref_prefix)
                    .map(|id| (id.to_string(), oid))
            })
            .collect();

    let project_wt_dir = git::canonical_or_raw(&merge::project_worktree_dir(ctx, cfg));
    let mut wt_by_task: BTreeMap<String, &WorktreeInfo> = BTreeMap::new();
    for wt in &worktrees {
        if wt.prunable || !wt.path.exists() {
            continue;
        }
        if let Some(ref b) = wt.branch {
            if let Some(id) = b.strip_prefix(&branch_ref_prefix) {
                wt_by_task.insert(id.to_string(), wt);
                continue;
            }
            if let Some(id) = b.strip_prefix(&cfg.branch_prefix) {
                wt_by_task.insert(id.to_string(), wt);
                continue;
            }
        }
        let canon_wt = git::canonical_or_raw(&wt.path);
        if let Ok(rel) = canon_wt.strip_prefix(&project_wt_dir) {
            if let Some(id) = rel.to_str() {
                if !id.is_empty() && !id.contains('/') && !id.contains('\\') {
                    wt_by_task.insert(id.to_string(), wt);
                }
            }
        }
    }

    let mut task_ids: BTreeSet<String> = BTreeSet::new();
    if let Some(id) = filter_id {
        task_ids.insert(id.to_string());
    } else {
        for id in ready_map.keys() {
            task_ids.insert(id.clone());
        }
        for id in conflict_map.keys() {
            task_ids.insert(id.clone());
        }
        for id in wt_by_task.keys() {
            task_ids.insert(id.clone());
        }
        for id in branch_map.keys() {
            task_ids.insert(id.clone());
        }
    }

    let mut rows = Vec::with_capacity(task_ids.len());
    for task_id in task_ids {
        let branch = merge::task_branch_name(cfg, &task_id);
        let ready_sha = ready_map.get(&task_id).cloned();
        let conflict_sha = conflict_map.get(&task_id).cloned();
        let base_sha = base_map.get(&task_id).cloned();
        let merged_sha = merged_map.get(&task_id).cloned();
        let wt = wt_by_task.get(&task_id).copied();
        let branch_sha = branch_map.get(&task_id).cloned();

        let head = ready_sha
            .clone()
            .or_else(|| conflict_sha.clone())
            .or_else(|| wt.map(|w| w.head.clone()))
            .or(branch_sha);

        let state = if conflict_sha.is_some() {
            TaskLifecycleState::Conflict
        } else if let Some(ref r_sha) = ready_sha {
            if let Some(t_sha) = target_sha {
                if git::is_ancestor(&ctx.git_common_dir, r_sha, t_sha)? {
                    TaskLifecycleState::Merged
                } else {
                    TaskLifecycleState::Ready
                }
            } else {
                TaskLifecycleState::Ready
            }
        } else if let Some(ref h_sha) = head {
            if let Some(t_sha) = target_sha {
                if merged_sha.is_some()
                    && git::is_ancestor(&ctx.git_common_dir, h_sha, t_sha)?
                {
                    TaskLifecycleState::Merged
                } else if base_sha.as_deref() == Some(h_sha.as_str()) {
                    // Freshly started worktree with 0 new commits remains Working even if target moved.
                    TaskLifecycleState::Working
                } else if h_sha != t_sha
                    && git::is_ancestor(&ctx.git_common_dir, h_sha, t_sha)?
                {
                    TaskLifecycleState::Merged
                } else {
                    TaskLifecycleState::Working
                }
            } else {
                TaskLifecycleState::Working
            }
        } else {
            TaskLifecycleState::Unstarted
        };

        let (risk_level, recommended_reviews, changed_files_count) = match (&head, target_sha) {
            (Some(h_sha), Some(t_sha)) if state != TaskLifecycleState::Unstarted => {
                let files_res = if state == TaskLifecycleState::Merged {
                    match base_sha.as_deref() {
                        Some(b_sha) if b_sha != h_sha.as_str() => {
                            git::changed_files(&ctx.git_common_dir, b_sha, h_sha)
                        }
                        _ => Ok(Vec::new()),
                    }
                } else {
                    merge::task_changed_files(
                        &ctx.git_common_dir,
                        t_sha,
                        h_sha,
                        base_sha.as_deref(),
                    )
                };
                match files_res {
                    Ok(files) => {
                        let (lvl, reviews) = merge::classify_risk(&files);
                        (lvl, reviews, files.len())
                    }
                    Err(_) => ("standard", 1, 0),
                }
            }
            _ => ("none", 0, 0),
        };

        rows.push(TaskStatusRow {
            task_id,
            state,
            branch,
            head,
            worktree: wt.map(|w| w.path.clone()),
            ready_sha,
            conflict_sha,
            risk_level,
            recommended_reviews,
            changed_files_count,
        });
    }

    Ok(rows)
}

fn format_status_row_json(row: &TaskStatusRow) -> String {
    let wt_str = row.worktree.as_ref().map(|p| p.display().to_string());
    format!(
        "{{\"task\":{},\"state\":{},\"branch\":{},\"head\":{},\"worktree\":{},\"ready_sha\":{},\"conflict_sha\":{},\"risk_level\":{},\"recommended_reviews\":{},\"changed_files_count\":{}}}",
        json::escape(&row.task_id),
        json::escape(row.state.as_str()),
        json::escape(&row.branch),
        jopt(row.head.as_deref()),
        jopt(wt_str.as_deref()),
        jopt(row.ready_sha.as_deref()),
        jopt(row.conflict_sha.as_deref()),
        json::escape(row.risk_level),
        row.recommended_reviews,
        row.changed_files_count,
    )
}

// ---------------------------------------------------------------------------
// Command 3b: merge review <id> [--stat] [--json] (alias merge preview)
// ---------------------------------------------------------------------------

fn cmd_review(
    surface: FlowSurface,
    args: &[String],
    cwd: &Path,
    initial_json: bool,
) -> Result<u8, String> {
    let mut task_id: Option<String> = None;
    let mut stat = false;
    let mut json_mode = initial_json;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                print_subcommand_help(surface, "review")?;
                return Ok(0);
            }
            "--stat" => stat = true,
            "--json" => json_mode = true,
            "-f" | "--format" => {
                i += 1;
                let fmt = args
                    .get(i)
                    .ok_or_else(|| "missing value after --format".to_string())?;
                json_mode = parse_format_flag(fmt)?;
            }
            s if s.starts_with("--format=") => {
                json_mode = parse_format_flag(&s["--format=".len()..])?;
            }
            s if s.starts_with("-f=") => {
                json_mode = parse_format_flag(&s["-f=".len()..])?;
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown flag '{s}' for review"));
            }
            _ => {
                if task_id.is_some() {
                    return Err(format!("unexpected extra argument '{a}' for review"));
                }
                task_id = Some(a.to_string());
            }
        }
        i += 1;
    }

    let task_id = task_id.ok_or_else(|| {
        format!(
            "missing <id>; usage: {} review <id> [--stat] [--json]",
            surface.as_str()
        )
    })?;
    let task_id = lock::validate_task_id(&task_id)?;

    let ctx = git::discover_repo(cwd)?;
    let cfg = config::load_config(&ctx)?;

    let target_sha = git::rev_parse(&ctx.git_common_dir, &cfg.target)?
        .ok_or_else(|| format!("target ref '{}' does not exist", cfg.target))?;
    let tip = merge::resolve_task_tip(&ctx, &cfg, &task_id)?.ok_or_else(|| {
        format!(
            "no ready ref ({}) or branch ({}) found for task {task_id}",
            merge::ready_ref(&task_id),
            merge::task_branch_name(&cfg, &task_id)
        )
    })?;

    match git::merge_tree_write_tree(&ctx.git_common_dir, &target_sha, &tip)? {
        Ok(merged_tree) => {
            let changed = git::changed_files(&ctx.git_common_dir, &target_sha, &merged_tree)?;
            let (risk_level, recommended_reviews) = merge::classify_risk(&changed);
            let diff_bytes = git::diff_trees(&ctx.git_common_dir, &target_sha, &merged_tree, stat)?;
            if json_mode {
                let diff_text = String::from_utf8_lossy(&diff_bytes);
                println!(
                    "{{\"task\":{},\"target\":{},\"target_sha\":{},\"tip\":{},\"merged_tree\":{},\"outcome\":\"clean\",\"risk_level\":{},\"recommended_reviews\":{},\"changed_files_count\":{},\"files\":{},\"stat\":{},\"diff\":{}}}",
                    json::escape(&task_id),
                    json::escape(&cfg.target),
                    json::escape(&target_sha),
                    json::escape(&tip),
                    json::escape(&merged_tree),
                    json::escape(risk_level),
                    recommended_reviews,
                    changed.len(),
                    jstr_vec(&changed),
                    stat,
                    json::escape(&diff_text),
                );
            } else {
                let mut stdout = io::stdout().lock();
                stdout
                    .write_all(&diff_bytes)
                    .map_err(|e| format!("failed to write diff to stdout: {e}"))?;
            }
            Ok(0)
        }
        Err(conflicts) => {
            if json_mode {
                println!(
                    "{{\"task\":{},\"target\":{},\"target_sha\":{},\"tip\":{},\"outcome\":\"conflict\",\"files\":{}}}",
                    json::escape(&task_id),
                    json::escape(&cfg.target),
                    json::escape(&target_sha),
                    json::escape(&tip),
                    jstr_vec(&conflicts),
                );
            } else {
                eprintln!(
                    "CONFLICT reviewing task {} against {} ({} file(s)):",
                    task_id,
                    cfg.target,
                    conflicts.len()
                );
                for f in &conflicts {
                    eprintln!("  - {f}");
                }
            }
            Ok(1)
        }
    }
}

// ---------------------------------------------------------------------------
// Command 3c: task provenance <task_id|commit> [--json] (also merge provenance)
// ---------------------------------------------------------------------------

fn cmd_provenance(
    surface: FlowSurface,
    args: &[String],
    cwd: &Path,
    initial_json: bool,
) -> Result<u8, String> {
    let mut query: Option<String> = None;
    let mut json_mode = initial_json;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                print_subcommand_help(surface, "provenance")?;
                return Ok(0);
            }
            "--json" => json_mode = true,
            "-f" | "--format" => {
                i += 1;
                let fmt = args
                    .get(i)
                    .ok_or_else(|| "missing value after --format".to_string())?;
                json_mode = parse_format_flag(fmt)?;
            }
            s if s.starts_with("--format=") => {
                json_mode = parse_format_flag(&s["--format=".len()..])?;
            }
            s if s.starts_with("-f=") => {
                json_mode = parse_format_flag(&s["-f=".len()..])?;
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown flag '{s}' for provenance"));
            }
            _ => {
                if query.is_some() {
                    return Err(format!("unexpected extra argument '{a}' for provenance"));
                }
                query = Some(a.to_string());
            }
        }
        i += 1;
    }

    let query = query.ok_or_else(|| {
        format!(
            "missing <task_id|commit>; usage: {} provenance <task_id|commit> [--json]",
            surface.as_str()
        )
    })?;

    let ctx = git::discover_repo(cwd)?;
    let cfg = config::load_config(&ctx)?;

    let commit_sha = resolve_provenance_commit(&ctx, &cfg, &query)?
        .ok_or_else(|| format!("could not resolve task or commit '{query}'"))?;

    match git::read_provenance_note(&ctx.git_common_dir, &commit_sha)? {
        Some(note) => {
            let trimmed = note.trim();
            if json_mode {
                if !trimmed.contains('\n')
                    && !trimmed.contains('\r')
                    && json::is_valid_json_object(trimmed)
                {
                    println!(
                        "{{\"query\":{},\"commit\":{},\"found\":true,\"provenance\":{}}}",
                        json::escape(&query),
                        json::escape(&commit_sha),
                        trimmed,
                    );
                } else {
                    println!(
                        "{{\"query\":{},\"commit\":{},\"found\":true,\"provenance\":null,\"raw\":{}}}",
                        json::escape(&query),
                        json::escape(&commit_sha),
                        json::escape(trimmed),
                    );
                }
            } else {
                println!("PROVENANCE {}", short_sha(&commit_sha));
                println!("  commit:      {commit_sha}");
                if let Some(tid) = json::extract_string_field(trimmed, "task_id") {
                    println!("  task_id:     {tid}");
                    if let Some(target) = json::extract_string_field(trimmed, "target") {
                        println!("  target:      {target}");
                    }
                    if let Some(outcome) = json::extract_string_field(trimmed, "outcome") {
                        println!("  outcome:     {outcome}");
                    }
                    if let Some(risk) = json::extract_string_field(trimmed, "risk_level") {
                        println!("  risk_level:  {risk}");
                    }
                    if let Some(changed) = json::extract_u64_field(trimmed, "changed_files_count") {
                        println!("  changed:     {changed} file(s)");
                    }
                    let ran = json::extract_u64_field(trimmed, "checks_ran").unwrap_or(0);
                    let cached = json::extract_u64_field(trimmed, "checks_cached").unwrap_or(0);
                    println!("  checks:      {ran} ran, {cached} cached");
                    if let Some(landed_at) = json::extract_string_field(trimmed, "landed_at") {
                        println!("  landed_at:   {landed_at}");
                    }
                } else {
                    println!("  note:        {trimmed}");
                }
            }
            Ok(0)
        }
        None => {
            if json_mode {
                println!(
                    "{{\"query\":{},\"commit\":{},\"found\":false,\"provenance\":null}}",
                    json::escape(&query),
                    json::escape(&commit_sha),
                );
            } else {
                eprintln!(
                    "No provenance note found for {} ({})",
                    query,
                    short_sha(&commit_sha)
                );
            }
            Ok(1)
        }
    }
}

fn resolve_provenance_commit(
    ctx: &RepoContext,
    cfg: &FlowConfig,
    query: &str,
) -> Result<Option<String>, String> {
    if let Ok(valid_id) = lock::validate_task_id(query) {
        if let Some(oid) = git::rev_parse(&ctx.git_common_dir, &merge::merged_ref(&valid_id))? {
            return Ok(Some(oid));
        }
    }
    // Peel commits/annotated tags/short SHAs to the underlying commit OID where notes attach.
    if let Ok(Some(oid)) = git::rev_parse(&ctx.git_common_dir, &format!("{query}^{{commit}}")) {
        return Ok(Some(oid));
    }
    if let Some(oid) = git::rev_parse(&ctx.git_common_dir, query)? {
        return Ok(Some(oid));
    }
    if let Ok(valid_id) = lock::validate_task_id(query) {
        if let Some(oid) = merge::resolve_task_tip(ctx, cfg, &valid_id)? {
            return Ok(Some(oid));
        }
        // Fallback: scan refs/notes/yylo/provenance when branch & refs/yylo/merged/<id> were deleted.
        if let Some(oid) = git::find_commit_by_provenance_task_id(&ctx.git_common_dir, &valid_id)? {
            return Ok(Some(oid));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Command 4: merge land [<id> | --all | --daemon | --daemon-once] [--clean] [--skip-checks] [--json]
// ---------------------------------------------------------------------------

fn cmd_land(
    surface: FlowSurface,
    args: &[String],
    cwd: &Path,
    initial_json: bool,
) -> Result<u8, String> {
    let mut task_id: Option<String> = None;
    let mut all = false;
    let mut daemon_mode = false;
    let mut daemon_once = false;
    let mut force_clean = false;
    let mut skip_checks = false;
    let mut json_mode = initial_json;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                print_subcommand_help(surface, "land")?;
                return Ok(0);
            }
            "--all" => all = true,
            "--daemon" => daemon_mode = true,
            "--daemon-once" => daemon_once = true,
            "--clean" => force_clean = true,
            "--skip-checks" => skip_checks = true,
            "--json" => json_mode = true,
            "-f" | "--format" => {
                i += 1;
                let fmt = args
                    .get(i)
                    .ok_or_else(|| "missing value after --format".to_string())?;
                json_mode = parse_format_flag(fmt)?;
            }
            s if s.starts_with("--format=") => {
                json_mode = parse_format_flag(&s["--format=".len()..])?;
            }
            s if s.starts_with("-f=") => {
                json_mode = parse_format_flag(&s["-f=".len()..])?;
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown flag '{s}' for land"));
            }
            _ => {
                if task_id.is_some() {
                    return Err(format!("unexpected extra argument '{a}' for land"));
                }
                task_id = Some(a.to_string());
            }
        }
        i += 1;
    }

    let mode_count = usize::from(task_id.is_some())
        + usize::from(all)
        + usize::from(daemon_mode)
        + usize::from(daemon_once);
    if mode_count == 0 {
        return Err(format!(
            "specify <id>, --all, --daemon, or --daemon-once; run '{} land --help'",
            surface.as_str()
        ));
    }
    if mode_count > 1 {
        return Err("choose exactly one of <id>, --all, --daemon, or --daemon-once".to_string());
    }

    let ctx = git::discover_repo(cwd)?;
    let cfg = config::load_config(&ctx)?;

    if daemon_mode {
        return daemon::run_daemon(&ctx, &cfg, false, skip_checks, force_clean);
    }

    if daemon_once {
        let results = daemon::drain_ready_speculative(&ctx, &cfg, skip_checks, force_clean)?;
        return emit_batch_land_results("daemon_once", &cfg.target, &results, json_mode);
    }

    if all {
        let results = merge::land_all_ready(&ctx, &cfg, skip_checks, force_clean)?;
        return emit_batch_land_results("all", &cfg.target, &results, json_mode);
    }

    let id = task_id.expect("checked mode_count == 1");
    let res = merge::land_task(&ctx, &cfg, &id, skip_checks, force_clean)?;
    if json_mode {
        println!("{}", format_merge_result_json(&res));
    } else {
        print_merge_result_line(&res);
    }
    Ok(if is_healthy_outcome(res.outcome) { 0 } else { 1 })
}

fn is_healthy_outcome(outcome: MergeOutcomeKind) -> bool {
    matches!(
        outcome,
        MergeOutcomeKind::FastForward | MergeOutcomeKind::Merged | MergeOutcomeKind::AlreadyMerged
    )
}

fn emit_batch_land_results(
    mode: &str,
    target: &str,
    results: &[MergeResult],
    json_mode: bool,
) -> Result<u8, String> {
    let landed = results
        .iter()
        .filter(|r| is_healthy_outcome(r.outcome))
        .count();
    let failed = results.len() - landed;

    if json_mode {
        let items: Vec<String> = results.iter().map(format_merge_result_json).collect();
        println!(
            "{{\"mode\":{},\"target\":{},\"count\":{},\"landed\":{},\"failed\":{},\"results\":[{}]}}",
            json::escape(mode),
            json::escape(target),
            results.len(),
            landed,
            failed,
            items.join(","),
        );
    } else if results.is_empty() {
        println!("No ready tasks to land into {target}");
    } else {
        for r in results {
            print_merge_result_line(r);
        }
        println!("Summary: {landed} landed, {failed} failed (target {target})");
    }

    Ok(if failed == 0 { 0 } else { 1 })
}

fn print_merge_result_line(res: &MergeResult) {
    let sha = res.commit.as_deref().map(short_sha).unwrap_or("-");
    println!(
        "{:<20} {:<14} {} (checks: {} ran, {} cached{}{})",
        res.task_id,
        res.outcome.as_str(),
        sha,
        res.checks_ran,
        res.checks_cached,
        if res.ledger_projected { ", projected" } else { "" },
        if res.cleaned { ", cleaned" } else { "" },
    );
    if !res.conflicts.is_empty() {
        println!("  conflicts: {}", res.conflicts.join(", "));
    }
    if let Some(ref detail) = res.detail {
        println!("  detail:    {detail}");
    }
}

fn format_merge_result_json(res: &MergeResult) -> String {
    format!(
        "{{\"task\":{},\"outcome\":{},\"target\":{},\"commit\":{},\"conflicts\":{},\"checks_ran\":{},\"checks_cached\":{},\"ledger_projected\":{},\"cleaned\":{},\"detail\":{}}}",
        json::escape(&res.task_id),
        json::escape(res.outcome.as_str()),
        json::escape(&res.target),
        jopt(res.commit.as_deref()),
        jstr_vec(&res.conflicts),
        res.checks_ran,
        res.checks_cached,
        res.ledger_projected,
        res.cleaned,
        jopt(res.detail.as_deref()),
    )
}

// ---------------------------------------------------------------------------
// Command 5: task clean [<id> | --all] [--apply] [--dry-run] [--json]  (also merge cleanup)
// ---------------------------------------------------------------------------

struct CleanEntry {
    task_id: String,
    worktree: PathBuf,
    action: &'static str,
    reason: Option<String>,
}

fn cmd_clean(
    surface: FlowSurface,
    args: &[String],
    cwd: &Path,
    initial_json: bool,
) -> Result<u8, String> {
    let mut task_id: Option<String> = None;
    let mut all = false;
    let mut apply = false;
    let mut explicit_dry_run = false;
    let mut json_mode = initial_json;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                print_subcommand_help(surface, "clean")?;
                return Ok(0);
            }
            "--all" => all = true,
            "--apply" => apply = true,
            "--dry-run" => explicit_dry_run = true,
            "--json" => json_mode = true,
            "-f" | "--format" => {
                i += 1;
                let fmt = args
                    .get(i)
                    .ok_or_else(|| "missing value after --format".to_string())?;
                json_mode = parse_format_flag(fmt)?;
            }
            s if s.starts_with("--format=") => {
                json_mode = parse_format_flag(&s["--format=".len()..])?;
            }
            s if s.starts_with("-f=") => {
                json_mode = parse_format_flag(&s["-f=".len()..])?;
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown flag '{s}' for clean"));
            }
            _ => {
                if task_id.is_some() {
                    return Err(format!("unexpected extra argument '{a}' for clean"));
                }
                task_id = Some(lock::validate_task_id(a)?);
            }
        }
        i += 1;
    }

    if apply && explicit_dry_run {
        return Err("cannot specify both --apply and --dry-run".to_string());
    }
    if task_id.is_some() && all {
        return Err("choose exactly one of <id> or --all".to_string());
    }
    if task_id.is_none() && !all {
        return Err(format!(
            "specify <id> or --all; usage: {} clean [<id> | --all] [--apply | --dry-run] [--json]",
            surface.as_str()
        ));
    }

    let ctx = git::discover_repo(cwd)?;
    let cfg = config::load_config(&ctx)?;
    let target_sha = git::rev_parse(&ctx.git_common_dir, &cfg.target)?
        .ok_or_else(|| format!("target ref '{}' does not exist", cfg.target))?;

    let worktrees = git::worktree_list(&ctx.git_common_dir)?;
    let branch_ref_prefix = format!("refs/heads/{}", cfg.branch_prefix);
    let project_wt_dir = git::canonical_or_raw(&merge::project_worktree_dir(&ctx, &cfg));
    let locks_dir = ctx.flow_dir.join("locks");
    lock::create_private_dir_all(&locks_dir)?;

    let mut candidates: Vec<(String, WorktreeInfo)> = Vec::new();
    if let Some(id) = task_id {
        let expected_wt = merge::task_worktree_path(&ctx, &cfg, &id);
        let branch = merge::task_branch_name(&cfg, &id);
        if let Some(wt) = find_task_worktree(&worktrees, &expected_wt, &branch) {
            candidates.push((id, wt.clone()));
        }
    } else {
        for wt in &worktrees {
            if wt.bare
                || git::same_path(&wt.path, &ctx.repo_root)
                || !git::is_linked_worktree(&wt.path)
            {
                continue;
            }
            if let Some(id) = extract_task_id_from_worktree(
                wt,
                &branch_ref_prefix,
                &cfg.branch_prefix,
                &project_wt_dir,
            ) {
                candidates.push((id, wt.clone()));
            }
        }
        candidates.sort_by(|a, b| a.0.cmp(&b.0));
    }

    let mut entries = Vec::with_capacity(candidates.len());
    let mut removed = 0usize;
    let mut eligible = 0usize;
    let mut skipped = 0usize;

    for (id, wt) in candidates {
        // Guard against deleting the main repository root (even if invoked from a linked worktree).
        if wt.bare || git::same_path(&wt.path, &ctx.repo_root) || !git::is_linked_worktree(&wt.path) {
            skipped += 1;
            entries.push(CleanEntry {
                task_id: id,
                worktree: wt.path,
                action: "skipped",
                reason: Some("main repository worktree".to_string()),
            });
            continue;
        }
        if wt.prunable || !wt.path.exists() {
            skipped += 1;
            entries.push(CleanEntry {
                task_id: id,
                worktree: wt.path,
                action: "skipped",
                reason: Some("worktree path missing on disk".to_string()),
            });
            continue;
        }

        // Acquire per-task lock before re-checking cleanliness + ancestry + removing (no TOCTOU).
        let _task_lock = if lock::validate_task_id(&id).is_ok() {
            Some(lock::acquire_lock(&locks_dir.join(format!("{id}.lock")))?)
        } else {
            None
        };

        let is_clean = git::is_worktree_clean(&wt.path)?;
        if !is_clean {
            skipped += 1;
            entries.push(CleanEntry {
                task_id: id,
                worktree: wt.path,
                action: "skipped",
                reason: Some("worktree has uncommitted changes (dirty)".to_string()),
            });
            continue;
        }

        let live_head = match merge::worktree_head_oid(&wt.path)? {
            Some(h) if !h.is_empty() => h,
            _ => {
                skipped += 1;
                entries.push(CleanEntry {
                    task_id: id,
                    worktree: wt.path,
                    action: "skipped",
                    reason: Some("worktree has no valid HEAD commit".to_string()),
                });
                continue;
            }
        };

        let is_merged = git::is_ancestor(&ctx.git_common_dir, &live_head, &target_sha)?;
        if !is_merged {
            skipped += 1;
            entries.push(CleanEntry {
                task_id: id,
                worktree: wt.path,
                action: "skipped",
                reason: Some(format!(
                    "HEAD {} is not merged into {}",
                    short_sha(&live_head),
                    cfg.target
                )),
            });
            continue;
        }

        // Protect freshly-started 0-commit worktrees if target moved ahead before any task commit.
        if lock::validate_task_id(&id).is_ok() {
            let base_sha = git::rev_parse(&ctx.git_common_dir, &merge::base_ref(&id))?;
            let merged_sha = git::rev_parse(&ctx.git_common_dir, &merge::merged_ref(&id))?;
            if merged_sha.is_none() && base_sha.as_deref() == Some(live_head.as_str()) {
                skipped += 1;
                entries.push(CleanEntry {
                    task_id: id,
                    worktree: wt.path,
                    action: "skipped",
                    reason: Some("worktree is still at initial base commit (not merged)".to_string()),
                });
                continue;
            }
        }

        // Re-check live worktree lock state under `_task_lock` to prevent TOCTOU races, and
        // only auto-unlock worktrees locked specifically for THIS task (`yylo:<id>`).
        let live_wt = git::worktree_list(&ctx.git_common_dir)?
            .into_iter()
            .find(|w| git::same_path(&w.path, &wt.path))
            .unwrap_or_else(|| wt.clone());
        if live_wt.locked && !git::is_yylo_locked_for_task(&live_wt, &id) {
            skipped += 1;
            entries.push(CleanEntry {
                task_id: id,
                worktree: wt.path,
                action: "skipped",
                reason: Some("worktree manually locked".to_string()),
            });
            continue;
        }

        eligible += 1;
        if apply {
            let mut unlocked_for_remove = false;
            if live_wt.locked {
                if let Err(e) = git::worktree_unlock(&ctx.git_common_dir, &wt.path) {
                    skipped += 1;
                    entries.push(CleanEntry {
                        task_id: id,
                        worktree: wt.path,
                        action: "skipped",
                        reason: Some(format!("worktree unlock failed: {e}")),
                    });
                    continue;
                }
                unlocked_for_remove = true;
            }
            match git::worktree_remove(&ctx.git_common_dir, &wt.path) {
                Ok(()) => {
                    removed += 1;
                    entries.push(CleanEntry {
                        task_id: id,
                        worktree: wt.path,
                        action: "removed",
                        reason: None,
                    });
                }
                Err(e) => {
                    if unlocked_for_remove {
                        let _ = git::worktree_lock(
                            &ctx.git_common_dir,
                            &wt.path,
                            &format!("yylo:{id}"),
                        );
                    }
                    skipped += 1;
                    entries.push(CleanEntry {
                        task_id: id,
                        worktree: wt.path,
                        action: "skipped",
                        reason: Some(format!("worktree remove failed: {e}")),
                    });
                }
            }
        } else {
            entries.push(CleanEntry {
                task_id: id,
                worktree: wt.path,
                action: "would_remove",
                reason: None,
            });
        }
    }

    let dry_run = !apply;
    if json_mode {
        let items: Vec<String> = entries
            .iter()
            .map(|e| {
                format!(
                    "{{\"task\":{},\"worktree\":{},\"action\":{},\"reason\":{}}}",
                    json::escape(&e.task_id),
                    json::escape(&e.worktree.display().to_string()),
                    json::escape(e.action),
                    jopt(e.reason.as_deref()),
                )
            })
            .collect();
        println!(
            "{{\"dry_run\":{},\"target\":{},\"eligible\":{},\"removed\":{},\"skipped\":{},\"entries\":[{}]}}",
            dry_run,
            json::escape(&cfg.target),
            eligible,
            removed,
            skipped,
            items.join(","),
        );
    } else if entries.is_empty() {
        println!(
            "No matching task worktrees found ({})",
            if dry_run { "dry-run" } else { "apply" }
        );
    } else {
        for e in &entries {
            match &e.reason {
                Some(r) => println!(
                    "{:<20} {:<12} {} ({})",
                    e.task_id,
                    e.action,
                    e.worktree.display(),
                    r
                ),
                None => println!("{:<20} {:<12} {}", e.task_id, e.action, e.worktree.display()),
            }
        }
        println!(
            "Summary ({}): {} eligible, {} removed, {} skipped",
            if dry_run { "dry-run" } else { "apply" },
            eligible,
            removed,
            skipped
        );
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// Command 6: task doctor [--fix-projection] [--json]
// ---------------------------------------------------------------------------

fn cmd_doctor(
    surface: FlowSurface,
    args: &[String],
    cwd: &Path,
    initial_json: bool,
) -> Result<u8, String> {
    let mut fix_projection = false;
    let mut json_mode = initial_json;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                print_subcommand_help(surface, "doctor")?;
                return Ok(0);
            }
            "--fix-projection" => fix_projection = true,
            "--json" => json_mode = true,
            "-f" | "--format" => {
                i += 1;
                let fmt = args
                    .get(i)
                    .ok_or_else(|| "missing value after --format".to_string())?;
                json_mode = parse_format_flag(fmt)?;
            }
            s if s.starts_with("--format=") => {
                json_mode = parse_format_flag(&s["--format=".len()..])?;
            }
            s if s.starts_with("-f=") => {
                json_mode = parse_format_flag(&s["-f=".len()..])?;
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown flag '{s}' for doctor"));
            }
            _ => {
                return Err(format!("unexpected argument '{a}' for doctor"));
            }
        }
        i += 1;
    }

    let ctx = git::discover_repo(cwd)?;
    let cfg = config::load_config(&ctx)?;

    let target_sha = git::rev_parse(&ctx.git_common_dir, &cfg.target)?;
    let target_exists = target_sha.is_some();
    let checked_out_at = git::target_checked_out_at(&ctx.git_common_dir, &cfg.target)?;

    let worktrees = git::worktree_list(&ctx.git_common_dir)?;
    let registered_paths: BTreeSet<PathBuf> = worktrees
        .iter()
        .map(|w| git::canonical_or_raw(&w.path))
        .collect();

    // Detect orphaned worktree directories under the per-project worktree dir and
    // registered worktrees whose directories vanished on disk.
    let mut orphaned_worktrees: Vec<String> = Vec::new();
    let project_wt_dir = git::canonical_or_raw(&merge::project_worktree_dir(&ctx, &cfg));
    if project_wt_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&project_wt_dir) {
            for entry in entries.flatten() {
                let path = git::canonical_or_raw(&entry.path());
                if path.is_dir() && !registered_paths.contains(&path) {
                    orphaned_worktrees.push(path.display().to_string());
                }
            }
        }
    }
    for wt in &worktrees {
        if !wt.bare && (wt.prunable || !wt.path.exists()) {
            orphaned_worktrees.push(format!("{} (missing on disk)", wt.path.display()));
        }
    }
    orphaned_worktrees.sort();

    let ready_refs = git::list_refs_prefix(&ctx.git_common_dir, READY_REF_PREFIX)?;
    let conflict_refs = git::list_refs_prefix(&ctx.git_common_dir, CONFLICT_REF_PREFIX)?;

    let ready_ids: Vec<String> = ready_refs
        .iter()
        .filter_map(|(r, _)| r.strip_prefix(READY_REF_PREFIX).map(str::to_string))
        .collect();
    let conflict_ids: Vec<String> = conflict_refs
        .iter()
        .filter_map(|(r, _)| r.strip_prefix(CONFLICT_REF_PREFIX).map(str::to_string))
        .collect();

    // Identify unprojected MERGED tasks (ready refs whose tip is already an ancestor of target).
    let mut unprojected_merged: Vec<(String, String)> = Vec::new();
    if let Some(ref t_sha) = target_sha {
        for (refname, oid) in &ready_refs {
            if let Some(id) = refname.strip_prefix(READY_REF_PREFIX) {
                if git::is_ancestor(&ctx.git_common_dir, oid, t_sha)? {
                    unprojected_merged.push((id.to_string(), oid.clone()));
                }
            }
        }
    }
    unprojected_merged.sort_by(|a, b| a.0.cmp(&b.0));

    let mut fixed_projections: Vec<String> = Vec::new();
    if fix_projection {
        for (id, oid) in &unprojected_merged {
            let _ = ledger::mark_task_status(&ctx, id, "done", Some(oid));
            let _ = merge::set_ref_overwrite(&ctx.git_common_dir, &merge::merged_ref(id), oid);
            let _ = git::delete_ref(&ctx.git_common_dir, &merge::ready_ref(id));
            let _ = git::delete_ref(&ctx.git_common_dir, &merge::conflict_ref(id));
            fixed_projections.push(id.clone());
        }
    }

    let cache_bytes = dir_size_bytes(&cfg.cache_root);
    let unprojected_ids: Vec<String> = unprojected_merged.iter().map(|(id, _)| id.clone()).collect();
    let healthy = target_exists
        && checked_out_at.is_none()
        && orphaned_worktrees.is_empty()
        && conflict_ids.is_empty()
        && (unprojected_ids.is_empty() || fix_projection);

    if json_mode {
        let checked_out_str = checked_out_at.as_ref().map(|p| p.display().to_string());
        println!(
            "{{\"ok\":{},\"target\":{},\"target_exists\":{},\"target_sha\":{},\"checked_out_at\":{},\"orphaned_worktrees\":{},\"ready_refs\":{},\"conflict_refs\":{},\"unprojected_merged\":{},\"fixed_projections\":{},\"cache_bytes\":{}}}",
            healthy,
            json::escape(&cfg.target),
            target_exists,
            jopt(target_sha.as_deref()),
            jopt(checked_out_str.as_deref()),
            jstr_vec(&orphaned_worktrees),
            jstr_vec(&ready_ids),
            jstr_vec(&conflict_ids),
            jstr_vec(&unprojected_ids),
            jstr_vec(&fixed_projections),
            cache_bytes,
        );
    } else {
        println!(
            "DOCTOR {} (target: {})",
            if healthy { "OK" } else { "WARNINGS" },
            cfg.target
        );
        println!(
            "  target ref:         {}",
            target_sha.as_deref().map(short_sha).unwrap_or("MISSING")
        );
        if let Some(ref p) = checked_out_at {
            println!("  WARNING checked out: {} (detach/switch before landing)", p.display());
        } else {
            println!("  target checkout:    safe (not checked out)");
        }
        println!("  ready refs:         {}", ready_ids.len());
        println!("  conflict refs:      {}", conflict_ids.len());
        println!("  orphaned worktrees: {}", orphaned_worktrees.len());
        for o in &orphaned_worktrees {
            println!("    - {o}");
        }
        println!("  unprojected merged: {}", unprojected_ids.len());
        if !fixed_projections.is_empty() {
            println!("  fixed projections:  {}", fixed_projections.join(", "));
        }
        println!("  dep-cache size:     {} bytes", cache_bytes);
    }

    Ok(0)
}

// ---------------------------------------------------------------------------
// Shared helpers & Help text
// ---------------------------------------------------------------------------

fn find_task_worktree<'a>(
    worktrees: &'a [WorktreeInfo],
    expected_path: &Path,
    branch_short: &str,
) -> Option<&'a WorktreeInfo> {
    let full_branch = format!("refs/heads/{branch_short}");
    let canon_expected = git::canonical_or_raw(expected_path);
    worktrees.iter().find(|wt| {
        git::canonical_or_raw(&wt.path) == canon_expected
            || wt.branch.as_deref() == Some(full_branch.as_str())
            || wt.branch.as_deref() == Some(branch_short)
    })
}

fn extract_task_id_from_worktree(
    wt: &WorktreeInfo,
    branch_ref_prefix: &str,
    branch_prefix: &str,
    project_wt_dir: &Path,
) -> Option<String> {
    if let Some(ref b) = wt.branch {
        if let Some(id) = b.strip_prefix(branch_ref_prefix) {
            return Some(id.to_string());
        }
        if let Some(id) = b.strip_prefix(branch_prefix) {
            return Some(id.to_string());
        }
    }
    let canon_wt = git::canonical_or_raw(&wt.path);
    if let Ok(rel) = canon_wt.strip_prefix(project_wt_dir) {
        if let Some(id) = rel.to_str() {
            if !id.is_empty() && !id.contains('/') && !id.contains('\\') {
                return Some(id.to_string());
            }
        }
    }
    None
}

pub(crate) fn parse_format_flag(fmt: &str) -> Result<bool, String> {
    match fmt.to_ascii_lowercase().as_str() {
        "json" => Ok(true),
        "text" | "table" | "human" => Ok(false),
        other => Err(format!(
            "unsupported format '{other}'; expected 'json' or 'text'"
        )),
    }
}

pub(crate) fn short_sha(sha: &str) -> &str {
    if sha.len() > 12 {
        &sha[..12]
    } else {
        sha
    }
}

fn jopt(val: Option<&str>) -> String {
    match val {
        Some(s) => json::escape(s),
        None => "null".to_string(),
    }
}

fn jstr_vec(vals: &[String]) -> String {
    let items: Vec<String> = vals.iter().map(|s| json::escape(s)).collect();
    format!("[{}]", items.join(","))
}

fn format_hydrate_outcomes_json(outcomes: &[HydrateOutcome]) -> String {
    let items: Vec<String> = outcomes
        .iter()
        .map(|o| {
            format!(
                "{{\"dir\":{},\"cache_key\":{},\"cache_hit\":{},\"method\":{},\"duration_ms\":{}}}",
                json::escape(&o.dir),
                json::escape(&o.cache_key),
                o.cache_hit,
                json::escape(&o.method),
                o.duration_ms,
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn dir_size_bytes(path: &Path) -> u64 {
    if !path.exists() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            // Use `file_type()` (`lstat`) instead of `metadata()` (`stat`) so symlinks
            // inside cached dependency trees NEVER cause infinite directory traversal loops!
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

fn print_root_help(surface: FlowSurface) {
    match surface {
        FlowSurface::Task => {
            println!(
                "yylo-task (yylo-flow {VERSION}) — Parallel task worktree & validation workflow\n\
                 \n\
                 USAGE:\n\
                 \tyylo-task <COMMAND> [OPTIONS]\n\
                 \n\
                 COMMANDS:\n\
                 \tstart <id>      Create or reuse a task worktree (optional --paths sparse-checkout)\n\
                 \tfinish <id>     Verify clean worktree, run checks, and queue refs/yylo/ready/<id>\n\
                 \trun             Run single-task loop, parallel task pool, or TOML DAG workflow\n\
                 \tstatus [<id>]   Inspect task states, risk levels, and --conflicts radar\n\
                 \tprovenance <id> Read immutable Git provenance note for a task or commit\n\
                 \tclean           Safely preview or remove clean, merged task worktrees\n\
                 \tdoctor          Check target safety, orphaned worktrees, refs, and cache size\n\
                 \thelp [cmd]      Show help for a command\n\
                 \n\
                 OPTIONS:\n\
                 \t-h, --help     Print help\n\
                 \t-V, --version  Print version"
            );
        }
        FlowSurface::Merge => {
            println!(
                "yylo-merge (yylo-flow {VERSION}) — Zero-checkout in-memory merge & speculative lander\n\
                 \n\
                 USAGE:\n\
                 \tyylo-merge <COMMAND> [OPTIONS]\n\
                 \n\
                 COMMANDS:\n\
                 \tland            Land one task, --all ready tasks, or run speculative auto-lander\n\
                 \treview <id>     Zero-checkout in-memory merge diff preview (alias: preview)\n\
                 \tprovenance <id> Read immutable Git provenance note for a task or commit\n\
                 \tstatus [<id>]   Inspect task states, risk levels, and --conflicts radar\n\
                 \tcleanup         Safely preview or remove clean, merged task worktrees\n\
                 \tdoctor          Check target safety, orphaned worktrees, refs, and cache size\n\
                 \thelp [cmd]      Show help for a command\n\
                 \n\
                 OPTIONS:\n\
                 \t-h, --help     Print help\n\
                 \t-V, --version  Print version"
            );
        }
        FlowSurface::Flow => {
            println!(
                "yylo-flow {VERSION} — Parallel task-worktree & zero-checkout in-memory merge engine\n\
                 \n\
                 USAGE:\n\
                 \tyylo-flow <task|merge> <SUBCOMMAND> [OPTIONS]\n\
                 \tyylo-flow <start|finish|run|status|land|clean|doctor> [OPTIONS]\n\
                 \n\
                 COMMANDS:\n\
                 \tstart <id>      Create or reuse a task worktree (optional --paths sparse-checkout)\n\
                 \tfinish <id>     Verify clean worktree, run checks, and queue refs/yylo/ready/<id>\n\
                 \trun             Run single-task loop, parallel task pool, or TOML DAG workflow\n\
                 \tstatus [<id>]   Inspect task states, risk levels, and --conflicts radar\n\
                 \tland            Land one task, --all ready tasks, or run speculative auto-lander\n\
                 \treview <id>     Zero-checkout in-memory merge diff preview (alias: preview)\n\
                 \tprovenance <id> Read immutable Git provenance note for a task or commit\n\
                 \tclean           Safely preview or remove clean, merged task worktrees\n\
                 \tdoctor          Check target safety, orphaned worktrees, refs, and cache size\n\
                 \thelp [cmd]      Show help for a command\n\
                 \n\
                 OPTIONS:\n\
                 \t-h, --help     Print help\n\
                 \t-V, --version  Print version"
            );
        }
    }
}

fn print_subcommand_help(surface: FlowSurface, sub: &str) -> Result<(), String> {
    let bin = surface.as_str();
    match sub {
        "run" => {
            runner::print_run_help(surface);
        }
        "start" => {
            println!(
                "USAGE:\n\
                 \t{bin} start <id> [--base <ref>] [--paths <dir1,dir2>] [--rerere] [--no-hydrate] [--json]\n\
                 \n\
                 Create (or reuse) an isolated, locked Git worktree for <id>, optionally scoped via\n\
                 cone-mode sparse-checkout, CoW-hydrate dependencies, and project in_progress status.\n\
                 \n\
                 OPTIONS:\n\
                 \t--base <ref>          Base commit or branch (defaults to configured target)\n\
                 \t--paths <dir1,dir2>   Scope worktree with git sparse-checkout --cone (repeatable, alias --path)\n\
                 \t--rerere              Enable shared git rerere across worktrees\n\
                 \t--no-rerere           Do not configure shared git rerere\n\
                 \t--no-hydrate          Skip dependency hydration\n\
                 \t--json                Emit single-line JSON output (-f json)"
            );
        }
        "finish" => {
            println!(
                "USAGE:\n\
                 \t{bin} finish <id> [--skip-checks] [--json]\n\
                 \n\
                 Verify the task worktree is clean and ahead of target, run configured checks\n\
                 (recording content-addressed receipts), publish refs/yylo/ready/<id>, and ping\n\
                 the speculative auto-lander daemon if running.\n\
                 \n\
                 OPTIONS:\n\
                 \t--skip-checks   Skip running validation checks\n\
                 \t--json          Emit single-line JSON output (-f json)"
            );
        }
        "status" => {
            println!(
                "USAGE:\n\
                 \t{bin} status [<id>] [--conflicts] [--json]\n\
                 \n\
                 Fast read-only status view of active, ready, conflicted, and merged tasks\n\
                 including Merkle risk classification and optional zero-checkout conflict radar.\n\
                 \n\
                 OPTIONS:\n\
                 \t--conflicts     Run pairwise in-memory merge-tree conflict radar across active tasks\n\
                 \t--json          Emit single-line JSON output (-f json)"
            );
        }
        "review" | "preview" => {
            println!(
                "USAGE:\n\
                 \t{bin} review <id> [--stat] [--json]\n\
                 \t{bin} preview <id> [--stat] [--json]\n\
                 \n\
                 Compute an in-memory merge of <id> onto target with 0 disk checkouts and emit\n\
                 the merged diff directly to stdout (pipeable to AI reviewers).\n\
                 \n\
                 OPTIONS:\n\
                 \t--stat          Emit diffstat instead of full unified diff\n\
                 \t--json          Emit single-line JSON output (-f json)"
            );
        }
        "provenance" => {
            println!(
                "USAGE:\n\
                 \t{bin} provenance <task_id|commit> [--json]\n\
                 \n\
                 Read the immutable Git provenance note stored under refs/notes/yylo/provenance.\n\
                 \n\
                 OPTIONS:\n\
                 \t--json          Emit single-line JSON output (-f json)"
            );
        }
        "land" => {
            println!(
                "USAGE:\n\
                 \t{bin} land <id> [--clean] [--skip-checks] [--json]\n\
                 \t{bin} land --all [--clean] [--skip-checks] [--json]\n\
                 \t{bin} land --daemon [--clean] [--skip-checks]\n\
                 \t{bin} land --daemon-once [--clean] [--skip-checks] [--json]\n\
                 \n\
                 Land ready task commits into target using zero-checkout in-memory merge-tree\n\
                 and atomic CAS ref updates.\n\
                 \n\
                 OPTIONS:\n\
                 \t--all           Land all queued refs/yylo/ready/* tasks in sorted order\n\
                 \t--daemon        Run persistent speculative auto-lander daemon on lander.sock\n\
                 \t--daemon-once   Run one speculative batch drain pass and exit\n\
                 \t--clean         Remove clean task worktree after landing\n\
                 \t--skip-checks   Bypass cached/uncached check verification\n\
                 \t--json          Emit single-line JSON output (-f json)"
            );
        }
        "clean" | "cleanup" => {
            println!(
                "USAGE:\n\
                 \t{bin} clean [<id> | --all] [--dry-run | --apply] [--json]\n\
                 \n\
                 Safely remove task worktrees that are BOTH strictly clean AND merged into target.\n\
                 Dry-run is the default; never forces dirty or unmerged worktrees.\n\
                 \n\
                 OPTIONS:\n\
                 \t--all           Inspect all task worktrees in this project\n\
                 \t--dry-run       Preview eligible/skipped worktrees without removing (default)\n\
                 \t--apply         Remove eligible clean+merged worktrees\n\
                 \t--json          Emit single-line JSON output (-f json)"
            );
        }
        "doctor" => {
            println!(
                "USAGE:\n\
                 \t{bin} doctor [--fix-projection] [--json]\n\
                 \n\
                 Inspect target ref health, checked-out-target safety, orphaned worktrees,\n\
                 ready/conflict refs, unprojected merged tasks, and dep-cache disk size.\n\
                 \n\
                 OPTIONS:\n\
                 \t--fix-projection  Replay done projection and clear stale ready/conflict refs\n\
                 \t--json            Emit single-line JSON output (-f json)"
            );
        }
        other => {
            return Err(format!("no help topic for unknown command '{other}'"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct CliFixture {
        root: PathBuf,
        repo: PathBuf,
    }

    impl Drop for CliFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("failed to execute git");
        assert!(
            out.status.success(),
            "git {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn setup_cli_fixture(label: &str) -> CliFixture {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("yylo-flow-cli-test-{label}-{pid}-{nanos}"));
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();

        run_git(&repo, &["init", "-b", "main"]);
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "-m", "initial"]);
        run_git(&repo, &["branch", "target", "main"]);

        // Write minimal .yylo/flow.toml configuring isolated worktree_root & target.
        let wt_root = root.join("worktrees");
        let cache_root = root.join("cache");
        let yylo_dir = repo.join(".yylo");
        fs::create_dir_all(&yylo_dir).unwrap();
        let cfg_toml = format!(
            "target = \"refs/heads/target\"\nworktree_root = {}\ncache_root = {}\nbranch_prefix = \"task/\"\nauto_clean = false\n",
            json::escape(&wt_root.display().to_string()),
            json::escape(&cache_root.display().to_string()),
        );
        fs::write(yylo_dir.join("flow.toml"), cfg_toml).unwrap();
        run_git(&repo, &["add", ".yylo/flow.toml"]);
        run_git(&repo, &["commit", "-m", "add flow config"]);
        run_git(&repo, &["branch", "-f", "target", "main"]);

        CliFixture { root, repo }
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn multicall_help_and_version_work_on_all_surfaces() {
        let cwd = std::env::temp_dir();
        for bin in ["yylo-flow", "yylo-task", "yylo-merge"] {
            assert_eq!(run_in_dir(&argv(&[bin, "--version"]), &cwd).unwrap(), 0);
            assert_eq!(run_in_dir(&argv(&[bin, "--help"]), &cwd).unwrap(), 0);
        }
        for sub in ["start", "finish", "run", "status", "land", "clean", "doctor"] {
            assert_eq!(
                run_in_dir(&argv(&["yylo-flow", sub, "--help"]), &cwd).unwrap(),
                0
            );
        }
    }

    #[test]
    fn full_cli_lifecycle_start_finish_status_land_clean_doctor() {
        let fx = setup_cli_fixture("lifecycle");

        // 1. task start
        let rc = run_in_dir(
            &argv(&["yylo-task", "start", "T-100", "--no-hydrate", "--json"]),
            &fx.repo,
        )
        .unwrap();
        assert_eq!(rc, 0);

        let ctx = git::discover_repo(&fx.repo).unwrap();
        let cfg = config::load_config(&ctx).unwrap();
        let wt = merge::task_worktree_path(&ctx, &cfg, "T-100");
        assert!(wt.exists());

        // Starting again reuses worktree cleanly.
        assert_eq!(
            run_in_dir(
                &argv(&["yylo-task", "start", "T-100", "--no-hydrate"]),
                &fx.repo
            )
            .unwrap(),
            0
        );

        // 2. Dirty worktree is refused by finish.
        fs::write(wt.join("feature.txt"), "wip\n").unwrap();
        let dirty_rc = run_in_dir(&argv(&["yylo-task", "finish", "T-100", "--json"]), &fx.repo)
            .unwrap();
        assert_eq!(dirty_rc, 1);

        // 3. Commit and finish cleanly.
        run_git(&wt, &["add", "feature.txt"]);
        run_git(&wt, &["commit", "-m", "implement T-100"]);
        let fin_rc = run_in_dir(
            &argv(&["yylo-task", "finish", "T-100", "--skip-checks", "--json"]),
            &fx.repo,
        )
        .unwrap();
        assert_eq!(fin_rc, 0);
        assert!(git::rev_parse(&ctx.git_common_dir, &merge::ready_ref("T-100"))
            .unwrap()
            .is_some());

        // 4. Clean --apply skips unmerged worktree!
        assert_eq!(
            run_in_dir(
                &argv(&["yylo-task", "clean", "T-100", "--apply", "--json"]),
                &fx.repo
            )
            .unwrap(),
            0
        );
        assert!(wt.exists(), "unmerged worktree must never be removed");

        // 5. Status & merge land
        assert_eq!(
            run_in_dir(&argv(&["yylo-flow", "status", "T-100", "--json"]), &fx.repo).unwrap(),
            0
        );
        assert_eq!(
            run_in_dir(
                &argv(&["yylo-merge", "land", "T-100", "--skip-checks", "--json"]),
                &fx.repo
            )
            .unwrap(),
            0
        );

        // 6. Clean dry-run leaves worktree, then --apply removes clean+merged worktree.
        assert_eq!(
            run_in_dir(&argv(&["yylo-merge", "cleanup", "T-100", "--json"]), &fx.repo).unwrap(),
            0
        );
        assert!(wt.exists(), "dry-run must not remove worktree");

        assert_eq!(
            run_in_dir(
                &argv(&["yylo-merge", "cleanup", "T-100", "--apply", "--json"]),
                &fx.repo
            )
            .unwrap(),
            0
        );
        assert!(!wt.exists(), "apply should remove clean merged worktree");

        // 7. Doctor runs cleanly.
        assert_eq!(
            run_in_dir(&argv(&["yylo-task", "doctor", "--json"]), &fx.repo).unwrap(),
            0
        );
    }

    #[test]
    fn clean_refuses_conflicting_flags() {
        let cwd = std::env::temp_dir();
        let res = run_in_dir(
            &argv(&["yylo-task", "clean", "--all", "--apply", "--dry-run"]),
            &cwd,
        );
        assert!(res.is_err());
    }
}
