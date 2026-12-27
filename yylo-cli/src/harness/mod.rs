pub mod agy;
pub mod codex;
pub mod handoff;
pub mod pi;

use std::env;
use std::path::Path;
use std::process::Command;

use crate::history;
use crate::models;
use crate::scope;
use crate::types::{Config, ExecSpec, Harness, LaunchRequest, ProjectContext, ScopePointer};
use crate::uuidv7;

const DEFAULT_HANDOFF_MAX_BYTES: usize = 2048;
const AGY_VERIFIED_MARKER: &str = "agy:verified";
const CODEX_VERIFIED_MARKER: &str = "codex:verified";

/// Resolved session plan ready to persist and execute.
#[derive(Debug, Clone)]
pub(crate) struct PreparedLaunch {
    pub(crate) scope_key: String,
    pub(crate) scope_path: std::path::PathBuf,
    pub(crate) named_ref_path: Option<std::path::PathBuf>,
    pub(crate) existing_scope_ptr: Option<ScopePointer>,
    pub(crate) existing_ref_ptr: Option<ScopePointer>,
    pub(crate) pointer: ScopePointer,
    pub(crate) action: &'static str,
    pub(crate) handoff_used: bool,
    pub(crate) persist_state: bool,
    pub(crate) spec: ExecSpec,
}

/// Prepare session state, update scope/ref pointers atomically (skipping redundant
/// APFS writes when pointer fields are unchanged), log history WAL, and replace the
/// current process via POSIX `execve` (or print dry-run JSON when `YYLO_DRY_RUN_EXEC=1`).
pub fn prepare_and_exec(
    req: &LaunchRequest,
    cfg: &Config,
    ctx: &ProjectContext,
) -> Result<u8, String> {
    let prepared = prepare_launch(req, cfg, ctx)?;

    if prepared.persist_state {
        // APFS micro-optimization: skip temp+rename(2) on warm `yy cc` / `yy @ref` when all
        // pointer fields (ignoring `updated_at`) are already identical on disk.
        let scope_unchanged = prepared
            .existing_scope_ptr
            .as_ref()
            .is_some_and(|existing| pointer_unchanged(existing, &prepared.pointer))
            || (prepared.named_ref_path.is_some()
                && scope::read_pointer(&prepared.scope_path)
                    .ok()
                    .flatten()
                    .as_ref()
                    .is_some_and(|existing| pointer_unchanged(existing, &prepared.pointer)));

        if !scope_unchanged {
            scope::write_pointer_atomic(&prepared.scope_path, &prepared.pointer)?;
        }

        if let Some(ref rp) = prepared.named_ref_path {
            let ref_unchanged = prepared
                .existing_ref_ptr
                .as_ref()
                .is_some_and(|existing| pointer_unchanged(existing, &prepared.pointer));
            if !ref_unchanged {
                scope::write_pointer_atomic(rp, &prepared.pointer)?;
            }
        }

        // Append history WAL best-effort; never block launch if WAL fails.
        let _ =
            history::append_event(ctx, &prepared.scope_key, &prepared.pointer, prepared.action);
    }

    if env::var("YYLO_DRY_RUN_EXEC").as_deref() == Ok("1") {
        let json = format_dry_run_json(&prepared);
        println!("{json}");
        return Ok(0);
    }

    exec_spec(&prepared.spec)
}

pub(crate) fn pointer_unchanged(existing: &ScopePointer, next: &ScopePointer) -> bool {
    existing.harness == next.harness
        && existing.session_id == next.session_id
        && existing.session_path == next.session_path
        && existing.model == next.model
        && existing.thinking == next.thinking
        && existing.live == next.live
        && existing.pi_ui == next.pi_ui
        && existing.ref_name == next.ref_name
}

fn validate_explicit_resume_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("resume session id (-r) cannot be empty or whitespace".to_string());
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!(
            "resume session id (-r) contains forbidden control characters: {raw:?}"
        ));
    }
    Ok(trimmed.to_string())
}

fn is_transcript_file_path(path: &str) -> bool {
    !path.is_empty() && path != AGY_VERIFIED_MARKER && path != CODEX_VERIFIED_MARKER
}

/// Returns true when `path` points to a cross-machine synced snapshot under `<state_dir>/synced/`.
/// Synced snapshots are portable Pi-v3 JSONL files whose `session_id` originated on another machine,
/// so Codex/Agy must resume them via O(1) handoff prompt injection rather than passing a nonexistent
/// remote session ID to `codex resume` or `agy --conversation`.
fn is_synced_session_path(path: &str, ctx: &ProjectContext) -> bool {
    if !is_transcript_file_path(path) {
        return false;
    }
    Path::new(path).starts_with(ctx.state_dir.join("synced"))
}

fn inject_handoff_from_transcript(
    prev: &ScopePointer,
    user_prompt: Option<&str>,
    ctx: &ProjectContext,
    effective_prompt: &mut Option<String>,
    handoff_used: &mut bool,
) {
    if is_transcript_file_path(&prev.session_path) {
        if let Ok(tail) =
            handoff::extract_handoff_tail(Path::new(&prev.session_path), DEFAULT_HANDOFF_MAX_BYTES)
        {
            if !tail.trim().is_empty() {
                *effective_prompt = handoff::build_handoff_prompt_with_cwd(
                    prev.harness,
                    &tail,
                    user_prompt,
                    Some(&ctx.cwd),
                );
                *handoff_used = true;
            }
        }
    }
}

fn read_pointer_tolerant(path: &Path) -> Option<ScopePointer> {
    match scope::read_pointer(path) {
        Ok(ptr) => ptr,
        Err(err) => {
            eprintln!(
                "yylo: warning: ignoring corrupt pointer '{}': {err}",
                path.display()
            );
            None
        }
    }
}

/// Returns true when the launch is a pure meta/info pass-through query (e.g.
/// `ypl -- --version`, `ypl -- --help`, `ypl -- --list-models`, `yy -- -h`)
/// that must NOT allocate/pre-seed a session file, overwrite `scopes/`, or log to `history.jsonl`.
fn is_meta_passthrough(req: &LaunchRequest) -> bool {
    if req.continue_session
        || req.fork
        || req.ref_name.is_some()
        || req.resume_id.is_some()
        || req.prompt.as_deref().is_some_and(|p| !p.trim().is_empty())
    {
        return false;
    }
    req.extra_args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--version" | "-v" | "-V" | "--help" | "-h" | "--list-models" | "--export"
        )
    })
}

