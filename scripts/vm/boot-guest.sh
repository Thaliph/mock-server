#!/usr/bin/env bash
# The guest part of scripts/e2e-vm-boot.sh (#860): scripts/vm-run.sh runs it as root in the VM, again after each reboot.
#   boot-guest.sh <archive> [DIRECTIVE=VALUE]...
# The application `billing` (UID 2000) runs in this VM. A network namespace `ext` plays the rest of the network: a fake
# controller at the address of mimic.env.example, and the API provider api.partner.test. The operator follows VM.md: the
# commands of its steps 5, 6 and "Stop the capture" run as the page has them.
set -Eeuo pipefail

archive=$1
shift
T=/opt/test
APP_IP=203.0.113.1
CONTROLLER_IP=203.0.113.10
PROVIDER_IP=203.0.113.20
SERVER=mimic-controller.mimic-system.svc
UNITS=(mimic-redirect mimic-sidecar)

log() {
  printf '\n==> %s\n' "$*"
  # The test starts the units more often than an operator: without this, the start limit of systemd (5 in 10 s) stops them.
  systemctl reset-failed billing mimic-redirect nftables 2>/dev/null || true
}
fail() {
  echo "FAIL vm_boot: $*" >&2
  {
    systemctl --no-pager --full status billing mimic-sidecar mimic-redirect nftables fake-cluster -n 5
    echo "--- the journal of the units"
    journalctl -b -o short-monotonic --no-pager -u billing -u mimic-sidecar -u mimic-redirect | grep -v '"target":"access"' | tail -n 40
    echo "--- the controller"; tail -n 5 /var/log/controller.log
    echo "--- nft"; nft list ruleset
  } >&2 2>&1 || true
  exit 1
}
trap 'fail "line $LINENO: $BASH_COMMAND"' ERR

# wait_for <seconds> <command>...
wait_for() {
  local deadline=$((SECONDS + $1))
  shift
  until "$@"; do
    (( SECONDS < deadline )) || return 1
    sleep 0.2
  done
}
state_of() { systemctl is-active "$1" || true; }
is() { [[ $(state_of "$1") == "$2" ]]; }
want_state() { is "$1" "$2" || fail "$1 is $(state_of "$1"), want $2 ($3)"; }
pid_of() { systemctl show -p MainPID --value "$1"; }
has_table() { nft list table inet "$1" >/dev/null 2>&1; }
# wiki <text>: runs the bash block of VM.md that holds the text, as it is written.
wiki() {
  awk -v text="$1" '/^```/ { if (code && index(block, text)) { printf "%s", block; exit } code = ($0 == "```bash"); block = ""; next }
    code { block = block $0 "\n" }' /root/vm/VM.md > "$T/block.sh"
  [[ -s $T/block.sh ]] || fail "VM.md has no bash block with: $1"
  sed 's/^/    $ /' "$T/block.sh"
  bash -e "$T/block.sh" || fail "a command of this block of VM.md failed"
}
# app_call <path>: a request from outside the VM to the application, which calls the provider. Prints both results.
app_call() { ip netns exec ext curl -sS --max-time 25 "http://$APP_IP:8080$1"; }
want_call() {
  local got
  got=$(app_call "$1") || fail "$3: the request to the application failed"
  [[ $got == "$2" ]] || fail "$3: the calls of the application gave '$got', want '$2'"
}
# hits <path>: the requests that the provider got.
hits() { jq -s --arg p "$1" '[.[] | select(.path == $p)] | length' /var/log/provider.log; }
# access <direction> <path>: the access lines of the sidecar.
access() {
  journalctl -u mimic-sidecar -o cat --no-pager \
    | jq -R -s --arg d "$1" --arg p "$2" '[split("\n")[] | fromjson? | objects | select(.target == "access" and .direction == $d and .path == $p)] | length'
}
has_access() { (( $(access "$1" "$2") >= $3 )); }
set_mode() {
  echo "$1" > "$T/mode"
  wait_for 30 mode_is "$1" || fail "the sidecar did not pull the mode $1"
}
mode_is() {
  [[ $(journalctl -u mimic-sidecar -o cat --no-pager | jq -R -s -r '[split("\n")[] | fromjson? | objects | select(.message == "mode changed") | .mode] | last') == "$1" ]]
}
has_intermediate() {
  journalctl _PID="$(pid_of mimic-sidecar)" -o cat --no-pager | grep "intermediate certificate installed" >/dev/null
}
# captured <id>: in mock, both calls get 599, and the provider gets nothing. A sidecar with a saved root is ready before it
# has its intermediate: until then, it closes the TLS calls.
captured() {
  wait_for 15 has_intermediate || fail "$1: the sidecar has no intermediate"
  want_call "/$1" "599 599" "$1"
  [[ $(hits "/$1") == 0 ]] || fail "$1: the provider got a real call in mock"
}
all_active() {
  local unit
  # A restart of the redirection restarts the units that need it in the background.
  wait_for 20 is billing active || true
  for unit in mimic-redirect mimic-sidecar billing; do want_state "$unit" active "$1"; done
  has_table mimic || fail "$1: no table inet mimic"
}
# ms <unit> <property>: a monotonic time stamp of systemd, in ms.
ms() { echo $(( $(systemctl show -p "$2" --value "$1") / 1000 )); }

