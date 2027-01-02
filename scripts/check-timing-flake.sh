#!/usr/bin/env bash
# Runs a cargo test command repeatedly pinned to 2 CPUs (taskset -c 0,1) to catch timing flakes (#875).
#
# Usage: scripts/check-timing-flake.sh [-n ITERATIONS] [--] <cargo-test-args...>
# Exits 2 on missing or invalid arguments; exits non-zero on the first failing iteration.
set -euo pipefail

ITERATIONS=10
while (( $# > 0 )); do
  case "$1" in
    -n)
      (( $# >= 2 )) || { echo "usage: $0 [-n ITERATIONS] [--] <cargo-test-args...>" >&2; exit 2; }
      ITERATIONS=$2
      shift 2
      ;;
    --)
      shift
      break
      ;;
    -h|--help)
      echo "usage: $0 [-n ITERATIONS] [--] <cargo-test-args...>"
      exit 0
      ;;
    *)
      break
      ;;
  esac
done

if [[ ! $ITERATIONS =~ ^[1-9][0-9]*$ ]]; then
  echo "error: ITERATIONS must be a positive integer, got '$ITERATIONS'" >&2
  exit 2
fi

if (( $# == 0 )); then
  echo "usage: $0 [-n ITERATIONS] [--] <cargo-test-args...>" >&2
  exit 2
fi

RUNNER=()
if command -v taskset >/dev/null 2>&1; then
  RUNNER=(taskset -c 0,1)
fi

for (( i = 1; i <= ITERATIONS; i++ )); do
  "${RUNNER[@]}" cargo test "$@"
  echo "pass ${i}/${ITERATIONS}"
done
