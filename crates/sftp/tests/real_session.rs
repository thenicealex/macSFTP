//! Integration tests for the real `RemoteSessionActor` against a local
//! OpenSSH server (see `macsftp_test_support::SshTestServer`).
//!
//! Skipped (with a message) when no local sshd is available. CI must
//! provide a real server per current architecture §14.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use macsftp_core::{
    AppCommand, AppEvent, AuthCredential, ConflictDecision, ConflictDecisionCommand,
    ConflictPolicy, ConnectCommand, ConnectionPoolIdentity, ConnectionSettings, DisconnectReason,
    EditCheckId, EditSessionId, ErrorCode, FileKind, ProfileId, RemoteEventScope, RemotePath,
    RuntimeBridgeConfig, SessionId, StartTransferCommand, TabId, TransferDirection,
    TransferEndpoint, TransferId, TrustDecision,
};
use macsftp_sftp::pool::ConnectionManager;
use macsftp_sftp::{
    EventReceiver, HostTrustConfig, KnownHostsStore, RemoteSessionActor, RemoteSessionRequest,
    RuntimeController, TrustRegistry,
};
use macsftp_test_support::SshTestServer;
use tokio_util::sync::CancellationToken;

const TAB: TabId = TabId(1);
const SESSION: SessionId = SessionId(1);
const EPOCH: u64 = 1;
const SECOND_TAB: TabId = TabId(2);
const SECOND_SESSION: SessionId = SessionId(2);

struct ActorFixture {
    events: flume::Receiver<AppEvent>,
    requests: flume::Sender<RemoteSessionRequest>,
    trust_registry: Arc<TrustRegistry>,
    cancel: CancellationToken,
    app_known_hosts_path: PathBuf,
}

/// Spawn the real actor against the fixture server on the current
/// tokio runtime.
fn spawn_actor(
    server: &SshTestServer,
    auth: AuthCredential,
    prefill_host_key: Option<&str>,
) -> ActorFixture {
    spawn_actor_with_route(
        server,
        auth,
        prefill_host_key,
        macsftp_core::ResolvedConnectionRoute::Direct,
    )
}

fn spawn_actor_with_route(
    server: &SshTestServer,
    auth: AuthCredential,
    prefill_host_key: Option<&str>,
    route: macsftp_core::ResolvedConnectionRoute,
) -> ActorFixture {
    let (event_tx, event_rx) = flume::bounded(64);
    let trust_registry = Arc::new(TrustRegistry::new());
    let app_known_hosts_path = server.fixture_dir.join("app_known_hosts");

    if let Some(key_line) = prefill_host_key {
        let line = format!("[127.0.0.1]:{} {key_line}\n", server.port);
        std::fs::write(&app_known_hosts_path, line).expect("prefill app known_hosts");
    }

    let known_hosts = Arc::new(Mutex::new(KnownHostsStore::load(
        &app_known_hosts_path,
        None,
    )));
    let trust_config = Arc::new(HostTrustConfig::new(app_known_hosts_path.clone(), None));

    let settings = ConnectionSettings {
        host: "127.0.0.1".to_string(),
        port: server.port,
        username: server.username.clone(),
        auth,
        route,
    };

    let (requests, request_rx) = flume::bounded(16);
    let cancel = CancellationToken::new();

    // Establish the connection via the Connection Pool (mirrors the runtime
    // path), then build the actor from the already-connected SharedConnection
    // plus a fresh SFTP session. We return the fixture immediately and let the
    // test resolve the host-key trust prompt via `next_event`, which runs
    // concurrently with the connection task — so there is no deadlock.
    let cm = Arc::new(ConnectionManager::new());
    let scope = RemoteEventScope::new(TAB, SESSION, EPOCH);
    let mut connect_rx = cm.get_or_connect(
        &settings,
        &ConnectionPoolIdentity::Ephemeral(SESSION),
        &scope,
        known_hosts,
        trust_config,
        trust_registry.clone(),
        event_tx.clone(),
        cancel.clone(),
    );

    let actor_cancel = cancel.clone();
    tokio::spawn(async move {
        match connect_rx.recv().await {
            Ok(Ok(shared)) => {
                if let Ok(channel) = shared.handle.channel_open_session().await
                    && channel.request_subsystem(true, "sftp").await.is_ok()
                    && let Ok(sftp) =
                        russh_sftp::client::SftpSession::new(channel.into_stream()).await
                {
                    let actor =
                        RemoteSessionActor::new(TAB, SESSION, EPOCH, shared, sftp, event_tx);
                    actor.run(actor_cancel, request_rx).await;
                }
            }
            Ok(Err(failure)) => {
                if let Err(error) = event_tx.send_async(failure.to_app_event(&scope)).await {
                    eprintln!("test fixture failed to forward connect failure: {error}");
                }
            }
            Err(_) => {}
        }
    });

    ActorFixture {
        events: event_rx,
        requests,
        trust_registry,
        cancel,
        app_known_hosts_path,
    }
}

async fn next_event(fixture: &ActorFixture, label: &str) -> AppEvent {
    match tokio::time::timeout(Duration::from_secs(15), fixture.events.recv_async()).await {
        Ok(Ok(event)) => event,
        Ok(Err(_)) => panic!("{label}: event channel closed"),
        Err(_) => panic!("{label}: timed out waiting for event"),
    }
}

async fn next_runtime_event(events: &mut EventReceiver, label: &str) -> AppEvent {
    match tokio::time::timeout(Duration::from_secs(15), events.recv()).await {
        Ok(Some(event)) => event,
        Ok(None) => panic!("{label}: event channel closed"),
        Err(_) => panic!("{label}: timed out waiting for event"),
    }
}

async fn connected_transfer_runtime(server: &SshTestServer) -> (RuntimeController, EventReceiver) {
    let known_hosts_path = server.fixture_dir.join("transfer_test_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill transfer test known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");
    controller
        .client()
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: client_key_auth(server),
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");
    assert!(matches!(
        next_runtime_event(&mut events, "TabConnecting").await,
        AppEvent::TabConnecting { tab_id: TAB }
    ));
    assert!(matches!(
        next_runtime_event(&mut events, "TabConnected").await,
        AppEvent::TabConnected(_)
    ));
    (controller, events)
}

fn start_transfer(
    controller: &RuntimeController,
    direction: TransferDirection,
    source: TransferEndpoint,
    destination: TransferEndpoint,
    conflict_policy: ConflictPolicy,
) {
    controller
        .client()
        .try_send(AppCommand::StartTransfer(StartTransferCommand {
            tab_id: TAB,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            remote_connection_key: None,
            destination_remote: None,
            direction,
            sources: vec![source],
            destination,
            metadata_policy: macsftp_core::MetadataPolicy::default(),
            conflict_policy,
            exclude_patterns: Vec::new(),
        }))
        .expect("transfer command should send");
}

fn local_endpoint(path: &std::path::Path) -> TransferEndpoint {
    TransferEndpoint::Local(macsftp_core::LocalPath::new(path.display().to_string()))
}

fn remote_endpoint(path: &std::path::Path) -> TransferEndpoint {
    TransferEndpoint::Remote(RemotePath::new(path.display().to_string()))
}

fn shutdown_transfer_runtime(controller: RuntimeController) {
    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread should finish");
}

#[cfg(unix)]
async fn wait_for_runtime_transfer_failure(
    events: &mut EventReceiver,
) -> macsftp_core::TransferFailure {
    let mut transfer_id = None;
    loop {
        match next_runtime_event(events, "runtime transfer failure event").await {
            AppEvent::TransferPlanStarted(_) | AppEvent::TransferPlanCompleted { .. } => {}
            AppEvent::TransferPlanProgress(progress) => {
                assert_eq!(progress.child_jobs.len(), 1);
                transfer_id = Some(progress.child_jobs[0].id);
            }
            AppEvent::TransferRunning(snapshot) => assert_eq!(Some(snapshot.job.id), transfer_id),
            AppEvent::TransferProgress(progress) => {
                assert_eq!(Some(progress.transfer_id), transfer_id)
            }
            AppEvent::TransferCompleted { .. } => panic!("transfer should have failed"),
            AppEvent::TransferFailed(failure) => {
                assert_eq!(Some(failure.transfer_id), transfer_id);
                return failure;
            }
            AppEvent::TransferPlanFailed { error, .. } => {
                panic!("transfer planning failed: {error:?}")
            }
            AppEvent::ResidualTempCreated(_) | AppEvent::ResidualTempCleared { .. } => {}
            other => panic!("unexpected runtime transfer failure event: {other:?}"),
        }
    }
}

async fn wait_for_runtime_transfer_completion(events: &mut EventReceiver) -> TransferId {
    let mut transfer_id = None;
    loop {
        match next_runtime_event(events, "runtime transfer event").await {
            AppEvent::TransferPlanStarted(_) | AppEvent::TransferPlanCompleted { .. } => {}
            AppEvent::TransferPlanProgress(progress) => {
                assert_eq!(progress.child_jobs.len(), 1);
                transfer_id = Some(progress.child_jobs[0].id);
            }
            AppEvent::TransferRunning(snapshot) => {
                assert_eq!(Some(snapshot.job.id), transfer_id);
            }
            AppEvent::TransferProgress(progress) => {
                assert_eq!(Some(progress.transfer_id), transfer_id);
            }
            AppEvent::TransferCompleted {
                transfer_id: completed_id,
            } if Some(completed_id) == transfer_id => return completed_id,
            AppEvent::TransferFailed(failure) => {
                panic!("runtime transfer failed: {:?}", failure.error)
            }
            AppEvent::ResidualTempCreated(_) | AppEvent::ResidualTempCleared { .. } => {}
            other => panic!("unexpected runtime transfer event: {other:?}"),
        }
    }
}

fn client_key_auth(server: &SshTestServer) -> AuthCredential {
    AuthCredential::PrivateKey {
        key_path: server.client_key_path.display().to_string(),
        passphrase: None,
    }
}

fn rsa_client_key_auth(server: &SshTestServer) -> AuthCredential {
    AuthCredential::PrivateKey {
        key_path: server.client_rsa_key_path.display().to_string(),
        passphrase: None,
    }
}

async fn expect_connected(fixture: &ActorFixture, label: &str) {
    match next_event(fixture, label).await {
        AppEvent::TabConnected(_) => {}
        AppEvent::AuthFailed(failure) => {
            panic!("authentication failed: {:?}", failure.payload.reason)
        }
        other => panic!("expected TabConnected, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rsa_private_key_authenticates_with_aws_lc_signing() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let fixture = spawn_actor(
        &server,
        rsa_client_key_auth(&server),
        Some(&server.host_public_key),
    );
    expect_connected(&fixture, "RSA client authentication").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn encrypted_rsa_private_key_authenticates_with_aws_lc_signing() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let fixture = spawn_actor(
        &server,
        AuthCredential::PrivateKey {
            key_path: server.encrypted_rsa_key_path.display().to_string(),
            passphrase: Some(SshTestServer::ENCRYPTED_KEY_PASSPHRASE.into()),
        },
        Some(&server.host_public_key),
    );
    expect_connected(&fixture, "encrypted RSA client authentication").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn proxy_command_stream_reaches_sftp_server() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let fixture = spawn_actor_with_route(
        &server,
        client_key_auth(&server),
        Some(&server.host_public_key),
        macsftp_core::ResolvedConnectionRoute::ProxyCommand {
            command: "/usr/bin/nc %h %p".into(),
        },
    );
    expect_connected(&fixture, "ProxyCommand connection").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn jump_host_direct_tcpip_reaches_target_sftp_server() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let jump_settings = ConnectionSettings {
        host: "127.0.0.1".into(),
        port: server.port,
        username: server.username.clone(),
        auth: client_key_auth(&server),
        route: macsftp_core::ResolvedConnectionRoute::Direct,
    };
    let fixture = spawn_actor_with_route(
        &server,
        client_key_auth(&server),
        Some(&server.host_public_key),
        macsftp_core::ResolvedConnectionRoute::JumpHost {
            settings: Box::new(jump_settings),
        },
    );
    expect_connected(&fixture, "jump-host connection").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_agent_rsa_identity_authenticates() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let socket = server.fixture_dir.join("agent.sock");
    let mut agent = std::process::Command::new("/usr/bin/ssh-agent")
        .arg("-D")
        .arg("-a")
        .arg(&socket)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start isolated ssh-agent");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !socket.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(socket.exists(), "isolated ssh-agent socket must appear");
    let added = std::process::Command::new("/usr/bin/ssh-add")
        .arg(&server.client_rsa_key_path)
        .env("SSH_AUTH_SOCK", &socket)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run ssh-add");
    assert!(added.success(), "RSA identity must be added to ssh-agent");

    let fixture = spawn_actor(
        &server,
        AuthCredential::SshAgent {
            socket_path: Some(socket.display().to_string()),
        },
        Some(&server.host_public_key),
    );
    expect_connected(&fixture, "SSH agent RSA authentication").await;
    if let Err(error) = agent.kill() {
        panic!("stop isolated ssh-agent: {error}");
    }
    if let Err(error) = agent.wait() {
        panic!("wait for isolated ssh-agent: {error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_host_key_accept_connects_and_persists_trust() {
    let Some(server) = SshTestServer::spawn() else {
        return; // skip message already printed
    };
    let fixture = spawn_actor(&server, client_key_auth(&server), None);

    // 1. The unknown host key produces a prompt with real key data.
    let event = next_event(&fixture, "HostKeyUnknown").await;
    let prompt = match event {
        AppEvent::HostKeyUnknown(prompt) => prompt,
        other => panic!("expected HostKeyUnknown, got {other:?}"),
    };
    assert_eq!(prompt.tab_id, TAB);
    assert_eq!(prompt.session_epoch, EPOCH);
    assert_eq!(prompt.algorithm, "ssh-ed25519");
    assert!(prompt.fingerprint_sha256.starts_with("SHA256:"));

    // 2. Trusting resumes the handshake through auth and SFTP setup.
    assert!(
        fixture
            .trust_registry
            .resolve(prompt.request_id, TrustDecision::TrustAndSave),
        "trust request must be resolvable"
    );
    let event = next_event(&fixture, "TabConnected").await;
    match event {
        AppEvent::TabConnected(scoped) => {
            assert_eq!(scoped.scope.tab_id, TAB);
            assert_eq!(scoped.scope.session_epoch, EPOCH);
            assert!(
                scoped.payload.remote_root.as_str().starts_with('/'),
                "remote root should be an absolute path, got {:?}",
                scoped.payload.remote_root
            );
        }
        other => panic!("expected TabConnected, got {other:?}"),
    }

    // 3. The decision was persisted to the app-owned known_hosts file.
    let store = KnownHostsStore::load(&fixture.app_known_hosts_path, None);
    assert_eq!(store.entry_count(), 1, "trusted key must be persisted");

    fixture.cancel.cancel();
}

/// A human answering the host-key prompt slowly must not be cut off by the
/// peer-facing handshake bound.
///
/// Repro (before the fix): `connect_stream` ran under a single
/// `handshake_timeout`, so answering the prompt later than that reported
/// `NetworkTimeout` even though `trust_prompt_timeout` allows minutes.
#[tokio::test(flavor = "multi_thread")]
async fn slow_trust_prompt_outlives_handshake_timeout() {
    let Some(server) = SshTestServer::spawn() else {
        return; // skip message already printed
    };

    let (event_tx, event_rx) = flume::bounded(64);
    let app_known_hosts_path = server.fixture_dir.join("slow_prompt_known_hosts");
    let known_hosts = Arc::new(Mutex::new(KnownHostsStore::load(
        &app_known_hosts_path,
        None,
    )));
    let trust_registry = Arc::new(TrustRegistry::new());

    let mut trust_config = HostTrustConfig::new(app_known_hosts_path.clone(), None);
    // Kept short so the test proves the prompt window extends the bound, but
    // not so short that a busy CI host can miss the window before the host
    // key even arrives.
    trust_config.handshake_timeout = Duration::from_secs(2);
    trust_config.trust_prompt_timeout = Duration::from_secs(10);

    let settings = ConnectionSettings {
        host: "127.0.0.1".to_string(),
        port: server.port,
        username: server.username.clone(),
        auth: client_key_auth(&server),
        route: macsftp_core::ResolvedConnectionRoute::Direct,
    };

    let connection_manager = Arc::new(ConnectionManager::new());
    let scope = RemoteEventScope::new(TAB, SESSION, EPOCH);
    let mut connect_rx = connection_manager.get_or_connect(
        &settings,
        &ConnectionPoolIdentity::Ephemeral(SESSION),
        &scope,
        known_hosts,
        Arc::new(trust_config),
        trust_registry.clone(),
        event_tx,
        CancellationToken::new(),
    );

    let responder = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            match tokio::time::timeout_at(deadline, event_rx.recv_async()).await {
                Ok(Ok(AppEvent::HostKeyUnknown(prompt))) => {
                    // Well past `handshake_timeout`, still inside the prompt bound.
                    tokio::time::sleep(Duration::from_secs(4)).await;
                    assert!(
                        trust_registry.resolve(prompt.request_id, TrustDecision::TrustAndSave),
                        "trust request must still be pending"
                    );
                    return;
                }
                Ok(Ok(_)) => continue,
                Ok(Err(_)) | Err(_) => panic!("trust prompt never arrived"),
            }
        }
    });

    let outcome = tokio::time::timeout(Duration::from_secs(20), connect_rx.recv())
        .await
        .expect("connect attempt must finish")
        .expect("connect response receiver must stay open");
    match outcome {
        Ok(shared) => assert!(!shared.connection_lost.is_cancelled()),
        Err(error) => panic!("slow trust prompt must not time out the handshake: {error:?}"),
    }

    responder.await.expect("responder task must finish");
}