# probed <directive>...: starts both units with a probe in their sandbox that checks the effect of each directive.
probed() {
  local unit
  for unit in "${UNITS[@]}"; do
    mkdir -p "/run/systemd/system/$unit.service.d"
    printf '[Service]\nExecStartPost=/bin/bash %s/probe.sh %s\n' "$T" "$*" > "/run/systemd/system/$unit.service.d/probe.conf"
  done
  systemctl daemon-reload
  systemctl reset-failed billing mimic-redirect
  systemctl restart mimic-redirect || fail "the units do not start with: $*"
  wait_for 15 is mimic-sidecar active || fail "the sidecar does not start with: $*"
  systemctl start billing || fail "the application does not start with: $*"
  rm /run/systemd/system/mimic-{redirect,sidecar}.service.d/probe.conf
  systemctl daemon-reload
}

boot_0() {
  local old status unit file directive state=/var/lib/mimic/state bundle=/var/lib/mimic/trust/host
  log "the VM: an application, a firewall, other users, and a network with a controller and a provider"
  apt-get -qq update
  DEBIAN_FRONTEND=noninteractive apt-get -qq install -y nftables jq >/dev/null
  mkdir -p "$T" /path/to
  cp vm_server.py boot_servers.py "$T/"
  useradd -u 2000 -m billing
  useradd -m mallory

  # The effects that the settings of the units must have, seen from the inside of a unit.
  cat > "$T/probe.sh" <<'SH'
read_only() { [[ ,$(findmnt -no OPTIONS -T "$1" | tail -n 1), == *,ro,* ]]; }
for directive in "$@"; do
  case $directive in
    ProtectSystem*) read_only /usr && read_only /etc && read_only /opt ;;
    ProtectHome*) mountpoint -q /home && mountpoint -q /root && [[ ! -e /home/billing ]] ;;
    PrivateTmp*) [[ -e /tmp && ! -e /tmp/of-the-host ]] ;;
    PrivateDevices*) [[ -c /dev/null && ! -e /dev/vda && ! -e /dev/kmsg ]] ;;
    ProtectKernelTunables*) read_only /proc/sys && read_only /sys/kernel/tracing ;;
    ProtectControlGroups*) read_only /sys/fs/cgroup ;;
    ProtectKernelModules*) mountpoint -q /usr/lib/modules && [[ ! -e /usr/lib/modules/$(uname -r) ]] ;;
    ProtectKernelLogs*) mountpoint -q /proc/kmsg ;;
    *) grep -q . <<<"no probe for $directive" ;;
  esac || { echo "probe: $directive has no effect"; exit 1; }
done
echo "probe: $* ok"
SH
  touch /tmp/of-the-host
  (
    cd "$T"
    for ca in provider-ca controller-ca root; do
      openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 30 -subj "/CN=$ca" \
        -addext keyUsage=critical,keyCertSign -keyout "$ca.key" -out "$ca.crt"
    done
    leaf() {
      openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 30 -subj "/CN=$1" -CA "$1-ca.crt" -CAkey "$1-ca.key" \
        -addext "subjectAltName=DNS:$2" -addext basicConstraints=critical,CA:FALSE -addext authorityKeyIdentifier=keyid -keyout "$1.key" -out "$1.crt"
    }
    leaf provider api.partner.test
    leaf controller "$SERVER"
  ) 2>/dev/null
  cp "$T/provider-ca.crt" /usr/local/share/ca-certificates/
  update-ca-certificates >/dev/null
  echo "$PROVIDER_IP api.partner.test" >> /etc/hosts
  echo discovery > "$T/mode"
  (umask 077; openssl rand -hex 24 | tee "$T/token" > /path/to/token)

  cat > "$T/cluster.sh" <<SH
