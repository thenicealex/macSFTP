use std::collections::HashSet;
use std::io::Read;
use std::net::IpAddr;
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant};

use macsftp_core::{TailnetHosts, TailscaleLoadError, TailscaleNode, is_bidi_or_control};
use serde_json::Value;

// Finder-launched .app bundles inherit launchd's minimal PATH, and the
// macOS Tailscale app installs its CLI inside the app bundle rather than PATH.
const TAILSCALE_CANDIDATES: [&str; 4] = [
    "tailscale",
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
];
const TAILSCALE_TIMEOUT: Duration = Duration::from_secs(3);
const TAILSCALE_POLL_INTERVAL: Duration = Duration::from_millis(15);
const MAX_STDOUT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_STDERR_BYTES: u64 = 64 * 1024;
// Mullvad exit nodes appear as ordinary peers but never accept SSH.
const MULLVAD_DNS_SUFFIX: &str = ".mullvad.ts.net";

#[derive(Debug, PartialEq, Eq)]
enum CommandAttemptError {
    NotFound,
    Failed,
}

fn is_safe_tailscale_field(value: &str) -> bool {
    !value.contains('\0') && !value.chars().any(is_bidi_or_control)
}

fn kill_and_wait(child: &mut std::process::Child, reason: &str) {
    if let Err(error) = child.kill()
        && error.kind() != std::io::ErrorKind::InvalidInput
    {
        tracing::warn!(error = %error, reason, "could not kill tailscale process");
    }
    if let Err(error) = child.wait() {
        tracing::warn!(error = %error, reason, "could not reap tailscale process");
    }
}

fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<std::process::Output, CommandAttemptError> {
    let mut child = Command::new(program)
        .args(args)
        // Without a shell environment (Finder-launched apps) the binary inside
        // Tailscale.app starts its GUI instead of acting as the CLI.
        .env("TAILSCALE_BE_CLI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                CommandAttemptError::NotFound
            } else {
                CommandAttemptError::Failed
            }
        })?;

    let stdout_handle = child.stdout.take().map(|stdout| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            stdout
                .take(MAX_STDOUT_BYTES)
                .read_to_end(&mut buffer)
                .map(|_| buffer)
        })
    });
    let stderr_handle = child.stderr.take().map(|stderr| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            stderr
                .take(MAX_STDERR_BYTES)
                .read_to_end(&mut buffer)
                .map(|_| buffer)
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    // Do not join pipe reader threads after timeout: a grandchild
                    // process inheriting stdout/stderr could keep the pipe open.
                    kill_and_wait(&mut child, "timeout");
                    return Err(CommandAttemptError::Failed);
                }
                std::thread::sleep(TAILSCALE_POLL_INTERVAL);
            }
            Err(_) => {
                kill_and_wait(&mut child, "try_wait_error");
                return Err(CommandAttemptError::Failed);
            }
        }
    };

    let stdout = match stdout_handle {
        Some(handle) => match handle.join() {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(_)) | Err(_) => return Err(CommandAttemptError::Failed),
        },
        None => Vec::new(),
    };
    let stderr = match stderr_handle {
        Some(handle) => match handle.join() {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(_)) | Err(_) => return Err(CommandAttemptError::Failed),
        },
        None => Vec::new(),
    };

    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

fn resolve_candidate(program: &str) -> Option<std::path::PathBuf> {
    let path = std::path::Path::new(program);
    if path.components().count() > 1 {
        return std::fs::canonicalize(path).ok();
    }
    let search_path = std::env::var_os("PATH")?;
    std::env::split_paths(&search_path)
        .map(|directory| directory.join(path))
        .find(|candidate| candidate.is_file())
        .and_then(|candidate| std::fs::canonicalize(candidate).ok())
}

/// Higher ranks describe the user's tailnet more precisely, so a later
/// candidate that cannot reach any daemon does not hide them.
fn error_rank(error: &TailscaleLoadError) -> u8 {
    match error {
        TailscaleLoadError::NotInstalled => 0,
        TailscaleLoadError::CommandFailed => 1,
        TailscaleLoadError::InvalidResponse => 2,
        TailscaleLoadError::NotRunning
        | TailscaleLoadError::NeedsLogin
        | TailscaleLoadError::NeedsApproval => 3,
    }
}

fn load_tailscale_nodes_from(
    candidates: &[&str],
) -> Result<Vec<TailscaleNode>, TailscaleLoadError> {
    load_from_candidates(candidates, parse_tailscale_status)
}

