# Handover: <task-id> — <short title>

- **Project**: `mimic` (`Thaliph/mock-server`)
- **Task / Issue ID**: `#<number>` (or `<slug>`)
- **Status**: `in-progress` | `ready-for-handover` | `blocked` | `closed`
- **Active owner / last session**: `<provider> (<model / tier>)` — `<YYYY-MM-DD HH:MM TZ>`
- **Current branch**: `<branch-name>`
- **Worktree path**: `<absolute or repo-relative worktree path>`
- **Last known Git commit**: `<short-sha>` (`<commit subject>`)
- **Working tree state**: `clean` | `dirty (<list exact modified/untracked files>)`

## Current Task Objective

<One to three sentences stating the exact goal and spec criterion IDs in scope.>

## Completed

- <Concrete completed item with commit SHA or evidence>

## Remaining

- <Ordered list of remaining steps / acceptance criteria>

## Files Changed

- `<path>` — <brief purpose>

## Tests Executed and Actual Results

| Command | Result (`passed` / `failed` / `not run` / `not applicable`) | Notes / Exact Output Summary |
|---|---|---|
| `cargo fmt --all --check` | | |
| `cargo clippy --workspace --all-targets -- -D warnings` | | |
| `cargo test --workspace` | | |
| `scripts/check-test-messages.sh origin/main` | | |
| `helm lint --strict deploy/helm/mimic` | | |
| `CLUSTER=mimic-e2e2 scripts/e2e.sh` | | |

## Known Failures

- `none` (or exact failing test/command, file:line, verbatim error line, and ruled-out hypotheses)

## Architectural Decisions Made

- <Decision + rationale + link to issue comment or SPEC section>

## Open Questions

- `none` (or concrete questions needing `architect` or maintainer input)

## Next Recommended Actions

1. <First concrete step for the resuming session>
2. <Second concrete step>

## Provider, Model, and Quota Context

- **Provider used**: `antigravity` | `claude-code` | `codex`
- **Model(s) / tier(s) used**: <e.g. `Orchestrator (Neon)` + `rust-dev (flash)`>
- **Escalations occurred**: `none` | `<from -> to and why>`
- **Quota / interruption limitations**: `none` | `<exact quota pool/limit hit or environment limitation>`
