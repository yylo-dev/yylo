//! Lossless v2 (`.juno_task/`) -> v3 (`.yylo/` + O(1) scopes/refs + native `yylo-ledger`) migration.
//!
//! Strict safety invariants:
//! - 100% read-only on `.juno_task/` — never mutates, renames, or deletes any legacy file so
//!   instant rollback to v2 via `yylo-switch v2` is always guaranteed.
//! - `--dry-run` performs zero filesystem writes anywhere.
//! - `--apply` is idempotent: existing `.yylo/` files and v3 scope/ref pointers are preserved
//!   unless `--force` is explicitly set.
//! - Zero external crates (Rust stdlib only).

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config;
use crate::git;
use crate::plugin;
use crate::rules;
use crate::scope;
use crate::types::{Config, Harness, ProjectContext, ScopePointer};

const V3_RULES_TOKEN_TARGET: usize = 500;
const MAX_JSON_DEPTH: usize = 64;
const MAX_SCAN_DEPTH: usize = 4;
const MAX_SCAN_ENTRIES: usize = 100_000;

pub(crate) const V3_CORE_SKILLS: &[&str] = &[
    "yylo-v3-workflow",
    "yylo-ledger-v1",
    "yylo-flow",
    "yylo-v2-to-v3-migration",
];

pub(crate) const LEGACY_V2_SKILLS: &[&str] = &[
    "artifact-yylo",
    "benchmark-yylo",
    "kanban-workflow",
    "ledger-tasks-yylo",
    "plan-kanban-tasks",
    "plan-ledger-tasks-yylo",
    "ralph-loop",
    "ralph-loop-yylo",
    "understand-project",
    "understand-project-yylo",
    "wiki-yylo",
    "workflow-yylo",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SkillClassification {
    pub(crate) v3_core: Vec<String>,
    pub(crate) missing_v3_core: Vec<&'static str>,
    pub(crate) legacy_v2: Vec<String>,
    pub(crate) custom: Vec<String>,
}

/// Lists sorted skill directory names containing a `SKILL.md` file inside `dir`.
pub(crate) fn list_skills_in_dir(dir: &Path) -> Vec<String> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut names = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if name.starts_with('.') {
                    continue;
                }
                if p.is_dir() && p.join("SKILL.md").is_file() {
                    names.push(name.to_string());
                }
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

/// Classifies discovered skill names into v3 core skills, missing v3 core skills,
/// known legacy v2 `-yylo`/kanban/ralph skills, and custom project skills.
pub(crate) fn classify_skills(names: &[String]) -> SkillClassification {
    let mut present: BTreeSet<&str> = BTreeSet::new();
    let mut legacy_v2 = Vec::new();
    let mut custom = Vec::new();

    for name in names {
        let s = name.as_str();
        if !present.insert(s) {
            continue;
        }
        if V3_CORE_SKILLS.contains(&s) {
            // Added below in canonical V3_CORE_SKILLS order.
        } else if LEGACY_V2_SKILLS.contains(&s) {
            legacy_v2.push(name.clone());
        } else {
            custom.push(name.clone());
        }
    }

    let mut v3_core = Vec::new();
    let mut missing_v3_core = Vec::new();
    for &core in V3_CORE_SKILLS {
        if present.contains(core) {
            v3_core.push(core.to_string());
        } else {
            missing_v3_core.push(core);
        }
    }

    legacy_v2.sort();
    custom.sort();

    SkillClassification {
        v3_core,
        missing_v3_core,
        legacy_v2,
        custom,
    }
}

static TMP_MIGRATE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrateOptions {
    pub apply: bool,
    pub include_ledger: bool,
    pub force: bool,
    pub json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationItem {
    pub source: String,
    pub target: String,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    pub mode: String,
    pub project_root: PathBuf,
    pub items: Vec<MigrationItem>,
    pub ledger_command: Option<String>,
    pub warnings: Vec<String>,
}

/// Top-level CLI entrypoint for `yy migrate v2-to-v3`.
pub fn run_v2_to_v3(cwd: &Path, opts: &MigrateOptions) -> Result<u8, String> {
    let ctx = git::discover_project(cwd);
    let report = plan_or_apply(&ctx.project_root, &ctx, opts)?;

    if opts.json {
        println!("{}", render_report_json(&report));
    } else {
        print!("{}", render_report_text(&report));
    }

    if report.items.iter().any(|item| item.status == "error") {
        Ok(1)
    } else {
        Ok(0)
    }
}

/// Plans (`opts.apply == false`) or applies (`opts.apply == true`) a lossless v2 -> v3 migration
/// for `project_root` without ever modifying or deleting `.juno_task/`.
pub fn plan_or_apply(
    project_root: &Path,
    ctx: &ProjectContext,
    opts: &MigrateOptions,
) -> Result<MigrationReport, String> {
    let mut report = MigrationReport {
        mode: if opts.apply {
            "apply".to_string()
        } else {
            "dry-run".to_string()
        },
        project_root: project_root.to_path_buf(),
        items: Vec::new(),
        ledger_command: None,
        warnings: Vec::new(),
    };

    // 1. `.juno_task/config.json` -> `.yylo/config.toml`
    let cfg_migration = migrate_project_config(project_root, opts, &mut report)?;

    // 2. `.juno_task/config/task-workspace.json` -> `.yylo/flow.toml`
    migrate_flow_config(
        project_root,
        ctx,
        cfg_migration.is_v2_simple_mode,
        opts,
        &mut report,
    )?;

    // 3. `session_continuity.v2.json` -> v3 O(1) `scopes/` & `refs/` pointers
    migrate_session_continuity(
        project_root,
        ctx,
        cfg_migration.default_harness,
        opts,
        &mut report,
    )?;

    // 4. Legacy `.juno_task` ledger directories -> native Rust `yylo-ledger`
    migrate_legacy_ledger(project_root, opts, &mut report);

    // 5. `AGENTS.md` & `CLAUDE.md` advisory audit
    audit_project_rules(project_root, &mut report);

    // 6. `.agents/skills` advisory audit (v3 core vs legacy v2 vs custom + duplicate dirs)
    audit_project_skills(project_root, &mut report);

    Ok(report)
}

// ============================================================================
// Step 1: `.juno_task/config.json` -> `.yylo/config.toml`
// ============================================================================

fn ensure_yylo_dir_not_symlink(project_root: &Path) -> Result<(), String> {
    let yylo_dir = project_root.join(".yylo");
    if let Ok(meta) = fs::symlink_metadata(&yylo_dir) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to write migration output through symlinked directory '{}'",
                yylo_dir.display()
            ));
        }
    }
    Ok(())
}

/// Safely reads a legacy source file, refusing symlinks under `project_root` that escape
/// outside `project_root` (preventing symlink-based arbitrary file reads).
fn read_legacy_source_safe(project_root: &Path, source_path: &Path) -> Result<String, String> {
    if source_path.starts_with(project_root) {
        let canon_root = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
        let canon_src = fs::canonicalize(source_path).map_err(|e| {
            format!("failed to resolve '{}': {e}", source_path.display())
        })?;
        if !canon_src.starts_with(&canon_root) {
            return Err(format!(
                "refusing to follow symlink escaping project root: '{}'",
                source_path.display()
            ));
        }
    }
    fs::read_to_string(source_path)
        .map_err(|e| format!("failed to read '{}': {e}", source_path.display()))
}

struct ProjectConfigMigration {
    default_harness: Harness,
    is_v2_simple_mode: bool,
}

fn has_simple_init_marker(project_root: &Path) -> bool {
    let marker = project_root.join(".juno_task").join("simple-init.json");
    fs::symlink_metadata(&marker)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

fn migrate_project_config(
    project_root: &Path,
    opts: &MigrateOptions,
    report: &mut MigrationReport,
) -> Result<ProjectConfigMigration, String> {
    let source_path = project_root.join(".juno_task").join("config.json");
    let target_path = config::project_config_path(project_root);
    let source_label = ".juno_task/config.json".to_string();
    let target_label = ".yylo/config.toml".to_string();
    let has_simple_init = has_simple_init_marker(project_root);

    if fs::symlink_metadata(&source_path).is_err() && !source_path.is_file() {
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "not_found".to_string(),
            detail: "no legacy .juno_task/config.json present".to_string(),
        });
        return Ok(ProjectConfigMigration {
            default_harness: Harness::Pi,
            is_v2_simple_mode: has_simple_init,
        });
    }

    let raw = match read_legacy_source_safe(project_root, &source_path) {
        Ok(s) => s,
        Err(err) => {
            report.warnings.push(err.clone());
            report.items.push(MigrationItem {
                source: source_label,
                target: target_label,
                status: "error".to_string(),
                detail: err,
            });
            return Ok(ProjectConfigMigration {
                default_harness: Harness::Pi,
                is_v2_simple_mode: has_simple_init,
            });
        }
    };
    let json = match parse_json(&raw) {
        Ok(v) => v,
        Err(err) => {
            let msg = format!("failed to parse .juno_task/config.json: {err}");
            report.warnings.push(msg.clone());
            report.items.push(MigrationItem {
                source: source_label,
                target: target_label,
                status: "error".to_string(),
                detail: msg,
            });
            return Ok(ProjectConfigMigration {
                default_harness: Harness::Pi,
                is_v2_simple_mode: has_simple_init,
            });
        }
    };

    let Some(root_obj) = json.as_object() else {
        let msg = "legacy .juno_task/config.json root must be a JSON object".to_string();
        report.warnings.push(msg.clone());
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "error".to_string(),
            detail: msg,
        });
        return Ok(ProjectConfigMigration {
            default_harness: Harness::Pi,
            is_v2_simple_mode: has_simple_init,
        });
    };

    let config_says_simple = root_obj
        .get("controllerWorkspace")
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("mode"))
        .and_then(JsonValue::as_str)
        .map(|s| s.trim().eq_ignore_ascii_case("simple"))
        .unwrap_or(false);
    let is_v2_simple_mode = config_says_simple || has_simple_init;

    if root_obj.get("skipHooks").and_then(JsonValue::as_bool) == Some(true) {
        report.warnings.push(
            "legacy config.json had skipHooks=true; v3 uses code-enforced [safeguards] (pass --no-hooks on individual launches to bypass)".to_string(),
        );
    }

    if let Some(env_file_path) = root_obj
        .get("envFilePath")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        report.warnings.push(format!(
            "legacy config.json set envFilePath='{env_file_path}'; .env* files are protected by v3 deny_paths and .juno_task/ stays read-only"
        ));
    }

    let mut cfg = Config::default();

    if let Some(raw_subagent) = root_obj.get("defaultSubagent").and_then(JsonValue::as_str) {
        let trimmed = raw_subagent.trim();
        if !trimmed.is_empty() {
            if let Some(h) = Harness::parse(trimmed) {
                cfg.default_harness = h;
            } else {
                report.warnings.push(format!(
                    "legacy defaultSubagent '{trimmed}' is not a native v3 harness (pi/codex/agy); keeping default '{}'",
                    cfg.default_harness.as_str()
                ));
            }
        }
    }

    let mut explicit_default_models = BTreeSet::new();
    if let Some(models_obj) = root_obj.get("defaultModels").and_then(JsonValue::as_object) {
        for (raw_harness, val) in models_obj {
            if let Some(model) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let norm_harness = normalize_harness_key(raw_harness);
                if Harness::parse(raw_harness).is_none() {
                    report.warnings.push(format!(
                        "legacy defaultModels key '{raw_harness}' is not a native v3 harness; preserved under [models].{norm_harness}"
                    ));
                }
                explicit_default_models.insert(norm_harness.clone());
                cfg.default_models.insert(norm_harness, model.to_string());
            }
        }
    }

    if let Some(default_model) = root_obj
        .get("defaultModel")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let h_key = cfg.default_harness.as_str().to_string();
        if !explicit_default_models.contains(&h_key) {
            cfg.default_models.insert(h_key, default_model.to_string());
        }
    }

    let mut shortcut_count = 0usize;
    if let Some(shortcuts_obj) = root_obj
        .get("modelShortcuts")
        .and_then(JsonValue::as_object)
    {
        for (k, val) in shortcuts_obj {
            if let Some(nested) = val.as_object() {
                let norm_harness = normalize_harness_key(k);
                for (raw_alias, model_val) in nested {
                    let alias = raw_alias.trim().trim_start_matches(':').trim();
                    if alias.is_empty() {
                        continue;
                    }
                    if let Some(model) = model_val.as_str().map(str::trim).filter(|s| !s.is_empty())
                    {
                        cfg.tiers
                            .entry(norm_harness.clone())
                            .or_default()
                            .insert(alias.to_string(), model.to_string());
                        shortcut_count += 1;
                    }
                }
            } else if let Some(model) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let alias = k.trim().trim_start_matches(':').trim();
                if !alias.is_empty() {
                    cfg.tiers
                        .entry(cfg.default_harness.as_str().to_string())
                        .or_default()
                        .insert(alias.to_string(), model.to_string());
                    shortcut_count += 1;
                }
            }
        }
    }

    let summary = format!(
        "harness={}, {} default model(s), {} tier shortcut(s)",
        cfg.default_harness.as_str(),
        cfg.default_models.len(),
        shortcut_count
    );

    if fs::symlink_metadata(&target_path).is_ok() && !opts.force {
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "skipped".to_string(),
            detail: format!(
                ".yylo/config.toml already exists ({summary}; re-run with --force to overwrite)"
            ),
        });
    } else if !opts.apply {
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "planned".to_string(),
            detail: format!("would write .yylo/config.toml ({summary})"),
        });
    } else {
        ensure_yylo_dir_not_symlink(project_root)?;
        config::write_project_config(project_root, &cfg)?;
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "applied".to_string(),
            detail: format!("wrote .yylo/config.toml ({summary})"),
        });
    }

    Ok(ProjectConfigMigration {
        default_harness: cfg.default_harness,
        is_v2_simple_mode,
    })
}

fn normalize_harness_key(raw: &str) -> String {
    Harness::parse(raw)
        .map(|h| h.as_str().to_string())
        .unwrap_or_else(|| raw.trim().to_ascii_lowercase())
}

