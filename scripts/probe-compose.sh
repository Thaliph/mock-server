#!/usr/bin/env bash
# Delete this script when scripts/e2e-compose.sh covers these cases (its copy of the rules drifts).
# Probe the network assumptions of the Docker Compose local mode (#585, spec §7.12) with plain
# Docker: no mimic binary. A small Python relay stands in for the sidecar, and `nft` rules written
# to the text of §7.12 stand in for `mimic-init`. It creates one throwaway compose project and
# removes it at exit. Exit 0 means that the runtime behaves as recorded, including the two
# disproved assumptions (a passive holder fails open; rootless Podman published ports need one
# more rule). Needs Compose >= 2.24.4, and Internet access for DNS and apk. The pulled base image
# (stage e2e-app of images/Dockerfile) stays after exit.
#
#   RUNTIME=docker (default) | podman
#
# With podman, the compose provider is the Docker Compose plugin (what `podman compose` runs),
# pointed at a private `podman system service` that this script starts and stops.
set -euo pipefail

R=${RUNTIME:-docker}
[[ $R == docker || $R == podman ]] || { echo "RUNTIME must be docker or podman" >&2; exit 2; }
P=mimicprobe$$
dir=$(mktemp -d)
fails=0
service=
# Podman warnings on stderr would end up in the captured output.
rt() { if [ "$R" = podman ]; then podman --log-level=error "$@"; else docker "$@"; fi; }
compose=(docker compose)
[ "$R" = podman ] && compose=(env "DOCKER_HOST=unix://$dir/podman.sock" docker compose)

