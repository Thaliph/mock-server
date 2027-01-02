# Antigravity & Multi-Provider Operating Procedure

A practical day-to-day runbook for operating Google Antigravity, Claude Code and Codex on `mimic` without
rereading all project documentation.

---

Only enrolled IMP-016 pilot tasks use the [proposed issue workflow](../../.agents/workflow.md#applicability-and-pilot-enrollment)
until IMP-016 is `adopted`. All other tasks retain the procedure below. Verification and merge gates still apply.

## 1. Start a New Project Session

1. Check workspace state and quota before launching work:
   - `git status -sb`, `git worktree list`, `git fetch -q origin`
   - In Antigravity: `agy usage` (or `/usage` in CLI) to check Gemini and Claude quota pools.
   - Check `docs/agents/handovers/` for any active handovers and `gh issue view 584 --comments`
     (or latest `status` issue) for current priorities.
2. In Codex, check [issue ownership](project-state.md#3-decisions-of-the-maintainer) and choose
   [worker models](model-allocation.md#codex) for the roles you need.
   In Antigravity, launch the recommended default Orchestrator model:
   ```bash
   agy --model "Orchestrator (Neon)"
   ```
   (Or run `agy` and select `Orchestrator` with `/model`: Planner = Gemini 4 Neon Medium/High,
   Executor = Gemini 4 Hydrogen Medium.)
3. Confirm the task serves `docs/PRODUCT.md`, has a GitHub issue, and follows `docs/SPEC.md` first.
4. Create an isolated worktree from `origin/main` (see `worktree-isolation` skill) before editing
   application code.

## 2. Resume an Interrupted Task

1. Read the task handover under `docs/agents/handovers/<task-id>--<branch-slug>.md` (and latest
   comments on the GitHub issue if no handover file exists yet, as on paused branches `#635` and
   `#607`).
2. Verify the worktree state:
   ```bash
   git -C <worktree> status -sb
   git -C <worktree> log -n 5 --oneline
   ```
3. Confirm `Last known Git commit` matches `HEAD` (inspect any newer commits first).
4. Update `Active owner`, `Provider`, `Model`, and `Status: in-progress` in the handover file, then
   resume directly from `Next recommended actions`.

## 3. Transfer a Task from Claude Code to Google Antigravity (Gemini / Claude)

1. **In Claude Code (before stopping or hitting quota)**:
   - Finish or cleanly checkpoint the current step on the feature branch (commit + push if checks
     pass, or document exact uncommitted files).
   - Run the `session-handover` skill to write/update `docs/agents/handovers/<task-id>--<branch-slug>.md`
     with `Status: ready-for-handover` and exact test results.
   - Optionally post a 3–5 line handover summary on the GitHub issue.
2. **In Google Antigravity**:
   - Check `agy usage` and pick `Orchestrator (Neon)` (or `gemini-4-hydrogen-medium` for pure
     mechanical follow-ups).
   - Tell Antigravity: *"Resume task from `docs/agents/handovers/<file>.md` in worktree `<path>`."*
   - Antigravity reads `AGENTS.md` + `GEMINI.md` automatically, loads the handover, verifies Git
     state, and continues without repeating completed work.

## 4. Transfer a Task from Google Antigravity to Claude Code

1. **In Antigravity (before stopping or hitting quota)**:
   - Checkpoint the feature branch, record exact checks run (`passed`/`failed`/`not run`), and
     update `docs/agents/handovers/<task-id>--<branch-slug>.md` (`Status: ready-for-handover`).
   - Ensure no background tasks or stray kind clusters remain running (`manage_task(Action="list")`).
2. **In Claude Code**:
   - Start Claude Code in the repository or target worktree and instruct it to read `AGENTS.md`,
     `CLAUDE.md`, and `docs/agents/handovers/<file>.md`.
   - Claude Code resumes directly from `Next recommended actions` using `.claude/agents/`.

## 5. Launch Sub-Agents

- **In Antigravity**:
  - Custom sub-agents live in `.agents/agents/<name>/agent.md` (verify discovery via `agy agents`
    run from the repo root — running `agy agents` from a Git worktree returns empty — or `/agents`).
  - Invoke via `invoke_subagent` with `TypeName` (`architect`, `spec-writer`, `rust-dev`, `ops`,
    `code-critic`, `reviewer`, `ci-triage`, `security-auditor`, `repo-explorer`, `retrospective`),
    a clear `Role`, an explicit `Model` tier when overriding (`pro`, `flash`, `flash_lite`), and
    `Workspace: "share"` or an explicit worktree path in the brief for writers.
  - Keep briefs concise using the template in `.claude/skills/deliver-feature/references/policy.md`
    (never paste full conversation history).
- **In Claude Code**:
  - Invoke `.claude/agents/*.md` via the Agent tool using the same brief template and worktree path.

## 6. Choose Between Sequential and Parallel Execution

- **Parallel** (max 3 writers): Only when tasks edit strictly disjoint files on separate branches
  and separate worktrees, OR when pairing read-only agents (`repo-explorer`, `code-critic`,
  `reviewer`, `ci-triage`) with a single writer.
- **Sequential**: Whenever tasks touch shared files (`docs/SPEC.md`, shared `mimic-core` modules),
  depend on a prior design/step-spec gate, or run machine-global operations (`docker build`,
  `scripts/e2e*.sh`, `scripts/bench.sh`).

## 7. Select an Appropriate Model for Each Task

Follow [`docs/agents/model-allocation.md`](model-allocation.md):
- **Codex** uses the [Codex role table](model-allocation.md#codex).
- **Default Antigravity session**: `Orchestrator (Neon)` (Gemini 4 Neon plans, Gemini 4 Hydrogen executes).
- **Frontier (`pro` / `gemini-4-neon-high` / `claude-opus-5-6-high` / Claude `opus`)**:
  `architect`, `spec-writer`, `code-critic`, `security-auditor`, high-risk PR reviews, complex
  concurrency/networking/performance debugging.
- **Fast (`flash` / `gemini-4-hydrogen-medium|high` / Claude `sonnet`/`haiku`)**: `rust-dev`
  (routine), `ops`, routine `reviewer`, `ci-triage` (`flash_lite` for trivial log extraction),
  `repo-explorer`, `retrospective`, docs, tests, simple refactors.
- **Swarm (`/swarm`)**: Always pin worker models explicitly; never inherit a frontier model onto
  routine workers.

## 8. Escalate and De-Escalate Models

- **Escalate (`flash` -> `pro`)** when:
  - `rust-dev` touches concurrent data-plane or untrusted-byte parsers, OR fails verification twice.
  - `repo-explorer` or `ops` hits architectural/spec ambiguity -> escalate to `architect` (`pro`).
  - `reviewer` (`flash`) encounters security/concurrency/spec risk -> re-run on `pro` or invoke
    `security-auditor`.
  - Always pass prior attempts, exact commands, verbatim error logs, and ruled-out hypotheses.
- **De-escalate (`pro` -> `flash`)** as soon as the hard design/debugging step is resolved and
  remaining work is bounded implementation, tests, docs, or cleanup.

## 9. Isolate Concurrent Modifications

- Use the `worktree-isolation` skill: one branch and one worktree per writer.
- Never run `git checkout`/`git switch`/`git reset` inside the root checkout or another
  agent's worktree.
- Land (commit + push or merge) edits BEFORE removing a worktree or killing a `share`/`branch`
  sub-agent.

## 10. Use Project Skills

All shared skills live in `.claude/skills/` and are mounted in Antigravity via `.agents/skills.json`:
- `deliver-feature`: end-to-end feature delivery (`ship.sh`, `test-valkey.sh`, `policy.md`).
- `rust-proxy-dev`: Rust/HTTP2/gRPC/TLS/mesh conventions, Valkey setup, CI-learned test rules.
- `kind-e2e`: local kind cluster e2e tests (`CLUSTER=mimic-e2e2` mandatory).
- `bench`: fortio load benchmarks (`scripts/bench.sh`).
- `worktree-isolation`: safe worktree lifecycle.
- `session-handover`: durable cross-provider handovers.
- `retrospective`: evidence-based post-task feedback loop.
- `graphify-nav`: freshness-checked local Graphify graph queries.

## 11. Perform Independent Reviews

1. Run `code-critic` (`pro`) once per PR before `reviewer` (`<!-- mimic-critique -->`). Fix Must
   items first.
2. Run `reviewer` (`flash` for routine/docs/small PRs; `pro` for high-risk/spec/concurrency PRs;
   prefer cross-provider review when practical). It posts `<!-- mimic-review: APPROVE|REQUEST_CHANGES -->`.
3. For PRs hitting security triggers in `policy.md`, also run `security-auditor` (`pro`) before
   merge.
4. Any new commit or merge of `main` requires a delta re-review so `APPROVE` is newer than `HEAD`.
5. Merge ONLY through `bash .claude/skills/deliver-feature/ship.sh <pr>`.

## 12. Complete the Retrospective

After any substantial task, invoke `retrospective` (`flash` / `haiku`) using the `retrospective`
skill:
- Record raw observations in `docs/agents/observations/YYYY-MM-DD--<task-id>.md`.
- Classify failures into the 6-way taxonomy and evaluate model cost/quality fit.
- Append `proposed` improvements to `docs/agents/improvements.md` (do not silently modify safety
  rules, permissions, or model allocation policy without review).

## 13. Update the Handover

- On pause or quota exhaustion: update `docs/agents/handovers/<task-id>--<branch-slug>.md` with
  `Status: ready-for-handover` and exact verification evidence.
- On merge to `main`: delete the completed handover file so stale handovers do not accumulate
  (matching `docs/agents/handovers/README.md`), and update the weekly `status` GitHub issue.

## 14. Leave the Repository Clean and Understandable

Before ending a session, verify:
- `git status -sb` has no unexplained dirty or untracked files.
- All ephemeral review/triage/audit worktrees are removed (`git worktree list`).
- No background test loops, stray containers, or broken kind clusters remain (keep only the
  reusable local Valkey container if started by `test-valkey.sh`, and never touch `mimic-e2e`).
- Final reply states exact checks run with actual results, model usage metadata, and next action.
