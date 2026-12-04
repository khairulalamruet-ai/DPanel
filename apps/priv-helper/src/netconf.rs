//! The server's name resolution (T20.06) and its own name (T20.07).
//!
//! When the machine resolves through systemd-resolved (`/etc/resolv.conf` names its stub,
//! `127.0.0.53`, and resolved's own list is there), the panel's resolvers go in a drop-in file of
//! resolved's (`DNS=` with `Domains=~.`, so they answer for every name) and resolved is
//! restarted. Otherwise the `nameserver` lines of `/etc/resolv.conf` are replaced and its other
//! lines (`search`, `options`) kept.
//!
//! The agent asks each resolver a question before it sends them here: this helper may not open
//! network sockets.

use std::net::IpAddr;

use serde::Serialize;

use crate::{
    protocol::ErrorCode,
    servertools::{Env, run},
    sshaccess::{read_file, write_atomic},
};

type Failure = (ErrorCode, &'static str);

/// Most resolvers a server is given.
pub const MAX_RESOLVERS: usize = 3;

/// The resolvers a server uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Resolvers {
    /// In the order they are asked.
    pub servers: Vec<String>,
    /// `systemd-resolved` or `resolv.conf`.
    pub via: &'static str,
}

/// A resolver that may be used: an ordinary address of its usual spelling.
#[must_use]
pub fn valid_resolver(text: &str) -> bool {
    let Ok(ip) = text.parse::<IpAddr>() else {
        return false;
    };
    ip.to_string() == text
        && match ip {
            IpAddr::V4(v4) => !(v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast()),
            IpAddr::V6(v6) => {
                !(v6.is_unspecified() || v6.is_multicast() || v6.to_ipv4_mapped().is_some())
            }
        }
}

/// The `nameserver` addresses of a resolv.conf text.
fn nameservers(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            (w.next() == Some("nameserver")).then(|| w.next()).flatten()
        })
        // A zone index (`fe80::1%eth0`) is left as it is.
        .map(str::to_owned)
        .collect()
}

/// The `DNS=` addresses of a resolved drop-in.
fn dropin_servers(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("DNS="))
        .flat_map(str::split_whitespace)
        .map(str::to_owned)
        .collect()
}

/// resolv.conf with its `nameserver` lines replaced by these, other lines kept.
fn resolv_conf_with(old: &str, servers: &[String]) -> String {
    let mut out = String::from(
        "# The name servers are set by Built Panel (Networking); other lines are kept.\n",
    );
    for s in servers {
        out.push_str("nameserver ");
        out.push_str(s);
        out.push('\n');
    }
    for l in old.lines() {
        let first = l.split_whitespace().next();
        if first == Some("nameserver") || l.starts_with("# The name servers are set by Built Panel")
        {
            continue;
        }
        out.push_str(l);
        out.push('\n');
    }
    out
}

fn dropin_with(servers: &[String]) -> String {
    format!(
        "# Written by Built Panel (Networking). Remove this file to use the resolvers the network\n\
         # gives the machine again.\n[Resolve]\nDNS={}\nDomains=~.\n",
        servers.join(" ")
    )
}

fn path_text(path: &std::path::Path) -> Result<&str, Failure> {
    path.to_str()
        .filter(|p| p.starts_with('/') && !p.contains(['\0', '\n']))
        .ok_or((ErrorCode::Failed, "a path is not usable"))
}

/// Whether the machine resolves through systemd-resolved.
fn uses_resolved(env: &Env) -> Result<bool, Failure> {
    let conf = read_file(env, path_text(&env.resolv_conf)?).unwrap_or_default();
    let upstream = read_file(env, path_text(&env.resolved_upstream)?).unwrap_or_default();
    Ok(!upstream.is_empty()
        && nameservers(&conf)
            .iter()
            .any(|s| s == "127.0.0.53" || s == "127.0.0.54"))
}

