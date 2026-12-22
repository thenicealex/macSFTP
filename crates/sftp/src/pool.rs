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
    AttemptDeadline, ClientHandler, ConnectFailure, MAX_AGENT_AUTH_KEYS, PhysicalDisconnectCause,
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

/// Snapshot of live SSH channels accounted on a [`SharedConnection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ChannelCounts {
    pub(crate) browsing: usize,
    pub(crate) active_transfers: usize,
    pub(crate) idle_transfers: usize,
}

impl ChannelCounts {
    pub(crate) const fn total(self) -> usize {
        self.browsing
            .saturating_add(self.active_transfers)
            .saturating_add(self.idle_transfers)
    }

    fn pack(self) -> u64 {
        let browsing = u64::from(u16::try_from(self.browsing).unwrap_or(u16::MAX));
        let active = u64::from(u16::try_from(self.active_transfers).unwrap_or(u16::MAX));
        let idle = u64::from(u16::try_from(self.idle_transfers).unwrap_or(u16::MAX));
        browsing | (active << 16) | (idle << 32)
    }

    const fn unpack(bits: u64) -> Self {
        Self {
            browsing: (bits & 0xFFFF) as usize,
            active_transfers: ((bits >> 16) & 0xFFFF) as usize,
            idle_transfers: ((bits >> 32) & 0xFFFF) as usize,
        }
    }
}

/// Lock-free, single-word channel accounting and transfer concurrency cap.
///
/// Packing `browsing`, `active_transfers`, and `idle_transfers` into one
/// `AtomicU64` eliminates torn reads between counters and lets state
/// transitions (`active <-> idle`) happen in one atomic CAS without total
/// channel count flicker or `fetch_sub` underflow wrap-around.
pub(crate) struct ChannelAccounting {
    counts: AtomicU64,
    pub(crate) max_transfer_channels: AtomicUsize,
    pub(crate) transfer_channel_ceiling: AtomicUsize,
}

impl ChannelAccounting {
    pub(crate) fn new() -> Self {
        Self {
            counts: AtomicU64::new(0),
            max_transfer_channels: AtomicUsize::new(MIN_CHANNELS_PER_CONNECTION),
            transfer_channel_ceiling: AtomicUsize::new(DEFAULT_MAX_CHANNELS_PER_CONNECTION),
        }
    }

    pub(crate) fn snapshot(&self) -> ChannelCounts {
        ChannelCounts::unpack(self.counts.load(std::sync::atomic::Ordering::Acquire))
    }

    fn update<F>(&self, mut transform: F) -> (ChannelCounts, ChannelCounts)
    where
        F: FnMut(ChannelCounts) -> ChannelCounts,
    {
        let mut updated = ChannelCounts::default();
        let prev_bits = match self.counts.try_update(
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
            |bits| {
                let next = transform(ChannelCounts::unpack(bits));
                updated = next;
                Some(next.pack())
            },
        ) {
            Ok(bits) | Err(bits) => bits,
        };
        (ChannelCounts::unpack(prev_bits), updated)
    }

