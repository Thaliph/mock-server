#!/usr/bin/env bash
# #273: the images that the chart and CI use outside the product images are the ones pinned in
# images/Dockerfile, which Dependabot updates. Fails when an image of values.yaml or the kind node image
# of ci.yml differs from its stage there, so a bump of images/Dockerfile must be carried into both places
# (the e2e script reads images/Dockerfile directly). The Valkey image is the published one (#570).
set -euo pipefail
cd "$(dirname "$0")/.."
fail_rte25() { echo "rte_25: $*" >&2; exit 1; }

valkey_chart=$(yq '.valkey.image.repository + ":" + .valkey.image.tag + "@" + .valkey.image.digest' deploy/helm/mimic/values.yaml)
# #570: the Valkey image of the chart is the image that the project publishes (workflow publish-valkey),
# pinned by the digest of its index. The upstream pin in images/valkey/Dockerfile is its base, not the chart's image.
if [[ ! $valkey_chart =~ ^ghcr\.io/thaliph/mimic-valkey:[0-9]{8}-[0-9a-f]{7}@sha256:[0-9a-f]{64}$ ]]; then
  echo "values.yaml valkey.image is $valkey_chart, not ghcr.io/thaliph/mimic-valkey:<date>-<commit>@sha256:<digest>" >&2
  exit 1
fi

exporter_chart=$(yq '.valkey.metrics.image.repository + ":" + .valkey.metrics.image.tag + "@" + .valkey.metrics.image.digest' deploy/helm/mimic/values.yaml)
exporter_pin=$(scripts/pinned-image.sh redis-exporter)
if [ "$exporter_chart" != "$exporter_pin" ]; then
  echo "values.yaml valkey.metrics.image is $exporter_chart, images/Dockerfile says $exporter_pin" >&2
  exit 1
fi

# #379 (MON-15): the bundled Prometheus image of the chart (monitoring.prometheus.image) is the stage prometheus.
prometheus_chart=$(yq '.monitoring.prometheus.image.repository + ":" + .monitoring.prometheus.image.tag + "@" + .monitoring.prometheus.image.digest' deploy/helm/mimic/values.yaml)
prometheus_pin=$(scripts/pinned-image.sh prometheus)
if [ "$prometheus_chart" != "$prometheus_pin" ]; then
  echo "values.yaml monitoring.prometheus.image is $prometheus_chart, images/Dockerfile says $prometheus_pin" >&2
  exit 1
fi

# #379 (MON-15): the bundled Grafana and its dashboard sidecar (monitoring.grafana.image, monitoring.grafana.sidecarImage).
grafana_chart=$(yq '.monitoring.grafana.image.repository + ":" + .monitoring.grafana.image.tag + "@" + .monitoring.grafana.image.digest' deploy/helm/mimic/values.yaml)
grafana_pin=$(scripts/pinned-image.sh grafana)
if [ "$grafana_chart" != "$grafana_pin" ]; then
  echo "values.yaml monitoring.grafana.image is $grafana_chart, images/Dockerfile says $grafana_pin" >&2
  exit 1
fi

sidecar_chart=$(yq '.monitoring.grafana.sidecarImage.repository + ":" + .monitoring.grafana.sidecarImage.tag + "@" + .monitoring.grafana.sidecarImage.digest' deploy/helm/mimic/values.yaml)
sidecar_pin=$(scripts/pinned-image.sh k8s-sidecar)
if [ "$sidecar_chart" != "$sidecar_pin" ]; then
  echo "values.yaml monitoring.grafana.sidecarImage is $sidecar_chart, images/Dockerfile says $sidecar_pin" >&2
  exit 1
fi

kind_pin=$(scripts/pinned-image.sh kind-node)
if ! grep -qF "node_image: $kind_pin" .github/workflows/ci.yml; then
  echo "ci.yml does not use the kind node image of images/Dockerfile: $kind_pin" >&2
  exit 1
