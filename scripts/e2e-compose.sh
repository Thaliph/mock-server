#!/usr/bin/env bash
# The local mode with Docker Compose (#585, spec §12.52 DCP-13 to DCP-26): the example examples/docker-compose, and back
# as a second intercepted service. The commands of docs/wiki/Docker-Compose.md run first, as the page has them.
# Usage: [IDLE=60] [E2E_RUNTIME=docker|podman] [SKIP_BUILD=0|1] [TAG=…] [IMAGE=…] [INIT_IMAGE=…] scripts/e2e-compose.sh
# podman: rootless Podman 6 or later, with Docker Compose on an API socket that this script starts and stops.
# The ports 3000, 8000, 8001 and 8080 of the loopback address must be free. The script deletes its project at exit. It uses no
# privileged container, no namespace, device or system directory of the host. Exit 2 on a usage error.
set -euo pipefail
cd "$(dirname "$0")/.."

R=${E2E_RUNTIME:-docker}
if (( $# > 0 )) || [[ $R != docker && $R != podman ]]; then
  sed -n '4,5s/^# //p' "$0" >&2
  exit 2
fi

TAG=${TAG:-compose-$(git rev-parse --short HEAD 2>/dev/null || echo dev)}
IMAGE=${IMAGE:-ghcr.io/thaliph/mimic:$TAG}
INIT_IMAGE=${INIT_IMAGE:-ghcr.io/thaliph/mimic-init:$TAG}
APP_IMAGE=$(sed -n 's/^  image: //p' examples/docker-compose/compose.yaml)
P=mimic-e2e-compose
UI=http://127.0.0.1:8080
FRONT=http://127.0.0.1:8000
PG_IMAGE=docker.io/library/postgres:17.10-alpine@sha256:742f40ea20b9ff2ff31db5458d127452988a2164df9e17441e191f3b72252193
CANARY=dcp18-$(openssl rand -hex 16)
export MIMIC_IMAGE=$IMAGE MIMIC_INIT_IMAGE=$INIT_IMAGE COMPOSE_PROJECT_NAME=$P

PAGE=$PWD/docs/wiki/Docker-Compose.md
BUILT=0
SERVICE=""
IDLE=${IDLE:-60} # seconds without a byte on an open connection
WORK=$(mktemp -d)
EX=$WORK/examples/docker-compose
BASE=compose.yaml
TWO=$BASE:compose.mimic.yaml
THREE=$TWO:../../scripts/e2e/compose/back.yaml
GRAFANA=http://localhost:3000

log() { printf '\n==> %s\n' "$*"; }

# shellcheck source=scripts/e2e/lib.sh
source scripts/e2e/lib.sh

# Podman writes warnings to stderr, and some calls below keep it.
rt() { if [[ $R == podman ]]; then podman --log-level=error "$@"; else docker "$@"; fi; }
# dc <arguments>: Docker Compose on the project of the suite, with the three files unless COMPOSE_FILE is set.
dc() { (cd "$EX" && COMPOSE_FILE=${COMPOSE_FILE:-$THREE} docker compose "$@"); }
# c <service>: the name of its container.
c() { echo "$P-$1-1"; }

cleanup() {
  trap '' INT TERM
  rt rm -f "$P-db-1" "$P-events-1" "$P-ws-1" >/dev/null 2>&1 || true
  for files in compose.yaml:compose.mimic.yaml:compose.mimic-monitoring.yaml compose.yaml:compose.mimic.yaml compose.yaml; do
    (cd "$WORK/scripts/e2e/compose/myapp" && COMPOSE_PROJECT_NAME=myapp COMPOSE_FILE=$files \
      docker compose down -v --remove-orphans -t 1) >/dev/null 2>&1 || true
  done
  COMPOSE_FILE=$TWO:compose.mimic-monitoring.yaml dc down -v --remove-orphans -t 1 >/dev/null 2>&1 || true
  COMPOSE_FILE=$THREE dc down -v --remove-orphans -t 1 >/dev/null 2>&1 || true
  [[ $BUILT == 0 ]] || docker rmi "$IMAGE" "$INIT_IMAGE" >/dev/null 2>&1 || true
  [[ -z $SERVICE ]] || kill "$SERVICE" 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fail() {
  echo "FAIL $*" >&2
  {
    dc ps -a
    for s in mimic-valkey mimic-controller front-mimic-pod front-mimic front; do
      echo "--- $s"
      rt logs --tail 40 "$(c "$s")"
    done
  } >&2 2>&1 || true
  exit 1
}
# A failed leak check prints no log: fail would print the value that the check has just found.
leak() { echo "FAIL $*" >&2; exit 1; }

# wiki <text>: runs the bash block of the wiki page that holds the text, as it is written, in the directory of the caller.
# The variables that it exports stay set, as in the terminal of the reader.
wiki() {
  awk -v text="$1" '/^```/ { if (code && index(block, text)) { printf "%s", block; exit } code = ($0 == "```bash"); block = ""; next }
    code { block = block $0 "\n" }' "$PAGE" > "$WORK/block.sh"
  [[ -s $WORK/block.sh ]] || fail "dcp_20: the wiki page has no bash block with: $1"
  sed 's/^/    $ /' "$WORK/block.sh"
  grep '^export ' "$WORK/block.sh" > "$WORK/exports.sh" || true
  # shellcheck disable=SC1091 # written above
  source "$WORK/exports.sh"
  bash -e "$WORK/block.sh"
}

# --- calls and probes ------------------------------------------------------------------------------------------------
cat > "$WORK/get.py" <<'PY'
# get.py <url> [file]: one GET, or GETs without a pause until the file exists. One line for each answer: its status, then
# "mock" or "miss" for an answer of the mock. "fail <reason>" when there is no answer.
import os, sys, urllib.error, urllib.request

while True:
    request = urllib.request.Request(sys.argv[1], headers={"Authorization": "Bearer " + os.environ.get("CANARY", "")})
    try:
        try:
            answer = urllib.request.urlopen(request, timeout=5)
        except urllib.error.HTTPError as error:
            answer = error
        kind = " miss" if answer.headers.get("x-mimic-miss") else " mock" if answer.headers.get("x-mimic-match") else ""
        print(f"{answer.status}{kind}", flush=True)
    except OSError as error:
        print("fail", getattr(error, "reason", error), flush=True)
    if len(sys.argv) < 3 or os.path.exists(sys.argv[2]):
        break
PY
cat > "$WORK/connect.py" <<'PY'
# connect.py <host> <port>: "open", or the reason why a TCP connection fails.
import socket, sys

try:
    socket.create_connection((sys.argv[1], int(sys.argv[2])), 3).close()
    print("open")
except OSError as error:
    print(error.strerror or error)
PY
cat > "$WORK/state.py" <<'PY'
# state.py: the gateway of each default route of this namespace, one per line.
import socket, struct

for line in open("/proc/net/route").read().splitlines()[1:]:
    field = line.split()
    if field[1] == field[7] == "00000000":
        print(socket.inet_ntoa(struct.pack("<L", int(field[2], 16))))
PY
# get <service> <url> [file]: get.py in the container of the service.
get() { rt exec -i -e CANARY="$CANARY" "$(c "$1")" python3 - "${@:2}" < "$WORK/get.py"; }
# laptop <path>: the status of a call to the published port of front, "000" with no answer.
laptop() { curl -s -o /dev/null --max-time 10 -w '%{http_code}' -H "Authorization: Bearer $CANARY" "$FRONT$1" || true; }
# probe <service> <host> <port>: connect.py as UID 1337 in the namespace of the holder of the service.
probe() {
  rt run --rm -i --network "container:$(c "$1-mimic-pod")" --user 1337 --cap-drop ALL "$APP_IMAGE" \
    python3 - "$2" "$3" < "$WORK/connect.py"
}
resolves() { rt exec "$(c "$1")" python3 -c 'import socket, sys; print(socket.gethostbyname(sys.argv[1]))' "$2" 2>/dev/null; }
# address <service> <network>
address() { rt inspect "$(c "$1")" | jq -er --arg n "${P}_$2" '.[0].NetworkSettings.Networks[$n].IPAddress | select(. != "")'; }
# hits: the requests that users and provider got.
hits() {
  { rt logs "$(c users)"; rt logs "$(c provider)"; } 2>&1 | jq -R -s '[split("\n")[] | fromjson? | objects | select(.method)] | length'
}
started() { rt inspect -f '{{.State.StartedAt}}' "$(c "$1")"; }
healthy() { [[ $(rt inspect "$(c "$1")" | jq -r '.[0].State.Health.Status') == healthy ]]; }
rules() { rt exec "$(c front-mimic-pod)" /usr/sbin/nft list table inet mimic; }
restarts() { rt inspect -f '{{.RestartCount}}' "$(c "$1")"; }
restarted() { (( $(restarts "$1") > $2 )); }
endpoints() { curl -fsS "$UI/v1/workloads/local/front/endpoints"; }
# has_endpoint <jq boolean>
has_endpoint() { endpoints | jq -e "any(.endpoints[]; $1)" >/dev/null; }
# set_items <jq filter>: changes the workloads file with a rename of a new file.
set_items() {
  jq "$1" "$EX/mimic/workloads.json" > "$EX/mimic/new" && mv "$EX/mimic/new" "$EX/mimic/workloads.json"
}
add_back() { set_items '.items += [.items[0] | .metadata.name = "back" | .spec.deployment = "back"]'; }
set_front() { set_items "(.items[] | select(.metadata.name == \"front\")).spec |= ($1)"; }
applied() {
  curl -fsS "$UI/v1/resources" | jq -e 'any(.. | objects | select(.kind? == "MimicWorkload" and .name? == "front");
    any(.. | objects | select(.type? == "ModeApplied"); .status == "True"))' >/dev/null
}
is() { [[ $(get front "$1") == "$2" ]]; }
USERS=http://users:8080/users/1
RATES=https://provider:8443/rates/1
mocked() { is "$USERS" "200 mock" && is "$RATES" "200 mock"; }
# no_live <what> <hits before>
no_live() { sleep 1; [[ $(hits) == "$2" ]] || fail "$1: users or provider got a request"; }
# blocked <what> <url>...: each call of front fails, with no answer of a server.
blocked() {
  local what=$1 url got
  shift
  for url in "$@"; do
    got=$(get front "$url") || fail "$what: the call to $url did not run"
    [[ $got == fail* ]] || fail "$what: front got '$got' from $url"
  done
}
# end_main <service> <restarts before>: SIGTERM to PID 1 from inside its PID namespace, then the restart by the runtime.
# The kernel kills the sender too, so its status says nothing.
end_front() { rt exec "$(c front)" python3 -c 'import os; os.kill(1, 15)' >/dev/null 2>&1 || true; }
end_sidecar() {
  rt run --rm --pid "container:$(c front-mimic)" --network none --user 1337 --cap-drop ALL "$APP_IMAGE" \
    python3 -c 'import os; os.kill(1, 15)' >/dev/null 2>&1 || true
}

# --- the monitoring (DCP-25, DCP-26) ---------------------------------------------------------------------------------
# prom <PromQL>: the result of an instant query, through Grafana as a person with no account.
prom() { curl -fsS -G "$GRAFANA/api/datasources/proxy/uid/mimic-prometheus/api/v1/query" --data-urlencode "query=$1" | jq -ce .data.result; }
# scraped <deployment>: Prometheus reads the sidecar of the service and the controller, and nothing else.
scraped() { prom up | jq -e --arg d "$1" 'length == 2 and all(.[]; .value[1] == "1") and any(.[]; .metric.deployment == $d and .metric.namespace == "local")' >/dev/null; }
dashboards() { curl -fsS "$GRAFANA/api/search?type=dash-db" | jq -r '[.[].uid] | sort | join(" ")'; }
all_dashboards() { [[ $(dashboards) == "mimic-compose mimic-controller mimic-discovery mimic-mock-load mimic-sidecar" ]]; }
code() { curl -s -o /dev/null --max-time 10 -w '%{http_code}' "$@" || true; }

# --- set-up ----------------------------------------------------------------------------------------------------------
if [[ $R == podman ]]; then
  [[ $(podman info --format '{{.Host.Security.Rootless}}') == true ]] || { echo "FAIL rootless Podman is necessary" >&2; exit 1; }
  version=$(podman version --format '{{.Client.Version}}')
  (( ${version%%.*} >= 6 )) || { echo "FAIL Podman 6 or later is necessary, this is $version" >&2; exit 1; }
  podman system service -t 0 "unix://$WORK/podman.sock" > "$WORK/service.log" 2>&1 &
  SERVICE=$!
  wait_for 20 test -S "$WORK/podman.sock"
  export DOCKER_HOST=unix://$WORK/podman.sock
  echo "podman $version, docker compose $(docker compose version --short)"
else
  echo "docker $(docker version --format '{{.Server.Version}}'), docker compose $(docker compose version --short)"
fi
if [[ ${SKIP_BUILD:-0} != 1 ]]; then
  log "build $IMAGE and $INIT_IMAGE"
  rt build -q -t "$IMAGE" .
  rt build -q -t "$INIT_IMAGE" --target init .
  BUILT=1
fi
mkdir -p "$WORK/scripts/e2e" "$WORK/examples" "$WORK/deploy/helm/mimic"
cp -R deploy/helm/mimic/dashboards "$WORK/deploy/helm/mimic/"
cp -R examples/docker-compose "$WORK/examples/"
cp -R scripts/e2e/apps scripts/e2e/compose "$WORK/scripts/e2e/"
chmod -R u=rwX,go=rX "$WORK/examples" "$WORK/scripts" "$WORK/deploy" # a strict umask hides the files from the containers

# out <text>: the output of the block only.
out() { wiki "$1" | sed '/^    \$ /d'; }

log "dcp_20: the example, with the commands of the wiki page"
cd "$EX"
# The page has this block two times, with the same commands.
wiki 'docker compose up -d --wait' > "$WORK/up.log" 2>&1 || { cat "$WORK/up.log" >&2; fail "dcp_20: the example does not start"; }
wiki 'front/users/1'
listed() { [[ $(wiki 'v1/workloads/local/front/endpoints' | grep -cE '^(inbound|outbound) GET ') -ge 4 ]]; }
wait_for 60 listed || fail "dcp_20: the endpoints are not in the list"
out '15100/metrics' | found '^mimic_http_requests_total' || fail "dcp_20: the metrics of the page"
bodies() { for path in /front/users/1 /front/provider/rates/1; do curl -fsS --max-time 10 "$FRONT$path" | jq -cS .; done; }
bodies > "$WORK/bodies" && [[ $(wc -l < "$WORK/bodies") == 2 ]] || fail "dcp_20: the live bodies"
wiki '"mode": "mock"/'
wait_for 60 mocked || fail "dcp_20: the mode mock does not start"
# active <service>: the check of the page, before a person trusts the mock.
active() {
  out "compose ps -q $1)" > "$WORK/active" || return 1
  grep -qx "$1 mock True" "$WORK/active" && [[ $(tail -n 1 "$WORK/active") == container:* ]]
}
wait_for 30 active front || fail "dcp_20: the check of the page: $(xargs < "$WORK/active")"
bodies | diff "$WORK/bodies" - >&2 || fail "dcp_20: the bodies of the mock are not those of the real services"
# A new terminal has no variable: the file .env keeps mimic in place.
front_id=$(docker compose ps -q front)
before=$(hits)
env -u COMPOSE_FILE bash -c 'docker compose up -d --wait' >/dev/null 2>&1 || fail "dcp_20: up in a new terminal"
[[ $(docker compose ps -q front) == "$front_id" ]] || fail "dcp_20: up in a new terminal replaced front"
mocked || fail "dcp_20: no mock after up in a new terminal"
no_live "dcp_20: up in a new terminal" "$before"
wiki 'docker compose stop users provider' 2>&1 | tail -n 2
[[ $(rt inspect -f '{{.State.Running}}' "$(c users)" "$(c provider)" | sort -u) == false ]] || fail "dcp_20: a real service runs"
mocked || fail "dcp_20: no mock with the real services stopped"
wiki 'front/users/1' || fail "dcp_20: front does not answer with the real services stopped"
bodies | diff "$WORK/bodies" - >&2 || fail "dcp_20: the bodies with the real services stopped"
wiki '"mode": "mock"/"mode": "discovery"/' > "$WORK/up.log" 2>&1 || { cat "$WORK/up.log" >&2; fail "dcp_20: the return to discovery"; }
live() { is "$USERS" 200 && is "$RATES" 200; }
wait_for 60 live || fail "dcp_20: no live call after the return to discovery"
wiki 'docker compose -f compose.yaml up' > "$WORK/up.log" 2>&1 || { cat "$WORK/up.log" >&2; fail "dcp_20: the project without mimic"; }
live || fail "dcp_20: no live call without mimic"
[[ $(rt ps -a --format '{{.Names}}' | grep -c "^$P-.*mimic") == 0 ]] || fail "dcp_20: a mimic container is left"
wiki 'docker compose down -v' >/dev/null 2>&1
[[ -z $(rt volume ls -q | grep "^$P" || true)$(rt ps -aq --filter "name=^$P") ]] || fail "dcp_20: a volume or a container is left"
cd "$OLDPWD"
echo "ok dcp_20"

log "dcp_25: the graphs, with the commands of the wiki page"
cd "$EX"
wiki 's/$/:compose.mimic-monitoring.yaml/' > "$WORK/up.log" 2>&1 || { cat "$WORK/up.log" >&2; fail "dcp_25: the project does not start with the monitoring"; }
wait_for 60 all_dashboards || fail "dcp_25: the dashboards are: $(dashboards)"
wait_for 60 scraped front || fail "dcp_25: the targets are: $(prom up)"
# The page that a browser gets at the bare address: Grafana sends it to the UID of the home page, and the browser reads that dashboard.
home=$(curl -fsS "$GRAFANA/api/dashboards/home" | jq -r '.redirectUri // "" | split("/")[2] // ""')
[[ $(curl -fsS "$GRAFANA/apis/dashboard.grafana.app/v2/namespaces/default/dashboards/$home/dto" | jq -r .spec.title) == "Mimic / Docker Compose" ]] || fail "dcp_25: the home page of Grafana is: $home"
some_calls() { bodies >/dev/null; curl -s -o /dev/null "$FRONT/front/users/none/none"; }
# seen <PromQL>: the query has a result, while front gets calls.
seen() { some_calls; prom "$1" | jq -e 'length > 0' >/dev/null; }
wait_for 60 seen 'rate(mimic_http_requests_total{direction="outbound", authority="users:8080", status_class="2xx"}[20s]) > 0' || fail "dcp_25: no rate of the calls to users"
sed -i 's/"mode": "discovery"/"mode": "mock"/' mimic/workloads.json
wait_for 60 mocked || fail "dcp_25: the mode mock does not start" # before the unknown call, or the discovery records it
# grafana <expr>: the result of a query of the home page, for all the services, over RANGE.
grafana() {
  local expr=${1//\$__rate_interval/20s}
  expr=${expr//\$__range/${RANGE:-5m}}
  prom "${expr//\$service/.*}"
}
# panel <title>: the result of the first query of a panel.
panel() { grafana "$(jq -r --arg t "$1" 'first(.panels[] | select(.title == $t)).targets[0].expr' mimic-monitoring/mimic-compose.json)"; }
# One call only: the sidecar creates a counter at its first count, so increase() alone never shows the first failure.
[[ $(curl -s -o /dev/null -w '%{http_code}' "$FRONT/front/users/1/unknown") == 599 ]] || fail "dcp_25: the unknown call does not get 599"
first_miss() {
  panel "Not recorded" | jq -e '.[0].value[1] | tonumber >= 1' >/dev/null \
    && panel "Failed calls" | jq -e '.[0].value[1] | tonumber > 0' >/dev/null \
    && panel "Errors of each dependency" | jq -e 'any(.[]; .metric.authority == "users:8080" and .metric.status_class == "5xx" and (.value[1] | tonumber) >= 1)' >/dev/null \
    && panel "Answers of the mock" | jq -e 'any(.[]; .metric.result == "miss" and (.value[1] | tonumber) >= 1)' >/dev/null
}
wait_for 15 first_miss || fail "dcp_25: the home page does not show the first call that is not in the recording"
# A later call, when the counter is older than the range: the total still counts it, and only it.
sleep 25
[[ $(curl -s -o /dev/null -w '%{http_code}' "$FRONT/front/users/1/unknown") == 599 ]] || fail "dcp_25: the second unknown call does not get 599"
next_miss() {
  RANGE=20s panel "Not recorded" | jq -e '.[0].value[1] | tonumber | . >= 1 and . < 2' >/dev/null \
    && RANGE=20s panel "Failed calls" | jq -e '.[0].value[1] | tonumber > 0' >/dev/null
}
wait_for 15 next_miss || fail "dcp_25: the home page does not show a later call that is not in the recording"
out 'select(.mock == "miss")' | found 'GET users:8080/users/1/unknown' || fail "dcp_25: the command of the page does not list the unknown call"
wait_for 60 seen 'rate(mimic_mock_requests_total{result="exact"}[20s]) > 0' || fail "dcp_25: no rate of the answers of the mock"
# Each query of the home page has a result: the service had calls, errors, and calls that the mock does not know.
jq -r '.panels[] | .title as $t | .targets[] | [$t, .expr] | @tsv' mimic-monitoring/mimic-compose.json > "$WORK/panels"
[[ $(wc -l < "$WORK/panels") -ge 12 ]] || fail "dcp_25: the home page has $(wc -l < "$WORK/panels") queries"
while IFS=$'\t' read -r title expr; do
  grafana "$expr" | jq -e 'length > 0' >/dev/null || fail "dcp_25: the panel '$title' has no data: $expr"
done < "$WORK/panels"
sleep 11 # two pushes of the discovery, after more than one scrape
endpoints | jq -e '(.endpoints | length) > 0 and all(.endpoints[]; .port != 15100 and .template != "/metrics")' >/dev/null || fail "dcp_25: the scrape is an API of front"
if rt logs "$(c front-mimic)" 2>&1 | found '"path":"/metrics"'; then fail "dcp_25: the scrape is in the access log"; fi
ports=$(docker compose ps --format json | jq -rs 'flatten | [.[].Publishers[]? | select(.PublishedPort > 0) | "\(.URL):\(.PublishedPort)"] | unique | join(" ")')
[[ $ports == "127.0.0.1:3000 127.0.0.1:8000 127.0.0.1:8080" ]] || fail "dcp_25: the published ports are: $ports"
[[ $(code -X POST -H 'Content-Type: application/json' -d '{"dashboard":{"title":"x"}}' "$GRAFANA/api/dashboards/db") == 40[13] ]] || fail "dcp_25: a person with no account writes a dashboard"
[[ $(code -u admin:admin "$GRAFANA/api/admin/settings") == 40[13] ]] || fail "dcp_25: the account admin has a default password"
[[ $(code -H 'Host: evil.example' "$GRAFANA/api/search") == 301 ]] || fail "dcp_25: Grafana answers to another host name"
[[ $(probe front mimic-prometheus 9090) == open ]] || fail "dcp_25: the control: the namespace of front does not reach Prometheus"
[[ $(probe front mimic-grafana 3000) != open ]] || fail "dcp_25: the namespace of front reaches Grafana"
for s in mimic-prometheus mimic-grafana; do
  rt inspect "$(c "$s")" | jq -e '.[0].HostConfig | .ReadonlyRootfs == true and (.Privileged | not) and ((.CapAdd // []) | length == 0)
    and ((.CapDrop // []) | length > 0) and any(.SecurityOpt[]?; startswith("no-new-privileges"))' >/dev/null || fail "dcp_25: the container of $s is not confined"
  [[ $(rt inspect -f '{{.Config.User}}' "$(c "$s")") != 0* ]] || fail "dcp_25: $s runs as root"
done
rt stop "$(c front-mimic)" >/dev/null
down() { prom 'up{deployment="front"} == 0' | jq -e 'length == 1' >/dev/null; }
wait_for 30 down || fail "dcp_25: a stopped sidecar is not DOWN"
docker compose down -v >/dev/null 2>&1
sed -i 's/"mode": "mock"/"mode": "discovery"/' mimic/workloads.json
sed -i 's/:compose.mimic-monitoring.yaml//' .env
cd "$OLDPWD"
echo "ok dcp_25"

log "dcp_13: the project without mimic"
COMPOSE_FILE=$BASE dc up -d --wait >/dev/null 2>&1 || fail "dcp_13: the project does not start without mimic"
default_gateway() { rt exec -i "$(c "$1")" python3 - < "$WORK/state.py"; }
# reach: the answer that each service of front and back gives, or its absence. The reason of a failure can change.
reach() {
  local from url got
  for from in front back; do
    for url in http://users:8080/users/9 https://provider:8443/rates/9 http://back:8080/users/9 http://front:8000/none; do
      got=$(get "$from" "$url") || fail "dcp_13: the call from $from to $url did not run"
      echo "$from $url ${got%% *}"
    done
  done
}
gateway=$(default_gateway front)
[[ $gateway =~ ^[0-9.]+$ ]] || fail "dcp_13: front has no single default route without mimic: $gateway"
[[ -z $(default_gateway back) ]] || fail "dcp_13: back has a default route without mimic"
reach > "$WORK/reach.before"
[[ $(grep -c ' 200$' "$WORK/reach.before") == 3 ]] || fail "dcp_13: the control is wrong: $(cat "$WORK/reach.before")"

log "dcp_13: the project with mimic, front and back intercepted"
add_back
dc up -d --wait > "$WORK/up.log" 2>&1 || { cat "$WORK/up.log" >&2; fail "dcp_13: the project does not start with mimic"; }
for s in $(dc config --services); do healthy "$s" || fail "dcp_13: $s is not healthy"; done
for s in front back; do
  tables=$(rt exec "$(c "$s-mimic-pod")" /usr/sbin/nft list tables)
  found -x "table inet mimic" <<<"$tables" || fail "dcp_13: the namespace of $s has no table inet mimic"
done
for name in users provider mimic-controller; do
  resolves front "$name" >/dev/null || fail "dcp_13: front does not resolve $name"
done
[[ $(resolves users front) == "$(address front-mimic-pod web)" ]] || fail "dcp_13: users does not resolve front to its holder"

log "dcp_13: egress, internal and separation"
[[ $(default_gateway front) == "$gateway" ]] || fail "dcp_13: the default route of front changed"
[[ -z $(default_gateway back) ]] || fail "dcp_13: back got a default route"
reach > "$WORK/reach.after"
diff "$WORK/reach.before" "$WORK/reach.after" >&2 || fail "dcp_13: front and back do not reach the same services as before"
[[ $(probe back 192.0.2.1 80) == "Network is unreachable" ]] || fail "dcp_13: back has a route to the outside"
users_ip=$(address users web)
[[ $(probe back "$users_ip" 8080) != open ]] || fail "dcp_13: back reaches users"
[[ $(probe front "$users_ip" 8080) == open ]] || fail "dcp_13: the probe does not reach users from front: the control is wrong"
for name in back back-mimic-pod; do
  if resolves front "$name"; then fail "dcp_13: front resolves $name"; fi
done
for ip in $(address back-mimic-pod private) $(address back-mimic-pod back-mimic); do
  for port in 15006 8080; do
    [[ $(probe front "$ip" "$port") != open ]] || fail "dcp_13: front reaches port $port of back"
  done
  got=$(get front "http://$ip:8080/users/1")
  [[ $got != 200* ]] || fail "dcp_13: front got an answer of back"
done
for ip in $(address front-mimic-pod web) $(address front-mimic-pod front-mimic); do
  for port in 15006 8000; do
    [[ $(probe back "$ip" "$port") != open ]] || fail "dcp_13: back reaches port $port of front"
  done
done
# One request of reach, from back to itself, is in the log of back: the control of the count.
back_peers=$(rt logs "$(c back)" 2>/dev/null | jq -R -s '[split("\n")[] | fromjson? | objects | select(.path != "/users/9")] | length')
[[ $back_peers == 0 ]] || fail "dcp_13: back got a request of front"
for s in front back; do
  [[ $(probe "$s" mimic-controller 8444) == open ]] || fail "dcp_13: the probe of $s does not reach mimic-controller"
done

log "dcp_13: the networks, the ports, the order of a restart, the containers and the images"
network() {
  rt network inspect "${P}_$1" | jq -r --arg p "$P-" '.[0] | "\([.Internal, .internal] | map(values)[0]) "
    + ([(.Containers // .containers)[] | (.Name // .name) | ltrimstr($p) | rtrimstr("-1")] | sort | join(" "))'
}
want_network() {
  local got
  got=$(network "$1")
  [[ $got == "$2" ]] || fail "dcp_13: the network $1 is '$got', want '$2'"
}
want_network front-mimic "true front-mimic-pod mimic-controller"
want_network back-mimic "true back-mimic-pod mimic-controller"
want_network mimic-store "true mimic-controller mimic-valkey"
want_network mimic-ui "false mimic-controller"
# Podman also shows the ports of the holder on the containers in its namespace, so the check is on the open addresses.
ports=$(dc ps --format json | jq -rs 'flatten | [.[].Publishers[]? | select(.PublishedPort > 0) | "\(.URL):\(.PublishedPort)"]
  | unique | join(" ")')
[[ $ports == "127.0.0.1:8000 127.0.0.1:8080" ]] || fail "dcp_13: the published ports are: $ports"
dc config --format json | jq -e '.services | [.front, .back, ."front-mimic", ."back-mimic"]
  | all(.[]; .depends_on | to_entries | map(select(.key | test("-mimic(-pod)?$"))) | length >= 1 and all(.[]; .value.restart == true))' \
  >/dev/null || fail "dcp_13: a depends_on item has no restart: true"
for s in mimic-valkey mimic-controller front-mimic-pod front-mimic back-mimic-pod back-mimic; do
  want=""
  [[ $s != *-pod ]] || want=NET_ADMIN
  rt inspect "$(c "$s")" | jq -e --arg want "$want" '.[0].HostConfig | .ReadonlyRootfs == true and (.Privileged | not)
    and any(.SecurityOpt[]?; startswith("no-new-privileges"))
    and ([.CapAdd[]? | ltrimstr("CAP_")] | join(" ")) == $want' >/dev/null || fail "dcp_13: the container of $s is not confined"
done
[[ $(rt inspect -f '{{.Config.User}}' "$(c mimic-valkey)") == 999:1000 ]] || fail "dcp_13: the user of mimic-valkey"
for s in front back; do
  caps=$(rt run --rm --pid "container:$(c "$s-mimic-pod")" --network none --user 1337 --cap-drop ALL "$APP_IMAGE" python3 -c '
import glob
print({line.split()[1] for f in glob.glob("/proc/1/task/*/status") for line in open(f) if line.startswith("CapEff")})')
  [[ $caps == "{'0000000000000000'}" ]] || fail "dcp_13: a thread of the holder of $s has capabilities: $caps"
done
valkey=$(sed -n 's/^    image: \(.*mimic-valkey.*\)/\1/p' "$EX/compose.mimic.yaml")
no_tag() { sed 's/:[^:@/]*@/@/' | sort -u; } # Podman drops the tag of a reference with a digest
images=$(for s in $(dc config --services); do rt inspect -f '{{.Config.Image}}' "$(c "$s")"; done | no_tag)
[[ $images == "$(printf '%s\n' "$IMAGE" "$INIT_IMAGE" "$valkey" "$APP_IMAGE" | no_tag)" ]] || fail "dcp_13: the images are: $images"
echo "ok dcp_13"

log "dcp_14: discovery, inbound and outbound"
front_loops() {
  rt exec "$(c front)" python3 -c '
import urllib.request
text = urllib.request.urlopen("http://127.0.0.1:15100/metrics", timeout=5).read().decode()
print(sum(float(l.split()[-1]) for l in text.splitlines() if l.startswith("mimic_tcp_connections_total") and "result=\"loop\"" in l))'
}
loops=$(front_loops)
for i in 1 2 3; do
  [[ $(laptop "/front/users/$i") == 200 ]] || fail "dcp_14: a call from the laptop"
  [[ $(get users "http://front:8000/front/provider/rates/$i") == 200 ]] || fail "dcp_14: a call from users to front"
  is "http://front:8000/front/provider/own/$i" 200 || fail "dcp_14: front does not answer a call to its own alias"
done
rt logs "$(c front)" 2>&1 | found '"path": "/front/provider/own/1"' || fail "dcp_14: front did not get the call to its own alias"
wait_for 60 has_endpoint '.direction == "outbound" and (.authority | startswith("users")) and (.template | startswith("/users/{"))' \
  || fail "dcp_14: no outbound template of users"
wait_for 60 has_endpoint '.direction == "outbound" and (.authority | startswith("provider")) and (.template | startswith("/rates/{"))' \
  || fail "dcp_14: no outbound template of provider"
for path in /front/users/ /front/provider/rates/ /front/provider/own/; do
  wait_for 60 has_endpoint ".direction == \"inbound\" and (.template | startswith(\"$path{\"))" || fail "dcp_14: no inbound template $path"
done
[[ $(front_loops) == "$loops" ]] || fail "dcp_14: a call to the own alias is a loop"
curl -fsS "$UI/v1/workloads/local/front/openapi" | jq -e '.documents | length >= 3' >/dev/null || fail "dcp_14: the OpenAPI documents"
[[ $(curl -s -o /dev/null -w '%{http_code}' "$UI/ui/") == 200 ]] || fail "dcp_14: the UI page"
echo "ok dcp_14"

log "dcp_15: mock with a pinned asset"
{ is "$USERS" 200 && is "$RATES" 200; } || fail "dcp_15: a live call of front"
sleep 12 # two pushes: the calls above are in the store
asset=$(curl -fsS -X POST -H 'Content-Type: application/json' "$UI/v1/workloads/local/front/assets" | jq -r .asset)
[[ $asset =~ ^[0-9a-f]{64}$ ]] || fail "dcp_15: no asset: $asset"
set_front ".mode = \"mock\" | .mock = {\"match\": \"strict\", \"asset\": \"$asset\"}"
mock_on() { [[ $(get front http://users:8080/never/recorded) == "599 miss" ]]; }
wait_for 30 mock_on || fail "dcp_15: a call that the mock does not know has no 599 with x-mimic-miss"
# The polls above were live until the mode changed.
before=$(hits)
mocked || fail "dcp_15: the recorded calls have no answer of the mock"
[[ $(laptop /front/users/1) == 200 && $(laptop /front/provider/rates/1) == 200 ]] || fail "dcp_15: a call through front"
no_live dcp_15 "$before"
wait_for 60 applied || fail "dcp_15: ModeApplied is not True"
echo "ok dcp_15"

log "dcp_17: the sidecar is stopped"
rt stop "$(c front-mimic)" >/dev/null
blocked "dcp_17: sidecar stopped" "$USERS" "$RATES"
[[ $(laptop /front/users/1) == 000 ]] || fail "dcp_17: the published port of front answers with no sidecar"
rt start "$(c front-mimic)" >/dev/null
wait_for 90 mocked || fail "dcp_17: no mock after the start of the sidecar"
no_live "dcp_17: sidecar stopped" "$before"

log "dcp_17: the sidecar ends, with no controller"
rt stop "$(c mimic-controller)" >/dev/null
front_start=$(started front)
count=$(restarts front-mimic)
rules > "$WORK/rules.before"
get front "$USERS" /tmp/stop > "$WORK/calls" & calls=$!
sleep 2
end_sidecar
wait_for 90 restarted front-mimic "$count" || fail "dcp_17: the runtime did not restart the sidecar"
wait_for 90 healthy front-mimic || fail "dcp_17: the sidecar is not healthy with no controller"
sleep 2
rt exec "$(c front)" touch /tmp/stop
wait "$calls"
if grep -vE '^(200 mock|fail .*)$' "$WORK/calls" >&2; then fail "dcp_17: a call during the restart got another answer"; fi
[[ $(grep -c '^fail' "$WORK/calls") -ge 1 && $(tail -n 1 "$WORK/calls") == "200 mock" ]] || fail "dcp_17: the loop did not see the restart: $(uniq -c "$WORK/calls" | xargs)"
[[ $(restarts front-mimic) == $((count + 1)) ]] || fail "dcp_17: the RestartCount of the sidecar"
[[ $(started front) == "$front_start" ]] || fail "dcp_17: front restarted"
rules | diff "$WORK/rules.before" - >&2 || fail "dcp_17: the rules changed"
rt logs "$(c front-mimic)" 2>&1 | jq -R -s -e 'any(split("\n")[] | fromjson? | objects; .message == "mode changed" and .source == "state")' \
  >/dev/null || fail "dcp_17: the sidecar did not start from its saved mode"
is "$USERS" "200 mock" || fail "dcp_17: no mock of users with no controller"
blocked "dcp_17: no controller" "$RATES"
no_live "dcp_17: sidecar exit" "$before"

log "dcp_17: the controller is back"
rt start "$(c mimic-controller)" >/dev/null
wait_for 90 mocked || fail "dcp_17: no mock of provider after the return of the controller"

log "dcp_17: the holder restarts"
sidecar_start=$(started front-mimic)
rt restart "$(c front-mimic-pod)" >/dev/null
[[ $(started front-mimic) == "$sidecar_start" && $(started front) == "$front_start" ]] || fail "dcp_17: the sidecar or front restarted"
blocked "dcp_17: holder restarted" "$USERS" "$RATES"
[[ $(laptop /front/users/1) == 000 ]] || fail "dcp_17: the published port of front answers after a restart of the holder"
count=$(restarts front)
end_front
wait_for 90 restarted front "$count" || fail "dcp_17: the runtime did not restart front"
wait_for 30 rt exec "$(c front)" true || fail "dcp_17: front does not run again" # the count goes up before the start
rules >/dev/null || fail "dcp_17: the new namespace has no rules"
blocked "dcp_17: front in the new namespace" "$USERS" "$RATES"

log "dcp_17: the recovery"
no_live "dcp_17: holder restart" "$before"
rt kill "$(c mimic-valkey)" >/dev/null # with no time to save
dc restart >/dev/null 2>&1 || fail "dcp_17: docker compose restart failed"
order=$(for s in front-mimic-pod front-mimic front; do echo "$(rt inspect "$(c "$s")" | jq -r '.[0].State.StartedAt') $s"; done)
[[ $(sort <<<"$order") == "$order" ]] || fail "dcp_17: the order of the restarts is: $order"
wait_for 90 mocked || fail "dcp_17: no mock after docker compose restart"
no_live "dcp_17: recovery" "$before"
curl -fsS "$UI/v1/workloads/local/front/assets" | jq -e --arg a "$asset" 'any(.assets[]; .asset == $a)' >/dev/null \
  || fail "dcp_17: a kill of Valkey lost the pinned asset"
echo "ok dcp_17"

log "dcp_18: the local token and the canary"
rt run --rm -v "${P}_mimic-shared:/shared:ro" --network none --user 65532 --cap-drop ALL "$APP_IMAGE" cat /shared/token > "$WORK/token"
[[ $(wc -c < "$WORK/token") -ge 43 ]] || leak "dcp_18: no local token to look for"
if dc exec -T front cat /var/run/mimic/shared/token >/dev/null 2>&1; then leak "dcp_18: front reads the local token"; fi
found -F "$CANARY" <<<"$CANARY" || leak "dcp_18: the control of the search"
for s in $(dc config --services); do
  if rt inspect "$(c "$s")" | found -F -f "$WORK/token"; then leak "dcp_18: the configuration of $s holds the local token"; fi
  rt logs "$(c "$s")" > "$WORK/log" 2>&1
  [[ -s $WORK/log || $s != *mimic* ]] || leak "dcp_18: no log of $s"
  if found -F -f "$WORK/token" "$WORK/log"; then leak "dcp_18: the log of $s holds the local token"; fi
  if found -F "$CANARY" "$WORK/log"; then leak "dcp_18: the log of $s holds the canary"; fi
done
for s in front-mimic back-mimic; do
  if rt inspect "$(c "$s")" | jq -r '.[0].Mounts[] | "\(.Name) \(.Destination)"' | found 'mimic-state\|/var/lib/mimic'; then
    fail "dcp_18: $s mounts the state of the controller"
  fi
done
# The local listener of the real controller serves the three routes of a sidecar and no route of a cluster.
routes=$(rt run --rm -i -v "${P}_mimic-shared:/shared:ro" --network "${P}_front-mimic" --user 65532 --cap-drop ALL "$APP_IMAGE" python3 - <<'PY'
import ssl, urllib.error, urllib.request
token = open("/shared/token").read().strip()
context = ssl.create_default_context(cafile="/shared/ca.pem")
context.verify_flags &= ~ssl.VERIFY_X509_STRICT # the certificate has no Authority Key Identifier, and only the sidecar reads it
def status(path, headers):
    try:
        request = urllib.request.Request("https://mimic-controller:8444" + path, headers=headers)
        return urllib.request.urlopen(request, timeout=5, context=context).status
    except urllib.error.HTTPError as error:
        return error.code
bearer = {"Authorization": "Bearer " + token}
print(status("/v1/workloads/front/egress?format=2", {}), *(status(path, bearer) for path in (
    "/v1/workloads/front/mesh", "/v1/gateways/g/view", "/v1/load/test/uid/spec")))
PY
)
[[ $routes == "401 404 404 404" ]] || fail "dcp_18: egress with no token, then the mesh, gateway and load routes: $routes"
echo "ok dcp_18"

log "dcp_16: export, a new project, import"
(umask 077; curl -fsS "$UI/v1/workloads/local/front/assets/$asset" > "$WORK/asset.json")
if found -F "$CANARY" "$WORK/asset.json"; then leak "dcp_16: the asset file holds the canary"; fi
dc down -v >/dev/null 2>&1
set_front '.mode = "discovery" | del(.mock)'
dc up -d --wait >/dev/null 2>&1 || fail "dcp_16: the new project does not start"
import() {
  curl -s -o "$WORK/answer" -w '%{http_code}' -X PUT -H 'Content-Type: application/json' --data-binary "@$WORK/asset.json" \
    "$UI/v1/workloads/local/front/assets/$asset"
}
[[ $(import) == 403 && $(jq -r .error "$WORK/answer") == workload ]] || fail "dcp_16: the import with no assetImport: $(cat "$WORK/answer")"
set_front '.mock = {"assetImport": true}'
imported() { [[ $(import) == 201 ]]; }
wait_for 30 imported || fail "dcp_16: the import: $(cat "$WORK/answer")"
[[ $(import) == 200 ]] || fail "dcp_16: the second import: $(cat "$WORK/answer")"
cp "$WORK/asset.json" "$EX/front.mimic-asset.json"
(cd "$EX" && export ASSET=$asset && wiki 'curl -fsS -X PUT') || fail "dcp_16: the import with the command of the wiki page"
set_front ".mode = \"mock\" | .mock.asset = \"$asset\""
wait_for 30 mock_on || fail "dcp_16: the mock does not start"
before=$(hits)
mocked || fail "dcp_16: the recorded calls have no answer of the mock"
no_live dcp_16 "$before"
echo "ok dcp_16"

log "dcp_21: a database, a server that speaks first, and a WebSocket"
rt run -d --name "$P-db-1" --network "${P}_web" --network-alias db -e POSTGRES_HOST_AUTH_METHOD=trust "$PG_IMAGE" >/dev/null
# cache is the same server: its certificate comes from the CA of provider, which the sidecar trusts.
rt run -d --name "$P-events-1" --network "${P}_web" --network-alias events --network-alias cache --cap-drop ALL \
  -v "$WORK/scripts/e2e/compose:/app:ro,z" -v "${P}_provider-certs:/certs:ro" "$APP_IMAGE" sh -ec '
    openssl req -x509 -CA /certs/ca.crt -CAkey /certs/ca.key -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 1 \
      -subj /CN=cache -addext subjectAltName=DNS:cache -addext basicConstraints=critical,CA:FALSE \
      -keyout /tmp/tls.key -out /tmp/tls.crt
    exec python3 /app/tcp.py serve' >/dev/null 2>&1
# In the network namespace of front, as a process of front: its traffic goes through the sidecar.
rt run -d --name "$P-ws-1" --network "container:$(c front-mimic-pod)" --user 1000 --cap-drop ALL \
  -v "$WORK/scripts/e2e/compose:/app:ro,z" "$APP_IMAGE" python3 /app/tcp.py serve >/dev/null
psql() {
  rt run --rm --network "container:$(c front-mimic-pod)" --user 70 --cap-drop ALL -e PGCONNECT_TIMEOUT=10 "$PG_IMAGE" \
    psql -X -At -h db -U postgres "$@"
}
tcp() { rt exec -i "$(c "$1")" python3 - "${@:2}" < scripts/e2e/compose/tcp.py; }
pool() {
  rt run --rm --network "container:$(c front-mimic-pod)" --user 70 --cap-drop ALL "$PG_IMAGE" \
    sh -c "echo 'select 1;' > /tmp/q && pgbench -n -h db -U postgres -c 10 -j 2 -t 200 -f /tmp/q postgres" 2>&1 \
    | found 'actually processed: 2000/2000'
}
data() { [[ $(psql -c 'select 1') == 1 && $(tcp front first events) == ok ]]; }
relayed() { rt logs "$(c front-mimic)" 2>&1 | found -F "\"dst\":\"$1\""; }
db_ip=$(rt inspect "$P-db-1" | jq -r '.[0].NetworkSettings.Networks[].IPAddress')
wait_for 60 data || fail "dcp_21: mock: PostgreSQL and the server that speaks first, with the default of spec.mock.tcp"
relayed "$db_ip:5432" || fail "dcp_21: the connection to PostgreSQL did not go through the sidecar"
pool || fail "dcp_21: mock: a pool of 10 connections"
[[ $(tcp front tls cache) == fail* ]] || fail "dcp_21: mock: TLS from the first byte, but not HTTP, is not closed"
[[ $(tcp front ws events) == 599 ]] || fail "dcp_21: mock: a WebSocket has no 599"
mocked || fail "dcp_21: the HTTP calls are not mocked beside the database"

set_front '.mock.tcp = "refuse"'
refused() { ! psql -c 'select 1' >/dev/null 2>&1; }
wait_for 30 refused || fail "dcp_21: refuse: PostgreSQL answers"
DB_IP=$db_ip COMPOSE_FILE=$THREE:../../scripts/e2e/compose/passthrough.yaml dc up -d --wait >/dev/null 2>&1 \
  || fail "dcp_21: MIMIC_MOCK_PASSTHROUGH: the project does not start"
wait_for 60 mocked || fail "dcp_21: MIMIC_MOCK_PASSTHROUGH: no mock"
[[ $(psql -c 'select 1') == 1 ]] || fail "dcp_21: MIMIC_MOCK_PASSTHROUGH: no PostgreSQL"
[[ $(tcp front ws events) == ok ]] || fail "dcp_21: MIMIC_MOCK_PASSTHROUGH: no WebSocket"
[[ $(tcp front tls cache) == ok ]] || fail "dcp_21: MIMIC_MOCK_PASSTHROUGH: no TLS connection"
[[ $(tcp front first events) == fail* ]] || fail "dcp_21: refuse: the server that speaks first answers, and it is not in the list"
dc up -d --wait >/dev/null 2>&1 || fail "dcp_21: the project does not start again"

# The same list in the workloads file: the sidecar has no variable, and does not restart.
wait_for 30 refused || fail "dcp_23: PostgreSQL answers with no list"
set_front ".mock.passthrough = [\"$db_ip\", \"events\"]"
kept() { [[ $(psql -c 'select 1') == 1 && $(tcp front ws events) == ok ]]; }
wait_for 30 kept || fail "dcp_23: passthrough of the workloads file: no PostgreSQL or no WebSocket"
set_front 'del(.mock.passthrough)'
wait_for 30 refused || fail "dcp_23: PostgreSQL answers without the key"
echo "ok dcp_23"

log "dcp_23: tls.exclude and discovery.redact of the workloads file (#902)"
front_excluded() {
  rt exec "$(c front)" python3 -c '
import urllib.request
text = urllib.request.urlopen("http://127.0.0.1:15100/metrics", timeout=5).read().decode()
print(int(sum(float(l.split()[-1]) for l in text.splitlines() if l.startswith("mimic_tls_connections_total") and "interception=\"excluded\"" in l)))'
}
set_front '.mode = "discovery" | del(.mock) | .tls = {"exclude": ["cache"]} | .discovery = {"redact": ["badge"]}'
wait_for 60 live || fail "dcp_23: discovery with tls.exclude and discovery.redact: no live call"
excluded_before=$(front_excluded)
[[ $(tcp front tls cache) == ok ]] || fail "dcp_23: tls.exclude: TLS to cache failed"
excluded_ok() { [[ $(front_excluded) -gt $excluded_before ]]; }
wait_for 30 excluded_ok || fail "dcp_23: tls.exclude: cache was not counted as excluded"
front_discovery() {
  rt exec "$(c front)" python3 -c '
import urllib.request
print(urllib.request.urlopen("http://127.0.0.1:15100/discovery", timeout=5).read().decode())'
}
# /discovery holds only what the sidecar has not sent yet (§6.1), so each try makes the call again.
redact_seen() {
  [[ $(get front "http://users:8080/users/1?badge=secret-value&note=visible-value") == 200 ]] || return 1
  front_discovery > "$WORK/discovery"
  grep -qF "visible-value" "$WORK/discovery"
}
wait_for 30 redact_seen || fail "dcp_23: discovery.redact: call was not recorded in /discovery"
! grep -qF "secret-value" "$WORK/discovery" \
  || fail "dcp_23: discovery.redact: redacted query value leaked into /discovery"
set_front 'del(.tls) | del(.discovery)'
echo "ok dcp_23: tls.exclude and discovery.redact"

for mode in none discovery; do
  set_front ".mode = \"$mode\" | del(.mock)"
  wait_for 60 live || fail "dcp_21: $mode: no live call"
  data || fail "dcp_21: $mode: PostgreSQL and the server that speaks first"
  pool || fail "dcp_21: $mode: a pool of 10 connections"
  [[ $(tcp front ws events) == ok ]] || fail "dcp_21: $mode: a WebSocket of front"
  [[ $(tcp front tls cache) == ok ]] || fail "dcp_21: $mode: TLS from the first byte, but not HTTP"
  [[ $(tcp users ws front) == ok ]] || fail "dcp_21: $mode: a WebSocket to front"
done
# The same connections after a pause: psql prints the process of its connection two times.
psql -c 'select pg_backend_pid()' -c "\\! sleep $IDLE" -c 'select pg_backend_pid()' > "$WORK/idle.db" & idle_db=$!
tcp front first events "$IDLE" > "$WORK/idle.first" & idle_first=$!
tcp front ws events "$IDLE" > "$WORK/idle.ws" & idle_ws=$!
wait "$idle_db" "$idle_first" "$idle_ws" || true
[[ $(wc -l < "$WORK/idle.db") == 2 && $(sort -u "$WORK/idle.db" | wc -l) == 1 ]] || fail "dcp_21: the idle connection of PostgreSQL: $(xargs < "$WORK/idle.db")"
[[ $(< "$WORK/idle.first") == ok ]] || fail "dcp_21: the idle connection of the server that speaks first: $(< "$WORK/idle.first")"
[[ $(< "$WORK/idle.ws") == ok ]] || fail "dcp_21: the idle WebSocket: $(< "$WORK/idle.ws")"
rt rm -f "$P-db-1" "$P-events-1" "$P-ws-1" >/dev/null
echo "ok dcp_21: $IDLE s without a byte"

log "dcp_21: mimic beside a service of an existing project, with the commands of the wiki page"
dc down -v >/dev/null 2>&1
page() { wiki "$1" > "$WORK/up.log" 2>&1 || { cat "$WORK/up.log" >&2; fail "dcp_21: the command of the page with '$1'"; }; }
api() { [[ $(curl -s -o /dev/null --max-time 5 -w '%{http_code}' http://127.0.0.1:8001/users/1) == 200 ]]; }
sql() { docker compose exec -T db psql -X -At -U postgres -c "$1"; }
cd "$WORK/scripts/e2e/compose/myapp"
export COMPOSE_PROJECT_NAME=myapp MIMIC=$WORK
docker compose up -d --wait >/dev/null 2>&1 || fail "dcp_21: the project does not start before mimic"
sql 'create table kept (id int); insert into kept values (7)' >/dev/null
cp "$OLDPWD/examples/docker-compose/mimic/workloads.json" "$WORK/examples/docker-compose/mimic/workloads.json"
page 'examples/docker-compose/mimic" .'
page "s/front/api/g"
# The step that the page asks to do by hand: the ports of api, where the two numbers are different.
ports=$(sed -n '/^  api:/,/^  db:/s/^ *ports: //p' compose.yaml)
sed -i "/^  api-mimic-pod:/,/networks:/s/ports: .*/ports: $ports/" compose.mimic.yaml
[[ $(docker compose -f compose.yaml -f compose.mimic.yaml config --format json | jq -c '.services["api-mimic-pod"].ports[0] | [.published, .target]') == '["8001",80]' ]] \
  || fail "dcp_21: the ports of the holder"
page ">> .env"
page 'docker compose up -d --wait'
wait_for 60 api || fail "dcp_21: the API does not answer with mimic"
api_listed() { curl -fsS "$UI/v1/workloads/local/api/endpoints" | jq -e 'any(.endpoints[]; .template == "/users/{users_id}")' >/dev/null; }
wait_for 60 api_listed || fail "dcp_21: the API is not recorded"
[[ $(rt run --rm --network "container:myapp-api-mimic-pod-1" --user 70 "$PG_IMAGE" psql -X -At -h db -U postgres -c 'select id from kept') == 7 ]] \
  || fail "dcp_21: no database behind the API"
page 'dashboards" mimic-monitoring/'
wait_for 60 scraped api || fail "dcp_26: the targets are: $(prom up)"
wait_for 60 all_dashboards || fail "dcp_26: the dashboards are: $(dashboards)"
page 'docker volume rm myapp_mimic-prometheus'
wait_for 60 api || fail "dcp_26: the API does not answer without the monitoring"
[[ ! -e mimic-monitoring && ! -e compose.mimic-monitoring.yaml && -z $(rt volume ls -q | grep '^myapp.*prometheus' || true)$(rt ps -aq --filter 'name=^myapp-mimic-(prometheus|grafana)') ]] \
  || fail "dcp_26: a part of the monitoring is left"
echo "ok dcp_26: the graphs of an existing project"
# An item with a wrong name: the project is healthy, and only the check of the page shows that nothing is mocked.
set_api() { sed -i -e "s/\"name\": \"[a-z]*\"/\"name\": \"$1\"/" -e "s/\"deployment\": \"[a-z]*\"/\"deployment\": \"$1\"/" -e 's/"mode": "[a-z]*"/"mode": "mock"/' mimic/workloads.json; }
set_api wrong
refused_name() { rt logs myapp-api-mimic-1 2>&1 | grep 'egress pull failed' | found 403; }
wait_for 60 refused_name || fail "dcp_21: a wrong name gives no 403 in the log of the sidecar"
docker compose up -d --wait >/dev/null 2>&1 || fail "dcp_21: up with a wrong name"
sleep 15
! active api || fail "dcp_21: the check of the page accepts a wrong name"
echo "with a wrong name, the check of the page gives: $(xargs < "$WORK/active")"
set_api api
wait_for 60 active api || fail "dcp_21: the check of the page with the correct name: $(xargs < "$WORK/active")"
page 'docker volume rm myapp_mimic-valkey'
wait_for 30 api || fail "dcp_21: the API does not answer without mimic"
[[ $(sql 'select id from kept') == 7 ]] || fail "dcp_21: the removal of mimic lost the data of the database"
[[ -z $(rt volume ls -q | grep '^myapp.*mimic' || true)$(rt ps -aq --filter 'name=^myapp.*mimic') ]] || fail "dcp_21: a part of mimic is left"
docker compose down -v >/dev/null 2>&1
export COMPOSE_PROJECT_NAME=$P
cd "$OLDPWD"
echo "ok dcp_21: an existing project"

log "dcp_22: the first start in mock, with a Valkey that starts late"
dc down -v >/dev/null 2>&1
# The part before wrote the file of the example again. A sidecar with no item is never ready (#900).
add_back
set_front '.mode = "mock" | del(.mock)'
COMPOSE_FILE=$THREE:../../scripts/e2e/compose/late-valkey.yaml dc up -d >/dev/null 2>&1 & up=$!
# Nothing is recorded, so each call of front must get 599 from its first second. An exec before the start gives no line.
: > "$WORK/late"
end=$((SECONDS + 120))
while (( SECONDS < end )) && [[ $(grep -cvE '^fail' "$WORK/late") -lt 15 ]]; do
  get front "$USERS" >> "$WORK/late" 2>/dev/null || true
  sleep 1
done
wait "$up" || fail "dcp_22: up with a late Valkey"
sleep 1
got="$(sort "$WORK/late" | uniq -c | xargs), and the real services got $(hits) requests"
[[ $(hits) == 0 && $(sort -u "$WORK/late") == "599 miss" ]] || fail "dcp_22: front got: $got"
echo "ok dcp_22: front got: $got"

log "dcp_22: a wrong name at the first start: front does not start, and the recovery of the page works"
dc down -v >/dev/null 2>&1
rename_front() { set_items "(.items[] | select(.metadata.name == \"$1\")) |= (.metadata.name = \"$2\" | .spec.deployment = \"$2\")"; }
rename_front front wrong
if dc up -d --wait >/dev/null 2>&1; then fail "dcp_22: the project starts with a wrong name"; fi
[[ $(rt inspect -f '{{.State.Running}}' "$(c front)") == false ]] || fail "dcp_22: front runs with a wrong name"
[[ $(hits) == 0 ]] || fail "dcp_22: with a wrong name, the real services got $(hits) requests"
rename_front wrong front
dc down >/dev/null 2>&1
dc up -d --wait >/dev/null 2>&1 || fail "dcp_22: the project does not start with the correct name"
echo "ok dcp_22: a wrong name"

log "dcp_17: the holder cannot install the rules"
dc down -v >/dev/null 2>&1
if COMPOSE_FILE=$THREE:../../scripts/e2e/compose/no-rules.yaml dc up -d --wait >/dev/null 2>&1; then
  fail "dcp_17: the project starts with no rules"
fi
rt logs "$(c front-mimic-pod)" 2>&1 | found '"level":"ERROR"' || fail "dcp_17: the holder wrote no error"
[[ $(rt inspect -f '{{.State.Running}}' "$(c front)") == false ]] || fail "dcp_17: front runs with no rules"
[[ $(laptop /front/users/1) == 000 ]] || fail "dcp_17: front answers with no rules"
echo "ok dcp_17: no rules"

echo
echo "ok e2e-compose: all checks passed on $R"
