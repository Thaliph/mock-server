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

- **Application:** no load generator, one replica of each service, no CPU limit, and 1 GiB as the memory limit. The release
  limits most services to 0.2 CPU and 128 MiB. These would be full long before the machine, the same for every mesh, and hide
  the cost of the proxies. `redis:alpine` has no fixed version, so Redis 8.4.10 replaces it.
- **Control planes:** one replica each (mimic has two by default; istiod has no autoscaler here).
- **mimic Gateway:** 13000 connections and a memory limit of 5 GiB, not 512 and 256 MiB. A browser opens up to six
  connections: 512 are full with less than 100 users, and 2000 users open 12000. The other gateways have no such limit.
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

**Smoke runs.** Each configuration first gets 10 users for 60 s. The run passes when the application answers and when the
metrics show traffic through the gateway and the proxies. A configuration that fails three times is left out, and the
report says so.

**Phase 1, `limits`: how far does each configuration go?** It climbs, 60 s for each step: 50 users, 100, 200, 400. From the
last two steps it predicts where the first resource is full: the CPU of the host, the cluster or k6, or the memory. The next
step goes half of the way there, at most doubles, and never passes the predicted limit. So the steps are large far from the
limit and 50 users near it. The climb ends when no step is left below the limit, or at 2000 users. A step reaches a limit when:

- the host uses more than 80 % of its CPU (at 85 % for 10 s the watchdog stops k6);
- the cluster uses more than 85 % of its 8 threads, or k6 more than 85 % of its 2;
- one page fails, less than 90 % of the expected pages arrive, or a container of the application restarts;
- the watchdog stops it for a reason that the cluster or k6 caused (below).

After a limit that nothing predicted, the climb goes back between the last good step and the bad one.

**What saturates.** The report has for each step the three busiest containers, the containers that their own CPU limit held
back, and the CPU of k6, the gateway, the proxies, the control plane, the application, the monitoring, Kubernetes, the
network work of the kernel and other programs. A limit is that of *this laptop with this configuration*. When the host has
CPU left and a container of the application uses about one core, the application is the limit, and not the mesh.

**Phase 2, `campaign`: the comparison.** Four tiers, the same for all: 25, 50 and 75 % of the users that the weakest
configuration sustained, rounded to 10, and 50 users. A climb that something else interrupted, or that failed at its first
step, sets no tier. The tiers are chosen once, and stay in `tiers.txt`. Each configuration has four visits of 180 s for each
tier.

- **From which load latency is compared.** At a few percent of CPU the processor sleeps between two requests. Its wake-up and
  its low frequency then change the latency more than a mesh does: in the rehearsal the p50 *without* a mesh fell from 8.6 ms
  at 10 users to 7.6 ms at 100. So the report finds, for each climb, the first step whose p50 is within 5 % of the lowest
  p50. The highest of these steps is the start. A tier below it says "the load is too low to compare": read only its CPU and
  memory.
- **Order:** four blocks. Each block has every configuration once. Blocks 2 and 4 are the reverse of blocks 1 and 3, so each
  configuration has the mean position 4: a machine that gets hotter favours none. The report shows the order that ran.
  Each run waits until the CPU is at 65 C, three minutes at most.
- **Report:** the median and the range of the visits, never one run alone.
- **Latency:** of the pages that worked. A page that failed has no latency, because a refused connection takes 0 ms. The
  share of failed pages is beside it. Above 1 % the run is a `limit`, and its latency is not compared.
- **Difference:** only the p50 is compared. The table says "different" when each side has four visits, the two ranges do not
  overlap, and the medians differ by 5 % or more. Without a real difference, the ranges of two groups of four do not
  overlap in 2 of 70 cases. Four tiers have 44 comparisons: expect about one false difference, less with the 5 % rule.
  Else the table says "no difference shown", or "not enough data" below four visits. The page claims no difference for the p95, the p99 or the
  CPU.
- **Coordinated omission:** a user waits for a page before the next one. When a page is slow, fewer requests arrive, so the high
  percentiles are too good near the limit. The achieved pages per second show this.

**Heat never rejects a run.** This laptop throttles its CPU at 15 % of load when it is warm. The report gives the
temperature, the throttled time and the frequency of each run. The frequency is that of the cluster's threads, weighted by
the time that each one worked. A visit that differs by more than 5 % from the median of the *same* configuration and tier is
marked and measured once more at the end. Both stay in the tables. No rule compares it with the other configurations: a mesh
that heats the CPU slows itself, and this is a part of its cost. The CPU table also gives cores x GHz. Turbo stays on.

**A run that is not comparable** is `invalid`. The harness measures it once more, then again after the other visits, three
passes at most:

- other programs used more than 1 core (the same bound as for the start);
- the watchdog stopped it, and neither the cluster nor k6 was the cause: memory, swap or CPU of the desktop, battery, disk;
- the machine was suspended;
- the proxies or the gateway saw no traffic. The proof is in each result: the requests that each proxy counted, by
  service (bytes for ztunnel, which knows no request; for Linkerd only encrypted requests, as it also counts probes).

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

