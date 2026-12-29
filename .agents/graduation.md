# Skill supervision ledger

Use [agent-retrospective](../.claude/skills/agent-retrospective/SKILL.md) to update this ledger in a reviewed PR.
There are no measured clean runs yet. Every unlisted combination defaults to `supervised`.

| Skill revision | Tier / domain | Risk | Mode | Consecutive clean runs | Threshold | Evidence | Review / reset |
|---|---|---|---|---|---|---|---|
| Initial proposal; SHA assigned on adoption | tiny-local / docs | low | supervised | 0 | 20 | No completed pilot | Pending adoption |
| Initial proposal; SHA assigned on adoption | mid-local / pure core | medium | supervised | 0 | 50 | No completed pilot | Pending adoption |
| Initial proposal; SHA assigned on adoption | frontier / security or concurrency | high | supervised | 0 | Not eligible | No completed pilot | Supervision retained |

Each evidence entry must link the run report, exact head, CI and independent review. A skill edit resets the affected
revision's streak. A failed run or later escaped regression resets its affected streak and records why.
Graduation never changes merge authority. A maintainer-approved adoption records its commit SHA and revert condition
in [improvements.md](../docs/agents/improvements.md).