#[tokio::test(flavor = "multi_thread")]
async fn known_host_connects_without_prompt() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let fixture = spawn_actor(
        &server,
        client_key_auth(&server),
        Some(&server.host_public_key),
    );

    // No HostKeyUnknown — the first event is TabConnected.
    let event = next_event(&fixture, "TabConnected").await;
    assert!(
        matches!(event, AppEvent::TabConnected(_)),
        "known host must connect without prompt, got {event:?}"
    );

    fixture.cancel.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn server_teardown_emits_classified_disconnect_reason() {
    // End-to-end coverage for the disconnect-cause pipeline: the russh
    // handler classifies the drop, records it on SharedConnection before
    // cancelling the token, and the actor surfaces it as a classified
    // TabDisconnected instead of the legacy bare ConnectionLost.
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let fixture = spawn_actor(
        &server,
        client_key_auth(&server),
        Some(&server.host_public_key),
    );

    let event = next_event(&fixture, "TabConnected").await;
    assert!(
        matches!(event, AppEvent::TabConnected(_)),
        "expected connect first, got {event:?}"
    );

    // Kill the established sshd session processes: abrupt TCP teardown must
    // surface as a classified transport failure (NetworkError family), not
    // an unclassified loss. Killing only the listener would leave the
    // per-connection forked sessions alive.
    let me = std::process::id();
    let lsof = std::process::Command::new("/usr/sbin/lsof")
        .args([
            "-t",
            "-i",
            &format!("TCP:{}", server.port),
            "-s",
            "TCP:ESTABLISHED",
        ])
        .output()
        .expect("lsof must run for disconnect fixture");
    let mut killed = 0;
    for pid in std::str::from_utf8(&lsof.stdout)
        .expect("lsof output utf8")
        .lines()
    {
        let pid: u32 = pid.trim().parse().expect("lsof pid");
        if pid == me {
            continue;
        }
        // /bin/kill: macOS has no /usr/bin/kill binary.
        let status = std::process::Command::new("/bin/kill")
            .arg("-9")
            .arg(pid.to_string())
            .status()
            .expect("kill spawn");
        assert!(status.success(), "kill -9 {pid} failed: {status}");
        killed += 1;
    }
    assert!(killed > 0, "expected at least one sshd session to kill");

    let event = next_event(&fixture, "TabDisconnected").await;
    let AppEvent::TabDisconnected(scoped) = event else {
        panic!("expected TabDisconnected after server teardown, got {event:?}");
    };
    match scoped.payload.reason {
        DisconnectReason::Error(error) => assert!(
            matches!(
                error.code,
                ErrorCode::NetworkError | ErrorCode::NetworkTimeout | ErrorCode::ServerDisconnected
            ),
            "teardown must map to a classified transport code, got {error:?}"
        ),
        other => panic!("expected DisconnectReason::Error, got {other:?}"),
    }

    fixture.cancel.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn read_dir_returns_real_remote_entries() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let directory = server.fixture_dir.join("browse-fixture");
    std::fs::create_dir(&directory).expect("create fixture directory");
    std::fs::write(directory.join("report.txt"), b"hello").expect("write fixture file");
    std::fs::create_dir(directory.join("nested")).expect("create fixture child directory");

    let fixture = spawn_actor(
        &server,
        client_key_auth(&server),
        Some(&server.host_public_key),
    );
    let _ = next_event(&fixture, "TabConnected").await;

    let path = RemotePath::new(directory.display().to_string());
    fixture
        .requests
        .send_async(RemoteSessionRequest::ReadDir { path: path.clone() })
        .await
        .expect("directory request should reach actor");

    let loading = next_event(&fixture, "RemoteDirLoading").await;
    assert!(matches!(
        loading,
        AppEvent::RemoteDirLoading(scoped) if scoped.payload.path == path
    ));

    let loaded = next_event(&fixture, "RemoteDirLoaded").await;
    let snapshot = match loaded {
        AppEvent::RemoteDirLoaded(scoped) => {
            assert_eq!(scoped.scope.tab_id, TAB);
            assert_eq!(scoped.scope.session_id, SESSION);
            assert_eq!(scoped.scope.session_epoch, EPOCH);
            assert_eq!(scoped.payload.path, path);
            scoped.payload
        }
        other => panic!("expected RemoteDirLoaded, got {other:?}"),
    };

    let file = snapshot
        .entries
        .iter()
        .find(|entry| entry.name == "report.txt")
        .expect("listing should include report.txt");
    assert_eq!(file.kind, FileKind::File);
    assert_eq!(file.size, Some(5));
    assert_eq!(
        file.path,
        RemotePath::new(directory.join("report.txt").display().to_string())
    );
    assert!(
        snapshot
            .entries
            .iter()
            .any(|entry| entry.name == "nested" && entry.kind == FileKind::Directory),
        "listing should preserve directory types"
    );

    fixture.cancel.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn read_dir_handles_ten_thousand_entries() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let directory = server.fixture_dir.join("ten-thousand-entries");
    std::fs::create_dir(&directory).expect("create fixture directory");
    for index in 0..10_000 {
        std::fs::File::create(directory.join(format!("entry-{index:05}")))
            .expect("create fixture entry");
    }

    let fixture = spawn_actor(
        &server,
        client_key_auth(&server),
        Some(&server.host_public_key),
    );
    let _ = next_event(&fixture, "TabConnected").await;
    let path = RemotePath::new(directory.display().to_string());
    fixture
        .requests
        .send_async(RemoteSessionRequest::ReadDir { path: path.clone() })
        .await
        .expect("directory request should reach actor");
    let _ = next_event(&fixture, "RemoteDirLoading").await;

    let loaded = next_event(&fixture, "RemoteDirLoaded").await;
    match loaded {
        AppEvent::RemoteDirLoaded(scoped) => {
            assert_eq!(scoped.payload.path, path);
            assert_eq!(scoped.payload.entries.len(), 10_000);
        }
        other => panic!("expected RemoteDirLoaded, got {other:?}"),
    }

    fixture.cancel.cancel();
}

fn assert_transfer_temp_removed(destination: &std::path::Path, transfer_id: TransferId) {
    let file_name = destination
        .file_name()
        .expect("transfer destination has a file name")
        .to_string_lossy();
    let temp = destination
        .parent()
        .expect("transfer destination has a parent")
        .join(format!(".{file_name}.macsftp-part-{}", transfer_id.0));
    assert!(
        !temp.exists(),
        "transfer must clean temporary file {temp:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn single_file_upload_and_download_use_independent_sftp_channels() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let (controller, mut events) = connected_transfer_runtime(&server).await;

    let upload_source = server.fixture_dir.join("upload-source.txt");
    let upload_destination = server.fixture_dir.join("uploaded.txt");
    std::fs::write(&upload_source, b"uploaded through sftp").expect("write upload source");
    start_transfer(
        &controller,
        TransferDirection::Upload,
        local_endpoint(&upload_source),
        remote_endpoint(&upload_destination),
        ConflictPolicy::default(),
    );
    let upload_id = wait_for_runtime_transfer_completion(&mut events).await;
    assert_eq!(
        std::fs::read(&upload_destination).expect("read uploaded file"),
        b"uploaded through sftp"
    );
    assert_transfer_temp_removed(&upload_destination, upload_id);

    let download_source = server.fixture_dir.join("download-source.txt");
    let download_destination = server.fixture_dir.join("downloaded.txt");
    std::fs::write(&download_source, b"downloaded through sftp").expect("write download source");
    start_transfer(
        &controller,
        TransferDirection::Download,
        remote_endpoint(&download_source),
        local_endpoint(&download_destination),
        ConflictPolicy::default(),
    );
    let download_id = wait_for_runtime_transfer_completion(&mut events).await;
    assert_eq!(
        std::fs::read(&download_destination).expect("read downloaded file"),
        b"downloaded through sftp"
    );
    assert_transfer_temp_removed(&download_destination, download_id);

    shutdown_transfer_runtime(controller);
}

#[tokio::test(flavor = "multi_thread")]
async fn overwrite_uses_temporary_files_without_leaving_residue() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let (controller, mut events) = connected_transfer_runtime(&server).await;

    let upload_source = server.fixture_dir.join("overwrite-upload-source.txt");
    let upload_destination = server.fixture_dir.join("overwrite-upload-destination.txt");
    std::fs::write(&upload_source, b"new remote content").expect("write upload source");
    std::fs::write(&upload_destination, b"old remote content").expect("write upload destination");
    start_transfer(
        &controller,
        TransferDirection::Upload,
        local_endpoint(&upload_source),
        remote_endpoint(&upload_destination),
        ConflictPolicy::OverwriteAll,
    );
    let upload_id = wait_for_runtime_transfer_completion(&mut events).await;
    assert_eq!(
        std::fs::read(&upload_destination).expect("read overwritten remote file"),
        b"new remote content"
    );
    assert_transfer_temp_removed(&upload_destination, upload_id);

    let download_source = server.fixture_dir.join("overwrite-download-source.txt");
    let download_destination = server
        .fixture_dir
        .join("overwrite-download-destination.txt");
    std::fs::write(&download_source, b"new local content").expect("write download source");
    std::fs::write(&download_destination, b"old local content")
        .expect("write download destination");
    start_transfer(
        &controller,
        TransferDirection::Download,
        remote_endpoint(&download_source),
        local_endpoint(&download_destination),
        ConflictPolicy::OverwriteAll,
    );
    let download_id = wait_for_runtime_transfer_completion(&mut events).await;
    assert_eq!(
        std::fs::read(&download_destination).expect("read overwritten local file"),
        b"new local content"
    );
    assert_transfer_temp_removed(&download_destination, download_id);

    shutdown_transfer_runtime(controller);
}

#[tokio::test(flavor = "multi_thread")]
async fn pipelined_upload_large_file_transfers_intact() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let (controller, mut events) = connected_transfer_runtime(&server).await;

    // Span multiple negotiated SFTP write chunks and pipeline window slots.
    let payload: Vec<u8> = (0..1_048_576).map(|i| (i % 251) as u8).collect();
    let upload_source = server.fixture_dir.join("pipelined-upload-large-source.bin");
    let upload_destination = server.fixture_dir.join("pipelined-upload-large-dest.bin");
    std::fs::write(&upload_source, &payload).expect("write large upload source");
    start_transfer(
        &controller,
        TransferDirection::Upload,
        local_endpoint(&upload_source),
        remote_endpoint(&upload_destination),
        ConflictPolicy::default(),
    );
    let upload_id = wait_for_runtime_transfer_completion(&mut events).await;
    assert_eq!(
        std::fs::read(&upload_destination).expect("read uploaded large file"),
        payload
    );
    assert_transfer_temp_removed(&upload_destination, upload_id);

    shutdown_transfer_runtime(controller);
}

#[tokio::test(flavor = "multi_thread")]
async fn skip_all_resolves_waiting_conflicts_and_later_jobs_only_in_the_same_plan() {
    assert_skip_all_conflicts_resolved(9).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn skip_all_refills_many_queued_conflicts() {
    assert_skip_all_conflicts_resolved(16).await;
}

async fn assert_skip_all_conflicts_resolved(file_count: usize) {
    use std::collections::HashSet;

    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let (controller, mut events) = connected_transfer_runtime(&server).await;
    let source_root = server.fixture_dir.join("conflict-source");
    let destination_parent = server.fixture_dir.join("conflict-destination");
    let destination_root = destination_parent.join("conflict-source");
    std::fs::create_dir(&source_root).expect("create conflict source directory");
    std::fs::create_dir_all(&destination_root).expect("create conflict destination directory");
    for index in 0..file_count {
        let name = format!("conflict-{index}.txt");
        std::fs::write(source_root.join(&name), b"new data").expect("write source file");
        std::fs::write(destination_root.join(&name), b"old data").expect("write destination file");
    }
    start_transfer(
        &controller,
        TransferDirection::Upload,
        local_endpoint(&source_root),
        remote_endpoint(&destination_parent),
        ConflictPolicy::default(),
    );

    let mut plan_id = None;
    let mut planned = HashSet::new();
    let mut prompted = HashSet::new();
    let mut first_request_id = None;
    let mut root_id = None;
    let mut completed = HashSet::new();
    let mut planning_completed = false;
    // After the directory root succeeds, slow-start ramps max_transfer_channels
    // from 2 to 4 (1 browsing + 3 transfer channels), leaving the rest queued.
    while prompted.len() < 3 || !planning_completed {
        match next_runtime_event(&mut events, "waiting conflict event").await {
            AppEvent::TransferPlanStarted(snapshot) => plan_id = Some(snapshot.plan.id),
            AppEvent::TransferPlanProgress(progress) => {
                assert_eq!(Some(progress.plan_id), plan_id);
                for job in progress.child_jobs {
                    if job.source == local_endpoint(&source_root) {
                        assert!(root_id.replace(job.id).is_none(), "one directory root");
                    }
                    assert!(planned.insert(job.id), "each child must be planned once");
                }
            }
            AppEvent::TransferPlanCompleted {
                plan_id: completed_plan,
            } => {
                assert_eq!(Some(completed_plan), plan_id);
                planning_completed = true;
            }
            AppEvent::TransferConflict(prompt) => {
                assert_eq!(Some(prompt.plan_id), plan_id);
                assert!(planned.contains(&prompt.transfer_id));
                assert_eq!(prompt.source_size, Some(8));
                assert!(
                    prompt.source_modified_at.is_some(),
                    "prompt must show source mtime"
                );
                assert!(
                    prompted.insert(prompt.transfer_id),
                    "conflict must be unique"
                );
                first_request_id.get_or_insert(prompt.request_id);
            }
            AppEvent::TransferCompleted { transfer_id } => {
                assert_eq!(
                    Some(transfer_id),
                    root_id,
                    "only the directory should complete"
                );
                assert!(
                    completed.insert(transfer_id),
                    "directory must complete once"
                );
            }
            AppEvent::TransferRunning(_) | AppEvent::TransferProgress(_) => {}
            AppEvent::TransferFailed(failure) => {
                panic!("conflict plan failed: {:?}", failure.error)
            }
            other => panic!("unexpected event while waiting for conflicts: {other:?}"),
        }
    }
    for index in 0..file_count {
        assert_eq!(
            std::fs::read(destination_root.join(format!("conflict-{index}.txt")))
                .expect("read destination before decision"),
            b"old data",
            "waiting conflicts must not overwrite their destinations"
        );
    }
    let plan_id = plan_id.expect("plan must have started");
    controller
        .client()
        .try_send(AppCommand::ResolveTransferConflict(
            ConflictDecisionCommand {
                plan_id,
                request_id: first_request_id.expect("at least one conflict prompt"),
                decision: ConflictDecision::Skip { apply_to_all: true },
            },
        ))
        .expect("skip all command should send");

    let mut skipped = HashSet::new();
    while skipped.len() < file_count || completed.is_empty() {
        match next_runtime_event(&mut events, "skip all event").await {
            AppEvent::TransferPlanCompleted {
                plan_id: completed_plan,
            } => {
                assert_eq!(completed_plan, plan_id);
            }
            AppEvent::TransferConflict(prompt) => {
                assert_eq!(prompt.plan_id, plan_id);
                assert!(planned.contains(&prompt.transfer_id));
                assert!(
                    prompted.insert(prompt.transfer_id),
                    "conflict must be unique"
                );
            }
            AppEvent::TransferSkipped { transfer_id } => {
                assert!(planned.contains(&transfer_id));
                assert!(skipped.insert(transfer_id), "child must be skipped once");
            }
            AppEvent::TransferCompleted { transfer_id } => {
                assert_eq!(
                    Some(transfer_id),
                    root_id,
                    "only the directory should complete"
                );
                assert!(
                    completed.insert(transfer_id),
                    "directory must complete once"
                );
            }
            AppEvent::TransferRunning(_) | AppEvent::TransferProgress(_) => {}
            AppEvent::TransferFailed(failure) => {
                panic!("conflict plan failed: {:?}", failure.error)
            }
            other => panic!("unexpected event after skip all: {other:?}"),
        }
    }
    assert_eq!(
        planned.len(),
        file_count + 1,
        "plan must include directory and files"
    );
    assert_eq!(completed.len(), 1, "only the directory must complete");
    assert!(
        prompted.is_subset(&skipped),
        "all waiting conflicts must be skipped"
    );
    assert_eq!(prompted.len(), 3, "queued jobs must use the plan policy");
    assert_eq!(
        skipped.union(&completed).copied().collect::<HashSet<_>>(),
        planned,
        "every planned job must have exactly one terminal outcome"
    );
    for index in 0..file_count {
        assert_eq!(
            std::fs::read(destination_root.join(format!("conflict-{index}.txt")))
                .expect("read skipped destination"),
            b"old data"
        );
    }

    let other_source = server.fixture_dir.join("other-plan-source.txt");
    let other_destination = server.fixture_dir.join("other-plan-destination.txt");
    std::fs::write(&other_source, b"new data").expect("write other plan source");
    std::fs::write(&other_destination, b"old data").expect("write other plan destination");
    start_transfer(
        &controller,
        TransferDirection::Upload,
        local_endpoint(&other_source),
        remote_endpoint(&other_destination),
        ConflictPolicy::default(),
    );
    let other_prompt = loop {
        match next_runtime_event(&mut events, "other plan conflict event").await {
            AppEvent::TransferPlanStarted(_)
            | AppEvent::TransferPlanProgress(_)
            | AppEvent::TransferPlanCompleted { .. } => {}
            AppEvent::TransferConflict(prompt) => break prompt,
            AppEvent::TransferFailed(failure) => panic!("other plan failed: {:?}", failure.error),
            other => panic!("other plan must request its own decision, got {other:?}"),
        }
    };
    assert_ne!(
        other_prompt.plan_id, plan_id,
        "skip all must be scoped to one plan"
    );
    controller
        .client()
        .try_send(AppCommand::ResolveTransferConflict(
            ConflictDecisionCommand {
                plan_id: other_prompt.plan_id,
                request_id: other_prompt.request_id,
                decision: ConflictDecision::Skip {
                    apply_to_all: false,
                },
            },
        ))
        .expect("other plan decision should send");
    assert!(matches!(
        next_runtime_event(&mut events, "other plan skipped").await,
        AppEvent::TransferSkipped { transfer_id } if transfer_id == other_prompt.transfer_id
    ));
    assert_eq!(
        std::fs::read(other_destination).expect("read other destination"),
        b"old data"
    );
    shutdown_transfer_runtime(controller);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn upload_preserves_requested_permissions_and_mtime() {
    use std::os::unix::fs::PermissionsExt;

    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let (controller, mut events) = connected_transfer_runtime(&server).await;
    let source = server.fixture_dir.join("metadata-source.txt");
    let destination = server.fixture_dir.join("metadata-destination.txt");
    std::fs::write(&source, b"metadata").expect("write source");
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o640))
        .expect("set source permissions");
    let expected_mtime = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    std::fs::File::open(&source)
        .expect("open source for timestamps")
        .set_times(std::fs::FileTimes::new().set_modified(expected_mtime))
        .expect("set source mtime");
    start_transfer(
        &controller,
        TransferDirection::Upload,
        local_endpoint(&source),
        remote_endpoint(&destination),
        ConflictPolicy::default(),
    );
    wait_for_runtime_transfer_completion(&mut events).await;

    let destination_metadata = std::fs::metadata(&destination).expect("read destination metadata");
    assert_eq!(destination_metadata.permissions().mode() & 0o777, 0o640);
    let destination_mtime = destination_metadata
        .modified()
        .expect("read destination mtime")
        .duration_since(std::time::UNIX_EPOCH)
        .expect("destination mtime after epoch")
        .as_secs();
    assert_eq!(destination_mtime, 1_700_000_000);

    shutdown_transfer_runtime(controller);
}

