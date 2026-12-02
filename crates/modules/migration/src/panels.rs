//! Importing accounts from another panel's server over SSH (Import > Import from Webuzo, Import
//! from cPanel > Import multiple users).
//!
//! | Method | Path | Needs |
//! |---|---|---|
//! | POST | `/api/v1/admin/migration/webuzo/scan` | `admin.migration.manage` |
//! | POST | `/api/v1/admin/migration/webuzo/import` | `admin.migration.manage` |
//! | POST | `/api/v1/admin/migration/cpanel/scan` | `admin.migration.manage` |
//! | POST | `/api/v1/admin/migration/cpanel/import` | `admin.migration.manage` |
//!
//! The administrator gives the server's address, SSH port, login (root) and password. A scan first shows
//! the server's host key (nothing is sent before it is confirmed), then logs in and lists the
//! accounts. An import makes one transfer per chosen account; they are done one after the other in
//! the background: the panel logs in, builds an export of the account on the server and streams it
//! here, where the usual import reads it and carries it out.
//!
//! - Webuzo: a script reads the account's metadata from where Webuzo keeps it, dumps each
//!   database, copies the DNS zones and the crontab and packs the home folder
//!   ([`builtpanel_import::webuzo`] reads it).
//! - cPanel: `/scripts/pkgacct` makes the account's `cpmove` archive, which is streamed back
//!   ([`builtpanel_import::cpanel`] reads it).
//!
//! Nothing is written on the old server except a temporary folder under `/root` that the export
//! removes when it ends.
//!
//! The password lives in memory only, for as long as the accounts are being fetched; it is never
//! stored, logged or sent anywhere but to that server.

use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use builtpanel_database::migration_transfers::{self as store, NewTransfer, Progress, Transfer};
use builtpanel_http_kit::{AppError, FieldError, ProblemDetails};
use builtpanel_rbac::{Require, permissions::MigrationManage};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{MigrationState, MigrationTransferView, audit, exec, internal, remote, start, view};

/// Most accounts in one import.
const MAX_ACCOUNTS: usize = 200;

/// The routes.
pub fn routes() -> Router<MigrationState> {
    Router::new()
        .route("/api/v1/admin/migration/webuzo/scan", post(webuzo_scan))
        .route("/api/v1/admin/migration/webuzo/import", post(webuzo_import))
        .route("/api/v1/admin/migration/cpanel/scan", post(cpanel_scan))
        .route("/api/v1/admin/migration/cpanel/import", post(cpanel_import))
        .route("/api/v1/admin/migration/cwp/scan", post(cwp_scan))
        .route("/api/v1/admin/migration/cwp/import", post(cwp_import))
        .route(
            "/api/v1/admin/migration/directadmin/scan",
            post(directadmin_scan),
        )
        .route(
            "/api/v1/admin/migration/directadmin/import",
            post(directadmin_import),
        )
        .route("/api/v1/admin/migration/vestacp/scan", post(vestacp_scan))
        .route(
            "/api/v1/admin/migration/vestacp/import",
            post(vestacp_import),
        )
        .route("/api/v1/admin/migration/plesk/scan", post(plesk_scan))
        .route("/api/v1/admin/migration/plesk/import", post(plesk_import))
        .route(
            "/api/v1/admin/migration/ispconfig/scan",
            post(ispconfig_scan),
        )
        .route(
            "/api/v1/admin/migration/ispconfig/import",
            post(ispconfig_import),
        )
        .route(
            "/api/v1/admin/migration/interworx/scan",
            post(interworx_scan),
        )
        .route(
            "/api/v1/admin/migration/interworx/import",
            post(interworx_import),
        )
}

/// Lists the accounts of a Webuzo server: one `BP-ACCOUNT <json>` line each.
const WEBUZO_SCAN: &str = r#"[ -d /var/webuzo/users ] || { echo BP-NOT-PANEL; exit 0; }
PHP=/usr/local/emps/bin/php
[ -x "$PHP" ] || PHP=$(command -v php) || { echo BP-NO-PHP; exit 0; }
"$PHP" <<'BPEOF'
<?php
foreach (glob('/var/webuzo/users/*/info') ?: [] as $f) {
    $i = json_decode((string) @file_get_contents($f), true);
    if (!is_array($i)) continue;
    echo 'BP-ACCOUNT ', json_encode([
        'user' => basename(dirname($f)),
        'domain' => $i['domain'] ?? null,
        'email' => $i['email'] ?? null,
        'plan' => $i['plan'] ?? null,
        'owner' => $i['owner'] ?? null,
        'created' => $i['created'] ?? null,
        'domains' => is_array($i['domains'] ?? null) ? count($i['domains']) : 0,
    ]), "\n";
}
BPEOF
"#;

/// Exports one account (`__USER__`) as a tar.gz on standard output; says what it does on standard
/// error, as `BP-LOG` lines. Its temporary folder is removed however it ends.
const WEBUZO_EXPORT: &str = r#"set -u
U='__USER__'
W="/var/webuzo/users/$U"
say() { printf 'BP-LOG %s\n' "$*" >&2; }
[ -f "$W/info" ] || { say "ERROR: $U is not a Webuzo account on this server"; exit 3; }
PHP=/usr/local/emps/bin/php
[ -x "$PHP" ] || PHP=$(command -v php) || { say "ERROR: there is no PHP to read Webuzo's data with"; exit 3; }
T=$(mktemp -d /root/.builtpanel-export.XXXXXX) || { say "ERROR: no temporary folder could be made"; exit 4; }
trap 'rm -rf "$T"' EXIT
trap 'exit 1' HUP INT TERM
umask 077
cd /
X="$T/x"
mkdir -p "$X/webuzo" "$X/mysql" "$X/psql" "$X/dnszones" "$X/cron"
say "Bundling the account's metadata"
for f in info pgsql; do [ -f "$W/$f" ] && cp "$W/$f" "$X/webuzo/$f"; done
[ -f "$W/cronfile" ] && cp "$W/cronfile" "$X/cron/$U"
"$PHP" -- "$U" "$X" "$T" <<'BPEOF' || { say "ERROR: Webuzo's data could not be read"; exit 5; }
<?php
[$u, $x, $t] = array_slice($argv, 1);
$warn = function ($m) { fwrite(STDERR, "BP-LOG WARNING: $m\n"); };
$put = function ($name, $data) use ($x) { file_put_contents("$x/webuzo/$name", json_encode($data)); };
$info = json_decode((string) @file_get_contents("/var/webuzo/users/$u/info"), true) ?: [];
$home = is_string($info['homedir'] ?? null) ? $info['homedir'] : '';
if ($home === '') {
    $pw = function_exists('posix_getpwnam') ? posix_getpwnam($u) : false;
    $home = is_array($pw) ? $pw['dir'] : "/home/$u";
}
$home = rtrim($home, '/');
file_put_contents("$t/home", $home);
$rows = function ($file, $sql, $args) use ($warn) {
    try {
        $opts = [PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION];
        if (defined('PDO::SQLITE_ATTR_OPEN_FLAGS')) $opts[PDO::SQLITE_ATTR_OPEN_FLAGS] = PDO::SQLITE_OPEN_READONLY;
        $db = new PDO("sqlite:$file", null, null, $opts);
        $s = $db->prepare($sql);
        $s->execute($args);
        return $s->fetchAll(PDO::FETCH_ASSOC);
    } catch (Throwable $e) {
        $warn(basename($file) . ': ' . $e->getMessage());
        return [];
    }
};
$domains = $rows('/var/webuzo/db/domains.db', 'SELECT domain, type, path, php_version FROM domains WHERE user = ?', [$u]);
$put('domains.json', $domains);
$like = str_replace(['\\', '%', '_'], ['\\\\', '\\%', '\\_'], $home) . '/%';
$put('emails.json', $rows('/var/webuzo/db/emails.db', "SELECT emailuser, domain, password, quota_limit FROM emails WHERE home LIKE ? ESCAPE '\\'", [$like]));
$name = fn ($n) => is_string($n) && preg_match('/^[A-Za-z0-9_]{1,64}$/', $n);
$zone = fn ($d) => is_string($d) && preg_match('/^[a-z0-9][a-z0-9.-]{0,252}$/', $d);
$my = json_decode((string) @file_get_contents("/var/webuzo/users/$u/mysql"), true) ?: [];
$dbs = [];
$users = [];
foreach ($my as $v) {
    if (!is_array($v)) continue;
    foreach (array_keys(is_array($v['dbs'] ?? null) ? $v['dbs'] : []) as $n) $dbs[] = $n;
    foreach (array_keys(is_array($v['dbusers'] ?? null) ? $v['dbusers'] : []) as $n) $users[] = $n;
}
$pg = json_decode((string) @file_get_contents("/var/webuzo/users/$u/pgsql"), true) ?: [];
$pdbs = array_keys(is_array($pg['dbs'] ?? null) ? $pg['dbs'] : []);
$zones = array_map('strtolower', array_merge(
    array_column($domains, 'domain'),
    array_keys(is_array($info['domains'] ?? null) ? $info['domains'] : [])
));
$list = function ($file, $items, $ok) use ($t) {
    file_put_contents("$t/$file", implode("\n", array_values(array_unique(array_filter($items, $ok)))) . "\n");
};
$list('mysql.list', $dbs, $name);
$list('mysqlusers.list', $users, $name);
$list('psql.list', $pdbs, $name);
$list('zones.list', $zones, $zone);
BPEOF
H=$(cat "$T/home")
[ -n "$H" ] && [ -d "$H" ] || { say "ERROR: the home folder of $U was not found"; exit 3; }
B=$(basename "$H")
P=$(dirname "$H")
case "$B" in *[!A-Za-z0-9._-]*) say "ERROR: the home folder's name cannot be used"; exit 3 ;; esac
MYSQL=$(command -v mariadb || command -v mysql || true)
DUMP=$(command -v mariadb-dump || command -v mysqldump || true)
[ -n "$DUMP" ] || [ ! -s "$T/mysql.list" ] || say "WARNING: mysqldump was not found: the MySQL databases cannot be copied"
while IFS= read -r d; do
    [ -n "$d" ] || continue
    say "Dumping database: $d"
    if [ -n "$DUMP" ] && "$DUMP" --single-transaction --quick --routines --triggers --events --no-tablespaces --default-character-set=utf8mb4 "$d" > "$X/mysql/$d.sql" 2> "$T/err"; then :; else
        say "WARNING: the database $d could not be dumped: $(head -c 300 "$T/err" 2>/dev/null | tr '\n' ' ')"
        rm -f "$X/mysql/$d.sql"
    fi
done < "$T/mysql.list"
: > "$X/mysql.sql"
while IFS= read -r du; do
    [ -n "$du" ] && [ -n "$MYSQL" ] || continue
    "$MYSQL" -N -B -e "SHOW GRANTS FOR '$du'@'localhost'" 2>/dev/null | sed 's/$/;/' >> "$X/mysql.sql" || say "WARNING: the grants of $du could not be read"
done < "$T/mysqlusers.list"
while IFS= read -r d; do
    [ -n "$d" ] || continue
    say "Dumping PostgreSQL database: $d"
    if command -v pg_dump >/dev/null 2>&1 && runuser -u postgres -- pg_dump --no-owner --no-privileges "$d" > "$X/psql/$d.sql" 2> "$T/err"; then :; else
        say "WARNING: the PostgreSQL database $d could not be dumped: $(head -c 300 "$T/err" 2>/dev/null | tr '\n' ' ')"
        rm -f "$X/psql/$d.sql"
    fi
done < "$T/psql.list"
while IFS= read -r z; do
    [ -n "$z" ] || continue
    for f in "/var/named/$z.zone" "/var/named/$z.db"; do
        if [ -f "$f" ]; then cp "$f" "$X/dnszones/$z.db"; break; fi
    done
done < "$T/zones.list"
say "Streaming the account's files"
tar -czf - --numeric-owner --ignore-failed-read --transform="s|^$B/|homedir/|;s|^$B\$|homedir|" -C "$X" webuzo mysql psql dnszones cron mysql.sql -C "$P" "$B"
s=$?
[ "$s" -le 1 ] || { say "ERROR: packing the files ended with status $s"; exit "$s"; }
say "The export is complete"
"#;

/// Lists the accounts of a cPanel server (from `/var/cpanel/users`): one `BP-ACCOUNT <json>` line
/// each. cPanel always has Perl, and JSON::PP is part of it.
const CPANEL_SCAN: &str = r#"[ -d /var/cpanel/users ] || { echo BP-NOT-PANEL; exit 0; }
perl -MJSON::PP -e '
for my $f (sort glob "/var/cpanel/users/*") {
    next unless -f $f;
    open my $h, "<", $f or next;
    my (%v, $n);
    while (my $l = <$h>) {
        chomp $l;
        my ($k, $x) = split /=/, $l, 2;
        next unless defined $x;
        $v{$k} = $x;
        $n++ if $k =~ /^DNS\d*$/;
    }
    (my $u = $f) =~ s{.*/}{};
    print "BP-ACCOUNT ", JSON::PP->new->canonical->encode({
        user => $u, domain => $v{DNS}, email => $v{CONTACTEMAIL}, plan => $v{PLAN},
        owner => $v{OWNER}, created => $v{STARTDATE}, domains => $n || 0,
    }), "\n";
}'
"#;

