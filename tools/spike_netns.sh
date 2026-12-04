#!/usr/bin/env bash
# Reproduce the meshtasticd UDP spike inside a docker network namespace,
# sidestepping the host firewall. Run from the repo root inside `nix develop`.
#   tools/spike_netns.sh up        start meshtasticd (sim radio, UDP enabled)
#   tools/spike_netns.sh listen    print multicast traffic
#   tools/spike_netns.sh inject .. inject a fake packet (args go to udp_spike.py)
#   tools/spike_netns.sh down
set -euo pipefail
IMG=meshtastic/meshtasticd:latest
NAME=mtd-spike
VFS=${VFS:-$PWD/.spike-vfs}
PY=$(readlink -f "$(command -v python3)")

run_py() {
  docker run --rm --network "container:$NAME" -v /nix/store:/nix/store:ro \
    -v "$PWD/tools:/tools:ro" --entrypoint "$PY" "$IMG" -u /tools/udp_spike.py "$@"
}

case "${1:-}" in
  up)
    mkdir -p "$VFS"
    docker run -d --restart unless-stopped --name "$NAME" -p 127.0.0.1:4403:4403 -v "$VFS:/vfs" \
      --entrypoint meshtasticd "$IMG" -s -d /vfs -h AABBCCDDEEFF >/dev/null
    sleep 6
    meshtastic --host localhost --set lora.region US --set network.enabled_protocols 1
    echo "UDP listener starts only at boot; waiting for reboot..."
    sleep 12
    docker logs "$NAME" 2>&1 | grep -i "udp listening" | tail -1
    ;;
  listen) run_py listen ;;
  inject) shift; run_py inject "$@" ;;
  down) docker rm -f "$NAME" >/dev/null ;;
  *) sed -n '2,8p' "$0"; exit 1 ;;
esac
