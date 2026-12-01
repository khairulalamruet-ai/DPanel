//! Webuzo accounts.
//!
//! Webuzo has no single-file account backup another panel can read, so the panel builds one
//! itself on the Webuzo server over SSH (see the migration module's export script) from what
//! Webuzo keeps about the account. The archive it makes:
//!
//! | In the archive | Is |
//! |---|---|
//! | `webuzo/info` | Webuzo's own JSON about the account (`user`, `domain`, `email`, `plan`, `homedir`, `created`, `domains`) |
//! | `webuzo/domains.json` | the account's rows of Webuzo's domain list: `domain`, `type`, `path`, `php_version` |
//! | `webuzo/emails.json` | the account's mailboxes: `emailuser`, `domain`, `password`, `quota_limit` |
//! | `webuzo/pgsql` | Webuzo's JSON about the account's PostgreSQL databases, users and grants |
//! | `mysql.sql`, `mysql/<db>.sql` | the MySQL grants (`SHOW GRANTS`), and a dump per database |
//! | `psql/<db>.sql` | a PostgreSQL dump per database |
//! | `dnszones/<zone>.db` | the DNS zones |
//! | `cron/<user>` | the crontab |
//! | `homedir/` | the home directory, with the mail in `homedir/mail/<domain>/<mailbox>` |
//!
//! Only the layout of the data on a Webuzo server was looked at to write this; no Webuzo code.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::{
    ImportError,
    archive::Archive,
    cpanel,
    model::{
        Account, ArchivePath, DbUser, Domain, DomainKind, Engine, Files, Grant, ImportModel,
        Mailbox, Source, SourceKind, valid_domain, valid_identifier,
    },
};

/// Whether an archive is a Webuzo account export.
#[must_use]
pub fn detect(a: &Archive) -> bool {
    a.has("webuzo/info")
}

/// The mail directories' top level is listed (to know which mailboxes have mail).
#[must_use]
pub fn keep_home(path: &str) -> bool {
    path.strip_prefix("homedir/mail/")
        .is_some_and(|rest| rest.split('/').count() <= 2)
}

