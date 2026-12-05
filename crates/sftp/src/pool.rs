use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use macsftp_core::{
    AppEvent, AuthCredential, ConnectionKey, ConnectionPoolIdentity, ConnectionSettings,
    RemoteEventScope, ResolvedConnectionRoute, TrustRequestId,
};
use russh::client;
use russh_sftp::client::SftpSession;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::keyboard_interactive::KeyboardInteractiveRegistry;
use crate::known_hosts::KnownHostsStore;
use crate::physical_connection::{
    AttemptDeadline, ClientHandler, ConnectFailure, PhysicalDisconnectCause,
    establish_physical_connection, handshake_timeout_error, sftp_connection_error,
};
use crate::session_actor::HostTrustConfig;
use crate::trust::TrustRegistry;

pub(crate) const DEFAULT_MAX_CHANNELS_PER_CONNECTION: usize = 9;
/// Minimum channel cap per connection: 1 browsing session + 1 transfer channel.
/// Lowering below 2 would starve all transfers while a browsing tab is open.
pub(crate) const MIN_CHANNELS_PER_CONNECTION: usize = 2;

/// Availability of `needed` concurrent transfer channels on a [`SharedConnection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransferChannelBudget {
    /// Channels can be reserved right now.
    Ready,
    /// Temporary contention with other running transfers; wait and re-check.
    Wait,
    /// Even with zero running transfers, `browsing_channels + needed` exceeds
    /// the connection's `transfer_channel_ceiling`, so the job can never start.
    ExceedsCeiling,
}

pub struct SharedConnection {
    pub connection_key: ConnectionKey,
    pub handle: client::Handle<ClientHandler>,
    pub remote_root: String,
    pub host_port_string: String,
    pub active_channels: AtomicUsize,
    pub active_transfer_channels: AtomicUsize,
    pub max_transfer_channels: AtomicUsize,
    pub transfer_channel_ceiling: AtomicUsize,
    pub last_used: Mutex<Instant>,
    pub connection_lost: CancellationToken,
    /// Classified cause of the physical drop, recorded by the russh
    /// handler before `connection_lost` fires (see `ClientHandler`).
    pub disconnect_cause: Arc<std::sync::Mutex<Option<PhysicalDisconnectCause>>>,
}

impl SharedConnection {
    /// Evaluate whether `needed` transfer channels can be reserved right now
    /// (1 for single-server transfers or each side of a cross-server relay,
    /// 2 for a same-server `Remote -> Remote` relay).
    pub(crate) fn transfer_channel_budget(&self, needed: usize) -> TransferChannelBudget {
        use std::sync::atomic::Ordering;
        let active_total = self.active_channels.load(Ordering::Acquire);
        let active_transfers = self.active_transfer_channels.load(Ordering::Acquire);
        let browsing = active_total.saturating_sub(active_transfers);
        let ceiling = self.transfer_channel_ceiling.load(Ordering::Acquire);
        if browsing.saturating_add(needed) > ceiling {
            return TransferChannelBudget::ExceedsCeiling;
        }
        let mut cap = self
            .max_transfer_channels
            .load(Ordering::Acquire)
            .min(ceiling);
        // Prevent slow-start deadlock: when no transfer is currently active on
        // this connection, allow the first transfer (including a 2-channel
        // same-server relay alongside open browsing tabs) to start so long as
        // it fits under the negotiated ceiling.
        if active_transfers == 0 {
            cap = cap.max(browsing.saturating_add(needed)).min(ceiling);
        }
        if active_total.saturating_add(needed) <= cap {
            TransferChannelBudget::Ready
        } else {
            TransferChannelBudget::Wait
        }
    }

    /// Atomically account for `count` newly started transfer channels and return
    /// the resulting total `active_channels` (`active_at_start`).
    pub(crate) fn reserve_transfer_channels(&self, count: usize) -> usize {
        use std::sync::atomic::Ordering;
        self.active_transfer_channels
            .fetch_add(count, Ordering::AcqRel);
        self.active_channels.fetch_add(count, Ordering::AcqRel) + count
    }

    /// Release `count` previously reserved transfer channels and stamp `last_used`.
    pub(crate) fn release_transfer_channels(&self, count: usize) {
        use std::sync::atomic::Ordering;
        self.active_transfer_channels
            .fetch_sub(count, Ordering::AcqRel);
        self.active_channels.fetch_sub(count, Ordering::AcqRel);
        if let Ok(mut last_used) = self.last_used.lock() {
            *last_used = Instant::now();
        }
    }
    /// Halve the per-connection transfer channel cap (down to
    /// [`MIN_CHANNELS_PER_CONNECTION`]) when a concurrent channel or SFTP
    /// request fails under multi-channel load, and lock the ceiling so
    /// slow-start does not ramp back into failure.
    /// Returns `Some(new_cap)` if the cap was lowered.
    pub fn reduce_transfer_concurrency(&self, observed_channels: usize) -> Option<usize> {
        if observed_channels <= MIN_CHANNELS_PER_CONNECTION {
            return None;
        }
        let mut next_cap = MIN_CHANNELS_PER_CONNECTION;
        let updated = self.max_transfer_channels.fetch_update(
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
            |current| {
                if current <= MIN_CHANNELS_PER_CONNECTION {
                    return None;
                }
                let target = (observed_channels / 2)
                    .min(current / 2)
                    .max(MIN_CHANNELS_PER_CONNECTION);
                if target >= current {
                    return None;
                }
                next_cap = target;
                Some(target)
            },
        );
        if updated.is_ok() {
            let _ = self
                .transfer_channel_ceiling
                .fetch_min(next_cap, std::sync::atomic::Ordering::AcqRel);
            Some(next_cap)
        } else {
            None
        }
    }

