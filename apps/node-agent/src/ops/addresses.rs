//! `report_addresses` (T20.01): the addresses of the server's network interfaces, for the IP
//! list. Read with `getifaddrs`; nothing is changed.

use std::net::IpAddr;

use builtpanel_node_protocol::{
    AgentError, ErrorCode, InterfaceAddress, MAX_INTERFACE_ADDRESSES, Operation, Output,
};

/// Interfaces that belong to the container engine or to the machine itself, never to hosting.
const SKIPPED_PREFIXES: [&str; 11] = [
    "lo", "docker", "br-", "veth", "podman", "cni", "virbr", "flannel", "cali", "kube", "vxlan",
];

/// Whether an address of an interface belongs in the IP list.
pub(crate) fn keep(interface: &str, address: &IpAddr) -> bool {
    if interface.is_empty() || SKIPPED_PREFIXES.iter().any(|p| interface.starts_with(p)) {
        return false;
    }
    match address {
        IpAddr::V4(v4) => {
            !(v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast())
        }
        IpAddr::V6(v6) => {
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unicast_link_local()
                || v6.to_ipv4_mapped().is_some())
        }
    }
}

/// The addresses of every interface, the ones the IP list does not want left out, sorted (by
/// interface, IPv4 first) and without repeats.
fn read() -> Result<Vec<InterfaceAddress>, AgentError> {
    let all = nix::ifaddrs::getifaddrs().map_err(|err| {
        AgentError::new(
            ErrorCode::Internal,
            format!("could not list the network interfaces: {err}"),
        )
        .retryable()
    })?;
    let mut items = Vec::new();
    for ifa in all {
        let Some(address) = ifa.address else { continue };
        let found = if let Some(v4) = address.as_sockaddr_in() {
            let prefix = ifa
                .netmask
                .as_ref()
                .and_then(|m| m.as_sockaddr_in())
                .map_or(32, |m| u32::from(m.ip()).count_ones());
            Some((IpAddr::V4(v4.ip()), prefix))
        } else if let Some(v6) = address.as_sockaddr_in6() {
            let prefix = ifa
                .netmask
                .as_ref()
                .and_then(|m| m.as_sockaddr_in6())
                .map_or(128, |m| u128::from(m.ip()).count_ones());
            Some((IpAddr::V6(v6.ip()), prefix))
        } else {
            None
        };
        let Some((ip, prefix)) = found else { continue };
        if !keep(&ifa.interface_name, &ip) {
            continue;
        }
        items.push(InterfaceAddress {
            interface: ifa.interface_name.clone(),
            address: ip,
            prefix: u8::try_from(prefix).unwrap_or(0),
        });
    }
    items.sort_by(|a, b| {
        (&a.interface, a.address.is_ipv6(), a.address).cmp(&(
            &b.interface,
            b.address.is_ipv6(),
            b.address,
        ))
    });
    items.dedup_by(|a, b| a.address == b.address);
    items.truncate(MAX_INTERFACE_ADDRESSES);
    Ok(items)
}

/// `report_addresses`.
///
/// # Errors
/// The interfaces could not be listed.
pub async fn report_addresses(op: Operation) -> Result<Output, AgentError> {
    let Operation::ReportAddresses = op else {
        return Err(super::wrong_operation());
    };
    let items = tokio::task::spawn_blocking(read).await.map_err(|_| {
        AgentError::new(ErrorCode::Internal, "the reading was cancelled").retryable()
    })??;
    Ok(Output::Addresses { items })
}

/// `set_panel_addresses`: checked here, and again by the helper, which does it.
///
/// # Errors
/// A list that is too long or an address that is not acceptable (not retryable), or the
/// helper failing.
pub async fn set_panel_addresses(
    context: std::sync::Arc<super::tenant::TenantContext>,
    op: Operation,
) -> Result<Output, AgentError> {
    let Operation::SetPanelAddresses { items } = op else {
        return Err(super::wrong_operation());
    };
    let items: Vec<builtpanel_priv_helper::addresses::ManagedAddress> = items
        .into_iter()
        .map(|a| builtpanel_priv_helper::addresses::ManagedAddress {
            interface: a.interface,
            address: a.address.to_string(),
            prefix: a.prefix,
        })
        .collect();
    if items.len() > builtpanel_priv_helper::addresses::MAX_ADDRESSES
        || !items.iter().all(builtpanel_priv_helper::addresses::valid)
    {
        return Err(AgentError::new(
            ErrorCode::InvalidArguments,
            "an address cannot be put on an interface",
        ));
    }
    let socket = context.helper_socket.clone();
    let data = tokio::task::spawn_blocking(move || {
        super::tenant::ask_helper_data(
            &socket,
            builtpanel_priv_helper::protocol::Action::SetAddresses { items },
        )
    })
    .await
    .map_err(|_| AgentError::new(ErrorCode::Internal, "the action was cancelled").retryable())??;
    let failed = data
        .as_ref()
        .and_then(|d| d["failed"].as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Ok(Output::PanelAddressesSet { failed })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn hosting_addresses_are_kept_and_the_rest_left_out() {
        assert!(keep("eth0", &ip("203.0.113.7")));
        assert!(keep("ens3", &ip("10.0.0.5")));
        assert!(keep("eth0", &ip("2001:db8::7")));
        assert!(keep("eth0", &ip("fd00::1")));
        assert!(!keep("lo", &ip("127.0.0.1")));
        assert!(!keep("eth0", &ip("169.254.1.1")));
        assert!(!keep("eth0", &ip("fe80::1")));
        assert!(!keep("docker0", &ip("172.17.0.1")));
        assert!(!keep("br-1a2b3c", &ip("172.18.0.1")));
        assert!(!keep("veth12ab", &ip("10.88.0.1")));
        assert!(!keep("podman0", &ip("10.88.0.1")));
        assert!(!keep("eth0", &ip("::ffff:203.0.113.7")));
    }

    #[test]
    fn this_machine_has_its_loopback_left_out() {
        let items = read().unwrap();
        assert!(items.iter().all(|i| !i.address.is_loopback()));
        assert!(items.iter().all(|i| i.prefix <= 128));
    }
}
