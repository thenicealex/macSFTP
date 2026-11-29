use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use macsftp_core::{
    AppCommand, AppEvent, AuthFingerprint, ConflictPolicy, ConnectCommand, ConnectionPoolIdentity,
    ConnectionSettings, FsCommand, FsEntryRef, FsOp, FsPath, FsScope, LocalPath, MetadataPolicy,
    ProfileId, RemotePath, RuntimeBridgeConfig, SessionId, StartTransferCommand, TabId,
    TransferDirection, TransferEndpoint,
};
use macsftp_sftp::{EventReceiver, HostTrustConfig, RuntimeClient, RuntimeController};
use macsftp_storage::ProfileStore;

async fn next_event(rx: &mut EventReceiver, timeout: Duration) -> Option<AppEvent> {
    tokio::time::timeout(timeout, rx.recv()).await.ok().flatten()
}

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8).wrapping_mul(31))
        .collect()
}

async fn verify_profile(profile_id: ProfileId, expected_name: &str) -> Result<(), String> {
    let home = std::env::var("HOME").map_err(|e| format!("HOME not set: {e}"))?;
    let app_support = PathBuf::from(&home).join("Library/Application Support/macSFTP");
    let profiles_path = LocalPath::new(app_support.join("profiles.json").display().to_string());

    let store = ProfileStore::open(profiles_path)
        .map_err(|e| format!("failed to open profiles.json: {e}"))?;
    let profile = store
        .find_profile(profile_id)
        .ok_or_else(|| format!("profile {profile_id:?} not found"))?
        .clone();
    if profile.name != expected_name {
        return Err(format!(
            "profile {profile_id:?} name mismatch: expected {expected_name}, got {}",
            profile.name
        ));
    }

    let settings = store
        .load_connection_settings(profile.id)
        .map_err(|e| format!("failed to load connection settings for {}: {e}", profile.name))?;
    let auth_fingerprint = store
        .auth_fingerprint(profile.id)
        .ok_or_else(|| format!("missing auth_fingerprint for {}", profile.name))?;

    let remote_base = profile
        .default_remote_path
        .as_ref()
        .map(|p| p.as_str().trim_end_matches('/').to_string())
        .unwrap_or_else(|| "/tmp".to_string());

    println!(
        "\n=== Verifying [{}] ({}:{}, user={}, base={}) ===",
        profile.name, settings.host, settings.port, settings.username, remote_base
    );

    let user_kh = PathBuf::from(&home).join(".ssh/known_hosts");
    let trust_config = HostTrustConfig::new(
        app_support.join("known_hosts"),
        user_kh.exists().then_some(user_kh),
    );

    let mut controller = RuntimeController::start(RuntimeBridgeConfig::default(), trust_config);
    let client = controller.client();
    let mut events = controller
        .take_event_receiver()
        .ok_or_else(|| "missing event receiver".to_string())?;

    let tab_id = TabId(profile.id.0);
    let session_id = SessionId(profile.id.0);
    let session_epoch = 1u64;

    let result = verify_profile_inner(
        &profile.name,
        profile.id,
        tab_id,
        session_id,
        session_epoch,
        auth_fingerprint,
        settings,
        &remote_base,
        &client,
        &mut events,
    )
    .await;

    let _ = std::thread::spawn(move || controller.shutdown()).join();
    result
}