    /// Cap both `max_transfer_channels` and `transfer_channel_ceiling` to at
    /// most `max_channels` (clamped to [`MIN_CHANNELS_PER_CONNECTION`]).
    pub fn cap_transfer_concurrency(&self, max_channels: usize) {
        let cap = max_channels.max(MIN_CHANNELS_PER_CONNECTION);
        let _ = self
            .transfer_channel_ceiling
            .fetch_min(cap, std::sync::atomic::Ordering::AcqRel);
        let _ = self
            .max_transfer_channels
            .fetch_min(cap, std::sync::atomic::Ordering::AcqRel);
    }

    /// Gradually ramp up per-connection transfer concurrency (`2 -> 4 -> 8 -> 9`)
    /// on successful completions, bounded by `transfer_channel_ceiling`.
    pub fn record_transfer_success(&self) {
        let ceiling = self
            .transfer_channel_ceiling
            .load(std::sync::atomic::Ordering::Acquire);
        let _ = self.max_transfer_channels.fetch_update(
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
            |current| {
                if current >= ceiling {
                    return None;
                }
                Some(
                    (current.saturating_mul(2))
                        .min(ceiling)
                        .max(MIN_CHANNELS_PER_CONNECTION),
                )
            },
        );
    }
}

impl std::fmt::Debug for SharedConnection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SharedConnection")
            .field("host_port", &self.host_port_string)
            .field(
                "active_channels",
                &self
                    .active_channels
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

pub enum PoolEntry {
    Connecting {
        receiver: broadcast::Receiver<Result<Arc<SharedConnection>, ConnectFailure>>,
        /// When this attempt started.
        started_at: Instant,
        /// Maximum allowable deadline for this attempt across all phases and
        /// human trust/interactive prompts.
        deadline: Arc<AttemptDeadline>,
        /// Identifies this attempt within the manager. A superseded attempt
        /// that finishes late must not overwrite or remove the entry a newer
        /// attempt installed for the same connection key.
        attempt: u64,
    },
    Connected(Arc<SharedConnection>),
}

/// Compute the real peer-phases deadline budget for an attempt based on its route and auth.
///
/// This accounts for every peer-facing step across all hops (TCP connect, SSH
/// transport/handshake, authentication negotiation, SFTP subsystem setup, and
/// intermediate jump-host steps). It does not include human-in-the-loop waits
/// (trust prompts, keyboard-interactive answers); those extend the deadline
/// dynamically when the prompt actually begins.
pub fn compute_attempt_peer_budget(
    settings: &ConnectionSettings,
    handshake_timeout: Duration,
) -> Duration {
    fn auth_peer_phases(auth: &AuthCredential) -> u32 {
        match auth {
            AuthCredential::Password { .. } => 3, // password + possible kbd-interactive fallback
            AuthCredential::PrivateKey { .. } => 4, // rsa negotiation + publickey + possible kbd fallback
            AuthCredential::KeyboardInteractive => 4, // start + up to 3 prompt rounds
            AuthCredential::SshAgent { .. } => 11,  // connect + list + rsa neg + up to 8 keys
        }
    }

    let mut phases: u32 = 0;
    match &settings.route {
        ResolvedConnectionRoute::Direct => {
            phases += 1; // TCP connect
            phases += 1; // SSH transport / handshake
            phases += auth_peer_phases(&settings.auth);
        }
        ResolvedConnectionRoute::ProxyCommand { .. } => {
            phases += 1; // SSH transport / handshake
            phases += auth_peer_phases(&settings.auth);
        }
        ResolvedConnectionRoute::JumpHost {
            settings: jump_settings,
        } => {
            phases += 1; // Jump TCP connect
            phases += 1; // Jump SSH transport / handshake
            phases += auth_peer_phases(&jump_settings.auth);
            phases += 1; // channel_open_direct_tcpip
            phases += 1; // Target SSH transport / handshake
            phases += auth_peer_phases(&settings.auth);
        }
    }

    phases += 4; // open session channel, request subsystem, sftp init, remote home
    handshake_timeout * phases
}

/// Drop guard that cleans up a `Connecting` entry if the attempt task terminates
/// prematurely (panic, cancellation, abort, or error before marking connected).
struct AttemptGuard {
    manager: Arc<ConnectionManager>,
    key: ConnectionKey,
    attempt: u64,
    completed: bool,
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.manager.abandon_attempt(&self.key, self.attempt);
        }
    }
}