/// The part file holds the real content for the whole transfer, so a private
/// source must not be readable by other accounts until the final chmod.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn private_source_is_never_exposed_through_its_part_file() {
    use std::os::unix::fs::PermissionsExt;

    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let (controller, mut events) = connected_transfer_runtime(&server).await;
    // Slow enough that the part file is still being written when it is checked.
    controller
        .client()
        .try_send(AppCommand::SetTransferBandwidthLimits(
            macsftp_core::TransferBandwidthLimits {
                upload_bytes_per_sec: Some(256 * 1024),
                download_bytes_per_sec: Some(256 * 1024),
            },
        ))
        .expect("limit transfer bandwidth");
    let payload = vec![0x42_u8; 384 * 1024];

    for direction in [
        TransferDirection::Upload,
        TransferDirection::Download,
        TransferDirection::RemoteTransfer,
    ] {
        let source = server
            .fixture_dir
            .join(format!("private-source-{direction:?}.bin"));
        let destination = server
            .fixture_dir
            .join(format!("private-destination-{direction:?}.bin"));
        std::fs::write(&source, &payload).expect("write private source");
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600))
            .expect("make source private");
        let (source_endpoint, destination_endpoint) = match direction {
            TransferDirection::Upload => (local_endpoint(&source), remote_endpoint(&destination)),
            TransferDirection::Download => (remote_endpoint(&source), local_endpoint(&destination)),
            _ => (remote_endpoint(&source), remote_endpoint(&destination)),
        };
        let destination_remote = (direction == TransferDirection::RemoteTransfer).then_some(
            macsftp_core::RemoteTransferTarget {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                connection_key: None,
            },
        );
        controller
            .client()
            .try_send(AppCommand::StartTransfer(StartTransferCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                remote_connection_key: None,
                destination_remote,
                direction,
                sources: vec![source_endpoint],
                destination: destination_endpoint,
                metadata_policy: macsftp_core::MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                exclude_patterns: Vec::new(),
            }))
            .expect("start private transfer");

        let mut part_mode = None;
        loop {
            match next_runtime_event(&mut events, "private transfer event").await {
                AppEvent::ResidualTempCreated(record) => {
                    let metadata = std::fs::metadata(&record.path)
                        .expect("part file must still exist while the transfer is throttled");
                    part_mode = Some(metadata.permissions().mode() & 0o777);
                }
                AppEvent::TransferCompleted { .. } => break,
                AppEvent::TransferFailed(failure) => {
                    panic!("{direction:?} must succeed: {:?}", failure.error)
                }
                AppEvent::TransferPlanFailed { error, .. } => {
                    panic!("{direction:?} planning must succeed: {error:?}")
                }
                _ => {}
            }
        }
        assert_eq!(
            part_mode,
            Some(0o600),
            "{direction:?} part file must be as private as its source"
        );
        assert_eq!(
            std::fs::metadata(&destination)
                .expect("read destination metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read(&destination).expect("read destination"),
            payload
        );
    }

    shutdown_transfer_runtime(controller);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn single_file_symlinks_are_copied_without_dereferencing() {
    use std::os::unix::fs::symlink;

    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let (controller, mut events) = connected_transfer_runtime(&server).await;

    let local_target = server.fixture_dir.join("symlink-upload-target.txt");
    let local_link = server.fixture_dir.join("symlink-upload-source");
    let remote_link = server.fixture_dir.join("symlink-upload-destination");
    std::fs::write(&local_target, b"upload target").expect("write upload target");
    symlink("symlink-upload-target.txt", &local_link).expect("create upload source symlink");
    start_transfer(
        &controller,
        TransferDirection::Upload,
        local_endpoint(&local_link),
        remote_endpoint(&remote_link),
        ConflictPolicy::default(),
    );
    wait_for_runtime_transfer_completion(&mut events).await;
    assert_eq!(
        std::fs::read_link(&remote_link).expect("read uploaded symlink"),
        std::path::PathBuf::from("symlink-upload-target.txt")
    );

    let remote_target = server.fixture_dir.join("symlink-download-target.txt");
    let remote_source = server.fixture_dir.join("symlink-download-source");
    let local_destination = server.fixture_dir.join("symlink-download-destination");
    std::fs::write(&remote_target, b"download target").expect("write download target");
    symlink("symlink-download-target.txt", &remote_source).expect("create remote source symlink");
    start_transfer(
        &controller,
        TransferDirection::Download,
        remote_endpoint(&remote_source),
        local_endpoint(&local_destination),
        ConflictPolicy::default(),
    );
    wait_for_runtime_transfer_completion(&mut events).await;
    assert_eq!(
        std::fs::read_link(&local_destination).expect("read downloaded symlink"),
        std::path::PathBuf::from("symlink-download-target.txt")
    );

    let remote_unsafe_source = server.fixture_dir.join("symlink-unsafe-source");
    let local_unsafe_destination = server.fixture_dir.join("symlink-unsafe-destination");
    symlink("/etc/passwd", &remote_unsafe_source).expect("create remote unsafe symlink");
    start_transfer(
        &controller,
        TransferDirection::Download,
        remote_endpoint(&remote_unsafe_source),
        local_endpoint(&local_unsafe_destination),
        ConflictPolicy::default(),
    );
    let failure = wait_for_runtime_transfer_failure(&mut events).await;
    assert_eq!(
        failure.error.code,
        macsftp_core::ErrorCode::UnsupportedSymlink
    );
    assert_eq!(failure.error.title, "Unsafe Link Target");
    assert!(
        std::fs::symlink_metadata(&local_unsafe_destination).is_err(),
        "local link must not be created"
    );

    // A `..` after a normal segment (`sub/..`) cannot be lexically cancelled
    // safely: if `sub` is a symlink to `.`, OS resolution escapes the download
    // root.
    let remote_relative_source = server.fixture_dir.join("symlink-relative-source");
    let local_relative_destination = server.fixture_dir.join("symlink-relative-destination");
    symlink(
        "sub/../symlink-download-target.txt",
        &remote_relative_source,
    )
    .expect("create remote relative source symlink");
    start_transfer(
        &controller,
        TransferDirection::Download,
        remote_endpoint(&remote_relative_source),
        local_endpoint(&local_relative_destination),
        ConflictPolicy::default(),
    );
    let failure = wait_for_runtime_transfer_failure(&mut events).await;
    assert_eq!(
        failure.error.code,
        macsftp_core::ErrorCode::UnsupportedSymlink
    );
    assert!(
        std::fs::symlink_metadata(&local_relative_destination).is_err(),
        "local link with post-segment `..` must not be created"
    );

    shutdown_transfer_runtime(controller);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn resolve_entry_follows_the_server_through_a_symlinked_parent_directory() {
    use std::os::unix::fs::symlink;

    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let fixture = spawn_actor(
        &server,
        client_key_auth(&server),
        Some(&server.host_public_key),
    );
    let _ = next_event(&fixture, "TabConnected").await;

    // `/base/app/current -> ../releases/v2` makes the user's logical parent
    // `/base/app`, while the server resolves the link's parent as
    // `/base/releases/v2`.
    let base = &server.fixture_dir;
    let releases = base.join("symlink-parent-releases").join("v2");
    std::fs::create_dir_all(releases.join("../shared")).expect("create real shared dir");
    let real_conf = base
        .join("symlink-parent-releases")
        .join("shared")
        .join("app.conf");
    std::fs::write(&real_conf, b"real config").expect("write real config");
    // A decoy at the path a lexical join would choose. Resolving here would
    // download and later overwrite the wrong file.
    let decoy_dir = base.join("symlink-parent-app").join("shared");
    std::fs::create_dir_all(&decoy_dir).expect("create decoy dir");
    let decoy_conf = decoy_dir.join("app.conf");
    std::fs::write(&decoy_conf, b"decoy config").expect("write decoy config");

    let app_dir = base.join("symlink-parent-app");
    let dir_link = app_dir.join("current");
    symlink("../symlink-parent-releases/v2", &dir_link).expect("create directory link");
    let file_link = dir_link.join("app.conf");
    symlink("../shared/app.conf", &file_link).expect("create file link inside linked dir");

    fixture
        .requests
        .send_async(RemoteSessionRequest::ResolveEntry {
            path: RemotePath::new(file_link.display().to_string()),
        })
        .await
        .expect("resolve request should reach actor");
    let resolved = match next_event(&fixture, "RemoteEntryResolved").await {
        AppEvent::RemoteEntryResolved(scoped) => scoped.payload,
        other => panic!("expected RemoteEntryResolved, got {other:?}"),
    };
    assert_eq!(resolved.error, None);
    assert_eq!(resolved.kind, FileKind::File);
    let canonical_real = real_conf.canonicalize().expect("canonical real target");
    assert_eq!(
        resolved.target,
        Some(RemotePath::new(canonical_real.display().to_string())),
        "the write-through path must be the server-resolved target, not a lexical join"
    );
    assert_ne!(
        resolved.target,
        Some(RemotePath::new(decoy_conf.display().to_string())),
        "resolving under the logical parent would overwrite an unrelated file"
    );

    fixture.cancel.cancel();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn resolve_entry_reports_symlink_targets_without_dereferencing_during_listing() {
    use std::os::unix::fs::symlink;

    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let fixture = spawn_actor(
        &server,
        client_key_auth(&server),
        Some(&server.host_public_key),
    );
    let _ = next_event(&fixture, "TabConnected").await;

    let base = &server.fixture_dir;
    let target_dir = base.join("symlink-resolve-target-dir");
    std::fs::create_dir_all(&target_dir).expect("create target directory");
    std::fs::write(target_dir.join("inner.txt"), b"inner").expect("write inner file");
    std::fs::write(base.join("symlink-resolve-file.txt"), b"payload").expect("write target file");

    let dir_link = base.join("symlink-resolve-dir-link");
    symlink("symlink-resolve-target-dir", &dir_link).expect("create directory link");
    let file_link = base.join("symlink-resolve-file-link");
    symlink("symlink-resolve-file.txt", &file_link).expect("create file link");
    let broken_link = base.join("symlink-resolve-broken-link");
    symlink("symlink-resolve-missing.txt", &broken_link).expect("create broken link");

    // Listing keeps the links typed as links (no dereference, no per-entry stat).
    fixture
        .requests
        .send_async(RemoteSessionRequest::ReadDir {
            path: RemotePath::new(base.display().to_string()),
        })
        .await
        .expect("directory request should reach actor");
    let _ = next_event(&fixture, "RemoteDirLoading").await;
    let listing = match next_event(&fixture, "RemoteDirLoaded").await {
        AppEvent::RemoteDirLoaded(scoped) => scoped.payload,
        other => panic!("expected RemoteDirLoaded, got {other:?}"),
    };
    for name in [
        "symlink-resolve-dir-link",
        "symlink-resolve-file-link",
        "symlink-resolve-broken-link",
    ] {
        let entry = listing
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("{name} must be listed"));
        assert_eq!(entry.kind, FileKind::Symlink);
        assert_eq!(entry.link_target, None, "listing never resolves targets");
    }

    // Opening the directory link navigates by its own logical path.
    fixture
        .requests
        .send_async(RemoteSessionRequest::ResolveEntry {
            path: RemotePath::new(dir_link.display().to_string()),
        })
        .await
        .expect("resolve request should reach actor");
    let resolved = match next_event(&fixture, "RemoteEntryResolved").await {
        AppEvent::RemoteEntryResolved(scoped) => scoped.payload,
        other => panic!("expected RemoteEntryResolved, got {other:?}"),
    };
    assert_eq!(resolved.kind, FileKind::Directory);
    assert_eq!(resolved.error, None);
    assert_eq!(resolved.target, None);

    // Opening the file link reports the write-through target.
    fixture
        .requests
        .send_async(RemoteSessionRequest::ResolveEntry {
            path: RemotePath::new(file_link.display().to_string()),
        })
        .await
        .expect("resolve request should reach actor");
    let resolved = match next_event(&fixture, "RemoteEntryResolved").await {
        AppEvent::RemoteEntryResolved(scoped) => scoped.payload,
        other => panic!("expected RemoteEntryResolved, got {other:?}"),
    };
    assert_eq!(resolved.kind, FileKind::File);
    assert_eq!(resolved.error, None);
    // `realpath` also resolves the macOS `/var -> /private/var` prefix, so
    // compare against the canonical target rather than the fixture spelling.
    let canonical_file_target = base
        .join("symlink-resolve-file.txt")
        .canonicalize()
        .expect("canonical file target");
    assert_eq!(
        resolved.target,
        Some(RemotePath::new(canonical_file_target.display().to_string()))
    );
    assert_eq!(resolved.size, Some(7));

    // A chained link (`chain -> file_link -> file`) must resolve to the last
    // link-free path; replacing an intermediate link would break the chain.
    let chained_link = base.join("symlink-resolve-chained-link");
    symlink("symlink-resolve-file-link", &chained_link).expect("create chained link");
    fixture
        .requests
        .send_async(RemoteSessionRequest::ResolveEntry {
            path: RemotePath::new(chained_link.display().to_string()),
        })
        .await
        .expect("resolve request should reach actor");
    let resolved = match next_event(&fixture, "RemoteEntryResolved").await {
        AppEvent::RemoteEntryResolved(scoped) => scoped.payload,
        other => panic!("expected RemoteEntryResolved, got {other:?}"),
    };
    assert_eq!(resolved.kind, FileKind::File);
    assert_eq!(
        resolved.target,
        Some(RemotePath::new(canonical_file_target.display().to_string())),
        "a link chain resolves past every link, not just the first hop"
    );

    // Write-through: uploading to the resolved target must leave the link
    // intact and update the file it points at (the app never uploads to the
    // link path itself).
    let edit_source = base.join("symlink-resolve-edit-source.txt");
    std::fs::write(&edit_source, b"edited payload").expect("write edit source");
    let write_through_target = resolved
        .target
        .clone()
        .expect("file link resolves to a write-through target");
    // The write-through upload targets an existing file by design; the edit
    // flow decides overwrite before it reaches here.
    let (controller, mut events) = connected_transfer_runtime(&server).await;
    start_transfer(
        &controller,
        TransferDirection::Upload,
        local_endpoint(&edit_source),
        TransferEndpoint::Remote(write_through_target),
        ConflictPolicy::OverwriteAll,
    );
    wait_for_runtime_transfer_completion(&mut events).await;
    shutdown_transfer_runtime(controller);
    assert_eq!(
        std::fs::read(base.join("symlink-resolve-file.txt")).expect("read target after upload"),
        b"edited payload"
    );
    assert_eq!(
        std::fs::read_link(&file_link).expect("link must survive the upload"),
        std::path::PathBuf::from("symlink-resolve-file.txt")
    );

    // A dangling link resolves to an error instead of a misleading kind.
    fixture
        .requests
        .send_async(RemoteSessionRequest::ResolveEntry {
            path: RemotePath::new(broken_link.display().to_string()),
        })
        .await
        .expect("resolve request should reach actor");
    let resolved = match next_event(&fixture, "RemoteEntryResolved").await {
        AppEvent::RemoteEntryResolved(scoped) => scoped.payload,
        other => panic!("expected RemoteEntryResolved, got {other:?}"),
    };
    assert!(
        resolved.error.is_some(),
        "a dangling link must not be reported as openable"
    );
    assert_eq!(resolved.target, None);

    fixture.cancel.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_plans_and_executes_single_file_upload_and_download() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let known_hosts_path = server.fixture_dir.join("transfer_runtime_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: client_key_auth(&server),
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");
    let _ = next_runtime_event(&mut events, "TabConnecting").await;
    let _ = next_runtime_event(&mut events, "TabConnected").await;

    let upload_source = server.fixture_dir.join("runtime-upload-source.txt");
    let upload_destination = server.fixture_dir.join("runtime-uploaded.txt");
    std::fs::write(&upload_source, b"runtime upload").expect("write upload source");
    client
        .try_send(AppCommand::StartTransfer(
            macsftp_core::StartTransferCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                remote_connection_key: None,
                destination_remote: None,
                direction: TransferDirection::Upload,
                sources: vec![TransferEndpoint::Local(macsftp_core::LocalPath::new(
                    upload_source.display().to_string(),
                ))],
                destination: TransferEndpoint::Remote(RemotePath::new(
                    upload_destination.display().to_string(),
                )),
                metadata_policy: macsftp_core::MetadataPolicy::default(),
                conflict_policy: macsftp_core::ConflictPolicy::default(),
                exclude_patterns: Vec::new(),
            },
        ))
        .expect("upload command should send");
    let _ = wait_for_runtime_transfer_completion(&mut events).await;
    assert_eq!(
        std::fs::read(&upload_destination).expect("read uploaded file"),
        b"runtime upload"
    );

    let download_source = server.fixture_dir.join("runtime-download-source.txt");
    let download_destination = server.fixture_dir.join("runtime-downloaded.txt");
    std::fs::write(&download_source, b"runtime download").expect("write download source");
    client
        .try_send(AppCommand::StartTransfer(
            macsftp_core::StartTransferCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                remote_connection_key: None,
                destination_remote: None,
                direction: TransferDirection::Download,
                sources: vec![TransferEndpoint::Remote(RemotePath::new(
                    download_source.display().to_string(),
                ))],
                destination: TransferEndpoint::Local(macsftp_core::LocalPath::new(
                    download_destination.display().to_string(),
                )),
                metadata_policy: macsftp_core::MetadataPolicy::default(),
                conflict_policy: macsftp_core::ConflictPolicy::default(),
                exclude_patterns: Vec::new(),
            },
        ))
        .expect("download command should send");
    let _ = wait_for_runtime_transfer_completion(&mut events).await;
    assert_eq!(
        std::fs::read(&download_destination).expect("read downloaded file"),
        b"runtime download"
    );

    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread should finish");
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_directory_upload_survives_browsing_tab_close() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let source_root = server.fixture_dir.join("directory-upload-source");
    let nested_source = source_root.join("nested");
    std::fs::create_dir(&source_root).expect("create upload source");
    std::fs::create_dir(&nested_source).expect("create nested upload source");
    std::fs::write(source_root.join("first.txt"), b"first").expect("write first upload source");
    std::fs::write(nested_source.join("second.txt"), b"second")
        .expect("write second upload source");
    let destination_root = server.fixture_dir.join("directory-upload-destination");
    std::fs::create_dir(&destination_root).expect("create upload destination");

    let known_hosts_path = server.fixture_dir.join("directory_upload_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: client_key_auth(&server),
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");
    let _ = next_runtime_event(&mut events, "TabConnecting").await;
    let _ = next_runtime_event(&mut events, "TabConnected").await;

    client
        .try_send(AppCommand::StartTransfer(
            macsftp_core::StartTransferCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                remote_connection_key: None,
                destination_remote: None,
                direction: TransferDirection::Upload,
                sources: vec![TransferEndpoint::Local(macsftp_core::LocalPath::new(
                    source_root.display().to_string(),
                ))],
                destination: TransferEndpoint::Remote(RemotePath::new(
                    destination_root.display().to_string(),
                )),
                metadata_policy: macsftp_core::MetadataPolicy::default(),
                conflict_policy: macsftp_core::ConflictPolicy::default(),
                exclude_patterns: Vec::new(),
            },
        ))
        .expect("directory upload command should send");

    let mut planned_jobs = 0;
    let mut completed_jobs = 0;
    let mut browsing_tab_closed = false;
    while completed_jobs < 4 {
        match next_runtime_event(&mut events, "directory upload event").await {
            AppEvent::TransferPlanStarted(_) => {}
            AppEvent::TransferPlanCompleted { .. } => {
                client
                    .try_send(AppCommand::CloseTab { tab_id: TAB })
                    .expect("browsing tab close should reach runtime");
                browsing_tab_closed = true;
            }
            AppEvent::TransferPlanProgress(progress) => {
                planned_jobs += progress.child_jobs.len();
            }
            AppEvent::TransferRunning(_) | AppEvent::TransferProgress(_) => {}
            AppEvent::TransferCompleted { .. } => completed_jobs += 1,
            AppEvent::TransferFailed(failure) => {
                panic!("directory upload failed: {:?}", failure.error)
            }
            AppEvent::ResidualTempCreated(_) | AppEvent::ResidualTempCleared { .. } => {}
            other => panic!("unexpected directory upload event: {other:?}"),
        }
    }
    assert_eq!(
        planned_jobs, 4,
        "directory planner must produce all child jobs"
    );
    assert!(
        browsing_tab_closed,
        "the regression must close the browsing tab before transfer completion"
    );
    assert_eq!(
        std::fs::read(destination_root.join("directory-upload-source/first.txt"))
            .expect("read first result"),
        b"first"
    );
    assert_eq!(
        std::fs::read(destination_root.join("directory-upload-source/nested/second.txt"))
            .expect("read nested result"),
        b"second"
    );

    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread should finish");
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_streams_and_executes_directory_download() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let source_root = server.fixture_dir.join("directory-download-source");
    let nested_source = source_root.join("nested");
    std::fs::create_dir(&source_root).expect("create download source");
    std::fs::create_dir(&nested_source).expect("create nested download source");
    std::fs::write(source_root.join("first.txt"), b"first").expect("write first download source");
    std::fs::write(nested_source.join("second.txt"), b"second")
        .expect("write second download source");
    let destination_root = server.fixture_dir.join("directory-download-destination");

    let known_hosts_path = server.fixture_dir.join("directory_download_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: client_key_auth(&server),
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");
    let _ = next_runtime_event(&mut events, "TabConnecting").await;
    let _ = next_runtime_event(&mut events, "TabConnected").await;

    client
        .try_send(AppCommand::StartTransfer(
            macsftp_core::StartTransferCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                remote_connection_key: None,
                destination_remote: None,
                direction: TransferDirection::Download,
                sources: vec![TransferEndpoint::Remote(RemotePath::new(
                    source_root.display().to_string(),
                ))],
                destination: TransferEndpoint::Local(macsftp_core::LocalPath::new(
                    destination_root.display().to_string(),
                )),
                metadata_policy: macsftp_core::MetadataPolicy::default(),
                conflict_policy: macsftp_core::ConflictPolicy::default(),
                exclude_patterns: Vec::new(),
            },
        ))
        .expect("directory download command should send");

    let mut planned_jobs = 0;
    let mut completed_jobs = 0;
    while completed_jobs < 4 {
        match next_runtime_event(&mut events, "directory download event").await {
            AppEvent::TransferPlanStarted(_) | AppEvent::TransferPlanCompleted { .. } => {}
            AppEvent::TransferPlanProgress(progress) => {
                planned_jobs += progress.child_jobs.len();
            }
            AppEvent::TransferRunning(_) | AppEvent::TransferProgress(_) => {}
            AppEvent::TransferCompleted { .. } => completed_jobs += 1,
            AppEvent::TransferFailed(failure) => {
                panic!("directory download failed: {:?}", failure.error)
            }
            AppEvent::ResidualTempCreated(_) | AppEvent::ResidualTempCleared { .. } => {}
            other => panic!("unexpected directory download event: {other:?}"),
        }
    }
    assert_eq!(
        planned_jobs, 4,
        "directory planner must emit root, nested directory, and files"
    );
    assert_eq!(
        std::fs::read(destination_root.join("first.txt")).expect("read first result"),
        b"first"
    );
    assert_eq!(
        std::fs::read(destination_root.join("nested/second.txt")).expect("read nested result"),
        b"second"
    );

    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread should finish");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn runtime_downloads_directory_with_in_tree_relative_symlinks_and_rejects_escaping() {
    use std::os::unix::fs::symlink;

    let Some(server) = SshTestServer::spawn() else {
        return;
    };

    let source_root = server.fixture_dir.join("symlink-dir-download-source");
    let sub_dir = source_root.join("sub");
    let nested_dir = sub_dir.join("nested");
    std::fs::create_dir_all(&nested_dir).expect("create source nested directory");
    std::fs::write(source_root.join("sibling.txt"), b"sibling data").expect("write sibling.txt");
    symlink("../sibling.txt", sub_dir.join("link")).expect("create in-tree relative symlink");
    symlink("../../sibling.txt", nested_dir.join("deep_link"))
        .expect("create deep in-tree relative symlink");

    let destination_root = server.fixture_dir.join("symlink-dir-download-destination");

    let escape_source_root = server
        .fixture_dir
        .join("symlink-escape-dir-download-source");
    let escape_sub_dir = escape_source_root.join("sub");
    std::fs::create_dir_all(&escape_sub_dir).expect("create escape source directory");
    symlink("../../outside.txt", escape_sub_dir.join("escape")).expect("create escaping symlink");
    let escape_destination_root = server
        .fixture_dir
        .join("symlink-escape-dir-download-destination");

    let known_hosts_path = server.fixture_dir.join("symlink_dir_download_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: client_key_auth(&server),
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");
    let _ = next_runtime_event(&mut events, "TabConnecting").await;
    let _ = next_runtime_event(&mut events, "TabConnected").await;

    client
        .try_send(AppCommand::StartTransfer(
            macsftp_core::StartTransferCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                remote_connection_key: None,
                destination_remote: None,
                direction: TransferDirection::Download,
                sources: vec![TransferEndpoint::Remote(RemotePath::new(
                    source_root.display().to_string(),
                ))],
                destination: TransferEndpoint::Local(macsftp_core::LocalPath::new(
                    destination_root.display().to_string(),
                )),
                metadata_policy: macsftp_core::MetadataPolicy::default(),
                conflict_policy: macsftp_core::ConflictPolicy::default(),
                exclude_patterns: Vec::new(),
            },
        ))
        .expect("directory download command should send");

    // 6 jobs: root dir (1), sibling.txt (2), sub dir (3), link (4), nested dir (5), deep_link (6).
    let mut completed_jobs = 0;
    while completed_jobs < 6 {
        match next_runtime_event(&mut events, "symlink directory download event").await {
            AppEvent::TransferPlanStarted(_) | AppEvent::TransferPlanCompleted { .. } => {}
            AppEvent::TransferPlanProgress(_) => {}
            AppEvent::TransferRunning(_) | AppEvent::TransferProgress(_) => {}
            AppEvent::TransferCompleted { .. } => completed_jobs += 1,
            AppEvent::TransferFailed(failure) => {
                panic!(
                    "in-tree symlink directory download failed: {:?}",
                    failure.error
                )
            }
            AppEvent::ResidualTempCreated(_) | AppEvent::ResidualTempCleared { .. } => {}
            other => panic!("unexpected symlink directory download event: {other:?}"),
        }
    }

    assert_eq!(
        std::fs::read(destination_root.join("sibling.txt")).expect("read sibling result"),
        b"sibling data"
    );
    assert_eq!(
        std::fs::read_link(destination_root.join("sub/link")).expect("read sub/link"),
        std::path::PathBuf::from("../sibling.txt")
    );
    assert_eq!(
        std::fs::read_link(destination_root.join("sub/nested/deep_link")).expect("read deep_link"),
        std::path::PathBuf::from("../../sibling.txt")
    );

    client
        .try_send(AppCommand::StartTransfer(
            macsftp_core::StartTransferCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                remote_connection_key: None,
                destination_remote: None,
                direction: TransferDirection::Download,
                sources: vec![TransferEndpoint::Remote(RemotePath::new(
                    escape_source_root.display().to_string(),
                ))],
                destination: TransferEndpoint::Local(macsftp_core::LocalPath::new(
                    escape_destination_root.display().to_string(),
                )),
                metadata_policy: macsftp_core::MetadataPolicy::default(),
                conflict_policy: macsftp_core::ConflictPolicy::default(),
                exclude_patterns: Vec::new(),
            },
        ))
        .expect("escape directory download command should send");

    let failure = loop {
        match next_runtime_event(&mut events, "escaping symlink directory download event").await {
            AppEvent::TransferPlanStarted(_) => {}
            AppEvent::TransferPlanProgress(_) => {}
            AppEvent::TransferRunning(_) | AppEvent::TransferProgress(_) => {}
            AppEvent::TransferCompleted { .. } => {}
            AppEvent::TransferFailed(failure) => {
                if failure.error.code == macsftp_core::ErrorCode::UnsupportedSymlink {
                    break failure;
                }
            }
            AppEvent::TransferPlanFailed { .. } | AppEvent::TransferPlanCompleted { .. } => {}
            AppEvent::ResidualTempCreated(_) | AppEvent::ResidualTempCleared { .. } => {}
            other => panic!("unexpected event during escaping symlink download: {other:?}"),
        }
    };
    assert_eq!(failure.error.title, "Unsafe Link Target");
    assert!(
        std::fs::symlink_metadata(escape_destination_root.join("sub/escape")).is_err(),
        "escaping symlink destination must not exist"
    );

    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread should finish");
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_downloads_multi_directory_tree_with_pipelined_planning() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let source_root = server.fixture_dir.join("multi-dir-download-source");
    std::fs::create_dir(&source_root).expect("create download source");
    std::fs::write(source_root.join("root.txt"), b"root content").expect("write root file");

    for i in 1..=5 {
        let sub = source_root.join(format!("dir{i}"));
        std::fs::create_dir(&sub).expect("create subdir");
        std::fs::write(
            sub.join(format!("file{i}.txt")),
            format!("content {i}").as_bytes(),
        )
        .expect("write sub file");
    }

    let deep1 = source_root.join("dir1").join("nested1");
    std::fs::create_dir(&deep1).expect("create deep1");
    std::fs::write(deep1.join("deep1.txt"), b"deep content 1").expect("write deep1 file");

    let deep2 = source_root.join("dir2").join("nested2");
    std::fs::create_dir(&deep2).expect("create deep2");
    std::fs::write(deep2.join("deep2.txt"), b"deep content 2").expect("write deep2 file");

    let destination_root = server.fixture_dir.join("multi-dir-download-destination");

    let known_hosts_path = server.fixture_dir.join("multi_dir_download_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: client_key_auth(&server),
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");
    let _ = next_runtime_event(&mut events, "TabConnecting").await;
    let _ = next_runtime_event(&mut events, "TabConnected").await;

    client
        .try_send(AppCommand::StartTransfer(
            macsftp_core::StartTransferCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                remote_connection_key: None,
                destination_remote: None,
                direction: TransferDirection::Download,
                sources: vec![TransferEndpoint::Remote(RemotePath::new(
                    source_root.display().to_string(),
                ))],
                destination: TransferEndpoint::Local(macsftp_core::LocalPath::new(
                    destination_root.display().to_string(),
                )),
                metadata_policy: macsftp_core::MetadataPolicy::default(),
                conflict_policy: macsftp_core::ConflictPolicy::default(),
                exclude_patterns: Vec::new(),
            },
        ))
        .expect("directory download command should send");

    let mut planned_jobs = 0;
    let mut completed_jobs = 0;
    while completed_jobs < 16 {
        match next_runtime_event(&mut events, "multi-directory download event").await {
            AppEvent::TransferPlanStarted(_) | AppEvent::TransferPlanCompleted { .. } => {}
            AppEvent::TransferPlanProgress(progress) => {
                planned_jobs += progress.child_jobs.len();
            }
            AppEvent::TransferRunning(_) | AppEvent::TransferProgress(_) => {}
            AppEvent::TransferCompleted { .. } => completed_jobs += 1,
            AppEvent::TransferFailed(failure) => {
                panic!("multi-directory download failed: {:?}", failure.error)
            }
            AppEvent::ResidualTempCreated(_) | AppEvent::ResidualTempCleared { .. } => {}
            other => panic!("unexpected multi-directory download event: {other:?}"),
        }
    }
    assert_eq!(
        planned_jobs, 16,
        "pipelined directory planner must emit root, 7 nested dirs, and 8 files"
    );
    assert_eq!(
        std::fs::read(destination_root.join("root.txt")).expect("read root"),
        b"root content"
    );
    for i in 1..=5 {
        assert_eq!(
            std::fs::read(destination_root.join(format!("dir{i}/file{i}.txt"))).expect("read sub"),
            format!("content {i}").as_bytes()
        );
    }
    assert_eq!(
        std::fs::read(destination_root.join("dir1/nested1/deep1.txt")).expect("read deep1"),
        b"deep content 1"
    );
    assert_eq!(
        std::fs::read(destination_root.join("dir2/nested2/deep2.txt")).expect("read deep2"),
        b"deep content 2"
    );

    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread should finish");
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_download_failure_after_progress_emits_plan_failure() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    use std::os::unix::fs::PermissionsExt;

    let source_root = server.fixture_dir.join("download-fail-source");
    let nested_no_read = source_root.join("no-read-sub");
    std::fs::create_dir(&source_root).expect("create download source");
    std::fs::write(source_root.join("ok.txt"), b"ok").expect("write readable file");
    std::fs::create_dir(&nested_no_read).expect("create unreadable subdirectory");
    // Remove read/execute so the SFTP server cannot list the subdirectory's
    // contents — the planner must surface this as a plan failure.
    std::fs::set_permissions(&nested_no_read, std::fs::Permissions::from_mode(0o000))
        .expect("make subdirectory unreadable");

    let known_hosts_path = server.fixture_dir.join("download_fail_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: client_key_auth(&server),
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");
    let _ = next_runtime_event(&mut events, "TabConnecting").await;
    let _ = next_runtime_event(&mut events, "TabConnected").await;

    client
        .try_send(AppCommand::StartTransfer(
            macsftp_core::StartTransferCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                remote_connection_key: None,
                destination_remote: None,
                direction: TransferDirection::Download,
                sources: vec![TransferEndpoint::Remote(RemotePath::new(
                    source_root.display().to_string(),
                ))],
                destination: TransferEndpoint::Local(macsftp_core::LocalPath::new(
                    server
                        .fixture_dir
                        .join("download-fail-dest")
                        .display()
                        .to_string(),
                )),
                metadata_policy: macsftp_core::MetadataPolicy::default(),
                conflict_policy: macsftp_core::ConflictPolicy::default(),
                exclude_patterns: Vec::new(),
            },
        ))
        .expect("directory download command should send");

    let mut saw_progress = false;
    loop {
        match next_runtime_event(&mut events, "download failure event").await {
            AppEvent::TransferPlanStarted(_) => {}
            AppEvent::TransferPlanProgress(_) => saw_progress = true,
            AppEvent::TransferPlanFailed { .. } => {
                assert!(
                    saw_progress,
                    "TransferPlanFailed must follow a published TransferPlanProgress"
                );
                break;
            }
            AppEvent::TransferPlanCompleted { .. } => {
                panic!("plan unexpectedly completed despite an unreadable subdirectory");
            }
            AppEvent::TransferFailed(failure) => {
                panic!("unexpected child transfer failure: {:?}", failure.error);
            }
            AppEvent::TransferRunning(_) | AppEvent::TransferProgress(_) => {}
            AppEvent::ResidualTempCreated(_) | AppEvent::ResidualTempCleared { .. } => {}
            other => panic!("unexpected download failure event: {other:?}"),
        }
    }

    // Restore permissions so the sshd fixture directory can be cleaned up.
    let _ = std::fs::set_permissions(&nested_no_read, std::fs::Permissions::from_mode(0o755));

    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread should finish");
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_directory_reports_not_found_error() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let fixture = spawn_actor(
        &server,
        client_key_auth(&server),
        Some(&server.host_public_key),
    );
    let _ = next_event(&fixture, "TabConnected").await;

    let missing_path = RemotePath::new(
        server
            .fixture_dir
            .join("directory-that-does-not-exist")
            .display()
            .to_string(),
    );
    fixture
        .requests
        .send_async(RemoteSessionRequest::ReadDir {
            path: missing_path.clone(),
        })
        .await
        .expect("directory request should reach actor");
    let _ = next_event(&fixture, "RemoteDirLoading").await;

    let failure = next_event(&fixture, "RemoteOperationFailed").await;
    match failure {
        AppEvent::RemoteOperationFailed(scoped) => {
            assert_eq!(scoped.scope.tab_id, TAB);
            assert_eq!(scoped.payload.path, Some(missing_path));
            assert_eq!(scoped.payload.error.code, ErrorCode::NotFound);
            assert!(scoped.payload.error.retryable);
        }
        other => panic!("expected RemoteOperationFailed, got {other:?}"),
    }

    fixture.cancel.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_routes_read_dir_to_real_actor() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let directory = server.fixture_dir.join("runtime-browse-fixture");
    std::fs::create_dir(&directory).expect("create fixture directory");
    std::fs::write(directory.join("routed.txt"), b"runtime").expect("write fixture file");

    let known_hosts_path = server.fixture_dir.join("runtime_app_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: client_key_auth(&server),
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");
    assert!(matches!(
        next_runtime_event(&mut events, "TabConnecting").await,
        AppEvent::TabConnecting { tab_id: TAB }
    ));
    assert!(matches!(
        next_runtime_event(&mut events, "TabConnected").await,
        AppEvent::TabConnected(_)
    ));

    let path = RemotePath::new(directory.display().to_string());
    client
        .try_send(AppCommand::ReadRemoteDir {
            tab_id: TAB,
            path: path.clone(),
        })
        .expect("read directory command should send");
    assert!(matches!(
        next_runtime_event(&mut events, "RemoteDirLoading").await,
        AppEvent::RemoteDirLoading(scoped) if scoped.payload.path == path
    ));
    let loaded = next_runtime_event(&mut events, "RemoteDirLoaded").await;
    assert!(matches!(
        loaded,
        AppEvent::RemoteDirLoaded(scoped)
            if scoped.payload.path == path
                && scoped.payload.entries.iter().any(|entry| entry.name == "routed.txt")
    ));

    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread should finish");
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_routes_remove_remote_temp_file_and_emits_cleared() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let residual_file = server
        .fixture_dir
        .join(".runtime_residual.txt.macsftp-part-88");
    std::fs::write(&residual_file, b"residual payload").expect("write residual file");

    let known_hosts_path = server.fixture_dir.join("runtime_residual_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: client_key_auth(&server),
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");
    let _ = next_runtime_event(&mut events, "TabConnecting").await;
    let _ = next_runtime_event(&mut events, "TabConnected").await;

    let path_str = residual_file.display().to_string();
    client
        .try_send(AppCommand::RemoveRemoteTempFile {
            tab_id: TAB,
            transfer_id: TransferId(88),
            path: RemotePath::new(&path_str),
        })
        .expect("remove remote temp command should send");

    let cleared = next_runtime_event(&mut events, "ResidualTempCleared").await;
    match cleared {
        AppEvent::ResidualTempCleared { transfer_id, path } => {
            assert_eq!(transfer_id, TransferId(88));
            assert_eq!(path, path_str);
        }
        other => panic!("expected ResidualTempCleared, got {other:?}"),
    }
    assert!(
        !residual_file.exists(),
        "remote residual temp file must be deleted"
    );

    // Second removal of the now-absent file must also emit ResidualTempCleared (idempotent).
    client
        .try_send(AppCommand::RemoveRemoteTempFile {
            tab_id: TAB,
            transfer_id: TransferId(88),
            path: RemotePath::new(&path_str),
        })
        .expect("second remove remote temp command should send");

    let cleared_again = next_runtime_event(&mut events, "ResidualTempCleared").await;
    match cleared_again {
        AppEvent::ResidualTempCleared { transfer_id, path } => {
            assert_eq!(transfer_id, TransferId(88));
            assert_eq!(path, path_str);
        }
        other => panic!("expected second ResidualTempCleared, got {other:?}"),
    }

    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread should finish");
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_handles_in_flight_transfer_cancellation_and_temp_cleanup() {
    use std::os::unix::fs::PermissionsExt;

    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let source_file = server.fixture_dir.join("cancel-in-flight-source.bin");
    // 20 MiB payload so pipelined upload is actively in-flight across multiple chunks
    let payload = vec![0x5au8; 20 * 1024 * 1024];
    std::fs::write(&source_file, &payload).expect("write large source file");

    let destination_file = server.fixture_dir.join("cancel-in-flight-dest.bin");

    let known_hosts_path = server.fixture_dir.join("cancel_in_flight_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: client_key_auth(&server),
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");
    let _ = next_runtime_event(&mut events, "TabConnecting").await;
    let _ = next_runtime_event(&mut events, "TabConnected").await;

    client
        .try_send(AppCommand::StartTransfer(
            macsftp_core::StartTransferCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                remote_connection_key: None,
                destination_remote: None,
                direction: TransferDirection::Upload,
                sources: vec![TransferEndpoint::Local(macsftp_core::LocalPath::new(
                    source_file.display().to_string(),
                ))],
                destination: TransferEndpoint::Remote(RemotePath::new(
                    destination_file.display().to_string(),
                )),
                metadata_policy: macsftp_core::MetadataPolicy::default(),
                conflict_policy: macsftp_core::ConflictPolicy::OverwriteAll,
                exclude_patterns: Vec::new(),
            },
        ))
        .expect("start transfer command should send");

    let mut transfer_id = None;
    let mut plan_id = None;
    let mut cancel_sent = false;

    // Loop until we observe ResidualTempCreated (meaning the temp file exists on remote)
    // and actively cancel while upload is in flight
    while !cancel_sent {
        let ev = next_runtime_event(&mut events, "upload in-flight event").await;
        match ev {
            AppEvent::TransferPlanStarted(started) => {
                plan_id = Some(started.plan.id);
            }
            AppEvent::TransferPlanProgress(progress) => {
                if let Some(job) = progress.child_jobs.first() {
                    transfer_id = Some(job.id);
                }
            }
            AppEvent::TransferPlanCompleted { .. } => {}
            AppEvent::TransferRunning(running) => {
                transfer_id = Some(running.job.id);
            }
            AppEvent::ResidualTempCreated(_) => {
                let tid = transfer_id.expect("transfer_id must be known when temp created");
                client
                    .try_send(AppCommand::CancelTransfer {
                        transfer_id: tid,
                        plan_id,
                    })
                    .expect("cancel transfer command should send");
                cancel_sent = true;
            }
            AppEvent::TransferProgress(_) => {}
            other => panic!("unexpected event before cancel: {other:?}"),
        }
    }

    // Now wait for terminal cancellation events (cancelling a child file job
    // emits `TransferSkipped` + `ResidualTempCleared`, not `TransferPlanCancelled`).
    let mut saw_skipped = false;
    let mut saw_temp_cleared = false;
    while !saw_skipped || !saw_temp_cleared {
        match next_runtime_event(&mut events, "post-cancel event").await {
            AppEvent::TransferSkipped { .. } => {
                saw_skipped = true;
            }
            AppEvent::ResidualTempCleared { .. } => {
                saw_temp_cleared = true;
            }
            AppEvent::TransferProgress(_) | AppEvent::TransferPlanProgress(_) => {}
            other => panic!("unexpected event after cancel: {other:?}"),
        }
    }

    assert!(
        !destination_file.exists(),
        "final destination must not exist after cancellation"
    );

    // Verify retry workflow on failure:
    // Create an unwritable target directory
    let fail_dir = server.fixture_dir.join("retry-fail-dir");
    std::fs::create_dir(&fail_dir).expect("create fail dir");
    std::fs::set_permissions(&fail_dir, std::fs::Permissions::from_mode(0o555))
        .expect("make fail dir read-only");
    let fail_dest = fail_dir.join("output.txt");

    let small_source = server.fixture_dir.join("retry-small-source.txt");
    std::fs::write(&small_source, b"retryable payload").expect("write small source");

    client
        .try_send(AppCommand::StartTransfer(
            macsftp_core::StartTransferCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                remote_connection_key: None,
                destination_remote: None,
                direction: TransferDirection::Upload,
                sources: vec![TransferEndpoint::Local(macsftp_core::LocalPath::new(
                    small_source.display().to_string(),
                ))],
                destination: TransferEndpoint::Remote(RemotePath::new(
                    fail_dest.display().to_string(),
                )),
                metadata_policy: macsftp_core::MetadataPolicy::default(),
                conflict_policy: macsftp_core::ConflictPolicy::OverwriteAll,
                exclude_patterns: Vec::new(),
            },
        ))
        .expect("start transfer to readonly dir should send");

    let retry_id = loop {
        match next_runtime_event(&mut events, "failing transfer event").await {
            AppEvent::TransferPlanStarted(_)
            | AppEvent::TransferPlanProgress(_)
            | AppEvent::TransferPlanCompleted { .. }
            | AppEvent::TransferRunning(_)
            | AppEvent::ResidualTempCreated(_)
            | AppEvent::ResidualTempCleared { .. } => {}
            AppEvent::TransferFailed(failure) => {
                assert!(
                    failure.error.retryable,
                    "failure should be marked retryable"
                );
                break failure.transfer_id;
            }
            AppEvent::TransferPlanFailed { .. } => {}
            other => panic!("unexpected event for failing transfer: {other:?}"),
        }
    };

    // Make target directory writable so retry succeeds
    std::fs::set_permissions(&fail_dir, std::fs::Permissions::from_mode(0o755))
        .expect("restore write permissions to fail dir");

    client
        .try_send(AppCommand::RetryTransfer {
            transfer_id: retry_id,
        })
        .expect("retry command should send");

    let mut saw_retry_completed = false;
    while !saw_retry_completed {
        match next_runtime_event(&mut events, "retried transfer event").await {
            AppEvent::TransferRunning(_)
            | AppEvent::TransferProgress(_)
            | AppEvent::ResidualTempCreated(_)
            | AppEvent::ResidualTempCleared { .. } => {}
            AppEvent::TransferCompleted { transfer_id } => {
                assert_eq!(transfer_id, retry_id);
                saw_retry_completed = true;
            }
            AppEvent::TransferPlanCompleted { .. } => {}
            other => panic!("unexpected event on retry: {other:?}"),
        }
    }

    assert_eq!(
        std::fs::read(&fail_dest).expect("read retry dest file"),
        b"retryable payload"
    );

    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread should finish");
}

#[tokio::test(flavor = "multi_thread")]
async fn tabs_browse_independently_after_another_tab_disconnects() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let first_directory = server.fixture_dir.join("first-tab-directory");
    let second_directory = server.fixture_dir.join("second-tab-directory");
    std::fs::create_dir(&first_directory).expect("create first fixture directory");
    std::fs::create_dir(&second_directory).expect("create second fixture directory");
    std::fs::write(first_directory.join("first.txt"), b"first").expect("write first fixture");
    std::fs::write(second_directory.join("second.txt"), b"second").expect("write second fixture");

    let known_hosts_path = server.fixture_dir.join("multi_tab_app_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    for (tab_id, session_id) in [(TAB, SESSION), (SECOND_TAB, SECOND_SESSION)] {
        client
            .try_send(AppCommand::ConnectTab(ConnectCommand {
                tab_id,
                session_id,
                session_epoch: EPOCH,
                profile_id: ProfileId(tab_id.0),
                pool_identity: ConnectionPoolIdentity::Ephemeral(session_id),
                settings: ConnectionSettings {
                    host: "127.0.0.1".to_string(),
                    port: server.port,
                    username: server.username.clone(),
                    auth: client_key_auth(&server),
                    route: macsftp_core::ResolvedConnectionRoute::Direct,
                },
            }))
            .expect("connect command should send");
        assert!(matches!(
            next_runtime_event(&mut events, "TabConnecting").await,
            AppEvent::TabConnecting { tab_id: event_tab_id } if event_tab_id == tab_id
        ));
        assert!(matches!(
            next_runtime_event(&mut events, "TabConnected").await,
            AppEvent::TabConnected(scoped)
                if scoped.scope.tab_id == tab_id && scoped.scope.session_id == session_id
        ));
    }

    let first_path = RemotePath::new(first_directory.display().to_string());
    client
        .try_send(AppCommand::ReadRemoteDir {
            tab_id: TAB,
            path: first_path.clone(),
        })
        .expect("first tab request should send");
    assert!(matches!(
        next_runtime_event(&mut events, "first tab loading").await,
        AppEvent::RemoteDirLoading(scoped)
            if scoped.scope.tab_id == TAB && scoped.payload.path == first_path
    ));
    assert!(matches!(
        next_runtime_event(&mut events, "first tab listing").await,
        AppEvent::RemoteDirLoaded(scoped)
            if scoped.scope.tab_id == TAB
                && scoped.payload.entries.iter().any(|entry| entry.name == "first.txt")
    ));

    let second_path = RemotePath::new(second_directory.display().to_string());
    client
        .try_send(AppCommand::ReadRemoteDir {
            tab_id: SECOND_TAB,
            path: second_path.clone(),
        })
        .expect("second tab request should send");
    assert!(matches!(
        next_runtime_event(&mut events, "second tab loading").await,
        AppEvent::RemoteDirLoading(scoped)
            if scoped.scope.tab_id == SECOND_TAB && scoped.payload.path == second_path
    ));
    assert!(matches!(
        next_runtime_event(&mut events, "second tab listing").await,
        AppEvent::RemoteDirLoaded(scoped)
            if scoped.scope.tab_id == SECOND_TAB
                && scoped.payload.entries.iter().any(|entry| entry.name == "second.txt")
    ));

    client
        .try_send(AppCommand::DisconnectTab { tab_id: TAB })
        .expect("first tab disconnect should send");
    client
        .try_send(AppCommand::ReadRemoteDir {
            tab_id: SECOND_TAB,
            path: second_path.clone(),
        })
        .expect("second tab refresh should send");
    assert!(matches!(
        next_runtime_event(&mut events, "second tab refresh loading").await,
        AppEvent::RemoteDirLoading(scoped)
            if scoped.scope.tab_id == SECOND_TAB && scoped.payload.path == second_path
    ));
    assert!(matches!(
        next_runtime_event(&mut events, "second tab refresh listing").await,
        AppEvent::RemoteDirLoaded(scoped)
            if scoped.scope.tab_id == SECOND_TAB
                && scoped.payload.entries.iter().any(|entry| entry.name == "second.txt")
    ));

    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread should finish");
}

