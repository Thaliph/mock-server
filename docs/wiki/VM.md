# Virtual machines

A workload on a virtual machine (VM), outside Kubernetes, can use mimic. You see the APIs that the workload
exposes. You see the external services that it calls. You can mock these calls. The controller and Valkey stay in
the cluster.

> **Warning: mimic changes the network rules of this machine.** Try it on a test machine first. Do not start on your
> own computer or on a production server.
>
> **What changes on the machine**
>
> - The `nft` table `inet mimic`. It sends the TCP connections of the UIDs and of the inbound ports that you list to
>   the sidecar. For these UIDs, UDP to port 443 (HTTP/3) is refused.
> - The user `mimic`, the programs `mimic-sidecar` and `mimic-init` in `/usr/local/bin`, and systemd units in
>   `/etc/systemd/system`. They start again at each boot.
> - A drop-in file for the unit of your application. It makes the application trust the CA of mimic, and it restarts
>   with mimic. The trust store of the system does not change.
> - The directories `/etc/mimic` (settings and credential) and `/var/lib/mimic` (mode, recordings and certificates).
>
> The other traffic does not change. **Do not list the port of SSH, or the UID of a person.**
>
> **What mimic records.** In `discovery` and `mock`, the sidecar decrypts the HTTPS calls of the application with the CA
> of mimic. In `discovery`, it records paths, headers, schemas and some full requests and responses. It replaces the
> credentials that it recognises, then sends the data to the controller. It can miss personal data and a secret with an
> unusual name.
>
> **What happens when mimic is down**
>
> - **The sidecar:** the listed connections wait until it runs again, or until the timeout of the application. They do
>   not go to the real services.
> - **The controller:** the sidecar keeps its mode and its mock data. After about 30 minutes, it does not decrypt HTTPS
>   ([Operate](#operate)).
>
> **If the application loses its network,** run `nft delete table inet mimic` as root. The connections are then direct
> and real at once, also in `mock`. The rules come back at the next boot, or when `mimic-redirect.service` restarts.
> To stop mimic permanently, do [Stop the capture](#stop-the-capture). To remove it, do [Remove mimic](#remove-mimic).

The VM runs two systemd services:

- `mimic-redirect.service` runs `mimic-init` one time. It installs the `nft` table `inet mimic`.
- `mimic-sidecar.service` runs `mimic-sidecar` in the role `external`. It is the proxy of the workload.

With `mimic-sidecar.socket` and `mimic-ports.service`, systemd holds the ports of the sidecar while it does not run.

A *workload* of a VM has a `MimicWorkload` in the cluster. An *instance* is one VM of that workload. The contract
is section 7.11 of
[the spec](https://github.com/Thaliph/mock-server/blob/main/docs/SPEC.md#711-external-workloads-on-a-virtual-machine-586).

**Not in this version:** mesh membership of a VM, load tests of a VM, containers on the VM, and automatic rotation
of the VM credential.

## Before you start

| Requirement | Why |
|---|---|
| A Linux VM with systemd and the `nft` command | `mimic-init` writes its rules with `nft`. The binaries are static, so the distribution does not matter. Tested: systemd 257 (Debian 13, a real boot), and the units on 252 and 249 in a container. |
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

A `NodePort` Service applies no source range. A `LoadBalancer` Service also has a node port, and
`loadBalancerSourceRanges` does not filter it. Thus `vm.enabled` needs `networkPolicy.enabled=true` and a network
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

Write this text to `billing-vm.yaml`, then run `kubectl apply -f billing-vm.yaml`.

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
URL=https://github.com/Thaliph/mock-server/releases/download/$TAG/$FILE
curl -fsSLO "$URL" && curl -fsSLO "$URL.sigstore.json"
cosign verify-blob --bundle "$FILE.sigstore.json" \
  --certificate-identity "https://github.com/Thaliph/mock-server/.github/workflows/release.yml@refs/tags/$TAG" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com "$FILE" \
  && tar -xzf "$FILE"
```

Use cosign v3. With cosign v2 (2.4 or later), add `--new-bundle-format`.

Then, as root, in the directory of the archive:

```bash
useradd --system --no-create-home mimic
install -m 0755 mimic-sidecar mimic-init /usr/local/bin/
install -m 0644 mimic-{redirect,sidecar,ports}.service mimic-sidecar.socket /etc/systemd/system/
install -d -m 0755 /etc/mimic
install -m 0644 mimic.env.example /etc/mimic/mimic.env
install -o mimic -m 0600 /path/to/token /etc/mimic/token
rm /path/to/token
```

Delete each other copy of the token, also the one on your computer.

Edit `/etc/mimic/mimic.env`. The file `mimic.env.example` describes each variable. To read the address of the VM
listener, run `kubectl -n mimic-system get service mimic-vm-api`.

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

> **Warning:** the rules of mimic change the destination port of an inbound connection to 15006 before the firewall
> of the VM filters it. A firewall rule for a port of `MIMIC_INBOUND_PORTS` does not match the connection of the
> client any more.

Before you start the capture, write each source limit on the original port of the connection. For example, to let
only `10.20.0.0/24` and `fd00:20::/64` reach the port 8080, add these rules to your `input` chain:

```text
iifname != "lo" ct direction original ip saddr != 10.20.0.0/24 ct original proto-dst 8080 drop
iifname != "lo" ct direction original ip6 saddr != fd00:20::/64 ct original proto-dst 8080 drop
```

- Accept the loopback interface: the sidecar connects to the application from the VM itself.
- Remove or change an old drop rule on the port of the application, because it can drop this connection.
- `ip saddr` limits IPv4 only. Thus there is a second rule, with `ip6 saddr`, for IPv6.
- `ct direction original` spares the answers to calls of the VM to the port 8080 of another host.
- If your firewall drops by default, accept only the allowed sources, for example with
  `ip saddr 10.20.0.0/24 ct original proto-dst 8080 accept`.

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
> does not run, these connections wait (see [Operate](#operate)). The commands restart the application.

```bash
install -D -m 0644 mimic-app.conf /etc/systemd/system/billing.service.d/mimic-app.conf
systemctl daemon-reload
systemctl enable mimic-redirect.service mimic-sidecar.service
systemctl restart billing.service
```

Do not add `--now` to `systemctl enable`: the restart of the application starts the services in the correct order.
Install the drop-in for each unit that runs with a UID of `MIMIC_APP_UIDS`.

The rules capture only the listed UIDs (outbound) and ports (inbound). Other traffic of the VM, SSH for example,
does not change. These addresses stay direct, so mimic never records a metadata service at one of them:

- the link-local ranges `169.254.0.0/16` and `fe80::/10`;
- `100.100.100.200` (Alibaba Cloud), `fd00:ec2::254` (AWS), `fd20:ce::254` (Google Cloud),
  `fd00:c1::a9fe:a9fe` (Oracle Cloud), `fd00:42::42` (Scaleway) and `fd00:a9fe:a9fe::1` (Akamai/Linode).

A metadata service at another address is captured.

At its first start, the sidecar does not know its mode: `spec.mode` comes from the controller. Until the controller
answers, the sidecar is not ready, and the application waits for it. After 90 seconds, systemd starts the sidecar
again and starts the application. Its calls are refused, never real, until the controller answers.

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

[Reading the API](Reading-the-API) shows how to read the recorded endpoints and open
[the controller UI](Reading-the-API#the-ui) (`/ui/map` draws the calls between services). Access logs are
on by default; confirm on the VM that traffic crosses the sidecar with:

```bash
journalctl -u mimic-sidecar -f -o cat | jq -c 'select(.target == "access")'
curl -s http://127.0.0.1:15100/metrics | grep -E '^mimic_(mode|http_requests_total)'
```

See [Access logs](Access-logs) and [Read the telemetry](Monitoring#read-the-telemetry) for more filters.
To mock the calls, set `spec.mode: mock`, as [Mock mode](Mock-mode) shows.

## Operate

**Replace the credential** before it expires. Make a new token (step 3) and install it on `/etc/mimic/token` with
the `install` command of step 5. The sidecar reads the file for each request, so a restart is not necessary.

**Revoke an instance.** Delete its Secret. The controller then refuses the token, after at most about one minute.
A certificate that the VM already holds stays valid for at most 1 hour. To revoke all instances of a workload,
remove `spec.vm` from the `MimicWorkload`.

### Keys that add to a variable

The sidecar gets these keys of the `MimicWorkload` from the controller, and applies a change without a restart:

| Key | Variable in `/etc/mimic/mimic.env` |
|---|---|
| `spec.mock.passthrough` | `MIMIC_MOCK_PASSTHROUGH` |
| `spec.tls.exclude` | `MIMIC_TLS_EXCLUDE` |
| `spec.discovery.redact` | `MIMIC_DISCOVERY_REDACT_NAMES` |
| `spec.discovery.paths` | `MIMIC_DISCOVERY_PATHS` |

- An entry of the key **or** of the variable applies. To remove an entry of a variable, change the file and restart
  the sidecar.
- The sidecar does not save the keys. After a restart, until it reaches the controller, it decrypts no TLS and records
  nothing. Thus it never decrypts a name of `spec.tls.exclude`, and never records a value that you want to hide.
- During this time, only the variable gives passthrough destinations in `mock`. The others are mocked or closed. If a
  destination must stay real also when the controller is down, put it in the variable.
- If all `MimicWorkload`s of the workload together have more than 256 entries (64 names for `spec.discovery.redact`), the
  controller refuses the list. It logs WARN `workload list refused`, and the sidecar keeps the list that it has. After a
  restart it has none, and logs WARN `workload list missing`: it decrypts no TLS, or records nothing, until the list is
  correct. `spec.discovery.paths` is different: only the first 64 entries apply (WARN `discovery paths truncated`).
- Write the paths in the `MimicWorkload`, not only in the variable: the controller, which puts the reports together,
  does not know the variable.

### Outages, restarts and changes

**If the controller cannot be reached,** the sidecar keeps its mode and its mock data, also after a restart. After
about 30 minutes it does not intercept TLS, until it gets a new certificate. If the sidecar restarts during the
outage, it intercepts no TLS and records nothing until the controller answers. In `discovery`, the calls then stay live.
In `mock`, the sidecar closes them.

**If the controller did not answer yet since the installation,** the sidecar has no mode. It refuses the calls of the
application: an HTTP call gets the status `599`, and the sidecar closes the other connections. Only the destinations
of the variable `MIMIC_MOCK_PASSTHROUGH` stay real. `/readyz` answers `503`. To run without the controller, set
`MIMIC_MODE` in `/etc/mimic/mimic.env` to the mode that you want until its first answer.

**A restart of the sidecar.** With a saved root and a saved mode, the sidecar waits up to 1 s for its first certificate from the
controller before it reports ready. If the controller does not answer in 1 s, the sidecar reports ready anyway and retries in the
background; until the certificate arrives, it intercepts no TLS (in `mock` it closes the TLS calls, and in `discovery` they stay
live). It also reports ready before it gets the lists of the `MimicWorkload` (usually less than 1 s), and records nothing until
then. The same occurs at each boot.

**If the sidecar does not run,** systemd holds its ports (`mimic-sidecar.socket`), and the connections of the
application wait. The sidecar serves them after its start, for example after a restart or an upgrade. If the
sidecar does not start, each call ends at the timeout of the application. An application with no timeout waits
without end. No call is real.

At its start, the sidecar closes each connection that waited and whose client already left, so a call that failed in the
application during the outage is not sent later. If a client leaves at the moment of the start, its request can still
be sent.

**A new TLS seed.** If the seed of the controller changes, for example because it leaked, the VM keeps the old root.
The sidecar logs `tls ca mismatch`, and the application still trusts the old root.

Wait at least 2 minutes after the change of the seed: each controller replica reads the seed again each 60 seconds,
and a VM can get the old root before that. Then, when the controller can be reached, run these commands on each VM
as root:

```bash
rm /var/lib/mimic/state/root.pem
systemctl restart mimic-sidecar.service
systemctl restart billing.service
```

**Another workload.** Before a VM gets another workload, stop `mimic-sidecar.service` and delete `/var/lib/mimic`.
It holds the root, the mode and the mock data of the old workload.

**Other users of the VM.**

systemd holds the ports 15001 and 15006 from early in the boot, so no other user can bind them and get the
connections of the application. But each local user can read the redacted data on the admin port 15100. A local user
can also bind this port while the sidecar does not run. The sidecar then does not start, and the calls of the
application get no answer. Give no account on the VM to a user whom you do not trust with this.

**The firewall of the VM.** `nftables.service` deletes all `nft` rules when it starts. Thus the units of mimic
follow it: a stop of `nftables.service` also stops the application, and a restart also restarts it. On a VM in
`mock`, use `systemctl restart nftables`, not `reload`. During a reload, the application can make real calls for
less than 1 s.

> **Warning:** if a person or a tool flushes the `nft` rules, the application makes real calls, also in `mock`. The same occurs
> if `nftables.service` starts for the first time while the application runs, or if `mimic-init` fails after a
> reload. To recover, run `systemctl restart mimic-redirect.service`. This also restarts the application.

**Upgrade.** Verify the new archive (step 5). Replace the binaries and the units, then restart the redirection. This
also restarts the sidecar and the application, and it installs the rules of the new release. The state stays. In the
directory of the new archive, as root:

```bash
install -m 0755 mimic-sidecar mimic-init /usr/local/bin/
install -m 0644 mimic-{redirect,sidecar,ports}.service mimic-sidecar.socket /etc/systemd/system/
install -m 0644 mimic-app.conf /etc/systemd/system/billing.service.d/mimic-app.conf
systemctl daemon-reload
systemctl restart mimic-redirect.service
```

Install the drop-in for each unit that has it.

### Stop the capture

> **Warning:** if you only stop `mimic-sidecar.service`, the rules stay. The listed connections then wait and get no
> answer.

To run the application without mimic, do all these steps. Remove the drop-in of each unit first. With the
drop-in, the next start of the application starts the capture again, and a stop of `mimic-redirect.service` also
stops the application.

```bash
rm /etc/systemd/system/billing.service.d/mimic-app.conf
systemctl daemon-reload
systemctl disable --now mimic-sidecar.service mimic-redirect.service
MIMIC_REDIRECT_TARGET=host MIMIC_REDIRECT_ACTION=remove /usr/local/bin/mimic-init
systemctl stop mimic-sidecar.socket
systemctl restart billing.service
```

Keep this order. If the ports are free before the rules are removed, another user can take them and get the calls of
the application.

### Remove mimic

First do [Stop the capture](#stop-the-capture) for each application. Then run these commands as root:

```bash
rm -f /etc/systemd/system/mimic-*.service /etc/systemd/system/mimic-*.socket
systemctl daemon-reload
rm -f /usr/local/bin/mimic-sidecar /usr/local/bin/mimic-init
rm -rf /etc/mimic /var/lib/mimic
userdel mimic
```

In the cluster, delete the Secret of the instance. If you added firewall rules with `ct original` in step 5, write your
old rules again.

## Diagnostic checklist

Run these checks on the VM as root when a workload has no data, fails calls, or skips TLS interception. Run them in
order and stop at the first failure.

### 1. Units, UID, and sockets

```bash
systemctl status --no-pager mimic-sidecar.socket mimic-redirect.service mimic-sidecar.service billing.service
id mimic
ss -ltnp '( sport = :15001 or sport = :15006 or sport = :15100 )'
```

Expected results:

- `mimic-sidecar.socket` is `active (listening)` or `active (running)`.
- `mimic-redirect.service` is `active (exited)`.
- `mimic-sidecar.service` is `active (running)`.
- The UID of `mimic` matches `MIMIC_PROXY_UID` in `/etc/mimic/mimic.env`. It is not in `MIMIC_APP_UIDS`.
- `15001` and `15006` belong to systemd or `mimic-sidecar`. `15100` binds to `127.0.0.1` and belongs to `mimic-sidecar`.

### 2. Redirect rules

```bash
nft list table inet mimic
```

Expected results:

- The table `inet mimic` exists.
- The outbound rules match each UID in `MIMIC_APP_UIDS` and redirect TCP to port `15001`.
- The rules exclude the UID of `mimic` (`MIMIC_PROXY_UID`) and the metadata ranges listed in step 6.
- The inbound rules match each port in `MIMIC_INBOUND_PORTS` and redirect TCP to port `15006`.
- UDP to port `443` is refused for each UID in `MIMIC_APP_UIDS`.

If the table is missing, run `systemctl restart mimic-redirect.service`. This also restarts the application.

### 3. CA trust and TLS interception

```bash
ls -la /var/lib/mimic/state/root.pem /var/lib/mimic/trust/host/
systemctl show billing.service -p Environment
journalctl -u mimic-sidecar -n 200 --no-pager | grep -E 'root not available|root saved|tls ca mismatch|interception'
```

Expected results:

- `/var/lib/mimic/state/root.pem` exists and is readable by the user `mimic`.
- The drop-in variables of `billing.service` point the application to `/var/lib/mimic/trust/host/`.
- The log has no `root not available`, `tls ca mismatch`, `interception: no_ca`, or `interception: client_rejected`.

### 4. Controller link and credential

```bash
curl -sfS -o /dev/null -w '%{http_code}\n' http://127.0.0.1:15100/readyz
stat -c '%U %a %n' /etc/mimic/token
journalctl -u mimic-sidecar -n 200 --no-pager | grep -E 'egress pull failed|report push failed|workload list'
```

Expected results:

- `/readyz` returns `200`.
- `/etc/mimic/token` has owner `mimic` and mode `0600`.
- The log has no `status: 401`, `status: 403`, certificate error, or `workload list missing`.
- In the cluster, `kubectl -n shop get mimicworkload billing` shows `APPLIED` as `True`, and `mimic_vm_api_requests_total`
  increases on the controller.

### 5. Canary traffic

Send one known outbound request as the application UID, then check the access log and counters:

```bash
journalctl -u mimic-sidecar -n 50 --no-pager -o cat | jq -c 'select(.target == "access")'
curl -s http://127.0.0.1:15100/metrics | grep -E '^mimic_(mode|http_requests_total)'
```

Expected results:

- One JSON line with `"target":"access"` shows the canary path and status.
- `mimic_mode` shows `1` for the expected mode (`discovery` or `mock`).
- `mimic_http_requests_total` increases for the canary authority and status class.

## Recovery runbooks

Use these procedures to recover a VM after a reboot, a rotation, or a controller outage.

### After a VM reboot

At boot, systemd starts the units in this order:

1. `mimic-sidecar.socket` opens ports `15001` and `15006`.
2. `mimic-redirect.service` installs the `nft` table `inet mimic`.
3. `mimic-sidecar.service` loads the saved root and mode from `/var/lib/mimic` and waits up to 1 s for a certificate.
4. The application unit starts after the rules and the sidecar.

If the controller does not answer in 1 s, the sidecar still reports ready with the saved mode. It retries in the
background. Until the certificate arrives, it intercepts no TLS (live in `discovery`, closed in `mock`).

> **Warning:** if `mimic-redirect.service` fails after a reboot, do not run the application without checking
> `nft list table inet mimic`. Missing rules let the application send real calls in `mock`.

To recover after a reboot:

1. Run sections 1 through 4 of the [Diagnostic checklist](#diagnostic-checklist).
2. If `mimic-redirect.service` shows `start request repeated too quickly`, run
   `systemctl reset-failed mimic-redirect.service billing.service`.
3. Run `systemctl restart mimic-redirect.service` to reinstall the rules and restart the application.
4. If the sidecar log shows `root saved, restart to intercept`, restart `mimic-sidecar.service`, then restart
   `billing.service`.
5. Run section 5 of the [Diagnostic checklist](#diagnostic-checklist) to confirm traffic crosses the sidecar.

### Credential and certificate rotation

**Token rotation (no restart):**

1. In the cluster, create a new bound token with step 3.
2. On the VM, install it atomically with `install -o mimic -m 0600 /path/to/new-token /etc/mimic/token`.
3. Delete the temporary copy of the token on the VM and on your workstation.
4. Wait one push cycle and check `journalctl -u mimic-sidecar -n 50 --no-pager` for `status: 401` or `status: 403`.

**Webhook CA rotation (controller listener certificate):**

1. In the cluster, export the new `caBundle` to `controller-ca.pem` with step 4.
2. On the VM, update `MIMIC_CONTROLLER_CA` in `/etc/mimic/mimic.env`.
3. Run `systemctl restart mimic-sidecar.service`.
4. Confirm `/readyz` returns `200` and no certificate error appears in `journalctl -u mimic-sidecar`.

**TLS seed rotation (interception root CA):**

> **Warning:** wait at least 2 minutes after a change of the TLS seed. Each controller replica reads the seed every
> 60 seconds, so a VM can receive the old root before that time passes.

1. Confirm the controller is reachable from the VM.
2. Remove the old cached root with `rm /var/lib/mimic/state/root.pem`.
3. Run `systemctl restart mimic-sidecar.service`.
4. Run `systemctl restart billing.service` so the application loads the new trust bundle.
5. Run sections 3 and 5 of the [Diagnostic checklist](#diagnostic-checklist). Confirm no `tls ca mismatch` or
   `interception: client_rejected` appears.

### Controller loss and recovery

During a controller outage, the VM behaves as follows:

- If the VM already synced a mode and root, the sidecar keeps its mode and mock data from `/var/lib/mimic`.
- Leaf certificates expire after about 30 minutes of outage. After expiry, the sidecar intercepts no TLS: in
  `discovery`, TLS calls pass through live; in `mock`, the sidecar closes them.
- If the sidecar restarts during the outage, it intercepts no TLS and records nothing until the controller answers.
- If the VM never synced with the controller, `/readyz` returns `503`. HTTP calls return `599` (`mode_unknown`), and
  only destinations in `MIMIC_MOCK_PASSTHROUGH` stay real.

To keep a workload running before the first controller sync, set `MIMIC_MODE` in `/etc/mimic/mimic.env` and restart
`mimic-sidecar.service`. Remove `MIMIC_MODE` after the controller returns if you want cluster control only.

After the controller recovers:

1. Check connectivity from the VM and confirm `/readyz` returns `200`.
2. Wait up to 60 seconds for the sidecar to receive a new certificate and the `MimicWorkload` lists.
3. Check `journalctl -u mimic-sidecar -n 100 --no-pager` for `egress pull failed`, `report push failed`, or
   `interception: no_ca`.
4. In the cluster, run `kubectl -n shop get mimicworkload billing -o yaml` and confirm `ModeApplied` is `True` and
   `status.mode.instances` counts this VM.
5. Run section 5 of the [Diagnostic checklist](#diagnostic-checklist) to confirm recording and access logs work again.

## Troubleshooting

Read the logs with `journalctl -u mimic-sidecar -u mimic-redirect`. The controller writes one line for each
request of the VM listener, with `listener: vm`, and counts it in `mimic_vm_api_requests_total`.

| Symptom | Cause |
|---|---|
| `report push failed` with `status` 401 | The token expired, its Secret was deleted, or its audience is not `mimic.platform.io`. |
| `report push failed` with `status` 403 | No `MimicWorkload` of this namespace has this `spec.deployment` and this `spec.vm.serviceAccountName`. Or the token is not bound to a Secret. |
| `workload list missing` | A list of the `MimicWorkload`s has too many entries, see [Keys that add to a variable](#keys-that-add-to-a-variable). The controller logs `workload list refused`. Or the controller is older than the sidecar and does not know the list in `header`: update it. |
| A certificate error | `MIMIC_CONTROLLER_CA` or `MIMIC_CONTROLLER_SERVER_NAME` is not correct. |
| Connection timeouts to the controller | The source address is not in `vm.sourceRanges`, or the node of the `NodePort` runs no ready controller pod. |
| `mimic-sidecar.service` stays in `activating`, and calls get `599` with `mock_miss: mode_unknown` | The sidecar got no mode from the controller. The WARN `egress pull failed` gives the cause, for example the `status` 401 or 403 of the lines above. |
| All connections of the application get no answer | The sidecar does not run. Read its log, or stop the capture. |
| The sidecar log says that the address is in use | Another process holds the admin port 15100. Find it with `ss -ltnp` as root and stop it. |
| `mimic-sidecar.socket` fails, and the application does not start | Another process holds the port 15001 or 15006. Find it with `ss -ltnp` as root and stop it. Then start the application. |
| The sidecar log names `LISTEN_FDS` or `LISTEN_FDNAMES` | The addresses of `mimic-sidecar.socket` are not the ones of `MIMIC_INBOUND_ADDRS` and `MIMIC_OUTBOUND_ADDRS`. Remove these variables from `mimic.env`, or change the unit too. |
| Clients cannot reach the application | The firewall of the VM drops the connection of the client, or the loopback connection of the sidecar (step 5). |
| The application stopped, or it does not start | `nftables.service` or `mimic-redirect.service` was stopped: start it, then start the application. Or `mimic-redirect.service` failed, so the rules are not installed: read its log. To start the application without mimic, stop the capture. |
| `start request repeated too quickly` in the log of `mimic-redirect.service` | More than 5 starts in 10 s, for example by a tool that restarts `nftables.service` many times. The application stays stopped. Run `systemctl reset-failed mimic-redirect.service billing.service`, then start the application. |
| TLS connections with `interception: no_ca` | The sidecar has no root certificate (step 6), or no current certificate from the controller. In `discovery` they pass through. In `mock` the sidecar closes them. |
| TLS connections with `interception: client_rejected` | The application does not use the trust bundle. Correct it, then restart `mimic-sidecar.service`: the sidecar remembers the destination until it restarts. |

The accepted limits of this mode are in
[section 11.1 of the spec](https://github.com/Thaliph/mock-server/blob/main/docs/SPEC.md#111-accepted-limits).
