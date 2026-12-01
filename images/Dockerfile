# Digest pins of the images that the chart's default and the end-to-end tests use, outside the product
# Dockerfile (#273). Dependabot (docker ecosystem, directory /images) updates every FROM line; this
# file is never built. Each stage name is the key that scripts read:
#   scripts/pinned-image.sh <stage>   prints the pinned reference (scripts/e2e.sh uses it)
#   scripts/check-pins.sh             checks that values.yaml and ci.yml carry the same references
# Changing a digest here is the only way to change these images.

# Valkey exporter (#378): the chart's valkey.metrics image (deploy/helm/mimic/values.yaml), v1.95.0 published 2026-10-21.
FROM docker.io/oliver006/redis_exporter:v1.97.0@sha256:f5f903fbe77571d455ede0453b084d6840bc62fc105efac001034421cab83b99 AS redis-exporter

# Bundled Prometheus (#379, spec §10.7): the chart's monitoring.prometheus.image, v3.15.1 published 2026-10-21
# (GitHub release), outside the 14-day cooldown.
FROM quay.io/prometheus/prometheus:v3.16.0@sha256:9332054523223e2ddc18d8101799d54a4a8d823b030c53216f063a6c117773cd AS prometheus

# Bundled Grafana (#379, spec §10.7): the chart's monitoring.grafana.image, v13.2.4 published 2026-10-13 (GitHub
# release), outside the 14-day cooldown.
FROM docker.io/grafana/grafana:13.3.1-distroless@sha256:54e297ac67e2b72572f926892f4e06074dc4f79f2a56ed9a9ca9a88a46f28733 AS grafana

# Dashboard sidecar of the bundled Grafana (#379): the chart's monitoring.grafana.sidecarImage, 2.14.1 published
# 2026-10-08 (GitHub release), outside the 14-day cooldown.
FROM quay.io/kiwigrid/k8s-sidecar:2.14.1@sha256:092dbe0c335fba9af414a27630ca68f34df6185784fa847d9954187e69dbfdd7 AS k8s-sidecar

# Valkey: the chart's default (deploy/helm/mimic/values.yaml, valkey.image), also scanned by Trivy in CI.
FROM docker.io/valkey/valkey:9.1-alpine@sha256:bf09d58e96d6b4524a15396b65b242bbe18beebbcc15a04d8ee75ddac62fae0b AS valkey

# kind node image of the Kubernetes floor of the e2e matrix (.github/workflows/ci.yml).
FROM kindest/node:v1.33.12@sha256:3f5c8443c620245e4d355cfe09e96a91ead32ceaa569d3f1ca9edf0cb2fe2ff4 AS kind-node

# e2e: the application image of the scenarios (Python with a shell).
FROM docker.io/library/python:3.13-alpine@sha256:7984cf56ceaddebe4fefeb75d64000b9f45d8b77b11a09b24524da6cdc3af0c8 AS e2e-app

# e2e: base images of the clients, with the e2e CA added to their trust store.
FROM curlimages/curl:8.22.0@sha256:58adaa4e8dca9c988bae2aba4ab3434a0bb2da16bbe3f92dec39ec7785166777 AS e2e-curl
FROM python:3.13-slim@sha256:2d44738ebf4ce5f63b9d9ea871e9c7cfdc0426f7b0c97cac915fd88ded1d86bb AS e2e-python
FROM node:22-slim@sha256:4b150b48b4116e2a22f2c39cc27025fbf4f153e2078fd3b14d159fdb5c7279da AS e2e-node
FROM eclipse-temurin:21-jdk@sha256:ebfbb18d11ff163ee83b21258acf12248af48d22a0fdfdc68fa1a1516c05976a AS e2e-jdk

# e2e: headless Chromium of the UI check (UI-12, scripts/e2e/ui_browser.py). The digest is the multi-arch index
# of the pinned tag. Dependabot proposes later releases after its cooldown.
FROM docker.io/chromedp/headless-shell:159.0.8130.0@sha256:5e1207c6b0034b96bd7aa4e933f2634a346d5c9e04e17f2b2569aabdaea16e9a AS e2e-chromium

# Benchmarks (#436, scripts/bench.sh): fortio v1.76.0, the load generator and the echo server of the baseline, published
# 2026-10-11 (GitHub release), outside the 14-day cooldown.
FROM docker.io/fortio/fortio:1.76.0@sha256:3dd31ddeb4f962a1dae8cc2a0bce62c408ac830c8435bbea51b1e0fd4c8f7181 AS fortio

# KEDA 2.21.1 (#455, spec §10.7 "Autoscaling on the admission contract"): the images of deploy/autoscaling/keda-values.yaml,
# published 2026-11-15 (inside the 14-day cooldown until 2026-11-30; the PR merges on or after that date).
FROM ghcr.io/kedacore/keda:2.21.1@sha256:d09d92c0a310e3057a3c54df387b99abf2bf31352218dbe1adcb00e807886488 AS keda
FROM ghcr.io/kedacore/keda-metrics-apiserver:2.21.1@sha256:747e376b3e80dc4f72bf4f7043f47cc4cdb56f34b1aed9531789f474996e1c84 AS keda-metrics-apiserver
FROM ghcr.io/kedacore/keda-admission-webhooks:2.21.1@sha256:5f4b0b0f7831b9f53738be85e99449a1747a5effa970305fe602455ab0f4fcd3 AS keda-admission-webhooks

# kind node image of the e2e-autoscaling job (#455, ADM-70): the newest Kubernetes minor that KEDA 2.21 supports (1.34 to
# 1.36). kind's own default is newer. A KEDA bump moves this stage with it.
FROM kindest/node:v1.36.4@sha256:099e049362a1526b2db71494e1947aae99bd16290d7c895f2b7ea312e3cbfaed AS kind-node-keda
