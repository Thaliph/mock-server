# Mesh security: workload identity and mTLS

> Status: **design, 2026-12-24**. Nothing is built or measured yet. The observable contract is `docs/SPEC.md` §7.13, with
> the variables of §10.2 and §10.3, the items (§7.13) of §11.1, the rows F-16 to F-18 of §11.2, and the criteria §12.53 to
> §12.56 (`MTL-01` to `MTL-51`, `STS-01` to `STS-11`). The threats are T-27 to T-32 and D-24 to D-27 of
> `docs/security/THREAT_MODEL.md`. The spec is the source of truth. If this page and the spec do not agree, the spec
> is correct.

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

The maintainer approved the first four on 2026-12-24.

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
| 14 | The injection of a StatefulSet is opt-in, in its pod template | See §10 | See §10 |

Libraries: `rustls`, `ring` and `rcgen`, which the workspace already uses. No new crate is necessary. `rustls-webpki`
0.103.16, pinned in `Cargo.lock`, gives the URI names of a certificate (`valid_uri_names`). It does not compare them
with an expected name. That check is new code, on the two sides.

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

One fact comes from Kubernetes 1.33: an update of `pods/status` can change labels and annotations. The admission policy
of the marks thus covers this subresource too.

## 4. Data flow

```
 1 webhook      pod CREATE ──▶ sidecar + marks (label mesh-tls, annotation service-account)
 2 policy       the marks match the pod, and never change
 3 sidecar  ──▶ controller   POST /v1/mesh/certificate {public_key}   (token of the pod)
 4 controller ─▶ API server  TokenReview ──▶ namespace + service account ──▶ leaf + roots
 5 controller   pods (metadata) + EndpointSlices ──▶ view format 2: address ──▶ account
 6 caller       app call ──▶ routing ──▶ common dial ──▶ TLS 1.3, ALPN mimic-mesh/1 ──▶ pod, same port
 7 receiver     checks the caller ──▶ decrypts ──▶ detection of §4.1 ──▶ app
 8 sidecar  ──▶ controller   POST /v1/mesh/status ──▶ Valkey ──▶ GET /v1/mesh/tls
```

The recording is before the encryption on the caller, and after the decryption on the receiver. Thus discovery and mock
do not change.

**Crates.** `mimic-core` stays pure. It gets `mesh::identity` for the SPIFFE IDs. It gets `mesh::tls` for the decisions of the
caller and of the receiver, the mode and the renewal time. `mesh::view` gets the join and format 2. `inject` gets the patch.
`mimic-controller` gets the authority, the three routes, the pod watch and the status. `mimic-sidecar` gets the certificate
client, the dial and the receiver. `mimic-load` gets a certificate client.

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

**Custody.** The Secret `<release>-mesh-ca` holds the signing root, its key and the trusted roots. The ConfigMap
`<release>-mesh-ca-record` holds the digest of each trusted root. The chart creates both empty.

The ConfigMap answers one question: is an empty Secret a first install or a loss? Without it, the controller cannot see the
difference. It would create a second authority, and the two parts of the mesh would refuse each other. An annotation on
the Secret is not sufficient, because a deletion of the Secret also deletes it.

**Change.** The operator adds the new root, then signs with it, then removes the old root. Each sidecar shows the roots that
it holds in `mimic_mesh_trust_root`, so the operator can see the end of each phase. A signing root outside the trusted roots
is refused, so an error of order cannot break the mesh.

**Loss.** The controller stops to sign and writes an ERROR. Running sidecars have at least 16 h. The operator restores the
Secret, or empties the two objects and restarts each workload.

**Load.** The route uses the rate limits and the `TokenReview` budget that exist. The signature runs outside the threads of
the webhook. The renewals have a random time, so a rollout does not come back as a peak.

## 6. Marks and view format 2

The webhook adds the label `mimic.platform.io/mesh-tls: "1"` and the annotation `mimic.platform.io/service-account`. The
account is an annotation because a label value has at most 63 characters.

The policy `<release>-mesh-marks` makes them immutable. A removal of a mark would cause plain traffic, so it is an attack.
The policy checks the account against `spec.serviceAccountName`, so a pod cannot claim the account of another. Its match
conditions select marked pods only. Thus a defect of the policy cannot stop the other pods of the cluster.