// ============================================================================
// Step 2: `.juno_task/config/task-workspace.json` -> `.yylo/flow.toml`
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
struct FlowHydrateSpec {
    cwd: String,
    lockfile: String,
    dir: String,
    install: Vec<String>,
    toolchain: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FlowCheckSpec {
    id: String,
    cwd: String,
    argv: Vec<String>,
    input_paths: Vec<String>,
    timeout_secs: Option<u64>,
}

fn migrate_flow_config(
    project_root: &Path,
    ctx: &ProjectContext,
    is_v2_simple_mode: bool,
    opts: &MigrateOptions,
    report: &mut MigrationReport,
) -> Result<(), String> {
    let source_path = project_root
        .join(".juno_task")
        .join("config")
        .join("task-workspace.json");
    let target_path = project_root.join(".yylo").join("flow.toml");
    let source_label = ".juno_task/config/task-workspace.json".to_string();
    let target_label = ".yylo/flow.toml".to_string();

    if fs::symlink_metadata(&source_path).is_err() && !source_path.is_file() {
        if is_v2_simple_mode {
            report.items.push(MigrationItem {
                source: source_label,
                target: target_label,
                status: "skipped".to_string(),
                detail: "v2 simple mode — .yylo/flow.toml not needed (run 'yy init --mode advanced' later if you want parallel worktrees)".to_string(),
            });
        } else {
            report.items.push(MigrationItem {
                source: source_label,
                target: target_label,
                status: "not_found".to_string(),
                detail: "no legacy .juno_task/config/task-workspace.json present".to_string(),
            });
        }
        return Ok(());
    }

    let raw = match read_legacy_source_safe(project_root, &source_path) {
        Ok(s) => s,
        Err(err) => {
            report.warnings.push(err.clone());
            report.items.push(MigrationItem {
                source: source_label,
                target: target_label,
                status: "error".to_string(),
                detail: err,
            });
            return Ok(());
        }
    };
    let json = match parse_json(&raw) {
        Ok(v) => v,
        Err(err) => {
            let msg = format!("failed to parse .juno_task/config/task-workspace.json: {err}");
            report.warnings.push(msg.clone());
            report.items.push(MigrationItem {
                source: source_label,
                target: target_label,
                status: "error".to_string(),
                detail: msg,
            });
            return Ok(());
        }
    };

    let Some(root_obj) = json.as_object() else {
        let msg = "legacy task-workspace.json root must be a JSON object".to_string();
        report.warnings.push(msg.clone());
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "error".to_string(),
            detail: msg,
        });
        return Ok(());
    };

    let target_ref = root_obj
        .get("target_ref")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let branch_prefix = extract_and_validate_branch_prefix(
        root_obj.get("branch_prefix").and_then(JsonValue::as_str),
        &mut report.warnings,
    );

    let hydrates = if let Some(raw_hydration) = root_obj
        .get("hydration_workflow")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        extract_flow_hydrates(
            project_root,
            ctx,
            target_ref.as_deref(),
            raw_hydration,
            &mut report.warnings,
        )
    } else {
        Vec::new()
    };

    let auto_clean = root_obj
        .get("cleanup")
        .and_then(JsonValue::as_object)
        .and_then(|c| c.get("after_merge"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    let mut checks: Vec<FlowCheckSpec> = Vec::new();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();

    if let Some(focused) = root_obj
        .get("focused_validation")
        .and_then(JsonValue::as_array)
    {
        for (idx, item) in focused.iter().enumerate() {
            if let Some(obj) = item.as_object() {
                if let Some(spec) = extract_flow_check(
                    obj,
                    &format!("focused-{}", idx + 1),
                    &[],
                    &mut seen_ids,
                    &mut report.warnings,
                ) {
                    checks.push(spec);
                }
            }
        }
    }

    if let Some(profiles) = root_obj
        .get("validation_profiles")
        .and_then(JsonValue::as_array)
    {
        for (p_idx, profile) in profiles.iter().enumerate() {
            let Some(p_obj) = profile.as_object() else {
                continue;
            };
            let profile_id = p_obj
                .get("id")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("profile-{}", p_idx + 1));
            let path_roots = extract_string_list(p_obj.get("path_roots"));

            if let Some(commands) = p_obj.get("commands").and_then(JsonValue::as_array) {
                for (c_idx, cmd) in commands.iter().enumerate() {
                    if let Some(cmd_obj) = cmd.as_object() {
                        let fallback_id = format!("{profile_id}-{}", c_idx + 1);
                        if let Some(spec) = extract_flow_check(
                            cmd_obj,
                            &fallback_id,
                            &path_roots,
                            &mut seen_ids,
                            &mut report.warnings,
                        ) {
                            checks.push(spec);
                        }
                    }
                }
            }
        }
    }

    let legacy_script_checks: Vec<&str> = checks
        .iter()
        .filter(|c| check_references_legacy_juno_scripts(c))
        .map(|c| c.id.as_str())
        .collect();
    if !legacy_script_checks.is_empty() {
        report.warnings.push(format!(
            "migrated {} flow check(s) referencing legacy .juno_task/scripts/ ({}); keep during v2->v3 bake-in, then update or remove them from .yylo/flow.toml before deleting .juno_task/scripts/",
            legacy_script_checks.len(),
            legacy_script_checks.join(", ")
        ));
    }

    let rendered = render_flow_toml(
        target_ref.as_deref(),
        branch_prefix.as_deref(),
        auto_clean,
        &hydrates,
        &checks,
    );
    let summary = format!(
        "target={}, branch_prefix={}, auto_clean={}, {} hydrate(s), {} check(s)",
        target_ref.as_deref().unwrap_or("<auto>"),
        branch_prefix.as_deref().unwrap_or("task/"),
        auto_clean,
        hydrates.len(),
        checks.len()
    );

    if fs::symlink_metadata(&target_path).is_ok() && !opts.force {
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "skipped".to_string(),
            detail: format!(
                ".yylo/flow.toml already exists ({summary}; re-run with --force to overwrite)"
            ),
        });
    } else if !opts.apply {
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "planned".to_string(),
            detail: format!("would write .yylo/flow.toml ({summary})"),
        });
    } else {
        ensure_yylo_dir_not_symlink(project_root)?;
        write_project_file_atomic(&target_path, rendered.as_bytes())?;
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "applied".to_string(),
            detail: format!("wrote .yylo/flow.toml ({summary})"),
        });
    }

    Ok(())
}

fn extract_and_validate_branch_prefix(
    raw: Option<&str>,
    warnings: &mut Vec<String>,
) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let stripped = raw.strip_prefix("refs/heads/").unwrap_or(raw);
    match validate_branch_prefix(stripped) {
        Ok(()) => Some(stripped.to_string()),
        Err(err) => {
            warnings.push(format!(
                "ignoring invalid branch_prefix '{raw}' in task-workspace.json ({err}); falling back to default 'task/'"
            ));
            None
        }
    }
}

fn validate_branch_prefix(prefix: &str) -> Result<(), String> {
    if prefix.is_empty() {
        return Err("branch_prefix must not be empty".to_string());
    }
    let trimmed = prefix.strip_suffix('/').unwrap_or(prefix);
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.ends_with('.')
        || trimmed.contains("..")
        || trimmed.contains("//")
        || trimmed.contains("@{")
        || trimmed == "@"
    {
        return Err(format!("invalid branch_prefix syntax: {prefix:?}"));
    }
    for ch in trimmed.chars() {
        let code = ch as u32;
        if code < 0x20
            || code == 0x7f
            || ch.is_whitespace()
            || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        {
            return Err(format!("invalid character in branch_prefix: {prefix:?}"));
        }
    }
    for part in trimmed.split('/') {
        if part.is_empty() || part.starts_with('.') || part.ends_with(".lock") {
            return Err(format!(
                "invalid path component in branch_prefix: {prefix:?}"
            ));
        }
    }
    Ok(())
}

fn git_cmd_clean(repo_root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_root);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn is_safe_git_rev(rev: &str) -> bool {
    !rev.is_empty()
        && !rev.starts_with('-')
        && !rev.contains(':')
        && !rev.contains("..")
        && !rev
            .bytes()
            .any(|b| b == 0 || b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
}

fn normalize_safe_relative_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path must not be empty".to_string());
    }
    if trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.contains('\\')
        || trimmed
            .bytes()
            .any(|b| b == 0 || b < 0x20 || b == 0x7f)
    {
        return Err(format!("unsafe relative path {raw:?}"));
    }
    let mut parts: Vec<String> = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 path component in {raw:?}"))?;
                if s.is_empty() {
                    continue;
                }
                parts.push(s.to_string());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path traversal or absolute path disallowed: {raw:?}"));
            }
        }
    }
    if parts.is_empty() {
        return Err(format!("path resolves to empty relative path: {raw:?}"));
    }
    Ok(parts.join("/"))
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct HydrationYamlStep {
    dependency_root: Option<String>,
    outputs: Vec<String>,
}

fn extract_flow_hydrates(
    project_root: &Path,
    ctx: &ProjectContext,
    target_ref: Option<&str>,
    raw_hydration_path: &str,
    warnings: &mut Vec<String>,
) -> Vec<FlowHydrateSpec> {
    let rel_path = match normalize_safe_relative_path(raw_hydration_path) {
        Ok(p) => p,
        Err(err) => {
            warnings.push(format!(
                "skipping hydration_workflow '{raw_hydration_path}': {err}"
            ));
            return Vec::new();
        }
    };

    let disk_path = project_root.join(&rel_path);
    let yaml_content = if fs::symlink_metadata(&disk_path).is_ok() {
        match read_legacy_source_safe(project_root, &disk_path) {
            Ok(s) => s,
            Err(err) => {
                warnings.push(format!(
                    "skipping hydration_workflow '{raw_hydration_path}': {err}"
                ));
                return Vec::new();
            }
        }
    } else if ctx.git_common_dir.is_some() {
        let Some(tref) = target_ref else {
            warnings.push(format!(
                "hydration_workflow '{raw_hydration_path}' not found on disk and no target_ref available for git fallback"
            ));
            return Vec::new();
        };
        if !is_safe_git_rev(tref) {
            warnings.push(format!(
                "skipping git fallback for hydration_workflow '{raw_hydration_path}': unsafe target_ref '{tref}'"
            ));
            return Vec::new();
        }
        let spec = format!("{tref}:{rel_path}");
        match git_cmd_clean(project_root).args(["show", &spec]).output() {
            Ok(out) if out.status.success() => match String::from_utf8(out.stdout) {
                Ok(s) => s,
                Err(_) => {
                    warnings.push(format!(
                        "skipping hydration_workflow '{raw_hydration_path}': non-UTF-8 content in '{spec}'"
                    ));
                    return Vec::new();
                }
            },
            Ok(_) | Err(_) => {
                warnings.push(format!(
                    "hydration_workflow '{raw_hydration_path}' not found on disk or in git ref '{tref}'"
                ));
                return Vec::new();
            }
        }
    } else {
        warnings.push(format!(
            "hydration_workflow '{raw_hydration_path}' not found on disk"
        ));
        return Vec::new();
    };

    let steps = parse_hydration_workflow_yaml(&yaml_content);
    let mut hydrates = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();

    for step in steps {
        let norm_dep = match step.dependency_root.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(".") | Some("./") => Some(".".to_string()),
            Some(dep) => match normalize_safe_relative_path(dep) {
                Ok(p) => Some(p),
                Err(err) => {
                    warnings.push(format!(
                        "skipping hydration step dependency_root '{dep}': {err}"
                    ));
                    continue;
                }
            },
        };

        for raw_out in step.outputs {
            let norm_out = match normalize_safe_relative_path(&raw_out) {
                Ok(p) => p,
                Err(err) => {
                    warnings.push(format!(
                        "skipping hydration output '{raw_out}': {err}"
                    ));
                    continue;
                }
            };

            let (cwd, dir) = match norm_dep.as_deref() {
                Some(".") => (".".to_string(), norm_out),
                Some(dep) => {
                    let prefix = format!("{dep}/");
                    if let Some(rest) = norm_out.strip_prefix(&prefix) {
                        if !rest.is_empty() {
                            (dep.to_string(), rest.to_string())
                        } else {
                            continue;
                        }
                    } else if let Some((parent, leaf)) = norm_out.rsplit_once('/') {
                        (parent.to_string(), leaf.to_string())
                    } else {
                        (dep.to_string(), norm_out)
                    }
                }
                None => {
                    if let Some((parent, leaf)) = norm_out.rsplit_once('/') {
                        (parent.to_string(), leaf.to_string())
                    } else {
                        (".".to_string(), norm_out)
                    }
                }
            };

            if cwd.is_empty() || dir.is_empty() || !seen.insert((cwd.clone(), dir.clone())) {
                continue;
            }

            if let Some(spec) =
                detect_hydrate_spec(project_root, ctx, target_ref, &cwd, &dir, warnings)
            {
                hydrates.push(spec);
            }
        }
    }

    hydrates
}

fn repo_file_exists(
    project_root: &Path,
    ctx: &ProjectContext,
    target_ref: Option<&str>,
    cwd: &str,
    filename: &str,
) -> bool {
    let rel = if cwd == "." {
        filename.to_string()
    } else {
        format!("{cwd}/{filename}")
    };
    if project_root.join(&rel).is_file() {
        return true;
    }
    if ctx.git_common_dir.is_some() {
        if let Some(tref) = target_ref.filter(|r| is_safe_git_rev(r)) {
            if let Ok(status) = git_cmd_clean(project_root)
                .args(["cat-file", "-e", &format!("{tref}:{rel}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
            {
                return status.success();
            }
        }
    }
    false
}

fn detect_hydrate_spec(
    project_root: &Path,
    ctx: &ProjectContext,
    target_ref: Option<&str>,
    cwd: &str,
    dir: &str,
    warnings: &mut Vec<String>,
) -> Option<FlowHydrateSpec> {
    let is_node_modules = dir == "node_modules" || dir.ends_with("/node_modules");
    let is_python_venv = matches!(dir, ".venv" | "venv")
        || dir.ends_with("/.venv")
        || dir.ends_with("/venv");

    if is_node_modules {
        if repo_file_exists(project_root, ctx, target_ref, cwd, "pnpm-lock.yaml") {
            return Some(FlowHydrateSpec {
                cwd: cwd.to_string(),
                lockfile: "pnpm-lock.yaml".to_string(),
                dir: dir.to_string(),
                install: vec![
                    "pnpm".to_string(),
                    "install".to_string(),
                    "--frozen-lockfile".to_string(),
                ],
                toolchain: vec!["node --version".to_string(), "pnpm --version".to_string()],
            });
        }
        if repo_file_exists(project_root, ctx, target_ref, cwd, "yarn.lock") {
            return Some(FlowHydrateSpec {
                cwd: cwd.to_string(),
                lockfile: "yarn.lock".to_string(),
                dir: dir.to_string(),
                install: vec![
                    "yarn".to_string(),
                    "install".to_string(),
                    "--frozen-lockfile".to_string(),
                ],
                toolchain: vec!["node --version".to_string(), "yarn --version".to_string()],
            });
        }
        // Explicitly probe `package-lock.json` and default to `package-lock.json` / `npm ci`
        // for `node_modules` outputs.
        let _ = repo_file_exists(project_root, ctx, target_ref, cwd, "package-lock.json");
        return Some(FlowHydrateSpec {
            cwd: cwd.to_string(),
            lockfile: "package-lock.json".to_string(),
            dir: dir.to_string(),
            install: vec!["npm".to_string(), "ci".to_string()],
            toolchain: vec!["node --version".to_string(), "npm --version".to_string()],
        });
    }

    if is_python_venv {
        if repo_file_exists(project_root, ctx, target_ref, cwd, "uv.lock") {
            return Some(FlowHydrateSpec {
                cwd: cwd.to_string(),
                lockfile: "uv.lock".to_string(),
                dir: dir.to_string(),
                install: vec!["uv".to_string(), "sync".to_string(), "--frozen".to_string()],
                toolchain: vec!["python3 --version".to_string(), "uv --version".to_string()],
            });
        }
        if repo_file_exists(project_root, ctx, target_ref, cwd, "poetry.lock") {
            return Some(FlowHydrateSpec {
                cwd: cwd.to_string(),
                lockfile: "poetry.lock".to_string(),
                dir: dir.to_string(),
                install: vec![
                    "poetry".to_string(),
                    "install".to_string(),
                    "--no-interaction".to_string(),
                ],
                toolchain: vec![
                    "python3 --version".to_string(),
                    "poetry --version".to_string(),
                ],
            });
        }
        if repo_file_exists(project_root, ctx, target_ref, cwd, "requirements.txt") {
            return Some(FlowHydrateSpec {
                cwd: cwd.to_string(),
                lockfile: "requirements.txt".to_string(),
                dir: dir.to_string(),
                install: vec![
                    "python3".to_string(),
                    "-m".to_string(),
                    "pip".to_string(),
                    "install".to_string(),
                    "-r".to_string(),
                    "requirements.txt".to_string(),
                ],
                toolchain: vec!["python3 --version".to_string()],
            });
        }
        if repo_file_exists(project_root, ctx, target_ref, cwd, "pyproject.toml") {
            return Some(FlowHydrateSpec {
                cwd: cwd.to_string(),
                lockfile: "pyproject.toml".to_string(),
                dir: dir.to_string(),
                install: vec![
                    "python3".to_string(),
                    "-m".to_string(),
                    "pip".to_string(),
                    "install".to_string(),
                    "-e".to_string(),
                    ".".to_string(),
                ],
                toolchain: vec!["python3 --version".to_string()],
            });
        }
    }

    warnings.push(format!(
        "skipping hydration output '{cwd}/{dir}': could not determine lockfile and install command"
    ));
    None
}

/// Zero-dependency parser for the `steps:` list in `worktree-hydration.yaml`, extracting
/// each step's `dependency_root` and `outputs` (supporting both flow `[...]` and block `- ...` lists).
fn parse_hydration_workflow_yaml(input: &str) -> Vec<HydrationYamlStep> {
    let trimmed_bom = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut steps: Vec<HydrationYamlStep> = Vec::new();
    let mut in_steps = false;
    let mut item_indent: Option<usize> = None;
    let mut field_indent: Option<usize> = None;
    let mut current: Option<HydrationYamlStep> = None;
    let mut in_outputs_block = false;
    let mut outputs_key_indent: usize = 0;

    for raw_line in trimmed_bom.lines() {
        let no_comment = strip_yaml_comment(raw_line);
        let trimmed = no_comment.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = no_comment
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();

        if !in_steps {
            if indent == 0 {
                if let Some((k, rest)) = trimmed.split_once(':') {
                    if k.trim() == "steps" && rest.trim().is_empty() {
                        in_steps = true;
                    }
                }
            }
            continue;
        }

        // Top-level key terminates `steps:` (unless `steps:` items themselves were at indent 0
        // and this line starts with `-`).
        if indent == 0 && !is_yaml_seq_item(trimmed) {
            if let Some(step) = current.take() {
                steps.push(step);
            }
            break;
        }

        if let Some(ii) = item_indent {
            if indent < ii {
                if let Some(step) = current.take() {
                    steps.push(step);
                }
                break;
            }
        }

        let is_new_step = match item_indent {
            None => is_yaml_seq_item(trimmed),
            Some(ii) => indent == ii && is_yaml_seq_item(trimmed),
        };

        if is_new_step {
            if let Some(step) = current.take() {
                steps.push(step);
            }
            item_indent = Some(indent);
            field_indent = None;
            in_outputs_block = false;
            let mut step = HydrationYamlStep::default();
            let after_dash = trimmed.strip_prefix('-').unwrap_or("").trim();
            if !after_dash.is_empty() {
                if let Some((k, v)) = after_dash.split_once(':') {
                    apply_hydration_step_field(
                        &mut step,
                        k.trim(),
                        v.trim(),
                        indent + 2,
                        &mut in_outputs_block,
                        &mut outputs_key_indent,
                    );
                }
            }
            current = Some(step);
            continue;
        }

        let Some(step) = current.as_mut() else {
            continue;
        };

        if in_outputs_block {
            if is_yaml_seq_item(trimmed) && indent >= outputs_key_indent {
                let item_raw = trimmed.strip_prefix('-').unwrap_or("").trim();
                let item = unquote_yaml_scalar(item_raw);
                if !item.is_empty() {
                    step.outputs.push(item);
                }
                continue;
            }
            if indent <= outputs_key_indent {
                in_outputs_block = false;
            } else {
                continue;
            }
        }

        if let Some(ii) = item_indent {
            if indent > ii {
                if field_indent.is_none() {
                    field_indent = Some(indent);
                }
                if field_indent == Some(indent) {
                    if let Some((k, v)) = trimmed.split_once(':') {
                        apply_hydration_step_field(
                            step,
                            k.trim(),
                            v.trim(),
                            indent,
                            &mut in_outputs_block,
                            &mut outputs_key_indent,
                        );
                    }
                }
            }
        }
    }

    if let Some(step) = current {
        steps.push(step);
    }

    steps
}

fn is_yaml_seq_item(trimmed: &str) -> bool {
    trimmed == "-"
        || trimmed.starts_with("- ")
        || trimmed.starts_with("-\t")
}

fn apply_hydration_step_field(
    step: &mut HydrationYamlStep,
    key: &str,
    val: &str,
    key_indent: usize,
    in_outputs_block: &mut bool,
    outputs_key_indent: &mut usize,
) {
    match key {
        "dependency_root" => {
            let unquoted = unquote_yaml_scalar(val);
            if !unquoted.is_empty() {
                step.dependency_root = Some(unquoted);
            }
        }
        "outputs" => {
            if val.is_empty() {
                *in_outputs_block = true;
                *outputs_key_indent = key_indent;
            } else if val.starts_with('[') {
                step.outputs.extend(parse_yaml_flow_list(val));
            } else {
                let unquoted = unquote_yaml_scalar(val);
                if !unquoted.is_empty() {
                    step.outputs.push(unquoted);
                }
            }
        }
        _ => {}
    }
}

fn strip_yaml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                    return &line[..i];
                }
                _ => {}
            }
        }
    }
    line
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(esc) = chars.next() {
                    match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        other => out.push(other),
                    }
                }
            } else {
                out.push(ch);
            }
        }
        return out.trim().to_string();
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        let inner = &trimmed[1..trimmed.len() - 1];
        return inner.replace("''", "'").trim().to_string();
    }
    trimmed.to_string()
}

