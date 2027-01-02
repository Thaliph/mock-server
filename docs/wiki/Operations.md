# Operations

Names assume the Helm release is called `mimic`; replace `mimic` with your release name otherwise.

Audience: ops.

## Health probes

| Component | Port | Paths |
|---|---|---|
| Controller | 8081 | `/healthz` (process alive), `/readyz` (ready), `/metrics` |
| Sidecar | 15100 | same, plus `/discovery` (loopback only) |

The controller is **ready** only when the webhook certificate is loaded, the `MimicWorkload` cache is
synced and the TLS seed is loaded. Its readiness does not depend on Valkey: the webhook injects pods
while Valkey is down. The metric `mimic_valkey_up` is 1 while Valkey answers and 0 while it does not.
The sidecar is ready once its listeners are bound (app containers start after that); its readiness
does not depend on the controller.

## Metrics

OpenMetrics text on `/metrics` of each admin port. `metrics.serviceMonitor.enabled` and
`metrics.podMonitor.enabled` default to `auto` (rendered when the Prometheus Operator CRDs exist); set them to
`true` to require them ([Monitoring](Monitoring)). Authority labels are capped per direction and metric
(`MIMIC_METRICS_MAX_AUTHORITIES`, overflow is `(other)`); no label carries a namespace, deployment or
pod on the controller.

### Both components

| Metric | Type | Labels |
|---|---|---|
| `mimic_build_info` | gauge (1) | `component`, `version` |
| `mimic_log_lines_dropped_total` | counter | none |

### Sidecar

| Metric | Type | Labels |
|---|---|---|
| `mimic_http_requests_total` | counter | `direction`, `protocol`, `authority`, `status_class` |
| `mimic_http_request_duration_seconds` | histogram (time to response head) | `direction`, `authority`, `status_class` |
| `mimic_proxy_connections_total` | counter | `direction`, `protocol`, `authority` |
| `mimic_proxy_bytes_total` | counter | `direction`, `protocol`, `flow` |
| `mimic_tcp_connections_total` | counter | `direction`, `result` (`ok`, `connect_error`, `loop`, `no_original_dst`) |
| `mimic_accept_errors_total` | counter | `direction` |
| `mimic_tls_connections_total` | counter | `interception` |
| `mimic_tls_passthrough_destinations` | gauge | none |
| `mimic_tls_intermediate_expiry_timestamp_seconds` | gauge | none |
| `mimic_tls_intermediate_requests_total` | counter | `result` (`ok`, `error`, `mismatch`) |
| `mimic_mock_relayed_total` | counter | `port` (destination port of relayed opaque TCP in mock, up to 32 values then `other`) |
| `mimic_discovery_exchanges_total` | counter | `direction`, `result` (`recorded`, `not_found`, `invalid`, `endpoint_limit`, `dropped`, `panic`) |
| `mimic_discovery_bodies_total` | counter | `direction`, `part`, `result` (`parsed`, `empty`, `opaque`, `too_large`, `encoding`, `invalid`, `budget`) |
| `mimic_discovery_samples_total` | counter | `direction`, `result` (`kept`, `budget`, `stripped`; `replaced`, `rejected` reserved) |
| `mimic_discovery_redactions_total` | counter | `location` (`path`, `query`, `header`, `body`), `rule` |
| `mimic_discovery_endpoints` | gauge | `direction` |
| `mimic_discovery_sample_bytes` | gauge | none |
| `mimic_discovery_pushes_total` | counter | `result` (`ok`, `duplicate`, `too_large`, `rejected`, `error`, `inbound_only`: a version 2 report answered `400` or `507`, followed by the inbound-only fallback) |
| `mimic_discovery_last_push_timestamp_seconds` | gauge | none (0 before the first acknowledged push) |

### Controller