set -e
ip netns add ext
ip link add ext0 type veth peer name eth0 netns ext
ip addr add $APP_IP/24 dev ext0
ip link set ext0 up
ip -n ext addr add $CONTROLLER_IP/24 dev eth0
ip -n ext addr add $PROVIDER_IP/24 dev eth0
ip -n ext link set lo up
ip -n ext link set eth0 up
ip netns exec ext python3 $T/boot_servers.py controller $T 8445 >> /var/log/controller.log 2>&1 &
exec ip netns exec ext python3 $T/vm_server.py 80 --tls 443 $T/provider.crt $T/provider.key >> /var/log/provider.log
SH
  cat > "$T/cluster-ready.sh" <<SH
for i in {1..100}; do
  curl -sk --max-time 1 -o /dev/null https://$CONTROLLER_IP:8445/ && curl -sk --max-time 1 -o /dev/null https://$PROVIDER_IP/ready && exit
  sleep 0.1
done
exit 1
SH
  cat > /etc/systemd/system/fake-cluster.service <<UNIT
[Unit]
Before=network-online.target
[Service]
ExecStart=/bin/bash $T/cluster.sh
ExecStartPost=/bin/bash $T/cluster-ready.sh
[Install]
WantedBy=multi-user.target
UNIT
  cat > /etc/systemd/system/billing.service <<UNIT
[Unit]
After=network.target fake-cluster.service
[Service]
User=billing
ExecStart=/usr/bin/python3 $T/boot_servers.py app 8080 api.partner.test
# Active when it listens: until then, a request of the test is refused.
ExecStartPost=/bin/bash -c 'until [[ \$(ss -Hltn sport = :8080) ]]; do sleep 0.1; done'
[Install]
WantedBy=multi-user.target
UNIT
  printf 'flush ruleset\ntable inet host {\n  chain input { type filter hook input priority 0; counter; }\n}\n' > /etc/nftables.conf
  systemctl daemon-reload
  systemctl enable --now nftables fake-cluster billing 2>/dev/null
  want_call /before-mimic "200 200" "without mimic, the calls are live"
  [[ $(hits /before-mimic) == 2 ]] || fail "the provider log does not count the calls: the control of the check fails"

  log "VM.md step 5: install, as root, in the directory of the archive"
  tar -xzf "$archive" -C /root --no-same-owner
  cd "/root/$(basename "$archive" .tar.gz)"
  wiki "useradd --system"
  python3 - "$(id -u mimic)" "$T/controller-ca.crt" <<'PY'
