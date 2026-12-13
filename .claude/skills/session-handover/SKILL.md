---
name: session-handover
description: >-
  Create, update, resume from, or close a durable per-task handover record under
  docs/agents/handovers/. Use before pausing work, when approaching a Claude or Gemini quota limit,
  when handing off between Claude Code and Google Antigravity, or when resuming an interrupted task.
---

# Session Handover

## Purpose

Keep task state durable in the repository so a new Claude Code or Google Antigravity session can
resume work without access to the prior provider's conversation history and without overwriting
concurrent sessions' handovers.

## Activation Conditions

- Starting or resuming work on an existing issue, branch, or worktree.
- Pausing a task before completion.
- Approaching or hitting a Claude or Gemini usage/quota limit (check `agy usage` in Antigravity).
- Transferring ownership between Claude Code and Google Antigravity (or between sub-agents).
- Finishing and merging a task (mark handover `closed` or remove once merged).

## Required Context

- Active issue/task ID (e.g., `635`, `607`, or slug).
- Current branch, worktree path, and `HEAD` commit SHA (`git status -sb`, `git rev-parse HEAD`).
- Actual commands and test results observed in the current session.
- Active provider (`claude-code` or `antigravity`), model/tier, and quota state.

## Procedure

1. **Choose a collision-free filename**:
   `docs/agents/handovers/<task-id>--<branch-slug>.md`
   (replace `/` in the branch name with `-`, e.g., `635--ha-635-resilient-injection.md`).
   Never write to a single shared `HANDOVER.md` file.
2. **When resuming**:
   - Read the task's handover file, `git status -sb`, `git log -n 5 --oneline`, and recent comments
     on the GitHub issue (`gh issue view <n> --comments`).
   - Verify that `Last known Git commit` matches the branch tip before editing; if newer commits
     exist, inspect `git log <handover-sha>..HEAD` first.
   - Update `Active owner / session` and `Status: in-progress` in the handover file.
3. **When pausing or handing off**:
   - Copy [`docs/agents/handovers/TEMPLATE.md`](../../../docs/agents/handovers/TEMPLATE.md) if the
     file does not exist yet.
   - Fill every required field truthfully (objective, completed items, remaining items, files
     changed, exact tests executed and results, known failures, architectural decisions, open
     questions, next recommended actions, provider/model used, quota or environment limitations).
   - Check `git status` and list any uncommitted files explicitly; never leave mystery untracked
     artifacts unexplained.
   - If the task is tracked on GitHub, optionally mirror a 5-line summary comment on the issue
     pointing to the branch/commit and handover file.
4. **When closing**:
   - After the PR merges to `main`, either delete the handover file in a cleanup step or set
     `Status: closed` with the merge commit SHA so active handovers stay uncluttered.

## Expected Outputs

- A complete, factual handover file at `docs/agents/handovers/<task-id>--<branch-slug>.md`
  conforming to `docs/agents/handovers/TEMPLATE.md`.

## Verification Steps

- Confirm every field in `TEMPLATE.md` is populated (use `none` explicitly rather than leaving
  placeholders).
- Verify `Last known Git commit` matches `git rev-parse --short HEAD` in the named worktree.
- Verify no secrets, tokens, or raw credentialed URLs appear in the handover text.

## Known Limitations

- Handovers stored on a feature branch are only visible on that branch/worktree until committed
  and pushed (or mirrored on the GitHub issue). Always push commits before a cross-machine handoff.
- Does not replace GitHub PR reviews or `docs/SPEC.md`.

## Recommended Model Tier

- **Antigravity**: `flash` (`gemini-4-hydrogen-medium`)
- **Claude Code**: `haiku` (`low`)
