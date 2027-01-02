# State of the project and decisions of the maintainer

> Agent-first task context: [cold-start guide](reviews/operator-review-2027-01-01/milestones/AGENT_HANDOFF.md), [issue decision trail](reviews/operator-review-2027-01-01/milestones/DECISION_TRAIL.md), [qualification matrix](reviews/operator-review-2027-01-01/milestones/QUALIFICATION_MATRIX.md). The orchestrator calls the architect to validate each task's DoR before execution; pending quantitative targets and exact tests are not ready. Existing claim and release rules continue. The [continuous security stream](../security/SECURITY_STREAM.md) crosses milestones and provider sessions; triage, expiration and maintenance do not end at V1. See also the [product positioning and audience map](reviews/operator-review-2027-01-01/product/PRODUCT_POSITIONING.md), [CTO presentation](reviews/operator-review-2027-01-01/product/CTO_PITCH.md) and [demo evidence checklist](reviews/operator-review-2027-01-01/product/CTO_DEMO.md); measure usage, ease and performance locally, and defer actual cost/ROI to a real pilot.

Read this page after [`AGENTS.md`](../../AGENTS.md). It replaces the memory of the long session that built mimic from
2026-10-31 to 2026-12-24. Correct it in the pull request that makes a line wrong. GitHub is the truth for the state of an
issue or a pull request: check it before you act.

## 1. Where we are (2026-12-28)

mimic is feature complete for its first beta. It runs in three places:

| Place | What works | Start here |
|---|---|---|
| Kubernetes, with the Helm chart | Discovery, mock, load tests, mesh, gateway | [Install](../wiki/Install.md), [Quick start](../wiki/Quick-start.md) |
| A Linux virtual machine, with systemd | The sidecar. The controller stays in a cluster | [VM](../wiki/VM.md) |
| Docker Compose on a laptop | Discovery and mock, with no cluster | [Docker Compose](../wiki/Docker-Compose.md) |

