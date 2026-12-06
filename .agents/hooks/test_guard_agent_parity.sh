#!/usr/bin/env bash
# Runs scripts/check-agent-parity.sh from the ci/hooks job.
set -euo pipefail
cd "$(dirname "$0")/../.."
exec bash scripts/check-agent-parity.sh
