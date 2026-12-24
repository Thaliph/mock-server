# Mesh security: workload identity and mTLS

> Status: **design, 2026-12-24**. Step 1 of §14 is built. No process uses it yet, and nothing is measured. The
> observable contract is `docs/SPEC.md` §7.13, with the variables of §10.2 and §10.3, the items (§7.13) of §11.1, the
> rows F-16 to F-18 of §11.2, and the criteria §12.53 to §12.56 (`MTL-01` to `MTL-55`, `STS-01` to `STS-07`).
> The threats are T-27 to T-32 and D-24 to D-27 of `docs/security/THREAT_MODEL.md`. The spec is the source of truth. If
> this page and the spec do not agree, the spec is correct.

## Contents

1. Goal and scope
2. Decisions
3. What the code does today
4. Data flow
5. Certificates and the authority
6. Marks and view format 2
7. The common dial
8. The receiver
9. Modes and failures
10. StatefulSets
11. Kubernetes objects, RBAC and configuration
12. Metrics and log lines
13. Threat model
14. Delivery steps

## 1. Goal and scope

Each meshed pod gets an identity that Kubernetes proves. The sidecars encrypt the traffic between meshed pods, with a
certificate on both sides. No application changes.

**Not in this design:**

- authorization policies. They use this identity, and need a design of their own;
- calls between namespaces by default. They need a design of their own, before strict mode is recommended for a cluster;
- virtual machines, Docker Compose and many clusters. They stay outside the mesh in v1.

## 2. Decisions

The maintainer approved the first four and the decision 14 on 2026-12-24.

| # | Decision | Reason | Rejected alternatives |
|---|---|---|---|
| 1 | The default mode is `permissive` | Users get encryption with no configuration, and pods without a sidecar still work | `off`: most users never change it. `strict`: it stops each caller without a sidecar |
| 2 | The controller watches pods, and asks for metadata only | It must know which pods can receive mesh connections, and with which account | Labels in the EndpointSlice: Kubernetes does not copy them. Each sidecar tells its identity: a pod could lie |
| 3 | A new pod is not ready without a certificate | Otherwise its callers fail, or go back to plain. This narrows the rule of #635 | The pod waits before it starts its app: a longer stop. No wait: failed calls at each start |
| 4 | StatefulSets are in v1, for the encryption and the access rules first | Databases and queues often run as StatefulSets | Deployments only: their traffic stays plain |
| 5 | The identity is the service account, as a SPIFFE ID | Kubernetes checks it in the `TokenReview` | The Deployment name: a user of the namespace can fake it |
| 6 | A separate mesh authority | A leak of the seed of §5 or of the webhook CA does not break the mesh, and the reverse | One root from the seed: applications trust that root. An external authority (SPIRE, cert-manager): one more system to operate |
| 7 | The request holds a public key, not a CSR | The controller decides each field. There is less to parse | A CSR: an untrusted parser and fields to ignore |
| 8 | Mesh connections use the port of the app, with the ALPN `mimic-mesh/1` | A NetworkPolicy that opens only this port still works | A separate port, as other meshes have: simpler to detect, but it breaks these policies |
| 9 | The caller knows in advance which pods accept mesh connections | A failed handshake is then an error, never a reason to send plain | Try TLS, then plain: an attacker who blocks TLS gets the plain traffic |
| 10 | Only an explicit `off` stops the encryption | Silence of the controller is not a permission | `404` or a stale view as `off`: an attacker who stops the controller gets the plain traffic |
| 11 | The change to `off` is ordered by a delay of 120 s in the caller | Each sidecar can do it alone, with no state in the controller | An order from the controller: it needs the state of each pod, thus Valkey |
| 12 | `off` is a cluster value only. It wins over each `MimicConfig` | The return to an older version needs one switch. A strict receiver with callers in `off` would refuse each call | `off` for one workload: a namespace user could make it weaker |
| 13 | The change of the authority is manual, and no second authority appears by itself | A second authority splits the mesh into two parts that refuse each other | An automatic change: more code and more state before the first real use |
| 14 | A StatefulSet joins the mesh only with the new label value `mesh` in its pod template | Behind the sidecar, a database sees each client with the address of its own pod (§10) | The injection by the labels of a Deployment (§10) |
| 15 | The receivers ship before the marks. Chart and controller refuse a mode that is not complete | A mark says "this pod accepts mesh connections". It must be true for each version that writes it | A mark with a version for each part: one more state to test |
| 16 | An address that the controller cannot join yet is `pending`, and gets no plain traffic | A late watch must not make a marked pod look unmarked | Leave the endpoint out: the port then looks empty or unmarked, and the ClusterIP gets plain traffic |
| 17 | The status is one header on the pull of the view | One more header, with no new route, no new budget and no body to parse. `Mimic-Relayed` is the precedent | A route `POST /v1/mesh/status`: one more request for each pod and minute |
| 18 | The record of the authority is an annotation on the Secret of the TLS seed | That Secret exists with each configuration, and the controller already writes it by name | A ConfigMap: one more object and one more RBAC rule |

