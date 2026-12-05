---
name: worktree-isolation
description: >-
  Create, inspect, integrate, and clean up isolated Git worktrees for concurrent Claude Code and
  Google Antigravity sessions on mimic. Use before starting parallel code changes or reviewing a PR
  branch locally.
---

# Git Worktree Isolation

## Purpose

Guarantee that concurrent sessions and sub-agents (Claude Code, Google Antigravity, or both in
parallel) never edit the same files, share a working directory, or switch another agent's branch.

## Activation Conditions

- Starting a new feature branch or parallel implementation step.
- Launching a writer sub-agent (`rust-dev`, `ops`, `architect`) alongside other active work.
- Checking out a PR branch locally to run tests or mutation checks (`reviewer`, `ci-triage`,
  `security-auditor`).
- Auditing or cleaning up stale worktrees after PRs merge.

## Required Context

- Target issue/PR number and branch name.
- Current worktree layout (`git worktree list`).
- Base ref (`origin/main` after `git fetch origin`).

## Procedure

1. **Inspect before touching Git state**:
   ```bash
   git worktree list
   git status -sb
   ```
   Never run `git checkout`, `git switch`, `git reset`, or `gh pr checkout` in the root repository
   or in another agent's worktree.
2. **Create an isolated worktree per writer or verification task**:
   - Feature worktree (new branch from `origin/main`):
     ```bash
     git fetch -q origin
     git worktree add -b <prefix>/<issue>-<slug> .claude/worktrees/<issue> origin/main
     ```
   - Existing remote feature branch:
     ```bash
     git fetch -q origin
     git worktree add .claude/worktrees/<issue> <branch>
     ```
   - Ephemeral read/test/review/triage worktree (detached HEAD, never pushed):
     ```bash
     git fetch -q origin
     git worktree add --detach .claude/worktrees/review-<pr> origin/<branch>
     ```
   - In Antigravity `invoke_subagent` / `swarm`, prefer passing `Workspace: "share"` (or `"branch"`)
     for concurrent writers, or assign an explicit worktree path in the brief and enforce one
     writer per worktree.
3. **Record ownership**:
   - Name the exact worktree path and branch in the agent brief (`policy.md`) and in the task's
     handover file (`docs/agents/handovers/`).
   - **One writer per branch and per worktree at a time.** If two tasks touch overlapping files,
     execute them sequentially.
4. **Integrate and clean up**:
   - Always push or merge completed work BEFORE removing a worktree (removing a worktree or killing
     an Antigravity `share`/`branch` sub-agent deletes uncommitted edits in that workspace).
   - Remove ephemeral worktrees immediately after review/triage:
     ```bash
     git worktree remove --force .claude/worktrees/review-<pr>
     ```
   - After a feature PR merges to `main`, verify no unpushed commits remain (`git -C <wt> status`
     and `git -C <wt> log @{u}..HEAD`), then remove the worktree and prune stale refs
     (`git worktree prune`).

## Expected Outputs

- Clean, isolated worktree with a single owner, zero cross-session branch collisions, and no
  orphaned ephemeral worktrees after review/triage.

## Verification Steps

- `git worktree list` shows distinct directories and branches for all active writers.
- `git -C <worktree> status -sb` confirms expected branch and clean state before handoff.
- No active worktree contains uncommitted work belonging to another task before removal.

## Known Limitations

- `.claude/worktrees/` is ignored by `.gitignore` and `.git/info/exclude`; both Claude and
  Antigravity can reuse `.claude/worktrees/` as the shared worktree root so all local worktrees
  stay visible in one place.
- Docker builds (`docker build`) and kind clusters (`scripts/e2e*.sh`, `scripts/bench.sh`) are
  machine-global resources even across isolated Git worktrees: run them serially from the main
  coordinating session only.

## Recommended Model Tier

- **Antigravity**: `flash` (`gemini-4-hydrogen-low` or `medium`)
- **Claude Code**: `haiku` (`low`)
