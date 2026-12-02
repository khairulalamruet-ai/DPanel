#!/usr/bin/env bash
# Keeps the agent's rootless Podman network definitions outside /var/lib (run as root; safe to
# repeat). Podman 4.9's rootless network namespace cannot see network definitions under /var/lib,
# where the agent's home (and so Podman's default network folder) is: a container on any network
# but the default one then fails to start ("unable to find network ... network not found"). The
# definitions are kept in /var/opt/builtpanel-agent/podman-networks instead and the agent's
# containers.conf says so.
#
#   podman-networks.sh AGENT_USER
set -euo pipefail
AGENT_USER="${1:?usage: podman-networks.sh AGENT_USER}"
uid="$(id -u "$AGENT_USER")"
home="$(getent passwd "$AGENT_USER" | cut -d: -f6)"
[ -n "$home" ] && [ -d "$home" ] || { echo "podman-networks.sh: $AGENT_USER has no home" >&2; exit 1; }
dir=/var/opt/builtpanel-agent/podman-networks
old="$home/.local/share/containers/storage/networks"
conf="$home/.config/containers/containers.conf"
install -d -m 0755 -o root -g root /var/opt/builtpanel-agent
install -d -m 0700 -o "$AGENT_USER" -g "$AGENT_USER" "$dir"
# The networks made so far come along (a copy; Podman reads only the new folder from now on).
if [ -d "$old" ]; then
    for f in "$old"/*.json; do
        [ -f "$f" ] || continue
        [ -f "$dir/$(basename "$f")" ] || install -m 0644 -o "$AGENT_USER" -g "$AGENT_USER" "$f" "$dir/"
    done
fi
if grep -qs '^network_config_dir' "$conf"; then
    exit 0
fi
install -d -m 0755 -o "$AGENT_USER" -g "$AGENT_USER" "$home/.config" "$home/.config/containers"
tmp="$(mktemp)"
{
    [ -f "$conf" ] && grep -v '^\[network\]$' "$conf" || true
    printf '\n# Built Panel: Podman 4.9 cannot see network definitions under /var/lib from its rootless\n'
    printf '# network namespace (podman-networks.sh).\n[network]\nnetwork_config_dir = "%s"\n' "$dir"
} > "$tmp"
install -m 0644 -o "$AGENT_USER" -g "$AGENT_USER" "$tmp" "$conf"
rm -f "$tmp"
# Podman picks the setting up when it next starts; a rootless network namespace made before
# keeps the old view, so it is let go when no container is running.
as_agent() {
    (cd / && runuser -u "$AGENT_USER" -- env HOME="$home" XDG_RUNTIME_DIR="/run/user/$uid" \
        DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus" "$@")
}
if [ -d "/run/user/$uid" ] && [ -z "$(as_agent podman ps -q 2>/dev/null)" ]; then
    as_agent podman system migrate > /dev/null 2>&1 || true
    pkill -u "$AGENT_USER" -x slirp4netns 2> /dev/null || true
fi
echo "podman-networks.sh: the agent's Podman networks are kept in $dir"
