# Multi-environment: use the mocks of production in dev

You record the outbound calls of a service in production. You then use that recording to mock the
same service in a dev cluster, with no call to the real provider. The recording moves as an
*asset file*: a JSON file that holds one pinned set of egress.

Read [Mock mode](Mock-mode) first. The examples use the release `mimic` in the namespace
`mimic-system`. The production service is `pay` in the namespace `prod`. The dev service is `pay` in
the namespace `dev`. Replace the names with your own.

## How it works

1. In production, you *pin* the recorded egress of `pay`. The pin is an immutable snapshot with a
   SHA-256 digest.
2. You *export* the pin as an asset file with a port-forward to the production controller.
3. You *import* the file with a port-forward to the dev controller.
4. You set `spec.mock.asset` and `spec.mode: mock` on the dev `MimicWorkload`.

The import changes no traffic. Dev answers from the asset only after step 4.

> **Warning.** An asset file holds production data. The redaction of mimic removes the credentials
> that it detects, but it can miss personal data. Treat the file as production data. See
> [the limits](#limits).

## 1. Enable import in dev

Import is off by default. Production keeps it off: `values-production.yaml` sets it off.

In the dev cluster, enable it in the chart. Give the environment a name.

```bash
helm upgrade mimic <chart> -n mimic-system --reset-then-reuse-values \
  --set assets.import.enabled=true --set environment=dev
```

`assets.import.enabled` sets `MIMIC_ASSET_IMPORT=true` on the controller. `environment` sets
`MIMIC_ENVIRONMENT`. The name goes into the `source` of each file that the controller exports.

Each dev deployment must also opt in. Set `spec.mock.assetImport: true` on **each**
`MimicWorkload` that names the deployment. One `MimicWorkload` without it, or with `false`, makes
the import fail with `403` `workload`.

```yaml
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata:
  name: pay
  namespace: dev
spec:
  deployment: pay
  mode: discovery
  mock:
    assetImport: true
```

Check the `apiVersion` against your installed CRD: `kubectl get crd mimicworkloads.mimic.platform.io`.
Only a user who can edit `MimicWorkload` objects in `dev` can set this field.

## 2. Pin in production

Open a port-forward to the production controller. The read API listens on the loopback of the pod,
so forward the Deployment.

```bash
kubectl --context prod -n mimic-system port-forward deploy/mimic-controller 8080:8080 >/dev/null &
until curl -s -o /dev/null http://127.0.0.1:8080/v1/workloads; do sleep 1; done
```

Pin the recorded egress of `pay`. The answer is `201` on creation and `200` when the same set is
pinned already.

```bash
ANSWER=$(curl -sS -X POST -H 'Content-Type: application/json' -d '{}' \
  -w '\n%{http_code}' http://127.0.0.1:8080/v1/workloads/prod/pay/assets)
echo "$ANSWER"
SHA=$(echo "$ANSWER" | head -n -1 | jq -r .asset)
```

The last line is the status. A refusal gives a JSON body with `error`.

`404` means that `pay` has no recorded outbound call yet. `507` means that the deployment holds
`MIMIC_STORE_MAX_ASSETS_PER_DEPLOYMENT` pins already (8 by default).

A pinned asset expires after `MIMIC_STORE_TTL` unless `spec.mock.asset` of a `MimicWorkload` names
it. Set `spec.mock.asset` in production if you want to keep the pin.

## 3. Export over the port-forward

```bash
(umask 077; curl -sS -o pay.mimic-asset.json -w '%{http_code}\n' \
  "http://127.0.0.1:8080/v1/workloads/prod/pay/assets/$SHA")
```

The `umask` makes the file readable by you only. It applies inside the parentheses only. The
command prints the status. If the status is not `200`, the file holds the JSON refusal. Read it with
`jq .error pay.mimic-asset.json`, then delete it.

Export is always on. The controller sends the file only if the current redaction of `pay` leaves
the pinned set unchanged. Else it answers `422` `redaction`, and writes the WARN
`mock asset export refused`. Create a new pin: a new pin uses the current redaction.

Stop the port-forward when you finish.

## 4. Import into dev

Open a port-forward to the dev controller. Use a different local port, or stop the first
port-forward.

```bash
kubectl --context dev -n mimic-system port-forward deploy/mimic-controller 8081:8080 >/dev/null &
until curl -s -o /dev/null http://127.0.0.1:8081/v1/workloads; do sleep 1; done
curl -sS -X PUT -H 'Content-Type: application/json' --data-binary @pay.mimic-asset.json \
  -w '\n%{http_code}\n' "http://127.0.0.1:8081/v1/workloads/dev/pay/assets/$SHA"
```

Use `--data-binary`. The option `-d` removes the newlines, and the digest check then fails.

The last line is the status. The answer is `201` for a new asset and `200` for an asset that
exists. Both give `asset`, `bytes` and `pinned_at`. A refusal gives a JSON body with `error`: find
it in [the table below](#when-the-import-fails). The controller writes the INFO `mock asset imported`.

List the assets of the dev deployment. An imported asset has `origin: imported` and a `source`.

```bash
curl -sS http://127.0.0.1:8081/v1/workloads/dev/pay/assets | jq .
```

## 5. Check the dev mode

Point the dev `MimicWorkload` at the asset, and switch it to `mock`.

```bash
kubectl --context dev -n dev patch mimicworkload pay --type merge \
  -p "{\"spec\":{\"mode\":\"mock\",\"mock\":{\"asset\":\"$SHA\"}}}"
```

Wait for one pull interval (60 s by default): each pod then pulls the new mode. Then read the
status.

```bash
kubectl --context dev -n dev get mimicworkload pay -o json | jq '.status.mode, .status.mock'
```

The result is correct when all these statements are true:

- `status.mode.mode` is `mock`.
- `status.mode.pods` equals the number of replicas, and `status.mode.otherPods` is `0`.
- The condition `ModeApplied` is `True`.
- `status.mock.assetAvailable` is `true`.
- `status.mode.sets` lists `2-<sha256>`.

If `assetAvailable` is `false`, the asset is missing in dev. Import the file again. See
[Mock mode](Mock-mode#turn-it-on-and-off) for the other `ModeApplied` reasons.

A call that the recording does not hold gets `599` with `x-mimic-miss: 1`. No call goes to the real
destination.

## When the import fails

Each refusal after the checks of the name and the digest writes one WARN `mock asset import refused`
on the controller, with `namespace`, `deployment` and `reason`. The metric
`mimic_asset_transfers_total{direction="import",result="<reason>"}` counts it. A `400` for a bad
name or digest has no line and no count.

```bash
kubectl --context dev -n mimic-system logs deploy/mimic-controller --tail=-1 |
  jq -c 'select(.message == "mock asset import refused")'
```

| `reason` | Status | Cause | What to do |
|---|---|---|---|
| `csrf` | `403` | The request has a cross-site `Origin` or `Sec-Fetch-Site`. | Send the request with `curl` from the host of the port-forward, not from a web page. |
| `media_type` | `415` | The request has no `Content-Type: application/json`. | Add the header. |
| `import_disabled` | `403` | `MIMIC_ASSET_IMPORT` is `false`. | Enable import as in [step 1](#1-enable-import-in-dev). Wait for the new controller pods. You can also be on the wrong cluster. |
| `not_synced` | `503` | The controller has not listed the `MimicWorkload` objects yet. | Wait a few seconds and send again. |
| `workload` | `404` | No `MimicWorkload` names the deployment in this namespace. | Create the `MimicWorkload`, or fix the namespace and name in the path. |
| `workload` | `403` | A `MimicWorkload` of the deployment has no `spec.mock.assetImport: true`. | Set the field on each `MimicWorkload` of the deployment. This reason also protects production: do not set the field there. |
| `too_large` | `413` | The body is larger than `MIMIC_SIDECAR_API_MAX_EGRESS` plus 64 KiB. | Check that the file is the unchanged export. Increase `MIMIC_SIDECAR_API_MAX_EGRESS` on the dev controller. |
| `busy` | `503` | Another import holds the import permit of this controller pod. | Wait the `Retry-After` time (1 s) and send again. |
| `timeout` | `408` | The body stopped for 30 s, or the read passed its total deadline (60 s at the default cap). | Send the file again on a stable connection. |
| `invalid` | `400` | The body is not an asset file: bad JSON, an extra key, or a cut body. | Send the file that the export wrote. Do not edit it. |
| `digest` | `422` | The `asset` of the file, or the SHA-256 of its `set`, is not the digest in the path. | Use the digest that the pin gave. The file changed after the export: export it again. |
| `redaction` | `422` | The `set` holds a value under a name that the redaction of the dev deployment hides. The body names a `class`: `authority`, `template` or `sample`. | Add the same name to `spec.discovery.redact` of production. Pin and export again. Never edit the file. |
| `limit` | `507` | The deployment holds `MIMIC_STORE_MAX_ASSETS_PER_DEPLOYMENT` live assets, or the set is larger than `MIMIC_SIDECAR_API_MAX_EGRESS`. | Wait for old assets to expire, or reset the data of the deployment. To keep more assets, increase `MIMIC_STORE_MAX_ASSETS_PER_DEPLOYMENT` (1 to 64). For a large set, increase `MIMIC_SIDECAR_API_MAX_EGRESS`. |
| `memory` | `507` | The controller cannot reserve the memory for the body. | Send the file again. If it fails again, give the controller more memory, or use a smaller set. |
| `error` | `500` | A check inside the controller failed. The controller writes no WARN. It writes one ERROR `mock asset import failed`, and the metric `result` is `error`. | Read the ERROR line (`namespace`, `deployment`, `asset`). Send the file again. If it fails again, report it with the line. |
| `unavailable` | `503` | Valkey is not available. | Check Valkey (see [Operations](Operations)), then send again. |

The reasons of an export refusal are in the WARN `mock asset export refused`. `not_synced` and
`redaction` are the common ones.

## Limits

- **Personal data.** The file holds production samples. Redaction can miss personal data. A stored
  gRPC message keeps field numbers only, so no name rule reaches its fields. Do not put the file in
  a repository that others can read.
- **No protection at rest.** mimic does not encrypt the file, and cannot delete it. Delete it
  yourself when the import is done.
- **The source is a claim.** The controller checks the form of `source`, not its truth. The digest
  proves the content, not the origin.
- **A late redaction name.** A name that you add to `spec.discovery.redact` of dev after an import
  does not reach the imported asset. Reset the data of the deployment (see
  [Operations](Operations#valkey)), and import a new file.
- **Who can import.** With import on, anyone allowed `pods/portforward` to the dev controller can
  store an asset with any content, for a deployment that accepts imports. The asset changes no
  traffic until a user of that namespace sets `spec.mock.asset`.
- **Who decides.** Whoever can edit a `MimicWorkload` decides if import can write the assets of its
  deployment.
- **One import at a time.** A controller pod reads one import body at a time. One user can hold the
  permit until the total deadline. Each other import on that pod gets `503` `busy`.
- **Memory.** An import holds about four times the body cap in memory during the check and the
  write.
- **Production stays closed.** Keep import off in production. Do not set `spec.mock.assetImport`
  there.

The reference is the spec: §7.5 (the routes and the checks), §11.1 (the accepted limits) and the
threat `T-14` of the [threat model](https://github.com/Thaliph/mock-server/blob/main/docs/security/THREAT_MODEL.md).
