#!/usr/bin/env bash
# Requalifies GW-19 and GW-59 memory budgets in release mode with preserved per-repetition logs.
set -euo pipefail

reps=${MIMIC_GW_BUDGET_REPS:-3}
log_dir=${MIMIC_GW_BUDGET_LOG_DIR:-/tmp/mimic-gw-requalify-$(date -u +%Y%m%dT%H%M%SZ)}
mkdir -p "$log_dir"

echo "GW-19/GW-59 release requalification: reps=$reps log_dir=$log_dir"
MIMIC_GW_BUDGET_REPS="$reps" \
MIMIC_GW_BUDGET_LOG_DIR="$log_dir" \
  cargo test --release -p mimic-sidecar --test gateway_budget -- --nocapture \
  2>&1 | tee "$log_dir/run.log"
