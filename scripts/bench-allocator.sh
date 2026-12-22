#!/usr/bin/env bash
# The musl allocator against glibc (spec §11.1, decision 9 of §12.50, #586): the static sidecar of
# the VM release archive (musl, its default allocator) against the sidecar of the image (glibc).
# Run by hand, one run at a time, on a quiet machine; not a CI job. Docker only, no cluster.
#
#   scripts/bench-allocator.sh <out dir>
#
# 1. Proxy: in a container that plays the VM (NET_ADMIN only), mimic-init with the target host
#    redirects the outbound TCP of UID 2000 to the sidecar (UID 1337, mode discovery). fortio, as
#    UID 2000, calls a fortio server in a second container. Per variant and round: a run at RATE rps
#    (latency) and a run at the highest rate (throughput), then the RSS (VmRSS, VmHWM) of the sidecar.
#    A run as UID 0 (not redirected) gives the plain path. The variants alternate in each round.
# 2. Pure code: the criterion benches of mimic-core (mesh_view, mesh_route, mesh_lb, mesh_admission),
#    built for the gnu and the musl target in the same container.
#
# Environment (defaults in brackets): ROUNDS [5], RATE [200], DURATION [20s], CONNECTIONS [8],
# CPUS [2] (CPUs of the VM container), CRITERION [1] (0 skips part 2).
# Output: <out dir>/proxy-<variant>-<round>-<rate>.json (fortio), rss-<variant>-<round>.txt,
# metrics-<variant>-<round>.txt, criterion-<target>.txt (the cargo bench output) and summary.md.
set -euo pipefail
cd "$(dirname "$0")/.."
out=${1:?usage: scripts/bench-allocator.sh <out dir>}
ROUNDS=${ROUNDS:-5} RATE=${RATE:-200} DURATION=${DURATION:-20s} CONNECTIONS=${CONNECTIONS:-8}
CPUS=${CPUS:-2} CRITERION=${CRITERION:-1}
rust_image=$(sed -n 's/^ARG RUST_IMAGE=//p' Dockerfile)
fortio_image=$(sed -n 's/^FROM \(docker.io\/fortio\/fortio:[^ ]*\) AS fortio$/\1/p' images/Dockerfile)
[[ -n $rust_image && -n $fortio_image ]] || { echo "no pinned rust or fortio image" >&2; exit 2; }
mkdir -p "$out"
tag=mimic-bench-allocator:$$
net=mimic-bench-allocator-$$
work=$(mktemp -d)
cleanup() {
  docker rm -f "$net-vm" "$net-backend" >/dev/null 2>&1 || true
  docker network rm "$net" >/dev/null 2>&1 || true
  docker image rm -f "$tag" >/dev/null 2>&1 || true
  # The criterion target directory is written by root in the container.
  [[ -d $work/target ]] && docker run --rm -v "$work:/w" "$rust_image" rm -rf /w/target
  rm -rf "$work"
}
trap cleanup EXIT

# The two sidecars: glibc from the image build (stage app), musl from the archive build (stage external).
docker buildx build --target app --load -t "$tag-glibc" .
cid=$(docker create "$tag-glibc")
docker cp "$cid:/usr/local/bin/mimic-sidecar" "$work/sidecar-glibc"
docker rm "$cid" >/dev/null
docker image rm -f "$tag-glibc" >/dev/null
docker buildx build --target external --output "type=local,dest=$work/musl" .
cp "$work/musl/mimic-sidecar" "$work/sidecar-musl"
cp "$work/musl/mimic-init" "$work/mimic-init"

