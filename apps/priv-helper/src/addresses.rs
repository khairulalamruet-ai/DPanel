//! The addresses the panel puts on the server's network interfaces (T20.03).
//!
//! The agent sends the whole list each time ([`set`]). Each address is put on its interface with
//! `ip addr replace <address>/<prefix> dev <interface>`; one the panel put there before and no
//! longer lists is taken off with `ip addr del`. An address that was already on the interface
//! before the panel listed it is remembered as not the panel's own and is never taken off.
//!
//! What the panel put there is kept in a state file, so it can be put back after the network
//! is set up again or the machine restarts ([`reapply`], run when the helper starts and every
//! few minutes after).

use std::{
    net::IpAddr,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    protocol::ErrorCode,
    servertools::{Env, run, run_io},
};

type Failure = (ErrorCode, &'static str);

/// Most addresses the panel may manage on one server.
pub const MAX_ADDRESSES: usize = 1024;

/// One address for one interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedAddress {
    /// The interface (`eth0`).
    pub interface: String,
    /// The address.
    pub address: String,
    /// The length of its prefix.
    pub prefix: u8,
}

/// What the state file keeps for one address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    interface: String,
    address: String,
    prefix: u8,
    /// The panel put it there (it was not on the interface before).
    owned: bool,
}

/// An interface name the kernel would take, and not the loopback.
fn valid_interface(name: &str) -> bool {
    (1..=15).contains(&name.len())
        && name != "lo"
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'@'))
}

/// An address that may be put on an interface: no loopback, link-local, multicast, broadcast or
/// unspecified address, and a prefix that fits it.
pub fn valid(a: &ManagedAddress) -> bool {
    let Ok(ip) = a.address.parse::<IpAddr>() else {
        return false;
    };
    if ip.to_string() != a.address || !valid_interface(&a.interface) {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => {
            (1..=32).contains(&a.prefix)
                && !(v4.is_loopback()
                    || v4.is_unspecified()
                    || v4.is_link_local()
                    || v4.is_multicast()
                    || v4.is_broadcast())
        }
        IpAddr::V6(v6) => {
            (1..=128).contains(&a.prefix)
                && !(v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || v6.is_unicast_link_local()
                    || v6.to_ipv4_mapped().is_some())
        }
    }
}

/// The `ip` program of this machine.
fn ip_program() -> &'static str {
    ["/usr/sbin/ip", "/usr/bin/ip", "/sbin/ip", "/bin/ip"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .unwrap_or("/usr/sbin/ip")
}

fn load(path: &Path) -> Vec<Kept> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save(path: &Path, kept: &[Kept]) -> Result<(), Failure> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let json = serde_json::to_vec_pretty(kept)
        .map_err(|_| (ErrorCode::Failed, "the list could not be written"))?;
    let tmp: PathBuf = path.with_extension("tmp");
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&json)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().map_err(|_| (ErrorCode::Failed, "the list could not be written"))
}

/// The addresses an interface has now, as text (`ip -o addr show dev <interface>`).
fn present(env: &Env, interface: &str) -> Vec<String> {
    let Some(out) = run_io(
        env,
        ip_program(),
        &["-o", "addr", "show", "dev", interface],
        b"",
    ) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out);
    let mut found = Vec::new();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        while let Some(w) = words.next() {
            if (w == "inet" || w == "inet6")
                && let Some(cidr) = words.next()
                && let Some(addr) = cidr.split('/').next()
                && let Ok(ip) = addr.parse::<IpAddr>()
            {
                found.push(ip.to_string());
            }
        }
    }
    found
}

fn put(env: &Env, a: &Kept) -> bool {
    let cidr = format!("{}/{}", a.address, a.prefix);
    run(
        env,
        ip_program(),
        &["addr", "replace", &cidr, "dev", &a.interface],
    )
}

