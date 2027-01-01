# Mimic — operator experience and delivery review

> **Delivery roadmap updated on 2027-01-01:** The owner-approved [milestone index](milestones/README.md), [frozen issue denominator](milestones/baseline.json) and [evidence contract](milestones/EVIDENCE.md) supersede the earlier 44-issue assignment proposal below. The interactive graph, opt-in proxy spans and controlled egress gateway are now planned final-product tracks; current SPEC, P0 freeze and release authority remain unchanged. The original source review and mockups are historical evidence/design context, not revised runtime claims.

**Source:** [main at 3fdf228d](https://github.com/Thaliph/mock-server/tree/3fdf228d6d703295be3ed3f58d867eba0bee6bb8), Jan 1, 2027. Delivery map refreshed at [47f276ef](https://github.com/Thaliph/mock-server/tree/47f276ef4093322e3685e292a98b68759f0200dc). This is a supplemental source review and target-design proposal. It is not normative specification, independent runtime qualification or release authorization. No production traffic, credentials or user data are included. All four mockups show **fictional example data**, not screenshots from a running product.

## Recommendation

Prioritize bounded synthetic pilot safety; do not treat an installation success or green CI as proof of data-plane containment. The project already records routes, imports immutable assets, normalizes path segments, provides Grafana dashboards and has extensive tests. Build on that, rather than restart the architecture. A safe pilot requires actual injection and mode coverage, independent egress containment and upstream counters, known artifact identities, predictable rollback, and explicit limits. Critical production is not qualified by this review.

The differentiator is observation → capture → curation → mock → isolated load test → verified promotion. Secure mesh capabilities support this goal. It is not a general-purpose mesh replacement. Keep the stable-v1 scope in [project state](../../project-state.md) and #874; #1071 already covers much of the qualification backlog. Do not copy its twenty child issues.

## Operator experience and design

### 1. Service map — [target image](Mimic-01-Service-Map.png)

![Service map, illustrative](Mimic-01-Service-Map.png)

The current map has namespace/window/freshness filters (#973), workload/service/external identities and resolution confidence. It renders a static SVG alongside JSON; two independent fetches can produce inconsistent snapshots. Existing endpoint observations are not complete time-series metrics. A dashed red edge is a policy/declaration state, not measured health. See [UI JS](https://github.com/Thaliph/mock-server/blob/3fdf228d6d703295be3ed3f58d867eba0bee6bb8/crates/mimic-controller/ui/mimic.js#L160-L298), [map renderer](https://github.com/Thaliph/mock-server/blob/3fdf228d6d703295be3ed3f58d867eba0bee6bb8/crates/mimic-core/src/ui/map/render.rs#L109-L183), [store](https://github.com/Thaliph/mock-server/blob/3fdf228d6d703295be3ed3f58d867eba0bee6bb8/crates/mimic-core/src/discovery/store.rs#L457-L502).

Target: one consistent read model for graph and selected-edge panel; pan, zoom, focus, neighborhood; filters for namespace, time, direction, mode and confidence; keyboard navigation and readable non-color cues; stable node identities. Show direction, source/destination, allowed/denied/undeclared and the evidence source separately. Link endpoint, mock asset, metrics and trace investigation. Show real RPS/error/latency only when the relevant windowed series exists, otherwise explicitly unknown/not measured. Preserve RBAC, budgets, truncation and stale states. Reuse #1007/#1062, #1076/#1077 and existing V2 explorer design; track the distinct graph interaction separately, not as a second implementation of saved filters.

Acceptance: synthetic graph with cycles, duplicates, unknown and declared-only edge; filter/edge selection and screen-reader access; restricted namespace cannot leak through graph or panel; one snapshot across graph/selection; stale/partial/empty/large graph tests; measured values have a source and window. No mockup value can become real UI data.

Reference: [Kiali topology](https://kiali.io/docs/features/topology/), [Linkerd dashboard](https://linkerd.io/docs/features/dashboard/index.html).

### 2. Endpoint review — [target image](Mimic-02-Endpoint-Review.png)

![Endpoint review, illustrative](Mimic-02-Endpoint-Review.png)

Do not add an endpoint for each dynamic ID. Mimic already has numeric, UUID, ULID and long-ID heuristics in [template.rs](https://github.com/Thaliph/mock-server/blob/3fdf228d6d703295be3ed3f58d867eba0bee6bb8/crates/mimic-core/src/discovery/template.rs) and contract priority #986. Verify the actual installed version and report scope first. Separate declared, observed, inferred and ambiguous matches. Use one typed route identity (authority, direction, protocol, method and path template) for discovery, import, mock matching and UI. Preserve declared static segments and parameter constraints. Never silently treat inferred routes as unrestricted wildcards. Distinguish route recognition from response selection: an exact route does not prove an exact request or permit reusing another response.

Source-level hypotheses to validate privately with synthetic fixtures: invalid/empty path segments, protocol discrimination, absorption near report caps, structural/multi-value signature representation, opaque/truncated input, declared business discriminants and path redaction. Avoid overclaiming; code review does not prove a runtime defect. Coordinate findings with #1068/#988/#1087 before creating further bug issues. Follow the repository security reporting policy for newly confirmed security-sensitive cases.

Target: list canonical methods/templates, raw cardinality without raw identifiers, provenance and confidence, sample/coverage counts, explicit match tier, explanation of ambiguity, preview of suggested absorption and safe exclusion. Approval changes a contract, not captured traffic. Tests: 10,000 synthetic dynamic IDs across replicas, static sibling retained, HTTP/gRPC route distinction, schema/encoded/ambiguous values, strict misses and explicit lenient matches, no upstream call in a controlled mock scenario. Make privacy/redaction and incomplete evidence visible. Do not introduce route labels with unbounded cardinality.

### 3. Metrics and trace investigation — [target image](Mimic-03-Trace-Investigation.png)

![Trace investigation, illustrative](Mimic-03-Trace-Investigation.png)

The six shipped Grafana dashboards (controller, diagnostic, discovery, mock-load, sidecar, Valkey) and existing scrape resources are the baseline. Verify dashboard query labels, scrape discovery and alert delivery end-to-end (#1079/#1090). Distinguish attempts, inbound deliveries, terminal status, mirrors and mocked responses (#977). Existing response-head latency is TTFB, not full completion. Preserve its meaning; report completion and gRPC outcomes separately only when available. Rate histograms over a declared time window, aggregate buckets before percentile calculation, present absent data separately from zero and expose overflow/cardinality budget. No raw URL, trace ID or sensitive value in metric labels.

[Monitoring](https://github.com/Thaliph/mock-server/blob/3fdf228d6d703295be3ed3f58d867eba0bee6bb8/docs/wiki/Monitoring.md) documents context propagation and explicitly says native spans are not emitted. #876 covers pass-through, not native spans. #959 is already open for optional OTLP emission. Product direction requests actual proxy visibility; the existing stable-v1 no-span decision must be reconciled explicitly, not overridden by a proposal. Opt-in bounded asynchronous exporter; default off; do not delay traffic if collector fails. SERVER/CLIENT spans as appropriate, actual attempt per span, separate linked mirror, explicit mock/refusal/route outcome; use normalized route and standard semantic attributes with no bodies, credentials or baggage by default. Preserve current propagation; never replay a captured trace response context. A proxy cannot infer application causality if the app fails to propagate context. Test two actual services, context preservation/parentage, retry, mirror, mock, collector outage, sampling, resource caps, and no secret in exported signals. Use [OTel HTTP spans](https://opentelemetry.io/docs/specs/semconv/http/http-spans/), [Istio trace docs](https://istio.io/latest/docs/tasks/observability/distributed-tracing/overview/) and [Prometheus instrumentation](https://prometheus.io/docs/practices/instrumentation/).

### 4. Deployment gate — [target image](Mimic-04-Deployment-Gate.png)

![Deployment gate, illustrative](Mimic-04-Deployment-Gate.png)

Preflight checks before install/promotion must distinguish controller health, storage, admission webhook, CA/certificate, CNI enforcement, actual pod UID coverage, generation and mode. The webhook intentionally fails open; when injection is absent, application calls can be real. A controller Ready or ModeApplied condition alone is insufficient. Verify selected pods, observed generation, a fresh injection canary and an independent negative upstream counter. Unknown, stale or partial is not pass. Opaque TCP/default relay, TLS excludes, mirrors and bypasses remain real where allowed; isolate with an enforceable external boundary for strict mock/load tests. No invented commands; implement/document actual entry points. #1072/#1073/#1074/#1075/#1078/#1085 already cover these requirements. See [Istio install](https://istio.io/latest/docs/setup/install/helm/), [Linkerd getting started](https://linkerd.io/docs/getting-started/).

## Cross-platform path

| Platform | Supported experience to verify | No implicit promise |
|---|---|---|
| Kubernetes | chart install, mode, workload coverage and CNI, mesh, strict load, recovery | API-only admission does not prove real data plane |
| Compose | local Linux Docker or supported Podman workflow; explicit preflight and override; capture/replay and restart | no full cluster mesh/load parity, desktop runtimes not assumed |
| VM | signed Linux archive, systemd, controller identity/renewal, failure and reboot | not an independent VM mesh or automatic cross-environment federation |

Re-use versioned and redacted import/export. Explicit environment-specific authority mapping is a candidate for synthetic interoperability test (#1087): preserve original immutable asset identity and mapping validation, reject ambiguous target authority, never silently send to a live fallback. Test an equivalent mock asset in each supported topology with synthetic receivers/counts and no secrets. Include first replay and cleanup, supported runtime/architecture, controller outage cold recovery (#1080), VM reboot/renewal (#1084), actual K8s nodes (#1085), HA backup/restore (#1088). Keep platform limitations visible.

## Evidence and risk

Six independent persona source reviews: SRE production, K8s operator, Compose developer, VM/hybrid operator, mock QA and observability/UI. These are review perspectives, not real customer trials. Source code and docs read at the stated commit; no Rust test, Docker/Podman, real K8s/VM, benchmark, real external APM or runtime visual was executed by this review. #1071 includes a separate qualification run with its own limits. Treat each proposed hypothesis as unverified until fixture/CI or true runtime proves it.

Sidecar resource requests multiply by workload count: measure CPU/memory, p50/p95/p99 overhead, useful throughput, failure-mode and churn in a dedicated isolated benchmark; do not extrapolate a single fixture to production. #844 compares configurations; #1089 tests strict isolated load. Measure rollback, upgrade, renewal, loss, coverage and alert behavior. Never use application or real customer traffic, addresses or credentials in the public report. Record exact artifact SHA, command, expected/actual, result classification and sanitized evidence.

## For implementers

Start with [the execution map](DELIVERY_MAP.md), #1071 and the live issues. Use one writer per claim, existing SPEC criteria, failing tests before implementation, independent review, actual head CI and repository ship gate. Keep the already available [V2 explorer review](../codex-v2/README.md) as a complementary design. The four images are visual direction, not acceptance by themselves. Do not copy sample counts as product facts and do not widen v1 without maintainer decision.
