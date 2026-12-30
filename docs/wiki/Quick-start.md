# Quick start

Step 2 of [Get started](Home#get-started). This single page goes from install to discovered APIs, service map,
Grafana dashboards, and access logs. About 10 minutes.

You need a Kubernetes cluster (on a laptop, [Try it on kind](Install#try-it-on-kind)), `kubectl`, `helm`,
`curl` and `jq`. No clone of the repository is needed: the two demo services are three small files
(`service.py`, `users.yaml`, `front.yaml`) that you download at the tag of the release you installed.

## 0. Install mimic

Pre-release OCI charts require `--version`. By default, mimic installs bundled Prometheus, Grafana, and
five dashboards (about 160m CPU and 512Mi memory requested). `ServiceMonitor` and `PodMonitor` are set
to `auto`: they are rendered only when the `monitoring.coreos.com/v1` CRDs exist in the cluster.

```bash
helm install mimic oci://ghcr.io/thaliph/charts/mimic --version 1.0.0-beta.1.rc.1 \
  -n mimic-system --create-namespace
kubectl -n mimic-system rollout status deploy/mimic-controller --timeout=5m
```

For a production cluster with its own monitoring stack, use `values-production.yaml` or add
`--set monitoring.prometheus.enabled=false --set monitoring.grafana.enabled=false`. See [Install](Install)
for details.

```
client pod --> front (service A, 1 replica, injected)
                 |  GET /front/users/<id>  -->  forwards to users
                 v
               users (service B, 2 replicas, injected)
```

All in one namespace, `demo`. `front` forwards `/front/<path>` to `users`, passing `Authorization`,
`X-Tenant-Key` and `Content-Type`. `users` answers `GET` and `PUT /users/<id>` with JSON. Both run stdlib
Python from a ConfigMap, so no image is built. mimic records, for `users`, what it exposes (its inbound
endpoints) and, for `front`, what it exposes and what it calls (its outbound calls to `users`): the next pages
answer those calls from the recording.

## 1. Namespace

The namespace is labelled so that mimic injects every Deployment created in it.

```bash
kubectl create namespace demo
kubectl label namespace demo mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
```

## 2. Deploy the services

The files are the test services of the project; their comments mention names used by its own tests, which you
can ignore. Download them at the tag of the release (here `1.0.0-beta.1.rc.1`) into a scratch directory:

```bash
APPS=https://raw.githubusercontent.com/Thaliph/mock-server/v1.0.0-beta.1.rc.1/scripts/e2e/apps
mkdir -p mimic-demo && cd mimic-demo
curl -fsSLO $APPS/service.py && curl -fsSLO $APPS/users.yaml && curl -fsSLO $APPS/front.yaml
```

`front.yaml` calls `users` by its full name, `users.disc-22.svc`: `disc-22` is the namespace of the project's own
tests. The `sed` below replaces it with the namespace you created above (`demo`); if you picked another name for
that namespace, put it there instead. `front.yaml` also holds a bare `client` pod that only sleeps and that we call
`front` from; a pod with no Deployment is left alone by the webhook (it gets the annotation
`mimic.platform.io/skipped: unsupported-owner`).

```bash
kubectl -n demo create configmap apps-code --from-file=service.py
kubectl -n demo apply -f users.yaml
sed 's/users\.disc-22\.svc/users.demo.svc/' front.yaml | kubectl -n demo apply -f -
```

Wait until everything is ready (the first start pulls the Python image):

```bash
kubectl -n demo rollout status deploy/users --timeout=3m
kubectl -n demo rollout status deploy/front --timeout=3m
kubectl -n demo wait --for=condition=Ready pod/client --timeout=180s
```

Check the injection:

```bash
for app in users front; do
  kubectl -n demo get pod -l app=$app -o jsonpath='{.items[0].spec.initContainers[*].name}{"\n"}'
done
# mimic-init mimic-sidecar mimic-trust-0   (once for each app)
```

## 3. Turn discovery on for `users` and `front`

A Deployment injected by label is in mode `none` by default: proxied, nothing recorded. Creating a
`MimicWorkload` with `spec.mode: discovery` turns recording on, live and without a restart of the pods
(within one pull interval, 60 s by default), and gives you a status to look at (it is also how you set
per-deployment options, see [Configuration](Configuration)):

```bash
kubectl apply -f - <<'EOF'
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: users, namespace: demo}
spec:
  deployment: users
  mode: discovery
---
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: front, namespace: demo}
spec:
  deployment: front
  mode: discovery
EOF
```

In an `enabled` namespace the `MimicWorkload` is not needed for injection; had you labelled the
namespace `selected`, only Deployments named by a `MimicWorkload` would be injected, and existing pods
must be restarted once so the webhook injects the sidecar:

```bash
kubectl -n demo rollout restart deploy/users deploy/front
```

To turn on discovery for a whole namespace without creating one `MimicWorkload` per Deployment, create
one resource with `spec.deployment: "*"` and a UTC RFC 3339 deadline in `spec.discovery.until`:

```yaml
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: namespace-discovery, namespace: demo}
spec:
  deployment: "*"
  mode: discovery
  discovery:
    until: "2027-01-01T00:00:00Z"
    excludeDeployments: [billing]
```

When `now >= until`, each sidecar switches back to `none` even if the controller is disconnected. A
concrete `MimicWorkload` (with mode `none`, `discovery`, or `mock`) always overrides the namespace
policy for that Deployment. `spec.mode: mock` is forbidden on `spec.deployment: "*"`.


## 4. Send traffic

40 `GET`s, then 5 `PUT`s with a body that contains a password and a bearer token:

```bash
kubectl -n demo exec -i client -- python3 - <<'PY'
import json, urllib.request
base = "http://front.demo.svc:8080/front/users"
for n in range(1, 41):
    urllib.request.urlopen(f"{base}/{n}", timeout=10).read()
for n in range(1, 6):
    body = json.dumps({"name": f"user {n}", "password": "s3cret-value"}).encode()
    request = urllib.request.Request(
        f"{base}/{n}", data=body, method="PUT",
        headers={"Content-Type": "application/json", "Authorization": "Bearer abc.def"},
    )
    urllib.request.urlopen(request, timeout=10).read()
print("done")
PY
```

## 5. Wait for the push

Each sidecar posts its report every 30 s (`MIMIC_DISCOVERY_PUSH_INTERVAL`; the first push comes after
a random delay within that interval). The `MimicWorkload` status refreshes every 30 s more
(`MIMIC_STATUS_INTERVAL`). Wait about a minute, or let a loop wait until `users` shows the 45 requests and
`front` its 2 outbound endpoints (it gives up after 3 minutes):

```bash
for i in $(seq 36); do
  [ "$(kubectl -n demo get mimicworkload users -o jsonpath='{.status.discovery.exchanges}')" -ge 45 ] 2>/dev/null &&
  [ "$(kubectl -n demo get mimicworkload front -o jsonpath='{.status.discovery.endpoints.outbound}')" -ge 2 ] 2>/dev/null && break
  sleep 5
done
```

Optional: look at what one pod holds *before* it is shipped. `/discovery` is served on the sidecar
admin port to loopback peers only, so use a port-forward:

```bash
pod=$(kubectl -n demo get pod -l app=users -o jsonpath='{.items[0].metadata.name}')
kubectl -n demo port-forward "pod/$pod" 15100:15100 >/dev/null &
PF1=$!
for i in $(seq 30); do curl -fs localhost:15100/discovery >/dev/null && break; sleep 1; done
curl -s localhost:15100/discovery | jq '.exchanges'
kill $PF1
```

After a push is acknowledged, the shipped counters and samples leave the local report, so this number
drops back to what was recorded since.

## 6. Read the merged reports

The read API listens on port 8080, on the loopback of each controller pod only (port 8081, the admin port, is
the one on the Service). Reach it with a port-forward (Kubernetes RBAC on `pods/portforward` in the release
namespace is the authentication); the loop waits until the forward answers:

If a forward on 8080 from an earlier step is still running, a new one fails with "address already in use" while
`curl` quietly talks to the old one. Check `jobs` first, or stop it with `pkill -f 'port-forward.*8080'`.

```bash
kubectl -n mimic-system port-forward deploy/mimic-controller 8080:8080 >/dev/null &
PF=$!
for i in $(seq 30); do curl -fs localhost:8080/v1/workloads >/dev/null && break; sleep 1; done

curl -s localhost:8080/v1/workloads | jq
curl -s localhost:8080/v1/workloads/demo/users | jq
```

```json
{
  "workloads": [
    {"deployment": "front", "endpoints": 4, "exchanges": 90, "last_push": "2026-11-02T10:00:20.000Z",
     "namespace": "demo", "sample_bytes": 83900},
    {"deployment": "users", "endpoints": 2, "exchanges": 45, "last_push": "2026-11-02T10:00:21.000Z",
     "namespace": "demo", "sample_bytes": 41230}
  ]
}
```

(Numbers and times in the outputs below are illustrative.) `front` has 4 endpoints: the 2 it exposes and the 2 it
calls. First `users`, what it exposes. The merged report is the stored report document. List the endpoints it
holds (inbound, by the application port `8080`), with their status counts:

```bash
curl -s localhost:8080/v1/workloads/demo/users/report > report.json
jq '.scopes.inbound["8080"].root.literals.users.param.endpoints | map_values(.statuses)' report.json
# { "GET": {"200": 40}, "PUT": {"200": 5} }
```

That is `GET /users/{users_id}` and `PUT /users/{users_id}`: the ids were recognised as a parameter and
named after the preceding segment. The report also holds the response schemas, volatile fields,
latency histograms and up to 20 redacted samples per endpoint. More in
[Reading the API](Reading-the-API).

Now `front`: the endpoint list tells the inbound endpoints (what `front` exposes) from the outbound ones (what it
calls, with the `authority` it called):

```bash
curl -s localhost:8080/v1/workloads/demo/front/endpoints |
  jq -c '.endpoints[] | {direction, authority, method, template, exchanges}'
```

```
{"direction":"inbound","authority":null,"method":"GET","template":"/front/users/{users_id}","exchanges":40}
{"direction":"inbound","authority":null,"method":"PUT","template":"/front/users/{users_id}","exchanges":5}
{"direction":"outbound","authority":"users.demo.svc:8080","method":"GET","template":"/users/{users_id}","exchanges":40}
{"direction":"outbound","authority":"users.demo.svc:8080","method":"PUT","template":"/users/{users_id}","exchanges":5}
```

The outbound rows are the egress of `front`, recorded per destination ([Egress aggregation](Egress-aggregation)):
it is what mock mode answers from, on the next page. Their OpenAPI document is `outbound-<authority>`
(`curl -s localhost:8080/v1/workloads/demo/front/openapi | jq -c .documents` lists the ids).

Check that the secrets are not there (in `users`; `front` is the same):

```bash
grep -c 's3cret-value' report.json    # 0
grep -o 'Bearer mimic-token' report.json | sort -u
# Bearer mimic-token
```

Or look at it in the browser, with the same port-forward: open <http://localhost:8080/ui/>. The
Workloads tab lists `demo/front` and `demo/users` with their mode and a link to the `MimicWorkload` that
configures each (its spec as YAML and its status); pick
`demo/users`, then its document (or open the Endpoints tab, pick `demo/users` and filter its endpoints by method or template); `demo/front` lists its outbound calls with an Authority column. Swagger UI shows `GET` and `PUT /users/{users_id}` with the recorded
examples and the `http_bearer` security scheme (never the token). The raw OpenAPI 3.1 file is
`curl -s localhost:8080/v1/workloads/demo/users/openapi/inbound-8080`.

## 7. See it in kubectl

```bash
kubectl -n demo get mimicworkload
```

```
NAME    MODE        ENDPOINTS   PODS   LAST PUSH   MODE PODS
front   discovery   4           1      25s         1
users   discovery   2           2      25s         2
```

`MODE PODS` is the number of pods that follow the mode ([Mock mode](Mock-mode)). `ENDPOINTS` is the count of inbound and outbound endpoints together (`front` shows 4: 2 it exposes and 2 it calls), `PODS` the pods that pushed within the last 5 minutes
(`MIMIC_STATUS_POD_WINDOW`), `LAST PUSH` the age of the last applied push. The full status of `users` (`front` also has
`endpoints.outbound: 2`):

```bash
kubectl -n demo get mimicworkload users -o jsonpath='{.status}' | jq
```

```json
{"discovery": {"endpoints": {"inbound": 2}, "exchanges": 45, "lastPushTime": "2026-11-02T10:00:21Z",
 "pods": 2, "sampleBytes": 41230, "totalEndpoints": 2},
 "mode": {"mode": "discovery", "otherPods": 0, "pods": 2}}
```

The port-forward is no longer needed; stop it (later pages start it again when they need it):

```bash
kill $PF; wait $PF 2>/dev/null
```

## 8. Open the UI, service map, Grafana, and access logs

Use non-conflicting local ports so the forwards never clash with an application on `8080`:

```bash
# Controller UI and service map (loopback of the pod)
kubectl -n mimic-system port-forward deploy/mimic-controller 18080:8080 >/dev/null &
open http://localhost:18080/ui/
open http://localhost:18080/ui/map

# Bundled Grafana (user: admin; five dashboards pre-provisioned)
kubectl -n mimic-system get secret mimic-grafana-admin -o jsonpath='{.data.admin-password}' | base64 -d; echo
kubectl -n mimic-system port-forward svc/mimic-grafana 13000:3000 >/dev/null &
open http://localhost:13000/

# Bundled Prometheus targets
kubectl -n mimic-system port-forward svc/mimic-prometheus 19090:9090 >/dev/null &
open http://localhost:19090/targets

# Confirm traffic crosses the sidecar proxy via access logs
kubectl -n demo logs deploy/front -c mimic-sidecar --tail=20
```

See [Access logs](Access-logs) for `jq` filters and [Monitoring](Monitoring) for the dashboard list and metric names.

## Next

Do not delete anything yet: the next pages reuse `demo/users` and `demo/front`; the clean-up is the last step of
[Reading the API](Reading-the-API#clean-up).

- Step 3 of Get started: answer the outbound calls of `front` from what was recorded, with `users` switched off:
  [Mock mode](Mock-mode). Then [Load test](Load-test).
- Hide more header or field names: `spec.discovery.redact` in [Configuration](Configuration).
- Why `GET /users/{users_id}` and not one endpoint per id: [Discovery and redaction](Discovery-and-redaction).
- Nothing shows up: [Troubleshooting](Troubleshooting).