#[tokio::test(flavor = "multi_thread")]
async fn host_key_mismatch_blocks_connection() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    // Store a DIFFERENT valid key for this host: reuse the client
    // public key as the "expected" host key.
    let wrong_key = std::fs::read_to_string(server.client_key_path.with_extension("pub"))
        .expect("read client public key");
    let known_hosts_path = server.fixture_dir.join("mismatch_runtime_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, wrong_key.trim()),
    )
    .expect("prefill mismatched known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");
    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: client_key_auth(&server),
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");

    let mismatch = loop {
        if let AppEvent::HostKeyMismatch(mismatch) =
            next_runtime_event(&mut events, "HostKeyMismatch").await
        {
            break mismatch;
        }
    };
    assert_eq!(
        mismatch.scope,
        RemoteEventScope::new(TAB, SESSION, EPOCH),
        "mismatch must carry the logical scope of the failed connection"
    );
    assert!(mismatch.expected_fingerprint_sha256.is_some());
    assert!(
        mismatch.actual_fingerprint_sha256.starts_with("SHA256:"),
        "actual fingerprint must be present"
    );
    assert_ne!(
        mismatch.expected_fingerprint_sha256.as_deref(),
        Some(mismatch.actual_fingerprint_sha256.as_str()),
    );

    // The connection is blocked — no further event may arrive. The
    // actor exiting (channel disconnect) is fine; another event is not.
    let follow_up = tokio::time::timeout(Duration::from_millis(500), events.recv()).await;
    match follow_up {
        Err(_timeout) => {}
        Ok(None) => {}
        Ok(Some(event)) => panic!("mismatch must block without further events, got {event:?}"),
    }
    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread");
}

