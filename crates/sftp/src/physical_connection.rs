use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{RSA_PKCS1_SHA256, RSA_PKCS1_SHA512, RsaKeyPair};
use crypto_bigint::{BoxedUint, CheckedSub, NonZero};
use der::asn1::UintRef;
use macsftp_core::{
    AppEvent, AuthCredential, AuthFailure, ConnectionSettings, DisconnectReason, ErrorCode,
    HostKeyMismatch, HostKeyPrompt, KeyboardInteractivePrompt, KeyboardInteractivePromptField,
    KeyboardInteractiveRequestId, RemoteEventScope, RemoteScoped, ResolvedConnectionRoute,
    TabDisconnected, TrustDecision, TrustRequestId, UserFacingError,
};
use pkcs1::RsaPrivateKey as Pkcs1RsaPrivateKey;
use russh::Signer;
use russh::client;
use russh::client::KeyboardInteractiveAuthResponse;
use russh::keys::agent::{AgentIdentity, client::AgentClient};
use russh::keys::ssh_encoding::Encode;
use russh::keys::{PrivateKeyWithHashAlg, load_secret_key};
use ssh_key::{Algorithm, EcdsaCurve, HashAlg};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use zeroize::Zeroizing;

use crate::keyboard_interactive::{
    KeyboardInteractiveRegistry, KeyboardInteractiveRegistryEntry, KeyboardInteractiveResolution,
};
use crate::known_hosts::{HostKeyCheckResult, KnownHostsStore, fingerprint_sha256, key_algorithm};
use crate::session_actor::HostTrustConfig;
use crate::trust::{TrustRegistry, TrustRegistryEntry, TrustResolution};