/// Packs one cPanel account (`__USER__`) with `pkgacct` and writes the archive to standard output;
/// what pkgacct says goes to standard error as `BP-LOG` lines. Its folder is removed however it ends.
const CPANEL_EXPORT: &str = r#"set -u
U='__USER__'
say() { printf 'BP-LOG %s\n' "$*" >&2; }
[ -f "/var/cpanel/users/$U" ] || { say "ERROR: $U is not a cPanel account on this server"; exit 3; }
[ -x /scripts/pkgacct ] || { say "ERROR: /scripts/pkgacct was not found: is this a cPanel server?"; exit 3; }
T=$(mktemp -d /root/.builtpanel-export.XXXXXX) || { say "ERROR: no temporary folder could be made"; exit 4; }
trap 'rm -rf "$T"' EXIT
trap 'exit 1' HUP INT TERM
cd /
say "Packaging the account with pkgacct"
/scripts/pkgacct "$U" "$T" 2>&1 | while IFS= read -r l; do printf 'BP-LOG %s\n' "$l"; done >&2
F=""
for f in "$T/cpmove-$U.tar.gz" "$T"/*.tar.gz "$T"/*.tar; do
    if [ -s "$f" ]; then F="$f"; break; fi
done
[ -n "$F" ] || { say "ERROR: pkgacct made no archive"; exit 6; }
say "Streaming the archive ($(du -h "$F" | cut -f1))"
cat "$F" || exit 7
say "The export is complete"
"#;

/// Lists the accounts of a CWP server (from its `root_cwp` database): one `BP-TSV` line each
/// (user, domain, email, package, reseller, created). CWP versions name some columns differently,
/// so the script looks up which ones the table has (`information_schema`) instead of assuming.
const CWP_SCAN: &str = r#"MYSQL=$(command -v mariadb || command -v mysql || true)
[ -n "$MYSQL" ] || { echo BP-NOT-PANEL; exit 0; }
q() { "$MYSQL" -N -B -e "$1"; }
col() {
    for c in "$@"; do
        [ "$(q "SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = 'root_cwp' AND TABLE_NAME = 'user' AND COLUMN_NAME = '$c'" 2>/dev/null)" = "1" ] && { printf 'u.`%s`' "$c"; return 0; }
    done
    printf "''"
}
[ "$(q "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = 'root_cwp' AND TABLE_NAME = 'user'" 2>/dev/null)" = "1" ] || { echo BP-NOT-PANEL; exit 0; }
UC=$(col username user); DC=$(col domain); EC=$(col email contact_email); PC=$(col package package_id plan)
OC=$(col reseller owner); SC=$(col setup_date setup_time created date_created)
PLAN=$PC
if [ "$PC" != "''" ] && [ "$(q "SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = 'root_cwp' AND TABLE_NAME = 'packages' AND COLUMN_NAME = 'package_name'" 2>/dev/null)" = "1" ]; then
    PLAN="COALESCE((SELECT p.package_name FROM root_cwp.packages p WHERE p.id = $PC LIMIT 1), $PC)"
fi
WHEN=0
case "$SC" in
    "''") ;;
    *) TY=$(q "SELECT DATA_TYPE FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = 'root_cwp' AND TABLE_NAME = 'user' AND COLUMN_NAME = '$(printf '%s' "$SC" | sed 's/^u\.`//; s/`$//')'")
       case "$TY" in *int*) WHEN=$SC ;; *) WHEN="COALESCE(UNIX_TIMESTAMP($SC), 0)" ;; esac ;;
esac
q "SELECT $UC, $DC, $EC, $PLAN, $OC, $WHEN FROM root_cwp.user u ORDER BY 1" | awk '{ print "BP-TSV\t" $0 }'
"#;

/// Exports one CWP account (`__USER__`) as a tar.gz on standard output: its rows of CWP's own
/// tables (tab-separated), a dump of each database with the grants, the DNS zones, the crontab,
/// the home folder and each mailbox's Maildir (packed as `homedir/mail/<domain>/<local>`).
/// CWP versions differ, so nothing is assumed: the columns are looked up in
/// `information_schema` (`username`/`user`, `reseller`/`owner`, a date or a Unix time...), the
/// mailboxes come from the `postfix` database or `root_cwp.email_accounts`, and each Maildir is
/// looked for where the mailbox row says, then in `/var/vmail/<domain>/<local>` and
/// `/home/vmail/<domain>/<local>/Maildir`. It says what it does on standard error, as `BP-LOG` lines; its
/// temporary folder is removed however it ends.
const CWP_EXPORT: &str = r#"set -u
U='__USER__'
say() { printf 'BP-LOG %s\n' "$*" >&2; }
MYSQL=$(command -v mariadb || command -v mysql || true)
DUMP=$(command -v mariadb-dump || command -v mysqldump || true)
[ -n "$MYSQL" ] || { say "ERROR: the mysql client was not found: is this a CWP server?"; exit 3; }
q() { "$MYSQL" -N -B -e "$1"; }
# The first of the given columns that the table has (CWP versions name some of them differently).
col() {
    t=$1; shift
    for c in "$@"; do
        n=$(q "SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = '${t%%.*}' AND TABLE_NAME = '${t#*.}' AND COLUMN_NAME = '$c'" 2>/dev/null)
        [ "$n" = "1" ] && { printf '%s' "$c"; return 0; }
    done
    return 1
}
has() { [ "$(q "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = '${1%%.*}' AND TABLE_NAME = '${1#*.}'" 2>/dev/null)" = "1" ]; }
# A column, or an empty string when the table has none of the names.
pick() { c=$(col "$@") && printf '`%s`' "$c" || printf "''"; }
has root_cwp.user || { say "ERROR: CWP's database (root_cwp.user) was not found: is this a CWP server?"; exit 3; }
UC=$(col root_cwp.user username user) || { say "ERROR: root_cwp.user has no user name column"; exit 3; }
[ -n "$(q "SELECT \`$UC\` FROM root_cwp.user WHERE \`$UC\` = '$U'" 2>/dev/null)" ] || { say "ERROR: $U is not a CWP account on this server"; exit 3; }
H=$(getent passwd "$U" | cut -d: -f6)
[ -n "$H" ] && [ -d "$H" ] || { say "ERROR: the home folder of $U was not found"; exit 3; }
B=$(basename "$H")
P=$(dirname "$H")
case "$B" in *[!A-Za-z0-9._-]*) say "ERROR: the home folder's name cannot be used"; exit 3 ;; esac
T=$(mktemp -d /root/.builtpanel-export.XXXXXX) || { say "ERROR: no temporary folder could be made"; exit 4; }
trap 'rm -rf "$T"' EXIT
trap 'exit 1' HUP INT TERM
umask 077
cd /
X="$T/x"
mkdir -p "$X/cwp" "$X/mysql" "$X/psql" "$X/dnszones" "$X/cron"
say "Bundling the account's metadata"
# The account: user, domain, email, package name, created (Unix), home.
DC=$(pick root_cwp.user domain)
EC=$(pick root_cwp.user email contact_email)
PC=$(col root_cwp.user package package_id plan) || PC=""
SC=$(col root_cwp.user setup_date setup_time created date_created) || SC=""
PLAN="''"
if [ -n "$PC" ] && has root_cwp.packages; then
    PN=$(col root_cwp.packages package_name name) && PI=$(col root_cwp.packages id) \
      && PLAN="COALESCE((SELECT p.\`$PN\` FROM root_cwp.packages p WHERE p.\`$PI\` = u.\`$PC\` LIMIT 1), u.\`$PC\`)"
elif [ -n "$PC" ]; then
    PLAN="u.\`$PC\`"
fi
WHEN=0
if [ -n "$SC" ]; then
    TY=$(q "SELECT DATA_TYPE FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = 'root_cwp' AND TABLE_NAME = 'user' AND COLUMN_NAME = '$SC'")
    case "$TY" in *int*) WHEN="u.\`$SC\`" ;; *) WHEN="COALESCE(UNIX_TIMESTAMP(u.\`$SC\`), 0)" ;; esac
fi
q "SELECT u.\`$UC\`, $(printf '%s' "$DC" | sed 's/^`/u.`/'), $(printf '%s' "$EC" | sed 's/^`/u.`/'), $PLAN, $WHEN FROM root_cwp.user u WHERE u.\`$UC\` = '$U'" \
  | awk -v h="$H" '{ print $0 "\t" h }' > "$X/cwp/user.tsv" || { say "ERROR: the account could not be read"; exit 5; }
if has root_cwp.domains; then
    C=$(col root_cwp.domains user username) && D=$(col root_cwp.domains domain) \
      && q "SELECT \`$D\`, $(pick root_cwp.domains path docroot) FROM root_cwp.domains WHERE \`$C\` = '$U'" > "$X/cwp/domains.tsv" \
      || say "WARNING: the added domains could not be read"
fi
if has root_cwp.subdomains; then
    C=$(col root_cwp.subdomains user username) && S=$(col root_cwp.subdomains subdomain sub) && D=$(col root_cwp.subdomains domain) \
      && q "SELECT \`$S\`, \`$D\`, $(pick root_cwp.subdomains path docroot) FROM root_cwp.subdomains WHERE \`$C\` = '$U'" > "$X/cwp/subdomains.tsv" \
      || say "WARNING: the subdomains could not be read"
fi
touch "$X/cwp/domains.tsv" "$X/cwp/subdomains.tsv" "$X/cwp/emails.tsv" "$X/cwp/forwarders.tsv"
# The account's domains: the main one, the added ones and the subdomains.
{ cut -f2 "$X/cwp/user.tsv"; cut -f1 "$X/cwp/domains.tsv"; awk -F'\t' '{ if (substr($1, length($1) - length($2)) == "." $2) print $1; else print $1 "." $2 }' "$X/cwp/subdomains.tsv"; } \
  | tr 'A-Z' 'a-z' | grep -E '^[a-z0-9][a-z0-9.-]{0,252}$' | sort -u > "$T/domains.list"
IN=$(sed "s/.*/'&'/" "$T/domains.list" | paste -sd, -)
# Mailboxes: address, password hash, quota, domain, maildir. CWP keeps them in its mail server's
# `postfix` database; some versions in root_cwp.email_accounts.
if [ -n "$IN" ]; then
    if has postfix.mailbox; then
        A=$(col postfix.mailbox username email address) && D=$(col postfix.mailbox domain) \
          && q "SELECT \`$A\`, $(pick postfix.mailbox password), $(pick postfix.mailbox quota), \`$D\`, $(pick postfix.mailbox maildir) FROM postfix.mailbox WHERE \`$D\` IN ($IN)" > "$X/cwp/emails.tsv" \
          || say "WARNING: the mailboxes could not be read"
    elif has root_cwp.email_accounts; then
        A=$(col root_cwp.email_accounts email username address) && D=$(col root_cwp.email_accounts domain) \
          && q "SELECT \`$A\`, $(pick root_cwp.email_accounts password), $(pick root_cwp.email_accounts quota), \`$D\`, '' FROM root_cwp.email_accounts WHERE \`$D\` IN ($IN)" > "$X/cwp/emails.tsv" \
          || say "WARNING: the mailboxes could not be read"
    else
        say "WARNING: no table of mailboxes was found"
    fi
    if has postfix.alias; then
        A=$(col postfix.alias address) && G=$(col postfix.alias goto) && D=$(col postfix.alias domain) \
          && q "SELECT \`$A\`, \`$G\` FROM postfix.alias WHERE \`$D\` IN ($IN) AND \`$A\` <> \`$G\`" > "$X/cwp/forwarders.tsv" \
          || say "WARNING: the forwarders could not be read"
    fi
fi
# A mailbox written as its local part only gets its domain.
awk -F'\t' 'BEGIN { OFS = "\t" } { if (index($1, "@") == 0) $1 = $1 "@" $4; print }' "$X/cwp/emails.tsv" > "$T/e" && cat "$T/e" > "$X/cwp/emails.tsv"
[ -f "/var/spool/cron/$U" ] && cp "/var/spool/cron/$U" "$X/cron/$U"
while IFS= read -r z; do
    for f in "/var/named/$z.db" "/var/named/$z.zone"; do
        if [ -f "$f" ]; then cp "$f" "$X/dnszones/$z.db"; break; fi
    done
done < "$T/domains.list"
[ -n "$DUMP" ] || say "WARNING: mysqldump was not found: the databases cannot be copied"
q "SHOW DATABASES LIKE '${U}\_%'" 2>/dev/null | grep -E '^[A-Za-z0-9_]{1,64}$' > "$T/dbs.list"
while IFS= read -r d; do
    [ -n "$DUMP" ] || break
    say "Dumping database: $d"
    if "$DUMP" --single-transaction --quick --routines --triggers --events --no-tablespaces --default-character-set=utf8mb4 "$d" > "$X/mysql/$d.sql" 2> "$T/err"; then :; else
        say "WARNING: the database $d could not be dumped: $(head -c 300 "$T/err" | tr '\n' ' ')"
        rm -f "$X/mysql/$d.sql"
    fi
done < "$T/dbs.list"
: > "$X/mysql.sql"
q "SELECT DISTINCT User FROM mysql.user WHERE User LIKE '${U}\_%'" 2>/dev/null | grep -E '^[A-Za-z0-9_]{1,64}$' > "$T/users.list"
while IFS= read -r du; do
    q "SHOW GRANTS FOR '$du'@'localhost'" 2>/dev/null | sed 's/$/;/' >> "$X/mysql.sql" || say "WARNING: the grants of $du could not be read"
