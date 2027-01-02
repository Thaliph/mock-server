# Model Allocation and Selection Strategy

This document is the authoritative model allocation matrix for **Google Antigravity**, **Claude Code** and
**Codex** on `mimic`. Its objective is the best engineering quality-to-cost ratio per
responsibility: reserve frontier reasoning models for architecture, hard debugging, and high-risk
security/structural review while keeping routine implementation, tests, docs, exploration, and
triage on fast, lower-cost tiers.

---

## 1. Verified Runtime Capabilities (Antigravity CLI `1.5.25`)

Verified via `agy models`, `agy usage`, and official Antigravity documentation on 2026-12-05:

### Available Session & Swarm Model Identifiers (`agy models`)

| Family | Exact CLI / Swarm Identifiers | Typical Use |
|---|---|---|
| **Orchestrator** (planner + executor) | `gemini-pro-orchestrator-neon` (`Orchestrator (Neon)`), `gemini-pro-orchestrator` (`Orchestrator (Carbon)`), `gemini-pro-orchestrator-argon` (`Orchestrator (Argon)`) | Default main session: strong planner + fast executor |
| **Gemini 4 Neon** (Pro tier) | `gemini-4-neon-low`, `gemini-4-neon-medium`, `gemini-4-neon-high`, `gemini-4-neon-xhigh` | Architecture, complex Rust/networking, performance, high-risk reviews |
| **Gemini 4 Carbon** (Pro tier fallback) | `gemini-4-carbon-low`, `gemini-4-carbon-medium`, `gemini-4-carbon-high` | Fallback Pro-tier Gemini model |
| **Gemini 4 Hydrogen** (Flash tier) | `gemini-4-hydrogen-low`, `gemini-4-hydrogen-medium`, `gemini-4-hydrogen-high`, `gemini-4-hydrogen-xhigh` | Routine implementation, tests, docs, exploration, CI triage, routine reviews, retrospectives |
| **Claude Opus 5.6** (Pro tier, via Antigravity or Claude Code) | `claude-opus-5-6-low`, `claude-opus-5-6-medium`, `claude-opus-5-6-high` | Hard distributed-systems debugging, cross-provider security audits, high-risk planning |
| **Claude Sonnet 5.6** (Standard tier) | `claude-sonnet-5-6-low`, `claude-sonnet-5-6-medium`, `claude-sonnet-5-6-high` | Executor fallback, cross-provider Rust/ops implementation |

### Exact Limitation in Custom Sub-Agent Frontmatter

- **Custom sub-agent `.agents/agents/<name>/agent.md` YAML frontmatter**: The `model` field accepts **tiers
  only** (`pro`, `flash`, `inherit`). Exact model IDs (such as `gemini-4-neon-high` or
  `claude-opus-5-6-high`) are **not** supported in YAML frontmatter. Keep `.agents/agents/<name>/agent.md`
  `pro`/`flash` tiers intact as the supported sub-agent schema.
- **`invoke_subagent` runtime tier mapping (verified in `agy 1.5.25` transcripts)**:
  - `pro` maps to `gemini-4-hydrogen-tiered-xhigh` and `flash` maps to `gemini-4-hydrogen-tiered-high`.
  - Frontmatter `model:` takes precedence over `invoke_subagent(Model=...)` (including `pro`, `flash`,
    `flash_lite`, `inherit`).
  - Therefore, when exact frontier models (`gemini-4-neon-high`, `claude-opus-5-6-high`,
    `gemini-4-neon-medium`) are required per role, use `/swarm` with explicit `model` pinning per
    worker, `Orchestrator (Neon)` for the main session, or standalone
    `agy --agent <name> --model <exact-id>`.
- **Session level (`agy --model` / `/model`) and Swarm (`swarm` tool `model` argument)**: Accept
  **exact model identifiers or display names** from `agy models`.
- **Quota pools (`agy usage`)**: Gemini models share one 5-hour/weekly quota pool; Claude and GPT
  models in Antigravity share a separate 5-hour/weekly quota pool; standalone Claude Code has its
  own separate Anthropic subscription quota.

---

## 2. Authoritative Model Allocation Matrix

### Codex

