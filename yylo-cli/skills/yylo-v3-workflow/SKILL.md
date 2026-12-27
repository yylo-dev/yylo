---
name: yylo-v3-workflow
description: Core YYLO v3 developer and agent workflow covering canonical AGENTS.md, deterministic safeguards, multi-call shortcuts, unified model/harness switching, stateless session sync, and Git-native checkpoints.
argument-hint: "[workflow task, harness/model switch, or session command]"
---

# YYLO v3 Core Workflow

YYLO v3 (`yylo 0.4.0`) replaces v2's multi-file rules bloat and pre-edit ceremonies with a single sub-millisecond Rust launcher, deterministic runtime safeguards, and stateless Git-native sessions.

## Zero Pre-Edit Ceremonies

Start implementing directly. Do **not** run legacy v2 rituals (`yy scripts doctor`, `yy task preflight`, `controller_resolver.py`, or `task_dependency_hydration.md`) before editing code. Run `yy doctor` only when diagnosing missing harness binaries, broken hooks, or rule-budget violations.

## Canonical Rules & Deterministic Safeguards

Maintain **one** project instruction file: root `AGENTS.md` kept **≤ 500 tokens** (~2,000 bytes). Do not create competing `CLAUDE.md`, `.yylo/rules.md`, `GEMINI.md`, or `.cursorrules` files (if an external tool requires `CLAUDE.md`, make it a symlink to `AGENTS.md`).

Move mechanical guardrails out of prose and into `.yylo/config.toml` under `[safeguards]`. Safeguards consume **0 prompt tokens** until triggered:

```toml
[defaults]
harness = "pi"

[safeguards]
deny_paths = [".env", ".env.*", "*.pem", "*.key"]
deny_commands = ["rm -rf /", "git push --force", "npm publish"]
confirm_commands = ["git push", "git reset --hard"]
max_tool_output_bytes = 12288   # 12 KiB cap; full output saved to 0600 receipt
rules_max_tokens = 500
```

Bulky `tool_result` outputs exceeding `12288` bytes (12 KiB) are truncated to a UTF-8-safe head+tail preview while the full raw output is written to a `0600` receipt file on disk so context stays clean without losing evidence.

Initialize a minimal `.yylo/config.toml` and `AGENTS.md` in any repo with:

```bash
yy init
```

## Multi-Call Shortcuts & Unified Switching

All shortcuts resolve to the same `yylo` binary (use the `3` suffix—`yy3`, `ypl3`, `ygg3`, `ygl3`, `ycd3`—when running side-by-side with v2):

| Command | Behavior |
|---|---|
| `yy` / `yylo` | Launch default harness or dispatch subcommand/plugin |
| `ypl` | Launch **Pi** live |
| `ygg` | Launch **Antigravity (`agy`)** live |
| `ygl` | Launch **Antigravity** with Pi UI (`--pi-ui`) |
| `ycd` | Launch **Codex** live |

Switch harnesses, models, reasoning effort, and prompt inputs uniformly across every shortcut:

```bash
# Harness & tier switching (:fast, :smart, :max, :opus, :sonnet, or concrete model ID)
yy -s pi -m :smart --thinking high
ypl -m :max --thinking xhigh
ycd -m :fast -p "Summarize recent auth changes"

# Persist default harness and/or model into .yylo/config.toml
yy use pi -m :smart

# Prompt from file (mutually exclusive with -p/--prompt)
yy -pp prompts/audit.md
yy --prompt-file prompts/audit.md --live

# Bypass Pi sync hook & safeguard env injection for debugging
yy --no-hooks -s pi

# Manage Pi credentials
yy pi auth status
yy pi auth login
```

Pass harness-native flags verbatim after `--` (e.g., `ypl -- --verbose`).

## Stateless Sessions & Cross-Harness Handoff

Every terminal tab/pane automatically maintains an O(1) scope pointer—no manual session IDs required:

```bash
yy cc                        # Continue current terminal scope session (works on ypl/ygg/ygl/ycd)
yy fork                      # Branch current session into a new session
yy fork @experiment          # Fork and park under a named ref
yy @experiment               # Resume parked @experiment (or create & park if new)
yy ls                        # List active scope session and parked @refs

# Cross-harness handoff: resume current scope in a different harness
yy cc -s codex
yy cc -s agy -m :max

# Push/pull parked sessions across machines via Git refs
yy sync push @experiment
yy sync pull @experiment
```

## Git-Native Checkpoints & Pre-Commit Hook

Create lightweight, reversible safety points while iterating without polluting commit history:

```bash
yy checkpoint --label "before auth refactor"   # Snapshot working tree state
yy diff                                        # Inspect changes since last checkpoint
yy undo                                        # Dry-run preview against latest checkpoint
yy undo --apply                                # Restore working tree (HEAD untouched)
yy hook pre-commit                             # Run safeguard/secret/rules checks before commit
```

## Quick Diagnostics

```bash
yy info      # Show project root, git common dir, hash, state dir, and active scope
yy doctor    # Verify harness binaries, hook assets, AGENTS.md token budget, and safeguards
```

## Safety Boundaries

- Never bypass `[safeguards]` (`--no-hooks` is for explicit human debugging only).
- Never duplicate prose rules across multiple agent instruction files.
- Push, publish, release, and force-reset operations always require explicit human authority.
