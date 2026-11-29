use std::collections::HashSet;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use macsftp_core::{LocalPath, SshConfigHostEntry, SshConfigLoadError};
use ssh2_config::{ParseRule, SshConfig};

/// Load and parse `~/.ssh/config` from the current user's home directory.
///
/// Missing config files are not an error and return an empty list.
pub fn load_default_ssh_config() -> Result<Vec<SshConfigHostEntry>, SshConfigLoadError> {
    let home_dir = std::env::var("HOME")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or(SshConfigLoadError::HomeDirectoryUnavailable)?;
    load_ssh_config_for_home(Path::new(&home_dir))
}

/// Load and parse `<home_dir>/.ssh/config`.
pub fn load_ssh_config_for_home(
    home_dir: &Path,
) -> Result<Vec<SshConfigHostEntry>, SshConfigLoadError> {
    let config_path = home_dir.join(".ssh").join("config");
    let file = match File::open(&config_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(SshConfigLoadError::ReadFailed {
                detail: error.kind().to_string(),
            });
        }
    };
    let mut reader = BufReader::new(file);
    parse_ssh_config_reader(&mut reader, home_dir)
}

/// Parse an OpenSSH config stream using `home_dir` for `~` expansion.
pub fn parse_ssh_config_reader(
    reader: &mut impl std::io::BufRead,
    home_dir: &Path,
) -> Result<Vec<SshConfigHostEntry>, SshConfigLoadError> {
    let config = SshConfig::default()
        .parse(
            reader,
            ParseRule::ALLOW_UNKNOWN_FIELDS | ParseRule::ALLOW_UNSUPPORTED_FIELDS,
        )
        .map_err(|error| SshConfigLoadError::ParseFailed {
            detail: error.to_string(),
        })?;

    Ok(extract_concrete_hosts(&config, home_dir))
}

fn extract_concrete_hosts(config: &SshConfig, home_dir: &Path) -> Vec<SshConfigHostEntry> {
    let mut seen_aliases = HashSet::new();
    let mut entries = Vec::new();

    for host in config.get_hosts() {
        for clause in &host.pattern {
            let alias = clause.pattern.trim();
            if clause.negated || is_wildcard_pattern(alias) || alias.is_empty() {
                continue;
            }
            if !seen_aliases.insert(alias.to_string()) {
                continue;
            }

            let params = config.query(alias);
            let host_name = params
                .host_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| expand_hostname_tokens(value, alias))
                .unwrap_or_else(|| alias.to_string());

            let port = params.port.unwrap_or(22);
            let username = params
                .user
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);

            let identity_file = select_identity_file(params.identity_file.as_deref(), home_dir);

            let identity_agent = extract_identity_agent(&params.unsupported_fields, home_dir);

            entries.push(SshConfigHostEntry {
                alias: alias.to_string(),
                host_name,
                port,
                username,
                identity_file,
                identity_agent,
            });
        }
    }

    entries
}

fn expand_hostname_tokens(raw: &str, alias: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.next() {
                Some('%') => output.push('%'),
                Some('h') => output.push_str(alias),
                Some(other) => {
                    output.push('%');
                    output.push(other);
                }
                None => output.push('%'),
            }
        } else {
            output.push(ch);
        }
    }
    output
}

