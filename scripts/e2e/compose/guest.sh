#!/usr/bin/env bash
# Runs in the guest of scripts/e2e-compose-vm.sh, as root: guest.sh suite|restart IMAGE INIT_IMAGE
set -euo pipefail

mode=$1
export IMAGE=$2 INIT_IMAGE=$3
repo=/home/dev/repo
fail() { echo "FAIL $*" >&2; exit 1; }
# dev <command>: a shell command of the user dev, in the repository, with the runtime directory of the login session.
dev() {
  runuser -u dev -- env HOME=/home/dev XDG_RUNTIME_DIR="/run/user/$(id -u dev)" \
    DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$(id -u dev)/bus" IMAGE="$IMAGE" INIT_IMAGE="$INIT_IMAGE" \
    bash -c "cd $repo && $1"
}

if [[ $VM_BOOT == 0 ]]; then
  packages=(podman docker-cli docker-compose jq)
  [[ $mode == suite ]] || packages+=(moby-engine)
  dnf -q -y install "${packages[@]}" > /tmp/dnf.log 2>&1 || { tail -n 20 /tmp/dnf.log >&2; fail "dnf install"; }
  useradd -m dev
  loginctl enable-linger dev
  install -d -o dev -g dev "$repo"
  mv images.tar /home/dev/images.tar
  tar -xzf repo.tar.gz -C "$repo" --no-same-owner
  chown -R dev: /home/dev
  for _ in $(seq 30); do [[ -S /run/user/$(id -u dev)/bus ]] && break; sleep 1; done
  dev 'podman load -q -i ../images.tar' >/dev/null
fi

# The two commands of the wiki page for Podman, for each shell that uses it.
podman_env="source <(grep -E '^(systemctl --user enable --now podman.socket|export DOCKER_HOST=unix:)' docs/wiki/Docker-Compose.md)"

if [[ $mode == suite ]]; then
  echo "SELinux: $(getenforce)"
  dev "$podman_env; IDLE=20 E2E_RUNTIME=podman SKIP_BUILD=1 scripts/e2e-compose.sh"
  exit
fi

check=scripts/e2e/compose/restart.sh
if [[ $VM_BOOT == 0 ]]; then
  systemctl enable --now docker >/dev/null 2>&1
  docker load -q -i /home/dev/images.tar >/dev/null
  cd "$repo"
  bash "$check" docker start
  bash "$check" docker recover systemctl restart docker
  docker compose -p restart down -v >/dev/null 2>&1 || true
  bash "$check" docker start
  exit 194
fi
cd "$repo"
if [[ $VM_BOOT == 1 ]]; then
  bash "$check" docker recover true
  systemctl disable --now docker docker.socket >/dev/null 2>&1
  chown -R dev: "$repo" # the scenario with Docker ran as root
  dev "$podman_env; bash $check podman start"
  exit 194
fi
dev "$podman_env; bash $check podman recover true"
echo "ok compose restart: all checks passed"