    #[cfg(test)]
    pub(crate) fn set_counts_for_test(&self, counts: ChannelCounts) {
        self.counts
            .store(counts.pack(), std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn increment_browsing(&self) -> ChannelCounts {
        let (_, next) = self.update(|mut counts| {
            counts.browsing = counts.browsing.saturating_add(1);
            counts
        });
        next
    }

    pub(crate) fn decrement_browsing(&self) -> (ChannelCounts, ChannelCounts) {
        self.update(|mut counts| {
            counts.browsing = counts.browsing.saturating_sub(1);
            counts
        })
    }

    pub(crate) fn increment_active_transfers(&self, count: usize) -> ChannelCounts {
        let (_, next) = self.update(|mut counts| {
            counts.active_transfers = counts.active_transfers.saturating_add(count);
            counts
        });
        next
    }

    pub(crate) fn decrement_active_transfers(
        &self,
        count: usize,
    ) -> (ChannelCounts, ChannelCounts) {
        self.update(|mut counts| {
            counts.active_transfers = counts.active_transfers.saturating_sub(count);
            counts
        })
    }

    pub(crate) fn transition_active_to_idle(&self) -> (ChannelCounts, ChannelCounts) {
        self.update(|mut counts| {
            counts.active_transfers = counts.active_transfers.saturating_sub(1);
            counts.idle_transfers = counts.idle_transfers.saturating_add(1);
            counts
        })
    }

    pub(crate) fn transition_idle_to_active(&self) -> (ChannelCounts, ChannelCounts) {
        self.update(|mut counts| {
            counts.idle_transfers = counts.idle_transfers.saturating_sub(1);
            counts.active_transfers = counts.active_transfers.saturating_add(1);
            counts
        })
    }

    pub(crate) fn decrement_idle_transfers(&self, count: usize) -> (ChannelCounts, ChannelCounts) {
        self.update(|mut counts| {
            counts.idle_transfers = counts.idle_transfers.saturating_sub(count);
            counts
        })
    }

    /// Evaluate whether `needed` transfer channels can be reserved right now
    /// (1 for single-server transfers or each side of a cross-server relay,
    /// 2 for a same-server `Remote -> Remote` relay), given `reusable_idle`
    /// matching idle channels already held by the same plan on this connection.
    pub(crate) fn transfer_channel_budget(
        &self,
        needed: usize,
        reusable_idle: usize,
    ) -> TransferChannelBudget {
        use std::sync::atomic::Ordering;
        let counts = self.snapshot();
        let ceiling = self.transfer_channel_ceiling.load(Ordering::Acquire);
        if counts.browsing.saturating_add(needed) > ceiling {
            return TransferChannelBudget::ExceedsCeiling;
        }
        let effective_reusable = reusable_idle.min(needed).min(counts.idle_transfers);
        let additional_needed = needed.saturating_sub(effective_reusable);
        let mut cap = self
            .max_transfer_channels
            .load(Ordering::Acquire)
            .min(ceiling);
        // Prevent slow-start deadlock: when no transfer is currently active on
        // this connection, allow the first transfer (including a 2-channel
        // same-server relay alongside open browsing tabs) to start so long as
        // it fits under the negotiated ceiling.
        if counts.active_transfers == 0 {
            cap = cap.max(counts.browsing.saturating_add(needed)).min(ceiling);
        }
        if counts.total().saturating_add(additional_needed) <= cap {
            TransferChannelBudget::Ready
        } else {
            TransferChannelBudget::Wait
        }
    }

    pub(crate) fn reduce_transfer_concurrency(&self, observed_channels: usize) -> Option<usize> {
        if observed_channels <= MIN_CHANNELS_PER_CONNECTION {
            return None;
        }
        let mut next_cap = MIN_CHANNELS_PER_CONNECTION;
        let updated = self.max_transfer_channels.try_update(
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

    pub(crate) fn cap_transfer_concurrency(&self, max_channels: usize) {
        let cap = max_channels.max(MIN_CHANNELS_PER_CONNECTION);
        let _ = self
            .transfer_channel_ceiling
            .fetch_min(cap, std::sync::atomic::Ordering::AcqRel);
        let _ = self
            .max_transfer_channels
            .fetch_min(cap, std::sync::atomic::Ordering::AcqRel);
    }

    pub(crate) fn record_transfer_success(&self) {
        let ceiling = self
            .transfer_channel_ceiling
            .load(std::sync::atomic::Ordering::Acquire);
        let _ = self.max_transfer_channels.try_update(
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

/// RAII guard for one open browsing SFTP channel on a [`SharedConnection`].
///
/// Guarantees the browsing channel count is decremented and `last_used` is
/// updated even if the owning actor task is aborted or panics.
pub(crate) struct BrowsingChannelGuard {
    connection: Arc<SharedConnection>,
}

impl Drop for BrowsingChannelGuard {
    fn drop(&mut self) {
        let (prev, _) = self.connection.channels.decrement_browsing();
        if prev.browsing == 0 {
            warn!(
                host_port = %self.connection.host_port_string,
                "browsing channel count underflow prevented"
            );
        }
        self.connection.touch_last_used();
    }
}

/// RAII lease for one active transfer channel on a [`SharedConnection`].
///
/// Returned directly by reservation APIs so callers cannot reserve a channel
/// without owning its release guard. Call [`Self::into_idle`] to hand the
/// still-open SSH channel into `TransferManager`'s idle session pool without
/// dropping the connection's channel count.
pub(crate) struct TransferChannelLease {
    connection: Arc<SharedConnection>,
    active: bool,
}

impl TransferChannelLease {
    fn new(connection: Arc<SharedConnection>) -> Self {
        Self {
            connection,
            active: true,
        }
    }

    /// Atomically move this channel from `active_transfers` to `idle_transfers`
    /// while keeping total open channels constant.
    pub(crate) fn into_idle(mut self) -> IdleChannelLease {
        self.active = false;
        let (prev, _) = self.connection.channels.transition_active_to_idle();
        if prev.active_transfers == 0 {
            warn!(
                host_port = %self.connection.host_port_string,
                "active transfer channel count underflow prevented during idle handoff"
            );
        }
        IdleChannelLease {
            connection: Arc::clone(&self.connection),
            active: true,
        }
    }
}

impl Drop for TransferChannelLease {
    fn drop(&mut self) {
        if self.active {
            let (prev, _) = self.connection.channels.decrement_active_transfers(1);
            if prev.active_transfers == 0 {
                warn!(
                    host_port = %self.connection.host_port_string,
                    "active transfer channel count underflow prevented"
                );
            }
            self.connection.touch_last_used();
        }
    }
}

/// RAII lease for one open transfer channel sitting in `TransferManager`'s
/// idle session pool.
///
/// Keeps the open SSH channel counted in `idle_transfers` (and total open
/// channels) until it is either reactivated via [`Self::into_active`] or
/// dropped when evicted / cleaned up.
pub(crate) struct IdleChannelLease {
    connection: Arc<SharedConnection>,
    active: bool,
}

impl IdleChannelLease {
    pub(crate) fn connection(&self) -> &Arc<SharedConnection> {
        &self.connection
    }

    /// Atomically move this channel from `idle_transfers` back to
    /// `active_transfers`, returning the total open channels (`active_at_start`)
    /// and the active lease.
    pub(crate) fn into_active(mut self) -> (usize, TransferChannelLease) {
        self.active = false;
        let (prev, next) = self.connection.channels.transition_idle_to_active();
        if prev.idle_transfers == 0 {
            warn!(
                host_port = %self.connection.host_port_string,
                "idle transfer channel count underflow prevented during reactivation"
            );
        }
        (
            next.total(),
            TransferChannelLease::new(Arc::clone(&self.connection)),
        )
    }
}

impl Drop for IdleChannelLease {
    fn drop(&mut self) {
        if self.active {
            let (prev, _) = self.connection.channels.decrement_idle_transfers(1);
            if prev.idle_transfers == 0 {
                warn!(
                    host_port = %self.connection.host_port_string,
                    "idle transfer channel count underflow prevented"
                );
            }
            self.connection.touch_last_used();
        }
    }
}

pub struct SharedConnection {
    pub connection_key: ConnectionKey,
    pub handle: client::Handle<ClientHandler>,
    pub remote_root: String,
    pub host_port_string: String,
    pub(crate) channels: ChannelAccounting,
    pub last_used: Mutex<Instant>,
    pub connection_lost: CancellationToken,
    /// Classified cause of the physical drop, recorded by the russh
    /// handler before `connection_lost` fires (see `ClientHandler`).
    pub disconnect_cause: Arc<std::sync::Mutex<Option<PhysicalDisconnectCause>>>,
}

impl SharedConnection {
    fn touch_last_used(&self) {
        *self
            .last_used
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
    }

    /// Atomic snapshot of all open channel categories on this connection.
    pub(crate) fn channel_counts(&self) -> ChannelCounts {
        self.channels.snapshot()
    }

    /// Total live SSH channels open on this connection (browsing + active
    /// transfers + pooled idle transfers).
    pub fn active_channels(&self) -> usize {
        self.channels.snapshot().total()
    }

    /// Currently executing transfer channels on this connection.
    #[cfg(test)]
    pub(crate) fn active_transfer_channels(&self) -> usize {
        self.channels.snapshot().active_transfers
    }

    /// Open transfer channels currently cached in `TransferManager::idle_sessions`.
    #[cfg(test)]
    pub(crate) fn idle_transfer_channels(&self) -> usize {
        self.channels.snapshot().idle_transfers
    }

    /// Acquire an RAII guard for one browsing session channel.
    pub(crate) fn acquire_browsing_channel(self: &Arc<Self>) -> BrowsingChannelGuard {
        self.channels.increment_browsing();
        BrowsingChannelGuard {
            connection: Arc::clone(self),
        }
    }

    /// Evaluate whether `needed` transfer channels can be reserved right now,
    /// taking into account `reusable_idle` matching idle channels already held
    /// by the same plan on this connection.
    pub(crate) fn transfer_channel_budget(
        &self,
        needed: usize,
        reusable_idle: usize,
    ) -> TransferChannelBudget {
        self.channels.transfer_channel_budget(needed, reusable_idle)
    }

    /// Atomically account for 1 newly started transfer channel and return
    /// `(active_at_start, lease)`.
    pub(crate) fn reserve_transfer_channel(self: &Arc<Self>) -> (usize, TransferChannelLease) {
        let next = self.channels.increment_active_transfers(1);
        (next.total(), TransferChannelLease::new(Arc::clone(self)))
    }

    /// Atomically account for 2 newly started transfer channels (for a
    /// same-server dual-remote relay) and return `(active_at_start, source_lease, dest_lease)`.
    pub(crate) fn reserve_transfer_channel_pair(
        self: &Arc<Self>,
    ) -> (usize, TransferChannelLease, TransferChannelLease) {
        let next = self.channels.increment_active_transfers(2);
        (
            next.total(),
            TransferChannelLease::new(Arc::clone(self)),
            TransferChannelLease::new(Arc::clone(self)),
        )
    }

    /// Halve the per-connection transfer channel cap (down to
    /// [`MIN_CHANNELS_PER_CONNECTION`]) when a concurrent channel or SFTP
    /// request fails under multi-channel load, and lock the ceiling so
    /// slow-start does not ramp back into failure.
    /// Returns `Some(new_cap)` if the cap was lowered.
    pub fn reduce_transfer_concurrency(&self, observed_channels: usize) -> Option<usize> {
        self.channels.reduce_transfer_concurrency(observed_channels)
    }

    /// Cap both `max_transfer_channels` and `transfer_channel_ceiling` to at
    /// most `max_channels` (clamped to [`MIN_CHANNELS_PER_CONNECTION`]).
    pub fn cap_transfer_concurrency(&self, max_channels: usize) {
        self.channels.cap_transfer_concurrency(max_channels);
    }

    /// Gradually ramp up per-connection transfer concurrency (`2 -> 4 -> 8 -> 9`)
    /// on successful completions, bounded by `transfer_channel_ceiling`.
    pub fn record_transfer_success(&self) {
        self.channels.record_transfer_success();
    }

    pub(crate) fn max_transfer_channels(&self) -> usize {
        self.channels
            .max_transfer_channels
            .load(std::sync::atomic::Ordering::Acquire)
    }
}

impl std::fmt::Debug for SharedConnection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let counts = self.channel_counts();
        formatter
            .debug_struct("SharedConnection")
            .field("host_port", &self.host_port_string)
            .field("active_channels", &counts.total())
            .field("browsing_channels", &counts.browsing)
            .field("active_transfer_channels", &counts.active_transfers)
            .field("idle_transfer_channels", &counts.idle_transfers)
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
            // connect + list + rsa neg + bounded agent key attempts
            AuthCredential::SshAgent { .. } => 3 + MAX_AGENT_AUTH_KEYS as u32,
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
        leader_cancel: CancellationToken,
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
                    leader_cancel,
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
                    channels: ChannelAccounting::new(),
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
                            && shared.active_channels() == 0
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
    use tokio_util::sync::CancellationToken;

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
            CancellationToken::new(),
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
            CancellationToken::new(),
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
            CancellationToken::new(),
        );
        let connection = rx
            .recv()
            .await
            .expect("broadcast")
            .expect("connect to test sshd");

        // Simulate 2 browsing tabs on one SharedConnection with initial slow-start cap = 2,
        // ceiling = 9: a same-server relay needing 2 channels must be Ready (not deadlocked!).
        connection
            .channels
            .set_counts_for_test(super::ChannelCounts {
                browsing: 2,
                active_transfers: 0,
                idle_transfers: 0,
            });
        connection.channels.max_transfer_channels.store(
            MIN_CHANNELS_PER_CONNECTION,
            std::sync::atomic::Ordering::Release,
        );
        assert_eq!(
            connection.transfer_channel_budget(2, 0),
            TransferChannelBudget::Ready,
            "first same-server relay with 2 browsing tabs must bypass slow-start=2 under ceiling=9"
        );

        // Reserving 2 channels accounts for both total active_channels and active_transfer_channels.
        let (active_at_start, lease_a, lease_b) = connection.reserve_transfer_channel_pair();
        assert_eq!(active_at_start, 4);
        assert_eq!(connection.active_transfer_channels(), 2);
        // While that relay is active and cap=2, a second relay must Wait (temporary contention).
        assert_eq!(
            connection.transfer_channel_budget(2, 0),
            TransferChannelBudget::Wait
        );
        drop(lease_a);
        drop(lease_b);
        assert_eq!(connection.active_channels(), 2);
        assert_eq!(connection.active_transfer_channels(), 0);

        // Tight bastion ceiling=2 with 1 browsing channel: needed=2 can never fit -> ExceedsCeiling.
        connection
            .channels
            .set_counts_for_test(super::ChannelCounts {
                browsing: 1,
                active_transfers: 0,
                idle_transfers: 0,
            });
        connection.cap_transfer_concurrency(2);
        assert_eq!(
            connection.transfer_channel_budget(2, 0),
            TransferChannelBudget::ExceedsCeiling
        );
        assert_eq!(
            connection.transfer_channel_budget(1, 0),
            TransferChannelBudget::Ready
        );
    }

    #[test]
    fn channel_accounting_concurrent_updates_never_produce_torn_exceeds_ceiling() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use super::{ChannelAccounting, ChannelCounts, TransferChannelBudget};

        let accounting = Arc::new(ChannelAccounting::new());
        accounting.set_counts_for_test(ChannelCounts {
            browsing: 1,
            active_transfers: 0,
            idle_transfers: 0,
        });
        accounting.cap_transfer_concurrency(3);

        let stop = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..2 {
            let accounting = Arc::clone(&accounting);
            let stop = Arc::clone(&stop);
            readers.push(std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let counts = accounting.snapshot();
                    assert_eq!(
                        counts.browsing, 1,
                        "browsing count must never drift during concurrent transfer updates"
                    );
                    assert_ne!(
                        accounting.transfer_channel_budget(2, 0),
                        TransferChannelBudget::ExceedsCeiling,
                        "concurrent transfer reserve/release must never cause a torn ExceedsCeiling"
                    );
                }
            }));
        }

        let writer_accounting = Arc::clone(&accounting);
        let writer = std::thread::spawn(move || {
            for _ in 0..40_000 {
                writer_accounting.increment_active_transfers(2);
                let _ = writer_accounting.transition_active_to_idle();
                let _ = writer_accounting.transition_idle_to_active();
                let _ = writer_accounting.decrement_active_transfers(2);
            }
        });

        writer.join().expect("writer thread must not panic");
        stop.store(true, Ordering::Relaxed);
        for reader in readers {
            reader.join().expect("reader thread must not panic");
        }
        assert_eq!(
            accounting.snapshot(),
            ChannelCounts {
                browsing: 1,
                active_transfers: 0,
                idle_transfers: 0,
            }
        );
    }