#[tokio::test(flavor = "multi_thread")]
async fn pooled_host_key_mismatch_is_emitted_for_every_logical_session() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };

    let app_known_hosts_path = server.fixture_dir.join("app_known_hosts_pool");

    // Prefill with a DIFFERENT (wrong) host key so the handshake mismatches.
    let wrong_key = std::fs::read_to_string(server.client_key_path.with_extension("pub"))
        .expect("read client public key");
    let line = format!("[127.0.0.1]:{} {}\n", server.port, wrong_key.trim());
    std::fs::write(&app_known_hosts_path, line).expect("prefill app known_hosts");

    let settings = ConnectionSettings {
        host: "127.0.0.1".to_string(),
        port: server.port,
        username: server.username.clone(),
        auth: client_key_auth(&server),
        route: macsftp_core::ResolvedConnectionRoute::Direct,
    };

    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(app_known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    // Both commands share the SAME identity, so they resolve to the SAME
    // ConnectionKey and therefore share one in-progress pooled handshake.
    let identity = ConnectionPoolIdentity::Ephemeral(SESSION);
    let scope_one = RemoteEventScope::new(TAB, SESSION, EPOCH);
    let scope_two = RemoteEventScope::new(SECOND_TAB, SECOND_SESSION, EPOCH);

    for (tab_id, session_id) in [(TAB, SESSION), (SECOND_TAB, SECOND_SESSION)] {
        client
            .try_send(AppCommand::ConnectTab(ConnectCommand {
                tab_id,
                session_id,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                pool_identity: identity.clone(),
                settings: settings.clone(),
            }))
            .expect("pooled connect command should send");
    }

    // Each logical waiter receives exactly one scoped mismatch event.
    let mut mismatches = Vec::new();
    while mismatches.len() < 2 {
        if let AppEvent::HostKeyMismatch(mismatch) =
            next_runtime_event(&mut events, "pooled HostKeyMismatch").await
        {
            mismatches.push(mismatch);
        }
    }
    let mismatch_one = &mismatches[0];
    let mismatch_two = &mismatches[1];

    for m in [mismatch_one, mismatch_two] {
        assert!(
            m.actual_fingerprint_sha256.starts_with("SHA256:"),
            "actual fingerprint must be present"
        );
        assert_ne!(
            m.expected_fingerprint_sha256.as_deref(),
            Some(m.actual_fingerprint_sha256.as_str()),
        );
        assert_eq!(
            m.actual_fingerprint_sha256, mismatch_one.actual_fingerprint_sha256,
            "mismatch details must be identical across waiters"
        );
    }

    let scopes_match = (mismatch_one.scope == scope_one && mismatch_two.scope == scope_two)
        || (mismatch_one.scope == scope_two && mismatch_two.scope == scope_one);
    assert!(
        scopes_match,
        "each waiter must receive exactly one mismatch with its own scope (got {:?} and {:?})",
        mismatch_one.scope, mismatch_two.scope
    );

    // No third mismatch or success event may arrive.
    let follow_up = tokio::time::timeout(Duration::from_millis(500), events.recv()).await;
    match follow_up {
        Err(_timeout) => {}
        Ok(None) => {}
        Ok(Some(event)) => panic!("only two mismatch events expected, got {event:?}"),
    }
    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread");
}

#[tokio::test(flavor = "multi_thread")]
async fn single_tab_auth_failure_emits_exactly_one_auth_failed() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };

    let app_known_hosts_path = server.fixture_dir.join("app_known_hosts_single_auth_fail");
    let line = format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key);
    std::fs::write(&app_known_hosts_path, line).expect("prefill app known_hosts");

    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(app_known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    let expected_scope = RemoteEventScope::new(TAB, SESSION, EPOCH);
    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: AuthCredential::Password {
                    password: "not-the-password".to_string(),
                },
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");

    let auth_failed = loop {
        match next_runtime_event(&mut events, "single AuthFailed").await {
            AppEvent::TabConnecting { tab_id } if tab_id == TAB => {}
            AppEvent::AuthFailed(scoped) => break scoped,
            other => panic!("unexpected event before AuthFailed: {other:?}"),
        }
    };
    assert_eq!(
        auth_failed.scope, expected_scope,
        "auth failure must carry the tab's logical scope"
    );
    assert_eq!(auth_failed.payload.reason.code, ErrorCode::AuthFailed);

    // Exactly one AuthFailed may arrive — never a duplicate.
    let follow_up = tokio::time::timeout(Duration::from_millis(500), events.recv()).await;
    match follow_up {
        Err(_timeout) => {}
        Ok(None) => {}
        Ok(Some(event)) => panic!("expected exactly one AuthFailed, got extra {event:?}"),
    }

    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread");
}