pub fn lock_store(store: &Mutex<KnownHostsStore>) -> MutexGuard<'_, KnownHostsStore> {
    store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyMismatchDetails {
    pub host: String,
    pub port: u16,
    pub expected_fingerprint_sha256: Option<String>,
    pub actual_fingerprint_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyRejection {
    Mismatch(HostKeyMismatchDetails),
    WeakRsa { rsa_bits: u32 },
    UserRejected,
    PromptTimeout,
    LeaderCancelled,
}

#[derive(Debug, Clone)]
pub enum ConnectFailure {
    HostKeyMismatch(HostKeyMismatchDetails),
    TrustRejected,
    TrustTimeout,
    LeaderCancelled,
    AuthFailed(AuthFailure),
    Connection(UserFacingError),
}

impl ConnectFailure {
    /// Translate a scope-free physical connection failure into the terminal
    /// lifecycle event for one logical waiter.
    ///
    /// Every waiter on a pooled handshake calls this with its own
    /// authoritative `RemoteEventScope`, guaranteeing that no variant is
    /// emitted only to the leader or dropped for secondary waiting tabs.
    pub fn to_app_event(&self, scope: &RemoteEventScope) -> AppEvent {
        match self {
            Self::HostKeyMismatch(details) => {
                host_key_mismatch_event(scope.clone(), details.clone())
            }
            Self::TrustRejected => AppEvent::TabDisconnected(RemoteScoped::new(
                scope.clone(),
                TabDisconnected {
                    reason: DisconnectReason::UserRequested,
                },
            )),
            Self::TrustTimeout => AppEvent::TabDisconnected(RemoteScoped::new(
                scope.clone(),
                TabDisconnected {
                    reason: DisconnectReason::Error(UserFacingError::new(
                        ErrorCode::Unknown,
                        "Trust prompt timed out",
                        "You did not respond to the host key prompt in time.",
                    )),
                },
            )),
            Self::LeaderCancelled => AppEvent::TabDisconnected(RemoteScoped::new(
                scope.clone(),
                TabDisconnected {
                    reason: DisconnectReason::Error(
                        UserFacingError::new(
                            ErrorCode::ChannelClosed,
                            "Connection Interrupted",
                            "The tab handling the sign-in prompt closed before finishing. Try connecting again.",
                        )
                        .with_retryable(true),
                    ),
                },
            )),
            Self::AuthFailed(failure) => {
                AppEvent::AuthFailed(RemoteScoped::new(scope.clone(), failure.clone()))
            }
            Self::Connection(error) => AppEvent::TabDisconnected(RemoteScoped::new(
                scope.clone(),
                TabDisconnected {
                    reason: DisconnectReason::Error(error.clone()),
                },
            )),
        }
    }
}

pub struct ClientHandler {
    pub host: String,
    pub port: u16,
    pub scope: RemoteEventScope,
    pub trust_request_id: TrustRequestId,
    pub known_hosts: Arc<Mutex<KnownHostsStore>>,
    pub trust_config: Arc<HostTrustConfig>,
    pub trust_registry: Arc<TrustRegistry>,
    pub event_tx: flume::Sender<AppEvent>,
    pub rejection: Arc<Mutex<Option<HostKeyRejection>>>,
    pub connection_lost: CancellationToken,
    /// Written before `connection_lost` is cancelled, so actors waking up on
    /// the token can always read the classified cause of the drop.
    pub disconnect_cause: Arc<Mutex<Option<PhysicalDisconnectCause>>>,
    /// Notified when the handler starts waiting for the user to answer the
    /// host-key trust prompt, so the caller can stop counting that wait
    /// against `handshake_timeout`.
    pub trust_prompt_started: Arc<Notify>,
    /// Cancelled when the leader tab that initiated this pooled handshake
    /// closes or reconnects, so prompt waits abort with `LeaderCancelled`
    /// even if cancellation happened before prompt registration.
    pub leader_cancel: CancellationToken,
    /// Set once the key exchange completes with a Tailscale SSH server.
    pub tailscale_ssh: Arc<AtomicBool>,
}

impl ClientHandler {
    pub fn record_rejection(&self, rejection: HostKeyRejection) {
        *self
            .rejection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(rejection);
    }
}

/// One handshake phase either finished, failed, or exceeded its bound.
///
/// `TimedOut` is the security-relevant case: a peer that completes the TCP
/// handshake and then stops sending would otherwise leave the client waiting
/// forever, pinning a pooled `Connecting` entry and its Tokio task for the
/// life of the process.
enum HandshakePhaseError<E> {
    TimedOut(&'static str),
    Failed(E),
}

/// Run one handshake phase under `timeout`.
///
/// Only phases that talk to the peer go through this: password/public-key
/// requests, banner and key exchange, SFTP subsystem setup, and SSH agent
/// round trips. Waits for a human (host-key trust, keyboard-interactive
/// answers) keep their own, much longer bounds, so a slow user never trips it.
async fn bounded_handshake<T, E>(
    timeout: Duration,
    phase: &'static str,
    future: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, HandshakePhaseError<E>> {
    match tokio::time::timeout(timeout, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(HandshakePhaseError::Failed(error)),
        Err(_) => Err(HandshakePhaseError::TimedOut(phase)),
    }
}

/// Mutable deadline shared across an in-flight connection attempt.
///
/// Initially computed from the route and authentication peer-phases budget,
/// and extended dynamically when human-in-the-loop steps (host-key trust
/// prompt, keyboard-interactive authentication) actually begin.
#[derive(Clone, Debug)]
pub struct AttemptDeadline {
    deadline: Arc<Mutex<Instant>>,
}

impl AttemptDeadline {
    pub fn new(deadline: Instant) -> Self {
        Self {
            deadline: Arc::new(Mutex::new(deadline)),
        }
    }

    pub fn get(&self) -> Instant {
        *self
            .deadline
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn extend(&self, duration: Duration) {
        let mut guard = self
            .deadline
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard += duration;
    }

    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.get()
    }
}

/// Run the SSH handshake under a bound that excludes a host-key trust prompt.
///
/// The peer-facing part of the handshake is bounded by `timeout`. Once the
/// handler reports that it is waiting for the user to answer the trust
/// prompt, the deadline moves to `timeout + prompt_timeout`: the human is
/// already in the loop and their wait is covered by the prompt's own bound,
/// so a silent peer still fails fast while a slow user never trips the
/// handshake bound. When provided, `attempt_deadline` is extended by the prompt
/// timeout so the overall connection manager respects the human wait.
async fn bounded_handshake_with_trust_prompt<T>(
    timeout: Duration,
    prompt_timeout: Duration,
    prompt_started: Arc<Notify>,
    phase: &'static str,
    attempt_deadline: Option<&AttemptDeadline>,
    future: impl std::future::Future<Output = Result<T, russh::Error>>,
) -> Result<T, HandshakePhaseError<russh::Error>> {
    let mut future = std::pin::pin!(future);
    let mut prompt_started = std::pin::pin!(prompt_started.notified());
    let mut prompt_seen = false;
    let mut deadline = tokio::time::Instant::now() + timeout;

    loop {
        tokio::select! {
            result = future.as_mut() => return result.map_err(HandshakePhaseError::Failed),
            _ = prompt_started.as_mut(), if !prompt_seen => {
                prompt_seen = true;
                deadline = tokio::time::Instant::now() + timeout + prompt_timeout;
                if let Some(attempt_deadline) = attempt_deadline {
                    attempt_deadline.extend(prompt_timeout);
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err(HandshakePhaseError::TimedOut(phase));
            }
        }
    }
}

/// Retryable user-facing failure for a peer that stopped responding.
pub(crate) fn handshake_timeout_error(phase: &'static str) -> UserFacingError {
    let mut error = UserFacingError::new(
        ErrorCode::NetworkTimeout,
        "Connection Timed Out",
        "The server stopped responding while the connection was being set up. Check the network and try again.",
    )
    .with_retryable(true);
    error.detail = Some(format!("No response during {phase}."));
    error
}

fn weak_rsa_host_key_bits(server_key: &russh::keys::PublicKey) -> Option<u32> {
    server_key
        .key_data()
        .rsa()
        .map(|public_key| public_key.key_size())
        .filter(|bits| *bits < 2048)
}

fn weak_rsa_host_key_error(rsa_bits: u32) -> UserFacingError {
    UserFacingError::new(
        ErrorCode::Unknown,
        "RSA Host Key Too Weak",
        format!(
            "The server’s RSA host key is {rsa_bits} bits; macSFTP requires at least 2048 bits. Replace the server’s RSA host key with a stronger key (or use Ed25519). Weak host keys cannot be trusted here."
        ),
    )
    .with_retryable(false)
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_identity: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // 0.62 passed the certified host key itself. Keep checking that key
        // material; russh still does not validate a host certificate's CA.
        let owned_server_key = server_identity.public_key();
        let server_key = &owned_server_key;
        if let Some(rsa_bits) = weak_rsa_host_key_bits(server_key) {
            warn!(
                target: "macsftp_sftp::connection",
                host = self.host.as_str(),
                port = self.port,
                tab_id = self.scope.tab_id.0,
                session_id = self.scope.session_id.0,
                session_epoch = self.scope.session_epoch,
                rsa_bits,
                "weak RSA host key rejected; connection blocked"
            );
            self.record_rejection(HostKeyRejection::WeakRsa { rsa_bits });
            return Ok::<bool, russh::Error>(false);
        }
        let check_result = {
            let mut store = lock_store(&self.known_hosts);
            store.reload_if_changed();
            store.check(&self.host, self.port, server_key)
        };

        match check_result {
            HostKeyCheckResult::Match => {
                debug!(
                    target: "macsftp_sftp::connection",
                    host = self.host.as_str(),
                    port = self.port,
                    tab_id = self.scope.tab_id.0,
                    session_id = self.scope.session_id.0,
                    session_epoch = self.scope.session_epoch,
                    "host key matched known_hosts"
                );
                Ok::<bool, russh::Error>(true)
            }
            HostKeyCheckResult::Mismatch => {
                warn!(
                    target: "macsftp_sftp::connection",
                    host = self.host.as_str(),
                    port = self.port,
                    tab_id = self.scope.tab_id.0,
                    session_id = self.scope.session_id.0,
                    session_epoch = self.scope.session_epoch,
                    "host key MISMATCH — connection blocked (potential MITM)"
                );
                let expected = {
                    let mut store = lock_store(&self.known_hosts);
                    store.reload_if_changed();
                    store.expected_fingerprint(&self.host, self.port)
                };
                let actual = fingerprint_sha256(server_key);
                let details = HostKeyMismatchDetails {
                    host: self.host.clone(),
                    port: self.port,
                    expected_fingerprint_sha256: expected,
                    actual_fingerprint_sha256: actual,
                };
                self.record_rejection(HostKeyRejection::Mismatch(details));
                Ok::<bool, russh::Error>(false)
            }
            HostKeyCheckResult::NotFound => {
                if self.leader_cancel.is_cancelled() {
                    self.record_rejection(HostKeyRejection::LeaderCancelled);
                    return Ok::<bool, russh::Error>(false);
                }
                info!(
                    target: "macsftp_sftp::connection",
                    host = self.host.as_str(),
                    port = self.port,
                    tab_id = self.scope.tab_id.0,
                    session_id = self.scope.session_id.0,
                    session_epoch = self.scope.session_epoch,
                    algorithm = key_algorithm(server_key).as_str(),
                    "unknown host key; prompting user to trust"
                );
                let (responder, decision_rx) = oneshot::channel();
                self.trust_registry.register(
                    self.trust_request_id,
                    TrustRegistryEntry {
                        tab_id: self.scope.tab_id,
                        session_epoch: self.scope.session_epoch,
                        responder,
                    },
                );
                let _ = self
                    .event_tx
                    .send_async(AppEvent::HostKeyUnknown(HostKeyPrompt {
                        request_id: self.trust_request_id,
                        tab_id: self.scope.tab_id,
                        session_id: self.scope.session_id,
                        session_epoch: self.scope.session_epoch,
                        host: self.host.clone(),
                        port: self.port,
                        algorithm: key_algorithm(server_key),
                        fingerprint_sha256: fingerprint_sha256(server_key),
                    }))
                    .await;

                // The peer has delivered its host key, so the remaining wait
                // belongs to the user, not the network. Let the outer bound
                // stop counting it against the handshake timeout.
                self.trust_prompt_started.notify_one();

                let decision = tokio::select! {
                    _ = self.leader_cancel.cancelled() => {
                        self.trust_registry
                            .resolve(self.trust_request_id, TrustDecision::RequestExpired);
                        self.record_rejection(HostKeyRejection::LeaderCancelled);
                        return Ok::<bool, russh::Error>(false);
                    }
                    decision = tokio::time::timeout(
                        self.trust_config.trust_prompt_timeout,
                        decision_rx,
                    ) => decision,
                };
                match decision {
                    Ok(Ok(TrustResolution::Decision(TrustDecision::TrustAndSave))) => {
                        let persist_result = lock_store(&self.known_hosts).add_trusted(
                            &self.host,
                            self.port,
                            server_key,
                            &self.trust_config.app_known_hosts_path,
                        );
                        if persist_result.is_err() {
                            // Trust was granted for this session either way;
                            // the user will be prompted again next time.
                            warn!(
                                target: "macsftp_sftp::connection",
                                host = self.host.as_str(),
                                port = self.port,
                                tab_id = self.scope.tab_id.0,
                                session_id = self.scope.session_id.0,
                                session_epoch = self.scope.session_epoch,
                                "trusted host key could not be persisted; technical detail redacted"
                            );
                        }
                        Ok::<bool, russh::Error>(true)
                    }
                    Ok(Ok(TrustResolution::OwnerCancelled)) => {
                        self.record_rejection(HostKeyRejection::LeaderCancelled);
                        Ok::<bool, russh::Error>(false)
                    }
                    Ok(Ok(TrustResolution::Decision(_))) | Ok(Err(_)) => {
                        self.record_rejection(HostKeyRejection::UserRejected);
                        Ok::<bool, russh::Error>(false)
                    }
                    Err(_elapsed) => {
                        warn!(
                            target: "macsftp_sftp::connection",
                            host = self.host.as_str(),
                            port = self.port,
                            tab_id = self.scope.tab_id.0,
                            session_id = self.scope.session_id.0,
                            session_epoch = self.scope.session_epoch,
                            "host key trust prompt timed out"
                        );
                        // Clean up the registry entry so it can't be
                        // resolved later.
                        self.trust_registry
                            .resolve(self.trust_request_id, TrustDecision::RequestExpired);
                        self.record_rejection(HostKeyRejection::PromptTimeout);
                        Ok::<bool, russh::Error>(false)
                    }
                }
            }
        }
    }

    async fn kex_done(
        &mut self,
        _shared_secret: Option<&[u8]>,
        _names: &russh::Names,
        session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        self.tailscale_ssh.store(
            is_tailscale_ssh_id(session.remote_sshid()),
            Ordering::Relaxed,
        );
        Ok(())
    }

    async fn disconnected(
        &mut self,
        reason: client::DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        // Record the cause BEFORE cancelling the token: actors wake up on
        // cancellation and read this immediately to build their
        // TabDisconnected reason. Intentional local teardown (`None`) keeps
        // the legacy unclassified path — no live actor should observe it.
        let classified = classify_mid_session_disconnect(&reason);
        if let Some(cause) = classified
            .as_ref()
            .map(PhysicalDisconnectCause::from_mid_session_disconnect)
        {
            *self
                .disconnect_cause
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cause);
        }
        // Mid-session drops were previously invisible to diagnostics: the
        // audited connection log (current architecture §13) only covered the connect
        // lifecycle, so "why did my connection drop" was unanswerable.
        match classify_mid_session_disconnect(&reason) {
            Some(MidSessionDisconnect::ServerClosed(reason_code)) => info!(
                target: "macsftp_sftp::connection",
                host = self.host.as_str(),
                port = self.port,
                tab_id = self.scope.tab_id.0,
                session_id = self.scope.session_id.0,
                session_epoch = self.scope.session_epoch,
                failure = "server_disconnected",
                server_reason = ?reason_code,
                "SSH connection closed by the server"
            ),
            Some(MidSessionDisconnect::TransportFailed(failure)) => warn!(
                target: "macsftp_sftp::connection",
                host = self.host.as_str(),
                port = self.port,
                tab_id = self.scope.tab_id.0,
                session_id = self.scope.session_id.0,
                session_epoch = self.scope.session_epoch,
                failure,
                "SSH connection lost"
            ),
            None => {}
        }
        self.connection_lost.cancel();
        match reason {
            client::DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            client::DisconnectReason::Error(error) => Err(error),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransportFailureKind {
    LocalNetworkPermissionDenied,
    ConnectionRefused,
    TimedOut,
    HostKeyAlgorithmUnsupported,
    ProtocolNegotiationFailed,
    Other,
}

impl TransportFailureKind {
    pub(crate) fn from_russh_error(error: &russh::Error) -> Self {
        match error {
            russh::Error::IO(error) => match error.kind() {
                std::io::ErrorKind::PermissionDenied => Self::LocalNetworkPermissionDenied,
                std::io::ErrorKind::ConnectionRefused => Self::ConnectionRefused,
                std::io::ErrorKind::TimedOut => Self::TimedOut,
                _ => Self::Other,
            },
            russh::Error::ConnectionTimeout
            | russh::Error::KeepaliveTimeout
            | russh::Error::InactivityTimeout
            | russh::Error::Elapsed(_) => Self::TimedOut,
            russh::Error::NoCommonAlgo {
                kind: russh::AlgorithmKind::Key,
                ..
            } => Self::HostKeyAlgorithmUnsupported,
            russh::Error::KexInit
            | russh::Error::NoCommonAlgo { .. }
            | russh::Error::Version
            | russh::Error::Kex
            | russh::Error::PacketAuth
            | russh::Error::WrongServerSig
            | russh::Error::StrictKeyExchangeViolation { .. } => Self::ProtocolNegotiationFailed,
            _ => Self::Other,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::LocalNetworkPermissionDenied => "local_network_permission_denied",
            Self::ConnectionRefused => "connection_refused",
            Self::TimedOut => "timed_out",
            Self::HostKeyAlgorithmUnsupported => "host_key_algorithm_unsupported",
            Self::ProtocolNegotiationFailed => "protocol_negotiation_failed",
            Self::Other => "network_or_protocol",
        }
    }
}

/// Classified reason for a mid-session SSH disconnect, for the audited
/// connection log. `None` means intentional local teardown: russh reports a
/// dropped handle / runtime shutdown through the same `Error::Disconnect`
/// sentinel it uses for the run loop's own exit path. Logging that sentinel
/// would turn every user-initiated disconnect into a WARN incident and bury
/// real drops, so it must stay unlogged.
#[derive(Debug)]
enum MidSessionDisconnect<'a> {
    /// The server sent an SSH DISCONNECT message. Only the enumerated
    /// reason code is logged — the free-text description from the wire is
    /// untrusted third-party content (current architecture §13 redaction boundary).
    ServerClosed(&'a russh::Disconnect),
    /// The transport failed locally; label from the shared transport
    /// failure taxonomy (`KeepaliveTimeout` maps to `timed_out`).
    TransportFailed(&'static str),
}

fn classify_mid_session_disconnect(
    reason: &client::DisconnectReason<russh::Error>,
) -> Option<MidSessionDisconnect<'_>> {
    match reason {
        client::DisconnectReason::ReceivedDisconnect(info) => {
            Some(MidSessionDisconnect::ServerClosed(&info.reason_code))
        }
        client::DisconnectReason::Error(russh::Error::Disconnect) => None,
        client::DisconnectReason::Error(error) => Some(MidSessionDisconnect::TransportFailed(
            TransportFailureKind::from_russh_error(error).as_str(),
        )),
    }
}

/// Coarse, user-visible bucket for a mid-session physical disconnect. This
/// is the state-machine counterpart of the P1 log classification: the UI
/// distinguishes "the server hung up" from "the network went silent", which
/// need different recovery guidance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhysicalDisconnectCause {
    /// The server sent an SSH DISCONNECT message.
    ServerClosed,
    /// No inbound traffic for ~60s — keepalive gave up (network path dead:
    /// sleep/wake, Wi-Fi roaming, VPN reconnect...).
    NetworkTimeout,
    /// Any other local transport failure.
    NetworkError,
}

impl PhysicalDisconnectCause {
    fn from_mid_session_disconnect(disconnect: &MidSessionDisconnect<'_>) -> Self {
        match disconnect {
            MidSessionDisconnect::ServerClosed(_) => Self::ServerClosed,
            // `timed_out` is exactly the keepalive/inactivity/IO-timeout
            // family; everything else stays a generic network error.
            MidSessionDisconnect::TransportFailed("timed_out") => Self::NetworkTimeout,
            MidSessionDisconnect::TransportFailed(_) => Self::NetworkError,
        }
    }

    /// Build the user-facing disconnect reason carried by
    /// `AppEvent::TabDisconnected`. Reuses the existing
    /// `DisconnectReason::Error(UserFacingError)` channel so core's state
    /// machine stays untouched; new `ErrorCode`s let the UI map each cause
    /// to distinct copy.
    pub fn disconnect_reason(self) -> macsftp_core::DisconnectReason {
        let (code, title, message) = match self {
            Self::ServerClosed => (
                ErrorCode::ServerDisconnected,
                "Server Disconnected",
                "The server ended the connection.",
            ),
            Self::NetworkTimeout => (
                ErrorCode::NetworkTimeout,
                "Connection Lost",
                "The server hasn’t responded for about a minute. Check your network and reconnect.",
            ),
            Self::NetworkError => (
                ErrorCode::NetworkError,
                "Connection Lost",
                "A network error interrupted the connection.",
            ),
        };
        macsftp_core::DisconnectReason::Error(
            UserFacingError::new(code, title, message).with_retryable(true),
        )
    }
}

pub fn connection_error(host: &str, port: u16, error: &russh::Error) -> UserFacingError {
    let failure = TransportFailureKind::from_russh_error(error);
    if failure == TransportFailureKind::LocalNetworkPermissionDenied {
        let mut user_error = UserFacingError::new(
            ErrorCode::LocalNetworkPermissionDenied,
            "Allow Network Access",
            format!("macSFTP was not allowed to connect to {host}:{port}."),
        )
        .with_retryable(true);
        user_error.detail = Some(
            "Allow access in System Settings → Privacy & Security → Local Network, then try again."
                .to_string(),
        );
        return user_error;
    }

    if failure == TransportFailureKind::HostKeyAlgorithmUnsupported {
        let mut user_error = UserFacingError::new(
            ErrorCode::ChannelClosed,
            "Unsupported Server Key",
            format!("The server at {host}:{port} has no key macSFTP can verify safely."),
        );
        user_error.detail = Some(
            "Ask the server administrator to enable an Ed25519 or ECDSA host key.".to_string(),
        );
        return user_error;
    }

    let mut user_error = UserFacingError::new(
        ErrorCode::ChannelClosed,
        "Connection Failed",
        format!("Could not connect to {host}:{port}."),
    )
    .with_retryable(true);
    // Third-party technical text is deliberately not copied into UI state
    // because it is not a trustworthy redaction boundary.
    user_error.detail =
        Some("Check the server address, network connection, and SSH settings.".to_string());
    user_error
}

fn client_config() -> client::Config {
    // russh 0.67 marks Config as non-exhaustive, so fields are set after Default.
    let mut config = client::Config::default();
    config.keepalive_interval = Some(Duration::from_secs(15));
    config.keepalive_max = 3;
    config.window_size = 16 * 1024 * 1024;
    config.nodelay = true;
    config.channel_buffer_size = 512;
    // The local russh patch verifies RSA-SHA2 host signatures with AWS-LC.
    // Legacy SHA-1 `ssh-rsa` remains excluded. Direct RSA client signatures
    // also use AWS-LC and never enable russh's RustCrypto `rsa` feature.
    config.preferred.key = vec![
        Algorithm::Ed25519,
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP256,
        },
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP384,
        },
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP521,
        },
        Algorithm::Rsa {
            hash: Some(HashAlg::Sha512),
        },
        Algorithm::Rsa {
            hash: Some(HashAlg::Sha256),
        },
    ]
    .into();
    config
}

pub fn sftp_connection_error(
    title: &'static str,
    message: &'static str,
    _error: &dyn std::fmt::Display,
) -> UserFacingError {
    UserFacingError::new(ErrorCode::ChannelClosed, title, message).with_retryable(true)
}

#[derive(Debug)]
enum AwsLcRsaSignerError {
    Send,
    InvalidKey,
    Signing,
}

impl From<russh::SendError> for AwsLcRsaSignerError {
    fn from(_error: russh::SendError) -> Self {
        Self::Send
    }
}

struct AwsLcRsaSigner {
    key_pair: RsaKeyPair,
    public_key: ssh_key::PublicKey,
}

fn rsa_crt_exponent(
    private_exponent: &[u8],
    prime: &[u8],
    bits_precision: u32,
) -> Result<Zeroizing<Box<[u8]>>, AwsLcRsaSignerError> {
    let private_exponent = Zeroizing::new(
        BoxedUint::from_be_slice(private_exponent, bits_precision)
            .map_err(|_| AwsLcRsaSignerError::InvalidKey)?,
    );
    let prime = Zeroizing::new(
        BoxedUint::from_be_slice(prime, bits_precision)
            .map_err(|_| AwsLcRsaSignerError::InvalidKey)?,
    );
    let modulus = prime
        .checked_sub(&BoxedUint::one_with_precision(bits_precision))
        .into_option()
        .ok_or(AwsLcRsaSignerError::InvalidKey)?;
    let modulus = Zeroizing::new(
        NonZero::new(modulus)
            .into_option()
            .ok_or(AwsLcRsaSignerError::InvalidKey)?,
    );
    let exponent = Zeroizing::new(&*private_exponent % &*modulus);
    Ok(Zeroizing::new(exponent.to_be_bytes_trimmed_vartime()))
}

impl AwsLcRsaSigner {
    fn new(key: &ssh_key::PrivateKey) -> Result<Self, AwsLcRsaSignerError> {
        let rsa = key
            .key_data()
            .rsa()
            .ok_or(AwsLcRsaSignerError::InvalidKey)?;
        if rsa.key_size() < 2048 {
            return Err(AwsLcRsaSignerError::InvalidKey);
        }
        let public = rsa.public();
        let private = rsa.private();
        let private_exponent = private.d().as_bytes();
        let prime1 = private.p().as_bytes();
        let prime2 = private.q().as_bytes();
        if private_exponent.is_empty() || prime1.is_empty() || prime2.is_empty() {
            return Err(AwsLcRsaSignerError::InvalidKey);
        }
        let exponent1 = rsa_crt_exponent(private_exponent, prime1, rsa.key_size())?;
        let exponent2 = rsa_crt_exponent(private_exponent, prime2, rsa.key_size())?;
        let modulus = public.n().as_bytes();
        let public_exponent = public.e().as_bytes();
        let coefficient = private.iqmp().as_bytes();
        if modulus.is_empty() || public_exponent.is_empty() || coefficient.is_empty() {
            return Err(AwsLcRsaSignerError::InvalidKey);
        }
        let document = der::SecretDocument::try_from(&Pkcs1RsaPrivateKey {
            modulus: UintRef::new(modulus).map_err(|_| AwsLcRsaSignerError::InvalidKey)?,
            public_exponent: UintRef::new(public_exponent)
                .map_err(|_| AwsLcRsaSignerError::InvalidKey)?,
            private_exponent: UintRef::new(private_exponent)
                .map_err(|_| AwsLcRsaSignerError::InvalidKey)?,
            prime1: UintRef::new(prime1).map_err(|_| AwsLcRsaSignerError::InvalidKey)?,
            prime2: UintRef::new(prime2).map_err(|_| AwsLcRsaSignerError::InvalidKey)?,
            exponent1: UintRef::new(&exponent1).map_err(|_| AwsLcRsaSignerError::InvalidKey)?,
            exponent2: UintRef::new(&exponent2).map_err(|_| AwsLcRsaSignerError::InvalidKey)?,
            coefficient: UintRef::new(coefficient).map_err(|_| AwsLcRsaSignerError::InvalidKey)?,
            other_prime_infos: None,
        })
        .map_err(|_| AwsLcRsaSignerError::InvalidKey)?;
        let key_pair = RsaKeyPair::from_der(document.as_bytes())
            .map_err(|_| AwsLcRsaSignerError::InvalidKey)?;
        Ok(Self {
            key_pair,
            public_key: key.public_key().clone(),
        })
    }
}

impl Signer for AwsLcRsaSigner {
    type Error = AwsLcRsaSignerError;

    async fn auth_sign(
        &mut self,
        key: &AgentIdentity,
        hash_alg: Option<HashAlg>,
        mut to_sign: Vec<u8>,
    ) -> Result<Vec<u8>, Self::Error> {
        if key.public_key().key_data() != self.public_key.key_data() {
            return Err(AwsLcRsaSignerError::InvalidKey);
        }
        let (algorithm_name, encoding) = match hash_alg {
            Some(HashAlg::Sha512) => ("rsa-sha2-512", &RSA_PKCS1_SHA512),
            Some(HashAlg::Sha256) => ("rsa-sha2-256", &RSA_PKCS1_SHA256),
            None | Some(_) => return Err(AwsLcRsaSignerError::Signing),
        };
        let mut signature = vec![0u8; self.key_pair.public_modulus_len()];
        self.key_pair
            .sign(encoding, &SystemRandom::new(), &to_sign, &mut signature)
            .map_err(|_| AwsLcRsaSignerError::Signing)?;
        (algorithm_name.len() + signature.len() + 8)
            .encode(&mut to_sign)
            .map_err(|_| AwsLcRsaSignerError::Signing)?;
        algorithm_name
            .encode(&mut to_sign)
            .map_err(|_| AwsLcRsaSignerError::Signing)?;
        signature
            .encode(&mut to_sign)
            .map_err(|_| AwsLcRsaSignerError::Signing)?;
        Ok(to_sign)
    }
}

async fn authenticate_rsa_private_key(
    handle: &mut client::Handle<ClientHandler>,
    settings: &ConnectionSettings,
    key: &ssh_key::PrivateKey,
    handshake_timeout: Duration,
) -> Result<client::AuthResult, ConnectFailure> {
    let server_support = bounded_handshake(
        handshake_timeout,
        "RSA host-key negotiation",
        handle.best_supported_rsa_hash(),
    )
    .await
    .map_err(|error| match error {
        HandshakePhaseError::Failed(error) => {
            ConnectFailure::Connection(connection_error(&settings.host, settings.port, &error))
        }
        HandshakePhaseError::TimedOut(phase) => {
            ConnectFailure::Connection(handshake_timeout_error(phase))
        }
    })?;
    let hash = match server_support {
        Some(Some(hash @ (HashAlg::Sha256 | HashAlg::Sha512))) => hash,
        None => HashAlg::Sha512,
        Some(None) => {
            return Err(ConnectFailure::AuthFailed(AuthFailure {
                reason: UserFacingError::new(
                    ErrorCode::AuthFailed,
                    "Server Update Required",
                    "Ask your administrator to enable rsa-sha2-256 or rsa-sha2-512. SHA-1 ssh-rsa is not supported.",
                ),
            }));
        }
        Some(Some(_)) => {
            return Err(ConnectFailure::AuthFailed(AuthFailure {
                reason: UserFacingError::new(
                    ErrorCode::AuthFailed,
                    "Unsupported Sign-In Method",
                    "The server selected an unsupported RSA signing method.",
                ),
            }));
        }
    };
    let mut signer = AwsLcRsaSigner::new(key).map_err(|_| {
        ConnectFailure::AuthFailed(AuthFailure {
            reason: UserFacingError::new(
                ErrorCode::AuthFailed,
                "Key Can’t Be Used",
                "Use a valid RSA key with at least 2048 bits.",
            ),
        })
    })?;
    bounded_handshake(
        handshake_timeout,
        "RSA public-key authentication",
        handle.authenticate_publickey_with(
            settings.username.clone(),
            key.public_key().clone(),
            Some(hash),
            &mut signer,
        ),
    )
    .await
    .map_err(|error| match error {
        HandshakePhaseError::TimedOut(phase) => {
            ConnectFailure::Connection(handshake_timeout_error(phase))
        }
        HandshakePhaseError::Failed(_) => ConnectFailure::AuthFailed(AuthFailure {
            reason: UserFacingError::new(
                ErrorCode::AuthFailed,
                "Key Sign-In Failed",
                "The RSA key couldn’t complete the sign-in request.",
            ),
        }),
    })
}

#[allow(clippy::too_many_arguments)]
async fn authenticate_keyboard_interactive(
    handle: &mut client::Handle<ClientHandler>,
    settings: &ConnectionSettings,
    scope: &RemoteEventScope,
    event_tx: &flume::Sender<AppEvent>,
    registry: &KeyboardInteractiveRegistry,
    next_request_id: &AtomicU64,
    handshake_timeout: Duration,
    attempt_deadline: Option<&AttemptDeadline>,
    leader_cancel: &CancellationToken,
) -> Result<client::AuthResult, ConnectFailure> {
    let mut result = bounded_handshake(
        handshake_timeout,
        "keyboard-interactive start",
        handle.authenticate_keyboard_interactive_start(settings.username.clone(), None::<String>),
    )
    .await
    .map_err(|error| match error {
        HandshakePhaseError::TimedOut(phase) => {
            ConnectFailure::Connection(handshake_timeout_error(phase))
        }
        HandshakePhaseError::Failed(error) => {
            ConnectFailure::Connection(connection_error(&settings.host, settings.port, &error))
        }
    })?;

    loop {
        result = match result {
            KeyboardInteractiveAuthResponse::Success => return Ok(client::AuthResult::Success),
            KeyboardInteractiveAuthResponse::Failure {
                remaining_methods,
                partial_success,
            } => {
                return Ok(client::AuthResult::Failure {
                    remaining_methods,
                    partial_success,
                });
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                if leader_cancel.is_cancelled() {
                    return Err(ConnectFailure::LeaderCancelled);
                }
                let request_id =
                    KeyboardInteractiveRequestId(next_request_id.fetch_add(1, Ordering::Relaxed));
                let prompt_count = prompts.len();
                let (responder, response_rx) = oneshot::channel();
                registry.register(
                    request_id,
                    KeyboardInteractiveRegistryEntry {
                        tab_id: scope.tab_id,
                        session_epoch: scope.session_epoch,
                        responder,
                    },
                );
                let event = AppEvent::KeyboardInteractivePrompt(KeyboardInteractivePrompt {
                    request_id,
                    scope: scope.clone(),
                    name,
                    instruction: instructions,
                    prompts: prompts
                        .into_iter()
                        .map(|prompt| KeyboardInteractivePromptField {
                            prompt: prompt.prompt,
                            echo: prompt.echo,
                        })
                        .collect(),
                });
                if event_tx.send_async(event).await.is_err() {
                    registry.cancel(request_id);
                    let reason = UserFacingError::new(
                        ErrorCode::ChannelClosed,
                        "Sign-In Unavailable",
                        "The server’s sign-in prompts couldn’t be displayed.",
                    );
                    return Err(ConnectFailure::AuthFailed(AuthFailure { reason }));
                }
                if let Some(deadline) = attempt_deadline {
                    deadline.extend(Duration::from_secs(120));
                }
                let response = tokio::select! {
                    _ = leader_cancel.cancelled() => {
                        registry.cancel(request_id);
                        return Err(ConnectFailure::LeaderCancelled);
                    }
                    response = tokio::time::timeout(Duration::from_secs(120), response_rx) => {
                        response
                    }
                };
                let mut response = match response {
                    Ok(Ok(KeyboardInteractiveResolution::Response(response))) => response,
                    Ok(Ok(KeyboardInteractiveResolution::OwnerCancelled)) => {
                        return Err(ConnectFailure::LeaderCancelled);
                    }
                    Ok(Ok(KeyboardInteractiveResolution::Cancelled)) | Ok(Err(_)) => {
                        let reason = UserFacingError::new(
                            ErrorCode::Cancelled,
                            "Sign-In Cancelled",
                            "Sign-in was cancelled.",
                        );
                        return Err(ConnectFailure::AuthFailed(AuthFailure { reason }));
                    }
                    Err(_) => {
                        registry.cancel(request_id);
                        let reason = UserFacingError::new(
                            ErrorCode::AuthFailed,
                            "Sign-In Timed Out",
                            "The server’s prompts weren’t answered in time. Reconnect to try again.",
                        );
                        return Err(ConnectFailure::AuthFailed(AuthFailure { reason }));
                    }
                };
                if response.responses.len() != prompt_count {
                    let reason = UserFacingError::new(
                        ErrorCode::AuthFailed,
                        "Answers Don’t Match",
                        "Provide one answer for each server prompt.",
                    );
                    return Err(ConnectFailure::AuthFailed(AuthFailure { reason }));
                }
                bounded_handshake(
                    handshake_timeout,
                    "keyboard-interactive response",
                    handle.authenticate_keyboard_interactive_respond(response.take_responses()),
                )
                .await
                .map_err(|error| match error {
                    HandshakePhaseError::TimedOut(phase) => {
                        ConnectFailure::Connection(handshake_timeout_error(phase))
                    }
                    HandshakePhaseError::Failed(error) => ConnectFailure::Connection(
                        connection_error(&settings.host, settings.port, &error),
                    ),
                })?
            }
        };
    }
}

/// Upper bound on agent identities tried per authentication round. Shared with
/// `pool::compute_attempt_peer_budget` so the peer deadline budget covers the
/// worst-case number of key attempts.
pub(crate) const MAX_AGENT_AUTH_KEYS: usize = 8;

async fn authenticate_ssh_agent(
    handle: &mut client::Handle<ClientHandler>,
    settings: &ConnectionSettings,
    socket_path: Option<&str>,
    handshake_timeout: Duration,
) -> Result<client::AuthResult, ConnectFailure> {
    let agent = match socket_path {
        Some(path) => tokio::time::timeout(handshake_timeout, AgentClient::connect_uds(path))
            .await
            .map_err(|_| {
                ConnectFailure::Connection(handshake_timeout_error("the SSH agent socket"))
            })?,
        None => tokio::time::timeout(handshake_timeout, AgentClient::connect_env())
            .await
            .map_err(|_| {
                ConnectFailure::Connection(handshake_timeout_error("the SSH agent socket"))
            })?,
    };
    let mut agent = agent.map_err(|_| {
        ConnectFailure::AuthFailed(AuthFailure {
            reason: UserFacingError::new(
                ErrorCode::AuthFailed,
                "Agent Unavailable",
                "Start your SSH agent and make SSH_AUTH_SOCK available to macSFTP.",
            ),
        })
    })?;
    let identities = bounded_handshake(
        handshake_timeout,
        "the SSH agent key listing",
        agent.request_identities(),
    )
    .await
    .map_err(|error| match error {
        // A timeout is a connection problem, not a rejected credential: keep
        // it on the retryable NetworkTimeout path instead of the auth path.
        HandshakePhaseError::TimedOut(phase) => {
            ConnectFailure::Connection(handshake_timeout_error(phase))
        }
        HandshakePhaseError::Failed(_) => ConnectFailure::AuthFailed(AuthFailure {
            reason: UserFacingError::new(
                ErrorCode::AuthFailed,
                "Keys Unavailable",
                "The SSH agent couldn’t provide its keys.",
            ),
        }),
    })?;
    if identities.is_empty() {
        return Err(ConnectFailure::AuthFailed(AuthFailure {
            reason: UserFacingError::new(
                ErrorCode::AuthFailed,
                "No Keys Available",
                "Add a key to your SSH agent and try again.",
            ),
        }));
    }

    let rsa_hash_support = bounded_handshake(
        handshake_timeout,
        "RSA host-key negotiation",
        handle.best_supported_rsa_hash(),
    )
    .await
    .map_err(|error| match error {
        HandshakePhaseError::Failed(error) => {
            ConnectFailure::Connection(connection_error(&settings.host, settings.port, &error))
        }
        HandshakePhaseError::TimedOut(phase) => {
            ConnectFailure::Connection(handshake_timeout_error(phase))
        }
    })?;
    let mut last_failure = None;
    for identity in identities.into_iter().take(MAX_AGENT_AUTH_KEYS) {
        let public_key = identity.public_key();
        let hash = if matches!(public_key.algorithm(), Algorithm::Rsa { .. }) {
            match rsa_hash_support {
                Some(Some(hash)) => Some(hash),
                None => Some(HashAlg::Sha512),
                Some(None) => continue,
            }
        } else {
            None
        };
        let result = match identity.clone() {
            AgentIdentity::PublicKey { key, .. } => {
                bounded_handshake(
                    handshake_timeout,
                    "SSH agent public-key authentication",
                    handle.authenticate_publickey_with(
                        settings.username.clone(),
                        key,
                        hash,
                        &mut agent,
                    ),
                )
                .await
            }
            AgentIdentity::Certificate { certificate, .. } => {
                bounded_handshake(
                    handshake_timeout,
                    "SSH agent certificate authentication",
                    handle.authenticate_certificate_with(
                        settings.username.clone(),
                        certificate,
                        hash,
                        &mut agent,
                    ),
                )
                .await
            }
        }
        .map_err(|error| match error {
            HandshakePhaseError::TimedOut(phase) => {
                ConnectFailure::Connection(handshake_timeout_error(phase))
            }
            HandshakePhaseError::Failed(_) => ConnectFailure::AuthFailed(AuthFailure {
                reason: UserFacingError::new(
                    ErrorCode::AuthFailed,
                    "Sign-In Failed",
                    "Your SSH agent couldn’t complete the sign-in request.",
                ),
            }),
        })?;
        if result.success() {
            return Ok(result);
        }
        last_failure = Some(result);
    }

    match last_failure {
        Some(failure) => Ok(failure),
        None => Err(ConnectFailure::AuthFailed(AuthFailure {
            reason: UserFacingError::new(
                ErrorCode::AuthFailed,
                "No Accepted Key",
                "The server didn’t accept any compatible key from your SSH agent.",
            ),
        })),
    }
}

/// Tailscale SSH identifies itself as `SSH-2.0-Tailscale` (older releases
/// append `_<version>`). The host key is already verified when this is read,
/// and a forged value can only stop credentials from being sent.
fn is_tailscale_ssh_id(remote_sshid: &[u8]) -> bool {
    remote_sshid
        .strip_prefix(b"SSH-2.0-Tailscale")
        .is_some_and(|rest| matches!(rest.first(), None | Some(b'_' | b' ')))
}

/// Tailscale SSH authorizes by tailnet identity through the `none` method
/// and has no keyboard-interactive support.
async fn authenticate_tailscale_ssh(
    handle: &mut client::Handle<ClientHandler>,
    settings: &ConnectionSettings,
    handshake_timeout: Duration,
    attempt_deadline: Option<&AttemptDeadline>,
) -> Result<client::AuthResult, ConnectFailure> {
    let map_error = |error| match error {
        HandshakePhaseError::Failed(error) => {
            ConnectFailure::Connection(connection_error(&settings.host, settings.port, &error))
        }
        HandshakePhaseError::TimedOut(phase) => {
            let mut error = handshake_timeout_error(phase);
            error.message = "Tailscale SSH didn’t finish signing in. If this server requires an extra browser check, complete it from Terminal with ssh, then try again.".to_string();
            ConnectFailure::Connection(error)
        }
    };
    // The static peer budget only covers the configured method.
    if let Some(deadline) = attempt_deadline {
        deadline.extend(handshake_timeout * 2);
    }
    let result = bounded_handshake(
        handshake_timeout,
        "Tailscale SSH authentication",
        handle.authenticate_none(settings.username.clone()),
    )
    .await
    .map_err(map_error)?;
    match result {
        // A `user+password` username makes Tailscale ask for any password
        // after accepting `none`; the real secret is never needed.
        client::AuthResult::Failure {
            remaining_methods,
            partial_success: true,
        } if remaining_methods.contains(&russh::MethodKind::Password) => bounded_handshake(
            handshake_timeout,
            "Tailscale SSH authentication",
            handle.authenticate_password(
                settings.username.clone(),
                zeroize::Zeroizing::new(String::new()),
            ),
        )
        .await
        .map_err(map_error),
        result => Ok(result),
    }
}

#[allow(clippy::too_many_arguments)]
async fn authenticate(
    handle: &mut client::Handle<ClientHandler>,
    settings: &ConnectionSettings,
    scope: &RemoteEventScope,
    event_tx: &flume::Sender<AppEvent>,
    keyboard_interactive_registry: &KeyboardInteractiveRegistry,
    next_keyboard_interactive_id: &AtomicU64,
    handshake_timeout: Duration,
    attempt_deadline: Option<&AttemptDeadline>,
    leader_cancel: &CancellationToken,
    tailscale_ssh: bool,
) -> Result<(), ConnectFailure> {
    let method = match &settings.auth {
        _ if tailscale_ssh => "tailscale_ssh",
        AuthCredential::Password { .. } => "password",
        AuthCredential::PrivateKey { .. } => "private_key",
        AuthCredential::KeyboardInteractive => "keyboard_interactive",
        AuthCredential::SshAgent { .. } => "ssh_agent",
    };
    info!(
        target: "macsftp_sftp::connection",
        host = settings.host.as_str(),
        port = settings.port,
        username = settings.username.as_str(),
        tab_id = scope.tab_id.0,
        session_id = scope.session_id.0,
        session_epoch = scope.session_epoch,
        method,
        "authentication started"
    );

    let auth_result = match &settings.auth {
        _ if tailscale_ssh => {
            authenticate_tailscale_ssh(handle, settings, handshake_timeout, attempt_deadline)
                .await?
        }
        AuthCredential::Password { password } => bounded_handshake(
            handshake_timeout,
            "password authentication",
            handle.authenticate_password(
                settings.username.clone(),
                zeroize::Zeroizing::new(password.clone()),
            ),
        )
        .await
        .map_err(|error| match error {
            HandshakePhaseError::Failed(error) => {
                ConnectFailure::Connection(connection_error(&settings.host, settings.port, &error))
            }
            HandshakePhaseError::TimedOut(phase) => {
                ConnectFailure::Connection(handshake_timeout_error(phase))
            }
        })?,
        AuthCredential::PrivateKey {
            key_path,
            passphrase,
        } => {
            // Surface key-load failures as an `AuthFailed` event, mirroring
            // the `AuthResult::Failure` branch below so the UI always sees a
            // single, consistent auth-failure signal regardless of *where*
            // the authentication step failed.
            let owned_key_path = key_path.clone();
            let owned_passphrase = passphrase.clone().map(Zeroizing::new);
            let key_load = tokio::task::spawn_blocking(move || {
                load_secret_key(
                    owned_key_path,
                    owned_passphrase
                        .as_ref()
                        .map(|passphrase| passphrase.as_str()),
                )
            })
            .await;
            let key = match key_load {
                Ok(Ok(key)) => Some(key),
                Ok(Err(_)) => {
                    let key_file = private_key_file_name(key_path);
                    warn!(
                        key_file,
                        "private key could not be read or decrypted; technical detail redacted"
                    );
                    None
                }
                Err(join_error) => {
                    warn!(error = %join_error, "private key loading task did not complete");
                    None
                }
            };
            let Some(key) = key else {
                let reason = UserFacingError::new(
                    ErrorCode::AuthFailed,
                    "Key Couldn’t Open",
                    "The key file couldn’t be read or unlocked.",
                );
                return Err(ConnectFailure::AuthFailed(AuthFailure { reason }));
            };
            if matches!(key.algorithm(), Algorithm::Rsa { .. }) {
                authenticate_rsa_private_key(handle, settings, &key, handshake_timeout).await?
            } else {
                bounded_handshake(
                    handshake_timeout,
                    "public-key authentication",
                    handle.authenticate_publickey(
                        settings.username.clone(),
                        PrivateKeyWithHashAlg::new(Arc::new(key), None),
                    ),
                )
                .await
                .map_err(|error| match error {
                    HandshakePhaseError::Failed(error) => ConnectFailure::Connection(
                        connection_error(&settings.host, settings.port, &error),
                    ),
                    HandshakePhaseError::TimedOut(phase) => {
                        ConnectFailure::Connection(handshake_timeout_error(phase))
                    }
                })?
            }
        }
        AuthCredential::KeyboardInteractive => {
            authenticate_keyboard_interactive(
                handle,
                settings,
                scope,
                event_tx,
                keyboard_interactive_registry,
                next_keyboard_interactive_id,
                handshake_timeout,
                attempt_deadline,
                leader_cancel,
            )
            .await?
        }
        AuthCredential::SshAgent { socket_path } => {
            authenticate_ssh_agent(handle, settings, socket_path.as_deref(), handshake_timeout)
                .await?
        }
    };

    let auth_result = match &auth_result {
        client::AuthResult::Failure {
            remaining_methods,
            partial_success: true,
        } if !matches!(settings.auth, AuthCredential::KeyboardInteractive)
            && remaining_methods.contains(&russh::MethodKind::KeyboardInteractive) =>
        {
            authenticate_keyboard_interactive(
                handle,
                settings,
                scope,
                event_tx,
                keyboard_interactive_registry,
                next_keyboard_interactive_id,
                handshake_timeout,
                attempt_deadline,
                leader_cancel,
            )
            .await?
        }
        _ => auth_result,
    };

    match auth_result {
        russh::client::AuthResult::Success => {
            info!(
                target: "macsftp_sftp::connection",
                host = settings.host.as_str(),
                port = settings.port,
                tab_id = scope.tab_id.0,
                session_id = scope.session_id.0,
                session_epoch = scope.session_epoch,
                method,
                "authentication succeeded"
            );
            Ok(())
        }
        russh::client::AuthResult::Failure { .. } => {
            let message = if tailscale_ssh {
                "Tailscale SSH denied access. Check the username and your tailnet’s SSH policy."
            } else {
                "The server rejected your sign-in details."
            };
            let reason = UserFacingError::new(ErrorCode::AuthFailed, "Sign-In Failed", message);
            warn!(
                target: "macsftp_sftp::connection",
                host = settings.host.as_str(),
                port = settings.port,
                tab_id = scope.tab_id.0,
                session_id = scope.session_id.0,
                session_epoch = scope.session_epoch,
                method,
                "authentication rejected by server"
            );
            Err(ConnectFailure::AuthFailed(AuthFailure { reason }))
        }
    }
}

struct ProxyCommandStream {
    stdout: ChildStdout,
    stdin: ChildStdin,
    _child: Child,
}

impl AsyncRead for ProxyCommandStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(context, buffer)
    }
}