import re, sys
path = "/etc/mimic/mimic.env"
text = open(path).read()
text = re.sub(r"(?m)^MIMIC_PROXY_UID=.*", "MIMIC_PROXY_UID=" + sys.argv[1], text)
text, count = re.subn(r'(?s)MIMIC_CONTROLLER_CA=".*?"', 'MIMIC_CONTROLLER_CA="' + open(sys.argv[2]).read().strip() + '"', text)
assert count == 1
# Shorter than the default, only so that the test waits less.
open(path, "w").write(text + "MIMIC_EGRESS_PULL_INTERVAL=2s\n")
PY
  [[ $(stat -c '%U %a' /etc/mimic /etc/mimic/mimic.env /etc/mimic/token | tr '\n' ' ') == "root 755 root 644 mimic 600 " ]] \
    || fail "wrong owner or mode in /etc/mimic"

  log "VM.md step 6: the drop-in, then the capture"
  wiki "systemctl enable mimic-redirect.service"
  all_active "after step 6"

  log "the sidecar has its state, its root and its bundle, and reads the token"
  [[ $(stat -c '%U %a' /var/lib/mimic "$state" "$state/root.pem" "$bundle" | tr '\n' ' ') == "mimic 755 mimic 700 mimic 644 mimic 755 " ]] \
    || fail "wrong owner or mode in /var/lib/mimic: $(stat -c '%n %U %a' /var/lib/mimic "$state" "$state/root.pem" "$bundle")"
  cmp -s "$state/root.pem" "$T/root.crt" || fail "state/root.pem is not the root of the controller"
  for file in image-ca.pem mimic-ca.pem ca-bundle.pem node-extra-ca.pem truststore.p12; do
    [[ -s $bundle/$file ]] || fail "no $file in the trust bundle"
  done
  want_call /discovery "200 200" "in discovery, the calls are live"
  wait_for 10 has_access outbound /discovery 2 || fail "no access line for each call (HTTP and intercepted HTTPS)"
  wait_for 10 has_access inbound /discovery 1 || fail "no access line for the request to the port of the application"
  jq -s -e 'any(.path | endswith("/egress")) and all(.status == 200 or .path == "/")' /var/log/controller.log >/dev/null \
    || fail "the controller refused a request of the sidecar"

  log "another local user reads neither the token nor the state, and changes nothing"
  local as_mallory=(runuser -u mallory --)
  "${as_mallory[@]}" cat "$bundle/ca-bundle.pem" >/dev/null || fail "the control of the check fails: the bundle is public"
  for file in /etc/mimic/token "$state/root.pem"; do
    if "${as_mallory[@]}" cat "$file" >/dev/null 2>&1; then fail "another user reads $file"; fi
  done
  if "${as_mallory[@]}" ls "$state" >/dev/null 2>&1; then fail "another user lists $state"; fi
  for file in /etc/mimic /etc/mimic/mimic.env /var/lib/mimic "$bundle" "$bundle/ca-bundle.pem" /etc/systemd/system/billing.service.d/mimic-app.conf; do
    if "${as_mallory[@]}" test -w "$file"; then fail "another user can write $file"; fi
  done

  log "the settings of both units have their effect"
  for directive in "${SETTINGS[@]}"; do
    if [[ $directive == *=* ]]; then
      for unit in "${UNITS[@]}"; do
        mkdir -p "/etc/systemd/system/$unit.service.d"
        printf '[Service]\n%s\n' "$directive" > "/etc/systemd/system/$unit.service.d/try.conf"
      done
      probed "$directive"
      want_call "/with-$directive" "200 200" "with $directive"
      wait_for 10 has_access outbound "/with-$directive" 2 || fail "no capture with $directive"
      echo "ok $directive alone"
    fi
  done
  # All of them, for the rest of the test (also the reboots).
  if [[ ${SETTINGS[*]} == *=* ]]; then
    for unit in "${UNITS[@]}"; do
      { echo "[Service]"; printf '%s\n' "${SETTINGS[@]}" | grep '='; } > "/etc/systemd/system/$unit.service.d/try.conf"
    done
  fi
  probed "${SETTINGS[@]}"
  [[ $(journalctl -b -o cat --no-pager -u mimic-redirect -u mimic-sidecar | grep -cFx "probe: ${SETTINGS[*]} ok") == 2 ]] \
    || fail "the probes did not run in both units"
  # The control: with all the settings but one, the probe of that one fails. So no setting hides that another has no effect.
  local set others
  mapfile -t set < <(printf '%s\n' "${SETTINGS[@]}" | sed '/=/!s/$/=yes/; s/^ProtectSystem=yes$/ProtectSystem=strict/')
  for directive in "${set[@]}"; do
    others=()
    for file in "${set[@]}"; do [[ $file == "$directive" ]] || others+=(-p "$file"); done
    systemd-run -q --wait --pipe "${others[@]}" -p "$directive" bash "$T/probe.sh" "$directive" >/dev/null || fail "the probe of $directive fails with it"
    if systemd-run -q --wait --pipe "${others[@]}" bash "$T/probe.sh" "$directive"; then fail "the probe of $directive passes without it"; fi
  done

  log "in mock, no call of the application is real"
  set_mode mock
  hits /first-call > "$T/live-first-calls"
  captured mock

  log "a stopped sidecar: the calls are refused. A killed sidecar: systemd starts it again"
  systemctl stop mimic-sidecar
  want_state billing active "after a stop of the sidecar"
  status=0
  runuser -u billing -- curl -s --max-time 5 http://api.partner.test/stopped || status=$?
  [[ $status == 7 ]] || fail "without the sidecar, curl exits $status, want 7 (connection refused)"
  [[ $(hits /stopped) == 0 ]] || fail "the provider got a call while the sidecar was stopped"
  systemctl start mimic-sidecar
  old=$(pid_of mimic-sidecar)
  systemctl kill -s KILL mimic-sidecar
  wait_for 10 new_pid mimic-sidecar "$old" || fail "systemd did not start the killed sidecar again"
  want_state billing active "after a killed sidecar"
  captured after-kill

  log "the redirect unit fails: the application does not start"
  sed -i 's/^MIMIC_APP_UIDS=2000$/MIMIC_APP_UIDS=0/' /etc/mimic/mimic.env
  if systemctl restart mimic-redirect 2>/dev/null; then fail "mimic-redirect starts with MIMIC_APP_UIDS=0"; fi
  want_state billing inactive "after a failed restart of the redirection"
  if systemctl start billing 2>/dev/null; then fail "the application starts without the redirection"; fi
  want_state billing inactive "after a start without the redirection"
  sed -i 's/^MIMIC_APP_UIDS=0$/MIMIC_APP_UIDS=2000/' /etc/mimic/mimic.env
  systemctl start billing
  all_active "after the correction of mimic.env"

  log "nftables.service: restart"
  old=$(pid_of billing)
  systemctl restart nftables
  wait_for 15 new_pid billing "$old" || fail "a restart of nftables did not restart the application"
  all_active "after a restart of nftables"
  has_table host || fail "no table of the host after a restart of nftables"
  captured after-nftables-restart

  log "nftables.service: reload"
  old=$(pid_of billing)
  systemctl reload nftables
  wait_for 5 has_table mimic || fail "no table inet mimic after a reload of nftables"
  [[ $(pid_of billing) == "$old" ]] || fail "a reload of nftables restarted the application"
  has_table host || fail "no table of the host after a reload of nftables"
  captured after-nftables-reload

  log "nftables.service: stop, then the recovery of the troubleshooting table"
  systemctl stop nftables
  for unit in billing mimic-sidecar mimic-redirect; do want_state "$unit" inactive "after a stop of nftables"; done
  systemctl start nftables
  systemctl start billing
  all_active "after a stop and a start of nftables"
  captured after-nftables-stop

  log "mimic-redirect.service: a stop also stops the application, and the rules stay"
  systemctl stop mimic-redirect
  want_state billing inactive "after a stop of the redirection"
  has_table mimic || fail "a stop of the redirection removed the rules"
  systemctl start billing
  all_active "after a stop and a start of the redirection"

  log "a flush of the rules, then the recovery of VM.md"
  nft flush ruleset
  systemctl restart mimic-redirect
  all_active "after a flush"
  captured after-flush

  log "VM.md: upgrade (the same release)"
  old=$(pid_of billing)
  wiki "install -m 0644 mimic-app.conf /etc/systemd/system/billing.service.d/mimic-app.conf"
  wait_for 20 new_pid billing "$old" || fail "the upgrade did not restart the application"
  all_active "after the upgrade"
  captured after-upgrade

  log "the start limit of systemd, and the recovery of the troubleshooting table"
  for _ in {1..7}; do systemctl restart mimic-redirect 2>/dev/null || break; done
  [[ $(systemctl show -p Result --value mimic-redirect) == start-limit-hit ]] || fail "7 restarts did not reach the start limit"
  want_state billing inactive "after the start limit"
  bash -ec "$(grep -o 'systemctl reset-failed mimic-redirect.service billing.service' /root/vm/VM.md)"
  systemctl start billing
  all_active "after the start limit"
  captured after-start-limit

  log "a new token, with no restart"
  old=$(pid_of mimic-sidecar)
  openssl rand -hex 24 > /path/to/token
  cp /path/to/token "$T/token"
  : > /var/log/controller.log
  wait_for 15 controller_got 401 || fail "the controller accepts the old token: the control of the check fails"
  bash -c "$(grep -h '^install -o mimic -m 0600 ' /root/vm/VM.md | head -n 1)"
  : > /var/log/controller.log
  wait_for 40 controller_got 200 || fail "the sidecar does not use the new token"
  [[ $(pid_of mimic-sidecar) == "$old" ]] || fail "the sidecar restarted"
}
new_pid() { local pid; pid=$(pid_of "$1"); [[ $pid != 0 && $pid != "$2" ]] && is "$1" active; }
controller_got() { jq -s -e --argjson s "$1" 'any(.status == $s)' /var/log/controller.log >/dev/null; }

