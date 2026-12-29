# Issue to reviewed change

This is the canonical issue and execution workflow for every provider, including Codex and local models.
[AGENTS.md](../AGENTS.md) remains the engineering contract. The existing
[authority policy](../.claude/skills/deliver-feature/references/policy.md) controls side effects and merges.
Read this page once. Then load only the skill for your current role.

## Start tomorrow

1. Choose one unclaimed issue. Check its latest comments, dependencies and active PRs.
2. Refine it with the [Agent task form](../.github/ISSUE_TEMPLATE/agent-task.yml). Keep one verifiable outcome.
3. Record the role decisions below. The PO adds `ready` only when the DoR is complete.
4. The executor claims the task, uses an isolated branch, and runs its targeted checks.
5. The PR supplies evidence, independent review and the existing delivery gates.
6. The architect uses run reports to improve one recurring source of friction at a time.

Start with five new or unclaimed tasks. Do not rewrite an active task without its owner's agreement.
Existing branches keep their names. A maintainer-requested proposal without an issue can use
`agent/<short-slug>`; record the request and its scope in the PR.

## Roles and handoffs

These are responsibilities, not six mandatory agent launches. One coordinator can apply PO, architect and Doc
checklists on a low-risk task. Record who applied each checklist and the evidence. Never claim an independent
review of your own implementation.

| Role | Before execution | Before merge |
|---|---|---|
| PO | User problem, one outcome, exclusions, observable acceptance criteria, dependencies | Confirm the delivered outcome covers the acceptance criteria |
| Architect | Read actual source; fix boundaries, interfaces, limits, reuse, conflicts and test commands | Check contract changes and shared APIs; resolve technical disagreements |
| Doc (coordinator or spec-writer) | Link SPEC section and criterion IDs; identify wiki/config changes | Check spec, wiki and examples against the implementation |
| Security auditor | For a policy trigger, review the proposed boundary and negative cases | Audit the actual diff; resolve blocking findings before merge |
| Executor | Validate the approved contract against the base SHA | Provide tests, diff and structured run report |
| Code critic and independent reviewer | Review only when there is a concrete change | Apply the existing critique, verdict and fresh-head review protocol |

Security triggers come from the authority policy: TLS/trust, redaction/recording, auth/RBAC/isolation,
injection/network policy, routing/SSRF, untrusted parsers/resource limits, signing/provenance/release.
The architect must record either a trigger with a named audit owner, or `not applicable` with a reason.
A scan does not replace a security review. A new trigger discovered during execution reopens the relevant DoR decision.

```mermaid
sequenceDiagram
    participant PO
    participant Architect
    participant Doc
    participant Security
    participant Executor
    participant Reviewer
    PO->>Architect: Outcome, exclusions, acceptance criteria
    Architect->>Doc: Interfaces, SPEC anchors, affected pages
    opt Security policy trigger
        Architect->>Security: Boundary, risks, negative tests
        Security-->>Architect: Constraints or blocker
    end
    Doc-->>PO: Documentation plan
    Architect-->>PO: Execution contract and dependencies
    PO->>Executor: Ready task
    Executor->>Reviewer: PR, tests and run report
    opt Security policy trigger
        Reviewer->>Security: Actual diff for audit
        Security-->>Reviewer: Findings and disposition
    end
    Reviewer-->>Executor: Changes requested or fresh-head approval
    Executor-->>Architect: Evidence for retrospective
```

## DoR: enough context to execute

- Record the base commit SHA, target area and one outcome. Prefer pure logic in `mimic-core` where appropriate.
- List exact writable files, including new files, tests, module exports and required documentation. No directory globs.
  One to three files is a sizing signal, not a hard correctness limit. Justify a larger cohesive change or split it.
- Name read-only paths, symbols and real Markdown SPEC anchors plus criterion IDs. `#§7.5` is not a GitHub anchor.
  A reference pack is a starting point: narrow read-only inspection of callers/tests is permitted. Report missing context.
- Fix externally relevant signatures, bounds, defaults, errors, ordering and reused helpers. Leave harmless implementation
  details to the executor. Unknown design or root cause becomes a bounded frontier investigation with an evidence deliverable.
- Classify shared-library impact: `none`, `internal`, or `public API`. For public APIs, provide an expand-and-contract plan:
  add compatible API, migrate callers, then remove the old API after a caller check and tests.