impl AsyncWrite for ProxyCommandStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(context, buffer)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(context)
    }
}

struct JumpHostStream {
    stream: russh::ChannelStream<client::Msg>,
    _jump_handle: client::Handle<ClientHandler>,
}

impl AsyncRead for JumpHostStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(context, buffer)
    }
}

impl AsyncWrite for JumpHostStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(context, buffer)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn expand_proxy_command(command: &str, settings: &ConnectionSettings) -> String {
    let mut expanded = String::with_capacity(command.len());
    let mut characters = command.chars();
    while let Some(character) = characters.next() {
        if character != '%' {
            expanded.push(character);
            continue;
        }
        match characters.next() {
            Some('%') => expanded.push('%'),
            Some('h') => expanded.push_str(&shell_quote(&settings.host)),
            Some('p') => expanded.push_str(&settings.port.to_string()),
            Some('r') => expanded.push_str(&shell_quote(&settings.username)),
            Some(other) => {
                expanded.push('%');
                expanded.push(other);
            }
            None => expanded.push('%'),
        }
    }
    expanded
}

fn spawn_proxy_command(
    command: &str,
    settings: &ConnectionSettings,
) -> Result<ProxyCommandStream, ConnectFailure> {
    if command.trim().is_empty()
        || command.contains('\0')
        || command.chars().any(macsftp_core::is_bidi_or_control)
    {
        return Err(ConnectFailure::Connection(
            UserFacingError::new(
                ErrorCode::Unknown,
                "Invalid Connection Command",
                "The configured connection command contains invalid characters or is empty.",
            )
            .with_retryable(false),
        ));
    }
    let expanded = expand_proxy_command(command, settings);
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(expanded)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| {
            ConnectFailure::Connection(
                UserFacingError::new(
                    ErrorCode::ChannelClosed,
                    "Command Couldn’t Start",
                    "The configured connection command couldn’t start.",
                )
                .with_retryable(true),
            )
        })?;
    let stdin = child.stdin.take().ok_or_else(|| {
        ConnectFailure::Connection(UserFacingError::new(
            ErrorCode::ChannelClosed,
            "Command Couldn’t Start",
            "The connection command didn’t provide a writable input.",
        ))
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        ConnectFailure::Connection(UserFacingError::new(
            ErrorCode::ChannelClosed,
            "Command Couldn’t Start",
            "The connection command didn’t provide a readable output.",
        ))
    })?;
    Ok(ProxyCommandStream {
        stdout,
        stdin,
        _child: child,
    })
}

