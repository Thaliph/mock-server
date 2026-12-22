# Virtual machines

A workload on a virtual machine (VM), outside Kubernetes, can use mimic. You see the APIs that the workload
exposes. You see the external services that it calls. You can mock these calls. The controller and Valkey stay in
the cluster.

The VM runs two systemd services:

- `mimic-redirect.service` runs `mimic-init` one time. It installs the `nft` table `inet mimic`.
- `mimic-sidecar.service` runs `mimic-sidecar` in the role `external`. It is the proxy of the workload.

A *workload* of a VM has a `MimicWorkload` in the cluster. An *instance* is one VM of that workload. The contract
is section 7.11 of
[the spec](https://github.com/Thaliph/mock-server/blob/main/docs/SPEC.md#711-external-workloads-on-a-virtual-machine-586).

**Not in this version:** mesh membership of a VM, load tests of a VM, containers on the VM, and automatic rotation
of the VM credential.

## Before you start

| Requirement | Why |
|---|---|
| A Linux VM with systemd and the `nft` command | `mimic-init` writes its rules with `nft`. The binaries are static, so the distribution does not matter. |
| An application that does not run as UID 0 | mimic captures the traffic of the UIDs that you list. UID 0 is refused. |
| A network path from the VM to the VM listener | The sidecar connects to the controller. The controller never connects to the VM. |
| The source address of the VM, as the cluster sees it | It must be in `vm.sourceRanges`. With NAT between the VM and the cluster, use the address after NAT. |

## 1. Open the VM listener

The VM listener is a second HTTPS listener of the controller. It is **off by default**.

> **Warning:** the VM listener accepts connections from outside the cluster. Put only the addresses of your VMs in
> `vm.sourceRanges`.

```bash
helm upgrade mimic oci://ghcr.io/thaliph/charts/mimic --version <version> -n mimic-system --reset-then-reuse-values \
  --set vm.enabled=true --set 'vm.sourceRanges={10.20.0.0/24}'
```

Use `--reset-then-reuse-values` (Helm 3.14 or later). It keeps your values, and it adds the defaults of the new
chart. `--reuse-values` does not add them, so the upgrade can fail.

| Value | Default | Meaning |
|---|---|---|
| `vm.enabled` | `false` | Adds the listener, the Service `mimic-vm-api` and a NetworkPolicy rule. |
| `vm.sourceRanges` | none, required | The CIDRs that can connect. |
| `vm.port` | `8445` | The port of the listener. |
| `vm.service.type` | `LoadBalancer` | `LoadBalancer` or `NodePort`. |
| `vm.service.annotations` | `{}` | Annotations of the Service, for example for an internal load balancer. |

A `NodePort` Service applies no source range. Thus `NodePort` needs `networkPolicy.enabled=true` and a network
plugin that applies NetworkPolicies.

The Service has `externalTrafficPolicy: Local`, so the controller sees the address of the VM. With `NodePort`,
use the address of a node that runs a ready controller pod.

## 2. Create the objects in the cluster

Each instance has its own Secret. The name of the Secret is the name of the instance. The Secret can be empty.

```yaml
apiVersion: v1
kind: ServiceAccount
metadata: {name: billing-vm, namespace: shop}
---
apiVersion: v1
kind: Secret
metadata: {name: billing-vm-1, namespace: shop}
---
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: billing, namespace: shop}
spec:
  deployment: billing
  mode: discovery
  vm:
    serviceAccountName: billing-vm
```

The service account needs no RBAC rule. A Deployment with the name `billing` is not necessary. If one exists, its
pods and the instances are one workload.

## 3. Make the VM credential

> **Warning:** the VM credential is a secret. A person who has it can push reports and get the certificates of
> this workload. Do not put it in a log, a ticket or an image.

```bash
(umask 077; kubectl -n shop create token billing-vm --audience mimic.platform.io \
  --bound-object-kind Secret --bound-object-name billing-vm-1 --duration 24h > token)
```

Use a short `--duration`. The VM listener refuses a token with no bound Secret, and a token that is bound to a pod.

## 4. Copy the CA of the controller

The sidecar verifies the certificate of the controller with the CA of the webhook. This is a certificate, not a
key.

```bash
kubectl get mutatingwebhookconfiguration mimic-injector \
  -o jsonpath='{.webhooks[0].clientConfig.caBundle}' | base64 -d > controller-ca.pem
```

> **Warning:** if the controller makes a new webhook CA, each VM that holds only the old CA cannot connect to the
> controller. Then do this step again, put the new CA on each VM and restart `mimic-sidecar.service`.

## 5. Install on the VM

Download the archive of your architecture from the release (`amd64` or `arm64`) and verify it:

```bash
TAG=v<version>
FILE=mimic-external-<version>-linux-amd64.tar.gz
gh release download "$TAG" -R Thaliph/mock-server -p "$FILE*"
cosign verify-blob --bundle "$FILE.sigstore.json" \
  --certificate-identity "https://github.com/Thaliph/mock-server/.github/workflows/release.yml@refs/tags/$TAG" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com "$FILE"
tar -xzf "$FILE"
```

Then, as root, in the directory of the archive:

```bash
useradd --system --no-create-home mimic
install -m 0755 mimic-sidecar mimic-init /usr/local/bin/
install -m 0644 mimic-redirect.service mimic-sidecar.service /etc/systemd/system/
install -d -m 0755 /etc/mimic
install -m 0644 mimic.env.example /etc/mimic/mimic.env
install -o mimic -m 0600 /path/to/token /etc/mimic/token
rm /path/to/token
```

Delete each other copy of the token, also the one on your computer.

Edit `/etc/mimic/mimic.env`. The file `mimic.env.example` describes each variable.

| Variable | Value |
|---|---|
| `MIMIC_ROLE` | `external` |
| `MIMIC_WORKLOAD`, `MIMIC_POD_NAMESPACE` | The `spec.deployment` of the `MimicWorkload`, and its namespace. |
| `MIMIC_CONTROLLER_URL` | `https://<address of the Service mimic-vm-api>:<port>` |
| `MIMIC_CONTROLLER_SERVER_NAME` | `mimic-controller.mimic-system.svc` (the name in the certificate of the controller) |
| `MIMIC_CONTROLLER_CA` | The content of `controller-ca.pem`, in quotes. |
| `MIMIC_PROXY_UID` | The UID of the user `mimic` (`id -u mimic`). |
| `MIMIC_APP_UIDS` | The UIDs of the application, comma-separated. |
| `MIMIC_INBOUND_PORTS` | The inbound ports of the application, comma-separated. |
| `MIMIC_ADMIN_ADDR` | `127.0.0.1:15100`. The admin port shows the recorded data. Keep it on the loopback address. |

Do not start the services now. Step 6 starts them.

## 6. Let the application trust mimic, then start the capture

The sidecar writes the trust bundle to `/var/lib/mimic/trust/host/`. The drop-in file `mimic-app.conf` sets the
variables that point the application to it. It also makes the unit of the application start the two services:

- The application starts after the rules and the sidecar.
- The application does not start if the rules are not installed. It does start if the sidecar fails.
- A stop or a restart of `mimic-redirect.service` or of `nftables.service` also stops or restarts the
  application.

Install the drop-in **before** the capture starts. An application that does not trust mimic rejects the
certificate of the sidecar. The sidecar then does not intercept this destination until the sidecar restarts.

> **Warning:** from these commands, new connections of the listed UIDs and ports go to the sidecar. If the sidecar
> does not run, these connections are refused. The commands restart the application.

```bash
install -D -m 0644 mimic-app.conf /etc/systemd/system/billing.service.d/mimic-app.conf
systemctl daemon-reload
systemctl enable mimic-redirect.service mimic-sidecar.service
systemctl restart billing.service
```

Do not add `--now` to `systemctl enable`: the restart of the application starts the services in the correct order.
Install the drop-in for each unit that runs with a UID of `MIMIC_APP_UIDS`.

The rules capture only the listed UIDs (outbound) and ports (inbound). Other traffic of the VM, SSH for example,
does not change. Link-local addresses (`169.254.0.0/16` and `fe80::/10`) stay direct, so mimic never records a
metadata service at such an address. Some metadata endpoints are not link-local. Check the addresses of your cloud
provider.

An application reads its trust bundle when it starts. If the sidecar cannot get its root certificate in 10 s at
its first start, it does not intercept TLS. In `discovery`, these calls stay live and are not recorded. In `mock`,
the sidecar closes them. The sidecar writes `root not available`. When it writes `root saved, restart to
intercept`, restart `mimic-sidecar.service` and then the application.

## 7. Check the workload

```bash
kubectl -n shop get mimicworkload billing -o yaml
```

- `status.discovery.pods` counts the pods and the instances that pushed a report.
- `status.mode.instances` counts the instances whose last answer had the effective mode.
- The condition `ModeApplied` is `False` with `NoInstancePulls` if no instance pulled the mode. It is `False` with
  `InstancesNotFollowing` if an instance pulled another mode.

[Reading the API](Reading-the-API) shows how to read the recorded endpoints. To mock the calls, set
`spec.mode: mock`, as [Mock mode](Mock-mode) shows.

## Operate

**Replace the credential** before it expires. Make a new token (step 3) and install it on `/etc/mimic/token` with
the `install` command of step 5. The sidecar reads the file for each request, so a restart is not necessary.

**Revoke an instance.** Delete its Secret. The controller then refuses the token, after at most about one minute.
A certificate that the VM already holds stays valid for at most 1 hour. To revoke all instances of a workload,
remove `spec.vm` from the `MimicWorkload`.

**If the controller cannot be reached,** the sidecar keeps its mode and its mock data, also after a restart. After
about 30 minutes it does not intercept TLS, until it gets a new certificate. In `discovery`, TLS calls then stay
live and are not recorded. In `mock`, the sidecar closes them.

**The firewall of the VM.** `nftables.service` deletes all `nft` rules when it starts. Thus the units of mimic
follow it: a stop of `nftables.service` also stops the application, and a restart also restarts it. On a VM in
`mock`, use `systemctl restart nftables`, not `reload`. During a reload, the application can make real calls for
less than 1 s.

> **Warning:** if a person or a tool flushes the `nft` rules, the application makes real calls, also in `mock`. The same occurs
> if `nftables.service` starts for the first time while the application runs, or if `mimic-init` fails after a
> reload. To recover, run `systemctl restart mimic-redirect.service`. This also restarts the application.

**Upgrade.** Replace the two binaries and restart `mimic-sidecar.service`. New connections are refused during the
restart. The rules and the state stay.

**Stop the capture.**

> **Warning:** if you only stop `mimic-sidecar.service`, the rules stay. The listed connections are then refused.

To run the application without mimic, do all these steps. Remove the drop-in of each unit first. With the
drop-in, the next start of the application starts the capture again, and a stop of `mimic-redirect.service` also
stops the application.

```bash
rm /etc/systemd/system/billing.service.d/mimic-app.conf
systemctl daemon-reload
systemctl disable --now mimic-sidecar.service mimic-redirect.service
MIMIC_REDIRECT_TARGET=host MIMIC_REDIRECT_ACTION=remove /usr/local/bin/mimic-init
systemctl restart billing.service
```

## Troubleshooting

Read the logs with `journalctl -u mimic-sidecar -u mimic-redirect`. The controller writes one line for each
request of the VM listener, with `listener: vm`, and counts it in `mimic_vm_api_requests_total`.

| Symptom | Cause |
|---|---|
| `report push failed` with `status` 401 | The token expired, its Secret was deleted, or its audience is not `mimic.platform.io`. |
| `report push failed` with `status` 403 | No `MimicWorkload` of this namespace has this `spec.deployment` and this `spec.vm.serviceAccountName`. Or the token is not bound to a Secret. |
| A certificate error | `MIMIC_CONTROLLER_CA` or `MIMIC_CONTROLLER_SERVER_NAME` is not correct. |
| Connection timeouts to the controller | The source address is not in `vm.sourceRanges`, or the node of the `NodePort` runs no ready controller pod. |
| All connections of the application are refused | The sidecar does not run. Read its log, or stop the capture. |
| The application stopped, or it does not start | `nftables.service` or `mimic-redirect.service` was stopped: start it, then start the application. Or `mimic-redirect.service` failed, so the rules are not installed: read its log. To start the application without mimic, stop the capture. |
| TLS connections with `interception: no_ca` | The sidecar has no root certificate (step 6), or no current certificate from the controller. In `discovery` they pass through. In `mock` the sidecar closes them. |
| TLS connections with `interception: client_rejected` | The application does not use the trust bundle. Correct it, then restart `mimic-sidecar.service`: the sidecar remembers the destination until it restarts. |

The accepted limits of this mode are in
[section 11.1 of the spec](https://github.com/Thaliph/mock-server/blob/main/docs/SPEC.md#111-accepted-limits).
