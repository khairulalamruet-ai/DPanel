//! The web server's stored certificates.
//!
//! Caddy keeps what it obtained under `<data>/certificates/<issuer>/<host>/` (the certificate,
//! its key and a note), readable by Caddy's user only. To make it get a new certificate for a
//! name at once (an administrator renews it, or the key type changed), the agent first makes
//! Caddy stop serving the name from memory, then asks here to remove those folders, then lets
//! Caddy manage the name again. The data directory is fixed here; the request names only the
//! host, which must be a plain host name, so nothing outside `<data>/certificates/*/` can be
//! reached. The account and the issuers' own files are never touched.
//!
//! The folders are Caddy's own (mode 0700) and the helper has no power over other users'
//! files, so the removal runs in a worker started **as the owner of the data directory**
//! (`setpriv`, no groups, no new privileges), like the file manager's workers.
//!
//! The same worker **reads** one name's certificate and key (T05.24): the web server gets and
//! renews the certificate of a service's name (the mail server's), and the agent hands it to
//! that service. Only `<data>/certificates/*/<host>/<host>.{crt,key}` can be read, each file at
//! most 64 KiB; the newest issuer's copy wins.
//!
//! To **revoke** a certificate (T05.26) the agent needs the certificate and the web server's
//! ACME account key for its issuer: [`read_acme`] gives the newest copy's certificate (not its
//! key) with `<data>/acme/<issuer>/users/*/*.key` (at most [`MAX_ACCOUNT_KEYS`]). Nothing is
//! written.

use std::{
    os::unix::fs::MetadataExt as _,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use crate::{protocol::ErrorCode, tenant::Failure};

/// Caddy's data directory as the distribution packages run it (`caddy` user, home
/// `/var/lib/caddy`, `XDG_DATA_HOME` unset).
pub const CADDY_DATA: &str = "/var/lib/caddy/.local/share/caddy";

/// Whether `host` is a name that can be a folder of its own: 1 to 253 characters, labels of
/// lower-case letters, digits and `-`, not starting or ending with `-`.
#[must_use]
pub fn valid_host(host: &str) -> bool {
    (1..=253).contains(&host.len())
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

/// Longest a removal may take.
const TIME_LIMIT: Duration = Duration::from_secs(30);
/// Largest certificate or key file read.
const MAX_FILE: u64 = 64 * 1024;
/// Most the worker may write back (a certificate and its key, as JSON).
const MAX_ANSWER: u64 = (MAX_ACCOUNT_KEYS as u64 + 3) * MAX_FILE;

/// What [`read`] finds: one name's certificate chain and private key, in PEM.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoredCertificate {
    /// The chain.
    pub certificate_pem: String,
    /// The key.
    pub private_key_pem: String,
}

/// Runs this program as `mode <data> <host>` as the owner of `data` (never root), and gives
/// back what it wrote (at most [`MAX_ANSWER`] bytes) when it succeeded.
fn run_worker(data: &Path, mode: &str, host: &str, uid: u32, gid: u32) -> Result<Vec<u8>, Failure> {
    use std::io::Read as _;
    let program = std::env::current_exe()
        .map_err(|_| (ErrorCode::Failed, "cannot find the helper itself"))?;
    let setpriv = ["/usr/bin/setpriv", "/bin/setpriv"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .ok_or((ErrorCode::Failed, "setpriv (util-linux) is missing"))?;
    let mut child = Command::new(setpriv)
        .arg(format!("--reuid={uid}"))
        .arg(format!("--regid={gid}"))
        .arg("--clear-groups")
        .arg("--no-new-privs")
        .arg("--")
        .arg(program)
        .arg(mode)
        .arg(data)
        .arg(host)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| (ErrorCode::Failed, "cannot start the certificate worker"))?;
    let reader = child.stdout.take().map(|out| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = out.take(MAX_ANSWER).read_to_end(&mut bytes);
            bytes
        })
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                return Ok(reader.and_then(|r| r.join().ok()).unwrap_or_default());
            }
            Ok(Some(_)) | Err(_) => {
                return Err((ErrorCode::Failed, "the certificate worker failed"));
            }
            Ok(None) if started.elapsed() > TIME_LIMIT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err((ErrorCode::Failed, "the certificate worker took too long"));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// The owner of the data directory, when it is a folder that is not root's; `None` when there