#[allow(clippy::too_many_arguments)]
async fn verify_profile_inner(
    profile_name: &str,
    profile_id: ProfileId,
    tab_id: TabId,
    session_id: SessionId,
    session_epoch: u64,
    auth_fingerprint: AuthFingerprint,
    settings: ConnectionSettings,
    remote_base: &str,
    client: &RuntimeClient,
    events: &mut EventReceiver,
) -> Result<(), String> {
    client
        .try_send(AppCommand::ConnectTab(ConnectCommand {
            tab_id,
            session_id,
            session_epoch,
            profile_id,
            pool_identity: ConnectionPoolIdentity::Saved(auth_fingerprint),
            settings,
        }))
        .map_err(|e| format!("send ConnectTab failed: {e:?}"))?;

    let connect_start = Instant::now();
    loop {
        let Some(ev) = next_event(events, Duration::from_secs(25)).await else {
            return Err(format!("[{profile_name}] timeout waiting for TabConnected"));
        };
        match ev {
            AppEvent::TabConnecting { .. } => {}
            AppEvent::TabConnected(scoped) => {
                println!(
                    "[{profile_name}] Connected in {:?} (remote_root={})",
                    connect_start.elapsed(),
                    scoped.payload.remote_root.as_str()
                );
                break;
            }
            AppEvent::HostKeyUnknown(p) => {
                return Err(format!("[{profile_name}] HostKeyUnknown: {p:?}"));
            }
            AppEvent::HostKeyMismatch(m) => {
                return Err(format!(
                    "[{profile_name}] HostKeyMismatch: {} (expected={:?}, actual={})",
                    m.host, m.expected_fingerprint_sha256, m.actual_fingerprint_sha256
                ));
            }
            AppEvent::AuthFailed(f) => {
                return Err(format!("[{profile_name}] AuthFailed: {:?}", f.payload));
            }
            AppEvent::KeyboardInteractivePrompt(p) => {
                return Err(format!(
                    "[{profile_name}] KeyboardInteractivePrompt unexpected: {:?}",
                    p.prompts
                ));
            }
            AppEvent::TabDisconnected(d) => {
                return Err(format!("[{profile_name}] TabDisconnected: {:?}", d.payload));
            }
            _ => {}
        }
    }

    client
        .try_send(AppCommand::ReadRemoteDir {
            tab_id,
            path: RemotePath::new(remote_base.to_string()),
        })
        .map_err(|e| format!("send ReadRemoteDir failed: {e:?}"))?;

    loop {
        let Some(ev) = next_event(events, Duration::from_secs(15)).await else {
            return Err(format!("[{profile_name}] timeout waiting for RemoteDirLoaded"));
        };
        match ev {
            AppEvent::RemoteDirLoading(_) => {}
            AppEvent::RemoteDirLoaded(snap) => {
                println!(
                    "[{profile_name}] RemoteDirLoaded {} ({} entries)",
                    snap.payload.path.as_str(),
                    snap.payload.entries.len()
                );
                break;
            }
            AppEvent::RemoteOperationFailed(err) => {
                return Err(format!(
                    "[{profile_name}] RemoteOperationFailed on ReadRemoteDir: {:?}",
                    err.payload
                ));
            }
            _ => {}
        }
    }

    let pid = std::process::id();
    let local_tmp = std::env::temp_dir().join(format!("macsftp-verify-{profile_name}-{pid}"));
    let _ = std::fs::remove_dir_all(&local_tmp);
    std::fs::create_dir_all(&local_tmp).map_err(|e| format!("mkdir local_tmp failed: {e}"))?;

    let file_name = format!(".macsftp-verify-file-{pid}.bin");
    let local_upload_file = local_tmp.join(&file_name);
    let payload = deterministic_bytes(512 * 1024, 0x5A);
    std::fs::write(&local_upload_file, &payload).map_err(|e| format!("write local file: {e}"))?;
    let remote_file_path = format!("{remote_base}/{file_name}");

    let t0 = Instant::now();
    client
        .try_send(AppCommand::StartTransfer(StartTransferCommand {
            tab_id,
            session_epoch,
            profile_id,
            direction: TransferDirection::Upload,
            sources: vec![TransferEndpoint::Local(LocalPath::new(
                local_upload_file.display().to_string(),
            ))],
            destination: TransferEndpoint::Remote(RemotePath::new(remote_file_path.clone())),
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
        }))
        .map_err(|e| format!("send single upload failed: {e:?}"))?;

    wait_transfer_plan(profile_name, "single-file upload", events).await?;
    println!(
        "[{profile_name}] Single file upload (512 KiB) succeeded in {:?}",
        t0.elapsed()
    );

    let local_download_dir = local_tmp.join("dl-single");
    std::fs::create_dir_all(&local_download_dir).map_err(|e| format!("mkdir dl-single: {e}"))?;
    let local_downloaded_file = local_download_dir.join(&file_name);

    let t0 = Instant::now();
    client
        .try_send(AppCommand::StartTransfer(StartTransferCommand {
            tab_id,
            session_epoch,
            profile_id,
            direction: TransferDirection::Download,
            sources: vec![TransferEndpoint::Remote(RemotePath::new(
                remote_file_path.clone(),
            ))],
            destination: TransferEndpoint::Local(LocalPath::new(
                local_downloaded_file.display().to_string(),
            )),
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
        }))
        .map_err(|e| format!("send single download failed: {e:?}"))?;

    wait_transfer_plan(profile_name, "single-file download", events).await?;
    let downloaded_bytes = std::fs::read(&local_downloaded_file)
        .map_err(|e| format!("read downloaded file: {e}"))?;
    if downloaded_bytes != payload {
        return Err(format!(
            "[{profile_name}] single-file download byte mismatch! expected {} bytes, got {} bytes",
            payload.len(),
            downloaded_bytes.len()
        ));
    }
    println!(
        "[{profile_name}] Single file download (512 KiB) & byte verification succeeded in {:?}",
        t0.elapsed()
    );

    let dir_name = format!(".macsftp-verify-dir-{pid}");
    let local_upload_dir = local_tmp.join(&dir_name);
    let local_upload_sub = local_upload_dir.join("nested");
    std::fs::create_dir_all(&local_upload_sub)
        .map_err(|e| format!("mkdir local_upload_sub: {e}"))?;
    let small_txt = b"hello from macSFTP verification\n".to_vec();
    let nested_bin = deterministic_bytes(300 * 1024, 0xA7);
    std::fs::write(local_upload_dir.join("a.txt"), &small_txt)
        .map_err(|e| format!("write a.txt: {e}"))?;
    std::fs::write(local_upload_sub.join("b.bin"), &nested_bin)
        .map_err(|e| format!("write b.bin: {e}"))?;

    let remote_dir_path = format!("{remote_base}/{dir_name}");
    let t0 = Instant::now();
    client
        .try_send(AppCommand::StartTransfer(StartTransferCommand {
            tab_id,
            session_epoch,
            profile_id,
            direction: TransferDirection::Upload,
            sources: vec![TransferEndpoint::Local(LocalPath::new(
                local_upload_dir.display().to_string(),
            ))],
            destination: TransferEndpoint::Remote(RemotePath::new(remote_base.to_string())),
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
        }))
        .map_err(|e| format!("send dir upload failed: {e:?}"))?;

    wait_transfer_plan(profile_name, "directory upload", events).await?;
    println!(
        "[{profile_name}] Directory upload (2 files, ~300 KiB) succeeded in {:?}",
        t0.elapsed()
    );

    let local_dl_dir_parent = local_tmp.join("dl-dir");
    std::fs::create_dir_all(&local_dl_dir_parent).map_err(|e| format!("mkdir dl-dir: {e}"))?;
    let local_dl_dir_dest = local_dl_dir_parent.join(&dir_name);

    let t0 = Instant::now();
    client
        .try_send(AppCommand::StartTransfer(StartTransferCommand {
            tab_id,
            session_epoch,
            profile_id,
            direction: TransferDirection::Download,
            sources: vec![TransferEndpoint::Remote(RemotePath::new(
                remote_dir_path.clone(),
            ))],
            destination: TransferEndpoint::Local(LocalPath::new(
                local_dl_dir_dest.display().to_string(),
            )),
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
        }))
        .map_err(|e| format!("send dir download failed: {e:?}"))?;

    wait_transfer_plan(profile_name, "directory download", events).await?;
    let got_a = std::fs::read(local_dl_dir_dest.join("a.txt"))
        .map_err(|e| format!("read downloaded a.txt: {e}"))?;
    let got_b = std::fs::read(local_dl_dir_dest.join("nested/b.bin"))
        .map_err(|e| format!("read downloaded nested/b.bin: {e}"))?;
    if got_a != small_txt || got_b != nested_bin {
        return Err(format!(
            "[{profile_name}] directory download content mismatch!"
        ));
    }
    println!(
        "[{profile_name}] Directory download & byte verification succeeded in {:?}",
        t0.elapsed()
    );

    client
        .try_send(AppCommand::Fs(FsCommand {
            scope: FsScope::Remote {
                tab_id,
                session_epoch,
            },
            op: FsOp::Delete {
                entries: vec![
                    FsEntryRef {
                        path: FsPath::Remote(RemotePath::new(remote_file_path)),
                        is_dir: false,
                    },
                    FsEntryRef {
                        path: FsPath::Remote(RemotePath::new(remote_dir_path)),
                        is_dir: true,
                    },
                ],
            },
        }))
        .map_err(|e| format!("send remote delete failed: {e:?}"))?;

    let mut cleaned = false;
    let clean_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < clean_deadline {
        if let Some(ev) = next_event(events, Duration::from_secs(5)).await {
            match ev {
                AppEvent::RemoteDirLoaded(_) => {
                    cleaned = true;
                    break;
                }
                AppEvent::FsOperationFailed { failure, .. } => {
                    println!("[{profile_name}] cleanup warning: {failure:?}");
                    break;
                }
                _ => {}
            }
        }
    }
    println!("[{profile_name}] Remote cleanup done={cleaned}");

    let _ = std::fs::remove_dir_all(&local_tmp);
    Ok(())
}

