# Production checks

Use the production checker before an install or upgrade of mimic on a shared cluster.
The checker renders the chart locally and reads prerequisites from one Kubernetes context.
It uses the Kubernetes server version and the available Prometheus Operator APIs for the render.

## Run the check

Use Python 3, Helm 3, `kubectl`, and Mike Farah `yq` v4. Use a local chart directory or archive.
Prepare the site values from [Production install](Install#production-install).
Use the same chart and values for the check and the Helm operation.

Give the Kubernetes identity permission to read these objects:

- Kubernetes server version.
- Prometheus Operator CRDs and the CRDs in the mimic chart.
- PriorityClasses for the controller and Valkey.
- The named StorageClass, or the list of StorageClasses if Valkey selects the default.
- The Valkey StatefulSet in the release namespace.

Run the command from the root of the checkout. Replace `shared-example` with the context of the target cluster.
Replace `site-values.yaml` with the values file for your site.

```sh
python3 -I scripts/check-production.py \
  --context shared-example --namespace mimic-system --release mimic \
  --chart deploy/helm/mimic \
  --values deploy/helm/mimic/values-production.yaml --values site-values.yaml \
  --format json
```

Helm applies the values files in the order of the arguments. The last file can replace values from the first file.
Use `--format text` for a terminal report. This is the default.

| Exit code | Result | Meaning |
|---|---|---|
| `0` | `ready` | The prerequisites in the report passed. |
| `1` | `blocked` | The check found a blocker. Use the remediation in the report. |
| `2` | `incomplete` | The input is invalid, or the checker could not complete a read or render. |

A forbidden read gives `incomplete`. If a read succeeds and the object is absent, the check uses that absence.

## Read the report

This JSON excerpt uses a synthetic cluster. The full report has a result for each check.

```json
{
  "checks": [
    {
      "class": "fixture-storage",
      "desired_data_claims": 3,
      "id": "storage",
      "message": "The Valkey data claim selects a StorageClass.",
      "size": "8Gi",
      "source": "default",
      "status": "passed"
    }
  ],
  "result": "ready"
}
```

The report gives the server version, priority classes, effective storage, monitor requirements, resource requests,
image digests, and the Helm owner of existing chart CRDs that match the release.
The storage check requires Valkey persistence and a class for dynamic provisioning.
A cluster that uses pre-provisioned volumes needs a separate storage check.
For an upgrade, the check compares the size and storage class in the installed Valkey data claim template.
Keep the class setting unchanged, even if an explicit class would match the cluster default.
The production check expects both Prometheus Operator monitor types.
The check gives a blocker if a monitor type is disabled or its CRD does not serve the established `v1` API.

The checker omits Secret manifests, kubeconfig data, host identity, source CIDRs, and raw command errors.
Before you share a report, replace internal class and release names with neutral names.

## Check kind host prerequisites

Add `--kind-runtime docker` or `--kind-runtime podman` to the same command.
The Docker check reads the cgroup version and driver. Rootless Docker uses cgroup v2 with systemd delegation for kind.
The Podman check reads the effective UID and GID maps. Rootless Podman needs subordinate UID and GID ranges for kind.
Use an active kind test to confirm that the host provides the required features.

## Limits and removal

Active tests must verify CNI NetworkPolicy enforcement, actual pod injection, and topology.
Use a new pod to verify injection. The webhook fails open, so a pod can start without a sidecar.
Read the [beta limits](Home#release-status) and the [install requirements](Install#requirements) before an install.
The checker supports the production overlay with the optional Gateway disabled.
For a Gateway install, follow the [Gateway prerequisites](Gateway).

For the immutable Valkey service name or pod policy, see [Upgrade from single Valkey to Valkey HA](Operations#upgrade-from-single-valkey-to-valkey-ha).
For a Valkey storage change, see [Upgrade](Install#upgrade).
The checker uses read-only Kubernetes API operations. To remove an installed release, follow [Uninstall](Install#uninstall).