/// The resolvers the server uses now.
///
/// # Errors
/// A configuration path that cannot be used.
pub fn read(env: &Env) -> Result<Resolvers, Failure> {
    if uses_resolved(env)? {
        let ours =
            dropin_servers(&read_file(env, path_text(&env.resolved_dropin)?).unwrap_or_default());
        let servers = if ours.is_empty() {
            nameservers(&read_file(env, path_text(&env.resolved_upstream)?).unwrap_or_default())
        } else {
            ours
        };
        return Ok(Resolvers {
            servers,
            via: "systemd-resolved",
        });
    }
    Ok(Resolvers {
        servers: nameservers(&read_file(env, path_text(&env.resolv_conf)?).unwrap_or_default()),
        via: "resolv.conf",
    })
}

/// Makes these the server's resolvers and answers with [`read`]'s view afterwards. The agent has
/// checked that each one answers.
///
/// # Errors
/// No resolver, too many, one that is not an address, or the file not being writable.
pub fn set(env: &Env, servers: &[String]) -> Result<Resolvers, Failure> {
    if servers.is_empty() || servers.len() > MAX_RESOLVERS {
        return Err((ErrorCode::InvalidArguments, "give one to three resolvers"));
    }
    if !servers.iter().all(|s| valid_resolver(s)) {
        return Err((ErrorCode::InvalidArguments, "a resolver is not an address"));
    }
    if uses_resolved(env)? {
        let dropin = path_text(&env.resolved_dropin)?;
        let old = read_file(env, dropin).unwrap_or_default();
        if let Some(dir) = env.resolved_dropin.parent().and_then(|d| d.to_str()) {
            let _ = run(env, "/usr/bin/install", &["-d", "-m", "0755", dir]);
        }
        if !write_atomic(env, dropin, "644", &dropin_with(servers)) {
            return Err((ErrorCode::Failed, "the resolvers could not be written"));
        }
        let systemctl = env.systemctl.to_string_lossy().into_owned();
        if !run(env, &systemctl, &["restart", "systemd-resolved.service"]) {
            if old.is_empty() {
                let _ = run(env, "/usr/bin/rm", &["-f", dropin]);
            } else {
                let _ = write_atomic(env, dropin, "644", &old);
            }
            let _ = run(env, &systemctl, &["restart", "systemd-resolved.service"]);
            return Err((
                ErrorCode::Failed,
                "systemd-resolved did not take the resolvers",
            ));
        }
    } else {
        let path = path_text(&env.resolv_conf)?;
        let old = read_file(env, path).unwrap_or_default();
        if !write_atomic(env, path, "644", &resolv_conf_with(&old, servers)) {
            return Err((ErrorCode::Failed, "the resolvers could not be written"));
        }
    }
    read(env)
}