Libraries: `rustls`, `ring` and `rcgen`, which the workspace already uses. No new external crate is necessary. `rustls-webpki`
0.103.16, pinned in `Cargo.lock`, checks the chain and the validity. The rest is new code, on the two sides, for three reasons:

- `valid_uri_names` gives the URI entries only. It does not show a DNS name or an address beside the URI. The check thus
  reads the whole SAN with `x509-parser`, which the workspace already uses.
- A certificate with no extended key usage passes the check of `serverAuth` and of `clientAuth`. The new code refuses it.
- The path length of a root is not read. The check thus gives no intermediate certificate to `webpki`.

## 3. What the code does today

These facts were read in the code on 2026-12-24. Each one forces a part of the design.

| Fact | Where (`crates/`) | Effect on the design |
|---|---|---|
| A stale view gives no backend, and the connection goes to the ClusterIP | `mimic-sidecar/src/mesh/mod.rs` `route`, `mesh/dial.rs` `dial_with` | "Stale for the balancing" and "identity known" become two facts |
| Four cases skip the pod selection: a silent client, a first `Upgrade` or `CONNECT`, an incomplete prefix, and 16 KiB with no decision | `mimic-sidecar/src/connection.rs` `mesh_first` | One common dial below the routing |
| The planner goes back to the ClusterIP when each try failed to connect | `mimic-core/src/mesh/retry.rs` `next_unejected_with` | This try is a mesh connection, or does not exist |
| The startup probe of the sidecar is `/readyz` | `mimic-core/src/inject.rs` | The certificate gets another path, or the app does not start |
| The converter of EndpointSlices drops `targetRef` | `mimic-controller/src/mesh/convert.rs` | The input keeps it, to join the pod |
| `synced` waits for each watch before the first view | `mimic-controller/src/mesh/hub.rs` | The pods join this list |
| An empty seed Secret gets a new seed | `mimic-controller/src/tls_ca.rs` `reconcile` | The mesh authority must not copy this rule |
| Each replica reads the seed every 60 s | same, `RECHECK` | Two replicas can disagree for 60 s: each phase of a change must permit it |
| `rustls` is built with TLS 1.2 | `Cargo.toml` of the crates | The mesh configurations name TLS 1.3 only |
| The views refuse unknown fields | `mimic-core/src/mesh/view.rs` | A new format, not a new field |
| Only pods of a Deployment are injected, and the sidecar API checks the pod name only | `mimic-core/src/inject.rs`, `identity.rs` | A new rule for StatefulSets (§10) |
| `OUTPUT` returns the connections of UID 1337. A connection of the sidecar to its own pod thus goes to the app, not to the receiver | `mimic-core/src/redirect.rs` `rules` | The own pod gets plain traffic, on the local interface |
| The chart renders `<release>-tls-ca` with each configuration. The controller reads it, then replaces the whole object that it read, so an annotation stays | `webhook.yaml`, `mimic-controller/src/tls_ca.rs` `reconcile` | The record can be an annotation on it |
| The webhook does not read `MimicConfig` | `mimic-controller/src/webhook.rs` | The start value is the chart value first |
| An unknown value of the label `mimic.platform.io/inject` counts as no label | `mimic-core/src/inject.rs` `decide` | The new value `mesh` is safe with an older version |

