# Durable evidence contract for milestone delivery

> **Agent cold-start handoff:** [Agent guide](AGENT_HANDOFF.md) → [issue-by-issue decision trail](DECISION_TRAIL.md) → [qualification matrix and pending maintainer targets](QUALIFICATION_MATRIX.md). Orchestrator calls architect before claiming/executing; exact unresolved DoR is not ready. Existing active claims remain untouched.

This is a task-level coordination/checklist supplement to [AGENTS](../../../../../AGENTS.md), [.agents workflow](../../../../../.agents/workflow.md), the existing [task form](../../../../../.agents/templates/agent-task-body.md), #1071's register and #1091. It is not a CI implementation, a change to the repository's policies or an IMP-016 enrollment.

## Required at refinement
1. Define one visible outcome, preconditions, agreed quantitative thresholds or exact functional assertions, criterion ID, test command, fixture/seed, expected results, negative controls and supported environment. Define rollback, security review and stop conditions.
2. Identify exact writable files, approved spec and docs, dependencies and branch claim. Unknown criteria, pending architecture or absent runner is not READY. Architecture reviewer and executor must not conflate scope.
3. For each expected failure mode distinguish "fails by design" from test failure, blocked, untested and N/A (with reason). A missing or zero-test result cannot count as success.

## Required per test/run
Record a structured, machine-readable result in the reviewed PR or sanitized attached artifact, linked from the issue. Use the existing test-run report format where applicable; this example demonstrates fields, not a new mandatory implementation or a real result. No raw requests, credentials, trace IDs, real names, keys, logs containing sensitive fields or customer addresses.

```json
{
  "issue": 1106,
  "criterion_id": "PENDING_VALID_SPEC_ID",
  "candidate_commit": "ACTUAL_SHA_REQUIRED",
  "artifact_digests": {"controller": "ACTUAL_DIGEST", "sidecar": "ACTUAL_DIGEST"},
  "environment": "isolated synthetic fixture; real nodes or explicit source-only",
  "fixture_revision": "ACTUAL_FIXTURE_REVISION",
  "command": "ACTUAL_EXECUTED_COMMAND",
  "started_at": "UTC_TIMESTAMP",
  "ended_at": "UTC_TIMESTAMP",
  "status": "not_run",
  "exit_code": null,
  "executed_tests": 0,
  "expected": {"canonical_routes": 1, "unexpected_upstream_receipts": 0},
  "observed": null,
  "negative_control": {"expected": "fail on wrong grouping", "observed": null, "status": "not_run"},
  "evidence_link": null,
  "review": {"head": null, "reviewer": null, "verdict": "pending"},
  "limitations": ["illustration only; no test executed"],
  "retest_trigger": ["candidate digest changed", "matching contract changed", "fixture revision changed"]
}
```

Use counters/deltas with a positive receiver control and negative forbidden-receipt control for isolation. Record source and destination, protocol and window for measured metrics; absent is not zero. Use actual status and duration rather than "worked". For performance, agree acceptable p95/p99 overhead, useful rate, error/miss/refusal budget, resource/headroom, duration and repeat count **before measurement**, record sampling and environment, use histogram buckets correctly and publish per-repeat uncertainty. For topology/UX, link screenshot plus structured assertions for actual UI; visual mockup alone is not evidence. For traces, actual collector receipt and parentage with a synthetic app; header pass-through is not proxy instrumentation.

## Required before delivery
- Reproduce the failure (or clearly state source-only), spec first, criterion-named failing red test, implementation, targeted green, regression and deliberate mutation/negative proving the assertion matters. Do not run broad suites unnecessarily during edits; delivery gates still required.
- Record logs and outputs of exact commands actually run, test count, skipped/cancelled, outcomes and reason. Check required CI at exact head and independent review, security trigger audit, branch diff, docs, safe teardown/rollback and links.
- A real-node/data-plane, VM, Compose or Grafana/trace requirement is only verified on a supported actual packaged candidate; static chart/endpoint API-only/fake backend is partial, not runtime proof. Do not substitute an unsupported environment.
- Every run needs a durable permalink/manifest and retained evidence according to project policy. For subsequent releases, repeat changed/affected lanes and planned periodic qualification, reject stale/mixed candidate evidence; link the new record, keep older records immutable. #1117 deliberately integrates the existing #1091 checker and lanes, not a duplicate register.
- Mark parent/issue as completed only when existing process allows, not when one PR opens or one reviewer passes. Required failure, skipped or missing evidence means blocked/not verified.

## Gate summary for project reporting
Use frozen baseline IDs and count delivered/remaining independently of new incoming issues. An evidence record can be complete even if outcome is failure; final production/release eligibility is separate. Publish meaningful changes and blockers, never invent a time-to-completion percentage from the number of open issues.

## Expanded V1 scope: production and extension evidence

The approved [V1 addendum](V1_SCOPE_ADDENDUM.md) adds control-plane scale/fairness, continuous containment, safe mixed-version upgrade, secure console, official Gateway API conformance, metrics semantics/cardinality, data isolation and compatibility, JWT and bounded Wasm. Integrate their measurable evidence with #1117; repeat one-hour sustained synthetic soak as the V1 reference; longer only if explicitly scoped and feasible, record actual duration, rate, resource trends, churn, failure and key/policy changes. Declare thresholds and stop conditions before run; no live dependency, uncontrolled spend or fabricated results. JWT negative signature/issuer/audience/time/permission and key outage/rotation must be real and sanitized; Wasm default-off, approved hook, timeout/trap/resource limit, no unsafe access/bypass and measured off/on cost must be verified before supporting it. A feasibility rejection is explicit blocked/scope review, not a feature pass.

## Guard v0 evidence (V1 foundation, #581)

Guard v0 is not a deferred research item. Use independently held-out labeled **synthetic** corpus (distinct from rule tuning), record per-rule confusion matrix/precision/recall and version/provenance, latency/throughput and CPU/RSS with default-off vs opt-in detection, bounded adversarial inputs and safe rollback. Optional sampled classifier stays outside request path, fails its feasibility gate rather than silently blocks traffic; no unreviewed adaptive inline action. Preserve mTLS/JWT/authz/strict mock invariants and test receiver controls. Future agent-to-agent detection/quality work is outside V1 and M8 contains no delivery issues.


## Current approved initial qualification targets

[QUALIFICATION_TARGETS.md](QUALIFICATION_TARGETS.md) records 10 ms added end-to-end P99 target, 50 ms investigation threshold, 3,000–4,000 design pods / 5,000 useful RPS (not lab proof), nominal 100 useful RPS for one hour, aim up to ~100 actual lab pods within safe capacity (rate and population measured separately), 52m/64Mi target per sidecar, config P99 <10s, 1 h sustained run and zero forbidden receipts. Treat target numbers as provisional until actual measurements; worker/pool/queue settings and prober mix must be explicit. Valkey ephemeral capture/replay loss tolerated, retained asset/authority cases separate, numeric failover RTO pending measurement. External destinations explicitly authorized and independently contained in strict scope. Do not waive missing or failed evidence.
