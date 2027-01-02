# syntax=docker/dockerfile:1
# The container `vm` of scripts/e2e-vm.sh (spec §12.50, VM-13, VM-14): mimic-sidecar and mimic-init of the release
# archive, nftables and a Python app. A second container of it plays the metadata service. Test only, never published.
# The build context holds the two binaries (./Dockerfile, --target external). BASE_IMAGE is a pin of images/Dockerfile.
ARG BASE_IMAGE

FROM ${BASE_IMAGE}
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl iproute2 nftables procps \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 1337 --no-create-home mimic \
    && useradd --system --uid 2000 --no-create-home app \
    && install -d -o mimic -m 0755 /var/lib/mimic \
    && install -d -m 0755 /etc/mimic /var/log/mimic
COPY mimic-sidecar mimic-init /usr/local/bin/
