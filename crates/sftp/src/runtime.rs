use std::collections::HashMap;
use std::ops::Deref;
use std::sync::atomic::AtomicU64;
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(test)]
use macsftp_core::TrustRequestId;
use macsftp_core::{
    AppCommand, AppEvent, CheckRemoteEditSnapshotCommand, CommandDispatchError, ErrorCode,
    FsCommand, FsScope, RemoteEditSnapshotDispatchFailed, RemoteEventScope, RemoteOperationFailure,
    RemotePath, RemoteScoped, RuntimeBridgeConfig, SessionId, TabId, TrustDecision,
    UserFacingError,
};
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::keyboard_interactive::KeyboardInteractiveRegistry;
use crate::known_hosts::KnownHostsStore;
#[cfg(test)]
use crate::mock_actor::{MockRemoteSessionActor, MockSessionConfig};
use crate::session_actor::{HostTrustConfig, RemoteSessionActor, RemoteSessionRequest};
use crate::transfer_manager::{TransferManager, TransferManagerRequest, TransferSessionSource};
use crate::trust::TrustRegistry;
use tracing::{info, warn};

/// Internal runtime construction detail. Production builds contain only the
/// real variant; the mock variant and actor are compiled for unit tests only.
enum RuntimeBackend {
    Real(HostTrustConfig),
    #[cfg(test)]
    Mock(MockSessionConfig),
}

/// Channels connecting GPUI (sender side) to the Tokio runtime (receiver side).
///
/// The command channel is bounded; GPUI must use [`RuntimeClient::try_send`]
/// to avoid blocking the UI thread. The event channel is bounded; the Tokio
/// side uses `send_async` so backpressure flows to actors, while progress
/// events are throttled at source before reaching the channel.
pub struct BridgeChannels {
    pub command_tx: flume::Sender<AppCommand>,
    pub command_rx: flume::Receiver<AppCommand>,
    pub event_tx: flume::Sender<AppEvent>,
    pub event_rx: flume::Receiver<AppEvent>,
}

impl BridgeChannels {
    pub fn new(config: &RuntimeBridgeConfig) -> Self {
        let (command_tx, command_rx) = flume::bounded(config.command_channel_capacity);
        let (event_tx, event_rx) = flume::bounded(config.event_channel_capacity);
        Self {
            command_tx,
            command_rx,
            event_tx,
            event_rx,
        }
    }
}

/// GPUI-facing handle for sending commands to the runtime.
///
/// Wraps a bounded `flume::Sender` and enforces non-blocking sends via
/// `try_send`. The GPUI main thread must never block on command dispatch.
#[derive(Clone)]
pub struct RuntimeClient {
    command_tx: flume::Sender<AppCommand>,
}

impl RuntimeClient {
    pub fn new(command_tx: flume::Sender<AppCommand>) -> Self {
        Self { command_tx }
    }

    /// Non-blocking send. Returns `ChannelFull` when the command channel is
    /// saturated — the caller should surface a lightweight warning to the
    /// user, not retry in a loop on the UI thread.
    pub fn try_send(&self, command: AppCommand) -> Result<(), CommandDispatchError> {
        match self.command_tx.try_send(command) {
            Ok(()) => Ok(()),
            Err(flume::TrySendError::Full(_)) => Err(CommandDispatchError::ChannelFull),
            Err(flume::TrySendError::Disconnected(_)) => Err(CommandDispatchError::ChannelClosed),
        }
    }

    /// Await command-channel capacity without blocking the GPUI main thread.
    /// Intended for detached lifecycle cleanup where dropping a command would
    /// leak a browsing session, not for ordinary interactive actions.
    pub async fn send_async(&self, command: AppCommand) -> Result<(), CommandDispatchError> {
        self.command_tx
            .send_async(command)
            .await
            .map_err(|_| CommandDispatchError::ChannelClosed)
    }
}

/// GPUI-facing handle for draining events produced by the Tokio runtime.
///
/// The drain task runs on the GPUI executor and must only await
/// `recv()` — never network, file IO, or other blocking work.
///
/// This is the sole consumer of the runtime's bounded event channel. The app
/// owns it at the process boundary and fans window-scoped events out only
/// after process-wide state has been reduced exactly once.
pub struct EventReceiver {
    event_rx: flume::Receiver<AppEvent>,
}

impl EventReceiver {
    pub fn new(event_rx: flume::Receiver<AppEvent>) -> Self {
        Self { event_rx }
    }

    /// Async receive. Safe to await on the GPUI executor.
    ///
    /// Returns `None` when all senders have been dropped (i.e. the runtime
    /// has shut down). The bounded channel never overwrites unread events;
    /// a slow consumer applies backpressure to runtime producers instead.
    pub async fn recv(&mut self) -> Option<AppEvent> {
        self.event_rx.recv_async().await.ok()
    }

    /// Non-blocking receive for tests and diagnostics.
    pub fn try_recv(&mut self) -> Option<AppEvent> {
        self.event_rx.try_recv().ok()
    }
}

/// Build a standalone bounded event pair without a full
/// [`RuntimeController`] (its Tokio runtime, dispatch loop, trust
/// registry, ...). Exists so callers outside this crate — e.g. the
/// `macsftp-app` `Workspace` test harness — never need to name
/// `flume` directly.
pub fn test_event_channel(capacity: usize) -> (flume::Sender<AppEvent>, EventReceiver) {
    let (tx, rx) = flume::bounded(capacity);
    (tx, EventReceiver::new(rx))
}

/// Owns the Tokio runtime and the bridge channels.
///
/// Created by [`RuntimeController::start`]. Dropping the controller triggers
/// explicit shutdown: a `Shutdown` command is enqueued, the command loop
/// stops accepting new work, actors are cancelled, and the runtime is
/// shut down with the configured timeout.
pub struct RuntimeController {
    /// Wrapped in `Option` because `Runtime::shutdown_timeout` takes
    /// ownership. We `take()` it during explicit shutdown or `Drop`.
    runtime: Option<Runtime>,
    channels: BridgeChannels,
    command_loop_handle: Option<JoinHandle<()>>,
    event_receiver: Option<EventReceiver>,
    trust_registry: Arc<TrustRegistry>,
    keyboard_interactive_registry: Arc<KeyboardInteractiveRegistry>,
    config: RuntimeBridgeConfig,
    shutdown_initiated: bool,
}

impl RuntimeController {
    /// Boot the runtime: create the Tokio runtime, channels, trust
    /// registry, and spawn the command dispatch loop for real SSH sessions.
    pub fn start(config: RuntimeBridgeConfig, trust_config: HostTrustConfig) -> Self {
        Self::start_with_backend(config, RuntimeBackend::Real(trust_config))
    }

    #[cfg(test)]
    fn start_mock(config: RuntimeBridgeConfig) -> Self {
        Self::start_with_backend(config, RuntimeBackend::Mock(MockSessionConfig::default()))
    }

    fn start_with_backend(config: RuntimeBridgeConfig, backend: RuntimeBackend) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime must build");

        info!(
            workers = runtime.handle().metrics().num_workers(),
            "runtime controller started"
        );

        let channels = BridgeChannels::new(&config);
        let event_receiver = Some(EventReceiver::new(channels.event_rx.clone()));
        let trust_registry = Arc::new(TrustRegistry::new());
        let keyboard_interactive_registry = Arc::new(KeyboardInteractiveRegistry::new());

        let command_rx = channels.command_rx.clone();
        let event_tx = channels.event_tx.clone();
        let loop_config = config;
        let registry_clone = trust_registry.clone();
        let keyboard_registry_clone = keyboard_interactive_registry.clone();
        let command_loop_handle = runtime.spawn(command_dispatch_loop(
            command_rx,
            event_tx,
            registry_clone,
            keyboard_registry_clone,
            backend,
            loop_config,
        ));

        Self {
            runtime: Some(runtime),
            channels,
            command_loop_handle: Some(command_loop_handle),
            event_receiver,
            trust_registry,
            keyboard_interactive_registry,
            config,
            shutdown_initiated: false,
        }
    }

    /// Return the GPUI-facing client for sending commands.
    pub fn client(&self) -> RuntimeClient {
        RuntimeClient::new(self.channels.command_tx.clone())
    }

    /// Take the process-wide GPUI-facing event receiver.
    ///
    /// The receiver has one authoritative owner so process-wide events are
    /// reduced exactly once. Subsequent calls return `None`.
    pub fn take_event_receiver(&mut self) -> Option<EventReceiver> {
        self.event_receiver.take()
    }

    /// Explicit shutdown. Sends `Shutdown`, waits for the command loop to
    /// finish, then shuts down the runtime with the configured timeout.
    ///
    /// After this returns, the controller is consumed and must not be used.
    pub fn shutdown(mut self) {
        info!("runtime controller shutting down");
        if self.shutdown_initiated {
            return;
        }
        self.shutdown_initiated = true;

        // Let the dispatcher run its bounded actor/transfer cleanup. If the
        // command cannot be queued, aborting remains the last-resort path.
        let shutdown_enqueued = self
            .channels
            .command_tx
            .try_send(AppCommand::Shutdown)
            .is_ok();

        if let Some(mut handle) = self.command_loop_handle.take() {
            if shutdown_enqueued {
                let wait_result = self.runtime.as_ref().map(|runtime| {
                    runtime.block_on(async {
                        tokio::time::timeout(self.config.shutdown_timeout, &mut handle).await
                    })
                });
                match wait_result {
                    Some(Ok(Ok(()))) => {}
                    Some(Ok(Err(error))) => {
                        warn!(error = %error, "runtime command loop exited with an error");
                    }
                    Some(Err(_)) | None => {
                        warn!("runtime command loop cleanup timed out");
                        handle.abort();
                    }
                }
            } else {
                warn!("runtime shutdown command could not be queued");
                handle.abort();
            }
        }
        // Reject all pending trust requests so no actor hangs waiting.
        self.trust_registry.reject_all();
        self.keyboard_interactive_registry.reject_all();

        // Explicit timeout-based shutdown — never rely on Runtime's default Drop.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(self.config.shutdown_timeout);
        }
    }

    /// Expose the runtime for spawning tasks internally (e.g. during tests).
    ///
    /// Panics if called after shutdown — internal callers must not use it
    /// past the shutdown point. Used by actor dispatch and tests.
    #[cfg(test)]
    pub(crate) fn runtime(&self) -> &Runtime {
        self.runtime
            .as_ref()
            .expect("runtime must not be accessed after shutdown")
    }

    /// Expose the event sender for internal tests.
    #[cfg(test)]
    pub(crate) fn event_sender(&self) -> &flume::Sender<AppEvent> {
        &self.channels.event_tx
    }
}

impl Drop for RuntimeController {
    fn drop(&mut self) {
        if !self.shutdown_initiated {
            if let Some(handle) = self.command_loop_handle.take() {
                handle.abort();
            }
            self.trust_registry.reject_all();
            self.keyboard_interactive_registry.reject_all();
            if let Some(runtime) = self.runtime.take() {
                runtime.shutdown_timeout(self.config.shutdown_timeout);
            }
        }
    }
}

/// Handle to a running browsing session actor.
struct RemoteSessionHandle {
    session_id: SessionId,
    session_epoch: u64,
    /// Real actors receive directory requests through this bounded
    /// mailbox. Mock actors intentionally do not implement browsing.
    request_tx: Option<flume::Sender<RemoteSessionRequest>>,
    active_search: Option<(macsftp_core::DirectorySearchId, CancellationToken)>,
    cancel: CancellationToken,
    join: JoinHandle<()>,
}

impl RemoteSessionHandle {
    fn shutdown_in_background(self, timeout: Duration) {
        // Cancel synchronously before spawning the join/abort task so the
        // session's token is already cancelled before any subsequent
        // `reject_all_for_tab` or `reject_stale` wakes its connection task.
        if let Some((_, search_cancel)) = &self.active_search {
            search_cancel.cancel();
        }
        self.cancel.cancel();
        std::mem::drop(tokio::spawn(shutdown_session_tasks(vec![self], timeout)));
    }
}

async fn shutdown_session_tasks(handles: Vec<RemoteSessionHandle>, timeout: Duration) {
    let mut joins = Vec::with_capacity(handles.len());
    for handle in handles {
        handle.cancel.cancel();
        joins.push(handle.join);
    }

    let deadline = tokio::time::Instant::now() + timeout;
    for mut join in joins {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            join.abort();
            continue;
        }
        match tokio::time::timeout(remaining, &mut join).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) if error.is_cancelled() => {}
            Ok(Err(error)) => warn!(error = %error, "remote session task failed during shutdown"),
            Err(_) => {
                join.abort();
                if let Err(error) = join.await
                    && !error.is_cancelled()
                {
                    warn!(error = %error, "remote session task abort failed");
                }
            }
        }
    }
}

/// Route `AppCommand::Fs`. Local mutations are owned by the app (platform
/// APIs); the runtime only forwards remote ops to the browsing actor.
async fn dispatch_fs_command(
    command: FsCommand,
    sessions: &HashMap<TabId, RemoteSessionHandle>,
    event_tx: &flume::Sender<AppEvent>,
) {
    match command.scope {
        FsScope::Local { .. } => {
            warn!("local FsCommand reached runtime; local ops are handled in the app");
        }
        FsScope::Remote {
            tab_id,
            session_epoch,
        } => {
            let scope = command.scope.clone();
            let Some(session) = sessions.get(&tab_id) else {
                let _ = event_tx
                    .send_async(AppEvent::FsOperationFailed {
                        scope,
                        failure: UserFacingError::new(
                            ErrorCode::ChannelClosed,
                            "Not connected",
                            "Connect to the server before changing remote files.",
                        )
                        .with_retryable(true),
                    })
                    .await;
                return;
            };
            if session.session_epoch != session_epoch {
                // Stale command after reconnect — drop silently.
                return;
            }
            let Some(request_tx) = &session.request_tx else {
                let _ = event_tx
                    .send_async(AppEvent::FsOperationFailed {
                        scope,
                        failure: UserFacingError::new(
                            ErrorCode::Unknown,
                            "Server Connection Unavailable",
                            "This session does not support file operations.",
                        )
                        .with_retryable(true),
                    })
                    .await;
                return;
            };
            let Some(refresh_path) = command
                .op
                .refresh_path()
                .and_then(|path| path.as_remote().cloned())
            else {
                let _ = event_tx
                    .send_async(AppEvent::FsOperationFailed {
                        scope,
                        failure: UserFacingError::new(
                            ErrorCode::Unknown,
                            "Invalid remote path",
                            "The folder to refresh couldn’t be found.",
                        ),
                    })
                    .await;
                return;
            };
            if request_tx
                .try_send(RemoteSessionRequest::Fs {
                    scope: scope.clone(),
                    op: command.op,
                    refresh_path,
                })
                .is_err()
            {
                let _ = event_tx
                    .send_async(AppEvent::FsOperationFailed {
                        scope,
                        failure: UserFacingError::new(
                            ErrorCode::ChannelClosed,
                            "Action Couldn’t Start",
                            "The remote session is busy or disconnected. Try again.",
                        )
                        .with_retryable(true),
                    })
                    .await;
            }
        }
    }
}