fn select_identity_file(
    paths: Option<&[std::path::PathBuf]>,
    home_dir: &Path,
) -> Option<LocalPath> {
    let paths = paths?;
    let candidates: Vec<String> = paths
        .iter()
        .filter_map(|path| {
            let raw = path.to_string_lossy();
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                None
            } else {
                Some(expand_tilde(trimmed, home_dir))
            }
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    if let Some(existing) = candidates
        .iter()
        .find(|candidate| Path::new(candidate).exists())
    {
        return Some(LocalPath::new(existing.clone()));
    }
    candidates.into_iter().next().map(LocalPath::new)
}

fn is_wildcard_pattern(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?')
}

fn extract_identity_agent(
    unsupported_fields: &std::collections::HashMap<String, Vec<String>>,
    home_dir: &Path,
) -> Option<LocalPath> {
    let values = unsupported_fields.iter().find_map(|(key, values)| {
        if key.eq_ignore_ascii_case("identityagent") {
            Some(values)
        } else {
            None
        }
    })?;

    let raw = values.first()?.trim();
    if raw.is_empty()
        || raw.eq_ignore_ascii_case("none")
        || raw == "SSH_AUTH_SOCK"
        || raw == "$SSH_AUTH_SOCK"
        || raw == "${SSH_AUTH_SOCK}"
    {
        return None;
    }

    Some(LocalPath::new(expand_tilde(raw, home_dir)))
}

fn expand_tilde(raw: &str, home_dir: &Path) -> String {
    let home = home_dir.to_string_lossy();
    let trimmed_home = home.trim_end_matches('/');
    if raw == "~" {
        return trimmed_home.to_string();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return format!("{trimmed_home}/{rest}");
    }
    raw.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parses_concrete_hosts_and_merges_wildcard_defaults() {
        let config = r#"
Host prod
    HostName 10.0.1.50
    User deploy
    Port 2222
    IdentityFile ~/.ssh/id_prod

Host staging
    HostName staging.example.com
    IdentityAgent "~/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock"

Host *
    User fallback_user
    Port 2200
    IdentityFile ~/.ssh/id_default
"#;
        let home = Path::new("/Users/tester");
        let expected_system_home = std::env::var("HOME").ok();
        let mut cursor = Cursor::new(config.as_bytes());
        let entries = parse_ssh_config_reader(&mut cursor, home).expect("parse ssh config");

        assert_eq!(entries.len(), 2);

        assert_eq!(entries[0].alias, "prod");
        assert_eq!(entries[0].host_name, "10.0.1.50");
        assert_eq!(entries[0].port, 2222);
        assert_eq!(entries[0].username.as_deref(), Some("deploy"));
        if let Some(sys_home) = &expected_system_home {
            assert_eq!(
                entries[0].identity_file,
                Some(LocalPath::new(format!(
                    "{}/.ssh/id_prod",
                    sys_home.trim_end_matches('/')
                )))
            );
        } else {
            assert!(entries[0].identity_file.is_some());
        }
        assert_eq!(entries[0].identity_agent, None);

        assert_eq!(entries[1].alias, "staging");
        assert_eq!(entries[1].host_name, "staging.example.com");
        assert_eq!(entries[1].port, 2200);
        assert_eq!(entries[1].username.as_deref(), Some("fallback_user"));
        if let Some(sys_home) = &expected_system_home {
            assert_eq!(
                entries[1].identity_file,
                Some(LocalPath::new(format!(
                    "{}/.ssh/id_default",
                    sys_home.trim_end_matches('/')
                )))
            );
        } else {
            assert!(entries[1].identity_file.is_some());
        }
        assert_eq!(
            entries[1].identity_agent,
            Some(LocalPath::new(
                "/Users/tester/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock"
            ))
        );
    }

    #[test]
    fn skips_wildcard_and_negated_patterns_and_deduplicates_aliases() {
        let config = "\
Host web-1 *.internal !bastion
    HostName 192.168.1.10

Host web-1
    User second_ignored
";
        let home = Path::new("/Users/tester");
        let mut cursor = Cursor::new(config.as_bytes());
        let entries = parse_ssh_config_reader(&mut cursor, home).expect("parse ssh config");

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].alias, "web-1");
        assert_eq!(entries[0].host_name, "192.168.1.10");
        assert_eq!(entries[0].port, 22);
    }

    #[test]
    fn ignores_unknown_and_unsupported_directives_and_missing_file() {
        let missing_home = std::env::temp_dir().join(format!(
            "macsftp-ssh-config-missing-{}-{}",
            std::process::id(),
            "test"
        ));
        let missing = load_ssh_config_for_home(&missing_home).expect("missing file returns empty");
        assert!(missing.is_empty());

        let config = "\
Host dev
    HostName %h.dev.local
    IdentityAgent SSH_AUTH_SOCK
    SomeCustomVendorDirective yes

Host escaped
    HostName %%h.%h.example.com
    IdentityAgent ${SSH_AUTH_SOCK}
";
        let home = Path::new("/Users/tester");
        let mut cursor = Cursor::new(config.as_bytes());
        let entries = parse_ssh_config_reader(&mut cursor, home).expect("parse with unknown field");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].host_name, "dev.dev.local");
        assert_eq!(entries[0].identity_agent, None);
        assert_eq!(entries[1].host_name, "%h.escaped.example.com");
        assert_eq!(entries[1].identity_agent, None);
    }
}
