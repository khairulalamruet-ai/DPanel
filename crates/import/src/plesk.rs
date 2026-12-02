//! Plesk subscriptions.
//!
//! The panel builds an export on the Plesk server over SSH (the migration module's export
//! script) from Plesk's `psa` database and its folders. One subscription (one system user) is
//! one account here:
//!
//! | In the archive | Is |
//! |---|---|
//! | `plesk/user`, `plesk/home` | the system user and its vhost folder |
//! | `plesk/account.tsv` | user, main domain, customer email, service plan, created (Unix) |
//! | `plesk/domains.tsv` | id, name, parent id (subdomains), document root, hosting type; the first row the main domain |
//! | `plesk/aliases.tsv` | domain alias, the domain it shows |
//! | `plesk/mail.tsv` | local part, domain, quota (bytes, `-1` unlimited), keeps mail (`true`), password hash |
//! | `plesk/forwarders.tsv` | local part, domain, destination |
//! | `plesk/db_users.tsv` | database user, database, kind (`mysql`, `postgresql`) |
//! | `mysql.sql`, `mysql/<db>.sql`, `psql/<db>.sql` | the MySQL grants and a dump per database |
//! | `dnszones/<zone>.db` | the DNS zones |
//! | `cron/<user>` | the crontab |
//! | `homedir/` | the vhost folder: the main domain's document root as `homedir/public_html`, the mail in `mail/<domain>/<box>` |
//!
//! Only the layout of Plesk's data was used to write this, no Plesk code.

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

/// Whether an archive is a Plesk subscription export.
#[must_use]
pub fn detect(a: &Archive) -> bool {
    a.has("plesk/account.tsv")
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

/// A document root relative to the vhost folder; the main domain's own root is `public_html`
/// (where the export puts it), and so are the folders below it.
fn docroot(root: &str, home: &str, main_root: Option<&str>) -> Option<String> {
    let rel = root
        .trim_end_matches('/')
        .strip_prefix(home.trim_end_matches('/'))?
        .strip_prefix('/')?;
    if rel.is_empty()
        || rel
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return None;
    }
    match main_root {
        Some(m) if rel == m => Some("public_html".to_owned()),
        Some(m) => Some(
            rel.strip_prefix(&format!("{m}/"))
                .map_or_else(|| rel.to_owned(), |below| format!("public_html/{below}")),
        ),
        None => Some(rel.to_owned()),
    }
}

/// Reads the model out of an archive.
///
/// # Errors
/// [`ImportError::Invalid`] when the export does not name its user.
pub fn parse(a: &Archive) -> Result<ImportModel, ImportError> {
    let user = a
        .text("plesk/user")
        .map(|u| u.trim().to_owned())
        .filter(|u| !u.is_empty())
        .ok_or_else(|| ImportError::Invalid("the export does not name its user".into()))?;
    let home = a.text("plesk/home").unwrap_or_default().trim().to_owned();
    let account = rows(a, "plesk/account.tsv")
        .into_iter()
        .next()
        .unwrap_or_default();
    let domains = rows(a, "plesk/domains.tsv");
    let main = domains
        .first()
        .map(|d| field(d, 1).to_ascii_lowercase())
        .filter(|d| valid_domain(d))
        .or_else(|| Some(field(&account, 1).to_ascii_lowercase()).filter(|d| valid_domain(d)));
    let email = field(&account, 2);
    let plan = field(&account, 3);
    let mut model = ImportModel::new(
        Source {
            kind: SourceKind::Plesk,
            version: None,
        },
        Account {
            username: user.clone(),
            email: email.contains('@').then(|| email.to_owned()),
            plan: (!plan.is_empty()).then(|| plan.to_owned()),
            locale: None,
            main_domain: main.clone(),
            created_at: field(&account, 4).parse::<i64>().ok().filter(|t| *t > 0),
        },
    );

    // Domains: the main one, the others of the subscription (a subdomain has a parent), then
    // the aliases.
    let main_root = domains
        .first()
        .and_then(|d| docroot(field(d, 3), &home, None).filter(|_| field(d, 4) == "vrt_hst"));
    let mut seen = BTreeSet::new();
    for d in &domains {
        let name = field(d, 1).to_ascii_lowercase();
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
        let hosted = field(d, 4) == "vrt_hst";
        if !hosted && matches!(field(d, 4), "std_fwd" | "frm_fwd") {
            model.warn(
                "domain_forwarding",
                format!("`{name}` forwarded to another address; set that up again here."),
            );
        }
        let parent = field(d, 2);
        model.domains.push(Domain {
            kind: if is_main {
                DomainKind::Main
            } else if !parent.is_empty() && parent != "0" {
                DomainKind::Sub
            } else {
                DomainKind::Addon
            },
            docroot: if is_main {
                Some("public_html".to_owned())
            } else if hosted {
                docroot(field(d, 3), &home, main_root.as_deref())
            } else {
                None
            },
            php_version: None,
            name,
        });
    }
    for al in rows(a, "plesk/aliases.tsv") {
        let name = field(&al, 0).to_ascii_lowercase();
        if valid_domain(&name) && seen.insert(name.clone()) {
            model.domains.push(Domain {
                name,
                kind: DomainKind::Alias,
                docroot: None,
                php_version: None,
            });
        }
    }

    cpanel::databases(a, &mut model);
    db_users(a, &mut model);
    cpanel::dns(a, &mut model);
    cpanel::cron(a, &mut model, &user);
    mail(a, &mut model);
    if a.home_entries > 0 {
        model.files = Some(Files {
            root: ArchivePath::new(crate::HOME)?,
            entries: a.home_entries,
            bytes: a.home_bytes,
        });
    } else {
        model.warn("files_missing", "The export has no vhost folder.");
    }
    Ok(model)
}

