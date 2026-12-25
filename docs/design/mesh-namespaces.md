# Calls between namespaces in the mesh by default

> Status: **design, 2026-12-25**. Nothing is built and nothing is measured. The observable contract is `docs/SPEC.md` §7.15, with
> the variables of §10.2, the items (§7.15) of §11.1, the rows F-22 to F-24 of §11.2, and the criteria §12.60 (`XNS-01` to
> `XNS-24`). The threats are T-41 to T-45, D-30 and D-31 of `docs/security/THREAT_MODEL.md`. If this page and the spec do not
> agree, the spec is correct.

## 1. Goal

A call to a Service of another namespace must be in the mesh with no configuration: balanced, retried and encrypted. Today, the
caller must declare the Service in `MimicConfig.spec.destinations`, and the other namespace must consent with a
`ReferenceGrant`. Without the two objects, the call goes to the ClusterIP as plain traffic. When a workload becomes `strict`
(§7.13), it refuses this traffic. Thus `strict` is not practical for a cluster before this work.

## 2. Decisions

**To confirm by the maintainer:** the decision 1, before the step 7 of §6. It changes the rule that a namespace shares nothing without its consent.

| # | Decision | Reason | Rejected alternatives |
|---|---|---|---|
| 1 | **To confirm.** Each namespace is open. An administrator closes some with `mesh.closedNamespaces`, or all with `mesh.scope: namespace` | It is the only choice that needs no work from the user | A label on each namespace that opens it: the call stays plain until somebody adds it. A label that closes it: the controller needs a new watch and a new right on namespaces |
| 2 | The sidecar asks for the addresses that its app calls | The cost follows the real calls. A pod gets only the Services that it uses | Each Service of the cluster in each view: see §3. A list for each Deployment in the controller: it needs shared state, and two replicas would disagree |
| 3 | The question is a header on the pull of the view, and the answer is a part of the view | One channel, one parser, one saved file. A change of the answer reaches the sidecar as each change of the view does | A new route for each address: a second cache, with its own expiry and its own failure rules |
| 4 | The view gives the prefixes of the cluster (`ranges`) | A call outside these prefixes never waits and never asks. The list is small and almost never changes | A question for each address: the controller would see and delay each external call. The object `ServiceCIDR`: it does not give the addresses of pods |
| 5 | In an encrypting mode, the first connection waits for the answer | Otherwise the first call is plain, and `strict` refuses it. A long connection would stay plain for its life | No wait: simple, but not safe |
| 6 | With no answer, `permissive` sends plain and `strict` fails | It is the meaning of the two modes. The address can also be a machine outside the mesh | A failure in the two modes: an outage of the controller would stop calls that work today |
| 7 | A sidecar sends the header, and only then gets the new fields | An older sidecar refuses unknown fields. Thus no view format 3 is necessary | Format 3: one more format to keep |
| 8 | `HTTPRoute` backends keep their `ReferenceGrant` | The Gateway API requires it | — |
| 9 | No field of a custom resource changes | `spec.destinations` stays useful: it removes the wait, and it opens a Service of a closed namespace together with a grant | A new field for the scope of one workload: no user asked for it |
| 10 | The namespaces that the webhook excludes are closed, and `default/kubernetes` is not shared | No pod there has a sidecar. The call to the API server must not change | — |

## 3. Why not each Service in each view

This is the default of Istio, and it needs no question and no wait. The cost is the problem. Today, a view is one JSON document, and
each change sends the whole document. With each Service in it, each new pod of the cluster changes the view of each sidecar.

An estimate, not a measure: 500 Services with 3 endpoints give about 300 KB for each view, or about 30 KB with gzip. A rollout
changes the view up to one time each second. With 1500 sidecars, one replica then sends about 45 MB each second. The bounds of
§7.9 (1024 Services, 10 000 endpoints) would also leave Services out in a large cluster, and their traffic would be plain.

With the asked addresses, a rollout reaches the namespace of the Service that changes and the pods that asked for it. The price is
one view for each different list. An example is 2000 pods with 2000 lists and views of 36 KB: they need 72 MB, above the 64 MiB
of the cache, so the controller builds some views again. Pods of one Deployment often have one list, but not always. XNS-21 must
measure the two cases before the default changes.

## 4. Data flow

```
1 app      ──▶ sidecar      connect 10.96.4.4:80, not in the view, in `ranges`
2 sidecar  ──▶ controller   GET …/mesh?format=2   Mimic-Mesh-Destinations: 10.96.4.4
3 controller                address ──▶ Service risk/scoring ──▶ shared with shop? ──▶ the view of shop + this Service
4 controller ─▶ sidecar     200, "asked":{"10.96.4.4":{"result":"service"}}
5 sidecar  ──▶ pod          the common dial of §7.13: a mesh connection to a pod of risk/scoring
6 the sidecar keeps the address in its list: each change of this Service gives a new view
```

| Crate | Change | Code to reuse |
|---|---|---|
| `mimic-core` | `mesh::policy::consents` takes the scope and the closed namespaces. `mesh::view::build` takes the list. New: `ranges`, `asked`, and the parser of the header | `Lookup`, `Fit::add`, the join of §7.13. `mock/relayed.rs` for a header with a list of addresses |
| `mimic-controller` | The two variables. The header on the mesh route. The hub (§5) | `mesh/hub.rs`, `sidecar_api/mesh.rs` |
| `mimic-sidecar` | The list of addresses, the end of the held request, the wait in the dial, the saved list | `mesh/follow.rs` `Follower`, `mesh/mod.rs` `scope`, the common dial |