The controller joins three objects: the EndpointSlice gives the address, its `targetRef` gives the pod, and the metadata of
the pod gives the marks. The account in the view is `<namespace>/<service account>`. The namespace is necessary, because a view
can hold Services of another namespace that consented.

Two rules make the join safe:

- **An unknown pod is left out.** The watch of the pods can be later than the watch of the EndpointSlices. If the view showed
  that endpoint as unmarked, callers would send plain traffic to a marked pod.
- **A wrong account is a failure, not a leak.** If two pods claim one address, a fixed rule selects one. The worst result is a
  refused handshake.

Format 2 also carries the mode of the caller's workload and the strict Services. The bytes of format 1 do not change, so an
older sidecar works with a newer controller. A newer sidecar with an older controller gets `400`, asks format 1, and keeps the
identities that it knows.

## 7. The common dial

Today, many paths open a connection to a destination by themselves. This design puts one function below all of them. Its inputs
are the original destination, the view, the mode and the certificate. Its output is a plain connection, a mesh connection or a
refusal. The table "Decision" of `docs/SPEC.md` §7.13 is its contract, and MTL-23 tests it as a pure function.

Three consequences are important for a reviewer:

- **A Service port with a marked pod always selects a pod.** This is new for opaque ports, silent clients and WebSocket. A
  Service port with no marked pod keeps the behaviour of today, byte for byte.
- **A stale view still selects pods, when one of them is marked.** The other possibility is a mesh connection to the ClusterIP. It
  fails when kube-proxy selects a pod without a sidecar, and each new pod has no sidecar while the controller is down.
- **"Each endpoint is marked" is false when there is no endpoint.** The dial then uses the last accounts that it knows for this
  port, or the rule for a Service without identity.

The port 15100 is never encrypted. The redirect rules of the receiver exclude it, so its sidecar never sees that connection.

## 8. The receiver

The receiver reads the first bytes, and decrypts only a ClientHello with the ALPN `mimic-mesh/1`.

- In `off` and `permissive`, it keeps the early connect to the app, because a server-first protocol needs it. It holds the first
  bytes of the app for at most 100 ms. The ClientHello of a caller comes directly after the TCP handshake, so a slow network
  does not change this time.
- In `strict`, it checks the identity first, then connects to the app. A plain client thus never opens a connection to the app.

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

| Situation | Result | Criteria |
|---|---|---|
| The controller is down | The sidecars keep the identities and encrypt. WARN and metric at the first missed renewal | MTL-09, MTL-25, MTL-34 |
| A pod or a sidecar restarts during this time | It is not ready until the controller is back | MTL-11, MTL-12 |
| A handshake fails | A failed connection. Another pod is tried, and never the same pod in plain | MTL-26 |
| Each try failed | One mesh connection to the ClusterIP if each endpoint is marked, else no more try | MTL-26 |
| The Service has no endpoint | HTTP gets `503`. Other traffic follows the last known accounts | MTL-27 |
| The certificate expired | Calls to marked pods fail with `503` or a reset | MTL-28 |
| A strict sidecar restarts with no view | It stays strict: the strictest of the start value and the saved value | MTL-41, MTL-47 |
| The Secret of the authority is lost | No new certificate, an ERROR, no second authority | MTL-06 |
| The webhook CA is lost | The renewals stop. Restart the workloads in less than 16 h | accepted limit, F-18 |
| Two replicas hold two states of the Secret | Each signs with a root that all sidecars trust | MTL-14 |
| Old and new versions run together | Format 2, else format 1. Unmarked pods get plain traffic | MTL-40, MTL-48 |
| Return to an older version | First `off`, then `converged`, then the rollback, then a restart | MTL-42, MTL-48 |
| The webhook failed, and a strict workload has a pod without a sidecar | Callers do not use it, and `enforced` is `false` | MTL-45, MTL-47 |

## 10. StatefulSets

**Scope.** A StatefulSet gets a sidecar for the mesh only. Its mode is always `none`. Discovery, mock, load tests and TLS
interception use the Deployment name as the key of the data, of the roots and of the status. To change that key is a larger
piece of work, and it is not necessary for the encryption. Thus the pod gets no trust bundle, no new variable and no new mount
in its app containers.

**Opt-in.** Today, the webhook skips the pods of a StatefulSet. If the namespace label were sufficient, an upgrade would add a proxy
to each database of the namespace, at the next restart of each pod. This restart can be a node failure at night.

