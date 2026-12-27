# Migrating from YYLO v2 (0.2.x) to YYLO v3 (0.4.x)

YYLO v3 is a zero-dependency native Rust toolchain (`yylo` CLI `0.4.1` + `yylo-ledger` `1.0.2` + `yylo-flow` `0.2.1`) designed to coexist **side-by-side** with legacy v2 (`@yylo/cli` + Python `yylo-ledger`).

**Core guarantee:** `yy migrate v2-to-v3` is **100% read-only** on `.juno_task/`. It never edits, renames, or deletes any legacy file, so rolling back to v2 is always a single shell command (`eval "$(yylo-switch v2)"`).

---

## 1. Do You NEED to Migrate?

Not every repository needs to cut over immediately. Use this decision matrix:

| Repository Type | Recommended Path | Action Needed |
| --- | --- | --- |
| **New repo / greenfield project** | **Use v3 natively** | Run `yy init`. No `.juno_task/` directory or Python venv is needed. |
| **Active v2 project (standard dev repo)** | **Zero-pressure side-by-side cutover** | Switch one shell tab via `eval "$(yylo-switch rust)"`, preview with `yy migrate v2-to-v3 --dry-run`, then apply when ready. Keep `.juno_task/` intact until you verify v3 for a few days. |
| **Managed v2 metadata controller** (e.g., active merge queue / `juno-mono` controller with `.juno_task/scripts` & `tasks.json`) | **Incremental adoption — keep `.juno_task/` untouched** | Keep `.juno_task/` intact for v2 compatibility while adopting native `yylo-ledger` (`import-legacy --apply`) and `.yylo/flow.toml` (`yylo-flow`) incrementally. Cut over global default only after verifying `yy doctor` and a full task/merge cycle. |
| **Archived / maintenance-only v2 repo** | **No migration required** | Continue using v2 (`eval "$(yylo-switch v2)"`) whenever needed. |

---

## 2. What Actually Needs Migration vs. What Stays Untouched

### Migrated automatically by `yy migrate v2-to-v3` (read-only on `.juno_task/`)

| Legacy v2 Source | Native v3 Target | Notes |
| --- | --- | --- |
| `.juno_task/config.json` (`defaultSubagent`, `defaultModel`, `defaultModels`, `modelShortcuts`) | `.yylo/config.toml` | Translates harness defaults, per-harness default models, and `:tier` shortcuts into `[defaults]`, `[models]`, and `[tiers.<harness>]`. Skips if `.yylo/config.toml` exists unless `--force`. |
| `.juno_task/config/task-workspace.json` (`target_ref`, `cleanup.after_merge`, `focused_validation`, `validation_profiles`) | `.yylo/flow.toml` | Emits `target`, `auto_clean`, and deduplicated `[[check]]` entries (`id`, `cwd`, `argv`, `input_paths`, `timeout_secs`) ready for `yylo-flow`. Skips if `.yylo/flow.toml` exists unless `--force`. |
| `session_continuity.v2.json` (in `.juno_task/state/`, `.juno_task/`, `<git-common-dir>/juno/session_metadata/`, or `~/.local/state/yylo/`) | `$YYLO_STATE_DIR/p/<hash>/{refs,scopes}/` | Converts active scopes and named `branches` into O(1) atomic `ScopePointer` files (`0600`). Sanitizes ref names via v3 rules and safely skips invalid/empty session IDs or unsupported v2-only subagents with a warning. |
| `.juno_task/{ledger,tasks,artifacts,documents}` | Native Rust `yylo-ledger` store | `--dry-run` counts legacy files and prints the exact `yylo-ledger import-legacy` command. `--apply --ledger` invokes `yylo-ledger import-legacy --from .juno_task --apply` read-only and reports imported vs. skipped counts. |
| `AGENTS.md` & `CLAUDE.md` | Advisory audit only (never modified) | Checks `AGENTS.md` size against the **500-token v3 target** and flags duplicate rule files (`CLAUDE.md`, `GEMINI.md`, `.cursorrules`, `.yylo/rules.md`). Trim or replace `CLAUDE.md` with a symlink (`ln -sf AGENTS.md CLAUDE.md`) manually when ready. |