- Link blockers and overlapping issues/PRs. Record the check date and owner. If none, record the search and `none found`.
  Recheck before claiming and before publishing; the initial snapshot is not a lock.
- Provide exact test commands, prerequisites and expected assertions. Include delivery gates separately.
- Record PO, architect, Doc and security decisions with evidence. `not applicable` requires a reason; no invented sign-offs.

Split on independently testable outcomes and ownership conflicts. Keep a small change, its tests and its required docs
together when they form one outcome. A separate spec prerequisite must merge before dependent implementation starts.
Every implementation branch starts from updated `main`; do not stack on unmerged feature branches.

## DoD: evidence at two levels

**During the edit loop:** use the narrowest valid test and clippy command from the issue. For example,
`cargo test -p mimic-core <criterion_filter>` and `cargo clippy -p mimic-core --all-targets -- -D warnings`.
Verify the filter ran the intended tests: zero tests is not a pass. Observe the expected red result before implementation
for behavioral changes, as required by AGENTS.md. Record the mutation each test catches.

Do not default to full workspace tests or kind e2e on each edit cycle. Broaden the local check when evidence requires it.
The architect must give the command, prerequisite and reason for an integration/e2e task.

**Before delivery:** all applicable [AGENTS.md gates](../AGENTS.md#4-required-verification-gates-before-push) still apply,
including workspace Rust checks before push. Targeted green checks do not waive them. A blocked environment is `not run`,
not success. The coordinator owns integration gates. CI selection remains in `scripts/ci_plan.py`.
Keep the existing gitleaks and dependency-review checks; cargo-deny applies to Rust/dependency changes, and Trivy to its
configured image/manifest paths. Record applicable checks, actual outcomes and reasons for anything not run.

Done means: acceptance evidence, required docs, no unexplained files outside the allowlist, resolved blocking critique,
independent reviewer approval for the latest head, risk-triggered security audit, and green required CI.
Only the existing `ship.sh` procedure can merge. This workflow grants no new merge or release permission.

## Labels and ownership

| Label | Meaning / owner |
|---|---|
| `needs:refinement` | PO: incomplete or stale DoR; remove `ready` |
| `ready` | PO: approved contract, no unresolved blocker; remove when claimed or invalidated |
| `needs:escalation` | Executor/coordinator: stop, preserve evidence and assign the next owner |
| `tier:tiny-local` | Mechanical docs/config task with no security, permission or production behavior decision |
| `tier:mid-local` | Bounded implementation with fixed contracts, known helpers and fast deterministic tests |
| `tier:frontier` | Unknown cause, architecture, concurrency, security boundary, or tightly coupled cross-area work |

Exactly one tier applies to a ready task. The tier names describe required capability; they do not prove that an
installed local model can do the work. Record the actual model and provider. Use the existing
[model allocation](../docs/agents/model-allocation.md); no silent fallback to a weaker model.
More than three coupled files prompts frontier refinement; file count alone does not determine implementation risk.

Keep existing `agent:claude`, `agent:gemini`, priority, type, `parked` and `to qualify` labels.
`to qualify` remains field-report intake; `needs:refinement` concerns an implementation contract.
Codex/local executors without an existing provider label record an explicit owner/branch claim comment;
never take an issue claimed by another provider. Read claims and comments immediately before work.

The new labels are a proposed taxonomy; this PR does not provision them or relabel the backlog.
After adoption, the coordinator lists existing labels and creates only missing names from this table.
Until provisioned, record the same state and tier in the issue body. Do not treat a failed label write as success.
The form checks presence, not meaning. There is no automated DoR validator or automatic scheduling in this change.

## Load the relevant skill

- [PO refinement](../.claude/skills/po-issue-refinement/SKILL.md)
- [Architecture and governance](../.claude/skills/architect-spec-and-governance/SKILL.md)
- [Documentation sync](../.claude/skills/doc-sync/SKILL.md)
- [Execution and run report](../.claude/skills/agent-execution-contract/SKILL.md)
- [Retrospective and graduation](../.claude/skills/agent-retrospective/SKILL.md)

These skills use the existing `.claude/skills/` source mounted by `.agents/skills.json`.
See the [worked split](examples/worked-issue-split.md) and [graduation ledger](graduation.md).