dc() { "${compose[@]}" -p "$P" --project-directory "$dir" -f "$dir/base.yaml" -f "$dir/override.yaml" "$@"; }
dcfix() { dc -f "$dir/fix.yaml" "$@"; }
cleanup() {
  trap '' INT TERM # a second Ctrl-C must not stop the removal
  dc down -v --remove-orphans -t 1 >/dev/null 2>&1 || true
  rt image rm "$P-tools" >/dev/null 2>&1 || true
  [ -z "$service" ] || kill "$service" 2>/dev/null || true
  rm -rf "$dir"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
if [ "$R" = podman ]; then
  setsid podman system service -t 0 "unix://$dir/podman.sock" >"$dir/service.log" 2>&1 &
  service=$!
  for _ in $(seq 50); do [ -S "$dir/podman.sock" ] && break; sleep 0.2; done
fi

echo "FROM $("$(dirname "$0")/pinned-image.sh" e2e-app)" >"$dir/Dockerfile"
cat >>"$dir/Dockerfile" <<'EOF'
RUN apk add --no-cache nftables iptables iproute2 bind-tools curl
COPY relay.py web.py /
COPY rules.nft rules-fix.nft /
EOF

# §7.12 "Network namespace redirection", with proxy UID 1337 and no excluded inbound port.
cat >"$dir/rules.nft" <<'EOF'
table inet mimic
delete table inet mimic
table inet mimic {
    chain inbound {
        type nat hook prerouting priority dstnat; policy accept;
        fib daddr type local meta l4proto tcp redirect to :15006
    }
    chain outbound {
        type nat hook output priority -100; policy accept;
        meta skuid 1337 return
        oifname "lo" return
        tcp dport 53 return
        ip daddr 169.254.0.0/16 return
        ip6 daddr fe80::/10 return
        meta l4proto tcp redirect to :15001
    }
    chain filter {
        type filter hook output priority filter; policy accept;
        meta skuid != 1337 udp dport 443 reject
    }
}
EOF

# Candidate fix for inbound: rootless Podman's port forwarder connects from inside the namespace to
# the namespace's own address, so that traffic passes `output` on "lo" and never `prerouting`.
sed 's/^\( *\)oifname "lo" return$/\1ip daddr != 127.0.0.0\/8 fib daddr type local meta l4proto tcp redirect to :15006\n\1ip6 daddr != ::1 fib daddr type local meta l4proto tcp redirect to :15006\n&/' \
  "$dir/rules.nft" >"$dir/rules-fix.nft"

# Fake sidecar: relays each redirected connection to its original destination and logs it.
cat >"$dir/relay.py" <<'EOF'
import os, signal, socket, struct, threading

signal.signal(signal.SIGTERM, lambda *_: os._exit(0))

def pipe(a, b):
    try:
        while data := a.recv(65536):
            b.sendall(data)
        b.shutdown(socket.SHUT_WR)
    except OSError:
        pass

def handle(c, port):
    if c.getpeername()[0].startswith("::ffff:"):  # IPv4 on the dual-stack socket
        raw = c.getsockopt(socket.SOL_IP, 80, 16)  # SO_ORIGINAL_DST
        dst = (socket.inet_ntoa(raw[4:8]), struct.unpack("!H", raw[2:4])[0])
    else:
        raw = c.getsockopt(socket.IPPROTO_IPV6, 80, 28)  # IP6T_SO_ORIGINAL_DST
        dst = (socket.inet_ntop(socket.AF_INET6, raw[8:24]), struct.unpack("!H", raw[2:4])[0])
    print(f"relay port={port} dst={dst[0]}:{dst[1]}", flush=True)
    with c, socket.create_connection(dst, 5) as up:
        t = threading.Thread(target=pipe, args=(c, up))
        t.start()
        pipe(up, c)
        t.join()

def serve(port):
    s = socket.create_server(("::", port), family=socket.AF_INET6, dualstack_ipv6=True)
    while True:
        threading.Thread(target=handle, args=(s.accept()[0], port)).start()

threading.Thread(target=serve, args=(15006,)).start()
serve(15001)
EOF

cat >"$dir/web.py" <<'EOF'
import http.server, os, socket

class S(http.server.ThreadingHTTPServer):
    address_family = socket.AF_INET6  # also IPv4 (bindv6only=0)

class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(os.environ["NAME"].encode())

S(("::", 8000), H).serve_forever()
EOF

# The developer's compose file: an app with a published port on two networks.
cat >"$dir/base.yaml" <<EOF
x-web: &web
  image: $P-tools
  pull_policy: never
  command: ["python3", "/web.py"]
  init: true
services:
  app:
    <<: *web
    environment: {NAME: app}
    restart: unless-stopped
    ports: ["127.0.0.1::8000"]
    networks: [default, backend]
  peer-a: {<<: *web, environment: {NAME: peer-a}, networks: [default]}
  peer-b: {<<: *web, environment: {NAME: peer-b}, networks: [backend]}
networks: {default: {}, backend: {}}
EOF

# The override file of the design (docs/design/docker-compose.md §7), reduced to the network parts.
cat >"$dir/override.yaml" <<EOF
services:
  ctl: {image: $P-tools, pull_policy: never, command: ["python3", "/web.py"], init: true, environment: {NAME: ctl}, networks: [mimic, other-mimic]}
  holder2: {image: $P-tools, pull_policy: never, command: ["python3", "/web.py"], init: true, environment: {NAME: holder2}, networks: [other, other-mimic]}
  holder:
    pull_policy: never
    image: $P-tools # stands for the holder image; only its namespace matters
    command: ["sleep", "infinity"]
    init: true
    dns: [1.1.1.1] # a non-loopback upstream that answers on TCP, so the result is not host-specific
    read_only: true
    cap_drop: [ALL]
    ports: ["127.0.0.1::8000"]
    networks:
      default: {aliases: [app]}
      backend: {aliases: [app]}
      mimic: {}
      six: {}
  init:
    image: $P-tools
    pull_policy: never
    command: ["nft", "-f", "/rules.nft"]
    network_mode: service:holder
    user: "0"
    read_only: true
    security_opt: ["no-new-privileges:true"]
    cap_drop: [ALL]
    cap_add: [NET_ADMIN]
    restart: "no"
  sidecar:
    image: $P-tools
    pull_policy: never
    command: ["python3", "/relay.py"]
    network_mode: service:holder
    user: "1337:65532"
    read_only: true
    cap_drop: [ALL]
    restart: unless-stopped
    depends_on: {init: {condition: service_completed_successfully}}
  app:
    network_mode: service:holder
    ports: !reset []
    networks: !reset {}
    depends_on: {sidecar: {condition: service_started}}
networks: {mimic: {internal: true}, other-mimic: {internal: true}, other: {}, six: {enable_ipv6: true}}
EOF

# The layout of the design: the holder installs the rules itself at each start (`mimic-init` hold
# mode), there is no one-shot init, and the `depends_on` items have `restart: true`. It also loads
# the extra inbound rule of rules-fix.nft.
cat >"$dir/fix.yaml" <<EOF
services:
  holder:
    command: ["sh", "-c", "nft -f /rules-fix.nft && exec sleep infinity"]
    cap_add: [NET_ADMIN]
    restart: unless-stopped
    healthcheck: {test: ["CMD", "nft", "list", "table", "inet", "mimic"], interval: 1s, retries: 10}
  init:
    command: ["true"]
  sidecar:
    healthcheck: {test: ["CMD-SHELL", "ss -Hltn | grep -q :15001"], interval: 1s, retries: 10}
    depends_on: !override
      holder: {condition: service_healthy, restart: true}
  app:
    depends_on: !override
      holder: {condition: service_healthy, restart: true}
      sidecar: {condition: service_healthy, restart: true}
EOF
# A holder that cannot install the rules is never healthy.
printf 'services:\n  holder:\n    command: ["sleep", "infinity"]\n' >"$dir/bad.yaml"

report() { # status name evidence
  [ "$1" = FAIL ] && fails=$((fails + 1))
  printf '%-4s | %s | %s\n' "$1" "$2" "$3"
}
check() { # name expected-glob actual (the whole value must match)
  local got=${3//$'\n'/ }
  # shellcheck disable=SC2053 # the right side is a pattern
  if [[ $got == $2 ]]; then report PASS "$1" "$got"; else report FAIL "$1" "want '$2', got '$got'"; fi
}
info() { report INFO "$1" "${2//$'\n'/ }"; }

cid() { dc ps -a -q "$1"; }
x() { rt exec "${XUSER[@]}" "$(cid "$1")" "${@:2}" 2>&1 || true; }
XUSER=()
get() { x "$1" curl -sS -m 5 "http://$2/"; }
relayed() { rt logs "$(cid sidecar)" 2>&1 | grep -c "relay port=$1 " || true; }
wait_relay() { # until the fake sidecar listens
  for _ in $(seq 50); do
    [[ $(x sidecar ss -Hltn) == *:15001* ]] && return 0
    sleep 0.2
  done
  return 1
}
tables() { rt run --rm --network "container:$(cid holder)" --cap-add NET_ADMIN "$P-tools" nft list tables 2>&1 || true; }
# What happens to app egress now: PROXIED, DIRECT (fail-open), BLOCKED or DOWN.
egress() {
  [ "$(rt inspect -f '{{.State.Running}}' "$(cid app)")" = true ] || { echo "DOWN (app container not running)"; return; }
  local before out
  before=$(relayed 15001)
  out=$(get app peer-a:8000)
  sleep 1 # the log driver may lag behind the response
  if [[ $out != peer-a ]]; then echo "BLOCKED ($out)"
  elif [ "$(relayed 15001)" -gt "$before" ]; then echo PROXIED
  else echo "DIRECT (fail-open)"; fi
}
resolve() { dc run --rm --no-deps -T --user 1000 init dig +short +timeout=3 +tries=1 "$@" 2>/dev/null; }
address() { # name dig-args...
  local out
  out=$(grep -E -m1 '^[0-9.]+$' <<<"$(resolve "${@:2}" || true)" || true)
  if [ -n "$out" ]; then report PASS "$1" "$out"; else report FAIL "$1" "no address"; fi
}
dns() { # phase
  address "1 DNS $1: peer-b over UDP" peer-b
  address "1 DNS $1: example.com over UDP" example.com
  address "1 DNS $1: example.com over TCP" example.com +tcp
}

echo "== environment (RUNTIME=$R)"
info "engine" "$R $(rt version -f '{{.Client.Version}}')"
info "compose" "$(docker compose version)"
if [ "$R" = podman ]; then
  info "podman" "$(podman info -f 'rootless={{.Host.Security.Rootless}} backend={{.Host.NetworkBackend}} rootless-net={{.Host.RootlessNetworkCmd}}')"
else
  info "firewall" "$(docker info 2>/dev/null | grep -i 'firewall backend' | xargs)"
fi
info "6 host iptables" "$(iptables -V 2>&1 || echo 'no iptables on the host')"

echo "== 7 !reset"
merged=$(dc config --format json | python3 -I -c 'import json,sys; a=json.load(sys.stdin)["services"]["app"]; print("ports=%s networks=%s network_mode=%s" % (a.get("ports"), a.get("networks"), a.get("network_mode")))')
check "7 !reset removes ports and networks" "ports=None networks=None network_mode=service:holder" "$merged"

rt build -q -t "$P-tools" "$dir" >/dev/null
dc up -d --quiet-pull peer-a peer-b ctl holder >/dev/null 2>&1
echo "== 1 DNS"
info "1 resolv.conf in the holder namespace" "$(rt exec "$(cid holder)" grep -E '^(nameserver|options)' /etc/resolv.conf 2>&1 || true)"
dns "before rules"
dc up -d >/dev/null 2>&1
wait_relay
check "init installed the table" "exited 0" "$(rt inspect -f '{{.State.Status}} {{.State.ExitCode}}' "$(cid init)")"
dns "after rules"
check "1 TCP port 53 does not go through the sidecar" 0 "$(rt logs "$(cid sidecar)" 2>&1 | grep -cE 'dst=[0-9.]+:53$' || true)"

echo "== 2 egress"
check "2 app (UID 0) egress is redirected" PROXIED "$(egress)"
XUSER=(--user 1000)
check "2 app (UID 1000) egress is redirected" PROXIED "$(egress)"
XUSER=(--user 1337)
out=$(egress)
check "2 UID 1337 egress is not redirected" DIRECT "${out% (fail-open)}"
XUSER=()

echo "== 3 inbound"
inbound() {
  local before out port
  port=$(dc port holder 8000 2>/dev/null || true)
  before=$(relayed 15006)
  out=$(curl -sS -m 5 "http://$port/" 2>&1 || true)
  sleep 1 # the log driver may lag behind the response
  if [[ $out == app ]] && [ "$(relayed 15006)" -gt "$before" ]; then echo "PROXIED to app via $port"
  elif [[ $out == app ]]; then echo "DIRECT (bypassed the sidecar)"
  else echo "FAILED: $out"; fi
}
# With the rules of §7.12 alone, rootless Podman's forwarder bypasses the sidecar.
published='PROXIED *' down='FAILED: *'
[ "$R" = podman ] && published='DIRECT *' down='DIRECT *'
check "3 published port, §7.12 rules only: ${published% \*}" "$published" "$(inbound)"
before=$(relayed 15006)
check "3 peer-a reaches alias app" app "$(get peer-a app:8000)"
check "3 peer-b reaches alias app" app "$(get peer-b app:8000)"
sleep 1
check "3 both went through the sidecar" 2 "$(($(relayed 15006) - before))"

echo "== 4 two networks"
check "4 app reaches peer-a (network default)" peer-a "$(get app peer-a:8000)"
check "4 app reaches peer-b (network backend)" peer-b "$(get app peer-b:8000)"
XUSER=(--user 1337)
check "4 UID 1337 reaches ctl (network mimic)" ctl "$(get sidecar ctl:8000)"
XUSER=()

echo "== 2b separation"
ip_on() { rt inspect -f "{{(index .NetworkSettings.Networks \"${P}_$2\").IPAddress}}" "$(cid "$1")"; }
reach() { # from url
  if rt exec "$(cid "$1")" curl -sS -m 4 -o /dev/null "$2" >/dev/null 2>&1; then echo reached; else echo refused; fi
}
check "2b control: a member of backend reaches peer-b by address" reached "$(reach app "http://$(ip_on peer-b backend):8000/")"
check "2b control: a member of -mimic reaches the holder by address" reached "$(reach ctl "http://$(ip_on holder mimic):8000/")"
check "2b peer-a (default) cannot reach peer-b (backend) by address" refused "$(reach peer-a "http://$(ip_on peer-b backend):8000/")"
check "2b another holder cannot reach the holder on its -mimic network" refused "$(reach holder2 "http://$(ip_on holder mimic):8000/")"
check "2b another holder reaches the controller stand-in" reached "$(reach holder2 http://ctl:8000/)"
check "2b control: a container with a normal network has Internet" reached "$(reach peer-a http://1.1.1.1/)"
check "2b a container on internal networks only has no Internet" refused "$(reach ctl http://1.1.1.1/)"
before=$(relayed 15001)
check "2b the holder still has Internet (default route not on -mimic)" reached "$(reach app http://1.1.1.1/)"
sleep 1
check "2b that call went through the sidecar" 1 "$(($(relayed 15001) - before))"

echo "== 6 coexistence"
ruleset=$(tables)
info "6 nft tables in the holder namespace" "$ruleset"
check "6 table inet mimic is installed" '*table inet mimic*' "$ruleset"
[ "$R" = podman ] || check "6 Docker DNS NAT rules stay next to it" '*table ip nat*' "$ruleset"

echo "== 5 sidecar stop and restart"
dc stop -t 1 sidecar >/dev/null 2>&1
check "5 sidecar down: app egress" 'BLOCKED*' "$(egress)"
check "5 sidecar down: published port, §7.12 rules only: ${down% \*}" "$down" "$(inbound)"
address "5 sidecar down: DNS over UDP still works" example.com
address "5 sidecar down: DNS over TCP still works" example.com +tcp
dc start sidecar >/dev/null 2>&1
wait_relay
check "5 sidecar back: app egress" PROXIED "$(egress)"

echo "== 5 holder restart (design: passive holder, one-shot init)"
rt restart -t 1 "$(cid holder)" >/dev/null
sleep 1
info "5 old app after holder restart: interfaces" "$(x app ip -o -4 addr show | awk '{print $2}')"
check "5 holder restart: old app is cut off" 'BLOCKED*' "$(egress)"
rt restart -t 1 "$(cid sidecar)" "$(cid app)" >/dev/null
wait_relay
info "5 nft tables after that restart" "$(tables)"
check "5 passive holder, then sidecar and app restart: fails OPEN" 'DIRECT *' "$(egress)"

dc stop -t 1 >/dev/null 2>&1
out=$(rt start "$(cid app)" 2>&1 || true)
info "5 app start while holder is stopped" "$out / holder is now $(rt inspect -f '{{.State.Status}}' "$(cid holder)")"

echo "== design layout: hold mode, depends_on restart: true, extra inbound rule"
dc down -t 1 >/dev/null 2>&1
dcfix up -d >/dev/null 2>&1
wait_relay
started() { rt inspect -f '{{.State.StartedAt}}' "$(cid "$1")"; }
ordered() {
  local h s a
  h=$(date -d "$(started holder | cut -d' ' -f1-3)" +%s.%N) s=$(date -d "$(started sidecar | cut -d' ' -f1-3)" +%s.%N)
  a=$(date -d "$(started app | cut -d' ' -f1-3)" +%s.%N)
  awk -v h="$h" -v s="$s" -v a="$a" 'BEGIN { printf "%s (sidecar +%.2fs, app +%.2fs after holder)", (h < s && s < a) ? "ordered" : "UNORDERED", s - h, a - h }'
}
check "design: app egress" PROXIED "$(egress)"
check "design: published port reaches app through the sidecar" 'PROXIED *' "$(inbound)"
# A call to the namespace's own non-loopback address: what rootless Podman's forwarder does.
own() { # name url
  local before
  before=$(relayed 15006)
  check "design: $1: app answers" app "$(x app curl -sS -g -m 5 "$2")"
  sleep 1
  check "design: $1: through the inbound side, no loop" 1 "$(($(relayed 15006) - before))"
}
own "app calls its own alias" http://app:8000/
v6=$(x app ip -o -6 addr show scope global | awk '{print $4}' | cut -d/ -f1 | head -1)
info "design: IPv6 address of the holder" "$v6"
own "app calls its own IPv6 address (the ip6 rule)" "http://[$v6]:8000/"
check "design: 'compose up' starts holder, sidecar, app in order" 'ordered *' "$(ordered)"
dc stop -t 1 sidecar >/dev/null 2>&1
check "design: sidecar down: published port is refused" 'FAILED: *' "$(inbound)"
dc start sidecar >/dev/null 2>&1
wait_relay
for how in restart restart restart "stop start" "stop up"; do
  name="'compose ${how/ /\' then \'compose }'"
  old=$(started holder) rc=0
  for c in $how; do
    if [ "$c" = up ]; then dcfix up -d >/dev/null 2>&1 || rc=$?; else dcfix "$c" >/dev/null 2>&1 || rc=$?; fi
  done
  wait_relay || true
  check "design: $name: exit status" 0 "$rc"
  check "design: $name: the holder was restarted" yes "$([ "$(started holder)" != "$old" ] && echo yes || echo no)"
  check "design: $name: order" 'ordered *' "$(ordered)"
  check "design: $name: app egress" PROXIED "$(egress)"
done

# SIGTERM to PID 1 from a second container in the sidecar's PID namespace (DCP-17): the process
# exits by itself, so the runtime sees no manual stop.
restarts() { rt inspect -f '{{.RestartCount}} {{.State.Status}}' "$(cid "$1")"; }
old=$(started app) rc=0
out=$(rt run --rm --pid "container:$(cid sidecar)" --network none --user 1337 --cap-drop ALL "$P-tools" \
  python3 -c 'import os; os.kill(1, 15)' 2>&1) || rc=$?
# 137: the kernel kills the sender too when PID 1 of its namespace exits.
check "design: SIGTERM to PID 1 as UID 1337, no capability: sent" '@(0|137) *' "$rc $out "
sleep 4
wait_relay || true
check "design: SIGTERM to PID 1: unless-stopped restarts the sidecar" "1 running" "$(restarts sidecar)"
check "design: SIGTERM to PID 1: the app did not restart" "$old" "$(started app)"
check "design: SIGTERM to PID 1: app egress" PROXIED "$(egress)"
# unless-stopped after a crash of the holder
x holder pkill sleep >/dev/null
sleep 5
check "design: holder crash: restart policy brings it back" "1 running" "$(restarts holder)"
check "design: holder crash: new namespace has the rules" '*table inet mimic*' "$(tables)"
info "design: holder crash: old app interfaces (F-15)" "$(x app ip -o -4 addr show | awk '{print $2}')"
check "design: holder crash: old app is cut off" 'BLOCKED*' "$(egress)"
check "design: holder crash: published port is refused" 'FAILED: *' "$(inbound)"
dcfix up -d >/dev/null 2>&1
check "design: holder crash: 'compose up -d' does not repair" 'BLOCKED*' "$(egress)"
rc=0
dcfix restart >/dev/null 2>&1 || rc=$?
wait_relay || true
check "design: holder crash: 'compose restart' exit status" 0 "$rc"
check "design: holder crash: 'compose restart' repairs" PROXIED "$(egress)"

dc down -t 1 >/dev/null 2>&1
rc=0
dc -f "$dir/fix.yaml" -f "$dir/bad.yaml" up -d >/dev/null 2>&1 || rc=$?
check "design: unhealthy holder: the holder is unhealthy" "running unhealthy" "$(rt inspect -f '{{.State.Status}} {{.State.Health.Status}}' "$(cid holder)")"
check "design: unhealthy holder: 'compose up' fails" '[1-9]*' "$rc"
check "design: unhealthy holder: app is not started" 'DOWN*' "$(egress)"
dcfix down -t 1 >/dev/null 2>&1
dc up -d >/dev/null 2>&1

if [ "$R" = docker ]; then
  echo "== control: what the pod rules (flush of nat OUTPUT) do to Docker DNS"
  dc run --rm --no-deps -T init iptables -t nat -F OUTPUT >/dev/null 2>&1
  check "flush of nat OUTPUT breaks 127.0.0.11 (why the netns target exists)" "BROKEN" \
    "$(resolve peer-a >/dev/null && echo works || echo BROKEN)"
fi
echo "== $fails check(s) failed"
[ "$fails" -eq 0 ]