### What does NOT need migration (retire only *after* cutover is verified)

These legacy v2 artifacts have no v3 equivalent and are **ignored** by v3. Leave them untouched during side-by-side testing, and retire them only after you no longer plan to roll back to v2:

- **`.venv_juno/`** — Python virtual environment for legacy Python `yylo-ledger` and controller scripts (replaced by single native Rust binaries with zero runtime deps).
- **`.juno_task/scripts/` & `.juno_task/managed-assets.json`** — Managed Python/Bash lifecycle scripts (replaced by `yylo-flow` + `.yylo/flow.toml`).
- **`.juno_task/state/tasks.json`, `.juno_task/locks/`, `.juno_task/logs/`, `.juno_task/cache/`** — Legacy monolithic JSON state, lock directories, and runner logs (replaced by sharded O(1) `yylo-ledger` WAL/SQLite index and lock-free atomic scope pointers).
- **`.juno_task/continue_scope_runtime.json`** — Volatile v2 PID liveness registry (replaced by v3 direct env/PPID O(1) scope keys).
- **`.juno_task/promptMacros` & `.juno_task/prompts/`** — Legacy v2 prompt macros; migrate only the ones you still use into concise `AGENTS.md` rules or project skills.

---

## 3. Four-Step Zero-Downtime Cutover Playbook

Run these four steps inside your repository root. Steps 1–3 only affect your current shell tab until you explicitly opt in globally.

### Step 1 — Activate v3 in the current shell tab only

```bash
eval "$(yylo-switch v3)"
yylo-switch status
```

Other terminal tabs and background v2 jobs remain untouched on v2.

### Step 2 — Preview the migration plan (0 filesystem writes)

```bash
yy migrate v2-to-v3 --dry-run
```

Inspect the output:
- Verify the mapped harness, default models, and tier shortcuts for `.yylo/config.toml`.
- Verify `target`, `auto_clean`, and `[[check]]` count for `.yylo/flow.toml`.
- Review discovered continuity refs/scopes and legacy ledger counts.
- Optional: preview the ledger import in detail before applying:

```bash
yylo-ledger import-legacy --from .juno_task --dry-run
```

### Step 3 — Apply migration losslessly (preserving `.juno_task/`)

```bash
yy migrate v2-to-v3 --apply --ledger
```

What this writes (idempotently — re-running without `--force` skips existing v3 targets):
- `.yylo/config.toml`
- `.yylo/flow.toml`
- O(1) session pointers under `~/.local/state/yylo/p/<project_hash>/{refs,scopes}/`
- Imported tasks, documents, and artifacts in the native `yylo-ledger` store

**`.juno_task/` is NOT modified or deleted.**

*(Use `--apply` without `--ledger` if you want to migrate config, flow checks, and session pointers first and import ledger records separately later.)*

### Step 4 — Verify health with `yy doctor`

```bash
yy doctor
yy sessions
yylo-ledger status
```

Confirm:
- Native harnesses (`pi`, `codex`, `agy`) and plugins (`yylo-ledger`, `yylo-flow`) report healthy.
- `yy sessions` shows your migrated `@ref` pointers.
- `AGENTS.md` warnings (if any) are reviewed: trim `AGENTS.md` toward `<= 500` tokens and replace duplicate `CLAUDE.md` with `ln -sf AGENTS.md CLAUDE.md` if desired.

Once verified across your daily workflow, you may optionally switch your machine default to v3:

```bash
yylo-switch global rust
```

---

## 4. Instant Rollback Playbook

Because `.juno_task/` is never mutated by v3 migration, rollback takes under one second with zero data loss:

### Per-shell rollback

```bash
eval "$(yylo-switch v2)"
yylo-switch status
```

### Global rollback (if you ran `yylo-switch global rust`)

```bash
yylo-switch global v2
yylo-switch status
```

### Optional cleanup of generated v3 files (only if abandoning v3)

```bash
rm -rf .yylo/config.toml .yylo/flow.toml
```

Your original `.juno_task/` configuration, legacy ledger, scripts, and `tasks.json` remain intact byte-for-byte.