Two facts come from Kubernetes. An update of `pods/status` can change labels and annotations. The API server copies the
metadata of a binding to the pod. The admission policy of the marks thus covers these two paths too.

## 4. Data flow

```
 1 webhook      pod CREATE ──▶ sidecar + marks (label mesh-tls, annotation service-account)
 2 policy       the marks match the pod, and never change
 3 sidecar  ──▶ controller   POST /v1/mesh/certificate {public_key}   (token of the pod)
 4 controller ─▶ API server  TokenReview ──▶ namespace + service account ──▶ leaf + roots
 5 controller   pods (metadata) + EndpointSlices ──▶ view format 2: address ──▶ account
 6 caller       app call ──▶ routing ──▶ common dial ──▶ TLS 1.3, ALPN mimic-mesh/1 ──▶ pod, same port
 7 receiver     checks the caller ──▶ decrypts ──▶ detection of §4.1 ──▶ app
 8 sidecar  ──▶ controller   header Mimic-Mesh-Tls on each pull of the view ──▶ Valkey ──▶ GET /v1/mesh/tls
```

The recording is before the encryption on the caller, and after the decryption on the receiver. Thus discovery and mock
do not change.

**Crates.** One new crate, `mimic-mesh-tls`, holds what the processes share. It has no I/O and no HTTP client, and it gets the
time as an input. The sidecar, the gateway role, `mimic-load` and the crate `fuzz` use it.

| Crate | New part | Code to reuse |
|---|---|---|
| `mimic-core` | `mesh::identity` (SPIFFE IDs). `mesh::tls` (the decisions, the mode, the renewal time, the check of the header). `mesh::view` (the join, format 2). `inject` (the patch) | `mock/relayed.rs` for the header. `identity.rs` for the names of pods |
| `mimic-mesh-tls` | The key, the check of the answer, the two `rustls` configurations, the verifier of the SPIFFE name | `mimic-sidecar/src/tls/ca.rs`: `accept` (key, chain, validity), and the verifier around `WebPkiServerVerifier` |
| `mimic-controller` | The authority, the two certificate routes, the route of StatefulSets, the pod watch, the status | `tls_ca.rs`: `manage`, `reconcile`, and `sign_intermediate_for` (check of a P-256 key). `sidecar_api/egress.rs` for the header and its write |
| `mimic-sidecar` | The certificate client, the common dial, the receiver | `tls/ca.rs`: `request_intermediate`, `Backoff`. `mesh/dial.rs`: `dial_with`. `mesh/pool.rs` |
| `mimic-load` | The certificate client | `api.rs`: `call` |

`mimic-core` stays pure. The fuzz crate depends on `mimic-core` only today, so the check of a certificate must not
be in the sidecar.

## 5. Certificates and the authority

| Item | Value |
|---|---|
| Identity | `spiffe://<trust domain>/ns/<namespace>/sa/<service account>`, the only SAN, a URI |
| Key and signature | ECDSA P-256 with SHA-256 |
| Use | One pod, `serverAuth` and `clientAuth`, `CA:FALSE` |
| Lifetime | From 1 h before the issuance to 24 h after it |
| Renewal | At a random time, 7 h to 8 h after the receipt. At least 16 h stay without the controller |
| Private key | In the memory of the process only. A new one for each certificate |
| Root | ECDSA P-256, 10 years, path length 0 |

**Custody.** The Secret `<release>-mesh-ca` holds the signing root, its key and the trusted roots. The chart always renders it with
no data, and with `helm.sh/resource-policy: keep`. Thus `mesh.enabled: false`, a rollback to a chart without this Secret and an
uninstall do not remove the authority.

**Record.** The record answers one question: is a Secret with no data a first install or a loss? Without it, the controller cannot
see the difference. It would create a second authority, and the two parts of the mesh would refuse each other. An annotation on
the same Secret is not sufficient, because a deletion of the Secret also deletes it. The annotation `mimic.platform.io/mesh-roots`
is on the Secret `<release>-tls-ca`. This Secret exists before this feature, and does not depend on `mesh.enabled`. Helm does not
know the annotation, so an upgrade and a rollback keep it. `helm uninstall` removes it, and the next controller writes it again
from the kept authority.

