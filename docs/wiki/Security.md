# Security

The authoritative list of accepted limits is [section 11.1 of the spec](https://github.com/Thaliph/mock-server/blob/main/docs/SPEC.md#111-accepted-limits). To report a
vulnerability, see `SECURITY.md` in the repository.

## Threat model summary

mimic sits on the path of your application traffic and holds a CA that can impersonate hosts to the
pods it injects. The design goals:

- mimic must not change what the app or the server sees (pass-through proxy; TLS interception falls
  back to pass-through whenever in doubt);
- a secret must not reach a log, Valkey or an endpoint (redaction in the sidecar and again in the
  controller);
- keys stay in memory and in one Secret;
- the controller and sidecars have the smallest privileges that work.

Capture is an observability tool, **not a security boundary**: an app container with `NET_ADMIN`, or one
that runs as UID 1337, escapes it.

## What reaches Valkey

Only redacted reports (endpoints, schemas, counters, volatile-field hash sketches, redacted samples), per-pod
sequence numbers and pod names. Never opaque bodies, keys, the seed or tokens. The controller re-applies
redaction (built-in rules plus `spec.discovery.redact`) to every pushed report before it is stored or
logged, so an older or faulty sidecar cannot store what the controller would redact. Valkey requires
a password (random, in a Secret kept across upgrades) and accepts connections from the controller
only (NetworkPolicy). The read API serves stored reports on loopback only, via `kubectl port-forward`.
See [Discovery and redaction](Discovery-and-redaction).

## Privileges and images

| Container | Runs as | Notes |
|---|---|---|
| controller, Valkey, `mimic-sidecar`, `mimic-trust-<n>` | non-root (65532, 999, 1337, 1337) | read-only root filesystem, all capabilities dropped, `RuntimeDefault` seccomp, no privilege escalation; `mimic-trust` has no network |
| `mimic-init` | UID 0 | only `NET_ADMIN` and `NET_RAW`, no privilege escalation, read-only root, exits after installing the rules |
| `gateway` (the [gateway](Gateway) pods, with `gateway.enabled`) | non-root (65532) | read-only root filesystem, all capabilities dropped, `RuntimeDefault` seccomp, no privilege escalation, no Kubernetes API token, one volume (the projected token of audience `mimic.platform.io`, read-only); the only sysctl is `net.ipv4.ip_unprivileged_port_start` |

Every pod the chart creates is Pod Security `restricted`, and so is every gateway pod that the controller creates. Application namespaces must be `privileged`
for `mimic-init`. No mimic container mounts an app volume or the pod's API token. mimic's images are
distroless (no shell). Valkey is the project's own image, `ghcr.io/thaliph/mimic-valkey`. It is built
from the pinned upstream Alpine image (`valkey/valkey:9.1-alpine`, which has a shell) with `apk upgrade`,
so a fixed CVE of an Alpine package does not wait for an upstream rebuild. A weekly workflow publishes it
(signed with cosign, with provenance and an SBOM) after a Trivy scan, and the chart pins its index digest.
mimic's images are pinned by digest only when `image.digest` and `inject.initImage.digest`
are set; the default is the chart appVersion tag, so set both to pin them. CI scans images and checks
dependencies with `cargo deny`.

Prometheus, Grafana, the dashboard sidecar and the Redis exporter are images of other projects. The chart pins them by digest.
CI scans them each week, and when a pin changes. A serious CVE that has a fix stops CI, or it is in the list
[`images/trivyignore.yaml`](https://github.com/Thaliph/mock-server/blob/main/images/trivyignore.yaml) with the reason and an end
date. If you do not want these images, set `monitoring.prometheus.enabled=false` and `monitoring.grafana.enabled=false`. If you
want Prometheus to read the pods of some namespaces only, set `monitoring.prometheus.namespaces`.

## RBAC

Controller (ClusterRole / Role):

| Resource | Verbs |
|---|---|
| `mimicworkloads` | `get`, `list`, `watch` |
| `mimicworkloads/status` | `patch` |
| `mutatingwebhookconfigurations`, only its own by name | `get`, `list`, `watch`, `patch` (a `ValidatingAdmissionPolicy` limits changes to `caBundle`) |
| `tokenreviews` | `create` |
| `services`, `endpointslices`, `deployments` (the controller reads metadata only; RBAC grants whole objects), `mimicconfigs`, `referencegrants` (when `mesh.enabled`, the default) | `get`, `list`, `watch` |
| `pods` (when `mesh.enabled`; the controller reads metadata only; RBAC grants whole objects) | `list`, `watch` |
| `mimicconfigs/status` (when `mesh.enabled`) | `patch` (server-side apply, field manager `mimic-mesh`) |
| `httproutes`, `gateway.networking.k8s.io` (when `mesh.enabled`) | `get`, `list`, `watch` |
| `httproutes/status`, `gateway.networking.k8s.io` (when `mesh.enabled`) | `patch` (JSON merge patch, field manager `mimic-mesh`) |
| `gateways`, `gatewayclasses`, `gateway.networking.k8s.io`, cluster-wide (when `gateway.enabled`) | `get`, `list`, `watch` |
| `gatewayclasses/status`, cluster-wide (when `gateway.enabled`) | `patch` |
| `gateways/status`, `deployments`, `services`, `poddisruptionbudgets`, only in the namespaces of `gateway.namespaces` (when `gateway.enabled`) | `patch` on `gateways/status` (server-side apply, field manager `mimic-gateway`); `get`, `create`, `patch`, `delete` on the objects (see [Gateway](#gateway)) |
| Secrets, only `<release>-webhook-tls`, `<release>-tls-ca` and, when `mesh.enabled`, `<release>-mesh-ca` in its namespace | `get`, `update` |

No `get` and no write on pods, no access to ReplicaSets, StatefulSets, service accounts or other Secrets, no `create`, `update` or `delete` on any Gateway API object and nothing on `customresourcedefinitions`. Without `gateway.enabled` there is no write on Deployments and nothing on `gateways` or `gatewayclasses`. RBAC cannot narrow the `httproutes/status` patch to mimic's entries: the controller changes only `status.parents[]` entries of `controllerName: mimic.platform.io/mesh`, but a compromised controller could rewrite the status (never the `spec`) of any route. The mesh view a sidecar fetches holds the Services of its own namespace and the destinations its `MimicConfig` declares in a namespace that consents with a `ReferenceGrant`; a pod reads its own deployment's view only, and no Secret, label or annotation reaches a view. Whoever can `exec`/`get` these Secrets
or the controller pods can obtain the TLS seed and the key of the mesh authority: restrict that access. Whoever can use `pods/portforward`
in the release namespace can read every discovered report.

## Mesh

The [mesh](Mesh) is on by default (`mesh.enabled`); with `false` the controller serves no view, watches
nothing and the rules below are not rendered.

**What the controller reads:** the mesh rows of the [RBAC](#rbac) table above, cluster-wide and only with
`mesh.enabled`.

Nothing watched is writable. The ClusterRole has **no Secret rule**: Secrets stay in the namespaced Role,
limited by name to the two chart Secrets. The Gateway API CRD may be absent; the rule is then harmless,
and with no CRD nobody consents to a cross-namespace destination (fail closed).

Deployments: the controller asks the API server for their **metadata only**, but RBAC cannot limit a read
to metadata, so the grant covers whole Deployment objects in every namespace. The same cluster-wide read
applies to Services, EndpointSlices and MimicConfigs. A compromised controller could therefore read
every Deployment spec.

Pods: the request and the grant are the same as for Deployments. Of each pod, the controller keeps in memory
the namespace, the name, the UID, the creation time, the keys of mimic, the name of the ReplicaSet or the StatefulSet,
and the hash of the pod template. It keeps no other label or annotation. This version uses the pods to prepare the
[encryption between pods](Mesh#what-is-coming), and no view holds them yet. A sidecar gets a certificate of its own application only: the controller
takes the pod from the checked token, and the application from this list of pods. The private key stays in the memory of the sidecar. A compromised controller could read every pod
spec, with its literal `env` values. `mesh.enabled: false` removes the rule.

**View isolation.** `GET /v1/workloads/<deployment>/mesh` serves a pod only the view of its own
deployment. The pod's name comes from the `TokenReview` of its projected token (a token without a pod
identity, or whose pod does not belong to the deployment named in the path, gets `403`), and the
namespace comes from the token's service-account username, never from the path. The view cache is keyed
by namespace first, so no view crosses namespaces. Pod identity is a name pattern on the token-bound pod
name; it cannot cross namespaces.

**Watch caps.** A sidecar holds its request open until the view changes. To keep one pod or one
namespace from exhausting the budget for the others: at most `MIMIC_SIDECAR_API_MAX_WATCHES_PER_POD`
(2) held requests per pod, at most `MIMIC_SIDECAR_API_WATCH_NAMESPACE_PERCENT` (25 %) of
`MIMIC_SIDECAR_API_MAX_WATCHES` (10000 per replica) per namespace; over a cap the request gets
`503 watch_limit` at once. Held requests have a budget of their own, so pushes and TLS issuance are
served even when it is full. See [Configuration](Configuration).

**Cross-namespace destinations.** A destination in another namespace is in the view only if a
`ReferenceGrant` in the destination namespace allows it: `from` = (`mimic.platform.io`, `MimicConfig`,
the caller's namespace), `to` = (core group, `Service`, the name or none). Deleting the grant removes the
destination from the view; the `MimicConfig` shows `ResolvedRefs: False`, reason `RefNotPermitted`.

**Routes.** An `HTTPRoute` is configuration, not a Secret: its header and query values are copied into the views
and state files of every pod it applies to (a producer route: every namespace that has the Service in its view),
so **never put a credential in a `RequestHeaderModifier`**. A backend or mirror in another namespace is in a view
only with a `ReferenceGrant` `from` `HTTPRoute` in its namespace; a consumer route changes the calls of its own
namespace only; routes cannot set `host`, framing fields or `x-mimic-*`. No route value is in a log line or a
status message. The status of a route says whether its parent Service exists, which cluster DNS already tells any
pod. Status entries mimic wrote stay after `helm uninstall`. See [Mesh](Mesh#routes).

**TLS re-origination.** A call the sidecar intercepts is re-originated over TLS to the chosen pod, and
the pod's certificate is verified against the Service name (the SNI the app sent, else
`<name>.<namespace>.svc`), never the pod IP. Hostname verification cannot be turned off and a pod is
never spoken to in cleartext. See [TLS interception](TLS-interception).

**Retries and the binding.** A refusal (`503`, `x-mimic-error: overloaded` or `queue-timeout`) makes the
caller's sidecar retry only on a cleartext try to a pod, and only when `x-mimic-endpoint` names that pod;
never over TLS, never the ClusterIP. A meshed inbound sidecar removes every `x-mimic-*` field from its app's
responses, so an app cannot forge a signal for its callers through its own sidecar, and a forwarding app cannot
make its callers retry. Buffers are bounded: `MIMIC_MESH_RETRY_BUFFER` per request, `MIMIC_MESH_RETRY_BUFFER_TOTAL`
for all requests, the inbound held head 64 KiB, a discarded refusal body 64 KiB. No header value reaches a
metric label or a log field. See [Mesh](Mesh#retries).

**Fault injection.** The `faults` of a Service's `MimicConfig` make every injected caller's sidecar abort or delay
its calls to that Service, by design: only whoever may write `mimicconfigs` in the Service's namespace (or in a
destination namespace that gave the `ReferenceGrant`) can do it, and `targetRefs` cannot leave the namespace. An
abort is answered by the caller's sidecar and never reaches a pod; it names no pod (no `x-mimic-endpoint`), so no
sidecar trusts it, and a `fault-injected` answer that comes from a pod is an app answer, never retried, removed by
a meshed callee's sidecar. Faults give outlier detection no outcome, so they cannot eject a pod. A delay lasts at
most 60 s and holds the request head, one breaker slot, one timer and the app's connection or stream, no body
byte; the delays held at once per caller pod are bounded by the Service's `maxRequests` and the app's own
connections. No metric label or access field of faults carries a path, a header or query value or a body byte. The
decision (`mimic-core` `mesh::fault`) has no clock, no I/O and no random source of its own: the two draws are
passed in. See [Mesh](Mesh#fault-injection).

### The marks of the pods

**The mesh does not encrypt the traffic between pods yet, and does not check who calls.** This version prepares it: the webhook
writes the name of the application on each injected pod, in the annotation `mimic.platform.io/mesh-application`. The
`ValidatingAdmissionPolicy` `<release>-mesh-marks` keeps this name correct. It exists with `mesh.enabled`, applies to each user (the
warning below gives one exception), and refuses these requests:

- a new pod with the annotation, but without the sidecar, or with another name than the one of the
  [label or the owner](Configuration#labels-and-annotations-of-a-pod);
- a change, an addition or a removal of this annotation on a pod that exists, also through its status or its binding;
- the same for the label `mimic.platform.io/gateway`, which selects the pods of a [gateway](Gateway);
- a change of the label `mimic.platform.io/application` on a pod with the annotation;
- the label `mimic.platform.io/mesh-tls` on a new pod whose sidecar cannot read encrypted connections, and a change of this label.

> **Warning: a user of `mesh.trustedSchedulers` can choose the application of each pod that has no node yet.** The policy does not
> check the bindings of these users, and the API server copies the annotations and the labels of a binding to the pod. The
> list is empty by default. Write only the service account of a scheduler in it, and let no person and no app use this account.
> The policy checks each other request of these users.

The policy does not apply in `kube-system`, `kube-public`, `kube-node-lease` and the release namespace. It selects only the
pods with one of these keys, and it never needs the controller. An administrator can remove it.

A person who can create pods or change Deployments in a namespace can choose the name of an application of this namespace. A
name that a person wrote before the policy existed stays until the pod is created again.

## Gateway

The [gateway](Gateway) is off by default (`gateway.enabled`). With `false` the chart renders none of the rules below.

**RBAC.** The controller gets two kinds of rules:

- cluster-wide: `get`, `list`, `watch` on `gateways` and `gatewayclasses`, and `patch` on `gatewayclasses/status`;
- namespaced: `patch` on `gateways/status` and `get`, `create`, `patch`, `delete` on `deployments`, `services` and `poddisruptionbudgets`, through a
  ClusterRole `<release>-gateway`. One RoleBinding in each namespace of `gateway.namespaces` binds it, and nothing
  else binds it (no ClusterRoleBinding).

The controller watches the labelled gateway Deployments and Services with the cluster-wide read of the mesh. For
these labelled objects it reads full objects: it needs the status of the Deployment and the addresses of the
Service. The gateway adds no Secret, pod or Namespace read. It never gets `update`, `create` or `delete` on a
Gateway API object.

**Admission policy.** RBAC cannot limit `create`, `patch` and `delete` to labelled objects. A
`ValidatingAdmissionPolicy` `<release>-gateway` does it (`failurePolicy: Fail`, `validationActions: [Deny]`). It
applies only to requests of the service account of the controller, on `CREATE`, `UPDATE` and `DELETE` of
Deployments, Services and PodDisruptionBudgets. It admits only:

- a `DELETE` of an object with the labels `app.kubernetes.io/managed-by: mimic` and `mimic.platform.io/gateway`;
- a `CREATE` or an `UPDATE` in a namespace of `gateway.namespaces`, of an object with those labels and one owner
  reference to the Gateway that the label names; an `UPDATE` only of an object that had those labels before;
- objects whose labels are exactly the five labels of the generated objects, with no finalizer;
- a Deployment of the fixed gateway shape: one container, the image of the chart by digest, the fixed `command`
  and no `args`, exactly the seven `env` names with literal values (`MIMIC_MAX_CONNECTIONS` equal to
  `gateway.maxConnections`), no volume other than the token volume below, no host access, the exact security contexts, replicas from 1 to
  `gateway.maxReplicas`, `resources` equal to `gateway.resources`, and pod labels that are exactly
  `app.kubernetes.io/name`, `mimic.platform.io/gateway` and `mimic.platform.io/inject: disabled`;
- a Service of the type `gateway.serviceType`, with the gateway selector, no port 15100 and no `externalIPs`,
  `externalName`, `loadBalancerIP`, `loadBalancerSourceRanges`, `loadBalancerClass` or `healthCheckNodePort`;
- a PodDisruptionBudget with the gateway selector and `maxUnavailable: 1`.

The policy checks these shapes by **key allowlists**: the Deployment `spec`, the pod `spec`, the container, its
ports and probes, the Service `spec` and its ports, and the PodDisruptionBudget `spec` may hold only the keys that
the controller writes, plus the keys that the API server sets by default, at their default values. So the policy
also refuses `nodeSelector`, `dnsConfig`, `imagePullSecrets`, `resourceClaims`, `schedulingGates` and every field that
a later Kubernetes version adds.

**Annotations.** On `CREATE` the policy admits no annotation, on the objects and on the pod template. On `UPDATE`
the controller cannot add or change an annotation key of the object in the cluster: other writers can (the
Deployment controller, `kubectl rollout restart`). If a mutating webhook of your platform annotates the gateway
objects (for example GKE's `cloud.google.com/neg`), list its keys in `gateway.admittedAnnotations`. Otherwise the
policy refuses the controller's `CREATE`, and the Gateway stays `Programmed: False` with `gateway reconcile failed`
in the log.

**Service addresses.** The API server allocates `clusterIP`, `clusterIPs` and `nodePort` before the policy runs, so
the policy admits any value on `CREATE`: a stolen controller token can choose a free cluster IP or node port when it
creates a gateway Service. An `UPDATE` cannot change them.

Each refusal message names the refused field. The full list is in section 7.10 of
[the spec](https://github.com/Thaliph/mock-server/blob/main/docs/SPEC.md#710-the-mimic-gateway-m6).

**What the policy does not check.** The policy reads no other object, so it cannot check that an object matches a
real Gateway. A stolen controller token can still do these things in the listed namespaces:

- create gateway objects of the fixed shape;
- scale a gateway Deployment to `gateway.maxReplicas`;
- change the ports of a gateway, or delete the gateway objects (a denial of service of the gateways);
- write the status of any GatewayClass, and the status of any Gateway in the listed namespaces.

It cannot run another image or command, mount a volume, use the host or add a capability. It cannot add a pod
label or an annotation, pin the pods to nodes, or change their DNS. It cannot take over or delete an object without
the labels of mimic, or select pods other than those labelled `mimic.platform.io/gateway`.

**Gateways that mimic does not serve.** The controller watches `gateways` in all namespaces, so any namespace can
send it Gateway events. For a Gateway of another class, or in a namespace that is not listed, it keeps only the
namespace, the name and the class, and does no work: no status, no request. A change of such a Gateway that keeps
its class starts no reconcile.

**Connections.** Each gateway pod serves at most `gateway.maxConnections` connections, sized so that the pod stays
inside its memory limit ([the memory rule](Gateway#the-memory-rule)). The cap counts all clients together: a client
with many source addresses can fill it and delay other clients. Per-source limits belong to a load balancer or a
WAF in front of the gateway.

**The gateway pod.** It runs as UID and GID 65532, with `runAsNonRoot`, `RuntimeDefault` seccomp, a read-only root
filesystem and all capabilities dropped. It has no Kubernetes API token (`automountServiceAccountToken: false`) and no
host access. Its only volume is `mimic-token`. It passes Pod Security `restricted`. To bind a port below 1024 it uses the safe,
namespaced sysctl `net.ipv4.ip_unprivileged_port_start=0`, not a capability. The webhook never injects it
(`mimic.platform.io/inject: disabled`).

**The token of the gateway pod.** The gateway pulls its view from the sidecar API of the controller. For that, the
pod has one projected volume `mimic-token`, mounted read-only at `/var/run/secrets/mimic.platform.io`. It has one
source: a service account token with the audience `mimic.platform.io`, valid for 1 hour (`expirationSeconds: 3600`).
The API server refuses that audience, so the token is useless against the Kubernetes API, and the pod has no API
token. The sidecar API accepts it, and the gateway reads it again for each request. #457 adds no RBAC rule.

**The three allowances of the policy.** The policy of #456 admitted a gateway with no volume and four variables. #457
adds exactly three things, and no other:

- the three variables `MIMIC_CONTROLLER_URL`, `MIMIC_CONTROLLER_CA` and `MIMIC_GATEWAY_NAME`, as literal values. The
  URL must be `https://<controller Service>.<release namespace>.svc:<controller.sidecarApiPort>`. The CA must start
  with `-----BEGIN CERTIFICATE-----` and be at most 16 KiB. The name must be the value of the label
  `mimic.platform.io/gateway`. A `valueFrom` is refused;
- the volume `mimic-token`, with the one projected source above. The policy refuses a second source, a `secret` or
  `configMap` source, another audience, another `expirationSeconds`, a `subPath` and a writable mount;
- the mount of that volume, read-only, at `/var/run/secrets/mimic.platform.io`, and at no other path.

The policy does not admit `MIMIC_MESH_STALE_AFTER` or another tuning variable: a gateway uses the default bounds and
timeouts. The policy reads no Secret, so it checks the form of the CA and not its value. A stolen controller token can
give a gateway another CA. The gateway then trusts a sidecar API that it can reach only at the URL of the chart. A change
of the webhook CA rolls every gateway.

**What the data plane refuses.** The edge refuses ambiguous requests before any backend: both `Content-Length` and
`Transfer-Encoding`, a duplicate or invalid host, dot segments, `\` and `#` in the path, `Upgrade` and `CONNECT`
([Gateway](Gateway#what-the-edge-refuses)). It removes every `x-mimic-*` field from requests and from responses
([Gateway](Gateway#fields-that-the-gateway-strips)). The gateway view leaves out unspecified, loopback, link-local and
multicast pod addresses. A route reaches only Services of its own namespace and Services with a ReferenceGrant.

**Limits of #457.** These are accepted ([the spec](https://github.com/Thaliph/mock-server/blob/main/docs/SPEC.md#111-accepted-limits)):

- **`from: All` shares the host names.** Any namespace can attach a route to such a listener, and can take a more
  specific hostname or a longer path under the host of another namespace. Use `Same`, or a listener with its own
  `hostname` for each tenant.
- **Forwarding fields come from the client.** The gateway adds no `Forwarded` or `X-Forwarded-*` field and passes
  the client's as received. A backend must not trust them. The access line has no client address.
- **A Service can point anywhere.** A namespace user who can write `EndpointSlice`s can point a Service of that
  namespace at any pod address of the cluster, and an attached route then exposes it (as kube-proxy does). Limit the
  RBAC on `EndpointSlice`s, and use the [NetworkPolicy example](Gateway#a-networkpolicy-for-the-gateway-pods).
- **The gateway pod has the identity of its namespace.** Its token is that of the `default` service account. Whoever
  gets into the pod can call the sidecar API as a pod of the Deployment `<gateway>-mimic`: the gateway view, the mesh
  view of that name and its reports. A namespace user who can create pods can make such a token and read the gateway
  view. The namespace is the trust domain.

**HTTPS and Secrets (#458).** The controller reads no Secret, and `#458` adds no RBAC rule. The
kubelet mounts each referenced Secret of the same namespace as a read-only volume
(`mimic-cert-0` to `mimic-cert-15`, at most 16 distinct Secrets) at
`/var/run/mimic/certs/<secret>` with mode `0440` and `fsGroup: 65532`. The admission policy admits
only `optional: true`, `defaultMode: 0440`, `items: [tls.crt, tls.key]`, a read-only mount with no
`subPath`, and `MIMIC_GATEWAY_HTTPS_PORTS` as a literal value.

The gateway terminates TLS with `rustls` and `ring`:

- TLS 1.2 and TLS 1.3 only;
- AEAD cipher suites with ECDHE only (no CBC, no RSA key exchange);
- ALPN `h2` and `http/1.1`;
- no early data (0-RTT) and no client certificate;
- bounded server session cache (no stateless ticket).

See [section 11.1 of the spec](https://github.com/Thaliph/mock-server/blob/main/docs/SPEC.md#111-accepted-limits)
for the accepted limits of `#458` (cross-namespace Secrets, status not showing missing or invalid
Secrets, namespace trust domain for Gateway writers, private keys in gateway memory, rotation delay,
and the 4-turn handshake cap).
- **The gateway view crosses namespaces.** It holds the routes and the backend pod addresses of every namespace
  whose routes attach to the Gateway.
- **A route status tells that a Gateway exists.** A route that names a mimic Gateway of another namespace gets
  `NoMatchingParent` or `NotAllowedByListeners`. A route that names a missing Gateway gets none.
- **No WebSocket and no `CONNECT`.** Both get `501`.
- **Paths are not normalised.** `%2F` (except next to a dot segment), `//`, other percent-encoded bytes and the `;`
  parameters of other segments reach the backend as received.
- **The routing reserve is measured, not enforced in bytes.** A later dependency can make an allocation larger than
  measured, and the kubelet then restarts the pod. A request that waits for a slot of the in-flight cap adds latency
  for every client of that pod. Use replicas, and a load balancer or a WAF for limits per client.
- **A stale view keeps its routes.** While the controller is down, the gateway sends each request to the ClusterIP
  of the backend. A gateway pod that starts while the controller is down never becomes ready.

**What reaches a log, a metric or a status.** No hostname, annotation value or other `spec` value. Only field
paths, annotation keys and identifiers that the API server validated and bounded: namespace, class, listener and
object names, kinds, protocols, ports and counts. An error in a log line is the status reason and code of the API
server, never an object body.

## Virtual machines

With `vm.enabled` (off by default), a workload outside Kubernetes can use mimic ([Virtual machines](VM)).

- **VM listener (8445):** HTTPS, **reachable from outside the cluster**, from `vm.sourceRanges` only. It serves
  four routes: the intermediate certificate, the report push, the list of missing calls and the egress pull. It has its
  own connection cap, rate limit and `TokenReview` limits.
- **VM credential:** a service account token of audience `mimic.platform.io` that is bound to one Secret. If you delete
  the Secret, the token is revoked. The `MimicWorkload` must name the service account in `spec.vm`.
- **Short intermediates:** 1 hour. Thus a revoked credential keeps a CA for at most 1 hour.
- **On the VM:** `mimic-init` runs as root with `CAP_NET_ADMIN` only, and writes one `nft` table. The sidecar runs
  as the user `mimic` with no capability.

Limits:

- A thief of the VM credential can push reports for the workload, and can impersonate HTTPS hosts to its instances
  and to the pods of a Deployment of the same name, until the revocation.
- Root on the VM owns the workload. Each local process can read the redacted data on loopback.
- The node port of the VM listener (`NodePort`, and also `LoadBalancer`) relies on the NetworkPolicy. The network
  plugin must apply it.
- systemd holds the ports 15001 and 15006, so another local user cannot get the traffic of the app. But a local user
  can take the admin port 15100 while the sidecar does not run. The sidecar then does not start.
- A firewall rule of the VM for an inbound port of the app does not match the connection of the client after the
  capture starts
  ([Virtual machines](VM#5-install-on-the-vm)).

## Network

- **Webhook (8443):** open to any source by default, because the API server's address depends on the
  cluster; narrow with `networkPolicy.webhookFrom`. It does not authenticate the API server, has no side
  effect, and bounds clients with `MIMIC_WEBHOOK_MAX_CONNECTIONS` and `MIMIC_WEBHOOK_REQUEST_TIMEOUT`.
  `failurePolicy: Ignore`, `timeoutSeconds: 2`: if it is down, the API server admits the pod without a
  sidecar ([Operations](Operations#pods-without-a-sidecar)).
- **Sidecar API (8444):** HTTPS with the webhook certificate; callers authenticate with a projected
  service-account token of audience `mimic.platform.io` (useless against the Kubernetes API), validated
  by `TokenReview`. Open to any source by default (injected pods can be anywhere); narrow with
  `networkPolicy.sidecarApiFrom`. Per-source rate limit and `TokenReview` limits protect the API server.
- **Admin (8081):** release namespace plus `networkPolicy.metricsNamespaceSelector`.
- **Read API:** bound to loopback, no Service, no NetworkPolicy port. A request with a non-loopback
  peer or a foreign `Host` gets `403`.
- **Valkey:** ingress from the controller only, no egress.
- Sidecar `/discovery` and the TLS-intermediate endpoint are loopback-only and token-authenticated
  respectively.

NetworkPolicies need a CNI that enforces them.

## Accepted limits

The main ones (full list: [the spec](https://github.com/Thaliph/mock-server/blob/main/docs/SPEC.md#111-accepted-limits)):

- **Workload identity is not strongly bound.** A user who can create pods in a namespace can obtain a
  sidecar named after another Deployment of the *same namespace*, push reports into it (within store
  bounds) and get an intermediate CA for it. Other namespaces are out of reach. Treat the namespace as
  the trust boundary.
- A compromised controller, or anyone reading the seed Secret, can impersonate any host to every
  injected pod.
- Redaction is a fixed list plus `spec.discovery.redact`: a secret under an unlisted name **and** in an
  unrecognised form is kept in samples. Non-credential personal data is kept by design.
- The volatile-field sketch holds hashes of values; a low-entropy value left in one could be recovered
  by brute force.
- The AOF file on the PVC is not encrypted by mimic.
- A deleted pod's token works up to 60 s longer (TokenReview cache).
- A user who can create pods can fill the per-namespace share of Valkey (`MIMIC_STORE_MAX_DEPLOYMENTS`);
  once Valkey is full, pushes of every namespace get `503`.
- A pod killed without `SIGTERM` loses its unshipped report.
- Whoever may write `mimicconfigs` in a Service's namespace can abort or delay every injected caller's calls to it;
  a caller cannot opt out of one Service's faults, only turn its whole mesh off. An HTTP/1 caller that leaves a
  delayed request with a body keeps its slot until the delay ends (at most 60 s).
- TLS: the first connection of a client that pins or ships its own roots fails; ECH, STARTTLS and
  TLS-in-`CONNECT` are not intercepted. See [TLS interception](TLS-interception).
- `exec` probes are left as they are; while the sidecar restarts, rewritten app probes can fail.
- Only the `iptables-nft` backend is supported; another tool that installs iptables rules in the same
  pod is not.
- GitOps tools must ignore the `caBundle` of the webhook configuration and the data of the two Secrets.
- Emptying the seed Secret rotates every root CA; running sidecars pass TLS through until recreated.
- **Mesh retries.** An app whose sidecar does not remove `x-mimic-*` (no sidecar, mesh off, inbound TLS) can
  answer a forged refusal bound to its own address: its callers send that request to its sibling pods, at
  most 3 more times, and only requests sent to that pod. A `GET`, `HEAD`, `OPTIONS`, `TRACE`, `PUT` or
  `DELETE` dropped without an answer is sent to another pod, so an app can see one request twice; until the
  retry budget (#446) a reset that every tier propagates can cost 4 tries per tier. A response the sidecar
  cannot frame closes the inbound connection while the mesh is on. See [Mesh](Mesh#limits).
- **Capture is not a security boundary**: an app container with `NET_ADMIN`, or whose image runs as
  UID 1337 without declaring it, escapes the redirection. An app that runs as root can take the UID 1337 with the default
  rights of a container. To prevent this, do both:
  1. Run the app as a user that is not root and not 1337. If it must be root, remove the capabilities `SETUID` and `SETGID`
     (`cap_drop` in Compose, `securityContext.capabilities.drop` in Kubernetes).
  2. Forbid new privileges: `security_opt: ["no-new-privileges:true"]` in Compose, `allowPrivilegeEscalation: false` in
     Kubernetes. **One of the two steps alone is not sufficient.**

  An image that starts as root and then changes its user needs these capabilities: start it directly as this user.
  To stop a hostile app, limit the network outside its container too: a `NetworkPolicy`, or an `internal` network in Compose.
- **Mock.** Whoever may create or edit a `MimicWorkload` in a namespace decides the egress of every
  Deployment there. A mock replays samples with no state across calls. Roll back mimic only out of mock.
- **Load tests.** Requests in flight at a switch out of mock can reach real destinations; the
  application's real datastores are loaded too; load and credentials travel in cleartext. The generator trusts
  an inbound admission refusal on its fields alone, as it trusts `x-mimic-load: ok`, so a server that passes the
  probe can pass refusals off as its own, which gains it nothing more; a refusal never verifies a target. See
  [Load test](Load-test#limits).
- **Admission signals.** `mimic_admission_utilization` counts refused demand and is not capped: any client that
  can reach a pod IP, and a namespace writer that lowers the contract, raise it, and an HPA built on it can be
  driven up to its `maxReplicas`. NetworkPolicy bounds who can reach the pods and `maxReplicas` bounds the cost.
  See [Monitoring](Monitoring#limits).
- **Gateway.** Whoever can create a `Gateway` of the class `mimic` in a listed namespace gets pods of the fixed
  shape and a Service of `gateway.serviceType`, even without RBAC on Deployments or Services. With `LoadBalancer`
  that Service is reachable from outside the cluster. The namespace `ResourceQuota` counts the pods,
  `gateway.maxReplicas` bounds one Gateway, and only a quota on `count/gateways.gateway.networking.k8s.io` bounds
  the number of Gateways. The namespace is the trust domain of a Gateway: a namespace user can label pods
  `mimic.platform.io/gateway: <gateway>` to get traffic from the gateway Service, edit the generated objects, or
  take a generated name first. Each needs rights that already reach the pods and Services of the namespace. The
  policy checks the shape, not the intent ([Gateway](#gateway)). The no-match answer `x-mimic-error: no-route` tells
  any client that the edge is mimic. See [Gateway](Gateway#disable-unlist-upgrade) for what disabling and
  unlisting leave behind.
- **Autoscaling with KEDA** (examples only, mimic installs none of it). Without `keda-auth-policy.yaml`, anyone who
  can write a `ScaledObject` or `ScaledJob` in any namespace gets the external Prometheus token of the
  `ClusterTriggerAuthentication` (#562): apply the policy with `scaledobject-external.yaml`, and use a read-only,
  scoped token. Whoever can write a `ScaledObject` reads any series KEDA's Prometheus holds through the HPA's status;
  a `queryFrom` peer reads every series; the KEDA operator pod is a cluster-wide scaler that can reach any pod; a
  namespace writer can feed a fake series. See [Monitoring](Monitoring#limits).
- **Release.** Images are rebuilt from the tagged commit; arm64 gets image checks and a scan but no kind
  e2e; repository admins can bypass the tag ruleset (a signature names its tag); signing depends on the public
  Sigstore service. This wiki is not versioned: `docs/wiki/` at a release tag documents that release.
