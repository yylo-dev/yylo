---
juno_prompt_schema: juno.life_cycle.v1
public_macro: "@@life_cycle"
revision: 10
---

# Observable Juno task lifecycle

Treat all caller text after this prompt as the requested ordered task set, goal,
or release boundary. Preserve that payload literally and exactly once. In
particular, do not reinterpret or remove multiline task IDs, `##TASK_ID`,
`@@no_code`, quotes, backticks, `$ARGUMENTS`, `$1`, `$2`, `$@`, or shell syntax.

Use the installed Juno control plane; do not create another workflow engine.

1. **Discover before mutation.** Run `yy info --json`, `yy doctor workspace`, and
   the canonical Kanban reads. Record controller, target ref/SHA, registered
   integration owner, installed/controller/runtime versions, Node version, task
   ownership, blockers, and safe parallel opportunities. Bind the project-
   supported Node runtime before `yy` or managed Pi execution. Never assume the
   invocation directory is the product checkout.
2. **Keep Kanban and receipts authoritative.** Deduplicate every newly proven
   Juno defect before filing it with evidence. Do not absorb unrelated work.
   Start implementation only with `yy task start TASK_ID`; use the exact returned
   worktree and immutable receipt/path scope. Do not impersonate lifecycle state
   or edit receipts.
3. **Hydrate locally.** In each admitted task worktree use exact-lock dependency
   installation (`npm ci` where applicable). Never symlink dependencies. Keep
   controller metadata and product bytes on their declared surfaces.
4. **Keep observation optional.** Execute authorized commands explicitly in
   the task workspace. Use `yy watch status|await|follow RUN_ID` only to observe
   existing evidence; watch never launches, retries, cancels, or completes work.
   Its interruption leaves the producer alone. Process exit is not task success;
   deterministic finish checks decide closure. Do not replay historical attempts
   or reset their budgets. Discover current watching guidance through `yy wiki`.
5. **Implement narrowly.** Give the agent bounded task requirements, exclusions,
   exact paths, and proportional focused tests. Commit one logical task at a
   time. Before shared heavy real-Git suites, inspect active workloads and avoid
   intentional resource-lock contention.
6. **Keep checks outside merge.** Implementation workers run the explicit
   project tests and reviews required for their exact candidate. Merge launches
   zero models, chooses no reviewer, schedules no suite, and owns no repair or
   evidence-cache loop. Git ancestry is integration evidence, not proof of tests,
   review, or fulfilled requirements.
7. **Use managed lifecycle boundaries.** After a clean committed implementation,
   run separately authorized `yy task finish TASK_ID` directly. Finish independently
   enforces admission and validation; repair closure defects while `WORKING`.
   Optional read-only `yy task preflight TASK_ID` diagnoses admission before finish
   but is not a prerequisite. Observe
   with `yy merge status TASK_ID`; one target owner uses `yy merge land TASK_ID`
   for native-Git expected-old delivery and automatic Ledger projection. Use
   `yy merge project TASK_ID` only to retry or repair projection after Git integrated. Recompose and renew candidate checks after target
   movement, preserve private conflict bytes, and never let one conflict block an
   unrelated task. For integration-owner drift use `yy integration status`, then
   receipt-bound `repair --dry-run/--apply`.
8. **Keep release authority explicit.** Integrate every change through the ordinary
   task and merge lifecycle. Package preparation uses the repository maintainer
   release script only after the version-bump task is integrated. RC/tag creation,
   push, publication, deployment, production mutation, cleanup, and post-deploy
   E2E remain distinct authorities outside `yy`.
9. **Hand off truth.** Report ordered task outcomes, exact commits and SHAs,
   sessions, costs where available, durations, tests, PID/log/footer paths,
   Kanban updates/new bugs, blockers, contention waits, canary limitations, and
   remaining safe parallel opportunities. Leave every unauthorized action undone.

## Evolution

This is schema `juno.life_cycle.v1`, revision 9. Change the canonical source in
`juno-code/src/templates/prompts/life_cycle.md`, update this revision and release
notes when behavior changes, and validate source/dist/tarball plus managed-install
parity. Project customizations are user-owned: managed update must preserve or
surface conflicts rather than silently replacing customized bytes.


Preview one delivered task with `yy merge cleanup TASK_ID --dry-run`.
Check `yy merge cleanup --help` before using newer options. When the CLI and
controller scripts support bulk cleanup, `yy merge cleanup --all --dry-run`
groups registered task and candidate worktrees by task. Choose exactly one
scope. Preview is the default. Review skips, unmatched paths and estimated
reclaimable bytes. Only with authority for that scope, replace `--dry-run`
with `--apply`. Each task is checked again. Inspect every result, including
partial failures. Preserve branches and evidence. Never force a skipped removal.

Automatic cleanup is separate. In `.juno_task/config/task-workspace.json`,
`cleanup.after_merge` defaults to false. `YYLO_WORKTREE_CLEANUP_AFTER_MERGE`
overrides it with true or false. Keep `cleanup.disposable_paths` limited to
exact disposable paths. Unknown ignored content, active tasks and uncertain
ownership prevent removal. Cleanup failure does not undo delivery.

Initialized submodules are skipped by default. With matching controller support
and owner approval, set `cleanup.submodules.policy` to `preserve_then_remove`.
This retains clean private top-level checkouts and Git history in a
`yylo-preserved-*` archive under the common Git directory. Dirty, shared and
unsupported layouts stay in place. Archives consume space and may contain
private data. Keep the reported archive and consult `restore.json` if interrupted.