/// is none.
fn owner_of(data: &Path) -> Result<Option<(u32, u32)>, Failure> {
    let Ok(meta) = std::fs::symlink_metadata(data) else {
        return Ok(None);
    };
    if !meta.is_dir() {
        return Err((ErrorCode::Failed, "the data directory is not a folder"));
    }
    Ok(Some((meta.uid(), meta.gid())))
}

/// The certificate and key the web server keeps for `host`, read as the owner of `data`;
/// `None` when it has none (or there is no data directory).
///
/// # Errors
/// [`Failure`]: a name that is not a host name, or files that cannot be read.
pub fn read(data: &Path, host: &str) -> Result<Option<StoredCertificate>, Failure> {
    if !valid_host(host) {
        return Err((ErrorCode::InvalidArguments, "not a host name"));
    }
    let Some((uid, gid)) = owner_of(data)? else {
        return Ok(None);
    };
    if uid == rustix::process::geteuid().as_raw() {
        return read_copy(data, host);
    }
    if uid == 0 {
        return Err((ErrorCode::Failed, "the data directory belongs to root"));
    }
    let out = run_worker(data, "readcert", host, uid, gid)?;
    serde_json::from_slice(&out).map_err(|_| (ErrorCode::Failed, "unreadable certificate"))
}

/// One file of at most [`MAX_FILE`] bytes, not a link.
fn read_small(path: &Path) -> Result<Option<String>, Failure> {
    use std::io::Read as _;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(None);
    };
    if !meta.is_file() || meta.len() > MAX_FILE {
        return Err((ErrorCode::Failed, "the certificate is not a small file"));
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_FILE).read_to_string(&mut text))
        .map_err(|_| (ErrorCode::Failed, "cannot read the certificate"))?;
    Ok(Some(text))
}

/// The worker's part of [`read`]: the newest issuer's copy of `host`, as whoever runs it.
///
/// # Errors
/// As [`read`].
pub fn read_copy(data: &Path, host: &str) -> Result<Option<StoredCertificate>, Failure> {
    if !valid_host(host) {
        return Err((ErrorCode::InvalidArguments, "not a host name"));
    }
    let Ok(issuers) = std::fs::read_dir(data.join("certificates")) else {
        return Ok(None);
    };
    let mut newest: Option<(std::time::SystemTime, StoredCertificate)> = None;
    for issuer in issuers.flatten() {
        if !issuer.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let folder = issuer.path().join(host);
        if !std::fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let crt = folder.join(format!("{host}.crt"));
        let (Some(certificate_pem), Some(private_key_pem)) = (
            read_small(&crt)?,
            read_small(&folder.join(format!("{host}.key")))?,
        ) else {
            continue;
        };
        let at = std::fs::metadata(&crt)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(t, _)| at > *t) {
            newest = Some((
                at,
                StoredCertificate {
                    certificate_pem,
                    private_key_pem,
                },
            ));
        }
    }
    Ok(newest.map(|(_, c)| c))
}

/// Most ACME account keys handed over for one issuer.
pub const MAX_ACCOUNT_KEYS: usize = 8;

/// What revoking a certificate needs (see [`read_acme`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AcmeMaterial {
    /// The issuer's folder name (`acme-v02.api.letsencrypt.org-directory`).
    pub issuer: String,
    /// The certificate chain, leaf first.
    pub certificate_pem: String,
    /// The web server's account keys for that issuer, in PEM.
    pub account_keys_pem: Vec<String>,
}

