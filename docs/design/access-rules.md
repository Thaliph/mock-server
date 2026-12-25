# Access rules between applications

> Status: **design, 2026-12-25**. Nothing is built or measured. The observable contract is `docs/SPEC.md` §7.14, with the
> criteria §12.59 (`AZP-01` to `AZP-35`), the items (§7.14) of §11.1 and the rows F-19 to F-21 of §11.2. The threats are T-33 to
> T-37 and D-28 and D-29 of `docs/security/THREAT_MODEL.md`. The spec is the source of truth. If this page and the spec do not
> agree, the spec is correct.

## Contents

1. Goal and scope
2. Decisions
3. Data flow
4. Crates and code to reuse
5. Kubernetes objects and configuration
6. Threat model
7. Delivery steps
8. Later

## 1. Goal and scope

The owner of an application says which applications can call it, and on which ports, methods and paths. The sidecar of the called
pod refuses the other calls. First, the owner can see what the rules would refuse, with no effect on the traffic. No application
changes.

This is the item 4 of the stable v1 (`docs/PRODUCT.md`). It uses the application identity and the encryption of
[`mesh-security.md`](mesh-security.md): without a certificate, a caller has no name that a receiver can check.

## 2. Decisions

The table gives the recommended options, taken on 2026-12-25. The maintainer can change each one before its step.

| # | Decision | Reason | Rejected alternatives |
|---|---|---|---|
| 1 | A new resource, `MimicAccessPolicy` | Several policies of one application must add up. The oldest `MimicConfig` wins as a whole, so a second one would lose its rules with no refusal. A security team also needs a separate RBAC right | A field of `MimicConfig`: an invalid config goes back to the defaults, thus to no rule |
| 2 | A rule can only permit | The order never matters, and a missing rule closes. A path that two parsers read in two ways cannot pass a permission by accident | Rules that refuse: each new spelling of a path is a hole |
| 3 | An application that no policy selects accepts each call | An upgrade changes nothing. The target `*` gives a closed namespace in one policy | Closed by default for the cluster: each install breaks each application |
| 4 | `mode` is required and has no default | With the default `report`, a user believes that the application is protected. With `enforce`, a first try stops the traffic | A default |
| 5 | The mode is in each policy, and the reported policies make a set of their own | The user tests a smaller permission beside the one in force | One mode for the application: no test of a change. A union of the two sets: it can never show a new refusal when an enforced set exists |
| 6 | The target and the callers are applications, not Deployments | It is the name in the certificate. A Deployment, a Rollout and a StatefulSet work in the same way | `targetRefs` to a workload: two words for one thing, and a label can give the application another name |
| 7 | An enforced set also refuses the clients with no identity. `type: Plain` permits them | Otherwise, a caller without a sidecar passes each rule | Rules only in `strict`: many clusters keep `permissive` for Prometheus and an ingress |
| 8 | The receiver decides, not the caller | An app can bypass its own sidecar, not that of another pod | A check in the caller: easy to avoid |
| 9 | No permission for an application to call itself | One rule with no exception. The report shows the replicas that call each other | An implicit permission: a wrong label then gives access |
| 10 | The sets are in the view of the called pod, with a new format 3 | One pull and one file give the rules and the mode together. The format says if the sidecar can enforce | A route of its own: one more held request for each pod. A field of format 2: an older sidecar refuses the whole view, or ignores the rules with no sign |
| 11 | A connection with a rule for its port only is not inspected | Databases work, and HTTP keeps its bytes | Inspect each connection: more cost and more refusals for no gain |
| 12 | Before it knows its rules, a sidecar serves nothing and is not ready | A restart must not open an application | Open until the first view: an attacker restarts the pod |
| 13 | A change closes the open tunnels that are now refused | A database connection can live for weeks | Wait for the end of the connection: a removed permission has no effect |

