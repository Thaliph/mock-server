# Mesh comparison (#844)

What a user of a web shop feels, and what the machine pays, with seven configurations of the same application:
no mesh, mimic (two modes), Istio with sidecars, Istio ambient (without and with a waypoint) and Linkerd.
`scripts/bench-mesh.sh` does all the work. This page is the design. The results come later, in a directory next to
this page and in the wiki.

> **Read this beside every number.** Istio and Linkerd encrypt the traffic between pods (mTLS). **mimic does not.**
> mimic does less work, so a lower cost of mimic is not a proof that mimic is faster at the same work. The maintainer
> accepts this difference. Each table has a column *Encrypted*.

## What is compared

The application is Online Boutique v0.10.7: ten services in five languages, gRPC between them, and Redis. Each service
has one pod.

| Configuration | Gateway | Between the services | Encrypted | Notes |
|---|---|---|---|---|
| `none` | Traefik | nothing | no | The base of all differences. |
| `mimic-none` | mimic Gateway | L7 sidecar | no | Mode `none`: routing only. The access log is off. |
| `mimic-discovery` | mimic Gateway | L7 sidecar | no | Mode `discovery`, with the default access log. |
| `istio-sidecar` | Istio (Gateway API) | L7 sidecar (Envoy) | mTLS | |
| `istio-ambient` | Istio (Gateway API) | L4 (ztunnel) | mTLS | No layer 7 work: do not compare its cost with an L7 row. |
| `istio-ambient-waypoint` | Istio (Gateway API) | L4 (ztunnel) + L7 (one waypoint) | mTLS | The gateway uses the waypoint too. |
| `linkerd` | Traefik, meshed | L7 sidecar | mTLS | |

**Which mode of mimic is compared.** `mimic-none` is the row to compare with the other meshes: it routes requests and
does nothing more, and Istio and Linkerd write no access log by default. `mimic-discovery` shows the price of the
function that the others do not have: it reads the traffic and records the endpoints. The two are measured.

**What is not compared:** features, security, several nodes, several replicas, HTTP/2 or TLS at the entry, the time of a
configuration change, a large cluster. The numbers are for one laptop. They are not the capacity of a product.

### How each solution exposes the application

The load starts outside the cluster, enters through the gateway of the solution and then crosses all the services. Each
configuration uses the same standard objects: one `Gateway` in the namespace `edge` and one `HTTPRoute` in the namespace
`boutique` (`scripts/bench-mesh/edge.yaml`). Only `gatewayClassName` changes.

| Solution | Class | Who runs the proxy | What is special |
|---|---|---|---|
| mimic | `mimic` | The controller creates the Deployment and the Service. | `gateway.enabled` and `gateway.namespaces` in the chart. The default of 512 connections is too low for browsers (below). |
| Istio | `istio` | istiod creates the Deployment and the Service. | The three Istio configurations use it. With the waypoint, the label `istio.io/ingress-use-waypoint` sends the gateway through it. |
| Linkerd | `traefik` | A chart of another project (Traefik). | Linkerd has no gateway. Its documentation lists several and recommends none; Traefik is on the list, is maintained and reads Gateway API. As that page says, the proxy runs in ingress mode and the route sets `l5d-dst-override`. |
| no mesh | `traefik` | The same Traefik, with the same values. | So `linkerd` and `none` differ by the mesh only. |

The other rows compare *gateway + mesh* with *Traefik + no mesh*. The gateway hop is therefore measured apart: one
connection asks the frontend for `/_healthz` through the gateway and one asks the frontend directly, in turn, during the
whole run. We do not use the latency metrics of the proxies for this: each product has other histogram buckets. The
direct request is not encrypted, so the hop of a mesh with mTLS includes the encryption to the frontend.

### Settings that are not the defaults

Each one is the same for all, or makes the work the same.

- **Application:** no load generator, no CPU limits. The release limits most services to 0.2 CPU, and the throttling
  would hide the cost of a proxy. `redis:alpine` has no fixed version, so Redis 8.4.10 replaces it.
- **Control planes:** one replica each (mimic has two by default; istiod has no autoscaler here).
- **mimic Gateway:** 8000 connections and a memory limit of 3 GiB, not 512 and 256 MiB. A browser opens up to six
  connections, so 512 are full with less than 100 users. The other gateways have no such limit.