**Read errors.** A `403` or a timeout is not an empty Secret. The controller then keeps its state, and never creates an authority.

**Change.** The operator adds the new root, then signs with it, then removes the old root. `GET /v1/mesh/tls` gives, for each root,
the pods that hold it and that do not. Sidecars get a new root at their next renewal, so the first phase takes up to 8 h. The
second phase takes 24 h and 5 min: the lifetime of a leaf, and a margin for the check of each 60 s of the other replica. A
signing root outside the trusted roots is refused, so an error of order cannot break the mesh.

**Loss.** The controller stops to sign and writes an ERROR. Running sidecars have at least 16 h. The operator restores the
Secret, or empties it, removes the record and restarts each workload.

**Load.** The route uses the rate limits and the `TokenReview` budget that exist. The signature runs outside the threads of
the webhook. The renewals have a random time, so a rollout does not come back as a peak.

## 6. Marks and view format 2

The webhook adds the label `mimic.platform.io/mesh-tls: "1"` and the annotation `mimic.platform.io/service-account`. The
account is an annotation because a label value has at most 63 characters.

The policy `<release>-mesh-marks` makes them immutable. A removal of a mark would cause plain traffic, so it is an attack.
The policy checks the account against `spec.serviceAccountName`, so a pod cannot claim the account of another.

**Warning.** The API server evaluates the match conditions for each pod of the cluster. With `failurePolicy: Fail`, an error in
one condition refuses the pod. A pod can have no labels and no annotations, and the old object does not exist on `CREATE`. Thus
each expression uses `has()` before it reads a map, and reads `oldObject` on `UPDATE` only. The policy excludes the namespaces
that the webhook excludes, so it cannot stop `kube-system`. MTL-36 tests the usual operations on a pod with no metadata.

The controller joins three objects: the EndpointSlice gives the address, its `targetRef` gives the pod, and the metadata of
the pod gives the marks. The view groups the addresses by namespace, because a view can hold Services of another namespace that
consented.

Four rules make the join safe:

- **An unknown pod is pending.** The watch of the pods can be later than the watch of the EndpointSlices. The view then says that
  it does not know the pod, and its port is incomplete. A caller sends nothing to it, and never uses the ClusterIP of this port.
  It uses a marked pod that it knows, or it waits in its connect deadline.
- **A view of format 1 cannot add an unmarked endpoint.** A sidecar that already had format 2 treats a new endpoint as pending.
- **The own namespace wins.** A consented namespace can write an EndpointSlice with any address. It must not change the identity
  of a pod of the caller's namespace. Its entries thus apply to its own Services and to their ports only.
- **A wrong account is a failure, not a leak.** If two pods claim one address, a fixed rule selects one. The worst result is a
  refused handshake.

The watch excludes the pods that ended (`Succeeded`, `Failed`). They keep their object, but Kubernetes can give their address to
another pod.

Format 2 also carries the mode of the caller's workload and the strict Services. The bytes of format 1 do not change, so an
older sidecar works with a newer controller. A newer sidecar with an older controller gets `400`, asks format 1, and keeps the
identities that it knows.

## 7. The common dial

Today, many paths open a connection to a destination by themselves. This design puts one function below all of them. Its inputs
are the original destination, the view, the mode and the certificate. Its output is a plain connection, a mesh connection or a
refusal. The table "Decision" of `docs/SPEC.md` §7.13 is its contract, and MTL-23 tests it as a pure function.

Five consequences are important for a reviewer:

- **A Service port with a marked pod always selects a pod.** This is new for opaque ports, silent clients and WebSocket. A
  Service port with unmarked pods only keeps the behaviour of today, byte for byte.
- **A stale view still selects pods, when one of them is marked.** The other possibility is a mesh connection to the ClusterIP. It
  fails when kube-proxy selects a pod without a sidecar, and each new pod has no sidecar while the controller is down.