/// The command dispatch loop running on the Tokio runtime.
///
/// Receives `AppCommand`s from the GPUI side, routes them to actors or request
/// registries, and emits `AppEvent`s back to GPUI. Production builds spawn
/// only `RemoteSessionActor`; unit tests compile a private mock actor.
///
/// Command routing:
/// - `ConnectTab` → cancel any old session for the tab, reject its stale
///   trust requests, spawn an actor bound to the command's UI-allocated
///   `session_id`/`session_epoch`, emit `TabConnecting`.
/// - `AcceptHostKey` → resolve the trust request via `TrustRegistry`.
/// - `RejectHostKey` → resolve the trust request via `TrustRegistry`.
/// - `DisconnectTab` / `CloseTab` → cancel the actor, reject pending
///   trust requests for the tab.
/// - `Shutdown` → cancel all actors, reject all trust requests, exit.
struct SessionRequestRegistry {
    endpoints: Mutex<HashMap<TabId, (u64, flume::Sender<RemoteSessionRequest>)>>,
}

impl SessionRequestRegistry {
    fn new() -> Self {
        Self {
            endpoints: Mutex::new(HashMap::new()),
        }
    }

    fn set(
        &self,
        tab_id: TabId,
        session_epoch: u64,
        request_tx: Option<flume::Sender<RemoteSessionRequest>>,
    ) {
        let mut endpoints = match self.endpoints.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(request_tx) = request_tx {
            endpoints.insert(tab_id, (session_epoch, request_tx));
        } else {
            endpoints.remove(&tab_id);
        }
    }

    fn remove(&self, tab_id: &TabId) {
        let mut endpoints = match self.endpoints.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        endpoints.remove(tab_id);
    }

    fn clear(&self) {
        let mut endpoints = match self.endpoints.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        endpoints.clear();
    }
}

impl TransferSessionSource for SessionRequestRegistry {
    fn session_request_tx(
        &self,
        tab_id: TabId,
        session_epoch: u64,
    ) -> Option<flume::Sender<RemoteSessionRequest>> {
        let endpoints = match self.endpoints.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        endpoints
            .get(&tab_id)
            .filter(|(epoch, _)| *epoch == session_epoch)
            .map(|(_, tx)| tx.clone())
    }
}

struct SessionTable {
    handles: HashMap<TabId, RemoteSessionHandle>,
    registry: Arc<SessionRequestRegistry>,
}

impl SessionTable {
    fn new() -> Self {
        Self {
            handles: HashMap::new(),
            registry: Arc::new(SessionRequestRegistry::new()),
        }
    }

    fn registry(&self) -> Arc<SessionRequestRegistry> {
        self.registry.clone()
    }

    fn insert(&mut self, tab_id: TabId, handle: RemoteSessionHandle) {
        self.registry
            .set(tab_id, handle.session_epoch, handle.request_tx.clone());
        self.handles.insert(tab_id, handle);
    }

    fn remove(&mut self, tab_id: &TabId) -> Option<RemoteSessionHandle> {
        self.registry.remove(tab_id);
        self.handles.remove(tab_id)
    }

    fn drain_all(&mut self) -> Vec<RemoteSessionHandle> {
        self.registry.clear();
        self.handles.drain().map(|(_, handle)| handle).collect()
    }
}

impl Deref for SessionTable {
    type Target = HashMap<TabId, RemoteSessionHandle>;

    fn deref(&self) -> &Self::Target {
        &self.handles
    }
}

async fn command_dispatch_loop(
    command_rx: flume::Receiver<AppCommand>,
    event_tx: flume::Sender<AppEvent>,
    trust_registry: Arc<TrustRegistry>,
    keyboard_interactive_registry: Arc<KeyboardInteractiveRegistry>,
    backend: RuntimeBackend,
    config: RuntimeBridgeConfig,
) {
    let mut sessions = SessionTable::new();
    let next_trust_id = Arc::new(AtomicU64::new(1));
    let next_keyboard_interactive_id = Arc::new(AtomicU64::new(1));
    let next_conflict_id = Arc::new(AtomicU64::new(1));
    let connection_manager = Arc::new(crate::pool::ConnectionManager::with_keyboard_interactive(
        keyboard_interactive_registry.clone(),
        next_keyboard_interactive_id.clone(),
        next_trust_id.clone(),
    ));
    let (transfer_manager_tx, transfer_manager_rx) = flume::bounded(64);
    let transfer_manager = TransferManager::new(
        event_tx.clone(),
        next_conflict_id.clone(),
        connection_manager.clone(),
        sessions.registry(),
    );
    let transfer_manager_handle = tokio::spawn(transfer_manager.run(transfer_manager_rx));

    // Real sessions share one known_hosts store so a trust decision in
    // one tab covers later sessions to the same host (plan ADR-003).
    let known_hosts: Option<(Arc<Mutex<KnownHostsStore>>, Arc<HostTrustConfig>)> = match &backend {
        RuntimeBackend::Real(trust_config) => {
            let store = KnownHostsStore::load(
                &trust_config.app_known_hosts_path,
                trust_config.user_known_hosts_path.as_deref(),
            );
            Some((Arc::new(Mutex::new(store)), Arc::new(trust_config.clone())))
        }
        #[cfg(test)]
        RuntimeBackend::Mock(_) => None,
    };

    loop {
        match command_rx.recv_async().await {
            Ok(AppCommand::Shutdown) => break,

            Ok(AppCommand::ConnectTab(cmd)) => {
                // Cancel the old session if the tab is reconnecting, and
                // reject trust requests bound to any previous epoch.
                if let Some(handle) = sessions.remove(&cmd.tab_id) {
                    handle.shutdown_in_background(config.shutdown_timeout);
                }
                trust_registry.reject_stale(cmd.tab_id, cmd.session_epoch);
                keyboard_interactive_registry.reject_stale(cmd.tab_id, cmd.session_epoch);

                #[cfg(test)]
                let trust_request_id =
                    TrustRequestId(next_trust_id.fetch_add(1, Ordering::Relaxed));

                let cancel = CancellationToken::new();
                let (join, request_tx) = match (&backend, &known_hosts) {
                    (RuntimeBackend::Real(_), Some((store, trust_config))) => {
                        let (request_tx, request_rx) = flume::bounded(16);

                        let scope =
                            RemoteEventScope::new(cmd.tab_id, cmd.session_id, cmd.session_epoch);
                        let connection_started_at = Instant::now();
                        let authentication_method = match &cmd.settings.auth {
                            macsftp_core::AuthCredential::Password { .. } => "password",
                            macsftp_core::AuthCredential::PrivateKey { .. } => "private_key",
                            macsftp_core::AuthCredential::KeyboardInteractive => {
                                "keyboard_interactive"
                            }
                            macsftp_core::AuthCredential::SshAgent { .. } => "ssh_agent",
                        };
                        info!(
                            target: "macsftp_sftp::connection",
                            host = cmd.settings.host.as_str(),
                            port = cmd.settings.port,
                            username = cmd.settings.username.as_str(),
                            tab_id = scope.tab_id.0,
                            session_id = scope.session_id.0,
                            session_epoch = scope.session_epoch,
                            authentication_method,
                            "SFTP connection started"
                        );
                        let mut receiver = connection_manager.get_or_connect(
                            &cmd.settings,
                            &cmd.pool_identity,
                            &scope,
                            store.clone(),
                            trust_config.clone(),
                            trust_registry.clone(),
                            event_tx.clone(),
                            cancel.clone(),
                        );

                        let event_tx_clone = event_tx.clone();
                        let cancel_clone = cancel.clone();
                        let host_clone = cmd.settings.host.clone();
                        let port = cmd.settings.port;
                        let connection_manager_clone = connection_manager.clone();
                        let settings_clone = cmd.settings.clone();
                        let pool_identity_clone = cmd.pool_identity.clone();
                        let store_clone = store.clone();
                        let trust_config_clone = trust_config.clone();
                        let trust_registry_clone = trust_registry.clone();

                        let join = tokio::spawn(async move {
                            const MAX_LEADER_HANDOFF_RETRIES: usize = 8;
                            let mut handoff_retries: usize = 0;
                            let connection_result = loop {
                                let result = tokio::select! {
                                    _ = cancel_clone.cancelled() => return,
                                    result = receiver.recv() => result,
                                };
                                match result {
                                    Ok(Err(
                                        crate::physical_connection::ConnectFailure::LeaderCancelled,
                                    )) if !cancel_clone.is_cancelled()
                                        && handoff_retries < MAX_LEADER_HANDOFF_RETRIES =>
                                    {
                                        handoff_retries += 1;
                                        info!(
                                            target: "macsftp_sftp::connection",
                                            host = host_clone.as_str(),
                                            port,
                                            tab_id = scope.tab_id.0,
                                            session_id = scope.session_id.0,
                                            session_epoch = scope.session_epoch,
                                            handoff_retry = handoff_retries,
                                            "pooled handshake leader closed; retrying as new leader candidate"
                                        );
                                        receiver = connection_manager_clone.get_or_connect(
                                            &settings_clone,
                                            &pool_identity_clone,
                                            &scope,
                                            store_clone.clone(),
                                            trust_config_clone.clone(),
                                            trust_registry_clone.clone(),
                                            event_tx_clone.clone(),
                                            cancel_clone.clone(),
                                        );
                                    }
                                    other => break other,
                                }
                            };
                            // Release plaintext credentials (`AuthCredential` implements
                            // `ZeroizeOnDrop`) before entering `actor.run(...)` so they
                            // are not retained in this async task across the session lifetime.
                            drop(settings_clone);
                            match connection_result {
                                Ok(Ok(shared_connection)) => {
                                    let channel_result = tokio::select! {
                                        _ = cancel_clone.cancelled() => return,
                                        result = async {
                                        let channel = shared_connection.handle.channel_open_session().await.map_err(|error| {
                                            crate::physical_connection::ConnectFailure::Connection(
                                                crate::physical_connection::sftp_connection_error(
                                                    "File Connection Failed",
                                                    "The server did not open an SSH channel for SFTP.",
                                                    &error,
                                                ),
                                            )
                                        })?;
                                        channel.request_subsystem(true, "sftp").await.map_err(|error| {
                                            crate::physical_connection::ConnectFailure::Connection(
                                                crate::physical_connection::sftp_connection_error(
                                                    "The server rejected the SFTP subsystem.",
                                                    "The server did not accept the SFTP subsystem request.",
                                                    &error,
                                                ),
                                            )
                                        })?;
                                        russh_sftp::client::SftpSession::new(channel.into_stream()).await.map_err(|error| {
                                            crate::physical_connection::ConnectFailure::Connection(
                                                crate::physical_connection::sftp_connection_error(
                                                    "The file connection couldn’t start.",
                                                    "The SFTP subsystem did not become ready.",
                                                    &error,
                                                ),
                                            )
                                        })
                                        }
                                        => result,
                                    };

                                    match channel_result {
                                        Ok(sftp) => {
                                            info!(
                                                target: "macsftp_sftp::connection",
                                                host = host_clone.as_str(),
                                                port,
                                                tab_id = scope.tab_id.0,
                                                session_id = scope.session_id.0,
                                                session_epoch = scope.session_epoch,
                                                elapsed_ms = connection_started_at.elapsed().as_millis() as u64,
                                                "SFTP connection succeeded"
                                            );
                                            let actor = RemoteSessionActor::new(
                                                cmd.tab_id,
                                                cmd.session_id,
                                                cmd.session_epoch,
                                                shared_connection,
                                                sftp,
                                                event_tx_clone,
                                            );
                                            actor.run(cancel_clone, request_rx).await;
                                        }
                                        Err(failure) => {
                                            crate::physical_connection::log_connect_failure(
                                                &host_clone,
                                                port,
                                                &scope,
                                                &failure,
                                            );
                                            let event = connection_failure_event(&scope, &failure);
                                            if let Err(send_error) =
                                                event_tx_clone.send_async(event).await
                                            {
                                                warn!(error = %send_error, "connection lifecycle event dropped");
                                            }
                                        }
                                    }
                                }
                                Ok(Err(failure)) => {
                                    crate::physical_connection::log_connect_failure(
                                        &host_clone,
                                        port,
                                        &scope,
                                        &failure,
                                    );
                                    let event = connection_failure_event(&scope, &failure);
                                    if let Err(send_error) = event_tx_clone.send_async(event).await
                                    {
                                        warn!(error = %send_error, "connection lifecycle event dropped");
                                    }
                                }
                                Err(_) => {
                                    warn!(
                                        target: "macsftp_sftp::connection",
                                        host = host_clone.as_str(),
                                        port,
                                        tab_id = scope.tab_id.0,
                                        session_id = scope.session_id.0,
                                        session_epoch = scope.session_epoch,
                                        failure = "connection_result_unavailable",
                                        "connection failed"
                                    );
                                    let error = UserFacingError::new(
                                        ErrorCode::ChannelClosed,
                                        "Connection Failed",
                                        format!("Could not connect to {host_clone}:{port}."),
                                    )
                                    .with_retryable(true);
                                    if let Err(send_error) = event_tx_clone
                                        .send_async(AppEvent::TabDisconnected(RemoteScoped::new(
                                            scope,
                                            macsftp_core::TabDisconnected {
                                                reason: macsftp_core::DisconnectReason::Error(
                                                    error,
                                                ),
                                            },
                                        )))
                                        .await
                                    {
                                        warn!(error = %send_error, "connection lifecycle event dropped");
                                    }
                                }
                            }
                        });

                        (join, Some(request_tx))
                    }
                    #[cfg(test)]
                    (RuntimeBackend::Mock(mock_config), None) => {
                        let actor = MockRemoteSessionActor::new(
                            cmd.tab_id,
                            cmd.session_id,
                            cmd.session_epoch,
                            trust_request_id,
                            mock_config.clone(),
                            event_tx.clone(),
                            trust_registry.clone(),
                        );
                        (tokio::spawn(actor.run(cancel.clone())), None)
                    }
                    _ => unreachable!("runtime backend resources must match the backend"),
                };

                // Emit TabConnecting after spawning the actor.
                let _ = event_tx
                    .send_async(AppEvent::TabConnecting { tab_id: cmd.tab_id })
                    .await;

                sessions.insert(
                    cmd.tab_id,
                    RemoteSessionHandle {
                        session_id: cmd.session_id,
                        session_epoch: cmd.session_epoch,
                        request_tx,
                        active_search: None,
                        cancel,
                        join,
                    },
                );
            }

            Ok(AppCommand::AcceptHostKey(cmd)) => {
                trust_registry.resolve(cmd.request_id, TrustDecision::TrustAndSave);
            }

            Ok(AppCommand::RejectHostKey { request_id }) => {
                trust_registry.resolve(request_id, TrustDecision::Reject);
            }

            Ok(AppCommand::RespondKeyboardInteractive(response)) => {
                keyboard_interactive_registry.resolve(response);
            }

            Ok(AppCommand::CancelKeyboardInteractive { request_id }) => {
                keyboard_interactive_registry.cancel(request_id);
            }

            Ok(AppCommand::DisconnectTab { tab_id }) | Ok(AppCommand::CloseTab { tab_id }) => {
                if let Some(handle) = sessions.remove(&tab_id) {
                    handle.shutdown_in_background(config.shutdown_timeout);
                }
                trust_registry.reject_all_for_tab(tab_id);
                keyboard_interactive_registry.reject_all_for_tab(tab_id);
            }

            Ok(AppCommand::CloseTabs { tab_ids }) => {
                for tab_id in tab_ids {
                    if let Some(handle) = sessions.remove(&tab_id) {
                        handle.shutdown_in_background(config.shutdown_timeout);
                    }
                    trust_registry.reject_all_for_tab(tab_id);
                    keyboard_interactive_registry.reject_all_for_tab(tab_id);
                }
            }

            Ok(AppCommand::RemoveRemoteTempFile {
                tab_id,
                transfer_id,
                path,
            }) => {
                let Some(session) = sessions.get(&tab_id) else {
                    warn!(
                        tab_id = tab_id.0,
                        transfer_id = transfer_id.0,
                        failure = "missing_session",
                        "residual temp cleanup could not be routed"
                    );
                    continue;
                };
                let Some(request_tx) = &session.request_tx else {
                    warn!(
                        tab_id = tab_id.0,
                        transfer_id = transfer_id.0,
                        failure = "missing_actor_mailbox",
                        "residual temp cleanup could not be routed"
                    );
                    continue;
                };
                match request_tx
                    .try_send(RemoteSessionRequest::RemoveRemoteTempFile { transfer_id, path })
                {
                    Ok(()) => {}
                    Err(flume::TrySendError::Full(_)) => warn!(
                        tab_id = tab_id.0,
                        transfer_id = transfer_id.0,
                        failure = "actor_mailbox_full",
                        "residual temp cleanup deferred until the next connection"
                    ),
                    Err(flume::TrySendError::Disconnected(_)) => warn!(
                        tab_id = tab_id.0,
                        transfer_id = transfer_id.0,
                        failure = "actor_mailbox_disconnected",
                        "residual temp cleanup deferred until the next connection"
                    ),
                }
            }
            Ok(AppCommand::ResolveRemoteEntry {
                tab_id,
                session_epoch,
                path,
            }) => {
                route_resolve_remote_entry(tab_id, session_epoch, path, &sessions, &event_tx).await;
            }
            Ok(AppCommand::SearchRemoteDir(command)) => {
                let Some(session) = sessions.handles.get_mut(&command.tab_id) else {
                    continue;
                };
                if session.session_epoch != command.session_epoch {
                    continue;
                }
                if let Some((_, prev_cancel)) = session.active_search.take() {
                    prev_cancel.cancel();
                }
                let Some(request_tx) = &session.request_tx else {
                    continue;
                };
                let search_cancel = CancellationToken::new();
                let search_id = command.search_id;
                let scope = RemoteEventScope::new(
                    command.tab_id,
                    session.session_id,
                    session.session_epoch,
                );
                match request_tx.try_send(RemoteSessionRequest::SearchRemoteDir {
                    command,
                    cancel: search_cancel.clone(),
                }) {
                    Ok(()) => {
                        session.active_search = Some((search_id, search_cancel));
                    }
                    Err(_) => {
                        let _ = event_tx
                            .send_async(AppEvent::RemoteSearchFailed(RemoteScoped::new(
                                scope,
                                macsftp_core::RemoteSearchFailed {
                                    search_id,
                                    error: UserFacingError::new(
                                        ErrorCode::ChannelClosed,
                                        "Search Couldn’t Start",
                                        "The remote session is busy or disconnected. Try again.",
                                    )
                                    .with_retryable(true),
                                },
                            )))
                            .await;
                    }
                }
            }

            Ok(AppCommand::CancelRemoteSearch { tab_id, search_id }) => {
                if let Some(session) = sessions.handles.get_mut(&tab_id)
                    && session
                        .active_search
                        .as_ref()
                        .is_some_and(|(active_id, _)| *active_id == search_id)
                    && let Some((_, search_cancel)) = session.active_search.take()
                {
                    search_cancel.cancel();
                }
            }

            Ok(AppCommand::ReadRemoteDir { tab_id, path }) => {
                let Some(session) = sessions.get(&tab_id) else {
                    continue;
                };
                let Some(request_tx) = &session.request_tx else {
                    continue;
                };

                let request_result = request_tx.try_send(RemoteSessionRequest::ReadDir { path });
                let request_failure = match request_result {
                    Ok(()) => None,
                    Err(flume::TrySendError::Full(RemoteSessionRequest::ReadDir { path })) => {
                        Some((
                            path,
                            "The remote directory request queue is full. Try again.",
                        ))
                    }
                    Err(flume::TrySendError::Disconnected(RemoteSessionRequest::ReadDir {
                        path,
                    })) => Some((
                        path,
                        "The remote session is no longer available. Reconnect and try again.",
                    )),
                    _ => None,
                };
                if let Some((path, message)) = request_failure {
                    let scope =
                        RemoteEventScope::new(tab_id, session.session_id, session.session_epoch);
                    let error = UserFacingError::new(
                        ErrorCode::ChannelClosed,
                        "The server folder couldn’t be loaded.",
                        message,
                    )
                    .with_retryable(true);
                    let _ = event_tx
                        .send_async(AppEvent::RemoteOperationFailed(RemoteScoped::new(
                            scope,
                            RemoteOperationFailure {
                                operation: "Read remote directory".to_string(),
                                path: Some(path),
                                error,
                            },
                        )))
                        .await;
                }
            }

            Ok(AppCommand::CheckRemoteEditSnapshot(command)) => {
                // Route the check to the live browsing actor without blocking
                // GPUI: GPUI only delivered the command into the bounded
                // runtime bridge. Any failure to reach a live actor is reported
                // as a dispatch failure so the coordinator can reset the exact
                // pending check tuple and retry the save.
                route_check_remote_edit_snapshot(command, &sessions, &event_tx).await;
            }

            Ok(AppCommand::StartTransfer(command)) => {
                if let Err(error) = transfer_manager_tx
                    .send_async(TransferManagerRequest::Start(Box::new(command)))
                    .await
                {
                    warn!(error = %error, "transfer start could not reach transfer manager");
                }
            }

            Ok(AppCommand::CancelTransfer {
                transfer_id,
                plan_id,
            }) => {
                if let Err(error) = transfer_manager_tx
                    .send_async(TransferManagerRequest::Cancel {
                        transfer_id,
                        plan_id,
                    })
                    .await
                {
                    warn!(
                        error = %error,
                        "transfer cancellation could not reach transfer manager"
                    );
                }
            }

            Ok(AppCommand::RetryTransfer { transfer_id }) => {
                if let Err(error) = transfer_manager_tx
                    .send_async(TransferManagerRequest::Retry { transfer_id })
                    .await
                {
                    warn!(
                        error = %error,
                        "transfer retry could not reach transfer manager"
                    );
                }
            }

            Ok(AppCommand::PauseTransferPlan { plan_id }) => {
                if let Err(error) = transfer_manager_tx
                    .send_async(TransferManagerRequest::PausePlan { plan_id })
                    .await
                {
                    warn!(
                        error = %error,
                        "transfer pause could not reach transfer manager"
                    );
                }
            }

            Ok(AppCommand::ResumeTransferPlan { plan_id }) => {
                if let Err(error) = transfer_manager_tx
                    .send_async(TransferManagerRequest::ResumePlan { plan_id })
                    .await
                {
                    warn!(
                        error = %error,
                        "transfer resume could not reach transfer manager"
                    );
                }
            }

            Ok(AppCommand::PauseAllTransfers) => {
                if let Err(error) = transfer_manager_tx
                    .send_async(TransferManagerRequest::PauseAll)
                    .await
                {
                    warn!(
                        error = %error,
                        "pause-all command could not reach transfer manager"
                    );
                }
            }

            Ok(AppCommand::ResumeAllTransfers) => {
                if let Err(error) = transfer_manager_tx
                    .send_async(TransferManagerRequest::ResumeAll)
                    .await
                {
                    warn!(
                        error = %error,
                        "resume-all command could not reach transfer manager"
                    );
                }
            }

            Ok(AppCommand::SetTransferBandwidthLimits(limits)) => {
                if let Err(error) = transfer_manager_tx
                    .send_async(TransferManagerRequest::SetBandwidthLimits(limits))
                    .await
                {
                    warn!(
                        error = %error,
                        "bandwidth limit update could not reach transfer manager"
                    );
                }
            }

            Ok(AppCommand::ResolveTransferConflict(command)) => {
                if let Err(error) = transfer_manager_tx
                    .send_async(TransferManagerRequest::ResolveConflict {
                        request_id: command.request_id,
                        decision: command.decision,
                    })
                    .await
                {
                    warn!(error = %error, "conflict decision transfer manager is unavailable");
                }
            }

            Ok(AppCommand::Fs(command)) => {
                dispatch_fs_command(command, &sessions, &event_tx).await;
            }

            Err(flume::RecvError::Disconnected) => break,
        }
    }

    // Shutdown cleanup: cancel all actors and reject all pending requests.
    shutdown_session_tasks(sessions.drain_all(), config.shutdown_timeout).await;
    drop(transfer_manager_tx);
    if let Err(error) = transfer_manager_handle.await {
        warn!(error = %error, "transfer manager did not shut down cleanly");
    }
    trust_registry.reject_all();
    keyboard_interactive_registry.reject_all();
}