#[derive(Debug, Default, Deserialize)]
struct Info {
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    plan: Option<String>,
    #[serde(default)]
    homedir: Option<String>,
    #[serde(default)]
    created: Option<Value>,
    #[serde(default)]
    domains: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct DomainRow {
    domain: String,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    php_version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EmailRow {
    emailuser: String,
    domain: String,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    quota_limit: Option<Value>,
}

/// A number that Webuzo writes as a number or as a string.
fn number(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// `php82` or `8.2` becomes `8.2`; Webuzo's "use the default" values give nothing.
fn php_version(s: &str) -> Option<String> {
    let digits: String = s.chars().filter(char::is_ascii_digit).collect();
    match digits.len() {
        2 => Some(format!("{}.{}", &digits[..1], &digits[1..])),
        _ => None,
    }
}

fn kind_of(s: &str) -> Option<DomainKind> {
    match s.to_ascii_lowercase().as_str() {
        "primary" | "main" => Some(DomainKind::Main),
        "addon" => Some(DomainKind::Addon),
        "subdomain" | "sub" => Some(DomainKind::Sub),
        "parked" | "alias" => Some(DomainKind::Alias),
        _ => None,
    }
}

fn json<T: for<'de> Deserialize<'de>>(a: &Archive, path: &str) -> Result<Option<T>, ImportError> {
    let Some(text) = a.text(path) else {
        return Ok(None);
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| ImportError::Invalid(format!("`{path}` cannot be read: {e}")))
}

/// Reads the model out of an archive.
///
/// # Errors
/// [`ImportError::Invalid`] when `webuzo/info` is missing or not Webuzo's account JSON.
pub fn parse(a: &Archive) -> Result<ImportModel, ImportError> {
    let info: Info = json(a, "webuzo/info")?
        .ok_or_else(|| ImportError::Invalid("`webuzo/info` is missing".into()))?;
    let user = non_empty(info.user.clone())
        .ok_or_else(|| ImportError::Invalid("the account has no user name".into()))?;
    let main = non_empty(info.domain.clone()).map(|d| d.to_ascii_lowercase());
    let home = non_empty(info.homedir.clone());
    let mut model = ImportModel::new(
        Source {
            kind: SourceKind::Webuzo,
            version: a.text("webuzo/version").and_then(|v| non_empty(Some(v))),
        },
        Account {
            username: user.clone(),
            email: non_empty(info.email.clone()).filter(|e| e.contains('@')),
            plan: non_empty(info.plan.clone()),
            locale: None,
            main_domain: main.clone(),
            created_at: number(info.created.as_ref()).filter(|t| *t > 0),
        },
    );
    domains(
        a,
        &info,
        main.as_deref(),
        home.as_deref(),
        &user,
        &mut model,
    )?;
    cpanel::databases(a, &mut model);
    postgres_users(a, &mut model)?;
    cpanel::dns(a, &mut model);
    cpanel::cron(a, &mut model, &user);
    mail(a, &mut model)?;
    if a.home_entries > 0 {
        model.files = Some(Files {
            root: ArchivePath::new(crate::HOME)?,
            entries: a.home_entries,
            bytes: a.home_bytes,
        });
    } else {
        model.warn("files_missing", "The export has no home directory.");
    }
    Ok(model)
}

fn domains(
    a: &Archive,
    info: &Info,
    main: Option<&str>,
    home: Option<&str>,
    user: &str,
    model: &mut ImportModel,
) -> Result<(), ImportError> {
    let rows: Vec<DomainRow> = json(a, "webuzo/domains.json")?.unwrap_or_default();
    let mut found: BTreeMap<String, Domain> = BTreeMap::new();
    for row in rows {
        let name = row.domain.trim().trim_end_matches('.').to_ascii_lowercase();
        if !valid_domain(&name) {
            model.warn(
                "domain_skipped",
                format!("`{name}` is not a usable domain name."),
            );
            continue;
        }
        let kind = if Some(name.as_str()) == main {
            DomainKind::Main
        } else {
            match row.kind.as_deref().and_then(kind_of) {
                // Only the account's own main domain is the main one here.
                Some(DomainKind::Main) | None => DomainKind::Addon,
                Some(k) => k,
            }
        };
        found.insert(
            name.clone(),
            Domain {
                name,
                kind,
                docroot: row
                    .path
                    .as_deref()
                    .and_then(|p| cpanel::relative_docroot(p, home, user)),
                php_version: row.php_version.as_deref().and_then(php_version),
            },
        );
    }
    // The account's own list fills in what the domain list did not have.
    if let Some(Value::Object(list)) = &info.domains {
        for (name, v) in list {
            let name = name.trim().trim_end_matches('.').to_ascii_lowercase();
            if !valid_domain(&name) || found.contains_key(&name) {
                continue;
            }
            let path = v.get("path").and_then(Value::as_str);
            found.insert(
                name.clone(),
                Domain {
                    kind: if Some(name.as_str()) == main {
                        DomainKind::Main
                    } else {
                        DomainKind::Addon
                    },
                    name,
                    docroot: path.and_then(|p| cpanel::relative_docroot(p, home, user)),
                    php_version: None,
                },
            );
        }
    }
    if let Some(m) = main
        && valid_domain(m)
        && !found.contains_key(m)
    {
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
    // The main domain first, the rest by name.
    let (mains, rest): (Vec<_>, Vec<_>) = found
        .into_values()
        .partition(|d| d.kind == DomainKind::Main);
    model.domains.extend(mains);
    model.domains.extend(rest);
    Ok(())
}

fn postgres_users(a: &Archive, model: &mut ImportModel) -> Result<(), ImportError> {
    let Some(Value::Object(pg)) = json::<Value>(a, "webuzo/pgsql")? else {
        return Ok(());
    };
    let mut users: BTreeMap<String, DbUser> = BTreeMap::new();
    if let Some(Value::Object(list)) = pg.get("dbusers") {
        for name in list.keys().filter(|n| valid_identifier(n)) {
            users.insert(
                name.clone(),
                DbUser {
                    name: name.clone(),
                    engine: Engine::Postgres,
                    password_hash: None,
                    grants: Vec::new(),
                },
            );
        }
    }
    if let Some(Value::Object(grants)) = pg.get("grant") {
        for (db, who) in grants {
            let Value::Object(who) = who else { continue };
            if !valid_identifier(db) {
                continue;
            }
            for name in who.keys() {
                if let Some(u) = users.get_mut(name) {
                    u.grants.push(Grant {
                        database: db.clone(),
                        all_privileges: true,
                        privileges: Vec::new(),
                    });
                }
            }
        }
    }
    if !users.is_empty() {
        model.warn(
            "postgres_passwords_reset",
            "PostgreSQL users get new passwords: Webuzo does not keep theirs in a form that can be carried over.",
        );
    }
    model.db_users.extend(users.into_values());
    Ok(())
}

fn mail(a: &Archive, model: &mut ImportModel) -> Result<(), ImportError> {
    let rows: Vec<EmailRow> = json(a, "webuzo/emails.json")?.unwrap_or_default();
    for row in rows {
        let local = row.emailuser.trim().to_ascii_lowercase();
        let domain = row.domain.trim().to_ascii_lowercase();
        if local.is_empty() || local.contains(['@', '/']) || !valid_domain(&domain) {
            continue;
        }
        let maildir = format!("homedir/mail/{domain}/{local}");
        // Webuzo's mail server reads these as `SHA` (SHA-1) unless they say otherwise: base64, or
        // 40 hex digits, which become base64 here (the form the mail server here reads).
        let password_hash = non_empty(row.password).and_then(|h| {
            if h.starts_with('{') || h.starts_with('$') {
                Some(h)
            } else if h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
                hex_to_base64(&h).map(|b| format!("{{SHA}}{b}"))
            } else {
                Some(format!("{{SHA}}{h}"))
            }
        });
        model.mailboxes.push(Mailbox {
            quota_mb: number(row.quota_limit.as_ref())
                .and_then(|b| u64::try_from(b).ok())
                .filter(|b| *b > 0)
                .map(|b| b.div_ceil(1024 * 1024)),
            password_hash,
            maildir: a
                .has_dir(&maildir)
                .then(|| ArchivePath::new(&maildir).ok())
                .flatten(),
            local,
            domain,
        });
    }
    Ok(())
}

/// Hex digits as base64.
fn hex_to_base64(hex: &str) -> Option<String> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect::<Option<_>>()?;
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(TABLE[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_sha1_becomes_base64() {
        // SHA-1 of "password".
        assert_eq!(
            hex_to_base64("5baa61e4c9b93f3f0682250b6cf8331b7ee68fd8").as_deref(),
            Some("W6ph5Mm5Pz8GgiULbPgzG37mj9g=")
        );
        assert_eq!(hex_to_base64("zz"), None);
    }

    #[test]
    fn php_versions_are_read() {
        assert_eq!(php_version("php82").as_deref(), Some("8.2"));
        assert_eq!(php_version("8.1").as_deref(), Some("8.1"));
        assert_eq!(php_version(""), None);
        assert_eq!(php_version("inherit"), None);
    }

    #[test]
    fn domain_kinds_are_mapped() {
        assert_eq!(kind_of("primary"), Some(DomainKind::Main));
        assert_eq!(kind_of("parked"), Some(DomainKind::Alias));
        assert_eq!(kind_of("subdomain"), Some(DomainKind::Sub));
        assert_eq!(kind_of("what"), None);
    }
}
