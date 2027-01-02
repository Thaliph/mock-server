#!/usr/bin/env bash
# Runs the suites of the inbound side of the sidecar again, with the receiver of the mesh in front of the
# application (MTL-17: a plain call gives the same results). The first run is `cargo test --workspace`: the
# same options here, so nothing is built again.
#
#   scripts/test-mesh-receiver.sh [MODE]   MODE: off (default) or permissive
#
# About 30 s for a mode. The three tests that wait for 35 s are skipped: their client sends first, and the
# receiver has no part in a connection after these bytes.
# A new suite of the inbound side belongs in this list, if its listener comes from tests/common.
set -euo pipefail
cd "$(dirname "$0")/.."

suites=(accept_errors connection_limits discovery discovery_encoding discovery_grpc discovery_grpc_stream
  discovery_h2 discovery_tunnels inbound_delivered load_marker mesh_admission mesh_admission_http1 mesh_refuse mesh_strip
  proxy_h2 proxy_http1 proxy_observability proxy_shutdown proxy_tcp trace_fields tunnel)

MIMIC_TEST_MESH_RECEIVER=${1:-off} cargo test --workspace --locked --no-fail-fast "${suites[@]/#/--test=}" -- \
  --skip prx_11_idle_tunnel --skip prx_11_idle_keep_alive --skip prx_19_h2_silent_destination