- **A port with no endpoint is closed.** The sidecar cannot know what the ClusterIP selects. HTTP already gets `503` today.
- **The own pod gets plain traffic.** The rules of `mimic-init` return the connections of the sidecar, so the receiver never sees
  this connection. The dial recognises it after the connect, because the two ends have the same address. It then sends the bytes
  of the app with no TLS. No byte leaves the pod. This works for two IP families, and needs no variable.
- **In `strict`, no view means no plain traffic.** The dial waits 10 s, then closes. In `permissive`, it does as today.

A caller runs at most 8 handshakes at once to one address, because the receiver accepts at most 16 from one address.

The port 15100 is never encrypted. The redirect rules of the receiver exclude it, so its sidecar never sees that connection.

## 8. The receiver

The receiver reads the first bytes, and decrypts only a ClientHello with the ALPN `mimic-mesh/1`.

- In `off`, it adds no wait. A pod with a server-first app thus works as today until the mode changes.
- In `off` and `permissive`, it keeps the early connect to the app, because a server-first protocol needs it. In `permissive`, it
  holds the first bytes of the app until 100 ms after the accept at the latest. The ClientHello of a caller comes directly after the TCP handshake, so a
  slow network does not change this time.
- In `strict`, it checks the identity first, then connects to the app. A plain client thus never opens a connection to the app.
- A connection takes one of the 256 slots only with a whole ClientHello, and one address takes at most 16. Thus one hostile pod
  cannot stop the handshakes of the others.

After the handshake, the code of §4.1 runs on the decrypted stream. The `503` `connect-failed` of a stopped app goes through it, so
the caller can try another pod.

## 9. Modes and failures

| Mode | A receiver accepts | A caller sends |
|---|---|---|
| `off` | plain and mesh connections | plain |
| `permissive` (default) | plain and mesh connections | mesh connections to marked pods, plain to the others |
| `strict` | mesh connections with a valid identity | as `permissive` |

In `permissive` and `strict`, a caller refuses an unmarked pod of a strict Service.

A `MimicConfig` can make one workload `strict`, and can keep single ports open to plain clients. `mesh.enabled: false` for a
workload stops its routing features only.

**Changes.** In `off`, each sidecar already has a certificate and accepts mesh connections. Thus the change to `permissive` needs
no order between the pods. `GET /v1/mesh/tls` must say `certificates: true` first. `/readyz/mesh` never goes back to `503`, so the
change makes no pod unready. The change to `strict` goes through `permissive`, until `converged` is `true`. If the user goes from `off`
to `strict` directly, the receivers accept plain traffic for 120 s more.

| Situation | Result | Criteria |
|---|---|---|
| The controller is down | The sidecars keep the identities and encrypt. WARN and metric at the first missed renewal | MTL-09, MTL-25, MTL-34 |
| A pod or a sidecar restarts during this time | It is not ready until the controller is back | MTL-11, MTL-12 |
| A handshake fails | A failed connection. Another pod is tried, and never the same pod in plain | MTL-26 |
| Each try failed | One mesh connection to the ClusterIP if each endpoint is marked, else no more try | MTL-26 |
| The Service has no endpoint | HTTP gets `503`. Other traffic is closed | MTL-27 |
| The controller does not know a pod yet | Its address is pending: another marked pod, else a wait, else a failure | MTL-24, MTL-25, MTL-37 |
| A pod calls its own Service | Plain on the local interface | MTL-23, MTL-53 |
| The certificate expired | Calls to marked pods fail with `503` or a reset | MTL-28 |
| A strict sidecar restarts with no view | It stays strict: the strictest of the start value and the saved value. With no saved view, outbound connections close after 10 s | MTL-25, MTL-41, MTL-47 |
| The webhook does not know the `MimicConfig` list yet | The start value is `strict`, or `off` if the chart says `off` | MTL-43 |
| The Secret of the authority is lost | No new certificate, an ERROR, no second authority | MTL-06 |
| The Secret of the authority cannot be read | The controller keeps its state | MTL-06 |
| The webhook CA is lost | The renewals stop. Restart the workloads in less than 16 h | accepted limit, F-18 |
| Two replicas hold two states of the Secret | Each signs with a root that all sidecars trust | MTL-14 |
| Old and new versions run together | Format 2, else format 1. Unmarked pods get plain traffic | MTL-40, MTL-48 |
| Return to an older version | First `off`, then `converged`, then the rollback, then a restart | MTL-48, MTL-54 |
| The webhook failed, and a strict workload has a pod without a sidecar | Callers do not use it, and `enforced` is `false` | MTL-45, MTL-47 |