**The release `v1.0.0-beta.1.rc.1`** is prepared (`1421edfd`, #903) and was tested in real use on OpenTelemetry Demo. The handover
[`874-release-rc--2026-12-24.md`](handovers/874-release-rc--2026-12-24.md) tracks the release checklist; to check if it is out:
`gh release view v1.0.0-beta.1.rc.1 --repo Thaliph/mock-server`.

**Active session handover (2026-12-29):** see [`v1-target--2026-12-28.md`](handovers/v1-target--2026-12-28.md) for the exact state
of `main` (`69aeae5`, MTL Steps 1–12, `#1013`, and `#967` merged), live `agent:claude` / `agent:gemini` claims, and the shared
Codex V2 review & UI prototype folder at [`docs/agents/reviews/codex-v2/README.md`](reviews/codex-v2/README.md).

**The next version is `1.0.0-beta.1.rc.2` or `1.0.0-beta.2`, never `1.0.0-beta.1`:** in the SemVer order, `beta.1` comes
before `beta.1.rc.1`.

**Support:** a reader can have only the link of this repository, so each page must be complete by itself. A failure in real use
is P0.

## 2. What to do next

One session for one line of this table. Start with the issue, not with this page.

| Order | Work | Issue | Notes |
|---|---|---|---|
| 1 | Finish and check the release candidate | #874 | See the handover |
| 2 | Problems in real use | new issues | [`feedback.md`](feedback.md) |
| 3 | Benchmark against Istio and Linkerd | #844, PR #885 | Needs a machine with no other load for several hours. See section 5 |
| 4 | Try mimic with a real Dynatrace | #876 | The tests TRC-01 to TRC-06 prove that the traces cross mimic. A Dynatrace test needs a tenant |
| 5 | Final guided test of the mesh by the maintainer | #470 | All its items are closed |
| 6 | Shorter and more independent e2e suites | #875 (P1) | |
| 7 | The other P1 to P3 issues, in one bundle | labels `P1`, `P2`, `P3` | Not one release for each |

Planning correction (2027-01-01): bounded Guard v0 (#581) and controlled egress gateway (#877) are V1 target tracks, requiring reviewed SPEC and proof. M8 is empty of delivery issues: ambient, multicluster, hybrid VM/Compose federation, serverless and agent-to-agent research are future. See [milestone decisions](reviews/operator-review-2027-01-01/milestones/M8_SCOPE_CORRECTION.md).

**Dependabot:** do not let its pull requests pile up. Review them like the others, after the 14-day cooldown.

## 3. Decisions of the maintainer

Do not ask these questions again. A newer decision on an issue wins.

**Product**
- The goal is in [`PRODUCT.md`](../PRODUCT.md): see the APIs of a workload, see its external services, and mock them, safely in
  production. The mesh exists only to make this safe.
- The code of the application never changes.
- An HTTP or gRPC call without a recording gets an error in `mock` (`599`). It never reaches the real service silently.
- Pods always start (#635): the webhook fails open. A pod without a sidecar makes real calls, and a metric counts it.
- A database without TLS stays real in `mock` by default. `tcp: refuse` closes it.
- The stable v1 has a secure mesh: workload identity, mTLS and authorization policies (2026-12-24). This replaces the
  decision "no mTLS in v1". The order of the work is in [`PRODUCT.md`](../PRODUCT.md). The beta has no mTLS: say it clearly
  in each comparison with another mesh, until it is delivered.
- Six answers for the secure mesh (2026-12-24). The contract is `docs/SPEC.md` §7.13, and the order of the work is in
  [`mesh-security.md`](../design/mesh-security.md):
  1. After a normal install, the encryption is on in the mode `permissive`, which also accepts plain traffic.
  2. The controller can read the list of pods, and asks for their metadata only.
  3. When the controller is down, a new pod starts, but it is not ready until it has a certificate. This narrows #635.
  4. StatefulSets are part of v1, for the encryption and the access rules first.
  5. A StatefulSet joins the mesh only with the label `mimic.platform.io/inject: mesh` in its pod template. The reason:
     behind the sidecar, a database sees each client with the address of its own pod.
  6. Each application has its own identity, a SPIFFE ID that the controller of mimic signs. The name comes from the
     Deployment or the Argo Rollout, or from a label. Kubernetes service accounts are not the scope of mimic. Thus two
     applications with the account `default` have two identities.
- The current released contract has no native mimic trace spans. The maintainer plans optional native proxy spans (#959) for the final V1 target after reviewed SPEC and validation; do not claim they are delivered.
- Planned final V1: controlled egress, bounded JWT and optional Wasm, bounded Guard v0; see [scope addendum](reviews/operator-review-2027-01-01/milestones/V1_SCOPE_ADDENDUM.md). No new runtime behavior until its reviewed SPEC. After V1: multicluster, hybrid VM/Compose discovery and mesh membership, ambient, serverless, agent-to-agent research; general-purpose per-client limits remain unscheduled unless separately approved.
- Retries only for a failure of the proxy or of the connection, never for a `5xx` of the application.
- Docker Compose: one replica of an intercepted service, and one project with its own controller for each developer.
- Virtual machine: a signed archive with systemd units. The installation fails closed.
- No Brotli crate: `br` stays opaque.

**Releases**
- A release needs the go of the maintainer, each time. The go of 2026-12-23 was for `v1.0.0-beta.1.rc.1` only.
- The maintainer pushes the tag. The guard hook refuses it to an agent: do not go around it.
- No open P0 at the final beta. The open ones (#874, #844, #470) do not block a release candidate. The other improvements come in
  bundles.

**Way of working** (since 2026-12-24)
- Short sessions, one for each task, that read the documentation. Not one long session.
- Answer in plain words. All text of the repository is in English.
- Decide technical questions yourself, with the recommended option, and write the reason on the issue. Ask only for a product
  decision, a release, money, or an action that cannot be undone.
- Free tier only: public repository, GitHub-hosted runners, GHCR.
- Act and answer only on issues and comments of `Thaliph` ([`feedback.md`](feedback.md)).
- Claude agents run on Opus 5.6 or Sonnet 5.6. Never 5.5, never Fable. A resumed agent keeps its old model: start a new one.
- At most three agents that write code at the same time, each in its own clone or worktree.
- Claude Code, Antigravity and Codex claim work with `agent:claude`, `agent:gemini` and `agent:codex`, respectively.
  Check the labels, comments and open PRs first. Leave active claims, including `agent:local`, to their owners.
  Post a claim with a distinct session alias, branch, scope and step. Add your label.
  Read the labels and claim comments again before you edit. The first active claim has priority.
  If ownership is unclear, stop and resolve it. Two Codex sessions share a label. The later session must
  leave the first session's label in place. Only the active owner removes its label at closure or handover.
- The documentation for users must be easy for a junior, with a clear warning for each change that mimic makes to a system.

## 4. How a change reaches a user

1. An issue, with a priority `P0` to `P3`.
2. If the behaviour changes: `docs/SPEC.md` first, with a criterion ID. Reserve the ID: two parallel branches took the same
   number many times.
3. A failing test with the name of the criterion, committed red. Then the code.
4. A pull request to `main`, from a branch. No stacked pull requests.
5. One review, with the marker `mimic-review`. A security audit when [`policy.md`](../../.claude/skills/deliver-feature/references/policy.md) asks for it.
6. `bash .claude/skills/deliver-feature/ship.sh <pr>`: green `ci-ok` and an `APPROVE` newer than the head. Routine pull
   requests run compile, tests, chart, fuzz, and security checks; cluster, VM, and Compose e2e suites run on pull requests
   with the `run-e2e` label, on `push` to `main` touching `CHANGELOG.md` (release prep), on workflow/unknown changes,
   and on the weekly and manual CI runs. For documentation, `changes` compares the commands and tables that tests read
   with those at the base of the change. See the log of **Classify the change** for the selected jobs.
7. A release, in this order. Each step needs the one before:
   1. The pull request with the version and the CHANGELOG section. Merge it.
   2. Wait until the CI of `main` is green **on that commit**. The release gates check it.
   3. The dry run: `gh workflow run release.yml --ref main`, about 35 minutes. It must be green on the same commit.
   4. The maintainer pushes the annotated tag on that commit. Later commits on `main` do not matter.
   5. The workflow publishes the images, the chart and the archives, then verifies them. If one job fails for an outside
      reason, use "Re-run failed jobs" within one day. Do not start a new run.
   6. `scripts/publish-wiki.sh` publishes `docs/wiki/` from the tag. Never edit the GitHub wiki by hand.

## 5. The benchmark (#844)

- Compare on Online Boutique, through each gateway: no mesh, mimic (`none` and `discovery`), Istio with sidecars, Istio
  ambient (with and without waypoint), Linkerd. k6 replays the session of a user, with Prometheus and Grafana.
- One command runs everything with no agent, and goes on after an interruption: see `scripts/bench-mesh.sh` in PR #885.
- **State:** the rehearsal of the 7 configurations passed on 2026-12-24 with no help. In a second one, the harness refused by
  itself the steps that a build had disturbed. The PR needs a second review.
- **Guardrails:** nothing else runs on the machine, and one measurement at a time. Stop at about 80 % of the CPU, never above 85 %.
  About 4 repeats, each on a new cluster. Never crash or restart the machine. Tell the maintainer before you start.
- At about 1600 users and more, the CPU frequency of the host was limited. The report must say it.
- The numbers of the rehearsals (`r0`, `r1`, `p1`) are not results. Do not publish them.