fn load_from_candidates<T>(
    candidates: &[&str],
    parse: fn(&str) -> Result<T, TailscaleLoadError>,
) -> Result<T, TailscaleLoadError> {
    let mut tried = HashSet::new();
    let mut failure = TailscaleLoadError::NotInstalled;
    for program in candidates {
        // `tailscale` on PATH is usually the same file as an absolute candidate.
        if let Some(resolved) = resolve_candidate(program)
            && !tried.insert(resolved)
        {
            continue;
        }
        let result =
            match run_command_with_timeout(program, &["status", "--json"], TAILSCALE_TIMEOUT) {
                Ok(output) if output.status.success() => {
                    parse(&String::from_utf8_lossy(&output.stdout))
                }
                Ok(_) | Err(CommandAttemptError::Failed) => Err(TailscaleLoadError::CommandFailed),
                Err(CommandAttemptError::NotFound) => continue,
            };
        // A leftover CLI from another installation can fail or be signed out
        // while a later candidate talks to the running daemon.
        match result {
            Ok(parsed) => return Ok(parsed),
            Err(error) => {
                if error_rank(&error) > error_rank(&failure) {
                    failure = error;
                }
            }
        }
    }
    Err(failure)
}

/// Read online devices from the local Tailscale daemon.
pub fn load_tailscale_nodes() -> Result<Vec<TailscaleNode>, TailscaleLoadError> {
    load_tailscale_nodes_from(&TAILSCALE_CANDIDATES)
}

/// Read every name and address of the devices on the local tailnet,
/// including offline devices.
pub fn load_tailnet_hosts() -> Result<TailnetHosts, TailscaleLoadError> {
    load_from_candidates(&TAILSCALE_CANDIDATES, parse_tailnet_hosts)
}

type PeerMap = serde_json::Map<String, Value>;

/// Decode a status document and reject daemons that are not connected.
fn parse_running_status(json: &str) -> Result<(Value, PeerMap), TailscaleLoadError> {
    let mut root: Value =
        serde_json::from_str(json).map_err(|_| TailscaleLoadError::InvalidResponse)?;
    // `status --json` exits successfully even when the daemon is not connected.
    match root.get("BackendState").and_then(Value::as_str) {
        Some("Running" | "Starting") => {}
        Some("NeedsLogin") => return Err(TailscaleLoadError::NeedsLogin),
        Some("NeedsMachineAuth") => return Err(TailscaleLoadError::NeedsApproval),
        Some(_) => return Err(TailscaleLoadError::NotRunning),
        None => return Err(TailscaleLoadError::InvalidResponse),
    }
    let peers = match root.get_mut("Peer").map(Value::take) {
        Some(Value::Object(peers)) => peers,
        // The daemon only allocates the map once a peer exists.
        Some(Value::Null) => PeerMap::new(),
        _ => return Err(TailscaleLoadError::InvalidResponse),
    };
    Ok((root, peers))
}

/// `DNSName` is populated even when MagicDNS is off and cannot resolve it.
fn magic_dns_enabled(root: &Value) -> bool {
    root.get("CurrentTailnet")
        .and_then(|tailnet| tailnet.get("MagicDNSEnabled"))
        .and_then(Value::as_bool)
        != Some(false)
}

fn is_mullvad_exit_node(dns_address: &str) -> bool {
    dns_address
        .to_ascii_lowercase()
        .ends_with(MULLVAD_DNS_SUFFIX)
}

fn parse_tailnet_hosts(json: &str) -> Result<TailnetHosts, TailscaleLoadError> {
    let (root, peers) = parse_running_status(json)?;
    let magic_dns = magic_dns_enabled(&root);
    let suffix = root
        .get("CurrentTailnet")
        .and_then(|tailnet| tailnet.get("MagicDNSSuffix"))
        .or_else(|| root.get("MagicDNSSuffix"))
        .and_then(Value::as_str)
        .map(|suffix| suffix.trim_matches('.').to_ascii_lowercase())
        .filter(|suffix| !suffix.is_empty());

    let mut hosts = TailnetHosts::default();
    for node in peers.values().chain(root.get("Self")) {
        if node.get("ShareeNode").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let dns_address = node
            .get("DNSName")
            .and_then(Value::as_str)
            .map(|name| name.trim().trim_end_matches('.').to_ascii_lowercase())
            .unwrap_or_default();
        if is_mullvad_exit_node(&dns_address) {
            continue;
        }
        // Keep the DNS name even with MagicDNS off: a profile saved earlier
        // still names this device.
        hosts.insert(&dns_address);
        // Only devices of the current tailnet answer to their short name.
        if magic_dns
            && let Some(suffix) = &suffix
            && let Some((label, domain)) = dns_address.split_once('.')
            && domain == suffix
        {
            hosts.insert(label);
        }
        if let Some(ips) = node.get("TailscaleIPs").and_then(Value::as_array) {
            for ip in ips.iter().filter_map(Value::as_str) {
                if IpAddr::from_str(ip).is_ok() {
                    hosts.insert(ip);
                }
            }
        }
    }
    Ok(hosts)
}

