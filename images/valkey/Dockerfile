# The Valkey image of the chart (#570): the pinned upstream image with its Alpine packages upgraded, so that a
# fixed CVE of OpenSSL or busybox does not wait for an upstream rebuild. Nothing else changes: the user, the
# entrypoint, the volumes and the command are the upstream ones.
# The FROM line is the pin that scripts/pinned-image.sh valkey reads, and Dependabot (docker ecosystem,
# directory /images/valkey) updates it. CI builds and scans this image; the workflow publish-valkey publishes it
# to ghcr.io/thaliph/mimic-valkey.
FROM docker.io/valkey/valkey:9.1-alpine@sha256:bf09d58e96d6b4524a15396b65b242bbe18beebbcc15a04d8ee75ddac62fae0b AS valkey

RUN apk upgrade --no-cache