| Metric | Type | Labels |
|---|---|---|
| `mimic_sidecar_api_requests_total` | counter | `endpoint`, `result` |
| `mimic_tls_seed_loaded` | gauge | none (1 once loaded) |
| `mimic_store_writes_total` | counter | `result` (`ok`, `conflict`, `error`, `refused`) |
| `mimic_store_write_duration_seconds` | histogram | none |
| `mimic_store_report_bytes` | histogram (4Ki to 64Mi) | none |
| `mimic_store_pushes_total` | counter | `result` (`applied`, `duplicate`) |
| `mimic_store_sessions_total` | counter | `end` (`final`: sidecar closed its session with a `"final": true` push at `SIGTERM`; `expired`: session expired in `:sessions` without a final push after `MIMIC_STATUS_POD_WINDOW`) |
| `mimic_store_refused_total` | counter | `kind` (`endpoint`, `sample`), `reason` (`endpoint_limit`, `budget`) |
| `mimic_store_evicted_total` | counter | `kind` |
| `mimic_store_samples_total` | counter | `direction` (`inbound`, `outbound`), `result` (`observed`, `retained`, `dropped_budget`, `dropped_endpoint_limit`, `dropped_authority_limit`, `evicted`) |
| `mimic_store_expired_total` | counter | `kind` |
| `mimic_status_updates_total` | counter | `result` (`ok`, `error`) |
| `mimic_status_deployment_reads_total` | counter | `result` (`ok`, `not_found`, `error`) |
| `mimic_ui_requests_total` | counter | `route` (route pattern or `other`), `code` (read API and UI listener) |
| `mimic_ui_render_duration_seconds` | histogram | `route` (parse and render of a stored report for `endpoints`, `openapi` and a document) |
| `mimic_ui_skipped_total` | counter | `reason` (`meta-unreadable`: a list entry left out) |

Webhook metrics (controller):