async fn wait_transfer_plan(
    name: &str,
    label: &str,
    events: &mut EventReceiver,
) -> Result<(), String> {
    let mut plan_id = None;
    let mut planning_done = false;
    let mut expected_ids = HashSet::new();
    let mut completed_ids = HashSet::new();
    let deadline = Instant::now() + Duration::from_secs(150);
    while Instant::now() < deadline {
        let Some(ev) = next_event(events, Duration::from_secs(60)).await else {
            return Err(format!(
                "[{name}] timeout during {label} (planning_done={planning_done}, expected={}, completed={})",
                expected_ids.len(),
                completed_ids.len()
            ));
        };
        match ev {
            AppEvent::TransferPlanStarted(snap) => {
                plan_id = Some(snap.plan.id);
            }
            AppEvent::TransferPlanProgress(progress) if plan_id == Some(progress.plan_id) => {
                for job in progress.child_jobs {
                    expected_ids.insert(job.id);
                }
            }
            AppEvent::TransferWarning(w) => {
                println!("[{name}] warning during {label}: {w:?}");
            }
            AppEvent::TransferConflict(c) => {
                return Err(format!("[{name}] unexpected conflict during {label}: {c:?}"));
            }
            AppEvent::TransferFailed(f) => {
                return Err(format!("[{name}] TransferFailed during {label}: {f:?}"));
            }
            AppEvent::TransferPlanFailed {
                plan_id: failed_id,
                error,
            } if plan_id.is_none() || plan_id == Some(failed_id) => {
                return Err(format!(
                    "[{name}] TransferPlanFailed during {label}: {error:?}"
                ));
            }
            AppEvent::TransferPlanCompleted { plan_id: done_id } if plan_id == Some(done_id) => {
                planning_done = true;
                if !expected_ids.is_empty() && expected_ids.is_subset(&completed_ids) {
                    return Ok(());
                }
            }
            AppEvent::TransferCompleted { transfer_id } => {
                completed_ids.insert(transfer_id);
                if planning_done
                    && !expected_ids.is_empty()
                    && expected_ids.is_subset(&completed_ids)
                {
                    return Ok(());
                }
            }
            _ => {}
        }
    }
    Err(format!("[{name}] overall deadline exceeded during {label}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_szbl_transfers() {
    verify_profile(ProfileId(2), "szbl_ln03")
        .await
        .expect("szbl_ln03 transfer verification should succeed");
}