Use these roles when the maintainer requests sub-agents. The coordinator can do small tasks directly.
Check the models available in the session before delegation. The table gives examples from the Codex model list.
These names apply only to Codex. Record the model actually selected in the report.

| Role | Model and effort | Work and evidence |
|---|---|---|
| Product owner, documentation | `gpt-6-luna`, medium | Check scope, dependencies, examples, acceptance criteria and user impact before work. Return product decisions to the maintainer. |
| Explorer, test author, CI triage, code critic | `gpt-6-luna`, medium | Find the relevant contract, reproduce a failure, test a negative case or identify duplicated logic. |
| Implementation | `gpt-6.2-sol`, medium | Write the failing test, implement the change and document it in the assigned worktree. |
| Architect, security auditor | `gpt-6.2-sol`, high | Check interfaces, failure modes, permissions, sensitive output and controls. Escalate unresolved risks to a frontier model. |
| Independent reviewer | `gpt-6.2-sol`, high | Inspect the PR head, repeat relevant checks and post the verdict for that revision. Use a frontier reviewer for high-risk changes. |

Give each worker the [common brief](sub-agent-brief.md) and the [policy](../../.claude/skills/deliver-feature/references/policy.md).
Include the branch, allowed files, checks and stop conditions. Use a fresh reviewer who did not write the change.
Check the scope, acceptance criteria and verification plan in the issue. Apply the pilot definitions of ready and done
only to [enrolled IMP-016 tasks](../../.agents/workflow.md#applicability-and-pilot-enrollment).
A role assessment cannot replace maintainer approval. Only the coordinator runs the shared cluster suites and
[merge gate](../../.claude/skills/deliver-feature/ship.sh). If a check fails, keep the PR open and record the blocker.
Use the [handover](handovers/README.md) to transfer ownership.

### A. Persistent Custom Sub-Agents (`.agents/agents/` and `.claude/agents/`)

No persistent sub-agent uses `model: inherit`.

| Agent | Antigravity Frontmatter Tier | Preferred Antigravity Model (Session / Swarm) | Claude Code Model (Effort) | Escalation / Fallback | Primary Responsibility |
|---|---|---|---|---|---|
| `architect` | `pro` | `gemini-4-neon-high` | `opus` (`high`) | `claude-opus-5-6-high` / `gemini-4-carbon-high` | `docs/SPEC.md §12` criteria, 1-screen design, threat model, risk triggers, PR steps |
| `spec-writer` | `pro` | `gemini-4-neon-high` | `opus` (`high`) | `claude-opus-5-6-high` / `gemini-4-carbon-high` | Detailed step specs for large/risky steps (>~300 LOC, concurrency, untrusted parsers) |
| `rust-dev` | `flash` | `gemini-4-hydrogen-high` (or `medium` for routine) | `sonnet` (`high`) | Escalate to `pro` (`gemini-4-neon-high` / `claude-opus-5-6-medium` / Claude `opus`) for concurrent data-plane, untrusted parsers, or >=2 test failures | Test-first Rust implementation (red -> green), workspace checks, push |
| `ops` | `flash` | `gemini-4-hydrogen-medium` | `sonnet` (`medium`) | Escalate to `pro` (`gemini-4-neon-medium` / `claude-sonnet-5-6-medium`) on complex HA/RBAC/K8s bugs | CI workflows, Dockerfile, Helm chart, kind scripts, Dependabot, docs/changelogs |
| `code-critic` | `pro` | `gemini-4-neon-medium` | `opus` (`high`) | `claude-opus-5-6-medium` | Structural PR challenge (duplication, layering, coherence, complexity, tests) |
| `reviewer` | `flash` (override to `pro` on high-risk PRs) | `gemini-4-hydrogen-high` (routine) / `gemini-4-neon-medium` (high-risk) | `opus` (`high`) / `sonnet` (routine) | Escalate to `pro` (`gemini-4-neon-high` or `claude-opus-5-6-high`) on security, concurrency, or spec ambiguity | Independent PR review + delta re-reviews (`APPROVE` / `REQUEST_CHANGES`) |
| `ci-triage` | `flash` (invoke `flash_lite` for simple log extraction) | `gemini-4-hydrogen-low` | `haiku` (`low`) | Escalate to `gemini-4-hydrogen-high` or `pro` for deep distributed/race flakes | CI failure classification (`diff`/`flake`/`infra`), 2-CPU flake repro, `#515` updates |
| `security-auditor` | `pro` | `gemini-4-neon-high` or `claude-opus-5-6-high` | `opus` (`high`) | Cross-provider audit preferred (Gemini audits Claude code; Claude audits Gemini code) | Milestone and high-risk PR security audits against STRIDE threat model |
| `repo-explorer` | `flash` | `gemini-4-hydrogen-medium` | `haiku` (`low`) | Escalate architectural ambiguity to `architect` (`pro`) | Read-only codebase mapping, caller lookup, fresh Graphify queries |
| `retrospective` | `flash` | `gemini-4-hydrogen-medium` | `haiku` (`low`) | Escalate systemic policy changes to human maintainer | Post-task evidence-based retrospective, observation logging, model-fit audit |
| `agent-maintainer` | `flash` | `gemini-4-hydrogen-medium` (or `claude-sonnet-5-6-medium`) | `sonnet` (`medium`) | Escalate to `pro` (`gemini-4-neon-medium` / `opus`) on safety hooks, permissions, or core policy governance | Implements validated improvements: agent definitions, shared skills, agent docs, and agent tooling; proposes high-impact changes only |

### B. Task-Category Guidance (For Direct Sessions, Orchestrator, and Swarm Workers)

| Task Responsibility | Tier | Preferred Model | Fallback |
|---|---|---|---|
| Main coordinator / planner | Orchestrator / Pro | `Orchestrator (Neon)` (`gemini-pro-orchestrator-neon`) | `Orchestrator (Carbon)` / `gemini-4-neon-medium` |
| Architecture & system design | Pro | `gemini-4-neon-high` | `claude-opus-5-6-high` |
| Complex Rust / networking / HTTP2 / gRPC / TLS investigation | Pro | `gemini-4-neon-high` | `claude-opus-5-6-high` |
| Complex distributed-systems debugging | Pro | `gemini-4-neon-high` or `claude-opus-5-6-high` | `gemini-4-neon-xhigh` |
| Routine Rust implementation | Flash | `gemini-4-hydrogen-medium` or `high` | `claude-sonnet-5-6-medium` |
| Test generation & fixtures | Flash | `gemini-4-hydrogen-medium` | `claude-sonnet-5-6-low` |
| Build & CI investigation | Flash / Flash Lite | `gemini-4-hydrogen-low` | `gemini-4-hydrogen-medium` |
| Documentation & changelog | Flash | `gemini-4-hydrogen-medium` | `claude-sonnet-5-6-low` |
| Repository exploration & Graphify analysis | Flash | `gemini-4-hydrogen-medium` | `gemini-4-hydrogen-low` |
| Security & architecture review | Pro | `gemini-4-neon-high` or `claude-opus-5-6-high` | Cross-provider `pro` |
| Routine code review | Flash | `gemini-4-hydrogen-high` | `gemini-4-neon-medium` |
| Performance & benchmark analysis | Pro | `gemini-4-neon-medium` or `high` | `gemini-4-carbon-high` |
| Simple refactoring | Flash | `gemini-4-hydrogen-medium` | `claude-sonnet-5-6-low` |
| Retrospective & process analysis | Flash | `gemini-4-hydrogen-medium` | `gemini-4-hydrogen-low` |

---

## 3. Orchestrator Strategy (Antigravity)

Use Antigravity **Orchestrator** as the default mode for interactive feature development so
planning and execution are cleanly separated without spending frontier quota on every file edit or
test run:

- **Default**: `Orchestrator (Neon)` (`agy --model "Orchestrator (Neon)"` or `/model` ->
  Orchestrator -> Planner: `Gemini 4 Neon` Medium/High, Executor: `Gemini 4 Hydrogen` Medium).
- **Hard architectural or distributed debugging**: Override the Orchestrator planner to
  `Claude Opus 5.6` (where available on your plan) or run standalone `gemini-4-neon-high` /
  `claude-opus-5-6-high` ONLY when every intermediate step requires deep reasoning.
- **Pure mechanical work** (docs, changelog, straightforward refactors, simple unit tests): Run
  directly on `gemini-4-hydrogen-medium` without Orchestrator overhead.

---

## 4. Swarm Model Pinning Rules

When the user explicitly invokes `/swarm`:

1. **Never omit `model` on `swarm(action="add")`** when the coordinator runs on a Pro/Opus model;
   omitting `model` silently copies the coordinator's frontier model to every worker.
2. Assign worker models deliberately:
   - Routine implementation, test, docs, and exploration workers: `gemini-4-hydrogen-medium` or
     `gemini-4-hydrogen-high`.
   - `@verifier` on routine diffs: `gemini-4-hydrogen-high` (or `claude-sonnet-5-6-medium` for
     cross-model diversity).
   - `@verifier` on security/concurrency/architecture diffs: `gemini-4-neon-medium` or
     `claude-opus-5-6-medium`.
   - `@monitor`: `gemini-4-hydrogen-low`.
3. Do not spawn multiple frontier-model workers simply to increase parallelism. Keep at most three
   concurrent implementation writers unless files are strictly disjoint and justified.
4. **Keep Gemini primary; use Claude strictly as a 0% fallback**: Keep Swarm workers on Gemini
   (`gemini-4-neon-*` / `gemini-4-hydrogen-*`) by default. Only switch an individual blocked
   worker in place (`swarm(action="model", ...)`) to Claude (`claude-opus-5-6-*` /
   `claude-sonnet-5-6-*`) as a last-resort fallback when Gemini hits 0% / quota exhaustion
   (Antigravity's third-party Claude quota is very small), and switch back to Gemini once its pool
   resets. Note that GPT models are not offered by `swarm{action:"models"}` in `agy 1.5.25`.

---

## 5. Escalation and De-Escalation Policy

### Mandatory Escalation Triggers (`flash` -> `pro`, or `sonnet`/`haiku` -> `opus`)

1. **Architectural or spec ambiguity**: `repo-explorer`, `rust-dev`, or `ops` encounters an
   unsettled design choice or spec contradiction -> escalate to `architect` (`pro`).
2. **Repeated verification failures**: `rust-dev` fails the same test or compiler/borrow-checker
   invariant **twice** without clear root cause -> escalate to `pro` (`gemini-4-neon-high` or
   `claude-opus-5-6-medium`).
3. **High-risk code paths**: Concurrent data-plane changes (`mimic-sidecar`), untrusted-byte
   parsers (`http1`, `h2`, `grpc`, `tls`), redaction, RBAC, or SSRF-sensitive routing -> invoke
   `rust-dev` and `reviewer` with `Model: "pro"` (or Claude `opus`) up front and invoke
   `security-auditor`.
4. **Reviewer doubt**: A `flash` reviewer finds concurrency, security, or spec ambiguity -> stop
   before `APPROVE` and escalate to `pro` or `security-auditor`.
5. **Quota exhaustion**: When a provider's 5-hour or weekly quota is near exhaustion (`agy usage`
   or Claude limit warning), finish or checkpoint the current atomic step, write a handover under
   `docs/agents/handovers/`, and switch providers/pools cleanly.

### Context Handoff on Escalation

When escalating, ALWAYS pass the stronger model:
- original objective and criterion IDs,
- files and commits already attempted,
- exact failing commands and verbatim error logs,
- hypotheses already ruled out.

Never make the escalated model rediscover the problem from scratch.

### De-Escalation Rule

Once the `pro` model settles the architecture, fixes the tricky concurrency/parser bug, or writes
the step spec, hand remaining mechanical work (tests, docs, formatting, CI checks, handovers,
retrospectives) back to `flash` / `sonnet` / `haiku`.

---

## 6. Model Usage Visibility Contract

Every substantial agent task and sub-agent report MUST include a short metadata block:

```text
Agent: <agent-name>
Provider: <antigravity | claude-code | codex>
Model / Tier: <exact model if observable, plus tier e.g. pro / flash / opus / sonnet / haiku>
Selection reason: <why this tier fits the task>
Escalation: <none | escalated from X to Y because ...>
Quota status: <ok | approaching limit | hit limit — handed over to ...>
```

Review this matrix periodically using logged retrospective observations
(`docs/agents/observations/`), adjusting assignments based on measured outcomes rather than
prestige or assumptions.
