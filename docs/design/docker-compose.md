# Local mode: mimic with Docker Compose

> Status: **design, 2026-12-22, revised after the review of #847**, issue #585. The observable
> contract is `docs/SPEC.md` §7.12, the variables of §10.2 to §10.4, the items (#585) of §11.1,
> the rows F-14 and F-15 of §11.2, and the criteria §12.52 (`DCP-01` to `DCP-23`). The threats are
> T-24 to T-26 and the data rows D-20 to D-23 of `docs/security/THREAT_MODEL.md`. The spec is the
> source of truth. If this page and the spec do not agree, the spec is correct.

## 1. Goal and scope

A developer runs mimic on a laptop with Docker Compose, with no Kubernetes cluster. The developer
gets the core value of mimic for a compose service:

1. The developer sees the APIs that the service exposes.
2. The developer sees the external services that it calls.
3. The developer mocks these calls, and the real dependency gets no call.
4. The developer uses a mock asset that a cluster recorded and exported (#709).

The developer adds one override file to the compose file of the project. The services of the
developer do not change.

**Not in the first version** (v2 or later):

- the mesh: view, routes, policies, admission contract and gateway;
- load tests, and the VM listener in local mode;
- more than one replica of an intercepted service, and one controller for two projects;
- one token for each intercepted service;
- the store of the image of the service in its trust bundle;
- a YAML workloads file, a mode change from the UI, and a program that writes the override file;
- Docker Desktop, macOS, Windows and `podman-compose` (the Python tool).

Mesh traffic management is v2.

## 2. Answers to the planning questions

| Question | Recommended option | Reason | Alternatives that lost |
|---|---|---|---|
| Runtimes | Docker Engine and Podman on Linux, with their command line tools. Podman runs with Docker Compose on its API socket. The spike of #585 confirmed the layout on rootless Podman 6.2.1 (section 4). | The maintainer uses the CLI of Docker or Podman, not Docker Desktop (#585). One compose implementation keeps one behaviour for `!reset`, `depends_on` and `network_mode: service:`. | Docker Desktop: not used by the maintainer, and its VM kernel is not testable on the free runners. `podman-compose`: a second implementation of the compose file to test. |
| Interception | A network namespace that a holder container owns. The sidecar and the service join it with `network_mode: service:<svc>-mimic-pod`. | It is the model of a pod. The rules capture each outbound TCP connection of each UID, and each inbound port, with no change to the app. | `HTTP_PROXY`: many clients ignore it (Java, Node `fetch`, gRPC). It sees no inbound traffic. It needs a new `CONNECT` parser of untrusted bytes in the sidecar. |
| Owner of the namespace | The holder is `mimic-init` with `MIMIC_REDIRECT_ACTION=hold`, in the `mimic-init` image. It installs the rules, drops its capabilities, and waits for `SIGTERM`. The maintainer chose an image of mimic (#585). | The runtime gives a new namespace to a holder that restarts. Because the holder installs the rules itself, each namespace of a holder has the rules before the holder is healthy. A separate init container does not run again when the holder restarts, so the review of #847 got a namespace with no rules. No new image to build, scan or sign. | `registry.k8s.io/pause` and a one-shot init container: a holder restart gives a namespace with no rules (fail-open). The sidecar as the owner: a crash of the sidecar cuts the service from each network. The app as the owner: the sidecar starts after the app, so the app reads its trust bundle before it exists. |
| Rules | A new target `netns` of `mimic-init`: one `nft` table `inet mimic`. Each UID except the sidecar is captured. TCP port 53, the link-local addresses and the four metadata addresses of §7.12 are not captured. TCP to an own address goes to the inbound port, except loopback and `fe80::/10`. | Docker puts the jump to its embedded DNS (`127.0.0.11`) in the chains `OUTPUT` and `POSTROUTING` of `ip nat`. The pod rules flush `OUTPUT`, so they break name resolution (reproduced in the review). One table of mimic touches no other rule. The DNS of Docker sends large answers over TCP from the namespace, so port 53 stays live. | The target `pod`: it breaks DNS. The target `host`: it captures only listed UIDs and refuses UID 0, but many app images run as root. |
| Networks | Each holder joins the networks of its service, with the alias `<svc>`, and one internal network `<svc>-mimic` that only the controller also joins. The controller publishes the UI through its own network `mimic-ui`. | An internal network has no gateway, so it never becomes the default route. Two holders share no network of mimic. So the override file changes neither the egress nor the separation of the services of the developer. | One shared network `mimic` (first version of this plan): the review showed that it gives internet to a service on an internal network, can take the default route, and joins services that the developer separated. |
| Inbound ports | The holder takes the `ports`. The override file removes `ports`, `expose` and `networks` from the service with `!reset`. | A container in another namespace cannot publish or expose ports. Traffic from the laptop enters the namespace, and the rules send it to the sidecar. | The sidecar publishes the ports: same result, but the ports move twice when the developer removes mimic. |
| Controller | A compose service with `MIMIC_PLATFORM=local`: no Kubernetes client, no webhook, no watch, no `TokenReview`. | The store, the read API, the UI, the mode and the mock work by workload name, so they work with no change. The controller already has traits for the review, the status sink and the deployment reader. Local mode gives other implementations. | A small kind cluster in compose: heavy, slow, and not a no-Kubernetes mode. A new controller binary: a second copy of the same logic. |
| Configuration | A JSON workloads file of `MimicWorkload` items, read again each 2 s. The output of `kubectl get mimicworkloads -o json` is valid. | It is the same data model as a cluster, and the same readers of `spec`. A poll needs no file events. The example mounts the directory, because a mount of one file keeps the old file when an editor replaces it. | A YAML file: the workspace has no YAML crate, and `serde_yaml` is not maintained. Environment variables on each sidecar: the mode would need a restart. |
| Identity and authentication | One local token for each project, made by the controller in the volume `mimic-shared`. Only the sidecars and the controller mount it. The instance is the name of the workload. One replica for each intercepted service (accepted by the maintainer). | The developer does nothing. An app container cannot read the token, so it cannot get an intermediate. | No token: each container that reaches the controller can get an intermediate of each root. One token for each service: it needs a volume subpath for each service. The developer writes the tokens: more steps for no gain on a laptop. |
| TLS | The service trusts the bundle that the sidecar writes in `/mimic/trust/host/`. The laptop trusts no mimic CA. | Interception occurs in the namespace of the service. The UI is plain HTTP on the loopback address of the laptop. | A CA that the developer adds to the store of the laptop: it opens the laptop to that CA, for no gain. |
| CA of the controller | The controller keeps a server CA in `state/` and copies its certificate to `shared/ca.pem`. The sidecar reads it with the new `MIMIC_CONTROLLER_CA_FILE`. | Compose cannot put the content of a file in an environment variable at run time. | A CA that the developer makes: more steps. Plain HTTP to the controller: a container with `NET_RAW` on the bridge can read the intermediate keys. |
| Valkey | A compose service on the internal network `mimic-store`, with only the controller, and no password. | No container of the developer can reach it. A password needs a file that Valkey reads at start, so a second state service. | A password in `.env`: `docker inspect` shows it. |
| UI | The controller listens on `0.0.0.0:8080` with `MIMIC_UI_PEERS=any`. The laptop publishes `127.0.0.1:8080` only. | A published port reaches the container from the address of the bridge gateway, not from loopback. The `Host` and CSRF checks stay. | The loopback rule: the UI is not usable. A list of allowed subnets: the subnets of Docker are not known in advance. |
| Import of production mocks | The route `PUT /v1/workloads/local/<dep>/assets/<sha256>` of #709, with `curl`. The example sets `MIMIC_ASSET_IMPORT=true`. | No new code. The import keeps its checks of digest, redaction and size. | A directory of asset files that the controller imports at start: new code for one `curl` command. |
| Testing | A new suite `scripts/e2e-compose.sh` in a new CI job `e2e-compose`, after the job `image`. It prints the versions of Docker and Compose, and the wiki names the tested version. | Docker Engine, Podman and Compose are on the GitHub-hosted runners, so a matrix of two runtimes is cheap. The suite intercepts two services that the developer separated, because one service cannot prove the separation. The suite tests real `nft`, the real DNS of each runtime and the real images. | A kind cluster: local mode has no Kubernetes. A Podman test only in the script, not in CI: Podman would break with no signal. A second leg with Compose 2.24.4: a pinned binary to keep for the oldest version only. |

## 3. Network layout

```
 laptop 127.0.0.1:8080                            laptop :8000
        │                                               │
 ┌──────▼──────────────┐ network "mimic-ui"     ┌───────▼──────────────────────────────────────────┐
 │ mimic-controller    │ (controller only)      │ namespace of front-mimic-pod                     │
 │ local mode          │                        │  holder: mimic-init hold (rules, then no caps)   │
 │                     │◀── network ────────────│  client ─▶ nft prerouting ─▶ :15006 sidecar ─▶ front
 │                     │    "front-mimic"       │  front ─▶ nft output (each UID except 1337, not  │
 │                     │    (internal: holder   │           lo, not TCP 53) ─▶ :15001 sidecar      │
 │                     │     + controller)      │  /mimic = volume front-mimic-trust               │
 └──────┬──────────────┘                        └───────┬──────────────────────────────────────────┘
        │ network "mimic-store" (internal)              │ networks of front, as before (alias "front")
 ┌──────▼──────┐                                         ▼ users, provider (separated services stay separated)
 │ mimic-valkey│
 └─────────────┘
   volumes: mimic-state (controller only), mimic-shared (controller rw, sidecars ro), mimic-valkey
```

Which service joins which network:

| Service | Networks | Published ports |
|---|---|---|
| `mimic-controller` | `mimic-ui`, `mimic-store`, and `<svc>-mimic` for each intercepted service | `127.0.0.1:8080` |
| `mimic-valkey` | `mimic-store` (internal) | none |
| `<svc>-mimic-pod` (holder) | the networks of `<svc>`, with the alias `<svc>`, and `<svc>-mimic` (internal) | the `ports` of `<svc>` |
| `<svc>-mimic`, `<svc>` | the namespace of the holder | none |
| other services of the developer | as before | as before |

The internal network `<svc>-mimic` has no gateway, so the default route of the holder stays on a
network of the developer. No network of mimic joins two holders.

What the developer changes in the own compose file: nothing. The override file does each change.
If `<svc>` has `dns`, `extra_hosts`, `hostname`, `links` or `mac_address`, the developer moves
them to the holder, because the runtime refuses them on a container that joins another namespace.

The controller mounts `mimic-shared` before the sidecars, because they wait for it to be healthy.
So the new volume gets the owner and the mode of the directory of the `mimic` image (§7.12).

## 4. Restarts

| Event | Result |
|---|---|
| The sidecar crashes. | The restart policy restarts it in the same namespace. The rules stay. Until it listens, the redirected connections are refused (F-14). It is then healthy and answers HTTP from its saved mock. It has no intermediate until the controller answers. Until then, in `mock`, each TLS connection is closed. |
| `docker kill` or `docker stop` of the sidecar. | A manual stop: the runtime does not restart it. The redirected connections are refused until `docker compose up -d`. |
| The holder restarts (crash, `docker restart`). | The new namespace gets the rules from the holder. The sidecar and the service stay in the old namespace, which keeps only its loopback interface. The calls of the service fail, and the published ports are refused. The sidecar stays healthy, so nothing repairs the project (F-15). |
| Then the sidecar or the service restarts. | It joins the new namespace, which has the rules. The calls still fail until the two containers are there. |
| `docker compose restart` | It restarts the holder, the sidecar and the service in this order. It is the recovery. |
| `docker compose up -d` after a holder restart. | It changes nothing, because each container runs. |
| The daemon restarts. | It starts the containers in no order. A container that starts before the holder stays stopped. A container can also join a holder some milliseconds before its rules exist (§11.1). The recovery is `docker compose restart`. |
| The holder cannot install the rules. | It exits `1`, and the restart policy starts it again. `docker compose` does not start the sidecar and the service. To run without mimic, start the project without the override file. |

**Why `restart: true`.** `docker compose restart` deletes each `depends_on` item that has no
`restart: true` (`pkg/compose/restart.go`, read in 2.24.4, 2.38.2 and 5.8.1). Without the key, the
sidecar and the service can restart before the holder, and then join the old namespace or a
namespace with no rules. The spike observed it on the two runtimes: the service restarted while the
holder was stopped. So each `depends_on` item that points to a holder has the key. The sidecar has
no `restart: true` for the controller, so a restart of the controller does not restart the service. Compose 2.24.4 orders the restarts but does not wait for the health checks.
Compose 2.38.2 and 5.8.1 wait.

### Podman

The spike of #585 (`scripts/probe-compose.sh` of #853, which `scripts/e2e-compose.sh` replaced) ran the layout on Docker Engine 29.10.1 and
rootless Podman 6.2.1, with Compose 5.8.1 on x86_64. A relay replaced the sidecar. The spec lists
what no test covers (§7.12 "Podman").

- **DNS (confirmed).** Podman uses `aardvark-dns` on the gateway address of each network, not
  `127.0.0.11`, and adds no rule in the namespace. The rules redirect no UDP and exclude TCP port
  53, so names still resolve.
- **`network_mode: service:` (confirmed).** Docker Compose on the Podman socket sends
  `container:<id>`. Podman, like Docker, refuses `ports`, `expose`, `dns` and `hostname` on such a
  container.
- **Rootless (confirmed).** `NET_ADMIN` in the user namespace is enough for `nft`. `meta skuid`
  matches the UID 1337 of the sidecar.
- **Published ports (corrected).** `rootlessport` runs in the namespace of the holder and connects to
  the address of the holder. That connection passes the `output` chain on `lo`, never the
  `prerouting` chain. The first rules did not capture it, also with the sidecar stopped. Rule 2 of
  the `output` chain (§7.12) corrects this on Podman and is harmless on Docker. The alternatives
  lost: an accepted limit hides real calls from the laptop, and the `pasta` forwarder is
  experimental and needs a change of the configuration of the developer.
- **Loop check.** `Shared::is_listener` compares the original destination with the listeners 15001 and
  15006. The original destination here is the port of the service, so it is not a loop. The
  review of #855 confirmed the order of the rules and the absence of a loop with a real sidecar
  binary (of 2026-11-14). Without the exclusion of `fe80::/10`, a call to an own link-local address
  timed out. DCP-14 tests the call to the own alias with the current sidecar.
- **UI.** The peer address of the UI can be different from Docker. `MIMIC_UI_PEERS=any` accepts it.
- **Internal networks.** `netavark` gives an internal network no default route, as Docker does.
- **Separation (confirmed on 6.2.1).** Docker drops the traffic between two bridges. Podman 6 does
  the same (`isolate` is `strict` by default). An older Podman routes this traffic by default, so
  v1 needs Podman 6 or later. The runner image of CI can have an older version: step 11 must then
  install a pinned one, and must check its cost first.
- **Restarts (confirmed, except a reboot).** Podman removes the network of a holder that stops, as
  Docker does. `podman start` of the service also starts a stopped holder. The restart policy of
  Podman uses no daemon, so a reboot needs the service `podman-restart` (not tested).
- **Volumes.** Podman copies the owner and mode of the image directory to a new named volume. In
  rootless mode, the owner is a sub-UID of the user.
- **SELinux.** On a host with SELinux (Fedora, RHEL), the bind mount of the workloads directory needs
  `:z`. The wiki tells it.
- **Exit in the e2e suite.** The suite sends `SIGTERM` to PID 1 from inside the PID namespace of the
  container (§12.52). It needs no namespace of the host, so it is safe on a desktop. The review
  of #855 tested `--pid container:<name>` on Docker and on rootless Podman 6.2.1: the sidecar exits
  and `RestartCount` is 1. It tested the `exec` form on Podman only.

## 5. Data flow

1. `docker compose -f compose.yaml -f compose.mimic.yaml up` starts `mimic-valkey`, the
   controller and each holder.
2. The controller reads the workloads file and its local state, and makes the state files that do
   not exist. It is then ready (`mimic-controller --ready`).
3. Each holder installs the table `inet mimic` in its namespace, drops its capabilities and
   writes INFO `holding`. Its health check `nft list table inet mimic` then passes.
4. `<svc>-mimic` starts. It asks the local listener for an intermediate, saves the `root`, writes
   `trust/host/`, and is then ready (`mimic-sidecar --ready`).
5. `<svc>` starts. Its variables of §7.1 point to `/mimic/trust/host/`.
6. The sidecar pushes reports and pulls the mode and the snapshot, as on a VM (§7.11).
7. The developer edits the workloads file. Within 2 s the controller has the new mode. At its
   next pull, the sidecar follows it. The example sets `MIMIC_EGRESS_PULL_INTERVAL=5s` and
   `MIMIC_DISCOVERY_PUSH_INTERVAL=5s`.

## 6. Components and code

| Crate or path | Change | Step |
|---|---|---|
| `mimic-core` `redirect` | `netns_rules`: the pure `nft` script of the target `netns`. | 1 |
| `mimic-core` `local` | `WorkloadsFile::from_json`: the typed check of the file, and `spec_keys.txt`. An error of `serde` holds the bad value and no path, so its text must not go to a message. | 2 |
| `mimic-runtime` | `--ready`: one `GET /readyz` to the admin address, standard library only. | 3 |
| `mimic-sidecar` | `MIMIC_CONTROLLER_CA_FILE` in the role `external`. | 4 |
| `Dockerfile`, `scripts/check-*image.sh` | `nft` and its libraries in the `mimic-init` image. The empty directories of §7.12 in the `mimic` image. | 5 |
| `mimic-init` | The target `netns`, the actions `install` and `hold`: the capability drop and the wait for `SIGTERM`. | 6 |
| `mimic-controller` `main`, new `local` module | `MIMIC_PLATFORM`, the local state, the serving certificate, the first read of the file into `WorkloadCache` and `ResourceCache`. | 7 |
| `mimic-controller` `sidecar_api` | The local listener: a third kind of listener next to the pod and VM kinds, with a token check in place of the `Reviewer`. | 8 |
| `mimic-controller` `local`, `status` | The reload of the file, the generation, a `StatusSink` that keeps the status in memory and a `DeploymentReader` that answers `NotFound`. | 9 |
| `mimic-controller` `ui` | `MIMIC_UI_PEERS`. | 10 |
| `examples/docker-compose/`, `scripts/e2e-compose.sh`, `scripts/e2e/compose/`, `.github/workflows/ci.yml`, `scripts/ci_plan.py`, `scripts/check-pins.sh`, `scripts/check-release.sh` | The example, the layout part of the suite and the CI job. | 11 |
| `scripts/e2e-compose.sh` | The discovery and the secrets. | 12 |
| `scripts/e2e-compose.sh` | The mock, the import and the restarts. | 13 |
| `docs/wiki/Docker-Compose.md`, `CHANGELOG.md` | The developer page. | 14 |

**Known limit of `spec_keys.txt`.** It compares only the paths of the keys with the CRD. It does not
detect a change of a pattern, a range or an enumeration. A pull request that changes one of them
must also change `WorkloadsFile`.

No new crate in the lockfile. `rcgen`, `rand`, `base64`, `serde_json` and `sha2` are already in
the workspace. The capability drop uses `rustix::thread::set_capabilities` of `rustix` 1.1.6, which
is in `Cargo.lock` through `procfs`. It is a safe function, and `nix` has no `capset`. The only new
package is the Debian `nftables` package in the build stage of the `mimic-init` image. No
third-party image.

**Warning: a capability set belongs to one thread.** `capset` changes only the thread that calls it.
`mimic_runtime::logging::init` starts a worker thread, and `tokio` starts more. A thread that starts
after the drop gets the empty sets. So `hold` does its work in this order:

1. Read the configuration.
2. Block `SIGTERM`. PID 1 ignores a signal that has no handler, so a stop during `nft` would be
   lost. A blocked signal stays pending until step 6. The logger thread inherits the mask.
3. Run `nft` and keep the result.
4. Drop the capabilities.
5. Start the logger. Write the lines of steps 3 and 4, with `holding` last.
6. Wait for `SIGTERM` with `sigwait`. There is no handler.

## 7. Configuration, logs and metrics

- Controller: `MIMIC_PLATFORM`, `MIMIC_WORKLOADS_FILE`, `MIMIC_LOCAL_DIR`,
  `MIMIC_LOCAL_SERVER_NAME`, `MIMIC_UI_PEERS`.
- Sidecar: `MIMIC_CONTROLLER_CA_FILE`. The role `external` of §7.11 gives the rest.
- `mimic-init`: `MIMIC_REDIRECT_TARGET=netns`, `MIMIC_REDIRECT_ACTION=hold`, and
  `MIMIC_EXCLUDE_INBOUND_PORTS`.
- Logs: INFO `workloads file loaded` and WARN `workloads file refused`. INFO `local state created`,
  INFO `local state loaded` and ERROR `local state invalid`. The `sidecar_api` line with
  `listener: local`. INFO `redirection installed` with `target: netns`, and INFO `holding`.
- Metrics: none new. The local listener counts in `mimic_sidecar_api_requests_total`.

## 8. The override file

The step 11 writes this file as `examples/docker-compose/compose.mimic.yaml`, with the version of
the workspace. It intercepts the service `front`. For another service, copy the three blocks of
`front`, its network and its volume.

```yaml
# docker compose -f compose.yaml -f compose.mimic.yaml up --wait
# Docker Engine, or Podman with Docker Compose on its API socket (DOCKER_HOST).
# Needs the !reset tag (Docker Compose 2.24.4 or later). CI tests the versions of the runner.
# To pin a digest, set MIMIC_IMAGE and MIMIC_INIT_IMAGE to <image>@sha256:<digest>.
x-mimic: &mimic
  read_only: true
  security_opt: ["no-new-privileges:true"]
  cap_drop: [ALL]
x-mimic-holder: &mimic-holder
  <<: *mimic
  image: ${MIMIC_INIT_IMAGE:-ghcr.io/thaliph/mimic-init:<version>}
  user: "0"
  cap_add: [NET_ADMIN]          # dropped by mimic-init after it installs the rules
  restart: unless-stopped
  environment:
    MIMIC_REDIRECT_TARGET: netns
    MIMIC_REDIRECT_ACTION: hold
  healthcheck:
    test: ["CMD", "/usr/sbin/nft", "list", "table", "inet", "mimic"]
    interval: 2s
    retries: 30
x-mimic-sidecar: &mimic-sidecar
  <<: *mimic
  image: ${MIMIC_IMAGE:-ghcr.io/thaliph/mimic:<version>}
  entrypoint: ["/usr/local/bin/mimic-sidecar"]
  user: "1337:65532"
  restart: unless-stopped
  healthcheck:
    test: ["CMD", "/usr/local/bin/mimic-sidecar", "--ready"]
    interval: 2s
    retries: 30
x-mimic-sidecar-env: &mimic-sidecar-env
  MIMIC_ROLE: external
  MIMIC_POD_NAMESPACE: local
  MIMIC_CONTROLLER_URL: https://mimic-controller:8444
  MIMIC_CONTROLLER_CA_FILE: /var/run/mimic/shared/ca.pem
  MIMIC_TLS_TOKEN_FILE: /var/run/mimic/shared/token
  MIMIC_DISCOVERY_PUSH_INTERVAL: 5s
  MIMIC_EGRESS_PULL_INTERVAL: 5s

services:
  mimic-valkey:
    <<: *mimic
    image: ghcr.io/thaliph/mimic-valkey@sha256:<digest>
    user: "999:1000"      # as the chart: with cap_drop ALL, the entrypoint cannot change the user
    command: ["valkey-server", "--protected-mode", "no", "--dir", "/data", "--appendonly", "yes"]
    networks: [mimic-store]
    volumes: [mimic-valkey:/data]

  mimic-controller:
    <<: *mimic
    image: ${MIMIC_IMAGE:-ghcr.io/thaliph/mimic:<version>}
    environment:
      MIMIC_PLATFORM: local
      MIMIC_VALKEY_URL: redis://mimic-valkey:6379
      MIMIC_UI_ADDR: 0.0.0.0:8080
      MIMIC_UI_PEERS: any
      MIMIC_ASSET_IMPORT: "true"
    ports: ["127.0.0.1:8080:8080"]
    networks: [mimic-ui, mimic-store, front-mimic]   # one <svc>-mimic for each intercepted service
    volumes:
      - ./mimic:/etc/mimic:ro         # the directory, not the file: an editor can replace the file
      - mimic-state:/var/lib/mimic/state
      - mimic-shared:/var/lib/mimic/shared
    depends_on:
      mimic-valkey: {condition: service_healthy}   # without it, a sidecar gets no recording (#896, #900)
    healthcheck:
      test: ["CMD", "/usr/local/bin/mimic-controller", "--ready"]
      interval: 2s
      retries: 30

  # ---- the intercepted service "front" ----
  front-mimic-pod:
    <<: *mimic-holder
    ports: ["8000:8000"]            # moved from front
    networks:
      web: {aliases: [front]}       # the networks of front, as before; front keeps its name
      front-mimic: {}               # internal, shared with the controller only

  front-mimic:
    <<: *mimic-sidecar
    network_mode: service:front-mimic-pod
    environment:
      <<: *mimic-sidecar-env
      MIMIC_WORKLOAD: front
    volumes:
      - mimic-shared:/var/run/mimic/shared:ro
      - front-mimic-trust:/mimic
    depends_on:
      front-mimic-pod: {condition: service_healthy, restart: true}   # restart: true keeps the order
      mimic-controller: {condition: service_healthy}                 # of "docker compose restart"

  front:
    network_mode: service:front-mimic-pod
    ports: !reset []
    expose: !reset []
    networks: !reset {}
    volumes: [front-mimic-trust:/mimic:ro]
    environment:
      SSL_CERT_FILE: /mimic/trust/host/ca-bundle.pem
      REQUESTS_CA_BUNDLE: /mimic/trust/host/ca-bundle.pem
      NODE_EXTRA_CA_CERTS: /mimic/trust/host/mimic-ca.pem
    depends_on:
      front-mimic-pod: {condition: service_healthy, restart: true}
      front-mimic: {condition: service_healthy, restart: true}

networks:
  mimic-ui: {}
  mimic-store: {internal: true}
  front-mimic: {internal: true}

volumes:
  mimic-valkey: {}
  mimic-state: {}
  mimic-shared: {}
  front-mimic-trust: {}
```

The workloads file `mimic/workloads.json` of the example:

```json
{"items": [{"apiVersion": "mimic.platform.io/v1alpha1", "kind": "MimicWorkload",
  "metadata": {"name": "front"},
  "spec": {"deployment": "front", "mode": "discovery", "mock": {"assetImport": true}}}]}
```

The step 11 sets the full list of §7.1 variables on `front`. The list above is an extract. The
step 11 also checks that `!reset` works when the service uses no YAML anchor. Compose ignores
`!reset` with `extends` and anchors (docker/compose#11706).

## 9. Threat model (summary)

The rows are in `docs/security/THREAT_MODEL.md`.

- **Untrusted inputs:** the traffic of the intercepted service (as in a pod), requests on the
  local listener and on the UI from each container that reaches the controller, and asset files.
  The workloads file comes from the developer. The controller still checks it with a size limit
  and a typed parser.
- **Secrets:** the seed and the key of the server CA (`state/`, `0600`), and the local token
  (`shared/token`, `0640`). No environment variable and no log line holds them. The intermediate
  and leaf keys stay in the memory of the sidecar, as in a pod.
- **Privileges:** the holder starts as UID 0 with only `NET_ADMIN`, writes one `nft` table, and
  then holds no capability in any thread. The sidecar is UID 1337 with no capability. The
  controller and Valkey have no capability. Each mimic container has a read-only root file system and
  `no-new-privileges`.
- **Network:** the override file adds no route to the internet and no path between two services.
  Each holder shares an internal network with the controller only (T-24, DCP-13).
- **Attacker in the service container:** it reads the redacted data in `/mimic/state`, as in a
  pod (D-03). It cannot read the token, so it cannot get an intermediate. As UID 1337, or with
  `NET_ADMIN`, it escapes capture (T-24).
- **Attacker in a container that reaches the controller:** it reads the UI and can pin a mock
  asset (T-24). It cannot reach Valkey.
- **Holder of the token:** it acts for each workload of the project and gets intermediates of
  each root, valid for 1 h (T-25).
- **Attacker on the network of the laptop:** it reaches no mimic port. Only the UI is published,
  on `127.0.0.1` (T-26).
- **User with access to the runtime:** it owns the stack (T-26). With rootless Podman, that is the
  account of the user.

## 10. Security review triggers

These triggers of `.claude/skills/deliver-feature/references/policy.md` apply:

- TLS interception or trust: steps 4, 7 and 8 (the CA file, the seed and the server CA on disk,
  the roots and the intermediates of the local listener).
- Authentication, RBAC or namespace isolation: steps 7, 8 and 10 (the local token, the local
  listener, the UI peers).
- Injection, traffic redirection or NetworkPolicy: steps 1, 6 and 11 (the `netns` rules, the
  holder and its capability drop, the compose networks and published ports).
- A parser of untrusted bytes or a resource limit: steps 2 and 8 (the workloads file, the budgets
  of the local listener).
- Supply chain: step 5 adds `nft` and its libraries to the `mimic-init` image. The release
  workflow does not change.

## 11. Steps

Each step is one pull request of less than about 500 changed lines, with its tests first.

1. `mimic-core` `redirect::netns_rules` (DCP-01).
2. `mimic-core` `local::WorkloadsFile` and `spec_keys.txt`, with the check of
   `scripts/check-chart.sh` (DCP-04).
3. `mimic-runtime` `--ready` for the sidecar and the controller (DCP-12).
4. Sidecar `MIMIC_CONTROLLER_CA_FILE` (DCP-11).
5. Images: `nft` in `mimic-init`, the empty directories in `mimic` (DCP-03).
6. `mimic-init` target `netns`, actions `install` and `hold` (DCP-02).
7. Controller local mode: configuration, local state, first read of the file (DCP-05, DCP-06).
8. Controller local listener and its serving certificate (DCP-07).
9. Controller reload of the file and status in memory (DCP-08, DCP-09).
10. Controller `MIMIC_UI_PEERS` (DCP-10).
11. Example, `scripts/e2e-compose.sh` for the layout, and the CI job (DCP-13, DCP-19).
12. `scripts/e2e-compose.sh` for the discovery and the secrets (DCP-14, DCP-18).
13. `scripts/e2e-compose.sh` for the mock, the import and the restarts (DCP-15, DCP-16, DCP-17).
14. Wiki page and changelog (DCP-20).

Order:

- Steps 1 to 5 can run in parallel.
- Step 6 needs 1 and 5. Step 7 needs 2.
- Step 8 needs 7. Step 10 needs 7 only, so it can run in parallel with 8.
- Step 9 needs 8, because DCP-08 and DCP-09 use a fake sidecar on the local listener.
- Step 11 needs 3 to 10. The CI job is in step 11, so each
  later step has CI evidence.
- Step 12 needs 11. Step 13 needs 12. Step 14 needs 11, and can run in parallel with 12 and 13.

Waves: {1, 2, 3, 4, 5} → {6, 7} → {8, 10} → 9 → 11 → 12 → 13, with 14 in parallel after 11.