done < "$T/users.list"
# Each mailbox's Maildir, wherever this CWP keeps it, packed as homedir/mail/<domain>/<local>.
esc() { printf '%s' "$1" | sed 's/[.[\*^$]/\\&/g'; }
XF=""
: > "$T/vmail.args"
while IFS="$(printf '\t')" read -r addr _pw _quota dom md; do
    local_part=$(printf '%s' "${addr%@*}" | tr 'A-Z' 'a-z')
    dom=$(printf '%s' "${addr#*@}" | tr 'A-Z' 'a-z')
    printf '%s' "$local_part" | grep -Eq '^[a-z0-9._+-]{1,64}$' || continue
    printf '%s' "$dom" | grep -Eq '^[a-z0-9][a-z0-9.-]{0,252}$' || continue
    md=$(printf '%s' "${md:-}" | sed 's|^/var/vmail/||; s|/*$||')
    found=""
    for cand in "/var/vmail|$md" "/var/vmail|$dom/$local_part" "/home/vmail|$dom/$local_part/Maildir" "/home/vmail|$dom/$local_part"; do
        root=${cand%%|*}; rel=${cand#*|}
        [ -n "$rel" ] || continue
        case "$rel" in *..*|/*) continue ;; esac
        if [ -d "$root/$rel" ]; then found="$root|$rel"; break; fi
    done
    if [ -z "$found" ]; then
        say "WARNING: no mail folder was found for $local_part@$dom"
        continue
    fi
    root=${found%%|*}; rel=${found#*|}
    printf '%s\t%s\n' "$root" "$rel" >> "$T/vmail.args"
    XF="$XF;s|^$(esc "$rel")/|homedir/mail/$dom/$local_part/|;s|^$(esc "$rel")\$|homedir/mail/$dom/$local_part|"
done < "$X/cwp/emails.tsv"
set --
while IFS="$(printf '\t')" read -r root rel; do set -- "$@" -C "$root" "$rel"; done < "$T/vmail.args"
say "Streaming the account's files and mail"
tar -czf - --numeric-owner --ignore-failed-read --transform="s|^$B/|homedir/|;s|^$B\$|homedir|$XF" -C "$X" cwp mysql psql dnszones cron mysql.sql -C "$P" "$B" "$@"
s=$?
[ "$s" -le 1 ] || { say "ERROR: packing the files ended with status $s"; exit "$s"; }
say "The export is complete"
"#;

/// Lists the accounts of a DirectAdmin server (its `data/users/*/user.conf`): one `BP-TSV` line
/// each (user, domain, email, package, creator, created).
const DIRECTADMIN_SCAN: &str = r#"D=/usr/local/directadmin/data/users
[ -d "$D" ] || { echo BP-NOT-PANEL; exit 0; }
for f in "$D"/*/user.conf; do
    [ -f "$f" ] || continue
    u=$(basename "$(dirname "$f")")
    n=$(wc -l < "$D/$u/domains.list" 2>/dev/null || echo 0)
    awk -F= -v u="$u" -v n="$n" '
        { v[$1] = substr($0, index($0, "=") + 1) }
        END { printf "BP-TSV\t%s\t%s\t%s\t%s\t%s\t%s\n", u, v["domain"], v["email"], v["package"], v["creator"], v["date_created"] }
    ' "$f" | tr -d '\r'
done
"#;

/// Exports one DirectAdmin account (`__USER__`) as a tar.gz on standard output: its files of
/// DirectAdmin's data and /etc/virtual, a dump of each database (as DirectAdmin's own MySQL
/// administrator, from `conf/mysql.conf`) with the grants, the DNS zones, the crontab, the home
/// folder (the main domain's `public_html` as the web root) and the mail from `imap/`. It says
/// what it does on standard error, as `BP-LOG` lines; its temporary folder is removed however it
/// ends.
const DIRECTADMIN_EXPORT: &str = r#"set -u
U='__USER__'
say() { printf 'BP-LOG %s\n' "$*" >&2; }
D="/usr/local/directadmin/data/users/$U"
[ -f "$D/user.conf" ] || { say "ERROR: $U is not a DirectAdmin account on this server"; exit 3; }
H=$(getent passwd "$U" | cut -d: -f6)
[ -n "$H" ] && [ -d "$H" ] || { say "ERROR: the home folder of $U was not found"; exit 3; }
B=$(basename "$H")
P=$(dirname "$H")
case "$B" in *[!A-Za-z0-9._-]*) say "ERROR: the home folder's name cannot be used"; exit 3 ;; esac
T=$(mktemp -d /root/.builtpanel-export.XXXXXX) || { say "ERROR: no temporary folder could be made"; exit 4; }
trap 'rm -rf "$T"' EXIT
trap 'exit 1' HUP INT TERM
umask 077
cd /
X="$T/x"
mkdir -p "$X/directadmin/domains" "$X/directadmin/mail" "$X/mysql" "$X/psql" "$X/dnszones" "$X/cron"
say "Bundling the account's metadata"
cp "$D/user.conf" "$X/directadmin/user.conf"
printf '%s\n' "$H" > "$X/directadmin/home"
tr -d '\r' < "$D/domains.list" 2>/dev/null | grep -E '^[a-z0-9][a-z0-9.-]{0,252}$' > "$T/domains.list" || true
cp "$T/domains.list" "$X/directadmin/domains.list"
MAIN=$(awk -F= '$1 == "domain" { print $2 }' "$D/user.conf" | tr -d '\r')
while IFS= read -r d; do
    for ext in conf subdomains pointers; do
        [ -f "$D/domains/$d.$ext" ] && cp "$D/domains/$d.$ext" "$X/directadmin/domains/$d.$ext"
    done
    if [ -d "/etc/virtual/$d" ]; then
        mkdir -p "$X/directadmin/mail/$d"
        for f in passwd quota aliases; do
            [ -f "/etc/virtual/$d/$f" ] && cp "/etc/virtual/$d/$f" "$X/directadmin/mail/$d/$f"
        done
    fi
    for f in "/var/named/$d.db" "/etc/bind/$d.db" "/etc/namedb/$d.db"; do
        if [ -f "$f" ]; then cp "$f" "$X/dnszones/$d.db"; break; fi
    done
done < "$T/domains.list"
for f in "/var/spool/cron/$U" "/var/spool/cron/crontabs/$U"; do
    if [ -f "$f" ]; then cp "$f" "$X/cron/$U"; break; fi
done
# MySQL as DirectAdmin's own administrator (mysql.conf), else root's own login.
MYSQL=$(command -v mariadb || command -v mysql || true)
DUMP=$(command -v mariadb-dump || command -v mysqldump || true)
CNF="$T/my.cnf"
if [ -f /usr/local/directadmin/conf/mysql.conf ]; then
    awk -F= '$1 == "user" { u = $2 } $1 == "passwd" { p = substr($0, index($0, "=") + 1) } $1 == "host" { h = $2 }
             END { print "[client]"; print "user=" u; print "password=\"" p "\""; if (h != "") print "host=" h }' \
        /usr/local/directadmin/conf/mysql.conf > "$CNF"
else
    printf '[client]\n' > "$CNF"
fi
q() { "$MYSQL" --defaults-extra-file="$CNF" -N -B -e "$1"; }
if [ -n "$MYSQL" ]; then
    q "SHOW DATABASES LIKE '${U}\_%'" 2>/dev/null | grep -E '^[A-Za-z0-9_]{1,64}$' > "$T/dbs.list"
    [ -n "$DUMP" ] || say "WARNING: mysqldump was not found: the databases cannot be copied"
    while IFS= read -r db; do
        [ -n "$DUMP" ] || break
        say "Dumping database: $db"
        if "$DUMP" --defaults-extra-file="$CNF" --single-transaction --quick --routines --triggers --events --no-tablespaces --default-character-set=utf8mb4 "$db" > "$X/mysql/$db.sql" 2> "$T/err"; then :; else
            say "WARNING: the database $db could not be dumped: $(head -c 300 "$T/err" | tr '\n' ' ')"
            rm -f "$X/mysql/$db.sql"
        fi
    done < "$T/dbs.list"
    : > "$X/mysql.sql"
    q "SELECT DISTINCT User FROM mysql.user WHERE User LIKE '${U}\_%'" 2>/dev/null | grep -E '^[A-Za-z0-9_]{1,64}$' > "$T/users.list"
    while IFS= read -r du; do
        for host in localhost '%'; do
            q "SHOW GRANTS FOR '$du'@'$host'" 2>/dev/null | sed 's/$/;/' >> "$X/mysql.sql"
        done
    done < "$T/users.list"
else
    say "WARNING: the mysql client was not found: the databases cannot be copied"
fi
# Files: the main domain's public_html becomes the account's web root; mail comes from imap/.
esc() { printf '%s' "$1" | sed 's/[.[\*^$]/\\&/g'; }
XF="s|^$B/|homedir/|;s|^$B\$|homedir|"
if [ -n "$MAIN" ] && [ -d "$H/domains/$MAIN/public_html" ]; then
    XF="s|^$B/domains/$(esc "$MAIN")/public_html/|homedir/public_html/|;s|^$B/domains/$(esc "$MAIN")/public_html\$|homedir/public_html|;$XF"
fi
MAIL=""
if [ -d "$H/imap" ]; then
    while IFS= read -r d; do
        [ -d "$H/imap/$d" ] || continue
        MAIL="$MAIL $d"
        XF="$XF;s|^$(esc "$d")/\([a-z0-9._+-]*\)/Maildir/|homedir/mail/$d/\1/|;s|^$(esc "$d")/\([a-z0-9._+-]*\)/Maildir\$|homedir/mail/$d/\1|"
    done < "$T/domains.list"
fi
say "Streaming the account's files and mail"
# shellcheck disable=SC2086
tar -czf - --numeric-owner --ignore-failed-read --exclude="$B/imap" --exclude="$B/backups" --exclude="$B/user_backups" \
    --transform="$XF" -C "$X" directadmin mysql psql dnszones cron mysql.sql -C "$P" "$B" ${MAIL:+-C "$H/imap"} $MAIL
s=$?
[ "$s" -le 1 ] || { say "ERROR: packing the files ended with status $s"; exit "$s"; }
say "The export is complete"
"#;

/// Lists the accounts of a VestaCP (or HestiaCP) server (its `data/users/*/user.conf`): one
/// `BP-TSV` line each (user, first web domain, contact email, package).
const VESTACP_SCAN: &str = r#"V=/usr/local/vesta
[ -d "$V/data/users" ] || V=/usr/local/hestia
D="$V/data/users"
[ -d "$D" ] || { echo BP-NOT-PANEL; exit 0; }
val() { sed -n "s/^$1='\([^']*\)'.*/\1/p" "$2" 2>/dev/null | head -1 | tr -d '\t\r'; }
for f in "$D"/*/user.conf; do
    [ -f "$f" ] || continue
    u=$(basename "$(dirname "$f")")
    printf 'BP-TSV\t%s\t%s\t%s\t%s\t\t\n' "$u" "$(val DOMAIN "$D/$u/web.conf")" "$(val CONTACT "$f")" "$(val PACKAGE "$f")"
done
"#;

/// Exports one VestaCP (or HestiaCP) account (`__USER__`) as a tar.gz on standard output: its
/// files of VestaCP's data, a dump of each database (MySQL with VestaCP's own administrator
/// login from `conf/mysql.conf`, PostgreSQL as `postgres`) with the grants, the DNS zones (from
/// `~/conf/dns`), the crontab and the home folder (the main domain's `public_html` as the web
/// root, the mail in `mail/`). It says what it does on standard error, as `BP-LOG` lines; its
/// temporary folder is removed however it ends.
const VESTACP_EXPORT: &str = r#"set -u
U='__USER__'
say() { printf 'BP-LOG %s\n' "$*" >&2; }
V=/usr/local/vesta
[ -d "$V/data/users/$U" ] || V=/usr/local/hestia
D="$V/data/users/$U"
[ -f "$D/user.conf" ] || { say "ERROR: $U is not a VestaCP account on this server"; exit 3; }
H=$(getent passwd "$U" | cut -d: -f6)
[ -n "$H" ] && [ -d "$H" ] || { say "ERROR: the home folder of $U was not found"; exit 3; }
B=$(basename "$H")
P=$(dirname "$H")
case "$B" in *[!A-Za-z0-9._-]*) say "ERROR: the home folder's name cannot be used"; exit 3 ;; esac
T=$(mktemp -d /root/.builtpanel-export.XXXXXX) || { say "ERROR: no temporary folder could be made"; exit 4; }
trap 'rm -rf "$T"' EXIT
trap 'exit 1' HUP INT TERM
umask 077
cd /
X="$T/x"
mkdir -p "$X/vesta/mail" "$X/mysql" "$X/psql" "$X/dnszones" "$X/cron"
say "Bundling the account's metadata"
printf '%s\n' "$U" > "$X/vesta/user"
printf '%s\n' "$H" > "$X/vesta/home"
for f in user.conf web.conf mail.conf dns.conf db.conf; do
    [ -f "$D/$f" ] && cp "$D/$f" "$X/vesta/$f"
done
sed -n "s/^DOMAIN='\([^']*\)'.*/\1/p" "$D/web.conf" "$D/mail.conf" "$D/dns.conf" 2>/dev/null | tr 'A-Z' 'a-z' \
    | grep -E '^[a-z0-9][a-z0-9.-]{0,252}$' | sort -u > "$T/domains.list"
MAIN=$(sed -n "s/^DOMAIN='\([^']*\)'.*/\1/p" "$D/web.conf" 2>/dev/null | head -1 | tr 'A-Z' 'a-z')
while IFS= read -r d; do
    [ -f "$D/mail/$d.conf" ] && cp "$D/mail/$d.conf" "$X/vesta/mail/$d.conf"
    for f in "$H/conf/dns/$d.db" "/etc/bind/$d.db" "/var/named/$d.db"; do
        if [ -f "$f" ]; then cp "$f" "$X/dnszones/$d.db"; break; fi
    done
done < "$T/domains.list"
for f in "/var/spool/cron/$U" "/var/spool/cron/crontabs/$U"; do
    if [ -f "$f" ]; then cp "$f" "$X/cron/$U"; break; fi
done
# MySQL as VestaCP's own administrator (conf/mysql.conf), else root's own login.
MYSQL=$(command -v mariadb || command -v mysql || true)
DUMP=$(command -v mariadb-dump || command -v mysqldump || true)
CNF="$T/my.cnf"
cv() { sed -n "1s/.*\b$1='\([^']*\)'.*/\1/p" "$V/conf/mysql.conf" 2>/dev/null; }
if [ -f "$V/conf/mysql.conf" ] && [ -n "$(cv USER)" ]; then
    { echo "[client]"; echo "user=$(cv USER)"; echo "password=\"$(cv PASSWORD)\""; h=$(cv HOST); [ -z "$h" ] || echo "host=$h"; } > "$CNF"
else
    printf '[client]\n' > "$CNF"
fi
q() { "$MYSQL" --defaults-extra-file="$CNF" -N -B -e "$1"; }
: > "$X/mysql.sql"
while IFS= read -r line; do
    db=$(printf '%s' "$line" | sed -n "s/^DB='\([^']*\)'.*/\1/p")
    du=$(printf '%s' "$line" | sed -n "s/.* DBUSER='\([^']*\)'.*/\1/p")
    ty=$(printf '%s' "$line" | sed -n "s/.* TYPE='\([^']*\)'.*/\1/p")
    printf '%s' "$db" | grep -Eq '^[A-Za-z0-9_]{1,64}$' || continue
    if [ "$ty" = pgsql ]; then
        if command -v pg_dump > /dev/null; then
            say "Dumping database: $db"
            runuser -u postgres -- pg_dump --no-owner --no-privileges "$db" > "$X/psql/$db.sql" 2> "$T/err" \
                || { say "WARNING: the database $db could not be dumped: $(head -c 300 "$T/err" | tr '\n' ' ')"; rm -f "$X/psql/$db.sql"; }
        else
            say "WARNING: pg_dump was not found: the database $db cannot be copied"
        fi
        continue
    fi
    if [ -z "$MYSQL" ] || [ -z "$DUMP" ]; then
        say "WARNING: the mysql tools were not found: the database $db cannot be copied"
        continue
    fi
    say "Dumping database: $db"
    if "$DUMP" --defaults-extra-file="$CNF" --single-transaction --quick --routines --triggers --events --no-tablespaces --default-character-set=utf8mb4 "$db" > "$X/mysql/$db.sql" 2> "$T/err"; then :; else
        say "WARNING: the database $db could not be dumped: $(head -c 300 "$T/err" | tr '\n' ' ')"
        rm -f "$X/mysql/$db.sql"
    fi
    if printf '%s' "$du" | grep -Eq '^[A-Za-z0-9_]{1,64}$'; then
        for host in localhost '%'; do
            q "SHOW GRANTS FOR '$du'@'$host'" 2>/dev/null | sed 's/$/;/' >> "$X/mysql.sql"
        done
    fi
done < "$D/db.conf"
# Files: the main domain's public_html becomes the account's web root; the mail is in mail/.
esc() { printf '%s' "$1" | sed 's/[.[\*^$]/\\&/g'; }
XF="s|^$B/|homedir/|;s|^$B\$|homedir|"
if [ -n "$MAIN" ] && [ -d "$H/web/$MAIN/public_html" ]; then
    XF="s|^$B/web/$(esc "$MAIN")/public_html/|homedir/public_html/|;s|^$B/web/$(esc "$MAIN")/public_html\$|homedir/public_html|;$XF"
fi
say "Streaming the account's files and mail"
tar -czf - --numeric-owner --ignore-failed-read --exclude="$B/conf" --exclude="$B/tmp" --exclude="$B/backup" \
    --transform="$XF" -C "$X" vesta mysql psql dnszones cron mysql.sql -C "$P" "$B"
s=$?
[ "$s" -le 1 ] || { say "ERROR: packing the files ended with status $s"; exit "$s"; }
say "The export is complete"
"#;

/// Lists the subscriptions of a Plesk server (from its `psa` database, read as Plesk's MySQL
/// administrator): one `BP-TSV` line each (system user, main domain, customer email, service
/// plan, customer, created).
const PLESK_SCAN: &str = r#"PSA=/usr/local/psa
[ -d "$PSA" ] || PSA=/opt/psa
MYSQL=$(command -v mariadb || command -v mysql || true)
[ -d "$PSA" ] && [ -n "$MYSQL" ] || { echo BP-NOT-PANEL; exit 0; }
PW=$("$PSA/bin/admin" --show-password 2>/dev/null) || PW=""
[ -n "$PW" ] || PW=$(cat /etc/psa/.psa.shadow 2>/dev/null) || PW=""
export MYSQL_PWD="$PW"
q() { "$MYSQL" -uadmin -N -B psa -e "$1"; }
q "SELECT 1 FROM domains LIMIT 1" > /dev/null 2>&1 || { echo BP-NOT-PANEL; exit 0; }
PLAN="''"
q "SELECT 1 FROM Subscriptions s JOIN PlansSubscriptions p ON p.subscription_id = s.id JOIN Templates t ON t.id = p.plan_id LIMIT 1" > /dev/null 2>&1 \
  && PLAN="COALESCE((SELECT t.name FROM Subscriptions s JOIN PlansSubscriptions p ON p.subscription_id = s.id JOIN Templates t ON t.id = p.plan_id WHERE s.object_type = 'domain' AND s.object_id = d.id AND t.type = 'domain' LIMIT 1), '')"
q "SELECT su.login, d.name, COALESCE(c.email, ''), $PLAN, IF(c.type = 'admin', '', COALESCE(c.login, '')), COALESCE(UNIX_TIMESTAMP(d.cr_date), 0) FROM domains d JOIN hosting h ON h.dom_id = d.id JOIN sys_users su ON su.id = h.sys_user_id LEFT JOIN clients c ON c.id = d.cl_id WHERE d.webspace_id = 0 ORDER BY 1" \
  | awk '{ print "BP-TSV\t" $0 }'
"#;

/// Exports one Plesk subscription (its system user `__USER__`) as a tar.gz on standard output:
/// its rows of Plesk's `psa` database (tab-separated), a dump of each database with the grants,
/// the DNS zones, the crontab, the vhost folder (the main domain's document root as the web
/// root) and each mailbox's Maildir (packed as `homedir/mail/<domain>/<box>`). Mailbox
/// passwords are read with Plesk's `mail_auth_view` and hashed here (SHA-512 crypt), so no
/// password leaves the server. It says what it does on standard error, as `BP-LOG` lines; its
/// temporary folder is removed however it ends.
const PLESK_EXPORT: &str = r#"set -u
U='__USER__'
say() { printf 'BP-LOG %s\n' "$*" >&2; }
PSA=/usr/local/psa
[ -d "$PSA" ] || PSA=/opt/psa
MYSQL=$(command -v mariadb || command -v mysql || true)
DUMP=$(command -v mariadb-dump || command -v mysqldump || true)
[ -d "$PSA" ] && [ -n "$MYSQL" ] || { say "ERROR: Plesk was not found on this server"; exit 3; }
T=$(mktemp -d /root/.builtpanel-export.XXXXXX) || { say "ERROR: no temporary folder could be made"; exit 4; }
trap 'rm -rf "$T"' EXIT
trap 'exit 1' HUP INT TERM
umask 077
cd /
# Plesk's MySQL administrator, in a file only root reads.
CNF="$T/my.cnf"
PW=$("$PSA/bin/admin" --show-password 2>/dev/null) || PW=""
[ -n "$PW" ] || PW=$(cat /etc/psa/.psa.shadow 2>/dev/null) || PW=""
{ echo "[client]"; echo "user=admin"; printf 'password="%s"\n' "$(printf '%s' "$PW" | sed 's/[\\"]/\\&/g')"; } > "$CNF"
PW=""
q() { "$MYSQL" --defaults-extra-file="$CNF" -N -B psa -e "$1"; }
hascol() { [ "$(q "SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = 'psa' AND TABLE_NAME = '$1' AND COLUMN_NAME = '$2'" 2>/dev/null)" = "1" ]; }
q "SELECT 1 FROM domains LIMIT 1" > /dev/null 2>&1 || { say "ERROR: Plesk's database (psa) cannot be read"; exit 3; }
SID=$(q "SELECT id FROM sys_users WHERE login = '$U' LIMIT 1")
case "$SID" in ''|*[!0-9]*) say "ERROR: $U is not a Plesk subscription on this server"; exit 3 ;; esac
MID=$(q "SELECT d.id FROM domains d JOIN hosting h ON h.dom_id = d.id WHERE h.sys_user_id = $SID AND d.webspace_id = 0 ORDER BY d.id LIMIT 1")
case "$MID" in ''|*[!0-9]*) say "ERROR: $U has no subscription on this server"; exit 3 ;; esac
H=$(q "SELECT home FROM sys_users WHERE id = $SID")
[ -n "$H" ] && [ -d "$H" ] || H=$(getent passwd "$U" | cut -d: -f6)
[ -n "$H" ] && [ -d "$H" ] || { say "ERROR: the vhost folder of $U was not found"; exit 3; }
H=${H%/}
B=$(basename "$H")
P=$(dirname "$H")
case "$B" in *[!A-Za-z0-9._-]*|mailnames) say "ERROR: the vhost folder's name cannot be used"; exit 3 ;; esac
X="$T/x"
mkdir -p "$X/plesk" "$X/mysql" "$X/psql" "$X/dnszones" "$X/cron"
say "Bundling the subscription's metadata"
printf '%s\n' "$U" > "$X/plesk/user"
printf '%s\n' "$H" > "$X/plesk/home"
PLAN="''"
q "SELECT 1 FROM Subscriptions s JOIN PlansSubscriptions p ON p.subscription_id = s.id JOIN Templates t ON t.id = p.plan_id LIMIT 1" > /dev/null 2>&1 \
  && PLAN="COALESCE((SELECT t.name FROM Subscriptions s JOIN PlansSubscriptions p ON p.subscription_id = s.id JOIN Templates t ON t.id = p.plan_id WHERE s.object_type = 'domain' AND s.object_id = d.id AND t.type = 'domain' LIMIT 1), '')"