- **mimic, mode `none`:** the access log is off (`inject.sidecarLogLevel: info,access=off`).
- **Istio:** distroless images everywhere, as the ambient profile. **Linkerd:** no heartbeat to the internet.
- The proxies keep the resources and the number of threads that their charts give.

## Versions

`scripts/bench-mesh/pins.txt` has each version, digest and date; `images/Dockerfile` has Prometheus, Grafana and the
kind node. Every version was at least 14 days old on 2026-12-23. All of them are free.

- Kubernetes 1.33.12 (kind), Gateway API 1.7.0. Istio 1.32 tests Gateway API 1.6.1; the objects used here are the same.
- Istio 1.32.1.
- Linkerd edge-26.12.1. The Linkerd project publishes only edge releases as open source.
- Traefik 3.8.0, k6 2.4.0, node_exporter 1.13.1.
- mimic: built from the commit in `machine.json`. For a release, give its images with `IMAGE` and `INIT_IMAGE`.

The kind node gets the images from the Docker of the host, by digest. The harness refuses a pod with another image.

## The user

`scripts/bench-mesh/journey.js`, k6. One user does: home, browse a product, open another product, add it to the cart,
check out. Then a new user starts, with an empty cache and new connections.

- **Think time:** 3 to 11 s after each page, uniform. The mean is 7 s, the mean think time of TPC-W, the web shop
  benchmark. TPC-W draws from an exponential law with a long tail; a bounded range has the same mean and makes short
  runs more repeatable.
- **Browser:** up to six connections, open during the journey. The images and styles of a page load after it, once for
  each user.
- **Timeout:** 10 s for a page. The page then counts as failed and the user leaves.
- **Checks:** the content, not only the status: all product names on the home page, the product and its button, the cart
  with the product, "Your order is complete!".
- The users arrive over 35 s. The same block uses the same users, products and think times for each configuration.
- The number of users is fixed, so a slow configuration also gets less load. The pages per second show it.

The latency of a page is the document with its redirects, without its images. The tables give p50, p95 and p99 for each
step and in total, the failed pages, and the pages and requests per second. A percentile needs ten samples above it:
p50 needs 20 pages, p95 needs 200, p99 needs 1000. If a run has fewer, the table says "too few samples".

## Method

One configuration, one tier and one run at a time. Each visit of a configuration has a new cluster: kind, Prometheus and
Grafana, the application, the mesh, then the load. Each run has a warm-up of 45 s that is not counted.

**Phase 1, `limits`: how far does each configuration go?** It climbs: 10 users, then 50, 100, 150 and so on, 60 s each. The
climb stops at the first of these limits, and the limit is a result:

- the host uses more than 80 % of its CPU (at 85 % for 10 s the watchdog stops k6);
- the cluster uses more than 85 % of its 8 threads, or k6 more than 85 % of its 2;
- one page fails, less than 90 % of the expected pages arrive, or a container of the application restarts;
- a limit of the watchdog (below).

The users and the application share one machine. The tables show who uses the CPU: k6, the gateway, the proxies, the
control plane, the application, the monitoring, Kubernetes, the network work of the kernel and other programs. Such a
limit is the limit of *this laptop with this configuration*, and it is exact to about 50 users.

**Phase 2, `campaign`: the comparison.** Three tiers, the same for all. The weakest configuration sets them: the highest
tier is one step below the highest step that it passed, the others are a half and a quarter of it. Each configuration has
four visits of 180 s for each tier.

- **Order:** four blocks. Each block has every configuration once, in another fixed order, so that heat and time of day
  do not favour one of them. Each run waits until the CPU is at 65 C, three minutes at most.
- **Report:** the median and the range of the visits, never one run alone.
- **Noise:** a difference is computed inside a block, then over the blocks. If the four blocks do not all give the same
  sign, the table says "within the noise".

**A run that is not comparable** is `invalid`. The harness measures it once more, then leaves it for the next start:

- the CPU was thermally throttled for more than 1 % of the time (in phase 1 this is a remark: the climb goes on);
- other programs used more than 0.5 core;
- the machine was suspended, or on battery;
- the proxies or the gateway saw no traffic. The proof is in each result: the requests that each proxy counted, by
  service (bytes for ztunnel, which knows no request).

## Host

A laptop: Intel i7-8750H, 6 cores, 12 threads, 31 GiB. It heats fast: four busy compiler threads reached 97 C, and it
throttles at 100 C. The final tables have temperature, frequency, throttling and load for each run.

