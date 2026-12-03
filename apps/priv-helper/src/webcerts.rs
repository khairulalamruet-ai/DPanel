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

/// Removes `<data>/certificates/*/<host>/` (each issuer's copy) as the owner of `data`. A name
/// that has none, or a server without the data directory, is fine.
///
/// # Errors
/// [`Failure`]: a name that is not a host name, or a folder that cannot be removed.
pub fn drop(data: &Path, host: &str) -> Result<(), Failure> {
    if !valid_host(host) {
        return Err((ErrorCode::InvalidArguments, "not a host name"));
    }
    let Ok(meta) = std::fs::symlink_metadata(data) else {
        return Ok(());
    };
    if !meta.is_dir() {
        return Err((ErrorCode::Failed, "the data directory is not a folder"));
    }
    if meta.uid() == rustix::process::geteuid().as_raw() {
        return remove_copies(data, host);
    }
    if meta.uid() == 0 {
        return Err((ErrorCode::Failed, "the data directory belongs to root"));
    }
    let program = std::env::current_exe()
        .map_err(|_| (ErrorCode::Failed, "cannot find the helper itself"))?;
    let setpriv = ["/usr/bin/setpriv", "/bin/setpriv"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .ok_or((ErrorCode::Failed, "setpriv (util-linux) is missing"))?;
    let mut child = Command::new(setpriv)
        .arg(format!("--reuid={}", meta.uid()))
        .arg(format!("--regid={}", meta.gid()))
        .arg("--clear-groups")
        .arg("--no-new-privs")
        .arg("--")
        .arg(program)
        .arg("dropcert")
        .arg(data)
        .arg(host)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| (ErrorCode::Failed, "cannot start the certificate worker"))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) | Err(_) => {
                return Err((ErrorCode::Failed, "cannot remove the certificate"));
            }
            Ok(None) if started.elapsed() > TIME_LIMIT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err((ErrorCode::Failed, "removing the certificate took too long"));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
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
        drop(&data.join("missing"), "example.com").unwrap();
        assert_eq!(
            drop(&data, "../acme").unwrap_err().0,
            ErrorCode::InvalidArguments
        );
        let _ = std::fs::remove_dir_all(&data);
    }
}