/// Trust registry, known_hosts, and event_tx are co-required for host-key flow.
#[allow(clippy::too_many_arguments)]
async fn establish_on_stream<R>(
    stream: R,
    settings: &ConnectionSettings,
    scope: &RemoteEventScope,
    trust_request_id: TrustRequestId,
    known_hosts: Arc<Mutex<KnownHostsStore>>,
    trust_config: Arc<HostTrustConfig>,
    trust_registry: Arc<TrustRegistry>,
    keyboard_interactive_registry: Arc<KeyboardInteractiveRegistry>,
    next_keyboard_interactive_id: Arc<AtomicU64>,
    event_tx: flume::Sender<AppEvent>,
    connection_lost: CancellationToken,
    disconnect_cause: Arc<Mutex<Option<PhysicalDisconnectCause>>>,
    attempt_deadline: Arc<AttemptDeadline>,
    leader_cancel: CancellationToken,
) -> Result<client::Handle<ClientHandler>, ConnectFailure>
where
    R: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let config = Arc::new(client_config());

    let rejection: Arc<Mutex<Option<HostKeyRejection>>> = Arc::new(Mutex::new(None));
    let handshake_timeout = trust_config.handshake_timeout;
    let trust_prompt_timeout = trust_config.trust_prompt_timeout;
    let handler = ClientHandler {
        host: settings.host.clone(),
        port: settings.port,
        scope: scope.clone(),
        trust_request_id,
        known_hosts,
        trust_config,
        trust_registry,
        event_tx: event_tx.clone(),
        rejection: rejection.clone(),
        connection_lost,
        disconnect_cause,
        trust_prompt_started: Arc::new(Notify::new()),
        leader_cancel: leader_cancel.clone(),
        tailscale_ssh: Arc::new(AtomicBool::new(false)),
    };
    let tailscale_ssh = Arc::clone(&handler.tailscale_ssh);
    let trust_prompt_started = Arc::clone(&handler.trust_prompt_started);

    info!(
        target: "macsftp_sftp::connection",
        host = settings.host.as_str(),
        port = settings.port,
        tab_id = scope.tab_id.0,
        session_id = scope.session_id.0,
        session_epoch = scope.session_epoch,
        "SSH transport and handshake started"
    );

    let handshake = bounded_handshake_with_trust_prompt(
        handshake_timeout,
        trust_prompt_timeout,
        trust_prompt_started,
        "the SSH handshake",
        Some(&attempt_deadline),
        client::connect_stream(config, stream, handler),
    )
    .await;
    let mut handle = match handshake {
        Ok(handle) => handle,
        Err(HandshakePhaseError::Failed(error)) => {
            let failure = TransportFailureKind::from_russh_error(&error).as_str();
            warn!(
                target: "macsftp_sftp::connection",
                host = settings.host.as_str(),
                port = settings.port,
                tab_id = scope.tab_id.0,
                session_id = scope.session_id.0,
                session_epoch = scope.session_epoch,
                failure,
                "ssh tcp/handshake failed; technical detail redacted"
            );
            let recorded = rejection
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            return Err(match recorded {
                Some(HostKeyRejection::Mismatch(details)) => {
                    ConnectFailure::HostKeyMismatch(details)
                }
                Some(HostKeyRejection::UserRejected) => ConnectFailure::TrustRejected,
                Some(HostKeyRejection::PromptTimeout) => ConnectFailure::TrustTimeout,
                Some(HostKeyRejection::LeaderCancelled) => ConnectFailure::LeaderCancelled,
                Some(HostKeyRejection::WeakRsa { rsa_bits }) => {
                    ConnectFailure::Connection(weak_rsa_host_key_error(rsa_bits))
                }
                None => ConnectFailure::Connection(connection_error(
                    &settings.host,
                    settings.port,
                    &error,
                )),
            });
        }
        Err(HandshakePhaseError::TimedOut(phase)) => {
            warn!(
                target: "macsftp_sftp::connection",
                host = settings.host.as_str(),
                port = settings.port,
                tab_id = scope.tab_id.0,
                session_id = scope.session_id.0,
                session_epoch = scope.session_epoch,
                failure = "timed_out",
                phase,
                "ssh handshake timed out; no pooled connection will be kept"
            );
            return Err(ConnectFailure::Connection(handshake_timeout_error(phase)));
        }
    };

    authenticate(
        &mut handle,
        settings,
        scope,
        &event_tx,
        &keyboard_interactive_registry,
        &next_keyboard_interactive_id,
        handshake_timeout,
        Some(&attempt_deadline),
        &leader_cancel,
        tailscale_ssh.load(Ordering::Relaxed),
    )
    .await?;

    Ok(handle)
}