# The subscription: user, main domain, customer email, plan, created (Unix).
q "SELECT '$U', d.name, COALESCE(c.email, ''), $PLAN, COALESCE(UNIX_TIMESTAMP(d.cr_date), 0) FROM domains d LEFT JOIN clients c ON c.id = d.cl_id WHERE d.id = $MID" > "$X/plesk/account.tsv" \
  || { say "ERROR: the subscription could not be read"; exit 5; }
# Its domains: id, name, parent (a subdomain's domain), document root, hosting type.
PARENT=0
hascol domains parentDomainId && PARENT="COALESCE(d.parentDomainId, 0)"
q "SELECT d.id, d.name, $PARENT, COALESCE(h.www_root, ''), d.htype FROM domains d LEFT JOIN hosting h ON h.dom_id = d.id WHERE d.id = $MID OR d.webspace_id = $MID ORDER BY d.id" > "$X/plesk/domains.tsv" \
  || { say "ERROR: the domains could not be read"; exit 5; }
IDS=$(cut -f1 "$X/plesk/domains.tsv" | grep -E '^[0-9]+$' | paste -sd, -)
touch "$X/plesk/aliases.tsv" "$X/plesk/mail.tsv" "$X/plesk/forwarders.tsv" "$X/plesk/db_users.tsv"
q "SELECT a.name, d.name FROM domain_aliases a JOIN domains d ON d.id = a.dom_id WHERE a.dom_id IN ($IDS)" > "$X/plesk/aliases.tsv" \
  || say "WARNING: the domain aliases could not be read"
# Mail: local part, domain, quota (bytes), whether it keeps mail, the password's crypt hash.
q "SELECT m.mail_name, d.name, COALESCE(m.mbox_quota, -1), m.postbox, COALESCE(IF(a.type = 'crypt', a.password, ''), '') FROM mail m JOIN domains d ON d.id = m.dom_id LEFT JOIN accounts a ON a.id = m.account_id WHERE m.dom_id IN ($IDS)" > "$T/mail.tsv" \
  || say "WARNING: the mail accounts could not be read"
: > "$T/auth"
if [ -x "$PSA/admin/bin/mail_auth_view" ]; then
    "$PSA/admin/bin/mail_auth_view" 2>/dev/null | awk '/^\| *[^ |]+@[^ |]+ +\|/ {
        l = $0; sub(/^\| */, "", l); sub(/ *\|[ \t\r]*$/, "", l)
        i = index(l, "|"); a = substr(l, 1, i - 1); sub(/ +$/, "", a)
        r = substr(l, i + 1); j = index(r, "|"); p = substr(r, j + 1); sub(/^ /, "", p)
        print tolower(a) "\t" p }' > "$T/auth"
fi
command -v openssl > /dev/null || say "WARNING: openssl was not found: mailbox passwords cannot be carried over"
while IFS="$(printf '\t')" read -r box dom quota postbox hash; do
    box=$(printf '%s' "$box" | tr 'A-Z' 'a-z'); dom=$(printf '%s' "$dom" | tr 'A-Z' 'a-z')
    pw=$(awk -F'\t' -v k="$box@$dom" '$1 == k { sub(/^[^\t]*\t/, ""); print; exit }' "$T/auth")
    if [ -n "$pw" ] && command -v openssl > /dev/null; then
        hash=$(printf '%s\n' "$pw" | openssl passwd -6 -stdin 2>/dev/null) || hash=""
    fi
    case "$hash" in '$'*) ;; *) hash="" ;; esac
    printf '%s\t%s\t%s\t%s\t%s\n' "$box" "$dom" "$quota" "$postbox" "$hash" >> "$X/plesk/mail.tsv"
done < "$T/mail.tsv"
pw=""
: > "$T/auth"
# Forwarding: the single redirect, the group of addresses and the other names of a box.
{
    hascol mail redir_addr && q "SELECT m.mail_name, d.name, m.redir_addr FROM mail m JOIN domains d ON d.id = m.dom_id WHERE m.dom_id IN ($IDS) AND m.redirect = 'true' AND m.redir_addr <> ''"
    q "SELECT m.mail_name, d.name, r.address FROM mail_redir r JOIN mail m ON m.id = r.mn_id JOIN domains d ON d.id = m.dom_id WHERE m.dom_id IN ($IDS)"
    q "SELECT a.alias, d.name, CONCAT(m.mail_name, '@', d.name) FROM mail_aliases a JOIN mail m ON m.id = a.mn_id JOIN domains d ON d.id = m.dom_id WHERE m.dom_id IN ($IDS)"
} > "$X/plesk/forwarders.tsv" 2> "$T/err" || say "WARNING: some forwarders could not be read: $(head -c 300 "$T/err" | tr '\n' ' ')"
# Databases: name and kind; their users.
q "SELECT db.name, db.type FROM data_bases db WHERE db.dom_id IN ($IDS)" > "$T/dbs.tsv" || say "WARNING: the databases could not be read"
q "SELECT u.login, db.name, db.type FROM db_users u JOIN data_bases db ON db.id = u.db_id WHERE db.dom_id IN ($IDS)" > "$X/plesk/db_users.tsv" \
  || say "WARNING: the database users could not be read"
: > "$X/mysql.sql"
while IFS="$(printf '\t')" read -r db ty; do
    printf '%s' "$db" | grep -Eq '^[A-Za-z0-9_-]{1,64}$' || { say "WARNING: the database $db has a name that cannot be used"; continue; }
    if [ "$ty" = postgresql ]; then
        if command -v pg_dump > /dev/null; then
            say "Dumping database: $db"
            runuser -u postgres -- pg_dump --no-owner --no-privileges "$db" > "$X/psql/$db.sql" 2> "$T/err" \
                || { say "WARNING: the database $db could not be dumped: $(head -c 300 "$T/err" | tr '\n' ' ')"; rm -f "$X/psql/$db.sql"; }
        else
            say "WARNING: pg_dump was not found: the database $db cannot be copied"
        fi
        continue
    fi
    [ -n "$DUMP" ] || { say "WARNING: mysqldump was not found: the database $db cannot be copied"; continue; }
    say "Dumping database: $db"
    if "$DUMP" --defaults-extra-file="$CNF" --single-transaction --quick --routines --triggers --events --no-tablespaces --default-character-set=utf8mb4 "$db" > "$X/mysql/$db.sql" 2> "$T/err"; then :; else
        say "WARNING: the database $db could not be dumped: $(head -c 300 "$T/err" | tr '\n' ' ')"
        rm -f "$X/mysql/$db.sql"
    fi
done < "$T/dbs.tsv"
awk -F'\t' '$3 != "postgresql" { print $1 }' "$X/plesk/db_users.tsv" | grep -E '^[A-Za-z0-9_-]{1,64}$' | sort -u > "$T/users.list"
while IFS= read -r du; do
    for host in localhost '%' 127.0.0.1; do
        q "SHOW GRANTS FOR '$du'@'$host'" 2>/dev/null | sed 's/$/;/' >> "$X/mysql.sql"
    done
done < "$T/users.list"
# DNS zones: Plesk's BIND files, else written from its own records.
{ cut -f2 "$X/plesk/domains.tsv"; cut -f1 "$X/plesk/aliases.tsv"; } | tr 'A-Z' 'a-z' | grep -E '^[a-z0-9][a-z0-9.-]{0,252}$' | sort -u > "$T/domains.list"
while IFS= read -r z; do
    done_zone=""
    for f in "/var/named/run-root/var/$z" "/var/named/$z" "/var/lib/bind/$z" "/etc/bind/$z"; do
        if [ -f "$f" ]; then cp "$f" "$X/dnszones/$z.db"; done_zone=1; break; fi
    done
    [ -n "$done_zone" ] && continue
    q "SELECT r.host, r.type, COALESCE(r.opt, ''), r.val FROM dns_recs r JOIN dns_zone dz ON dz.id = r.dns_zone_id WHERE dz.name = '$z'" 2>/dev/null \
      | awk -F'\t' 'BEGIN { OFS = " " }
        $2 == "TXT" { v = $4; gsub(/\\/, "\\\\", v); gsub(/"/, "\\\"", v); print $1, "IN", "TXT", "\"" v "\""; next }
        $2 == "MX" || $2 == "SRV" { print $1, "IN", $2, $3, $4; next }
        $2 ~ /^(A|AAAA|CNAME|NS|CAA|PTR)$/ { print $1, "IN", $2, $4 }' > "$T/zone"
    [ -s "$T/zone" ] && cp "$T/zone" "$X/dnszones/$z.db"
done < "$T/domains.list"
for f in "/var/spool/cron/crontabs/$U" "/var/spool/cron/$U"; do
    if [ -f "$f" ]; then cp "$f" "$X/cron/$U"; break; fi
done
# Files: the main domain's document root becomes the web root; each mailbox's Maildir goes to
# homedir/mail/<domain>/<box>.
esc() { printf '%s' "$1" | sed 's/[.[\*^$|]/\\&/g'; }
XF=""
: > "$T/mail.args"
while IFS="$(printf '\t')" read -r box dom _quota postbox _hash; do
    [ "$postbox" = true ] || continue
    printf '%s' "$box" | grep -Eq '^[a-z0-9._+-]{1,64}$' || continue
    printf '%s' "$dom" | grep -Eq '^[a-z0-9][a-z0-9.-]{0,252}$' || continue
    rel="mailnames/$dom/$box/Maildir"
    if [ -d "/var/qmail/$rel" ]; then
        printf '%s\n' "$rel" >> "$T/mail.args"
        XF="$XF;s|^$(esc "$rel")/|homedir/mail/$dom/$box/|;s|^$(esc "$rel")\$|homedir/mail/$dom/$box|"
    else
        say "WARNING: no mail folder was found for $box@$dom"
    fi
done < "$X/plesk/mail.tsv"
ROOT=$(awk -F'\t' -v m="$MID" '$1 == m { print $4 }' "$X/plesk/domains.tsv")
ROOT=${ROOT%/}
case "$ROOT" in
    "$H"/*) R=${ROOT#"$H"/}
        XF="s|^$(esc "$B/$R")/|homedir/public_html/|;s|^$(esc "$B/$R")\$|homedir/public_html|$XF" ;;
esac
XF="$XF;s|^$(esc "$B")/|homedir/|;s|^$(esc "$B")\$|homedir|"
set --
while IFS= read -r rel; do set -- "$@" "$rel"; done < "$T/mail.args"
say "Streaming the subscription's files and mail"
tar -czf - --numeric-owner --ignore-failed-read --anchored --exclude="$B/logs" --exclude="$B/tmp" \
    --transform="${XF#;}" -C "$X" plesk mysql psql dnszones cron mysql.sql -C "$P" "$B" ${1+-C /var/qmail} "$@"
s=$?
[ "$s" -le 1 ] || { say "ERROR: packing the files ended with status $s"; exit "$s"; }
say "The export is complete"
"#;

/// Lists the clients of an ISPConfig server (from its `dbispconfig` database, read with the
/// MySQL login ISPConfig keeps in `server/lib/mysql_clientdb.conf`): one `BP-TSV` line each
/// (client, first website or mail domain, email, limit template, reseller, created).
const ISPCONFIG_SCAN: &str = r#"I=/usr/local/ispconfig
[ -d "$I/server/lib" ] || { echo BP-NOT-PANEL; exit 0; }
MYSQL=$(command -v mariadb || command -v mysql || true)
[ -n "$MYSQL" ] || { echo BP-NOT-PANEL; exit 0; }
v() { sed -n "s/^[[:space:]]*\$$1[[:space:]]*=[[:space:]]*'\(.*\)';.*/\1/p" "$2" 2>/dev/null | head -1 | sed 's/\\\(.\)/\1/g'; }
c() { sed -n "s/^[[:space:]]*\$conf\['$1'\][[:space:]]*=[[:space:]]*'\(.*\)';.*/\1/p" "$I/server/lib/config.inc.php" 2>/dev/null | head -1 | sed 's/\\\(.\)/\1/g'; }
DB=$(c db_database); [ -n "$DB" ] || DB=dbispconfig
CU=$(v clientdb_user "$I/server/lib/mysql_clientdb.conf"); [ -n "$CU" ] || CU=root
export MYSQL_PWD="$(v clientdb_password "$I/server/lib/mysql_clientdb.conf")"
q() { "$MYSQL" -u"$CU" -N -B "$DB" -e "$1"; }
q "SELECT 1 FROM client LIMIT 1" > /dev/null 2>&1 || { echo BP-NOT-PANEL; exit 0; }
q "SELECT c.username,
    COALESCE((SELECT w.domain FROM web_domain w JOIN sys_group g ON g.groupid = w.sys_groupid WHERE g.client_id = c.client_id AND w.type = 'vhost' ORDER BY w.domain_id LIMIT 1),
             (SELECT m.domain FROM mail_domain m JOIN sys_group g ON g.groupid = m.sys_groupid WHERE g.client_id = c.client_id ORDER BY m.domain_id LIMIT 1), ''),
    COALESCE(c.email, ''),
    COALESCE((SELECT t.template_name FROM client_template t WHERE t.template_id = c.template_master), ''),
    COALESCE((SELECT r.username FROM client r WHERE r.client_id = c.parent_client_id AND c.parent_client_id > 0), ''),
    0
  FROM client c ORDER BY 1" | awk '{ print "BP-TSV\t" $0 }'