/// Parse `tailscale status --json` into selectable online tailnet nodes.
pub fn parse_tailscale_status(json: &str) -> Result<Vec<TailscaleNode>, TailscaleLoadError> {
    let (root, peers) = parse_running_status(json)?;
    let magic_dns_enabled = magic_dns_enabled(&root);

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
        // Sharee nodes (including Funnel ingress) can only reach this device.
        if peer.get("ShareeNode").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let public_key = peer.get("PublicKey").and_then(Value::as_str);
        let peer_ips: Vec<&str> = peer
            .get("TailscaleIPs")
            .and_then(Value::as_array)
            .map(|ips| {
                ips.iter()
                    .filter_map(Value::as_str)
                    .filter(|ip| is_safe_tailscale_field(ip))
                    .collect()
            })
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
        if let Some(name) = dns_name
            && !is_safe_tailscale_field(name)
        {
            continue;
        }
        let dns_address = dns_name.map(|name| name.strip_suffix('.').unwrap_or(name));
        if dns_address.is_some_and(is_mullvad_exit_node) {
            continue;
        }
        let raw_host_name = peer
            .get("HostName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if let Some(name) = raw_host_name
            && !is_safe_tailscale_field(name)
        {
            continue;
        }

        let address = match dns_address.filter(|_| magic_dns_enabled) {
            Some(name) => Some(name.to_string()),
            None => {
                let mut ipv4 = None;
                let mut ipv6 = None;
                for ip in &peer_ips {
                    let Ok(parsed) = IpAddr::from_str(ip) else {
                        continue;
                    };
                    match parsed {
                        IpAddr::V4(_) if ipv4.is_none() => ipv4 = Some((*ip).to_string()),
                        IpAddr::V6(_) if ipv6.is_none() => ipv6 = Some((*ip).to_string()),
                        _ => {}
                    }
                }
                ipv4.or(ipv6)
            }
        };
        let Some(address) = address else {
            continue;
        };
        if !seen_addresses.insert(address.clone()) {
            continue;
        }

        let host_name = raw_host_name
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
        (left.host_name.to_lowercase(), left.address.as_str())
            .cmp(&(right.host_name.to_lowercase(), right.address.as_str()))
    });
    Ok(nodes)
}