| Metric | Type | Labels |
|---|---|---|
| `mimic_webhook_admissions_total` | counter | `result` (`injected`, `skipped`, `error`), `reason` (for example `ok`, `not-selected`, `malformed`, `seed-not-loaded`, and the skip reasons of [Concepts](Concepts#injection-which-pods) such as `host-network`) |
| `mimic_webhook_certificate_expiry_timestamp_seconds` | gauge | none (expiry of the webhook serving certificate; the controller renews it 30 days before) |

Starting alerts (tune to taste):

| Alert on | Meaning |
|---|---|
| `mimic_discovery_pushes_total{result="error"}` rising, or `time() - mimic_discovery_last_push_timestamp_seconds` large on a sidecar that has traffic | Reports are not reaching the controller |
| `mimic_store_writes_total{result="error"}` rising | Valkey unavailable or full |
| `mimic_store_refused_total`, `mimic_store_evicted_total` rising | A deployment hit the store limits |
| `mimic_store_sessions_total{end="expired"}` rising | Sidecars stopped without a final discovery push (for example node loss, `SIGKILL`, or a pod unreachable for `MIMIC_STATUS_POD_WINDOW`). Compare with `end="final"`, which counts clean `SIGTERM` shutdowns. `WARN session expired without final report` names the pod and session. |
| `mimic_discovery_exchanges_total{result="dropped"}` or `{result="panic"}` | Discovery is losing records |
| `mimic_webhook_certificate_expiry_timestamp_seconds - time()` under a few days | The webhook certificate is not being renewed |
| `mimic_webhook_admissions_total{result="error"}` rising | Admissions failing; the `reason` label says why: `too-large`, `unreadable`, `cache-not-synced`, `patch`, `seed-not-loaded`, `ca-not-loaded`, `root` or `malformed` |
| `mimic_tls_seed_loaded == 0` | Webhook cannot issue injections that need the seed |
| `mimic_log_lines_dropped_total` rising | stdout cannot keep up; log lines are being dropped |
| `mimic_tls_intermediate_expiry_timestamp_seconds - time()` small, non-zero | Intermediate not renewed |

### The UI

The UI is on the read API listener (`MIMIC_UI_ADDR`, loopback of each controller pod): reach it with
`kubectl -n mimic-system port-forward deploy/mimic-controller 8080:8080` and open
`http://localhost:8080/ui/`. Same access rule as the read API: whoever may use `pods/portforward` in
the release namespace sees every namespace's discovered data. A render (the `endpoints` and
`openapi` routes) parses the stored report on a blocking thread, at most 2 at once per replica; the
others wait, and the list, workload and report routes are not held up by them. No log line is written per request.
`mimic_ui_skipped_total{reason="meta-unreadable"}` counts list entries left out because their
`:meta` does not parse (also logged). Rising `mimic_ui_requests_total{code="500"}` or `{code="503"}`
means a stored value that does not parse or Valkey unavailable (see [Troubleshooting](Troubleshooting)).

## Logs

JSON, one object per line on stdout, fields flattened at the top level: `timestamp`, `level`, `target`,
`message`, plus event fields. Level from `MIMIC_LOG` (`controller.logLevel`,
`inject.sidecarLogLevel`). No level shows the lines of the target `kube_client::client` under `ERROR`, because they can
hold whole objects of the cluster. The controller writes `object not readable, skipped` with the kind, the namespace and
the name when it cannot read an object. It then works as if the object did not exist. For a
`MimicWorkload`, this means that its application is no longer mocked. Correct the object: the next change makes it count again.
Lines go through a bounded queue (8192) and are dropped, not blocked,
when stdout cannot keep up.

| `target` | Lines |
|---|---|
| `access` | One per HTTP exchange (`message` `http exchange`) and per opaque/TLS connection (`connection`): `direction`, `protocol`, `dst`, `authority`, `method`, `path` (no query), `status`, `result`, `duration_ms`, `head_ms`, `bytes_in`, `bytes_out`, `tls`, `interception` |
| `discovery` | `endpoint discovered`, `template absorbed`, push events |
| `sidecar_api` | One per request: `endpoint`, `namespace`, `pod`, `deployment` (for `/v1/mesh/certificate`, `application`), `result` (`ok`, `duplicate`, `unauthenticated`, `forbidden`, `invalid`, `too_large`, `rate_limited`, `push_limit`, `deployment_limit`, `unavailable`) |
| `tls` | `tls passthrough` |

Header values, cookies, query strings and bodies are never logged. Try:

```bash
kubectl -n mimic-system logs deploy/mimic-controller | jq -c 'select(.level != "DEBUG")'
kubectl -n demo logs <pod> -c mimic-sidecar | jq -c 'select(.target=="access")'
```

Every field of the access lines, and `jq` recipes for status classes, authorities, slow calls, mock results and
load-marked requests, are on [Access logs](Access-logs).

Key messages:

| Level | Message | Source | Meaning / action |
|---|---|---|---|
| ERROR | `controller stopped` / `sidecar stopped` | both | The process exited on error. |
| ERROR | `stored report unreadable` / `stored meta unreadable` / `stored pods unreadable` | controller | Corrupt Valkey value; see [Troubleshooting](Troubleshooting). |
| INFO | `mock asset pinned` | controller | A pin through the UI: `namespace`, `deployment`, `asset` (the digest) and `outcome` (`created` or `exists`). |
| ERROR | `store writer failed` | controller | A writer panicked; pushes of its batch got `503`. Report it. |
| ERROR | `tls ca mismatch` | sidecar | No interception until the pod is recreated. |
| ERROR | `trust volume not published` | sidecar | No interception. |
| ERROR | `recorder panic` | sidecar | One exchange skipped; counted `panic`. |
| ERROR | `redirection failed` | `mimic-init` | The pod's traffic is not captured. |
| WARN | `valkey unreachable` / INFO `valkey reachable` | controller | `mimic_valkey_up` changes. Readiness does not change. |
| WARN | `valkey primary refused` (`host`) | controller | The Sentinels named a primary that is not one of their hosts. The controller does not connect to it. |
| WARN | `valkey command failed`, `valkey connection failed` | controller | Once per failure streak. |
| WARN | `store write kept conflicting` | controller | Five optimistic attempts lost; pushes get `503` and are retried. |
| WARN | `store limit reached`, `store evicted` | controller | Once per deployment and reason per process. |
| WARN | `status not updated` | controller | Valkey unavailable; status left as is. |
| WARN | `session expired without final report` | controller | A sidecar session expired without a final push (`mimic_store_sessions_total{end="expired"}`); fields `namespace`, `deployment`, `pod`, `session`. |
| WARN | `report push failed` | sidecar | Once per failure streak; INFO `report push recovered` follows. |
| WARN | `report rejected` (`status`) | sidecar | The controller refused the report (400, 405, 507); it is dropped. |
| WARN | `report not shipped` | sidecar | Shutdown ended before the last report was acknowledged; it is lost. |
| WARN | `endpoint limit reached`, `sample budget full` | sidecar | Discovery is now partial. |
| WARN | `grace period over` (sidecar, with `connections`), `grace period over, closing remaining connections` and `grace period over, closing remaining webhook connections` (controller and runtime) | sidecar, controller | Connections were still open at the end of `MIMIC_SHUTDOWN_GRACE`. |
| WARN | `tls passthrough`, `tls roots skipped`, `tls exclude truncated` | see [TLS interception](TLS-interception) | |
| INFO | `report shipping disabled` | sidecar | No `MIMIC_CONTROLLER_URL`: nothing is shipped. |

## Sizing

| What | Default | Guidance |
|---|---|---|
| Valkey memory limit | `1Gi` (`maxmemory` 768Mi) | Watch `mimic_store_report_bytes` and Valkey `used_memory`. A deployment's report is bounded by the store limits (512 endpoints per direction, 4Mi of samples); up to 50 deployments per namespace. Raise `valkey.resources.limits.memory` for many deployments. During a write Valkey holds the old report, the staged copy (temporary `:stage:` keys, gone after the write or 60 s) and the new one: size `maxmemory` for about 3x a report per deployment being written (two writes per controller replica at once). |
| Valkey PVC | `4Gi` | At least twice `maxmemory`, see [AOF rewrites](#aof-rewrites-and-sizing). |
| Controller memory limit | `768Mi` | The pushes the 32Mi push body budget lets through at once, each held until its write ends, plus allocator headroom. |
| Sidecar memory limit | `128Mi` | Samples up to 16Mi, capture up to 8Mi, plus proxy state. Raise `inject.sidecarResources.limits.memory` for many endpoints or connections. |
| Connections | 16384 per direction per sidecar | Further ones wait in the accept backlog; never refused. |
| Sidecar API | 10 requests/s per source, burst 20; push body max 32Mi | Over the rate: `429` with `Retry-After: 1`. |

Pushes go every 30 s per pod, so controller load grows with pods, not traffic.

## Valkey

- **Persistence.** AOF on a PVC (`valkey.persistence.enabled`). With `false` the store is lost when the
  pod restarts; sidecars rebuild it from new traffic. The AOF is not encrypted by mimic: it holds
  redacted reports only; use an encrypted StorageClass.
- **High availability.** With `valkey.ha.enabled` (on in the production overlay), the chart runs 3 Valkey
  pods, each with a Sentinel container. One pod is the primary. The Sentinels promote a replica when the
  primary does not answer for 5 s. The controller reads the primary from the Sentinels
  (`MIMIC_VALKEY_SENTINELS`), and accepts it only at one of their hosts. A failover can lose the
  writes of the replication lag. Injection does not use Valkey in either setup. To see the primary:

  ```bash
  kubectl -n mimic-system exec mimic-valkey-0 -c valkey -- valkey-cli ROLE
  ```

  To upgrade an existing release from a single Valkey to Valkey HA, see
  [Upgrade from single Valkey to Valkey HA](#upgrade-from-single-valkey-to-valkey-ha).

- **`noeviction`.** Valkey runs with `maxmemory` at 75 % of its limit and `maxmemory-policy noeviction`.
  When full it refuses writes: pushes get `503` and sidecars keep merging locally within their bounds,
  rather than evicting part of a deployment. Free space by letting data expire, resetting keys, or
  raising the limit. Check with:

  ```bash
  kubectl -n mimic-system exec mimic-valkey-0 -- valkey-cli CONFIG GET maxmemory
  kubectl -n mimic-system exec mimic-valkey-0 -- valkey-cli INFO memory
  ```

  (`REDISCLI_AUTH` is set in the container, so `valkey-cli` authenticates.)

- **Reset.** The store holds discovery data and, for a deployment in `mock`, its mocks: the egress
  answer is its `:outbound` and `:grpc` keys, or the `:asset:<sha256>` key when `spec.mock.asset`
  pins an asset. A reset of the keys of a deployment, or of a Valkey without persistence, empties
  its mock, and the pinned assets go with it. Every mocked call of that deployment then gets `599`.
  The sidecar writes one WARN `mock set emptied` and counts
  `mimic_egress_pulls_total{result="emptied"}`: alert on them. To get the mocks back, leave the
  deployment in `discovery` until its traffic fills the store again, or keep a persistent Valkey.
  A pinned asset does not come back from traffic: pin it again, or point `spec.mock.asset` at a new one.
  A deployment in `mock` keeps its outbound data without an age limit (`MIMIC_STORE_TTL` applies
  to its inbound data). To delete that data, leave `mock` or reset the keys of the deployment. A
  new `spec.discovery.redact` name applies to the samples that are already stored at the next push
  of the deployment. A deployment in `mock` that no pod pushes for keeps its old samples as they
  were stored: reset its data after you add a name, if the old samples must go at once. All mimic
  keys start with `mimic:v1:`.
  One deployment:

  ```bash
  kubectl -n mimic-system exec mimic-valkey-0 -- sh -c \
    'valkey-cli --scan --pattern "mimic:v1:{demo/users}:*" | xargs -r valkey-cli DEL'
  ```

  (The image is Alpine, so `sh` and `xargs` exist.) Also remove the deployment from the indexes:

  ```bash
  kubectl -n mimic-system exec mimic-valkey-0 -- valkey-cli ZREM mimic:v1:workloads demo/users
  kubectl -n mimic-system exec mimic-valkey-0 -- valkey-cli ZREM mimic:v1:ns:demo users
  kubectl -n mimic-system exec mimic-valkey-0 -- valkey-cli ZREM mimic:v1:ns:demo:missing users
  kubectl -n mimic-system exec mimic-valkey-0 -- valkey-cli ZREM mimic:v1:ns:demo:pulls users
  ```

  A push that arrives during the delete re-creates part of the data; this is harmless. Everything:
  the same scan with pattern `mimic:v1:*`. Sidecars rebuild from new traffic; counters restart from
  zero. Standalone Valkey 9.0 or later is required; cluster mode is not supported.

### AOF rewrites and sizing

Valkey rewrites the AOF in a forked child while the old file is still in use, so a rewrite briefly
needs both on disk, and copy-on-write pages in memory for what changes meanwhile. The rules:

- **Volume:** `valkey.persistence.size` at least twice `maxmemory`, that is **1.5 times
  `valkey.resources.limits.memory`** (`maxmemory` is 75 % of the limit). The defaults (`1Gi`
  limit, `768Mi` `maxmemory`, `4Gi` volume) leave a margin of 2.5Gi; a limit above about 2.67Gi needs a
  larger volume, and the volume is immutable after install
  ([Install](Install#known-issue-upgrading-a-chart-installed-from-an-earlier-main-build-293)).
  A full volume stops the rewrite and then the appends, and pushes get `503`.
- **Memory:** the 25 % of the limit above `maxmemory` (`256Mi` by default) is the headroom of the
  child's copy-on-write pages and buffers. Pushes arrive every 30 s per pod, so few pages change
  during a rewrite, but with a store near `maxmemory` watch `used_memory` and the container's
  working set; if a rewrite is OOM-killed, raise the memory limit (and the volume with it).
## Retention

Data of a deployment expires `MIMIC_STORE_TTL` (30 days) after its last applied push; endpoints and
samples not seen for that long (counted in whole days) are dropped at the next push
(`mimic_store_expired_total`). Pod entries expire after `min(24 h, TTL)`. Keys outlive a deleted
Deployment until the TTL, and a Deployment re-created with the same name continues them. The read API
cannot delete anything. The chart does not expose `MIMIC_STORE_TTL`.

## Scaling the controller

The controller is stateless; run two or more replicas (`controller.replicas`, default 2). Replicas
converge on one webhook certificate and one TLS seed, any replica can receive any push (applied once,
by sequence number), and each computes the status (no leader; a pod count can differ by one at a window
edge). `PodDisruptionBudget` `maxUnavailable: 1` and preferred anti-affinity spread them. Do not scale
to 0: the webhook then fails open, and each new pod in the selected scope starts without a sidecar.
See [Pods without a sidecar](#pods-without-a-sidecar).

A controller pod that stops still answers the webhook. It waits 5 s before `SIGTERM` (`preStop`
sleep) while the Service removes its endpoint. After `SIGTERM`, each kept-alive connection closes
with its next answer. With two or more replicas, a rolling update thus gives no pod without a
sidecar, except in the cases of [Pods without a sidecar](#pods-without-a-sidecar). The same is true for a node drain
(measured on a cluster of 4 nodes). You can also drain the two nodes of the controller at the same time: the
`PodDisruptionBudget` evicts one replica at a time.

It is not true when the cluster needs more than 5 s to remove an endpoint. A stopped or overloaded `kube-proxy` on the
node of the API server can cause this. Look for pods without a sidecar after an update or a drain.

## Pods without a sidecar

A pod without a sidecar is outside the mesh. mimic never makes pod creation fail. The webhook
fails open (`failurePolicy: Ignore`, `timeoutSeconds: 2`).

**Causes.**

1. No controller replica answers within 2 s. The controller is down, unready or slow. The API server
   admits the pod without a change. The pod has no mimic annotation.
2. A client holds the connections of the webhook, or a NetworkPolicy blocks port 8443. The effect
   is the same as cause 1. An unedited placeholder `networkPolicy.webhookFrom` of the production
   overlay gives it too, and it is silent.
3. The webhook answers, but it cannot build the patch: the `MimicWorkload` cache is not synced, the
   TLS seed or the webhook CA is not loaded, or an internal step fails. The webhook admits the pod
   with the annotation `mimic.platform.io/skipped: unavailable`.
4. The pod starts while injection is stopped by hand ([Emergency: stop injection](#emergency-stop-injection)).
5. A controller pod stops and the pod is created at the same time, in one of these cases. The
   effect is the same as cause 1:
   - the upgrade from a release without the `preStop` sleep (see [Install](Install#upgrade));
   - an eviction or a node drain with `controller.replicas: 1`;
   - a cluster that removes the endpoint of a stopping pod in more than 5 s;
   - a node loss or a `SIGKILL` of a controller pod.

**What such a pod loses.** The pod has no mocks: its calls go to the real destinations (`live`),
also when its deployment is in `mock`. mimic does not record its traffic. It gets no mesh policy
(retries, routes, faults, circuit breaker), no TLS interception and no load test traffic, because
its `/load` probe fails. Meshed pods and pods without a sidecar call each other as before.

**Signals.**

- The annotation `mimic.platform.io/skipped: unavailable` (cause 3 only). A pod that the webhook
  never saw has no annotation.
- The counter `mimic_webhook_admissions_total{result="fallback"}` (cause 3), with the label `reason`.
- The gauge `mimic_status_pods_without_sidecar`: the ready pods that no sidecar counts.
- The condition `ModeApplied` of the `MimicWorkload`: `False` with `PodsWithoutSidecar`.
- The metric `apiserver_admission_webhook_fail_open_count` of the API server (causes 1 and 2).

**List the pods.** This command lists the pods of the namespaces with the label `enabled` or
`selected` that have no annotation `mimic.platform.io/injected`:

```bash
for ns in $(kubectl get namespaces -l 'mimic.platform.io/inject in (enabled,selected)' \
    -o jsonpath='{.items[*].metadata.name}'); do
  kubectl -n "$ns" get pods -o json | jq -r '.items[]
    | select(.metadata.annotations["mimic.platform.io/injected"] == null)
    | "\(.metadata.namespace)/\(.metadata.name)"'
done
```

A pod that mimic skips on purpose is in the list too (`mimic.platform.io/skipped` with a reason such
as `host-network`). So is a pod of a `selected` namespace whose deployment has no `MimicWorkload`.

**Re-inject.** Nothing re-injects a pod by itself. First wait until the controller is Ready:

```bash
kubectl -n mimic-system rollout status deployment/mimic-controller
```

Then restart each deployment that has pods without a sidecar:

```bash
kubectl -n <namespace> rollout restart deployment/<name>
```

## Emergency: stop injection

The spec gives every failure mode of mimic, with its signal and its recovery, in §11.2.

**When to use this section.** The webhook works, but it injects pods that fail, or the sidecar of
a deployment is in a crash loop. Use it to stop injection by hand. If the controller is down, you
do not need it: the webhook fails open, and pods start without a sidecar
([Pods without a sidecar](#pods-without-a-sidecar)).

First, find the cause ([Troubleshooting](Troubleshooting#injection)).

> **Warning: a pod that starts while injection is stopped has no sidecar.** Its traffic goes to the
> real destinations, also when its deployment is in `mock`. mimic does not record that traffic. The
> pod stays like this until you restore injection and restart it. Stop the load tests of the scope
> before you continue.

You need cluster rights: `patch` on `namespaces` for option A, `delete` on
`mutatingwebhookconfigurations` for option B. If a GitOps tool manages the namespace or the release,
suspend its sync first. Otherwise it reverts your change, and injection starts again.

### Option A: remove the label of a namespace

Use option A for a namespace with the label `mimic.platform.io/inject` (`enabled` or `selected`).
The other namespaces keep injection.

```bash
kubectl get namespace <namespace> -o jsonpath='{.metadata.labels.mimic\.platform\.io/inject}{"\n"}'  # note the value
kubectl label namespace <namespace> mimic.platform.io/inject-
```

After a few seconds, the API server does not send the pods of that namespace to the webhook.
Option A does not cover a pod that has the label `mimic.platform.io/inject: enabled` itself. The API
server sends such a pod to the webhook in every namespace. For these pods, use option B.

### Option B: delete the webhook configuration

Use option B when many namespaces are in scope, or when pods have the label
`mimic.platform.io/inject: enabled`. Option B stops injection for the whole release.

```bash
kubectl delete mutatingwebhookconfiguration mimic-injector
```

The controller cannot create the configuration again, because it has no `create` right. Only
`helm upgrade` creates it again ([Restore injection](#restore-injection)). Do not delete the Secrets
`mimic-webhook-tls`, `mimic-tls-ca` and `mimic-mesh-ca`. A new `mimic-tls-ca` changes the root of every deployment, and
running sidecars stop the interception of TLS ([TLS interception](TLS-interception)).

### Option C: stop injection for one deployment

Use option C when the sidecar of one deployment is in a crash loop and the controller works. Add the
label `disabled` to the pod template:

```bash
kubectl -n <namespace> patch deployment <name> --type merge \
  -p '{"spec":{"template":{"metadata":{"labels":{"mimic.platform.io/inject":"disabled"}}}}}'
```

The rollout needs the webhook: the API server still sends the new pods to it, and the webhook skips
them. So option C does not help while the controller is unavailable.

### Pods that failed before the stop

A ReplicaSet tries a failed pod creation again after a delay. The delay doubles after each failure,
up to 1000 s. To try again at once, restart the rollout:

```bash
kubectl -n <namespace> rollout restart deployment/<name>
```

A restart replaces every pod of the deployment with a pod without a sidecar. If you do not want
that, wait for the next try of the ReplicaSet.

### Restore injection

Do these steps in this order when the controller works again.

1. Make sure that the controller has its replicas (`controller.replicas`, 2 by default):

   ```bash
   kubectl -n mimic-system scale deployment/mimic-controller --replicas=2
   ```

2. If you used option B, create the configuration again with the values of the release.
   `helm -n mimic-system list` shows the installed chart version.
   Here `--reuse-values` is safe, because the chart version does not change.

   ```bash
   helm -n mimic-system upgrade mimic oci://ghcr.io/thaliph/charts/mimic --version <installed version> \
     --reuse-values --wait
   ```

   Until the configuration exists, a controller pod that starts stays unready. It writes WARN
   `webhook certificate not in place yet`. After the upgrade, the controller writes its CA into the
   `caBundle` of the 3 webhooks. Until then, new pods in scope start without a sidecar. This command must print 3:

   ```bash
   kubectl get mutatingwebhookconfiguration mimic-injector -o jsonpath='{.webhooks[*].clientConfig.caBundle}' | wc -w
   ```

3. If you used option A, put the label back, with the value that you noted:

   ```bash
   kubectl label namespace <namespace> mimic.platform.io/inject=<enabled or selected>
   ```

4. Find the pods in scope without a sidecar. Their `INJECTED` column shows `<none>`:

   ```bash
   kubectl -n <namespace> get pods \
     -o custom-columns='NAME:.metadata.name,INJECTED:.metadata.annotations.mimic\.platform\.io/injected'
   ```

   The `Applied` column of `kubectl -n <namespace> get mimicworkload` is `False` while such pods
   run, and `kubectl describe` shows the reason `PodsWithoutSidecar`. A running pod is never
   injected. Restart their deployments:

   ```bash
   kubectl -n <namespace> rollout restart deployment/<name>
   ```

5. If you used option C, remove the label when the sidecar is corrected, then let the rollout end:

   ```bash
   kubectl -n <namespace> patch deployment <name> --type merge \
     -p '{"spec":{"template":{"metadata":{"labels":{"mimic.platform.io/inject":null}}}}}'
   ```

6. Resume the sync of your GitOps tool.

## Shutdown

On `SIGTERM` every mimic process stops accepting, drains and exits 0 within `MIMIC_SHUTDOWN_GRACE`
(default `10s`). The sidecar receives `SIGTERM` **after the app containers stopped**; it then posts its
last report. Idle HTTP/1 connections close with a FIN, HTTP/2 connections get `GOAWAY`, tunnels run
until the grace ends, then remaining connections are closed with an access line `result: shutdown`.

**Your apps must exit on `SIGTERM`.** The sidecar can only drain once the app containers are gone; an
app that ignores `SIGTERM` is killed at `terminationGracePeriodSeconds`, and the sidecar may not get
time to ship its last report (WARN `report not shipped`). Keep
`terminationGracePeriodSeconds` larger than the app's own stop time plus `MIMIC_SHUTDOWN_GRACE`. A pod
that dies without `SIGTERM` loses its unshipped report: at most one push interval.

## Back up the authorities

The controller creates two authorities, and keeps them in two Secrets:

- `mimic-tls-ca`: the seed of the root of each deployment ([TLS interception](TLS-interception));
- `mimic-mesh-ca`: the authority of the [mesh](Mesh#what-is-coming). Make the backup now, so that you have it when you
  need it.

> **Warning: the backup holds private keys.** A person who has the file can impersonate each host to your injected
> pods. Encrypt the file, and do not put it in a Git repository.

**Make the backup** after the first install, and again after each change of the authority. The commands need `jq`.
Only your user can read the files. If a Secret has no data, the command writes an error and keeps the last file:

```bash
(
  umask 077
  for secret in mimic-tls-ca mimic-mesh-ca; do
    kubectl -n mimic-system get secret "$secret" -o json |
      jq -e 'if .data then {data} else error("no data") end' > "$secret.json.new" &&
      mv "$secret.json.new" "$secret.json"
  done
)
```

Some options of `helm upgrade` and `helm rollback` empty or delete these Secrets: see the warning in
[Upgrade](Install#upgrade).

### Restore the authority of the mesh

Restore it when the controller writes `mesh authority not ready` with the `reason` `missing`, `invalid` or
`unknown_root`. Also restore it after a loss of the Secrets.

> **Warning: do the steps in this order, and stop at a step that fails.** The record is the annotation
> `mimic.platform.io/mesh-roots` on the Secret `mimic-tls-ca`. If you remove the record while the Secret `mimic-mesh-ca`
> has no data, the controller creates a new authority.

1. If one of the two Secrets is absent, create it again. Use the same chart version and the same values as the last
   upgrade, and do not use `--force`:

   ```bash
   kubectl -n mimic-system get secret mimic-tls-ca mimic-mesh-ca
   helm upgrade mimic oci://ghcr.io/thaliph/charts/mimic --version <installed-version> -n mimic-system --reuse-values
   ```

   If the record was lost too, the controller creates a new authority now. The next steps replace it.

2. Put the data back. The command must answer `secret/mimic-mesh-ca patched`:

   ```bash
   kubectl -n mimic-system patch secret mimic-mesh-ca --type merge --patch-file mimic-mesh-ca.json
   ```

3. Wait 2 minutes. Then read the last line about the authority of each controller pod, and the root of your backup:

   ```bash
   jq -r '.data["ca.crt"]' mimic-mesh-ca.json | base64 -d | openssl x509 -outform DER | sha256sum | cut -c 1-16
   for pod in $(kubectl -n mimic-system get pods -l app.kubernetes.io/name=mimic-controller -o name); do
     kubectl -n mimic-system logs "$pod" | grep '"mesh authority' | tail -n 1
   done
   ```

   | The last line | What to do |
   |---|---|
   | `mesh authority loaded`, `root` equal to the root of the backup | Nothing: the restore is complete. |
   | `mesh authority loaded`, another `root` | The controller did not read your data yet, or step 2 was not correct. Wait 1 minute, and read again. Then do step 2 again. |
   | `mesh authority not read` | The controller cannot read or write a Secret now: see `error`. Correct the cause, restart the controller pods, and read again. Do not remove the record. |
   | `mesh authority not ready`, `reason` `unknown_root` | The record is the one of another authority. Do step 4. |
   | `mesh authority not ready`, another `reason` | The backup is not valid, or the controller cannot read it: see `error`. Do not remove the record. |

4. Only if step 2 was correct and the `reason` is `unknown_root`, remove the record:

   ```bash
   kubectl -n mimic-system annotate secret mimic-tls-ca mimic.platform.io/mesh-roots-
   ```

   After at most 2 minutes, each controller pod writes `mesh authority loaded` with the root of the backup. The controller
   writes the record again.

To restore the seed, do steps 1 and 2 with `mimic-tls-ca` and `mimic-tls-ca.json`.

**Without a backup**, the only solution is a new authority. No traffic uses the authority yet, so this stops no call. Do
step 1, then empty the Secret, then remove the record with the command of step 4:

```bash
kubectl -n mimic-system patch secret mimic-mesh-ca --type merge -p '{"data":null}'
```

## Upgrades and rollouts

See [Install](Install#upgrade). A rolling update of an app pushes into the same key; the data of old
pods stays merged.

### Upgrade from single Valkey to Valkey HA

Kubernetes does not allow an in-place change of `spec.serviceName` or `spec.podManagementPolicy` on a
`StatefulSet`. The chart stops an upgrade from a single Valkey to `valkey.ha.enabled=true` until you
delete the old `StatefulSet` once.

> **Warning: do this step in a quiet window.** While Valkey restarts, sidecar pushes get `503`. A new
> pod in `mock` has no egress set until Valkey answers, so its HTTP requests get `599`. Injection
> continues while Valkey restarts.

1. Delete the single Valkey `StatefulSet`, and keep its pod and its PVC `data-<release>-valkey-0`:

   ```bash
   kubectl -n <namespace> delete statefulset <release>-valkey --cascade=orphan
   ```

2. Run `helm upgrade` with `valkey.ha.enabled=true`:

   ```bash
   helm upgrade <release> <chart> -n <namespace> --reset-then-reuse-values --set valkey.ha.enabled=true
   ```

   Helm creates the new `StatefulSet`, the headless `Service`, and the `PodDisruptionBudget`.
   Kubernetes keeps and reuses the existing PVC `data-<release>-valkey-0` for pod `0`. Then
   Kubernetes starts pods `1` and `2`, and they replicate from pod `0`.
