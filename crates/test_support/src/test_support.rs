use std::io::Read;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MAX_BIND_ATTEMPTS: usize = 5;
const READY_TIMEOUT: Duration = Duration::from_secs(5);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(50);
const BANNER_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// A real OpenSSH server for SFTP integration tests.
///
/// Runs the local `/usr/sbin/sshd` as the current user on a loopback
/// port with generated host and client keys. This covers the full
/// handshake, host key verification, and public key authentication.
/// Password authentication is disabled (a non-root sshd cannot verify
/// passwords), so password tests can only assert the rejection path;
/// the full password matrix needs the Docker fixture in CI (current architecture §14).
///
/// `spawn()` returns `None` (with an explanatory message on stderr) when sshd
/// or ssh-keygen is unavailable. When `MACSFTP_REQUIRE_SSHD=1`, used by CI,
/// fixture unavailability is a hard failure instead of a silent skip.
pub struct SshTestServer {
    child: Child,
    pub port: u16,
    pub username: String,
    /// Directory holding all generated fixture files.
    pub fixture_dir: PathBuf,
    /// Unencrypted ed25519 client key accepted by the server.
    pub client_key_path: PathBuf,
    /// Unencrypted 2048-bit RSA client key accepted by the server.
    pub client_rsa_key_path: PathBuf,
    /// Encrypted RSA key with [`Self::ENCRYPTED_KEY_PASSPHRASE`].
    pub encrypted_rsa_key_path: PathBuf,
    /// Same key type, encrypted with [`Self::ENCRYPTED_KEY_PASSPHRASE`].
    /// Not in authorized_keys — only for key-loading tests.
    pub encrypted_key_path: PathBuf,
    /// The server's public host key in OpenSSH format.
    pub host_public_key: String,
}

static FIXTURE_COUNTER: AtomicU64 = AtomicU64::new(0);

impl SshTestServer {
    pub const ENCRYPTED_KEY_PASSPHRASE: &'static str = "macsftp-test-passphrase";

