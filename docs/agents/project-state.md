# State of the project and decisions of the maintainer

Read this page after [`AGENTS.md`](../../AGENTS.md). It replaces the memory of the long session that built mimic from
2026-10-31 to 2026-12-24. Correct it in the pull request that makes a line wrong. GitHub is the truth for the state of an
issue or a pull request: check it before you act.

## 1. Where we are (2026-12-24)

mimic is feature complete for its first beta. It runs in three places:

| Place | What works | Start here |
|---|---|---|
| Kubernetes, with the Helm chart | Discovery, mock, load tests, mesh, gateway | [Install](../wiki/Install.md), [Quick start](../wiki/Quick-start.md) |
| A Linux virtual machine, with systemd | The sidecar. The controller stays in a cluster | [VM](../wiki/VM.md) |
| Docker Compose on a laptop | Discovery and mock, with no cluster | [Docker Compose](../wiki/Docker-Compose.md) |

**The release `v1.0.0-beta.1.rc.1`** is prepared: its commit is `1421edfd` (#903). The handover
[`874-release-rc--2026-12-24.md`](handovers/874-release-rc--2026-12-24.md) gives the last steps. To know if it is out:
`gh release view v1.0.0-beta.1.rc.1 --repo Thaliph/mock-server`.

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
| 3 | v1, one change at a time | See "v1" in section 3 | The safety bugs #900, #890 and #865 are in `main` (#909). Next: the identity of each service |
| 5 | Two Trivy exceptions end on 2026-12-31 | #808 (P1) | CVE-2026-38754 and CVE-2026-124747 |
| 6 | Benchmark against Istio and Linkerd | #844, PR #885 | Needs a machine with no other load for several hours. See section 5 |
| 7 | Prove that application traces cross mimic | #876 (P1) | No test proves it today |
| 8 | Final guided test of the mesh by the maintainer | #470 | All its items are closed |
| 9 | Shorter and more independent e2e suites | #875 (P1) | |
| 10 | The other P1 to P3 issues, in one bundle | labels `P1`, `P2`, `P3` | Not one release for each |

Not scheduled: the security guard (#581), the egress gateway (#877), many clusters, SaaS and serverless members of the mesh.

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
- No traces in v1. Until a release has mTLS, say clearly in each comparison with another mesh that mimic has none.
- An external sidecar (VM, Docker Compose) starts without a controller, also when it does not know its mode (2026-12-24,
  #900). On a first start, a call can leave before the first answer of the controller.
- Retries only for a failure of the proxy or of the connection, never for a `5xx` of the application.
- Docker Compose: one replica of an intercepted service, and one project with its own controller for each developer.
- Virtual machine: a signed archive with systemd units. The installation fails closed.
- No Brotli crate: `br` stays opaque.

**v1** (2026-12-24; it replaces "no mTLS in v1")
- One change at a time, each with its tests first and its own pull request, in this order:
  1. The safety bugs #900, #890 and #865: done.
  2. An identity for each service: a short-lived certificate for its Kubernetes service account.
  3. mTLS between the pods of mimic, first with plain and encrypted traffic, then a strict mode.
  4. Access rules, by identity, then by method and path, with a mode that only reports.
  5. Calls between namespaces, in the mesh by default.
  6. Rate limits for each client. They need the identity.
  7. Control of the outgoing calls, with an allow list in the sidecar. The egress gateway (#877) stays after v1.
  8. The preference for the same zone, HTTP/2 over TLS on the gateway (#816), redirects, the proof of the traces (#876),
     the frozen configuration format, then the benchmark (#844), measured again with mTLS.
- After v1: many clusters, virtual machines in the mesh, a mesh without sidecar, JWT checks, the trace spans of mimic.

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
- The documentation for users must be easy for a junior, with a clear warning for each change that mimic makes to a system.

## 4. How a change reaches a user

1. An issue, with a priority `P0` to `P3`.
2. If the behaviour changes: `docs/SPEC.md` first, with a criterion ID. Reserve the ID: two parallel branches took the same
   number many times.
3. A failing test with the name of the criterion, committed red. Then the code.
4. A pull request to `main`, from a branch. No stacked pull requests.
5. One review, with the marker `mimic-review`. A security audit when [`policy.md`](../../.claude/skills/deliver-feature/references/policy.md) asks for it.
6. `bash .claude/skills/deliver-feature/ship.sh <pr>`: green `ci-ok` and an `APPROVE` newer than the head. CI takes about 35 minutes.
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
