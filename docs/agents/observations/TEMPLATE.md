# Retrospective Observation: <YYYY-MM-DD> — <task-id>

- **Date**: `<YYYY-MM-DD>`
- **Task / Issue / PR**: `#<number>` (or `<slug>`)
- **Branch / Commit range**: `<branch>` (`<from>..<to>`)
- **Handover file**: `docs/agents/handovers/<file>.md` (or `none`)
- **Retrospective author**: `<agent> / <provider> / <model or tier>`

## 14-Point Execution Review

1. **Original objective**:
2. **Completed?**: `yes` | `partial` | `no` — <brief evidence>
3. **Duration**: `<approx duration or not observable>`
4. **Agents, providers, and models involved**:
   - `<agent>` — `<provider>` — `<model/tier>` — `<reason>` — `<escalation: none|...>` — `<quota: ok|hit>`
5. **Useful tools and skills**:
6. **Incorrect assumptions**:
7. **Failures occurred** (classify each using the 6-way taxonomy):
   - `[<category>]` <exact failure and evidence>
     _(categories: `temporary-failure`, `model-specific-mistake`, `tooling-issue`, `architectural-problem`, `recurring-process-weakness`, `inappropriate-model-assignment`)_
8. **Unnecessary retries?**: `no` | `yes (<what and why>)`
9. **Context loss or poor handover?**: `no` | `yes (<what was missing>)`
10. **Test sufficiency**: <commands run, actual results, mutation strength, gaps>
11. **Was the assigned model appropriate?**: `yes` | `no (<details>)`
12. **Would a cheaper model have been sufficient?**: `no` | `yes (<which step/agent>)`
13. **Did escalation to a stronger model improve the outcome?**: `n/a` | `yes` | `no` — <details>
14. **Actionable improvement idea for next execution**: <concrete suggestion or `none`>

## Agent Confidence Signals

| Agent | Task | Confidence | Gap | Proposed Improvement |
|---|---|---|---|---|
| `<agent>` | `<task>` | `<high\|medium\|low (NN%)>` | `<evidence>` | `<change or none>` |

## Proposed Follow-Up (If Warranted by Evidence)

- `none` (single-run observation only) OR reference to `IMP-<NNN>` added as `proposed` in
  `docs/agents/improvements.md`.