/// The certificate the web server keeps for `host`, with its issuer and the web server's account
/// keys there, read as the owner of `data`; `None` when it has no certificate for the name.
///
/// # Errors
/// [`Failure`]: a name that is not a host name, or files that cannot be read.
pub fn read_acme(data: &Path, host: &str) -> Result<Option<AcmeMaterial>, Failure> {
    if !valid_host(host) {
        return Err((ErrorCode::InvalidArguments, "not a host name"));
    }
    let Some((uid, gid)) = owner_of(data)? else {
        return Ok(None);
    };
    if uid == rustix::process::geteuid().as_raw() {
        return read_acme_copy(data, host);
    }
    if uid == 0 {
        return Err((ErrorCode::Failed, "the data directory belongs to root"));
    }
    let out = run_worker(data, "readacme", host, uid, gid)?;
    serde_json::from_slice(&out).map_err(|_| (ErrorCode::Failed, "unreadable certificate"))
}

/// The worker's part of [`read_acme`], as whoever runs it.
///
/// # Errors
/// As [`read_acme`].
pub fn read_acme_copy(data: &Path, host: &str) -> Result<Option<AcmeMaterial>, Failure> {
    if !valid_host(host) {
        return Err((ErrorCode::InvalidArguments, "not a host name"));
    }
    let Ok(issuers) = std::fs::read_dir(data.join("certificates")) else {
        return Ok(None);
    };
    let mut newest: Option<(std::time::SystemTime, String, String)> = None;
    for issuer in issuers.flatten() {
        if !issuer.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Some(name) = issuer.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let crt = issuer.path().join(host).join(format!("{host}.crt"));
        let Some(certificate_pem) = read_small(&crt)? else {
            continue;
        };
        let at = std::fs::metadata(&crt)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(t, _, _)| at > *t) {
            newest = Some((at, name, certificate_pem));
        }
    }
    let Some((_, issuer, certificate_pem)) = newest else {
        return Ok(None);
    };
    let mut account_keys_pem = Vec::new();
    if let Ok(users) = std::fs::read_dir(data.join("acme").join(&issuer).join("users")) {
        let mut users: Vec<_> = users
            .flatten()
            .filter(|u| u.file_type().is_ok_and(|t| t.is_dir()))
            .map(|u| u.path())
            .collect();
        users.sort();
        for user in users {
            let Ok(files) = std::fs::read_dir(&user) else {
                continue;
            };
            let mut keys: Vec<_> = files
                .flatten()
                .filter(|f| f.file_type().is_ok_and(|t| t.is_file()))
                .map(|f| f.path())
                .filter(|p| p.extension().is_some_and(|e| e == "key"))
                .collect();
            keys.sort();
            for key in keys {
                if account_keys_pem.len() >= MAX_ACCOUNT_KEYS {
                    break;
                }
                if let Some(pem) = read_small(&key)? {
                    account_keys_pem.push(pem);
                }
            }
        }
    }
    Ok(Some(AcmeMaterial {
        issuer,
        certificate_pem,
        account_keys_pem,
    }))
}

/// Removes `<data>/certificates/*/<host>/` (each issuer's copy) as the owner of `data`. A name
/// that has none, or a server without the data directory, is fine.
///
/// # Errors
/// [`Failure`]: a name that is not a host name, or a folder that cannot be removed.
pub fn drop(data: &Path, host: &str) -> Result<(), Failure> {
    if !valid_host(host) {
        return Err((ErrorCode::InvalidArguments, "not a host name"));
    }
    let Some((uid, gid)) = owner_of(data)? else {
        return Ok(());
    };
    if uid == rustix::process::geteuid().as_raw() {
        return remove_copies(data, host);
    }
    if uid == 0 {
        return Err((ErrorCode::Failed, "the data directory belongs to root"));
    }
    run_worker(data, "dropcert", host, uid, gid).map(|_| ())
}