async fn connect_tcp_stream(
    settings: &ConnectionSettings,
    handshake_timeout: Duration,
) -> Result<tokio::net::TcpStream, ConnectFailure> {
    match bounded_handshake(
        handshake_timeout,
        "the TCP connection",
        tokio::net::TcpStream::connect((settings.host.as_str(), settings.port)),
    )
    .await
    {
        Ok(stream) => {
            if let Err(error) = stream.set_nodelay(true) {
                warn!(
                    target: "macsftp_sftp::connection",
                    host = settings.host.as_str(),
                    port = settings.port,
                    error = %error,
                    "failed to set TCP_NODELAY on socket"
                );
            }
            Ok(stream)
        }
        Err(HandshakePhaseError::Failed(error)) => Err(ConnectFailure::Connection(
            connection_error(&settings.host, settings.port, &russh::Error::IO(error)),
        )),
        Err(HandshakePhaseError::TimedOut(phase)) => {
            warn!(
                target: "macsftp_sftp::connection",
                host = settings.host.as_str(),
                port = settings.port,
                phase,
                "tcp connect timed out; no pooled connection will be kept"
            );
            Err(ConnectFailure::Connection(handshake_timeout_error(phase)))
        }
    }
}

/// Trust registry, known_hosts, and event_tx are co-required for host-key flow.
#[allow(clippy::too_many_arguments)]
pub async fn establish_physical_connection(
    settings: &ConnectionSettings,
    scope: &RemoteEventScope,
    trust_request_id: TrustRequestId,
    jump_trust_request_id: TrustRequestId,
    known_hosts: Arc<Mutex<KnownHostsStore>>,
    trust_config: Arc<HostTrustConfig>,
    trust_registry: Arc<TrustRegistry>,
    keyboard_interactive_registry: Arc<KeyboardInteractiveRegistry>,
    next_keyboard_interactive_id: Arc<AtomicU64>,
    event_tx: flume::Sender<AppEvent>,
    connection_lost: CancellationToken,
    disconnect_cause: Arc<Mutex<Option<PhysicalDisconnectCause>>>,
    attempt_deadline: Arc<AttemptDeadline>,
    leader_cancel: CancellationToken,
) -> Result<client::Handle<ClientHandler>, ConnectFailure> {
    if settings.port == 0
        || settings.host.is_empty()
        || settings
            .host
            .chars()
            .any(|c| c.is_whitespace() || macsftp_core::is_bidi_or_control(c))
    {
        return Err(ConnectFailure::Connection(
            UserFacingError::new(
                ErrorCode::Unknown,
                "Invalid Server Address",
                "The server address or port is invalid.",
            )
            .with_retryable(false),
        ));
    }
    if settings.username.is_empty()
        || settings
            .username
            .chars()
            .any(|c| c.is_whitespace() || macsftp_core::is_bidi_or_control(c))
    {
        return Err(ConnectFailure::Connection(
            UserFacingError::new(
                ErrorCode::Unknown,
                "Invalid Username",
                "The username is invalid.",
            )
            .with_retryable(false),
        ));
    }

    match &settings.route {
        ResolvedConnectionRoute::Direct => {
            let stream = connect_tcp_stream(settings, trust_config.handshake_timeout).await?;
            establish_on_stream(
                stream,
                settings,
                scope,
                trust_request_id,
                known_hosts,
                trust_config,
                trust_registry,
                keyboard_interactive_registry,
                next_keyboard_interactive_id,
                event_tx,
                connection_lost,
                disconnect_cause,
                attempt_deadline,
                leader_cancel,
            )
            .await
        }
        ResolvedConnectionRoute::ProxyCommand { command } => {
            let stream = spawn_proxy_command(command, settings)?;
            establish_on_stream(
                stream,
                settings,
                scope,
                trust_request_id,
                known_hosts,
                trust_config,
                trust_registry,
                keyboard_interactive_registry,
                next_keyboard_interactive_id,
                event_tx,
                connection_lost,
                disconnect_cause,
                attempt_deadline,
                leader_cancel,
            )
            .await
        }
        ResolvedConnectionRoute::JumpHost {
            settings: jump_settings,
        } => {
            if !matches!(&jump_settings.route, ResolvedConnectionRoute::Direct) {
                return Err(ConnectFailure::Connection(UserFacingError::new(
                    ErrorCode::ChannelClosed,
                    "Invalid Intermediate Connection",
                    "The intermediate server’s saved connection must use Direct.",
                )));
            }
            let jump_stream =
                connect_tcp_stream(jump_settings, trust_config.handshake_timeout).await?;
            let jump_handle = establish_on_stream(
                jump_stream,
                jump_settings,
                scope,
                jump_trust_request_id,
                known_hosts.clone(),
                trust_config.clone(),
                trust_registry.clone(),
                keyboard_interactive_registry.clone(),
                next_keyboard_interactive_id.clone(),
                event_tx.clone(),
                connection_lost.clone(),
                disconnect_cause.clone(),
                attempt_deadline.clone(),
                leader_cancel.clone(),
            )
            .await?;
            let channel = bounded_handshake(
                trust_config.handshake_timeout,
                "opening intermediate channel",
                jump_handle.channel_open_direct_tcpip(
                    settings.host.clone(),
                    u32::from(settings.port),
                    "127.0.0.1",
                    0,
                ),
            )
            .await
            .map_err(|error| match error {
                HandshakePhaseError::TimedOut(phase) => {
                    ConnectFailure::Connection(handshake_timeout_error(phase))
                }
                HandshakePhaseError::Failed(_) => ConnectFailure::Connection(
                    UserFacingError::new(
                        ErrorCode::ChannelClosed,
                        "Server Couldn’t Be Reached",
                        "The intermediate server rejected the connection to your destination.",
                    )
                    .with_retryable(true),
                ),
            })?;
            let stream = JumpHostStream {
                stream: channel.into_stream(),
                _jump_handle: jump_handle,
            };
            establish_on_stream(
                stream,
                settings,
                scope,
                trust_request_id,
                known_hosts,
                trust_config,
                trust_registry,
                keyboard_interactive_registry,
                next_keyboard_interactive_id,
                event_tx,
                connection_lost,
                disconnect_cause,
                attempt_deadline,
                leader_cancel,
            )
            .await
        }
    }
}

