# M0 — Candidate integrity and CI

**Coordination owner:** `codex` (one coordinator; individual issue preferred owner remains singular). **Baseline:** 6 open records: 6 execution work items; remaining records are rollups, decisions or deferred/historical. [Live issue filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am0-ci-candidate%22) (does not include protected claims which were intentionally left unchanged at baseline; see manifest).

## Outcome and boundaries

Trust the candidate and diagnosis; deterministic isolated CI, provenance, image findings disposition and reproducible failure evidence.

Exact-head CI, known baseline image scan, vm-boot classification, suite isolation, image provenance and actionable diagnostics. The security scan is not disabled; cancelled/skipped jobs are not passed. #937 is a support item, not an automatic stable blocker.

## Integration prerequisites

None. Independent diagnostics can begin before functional changes. Do not take a provider's active CI/image claim.

Feeds each later candidate; #1092/#1094/#1095 and #1063/#1061 observed CI must be checked live. #1022 active owner remains.

```mermaid
flowchart LR
 A[Candidate commit and images] --> B[Path-filtered checks]
 B --> C{Required checks green?}
 C -- No --> D[Classify regression baseline infrastructure or skip]
 D --> E[Evidence and owner handover]
 C -- Yes --> F[Independent head review]
 F --> G[Eligible for current integration gate]
```

This diagram is the target control/evidence flow, not a claim about a running environment. Existing SPEC and numbered delivery steps override abstractions.

## Full issue inventory

| Issue | Outcome | Record kind | Preferred owner | Observed claim (baseline) | Evidence prerequisite |
|---|---|---|---|---|---|
| [#809](https://github.com/Thaliph/mock-server/issues/809) | e2e flake: adm_61 load Job fails with 0 requests (backoffLimit 0, pod logs not dumped) | execution | `gemini` | Unclaimed at baseline | See issue / design |
| [#875](https://github.com/Thaliph/mock-server/issues/875) | CI: each e2e section starts from a known state, and the slow suites get shorter | execution | `gemini` | Protected `agent:gemini` | See issue / design |
| [#937](https://github.com/Thaliph/mock-server/issues/937) | chore(agents): .agents/agents custom subagents fail to start with read_file tool converter error | execution | `gemini` | Unclaimed at baseline | See issue / design |
| [#1022](https://github.com/Thaliph/mock-server/issues/1022) | security: the bundled Prometheus and Grafana are on by default, but CI does not scan their images | execution | `claude` | Protected `agent:claude` | See issue / design |
| [#1023](https://github.com/Thaliph/mock-server/issues/1023) | security: record of the CVEs, and how mimic could be attacked | execution | `claude` | Protected `agent:claude` | See issue / design |
| [#1083](https://github.com/Thaliph/mock-server/issues/1083) | ops: trace a main build to effective controller and sidecar images without exposing secrets | execution | `codex` | Protected `agent:codex` | See issue / design |

**Owner is a routing preference, not an actual claim.** The coordinator plans the whole milestone, finds the next eligible single-owner issue, checks its latest body/PR/claim and coordinates the independent review. A provider quota is not a dependency. Never rewrite an active task. Where this milestone has a parent/rollup and split children, do not implement both parent and child in different branches.

## Definition of Ready

- [ ] Latest issue, linked design/SPEC and active claim checked. Confirm exactly one outcome, exclusions, approved scope, existing criterion IDs or reserve new ones, exact files, actual commands, test fixture, dependencies/PR overlaps, independent reviewer and security trigger.
- [ ] Define measurable thresholds before the run, including the negative controls and platform prerequisites below. Distinguish prerequisites to write a fixture from prerequisites to integrate.
- [ ] Unknown architecture/design or missing runner is explicitly blocked/pending, not ready. Follow [project state](../../../project-state.md), [AGENTS.md](../../../../../AGENTS.md) and [the standard task form](../../../../../.agents/templates/agent-task-body.md). Existing claim rule and pilot enrollment limits continue.

## Exit evidence / Definition of Done

- [ ] CI: per exact PR head, record selected/success/failure/skip/cancel; one negative fixture demonstrates meaningful failure, no zero-test pass.
- [ ] Images: verify actual controller/init/sidecar image IDs and scan baseline; disposition from established security policy, never disable checks.
- [ ] Failure diagnostics: failed load Job captures logs/describe and still observes LDT-05; no unapproved retry change. Reproduce vm-boot failure or explicitly note missing prerequisite.

**Gate:** Exact-head required CI green, baseline versus regression separated, security images disposition per policy, repeatable failed-job evidence.

- [ ] Link exact accepted SPEC/traces/tests, reviewed PR, evidence per [EVIDENCE.md](EVIDENCE.md), failure results, retest triggers, real artifact identity and safe rollback/cleanup. Do not equate closed issue or skipped CI with actual verification.
- [ ] Coordinator checks complete baseline rows and explicit exclusions, independent reviewers accept current heads and applicable security audit; only the repository ship and release processes apply. No automatic release/deploy.

[Roadmap index](README.md) · [Frozen manifest](baseline.json)