fn parse_yaml_flow_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for ch in inner.chars() {
        if in_double {
            cur.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            cur.push(ch);
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => {
                    in_double = true;
                    cur.push(ch);
                }
                '\'' => {
                    in_single = true;
                    cur.push(ch);
                }
                ',' => {
                    let val = unquote_yaml_scalar(&cur);
                    if !val.is_empty() {
                        items.push(val);
                    }
                    cur.clear();
                }
                _ => cur.push(ch),
            }
        }
    }
    let val = unquote_yaml_scalar(&cur);
    if !val.is_empty() {
        items.push(val);
    }
    items
}

fn check_references_legacy_juno_scripts(check: &FlowCheckSpec) -> bool {
    mentions_legacy_juno_scripts(&check.cwd)
        || check
            .argv
            .iter()
            .any(|arg| mentions_legacy_juno_scripts(arg))
}

fn mentions_legacy_juno_scripts(s: &str) -> bool {
    let needle = ".juno_task/scripts";
    let mut rest = s;
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        let boundary_ok = match after.chars().next() {
            None => true,
            Some(c) => {
                c == '/'
                    || c == '\\'
                    || c.is_whitespace()
                    || matches!(c, '"' | '\'' | ';' | '&' | '|')
            }
        };
        if boundary_ok {
            return true;
        }
        rest = after;
    }
    false
}

fn extract_flow_check(
    obj: &BTreeMap<String, JsonValue>,
    fallback_id: &str,
    fallback_input_paths: &[String],
    seen_ids: &mut BTreeSet<String>,
    warnings: &mut Vec<String>,
) -> Option<FlowCheckSpec> {
    let raw_id = obj
        .get("id")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_id);

    let argv = extract_string_list(obj.get("argv"));
    if argv.is_empty() || argv[0].trim().is_empty() {
        warnings.push(format!(
            "skipping task-workspace check '{raw_id}': missing non-empty argv"
        ));
        return None;
    }

    let cwd = obj
        .get("cwd")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(".")
        .to_string();

    let timeout_secs = obj
        .get("timeout_seconds")
        .or_else(|| obj.get("timeout_secs"))
        .and_then(JsonValue::as_u64)
        .filter(|&t| t >= 1);

    let mut input_paths = extract_string_list(obj.get("input_paths"));
    if input_paths.is_empty() {
        input_paths = fallback_input_paths.to_vec();
    }

    let base_id = sanitize_check_id(raw_id, fallback_id);
    let unique_id = ensure_unique_id(&base_id, seen_ids, warnings);

    Some(FlowCheckSpec {
        id: unique_id,
        cwd,
        argv,
        input_paths,
        timeout_secs,
    })
}

fn sanitize_check_id(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_control() || ch.is_ascii_whitespace() {
            if !out.ends_with('-') {
                out.push('-');
            }
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn ensure_unique_id(
    base: &str,
    seen: &mut BTreeSet<String>,
    warnings: &mut Vec<String>,
) -> String {
    if seen.insert(base.to_string()) {
        return base.to_string();
    }
    for n in 2..=1000 {
        let candidate = format!("{base}-{n}");
        if seen.insert(candidate.clone()) {
            warnings.push(format!(
                "duplicate validation check id '{base}' disambiguated to '{candidate}'"
            ));
            return candidate;
        }
    }
    let fallback = format!("{base}-{}", seen.len() + 1);
    seen.insert(fallback.clone());
    fallback
}

fn extract_string_list(val: Option<&JsonValue>) -> Vec<String> {
    let Some(arr) = val.and_then(JsonValue::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn render_flow_toml(
    target: Option<&str>,
    branch_prefix: Option<&str>,
    auto_clean: bool,
    hydrates: &[FlowHydrateSpec],
    checks: &[FlowCheckSpec],
) -> String {
    let mut out = String::new();
    out.push_str(
        "# YYLO v0.3 flow configuration (migrated from .juno_task/config/task-workspace.json)\n\n",
    );
    if let Some(t) = target {
        out.push_str(&format!("target = {}\n", toml_quote(t)));
    }
    if let Some(bp) = branch_prefix {
        out.push_str(&format!("branch_prefix = {}\n", toml_quote(bp)));
    }
    out.push_str(&format!(
        "auto_clean = {}\n",
        if auto_clean { "true" } else { "false" }
    ));

    for hydrate in hydrates {
        out.push_str("\n[[hydrate]]\n");
        out.push_str(&format!("cwd = {}\n", toml_quote(&hydrate.cwd)));
        out.push_str(&format!("lockfile = {}\n", toml_quote(&hydrate.lockfile)));
        out.push_str(&format!("dir = {}\n", toml_quote(&hydrate.dir)));
        out.push_str(&format!(
            "install = {}\n",
            render_toml_array(&hydrate.install)
        ));
        if !hydrate.toolchain.is_empty() {
            out.push_str(&format!(
                "toolchain = {}\n",
                render_toml_array(&hydrate.toolchain)
            ));
        }
    }

    for check in checks {
        out.push_str("\n[[check]]\n");
        out.push_str(&format!("id = {}\n", toml_quote(&check.id)));
        out.push_str(&format!("cwd = {}\n", toml_quote(&check.cwd)));
        out.push_str(&format!("argv = {}\n", render_toml_array(&check.argv)));
        if !check.input_paths.is_empty() {
            out.push_str(&format!(
                "input_paths = {}\n",
                render_toml_array(&check.input_paths)
            ));
        }
        if let Some(secs) = check.timeout_secs {
            out.push_str(&format!("timeout_secs = {secs}\n"));
        }
    }

    out
}

fn write_project_file_atomic(target: &Path, content: &[u8]) -> Result<(), String> {
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create '{}': {e}", parent.display()))?;

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let pid = std::process::id();

    let (mut file, tmp_path) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = TMP_MIGRATE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o644);
            }
            match opts.open(&candidate) {
                Ok(f) => {
                    created = Some((f, candidate));
                    break;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "failed to create temp file '{}': {e}",
                        candidate.display()
                    ));
                }
            }
        }
        created.ok_or_else(|| {
            format!(
                "exhausted temp file candidates while writing '{}'",
                target.display()
            )
        })?
    };

    if let Err(e) = file
        .write_all(content)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_data())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to write '{}': {e}", tmp_path.display()));
    }
    drop(file);

    fs::rename(&tmp_path, target).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("failed to replace '{}': {e}", target.display())
    })?;

    Ok(())
}

// ============================================================================
// Step 3: `session_continuity.v2.json` -> v3 O(1) `scopes/` & `refs/` pointers
// ============================================================================

#[derive(Debug, Clone)]
struct PlannedRefPointer {
    branch_name: String,
    scope_id: String,
    pointer: ScopePointer,
}

#[derive(Debug, Clone)]
struct PlannedScopePointer {
    scope_key: String,
    pointer: ScopePointer,
}

fn migrate_session_continuity(
    project_root: &Path,
    ctx: &ProjectContext,
    default_harness: Harness,
    opts: &MigrateOptions,
    report: &mut MigrationReport,
) -> Result<(), String> {
    let Some(source_path) = find_session_continuity_file(project_root, ctx) else {
        report.items.push(MigrationItem {
            source: ".juno_task/state/session_continuity.v2.json".to_string(),
            target: format!("{}/refs", ctx.state_dir.display()),
            status: "not_found".to_string(),
            detail: "no legacy session_continuity.v2.json found".to_string(),
        });
        return Ok(());
    };

    let source_label = display_relative_or_abs(project_root, &source_path);
    let target_label = format!("{}/{{refs,scopes}}", ctx.state_dir.display());

    let raw = match read_legacy_source_safe(project_root, &source_path) {
        Ok(s) => s,
        Err(err) => {
            report.warnings.push(err.clone());
            report.items.push(MigrationItem {
                source: source_label,
                target: target_label,
                status: "error".to_string(),
                detail: err,
            });
            return Ok(());
        }
    };
    let json = match parse_json(&raw) {
        Ok(v) => v,
        Err(err) => {
            let msg = format!("failed to parse {source_label}: {err}");
            report.warnings.push(msg.clone());
            report.items.push(MigrationItem {
                source: source_label,
                target: target_label,
                status: "error".to_string(),
                detail: msg,
            });
            return Ok(());
        }
    };

    let Some(root_obj) = json.as_object() else {
        let msg = format!("{source_label} root must be a JSON object");
        report.warnings.push(msg.clone());
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "error".to_string(),
            detail: msg,
        });
        return Ok(());
    };

    let mut raw_refs: Vec<PlannedRefPointer> = Vec::new();
    let mut planned_scopes: BTreeMap<String, PlannedScopePointer> = BTreeMap::new();
    let mut skipped_invalid = 0usize;

    if let Some(scopes_obj) = root_obj.get("scopes").and_then(JsonValue::as_object) {
        for (scope_id, scope_val) in scopes_obj {
            let Some(scope_obj) = scope_val.as_object() else {
                continue;
            };
            collect_scope_entries(
                scope_id,
                scope_obj,
                default_harness,
                &mut raw_refs,
                &mut planned_scopes,
                &mut skipped_invalid,
                &mut report.warnings,
            );
        }
    }

    // Also support flat top-level `branches` map if present without `scopes`.
    if let Some(top_branches) = root_obj.get("branches").and_then(JsonValue::as_object) {
        for (branch_name, branch_val) in top_branches {
            let Some(branch_obj) = branch_val.as_object() else {
                continue;
            };
            if let Some(ptr) = build_branch_pointer(
                branch_name,
                branch_obj,
                default_harness,
                None,
                None,
                false,
                false,
                None,
                &mut report.warnings,
            ) {
                raw_refs.push(PlannedRefPointer {
                    branch_name: branch_name.clone(),
                    scope_id: "root".to_string(),
                    pointer: ptr,
                });
            } else {
                skipped_invalid += 1;
            }
        }
    }

    let resolved_refs = resolve_unique_ref_names(raw_refs, &mut report.warnings, &mut skipped_invalid);

    if resolved_refs.is_empty() && planned_scopes.is_empty() {
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "skipped".to_string(),
            detail: format!(
                "no valid sessions to migrate ({skipped_invalid} invalid/empty entry skipped)"
            ),
        });
        return Ok(());
    }

    let mut refs_written = 0usize;
    let mut refs_skipped_existing = 0usize;
    let mut scopes_written = 0usize;
    let mut scopes_skipped_existing = 0usize;

    for (ref_name, mut ptr) in resolved_refs {
        let ref_path = scope::ref_file_path(ctx, &ref_name)?;
        ptr.ref_name = Some(ref_name);
        if ref_path.exists() && !opts.force {
            refs_skipped_existing += 1;
        } else {
            if opts.apply {
                scope::write_pointer_atomic(&ref_path, &ptr)?;
            }
            refs_written += 1;
        }
    }

    for (_, sp) in planned_scopes {
        let sp_path = scope::scope_file_path(ctx, &sp.scope_key);
        if sp_path.exists() && !opts.force {
            scopes_skipped_existing += 1;
        } else {
            if opts.apply {
                scope::write_pointer_atomic(&sp_path, &sp.pointer)?;
            }
            scopes_written += 1;
        }
    }

    let total_actionable = refs_written + scopes_written;
    let total_existing = refs_skipped_existing + scopes_skipped_existing;

    let status = if total_actionable == 0 {
        "skipped"
    } else if opts.apply {
        "applied"
    } else {
        "planned"
    };

    let verb = if opts.apply { "wrote" } else { "would write" };
    let detail = if total_actionable == 0 {
        format!(
            "all {total_existing} pointer(s) already exist (re-run with --force to overwrite; {skipped_invalid} invalid skipped)"
        )
    } else {
        format!(
            "{verb} {refs_written} ref(s) and {scopes_written} scope(s) ({total_existing} existing kept, {skipped_invalid} invalid skipped)"
        )
    };

    report.items.push(MigrationItem {
        source: source_label,
        target: target_label,
        status: status.to_string(),
        detail,
    });

    Ok(())
}

