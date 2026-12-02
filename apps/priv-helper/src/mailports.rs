//! The mail server's public ports.
//!
//! The node's mail server (Stalwart, in a rootless container) cannot listen on 25, 465 and 993:
//! a rootless engine binds no port below 1024. It is published on 10025, 10465 and 10993
//! instead, and this table of the helper's own, `inet builtpanel_mail`, sends what arrives on the
//! usual ports there (`redirect`, for the node's own connections too). The pairs are fixed here:
//! no request can name a port, so the table cannot be used to divert another service.
//! [`crate::nodefw`] opens the high port wherever its policy opens the usual one.

use std::{
    io::Write as _,
    process::{Command, Stdio},
};

use crate::{protocol::ErrorCode, tenant::Failure};

/// Where `nft` is.
const NFT: &str = "/usr/sbin/nft";
/// The table the helper owns for the mail ports.
pub const TABLE: &str = "builtpanel_mail";
/// The usual port and the one the mail server is published on: SMTP, submission over TLS, IMAP
/// over TLS.
pub const PORTS: [(u16, u16); 3] = [(25, 10025), (465, 10465), (993, 10993)];

/// The published port a usual mail port goes to, when it is one.
#[must_use]
pub fn high_port(port: u16) -> Option<u16> {
    PORTS
        .iter()
        .find(|(low, _)| *low == port)
        .map(|(_, high)| *high)
}

/// The whole ruleset: with `enabled`, the redirects; without, an empty table (nothing diverted).
#[must_use]
pub fn ruleset(enabled: bool) -> String {
    let mut text =
        format!("table inet {TABLE}\ndelete table inet {TABLE}\ntable inet {TABLE} {{\n");
    if enabled {
        for (hook, priority) in [("prerouting", "dstnat"), ("output", "-100")] {
            text.push_str(&format!(
                "    chain {hook} {{\n        type nat hook {hook} priority {priority}; policy accept;\n"
            ));
            for (low, high) in PORTS {
                text.push_str(&format!(
                    "        fib daddr type local tcp dport {low} redirect to :{high}\n"
                ));
            }
            text.push_str("    }\n");
        }
    }
    text.push_str("}\n");
    text
}

/// Puts the redirects in place (or takes them away).
///
/// # Errors
/// [`Failure`] with a fixed message when `nft` cannot run or refuses the rules.
pub fn set(enabled: bool) -> Result<(), Failure> {
    let script = ruleset(enabled);
    let failed = |_: std::io::Error| (ErrorCode::Failed, "cannot run the packet filter tool");
    let mut child = Command::new(NFT)
        .args(["-f", "-"])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(failed)?;
    child
        .stdin
        .take()
        .ok_or((ErrorCode::Failed, "no input for the packet filter tool"))?
        .write_all(script.as_bytes())
        .map_err(failed)?;
    if child.wait().map_err(failed)?.success() {
        Ok(())
    } else {
        Err((ErrorCode::Failed, "the packet filter refused the rules"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_redirects_are_a_fixed_template() {
        let on = ruleset(true);
        assert!(on.starts_with("table inet builtpanel_mail\ndelete table inet builtpanel_mail\n"));
        for (low, high) in PORTS {
            assert_eq!(
                on.matches(&format!("tcp dport {low} redirect to :{high}\n"))
                    .count(),
                2,
                "from outside and from the node itself"
            );
        }
        assert!(on.contains("type nat hook prerouting priority dstnat;"));
        assert!(on.contains("type nat hook output priority -100;"));
        assert_eq!(
            ruleset(false),
            "table inet builtpanel_mail\ndelete table inet builtpanel_mail\ntable inet builtpanel_mail {\n}\n"
        );
        assert_eq!(high_port(25), Some(10025));
        assert_eq!(high_port(22), None);
    }
}