/// A simple source-side throttle for progress events.
///
/// Per ADR-002, `TransferProgress` must be throttled at source (before
/// entering the event channel) to at most `max_hz` events per second per
/// transfer. The drain-side coalescing is fallback only.
pub struct ProgressThrottle {
    max_interval: Duration,
    last_sent: Option<Instant>,
}

impl ProgressThrottle {
    pub fn new(max_hz: u8) -> Self {
        // Guard against zero — treat as "no throttle" via a tiny interval.
        let hz = if max_hz == 0 { 1 } else { max_hz };
        let max_interval = Duration::from_nanos(1_000_000_000 / hz as u64);
        Self {
            max_interval,
            last_sent: None,
        }
    }

    /// Returns `true` if a progress event should be sent now, `false` if it
    /// should be suppressed. The caller must call this *before* constructing
    /// the event to avoid wasted allocations.
    pub fn should_send(&mut self, now: Instant) -> bool {
        match self.last_sent {
            Some(last) if now.duration_since(last) < self.max_interval => false,
            _ => {
                self.last_sent = Some(now);
                true
            }
        }
    }

    /// Force-reset the throttle state. Useful when a transfer transitions
    /// to a terminal state and the final progress must be emitted.
    pub fn reset(&mut self) {
        self.last_sent = None;
    }
}

/// Route `AppCommand::ResolveRemoteEntry` to the live browsing actor.
///
/// The UI sets a "Checking the link…" status before dispatching, so every path
/// that cannot reach an actor must answer with an event — otherwise the status
/// would never clear. A missing session or a superseded epoch is reported as
/// `RemoteEntryResolveFailed` (epoch-correlated: no live `SessionId` exists);
/// a reachable actor's own queue failures are reported through the normal
/// scoped resolution event.
async fn route_resolve_remote_entry(
    tab_id: TabId,
    session_epoch: u64,
    path: RemotePath,
    sessions: &HashMap<TabId, RemoteSessionHandle>,
    event_tx: &flume::Sender<AppEvent>,
) {
    let Some(session) = sessions.get(&tab_id) else {
        emit_remote_entry_resolve_failure(
            event_tx,
            tab_id,
            session_epoch,
            path,
            "Connect to the server before opening this item.",
        )
        .await;
        return;
    };
    if session.session_epoch != session_epoch {
        // Stale command after a reconnect: the tab's pending state belongs to
        // a different session, so this failure is correlated by epoch only.
        emit_remote_entry_resolve_failure(
            event_tx,
            tab_id,
            session_epoch,
            path,
            "This tab reconnected. Open the item again.",
        )
        .await;
        return;
    }
    let Some(request_tx) = &session.request_tx else {
        emit_remote_entry_resolve_failure(
            event_tx,
            tab_id,
            session_epoch,
            path,
            "This session does not support file operations.",
        )
        .await;
        return;
    };
    let request_failure =
        match request_tx.try_send(RemoteSessionRequest::ResolveEntry { path: path.clone() }) {
            Ok(()) => None,
            Err(flume::TrySendError::Full(_)) => Some("The remote session is busy. Try again."),
            Err(flume::TrySendError::Disconnected(_)) => {
                Some("The remote session is no longer available. Reconnect and try again.")
            }
        };
    let Some(message) = request_failure else {
        return;
    };
    let scope = RemoteEventScope::new(tab_id, session.session_id, session.session_epoch);
    let _ = event_tx
        .send_async(AppEvent::RemoteEntryResolved(RemoteScoped::new(
            scope,
            macsftp_core::RemoteEntryResolution {
                path,
                kind: macsftp_core::FileKind::Unknown,
                target: None,
                size: None,
                modified_at: None,
                error: Some(UserFacingError::new(
                    ErrorCode::ChannelClosed,
                    "Open Item Failed",
                    message,
                )),
            },
        )))
        .await;
}

/// Report that an entry resolution never reached a live browsing actor. The
/// event carries no `SessionId` (there is none), so the UI clears its pending
/// state by matching tab + epoch instead.
async fn emit_remote_entry_resolve_failure(
    event_tx: &flume::Sender<AppEvent>,
    tab_id: TabId,
    session_epoch: u64,
    path: RemotePath,
    message: &str,
) {
    let error = UserFacingError::new(ErrorCode::ChannelClosed, "Open Item Failed", message);
    if let Err(send_error) = event_tx
        .send_async(AppEvent::RemoteEntryResolveFailed(
            macsftp_core::RemoteEntryResolveFailure {
                tab_id,
                session_epoch,
                path,
                error,
            },
        ))
        .await
    {
        warn!(error = %send_error, "remote entry resolve failure event dropped");
    }
}

