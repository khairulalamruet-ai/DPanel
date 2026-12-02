//! VestaCP accounts (and HestiaCP, which keeps the same layout).
//!
//! The panel builds an export on the VestaCP server over SSH (the migration module's export
//! script) from where VestaCP keeps the account. VestaCP's own files are lines of
//! `KEY='value'` pairs, one line per object:
//!
//! | In the archive | Is |
//! |---|---|
//! | `vesta/user.conf` | the account (`CONTACT`, `PACKAGE`) |
//! | `vesta/web.conf` | its web domains (`DOMAIN`, `ALIAS`), the first one the main domain |
//! | `vesta/mail.conf`, `vesta/dns.conf` | its mail and DNS domains (`DOMAIN`, `CATCHALL`) |
//! | `vesta/mail/<domain>.conf` | the mailboxes of a domain (`ACCOUNT`, `ALIAS`, `FWD`, `FWD_ONLY`, `MD5`, `QUOTA`) |
//! | `vesta/db.conf` | its databases (`DB`, `DBUSER`, `MD5`, `TYPE`) |
//! | `mysql.sql`, `mysql/<db>.sql`, `psql/<db>.sql` | the MySQL grants and a dump per database |
//! | `dnszones/<zone>.db` | the DNS zones (from `~/conf/dns`) |
//! | `cron/<user>` | the crontab |
//! | `homedir/` | the home folder: the main domain's `web/<domain>/public_html` as `homedir/public_html`, the others in `web/<domain>/public_html`, the mail in `mail/<domain>/<box>` |
//!
//! Only the layout of VestaCP's data was used to write this, no VestaCP code.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    ImportError,
    archive::Archive,
    cpanel,
    model::{
        Account, ArchivePath, DbUser, Domain, DomainKind, Engine, Files, Forwarder, Grant,
        ImportModel, Mailbox, Source, SourceKind, valid_domain, valid_identifier,
    },
};

/// Whether an archive is a VestaCP account export.
#[must_use]
pub fn detect(a: &Archive) -> bool {
    a.has("vesta/user.conf")
}

/// The mail directories' top level is listed (to know which mailboxes have mail).
#[must_use]
pub fn keep_home(path: &str) -> bool {
    path.strip_prefix("homedir/mail/")
        .is_some_and(|rest| rest.split('/').count() <= 2)
}

/// One line of `KEY='value'` pairs (values may hold spaces; a `'` inside one is not used by
/// VestaCP).
fn conf_line(line: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut rest = line.trim();
    while let Some(eq) = rest.find("='") {
        let key = rest[..eq].trim().to_owned();
        let after = &rest[eq + 2..];
        let Some(end) = after.find('\'') else { break };
        if !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            out.insert(key, after[..end].to_owned());
        }
        rest = &after[end + 1..];
    }
    out
}

