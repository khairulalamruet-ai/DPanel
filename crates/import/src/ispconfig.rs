//! ISPConfig clients.
//!
//! The panel builds an export on the ISPConfig server over SSH (the migration module's export
//! script) from ISPConfig's database and folders. One client is one account here; its websites
//! become its domains:
//!
//! | In the archive | Is |
//! |---|---|
//! | `ispconfig/user`, `ispconfig/home` | the client and its folder (`/var/www/clients/client<id>`) |
//! | `ispconfig/account.tsv` | user, email, limit template |
//! | `ispconfig/web_domains.tsv` | id, domain, type (`vhost`, `alias`, `subdomain`, `vhostsubdomain`, `vhostalias`), parent id, site folder, web folder |
//! | `ispconfig/mail_domains.tsv` | the mail domains |
//! | `ispconfig/mail_users.tsv` | address, password hash, quota (bytes), mail folder |
//! | `ispconfig/forwardings.tsv` | source, destinations, type (`alias`, `forward`, `catchall`, `aliasdomain`) |
//! | `ispconfig/databases.tsv` | database, kind, user, the user's MySQL hash |
//! | `mysql.sql`, `mysql/<db>.sql` | the MySQL grants and a dump per database |
//! | `dnszones/<zone>.db` | the DNS zones |
//! | `cron/<user>` | the cron jobs |
//! | `homedir/` | the client folder: the main website's web folder as `homedir/public_html`, the others in `web<n>/web`, the mail in `mail/<domain>/<box>` |
//!
//! Only the layout of ISPConfig's data was used to write this, no ISPConfig code.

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

/// Whether an archive is an ISPConfig client export.
#[must_use]
pub fn detect(a: &Archive) -> bool {
    a.has("ispconfig/account.tsv")
}

/// The mail directories' top level is listed (to know which mailboxes have mail).
#[must_use]
pub fn keep_home(path: &str) -> bool {
    path.strip_prefix("homedir/mail/")
        .is_some_and(|rest| rest.split('/').count() <= 2)
}

/// The rows of a tab-separated file (`mysql -B`: `NULL` is empty).
fn rows(a: &Archive, path: &str) -> Vec<Vec<String>> {
    a.text(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            l.split('\t')
                .map(|f| if f == "NULL" { "" } else { f.trim() })
                .map(str::to_owned)
                .collect()
        })
        .collect()
}

fn field(row: &[String], i: usize) -> &str {
    row.get(i).map_or("", String::as_str)
}

/// A folder of the client relative to its folder (`web1/web`), when it is inside it.
fn relative(path: &str, home: &str) -> Option<String> {
    let rel = path
        .trim_end_matches('/')
        .strip_prefix(home.trim_end_matches('/'))?
        .strip_prefix('/')?;
    (!rel.is_empty()
        && !rel
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == ".."))
    .then(|| rel.to_owned())
}

/// A website's document root: its folder plus its web folder (`web` for a website).
fn site_root(row: &[String], home: &str) -> Option<String> {
    let site = relative(field(row, 4), home)?;
    let web = field(row, 5).trim_matches('/');
    if web.split('/').any(|p| p == "." || p == "..") {
        return None;
    }
    Some(if web.is_empty() {
        format!("{site}/web")
    } else {
        format!("{site}/{web}")
    })
}