pub struct ConnectionManager {
    pool: Mutex<HashMap<ConnectionKey, PoolEntry>>,
    idle_timeout: Duration,
    keyboard_interactive_registry: Arc<KeyboardInteractiveRegistry>,
    next_keyboard_interactive_id: Arc<AtomicU64>,
    next_trust_id: Arc<AtomicU64>,
    next_attempt: AtomicU64,
}

impl ConnectionManager {
    pub fn new() -> Self {
        Self::with_keyboard_interactive(
            Arc::new(KeyboardInteractiveRegistry::new()),
            Arc::new(AtomicU64::new(1)),
            Arc::new(AtomicU64::new(1)),
        )
    }

    pub fn with_keyboard_interactive(
        keyboard_interactive_registry: Arc<KeyboardInteractiveRegistry>,
        next_keyboard_interactive_id: Arc<AtomicU64>,
        next_trust_id: Arc<AtomicU64>,
    ) -> Self {
        Self {
            pool: Mutex::new(HashMap::new()),
            idle_timeout: Duration::from_secs(30),
            keyboard_interactive_registry,
            next_keyboard_interactive_id,
            next_trust_id,
            next_attempt: AtomicU64::new(1),
        }
    }

    /// Trust, known_hosts, and event plumbing are co-required for handshake.
    #[allow(clippy::too_many_arguments)]
    pub fn get_or_connect(
        self: &Arc<Self>,
        settings: &ConnectionSettings,
        pool_identity: &ConnectionPoolIdentity,
        scope: &RemoteEventScope,
        known_hosts: Arc<Mutex<KnownHostsStore>>,
        trust_config: Arc<HostTrustConfig>,
        trust_registry: Arc<TrustRegistry>,
        event_tx: flume::Sender<AppEvent>,
    ) -> broadcast::Receiver<Result<Arc<SharedConnection>, ConnectFailure>> {
        let key = ConnectionKey::new(settings, pool_identity.clone());
        let mut pool = self
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if matches!(
            pool.get(&key),
            Some(PoolEntry::Connected(shared)) if shared.connection_lost.is_cancelled()
        ) {
            pool.remove(&key);
        }

        if let Some(PoolEntry::Connecting {
            receiver, deadline, ..
        }) = pool.get(&key)
        {
            if deadline.is_expired() {
                warn!(
                    target: "macsftp_sftp::connection",
                    host = settings.host.as_str(),
                    port = settings.port,
                    "discarding a stalled pooled connection attempt"
                );
                pool.remove(&key);
            } else {
                info!(
                    target: "macsftp_sftp::connection",
                    host = settings.host.as_str(),
                    port = settings.port,
                    tab_id = scope.tab_id.0,
                    session_id = scope.session_id.0,
                    session_epoch = scope.session_epoch,
                    "waiting for an in-progress pooled SSH connection"
                );
                return receiver.resubscribe();
            }
        }

        // A still-fresh `Connecting` entry was returned above; anything left
        // that is not `Connected` is stale and gets replaced by this attempt.
        if let Some(PoolEntry::Connected(shared)) = pool.get(&key) {
            info!(
                target: "macsftp_sftp::connection",
                host = settings.host.as_str(),
                port = settings.port,
                tab_id = scope.tab_id.0,
                session_id = scope.session_id.0,
                session_epoch = scope.session_epoch,
                "reusing an authenticated pooled SSH connection"
            );
            let (tx, rx) = broadcast::channel(1);
            let _ = tx.send(Ok(shared.clone()));
            return rx;
        }
        pool.remove(&key);

        let (tx, rx) = broadcast::channel(1);
        let attempt = self
            .next_attempt
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let peer_budget = compute_attempt_peer_budget(settings, trust_config.handshake_timeout);
        let attempt_deadline = Arc::new(AttemptDeadline::new(Instant::now() + peer_budget));

        pool.insert(
            key.clone(),
            PoolEntry::Connecting {
                receiver: rx.resubscribe(),
                started_at: Instant::now(),
                deadline: attempt_deadline.clone(),
                attempt,
            },
        );

        let watcher_manager = Arc::downgrade(self);
        let watcher_key = key.clone();
        let watcher_deadline = attempt_deadline.clone();
        tokio::spawn(async move {
            loop {
                let deadline = watcher_deadline.get();
                let now = Instant::now();
                if now >= deadline {
                    if let Some(manager) = watcher_manager.upgrade() {
                        manager.reap_stale_attempt(&watcher_key, attempt);
                    }
                    break;
                }
                tokio::time::sleep(deadline - now).await;
            }
        });

        let settings = settings.clone();
        let scope = scope.clone();
        let trust_request_id = TrustRequestId(
            self.next_trust_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        );
        let jump_trust_request_id = TrustRequestId(
            self.next_trust_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        );

        let manager = self.clone();
        let key_clone = key.clone();
        let setup_timeout = trust_config.handshake_timeout;
        let attempt_deadline_for_task = attempt_deadline.clone();
        tokio::spawn(async move {
            let mut guard = AttemptGuard {
                manager: manager.clone(),
                key: key_clone.clone(),
                attempt,
                completed: false,
            };
            let connection_lost = CancellationToken::new();
            let disconnect_cause = Arc::new(std::sync::Mutex::new(None));
            let result = async {
                let handle = establish_physical_connection(
                    &settings,
                    &scope,
                    trust_request_id,
                    jump_trust_request_id,
                    known_hosts,
                    trust_config,
                    trust_registry,
                    manager.keyboard_interactive_registry.clone(),
                    manager.next_keyboard_interactive_id.clone(),
                    event_tx,
                    connection_lost.clone(),
                    disconnect_cause.clone(),
                    attempt_deadline_for_task,
                )
                .await?;

                info!(
                    target: "macsftp_sftp::connection",
                    host = settings.host.as_str(),
                    port = settings.port,
                    tab_id = scope.tab_id.0,
                    session_id = scope.session_id.0,
                    session_epoch = scope.session_epoch,
                    "SFTP subsystem initialization started"
                );
                // Every remaining setup step talks to the peer, so each gets
                // the same phase bound as the handshake. Without it a server
                // that accepts the SFTP subsystem and then stops answering
                // leaves the pooled entry `Connecting` until the stale reaper
                // fires.
                let channel = open_session_with_timeout(&handle, setup_timeout).await?;
                let channel = request_subsystem_with_timeout(channel, setup_timeout).await?;
                let (_sftp, root) = initialize_sftp_with_timeout(channel, setup_timeout).await?;

                Ok(Arc::new(SharedConnection {
                    connection_key: key_clone.clone(),
                    handle,
                    remote_root: root,
                    host_port_string: format!("{}:{}", settings.host, settings.port),
                    active_channels: AtomicUsize::new(0),
                    active_transfer_channels: AtomicUsize::new(0),
                    max_transfer_channels: AtomicUsize::new(MIN_CHANNELS_PER_CONNECTION),
                    transfer_channel_ceiling: AtomicUsize::new(DEFAULT_MAX_CHANNELS_PER_CONNECTION),
                    last_used: Mutex::new(Instant::now()),
                    connection_lost,
                    disconnect_cause,
                }))
            }
            .await;

            match &result {
                Ok(shared) => {
                    if manager.mark_connected(&key_clone, attempt, shared.clone()) {
                        guard.completed = true;
                    } else {
                        warn!(
                            target: "macsftp_sftp::connection",
                            host = settings.host.as_str(),
                            port = settings.port,
                            attempt,
                            "discarding the result of a superseded connection attempt"
                        );
                    }
                }
                Err(_) => {
                    // Remove the `Connecting` entry before broadcasting the
                    // failure so no concurrent caller can `resubscribe()` after
                    // `tx.send()` and observe `RecvError::Closed`.
                    manager.abandon_attempt(&key_clone, attempt);
                    guard.completed = true;
                }
            }
            let _ = tx.send(result);
        });

        rx
    }

