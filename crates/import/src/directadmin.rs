//! DirectAdmin accounts.
//!
//! The panel builds an export on the DirectAdmin server over SSH (the migration module's export
//! script) from where DirectAdmin keeps the account:
//!
//! | In the archive | Is |
//! |---|---|
//! | `directadmin/user.conf` | DirectAdmin's `key=value` file of the account (`username`, `domain`, `email`, `package`) |
//! | `directadmin/home` | the home folder's path |
//! | `directadmin/domains.list` | the account's domains |
//! | `directadmin/domains/<domain>.subdomains`, `.pointers` | its subdomains and pointers (aliases) |
//! | `directadmin/mail/<domain>/passwd`, `quota`, `aliases` | from `/etc/virtual/<domain>`: mailboxes with their hashes, quotas, forwarders |
//! | `mysql.sql`, `mysql/<db>.sql` | the MySQL grants and a dump per database |
//! | `dnszones/<zone>.db` | the DNS zones |
//! | `cron/<user>` | the crontab |
//! | `homedir/` | the home folder: the main domain's `public_html` as `homedir/public_html`, other domains in `domains/<domain>/public_html`, the mail (from `imap/<domain>/<box>/Maildir`) in `homedir/mail/<domain>/<box>` |
//!
//! A backup DirectAdmin made itself (`user.<creator>.<user>.tar.zst`, or `.tar.gz`) is turned
//! into that same layout first by [`convert_backup`]; see there.
//!
//! Only the layout of DirectAdmin's data was used to write this, no DirectAdmin code.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};

use crate::{
    ImportError,
    archive::Archive,
    cpanel,
    model::{
        Account, ArchivePath, Domain, DomainKind, Files, Forwarder, ImportModel, Mailbox, Source,
        SourceKind, valid_domain,
    },
};

/// Whether an archive is a DirectAdmin account export.
#[must_use]
pub fn detect(a: &Archive) -> bool {
    a.has("directadmin/user.conf")
}

/// The mail directories' top level is listed (to know which mailboxes have mail).
#[must_use]
pub fn keep_home(path: &str) -> bool {
    path.strip_prefix("homedir/mail/")
        .is_some_and(|rest| rest.split('/').count() <= 2)
}

/// `key=value` lines.
fn pairs(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let (k, v) = l.trim_end_matches('\r').split_once('=')?;
            Some((k.trim().to_owned(), v.trim().to_owned()))
        })
        .collect()
}

