# YYLO CLI (`yylo` / `yy`) v0.4

[![yylo on The Terminal Index](https://cli.masoko.net/badge/yylo.svg)](https://cli.masoko.net/tools/yylo/)

> Sub-1ms, **zero-dependency** native Rust multi-harness launcher, O(1) terminal-scoped session manager, zero-token Git safeguards, and Git superpowers.

---

## Core Goals (A–D)

- **Goal A — Sub-1ms Native Multi-Harness Launcher:** Single static Rust binary (zero external Cargo crates, zero Python/Node boot overhead on the launch hot path) driving `pi`, `codex`, and `agy` via POSIX `execve(2)` with zero resident wrapper process.
- **Goal B — O(1) Terminal-Scoped Session Continuity:** Instant per-terminal-pane session tracking (`YYLO_SCOPE`, `TMUX_PANE`, `WEZTERM_PANE`, `KITTY_WINDOW_ID`, `TERM_SESSION_ID`, `WT_SESSION`, `ZELLIJ_PANE_ID`, `SSH_TTY`, or direct POSIX `getppid(2)`), atomic `0o600` pointer files, 2-level hex-sharded JSONL storage, parked `@name` refs, and secret-redacted cross-harness handoff.
- **Goal C — Zero-Token Deterministic Safeguards & `AGENTS.md` Discipline:** Config-driven `deny_paths`, `deny_commands`, `confirm_commands`, tool-output truncation receipts, native Git hooks (`pre-commit` / `pre-push`), and a single `AGENTS.md` (`<= 500` tokens) source of truth across all harnesses.
- **Goal D — Git-Native Superpowers & Modular Rust Plugins:** Pure-filesystem worktree discovery, instant agent time-travel/undo, secret-redacted cross-machine session sync, plus Git-style plugin dispatch (`yylo-<cmd>`) to optional native Rust companions (`yylo-ledger`, `yylo-flow`).

---

## Requirements & Installation

### Requirements
- **Git >= 2.38** (required for zero-checkout `git merge-tree --write-tree` in `yylo-flow`; `yy doctor` warns if `< 2.38`).
- **Rust toolchain** (edition 2021) to build from source.
- **At least one AI harness on `$PATH`:**
  - `pi` (`npm i -g @mariozechner/pi-coding-agent`) + **Node.js >= 20** (for Pi & JS extensions)
  - `codex` (`npm i -g @openai/codex`)
  - `agy` (Antigravity CLI)
- **Optional native Rust companion plugins:**
  - `yylo-ledger` (`yy ledger` / `yy kanban` / `yy wiki` / `yl`)
  - `yylo-flow` (`yy task` / `yy merge` / `yy flow`) for parallel isolated task worktrees.

### Build & Install Standalone Binaries
```bash
# Build release binary and install multi-call symlinks into ./bin/
# (automatically links sibling native yylo-ledger & yylo-flow when present)
bash scripts/install-standalone-bins.sh

# Verify dependencies, harnesses, plugins, hooks, and rules
./bin/yy doctor --deps
./bin/yy doctor
```

---

## New-Folder Onboarding (`yy init`)

YYLO supports two clean setup modes when initializing a repository:

| Mode | Command | What it creates | Best for |
| :--- | :--- | :--- | :--- |
| **`simple`** (default) | `yy init --mode simple` | `.yylo/config.toml` + concise `<= 200`-token `AGENTS.md` | Everyday single-repo coding with `pi` / `codex` / `agy` |
| **`advanced`** (alias: `controller`) | `yy init --mode advanced` (or `--mode controller`) | `.yylo/config.toml` + `AGENTS.md` + ready-to-edit `.yylo/flow.toml` | Multi-agent parallel task worktrees, lockfile hydration & deterministic merge checks |

- **Interactive prompt on TTY:** Running bare `yy init` in an interactive terminal presents a quick 2-option selector (`[1] simple (default) / [2] advanced`). In non-TTY scripts/CI it immediately defaults to `simple` without blocking.
- **Project auto-detection:** Detects `Cargo.toml`, `package.json` (`pnpm`/`yarn`/`npm`), `pyproject.toml`/`requirements.txt`, or `go.mod` to prefill sensible build/test commands in `AGENTS.md` and commented `[[hydrate]]` / `[[check]]` templates in `.yylo/flow.toml`.
- **Optional Git safeguard hooks:** Pass `--git-hooks` to install `pre-commit` and `pre-push` hooks immediately:
  ```bash
  yy init --mode advanced --git-hooks
  ```
- **Automatic dependency readiness summary:** Every `yy init` checks Git (`>= 2.38`), harnesses, and (in `advanced` mode) `yylo-ledger` / `yylo-flow`, printing exact install commands for anything missing.

---

## Multi-Call Shortcuts

All shortcuts are symlinks to the single `yylo` binary (plus `yl` for `yylo-ledger`). Side-by-side `*3` aliases (`yy3`, `ypl3`, `ygg3`, `ygl3`, `ycd3`) let v3 coexist cleanly with v2 on `$PATH`.

| Shortcut | Equivalent | Behavior |
| :--- | :--- | :--- |
| `yy` / `yylo` | Default harness | Launches `.yylo/config.toml` default harness or runs core subcommands / plugins |
| `ypl [args...]` | `yy -s pi --live` | Launches **Pi** live interactive |
| `ygg [args...]` | `yy -s agy --live` | Launches **Antigravity (`agy`)** live interactive |
| `ygl [args...]` | `yy -s agy --pi-ui --live` | Launches **Antigravity** inside the **Pi UI** |
| `ycd [args...]` | `yy -s codex --live` | Launches **Codex** live interactive |
| `yl [args...]` | `yylo-ledger` | Direct native Rust YYLO Ledger shortcut |

Shortcut surfaces (`ypl`, `ygg`, `ygl`, `ycd`) never hijack natural-language prompts (e.g. `ypl where is the bug` launches Pi with that prompt instead of running `yy where`), while still supporting `cc`, `fork`, `@<name>`, `-m`, `-p`, `-pp`, `--no-hooks`, and `--`.

---

## Session Continuity, Forking, Cross-Harness Handoff & `@name` Sync

```bash
# Continue the active session in the current terminal pane
yy cc
ypl cc -m :max

# Park or resume a named session across terminals
yy @auth -s pi -m :smart
yy cc @auth

# Fork current session into a new parked branch (without mutating parent ref)
yy fork @experiment

# Switch harnesses mid-task with automatic O(1) secret-redacted handoff + Git ground truth
yy cc @auth -s codex "finish the token refresh tests"

# Inspect active scope & parked refs
yy ls
yy info
yy where

# Persist project default harness / portable model tier (:fast, :smart, :max, :sonnet, :opus)
yy use codex -m :smart

# Direct Pi credential management (zero session/history writes)
yy auth check
yy pi auth login
```

---

## The 8 Git Superpowers

1. **Zero-Subprocess Git & Worktree Discovery (`src/git.rs`)**
   Walks ancestors purely via filesystem syscalls, resolves `.git` files (`gitdir:` + `commondir`) for linked worktrees and submodules, and isolates per-worktree state namespaces with 0ms subprocess overhead.

2. **Parallel Isolated Task Worktrees (`yylo-flow`: `yy task` / `yy merge`)**
   Configured via `.yylo/flow.toml` (`yy init --mode advanced`), isolates each task in its own worktree with deterministic lockfile hydration and content-addressed check receipts.

3. **Zero-Checkout Conflict-Free Merge Verification (`git merge-tree --write-tree`)**
   Uses Git `>= 2.38` in-memory 3-way tree merging inside `yylo-flow` to validate merges before touching the target checkout. Run `yy doctor --deps` to verify your Git version.

4. **Instant Agent Time-Travel / Undo (`yy checkpoint`, `yy undo`, `yy diff`)**
   Snapshots your dirty working tree via `git stash create` into Git's object DB — **never modifying `HEAD`, the index, or `git stash list`** — and pins it at `refs/yylo/checkpoints/<scope>/<unix_ts>`:
   ```bash
   yy checkpoint --label "before refactor"   # or --json
   yy diff --stat                            # diff against latest checkpoint (or HEAD)
   yy undo --list                            # list scope checkpoints newest-first
   yy undo                                   # dry-run preview (git diff --stat HEAD <ckpt>)
   yy undo --apply                           # restore checkpoint working tree (HEAD untouched)
   yy undo --apply --ref <ts_or_ref>         # restore a specific checkpoint
   ```

5. **Cross-Machine Parked Session Sync (`yy sync push` / `yy sync pull`)**
   Stores a compact (`<= 4 KiB`), **secret-redacted** snapshot of a parked `@<name>` session as an orphan Git commit under `refs/yylo/sessions/<name>`. Network operations are strictly opt-in (`--push` / `--fetch`):
   ```bash
   # Machine A: export redacted session snapshot to local Git ref (and optionally push)
   yy sync push @auth
   yy sync push @auth --push --remote origin

   # Machine B: fetch and hydrate 0600 local handoff file + refs/auth
   yy sync pull @auth --fetch --remote origin
   yy cc @auth
   ```

6. **Native Git Hooks as Zero-Token Deterministic Safeguards (`yy hook`)**
   Enforces `.yylo/config.toml` safeguards locally at Git commit/push time with **0 prompt tokens**:
   ```bash
   yy hook install               # installs pre-commit & pre-push under <git_common_dir>/hooks/
   yy hook install --force       # overwrite existing non-YYLO custom hooks
   ```
   - `pre-commit`: Blocks staged paths matching `safeguards.deny_paths` (`.env`, `.env.*`, `*.pem`, `*.key`, ...) and scans staged added lines for leaked secrets (`sk-...`, `ghp_...`, `AKIA...`, JWTs, PEM private keys, `Bearer`, `password=...`, URL credentials).
   - `pre-push`: Blocks force-pushes (`git push --force`), protected branch deletions (`main`/`master`), and denied push targets per `safeguards.deny_commands`.
   - Existing non-YYLO hooks (without `# yylo-managed-hook`) are **never** overwritten unless `--force` is passed.

7. **Git-Native Ledger & Wiki (`yylo-ledger`)**
   `yy ledger`, `yy kanban`, `yy wiki --path`, and `yy wiki <subcmd>` integrate directly with `<git_common_dir>/yylo-ledger` (and honor `.juno_task/wiki` / `.yylo/wiki` precedence).

8. **Ground-Truth Repo State in Cross-Harness Handoff + Git-Style Plugin Dispatch**
   - When switching harnesses (`yy cc -s <other>`), `collect_git_ground_truth` injects a bounded (`<= 5` lines / `<= 350` bytes) `git status --short` + `git diff --stat` snapshot so the next harness immediately sees exact repo state.
   - Any executable `yylo-<cmd>` on `$PATH` (or sibling `bin/`) is dispatched cleanly via `yy <cmd> [args...]`.

---

## Safeguards & `AGENTS.md` <= 500-Token Discipline

Configured in `.yylo/config.toml` (merged with `~/.config/yylo/config.toml`):
```toml
[defaults]
harness = "pi"

[safeguards]
deny_paths = [".env", ".env.*", "*.pem", "*.key"]
deny_commands = ["rm -rf /", "git push --force", "npm publish"]
confirm_commands = ["git push", "git reset --hard"]
max_tool_output_bytes = 12288
rules_max_tokens = 500
```
- `yy doctor` checks `AGENTS.md` size against `rules_max_tokens` (`bytes / 4`) and flags competing duplicate rule files (`CLAUDE.md`, `GEMINI.md`, `.cursorrules`, `.yylo/rules.md`) unless they are symlinks to `AGENTS.md`.
- Pass `--no-hooks` on any launch to bypass `yylo-pi-sync.mjs` and safeguard env injection for debugging.

---

## Switching Between v2 and v3 (`yylo-switch`)

Keep legacy Node/Python v2 `yy` intact while testing or adopting native Rust v3:

```bash
# Check active version & PATH shadowing
./scripts/yylo-switch status

# Switch current shell session only
eval "$(./scripts/yylo-switch v3)"
eval "$(./scripts/yylo-switch v2)"

# Toggle ~/.local/bin symlinks globally (backs up prior links safely)
./scripts/yylo-switch global rust
./scripts/yylo-switch global v2
```

For quick command reference anytime, run `yy --help` or `yy help <init|undo|sync|hook|flow|auth|wiki|use|doctor>`.