    pub fn spawn() -> Option<Self> {
        let sshd = PathBuf::from("/usr/sbin/sshd");
        if !sshd.exists() {
            return Self::unavailable("/usr/sbin/sshd not available");
        }
        let username = match std::env::var("USER") {
            Ok(user) if !user.is_empty() => user,
            _ => return Self::unavailable("USER not set"),
        };

        let fixture_id = FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let fixture_dir =
            std::env::temp_dir().join(format!("macsftp-sshd-{}-{fixture_id}", std::process::id()));
        if let Err(error) = std::fs::create_dir_all(&fixture_dir) {
            return Self::unavailable(format!("cannot create fixture dir: {error}"));
        }

        let host_key_path = fixture_dir.join("host_ed25519");
        let client_key_path = fixture_dir.join("client_ed25519");
        let client_rsa_key_path = fixture_dir.join("client_rsa");
        let encrypted_rsa_key_path = fixture_dir.join("client_encrypted_rsa");
        let encrypted_key_path = fixture_dir.join("client_encrypted_ed25519");
        if !generate_key(&host_key_path, "")
            || !generate_key(&client_key_path, "")
            || !generate_rsa_key(&client_rsa_key_path, "")
            || !generate_rsa_key(&encrypted_rsa_key_path, Self::ENCRYPTED_KEY_PASSPHRASE)
            || !generate_key(&encrypted_key_path, Self::ENCRYPTED_KEY_PASSPHRASE)
        {
            return Self::unavailable("ssh-keygen failed");
        }

        let client_public = match std::fs::read_to_string(client_key_path.with_extension("pub")) {
            Ok(content) => content,
            Err(error) => return Self::unavailable(format!("cannot read client key: {error}")),
        };
        let client_rsa_public =
            match std::fs::read_to_string(client_rsa_key_path.with_extension("pub")) {
                Ok(content) => content,
                Err(error) => {
                    return Self::unavailable(format!("cannot read RSA client key: {error}"));
                }
            };
        let encrypted_rsa_public =
            match std::fs::read_to_string(encrypted_rsa_key_path.with_extension("pub")) {
                Ok(content) => content,
                Err(error) => {
                    return Self::unavailable(format!(
                        "cannot read encrypted RSA client key: {error}"
                    ));
                }
            };
        let host_public_key = match std::fs::read_to_string(host_key_path.with_extension("pub")) {
            Ok(content) => content.trim().to_string(),
            Err(error) => return Self::unavailable(format!("cannot read host key: {error}")),
        };

        let authorized_keys_path = fixture_dir.join("authorized_keys");
        if let Err(error) = std::fs::write(
            &authorized_keys_path,
            format!("{client_public}{client_rsa_public}{encrypted_rsa_public}"),
        ) {
            return Self::unavailable(format!("cannot write authorized_keys: {error}"));
        }

        let sshd_config_path = fixture_dir.join("sshd_config");
        let sshd_log_path = fixture_dir.join("sshd.log");
        let pid_file_path = fixture_dir.join("sshd.pid");

        for attempt in 1..=MAX_BIND_ATTEMPTS {
            let port = match free_loopback_port() {
                Some(port) => port,
                None => {
                    let _ = std::fs::remove_dir_all(&fixture_dir);
                    return Self::unavailable(format!(
                        "no free loopback port (attempt {attempt}/{MAX_BIND_ATTEMPTS})"
                    ));
                }
            };

            let sshd_config = format!(
                "Port {port}\n\
                 ListenAddress 127.0.0.1\n\
                 HostKey {host_key}\n\
                 PidFile {pid_file}\n\
                 AuthorizedKeysFile {authorized_keys}\n\
                 PubkeyAuthentication yes\n\
                 PasswordAuthentication no\n\
                 KbdInteractiveAuthentication no\n\
                 UsePAM no\n\
                 StrictModes no\n\
                 Subsystem sftp internal-sftp\n\
                 LogLevel ERROR\n",
                host_key = host_key_path.display(),
                pid_file = pid_file_path.display(),
                authorized_keys = authorized_keys_path.display(),
            );
            if let Err(error) = std::fs::write(&sshd_config_path, sshd_config) {
                let _ = std::fs::remove_dir_all(&fixture_dir);
                return Self::unavailable(format!("cannot write sshd_config: {error}"));
            }
            let _ = std::fs::remove_file(&sshd_log_path);

            let mut child = match Command::new(&sshd)
                .arg("-D")
                .arg("-f")
                .arg(&sshd_config_path)
                .arg("-E")
                .arg(&sshd_log_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(error) => {
                    let _ = std::fs::remove_dir_all(&fixture_dir);
                    return Self::unavailable(format!(
                        "cannot start sshd on 127.0.0.1:{port} (attempt {attempt}/{MAX_BIND_ATTEMPTS}): {error}"
                    ));
                }
            };

            match wait_until_ready(&mut child, port, READY_TIMEOUT) {
                ReadyOutcome::Ready => {
                    return Some(Self {
                        child,
                        port,
                        username,
                        fixture_dir,
                        client_key_path,
                        client_rsa_key_path,
                        encrypted_rsa_key_path,
                        encrypted_key_path,
                        host_public_key,
                    });
                }
                outcome => {
                    if matches!(outcome, ReadyOutcome::TimedOut) {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    let log = std::fs::read_to_string(&sshd_log_path).unwrap_or_default();
                    let is_bind_conflict = matches!(outcome, ReadyOutcome::Exited(_))
                        && sshd_log_indicates_bind_failure(&log);
                    if is_bind_conflict && attempt < MAX_BIND_ATTEMPTS {
                        eprintln!(
                            "WARN: SshTestServer bind conflict on 127.0.0.1:{port} (attempt {attempt}/{MAX_BIND_ATTEMPTS}); retrying with a new port"
                        );
                        continue;
                    }
                    let diagnostic = format_startup_diagnostic(
                        attempt,
                        MAX_BIND_ATTEMPTS,
                        port,
                        outcome,
                        READY_TIMEOUT,
                        &log,
                    );
                    let _ = std::fs::remove_dir_all(&fixture_dir);
                    return Self::unavailable(diagnostic);
                }
            }
        }

        let _ = std::fs::remove_dir_all(&fixture_dir);
        Self::unavailable(format!(
            "sshd exhausted {MAX_BIND_ATTEMPTS} bind attempts without becoming ready"
        ))
    }

    fn unavailable(reason: impl std::fmt::Display) -> Option<Self> {
        let message = format!("SFTP integration fixture unavailable: {reason}");
        if integration_tests_required(std::env::var_os("MACSFTP_REQUIRE_SSHD").as_deref()) {
            panic!("{message}; CI requires the real sshd integration suite");
        }
        eprintln!("SFTP integration tests skipped: {reason}");
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadyOutcome {
    Ready,
    Exited(ExitStatus),
    TimedOut,
}

fn wait_until_ready(child: &mut Child, port: u16, timeout: Duration) -> ReadyOutcome {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return ReadyOutcome::Exited(status);
        }
        if probe_ssh_banner(port) {
            // Confirm our sshd child is still alive so a banner from another
            // process that stole the port cannot pass as our fixture.
            match child.try_wait() {
                Ok(None) => return ReadyOutcome::Ready,
                Ok(Some(status)) => return ReadyOutcome::Exited(status),
                Err(_) => return ReadyOutcome::Ready,
            }
        }
        std::thread::sleep(READY_POLL_INTERVAL);
    }
    if let Ok(Some(status)) = child.try_wait() {
        return ReadyOutcome::Exited(status);
    }
    ReadyOutcome::TimedOut
}

fn probe_ssh_banner(port: u16) -> bool {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, BANNER_PROBE_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(BANNER_PROBE_TIMEOUT));
    let mut prefix = [0_u8; 4];
    stream.read_exact(&mut prefix).is_ok() && &prefix == b"SSH-"
}

fn sshd_log_indicates_bind_failure(log: &str) -> bool {
    let lower = log.to_ascii_lowercase();
    lower.contains("address already in use")
        || lower.contains("cannot bind any address")
        || lower.contains("bind to port")
}