fn lines(a: &Archive, path: &str) -> Vec<String> {
    a.text(path)
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

/// Reads the model out of an archive.
///
/// # Errors
/// [`ImportError::Invalid`] when `user.conf` has no user name.
pub fn parse(a: &Archive) -> Result<ImportModel, ImportError> {
    let conf = pairs(&a.text("directadmin/user.conf").unwrap_or_default());
    let user = conf
        .get("username")
        .filter(|u| !u.is_empty())
        .cloned()
        .ok_or_else(|| ImportError::Invalid("`user.conf` has no username".into()))?;
    let main = conf
        .get("domain")
        .map(|d| d.to_ascii_lowercase())
        .filter(|d| valid_domain(d));
    let mut model = ImportModel::new(
        Source {
            kind: SourceKind::Directadmin,
            version: None,
        },
        Account {
            username: user.clone(),
            email: conf.get("email").filter(|e| e.contains('@')).cloned(),
            plan: conf.get("package").filter(|p| !p.is_empty()).cloned(),
            locale: None,
            main_domain: main.clone(),
            created_at: None,
        },
    );

    // Domains: the main one is the web root; the others keep their own folder.
    let mut found: BTreeMap<String, Domain> = BTreeMap::new();
    let mut listed: Vec<String> = lines(a, "directadmin/domains.list")
        .into_iter()
        .map(|d| d.to_ascii_lowercase())
        .collect();
    if let Some(m) = &main
        && !listed.contains(m)
    {
        listed.insert(0, m.clone());
    }
    for d in &listed {
        if !valid_domain(d) {
            model.warn(
                "domain_skipped",
                format!("`{d}` is not a usable domain name."),
            );
            continue;
        }
        let is_main = Some(d) == main.as_ref();
        let web = if is_main {
            "public_html".to_owned()
        } else {
            format!("domains/{d}/public_html")
        };
        found.insert(
            d.clone(),
            Domain {
                name: d.clone(),
                kind: if is_main {
                    DomainKind::Main
                } else {
                    DomainKind::Addon
                },
                docroot: Some(web.clone()),
                php_version: None,
            },
        );
        for sub in lines(a, &format!("directadmin/domains/{d}.subdomains")) {
            let name = format!("{}.{d}", sub.to_ascii_lowercase());
            if valid_domain(&name) {
                found.entry(name.clone()).or_insert(Domain {
                    name,
                    kind: DomainKind::Sub,
                    docroot: Some(format!("{web}/{sub}")),
                    php_version: None,
                });
            }
        }
        for pointer in lines(a, &format!("directadmin/domains/{d}.pointers")) {
            let name = pointer
                .split('=')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if valid_domain(&name) {
                found.entry(name.clone()).or_insert(Domain {
                    name,
                    kind: DomainKind::Alias,
                    docroot: None,
                    php_version: None,
                });
            }
        }
    }
    let (mains, rest): (Vec<_>, Vec<_>) = found
        .into_values()
        .partition(|d| d.kind == DomainKind::Main);
    model.domains.extend(mains);
    model.domains.extend(rest);

    cpanel::databases(a, &mut model);
    cpanel::dns(a, &mut model);
    cpanel::cron(a, &mut model, &user);
    for d in &listed {
        mail(a, &mut model, d);
    }
    if a.home_entries > 0 {
        model.files = Some(Files {
            root: ArchivePath::new(crate::HOME)?,
            entries: a.home_entries,
            bytes: a.home_bytes,
        });
    } else {
        model.warn("files_missing", "The export has no home folder.");
    }
    for note in lines(a, NOTES) {
        model.warn("backup_part_skipped", note);
    }
    Ok(model)
}

/// `local:value` lines (DirectAdmin's `passwd`, `quota` and `aliases` files).
fn colon_lines(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines().filter_map(|l| {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') {
            return None;
        }
        l.split_once(':').map(|(k, v)| (k.trim(), v.trim()))
    })
}

fn mail(a: &Archive, model: &mut ImportModel, domain: &str) {
    if !valid_domain(domain) {
        return;
    }
    let base = format!("directadmin/mail/{domain}");
    let quota = a.text(&format!("{base}/quota")).unwrap_or_default();
    let quota_of = |local: &str| {
        colon_lines(&quota)
            .find(|(k, _)| *k == local)
            .and_then(|(_, v)| v.parse::<u64>().ok())
            .filter(|b| *b > 0)
            .map(|b| b.div_ceil(1024 * 1024))
    };
    let passwd = a.text(&format!("{base}/passwd")).unwrap_or_default();
    let mut boxes = std::collections::BTreeSet::new();
    for (local, rest) in colon_lines(&passwd) {
        let local = local.to_ascii_lowercase();
        if local.is_empty() || local.contains(['@', '/']) {
            continue;
        }
        let hash = rest
            .split(':')
            .next()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(str::to_owned);
        let maildir = format!("homedir/mail/{domain}/{local}");
        boxes.insert(local.clone());
        model.mailboxes.push(Mailbox {
            quota_mb: quota_of(&local),
            password_hash: hash,
            maildir: a
                .has_dir(&maildir)
                .then(|| ArchivePath::new(&maildir).ok())
                .flatten(),
            local,
            domain: domain.to_owned(),
        });
    }
    let aliases = a.text(&format!("{base}/aliases")).unwrap_or_default();
    for (local, dests) in colon_lines(&aliases) {
        let local = local.to_ascii_lowercase();
        if local.is_empty() || local.contains(['@', '/']) {
            continue;
        }
        let destinations: Vec<String> = dests
            .split(',')
            .map(|d| d.trim().to_ascii_lowercase())
            .filter(|d| d.contains('@') && !d.starts_with('|') && !d.starts_with(':'))
            .collect();
        if destinations.is_empty() {
            // A mailbox's own entry, a pipe or `:fail:`: not a forwarder here.
            if !boxes.contains(&local) && !dests.is_empty() {
                model.warn(
                    "forwarder_skipped",
                    format!("The forwarder `{local}@{domain}` is not a plain address list."),
                );
            }
            continue;
        }
        model.forwarders.push(Forwarder {
            local,
            domain: domain.to_owned(),
            destinations,
        });
    }
}