/// The database users Plesk lists, with a grant on their database when the MySQL grants did not
/// name it (PostgreSQL users have no grants in the export).
fn db_users(a: &Archive, model: &mut ImportModel) {
    for row in rows(a, "plesk/db_users.tsv") {
        let (user, db) = (field(&row, 0), field(&row, 1));
        if !valid_identifier(user) || !valid_identifier(db) {
            continue;
        }
        let engine = if field(&row, 2) == "postgresql" {
            Engine::Postgres
        } else {
            Engine::Mysql
        };
        let grant = Grant {
            database: db.to_owned(),
            all_privileges: true,
            privileges: Vec::new(),
        };
        match model
            .db_users
            .iter_mut()
            .find(|u| u.name == user && u.engine == engine)
        {
            Some(u) => {
                if !u.grants.iter().any(|g| g.database == db) {
                    u.grants.push(grant);
                }
            }
            None => model.db_users.push(DbUser {
                name: user.to_owned(),
                engine,
                password_hash: None,
                grants: vec![grant],
            }),
        }
    }
}

fn mail(a: &Archive, model: &mut ImportModel) {
    let mut kept = BTreeSet::new();
    let mut missing = 0usize;
    for row in rows(a, "plesk/mail.tsv") {
        let local = field(&row, 0).to_ascii_lowercase();
        let domain = field(&row, 1).to_ascii_lowercase();
        if local.is_empty() || local.contains(['@', '/']) || !valid_domain(&domain) {
            continue;
        }
        if field(&row, 3) != "true" {
            continue;
        }
        let hash = Some(field(&row, 4).to_owned()).filter(|h| h.starts_with('$'));
        if hash.is_none() {
            missing += 1;
        }
        let maildir = format!("homedir/mail/{domain}/{local}");
        kept.insert((local.clone(), domain.clone()));
        model.mailboxes.push(Mailbox {
            quota_mb: field(&row, 2)
                .parse::<i64>()
                .ok()
                .filter(|q| *q > 0)
                .and_then(|q| u64::try_from(q).ok())
                .map(|q| q.div_ceil(1024 * 1024)),
            password_hash: hash,
            maildir: a
                .has_dir(&maildir)
                .then(|| ArchivePath::new(&maildir).ok())
                .flatten(),
            local,
            domain,
        });
    }
    if missing > 0 {
        model.warn(
            "mail_password_missing",
            format!("{missing} mailbox password(s) could not be read; set them again here."),
        );
    }
    let mut forwards: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for row in rows(a, "plesk/forwarders.tsv") {
        let local = field(&row, 0).to_ascii_lowercase();
        let domain = field(&row, 1).to_ascii_lowercase();
        if local.is_empty() || local.contains(['@', '/']) || !valid_domain(&domain) {
            continue;
        }
        let to: Vec<String> = field(&row, 2)
            .split([',', ' '])
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| t.contains('@') && *t != format!("{local}@{domain}"))
            .collect();
        let entry = forwards.entry((local, domain)).or_default();
        for t in to {
            if !entry.contains(&t) {
                entry.push(t);
            }
        }
    }
    for ((local, domain), destinations) in forwards {
        if destinations.is_empty() {
            continue;
        }
        if kept.contains(&(local.clone(), domain.clone())) {
            model.warn(
                "forward_copy",
                format!(
                    "`{local}@{domain}` forwarded and kept a copy; here its forwarder sends the mail on only."
                ),
            );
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
    fn document_roots_are_made_relative() {
        let home = "/var/www/vhosts/example.com";
        assert_eq!(
            docroot("/var/www/vhosts/example.com/httpdocs", home, None).as_deref(),
            Some("httpdocs")
        );
        assert_eq!(
            docroot(
                "/var/www/vhosts/example.com/shop.example.org/",
                home,
                Some("httpdocs")
            )
            .as_deref(),
            Some("shop.example.org")
        );
        assert_eq!(
            docroot(
                "/var/www/vhosts/example.com/httpdocs/blog",
                home,
                Some("httpdocs")
            )
            .as_deref(),
            Some("public_html/blog")
        );
        assert_eq!(docroot("/srv/other", home, None), None);
        assert_eq!(
            docroot("/var/www/vhosts/example.com/../x", home, None),
            None
        );
    }
}