fn find_session_continuity_file(project_root: &Path, ctx: &ProjectContext) -> Option<PathBuf> {
    let mut candidates = vec![
        project_root
            .join(".juno_task")
            .join("state")
            .join("session_continuity.v2.json"),
        project_root
            .join(".juno_task")
            .join("session_continuity.v2.json"),
    ];

    if let Some(ref git_common) = ctx.git_common_dir {
        candidates.push(
            git_common
                .join("juno")
                .join("session_metadata")
                .join("session_continuity.v2.json"),
        );
    }

    // Project-scoped state directory (`<state_root>/p/<project_hash>/...`)
    candidates.push(ctx.state_dir.join("session_continuity.v2.json"));

    // Derive `<state_root>` hermetically from `ctx.state_dir` when it has `<state_root>/p/<hash>` layout
    // (corresponds to `~/.local/state/yylo/...` in production while staying isolated in tests).
    if let Some(parent_p) = ctx.state_dir.parent() {
        if parent_p.file_name().and_then(|n| n.to_str()) == Some("p") {
            if let Some(state_root) = parent_p.parent() {
                candidates.push(
                    state_root
                        .join("session_metadata")
                        .join(&ctx.project_hash)
                        .join("session_continuity.v2.json"),
                );
                candidates.push(state_root.join("session_continuity.v2.json"));
            }
        }
    }

    if let Ok(override_dir) = env::var("YYLO_SESSION_METADATA_DIRECTORY") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            let dir = Path::new(trimmed);
            let resolved = if dir.is_absolute() {
                dir.to_path_buf()
            } else {
                project_root.join(dir)
            };
            candidates.push(resolved.join("session_continuity.v2.json"));
        }
    }

    candidates.into_iter().find(|p| p.is_file())
}

fn collect_scope_entries(
    scope_id: &str,
    scope_obj: &BTreeMap<String, JsonValue>,
    default_harness: Harness,
    out_refs: &mut Vec<PlannedRefPointer>,
    out_scopes: &mut BTreeMap<String, PlannedScopePointer>,
    skipped_invalid: &mut usize,
    warnings: &mut Vec<String>,
) {
    let settings = scope_obj.get("settings").and_then(JsonValue::as_object);
    let raw_subagent = settings
        .and_then(|s| s.get("subagent").or_else(|| s.get("harness")))
        .or_else(|| scope_obj.get("subagent").or_else(|| scope_obj.get("harness")))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let harness = match raw_subagent {
        Some(raw) => match Harness::parse(raw) {
            Some(h) => h,
            None => {
                warnings.push(format!(
                    "skipping continuity scope '{scope_id}': unsupported legacy subagent '{raw}' (v3 supports pi/codex/agy)"
                ));
                *skipped_invalid += 1;
                return;
            }
        },
        None => default_harness,
    };

    let model = settings
        .and_then(|s| s.get("model"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let thinking = settings
        .and_then(|s| s.get("thinking"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let live = settings
        .and_then(|s| s.get("live"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let pi_ui = settings
        .and_then(|s| s.get("pi_ui").or_else(|| s.get("piUi")))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    let fallback_ts = scope_obj
        .get("lastUsedAt")
        .or_else(|| scope_obj.get("updated_at"))
        .or_else(|| scope_obj.get("createdAt"))
        .and_then(parse_timestamp_secs);

    let active_branch_name = scope_obj
        .get("active")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let scope_source = scope_obj
        .get("source")
        .and_then(JsonValue::as_str)
        .map(str::trim);

    let Some(branches_obj) = scope_obj.get("branches").and_then(JsonValue::as_object) else {
        return;
    };

    let mut active_ptr: Option<ScopePointer> = None;

    for (branch_name, branch_val) in branches_obj {
        let Some(branch_obj) = branch_val.as_object() else {
            *skipped_invalid += 1;
            continue;
        };
        let Some(ptr) = build_branch_pointer(
            branch_name,
            branch_obj,
            harness,
            model.as_deref(),
            thinking.as_deref(),
            live,
            pi_ui,
            fallback_ts,
            warnings,
        ) else {
            *skipped_invalid += 1;
            continue;
        };

        if active_branch_name == Some(branch_name.as_str()) {
            active_ptr = Some(ptr.clone());
        }

        out_refs.push(PlannedRefPointer {
            branch_name: branch_name.clone(),
            scope_id: scope_id.to_string(),
            pointer: ptr,
        });
    }

    if let Some(ptr) = active_ptr {
        let scope_key = map_v2_scope_key(scope_id, scope_source);
        let replace = out_scopes
            .get(&scope_key)
            .map(|existing| ptr.updated_at > existing.pointer.updated_at)
            .unwrap_or(true);
        if replace {
            out_scopes.insert(
                scope_key.clone(),
                PlannedScopePointer {
                    scope_key,
                    pointer: ptr,
                },
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_branch_pointer(
    branch_name: &str,
    branch_obj: &BTreeMap<String, JsonValue>,
    default_harness: Harness,
    default_model: Option<&str>,
    default_thinking: Option<&str>,
    default_live: bool,
    default_pi_ui: bool,
    fallback_ts: Option<u64>,
    warnings: &mut Vec<String>,
) -> Option<ScopePointer> {
    let raw_sid = branch_obj
        .get("session_id")
        .or_else(|| branch_obj.get("sessionId"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .unwrap_or("");

    if !is_safe_session_id(raw_sid) {
        warnings.push(format!(
            "skipping continuity branch '{branch_name}': empty or invalid session_id"
        ));
        return None;
    }

    let harness = match branch_obj
        .get("harness")
        .or_else(|| branch_obj.get("subagent"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match Harness::parse(raw) {
            Some(h) => h,
            None => {
                warnings.push(format!(
                    "skipping continuity branch '{branch_name}': unsupported harness '{raw}'"
                ));
                return None;
            }
        },
        None => default_harness,
    };

    let session_path = branch_obj
        .get("session_path")
        .or_else(|| branch_obj.get("sessionPath"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    let model = branch_obj
        .get("model")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| default_model.map(ToString::to_string));

    let thinking = branch_obj
        .get("thinking")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| default_thinking.map(ToString::to_string));

    let live = branch_obj
        .get("live")
        .and_then(JsonValue::as_bool)
        .unwrap_or(default_live);

    let pi_ui = branch_obj
        .get("pi_ui")
        .or_else(|| branch_obj.get("piUi"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(default_pi_ui);

    let updated_at = branch_obj
        .get("updated_at")
        .or_else(|| branch_obj.get("updatedAt"))
        .and_then(parse_timestamp_secs)
        .or(fallback_ts)
        .unwrap_or_else(scope::unix_now_secs);

    Some(ScopePointer {
        harness,
        session_id: raw_sid.to_string(),
        session_path,
        model,
        thinking,
        live,
        pi_ui,
        updated_at,
        ref_name: None,
    })
}

fn is_safe_session_id(sid: &str) -> bool {
    if sid.is_empty() || sid.len() > 256 {
        return false;
    }
    if sid == "."
        || sid == ".."
        || sid.contains("..")
        || sid.contains('/')
        || sid.contains('\\')
        || sid.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return false;
    }
    let mut comps = Path::new(sid).components();
    matches!((comps.next(), comps.next()), (Some(Component::Normal(_)), None))
}

fn sanitize_branch_to_ref_name(raw: &str) -> Option<String> {
    if let Ok(valid) = scope::validate_ref_name(raw) {
        return Some(valid);
    }

    let stripped = raw.strip_prefix('@').unwrap_or(raw).trim();
    if stripped.is_empty()
        || stripped == "."
        || stripped == ".."
        || stripped.contains("..")
        || stripped.starts_with('/')
        || stripped.starts_with('\\')
        || stripped.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }

    let mut cleaned = String::with_capacity(stripped.len().min(64));
    for ch in stripped.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            ch
        } else {
            '-'
        };
        if mapped == '-' && cleaned.ends_with('-') {
            continue;
        }
        cleaned.push(mapped);
    }

    let trimmed = cleaned.trim_start_matches(['.', '-']).trim_end_matches('-');
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(64).collect();
    scope::validate_ref_name(&truncated).ok()
}

fn resolve_unique_ref_names(
    mut entries: Vec<PlannedRefPointer>,
    warnings: &mut Vec<String>,
    skipped_invalid: &mut usize,
) -> Vec<(String, ScopePointer)> {
    // Newest updated_at first so the most recent scope owns the clean unsuffixed branch name.
    entries.sort_by(|a, b| {
        b.pointer
            .updated_at
            .cmp(&a.pointer.updated_at)
            .then_with(|| a.branch_name.cmp(&b.branch_name))
            .then_with(|| a.scope_id.cmp(&b.scope_id))
    });

    let mut assigned: BTreeMap<String, ScopePointer> = BTreeMap::new();

    for entry in entries {
        let Some(base_name) = sanitize_branch_to_ref_name(&entry.branch_name) else {
            warnings.push(format!(
                "skipping continuity branch {:?}: cannot normalize to a valid v3 ref name",
                entry.branch_name
            ));
            *skipped_invalid += 1;
            continue;
        };

        if let Some(existing) = assigned.get(&base_name) {
            // Identical session already captured under this ref name -> deduplicate cleanly.
            if existing.session_id == entry.pointer.session_id
                && existing.harness == entry.pointer.harness
            {
                continue;
            }
            let suffix = &git::fnv1a_hex(&entry.scope_id)[..8];
            let max_prefix = 64usize.saturating_sub(suffix.len() + 1);
            let prefix: String = base_name.chars().take(max_prefix).collect();
            let candidate = format!("{prefix}-{suffix}");
            if let Ok(valid) = scope::validate_ref_name(&candidate) {
                assigned.entry(valid).or_insert(entry.pointer);
            } else {
                warnings.push(format!(
                    "skipping duplicate continuity branch '{}' from scope '{}'",
                    entry.branch_name, entry.scope_id
                ));
                *skipped_invalid += 1;
            }
        } else {
            assigned.insert(base_name, entry.pointer);
        }
    }

    assigned.into_iter().collect()
}

fn map_v2_scope_key(scope_id: &str, scope_source: Option<&str>) -> String {
    if let Some(src) = scope_source {
        if let Some((kind, val)) = src.split_once(':') {
            let val = val.trim();
            if !val.is_empty() {
                let env_key = match kind.trim().to_ascii_lowercase().as_str() {
                    "yylo_scope" => Some("YYLO_SCOPE"),
                    "tmux_pane" => Some("TMUX_PANE"),
                    "wezterm_pane" => Some("WEZTERM_PANE"),
                    "kitty_window_id" => Some("KITTY_WINDOW_ID"),
                    "term_session_id" => Some("TERM_SESSION_ID"),
                    "wt_session" => Some("WT_SESSION"),
                    "zellij_pane_id" => Some("ZELLIJ_PANE_ID"),
                    "ssh_tty" => Some("SSH_TTY"),
                    _ => None,
                };
                if let Some(k) = env_key {
                    return format!("s_{}", git::fnv1a_hex(&format!("{k}={val}")));
                }
            }
        }
    }
    format!("v2_{}", git::fnv1a_hex(scope_id))
}

// ============================================================================
// Step 4: v2 `.juno_task` Ledger -> native Rust `yylo-ledger`
// ============================================================================

#[derive(Debug, Default)]
struct LegacyLedgerCounts {
    ledger_files: usize,
    task_files: usize,
    artifact_files: usize,
    document_files: usize,
    truncated: bool,
}

impl LegacyLedgerCounts {
    fn total(&self) -> usize {
        self.ledger_files + self.task_files + self.artifact_files + self.document_files
    }
}

fn migrate_legacy_ledger(
    project_root: &Path,
    opts: &MigrateOptions,
    report: &mut MigrationReport,
) {
    let juno_dir = project_root.join(".juno_task");
    let counts = scan_legacy_ledger_counts(&juno_dir);
    let source_label = ".juno_task/{ledger,tasks,artifacts,documents}".to_string();
    let target_label = "yylo-ledger (native v1 store)".to_string();

    if counts.total() == 0 {
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "not_found".to_string(),
            detail: "no legacy records found under .juno_task/{ledger,tasks,artifacts,documents}"
                .to_string(),
        });
        return;
    }

    if counts.truncated {
        report.warnings.push(format!(
            "legacy ledger scan hit bounded cap of {MAX_SCAN_ENTRIES} entries; counts are lower bounds"
        ));
    }

    let counts_summary = format!(
        "tasks={}, ledger={}, artifacts={}, documents={} (total={}{})",
        counts.task_files,
        counts.ledger_files,
        counts.artifact_files,
        counts.document_files,
        counts.total(),
        if counts.truncated { "+" } else { "" }
    );

    let dry_run_cmd = "yylo-ledger import-legacy --from .juno_task --dry-run";
    let apply_cmd = "yylo-ledger import-legacy --from .juno_task --apply";

    if !opts.apply {
        report.ledger_command = Some(if opts.include_ledger {
            apply_cmd.to_string()
        } else {
            dry_run_cmd.to_string()
        });
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "planned".to_string(),
            detail: format!(
                "detected legacy files: {counts_summary}; preview: `{dry_run_cmd}` | import: `{apply_cmd}`"
            ),
        });
        return;
    }

    if !opts.include_ledger {
        report.ledger_command = Some(apply_cmd.to_string());
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "skipped".to_string(),
            detail: format!(
                "detected legacy files: {counts_summary}; pass --ledger to import or run `{apply_cmd}`"
            ),
        });
        return;
    }

    report.ledger_command = Some(apply_cmd.to_string());

    let Some(ledger_bin) = plugin::find_plugin_executable("yylo-ledger") else {
        let msg = "native `yylo-ledger` binary not found on PATH (install yylo-ledger v1 or set YYLO_LEDGER_BIN)".to_string();
        report.warnings.push(msg.clone());
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "error".to_string(),
            detail: format!("{msg}; detected {counts_summary}"),
        });
        return;
    };

    if !plugin::is_native_binary(&ledger_bin) {
        report.warnings.push(format!(
            "resolved yylo-ledger '{}' is a script wrapper, not a native Rust binary; `import-legacy` requires native yylo-ledger >= 1.0",
            ledger_bin.display()
        ));
    }

    let output = match Command::new(&ledger_bin)
        .current_dir(project_root)
        .args(["import-legacy", "--from", ".juno_task", "--apply", "--json"])
        .output()
    {
        Ok(out) => out,
        Err(err) => {
            let msg = format!(
                "failed to execute '{}' import-legacy: {err}",
                ledger_bin.display()
            );
            report.warnings.push(msg.clone());
            report.items.push(MigrationItem {
                source: source_label,
                target: target_label,
                status: "error".to_string(),
                detail: msg,
            });
            return;
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !output.status.success() {
        let detail = if !stderr.is_empty() {
            format!("yylo-ledger import-legacy failed: {stderr}")
        } else if !stdout.is_empty() {
            format!("yylo-ledger import-legacy failed: {stdout}")
        } else {
            format!(
                "yylo-ledger import-legacy exited with status {:?}",
                output.status.code()
            )
        };
        report.warnings.push(detail.clone());
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "error".to_string(),
            detail,
        });
        return;
    }

    let detail = summarize_ledger_import_output(&stdout, &counts_summary, &mut report.warnings);
    report.items.push(MigrationItem {
        source: source_label,
        target: target_label,
        status: "applied".to_string(),
        detail,
    });
}

fn summarize_ledger_import_output(
    stdout: &str,
    counts_summary: &str,
    warnings: &mut Vec<String>,
) -> String {
    if let Ok(JsonValue::Object(obj)) = parse_json(stdout) {
        let imported = obj.get("imported").and_then(JsonValue::as_u64).unwrap_or(0);
        let skipped = obj
            .get("skipped_existing")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let errors = obj
            .get("error_count")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        if errors > 0 {
            warnings.push(format!(
                "yylo-ledger import-legacy reported {errors} record error(s); inspect with `yylo-ledger import-legacy --from .juno_task --dry-run --json`"
            ));
        }
        return format!(
            "imported {imported} record(s), skipped {skipped} existing, {errors} error(s) (scanned {counts_summary})"
        );
    }

    if !stdout.is_empty() {
        let first_line = stdout.lines().next().unwrap_or(stdout).trim();
        format!("yylo-ledger import-legacy completed: {first_line} (scanned {counts_summary})")
    } else {
        format!("yylo-ledger import-legacy completed (scanned {counts_summary})")
    }
}

fn scan_legacy_ledger_counts(juno_dir: &Path) -> LegacyLedgerCounts {
    let mut counts = LegacyLedgerCounts::default();
    let Ok(meta) = fs::symlink_metadata(juno_dir) else {
        return counts;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return counts;
    }

    let mut remaining = MAX_SCAN_ENTRIES;
    counts.ledger_files =
        count_files_bounded(&juno_dir.join("ledger"), None, &mut remaining, &mut counts.truncated);
    counts.task_files = count_files_bounded(
        &juno_dir.join("tasks"),
        Some("md"),
        &mut remaining,
        &mut counts.truncated,
    );
    counts.artifact_files = count_files_bounded(
        &juno_dir.join("artifacts"),
        None,
        &mut remaining,
        &mut counts.truncated,
    );
    counts.document_files = count_files_bounded(
        &juno_dir.join("documents"),
        None,
        &mut remaining,
        &mut counts.truncated,
    );
    counts
}

fn count_files_bounded(
    root: &Path,
    required_ext: Option<&str>,
    remaining: &mut usize,
    truncated: &mut bool,
) -> usize {
    let Ok(meta) = fs::symlink_metadata(root) else {
        return 0;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return 0;
    }

    let mut files = 0usize;
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];

    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry_res in entries {
            if *remaining == 0 {
                *truncated = true;
                return files;
            }
            let Ok(entry) = entry_res else {
                continue;
            };
            *remaining -= 1;

            let name = entry.file_name();
            if let Some(s) = name.to_str() {
                if s.starts_with('.') {
                    continue;
                }
            }

            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_file() {
                let ext_ok = match required_ext {
                    Some(ext) => Path::new(&name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case(ext))
                        .unwrap_or(false),
                    None => true,
                };
                if ext_ok {
                    files += 1;
                }
            } else if ft.is_dir() && depth < MAX_SCAN_DEPTH {
                stack.push((entry.path(), depth + 1));
            }
        }
    }

    files
}

// ============================================================================
// Step 5: `AGENTS.md` & `CLAUDE.md` advisory audit
// ============================================================================

fn audit_project_rules(project_root: &Path, report: &mut MigrationReport) {
    let rules_report = rules::inspect_project_rules(project_root, V3_RULES_TOKEN_TARGET);
    let claude_path = project_root.join("CLAUDE.md");
    let has_standalone_claude = rules_report.agents_md_path.is_none()
        && fs::metadata(&claude_path)
            .map(|m| m.is_file())
            .unwrap_or(false);

    if rules_report.agents_md_path.is_none() && !has_standalone_claude {
        let simple_guidance = project_root
            .join(".juno_task")
            .join("simple-agent-guidance.md");
        let has_simple_guidance = fs::symlink_metadata(&simple_guidance)
            .map(|m| !m.file_type().is_symlink() && m.is_file())
            .unwrap_or(false);
        let detail = if has_simple_guidance {
            "no AGENTS.md found (legacy .juno_task/simple-agent-guidance.md is superseded by v3 — run 'yy init --mode simple' to scaffold a <=200-token AGENTS.md)".to_string()
        } else {
            "no AGENTS.md or CLAUDE.md found (optional: run `yy init` to scaffold one)".to_string()
        };
        report.items.push(MigrationItem {
            source: "AGENTS.md".to_string(),
            target: format!("AGENTS.md (<= {V3_RULES_TOKEN_TARGET} tokens)"),
            status: "not_found".to_string(),
            detail,
        });
        return;
    }

    if has_standalone_claude {
        let bytes = fs::metadata(&claude_path).map(|m| m.len() as usize).unwrap_or(0);
        let approx_tokens = bytes / 4;
        let warning = format!(
            "found CLAUDE.md (~{approx_tokens} tokens) without AGENTS.md; v3 standardizes on a single <= {V3_RULES_TOKEN_TARGET}-token AGENTS.md (optional symlink CLAUDE.md -> AGENTS.md; left untouched)"
        );
        report.warnings.push(warning.clone());
        report.items.push(MigrationItem {
            source: "CLAUDE.md".to_string(),
            target: format!("AGENTS.md (<= {V3_RULES_TOKEN_TARGET} tokens)"),
            status: "warning".to_string(),
            detail: warning,
        });
        return;
    }

    let mut advisory_issues = Vec::new();
    if rules_report.over_budget {
        let msg = format!(
            "AGENTS.md is ~{} tokens ({} bytes), exceeding the {}-token v3 target; consider trimming or moving long runbooks to wiki/docs (not modified automatically)",
            rules_report.approx_tokens, rules_report.bytes, V3_RULES_TOKEN_TARGET
        );
        report.warnings.push(msg);
        advisory_issues.push(format!(
            "over {V3_RULES_TOKEN_TARGET}-token target (~{} tokens)",
            rules_report.approx_tokens
        ));
    }

    if !rules_report.duplicate_files.is_empty() {
        let joined = rules_report.duplicate_files.join(", ");
        let msg = format!(
            "duplicate rule file(s) alongside AGENTS.md: {joined}; consider consolidating into AGENTS.md or replacing with a symlink (not deleted automatically)"
        );
        report.warnings.push(msg);
        advisory_issues.push(format!("duplicates: {joined}"));
    }

    let status = if advisory_issues.is_empty() {
        "ok"
    } else {
        "warning"
    };
    let detail = if advisory_issues.is_empty() {
        format!(
            "AGENTS.md is ~{} tokens ({} bytes) <= {}-token target, no duplicate rule files",
            rules_report.approx_tokens, rules_report.bytes, V3_RULES_TOKEN_TARGET
        )
    } else {
        format!(
            "AGENTS.md ~{} tokens ({} bytes) vs {}-token target ({})",
            rules_report.approx_tokens,
            rules_report.bytes,
            V3_RULES_TOKEN_TARGET,
            advisory_issues.join("; ")
        )
    };

    report.items.push(MigrationItem {
        source: "AGENTS.md".to_string(),
        target: format!("AGENTS.md (<= {V3_RULES_TOKEN_TARGET} tokens)"),
        status: status.to_string(),
        detail,
    });
}

// ============================================================================
// Step 6: `.agents/skills/` advisory audit
// ============================================================================

fn audit_project_skills(project_root: &Path, report: &mut MigrationReport) {
    let source_label = ".agents/skills".to_string();
    let target_label = format!(".agents/skills ({} v3 core skills)", V3_CORE_SKILLS.len());

    let agents_skills_dir = project_root.join(".agents").join("skills");
    let has_agents_skills = agents_skills_dir.is_dir();
    let canonical_agents_skills = if has_agents_skills {
        fs::canonicalize(&agents_skills_dir).ok()
    } else {
        None
    };

    let mut duplicate_dirs: Vec<(&'static str, usize)> = Vec::new();
    for (label, rel_parts) in [
        (".claude/skills", [".claude", "skills"]),
        (".pi/skills", [".pi", "skills"]),
    ] {
        let dir = project_root.join(rel_parts[0]).join(rel_parts[1]);
        if !dir.is_dir() {
            continue;
        }
        // Symlinks intentionally pointing to `.agents/skills` are not duplicates.
        if let (Some(ref canon_agents), Ok(canon_dup)) =
            (&canonical_agents_skills, fs::canonicalize(&dir))
        {
            if &canon_dup == canon_agents {
                continue;
            }
        }
        let count = list_skills_in_dir(&dir).len();
        duplicate_dirs.push((label, count));
    }

    if !has_agents_skills && duplicate_dirs.is_empty() {
        report.items.push(MigrationItem {
            source: source_label,
            target: target_label,
            status: "not_found".to_string(),
            detail: "no .agents/skills/ directory found (optional: install the 4 v3 core skills from yylo-cli/skills/)".to_string(),
        });
        return;
    }

    let skills = if has_agents_skills {
        list_skills_in_dir(&agents_skills_dir)
    } else {
        Vec::new()
    };
    let class = classify_skills(&skills);

    let mut detail_parts = vec![format!(
        "{}/{} v3 core",
        class.v3_core.len(),
        V3_CORE_SKILLS.len()
    )];
    if !class.missing_v3_core.is_empty() {
        detail_parts.push(format!("missing v3: {}", class.missing_v3_core.join(", ")));
    }
    if !class.legacy_v2.is_empty() {
        detail_parts.push(format!(
            "{} legacy v2: {}",
            class.legacy_v2.len(),
            class.legacy_v2.join(", ")
        ));
    }
    if !class.custom.is_empty() {
        detail_parts.push(format!(
            "{} custom (preserved): {}",
            class.custom.len(),
            class.custom.join(", ")
        ));
    }
    if !duplicate_dirs.is_empty() {
        let dup_desc: Vec<String> = duplicate_dirs
            .iter()
            .map(|(label, count)| format!("{label} ({count})"))
            .collect();
        detail_parts.push(format!("duplicate dirs: {}", dup_desc.join(", ")));
    }

    let has_issues = !class.missing_v3_core.is_empty()
        || !class.legacy_v2.is_empty()
        || !duplicate_dirs.is_empty();

    if !class.missing_v3_core.is_empty() || !class.legacy_v2.is_empty() {
        let mut warn_parts = Vec::new();
        if !class.missing_v3_core.is_empty() {
            warn_parts.push(format!(
                "missing {} v3 core skill(s) ({})",
                class.missing_v3_core.len(),
                class.missing_v3_core.join(", ")
            ));
        }
        if !class.legacy_v2.is_empty() {
            warn_parts.push(format!(
                "{} legacy v2 skill(s) present ({})",
                class.legacy_v2.len(),
                class.legacy_v2.join(", ")
            ));
        }
        let custom_note = if !class.custom.is_empty() {
            format!(
                "; {} custom project skill(s) ({}) will be preserved",
                class.custom.len(),
                class.custom.join(", ")
            )
        } else {
            String::new()
        };
        report.warnings.push(format!(
            ".agents/skills audit: {}{custom_note} (skills are not modified automatically)",
            warn_parts.join("; ")
        ));
    }

    if !duplicate_dirs.is_empty() {
        let dup_labels: Vec<String> = duplicate_dirs
            .iter()
            .map(|(label, count)| format!("{label} ({count} skill(s))"))
            .collect();
        report.warnings.push(format!(
            "duplicate skill directories detected alongside .agents/skills: {}; consolidate into .agents/skills/ (or symlink) to avoid drift",
            dup_labels.join(", ")
        ));
    }

    report.items.push(MigrationItem {
        source: source_label,
        target: target_label,
        status: if has_issues { "warning" } else { "ok" }.to_string(),
        detail: detail_parts.join("; "),
    });
}

// ============================================================================
// Report Formatting (Human + JSON)
// ============================================================================

fn render_report_text(report: &MigrationReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "yylo migrate v2-to-v3 ({})\n",
        report.mode
    ));
    out.push_str(&format!(
        "project: {}\n",
        report.project_root.display()
    ));
    out.push_str("safety:  .juno_task/ is strictly read-only (rollback anytime via `yylo-switch v2`)\n\n");

    for item in &report.items {
        out.push_str(&format!(
            "  [{:<9}] {} -> {}\n",
            item.status, item.source, item.target
        ));
        out.push_str(&format!("              {}\n", item.detail));
    }

    if let Some(ref cmd) = report.ledger_command {
        out.push_str(&format!("\nLedger command:\n  {cmd}\n"));
    }

    if !report.warnings.is_empty() {
        out.push_str("\nWarnings:\n");
        for w in &report.warnings {
            out.push_str(&format!("  - {w}\n"));
        }
    }

    if report.mode == "dry-run" {
        out.push_str(
            "\nDry-run made 0 filesystem writes. Re-run with `--apply` (or `--apply --ledger`) to write v3 files.\n",
        );
    }

    out
}