    /// Install the successful result of `attempt`.
    ///
    /// Returns `false` when a newer attempt already replaced this one's
    /// `Connecting` entry: a handshake that waited on a slow human can outlive
    /// the stale-attempt bound, and overwriting the newer entry would strand
    /// its waiters and leave two live connections for one key.
    pub fn mark_connected(
        self: &Arc<Self>,
        key: &ConnectionKey,
        attempt: u64,
        shared: Arc<SharedConnection>,
    ) -> bool {
        let mut pool = self
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !is_current_attempt(&pool, key, attempt) {
            return false;
        }
        pool.insert(key.clone(), PoolEntry::Connected(shared.clone()));
        drop(pool);

        let manager = self.clone();
        let key = key.clone();
        let idle_timeout = self.idle_timeout;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shared.connection_lost.cancelled() => {
                        manager.remove_if_same(&key, &shared);
                        return;
                    }
                    _ = tokio::time::sleep(idle_timeout) => {
                        let idle = shared
                            .last_used
                            .lock()
                            .map(|last_used| last_used.elapsed() >= idle_timeout)
                            .unwrap_or(false);
                        if idle
                            && shared.active_channels.load(std::sync::atomic::Ordering::Relaxed) == 0
                            && Arc::strong_count(&shared) == 2
                        {
                            manager.remove_if_same(&key, &shared);
                            return;
                        }
                    }
                }
            }
        });

        true
    }

    /// Autonomous reaper check that drops a stalled attempt's `Connecting` entry
    /// once its real phase deadline has expired, without waiting for another
    /// connection attempt to arrive on the same key.
    fn reap_stale_attempt(&self, key: &ConnectionKey, attempt: u64) {
        let mut pool = self
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if is_current_attempt(&pool, key, attempt) {
            warn!(
                target: "macsftp_sftp::connection",
                "autonomous reaper discarding stalled connecting entry"
            );
            pool.remove(key);
        }
    }

    /// Reaps any expired `Connecting` entries or cancelled `Connected` entries.
    pub fn reap_stale(&self) {
        let mut pool = self
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pool.retain(|_key, entry| match entry {
            PoolEntry::Connecting { deadline, .. } => !deadline.is_expired(),
            PoolEntry::Connected(shared) => !shared.connection_lost.is_cancelled(),
        });
    }

    /// Drop this attempt's `Connecting` entry after a failure, unless a newer
    /// attempt already installed its own entry for the same key.
    fn abandon_attempt(&self, key: &ConnectionKey, attempt: u64) {
        let mut pool = self
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if is_current_attempt(&pool, key, attempt) {
            pool.remove(key);
        }
    }

    pub fn remove(&self, key: &ConnectionKey) {
        let mut pool = self
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pool.remove(key);
    }

    pub(crate) fn connected(&self, key: &ConnectionKey) -> Option<Arc<SharedConnection>> {
        let pool = self
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match pool.get(key) {
            Some(PoolEntry::Connected(shared)) if !shared.connection_lost.is_cancelled() => {
                Some(shared.clone())
            }
            _ => None,
        }
    }

    fn remove_if_same(&self, key: &ConnectionKey, shared: &Arc<SharedConnection>) {
        let mut pool = self
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(pool.get(key), Some(PoolEntry::Connected(current)) if Arc::ptr_eq(current, shared))
        {
            pool.remove(key);
        }
    }
}