| Option | Result |
|---|---|
| Label `mimic.platform.io/inject: enabled` in the pod template (**selected**) | The owner of the database decides. The change of the template starts a rollout at a time that the owner selects |
| Injection by the namespace label, with an opt-out | Full coverage with no work, but a surprise for databases. Rejected as the default |
| A new namespace label for StatefulSets | One more label and one more webhook rule. Possible later |

The maintainer can change this decision. **Warning.** A StatefulSet whose template already has this label is skipped today. It
gets a sidecar after the upgrade, at the next restart of its pods. The release notes must give the command that lists them.

**Authorisation.** The sidecar API must know the StatefulSet of a pod, to give its view and its mode. The name `<name>-<ordinal>` is not
sufficient. For example, `pay-24-55555` is a possible pod of the StatefulSet `pay-24` and of the Deployment `pay`. The token gives the
UID of the pod, and the pod cache gives the owner of this UID. The owner decides. If the cache does not hold the UID yet, the
controller answers `503`, and the sidecar asks again.

The certificate route needs no workload name, so it has no such rule.

**Limit.** The owner reference of a pod is written by users of the namespace. The namespace is the trust domain, as for Deployments
(§11.1 of the spec). The certificate does not depend on it.

## 11. Kubernetes objects, RBAC and configuration

| Object | Change |
|---|---|
| Secret `<release>-mesh-ca` | New, empty in the chart. The controller has `get` and `update` by name |
| ConfigMap `<release>-mesh-ca-record` | New, empty in the chart. The controller has `get` and `update` by name |
| ClusterRole of the controller | `list` and `watch` on `pods`. No `get` and no write |
| `ValidatingAdmissionPolicy` `<release>-mesh-marks` and its binding | New. `pods` and `pods/status`, `failurePolicy: Fail`, marked pods only |
| CRD `MimicConfig` | The target `apps/StatefulSet`, `spec.mesh.tls`, the condition `TlsApplied` |
| Gateway Deployment, load Job, their policies | No change |

All of this exists only with `mesh.enabled`.

| Chart value | Variable | Read by |
|---|---|---|
| `mesh.tls.mode` | `MIMIC_MESH_TLS` | controller; the webhook gives the effective mode to the sidecar |
| `mesh.tls.trustDomain` | `MIMIC_MESH_TRUST_DOMAIN` | controller. The other processes read the trust domain in their own certificate |
| — | `MIMIC_MESH_CA_SECRET`, `MIMIC_MESH_CA_RECORD` | controller |
| — | `MIMIC_WORKLOAD_KIND` | sidecar |

The lifetime, the renewal time, the 100 ms, the 120 s and the limit of handshakes are constants. A variable for them would be
one more way to make the mesh weak.

## 12. Metrics and log lines

`docs/SPEC.md` §9 "Mesh identity and mTLS" gives the full list. An operator needs four of them:

- `mimic_mesh_tls_connections_total{direction,result}`: the share of plain connections;
- `mimic_mesh_tls_failures_total{direction,reason}`: why a mesh connection failed;
- `mimic_mesh_certificate_expiry_timestamp_seconds`: the time that is left. Alert below 12 h;
- `mimic_mesh_ca_ready`: 0 is an incident.

`GET /v1/mesh/tls` tells if the mode is in force, and which callers strict mode would refuse. The user must read it before a change
to `strict`.

## 13. Threat model

**Untrusted inputs:** the first bytes and the certificate of each peer; the body of the three new routes; the labels, annotations and
owner references of pods; the EndpointSlices. **Secrets:** the key of the authority, the leaf keys, the pod tokens.