// ------------------------------------------------------------------ DirectAdmin's own backups

/// Lines the converter leaves for the reader: parts of a backup that were not brought over.
const NOTES: &str = "directadmin/notes";
/// Largest metadata file of a DirectAdmin backup that is read.
const MAX_META: u64 = 4 * 1024 * 1024;

/// What [`convert_backup`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Converted {
    /// The account's user name in the backup.
    pub user: String,
    /// Its main domain, when `user.conf` names a usable one.
    pub main_domain: Option<String>,
    /// Entries written.
    pub entries: u64,
    /// Bytes of file content written.
    pub bytes: u64,
    /// The databases whose dump is in the backup.
    pub databases: BTreeSet<String>,
    /// The mailboxes (`local@domain`) the backup lists.
    pub mailboxes: BTreeSet<String>,
}

fn convert_error(e: impl std::fmt::Display) -> ImportError {
    ImportError::Archive(e.to_string())
}

/// `%41` and `+` back to what they stand for.
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The `GRANT` statements (as `mysql.sql` has them) for one database's `<db>.conf` of a
/// DirectAdmin backup: `<user>=...&passwd=<hash>&...` lines.
fn grants_of(db: &str, conf: &str) -> String {
    let mut out = String::new();
    for (user, value) in conf.lines().filter_map(|l| l.trim().split_once('=')) {
        let user = user.trim();
        if !value.contains("passwd=") || !crate::model::valid_identifier(user) {
            continue;
        }
        let hash = value
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| *k == "passwd")
            .map(|(_, v)| url_decode(v))
            // MySQL's own `*<40 hex>` hash; anything else is not used.
            .filter(|h| {
                h.len() == 41 && h.starts_with('*') && h[1..].bytes().all(|b| b.is_ascii_hexdigit())
            });
        out.push_str(&format!(
            "GRANT ALL PRIVILEGES ON `{db}`.* TO '{user}'@'localhost'"
        ));
        if let Some(h) = hash {
            out.push_str(&format!(" IDENTIFIED BY PASSWORD '{h}'"));
        }
        out.push_str(";\n");
    }
    out
}

/// A crontab out of DirectAdmin's `crontab.conf` (`<id>=<schedule> <command>` lines and
/// `MAILTO=`-like settings).
fn crontab_of(conf: &str) -> String {
    let mut out = String::new();
    for (k, v) in conf.lines().filter_map(|l| l.trim().split_once('=')) {
        if k.bytes().all(|b| b.is_ascii_digit()) && !k.is_empty() {
            out.push_str(v.trim());
        } else {
            out.push_str(&format!("{}={}", k.trim(), v.trim()));
        }
        out.push('\n');
    }
    out
}

/// Where an entry of a DirectAdmin backup goes in the export layout.
enum Target {
    /// Copied as it is, to this path.
    Copy(String),
    /// Read, and written later in another form.
    Keep,
    /// Not brought over.
    Skip,
}

