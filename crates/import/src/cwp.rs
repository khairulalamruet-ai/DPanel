//! CWP (Control Web Panel) accounts.
//!
//! CWP has no account backup another panel can read, so the panel builds an export on the CWP
//! server over SSH (the migration module's export script) from where CWP keeps the account: its
//! own MySQL database `root_cwp` (accounts, packages, domains, subdomains), the mail server's
//! `postfix` database (mailboxes, aliases) and the files. The tables are written with
//! `mysql -N -B` (tab-separated, `\t` `\n` `\\` escaped):
//!
//! | In the archive | Is |
//! |---|---|
//! | `cwp/user.tsv` | username, main domain, email, package name, created (Unix), home folder |
//! | `cwp/domains.tsv` | added domains: domain, document root |
//! | `cwp/subdomains.tsv` | subdomains: name, domain, document root |
//! | `cwp/emails.tsv` | mailboxes: address, password hash, quota (bytes), domain, Maildir |
//! | `cwp/forwarders.tsv` | aliases: address, destinations (comma-separated) |
//! | `mysql.sql`, `mysql/<db>.sql` | the MySQL grants (`SHOW GRANTS`), a dump per database |
//! | `dnszones/<zone>.db` | the DNS zones |
//! | `cron/<user>` | the crontab |
//! | `homedir/` | the home folder; `homedir/mail/<domain>/<mailbox>` the mail (from `/var/vmail`) |
//!
//! Only the layout of CWP's data was used to write this, no CWP code.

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

/// Whether an archive is a CWP account export.
#[must_use]
pub fn detect(a: &Archive) -> bool {
    a.has("cwp/user.tsv")
}

/// The mail directories' top level is listed (to know which mailboxes have mail).
#[must_use]
pub fn keep_home(path: &str) -> bool {
    path.strip_prefix("homedir/mail/")
        .is_some_and(|rest| rest.split('/').count() <= 2)
}

/// One `mysql -B` field: `\t`, `\n`, `\\`, `\0` back to what they stand for; `NULL` is none.
fn unescape(field: &str) -> Option<String> {
    if field == "NULL" {
        return None;
    }
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('0') => out.push('\0'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    let out = out.trim().to_owned();
    (!out.is_empty()).then_some(out)
}

/// The rows of a `.tsv` file of the export.
fn rows(a: &Archive, file: &str) -> Vec<Vec<Option<String>>> {
    a.text(&format!("cwp/{file}"))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.split('\t').map(unescape).collect())
        .collect()
}

fn field(row: &[Option<String>], i: usize) -> Option<String> {
    row.get(i).cloned().flatten()
}