| Attacker | Gain without this design | Protection | What stays |
|---|---|---|---|
| On the network | Reads and changes the traffic between pods | TLS 1.3, a certificate on both sides (MTL-20, MTL-34) | Plain traffic to and from pods without a sidecar |
| On the network, blocks the encryption or the controller | — | A marked pod never gets plain traffic (MTL-23, MTL-25, MTL-26) | Calls fail. A caller with no view yet sends plain traffic |
| In a pod, claims to be another service | Calls any pod | The identity comes from the checked token (MTL-03, MTL-04) | An app with UID 1337 or `NET_ADMIN` bypasses its sidecar |
| In a compromised sidecar | — | The leaf cannot sign, and is short (MTL-02, MTL-10) | It acts as its account until the pod is deleted, then at most 24 h |
| In the namespace, can create pods | Takes the traffic of a Service | The marks must match the pod (MTL-36, MTL-37) | It can use each service account of the namespace |
| In the namespace, changes the marks | — | The policy refuses it (MTL-36) | An administrator can remove the policy |
| Takes the address of a stopped pod | Gets its calls | The account must match (MTL-20, MTL-29) | Another pod with the same account is accepted |
| Reads the Secret of the authority, or controls the controller | — | A separate Secret, and no write on pods (MTL-49) | It can make each identity of the mesh |
| Floods the certificate route or the handshakes | — | Rate limits, budgets, 256 handshakes (MTL-04, MTL-22) | A slower start for some pods |

**Security review triggers** of `policy.md` that this feature hits:

- authentication, RBAC and namespace isolation: steps 1, 2, 5, 6, 13, 14 and 17;
- injection: steps 4, 5 and 16;
- a parser of untrusted bytes and resource limits: steps 2, 7 and 8;
- the selection of the destination: steps 9 to 13 and 18;
- TLS and trust: steps 1 to 3 and 15.

Each of these steps needs a `security-auditor` pass before its merge.

## 14. Delivery steps

Each step is one pull request with one behaviour, below about 500 changed lines without the tests. The receivers come before the
callers, so that no caller encrypts to a pod that cannot decrypt. The mode stays `off` by default until step 20.

| Step | Work | Criteria |
|---|---|---|
| 1 | SPIFFE IDs, the authority, its Secret and its record; the chart objects and their RBAC | MTL-01, MTL-05, MTL-06, MTL-49 (Secret, ConfigMap) |
| 2 | `POST /v1/mesh/certificate`, its limits and refusals; the fuzz target of the parser | MTL-02, MTL-03, MTL-04, MTL-21 (identity) |
| 3 | The certificate client of the sidecar: key, renewal, checks | MTL-07, MTL-08, MTL-09, MTL-10, MTL-13 |
| 4 | `/readyz/mesh`, its probe in the patch, `MIMIC_MESH_TLS` | MTL-11, MTL-12, MTL-35 (probe) |
| 5 | The marks and the policy `<release>-mesh-marks` | MTL-35, MTL-36 |
| 6 | The pod watch, the join and view format 2 in the controller, with its RBAC rule | MTL-37, MTL-38, MTL-39, MTL-49 |
| 7 | The receiver: recognition, handshake, checks, the decrypted stream in `off` and `permissive` | MTL-15, MTL-16, MTL-17, MTL-20 (receiver), MTL-21 |
| 8 | The receiver: the 100 ms, the strict order, the limit of handshakes | MTL-18, MTL-19, MTL-22 |
| 9 | The sidecar reads format 2: negotiation, saved view, the mode in force, the change to `off` | MTL-40, MTL-41, MTL-42 (receiver) |
| 10 | The common dial, with mesh connections for HTTP requests, pools and mirrors | MTL-20 (caller), MTL-23, MTL-29, MTL-31 |
| 11 | The other paths of the common dial, and direct pod addresses | MTL-24, MTL-30, MTL-42 |
| 12 | The failures of the caller: stale view, fallback, no endpoint, no certificate | MTL-25, MTL-26, MTL-27, MTL-28, MTL-34, MTL-46 |
| 13 | The gateway, then the load generator (two pull requests) | MTL-32, MTL-33 |
| 14 | `MimicConfig.spec.mesh.tls`, the status route, the read API and the condition | MTL-43, MTL-44, MTL-45, MTL-47 |
| 15 | The procedure to change the authority, and its test | MTL-14 |
| 16 | StatefulSets: selection, patch, monitoring | STS-01, STS-02, STS-10, STS-11 |
| 17 | StatefulSets: names, authorisation, the view route, the sidecar | STS-03, STS-04, STS-05, STS-06 |
| 18 | StatefulSets: `MimicConfig` targets, refusals, the e2e | STS-07, STS-08, STS-09 |
| 19 | The upgrade and return test, and the benchmark | MTL-48, MTL-50 |
| 20 | The default `permissive`, the user pages and the release notes | MTL-51 |

Steps 16 to 18 need step 12, and can run in parallel with steps 13 to 15. The authorization policies can start after step 14, with
their own design.
