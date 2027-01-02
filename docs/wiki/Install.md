# Install

Step 1 of [Get started](Home#get-started): everyone starts here, developers and ops. Developers need
only [Try it on kind](#try-it-on-kind) and [Install](#install); the sections marked *ops* are for whoever
runs mimic on a shared cluster. Covers the chart of release 1.0.0-beta.1.rc.1. Values are listed in
[Configuration](Configuration).

> **Warning: read this before you install.**
>
> **What mimic changes on the cluster**
>
> - The chart adds objects for the whole cluster: the mimic CRDs, a ClusterRole, the mutating webhook `mimic-injector`
>   and two admission policies. The nodes do not change.
> - The controller can read the Deployments, the Services and the pods of each namespace. [Security](Security#rbac) lists its
>   permissions, and tells how to remove these.
> - mimic changes a pod only if you select it with a label ([Namespaces](#namespaces)), and only when Kubernetes
>   creates the pod. The namespace must permit the Pod Security level `privileged`.
> - A selected pod gets the init container `mimic-init`. It runs as root with the capabilities `NET_ADMIN` and
>   `NET_RAW`, writes `iptables` rules in the network of the pod only, and stops.
> - Then all the TCP traffic of the pod goes through the sidecar. UDP to port 443 (HTTP/3) is refused.
> - The probes of the application go through the sidecar, on the port 15100.
> - **In the modes `discovery` and `mock`, the sidecar decrypts the outbound HTTPS calls of the pod.** It uses a CA that
>   mimic makes for this Deployment. Environment variables make the containers of the pod trust that CA. No trust store
>   of a node changes. In the mode `none`, it decrypts nothing.
> - To keep a destination encrypted, put its host name in `spec.tls.exclude` before the pod starts. In `mock`, the
>   sidecar closes the connections to that destination: see [TLS interception](TLS-interception).
> - The [mesh](Mesh) is on by default, in each mode: the sidecar balances the HTTP calls to the Services of the same
>   namespace, and tries some failed calls again. To set it to off, add `--set mesh.enabled=false`.
>
> **What mimic records**
>
> - In the mode `none` (the default): no API and no body. The access logs have the method, the host and the path.
> - In the mode `discovery`: paths, headers, schemas and some full requests and responses. They stay in Valkey for
>   30 days.
> - The sidecar replaces the credentials that it recognises before the data leaves the pod. It can miss personal data
>   and a secret with an unusual name: see [Discovery and redaction](Discovery-and-redaction).
>
> **What happens when mimic is down**
>
> - **The controller:** the running pods keep their mode and their mock data. A new pod starts **without** a sidecar.
>   Its calls are real, also if its Deployment is in `mock`.
> - **The sidecar:** the connections of its pod are refused until it runs again.
> - **Valkey:** nothing new is stored. A new pod in `mock` answers each HTTP call with `599`.
>
> **To remove mimic:** [Uninstall](#uninstall). To stop the injection at once:
> [Emergency: stop injection](Operations#emergency-stop-injection).

## Requirements

| Requirement | Why |
|---|---|
| Kubernetes **1.33 or later** | Native sidecars. The chart refuses older clusters (`kubeVersion`). |
| Helm **3.8 or later** | The chart is an OCI artifact. An upgrade with `--reset-then-reuse-values` needs 3.14. |
| A CNI that **enforces NetworkPolicy** | The chart isolates Valkey (ingress from the controller only) and restricts the controller's ports. Without enforcement the policies are inert. |
| A default StorageClass (or `valkey.persistence.storageClass`) | Valkey keeps its AOF on a PVC. Or set `valkey.persistence.enabled=false` and accept losing the store on pod restart. |
| `iptables-nft` on the nodes (kernel with `nf_tables`) | `mimic-init` uses the nft backend. |
| Application namespaces at Pod Security level **`privileged`** | `mimic-init` needs `NET_ADMIN` and `NET_RAW`; `baseline` and `restricted` namespaces reject injected pods (a `FailedCreate` event on the ReplicaSet). |
| Applications that exit on `SIGTERM` | The sidecar sends its last report after the application stops ([Shutdown](Operations#shutdown)). |

The release namespace itself runs at `restricted`: every pod the chart creates satisfies it.

## Gateway API (optional)

The [mesh](Mesh) reads Gateway API `HTTPRoute`s (routes of a Service, GAMMA) and `ReferenceGrant`s (consent to a
cross-namespace destination or backend). Both are optional. Install the **standard channel**: tested with
**v1.7.0**, version 1.2 or later is required (`timeouts` is Standard from 1.2, `retry` from 1.7). Mimic never
installs them; a cluster that already has them keeps its own.

```bash
kubectl apply --server-side -f https://github.com/kubernetes-sigs/gateway-api/releases/download/v1.7.0/standard-install.yaml
```

Without the CRDs the controller logs one warning, `gateway api crds missing`, and sets
`mimic_mesh_gateway_api_present` to 0. The mesh still works: Services, endpoints and `MimicConfig` are served as
before, but there are no routes and no cross-namespace consent, so a `MimicConfig` destination in another
namespace is `ResolvedRefs: False` (`RefNotPermitted`). Installing or removing the CRDs needs no restart: the
controller looks again every 30 s (`gateway api crds found`). Older or experimental-channel CRDs are not
supported (see [Mesh](Mesh#routes)).

The [gateway](Gateway) (`gateway.enabled`) needs these CRDs at install: without them the chart fails.

## Try it on kind

To try mimic on a laptop you need [kind](https://kind.sigs.k8s.io/) and Docker. The defaults are enough for
discovery, mock mode and load tests; one command creates the cluster:

```bash
kind create cluster --name mimic
```

Use a kind recent enough that its default node image is Kubernetes 1.33 or later (`kubectl version` shows it).
It has a default StorageClass (`standard`) for Valkey, and the `iptables-nft` requirement was met on kind
0.33 (node 1.37), where the whole of this wiki's Quick start and Load test pages ran as written. kind's
default CNI (kindnet) enforces NetworkPolicy on current versions of kind, so the policies that isolate Valkey,
restrict the controller's ports and confine the load generators are active (the project's own end-to-end
tests on a default kind cluster check that a pod outside the controller cannot reach Valkey). If your kind is
old, or you replaced its CNI, check that yours does. Then follow [Install](#install) below and the
[Quick start](Quick-start). To remove everything: `kind delete cluster --name mimic`.

## Install

Install a released version from the OCI registry. A pre-release chart is only installed with an
explicit `--version`:

```bash
helm install mimic oci://ghcr.io/thaliph/charts/mimic --version 1.0.0-beta.1.rc.1 -n mimic-system --create-namespace \
  --set loadTest.enabled=true
kubectl -n mimic-system rollout status deploy/mimic-controller --timeout=5m
```

`--set loadTest.enabled=true` is there for the [Load test](Load-test) page of Get started; load tests are off by
default ([Enable load tests](#enable-load-tests)), so leave the flag out if you will not run any.

`rollout status` returns when the controller is ready (the first start also waits for Valkey and pulls the
images). To check it from outside, forward the **admin port**, 8081 (`/readyz`, `/healthz`, `/metrics`), which is
on the `mimic-controller` Service, and wait for the forward before the request:

```bash
kubectl -n mimic-system port-forward svc/mimic-controller 8081:8081 >/dev/null &
PF=$!
for i in $(seq 30); do curl -fs localhost:8081/readyz && break; sleep 1; done   # prints: ready
kill $PF
```

The controller has a second port, **8080**: the read API and the UI, served on the loopback of the pod only. It is
not on the Service, so it is reached through `deploy/mimic-controller` ([Reading the API](Reading-the-API#reaching-it)).

The chart pins both images by digest (`image.digest`, `inject.initImage.digest`), so installing by
version runs the released digests. To work from a checkout instead, replace the OCI reference with
`deploy/helm/mimic` in the commands below; the images then come from `ghcr.io/thaliph/mimic` and
`ghcr.io/thaliph/mimic-init` at the chart appVersion tag, or from your own build (see
[Developing](Developing#end-to-end-on-kind) and `scripts/e2e.sh`).

### Enable load tests

Load tests are **off by default** (they add RBAC, a CRD and admission policies). To use the
[Load test](Load-test) page, add `--set loadTest.enabled=true` to the install, or switch it on later:

```bash
helm upgrade mimic oci://ghcr.io/thaliph/charts/mimic --version 1.0.0-beta.1.rc.1 -n mimic-system \
  --reset-then-reuse-values --set loadTest.enabled=true
```

Do it before you deploy the apps you want to test: pods injected before the switch must be restarted. The
option needs the images pinned by digest, which a released chart has.

### Verify the release

Images and chart are signed with cosign (keyless, GitHub OIDC); the signature names the release workflow
and the tag. Verifying is recommended for anything shared and optional for a local try-out; if you skip it,
go on to the next section. To verify, install [cosign](https://docs.sigstore.dev/cosign/system_config/installation/)
(for example `brew install cosign`, or download the binary of its releases page), then, before installing:

```bash
ID=https://github.com/Thaliph/mock-server/.github/workflows/release.yml@refs/tags/v1.0.0-beta.1.rc.1
ISSUER=https://token.actions.githubusercontent.com
for ref in ghcr.io/thaliph/mimic:1.0.0-beta.1.rc.1 ghcr.io/thaliph/mimic-init:1.0.0-beta.1.rc.1 ghcr.io/thaliph/charts/mimic:1.0.0-beta.1.rc.1; do
  cosign verify "$ref" --certificate-identity "$ID" --certificate-oidc-issuer "$ISSUER"
done
```

To pin what you verified (optional), resolve each tag to its digest (`docker buildx imagetools inspect <ref>` or
`crane digest <ref>`) and verify `<repo>@<digest>`; the release notes list the digests. Images are
tagged with the version only (no `latest`). Signing and verifying use the public Sigstore service.

All names in this wiki (`mimic-controller`, `mimic-valkey-0`, `data-mimic-valkey-0`, the Secret
`mimic-valkey`, ...) assume the release is called `mimic`; replace `mimic` with your release name
otherwise.

*Ops.* To enforce Pod Security on the release namespace as the chart's tests do:

```bash
kubectl label namespace mimic-system \
  pod-security.kubernetes.io/enforce=restricted pod-security.kubernetes.io/warn=restricted
```

Common overrides (all values: [Configuration](Configuration#helm-values)):

```bash
helm install mimic oci://ghcr.io/thaliph/charts/mimic --version 1.0.0-beta.1.rc.1 -n mimic-system --create-namespace \
  --set valkey.persistence.size=8Gi \
  --set valkey.resources.limits.memory=2Gi \
  --set metrics.serviceMonitor.enabled=true
```

What the release creates in its namespace: the controller Deployment (2 replicas), Service
(ports 8081 admin, 8443 webhook, 8444 sidecar API), PodDisruptionBudget (`maxUnavailable: 1`),
Valkey StatefulSet and Service, the NetworkPolicies, the Secrets `<release>-valkey` (random
password), `<release>-webhook-tls`, `<release>-tls-ca` and `<release>-mesh-ca` (filled by the controller), RBAC, and,
cluster-wide, the CRDs, the `MutatingWebhookConfiguration` `<release>-injector` and a
`ValidatingAdmissionPolicy` that lets the controller change nothing in that configuration except its
`caBundle`.

### Use your own Valkey password

*Ops.* The chart generates a random password by default; to bring your own:

```bash
kubectl -n mimic-system create secret generic my-valkey --from-literal=password="$(openssl rand -base64 30)"
helm install mimic oci://ghcr.io/thaliph/charts/mimic --version 1.0.0-beta.1.rc.1 -n mimic-system --create-namespace \
  --set valkey.existingSecret=my-valkey
```

### Production install

*Ops.* Use the production values from the same chart version as the release.
For an existing single Valkey instance, first read
[Upgrade from single Valkey to Valkey HA](Operations#upgrade-from-single-valkey-to-valkey-ha).
The overlay enables HA. Kubernetes cannot change the service name of an existing StatefulSet in place.

Before a new install, get the overlay and replace each placeholder in the table below.

```bash
helm pull oci://ghcr.io/thaliph/charts/mimic --version 1.0.0-beta.1.rc.1 --untar
```

Ask the cluster operator for the source ranges of all API servers as the controller sees them.
Check these ranges against the network flow logs or the network configuration of the provider.
In `mimic/values-production.yaml`, replace `192.0.2.0/24` in `networkPolicy.webhookFrom` with only these ranges.
Do not open port 8443 to all sources. Stop if you cannot verify the ranges.

Before the install, create the PriorityClass that the overlay names (the chart does not create it):

```bash
kubectl apply -f - <<'YAML'
apiVersion: scheduling.k8s.io/v1
kind: PriorityClass
metadata: {name: mimic-critical}
value: 1000000
globalDefault: false
YAML
```

What the overlay sets, and why:

| Value | Overlay | Why |
|---|---|---|
| `image.digest`, `inject.initImage.digest` | the digests of the release the overlay was written for | Images by digest, so a tag cannot move. A digest set in the overlay wins over the chart's own pins: when you move to a newer release, set both to that release's index digests (`docker buildx imagetools inspect ghcr.io/thaliph/mimic:<version>`). |
| `controller.replicas` | `3` | The webhook fails open: with no controller replica, new pods start without a sidecar. Three pods survive a zone or node loss with one drained. |
| `controller.topologySpreadConstraints` | zone and hostname, `maxSkew: 1`, `ScheduleAnyway` | Spreads the controllers across zones and nodes. `ScheduleAnyway` keeps a cluster with fewer zones or nodes than replicas schedulable. The selector is `app.kubernetes.io/name: mimic-controller`. |
| `controller.priorityClassName`, `valkey.priorityClassName` | `mimic-critical` | Keeps the controller and Valkey ahead of application pods under node pressure. A pod stays Pending until the class exists. |
| `controller.resources`, `valkey.resources`, `valkey.metrics.resources`, `inject.sidecarResources` | requests and limits, CPU limits as ceilings | Every container has requests and a memory limit (the chart's `valkey-acl` init container included). Valkey's memory request equals its `maxmemory` (75 % of the limit). |
| `valkey.persistence.size` | `8Gi` | AOF rewrites need about twice the data. Immutable after install (see the [upgrade note](#known-issue-upgrading-a-chart-installed-from-an-earlier-main-build-293)): keep the size of an existing release. |
| `valkey.persistence.storageClass` | PLACEHOLDER, empty | Empty uses the cluster default. Set it to a StorageClass whose reclaim policy keeps the data when a claim is deleted. |
| `networkPolicy.webhookFrom` | PLACEHOLDER, one `ipBlock` | The example range can block webhook calls from the API server. The API server can then admit pods without a sidecar. Use `networkPolicy.sidecarApiFrom` to limit the separate sidecar API, which accepts all sources by default. |
| `valkey.metrics.enabled` | `true` | The Valkey exporter (`redis_up`, memory, clients), read as `mimic-exporter`. Enabling it on an existing release restarts Valkey once. |
| `metrics.serviceMonitor.enabled`, `metrics.podMonitor.enabled` | `true` (default chart value: `auto`) | The controller, the sidecars, the load generators and Valkey are scraped by your Prometheus Operator. The overlay forces `true`, so the CRDs `ServiceMonitor` and `PodMonitor` must exist (or set both to `false` / `auto`). |
| `monitoring.prometheus.enabled`, `monitoring.grafana.enabled`, `monitoring.dashboards.enabled` | `false` (default chart value: `true` for Prometheus and Grafana) | The bundled Prometheus and Grafana are enabled by default for demo and dev clusters. A production cluster disables both and uses its own stack. |
| `loadTest.enabled` | `false` | Load tests add the CRD and admission policies. Switch them on as in [Enable load tests](#enable-load-tests). |
| `controller.logLevel`, `inject.sidecarLogLevel` | `info` | JSON logs on stdout at `info`. |

The overlay does not add privileges. `mimic-init` still needs `NET_ADMIN` and `NET_RAW` in injected pods (see the
requirements above); the release namespace stays at Pod Security `restricted`.

The load generator `mimic-load` has no chart value for its requests and limits: they come from the default of the
controller (`MIMIC_LOAD_RESOURCES`).

Install the chart with the edited values.

```bash
helm install mimic oci://ghcr.io/thaliph/charts/mimic --version 1.0.0-beta.1.rc.1 -n mimic-system --create-namespace \
  -f mimic/values-production.yaml
```

#### Check injection before each campaign

**A successful install does not prove that pods have a proxy.** Check which of these cases applies.

- If the webhook injects a selected pod and admission succeeds, the pod has an injection annotation and a native sidecar.
- Pod Security can independently reject the pod after injection. At `baseline` or `restricted`, the capabilities
  `NET_ADMIN` and `NET_RAW` of `mimic-init` cause a `FailedCreate` event on the ReplicaSet.
- All three webhooks use `failurePolicy: Ignore` and `timeoutSeconds: 2`. If a call fails or takes more than two seconds,
  the API server can admit the pod without a proxy. Its calls can reach real services even in `mock`.

Before each campaign, compare the current source ranges of all API servers with `networkPolicy.webhookFrom`.
Use the provider configuration or flow logs. Check the live rule for TCP port 8443 in the selected cluster.

```bash
kubectl -n mimic-system get networkpolicy mimic-controller -o yaml
```

**Stop promotion** if you cannot verify the ranges or if the rule differs from the approved ranges.
Stop if any command fails, the annotation is empty or the native sidecar is missing.
Use an empty, dedicated sandbox namespace named `mimic-canary` that permits the two capabilities.
Check your cluster context first. Never relax the policy of a shared namespace.
This test uses Bash, `jq` and a new Deployment with one idle container. Only its pod requests injection.

```bash
(
  set -euo pipefail
  kubectl -n mimic-canary create -f - <<'YAML'
apiVersion: apps/v1
kind: Deployment
metadata:
  name: injection-check
spec:
  replicas: 1
  selector:
    matchLabels: {app: injection-check}
  template:
    metadata:
      labels:
        app: injection-check
        mimic.platform.io/inject: enabled
    spec:
      automountServiceAccountToken: false
      containers:
        - name: idle
          image: busybox:musl@sha256:80e38f9a1b39188b8bdb28879178edb322a4402b081a9aedda1924609decd6f6
          command: ["sleep", "3600"]
          securityContext:
            runAsNonRoot: true
            runAsUser: 65532
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities: {drop: ["ALL"]}
YAML
  kubectl -n mimic-canary rollout status deployment/injection-check --timeout=120s
  kubectl -n mimic-canary get pods -l app=injection-check -o json | jq -e '
    (.items | length) == 1 and
    (.items[0] |
      (.metadata.deletionTimestamp == null) and
      ((.metadata.annotations["mimic.platform.io/injected"] // "") | length > 0) and
      any(.spec.initContainers[]?; .name == "mimic-sidecar" and .restartPolicy == "Always"))'
)
```

Expect `true`. This checks injection for one pod. Test CNI enforcement and coverage of the target pods separately.
After the check, remove only the test Deployment you created.

```bash
kubectl -n mimic-canary delete deployment/injection-check
```

If the check fails, see [Pods without a sidecar](Operations#pods-without-a-sidecar).
Check the source ranges again and [restore injection](Operations#restore-injection).
Keep the replica count from your overlay when you follow the recovery procedure.
Repeat the check with a new canary. The webhook runs only when Kubernetes creates a pod.
After the check succeeds, replace the affected pods with a rollout restart and verify each replacement before promotion.

### Autoscaling (optional)

*Ops.* A Deployment with an [admission contract](Mesh#admission-contract) can be scaled on its utilisation with
[KEDA](https://keda.sh/). Mimic does not install KEDA and its chart renders no KEDA object: it ships reviewed example
files in `deploy/autoscaling/` of its repository. The steps, in
[Autoscaling on the admission contract](Monitoring#autoscaling-on-the-admission-contract):

1. Install KEDA 2.21.2 from its archive, after checking its SHA-256, with `deploy/autoscaling/keda-values.yaml`. KEDA
   2.21 needs Kubernetes **1.34 or later**.
2. Let the KEDA operator query Prometheus: with the bundled one, `monitoring.prometheus.queryFrom` admits it; with an
   external one, `scaledobject-external.yaml` reads its token and CA from a Secret in KEDA's namespace.
3. Apply a `ScaledObject` per Deployment, from `deploy/autoscaling/scaledobject.yaml`.

## Namespaces

- **Release namespace** (`mimic-system` above): controller and Valkey. Never injected.
- **Application namespaces**: opt in with a label, at the namespace or the pod:

```bash
# every Deployment of the namespace
kubectl label namespace demo mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
# only Deployments named by a MimicWorkload
kubectl label namespace demo mimic.platform.io/inject=selected pod-security.kubernetes.io/enforce=privileged
```

A pod label `mimic.platform.io/inject: disabled` always opts a pod out. The full table is in
[Concepts](Concepts#injection-which-pods). Existing pods are injected on their next creation:
`kubectl -n demo rollout restart deploy/<name>`.

## Upgrade

*Ops.*

```bash
helm upgrade mimic oci://ghcr.io/thaliph/charts/mimic --version <new-version> -n mimic-system
```

> **Warning: the first upgrade to a version with the policy `mimic-mesh-marks` can stop new pods.** With `mesh.enabled`
> (the default), the webhook writes the annotation `mimic.platform.io/mesh-application` on each new injected pod, and this
> policy protects it. Do these two checks before the upgrade:
>
> 1. **Do you use another scheduler than the one of Kubernetes?** Some schedulers copy the annotations of a pod to its
>    binding, for example Volcano. The policy refuses this binding, and the injected pods stay `Pending`. Add the user of
>    this scheduler to [`mesh.trustedSchedulers`](Configuration#helm-values) in the same upgrade. The user is
>    `system:serviceaccount:<namespace>:<service account>`. This command shows the schedulers of your pods:
>
>    ```bash
>    kubectl get pods -A -o jsonpath='{range .items[*]}{.spec.schedulerName}{"\n"}{end}' | sort | uniq -c
>    ```
>
> 2. **Do your pod templates have a key that starts with `mimic.platform.io/mesh-`?** Look for the annotation
>    `mimic.platform.io/mesh-application` and the label `mimic.platform.io/mesh-tls`. A template that is a copy of a running
>    pod can have them. Remove them. If the webhook does not see a new pod with these keys, the policy refuses it. An
>    example is a pod that Kubernetes creates while the controller is down. Look also in your Rollouts and your files:
>
>    ```bash
>    kubectl get deployments,statefulsets,daemonsets,replicasets,jobs,cronjobs -A -o yaml | grep -n 'mimic.platform.io/mesh-'
>    ```

> **Warning: do not use these options of Helm.** Before each upgrade, make a
> [backup](Operations#back-up-the-authorities) of the Secrets of the controller.
>
> - **`helm upgrade --force` and `helm rollback --force`** (`--force-replace` in Helm 4). They replace the Secrets of
>   the controller with empty ones. The controller then creates new keys without an error. Running sidecars pass TLS
>   through until you restart their pods.
> - **`helm upgrade --cleanup-on-fail`.** If the first upgrade to a version with the Secret `mimic-mesh-ca` fails, Helm
>   can delete this new Secret. The controller then writes `mesh authority not ready` with the `reason` `missing`, until
>   you [restore the authority](Operations#restore-the-authority-of-the-mesh).

The upgrade restarts no pod of yours. A running pod gets the annotation `mimic.platform.io/mesh-application` when Kubernetes
creates it again. [Security](Security#the-marks-of-the-pods) tells what the policy refuses.

**The ClusterRole of the controller gets a new rule: `list` and `watch` on the pods of the cluster** (with `mesh.enabled`). The
controller asks for their metadata only, but RBAC cannot limit it: see [Security](Security#mesh). If you manage the RBAC
without the chart, add the rule before you update the controller. Without it, the controller works as before, and
writes `mesh watch error` each 10 s.

There is no upgrade from the legacy `v0.1.0`: uninstall it and install fresh. Roll back only out of mock: switch
every `MimicWorkload` back to `discovery` before a `helm rollback`, or recreated pods forward for real.
Running pods keep the sidecar version they were created with; `rollout restart` them to pick up a new
one. The Valkey password Secret is kept across upgrades. The CRDs are not removed or reset.

**Wait before you restart your apps.** After `helm upgrade --wait` returns, a controller pod of the
old version can still answer the webhook for some seconds, so a new pod can get the old sidecar.
Restart your apps when this command shows no pod in `Terminating`:

```bash
kubectl -n mimic-system get pods -l app.kubernetes.io/name=mimic-controller
```

**The upgrade that adds the `preStop` sleep** of the controller (from `0.2.0-alpha.3` or earlier) can
give pods without a sidecar: the old controller pods stop at once. After that upgrade, find these pods
([Pods without a sidecar](Operations#pods-without-a-sidecar)) and restart their deployments. A
`MimicWorkload` with such a pod has the condition `ModeApplied` `False`, reason `PodsWithoutSidecar`.

### Known issue: upgrading a chart installed from an earlier `main` build (#293)

(This affects only a chart installed from `main` or a checkout before the change, for example a cluster left
by an earlier `scripts/e2e.sh`; a released chart already has `4Gi`.)

The default `valkey.persistence.size` went from `1Gi` to `4Gi`. A StatefulSet's `volumeClaimTemplates`
is immutable, so `helm upgrade` of such an install fails with an error such as
`updates to statefulset spec for fields other than ... are forbidden`. Either:

- **keep the existing size** for that release:

  ```bash
  helm upgrade mimic deploy/helm/mimic -n mimic-system --set valkey.persistence.size=1Gi
  ```

  Risk: AOF rewrites need about twice the data, so a 1Gi volume can fill up. The old chart also used a
  low Valkey memory limit (256Mi); if you keep 1Gi, also keep `valkey.resources.limits.memory` low
  (`maxmemory` is 75 % of it) and watch the volume.

- or **start with the new size** by deleting the Valkey StatefulSet and its PVC before upgrading. The
  stored reports are lost; sidecars rebuild them from new traffic.

  Warning: while Valkey is gone, the pushes of the sidecars get `503` and the controller keeps its
  readiness. The webhook still injects pods. Do it in a quiet window anyway: a new pod in `mock`
  has no egress set until Valkey is back, so each HTTP request gets `599`.

  ```bash
  kubectl -n mimic-system delete statefulset mimic-valkey
  kubectl -n mimic-system delete pvc data-mimic-valkey-0
  helm upgrade mimic deploy/helm/mimic -n mimic-system
  ```

## Uninstall

*Ops* on a shared cluster. On kind, `kind delete cluster --name mimic` removes everything.

> **Warning: from step 1, the calls of a Deployment in `mock` can be real.** `helm uninstall` removes the webhook, so
> each new pod has no sidecar. Kubernetes can create one at any time, for example to scale up. Stop the load on your
> applications before step 1.

If you enabled the [gateway](Gateway), delete each `Gateway` of the class `mimic` first. Without this, its gateway pods
continue to run after the uninstall. `kubectl get gateway --all-namespaces` shows the class of each one:

```bash
kubectl -n <namespace> delete gateway <name>
```

**1. Remove the release.**

```bash
helm uninstall mimic -n mimic-system
```

**2. Remove the sidecars.** An injected pod keeps its mimic containers until Kubernetes creates it again. Do this for
each application namespace (here `demo`). The second command restarts all the Deployments of the namespace:

```bash
kubectl label namespace demo mimic.platform.io/inject-
kubectl -n demo rollout restart deployment
```

If you changed the Pod Security level of the namespace for mimic, set the old level again.

**3. Remove what Helm keeps.** This deletes the recordings and all the mimic objects of the cluster:

| Kept | How to remove |
|---|---|
| The CRDs, and with them each `MimicWorkload`, `MimicConfig` and `MimicLoadTest` (`helm.sh/resource-policy: keep`) | `kubectl delete crd --ignore-not-found mimicworkloads.mimic.platform.io mimicconfigs.mimic.platform.io mimicloadtests.mimic.platform.io` |
| The Secrets that the chart created: `mimic-valkey`, and `mimic-valkey-exporter` and `mimic-grafana-admin` if you enabled them | `kubectl -n mimic-system delete secret --ignore-not-found mimic-valkey mimic-valkey-exporter mimic-grafana-admin` |
| The Secret `mimic-mesh-ca`: the authority of the [mesh](Mesh), with its private key | `kubectl -n mimic-system delete secret --ignore-not-found mimic-mesh-ca` |
| The PVC of Valkey (three with `valkey.ha.enabled`) | `kubectl -n mimic-system delete pvc --ignore-not-found data-mimic-valkey-0 data-mimic-valkey-1 data-mimic-valkey-2` |
| The namespace `mimic-system` | `kubectl delete namespace mimic-system`, if it holds nothing else |

The TLS seed Secret `<release>-tls-ca` is deleted with the release. A later install with the same
release name and namespace adopts the kept CRDs, and a kept password Secret keeps the kept PVC
readable. Emptying or recreating the seed rotates every deployment's root CA: running sidecars then
pass TLS through until their pods are recreated.

**Why Helm keeps `mimic-mesh-ca`.** An uninstall by mistake must not replace the authority of the mesh. A later install
with the same release name and namespace uses this Secret again. If you do not install mimic again, delete it: it holds
a private key. If you delete the namespace, you also delete the Secret.

## Next

[Quick start](Quick-start), [Operations](Operations), [Security](Security).
