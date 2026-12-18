# YYLO release notes

## 0.2.19

- Add Google AI Ultra Pi model shortcuts `:neon` (`google-ai-ultra/gemini-4-neon`), `:carbon` (`google-ai-ultra/gemini-4-carbon`), and `:hydro` (`google-ai-ultra/gemini-4-hydrogen`) across `pi.py`, CLI help, subagent model compatibility checks, documentation, and tests.

## 0.2.18

- Add live Pi UI auto-exit parity for `ygl` (`yylo antigravity --pi-ui` / `--live`) with `-i`/`--max-iterations`, `--session-dir`, `--auto-exit`/`--no-auto-exit`, `/dev/tty` stdin fallback, and error exit propagation while keeping bare `ygl` interactive.
- Enable `--live` for orchestrated `yy -s antigravity --live` across CLI validation, `ShellBackend`, `antigravity.py`, and `ServiceInstaller`, with structured capture receipts and compatibility for `--thinking` and `--additional-args`.
- Sync bundled `yylo-skills` submodule reference to `v2.1.3`.
- Retire slow legacy migration and older controller-generation suites from the fast/release Vitest configs (retaining them in `npm run test:full`) and verify managed assets explicitly during release preparation.

## 0.2.17

- Add loopback `yylo web` (`yylo web`) console with multi-folder tmux sessions, Pi history, SQLite-backed conversation and usage persistence grouped by named project, native Pi and Antigravity ACP streaming chats, project environment and controller credential resolution, model discovery, remembered project choices, and idle ACP agent sleeping.
- Integrate Antigravity ACP with YYLO subagents, streamed output, and Pi UI.
- Harden delivered worktree cleanup to preserve private submodules, reconcile delivered worktrees in bulk, and admit explicit hidden dependency cache roots.
- Align documentation for the canonical `yylo` command (and `yy` alias), cleanup scopes, and `yylo web`.

## 0.2.16

- Add default-off post-merge worktree cleanup with controller configuration and strict environment override, per-task preview/apply, preservation checks, and separate cleanup outcomes.
- Align lifecycle skills and requirements with explicit cleanup opt-in.

## 0.2.15

- Update Pi defaults and `:gpt`/`:astra` to GPT-6.2 Astra and `:sol` to GPT-6.2 Sol.
- Add `:terra` and update `:mini` to GPT-6.1 Terra; keep `:luna` on GPT-6 Luna.
  All four model families use the ChatGPT Codex provider (`openai-codex`).
- Align CLI help and documentation, with exact provider/model dispatch regression coverage.

## 0.2.14

- Parse shipped hydration YAML argv/probe/output lists without requiring PyYAML
  in the caller’s Python environment; exercise real YAML in packed acceptance.

- Allow controller generation upgrades with missing historical task packages.
  Validate current/candidate compatibility while preserving task state, ownership,
  and exact historical pins; authenticate historical packages only on selection.
- Cover upgrade, repeated upgrade, unrelated task start, and explicit historical
  continuation refusal with missing artifacts.

## 0.2.13

- Allow current-runtime admission and new task starts when an unrelated historical
  task's pinned package is unavailable, including archived predecessors whose
  lifecycle still records WORKING. Preserve historical pins and ownership.
- Continue authenticating the exact retained package for a selected old attempt.
  Refusals now identify its task, attempt, installed root, artifact and digest.

## Unreleased

### 0.2.10 source baseline

- Require independently installed `@yylo/benchmark@0.2.0` for the breaking thin
  runner lifecycle (case, run, evaluate, report, disqualify). Old 0.1.x executables
  are rejected before dispatch; `yy benchmark` remains a transparent delegate.
- Require canonical skills `^2.1.0`, including updated Benchmark preparation,
  trusted-host limits, workflow-prefix comparisons and independent evaluation.
  CLI installation does not overwrite installed skills.

These are unreleased source changes, not evidence of publication or an installed
upgrade. Benchmark and skills require separately authorized releases.

### Earlier 0.2.7 source changes

- **Breaking: external implementation, deterministic delivery.** Autonomous task
  run/resume and implementation budget recovery refuse without dispatch. Agents
  implement/test/commit in the task workspace; finish and native merge retain
  admission, validation, ownership and conflict protection. Historical attempts
  are preserved and never automatically replayed.
- **Watch is optional and read-only.** The former execution/producer machinery is
  removed. Status, await and follow observe existing evidence without launching,
  cancelling, retrying, or completing tasks. Process exit is distinct from task
  completion, semantic outcome and cleanup. Missing evidence is not success.
