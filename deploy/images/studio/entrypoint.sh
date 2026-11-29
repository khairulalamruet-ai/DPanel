#!/bin/sh
# Built Panel's start of the Tabularis web server: the drivers the image carries are linked
# into the plugin folder Tabularis reads (under $HOME, the account's own volume), then the
# official entrypoint runs. Nothing else differs from the official image.
set -eu
plugins="${HOME:-/data}/.local/share/tabularis/plugins"
mkdir -p "$(dirname "$plugins")"
if [ ! -L "$plugins" ]; then
    rm -rf "$plugins"
    ln -s /usr/lib/builtpanel-studio/plugins "$plugins"
fi
exec tini -- docker-entrypoint.sh "$@"