#[cfg(test)]
mod tests {
    use super::{
        CommandAttemptError, load_tailscale_nodes_from, parse_tailnet_hosts,
        parse_tailscale_status, run_command_with_timeout,
    };
    use macsftp_core::{TailscaleLoadError, TailscaleNode};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    const STATUS_JSON: &str = r#"{
        "BackendState": "Running",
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
                "ShareeNode": true,
                "Online": true,
                "HostName": "funnel-ingress-node",
                "DNSName": "",
                "TailscaleIPs": ["fd7a:115c:a1e0::1"]
            },
            "ingress2": {
                "PublicKey": "ingress2",
                "ShareeNode": true,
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
    fn parses_online_peers_excluding_self_offline_and_sharee_nodes() {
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
    fn prefers_ipv4_and_falls_back_to_ipv6_when_dns_name_is_absent() {
        let json = r#"{
            "BackendState": "Running",
            "Self": { "PublicKey": "self", "TailscaleIPs": ["100.1.1.1"] },
            "Peer": {
                "dual": {
                    "PublicKey": "dual",
                    "Online": true,
                    "HostName": "dual-stack",
                    "DNSName": "",
                    "TailscaleIPs": ["fd7a:115c:a1e0::9", "100.9.9.9"]
                },
                "v6only": {
                    "PublicKey": "v6only",
                    "Online": true,
                    "HostName": "v6-node",
                    "DNSName": "",
                    "TailscaleIPs": ["not-an-ip", "fd7a:115c:a1e0::10"]
                }
            }
        }"#;
        let nodes = parse_tailscale_status(json).expect("fixture should parse");
        assert_eq!(
            nodes,
            vec![
                TailscaleNode {
                    host_name: "dual-stack".to_string(),
                    address: "100.9.9.9".to_string(),
                },
                TailscaleNode {
                    host_name: "v6-node".to_string(),
                    address: "fd7a:115c:a1e0::10".to_string(),
                },
            ]
        );
    }

    #[test]
    fn rejects_peers_with_bidi_or_control_characters() {
        let json = r#"{
            "BackendState": "Running",
            "Self": { "PublicKey": "self", "TailscaleIPs": ["100.1.1.1"] },
            "Peer": {
                "badhost": {
                    "PublicKey": "badhost",
                    "Online": true,
                    "HostName": "prod\u202ebox",
                    "DNSName": "badhost.tail.ts.net.",
                    "TailscaleIPs": ["100.2.2.2"]
                },
                "baddns": {
                    "PublicKey": "baddns",
                    "Online": true,
                    "HostName": "clean",
                    "DNSName": "evil\n.tail.ts.net.",
                    "TailscaleIPs": ["100.3.3.3"]
                },
                "nulldns": {
                    "PublicKey": "nulldns",
                    "Online": true,
                    "HostName": "nullbox",
                    "DNSName": "null\u0000.tail.ts.net.",
                    "TailscaleIPs": ["100.4.4.4"]
                },
                "badip": {
                    "PublicKey": "badip",
                    "Online": true,
                    "HostName": "badip",
                    "DNSName": "",
                    "TailscaleIPs": ["100.5.5.5\u200e"]
                },
                "good": {
                    "PublicKey": "good",
                    "Online": true,
                    "HostName": "good",
                    "DNSName": "good.tail.ts.net.",
                    "TailscaleIPs": ["100.6.6.6"]
                }
            }
        }"#;
        let nodes = parse_tailscale_status(json).expect("fixture should parse");
        assert_eq!(
            nodes,
            vec![TailscaleNode {
                host_name: "good".to_string(),
                address: "good.tail.ts.net".to_string(),
            }]
        );
    }

    #[test]
    fn excludes_mullvad_exit_nodes() {
        let json = r#"{
            "BackendState": "Running",
            "Peer": {
                "mullvad": {
                    "PublicKey": "mullvad",
                    "Online": true,
                    "ExitNodeOption": true,
                    "HostName": "se-sto-wg-001",
                    "DNSName": "se-sto-wg-001.mullvad.ts.net.",
                    "TailscaleIPs": ["100.7.7.7"]
                },
                "ownexit": {
                    "PublicKey": "ownexit",
                    "Online": true,
                    "ExitNodeOption": true,
                    "HostName": "router",
                    "DNSName": "router.tail.ts.net.",
                    "TailscaleIPs": ["100.8.8.8"]
                }
            }
        }"#;
        assert_eq!(
            parse_tailscale_status(json).expect("fixture should parse"),
            vec![TailscaleNode {
                host_name: "router".to_string(),
                address: "router.tail.ts.net".to_string(),
            }]
        );
    }

    #[test]
    fn uses_ip_address_when_magic_dns_is_disabled() {
        let json = r#"{
            "BackendState": "Running",
            "CurrentTailnet": { "MagicDNSEnabled": false },
            "Peer": {
                "rex": {
                    "PublicKey": "rex",
                    "Online": true,
                    "HostName": "",
                    "DNSName": "rex.tail.ts.net.",
                    "TailscaleIPs": ["fd7a:115c:a1e0::9", "100.9.9.9"]
                }
            }
        }"#;
        assert_eq!(
            parse_tailscale_status(json).expect("fixture should parse"),
            vec![TailscaleNode {
                host_name: "rex".to_string(),
                address: "100.9.9.9".to_string(),
            }]
        );
    }

    #[test]
    fn null_peer_map_means_no_devices() {
        assert_eq!(
            parse_tailscale_status(r#"{ "BackendState": "Running", "Peer": null }"#),
            Ok(Vec::new())
        );
    }

    #[test]
    fn reports_backend_states_that_cannot_list_devices() {
        for (state, expected) in [
            ("Stopped", TailscaleLoadError::NotRunning),
            ("NoState", TailscaleLoadError::NotRunning),
            ("NeedsLogin", TailscaleLoadError::NeedsLogin),
            ("NeedsMachineAuth", TailscaleLoadError::NeedsApproval),
        ] {
            let json = format!(r#"{{ "BackendState": "{state}", "Peer": null }}"#);
            assert_eq!(parse_tailscale_status(&json), Err(expected), "{state}");
        }
    }

    #[test]
    fn tailnet_hosts_cover_offline_devices_and_short_names() {
        let status = |magic_dns: bool| {
            format!(
                r#"{{
                "BackendState": "Running",
                "CurrentTailnet": {{ "MagicDNSEnabled": {magic_dns}, "MagicDNSSuffix": "tail.ts.net" }},
                "Self": {{ "DNSName": "mac.tail.ts.net.", "TailscaleIPs": ["100.64.0.1"] }},
                "Peer": {{
                    "off": {{ "Online": false, "DNSName": "nas.tail.ts.net.", "TailscaleIPs": ["100.64.0.2"] }},
                    "shared": {{ "Online": true, "DNSName": "box.other.ts.net.", "TailscaleIPs": ["100.64.0.3"] }},
                    "sharee": {{ "ShareeNode": true, "DNSName": "", "TailscaleIPs": ["fd7a:115c:a1e0::9"] }}
                }}
            }}"#
            )
        };
        let hosts = parse_tailnet_hosts(&status(true)).expect("fixture should parse");
        for host in [
            "mac",
            "nas",
            "nas.tail.ts.net",
            "100.64.0.2",
            "box.other.ts.net",
        ] {
            assert!(hosts.contains(host), "{host}");
        }
        for host in ["box", "fd7a:115c:a1e0::9", "100.64.9.9"] {
            assert!(!hosts.contains(host), "{host}");
        }
        let hosts = parse_tailnet_hosts(&status(false)).expect("fixture should parse");
        assert!(!hosts.contains("nas"));
        assert!(hosts.contains("100.64.0.2"));
    }

    #[test]
    fn times_out_and_kills_slow_command() {
        let start = Instant::now();
        let result = run_command_with_timeout("/bin/sleep", &["5"], Duration::from_millis(100));
        assert_eq!(result.err(), Some(CommandAttemptError::Failed));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "slow command must be terminated promptly on timeout"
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
        assert_eq!(
            parse_tailscale_status(r#"{ "BackendState": "Running", "Peer": [] }"#),
            Err(TailscaleLoadError::InvalidResponse)
        );
    }

    struct FakeClis(PathBuf);

    impl FakeClis {
        fn new(label: &str) -> Self {
            let directory = std::env::temp_dir()
                .join(format!("macsftp-tailscale-{label}-{}", std::process::id()));
            std::fs::create_dir_all(&directory).expect("fake CLI directory should be created");
            Self(directory)
        }

        fn add(&self, name: &str, body: &str) -> String {
            let path = self.0.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n"))
                .expect("fake CLI should be written");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("fake CLI should be executable");
            path.to_string_lossy().into_owned()
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for FakeClis {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(self.path()) {
                eprintln!("could not remove fake CLI directory: {error}");
            }
        }
    }

    const RUNNING_CLI: &str = r#"echo '{"BackendState":"Running","Peer":null}'"#;
    const SIGNED_OUT_CLI: &str = r#"echo '{"BackendState":"NeedsLogin","Peer":null}'"#;

    #[test]
    fn falls_back_to_absolute_cli_candidates() {
        let clis = FakeClis::new("missing");
        let running = clis.add("running", RUNNING_CLI);
        assert_eq!(
            load_tailscale_nodes_from(&["macsftp-missing-tailscale-binary", &running]),
            Ok(Vec::new())
        );
        assert_eq!(
            load_tailscale_nodes_from(&["macsftp-missing-tailscale-binary"]),
            Err(TailscaleLoadError::NotInstalled)
        );
    }

    #[test]
    fn falls_back_past_unusable_cli_candidates() {
        let clis = FakeClis::new("unusable");
        let failing = clis.add("failing", "exit 1");
        let garbled = clis.add("garbled", "echo 'not json'");
        let signed_out = clis.add("signed-out", SIGNED_OUT_CLI);
        let running = clis.add("running", RUNNING_CLI);
        assert_eq!(
            load_tailscale_nodes_from(&[&failing, &garbled, &signed_out, &running]),
            Ok(Vec::new())
        );
        assert_eq!(
            load_tailscale_nodes_from(&[&signed_out, &failing, &garbled]),
            Err(TailscaleLoadError::NeedsLogin)
        );
        assert_eq!(
            load_tailscale_nodes_from(&[&failing]),
            Err(TailscaleLoadError::CommandFailed)
        );
    }

    #[test]
    fn forces_cli_mode_for_the_app_bundle_binary() {
        let clis = FakeClis::new("cli-mode");
        let bundle = clis.add(
            "Tailscale",
            &format!(
                r#"if [ "$TAILSCALE_BE_CLI" = 1 ] && [ "$*" = "status --json" ]; then {RUNNING_CLI}; else echo 'The Tailscale GUI failed to start'; fi"#
            ),
        );
        assert_eq!(load_tailscale_nodes_from(&[&bundle]), Ok(Vec::new()));
    }
}
