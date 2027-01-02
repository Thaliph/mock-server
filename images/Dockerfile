# Digest pins of the images that the chart's default and the end-to-end tests use, outside the product
# Dockerfile (#273). Dependabot (docker ecosystem, directory /images) updates every FROM line; this
# file is never built. Each stage name is the key that scripts read:
#   scripts/pinned-image.sh <stage>   prints the pinned reference (scripts/e2e.sh uses it)
#   scripts/check-pins.sh             checks that values.yaml and ci.yml carry the same references
# Changing a digest here is the only way to change these images. The CI job `chart-images` scans the images that the chart
# installs (redis-exporter, prometheus, grafana, k8s-sidecar), with the exceptions of images/trivyignore.yaml (#1022).

# Valkey exporter (#378): the chart's valkey.metrics image (deploy/helm/mimic/values.yaml), v1.100.0 published 2026-12-13.
FROM docker.io/oliver006/redis_exporter:v1.100.0@sha256:726d1dfe7f19aba7118541081a4991e367f6e6fda012756ab3cea3a3a9852ea9 AS redis-exporter

# Bundled Prometheus (#379, spec §10.7): the chart's monitoring.prometheus.image, v3.17.0 published 2026-12-11
# (GitHub release), outside the 14-day cooldown.
FROM quay.io/prometheus/prometheus:v3.17.0@sha256:6f3b8b7ead4fb2d146b89503b5d244ee51dfa58316badee0fabbbca78c141438 AS prometheus

# Bundled Grafana (#379, spec §10.7): the chart's monitoring.grafana.image, v13.3.3 built 2026-12-07 (image
# config), outside the 14-day cooldown.
FROM docker.io/grafana/grafana:13.3.3-distroless@sha256:e4466e781be0f09ba040cf51b5d0c40e7eda18ba3680f3f296e76ff3fd8ca41d AS grafana

# Dashboard sidecar of the bundled Grafana (#379): the chart's monitoring.grafana.sidecarImage, 2.20.1 (fixes
# CVE-2026-154739, CVE-2026-154740, and the 14 prior k8s-sidecar 2.14.3 CVEs; supersedes #1064).
FROM quay.io/kiwigrid/k8s-sidecar:2.20.1@sha256:3260acaa04490c2dcab11f08040cf4267ee7212a4320d8e86f608ee51078ca42 AS k8s-sidecar

# Valkey: the stage `valkey` is in images/valkey/Dockerfile (#570), which CI builds, scans and publishes.

# kind node image of the Kubernetes floor of the e2e matrix (.github/workflows/ci.yml).
FROM kindest/node:v1.33.12@sha256:3f5c8443c620245e4d355cfe09e96a91ead32ceaa569d3f1ca9edf0cb2fe2ff4 AS kind-node

# e2e: the application image of the scenarios (Python with a shell).
FROM docker.io/library/python:3.15-alpine@sha256:0f9552bb28711333da16915ec146f5e6bb44a7fdac9ced15dc17c2e0206346dd AS e2e-app

# e2e: base images of the clients, with the e2e CA added to their trust store.
FROM curlimages/curl:8.23.0@sha256:3fb7e13e5d179a845c97d78204f3f1064d1907037f26a3ebf91710571151fd93 AS e2e-curl
FROM python:3.13-slim@sha256:168d3a5d10f2152f8e8d77b6843ac82c22a846cfefeef7afdf9aa630404e82a7 AS e2e-python
FROM node:22-slim@sha256:4b150b48b4116e2a22f2c39cc27025fbf4f153e2078fd3b14d159fdb5c7279da AS e2e-node
FROM eclipse-temurin:21-jdk@sha256:ebfbb18d11ff163ee83b21258acf12248af48d22a0fdfdc68fa1a1516c05976a AS e2e-jdk

# e2e: headless Chromium of the UI check (UI-12, scripts/e2e/ui_browser.py). The digest is the multi-arch index
# of the pinned tag. Dependabot proposes later releases after its cooldown.
FROM docker.io/chromedp/headless-shell:160.0.8171.0@sha256:e2d2e25553d187f044dae3828e0b85c6049599b8bbb432b7516540454514865c AS e2e-chromium

# Benchmarks (#436, scripts/bench.sh): fortio v1.76.0, the load generator and the echo server of the baseline, published
# 2026-10-11 (GitHub release), outside the 14-day cooldown.
FROM docker.io/fortio/fortio:1.77.0@sha256:516a4d9369652532ce85c1a7bb7893478fb8deb8f984df01d0a7cd7bcc3afeec AS fortio

# KEDA 2.21.1 (#455, spec §10.7 "Autoscaling on the admission contract"): the images of deploy/autoscaling/keda-values.yaml,
# published 2026-11-15 (inside the 14-day cooldown until 2026-11-30; the PR merges on or after that date).
FROM ghcr.io/kedacore/keda:2.21.1@sha256:d09d92c0a310e3057a3c54df387b99abf2bf31352218dbe1adcb00e807886488 AS keda
FROM ghcr.io/kedacore/keda-metrics-apiserver:2.21.1@sha256:747e376b3e80dc4f72bf4f7043f47cc4cdb56f34b1aed9531789f474996e1c84 AS keda-metrics-apiserver
FROM ghcr.io/kedacore/keda-admission-webhooks:2.21.1@sha256:5f4b0b0f7831b9f53738be85e99449a1747a5effa970305fe602455ab0f4fcd3 AS keda-admission-webhooks

# kind node image of the e2e-autoscaling job (#455, ADM-70): the newest Kubernetes minor that KEDA 2.21 supports (1.34 to
# 1.36). kind's own default is newer. A KEDA bump moves this stage with it.
FROM kindest/node:v1.36.4@sha256:099e049362a1526b2db71494e1947aae99bd16290d7c895f2b7ea312e3cbfaed AS kind-node-keda
