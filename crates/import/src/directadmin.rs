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
//! Only the layout of DirectAdmin's data was used to write this, no DirectAdmin code.

use std::collections::BTreeMap;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_value_and_colon_lines_are_read() {
        let p = pairs("username=alice\r\ndomain=example.com\nbroken\n");
        assert_eq!(p.get("username").map(String::as_str), Some("alice"));
        assert_eq!(p.get("domain").map(String::as_str), Some("example.com"));
        let c: Vec<_> = colon_lines("info:$6$x:1\n# no\nsales: a@b.c,d@e.f\n").collect();
        assert_eq!(c, vec![("info", "$6$x:1"), ("sales", "a@b.c,d@e.f")]);
    }
}
