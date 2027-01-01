# M6 — Controlled egress gateway

**Coordination owner:** `claude` (one coordinator; individual issue preferred owner remains singular). **Baseline:** 4 open records: 3 execution work items; remaining records are rollups, decisions or deferred/historical. [Live issue filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am6-egress-gateway%22) (does not include protected claims which were intentionally left unchanged at baseline; see manifest).

## Outcome and boundaries

Make central outbound policy an explicit feature track, with threat model, sidecar/gateway contract and independent enforcement.

A deliberate controlled outbound path with specific supported protocols. Distinguish intended destination and gateway enforcement from already existing egress sidecar capture. Independent network boundary required for security guarantees.

## Integration prerequisites

M3 security and M1 containment before actual gateway proof. Design first, scope/identity/protocol decision before writing product code. Do not treat gateway as universal network firewall.

#877 rollout tracker: #1114 design → #1115 approved path → #1116 actual qualification. References: [Istio egress gateway](https://istio.io/latest/docs/ambient/usage/egress-gateway/) as inspiration only; existing Mimic gateway/spec and strict mocks remain authoritative.

```mermaid
flowchart LR
 A[Meshed caller] --> B[Sidecar policy]
 B --> C[Approved egress gateway]
 C --> D[Approved synthetic external receiver]
 B -- Deny or unknown --> E[Refuse and measure]
 F[Unmeshed or opaque path] -. independently contained .-> G[Enforcing network boundary]
 C -- Unavailable --> H[Defined failure no surprise fallback]
```

This diagram is the target control/evidence flow, not a claim about a running environment. Existing SPEC and numbered delivery steps override abstractions.

## Full issue inventory

| Issue | Outcome | Record kind | Preferred owner | Observed claim (baseline) | Evidence prerequisite |
|---|---|---|---|---|---|
| [#877](https://github.com/Thaliph/mock-server/issues/877) | Egress gateway: one controlled exit for calls that leave the cluster | rollup | `claude` | Unclaimed at baseline | See issue / design |
| [#1114](https://github.com/Thaliph/mock-server/issues/1114) | mesh(egress): define gateway threat model, traffic boundary and supported protocol contract | execution | `claude` | Unclaimed at baseline | See issue / design |
| [#1115](https://github.com/Thaliph/mock-server/issues/1115) | mesh(egress): implement one approved controlled exit path and operator status | execution | `claude` | Unclaimed at baseline | #1114 |
| [#1116](https://github.com/Thaliph/mock-server/issues/1116) | qualification(egress): prove gateway containment, recovery and bypass limits | execution | `codex` | Unclaimed at baseline | #1115 |

**Owner is a routing preference, not an actual claim.** The coordinator plans the whole milestone, finds the next eligible single-owner issue, checks its latest body/PR/claim and coordinates the independent review. A provider quota is not a dependency. Never rewrite an active task. Where this milestone has a parent/rollup and split children, do not implement both parent and child in different branches.

## Definition of Ready

- [ ] Latest issue, linked design/SPEC and active claim checked. Confirm exactly one outcome, exclusions, approved scope, existing criterion IDs or reserve new ones, exact files, actual commands, test fixture, dependencies/PR overlaps, independent reviewer and security trigger.
- [ ] Define measurable thresholds before the run, including the negative controls and platform prerequisites below. Distinguish prerequisites to write a fixture from prerequisites to integrate.
- [ ] Unknown architecture/design or missing runner is explicitly blocked/pending, not ready. Follow [project state](../../../project-state.md), [AGENTS.md](../../../../../AGENTS.md) and [the standard task form](../../../../../.agents/templates/agent-task-body.md). Existing claim rule and pilot enrollment limits continue.

## Exit evidence / Definition of Done

- [ ] Approved design: HTTP/HTTPS/opaque TCP explicit supported states, TLS/identity, SSRF, DNS, policy, source-address limitations and independent network enforcement. No generalized promise.
- [ ] Real allowed/denied requests and upstream counters incl positive control, invalid/stale identity and gateway outage; no bypass under stated boundary. Status/metrics reflect measured event.
- [ ] Repeat rollout, replica failure/recovery, config revocation, capacity and rollback under synthetic load; publish exact supported and unsupported conditions.

**Gate:** Agreed design and scope, isolated functional proof (upstream receipts and denied paths), failure modes/availability and rollback with CNI-independent containment. No false claim of universal mediation.

- [ ] Link exact accepted SPEC/traces/tests, reviewed PR, evidence per [EVIDENCE.md](EVIDENCE.md), failure results, retest triggers, real artifact identity and safe rollback/cleanup. Do not equate closed issue or skipped CI with actual verification.
- [ ] Coordinator checks complete baseline rows and explicit exclusions, independent reviewers accept current heads and applicable security audit; only the repository ship and release processes apply. No automatic release/deploy.

[Roadmap index](README.md) · [Frozen manifest](baseline.json)

## Qualification inputs — 2027-01-01

Approved partner/service destination intent: explicit registry/contract for authority/host, IP/resolution, port, protocol/TLS, identity/namespace authorization, route and permitted passthrough. Reuse existing Mimic fields/gateway as suitable; no implicit Istio ServiceEntry API compatibility. Strict scope with enforcing network boundary must refuse unknown/unapproved real paths and yield zero forbidden receiver receipts during transitions.

[Approved initial targets and pending limits](QUALIFICATION_TARGETS.md) · [machine-readable target](qualification-targets-v2.json).