    #[test]
    fn channel_accounting_underflow_saturates_at_zero() {
        use super::{ChannelAccounting, ChannelCounts};

        let accounting = ChannelAccounting::new();
        let (prev, next) = accounting.decrement_browsing();
        assert_eq!(prev, ChannelCounts::default());
        assert_eq!(next, ChannelCounts::default());

        let (_, next) = accounting.decrement_active_transfers(5);
        assert_eq!(next, ChannelCounts::default());

        let (_, next) = accounting.decrement_idle_transfers(5);
        assert_eq!(next, ChannelCounts::default());

        assert_eq!(accounting.snapshot().total(), 0);
    }

    #[test]
    fn channel_accounting_balances_same_plan_idle_reuse_and_cross_plan_cap() {
        use super::{ChannelAccounting, ChannelCounts, TransferChannelBudget};

        let accounting = ChannelAccounting::new();
        // Tight ceiling = 2, 1 browsing + 1 idle transfer channel (total = 2).
        accounting.cap_transfer_concurrency(2);
        accounting.set_counts_for_test(ChannelCounts {
            browsing: 1,
            active_transfers: 0,
            idle_transfers: 1,
        });
        assert_eq!(
            accounting.transfer_channel_budget(1, 1),
            TransferChannelBudget::Ready,
            "same plan reusing its own idle session must be Ready even at ceiling"
        );
        assert_eq!(
            accounting.transfer_channel_budget(1, 0),
            TransferChannelBudget::Wait,
            "another plan must Wait instead of exceeding ceiling while an idle session is open"
        );

        // Same-server DualRemote with 2 browsing tabs, slow-start cap = 2, ceiling = 9,
        // and 2 reusable idle sessions from the same plan must not deadlock.
        let relay = ChannelAccounting::new();
        relay.set_counts_for_test(ChannelCounts {
            browsing: 2,
            active_transfers: 0,
            idle_transfers: 2,
        });
        assert_eq!(
            relay.transfer_channel_budget(2, 2),
            TransferChannelBudget::Ready,
            "same-server relay reusing its 2 idle sessions must bypass slow-start=2"
        );
        assert_eq!(
            relay.transfer_channel_budget(2, 0),
            TransferChannelBudget::Wait,
            "another same-server relay must Wait while 2 idle channels are held by the first plan"
        );
    }