The words of the rules follow Istio and Linkerd where the meaning is equal: permissions that add up, and a trial with no effect on
the traffic ([Istio dry run](https://istio.io/latest/docs/tasks/security/authorization/authz-dry-run/),
[Linkerd policy](https://linkerd.io/2/reference/authorization-policy)). Gateway API has no stable resource for this need.

**A rule for the format.** The API server removes a field that the schema does not know. For an access rule, a condition that is
removed makes the rule wider, and the user sees nothing. The cause can be a typing error, or a new field with an older version. Thus the
schema keeps unknown fields, and the controller refuses the object. An enforced policy that is refused still closes: it permits
nothing. The controller does not use the last valid version. That version is only in the memory of one replica, and it can be a `report` one.

## 3. Data flow

```
 1 user         MimicAccessPolicy ──▶ API server (schema, CEL)
 2 controller   watch ──▶ selection ──▶ enforced set + reported set of each application
 3 sidecar  ──▶ controller   GET …/mesh?format=3 ──▶ pod cache ──▶ application ──▶ its two sets
 4 receiver     handshake (§7.13) ──▶ client = application of the certificate, or plain
 5 receiver     client + port ──▶ refuse, permit, or per-request (method + path) ──▶ app
 6 sidecar  ──▶ controller   header Mimic-Mesh-Access ──▶ Valkey ──▶ GET /v1/mesh/access, conditions
```

The step 5 runs before the load marker and the admission contract. In the caller, nothing changes: the refusal is an answer that it
gives to its app.

## 4. Crates and code to reuse

| Crate | New part | Code to reuse |
|---|---|---|
| `mimic-core` | `mesh::access`: the sets, the selection, the two decisions, the digest. No I/O. `mesh::view`: format 3 | `mesh/route.rs` for the match of a method and a path. `gateway::edge` for the ambiguous paths. `mesh/admission.rs` and `mesh/refusal.rs` for the refusal. `mesh/reason.rs`. `log_limit.rs` |
| `mimic-controller` | The watch, the status, the header, `GET /v1/mesh/access` | `mesh/watch.rs`, `mesh/hub.rs`, `mesh/status.rs` |
| `mimic-sidecar` | The decision in the receiver, the access line, the metrics | `http1.rs` and `h2.rs` (the hold of a head), `refuse.rs`, `mesh/head.rs` of the core for the strict read of a head |
| `mimic-load` | The reason `access-denied` | The list of refusal reasons |

The decision for a connection gives the list of the rules that hold for the client and the port. A request then reads this list
only. Thus the cost of a request does not depend on the other callers.

## 5. Kubernetes objects and configuration

| Object | Change |
|---|---|
| CRD `mimicaccesspolicies.mimic.platform.io` | New, `v1alpha1`, a template of the chart, only with `mesh.enabled`, kept on uninstall |
| ClusterRole of the controller | `get`, `list`, `watch` on `mimicaccesspolicies`, `patch` on `mimicaccesspolicies/status`. Only with `mesh.enabled` |
| Valkey | One hash for each namespace, `mimic:v1:{<ns>}:mesh-access` |

There is no new variable and no new chart value. The times and the limits are constants: each variable would be one more way to make the
rules weak. The controller gives nobody the right to write a policy. The administrator of the cluster does.

## 6. Threat model

**Untrusted inputs:** the first bytes, the heads and the certificate of each client; the policies, which a user of a namespace
writes; the header `Mimic-Mesh-Access`. **Secrets:** none is new.

| Attacker | Gain without the rules | Protection | What stays |
|---|---|---|---|
| In a pod, calls an application that it does not need | Each call is accepted | The receiver refuses it (AZP-01, AZP-19, AZP-20) | It can do what its own application is permitted to do |
| In a pod, bypasses its sidecar | — | It is a plain client (AZP-19) | A rule with `Plain` also permits it |
| In a permitted application, hides a path or a second request | — | Ambiguous paths hold for no path rule, and strict heads (AZP-03, AZP-21, AZP-22, AZP-35) | An app that decodes a path two times, or reads the path in a header |
| In the namespace, writes policies | — | RBAC. A policy never leaves its namespace (AZP-05) | It opens or closes each application of its namespace |
| Stops the controller, or restarts a pod | — | The last sets stay, and an unknown set serves nothing (AZP-14, AZP-15) | A removed permission does not arrive during an outage |
| Sends many refused calls, or writes large policies | — | A refusal reaches no app and takes no slot. Bounds, and limited log lines (AZP-06, AZP-24, AZP-29) | The CPU of the sidecar |

**Security review triggers** of `policy.md`: authentication and namespace isolation (steps 1, 4, 6, 7, 8, 9); a parser of untrusted bytes and
resource limits (steps 2, 3, 8). Each of these steps needs a `security-auditor` pass before its merge.

## 7. Delivery steps

Each step is one pull request. They start after the step 19 of [`mesh-security.md`](mesh-security.md) §14. The steps 1 and 2 are
pure code, so they can start before. Four rules give the order:

1. The report is complete before the first refusal exists.
2. The chart renders the CRD in the step 4. No release has the step 4 without the step 5. Thus each accepted policy has a report and a true
   condition `Applied`. If the step "Prepare" of the stable custom resources (§7.16 of the specification) is on `main` before the step 4,
   the CRD also lists `v1` with `served: false`.
3. The CRD refuses `enforce` until the step 11, when each refusal of §7.14 is delivered.
4. A sidecar of the steps 5 to 9 sends `enforces=0`. The step 10 changes it to `1`. Thus a pod that did not restart after the step 11 does not
   count as protected.

| Step | Work | Criteria |
|---|---|---|
| 1 | `mesh::access` in `mimic-core`: the sets, the two decisions, the selection | AZP-01 to AZP-06 |
| 2 | View format 3 in `mimic-core`, with its fuzz target | AZP-11 |
| 3 | The sidecar reads format 3 and decides for the reported set: the access line, the metrics | AZP-14 (all but the refused call), AZP-16, AZP-29 (report) |
| 4 | The CRD with `report` only, its RBAC, the watch, format 3 in the controller, the condition `Accepted` | AZP-07, AZP-08, AZP-09, AZP-10, AZP-12, AZP-13, AZP-28 (`Accepted`) |
| 5 | The header, its store, `GET /v1/mesh/access`, the condition `Applied` | AZP-27, AZP-28 |
| 6 | The unknown rules and the readiness. The waits after `off` | AZP-15, AZP-18 (the clock and the counts) |
| 7 | The enforced set for a connection, with the reason `access-denied` | AZP-14 and AZP-18 (refusals), AZP-17, AZP-19, AZP-20 (the row of `Reason`) |
| 8 | The enforced set for a request: the `403`, the strict heads, the upgrades, the order with the load marker and the admission | AZP-20, AZP-21, AZP-22, AZP-24, AZP-29 (refusals), AZP-35 |
| 9 | The change of a set on open connections | AZP-23 |
| 10 | The caller and the load generator. `enforces=1` | AZP-25, AZP-26, AZP-27 (`enforces`) |
| 11 | The CRD accepts `enforce`. The e2e tests | AZP-07 (`enforce`), AZP-09 (removed), AZP-30, AZP-31 |
| 12 | The upgrade and return test, the benchmark, the user page | AZP-32, AZP-33, AZP-34 |

## 8. Later

These subjects are not in v1. The format has a place for each one:

- a policy that mimic proposes from the calls that it observed. The caller in the access lines and in the metrics is the first part;
- rules for the gateway: limits for each client, and JWT checks;
- a policy for the whole cluster, which a namespace cannot make weaker;
- the identity of an external workload on a virtual machine.