fn render_report_json(report: &MigrationReport) -> String {
    let items_json: Vec<String> = report
        .items
        .iter()
        .map(|i| {
            format!(
                "{{\"source\":{},\"target\":{},\"status\":{},\"detail\":{}}}",
                json_escape(&i.source),
                json_escape(&i.target),
                json_escape(&i.status),
                json_escape(&i.detail)
            )
        })
        .collect();

    let warnings_json: Vec<String> = report.warnings.iter().map(|w| json_escape(w)).collect();
    let ledger_cmd_json = match report.ledger_command.as_deref() {
        Some(cmd) => json_escape(cmd),
        None => "null".to_string(),
    };

    format!(
        "{{\"mode\":{},\"project_root\":{},\"items\":[{}],\"ledger_command\":{},\"warnings\":[{}]}}",
        json_escape(&report.mode),
        json_escape(&report.project_root.display().to_string()),
        items_json.join(","),
        ledger_cmd_json,
        warnings_json.join(",")
    )
}

fn display_relative_or_abs(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.display().to_string())
}

// ============================================================================
// TOML & JSON Helpers (Zero Dependencies)
// ============================================================================

fn render_toml_array(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|s| toml_quote(s)).collect();
    format!("[{}]", quoted.join(", "))
}

fn toml_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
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
    out
}

// ============================================================================
// Timestamp Parsing (Unix secs/ms or ISO-8601 / RFC3339, Zero Dependencies)
// ============================================================================

fn parse_timestamp_secs(val: &JsonValue) -> Option<u64> {
    if let Some(n) = val.as_u64() {
        // Normalize epoch milliseconds (> 10^11) down to whole seconds.
        return Some(if n > 100_000_000_000 { n / 1000 } else { n });
    }
    let s = val.as_str()?.trim();
    if let Ok(n) = s.parse::<u64>() {
        return Some(if n > 100_000_000_000 { n / 1000 } else { n });
    }
    parse_iso8601_utc_secs(s)
}

fn parse_iso8601_utc_secs(raw: &str) -> Option<u64> {
    let bytes = raw.as_bytes();
    // Minimum: "YYYY-MM-DDTHH:MM:SS" (19 bytes)
    if bytes.len() < 19 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !(bytes[10] == b'T' || bytes[10] == b't' || bytes[10] == b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }

    let year: i64 = raw.get(0..4)?.parse().ok()?;
    let month: u32 = raw.get(5..7)?.parse().ok()?;
    let day: u32 = raw.get(8..10)?.parse().ok()?;
    let hour: u32 = raw.get(11..13)?.parse().ok()?;
    let minute: u32 = raw.get(14..16)?.parse().ok()?;
    let second: u32 = raw.get(17..19)?.parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    // Parse optional fractional seconds and optional timezone offset (`Z` or `+HH:MM` / `-HH:MM`).
    let mut rest = &raw[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        rest = &after_dot[frac_len..];
    }

    let tz_offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if (rest.starts_with('+') || rest.starts_with('-')) && rest.len() >= 5 {
        let sign = if rest.starts_with('+') { 1i64 } else { -1i64 };
        let tz_h: i64 = rest.get(1..3)?.parse().ok()?;
        let tz_m: i64 = if rest.as_bytes().get(3) == Some(&b':') {
            if rest.len() < 6 {
                return None;
            }
            rest.get(4..6)?.parse().ok()?
        } else {
            rest.get(3..5)?.parse().ok()?
        };
        sign * (tz_h * 3600 + tz_m * 60)
    } else {
        0
    };

    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?
        .checked_sub(tz_offset_secs)?;

    u64::try_from(secs).ok()
}

/// Howard Hinnant's exact civil-to-days algorithm relative to 1970-01-01.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m_adj = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

// ============================================================================
// Zero-Dependency RFC 8259 JSON Parser
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(arr) => Some(arr),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Int(n) if *n >= 0 => Some(*n as u64),
            Self::Float(f) if f.is_finite() && *f >= 0.0 && f.fract() == 0.0 => {
                Some(*f as u64)
            }
            _ => None,
        }
    }
}