    #[tokio::test]
    async fn browsing_guard_and_transfer_lease_release_on_abort_and_unpolled_drop() {
        use std::sync::{Arc, Mutex};

        let Some(server) = macsftp_test_support::SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let manager = Arc::new(ConnectionManager::new());
        let known_hosts_path = server.fixture_dir.join("pool-raii-guard-known-hosts");
        std::fs::write(
            &known_hosts_path,
            format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
        )
        .expect("write known_hosts");
        let known_hosts = Arc::new(Mutex::new(KnownHostsStore::load(&known_hosts_path, None)));
        let trust_config = Arc::new(HostTrustConfig::new(known_hosts_path, None));
        let trust_registry = Arc::new(TrustRegistry::new());
        let (event_tx, _event_rx) = flume::bounded(16);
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
            &ConnectionPoolIdentity::Ephemeral(SessionId(91)),
            &scope,
            known_hosts,
            trust_config,
            trust_registry,
            event_tx,
            CancellationToken::new(),
        );
        let connection = rx
            .recv()
            .await
            .expect("broadcast")
            .expect("connect to test sshd");

        // 1. Aborted task holding BrowsingChannelGuard must decrement browsing count.
        let guard = connection.acquire_browsing_channel();
        assert_eq!(connection.active_channels(), 1);
        let handle = tokio::spawn(async move {
            let _guard = guard;
            futures_pending().await;
        });
        tokio::task::yield_now().await;
        handle.abort();
        let _ = handle.await;
        assert_eq!(
            connection.active_channels(),
            0,
            "aborting a task holding BrowsingChannelGuard must release the channel"
        );

        // 2. Dropping an unpolled future that owns TransferChannelLease must release it.
        let (active_at_start, lease) = connection.reserve_transfer_channel();
        assert_eq!(active_at_start, 1);
        assert_eq!(connection.active_transfer_channels(), 1);
        let unpolled = async move {
            let _lease = lease;
            futures_pending().await;
        };
        drop(unpolled);
        assert_eq!(
            connection.active_channels(),
            0,
            "dropping an unpolled future holding TransferChannelLease must release the channel"
        );
        assert_eq!(connection.active_transfer_channels(), 0);

        // 3. Active -> Idle -> Active -> Drop transitions keep total exact without flicker.
        let (_, lease) = connection.reserve_transfer_channel();
        let idle = lease.into_idle();
        assert_eq!(connection.active_transfer_channels(), 0);
        assert_eq!(connection.idle_transfer_channels(), 1);
        assert_eq!(connection.active_channels(), 1);
        let (reactivated_total, active_again) = idle.into_active();
        assert_eq!(reactivated_total, 1);
        assert_eq!(connection.active_transfer_channels(), 1);
        assert_eq!(connection.idle_transfer_channels(), 0);
        drop(active_again);
        assert_eq!(connection.active_channels(), 0);
    }
}