fn target(rel: &str, main: Option<&str>) -> Target {
    let parts: Vec<&str> = rel.split('/').collect();
    match parts.as_slice() {
        // Written first, out of the first read.
        ["backup", "user.conf"] => Target::Skip,
        ["backup", "crontab.conf"] => Target::Keep,
        ["backup", file] if file.ends_with(".sql") => Target::Copy(format!("mysql/{file}")),
        ["backup", file] if file.ends_with(".conf") => Target::Keep,
        ["backup", d, "domain.conf"] if valid_domain(d) => Target::Keep,
        ["backup", d, "subdomain.list"] if valid_domain(d) => {
            Target::Copy(format!("directadmin/domains/{d}.subdomains"))
        }
        ["backup", d, "domain.pointers"] if valid_domain(d) => {
            Target::Copy(format!("directadmin/domains/{d}.pointers"))
        }
        ["backup", d, "email", f @ ("passwd" | "quota" | "aliases")] if valid_domain(d) => {
            Target::Copy(format!("directadmin/mail/{d}/{f}"))
        }
        ["backup", d, zone] if valid_domain(d) && *zone == format!("{d}.db") => {
            Target::Copy(format!("dnszones/{d}.db"))
        }
        [
            "backup",
            d,
            "email",
            "data",
            "imap",
            b,
            "Maildir",
            rest @ ..,
        ] if valid_domain(d) => Target::Copy(mail_path(d, b, rest)),
        ["imap", d, b, "Maildir", rest @ ..] if valid_domain(d) => {
            Target::Copy(mail_path(d, b, rest))
        }
        ["domains", d, "public_html", rest @ ..] if valid_domain(d) => {
            let base = if Some(*d) == main {
                "homedir/public_html".to_owned()
            } else {
                format!("homedir/domains/{d}/public_html")
            };
            Target::Copy(if rest.is_empty() {
                base
            } else {
                format!("{base}/{}", rest.join("/"))
            })
        }
        _ => Target::Skip,
    }
}

fn mail_path(domain: &str, mailbox: &str, rest: &[&str]) -> String {
    let base = format!("homedir/mail/{domain}/{}", mailbox.to_ascii_lowercase());
    if rest.is_empty() {
        base
    } else {
        format!("{base}/{}", rest.join("/"))
    }
}

/// Reads `user.conf` out of a DirectAdmin backup; answers it and the folder the backup sits in
/// (`""` when `backup/` is at the top).
fn find_user_conf<R: Read>(reader: R) -> Result<(String, String), ImportError> {
    let mut tar = tar::Archive::new(crate::extract::decompressed(reader)?);
    for entry in tar.entries().map_err(convert_error)? {
        let mut entry = entry.map_err(convert_error)?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(convert_error)?
            .to_string_lossy()
            .into_owned();
        let Some(path) = crate::extract::clean(&path)? else {
            continue;
        };
        // The export this module reads (made over SSH) is not DirectAdmin's own backup.
        let ours = |p: &str| p.starts_with("directadmin/") || p.starts_with("homedir/");
        if ours(&path) || crate::extract::below_root(&path).is_some_and(ours) {
            return Err(ImportError::Unrecognised);
        }
        let prefix = if path == "backup/user.conf" {
            String::new()
        } else if crate::extract::below_root(&path) == Some("backup/user.conf") {
            format!("{}/", path.split('/').next().unwrap_or_default())
        } else {
            continue;
        };
        if entry.header().size().unwrap_or(0) > MAX_META {
            return Err(ImportError::Invalid("`user.conf` is too big".into()));
        }
        let mut text = String::new();
        entry
            .read_to_string(&mut text)
            .map_err(|_| ImportError::Invalid("`user.conf` is not text".into()))?;
        return Ok((text, prefix));
    }
    Err(ImportError::Unrecognised)
}