## 10. StatefulSets

**Scope.** A StatefulSet gets a sidecar for the mesh only. Its mode is always `none`. Discovery, mock, load tests and TLS
interception use the Deployment name as the key of the data, of the roots and of the status. To change that key is a larger
piece of work, and it is not necessary for the encryption. Thus the pod gets no trust bundle, no new variable and no new mount
in its app containers.

**Opt-in.** Today, the webhook skips the pods of a StatefulSet. The maintainer decided on 2026-12-24 that only a label adds them to the
mesh. The reason: behind the sidecar, a database sees each client with the address of its own pod, so its access rules by address
change (§11.1 of the spec). If the namespace label were sufficient, an upgrade would also add a proxy to each database of the
namespace, at the next restart of each pod. This restart can be a node failure at night.

| Option | Result |
|---|---|
| New label value `mimic.platform.io/inject: mesh` in the pod template (**selected**) | The owner of the database decides, after the owner changed the access rules. No template has this value today, so an upgrade adds no proxy. The name also says that only the mesh applies |
| The value `enabled` in the pod template | A template that already has this value is skipped today. It would get a proxy at its next restart |
| Injection by the namespace label, with an opt-out | Full coverage with no work, but a surprise for databases |
| A new namespace label for StatefulSets | One more label and one more webhook rule. Possible later |

A StatefulSet with the value `enabled` stays skipped. The reason `statefulset-needs-mesh-label` in the annotation tells the user what
to do. The page that tells how to add the label gives the warning about the client address first. With an operator, the user writes the
label in the resource of the operator.

**What stays.** A StatefulSet without the label sends and receives plain traffic, and a `strict` receiver refuses its calls.

**Authorisation.** The rule is that of Deployments: the pod name must be `<name>-<ordinal>`, and the namespace comes from the token. A
name such as `pay-24-55555` fits the StatefulSet `pay-24` and the Deployment `pay`. This pod can then use the routes of the two. The
two workloads are in one namespace, which is the trust domain, so the pod gains nothing that its namespace does not have.
A check of the owner by the UID was rejected: it needs the pod cache in each request, and it does not change this trust domain.

**Limit.** The owner reference of a pod is written by users of the namespace. The namespace is the trust domain, as for Deployments
(§11.1 of the spec). The certificate does not depend on it.

## 11. Kubernetes objects, RBAC and configuration

| Object | Change |
|---|---|
| Secret `<release>-mesh-ca` | New, with no data in the chart, always rendered, and kept. The controller has `get` and `update` by name |
| Secret `<release>-tls-ca` | The annotation `mimic.platform.io/mesh-roots`, written by the controller. No new rule |
| ClusterRole of the controller | `list` and `watch` on `pods`. No `get` and no write |
| `ValidatingAdmissionPolicy` `<release>-mesh-marks` and its binding | New. `pods`, `pods/status`, `pods/binding` and `bindings`, `failurePolicy: Fail`, objects with a mark only, not in the excluded namespaces |
| `MutatingWebhookConfiguration` | `/inject/pod` also selects the value `mesh` (StatefulSets) |
| CRD `MimicConfig` | The target `apps/StatefulSet`, `spec.mesh.tls`, the condition `TlsApplied` |
| Gateway Deployment, load Job, their policies | No change |

All of this exists only with `mesh.enabled`, but the Secret `<release>-mesh-ca`, which the chart always renders.

| Chart value | Variable | Read by |
|---|---|---|
| `mesh.tls.mode` | `MIMIC_MESH_TLS` | controller; the webhook gives the start value to the sidecar |
| `mesh.tls.trustDomain` | `MIMIC_MESH_TRUST_DOMAIN` | controller. The other processes read the trust domain in their own certificate |
| — | `MIMIC_MESH_CA_SECRET` | controller |
| — | `MIMIC_WORKLOAD_KIND` | sidecar |

