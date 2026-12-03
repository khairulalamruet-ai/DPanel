#!/usr/bin/env bash
# The web server's stored certificates for real (T05.22), on the build box, as root (sudo): the
# privileged helper removes one name's certificate folders from a data directory that belongs to
# another user (mode 0700, as Caddy keeps it), through a worker running as that user, and
# touches nothing else. Everything lives in a temporary directory that is removed at the end.
# `deploy/dev/remote.sh sh "sudo -n bash deploy/dev/webcerts-live.sh"`
set -uo pipefail
BIN=/home/dev/target-rust/debug
TREE=$(cd "$(dirname "$0")/../.." && pwd)
SOCK=/tmp/bp-webcerts-helper.sock; DATA=/tmp/bp-webcerts-data; TR=/tmp/bp-webcerts-transfers
HB=/tmp/bp-webcerts-bin
runuser -u dev -- bash -lc "cd '$TREE' && . ~/.cargo/env && CARGO_TARGET_DIR=~/target-rust SQLX_OFFLINE=true cargo build -q -p builtpanel-priv-helper 2>&1 | tail -3"
rm -rf $SOCK $DATA $TR $HB; mkdir -p $TR; chown dev:dev $TR
# The worker re-runs the helper as Caddy's user: the program must be where that user can run it,
# as /usr/local/bin is on a server (the build's own folder is not).
install -D -m 0755 $BIN/builtpanel-priv-helper $HB/builtpanel-priv-helper
# Caddy's layout, owned by `nobody`, 0700 folders and 0600 files.
for issuer in acme-v02.api.letsencrypt.org-directory acme.zerossl.com-v2-dv90; do
  for host in a.example.com b.example.com; do
    mkdir -p $DATA/certificates/$issuer/$host
    echo cert > $DATA/certificates/$issuer/$host/$host.crt
    echo key > $DATA/certificates/$issuer/$host/$host.key
  done
done
mkdir -p $DATA/acme/acme-v02.api.letsencrypt.org-directory/users/default
echo account > $DATA/acme/acme-v02.api.letsencrypt.org-directory/users/default/default.key
chown -R nobody:nogroup $DATA 2>/dev/null || chown -R nobody:nobody $DATA
find $DATA -type d -exec chmod 700 {} +; find $DATA -type f -exec chmod 600 {} +
# As in the unit: root, but without the power to override other users' file modes.
setpriv --inh-caps=-all --bounding-set=-all,+chown,+sys_admin,+net_admin,+setuid,+setgid \
  $HB/builtpanel-priv-helper --socket $SOCK --agent-user dev --transfers-dir $TR --caddy-data $DATA \
  > /tmp/bp-webcerts-helper.log 2>&1 &
HP=$!
for _ in $(seq 1 30); do [ -S $SOCK ] && break; sleep 0.2; done
ask() { # host -> the helper's answer line
  runuser -u dev -- python3 -c '
import json, socket, sys
s = socket.socket(socket.AF_UNIX); s.connect(sys.argv[1])
s.sendall((json.dumps({"id": "live", "action": {"type": "drop_web_certificate", "host": sys.argv[2]}}) + "\n").encode())
print(s.makefile().readline().strip())' $SOCK "$1"
}
ask_read() { # host -> the helper's answer line to a read
  runuser -u dev -- python3 -c '
import json, socket, sys
s = socket.socket(socket.AF_UNIX); s.connect(sys.argv[1])
s.sendall((json.dumps({"id": "live", "action": {"type": "read_web_certificate", "host": sys.argv[2]}}) + "\n").encode())
print(s.makefile().readline().strip())' $SOCK "$1"
}
rc=0
check() { if eval "$2"; then echo "ok: $1"; else echo "FAILED: $1"; rc=1; fi; }
# Reading (T05.24): the newest issuer's copy, as the data directory's owner.
touch -d "2020-01-01" $DATA/certificates/acme.zerossl.com-v2-dv90/b.example.com/b.example.com.crt
echo new-cert > $DATA/certificates/acme-v02.api.letsencrypt.org-directory/b.example.com/b.example.com.crt
chown nobody $DATA/certificates/acme-v02.api.letsencrypt.org-directory/b.example.com/b.example.com.crt
chmod 600 $DATA/certificates/acme-v02.api.letsencrypt.org-directory/b.example.com/b.example.com.crt
echo "read answer: $(ask_read b.example.com | cut -c1-160)"
check "a stored certificate and key are read" "ask_read b.example.com | grep -q '\"certificate_pem\":\"new-cert'"
check "a name without one reads as nothing" "ask_read none.example.com | grep -q '\"ok\":true' && ! ask_read none.example.com | grep -q certificate_pem"
check "a path is refused for reading" "ask_read ../acme | grep -qi invalid"
check "reading left the files to nobody" "[ \"\$(stat -c %U $DATA/certificates/acme-v02.api.letsencrypt.org-directory/b.example.com/b.example.com.key)\" = nobody ]"
echo "answer: $(ask a.example.com)"
check "a.example.com is gone from both issuers" "[ ! -e $DATA/certificates/acme-v02.api.letsencrypt.org-directory/a.example.com ] && [ ! -e $DATA/certificates/acme.zerossl.com-v2-dv90/a.example.com ]"
check "b.example.com is kept" "[ -f $DATA/certificates/acme-v02.api.letsencrypt.org-directory/b.example.com/b.example.com.key ]"
check "the account is kept" "[ -f $DATA/acme/acme-v02.api.letsencrypt.org-directory/users/default/default.key ]"
check "what is left still belongs to nobody" "[ \"\$(stat -c %U $DATA/certificates/acme.zerossl.com-v2-dv90)\" = nobody ]"
echo "answer (not there): $(ask nothere.example.com)"
echo "answer (a path): $(ask ../acme)"
check "a path is refused" "ask ../acme | grep -qi invalid"
check "the account is still kept" "[ -f $DATA/acme/acme-v02.api.letsencrypt.org-directory/users/default/default.key ]"
grep drop_web_certificate /tmp/bp-webcerts-helper.log | tail -3 | sed 's/^/   log: /'
kill $HP 2>/dev/null; sleep 0.3
rm -rf $SOCK $DATA $TR $HB /tmp/bp-webcerts-helper.log
exit $rc