/// Translate a physical connection failure into the lifecycle event the
/// runtime publishes for this logical connection attempt.
///
/// The logical `scope` is supplied by the caller — it is never read from the
/// failure, so a pooled handshake shared by several waiters gives each waiter
/// its own scoped terminal event (including `AuthFailed` and `HostKeyMismatch`).
fn connection_failure_event(
    scope: &RemoteEventScope,
    failure: &crate::physical_connection::ConnectFailure,
) -> AppEvent {
    failure.to_app_event(scope)
}

/// Emit a `RemoteEditSnapshotDispatchFailed` when a check command cannot reach
/// a live actor (missing/stale session, no actor sender, or a full/disconnected
/// actor queue). The event carries no `SessionId`: routing never reached a
/// session, so it is epoch-correlated rather than remote-session-scoped. The
/// coordinator matches it only by the exact `(tab_id, session_epoch,
/// edit_session_id, check_id, path)` tuple, so an old dispatch failure cannot
/// reset a replacement check. The `detail` is structural and path-free; the
/// command path is never logged.
async fn emit_remote_edit_dispatch_failure(
    event_tx: &flume::Sender<AppEvent>,
    command: CheckRemoteEditSnapshotCommand,
    detail: &'static str,
) {
    let error = UserFacingError::new(ErrorCode::ChannelClosed, "Server Check Failed", detail)
        .with_retryable(true);
    if let Err(send_error) = event_tx
        .send_async(AppEvent::RemoteEditSnapshotDispatchFailed(
            RemoteEditSnapshotDispatchFailed {
                tab_id: command.tab_id,
                session_epoch: command.session_epoch,
                edit_session_id: command.edit_session_id,
                check_id: command.check_id,
                path: command.path,
                error,
            },
        ))
        .await
    {
        warn!(error = %send_error, "remote edit dispatch failure event dropped");
    }
}

