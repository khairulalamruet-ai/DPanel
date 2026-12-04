#!/usr/bin/env bash
# The addresses the panel puts on interfaces (T20.03), for real, on the build box, as root (sudo):
# a dummy interface with one address of its own; the privileged helper runs `ip` directly.
# Checks: addresses are added, the panel's own are taken off again, the one that was there before
# stays, a missing interface is reported, a bad address is refused, and the panel's addresses come
# back when the helper starts after they were flushed.
# `deploy/dev/remote.sh sh "sudo -n bash deploy/dev/addresses-live.sh"`
set -uo pipefail
BIN=/home/dev/target-rust/debug
SOCK=/tmp/bp-addr-helper.sock; STATEDIR=/tmp/bp-addr-state; STATE=$STATEDIR/addresses.json; IF=bpt0
runuser -u dev -- bash -lc 'cd ~/work/${BP_WORK:-DHPanel-claude-ssl} && . ~/.cargo/env && CARGO_TARGET_DIR=~/target-rust SQLX_OFFLINE=true cargo build -q -p builtpanel-priv-helper 2>&1 | tail -3'
cleanup() { ip link delete "$IF" 2>/dev/null; rm -f "$STATE" "$SOCK"; rmdir "$STATEDIR" 2>/dev/null; }
cleanup
ip link add $IF type dummy && ip link set $IF up && ip addr add 192.0.2.1/24 dev $IF
start() {
  rm -f $SOCK
  $BIN/builtpanel-priv-helper --socket $SOCK --agent-user dev --tenants-root /srv/tenants-live \
    --direct-server-tools --addresses-state $STATE >> /tmp/bp-addr-helper.log 2>&1 &
  HP=$!
  for _ in $(seq 1 30); do [ -S $SOCK ] && break; sleep 0.2; done
  sleep 0.5
}
ask() { # $1: the items as JSON
  runuser -u dev -- python3 -c '
import json, socket, sys
s = socket.socket(socket.AF_UNIX); s.connect(sys.argv[1])
s.sendall((json.dumps({"id": "t1", "action": {"type": "set_addresses", "items": json.loads(sys.argv[2])}}) + "\n").encode())
print(s.makefile().readline().strip())' $SOCK "$1"
}
has() { ip -o addr show dev $IF | grep -q " $1/"; }
FAIL=0
check() { if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; FAIL=1; fi; }
: > /tmp/bp-addr-helper.log
start
A=$(ask '[{"interface":"bpt0","address":"192.0.2.10","prefix":24},{"interface":"bpt0","address":"192.0.2.1","prefix":24},{"interface":"bpt0","address":"2001:db8:1::10","prefix":64}]')
echo "   answer: $A"
check "added: the IPv4 address" 'has 192.0.2.10'
check "added: the IPv6 address" 'has 2001:db8:1::10'
check "answered with nothing failed" '[[ "$A" == *"\"failed\":[]"* ]]'
A=$(ask '[]')
check "taken off: the panel IPv4 address" '! has 192.0.2.10'
check "taken off: the panel IPv6 address" '! has 2001:db8:1::10'
check "kept: the address that was there before" 'has 192.0.2.1'
A=$(ask '[{"interface":"nosuch0","address":"192.0.2.20","prefix":24}]')
echo "   answer: $A"
check "a missing interface is reported" '[[ "$A" == *"192.0.2.20"* ]]'
A=$(ask '[{"interface":"bpt0","address":"127.0.0.2","prefix":8}]')
echo "   answer: $A"
check "a loopback address is refused" '[[ "$A" == *"invalid_arguments"* ]] && ! has 127.0.0.2'
A=$(ask '[{"interface":"bpt0","address":"192.0.2.10","prefix":24}]')
kill $HP 2>/dev/null; sleep 0.5
ip addr del 192.0.2.10/24 dev $IF
check "flushed before the restart" '! has 192.0.2.10'
start
check "put back when the helper starts" 'has 192.0.2.10'
kill $HP 2>/dev/null; sleep 0.3
echo "== helper log:"; grep -E "set_addresses" /tmp/bp-addr-helper.log | sed 's/^/   /' | tail -8
cleanup
[ $FAIL -eq 0 ] && echo "ALL OK" || { echo "SOME FAILED"; exit 1; }
