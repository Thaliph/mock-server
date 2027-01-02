# M1 — Install, injection and strict coverage

**Coordination owner:** `gemini` (one coordinator; transferred from `codex` on 2027-01-02 per maintainer authorization; individual issue preferred owner remains singular). **Baseline:** 7 open records: 7 execution work items; remaining records are rollups, decisions or deferred/historical. [Live issue filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am1-install-coverage%22) (does not include protected claims which were intentionally left unchanged at baseline; see manifest).

## Outcome and boundaries

An operator can safely install, identify all current sidecars and make a bounded go/no-go decision.

Install prerequisites, webhook fail-open warning, provenance, fresh canary, Deployment coverage and strict campaign guard. Real enforcing CNI and upstream counters stand outside proxy configuration.

## Integration prerequisites

M0 for trusted final candidate; preparatory fixtures independent. #1085 requires #1074; strict-load final proof requires #1075.

#1073, #1083 preflight/provenance; #1075 gates #1089; #1085 requires #1074. #1076 UI coverage proof distinct from read-only operational guard.

```mermaid
sequenceDiagram
 participant O as Operator
 participant K as Kubernetes
 participant C as Controller
 participant P as Selected pod and proxy
 participant R as Synthetic upstream
 O->>K: Install and deploy fresh canary
 K->>C: Admission request
 K-->>O: Inspect actual pod UID and readiness
 O->>C: Read current generation and mode
 O->>P: Known replay after guard passes
 P-->>O: Expected response
 O->>R: Check receipt counters
 Note over O,R: Any unknown or unexpected receipt blocks strict campaign
```

This diagram is the target control/evidence flow, not a claim about a running environment. Existing SPEC and numbered delivery steps override abstractions.

## Full issue inventory

| Issue | Outcome | Record kind | Preferred owner | Observed claim (2027-01-02) | Evidence prerequisite |
|---|---|---|---|---|---|
| [#1072](https://github.com/Thaliph/mock-server/issues/1072) | docs(install): correct webhook outage behavior and make the post-install canary mandatory in the walkthrough | execution | `codex` | Merged (#1092) | See issue / design |
| [#1073](https://github.com/Thaliph/mock-server/issues/1073) | ops(kubernetes): check production prerequisites before Helm install or promotion | execution | `codex` | Merged (#1094) | See issue / design |
| [#1074](https://github.com/Thaliph/mock-server/issues/1074) | ops(mock): verify a Kubernetes Deployment is fully covered before a mock campaign | execution | `gemini` | Active `agent:gemini` (`antigravity-gemini-m1`) | See issue / design |
| [#1075](https://github.com/Thaliph/mock-server/issues/1075) | load-test: require current target injection coverage for strict isolation | execution | `gemini` | Active `agent:gemini` (`antigravity-gemini-m1`) | See issue / design |
| [#1076](https://github.com/Thaliph/mock-server/issues/1076) | ui(workloads): distinguish mode, injection coverage, ready pods and external instances | execution | `gemini` | Active `agent:gemini` (`antigravity-gemini-m1`) | See issue / design |
| [#1078](https://github.com/Thaliph/mock-server/issues/1078) | docs(mock): make real egress visible before the first replay on all three platforms | execution | `gemini` | Active `agent:gemini` (`antigravity-gemini-m1`) | See issue / design |
| [#1085](https://github.com/Thaliph/mock-server/issues/1085) | qualification(k8s): exercise real admission, rollout coverage and network containment on nodes | execution | `gemini` | Active `agent:gemini` (`antigravity-gemini-m1`) | #1074 |

**Owner is a routing preference, not an actual claim.** The coordinator plans the whole milestone, finds the next eligible single-owner issue, checks its latest body/PR/claim and coordinates the independent review. A provider quota is not a dependency. Never rewrite an active task. Where this milestone has a parent/rollup and split children, do not implement both parent and child in different branches.

## Definition of Ready

- [ ] Latest issue, linked design/SPEC and active claim checked. Confirm exactly one outcome, exclusions, approved scope, existing criterion IDs or reserve new ones, exact files, actual commands, test fixture, dependencies/PR overlaps, independent reviewer and security trigger.
- [ ] Define measurable thresholds before the run, including the negative controls and platform prerequisites below. Distinguish prerequisites to write a fixture from prerequisites to integrate.
- [ ] Unknown architecture/design or missing runner is explicitly blocked/pending, not ready. Follow [project state](../../../project-state.md), [AGENTS.md](../../../../../AGENTS.md) and [the standard task form](../../../../../.agents/templates/agent-task-body.md). Existing claim rule and pilot enrollment limits continue.

## Exit evidence / Definition of Done

- [ ] Full fresh nonzero selected replicas, matching generation, mode mock, readiness and actual sidecar. Missing/zero/Pending/stale/mixed/UID replacement fail closed per #1074/1075.
- [ ] Actual K8s nodes, enforcing CNI, positive control reaches synthetic upstream and forbidden delta exactly zero; unmeshed/opaque path limitations separately tested.
- [ ] Repeat rollout/scale change, rollback and lost controller. Record precise revision and artifact identities; no admission-only pass.

**Gate:** Real-node canary, current-generation workload coverage and independent egress counters; fail closed on unknown; safe rollback.

- [ ] Link exact accepted SPEC/traces/tests, reviewed PR, evidence per [EVIDENCE.md](EVIDENCE.md), failure results, retest triggers, real artifact identity and safe rollback/cleanup. Do not equate closed issue or skipped CI with actual verification.
- [ ] Coordinator checks complete baseline rows and explicit exclusions, independent reviewers accept current heads and applicable security audit; only the repository ship and release processes apply. No automatic release/deploy.

[Roadmap index](README.md) · [Frozen manifest](baseline.json)


## Approved V1 scope addendum (2027-01-01)

Initial baseline count above is unchanged; +1 approved execution records, target 8 issue records in this milestone. [Addendum scope, dependency diagrams and proof](V1_SCOPE_ADDENDUM.md) and [machine-readable IDs](scope-addendum-v1.json). No active claim moved.

| Issue | Outcome | Preferred owner | New prerequisite |
|---|---|---|---|
| [#1118](https://github.com/Thaliph/mock-server/issues/1118) | security(install): define opt-in protected enrollment and continuous containment | `gemini` | Active `agent:gemini` (`antigravity-gemini-m1`) |

Complete the new bounded ACs and actual gate evidence on the reviewed candidate, without bypassing the existing next-RC P0 freeze or release authority. For JWT/Wasm in M3 use the separate spec/implementation/evidence ordering and security boundaries in the addendum. Ambient, multicluster and serverless are out of V1.

## Qualification inputs — 2027-01-01

Strict scope requires zero unexpected real upstream receipts, with independent containment and positive control. External destination declaration/allowlisting (ServiceEntry-like intent, no required Istio CRD) and approved passthrough must be explicit; unknown destination and stale/removed policy/coverage do not authorize live fallback. Normal config convergence P99 <10s does not relax security isolation.

[Approved initial targets and pending limits](QUALIFICATION_TARGETS.md) · [machine-readable target](qualification-targets-v2.json).
