#!/usr/bin/env bash
# Upgrades a running panel server to a release (T19.11), run as root on that server from the
# unpacked release:
#
#   sudo ./release/deploy.sh [--bin-dir ./bin] [--web-dir ./web]
#
# Order: keep the old binaries, install the new ones, apply migrations, restart, wait until the
# panel is ready, then restart this server's own node services (the privileged helper, the root
# login helper and the node agent, the ones that are installed here) on their new binaries. When
# something does not come back the old binaries are put back and restarted
# (migrations only add; the previous version runs on the migrated database - a release that
# breaks that rule must say so in its changelog and is not deployed with this script).
set -euo pipefail
BIN_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/bin"
WEB_DIR=""
while [ $# -gt 0 ]; do
    case "$1" in
        --bin-dir) BIN_DIR="${2:?--bin-dir needs a folder}"; shift 2 ;;
        --web-dir) WEB_DIR="${2:?--web-dir needs a folder}"; shift 2 ;;
        *) echo "deploy.sh: unknown option $1" >&2; exit 64 ;;
    esac
done
[ "$(id -u)" -eq 0 ] || { echo "deploy.sh: run as root" >&2; exit 1; }
for b in builtpanel-control-api bpctl; do [ -x "$BIN_DIR/$b" ] || { echo "deploy.sh: $BIN_DIR/$b is missing" >&2; exit 1; }; done
KEEP="/var/lib/builtpanel/previous-release"
install -d -m 0700 "$KEEP"
# This server's node binaries: replaced only where they are installed and the release has them.
NODE_BINS=""
for b in builtpanel-priv-helper builtpanel-root-auth builtpanel-agent; do
    [ -f "/usr/local/bin/$b" ] && [ -x "$BIN_DIR/$b" ] && NODE_BINS="$NODE_BINS $b"
done
# Their services, in the order they start (the helpers before the agent that uses them).
node_units() {
    for u in builtpanel-priv-helper builtpanel-root-auth builtpanel-agent; do
        systemctl is-enabled --quiet "$u" 2> /dev/null && echo "$u"
    done
}
restart_nodes() {
    local u ok=0
    for u in $(node_units); do
        systemctl restart "$u" || ok=1
    done
    sleep 3
    for u in $(node_units); do
        systemctl is-active --quiet "$u" || { echo "deploy.sh: $u did not start" >&2; ok=1; }
    done
    return $ok
}
for b in builtpanel-control-api bpctl $NODE_BINS; do [ -f /usr/local/bin/$b ] && cp -p /usr/local/bin/$b "$KEEP/$b"; done
ready() { for _ in $(seq 1 60); do curl -fsS http://127.0.0.1:8080/api/v1/public/ready > /dev/null 2>&1 && return 0; sleep 1; done; return 1; }

echo "==> installing the new binaries"
for b in builtpanel-control-api bpctl $NODE_BINS; do install -m 0755 -o root -g root "$BIN_DIR/$b" "/usr/local/bin/$b.new" && mv -f "/usr/local/bin/$b.new" "/usr/local/bin/$b"; done
# The web interface, when the server has one (it was installed with one) and the release brings it.
WEB_ROOT=/usr/share/builtpanel/web
if [ -n "$WEB_DIR" ] && [ -d "$WEB_ROOT" ]; then
    echo "==> installing the web interface"
    for app in client admin; do
        [ -f "$WEB_DIR/web-$app" ] || continue
        rm -rf "$WEB_ROOT/$app.new" "$WEB_ROOT/$app.old"; mkdir "$WEB_ROOT/$app.new"
        tar -xzf "$WEB_DIR/web-$app" -C "$WEB_ROOT/$app.new" --no-same-owner --no-same-permissions
        [ -f "$WEB_ROOT/$app.new/index.html" ] || { echo "deploy.sh: the $app web interface has no index.html" >&2; rm -rf "$WEB_ROOT/$app.new"; continue; }
        chown -R root:root "$WEB_ROOT/$app.new"; chmod -R u=rwX,go=rX "$WEB_ROOT/$app.new"
        [ -d "$WEB_ROOT/$app" ] && mv "$WEB_ROOT/$app" "$WEB_ROOT/$app.old"
        mv "$WEB_ROOT/$app.new" "$WEB_ROOT/$app"
    done
fi
# A Podman node: its network definitions are kept where Podman's rootless network namespace sees
# them (nodes installed before this fix had them under /var/lib, where no tenant could start).
# The script comes signed in the release's bin folder; an unpacked release has it in agent/.
PODMAN_NETWORKS="$BIN_DIR/builtpanel-podman-networks.sh"
[ -f "$PODMAN_NETWORKS" ] || PODMAN_NETWORKS="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/agent/podman-networks.sh"
if [ "$(cat /etc/builtpanel/node-engine 2> /dev/null || true)" = podman ] && id builtpanel-agent > /dev/null 2>&1 \
    && [ -f "$PODMAN_NETWORKS" ]; then
    echo "==> the agent's Podman networks"
    bash "$PODMAN_NETWORKS" builtpanel-agent || echo "deploy.sh: the Podman network folder could not be set up" >&2
fi
echo "==> migrating the database"
runuser -u builtpanel -- env BUILTPANEL_CONFIG=/etc/builtpanel/control.toml /usr/local/bin/bpctl migrate
echo "==> restarting the control plane"
systemctl restart builtpanel-control-api
if ready; then
    if [ -n "$NODE_BINS" ]; then echo "==> restarting this server's node services:$NODE_BINS"; fi
    if [ -z "$NODE_BINS" ] || restart_nodes; then
        rm -rf "$WEB_ROOT/client.old" "$WEB_ROOT/admin.old"
        echo "==> the new version is up"
        exit 0
    fi
    echo "deploy.sh: a node service did not start on the new version; putting the old one back" >&2
else
    echo "deploy.sh: the new version did not become ready; putting the old one back" >&2
fi
for app in client admin; do
    [ -d "$WEB_ROOT/$app.old" ] && { rm -rf "$WEB_ROOT/$app"; mv "$WEB_ROOT/$app.old" "$WEB_ROOT/$app"; }
done
for b in builtpanel-control-api bpctl $NODE_BINS; do [ -f "$KEEP/$b" ] && install -m 0755 "$KEEP/$b" "/usr/local/bin/$b"; done
systemctl restart builtpanel-control-api
[ -z "$NODE_BINS" ] || restart_nodes || true
ready && echo "deploy.sh: the old version is running again" >&2 || echo "deploy.sh: the old version does not answer either: journalctl -u builtpanel-control-api" >&2
exit 1
