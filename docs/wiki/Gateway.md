# Gateway

The **mimic Gateway** brings north-south traffic into the cluster through a Gateway API `Gateway` (milestone M6,
#456). For each `Gateway` of the class `mimic`, the controller creates a gateway `Deployment`, a `Service` and a
`PodDisruptionBudget` in the namespace of the Gateway. The gateway pods run `mimic-sidecar` in the gateway role.
The controller writes the standard Gateway API status of the class and of each Gateway.

**What the gateway does.** It accepts HTTP connections on the listener ports of the Gateway. It sends each request
to a backend of an `HTTPRoute` that is attached to the Gateway, with the routing of the [mesh](Mesh#routes): weights,
retries, timeouts, mirrors, the breaker and the header modifiers. A request that matches no route gets `404`,
`x-mimic-error: no-route` and `content-length: 0`. HTTPS listeners terminate TLS with Secrets of the same namespace
([HTTPS listeners](#https-listeners)).

GRPCRoute, TLSRoute, TCPRoute, UDPRoute and ListenerSets are v2. The contract is section 7.10 of
[the spec](https://github.com/Thaliph/mock-server/blob/main/docs/SPEC.md#710-the-mimic-gateway-m6).

## Before you start

The gateway is **off by default**. The chart renders it only when all of these are true. If one is missing, the
chart fails with a message that names it.

| Requirement | Why |
|---|---|
| `mesh.enabled: true` (the default) | The data plane of the gateway is the mesh client. |
| `image.digest` set | The admission policy of the gateway pins the image by its digest. A released chart sets it. From a checkout, set it yourself. |
| `gateway.namespaces` not empty | Only the Gateways of these namespaces get objects. Each namespace must exist at install: the chart renders a RoleBinding in it. |
| The Gateway API CRDs, standard channel, at install | The chart checks them with `.Capabilities.APIVersions`. Install them as [Install](Install#gateway-api-optional) shows. |

The gateway pods are never injected (their pods have the label `mimic.platform.io/inject: disabled`). They pass Pod
Security `restricted`, so a namespace of `gateway.namespaces` can enforce `restricted`. An injected app in the same
namespace still needs `privileged` for `mimic-init`.

## Enable it

```bash
helm upgrade mimic oci://ghcr.io/thaliph/charts/mimic --version <version> -n mimic-system --reset-then-reuse-values \
  --set gateway.enabled=true --set 'gateway.namespaces={shop}'
```

| Value | Default | Meaning |
|---|---|---|
| `gateway.enabled` | `false` | Renders the GatewayClass `mimic`, its RBAC, its admission policy and the controller variables `MIMIC_GATEWAY_*`. |
| `gateway.namespaces` | `[]` | Namespaces whose Gateways get objects (`MIMIC_GATEWAY_NAMESPACES`). Each must exist at install. |
| `gateway.serviceType` | `ClusterIP` | `type` of every gateway Service: `ClusterIP`, `NodePort` or `LoadBalancer` (`MIMIC_GATEWAY_SERVICE_TYPE`). |
| `gateway.maxReplicas` | `10` | Highest replica count that a Gateway can ask for (`MIMIC_GATEWAY_MAX_REPLICAS`), 1 to 100. |
| `gateway.maxConnections` | `512` | Connections that one gateway pod serves at once (`MIMIC_GATEWAY_MAX_CONNECTIONS`, given to the pod as `MIMIC_MAX_CONNECTIONS`). It must fit the memory limit: see [the memory rule](#the-memory-rule). |
| `gateway.admittedAnnotations` | `[]` | Annotation keys that a mutating webhook of your platform adds to the gateway objects, for example `cloud.google.com/neg`. The admission policy admits these keys. The controller never writes them. |
| `gateway.resources` | requests `100m` / `128Mi`; limit memory `448Mi` | `resources` of the gateway container (`MIMIC_GATEWAY_RESOURCES`). It must have `limits.memory`. |

With `gateway.enabled: false` the chart renders none of these objects. The controller then watches no Gateway API
object other than those of the mesh (`HTTPRoute`, `ReferenceGrant`).

The chart creates the GatewayClass `mimic` with `controllerName: mimic.platform.io/gateway-controller` and no
`parametersRef`. A cluster admin can create other GatewayClasses with the same `controllerName`. The controller
handles all of them as mimic classes.

## Create a Gateway

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata:
  name: web
  namespace: shop
spec:
  gatewayClassName: mimic
  listeners:
    - name: http
      protocol: HTTP
      port: 80
```

```bash
kubectl apply -f web-gateway.yaml
kubectl -n shop wait --for=condition=Programmed gateway/web --timeout=60s
kubectl -n shop get gateway web
```

The Gateway is `Programmed` when its Deployment has an available replica and its Service has an address. After a
change of its listeners, it is `Programmed` again when the rollout ends and no old pod is left. A gateway
pod is ready only when it holds a view of its routes ([Readiness](#readiness-without-a-view)). A Gateway with no route
has an empty view, so it is ready. Send a request from a pod in the cluster that has `curl`:

```bash
curl -si http://web-mimic.shop/
```

The answer is `404` with `x-mimic-error: no-route` and `content-length: 0`, because no route is attached yet.

A port below 1024 needs no capability. The gateway pod sets the safe, namespaced sysctl
`net.ipv4.ip_unprivileged_port_start=0`, which Pod Security `restricted` permits.

## Quick start: route traffic to a Service

An `HTTPRoute` attaches to a Gateway with `parentRefs`. This route sends `shop.example.com` to the Service `store`:

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata:
  name: store
  namespace: shop
spec:
  parentRefs:
    - name: web
  hostnames:
    - shop.example.com
  rules:
    - backendRefs:
        - name: store
          port: 80
```

```bash
kubectl apply -f store-route.yaml
kubectl -n shop get httproute store -o json | jq '.status.parents'
curl -si -H 'Host: shop.example.com' http://web-mimic.shop/
```

The route has no `namespace` in `parentRefs`, so it names the Gateway `web` of its own namespace. Within a few
seconds the request reaches a ready pod of `store`. The matches, weights, retries, timeouts, mirrors and header
modifiers of a rule are those of the mesh ([Mesh](Mesh#routes)).

The gateway sends the request to the pod addresses of the Service, not to its ClusterIP.

### The protocol of the backend: `appProtocol`

The gateway always sends cleartext to a backend. The first row that applies gives the protocol:

| Backend and request | Protocol to the backend |
|---|---|
| The Service port has `appProtocol: kubernetes.io/h2c` | HTTP/2 with prior knowledge, for each client |
| The client uses HTTP/1.1 | HTTP/1.1 |
| The client uses HTTP/2 with prior knowledge on an `HTTP` listener | HTTP/2 with prior knowledge |
| The client uses HTTP/2 on an `HTTPS` listener, for gRPC | HTTP/2 with prior knowledge |
| The client uses HTTP/2 on an `HTTPS` listener, for another request | HTTP/1.1 |

So a browser on HTTP/2 can use a backend that knows only HTTP/1.1. If your backend needs HTTP/2, set the field on its
Service port:

```yaml
apiVersion: v1
kind: Service
metadata: {name: ledger, namespace: shop}
spec:
  selector: {app: ledger}
  ports:
    - name: grpc
      port: 9090
      appProtocol: kubernetes.io/h2c
```

Set it on each gRPC port. Without it, a gRPC request on HTTP/2 still reaches the backend on HTTP/2. But if the pod does
not answer in HTTP/2, the client gets `502` `invalid-response`: the gateway does not try another pod and does not eject
this one.

The gateway ignores every other value of `appProtocol`. The sidecars ignore the field: they keep the protocol of the
application.

### Redirects

A rule with the filter `RequestRedirect` answers the client with a redirect. No request goes to a backend. This route
sends each request of the `http` listener to HTTPS:

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: to-https, namespace: shop}
spec:
  parentRefs: [{name: web, sectionName: http}]
  hostnames: [shop.example.com]
  rules:
    - filters:
        - type: RequestRedirect
          requestRedirect: {scheme: https, statusCode: 301}
```

| Field of `requestRedirect` | Values | Without the field |
|---|---|---|
| `scheme` | `http`, `https` | the scheme of the listener |
| `hostname` | a DNS name, without a wildcard | the host of the request |
| `port` | 1 to 65535 | the well-known port of `scheme`, else the port of the listener |
| `statusCode` | 301, 302, 303, 307, 308 | 302 |
| `path` | `ReplaceFullPath` or `ReplacePrefixMatch`: empty, or a path that starts with `/`. At most 1024 bytes of printable ASCII, without a space, `?`, `#` and `\` | the path of the request |

- The query of the request stays in the `Location`.
- The rule must have no `backendRefs`, no `RequestMirror` and no second redirect.
- `ReplacePrefixMatch` needs exactly one match, of type `PathPrefix`.
- A `ResponseHeaderModifier` applies to the answer, but it cannot change `Location`.
- The controller refuses another value with `Accepted: False`, `UnsupportedValue`, and the path of the field.
- The sidecars do not support this filter. A route with a Service parent and a redirect is not programmed for that parent.
- `mimic_mesh_requests_total` counts the redirects with `backend="redirect"`. The gateway writes at most 10 access lines
  for them each second.
- A request whose `Location` would be longer than 16 KiB gets `414`.

> **Port of the `Location`.** A Service or a load balancer can map port 443 to another listener port. With `scheme: https`
> and no `port`, the `Location` has no port, so the client uses 443. Set `port` if the clients use another port.

### Which routes attach: `allowedRoutes`

A listener decides which namespaces can attach routes to it with `allowedRoutes.namespaces.from`:

| `from` | Routes that can attach |
|---|---|
| `Same` (the default) | Routes of the namespace of the Gateway only. |
| `All` | Routes of any namespace. |
| `Selector` | Refused: the listener gets `UnsupportedValue` ([What is refused](#what-is-refused-and-why)). |

```yaml
listeners:
  - name: http
    protocol: HTTP
    port: 80
    allowedRoutes:
      namespaces:
        from: All
```

> **Limit.** With `from: All`, any namespace can attach a route to the listener. Such a route can take a more
> specific `hostname`, or a longer path, under the host of the route of another namespace. The oldest route wins only
> on an exact tie. To keep tenants apart, use `Same`, or give each tenant a listener with its own `hostname`.

A ReferenceGrant is not needed to attach a route. `allowedRoutes` is the consent of the owner of the Gateway.

### A backend in another namespace

A route can send to a Service of another namespace only if that namespace has a ReferenceGrant:

```yaml
apiVersion: gateway.networking.k8s.io/v1beta1
kind: ReferenceGrant
metadata:
  name: allow-shop-routes
  namespace: payments
spec:
  from:
    - group: gateway.networking.k8s.io
      kind: HTTPRoute
      namespace: shop
  to:
    - group: ""
      kind: Service
```

Without the grant, the route has `ResolvedRefs: False`, reason `RefNotPermitted`, and a request to that backend gets
`500` with `x-mimic-error: invalid-backend`. Within seconds of the grant, requests reach the backend. The route
stays attached while one of its backends is not valid.

### Reading the status of a route and of a listener

```bash
kubectl -n shop get httproute store -o json | jq '.status.parents[] | select(.controllerName == "mimic.platform.io/gateway-controller")'
kubectl -n shop get gateway web -o json | jq '.status.listeners[] | {name, attachedRoutes}'
```

Each route has one entry in `status.parents` for each Gateway that it names, with the `controllerName`
`mimic.platform.io/gateway-controller` and two conditions. The first row that applies gives `Accepted`:

| `Accepted` | Reason | Message | Cause |
|---|---|---|---|
| `False` | `NoMatchingParent` | `gateway is not accepted` | The Gateway has `Accepted: False`. |
| `False` | `NoMatchingParent` | `no listener matches sectionName or port` | No accepted listener has the `sectionName` or the `port` of the `parentRefs` entry. |
| `False` | `UnsupportedValue` | the message of the [mesh](Mesh#routes) | The route has a field that mimic does not support. |
| `False` | `NotAllowedByListeners` | `no listener allows routes from namespace <ns>` | The `allowedRoutes` of the listeners refuse the namespace of the route. |
| `False` | `NoMatchingListenerHostname` | `no listener hostname intersects the route hostnames` | The listener `hostname` and the route `hostnames` have no host in common. |
| `True` | `Accepted` | | The route attaches to each listener that allows it and whose hostname intersects. |

`ResolvedRefs` is `True` when every backend is a valid Service of a namespace that agrees (the same namespace, or a
ReferenceGrant). Else it is `False` with `RefNotPermitted`, `InvalidKind` or `BackendNotFound`. A route that names
a Gateway of a mimic class in a namespace that is not in `gateway.namespaces` gets no entry. A route that names a
missing Gateway gets none either.

`attachedRoutes` of a listener is the number of `Accepted` routes that attach to it. A status message holds only
listener names, port numbers, namespace names and field paths. It never holds a hostname, so a route author of
another namespace cannot read the hostnames of the listeners.

## How the gateway chooses a route

1. **Edge checks and strip.** The gateway refuses the requests of [the next section](#what-the-edge-refuses). It removes
   the fields of [the strip](#fields-that-the-gateway-strips).
2. **Listener.** The request host is the authority of the request with its port and one trailing dot removed, in
   lower case. The gateway tries the listeners of the port from the most specific hostname to the least: exact
   hostnames first (the longest first), then wildcards (the longest first), then the listener without `hostname`. The
   first listener whose hostname matches the host is the listener. A request never uses a less specific listener when
   a more specific one matches. A host with no listener gets `404` `no-route`.
3. **Route.** On that listener, the route hostnames go from the most specific to the least. For equal hostnames, the
   match precedence of Gateway API applies, then the oldest route. The first rule whose hostname and match fit the
   request wins. No rule gives `404` `no-route`.

`*.example.com` matches `a.example.com` and `a.b.example.com`, not `example.com`. An IP literal as host matches only
a listener or a route with no hostname.

## What the edge refuses

The edge judges each request before any route. The gateway sends nothing of a refused request to a backend. Each
refusal has `x-mimic-error` with the reason and an empty body. On HTTP/1 the answer has `connection: close`, and the
connection closes after it. On HTTP/2 only the stream ends.

| Request | Answer | Why |
|---|---|---|
| `Content-Length` and `Transfer-Encoding` together | `400` `invalid-request` | The two fields can give two lengths. This is the base of request smuggling. |
| A `Transfer-Encoding` other than the one coding `chunked`, or any `Transfer-Encoding` in HTTP/1.0 | `400` `invalid-request` | The gateway and a backend can frame the body in two ways. |
| No authority, more than one `Host`, or an authority that is not a host name or an IP literal | `400` `invalid-request` | The host chooses the listener and the route. It must be one value. |
| An absolute-form target whose authority differs from `Host`, or an HTTP/2 `host` that differs from `:authority` | `400` `invalid-request` | The gateway and a backend can choose two hosts. |
| A path with a `.` or `..` segment (plain or `%2e`, also with a `;` or `%3b` parameter such as `..;x`, or next to `%2F` such as `..%2F`), or with `\`, `%5c` or `#` | `400` `invalid-request` | A backend can read another path than the one that the route matched. |
| A method of more than 64 bytes | `400` `invalid-request` | The gateway keeps several copies of the method while the request is in progress. |
| A head that is not valid HTTP/1 (for example an `obs-fold`) | `400` `invalid-request` | The head reader refuses it. |
| A head of more than 64 KiB (48 KiB on HTTP/2), or HTTP/2 heads in progress on one connection that use more than 96 KiB of memory | `431` `invalid-request` | The memory of a held connection is bounded ([the memory rule](#the-memory-rule)). |
| `Upgrade` (any value) or the method `CONNECT` | `501` `unsupported` | The gateway does not relay WebSocket or tunnels. |

The gateway does not normalise other paths. `%2F` in other places, `//`, other percent-encoded bytes and the `;`
parameters of other segments reach the route match and the backend as received. A backend that decodes them can see another path than the one that the route matched.

The refusals write at most 10 access lines per second for each reason, then one WARN
([Access logs](Access-logs#what-the-lines-do-not-tell)). The metrics count every refusal.

## Fields that the gateway strips

- **Request.** Before the route match, the gateway removes every field whose name starts with `x-mimic-` (any case)
  and every `mimic-load-run` field. A route match, a header modifier, a backend or a mirror never sees them. So a
  client cannot send `x-mimic-error: overloaded` or `mimic-load-run` through the gateway.
- **Response.** The gateway removes every `x-mimic-*` field of the response of a backend. It writes only its own
  `x-mimic-error`, with the reason, on its own answers and on a refusal of the mesh that it passes on after the last
  try. A response never has `x-mimic-endpoint` or `x-mimic-origin`, so no pod address or pod name reaches a client.

## Fields that the gateway forwards

The gateway adds no `Forwarded`, `X-Forwarded-For`, `X-Forwarded-Proto` or other forwarding field. It also adds no
`Server`, `Date` or `Via`. It passes the `Forwarded` and `X-Forwarded-*` fields of the client as received. So a
backend must not trust them. The access line of the gateway has no client address, and behind kube-proxy the peer
address is often a node address. Put a load balancer or a proxy that sets these fields in front of the gateway if a
backend needs the client address.

## Readiness without a view

The gateway pulls its view (the routes of its Gateway and the pods of their backends) from the controller. `/readyz`
on port 15100 answers `200` when every listener is bound **and** the pod holds a view. Before its first view, the
pod answers each request `404` `no-route` and is not ready. So a gateway pod that starts while the controller is down
never becomes ready, and its Gateway stays `Programmed: False`, reason `Pending`.

A pod that holds a view keeps it while the controller is down. When the view is older than 60 s (the default of
`MIMIC_MESH_STALE_AFTER`, which the admission policy does not let a gateway change), the routes still apply, but each try goes to the ClusterIP of the backend and not to a pod address. A headless Service
has no ClusterIP, so it keeps the pods of the stale view.

On `SIGTERM`, `/readyz` answers `503` at once. The listeners keep accepting for `MIMIC_GATEWAY_DRAIN_DELAY` (default
`5s`), so that kube-proxy and load balancers remove the pod first. Then the gateway drains the open connections within
the rest of `MIMIC_SHUTDOWN_GRACE`.

## A NetworkPolicy for the gateway pods

The chart renders no NetworkPolicy for the gateway pods. Without one, a gateway pod can reach any address of the
cluster, and a Service of a namespace can point at any pod address (an `EndpointSlice` that a namespace user writes).
The gateway then sends to that address. This policy limits both. The names below are for the Gateway `web` of the
namespace `shop`, with one listener on port 80, a monitoring stack in the namespace `monitoring`, the release in
`mimic-system` and backends in `shop` and `payments`. Change them to your own:

```yaml
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: web-mimic-gateway
  namespace: shop
spec:
  podSelector:
    matchLabels:
      app.kubernetes.io/name: mimic-gateway
      mimic.platform.io/gateway: web
  policyTypes: [Ingress, Egress]
  ingress:
    # The listener ports of the Gateway: any client.
    - ports:
        - {port: 80, protocol: TCP}
    # The admin port (health, /metrics): the monitoring namespace only.
    - from:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: monitoring
      ports:
        - {port: 15100, protocol: TCP}
  egress:
    # DNS (the gateway resolves the name of the controller Service).
    - to:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: kube-system
          podSelector:
            matchLabels:
              k8s-app: kube-dns
      ports:
        - {port: 53, protocol: UDP}
        - {port: 53, protocol: TCP}
    # The sidecar API of the controller (controller.sidecarApiPort, 8444 by default).
    - to:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: mimic-system
          podSelector:
            matchLabels:
              app.kubernetes.io/instance: mimic
              app.kubernetes.io/name: mimic-controller
      ports:
        - {port: 8444, protocol: TCP}
    # The backends: the namespaces of the Services that the routes name. Any port, since each pod has its own.
    - to:
        - namespaceSelector:
            matchExpressions:
              - {key: kubernetes.io/metadata.name, operator: In, values: [shop, payments]}
```

- **Ports and labels.** The selector is the label set of the gateway pods (`app.kubernetes.io/name: mimic-gateway`
  and `mimic.platform.io/gateway: <gateway>`). The listener ports are the `port` of each accepted listener, and the
  admin port is always 15100 (`mimic-admin`). Add one `ports` entry for each listener port. The controller labels
  and the port 8444 are those of the default release `mimic` (`helm template` renders them). If your release has
  another name, change `app.kubernetes.io/instance`. If you set `controller.sidecarApiPort`, change the port.
- **Source of the clients.** The first ingress rule has no `from`, so any client can reach the listener port. For a
  `ClusterIP` Gateway, add a `from` with the namespaces of your clients. For a `LoadBalancer` or `NodePort`
  Service, the source address that the policy sees depends on your CNI and on `externalTrafficPolicy`: test it
  before you narrow it.
- **Kubelet probes.** The probes of the Deployment use port 15100. Most CNIs allow the traffic of the kubelet of the
  node to its pods. If yours does not, add the node address range to the rule of port 15100.
- **The controller.** The controller NetworkPolicy of the chart admits port 8444 from any source unless you set
  `networkPolicy.sidecarApiFrom`. If you set it, add the namespace of the gateway to it.
- **Backends.** The gateway sends to pod addresses on the port that the pod listens on (`targetPort`), which is not
  always the port of the Service. So the last rule names namespaces and no port. To narrow it, add `ports` or a
  `podSelector`. A pod outside these namespaces is out of reach, also when a Service of a namespace points at it.
- A CNI without NetworkPolicy support ignores the object.

## The generated objects

The Deployment, the Service and the PodDisruptionBudget have **one name**:

- `<gateway>-mimic`, when that is a DNS-1035 label of at most 63 characters (GEP-1762);
- else a hashed form: the Gateway name with `.` changed to `-`, a `g` prefix if it does not start with a letter,
  cut to 46 characters, trailing `-` removed, then `-`, the first 10 hex digits of the SHA-256 of the Gateway
  name, and `-mimic`.

| Gateway | Generated name |
|---|---|
| `web` | `web-mimic` |
| `web.prod.example` | `web-prod-example-f17b22d722-mimic` |
| `1web` | `g1web-bac40f31e8-mimic` |

The three objects are in the namespace of the Gateway. They have these labels:

- `app.kubernetes.io/managed-by: mimic`;
- `app.kubernetes.io/name: mimic-gateway`;
- `mimic.platform.io/gateway: <gateway>`;
- `gateway.networking.k8s.io/gateway-name: <gateway>`;
- `gateway.networking.k8s.io/gateway-class-name: <class>`.

Each object has one owner reference to the Gateway (`controller: true`, no `blockOwnerDeletion`). When you delete
the Gateway, the garbage collector deletes the three objects.

| Object | What it holds |
|---|---|
| Deployment | The replicas (below), strategy `RollingUpdate` with `maxSurge: 1` and `maxUnavailable: 0`, one topology spread constraint on `kubernetes.io/hostname` (`ScheduleAnyway`). One container `gateway`: the image of the sidecar, `MIMIC_ROLE=gateway`, `MIMIC_GATEWAY_PORTS` (the distinct ports of the accepted listeners), `MIMIC_LOG` (the log level of the injected sidecars). One container port per listener port, and `15100` named `mimic-admin`. Readiness `/readyz` and liveness `/healthz` on port 15100. |
| Service | The `type` of `gateway.serviceType`. One port per distinct accepted listener port, ascending, named `<protocol>-<port>` in lower case (`http-80`), with `targetPort` equal to the port. Nothing else: no `externalIPs`, `loadBalancerIP`, `loadBalancerSourceRanges`, `loadBalancerClass`, `externalTrafficPolicy`, `sessionAffinity` or `publishNotReadyAddresses`. The admin port 15100 is never a Service port. |
| PodDisruptionBudget | The same selector, `maxUnavailable: 1`. |

The controller applies the objects again on each change of the Gateway, of its class or of its objects, and at least
every 5 minutes. It uses server-side apply (field manager `mimic-gateway`, `force: true`). An apply that changes
nothing writes nothing, so the two controller replicas agree without a resource version change.

**Managed objects.** An object is managed when it has the labels `app.kubernetes.io/managed-by: mimic` and
`mimic.platform.io/gateway: <gateway>`. The controller never changes or deletes an object of the generated name that
is not managed. In that case, the Gateway gets `Programmed: False`, reason `Invalid`. A managed object of an older
Gateway of the same name (another UID) is adopted by the next apply.

**Deletion.** The controller deletes the managed objects of a Gateway in these cases:

- the Gateway is not accepted;
- the Gateway left the mimic classes;
- a managed Deployment or Service names no Gateway of its namespace (with its PodDisruptionBudget).

The controller deletes nothing before its first full list of `gateways`, `deployments` and `services`. It deletes
nothing while the `gateways` CRD is absent.

## Replicas

The default is `min(2, gateway.maxReplicas)` replicas. To change it, set the annotation
`mimic.platform.io/replicas` in `spec.infrastructure.annotations` of the Gateway:

```yaml
spec:
  gatewayClassName: mimic
  infrastructure:
    annotations:
      mimic.platform.io/replicas: "3"
```

The value must be a decimal integer from 1 to `gateway.maxReplicas`, with no sign and no leading zero. `0`, `+3`,
`03`, `2.0` and `two` make the Gateway `Accepted: False`, reason `InvalidParameters`. The controller does not read
the annotations in `metadata.annotations` of the Gateway.

There is **no autoscaling** of the gateways. The apply forces the replica count, so the controller undoes an HPA or a
`kubectl scale` on a gateway Deployment at the next reconcile (at most 5 minutes later).

## The Service type

One value, `gateway.serviceType`, sets the `type` of every gateway Service of the cluster. A Gateway cannot choose
its own type.

> **Warning.** With `LoadBalancer`, every Gateway of a listed namespace gets an address outside the cluster. Whoever
> can create a Gateway of the class `mimic` in a listed namespace gets that Service, even without RBAC on Services.

The controller does not copy labels or annotations to the Service, so no cloud load balancer annotation reaches it.
The Gateway lists in `status.addresses`:

- for `ClusterIP` and `NodePort`, the `clusterIPs` of the Service (type `IPAddress`);
- for `LoadBalancer`, the ingress `ip`s (type `IPAddress`), then the ingress `hostname`s (type `Hostname`).

The list holds at most 16 addresses. It is empty while the Gateway is not programmed, but it stays during
`rollout in progress`.

## Reading the status

```bash
kubectl get gatewayclass mimic -o jsonpath='{.status.conditions}' | jq
kubectl -n shop get gateway web -o json | jq '.status.conditions'
kubectl -n shop get gateway web -o json | jq '.status.listeners[] | {name, attachedRoutes, conditions}'
kubectl -n shop get gateway web -o jsonpath='{.status.addresses}'
```

**GatewayClass.** The controller writes the status of each GatewayClass with the `controllerName` of mimic:

| `Accepted` | Reason | Message | When |
|---|---|---|---|
| `True` | `Accepted` | | The class is valid. |
| `False` | `Unsupported` | `name longer than 63 characters` | The name does not fit the `gateway-class-name` label. |
| `False` | `InvalidParameters` | `parametersRef is not supported` | The class has a `parametersRef`. |

The controller writes no `SupportedVersion` condition and no `supportedFeatures`: they need a CRD read.

**Gateway `Accepted`.** The first row that applies gives the condition:

| # | When | `Accepted` | Reason | Message |
|---|---|---|---|---|
| 1 | The class has `Accepted: False` | `False` | `InvalidParameters` | `GatewayClass <name> is not accepted` |
| 2 | A field that mimic does not support ([What is refused](#what-is-refused-and-why)) | `False` | `UnsupportedValue` | `unsupported: <field path>`, the first in document order |
| 3 | `spec.addresses` is not empty | `False` | `UnsupportedAddress` | `spec.addresses is not supported` |
| 4 | `spec.infrastructure.parametersRef`, or a replicas value that is not valid | `False` | `InvalidParameters` | the field, and `must be 1 to <max>` for the replicas |
| 5 | No listener is accepted | `False` | `ListenersNotValid` | `no valid listener` |
| 6 | Some listeners are not accepted | `True` | `ListenersNotValid` | the names of those listeners |
| 7 | Else | `True` | `Accepted` | |

A Gateway of a mimic class in a namespace that is not in `gateway.namespaces` gets no condition, no status and no
object. mimic does not serve it, so it does not write to it.

**Gateway `Programmed`.** The first row that applies gives the condition:

| When | `Programmed` | Reason | Message |
|---|---|---|---|
| The Gateway is not accepted | `False` | `Invalid` | `not accepted` |
| An object of the generated name is not managed | `False` | `Invalid` | `<kind> <name> exists and is not managed by mimic` |
| The Deployment is missing, its `observedGeneration` is below its `generation`, or no replica is available | `False` | `Pending` | `<a> of <r> replicas available` |
| The Deployment has a `ReplicaFailure` condition `True` | `False` | `NoResources` | `replica creation failed` |
| No address: the Service is missing, has no `clusterIPs`, or a `LoadBalancer` has no ingress | `False` | `AddressNotAssigned` | `no address assigned` |
| The listeners changed, and an old pod is still there | `False` | `Pending` | `rollout in progress` |
| Else | `True` | `Programmed` | `<a> of <r> replicas available` |

**Listeners.** Each entry of `status.listeners` has `name`, `supportedKinds`, `attachedRoutes` and four conditions:

- `Accepted`: `True` for an `HTTP` listener that mimic supports; else `False` with the reason of the next section.
- `ResolvedRefs`: `False`, `InvalidRouteKinds` when `allowedRoutes.kinds` has a kind other than `HTTPRoute`. The
  listener stays accepted, with `supportedKinds` that holds `HTTPRoute` only. Else `True`.
- `Conflicted`: always `False`, `NoConflicts`. The CRD makes port, protocol and hostname unique.
- `Programmed`: `True` when the listener is accepted and the Gateway is programmed. `False`, `Invalid` when the
  listener is not accepted. Else `False`, `Pending`.

`attachedRoutes` is the number of routes that attach to the listener ([Reading the status of a route and of a
listener](#reading-the-status-of-a-route-and-of-a-listener)).

**What the messages hold.** A status message holds only field paths, annotation keys and identifiers that the API
server validated and bounded (names, kinds, protocols, ports, replica counts). It never holds a hostname, an
annotation value or another `spec` value. Messages are cut to 1024 bytes. Only a Gateway of a mimic class in a
namespace of `gateway.namespaces` gets a status.

## What is refused, and why

mimic refuses a field that it cannot apply in full. It never applies a Gateway in part. A Gateway that is not
accepted has no objects.

| Field | Result | Why |
|---|---|---|
| A namespace not in `gateway.namespaces` | No status and no object | The cluster admin opts namespaces in. The controller has RBAC only there, and it keeps only the namespace, name and class of such a Gateway. |
| A name longer than 63 characters | Gateway `UnsupportedValue` | It does not fit the label values of the generated objects. |
| A `spec` larger than 64 KiB | Gateway `UnsupportedValue` | The controller keeps only the key, generation and class of such a Gateway. |
| A field that the controller does not know, at any level of `spec` | Gateway or listener `UnsupportedValue` | mimic cannot apply a field that it does not know. The controller keeps only its path. |
| `spec.tls` | Gateway `UnsupportedValue` | HTTPS comes with #458. |
| `spec.allowedListeners` with `namespaces.from` other than `None` | Gateway `UnsupportedValue` | ListenerSets are v2. A `ListenerSet` that names a mimic Gateway gets no status from mimic. |
| `spec.infrastructure.labels` | Gateway `UnsupportedValue` | The controller does not copy labels to the generated objects. |
| A key of `spec.infrastructure.annotations` other than `mimic.platform.io/replicas` | Gateway `UnsupportedValue` (the key is named, never the value) | The controller does not copy annotations, so no cloud load balancer annotation reaches the Service. |
| `spec.addresses` | Gateway `UnsupportedAddress` | The address comes from the Service. |
| `spec.infrastructure.parametersRef` | Gateway `InvalidParameters` | Not supported. |
| `protocol: HTTPS` with a cross-namespace `certificateRef`, non-`Secret` ref, or `tls.mode: Passthrough` | Listener `RefNotPermitted`, `InvalidCertificateRef`, or `UnsupportedValue` | See [HTTPS listeners](#https-listeners) and [Security](Security#gateway). |
| `protocol` `TLS`, `TCP`, `UDP` or another | Listener `UnsupportedProtocol`, message `protocol <p> is not supported` | v2. |
| Port `15100` | Listener `PortUnavailable` | It is the admin port of the gateway pod. |
| `filters` on a listener | Listener `UnsupportedValue` | Not supported. |
| `allowedRoutes.namespaces.from: Selector` | Listener `UnsupportedValue` | It needs a cluster-wide Namespace read, which the controller does not have. |

## HTTPS listeners

An `HTTPS` listener terminates TLS with a TLS `Secret` (`tls.crt` and `tls.key`) in the same
namespace as the Gateway. Each file can be at most 64 KiB.

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata:
  name: web
  namespace: shop
spec:
  gatewayClassName: mimic
  listeners:
    - name: https
      protocol: HTTPS
      port: 443
      hostname: shop.example.com
      tls:
        mode: Terminate
        certificateRefs:
          - name: shop-tls
```

With **cert-manager**, issue `shop-tls` into the same namespace as the Gateway:

```yaml
apiVersion: cert-manager.io/v1
kind: Certificate
metadata:
  name: shop-tls
  namespace: shop
spec:
  secretName: shop-tls
  dnsNames:
    - shop.example.com
  issuerRef:
    name: letsencrypt-prod
    kind: ClusterIssuer
```

- **SNI and `421` misdirected response.** The gateway reads the `server_name` (SNI) of the
  ClientHello in lower case and removes one trailing dot. An IP literal counts as no SNI. It picks
  the first `HTTPS` listener on the port whose `hostname` matches the SNI, in specificity order.
  After the handshake, the gateway checks the request `Host` against the listeners. If `Host` picks
  a different listener than the SNI listener, the gateway answers `421` with
  `x-mimic-error: misdirected` and an empty body. On HTTP/1.1 the connection closes. On HTTP/2 it
  stays open, and the client sends the request again on a new connection.
- **Rotation and delay.** The gateway polls `<MIMIC_GATEWAY_CERT_DIR>/<secret>` every
  `MIMIC_GATEWAY_CERT_POLL` (default `10s`) and reloads changed files without a restart. The
  kubelet syncs a changed Secret after its sync period, often 1 to 2 minutes. Open connections keep
  their certificate until they close, and resumed TLS sessions do not show the new certificate. If a
  new pair fails to load, the gateway keeps the last loaded pair.
- **Missing or invalid Secret.** The controller reads no Secret, so a listener with a missing or
  invalid Secret keeps `ResolvedRefs: True` and `Programmed: True`. Gateway pods stay ready and
  `HTTP` listeners keep serving. Handshakes for that listener fail. Each pod writes one WARN
  `gateway certificate not loaded` (`secret`, `reason`) per streak (`missing`, `too_large`,
  `invalid`, `unsupported_key`, or `key_mismatch`) and reports the Secret state in
  `mimic_gateway_certificates{state}` (`loaded`, `stale`, `missing`, `invalid`).
- **HTTP/2 and HTTP/1.1.** ALPN offers `h2`, then `http/1.1`. Browsers and gRPC clients get HTTP/2.
  A client without ALPN gets HTTP/1.1. See
  [The protocol of the backend](#the-protocol-of-the-backend-appprotocol).

### Refused cases and accepted limits (#458)

- **No cross-namespace certificates.** A pod can mount only a Secret of its own namespace, so a
  `certificateRefs` entry with another `namespace` gets `ResolvedRefs: False`, `RefNotPermitted`,
  even when a `ReferenceGrant` exists. Copy the Secret into the namespace of the Gateway.
- **Non-Secret refs and `Passthrough`.** A ref whose kind is not `Secret` gets
  `InvalidCertificateRef`. `tls.mode: Passthrough` is refused.
- **No mixed protocols on one port.** An `HTTP` listener and an `HTTPS` listener cannot share a
  port (`ProtocolConflict`).
- **At most 16 Secrets per Gateway.** A Gateway can mount at most 16 distinct Secret names across
  all listeners.
- **One certificate per listener.** The gateway presents the first loaded certificate in the
  listener's `certificateRefs`. Use one listener per hostname.
- **Keys and namespace trust.** Any user who can write a Gateway in a listed namespace can name
  any TLS Secret of that namespace. The gateway process holds the private keys in memory.
- **Handshake flood CPU.** At most 4 handshakes hold a cryptographic turn at once, so probes and
  `HTTP` listeners keep answering. During a flood, handshakes that get no turn within
  `MIMIC_GATEWAY_HEADER_TIMEOUT` fail. Use a load balancer with per-client limits.

## The gateway pod

`mimic-sidecar` with `MIMIC_ROLE=gateway` installs nothing: no iptables rules, no trust, no state file. It records
nothing and mocks nothing. It binds `0.0.0.0:<port>` and `[::]:<port>` for each port of `MIMIC_GATEWAY_PORTS`. It
serves HTTP/1.1 and HTTP/2 (with prior knowledge on an `HTTP` listener, with ALPN on an `HTTPS` listener). If a bind fails, the process exits 1 with one ERROR
`gateway listener failed` that names the port.

The listeners face clients that mimic does not trust, so they have bounds:

| Bound | Value |
|---|---|
| Connections over all listeners | `MIMIC_MAX_CONNECTIONS`, which the controller sets from `gateway.maxConnections` (default 512); the gateway closes the next ones at accept |
| Socket buffers | `SO_RCVBUF` and `SO_SNDBUF` set to 16 KiB before `listen` (autotuning off; ~32 KiB each on Linux) |
| Time for a request head | `MIMIC_GATEWAY_HEADER_TIMEOUT` (default `10s`), from the accept and again after each answer, for HTTP/1 and HTTP/2. An HTTP/2 connection that sends no `HEADERS` is closed at this timeout. |
| Size of a request head | 64 KiB, or 48 KiB on HTTP/2, else `431` or the connection is closed. On HTTP/2 also 128 field lines, else `431` without the field `x-mimic-error` and without an access line. A browser can send each cookie in its own field line, and each one counts. |
| Heads in progress on one HTTP/2 connection | 96 KiB of memory together, else `431`. Each byte counts twice, a byte of the path three times, and each field line adds about 200 bytes. Eight requests with 40 field lines and 2 KiB each fit, or two requests of 20 KiB. A path of about 32 KiB is the longest. |
| Trailers of an HTTP/2 request | 8 field lines and 1 KiB, else the stream is reset with `PROTOCOL_ERROR` |
| Idle keep-alive connection | closed after `MIMIC_GATEWAY_IDLE_TIMEOUT` (default `60s`), once the connection has had its first answer |
| HTTP/2 | 8 concurrent streams (one connection holds at most 8 routed requests, #765), a 48 KiB header list, connection and stream windows of 64 KiB, adaptive windows off, a 16 KiB send buffer, read backpressure while kernel writes stall, the reset-flood limits of `hyper`, and a budget of 100 requests that the client resets or breaks, or that an HTTP/1.1 backend answers before the end of the body, for each connection, plus 10 each second (over it, the connection closes with the INFO line `the client reset or did not end too many requests`) |

The refusals of the gateway (`no-route`, `invalid-request`, `unsupported` and `misdirected`) and its redirects write at
most 10 access lines per second for each reason (`redirect` for the redirects), so a flood of bad requests writes one WARN `refusal log limit reached` with the count of the lines not
written ([Access logs](Access-logs#what-the-lines-do-not-tell)).

The controller sets only `MIMIC_ROLE`, `MIMIC_GATEWAY_PORTS`, `MIMIC_LOG`, `MIMIC_MAX_CONNECTIONS`,
`MIMIC_CONTROLLER_URL`, `MIMIC_CONTROLLER_CA`, `MIMIC_GATEWAY_NAME` and (when the Gateway has a served
`HTTPS` listener) `MIMIC_GATEWAY_HTTPS_PORTS`, so the gateway pods use the defaults of the other
variables. The admission policy admits no other value, so the gateway view has the default bounds (1024 Services,
10 000 endpoints, 4 MiB) and the timeouts are the defaults.

### The memory rule

One held connection uses at most 768 KiB of the gateway pod's cgroup memory (process memory and kernel socket buffers
together). The worst case is an HTTP/2 connection with TLS: 8 requests that wait, one more request head without its end,
and a client that does not read the answers. The worst load of our tests uses about 700 KiB. Leave more room if your pods send answers with more than 40 field lines: they are not
in this maximum. The process itself uses at most 48 MiB: 32 MiB for the process, 8 MiB for
the retry and mirror bodies and 8 MiB for 256 mirror copies. To keep this value, the gateway does not mirror a request with a
very large head (about 15 KiB, or less with many field lines), and counts it as `skipped_limit`. So
`gateway.maxConnections` × 768 KiB + 48 MiB must fit `gateway.resources.limits.memory`:

| `limits.memory` | Highest `gateway.maxConnections` |
|---|---|
| `128Mi` | 106 |
| `192Mi` | 192 |
| `256Mi` | 277 |
| `448Mi` (default) | 533 |
| `512Mi` | 618 |

The chart fails when the cap does not fit, or when `gateway.resources` has no `limits.memory`. The controller
checks the same rule on `MIMIC_GATEWAY_MAX_CONNECTIONS` and exits 2. The cap counts every client together: a
client with many source addresses can fill it. Per-source limits belong to a load balancer or a WAF in front of
the gateway.

`/readyz` on port 15100 answers `200` when every listener is bound. On `SIGTERM`, `/readyz` answers `503`, the
listeners accept no new connection, and the gateway drains the open connections within `MIMIC_SHUTDOWN_GRACE`. The gateway pod
serves `/metrics` on port 15100 with `component="gateway"` ([Monitoring](Monitoring#gateway-metrics)).

## Diagnose HTTPRoutes

Use the read-only controller endpoint to inspect why each `HTTPRoute` attaches or does not attach to a `Gateway` parent.
The response keeps Gateway API parents (`gateway_routes`) separate from GAMMA mesh `Service` parents (`gamma_mesh_routes`).

```bash
kubectl -n mimic-system port-forward deploy/mimic-controller 8080:8080
curl -s "http://localhost:8080/v1/gateway/routes?namespace=demo"
```

The optional `namespace` filter must be a DNS-1123 name (`400` on invalid input, `403` on an unauthorized namespace when
`MIMIC_UI_AUTHZ_POLICY` is set). When `namespace` is omitted, unauthorized namespaces are removed from the answer.
Each `gateway_routes` entry reports `accepted`, `resolved_refs`, `programmed`, candidate `listeners`, and `backends`
with observed request counts and distinct reasons (`Programmed`, `RefNotPermitted`, `NoMatchingListenerHostname`,
`BackendNotFound`, `NotAllowedByListeners`, `NoMatchingParent`, `UnsupportedValue`).

## Disable, unlist, upgrade

> **Warning.** Delete the Gateways before you set `gateway.enabled: false`, or before you remove a namespace from
> `gateway.namespaces`. After that change, the controller has no RBAC in the namespace. The gateway objects there
> keep running without reconcile until their Gateway is deleted.

- **Upgrade.** A new image digest, new `gateway.resources` or a new gateway variable changes every generated pod
  template. Each gateway Deployment then rolls, with `maxUnavailable: 0`. During a chart upgrade, the new admission
  policy refuses the applies of an old controller replica with the old digest. The old replica logs
  `gateway reconcile failed` until it is replaced.
- **Uninstall.** The status that mimic wrote on the Gateways and GatewayClasses stays after `helm uninstall`.

## Limits

See [Security](Security#gateway) for the RBAC, the admission policy and the accepted limits of the gateway, and
[Troubleshooting](Troubleshooting#gateway) for the reasons and log lines.