fi
ci_e2e_matrix=$(yq -o=json '.jobs.e2e.strategy.matrix' .github/workflows/ci.yml | jq -S .)
release_e2e_matrix=$(yq -o=json '.jobs.e2e.strategy.matrix' .github/workflows/release.yml | jq -S .)
if [ "$ci_e2e_matrix" != "$release_e2e_matrix" ]; then
  echo "release.yml e2e matrix differs from ci.yml (REL-06):" >&2
  diff -u <(printf '%s\n' "$ci_e2e_matrix") <(printf '%s\n' "$release_e2e_matrix") >&2 || true
  exit 1
fi

# GRP-28: the Python packages of the e2e gRPC image are pinned by version and sha256 (pip --require-hashes).
# TRC-06: the same for the OpenTelemetry image.
for req in scripts/e2e/apps/grpc-requirements.txt scripts/e2e/apps/otel-requirements.txt; do
if ! grep -qx 'grpcio==.*' <(sed -n 's/ *\\$//p' "$req" | grep -v '^#' | grep -v '^ *--hash'); then
  echo "$req does not pin grpcio by version" >&2
  exit 1
fi
if [ "$(grep -c '^[a-z].*==' "$req")" != "$(grep -c '^[a-z].*==.*\\$' "$req")" ] || ! grep -q -- '--hash=sha256:[0-9a-f]\{64\}' "$req"; then
  echo "$req: every requirement must be pinned with its --hash=sha256" >&2
  exit 1
fi
done

# RTE-25 (#447): the Gateway API standard manifest of the e2e script is pinned once (version, URL and SHA-256),
# and the version, URL and digest agree with the spec (§2 and the RTE-25 row) and, once it names them, the wiki.
e2e=scripts/e2e.sh
[[ $(grep -c '^gw_version=' "$e2e") == 1 && $(grep -c '^gw_sha256=' "$e2e") == 1 ]] \
  || fail_rte25 "$e2e: the Gateway API version and digest are not pinned once"
gw_version=$(sed -n 's/^gw_version=//p' "$e2e")
gw_sha256=$(sed -n 's/^gw_sha256=//p' "$e2e")
[[ $gw_version == v1.7.0 ]] || fail_rte25 "$e2e: the Gateway API version is $gw_version, not v1.7.0"
[[ $gw_sha256 =~ ^[0-9a-f]{64}$ ]] || fail_rte25 "$e2e: the Gateway API digest is not 64 hex digits"
grep -qF '"https://github.com/kubernetes-sigs/gateway-api/releases/download/$gw_version/standard-install.yaml"' "$e2e" \
  || fail_rte25 "$e2e: the Gateway API manifest is not downloaded from its release URL"
spec_version=$(grep -o 'tested with \*\*v[0-9.]*\*\*' docs/SPEC.md | head -1 | grep -o 'v[0-9.]*')
[[ $spec_version == "$gw_version" ]] || fail_rte25 "docs/SPEC.md §2 names $spec_version, $e2e pins $gw_version"
spec_sha256=$(grep '^| RTE-25 ' docs/SPEC.md | grep -o '[0-9a-f]\{64\}' | head -1)
[[ $spec_sha256 == "$gw_sha256" ]] || fail_rte25 "the RTE-25 row of docs/SPEC.md names $spec_sha256, $e2e pins $gw_sha256"
if grep -q 'Gateway API (optional)' docs/wiki/Install.md; then
  wiki_version=$(grep -o 'v[0-9]\.[0-9.]*' <(sed -n '/Gateway API (optional)/,/^## /p' docs/wiki/Install.md) | head -1)
  [[ $wiki_version == "$gw_version" ]] || fail_rte25 "docs/wiki/Install.md names $wiki_version, $e2e pins $gw_version"
fi
echo "rte_25: the Gateway API manifest is pinned once at $gw_version with its SHA-256, the same in the spec and the wiki"