/// The user name and main domain in a backup DirectAdmin made (from `backup/user.conf`).
/// Reads only as far as that file.
///
/// # Errors
/// [`ImportError::Unrecognised`] when it is not such a backup; [`ImportError::Invalid`] when
/// `user.conf` names no user.
pub fn backup_owner<R: Read>(reader: R) -> Result<(String, Option<String>), ImportError> {
    let (conf, _) = find_user_conf(reader)?;
    owner_of(&pairs(&conf))
}

fn owner_of(conf: &BTreeMap<String, String>) -> Result<(String, Option<String>), ImportError> {
    let user = conf
        .get("username")
        .filter(|u| !u.is_empty() && !u.contains(['/', '.']))
        .cloned()
        .ok_or_else(|| ImportError::Invalid("`user.conf` has no username".into()))?;
    let main = conf
        .get("domain")
        .map(|d| d.to_ascii_lowercase())
        .filter(|d| valid_domain(d));
    Ok((user, main))
}

/// Whether the archive `reader` gives is a backup DirectAdmin made (it has `backup/user.conf`).
/// Reads only as far as that file, or as far as the first entry of the export layout.
#[must_use]
pub fn is_backup<R: Read>(reader: R) -> bool {
    find_user_conf(reader).is_ok()
}

/// Turns a backup DirectAdmin made into the export layout this module reads, as a `.tar.gz`
/// written to `out`. `open` is called twice: the first read only goes as far as
/// `backup/user.conf` (for the main domain), the second converts.
///
/// | In DirectAdmin's backup | Becomes |
/// |---|---|
/// | `backup/user.conf` | `directadmin/user.conf` (the first entry) |
/// | `backup/<domain>/domain.conf` | a line of `directadmin/domains.list` |
/// | `backup/<domain>/subdomain.list`, `domain.pointers` | `directadmin/domains/<domain>.subdomains`, `.pointers` |
/// | `backup/<domain>/email/passwd`, `quota`, `aliases` | `directadmin/mail/<domain>/...` |
/// | `backup/<domain>/<domain>.db` | `dnszones/<domain>.db` |
/// | `backup/<db>.sql`, `backup/<db>.conf` | `mysql/<db>.sql`, its users' grants in `mysql.sql` |
/// | `backup/crontab.conf` | `cron/<user>` |
/// | `domains/<domain>/public_html` | `homedir/public_html` (main domain), `homedir/domains/<domain>/public_html` |
/// | `imap/<domain>/<box>/Maildir`, `backup/<domain>/email/data/imap/<box>/Maildir` | `homedir/mail/<domain>/<box>` |
///
/// Anything else (`backup/home.tar.gz`, logs, statistics) is left out and named in a note the
/// reader turns into a warning. Only plain files and folders are copied.
///
/// # Errors
/// [`ImportError::Unrecognised`] when it is not a DirectAdmin backup; others for a broken
/// archive, an unsafe path or `out` failing.
pub fn convert_backup<R: Read, W: Write>(
    open: impl Fn() -> std::io::Result<R>,
    out: W,
) -> Result<Converted, ImportError> {
    let (conf_text, prefix) = find_user_conf(open().map_err(convert_error)?)?;
    let (user, main) = owner_of(&pairs(&conf_text))?;

    let mut tar = tar::Archive::new(crate::extract::decompressed(
        open().map_err(convert_error)?,
    )?);
    let gz = flate2::write::GzEncoder::new(out, flate2::Compression::fast());
    let mut builder = tar::Builder::new(gz);
    let mut done = Converted {
        user: user.clone(),
        main_domain: main.clone(),
        ..Converted::default()
    };
    let mut domains: BTreeSet<String> = main.iter().cloned().collect();
    let mut grants = String::new();
    // Databases with settings in the backup: each should have its dump too.
    let mut db_confs: BTreeSet<String> = BTreeSet::new();
    let mut crontab: Option<String> = None;
    let mut notes: BTreeSet<String> = BTreeSet::new();
    let mut made_dirs: BTreeSet<String> = BTreeSet::new();
    // `user.conf` first: a reader then knows the layout from the first entry.
    append_text(&mut builder, "directadmin/user.conf", &conf_text)?;
    done.entries += 1;
    for entry in tar.entries().map_err(convert_error)? {
        let mut entry = entry.map_err(convert_error)?;
        let kind = entry.header().entry_type();
        let path = entry
            .path()
            .map_err(convert_error)?
            .to_string_lossy()
            .into_owned();
        let Some(path) = crate::extract::clean(&path)? else {
            continue;
        };
        let Some(rel) = path.strip_prefix(&prefix) else {
            continue;
        };
        let rel = {
            // Domain names (the folder below `backup`, `domains` and `imap`) in lower case.
            let mut p: Vec<String> = rel.split('/').map(str::to_owned).collect();
            let folder = match p[0].as_str() {
                "backup" => p.len() > 2,
                "domains" | "imap" => p.len() > 1,
                _ => false,
            };
            if folder {
                p[1] = p[1].to_ascii_lowercase();
            }
            p.join("/")
        };
        let size = entry.header().size().unwrap_or(0);
        match target(&rel, main.as_deref()) {
            Target::Skip => {
                let top: Vec<&str> = rel.split('/').take(3).collect();
                let what = match top.as_slice() {
                    ["backup", "home.tar.gz"] => Some(
                        "the home folder outside the domains (`backup/home.tar.gz`)".to_owned(),
                    ),
                    ["backup", "email_data", ..] => {
                        Some("the mail of the account's own system mailbox".to_owned())
                    }
                    _ => None,
                };
                if let Some(w) = what {
                    notes.insert(format!("Not brought over: {w}."));
                }
            }
            Target::Keep => {
                if !kind.is_file() {
                    continue;
                }
                let parts: Vec<&str> = rel.split('/').collect();
                if let ["backup", d, "domain.conf"] = parts.as_slice() {
                    domains.insert((*d).to_owned());
                    continue;
                }
                if size > MAX_META {
                    notes.insert(format!("Not brought over: `{rel}` is too big to read."));
                    continue;
                }
                let mut text = String::new();
                if entry.read_to_string(&mut text).is_err() {
                    continue;
                }
                match parts.as_slice() {
                    ["backup", "crontab.conf"] => crontab = Some(crontab_of(&text)),
                    ["backup", file] => {
                        if let Some(db) = file.strip_suffix(".conf")
                            && crate::model::valid_identifier(db)
                        {
                            let g = grants_of(db, &text);
                            if !g.is_empty() || text.contains("db_collation") {
                                db_confs.insert(db.to_owned());
                            }
                            grants.push_str(&g);
                        }
                    }
                    _ => {}
                }
            }
            Target::Copy(new) => {
                let Some(new) = crate::extract::clean(&new)? else {
                    continue;
                };
                if !(kind.is_file() || kind.is_dir()) {
                    continue;
                }
                // The folders above a file, so the reader sees them even when the backup
                // lists none.
                let mut parent = String::new();
                for part in new
                    .split('/')
                    .collect::<Vec<_>>()
                    .iter()
                    .rev()
                    .skip(1)
                    .rev()
                {
                    if !parent.is_empty() {
                        parent.push('/');
                    }
                    parent.push_str(part);
                    if made_dirs.insert(parent.clone()) {
                        append_dir(&mut builder, &parent, 0o755, 0)?;
                        done.entries += 1;
                    }
                }
                let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
                let mtime = entry.header().mtime().unwrap_or(0);
                if kind.is_dir() {
                    if made_dirs.insert(new.clone()) {
                        append_dir(&mut builder, &new, mode, mtime)?;
                        done.entries += 1;
                    }
                    continue;
                }
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(mode);
                header.set_mtime(mtime);
                header.set_size(size);
                if let Some(db) = new
                    .strip_prefix("mysql/")
                    .and_then(|f| f.strip_suffix(".sql"))
                {
                    done.databases.insert(db.to_owned());
                }
                // The mailbox list is read on the way, to tell what the backup holds.
                if let Some(domain) = new
                    .strip_prefix("directadmin/mail/")
                    .and_then(|r| r.strip_suffix("/passwd"))
                    && size <= MAX_META
                {
                    let mut buf = Vec::new();
                    entry.read_to_end(&mut buf).map_err(convert_error)?;
                    for (local, _) in colon_lines(&String::from_utf8_lossy(&buf)) {
                        done.mailboxes
                            .insert(format!("{}@{domain}", local.to_ascii_lowercase()));
                    }
                    builder
                        .append_data(&mut header, &new, buf.as_slice())
                        .map_err(convert_error)?;
                } else {
                    builder
                        .append_data(&mut header, &new, &mut entry)
                        .map_err(convert_error)?;
                }
                done.entries += 1;
                done.bytes += size;
            }
        }
    }
    for db in db_confs.difference(&done.databases) {
        notes.insert(format!(
            "The database `{db}` has its users in the backup but no data (the backup was made without \"Database Data\")."
        ));
    }
    let list: String = domains.iter().map(|d| format!("{d}\n")).collect();
    append_text(&mut builder, "directadmin/domains.list", &list)?;
    if !grants.is_empty() {
        append_text(&mut builder, "mysql.sql", &grants)?;
    }
    if let Some(c) = crontab {
        append_text(&mut builder, &format!("cron/{user}"), &c)?;
    }
    if !notes.is_empty() {
        let text: String = notes.iter().map(|n| format!("{n}\n")).collect();
        append_text(&mut builder, NOTES, &text)?;
    }
    builder
        .into_inner()
        .map_err(convert_error)?
        .finish()
        .map_err(convert_error)?;
    Ok(done)
}