- Shipped controller instructions, generated implementation references, lifecycle
  guidance and README describe this boundary. Independent skill source is updated
  separately; CLI delivery does not publish or install a skills release.

- Standalone `yy task preflight` is optional in managed agent guidance and the
  lifecycle prompt (v1 revision 9). The ordinary path is clean commit then
  `yy task finish`; finish retains all admission and validation enforcement.

## 0.2.3-rc.3

Companion package: `@yylo/benchmark@0.1.1-rc.2`.

Comparison baseline: published `@yylo/cli@0.2.3-rc.2`. This candidate contains
the integrated CLI changes that landed after rc.2 while retaining the exact,
already-published Benchmark companion artifact.

### Issues and capabilities to verify

- **Native Git delivery replaces the retired merge queue.** Task state
  transitions, integration routing, and installed templates now use the
  Git-native delivery contract and retain compatibility aliases only at the
  public routing boundary.
- **Machine output is versioned and deterministic.** CLI execution can emit the
  public execution envelope, with package and binary tests covering stable
  machine-readable behavior.
- **Runtime source adoption is bound and atomic.** Controller generation
  adoption validates ownership and executes through the registered runtime
  instead of silently mixing source and installed generations.
- **Workspace completion monitoring is available.** The CLI includes the
  integrated tmux workspace commands and completion monitoring behavior.
- **Ledger 0.3.1 is the exact supported runtime.** Delegation, managed toolchain
  policy, documentation, and package tests agree on stable `yylo-ledger 0.3.1`
  and its native Record surfaces.
- **Managed controller metadata is admission-bound.** Runner updates preserve
  and verify metadata written during task admission before managed execution.

### Candidate acceptance checklist

- CLI tests, typecheck, build, managed-asset checks, and packed-install smoke
  pass from the protected integration target on Node 22.
- The packed CLI artifact is published as `@yylo/cli@0.2.3-rc.3` under `next`;
  the unchanged Benchmark artifact remains exactly
  `@yylo/benchmark@0.1.1-rc.2`.
- Fresh-prefix runtime installation and controller rebind verify the exact npm
  integrity and installed executable identity.

## 0.2.3-rc.2 (local candidate)

Companion package: `@yylo/benchmark@0.1.1-rc.2`.

Comparison baseline: local `@yylo/cli@0.2.3-rc.1` and
`@yylo/benchmark@0.1.1-rc.1`. This is a local candidate only: no npm
publication, Git tag, GitHub release, push, or deployment is implied.

### Issues and capabilities to verify

- **CLI skills use the canonical suffixed set.** Command routing, installed
  skill names, argument contracts, and task-workspace admission expectations
  now target the independently versioned suffixed skill set instead of stale
  unsuffixed package copies (`cbd382d68`).
- **Fresh initialization creates a healthy workspace topology.** `yy init` now
  bootstraps the managed controller registration and local topology required by
  `yy info`, workspace doctor, and ordinary commands in a new Git repository
  (`80cdfd22d`).
- **Retired release-train assets stay retired.** Candidate packages no longer
  copy removed release-train templates or emit their tombstones as package
  payload (`036df69c7`, `90cdfa247`, `c6f3db6be`).
- **Template package tests retain their explicit mode.** Retirement cleanup no
  longer strips the package-template test-mode contract (`f25f2e12f`).
- **Template copying invokes the correct script entry.** The build now executes
  the intended template copier and verifies the resulting candidate payload
  (`2d6be606c`).
- **Lifecycle routing covers resumable operations.** The launcher routes the
  registered `task resume` and `merge resume` commands through the same fenced
  orchestration boundary as their CLI registrations.
- **Exact-base lock updates remain merge-admissible.** Merge composition admits
  the package-lock changes produced from the frozen exact base (`6d540e520`).
- **Candidate guidance and managed identity match the shipped generation.**
  Exact CLI/Benchmark install examples, the controller inventory checksum and
  package identity, and the target-bound recovery fixture are refreshed after
  the post-rc.1 changes so identity/parity checks accept the coherent pair.
- **Release-suite fixtures are deterministic under host load.** Benchmark's
  TERM-resistant descendant test allows enough startup time for PID evidence;
  CLI hard-kill and detached-descendant fixtures wait for complete/observable
  process evidence; color capability tests explicitly isolate `FORCE_COLOR`.
- **Merge-queue fixtures follow current evidence contracts.** Exact-lock
  hydration, managed-destination reopen, frozen candidate identity, and
  target-keyed attempt assertions now exercise the current runtime contracts
  without relying on map insertion order.
