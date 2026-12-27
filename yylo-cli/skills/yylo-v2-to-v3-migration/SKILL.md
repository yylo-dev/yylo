---
name: yylo-v2-to-v3-migration
description: Safe, reversible playbook for upgrading a legacy YYLO v2 project or controller to the native Rust v3 suite (yylo, yylo-ledger, yylo-flow) with zero impact on .juno_task/.
argument-hint: "[project path or migration step]"
---

# YYLO v2 → v3 Migration Playbook

Upgrading from YYLO v2 (`@yylo/cli` + Python `yylo-ledger` + `.juno_task/`) to native Rust v3 (`yylo 0.4.1`, `yylo-ledger 1.0.2`, `yylo-flow 0.2.1`) is **non-destructive and instantly reversible**. Legacy `.juno_task/` files are read-only during migration and remain 100% intact.

## Step 1: Activate v3 Binaries with `yylo-switch`

Choose the isolation level that fits your workflow:

```bash
# Option A — Side-by-side (keeps v2 yy/yylo-ledger untouched; adds yy3, ypl3, ygg3, ygl3, ycd3, yl1)
yylo-switch side-by-side

# Option B — Per-shell only (affects only this terminal tab; safe while other v2 tabs run)
eval "$(yylo-switch rust)"
eval "$(yylo-switch v2)"        # Switch this tab back anytime

# Optional ~/.zshrc helper adding `yylo-use rust | v2 | status`
eval "$(yylo-switch init)"

# Option C — Reversible machine-wide global switch (backs up Python yylo-ledger symlink)
yylo-switch global rust
hash -r
yylo-switch global v2           # Restore v2 globally anytime
```

Verify active binary paths and versions before proceeding:

```bash
yylo-switch status
```

## Step 2: Migrate Project Config & Rules (Dry-Run First)

Preview the generated `.yylo/config.toml`, `.yylo/flow.toml`, O(1) session/ref pointers, and read-only `AGENTS.md` budget audit:

```bash
yy migrate v2-to-v3 --dry-run
```

Inspect the diff/plan, then apply:

```bash
yy migrate v2-to-v3 --apply
```

Verify the resulting configuration, hooks, and rules budget:

```bash
yy doctor
```

## Step 3: Import Legacy `.juno_task/` Records (Read-Only)

`yylo-ledger import-legacy` reads `.juno_task/` without modifying a single legacy byte and imports tasks, artifacts, and wiki docs into the native v1 content-addressed store:

```bash
# Preview discovered legacy records (default is --dry-run)
yylo-ledger import-legacy --from .juno_task --dry-run

# Apply import into the v1 store with JSON summary
yylo-ledger -f json import-legacy --from .juno_task --apply

# Verify canonical store, SHA-256 blobs, WAL, and FTS5 index
yylo-ledger doctor --json
yylo-ledger list --limit 20
```

## Step 4: Verify Zero Impact & Instant Rollback

Confirm legacy `.juno_task/` is untouched and v3 commands operate cleanly:

```bash
git status -- .juno_task          # Must show no modifications to legacy .juno_task/
yy task doctor --json             # Verify target ref & flow readiness
yylo-ledger ready --json          # Confirm unblocked tasks imported cleanly
```

If anything blocks adoption, roll back immediately with zero data loss:

```bash
eval "$(yylo-switch v2)"          # Per-shell rollback
# or:
yylo-switch global v2 && hash -r  # Global rollback
```

## Step 5: Optional Post-Cutover Cleanup (Owner Approval Required)

Do **not** delete legacy artifacts during initial migration. Only after verifying full v3 parity—and with explicit human approval—retire:
- Duplicate v2 skills (`kanban-workflow`, `plan-kanban-tasks`, `ralph-loop`, `understand-project`) and replace `.agents/skills/` with the v3 skills pack.
- Competing rule files (`CLAUDE.md`, `.yylo/rules.md`) once consolidated into root `AGENTS.md`.
- Legacy `.venv_juno` environments and `.juno_task/` directories once v2 fallback is no longer needed.
