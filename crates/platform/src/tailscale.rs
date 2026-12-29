use std::collections::HashSet;
use std::io::Read;
use std::net::IpAddr;
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant};

use macsftp_core::{TailscaleLoadError, TailscaleNode, is_bidi_or_control};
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

fn run_tailscale_status(candidates: &[&str]) -> Result<std::process::Output, TailscaleLoadError> {
    for program in candidates {
        match run_command_with_timeout(program, &["status", "--json"], TAILSCALE_TIMEOUT) {
            Ok(output) => return Ok(output),
            Err(CommandAttemptError::NotFound) => continue,
            Err(CommandAttemptError::Failed) => return Err(TailscaleLoadError::CommandFailed),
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

        let address = match dns_name {
            Some(name) => Some(name.strip_suffix('.').unwrap_or(name).to_string()),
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
    use super::{
        CommandAttemptError, parse_tailscale_status, run_command_with_timeout,
        run_tailscale_status,
    };
    use macsftp_core::{TailscaleLoadError, TailscaleNode};
    use std::time::{Duration, Instant};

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
    fn parses_online_peers_excluding_self_and_offline_with_ipv6_fallback() {
        let nodes = parse_tailscale_status(STATUS_JSON).expect("fixture should parse");
        assert_eq!(
            nodes,
            vec![
                TailscaleNode {
                    host_name: "funnel-ingress-node".to_string(),
                    address: "fd7a:115c:a1e0::1".to_string(),
                },
                TailscaleNode {
                    host_name: "funnel-ingress-node".to_string(),
                    address: "fd7a:115c:a1e0::2".to_string(),
                },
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
