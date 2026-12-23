# Docker Compose

You can run mimic on your laptop, beside the services of a Docker Compose project. A Kubernetes cluster is not
necessary. mimic does three things for a service that you select:

1. It records the APIs that the service exposes, and the calls that the service makes to other services.
2. It shows them in a web page, the UI.
3. In the mode `mock`, it answers the calls of the service from the recording. The real services get no call, and
   you can stop them.

You do not change your services or your compose file. You add a second compose file, the *override file*.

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
| The ports 8000 and 8080 of `localhost` are free | |

**Not supported:** Docker Desktop, macOS, Windows, rootful Podman, Podman before version 6 and `podman-compose` (the
Python tool). mimic images for `arm64` exist, but no test of this page runs on `arm64`.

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
> - **Do not use this mode for production or with real secrets.** mimic hides credentials before it stores data. It
>   cannot know each secret of your application.
> - **A user who can run `docker` or `podman` commands can read all data of mimic**, also its keys.
> - **The services that you intercept can call the UI.** They can read the recordings and add one. The UI is open on
>   `localhost` only, not on your network.
> - **Some calls are not intercepted, also in `mock`:** the calls to TCP port 53, and the calls of a process with UID
>   1337, or in a container with `NET_ADMIN` or `privileged: true`.
> - **After a restart of the daemon or of the laptop,** some first calls can be real, because no order of start exists.
>   Do `docker compose restart` before you use a project in `mock`.
> - All sidecars of a project use one token. Use one project for each developer.
> - The keys of mimic are files in the volume `mimic-state`, not encrypted.

## Try the example

The example has four small services. `front` calls `users` in HTTP, and `provider` in HTTPS. `provider` plays an external
API. `back` has no relation with them. mimic intercepts `front` only.

**1. Start it.** Clone the repository and go to the example:

```bash
git clone https://github.com/Thaliph/mock-server.git
cd mock-server/examples/docker-compose
```

The variable `COMPOSE_FILE` gives the two files to Docker Compose, so you do not repeat them. Set it in each new
terminal:

```bash
export COMPOSE_FILE=compose.yaml:compose.mimic.yaml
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

A restart is not necessary. After about 10 seconds, the sidecar answers the calls of `front`. It answers only a request
that it recorded. For another request, `front` gets the status `599`: see [Mock mode](Mock-mode).

**5. Stop the real services.** A stopped service has no name on the network, so `front` cannot find `users`. The file
`compose.offline.yaml` gives the names `users` and `provider` an address that no host uses. The sidecar answers and
never connects to it. Use this file only in `mock`. `docker compose down` keeps the recordings: they are in volumes.

```bash
docker compose down
export COMPOSE_FILE=compose.yaml:compose.mimic.yaml:compose.offline.yaml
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
export COMPOSE_FILE=compose.yaml:compose.mimic.yaml
docker compose up -d --wait
```

## Stop and remove

To run your services without mimic, remove the containers and start the project without the override file. This is also
the solution if mimic does not start:

```bash
export COMPOSE_FILE=compose.yaml:compose.mimic.yaml
docker compose down
docker compose -f compose.yaml up -d --wait
```

To remove everything, with the recordings and the keys:

> **Warning:** `-v` also deletes the volumes of your services in this project, for example a database.

```bash
export COMPOSE_FILE=compose.yaml:compose.mimic.yaml
docker compose down -v --remove-orphans
```

## Add mimic to your project

Copy `compose.mimic.yaml` and the directory `mimic` of the example next to your `compose.yaml`. Then change the copy.
Here `<svc>` is the name of your service.

1. Replace `front` with `<svc>` in the names of the services, the network and the volume, and in `MIMIC_WORKLOAD`.
2. Set `ports` of `<svc>-mimic-pod` to the `ports` of `<svc>`.
3. Set `networks` of `<svc>-mimic-pod` to the networks of `<svc>`, each with the alias `<svc>`. Keep `<svc>-mimic`. If
   `<svc>` has no `networks`, its network is `default`.
4. Remove the two lines with the comment `only for a private CA`.
5. Set `metadata.name` and `spec.deployment` to `<svc>` in `mimic/workloads.json`.

`<svc>` uses the network of the holder. Thus the runtime refuses some keys on `<svc>`, and they go to the holder:

| Key of `<svc>` | What to do |
|---|---|
| `ports`, `networks` | Copy them to the holder. The override file removes them from `<svc>` with `!reset`. |
| `expose` | The override file removes it. A copy is not necessary. |
| `dns`, `extra_hosts`, `hostname`, `links`, `mac_address` | Move them from your compose file to the holder. |

To intercept a second service, copy the blocks between the two `front` lines, the network and the volume. Add its network
`<svc>-mimic` to `mimic-controller`, and add an item to `mimic/workloads.json`.

Your services keep their networks. Two services that could not reach each other before still cannot.

**HTTPS.** The sidecar decrypts the HTTPS calls of `<svc>`. The override file gives `<svc>` a trust bundle with the
variables `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, `NODE_EXTRA_CA_CERTS` and `JAVA_TOOL_OPTIONS`. Your
laptop trusts no certificate of mimic. If your application does not read one of these variables, the sidecar cannot
record its HTTPS calls: see [TLS interception](TLS-interception).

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
| `mock.match`, `mock.passthrough`, `mock.latencyFactor` | See [Mock mode](Mock-mode). |
| `mock.asset` | The digest of a pinned recording. Without it, `mock` uses all recorded calls. |
| `mock.assetImport` | `true`: you can import a recording for this service. |
| `discovery.redact` | More names of fields to hide: see [Discovery and redaction](Discovery-and-redaction). |

The controller reads the file again each 2 seconds. If the file has an error, the controller keeps the last correct one
and writes `workloads file refused` with the place of the error. At start, an error stops the controller. To see its
messages:

```bash
docker compose logs mimic-controller
```

The containers do not run as your user. If the controller writes `unreadable`, do `chmod -R go+rX mimic`.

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

mimic refuses the calls of the service when it cannot process them. It does not send them to the real services.

| Event | Result | What to do |
|---|---|---|
| The sidecar stops or restarts. | The calls from and to the service are refused until the sidecar runs again. HTTP mocks then work at once. HTTPS mocks wait for the controller, at most about one minute. | Nothing. After `docker stop`, do `docker compose up -d`. |
| The controller stops. | The sidecar keeps its mode and its recording. | Start it again. |
| The holder restarts. | The service has no network, and its ports are refused. The project does not repair itself. | `docker compose restart` |
| The daemon or the laptop restarts. | Some containers can stay stopped, or have no network. | `docker compose restart` |
| The holder cannot install its rules. | The service does not start. | Read the log of the holder, or start the project without mimic. |

The recovery is always this command, with the same `COMPOSE_FILE`:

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