- **Benchmark remains the version-locked companion.** Aside from that test-only
  release-gate repair, Benchmark has no product code delta from rc.1 and is
  rebuilt and packed as `0.1.1-rc.2` so the local pair has one unambiguous
  candidate identity.

### Candidate acceptance checklist

- CLI and Benchmark tests, typechecks, and builds pass from exact lockfiles on
  Node 22; managed-asset, skill-contract, and fresh-init package checks pass.
- Packed artifact identities are exactly `@yylo/cli@0.2.3-rc.2` and
  `@yylo/benchmark@0.1.1-rc.2`, with SHA-256 checksums recorded outside Git.
- Both local tarballs install globally and `yy --version` plus
  `yylo-benchmark --version` resolve from the active npm prefix.
- A unique disposable `/tmp` Git repository passes non-interactive `yy init`,
  `yy info --json`, `yy doctor workspace`, CLI/Benchmark help delegation, and
  `yy watch exec pwd` without model or provider dispatch.

## 0.2.3-rc.1 (local candidate)

Companion package: `@yylo/benchmark@0.1.1-rc.1`.

Comparison baseline: published `@yylo/cli@0.2.2` and
`@yylo/benchmark@0.1.0`. This is a local candidate only: no npm publication,
Git tag, GitHub release, push, or deployment is implied.

### Issues and capabilities to verify

- **Fresh initialization keeps consumer configuration local.** New managed
  projects no longer inherit source/controller configuration that belongs to
  the package repository (`b06fb2005`). Verify with `yy init` in a fresh Git
  repository and inspect `yy info --json` and generated `.juno_task` files.
- **Fresh integration workspaces can bootstrap their registration.** The
  integration setup path can establish the expected workspace registration
  instead of requiring pre-existing local state (`9035e872f`).
- **Task admission is classified before runtime bootstrap.** Unsupported or
  mismatched admissions now fail on their actual admission reason rather than
  being obscured by bootstrap handling (`6e9ab1bd6`).
- **Task submissions have one immutable identity and coherent evidence.** Task
  submission/evidence handling was consolidated, unreachable handoff surfaces
  were removed, and focused evidence is cache-free (`68ac8f32a`, `9ac201432`,
  `9f5691a72`, `35861ca21`).
- **Lifecycle completion is resumable.** Landed finalization and task resume now
  route through the fenced owner and preserve synchronized runtime/template
  contracts (`a99853787`, `cf46cfb76`, `803d2666e`).
- **Umbrella work uses delivery checkpoints.** Ordinary task consumers now use
  the simplified lifecycle; eligibility is visible, repeated deterministic
  failures are suppressed, and queue review retains advisories without
  over-owning implementation (`95486d572`, `3b27f4583`, `3125df097`,
  `32382632a`).
- **Managed asset identity is canonical.** Runtime asset identities and
  inventories were refreshed so installed/controller parity checks compare the
  intended generation (`0b7a43c14`, `e6d80305b`).
- **YYLO skills are independently versioned.** Skills move to the canonical
  `yylo-skills` source/submodule and remote acquisition boundary instead of
  stale package-bundled copies (`afa142b5d`, `0490b5afd`, `2e9faa1b6`,
  `f90f8d2cb`).
- **Workspace relocation is receipt-bound and portable.** Relocation preserves
  explicit authority and authored-path admission across host layouts
  (`ff932becd`, `40abe12d8`).
- **Native Ledger controller state is checkpointed.** Controller policy and
  native Record storage inventory are bound consistently (`fcac78d7b`,
  `aec2a0778`).
- **Benchmark governed workflow CLI is restored.** The companion Benchmark
  candidate exposes the governed workflow command path again (`d43408558`).
- **Benchmark sandbox failures are actionable.** Unsupported or unavailable
  filesystem sandboxing now reports the actual environment limitation rather
  than an ambiguous execution failure (`55548d42c`).

### Candidate acceptance checklist

- CLI and Benchmark tests, typechecks, builds, package parity, and packed-pair
  checks pass from exact lockfiles on Node 22.
- Packed artifact identities are exactly `@yylo/cli@0.2.3-rc.1` and
  `@yylo/benchmark@0.1.1-rc.1` with recorded checksums.
- Both tarballs install globally and `yy --version` / `yylo-benchmark --version`
  report the candidate versions from the expected npm prefix.
- A unique disposable `/tmp` Git repository passes `yy init`, `yy info --json`,
  `yy doctor workspace`, help delegation, and `yy watch exec pwd` without model
  or provider dispatch.

Test-only fixture, timeout-budget, managed-inventory, and documentation commits
are intentionally not presented as separate user-facing fixes; they support the
checks above.