fn parse_json(input: &str) -> Result<JsonValue, String> {
    let trimmed = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut parser = JsonParser {
        bytes: trimmed.as_bytes(),
        pos: 0,
    };
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos < parser.bytes.len() {
        return Err(format!(
            "unexpected trailing token at byte {}",
            parser.pos
        ));
    }
    Ok(value)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeded".to_string());
        }
        self.skip_ws();
        let b = self
            .peek()
            .ok_or_else(|| "unexpected end of JSON input".to_string())?;
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonValue::Str),
            b't' => self.expect_literal(b"true").map(|()| JsonValue::Bool(true)),
            b'f' => self
                .expect_literal(b"false")
                .map(|()| JsonValue::Bool(false)),
            b'n' => self.expect_literal(b"null").map(|()| JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(format!(
                "unexpected byte '{}' at offset {}",
                other as char, self.pos
            )),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("invalid literal at byte {}", self.pos))
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }

        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected object key string at byte {}", self.pos));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' after object key at byte {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => {
                    return Err(format!("expected ',' or '}}' in object at byte {}", self.pos));
                }
            }
        }

        Ok(JsonValue::Object(map))
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut arr = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(arr));
        }

        loop {
            let val = self.parse_value(depth)?;
            arr.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                _ => {
                    return Err(format!("expected ',' or ']' in array at byte {}", self.pos));
                }
            }
        }

        Ok(JsonValue::Array(arr))
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("expected '\"' at byte {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();

        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = *self
                        .bytes
                        .get(self.pos)
                        .ok_or_else(|| "unterminated escape in JSON string".to_string())?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\x08'),
                        b'f' => out.push('\x0c'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                // High surrogate: require trailing \uXXXX low surrogate.
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err(format!(
                                        "unpaired high surrogate at byte {}",
                                        self.pos
                                    ));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(format!(
                                        "invalid low surrogate at byte {}",
                                        self.pos
                                    ));
                                }
                                let scalar = 0x10000
                                    + (((u32::from(code) - 0xD800) << 10)
                                        | (u32::from(low) - 0xDC00));
                                let ch = char::from_u32(scalar)
                                    .ok_or_else(|| "invalid unicode scalar".to_string())?;
                                out.push(ch);
                            } else {
                                let ch = char::from_u32(u32::from(code)).ok_or_else(|| {
                                    format!("invalid unicode escape \\u{code:04x}")
                                })?;
                                out.push(ch);
                            }
                        }
                        other => {
                            return Err(format!(
                                "invalid escape '\\{}' at byte {}",
                                other as char, self.pos
                            ));
                        }
                    }
                }
                c if c < 0x20 => {
                    return Err(format!(
                        "unescaped control character in JSON string at byte {}",
                        self.pos
                    ));
                }
                _ => {
                    // Decode UTF-8 span up to next quote, backslash, or control byte.
                    let start = self.pos;
                    while self.pos < self.bytes.len() {
                        let cur = self.bytes[self.pos];
                        if cur == b'"' || cur == b'\\' || cur < 0x20 {
                            break;
                        }
                        self.pos += 1;
                    }
                    let slice = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|_| format!("invalid UTF-8 in JSON string at byte {start}"))?;
                    out.push_str(slice);
                }
            }
        }

        Err("unterminated JSON string".to_string())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| "incomplete \\uXXXX escape".to_string())?;
        self.pos += 4;
        let s = std::str::from_utf8(slice).map_err(|_| "invalid \\uXXXX escape".to_string())?;
        u16::from_str_radix(s, 16).map_err(|_| format!("invalid hex escape '\\u{s}'"))
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid number at byte {start}")),
        }

        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid fractional number at byte {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }

        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid exponent in number at byte {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }

        let raw = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| format!("invalid number encoding at byte {start}"))?;

        if !is_float {
            if let Ok(n) = raw.parse::<i64>() {
                return Ok(JsonValue::Int(n));
            }
        }
        let f = raw
            .parse::<f64>()
            .map_err(|_| format!("invalid number '{raw}' at byte {start}"))?;
        if !f.is_finite() {
            return Err(format!("non-finite number '{raw}' at byte {start}"));
        }
        Ok(JsonValue::Float(f))
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap as StdBTreeMap;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestFixture {
        root: PathBuf,
        ctx: ProjectContext,
    }

    impl TestFixture {
        fn new(label: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let base = env::temp_dir().join(format!("yylo-migrate-{label}-{pid}-{seq}"));
            let _ = fs::remove_dir_all(&base);
            let project_root = base.join("repo");
            fs::create_dir_all(&project_root).unwrap();
            let state_root = base.join("state");
            let project_hash = git::fnv1a_hex(&project_root.to_string_lossy());
            let state_dir = state_root.join("p").join(&project_hash);
            let ctx = ProjectContext {
                cwd: project_root.clone(),
                project_root: project_root.clone(),
                git_common_dir: None,
                project_hash,
                state_dir,
            };
            Self { root: base, ctx }
        }

        fn write_rel(&self, rel: &str, content: &str) {
            let full = self.ctx.project_root.join(rel);
            if let Some(p) = full.parent() {
                fs::create_dir_all(p).unwrap();
            }
            fs::write(full, content).unwrap();
        }
    }

    impl Drop for TestFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn snapshot_tree(root: &Path) -> StdBTreeMap<PathBuf, Vec<u8>> {
        let mut snap = StdBTreeMap::new();
        if !root.exists() {
            return snap;
        }
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let ft = entry.file_type().unwrap();
                if ft.is_dir() {
                    stack.push(path);
                } else if ft.is_file() {
                    let rel = path.strip_prefix(root).unwrap().to_path_buf();
                    snap.insert(rel, fs::read(&path).unwrap());
                }
            }
        }
        snap
    }

    fn seed_realistic_v2_controller(fx: &TestFixture) {
        fx.write_rel(
            ".juno_task/config.json",
            r#"{
  "controllerWorkspace": {"mode": "metadata-only"},
  "defaultSubagent": "pi",
  "defaultModel": ":smart",
  "defaultModels": {
    "pi": ":gpt",
    "codex": "gpt-5.4"
  },
  "modelShortcuts": {
    "pi": {
      ":fast": "gemini-4-carbon",
      "max": "gpt-6-astra:xhigh"
    },
    "antigravity": {
      "code": "gemini-4-neon-high"
    }
  },
  "workflowModels": ["zai/glm-5.3"]
}"#,
        );

        fx.write_rel(
            ".juno_task/config/task-workspace.json",
            r#"{
  "schema_version": "juno_task_workspace_config.v1",
  "target_ref": "refs/heads/juno-mono-002",
  "focused_validation": [
    {
      "id": "task-workspace-decisions",
      "cwd": ".juno_task/scripts/tests",
      "timeout_seconds": 30,
      "argv": ["python3", "test_task_workspace_decisions.py"]
    },
    {
      "id": "integration-workspace",
      "cwd": "juno-code",
      "timeout_seconds": 900,
      "argv": ["npm", "test", "--", "--no-cache"]
    }
  ],
  "validation_profiles": [
    {
      "id": "telegram-bot-suite",
      "path_roots": ["telegram_bot"],
      "commands": [
        {
          "id": "telegram-bot-test",
          "cwd": "telegram_bot",
          "argv": ["python3", "-m", "unittest"],
          "timeout_seconds": 300
        },
        {
          "id": "telegram-bot-compile",
          "cwd": "telegram_bot",
          "argv": ["python3", "-m", "compileall", "-q", "run.py"],
          "timeout_seconds": 60,
          "input_paths": ["telegram_bot/run.py"]
        }
      ]
    }
  ],
  "cleanup": {
    "after_merge": true
  }
}"#,
        );

        fx.write_rel(
            ".juno_task/state/session_continuity.v2.json",
            r#"{
  "version": 2,
  "scopes": {
    "SCOPE_A4A7930F88237D8A": {
      "source": "tmux_pane:%1",
      "createdAt": "2026-03-16T20:26:33.404Z",
      "lastUsedAt": "2026-03-16T21:00:00.000Z",
      "pinned": false,
      "settings": {
        "version": 1,
        "subagent": "pi",
        "model": ":gpt",
        "thinking": "high",
        "live": true
      },
      "active": "main",
      "branches": {
        "main": {
          "session_id": "0195a1b2-c3d4-7e5f-8a1b-2c3d4e5f6a7b",
          "parent": null,
          "updated_at": "2026-03-16T21:00:00.000Z"
        },
        "feat/auth": {
          "session_id": "0195a1b2-c3d4-7e5f-8a1b-000000000002",
          "parent": "main",
          "updated_at": "2026-03-16T20:45:00.000Z"
        },
        "../escape": {
          "session_id": "0195a1b2-c3d4-7e5f-8a1b-000000000003",
          "parent": "main",
          "updated_at": "2026-03-16T20:40:00.000Z"
        },
        "empty-sid": {
          "session_id": "   ",
          "parent": "main",
          "updated_at": "2026-03-16T20:30:00.000Z"
        }
      }
    },
    "SCOPE_OLD_CLAUDE": {
      "source": "ppid:4242",
      "lastUsedAt": "2026-03-10T10:00:00.000Z",
      "settings": {
        "version": 1,
        "subagent": "claude"
      },
      "active": "main",
      "branches": {
        "main": {
          "session_id": "legacy-claude-sid",
          "updated_at": "2026-03-10T10:00:00.000Z"
        }
      }
    }
  }
}"#,
        );

        fx.write_rel(".juno_task/tasks/00/00TsAD.md", "# Task 1\n");
        fx.write_rel(".juno_task/tasks/01/01AbCD.md", "# Task 2\n");
        fx.write_rel(
            ".juno_task/ledger/00/00TsAD/000001.ndjson",
            "{\"event\":\"created\"}\n",
        );
        fx.write_rel(
            ".juno_task/artifacts/00/00ZZJM/00000001.json",
            "{\"id\":\"00ZZJM\"}\n",
        );
        fx.write_rel(
            ".juno_task/documents/0e/0Ez3RK/00000001.json",
            "{\"id\":\"0Ez3RK\"}\n",
        );

        // Over-budget AGENTS.md (~600 tokens) + duplicate CLAUDE.md
        fx.write_rel("AGENTS.md", &"a".repeat(2400));
        fx.write_rel("CLAUDE.md", "# Competing duplicate rules\n");
    }

    #[test]
    fn dry_run_makes_zero_writes_and_reports_exact_plan() {
        let fx = TestFixture::new("dry-run");
        seed_realistic_v2_controller(&fx);

        let before_juno = snapshot_tree(&fx.ctx.project_root.join(".juno_task"));
        let opts = MigrateOptions {
            apply: false,
            include_ledger: false,
            force: false,
            json: false,
        };

        let report = plan_or_apply(&fx.ctx.project_root, &fx.ctx, &opts).unwrap();
        assert_eq!(report.mode, "dry-run");

        // Zero filesystem writes: neither `.yylo/` nor `state_dir` should exist!
        assert!(!fx.ctx.project_root.join(".yylo").exists());
        assert!(!fx.ctx.state_dir.exists());
        assert_eq!(
            snapshot_tree(&fx.ctx.project_root.join(".juno_task")),
            before_juno,
            ".juno_task must remain untouched byte-for-byte"
        );

        let by_target = |needle: &str| {
            report
                .items
                .iter()
                .find(|i| i.target.contains(needle))
                .expect(needle)
        };
        assert_eq!(by_target(".yylo/config.toml").status, "planned");
        assert_eq!(by_target(".yylo/flow.toml").status, "planned");
        assert!(by_target(".yylo/flow.toml").detail.contains("4 check(s)"));
        assert_eq!(by_target("{refs,scopes}").status, "planned");
        assert!(by_target("{refs,scopes}").detail.contains("2 ref(s)"));
        assert!(by_target("{refs,scopes}").detail.contains("1 scope(s)"));

        let ledger_item = by_target("yylo-ledger");
        assert_eq!(ledger_item.status, "planned");
        assert!(ledger_item.detail.contains("tasks=2"));
        assert!(ledger_item.detail.contains("ledger=1"));
        assert!(ledger_item.detail.contains("artifacts=1"));
        assert!(ledger_item.detail.contains("documents=1"));
        assert!(ledger_item
            .detail
            .contains("yylo-ledger import-legacy --from .juno_task --dry-run"));
        assert!(ledger_item
            .detail
            .contains("yylo-ledger import-legacy --from .juno_task --apply"));
        assert_eq!(
            report.ledger_command.as_deref(),
            Some("yylo-ledger import-legacy --from .juno_task --dry-run")
        );

        let rules_item = by_target("AGENTS.md");
        assert_eq!(rules_item.status, "warning");
        assert!(report.warnings.iter().any(|w| w.contains("500-token")));
        assert!(report.warnings.iter().any(|w| w.contains("CLAUDE.md")));

        // Verify JSON rendering parses cleanly with our own RFC 8259 parser.
        let json_out = render_report_json(&report);
        let parsed = parse_json(&json_out).expect("report JSON must be valid");
        assert_eq!(
            parsed.as_object().unwrap().get("mode").and_then(JsonValue::as_str),
            Some("dry-run")
        );
    }

    #[test]
    fn apply_is_idempotent_valid_and_preserves_juno_task_byte_for_byte() {
        let fx = TestFixture::new("apply");
        seed_realistic_v2_controller(&fx);

        let before_juno = snapshot_tree(&fx.ctx.project_root.join(".juno_task"));
        let before_agents = fs::read(fx.ctx.project_root.join("AGENTS.md")).unwrap();
        let before_claude = fs::read(fx.ctx.project_root.join("CLAUDE.md")).unwrap();

        let apply_opts = MigrateOptions {
            apply: true,
            include_ledger: false,
            force: false,
            json: false,
        };

        // First apply
        let r1 = plan_or_apply(&fx.ctx.project_root, &fx.ctx, &apply_opts).unwrap();
        assert_eq!(r1.mode, "apply");

        // 1. `.yylo/config.toml` round-trips cleanly through crate::config
        let loaded_cfg = config::load_project_config_strict(&fx.ctx.project_root).unwrap();
        assert_eq!(loaded_cfg.default_harness, Harness::Pi);
        assert_eq!(loaded_cfg.default_models.get("pi").map(String::as_str), Some(":gpt"));
        assert_eq!(
            loaded_cfg.default_models.get("codex").map(String::as_str),
            Some("gpt-5.4")
        );
        assert_eq!(
            loaded_cfg
                .tiers
                .get("pi")
                .and_then(|m| m.get("fast"))
                .map(String::as_str),
            Some("gemini-4-carbon")
        );
        assert_eq!(
            loaded_cfg
                .tiers
                .get("pi")
                .and_then(|m| m.get("max"))
                .map(String::as_str),
            Some("gpt-6-astra:xhigh")
        );
        assert_eq!(
            loaded_cfg
                .tiers
                .get("agy")
                .and_then(|m| m.get("code"))
                .map(String::as_str),
            Some("gemini-4-neon-high")
        );

        // 2. `.yylo/flow.toml` contains target, auto_clean, and all 4 [[check]] entries
        let flow_toml = fs::read_to_string(fx.ctx.project_root.join(".yylo/flow.toml")).unwrap();
        assert!(flow_toml.contains(r#"target = "refs/heads/juno-mono-002""#));
        assert!(flow_toml.contains("auto_clean = true"));
        assert_eq!(flow_toml.matches("[[check]]").count(), 4);
        assert!(flow_toml.contains(r#"id = "task-workspace-decisions""#));
        assert!(flow_toml.contains("timeout_secs = 30\n"));
        assert!(flow_toml.contains(r#"input_paths = ["telegram_bot"]"#));
        assert!(flow_toml.contains(r#"input_paths = ["telegram_bot/run.py"]"#));

        // 3. v3 `refs/` and `scopes/` pointers written atomically and readable via `scope`
        let refs = scope::list_refs(&fx.ctx).unwrap();
        let ref_names: Vec<&str> = refs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(ref_names, vec!["main", "feat-auth"]);

        let main_ptr = &refs[0].1;
        assert_eq!(main_ptr.harness, Harness::Pi);
        assert_eq!(main_ptr.session_id, "0195a1b2-c3d4-7e5f-8a1b-2c3d4e5f6a7b");
        assert_eq!(main_ptr.model.as_deref(), Some(":gpt"));
        assert_eq!(main_ptr.thinking.as_deref(), Some("high"));
        assert!(main_ptr.live);
        assert_eq!(main_ptr.updated_at, 1_773_694_800); // 2026-03-16T21:00:00Z

        let expected_scope_key = format!("s_{}", git::fnv1a_hex("TMUX_PANE=%1"));
        let scope_ptr = scope::read_pointer(&scope::scope_file_path(&fx.ctx, &expected_scope_key))
            .unwrap()
            .expect("active scope pointer should be written");
        assert_eq!(scope_ptr.session_id, "0195a1b2-c3d4-7e5f-8a1b-2c3d4e5f6a7b");

        // 4. `.juno_task/` and user docs preserved byte-for-byte!
        assert_eq!(
            snapshot_tree(&fx.ctx.project_root.join(".juno_task")),
            before_juno
        );
        assert_eq!(fs::read(fx.ctx.project_root.join("AGENTS.md")).unwrap(), before_agents);
        assert_eq!(fs::read(fx.ctx.project_root.join("CLAUDE.md")).unwrap(), before_claude);

        // Second apply without --force: 100% idempotent (skips existing targets)
        let r2 = plan_or_apply(&fx.ctx.project_root, &fx.ctx, &apply_opts).unwrap();
        for item in &r2.items {
            if item.target.contains(".yylo/") || item.target.contains("{refs,scopes}") {
                assert_eq!(
                    item.status, "skipped",
                    "second apply must skip existing target {}",
                    item.target
                );
            }
        }
        assert_eq!(
            snapshot_tree(&fx.ctx.project_root.join(".juno_task")),
            before_juno
        );

        // Third apply with --force: cleanly overwrites v3 files while leaving .juno_task untouched
        let force_opts = MigrateOptions {
            apply: true,
            include_ledger: false,
            force: true,
            json: false,
        };
        let r3 = plan_or_apply(&fx.ctx.project_root, &fx.ctx, &force_opts).unwrap();
        for item in &r3.items {
            if item.target.contains(".yylo/") || item.target.contains("{refs,scopes}") {
                assert_eq!(
                    item.status, "applied",
                    "--force must re-apply target {}",
                    item.target
                );
            }
        }
        assert_eq!(
            snapshot_tree(&fx.ctx.project_root.join(".juno_task")),
            before_juno
        );
    }

    #[test]
    fn duplicate_check_ids_and_conflicting_scope_branches_disambiguate_cleanly() {
        let fx = TestFixture::new("disambiguate");
        fx.write_rel(
            ".juno_task/config/task-workspace.json",
            r#"{
  "target_ref": "main",
  "focused_validation": [
    {"id": "unit test", "cwd": ".", "argv": ["cargo", "test"]},
    {"id": "unit test", "cwd": "sub", "argv": ["cargo", "test", "--lib"]}
  ]
}"#,
        );
        fx.write_rel(
            ".juno_task/state/session_continuity.v2.json",
            r#"{
  "version": 2,
  "scopes": {
    "SCOPE_1111111111111111": {
      "active": "main",
      "branches": {
        "main": {"session_id": "sid-older", "updated_at": 1700000100}
      }
    },
    "SCOPE_2222222222222222": {
      "active": "main",
      "branches": {
        "main": {"session_id": "sid-newer", "updated_at": 1700000200}
      }
    }
  }
}"#,
        );

        let opts = MigrateOptions {
            apply: true,
            include_ledger: false,
            force: false,
            json: false,
        };
        let report = plan_or_apply(&fx.ctx.project_root, &fx.ctx, &opts).unwrap();

        let flow = fs::read_to_string(fx.ctx.project_root.join(".yylo/flow.toml")).unwrap();
        assert!(flow.contains(r#"id = "unit-test""#));
        assert!(flow.contains(r#"id = "unit-test-2""#));
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("disambiguated to 'unit-test-2'")));

        let refs = scope::list_refs(&fx.ctx).unwrap();
        assert_eq!(refs.len(), 2);
        // Newest scope owns clean `main`, older scope is preserved with scope suffix!
        assert_eq!(refs[0].0, "main");
        assert_eq!(refs[0].1.session_id, "sid-newer");
        assert!(refs[1].0.starts_with("main-"));
        assert_eq!(refs[1].1.session_id, "sid-older");
    }

    #[test]
    fn json_parser_handles_escapes_surrogates_numbers_and_rejects_malformed() {
        let v = parse_json(
            r#"{"s":"hello \"world\"\n\u0041\uD83D\uDE80","n":42,"neg":-7,"f":3.5,"b":true,"nil":null,"a":[1,2]}"#,
        )
        .unwrap();
        let obj = v.as_object().unwrap();
        assert_eq!(obj.get("s").and_then(JsonValue::as_str), Some("hello \"world\"\nA🚀"));
        assert_eq!(obj.get("n").and_then(JsonValue::as_u64), Some(42));
        assert_eq!(obj.get("neg").and_then(JsonValue::as_u64), None);
        assert_eq!(obj.get("b").and_then(JsonValue::as_bool), Some(true));
        assert_eq!(obj.get("a").and_then(JsonValue::as_array).unwrap().len(), 2);

        assert!(parse_json("{bad}").is_err());
        assert!(parse_json("[1, 2,]").is_err());
        assert!(parse_json("\"unterminated").is_err());
        assert!(parse_json("123 trailing").is_err());
    }

    #[test]
    fn iso8601_parser_computes_exact_unix_epoch_seconds() {
        assert_eq!(parse_iso8601_utc_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_iso8601_utc_secs("2026-03-16T21:00:00.000Z"),
            Some(1_773_694_800)
        );
        assert_eq!(
            parse_iso8601_utc_secs("2026-03-16T23:00:00+02:00"),
            Some(1_773_694_800)
        );
        assert_eq!(parse_iso8601_utc_secs("not-a-timestamp"), None);
    }

    #[cfg(unix)]
    #[test]
    fn apply_with_ledger_flag_invokes_yylo_ledger_and_parses_imported_count() {
        use std::os::unix::fs::PermissionsExt;

        let fx = TestFixture::new("ledger-exec");
        fx.write_rel(".juno_task/tasks/00/00TsAD.md", "# Task 1\n");
        let before_juno = snapshot_tree(&fx.ctx.project_root.join(".juno_task"));

        // Stub native-style executable via YYLO_LEDGER_BIN that asserts exact CLI flags
        let stub = fx.root.join("stub-yylo-ledger");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"import-legacy\" ] && [ \"$2\" = \"--from\" ] && [ \"$3\" = \".juno_task\" ] && [ \"$4\" = \"--apply\" ]; then\n  printf '{\"dry_run\":false,\"from\":\".juno_task\",\"tasks_found\":1,\"docs_found\":0,\"artifacts_found\":0,\"imported\":1,\"skipped_existing\":0,\"error_count\":0,\"errors\":[]}\\n'\n  exit 0\nfi\necho \"unexpected args: $*\" >&2\nexit 2\n",
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

        let prev = env::var_os("YYLO_LEDGER_BIN");
        env::set_var("YYLO_LEDGER_BIN", &stub);
        let opts = MigrateOptions {
            apply: true,
            include_ledger: true,
            force: false,
            json: false,
        };
        let report = plan_or_apply(&fx.ctx.project_root, &fx.ctx, &opts).unwrap();
        match prev {
            Some(v) => env::set_var("YYLO_LEDGER_BIN", v),
            None => env::remove_var("YYLO_LEDGER_BIN"),
        }

        let ledger_item = report
            .items
            .iter()
            .find(|i| i.target.contains("yylo-ledger"))
            .unwrap();
        assert_eq!(ledger_item.status, "applied");
        assert!(ledger_item.detail.contains("imported 1 record(s)"));
        assert_eq!(
            snapshot_tree(&fx.ctx.project_root.join(".juno_task")),
            before_juno
        );
    }

    #[test]
    fn empty_project_reports_not_found_with_zero_warnings_and_zero_writes() {
        let fx = TestFixture::new("empty");
        let opts = MigrateOptions {
            apply: false,
            include_ledger: false,
            force: false,
            json: false,
        };
        let report = plan_or_apply(&fx.ctx.project_root, &fx.ctx, &opts).unwrap();
        assert!(report.warnings.is_empty());
        assert_eq!(report.ledger_command, None);
        assert!(report.items.iter().all(|i| i.status == "not_found"));
        assert!(!fx.ctx.project_root.join(".yylo").exists());
        assert!(!fx.ctx.state_dir.exists());
    }

    #[test]
    fn corrupt_config_json_reports_error_without_blocking_other_steps() {
        let fx = TestFixture::new("corrupt");
        fx.write_rel(".juno_task/config.json", "{not valid json");
        fx.write_rel(
            ".juno_task/config/task-workspace.json",
            r#"{"target_ref":"main","cleanup":{"after_merge":false}}"#,
        );
        fx.write_rel("CLAUDE.md", "# Standalone legacy Claude rules\n");
        let claude_before = fs::read(fx.ctx.project_root.join("CLAUDE.md")).unwrap();

        let opts = MigrateOptions {
            apply: true,
            include_ledger: false,
            force: false,
            json: false,
        };
        let report = plan_or_apply(&fx.ctx.project_root, &fx.ctx, &opts).unwrap();

        assert_eq!(
            report
                .items
                .iter()
                .find(|i| i.target == ".yylo/config.toml")
                .unwrap()
                .status,
            "error"
        );
        assert_eq!(
            report
                .items
                .iter()
                .find(|i| i.target == ".yylo/flow.toml")
                .unwrap()
                .status,
            "applied"
        );
        assert_eq!(
            report
                .items
                .iter()
                .find(|i| i.source == "CLAUDE.md")
                .unwrap()
                .status,
            "warning"
        );
        // Standalone CLAUDE.md is never deleted or modified.
        assert_eq!(fs::read(fx.ctx.project_root.join("CLAUDE.md")).unwrap(), claude_before);
    }

    #[test]
    fn finds_session_continuity_in_state_root_fallback() {
        let fx = TestFixture::new("state-root-fallback");
        let state_root = fx.root.join("state");
        fs::create_dir_all(&state_root).unwrap();
        fs::write(
            state_root.join("session_continuity.v2.json"),
            r#"{"version":2,"branches":{"release":{"session_id":"sid-rel-1","harness":"codex","updated_at":1700000500}}}"#,
        )
        .unwrap();

        let opts = MigrateOptions {
            apply: true,
            include_ledger: false,
            force: false,
            json: false,
        };
        let report = plan_or_apply(&fx.ctx.project_root, &fx.ctx, &opts).unwrap();
        let sess_item = report
            .items
            .iter()
            .find(|i| i.target.contains("{refs,scopes}"))
            .unwrap();
        assert_eq!(sess_item.status, "applied");

        let refs = scope::list_refs(&fx.ctx).unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].0, "release");
        assert_eq!(refs[0].1.harness, Harness::Codex);
        assert_eq!(refs[0].1.session_id, "sid-rel-1");
    }

    #[test]
    fn v041_migrate_blocks_symlink_escape_handles_non_utf8_and_parses_compact_tz() {
        let fx = TestFixture::new("v041-sec");

        // 1. Compact 5-char ISO-8601 timezone offset (`+0530`) parses identically to `+05:30`
        let ts_colon = parse_iso8601_utc_secs("2026-12-26T10:30:00+05:30").unwrap();
        let ts_compact = parse_iso8601_utc_secs("2026-12-26T10:30:00+0530").unwrap();
        assert_eq!(ts_colon, ts_compact);
        assert_eq!(ts_compact, parse_iso8601_utc_secs("2026-12-26T05:00:00Z").unwrap());

        // 2. Non-UTF8 corrupt config.json records an error item & continues migrating flow.toml!
        let juno_cfg = fx.ctx.project_root.join(".juno_task/config");
        fs::create_dir_all(&juno_cfg).unwrap();
        fs::write(
            fx.ctx.project_root.join(".juno_task/config.json"),
            [0xffu8, 0xfe, 0x00, 0x80],
        )
        .unwrap();
        fs::write(
            juno_cfg.join("task-workspace.json"),
            r#"{"target_ref":"main","focused_validation":[{"id":"chk","argv":["sh","-c","echo \"hi\\n\""]}]}"#,
        )
        .unwrap();

        let report = plan_or_apply(
            &fx.ctx.project_root,
            &fx.ctx,
            &MigrateOptions {
                apply: true,
                include_ledger: false,
                force: false,
                json: false,
            },
        )
        .unwrap();
        assert_eq!(
            report
                .items
                .iter()
                .find(|i| i.target == ".yylo/config.toml")
                .unwrap()
                .status,
            "error"
        );
        assert_eq!(
            report
                .items
                .iter()
                .find(|i| i.target == ".yylo/flow.toml")
                .unwrap()
                .status,
            "applied"
        );
        // Verify TOML escaping of quotes and backslashes in flow.toml
        let flow_txt = fs::read_to_string(fx.ctx.project_root.join(".yylo/flow.toml")).unwrap();
        assert!(flow_txt.contains(r#""echo \"hi\\n\"""#), "{flow_txt}");

        // 3. Symlink attacks: reading outside project_root & writing through symlinked `.yylo` are blocked!
        #[cfg(unix)]
        {
            let fx2 = TestFixture::new("v041-symlink");
            let outside = fx2.root.join("outside");
            fs::create_dir_all(&outside).unwrap();
            let secret_src = outside.join("secret.json");
            fs::write(&secret_src, r#"{"defaultSubagent":"codex"}"#).unwrap();

            fs::create_dir_all(fx2.ctx.project_root.join(".juno_task")).unwrap();
            std::os::unix::fs::symlink(
                &secret_src,
                fx2.ctx.project_root.join(".juno_task/config.json"),
            )
            .unwrap();

            let rep2 = plan_or_apply(
                &fx2.ctx.project_root,
                &fx2.ctx,
                &MigrateOptions {
                    apply: false,
                    include_ledger: false,
                    force: false,
                    json: false,
                },
            )
            .unwrap();
            let cfg_item = rep2
                .items
                .iter()
                .find(|i| i.target == ".yylo/config.toml")
                .unwrap();
            assert_eq!(cfg_item.status, "error");
            assert!(cfg_item.detail.contains("escaping project root"), "{cfg_item:?}");

            // Symlinked `.yylo` write target must fail cleanly and NEVER write outside project_root
            let fx3 = TestFixture::new("v041-yylo-sym");
            let outside3 = fx3.root.join("outside3");
            fs::create_dir_all(&outside3).unwrap();
            fs::create_dir_all(fx3.ctx.project_root.join(".juno_task")).unwrap();
            fs::write(
                fx3.ctx.project_root.join(".juno_task/config.json"),
                r#"{"defaultSubagent":"pi"}"#,
            )
            .unwrap();
            std::os::unix::fs::symlink(&outside3, fx3.ctx.project_root.join(".yylo")).unwrap();

            let err3 = plan_or_apply(
                &fx3.ctx.project_root,
                &fx3.ctx,
                &MigrateOptions {
                    apply: true,
                    include_ledger: false,
                    force: true,
                    json: false,
                },
            )
            .unwrap_err();
            assert!(err3.contains("symlink"), "{err3}");
            assert!(!outside3.join("config.toml").exists());
        }
    }

    #[test]
    fn v042_branch_prefix_strips_refs_heads_and_validates() {
        // Valid prefixes (with and without `refs/heads/`)
        let mut warnings = Vec::new();
        assert_eq!(
            extract_and_validate_branch_prefix(Some("refs/heads/juno/task-"), &mut warnings),
            Some("juno/task-".to_string())
        );
        assert_eq!(
            extract_and_validate_branch_prefix(Some("feat/"), &mut warnings),
            Some("feat/".to_string())
        );
        assert!(warnings.is_empty(), "{warnings:?}");

        // Invalid prefixes produce warnings and fall back to None (`task/`)
        for bad in [
            "refs/heads/",
            "-bad/",
            "/leading",
            "a/../b",
            "has space/",
            "ctrl\x07/",
            "refs/heads/-evil",
            "foo//bar",
            "refs/heads/a.lock",
        ] {
            let mut w = Vec::new();
            assert_eq!(
                extract_and_validate_branch_prefix(Some(bad), &mut w),
                None,
                "expected {bad:?} to be rejected"
            );
            assert!(
                w.iter().any(|m| m.contains("branch_prefix")),
                "expected warning for {bad:?}, got {w:?}"
            );
        }

        // End-to-end flow.toml output & summary
        let fx = TestFixture::new("v042-branch-prefix");
        fx.write_rel(
            ".juno_task/config/task-workspace.json",
            r#"{
  "target_ref": "refs/heads/juno-mono-002",
  "branch_prefix": "refs/heads/juno/task-",
  "cleanup": {"after_merge": true}
}"#,
        );
        let rep = plan_or_apply(
            &fx.ctx.project_root,
            &fx.ctx,
            &MigrateOptions {
                apply: true,
                include_ledger: false,
                force: false,
                json: false,
            },
        )
        .unwrap();
        let flow_item = rep
            .items
            .iter()
            .find(|i| i.target == ".yylo/flow.toml")
            .unwrap();
        assert!(
            flow_item.detail.contains("branch_prefix=juno/task-"),
            "{}",
            flow_item.detail
        );
        assert!(
            flow_item.detail.contains("0 hydrate(s), 0 check(s)"),
            "{}",
            flow_item.detail
        );
        let flow_txt = fs::read_to_string(fx.ctx.project_root.join(".yylo/flow.toml")).unwrap();
        assert!(flow_txt.contains("branch_prefix = \"juno/task-\"\n"), "{flow_txt}");
    }

    #[test]
    fn v042_hydration_workflow_on_disk_detects_lockfiles_and_blocks_unsafe_paths() {
        let fx = TestFixture::new("v042-hydrate-disk");
        fx.write_rel(
            ".juno_task/config/task-workspace.json",
            r#"{
  "target_ref": "main",
  "branch_prefix": "refs/heads/juno/task-",
  "hydration_workflow": ".juno_task/config/worktree-hydration.yaml",
  "cleanup": {"after_merge": false}
}"#,
        );
        fx.write_rel(
            ".juno_task/config/worktree-hydration.yaml",
            r#"schema_version: v1
steps:
  - id: web_deps
    dependency_root: web
    outputs:
      - web/node_modules
  - id: docs_deps
    dependency_root: docs
    outputs: ["docs/node_modules"]
  - id: api_deps
    dependency_root: api
    outputs: ['api/node_modules'] # inline comment
  - id: clean_tree
    outputs: []
"#,
        );
        fx.write_rel("web/pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        fx.write_rel("docs/yarn.lock", "# yarn lockfile v1\n");
        // api/ has no lockfile -> defaults to package-lock.json / npm ci

        let rep = plan_or_apply(
            &fx.ctx.project_root,
            &fx.ctx,
            &MigrateOptions {
                apply: true,
                include_ledger: false,
                force: false,
                json: false,
            },
        )
        .unwrap();
        let flow_item = rep
            .items
            .iter()
            .find(|i| i.target == ".yylo/flow.toml")
            .unwrap();
        assert!(
            flow_item.detail.contains("3 hydrate(s), 0 check(s)"),
            "{}",
            flow_item.detail
        );

        let flow_txt = fs::read_to_string(fx.ctx.project_root.join(".yylo/flow.toml")).unwrap();
        assert_eq!(flow_txt.matches("[[hydrate]]").count(), 3, "{flow_txt}");
        assert!(flow_txt.contains("cwd = \"web\"\nlockfile = \"pnpm-lock.yaml\"\ndir = \"node_modules\"\ninstall = [\"pnpm\", \"install\", \"--frozen-lockfile\"]\ntoolchain = [\"node --version\", \"pnpm --version\"]"), "{flow_txt}");
        assert!(flow_txt.contains("cwd = \"docs\"\nlockfile = \"yarn.lock\"\ndir = \"node_modules\"\ninstall = [\"yarn\", \"install\", \"--frozen-lockfile\"]\ntoolchain = [\"node --version\", \"yarn --version\"]"), "{flow_txt}");
        assert!(flow_txt.contains("cwd = \"api\"\nlockfile = \"package-lock.json\"\ndir = \"node_modules\"\ninstall = [\"npm\", \"ci\"]\ntoolchain = [\"node --version\", \"npm --version\"]"), "{flow_txt}");

        // Unsafe hydration_workflow paths (`..`, leading `-`, absolute) are rejected with warning
        for bad_path in ["../escape.yaml", "-evil.yaml", "/etc/passwd"] {
            let mut w = Vec::new();
            let got = extract_flow_hydrates(
                &fx.ctx.project_root,
                &fx.ctx,
                Some("main"),
                bad_path,
                &mut w,
            );
            assert!(got.is_empty());
            assert!(
                w.iter().any(|m| m.contains("skipping hydration_workflow")),
                "expected warning for {bad_path:?}, got {w:?}"
            );
        }
    }

    #[test]
    fn v042_hydration_workflow_sparse_controller_git_show_fallback() {
        let fx = TestFixture::new("v042-hydrate-git");
        let repo = &fx.ctx.project_root;

        let run_git = |args: &[&str]| {
            let out = git_cmd_clean(repo).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init", "-q", "-b", "juno-mono-002"]);
        run_git(&["config", "user.name", "YYLO Test"]);
        run_git(&["config", "user.email", "test@yylo.local"]);

        // Commit hydration workflow & lockfiles into `refs/heads/juno-mono-002`
        fx.write_rel(
            ".juno_task/config/worktree-hydration.yaml",
            r#"schema_version: v1
steps:
  - id: node_dependencies
    dependency_root: juno-code
    outputs: ["juno-code/node_modules"]
  - id: benchmark_dependencies
    dependency_root: juno-benchmark
    outputs: ["juno-benchmark/node_modules"]
  - id: clean_tree
    outputs: []
"#,
        );
        fx.write_rel("juno-code/package-lock.json", "{\"lockfileVersion\":3}\n");
        fx.write_rel("juno-benchmark/pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "product target commit"]);

        // Remove product files + hydration YAML from disk to emulate a sparse metadata controller!
        fs::remove_file(repo.join(".juno_task/config/worktree-hydration.yaml")).unwrap();
        fs::remove_dir_all(repo.join("juno-code")).unwrap();
        fs::remove_dir_all(repo.join("juno-benchmark")).unwrap();
        assert!(!repo.join(".juno_task/config/worktree-hydration.yaml").exists());

        fx.write_rel(
            ".juno_task/config/task-workspace.json",
            r#"{
  "target_ref": "refs/heads/juno-mono-002",
  "branch_prefix": "refs/heads/juno/task-",
  "hydration_workflow": ".juno_task/config/worktree-hydration.yaml",
  "cleanup": {"after_merge": true}
}"#,
        );

        let mut git_ctx = fx.ctx.clone();
        git_ctx.git_common_dir = Some(repo.join(".git"));

        let rep = plan_or_apply(
            repo,
            &git_ctx,
            &MigrateOptions {
                apply: true,
                include_ledger: false,
                force: false,
                json: false,
            },
        )
        .unwrap();

        assert!(
            rep.warnings.is_empty(),
            "unexpected warnings on sparse controller fallback: {:?}",
            rep.warnings
        );
        let flow_item = rep
            .items
            .iter()
            .find(|i| i.target == ".yylo/flow.toml")
            .unwrap();
        assert!(
            flow_item
                .detail
                .contains("target=refs/heads/juno-mono-002, branch_prefix=juno/task-, auto_clean=true, 2 hydrate(s), 0 check(s)"),
            "{}",
            flow_item.detail
        );

        let flow_txt = fs::read_to_string(repo.join(".yylo/flow.toml")).unwrap();
        assert_eq!(flow_txt.matches("[[hydrate]]").count(), 2, "{flow_txt}");
        assert!(flow_txt.contains("cwd = \"juno-code\"\nlockfile = \"package-lock.json\"\ndir = \"node_modules\"\ninstall = [\"npm\", \"ci\"]\ntoolchain = [\"node --version\", \"npm --version\"]"), "{flow_txt}");
        assert!(flow_txt.contains("cwd = \"juno-benchmark\"\nlockfile = \"pnpm-lock.yaml\"\ndir = \"node_modules\"\ninstall = [\"pnpm\", \"install\", \"--frozen-lockfile\"]\ntoolchain = [\"node --version\", \"pnpm --version\"]"), "{flow_txt}");
    }

    #[test]
    fn v042_legacy_juno_scripts_checks_migrated_with_advisory_warning() {
        let fx = TestFixture::new("v042-legacy-checks");
        fx.write_rel(
            ".juno_task/config/task-workspace.json",
            r#"{
  "target_ref": "main",
  "focused_validation": [
    {"id": "legacy-cwd", "cwd": ".juno_task/scripts/tests", "argv": ["python3", "test_a.py"]},
    {"id": "legacy-argv", "cwd": ".", "argv": ["python3", ".juno_task/scripts/verify.py"]},
    {"id": "modern-check", "cwd": "juno-code", "argv": ["npm", "test"]},
    {"id": "similar-prefix", "cwd": ".juno_task/scripts_v3", "argv": ["sh", "run.sh"]}
  ]
}"#,
        );

        let rep = plan_or_apply(
            &fx.ctx.project_root,
            &fx.ctx,
            &MigrateOptions {
                apply: true,
                include_ledger: false,
                force: false,
                json: false,
            },
        )
        .unwrap();

        // All 4 checks are still migrated so nothing breaks during bake-in
        let flow_txt = fs::read_to_string(fx.ctx.project_root.join(".yylo/flow.toml")).unwrap();
        assert_eq!(flow_txt.matches("[[check]]").count(), 4, "{flow_txt}");
        assert!(flow_txt.contains("id = \"legacy-cwd\""));
        assert!(flow_txt.contains("id = \"legacy-argv\""));

        // Clear advisory warning lists ONLY the 2 checks referencing `.juno_task/scripts`
        let script_warn = rep
            .warnings
            .iter()
            .find(|w| w.contains(".juno_task/scripts"))
            .expect("expected warning about legacy .juno_task/scripts/ checks");
        assert!(script_warn.contains("legacy-cwd"), "{script_warn}");
        assert!(script_warn.contains("legacy-argv"), "{script_warn}");
        assert!(!script_warn.contains("modern-check"), "{script_warn}");
        assert!(!script_warn.contains("similar-prefix"), "{script_warn}");
    }

    #[test]
    fn v043_simple_mode_config_advisories_tasks_md_counting_and_skills_audit() {
        let fx = TestFixture::new("v043-simple-mode");
        fx.write_rel(
            ".juno_task/config.json",
            r#"{
  "controllerWorkspace": {
    "mode": "simple",
    "version": 1
  },
  "autoDependencyUpdate": false,
  "skipHooks": true,
  "envFilePath": ".juno_task/secrets/.env.yylo"
}"#,
        );
        fx.write_rel(".juno_task/simple-init.json", r#"{"mode":"simple"}"#);
        fx.write_rel(
            ".juno_task/simple-agent-guidance.md",
            "# Legacy simple guidance\n",
        );

        // `.juno_task/tasks/config.json` MUST be skipped; only `.md` task files count!
        fx.write_rel(".juno_task/tasks/config.json", r#"{"version":"1.0"}"#);
        fx.write_rel(".juno_task/tasks/ta/task_001.md", "# Task 1\n");
        fx.write_rel(".juno_task/tasks/ta/task_002.md", "# Task 2\n");
        fx.write_rel(".juno_task/tasks/ta/notes.txt", "non-md ignored\n");

        // Skills layout mimicking LLM_LEARNING: legacy v2 + custom + duplicate .claude/.pi dirs
        for name in [
            "artifact-yylo",
            "benchmark-yylo",
            "wiki-yylo",
            "experiment-log-yylo",
            "study-tutor",
        ] {
            fx.write_rel(&format!(".agents/skills/{name}/SKILL.md"), "# skill\n");
        }
        fx.write_rel(".claude/skills/artifact-yylo/SKILL.md", "# dup\n");
        fx.write_rel(".pi/skills/wiki-yylo/SKILL.md", "# dup\n");

        let before_juno = snapshot_tree(&fx.ctx.project_root.join(".juno_task"));
        let before_skills = snapshot_tree(&fx.ctx.project_root.join(".agents/skills"));

        let rep = plan_or_apply(
            &fx.ctx.project_root,
            &fx.ctx,
            &MigrateOptions {
                apply: false,
                include_ledger: false,
                force: false,
                json: false,
            },
        )
        .unwrap();

        // 2a. Simple mode -> flow.toml reported as skipped, not not_found
        let flow_item = rep
            .items
            .iter()
            .find(|i| i.target == ".yylo/flow.toml")
            .unwrap();
        assert_eq!(flow_item.status, "skipped");
        assert!(
            flow_item
                .detail
                .contains("v2 simple mode — .yylo/flow.toml not needed"),
            "{}",
            flow_item.detail
        );
        assert!(
            flow_item.detail.contains("yy init --mode advanced"),
            "{}",
            flow_item.detail
        );

        // 2b. Advisories for skipHooks, envFilePath, and simple-agent-guidance.md
        assert!(
            rep.warnings.iter().any(|w| {
                w.contains("skipHooks=true")
                    && w.contains("[safeguards]")
                    && w.contains("--no-hooks")
            }),
            "missing skipHooks warning: {:?}",
            rep.warnings
        );
        assert!(
            rep.warnings.iter().any(|w| {
                w.contains(".juno_task/secrets/.env.yylo")
                    && w.contains("deny_paths")
                    && w.contains(".juno_task/")
            }),
            "missing envFilePath warning: {:?}",
            rep.warnings
        );
        let rules_item = rep
            .items
            .iter()
            .find(|i| i.source == "AGENTS.md")
            .unwrap();
        assert_eq!(rules_item.status, "not_found");
        assert!(
            rules_item
                .detail
                .contains("legacy .juno_task/simple-agent-guidance.md is superseded by v3"),
            "{}",
            rules_item.detail
        );
        assert!(
            rules_item.detail.contains("yy init --mode simple"),
            "{}",
            rules_item.detail
        );

        // 2c. Only `.md` files counted in `.juno_task/tasks/` (tasks=2, NOT 4!)
        let ledger_item = rep
            .items
            .iter()
            .find(|i| i.target.contains("yylo-ledger"))
            .unwrap();
        assert!(
            ledger_item.detail.contains("tasks=2,"),
            "expected tasks=2 (skipping config.json & notes.txt), got: {}",
            ledger_item.detail
        );

        // 2d. Skills audit reports missing v3, legacy v2, custom preserved, and duplicate dirs
        let skills_item = rep
            .items
            .iter()
            .find(|i| i.source == ".agents/skills")
            .unwrap();
        assert_eq!(skills_item.status, "warning");
        assert!(skills_item.detail.contains("0/4 v3 core"), "{}", skills_item.detail);
        assert!(
            skills_item.detail.contains("yylo-v3-workflow"),
            "{}",
            skills_item.detail
        );
        assert!(
            skills_item.detail.contains("3 legacy v2: artifact-yylo, benchmark-yylo, wiki-yylo"),
            "{}",
            skills_item.detail
        );
        assert!(
            skills_item
                .detail
                .contains("2 custom (preserved): experiment-log-yylo, study-tutor"),
            "{}",
            skills_item.detail
        );
        assert!(
            skills_item.detail.contains(".claude/skills (1)"),
            "{}",
            skills_item.detail
        );
        assert!(
            skills_item.detail.contains(".pi/skills (1)"),
            "{}",
            skills_item.detail
        );
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("will be preserved") && w.contains("study-tutor")),
            "expected custom skill preservation note: {:?}",
            rep.warnings
        );
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("duplicate skill directories") && w.contains(".claude/skills")),
            "expected duplicate dirs warning: {:?}",
            rep.warnings
        );

        // Strictly read-only on dry-run
        assert!(!fx.ctx.project_root.join(".yylo").exists());
        assert_eq!(
            snapshot_tree(&fx.ctx.project_root.join(".juno_task")),
            before_juno
        );
        assert_eq!(
            snapshot_tree(&fx.ctx.project_root.join(".agents/skills")),
            before_skills
        );
    }

    #[test]
    fn v043_simple_init_marker_alone_triggers_simple_mode_and_clean_v3_skills_pass_ok() {
        let fx = TestFixture::new("v043-simple-marker-ok");
        // No config.json, only simple-init.json -> still detected as v2 simple mode
        fx.write_rel(".juno_task/simple-init.json", "{}\n");
        for core in V3_CORE_SKILLS {
            fx.write_rel(&format!(".agents/skills/{core}/SKILL.md"), "# v3 core\n");
        }
        fx.write_rel(".agents/skills/study-tutor/SKILL.md", "# custom\n");

        #[cfg(unix)]
        {
            // Symlinked `.claude/skills -> ../.agents/skills` must NOT be flagged as duplicate
            fs::create_dir_all(fx.ctx.project_root.join(".claude")).unwrap();
            std::os::unix::fs::symlink(
                fx.ctx.project_root.join(".agents/skills"),
                fx.ctx.project_root.join(".claude/skills"),
            )
            .unwrap();
        }

        let rep = plan_or_apply(
            &fx.ctx.project_root,
            &fx.ctx,
            &MigrateOptions {
                apply: false,
                include_ledger: false,
                force: false,
                json: false,
            },
        )
        .unwrap();

        let flow_item = rep
            .items
            .iter()
            .find(|i| i.target == ".yylo/flow.toml")
            .unwrap();
        assert_eq!(flow_item.status, "skipped");
        assert!(flow_item.detail.contains("v2 simple mode"));

        let skills_item = rep
            .items
            .iter()
            .find(|i| i.source == ".agents/skills")
            .unwrap();
        assert_eq!(skills_item.status, "ok", "{skills_item:?}");
        assert!(skills_item.detail.contains("4/4 v3 core"), "{}", skills_item.detail);
        assert!(
            skills_item.detail.contains("1 custom (preserved): study-tutor"),
            "{}",
            skills_item.detail
        );
        assert!(rep.warnings.is_empty(), "unexpected warnings: {:?}", rep.warnings);
    }
}