pub(crate) fn prepare_launch(
    req: &LaunchRequest,
    cfg: &Config,
    ctx: &ProjectContext,
) -> Result<PreparedLaunch, String> {
    // Validate explicit -r ID upfront before mutating any state.
    let validated_resume_id = req
        .resume_id
        .as_deref()
        .map(validate_explicit_resume_id)
        .transpose()?;

    // 1. Determine scope key.
    let (scope_key, _src) = scope::resolve_scope_key();

    // 2. Compute scope path and optional validated named ref path.
    let scope_path = scope::scope_file_path(ctx, &scope_key);
    let normalized_ref = req
        .ref_name
        .as_deref()
        .map(scope::validate_ref_name)
        .transpose()?;
    let named_ref_path = normalized_ref
        .as_deref()
        .map(|r| scope::ref_file_path(ctx, r))
        .transpose()?;

    // 3. Load prior ScopePointer (corrupt pointer files warn and degrade to None so launch recovers):
    //    - If named_ref_path exists and has a pointer -> always use it as prior (and continue
    //      that parked ref unless --fork was requested).
    //    - If named_ref_path does NOT exist -> only fall back to scope_path when
    //      req.continue_session || req.fork; otherwise (`yy @newref`) start fresh!
    let mut existing_scope_ptr: Option<ScopePointer> = None;
    let mut existing_ref_ptr: Option<ScopePointer> = None;
    let mut named_ref_existed = false;

    let prior: Option<ScopePointer> = if let Some(ref rp) = named_ref_path {
        existing_ref_ptr = read_pointer_tolerant(rp);
        if existing_ref_ptr.is_some() {
            named_ref_existed = true;
            existing_ref_ptr.clone()
        } else if req.continue_session || req.fork {
            existing_scope_ptr = read_pointer_tolerant(&scope_path);
            existing_scope_ptr.clone()
        } else {
            None
        }
    } else if req.continue_session || req.fork {
        existing_scope_ptr = read_pointer_tolerant(&scope_path);
        existing_scope_ptr.clone()
    } else {
        None
    };

    let effective_continue = req.continue_session || (named_ref_existed && !req.fork);

    // 4. Resolve target harness.
    let target_harness = req
        .harness
        .or_else(|| {
            if effective_continue || req.fork {
                prior.as_ref().map(|p| p.harness)
            } else {
                None
            }
        })
        .unwrap_or(cfg.default_harness);

    let effective_pi_ui = req.pi_ui
        || (req.harness.is_none()
            && (effective_continue || req.fork)
            && target_harness == Harness::Agy
            && prior
                .as_ref()
                .is_some_and(|p| p.harness == Harness::Agy && p.pi_ui));

    // 5. Resolve effective model (inherit prior model on same-harness continue or portable `:tier`).
    let inherited_model = if effective_continue {
        prior.as_ref().and_then(|p| {
            let m = p.model.as_deref()?;
            if p.harness == target_harness || m.trim().starts_with(':') {
                Some(m)
            } else {
                None
            }
        })
    } else {
        None
    };
    let effective_model =
        models::resolve_model(req.model.as_deref().or(inherited_model), target_harness, cfg);

    // 6. Resolve effective thinking level.
    let effective_thinking = req.thinking.clone().or_else(|| {
        if effective_continue {
            prior.as_ref().and_then(|p| p.thinking.clone())
        } else {
            None
        }
    });

    // 7. Handle meta/info pass-through (zero disk side effects) and the 4 session lifecycle cases.
    let session_id: String;
    let mut session_path = String::new();
    let mut resume_id_for_adapter: Option<String> = None;
    let mut continue_last_for_adapter = false;
    let mut effective_prompt = req.prompt.clone();
    let mut handoff_used = false;
    let mut persist_state = true;
    let action: &'static str;

    if is_meta_passthrough(req) {
        session_id = String::new();
        persist_state = false;
        action = "passthrough";
    } else if let Some(ref explicit_id) = validated_resume_id {
        // Case 1: Explicit `-r <id>`
        session_id = explicit_id.clone();
        match target_harness {
            Harness::Pi => {
                if let Some(p) = prior.as_ref().filter(|p| {
                    p.harness == Harness::Pi
                        && p.session_id == *explicit_id
                        && is_transcript_file_path(&p.session_path)
                }) {
                    session_path = p.session_path.clone();
                } else {
                    session_path = explicit_id.clone();
                }
            }
            Harness::Codex => {
                if let Some(p) = prior
                    .as_ref()
                    .filter(|p| p.session_id == *explicit_id && !p.session_path.is_empty())
                {
                    session_path = p.session_path.clone();
                } else {
                    session_path = CODEX_VERIFIED_MARKER.to_string();
                }
                resume_id_for_adapter = Some(explicit_id.clone());
            }
            Harness::Agy => {
                if effective_pi_ui {
                    if let Some(p) = prior.as_ref().filter(|p| {
                        p.harness == Harness::Agy
                            && p.pi_ui
                            && p.session_id == *explicit_id
                            && is_transcript_file_path(&p.session_path)
                    }) {
                        session_path = p.session_path.clone();
                    } else {
                        let pi_sid = uuidv7::new_id();
                        let sharded = scope::allocate_sharded_session_path(ctx, &pi_sid)?;
                        pi::seed_session_header_if_missing(&sharded, &pi_sid, &ctx.cwd)?;
                        session_path = sharded.to_string_lossy().into_owned();
                    }
                    // Only explicit `-r` sets YYLO_ANTIGRAVITY_SESSION in Pi-UI mode.
                    resume_id_for_adapter = Some(explicit_id.clone());
                } else {
                    session_path = AGY_VERIFIED_MARKER.to_string();
                    resume_id_for_adapter = Some(explicit_id.clone());
                }
            }
        }
        action = "resume";
    } else if effective_continue
        && prior
            .as_ref()
            .is_some_and(|p| p.harness != target_harness)
    {
        // Case 3: Cross-harness switch with O(1) tail handoff extraction
        let prev = prior.as_ref().unwrap();
        session_id = uuidv7::new_id();
        if target_harness == Harness::Pi || (target_harness == Harness::Agy && effective_pi_ui) {
            let sharded = scope::allocate_sharded_session_path(ctx, &session_id)?;
            pi::seed_session_header_if_missing(&sharded, &session_id, &ctx.cwd)?;
            session_path = sharded.to_string_lossy().into_owned();
        }
        inject_handoff_from_transcript(
            prev,
            req.prompt.as_deref(),
            ctx,
            &mut effective_prompt,
            &mut handoff_used,
        );
        action = "handoff";
    } else if effective_continue && !req.fork {
        // Case 2: Same-harness continue (never pass synthetic UUIDv7 as a backend resume ID!)
        match target_harness {
            Harness::Pi => {
                if let Some(ref prev) = prior {
                    session_id = prev.session_id.clone();
                    session_path = if is_transcript_file_path(&prev.session_path) {
                        let prev_path = Path::new(&prev.session_path);
                        if prev_path.starts_with(&ctx.state_dir) && !prev_path.exists() {
                            pi::seed_session_header_if_missing(prev_path, &session_id, &ctx.cwd)?;
                        }
                        prev.session_path.clone()
                    } else {
                        let sharded = scope::allocate_sharded_session_path(ctx, &session_id)?;
                        pi::seed_session_header_if_missing(&sharded, &session_id, &ctx.cwd)?;
                        sharded.to_string_lossy().into_owned()
                    };
                    action = "continue";
                } else {
                    session_id = uuidv7::new_id();
                    let sharded = scope::allocate_sharded_session_path(ctx, &session_id)?;
                    pi::seed_session_header_if_missing(&sharded, &session_id, &ctx.cwd)?;
                    session_path = sharded.to_string_lossy().into_owned();
                    action = "launch";
                }
            }
            Harness::Agy if effective_pi_ui => {
                // Reuse exact Pi JSONL path; NEVER pass synthetic UUIDv7 as YYLO_ANTIGRAVITY_SESSION
                // so antigravity.js reads its real yylo-antigravity-session entry from the JSONL.
                // However, when transitioning from a verified direct-agy session (`agy:verified`),
                // forward that verified conversation ID via YYLO_ANTIGRAVITY_SESSION.
                // For cross-machine synced snapshots (`<state_dir>/synced/`), allocate a fresh local
                // Pi session and inject the synced transcript as handoff context (since the remote ACP
                // conversation does not exist locally).
                if let Some(ref prev) = prior {
                    if is_synced_session_path(&prev.session_path, ctx) {
                        session_id = uuidv7::new_id();
                        let sharded = scope::allocate_sharded_session_path(ctx, &session_id)?;
                        pi::seed_session_header_if_missing(&sharded, &session_id, &ctx.cwd)?;
                        session_path = sharded.to_string_lossy().into_owned();
                        resume_id_for_adapter = None;
                        inject_handoff_from_transcript(
                            prev,
                            req.prompt.as_deref(),
                            ctx,
                            &mut effective_prompt,
                            &mut handoff_used,
                        );
                    } else if !prev.pi_ui && prev.session_path == AGY_VERIFIED_MARKER {
                        session_id = uuidv7::new_id();
                        let sharded = scope::allocate_sharded_session_path(ctx, &session_id)?;
                        pi::seed_session_header_if_missing(&sharded, &session_id, &ctx.cwd)?;
                        session_path = sharded.to_string_lossy().into_owned();
                        resume_id_for_adapter = Some(prev.session_id.clone());
                    } else {
                        session_id = prev.session_id.clone();
                        session_path = if is_transcript_file_path(&prev.session_path) {
                            let prev_path = Path::new(&prev.session_path);
                            if prev_path.starts_with(&ctx.state_dir) && !prev_path.exists() {
                                pi::seed_session_header_if_missing(prev_path, &session_id, &ctx.cwd)?;
                            }
                            prev.session_path.clone()
                        } else {
                            let sharded = scope::allocate_sharded_session_path(ctx, &session_id)?;
                            pi::seed_session_header_if_missing(&sharded, &session_id, &ctx.cwd)?;
                            sharded.to_string_lossy().into_owned()
                        };
                        resume_id_for_adapter = None;
                    }
                } else {
                    session_id = uuidv7::new_id();
                    let sharded = scope::allocate_sharded_session_path(ctx, &session_id)?;
                    pi::seed_session_header_if_missing(&sharded, &session_id, &ctx.cwd)?;
                    session_path = sharded.to_string_lossy().into_owned();
                    resume_id_for_adapter = None;
                }
                action = "continue";
            }
            Harness::Agy => {
                // Direct `agy`: ONLY pass `--conversation <id>` if prior has a verified local agy ID
                // (never pass a synthetic Pi UUIDv7 from `ygl` Pi-UI mode or a foreign synced ID!).
                if let Some(ref prev) = prior {
                    if is_synced_session_path(&prev.session_path, ctx) {
                        session_id = uuidv7::new_id();
                        inject_handoff_from_transcript(
                            prev,
                            req.prompt.as_deref(),
                            ctx,
                            &mut effective_prompt,
                            &mut handoff_used,
                        );
                    } else if !prev.pi_ui && !prev.session_path.is_empty() {
                        session_id = prev.session_id.clone();
                        session_path = prev.session_path.clone();
                        resume_id_for_adapter = Some(prev.session_id.clone());
                    } else if prev.pi_ui && is_transcript_file_path(&prev.session_path) {
                        if let Some(acp_id) =
                            handoff::extract_antigravity_acp_session_id(Path::new(&prev.session_path))
                        {
                            session_id = acp_id.clone();
                            session_path = AGY_VERIFIED_MARKER.to_string();
                            resume_id_for_adapter = Some(acp_id);
                        } else {
                            session_id = uuidv7::new_id();
                            continue_last_for_adapter = true;
                        }
                    } else {
                        session_id = prev.session_id.clone();
                        continue_last_for_adapter = true;
                    }
                } else {
                    session_id = uuidv7::new_id();
                    continue_last_for_adapter = true;
                }
                action = "continue";
            }
            Harness::Codex => {
                // Codex: ONLY pass `resume <prev.session_id>` if prior has non-empty local session_path
                // (confirmed by hook, date-sharded discovery, or explicit -r). For cross-machine synced
                // snapshots (`<state_dir>/synced/`), start a fresh local Codex session with handoff prompt
                // injection because the remote machine's Codex thread ID does not exist locally.
                if let Some(prev) = prior
                    .as_ref()
                    .filter(|p| is_synced_session_path(&p.session_path, ctx))
                {
                    session_id = uuidv7::new_id();
                    inject_handoff_from_transcript(
                        prev,
                        req.prompt.as_deref(),
                        ctx,
                        &mut effective_prompt,
                        &mut handoff_used,
                    );
                } else if let Some(prev) = prior.as_ref().filter(|p| !p.session_path.is_empty()) {
                    session_id = prev.session_id.clone();
                    session_path = prev.session_path.clone();
                    resume_id_for_adapter = Some(prev.session_id.clone());
                } else if let Some((cid, cpath)) = codex::find_latest_codex_session_today(&ctx.cwd)
                {
                    session_id = cid.clone();
                    session_path = cpath.to_string_lossy().into_owned();
                    resume_id_for_adapter = Some(cid);
                } else {
                    session_id = prior
                        .as_ref()
                        .map(|p| p.session_id.clone())
                        .unwrap_or_else(uuidv7::new_id);
                    continue_last_for_adapter = true;
                }
                action = "continue";
            }
        }
    } else {
        // Case 4: Fresh session or `--fork`
        session_id = uuidv7::new_id();
        match target_harness {
            Harness::Pi => {
                let sharded = scope::allocate_sharded_session_path(ctx, &session_id)?;
                if req.fork {
                    if let Some(prev) = prior.as_ref().filter(|p| {
                        p.harness == Harness::Pi && is_transcript_file_path(&p.session_path)
                    }) {
                        let _ = pi::fork_session_file(
                            Path::new(&prev.session_path),
                            &sharded,
                            &session_id,
                        );
                    }
                }
                pi::seed_session_header_if_missing(&sharded, &session_id, &ctx.cwd)?;
                session_path = sharded.to_string_lossy().into_owned();
            }
            Harness::Codex => {
                // Fresh Codex leaves session_path empty until hook or discovery confirms real ID.
                if req.fork {
                    if let Some(prev) = prior
                        .as_ref()
                        .filter(|p| is_synced_session_path(&p.session_path, ctx))
                    {
                        inject_handoff_from_transcript(
                            prev,
                            req.prompt.as_deref(),
                            ctx,
                            &mut effective_prompt,
                            &mut handoff_used,
                        );
                    } else if let Some(prev) = prior
                        .as_ref()
                        .filter(|p| p.harness == Harness::Codex && !p.session_path.is_empty())
                    {
                        resume_id_for_adapter = Some(prev.session_id.clone());
                    } else if let Some((cid, _)) = codex::find_latest_codex_session_today(&ctx.cwd)
                    {
                        resume_id_for_adapter = Some(cid);
                    } else {
                        continue_last_for_adapter = true;
                    }
                }
            }
            Harness::Agy => {
                if effective_pi_ui {
                    let sharded = scope::allocate_sharded_session_path(ctx, &session_id)?;
                    if req.fork {
                        if let Some(prev) = prior.as_ref().filter(|p| {
                            p.harness == Harness::Agy && is_transcript_file_path(&p.session_path)
                        }) {
                            if is_synced_session_path(&prev.session_path, ctx) {
                                inject_handoff_from_transcript(
                                    prev,
                                    req.prompt.as_deref(),
                                    ctx,
                                    &mut effective_prompt,
                                    &mut handoff_used,
                                );
                            } else {
                                let _ = pi::fork_session_file(
                                    Path::new(&prev.session_path),
                                    &sharded,
                                    &session_id,
                                );
                            }
                        }
                    }
                    pi::seed_session_header_if_missing(&sharded, &session_id, &ctx.cwd)?;
                    session_path = sharded.to_string_lossy().into_owned();
                } else if req.fork {
                    // Fresh direct `agy` leaves session_path empty; note native agy fork behavior.
                    if let Some(ref prev) = prior {
                        eprintln!(
                            "yylo: native agy does not support in-place fork; starting a new conversation"
                        );
                        inject_handoff_from_transcript(
                            prev,
                            req.prompt.as_deref(),
                            ctx,
                            &mut effective_prompt,
                            &mut handoff_used,
                        );
                    }
                }
            }
        }
        action = if req.fork { "fork" } else { "launch" };
    }

    // If `yy fork @existing` is invoked where `@existing` already exists, fork FROM `@existing`
    // into the current terminal scope WITHOUT overwriting/destroying the parked `@existing` ref!
    // Conversely, `yy fork @newref` forks the active scope into a new branch parked as `@newref`.
    let (target_ref_name, target_ref_path) = if req.fork && named_ref_existed {
        (None, None)
    } else {
        (normalized_ref, named_ref_path)
    };

    let pointer = ScopePointer {
        harness: target_harness,
        session_id: session_id.clone(),
        session_path: session_path.clone(),
        model: effective_model.clone(),
        thinking: effective_thinking.clone(),
        live: req.live,
        pi_ui: effective_pi_ui,
        updated_at: scope::unix_now_secs(),
        ref_name: target_ref_name,
    };

    // 9. Build harness-specific ExecSpec.
    let mut effective_req = req.clone();
    effective_req.pi_ui = effective_pi_ui;

    let spec = match target_harness {
        Harness::Pi => pi::build_exec_spec(
            &effective_req,
            cfg,
            ctx,
            &session_path,
            effective_model.as_deref(),
            effective_thinking.as_deref(),
            effective_prompt.as_deref(),
            &scope_path,
            target_ref_path.as_deref(),
        )?,
        Harness::Codex => codex::build_exec_spec(
            &effective_req,
            cfg,
            ctx,
            resume_id_for_adapter.as_deref(),
            continue_last_for_adapter,
            effective_model.as_deref(),
            effective_thinking.as_deref(),
            effective_prompt.as_deref(),
            &scope_path,
            target_ref_path.as_deref(),
        )?,
        Harness::Agy => agy::build_exec_spec(
            &effective_req,
            cfg,
            ctx,
            &session_path,
            resume_id_for_adapter.as_deref(),
            continue_last_for_adapter,
            effective_model.as_deref(),
            effective_thinking.as_deref(),
            effective_prompt.as_deref(),
            &scope_path,
            target_ref_path.as_deref(),
        )?,
    };

    Ok(PreparedLaunch {
        scope_key,
        scope_path,
        named_ref_path: target_ref_path,
        existing_scope_ptr,
        existing_ref_ptr,
        pointer,
        action,
        handoff_used,
        persist_state,
        spec,
    })
}