/// Reads the model out of an archive.
///
/// # Errors
/// [`ImportError::Invalid`] when the export does not name its client.
pub fn parse(a: &Archive) -> Result<ImportModel, ImportError> {
    let user = a
        .text("ispconfig/user")
        .map(|u| u.trim().to_owned())
        .filter(|u| !u.is_empty())
        .ok_or_else(|| ImportError::Invalid("the export does not name its client".into()))?;
    let home = a
        .text("ispconfig/home")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let account = rows(a, "ispconfig/account.tsv")
        .into_iter()
        .next()
        .unwrap_or_default();
    let web = rows(a, "ispconfig/web_domains.tsv");
    let mail_domains: Vec<String> = rows(a, "ispconfig/mail_domains.tsv")
        .iter()
        .map(|r| field(r, 0).to_ascii_lowercase())
        .filter(|d| valid_domain(d))
        .collect();
    let main_site = web.iter().find(|r| field(r, 2) == "vhost");
    let main = main_site
        .map(|r| field(r, 1).to_ascii_lowercase())
        .filter(|d| valid_domain(d))
        .or_else(|| mail_domains.first().cloned());
    let main_root = main_site.and_then(|r| site_root(r, &home));
    let email = field(&account, 1);
    let plan = field(&account, 2);
    let mut model = ImportModel::new(
        Source {
            kind: SourceKind::Ispconfig,
            version: None,
        },
        Account {
            username: user.clone(),
            email: email.contains('@').then(|| email.to_owned()),
            plan: (!plan.is_empty()).then(|| plan.to_owned()),
            locale: None,
            main_domain: main.clone(),
            created_at: None,
        },
    );

    // Each website's document root, by its id (a subdomain shows its parent's site).
    let roots: BTreeMap<&str, Option<String>> = web
        .iter()
        .map(|r| (field(r, 0), site_root(r, &home)))
        .collect();
    let in_main = |root: Option<String>| -> Option<String> {
        let root = root?;
        match main_root.as_deref() {
            Some(m) if root == m => Some("public_html".to_owned()),
            Some(m) => Some(
                root.strip_prefix(&format!("{m}/"))
                    .map_or_else(|| root.clone(), |below| format!("public_html/{below}")),
            ),
            None => Some(root),
        }
    };
    let mut seen = BTreeSet::new();
    for r in &web {
        let name = field(r, 1).to_ascii_lowercase();
        if !valid_domain(&name) {
            model.warn(
                "domain_skipped",
                format!("`{name}` is not a usable domain name."),
            );
            continue;
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        let is_main = Some(&name) == main.as_ref();
        let parent_root = || roots.get(field(r, 3)).cloned().flatten();
        let (kind, docroot) = match field(r, 2) {
            _ if is_main => (DomainKind::Main, Some("public_html".to_owned())),
            "alias" => (DomainKind::Alias, None),
            "subdomain" => (DomainKind::Sub, in_main(parent_root())),
            "vhostsubdomain" => (DomainKind::Sub, in_main(site_root(r, &home))),
            _ => (DomainKind::Addon, in_main(site_root(r, &home))),
        };
        model.domains.push(Domain {
            name,
            kind,
            docroot,
            php_version: None,
        });
    }
    for d in &mail_domains {
        if seen.insert(d.clone()) {
            model.domains.push(Domain {
                name: d.clone(),
                kind: if Some(d) == main.as_ref() {
                    DomainKind::Main
                } else {
                    DomainKind::Addon
                },
                docroot: None,
                php_version: None,
            });
        }
    }

    cpanel::databases(a, &mut model);
    db_users(a, &mut model);
    cpanel::dns(a, &mut model);
    cpanel::cron(a, &mut model, &user);
    if model
        .cron_jobs
        .iter()
        .any(|j| j.command.contains("/var/www/clients/"))
    {
        model.warn(
            "cron_path",
            "Some cron jobs name ISPConfig's folders (/var/www/clients/...); change them to the paths here.",
        );
    }
    mail(a, &mut model);
    if a.home_entries > 0 {
        model.files = Some(Files {
            root: ArchivePath::new(crate::HOME)?,
            entries: a.home_entries,
            bytes: a.home_bytes,
        });
    } else {
        model.warn("files_missing", "The export has no client folder.");
    }
    Ok(model)
}

/// The database users ISPConfig lists, with their MySQL hashes and a grant on their database.
fn db_users(a: &Archive, model: &mut ImportModel) {
    for row in rows(a, "ispconfig/databases.tsv") {
        let (db, user, hash) = (field(&row, 0), field(&row, 2), field(&row, 3));
        if !valid_identifier(db) || !valid_identifier(user) {
            continue;
        }
        let hash = (hash.len() == 41 && hash.starts_with('*')).then(|| hash.to_owned());
        let grant = Grant {
            database: db.to_owned(),
            all_privileges: true,
            privileges: Vec::new(),
        };
        match model.db_users.iter_mut().find(|u| u.name == user) {
            Some(u) => {
                if u.password_hash.is_none() {
                    u.password_hash = hash;
                }
                if !u.grants.iter().any(|g| g.database == db) {
                    u.grants.push(grant);
                }
            }
            None => model.db_users.push(DbUser {
                name: user.to_owned(),
                engine: Engine::Mysql,
                password_hash: hash,
                grants: vec![grant],
            }),
        }
    }
}

fn address(s: &str) -> Option<(String, String)> {
    let (local, domain) = s
        .trim()
        .to_ascii_lowercase()
        .rsplit_once('@')
        .map(|(l, d)| (l.to_owned(), d.to_owned()))?;
    (!local.contains(['@', '/']) && valid_domain(&domain)).then_some((local, domain))
}

fn mail(a: &Archive, model: &mut ImportModel) {
    for row in rows(a, "ispconfig/mail_users.tsv") {
        let Some((local, domain)) = address(field(&row, 0)) else {
            continue;
        };
        if local.is_empty() {
            continue;
        }
        let maildir = format!("homedir/mail/{domain}/{local}");
        model.mailboxes.push(Mailbox {
            quota_mb: field(&row, 2)
                .parse::<u64>()
                .ok()
                .filter(|q| *q > 0)
                .map(|q| q.div_ceil(1024 * 1024)),
            password_hash: Some(field(&row, 1).to_owned()).filter(|h| h.starts_with('$')),
            maildir: a
                .has_dir(&maildir)
                .then(|| ArchivePath::new(&maildir).ok())
                .flatten(),
            local,
            domain,
        });
    }
    for row in rows(a, "ispconfig/forwardings.tsv") {
        let kind = field(&row, 2);
        if kind == "aliasdomain" {
            model.warn(
                "alias_domain_skipped",
                format!(
                    "Mail for `{}` went to `{}`; add that domain as an alias here.",
                    field(&row, 0),
                    field(&row, 1)
                ),
            );
            continue;
        }
        let Some((local, domain)) = address(field(&row, 0)) else {
            continue;
        };
        let local = if local.is_empty() || kind == "catchall" {
            "*".to_owned()
        } else {
            local
        };
        let destinations: Vec<String> = field(&row, 1)
            .split([',', ' ', ';'])
            .map(|d| d.trim().to_ascii_lowercase())
            .filter(|d| d.contains('@'))
            .collect();
        if destinations.is_empty() {
            continue;
        }
        if let Some(f) = model
            .forwarders
            .iter_mut()
            .find(|f| f.local == local && f.domain == domain)
        {
            for d in destinations {
                if !f.destinations.contains(&d) {
                    f.destinations.push(d);
                }
            }
            continue;
        }
        model.forwarders.push(Forwarder {
            local,
            domain,
            destinations,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_roots_are_made_relative() {
        let home = "/var/www/clients/client1";
        let row = |root: &str, web: &str| {
            vec![
                "1".to_owned(),
                "example.com".to_owned(),
                "vhost".to_owned(),
                "0".to_owned(),
                root.to_owned(),
                web.to_owned(),
            ]
        };
        assert_eq!(
            site_root(&row("/var/www/clients/client1/web1", "web"), home).as_deref(),
            Some("web1/web")
        );
        assert_eq!(
            site_root(&row("/var/www/clients/client1/web1/", ""), home).as_deref(),
            Some("web1/web")
        );
        assert_eq!(site_root(&row("/var/www/other", "web"), home), None);
        assert_eq!(
            site_root(&row("/var/www/clients/client1/web1", "../x"), home),
            None
        );
        assert_eq!(
            address("Info@Example.com"),
            Some(("info".to_owned(), "example.com".to_owned()))
        );
        assert_eq!(
            address("@example.com"),
            Some((String::new(), "example.com".to_owned()))
        );
    }
}
