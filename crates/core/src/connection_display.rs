use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::ConnectionRoute;

/// Short label for a saved profile's connection route.
pub fn connection_route_label(route: &ConnectionRoute) -> &'static str {
    match route {
        ConnectionRoute::Direct => "Direct",
        ConnectionRoute::JumpHost { .. } => "Jump Host",
        ConnectionRoute::ProxyCommand { .. } => "ProxyCommand",
    }
}

/// Every name and address that reaches a device on the local tailnet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TailnetHosts(HashSet<String>);

impl TailnetHosts {
    pub fn insert(&mut self, host: &str) {
        let host = normalize_host(host);
        if !host.is_empty() {
            self.0.insert(host);
        }
    }

    pub fn contains(&self, host: &str) -> bool {
        self.0.contains(&normalize_host(host))
    }
}

fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('.');
    match host.parse::<IpAddr>() {
        Ok(address) => address.to_string(),
        Err(_) => host.to_ascii_lowercase(),
    }
}

/// Saved profiles store the host, not the picker that filled it.
/// Membership in the local tailnet decides when it is known. Otherwise
/// Tailscale is inferred from the address: MagicDNS `*.ts.net`, CGNAT IPv4
/// `100.64.0.0/10`, or Tailscale IPv6 `fd7a:115c:a1e0::/48`.
pub fn host_transport_label(host: &str, tailnet: Option<&TailnetHosts>) -> &'static str {
    let is_tailscale = match tailnet {
        Some(tailnet) => tailnet.contains(host),
        None => host_looks_like_tailscale(host),
    };
    if is_tailscale { "Tailscale" } else { "SSH" }
}

pub fn host_looks_like_tailscale(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.');
    if host.is_empty() {
        return false;
    }
    let lowered = host.to_ascii_lowercase();
    if lowered.ends_with(".ts.net") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(address)) => ipv4_in_tailscale_cgnat(address),
        Ok(IpAddr::V6(address)) => ipv6_in_tailscale_ula(address),
        Err(_) => false,
    }
}

fn ipv4_in_tailscale_cgnat(address: Ipv4Addr) -> bool {
    let octets = address.octets();
    octets[0] == 100 && (octets[1] & 0b1100_0000) == 0b0100_0000
}

fn ipv6_in_tailscale_ula(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    segments[0] == 0xfd7a && segments[1] == 0x115c && segments[2] == 0xa1e0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProfileId;

    #[test]
    fn route_labels_match_settings_copy() {
        assert_eq!(connection_route_label(&ConnectionRoute::Direct), "Direct");
        assert_eq!(
            connection_route_label(&ConnectionRoute::JumpHost {
                profile_id: ProfileId(1)
            }),
            "Jump Host"
        );
        assert_eq!(
            connection_route_label(&ConnectionRoute::ProxyCommand {
                command: "ssh -W %h:%p bastion".into()
            }),
            "ProxyCommand"
        );
    }

    #[test]
    fn tailscale_hosts_are_magicdns_or_tailnet_addresses() {
        assert!(host_looks_like_tailscale("rex.tail02c2b7.ts.net"));
        assert!(host_looks_like_tailscale("Rex.Tail02c2b7.TS.NET."));
        assert!(host_looks_like_tailscale("100.64.0.1"));
        assert!(host_looks_like_tailscale("100.127.255.254"));
        assert!(host_looks_like_tailscale("fd7a:115c:a1e0::1"));
        assert!(!host_looks_like_tailscale("100.63.255.255"));
        assert!(!host_looks_like_tailscale("100.128.0.1"));
        assert!(!host_looks_like_tailscale("prod.example.com"));
        assert!(!host_looks_like_tailscale("ts.net"));
        assert!(!host_looks_like_tailscale("notts.net"));
        assert_eq!(host_transport_label("staging.example.com", None), "SSH");
        assert_eq!(
            host_transport_label("box.example.ts.net", None),
            "Tailscale"
        );
    }

    #[test]
    fn known_tailnet_membership_decides_the_transport_label() {
        let mut tailnet = TailnetHosts::default();
        for host in [
            "rex",
            "rex.example.ts.net.",
            "100.100.1.2",
            "fd7a:115c:a1e0::1",
        ] {
            tailnet.insert(host);
        }
        let label = |host| host_transport_label(host, Some(&tailnet));
        assert_eq!(label("rex"), "Tailscale");
        assert_eq!(label("REX.example.ts.net"), "Tailscale");
        assert_eq!(label("100.100.1.2"), "Tailscale");
        assert_eq!(label("fd7a:115c:a1e0:0:0:0:0:1"), "Tailscale");
        assert_eq!(label("100.64.9.9"), "SSH");
        assert_eq!(label("nas"), "SSH");
    }
}