#[tokio::test(flavor = "multi_thread")]
async fn pooled_auth_failure_fans_out_to_all_waiting_tabs() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };

    // Leave known_hosts empty so the leader pauses on HostKeyUnknown while the
    // follower subscribes to the exact same in-progress pooled handshake.
    let app_known_hosts_path = server.fixture_dir.join("app_known_hosts_pooled_auth_fail");

    let settings = ConnectionSettings {
        host: "127.0.0.1".to_string(),
        port: server.port,
        username: server.username.clone(),
        auth: AuthCredential::Password {
            password: "not-the-password".to_string(),
        },
        route: macsftp_core::ResolvedConnectionRoute::Direct,
    };

    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(app_known_hosts_path, None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    // Both commands share the same pool identity, so they resolve to the same
    // ConnectionKey and share one in-progress pooled handshake.
    let identity = ConnectionPoolIdentity::Ephemeral(SESSION);
    let scope_one = RemoteEventScope::new(TAB, SESSION, EPOCH);
    let scope_two = RemoteEventScope::new(SECOND_TAB, SECOND_SESSION, EPOCH);

    for (tab_id, session_id) in [(TAB, SESSION), (SECOND_TAB, SECOND_SESSION)] {
        client
            .try_send(AppCommand::ConnectTab(ConnectCommand {
                tab_id,
                session_id,
                session_epoch: EPOCH,
                profile_id: ProfileId(42),
                pool_identity: identity.clone(),
                settings: settings.clone(),
            }))
            .expect("pooled connect command should send");
    }

    // Wait until both tabs have entered Connecting and the shared handshake is
    // paused on the single HostKeyUnknown prompt.
    let mut connecting_tabs = Vec::new();
    let mut prompt = None;
    while connecting_tabs.len() < 2 || prompt.is_none() {
        match next_runtime_event(&mut events, "pooled Connecting/HostKeyUnknown").await {
            AppEvent::TabConnecting { tab_id } => connecting_tabs.push(tab_id),
            AppEvent::HostKeyUnknown(host_prompt) => {
                assert!(
                    prompt.is_none(),
                    "shared pooled handshake must emit only one HostKeyUnknown prompt"
                );
                prompt = Some(host_prompt);
            }
            other => panic!("unexpected event before host key prompt: {other:?}"),
        }
    }
    let prompt = prompt.expect("host key prompt must have arrived");

    // Accept the host key so the shared handshake proceeds into authentication
    // and fails against the server (which disables password auth).
    client
        .try_send(AppCommand::AcceptHostKey(
            macsftp_core::HostKeyDecisionCommand {
                request_id: prompt.request_id,
            },
        ))
        .expect("accept host key command should send");

    let mut failures = Vec::new();
    while failures.len() < 2 {
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Some(AppEvent::AuthFailed(scoped))) => failures.push(scoped),
            Ok(Some(other)) => panic!("unexpected event during pooled auth failure: {other:?}"),
            Ok(None) => panic!("event channel closed before both tabs received AuthFailed"),
            Err(_) => panic!(
                "timed out waiting for all waiting tabs to receive AuthFailed (received {} of 2: {:?})",
                failures.len(),
                failures
            ),
        }
    }

    for failure in &failures {
        assert_eq!(failure.payload.reason.code, ErrorCode::AuthFailed);
    }
    let scopes_match = (failures[0].scope == scope_one && failures[1].scope == scope_two)
        || (failures[0].scope == scope_two && failures[1].scope == scope_one);
    assert!(
        scopes_match,
        "each waiting tab must receive AuthFailed with its own scope (got {:?} and {:?})",
        failures[0].scope, failures[1].scope
    );

    // No duplicate AuthFailed or extra lifecycle event may arrive.
    let follow_up = tokio::time::timeout(Duration::from_millis(500), events.recv()).await;
    match follow_up {
        Err(_timeout) => {}
        Ok(None) => {}
        Ok(Some(event)) => panic!("only two AuthFailed events expected, got {event:?}"),
    }

    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread");
}

#[tokio::test(flavor = "multi_thread")]
async fn rejecting_unknown_host_key_disconnects() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let known_hosts_path = server.fixture_dir.join("reject_runtime_known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path.clone(), None),
    );
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");
    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id: TAB,
            session_id: SESSION,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            pool_identity: ConnectionPoolIdentity::Ephemeral(SESSION),
            settings: ConnectionSettings {
                host: "127.0.0.1".to_string(),
                port: server.port,
                username: server.username.clone(),
                auth: client_key_auth(&server),
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        }))
        .expect("connect command should send");

    let prompt = loop {
        if let AppEvent::HostKeyUnknown(prompt) =
            next_runtime_event(&mut events, "HostKeyUnknown").await
        {
            break prompt;
        }
    };
    client
        .try_send(AppCommand::RejectHostKey {
            request_id: prompt.request_id,
        })
        .expect("reject host key command should send");

    let disconnected = loop {
        if let AppEvent::TabDisconnected(disconnected) =
            next_runtime_event(&mut events, "TabDisconnected").await
        {
            break disconnected;
        }
    };
    assert_eq!(disconnected.payload.reason, DisconnectReason::UserRequested);

    // Nothing was persisted.
    let store = KnownHostsStore::load(&known_hosts_path, None);
    assert_eq!(store.entry_count(), 0);
    std::thread::spawn(move || controller.shutdown())
        .join()
        .expect("runtime shutdown thread");
}

#[tokio::test(flavor = "multi_thread")]
async fn password_auth_rejection_maps_to_auth_failed() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    // The fixture server disables password auth entirely, so this
    // exercises the AuthResult::Failure mapping.
    let fixture = spawn_actor(
        &server,
        AuthCredential::Password {
            password: "not-the-password".to_string(),
        },
        Some(&server.host_public_key),
    );

    let event = next_event(&fixture, "AuthFailed").await;
    match event {
        AppEvent::AuthFailed(scoped) => {
            assert_eq!(scoped.scope.tab_id, TAB);
            assert_eq!(scoped.payload.reason.code, ErrorCode::AuthFailed);
        }
        other => panic!("expected AuthFailed, got {other:?}"),
    }

    fixture.cancel.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn encrypted_key_with_wrong_passphrase_fails_cleanly() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let fixture = spawn_actor(
        &server,
        AuthCredential::PrivateKey {
            key_path: server.encrypted_key_path.display().to_string(),
            passphrase: Some("wrong-passphrase".to_string()),
        },
        Some(&server.host_public_key),
    );

    let event = next_event(&fixture, "AuthFailed").await;
    match event {
        AppEvent::AuthFailed(scoped) => {
            assert_eq!(scoped.payload.reason.code, ErrorCode::AuthFailed);
            // The key path must not leak into the user-facing message.
            let key_file_name = server
                .encrypted_key_path
                .file_name()
                .and_then(|name| name.to_str())
                .expect("key file name");
            assert!(
                !scoped.payload.reason.message.contains(key_file_name),
                "user-facing message must not contain the key path"
            );
        }
        other => panic!("expected AuthFailed, got {other:?}"),
    }

    fixture.cancel.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_edit_snapshot_check_reports_live_metadata() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let file = server.fixture_dir.join("edit-check-metadata.txt");
    std::fs::write(&file, b"hello world").expect("write fixture file");

    let fixture = spawn_actor(
        &server,
        client_key_auth(&server),
        Some(&server.host_public_key),
    );
    let _ = next_event(&fixture, "TabConnected").await;

    let path = RemotePath::new(file.display().to_string());
    fixture
        .requests
        .send_async(RemoteSessionRequest::CheckRemoteEditSnapshot {
            edit_session_id: EditSessionId(7),
            check_id: EditCheckId(9),
            path: path.clone(),
        })
        .await
        .expect("check request should reach actor");

    let event = next_event(&fixture, "RemoteEditSnapshotChecked").await;
    match event {
        AppEvent::RemoteEditSnapshotChecked(scoped) => {
            assert_eq!(scoped.scope.tab_id, TAB);
            assert_eq!(scoped.scope.session_id, SESSION);
            assert_eq!(scoped.scope.session_epoch, EPOCH);
            assert_eq!(scoped.payload.edit_session_id, EditSessionId(7));
            assert_eq!(scoped.payload.check_id, EditCheckId(9));
            assert_eq!(scoped.payload.path, path);
            assert_eq!(scoped.payload.snapshot.size, Some(11));
            assert!(
                scoped.payload.snapshot.modified_at.is_some(),
                "live metadata must include an mtime"
            );
        }
        other => panic!("expected RemoteEditSnapshotChecked, got {other:?}"),
    }

    fixture.cancel.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_edit_snapshot_check_sees_external_change_without_relisting() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let file = server.fixture_dir.join("edit-check-external.txt");
    std::fs::write(&file, b"baseline").expect("write baseline fixture file");

    let fixture = spawn_actor(
        &server,
        client_key_auth(&server),
        Some(&server.host_public_key),
    );
    let _ = next_event(&fixture, "TabConnected").await;

    let path = RemotePath::new(file.display().to_string());

    // Baseline check — no directory relist is performed between the two
    // checks, so the result must come from a fresh authoritative stat.
    fixture
        .requests
        .send_async(RemoteSessionRequest::CheckRemoteEditSnapshot {
            edit_session_id: EditSessionId(7),
            check_id: EditCheckId(9),
            path: path.clone(),
        })
        .await
        .expect("baseline check request should reach actor");
    let baseline_snapshot = match next_event(&fixture, "baseline RemoteEditSnapshotChecked").await {
        AppEvent::RemoteEditSnapshotChecked(scoped) => scoped.payload.snapshot,
        other => panic!("expected RemoteEditSnapshotChecked, got {other:?}"),
    };

    // A second writer changes the file on the server without any client
    // directory listing. Size differs to avoid the accepted
    // same-second/same-size limitation.
    std::fs::write(&file, b"changed-by-external-writer-now").expect("overwrite fixture file");

    fixture
        .requests
        .send_async(RemoteSessionRequest::CheckRemoteEditSnapshot {
            edit_session_id: EditSessionId(7),
            check_id: EditCheckId(10),
            path: path.clone(),
        })
        .await
        .expect("second check request should reach actor");
    let updated_snapshot = match next_event(&fixture, "updated RemoteEditSnapshotChecked").await {
        AppEvent::RemoteEditSnapshotChecked(scoped) => scoped.payload.snapshot,
        other => panic!("expected RemoteEditSnapshotChecked, got {other:?}"),
    };

    assert_ne!(
        baseline_snapshot, updated_snapshot,
        "authoritative check must reflect the external change without a relist"
    );

    fixture.cancel.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_edit_snapshot_check_missing_file_returns_failure() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let file = server.fixture_dir.join("edit-check-missing.txt");
    std::fs::write(&file, b"to be removed").expect("write fixture file");
    std::fs::remove_file(&file).expect("remove fixture file before check");

    let fixture = spawn_actor(
        &server,
        client_key_auth(&server),
        Some(&server.host_public_key),
    );
    let _ = next_event(&fixture, "TabConnected").await;

    let path = RemotePath::new(file.display().to_string());
    fixture
        .requests
        .send_async(RemoteSessionRequest::CheckRemoteEditSnapshot {
            edit_session_id: EditSessionId(7),
            check_id: EditCheckId(9),
            path: path.clone(),
        })
        .await
        .expect("check request should reach actor");

    let event = next_event(&fixture, "RemoteEditSnapshotCheckFailed").await;
    match event {
        AppEvent::RemoteEditSnapshotCheckFailed(scoped) => {
            assert_eq!(scoped.scope.tab_id, TAB);
            assert_eq!(scoped.scope.session_id, SESSION);
            assert_eq!(scoped.scope.session_epoch, EPOCH);
            assert_eq!(scoped.payload.edit_session_id, EditSessionId(7));
            assert_eq!(scoped.payload.check_id, EditCheckId(9));
            assert_eq!(scoped.payload.path, path);
            assert!(
                scoped.payload.error.retryable,
                "a stat failure must be retryable so the local edit is preserved"
            );
        }
        other => panic!("expected RemoteEditSnapshotCheckFailed, got {other:?}"),
    }

    fixture.cancel.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn encrypted_key_without_passphrase_reports_encrypted() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let fixture = spawn_actor(
        &server,
        AuthCredential::PrivateKey {
            key_path: server.encrypted_key_path.display().to_string(),
            passphrase: None,
        },
        Some(&server.host_public_key),
    );

    let event = next_event(&fixture, "AuthFailed").await;
    match event {
        AppEvent::AuthFailed(scoped) => {
            assert_eq!(scoped.payload.reason.code, ErrorCode::AuthFailed);
        }
        other => panic!("expected AuthFailed, got {other:?}"),
    }

    fixture.cancel.cancel();
}

/// A directory that contains a FIFO — the shape of the sockets servers leave
/// behind — must still download. Treating such an entry as a regular file used
/// to block inside `open` until the client request timeout and then fail the
/// whole plan.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn runtime_directory_download_skips_special_files() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let source_root = server.fixture_dir.join("special-file-download-source");
    std::fs::create_dir_all(source_root.join("nested/deep")).expect("create download source tree");
    for index in 0..5u32 {
        let payload = vec![index as u8; 1024 + index as usize];
        std::fs::write(source_root.join(format!("file-{index:02}.bin")), payload)
            .expect("write small download source");
    }
    std::fs::write(source_root.join("nested/deep/regular.txt"), b"nested")
        .expect("write nested download source");
    let fifo = source_root.join("nested/deep/agent.sock");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo must run");
    assert!(status.success(), "mkfifo must succeed");
    let destination_root = server.fixture_dir.join("special-file-download-destination");

    let (controller, mut events) = connected_transfer_runtime(&server).await;
    start_transfer(
        &controller,
        TransferDirection::Download,
        remote_endpoint(&source_root),
        local_endpoint(&destination_root),
        ConflictPolicy::default(),
    );

    // The root directory job, `nested/`, `nested/deep/`, five files, one
    // nested file, and the FIFO.
    let expected_planned = 10usize;
    let mut planned = 0usize;
    let mut finished = 0usize;
    let mut skipped = Vec::new();
    let mut warnings = Vec::new();
    let mut plan_completed = false;
    loop {
        match next_runtime_event(&mut events, "special file download event").await {
            AppEvent::TransferPlanStarted(_) => {}
            AppEvent::TransferPlanProgress(progress) => planned += progress.child_jobs.len(),
            AppEvent::TransferPlanCompleted { .. } => plan_completed = true,
            AppEvent::TransferPlanFailed { error, .. } => {
                panic!("special file download planning failed: {error:?}")
            }
            AppEvent::TransferPlanCancelled { .. } => {
                panic!("special file download plan cancelled")
            }
            AppEvent::TransferRunning(_) | AppEvent::TransferProgress(_) => {}
            AppEvent::TransferWarning(warning) => warnings.push(warning),
            AppEvent::TransferCompleted { .. } => finished += 1,
            AppEvent::TransferSkipped { transfer_id } => {
                skipped.push(transfer_id);
                finished += 1;
            }
            AppEvent::TransferFailed(failure) => {
                panic!("special file download must not fail: {:?}", failure.error)
            }
            AppEvent::ResidualTempCreated(_) | AppEvent::ResidualTempCleared { .. } => {}
            other => panic!("unexpected special file download event: {other:?}"),
        }
        if planned > 0 && finished >= planned && plan_completed {
            break;
        }
    }

    assert_eq!(
        planned, expected_planned,
        "planner must still publish every remote entry"
    );
    assert_eq!(
        skipped.len(),
        1,
        "only the special file may be skipped: {skipped:?}"
    );
    assert_eq!(
        warnings.len(),
        1,
        "the skipped special file must report a warning: {warnings:?}"
    );
    assert_eq!(
        warnings[0].transfer_id, skipped[0],
        "the warning must belong to the skipped entry"
    );
    assert_eq!(
        warnings[0].code,
        ErrorCode::UnsupportedFileType,
        "the warning must explain the file type"
    );

    for index in 0..5u32 {
        let expected = vec![index as u8; 1024 + index as usize];
        assert_eq!(
            std::fs::read(destination_root.join(format!("file-{index:02}.bin")))
                .expect("read small result"),
            expected
        );
    }
    assert_eq!(
        std::fs::read(destination_root.join("nested/deep/regular.txt"))
            .expect("read nested result"),
        b"nested"
    );
    assert!(
        !destination_root.join("nested/deep/agent.sock").exists(),
        "the special file must not be recreated locally"
    );

    shutdown_transfer_runtime(controller);
}

