---
name: yylo-flow
description: Parallel task-worktree and zero-checkout in-memory merge lifecycle using yylo-flow (yy task / yy merge), .yylo/flow.toml CoW hydration, Merkle check receipts, risk levels, and provenance.
argument-hint: "[task ID, merge action, or flow command]"
---

# YYLO Flow (`yylo-flow 0.2.1`)

`yylo-flow` (dispatched via `yy task` / `yy merge` or standalone `yylo-task` / `yylo-merge`) runs parallel task worktrees from **one repository topology**—no separate controller repo, no branch-switching your main checkout, and no manual hydration scripts.

Worktrees live under `~/.local/state/yylo/task-worktrees/<project_hash>/<task_id>`, each locked with `git worktree lock` to prevent accidental pruning while active.

## The 6-Command Lifecycle + Git Superpowers

```bash
# 1. Start (or reuse) an isolated locked worktree, CoW-hydrate deps, mark in_progress
yy task start task_01
yy task start task_02 --paths src/api,tests/api        # Scoped paths for large monorepos

# 2. Inspect active, ready, conflicted, and merged tasks (proactive conflict detection)
yy task status
yy task status --conflicts --json

# 3. Implement & commit cleanly inside the returned worktree, then finish
#    Verifies clean tree ahead of target, runs Merkle-cached checks, publishes refs/yylo/ready/<id>
yy task finish task_01

# 4. Review diffstat, Merkle risk level, check receipts, and dry-run merge status
yy merge review task_01 --json

# 5. Land via zero-checkout in-memory `git merge-tree --write-tree` + atomic CAS target ref update
yy merge land task_01                                  # Land one ready task
yy merge land --all                                    # Land all queued refs/yylo/ready/* tasks
yy merge land --daemon                                 # Run speculative auto-lander daemon

# 6. Safely preview & remove strictly clean + merged worktrees (dry-run is default)
yy task clean --all --dry-run
yy task clean --all --apply
```

Diagnostics and provenance tracing:

```bash
yy task doctor                                         # Verify target safety, worktrees, refs, cache
yy task doctor --fix-projection                        # Repair stale Ledger/ref projections
yy task provenance task_01 --json                      # Inspect task/commit/receipt/risk provenance
yy task provenance a1b2c3d --json                      # Trace any landed commit SHA back to its task
```

## Configuration: `.yylo/flow.toml`

Declare target ref, APFS Copy-on-Write dependency hydration (`[[hydrate]]`), and content-addressed check receipts (`[[check]]`) once in `.yylo/flow.toml`:

```toml
target = "refs/heads/main"
branch_prefix = "task/"
auto_clean = false

[[hydrate]]
cwd = "frontend"
lockfile = "pnpm-lock.yaml"
dir = "node_modules"
install = ["pnpm", "install", "--frozen-lockfile"]
toolchain = ["node --version", "pnpm --version"]

[[check]]
id = "rust-test"
cwd = "."
argv = ["cargo", "test"]
input_paths = ["Cargo.toml", "Cargo.lock", "src", "tests"]
toolchain = ["rustc --version", "cargo --version"]
timeout_secs = 300
```

- **`[[hydrate]]` (APFS CoW)**: Hashes `lockfile` + `toolchain` versions into a shared cache and clones `dir` into each worktree in milliseconds with near-zero extra disk usage.
- **`[[check]]` (Merkle path-closure receipts)**: Hashes exact tree blobs under `input_paths` plus `toolchain` and `argv`. If a ready task's merged tree preserves the same Merkle input hash, `yy merge land` reuses the verified receipt instead of re-running unchanged suites.

## Zero-Checkout Merge & Merkle Risk Levels

`yy merge land` performs a **zero-checkout in-memory merge** via `git merge-tree --write-tree` and advances the target ref with an atomic compare-and-swap update (`git update-ref`). Conflicting tasks are parked on `refs/yylo/conflict/<id>` without disturbing any other task or checkout.

Every review and land evaluates a deterministic **Merkle risk level** from the touched path closure:

| Risk Level | Typical Scope | Handling |
|---|---|---|
| `docs` | Documentation, comments, Markdown-only diffs | Fast-path review |
| `standard` | Normal source and test paths | Standard check receipts |
| `high` | Lockfiles, build/CI configs, migrations, auth/security paths | Explicit review before landing |

## Safety Boundaries

- **Never force-clean** a dirty or unmerged worktree. Always preview with `--dry-run` before `--apply`.
- Never manually edit or delete `refs/yylo/*` refs or `.git/worktrees` metadata; use `yy task doctor --fix-projection` if a Ledger projection lags after a crash.
- **Push, tag, release, publish, and deploy** are outside `yy merge land` and always require separate, explicit human authority.
