//! InterWorx SiteWorx accounts.
//!
//! The panel builds an export on the InterWorx server over SSH (the migration module's export
//! script) from InterWorx's Apache files, vpopmail's data and the account's home folder:
//!
//! | In the archive | Is |
//! |---|---|
//! | `interworx/user`, `interworx/home`, `interworx/main` | the system user, its home and its main domain |
//! | `interworx/domains.tsv` | domain, document root, aliases (space-separated) |
//! | `interworx/mail.tsv` | box, domain, password hash, vpopmail quota (`<bytes>S`, `NOQUOTA`) |
//! | `interworx/forwarders.tsv` | local part (`*` catch-all), domain, destination, `keep` when the box keeps a copy |
//! | `mysql.sql`, `mysql/<db>.sql` | the MySQL grants and a dump per database |
//! | `cron/<user>` | the crontab |
//! | `homedir/` | the home folder: the main domain's `html` as `homedir/public_html`, the others in `<domain>/html`, the mail in `mail/<domain>/<box>` |
//!
//! Only the layout of InterWorx's data was used to write this, no InterWorx code.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    ImportError,
    archive::Archive,
    cpanel,
    model::{
        Account, ArchivePath, Domain, DomainKind, Files, Forwarder, ImportModel, Mailbox, Source,
        SourceKind, valid_domain,
    },
};

/// Whether an archive is an InterWorx account export.
#[must_use]
pub fn detect(a: &Archive) -> bool {
    a.has("interworx/domains.tsv")
}

/// The mail directories' top level is listed (to know which mailboxes have mail).
#[must_use]
pub fn keep_home(path: &str) -> bool {
    path.strip_prefix("homedir/mail/")
        .is_some_and(|rest| rest.split('/').count() <= 2)
}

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

/// A folder relative to the home folder, when it is inside it.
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

/// vpopmail's quota: `<bytes>S` (maybe followed by `,<count>C`), or `NOQUOTA`.
fn quota_mb(raw: &str) -> Option<u64> {
    let digits: String = raw.chars().take_while(char::is_ascii_digit).collect();
    digits
        .parse::<u64>()
        .ok()
        .filter(|b| *b > 0)
        .map(|b| b.div_ceil(1024 * 1024))
}

/// Reads the model out of an archive.
///
/// # Errors
/// [`ImportError::Invalid`] when the export does not name its user.
pub fn parse(a: &Archive) -> Result<ImportModel, ImportError> {
    let user = a
        .text("interworx/user")
        .map(|u| u.trim().to_owned())
        .filter(|u| !u.is_empty())
        .ok_or_else(|| ImportError::Invalid("the export does not name its user".into()))?;
    let home = a
        .text("interworx/home")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let domains = rows(a, "interworx/domains.tsv");
    let main = a
        .text("interworx/main")
        .map(|m| m.trim().to_ascii_lowercase())
        .filter(|m| valid_domain(m))
        .or_else(|| {
            domains
                .first()
                .map(|d| field(d, 0).to_ascii_lowercase())
                .filter(|d| valid_domain(d))
        });
    let mut model = ImportModel::new(
        Source {
            kind: SourceKind::Interworx,
            version: None,
        },
        Account {
            username: user.clone(),
            email: None,
            plan: None,
            locale: None,
            main_domain: main.clone(),
            created_at: None,
        },
    );
    let main_root = domains
        .iter()
        .find(|d| Some(field(d, 0).to_ascii_lowercase()) == main)
        .and_then(|d| relative(field(d, 1), &home));
    let names: BTreeSet<String> = domains
        .iter()
        .map(|d| field(d, 0).to_ascii_lowercase())
        .filter(|d| valid_domain(d))
        .collect();
    let mut seen = BTreeSet::new();
    let mut aliases = Vec::new();
    // The main domain first.
    let mut ordered: Vec<&Vec<String>> = domains.iter().collect();
    ordered.sort_by_key(|d| Some(field(d, 0).to_ascii_lowercase()) != main);
    for d in ordered {
        let name = field(d, 0).to_ascii_lowercase();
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
        let docroot = if is_main {
            Some("public_html".to_owned())
        } else {
            relative(field(d, 1), &home).map(|rel| match main_root.as_deref() {
                Some(m) if rel == m => "public_html".to_owned(),
                Some(m) => rel
                    .strip_prefix(&format!("{m}/"))
                    .map_or_else(|| rel.clone(), |below| format!("public_html/{below}")),
                None => rel,
            })
        };
        let parent = names
            .iter()
            .any(|p| *p != name && name.ends_with(&format!(".{p}")));
        model.domains.push(Domain {
            kind: if is_main {
                DomainKind::Main
            } else if parent {
                DomainKind::Sub
            } else {
                DomainKind::Addon
            },
            docroot,
            php_version: None,
            name: name.clone(),
        });
        for al in field(d, 2).split_whitespace() {
            let al = al.to_ascii_lowercase();
            if al != format!("www.{name}") && valid_domain(&al) {
                aliases.push(al);
            }
        }
    }
    for al in aliases {
        if seen.insert(al.clone()) {
            model.domains.push(Domain {
                name: al,
                kind: DomainKind::Alias,
                docroot: None,
                php_version: None,
            });
        }
    }

    cpanel::databases(a, &mut model);
    cpanel::cron(a, &mut model, &user);
    model.warn(
        "dns_not_copied",
        "The DNS zones were not copied from InterWorx; the domains get this panel's default records.",
    );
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
    let mut boxes = BTreeSet::new();
    let mut missing = 0usize;
    for row in rows(a, "interworx/mail.tsv") {
        let local = field(&row, 0).to_ascii_lowercase();
        let domain = field(&row, 1).to_ascii_lowercase();
        if local.is_empty() || local.contains(['@', '/']) || !valid_domain(&domain) {
            continue;
        }
        if !boxes.insert((local.clone(), domain.clone())) {
            continue;
        }
        let hash = Some(field(&row, 2).to_owned()).filter(|h| h.starts_with('$'));
        if hash.is_none() {
            missing += 1;
        }
        let maildir = format!("homedir/mail/{domain}/{local}");
        model.mailboxes.push(Mailbox {
            quota_mb: quota_mb(field(&row, 3)),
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
    let mut forwards: BTreeMap<(String, String), (Vec<String>, bool)> = BTreeMap::new();
    for row in rows(a, "interworx/forwarders.tsv") {
        let local = field(&row, 0).to_ascii_lowercase();
        let domain = field(&row, 1).to_ascii_lowercase();
        let to = field(&row, 2).to_ascii_lowercase();
        if local.is_empty()
            || local.contains(['@', '/'])
            || !valid_domain(&domain)
            || !to.contains('@')
            || to.contains(char::is_whitespace)
            || to == format!("{local}@{domain}")
        {
            continue;
        }
        let entry = forwards.entry((local, domain)).or_default();
        if !entry.0.contains(&to) {
            entry.0.push(to);
        }
        entry.1 |= field(&row, 3) == "keep";
    }
    for ((local, domain), (destinations, keep)) in forwards {
        if keep {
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
    fn quotas_and_folders_are_read() {
        assert_eq!(quota_mb("524288000S"), Some(500));
        assert_eq!(quota_mb("104857600S,1000C"), Some(100));
        assert_eq!(quota_mb("NOQUOTA"), None);
        assert_eq!(
            relative("/home/exampl/example.com/html/", "/home/exampl").as_deref(),
            Some("example.com/html")
        );
        assert_eq!(relative("/var/www/x", "/home/exampl"), None);
    }
}