# The VM: the Debian of the rust image (the glibc of the image is Debian 13 too), nft and fortio.
cat > "$work/Dockerfile" <<EOF
FROM $fortio_image AS fortio
FROM $rust_image
RUN apt-get update && apt-get install -y --no-install-recommends nftables && rm -rf /var/lib/apt/lists/*
COPY --from=fortio /usr/bin/fortio /usr/local/bin/fortio
COPY sidecar-glibc sidecar-musl mimic-init /usr/local/bin/
EOF
docker build -q -t "$tag" "$work" >/dev/null
docker network create "$net" >/dev/null
docker run -d --name "$net-backend" --network "$net" "$fortio_image" server -http-port 8080 >/dev/null
docker run -d --name "$net-vm" --network "$net" --cpus "$CPUS" --cap-add NET_ADMIN \
  -e MIMIC_REDIRECT_TARGET=host -e MIMIC_APP_UIDS=2000 -e MIMIC_PROXY_UID=1337 \
  --entrypoint sleep "$tag" infinity >/dev/null
vm() { docker exec "$net-vm" "$@"; }
vm /usr/local/bin/mimic-init
backend=$(docker inspect -f "{{(index .NetworkSettings.Networks \"$net\").IPAddress}}" "$net-backend")
url=http://$backend:8080/echo

# load <uid> <qps> <file>: one fortio run inside the VM as that UID.
load() {
  vm setpriv --reuid "$1" --regid "$1" --clear-groups fortio load -quiet -qps "$2" -c "$CONNECTIONS" \
    -t "$DURATION" -json - "$url" > "$3"
}

load 0 "$RATE" "$out/proxy-plain-0-$RATE.json"
for round in $(seq 1 "$ROUNDS"); do
  for variant in glibc musl; do
    vm sh -c "mkdir -p /tmp/trust && chown 1337 /tmp/trust"
    docker exec -d -e MIMIC_WORKLOAD=bench -e MIMIC_POD_NAMESPACE=bench -e MIMIC_POD_NAME=bench-0 \
      -e MIMIC_POD_IP=127.0.0.1 -e MIMIC_MODE=discovery -e MIMIC_TRUST_DIR=/tmp/trust -e MIMIC_LOG=warn \
      "$net-vm" setpriv --reuid 1337 --regid 1337 --clear-groups "/usr/local/bin/sidecar-$variant"
    for _ in $(seq 1 50); do vm curl -fsS -o /dev/null http://127.0.0.1:15100/readyz 2>/dev/null && break; sleep 0.2; done
    load 2000 "$RATE" "$out/proxy-$variant-$round-$RATE.json"
    load 2000 0 "$out/proxy-$variant-$round-max.json"
    vm sh -c "grep -E '^Vm(RSS|HWM)' /proc/\$(pgrep -x sidecar-$variant)/status" > "$out/rss-$variant-$round.txt"
    # The requests went through the sidecar: its outbound request counter.
    vm curl -fsS http://127.0.0.1:15100/metrics | grep '^mimic_http_requests_total' > "$out/metrics-$variant-$round.txt"
    vm pkill -x "sidecar-$variant"
    sleep 1
  done
done

if [[ $CRITERION == 1 ]]; then
  for target in x86_64-unknown-linux-gnu x86_64-unknown-linux-musl; do
    # The dev-dependencies compile C code (alloca): musl-gcc for the musl target, as in the Dockerfile.
    docker run --rm --cpus "$CPUS" -v "$PWD:/src:ro" -v "$work/target:/target" -e CARGO_TARGET_DIR=/target \
      -e CC_x86_64_unknown_linux_musl=musl-gcc -w /src "$rust_image" sh -c "set -e; \
      apt-get update -qq && apt-get install -y -qq --no-install-recommends musl-tools >/dev/null; \
      rustup target add $target >/dev/null 2>&1; \
      cargo bench --locked -q -p mimic-core --target $target --bench mesh_view --bench mesh_route \
      --bench mesh_lb --bench mesh_admission -- --noplot --warm-up-time 1 --measurement-time 3" \
      > "$out/criterion-$target.txt" 2>&1
  done
fi

# summary.md: per run the rate, p50, p99 (ms) and errors, then the RSS.
{
  echo "| run | qps | p50 ms | p99 ms | errors |"
  echo "|---|---|---|---|---|"
  for file in "$out"/proxy-*.json; do
    jq -r --arg run "$(basename "$file" .json)" '[$run, (.ActualQPS | floor),
      ((.DurationHistogram.Percentiles[] | select(.Percentile == 50) | .Value) * 1000 | . * 100 | round / 100),
      ((.DurationHistogram.Percentiles[] | select(.Percentile == 99) | .Value) * 1000 | . * 100 | round / 100),
      ((.RetCodes | to_entries | map(select(.key != "200") | .value) | add) // 0)] | "| " + join(" | ") + " |"' "$file"
  done
  echo
  for file in "$out"/rss-*.txt; do echo "- $(basename "$file" .txt): $(tr -s ' \t\n' ' ' < "$file")"; done
} > "$out/summary.md"
cat "$out/summary.md"