/// The objects of a conf file (one per line).
fn conf(a: &Archive, path: &str) -> Vec<BTreeMap<String, String>> {
    a.text(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(conf_line)
        .filter(|m| !m.is_empty())
        .collect()
}

fn list(value: Option<&String>) -> Vec<String> {
    value
        .map(|v| {
            v.split([',', ' '])
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// VestaCP keeps mail passwords as `{MD5}$1$...` (an MD5-crypt hash with Dovecot's prefix).
fn mail_hash(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let bare = raw
        .strip_prefix("{MD5}")
        .filter(|r| r.starts_with('$'))
        .unwrap_or(raw);
    (!bare.is_empty()).then(|| bare.to_owned())
}

/// Reads the model out of an archive.
///
/// # Errors
/// [`ImportError::Invalid`] when the export does not name its user.
pub fn parse(a: &Archive) -> Result<ImportModel, ImportError> {
    // `user.conf` has one setting a line.
    let user_conf: BTreeMap<String, String> =
        conf(a, "vesta/user.conf").into_iter().flatten().collect();
    let user = a
        .text("vesta/user")
        .map(|u| u.trim().to_owned())
        .filter(|u| !u.is_empty())
        .ok_or_else(|| ImportError::Invalid("the export does not name its user".into()))?;
    let web = conf(a, "vesta/web.conf");
    let main = web
        .iter()
        .filter_map(|w| w.get("DOMAIN"))
        .map(|d| d.to_ascii_lowercase())
        .find(|d| valid_domain(d));
    let mut model = ImportModel::new(
        Source {
            kind: SourceKind::Vestacp,
            version: None,
        },
        Account {
            username: user.clone(),
            email: user_conf
                .get("CONTACT")
                .filter(|e| e.contains('@'))
                .cloned(),
            plan: user_conf.get("PACKAGE").filter(|p| !p.is_empty()).cloned(),
            locale: None,
            main_domain: main.clone(),
            created_at: None,
        },
    );

    // Domains: every web domain has its own folder; one below another of the account's
    // domains is a subdomain. Aliases are aliases; mail- and DNS-only domains are added too.
    let web_names: BTreeSet<String> = web
        .iter()
        .filter_map(|w| w.get("DOMAIN"))
        .map(|d| d.to_ascii_lowercase())
        .filter(|d| valid_domain(d))
        .collect();
    let mut found: BTreeMap<String, Domain> = BTreeMap::new();
    for w in &web {
        let Some(d) = w.get("DOMAIN").map(|d| d.to_ascii_lowercase()) else {
            continue;
        };
        if !valid_domain(&d) {
            model.warn(
                "domain_skipped",
                format!("`{d}` is not a usable domain name."),
            );
            continue;
        }
        let is_main = Some(&d) == main.as_ref();
        let parent = web_names
            .iter()
            .filter(|p| **p != d && d.ends_with(&format!(".{p}")))
            .max_by_key(|p| p.len());
        found.insert(
            d.clone(),
            Domain {
                name: d.clone(),
                kind: if is_main {
                    DomainKind::Main
                } else if parent.is_some() {
                    DomainKind::Sub
                } else {
                    DomainKind::Addon
                },
                docroot: Some(if is_main {
                    "public_html".to_owned()
                } else {
                    format!("web/{d}/public_html")
                }),
                php_version: None,
            },
        );
        for alias in list(w.get("ALIAS")) {
            if alias == format!("www.{d}") || !valid_domain(&alias) {
                continue;
            }
            found.entry(alias.clone()).or_insert(Domain {
                name: alias,
                kind: DomainKind::Alias,
                docroot: None,
                php_version: None,
            });
        }
    }
    let mail_domains: Vec<BTreeMap<String, String>> = conf(a, "vesta/mail.conf");
    for other in mail_domains.iter().chain(conf(a, "vesta/dns.conf").iter()) {
        let Some(d) = other.get("DOMAIN").map(|d| d.to_ascii_lowercase()) else {
            continue;
        };
        if valid_domain(&d) && !found.contains_key(&d) {
            found.insert(
                d.clone(),
                Domain {
                    name: d,
                    kind: if main.is_none() && found.is_empty() {
                        DomainKind::Main
                    } else {
                        DomainKind::Addon
                    },
                    docroot: None,
                    php_version: None,
                },
            );
        }
    }
    if main.is_none()
        && let Some(first) = found.values().find(|d| d.kind == DomainKind::Main)
    {
        model.account.main_domain = Some(first.name.clone());
    }
    let (mains, rest): (Vec<_>, Vec<_>) = found
        .into_values()
        .partition(|d| d.kind == DomainKind::Main);
    model.domains.extend(mains);
    model.domains.extend(rest);

    cpanel::databases(a, &mut model);
    db_users(a, &mut model);
    cpanel::dns(a, &mut model);
    cpanel::cron(a, &mut model, &user);
    for m in &mail_domains {
        let Some(d) = m.get("DOMAIN").map(|d| d.to_ascii_lowercase()) else {
            continue;
        };
        if valid_domain(&d) {
            mail(a, &mut model, &d, m.get("CATCHALL"));
        }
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

/// The database users of `db.conf` with their MySQL hashes (`MD5='*...'`), for those the grants
/// left without one.
fn db_users(a: &Archive, model: &mut ImportModel) {
    for db in conf(a, "vesta/db.conf") {
        let (Some(name), Some(user)) = (db.get("DB"), db.get("DBUSER")) else {
            continue;
        };
        if !valid_identifier(name) || !valid_identifier(user) {
            continue;
        }
        let engine = if db.get("TYPE").map(String::as_str) == Some("pgsql") {
            Engine::Postgres
        } else {
            Engine::Mysql
        };
        let hash = db
            .get("MD5")
            .filter(|h| engine == Engine::Mysql && h.len() == 41 && h.starts_with('*'))
            .cloned();
        if let Some(u) = model.db_users.iter_mut().find(|u| u.name == *user) {
            if u.password_hash.is_none() {
                u.password_hash = hash;
            }
            if !u.grants.iter().any(|g| g.database == *name) {
                u.grants.push(Grant {
                    database: name.clone(),
                    all_privileges: true,
                    privileges: Vec::new(),
                });
            }
            continue;
        }
        model.db_users.push(DbUser {
            name: user.clone(),
            engine,
            password_hash: hash,
            grants: vec![Grant {
                database: name.clone(),
                all_privileges: true,
                privileges: Vec::new(),
            }],
        });
    }
}

fn mail(a: &Archive, model: &mut ImportModel, domain: &str, catchall: Option<&String>) {
    let mut boxes = BTreeSet::new();
    for acc in conf(a, &format!("vesta/mail/{domain}.conf")) {
        let Some(local) = acc.get("ACCOUNT").map(|l| l.to_ascii_lowercase()) else {
            continue;
        };
        if local.is_empty() || local.contains(['@', '/']) {
            continue;
        }
        let maildir = format!("homedir/mail/{domain}/{local}");
        boxes.insert(local.clone());
        model.mailboxes.push(Mailbox {
            quota_mb: acc
                .get("QUOTA")
                .and_then(|q| q.parse::<u64>().ok())
                .filter(|q| *q > 0),
            password_hash: acc.get("MD5").and_then(|h| mail_hash(h)),
            maildir: a
                .has_dir(&maildir)
                .then(|| ArchivePath::new(&maildir).ok())
                .flatten(),
            local: local.clone(),
            domain: domain.to_owned(),
        });
        // Mail to the box goes on to these addresses too (only to them with FWD_ONLY).
        let fwd: Vec<String> = list(acc.get("FWD"))
            .into_iter()
            .filter(|d| d.contains('@'))
            .collect();
        if !fwd.is_empty() {
            if acc.get("FWD_ONLY").map(String::as_str) != Some("yes") {
                model.warn(
                    "forward_copy",
                    format!(
                        "`{local}@{domain}` forwarded and kept a copy; here its forwarder sends the mail on only."
                    ),
                );
            }
            model.forwarders.push(Forwarder {
                local: local.clone(),
                domain: domain.to_owned(),
                destinations: fwd,
            });
        }
        // Other names of the same box.
        for alias in list(acc.get("ALIAS")) {
            if alias.contains(['@', '/']) || boxes.contains(&alias) {
                continue;
            }
            model.forwarders.push(Forwarder {
                local: alias,
                domain: domain.to_owned(),
                destinations: vec![format!("{local}@{domain}")],
            });
        }
    }
    if let Some(to) = catchall
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| c.contains('@'))
    {
        model.forwarders.push(Forwarder {
            local: "*".to_owned(),
            domain: domain.to_owned(),
            destinations: vec![to],
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conf_lines_and_hashes_are_read() {
        let m = conf_line(
            "DOMAIN='example.com' ALIAS='www.example.com,shop.example.org' TPL='default' SUSPENDED='no' TIME='12:00:00'",
        );
        assert_eq!(m.get("DOMAIN").map(String::as_str), Some("example.com"));
        assert_eq!(
            list(m.get("ALIAS")),
            vec!["www.example.com", "shop.example.org"]
        );
        assert_eq!(
            conf_line("CMD='php /home/a/cron.php --x=1' JOB='1'")
                .get("CMD")
                .map(String::as_str),
            Some("php /home/a/cron.php --x=1")
        );
        assert_eq!(mail_hash("{MD5}$1$abc$def").as_deref(), Some("$1$abc$def"));
        assert_eq!(mail_hash("").as_deref(), None);
    }
}
