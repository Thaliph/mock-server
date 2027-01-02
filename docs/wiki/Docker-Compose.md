# Docker Compose

You can run mimic on your laptop, beside the services of a Docker Compose project. A Kubernetes cluster is not
necessary. mimic does three things for a service that you select:

1. It records the APIs that the service exposes, and the calls that the service makes to other services.
2. It shows them in a web page, the UI.
3. In the mode `mock`, it answers the HTTP and gRPC calls of the service from the recording. The real HTTP services get
   no call, and you can stop them. **A database is not mocked: the calls to it stay real.**

You do not change your services or your compose file. You add a second compose file, the *override file*.

> **Warning: for development only.** This is what mimic does on your machine in this mode:
>
> - **It does not change the machine.** It writes no firewall rule, route, file or certificate of the machine. Its
>   firewall rules exist only in the network namespace of the service that you select, and they go away with it.
> - **One container for each selected service, the holder, has the capability `NET_ADMIN`,** to write these rules. It
>   removes its capabilities after that. No container is `privileged`, and none gets the socket of Docker or Podman.
> - **It opens one port:** `127.0.0.1:8080`, the UI, with no password. The optional graphs open `127.0.0.1:3000`, also
>   with no password. The ports of your
>   service stay as you write them: mimic does not limit or open them.
> - **With Docker, each local user of the machine can read, change and delete the recordings,** at the address of the
>   Valkey container, also without the right to run `docker`. Do not use this mode on a shared machine.
> - **It decrypts the HTTPS calls of the selected service.** It makes a CA for that. Only the selected service trusts
>   this CA, through environment variables. The key is in the volume `mimic-state`, not encrypted.
> - **It records HTTP:** paths, headers, the types of the fields, and some sample messages. It replaces known credentials
>   before it stores them, but it cannot know each secret, and it does not hide personal data. Do not use real secrets or
>   the data of real users. For another protocol, for example a database, it records the address and the number of bytes, not the content.
> - **It adds no encryption between your services** (no mTLS).
> - **In `mock`, a database is still the real one, and the service writes to it.** `"tcp": "refuse"` stops that: see
>   [Databases, brokers and WebSockets](#databases-brokers-and-websockets).
> - **Without the line `COMPOSE_FILE` in the file `.env` of the project, Docker Compose does not know mimic.** Then
>   `docker compose up` starts the service again without mimic, and its calls are real, also in `mock`.

mimic adds these containers to the project. In this list, `front` is the service that you select:

| Container | Work |
|---|---|
| `mimic-controller` | Stores the recordings and serves the UI on `http://localhost:8080`. There is one for the project. |
| `mimic-valkey` | The database of the controller. |
| `front-mimic` | The *sidecar*: the proxy of `front`. All TCP traffic of `front` goes through it, but not DNS. |
| `front-mimic-pod` | The *holder*: it owns the network of `front` and sends its traffic to the sidecar. |

## Requirements

| Requirement | Versions that we tested |
|---|---|
| Linux on `amd64` with Docker Engine, or with rootless Podman 6 or later | Docker Engine 29.10, Podman 6.2.1 |
| Docker Compose 2.24.4 or later (also with Podman) | 5.8.1 |
| `git`, `curl` and `jq` for the commands of this page | |
| The port 8080 of `localhost` is free, 8000 for the example, and 3000 for the [graphs](#graphs-over-time-optional) | |

**Not supported:** Docker Desktop, macOS, Windows, rootful Podman, Podman before version 6 and `podman-compose` (the
Python tool). mimic images for `arm64` exist, but no test of this page runs on `arm64`.

### Preflight check

Before you create the Compose containers, run the read-only preflight script from `examples/docker-compose`:

```bash
./preflight.sh
```

The script checks that the container runtime runs on Linux, that Docker Compose v2 is available, and runs one temporary
read-only `mimic-init` container with `MIMIC_REDIRECT_TARGET=netns`, `MIMIC_REDIRECT_ACTION=check`,
`--cap-drop ALL`, and `--cap-add NET_ADMIN`. It runs `nft -c -f -` and makes no change to host or container networking.
If a prerequisite is missing (for example `missing_nftables_kernel_support` or `missing_net_admin`), the script exits
`1` and prints the cause and a hint.

### Verify the images (optional)

The images are signed. To verify them, install [cosign](https://docs.sigstore.dev/cosign/system_config/installation/).
Replace `<version>` with the version of the release:

```bash
V=<version>
for image in ghcr.io/thaliph/mimic ghcr.io/thaliph/mimic-init; do
  cosign verify "$image:$V" --certificate-oidc-issuer https://token.actions.githubusercontent.com \
    --certificate-identity "https://github.com/Thaliph/mock-server/.github/workflows/release.yml@refs/tags/v$V"
done
```

The output of cosign gives the digest of each image. To run exactly these images, set the two variables below. The
override file uses them:

```bash
export MIMIC_IMAGE=ghcr.io/thaliph/mimic@sha256:<digest>
export MIMIC_INIT_IMAGE=ghcr.io/thaliph/mimic-init@sha256:<digest>
```

### With Podman

Podman runs the project with Docker Compose, through its API socket. Install the Docker Compose program too. Then do
these commands as your user, not as root:

```bash
systemctl --user enable --now podman.socket
export DOCKER_HOST=unix://$XDG_RUNTIME_DIR/podman/podman.sock
```

Then all `docker compose` commands of this page use Podman. Set `DOCKER_HOST` in each new terminal.

- Use rootless Podman, version 6 or later. An older version lets separated networks reach each other.
- `podman compose` is the same if it uses Docker Compose. `podman-compose` does not work.

### With SELinux (Fedora, RHEL)

A container can read a directory of the laptop only if the mount has the option `:z`. The files of the example have it.
Add it to the bind mounts of your services if they do not have it.

## Before you start

> **Warning:** read these limits before the first command.
>
> - **A user who can run `docker` or `podman` commands can read all data of mimic**, also its keys.
> - **The services that you intercept can call the UI.** They can read the recordings and add one. The UI is open on
>   `localhost` only, not on your network.
> - **Some calls are not intercepted, also in `mock`:** the calls to TCP port 53, and the calls of a process with UID
>   1337, or in a container with `NET_ADMIN` or `privileged: true`. An app that runs as root can take this UID. See
>   [Security](Security#accepted-limits).
> - **After a restart of the daemon or of the laptop,** some first calls can be real, because no order of start exists.
>   Do `docker compose restart` before you use a project in `mock`.
> - All sidecars of a project use one token. Use one project for each developer.

## Add mimic to your project

Do this in the directory of your `compose.yaml`. You do not change this file. The commands below select the service
`api`. Replace `api` with the name of your service.

**1. Copy two items of the example:** the override file and the directory `mimic`. First clone this
repository, and set `MIMIC` to the directory of the clone, for example `export MIMIC=$HOME/mock-server`:

```bash
cp -R "$MIMIC/examples/docker-compose/compose.mimic.yaml" "$MIMIC/examples/docker-compose/mimic" .
```

**2. Change the copy.** The example selects the service `front`, on the network `web`:

```bash
sed -i -e 's/front/api/g' -e 's/web: {/default: {/' -e '/only for a private CA/d' \
  compose.mimic.yaml mimic/workloads.json
```

Then write the ports by hand. In `compose.mimic.yaml`, find these two lines, and replace the value of `ports` with the
`ports` of `api` in your `compose.yaml`, without a change. For example, if `api` has `"3000:80"`:

```yaml
  api-mimic-pod:
    ports: ["3000:80"]
```

The left number is the port of your machine, and the right number is the port of the container. `"3000:80"` also accepts
calls from your network, as without mimic. `"127.0.0.1:3000:80"` accepts calls from your machine only. If `api` has no
`ports`, delete the line `ports`.

These are all the changes:

```diff
-  front-mimic-pod:
+  api-mimic-pod:
-    ports: ["127.0.0.1:8000:8000"]       # the ports of your service
+    ports: ["3000:80"]
     networks:
-      web: {aliases: [front]}            # the networks of your service. With no "networks" key: default
+      default: {aliases: [api]}
-  front-mimic:                           # and the same for its keys, its network and its volume
+  api-mimic:
-      - provider-ca:/etc/ssl/certs:ro    # only for a private CA
-      provider: {condition: service_healthy}         # only for a private CA
-  front:
+  api:
-      "metadata": {"name": "front"},     # in mimic/workloads.json
-      "spec": {"deployment": "front", "mode": "discovery"}
+      "metadata": {"name": "api"},
+      "spec": {"deployment": "api", "mode": "discovery"}
```

**3. Name the two files in `.env`.** Docker Compose reads the file `.env` of the project in each terminal, so each command
includes mimic. If you have a `compose.override.yaml`, put it between the two names. A variable `COMPOSE_FILE` of the
terminal has priority over this line: do not set it.

```bash
printf '\nCOMPOSE_FILE=compose.yaml:compose.mimic.yaml\n' >> .env
```

**4. Start the project.** The UI is on <http://localhost:8080/ui/>:

```bash
docker compose up -d --wait
```

If the pull of an image fails with `not found`, the version in `compose.mimic.yaml` is not published. Use the file of a
[release](https://github.com/Thaliph/mock-server/releases): do `git checkout v<version>` in the clone, then steps 1 and 2 again.

**5. Before you trust a mock, make sure that it is active.** After you set `mock` in `mimic/workloads.json`, wait 30
seconds, then do this check. `up --wait` does not do it: if you change a name in the file after the first start, all containers
are healthy, and the sidecar keeps the mode that it had.

```bash
curl -fsS http://localhost:8080/v1/resources | jq -r '.workloads[].resources[]
  | "\(.name) \(.status.mode.mode) \(.status.conditions[]? | select(.type == "ModeApplied") | .status)"'
docker inspect -f '{{.HostConfig.NetworkMode}}' "$(docker compose ps -q api)"
```

The mock is active only if you see these two lines, with the name of your service:

```text
api mock True
container:<id>
```

| Other output | Cause |
|---|---|
| No line with `api`, or `False` | The sidecar did not apply the change yet: wait 30 seconds and do the check again, also after a restart. If the output stays the same, no sidecar uses this item: `metadata.name` and `spec.deployment` must be equal to `MIMIC_WORKLOAD`. The log of `api-mimic` then has `egress pull failed` with the status `403`. |
| `discovery` | The controller did not read your change: see [The workloads file](#the-workloads-file). |
| The second line does not begin with `container:` | The service runs without mimic. Do step 3, then `docker compose up -d --wait`. |

**6. To remove mimic,** first [remove the graphs](#graphs-over-time-optional) if you added them. Then stop the project, start it without the override file, and delete the volumes of mimic. The volumes
of your services stay. Here `myapp` is the name of the project: `docker compose ls` shows it.

```bash
docker compose down
sed -i '/^COMPOSE_FILE=/d' .env
docker compose up -d --wait
docker volume rm myapp_mimic-valkey myapp_mimic-state myapp_mimic-shared myapp_api-mimic-trust
rm -r compose.mimic.yaml mimic
```

## Try the example

The example has four small services. `front` calls `users` in HTTP, and `provider` in HTTPS. `provider` plays an external
API. `back` has no relation with them. mimic intercepts `front` only.

**1. Start it.** Clone the repository and go to the example:

```bash
git clone https://github.com/Thaliph/mock-server.git
cd mock-server/examples/docker-compose
```

The file `.env` of the example gives the two compose files to Docker Compose:

```bash
docker compose up -d --wait
```

**2. Send some traffic.** `front` answers on its usual port:

```bash
curl -fsS http://localhost:8000/front/users/1
curl -fsS http://localhost:8000/front/provider/rates/1
```

**3. See the APIs.** After about 10 seconds, open <http://localhost:8080/ui/> and select `local/front`. You see the API
of `front`, and its calls to `users` and to `provider`. In a terminal:

```bash
curl -fsS http://localhost:8080/v1/workloads/local/front/endpoints \
  | jq -r '.endpoints[] | "\(.direction) \(.method) \(.authority // "") \(.template)"'
```

**4. Switch to mock.** The file `mimic/workloads.json` has the mode of each intercepted service. Change `discovery` to
`mock` in your editor, or with this command:

```bash
sed -i 's/"mode": "discovery"/"mode": "mock"/' mimic/workloads.json
```

A restart is not necessary. Wait 30 seconds. Then the sidecar answers the calls of `front`. It answers only a request
that it recorded. For another request, `front` gets the status `599`: see [Mock mode](Mock-mode). Make sure that the mock
is active, as in step 5 of the section above:

```bash
curl -fsS http://localhost:8080/v1/resources | jq -r '.workloads[].resources[]
  | "\(.name) \(.status.mode.mode) \(.status.conditions[]? | select(.type == "ModeApplied") | .status)"'
docker inspect -f '{{.HostConfig.NetworkMode}}' "$(docker compose ps -q front)"
```

The output is `front mock True`, then a line that begins with `container:`.

The mock gives back the JSON bodies and the form bodies, up to 256 KiB. For another type, for example HTML, text, XML or
an image, it gives the status and the headers with an **empty body**.

**5. Stop the real services.** A stopped service has no name on the network, so `front` cannot find `users`. The file
`compose.offline.yaml` gives the names `users` and `provider` an address that no host uses. The sidecar answers and
never connects to it. Use this file only in `mock`. `docker compose down` keeps the recordings: they are in volumes.

```bash
docker compose down
echo 'COMPOSE_FILE=compose.yaml:compose.mimic.yaml:compose.offline.yaml' > .env
docker compose up -d --wait
docker compose stop users provider
```

The same two requests still get their answers:

```bash
curl -fsS http://localhost:8000/front/users/1
curl -fsS http://localhost:8000/front/provider/rates/1
```

**6. Go back to the real services.**

```bash
sed -i 's/"mode": "mock"/"mode": "discovery"/' mimic/workloads.json
docker compose down
echo 'COMPOSE_FILE=compose.yaml:compose.mimic.yaml' > .env
docker compose up -d --wait
```

## Graphs over time (optional)

The UI shows the APIs and the totals. To see how the calls change with time, add Prometheus and Grafana. They need about
300 MB of memory, and the download of their images is about 600 MB.

> **Warning:** Grafana has no password. It is open on `localhost` only, and a reader cannot change the dashboards. Each user of the
> machine can read it. It shows the names of the hosts that your services call, and counts. It shows no path and no body.

**In the example,** add the third file to `.env`, then start the project again:

```bash
sed -i '/^COMPOSE_FILE=/s/$/:compose.mimic-monitoring.yaml/' .env
docker compose up -d --wait
```

**In your project,** first copy the files. Replace `api` with the name of your service, as in
[Add mimic to your project](#add-mimic-to-your-project):

```bash
cp -R "$MIMIC/examples/docker-compose/compose.mimic-monitoring.yaml" "$MIMIC/examples/docker-compose/mimic-monitoring" .
cp -R "$MIMIC/deploy/helm/mimic/dashboards" mimic-monitoring/
sed -i -e 's/front/api/g' -e 's#\.\./\.\./deploy/helm/mimic/dashboards#./mimic-monitoring/dashboards#' \
  compose.mimic-monitoring.yaml mimic-monitoring/prometheus.yml
sed -i '/^COMPOSE_FILE=/s/$/:compose.mimic-monitoring.yaml/' .env
docker compose up -d --wait
```

Open <http://localhost:3000>. After some calls, the home page answers these questions, for all your services:

| Question | Panel |
|---|---|
| Does mimic see my service? | **Proxy of each service**: `DOWN` means that its calls are refused |
| Are the answers real or from the mock? | **Mode**. A purple line marks each change of the mode on the graphs |
| Does something fail, and where? | **Failed calls**, then **Errors of each dependency** |
| Which dependency is slow? | **Dependency response time** |
| Does the recording have all the calls? | **Not recorded**: the calls that got `599` in `mock` |

The menu **More detail** opens the other dashboards. The words *deployment* and *pod* there are the name of your service.
Grafana shows counts, not single calls. To see the path of each call that the mock does not know (replace `front` with the
name of your service):

```bash
docker compose logs --no-log-prefix front-mimic \
  | jq -r 'select(.mock == "miss") | "\(.timestamp) \(.method) \(.authority)\(.path) \(.mock_miss)"'
```

For a second service, add its network `<svc>-mimic` to `mimic-prometheus` in `compose.mimic-monitoring.yaml`, and
`<svc>-mimic-pod:15100` to the first list of `mimic-monitoring/prometheus.yml`. Then do
`docker compose up -d --force-recreate mimic-prometheus`.

If the port 3000 is not free, change it in `ports` and in `GF_SERVER_ROOT_URL`, for example to `127.0.0.1:13000:3000` and
`http://localhost:13000/`. Prometheus keeps 7 days.

If you copied `compose.mimic.yaml` before this file existed, add the line `MIMIC_EXCLUDE_INBOUND_PORTS: "15100"` below
`MIMIC_REDIRECT_ACTION`. Without it, `GET /metrics` appears in the APIs of your service. Then do `docker compose down` and
`docker compose up -d --wait`.

**To remove the graphs** and keep mimic (here `myapp` is the name of the project):

```bash
docker compose down
sed -i 's/:compose.mimic-monitoring.yaml//' .env
docker volume rm myapp_mimic-prometheus
rm -r compose.mimic-monitoring.yaml mimic-monitoring
docker compose up -d --wait
```

## Stop and remove

To run your services without mimic, remove the containers and start the project without the override file. This is also
the solution if mimic does not start:

```bash
docker compose down
docker compose -f compose.yaml up -d --wait
```

To remove everything, with the recordings and the keys:

> **Warning:** `-v` also deletes the volumes of your services in this project, for example a database.

```bash
docker compose down -v --remove-orphans
```

## More about your project

`<svc>` is the name of your service. It uses the network of the holder. Thus the runtime refuses some keys on `<svc>`,
and they go to the holder:

| Key of `<svc>` | What to do |
|---|---|
| `ports`, `networks` | Copy them to the holder. Keep the network `<svc>-mimic` there. The override file removes them from `<svc>` with `!reset`. |
| `expose` | The override file removes it. A copy is not necessary. |
| `dns`, `extra_hosts`, `hostname`, `links`, `mac_address` | Move them from your compose file to the holder. |

To intercept a second service, copy the blocks between the two `front` lines, the network and the volume. Add its network
`<svc>-mimic` to `mimic-controller`, and add an item to `mimic/workloads.json`.

Your services keep their networks. Two services that could not reach each other before still cannot.

**HTTPS.** The sidecar decrypts the HTTPS calls of `<svc>`. The override file gives `<svc>` a trust bundle with the
variables `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, `NODE_EXTRA_CA_CERTS` and `JAVA_TOOL_OPTIONS`. Your
laptop trusts no certificate of mimic. If your application does not read one of these variables, the sidecar cannot
record its HTTPS calls: see [TLS interception](TLS-interception). The override file replaces your value of
`JAVA_TOOL_OPTIONS`: if you have one, add it to the value there.

**Another port for the UI.** If your project uses the port 8080, change `127.0.0.1:8080:8080` of `mimic-controller`, for
example to `127.0.0.1:18080:8080`.

**A private CA.** If `<svc>` calls a server with a private CA, the sidecar must trust that CA. Make one file with the
public CAs and your CA. Mount it on `/etc/ssl/certs/ca-certificates.crt` of `<svc>-mimic`:

```yaml
    volumes:
      - ./my-ca-certificates.crt:/etc/ssl/certs/ca-certificates.crt:ro,z
```

The example mounts a volume on the directory `/etc/ssl/certs`, because `provider` makes its CA at its first start.

## The workloads file

`mimic/workloads.json` has one item for each intercepted service. An item is a `MimicWorkload`, as in a cluster. Thus the
output of `kubectl get mimicworkloads -o json` is a valid file, if no item has `spec.vm`.

| Key of `spec` | Meaning |
|---|---|
| `deployment` | The name of the service, as in `MIMIC_WORKLOAD`. |
| `mode` | `discovery`: record. `mock`: answer the outbound calls. `none`: do not record. |
| `mock.match`, `mock.latencyFactor` | See [Mock mode](Mock-mode). |
| `mock.tcp` | `relay` (default) or `refuse`: see [Databases, brokers and WebSockets](#databases-brokers-and-websockets). |
| `mock.asset` | The digest of a pinned recording. Without it, `mock` uses all recorded calls. |
| `mock.passthrough` | Destinations that stay real in `mock`: see [Databases, brokers and WebSockets](#databases-brokers-and-websockets). |
| `tls.exclude` | Names that mimic does not decrypt: see [TLS interception](TLS-interception). |
| `mock.assetImport` | `true`: you can import a recording for this service. |
| `discovery.redact` | More names of fields to hide: see [Discovery and redaction](Discovery-and-redaction). |
| `discovery.paths` | Paths that you know, such as `/products/{sku}`: see [Paths that you declare](Discovery-and-redaction#paths-that-you-declare). |

The controller reads the file again each 2 seconds. If the file has an error, the controller keeps the last correct one
and writes `workloads file refused` with the place of the error. At start, an error stops the controller. To see its
messages:

```bash
docker compose logs mimic-controller
```

The containers do not run as your user. If the controller writes `unreadable`, do `chmod -R go+rX mimic`.

## Databases, brokers and WebSockets

mimic can answer only HTTP and gRPC. In `none` and `discovery`, all other traffic works, and mimic closes no idle
connection. In `mock`:

- **A database without TLS stays real by default,** for example PostgreSQL, MySQL or Redis, because mimic cannot invent its
  answers. You do not need a setting for it: the HTTP dependencies are mocked, and the database must run. **What the
  service writes goes to this database.** To refuse these connections, set `"tcp": "refuse"` in `spec.mock`.
- **TLS from the first byte is closed** if it is not HTTPS, for example `rediss://`. A WebSocket gets the status `599`.

[Databases and other TCP protocols](Mock-mode#databases-and-other-tcp-protocols) has the list of the protocols.

To keep some destinations real in `mock`, add them to `mimic/workloads.json`. A restart is not necessary:

```json
"mock": { "tcp": "refuse", "passthrough": ["events", "172.30.0.10"] }
```

Use a host name for HTTP, WebSocket and TLS. A database connection carries no host name, so only the IP address works
for it. This command shows the address of the service `db`:

```bash
docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}' "$(docker compose ps -q db)"
```

The address can change when the container is created again. To keep it, set `ipv4_address` for the service in your
`compose.yaml`, in a network with a fixed `subnet`.

The sidecar does not save this list. After a restart, until it reaches the controller, it decrypts no TLS, records
nothing, and mocks or closes the calls to these destinations like the other calls. If a destination must stay real also when the controller is down, set
`MIMIC_MOCK_PASSTHROUGH: events,172.30.0.10` in `environment` of `<svc>-mimic`, then do `docker compose up -d --wait`. The
entries of the variable and of the file add up. The same is true for `tls.exclude` and `MIMIC_TLS_EXCLUDE`, and for
`discovery.redact` and `MIMIC_DISCOVERY_REDACT_NAMES`, and for `discovery.paths` and `MIMIC_DISCOVERY_PATHS`.
Write the paths in the file: the controller, which puts the reports together, does not know the variable.

## Logs, metrics and APIs for a program

For graphs, see [Graphs over time](#graphs-over-time-optional).
[Read the telemetry](Monitoring#read-the-telemetry) has the commands for the logs, the metrics, the health and the
discovered APIs, also for Docker Compose. Open <http://localhost:8080/ui/map> to see the graph of calls between
services. Access logs are on by default; confirm that traffic crosses the sidecar of `front` with:

```bash
docker compose logs -f --no-log-prefix front-mimic | jq -c 'select(.target == "access")'
```

If the image of your service has no `curl`, this command reads the metrics of the sidecar of `front`, from a
container in the same network:

```bash
docker run --rm --user 1000 --network "container:$(docker compose ps -q front-mimic-pod)" \
  docker.io/library/busybox:1.37.0@sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028 \
  wget -qO- http://127.0.0.1:15100/metrics
```

## Use a recording of a cluster

A mimic controller in a cluster can export a pinned recording, the *asset file*.
[Multi-environment](Multi-environment) shows the pin and the export. The export gives a file and its digest, a SHA-256.

First permit the import: set `"mock": {"assetImport": true}` in `spec` of the item in `mimic/workloads.json`. Then set
`ASSET` to the digest, and send the file to your controller:

```bash
curl -fsS -X PUT -H 'Content-Type: application/json' --data-binary @front.mimic-asset.json \
  "http://localhost:8080/v1/workloads/local/front/assets/$ASSET"
```

To use it, set `"mode": "mock"` in `spec`, and `"asset": "<digest>"` in `mock`.

## Restarts

mimic refuses the calls of the service when it cannot process them. It does not send them to the real services. In
`mock`, the calls to a database are the exception while the sidecar runs: they are real by default.

| Event | Result | What to do |
|---|---|---|
| The sidecar stops or restarts. | The calls from and to the service are refused until the sidecar runs again. HTTP mocks then work at once. HTTPS mocks wait for the controller, at most about one minute. | Nothing. After `docker stop`, do `docker compose up -d`. |
| Valkey does not start. | After about one minute, `docker compose up` fails with `dependency failed to start: container …-mimic-valkey-1 is unhealthy`. The service does not start. | Read the log of `mimic-valkey` and repair the cause, then do `docker compose up -d`. Or start the project without mimic. |
| The sidecar gets no mode at its first start, for example because of a wrong name in `mimic/workloads.json`. | It makes no real call and is not healthy. After about one minute, `docker compose up` fails with `dependency failed to start`, and the service does not start. | Read the log of the sidecar: `egress pull failed` with the status `403` is a wrong name. Repair the cause, then do `docker compose down` and `docker compose up -d --wait`. The volumes stay. |
| The controller stops. | The sidecar keeps its mode and its recording. | Start it again. |
| The holder restarts. | The service has no network, and its ports are refused. The project does not repair itself. | `docker compose restart` |
| The daemon or the laptop restarts. | Some containers can stay stopped, or have no network. After a reboot, rootless Podman starts none of them. | `docker compose restart` |
| The holder cannot install its rules. | The service does not start. | Read the log of the holder, or start the project without mimic. |

The recovery is always this command:

```bash
docker compose restart
```

**A change of the holder.** If you change the holder in the override file, for example its `ports`, or if you use a new
version of mimic, do `docker compose down` and then `docker compose up -d --wait`. Podman cannot replace a holder while
other containers use its network.

`docker compose up -d` does not repair the project after a restart of the holder, because each container runs.

## Not in this version

- The mesh, the gateway, load tests and virtual machines. They need a cluster.
- More than one container of an intercepted service: do not use `--scale` on it.
- One controller for two compose projects.
- A change of the mode from the UI, and a workloads file in YAML.
- The CAs that only the image of your service has. Use "A private CA" above.
- Docker Desktop, macOS, Windows and `podman-compose`.

The contract is section 7.12 of
[the spec](https://github.com/Thaliph/mock-server/blob/main/docs/SPEC.md#712-local-mode-with-docker-compose-585).
