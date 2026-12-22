# VM integration: the mimic sidecar on a virtual machine

> Status: **design, 2026-12-17**, issue #586. The observable contract is `docs/SPEC.md` §7.11, the
> variables of §10.2 to §10.4, the items (#586) of §11.1, the row F-13 of §11.2, and the criteria
> §12.50 (`VM-01` to `VM-18`). The threats are T-17 to T-20, D-17 and D-18 of
> `docs/security/THREAT_MODEL.md`. The spec is the source of truth. If this page and the spec do
> not agree, the spec is correct.

## 1. Goal and scope

A workload on a virtual machine (VM), outside Kubernetes, gets the core value of mimic:

1. An SRE sees the APIs that the VM workload exposes.
2. An SRE sees the external services that it calls.
3. An SRE mocks these calls, and the real dependency gets no call.

The controller and Valkey stay in the cluster. The VM runs two systemd services: `mimic-init`
installs the redirection, and `mimic-sidecar` in the role `external` proxies the traffic.

**Not in the first version** (v2 or later):

- mesh membership of a VM: view, routes, policies and admission;
- a VM as a mesh destination with a `WorkloadEntry`-like object;
- load tests of a VM;
- a credential that the controller issues, and automatic rotation of the credential;
- containers on the VM.

Mesh traffic management is v2.

## 2. Answers to the planning questions

| Question | Recommended option | Reason | Alternatives that lost |
|---|---|---|---|
| Packaging | Static binaries (`mimic-sidecar`, `mimic-init`, musl target) and two systemd units in a signed release archive. | A static binary runs on each systemd Linux, with no container runtime. | A container on the VM: it needs a runtime and the host network, and #585 covers containers. The glibc binary of the image: it needs glibc 2.36, so Ubuntu 22.04 and RHEL 9 cannot run it. |
| Interception | `nft` rules in the table `inet mimic`, for the listed app UIDs and inbound ports only. Root with only `CAP_NET_ADMIN` installs them. | One table is atomic and does not touch the firewall of the host. The UID and port lists keep SSH, the package manager and other services out of capture. | The `iptables-restore` rules of the pod: they flush built-in chains, which removes the firewall of the host. `HTTP_PROXY`: the app must honour it, and inbound traffic is not seen. |
| Identity and registration | A service account token for the audience `mimic.platform.io`, made by the operator with `TokenRequest` and bound to one Secret per instance. The name of that Secret is the instance name. `MimicWorkload.spec.vm.serviceAccountName` permits it. The VM listener issues intermediates of 1 h only. | The `TokenReview` path of the controller does not change. The audience keeps the token out of the API server. A deletion of the Secret revokes the token, and the short intermediate bounds what a thief keeps after it to 1 h. The VM cannot choose its instance name. | A bootstrap token and mTLS: a new CA path, a CSR endpoint and a rotation loop in the controller. Cloud instance identity: one integration per cloud. Both stay possible later behind the same authorisation step. |
| Representation | A `MimicWorkload` with `spec.deployment` (the workload name) and `spec.vm`. No Deployment is necessary. The status counts instances apart from pods, and `ModeApplied` gets two rows for instances. | The store, the read API, the UI, the mode and the mock work by workload name, so they work with no change. Instances cannot hide pods without a sidecar, and a VM that never pulled does not read `True`. | A new CRD (`MimicVirtualMachine`, `WorkloadEntry`-like): a second reconciler and UI path for the same data. |
| Mesh membership | None in the first version. The external sidecar refuses `MIMIC_MESH=on`. | Pod and ClusterIP addresses are often not routable from a VM. The mesh view would give it endpoints that it cannot reach. | A view for VMs: it needs a multi-network design (gateways, east-west), which is v2. |
| Mode switch and mock delivery | Pull, as today: the egress pull carries the mode and the snapshot. The state directory survives a reboot. | No new channel. The saved mode keeps a VM in `mock` across a restart. | A push from the controller: a listener on each VM. |
| Upgrades and lifecycle | systemd restarts the sidecar (`Restart=always`). The operator replaces the binaries and restarts the unit. The rules stay. | It is the pod model: the rules stay, so a restart is fail-closed, and the saved mode is resumed. | A self-update agent: it downloads and runs code, which is a large risk for little value. |
| Testing | A Docker container on the kind network plays the VM, in a new suite `scripts/e2e-vm.sh`. | It runs on the free runners. It tests real `nft`, a real token and the real controller listener. | A nested VM: slow and fragile on hosted runners. A kind node as the VM: it already has Kubernetes rules in its tables. |

## 3. Data flow

```
 ┌──────────────────────── virtual machine ────────────────────────┐
 │ client ─▶ nft (inet mimic) ─▶ mimic-sidecar (role external) ─▶ app (UID 2000)
 │           inbound ports only      │  user mimic, no capability    │
 │ app ─▶ nft: UID 2000 only ────────┘  ─▶ provider (or mock answer)  │
 │ /var/lib/mimic: state/, trust/host/   /etc/mimic/token (0600)      │
 └───────────────────────────────┬──────────────────────────────────┘
                                 │ HTTPS, verified with MIMIC_CONTROLLER_CA and
                                 │ MIMIC_CONTROLLER_SERVER_NAME; token bound to a Secret
                 Service <release>-vm-api (LoadBalancer or NodePort, sourceRanges)
                                 │
                   ┌─────────────▼──────────────┐       ┌────────┐
                   │ controller: VM listener     │──────▶│ Valkey │
                   │ TokenReview + spec.vm check │       └────────┘
                   └─────────────────────────────┘
```

1. The operator creates a service account, a Secret and a `MimicWorkload` with `spec.vm`. Then
   the operator makes a token with `kubectl create token <sa> --audience mimic.platform.io
   --bound-object-kind Secret --bound-object-name <instance>` and copies it to the VM. The
   operator also copies the `caBundle` of the `MutatingWebhookConfiguration` as
   `MIMIC_CONTROLLER_CA`.
2. `mimic-redirect.service` runs `mimic-init` with `MIMIC_REDIRECT_TARGET=host`.
3. `mimic-sidecar.service` starts. The sidecar gets its root (saved, or from the intermediate
   answer), writes `trust/host/`, binds its listeners and sends `READY=1`.
4. The app starts after the sidecar (`Wants=`, `After=`). Its drop-in points it to the bundle.
5. The sidecar pushes reports and pulls the mode and the snapshot, as a pod does.

## 4. Components and code

| Crate or path | Change | Step |
|---|---|---|
| `mimic-core` `redirect` | `host_rules`: the pure `nft` script. | 1 |
| `mimic-init` | `MIMIC_REDIRECT_TARGET`, `MIMIC_REDIRECT_ACTION`, `MIMIC_APP_UIDS`, `MIMIC_INBOUND_PORTS`; runs `nft -f -`. | 2 |
| `mimic-controller` `workloads`, `sidecar_api`, `tls` | `spec.vm` in the cache. The VM authorisation step, with the Secret name from the token payload (`{"kubernetes.io": {"secret": {"name": …}}}`). Intermediates of 1 h and `root` in the answer of the VM listener. | 3 |
| `mimic-controller` `main`, `sidecar_api` | The VM listener with its own cap, rate limiter and `TokenReview` limiter; `mimic_vm_api_requests_total`. | 4 |
| `mimic-core` `mock::applied`, `mimic-controller` `status` | Pulls of instances apart from pulls of pods; `instances`, `otherInstances`; rows V1 and V2. | 5 |
| `deploy/helm/mimic` | CRD field and status fields, `vm.*` values, Service, NetworkPolicy rule, the `NodePort` check. | 6 |
| `mimic-sidecar` | Role `external`: configuration, `MIMIC_CONTROLLER_SERVER_NAME`, `sd_notify` (a datagram to `NOTIFY_SOCKET`, standard library only). | 7 |
| `mimic-sidecar`, `mimic-trust` library | Root step, `state/root.pem`, `trust/host/`, renewal 30 min before the end of the intermediate. | 8 |
| `Dockerfile`, `.github/workflows`, `deploy/vm/` | Static musl build of the two binaries, units, archive, signature. | 9 |
| `scripts/e2e-vm.sh`, CI job, `docs/wiki/` | The e2e suite and the operator page. | 10 |

No new dependency is necessary. `sd_notify` is one datagram on a Unix socket. The payload of
the token is base64url JSON, which `base64` and `serde_json` of the controller decode. The controller gets
no new RBAC rule: it already creates `TokenReview`s and reads `MimicWorkload`s.

## 5. Configuration, logs and metrics

- Controller: `MIMIC_VM_API_ADDR` (chart `vm.enabled`, `vm.port`, `vm.sourceRanges`,
  `vm.service.type`, `vm.service.annotations`).
- Sidecar: `MIMIC_ROLE=external`, `MIMIC_CONTROLLER_SERVER_NAME`. It also uses the variables of
  a pod: `MIMIC_WORKLOAD` and `MIMIC_POD_NAMESPACE`. The instance name comes from the token.
- `mimic-init`: `MIMIC_REDIRECT_TARGET`, `MIMIC_REDIRECT_ACTION`, `MIMIC_APP_UIDS`,
  `MIMIC_INBOUND_PORTS`, `MIMIC_PROXY_UID`.
- Logs: the `sidecar_api` line with `listener: vm`; INFO `redirection installed`, `redirection
  removed`, `root not available`, `root saved, restart to intercept`.
- Metric: `mimic_vm_api_requests_total{endpoint,result}`. The existing series do not change.

## 6. Shared core with docker-compose (#585)

#585 runs the sidecar in a container next to the app, with no Kubernetes. It can reuse:

- the role `external` of the sidecar: identity from the environment, `MIMIC_CONTROLLER_SERVER_NAME`,
  the root step, the trust bundle and the saved state;
- the pod rules of `mimic-init` in a shared network namespace (`network_mode: service:`);
- the authorisation step of the VM listener. It is one function of the identity and the
  workload. A controller with no Kubernetes can give it identities from a file in place of
  `TokenReview` and `spec.vm`.

#585 must still design the controller with no CRD and no `TokenReview`. This page does not.

## 7. Threat model (summary)

The rows are in `docs/security/THREAT_MODEL.md`.

- **Untrusted inputs:** requests on the VM listener (from any peer in `vm.sourceRanges`), the
  token and its payload (decoded only after the review accepts it), and the traffic of the VM
  (as in a pod).
- **Secrets:** the VM credential (`/etc/mimic/token`, `0600`, never logged). The intermediate and
  leaf keys stay in memory, as in a pod. The root on the VM is public.
- **Privileges:** `mimic-init` is root with only `CAP_NET_ADMIN`, and writes one `nft` table. The
  sidecar is the user `mimic` with no capability. The controller gets no new RBAC rule.
- **Attacker in the VM:** a local user reads redacted data on loopback (§11.1). Root owns the
  workload: it can read the credential and remove the rules (T-18).
- **Attacker in the namespace:** with `MimicWorkload` edits and `serviceaccounts/token`, the same
  power as a pod named after a deployment (T-02, T-20).
- **Attacker on the network:** it reaches only the VM listener, only from `vm.sourceRanges`. Its
  own budgets keep the in-cluster sidecars served (T-19). The VM verifies the controller with a
  private CA, so a peer on the path cannot send a mode or mock answers.
- **Stolen VM credential:** it acts for the workloads whose `spec.vm` names its service account,
  until it expires or the operator revokes it. An intermediate that it got stays valid for at
  most 1 h after its issuance. The instances and the pods of a Deployment of the same name trust
  it (T-17).
- **Exposure at a node port:** a `NodePort` Service applies no source range, and a `LoadBalancer`
  Service also has a node port. Only the NetworkPolicy applies `vm.sourceRanges` there, so the render
  refuses `vm.enabled` without `networkPolicy.enabled` (T-19).
- **New webhook CA:** each VM fails TLS until the operator copies the new CA (F-13, §11.1).

## 8. Security review triggers

These triggers of `.claude/skills/deliver-feature/references/policy.md` apply:

- TLS interception or trust: steps 3, 7 and 8 (root distribution, short intermediates, trust
  bundle, server name).
- Authentication, RBAC or namespace isolation: steps 3 and 4 (VM credential, VM listener).
- Injection, traffic redirection or NetworkPolicy: steps 1, 2 and 6 (`nft` rules, exposure).
- A parser of untrusted bytes or a resource limit: steps 3 and 4 (token payload, budgets).
- Signing, provenance or the release workflow: step 9.

## 9. Steps

Each step is one pull request of less than about 500 changed lines, with its tests first.

1. `mimic-core` `redirect::host_rules` (VM-01).
2. `mimic-init` target `host` and action `remove` (VM-02, VM-03).
3. Controller: `spec.vm` in the cache, the VM authorisation step, short intermediates and `root`
   in the answer (VM-04, VM-05). The pull request also adds the kind test of the claim path of a
   real Secret-bound token (VM-18).
4. Controller: the VM listener and its budgets (VM-06).
5. Controller status: pulls of instances, `instances`, `otherInstances`, rows V1 and V2 (VM-16,
   VM-17).
6. Chart: CRD fields, `vm.*` values, Service, NetworkPolicy and the `NodePort` check (VM-07).
7. Sidecar role `external`: configuration, server name, notify (VM-08, VM-09, VM-11).
8. Sidecar: root step, trust bundle, renewal and saved state (VM-10, VM-12).
9. Release archive: static build, units, CI checks and signature (VM-15). Then a benchmark of the
   musl allocator.
10. `scripts/e2e-vm.sh`, its CI job and the wiki page for VMs (VM-13, VM-14). The wiki gives a
    short `--duration` for the token and the command that copies the webhook CA.

Steps 1, 3 and 7 can run in parallel. Step 2 needs 1. Steps 4 and 5 need 3. Step 6 needs 4 and
5. Step 8 needs 7. Step 9 needs 2 and 8. Step 10 needs all the others.

The e2e suite of step 10 uses a NodePort with `externalTrafficPolicy: Local`. The script must send
the VM to the node of a ready controller pod.