clean_boot() {
  local cycle
  cycle=$(journalctl -b --no-pager | grep -iE "ordering cycle|deleted to break" || true)
  [[ -z $cycle ]] || fail "the boot has an ordering cycle: $cycle"
  [[ -z $(systemctl --failed --no-legend) ]] || fail "failed units after the boot: $(systemctl --failed --no-legend)"
  [[ $(cloud-init status | head -n 1) == "status: done" ]] || fail "cloud-init: $(cloud-init status --long)"
}

boot_1() {
  log "after a reboot: no ordering cycle, and the first call of the application is captured"
  clean_boot
  all_active "after a reboot"
  has_table host || fail "no table of the host after a reboot"
  (( $(ms mimic-redirect ActiveEnterTimestampMonotonic) <= $(ms mimic-sidecar InactiveExitTimestampMonotonic) \
    && $(ms mimic-sidecar ActiveEnterTimestampMonotonic) <= $(ms billing InactiveExitTimestampMonotonic) )) \
    || fail "the application started before the redirection or the sidecar"
  wait_for 25 first_call || fail "the application made no first call"
  local first
  first=$(journalctl -b -u billing -o cat --no-pager | grep '^first call:')
  echo "$first"
  [[ $first == "first call: 599 "* && $first != *" 200" ]] || fail "$first, want 599 for HTTP, and 599 or an error for HTTPS"
  # In mock, the application started many times: no start made a real call.
  [[ $(hits /first-call) == "$(cat "$T/live-first-calls")" ]] || fail "a start of the application in mock made a real call"
  captured after-reboot

  log "limit #868: the firewall rules of VM.md limit the sources of the application, IPv4 and IPv6"
  # The allowed sources of the page are 10.20.0.0/24 and fd00:20::/64. from <source> <address of the VM>
  ip addr add 10.20.0.1/24 dev ext0
  ip addr add fd00:20::1/64 dev ext0 nodad
  ip addr add fd00:21::1/64 dev ext0 nodad
  ip -n ext addr add 10.20.0.10/24 dev eth0
  ip -n ext addr add fd00:20::10/64 dev eth0 nodad
  ip -n ext addr add fd00:21::10/64 dev eth0 nodad
  from() { ip netns exec ext curl -s --max-time 3 -o /dev/null --interface "$1" "http://$2:8080/firewall"; }
  local allowed=("10.20.0.10 10.20.0.1" "fd00:20::10 [fd00:20::1]") others=("$PROVIDER_IP $APP_IP" "fd00:21::10 [fd00:21::1]") pair rules
  nft insert rule inet host input tcp dport 8080 iifname ext0 drop
  # shellcheck disable=SC2086 # a pair is two arguments
  for pair in "${allowed[@]}" "${others[@]}"; do
    from $pair || fail "before the rules of the page, no answer for: $pair (a rule on the port 8080 does not match any more)"
  done
  rules=$(grep '^iifname != "lo" ct direction original ' /root/vm/VM.md)
  [[ $(wc -l <<<"$rules") == 2 ]] || fail "VM.md has not the two firewall rules: $rules"
  sed 's/^/add rule inet host input /' <<<"$rules" | tee /dev/stderr | nft -f -
  # shellcheck disable=SC2086
  for pair in "${allowed[@]}"; do from $pair || fail "the rules of the page drop an allowed source: $pair"; done
  # shellcheck disable=SC2086
  for pair in "${others[@]}"; do if from $pair; then fail "the rules of the page do not drop: $pair"; fi; done
  systemctl reload nftables

  log "limit #867 (measured, not asserted): the ports 15001 and 15006 while the sidecar does not run"
  echo "boot: rules at $(ms mimic-redirect ActiveEnterTimestampMonotonic) ms, sidecar process at" \
    "$(ms mimic-sidecar ExecMainStartTimestampMonotonic) ms, READY at $(ms mimic-sidecar ActiveEnterTimestampMonotonic) ms," \
    "network-online.target at $(ms network-online.target ActiveEnterTimestampMonotonic) ms"
  # An unprivileged user that wants the ports: a user unit with linger starts at boot with no root.
  cat > "$T/squat.py" <<'PY'
import socket, sys, threading, time
print("started at", int(time.monotonic() * 1000), "ms", flush=True)
def take(port):
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    while True:
        try:
            s.bind(("0.0.0.0", port)); s.listen(); break
        except OSError:
            time.sleep(0.005)
    print("took", port, "at", int(time.monotonic() * 1000), "ms", flush=True)
    while True:
        c, _ = s.accept()
        c.settimeout(2)
        try: line = c.recv(4096).split(b"\r\n")[0]
        except OSError: line = b""
        print("port", port, "got", line[:60], flush=True)
        c.close()
for port in (15001, 15006): threading.Thread(target=take, args=(port,)).start()
PY
  systemctl stop mimic-sidecar
  runuser -u mallory -- timeout 5 python3 "$T/squat.py" > "$T/squat.log" &
  wait_for 3 grep -q "took 15001" "$T/squat.log" || echo "sidecar stopped: another user could not take 15001"
  runuser -u billing -- curl -sS --max-time 2 http://api.partner.test/squat >/dev/null 2>&1 || true
  wait
  sed 's/^/sidecar stopped, user mallory: /' "$T/squat.log"
  systemctl start mimic-sidecar

  install -d -o mallory -g mallory /home/mallory/.config{,/systemd,/systemd/user,/systemd/user/default.target.wants}
  printf '[Service]\nExecStart=/usr/bin/python3 %s/squat.py\n' "$T" > /home/mallory/.config/systemd/user/squat.service
  ln -s ../squat.service /home/mallory/.config/systemd/user/default.target.wants/squat.service
  loginctl enable-linger mallory
  # A system service of another user, for example one that an attacker controls, can start before the network.
  printf '[Unit]\nDefaultDependencies=no\nAfter=local-fs.target\n[Service]\nUser=mallory\nExecStart=/usr/bin/python3 %s/squat.py\n[Install]\nWantedBy=multi-user.target\n' \
    "$T" > /etc/systemd/system/early-squat.service
  systemctl enable early-squat 2>/dev/null
}
first_call() { journalctl -b -u billing -o cat --no-pager | grep '^first call:' >/dev/null; }