/// Makes the panel's addresses on the server these. Answers `{"failed": [address, ...]}`: the
/// ones that could not be put on their interface (a missing interface, say).
///
/// # Errors
/// A list that is too long or has an address that is not acceptable (nothing is changed then),
/// or the state file not being writable.
pub fn set(env: &Env, items: &[ManagedAddress]) -> Result<serde_json::Value, Failure> {
    if items.len() > MAX_ADDRESSES {
        return Err((ErrorCode::InvalidArguments, "too many addresses"));
    }
    if !items.iter().all(valid) {
        return Err((ErrorCode::InvalidArguments, "an address is not acceptable"));
    }
    let old = load(&env.addresses_state);
    let key = |i: &str, a: &str| (i.to_owned(), a.to_owned());
    let wanted: std::collections::HashSet<_> = items
        .iter()
        .map(|a| key(&a.interface, &a.address))
        .collect();
    // What the panel put there and no longer wants goes; what was there before stays.
    for gone in old
        .iter()
        .filter(|k| !wanted.contains(&key(&k.interface, &k.address)))
    {
        if gone.owned {
            let cidr = format!("{}/{}", gone.address, gone.prefix);
            let _ = run(
                env,
                ip_program(),
                &["addr", "del", &cidr, "dev", &gone.interface],
            );
        }
    }
    let mut kept = Vec::with_capacity(items.len());
    let mut failed = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut present_on: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for a in items {
        if !seen.insert(key(&a.interface, &a.address)) {
            continue;
        }
        let owned = match old
            .iter()
            .find(|k| k.interface == a.interface && k.address == a.address)
        {
            Some(k) => k.owned,
            None => !present_on
                .entry(a.interface.clone())
                .or_insert_with(|| present(env, &a.interface))
                .contains(&a.address),
        };
        let k = Kept {
            interface: a.interface.clone(),
            address: a.address.clone(),
            prefix: a.prefix,
            owned,
        };
        if !put(env, &k) {
            failed.push(a.address.clone());
        }
        kept.push(k);
    }
    save(&env.addresses_state, &kept)?;
    Ok(serde_json::json!({ "failed": failed }))
}

/// Puts the panel's addresses back (after the network was set up again, or a restart).
/// Returns how many could not be.
pub fn reapply(env: &Env) -> usize {
    load(&env.addresses_state)
        .iter()
        .filter(|k| !put(env, k))
        .count()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn a(interface: &str, address: &str, prefix: u8) -> ManagedAddress {
        ManagedAddress {
            interface: interface.into(),
            address: address.into(),
            prefix,
        }
    }

    #[test]
    fn only_ordinary_addresses_on_real_interfaces_are_accepted() {
        assert!(valid(&a("eth0", "203.0.113.7", 24)));
        assert!(valid(&a("ens3", "2001:db8::7", 64)));
        assert!(valid(&a("bond0.100", "10.0.0.5", 32)));
        assert!(!valid(&a("lo", "203.0.113.7", 32)));
        assert!(!valid(&a("eth0", "127.0.0.2", 8)));
        assert!(!valid(&a("eth0", "169.254.0.9", 16)));
        assert!(!valid(&a("eth0", "fe80::1", 64)));
        assert!(!valid(&a("eth0", "224.0.0.1", 4)));
        assert!(!valid(&a("eth0", "203.0.113.7", 33)));
        assert!(!valid(&a("eth0", "203.0.113.7", 0)));
        assert!(
            !valid(&a("eth0", "2001:0db8::7", 64)),
            "only the usual spelling"
        );
        assert!(!valid(&a("eth0; reboot", "203.0.113.7", 24)));
        assert!(!valid(&a("averyveryverylongname", "203.0.113.7", 24)));
        assert!(!valid(&a("eth0", "::ffff:203.0.113.7", 128)));
    }

    #[test]
    fn the_list_survives_a_round_trip_through_its_file() {
        let dir = std::env::temp_dir().join(format!("bp-addr-{}", std::process::id()));
        let path = dir.join("addresses.json");
        let kept = vec![Kept {
            interface: "eth0".into(),
            address: "203.0.113.7".into(),
            prefix: 24,
            owned: true,
        }];
        save(&path, &kept).unwrap();
        assert_eq!(load(&path), kept);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(load(Path::new("/nonexistent/x.json")).is_empty());
    }
}
