# mimic

mimic lets you test one service alone. It adds a proxy, the *sidecar*, next to the service. You do not change the
code of the service. mimic does three things:

1. **It records** the HTTP and gRPC APIs that the service exposes, and the calls that the service makes. You read them
   as OpenAPI documents, as JSON or in a web page.
2. **It mocks.** In the mode `mock`, the sidecar answers the outbound calls from the recording. The real dependency,
   for example a payment provider, gets no HTTP call.
3. **It load-tests** the mocked service alone (on Kubernetes only).

## Install

| Your service runs on | Page | What you do |
|---|---|---|
| Kubernetes 1.33 or later | [Install](docs/wiki/Install.md) | One `helm install`, then one label on the namespace of your service. |
| Docker Compose, on a laptop | [Docker Compose](docs/wiki/Docker-Compose.md) | Add a second compose file beside yours. No cluster is necessary. |
| A Linux virtual machine | [Virtual machines](docs/wiki/VM.md) | Install the systemd units of mimic on the machine. The controller runs in a Kubernetes cluster. |

> **Warning:** mimic changes the network rules of the pod, the container or the machine of your service. It also reads
> the traffic of the service, outbound HTTPS included. Try it on a test environment first. Read the warning of the page
> before you install: it tells what mimic changes, what it records and how to remove it.

On Kubernetes, with Helm 3.8 or later:

```bash
helm install mimic oci://ghcr.io/thaliph/charts/mimic --version 1.0.0-beta.1.rc.1 -n mimic-system --create-namespace
kubectl -n mimic-system rollout status deploy/mimic-controller --timeout=5m
```

At this point mimic captures nothing. The [Quick start](docs/wiki/Quick-start.md) adds two demo services and shows
their APIs.

## Limits

- **mimic is in beta.** Do not use it for a critical production service. The custom resources (`v1alpha1`) can change
  between two versions.
- **No mTLS.** mimic does not encrypt the traffic between your services.
- **Databases and other non-HTTP protocols are not mocked.** By default, a cleartext connection reaches the real
  server, also in `mock`: see [Databases](docs/wiki/Mock-mode.md#databases-and-other-tcp-protocols).
- **mimic writes no OpenTelemetry spans.** The traces of your application cross mimic without a change:
  see [Traces of your application](docs/wiki/Monitoring.md#traces-of-your-application).
- Inbound HTTPS is not decrypted, so it is not recorded.
- mimic does not work in a pod that has the sidecar of another service mesh.

The other limits are in [Security](docs/wiki/Security.md#accepted-limits).

## Start here if you are an AI agent

Read these pages in this order. Each one has the exact commands.

1. The page of your platform in the table above. Read its warning first. If the cluster or the machine is not for
   tests only, ask your user before you install mimic.
2. [Mock mode](docs/wiki/Mock-mode.md): change the mode, and wait until the service follows it.
3. [Read the telemetry](docs/wiki/Monitoring.md#read-the-telemetry): logs, metrics, health and the discovered APIs.
4. If something fails: [Troubleshooting](docs/wiki/Troubleshooting.md), then
   [how to report a problem](docs/agents/feedback.md).

The reference is [Configuration](docs/wiki/Configuration.md) and [`docs/SPEC.md`](docs/SPEC.md). To change mimic
itself, read [`AGENTS.md`](AGENTS.md).

## Documentation

The [wiki](docs/wiki/Home.md) has all the pages, for developers and for ops. The directory `docs/wiki/` at a release
tag describes that release. The goal and the scope are in [`docs/PRODUCT.md`](docs/PRODUCT.md), and the changes are in
the [CHANGELOG](CHANGELOG.md). The previous implementation is under the tag `legacy-v0.37`.

## Develop

```bash
cargo test --workspace     # unit and integration tests
scripts/e2e.sh             # build the image and test the chart on a local kind cluster
```

Components: `mimic-core` (pure logic), `mimic-runtime` (configuration, logs, metrics, health,
shutdown), `mimic-sidecar`, `mimic-controller`. Configuration is environment variables only
(`MIMIC_*`, see spec §10).

## License

Apache-2.0
