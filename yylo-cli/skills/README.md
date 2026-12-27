# YYLO v3 Skills Pack

Zero-bloat, zero-duplication agent skills tailored to the native Rust YYLO v3 suite:

- **`yylo 0.4.1`** (`yy`, `ypl`, `ygg`, `ygl`, `ycd`)
- **`yylo-ledger 1.0.2`** (`yl`, `yy ledger`, `yy wiki`)
- **`yylo-flow 0.2.1`** (`yylo-task`, `yylo-merge`, `yy task`, `yy merge`)

Every skill enforces strict token discipline (≤ 900 words, ~870–1,270 approx tokens using `bytes / 4`), contains zero legacy v2 flags, and relies on deterministic runtime safeguards instead of repetitive prose warnings.

## Skill Index & Token Budgets

| Skill | Binary Scope | Words | Approx. Tokens (`bytes/4`) | Purpose |
|---|---|---:|---:|---|
| [`yylo-v3-workflow/SKILL.md`](./yylo-v3-workflow/SKILL.md) | `yylo 0.4.1` | 685 | 1,228 | Canonical `AGENTS.md` (≤ 500 tokens), `[safeguards]`, shortcuts, unified switching, stateless sessions & checkpoints |
| [`yylo-ledger-v1/SKILL.md`](./yylo-ledger-v1/SKILL.md) | `yylo-ledger 1.0.2` | 709 | 1,267 | Tasks, immutable revisioned artifacts & wiki docs, FTS5 search, provenance keys, secret guard, `git-sync` |
| [`yylo-flow/SKILL.md`](./yylo-flow/SKILL.md) | `yylo-flow 0.2.1` | 618 | 1,158 | Parallel locked worktrees, `.yylo/flow.toml` CoW hydration & Merkle check receipts, zero-checkout merge, risk & provenance |
| [`yylo-v2-to-v3-migration/SKILL.md`](./yylo-v2-to-v3-migration/SKILL.md) | All v3 binaries | 477 | 871 | Reversible upgrade via `yylo-switch`, `yy migrate v2-to-v3`, and read-only `yylo-ledger import-legacy` |

## Installation & Discovery

Install user-wide for Pi (`~/.pi/agent/skills`) or project-local (`.agents/skills`) by symlinking or copying the four skill directories:

```bash
# User-wide discovery (Pi / multi-project)
mkdir -p ~/.pi/agent/skills
for s in yylo-v3-workflow yylo-ledger-v1 yylo-flow yylo-v2-to-v3-migration; do
  ln -sfn "$(pwd)/skills/$s" "$HOME/.pi/agent/skills/$s"
done

# Project-local discovery (Codex / Antigravity / repo-scoped agents)
mkdir -p .agents/skills
for s in yylo-v3-workflow yylo-ledger-v1 yylo-flow yylo-v2-to-v3-migration; do
  cp -R /path/to/yylo-cli/skills/$s ".agents/skills/$s"
done
```

Keep root `AGENTS.md` ≤ 500 tokens and let agents load these skills on demand instead of duplicating their instructions into `AGENTS.md` or `CLAUDE.md`.

## Retired v2 Skills & Ceremonies

The following legacy v2 skills and rituals are intentionally retired in v3:

1. **Duplicate v2 skill pairs (4 pairs collapsed into 1 canonical pack):**
   - `kanban-workflow` (duplicated `ledger-tasks-yylo`)
   - `plan-kanban-tasks` (duplicated `plan-ledger-tasks-yylo`)
   - `ralph-loop` (duplicated `ralph-loop-yylo`)
   - `understand-project` (duplicated `understand-project-yylo`)
2. **Fragmented Ledger/controller skills consolidated into `yylo-ledger-v1` + `yylo-flow`:**
   - `ledger-tasks-yylo`, `artifact-yylo`, `wiki-yylo`, `workflow-yylo`, `plan-ledger-tasks-yylo`, `ralph-loop-yylo`, `understand-project-yylo`
3. **Eliminated v2 pre-edit ceremonies & runtime overhead:**
   - `.venv_juno` Python virtual environment bootstrap
   - `task_dependency_hydration.md` (~2K-token pre-edit hydration ritual) — replaced by declarative `[[hydrate]]` APFS CoW caching in `.yylo/flow.toml`
   - `yy scripts doctor` / `yy skills status` / `yy task preflight` pre-edit rituals
   - `.juno_task/scripts/controller_resolver.py` multi-repo controller routing
   - Copy-pasted prose guardrails (`CLAUDE.md` + `AGENTS.md` + `.yylo/rules.md`) — replaced by deterministic `[safeguards]` in `.yylo/config.toml`
