# Security status: what is good, what is not, and the CVEs

This page is a short reading of the security of mimic. It has the state of `main` at `84ac953`, on 2026-12-29.
Issue #1023 tracks the next steps. [`THREAT_MODEL.md`](THREAT_MODEL.md) holds all the threats (`T-…`), and
`docs/SPEC.md` §11.1 holds the accepted limits.

- Do not write here a flaw of mimic that is not public yet. Report it as [`SECURITY.md`](../../SECURITY.md) says.
- A pull request that fixes or accepts a CVE also updates the table of this page.

## Can an attacker use mimic as the way in?

mimic sees the traffic of the applications, so this is the most important question.

**What is good**

- **The sidecar is not an open proxy.** Its outbound port accepts only connections from its own pod. A connection with no
  original destination is closed (PRX-10).
- **The controller calls no address that a user gives.** It calls the Kubernetes API and Valkey only.
- **The processes have few rights on the node.** The images `mimic` and `mimic-init` are distroless. The sidecar and the controller are not root and have no
  capability. `mimic-init` has `NET_ADMIN` (and `NET_RAW` in a pod), installs the rules, then exits or drops its rights.
- **Secrets are removed two times** from the recordings: in the sidecar, then in the controller. The rules know names and
  forms of secrets. A secret with another name and form stays in the recordings.
- **The code of mimic has no `unsafe`.** The parsers of the traffic that mimic wrote have limits and fuzz tests.

**What is not good yet**

