# Mimic | A network foundation that understands dependencies

*Six-slide presentation draft. Target state, not a release announcement. Replace proof placeholders with exact candidate evidence before external use.*

![Mimic — one-slide product proposition](Mimic-CTO-One-Pager.svg)

---

## 01 / The problem

**Your network is foundational. Why should testing dependencies require another application?**

- Platform and SRE teams own reliability but may not own application code.
- QA and developers wait for environment setup, another team or a third-party service.
- Undocumented ingress/egress and inconsistent local/prod environments complicate releases.

**Opportunity:** turn dependency discovery and replay into capabilities the platform provides once.

---

## 02 / The solution

```mermaid
flowchart LR
 U[Test runner or client] --> S[Application + Mimic sidecar]
 S -->|Discovery mode| L[Real dependency: capture synthetic approved exchanges]
 S -->|Replay mode| R[Versioned recorded mock]
 C[Controller, policy and observation] --> S
 S --> T[Metrics / logs / planned native spans]
```

**Observe → Capture → Curate → Replay → Prove.**

No application changes on supported paths. An explicit mock miss is visible. Strict isolation is evidenced independently, not inferred from a green response. Normal service traffic is a first-class concern.

---

## 03 / One platform experience: dev to operations

| Developer desktop* | QA / staging | Kubernetes operations |
|---|---|---|
| Compose or Linux VM | Isolated test of one service | Sidecar-first network foundation |
| Existing HTTP/gRPC tests | Versioned fixture and negative controls | Identity, authorization, controlled egress, telemetry |
| Same logical asset/policy intent | Replay & load test | Reviewed deployment and rollback |

*Supported runtime and configuration mapping differ; no native desktop OS or hybrid-federation promise. VM controller deployment has prerequisites.*

Works alongside test runners and existing observability pipelines; not a new test runner or general-purpose APM replacement.

---

## 04 / See the network

![Target service topology concept](../Mimic-01-Service-Map.png)

*Design mockup, illustrative data, not a runtime screenshot or shipped feature claim.*

The planned operator console makes ingress/egress, service relationships, route templates, policy state and failure investigation visible. [Endpoint review](../Mimic-02-Endpoint-Review.png) · [Trace investigation](../Mimic-03-Trace-Investigation.png) · [Deployment gate](../Mimic-04-Deployment-Gate.png). Only use actual captured runtime screens in the final CTO deck, with exact candidate and measured context.

---

## 05 / What value will we prove?

| Outcome | Pilot indicator |
|---|---|
| Reduce coordination | Time + manual effort to a first isolated test |
| Reuse work | Repeatability and mock preparation effort |
| Keep network safe | Independent receiver: zero forbidden strict-scope receipts |
| Keep live traffic fast | Added P99 latency, useful throughput, sidecar resource usage |
| Release with evidence | Candidate qualification, rollback and supported environments |

No financial claim at this stage: we do not have a production baseline. Demonstrate ease of use, setup effort, reproducibility and measured lab performance. Validate monetary value only with a real pilot. [Future ROI method and audience map](PRODUCT_POSITIONING.md).

**Qualification goals, not results:** +10 ms or less added E2E P99 at nominal load; 52 mCPU / 64 MiB per sidecar nominal; 100 useful RPS for one hour, target 100 meshed pods if lab permits. Architectural 3–4k pods / 5k RPS is explicitly unqualified.

---

## 06 / Roadmap and the ask

- **Now:** beta proof of concept for supported API discovery and mocking. Published release `v1.0.0-beta.1.rc.1` explicitly not for critical production.
- **V1:** qualify secure routing, mock fidelity, observability, install and rollback, platform support; publish actual evidence with the candidate.
- **Next:** investigate agent-to-agent network discovery, replay and quality with controlled side effects and sessions. Future scope, not V1.

**Pilot ask:** choose one non-critical service with one dependency that makes testing slow or difficult. Measure the baseline, install in a disposable environment, capture synthetic inputs, replay and verify receipts. Compare effort, repeatability and live-path impact; decide whether it warrants broader adoption.

[Demo script and proof checklist](CTO_DEMO.md) · [V1 milestones](../milestones/README.md)