"#;

/// Exports one ISPConfig client (`__USER__`) as a tar.gz on standard output: its rows of
/// ISPConfig's database (tab-separated), a dump of each database with the grants, the DNS zones
/// (written from ISPConfig's records), the cron jobs, the client folder
/// (`/var/www/clients/client<id>`: one `web<n>` folder per website, the main one's `web` folder
/// as the web root) and each mailbox's Maildir (packed as `homedir/mail/<domain>/<box>`). It
/// says what it does on standard error, as `BP-LOG` lines; its temporary folder is removed
/// however it ends.
const ISPCONFIG_EXPORT: &str = r#"set -u
U='__USER__'
say() { printf 'BP-LOG %s\n' "$*" >&2; }
I=/usr/local/ispconfig
MYSQL=$(command -v mariadb || command -v mysql || true)
DUMP=$(command -v mariadb-dump || command -v mysqldump || true)
[ -d "$I/server/lib" ] && [ -n "$MYSQL" ] || { say "ERROR: ISPConfig was not found on this server"; exit 3; }
T=$(mktemp -d /root/.builtpanel-export.XXXXXX) || { say "ERROR: no temporary folder could be made"; exit 4; }
trap 'rm -rf "$T"' EXIT
trap 'exit 1' HUP INT TERM
umask 077
cd /
v() { sed -n "s/^[[:space:]]*\$$1[[:space:]]*=[[:space:]]*'\(.*\)';.*/\1/p" "$2" 2>/dev/null | head -1 | sed 's/\\\(.\)/\1/g'; }
c() { sed -n "s/^[[:space:]]*\$conf\['$1'\][[:space:]]*=[[:space:]]*'\(.*\)';.*/\1/p" "$I/server/lib/config.inc.php" 2>/dev/null | head -1 | sed 's/\\\(.\)/\1/g'; }
DB=$(c db_database); [ -n "$DB" ] || DB=dbispconfig
CNF="$T/my.cnf"
CU=$(v clientdb_user "$I/server/lib/mysql_clientdb.conf"); [ -n "$CU" ] || CU=root
{ echo "[client]"; echo "user=$CU"; printf 'password="%s"\n' "$(v clientdb_password "$I/server/lib/mysql_clientdb.conf" | sed 's/[\\"]/\\&/g')"; } > "$CNF"
q() { "$MYSQL" --defaults-extra-file="$CNF" -N -B "$DB" -e "$1"; }
q "SELECT 1 FROM client LIMIT 1" > /dev/null 2>&1 || { say "ERROR: ISPConfig's database cannot be read"; exit 3; }
CID=$(q "SELECT client_id FROM client WHERE username = '$U' LIMIT 1")
case "$CID" in ''|*[!0-9]*) say "ERROR: $U is not an ISPConfig client on this server"; exit 3 ;; esac
GID=$(q "SELECT groupid FROM sys_group WHERE client_id = $CID LIMIT 1")
case "$GID" in ''|*[!0-9]*) say "ERROR: the group of $U was not found"; exit 3 ;; esac
H=/var/www/clients/client$CID
X="$T/x"
mkdir -p "$X/ispconfig" "$X/mysql" "$X/psql" "$X/dnszones" "$X/cron"
say "Bundling the client's metadata"
printf '%s\n' "$U" > "$X/ispconfig/user"
printf '%s\n' "$H" > "$X/ispconfig/home"
# The client: user, email, limit template.
q "SELECT username, COALESCE(email, ''), COALESCE((SELECT t.template_name FROM client_template t WHERE t.template_id = c.template_master), '') FROM client c WHERE client_id = $CID" > "$X/ispconfig/account.tsv" \
  || { say "ERROR: the client could not be read"; exit 5; }
# Websites and the other web domains: id, domain, type, parent, document root, web folder.
q "SELECT domain_id, domain, type, COALESCE(parent_domain_id, 0), COALESCE(document_root, ''), COALESCE(web_folder, '') FROM web_domain WHERE sys_groupid = $GID ORDER BY domain_id" > "$X/ispconfig/web_domains.tsv" \
  || say "WARNING: the websites could not be read"
q "SELECT domain FROM mail_domain WHERE sys_groupid = $GID ORDER BY domain_id" > "$X/ispconfig/mail_domains.tsv" \
  || say "WARNING: the mail domains could not be read"
# Mailboxes: address, password hash, quota (bytes), mail folder.
q "SELECT email, COALESCE(password, ''), COALESCE(quota, 0), COALESCE(maildir, '') FROM mail_user WHERE sys_groupid = $GID" > "$X/ispconfig/mail_users.tsv" \
  || say "WARNING: the mailboxes could not be read"
# Forwarding: source, destinations, type (alias, forward, catchall, aliasdomain).
q "SELECT source, REPLACE(REPLACE(destination, '\r', ''), '\n', ','), type FROM mail_forwarding WHERE sys_groupid = $GID AND active = 'y'" > "$X/ispconfig/forwardings.tsv" \
  || say "WARNING: the forwarders could not be read"
# Databases: name, kind, user, the user's MySQL hash.
q "SELECT d.database_name, COALESCE(d.type, 'mysql'), COALESCE(u.database_user, ''), COALESCE(u.database_password, '') FROM web_database d LEFT JOIN web_database_user u ON u.database_user_id = d.database_user_id WHERE d.sys_groupid = $GID" > "$X/ispconfig/databases.tsv" \
  || say "WARNING: the databases could not be read"
# Cron jobs, as a crontab.
q "SELECT run_min, run_hour, run_mday, run_month, run_wday, command FROM cron WHERE sys_groupid = $GID AND active = 'y'" 2>/dev/null \
  | awk -F'\t' '{ c = $6; if (c ~ /^https?:\/\//) c = "curl -fsS -o /dev/null \x27" c "\x27"; print $1, $2, $3, $4, $5, c }' > "$X/cron/$U"
: > "$X/mysql.sql"
while IFS="$(printf '\t')" read -r db ty du _hash; do
    printf '%s' "$db" | grep -Eq '^[A-Za-z0-9_-]{1,64}$' || { say "WARNING: the database $db has a name that cannot be used"; continue; }
    if [ "$ty" = pgsql ] || [ "$ty" = postgresql ]; then
        say "WARNING: the PostgreSQL database $db is not copied"
        continue
    fi
    [ -n "$DUMP" ] || { say "WARNING: mysqldump was not found: the database $db cannot be copied"; continue; }
    say "Dumping database: $db"
    if "$DUMP" --defaults-extra-file="$CNF" --single-transaction --quick --routines --triggers --events --no-tablespaces --default-character-set=utf8mb4 "$db" > "$X/mysql/$db.sql" 2> "$T/err"; then :; else
        say "WARNING: the database $db could not be dumped: $(head -c 300 "$T/err" | tr '\n' ' ')"
        rm -f "$X/mysql/$db.sql"
    fi
    if printf '%s' "$du" | grep -Eq '^[A-Za-z0-9_-]{1,64}$'; then
        for host in localhost '%' 127.0.0.1; do
            q "SHOW GRANTS FOR '$du'@'$host'" 2>/dev/null | sed 's/$/;/' >> "$X/mysql.sql"
        done
    fi
done < "$X/ispconfig/databases.tsv"
# DNS zones, written from ISPConfig's records.
q "SELECT id, origin FROM dns_soa WHERE sys_groupid = $GID" > "$T/zones.tsv" 2>/dev/null || : > "$T/zones.tsv"
while IFS="$(printf '\t')" read -r zid origin; do
    case "$zid" in ''|*[!0-9]*) continue ;; esac
    z=$(printf '%s' "${origin%.}" | tr 'A-Z' 'a-z')
    printf '%s' "$z" | grep -Eq '^[a-z0-9][a-z0-9.-]{0,252}$' || continue
    { printf '$ORIGIN %s.\n' "$z"
      q "SELECT name, type, COALESCE(aux, 0), data, COALESCE(ttl, '') FROM dns_rr WHERE zone = $zid AND active = 'Y'" \
        | awk -F'\t' 'BEGIN { OFS = " " }
          { n = ($1 == "" ? "@" : $1) }
          $2 == "TXT" { v = $4; gsub(/\\/, "\\\\", v); gsub(/"/, "\\\"", v); print n, $5, "IN", "TXT", "\"" v "\""; next }
          $2 == "MX" { print n, $5, "IN", "MX", $3, $4; next }
          $2 == "SRV" { print n, $5, "IN", "SRV", $3, $4; next }
          $2 ~ /^(A|AAAA|CNAME|NS|CAA|PTR)$/ { print n, $5, "IN", $2, $4 }'
    } > "$X/dnszones/$z.db"