/// Translate physical handshake mismatch details into a logical,
/// session-scoped `AppEvent`. Each logical caller supplies its own
/// authoritative `RemoteEventScope`; the physical `HostKeyMismatchDetails`
/// are scope-free so they can be cloned for every waiter on a pooled
/// handshake without collapsing their identities to the first caller.
pub fn host_key_mismatch_event(
    scope: RemoteEventScope,
    details: HostKeyMismatchDetails,
) -> AppEvent {
    AppEvent::HostKeyMismatch(HostKeyMismatch {
        scope,
        host: details.host,
        port: details.port,
        expected_fingerprint_sha256: details.expected_fingerprint_sha256,
        actual_fingerprint_sha256: details.actual_fingerprint_sha256,
    })
}

pub fn log_connect_failure(
    host: &str,
    port: u16,
    scope: &RemoteEventScope,
    failure: &ConnectFailure,
) {
    match failure {
        ConnectFailure::HostKeyMismatch(_) => {
            warn!(
                target: "macsftp_sftp::connection",
                host,
                port,
                tab_id = scope.tab_id.0,
                session_id = scope.session_id.0,
                session_epoch = scope.session_epoch,
                failure = "host_key_mismatch",
                "connection failed"
            );
        }
        ConnectFailure::TrustRejected => {
            info!(
                target: "macsftp_sftp::connection",
                host,
                port,
                tab_id = scope.tab_id.0,
                session_id = scope.session_id.0,
                session_epoch = scope.session_epoch,
                failure = "host_key_rejected",
                "connection aborted"
            );
        }
        ConnectFailure::TrustTimeout => {
            warn!(
                target: "macsftp_sftp::connection",
                host,
                port,
                tab_id = scope.tab_id.0,
                session_id = scope.session_id.0,
                session_epoch = scope.session_epoch,
                failure = "host_key_prompt_timeout",
                "connection failed"
            );
        }
        ConnectFailure::LeaderCancelled => {
            info!(
                target: "macsftp_sftp::connection",
                host,
                port,
                tab_id = scope.tab_id.0,
                session_id = scope.session_id.0,
                session_epoch = scope.session_epoch,
                failure = "leader_cancelled",
                "pooled handshake leader cancelled"
            );
        }
        ConnectFailure::AuthFailed(_) => {
            warn!(
                target: "macsftp_sftp::connection",
                host,
                port,
                tab_id = scope.tab_id.0,
                session_id = scope.session_id.0,
                session_epoch = scope.session_epoch,
                failure = "authentication_failed",
                "connection failed"
            );
        }
        ConnectFailure::Connection(error) => {
            let failure = if error.code == ErrorCode::LocalNetworkPermissionDenied {
                "local_network_permission_denied"
            } else {
                "network_or_protocol"
            };
            warn!(
                target: "macsftp_sftp::connection",
                host,
                port,
                tab_id = scope.tab_id.0,
                session_id = scope.session_id.0,
                session_epoch = scope.session_epoch,
                failure,
                "connection failed"
            );
        }
    }
}