fn format_dry_run_json(prepared: &PreparedLaunch) -> String {
    let mut out = String::with_capacity(512);
    out.push('{');

    out.push_str("\"harness\":");
    push_json_str(&mut out, prepared.pointer.harness.as_str());

    out.push_str(",\"program\":");
    push_json_str(&mut out, &prepared.spec.program);

    out.push_str(",\"args\":[");
    for (i, arg) in prepared.spec.args.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_str(&mut out, arg);
    }
    out.push(']');

    out.push_str(",\"cwd\":");
    push_json_str(&mut out, &prepared.spec.cwd.to_string_lossy());

    out.push_str(",\"session_id\":");
    push_json_str(&mut out, &prepared.pointer.session_id);

    out.push_str(",\"session_path\":");
    push_json_str(&mut out, &prepared.pointer.session_path);

    out.push_str(",\"scope_file\":");
    push_json_str(&mut out, &prepared.scope_path.to_string_lossy());

    out.push_str(",\"handoff_used\":");
    out.push_str(if prepared.handoff_used { "true" } else { "false" });

    out.push('}');
    out
}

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

#[cfg(unix)]
fn exec_spec(spec: &ExecSpec) -> Result<u8, String> {
    use std::os::unix::process::CommandExt;

    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args).current_dir(&spec.cwd);
    for key in &spec.env_remove {
        cmd.env_remove(key);
    }
    for (k, v) in &spec.env_set {
        cmd.env(k, v);
    }

    // Replaces the current process image via execve(2) — zero resident wrapper process.
    let err = cmd.exec();
    Err(format!("failed to exec {}: {err}", spec.program))
}