#[tokio::test]
async fn remote_to_remote_relay_same_server_shared_connection_streams_tree_symlinks_and_metadata() {
    let Some(server) = SshTestServer::spawn() else {
        eprintln!("skipping test: sshd not available");
        return;
    };
    let known_hosts_path = server.fixture_dir.join("relay_same_server_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    let settings = ConnectionSettings {
        host: "127.0.0.1".to_string(),
        port: server.port,
        username: server.username.clone(),
        auth: client_key_auth(&server),
        route: macsftp_core::ResolvedConnectionRoute::Direct,
    };
    let shared_identity = ConnectionPoolIdentity::Saved(
        macsftp_core::AuthFingerprint::ssh_agent(1).with_saved_profile(ProfileId(77)),
    );
    let shared_key = macsftp_core::ConnectionKey::new(&settings, shared_identity.clone());

    for (tab_id, session_id) in [(TAB, SESSION), (SECOND_TAB, SECOND_SESSION)] {
        controller
            .client()
            .try_send(AppCommand::ConnectTab(ConnectCommand {
                tab_id,
                session_id,
                session_epoch: EPOCH,
                profile_id: ProfileId(77),
                pool_identity: shared_identity.clone(),
                settings: settings.clone(),
            }))
            .expect("connect tab");
        assert!(matches!(
            next_runtime_event(&mut events, "TabConnecting").await,
            AppEvent::TabConnecting { tab_id: id } if id == tab_id
        ));
        assert!(matches!(
            next_runtime_event(&mut events, "TabConnected").await,
            AppEvent::TabConnected(scoped) if scoped.scope.tab_id == tab_id
        ));
    }

    // Build source tree: multi-chunk file (>512 KiB) with custom mode & mtime,
    // nested file, symlink, and FIFO special file.
    let source_root = server.fixture_dir.join("relay-same-src");
    let dest_root = server.fixture_dir.join("relay-same-dst");
    std::fs::create_dir_all(source_root.join("nested/deep")).expect("create src tree");
    let large_payload: Vec<u8> = (0..(600 * 1024))
        .map(|index| ((index * 31 + 7) & 0xFF) as u8)
        .collect();
    let large_file = source_root.join("big.bin");
    std::fs::write(&large_file, &large_payload).expect("write large src file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&large_file, std::fs::Permissions::from_mode(0o751))
            .expect("set custom permissions");
    }
    let nested_file = source_root.join("nested/deep/note.txt");
    std::fs::write(&nested_file, b"nested relay payload").expect("write nested file");
    let link_path = source_root.join("nested/link.txt");
    std::os::unix::fs::symlink("deep/note.txt", &link_path).expect("create symlink");
    let fifo_path = source_root.join("nested/pipe.fifo");
    let fifo_status = std::process::Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("run mkfifo");
    assert!(fifo_status.success(), "mkfifo must succeed");

    controller
        .client()
        .try_send(AppCommand::StartTransfer(StartTransferCommand {
            tab_id: TAB,
            session_epoch: EPOCH,
            profile_id: ProfileId(77),
            remote_connection_key: Some(shared_key.clone()),
            destination_remote: Some(macsftp_core::RemoteTransferTarget {
                tab_id: SECOND_TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(77),
                connection_key: Some(shared_key.clone()),
            }),
            direction: TransferDirection::RemoteTransfer,
            sources: vec![remote_endpoint(&source_root)],
            destination: remote_endpoint(&dest_root),
            metadata_policy: macsftp_core::MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            exclude_patterns: Vec::new(),
        }))
        .expect("start same-server remote relay");

    let mut planned = 0usize;
    let mut finished = 0usize;
    let mut plan_completed = false;
    let mut skipped_warnings = Vec::new();
    let mut created_temps = Vec::new();
    let mut cleared_temps = Vec::new();
    loop {
        match next_runtime_event(&mut events, "same-server relay event").await {
            AppEvent::TransferPlanStarted(_) => {}
            AppEvent::TransferPlanProgress(progress) => planned += progress.child_jobs.len(),
            AppEvent::TransferPlanCompleted { .. } => plan_completed = true,
            AppEvent::TransferPlanFailed { error, .. } => {
                panic!("same-server relay planning failed: {error:?}")
            }
            AppEvent::TransferPlanCancelled { .. } => panic!("unexpected plan cancel"),
            AppEvent::TransferRunning(_) | AppEvent::TransferProgress(_) => {}
            AppEvent::TransferWarning(warning) => skipped_warnings.push(warning),
            AppEvent::TransferCompleted { .. } => finished += 1,
            AppEvent::TransferSkipped { .. } => finished += 1,
            AppEvent::TransferFailed(failure) => {
                panic!("same-server relay must not fail: {:?}", failure.error)
            }
            AppEvent::ResidualTempCreated(record) => created_temps.push(record),
            AppEvent::ResidualTempCleared { transfer_id, path } => {
                cleared_temps.push((transfer_id, path))
            }
            other => panic!("unexpected same-server relay event: {other:?}"),
        }
        if planned > 0 && finished >= planned && plan_completed {
            break;
        }
    }

    assert_eq!(
        std::fs::read(dest_root.join("big.bin")).expect("read relayed big.bin"),
        large_payload
    );
    assert_eq!(
        std::fs::read(dest_root.join("nested/deep/note.txt")).expect("read relayed nested file"),
        b"nested relay payload"
    );
    let relayed_link = dest_root.join("nested/link.txt");
    let link_meta = std::fs::symlink_metadata(&relayed_link).expect("stat relayed link");
    assert!(
        link_meta.file_type().is_symlink(),
        "symlink must be copied as symlink, not dereferenced"
    );
    assert_eq!(
        std::fs::read_link(&relayed_link).expect("read relayed symlink"),
        std::path::PathBuf::from("deep/note.txt")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dst_mode = std::fs::metadata(dest_root.join("big.bin"))
            .expect("stat relayed big.bin")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dst_mode, 0o751, "relay must preserve executable mode bits");
    }
    assert!(
        !dest_root.join("nested/pipe.fifo").exists(),
        "special FIFO must be skipped"
    );
    assert!(
        skipped_warnings
            .iter()
            .any(|warning| warning.code == ErrorCode::UnsupportedFileType),
        "FIFO must emit UnsupportedFileType warning: {skipped_warnings:?}"
    );
    assert!(
        !created_temps.is_empty() && created_temps.len() == cleared_temps.len(),
        "every created destination temp must be cleared: created={created_temps:?} cleared={cleared_temps:?}"
    );
    for entry in std::fs::read_dir(&dest_root).expect("read dest root") {
        let name = entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .to_string();
        assert!(
            !name.contains(".macsftp-part-"),
            "no leftover .macsftp-part-* temp files may remain: {name}"
        );
    }

    // Same-server directory copy into itself/descendant must be rejected during planning.
    controller
        .client()
        .try_send(AppCommand::StartTransfer(StartTransferCommand {
            tab_id: TAB,
            session_epoch: EPOCH,
            profile_id: ProfileId(77),
            remote_connection_key: Some(shared_key.clone()),
            destination_remote: Some(macsftp_core::RemoteTransferTarget {
                tab_id: SECOND_TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(77),
                connection_key: Some(shared_key.clone()),
            }),
            direction: TransferDirection::RemoteTransfer,
            sources: vec![remote_endpoint(&source_root)],
            destination: remote_endpoint(&source_root.join("nested/copy")),
            metadata_policy: macsftp_core::MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            exclude_patterns: Vec::new(),
        }))
        .expect("start self-descendant relay");
    loop {
        match next_runtime_event(&mut events, "self-descendant guard").await {
            AppEvent::TransferPlanStarted(_) => {}
            AppEvent::TransferPlanFailed { error, .. } => {
                assert_eq!(error.title, "Cannot Copy Folder Into Itself");
                break;
            }
            other => panic!("expected TransferPlanFailed for self-descendant copy, got {other:?}"),
        }
    }

    // Same-server single file src == dst: OverwriteAll must refuse without truncating,
    // while Ask -> KeepBoth creates `<stem> (copy).<ext>`.
    let same_file = server.fixture_dir.join("same-file-guard.txt");
    std::fs::write(&same_file, b"precious-content").expect("write same file");
    controller
        .client()
        .try_send(AppCommand::StartTransfer(StartTransferCommand {
            tab_id: TAB,
            session_epoch: EPOCH,
            profile_id: ProfileId(77),
            remote_connection_key: Some(shared_key.clone()),
            destination_remote: Some(macsftp_core::RemoteTransferTarget {
                tab_id: SECOND_TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(77),
                connection_key: Some(shared_key.clone()),
            }),
            direction: TransferDirection::RemoteTransfer,
            sources: vec![remote_endpoint(&same_file)],
            destination: remote_endpoint(&same_file),
            metadata_policy: macsftp_core::MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            exclude_patterns: Vec::new(),
        }))
        .expect("start same-file overwrite");
    loop {
        match next_runtime_event(&mut events, "same-file overwrite guard").await {
            AppEvent::TransferPlanStarted(_)
            | AppEvent::TransferPlanProgress(_)
            | AppEvent::TransferPlanCompleted { .. }
            | AppEvent::TransferPlanCancelled { .. }
            | AppEvent::TransferRunning(_) => {}
            AppEvent::TransferFailed(failure) => {
                assert_eq!(
                    failure.error.title,
                    "Source and Destination Are the Same File"
                );
                break;
            }
            other => panic!("expected TransferFailed for same-file overwrite, got {other:?}"),
        }
    }
    assert_eq!(
        std::fs::read(&same_file).expect("verify untouched same file"),
        b"precious-content"
    );

    controller
        .client()
        .try_send(AppCommand::StartTransfer(StartTransferCommand {
            tab_id: TAB,
            session_epoch: EPOCH,
            profile_id: ProfileId(77),
            remote_connection_key: Some(shared_key.clone()),
            destination_remote: Some(macsftp_core::RemoteTransferTarget {
                tab_id: SECOND_TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(77),
                connection_key: Some(shared_key.clone()),
            }),
            direction: TransferDirection::RemoteTransfer,
            sources: vec![remote_endpoint(&same_file)],
            destination: remote_endpoint(&same_file),
            metadata_policy: macsftp_core::MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::RenameAll(
                macsftp_core::RenameStrategy::AppendCopySuffix,
            ),
            exclude_patterns: Vec::new(),
        }))
        .expect("start same-file keep-both");
    loop {
        match next_runtime_event(&mut events, "same-file keep-both").await {
            AppEvent::TransferPlanStarted(_)
            | AppEvent::TransferPlanProgress(_)
            | AppEvent::TransferPlanCompleted { .. }
            | AppEvent::TransferRunning(_)
            | AppEvent::TransferProgress(_)
            | AppEvent::ResidualTempCreated(_)
            | AppEvent::ResidualTempCleared { .. } => {}
            AppEvent::TransferCompleted { .. } => break,
            other => panic!("unexpected keep-both event: {other:?}"),
        }
    }
    assert_eq!(
        std::fs::read(server.fixture_dir.join("same-file-guard (copy).txt"))
            .expect("read keep-both copy"),
        b"precious-content"
    );
    assert_eq!(
        std::fs::read(&same_file).expect("verify original untouched"),
        b"precious-content"
    );

    shutdown_transfer_runtime(controller);
}

