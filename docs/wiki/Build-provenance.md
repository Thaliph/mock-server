# Build provenance

Use `scripts/check-mimic-images.py` to compare a Kubernetes install with one expected build.
The report covers the controller and the injected containers of one selected workload.
The version string and the Helm revision can stay the same when the image changes.
A reference with a tag and a digest selects the digest.

This check is for Kubernetes. For the other install paths, see [Docker Compose](Docker-Compose)
and [VM](VM). The beta has no mesh mTLS. See [Mesh TLS](Mesh#what-is-coming) for the status of that feature.

## Verify the images before a rollout

1. Get the full commit SHA and the two image index digests from the trusted build record.
2. For a signed release, follow [Verify the release](Install#verify-the-release). Verify both
   immutable references, `mimic@sha256:…` and `mimic-init@sha256:…`, with the expected signing identity.
3. Inspect each verified index by digest with `docker buildx imagetools inspect <ref>`. Record the
   runnable platform manifests. An attestation manifest can also appear in the index.
4. Check the `image.digest` and `inject.initImage.digest` pins for the intended install against those
   two index digests. Check the overlay and any overrides that you plan to use.
5. Save the commit, the two image identities and their explicit mappings in `expected.json`.

Use a record from a build or release process that you trust. A digest identifies image content.
The build record links that content to a commit. Keep the two links on record even when the version
is the same. The script compares evidence against the manifest that you supply. Verify its source
before you use it.

The `platform_digests` object maps each platform to its image manifest digest within the index.
`runtime_ids` is an optional list of bare SHA-256 IDs from a trusted record for that image.
For example, the runtime can report the ID of the image configuration. Record this ID only after
verified image metadata links it to the image. Keep the list empty if you have no such mapping.

This example uses synthetic digests and a synthetic commit. Replace them with verified data.

```json
{
  "commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "images": {
    "mimic": {
      "repository": "ghcr.io/thaliph/mimic",
      "index_digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
      "platform_digests": {
        "linux/amd64": "sha256:2222222222222222222222222222222222222222222222222222222222222222"
      }
    },
    "mimic-init": {
      "repository": "ghcr.io/thaliph/mimic-init",
      "index_digest": "sha256:5555555555555555555555555555555555555555555555555555555555555555",
      "platform_digests": {
        "linux/amd64": "sha256:6666666666666666666666666666666666666666666666666666666666666666"
      }
    }
  }
}
```

## Check the live release

Run this command from the repository root with Python 3.10 or later and `kubectl`.
Use a context and namespace that you intend to inspect.

```sh
python3 -I scripts/check-mimic-images.py --expected expected.json \
  --context test-cluster --namespace mimic-system --release mimic \
  --workload-namespace demo --workload-selector app=demo
```

Use a stable `key=value` label selector for every pod of one workload. You can use a comma between
label requirements. Include pods from every revision and pods without injection. Repeat the check
for other workloads in scope. The report covers the selected pods. A selector that omits pods can
hide old or uninjected pods.

The account needs `get` on the release controller Deployment and `list` on pods in the controller
and workload namespaces. The controller pod query uses the chart's release and controller labels.
The script projects the controller image and the two literal injector image settings from the
Deployment. It also projects selected pod fields for the comparison. The script sends read-only
queries and suppresses raw `kubectl` output and diagnostic messages. Reads have size and time limits.

## Read the result

- Exit `0` means the checked image identities match the trusted build manifest.
- Exit `1` means a mismatch or mixed revisions. A mismatch takes priority over missing evidence.
- Exit `2` means evidence is unknown. This includes tag-only references, pending pods, missing
  runtime IDs, an incomplete mapping and denied reads.

The Deployment rows show the desired references. The pod rows show the selected runtime identities.
Pod revisions can come from Deployment, Argo Rollouts or StatefulSet labels.
In a declaration, `tag_ignored` means a digest takes precedence over the tag. A repository-qualified
runtime ID can match the trusted index or a platform digest. A bare runtime ID needs a separate
explicit mapping. If the declaration pins a platform manifest, the runtime must identify that
platform manifest. Different architectures can match the same expected index.

The controller and proxy use `mimic`. `mimic-init` uses its own image. Each `mimic-trust-N` init
uses the corresponding application image. The report checks its command and the relation between
its declared image and observed runtime ID and those of the application containers.
The proxy and trust init must each mount the full `mimic-trust` `emptyDir` volume at `/mimic`.
The report rejects subpath mounts, read-only mounts and mounts that cover the executable.
The report attributes the trust executable to the proxy build that supplies it through this volume.
This check gives image and pod-spec evidence. The files in the volume and request routing require
separate evidence.

The report omits application image names and runtime IDs, Helm values, pod environment fields and
authentication data. It also omits mount paths. It includes pod names and revisions so you can find old pods. Remove private
names before you share the report.

## Check again after a rollback

Use the manifest from the build that you restored. Run the same command with the same scope.
Find pods with a `mismatch` row or with an old revision in `groups`. A controller rollback can
leave application pods with the images that the old injector selected. Keep each workload in scope
until its selected pods show the restored identities. Use your normal workload rollout or rollback
procedure to replace pods as needed, then run the check again.

To stop using this check, remove the local copy of the script and evidence files as appropriate.
It installs no cluster resources.

## Use an offline fixture

Use `--input observation.json` in place of the live arguments. Offline mode uses the same checks.
Create an observation with `deployment`, `controller_pods` and `workload_pods`. Each pod has `name`,
`revision`, `phase` and `containers`. Use `init_containers` for native sidecars and init containers.
List app init containers in spec order. Each container has `name`, `image` and an optional `image_id`.
Use `trust_command: true` when a trust init has the exact command `[/mimic/bin/mimic-trust]`.
Set the pod's `trust_volume` to `true` when its `mimic-trust` volume is an `emptyDir`.
List all proxy and trust init `mounts`. Each mount has a `path` and a `trust_volume` flag.
Use the optional `sub_path` flag for `subPath` or `subPathExpr` and `read_only` for read-only access.

```json
{
  "deployment": {
    "controller": "ghcr.io/thaliph/mimic:example@sha256:1111111111111111111111111111111111111111111111111111111111111111",
    "proxy": "ghcr.io/thaliph/mimic@sha256:1111111111111111111111111111111111111111111111111111111111111111",
    "init": "ghcr.io/thaliph/mimic-init@sha256:5555555555555555555555555555555555555555555555555555555555555555"
  },
  "controller_pods": [{
    "name": "mimic-controller-bbdc-pod", "revision": "bbdc", "phase": "Running",
    "containers": [{
      "name": "controller",
      "image": "ghcr.io/thaliph/mimic@sha256:1111111111111111111111111111111111111111111111111111111111111111",
      "image_id": "docker-pullable://ghcr.io/thaliph/mimic@sha256:2222222222222222222222222222222222222222222222222222222222222222"
    }]
  }],
  "workload_pods": [{
    "name": "app-ffbb-pod", "revision": "ffbb", "phase": "Running",
    "trust_volume": true,
    "containers": [{
      "name": "app", "image": "registry.example/app:1",
      "image_id": "containerd://sha256:7777777777777777777777777777777777777777777777777777777777777777"
    }],
    "init_containers": [{
      "name": "mimic-init",
      "image": "ghcr.io/thaliph/mimic-init@sha256:5555555555555555555555555555555555555555555555555555555555555555",
      "image_id": "ghcr.io/thaliph/mimic-init@sha256:6666666666666666666666666666666666666666666666666666666666666666"
    }, {
      "name": "mimic-sidecar",
      "mounts": [{"trust_volume": true, "path": "/mimic"}],
      "image": "ghcr.io/thaliph/mimic@sha256:1111111111111111111111111111111111111111111111111111111111111111",
      "image_id": "ghcr.io/thaliph/mimic@sha256:2222222222222222222222222222222222222222222222222222222222222222"
    }, {
      "name": "mimic-trust-0", "image": "registry.example/app:1", "trust_command": true,
      "mounts": [{"trust_volume": true, "path": "/mimic"}],
      "image_id": "containerd://sha256:7777777777777777777777777777777777777777777777777777777777777777"
    }]
  }]
}
```

```sh
python3 -I scripts/check-mimic-images.py --input observation.json --expected expected.json
```

These two examples together return `0`. Change the digest in the declared `mimic-init` image of
`app-ffbb-pod` to another valid SHA-256 digest. The report returns `1` with `unexpected_digest`.