impl Default for ConnectionManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Open an SSH session channel under the connection's phase bound.
async fn open_session_with_timeout(
    handle: &client::Handle<ClientHandler>,
    timeout: Duration,
) -> Result<russh::Channel<client::Msg>, ConnectFailure> {
    match tokio::time::timeout(timeout, handle.channel_open_session()).await {
        Ok(Ok(channel)) => Ok(channel),
        Ok(Err(error)) => Err(ConnectFailure::Connection(sftp_connection_error(
            "Could not open an SSH channel.",
            "The server did not open an SSH channel for SFTP.",
            &error,
        ))),
        Err(_) => Err(ConnectFailure::Connection(handshake_timeout_error(
            "opening an SSH channel",
        ))),
    }
}

/// Request the `sftp` subsystem under the connection's phase bound.
async fn request_subsystem_with_timeout(
    channel: russh::Channel<client::Msg>,
    timeout: Duration,
) -> Result<russh::Channel<client::Msg>, ConnectFailure> {
    match tokio::time::timeout(timeout, channel.request_subsystem(true, "sftp")).await {
        Ok(Ok(())) => Ok(channel),
        Ok(Err(error)) => Err(ConnectFailure::Connection(sftp_connection_error(
            "The server rejected the SFTP subsystem.",
            "The server did not accept the SFTP subsystem request.",
            &error,
        ))),
        Err(_) => Err(ConnectFailure::Connection(handshake_timeout_error(
            "the SFTP subsystem request",
        ))),
    }
}

/// Start SFTP and resolve the remote home under the phase bound.
async fn initialize_sftp_with_timeout(
    channel: russh::Channel<client::Msg>,
    timeout: Duration,
) -> Result<(SftpSession, String), ConnectFailure> {
    let sftp = match tokio::time::timeout(timeout, SftpSession::new(channel.into_stream())).await {
        Ok(Ok(sftp)) => sftp,
        Ok(Err(error)) => {
            return Err(ConnectFailure::Connection(sftp_connection_error(
                "The file connection couldn’t start.",
                "The SFTP subsystem did not become ready.",
                &error,
            )));
        }
        Err(_) => {
            return Err(ConnectFailure::Connection(handshake_timeout_error(
                "starting the SFTP subsystem",
            )));
        }
    };
    match tokio::time::timeout(timeout, sftp.canonicalize(".")).await {
        Ok(Ok(root)) => Ok((sftp, root)),
        Ok(Err(error)) => Err(ConnectFailure::Connection(sftp_connection_error(
            "Could not resolve the remote home directory.",
            "The remote home directory was unavailable after SFTP started.",
            &error,
        ))),
        Err(_) => Err(ConnectFailure::Connection(handshake_timeout_error(
            "resolving the remote home directory",
        ))),
    }
}