fn private_key_file_name(path: &str) -> &str {
    std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("[unknown]")
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use ssh_key::{Algorithm, HashAlg};

    use super::{
        AppEvent, AttemptDeadline, ClientHandler, HandshakePhaseError, HostKeyMismatchDetails,
        MidSessionDisconnect, PhysicalDisconnectCause, TransportFailureKind,
        bounded_handshake_with_trust_prompt, classify_mid_session_disconnect, client_config,
        connect_tcp_stream, connection_error, expand_proxy_command, host_key_mismatch_event,
        private_key_file_name, sftp_connection_error, weak_rsa_host_key_bits,
        weak_rsa_host_key_error,
    };
    use crate::session_actor::HostTrustConfig;
    use crate::trust::TrustRegistry;
    use macsftp_core::{
        AuthCredential, ConnectionSettings, ErrorCode, RemoteEventScope, ResolvedConnectionRoute,
        SessionId, TabId, TrustRequestId,
    };
    use russh::client;
    #[allow(unused_imports)]
    use russh::client::Handler as _;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn connection_error_does_not_copy_untrusted_technical_detail() {
        let sensitive = russh::Error::InvalidConfig(
            "password=do-not-log /Users/alex/.ssh/private-key".to_string(),
        );

        let error = connection_error("example.com", 22, &sensitive);
        let rendered = format!(
            "{} {} {}",
            error.title,
            error.message,
            error.detail.as_deref().unwrap_or_default()
        );

        assert!(!rendered.contains("do-not-log"));
        assert!(!rendered.contains("/Users/alex/.ssh"));
    }

    #[test]
    fn connection_permission_denied_points_to_local_network_settings() {
        let transport_error = russh::Error::IO(io::Error::from(io::ErrorKind::PermissionDenied));

        let error = connection_error("10.0.0.10", 22, &transport_error);

        assert_eq!(
            error.code,
            macsftp_core::ErrorCode::LocalNetworkPermissionDenied
        );
        assert!(error.retryable);
        assert!(
            error
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("Local Network"))
        );
    }

    #[test]
    fn transport_failures_have_stable_redacted_log_labels() {
        let refused = russh::Error::IO(io::Error::from(io::ErrorKind::ConnectionRefused));

        assert_eq!(
            TransportFailureKind::from_russh_error(&refused).as_str(),
            "connection_refused"
        );
        assert_eq!(
            TransportFailureKind::from_russh_error(&russh::Error::ConnectionTimeout).as_str(),
            "timed_out"
        );
        assert_eq!(
            TransportFailureKind::from_russh_error(&russh::Error::Version).as_str(),
            "protocol_negotiation_failed"
        );
        assert_eq!(
            TransportFailureKind::from_russh_error(&russh::Error::NoCommonAlgo {
                kind: russh::AlgorithmKind::Key,
                ours: vec!["ssh-ed25519".to_string()],
                theirs: vec!["rsa-sha2-512".to_string()],
            })
            .as_str(),
            "host_key_algorithm_unsupported"
        );
    }

    #[test]
    fn client_advertises_only_rsa_sha2_host_key_algorithms() {
        let config = client_config();

        assert!(config.preferred.key.iter().any(|algorithm| matches!(
            algorithm,
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha512)
            }
        )));
        assert!(config.preferred.key.iter().any(|algorithm| matches!(
            algorithm,
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha256)
            }
        )));
        assert!(
            config
                .preferred
                .key
                .iter()
                .all(|algorithm| !matches!(algorithm, Algorithm::Rsa { hash: None }))
        );
    }

    #[test]
    fn client_config_enables_high_throughput_network_settings() {
        let config = client_config();

        assert_eq!(config.window_size, 16 * 1024 * 1024);
        assert!(config.nodelay);
        assert_eq!(config.channel_buffer_size, 512);
    }

    #[tokio::test]
    async fn connect_tcp_stream_enables_nodelay_on_socket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let port = listener.local_addr().expect("local addr").port();
        let settings = ConnectionSettings {
            host: "127.0.0.1".to_string(),
            port,
            username: "test".to_string(),
            auth: AuthCredential::Password {
                password: "secret".to_string(),
            },
            route: ResolvedConnectionRoute::Direct,
        };

        let stream = connect_tcp_stream(&settings, Duration::from_secs(5))
            .await
            .expect("tcp stream connects");

        assert!(stream.nodelay().expect("query nodelay status"));
    }

    #[test]
    fn weak_rsa_host_key_is_identified_by_bit_length() {
        let public_key = ssh_key::PublicKey::from_openssh(
            "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQDRlWNDvO+ijXnvpTOKXqqFDPe2SdQjjo2INk7DrpiRlhr0x4xGtl9prDIy/ETQfnT/a6W6/ljLyZNGQPqei6bvnUXq9iYfQM0O0miFYREV8fo0J6oEI++Tz3iuwVVWb6LKggTNeNT+h1rx0Rb9fG/YBTjVrt+7/bmU4OI3U47gXQ==",
        )
        .expect("static RSA host-key diagnostic vector must parse");

        assert_eq!(weak_rsa_host_key_bits(&public_key), Some(1024));

        let mut modulus_bytes = [0u8; 257];
        modulus_bytes[1] = 0x80;
        modulus_bytes[256] = 1;
        let modulus = ssh_key::Mpint::from_bytes(&modulus_bytes).expect("2048-bit modulus mpint");
        let exponent = ssh_key::Mpint::from_bytes(&[1, 0, 1]).expect("exponent mpint");
        let rsa = ssh_key::public::RsaPublicKey::new(exponent, modulus)
            .expect("synthetic 2048-bit RSA public key");
        let key_2048 = russh::keys::PublicKey::new(ssh_key::public::KeyData::Rsa(rsa), "");
        assert_eq!(weak_rsa_host_key_bits(&key_2048), None);
    }

    #[test]
    fn host_key_mismatch_event_uses_logical_scope() {
        let scope = RemoteEventScope::new(TabId(7), SessionId(3), 2);
        let details = HostKeyMismatchDetails {
            host: "example.com".to_string(),
            port: 22,
            expected_fingerprint_sha256: Some("SHA256:expected".to_string()),
            actual_fingerprint_sha256: "SHA256:actual".to_string(),
        };
        let event = host_key_mismatch_event(scope.clone(), details.clone());

        match event {
            AppEvent::HostKeyMismatch(mismatch) => {
                assert_eq!(mismatch.scope, scope, "event must carry the logical scope");
                assert_eq!(mismatch.host, details.host);
                assert_eq!(mismatch.port, details.port);
                assert_eq!(
                    mismatch.expected_fingerprint_sha256,
                    details.expected_fingerprint_sha256
                );
                assert_eq!(
                    mismatch.actual_fingerprint_sha256,
                    details.actual_fingerprint_sha256
                );
            }
            other => panic!("expected HostKeyMismatch, got {other:?}"),
        }
    }

    #[test]
    fn unsupported_host_key_algorithm_has_actionable_guidance() {
        let transport_error = russh::Error::NoCommonAlgo {
            kind: russh::AlgorithmKind::Key,
            ours: vec!["ssh-ed25519".to_string()],
            theirs: vec!["rsa-sha2-512".to_string()],
        };

        let error = connection_error("10.0.0.10", 8022, &transport_error);

        assert_eq!(error.title, "Unsupported Server Key");
        assert!(!error.retryable);
        assert!(
            error
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("Ed25519 or ECDSA"))
        );
    }

    #[test]
    fn sftp_connection_error_does_not_copy_untrusted_technical_detail() {
        let sensitive = "password=do-not-log /Users/alex/.ssh/private-key";

        let error = sftp_connection_error(
            "Could not start SFTP.",
            "The SFTP subsystem did not become ready.",
            &sensitive,
        );
        let rendered = format!(
            "{} {} {}",
            error.title,
            error.message,
            error.detail.as_deref().unwrap_or_default()
        );

        assert!(!rendered.contains("do-not-log"));
        assert!(!rendered.contains("/Users/alex/.ssh"));
    }

    #[test]
    fn private_key_log_label_omits_parent_directories() {
        assert_eq!(
            private_key_file_name("/Users/alex/.ssh/id_ed25519"),
            "id_ed25519"
        );
    }

    #[test]
    fn proxy_command_expansion_quotes_target_values() {
        let settings = macsftp_core::ConnectionSettings {
            host: "host'; touch /tmp/never".into(),
            port: 2200,
            username: "user name".into(),
            auth: macsftp_core::AuthCredential::KeyboardInteractive,
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };
        assert_eq!(
            expand_proxy_command("proxy --host %h --port %p --user %r %%", &settings),
            "proxy --host 'host'\\''; touch /tmp/never' --port 2200 --user 'user name' %"
        );
    }

    #[test]
    fn local_teardown_disconnect_is_not_logged_as_an_incident() {
        // Dropping a handle or shutting the runtime down surfaces here as
        // the same `Error::Disconnect` sentinel; it must stay unlogged so
        // real mid-session drops stay visible in the WARN stream.
        let reason = client::DisconnectReason::Error(russh::Error::Disconnect);

        assert!(classify_mid_session_disconnect(&reason).is_none());
    }

    #[test]
    fn keepalive_timeout_is_classified_as_transport_timeout() {
        let reason = client::DisconnectReason::Error(russh::Error::KeepaliveTimeout);

        match classify_mid_session_disconnect(&reason) {
            Some(MidSessionDisconnect::TransportFailed("timed_out")) => {}
            other => panic!("expected TransportFailed(\"timed_out\"), got {other:?}"),
        }
    }

    #[test]
    fn server_disconnect_keeps_only_the_enumerated_reason_code() {
        // The wire message text is untrusted third-party content and must
        // never reach the log; only the bounded reason-code enum may pass.
        let reason =
            client::DisconnectReason::ReceivedDisconnect(russh::client::RemoteDisconnectInfo {
                reason_code: russh::Disconnect::ConnectionLost,
                message: "free-form server text that must not be logged".to_string(),
                lang_tag: "en-US".to_string(),
            });

        match classify_mid_session_disconnect(&reason) {
            Some(MidSessionDisconnect::ServerClosed(russh::Disconnect::ConnectionLost)) => {}
            other => panic!("expected ServerClosed(ConnectionLost), got {other:?}"),
        }
    }

    #[test]
    fn each_physical_cause_maps_to_a_distinct_user_facing_code() {
        let reason = PhysicalDisconnectCause::ServerClosed.disconnect_reason();
        let macsftp_core::DisconnectReason::Error(error) = reason else {
            panic!("physical causes must map to DisconnectReason::Error")
        };
        assert_eq!(error.code, ErrorCode::ServerDisconnected);
        assert_eq!(error.title, "Server Disconnected");

        let reason = PhysicalDisconnectCause::NetworkTimeout.disconnect_reason();
        let macsftp_core::DisconnectReason::Error(error) = reason else {
            panic!("physical causes must map to DisconnectReason::Error")
        };
        assert_eq!(error.code, ErrorCode::NetworkTimeout);
        assert!(error.retryable);

        let reason = PhysicalDisconnectCause::NetworkError.disconnect_reason();
        let macsftp_core::DisconnectReason::Error(error) = reason else {
            panic!("physical causes must map to DisconnectReason::Error")
        };
        assert_eq!(error.code, ErrorCode::NetworkError);
    }

    fn test_handler() -> ClientHandler {
        ClientHandler {
            host: "example.com".to_string(),
            port: 22,
            scope: RemoteEventScope::new(TabId(1), SessionId(1), 1),
            trust_request_id: TrustRequestId(1),
            known_hosts: Arc::new(Mutex::new(crate::known_hosts::KnownHostsStore::empty())),
            trust_config: Arc::new(HostTrustConfig::new(
                PathBuf::from("/tmp/known_hosts"),
                None,
            )),
            trust_registry: Arc::new(TrustRegistry::new()),
            event_tx: flume::unbounded().0,
            rejection: Arc::new(Mutex::new(None)),
            connection_lost: CancellationToken::new(),
            disconnect_cause: Arc::new(Mutex::new(None)),
            trust_prompt_started: Arc::new(tokio::sync::Notify::new()),
            leader_cancel: CancellationToken::new(),
            tailscale_ssh: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum FakeAuthPolicy {
        AcceptNone,
        DenyNone,
        /// Tailscale's `user+password` workaround: `none` partially succeeds
        /// and any password completes sign-in.
        NoneThenAnyPassword,
        PasswordOnly,
    }

    struct FakeAuthServer {
        policy: FakeAuthPolicy,
        attempts: Arc<Mutex<Vec<&'static str>>>,
    }

    impl FakeAuthServer {
        fn record(&self, method: &'static str) {
            self.attempts
                .lock()
                .expect("attempt log lock should not be poisoned")
                .push(method);
        }
    }

    impl russh::server::Handler for FakeAuthServer {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
            use russh::server::Auth;
            self.record("none");
            Ok(match self.policy {
                FakeAuthPolicy::AcceptNone => Auth::Accept,
                FakeAuthPolicy::DenyNone => Auth::Reject {
                    proceed_with_methods: Some(russh::MethodSet::empty()),
                    partial_success: true,
                },
                FakeAuthPolicy::NoneThenAnyPassword => Auth::Reject {
                    proceed_with_methods: Some((&[russh::MethodKind::Password][..]).into()),
                    partial_success: true,
                },
                FakeAuthPolicy::PasswordOnly => Auth::reject(),
            })
        }

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            self.record("password");
            Ok(match self.policy {
                FakeAuthPolicy::DenyNone => russh::server::Auth::reject(),
                _ => russh::server::Auth::Accept,
            })
        }
    }

    async fn connect_to_fake_auth_server(
        label: &str,
        server_id: &'static str,
        policy: FakeAuthPolicy,
        auth: AuthCredential,
    ) -> (Result<(), super::ConnectFailure>, Vec<&'static str>) {
        let host_key = russh::keys::PrivateKey::from(
            russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[7u8; 32]),
        );
        let known_hosts_path = std::env::temp_dir().join(format!(
            "macsftp-tailscale-auth-{label}-{}",
            std::process::id()
        ));
        let mut known_hosts = crate::known_hosts::KnownHostsStore::empty();
        known_hosts
            .add_trusted("127.0.0.1", 22, host_key.public_key(), &known_hosts_path)
            .expect("fake server host key should be trusted");

        let attempts = Arc::new(Mutex::new(Vec::new()));
        let mut config = russh::server::Config::default();
        config.server_id = russh::SshId::Standard(server_id.into());
        config.keys = vec![host_key];
        config.auth_rejection_time = Duration::ZERO;
        config.auth_rejection_time_initial = Some(Duration::ZERO);
        let config = Arc::new(config);
        let server = FakeAuthServer {
            policy,
            attempts: attempts.clone(),
        };
        let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let session = russh::server::run_stream(config, server_stream, server)
                .await
                .expect("fake server handshake should succeed");
            if let Err(error) = session.await {
                eprintln!("fake server session ended: {error}");
            }
        });

        let settings = ConnectionSettings {
            host: "127.0.0.1".to_string(),
            port: 22,
            username: "tester".to_string(),
            auth,
            route: ResolvedConnectionRoute::Direct,
        };
        let mut trust_config = HostTrustConfig::new(known_hosts_path.clone(), None);
        trust_config.handshake_timeout = Duration::from_secs(10);
        let result = super::establish_on_stream(
            client_stream,
            &settings,
            &RemoteEventScope::new(TabId(1), SessionId(1), 1),
            TrustRequestId(1),
            Arc::new(Mutex::new(known_hosts)),
            Arc::new(trust_config),
            Arc::new(TrustRegistry::new()),
            Arc::new(crate::keyboard_interactive::KeyboardInteractiveRegistry::new()),
            Arc::new(std::sync::atomic::AtomicU64::new(1)),
            flume::bounded(8).0,
            CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            Arc::new(AttemptDeadline::new(
                std::time::Instant::now() + Duration::from_secs(60),
            )),
            CancellationToken::new(),
        )
        .await
        .map(drop);
        server_task.abort();
        std::fs::remove_file(&known_hosts_path).expect("temporary known_hosts should be removed");
        let attempts = attempts
            .lock()
            .expect("attempt log lock should not be poisoned")
            .clone();
        (result, attempts)
    }

    fn fake_password() -> AuthCredential {
        AuthCredential::Password {
            password: "unused".to_string(),
        }
    }

    #[tokio::test]
    async fn tailscale_ssh_signs_in_without_sending_credentials() {
        for (label, auth) in [
            ("password", fake_password()),
            ("interactive", AuthCredential::KeyboardInteractive),
            (
                "agent",
                AuthCredential::SshAgent {
                    socket_path: Some("/nonexistent/macsftp-agent.sock".to_string()),
                },
            ),
            (
                "key",
                AuthCredential::PrivateKey {
                    key_path: "/nonexistent/macsftp-key".into(),
                    passphrase: None,
                },
            ),
        ] {
            let (result, attempts) = connect_to_fake_auth_server(
                label,
                "SSH-2.0-Tailscale",
                FakeAuthPolicy::AcceptNone,
                auth,
            )
            .await;
            assert!(result.is_ok(), "{label}: {result:?}");
            assert_eq!(attempts, vec!["none"], "{label}");
        }
    }

    #[tokio::test]
    async fn tailscale_ssh_denial_is_an_auth_failure() {
        let (result, attempts) = connect_to_fake_auth_server(
            "denied",
            "SSH-2.0-Tailscale",
            FakeAuthPolicy::DenyNone,
            fake_password(),
        )
        .await;
        assert!(
            matches!(result, Err(super::ConnectFailure::AuthFailed(_))),
            "{result:?}"
        );
        assert_eq!(attempts, vec!["none"]);
    }

    #[tokio::test]
    async fn tailscale_ssh_completes_forced_password_step() {
        let (result, attempts) = connect_to_fake_auth_server(
            "forced",
            "SSH-2.0-Tailscale",
            FakeAuthPolicy::NoneThenAnyPassword,
            AuthCredential::KeyboardInteractive,
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(attempts, vec!["none", "password"]);
    }

    #[test]
    fn tailscale_ssh_id_matches_only_tailscale() {
        assert!(super::is_tailscale_ssh_id(b"SSH-2.0-Tailscale"));
        assert!(super::is_tailscale_ssh_id(b"SSH-2.0-Tailscale_1.40.0"));
        assert!(!super::is_tailscale_ssh_id(b"SSH-2.0-Tailscaleish"));
        assert!(!super::is_tailscale_ssh_id(b"SSH-2.0-OpenSSH_9.9"));
    }

    #[tokio::test]
    async fn ordinary_server_skips_none_authentication() {
        let (result, attempts) = connect_to_fake_auth_server(
            "ordinary",
            "SSH-2.0-OpenSSH_9.9",
            FakeAuthPolicy::PasswordOnly,
            fake_password(),
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(attempts, vec!["password"]);
    }

    #[tokio::test]
    async fn check_server_key_aborts_immediately_when_leader_cancelled_before_prompt() {
        use russh::client::Handler;
        use russh::keys::ssh_key::private::Ed25519Keypair;

        let mut handler = test_handler();
        let (event_tx, event_rx) = flume::bounded(8);
        handler.event_tx = event_tx;
        handler.leader_cancel.cancel();

        let keypair = Ed25519Keypair::from_seed(&[42u8; 32]);
        let server_key = russh::keys::PublicKey::from(keypair.public);
        let server_identity = russh::keys::PublicKeyOrCertificate::from(server_key);

        let accepted = handler
            .check_server_key(&server_identity)
            .await
            .expect("check_server_key should return Ok(false)");
        assert!(
            !accepted,
            "cancelled leader must reject unknown host key immediately"
        );
        assert!(
            event_rx.try_recv().is_err(),
            "cancelled leader must not emit HostKeyUnknown for a dead tab"
        );
        assert!(
            matches!(
                *handler.rejection.lock().expect("lock rejection"),
                Some(super::HostKeyRejection::LeaderCancelled)
            ),
            "rejection must be recorded as LeaderCancelled for follower handoff"
        );
    }

    #[tokio::test]
    async fn check_server_key_rejects_weak_rsa_without_trust_or_mismatch_prompt() {
        use russh::client::Handler;

        let public_key = russh::keys::PublicKey::from_openssh(
            "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQDRlWNDvO+ijXnvpTOKXqqFDPe2SdQjjo2INk7DrpiRlhr0x4xGtl9prDIy/ETQfnT/a6W6/ljLyZNGQPqei6bvnUXq9iYfQM0O0miFYREV8fo0J6oEI++Tz3iuwVVWb6LKggTNeNT+h1rx0Rb9fG/YBTjVrt+7/bmU4OI3U47gXQ==",
        )
        .expect("static 1024-bit RSA key parses");

        let temp_dir =
            std::env::temp_dir().join(format!("macsftp-weak-rsa-test-{}", std::process::id()));
        std::fs::create_dir_all(&temp_dir).expect("create temp dir");
        let known_hosts_path = temp_dir.join("known_hosts");
        std::fs::write(
            &known_hosts_path,
            format!(
                "example.com {}\n",
                public_key.to_openssh().expect("openssh encoding")
            ),
        )
        .expect("write pinned weak key to known_hosts");

        for pinned in [false, true] {
            let mut handler = test_handler();
            if pinned {
                handler.known_hosts = Arc::new(Mutex::new(
                    crate::known_hosts::KnownHostsStore::load(&known_hosts_path, None),
                ));
            }
            let (event_tx, event_rx) = flume::bounded(8);
            handler.event_tx = event_tx;

            let server_identity = russh::keys::PublicKeyOrCertificate::from(public_key.clone());
            let accepted = handler
                .check_server_key(&server_identity)
                .await
                .expect("weak RSA check returns Ok(false)");
            assert!(
                !accepted,
                "weak RSA host key must be rejected (pinned={pinned})"
            );
            assert!(
                event_rx.try_recv().is_err(),
                "weak RSA rejection must not emit trust or mismatch prompt events"
            );
            assert_eq!(
                *handler.rejection.lock().expect("lock rejection"),
                Some(super::HostKeyRejection::WeakRsa { rsa_bits: 1024 })
            );
        }
        std::fs::remove_dir_all(&temp_dir).expect("remove temp dir");

        let error = weak_rsa_host_key_error(1024);
        assert!(!error.retryable);
        assert!(error.message.contains("2048"));
    }

    #[tokio::test]
    async fn server_disconnect_records_cause_before_cancelling_token() {
        // The actor reads the cause only after waking up on the cancelled
        // token, so recording must happen strictly before cancellation —
        // otherwise it races and users see an unclassified disconnect.
        let mut handler = test_handler();
        let reason =
            client::DisconnectReason::ReceivedDisconnect(russh::client::RemoteDisconnectInfo {
                reason_code: russh::Disconnect::ByApplication,
                message: "free-form text".to_string(),
                lang_tag: "en-US".to_string(),
            });

        handler.disconnected(reason).await.expect("must succeed");

        assert!(handler.connection_lost.is_cancelled());
        let recorded = handler
            .disconnect_cause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(*recorded, Some(PhysicalDisconnectCause::ServerClosed));
    }

    #[tokio::test]
    async fn keepalive_timeout_records_network_timeout_cause() {
        let mut handler = test_handler();
        let reason = client::DisconnectReason::Error(russh::Error::KeepaliveTimeout);

        let result = handler
            .disconnected(reason)
            .await
            .expect_err("transport errors must propagate");

        assert!(matches!(result, russh::Error::KeepaliveTimeout));
        let recorded = handler
            .disconnect_cause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(*recorded, Some(PhysicalDisconnectCause::NetworkTimeout));
    }

    #[tokio::test]
    async fn local_teardown_records_no_cause() {
        // The Error::Disconnect sentinel means macSFTP closed the connection
        // itself; no incident cause must be recorded for it.
        let mut handler = test_handler();
        let reason = client::DisconnectReason::Error(russh::Error::Disconnect);

        handler
            .disconnected(reason)
            .await
            .expect_err("sentinel must propagate as error");

        let recorded = handler
            .disconnect_cause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(*recorded, None);
    }
    /// A peer that never answers must still fail at the initial bound: the
    /// prompt extension is only allowed after the handler reports that it is
    /// waiting for the user.
    #[tokio::test]
    async fn handshake_bound_times_out_a_silent_peer() {
        let prompt_started = Arc::new(Notify::new());
        let started = std::time::Instant::now();

        let error = bounded_handshake_with_trust_prompt::<u8>(
            Duration::from_millis(50),
            Duration::from_secs(30),
            prompt_started,
            "the SSH handshake",
            None,
            std::future::pending(),
        )
        .await
        .expect_err("a silent future must hit the phase bound");

        assert!(matches!(
            error,
            HandshakePhaseError::TimedOut("the SSH handshake")
        ));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the test must not wait for the prompt bound"
        );
    }

    /// The trust prompt may outlive the peer-facing bound: once the handler
    /// reports the prompt, the deadline moves to `timeout + prompt_timeout`.
    #[tokio::test]
    async fn handshake_bound_excludes_a_slow_trust_prompt() {
        let prompt_started = Arc::new(Notify::new());
        let notify = Arc::clone(&prompt_started);

        // Open the prompt window well inside the initial bound, then answer
        // long after it: without the extension this would already have timed
        // out, and with it the future must still succeed.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            notify.notify_one();
        });

        let result = bounded_handshake_with_trust_prompt::<u8>(
            Duration::from_millis(50),
            Duration::from_secs(5),
            prompt_started,
            "the SSH handshake",
            None,
            async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                Ok(7)
            },
        )
        .await;

        assert_eq!(result.ok(), Some(7));
    }

    /// After the prompt window opens, a peer that goes silent again is still
    /// bounded by `timeout + prompt_timeout`; the extension must not make the
    /// handshake unbounded.
    #[tokio::test]
    async fn handshake_bound_after_prompt_still_expires() {
        let prompt_started = Arc::new(Notify::new());
        prompt_started.notify_one();

        let error = bounded_handshake_with_trust_prompt::<u8>(
            Duration::from_millis(50),
            Duration::from_millis(100),
            prompt_started,
            "the SSH handshake",
            None,
            std::future::pending(),
        )
        .await
        .expect_err("a silent peer must still time out after the prompt window");

        assert!(matches!(
            error,
            HandshakePhaseError::TimedOut("the SSH handshake")
        ));
    }

    #[tokio::test]
    async fn handshake_bound_with_attempt_deadline_extends_on_prompt() {
        let prompt_started = Arc::new(Notify::new());
        let notify = Arc::clone(&prompt_started);
        let attempt_deadline =
            AttemptDeadline::new(std::time::Instant::now() + Duration::from_secs(1));
        let deadline_clone = attempt_deadline.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            notify.notify_one();
        });

        let before = attempt_deadline.get();
        let result = bounded_handshake_with_trust_prompt::<u8>(
            Duration::from_millis(50),
            Duration::from_secs(5),
            prompt_started,
            "the SSH handshake",
            Some(&deadline_clone),
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(1)
            },
        )
        .await;

        assert_eq!(result.ok(), Some(1));
        assert!(attempt_deadline.get() >= before + Duration::from_secs(5));
    }

    mod proptest_invariants {
        use super::*;
        use proptest::prelude::*;

        /// Minimal POSIX single-quote unescaper for the exact output of `shell_quote`.
        fn unquote_posix_single(quoted: &str) -> Option<String> {
            let inner = quoted.strip_prefix('\'')?.strip_suffix('\'')?;
            let mut out = String::new();
            let mut rest = inner;
            while let Some(idx) = rest.find('\'') {
                out.push_str(&rest[..idx]);
                rest = rest[idx..].strip_prefix("'\\''")?;
                out.push('\'');
            }
            out.push_str(rest);
            Some(out)
        }

        proptest! {
            #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
            #[test]
            fn inv_expand_proxy_command_faithfully_shell_quotes_arbitrary_host_and_user(
                host in "[^\0]{1,24}",
                username in "[^\0]{1,24}",
                port in 1u16..=65535u16,
            ) {
                let settings = ConnectionSettings {
                    host: host.clone(),
                    port,
                    username: username.clone(),
                    auth: AuthCredential::KeyboardInteractive,
                    route: ResolvedConnectionRoute::Direct,
                };
                let expanded_h = expand_proxy_command("%h", &settings);
                let expanded_r = expand_proxy_command("%r", &settings);
                let expanded_p = expand_proxy_command("%p", &settings);

                prop_assert_eq!(unquote_posix_single(&expanded_h), Some(host));
                prop_assert_eq!(unquote_posix_single(&expanded_r), Some(username));
                prop_assert_eq!(expanded_p, port.to_string());
                prop_assert_eq!(expand_proxy_command("%%h", &settings), "%h");
            }
        }
    }
}
