#!/bin/sh
# Install mesh-proxy on the Pi. Run as root from a directory holding the
# mesh-proxy binary, mesh-proxy.toml.example and this deploy/ directory
# (`just install-pi` stages exactly that).
#
#   sh deploy/install.sh [--enable]
#
# Idempotent. Never overwrites /etc/mesh-proxy/mesh-proxy.toml, and does not
# touch meshtasticd's or openhop's own config (see README).
set -eu

cd "$(dirname "$0")/.."
enable=no
[ "${1:-}" = "--enable" ] && enable=yes

[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }

install -m 0755 mesh-proxy /usr/local/bin/mesh-proxy.new
mv /usr/local/bin/mesh-proxy.new /usr/local/bin/mesh-proxy

install -d -m 0755 /etc/mesh-proxy
if [ ! -e /etc/mesh-proxy/mesh-proxy.toml ]; then
    install -m 0644 mesh-proxy.toml.example /etc/mesh-proxy/mesh-proxy.toml
    echo "installed /etc/mesh-proxy/mesh-proxy.toml (review it)"
fi
install -m 0644 mesh-proxy.toml.example /etc/mesh-proxy/mesh-proxy.toml.example

install -m 0644 deploy/mesh-proxy.service /etc/systemd/system/mesh-proxy.service
for unit in meshtasticd openhop-repeater; do
    if systemctl cat "$unit.service" >/dev/null 2>&1; then
        install -d -m 0755 "/etc/systemd/system/$unit.service.d"
        install -m 0644 "deploy/$unit.service.d/mesh-proxy.conf" \
            "/etc/systemd/system/$unit.service.d/mesh-proxy.conf"
        echo "added drop-in for $unit.service"
    fi
done
systemctl daemon-reload

if [ "$enable" = yes ]; then
    systemctl enable mesh-proxy.service
    systemctl restart mesh-proxy.service
    for unit in meshtasticd openhop-repeater; do
        if systemctl is-enabled "$unit.service" >/dev/null 2>&1; then
            systemctl restart "$unit.service"
        fi
    done
    systemctl --no-pager --lines=0 status mesh-proxy.service || true
fi