/// Whether the pooled entry for `key` is still the `Connecting` entry created
/// by `attempt`.
fn is_current_attempt(
    pool: &HashMap<ConnectionKey, PoolEntry>,
    key: &ConnectionKey,
    attempt: u64,
) -> bool {
    matches!(
        pool.get(key),
        Some(PoolEntry::Connecting { attempt: current, .. }) if *current == attempt
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use macsftp_core::{
        AuthCredential, ConnectionPoolIdentity, ConnectionSettings, RemoteEventScope,
        ResolvedConnectionRoute, SessionId, TabId,
    };
    use tokio::net::TcpListener;

    use super::{ConnectionManager, PoolEntry, compute_attempt_peer_budget, is_current_attempt};
    use crate::known_hosts::KnownHostsStore;
    use crate::physical_connection::AttemptDeadline;
    use crate::session_actor::HostTrustConfig;
    use crate::trust::TrustRegistry;

    fn test_settings(port: u16) -> ConnectionSettings {
        ConnectionSettings {
            host: "127.0.0.1".to_string(),
            port,
            username: "tester".to_string(),
            auth: AuthCredential::Password {
                password: "unused".to_string(),
            },
            route: ResolvedConnectionRoute::Direct,
        }
    }

    fn test_trust_config(dir: &std::path::Path, handshake: Duration) -> HostTrustConfig {
        let mut config = HostTrustConfig::new(dir.join("known_hosts"), None);
        config.handshake_timeout = handshake;
        config.trust_prompt_timeout = Duration::from_millis(50);
        config
    }

    fn unique_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "macsftp-pool-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("pool test directory must be created");
        dir
    }

    /// A peer that accepts TCP and then never speaks must fail the attempt
    /// within the handshake bound. Before the bound existed this awaited
    /// forever, and the pooled `Connecting` entry pinned every later attempt
    /// on the same connection key.
    #[tokio::test]
    async fn silent_peer_fails_within_the_handshake_bound_and_releases_the_pool() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("local addr").port();
        // Accept and then stay silent: the classic black-hole peer.
        let accepted = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            std::mem::forget(stream);
            futures_pending().await;
        });

        let dir = unique_dir("silent-peer");
        let trust_config = std::sync::Arc::new(test_trust_config(&dir, Duration::from_millis(120)));
        let manager = std::sync::Arc::new(ConnectionManager::new());
        let scope = RemoteEventScope::new(TabId(1), SessionId(1), 1);
        let (event_tx, _event_rx) = flume::bounded(8);

        let mut receiver = manager.get_or_connect(
            &test_settings(port),
            &ConnectionPoolIdentity::Ephemeral(SessionId(1)),
            &scope,
            std::sync::Arc::new(std::sync::Mutex::new(KnownHostsStore::empty())),
            trust_config,
            std::sync::Arc::new(TrustRegistry::new()),
            event_tx,
        );

        let result = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("the attempt must not hang past the handshake bound");

        match result {
            Ok(Err(_failure)) => {}
            other => panic!("expected a timed-out connect failure, got {other:?}"),
        }

        // The failed task must remove its own `Connecting` entry, so a later
        // attempt starts fresh instead of waiting on a dead receiver.
        let leaked = manager
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&macsftp_core::ConnectionKey::new(
                &test_settings(port),
                ConnectionPoolIdentity::Ephemeral(SessionId(1)),
            ));
        assert!(!leaked, "a failed attempt must not leave a pooled entry");

        accepted.abort();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Safety net for a task that never reports at all (panic, abort,
    /// runtime teardown): a `Connecting` entry older than its real phase
    /// budget is discarded instead of being reused forever.
    #[tokio::test]
    async fn an_abandoned_connecting_entry_is_discarded() {
        let dir = unique_dir("abandoned");
        let trust_config = test_trust_config(&dir, Duration::from_millis(100));
        let manager = std::sync::Arc::new(ConnectionManager::new());
        let settings = test_settings(9);
        let identity = ConnectionPoolIdentity::Ephemeral(SessionId(7));
        let key = macsftp_core::ConnectionKey::new(&settings, identity.clone());

        let peer_budget = compute_attempt_peer_budget(&settings, trust_config.handshake_timeout);
        {
            let (tx, rx) = tokio::sync::broadcast::channel(1);
            std::mem::forget(tx);
            let mut pool = manager
                .pool
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pool.insert(
                key.clone(),
                PoolEntry::Connecting {
                    receiver: rx,
                    started_at: std::time::Instant::now() - peer_budget - Duration::from_secs(1),
                    deadline: std::sync::Arc::new(AttemptDeadline::new(
                        std::time::Instant::now() - Duration::from_secs(1),
                    )),
                    attempt: 0,
                },
            );
        }

        assert!(
            peer_budget >= trust_config.handshake_timeout * 6,
            "the budget must cover all required peer phases"
        );

        let scope = RemoteEventScope::new(TabId(1), SessionId(7), 1);
        let (event_tx, _event_rx) = flume::bounded(8);
        let _receiver = manager.get_or_connect(
            &settings,
            &identity,
            &scope,
            std::sync::Arc::new(std::sync::Mutex::new(KnownHostsStore::empty())),
            std::sync::Arc::new(trust_config),
            std::sync::Arc::new(TrustRegistry::new()),
            event_tx,
        );

        let entry = manager
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key);
        match entry {
            Some(PoolEntry::Connecting { started_at, .. }) => assert!(
                started_at.elapsed() < Duration::from_secs(5),
                "the stale entry must be replaced by the new attempt"
            ),
            Some(PoolEntry::Connected(_)) => {}
            None => panic!("the new attempt must be registered"),
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A handshake that waited on a slow human can exceed the stale-attempt
    /// bound and be evicted while its task is still running. When that task
    /// finishes, it must not claim the entry a newer attempt installed for the
    /// same key.
    #[test]
    fn a_superseded_attempt_does_not_own_the_pooled_entry() {
        let key = macsftp_core::ConnectionKey::new(
            &test_settings(22),
            ConnectionPoolIdentity::Ephemeral(SessionId(1)),
        );
        let (tx, rx) = tokio::sync::broadcast::channel(1);
        std::mem::forget(tx);
        let mut pool = std::collections::HashMap::new();
        pool.insert(
            key.clone(),
            PoolEntry::Connecting {
                receiver: rx,
                started_at: std::time::Instant::now(),
                deadline: std::sync::Arc::new(AttemptDeadline::new(
                    std::time::Instant::now() + Duration::from_secs(60),
                )),
                attempt: 7,
            },
        );

        assert!(is_current_attempt(&pool, &key, 7));
        assert!(
            !is_current_attempt(&pool, &key, 6),
            "the replaced attempt must no longer own the entry"
        );
    }

    #[test]
    fn compute_attempt_peer_budget_covers_route_and_auth_variants() {
        let handshake = Duration::from_secs(10);
        let direct_pw = test_settings(22);
        assert_eq!(
            compute_attempt_peer_budget(&direct_pw, handshake),
            Duration::from_secs(90) // 1 TCP + 1 SSH + 3 auth + 4 sftp = 9 * 10s
        );

        let mut direct_key = test_settings(22);
        direct_key.auth = AuthCredential::PrivateKey {
            key_path: "key".into(),
            passphrase: None,
        };
        assert_eq!(
            compute_attempt_peer_budget(&direct_key, handshake),
            Duration::from_secs(100) // 1 TCP + 1 SSH + 4 auth + 4 sftp = 10 * 10s
        );

        let mut direct_agent = test_settings(22);
        direct_agent.auth = AuthCredential::SshAgent { socket_path: None };
        assert_eq!(
            compute_attempt_peer_budget(&direct_agent, handshake),
            Duration::from_secs(170) // 1 TCP + 1 SSH + 11 auth + 4 sftp = 17 * 10s
        );

        let mut jump_settings = test_settings(22);
        jump_settings.route = ResolvedConnectionRoute::JumpHost {
            settings: Box::new(test_settings(2222)),
        };
        assert_eq!(
            compute_attempt_peer_budget(&jump_settings, handshake),
            Duration::from_secs(140) // (1+1+3) jump + 1 direct_tcpip + (1+3) target + 4 sftp = 14 * 10s
        );
    }

    #[tokio::test]
    async fn connecting_entry_is_reaped_autonomously_when_deadline_expires() {
        let manager = std::sync::Arc::new(ConnectionManager::new());
        let settings = test_settings(22);
        let identity = ConnectionPoolIdentity::Ephemeral(SessionId(1));
        let key = macsftp_core::ConnectionKey::new(&settings, identity.clone());

        let (_tx, rx) = tokio::sync::broadcast::channel(1);
        let deadline = std::sync::Arc::new(AttemptDeadline::new(
            std::time::Instant::now() + Duration::from_millis(50),
        ));

        {
            let mut pool = manager
                .pool
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pool.insert(
                key.clone(),
                PoolEntry::Connecting {
                    receiver: rx,
                    started_at: std::time::Instant::now(),
                    deadline: deadline.clone(),
                    attempt: 1,
                },
            );
        }

        let watcher_manager = std::sync::Arc::downgrade(&manager);
        let watcher_key = key.clone();
        let watcher_deadline = deadline.clone();
        tokio::spawn(async move {
            loop {
                let deadline = watcher_deadline.get();
                let now = std::time::Instant::now();
                if now >= deadline {
                    if let Some(mgr) = watcher_manager.upgrade() {
                        mgr.reap_stale_attempt(&watcher_key, 1);
                    }
                    break;
                }
                tokio::time::sleep(deadline - now).await;
            }
        });

        // Verify that without any second connection call arriving, the entry is reaped autonomously!
        tokio::time::sleep(Duration::from_millis(150)).await;

        let has_entry = manager
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&key);
        assert!(
            !has_entry,
            "stalled connecting entry must be reaped autonomously without a second connect call"
        );
    }

    #[tokio::test]
    async fn attempt_guard_cleans_up_on_task_abort() {
        let manager = std::sync::Arc::new(ConnectionManager::new());
        let settings = test_settings(22);
        let identity = ConnectionPoolIdentity::Ephemeral(SessionId(1));
        let key = macsftp_core::ConnectionKey::new(&settings, identity.clone());

        let (_tx, rx) = tokio::sync::broadcast::channel(1);
        let deadline = std::sync::Arc::new(AttemptDeadline::new(
            std::time::Instant::now() + Duration::from_secs(60),
        ));

        {
            let mut pool = manager
                .pool
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pool.insert(
                key.clone(),
                PoolEntry::Connecting {
                    receiver: rx,
                    started_at: std::time::Instant::now(),
                    deadline,
                    attempt: 42,
                },
            );
        }

        let mgr_clone = manager.clone();
        let key_clone = key.clone();
        let task = tokio::spawn(async move {
            let _guard = super::AttemptGuard {
                manager: mgr_clone,
                key: key_clone,
                attempt: 42,
                completed: false,
            };
            futures_pending().await;
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        // Abort the task while it is in-flight
        task.abort();
        let _ = task.await;

        let has_entry = manager
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&key);
        assert!(
            !has_entry,
            "aborted task must clean up its connecting entry via AttemptGuard"
        );
    }

    async fn futures_pending() {
        std::future::pending::<()>().await;
    }

    #[tokio::test]
    async fn transfer_channel_budget_avoids_same_server_slow_start_deadlock_and_respects_ceiling() {
        use super::{MIN_CHANNELS_PER_CONNECTION, TransferChannelBudget};
        use std::sync::{Arc, Mutex};

        let Some(server) = macsftp_test_support::SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let manager = Arc::new(ConnectionManager::new());
        let known_hosts_path = server.fixture_dir.join("pool-budget-known-hosts");
        std::fs::write(
            &known_hosts_path,
            format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
        )
        .expect("write known_hosts");
        let known_hosts = Arc::new(Mutex::new(KnownHostsStore::load(&known_hosts_path, None)));
        let trust_config = Arc::new(HostTrustConfig::new(known_hosts_path, None));
        let trust_registry = Arc::new(TrustRegistry::new());
        let (event_tx, _event_rx) = flume::bounded(32);
        let settings = ConnectionSettings {
            host: "127.0.0.1".to_string(),
            port: server.port,
            username: server.username.clone(),
            auth: AuthCredential::PrivateKey {
                key_path: server.client_key_path.display().to_string(),
                passphrase: None,
            },
            route: ResolvedConnectionRoute::Direct,
        };
        let scope = RemoteEventScope::new(macsftp_core::TabId(1), SessionId(1), 1);
        let mut rx = manager.get_or_connect(
            &settings,
            &ConnectionPoolIdentity::Ephemeral(SessionId(1)),
            &scope,
            known_hosts,
            trust_config,
            trust_registry,
            event_tx,
        );
        let connection = rx
            .recv()
            .await
            .expect("broadcast")
            .expect("connect to test sshd");

        // Simulate 2 browsing tabs on one SharedConnection with initial slow-start cap = 2,
        // ceiling = 9: a same-server relay needing 2 channels must be Ready (not deadlocked!).
        connection
            .active_channels
            .store(2, std::sync::atomic::Ordering::Release);
        connection
            .active_transfer_channels
            .store(0, std::sync::atomic::Ordering::Release);
        connection.max_transfer_channels.store(
            MIN_CHANNELS_PER_CONNECTION,
            std::sync::atomic::Ordering::Release,
        );
        assert_eq!(
            connection.transfer_channel_budget(2),
            TransferChannelBudget::Ready,
            "first same-server relay with 2 browsing tabs must bypass slow-start=2 under ceiling=9"
        );

        // Reserving 2 channels accounts for both active_channels and active_transfer_channels.
        let active_at_start = connection.reserve_transfer_channels(2);
        assert_eq!(active_at_start, 4);
        assert_eq!(
            connection
                .active_transfer_channels
                .load(std::sync::atomic::Ordering::Acquire),
            2
        );
        // While that relay is active and cap=2, a second relay must Wait (temporary contention).
        assert_eq!(
            connection.transfer_channel_budget(2),
            TransferChannelBudget::Wait
        );
        connection.release_transfer_channels(2);
        assert_eq!(
            connection
                .active_channels
                .load(std::sync::atomic::Ordering::Acquire),
            2
        );
        assert_eq!(
            connection
                .active_transfer_channels
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );

        // Tight bastion ceiling=2 with 1 browsing channel: needed=2 can never fit -> ExceedsCeiling.
        connection
            .active_channels
            .store(1, std::sync::atomic::Ordering::Release);
        connection.cap_transfer_concurrency(2);
        assert_eq!(
            connection.transfer_channel_budget(2),
            TransferChannelBudget::ExceedsCeiling
        );
        assert_eq!(
            connection.transfer_channel_budget(1),
            TransferChannelBudget::Ready
        );
    }
}