done < "$T/zones.tsv"
# Files: the client folder (only its websites' folders); the main website's web folder is the
# web root; each mailbox's Maildir goes to homedir/mail/<domain>/<box>.
esc() { printf '%s' "$1" | sed 's/[.[\*^$|]/\\&/g'; }
XF=""
: > "$T/mail.args"
while IFS="$(printf '\t')" read -r addr _pw _quota md; do
    box=$(printf '%s' "${addr%@*}" | tr 'A-Z' 'a-z'); dom=$(printf '%s' "${addr#*@}" | tr 'A-Z' 'a-z')
    printf '%s' "$box" | grep -Eq '^[a-z0-9._+-]{1,64}$' || continue
    printf '%s' "$dom" | grep -Eq '^[a-z0-9][a-z0-9.-]{0,252}$' || continue
    md=${md%/}
    case "$md" in /var/vmail/*) rel=${md#/var/vmail/} ;; *) rel="$dom/$box" ;; esac
    case "$rel" in *..*) continue ;; esac
    [ -d "/var/vmail/$rel/Maildir" ] && rel="$rel/Maildir"
    if [ -d "/var/vmail/$rel" ]; then
        printf '%s\n' "vmail/$rel" >> "$T/mail.args"
        XF="$XF;s|^$(esc "vmail/$rel")/|homedir/mail/$dom/$box/|;s|^$(esc "vmail/$rel")\$|homedir/mail/$dom/$box|"
    else
        say "WARNING: no mail folder was found for $box@$dom"
    fi
done < "$X/ispconfig/mail_users.tsv"
B=$(basename "$H")
set --
if [ -d "$H" ]; then
    MAINWEB=$(awk -F'\t' '$3 == "vhost" { print $5 "\t" $6; exit }' "$X/ispconfig/web_domains.tsv")
    MR=${MAINWEB%%	*}; MW=${MAINWEB#*	}; [ -n "$MW" ] && [ "$MW" != "$MAINWEB" ] || MW=web
    case "$MR" in "$H"/*) R="${MR#"$H"/}/$MW"
        XF="s|^$(esc "$B/$R")/|homedir/public_html/|;s|^$(esc "$B/$R")\$|homedir/public_html|$XF" ;;
    esac
    XF="$XF;s|^$(esc "$B")/|homedir/|;s|^$(esc "$B")\$|homedir|"
    set -- -C /var/www/clients "$B"
else
    say "WARNING: the client folder $H was not found: no website files are copied"
fi
while IFS= read -r rel; do set -- "$@" -C /var "$rel"; done < "$T/mail.args"
say "Streaming the client's files and mail"
tar -czf - --numeric-owner --ignore-failed-read --anchored \
    --exclude="$B/web*/log" --exclude="$B/web*/tmp" --exclude="$B/web*/ssl" --exclude="$B/web*/backup" \
    --transform="${XF#;}" -C "$X" ispconfig mysql psql dnszones cron mysql.sql "$@"
s=$?
[ "$s" -le 1 ] || { say "ERROR: packing the files ended with status $s"; exit "$s"; }
say "The export is complete"
"#;

/// Lists the SiteWorx accounts of an InterWorx server: one `BP-TSV` line each (system user,
/// main domain). The accounts and their domains come from InterWorx's Apache files
/// (`/etc/httpd/conf.d/vhost_<domain>.conf`: `SuexecUserGroup`, `ServerName`); the main domain
/// is the one `listaccounts.pex` pairs with the user, else the first one.
const INTERWORX_SCAN: &str = r#"[ -d /usr/local/interworx ] || [ -d /home/interworx ] || { echo BP-NOT-PANEL; exit 0; }
ls /etc/httpd/conf.d/vhost_*.conf > /dev/null 2>&1 || { echo BP-NOT-PANEL; exit 0; }
{
    for p in /usr/local/interworx/bin/listaccounts.pex /home/interworx/bin/listaccounts.pex; do
        [ -x "$p" ] && { "$p" 2>/dev/null | sed 's/^/LA /'; break; }
    done
    for f in /etc/httpd/conf.d/vhost_*.conf; do
        awk '$1 == "SuexecUserGroup" && !u { u = $2 } $1 == "ServerName" && !d { d = $2 } END { if (u && d) print "VH", u, tolower(d) }' "$f"
    done
} | awk '
    $1 == "LA" { la[++n] = " " $0 " "; next }
    $1 == "VH" { if (!($2 in first)) { first[$2] = $3; order[++m] = $2 } doms[$2] = doms[$2] " " $3 }
    END {
        for (i = 1; i <= m; i++) {
            u = order[i]; main = first[u]; k = split(doms[u], ds, " ")
            for (j = 1; j <= n; j++) {
                if (index(la[j], " " u " ") == 0) continue
                for (x = 1; x <= k; x++) if (index(la[j], " " ds[x] " ") > 0) { main = ds[x]; break }
            }
            printf "BP-TSV\t%s\t%s\t\t\t\t\n", u, main
        }
    }'
"#;

/// Exports one SiteWorx account (its system user `__USER__`) as a tar.gz on standard output:
/// its domains (from InterWorx's Apache files), its mailboxes with their password hashes and
/// forwarders (vpopmail: the `vpopmail` MySQL table or each domain's `vpasswd`, and the
/// `.qmail-*` files), a dump of each of its databases (`<user>_*`, read with the MySQL root login
/// InterWorx keeps in `iworx.ini`) with the grants, the crontab and the home folder (the main
/// domain's `html` as the web root, the mail in `homedir/mail/<domain>/<box>`). It says what
/// it does on standard error, as `BP-LOG` lines; its temporary folder is removed however it ends.
const INTERWORX_EXPORT: &str = r#"set -u
U='__USER__'
say() { printf 'BP-LOG %s\n' "$*" >&2; }
ls /etc/httpd/conf.d/vhost_*.conf > /dev/null 2>&1 || { say "ERROR: InterWorx was not found on this server"; exit 3; }
H=$(getent passwd "$U" | cut -d: -f6)
[ -n "$H" ] && [ -d "$H" ] || { say "ERROR: the home folder of $U was not found"; exit 3; }
H=${H%/}
B=$(basename "$H")
P=$(dirname "$H")
case "$B" in *[!A-Za-z0-9._-]*) say "ERROR: the home folder's name cannot be used"; exit 3 ;; esac
T=$(mktemp -d /root/.builtpanel-export.XXXXXX) || { say "ERROR: no temporary folder could be made"; exit 4; }
trap 'rm -rf "$T"' EXIT
trap 'exit 1' HUP INT TERM
umask 077
cd /
X="$T/x"
mkdir -p "$X/interworx" "$X/mysql" "$X/psql" "$X/dnszones" "$X/cron"
say "Bundling the account's metadata"
printf '%s\n' "$U" > "$X/interworx/user"
printf '%s\n' "$H" > "$X/interworx/home"
# Domains: name, document root, aliases (space-separated), from each vhost file of the user.
: > "$X/interworx/domains.tsv"
for f in /etc/httpd/conf.d/vhost_*.conf; do
    awk -v want="$U" '
        $1 == "SuexecUserGroup" && !u { u = $2 }
        $1 == "ServerName" && !d { d = tolower($2) }
        $1 == "DocumentRoot" && !r { r = $2; gsub(/"/, "", r) }
        $1 == "ServerAlias" { for (i = 2; i <= NF; i++) if (!(tolower($i) in seen)) { seen[tolower($i)] = 1; a = a " " tolower($i) } }
        END { if (u == want && d) printf "%s\t%s\t%s\n", d, r, substr(a, 2) }' "$f" >> "$X/interworx/domains.tsv"
done
[ -s "$X/interworx/domains.tsv" ] || { say "ERROR: $U has no InterWorx domain on this server"; exit 3; }
MAIN=""
for p in /usr/local/interworx/bin/listaccounts.pex /home/interworx/bin/listaccounts.pex; do
    [ -x "$p" ] || continue
    MAIN=$("$p" 2>/dev/null | awk -v u="$U" -v doms="$(cut -f1 "$X/interworx/domains.tsv" | tr '\n' ' ')" '
        { l = " " $0 " "; if (index(l, " " u " ") == 0) next; k = split(doms, ds, " "); for (i = 1; i <= k; i++) if (index(l, " " ds[i] " ")) { print ds[i]; exit } }')
    break
done
[ -n "$MAIN" ] || MAIN=$(head -1 "$X/interworx/domains.tsv" | cut -f1)
printf '%s\n' "$MAIN" > "$X/interworx/main"
# MySQL as root: the login InterWorx keeps in iworx.ini (rootdsn), else root's own.
CNF="$T/my.cnf"
INI=""
for f in /usr/local/interworx/iworx.ini /home/interworx/iworx.ini; do [ -f "$f" ] && { INI=$f; break; }; done
DSN=$( [ -n "$INI" ] && sed -n 's/^[[:space:]]*rootdsn[[:space:]]*=[[:space:]]*"\(.*\)"[[:space:]]*$/\1/p' "$INI" | head -1)
if [ -n "$DSN" ]; then
    REST=${DSN#*://}; CRED=${REST%@unix(*}; [ "$CRED" != "$REST" ] || CRED=${REST%@*}
    SOCK=$(printf '%s' "$REST" | sed -n 's/.*@unix(\([^)]*\)).*/\1/p')
    { echo "[client]"; echo "user=${CRED%%:*}"; printf 'password="%s"\n' "$(printf '%s' "${CRED#*:}" | sed 's/[\\"]/\\&/g')"; [ -z "$SOCK" ] || echo "socket=$SOCK"; } > "$CNF"
else
    printf '[client]\n' > "$CNF"
fi
MYSQL=$(command -v mariadb || command -v mysql || true)
DUMP=$(command -v mariadb-dump || command -v mysqldump || true)
q() { "$MYSQL" --defaults-extra-file="$CNF" -N -B -e "$1"; }
# Mail: each mail domain's folder, its boxes (local part, domain, hash, quota) and forwarders.
: > "$X/interworx/mail.tsv"
: > "$X/interworx/forwarders.tsv"
cut -f1,3 "$X/interworx/domains.tsv" | tr '\t ' '\n\n' | tr 'A-Z' 'a-z' | grep -E '^[a-z0-9][a-z0-9.-]{0,252}$' | sort -u > "$T/domains.list"
VPOP=""
[ -n "$MYSQL" ] && [ "$(q "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = 'vpopmail' AND TABLE_NAME = 'vpopmail'" 2>/dev/null)" = "1" ] && VPOP=1
while IFS= read -r d; do
    M="$H/var/$d/mail"
    [ -d "$M" ] || continue
    if [ -n "$VPOP" ]; then
        q "SELECT pw_name, pw_domain, pw_passwd, pw_shell FROM vpopmail.vpopmail WHERE pw_domain = '$d'" >> "$X/interworx/mail.tsv" 2>/dev/null \
          || say "WARNING: the mailboxes of $d could not be read"
    elif [ -f "$M/vpasswd" ]; then
        awk -F: -v d="$d" 'NF >= 7 { printf "%s\t%s\t%s\t%s\n", $1, d, $2, $7 }' "$M/vpasswd" >> "$X/interworx/mail.tsv"
    else
        for b in "$M"/*/Maildir; do
            [ -d "$b" ] || continue
            printf '%s\t%s\t\t\n' "$(basename "$(dirname "$b")")" "$d" >> "$X/interworx/mail.tsv"
        done
    fi
    # .qmail-<name> (dots in the name are written as ':'): the addresses it sends to.
    for f in "$M"/.qmail-*; do
        [ -f "$f" ] || continue
        n=$(basename "$f" | sed 's/^\.qmail-//; s/:/./g')
        [ "$n" = default ] && n='*'
        grep -E '^&?[^|/#[:space:]][^[:space:]]*@' "$f" | sed 's/^&//' | while IFS= read -r to; do
            printf '%s\t%s\t%s\n' "$n" "$d" "$to"
        done >> "$X/interworx/forwarders.tsv"
    done
    # A box's own .qmail: forwarding, and whether it keeps a copy.
    for f in "$M"/*/.qmail; do
        [ -f "$f" ] || continue
        n=$(basename "$(dirname "$f")")
        grep -Eq '^\./Maildir/?$|Maildir' "$f" && keep=keep || keep=""
        grep -E '^&?[^|/#.[:space:]][^[:space:]]*@' "$f" | sed 's/^&//' | while IFS= read -r to; do
            printf '%s\t%s\t%s\t%s\n' "$n" "$d" "$to" "$keep"
        done >> "$X/interworx/forwarders.tsv"
    done
done < "$T/domains.list"
[ -f "/var/spool/cron/$U" ] && cp "/var/spool/cron/$U" "$X/cron/$U"
# Databases: <user>_*; their users' grants.
: > "$X/mysql.sql"
if [ -n "$MYSQL" ]; then
    q "SHOW DATABASES LIKE '${U}\_%'" 2>/dev/null | grep -E '^[A-Za-z0-9_]{1,64}$' > "$T/dbs.list"
    [ -n "$DUMP" ] || say "WARNING: mysqldump was not found: the databases cannot be copied"
    while IFS= read -r db; do
        [ -n "$DUMP" ] || break
        say "Dumping database: $db"
        if "$DUMP" --defaults-extra-file="$CNF" --single-transaction --quick --routines --triggers --events --no-tablespaces --default-character-set=utf8mb4 "$db" > "$X/mysql/$db.sql" 2> "$T/err"; then :; else
            say "WARNING: the database $db could not be dumped: $(head -c 300 "$T/err" | tr '\n' ' ')"
            rm -f "$X/mysql/$db.sql"
        fi
    done < "$T/dbs.list"
    q "SELECT DISTINCT User, Host FROM mysql.user WHERE User LIKE '${U}\_%'" 2>/dev/null | grep -E '^[A-Za-z0-9_]{1,64}	[A-Za-z0-9.%:_-]{1,255}$' > "$T/users.list"
    while IFS="$(printf '\t')" read -r du host; do
        q "SHOW GRANTS FOR '$du'@'$host'" 2>/dev/null | sed 's/$/;/' >> "$X/mysql.sql"
    done < "$T/users.list"
else
    say "WARNING: the mysql client was not found: the databases cannot be copied"
fi
say "WARNING: DNS zones are not copied from InterWorx; the domains get this panel's default records"
# Files: the main domain's html folder is the web root, each Maildir goes to
# homedir/mail/<domain>/<box>; var/ (mail, logs) and the domains' log folders stay behind.
esc() { printf '%s' "$1" | sed 's/[.[\*^$|]/\\&/g'; }
XF=""
: > "$T/mail.args"
while IFS="$(printf '\t')" read -r box dom _rest; do
    box=$(printf '%s' "$box" | tr 'A-Z' 'a-z'); dom=$(printf '%s' "$dom" | tr 'A-Z' 'a-z')
    printf '%s' "$box" | grep -Eq '^[a-z0-9._+-]{1,64}$' || continue
    printf '%s' "$dom" | grep -Eq '^[a-z0-9][a-z0-9.-]{0,252}$' || continue
    rel="$dom/mail/$box/Maildir"
    if [ -d "$H/var/$rel" ]; then
        printf '%s\n' "$rel" >> "$T/mail.args"
        XF="$XF;s|^$(esc "$rel")/|homedir/mail/$dom/$box/|;s|^$(esc "$rel")\$|homedir/mail/$dom/$box|"
    else
        say "WARNING: no mail folder was found for $box@$dom"
    fi
done < "$X/interworx/mail.tsv"
ROOT=$(awk -F'\t' -v m="$MAIN" '$1 == m { print $2; exit }' "$X/interworx/domains.tsv")
ROOT=${ROOT%/}
case "$ROOT" in
    "$H"/*) R=${ROOT#"$H"/}
        XF="s|^$(esc "$B/$R")/|homedir/public_html/|;s|^$(esc "$B/$R")\$|homedir/public_html|$XF" ;;
esac
XF="$XF;s|^$(esc "$B")/|homedir/|;s|^$(esc "$B")\$|homedir|"
set --
while IFS= read -r rel; do set -- "$@" "$rel"; done < "$T/mail.args"
[ "$#" -eq 0 ] || set -- -C "$H/var" "$@"
say "Streaming the account's files and mail"
tar -czf - --numeric-owner --ignore-failed-read --anchored --exclude="$B/var" --exclude="$B/*/logs" --exclude="$B/*/stats" \
    --transform="${XF#;}" -C "$X" interworx mysql psql dnszones cron mysql.sql -C "$P" "$B" "$@"
s=$?
[ "$s" -le 1 ] || { say "ERROR: packing the files ended with status $s"; exit "$s"; }
say "The export is complete"
"#;

/// A panel whose accounts are fetched over SSH.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    /// Webuzo.
    Webuzo,
    /// cPanel & WHM.
    Cpanel,
    /// CWP (Control Web Panel).
    Cwp,
    /// DirectAdmin.
    Directadmin,
    /// VestaCP (and HestiaCP).
    Vestacp,
    /// Plesk (one subscription is one account).
    Plesk,
    /// ISPConfig (one client is one account).
    Ispconfig,
    /// InterWorx (one SiteWorx account is one account).
    Interworx,
}

impl Panel {
    /// The transfers' `source_type`.
    #[must_use]
    pub const fn source_type(self) -> &'static str {
        match self {
            Self::Webuzo => "webuzo",
            Self::Cpanel => "cpanel",
            Self::Cwp => "cwp",
            Self::Directadmin => "directadmin",
            Self::Vestacp => "vestacp",
            Self::Plesk => "plesk",
            Self::Ispconfig => "ispconfig",
            Self::Interworx => "interworx",
        }
    }

    /// Its name for people.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Webuzo => "Webuzo",
            Self::Cpanel => "cPanel",
            Self::Cwp => "CWP",
            Self::Directadmin => "DirectAdmin",
            Self::Vestacp => "VestaCP",
            Self::Plesk => "Plesk",
            Self::Ispconfig => "ISPConfig",
            Self::Interworx => "InterWorx",
        }
    }

    const fn scan_script(self) -> &'static str {
        match self {
            Self::Webuzo => WEBUZO_SCAN,
            Self::Cpanel => CPANEL_SCAN,
            Self::Cwp => CWP_SCAN,
            Self::Directadmin => DIRECTADMIN_SCAN,
            Self::Vestacp => VESTACP_SCAN,
            Self::Plesk => PLESK_SCAN,
            Self::Ispconfig => ISPCONFIG_SCAN,
            Self::Interworx => INTERWORX_SCAN,
        }
    }

    /// The export script for one account (only plain account names reach it).
    fn export_script(self, user: &str) -> Option<String> {
        let script = match self {
            Self::Webuzo => WEBUZO_EXPORT,
            Self::Cpanel => CPANEL_EXPORT,
            Self::Cwp => CWP_EXPORT,
            Self::Directadmin => DIRECTADMIN_EXPORT,
            Self::Vestacp => VESTACP_EXPORT,
            Self::Plesk => PLESK_EXPORT,
            Self::Ispconfig => ISPCONFIG_EXPORT,
            Self::Interworx => INTERWORX_EXPORT,
        };
        valid_account(user).then(|| script.replace("__USER__", user))
    }

    /// Whether the plan of the old account is looked for here by name.
    const fn plan_by_name(self) -> bool {
        matches!(
            self,
            Self::Cpanel
                | Self::Webuzo
                | Self::Cwp
                | Self::Directadmin
                | Self::Vestacp
                | Self::Plesk
                | Self::Ispconfig
                | Self::Interworx
        )
    }
}

/// An account name as the panels allow them (Plesk's system users may hold `-` and `.`), and
/// safe in the export scripts: it starts with a letter or digit and has no quote, slash or space.
fn valid_account(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.')
        })
}

/// The name an account gets here when none is chosen: the old name without the characters
/// ours do not allow.
fn default_name(old: &str) -> String {
    old.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .take(32)
        .collect()
}

/// A server and how to log in to it.
#[derive(Deserialize, ToSchema)]
pub struct PanelServer {
    /// Host name or address.
    pub host: String,
    /// SSH port (default 22).
    #[serde(default)]
    pub ssh_port: Option<u16>,
    /// The login (default `root`; the export needs root).
    #[serde(default)]
    pub ssh_user: Option<String>,
    /// The password (`auth_method` `password`, the default). Used for this request only and kept
    /// nowhere.
    #[serde(default)]
    #[schema(format = Password)]
    pub password: String,
    /// `password` (default) or `ssh_key`.
    #[serde(default)]
    pub auth_method: Option<String>,
    /// The private key (OpenSSH or PEM), for `ssh_key`. Kept nowhere.
    #[serde(default)]
    #[schema(format = Password)]
    pub ssh_key: Option<String>,
    /// The key's passphrase, when it has one.
    #[serde(default)]
    #[schema(format = Password)]
    pub ssh_key_passphrase: Option<String>,
    /// The host key fingerprint (`SHA256:...`) the server must show. Without it nothing is sent:
    /// the answer names the key the server showed, to be confirmed.
    #[serde(default)]
    pub host_key_sha256: Option<String>,
}

/// An account on the old server.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct PanelAccount {
    /// The account's name there.
    pub username: String,
    /// Its main domain.
    pub domain: Option<String>,
    /// Its contact address.
    pub email: Option<String>,
    /// Its plan there.
    pub plan: Option<String>,
    /// The reseller or admin that owns it.
    pub owner: Option<String>,
    /// How many domains it has.
    pub domains: u32,
    /// When it was made (Unix seconds).
    pub created: Option<i64>,
    /// Whether an account of that name is already on this panel.
    pub exists_here: bool,
}

/// What a scan found.
#[derive(Debug, Serialize, ToSchema)]
pub struct PanelScan {
    /// The server's host key fingerprint.
    pub host_key: String,
    /// `false` when no fingerprint was given: the key is shown to be confirmed and nothing was
    /// sent to the server.
    pub confirmed: bool,
    /// The accounts (empty when not confirmed).
    pub accounts: Vec<PanelAccount>,
}

/// One account to import.
#[derive(Deserialize, ToSchema)]
pub struct PanelPick {
    /// The account's name there.
    pub username: String,
    /// Its name here (default: the same).
    #[serde(default)]
    pub tenant_username: Option<String>,
    /// Its main domain here (normally the one it has there).
    pub target_domain: String,
}

/// An import from another panel's server.
#[derive(Deserialize, ToSchema)]
pub struct PanelImport {
    /// Host name or address.
    pub host: String,
    /// SSH port (default 22).
    #[serde(default)]
    pub ssh_port: Option<u16>,
    /// The login (default `root`).
    #[serde(default)]
    pub ssh_user: Option<String>,
    /// The root password (`auth_method` `password`, the default). Kept in memory until the
    /// accounts are fetched, nowhere else.
    #[serde(default)]
    #[schema(format = Password)]
    pub password: String,
    /// `password` (default) or `ssh_key`.
    #[serde(default)]
    pub auth_method: Option<String>,
    /// The private key (OpenSSH or PEM), for `ssh_key`. Kept in memory as the password is.
    #[serde(default)]
    #[schema(format = Password)]
    pub ssh_key: Option<String>,
    /// The key's passphrase, when it has one.
    #[serde(default)]
    #[schema(format = Password)]
    pub ssh_key_passphrase: Option<String>,
    /// The host key fingerprint the scan showed.
    pub host_key_sha256: String,
    /// The accounts.
    pub accounts: Vec<PanelPick>,
    /// `fail` (default), `rename` or `skip`.
    #[serde(default)]
    pub on_conflict: Option<String>,
    /// Only plan (default `false`: the accounts are imported).
    #[serde(default)]
    pub dry_run: bool,
}

/// Checks the server fields and makes the login.
/// How to log in: the method and its secrets, as the request gave them.
struct Login<'a> {
    method: Option<&'a str>,
    password: &'a str,
    key: Option<&'a str>,
    passphrase: Option<&'a str>,
}

/// The same login again (one connection per account; the secrets are wiped with each copy).
fn same_credential(c: &remote::Credential) -> remote::Credential {
    match c {
        remote::Credential::Password(p) => {
            remote::Credential::Password(SecretString::from(p.expose_secret().to_owned()))
        }
        remote::Credential::Key { pem, passphrase } => remote::Credential::Key {
            pem: SecretString::from(pem.expose_secret().to_owned()),
            passphrase: passphrase
                .as_ref()
                .map(|p| SecretString::from(p.expose_secret().to_owned())),
        },
        remote::Credential::Certificate { key, certificate } => remote::Credential::Certificate {
            key: SecretString::from(key.expose_secret().to_owned()),
            certificate: certificate.clone(),
        },
    }
}

fn server(
    host: &str,
    port: Option<u16>,
    user: Option<&str>,
    login: &Login<'_>,
    host_key: Option<&str>,
    allow_local: bool,
    errors: &mut Vec<FieldError>,
) -> Option<remote::Source> {
    let host = host.trim();
    if host.is_empty()
        || host.len() > 253
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'_'))
    {
        errors.push(FieldError::new(
            "host",
            "invalid_host",
            "Use a host name or an address.",
        ));
    }
    let port = port.unwrap_or(22);
    if port == 0 {
        errors.push(FieldError::new(
            "ssh_port",
            "invalid_port",
            "Use a port from 1 to 65535.",
        ));
    }
    let user = user
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or("root");
    if user.len() > 64
        || !user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        errors.push(FieldError::new(
            "ssh_user",
            "invalid_user",
            "Use the login name on the server.",
        ));
    }
    let credential = match login.method.unwrap_or("password") {
        "ssh_key" => match login
            .key
            .filter(|k| !k.trim().is_empty() && k.len() <= 16 * 1024)
        {
            Some(k) => Some(remote::Credential::Key {
                pem: SecretString::from(k.to_owned()),
                passphrase: login
                    .passphrase
                    .filter(|p| !p.is_empty())
                    .map(|p| SecretString::from(p.to_owned())),
            }),
            None => {
                errors.push(FieldError::new(
                    "ssh_key",
                    "invalid_key",
                    "Give the private key (OpenSSH or PEM text).",
                ));
                None
            }
        },
        "password" if !login.password.is_empty() && login.password.len() <= 1024 => Some(
            remote::Credential::Password(SecretString::from(login.password.to_owned())),
        ),
        "password" => {
            errors.push(FieldError::new(
                "password",
                "invalid_password",
                "Give the server's password.",
            ));
            None
        }
        _ => {
            errors.push(FieldError::new(
                "auth_method",
                "invalid_login",
                "Use password or ssh_key.",
            ));
            None
        }
    };
    let host_key = host_key.map(str::trim).filter(|k| !k.is_empty());
    if let Some(k) = host_key
        && (!k.starts_with("SHA256:") || k.len() > 80)
    {
        errors.push(FieldError::new(
            "host_key_sha256",
            "invalid_fingerprint",
            "Use the fingerprint as SHA256:...",
        ));
    }
    let credential = credential.filter(|_| errors.is_empty())?;
    Some(remote::Source {
        host: host.to_owned(),
        port,
        user: user.to_owned(),
        credential,
        host_key: host_key.map(str::to_owned),
        path: String::new(),
        allow_local,
    })
}

fn fetch_error(e: &remote::FetchError) -> AppError {
    use remote::FetchError as F;
    match e {
        F::HostKeyChanged { .. } => AppError::conflict("host_key_changed", e.to_string()),
        F::Login => AppError::conflict("login_refused", e.to_string()),
        F::Refused(_) => AppError::validation(vec![FieldError::new(
            "host",
            "address_refused",
            e.to_string(),
        )]),
        _ => AppError::conflict("server_unreachable", e.to_string()),
    }
}

fn account_of(line: &str, taken: &std::collections::BTreeSet<String>) -> Option<PanelAccount> {
    let v: Value = if let Some(tsv) = line.strip_prefix("BP-TSV\t") {
        // user, domain, email, plan, owner, created (mysql -B).
        let f: Vec<&str> = tsv
            .split('\t')
            .map(|x| if x == "NULL" { "" } else { x })
            .collect();
        let at = |i: usize| f.get(i).copied().unwrap_or_default();
        json!({ "user": at(0), "domain": at(1), "email": at(2), "plan": at(3), "owner": at(4), "created": at(5), "domains": 0 })
    } else {
        serde_json::from_str(line.strip_prefix("BP-ACCOUNT ")?).ok()?
    };
    let text = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let username = text("user").filter(|u| valid_account(u))?;
    let number = |k: &str| match v.get(k) {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    };
    Some(PanelAccount {
        exists_here: taken.contains(&username),
        domain: text("domain").map(|d| d.to_ascii_lowercase()),
        email: text("email"),
        plan: text("plan"),
        owner: text("owner"),
        domains: number("domains")
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0),
        created: number("created").filter(|n| *n > 0),
        username,
    })
}

/// Scan a Webuzo server: show its host key, then (once it is confirmed) list its accounts.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/webuzo/scan", tag = "migration",
    operation_id = "scanWebuzoServer", security(("session" = [])),
    request_body = PanelServer,
    responses(
        (status = 200, description = "The host key, and the accounts once it is confirmed", body = PanelScan),
        (status = 409, description = "`host_key_changed`, `login_refused`, `server_unreachable` or `not_webuzo`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn webuzo_scan(
    State(state): State<MigrationState>,
    Require(_who, _): Require<MigrationManage>,
    Json(req): Json<PanelServer>,
) -> Result<Json<PanelScan>, AppError> {
    scan(&state, Panel::Webuzo, req).await
}

/// Scan a cPanel server (Import multiple users): show its host key, then (once it is confirmed)
/// list its accounts. The login must be root (WHM's `root`).
#[utoipa::path(
    post, path = "/api/v1/admin/migration/cpanel/scan", tag = "migration",
    operation_id = "scanCpanelServer", security(("session" = [])),
    request_body = PanelServer,
    responses(
        (status = 200, description = "The host key, and the accounts once it is confirmed", body = PanelScan),
        (status = 409, description = "`host_key_changed`, `login_refused`, `server_unreachable` or `not_cpanel`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn cpanel_scan(
    State(state): State<MigrationState>,
    Require(_who, _): Require<MigrationManage>,
    Json(req): Json<PanelServer>,
) -> Result<Json<PanelScan>, AppError> {
    scan(&state, Panel::Cpanel, req).await
}

/// Scan a CWP server (Fetch accounts): show its host key, then (once it is confirmed) list its
/// accounts. The login must be root.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/cwp/scan", tag = "migration",
    operation_id = "scanCwpServer", security(("session" = [])),
    request_body = PanelServer,
    responses(
        (status = 200, description = "The host key, and the accounts once it is confirmed", body = PanelScan),
        (status = 409, description = "`host_key_changed`, `login_refused`, `server_unreachable` or `not_cwp`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn cwp_scan(
    State(state): State<MigrationState>,
    Require(_who, _): Require<MigrationManage>,
    Json(req): Json<PanelServer>,
) -> Result<Json<PanelScan>, AppError> {
    scan(&state, Panel::Cwp, req).await
}

/// Import accounts from a CWP server: one transfer each, done one after the other.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/cwp/import", tag = "migration",
    operation_id = "importFromCwp", security(("session" = [])),
    request_body = PanelImport,
    responses(
        (status = 201, description = "The transfers, waiting their turn", body = Vec<MigrationTransferView>),
        (status = 409, description = "`import_unavailable`: this panel cannot run imports", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn cwp_import(
    State(state): State<MigrationState>,
    Require(who, _): Require<MigrationManage>,
    Json(req): Json<PanelImport>,
) -> Result<(StatusCode, Json<Vec<MigrationTransferView>>), AppError> {
    import(&state, Panel::Cwp, &who, req).await
}

/// Scan a DirectAdmin server: show its host key, then (once it is confirmed) list its accounts.
/// The login must be root.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/directadmin/scan", tag = "migration",
    operation_id = "scanDirectadminServer", security(("session" = [])),
    request_body = PanelServer,
    responses(
        (status = 200, description = "The host key, and the accounts once it is confirmed", body = PanelScan),
        (status = 409, description = "`host_key_changed`, `login_refused`, `server_unreachable` or `not_directadmin`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn directadmin_scan(
    State(state): State<MigrationState>,
    Require(_who, _): Require<MigrationManage>,
    Json(req): Json<PanelServer>,
) -> Result<Json<PanelScan>, AppError> {
    scan(&state, Panel::Directadmin, req).await
}

/// Import accounts from a DirectAdmin server: one transfer each, done one after the other.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/directadmin/import", tag = "migration",
    operation_id = "importFromDirectadmin", security(("session" = [])),
    request_body = PanelImport,
    responses(
        (status = 201, description = "The transfers, waiting their turn", body = Vec<MigrationTransferView>),
        (status = 409, description = "`import_unavailable`: this panel cannot run imports", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn directadmin_import(
    State(state): State<MigrationState>,
    Require(who, _): Require<MigrationManage>,
    Json(req): Json<PanelImport>,
) -> Result<(StatusCode, Json<Vec<MigrationTransferView>>), AppError> {
    import(&state, Panel::Directadmin, &who, req).await
}

/// Scan a VestaCP (or HestiaCP) server: show its host key, then (once it is confirmed) list its
/// accounts. The login must be root.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/vestacp/scan", tag = "migration",
    operation_id = "scanVestacpServer", security(("session" = [])),
    request_body = PanelServer,
    responses(
        (status = 200, description = "The host key, and the accounts once it is confirmed", body = PanelScan),
        (status = 409, description = "`host_key_changed`, `login_refused`, `server_unreachable` or `not_vestacp`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn vestacp_scan(
    State(state): State<MigrationState>,
    Require(_who, _): Require<MigrationManage>,
    Json(req): Json<PanelServer>,
) -> Result<Json<PanelScan>, AppError> {
    scan(&state, Panel::Vestacp, req).await
}

/// Import accounts from a VestaCP (or HestiaCP) server: one transfer each, done one after the
/// other.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/vestacp/import", tag = "migration",
    operation_id = "importFromVestacp", security(("session" = [])),
    request_body = PanelImport,
    responses(
        (status = 201, description = "The transfers, waiting their turn", body = Vec<MigrationTransferView>),
        (status = 409, description = "`import_unavailable`: this panel cannot run imports", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn vestacp_import(
    State(state): State<MigrationState>,
    Require(who, _): Require<MigrationManage>,
    Json(req): Json<PanelImport>,
) -> Result<(StatusCode, Json<Vec<MigrationTransferView>>), AppError> {
    import(&state, Panel::Vestacp, &who, req).await
}

/// Scan a Plesk server: show its host key, then (once it is confirmed) list its subscriptions
/// (one account each). The login must be root.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/plesk/scan", tag = "migration",
    operation_id = "scanPleskServer", security(("session" = [])),
    request_body = PanelServer,
    responses(
        (status = 200, description = "The host key, and the subscriptions once it is confirmed", body = PanelScan),
        (status = 409, description = "`host_key_changed`, `login_refused`, `server_unreachable` or `not_plesk`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn plesk_scan(
    State(state): State<MigrationState>,
    Require(_who, _): Require<MigrationManage>,
    Json(req): Json<PanelServer>,
) -> Result<Json<PanelScan>, AppError> {
    scan(&state, Panel::Plesk, req).await
}

/// Import subscriptions from a Plesk server: one transfer each, done one after the other.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/plesk/import", tag = "migration",
    operation_id = "importFromPlesk", security(("session" = [])),
    request_body = PanelImport,
    responses(
        (status = 201, description = "The transfers, waiting their turn", body = Vec<MigrationTransferView>),
        (status = 409, description = "`import_unavailable`: this panel cannot run imports", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn plesk_import(
    State(state): State<MigrationState>,
    Require(who, _): Require<MigrationManage>,
    Json(req): Json<PanelImport>,
) -> Result<(StatusCode, Json<Vec<MigrationTransferView>>), AppError> {
    import(&state, Panel::Plesk, &who, req).await
}

/// Scan an ISPConfig server: show its host key, then (once it is confirmed) list its clients
/// (one account each). The login must be root.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/ispconfig/scan", tag = "migration",
    operation_id = "scanIspconfigServer", security(("session" = [])),
    request_body = PanelServer,
    responses(
        (status = 200, description = "The host key, and the clients once it is confirmed", body = PanelScan),
        (status = 409, description = "`host_key_changed`, `login_refused`, `server_unreachable` or `not_ispconfig`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn ispconfig_scan(
    State(state): State<MigrationState>,
    Require(_who, _): Require<MigrationManage>,
    Json(req): Json<PanelServer>,
) -> Result<Json<PanelScan>, AppError> {
    scan(&state, Panel::Ispconfig, req).await
}

/// Import clients from an ISPConfig server: one transfer each, done one after the other.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/ispconfig/import", tag = "migration",
    operation_id = "importFromIspconfig", security(("session" = [])),
    request_body = PanelImport,
    responses(
        (status = 201, description = "The transfers, waiting their turn", body = Vec<MigrationTransferView>),
        (status = 409, description = "`import_unavailable`: this panel cannot run imports", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn ispconfig_import(
    State(state): State<MigrationState>,
    Require(who, _): Require<MigrationManage>,
    Json(req): Json<PanelImport>,
) -> Result<(StatusCode, Json<Vec<MigrationTransferView>>), AppError> {
    import(&state, Panel::Ispconfig, &who, req).await
}

/// Scan an InterWorx server: show its host key, then (once it is confirmed) list its SiteWorx
/// accounts. The login must be root.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/interworx/scan", tag = "migration",
    operation_id = "scanInterworxServer", security(("session" = [])),
    request_body = PanelServer,
    responses(
        (status = 200, description = "The host key, and the accounts once it is confirmed", body = PanelScan),
        (status = 409, description = "`host_key_changed`, `login_refused`, `server_unreachable` or `not_interworx`", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn interworx_scan(
    State(state): State<MigrationState>,
    Require(_who, _): Require<MigrationManage>,
    Json(req): Json<PanelServer>,
) -> Result<Json<PanelScan>, AppError> {
    scan(&state, Panel::Interworx, req).await
}

/// Import SiteWorx accounts from an InterWorx server: one transfer each, done one after the other.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/interworx/import", tag = "migration",
    operation_id = "importFromInterworx", security(("session" = [])),
    request_body = PanelImport,
    responses(
        (status = 201, description = "The transfers, waiting their turn", body = Vec<MigrationTransferView>),
        (status = 409, description = "`import_unavailable`: this panel cannot run imports", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn interworx_import(
    State(state): State<MigrationState>,
    Require(who, _): Require<MigrationManage>,
    Json(req): Json<PanelImport>,
) -> Result<(StatusCode, Json<Vec<MigrationTransferView>>), AppError> {
    import(&state, Panel::Interworx, &who, req).await
}

async fn scan(
    state: &MigrationState,
    panel: Panel,
    req: PanelServer,
) -> Result<Json<PanelScan>, AppError> {
    let mut errors = Vec::new();
    let Some(source) = server(
        &req.host,
        req.ssh_port,
        req.ssh_user.as_deref(),
        &Login {
            method: req.auth_method.as_deref(),
            password: &req.password,
            key: req.ssh_key.as_deref(),
            passphrase: req.ssh_key_passphrase.as_deref(),
        },
        req.host_key_sha256.as_deref(),
        state.allow_local_sources,
        &mut errors,
    ) else {
        return Err(AppError::validation(errors));
    };
    if source.host_key.is_none() {
        let key = remote::probe_host_key(&source.host, source.port, source.allow_local)
            .await
            .map_err(|e| fetch_error(&e))?;
        return Ok(Json(PanelScan {
            host_key: key,
            confirmed: false,
            accounts: Vec::new(),
        }));
    }
    let host_key = source.host_key.clone().unwrap_or_default();
    let mut lines = Vec::new();
    remote::run(source, panel.scan_script(), |l| {
        if lines.len() < 100_000 {
            lines.push(l.to_owned());
        }
    })
    .await
    .map_err(|e| fetch_error(&e))?;
    if lines.iter().any(|l| l == "BP-NOT-PANEL") {
        return Err(AppError::conflict(
            match panel {
                Panel::Webuzo => "not_webuzo",
                Panel::Cpanel => "not_cpanel",
                Panel::Cwp => "not_cwp",
                Panel::Directadmin => "not_directadmin",
                Panel::Vestacp => "not_vestacp",
                Panel::Plesk => "not_plesk",
                Panel::Ispconfig => "not_ispconfig",
                Panel::Interworx => "not_interworx",
            },
            format!(
                "{} is not installed on this server (or the login cannot read its accounts: use root).",
                panel.title()
            ),
        ));
    }
    if lines.iter().any(|l| l == "BP-NO-PHP") {
        return Err(AppError::conflict(
            "not_webuzo",
            "Webuzo's PHP was not found on this server.",
        ));
    }
    let taken: std::collections::BTreeSet<String> = store::taken(&state.db)
        .await
        .map_err(internal)?
        .usernames
        .into_iter()
        .collect();
    let mut accounts: Vec<PanelAccount> =
        lines.iter().filter_map(|l| account_of(l, &taken)).collect();
    accounts.sort_by(|a, b| a.username.cmp(&b.username));
    Ok(Json(PanelScan {
        host_key,
        confirmed: true,
        accounts,
    }))
}

/// Import accounts from a Webuzo server: one transfer each, done one after the other.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/webuzo/import", tag = "migration",
    operation_id = "importFromWebuzo", security(("session" = [])),
    request_body = PanelImport,
    responses(
        (status = 201, description = "The transfers, waiting their turn", body = Vec<MigrationTransferView>),
        (status = 409, description = "`import_unavailable`: this panel cannot run imports", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn webuzo_import(
    State(state): State<MigrationState>,
    Require(who, _): Require<MigrationManage>,
    Json(req): Json<PanelImport>,
) -> Result<(StatusCode, Json<Vec<MigrationTransferView>>), AppError> {
    import(&state, Panel::Webuzo, &who, req).await
}

/// Import accounts from a cPanel server (`pkgacct` over SSH): one transfer each, done one after the
/// other. Each account gets the plan here named like its cPanel package, when there is one.
#[utoipa::path(
    post, path = "/api/v1/admin/migration/cpanel/import", tag = "migration",
    operation_id = "importFromCpanel", security(("session" = [])),
    request_body = PanelImport,
    responses(
        (status = 201, description = "The transfers, waiting their turn", body = Vec<MigrationTransferView>),
        (status = 409, description = "`import_unavailable`: this panel cannot run imports", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "Invalid input", body = ProblemDetails, content_type = "application/problem+json")
    )
)]
pub async fn cpanel_import(
    State(state): State<MigrationState>,
    Require(who, _): Require<MigrationManage>,
    Json(req): Json<PanelImport>,
) -> Result<(StatusCode, Json<Vec<MigrationTransferView>>), AppError> {
    import(&state, Panel::Cpanel, &who, req).await
}

async fn import(
    state: &MigrationState,
    panel: Panel,
    who: &builtpanel_rbac::Principal,
    req: PanelImport,
) -> Result<(StatusCode, Json<Vec<MigrationTransferView>>), AppError> {
    let mut errors = Vec::new();
    if req.host_key_sha256.trim().is_empty() {
        errors.push(FieldError::new(
            "host_key_sha256",
            "required",
            "Scan the server first and confirm its host key.",
        ));
    }
    let source = server(
        &req.host,
        req.ssh_port,
        req.ssh_user.as_deref(),
        &Login {
            method: req.auth_method.as_deref(),
            password: &req.password,
            key: req.ssh_key.as_deref(),
            passphrase: req.ssh_key_passphrase.as_deref(),
        },
        Some(&req.host_key_sha256),
        state.allow_local_sources,
        &mut errors,
    );
    if req.accounts.is_empty() || req.accounts.len() > MAX_ACCOUNTS {
        errors.push(FieldError::new(
            "accounts",
            "invalid_count",
            "Choose from 1 to 200 accounts.",
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut picks = Vec::new();
    for (i, p) in req.accounts.iter().enumerate() {
        let name = p.username.trim();
        if !valid_account(name) || !seen.insert(name.to_owned()) {
            errors.push(FieldError::new(
                format!("accounts[{i}].username"),
                "invalid_account",
                "Not an account name of the old panel, or given twice.",
            ));
            continue;
        }
        let here = p
            .tenant_username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| default_name(name), str::to_ascii_lowercase);
        if builtpanel_domain::TenantUsername::parse(&here).is_err() {
            errors.push(FieldError::new(
                format!("accounts[{i}].tenant_username"),
                "invalid_username",
                "Use 3 to 32 lower-case letters and digits, starting with a letter.",
            ));
        }
        let domain = p.target_domain.trim().to_ascii_lowercase();
        if builtpanel_domain::Fqdn::parse(&domain).is_err() {
            errors.push(FieldError::new(
                format!("accounts[{i}].target_domain"),
                "invalid_domain",
                "Not a valid domain name.",
            ));
        }
        picks.push((name.to_owned(), here, domain));
    }
    let policy = req.on_conflict.as_deref().unwrap_or("fail");
    if !matches!(policy, "fail" | "rename" | "skip") {
        errors.push(FieldError::new(
            "on_conflict",
            "invalid_policy",
            "Use fail, rename or skip.",
        ));
    }
    let Some(source) = source.filter(|_| errors.is_empty()) else {
        return Err(AppError::validation(errors));
    };
    if !req.dry_run && state.loopback.0.get().is_none() {
        return Err(AppError::conflict(
            "import_unavailable",
            "This panel cannot run imports.",
        ));
    }
    let mut queue = Vec::new();
    let mut out = Vec::new();
    for (old_user, here, domain) in picks {
        let file = format!("{}-{}.tar.gz", panel.source_type(), Uuid::new_v4().simple());
        let t = store::insert(
            &state.db,
            &NewTransfer {
                source_type: panel.source_type(),
                source_host: Some(&source.host),
                backup_file: &file,
                tenant_username: &here,
                target_domain: &domain,
                dry_run: req.dry_run,
                on_conflict: policy,
                created_by: who.account_id(),
                account_plan_id: None,
                account_plan_by_name: panel.plan_by_name(),
            },
        )
        .await
        .map_err(internal)?;
        store::set_progress(
            &state.db,
            t.id,
            &Progress {
                status: "running",
                progress_percent: 0,
                current_step: "Waiting for its turn",
                size_bytes: None,
                steps: &json!([]),
                plan: None,
                error_message: None,
            },
        )
        .await
        .map_err(internal)?;
        let _ = store::append_log(
            &state.db,
            t.id,
            &[format!(
                "Admin import started: {} account {old_user} on {} becomes {here}.",
                panel.title(),
                source.host
            )],
        )
        .await;
        builtpanel_audit::insert(
            &state.db,
            &audit(
                match panel {
                    Panel::Webuzo => "migration.webuzo_import",
                    Panel::Cpanel => "migration.cpanel_import",
                    Panel::Cwp => "migration.cwp_import",
                    Panel::Directadmin => "migration.directadmin_import",
                    Panel::Vestacp => "migration.vestacp_import",
                    Panel::Plesk => "migration.plesk_import",
                    Panel::Ispconfig => "migration.ispconfig_import",
                    Panel::Interworx => "migration.interworx_import",
                },
                who,
                t.id,
            ),
        )
        .await
        .map_err(internal)?;
        let done = store::get(&state.db, t.id)
            .await
            .map_err(internal)?
            .ok_or_else(|| AppError::not_found("transfer"))?;
        out.push(view(done));
        queue.push((t, old_user));
    }
    tokio::spawn(run_queue(state.clone(), panel, source, queue));
    Ok((StatusCode::CREATED, Json(out)))
}

/// Logs a transfer's lines in the order they come.
fn logger(state: &MigrationState, id: Uuid) -> tokio::sync::mpsc::UnboundedSender<String> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let db = state.db.clone();
    tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            let mut batch = vec![line];
            while let Ok(more) = rx.try_recv() {
                batch.push(more);
                if batch.len() >= 50 {
                    break;
                }
            }
            let _ = store::append_log(&db, id, &batch).await;
        }
    });
    tx
}

/// What a line of the export says, for the log.
fn log_line(line: &str) -> Option<String> {
    let line = line.trim_end();
    if line.is_empty() {
        return None;
    }
    let text = line
        .strip_prefix("BP-LOG ")
        .map_or_else(|| format!("Server: {line}"), str::to_owned);
    Some(text.chars().take(1000).collect())
}

/// Fetches the accounts one after the other, and starts each import once it is here.
async fn run_queue(
    state: MigrationState,
    panel: Panel,
    source: remote::Source,
    queue: Vec<(Transfer, String)>,
) {
    let remote::Source {
        host,
        port,
        user,
        credential,
        host_key,
        allow_local,
        ..
    } = source;
    let _ = tokio::fs::create_dir_all(state.spool_dir.join("migration")).await;
    for (t, account) in queue {
        // A transfer cancelled while it waited is left alone.
        match store::get(&state.db, t.id).await {
            Ok(Some(now)) if now.status == "running" => {}
            _ => continue,
        }
        let Some(script) = panel.export_script(&account) else {
            exec::fail_transfer(&state, &t, "not an account name").await;
            continue;
        };
        let _ = store::set_progress(
            &state.db,
            t.id,
            &Progress {
                status: "running",
                progress_percent: 0,
                current_step: "Fetching the account from the old server",
                size_bytes: None,
                steps: &json!([]),
                plan: None,
                error_message: None,
            },
        )
        .await;
        let log = logger(&state, t.id);
        let _ = log.send(format!("Connecting to {host}:{port} as {user}."));
        let source = remote::Source {
            host: host.clone(),
            port,
            user: user.clone(),
            credential: same_credential(&credential),
            host_key: host_key.clone(),
            path: String::new(),
            allow_local,
        };
        let dest = state.spool_dir.join("migration").join(&t.backup_file);
        let (on_progress, on_line) = (log.clone(), log.clone());
        let result = remote::run_to_file(
            source,
            &script,
            &dest,
            state.max_backup_bytes,
            move |bytes| {
                let _ = on_progress.send(format!("Received {} MiB.", bytes / (1024 * 1024)));
            },
            move |line| {
                if let Some(l) = log_line(line) {
                    let _ = on_line.send(l);
                }
            },
        )
        .await;
        match result {
            Ok(done) => {
                let _ = log.send(format!(
                    "Received the account: {} byte(s). Starting the import.",
                    done.bytes
                ));
                drop(log);
                // Let the log catch up before the plan's lines.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                if start(&state, &t).await.is_err() {
                    exec::fail_transfer(&state, &t, "the plan could not be made").await;
                }
            }
            Err(e) => {
                drop(log);
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                exec::fail_transfer(&state, &t, &e.to_string()).await;
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_account_names_reach_the_script() {
        for panel in [
            Panel::Webuzo,
            Panel::Cpanel,
            Panel::Cwp,
            Panel::Directadmin,
            Panel::Vestacp,
            Panel::Plesk,
            Panel::Ispconfig,
            Panel::Interworx,
        ] {
            assert!(
                panel
                    .export_script("alice_1")
                    .unwrap()
                    .contains("U='alice_1'")
            );
            assert!(
                panel
                    .export_script("shop-1.example")
                    .unwrap()
                    .contains("U='shop-1.example'")
            );
            for bad in [
                "",
                "Alice",
                "a'b",
                "a b",
                "a;rm",
                "../x",
                "..",
                "-x",
                &"a".repeat(33),
            ] {
                assert!(panel.export_script(bad).is_none(), "{bad}");
            }
        }
    }

    #[test]
    fn default_names_drop_what_ours_do_not_allow() {
        assert_eq!(default_name("shop-1.example"), "shop1example");
        assert_eq!(default_name("bob"), "bob");
    }

    #[test]
    fn scan_lines_become_accounts() {
        let taken = std::collections::BTreeSet::from(["bob".to_owned()]);
        let a = account_of(
            r#"BP-ACCOUNT {"user":"bob","domain":"Example.COM","email":"b@example.com","plan":"Gold","owner":"root","created":"1700000000","domains":3}"#,
            &taken,
        )
        .unwrap();
        assert_eq!(a.username, "bob");
        assert_eq!(a.domain.as_deref(), Some("example.com"));
        assert_eq!(a.domains, 3);
        assert_eq!(a.created, Some(1_700_000_000));
        assert!(a.exists_here);
        assert!(account_of(r#"BP-ACCOUNT {"user":"x y"}"#, &taken).is_none());
        assert!(account_of("noise", &taken).is_none());
        let c = account_of(
            "BP-TSV\tbob\tbob.net\tb@bob.net\tGold\tNULL\t1700000000",
            &taken,
        )
        .unwrap();
        assert_eq!(
            (
                c.username.as_str(),
                c.domain.as_deref(),
                c.plan.as_deref(),
                c.owner
            ),
            ("bob", Some("bob.net"), Some("Gold"), None)
        );
        assert_eq!(c.created, Some(1_700_000_000));
    }

    #[test]
    fn export_lines_are_logged_plainly() {
        assert_eq!(
            log_line("BP-LOG Dumping database: a_b").as_deref(),
            Some("Dumping database: a_b")
        );
        assert_eq!(
            log_line("tar: x: file changed").as_deref(),
            Some("Server: tar: x: file changed")
        );
        assert_eq!(log_line("  "), None);
    }
}
