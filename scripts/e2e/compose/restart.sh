#!/usr/bin/env bash
# A restart of the daemon, or a reboot, with the example in mock (spec §7.12 "Restarts"). Runs in the guest of
# scripts/e2e-compose-vm.sh, from the root of the repository.
#   restart.sh docker|podman start              the example, a recording, then the mode mock
#   restart.sh docker|podman recover COMMAND…   COMMAND, the state after it, then the recovery of the wiki page
set -euo pipefail

R=$1 step=$2
shift 2
cd examples/docker-compose
export COMPOSE_PROJECT_NAME=restart COMPOSE_FILE=compose.yaml:compose.mimic.yaml MIMIC_IMAGE=$IMAGE MIMIC_INIT_IMAGE=$INIT_IMAGE
fail() {
  {
    echo "FAIL $*"
    docker compose ps -a
    ls -laZ mimic
    for p in /front/users/1 /front/provider/rates/1; do echo "$p $(call "$p")"; done
    for s in mimic-controller front-mimic; do
      echo "--- $s"
      "$R" logs --tail 40 "restart-$s-1"
    done
  } >&2 2>&1
  exit 1
}
call() { curl -s -o /dev/null --max-time 5 -w '%{http_code}' "http://localhost:8000$1" || true; }
# The mock answers and the real services get no call. A call that is not recorded cannot show it: while the mode is
# still discovery, the call and its 404 are recorded, and the mock then answers with them.
mocked() {
  local before
  before=$(hits)
  [[ $(call /front/users/1) == 200 && $(call /front/provider/rates/1) == 200 && $(hits) == "$before" ]]
}
wait_mocked() {
  local end=$((SECONDS + 90))
  until mocked; do
    (( SECONDS < end )) || fail "$R: no mock after 90 s"
    sleep 2
  done
}
hits() { { "$R" logs restart-users-1; "$R" logs restart-provider-1; } 2>&1 | grep -c '"method"' || true; }

if [[ $step == start ]]; then
  sed -i 's/"mode": "mock"/"mode": "discovery"/' mimic/workloads.json
  docker compose up -d --wait >/dev/null 2>&1 || fail "$R: the example does not start"
  [[ $(call /front/users/1) == 200 && $(call /front/provider/rates/1) == 200 ]] || fail "$R: a live call"
  sleep 12 # two pushes
  sed -i 's/"mode": "discovery"/"mode": "mock"/' mimic/workloads.json
  wait_mocked
  hits > ../../hits
  echo "ok $R: the example is in mock"
  exit
fi

before=$(cat ../../hits)
(while :; do call /front/users/1; echo; sleep 0.1; done) > ../../calls &
loop=$!
"$@"
sleep 20
kill "$loop"
echo "$R after '$*': answers $(sort ../../calls | uniq -c | xargs), real calls $(($(hits) - before))"
docker compose ps -a --format '{{.Service}} {{.Status}}'
# The reload of the mode, and a container that the runtime starts with no order: the spec accepts some real calls here.
docker compose restart >/dev/null 2>&1 || fail "$R: docker compose restart failed"
before=$(hits)
wait_mocked
[[ $(hits) == "$before" ]] || fail "$R: a real call after the recovery"
echo "ok $R: docker compose restart repairs the project after '$*'"
