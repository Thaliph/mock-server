# Retrospective Observation: 2026-12-24 — first release candidate (#874)

- **Date**: 2026-12-24
- **Task / Issue / PR**: #874, #585, #586, #883, #888, #898, #901, #903
- **Retrospective author**: main session / claude-code / Opus 5.6

## What worked
- A new agent with only the link of the repository followed the pages in about 8 minutes, and found ten points that no reviewer saw (#904).
- The audit of the whole milestone found a defect that each review of a single pull request had missed: with a late Valkey, all
  calls of a service in `mock` were real (#896). Before the fix 15 of 15 calls, after it 0 of 15.
- Reviewers who ran the example gave the findings that mattered. Reviewers who only read the diff gave text corrections.

## What cost time
- `[recurring-process-weakness]` The dry run of the release started before the CI of `main` was green on the commit. The gate refused it.
- `[recurring-process-weakness]` The criterion `DCP-21`, then `DCP-22`, was taken by two branches at the same time.
- `[tooling-issue]` A full `cargo test` of one agent used 50 GB of disk and disturbed a benchmark rehearsal. CI ran the same tests.
- `[tooling-issue]` `vm-boot` failed on a text-only pull request with `jq: parse error`: the test reads a file that is not complete.
- `[recurring-process-weakness]` One session of almost two months had a very large context. Each usage limit stopped all its agents
  at once, and much of what it knew was not in the repository.

## Improvements made here
- `AGENTS.md` is the entry point ("Start Here"), with `project-state.md`, `lessons.md` and `sub-agent-brief.md`.
- One short session for each task.

## Proposed
- Reserve criterion IDs in the brief of each parallel branch.
- `release-gates.sh` can wait for a `ci-ok` that still runs, in place of a refusal.