#[tokio::test]
async fn remote_to_remote_relay_distinct_connections_handles_conflicts_and_cancel_cleanup() {
    let Some(server) = SshTestServer::spawn() else {
        eprintln!("skipping test: sshd not available");
        return;
    };
    let known_hosts_path = server.fixture_dir.join("relay_distinct_known_hosts");
    std::fs::write(
        &known_hosts_path,
        format!("[127.0.0.1]:{} {}\n", server.port, server.host_public_key),
    )
    .expect("prefill known_hosts");
    let mut controller = RuntimeController::start(
        RuntimeBridgeConfig::default(),
        HostTrustConfig::new(known_hosts_path, None),
    );
    let mut events = controller
        .take_event_receiver()
        .expect("event receiver should be available once");

    let settings = ConnectionSettings {
        host: "127.0.0.1".to_string(),
        port: server.port,
        username: server.username.clone(),
        auth: client_key_auth(&server),
        route: macsftp_core::ResolvedConnectionRoute::Direct,
    };
    let dest_key = macsftp_core::ConnectionKey::new(
        &settings,
        ConnectionPoolIdentity::Ephemeral(SECOND_SESSION),
    );

    // Two distinct physical connections (separate Ephemeral pool identities).
    for (tab_id, session_id, profile_id) in [
        (TAB, SESSION, ProfileId(1)),
        (SECOND_TAB, SECOND_SESSION, ProfileId(2)),
    ] {
        controller
            .client()
            .try_send(AppCommand::ConnectTab(ConnectCommand {
                tab_id,
                session_id,
                session_epoch: EPOCH,
                profile_id,
                pool_identity: ConnectionPoolIdentity::Ephemeral(session_id),
                settings: settings.clone(),
            }))
            .expect("connect distinct tab");
        assert!(matches!(
            next_runtime_event(&mut events, "TabConnecting").await,
            AppEvent::TabConnecting { tab_id: id } if id == tab_id
        ));
        assert!(matches!(
            next_runtime_event(&mut events, "TabConnected").await,
            AppEvent::TabConnected(scoped) if scoped.scope.tab_id == tab_id
        ));
    }

    // 1. Conflict decisions: Skip, Rename, and Overwrite(apply_to_all).
    let src_skip = server.fixture_dir.join("distinct-skip-src.txt");
    let dst_skip = server.fixture_dir.join("distinct-skip-dst.txt");
    std::fs::write(&src_skip, b"new-skip").expect("write src skip");
    std::fs::write(&dst_skip, b"old-skip").expect("write dst skip");

    let start_distinct = |src: &std::path::Path, dst: &std::path::Path, policy: ConflictPolicy| {
        controller
            .client()
            .try_send(AppCommand::StartTransfer(StartTransferCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                profile_id: ProfileId(1),
                remote_connection_key: Some(dest_key.clone()),
                destination_remote: Some(macsftp_core::RemoteTransferTarget {
                    tab_id: SECOND_TAB,
                    session_epoch: EPOCH,
                    profile_id: ProfileId(2),
                    connection_key: Some(dest_key.clone()),
                }),
                direction: TransferDirection::RemoteTransfer,
                sources: vec![remote_endpoint(src)],
                destination: remote_endpoint(dst),
                metadata_policy: macsftp_core::MetadataPolicy::default(),
                conflict_policy: policy,
                exclude_patterns: Vec::new(),
            }))
            .expect("send distinct relay");
    };

    // Skip
    start_distinct(&src_skip, &dst_skip, ConflictPolicy::Ask);
    loop {
        match next_runtime_event(&mut events, "skip conflict").await {
            AppEvent::TransferConflict(prompt) => {
                controller
                    .client()
                    .try_send(AppCommand::ResolveTransferConflict(
                        ConflictDecisionCommand {
                            request_id: prompt.request_id,
                            plan_id: prompt.plan_id,
                            decision: ConflictDecision::Skip {
                                apply_to_all: false,
                            },
                        },
                    ))
                    .expect("send skip");
            }
            AppEvent::TransferSkipped { .. } => break,
            AppEvent::TransferPlanStarted(_)
            | AppEvent::TransferPlanProgress(_)
            | AppEvent::TransferPlanCompleted { .. } => {}
            other => panic!("unexpected skip event: {other:?}"),
        }
    }
    assert_eq!(
        std::fs::read(&dst_skip).expect("read untouched dst"),
        b"old-skip"
    );

    // Rename
    start_distinct(&src_skip, &dst_skip, ConflictPolicy::Ask);
    loop {
        match next_runtime_event(&mut events, "rename conflict").await {
            AppEvent::TransferConflict(prompt) => {
                controller
                    .client()
                    .try_send(AppCommand::ResolveTransferConflict(
                        ConflictDecisionCommand {
                            request_id: prompt.request_id,
                            plan_id: prompt.plan_id,
                            decision: ConflictDecision::Rename {
                                new_name: "distinct-renamed.txt".to_string(),
                                apply_to_all: false,
                            },
                        },
                    ))
                    .expect("send rename");
            }
            AppEvent::TransferCompleted { .. } => break,
            AppEvent::TransferPlanStarted(_)
            | AppEvent::TransferPlanProgress(_)
            | AppEvent::TransferPlanCompleted { .. }
            | AppEvent::TransferRunning(_)
            | AppEvent::TransferProgress(_)
            | AppEvent::ResidualTempCreated(_)
            | AppEvent::ResidualTempCleared { .. } => {}
            other => panic!("unexpected rename event: {other:?}"),
        }
    }
    assert_eq!(
        std::fs::read(server.fixture_dir.join("distinct-renamed.txt")).expect("read renamed dst"),
        b"new-skip"
    );

    // Directory conflict with Overwrite + apply_to_all: true
    let src_dir = server.fixture_dir.join("distinct-ov-src");
    let dst_dir = server.fixture_dir.join("distinct-ov-dst");
    std::fs::create_dir_all(&src_dir).expect("mkdir src_dir");
    std::fs::create_dir_all(&dst_dir).expect("mkdir dst_dir");
    std::fs::write(src_dir.join("a.txt"), b"new-a").expect("write src a");
    std::fs::write(src_dir.join("b.txt"), b"new-b").expect("write src b");
    std::fs::write(dst_dir.join("a.txt"), b"old-a").expect("write dst a");
    std::fs::write(dst_dir.join("b.txt"), b"old-b").expect("write dst b");

    start_distinct(&src_dir, &dst_dir, ConflictPolicy::Ask);
    let mut planned = 0usize;
    let mut completed = 0usize;
    let mut plan_completed = false;
    let mut prompt_count = 0usize;
    loop {
        match next_runtime_event(&mut events, "overwrite apply_to_all").await {
            AppEvent::TransferPlanStarted(_) => {}
            AppEvent::TransferPlanProgress(progress) => planned += progress.child_jobs.len(),
            AppEvent::TransferPlanCompleted { .. } => plan_completed = true,
            AppEvent::TransferConflict(prompt) => {
                prompt_count += 1;
                controller
                    .client()
                    .try_send(AppCommand::ResolveTransferConflict(
                        ConflictDecisionCommand {
                            request_id: prompt.request_id,
                            plan_id: prompt.plan_id,
                            decision: ConflictDecision::Overwrite { apply_to_all: true },
                        },
                    ))
                    .expect("send overwrite all");
            }
            AppEvent::TransferCompleted { .. } => completed += 1,
            AppEvent::TransferRunning(_)
            | AppEvent::TransferProgress(_)
            | AppEvent::ResidualTempCreated(_)
            | AppEvent::ResidualTempCleared { .. } => {}
            other => panic!("unexpected overwrite all event: {other:?}"),
        }
        if planned > 0 && completed >= planned && plan_completed {
            break;
        }
    }
    assert!(
        prompt_count >= 1,
        "at least one conflict prompt should fire before apply_to_all takes over"
    );
    assert_eq!(
        std::fs::read(dst_dir.join("a.txt")).expect("read a"),
        b"new-a"
    );
    assert_eq!(
        std::fs::read(dst_dir.join("b.txt")).expect("read b"),
        b"new-b"
    );

    // 2. Mid-flight cancellation cleans up destination `.macsftp-part-*` temp file.
    let cancel_src = server.fixture_dir.join("distinct-cancel-src.bin");
    let cancel_dst = server.fixture_dir.join("distinct-cancel-dst.bin");
    std::fs::write(&cancel_src, vec![0xA5u8; 8 * 1024 * 1024]).expect("write 8 MiB cancel src");
    start_distinct(&cancel_src, &cancel_dst, ConflictPolicy::OverwriteAll);
    let mut cancel_sent = false;
    let mut temp_path: Option<String> = None;
    let mut temp_cleared = false;
    loop {
        match next_runtime_event(&mut events, "cancel relay").await {
            AppEvent::TransferPlanStarted(_)
            | AppEvent::TransferPlanProgress(_)
            | AppEvent::TransferPlanCompleted { .. }
            | AppEvent::TransferPlanCancelled { .. }
            | AppEvent::TransferRunning(_) => {}
            AppEvent::ResidualTempCreated(record) => {
                temp_path = Some(record.path);
                if !cancel_sent {
                    cancel_sent = true;
                    controller
                        .client()
                        .try_send(AppCommand::CancelTransfer {
                            transfer_id: record.transfer_id,
                            plan_id: None,
                        })
                        .expect("send cancel");
                }
            }
            AppEvent::TransferProgress(progress) => {
                if !cancel_sent {
                    cancel_sent = true;
                    controller
                        .client()
                        .try_send(AppCommand::CancelTransfer {
                            transfer_id: progress.transfer_id,
                            plan_id: None,
                        })
                        .expect("send cancel");
                }
            }
            AppEvent::ResidualTempCleared { .. } => {
                temp_cleared = true;
            }
            AppEvent::TransferSkipped { .. } | AppEvent::TransferCompleted { .. } => break,
            AppEvent::TransferFailed(failure) => {
                panic!("cancelled relay must not fail: {:?}", failure.error)
            }
            other => panic!("unexpected cancel relay event: {other:?}"),
        }
    }
    assert!(cancel_sent, "cancel command must have been dispatched");
    if let Some(temp) = temp_path {
        assert!(
            !std::path::Path::new(&temp).exists(),
            "destination temp file must be removed after cancel/finish: {temp}"
        );
        assert!(temp_cleared, "ResidualTempCleared must be emitted");
    }

    shutdown_transfer_runtime(controller);
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_remote_chmod_handles_single_recursive_symlinks_and_root_guard() {
    use std::os::unix::fs::PermissionsExt as _;

    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let (controller, mut events) = connected_transfer_runtime(&server).await;

    let chmod_root = server.fixture_dir.join("chmod-tree");
    let sub_dir = chmod_root.join("nested");
    let outside_dir = server.fixture_dir.join("chmod-outside");
    std::fs::create_dir_all(&sub_dir).expect("create nested dir");
    std::fs::create_dir_all(&outside_dir).expect("create outside dir");

    let single_file = chmod_root.join("run.sh");
    let nested_file = sub_dir.join("config.toml");
    let outside_file = outside_dir.join("keep.txt");
    let escape_link = sub_dir.join("escape-link");
    std::fs::write(&single_file, b"#!/bin/sh\n").expect("write single");
    std::fs::write(&nested_file, b"k = 1\n").expect("write nested");
    std::fs::write(&outside_file, b"keep").expect("write outside");
    std::fs::set_permissions(&single_file, std::fs::Permissions::from_mode(0o644))
        .expect("init single 0644");
    std::fs::set_permissions(&outside_file, std::fs::Permissions::from_mode(0o600))
        .expect("init outside 0600");
    std::os::unix::fs::symlink(&outside_file, &escape_link).expect("create symlink");

    // 1. Single-file remote chmod updates permissions and reloads parent directory.
    controller
        .client()
        .try_send(AppCommand::Fs(macsftp_core::FsCommand {
            scope: macsftp_core::FsScope::Remote {
                tab_id: TAB,
                session_epoch: EPOCH,
            },
            op: macsftp_core::FsOp::SetPermissions {
                entries: vec![macsftp_core::FsEntryRef {
                    path: macsftp_core::FsPath::Remote(RemotePath::new(
                        single_file.display().to_string(),
                    )),
                    is_dir: false,
                }],
                mode: 0o755,
                recursive: false,
            },
        }))
        .expect("send single chmod");
    assert!(matches!(
        next_runtime_event(&mut events, "RemoteDirLoading after single chmod").await,
        AppEvent::RemoteDirLoading(scoped) if scoped.scope.tab_id == TAB
    ));
    match next_runtime_event(&mut events, "RemoteDirLoaded after single chmod").await {
        AppEvent::RemoteDirLoaded(scoped) => {
            assert_eq!(scoped.scope.tab_id, TAB);
        }
        other => panic!("expected RemoteDirLoaded after single chmod, got {other:?}"),
    }
    assert_eq!(
        std::fs::metadata(&single_file)
            .expect("stat single")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );

    // 2. Recursive remote chmod updates nested directory & file, skipping symlink target.
    controller
        .client()
        .try_send(AppCommand::Fs(macsftp_core::FsCommand {
            scope: macsftp_core::FsScope::Remote {
                tab_id: TAB,
                session_epoch: EPOCH,
            },
            op: macsftp_core::FsOp::SetPermissions {
                entries: vec![macsftp_core::FsEntryRef {
                    path: macsftp_core::FsPath::Remote(RemotePath::new(
                        sub_dir.display().to_string(),
                    )),
                    is_dir: true,
                }],
                mode: 0o750,
                recursive: true,
            },
        }))
        .expect("send recursive chmod");
    assert!(matches!(
        next_runtime_event(&mut events, "RemoteDirLoading after recursive chmod").await,
        AppEvent::RemoteDirLoading(scoped) if scoped.scope.tab_id == TAB
    ));
    match next_runtime_event(&mut events, "RemoteDirLoaded after recursive chmod").await {
        AppEvent::RemoteDirLoaded(scoped) => {
            assert_eq!(scoped.scope.tab_id, TAB);
        }
        other => panic!("expected RemoteDirLoaded after recursive chmod, got {other:?}"),
    }
    assert_eq!(
        std::fs::metadata(&nested_file)
            .expect("stat nested")
            .permissions()
            .mode()
            & 0o777,
        0o750
    );
    assert_eq!(
        std::fs::metadata(&sub_dir)
            .expect("stat sub_dir")
            .permissions()
            .mode()
            & 0o777,
        0o750
    );
    assert_eq!(
        std::fs::metadata(&outside_file)
            .expect("stat outside")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "recursive remote chmod must never follow symlinks"
    );

    // 3. Root `/` is rejected with FsOperationFailed.
    controller
        .client()
        .try_send(AppCommand::Fs(macsftp_core::FsCommand {
            scope: macsftp_core::FsScope::Remote {
                tab_id: TAB,
                session_epoch: EPOCH,
            },
            op: macsftp_core::FsOp::SetPermissions {
                entries: vec![macsftp_core::FsEntryRef {
                    path: macsftp_core::FsPath::Remote(RemotePath::new("/")),
                    is_dir: true,
                }],
                mode: 0o755,
                recursive: true,
            },
        }))
        .expect("send root chmod");
    match next_runtime_event(&mut events, "FsOperationFailed for root chmod").await {
        AppEvent::FsOperationFailed { failure, .. } => {
            assert_eq!(failure.title, "Invalid remote path");
        }
        other => panic!("expected FsOperationFailed for root chmod, got {other:?}"),
    }

    let _ = std::fs::set_permissions(&sub_dir, std::fs::Permissions::from_mode(0o700));
    shutdown_transfer_runtime(controller);
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_remote_directory_search_matches_skips_symlink_loops_truncates_and_cancels() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let (controller, mut events) = connected_transfer_runtime(&server).await;

    let search_root = server.fixture_dir.join("search-tree");
    std::fs::create_dir_all(search_root.join("app/logs")).expect("create app/logs");
    std::fs::create_dir_all(search_root.join(".secret")).expect("create .secret");
    std::fs::write(search_root.join("root.log"), b"root").expect("write root.log");
    std::fs::write(search_root.join("app/logs/Error.LOG"), b"err").expect("write Error.LOG");
    std::fs::write(search_root.join(".secret/hidden.log"), b"hid").expect("write hidden.log");
    // Symlink cycle back to root must be skipped without looping.
    std::os::unix::fs::symlink(&search_root, search_root.join("app/cycle-link"))
        .expect("create symlink cycle");

    // 1. Case-insensitive wildcard search excluding hidden directories.
    let first_id = macsftp_core::DirectorySearchId(1);
    controller
        .client()
        .try_send(AppCommand::SearchRemoteDir(
            macsftp_core::SearchRemoteDirCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                search_id: first_id,
                root: RemotePath::new(search_root.display().to_string()),
                pattern: "*.log".to_string(),
                case_sensitive: false,
                include_hidden: false,
                max_depth: 8,
                max_results: 50,
                max_dirs: 200,
            },
        ))
        .expect("send first remote search");

    let mut hits = Vec::new();
    let summary = loop {
        match next_runtime_event(&mut events, "first remote search event").await {
            AppEvent::RemoteSearchBatch(scoped) => {
                assert_eq!(scoped.scope.tab_id, TAB);
                assert_eq!(scoped.payload.search_id, first_id);
                hits.extend(scoped.payload.hits);
            }
            AppEvent::RemoteSearchCompleted(scoped) => {
                assert_eq!(scoped.payload.search_id, first_id);
                break scoped.payload;
            }
            other => panic!("unexpected event during first remote search: {other:?}"),
        }
    };
    let mut matched_pairs: Vec<(String, String)> = hits
        .iter()
        .map(|hit| (hit.entry.name.clone(), hit.relative_parent.clone()))
        .collect();
    matched_pairs.sort();
    assert_eq!(
        matched_pairs,
        vec![
            ("Error.LOG".to_string(), "app/logs".to_string()),
            ("root.log".to_string(), String::new()),
        ]
    );
    assert_eq!(summary.matched_count, 2);
    assert!(!summary.truncated);

    // 2. Include hidden + case-sensitive + max_results=1 truncation.
    let second_id = macsftp_core::DirectorySearchId(2);
    controller
        .client()
        .try_send(AppCommand::SearchRemoteDir(
            macsftp_core::SearchRemoteDirCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                search_id: second_id,
                root: RemotePath::new(search_root.display().to_string()),
                pattern: "*.log".to_string(),
                case_sensitive: true,
                include_hidden: true,
                max_depth: 8,
                max_results: 1,
                max_dirs: 200,
            },
        ))
        .expect("send second remote search");

    let mut second_hits = Vec::new();
    let second_summary = loop {
        match next_runtime_event(&mut events, "second remote search event").await {
            AppEvent::RemoteSearchBatch(scoped) => {
                assert_eq!(scoped.payload.search_id, second_id);
                second_hits.extend(scoped.payload.hits);
            }
            AppEvent::RemoteSearchCompleted(scoped) => {
                assert_eq!(scoped.payload.search_id, second_id);
                break scoped.payload;
            }
            other => panic!("unexpected event during second remote search: {other:?}"),
        }
    };
    assert_eq!(second_hits.len(), 1);
    assert!(second_summary.truncated);

    // 3. CancelRemoteSearch aborts cleanly and browsing remains responsive.
    let third_id = macsftp_core::DirectorySearchId(3);
    controller
        .client()
        .try_send(AppCommand::SearchRemoteDir(
            macsftp_core::SearchRemoteDirCommand {
                tab_id: TAB,
                session_epoch: EPOCH,
                search_id: third_id,
                root: RemotePath::new(search_root.display().to_string()),
                pattern: "*".to_string(),
                case_sensitive: false,
                include_hidden: true,
                max_depth: 8,
                max_results: 50,
                max_dirs: 200,
            },
        ))
        .expect("send third remote search");
    controller
        .client()
        .try_send(AppCommand::CancelRemoteSearch {
            tab_id: TAB,
            search_id: third_id,
        })
        .expect("send cancel remote search");

    // Verify main browsing actor still responds immediately with ReadRemoteDir.
    controller
        .client()
        .try_send(AppCommand::ReadRemoteDir {
            tab_id: TAB,
            path: RemotePath::new(search_root.display().to_string()),
        })
        .expect("send ReadRemoteDir after search");
    loop {
        match next_runtime_event(&mut events, "ReadRemoteDir after search").await {
            AppEvent::RemoteSearchBatch(_) | AppEvent::RemoteSearchCompleted(_) => continue,
            AppEvent::RemoteDirLoading(_) => continue,
            AppEvent::RemoteDirLoaded(scoped) => {
                assert_eq!(scoped.scope.tab_id, TAB);
                break;
            }
            other => panic!("unexpected event waiting for ReadRemoteDir: {other:?}"),
        }
    }

    shutdown_transfer_runtime(controller);
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_transfer_pause_resume_checkpoint_and_bandwidth_limit() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let (controller, mut events) = connected_transfer_runtime(&server).await;

    // 1. Download with tight bandwidth limit -> pause mid-flight -> retain part ->
    //    raise limit live -> resume -> verify 100% byte-identical file.
    let payload: Vec<u8> = (0..(768 * 1024)).map(|i| ((i * 31) % 251) as u8).collect();
    let remote_source = server.fixture_dir.join("pause-download-src.bin");
    let local_dest = server.fixture_dir.join("pause-download-dst.bin");
    std::fs::write(&remote_source, &payload).expect("write remote source");

    controller
        .client()
        .try_send(AppCommand::SetTransferBandwidthLimits(
            macsftp_core::TransferBandwidthLimits {
                upload_bytes_per_sec: None,
                download_bytes_per_sec: Some(128 * 1024),
            },
        ))
        .expect("set download limit");

    start_transfer(
        &controller,
        TransferDirection::Download,
        remote_endpoint(&remote_source),
        local_endpoint(&local_dest),
        ConflictPolicy::OverwriteAll,
    );

    let mut plan_id = None;
    let mut part_path: Option<String> = None;
    let mut pause_sent = false;
    let mut saw_plan_paused = false;
    let mut saw_job_paused = false;
    loop {
        match next_runtime_event(&mut events, "pause download event").await {
            AppEvent::TransferPlanStarted(snapshot) => {
                plan_id = Some(snapshot.plan.id);
            }
            AppEvent::ResidualTempCreated(record) => {
                part_path = Some(record.path);
            }
            AppEvent::TransferProgress(progress) => {
                if !pause_sent
                    && progress.bytes_done > 0
                    && let Some(pid) = plan_id
                {
                    pause_sent = true;
                    controller
                        .client()
                        .try_send(AppCommand::PauseTransferPlan { plan_id: pid })
                        .expect("send PauseTransferPlan");
                }
            }
            AppEvent::TransferPlanPaused { plan_id: pid } => {
                assert_eq!(Some(pid), plan_id);
                saw_plan_paused = true;
                if saw_job_paused {
                    break;
                }
            }
            AppEvent::TransferPaused { .. } => {
                saw_job_paused = true;
                if saw_plan_paused {
                    break;
                }
            }
            AppEvent::TransferPlanProgress(_)
            | AppEvent::TransferPlanCompleted { .. }
            | AppEvent::TransferRunning(_) => {}
            AppEvent::TransferCompleted { .. } => {
                // If localhost finished before pause landed, at least verify integrity.
                break;
            }
            other => panic!("unexpected event while pausing download: {other:?}"),
        }
    }

    if saw_plan_paused {
        let pid = plan_id.expect("plan_id recorded");
        if let Some(part) = &part_path {
            assert!(
                std::path::Path::new(part).exists(),
                "paused download must retain its .macsftp-part-* file: {part}"
            );
        }

        // Remove bandwidth cap live and resume the paused plan.
        controller
            .client()
            .try_send(AppCommand::SetTransferBandwidthLimits(
                macsftp_core::TransferBandwidthLimits::default(),
            ))
            .expect("clear bandwidth limit");
        controller
            .client()
            .try_send(AppCommand::ResumeTransferPlan { plan_id: pid })
            .expect("send ResumeTransferPlan");

        let mut saw_resumed = false;
        loop {
            match next_runtime_event(&mut events, "resume download event").await {
                AppEvent::TransferPlanResumed {
                    plan_id: resumed_id,
                } => {
                    assert_eq!(resumed_id, pid);
                    saw_resumed = true;
                }
                AppEvent::TransferCompleted { .. } => break,
                AppEvent::TransferRunning(_)
                | AppEvent::TransferProgress(_)
                | AppEvent::ResidualTempCreated(_)
                | AppEvent::ResidualTempCleared { .. } => {}
                other => panic!("unexpected event while resuming download: {other:?}"),
            }
        }
        assert!(saw_resumed, "TransferPlanResumed must be emitted");
    }

    let downloaded = std::fs::read(&local_dest).expect("read downloaded file");
    assert_eq!(
        downloaded, payload,
        "resumed download must be byte-identical to source"
    );

    // 2. Pause then cancel cleans up the retained .macsftp-part-* file.
    let cancel_dest = server.fixture_dir.join("pause-cancel-dst.bin");
    controller
        .client()
        .try_send(AppCommand::SetTransferBandwidthLimits(
            macsftp_core::TransferBandwidthLimits {
                upload_bytes_per_sec: None,
                download_bytes_per_sec: Some(64 * 1024),
            },
        ))
        .expect("set download limit for cancel test");

    start_transfer(
        &controller,
        TransferDirection::Download,
        remote_endpoint(&remote_source),
        local_endpoint(&cancel_dest),
        ConflictPolicy::OverwriteAll,
    );

    let mut plan2_id = None;
    let mut job2_id = None;
    let mut part2_path: Option<String> = None;
    let mut pause2_sent = false;
    let mut saw_plan2_paused = false;
    let mut saw_job2_paused = false;
    loop {
        match next_runtime_event(&mut events, "pause-then-cancel event").await {
            AppEvent::TransferPlanStarted(snapshot) => {
                plan2_id = Some(snapshot.plan.id);
            }
            AppEvent::TransferPlanProgress(progress) => {
                if let Some(first) = progress.child_jobs.first() {
                    job2_id = Some(first.id);
                }
            }
            AppEvent::ResidualTempCreated(record) => {
                part2_path = Some(record.path);
                if !pause2_sent && let Some(pid) = plan2_id {
                    pause2_sent = true;
                    controller
                        .client()
                        .try_send(AppCommand::PauseTransferPlan { plan_id: pid })
                        .expect("pause plan 2");
                }
            }
            AppEvent::TransferPlanPaused { .. } => {
                saw_plan2_paused = true;
                if saw_job2_paused {
                    break;
                }
            }
            AppEvent::TransferPaused { .. } => {
                saw_job2_paused = true;
                if saw_plan2_paused {
                    break;
                }
            }
            AppEvent::TransferPlanCompleted { .. }
            | AppEvent::TransferRunning(_)
            | AppEvent::TransferProgress(_) => {}
            AppEvent::TransferCompleted { .. } => break,
            other => panic!("unexpected event during pause-then-cancel: {other:?}"),
        }
    }

    if saw_plan2_paused && let (Some(pid), Some(tid)) = (plan2_id, job2_id) {
        controller
            .client()
            .try_send(AppCommand::CancelTransfer {
                transfer_id: tid,
                plan_id: Some(pid),
            })
            .expect("cancel paused plan");
        let mut saw_cancelled = false;
        let mut saw_cleared = part2_path.is_none();
        loop {
            match next_runtime_event(&mut events, "cancel paused plan event").await {
                AppEvent::TransferPlanCancelled {
                    plan_id: cancelled_id,
                } => {
                    assert_eq!(cancelled_id, pid);
                    saw_cancelled = true;
                }
                AppEvent::ResidualTempCleared { path, .. } => {
                    if part2_path.as_deref() == Some(path.as_str()) {
                        saw_cleared = true;
                    }
                }
                AppEvent::TransferSkipped { .. } => {}
                other => panic!("unexpected event cancelling paused plan: {other:?}"),
            }
            if saw_cancelled && saw_cleared {
                break;
            }
        }
        if let Some(part) = &part2_path {
            assert!(
                !std::path::Path::new(part).exists(),
                "cancelling a paused plan must delete its retained .macsftp-part-* file: {part}"
            );
        }
    }

    shutdown_transfer_runtime(controller);
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_remote_download_applies_exclude_patterns_and_prunes_dirs() {
    let Some(server) = SshTestServer::spawn() else {
        return;
    };
    let (controller, mut events) = connected_transfer_runtime(&server).await;

    let remote_root = server.fixture_dir.join("exclude-remote-src");
    std::fs::create_dir_all(remote_root.join("keep")).expect("create keep dir");
    std::fs::create_dir_all(remote_root.join("node_modules/pkg")).expect("create node_modules");
    std::fs::write(remote_root.join("index.js"), b"ok").expect("write index.js");
    std::fs::write(remote_root.join("keep/app.log"), b"skip").expect("write app.log");
    std::fs::write(remote_root.join("keep/ok.txt"), b"keep").expect("write ok.txt");
    std::fs::write(remote_root.join("node_modules/pkg/dep.js"), b"skip").expect("write dep.js");

    let local_dest = server.fixture_dir.join("exclude-local-dst");
    std::fs::create_dir_all(&local_dest).expect("create local dest");
    let copied_root = local_dest.join("exclude-remote-src");

    controller
        .client()
        .try_send(AppCommand::StartTransfer(StartTransferCommand {
            tab_id: TAB,
            session_epoch: EPOCH,
            profile_id: ProfileId(1),
            remote_connection_key: None,
            destination_remote: None,
            direction: TransferDirection::Download,
            sources: vec![remote_endpoint(&remote_root)],
            destination: local_endpoint(&copied_root),
            metadata_policy: macsftp_core::MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            exclude_patterns: vec!["node_modules/".to_string(), "*.log".to_string()],
        }))
        .expect("send excluded download");

    let mut child_ids = std::collections::HashSet::new();
    let mut completed_ids = std::collections::HashSet::new();
    let mut planning_done = false;
    loop {
        match next_runtime_event(&mut events, "excluded download event").await {
            AppEvent::TransferPlanProgress(progress) => {
                for job in progress.child_jobs {
                    child_ids.insert(job.id);
                }
            }
            AppEvent::TransferPlanCompleted { .. } => {
                planning_done = true;
            }
            AppEvent::TransferCompleted { transfer_id } => {
                completed_ids.insert(transfer_id);
            }
            AppEvent::TransferPlanStarted(_)
            | AppEvent::TransferRunning(_)
            | AppEvent::TransferProgress(_)
            | AppEvent::ResidualTempCreated(_)
            | AppEvent::ResidualTempCleared { .. } => {}
            other => panic!("unexpected event during excluded download: {other:?}"),
        }
        if planning_done && !child_ids.is_empty() && completed_ids.len() == child_ids.len() {
            break;
        }
    }

    assert!(copied_root.join("index.js").exists());
    assert!(copied_root.join("keep/ok.txt").exists());
    assert!(!copied_root.join("keep/app.log").exists());
    assert!(!copied_root.join("node_modules").exists());

    shutdown_transfer_runtime(controller);
}