# ADM-68 (#455): the KEDA images of deploy/autoscaling/keda-values.yaml are the stages keda, keda-metrics-apiserver and
# keda-admission-webhooks, by tag and digest; the chart archive SHA-256 is the same in the values header, the check
# script and the spec.
keda_values=deploy/autoscaling/keda-values.yaml
for pair in keda:keda keda-metrics-apiserver:metricsApiServer keda-admission-webhooks:webhooks; do
  stage=${pair%%:*}; key=${pair##*:}
  keda_chart=$(yq ".image.$key.registry + \"/\" + .image.$key.repository + \":\" + .image.$key.tag" "$keda_values")
  keda_pin=$(scripts/pinned-image.sh "$stage")
  if [ "$keda_chart" != "$keda_pin" ]; then
    echo "$keda_values image.$key is $keda_chart, images/Dockerfile says $keda_pin" >&2
    exit 1
  fi
done
read -r keda_version keda_sha < <(scripts/keda-chart.sh --pin)
[[ $keda_sha =~ ^[0-9a-f]{64}$ ]] || { echo "scripts/keda-chart.sh does not pin the keda chart archive by SHA-256" >&2; exit 1; }
grep -qF "$keda_sha  keda-$keda_version.tgz" "$keda_values" || { echo "$keda_values does not give the archive SHA-256 of scripts/keda-chart.sh" >&2; exit 1; }
grep -qF "$keda_sha" docs/SPEC.md || { echo "docs/SPEC.md does not name the keda archive SHA-256 of scripts/keda-chart.sh" >&2; exit 1; }
# ADM-70: the e2e-autoscaling job runs on the kind-node-keda stage, which is Kubernetes 1.36 at most (KEDA 2.21 supports 1.34 to 1.36),
# and the script defaults to it.
keda_node=$(scripts/pinned-image.sh kind-node-keda)
[[ $keda_node == kindest/node:v1.3[4-6].* ]] || { echo "kind-node-keda is $keda_node, not a Kubernetes 1.34 to 1.36 node" >&2; exit 1; }
job_node=$(yq '.jobs.e2e-autoscaling.steps[] | select(.uses | test("^helm/kind-action@")) | .with.node_image' .github/workflows/ci.yml)
[[ $job_node == "$keda_node" ]] || { echo "the e2e-autoscaling job uses '$job_node', images/Dockerfile says $keda_node" >&2; exit 1; }
grep -qF 'pinned-image.sh kind-node-keda' scripts/e2e-autoscaling.sh || { echo "scripts/e2e-autoscaling.sh does not default to the kind-node-keda stage" >&2; exit 1; }
echo "pins: the KEDA images match images/Dockerfile; the keda chart archive SHA-256 is the same in scripts/keda-chart.sh, the values and the spec; the e2e-autoscaling node is kind-node-keda"

echo "pins: the e2e gRPC requirements are hashed; the Valkey image is the published digest, the Valkey exporter image, the Prometheus and Grafana images and the kind node image match images/Dockerfile"

# DCP-19 (#585): the Docker Compose example has the Valkey image of the chart, and each image that is not of mimic by digest.
example=$(sed -n 's/^ *image: //p' examples/docker-compose/*.yaml)
[ "$(grep -c mimic-valkey <<<"$example")" = 1 ] && grep -qxF "$valkey_chart" <<<"$example" \
  || { echo "examples/docker-compose does not use the Valkey image of values.yaml: $valkey_chart" >&2; exit 1; }
if grep -vE '@sha256:[0-9a-f]{64}$|^\$\{MIMIC_(INIT_)?IMAGE:-' <<<"$example" >&2; then
  echo "examples/docker-compose: the images above are not pinned by digest" >&2
  exit 1
fi
echo "dcp_19: the images of examples/docker-compose are pinned, and its Valkey image is the one of the chart"

# DCP-25 (#1026): the optional monitoring of the example has the Prometheus and Grafana images of the chart.
monitoring=$(sed -n 's/^ *image: //p' examples/docker-compose/compose.mimic-monitoring.yaml | sort)
[[ $monitoring == "$(printf '%s\n' "$prometheus_pin" "$grafana_pin" | sort)" ]] \
  || { echo "examples/docker-compose/compose.mimic-monitoring.yaml does not use the images $prometheus_pin and $grafana_pin" >&2; exit 1; }
echo "dcp_25: the monitoring images of examples/docker-compose are those of the chart"