/// Route `AppCommand::CheckRemoteEditSnapshot` to the live browsing actor.
///
/// This is the unit-testable core of the `CheckRemoteEditSnapshot` dispatch
/// arm: GPUI already delivered the command into the bounded runtime bridge, so
/// this must not block. Every failure to reach a live actor is reported as a
/// `RemoteEditSnapshotDispatchFailed` so the coordinator can reset the exact
/// pending `(tab_id, session_epoch, edit_session_id, check_id, path)` tuple and
/// retry the save. No fabricated `SessionId`/`RemoteEventScope` is used because
/// routing never reached a live actor — the event is epoch-correlated, and
/// [`macsftp_core::AppEvent::route`] sends it to the process-owned edit-check
/// sink rather than to a window.
async fn route_check_remote_edit_snapshot(
    command: CheckRemoteEditSnapshotCommand,
    sessions: &HashMap<TabId, RemoteSessionHandle>,
    event_tx: &flume::Sender<AppEvent>,
) {
    let Some(session) = sessions.get(&command.tab_id) else {
        emit_remote_edit_dispatch_failure(
            event_tx,
            command,
            "Connect to the server before editing remote files.",
        )
        .await;
        return;
    };
    if session.session_epoch != command.session_epoch {
        // Stale command after reconnect: the tab's edit sessions were already
        // reset to Editing by update_epoch_for_tab, so report the dispatch
        // failure. The coordinator will no-op it against the new session
        // (different epoch/check_id) and the watcher re-checks the save.
        emit_remote_edit_dispatch_failure(
            event_tx,
            command,
            "This edit session's connection changed. Save again to retry.",
        )
        .await;
        return;
    }
    let Some(request_tx) = &session.request_tx else {
        emit_remote_edit_dispatch_failure(
            event_tx,
            command,
            "This session does not support file operations.",
        )
        .await;
        return;
    };
    match request_tx.try_send(RemoteSessionRequest::CheckRemoteEditSnapshot {
        edit_session_id: command.edit_session_id,
        check_id: command.check_id,
        path: command.path.clone(),
    }) {
        Ok(()) => {}
        Err(flume::TrySendError::Full(_)) => {
            emit_remote_edit_dispatch_failure(
                event_tx,
                command,
                "The remote session is busy. Try again.",
            )
            .await;
        }
        Err(flume::TrySendError::Disconnected(_)) => {
            emit_remote_edit_dispatch_failure(
                event_tx,
                command,
                "The remote session is no longer available. Reconnect and try again.",
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer_manager::{fail_planned_jobs, transfer_handoff_error};
    use macsftp_core::{
        AuthCredential, ConflictPolicy, ConnectCommand, ConnectionPoolIdentity, ConnectionSettings,
        EditCheckId, EditSessionId, HostKeyDecisionCommand, LocalPath, MetadataPolicy, ProfileId,
        RemotePath, SessionId, StartTransferCommand, TabId, TransferDirection, TransferEndpoint,
        TransferId, TransferJob, TransferPlanId, TransferPlanState, TransferState,
    };
    use tokio::sync::oneshot;

    /// Placeholder settings — the mock backend never dials them.
    fn test_settings() -> ConnectionSettings {
        ConnectionSettings {
            host: "mock.example.com".to_string(),
            port: 22,
            username: "tester".to_string(),
            auth: AuthCredential::Password {
                password: "unused".to_string(),
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        }
    }
    use std::time::Duration;

    #[test]
    fn runtime_client_try_send_rejects_when_channel_full() {
        // A live bridge drains its command channel on a runtime thread, so
        // "the channel is full" is a race. Exercise the non-blocking contract
        // directly against a bounded channel with no consumer instead.
        let (command_tx, command_rx) = flume::bounded(1);
        let client = RuntimeClient::new(command_tx);

        // Fill the single-slot command channel.
        client
            .try_send(AppCommand::CloseTab { tab_id: TabId(1) })
            .expect("first command should fit");

        // Second send must return ChannelFull, not block.
        let result = client.try_send(AppCommand::CloseTab { tab_id: TabId(2) });
        assert_eq!(result, Err(CommandDispatchError::ChannelFull));

        // Keep the receiver alive until the assertion above, so the channel is
        // full rather than disconnected.
        drop(command_rx);
    }

    #[test]
    fn event_receiver_gets_events_via_recv_async() {
        let config = RuntimeBridgeConfig::default();
        let mut controller = RuntimeController::start_mock(config);
        let mut event_rx = controller
            .take_event_receiver()
            .expect("event receiver should be available once");
        let event_tx = controller.event_sender().clone();

        // Run the async send/receive on the controller's own runtime.
        // block_on executes on the calling thread; the spawned command loop
        // runs on worker threads, so there is no conflict.
        controller.runtime().block_on(async move {
            let test_event = AppEvent::TransferCompleted {
                transfer_id: TransferId(42),
            };
            event_tx
                .send_async(test_event.clone())
                .await
                .expect("event should be sent");

            let received = event_rx.recv().await;
            assert_eq!(received, Some(test_event));
        });

        // Shutdown outside any async context — Runtime::shutdown_timeout
        // does blocking work and must not be called from within a runtime.
        controller.shutdown();
    }

    #[test]
    fn shutdown_terminates_runtime_within_timeout() {
        let config = RuntimeBridgeConfig {
            shutdown_timeout: Duration::from_millis(500),
            ..RuntimeBridgeConfig::default()
        };
        let controller = RuntimeController::start_mock(config);

        let start = Instant::now();
        controller.shutdown();
        let elapsed = start.elapsed();

        // Shutdown should complete well within a few seconds.
        // The timeout is 500ms; allow generous margin for runtime teardown.
        assert!(
            elapsed < Duration::from_secs(3),
            "shutdown took too long: {elapsed:?}"
        );
    }

    #[test]
    fn session_shutdown_cancels_and_joins_actor_task() {
        use std::sync::atomic::AtomicBool;

        let controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());
        controller.runtime().block_on(async {
            let cancel = CancellationToken::new();
            let observed = Arc::new(AtomicBool::new(false));
            let observed_in_task = observed.clone();
            let cancel_in_task = cancel.clone();
            let join = tokio::spawn(async move {
                cancel_in_task.cancelled().await;
                observed_in_task.store(true, Ordering::SeqCst);
            });
            let handle = RemoteSessionHandle {
                session_id: SessionId(1),
                session_epoch: 1,
                request_tx: None,
                active_search: None,
                cancel,
                join,
            };

            shutdown_session_tasks(vec![handle], Duration::from_secs(1)).await;

            assert!(
                observed.load(Ordering::SeqCst),
                "session shutdown must let the actor observe cancellation"
            );
        });
        controller.shutdown();
    }

    #[test]
    fn progress_throttle_suppresses_events_within_interval() {
        let mut throttle = ProgressThrottle::new(10); // 10 Hz → 100ms interval
        let base = Instant::now();

        assert!(throttle.should_send(base));
        assert!(
            !throttle.should_send(base + Duration::from_millis(50)),
            "event within interval should be suppressed"
        );
        assert!(
            throttle.should_send(base + Duration::from_millis(101)),
            "event after interval should pass"
        );
    }

    #[test]
    fn progress_throttle_reset_allows_immediate_send() {
        let mut throttle = ProgressThrottle::new(10);
        let now = Instant::now();

        assert!(throttle.should_send(now));
        throttle.reset();
        assert!(
            throttle.should_send(now),
            "after reset, send should be allowed"
        );
    }

    #[test]
    fn runtime_client_returns_channel_closed_after_shutdown() {
        let config = RuntimeBridgeConfig {
            shutdown_timeout: Duration::from_millis(200),
            ..RuntimeBridgeConfig::default()
        };
        let controller = RuntimeController::start_mock(config);
        let client = controller.client();

        controller.shutdown();

        // After shutdown, the command channel sender is disconnected.
        let result = client.try_send(AppCommand::CloseTab { tab_id: TabId(1) });
        assert_eq!(
            result,
            Err(CommandDispatchError::ChannelClosed),
            "post-shutdown send should report channel closed"
        );
    }

    #[test]
    fn event_receiver_returns_none_when_channel_disconnected() {
        let (event_tx, mut receiver) = test_event_channel(4);

        // Drop the sender — channel is now empty and disconnected.
        drop(event_tx);

        // Use a helper thread to run the async recv, since recv on a
        // disconnected empty channel returns immediately.
        let helper = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("helper runtime");

        let result = helper.block_on(async { receiver.recv().await });
        assert!(
            result.is_none(),
            "recv on disconnected empty channel should return None"
        );

        helper.shutdown_timeout(Duration::from_secs(1));
    }

    #[test]
    fn event_receiver_try_recv_drains_without_blocking() {
        let (event_tx, mut receiver) = test_event_channel(4);

        // No events yet — try_recv should return None immediately.
        assert!(receiver.try_recv().is_none());

        // Push an event synchronously, then try_recv should get it.
        event_tx
            .send(AppEvent::TransferSkipped {
                transfer_id: TransferId(7),
            })
            .expect("send should succeed with a live subscriber");

        let event = receiver
            .try_recv()
            .expect("try_recv should return the pending event");
        assert_eq!(
            event,
            AppEvent::TransferSkipped {
                transfer_id: TransferId(7),
            }
        );

        // Channel is now empty again.
        assert!(receiver.try_recv().is_none());
    }

    #[test]
    fn runtime_event_receiver_has_one_authoritative_owner() {
        let mut controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());

        assert!(controller.take_event_receiver().is_some());
        assert!(controller.take_event_receiver().is_none());

        controller.shutdown();
    }

    #[test]
    fn bounded_event_receiver_applies_backpressure_without_losing_events() {
        let (event_tx, mut receiver) = test_event_channel(2);
        let helper = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("helper runtime");

        helper.block_on(async move {
            let sender = tokio::spawn(async move {
                for id in 0u64..6 {
                    event_tx
                        .send_async(AppEvent::TransferCompleted {
                            transfer_id: TransferId(id),
                        })
                        .await
                        .expect("receiver should remain connected");
                }
            });

            tokio::task::yield_now().await;
            for expected_id in 0u64..6 {
                assert_eq!(
                    receiver.recv().await,
                    Some(AppEvent::TransferCompleted {
                        transfer_id: TransferId(expected_id),
                    })
                );
            }
            sender.await.expect("sender task should finish");
        });

        helper.shutdown_timeout(Duration::from_secs(1));
    }

    #[test]
    fn command_dispatch_loop_exits_on_shutdown_command() {
        let config = RuntimeBridgeConfig {
            shutdown_timeout: Duration::from_millis(500),
            ..RuntimeBridgeConfig::default()
        };
        let controller = RuntimeController::start_mock(config);
        let client = controller.client();

        // Send a few non-shutdown commands first — they should be accepted
        // but not cause any panics or hangs.
        for tab_index in 0u64..5 {
            client
                .try_send(AppCommand::CloseTab {
                    tab_id: TabId(tab_index),
                })
                .expect("command should fit in default-capacity channel");
        }

        // Send Shutdown — the dispatch loop should break and exit.
        client
            .try_send(AppCommand::Shutdown)
            .expect("shutdown command should fit");

        // Give the dispatch loop a moment to process the Shutdown.
        // This is a smoke test; the real correctness is that shutdown()
        // below completes within its timeout.
        controller.shutdown();
    }

    #[test]
    fn progress_throttle_handles_high_hz_without_panic() {
        // 255 Hz — near the u8 max. Should not overflow or panic.
        let mut throttle = ProgressThrottle::new(255);
        let now = Instant::now();

        assert!(throttle.should_send(now));
        // Immediately after — suppressed because interval hasn't elapsed.
        assert!(!throttle.should_send(now));
    }

    #[test]
    fn progress_throttle_zero_hz_does_not_divide_by_zero() {
        // Zero Hz is nonsensical but must not panic. We clamp to 1 Hz.
        let mut throttle = ProgressThrottle::new(0);
        let now = Instant::now();

        assert!(throttle.should_send(now));
    }

    #[test]
    fn multiple_events_flow_through_bounded_event_channel() {
        let config = RuntimeBridgeConfig {
            event_channel_capacity: 8,
            ..RuntimeBridgeConfig::default()
        };
        let mut controller = RuntimeController::start_mock(config);
        let mut event_rx = controller
            .take_event_receiver()
            .expect("event receiver should be available once");
        let event_tx = controller.event_sender().clone();

        controller.runtime().block_on(async move {
            // Push several events and verify they all arrive in order.
            for id in 0u64..8 {
                event_tx
                    .send_async(AppEvent::TransferCompleted {
                        transfer_id: TransferId(id),
                    })
                    .await
                    .expect("event should be sent");
            }

            for expected_id in 0u64..8 {
                let event = event_rx.recv().await;
                assert_eq!(
                    event,
                    Some(AppEvent::TransferCompleted {
                        transfer_id: TransferId(expected_id),
                    }),
                    "events should arrive in FIFO order"
                );
            }
        });

        controller.shutdown();
    }

    #[test]
    fn start_transfer_streams_a_local_upload_plan() {
        let fixture_path =
            std::env::temp_dir().join(format!("macsftp-runtime-plan-{}", std::process::id()));
        std::fs::write(&fixture_path, b"plan me").expect("write planning fixture");

        let mut controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());
        let client = controller.client();
        let mut events = controller
            .take_event_receiver()
            .expect("event receiver should be available once");

        controller.runtime().block_on(async {
            client
                .try_send(AppCommand::StartTransfer(StartTransferCommand {
                    tab_id: TabId(1),
                    session_epoch: 1,
                    profile_id: ProfileId(1),
                    remote_connection_key: None,
                    destination_remote: None,
                    direction: TransferDirection::Upload,
                    sources: vec![TransferEndpoint::Local(LocalPath::new(
                        fixture_path.display().to_string(),
                    ))],
                    destination: TransferEndpoint::Remote(RemotePath::new("/uploads/plan.txt")),
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::default(),
                    exclude_patterns: Vec::new(),
                }))
                .expect("start transfer should send");

            let started = recv_timeout(&mut events, "TransferPlanStarted").await;
            let plan_id = match started {
                AppEvent::TransferPlanStarted(snapshot) => {
                    assert_eq!(snapshot.plan.state, TransferPlanState::Planning);
                    assert_eq!(snapshot.root_job.state, TransferState::Planning);
                    snapshot.plan.id
                }
                other => panic!("expected TransferPlanStarted, got {other:?}"),
            };
            let progress = recv_timeout(&mut events, "TransferPlanProgress").await;
            assert!(matches!(
                progress,
                AppEvent::TransferPlanProgress(progress)
                    if progress.plan_id == plan_id && progress.planned_count == 1
            ));
            let completed = recv_timeout(&mut events, "TransferPlanCompleted").await;
            assert!(matches!(
                completed,
                AppEvent::TransferPlanCompleted { plan_id: completed_plan_id }
                    if completed_plan_id == plan_id
            ));
        });

        controller.shutdown();
        std::fs::remove_file(&fixture_path).expect("remove planning fixture");
    }

    #[test]
    fn cancelling_transfer_plan_stops_handoff_and_emits_plan_cancelled() {
        let fixture_path = std::env::temp_dir().join(format!(
            "macsftp-runtime-cancel-handoff-{}",
            std::process::id()
        ));
        std::fs::write(&fixture_path, b"cancel me").expect("write planning fixture");

        let config = RuntimeBridgeConfig {
            event_channel_capacity: 1,
            ..RuntimeBridgeConfig::default()
        };
        let mut controller = RuntimeController::start_mock(config);
        let client = controller.client();
        let mut events = controller
            .take_event_receiver()
            .expect("event receiver should be available once");

        controller.runtime().block_on(async {
            client
                .try_send(AppCommand::StartTransfer(StartTransferCommand {
                    tab_id: TabId(1),
                    session_epoch: 1,
                    profile_id: ProfileId(1),
                    remote_connection_key: None,
                    destination_remote: None,
                    direction: TransferDirection::Upload,
                    sources: vec![TransferEndpoint::Local(LocalPath::new(
                        fixture_path.display().to_string(),
                    ))],
                    destination: TransferEndpoint::Remote(RemotePath::new("/uploads/cancel.txt")),
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::default(),
                    exclude_patterns: Vec::new(),
                }))
                .expect("start transfer should send");

            // Leave the one-slot channel full with PlanStarted. The planner
            // cannot finish or reach handoff until the event is consumed.
            tokio::time::timeout(Duration::from_secs(2), async {
                while !controller.event_sender().is_full() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("plan start should fill the event channel");

            // IDs start at one for a new runtime; the only possible queued
            // event is the start of its first plan.
            client
                .try_send(AppCommand::CancelTransfer {
                    transfer_id: TransferId(1),
                    plan_id: Some(TransferPlanId(1)),
                })
                .expect("cancel should send");

            // A later dispatcher command acknowledges that the cancel was handled.
            let request_id = TrustRequestId(100);
            let (responder, response) = oneshot::channel();
            controller.trust_registry.register(
                request_id,
                crate::trust::TrustRegistryEntry {
                    tab_id: TabId(99),
                    session_epoch: 1,
                    responder,
                },
            );
            client
                .try_send(AppCommand::RejectHostKey { request_id })
                .expect("barrier command should send");
            tokio::time::timeout(Duration::from_secs(2), response)
                .await
                .expect("cancel should be processed while planning is blocked")
                .expect("barrier response should arrive");

            let (plan_id, root_job_id) = match recv_timeout(&mut events, "plan started").await {
                AppEvent::TransferPlanStarted(snapshot) => (snapshot.plan.id, snapshot.root_job.id),
                other => panic!("expected TransferPlanStarted, got {other:?}"),
            };
            assert_eq!((plan_id, root_job_id), (TransferPlanId(1), TransferId(1)));

            loop {
                match recv_timeout(&mut events, "plan cancelled").await {
                    AppEvent::TransferPlanProgress(_) => {}
                    // Planning may already be blocked sending this after
                    // PlanStarted filled the one-slot channel. Cancel still
                    // has to stop handoff and emit PlanCancelled afterwards.
                    AppEvent::TransferPlanCompleted {
                        plan_id: completed_id,
                    } => {
                        assert_eq!(completed_id, plan_id);
                    }
                    AppEvent::TransferPlanCancelled {
                        plan_id: cancelled_id,
                    } => {
                        assert_eq!(cancelled_id, plan_id);
                        break;
                    }
                    other => panic!("expected cancellation, got {other:?}"),
                }
            }
        });

        controller.shutdown();
        std::fs::remove_file(&fixture_path).expect("remove planning fixture");
    }

    #[test]
    fn retry_transfer_restarts_failed_local_planning() {
        let fixture_path = std::env::temp_dir().join(format!(
            "macsftp-runtime-planning-retry-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&fixture_path);
        let mut controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());
        let client = controller.client();
        let mut events = controller
            .take_event_receiver()
            .expect("event receiver should be available once");

        controller.runtime().block_on(async {
            client
                .try_send(AppCommand::StartTransfer(StartTransferCommand {
                    tab_id: TabId(1),
                    session_epoch: 1,
                    profile_id: ProfileId(1),
                    remote_connection_key: None,
                    destination_remote: None,
                    direction: TransferDirection::Upload,
                    sources: vec![TransferEndpoint::Local(LocalPath::new(
                        fixture_path.display().to_string(),
                    ))],
                    destination: TransferEndpoint::Remote(RemotePath::new("/uploads/retry.txt")),
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::default(),
                    exclude_patterns: Vec::new(),
                }))
                .expect("start transfer should send");

            let first_root_id = match recv_timeout(&mut events, "first plan started").await {
                AppEvent::TransferPlanStarted(snapshot) => snapshot.root_job.id,
                other => panic!("expected first TransferPlanStarted, got {other:?}"),
            };
            assert!(matches!(
                recv_timeout(&mut events, "first plan failed").await,
                AppEvent::TransferPlanFailed { .. }
            ));

            std::fs::write(&fixture_path, b"retry").expect("create retry planning source");
            client
                .try_send(AppCommand::RetryTransfer {
                    transfer_id: first_root_id,
                })
                .expect("retry command should send");

            match recv_timeout(&mut events, "retry plan started").await {
                AppEvent::TransferPlanStarted(snapshot) => {
                    assert_ne!(snapshot.root_job.id, first_root_id);
                }
                other => panic!("expected retry TransferPlanStarted, got {other:?}"),
            }
            assert!(matches!(
                recv_timeout(&mut events, "retry plan progress").await,
                AppEvent::TransferPlanProgress(_)
            ));
            assert!(matches!(
                recv_timeout(&mut events, "retry plan completed").await,
                AppEvent::TransferPlanCompleted { .. }
            ));
        });

        controller.shutdown();
        std::fs::remove_file(&fixture_path).expect("remove retry planning fixture");
    }

    // ── T1.4: post-planning handoff compensation ───────────────
    //
    // All three handoff-failure branches (no connection receiver,
    // dropped connection responder, closed transfer manager) route
    // through `fail_planned_jobs`, which emits one non-retryable
    // `TransferFailed` per planned child job. The core reducer then
    // cascades the plan + root job to a terminal state via
    // `finalize_plan_for_job`.

    #[test]
    fn handoff_without_connection_receiver_fails_all_jobs() {
        let fixture_path =
            std::env::temp_dir().join(format!("macsftp-runtime-handoff-{}", std::process::id()));
        std::fs::write(&fixture_path, b"handoff").expect("write planning fixture");

        let mut controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());
        let client = controller.client();
        let mut events = controller
            .take_event_receiver()
            .expect("event receiver should be available once");

        controller.runtime().block_on(async {
            client
                .try_send(AppCommand::StartTransfer(StartTransferCommand {
                    tab_id: TabId(1),
                    session_epoch: 1,
                    profile_id: ProfileId(1),
                    remote_connection_key: None,
                    destination_remote: None,
                    direction: TransferDirection::Upload,
                    sources: vec![TransferEndpoint::Local(LocalPath::new(
                        fixture_path.display().to_string(),
                    ))],
                    destination: TransferEndpoint::Remote(RemotePath::new("/uploads/handoff.txt")),
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::default(),
                    exclude_patterns: Vec::new(),
                }))
                .expect("start transfer should send");

            let started = recv_timeout(&mut events, "TransferPlanStarted").await;
            let (plan_id, root_job_id) = match started {
                AppEvent::TransferPlanStarted(snapshot) => (snapshot.plan.id, snapshot.root_job.id),
                other => panic!("expected TransferPlanStarted, got {other:?}"),
            };
            let progress = recv_timeout(&mut events, "TransferPlanProgress").await;
            let child_ids = match progress {
                AppEvent::TransferPlanProgress(progress) if progress.plan_id == plan_id => progress
                    .child_jobs
                    .iter()
                    .map(|job| job.id)
                    .collect::<Vec<_>>(),
                other => panic!("expected TransferPlanProgress, got {other:?}"),
            };
            assert!(
                !child_ids.is_empty(),
                "planner must publish at least one child job"
            );

            let _completed = recv_timeout(&mut events, "TransferPlanCompleted").await;

            // No session exists for TabId(1), so the handoff has no transfer
            // channel. Every published child must be failed exactly once with
            // a non-retryable error — never left queued forever.
            let mut failed_ids = Vec::new();
            for _ in &child_ids {
                match recv_timeout(&mut events, "TransferFailed").await {
                    AppEvent::TransferFailed(failure) => {
                        assert!(
                            !failure.error.retryable,
                            "handoff failure must be non-retryable (no dead Retry control)"
                        );
                        failed_ids.push(failure.transfer_id);
                    }
                    other => panic!("expected TransferFailed, got {other:?}"),
                }
            }
            assert_eq!(
                failed_ids.len(),
                child_ids.len(),
                "every published child must be failed exactly once"
            );
            for id in &child_ids {
                assert!(
                    failed_ids.contains(id),
                    "missing failure event for child {id:?}"
                );
            }

            client
                .try_send(AppCommand::CancelTransfer {
                    transfer_id: root_job_id,
                    plan_id: Some(plan_id),
                })
                .expect("late cancel should send");
            let request_id = TrustRequestId(100);
            let (responder, response) = oneshot::channel();
            controller.trust_registry.register(
                request_id,
                crate::trust::TrustRegistryEntry {
                    tab_id: TabId(99),
                    session_epoch: 1,
                    responder,
                },
            );
            client
                .try_send(AppCommand::RejectHostKey { request_id })
                .expect("barrier command should send");
            tokio::time::timeout(Duration::from_secs(2), response)
                .await
                .expect("late cancel should be processed")
                .expect("barrier response should arrive");
            assert!(
                events.try_recv().is_none(),
                "late cancellation must not replace the handoff failure"
            );
        });

        controller.shutdown();
        std::fs::remove_file(&fixture_path).expect("remove planning fixture");
    }

    #[test]
    fn fail_planned_jobs_emits_non_retryable_failure_per_job() {
        let helper = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("helper runtime");

        helper.block_on(async {
            let (event_tx, event_rx) = flume::bounded::<AppEvent>(16);
            let jobs = vec![
                TransferJob {
                    id: TransferId(10),
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new("/a")),
                    destination: TransferEndpoint::Remote(RemotePath::new("/b")),
                    state: TransferState::Queued,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::default(),
                    warnings: Vec::new(),
                    created_at: macsftp_core::Timestamp(std::time::UNIX_EPOCH),
                },
                TransferJob {
                    id: TransferId(11),
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new("/c")),
                    destination: TransferEndpoint::Remote(RemotePath::new("/d")),
                    state: TransferState::Queued,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::default(),
                    warnings: Vec::new(),
                    created_at: macsftp_core::Timestamp(std::time::UNIX_EPOCH),
                },
            ];
            fail_planned_jobs(&event_tx, jobs, transfer_handoff_error("test")).await;

            let mut seen = Vec::new();
            while let Ok(event) = event_rx.try_recv() {
                match event {
                    AppEvent::TransferFailed(failure) => {
                        assert!(
                            !failure.error.retryable,
                            "handoff failure must be non-retryable"
                        );
                        seen.push(failure.transfer_id);
                    }
                    other => panic!("unexpected event: {other:?}"),
                }
            }
            assert_eq!(seen, vec![TransferId(10), TransferId(11)]);
        });

        helper.shutdown_timeout(Duration::from_secs(1));
    }

    #[test]
    fn fail_planned_jobs_stops_when_receiver_disconnected() {
        let helper = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("helper runtime");

        helper.block_on(async {
            let (event_tx, event_rx) = flume::bounded::<AppEvent>(16);
            drop(event_rx); // simulate a disconnected event channel
            let jobs = vec![TransferJob {
                id: TransferId(20),
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new("/x")),
                destination: TransferEndpoint::Remote(RemotePath::new("/y")),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: macsftp_core::Timestamp(std::time::UNIX_EPOCH),
            }];
            // Must return without panicking even though the first send fails.
            fail_planned_jobs(&event_tx, jobs, transfer_handoff_error("test")).await;
        });

        helper.shutdown_timeout(Duration::from_secs(1));
    }

    #[test]
    fn pooled_mismatch_failure_uses_first_logical_scope() {
        let details = crate::physical_connection::HostKeyMismatchDetails {
            host: "example.com".to_string(),
            port: 22,
            expected_fingerprint_sha256: Some("SHA256:expected".to_string()),
            actual_fingerprint_sha256: "SHA256:actual".to_string(),
        };
        let scope = RemoteEventScope::new(TabId(1), SessionId(10), 1);
        let event = connection_failure_event(
            &scope,
            &crate::physical_connection::ConnectFailure::HostKeyMismatch(details),
        );

        match event {
            AppEvent::HostKeyMismatch(mismatch) => {
                assert_eq!(
                    mismatch.scope, scope,
                    "mismatch must carry the logical scope"
                );
                assert_eq!(mismatch.actual_fingerprint_sha256, "SHA256:actual");
                assert_eq!(
                    mismatch.expected_fingerprint_sha256,
                    Some("SHA256:expected".to_string())
                );
            }
            other => panic!("expected exactly one scoped HostKeyMismatch, got {other:?}"),
        }
    }

    #[test]
    fn pooled_mismatch_failure_uses_second_logical_scope() {
        let details = crate::physical_connection::HostKeyMismatchDetails {
            host: "example.com".to_string(),
            port: 22,
            expected_fingerprint_sha256: Some("SHA256:expected".to_string()),
            actual_fingerprint_sha256: "SHA256:actual".to_string(),
        };
        let scope = RemoteEventScope::new(TabId(2), SessionId(20), 3);
        let event = connection_failure_event(
            &scope,
            &crate::physical_connection::ConnectFailure::HostKeyMismatch(details),
        );

        match event {
            AppEvent::HostKeyMismatch(mismatch) => {
                assert_eq!(
                    mismatch.scope, scope,
                    "mismatch must carry the logical scope"
                );
                assert_eq!(mismatch.actual_fingerprint_sha256, "SHA256:actual");
                assert_eq!(
                    mismatch.expected_fingerprint_sha256,
                    Some("SHA256:expected".to_string())
                );
            }
            other => panic!("expected exactly one scoped HostKeyMismatch, got {other:?}"),
        }
    }

    #[test]
    fn pooled_auth_failure_uses_each_waiters_logical_scope() {
        let auth_failure = macsftp_core::AuthFailure {
            reason: UserFacingError::new(
                ErrorCode::AuthFailed,
                "Sign-In Failed",
                "The server rejected your sign-in details.",
            ),
        };
        let failure = crate::physical_connection::ConnectFailure::AuthFailed(auth_failure.clone());
        let first_scope = RemoteEventScope::new(TabId(1), SessionId(10), 1);
        let second_scope = RemoteEventScope::new(TabId(2), SessionId(20), 3);

        for expected_scope in [&first_scope, &second_scope] {
            match connection_failure_event(expected_scope, &failure) {
                AppEvent::AuthFailed(scoped) => {
                    assert_eq!(
                        &scoped.scope, expected_scope,
                        "auth failure must carry each waiting tab's logical scope"
                    );
                    assert_eq!(scoped.payload, auth_failure);
                }
                other => panic!("expected scoped AuthFailed, got {other:?}"),
            }
        }
    }

    #[test]
    fn every_connect_failure_variant_maps_to_caller_scoped_terminal_event() {
        let scope = RemoteEventScope::new(TabId(9), SessionId(90), 4);

        let rejected = connection_failure_event(
            &scope,
            &crate::physical_connection::ConnectFailure::TrustRejected,
        );
        match rejected {
            AppEvent::TabDisconnected(scoped) => {
                assert_eq!(scoped.scope, scope);
                assert_eq!(
                    scoped.payload.reason,
                    macsftp_core::DisconnectReason::UserRequested
                );
            }
            other => panic!("expected TabDisconnected for TrustRejected, got {other:?}"),
        }

        let timed_out = connection_failure_event(
            &scope,
            &crate::physical_connection::ConnectFailure::TrustTimeout,
        );
        match timed_out {
            AppEvent::TabDisconnected(scoped) => {
                assert_eq!(scoped.scope, scope);
                assert!(matches!(
                    scoped.payload.reason,
                    macsftp_core::DisconnectReason::Error(_)
                ));
            }
            other => panic!("expected TabDisconnected for TrustTimeout, got {other:?}"),
        }

        let conn_error = UserFacingError::new(
            ErrorCode::NetworkTimeout,
            "Connection Timed Out",
            "Timed out.",
        );
        let connection_failed = connection_failure_event(
            &scope,
            &crate::physical_connection::ConnectFailure::Connection(conn_error.clone()),
        );
        match connection_failed {
            AppEvent::TabDisconnected(scoped) => {
                assert_eq!(scoped.scope, scope);
                assert_eq!(
                    scoped.payload.reason,
                    macsftp_core::DisconnectReason::Error(conn_error)
                );
            }
            other => panic!("expected TabDisconnected for Connection, got {other:?}"),
        }
    }

    // ── Mock actor full-loop integration tests ────────────────────

    /// Helper: receive an event within a timeout, panicking if it
    /// doesn't arrive.
    async fn recv_timeout(rx: &mut EventReceiver, label: &str) -> AppEvent {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Some(event)) => event,
            Ok(None) => panic!("{label}: event channel closed"),
            Err(_) => panic!("{label}: timed out waiting for event"),
        }
    }

    /// Helper: assert no `TabConnected` arrives within a short window.
    ///
    /// Stale `TabDisconnected` events from an already-cancelled actor
    /// may still be in flight; the app-side stale event guard drops
    /// them, so they are not a failure here. What must never happen is
    /// the old session connecting.
    async fn assert_no_tab_connected(rx: &mut EventReceiver, label: &str) {
        let deadline = Instant::now() + Duration::from_millis(150);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(AppEvent::TabConnected(scoped))) => {
                    panic!("{label}: unexpected TabConnected: {scoped:?}")
                }
                Ok(Some(AppEvent::TabDisconnected(_))) => {} // stale actor exit — ignored
                Ok(Some(event)) => panic!("{label}: unexpected event: {event:?}"),
                Ok(None) => return, // channel closed — fine
                Err(_) => return,   // timed out — no event, as expected
            }
        }
    }

    #[test]
    fn full_round_trip_connect_accept_host_key_tab_connected() {
        let mut controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());
        let client = controller.client();
        let mut event_rx = controller
            .take_event_receiver()
            .expect("event receiver should be available once");

        controller.runtime().block_on(async {
            // 1. Send ConnectTab.
            client
                .try_send(AppCommand::ConnectTab(ConnectCommand {
                    tab_id: TabId(1),
                    session_id: SessionId(1),
                    session_epoch: 1,
                    profile_id: ProfileId(1),
                    pool_identity: ConnectionPoolIdentity::Ephemeral(SessionId(1)),
                    settings: test_settings(),
                }))
                .expect("connect command should send");

            // 2. Expect TabConnecting.
            let event = recv_timeout(&mut event_rx, "TabConnecting").await;
            assert!(
                matches!(event, AppEvent::TabConnecting { tab_id: TabId(1) }),
                "expected TabConnecting, got {event:?}"
            );

            // 3. Expect HostKeyUnknown.
            let event = recv_timeout(&mut event_rx, "HostKeyUnknown").await;
            let prompt = match event {
                AppEvent::HostKeyUnknown(prompt) => prompt,
                other => panic!("expected HostKeyUnknown, got {other:?}"),
            };
            assert_eq!(prompt.tab_id, TabId(1));
            let old_request_id = prompt.request_id;

            // 4. Send AcceptHostKey.
            client
                .try_send(AppCommand::AcceptHostKey(HostKeyDecisionCommand {
                    request_id: old_request_id,
                }))
                .expect("accept command should send");

            // 5. Expect TabConnected.
            let event = recv_timeout(&mut event_rx, "TabConnected").await;
            match event {
                AppEvent::TabConnected(scoped) => {
                    assert_eq!(scoped.scope.tab_id, TabId(1));
                    assert_eq!(scoped.scope.session_epoch, 1);
                }
                other => panic!("expected TabConnected, got {other:?}"),
            }
        });

        controller.shutdown();
    }

    #[test]
    fn full_round_trip_connect_reject_host_key_tab_disconnected() {
        let mut controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());
        let client = controller.client();
        let mut event_rx = controller
            .take_event_receiver()
            .expect("event receiver should be available once");

        controller.runtime().block_on(async {
            client
                .try_send(AppCommand::ConnectTab(ConnectCommand {
                    tab_id: TabId(1),
                    session_id: SessionId(1),
                    session_epoch: 1,
                    profile_id: ProfileId(1),
                    pool_identity: ConnectionPoolIdentity::Ephemeral(SessionId(1)),
                    settings: test_settings(),
                }))
                .expect("connect command should send");

            // Skip TabConnecting.
            let _ = recv_timeout(&mut event_rx, "TabConnecting").await;

            // Get HostKeyUnknown.
            let event = recv_timeout(&mut event_rx, "HostKeyUnknown").await;
            let prompt = match event {
                AppEvent::HostKeyUnknown(prompt) => prompt,
                other => panic!("expected HostKeyUnknown, got {other:?}"),
            };

            // Reject.
            client
                .try_send(AppCommand::RejectHostKey {
                    request_id: prompt.request_id,
                })
                .expect("reject command should send");

            // Expect TabDisconnected.
            let event = recv_timeout(&mut event_rx, "TabDisconnected").await;
            assert!(
                matches!(event, AppEvent::TabDisconnected(_)),
                "expected TabDisconnected after reject, got {event:?}"
            );
        });

        controller.shutdown();
    }

    #[test]
    fn reconnect_rejects_old_host_key_request() {
        let mut controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());
        let client = controller.client();
        let mut event_rx = controller
            .take_event_receiver()
            .expect("event receiver should be available once");

        controller.runtime().block_on(async {
            // First connection.
            client
                .try_send(AppCommand::ConnectTab(ConnectCommand {
                    tab_id: TabId(1),
                    session_id: SessionId(1),
                    session_epoch: 1,
                    profile_id: ProfileId(1),
                    pool_identity: ConnectionPoolIdentity::Ephemeral(SessionId(1)),
                    settings: test_settings(),
                }))
                .expect("first connect");

            let _ = recv_timeout(&mut event_rx, "first TabConnecting").await;
            let event = recv_timeout(&mut event_rx, "first HostKeyUnknown").await;
            let first_prompt = match event {
                AppEvent::HostKeyUnknown(prompt) => prompt,
                other => panic!("expected first HostKeyUnknown, got {other:?}"),
            };
            assert_eq!(first_prompt.session_epoch, 1);

            // Reconnect — dispatch loop cancels old actor, rejects stale,
            // spawns new actor with epoch 2.
            client
                .try_send(AppCommand::ConnectTab(ConnectCommand {
                    tab_id: TabId(1),
                    session_id: SessionId(2),
                    session_epoch: 2,
                    profile_id: ProfileId(1),
                    pool_identity: ConnectionPoolIdentity::Ephemeral(SessionId(2)),
                    settings: test_settings(),
                }))
                .expect("reconnect");

            // The old actor might emit TabDisconnected (RequestExpired) or
            // exit silently (cancellation). Skip any such events.
            // We expect the new session's TabConnecting and HostKeyUnknown.
            let mut got_new_prompt = false;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !got_new_prompt {
                let event = recv_timeout(&mut event_rx, "reconnect events").await;
                match event {
                    AppEvent::TabConnecting { tab_id: TabId(1) } => {}
                    AppEvent::HostKeyUnknown(prompt) => {
                        assert_eq!(prompt.session_epoch, 2, "new prompt should be epoch 2");
                        got_new_prompt = true;
                    }
                    AppEvent::TabDisconnected(_) => {
                        // Old actor exiting — expected, ignore.
                    }
                    other => panic!("unexpected event during reconnect: {other:?}"),
                }
            }
            assert!(got_new_prompt, "should receive new HostKeyUnknown");

            // Try to accept the OLD request — it should have been rejected
            // by reject_stale, so resolve returns false. No TabConnected
            // should be emitted for the old session.
            client
                .try_send(AppCommand::AcceptHostKey(HostKeyDecisionCommand {
                    request_id: first_prompt.request_id,
                }))
                .expect("old accept command should send");

            assert_no_tab_connected(&mut event_rx, "old accept must not connect the old session")
                .await;
        });

        controller.shutdown();
    }

    #[test]
    fn close_tab_cancels_actor_and_rejects_pending_trust() {
        let mut controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());
        let client = controller.client();
        let mut event_rx = controller
            .take_event_receiver()
            .expect("event receiver should be available once");

        controller.runtime().block_on(async {
            // Connect — actor starts and awaits host key decision.
            client
                .try_send(AppCommand::ConnectTab(ConnectCommand {
                    tab_id: TabId(1),
                    session_id: SessionId(1),
                    session_epoch: 1,
                    profile_id: ProfileId(1),
                    pool_identity: ConnectionPoolIdentity::Ephemeral(SessionId(1)),
                    settings: test_settings(),
                }))
                .expect("connect");

            let _ = recv_timeout(&mut event_rx, "TabConnecting").await;
            let event = recv_timeout(&mut event_rx, "HostKeyUnknown").await;
            let prompt = match event {
                AppEvent::HostKeyUnknown(prompt) => prompt,
                other => panic!("expected HostKeyUnknown, got {other:?}"),
            };

            // Close the tab — actor should be cancelled, trust rejected.
            client
                .try_send(AppCommand::CloseTab { tab_id: TabId(1) })
                .expect("close tab");

            // The actor might emit TabDisconnected (RequestExpired) or
            // exit silently (cancellation). Either way, no TabConnected.
            // Wait a moment for any cleanup events.
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                if let Ok(Some(event)) =
                    tokio::time::timeout(Duration::from_millis(200), event_rx.recv()).await
                {
                    match event {
                        AppEvent::TabDisconnected(_) => { /* expected */ }
                        other => panic!("unexpected event after close: {other:?}"),
                    }
                } else {
                    break;
                }
            }

            // Try to accept the old trust request — should be a no-op.
            client
                .try_send(AppCommand::AcceptHostKey(HostKeyDecisionCommand {
                    request_id: prompt.request_id,
                }))
                .expect("accept command should send");

            assert_no_tab_connected(&mut event_rx, "expired trust accept must not connect").await;
        });

        controller.shutdown();
    }

    #[test]
    fn shutdown_rejects_all_pending_trust_requests() {
        let mut controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());
        let client = controller.client();
        let mut event_rx = controller
            .take_event_receiver()
            .expect("event receiver should be available once");

        controller.runtime().block_on(async {
            // Start a connection but don't resolve the host key prompt.
            client
                .try_send(AppCommand::ConnectTab(ConnectCommand {
                    tab_id: TabId(1),
                    session_id: SessionId(1),
                    session_epoch: 1,
                    profile_id: ProfileId(1),
                    pool_identity: ConnectionPoolIdentity::Ephemeral(SessionId(1)),
                    settings: test_settings(),
                }))
                .expect("connect");

            let _ = recv_timeout(&mut event_rx, "TabConnecting").await;
            let _ = recv_timeout(&mut event_rx, "HostKeyUnknown").await;

            // Verify the trust registry has a pending request.
            assert_eq!(
                controller.trust_registry.pending_count(),
                1,
                "one trust request should be pending"
            );
        });

        // Shutdown outside async context.
        controller.shutdown();

        // After shutdown, the trust registry should be empty (reject_all
        // was called). We can't check this because the controller is
        // consumed, but the fact that shutdown completed without hanging
        // proves the actor was unblocked.
    }

    #[test]
    fn multiple_tabs_connect_independently() {
        let mut controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());
        let client = controller.client();
        let mut event_rx = controller
            .take_event_receiver()
            .expect("event receiver should be available once");

        controller.runtime().block_on(async {
            // Connect tab 1.
            client
                .try_send(AppCommand::ConnectTab(ConnectCommand {
                    tab_id: TabId(1),
                    session_id: SessionId(1),
                    session_epoch: 1,
                    profile_id: ProfileId(1),
                    pool_identity: ConnectionPoolIdentity::Ephemeral(SessionId(1)),
                    settings: test_settings(),
                }))
                .expect("connect tab 1");

            // Connect tab 2.
            client
                .try_send(AppCommand::ConnectTab(ConnectCommand {
                    tab_id: TabId(2),
                    session_id: SessionId(2),
                    session_epoch: 1,
                    profile_id: ProfileId(2),
                    pool_identity: ConnectionPoolIdentity::Ephemeral(SessionId(2)),
                    settings: test_settings(),
                }))
                .expect("connect tab 2");

            // Collect events — we should get two TabConnecting and two
            // HostKeyUnknown events, one for each tab.
            let mut connecting_tabs = Vec::new();
            let mut host_key_tabs = Vec::new();

            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline
                && (connecting_tabs.len() < 2 || host_key_tabs.len() < 2)
            {
                let event = recv_timeout(&mut event_rx, "multi-tab events").await;
                match event {
                    AppEvent::TabConnecting { tab_id } => connecting_tabs.push(tab_id),
                    AppEvent::HostKeyUnknown(prompt) => host_key_tabs.push(prompt.tab_id),
                    other => panic!("unexpected event: {other:?}"),
                }
            }

            assert_eq!(connecting_tabs.len(), 2, "should get 2 TabConnecting");
            assert_eq!(host_key_tabs.len(), 2, "should get 2 HostKeyUnknown");
            assert!(connecting_tabs.contains(&TabId(1)));
            assert!(connecting_tabs.contains(&TabId(2)));
            assert!(host_key_tabs.contains(&TabId(1)));
            assert!(host_key_tabs.contains(&TabId(2)));
        });

        controller.shutdown();
    }

    /// Build a `RemoteSessionHandle` with the given epoch and actor request
    /// sender. `join` is a no-op spawned task (required by the handle type);
    /// `session_id` is a dummy because the dispatch-failure path never echoes
    /// it.
    fn make_handle(
        epoch: u64,
        request_tx: Option<flume::Sender<RemoteSessionRequest>>,
    ) -> RemoteSessionHandle {
        RemoteSessionHandle {
            session_id: SessionId(1),
            session_epoch: epoch,
            request_tx,
            active_search: None,
            cancel: tokio_util::sync::CancellationToken::new(),
            join: tokio::spawn(async {}),
        }
    }

    /// Asserts a `RemoteEditSnapshotDispatchFailed` matches the command exactly,
    /// is retryable, and is not remote-session-scoped.
    fn assert_dispatch_failure(event: AppEvent, command: &CheckRemoteEditSnapshotCommand) {
        match event {
            AppEvent::RemoteEditSnapshotDispatchFailed(ref payload) => {
                assert_eq!(payload.tab_id, command.tab_id);
                assert_eq!(payload.session_epoch, command.session_epoch);
                assert_eq!(payload.edit_session_id, command.edit_session_id);
                assert_eq!(payload.check_id, command.check_id);
                assert_eq!(payload.path, command.path);
                assert!(
                    payload.error.retryable,
                    "remote edit dispatch failure must be retryable"
                );
            }
            other => panic!("expected RemoteEditSnapshotDispatchFailed, got {other:?}"),
        }
        assert!(
            matches!(
                event.route(),
                macsftp_core::RoutedEvent::Process(macsftp_core::ProcessEvent::EditCheck(
                    macsftp_core::EditCheckEvent::DispatchFailed(_)
                ))
            ),
            "dispatch failure is epoch-correlated and process-owned"
        );
    }

    fn assert_entry_resolve_failure(
        event: AppEvent,
        tab_id: TabId,
        session_epoch: u64,
        path: &RemotePath,
    ) {
        match event {
            AppEvent::RemoteEntryResolveFailed(failure) => {
                assert_eq!(failure.tab_id, tab_id);
                assert_eq!(failure.session_epoch, session_epoch);
                assert_eq!(&failure.path, path);
            }
            other => panic!("expected RemoteEntryResolveFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn resolve_entry_without_a_live_session_reports_a_failure() {
        let (event_tx, event_rx) = flume::bounded(8);
        let sessions: HashMap<TabId, RemoteSessionHandle> = HashMap::new();
        let path = RemotePath::new("/srv/latest");

        route_resolve_remote_entry(TabId(1), 3, path.clone(), &sessions, &event_tx).await;

        let event = event_rx
            .recv_async()
            .await
            .expect("the UI must be told the resolution never started");
        assert_entry_resolve_failure(event, TabId(1), 3, &path);
    }

    #[tokio::test]
    async fn resolve_entry_after_reconnect_reports_a_failure_for_the_old_epoch() {
        let (event_tx, event_rx) = flume::bounded(8);
        let (request_tx, request_rx) = flume::bounded(16);
        let mut sessions: HashMap<TabId, RemoteSessionHandle> = HashMap::new();
        sessions.insert(TabId(1), make_handle(5, Some(request_tx)));
        let _rx = request_rx;
        let path = RemotePath::new("/srv/latest");

        route_resolve_remote_entry(TabId(1), 4, path.clone(), &sessions, &event_tx).await;

        let event = event_rx
            .recv_async()
            .await
            .expect("a superseded epoch must still clear the pending UI state");
        assert_entry_resolve_failure(event, TabId(1), 4, &path);
    }

    #[tokio::test]
    async fn resolve_entry_without_browsing_actor_reports_a_failure() {
        let (event_tx, event_rx) = flume::bounded(8);
        let mut sessions: HashMap<TabId, RemoteSessionHandle> = HashMap::new();
        sessions.insert(TabId(1), make_handle(5, None));
        let path = RemotePath::new("/srv/latest");

        route_resolve_remote_entry(TabId(1), 5, path.clone(), &sessions, &event_tx).await;

        let event = event_rx
            .recv_async()
            .await
            .expect("a mock session without browsing must not leave the status hanging");
        assert_entry_resolve_failure(event, TabId(1), 5, &path);
    }

    #[tokio::test]
    async fn resolve_entry_reaches_the_actor_mailbox_when_live() {
        let (event_tx, event_rx) = flume::bounded(8);
        let (request_tx, request_rx) = flume::bounded(16);
        let mut sessions: HashMap<TabId, RemoteSessionHandle> = HashMap::new();
        sessions.insert(TabId(1), make_handle(5, Some(request_tx)));
        let path = RemotePath::new("/srv/latest");

        route_resolve_remote_entry(TabId(1), 5, path.clone(), &sessions, &event_tx).await;

        match request_rx
            .try_recv()
            .expect("the actor receives the request")
        {
            RemoteSessionRequest::ResolveEntry { path: received } => assert_eq!(received, path),
            other => panic!("expected ResolveEntry, got {other:?}"),
        }
        assert!(
            event_rx.try_recv().is_err(),
            "a successfully routed request reports nothing yet"
        );
    }

    #[tokio::test]
    async fn remote_edit_check_missing_session_emits_failure() {
        // No session exists for the tab — routing never reached an actor.
        let (event_tx, event_rx) = flume::bounded(8);
        let sessions: HashMap<TabId, RemoteSessionHandle> = HashMap::new();

        let command = CheckRemoteEditSnapshotCommand {
            tab_id: TabId(1),
            session_epoch: 5,
            edit_session_id: EditSessionId(7),
            check_id: EditCheckId(9),
            path: RemotePath::new("/srv/file.txt"),
        };

        route_check_remote_edit_snapshot(command.clone(), &sessions, &event_tx).await;

        let event = event_rx
            .recv_async()
            .await
            .expect("a dispatch failure event should be emitted for a missing session");
        assert_dispatch_failure(event, &command);
    }

    #[tokio::test]
    async fn remote_edit_check_stale_epoch_emits_failure() {
        // The session exists but with a newer epoch than the command — the
        // command is stale after a reconnect and must not reach the actor.
        let (event_tx, event_rx) = flume::bounded(8);
        let (request_tx, request_rx) = flume::bounded(16);
        let mut sessions: HashMap<TabId, RemoteSessionHandle> = HashMap::new();
        sessions.insert(TabId(1), make_handle(5, Some(request_tx)));
        // Keep the receiver alive so the session still looks connected.
        let _rx = request_rx;

        let command = CheckRemoteEditSnapshotCommand {
            tab_id: TabId(1),
            session_epoch: 4,
            edit_session_id: EditSessionId(7),
            check_id: EditCheckId(9),
            path: RemotePath::new("/srv/file.txt"),
        };

        route_check_remote_edit_snapshot(command.clone(), &sessions, &event_tx).await;

        let event = event_rx
            .recv_async()
            .await
            .expect("a dispatch failure event should be emitted for a stale epoch");
        assert_dispatch_failure(event, &command);
    }

    #[tokio::test]
    async fn remote_edit_check_full_actor_queue_emits_failure() {
        // The actor mailbox is full (bounded capacity 1, one item buffered and
        // never consumed), so the non-blocking try_send must report Full.
        let (event_tx, event_rx) = flume::bounded(8);
        let (request_tx, request_rx) = flume::bounded(1);
        request_tx
            .try_send(RemoteSessionRequest::CheckRemoteEditSnapshot {
                edit_session_id: EditSessionId(7),
                check_id: EditCheckId(9),
                path: RemotePath::new("/srv/file.txt"),
            })
            .expect("fill the single-slot actor queue");
        // Receiver stays alive so the channel is full but still connected.
        let _rx = request_rx;

        let mut sessions: HashMap<TabId, RemoteSessionHandle> = HashMap::new();
        sessions.insert(TabId(1), make_handle(5, Some(request_tx)));

        let command = CheckRemoteEditSnapshotCommand {
            tab_id: TabId(1),
            session_epoch: 5,
            edit_session_id: EditSessionId(7),
            check_id: EditCheckId(9),
            path: RemotePath::new("/srv/file.txt"),
        };

        route_check_remote_edit_snapshot(command.clone(), &sessions, &event_tx).await;

        let event = event_rx
            .recv_async()
            .await
            .expect("a dispatch failure event should be emitted for a full actor queue");
        assert_dispatch_failure(event, &command);
    }

    #[tokio::test]
    async fn remote_edit_check_disconnected_actor_queue_emits_failure() {
        // The actor mailbox sender is disconnected (receiver dropped), so the
        // non-blocking try_send must report Disconnected.
        let (event_tx, event_rx) = flume::bounded(8);
        let (request_tx, request_rx) = flume::bounded(1);
        drop(request_rx);

        let mut sessions: HashMap<TabId, RemoteSessionHandle> = HashMap::new();
        sessions.insert(TabId(1), make_handle(5, Some(request_tx)));

        let command = CheckRemoteEditSnapshotCommand {
            tab_id: TabId(1),
            session_epoch: 5,
            edit_session_id: EditSessionId(7),
            check_id: EditCheckId(9),
            path: RemotePath::new("/srv/file.txt"),
        };

        route_check_remote_edit_snapshot(command.clone(), &sessions, &event_tx).await;

        let event = event_rx
            .recv_async()
            .await
            .expect("a dispatch failure event should be emitted for a disconnected actor queue");
        assert_dispatch_failure(event, &command);
    }

    #[test]
    fn runtime_routes_keyboard_interactive_response_once() {
        let controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());
        let request_id = macsftp_core::KeyboardInteractiveRequestId(42);
        let (responder, receiver) = tokio::sync::oneshot::channel();
        controller.keyboard_interactive_registry.register(
            request_id,
            crate::KeyboardInteractiveRegistryEntry {
                tab_id: TabId(1),
                session_epoch: 1,
                responder,
            },
        );
        controller
            .client()
            .try_send(AppCommand::RespondKeyboardInteractive(
                macsftp_core::KeyboardInteractiveResponse {
                    request_id,
                    responses: vec!["secret-answer".into()],
                },
            ))
            .expect("response command enters bounded runtime queue");
        let resolution = receiver
            .blocking_recv()
            .expect("runtime wakes registered response receiver");
        assert_eq!(
            resolution,
            crate::KeyboardInteractiveResolution::Response(
                macsftp_core::KeyboardInteractiveResponse {
                    request_id,
                    responses: vec!["secret-answer".into()],
                }
            )
        );
        assert_eq!(controller.keyboard_interactive_registry.pending_count(), 0);
        controller.shutdown();
    }

    #[tokio::test]
    async fn dispatch_fs_command_ignores_local_scope_with_read_epoch() {
        let (event_tx, event_rx) = flume::bounded(8);
        let sessions: HashMap<TabId, RemoteSessionHandle> = HashMap::new();
        let command = FsCommand {
            scope: FsScope::Local {
                tab_id: TabId(1),
                read_epoch: 3,
            },
            op: macsftp_core::FsOp::CreateDirectory {
                parent: macsftp_core::FsPath::Local(LocalPath::new("/tmp")),
                name: "ignored".into(),
            },
        };

        dispatch_fs_command(command, &sessions, &event_tx).await;

        assert!(
            event_rx.try_recv().is_err(),
            "local FsCommand must be ignored by the SFTP runtime without emitting events"
        );
    }

    #[test]
    fn runtime_distinguishes_explicit_cancel_from_tab_close_for_trust_and_kbd_interactive() {
        let controller = RuntimeController::start_mock(RuntimeBridgeConfig::default());

        // 1. Explicit RejectHostKey -> Decision(Reject), CloseTab -> OwnerCancelled.
        let (tx_explicit, rx_explicit) = tokio::sync::oneshot::channel();
        let (tx_close, rx_close) = tokio::sync::oneshot::channel();
        controller.trust_registry.register(
            TrustRequestId(501),
            crate::TrustRegistryEntry {
                tab_id: TabId(10),
                session_epoch: 1,
                responder: tx_explicit,
            },
        );
        controller.trust_registry.register(
            TrustRequestId(502),
            crate::TrustRegistryEntry {
                tab_id: TabId(11),
                session_epoch: 1,
                responder: tx_close,
            },
        );
        controller
            .client()
            .try_send(AppCommand::RejectHostKey {
                request_id: TrustRequestId(501),
            })
            .expect("send explicit reject");
        controller
            .client()
            .try_send(AppCommand::CloseTab { tab_id: TabId(11) })
            .expect("send close tab");
        assert_eq!(
            rx_explicit.blocking_recv().expect("explicit reject wakes"),
            crate::TrustResolution::Decision(TrustDecision::Reject)
        );
        assert_eq!(
            rx_close.blocking_recv().expect("close tab wakes"),
            crate::TrustResolution::OwnerCancelled
        );

        // 2. Explicit CancelKeyboardInteractive -> Cancelled, CloseTab -> OwnerCancelled.
        let (ki_tx_cancel, ki_rx_cancel) = tokio::sync::oneshot::channel();
        let (ki_tx_close, ki_rx_close) = tokio::sync::oneshot::channel();
        controller.keyboard_interactive_registry.register(
            macsftp_core::KeyboardInteractiveRequestId(601),
            crate::KeyboardInteractiveRegistryEntry {
                tab_id: TabId(12),
                session_epoch: 1,
                responder: ki_tx_cancel,
            },
        );
        controller.keyboard_interactive_registry.register(
            macsftp_core::KeyboardInteractiveRequestId(602),
            crate::KeyboardInteractiveRegistryEntry {
                tab_id: TabId(13),
                session_epoch: 1,
                responder: ki_tx_close,
            },
        );
        controller
            .client()
            .try_send(AppCommand::CancelKeyboardInteractive {
                request_id: macsftp_core::KeyboardInteractiveRequestId(601),
            })
            .expect("send explicit ki cancel");
        controller
            .client()
            .try_send(AppCommand::CloseTab { tab_id: TabId(13) })
            .expect("send close tab for ki");
        assert_eq!(
            ki_rx_cancel.blocking_recv().expect("ki cancel wakes"),
            crate::KeyboardInteractiveResolution::Cancelled
        );
        assert_eq!(
            ki_rx_close.blocking_recv().expect("ki close tab wakes"),
            crate::KeyboardInteractiveResolution::OwnerCancelled
        );

        // 3. Exhausted LeaderCancelled fallback event is a retryable connection error, not UserRequested.
        let scope = RemoteEventScope::new(TabId(14), SessionId(14), 1);
        match connection_failure_event(
            &scope,
            &crate::physical_connection::ConnectFailure::LeaderCancelled,
        ) {
            AppEvent::TabDisconnected(disconnected) => {
                assert_eq!(disconnected.scope, scope);
                match disconnected.payload.reason {
                    macsftp_core::DisconnectReason::Error(error) => {
                        assert!(error.retryable);
                        assert_eq!(error.title, "Connection Interrupted");
                    }
                    other => panic!("expected retryable error, got {other:?}"),
                }
            }
            other => panic!("expected TabDisconnected, got {other:?}"),
        }

        controller.shutdown();
    }

    #[test]
    fn leader_close_hands_off_trust_prompt_to_surviving_follower_tab() {
        let Some(server) = macsftp_test_support::SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let known_hosts_path = server
            .fixture_dir
            .join("runtime-leader-handoff-known-hosts");
        let trust_config = HostTrustConfig::new(known_hosts_path, None);
        let mut controller = RuntimeController::start(RuntimeBridgeConfig::default(), trust_config);
        let client = controller.client();
        let mut events = controller
            .take_event_receiver()
            .expect("event receiver must be available");

        let settings = ConnectionSettings {
            host: "127.0.0.1".to_string(),
            port: server.port,
            username: server.username.clone(),
            auth: AuthCredential::PrivateKey {
                key_path: server.client_key_path.display().to_string(),
                passphrase: None,
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };
        let shared_pool_identity = macsftp_core::ConnectionPoolIdentity::Ephemeral(SessionId(77));

        // Tab A (leader) and Tab B (follower) concurrently connect with the same pool key.
        client
            .try_send(AppCommand::ConnectTab(ConnectCommand {
                tab_id: TabId(1),
                session_id: SessionId(1),
                session_epoch: 1,
                profile_id: ProfileId(77),
                pool_identity: shared_pool_identity.clone(),
                settings: settings.clone(),
            }))
            .expect("connect tab A");
        client
            .try_send(AppCommand::ConnectTab(ConnectCommand {
                tab_id: TabId(2),
                session_id: SessionId(2),
                session_epoch: 1,
                profile_id: ProfileId(77),
                pool_identity: shared_pool_identity,
                settings,
            }))
            .expect("connect tab B");

        controller.runtime().block_on(async {
            // 1. Leader Tab A receives the initial HostKeyUnknown prompt.
            let prompt_a = loop {
                match recv_timeout(&mut events, "leader HostKeyUnknown").await {
                    AppEvent::TabConnecting { .. } => continue,
                    AppEvent::HostKeyUnknown(prompt) => break prompt,
                    other => panic!("expected HostKeyUnknown for Tab A, got {other:?}"),
                }
            };
            assert_eq!(prompt_a.tab_id, TabId(1));
            assert_eq!(prompt_a.session_epoch, 1);

            // 2. Close Tab A: follower Tab B must automatically take over as new leader
            //    and emit a fresh HostKeyUnknown bound to Tab B's own scope.
            client
                .try_send(AppCommand::CloseTab { tab_id: TabId(1) })
                .expect("close leader tab A");

            let prompt_b = loop {
                match recv_timeout(&mut events, "follower handoff HostKeyUnknown").await {
                    AppEvent::TabConnecting { .. } => continue,
                    AppEvent::HostKeyUnknown(prompt) => break prompt,
                    other => panic!("expected handoff HostKeyUnknown for Tab B, got {other:?}"),
                }
            };
            assert_eq!(prompt_b.tab_id, TabId(2));
            assert_eq!(prompt_b.session_id, SessionId(2));
            assert_eq!(prompt_b.session_epoch, 1);
            assert_ne!(
                prompt_b.request_id, prompt_a.request_id,
                "handoff must allocate a fresh TrustRequestId"
            );

            // 3. Stale AcceptHostKey for Tab A's old request_id must be a no-op.
            client
                .try_send(AppCommand::AcceptHostKey(HostKeyDecisionCommand {
                    request_id: prompt_a.request_id,
                }))
                .expect("send stale accept");
            assert_no_tab_connected(&mut events, "stale leader request_id").await;

            // 4. Accepting Tab B's fresh request_id connects Tab B cleanly.
            client
                .try_send(AppCommand::AcceptHostKey(HostKeyDecisionCommand {
                    request_id: prompt_b.request_id,
                }))
                .expect("accept tab B host key");

            let connected = match recv_timeout(&mut events, "Tab B connected").await {
                AppEvent::TabConnected(connected) => connected,
                other => panic!("expected TabConnected for Tab B, got {other:?}"),
            };
            assert_eq!(
                connected.scope,
                RemoteEventScope::new(TabId(2), SessionId(2), 1)
            );
        });

        controller.shutdown();
    }

    #[test]
    fn explicit_trust_reject_disconnects_follower_without_reprompting() {
        let Some(server) = macsftp_test_support::SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let known_hosts_path = server
            .fixture_dir
            .join("runtime-explicit-reject-known-hosts");
        let trust_config = HostTrustConfig::new(known_hosts_path, None);
        let mut controller = RuntimeController::start(RuntimeBridgeConfig::default(), trust_config);
        let client = controller.client();
        let mut events = controller
            .take_event_receiver()
            .expect("event receiver must be available");

        let settings = ConnectionSettings {
            host: "127.0.0.1".to_string(),
            port: server.port,
            username: server.username.clone(),
            auth: AuthCredential::PrivateKey {
                key_path: server.client_key_path.display().to_string(),
                passphrase: None,
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };
        let shared_pool_identity = macsftp_core::ConnectionPoolIdentity::Ephemeral(SessionId(78));

        client
            .try_send(AppCommand::ConnectTab(ConnectCommand {
                tab_id: TabId(1),
                session_id: SessionId(1),
                session_epoch: 1,
                profile_id: ProfileId(78),
                pool_identity: shared_pool_identity.clone(),
                settings: settings.clone(),
            }))
            .expect("connect tab A");
        client
            .try_send(AppCommand::ConnectTab(ConnectCommand {
                tab_id: TabId(2),
                session_id: SessionId(2),
                session_epoch: 1,
                profile_id: ProfileId(78),
                pool_identity: shared_pool_identity,
                settings,
            }))
            .expect("connect tab B");

        controller.runtime().block_on(async {
            let prompt_a = loop {
                match recv_timeout(&mut events, "leader HostKeyUnknown").await {
                    AppEvent::TabConnecting { .. } => continue,
                    AppEvent::HostKeyUnknown(prompt) => break prompt,
                    other => panic!("expected HostKeyUnknown, got {other:?}"),
                }
            };
            assert_eq!(prompt_a.tab_id, TabId(1));

            // User explicitly rejects the host key: follower Tab B must NOT reconnect or re-prompt.
            client
                .try_send(AppCommand::RejectHostKey {
                    request_id: prompt_a.request_id,
                })
                .expect("explicit reject");

            let mut disconnected_tabs = Vec::new();
            while disconnected_tabs.len() < 2 {
                match recv_timeout(&mut events, "TabDisconnected").await {
                    AppEvent::TabConnecting { .. } => continue,
                    AppEvent::TabDisconnected(disconnected) => {
                        assert_eq!(
                            disconnected.payload.reason,
                            macsftp_core::DisconnectReason::UserRequested
                        );
                        disconnected_tabs.push(disconnected.scope.tab_id);
                    }
                    other => panic!("expected TabDisconnected(UserRequested), got {other:?}"),
                }
            }
            disconnected_tabs.sort_by_key(|tab| tab.0);
            assert_eq!(disconnected_tabs, vec![TabId(1), TabId(2)]);

            // Ensure no second HostKeyUnknown prompt is emitted.
            let extra = tokio::time::timeout(Duration::from_millis(150), events.recv()).await;
            assert!(
                extra.is_err(),
                "explicit RejectHostKey must not trigger a second prompt: {extra:?}"
            );
        });

        controller.shutdown();
    }

    #[test]
    fn leader_close_before_prompt_registration_hands_off_immediately_to_follower() {
        let Some(server) = macsftp_test_support::SshTestServer::spawn() else {
            eprintln!("skipping test: sshd not available");
            return;
        };
        let known_hosts_path = server
            .fixture_dir
            .join("runtime-leader-early-close-known-hosts");
        let mut trust_config = HostTrustConfig::new(known_hosts_path, None);
        trust_config.trust_prompt_timeout = Duration::from_secs(30);
        let mut controller = RuntimeController::start(RuntimeBridgeConfig::default(), trust_config);
        let client = controller.client();
        let mut events = controller
            .take_event_receiver()
            .expect("event receiver must be available");

        let settings = ConnectionSettings {
            host: "127.0.0.1".to_string(),
            port: server.port,
            username: server.username.clone(),
            auth: AuthCredential::PrivateKey {
                key_path: server.client_key_path.display().to_string(),
                passphrase: None,
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };
        let shared_pool_identity = macsftp_core::ConnectionPoolIdentity::Ephemeral(SessionId(88));

        // Tab A (leader) connects, Tab B (follower) joins the same pooled attempt,
        // and Tab A closes immediately BEFORE check_server_key registers its prompt.
        client
            .try_send(AppCommand::ConnectTab(ConnectCommand {
                tab_id: TabId(1),
                session_id: SessionId(1),
                session_epoch: 1,
                profile_id: ProfileId(88),
                pool_identity: shared_pool_identity.clone(),
                settings: settings.clone(),
            }))
            .expect("connect tab A");
        client
            .try_send(AppCommand::ConnectTab(ConnectCommand {
                tab_id: TabId(2),
                session_id: SessionId(2),
                session_epoch: 1,
                profile_id: ProfileId(88),
                pool_identity: shared_pool_identity,
                settings,
            }))
            .expect("connect tab B");
        client
            .try_send(AppCommand::CloseTab { tab_id: TabId(1) })
            .expect("close leader tab A before prompt registration");

        controller.runtime().block_on(async {
            // Follower Tab B must receive HostKeyUnknown quickly (well below the 30s
            // trust_prompt_timeout) without stalling on Tab A's dead prompt wait.
            let prompt_b = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match events.recv().await {
                        Some(AppEvent::TabConnecting { .. }) => continue,
                        Some(AppEvent::HostKeyUnknown(prompt)) if prompt.tab_id == TabId(2) => {
                            return prompt;
                        }
                        Some(AppEvent::HostKeyUnknown(prompt)) => {
                            panic!(
                                "dead leader tab {} must not emit HostKeyUnknown after CloseTab",
                                prompt.tab_id.0
                            );
                        }
                        Some(other) => {
                            panic!("expected handoff HostKeyUnknown for Tab B, got {other:?}");
                        }
                        None => panic!("event channel closed unexpectedly"),
                    }
                }
            })
            .await
            .expect(
                "follower Tab B must not stall waiting for closed leader's trust prompt timeout",
            );

            assert_eq!(prompt_b.tab_id, TabId(2));
            assert_eq!(prompt_b.session_id, SessionId(2));
            assert_eq!(prompt_b.session_epoch, 1);

            client
                .try_send(AppCommand::AcceptHostKey(HostKeyDecisionCommand {
                    request_id: prompt_b.request_id,
                }))
                .expect("accept tab B host key");

            let connected = match recv_timeout(&mut events, "Tab B connected").await {
                AppEvent::TabConnected(connected) => connected,
                other => panic!("expected TabConnected for Tab B, got {other:?}"),
            };
            assert_eq!(
                connected.scope,
                RemoteEventScope::new(TabId(2), SessionId(2), 1)
            );
        });

        controller.shutdown();
    }
}
