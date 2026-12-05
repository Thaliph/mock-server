# Persistent Session Handovers

This directory holds durable, per-task handover files so **Claude Code** and **Google Antigravity**
(Gemini and Claude models) can resume or alternate work without access to each other's
conversation history.

## Collision-Free Naming Rule

**One file per active task and branch:**

```text
docs/agents/handovers/<task-id>--<branch-slug>.md
```

- `<task-id>`: GitHub issue number (e.g. `635`, `607`) or short lowercase task slug (e.g.
  `onboarding`).
- `<branch-slug>`: Git branch name with `/` replaced by `-` (e.g. `ha-635-resilient-injection`,
  `msx-607-strict`).
- Never maintain a single shared `HANDOVER.md` file: concurrent sessions would overwrite each
  other.

## Lifecycle States

| Status | Meaning |
|---|---|
| `in-progress` | Actively owned by one session (named in `Active owner`). Do not edit this branch concurrently. |
| `ready-for-handover` | Cleanly checkpointed (pause or quota exhaustion). Ready for the next Claude or Antigravity session to claim. |
| `blocked` | Waiting on a maintainer decision, external cooldown, or upstream PR. |
| `closed` | Merged to `main` or abandoned; safe to delete in cleanup. |

## Rules

1. Copy [`TEMPLATE.md`](TEMPLATE.md) when starting a new multi-step task or pausing an existing
   one.
2. Fill every section truthfully using observed Git/test state — never assumed results.
3. Never write secrets, tokens, or raw credentialed URLs into a handover file.
4. Keep handovers concise and actionable (aim for <=120 lines); link to PR/issue URLs and commit
   SHAs instead of pasting long logs.
5. Delete or mark `closed` once the task's PR merges into `main` so stale handovers do not
   accumulate.