#[cfg(not(unix))]
fn exec_spec(spec: &ExecSpec) -> Result<u8, String> {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args).current_dir(&spec.cwd);
    for key in &spec.env_remove {
        cmd.env_remove(key);
    }
    for (k, v) in &spec.env_set {
        cmd.env(k, v);
    }

    let status = cmd
        .status()
        .map_err(|e| format!("failed to spawn {}: {e}", spec.program))?;
    Ok(status.code().unwrap_or(1) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::LaunchSurface;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    // Guard env-mutating tests so parallel test threads do not race on YYLO_* env vars.
    pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn temp_ctx(tag: &str) -> (PathBuf, ProjectContext) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!("yylo_harness_mod_{tag}_{nanos}"));
        let state_dir = root.join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let ctx = ProjectContext {
            cwd: root.clone(),
            project_root: root.clone(),
            git_common_dir: None,
            project_hash: "feedbeef".to_string(),
            state_dir,
        };
        (root, ctx)
    }

    fn base_req() -> LaunchRequest {
        LaunchRequest {
            surface: LaunchSurface::Yy,
            harness: None,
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
    fn fresh_pi_launch_allocates_sharded_path_and_persists_scope_and_ref() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, ctx) = temp_ctx("fresh_pi");
        env::set_var("YYLO_SCOPE", "test-scope-fresh");
        env::set_var("YYLO_DRY_RUN_EXEC", "1");

        let cfg = Config::default();
        let mut req = base_req();
        req.harness = Some(Harness::Pi);
        req.ref_name = Some("feat-a".to_string());
        req.model = Some(":sonnet".to_string());
        req.prompt = Some("hello".to_string());

        let code = prepare_and_exec(&req, &cfg, &ctx).unwrap();
        assert_eq!(code, 0);

        let (scope_key, _) = scope::resolve_scope_key();
        let scope_ptr = scope::read_pointer(&scope::scope_file_path(&ctx, &scope_key))
            .unwrap()
            .expect("scope pointer must be written");
        let ref_ptr = scope::read_pointer(&scope::ref_file_path(&ctx, "feat-a").unwrap())
            .unwrap()
            .expect("ref pointer must be written");

        assert_eq!(scope_ptr.harness, Harness::Pi);
        assert_eq!(scope_ptr.session_id, ref_ptr.session_id);
        assert!(scope_ptr.session_path.ends_with(".jsonl"));
        assert_eq!(scope_ptr.ref_name.as_deref(), Some("feat-a"));

        // Pre-seeded Pi v3 JSONL header must match our exact UUIDv7 & filename stem
        let header = fs::read_to_string(&scope_ptr.session_path).unwrap();
        let header_lines: Vec<&str> = header.lines().collect();
        assert_eq!(header_lines.len(), 1);
        assert!(header_lines[0].contains("\"type\":\"session\""));
        assert!(header_lines[0].contains("\"version\":3"));
        assert!(header_lines[0].contains(&format!("\"id\":\"{}\"", scope_ptr.session_id)));
        let stem = Path::new(&scope_ptr.session_path)
            .file_stem()
            .unwrap()
            .to_string_lossy();
        assert_eq!(stem, scope_ptr.session_id);

        // History WAL must exist
        let hist = fs::read_to_string(ctx.state_dir.join("history.jsonl")).unwrap();
        assert!(hist.contains(&scope_ptr.session_id));

        env::remove_var("YYLO_DRY_RUN_EXEC");
        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fresh_agy_pi_ui_launch_preseeds_v3_header_matching_uuidv7() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, ctx) = temp_ctx("fresh_ygl_header");
        env::set_var("YYLO_SCOPE", "test-scope-fresh-ygl");
        let fake_ext = root.join("antigravity.js");
        fs::write(&fake_ext, "export default function() {}\n").unwrap();
        let prev_ext = env::var_os("YYLO_ANTIGRAVITY_PI_EXTENSION");
        env::set_var("YYLO_ANTIGRAVITY_PI_EXTENSION", &fake_ext);

        let cfg = Config::default();
        let mut req = base_req();
        req.harness = Some(Harness::Agy);
        req.pi_ui = true;
        req.live = true;

        let prepared = prepare_launch(&req, &cfg, &ctx).unwrap();
        let header = fs::read_to_string(&prepared.pointer.session_path).unwrap();
        assert_eq!(header.lines().count(), 1);
        assert!(header.contains(&format!("\"id\":\"{}\"", prepared.pointer.session_id)));

        match prev_ext {
            Some(v) => env::set_var("YYLO_ANTIGRAVITY_PI_EXTENSION", v),
            None => env::remove_var("YYLO_ANTIGRAVITY_PI_EXTENSION"),
        }
        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn warm_cc_skips_redundant_apfs_pointer_write() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, ctx) = temp_ctx("warm_cc_skip");
        env::set_var("YYLO_SCOPE", "test-scope-warm-cc");
        env::set_var("YYLO_DRY_RUN_EXEC", "1");

        let cfg = Config::default();
        let (scope_key, _) = scope::resolve_scope_key();
        let scope_path = scope::scope_file_path(&ctx, &scope_key);
        let prior = ScopePointer {
            harness: Harness::Pi,
            session_id: "01950000-0000-7000-8000-000000000009".to_string(),
            session_path: root
                .join("state/s/aa/bb/01950000.jsonl")
                .to_string_lossy()
                .into_owned(),
            model: Some("claude-sonnet-5-5".to_string()),
            thinking: Some("medium".to_string()),
            live: false,
            pi_ui: false,
            updated_at: 42, // sentinel timestamp
            ref_name: None,
        };
        scope::write_pointer_atomic(&scope_path, &prior).unwrap();

        let mut req = base_req();
        req.continue_session = true;
        let code = prepare_and_exec(&req, &cfg, &ctx).unwrap();
        assert_eq!(code, 0);

        // Because pointer fields are unchanged, write_pointer_atomic must have been skipped,
        // preserving sentinel updated_at == 42 on disk!
        let after = scope::read_pointer(&scope_path).unwrap().unwrap();
        assert_eq!(after.updated_at, 42);

        env::remove_var("YYLO_DRY_RUN_EXEC");
        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn b1_never_passes_synthetic_uuidv7_to_direct_agy_ygl_or_hookless_codex() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, ctx) = temp_ctx("b1_no_synthetic");
        env::set_var("YYLO_SCOPE", "test-scope-b1");
        let prev_codex_home = env::var_os("CODEX_HOME");
        env::set_var("CODEX_HOME", root.join("empty_codex_home"));

        let cfg = Config::default();
        let (scope_key, _) = scope::resolve_scope_key();
        let scope_path = scope::scope_file_path(&ctx, &scope_key);

        // 1. Direct Agy with empty session_path -> must pass `-c`, NOT `--conversation <uuidv7>`
        scope::write_pointer_atomic(
            &scope_path,
            &ScopePointer {
                harness: Harness::Agy,
                session_id: "0195-synthetic-agy".to_string(),
                session_path: String::new(),
                model: None,
                thinking: None,
                live: false,
                pi_ui: false,
                updated_at: 100,
                ref_name: None,
            },
        )
        .unwrap();
        let mut req_agy = base_req();
        req_agy.continue_session = true;
        let prep_agy = prepare_launch(&req_agy, &cfg, &ctx).unwrap();
        assert!(prep_agy.spec.args.contains(&"-c".to_string()));
        assert!(!prep_agy.spec.args.contains(&"--conversation".to_string()));

        // 2. Direct Agy with verified session_path (from explicit `-r`) -> passes `--conversation <id>`
        scope::write_pointer_atomic(
            &scope_path,
            &ScopePointer {
                harness: Harness::Agy,
                session_id: "real-agy-conv-77".to_string(),
                session_path: AGY_VERIFIED_MARKER.to_string(),
                model: None,
                thinking: None,
                live: false,
                pi_ui: false,
                updated_at: 101,
                ref_name: None,
            },
        )
        .unwrap();
        let prep_agy_verified = prepare_launch(&req_agy, &cfg, &ctx).unwrap();
        assert!(prep_agy_verified
            .spec
            .args
            .windows(2)
            .any(|w| w == ["--conversation", "real-agy-conv-77"]));

        // 3. Agy Pi-UI (`ygl`) continue -> reuses Pi JSONL `--session`, does NOT set YYLO_ANTIGRAVITY_SESSION
        let ext = root.join("antigravity.js");
        fs::write(&ext, "export default function() {}").unwrap();
        let prev_ext = env::var_os("YYLO_ANTIGRAVITY_PI_EXTENSION");
        env::set_var("YYLO_ANTIGRAVITY_PI_EXTENSION", &ext);
        let ygl_jsonl = root.join("state/s/ab/cd/ygl.jsonl").to_string_lossy().into_owned();
        scope::write_pointer_atomic(
            &scope_path,
            &ScopePointer {
                harness: Harness::Agy,
                session_id: "0195-synthetic-ygl".to_string(),
                session_path: ygl_jsonl.clone(),
                model: None,
                thinking: None,
                live: true,
                pi_ui: true,
                updated_at: 102,
                ref_name: None,
            },
        )
        .unwrap();
        let prep_ygl = prepare_launch(&req_agy, &cfg, &ctx).unwrap();
        assert!(prep_ygl
            .spec
            .args
            .windows(2)
            .any(|w| w == ["--session", ygl_jsonl.as_str()]));
        assert!(!prep_ygl
            .spec
            .env_set
            .iter()
            .any(|(k, _)| k == "YYLO_ANTIGRAVITY_SESSION"));

        // 4. Hookless Codex with empty session_path -> falls back to `--last`, NOT synthetic UUIDv7
        scope::write_pointer_atomic(
            &scope_path,
            &ScopePointer {
                harness: Harness::Codex,
                session_id: "0195-synthetic-codex".to_string(),
                session_path: String::new(),
                model: None,
                thinking: None,
                live: false,
                pi_ui: false,
                updated_at: 103,
                ref_name: None,
            },
        )
        .unwrap();
        let prep_codex = prepare_launch(&req_agy, &cfg, &ctx).unwrap();
        assert!(prep_codex.spec.args.contains(&"resume".to_string()));
        assert!(prep_codex.spec.args.contains(&"--last".to_string()));
        assert!(!prep_codex
            .spec
            .args
            .contains(&"0195-synthetic-codex".to_string()));

        match prev_ext {
            Some(v) => env::set_var("YYLO_ANTIGRAVITY_PI_EXTENSION", v),
            None => env::remove_var("YYLO_ANTIGRAVITY_PI_EXTENSION"),
        }
        match prev_codex_home {
            Some(v) => env::set_var("CODEX_HOME", v),
            None => env::remove_var("CODEX_HOME"),
        }
        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn m3_new_named_ref_starts_fresh_while_existing_named_ref_resumes() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, ctx) = temp_ctx("m3_named_ref");
        env::set_var("YYLO_SCOPE", "test-scope-m3");

        let cfg = Config::default();
        let (scope_key, _) = scope::resolve_scope_key();
        let scope_path = scope::scope_file_path(&ctx, &scope_key);

        // Existing unrelated active session in scope_path
        scope::write_pointer_atomic(
            &scope_path,
            &ScopePointer {
                harness: Harness::Pi,
                session_id: "active-scope-session".to_string(),
                session_path: "/tmp/active.jsonl".to_string(),
                model: None,
                thinking: None,
                live: false,
                pi_ui: false,
                updated_at: 100,
                ref_name: None,
            },
        )
        .unwrap();

        // 1. Plain `yy @newref` (continue_session = false) -> creates brand-new session, NOT active-scope-session!
        let mut req_new = base_req();
        req_new.ref_name = Some("newref".to_string());
        let prep_new = prepare_launch(&req_new, &cfg, &ctx).unwrap();
        assert_eq!(prep_new.action, "launch");
        assert_ne!(prep_new.pointer.session_id, "active-scope-session");

        // Persist @newref
        let ref_path = scope::ref_file_path(&ctx, "newref").unwrap();
        scope::write_pointer_atomic(&ref_path, &prep_new.pointer).unwrap();

        // 2. Subsequent `yy @newref` (continue_session = false) -> resumes parked @newref!
        let prep_existing = prepare_launch(&req_new, &cfg, &ctx).unwrap();
        assert_eq!(prep_existing.action, "continue");
        assert_eq!(prep_existing.pointer.session_id, prep_new.pointer.session_id);

        // 3. `yy cc @adoptref` (continue_session = true, ref doesn't exist) -> adopts scope_path!
        let mut req_adopt = base_req();
        req_adopt.ref_name = Some("adoptref".to_string());
        req_adopt.continue_session = true;
        let prep_adopt = prepare_launch(&req_adopt, &cfg, &ctx).unwrap();
        assert_eq!(prep_adopt.action, "continue");
        assert_eq!(prep_adopt.pointer.session_id, "active-scope-session");

        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explicit_resume_id_validates_empty_and_control_chars() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, ctx) = temp_ctx("bad_resume");
        env::set_var("YYLO_SCOPE", "test-scope-bad-r");

        let cfg = Config::default();
        let mut req = base_req();
        req.harness = Some(Harness::Agy);
        req.resume_id = Some("   ".to_string());
        assert!(prepare_launch(&req, &cfg, &ctx).is_err());

        req.resume_id = Some("conv-1\ninjected".to_string());
        assert!(prepare_launch(&req, &cfg, &ctx).is_err());

        req.resume_id = Some("agy-conv-42".to_string());
        let prepared = prepare_launch(&req, &cfg, &ctx).unwrap();
        assert_eq!(prepared.action, "resume");
        assert_eq!(prepared.pointer.session_id, "agy-conv-42");
        assert_eq!(prepared.pointer.session_path, AGY_VERIFIED_MARKER);
        assert!(prepared
            .spec
            .args
            .windows(2)
            .any(|w| w == ["--conversation", "agy-conv-42"]));

        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cross_harness_switch_extracts_tail_and_prepends_handoff_prompt() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, ctx) = temp_ctx("handoff");
        env::set_var("YYLO_SCOPE", "test-scope-handoff");

        let prior_jsonl = root.join("prior_pi.jsonl");
        fs::write(
            &prior_jsonl,
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"Refactor auth\"}}\n\
             {\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"Done with token=sk-secret12345678901234\"}}\n",
        )
        .unwrap();

        let (scope_key, _) = scope::resolve_scope_key();
        let scope_path = scope::scope_file_path(&ctx, &scope_key);
        let prior = ScopePointer {
            harness: Harness::Pi,
            session_id: "0195-pi-old".to_string(),
            session_path: prior_jsonl.to_string_lossy().into_owned(),
            model: Some("claude-sonnet-5-5".to_string()),
            thinking: None,
            live: false,
            pi_ui: false,
            updated_at: 200,
            ref_name: None,
        };
        scope::write_pointer_atomic(&scope_path, &prior).unwrap();

        let cfg = Config::default();
        let mut req = base_req();
        req.harness = Some(Harness::Codex);
        req.continue_session = true;
        req.prompt = Some("Now write integration tests".to_string());

        let prepared = prepare_launch(&req, &cfg, &ctx).unwrap();
        assert_eq!(prepared.pointer.harness, Harness::Codex);
        assert_ne!(prepared.pointer.session_id, prior.session_id);
        assert!(prepared.handoff_used);
        assert_eq!(prepared.action, "handoff");

        let prompt_arg = prepared.spec.args.last().unwrap();
        assert!(prompt_arg.contains("[YYLO cross-harness handoff from pi]"));
        assert!(prompt_arg.contains("Refactor auth"));
        assert!(prompt_arg.contains("Now write integration tests"));
        assert!(!prompt_arg.contains("sk-secret12345678901234"));

        let dry_json = format_dry_run_json(&prepared);
        assert!(dry_json.contains("\"harness\":\"codex\""));
        assert!(dry_json.contains("\"handoff_used\":true"));
        assert!(dry_json.contains("\"scope_file\":"));

        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fork_on_pi_copies_prior_jsonl_into_new_sharded_path() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, ctx) = temp_ctx("fork_pi");
        env::set_var("YYLO_SCOPE", "test-scope-fork");

        let prior_jsonl = root.join("old_pi.jsonl");
        fs::write(
            &prior_jsonl,
            "{\"type\":\"session\",\"version\":3,\"id\":\"old-pi-id\",\"cwd\":\"/tmp\"}\n\
             {\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"hello fork\"}}\n",
        )
        .unwrap();

        let (scope_key, _) = scope::resolve_scope_key();
        let scope_path = scope::scope_file_path(&ctx, &scope_key);
        let prior = ScopePointer {
            harness: Harness::Pi,
            session_id: "old-pi-id".to_string(),
            session_path: prior_jsonl.to_string_lossy().into_owned(),
            model: None,
            thinking: None,
            live: false,
            pi_ui: false,
            updated_at: 300,
            ref_name: None,
        };
        scope::write_pointer_atomic(&scope_path, &prior).unwrap();

        let cfg = Config::default();
        let mut req = base_req();
        req.continue_session = true;
        req.fork = true;

        let prepared = prepare_launch(&req, &cfg, &ctx).unwrap();
        assert_eq!(prepared.action, "fork");
        assert_ne!(prepared.pointer.session_id, "old-pi-id");
        assert_ne!(prepared.pointer.session_path, prior.session_path);

        let forked_body = fs::read_to_string(&prepared.pointer.session_path).unwrap();
        assert!(forked_body.contains(&prepared.pointer.session_id));
        assert!(forked_body.contains("hello fork"));

        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn meta_passthrough_flags_do_not_clobber_scope_or_leak_orphan_jsonl() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, ctx) = temp_ctx("meta_passthrough");
        env::set_var("YYLO_SCOPE", "test-scope-meta");
        env::set_var("YYLO_DRY_RUN_EXEC", "1");

        let cfg = Config::default();
        let (scope_key, _) = scope::resolve_scope_key();
        let scope_path = scope::scope_file_path(&ctx, &scope_key);
        let original = ScopePointer {
            harness: Harness::Pi,
            session_id: "0195-real-active-session".to_string(),
            session_path: root.join("real.jsonl").to_string_lossy().into_owned(),
            model: Some("gpt-6-astra".to_string()),
            thinking: None,
            live: true,
            pi_ui: false,
            updated_at: 777,
            ref_name: None,
        };
        scope::write_pointer_atomic(&scope_path, &original).unwrap();

        for flag in ["--version", "--help", "--list-models", "-v"] {
            let mut req = base_req();
            req.harness = Some(Harness::Pi);
            req.extra_args = vec![flag.to_string()];

            let prep = prepare_launch(&req, &cfg, &ctx).unwrap();
            assert!(!prep.persist_state, "meta flag {flag} must not persist state");
            assert!(prep.pointer.session_path.is_empty());
            assert!(!prep.spec.args.contains(&"--session".to_string()));

            let code = prepare_and_exec(&req, &cfg, &ctx).unwrap();
            assert_eq!(code, 0);
        }

        // Original scope pointer must remain completely untouched, and no sharded s/ files leaked!
        let after = scope::read_pointer(&scope_path).unwrap().unwrap();
        assert_eq!(after, original);
        assert!(!ctx.state_dir.join("s").exists(), "must not leak orphan .jsonl files");
        assert!(!ctx.state_dir.join("history.jsonl").exists(), "must not pollute history.jsonl");

        env::remove_var("YYLO_DRY_RUN_EXEC");
        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_scope_pointer_recovers_cleanly_on_cc() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, ctx) = temp_ctx("corrupt_cc");
        env::set_var("YYLO_SCOPE", "test-scope-corrupt-cc");
        env::set_var("YYLO_DRY_RUN_EXEC", "1");

        let (scope_key, _) = scope::resolve_scope_key();
        let scope_path = scope::scope_file_path(&ctx, &scope_key);
        fs::create_dir_all(scope_path.parent().unwrap()).unwrap();
        fs::write(&scope_path, "harness=invalid_bogus\ncorrupted_bytes\n").unwrap();

        let cfg = Config::default();
        let mut req = base_req();
        req.continue_session = true;
        let code = prepare_and_exec(&req, &cfg, &ctx).unwrap();
        assert_eq!(code, 0);

        // Corrupt scope file must now be cleanly replaced with a valid pointer!
        let recovered = scope::read_pointer(&scope_path).unwrap().unwrap();
        assert_eq!(recovered.harness, Harness::Pi);
        assert!(!recovered.session_id.is_empty());

        env::remove_var("YYLO_DRY_RUN_EXEC");
        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ygl_to_ygg_cc_never_passes_synthetic_pi_uuid_as_agy_conversation() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, ctx) = temp_ctx("ygl_ygg_cc");
        env::set_var("YYLO_SCOPE", "test-scope-ygl-ygg");

        let (scope_key, _) = scope::resolve_scope_key();
        let scope_path = scope::scope_file_path(&ctx, &scope_key);

        // 1. ygl JSONL without ACP entry yet -> ygg cc must fall back to `-c`, NOT synthetic UUIDv7
        let ygl_no_acp = root.join("ygl_no_acp.jsonl");
        fs::write(
            &ygl_no_acp,
            "{\"type\":\"session\",\"version\":3,\"id\":\"0195-synthetic-pi-uuid\"}\n",
        )
        .unwrap();
        scope::write_pointer_atomic(
            &scope_path,
            &ScopePointer {
                harness: Harness::Agy,
                session_id: "0195-synthetic-pi-uuid".to_string(),
                session_path: ygl_no_acp.to_string_lossy().into_owned(),
                model: None,
                thinking: None,
                live: true,
                pi_ui: true,
                updated_at: 100,
                ref_name: None,
            },
        )
        .unwrap();

        let cfg = Config::default();
        let mut ygg_cc = base_req();
        ygg_cc.harness = Some(Harness::Agy);
        ygg_cc.pi_ui = false;
        ygg_cc.continue_session = true;

        let prep1 = prepare_launch(&ygg_cc, &cfg, &ctx).unwrap();
        assert!(prep1.spec.args.contains(&"-c".to_string()));
        assert!(!prep1.spec.args.contains(&"0195-synthetic-pi-uuid".to_string()));

        // 2. ygl JSONL WITH real yylo-antigravity-session entry -> ygg cc extracts real ACP ID!
        let ygl_with_acp = root.join("ygl_with_acp.jsonl");
        fs::write(
            &ygl_with_acp,
            "{\"type\":\"session\",\"version\":3,\"id\":\"0195-synthetic-pi-uuid\"}\n\
             {\"type\":\"custom\",\"customType\":\"yylo-antigravity-session\",\"data\":{\"sessionId\":\"real-acp-conv-99\"}}\n",
        )
        .unwrap();
        scope::write_pointer_atomic(
            &scope_path,
            &ScopePointer {
                harness: Harness::Agy,
                session_id: "0195-synthetic-pi-uuid".to_string(),
                session_path: ygl_with_acp.to_string_lossy().into_owned(),
                model: None,
                thinking: None,
                live: true,
                pi_ui: true,
                updated_at: 101,
                ref_name: None,
            },
        )
        .unwrap();
        let prep2 = prepare_launch(&ygg_cc, &cfg, &ctx).unwrap();
        assert!(prep2
            .spec
            .args
            .windows(2)
            .any(|w| w == ["--conversation", "real-acp-conv-99"]));

        // 3. Verified direct ygg (`agy:verified`) -> ygl cc preserves verified ID via YYLO_ANTIGRAVITY_SESSION!
        let fake_ext = root.join("antigravity.js");
        fs::write(&fake_ext, "export default function() {}\n").unwrap();
        let prev_ext = env::var_os("YYLO_ANTIGRAVITY_PI_EXTENSION");
        env::set_var("YYLO_ANTIGRAVITY_PI_EXTENSION", &fake_ext);

        scope::write_pointer_atomic(
            &scope_path,
            &ScopePointer {
                harness: Harness::Agy,
                session_id: "verified-agy-conv-55".to_string(),
                session_path: AGY_VERIFIED_MARKER.to_string(),
                model: None,
                thinking: None,
                live: true,
                pi_ui: false,
                updated_at: 102,
                ref_name: None,
            },
        )
        .unwrap();
        let mut ygl_cc = base_req();
        ygl_cc.harness = Some(Harness::Agy);
        ygl_cc.pi_ui = true;
        ygl_cc.continue_session = true;
        let prep3 = prepare_launch(&ygl_cc, &cfg, &ctx).unwrap();
        assert!(prep3
            .spec
            .env_set
            .iter()
            .any(|(k, v)| k == "YYLO_ANTIGRAVITY_SESSION" && v == "verified-agy-conv-55"));

        match prev_ext {
            Some(v) => env::set_var("YYLO_ANTIGRAVITY_PI_EXTENSION", v),
            None => env::remove_var("YYLO_ANTIGRAVITY_PI_EXTENSION"),
        }
        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn round2_fork_existing_ref_preserves_parent_ref_while_fork_new_ref_parks_fork() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, ctx) = temp_ctx("fork_existing_ref");
        env::set_var("YYLO_SCOPE", "test-scope-fork-ref");
        env::set_var("YYLO_DRY_RUN_EXEC", "1");

        let main_jsonl = root.join("main_pi.jsonl");
        fs::write(
            &main_jsonl,
            "{\"type\":\"session\",\"version\":3,\"id\":\"main-sid-1\",\"cwd\":\"/tmp\"}\n\
             {\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"main conversation\"}}\n",
        )
        .unwrap();

        let main_ref_path = scope::ref_file_path(&ctx, "main").unwrap();
        let main_ptr = ScopePointer {
            harness: Harness::Pi,
            session_id: "main-sid-1".to_string(),
            session_path: main_jsonl.to_string_lossy().into_owned(),
            model: Some("gpt-6-astra".to_string()),
            thinking: None,
            live: true,
            pi_ui: false,
            updated_at: 500,
            ref_name: Some("main".to_string()),
        };
        scope::write_pointer_atomic(&main_ref_path, &main_ptr).unwrap();

        let cfg = Config::default();

        // 1. `yy fork @main` (existing ref) -> forks FROM @main into active scope, preserves refs/main!
        let mut fork_existing = base_req();
        fork_existing.fork = true;
        fork_existing.continue_session = true;
        fork_existing.ref_name = Some("main".to_string());
        assert_eq!(prepare_and_exec(&fork_existing, &cfg, &ctx).unwrap(), 0);

        let main_after = scope::read_pointer(&main_ref_path).unwrap().unwrap();
        assert_eq!(
            main_after, main_ptr,
            "yy fork @existing must NOT overwrite the existing @main ref!"
        );

        let (scope_key, _) = scope::resolve_scope_key();
        let scope_after = scope::read_pointer(&scope::scope_file_path(&ctx, &scope_key))
            .unwrap()
            .unwrap();
        assert_ne!(scope_after.session_id, "main-sid-1");
        assert_eq!(scope_after.ref_name, None);
        let forked_body = fs::read_to_string(&scope_after.session_path).unwrap();
        assert!(forked_body.contains("main conversation"));
        assert!(forked_body.contains(&scope_after.session_id));

        // 2. `yy fork @exp` (new ref) -> forks active scope and parks it at refs/exp!
        let mut fork_new = base_req();
        fork_new.fork = true;
        fork_new.continue_session = true;
        fork_new.ref_name = Some("exp".to_string());
        assert_eq!(prepare_and_exec(&fork_new, &cfg, &ctx).unwrap(), 0);

        let exp_ptr = scope::read_pointer(&scope::ref_file_path(&ctx, "exp").unwrap())
            .unwrap()
            .expect("refs/exp must be created");
        assert_eq!(exp_ptr.ref_name.as_deref(), Some("exp"));
        assert_ne!(exp_ptr.session_id, scope_after.session_id);

        env::remove_var("YYLO_DRY_RUN_EXEC");
        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn v041_handoff_uses_ctx_cwd_ground_truth_and_synced_codex_agy_inject_transcript() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (root, mut ctx) = temp_ctx("synced_and_cwd_gt");
        env::set_var("YYLO_SCOPE", "test-scope-v041");

        // Create a real dirty git repo at `root/repo` (distinct from process current_dir!)
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        assert!(Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "init", "-q", "-b", "main"])
            .status()
            .unwrap()
            .success());
        fs::write(repo.join("unique_ctx_file.rs"), "fn a() {}\n").unwrap();
        assert!(Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "add", "unique_ctx_file.rs"])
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
        fs::write(repo.join("unique_ctx_file.rs"), "fn a() { let x = 1; }\n").unwrap();

        let canon_repo = fs::canonicalize(&repo).unwrap();
        ctx.cwd = canon_repo.clone();
        ctx.project_root = canon_repo.clone();
        ctx.git_common_dir = Some(canon_repo.join(".git"));

        // Seed a synced Codex snapshot under `<state_dir>/synced/feat_codex.jsonl`
        let synced_dir = ctx.state_dir.join("synced");
        fs::create_dir_all(&synced_dir).unwrap();
        let synced_codex = synced_dir.join("feat_codex.jsonl");
        fs::write(
            &synced_codex,
            "{\"type\":\"session\",\"version\":3,\"id\":\"foreign-codex-uuid\",\"timestamp\":\"2026-12-26T00:00:00Z\",\"cwd\":\"synced\"}\n\
             {\"type\":\"message\",\"id\":\"s0001\",\"parentId\":null,\"timestamp\":\"2026-12-26T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"Synced Codex task context\"}}\n",
        )
        .unwrap();
        scope::write_pointer_atomic(
            &scope::ref_file_path(&ctx, "feat_codex").unwrap(),
            &ScopePointer {
                harness: Harness::Codex,
                session_id: "foreign-codex-uuid".to_string(),
                session_path: synced_codex.to_string_lossy().into_owned(),
                model: None,
                thinking: None,
                live: true,
                pi_ui: false,
                updated_at: 100,
                ref_name: Some("feat_codex".to_string()),
            },
        )
        .unwrap();

        let cfg = Config::default();
        let mut req = base_req();
        req.continue_session = true;
        req.ref_name = Some("feat_codex".to_string());
        req.prompt = Some("continue here".to_string());
        let prep = prepare_launch(&req, &cfg, &ctx).unwrap();

        assert!(prep.handoff_used, "synced codex resume must use handoff");
        assert!(
            !prep.spec.args.iter().any(|a| a == "foreign-codex-uuid"),
            "must NEVER pass foreign machine codex UUID to codex resume: {:?}",
            prep.spec.args
        );
        assert!(
            !prep.spec.args.iter().any(|a| a == "resume"),
            "must launch fresh local codex session with handoff prompt: {:?}",
            prep.spec.args
        );
        let joined = prep.spec.args.join(" ");
        assert!(joined.contains("Synced Codex task context"), "{joined}");
        assert!(
            joined.contains("unique_ctx_file.rs"),
            "ground truth must come from ctx.cwd, not process current_dir: {joined}"
        );

        // Seed a synced Direct-Agy snapshot under `<state_dir>/synced/feat_agy.jsonl`
        let synced_agy = synced_dir.join("feat_agy.jsonl");
        fs::write(
            &synced_agy,
            "{\"type\":\"session\",\"version\":3,\"id\":\"foreign-agy-uuid\",\"timestamp\":\"2026-12-26T00:00:00Z\",\"cwd\":\"synced\"}\n\
             {\"type\":\"message\",\"id\":\"s0001\",\"parentId\":null,\"timestamp\":\"2026-12-26T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"Synced Agy task context\"}}\n",
        )
        .unwrap();
        scope::write_pointer_atomic(
            &scope::ref_file_path(&ctx, "feat_agy").unwrap(),
            &ScopePointer {
                harness: Harness::Agy,
                session_id: "foreign-agy-uuid".to_string(),
                session_path: synced_agy.to_string_lossy().into_owned(),
                model: None,
                thinking: None,
                live: true,
                pi_ui: false,
                updated_at: 100,
                ref_name: Some("feat_agy".to_string()),
            },
        )
        .unwrap();

        let mut agy_req = base_req();
        agy_req.continue_session = true;
        agy_req.ref_name = Some("feat_agy".to_string());
        let agy_prep = prepare_launch(&agy_req, &cfg, &ctx).unwrap();
        assert!(agy_prep.handoff_used, "synced direct agy resume must use handoff");
        assert!(
            !agy_prep.spec.args.iter().any(|a| a.contains("foreign-agy-uuid")),
            "must NEVER pass foreign machine agy UUID: {:?}",
            agy_prep.spec.args
        );
        let agy_joined = agy_prep.spec.args.join(" ");
        assert!(agy_joined.contains("Synced Agy task context"), "{agy_joined}");
        assert!(agy_joined.contains("unique_ctx_file.rs"), "{agy_joined}");

        env::remove_var("YYLO_SCOPE");
        let _ = fs::remove_dir_all(&root);
    }
}
