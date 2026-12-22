# Local mode: mimic with Docker Compose

> Status: **design, 2026-12-22**, issue #585. The observable contract is `docs/SPEC.md` §7.12, the
> variables of §10.2 to §10.4, the items (#585) of §11.1, the row F-14 of §11.2, and the criteria
> §12.52 (`DCP-01` to `DCP-20`). The threats are T-24 to T-26 and the data rows D-20 to D-23 of
> `docs/security/THREAT_MODEL.md`. The spec is the source of truth. If this page and the spec do
> not agree, the spec is correct.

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
- Podman, and Docker Desktop in CI.

Mesh traffic management is v2.

## 2. Answers to the planning questions

| Question | Recommended option | Reason | Alternatives that lost |
|---|---|---|---|
| Interception | A network namespace that a holder container owns. `mimic-init`, the sidecar and the service join it with `network_mode: service:<svc>-mimic-pod`. | It is the model of a pod. The rules capture each outbound TCP connection of each UID, and each inbound port, with no change to the app. | `HTTP_PROXY`: many clients ignore it (Java, Node `fetch`, gRPC). It sees no inbound traffic. It needs a new `CONNECT` parser of untrusted bytes in the sidecar. |
| Owner of the namespace | A holder that runs `registry.k8s.io/pause`, pinned by digest. | Docker gives a new namespace to a container that restarts. If the sidecar owns the namespace, a crash of the sidecar cuts the service from each network until the service restarts. With a holder, the rules stay and the sidecar restarts in place (F-14). | The sidecar as the owner: one container less, but a crash isolates the service. The app as the owner: the sidecar must start after the app, so the app reads its trust bundle before it exists. |
| Rules | A new target `netns` of `mimic-init`: one `nft` table `inet mimic`. Each UID except the sidecar is captured. | The pod rules flush the built-in `nat` chains `OUTPUT` and `PREROUTING`. Docker puts the jump to its embedded DNS (`127.0.0.11`) in these chains, so the pod rules break name resolution. One table of mimic touches no other rule. | The target `pod`: it breaks DNS. The target `host`: it captures only listed UIDs and refuses UID 0, but many app images run as root. |
| DNS | The holder joins each network of the service, with the alias `<svc>`. The rules do not touch UDP 53 or the loopback interface. | Other services still find `<svc>` by its name. The service still resolves names through the DNS of Docker. | A fixed IP for each service: the override file must then know the subnets of the developer. |
| Inbound ports | The holder takes the `ports` of the service. The override file removes them from the service with `!reset`. | A container in another namespace cannot publish ports. Traffic from the laptop enters the namespace, and the rules send it to the sidecar. | The sidecar publishes the ports: same result, but the ports move twice when the developer removes mimic. |
| Controller | A compose service with `MIMIC_PLATFORM=local`: no Kubernetes client, no webhook, no watch, no `TokenReview`. | The store, the read API, the UI, the mode and the mock work by workload name, so they work with no change. The controller already has traits for the review, the status sink and the deployment reader. Local mode gives other implementations. | A small kind cluster in compose: heavy, slow, and not a no-Kubernetes mode. A new controller binary: a second copy of the same logic. |
| Configuration | A JSON workloads file of `MimicWorkload` items, read again each 2 s. The output of `kubectl get mimicworkloads -o json` is valid. | It is the same data model as a cluster, and the same readers of `spec`. The poll works on bind mounts of Docker Desktop, where file events are not reliable. | A YAML file: the workspace has no YAML crate, and `serde_yaml` is not maintained. Environment variables on each sidecar: the mode would need a restart. |
| Identity and authentication | One local token for each project, made by the controller in the volume `mimic-shared`. Only the sidecars and the controller mount it. The instance is the name of the workload. | The developer does nothing. An app container cannot read the token, so it cannot get an intermediate. | No token: each container on the network `mimic` could get an intermediate of each root. One token for each service: it needs a volume subpath for each service. The developer writes the tokens: more steps for no gain on a laptop. |
| TLS | The service trusts the bundle that the sidecar writes in `/mimic/trust/host/`. The laptop trusts no mimic CA. | Interception occurs in the namespace of the service. The UI is plain HTTP on the loopback address of the laptop. | A CA that the developer adds to the store of the laptop: it opens the laptop to that CA, for no gain. |
| CA of the controller | The controller keeps a server CA in `state/` and copies its certificate to `shared/ca.pem`. The sidecar reads it with the new `MIMIC_CONTROLLER_CA_FILE`. | Compose cannot put the content of a file in an environment variable at run time. | A CA that the developer makes: more steps. Plain HTTP to the controller: a container with `NET_RAW` on the bridge could read the intermediate keys. |
| Valkey | A compose service on the internal network `mimic-store`, with only the controller, and no password. | No container of the developer can reach it. A password needs a file that Valkey reads at start, so a second state service. | A password in `.env`: `docker inspect` shows it. |
| UI | The controller listens on `0.0.0.0:8080` with `MIMIC_UI_PEERS=any`. The laptop publishes `127.0.0.1:8080` only. | A published port reaches the container from the address of the bridge gateway, not from loopback. The `Host` and CSRF checks stay. | The loopback rule: the UI is not usable. A list of allowed subnets: the subnets of Docker are not known in advance. |
| Import of production mocks | The route `PUT /v1/workloads/local/<dep>/assets/<sha256>` of #709, with `curl`. The example sets `MIMIC_ASSET_IMPORT=true`. | No new code. The import keeps its checks of digest, redaction and size. | A directory of asset files that the controller imports at start: new code for one `curl` command. |
| Testing | A new suite `scripts/e2e-compose.sh` in a new CI job `e2e-compose`, after the job `image`. | Docker Engine and Compose are on the GitHub-hosted runners. The suite tests real `nft`, the real DNS of Docker and the real images. | A kind cluster: local mode has no Kubernetes. Docker Desktop: not on the free runners. |

## 3. Network layout

```
 laptop 127.0.0.1:8080 ──▶ mimic-controller (UI)        laptop :8000 ──▶ front-mimic-pod
                                                                          (holder: ports, alias "front")
 ┌──────────────── network namespace of front-mimic-pod ─────────────────────┐
 │ front-mimic-init: nft table inet mimic (UID 0, NET_ADMIN, exits)          │
 │ client ─▶ nft prerouting ─▶ :15006 front-mimic (UID 1337) ─▶ front (app)  │
 │ front ─▶ nft output (each UID except 1337) ─▶ :15001 front-mimic ─▶ users │
 │                                                    └──▶ provider or mock  │
 │ /mimic = volume front-mimic-trust (rw sidecar, ro app)                    │
 └───────────────┬───────────────────────────────────┬──────────────────────┘
       network "default" (alias front)        network "mimic"
       users, provider, other services        │  HTTPS :8444, local token
                                       ┌──────▼───────────┐   network "mimic-store"   ┌──────────────┐
                                       │ mimic-controller │──── (internal: true) ────▶│ mimic-valkey │
                                       │ local mode       │                           └──────────────┘
                                       └──────────────────┘
   volumes: mimic-state (controller only), mimic-shared (controller rw, sidecars ro), mimic-valkey
```

Which service joins which network:

| Service | Networks | Published ports |
|---|---|---|
| `mimic-controller` | `mimic`, `mimic-store` | `127.0.0.1:8080` |
| `mimic-valkey` | `mimic-store` | none |
| `<svc>-mimic-pod` (holder) | the networks of `<svc>`, with the alias `<svc>`, and `mimic` | the `ports` of `<svc>` |
| `<svc>-mimic-init`, `<svc>-mimic`, `<svc>` | the namespace of the holder | none |
| other services of the developer | as before | as before |

The controller mounts `mimic-shared` before the sidecars, because they wait for it to be healthy.
So the new volume gets the owner and the mode of the directory of the `mimic` image (§7.12).

What the developer changes in the own compose file: nothing. The override file does each change.
If `<svc>` has `dns`, `extra_hosts` or `hostname`, the developer moves them to the holder, because
Docker refuses them on a container that joins another namespace.

## 4. Data flow

1. `docker compose -f compose.yaml -f compose.mimic.yaml up` starts `mimic-valkey`, the
   controller and each holder.
2. The controller reads the workloads file and its local state, and makes the state files that do
   not exist. It is then ready (`mimic-controller --ready`).
3. `<svc>-mimic-init` installs the table `inet mimic` in the namespace of the holder, and exits `0`.
4. `<svc>-mimic` starts. It asks the local listener for an intermediate, saves the `root`, writes
   `trust/host/`, and is then ready (`mimic-sidecar --ready`).
5. `<svc>` starts. Its variables of §7.1 point to `/mimic/trust/host/`.
6. The sidecar pushes reports and pulls the mode and the snapshot, as on a VM (§7.11).
7. The developer edits the workloads file. Within 2 s the controller has the new mode. At its
   next pull, the sidecar follows it. The example sets `MIMIC_EGRESS_PULL_INTERVAL=5s` and
   `MIMIC_DISCOVERY_PUSH_INTERVAL=5s`.

## 5. Components and code

| Crate or path | Change | Step |
|---|---|---|
| `mimic-core` `redirect` | `netns_rules`: the pure `nft` script of the target `netns`. | 1 |
| `mimic-core` `local` | `WorkloadsFile::from_json`: the typed check of the file (`serde` with `deny_unknown_fields`), and `spec_keys.txt`. | 2 |
| `mimic-runtime` | `--ready`: one `GET /readyz` to the admin address, standard library only. | 3 |
| `mimic-sidecar` | `MIMIC_CONTROLLER_CA_FILE` in the role `external`. | 4 |
| `Dockerfile`, `scripts/check-*image.sh` | `nft` and its libraries in the `mimic-init` image. The empty directories of §7.12 in the `mimic` image. | 5 |
| `mimic-init` | The target `netns`. | 6 |
| `mimic-controller` `main`, new `local` module | `MIMIC_PLATFORM`, the local state, the serving certificate, the first read of the file into `WorkloadCache` and `ResourceCache`. | 7 |
| `mimic-controller` `sidecar_api` | The local listener: a third kind of listener next to the pod and VM kinds, with a token check in place of the `Reviewer`. | 8 |
| `mimic-controller` `local`, `status` | The reload of the file, the generation, a `StatusSink` that keeps the status in memory and a `DeploymentReader` that answers `NotFound`. | 9 |
| `mimic-controller` `ui` | `MIMIC_UI_PEERS`. | 10 |
| `examples/docker-compose/`, `scripts/e2e-compose.sh` | The example and the first half of the suite. | 11 |
| `scripts/e2e-compose.sh`, `.github/workflows/ci.yml`, `scripts/ci_plan.py` | The second half of the suite and the CI job. | 12 |
| `docs/wiki/Docker-Compose.md`, `CHANGELOG.md` | The developer page. | 13 |

No new crate is necessary. `rcgen`, `rand`, `base64`, `serde_json` and `sha2` are already in the
workspace. The new images are `registry.k8s.io/pause` (the holder, pinned by digest in the
example) and the Debian `nftables` package in the build stage of the `mimic-init` image.

## 6. Configuration, logs and metrics

- Controller: `MIMIC_PLATFORM`, `MIMIC_WORKLOADS_FILE`, `MIMIC_LOCAL_DIR`,
  `MIMIC_LOCAL_SERVER_NAME`, `MIMIC_UI_PEERS`.
- Sidecar: `MIMIC_CONTROLLER_CA_FILE`. The role `external` of §7.11 gives the rest.
- `mimic-init`: `MIMIC_REDIRECT_TARGET=netns`, and `MIMIC_EXCLUDE_INBOUND_PORTS`.
- Logs: INFO `workloads file loaded`, WARN `workloads file refused`, INFO `local state created`,
  INFO `local state loaded`, ERROR `local state invalid`, the `sidecar_api` line with
  `listener: local`, INFO `redirection installed` with `target: netns`.
- Metrics: none new. The local listener counts in `mimic_sidecar_api_requests_total`.

## 7. The override file

The step 11 writes this file as `examples/docker-compose/compose.mimic.yaml`, with real digests. It
intercepts the service `front`. For another service, copy the four blocks of `front`.

```yaml
# docker compose -f compose.yaml -f compose.mimic.yaml up --wait
# Needs Docker Compose 2.24.4 or later (the !reset tag).
x-mimic: &mimic
  read_only: true
  security_opt: ["no-new-privileges:true"]
  cap_drop: [ALL]
x-mimic-sidecar: &mimic-sidecar
  <<: *mimic
  image: ghcr.io/thaliph/mimic:<version>@sha256:<digest>
  command: ["/usr/local/bin/mimic-sidecar"]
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
    command: ["valkey-server", "--protected-mode", "no", "--dir", "/data"]
    networks: [mimic-store]
    volumes: [mimic-valkey:/data]

  mimic-controller:
    <<: *mimic
    image: ghcr.io/thaliph/mimic:<version>@sha256:<digest>
    command: ["/usr/local/bin/mimic-controller"]
    environment:
      MIMIC_PLATFORM: local
      MIMIC_VALKEY_URL: redis://mimic-valkey:6379
      MIMIC_UI_ADDR: 0.0.0.0:8080
      MIMIC_UI_PEERS: any
      MIMIC_ASSET_IMPORT: "true"
    ports: ["127.0.0.1:8080:8080"]
    networks: [mimic, mimic-store]
    volumes:
      - ./mimic/workloads.json:/etc/mimic/workloads.json:ro
      - mimic-state:/var/lib/mimic/state
      - mimic-shared:/var/lib/mimic/shared
    healthcheck:
      test: ["CMD", "/usr/local/bin/mimic-controller", "--ready"]
      interval: 2s
      retries: 30

  # ---- the intercepted service "front" ----
  front-mimic-pod:
    <<: *mimic
    image: registry.k8s.io/pause:<version>@sha256:<digest>
    ports: ["8000:8000"]            # moved from front
    networks:
      default: {aliases: [front]}   # front keeps its name
      mimic: {}

  front-mimic-init:
    image: ghcr.io/thaliph/mimic-init:<version>@sha256:<digest>
    network_mode: service:front-mimic-pod
    user: "0"
    read_only: true
    security_opt: ["no-new-privileges:true"]
    cap_drop: [ALL]
    cap_add: [NET_ADMIN]
    environment:
      MIMIC_REDIRECT_TARGET: netns
    restart: "no"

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
      front-mimic-init: {condition: service_completed_successfully}
      mimic-controller: {condition: service_healthy}

  front:
    network_mode: service:front-mimic-pod
    ports: !reset []
    networks: !reset {}
    volumes: [front-mimic-trust:/mimic:ro]
    environment:
      SSL_CERT_FILE: /mimic/trust/host/ca-bundle.pem
      REQUESTS_CA_BUNDLE: /mimic/trust/host/ca-bundle.pem
      NODE_EXTRA_CA_CERTS: /mimic/trust/host/mimic-ca.pem
    depends_on:
      front-mimic: {condition: service_healthy}

networks:
  mimic: {}
  mimic-store: {internal: true}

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

The step 11 sets the full list of §7.1 variables on `front`. The list above is an extract.

## 8. Threat model (summary)

The rows are in `docs/security/THREAT_MODEL.md`.

- **Untrusted inputs:** the traffic of the intercepted service (as in a pod), requests on the
  local listener and on the UI from each container on the network `mimic`, and asset files. The
  workloads file comes from the developer. The controller still checks it with a size limit and
  a typed parser.
- **Secrets:** the seed and the key of the server CA (`state/`, `0600`), and the local token
  (`shared/token`, `0640`). No environment variable and no log line holds them. The intermediate
  and leaf keys stay in the memory of the sidecar, as in a pod.
- **Privileges:** `mimic-init` is UID 0 with only `NET_ADMIN`, and writes one `nft` table. The
  sidecar is UID 1337 with no capability. The controller and Valkey have no capability. Each
  mimic container has a read-only root file system and `no-new-privileges`.
- **Attacker in the service container:** it reads the redacted data in `/mimic/state`, as in a
  pod (D-03). It cannot read the token, so it cannot get an intermediate. As UID 1337, or with
  `NET_ADMIN`, it escapes capture (T-24).
- **Attacker in another container on `mimic`:** it reads the UI and can pin a mock asset (T-24).
  It cannot reach Valkey.
- **Holder of the token:** it acts for each workload of the project and gets intermediates of
  each root, valid for 1 h (T-25).
- **Attacker on the network of the laptop:** it reaches no mimic port. Only the UI is published,
  on `127.0.0.1` (T-26).
- **User with access to Docker:** it owns the stack (T-26).

## 9. Security review triggers

These triggers of `.claude/skills/deliver-feature/references/policy.md` apply:

- TLS interception or trust: steps 4, 7 and 8 (the CA file, the seed and the server CA on disk,
  the roots and the intermediates of the local listener).
- Authentication, RBAC or namespace isolation: steps 7, 8 and 10 (the local token, the local
  listener, the UI peers).
- Injection, traffic redirection or NetworkPolicy: steps 1, 6 and 11 (the `netns` rules, the
  compose networks and published ports).
- A parser of untrusted bytes or a resource limit: steps 2 and 8 (the workloads file, the budgets
  of the local listener).
- Supply chain: step 5 adds `nft` and its libraries to the `mimic-init` image, and step 11 pins
  `registry.k8s.io/pause`. The release workflow does not change.

## 10. Steps

Each step is one pull request of less than about 500 changed lines, with its tests first.

1. `mimic-core` `redirect::netns_rules` (DCP-01).
2. `mimic-core` `local::WorkloadsFile` and `spec_keys.txt`, with the check of
   `scripts/check-chart.sh` (DCP-04).
3. `mimic-runtime` `--ready` for the sidecar and the controller (DCP-12).
4. Sidecar `MIMIC_CONTROLLER_CA_FILE` (DCP-11).
5. Images: `nft` in `mimic-init`, the empty directories in `mimic` (DCP-03).
6. `mimic-init` target `netns` (DCP-02).
7. Controller local mode: configuration, local state, serving certificate, first read of the file
   (DCP-05, DCP-06).
8. Controller local listener (DCP-07).
9. Controller reload of the file and status in memory (DCP-08, DCP-09).
10. Controller `MIMIC_UI_PEERS` (DCP-10).
11. Example, and `scripts/e2e-compose.sh` for the layout, the discovery and the secrets (DCP-13,
    DCP-14, DCP-18).
12. `scripts/e2e-compose.sh` for the mock, the import and the restart, and the CI job (DCP-15,
    DCP-16, DCP-17, DCP-19).
13. Wiki page and changelog (DCP-20).

Steps 1 to 5 can run in parallel. Step 6 needs 1. Step 7 needs 2. Steps 8, 9 and 10 need 7, and
can run in parallel. Step 11 needs 3 to 10. Step 12 needs 11. Step 13 needs 11, and can run in
parallel with 12.

Docker Desktop on macOS and Windows is not in CI. Before the release, the maintainer runs the
example once on Docker Desktop and records the result on #585.