No Kubernetes object, no RBAC rule and no port is new. The controller already watches each Service and EndpointSlice of the cluster.

## 5. The hub

Three facts of `crates/mimic-controller/src/mesh/hub.rs` and `crates/mimic-core/src/mesh/view.rs` are important:

- The cache key is the namespace, the mode and the winning config. The list joins this key. Pods with one list share one view.
- `build` makes its lookup tables and compiles each route of the cluster for each view. With one view for each list, this cost
  comes many more times. The tables, the compiled routes and an index from address to Service must be made one time for each
  publication.
- Each publication makes each cached view old, because the slot holds the epoch. A view must be built again only when one of its
  inputs changed. The build thus records the namespaces that it read, and the publication gives a version to each namespace. For
  an asked address, the hub compares the result of the index too, because a new namespace can take the address.
  `ranges` is in each of these views, so a change of `ranges` makes each one old.

XNS-18 tests the number of builds.

## 6. Order with the encryption work

**The encryption comes first.** §7.13 and this design change the same code: `mesh::view`, the hub, the pull and the dial.

| Step here | Work | Criteria | Must come after | Must come before |
|---|---|---|---|---|
| 1 | The consent function, the two variables with `cluster` refused, `ResolvedRefs`, the map | XNS-01, XNS-02 (consent), XNS-03, XNS-20 (render) | — | — |
| 2 | The hub: shared tables, and builds by namespace. No change of behaviour | XNS-18 (without the list) | step 11 of §7.13 | — |
| 3 | `ranges`, `asked`, the parser of the header, and the mesh route | XNS-02, XNS-04 to XNS-09, XNS-18 | step 11 of §7.13, and the step 2 | — |
| 4 | The sidecar: the list, the pull, the saved list, and the mode `off` | XNS-12, XNS-14 | step 12 of §7.13, and the step 3 | — |
| 5 | The common dial: the wait and the results | XNS-10, XNS-11, XNS-13, XNS-15 to XNS-17 | step 15 of §7.13, and the step 4 | — |
| 6 | `cluster` is permitted: metrics, e2e, benchmark | XNS-19, XNS-20 (kind), XNS-21, XNS-24 | step 19 of §7.13 | — |
| 7 | The default `cluster`, the user pages and the release notes | XNS-22, XNS-23 | the step 6, and step 23 of §7.13 (StatefulSets) for XNS-23 | step 25 of §7.13, or in the same release |

- The step 1 can start now. It must not run at the same time as the step 11 of §7.13, because the two change `mesh::view` and
  `mesh::policy`.
- The step 7 and the step 25 of §7.13 are in one release. Then a user sees one change of the default behaviour, not two.
- The authorization policies do not depend on this work. A receiver reads the namespace of the caller in its certificate, not in
  a view.

**Security review triggers** of `policy.md`: namespace isolation (steps 1 and 3), a parser of untrusted bytes and resource limits
(steps 2 to 4), and the selection of the destination (steps 3 to 5). Each of these steps needs a `security-auditor` pass.

### What each state gives

The table is for a call to another namespace, to an address that is not in the view. The own namespace follows §7.13 only.

| The sidecar has | `off` | `permissive` | `strict` |
|---|---|---|---|
| No answer yet | plain, no wait | wait, then plain | wait, then fail |
| `service`, `pod` with applications, fresh or stale | plain | mesh connection to each marked pod | mesh connection |
| `pod`, pending port | plain | wait, then fail | wait, then fail |
| `pod`, strict port that is unmarked | plain | refused | refused |
| `pod` with no item for the port, or `none`, fresh or stale | plain | plain | plain (limit of §11.1) |
| `conflict` | plain | fail | fail |
| `left-out`, or a full list | plain | plain | fail |
| An address outside `ranges`: a new range, or left out by a bound | plain | plain | plain (limits of §11.1) |
| A view without `ranges`, after one with it | §7.9 | the last answers stay | the last answers stay |

## 7. Threat model

| Attacker | Gain | Protection | What stays |
|---|---|---|---|
| A pod that reads the other namespaces | The names, addresses, policies and routes of the open namespaces | The token, the rate limit, closed namespaces (XNS-02, XNS-08) | Open namespaces are readable |
| A writer of EndpointSlices in an open namespace | Failed direct calls of other namespaces | The own namespace wins, up to 8 applications are accepted, 16 prefixes for one namespace, never plain (XNS-05, XNS-06, XNS-13) | It can stop the direct calls to an address |
| A pod that sends many lists | CPU of the controller | 256 addresses, the rate limit, the bounds of the cache (XNS-08, XNS-18) | The CPU of its rate limit |
| A network attacker that blocks the controller | Plain traffic | The wait, the saved answers, `strict` (XNS-10, XNS-11, XNS-16) | In `permissive`, a new address gets plain traffic. An old answer `none` can be wrong |
| A writer of a `MimicConfig` in one namespace | Faults for callers of other namespaces | Its own Services only (XNS-04) | The callers see these faults |

## 8. Open points

- No number of §3 is measured. XNS-21 gives them, and can change the bounds of 256 addresses and of 10 min.
- A scraper with a sidecar that calls pod addresses can fill its list. The user page must tell how to run it without a sidecar.