fn format_startup_diagnostic(
    attempt: usize,
    max_attempts: usize,
    port: u16,
    outcome: ReadyOutcome,
    timeout: Duration,
    log: &str,
) -> String {
    let detail = match outcome {
        ReadyOutcome::Ready => "ready".to_string(),
        ReadyOutcome::Exited(status) => format!("sshd exited early ({status})"),
        ReadyOutcome::TimedOut => format!(
            "sshd did not serve an SSH banner within {}ms",
            timeout.as_millis()
        ),
    };
    let trimmed = log.trim();
    let log_excerpt = if trimmed.is_empty() {
        "<empty sshd.log>"
    } else {
        trimmed
    };
    format!(
        "{detail} on 127.0.0.1:{port} (attempt {attempt}/{max_attempts}).\nsshd.log:\n{log_excerpt}"
    )
}

fn integration_tests_required(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| {
        let value = value.to_string_lossy();
        value == "1" || value.eq_ignore_ascii_case("true")
    })
}

impl Drop for SshTestServer {
    fn drop(&mut self) {
        // Best-effort teardown; a leaked loopback sshd dies with the
        // test process group anyway.
        if self.child.kill().is_ok() {
            match self.child.wait() {
                Ok(_status) => {}
                Err(error) => eprintln!("WARN: sshd fixture wait failed: {error}"),
            }
        }
        if let Err(error) = std::fs::remove_dir_all(&self.fixture_dir) {
            eprintln!("WARN: sshd fixture cleanup failed: {error}");
        }
    }
}

fn generate_key(path: &std::path::Path, passphrase: &str) -> bool {
    Command::new("/usr/bin/ssh-keygen")
        .arg("-q")
        .arg("-t")
        .arg("ed25519")
        .arg("-N")
        .arg(passphrase)
        .arg("-f")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn generate_rsa_key(path: &std::path::Path, passphrase: &str) -> bool {
    Command::new("/usr/bin/ssh-keygen")
        .arg("-q")
        .arg("-t")
        .arg("rsa")
        .arg("-b")
        .arg("2048")
        .arg("-N")
        .arg(passphrase)
        .arg("-f")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Grab a free loopback port. Racy between drop and sshd bind, but
/// good enough for tests.
fn free_loopback_port() -> Option<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
    listener.local_addr().ok().map(|address| address.port())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::io::Write;
    use std::net::TcpListener;
    use std::time::Duration;

    use super::{
        ReadyOutcome, format_startup_diagnostic, integration_tests_required, probe_ssh_banner,
        sshd_log_indicates_bind_failure,
    };

    #[test]
    fn integration_requirement_accepts_only_explicit_truthy_values() {
        assert!(integration_tests_required(Some(OsStr::new("1"))));
        assert!(integration_tests_required(Some(OsStr::new("TRUE"))));
        assert!(!integration_tests_required(Some(OsStr::new("0"))));
        assert!(!integration_tests_required(None));
    }

    #[test]
    fn bind_failure_detection_matches_openssh_errors_only() {
        assert!(sshd_log_indicates_bind_failure(
            "Bind to port 49202 on 127.0.0.1 failed: Address already in use.\nCannot bind any address."
        ));
        assert!(sshd_log_indicates_bind_failure(
            "error: Bind to port 2222 on 127.0.0.1 failed."
        ));
        assert!(!sshd_log_indicates_bind_failure(
            "/tmp/sshd_config: line 4: Bad configuration option: Foo"
        ));
        assert!(!sshd_log_indicates_bind_failure(""));
    }

    #[test]
    fn probe_ssh_banner_distinguishes_ssh_from_non_ssh_listeners() {
        let ssh_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ssh mock");
        let ssh_port = ssh_listener.local_addr().expect("addr").port();
        let ssh_handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = ssh_listener.accept() {
                let _ = stream.write_all(b"SSH-2.0-OpenSSH_9.9\r\n");
            }
        });
        assert!(probe_ssh_banner(ssh_port));
        let _ = ssh_handle.join();

        let http_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind http mock");
        let http_port = http_listener.local_addr().expect("addr").port();
        let http_handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = http_listener.accept() {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n");
            }
        });
        assert!(!probe_ssh_banner(http_port));
        let _ = http_handle.join();
    }

    #[test]
    fn startup_diagnostic_includes_port_attempt_and_log_excerpt() {
        let message = format_startup_diagnostic(
            2,
            5,
            49202,
            ReadyOutcome::TimedOut,
            Duration::from_secs(5),
            "",
        );
        assert!(message.contains("127.0.0.1:49202"));
        assert!(message.contains("attempt 2/5"));
        assert!(message.contains("5000ms"));
        assert!(message.contains("<empty sshd.log>"));

        let with_log = format_startup_diagnostic(
            5,
            5,
            49202,
            ReadyOutcome::TimedOut,
            Duration::from_secs(5),
            "  Cannot bind any address.  \n",
        );
        assert!(with_log.contains("Cannot bind any address."));
    }
}