/// A full host name the panel may give the machine: two or more labels of lower-case letters,
/// digits and inner hyphens, at most 253 characters, not ending in a number.
#[must_use]
pub fn valid_hostname(name: &str) -> bool {
    let labels: Vec<&str> = name.split('.').collect();
    (1..=253).contains(&name.len())
        && labels.len() >= 2
        && labels.iter().all(|l| {
            (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        && !labels
            .last()
            .is_some_and(|l| l.bytes().all(|b| b.is_ascii_digit()))
}

/// The host table with the machine's own line (`127.0.1.1 <name> <short>`) for this name; the
/// other lines are kept.
fn hosts_with(old: &str, name: &str) -> String {
    let short = name.split('.').next().unwrap_or(name);
    let own = format!("127.0.1.1\t{name} {short}");
    let mut out = String::new();
    let mut placed = false;
    for l in old.lines() {
        if l.split_whitespace().next() == Some("127.0.1.1") {
            if !placed {
                out.push_str(&own);
                out.push('\n');
                placed = true;
            }
            continue;
        }
        out.push_str(l);
        out.push('\n');
    }
    if !placed {
        out.push_str(&own);
        out.push('\n');
    }
    out
}

/// Gives the machine this name (`hostnamectl set-hostname`, which also writes `/etc/hostname`)
/// and puts it in the host table. Answers `{"name": ...}`.
///
/// # Errors
/// A name that is not a full host name, or the name or the table not being written.
pub fn set_hostname(env: &Env, name: &str) -> Result<serde_json::Value, Failure> {
    if !valid_hostname(name) {
        return Err((ErrorCode::InvalidArguments, "not a full host name"));
    }
    let hostnamectl = env.hostnamectl.to_string_lossy().into_owned();
    if !run(env, &hostnamectl, &["set-hostname", name]) {
        return Err((ErrorCode::Failed, "the host name could not be set"));
    }
    let hosts = path_text(&env.hosts)?;
    let old = read_file(env, hosts).unwrap_or_default();
    if !write_atomic(env, hosts, "644", &hosts_with(&old, name)) {
        return Err((ErrorCode::Failed, "the host table could not be written"));
    }
    Ok(serde_json::json!({ "name": name }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn resolvers_are_plain_addresses() {
        assert!(valid_resolver("1.1.1.1"));
        assert!(valid_resolver("2606:4700:4700::1111"));
        assert!(valid_resolver("127.0.0.1"), "a local resolver is fine");
        assert!(!valid_resolver("0.0.0.0"));
        assert!(!valid_resolver("01.1.1.1"));
        assert!(!valid_resolver("1.1.1.1\nnameserver 6.6.6.6"));
        assert!(!valid_resolver("dns.google"));
    }

    #[test]
    fn resolv_conf_keeps_its_other_lines() {
        let old = "# from dhcp\nnameserver 10.0.0.2\nsearch example.com\noptions edns0 trust-ad\nnameserver 10.0.0.3\n";
        let new = resolv_conf_with(old, &strings(&["1.1.1.1", "9.9.9.9"]));
        assert_eq!(nameservers(&new), ["1.1.1.1", "9.9.9.9"]);
        assert!(new.contains("search example.com\n"));
        assert!(new.contains("options edns0 trust-ad\n"));
        assert!(new.contains("# from dhcp\n"));
        // Writing it again does not pile up the heading.
        let again = resolv_conf_with(&new, &strings(&["8.8.8.8"]));
        assert_eq!(again.matches("set by Built Panel").count(), 1);
        assert_eq!(nameservers(&again), ["8.8.8.8"]);
    }

    #[test]
    fn the_dropin_lists_the_resolvers_for_every_name() {
        let d = dropin_with(&strings(&["1.1.1.1", "2606:4700:4700::1111"]));
        assert!(d.contains("[Resolve]\nDNS=1.1.1.1 2606:4700:4700::1111\nDomains=~.\n"));
        assert_eq!(dropin_servers(&d), ["1.1.1.1", "2606:4700:4700::1111"]);
    }

    fn env_in(dir: &std::path::Path) -> Env {
        Env {
            direct: true,
            resolv_conf: dir.join("resolv.conf"),
            resolved_upstream: dir.join("upstream.conf"),
            resolved_dropin: dir.join("resolved.conf.d/90-builtpanel.conf"),
            systemctl: "/usr/bin/true".into(),
            ..Env::default()
        }
    }

    #[test]
    fn resolv_conf_is_written_when_there_is_no_systemd_resolved() {
        let dir = std::env::temp_dir().join(format!("bp-resolv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let env = env_in(&dir);
        std::fs::write(&env.resolv_conf, "nameserver 10.0.0.2\nsearch lan\n").unwrap();
        assert_eq!(read(&env).unwrap().servers, ["10.0.0.2"]);
        let now = set(&env, &strings(&["1.1.1.1"])).unwrap();
        assert_eq!(
            (now.servers.as_slice(), now.via),
            (&strings(&["1.1.1.1"])[..], "resolv.conf")
        );
        assert!(
            std::fs::read_to_string(&env.resolv_conf)
                .unwrap()
                .contains("search lan")
        );
        assert!(set(&env, &[]).is_err());
        assert!(
            set(
                &env,
                &strings(&["1.1.1.1", "1.0.0.1", "8.8.8.8", "9.9.9.9"])
            )
            .is_err()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn systemd_resolved_gets_a_dropin() {
        let dir = std::env::temp_dir().join(format!("bp-resolved-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let env = env_in(&dir);
        std::fs::write(&env.resolv_conf, "nameserver 127.0.0.53\noptions edns0\n").unwrap();
        std::fs::write(&env.resolved_upstream, "nameserver 10.0.0.2\n").unwrap();
        let before = read(&env).unwrap();
        assert_eq!(
            (before.servers.as_slice(), before.via),
            (&strings(&["10.0.0.2"])[..], "systemd-resolved")
        );
        let now = set(&env, &strings(&["9.9.9.9", "1.1.1.1"])).unwrap();
        assert_eq!(now.servers, ["9.9.9.9", "1.1.1.1"]);
        assert_eq!(
            std::fs::read_to_string(&env.resolv_conf).unwrap(),
            "nameserver 127.0.0.53\noptions edns0\n",
            "the stub file is left alone"
        );
        // A restart that fails puts the old state back.
        let failing = Env {
            systemctl: "/usr/bin/false".into(),
            ..env.clone()
        };
        assert!(set(&failing, &strings(&["8.8.8.8"])).is_err());
        assert_eq!(read(&env).unwrap().servers, ["9.9.9.9", "1.1.1.1"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn host_names_are_full_names() {
        assert!(valid_hostname("server1.example.com"));
        assert!(valid_hostname("s-1.host.example.co.uk"));
        assert!(!valid_hostname("server1"), "a full name");
        assert!(!valid_hostname("Server1.example.com"), "lower case");
        assert!(!valid_hostname("-a.example.com"));
        assert!(!valid_hostname("a..example.com"));
        assert!(!valid_hostname("a.example.com."));
        assert!(!valid_hostname("203.0.113.7"));
        assert!(!valid_hostname("a b.example.com"));
        assert!(!valid_hostname("a.example.com;reboot"));
    }

    #[test]
    fn the_host_table_gets_one_own_line() {
        let old =
            "127.0.0.1 localhost\n127.0.1.1 old.example.com old\n::1 localhost ip6-localhost\n";
        let new = hosts_with(old, "srv.example.net");
        assert_eq!(
            new,
            "127.0.0.1 localhost\n127.0.1.1\tsrv.example.net srv\n::1 localhost ip6-localhost\n"
        );
        assert_eq!(hosts_with(&new, "srv.example.net"), new);
        assert!(
            hosts_with("127.0.0.1 localhost\n", "a.example.com")
                .ends_with("127.0.1.1\ta.example.com a\n")
        );
    }

    #[test]
    fn the_name_is_set_and_written_to_the_host_table() {
        let dir = std::env::temp_dir().join(format!("bp-hostname-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let env = Env {
            direct: true,
            hosts: dir.join("hosts"),
            hostnamectl: "/usr/bin/true".into(),
            ..Env::default()
        };
        std::fs::write(&env.hosts, "127.0.0.1 localhost\n").unwrap();
        assert_eq!(
            set_hostname(&env, "srv.example.net").unwrap()["name"],
            "srv.example.net"
        );
        assert!(
            std::fs::read_to_string(&env.hosts)
                .unwrap()
                .contains("127.0.1.1\tsrv.example.net srv\n")
        );
        assert_eq!(
            set_hostname(&env, "nope").unwrap_err().0,
            ErrorCode::InvalidArguments
        );
        let failing = Env {
            hostnamectl: "/usr/bin/false".into(),
            ..env.clone()
        };
        assert!(set_hostname(&failing, "b.example.net").is_err());
        assert!(
            !std::fs::read_to_string(&env.hosts)
                .unwrap()
                .contains("b.example.net")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