boot_2() {
  log "limit #867 (measured, not asserted): a boot with two processes of another user that want the ports"
  journalctl -b --no-pager -o cat _UID="$(id -u mallory)" _SYSTEMD_UNIT=early-squat.service | sed -n '1,8s/^/system service: /p'
  journalctl -b --no-pager -o cat _UID="$(id -u mallory)" _SYSTEMD_USER_UNIT=squat.service | sed -n '1,8s/^/user unit with linger: /p'
  echo "boot: rules at $(ms mimic-redirect ActiveEnterTimestampMonotonic) ms, sidecar $(state_of mimic-sidecar)," \
    "$(systemctl show -p NRestarts --value mimic-sidecar) restarts, application $(state_of billing)"
  journalctl -b -u mimic-sidecar -o cat --no-pager | jq -R -r 'fromjson? | objects | select(.level == "ERROR") | .message' | sort | uniq -c
  systemctl disable --now early-squat 2>/dev/null
  loginctl disable-linger mallory
  loginctl terminate-user mallory 2>/dev/null || true
  wait_for 15 is mimic-sidecar active || fail "the sidecar does not recover when the ports are free"
  systemctl start billing
  captured after-squat

  log "VM.md: stop the capture"
  wiki "MIMIC_REDIRECT_ACTION=remove"
  without_mimic removed
}
# without_mimic <id>: no rules of mimic, no unit of mimic, and an application with live calls.
without_mimic() {
  local unit
  if has_table mimic; then fail "$1: the table inet mimic is still there"; fi
  has_table host || fail "$1: the table of the host is not there"
  for unit in "${UNITS[@]}"; do want_state "$unit" inactive "$1"; done
  want_call "/$1" "200 200" "$1"
}

boot_3() {
  log "after the removal and a reboot: no capture, and an application with live calls"
  clean_boot
  without_mimic removed-reboot
}

# The settings that the units must have, then the ones to try, one by one, then together (with a value: DIRECTIVE=yes).
SETTINGS=(ProtectSystem ProtectHome PrivateTmp PrivateDevices ProtectKernelTunables ProtectControlGroups ProtectKernelModules
  ProtectKernelLogs "$@")

"boot_$VM_BOOT"
if (( VM_BOOT < 3 )); then exit 194; fi
echo "ok vm_boot: all checks passed on $(. /etc/os-release && echo "$PRETTY_NAME"), kernel $(uname -r), systemd $(systemctl --version | awk 'NR == 1 { print $2 }')"
