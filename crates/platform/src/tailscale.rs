use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::process::Command;
use std::str::FromStr;

use macsftp_core::{TailscaleLoadError, TailscaleNode};
use serde_json::Value;

// Finder-launched .app bundles inherit launchd's minimal PATH, and the
// macOS Tailscale app installs its CLI inside the app bundle rather than PATH.
const TAILSCALE_CANDIDATES: [&str; 4] = [
    "tailscale",
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
];

fn run_tailscale_status(candidates: &[&str]) -> Result<std::process::Output, TailscaleLoadError> {
    for program in candidates {
        match Command::new(program).args(["status", "--json"]).output() {
            Ok(output) => return Ok(output),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(TailscaleLoadError::CommandFailed),
        }
    }
    Err(TailscaleLoadError::NotInstalled)
}

/// Read online devices from the local Tailscale daemon.
pub fn load_tailscale_nodes() -> Result<Vec<TailscaleNode>, TailscaleLoadError> {
    let output = run_tailscale_status(&TAILSCALE_CANDIDATES)?;
    if !output.status.success() {
        return Err(TailscaleLoadError::CommandFailed);
    }
    parse_tailscale_status(&String::from_utf8_lossy(&output.stdout))
}

/// Parse `tailscale status --json` into selectable online tailnet nodes.
pub fn parse_tailscale_status(json: &str) -> Result<Vec<TailscaleNode>, TailscaleLoadError> {
    let root: Value =
        serde_json::from_str(json).map_err(|_| TailscaleLoadError::InvalidResponse)?;
    let peers = root
        .get("Peer")
        .and_then(Value::as_object)
        .ok_or(TailscaleLoadError::InvalidResponse)?;

    let self_node = root.get("Self");
    let self_public_key = self_node
        .and_then(|node| node.get("PublicKey"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let self_ips: HashSet<String> = self_node
        .and_then(|node| node.get("TailscaleIPs"))
        .and_then(Value::as_array)
        .map(|ips| {
            ips.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut peer_keys: Vec<&String> = peers.keys().collect();
    peer_keys.sort();

    let mut seen_addresses = HashSet::new();
    let mut nodes = Vec::new();
    for key in peer_keys {
        let Some(peer) = peers.get(key).and_then(Value::as_object) else {
            continue;
        };
        if peer.get("Online").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let public_key = peer.get("PublicKey").and_then(Value::as_str);
        let peer_ips: Vec<&str> = peer
            .get("TailscaleIPs")
            .and_then(Value::as_array)
            .map(|ips| ips.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let is_self = match (&self_public_key, public_key) {
            (Some(self_key), Some(peer_key)) => self_key == peer_key,
            _ => self_ips.iter().any(|ip| peer_ips.contains(&ip.as_str())),
        };
        if is_self {
            continue;
        }

        let dns_name = peer
            .get("DNSName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let address = match dns_name {
            Some(name) => Some(name.strip_suffix('.').unwrap_or(name).to_string()),
            None => peer_ips
                .iter()
                .find_map(|ip| Ipv4Addr::from_str(ip).ok().map(|_| (*ip).to_string())),
        };
        let Some(address) = address else {
            continue;
        };
        if !seen_addresses.insert(address.clone()) {
            continue;
        }

        let host_name = peer
            .get("HostName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .or_else(|| {
                dns_name
                    .and_then(|name| name.split('.').next())
                    .filter(|label| !label.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| address.clone());
        nodes.push(TailscaleNode { host_name, address });
    }

    nodes.sort_by(|left, right| {
        (
            left.host_name.to_lowercase(),
            left.address.as_str(),
        )
            .cmp(&(
                right.host_name.to_lowercase(),
                right.address.as_str(),
            ))
    });
    Ok(nodes)
}

#[cfg(test)]
mod tests {
    use super::{parse_tailscale_status, run_tailscale_status};
    use macsftp_core::{TailscaleLoadError, TailscaleNode};

    const STATUS_JSON: &str = r#"{
        "Self": {
            "PublicKey": "selfkey",
            "HostName": "MacBookAir",
            "DNSName": "macbookair.tail02c2b7.ts.net.",
            "TailscaleIPs": ["100.1.1.1", "fd7a:115c:a1e0::4a2a:1111"]
        },
        "Peer": {
            "selfkey": {
                "PublicKey": "selfkey",
                "Online": true,
                "HostName": "MacBookAir",
                "DNSName": "macbookair.tail02c2b7.ts.net.",
                "TailscaleIPs": ["100.1.1.1"]
            },
            "rexkey": {
                "PublicKey": "rexkey",
                "Online": true,
                "HostName": "rex",
                "DNSName": "rex.tail02c2b7.ts.net.",
                "TailscaleIPs": ["100.122.107.9", "fd7a:115c:a1e0::4a2a:2222"]
            },
            "naskey": {
                "PublicKey": "naskey",
                "Online": true,
                "HostName": "nas",
                "DNSName": "",
                "TailscaleIPs": ["100.2.2.2", "fd7a:115c:a1e0::4a2a:3333"]
            },
            "oldkey": {
                "PublicKey": "oldkey",
                "Online": false,
                "HostName": "old-box",
                "DNSName": "old-box.tail02c2b7.ts.net.",
                "TailscaleIPs": ["100.3.3.3"]
            },
            "ingress1": {
                "PublicKey": "ingress1",
                "Online": true,
                "HostName": "funnel-ingress-node",
                "DNSName": "",
                "TailscaleIPs": ["fd7a:115c:a1e0::1"]
            },
            "ingress2": {
                "PublicKey": "ingress2",
                "Online": true,
                "HostName": "funnel-ingress-node",
                "DNSName": "",
                "TailscaleIPs": ["fd7a:115c:a1e0::2"]
            },
            "rexdup": {
                "PublicKey": "rexdup",
                "Online": true,
                "HostName": "rex",
                "DNSName": "rex.tail02c2b7.ts.net.",
                "TailscaleIPs": ["100.122.107.9"]
            }
        }
    }"#;

    #[test]
    fn parses_online_peers_excluding_self_offline_and_ipv6_only() {
        let nodes = parse_tailscale_status(STATUS_JSON).expect("fixture should parse");
        assert_eq!(
            nodes,
            vec![
                TailscaleNode {
                    host_name: "nas".to_string(),
                    address: "100.2.2.2".to_string(),
                },
                TailscaleNode {
                    host_name: "rex".to_string(),
                    address: "rex.tail02c2b7.ts.net".to_string(),
                },
            ]
        );
    }

    #[test]
    fn rejects_invalid_status_responses() {
        assert_eq!(
            parse_tailscale_status("not json"),
            Err(TailscaleLoadError::InvalidResponse)
        );
        assert_eq!(
            parse_tailscale_status("{}"),
            Err(TailscaleLoadError::InvalidResponse)
        );
    }

    #[test]
    fn falls_back_to_absolute_cli_candidates() {
        let output = run_tailscale_status(&["macsftp-missing-tailscale-binary", "/bin/echo"])
            .expect("an absolute candidate should run when PATH lookup fails");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "status --json"
        );
        assert_eq!(
            run_tailscale_status(&["macsftp-missing-tailscale-binary"]).err(),
            Some(TailscaleLoadError::NotInstalled)
        );
    }
}