| Part | CPU threads | Memory | Swap |
|---|---|---|---|
| Desktop only | 2 (one core) | 6 GiB stay free | - |
| kind node: application, mesh, monitoring | 8 (four cores) | 10 GiB | none |
| k6 | 2 (one core) | 2 GiB | none |

These are hard limits of the containers. k6 and the cluster also have a low CPU weight, and the kernel kills k6 first if
the memory is short. No core has threads of two parts, so k6 does not slow a proxy.

### Guardrails

`watchdog.py` is a process apart from the load and from the harness. It reads the sensors each second.

| Limit | Stops k6 | Stops the cluster too | Reason |
|---|---|---|---|
| CPU of the host | 85 % for 10 s | if it stays 30 s more | The desktop must answer. |
| Memory available | under 6 GiB for 3 s | under 4 GiB | Far from the OOM killer, which acts near zero. |
| Swap, growth | 512 MiB for 3 s | 2 GiB | The containers cannot swap, so this is the desktop. |
| Memory pressure (PSI full) | 5 % for 5 s | 20 % | All programs wait for memory: the first sign of a freeze. |
| Disk pressure (PSI full) | 60 % for 30 s | 95 % | An image import causes a short peak. |
| Free disk | under 20 GiB | under 10 GiB | One visit needs about 6 GiB. |
| Battery | - | at once | The machine would switch off. |

- **Heat stops nothing.** The CPU protects itself. A throttled run is marked and repeated.
- A stop is written to the result, with the limit and the value. The visit ends there, and the next one starts only when
  the machine is quiet.
- If the harness dies, even with `kill -9`, the watchdog deletes the cluster and k6.
- The deletion of the cluster is checked and tried again. On a loaded machine Docker can fail to delete a node that needs
  more than 10 s to die. If it is still there after five tries, the next start deletes it: it knows the node by its id,
  and it refuses to delete a node that the harness did not create.
- The harness changes nothing on the host: no governor, no sysctl, no service, no sudo, no kubeconfig of the user. It
  deletes only `mimic-bench-mesh` and `mimic-bench-mesh-*`. The images stay in Docker, for the next start.
- It refuses to start when another kind cluster, a compiler or a VM runs, when the CPU is busy, on battery, or with less
  than 18 GiB of memory or 30 GiB of disk.

`python3 -I scripts/test_bench_mesh.py` tests the watchdog with fake sensors and low limits.

## Run it

**Check first.** `scripts/bench-mesh.sh smoke <name> <config>` runs 10 users for 60 s on a new cluster. It shows that the
application answers, that the load crosses the gateway and the proxies, and that each panel of the dashboard has data. It
accepts a busy machine, so its numbers are not results. It still refuses to start next to another kind cluster.

Plug in the power. Close the heavy programs. The screen can be locked, but the machine must not go to sleep: the harness
does not change that setting. A run during a suspend is `invalid`.

```sh
scripts/bench-mesh.sh plan                # the order, the limits, the duration, and if the machine is ready now
scripts/bench-mesh.sh limits v1           # phase 1
scripts/bench-mesh.sh campaign v1         # phase 2
scripts/bench-mesh.sh tables v1/limits    # the tables, in Markdown
scripts/bench-mesh.sh tables v1
scripts/bench-mesh.sh view v1             # the recorded metrics in Grafana
```

Each run is saved at once. After an interruption, or the next night, the same command measures the rest. `HOURS=8` starts
no new visit after eight hours.

| Part | Duration |
|---|---|
| Phase 1, one configuration | 65 min at most (21 steps); about 25 min when it ends at 300 users |
| Phase 1, all seven | 8 h at most; about 3 h when they end near 300 users |
| Phase 2, one configuration (4 visits) | 88 min |
| Phase 2, all seven | 11 h: two nights with phase 1 |

## Files

- `<name>/machine.json`: the machine, the limits, the commit and the images.
- `<name>/limits/1-<config>-<users>.json` and `<name>/<block>-<config>-<users>.json`: one run. Load, cost of each part,
  host, proof, status and reasons. The tables come from these files only (`scripts/bench-mesh/report.py`).
- `~/.cache/mimic-bench-mesh/<name>/`: the blocks of Prometheus (every 10 s, the same scrapes for each configuration), the
  samples of the host (every second) and the messages of k6.

The dashboard `scripts/bench-mesh/grafana/mesh-comparison.json` shows the application, the proxies, the control plane, the
host and k6. During a run, Grafana also has the sidecar and controller dashboards of the chart.