The lifetime, the renewal time, the 100 ms, the 120 s, the 10 s and the limits of handshakes are constants. A variable for them would be
one more way to make the mesh weak.

## 12. Metrics and log lines

`docs/SPEC.md` §9 "Mesh identity and mTLS" gives the full list. An operator needs four of them:

- `mimic_mesh_tls_connections_total{direction,result}`: the share of plain connections;
- `mimic_mesh_tls_failures_total{direction,reason}`: why a mesh connection failed;
- `mimic_mesh_certificate_expiry_timestamp_seconds`: the time that is left. Alert below 12 h;
- `mimic_mesh_ca_ready`: 0 is an incident.

`GET /v1/mesh/tls` tells if the mode is in force, and how many plain connections strict mode would refuse. The user must read it before a change
to `strict`.

## 13. Threat model

**Untrusted inputs:** the first bytes and the certificate of each peer; the body of the two certificate routes; the header `Mimic-Mesh-Tls`; the labels, annotations and
owner references of pods; the EndpointSlices. **Secrets:** the key of the authority, the leaf keys, the pod tokens.

| Attacker | Gain without this design | Protection | What stays |
|---|---|---|---|
| On the network | Reads and changes the traffic between pods | TLS 1.3, a certificate on both sides (MTL-20, MTL-34) | Plain traffic to and from pods without a sidecar |
| On the network, blocks the encryption or the controller | — | A marked pod never gets plain traffic (MTL-23, MTL-25, MTL-26) | Calls fail. In `permissive`, a caller with no view yet sends plain traffic |
| In a pod, claims to be another service | Calls any pod | The identity comes from the checked token (MTL-03, MTL-04) | An app with UID 1337 or `NET_ADMIN` bypasses its sidecar |
| In a compromised sidecar | — | The leaf cannot sign, and is short (MTL-02, MTL-10) | It acts as its account until the pod is deleted, then at most 24 h |
| In a consented namespace, writes an EndpointSlice with an address of another namespace | — | The own namespace wins, and other entries apply to their own Services and ports (MTL-30, MTL-37) | It can make direct calls to other addresses fail |
| In the namespace, can create pods | Takes the traffic of a Service | The marks must match the pod (MTL-36, MTL-37) | It can use each service account of the namespace |
| In the namespace, changes the marks, also through a status or a binding | — | The policy refuses it (MTL-36) | An administrator can remove the policy |
| Takes the address of a stopped pod | Gets its calls | The account must match (MTL-20, MTL-29) | Another pod with the same account is accepted |
| Reads the Secret of the authority, or controls the controller | — | A separate Secret, and no write on pods (MTL-49) | It can make each identity of the mesh |
| Floods the certificate route or the handshakes | — | Rate limits, budgets, 256 slots and 16 for one address (MTL-04, MTL-22) | A slower start for some pods. Sixteen addresses can fill the slots |

**Security review triggers** of `policy.md` that this feature hits:

- authentication, RBAC and namespace isolation: steps 2, 3, 8, 9, 14, 15, 17, 19 and 20;
- injection: steps 8, 17 and 21;
- a parser of untrusted bytes and resource limits: steps 1, 3, 5, 6, 10 and 15;
- the selection of the destination: steps 10 to 14, 16, 17 and 19;
- TLS and trust: steps 1 to 5, 7 and 18.

Each of these steps needs a `security-auditor` pass before its merge.

## 14. Delivery steps

Each step is one pull request with one behaviour, below about 500 changed lines without the tests. Four rules give the order:

1. The receiver is complete before the webhook writes a mark (steps 5 to 7, then step 8). Thus each marked pod accepts mesh
   connections, also in a cluster with sidecars of several versions.
2. The receiver knows `strict` before a sidecar reads a mode from the view (step 7, then step 10).
3. Each caller encrypts before the header exists (steps 11 to 14, then step 15). Thus a pod that reports a mode encrypts each path.
4. The chart and the controller refuse `permissive` until step 16, and `strict` until step 17. The mode stays `off` by default
   until step 23.