- **The recordings are a target.** They hold answers with personal data.
- **The controller can read much of the cluster.** By default, it can list each pod and read each Deployment, with the literal
  `env` values (T-04, T-30). It asks for the metadata of the pods only, but RBAC cannot limit this right. On `main`, the
  Prometheus of the chart is on by default and can also list each pod (#1022).
- **An attacker who controls a sidecar reads the traffic of its pod in clear.** This is a consequence of the interception.
- **An attacker who controls the controller, or reads the TLS seed, can pretend to be any site** for the injected pods.
- **The traffic between pods is still plain, and each application can call the others.** #927 and #928 change this.
- **The capture is not a security barrier.** An application with `NET_ADMIN` or the UID 1337 escapes it.
  An application that runs as root with the default rights of Docker can take this UID (tested on 2026-12-29 with the same
  type of rule). [Two settings together](../wiki/Security.md#accepted-limits) prevent it in this test. Istio has the same limit, and calls it
  [expected](https://www.pulsesecurity.co.nz/advisories/istio-egress-bypass). To stop a hostile application, also use a rule
  outside its container, such as a `NetworkPolicy`.

## Kubernetes: the main attacks

| Attack | What the attacker needs | Defence today | Next |
|---|---|---|---|
| Read the recordings of all namespaces (T-09) | `pods/portforward` on the controller pods | By default, only the Kubernetes RBAC on `pods/portforward`. With `MIMIC_UI_AUTHZ_POLICY` (#1003), the API of the UI asks for a token and limits the namespaces | The chart has no value for this variable yet |
| Pretend to be any site for the injected pods (T-11) | The Secret of the TLS seed, or code execution in the controller | The controller reads this Secret by its name. The keys stay in memory | Limit who can read this Secret |
| Take the identity of an application (T-28), or give it false mocks (T-08) | The right to create pods in its namespace | None in the namespace: it is the limit of trust | Limit who can create pods |
| Attack the other applications from one of them (T-33) | Code execution in one application | None from mimic | #928 |
| Read the traffic between pods (T-27) | A position on the network | None from mimic | #927 |
| Start pods with no sidecar, thus with real calls (T-13) | The means to stop the controller or fill the webhook | Pods must always start (#635). A metric counts these pods | Make an alert on this metric |
| Put hostile code in a release (T-12) | A dependency, an action or an image | Pins, cooldown of 14 days, scans, signatures | #1022 |

## Docker Compose: the main attacks

This part comes from the example `examples/docker-compose/`, the spec §7.12 and the threats T-24 to T-26.

**What is good**

- By default, the only port that mimic opens is `127.0.0.1:8080`, the UI. The network of the machine cannot reach it. The ports of your
  service stay as you wrote them, and their traffic goes through the sidecar.
- A web page of another site cannot read or change data in the UI. The controller checks `Host` on each request, and `Origin` on
  the requests that write.
- No container of mimic mounts the Docker socket. Each one has a read-only file system.
- mimic adds no route to the internet and no path between two services. Each service has its own internal network with the
  controller, and with the optional Prometheus.
- If the sidecar stops, the calls that mimic captures are refused. They do not become real calls. Two exceptions (§11.1):
  - TCP port 53, the link-local addresses and the metadata addresses are never captured, so these calls are always real;
  - after a restart by Docker or Podman, a call can be real during the first milliseconds.

**What is not good yet**

| Attack | What the attacker needs | Defence today | What to do |
|---|---|---|---|
| Read the recordings of each workload, or pin a mock | Code execution in one intercepted service | None by default: the UI has no password. `MIMIC_UI_AUTHZ_POLICY` (#1003) exists, but the example does not set it | Do not mix a service that you do not trust with sensitive data. Decision in #1023 |
| Read, change or delete the recordings in Valkey (#897) | An account on the same machine, with Docker Engine | None: Valkey has no password | Do not use this mode on a shared machine |
| Pretend to be any HTTPS site for each intercepted service | The local token, thus control of one sidecar | Only the sidecars and the controller mount the token | One project for each developer |
| Own all the stack | The right to run `docker` | None: this right is equal to root | Use rootless Podman |

**Do not open the UI to the network.** Keep `127.0.0.1` in the port of the controller. By default, the UI has no
password.

The optional file `compose.mimic-monitoring.yaml` (#1026) adds Prometheus and Grafana, with the images of the chart. Thus #1022 also
concerns a project that uses it. Grafana is on `127.0.0.1:3000`, with no password and read-only. Each intercepted service can
send queries to Prometheus: it holds host names and counts, and no path, header or body (§11.1).

## CVEs that mimic met

The list comes from the issues, the pull requests and the exceptions of the repository. It leaves out the
images that only tests use and the advisories for CI actions. CI stops only for a HIGH or CRITICAL CVE that has a fix. The base
image also holds CVEs of a lower level with no fix. The table gives only one of them, CVE-2026-95690.

| CVE or advisory | Where | Can an attacker use it in mimic? | Answer | State |
|---|---|---|---|---|
| RUSTSEC-2026-0649, RUSTSEC-2026-0650 | `serde_json` | Treated as yes: mimic reads JSON that it does not trust | 1.0.157, with an exception to the cooldown | Fixed. The fuzz crate followed in #910 |
| RUSTSEC-2026-0659 | `serde_json` | Not examined | 1.0.157 | Fixed |
| RUSTSEC-2026-0592 | `url` | No: mimic does not call `Url::origin` | 2.5.9 | Fixed |
| RUSTSEC-2026-0675 | `ecdsa` | No: it concerns P-521, and mimic uses P-256 | 0.17.1 | Fixed |
| CVE-2026-107494, CVE-2026-124709 | OpenSSL in the base image and in Valkey | No: mimic uses `rustls` and no QUIC. Valkey uses no TLS | New images | Fixed (#626, #630, #702) |
| CVE-2026-136270 | glibc in the base image | Low: the images run no setuid program | New base image | Fixed (#713) |
| CVE-2026-38754 | The shell of busybox in Valkey | Low: with `valkey.ha.enabled`, the chart starts Valkey with this shell, but no text of a client reaches it | New image (#910) | Fixed on `main`. The release `v1.0.0-beta.1.rc.1` has the old image |
| CVE-2026-124747 | `wget` of busybox in Valkey | Low: Valkey runs no `wget` | New image (#910) | Fixed on `main`. The release `v1.0.0-beta.1.rc.1` has the old image |
| CVE-2026-130822 | Valkey | No: it needs `maxmemory-clients`, which mimic does not set | None yet: the image uses 9.1.3, and 9.1.4 has the fix (#1023) | **Open** |
| CVE-2026-146838 | glibc in the base image | Low: only the locale `yi_US` uses this code, [says Debian](https://security-tracker.debian.org/tracker/CVE-2026-146838) | None: Debian 13 has no fix | **Open** |
| CVE-2026-154739, CVE-2026-154740 | `sqlite-libs` in `k8s-sidecar` 2.20.1 | No: the program opens no SQLite database | Accepted in `images/trivyignore.yaml` until 2027-01-20 until upstream rebuilds with `sqlite-libs` 3.54.1-r2 | **Open** |
| 28 different IDs, all HIGH | Prometheus, Grafana, `k8s-sidecar`, `redis_exporter` | Not examined | `k8s-sidecar` 2.20.1 fixed its 14 CVEs and removed them from `images/trivyignore.yaml`. Prometheus and Grafana remain open in #1022 | **Open** |
| CVE-2026-140044 | The HTTP server of busybox in Valkey | No: Valkey does not run it | New image (#626) | Fixed |
| CVE-2026-124851 | `libzstd1` in the base image | Not examined | New base image (#582) | Fixed |
| CVE-2026-76844, CVE-2026-85091 | `zlib1g` in the base image | No: no program of mimic links it | New base image (#371) | Fixed |
| RUSTSEC-2026-0600 | `kube-client` | No: it concerns OpenSSL, and mimic uses `rustls` | `kube` 5.2.0 (#703) | Fixed |
| RUSTSEC-2026-0382 | `rustls-webpki` accepted revoked certificates | Not examined | 0.103.16 (#59) | Fixed |
| RUSTSEC-2026-0383 | A root in `webpki-root-certs` | Not examined | 1.0.11 (#59) | Fixed |
| RUSTSEC-2024-0449 | `unsafe-libyaml`, which nobody maintains | Not examined | Another YAML crate (#95) | Fixed |
| CVE-2026-107561, CVE-2026-88960 | Grafana | Not examined | 13.3.2 (#752) | Fixed |
| GHSA-g2j2-cwr8-7p65, GHSA-cq2x-jhr2-mfr4, GHSA-3873-j865-m24m | KEDA MySQL file access, restricted Secrets and trust of service certificates | The example uses restricted Secrets and the internal metrics service. It has no MySQL scaler. | [KEDA 2.21.2](https://github.com/kedacore/keda/releases/tag/v2.21.2) (#818, #821) | Fixed |
| CVE-2026-97044, CVE-2026-97048, CVE-2026-97049, CVE-2026-97050, CVE-2026-97053 | Go packages in all three KEDA images | Reachability in the optional autoscaling example is unknown | Check the next KEDA build and scan again by 2027-01-20 (§11.1) | **Open** |
| CVE-2026-77524 | KEDA, only in the example of autoscaling: its own token goes to an address that a user gives | No, from 2.21.0. The example uses 2.21.2 | 2.21.1. The same class of flaw for the token of an external Prometheus (#562) needs `deploy/autoscaling/keda-auth-policy.yaml` | Fixed |
| CVE-2025-69720 | `libtinfo6` in `mimic-init` | No: the flaw is in the program `infocmp`, which the image does not have (#856) | None: Debian 13 has no fix | **Open** |
| CVE-2026-95690 | OpenSSL in the base image | No: it concerns DTLS, and mimic uses `rustls` | None: Debian 13 has no fix | **Open** |
| CVE-2021-25740 | Kubernetes, by design | Yes, for a user who can write EndpointSlices | The gateway refuses loopback, link-local and multicast addresses | Accepted (§11.1) |

## Flaws of other meshes

The source is the [security bulletins of Istio](https://istio.io/latest/news/security/) of 2026, which also cover Envoy. This
is a selection. "Read" means that a person or an agent read the code. Nobody tried the attack.

| Flaw elsewhere | In mimic |
|---|---|
| [CVE-2026-145366](https://istio.io/latest/news/security/istio-security-2026-010/): a certificate with a hidden second identity | Read. A certificate must have exactly one name. The controller takes only the public key from a request (MTL-02, MTL-10) |
| [CVE-2026-145369](https://istio.io/latest/news/security/istio-security-2026-010/): a user writes reserved annotations | Read. The policy `<release>-mesh-marks` refuses a false mark and each change of a mark |
| [CVE-2026-111497](https://istio.io/latest/news/security/istio-security-2026-007/): overflow in the Brotli decoder | Not present. `deny.toml` refuses the Brotli crates |
| [CVE-2026-48044](https://istio.io/latest/news/security/istio-security-2026-005/): the limit of a decoder comes too late | Read. mimic decodes gzip and deflate only, and stops at a maximum size |
| [CVE-2026-73551](https://istio.io/latest/news/security/istio-security-2026-006/): the proxy and the backend read a path in two ways | The gateway refuses the dot segments with a parameter or an encoded slash (#766, #778, GW-78, GW-79). It sends other forms, such as `//` and `%2F`, as received: an accepted limit (§11.1) |
| [CVE-2026-144419](https://istio.io/latest/news/security/istio-security-2026-007/): the method `post` is not stopped by a rule on `POST` | The spec of the access rules refuses it (AZP-02). Not delivered yet |
| [GHSA-6v6w-3mxm-pq9g](https://istio.io/latest/news/security/istio-security-2026-011/): an empty selector turns a rule off | The spec closes the application if an enforced policy is not valid (AZP-06). Not delivered yet |
| [CVE-2026-145370](https://istio.io/latest/news/security/istio-security-2026-010/): the control plane reads a URL that a user gives | Not present: mimic has no JWT check. Remember it when mimic gets one |
| [CVE-2026-145240](https://istio.io/latest/news/security/istio-security-2026-009/): a reused connection avoids the sidecar | **Not known.** A test must decide (#1023) |
| [CVE-2026-73546](https://istio.io/latest/news/security/istio-security-2026-006/): a script in a page of statistics | The UI escapes the values and has a strict CSP (UI-06, UI-08) |

## What this review checked

- `cargo audit`, with the RustSec database of 2026-12-29: no known vulnerability in `Cargo.lock`, in `fuzz/Cargo.lock` and in the
  lock file of `v1.0.0-beta.1.rc.1`.
- Trivy 0.77.0, HIGH and CRITICAL: the base image and the four monitoring images. The published images of mimic and Valkey were
  not scanned again. CI scans them.
- The code and the spec, for the lines above. Nobody attacked a running mimic in this review.
- The encryption steps 7 to 12 of #927 are not covered. They get their own audit.