fn append_dir<W: Write>(
    builder: &mut tar::Builder<W>,
    path: &str,
    mode: u32,
    mtime: u64,
) -> Result<(), ImportError> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_mode(mode);
    header.set_mtime(mtime);
    header.set_size(0);
    builder
        .append_data(&mut header, path, std::io::empty())
        .map_err(convert_error)
}

fn append_text<W: Write>(
    builder: &mut tar::Builder<W>,
    path: &str,
    text: &str,
) -> Result<(), ImportError> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(0o644);
    header.set_size(text.len() as u64);
    builder
        .append_data(&mut header, path, text.as_bytes())
        .map_err(convert_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_users_and_cron_lines_are_turned_into_the_export_files() {
        let g = grants_of(
            "alice_wp",
            "accesshosts=0=localhost\nalice_wp=alter_priv=Y&passwd=%2A2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19&select_priv=Y\nalice_ro=passwd=caching%24sha2\n",
        );
        assert_eq!(
            g,
            "GRANT ALL PRIVILEGES ON `alice_wp`.* TO 'alice_wp'@'localhost' IDENTIFIED BY PASSWORD '*2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19';\nGRANT ALL PRIVILEGES ON `alice_wp`.* TO 'alice_ro'@'localhost';\n"
        );
        assert_eq!(
            crontab_of("MAILTO=a@b.c\n1=*/5 * * * * php cron.php\n"),
            "MAILTO=a@b.c\n*/5 * * * * php cron.php\n"
        );
        assert_eq!(url_decode("a%2Ab+c%"), "a*b c%");
    }

    #[test]
    fn key_value_and_colon_lines_are_read() {
        let p = pairs("username=alice\r\ndomain=example.com\nbroken\n");
        assert_eq!(p.get("username").map(String::as_str), Some("alice"));
        assert_eq!(p.get("domain").map(String::as_str), Some("example.com"));
        let c: Vec<_> = colon_lines("info:$6$x:1\n# no\nsales: a@b.c,d@e.f\n").collect();
        assert_eq!(c, vec![("info", "$6$x:1"), ("sales", "a@b.c,d@e.f")]);
    }
}