- **Heat stops nothing.** The CPU protects itself.
- A stop is written to the result, with the limit and the value. The visit ends there, and the next one starts only when
  the machine is quiet.
- The watchdog never waits for Docker, which can hang when the machine is short of memory. At a critical limit it kills the
  node and k6 at the same time, and again after 30 s if the limit still holds. If it cannot read the sensors for 10 s, it
  stops all. If the watchdog itself dies, the visit ends, also during the installation.
- If the harness dies, even with `kill -9`, the watchdog deletes the cluster and k6.
- The deletion of the cluster is checked and tried again. On a loaded machine Docker can fail to delete a node that needs
  more than 10 s to die. If it is still there after five tries, the next start deletes it: it knows the node by its id,
  and it refuses to delete a node that the harness did not create.
- The harness changes nothing on the host: no governor, no sysctl, no service, no sudo, no kubeconfig of the user. It
  deletes only `mimic-bench-mesh` and `mimic-bench-mesh-*`. The images stay in Docker, for the next start.
- It refuses to start when another kind cluster, a compiler or a VM runs, when other programs use more than one core, on
  battery, or with less than 18 GiB of memory. Before each visit it waits for this, two hours at most, then it stops.
- Disk: 28 GiB must be free before each visit (8 for the visit, 20 that stay free), and 15 more for the first download.
  Below this it stops, and says so. The cluster and its volume are deleted after each visit. The harness deletes its own old
  mimic images and archives, and never uses `prune`.

`python3 -I scripts/test_bench_mesh.py` tests the watchdog with fake sensors and low limits.

## Run it

Plug in the power. Leave the lid open, and check that nothing suspends the machine: the harness reports what it finds, and
does not change it. Stay logged in; the screen can be locked. Do not change this checkout while it runs.

```sh
scripts/bench-mesh.sh all v1        # everything; it returns when the downloads are done, and goes on in the background
scripts/bench-mesh.sh status v1     # what is done, what runs, what is left, the estimated end
scripts/bench-mesh.sh stop v1       # ends it and removes the cluster
```

`all` checks the machine and downloads all images and charts first. After that it needs no network, no terminal and no hand:
smoke runs, phase 1, the tiers, phase 2, and `v1/report.md`, which is written again after each phase and at each end. A visit
that fails is recorded and tried again, three passes at most, and the others go on. When three configurations in a row
do not finish, the machine is the likely cause: it waits 30 minutes, then tries again. It stops after the third time, when
the machine is not fit for two hours, or when the disk is short.

Each run is saved at once. **You can restart the machine in the middle.** Nothing starts again by itself: after a restart, a
crash or a `stop`, give the same command (`all v1`). It deletes what the interrupted visit left, and goes on with what is not
measured. It never repeats a finished run, and it loses the run that was active, at most.

`scripts/bench-mesh.sh rehearsal <name>` is the same program with 100 users at most, 60 s and one block. It accepts a busy
machine, so its numbers are not results, and its report says so.

The parts are also commands: `plan`, `smoke <name> <config>`, `limits <name>`, `campaign <name>`, `tables <name>` and
`view <name>` (the recorded metrics in Grafana).

| Part | Duration, repeats not counted |
|---|---|
| Smoke runs | 40 min |
| Phase 1 | 4 h: about 13 steps for each configuration |
| Phase 2, 28 visits of four tiers | 9.5 h, and up to 14 h when each run waits three minutes for the CPU to cool |

From a rehearsal on the quiet machine: 2.2 min to install, 2.4 min for a step of 60 s, 4.4 min for a run of 180 s.

**Disk.** The harness keeps 5 GB of image archives in `~/.cache/mimic-bench-mesh/images` and about 7 GB of images in Docker, of
which 3 GB are for this comparison only. A visit uses 2 to 5 GB more and gives them back. The records of a campaign are
about 200 MB. When the comparison is finished, delete the directory `images` by hand.

## Files

- `<name>/machine.json`: the machine, the limits, the commit and the images.
- `<name>/limits/1-<config>-<users>.json` and `<name>/<block>-<config>-<users>.json`: one run. Load, cost of each part,
  host, proof, status and reasons. The tables come from these files only (`scripts/bench-mesh/report.py`).
- `<name>/visits.jsonl`: each visit, with its duration, the disk it used, and why it did not finish.
- `<name>/report.md`, `<name>/tiers.txt`, `<name>/smoke/`: the report, the tiers, the smoke runs.
- `~/.cache/mimic-bench-mesh/<name>/`: the log `all.log`, the blocks of Prometheus (every 10 s, the same scrapes for each configuration), the
  samples of the host (every second) and the messages of k6.

The dashboard `scripts/bench-mesh/grafana/mesh-comparison.json` shows the application, the proxies, the control plane, the
host and k6. During a run, Grafana also has the sidecar and controller dashboards of the chart.