/// The worker's part of [`drop`]: removes the folders, as whoever runs it.
///
/// # Errors
/// As [`drop`].
pub fn remove_copies(data: &Path, host: &str) -> Result<(), Failure> {
    if !valid_host(host) {
        return Err((ErrorCode::InvalidArguments, "not a host name"));
    }
    let Ok(issuers) = std::fs::read_dir(data.join("certificates")) else {
        return Ok(());
    };
    for issuer in issuers.flatten() {
        // Only real folders: a link in the data directory is followed nowhere.
        if !issuer.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let folder = issuer.path().join(host);
        match std::fs::symlink_metadata(&folder) {
            Ok(meta) if meta.is_dir() => {
                std::fs::remove_dir_all(&folder)
                    .map_err(|_| (ErrorCode::Failed, "cannot remove the certificate"))?;
            }
            Ok(_) => return Err((ErrorCode::Failed, "the certificate is not a folder")),
            Err(_) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_host_names_pass() {
        for good in ["example.com", "a.b-c.example.org", "xn--bcher-kva.example"] {
            assert!(valid_host(good), "{good}");
        }
        for bad in [
            "",
            "..",
            "../etc",
            "a/b",
            "*.example.com",
            "Example.com",
            "-a.com",
            "a-.com",
            "a..com",
            ".",
        ] {
            assert!(!valid_host(bad), "{bad}");
        }
    }

    #[test]
    fn every_issuers_copy_of_the_name_goes_and_nothing_else() {
        let data = std::env::temp_dir().join(format!("bp-webcerts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        for issuer in [
            "acme-v02.api.letsencrypt.org-directory",
            "acme.zerossl.com-v2-dv90",
        ] {
            for host in ["example.com", "other.com"] {
                let dir = data.join("certificates").join(issuer).join(host);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join(format!("{host}.crt")), "x").unwrap();
            }
        }
        std::fs::create_dir_all(data.join("acme/example.com")).unwrap();
        drop(&data, "example.com").unwrap();
        for issuer in [
            "acme-v02.api.letsencrypt.org-directory",
            "acme.zerossl.com-v2-dv90",
        ] {
            assert!(
                !data
                    .join("certificates")
                    .join(issuer)
                    .join("example.com")
                    .exists()
            );
            assert!(
                data.join("certificates")
                    .join(issuer)
                    .join("other.com")
                    .exists()
            );
        }
        assert!(
            data.join("acme/example.com").exists(),
            "the account is kept"
        );
        // Nothing there, or no data directory at all: fine.
        drop(&data, "example.com").unwrap();
        // Reading: the newest issuer's copy, and nothing for a name without one.
        let older = data.join("certificates/acme.zerossl.com-v2-dv90/other.com");
        std::fs::write(older.join("other.com.key"), "old key").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let newer = data.join("certificates/acme-v02.api.letsencrypt.org-directory/other.com");
        std::fs::write(newer.join("other.com.crt"), "new cert").unwrap();
        std::fs::write(newer.join("other.com.key"), "new key").unwrap();
        assert_eq!(
            read(&data, "other.com").unwrap(),
            Some(StoredCertificate {
                certificate_pem: "new cert".into(),
                private_key_pem: "new key".into(),
            })
        );
        assert_eq!(read(&data, "example.com").unwrap(), None);
        assert!(read(&data, "../acme").is_err());
        drop(&data.join("missing"), "example.com").unwrap();
        assert_eq!(
            drop(&data, "../acme").unwrap_err().0,
            ErrorCode::InvalidArguments
        );
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn revoking_reads_the_newest_certificate_and_its_issuers_account_keys() {
        let data = std::env::temp_dir().join(format!("bp-acme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        let le = "acme-v02.api.letsencrypt.org-directory";
        let folder = data.join("certificates").join(le).join("shop.example.com");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("shop.example.com.crt"), "CERT").unwrap();
        std::fs::write(folder.join("shop.example.com.key"), "CERTKEY").unwrap();
        let user = data.join("acme").join(le).join("users").join("default");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(user.join("default.key"), "ACCOUNTKEY").unwrap();
        std::fs::write(user.join("default.json"), "{}").unwrap();
        // Another issuer's account is not handed over.
        let other = data.join("acme/acme.zerossl.com-v2-dv90/users/default");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("default.key"), "OTHER").unwrap();
        let got = read_acme_copy(&data, "shop.example.com").unwrap().unwrap();
        assert_eq!(got.issuer, le);
        assert_eq!(got.certificate_pem, "CERT");
        assert_eq!(got.account_keys_pem, ["ACCOUNTKEY"]);
        assert!(read_acme_copy(&data, "none.example.com").unwrap().is_none());
        assert!(read_acme_copy(&data, "../acme").is_err());
        std::fs::remove_dir_all(&data).unwrap();
    }
}
