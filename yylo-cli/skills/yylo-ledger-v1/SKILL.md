---
name: yylo-ledger-v1
description: Operate the native Rust yylo-ledger (yl / yy ledger / yy wiki) for tasks, immutable revisioned artifacts and wiki docs, FTS5 search, provenance, secret scanning, and orphan-ref Git sync.
argument-hint: "[record ID, search query, or ledger operation]"
---

# YYLO Ledger v1 (`yylo-ledger 1.0.2`)

`yylo-ledger` (`yl`, `yy ledger`, or `yy wiki`) is a native Rust system of record backed by content-addressed SHA-256 blobs, append-only per-record JSONL revision logs, an incremental SQLite FTS5 trigram index, and orphan-ref Git sync (`refs/yylo/ledger`).

## Output & Global Flag Contract

Global options (`-f json`, `--json`, `-f ndjson`, `-f raw`, `-f table`, `-d <dir>`, `-q`) work **before or after** any subcommand. In JSON mode, `stdout` is strictly a **single valid JSON document** with zero banner noise; diagnostics always go to `stderr`.

```bash
yl -f json ready
yy ledger get task_abc123 --json
yl search --query "retry" -f json
```

Never edit Ledger store files directly; always mutate through `yylo-ledger` / `yy ledger`.

## Tasks (`create`, `list`, `search`, `ready`, `deps`, `mark`, `update`, `archive`)

Statuses: `backlog`, `todo`, `in_progress`, `done`, `archive`.

```bash
# Create a task with tags, blockers, and related tasks
yl create --title "Add exponential backoff" --status todo \
  --tags cli,p0 --blocked-by task_01 --related-tasks task_00 \
  --body "Jittered retries on 429" --json

# Browse & discover (hot records by default; add --all or --scope archive|all for cold)
yl list --kind task --status todo --limit 20 --json
yl ready --tag p0 --limit 10 --json
yl deps task_02 --json

# Full-text FTS5 search (--projection: summary | metadata | full)
yl search --query "exponential backoff" --kind task --projection summary --limit 15 --json

# Update status with completion evidence or modify fields
yl mark task_02 in_progress --response "Starting implementation" --json
yl mark task_02 done --commit a1b2c3d --response "Implemented and unit-tested" --json
yl update task_02 --tags cli,p0,verified --blocked-by task_01 --json

# Soft-archive via a new immutable revision (never deletes history)
yl archive task_02 -m "Superseded by task_09" --json
```

## Immutable Revisioned Artifacts & Docs

Every mutation appends a new immutable revision to the same Record ID (`artifact_...`, `doc_...`, `task_...`). Use **compare-and-swap (`--rev N`)** on edits and patches so concurrent updates fail closed with `REVISION_CONFLICT`.

```bash
# Capture an artifact (profiles: report | receipt | stdout | model-output)
yl artifact create --title "Benchmark report" --profile report \
  --media-type text/markdown --file report.md \
  --provenance actor=agent --provenance task=task_02 --json

# Retrieve latest or revision-pinned record/content (<id>@<rev>)
yl get artifact_01 --json
yl get artifact_01@2 --content                       # Raw verified bytes to stdout (cap 16 MiB)
yl get artifact_01 --rev 1 --out /tmp/report-v1.md --json

# Targeted exact-match patch (requires unique match unless --all is set)
yl patch artifact_01 --old "status: draft" --new "status: final" --rev 1 -m "Finalize" --json

# Full-body revision with CAS guard
yl edit artifact_01 --file report-v2.md --rev 2 -m "Add latency percentiles" --json

# Inspect revision history, diff any two revisions, or O(1) zero-copy rollback
yl history artifact_01 --json
yl diff artifact_01 1 3
yl rollback artifact_01 --to 1 --rev 3 -m "Revert regression" --json
```

## Wiki Documents

Wiki records are immutable Markdown docs (`--kind doc --profile wiki`). Resolve the project wiki path or manage records directly:

```bash
yy wiki --path                                        # Print project wiki directory
yl wiki search --query "architecture" --json
yl wiki create --title "Release checklist" --file checklist.md --json
yl wiki edit doc_01 --file checklist-v2.md --rev 1 -m "Update steps" --json
yl wiki patch doc_01 --old "v0.3" --new "v0.4" --rev 2 --json
```

## Provenance Keys & Secret-Scan Guard

Attach structured provenance with repeatable `--provenance KEY=VAL`. **Only these 8 keys are allowed:**

`actor`, `agent`, `model`, `session`, `run`, `invocation`, `task`, `workflow`

Every UTF-8 write is automatically scanned by the deterministic secret guard. Writes containing PEM private keys, AWS/GitHub/provider API keys, JWTs, `Authorization` headers, embedded URL credentials, or inline credential assignments are **rejected before storage** (without echoing secret values). Never attempt to bypass secret checks.

## Orphan-Ref Git Sync & Integrity

Every mutating Ledger command **automatically** spawns a non-blocking background snapshot to the isolated orphan Git ref (`refs/yylo/ledger`) without touching working branches (opt out with `YYLO_LEDGER_GIT_AUTO=0`). Manual/remote sync commands:

```bash
yl git-sync --status --json
yl git-sync --commit -m "checkpoint sprint-4" --json
yl git-sync --log --limit 10 --json
yl git-sync --fetch origin --json
yl git-sync --push origin --json      # Requires explicit human authority
```

Verify record JSONLs, SHA-256 object blobs, WAL, and SQLite index parity anytime with:

```bash
yl doctor --json
```