| Step | Work | Criteria |
|---|---|---|
| 1 | SPIFFE IDs and the renewal time in `mimic-core`. The crate `mimic-mesh-tls` with its verifier and its fuzz target | MTL-01, MTL-08, MTL-20, MTL-21 (certificate) |
| 2 | The authority, its Secret and its record; the chart objects and their RBAC; the refused values of the mode | MTL-05, MTL-06, MTL-46 (authority), MTL-49 (Secret, values) |
| 3 | `POST /v1/mesh/certificate`, its limits and refusals | MTL-02, MTL-03, MTL-04, MTL-13 |
| 4 | The certificate client of the sidecar, and the path `/readyz/mesh` | MTL-07, MTL-09, MTL-10, MTL-11, MTL-46 (certificates), MTL-52 (sidecar) |
| 5 | The receiver: recognition, handshake, checks, the decrypted stream. After the handshake, it refuses a connection without the ALPN `mimic-mesh/1`: `rustls` accepts a caller that offers none | MTL-15, MTL-16, MTL-17, MTL-21 (first bytes) |
| 6 | The receiver: the 100 ms, the late ClientHello, the limits of handshakes | MTL-18, MTL-22 |
| 7 | The receiver: the order of `strict`, and the open ports | MTL-16 (`strict`), MTL-19 |
| 8 | The marks, the readiness probe in the patch, and the policy `<release>-mesh-marks` | MTL-35, MTL-36, and INJ-02, INJ-03 |
| 9 | The pod watch, the join and view format 2 in the controller, with its RBAC rule | MTL-37, MTL-38, MTL-39, MTL-49 (pods), and INJ-12, MSH-10, MSH-12, MSH-16, MSH-19, MSH-29, GW-45, GW-49 |
| 10 | The sidecar reads format 2: negotiation, saved view, the mode in force | MTL-11 (view), MTL-40, MTL-41, MTL-42, and MSH-33 |
| 11 | The common dial, with mesh connections for HTTP requests, pools and mirrors, and the own pod. After the handshake, it refuses a connection without the ALPN `mimic-mesh/1`: `rustls` accepts a receiver that selects none | MTL-23, MTL-29, MTL-31 |
| 12 | The other paths of the common dial, and direct pod addresses | MTL-24, MTL-30 |
| 13 | The failures of the caller: stale view, pending address, fallback, no endpoint, no view, no certificate | MTL-25, MTL-26, MTL-27, MTL-28 |
| 14 | The gateway, then the load generator (two pull requests) | MTL-32, MTL-33, MTL-52 (gateway, load), and GW-52 |
| 15 | The header `Mimic-Mesh-Tls`, its store and `GET /v1/mesh/tls` | MTL-44, MTL-45 (read API) |
| 16 | `permissive` is permitted: the changes of the mode in the caller, the metrics, the first e2e | MTL-12, MTL-34, MTL-49 (values), MTL-53 (`permissive`), MTL-54, MTL-55 |
| 17 | `strict` is permitted: `MimicConfig.spec.mesh.tls`, the start value for one workload, the condition | MTL-38 (`MimicConfig`), MTL-43, MTL-45 (condition), MTL-47, MTL-49 (values), MTL-53 (`strict`) |
| 18 | The procedure to change the authority, and its test | MTL-14 |
| 19 | StatefulSets: names, the view route, the sidecar | STS-03, STS-04 |
| 20 | StatefulSets: `MimicConfig` targets, refusals, monitoring | STS-05, STS-06, and MON-01, MON-17, CHT-05 |
| 21 | StatefulSets: selection and patch, the e2e, the page that tells how to add the label, with its warning. This step starts the injection, so it is the last of the three | STS-01, STS-02, STS-07, and INJ-01, INJ-12 |
| 22 | The upgrade and return test, and the benchmark | MTL-48, MTL-50 |
| 23 | The default `permissive`, the user pages and the release notes | MTL-51 |

The steps 19 to 21 can run in parallel with step 18. The authorization policies can start after step 17, with their own design.