/// Reads the model out of an archive.
///
/// # Errors
/// [`ImportError::Invalid`] when the account's row is missing.
pub fn parse(a: &Archive) -> Result<ImportModel, ImportError> {
    let user_row = rows(a, "user.tsv")
        .into_iter()
        .next()
        .ok_or_else(|| ImportError::Invalid("`cwp/user.tsv` has no account".into()))?;
    let user = field(&user_row, 0)
        .ok_or_else(|| ImportError::Invalid("the account has no user name".into()))?;
    let main = field(&user_row, 1).map(|d| d.to_ascii_lowercase());
    let home = field(&user_row, 5);
    let mut model = ImportModel::new(
        Source {
            kind: SourceKind::Cwp,
            version: None,
        },
        Account {
            username: user.clone(),
            email: field(&user_row, 2).filter(|e| e.contains('@')),
            plan: field(&user_row, 3),
            locale: None,
            main_domain: main.clone(),
            created_at: field(&user_row, 4)
                .and_then(|t| t.parse::<i64>().ok())
                .filter(|t| *t > 0),
        },
    );
    let docroot = |path: Option<String>| {
        path.and_then(|p| cpanel::relative_docroot(&p, home.as_deref(), &user))
    };
    let mut found: BTreeMap<String, Domain> = BTreeMap::new();
    if let Some(m) = main.as_deref().filter(|m| valid_domain(m)) {
        found.insert(
            m.to_owned(),
            Domain {
                name: m.to_owned(),
                kind: DomainKind::Main,
                docroot: Some("public_html".to_owned()),
                php_version: None,
            },
        );
    }
    for row in rows(a, "domains.tsv") {
        let Some(name) = field(&row, 0).map(|d| d.to_ascii_lowercase()) else {
            continue;
        };
        if !valid_domain(&name) {
            model.warn(
                "domain_skipped",
                format!("`{name}` is not a usable domain name."),
            );
            continue;
        }
        found.entry(name.clone()).or_insert(Domain {
            name,
            kind: DomainKind::Addon,
            docroot: docroot(field(&row, 1)),
            php_version: None,
        });
    }
    for row in rows(a, "subdomains.tsv") {
        let (Some(sub), Some(parent)) = (field(&row, 0), field(&row, 1)) else {
            continue;
        };
        let sub = sub.to_ascii_lowercase();
        let parent = parent.to_ascii_lowercase();
        let name = if sub.ends_with(&format!(".{parent}")) {
            sub
        } else {
            format!("{sub}.{parent}")
        };
        if !valid_domain(&name) {
            model.warn(
                "domain_skipped",
                format!("`{name}` is not a usable domain name."),
            );
            continue;
        }
        found.entry(name.clone()).or_insert(Domain {
            name,
            kind: DomainKind::Sub,
            docroot: docroot(field(&row, 2)),
            php_version: None,
        });
    }
    let (mains, rest): (Vec<_>, Vec<_>) = found
        .into_values()
        .partition(|d| d.kind == DomainKind::Main);
    model.domains.extend(mains);
    model.domains.extend(rest);

    cpanel::databases(a, &mut model);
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
        model.warn("files_missing", "The export has no home folder.");
    }
    Ok(model)
}

fn mail(a: &Archive, model: &mut ImportModel) {
    for row in rows(a, "emails.tsv") {
        let Some(address) = field(&row, 0).map(|s| s.to_ascii_lowercase()) else {
            continue;
        };
        let Some((local, domain)) = address.split_once('@') else {
            continue;
        };
        if local.is_empty() || local.contains('/') || !valid_domain(domain) {
            continue;
        }
        let maildir = format!("homedir/mail/{domain}/{local}");
        model.mailboxes.push(Mailbox {
            local: local.to_owned(),
            domain: domain.to_owned(),
            quota_mb: field(&row, 2)
                .and_then(|q| q.parse::<u64>().ok())
                .filter(|q| *q > 0)
                .map(|b| b.div_ceil(1024 * 1024)),
            password_hash: field(&row, 1),
            maildir: a
                .has_dir(&maildir)
                .then(|| ArchivePath::new(&maildir).ok())
                .flatten(),
        });
    }
    let boxes: std::collections::BTreeSet<String> = model
        .mailboxes
        .iter()
        .map(|b| format!("{}@{}", b.local, b.domain))
        .collect();
    for row in rows(a, "forwarders.tsv") {
        let Some(address) = field(&row, 0).map(|s| s.to_ascii_lowercase()) else {
            continue;
        };
        let Some((local, domain)) = address.split_once('@') else {
            continue;
        };
        if !valid_domain(domain) {
            continue;
        }
        let destinations: Vec<String> = field(&row, 1)
            .unwrap_or_default()
            .split(',')
            .map(|d| d.trim().to_ascii_lowercase())
            .filter(|d| d.contains('@') && *d != address)
            .collect();
        // A mailbox's own alias row (address to itself) is not a forwarder.
        if destinations.is_empty() {
            if !boxes.contains(&address) {
                model.warn(
                    "forwarder_skipped",
                    format!("The alias `{address}` has no address to go to."),
                );
            }
            continue;
        }
        model.forwarders.push(Forwarder {
            local: if local.is_empty() {
                "*".to_owned()
            } else {
                local.to_owned()
            },
            domain: domain.to_owned(),
            destinations,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_batch_fields_are_unescaped() {
        assert_eq!(unescape("a\\tb\\\\c").as_deref(), Some("a\tb\\c"));
        assert_eq!(unescape("NULL"), None);
        assert_eq!(unescape("  "), None);
    }
}
