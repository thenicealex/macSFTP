use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use macsftp_core::{
    AppEvent, ConflictDecision, ConflictPolicy, ConflictRequestId, ConnectionKey, ErrorCode,
    LocalPath, RemotePath, RenameStrategy, ResidualTempRecord, StartTransferCommand, Timestamp,
    TransferConflictPrompt, TransferDirection, TransferEndpoint, TransferId, TransferJob,
    TransferPlanId, TransferPlanProgress, TransferProgress, TransferSnapshot, TransferState,
    TransferWarning, UserFacingError, is_bidi_or_control,
};
use russh::client;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::{RawSftpSession, SftpSession};
use russh_sftp::protocol::{FileAttributes, FileType as SftpFileType, OpenFlags, StatusCode};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use tracing::warn;

use crate::bandwidth::{BandwidthDirection, BandwidthLimiter};
use crate::transfer_planner::{PLAN_PROGRESS_BATCH_SIZE, is_same_or_descendant_path};

use crate::session_actor::sftp_status_guidance;

pub(crate) const STOP_REASON_NONE: u8 = 0;
pub(crate) const STOP_REASON_CANCEL: u8 = 1;
pub(crate) const STOP_REASON_PAUSE: u8 = 2;

pub(crate) fn is_pause_requested(stop_reason: &AtomicU8) -> bool {
    stop_reason.load(Ordering::Acquire) == STOP_REASON_PAUSE
}

/// Verified in-memory byte-offset checkpoint for resuming a paused transfer
/// without splicing corrupted data if the source changed while paused (ADR-0009).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResumeCheckpoint {
    pub(crate) part_path: String,
    pub(crate) committed_offset: u64,
    pub(crate) source_size: u64,
    pub(crate) source_mtime: Option<Timestamp>,
}

#[derive(Debug, Clone, Default)]
struct PauseSnapshot {
    checkpoint: Option<ResumeCheckpoint>,
    bytes_done: u64,
    bytes_total: Option<u64>,
}

/// Best-effort cleanup of a local `.macsftp-part-*` file retained by a paused plan
/// when that paused plan is later cancelled or the runtime shuts down.
pub(crate) async fn cleanup_paused_local_part(
    part_path: &str,
    transfer_id: TransferId,
    event_tx: &flume::Sender<AppEvent>,
) {
    let local_path = LocalPath::new(part_path);
    cleanup_local_temp(&local_path, event_tx, transfer_id, Some(transfer_id)).await;
}

/// Best-effort cleanup of a remote `.macsftp-part-*` file retained by a paused plan
/// when that paused plan is later cancelled or the runtime shuts down.
pub(crate) async fn cleanup_paused_remote_part(
    connection: &crate::pool::SharedConnection,
    part_path: &str,
    transfer_id: TransferId,
    event_tx: &flume::Sender<AppEvent>,
) {
    if connection.connection_lost.is_cancelled() {
        return;
    }
    let cancel = CancellationToken::new();
    let Ok((session, _)) =
        open_transfer_session(&connection.handle, TransferDirection::Upload, &cancel).await
    else {
        return;
    };
    let remote_path = RemotePath::new(part_path);
    match session {
        TransferSession::Raw { session: raw, .. } => {
            cleanup_remote_temp_raw(&raw, &remote_path, event_tx, transfer_id, Some(transfer_id))
                .await;
        }
        TransferSession::Standard(sftp) => {
            cleanup_remote_temp(
                &sftp,
                &remote_path,
                event_tx,
                transfer_id,
                Some(transfer_id),
            )
            .await;
        }
    }
}

#[derive(Clone)]
pub(crate) struct TransferConflictContext {
    pub(crate) waiters: Arc<Mutex<HashMap<ConflictRequestId, ConflictWaiter>>>,
    pub(crate) next_id: Arc<AtomicU64>,
    pub(crate) plan_policies: Arc<Mutex<HashMap<TransferPlanId, ConflictPolicy>>>,
}

#[derive(Debug, Clone)]
pub(crate) enum ConflictResolution {
    Decision(ConflictDecision),
    /// Wakes concurrent waiters of the same plan after another job chose
    /// `Rename { apply_to_all: true }` so each waiter picks its own unique
    /// copy suffix instead of reusing the first job's explicit name.
    AppendCopySuffix,
}

pub(crate) struct ConflictWaiter {
    pub(crate) plan_id: TransferPlanId,
    pub(crate) sender: oneshot::Sender<ConflictResolution>,
}

fn resolve_waiters_for_plan(
    waiters: &Arc<Mutex<HashMap<ConflictRequestId, ConflictWaiter>>>,
    plan_id: TransferPlanId,
    resolution: ConflictResolution,
) {
    let Ok(mut waiters) = waiters.lock() else {
        return;
    };
    let request_ids: Vec<_> = waiters
        .iter()
        .filter_map(|(request_id, waiter)| (waiter.plan_id == plan_id).then_some(*request_id))
        .collect();
    for request_id in request_ids {
        if let Some(waiter) = waiters.remove(&request_id)
            && waiter.sender.send(resolution.clone()).is_err()
        {
            warn!(
                request_id = request_id.0,
                plan_id = plan_id.0,
                "conflict waiter receiver dropped before plan-wide resolution"
            );
        }
    }
}

pub(crate) async fn open_transfer_sftp(
    handle: &client::Handle<crate::physical_connection::ClientHandler>,
) -> Result<SftpSession, UserFacingError> {
    let channel = tokio::time::timeout(
        crate::pipelined_reader::TRANSFER_CHANNEL_SETUP_TIMEOUT,
        handle.channel_open_session(),
    )
    .await
    .map_err(|_| {
        warn!(
            target: "macsftp_sftp::transfer",
            "timed out opening SSH session channel for transfer"
        );
        transfer_error(
            ErrorCode::ChannelClosed,
            "Transfer Couldn’t Start",
            "Opening the transfer connection timed out. Reconnect and try again.",
            "Timed out opening the SSH session channel.",
        )
    })?
    .map_err(|error| {
        warn!(
            target: "macsftp_sftp::transfer",
            failure = crate::physical_connection::TransportFailureKind::from_russh_error(&error).as_str(),
            "failed to open SSH session channel for transfer; technical detail redacted"
        );
        transfer_error(
            ErrorCode::ChannelClosed,
            "Transfer Couldn’t Start",
            "The transfer connection couldn’t open. Reconnect and try again.",
            "The SSH session channel could not be opened.",
        )
    })?;
    tokio::time::timeout(
        crate::pipelined_reader::TRANSFER_CHANNEL_SETUP_TIMEOUT,
        channel.request_subsystem(true, "sftp"),
    )
    .await
    .map_err(|_| {
        warn!(
            target: "macsftp_sftp::transfer",
            "timed out requesting SFTP subsystem for transfer"
        );
        transfer_error(
            ErrorCode::ChannelClosed,
            "Transfer Couldn’t Start",
            "Starting the SFTP transfer session timed out. Reconnect and try again.",
            "Timed out requesting the SFTP subsystem.",
        )
    })?
    .map_err(|error| {
        warn!(
            target: "macsftp_sftp::transfer",
            failure = crate::physical_connection::TransportFailureKind::from_russh_error(&error).as_str(),
            "server rejected SFTP subsystem request for transfer; technical detail redacted"
        );
        transfer_error(
            ErrorCode::ChannelClosed,
            "Transfer Couldn’t Start",
            "The server rejected the SFTP subsystem for this transfer.",
            "The server rejected the SFTP subsystem.",
        )
    })?;
    let sftp_config = russh_sftp::client::Config {
        max_packet_len: 262144,
        max_concurrent_reads: 16,
        max_concurrent_writes: 128,
        // russh-sftp 3 defaults this to 32 KiB; keep Standard File writes at the
        // same packet-sized chunks 2.3 used via max_packet_len.
        max_write_packet_len: 262144,
        request_timeout_secs: 30,
    };
    SftpSession::new_with_config(channel.into_stream(), sftp_config)
        .await
        .map_err(|_| {
            warn!(
                target: "macsftp_sftp::transfer",
                "failed to initialize SFTP session for transfer"
            );
            transfer_error(
                ErrorCode::ChannelClosed,
                "Transfer Couldn’t Start",
                "The file transfer connection couldn’t start.",
                "The file transfer session could not be initialized.",
            )
        })
}

pub(crate) enum TransferSession {
    Standard(SftpSession),
    Raw {
        session: Arc<RawSftpSession>,
        chunk_size: u32,
        direction: TransferDirection,
    },
}

impl From<SftpSession> for TransferSession {
    fn from(sftp: SftpSession) -> Self {
        Self::Standard(sftp)
    }
}

/// A transfer session plus what jobs running on it have already proven about
/// the remote side.
///
/// Opening an SFTP channel costs several round trips (channel open, subsystem,
/// protocol init, limits), which dominates a transfer made of many small files
/// if every file pays it. Jobs within one plan therefore hand a session back
/// and forth through [`TransferSessionSlot`] instead of opening a channel per
/// file, and the facts a job learns — this directory exists, the server
/// accepts the atomic hardlink commit here — spare the next file from
/// rediscovering them.
#[derive(Debug, Clone, Default)]
pub(crate) struct PlanTransferFacts {
    pub(crate) verified_directories: Arc<Mutex<HashSet<String>>>,
    /// Directories created from scratch during this plan. When a transfer
    /// targets a child inside a freshly created directory, conflict checks
    /// can skip the redundant destination-existence stat RTT (file creation
    /// still uses `O_EXCL` / `OpenFlags::EXCLUDE`).
    pub(crate) freshly_created_dirs: Arc<Mutex<HashSet<String>>>,
    /// Destination directories where the atomic hardlink commit has already
    /// been proven. Tracked per directory, not per session: a plan can write
    /// into a subdirectory that is a different mount, where hardlinks may be
    /// unsupported.
    pub(crate) hardlink_commit_directories: Arc<Mutex<HashSet<String>>>,
    /// Destination directories where the server returned `OpUnsupported` for
    /// `hardlink@openssh.com`, so subsequent files skip redundant probes.
    pub(crate) hardlink_unsupported_directories: Arc<Mutex<HashSet<String>>>,
    pub(crate) destination_root: Arc<Mutex<Option<LocalPath>>>,
}

impl PlanTransferFacts {
    pub(crate) fn mark_directory_created(&self, path: String) {
        self.freshly_created_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(path);
    }

    pub(crate) fn directory_was_created_by_plan(&self, path: &str) -> bool {
        self.freshly_created_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(path)
    }

    pub(crate) fn destination_root(&self) -> Option<LocalPath> {
        self.destination_root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn set_destination_root(&self, root: LocalPath) {
        let mut guard = self
            .destination_root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            *guard = Some(root);
        }
    }

    pub(crate) fn replace_destination_root(&self, root: LocalPath) {
        let mut guard = self
            .destination_root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(root);
    }
}

pub(crate) struct TransferSessionSlot {
    session: TransferSession,
    facts: PlanTransferFacts,
}

impl TransferSessionSlot {
    #[cfg(test)]
    pub(crate) fn new(session: TransferSession) -> Self {
        Self::with_facts(session, PlanTransferFacts::default())
    }

    pub(crate) fn with_facts(session: TransferSession, facts: PlanTransferFacts) -> Self {
        Self { session, facts }
    }

    pub(crate) fn destination_root(&self) -> Option<LocalPath> {
        self.facts.destination_root()
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        let (client_io, _server_io) = tokio::io::duplex(1);
        let sftp_config = russh_sftp::client::Config {
            max_packet_len: 262144,
            max_concurrent_reads: 16,
            max_concurrent_writes: 16,
            max_write_packet_len: 262144,
            request_timeout_secs: 1,
        };
        let raw = Arc::new(russh_sftp::client::RawSftpSession::new_with_config(
            client_io,
            sftp_config,
        ));
        Self {
            session: TransferSession::Raw {
                session: raw,
                chunk_size: 256 * 1024,
                direction: TransferDirection::Download,
            },
            facts: PlanTransferFacts::default(),
        }
    }

    pub(crate) fn session(&self) -> &TransferSession {
        &self.session
    }

    pub(crate) fn direction(&self) -> TransferDirection {
        match &self.session {
            TransferSession::Standard(_) => TransferDirection::Upload,
            TransferSession::Raw { direction, .. } => *direction,
        }
    }

    pub(crate) fn directory_verified(&self, path: &str) -> bool {
        self.facts
            .verified_directories
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(path)
    }

    pub(crate) fn mark_directory_verified(&self, path: String) {
        self.facts
            .verified_directories
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(path);
    }

    pub(crate) fn mark_directory_created(&self, path: String) {
        self.facts.mark_directory_created(path);
    }

    pub(crate) fn hardlink_commit_confirmed(&self, directory: &str) -> bool {
        self.facts
            .hardlink_commit_directories
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(directory)
    }

    pub(crate) fn confirm_hardlink_commit(&self, directory: String) {
        self.facts
            .hardlink_commit_directories
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(directory);
    }

    pub(crate) fn hardlink_unsupported(&self, directory: &str) -> bool {
        self.facts
            .hardlink_unsupported_directories
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(directory)
    }

    pub(crate) fn mark_hardlink_unsupported(&self, directory: String) {
        self.facts
            .hardlink_unsupported_directories
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(directory);
    }
}

impl TransferSession {
    pub(crate) async fn symlink_metadata(&self, path: &str) -> Result<FileAttributes, SftpError> {
        match self {
            Self::Standard(sftp) => sftp.symlink_metadata(path).await,
            Self::Raw { session, .. } => session.lstat(path).await.map(|attrs| attrs.attrs),
        }
    }

    pub(crate) async fn read_link(&self, path: &str) -> Result<String, SftpError> {
        match self {
            Self::Standard(sftp) => sftp.read_link(path).await,
            Self::Raw { session, .. } => {
                let name = session.readlink(path).await?;
                match name.files.first() {
                    Some(file) => Ok(file.filename.clone()),
                    None => Err(SftpError::UnexpectedBehavior("no file".to_string())),
                }
            }
        }
    }
}

pub(crate) async fn open_transfer_session(
    handle: &client::Handle<crate::physical_connection::ClientHandler>,
    direction: macsftp_core::TransferDirection,
    cancel: &CancellationToken,
) -> Result<(TransferSession, bool), UserFacingError> {
    let (raw, chunk_size, single_channel_only) =
        crate::pipelined_reader::open_transfer_raw_sftp(handle, direction, cancel).await?;
    Ok((
        TransferSession::Raw {
            session: raw,
            chunk_size,
            direction,
        },
        single_channel_only,
    ))
}

/// Stream a remote download or remote-to-remote transfer plan from a dedicated
/// SFTP channel on the source server. Planning needs remote metadata, but it
/// must not monopolize the browsing channel: each discovered entry becomes a
/// child job before recursion continues.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn plan_remote_download(
    sftp: SftpSession,
    command: StartTransferCommand,
    plan_id: TransferPlanId,
    created_at: Timestamp,
    next_transfer_id: Arc<AtomicU64>,
    event_tx: flume::Sender<AppEvent>,
    cancel: CancellationToken,
    source_connection_key: Option<ConnectionKey>,
) -> Option<Vec<TransferJob>> {
    let sftp = Arc::new(sftp);
    let mut planner = RemoteDownloadPlanner {
        command,
        plan_id,
        created_at,
        next_transfer_id,
        event_tx,
        cancel,
        source_connection_key,
        planned_count: 0,
        total_bytes: Some(0),
        child_jobs: Vec::new(),
        pending_progress: Vec::with_capacity(PLAN_PROGRESS_BATCH_SIZE),
    };

    match planner.plan(&sftp).await {
        Ok(()) if planner.finish().await => Some(planner.child_jobs),
        Ok(()) => None,
        Err(error) => {
            planner.finish_error(error).await;
            None
        }
    }
}

const MAX_CONCURRENT_DIR_SCANS: usize = 8;

struct RemoteDownloadPlanner {
    command: StartTransferCommand,
    plan_id: TransferPlanId,
    created_at: Timestamp,
    next_transfer_id: Arc<AtomicU64>,
    event_tx: flume::Sender<AppEvent>,
    cancel: CancellationToken,
    source_connection_key: Option<ConnectionKey>,
    planned_count: usize,
    total_bytes: Option<u64>,
    child_jobs: Vec<TransferJob>,
    pending_progress: Vec<TransferJob>,
}

impl RemoteDownloadPlanner {
    async fn plan(&mut self, sftp: &Arc<SftpSession>) -> Result<(), UserFacingError> {
        self.ensure_not_cancelled()?;
        if !matches!(
            self.command.direction,
            TransferDirection::Download | TransferDirection::RemoteTransfer
        ) {
            return Err(UserFacingError::new(
                ErrorCode::Unknown,
                "Invalid remote transfer plan",
                "The requested transfer does not start from a remote server.",
            ));
        }
        if self.command.sources.len() != 1 {
            return Err(UserFacingError::new(
                ErrorCode::Unknown,
                "Choose one remote source",
                "Select one remote file or directory and try again.",
            ));
        }
        let Some(TransferEndpoint::Remote(source)) = self.command.sources.first().cloned() else {
            return Err(UserFacingError::new(
                ErrorCode::Unknown,
                "Invalid remote source",
                "This transfer requires a remote file or directory.",
            ));
        };
        let destination = self.command.destination.clone();
        match (self.command.direction, &destination) {
            (TransferDirection::Download, TransferEndpoint::Local(_))
            | (TransferDirection::RemoteTransfer, TransferEndpoint::Remote(_)) => {}
            (TransferDirection::Download, _) => {
                return Err(UserFacingError::new(
                    ErrorCode::Unknown,
                    "Invalid download destination",
                    "Downloads require a local destination.",
                ));
            }
            _ => {
                return Err(UserFacingError::new(
                    ErrorCode::Unknown,
                    "Invalid remote destination",
                    "Server-to-server transfers require a remote destination.",
                ));
            }
        }
        let metadata = self.metadata(sftp, &source).await?;
        if metadata.file_type() == SftpFileType::Dir {
            if self.command.direction == TransferDirection::RemoteTransfer
                && let TransferEndpoint::Remote(dest_remote) = &destination
            {
                let same_server = self.source_connection_key.as_ref().is_some_and(|src_key| {
                    self.command
                        .destination_remote
                        .as_ref()
                        .and_then(|target| target.connection_key.as_ref())
                        .is_some_and(|dst_key| dst_key == src_key)
                });
                if same_server && is_same_or_descendant_remote_path(&source, dest_remote) {
                    return Err(UserFacingError::new(
                        ErrorCode::Unknown,
                        "Cannot Copy Folder Into Itself",
                        "The destination folder is the same as or inside the folder you are copying. Choose a different destination folder.",
                    ));
                }
            }
            self.emit_child(source.clone(), destination.clone(), Some(0))
                .await?;
            self.plan_directory(sftp, &source, &destination).await
        } else {
            self.emit_child(source, destination, metadata.size).await
        }
    }

    async fn plan_directory(
        &mut self,
        sftp: &Arc<SftpSession>,
        root: &RemotePath,
        destination_root: &TransferEndpoint,
    ) -> Result<(), UserFacingError> {
        let mut pending_directories = vec![root.clone()];
        let mut in_flight = tokio::task::JoinSet::new();

        loop {
            self.ensure_not_cancelled()?;

            while in_flight.len() < MAX_CONCURRENT_DIR_SCANS {
                let Some(current) = pending_directories.pop() else {
                    break;
                };
                let sftp = Arc::clone(sftp);
                in_flight.spawn(async move {
                    let result = sftp.read_dir(current.as_str()).await;
                    (current, result)
                });
            }

            if in_flight.is_empty() {
                break;
            }

            tokio::select! {
                _ = self.cancel.cancelled() => {
                    in_flight.abort_all();
                    return Err(cancelled_transfer_error());
                }
                next = in_flight.join_next() => {
                    let Some(join_res) = next else {
                        break;
                    };
                    let (_current, read_res) = match join_res {
                        Ok(res) => res,
                        Err(join_err) => {
                            if join_err.is_cancelled() {
                                return Err(cancelled_transfer_error());
                            }
                            return Err(UserFacingError::new(
                                ErrorCode::Unknown,
                                "Transfer Preparation Failed",
                                "The directory listing task failed.",
                            ));
                        }
                    };

                    let entries = match read_res {
                        Ok(entries) => entries,
                        Err(error) => {
                            in_flight.abort_all();
                            return Err(remote_planning_error("Server Folder Unavailable", &error));
                        }
                    };

                    for entry in entries {
                        self.ensure_not_cancelled()?;
                        let path = RemotePath::new(entry.path());
                        let relative = path
                            .as_str()
                            .strip_prefix(root.as_str())
                            .map(|relative| relative.trim_start_matches('/'))
                            .filter(|relative| !relative.is_empty())
                            .ok_or_else(|| {
                                in_flight.abort_all();
                                UserFacingError::new(
                                    ErrorCode::Unknown,
                                    "Transfer Preparation Failed",
                                    "The remote directory changed while it was being scanned. Try again.",
                                )
                            })?;
                        let destination = match destination_root {
                            TransferEndpoint::Local(local_root) => {
                                local_download_destination(local_root, relative)
                                    .map(TransferEndpoint::Local)
                            }
                            TransferEndpoint::Remote(remote_root) => {
                                remote_relay_destination(remote_root, relative)
                                    .map(TransferEndpoint::Remote)
                            }
                        };
                        let destination = match destination {
                            Ok(dest) => dest,
                            Err(error) => {
                                in_flight.abort_all();
                                return Err(error);
                            }
                        };
                        let is_dir = entry.file_type() == SftpFileType::Dir;
                        if macsftp_core::is_excluded_entry(
                            &entry.file_name(),
                            is_dir,
                            &self.command.exclude_patterns,
                        ) {
                            continue;
                        }
                        let size = if is_dir {
                            Some(0)
                        } else {
                            entry.metadata().size
                        };
                        if is_dir {
                            if let Err(error) = self.emit_child(path.clone(), destination, size).await {
                                in_flight.abort_all();
                                return Err(error);
                            }
                            pending_directories.push(path);
                        } else if let Err(error) = self.emit_child(path, destination, size).await {
                            in_flight.abort_all();
                            return Err(error);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn metadata(
        &self,
        sftp: &SftpSession,
        source: &RemotePath,
    ) -> Result<russh_sftp::client::fs::Metadata, UserFacingError> {
        tokio::select! {
            _ = self.cancel.cancelled() => Err(cancelled_transfer_error()),
            result = sftp.symlink_metadata(source.as_str()) => result.map_err(|error| {
                remote_planning_error("Server Item Unavailable", &error)
            }),
        }
    }

    async fn emit_child(
        &mut self,
        source: RemotePath,
        destination: TransferEndpoint,
        size: Option<u64>,
    ) -> Result<(), UserFacingError> {
        self.ensure_not_cancelled()?;
        self.planned_count += 1;
        self.total_bytes = match (self.total_bytes, size) {
            (Some(total), Some(size)) => total.checked_add(size),
            _ => None,
        };
        let child_job = TransferJob {
            id: TransferId(self.next_transfer_id.fetch_add(1, Ordering::Relaxed)),
            direction: self.command.direction,
            source: TransferEndpoint::Remote(source),
            destination,
            state: TransferState::Queued,
            metadata_policy: self.command.metadata_policy.clone(),
            conflict_policy: self.command.conflict_policy.clone(),
            warnings: Vec::new(),
            created_at: self.created_at,
        };
        self.child_jobs.push(child_job.clone());
        self.pending_progress.push(child_job);
        if self.planned_count == 1 || self.pending_progress.len() >= PLAN_PROGRESS_BATCH_SIZE {
            self.flush_progress().await?;
        }
        Ok(())
    }

    async fn flush_progress(&mut self) -> Result<(), UserFacingError> {
        if self.pending_progress.is_empty() {
            return Ok(());
        }
        let child_jobs = std::mem::take(&mut self.pending_progress);
        tokio::select! {
            _ = self.cancel.cancelled() => return Err(cancelled_transfer_error()),
            result = self.event_tx.send_async(AppEvent::TransferPlanProgress(TransferPlanProgress {
                plan_id: self.plan_id,
                child_jobs,
                planned_count: self.planned_count,
                total_bytes: self.total_bytes,
            })) => result.map_err(|_| UserFacingError::new(
                ErrorCode::ChannelClosed,
                "Preparation Stopped",
                "Transfer preparation updates stopped arriving.",
            ))?,
        }
        Ok(())
    }

    async fn finish(&mut self) -> bool {
        if self.cancel.is_cancelled() {
            self.cancelled().await;
            return false;
        }
        if let Err(error) = self.flush_progress().await {
            self.finish_error(error).await;
            return false;
        }
        if self.cancel.is_cancelled() {
            self.cancelled().await;
            return false;
        }
        self.event_tx
            .send_async(AppEvent::TransferPlanCompleted {
                plan_id: self.plan_id,
            })
            .await
            .is_ok()
    }

    async fn finish_error(&self, error: UserFacingError) {
        if error.code == ErrorCode::Cancelled {
            self.cancelled().await;
        } else if let Err(send_error) = self
            .event_tx
            .send_async(AppEvent::TransferPlanFailed {
                plan_id: self.plan_id,
                error,
            })
            .await
        {
            warn!(error = %send_error, "remote download planning event dropped");
        }
    }

    async fn cancelled(&self) {
        if let Err(send_error) = self
            .event_tx
            .send_async(AppEvent::TransferPlanCancelled {
                plan_id: self.plan_id,
            })
            .await
        {
            warn!(error = %send_error, "remote download planning cancellation event dropped");
        }
    }

    fn ensure_not_cancelled(&self) -> Result<(), UserFacingError> {
        if self.cancel.is_cancelled() {
            Err(cancelled_transfer_error())
        } else {
            Ok(())
        }
    }
}

pub(crate) fn remote_planning_error(title: &str, error: &SftpError) -> UserFacingError {
    let code = match error {
        SftpError::Status(status) if status.status_code == StatusCode::NoSuchFile => {
            ErrorCode::NotFound
        }
        SftpError::Status(status) if status.status_code == StatusCode::PermissionDenied => {
            ErrorCode::PermissionDenied
        }
        _ => ErrorCode::Unknown,
    };
    transfer_error(
        code,
        title,
        "Check the remote source and permissions, then try again.",
        sftp_status_guidance(error),
    )
}

fn local_download_destination(
    destination_root: &LocalPath,
    relative: &str,
) -> Result<LocalPath, UserFacingError> {
    let mut components = Path::new(relative).components();
    let has_normal = components
        .next()
        .is_some_and(|component| matches!(component, Component::Normal(_)));
    let all_normal =
        has_normal && components.all(|component| matches!(component, Component::Normal(_)));
    if relative.is_empty()
        || relative.contains('\0')
        || relative.chars().any(is_bidi_or_control)
        || !all_normal
    {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Download Preparation Failed",
            "The remote directory contains an unsafe path. Refresh and try again.",
        ));
    }
    Ok(LocalPath::new(
        PathBuf::from(destination_root.as_str())
            .join(relative)
            .display()
            .to_string(),
    ))
}

fn remote_relay_destination(
    destination_root: &RemotePath,
    relative: &str,
) -> Result<RemotePath, UserFacingError> {
    if relative.is_empty()
        || relative.contains('\0')
        || relative.contains('\\')
        || relative.chars().any(is_bidi_or_control)
    {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Transfer Preparation Failed",
            "The remote directory contains an unsafe path. Refresh and try again.",
        ));
    }
    let mut path = destination_root.clone();
    let mut any_segment = false;
    for segment in relative.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(UserFacingError::new(
                ErrorCode::Unknown,
                "Transfer Preparation Failed",
                "The remote directory contains an unsafe path. Refresh and try again.",
            ));
        }
        any_segment = true;
        path = path.join(segment);
    }
    if !any_segment {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Transfer Preparation Failed",
            "The remote directory contains an unsafe path. Refresh and try again.",
        ));
    }
    Ok(path)
}

/// Lexically normalize a POSIX remote path for same-server containment checks.
pub(crate) fn normalize_remote_path(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            normal => parts.push(normal),
        }
    }
    if absolute {
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else {
        parts.join("/")
    }
}

/// Returns `true` when `destination` equals `source` or lies inside `source`
/// on the same server.
pub(crate) fn is_same_or_descendant_remote_path(
    source: &RemotePath,
    destination: &RemotePath,
) -> bool {
    let norm_src = normalize_remote_path(source.as_str());
    let norm_dst = normalize_remote_path(destination.as_str());
    if norm_src.is_empty() || norm_dst.is_empty() {
        return false;
    }
    if norm_src == norm_dst {
        return true;
    }
    if norm_src == "/" {
        return norm_dst.starts_with('/');
    }
    norm_dst
        .strip_prefix(&norm_src)
        .is_some_and(|rest| rest.starts_with('/'))
}

pub(crate) enum TransferJobOutcome {
    Completed {
        renamed_root: Option<(TransferEndpoint, TransferEndpoint)>,
    },
    Paused {
        checkpoint: Option<ResumeCheckpoint>,
    },
    Skipped {
        reusable_session: bool,
    },
    Failed {
        error: UserFacingError,
    },
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_transfer_job(
    transfer_session: Arc<TransferSessionSlot>,
    mut job: TransferJob,
    plan_id: TransferPlanId,
    event_tx: flume::Sender<AppEvent>,
    cancel: CancellationToken,
    stop_reason: Arc<AtomicU8>,
    resume_checkpoint: Option<ResumeCheckpoint>,
    bandwidth: Arc<BandwidthLimiter>,
    conflict_context: TransferConflictContext,
    connection_key: String,
    may_clear_destination: bool,
) -> TransferJobOutcome {
    // Conflict prompt details for downloads perform a best-effort remote stat;
    // its errors are not propagated, so only upload sessions are known clean.
    let mut skipped_during_conflict = false;
    let mut pause_snapshot = PauseSnapshot::default();
    let original_destination = job.destination.clone();
    let mut renamed_root = None;
    let conflict_sessions = match job.direction {
        TransferDirection::Upload => ConflictSessions {
            source: None,
            destination: Some(transfer_session.session()),
        },
        TransferDirection::Download => ConflictSessions {
            source: Some(transfer_session.session()),
            destination: None,
        },
        TransferDirection::LocalCopy => ConflictSessions {
            source: None,
            destination: None,
        },
        TransferDirection::RemoteTransfer => ConflictSessions {
            source: Some(transfer_session.session()),
            destination: Some(transfer_session.session()),
        },
    };
    let result = match resolve_transfer_conflict(
        conflict_sessions,
        &transfer_session.facts,
        &mut job,
        plan_id,
        &event_tx,
        &cancel,
        conflict_context,
    )
    .await
    {
        Ok(()) => {
            if may_clear_destination
                && job.direction == macsftp_core::TransferDirection::Download
                && let TransferEndpoint::Local(destination) = &job.destination
            {
                transfer_session
                    .facts
                    .replace_destination_root(destination.clone());
            }
            if may_clear_destination && job.destination != original_destination {
                renamed_root = Some((original_destination, job.destination.clone()));
            }
            match (job.direction, transfer_session.session()) {
                (
                    macsftp_core::TransferDirection::Upload,
                    TransferSession::Raw {
                        session,
                        chunk_size,
                        ..
                    },
                ) => {
                    upload_single_file_pipelined(
                        &transfer_session,
                        session,
                        *chunk_size,
                        &job,
                        &event_tx,
                        &cancel,
                        &stop_reason,
                        resume_checkpoint.as_ref(),
                        &bandwidth,
                        &mut pause_snapshot,
                        &connection_key,
                    )
                    .await
                }
                (macsftp_core::TransferDirection::Upload, TransferSession::Standard(sftp)) => {
                    upload_transfer(
                        &transfer_session,
                        sftp,
                        &job,
                        &event_tx,
                        &cancel,
                        &connection_key,
                    )
                    .await
                }
                (
                    macsftp_core::TransferDirection::Download,
                    TransferSession::Raw {
                        session,
                        chunk_size,
                        ..
                    },
                ) => {
                    download_single_file_pipelined(
                        &transfer_session,
                        session,
                        *chunk_size,
                        &job,
                        &event_tx,
                        &cancel,
                        &stop_reason,
                        resume_checkpoint.as_ref(),
                        &bandwidth,
                        &mut pause_snapshot,
                        may_clear_destination,
                    )
                    .await
                }
                (macsftp_core::TransferDirection::Download, TransferSession::Standard(sftp)) => {
                    download_single_file(
                        &transfer_session,
                        sftp,
                        &job,
                        &event_tx,
                        &cancel,
                        may_clear_destination,
                    )
                    .await
                }
                (macsftp_core::TransferDirection::LocalCopy, _) => {
                    local_copy_transfer(
                        &transfer_session.facts,
                        &job,
                        &event_tx,
                        &cancel,
                        may_clear_destination,
                        resume_checkpoint.as_ref(),
                        &stop_reason,
                        &mut pause_snapshot,
                    )
                    .await
                }
                (macsftp_core::TransferDirection::RemoteTransfer, _) => Err(UserFacingError::new(
                    ErrorCode::Unknown,
                    "Invalid Relay Execution Path",
                    "Remote-to-remote transfers require dedicated source and destination sessions.",
                )),
            }
        }
        Err(error) => {
            skipped_during_conflict =
                error.code == ErrorCode::Cancelled && job.direction == TransferDirection::Upload;
            Err(error)
        }
    };

    let (terminal_event, outcome) = match result {
        Ok(()) => (
            Some(AppEvent::TransferCompleted {
                transfer_id: job.id,
            }),
            TransferJobOutcome::Completed { renamed_root },
        ),
        // A skipped special file never opened a handle, so the session stays
        // clean and the rest of the plan can keep using it.
        Err(error) if error.code == ErrorCode::UnsupportedFileType => (
            Some(AppEvent::TransferSkipped {
                transfer_id: job.id,
            }),
            TransferJobOutcome::Skipped {
                reusable_session: true,
            },
        ),
        Err(error) if error.code == ErrorCode::Cancelled && is_pause_requested(&stop_reason) => (
            Some(AppEvent::TransferPaused {
                transfer_id: job.id,
                bytes_done: pause_snapshot.bytes_done,
                bytes_total: pause_snapshot.bytes_total,
            }),
            TransferJobOutcome::Paused {
                checkpoint: pause_snapshot.checkpoint,
            },
        ),
        Err(error) if error.code == ErrorCode::Cancelled => (
            Some(AppEvent::TransferSkipped {
                transfer_id: job.id,
            }),
            TransferJobOutcome::Skipped {
                reusable_session: skipped_during_conflict,
            },
        ),
        Err(error) => (None, TransferJobOutcome::Failed { error }),
    };
    if let Some(terminal_event) = terminal_event
        && let Err(error) = event_tx.send_async(terminal_event).await
    {
        warn!(error = %error, "transfer terminal event dropped");
    }
    outcome
}

/// Run a local-to-local copy job without opening or holding any SSH session.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_local_copy_job(
    mut job: TransferJob,
    plan_id: TransferPlanId,
    event_tx: flume::Sender<AppEvent>,
    cancel: CancellationToken,
    stop_reason: Arc<AtomicU8>,
    conflict_context: TransferConflictContext,
    facts: PlanTransferFacts,
    may_clear_destination: bool,
    resume_checkpoint: Option<ResumeCheckpoint>,
) -> TransferJobOutcome {
    let original_destination = job.destination.clone();
    let mut renamed_root = None;
    let mut pause_snapshot = PauseSnapshot::default();
    let result = match resolve_transfer_conflict(
        ConflictSessions {
            source: None,
            destination: None,
        },
        &facts,
        &mut job,
        plan_id,
        &event_tx,
        &cancel,
        conflict_context,
    )
    .await
    {
        Ok(()) => {
            if may_clear_destination && let TransferEndpoint::Local(destination) = &job.destination
            {
                facts.replace_destination_root(destination.clone());
            }
            if may_clear_destination && job.destination != original_destination {
                renamed_root = Some((original_destination, job.destination.clone()));
            }
            local_copy_transfer(
                &facts,
                &job,
                &event_tx,
                &cancel,
                may_clear_destination,
                resume_checkpoint.as_ref(),
                &stop_reason,
                &mut pause_snapshot,
            )
            .await
        }
        Err(error) => Err(error),
    };

    let (terminal_event, outcome) = match result {
        Ok(()) => (
            Some(AppEvent::TransferCompleted {
                transfer_id: job.id,
            }),
            TransferJobOutcome::Completed { renamed_root },
        ),
        Err(error) if error.code == ErrorCode::UnsupportedFileType => (
            Some(AppEvent::TransferSkipped {
                transfer_id: job.id,
            }),
            TransferJobOutcome::Skipped {
                reusable_session: false,
            },
        ),
        Err(error) if error.code == ErrorCode::Cancelled && is_pause_requested(&stop_reason) => (
            Some(AppEvent::TransferPaused {
                transfer_id: job.id,
                bytes_done: pause_snapshot.bytes_done,
                bytes_total: pause_snapshot.bytes_total,
            }),
            TransferJobOutcome::Paused {
                checkpoint: pause_snapshot.checkpoint,
            },
        ),
        Err(error) if error.code == ErrorCode::Cancelled => (
            Some(AppEvent::TransferSkipped {
                transfer_id: job.id,
            }),
            TransferJobOutcome::Skipped {
                reusable_session: false,
            },
        ),
        Err(error) => (None, TransferJobOutcome::Failed { error }),
    };
    if let Some(terminal_event) = terminal_event
        && let Err(error) = event_tx.send_async(terminal_event).await
    {
        warn!(error = %error, "local copy terminal event dropped");
    }
    outcome
}

/// Run a `Remote -> Remote` client-relayed streaming transfer job using
/// separate source (read) and destination (write) SFTP sessions.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_remote_relay_job(
    source_session: Arc<TransferSessionSlot>,
    dest_session: Arc<TransferSessionSlot>,
    mut job: TransferJob,
    plan_id: TransferPlanId,
    event_tx: flume::Sender<AppEvent>,
    cancel: CancellationToken,
    stop_reason: Arc<AtomicU8>,
    bandwidth: Arc<BandwidthLimiter>,
    conflict_context: TransferConflictContext,
    dest_host_port: String,
    same_server: bool,
    resume_checkpoint: Option<ResumeCheckpoint>,
) -> TransferJobOutcome {
    let mut skipped_during_conflict = false;
    let mut pause_snapshot = PauseSnapshot::default();
    let result = match resolve_transfer_conflict(
        ConflictSessions {
            source: Some(source_session.session()),
            destination: Some(dest_session.session()),
        },
        &dest_session.facts,
        &mut job,
        plan_id,
        &event_tx,
        &cancel,
        conflict_context,
    )
    .await
    {
        Ok(()) => {
            remote_relay_transfer(
                &source_session,
                &dest_session,
                &job,
                &event_tx,
                &cancel,
                &bandwidth,
                &dest_host_port,
                same_server,
                resume_checkpoint.as_ref(),
                &stop_reason,
                &mut pause_snapshot,
            )
            .await
        }
        Err(error) => {
            skipped_during_conflict = error.code == ErrorCode::Cancelled;
            Err(error)
        }
    };

    let (terminal_event, outcome) = match result {
        Ok(()) => (
            Some(AppEvent::TransferCompleted {
                transfer_id: job.id,
            }),
            TransferJobOutcome::Completed { renamed_root: None },
        ),
        Err(error) if error.code == ErrorCode::UnsupportedFileType => (
            Some(AppEvent::TransferSkipped {
                transfer_id: job.id,
            }),
            TransferJobOutcome::Skipped {
                reusable_session: true,
            },
        ),
        Err(error) if error.code == ErrorCode::Cancelled && is_pause_requested(&stop_reason) => (
            Some(AppEvent::TransferPaused {
                transfer_id: job.id,
                bytes_done: pause_snapshot.bytes_done,
                bytes_total: pause_snapshot.bytes_total,
            }),
            TransferJobOutcome::Paused {
                checkpoint: pause_snapshot.checkpoint,
            },
        ),
        Err(error) if error.code == ErrorCode::Cancelled => (
            Some(AppEvent::TransferSkipped {
                transfer_id: job.id,
            }),
            TransferJobOutcome::Skipped {
                reusable_session: skipped_during_conflict,
            },
        ),
        Err(error) => (None, TransferJobOutcome::Failed { error }),
    };
    if let Some(terminal_event) = terminal_event
        && let Err(error) = event_tx.send_async(terminal_event).await
    {
        warn!(error = %error, "remote relay terminal event dropped");
    }
    outcome
}

#[derive(Clone, Copy)]
struct ConflictSessions<'a> {
    source: Option<&'a TransferSession>,
    destination: Option<&'a TransferSession>,
}

fn destination_parent_was_created_by_plan(
    facts: &PlanTransferFacts,
    destination: &TransferEndpoint,
) -> bool {
    match destination {
        TransferEndpoint::Remote(path) => {
            let normalized = normalize_remote_path(path.as_str());
            let Some((parent, _)) = normalized.rsplit_once('/') else {
                return false;
            };
            let key = if parent.is_empty() { "/" } else { parent };
            facts.directory_was_created_by_plan(key)
        }
        TransferEndpoint::Local(path) => {
            let Some(parent) = Path::new(path.as_str()).parent() else {
                return false;
            };
            facts.directory_was_created_by_plan(&parent.to_string_lossy())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn resolve_transfer_conflict(
    sessions: ConflictSessions<'_>,
    facts: &PlanTransferFacts,
    job: &mut TransferJob,
    plan_id: TransferPlanId,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
    conflict_context: TransferConflictContext,
) -> Result<(), UserFacingError> {
    if matches!(job.conflict_policy, ConflictPolicy::OverwriteAll) {
        return Ok(());
    }
    if matches!(
        job.conflict_policy,
        ConflictPolicy::Ask | ConflictPolicy::SkipAll | ConflictPolicy::RenameAll(_)
    ) && destination_parent_was_created_by_plan(facts, &job.destination)
    {
        return Ok(());
    }
    let Some((destination_size, destination_modified_at)) =
        destination_metadata(sessions.destination, job).await?
    else {
        return Ok(());
    };
    if directories_can_merge(sessions, job).await? {
        return Ok(());
    }
    match job.conflict_policy.clone() {
        ConflictPolicy::OverwriteAll => Ok(()),
        ConflictPolicy::SkipAll => Err(cancelled_transfer_error()),
        ConflictPolicy::RenameAll(strategy) => match strategy {
            RenameStrategy::AppendCopySuffix => {
                rename_to_unique_copy_destination(sessions.destination, job).await
            }
            RenameStrategy::ExplicitName(name) => {
                rename_destination(job, &name)?;
                if destination_exists(sessions.destination, job).await? {
                    return Err(UserFacingError::new(
                        ErrorCode::FileExists,
                        "Destination already exists",
                        "Choose another name and try again.",
                    ));
                }
                Ok(())
            }
        },
        ConflictPolicy::Ask => {
            let request_id =
                ConflictRequestId(conflict_context.next_id.fetch_add(1, Ordering::Relaxed));
            let (decision_tx, decision_rx) = oneshot::channel();
            if let Ok(mut waiters) = conflict_context.waiters.lock() {
                waiters.insert(
                    request_id,
                    ConflictWaiter {
                        plan_id,
                        sender: decision_tx,
                    },
                );
            } else {
                return Err(UserFacingError::new(
                    ErrorCode::Unknown,
                    "Choice Unavailable",
                    "The existing-file choice couldn’t be shown. Try again.",
                ));
            }
            let (source_size, source_modified_at) =
                conflict_source_details(sessions.source, job).await;
            event_tx
                .send_async(AppEvent::TransferConflict(TransferConflictPrompt {
                    request_id,
                    plan_id,
                    transfer_id: job.id,
                    source: job.source.clone(),
                    destination: job.destination.clone(),
                    source_size,
                    source_modified_at,
                    destination_size,
                    destination_modified_at,
                }))
                .await
                .map_err(|_| {
                    UserFacingError::new(
                        ErrorCode::ChannelClosed,
                        "Transfer stopped",
                        "The application stopped receiving transfer updates.",
                    )
                })?;
            let resolution = tokio::select! {
                _ = cancel.cancelled() => ConflictResolution::Decision(ConflictDecision::CancelJob),
                result = decision_rx => result.unwrap_or(ConflictResolution::Decision(ConflictDecision::CancelJob)),
            };
            if let Ok(mut waiters) = conflict_context.waiters.lock() {
                waiters.remove(&request_id);
            }
            match resolution {
                ConflictResolution::AppendCopySuffix => {
                    job.conflict_policy =
                        ConflictPolicy::RenameAll(RenameStrategy::AppendCopySuffix);
                    rename_to_unique_copy_destination(sessions.destination, job).await
                }
                ConflictResolution::Decision(ConflictDecision::Overwrite { apply_to_all }) => {
                    job.conflict_policy = ConflictPolicy::OverwriteAll;
                    if apply_to_all && let Ok(mut policies) = conflict_context.plan_policies.lock()
                    {
                        policies.insert(plan_id, ConflictPolicy::OverwriteAll);
                    }
                    if apply_to_all {
                        resolve_waiters_for_plan(
                            &conflict_context.waiters,
                            plan_id,
                            ConflictResolution::Decision(ConflictDecision::Overwrite {
                                apply_to_all: false,
                            }),
                        );
                    }
                    Ok(())
                }
                ConflictResolution::Decision(ConflictDecision::Skip { apply_to_all }) => {
                    if apply_to_all && let Ok(mut policies) = conflict_context.plan_policies.lock()
                    {
                        policies.insert(plan_id, ConflictPolicy::SkipAll);
                    }
                    if apply_to_all {
                        resolve_waiters_for_plan(
                            &conflict_context.waiters,
                            plan_id,
                            ConflictResolution::Decision(ConflictDecision::Skip {
                                apply_to_all: false,
                            }),
                        );
                    }
                    Err(cancelled_transfer_error())
                }
                ConflictResolution::Decision(ConflictDecision::Rename {
                    new_name,
                    apply_to_all,
                }) => {
                    rename_destination(job, &new_name)?;
                    if destination_exists(sessions.destination, job).await? {
                        return Err(UserFacingError::new(
                            ErrorCode::FileExists,
                            "Destination already exists",
                            "Choose another name and try again.",
                        ));
                    }
                    if apply_to_all {
                        if let Ok(mut policies) = conflict_context.plan_policies.lock() {
                            policies.insert(
                                plan_id,
                                ConflictPolicy::RenameAll(RenameStrategy::AppendCopySuffix),
                            );
                        }
                        resolve_waiters_for_plan(
                            &conflict_context.waiters,
                            plan_id,
                            ConflictResolution::AppendCopySuffix,
                        );
                    }
                    Ok(())
                }
                ConflictResolution::Decision(ConflictDecision::CancelJob) => {
                    Err(cancelled_transfer_error())
                }
            }
        }
    }
}

async fn directories_can_merge(
    sessions: ConflictSessions<'_>,
    job: &TransferJob,
) -> Result<bool, UserFacingError> {
    match (&job.source, &job.destination) {
        (TransferEndpoint::Local(source), TransferEndpoint::Remote(destination)) => {
            let Some(dest_session) = sessions.destination else {
                return Ok(false);
            };
            let source_metadata = tokio::fs::symlink_metadata(source.as_str())
                .await
                .map_err(|error| local_transfer_error("Upload Item Unavailable", &error))?;
            if !source_metadata.is_dir() {
                return Ok(false);
            }
            match dest_session.symlink_metadata(destination.as_str()).await {
                Ok(metadata) => Ok(metadata.file_type() == SftpFileType::Dir),
                Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                    Ok(false)
                }
                Err(error) => Err(transfer_error(
                    ErrorCode::Unknown,
                    "Server Folder Unavailable",
                    "The remote destination could not be checked. Try again.",
                    sftp_status_guidance(&error),
                )),
            }
        }
        (TransferEndpoint::Remote(source), TransferEndpoint::Local(destination)) => {
            let Some(source_session) = sessions.source else {
                return Ok(false);
            };
            let source_metadata = source_session
                .symlink_metadata(source.as_str())
                .await
                .map_err(|error| {
                    transfer_error(
                        ErrorCode::Unknown,
                        "Server Item Unavailable",
                        "The remote source could not be checked. Try again.",
                        sftp_status_guidance(&error),
                    )
                })?;
            if source_metadata.file_type() != SftpFileType::Dir {
                return Ok(false);
            }
            match tokio::fs::symlink_metadata(destination.as_str()).await {
                Ok(metadata) => Ok(metadata.is_dir()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(local_transfer_error("Download Folder Unavailable", &error)),
            }
        }
        (TransferEndpoint::Local(source), TransferEndpoint::Local(destination)) => {
            let source_metadata = tokio::fs::symlink_metadata(source.as_str())
                .await
                .map_err(|error| local_transfer_error("Copy Item Unavailable", &error))?;
            if !source_metadata.is_dir() {
                return Ok(false);
            }
            match tokio::fs::symlink_metadata(destination.as_str()).await {
                Ok(metadata) => Ok(metadata.is_dir()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(local_transfer_error("Copy Folder Unavailable", &error)),
            }
        }
        (TransferEndpoint::Remote(source), TransferEndpoint::Remote(destination)) => {
            let (Some(source_session), Some(dest_session)) =
                (sessions.source, sessions.destination)
            else {
                return Ok(false);
            };
            let source_metadata = source_session
                .symlink_metadata(source.as_str())
                .await
                .map_err(|error| {
                    transfer_error(
                        ErrorCode::Unknown,
                        "Server Item Unavailable",
                        "The remote source could not be checked. Try again.",
                        sftp_status_guidance(&error),
                    )
                })?;
            if source_metadata.file_type() != SftpFileType::Dir {
                return Ok(false);
            }
            match dest_session.symlink_metadata(destination.as_str()).await {
                Ok(metadata) => Ok(metadata.file_type() == SftpFileType::Dir),
                Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                    Ok(false)
                }
                Err(error) => Err(transfer_error(
                    ErrorCode::Unknown,
                    "Server Folder Unavailable",
                    "The remote destination could not be checked. Try again.",
                    sftp_status_guidance(&error),
                )),
            }
        }
    }
}

async fn conflict_source_details(
    session: Option<&TransferSession>,
    job: &TransferJob,
) -> (Option<u64>, Option<Timestamp>) {
    match &job.source {
        TransferEndpoint::Local(source) => match tokio::fs::symlink_metadata(source.as_str()).await
        {
            Ok(metadata) => (
                Some(metadata.len()),
                metadata.modified().ok().map(Timestamp),
            ),
            Err(error) => {
                warn!(error = %error, "could not read local conflict source metadata");
                (None, None)
            }
        },
        TransferEndpoint::Remote(source) => {
            let Some(session) = session else {
                return (None, None);
            };
            match session.symlink_metadata(source.as_str()).await {
                Ok(metadata) => (
                    metadata.size,
                    metadata
                        .mtime
                        .map(|seconds| Timestamp::from_secs_since_epoch(seconds.into())),
                ),
                Err(error) => {
                    warn!(error = %error, "could not read remote conflict source metadata");
                    (None, None)
                }
            }
        }
    }
}

async fn destination_metadata(
    session: Option<&TransferSession>,
    job: &TransferJob,
) -> Result<Option<(Option<u64>, Option<Timestamp>)>, UserFacingError> {
    match &job.destination {
        TransferEndpoint::Remote(destination) => {
            let Some(session) = session else {
                return Err(UserFacingError::new(
                    ErrorCode::ChannelClosed,
                    "Server Destination Unavailable",
                    "The transfer session is unavailable. Reconnect and try again.",
                ));
            };
            match session.symlink_metadata(destination.as_str()).await {
                Ok(metadata) => Ok(Some((
                    metadata.size,
                    metadata
                        .mtime
                        .map(|seconds| Timestamp::from_secs_since_epoch(u64::from(seconds))),
                ))),
                Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                    Ok(None)
                }
                Err(error) => Err(transfer_error(
                    ErrorCode::Unknown,
                    "Server Destination Unavailable",
                    "The remote destination could not be checked. Try again.",
                    sftp_status_guidance(&error),
                )),
            }
        }
        TransferEndpoint::Local(destination) => {
            match tokio::fs::symlink_metadata(destination.as_str()).await {
                Ok(metadata) => Ok(Some((
                    Some(metadata.len()),
                    metadata.modified().ok().map(Timestamp::from_system_time),
                ))),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(local_transfer_error(
                    "Local Destination Unavailable",
                    &error,
                )),
            }
        }
    }
}

async fn destination_exists(
    session: Option<&TransferSession>,
    job: &TransferJob,
) -> Result<bool, UserFacingError> {
    Ok(destination_metadata(session, job).await?.is_some())
}

fn rename_destination(job: &mut TransferJob, new_name: &str) -> Result<(), UserFacingError> {
    if new_name.is_empty()
        || new_name == "."
        || new_name == ".."
        || new_name.contains('/')
        || new_name.contains('\\')
        || new_name.contains('\0')
        || new_name.chars().any(is_bidi_or_control)
    {
        return Err(UserFacingError::new(
            ErrorCode::NotFound,
            "Invalid destination name",
            "Choose a non-empty file name without path separators, parent-directory names, or control characters.",
        ));
    }
    match &mut job.destination {
        TransferEndpoint::Remote(path) => {
            *path = match path.as_str().rsplit_once('/') {
                Some((parent, _)) => {
                    let trimmed_parent = parent.trim_end_matches('/');
                    if trimmed_parent.is_empty() {
                        RemotePath::new(format!("/{new_name}"))
                    } else {
                        RemotePath::new(format!("{trimmed_parent}/{new_name}"))
                    }
                }
                None => RemotePath::new(new_name.to_string()),
            };
        }
        TransferEndpoint::Local(path) => {
            let parent = std::path::Path::new(path.as_str())
                .parent()
                .unwrap_or_else(|| std::path::Path::new(""));
            *path = macsftp_core::LocalPath::new(parent.join(new_name).display().to_string());
        }
    }
    Ok(())
}

const MAX_COPY_SUFFIX_ATTEMPTS: usize = 1000;

fn copy_name_for_destination_attempt(destination: &TransferEndpoint, attempt: usize) -> String {
    let path = match destination {
        TransferEndpoint::Local(path) => path.as_str(),
        TransferEndpoint::Remote(path) => path.as_str(),
    };
    let name = path.rsplit('/').next().unwrap_or(path);
    let suffix = if attempt <= 1 {
        " (copy)".to_string()
    } else {
        format!(" (copy {attempt})")
    };
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => format!("{stem}{suffix}.{extension}"),
        _ => format!("{name}{suffix}"),
    }
}

async fn rename_to_unique_copy_destination(
    destination_session: Option<&TransferSession>,
    job: &mut TransferJob,
) -> Result<(), UserFacingError> {
    let original_destination = job.destination.clone();
    for attempt in 1..=MAX_COPY_SUFFIX_ATTEMPTS {
        let candidate_name = copy_name_for_destination_attempt(&original_destination, attempt);
        job.destination = original_destination.clone();
        rename_destination(job, &candidate_name)?;
        if !destination_exists(destination_session, job).await? {
            return Ok(());
        }
    }
    job.destination = original_destination;
    Err(UserFacingError::new(
        ErrorCode::FileExists,
        "Destination already exists",
        "Choose another name and try again.",
    ))
}

/// Mode a part file is created with, when the source mode is known and will be
/// applied to the finished file anyway.
///
/// The part file already holds the real content, so creating it with the
/// default umask would let other accounts read a private file until the final
/// chmod. The owner keeps read/write so the transfer can be written and resumed.
fn part_file_mode(job: &TransferJob, source_mode: Option<u32>) -> Option<u32> {
    if !job.metadata_policy.preserve_permissions {
        return None;
    }
    source_mode.map(|mode| (mode & 0o777) | 0o600)
}

fn part_file_attributes(part_mode: Option<u32>) -> FileAttributes {
    let mut attributes = FileAttributes::empty();
    attributes.permissions = part_mode;
    attributes
}

#[cfg(unix)]
fn local_source_mode(metadata: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    Some(metadata.mode())
}

#[cfg(not(unix))]
fn local_source_mode(_metadata: &std::fs::Metadata) -> Option<u32> {
    None
}

async fn create_local_part(
    path: &LocalPath,
    part_mode: Option<u32>,
) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(mode) = part_mode {
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _unused = part_mode;
    options.open(path.as_str()).await
}

async fn upload_transfer(
    transfer_session: &TransferSessionSlot,
    sftp: &SftpSession,
    job: &TransferJob,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
    connection_key: &str,
) -> Result<(), UserFacingError> {
    let (TransferEndpoint::Local(source), TransferEndpoint::Remote(destination)) =
        (&job.source, &job.destination)
    else {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Invalid upload job",
            "The upload source or destination is invalid.",
        ));
    };
    let metadata = tokio::fs::symlink_metadata(source.as_str())
        .await
        .map_err(|error| local_transfer_error("Upload Item Unavailable", &error))?;
    if metadata.file_type().is_symlink() {
        return upload_symlink(transfer_session, sftp, job, event_tx, cancel).await;
    }
    if metadata.is_dir() {
        emit_transfer_running(event_tx, job, Some(0)).await?;
        create_remote_directory(transfer_session, sftp, destination, cancel).await?;
        preserve_upload_metadata(sftp, job, &metadata, event_tx).await;
        return Ok(());
    }
    if !metadata.is_file() {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Upload source is not a file",
            "Choose a regular file or directory to upload.",
        ));
    }
    let bytes_total = Some(metadata.len());
    emit_transfer_running(event_tx, job, bytes_total).await?;

    ensure_remote_parent_directory(transfer_session, sftp, destination, cancel).await?;
    let temporary_destination = remote_temporary_path(destination, job.id);
    let part_mode = part_file_mode(job, local_source_mode(&metadata));
    let mut destination_file = match sftp
        .open_with_flags_and_attributes(
            temporary_destination.as_str(),
            OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
            part_file_attributes(part_mode),
        )
        .await
    {
        Ok(file) => Ok(file),
        Err(open_err) => {
            if cleanup_remote_temp(sftp, &temporary_destination, event_tx, job.id, None).await {
                sftp.open_with_flags_and_attributes(
                    temporary_destination.as_str(),
                    OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                    part_file_attributes(part_mode),
                )
                .await
                .map_err(remote_destination_create_error)
            } else {
                Err(remote_destination_create_error(open_err))
            }
        }
    }?;
    emit_residual_temp_created(
        event_tx,
        ResidualTempRecord {
            connection_key: connection_key.to_string(),
            direction: job.direction,
            transfer_id: job.id,
            path: temporary_destination.as_str().to_string(),
            created_at: Timestamp::from_system_time(std::time::SystemTime::now()),
        },
    )
    .await;
    let copy_result = async {
        let mut source_file = tokio::fs::File::open(source.as_str())
            .await
            .map_err(|error| local_transfer_error("Upload Item Unavailable", &error))?;
        copy_file_chunks(
            &mut source_file,
            &mut destination_file,
            job.id,
            bytes_total,
            event_tx,
            cancel,
            0,
            None,
        )
        .await
    }
    .await;
    if let Err(error) = copy_result {
        cleanup_remote_temp(sftp, &temporary_destination, event_tx, job.id, Some(job.id)).await;
        return Err(error);
    }
    let commit_directory = destination
        .as_str()
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .unwrap_or("");
    if matches!(job.conflict_policy, ConflictPolicy::OverwriteAll) {
        // Proving the server accepts the atomic hardlink commit costs three
        // round trips; one success (or OpUnsupported) is enough for every
        // later file this session commits into the same directory.
        if !transfer_session.hardlink_commit_confirmed(commit_directory)
            && !transfer_session.hardlink_unsupported(commit_directory)
        {
            match verify_remote_hardlink(sftp, &temporary_destination, event_tx, job.id).await {
                Ok(true) => {
                    transfer_session.confirm_hardlink_commit(commit_directory.to_string());
                }
                Ok(false) => {
                    transfer_session.mark_hardlink_unsupported(commit_directory.to_string());
                }
                Err(error) => {
                    cleanup_remote_temp(
                        sftp,
                        &temporary_destination,
                        event_tx,
                        job.id,
                        Some(job.id),
                    )
                    .await;
                    return Err(error);
                }
            }
        }
        if let Err(error) = remove_remote_destination(sftp, destination).await {
            cleanup_remote_temp(sftp, &temporary_destination, event_tx, job.id, Some(job.id)).await;
            return Err(error);
        }
    }
    let commit_method = if transfer_session.hardlink_unsupported(commit_directory) {
        match sftp
            .rename(temporary_destination.as_str(), destination.as_str())
            .await
        {
            Ok(()) => RemoteCommitMethod::Rename,
            Err(error) => {
                cleanup_remote_temp(sftp, &temporary_destination, event_tx, job.id, Some(job.id))
                    .await;
                return Err(remote_destination_create_error(error));
            }
        }
    } else {
        match commit_remote_temp(sftp, &temporary_destination, destination).await {
            Ok(method) => method,
            Err(error) => {
                cleanup_remote_temp(sftp, &temporary_destination, event_tx, job.id, Some(job.id))
                    .await;
                return Err(error);
            }
        }
    };
    match commit_method {
        RemoteCommitMethod::Hardlink => {
            cleanup_remote_temp(sftp, &temporary_destination, event_tx, job.id, Some(job.id)).await;
        }
        RemoteCommitMethod::Rename => {
            emit_residual_temp_cleared(event_tx, job.id, temporary_destination.as_str()).await;
        }
    }
    preserve_upload_metadata(sftp, job, &metadata, event_tx).await;
    Ok(())
}

fn remote_temporary_path(destination: &RemotePath, transfer_id: TransferId) -> RemotePath {
    match destination.as_str().rsplit_once('/') {
        Some((parent, name)) => {
            let temporary_name = format!(".{name}.macsftp-part-{}", transfer_id.0);
            let trimmed_parent = parent.trim_end_matches('/');
            if trimmed_parent.is_empty() {
                RemotePath::new(format!("/{temporary_name}"))
            } else {
                RemotePath::new(format!("{trimmed_parent}/{temporary_name}"))
            }
        }
        None => RemotePath::new(format!(
            ".{}.macsftp-part-{}",
            destination.as_str(),
            transfer_id.0
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteCommitMethod {
    Hardlink,
    Rename,
}

async fn commit_remote_temp(
    sftp: &SftpSession,
    temporary: &RemotePath,
    destination: &RemotePath,
) -> Result<RemoteCommitMethod, UserFacingError> {
    match sftp
        .hardlink(temporary.as_str(), destination.as_str())
        .await
    {
        Ok(true) => Ok(RemoteCommitMethod::Hardlink),
        Ok(false) => sftp
            .rename(temporary.as_str(), destination.as_str())
            .await
            .map(|()| RemoteCommitMethod::Rename)
            .map_err(remote_destination_create_error),
        Err(SftpError::Status(status)) if status.status_code == StatusCode::OpUnsupported => sftp
            .rename(temporary.as_str(), destination.as_str())
            .await
            .map(|()| RemoteCommitMethod::Rename)
            .map_err(remote_destination_create_error),
        Err(error) => Err(remote_destination_create_error(error)),
    }
}

async fn verify_remote_hardlink(
    sftp: &SftpSession,
    temporary: &RemotePath,
    event_tx: &flume::Sender<AppEvent>,
    transfer_id: TransferId,
) -> Result<bool, UserFacingError> {
    let probe = RemotePath::new(format!("{}.commit-probe", temporary.as_str()));
    if !cleanup_remote_temp(sftp, &probe, event_tx, transfer_id, None).await {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Upload Preparation Failed",
            "A previous temporary upload file could not be removed. Retry the transfer.",
        )
        .with_retryable(true));
    }
    match sftp.hardlink(temporary.as_str(), probe.as_str()).await {
        Ok(true) => {
            if cleanup_remote_temp(sftp, &probe, event_tx, transfer_id, None).await {
                Ok(true)
            } else {
                Err(UserFacingError::new(
                    ErrorCode::Unknown,
                    "Upload Preparation Failed",
                    "A temporary upload file could not be cleaned up. Retry the transfer.",
                )
                .with_retryable(true))
            }
        }
        Ok(false) => Ok(false),
        Err(SftpError::Status(status)) if status.status_code == StatusCode::OpUnsupported => {
            Ok(false)
        }
        Err(error) => Err(transfer_error(
            ErrorCode::Unknown,
            "Atomic upload is not supported",
            "The server could not verify the required atomic upload commit. Try again.",
            sftp_status_guidance(&error),
        )),
    }
}

async fn cleanup_remote_temp(
    sftp: &SftpSession,
    temporary: &RemotePath,
    event_tx: &flume::Sender<AppEvent>,
    transfer_id: TransferId,
    residual_transfer_id: Option<TransferId>,
) -> bool {
    if !macsftp_core::is_valid_transfer_temp_path(temporary.as_str()) {
        warn!(
            path = temporary.as_str(),
            "refusing to remove remote temp file that does not match .macsftp-part- pattern"
        );
        return false;
    }
    let cleaned = match sftp.remove_file(temporary.as_str()).await {
        Ok(()) => true,
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => true,
        Err(error) => {
            emit_temporary_file_warning(
                event_tx,
                transfer_id,
                format!(
                    "Remote temporary file remains at {}: {error}",
                    temporary.as_str()
                ),
            )
            .await;
            false
        }
    };
    if cleaned && let Some(id) = residual_transfer_id {
        emit_residual_temp_cleared(event_tx, id, temporary.as_str()).await;
    }
    cleaned
}

fn local_temporary_path(destination: &LocalPath, transfer_id: TransferId) -> LocalPath {
    let path = std::path::Path::new(destination.as_str());
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| "download".into());
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new(""));
    LocalPath::new(
        parent
            .join(format!(".{name}.macsftp-part-{}", transfer_id.0))
            .display()
            .to_string(),
    )
}

async fn cleanup_local_temp(
    temporary: &LocalPath,
    event_tx: &flume::Sender<AppEvent>,
    transfer_id: TransferId,
    residual_transfer_id: Option<TransferId>,
) -> bool {
    if !macsftp_core::is_valid_transfer_temp_path(temporary.as_str()) {
        warn!(
            path = temporary.as_str(),
            "refusing to remove local temp file that does not match .macsftp-part- pattern"
        );
        return false;
    }
    let cleaned = match tokio::fs::remove_file(temporary.as_str()).await {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            emit_temporary_file_warning(
                event_tx,
                transfer_id,
                format!(
                    "Local temporary file remains at {}: {error}",
                    temporary.as_str()
                ),
            )
            .await;
            false
        }
    };
    if cleaned && let Some(id) = residual_transfer_id {
        emit_residual_temp_cleared(event_tx, id, temporary.as_str()).await;
    }
    cleaned
}

async fn commit_local_temp(
    temporary: &LocalPath,
    destination: &LocalPath,
) -> Result<(), UserFacingError> {
    tokio::fs::hard_link(temporary.as_str(), destination.as_str())
        .await
        .map_err(local_destination_create_error)
}

async fn commit_download_temp(
    temporary: &LocalPath,
    destination: &LocalPath,
    overwrite: bool,
) -> Result<(), UserFacingError> {
    if !overwrite {
        return commit_local_temp(temporary, destination).await;
    }
    if let Ok(metadata) = tokio::fs::symlink_metadata(destination.as_str()).await
        && metadata.is_dir()
    {
        return Err(UserFacingError::new(
            ErrorCode::FileExists,
            "Destination Changed Type",
            "The destination path is a folder, but the server item is a file. Resolve the conflict manually.",
        ));
    }
    tokio::fs::rename(temporary.as_str(), destination.as_str())
        .await
        .map_err(|error| local_transfer_error("Downloaded File Commit Failed", &error))
}

async fn create_download_symlink(
    destination: &LocalPath,
    target: &str,
    overwrite: bool,
    transfer_id: TransferId,
    event_tx: &flume::Sender<AppEvent>,
) -> Result<(), UserFacingError> {
    if !overwrite {
        return tokio::fs::symlink(target, destination.as_str())
            .await
            .map_err(|error| local_transfer_error("Local Link Creation Failed", &error));
    }
    if let Ok(metadata) = tokio::fs::symlink_metadata(destination.as_str()).await
        && metadata.is_dir()
    {
        return Err(UserFacingError::new(
            ErrorCode::FileExists,
            "Destination Changed Type",
            "The destination path is a folder, but the server item is a link. Resolve the conflict manually.",
        ));
    }
    let temporary = local_temporary_path(destination, transfer_id);
    if !cleanup_local_temp(&temporary, event_tx, transfer_id, None).await {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Download Preparation Failed",
            "A stale temporary link could not be removed.",
        ));
    }
    tokio::fs::symlink(target, temporary.as_str())
        .await
        .map_err(|error| local_transfer_error("Local Link Creation Failed", &error))?;
    if let Err(error) = tokio::fs::rename(temporary.as_str(), destination.as_str()).await {
        cleanup_local_temp(&temporary, event_tx, transfer_id, None).await;
        return Err(local_transfer_error(
            "Local Link Replacement Failed",
            &error,
        ));
    }
    Ok(())
}

async fn verify_local_hardlink(
    temporary: &LocalPath,
    event_tx: &flume::Sender<AppEvent>,
    transfer_id: TransferId,
) -> Result<(), UserFacingError> {
    let probe = LocalPath::new(format!("{}.commit-probe", temporary.as_str()));
    if !cleanup_local_temp(&probe, event_tx, transfer_id, None).await {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Download Preparation Failed",
            "A previous temporary download file could not be removed. Retry the transfer.",
        )
        .with_retryable(true));
    }
    match tokio::fs::hard_link(temporary.as_str(), probe.as_str()).await {
        Ok(()) => {
            if cleanup_local_temp(&probe, event_tx, transfer_id, None).await {
                Ok(())
            } else {
                Err(UserFacingError::new(
                    ErrorCode::Unknown,
                    "Download Preparation Failed",
                    "A temporary download file could not be cleaned up. Retry the transfer.",
                )
                .with_retryable(true))
            }
        }
        Err(error) => Err(local_transfer_error(
            "Atomic download is not supported",
            &error,
        )),
    }
}

async fn ensure_remote_parent_directory(
    transfer_session: &TransferSessionSlot,
    sftp: &SftpSession,
    destination: &macsftp_core::RemotePath,
    cancel: &CancellationToken,
) -> Result<(), UserFacingError> {
    let Some(parent) = destination
        .as_str()
        .rsplit_once('/')
        .map(|(parent, _)| parent)
    else {
        return Ok(());
    };
    if parent.is_empty() {
        return Ok(());
    }
    create_remote_directory(
        transfer_session,
        sftp,
        &macsftp_core::RemotePath::new(parent),
        cancel,
    )
    .await
}

async fn create_remote_directory(
    transfer_session: &TransferSessionSlot,
    sftp: &SftpSession,
    directory: &macsftp_core::RemotePath,
    cancel: &CancellationToken,
) -> Result<(), UserFacingError> {
    if transfer_session.directory_verified(directory.as_str()) {
        return Ok(());
    }
    // Every file in a plan asks for a parent the previous files already
    // created. One stat on the full path settles that, where the walk below
    // would stat each component. On a miss the walk still runs unchanged, so
    // the extra failure-path round trip only lands on the first file.
    if !cancel.is_cancelled()
        && let Ok(metadata) = sftp.metadata(directory.as_str()).await
        && metadata.file_type() == SftpFileType::Dir
    {
        transfer_session.mark_directory_verified(directory.as_str().to_string());
        let mut ancestor = if directory.as_str().starts_with('/') {
            "/".to_string()
        } else {
            String::new()
        };
        for component in directory.as_str().split('/').filter(|c| !c.is_empty()) {
            if !ancestor.is_empty() && !ancestor.ends_with('/') {
                ancestor.push('/');
            }
            ancestor.push_str(component);
            transfer_session.mark_directory_verified(ancestor.clone());
        }
        return Ok(());
    }
    let mut current = if directory.as_str().starts_with('/') {
        "/".to_string()
    } else {
        String::new()
    };
    for component in directory
        .as_str()
        .split('/')
        .filter(|component| !component.is_empty())
    {
        if !current.is_empty() && !current.ends_with('/') {
            current.push('/');
        }
        current.push_str(component);
        if cancel.is_cancelled() {
            return Err(cancelled_transfer_error());
        }
        match sftp.metadata(current.clone()).await {
            Ok(metadata) => {
                if metadata.file_type() == SftpFileType::Dir {
                    transfer_session.mark_directory_verified(current.clone());
                }
            }
            Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                match sftp.create_dir(current.clone()).await {
                    Ok(()) => {
                        transfer_session.mark_directory_verified(current.clone());
                        transfer_session.mark_directory_created(current.clone());
                    }
                    Err(SftpError::Status(status)) if status.status_code == StatusCode::Failure => {
                        sftp.metadata(current.clone()).await.map(|_| ()).map_err(|error| {
                            transfer_error(
                                ErrorCode::Unknown,
                                "Server Folder Creation Failed",
                                "The remote directory could not be created. Check permissions and try again.",
                                sftp_status_guidance(&error),
                            )
                        })?;
                    }
                    Err(error) => {
                        return Err(transfer_error(
                            ErrorCode::Unknown,
                            "Server Folder Creation Failed",
                            "The remote directory could not be created. Check permissions and try again.",
                            sftp_status_guidance(&error),
                        ));
                    }
                }
            }
            Err(error) => {
                return Err(transfer_error(
                    ErrorCode::Unknown,
                    "Server Folder Unavailable",
                    "The remote destination could not be checked. Try again.",
                    sftp_status_guidance(&error),
                ));
            }
        }
    }
    Ok(())
}

async fn ensure_remote_parent_directory_raw(
    transfer_session: &TransferSessionSlot,
    raw: &RawSftpSession,
    destination: &macsftp_core::RemotePath,
    cancel: &CancellationToken,
) -> Result<(), UserFacingError> {
    let Some(parent) = destination
        .as_str()
        .rsplit_once('/')
        .map(|(parent, _)| parent)
    else {
        return Ok(());
    };
    if parent.is_empty() {
        return Ok(());
    }
    create_remote_directory_raw(
        transfer_session,
        raw,
        &macsftp_core::RemotePath::new(parent),
        cancel,
    )
    .await
}

async fn create_remote_directory_raw(
    transfer_session: &TransferSessionSlot,
    raw: &RawSftpSession,
    directory: &macsftp_core::RemotePath,
    cancel: &CancellationToken,
) -> Result<(), UserFacingError> {
    if transfer_session.directory_verified(directory.as_str()) {
        return Ok(());
    }
    // Every file in a plan asks for a parent the previous files already
    // created. One stat on the full path settles that, where the walk below
    // would stat each component. On a miss the walk still runs unchanged, so
    // the extra failure-path round trip only lands on the first file.
    if !cancel.is_cancelled()
        && let Ok(attrs) = raw.stat(directory.as_str().to_string()).await
        && attrs.attrs.file_type() == SftpFileType::Dir
    {
        transfer_session.mark_directory_verified(directory.as_str().to_string());
        let mut ancestor = if directory.as_str().starts_with('/') {
            "/".to_string()
        } else {
            String::new()
        };
        for component in directory.as_str().split('/').filter(|c| !c.is_empty()) {
            if !ancestor.is_empty() && !ancestor.ends_with('/') {
                ancestor.push('/');
            }
            ancestor.push_str(component);
            transfer_session.mark_directory_verified(ancestor.clone());
        }
        return Ok(());
    }
    let mut current = if directory.as_str().starts_with('/') {
        "/".to_string()
    } else {
        String::new()
    };
    let components = directory
        .as_str()
        .split('/')
        .filter(|component| !component.is_empty());
    for component in components {
        if cancel.is_cancelled() {
            return Err(cancelled_transfer_error());
        }
        if !current.is_empty() && !current.ends_with('/') {
            current.push('/');
        }
        current.push_str(component);
        if transfer_session.directory_verified(&current) {
            continue;
        }
        if cancel.is_cancelled() {
            return Err(cancelled_transfer_error());
        }
        match raw.stat(current.clone()).await {
            Ok(attrs) => {
                if attrs.attrs.file_type() == SftpFileType::Dir {
                    transfer_session.mark_directory_verified(current.clone());
                }
            }
            Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                match raw.mkdir(current.clone(), FileAttributes::empty()).await {
                    Ok(_) => {
                        transfer_session.mark_directory_verified(current.clone());
                        transfer_session.mark_directory_created(current.clone());
                    }
                    Err(SftpError::Status(status)) if status.status_code == StatusCode::Failure => {
                        raw.stat(current.clone()).await.map(|_| ()).map_err(|error| {
                            transfer_error(
                                ErrorCode::Unknown,
                                "Server Folder Creation Failed",
                                "The remote directory could not be created. Check permissions and try again.",
                                sftp_status_guidance(&error),
                            )
                        })?;
                        transfer_session.mark_directory_verified(current.clone());
                    }
                    Err(error) => {
                        return Err(transfer_error(
                            ErrorCode::Unknown,
                            "Server Folder Creation Failed",
                            "The remote directory could not be created. Check permissions and try again.",
                            sftp_status_guidance(&error),
                        ));
                    }
                }
            }
            Err(error) => {
                return Err(transfer_error(
                    ErrorCode::Unknown,
                    "Server Folder Unavailable",
                    "The remote destination could not be checked. Try again.",
                    sftp_status_guidance(&error),
                ));
            }
        }
    }
    Ok(())
}

async fn cleanup_remote_temp_raw(
    raw: &RawSftpSession,
    temporary: &RemotePath,
    event_tx: &flume::Sender<AppEvent>,
    transfer_id: TransferId,
    residual_transfer_id: Option<TransferId>,
) -> bool {
    let cleaned = match raw.remove(temporary.as_str()).await {
        Ok(_) => true,
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => true,
        Err(error) => {
            emit_temporary_file_warning(
                event_tx,
                transfer_id,
                format!(
                    "Remote temporary file remains at {}: {error}",
                    temporary.as_str()
                ),
            )
            .await;
            false
        }
    };
    if cleaned && let Some(id) = residual_transfer_id {
        emit_residual_temp_cleared(event_tx, id, temporary.as_str()).await;
    }
    cleaned
}

async fn commit_remote_temp_raw_with_facts(
    transfer_session: &TransferSessionSlot,
    raw: &RawSftpSession,
    temporary: &RemotePath,
    destination: &RemotePath,
) -> Result<RemoteCommitMethod, UserFacingError> {
    let commit_directory = destination
        .as_str()
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .unwrap_or("");
    if transfer_session.hardlink_unsupported(commit_directory) {
        return raw
            .rename(temporary.as_str(), destination.as_str())
            .await
            .map(|_| RemoteCommitMethod::Rename)
            .map_err(remote_destination_create_error);
    }
    match raw.hardlink(temporary.as_str(), destination.as_str()).await {
        Ok(_) => Ok(RemoteCommitMethod::Hardlink),
        Err(SftpError::Status(status)) if status.status_code == StatusCode::OpUnsupported => {
            transfer_session.mark_hardlink_unsupported(commit_directory.to_string());
            raw.rename(temporary.as_str(), destination.as_str())
                .await
                .map(|_| RemoteCommitMethod::Rename)
                .map_err(remote_destination_create_error)
        }
        Err(error) => Err(remote_destination_create_error(error)),
    }
}

async fn verify_remote_hardlink_raw(
    raw: &RawSftpSession,
    temporary: &RemotePath,
    event_tx: &flume::Sender<AppEvent>,
    transfer_id: TransferId,
) -> Result<bool, UserFacingError> {
    let probe = RemotePath::new(format!("{}.commit-probe", temporary.as_str()));
    if !cleanup_remote_temp_raw(raw, &probe, event_tx, transfer_id, None).await {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Upload Preparation Failed",
            "A previous temporary upload file could not be removed. Retry the transfer.",
        )
        .with_retryable(true));
    }
    match raw.hardlink(temporary.as_str(), probe.as_str()).await {
        Ok(_) => {
            if cleanup_remote_temp_raw(raw, &probe, event_tx, transfer_id, None).await {
                Ok(true)
            } else {
                Err(UserFacingError::new(
                    ErrorCode::Unknown,
                    "Upload Preparation Failed",
                    "A temporary upload file could not be cleaned up. Retry the transfer.",
                )
                .with_retryable(true))
            }
        }
        Err(SftpError::Status(status)) if status.status_code == StatusCode::OpUnsupported => {
            Ok(false)
        }
        Err(error) => Err(transfer_error(
            ErrorCode::Unknown,
            "Atomic upload is not supported",
            "The server could not verify the required atomic upload commit. Try again.",
            sftp_status_guidance(&error),
        )),
    }
}

async fn prepare_remote_overwrite_raw(
    transfer_session: &TransferSessionSlot,
    raw: &RawSftpSession,
    job: &TransferJob,
    destination: &RemotePath,
    temporary_destination: &RemotePath,
    event_tx: &flume::Sender<AppEvent>,
) -> Result<(), UserFacingError> {
    if !matches!(job.conflict_policy, ConflictPolicy::OverwriteAll) {
        return Ok(());
    }
    let commit_directory = destination
        .as_str()
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .unwrap_or("");
    if !transfer_session.hardlink_commit_confirmed(commit_directory)
        && !transfer_session.hardlink_unsupported(commit_directory)
    {
        match verify_remote_hardlink_raw(raw, temporary_destination, event_tx, job.id).await {
            Ok(true) => {
                transfer_session.confirm_hardlink_commit(commit_directory.to_string());
            }
            Ok(false) => {
                transfer_session.mark_hardlink_unsupported(commit_directory.to_string());
            }
            Err(error) => {
                cleanup_remote_temp_raw(raw, temporary_destination, event_tx, job.id, Some(job.id))
                    .await;
                return Err(error);
            }
        }
    }
    if let Err(error) = remove_remote_destination_raw(raw, destination).await {
        cleanup_remote_temp_raw(raw, temporary_destination, event_tx, job.id, Some(job.id)).await;
        return Err(error);
    }
    Ok(())
}

async fn remove_remote_destination_raw(
    raw: &RawSftpSession,
    destination: &RemotePath,
) -> Result<(), UserFacingError> {
    match raw.remove(destination.as_str()).await {
        Ok(_) => Ok(()),
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(()),
        Err(error) => Err(transfer_error(
            ErrorCode::Unknown,
            "Server File Replacement Failed",
            "The existing remote file could not be removed. Check permissions and try again.",
            sftp_status_guidance(&error),
        )),
    }
}

async fn preserve_upload_metadata_raw(
    raw: &RawSftpSession,
    job: &TransferJob,
    source_metadata: &std::fs::Metadata,
    event_tx: &flume::Sender<AppEvent>,
) {
    let TransferEndpoint::Remote(destination) = &job.destination else {
        return;
    };
    let mut attributes = FileAttributes::empty();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        if job.metadata_policy.preserve_permissions {
            attributes.permissions = Some(source_metadata.mode());
        }
    }
    if job.metadata_policy.preserve_mtime {
        attributes.mtime = source_metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|duration| u32::try_from(duration.as_secs()).ok());
    }
    if attributes.permissions.is_none() && attributes.mtime.is_none() {
        return;
    }
    if let Err(error) = raw.setstat(destination.as_str(), attributes).await {
        emit_metadata_warning(event_tx, job.id, error.to_string()).await;
    }
}

async fn upload_symlink_raw(
    transfer_session: &TransferSessionSlot,
    raw: &RawSftpSession,
    job: &TransferJob,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
) -> Result<(), UserFacingError> {
    let (TransferEndpoint::Local(source), TransferEndpoint::Remote(destination)) =
        (&job.source, &job.destination)
    else {
        return Err(UserFacingError::new(
            ErrorCode::UnsupportedSymlink,
            "Invalid symlink upload",
            "The symlink source or remote destination is invalid.",
        ));
    };
    emit_transfer_running(event_tx, job, Some(0)).await?;
    if cancel.is_cancelled() {
        return Err(cancelled_transfer_error());
    }
    let target = tokio::fs::read_link(source.as_str())
        .await
        .map_err(|error| local_transfer_error("Link Destination Unavailable", &error))?;
    ensure_remote_parent_directory_raw(transfer_session, raw, destination, cancel).await?;
    if matches!(job.conflict_policy, ConflictPolicy::OverwriteAll) {
        remove_remote_destination_raw(raw, destination).await?;
    }
    raw.symlink(target.display().to_string(), destination.as_str())
        .await
        .map(|_| ())
        .map_err(|error| {
            transfer_error(
                ErrorCode::UnsupportedSymlink,
                "Server Link Creation Failed",
                "The remote symlink could not be created. Check server support and try again.",
                sftp_status_guidance(&error),
            )
        })
}

#[allow(clippy::too_many_arguments)]
async fn upload_single_file_pipelined(
    transfer_session: &TransferSessionSlot,
    raw: &Arc<RawSftpSession>,
    chunk_size: u32,
    job: &TransferJob,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
    stop_reason: &AtomicU8,
    resume_checkpoint: Option<&ResumeCheckpoint>,
    bandwidth: &Arc<BandwidthLimiter>,
    pause_snapshot: &mut PauseSnapshot,
    connection_key: &str,
) -> Result<(), UserFacingError> {
    let (TransferEndpoint::Local(source), TransferEndpoint::Remote(destination)) =
        (&job.source, &job.destination)
    else {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Invalid upload job",
            "The upload source or destination is invalid.",
        ));
    };
    let metadata = tokio::fs::symlink_metadata(source.as_str())
        .await
        .map_err(|error| local_transfer_error("Upload Item Unavailable", &error))?;
    if metadata.file_type().is_symlink() {
        return upload_symlink_raw(transfer_session, raw, job, event_tx, cancel).await;
    }
    if metadata.is_dir() {
        emit_transfer_running(event_tx, job, Some(0)).await?;
        create_remote_directory_raw(transfer_session, raw, destination, cancel).await?;
        preserve_upload_metadata_raw(raw, job, &metadata, event_tx).await;
        return Ok(());
    }
    if !metadata.is_file() {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Upload source is not a file",
            "Choose a regular file or directory to upload.",
        ));
    }
    let source_size = metadata.len();
    let source_mtime = metadata
        .modified()
        .ok()
        .map(|modified| Timestamp::from_system_time(modified).truncated_to_secs());
    let bytes_total = Some(source_size);
    emit_transfer_running(event_tx, job, bytes_total).await?;

    ensure_remote_parent_directory_raw(transfer_session, raw, destination, cancel).await?;
    let temporary_destination = remote_temporary_path(destination, job.id);
    let part_mode = part_file_mode(job, local_source_mode(&metadata));

    // Verified byte-offset resume: only reuse the existing remote part file if
    // source (size, mtime) matches the checkpoint and the part file is at least
    // `committed_offset` bytes long.
    let mut start_offset = 0u64;
    let mut resume_packet = None;
    if let Some(checkpoint) = resume_checkpoint
        && checkpoint.part_path == temporary_destination.as_str()
        && checkpoint.committed_offset > 0
        && checkpoint.committed_offset <= source_size
        && checkpoint.source_size == source_size
        && checkpoint.source_mtime == source_mtime
        && let Ok(part_attrs) = raw.lstat(temporary_destination.as_str()).await
        && part_attrs.attrs.file_type() == SftpFileType::File
        && part_attrs.attrs.size.unwrap_or(0) >= checkpoint.committed_offset
        && let Ok(packet) = raw
            .open(
                temporary_destination.as_str(),
                OpenFlags::WRITE,
                FileAttributes::empty(),
            )
            .await
    {
        let part_len = part_attrs.attrs.size.unwrap_or(0);
        let truncate_result: Result<(), _> = if part_len > checkpoint.committed_offset {
            let mut trunc = FileAttributes::empty();
            trunc.size = Some(checkpoint.committed_offset);
            raw.setstat(temporary_destination.as_str(), trunc)
                .await
                .map(|_| ())
        } else {
            Ok(())
        };
        match truncate_result {
            Ok(()) => {
                start_offset = checkpoint.committed_offset;
                resume_packet = Some(packet);
            }
            Err(error) => {
                warn!(error = %error, "failed to truncate upload part for resume; restarting");
                if let Err(close_error) = raw.close(packet.handle).await {
                    warn!(error = %close_error, "failed to close unusable upload part handle");
                }
            }
        }
    }
    let handle_packet = match resume_packet {
        Some(packet) => packet,
        None => match raw
            .open(
                temporary_destination.as_str(),
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                part_file_attributes(part_mode),
            )
            .await
        {
            Ok(packet) => Ok(packet),
            Err(open_err) => {
                // A previous attempt of this job may have left a temporary file.
                // Clean it up and retry opening.
                if cleanup_remote_temp_raw(raw, &temporary_destination, event_tx, job.id, None)
                    .await
                {
                    raw.open(
                        temporary_destination.as_str(),
                        OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                        part_file_attributes(part_mode),
                    )
                    .await
                    .map_err(remote_destination_create_error)
                } else {
                    Err(remote_destination_create_error(open_err))
                }
            }
        }?,
    };
    let handle = handle_packet.handle;
    if start_offset == 0 {
        emit_residual_temp_created(
            event_tx,
            ResidualTempRecord {
                connection_key: connection_key.to_string(),
                direction: job.direction,
                transfer_id: job.id,
                path: temporary_destination.as_str().to_string(),
                created_at: Timestamp::from_system_time(std::time::SystemTime::now()),
            },
        )
        .await;
    }
    let committed_tracker = Arc::new(AtomicU64::new(start_offset));
    let copy_result = async {
        let mut source_file = tokio::fs::File::open(source.as_str())
            .await
            .map_err(|error| local_transfer_error("Upload Item Unavailable", &error))?;
        if start_offset > 0 {
            source_file
                .seek(std::io::SeekFrom::Start(start_offset))
                .await
                .map_err(|error| local_transfer_error("Upload Item Unavailable", &error))?;
        }

        let writer = crate::pipelined_writer::PipelinedUploadWriter::new(
            raw.clone(),
            handle.clone(),
            bytes_total,
        )
        .with_chunk_size(chunk_size)
        .with_window_capacity(crate::pipelined_writer::optimal_window_capacity(chunk_size))
        .with_start_offset(start_offset)
        .with_bandwidth_limiter(Arc::clone(bandwidth))
        .with_committed_offset(Arc::clone(&committed_tracker));

        let upload_result = writer
            .upload_from(&mut source_file, job.id, event_tx, cancel)
            .await;

        if let Err(close_error) = raw.close(handle).await {
            warn!(error = %close_error, "failed to close remote file handle after upload");
            if upload_result.is_ok() {
                return Err(transfer_error(
                    ErrorCode::Unknown,
                    "Transfer Write Failed",
                    "The remote file could not be closed after writing.",
                    sftp_status_guidance(&close_error),
                ));
            }
        }
        upload_result.map(|_| ())
    }
    .await;
    if let Err(error) = copy_result {
        if error.code == ErrorCode::Cancelled && is_pause_requested(stop_reason) {
            let committed = committed_tracker.load(Ordering::Acquire);
            pause_snapshot.bytes_done = committed;
            pause_snapshot.bytes_total = bytes_total;
            pause_snapshot.checkpoint = Some(ResumeCheckpoint {
                part_path: temporary_destination.as_str().to_string(),
                committed_offset: committed,
                source_size,
                source_mtime,
            });
            return Err(error);
        }
        cleanup_remote_temp_raw(raw, &temporary_destination, event_tx, job.id, Some(job.id)).await;
        return Err(error);
    }
    prepare_remote_overwrite_raw(
        transfer_session,
        raw,
        job,
        destination,
        &temporary_destination,
        event_tx,
    )
    .await?;
    let commit_method = match commit_remote_temp_raw_with_facts(
        transfer_session,
        raw,
        &temporary_destination,
        destination,
    )
    .await
    {
        Ok(method) => method,
        Err(error) => {
            cleanup_remote_temp_raw(raw, &temporary_destination, event_tx, job.id, Some(job.id))
                .await;
            return Err(error);
        }
    };
    match commit_method {
        RemoteCommitMethod::Hardlink => {
            cleanup_remote_temp_raw(raw, &temporary_destination, event_tx, job.id, Some(job.id))
                .await;
        }
        RemoteCommitMethod::Rename => {
            emit_residual_temp_cleared(event_tx, job.id, temporary_destination.as_str()).await;
        }
    }
    preserve_upload_metadata_raw(raw, job, &metadata, event_tx).await;
    Ok(())
}

async fn preserve_remote_attrs_raw(
    raw: &RawSftpSession,
    job: &TransferJob,
    source_attrs: &FileAttributes,
    event_tx: &flume::Sender<AppEvent>,
) {
    let TransferEndpoint::Remote(destination) = &job.destination else {
        return;
    };
    let mut attributes = FileAttributes::empty();
    if job.metadata_policy.preserve_permissions
        && let Some(permissions) = source_attrs.permissions
    {
        let safe_permissions = permissions & 0o777;
        let mode = if source_attrs.file_type() == SftpFileType::Dir {
            safe_permissions | 0o700
        } else {
            safe_permissions
        };
        attributes.permissions = Some(mode);
    }
    if job.metadata_policy.preserve_mtime {
        attributes.mtime = source_attrs.mtime;
    }
    if attributes.permissions.is_none() && attributes.mtime.is_none() {
        return;
    }
    if let Err(error) = raw.setstat(destination.as_str(), attributes).await {
        emit_metadata_warning(event_tx, job.id, error.to_string()).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn remote_relay_symlink(
    source_session: &TransferSessionSlot,
    dest_session: &TransferSessionSlot,
    dest_raw: &RawSftpSession,
    job: &TransferJob,
    source: &RemotePath,
    destination: &RemotePath,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
    same_server: bool,
) -> Result<(), UserFacingError> {
    if same_server
        && normalize_remote_path(source.as_str()) == normalize_remote_path(destination.as_str())
    {
        return Err(UserFacingError::new(
            ErrorCode::FileExists,
            "Source and Destination Are the Same Link",
            "Choose Rename or Keep Both to create a duplicate link, or choose a different destination folder.",
        ));
    }
    emit_transfer_running(event_tx, job, Some(0)).await?;
    if cancel.is_cancelled() {
        return Err(cancelled_transfer_error());
    }
    let target = source_session
        .session()
        .read_link(source.as_str())
        .await
        .map_err(|error| {
            transfer_error(
                ErrorCode::UnsupportedSymlink,
                "Server Link Unavailable",
                "The remote symlink target could not be read. Check server support and try again.",
                sftp_status_guidance(&error),
            )
        })?;
    if target.is_empty() || target.chars().any(is_bidi_or_control) {
        return Err(UserFacingError::new(
            ErrorCode::UnsupportedSymlink,
            "Unsafe Link Target",
            "The remote symlink target contains unsafe characters and cannot be copied.",
        ));
    }
    ensure_remote_parent_directory_raw(dest_session, dest_raw, destination, cancel).await?;
    if matches!(job.conflict_policy, ConflictPolicy::OverwriteAll) {
        remove_remote_destination_raw(dest_raw, destination).await?;
    }
    dest_raw
        .symlink(target, destination.as_str())
        .await
        .map(|_| ())
        .map_err(|error| {
            transfer_error(
                ErrorCode::UnsupportedSymlink,
                "Server Link Creation Failed",
                "The remote symlink could not be created. Check server support and try again.",
                sftp_status_guidance(&error),
            )
        })
}

#[allow(clippy::too_many_arguments)]
async fn remote_relay_transfer(
    source_session: &TransferSessionSlot,
    dest_session: &TransferSessionSlot,
    job: &TransferJob,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
    bandwidth: &Arc<BandwidthLimiter>,
    dest_host_port: &str,
    same_server: bool,
    resume_checkpoint: Option<&ResumeCheckpoint>,
    stop_reason: &AtomicU8,
    pause_snapshot: &mut PauseSnapshot,
) -> Result<(), UserFacingError> {
    let (TransferEndpoint::Remote(source), TransferEndpoint::Remote(destination)) =
        (&job.source, &job.destination)
    else {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Invalid Remote Transfer Job",
            "Server-to-server transfers require remote source and destination paths.",
        ));
    };
    let (
        TransferSession::Raw {
            session: source_raw,
            chunk_size: source_chunk_size,
            ..
        },
        TransferSession::Raw {
            session: dest_raw,
            chunk_size: dest_chunk_size,
            ..
        },
    ) = (source_session.session(), dest_session.session())
    else {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Invalid Relay Session",
            "Server-to-server transfers require raw pipelined SFTP sessions.",
        ));
    };

    let source_attrs = source_raw
        .lstat(source.as_str())
        .await
        .map(|attrs| attrs.attrs)
        .map_err(|error| {
            transfer_error(
                ErrorCode::Unknown,
                "Server Item Unavailable",
                "The remote source could not be read. Check permissions and try again.",
                sftp_status_guidance(&error),
            )
        })?;

    if source_attrs.file_type() == SftpFileType::Symlink {
        return remote_relay_symlink(
            source_session,
            dest_session,
            dest_raw,
            job,
            source,
            destination,
            event_tx,
            cancel,
            same_server,
        )
        .await;
    }
    if source_attrs.file_type() == SftpFileType::Dir {
        if same_server && is_same_or_descendant_remote_path(source, destination) {
            return Err(UserFacingError::new(
                ErrorCode::Unknown,
                "Cannot Copy Folder Into Itself",
                "The destination folder is the same as or inside the folder you are copying. Choose a different destination folder.",
            ));
        }
        emit_transfer_running(event_tx, job, Some(0)).await?;
        create_remote_directory_raw(dest_session, dest_raw, destination, cancel).await?;
        preserve_remote_attrs_raw(dest_raw, job, &source_attrs, event_tx).await;
        return Ok(());
    }
    if is_unsupported_remote_file(&source_attrs) {
        skip_unsupported_remote_file(event_tx, job, source).await;
        return Err(unsupported_file_type_error());
    }
    if same_server
        && normalize_remote_path(source.as_str()) == normalize_remote_path(destination.as_str())
    {
        return Err(UserFacingError::new(
            ErrorCode::FileExists,
            "Source and Destination Are the Same File",
            "Choose Rename or Keep Both to create a duplicate, or choose a different destination folder.",
        ));
    }

    let bytes_total = source_attrs.size;
    emit_transfer_running(event_tx, job, bytes_total).await?;

    ensure_remote_parent_directory_raw(dest_session, dest_raw, destination, cancel).await?;
    let temporary_destination = remote_temporary_path(destination, job.id);
    let part_mode = part_file_mode(job, source_attrs.permissions);
    let source_size = bytes_total.unwrap_or(0);
    let source_mtime = source_attrs
        .mtime
        .map(|seconds| Timestamp::from_secs_since_epoch(u64::from(seconds)).truncated_to_secs());
    let mut start_offset = 0u64;
    let mut resumed_handle = None;
    if let Some(checkpoint) = resume_checkpoint
        && checkpoint.part_path == temporary_destination.as_str()
        && checkpoint.committed_offset > 0
        && checkpoint.committed_offset <= source_size
        && checkpoint.source_size == source_size
        && checkpoint.source_mtime == source_mtime
        && let Ok(part_attrs) = dest_raw.lstat(temporary_destination.as_str()).await
        && part_attrs.attrs.file_type() == SftpFileType::File
        && part_attrs.attrs.size.unwrap_or(0) >= checkpoint.committed_offset
        && let Ok(packet) = dest_raw
            .open(
                temporary_destination.as_str(),
                OpenFlags::WRITE,
                FileAttributes::empty(),
            )
            .await
    {
        let part_len = part_attrs.attrs.size.unwrap_or(0);
        let truncate_result: Result<(), _> = if part_len > checkpoint.committed_offset {
            let mut trunc = FileAttributes::empty();
            trunc.size = Some(checkpoint.committed_offset);
            dest_raw
                .setstat(temporary_destination.as_str(), trunc)
                .await
                .map(|_| ())
        } else {
            Ok(())
        };
        match truncate_result {
            Ok(()) => {
                start_offset = checkpoint.committed_offset;
                resumed_handle = Some(packet.handle);
            }
            Err(error) => {
                warn!(error = %error, "failed to truncate relay part for resume; restarting");
                if let Err(close_error) = dest_raw.close(packet.handle).await {
                    warn!(error = %close_error, "failed to close unusable relay part handle");
                }
            }
        }
    }
    let dest_handle = match resumed_handle {
        Some(handle) => handle,
        None => {
            match dest_raw
                .open(
                    temporary_destination.as_str(),
                    OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                    part_file_attributes(part_mode),
                )
                .await
            {
                Ok(packet) => Ok(packet),
                Err(open_err) => {
                    if cleanup_remote_temp_raw(
                        dest_raw,
                        &temporary_destination,
                        event_tx,
                        job.id,
                        None,
                    )
                    .await
                    {
                        dest_raw
                            .open(
                                temporary_destination.as_str(),
                                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                                part_file_attributes(part_mode),
                            )
                            .await
                            .map_err(remote_destination_create_error)
                    } else {
                        Err(remote_destination_create_error(open_err))
                    }
                }
            }?
            .handle
        }
    };
    if start_offset == 0 {
        emit_residual_temp_created(
            event_tx,
            ResidualTempRecord {
                connection_key: dest_host_port.to_string(),
                direction: TransferDirection::RemoteTransfer,
                transfer_id: job.id,
                path: temporary_destination.as_str().to_string(),
                created_at: Timestamp::from_system_time(std::time::SystemTime::now()),
            },
        )
        .await;
    }

    let relay_chunk_size = (*source_chunk_size).min(*dest_chunk_size).max(1);
    let relay_committed_offset = Arc::new(AtomicU64::new(start_offset));
    let relay_result = async {
        let source_handle_packet = source_raw
            .open(source.as_str(), OpenFlags::READ, FileAttributes::empty())
            .await
            .map_err(|error| {
                transfer_error(
                    ErrorCode::Unknown,
                    "Server File Unavailable",
                    "The remote source file could not be opened. Check permissions and try again.",
                    sftp_status_guidance(&error),
                )
            })?;
        let source_handle = source_handle_packet.handle;

        let stream_result = relay_sftp_stream(
            source_raw,
            &source_handle,
            dest_raw,
            &dest_handle,
            relay_chunk_size,
            bytes_total,
            job.id,
            event_tx,
            cancel,
            bandwidth,
            start_offset,
            Arc::clone(&relay_committed_offset),
        )
        .await;

        if let Err(close_err) = source_raw.close(source_handle).await {
            warn!(error = %close_err, "failed to close source remote file handle after relay");
        }
        if let Err(close_err) = dest_raw.close(dest_handle).await {
            warn!(error = %close_err, "failed to close destination remote file handle after relay");
            if stream_result.is_ok() {
                return Err(transfer_error(
                    ErrorCode::Unknown,
                    "Transfer Write Failed",
                    "The remote destination file could not be closed after writing.",
                    sftp_status_guidance(&close_err),
                ));
            }
        }
        stream_result
    }
    .await;

    if let Err(error) = relay_result {
        if error.code == ErrorCode::Cancelled && is_pause_requested(stop_reason) {
            let committed = relay_committed_offset.load(Ordering::Acquire);
            pause_snapshot.bytes_done = committed;
            pause_snapshot.bytes_total = bytes_total;
            pause_snapshot.checkpoint = Some(ResumeCheckpoint {
                part_path: temporary_destination.as_str().to_string(),
                committed_offset: committed,
                source_size,
                source_mtime,
            });
        } else {
            cleanup_remote_temp_raw(
                dest_raw,
                &temporary_destination,
                event_tx,
                job.id,
                Some(job.id),
            )
            .await;
        }
        return Err(error);
    }

    prepare_remote_overwrite_raw(
        dest_session,
        dest_raw,
        job,
        destination,
        &temporary_destination,
        event_tx,
    )
    .await?;
    let commit_method = match commit_remote_temp_raw_with_facts(
        dest_session,
        dest_raw,
        &temporary_destination,
        destination,
    )
    .await
    {
        Ok(method) => method,
        Err(error) => {
            cleanup_remote_temp_raw(
                dest_raw,
                &temporary_destination,
                event_tx,
                job.id,
                Some(job.id),
            )
            .await;
            return Err(error);
        }
    };
    match commit_method {
        RemoteCommitMethod::Hardlink => {
            cleanup_remote_temp_raw(
                dest_raw,
                &temporary_destination,
                event_tx,
                job.id,
                Some(job.id),
            )
            .await;
        }
        RemoteCommitMethod::Rename => {
            emit_residual_temp_cleared(event_tx, job.id, temporary_destination.as_str()).await;
        }
    }
    preserve_remote_attrs_raw(dest_raw, job, &source_attrs, event_tx).await;
    Ok(())
}

/// Stream chunks directly from `source_raw` to `dest_raw` with strictly bounded
/// in-flight memory (zero local disk staging, zero whole-file buffering).
#[allow(clippy::too_many_arguments)]
async fn relay_sftp_stream(
    source_raw: &Arc<RawSftpSession>,
    source_handle: &str,
    dest_raw: &Arc<RawSftpSession>,
    dest_handle: &str,
    chunk_size: u32,
    bytes_total: Option<u64>,
    transfer_id: TransferId,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
    bandwidth: &Arc<BandwidthLimiter>,
    start_offset: u64,
    committed_tracker: Arc<AtomicU64>,
) -> Result<(), UserFacingError> {
    struct RelayReadResult {
        offset: u64,
        requested_len: u32,
        result: Result<Vec<u8>, UserFacingError>,
    }
    struct RelayWriteResult {
        offset: u64,
        len: u32,
        result: Result<(), UserFacingError>,
    }

    if let Some(0) = bytes_total {
        if cancel.is_cancelled() {
            return Err(cancelled_transfer_error());
        }
        emit_transfer_progress(event_tx, transfer_id, 0, Some(0)).await?;
        return Ok(());
    }

    // Strictly cap combined in-flight read + write chunks so relay RAM stays
    // bounded (<= 8 MiB target window) regardless of file size.
    let max_window = crate::pipelined_writer::optimal_window_capacity(chunk_size).min(32);
    let max_reads = (max_window / 2).max(1);

    let mut next_offset = start_offset;
    let mut retry_ranges: std::collections::VecDeque<(u64, u32)> =
        std::collections::VecDeque::new();
    let mut eof_reached = false;
    let mut in_flight_reads: tokio::task::JoinSet<RelayReadResult> = tokio::task::JoinSet::new();
    let mut in_flight_writes: tokio::task::JoinSet<RelayWriteResult> = tokio::task::JoinSet::new();
    let mut contiguous_offset = start_offset;
    let mut completed_writes = std::collections::BTreeMap::<u64, u64>::new();
    let mut bytes_written: u64 = start_offset;
    let mut throttle = crate::ProgressThrottle::new(10);

    loop {
        if cancel.is_cancelled() {
            in_flight_reads.abort_all();
            in_flight_writes.abort_all();
            return Err(cancelled_transfer_error());
        }

        while in_flight_reads.len() < max_reads
            && in_flight_reads.len() + in_flight_writes.len() < max_window
        {
            let (offset, read_len) = if let Some((offset, len)) = retry_ranges.pop_front() {
                (offset, len)
            } else if eof_reached {
                break;
            } else if let Some(total) = bytes_total {
                if next_offset >= total {
                    break;
                }
                let remaining = total - next_offset;
                let len = remaining.min(u64::from(chunk_size)) as u32;
                let offset = next_offset;
                next_offset += u64::from(len);
                (offset, len)
            } else {
                let offset = next_offset;
                next_offset += u64::from(chunk_size);
                (offset, chunk_size)
            };

            if bandwidth
                .acquire(BandwidthDirection::Download, u64::from(read_len), cancel)
                .await
                .is_err()
            {
                in_flight_reads.abort_all();
                in_flight_writes.abort_all();
                return Err(cancelled_transfer_error());
            }

            let raw = Arc::clone(source_raw);
            let handle = source_handle.to_string();
            in_flight_reads.spawn(async move {
                let result = match raw.read(handle, offset, read_len).await {
                    Ok(data) => Ok(data.data),
                    Err(SftpError::Status(status)) if status.status_code == StatusCode::Eof => {
                        Ok(Vec::new())
                    }
                    Err(error) => Err(transfer_error(
                        ErrorCode::Unknown,
                        "Transfer Read Failed",
                        "The remote source file could not be read.",
                        sftp_status_guidance(&error),
                    )),
                };
                RelayReadResult {
                    offset,
                    requested_len: read_len,
                    result,
                }
            });
        }

        if in_flight_reads.is_empty() && in_flight_writes.is_empty() {
            break;
        }

        tokio::select! {
            _ = cancel.cancelled() => {
                in_flight_reads.abort_all();
                in_flight_writes.abort_all();
                return Err(cancelled_transfer_error());
            }
            Some(read_join) = in_flight_reads.join_next(), if !in_flight_reads.is_empty() => {
                let chunk = match read_join {
                    Ok(chunk) => chunk,
                    Err(_) => {
                        in_flight_reads.abort_all();
                        in_flight_writes.abort_all();
                        return Err(UserFacingError::new(
                            ErrorCode::Unknown,
                            "Transfer Read Failed",
                            "The transfer read worker failed unexpectedly.",
                        ));
                    }
                };
                let data = match chunk.result {
                    Ok(data) => data,
                    Err(error) => {
                        in_flight_reads.abort_all();
                        in_flight_writes.abort_all();
                        return Err(error);
                    }
                };
                let received = data.len() as u64;
                let requested = u64::from(chunk.requested_len);
                if received == 0 {
                    match bytes_total {
                        None => eof_reached = true,
                        Some(total) if chunk.offset < total => {
                            in_flight_reads.abort_all();
                            in_flight_writes.abort_all();
                            return Err(transfer_error(
                                ErrorCode::Unknown,
                                "Transfer Incomplete",
                                "The source server stopped sending data before the file was complete.",
                                format!("Expected {total} bytes, relayed {bytes_written} bytes"),
                            ));
                        }
                        Some(_) => {}
                    }
                } else {
                    if received < requested {
                        let received_end = chunk.offset + received;
                        let requested_end = chunk.offset + requested;
                        let missing_end = bytes_total.map_or(requested_end, |total| requested_end.min(total));
                        if received_end < missing_end {
                            retry_ranges.push_back((received_end, (missing_end - received_end) as u32));
                        }
                    }
                    let raw = Arc::clone(dest_raw);
                    let handle = dest_handle.to_string();
                    let offset = chunk.offset;
                    let len = data.len() as u32;
                    if bandwidth
                        .acquire(BandwidthDirection::Upload, u64::from(len), cancel)
                        .await
                        .is_err()
                    {
                        in_flight_reads.abort_all();
                        in_flight_writes.abort_all();
                        return Err(cancelled_transfer_error());
                    }
                    in_flight_writes.spawn(async move {
                        let result = match raw.write(handle, offset, data).await {
                            Ok(status) if status.status_code == StatusCode::Ok => Ok(()),
                            Ok(status) => Err(transfer_error(
                                ErrorCode::Unknown,
                                "Transfer Write Failed",
                                "The remote destination file could not be written.",
                                format!("Server status code: {:?}", status.status_code),
                            )),
                            Err(error) => Err(transfer_error(
                                ErrorCode::Unknown,
                                "Transfer Write Failed",
                                "The remote destination file could not be written.",
                                sftp_status_guidance(&error),
                            )),
                        };
                        RelayWriteResult { offset, len, result }
                    });
                }
            }
            Some(write_join) = in_flight_writes.join_next(), if !in_flight_writes.is_empty() => {
                let outcome = match write_join {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        in_flight_reads.abort_all();
                        in_flight_writes.abort_all();
                        return Err(UserFacingError::new(
                            ErrorCode::Unknown,
                            "Transfer Write Failed",
                            "The transfer write worker failed unexpectedly.",
                        ));
                    }
                };
                if let Err(error) = outcome.result {
                    in_flight_reads.abort_all();
                    in_flight_writes.abort_all();
                    return Err(error);
                }
                completed_writes.insert(outcome.offset, u64::from(outcome.len));
                while let Some((&end_offset, &range_len)) =
                    completed_writes.range(contiguous_offset..).next()
                    && end_offset == contiguous_offset
                {
                    contiguous_offset += range_len;
                    completed_writes.remove(&end_offset);
                }
                bytes_written = contiguous_offset;
                committed_tracker.store(contiguous_offset, Ordering::Release);
                if throttle.should_send(std::time::Instant::now()) {
                    emit_transfer_progress(event_tx, transfer_id, bytes_written, bytes_total)
                        .await?;
                }
            }
        }
    }

    if let Some(total) = bytes_total
        && bytes_written != total
    {
        return Err(transfer_error(
            ErrorCode::Unknown,
            "Transfer Incomplete",
            "The relayed file size did not match the expected size.",
            format!("Expected {total} bytes, wrote {bytes_written} bytes"),
        ));
    }
    throttle.reset();
    emit_transfer_progress(event_tx, transfer_id, bytes_written, bytes_total).await
}

async fn download_symlink_raw(
    transfer_session: &TransferSessionSlot,
    raw: &Arc<RawSftpSession>,
    job: &TransferJob,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
) -> Result<(), UserFacingError> {
    let (TransferEndpoint::Remote(source), TransferEndpoint::Local(destination)) =
        (&job.source, &job.destination)
    else {
        return Err(UserFacingError::new(
            ErrorCode::UnsupportedSymlink,
            "Invalid symlink download",
            "The remote symlink source or local destination is invalid.",
        ));
    };
    emit_transfer_running(event_tx, job, Some(0)).await?;
    if cancel.is_cancelled() {
        return Err(cancelled_transfer_error());
    }
    let session = TransferSession::Raw {
        session: Arc::clone(raw),
        chunk_size: 0,
        direction: TransferDirection::Download,
    };
    let target = session.read_link(source.as_str()).await.map_err(|error| {
        transfer_error(
            ErrorCode::UnsupportedSymlink,
            "Server Link Unavailable",
            "The remote symlink target could not be read. Check server support and try again.",
            sftp_status_guidance(&error),
        )
    })?;
    validate_download_symlink_target(
        transfer_session.destination_root().as_ref(),
        destination,
        &target,
    )?;
    ensure_local_parent_directory(transfer_session, destination, cancel).await?;
    create_download_symlink(
        destination,
        &target,
        matches!(job.conflict_policy, ConflictPolicy::OverwriteAll),
        job.id,
        event_tx,
    )
    .await
}

/// Remote sockets, FIFOs, and device nodes are listed like regular files, but
/// the server cannot serve their content: `open` waits for a peer that never
/// arrives and the request only fails when the client request timeout fires.
/// One such entry used to stall a directory download for the full request
/// timeout and then fail the whole plan, so skip it with a warning instead.
///
/// `FileType::Other` is also what `russh-sftp` reports when the server omits
/// the permissions attribute, so only treat the entry as special when the
/// server actually reported a mode.
fn is_unsupported_remote_file(attributes: &FileAttributes) -> bool {
    attributes.permissions.is_some() && attributes.file_type() == SftpFileType::Other
}

async fn skip_unsupported_remote_file(
    event_tx: &flume::Sender<AppEvent>,
    job: &TransferJob,
    source: &RemotePath,
) {
    emit_transfer_warning(
        event_tx,
        job.id,
        ErrorCode::UnsupportedFileType,
        "Special files cannot be transferred.",
        format!(
            "{} is a socket, FIFO, or device file and has no content to transfer.",
            source.as_str()
        ),
    )
    .await;
}

/// Marker error for a skipped special file. `run_transfer_job` maps this code
/// to `TransferSkipped`, so the entry does not become a failure.
fn unsupported_file_type_error() -> UserFacingError {
    UserFacingError::new(
        ErrorCode::UnsupportedFileType,
        "Special file skipped",
        "Sockets, FIFOs, and device files cannot be transferred.",
    )
}

#[allow(clippy::too_many_arguments)]
async fn download_single_file_pipelined(
    transfer_session: &TransferSessionSlot,
    raw: &Arc<RawSftpSession>,
    chunk_size: u32,
    job: &TransferJob,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
    stop_reason: &AtomicU8,
    resume_checkpoint: Option<&ResumeCheckpoint>,
    bandwidth: &Arc<BandwidthLimiter>,
    pause_snapshot: &mut PauseSnapshot,
    may_clear_destination: bool,
) -> Result<(), UserFacingError> {
    let (TransferEndpoint::Remote(source), TransferEndpoint::Local(destination)) =
        (&job.source, &job.destination)
    else {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Invalid download job",
            "The download source or destination is invalid.",
        ));
    };
    let source_metadata = raw
        .lstat(source.as_str())
        .await
        .map(|attrs| attrs.attrs)
        .map_err(|error| {
            transfer_error(
                ErrorCode::Unknown,
                "Server File Unavailable",
                "The remote file could not be read. Check permissions and try again.",
                sftp_status_guidance(&error),
            )
        })?;
    if source_metadata.file_type() == SftpFileType::Symlink {
        return download_symlink_raw(transfer_session, raw, job, event_tx, cancel).await;
    }
    if source_metadata.file_type() == SftpFileType::Dir {
        return download_directory(
            transfer_session,
            job,
            &source_metadata,
            event_tx,
            cancel,
            may_clear_destination,
        )
        .await;
    }
    if is_unsupported_remote_file(&source_metadata) {
        skip_unsupported_remote_file(event_tx, job, source).await;
        return Err(unsupported_file_type_error());
    }
    let bytes_total = source_metadata.size;
    let source_mtime = source_metadata
        .mtime
        .map(|secs| Timestamp::from_secs_since_epoch(u64::from(secs)));
    emit_transfer_running(event_tx, job, bytes_total).await?;

    ensure_local_parent_directory(transfer_session, destination, cancel).await?;
    let temporary_destination = local_temporary_path(destination, job.id);
    let part_mode = part_file_mode(job, source_metadata.permissions);

    // Verified byte-offset resume: only reuse the existing local part file if
    // source (size, mtime) matches the checkpoint and the part file is a regular
    // file with length >= committed_offset.
    let mut start_offset = 0u64;
    let mut destination_file = if let Some(checkpoint) = resume_checkpoint
        && let Some(total) = bytes_total
        && checkpoint.part_path == temporary_destination.as_str()
        && checkpoint.committed_offset > 0
        && checkpoint.committed_offset <= total
        && checkpoint.source_size == total
        && checkpoint.source_mtime == source_mtime
        && let Ok(part_meta) = tokio::fs::symlink_metadata(temporary_destination.as_str()).await
        && part_meta.is_file()
        && part_meta.len() >= checkpoint.committed_offset
        && let Ok(file) = tokio::fs::OpenOptions::new()
            .write(true)
            .open(temporary_destination.as_str())
            .await
    {
        start_offset = checkpoint.committed_offset;
        file
    } else {
        match create_local_part(&temporary_destination, part_mode).await {
            Ok(file) => Ok(file),
            Err(open_err) if open_err.kind() == std::io::ErrorKind::AlreadyExists => {
                // A previous attempt of this job may have left a temporary file.
                // Clean it up and retry opening.
                if cleanup_local_temp(&temporary_destination, event_tx, job.id, None).await {
                    create_local_part(&temporary_destination, part_mode)
                        .await
                        .map_err(local_destination_create_error)
                } else {
                    Err(local_destination_create_error(open_err))
                }
            }
            Err(open_err) => Err(local_destination_create_error(open_err)),
        }?
    };
    if start_offset == 0 {
        emit_residual_temp_created(
            event_tx,
            ResidualTempRecord {
                connection_key: "local".to_string(),
                direction: job.direction,
                transfer_id: job.id,
                path: temporary_destination.as_str().to_string(),
                created_at: Timestamp::from_system_time(std::time::SystemTime::now()),
            },
        )
        .await;
    }
    if let Some(total) = bytes_total
        && total > 0
        && let Err(error) = destination_file.set_len(total).await
    {
        cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
        return Err(local_transfer_error("Download Preparation Failed", &error));
    }
    let committed_tracker = Arc::new(AtomicU64::new(start_offset));
    let copy_result = async {
        let handle_packet = raw
            .open(source.as_str(), OpenFlags::READ, FileAttributes::empty())
            .await
            .map_err(|error| {
                transfer_error(
                    ErrorCode::Unknown,
                    "Server File Unavailable",
                    "The remote file could not be opened. Check permissions and try again.",
                    sftp_status_guidance(&error),
                )
            })?;
        let handle = handle_packet.handle;
        let reader = crate::pipelined_reader::PipelinedDownloadReader::new(
            raw.clone(),
            handle.clone(),
            bytes_total,
        )
        .with_chunk_size(chunk_size)
        .with_window_capacity(crate::pipelined_reader::optimal_window_capacity(chunk_size))
        .with_start_offset(start_offset)
        .with_bandwidth_limiter(Arc::clone(bandwidth))
        .with_committed_offset(Arc::clone(&committed_tracker));
        let result = reader
            .download_to(&mut destination_file, job.id, event_tx, cancel)
            .await;
        if let Err(close_error) = raw.close(handle).await {
            warn!(error = %close_error, "failed to close remote file handle");
        }
        result
    }
    .await;
    if let Err(error) = copy_result {
        if error.code == ErrorCode::Cancelled && is_pause_requested(stop_reason) {
            let committed = committed_tracker.load(Ordering::Acquire);
            pause_snapshot.bytes_done = committed;
            pause_snapshot.bytes_total = bytes_total;
            if let Some(total) = bytes_total {
                pause_snapshot.checkpoint = Some(ResumeCheckpoint {
                    part_path: temporary_destination.as_str().to_string(),
                    committed_offset: committed,
                    source_size: total,
                    source_mtime,
                });
            }
            return Err(error);
        }
        cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
        return Err(error);
    }
    prepare_download_destination(
        transfer_session,
        job,
        destination,
        &temporary_destination,
        event_tx,
    )
    .await?;
    if let Err(error) = commit_download_temp(
        &temporary_destination,
        destination,
        matches!(job.conflict_policy, ConflictPolicy::OverwriteAll),
    )
    .await
    {
        cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
        return Err(error);
    }
    cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
    preserve_download_metadata(job, &source_metadata, event_tx).await;
    Ok(())
}

async fn download_single_file(
    transfer_session: &TransferSessionSlot,
    sftp: &SftpSession,
    job: &TransferJob,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
    may_clear_destination: bool,
) -> Result<(), UserFacingError> {
    let (TransferEndpoint::Remote(source), TransferEndpoint::Local(destination)) =
        (&job.source, &job.destination)
    else {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Invalid download job",
            "The download source or destination is invalid.",
        ));
    };
    let source_metadata = sftp
        .symlink_metadata(source.as_str())
        .await
        .map_err(|error| {
            transfer_error(
                ErrorCode::Unknown,
                "Server File Unavailable",
                "The remote file could not be read. Check permissions and try again.",
                sftp_status_guidance(&error),
            )
        })?;
    if source_metadata.file_type() == SftpFileType::Symlink {
        return download_symlink(transfer_session, sftp, job, event_tx, cancel).await;
    }
    if source_metadata.file_type() == SftpFileType::Dir {
        return download_directory(
            transfer_session,
            job,
            &source_metadata,
            event_tx,
            cancel,
            may_clear_destination,
        )
        .await;
    }
    if is_unsupported_remote_file(&source_metadata) {
        skip_unsupported_remote_file(event_tx, job, source).await;
        return Err(unsupported_file_type_error());
    }
    let bytes_total = source_metadata.size;
    emit_transfer_running(event_tx, job, bytes_total).await?;

    ensure_local_parent_directory(transfer_session, destination, cancel).await?;
    let temporary_destination = local_temporary_path(destination, job.id);
    let part_mode = part_file_mode(job, source_metadata.permissions);
    let mut destination_file = match create_local_part(&temporary_destination, part_mode).await {
        Ok(file) => Ok(file),
        Err(open_err) if open_err.kind() == std::io::ErrorKind::AlreadyExists => {
            if cleanup_local_temp(&temporary_destination, event_tx, job.id, None).await {
                create_local_part(&temporary_destination, part_mode)
                    .await
                    .map_err(local_destination_create_error)
            } else {
                Err(local_destination_create_error(open_err))
            }
        }
        Err(open_err) => Err(local_destination_create_error(open_err)),
    }?;
    emit_residual_temp_created(
        event_tx,
        ResidualTempRecord {
            connection_key: "local".to_string(),
            direction: job.direction,
            transfer_id: job.id,
            path: temporary_destination.as_str().to_string(),
            created_at: Timestamp::from_system_time(std::time::SystemTime::now()),
        },
    )
    .await;
    if let Some(total) = bytes_total
        && total > 0
        && let Err(error) = destination_file.set_len(total).await
    {
        cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
        return Err(local_transfer_error("Download Preparation Failed", &error));
    }
    let copy_result = async {
        let mut source_file = sftp.open(source.as_str()).await.map_err(|error| {
            transfer_error(
                ErrorCode::Unknown,
                "Server File Unavailable",
                "The remote file could not be opened. Check permissions and try again.",
                sftp_status_guidance(&error),
            )
        })?;
        copy_file_chunks(
            &mut source_file,
            &mut destination_file,
            job.id,
            bytes_total,
            event_tx,
            cancel,
            0,
            None,
        )
        .await
    }
    .await;
    if let Err(error) = copy_result {
        cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
        return Err(error);
    }
    prepare_download_destination(
        transfer_session,
        job,
        destination,
        &temporary_destination,
        event_tx,
    )
    .await?;
    if let Err(error) = commit_download_temp(
        &temporary_destination,
        destination,
        matches!(job.conflict_policy, ConflictPolicy::OverwriteAll),
    )
    .await
    {
        cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
        return Err(error);
    }
    cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
    preserve_download_metadata(job, &source_metadata, event_tx).await;
    Ok(())
}

/// Validate destination type and commit capability before the downloaded
/// temporary file is atomically moved into place. Existing destination files
/// remain untouched until `commit_download_temp` succeeds.
async fn prepare_download_destination(
    transfer_session: &TransferSessionSlot,
    job: &TransferJob,
    destination: &LocalPath,
    temporary_destination: &LocalPath,
    event_tx: &flume::Sender<AppEvent>,
) -> Result<(), UserFacingError> {
    if !matches!(job.conflict_policy, ConflictPolicy::OverwriteAll) {
        return Ok(());
    }
    let commit_directory = std::path::Path::new(destination.as_str())
        .parent()
        .and_then(|parent| parent.to_str())
        .unwrap_or("");
    if !transfer_session.hardlink_commit_confirmed(commit_directory) {
        if let Err(error) = verify_local_hardlink(temporary_destination, event_tx, job.id).await {
            cleanup_local_temp(temporary_destination, event_tx, job.id, Some(job.id)).await;
            return Err(error);
        }
        transfer_session.confirm_hardlink_commit(commit_directory.to_string());
    }
    if let Ok(metadata) = tokio::fs::symlink_metadata(destination.as_str()).await
        && metadata.is_dir()
    {
        cleanup_local_temp(temporary_destination, event_tx, job.id, Some(job.id)).await;
        return Err(UserFacingError::new(
            ErrorCode::FileExists,
            "Destination Changed Type",
            "The destination path is a folder, but the server item is a file or link. Resolve the conflict manually.",
        ));
    }
    Ok(())
}

async fn download_directory(
    transfer_session: &TransferSessionSlot,
    job: &TransferJob,
    source_metadata: &FileAttributes,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
    may_clear_destination: bool,
) -> Result<(), UserFacingError> {
    let TransferEndpoint::Local(destination) = &job.destination else {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Invalid download directory",
            "The download destination is invalid.",
        ));
    };
    emit_transfer_running(event_tx, job, Some(0)).await?;
    if cancel.is_cancelled() {
        return Err(cancelled_transfer_error());
    }
    // Only a root directory job that runs before any child has started clears
    // the destination. A nested directory job shares the freshly created tree
    // with concurrently running children, and a retried root must not delete
    // output that already completed.
    if may_clear_destination && matches!(job.conflict_policy, ConflictPolicy::OverwriteAll) {
        remove_local_destination(destination.as_str()).await?;
    }
    ensure_safe_local_directory_tracking(
        transfer_session.destination_root().as_ref(),
        Path::new(destination.as_str()),
        cancel,
        "Download Folder Creation Failed",
        Some(&transfer_session.facts),
    )
    .await?;
    preserve_download_metadata(job, source_metadata, event_tx).await;
    Ok(())
}

/// Returns `true` when `source` and `destination` resolve to the exact same
/// filesystem entry (same `(dev, ino)` on Unix, or same normalized path).
async fn paths_refer_to_same_entry(source: &LocalPath, destination: &LocalPath) -> bool {
    if source == destination {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(src_meta), Ok(dst_meta)) = (
            tokio::fs::symlink_metadata(source.as_str()).await,
            tokio::fs::symlink_metadata(destination.as_str()).await,
        ) && src_meta.dev() == dst_meta.dev()
            && src_meta.ino() == dst_meta.ino()
        {
            return true;
        }
    }
    crate::transfer_planner::normalize_path_for_containment(Path::new(source.as_str()))
        == crate::transfer_planner::normalize_path_for_containment(Path::new(destination.as_str()))
}

async fn ensure_local_parent_directory_with_facts(
    facts: &PlanTransferFacts,
    destination: &LocalPath,
    cancel: &CancellationToken,
) -> Result<(), UserFacingError> {
    let Some(parent) = Path::new(destination.as_str()).parent() else {
        return Ok(());
    };
    ensure_safe_local_directory_tracking(
        facts.destination_root().as_ref(),
        parent,
        cancel,
        "Copy Folder Creation Failed",
        Some(facts),
    )
    .await
}

async fn open_local_resume_part(
    path: &LocalPath,
    checkpoint: &ResumeCheckpoint,
    source_size: u64,
    source_mtime: Option<Timestamp>,
) -> Option<tokio::fs::File> {
    if checkpoint.part_path != path.as_str()
        || checkpoint.committed_offset == 0
        || checkpoint.committed_offset > source_size
        || checkpoint.source_size != source_size
        || checkpoint.source_mtime != source_mtime
    {
        return None;
    }
    let metadata = tokio::fs::symlink_metadata(path.as_str()).await.ok()?;
    if !metadata.is_file() || metadata.len() < checkpoint.committed_offset {
        return None;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(path.as_str())
        .await
        .ok()?;
    if metadata.len() > checkpoint.committed_offset
        && let Err(error) = file.set_len(checkpoint.committed_offset).await
    {
        warn!(error = %error, "failed to truncate local copy part for resume; restarting");
        return None;
    }
    if let Err(error) = file
        .seek(std::io::SeekFrom::Start(checkpoint.committed_offset))
        .await
    {
        warn!(error = %error, "failed to seek local copy part for resume; restarting");
        return None;
    }
    Some(file)
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
async fn try_apfs_cow_local_copy(
    source: &LocalPath,
    source_metadata: &std::fs::Metadata,
    temporary_destination: &LocalPath,
    destination: &LocalPath,
    part_mode: Option<u32>,
    event_tx: &flume::Sender<AppEvent>,
    job: &TransferJob,
    bytes_total: Option<u64>,
    cancel: &CancellationToken,
) -> Result<Option<bool>, UserFacingError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let Some(parent) = Path::new(destination.as_str()).parent() else {
        return Ok(None);
    };
    let Ok(parent_metadata) = tokio::fs::symlink_metadata(parent).await else {
        return Ok(None);
    };
    if source_metadata.dev() != parent_metadata.dev() {
        return Ok(None);
    }
    if cancel.is_cancelled() {
        return Err(cancelled_transfer_error());
    }
    if tokio::fs::symlink_metadata(temporary_destination.as_str())
        .await
        .is_ok()
        && !cleanup_local_temp(temporary_destination, event_tx, job.id, None).await
    {
        return Ok(None);
    }
    emit_residual_temp_created(
        event_tx,
        ResidualTempRecord {
            connection_key: "local".to_string(),
            direction: TransferDirection::LocalCopy,
            transfer_id: job.id,
            path: temporary_destination.as_str().to_string(),
            created_at: Timestamp::from_system_time(std::time::SystemTime::now()),
        },
    )
    .await;
    let source_path = PathBuf::from(source.as_str());
    let temp_path = PathBuf::from(temporary_destination.as_str());
    let join_result = tokio::task::spawn_blocking(move || -> std::io::Result<u64> {
        let bytes = std::fs::copy(&source_path, &temp_path)?;
        if let Some(mode) = part_mode {
            std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(mode))?;
        }
        Ok(bytes)
    })
    .await;
    match join_result {
        Ok(Ok(bytes_copied)) => {
            if cancel.is_cancelled() {
                cleanup_local_temp(temporary_destination, event_tx, job.id, Some(job.id)).await;
                return Err(cancelled_transfer_error());
            }
            emit_transfer_progress(event_tx, job.id, bytes_copied, bytes_total).await?;
            Ok(Some(true))
        }
        Ok(Err(error))
            if error.kind() == std::io::ErrorKind::PermissionDenied
                || error.raw_os_error() == Some(28) =>
        {
            cleanup_local_temp(temporary_destination, event_tx, job.id, Some(job.id)).await;
            Err(local_transfer_error("Copy Failed", &error))
        }
        Ok(Err(error)) => {
            warn!(error = %error, "APFS CoW local copy fast path fell back to chunked copy");
            cleanup_local_temp(temporary_destination, event_tx, job.id, Some(job.id)).await;
            Ok(Some(false))
        }
        Err(join_error) => {
            warn!(error = %join_error, "APFS CoW local copy worker failed; falling back to chunked copy");
            cleanup_local_temp(temporary_destination, event_tx, job.id, Some(job.id)).await;
            Ok(Some(false))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn local_copy_transfer(
    facts: &PlanTransferFacts,
    job: &TransferJob,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
    may_clear_destination: bool,
    resume_checkpoint: Option<&ResumeCheckpoint>,
    stop_reason: &AtomicU8,
    pause_snapshot: &mut PauseSnapshot,
) -> Result<(), UserFacingError> {
    let (TransferEndpoint::Local(source), TransferEndpoint::Local(destination)) =
        (&job.source, &job.destination)
    else {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Invalid Copy Job",
            "Local copy requires both a local source and a local destination.",
        ));
    };
    let source_metadata = tokio::fs::symlink_metadata(source.as_str())
        .await
        .map_err(|error| local_transfer_error("Copy Source Unavailable", &error))?;

    if source_metadata.file_type().is_symlink() {
        return local_copy_symlink(facts, job, source, destination, event_tx, cancel).await;
    }
    if source_metadata.file_type().is_dir() {
        return local_copy_directory(
            facts,
            job,
            source,
            destination,
            &source_metadata,
            event_tx,
            cancel,
            may_clear_destination,
        )
        .await;
    }
    if !source_metadata.file_type().is_file() {
        emit_transfer_warning(
            event_tx,
            job.id,
            ErrorCode::UnsupportedFileType,
            "Special files (such as sockets, pipes, and devices) cannot be copied and were skipped.",
            source.as_str().to_string(),
        )
        .await;
        return Err(unsupported_file_type_error());
    }

    if paths_refer_to_same_entry(source, destination).await {
        return Err(UserFacingError::new(
            ErrorCode::FileExists,
            "Source and Destination Are the Same File",
            "Choose Rename or Keep Both to create a duplicate, or choose a different destination folder.",
        ));
    }

    let bytes_total = Some(source_metadata.len());
    emit_transfer_running(event_tx, job, bytes_total).await?;
    ensure_local_parent_directory_with_facts(facts, destination, cancel).await?;

    let temporary_destination = local_temporary_path(destination, job.id);
    let part_mode = part_file_mode(job, local_source_mode(&source_metadata));
    let source_size = source_metadata.len();
    let source_mtime = source_metadata
        .modified()
        .ok()
        .map(|modified| Timestamp::from_system_time(modified).truncated_to_secs());
    let resumed_file = match resume_checkpoint {
        Some(checkpoint) => {
            open_local_resume_part(
                &temporary_destination,
                checkpoint,
                source_size,
                source_mtime,
            )
            .await
        }
        None => None,
    };
    let start_offset = if resumed_file.is_some() {
        resume_checkpoint.map_or(0, |checkpoint| checkpoint.committed_offset)
    } else {
        0
    };
    #[cfg(target_os = "macos")]
    let cow_completed =
        if start_offset == 0 && resume_checkpoint.is_none() && !cancel.is_cancelled() {
            matches!(
                try_apfs_cow_local_copy(
                    source,
                    &source_metadata,
                    &temporary_destination,
                    destination,
                    part_mode,
                    event_tx,
                    job,
                    bytes_total,
                    cancel,
                )
                .await?,
                Some(true)
            )
        } else {
            false
        };
    #[cfg(not(target_os = "macos"))]
    let cow_completed = false;

    if !cow_completed {
        let mut destination_file = if let Some(file) = resumed_file {
            file
        } else {
            match create_local_part(&temporary_destination, part_mode).await {
                Ok(file) => Ok(file),
                Err(open_err) if open_err.kind() == std::io::ErrorKind::AlreadyExists => {
                    if cleanup_local_temp(&temporary_destination, event_tx, job.id, None).await {
                        create_local_part(&temporary_destination, part_mode)
                            .await
                            .map_err(local_destination_create_error)
                    } else {
                        Err(local_destination_create_error(open_err))
                    }
                }
                Err(open_err) => Err(local_destination_create_error(open_err)),
            }?
        };
        if start_offset == 0 {
            emit_residual_temp_created(
                event_tx,
                ResidualTempRecord {
                    connection_key: "local".to_string(),
                    direction: TransferDirection::LocalCopy,
                    transfer_id: job.id,
                    path: temporary_destination.as_str().to_string(),
                    created_at: Timestamp::from_system_time(std::time::SystemTime::now()),
                },
            )
            .await;
        }

        let committed_tracker = Arc::new(AtomicU64::new(start_offset));
        let copy_result = async {
            let mut source_file = tokio::fs::File::open(source.as_str())
                .await
                .map_err(|error| local_transfer_error("Copy Source Unavailable", &error))?;
            if start_offset > 0 {
                source_file
                    .seek(std::io::SeekFrom::Start(start_offset))
                    .await
                    .map_err(|error| local_transfer_error("Copy Source Unavailable", &error))?;
            }
            copy_file_chunks(
                &mut source_file,
                &mut destination_file,
                job.id,
                bytes_total,
                event_tx,
                cancel,
                start_offset,
                Some(&committed_tracker),
            )
            .await
        }
        .await;
        if let Err(error) = copy_result {
            if error.code == ErrorCode::Cancelled
                && is_pause_requested(stop_reason)
                && destination_file.flush().await.is_ok()
            {
                let committed = committed_tracker.load(Ordering::Acquire);
                pause_snapshot.bytes_done = committed;
                pause_snapshot.bytes_total = bytes_total;
                pause_snapshot.checkpoint = Some(ResumeCheckpoint {
                    part_path: temporary_destination.as_str().to_string(),
                    committed_offset: committed,
                    source_size,
                    source_mtime,
                });
            } else {
                cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
            }
            return Err(error);
        }
        drop(destination_file);
    }

    if let Ok(existing) = tokio::fs::symlink_metadata(destination.as_str()).await
        && existing.is_dir()
    {
        cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
        return Err(UserFacingError::new(
            ErrorCode::FileExists,
            "Destination Changed Type",
            "The destination path is a folder, but the source item is a file. Resolve the conflict manually.",
        ));
    }

    if matches!(job.conflict_policy, ConflictPolicy::OverwriteAll) {
        if let Err(error) =
            tokio::fs::rename(temporary_destination.as_str(), destination.as_str()).await
        {
            cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
            return Err(local_transfer_error("Copied File Commit Failed", &error));
        }
        emit_residual_temp_cleared(event_tx, job.id, temporary_destination.as_str()).await;
    } else {
        if let Err(error) = commit_local_temp(&temporary_destination, destination).await {
            cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
            return Err(error);
        }
        cleanup_local_temp(&temporary_destination, event_tx, job.id, Some(job.id)).await;
    }

    preserve_local_copy_metadata(job, &source_metadata, event_tx).await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn local_copy_directory(
    facts: &PlanTransferFacts,
    job: &TransferJob,
    source: &LocalPath,
    destination: &LocalPath,
    source_metadata: &std::fs::Metadata,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
    may_clear_destination: bool,
) -> Result<(), UserFacingError> {
    if is_same_or_descendant_path(Path::new(source.as_str()), Path::new(destination.as_str())) {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Cannot Copy Folder Into Itself",
            "The destination folder is the same as or inside the folder you are copying. Choose a different destination folder.",
        ));
    }
    emit_transfer_running(event_tx, job, Some(0)).await?;
    if cancel.is_cancelled() {
        return Err(cancelled_transfer_error());
    }
    if may_clear_destination && matches!(job.conflict_policy, ConflictPolicy::OverwriteAll) {
        remove_local_destination(destination.as_str()).await?;
    }
    ensure_safe_local_directory_tracking(
        facts.destination_root().as_ref(),
        Path::new(destination.as_str()),
        cancel,
        "Copy Folder Creation Failed",
        Some(facts),
    )
    .await?;
    preserve_local_copy_metadata(job, source_metadata, event_tx).await;
    Ok(())
}

async fn local_copy_symlink(
    facts: &PlanTransferFacts,
    job: &TransferJob,
    source: &LocalPath,
    destination: &LocalPath,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
) -> Result<(), UserFacingError> {
    if paths_refer_to_same_entry(source, destination).await {
        return Err(UserFacingError::new(
            ErrorCode::FileExists,
            "Source and Destination Are the Same Link",
            "Choose Rename or Keep Both to create a duplicate link, or choose a different destination folder.",
        ));
    }
    emit_transfer_running(event_tx, job, Some(0)).await?;
    if cancel.is_cancelled() {
        return Err(cancelled_transfer_error());
    }
    let target = tokio::fs::read_link(source.as_str())
        .await
        .map_err(|error| local_transfer_error("Link Target Unavailable", &error))?;
    ensure_local_parent_directory_with_facts(facts, destination, cancel).await?;
    if matches!(job.conflict_policy, ConflictPolicy::OverwriteAll) {
        remove_downloaded_file_destination(destination.as_str()).await?;
    }
    tokio::fs::symlink(&target, destination.as_str())
        .await
        .map_err(|error| local_transfer_error("Local Link Creation Failed", &error))
}

async fn preserve_local_copy_metadata(
    job: &TransferJob,
    source_metadata: &std::fs::Metadata,
    event_tx: &flume::Sender<AppEvent>,
) {
    let TransferEndpoint::Local(destination) = &job.destination else {
        return;
    };
    let mode = if job.metadata_policy.preserve_permissions {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let safe_permissions = source_metadata.mode() & 0o777;
            Some(if source_metadata.is_dir() {
                safe_permissions | 0o700
            } else {
                safe_permissions
            })
        }
        #[cfg(not(unix))]
        {
            None
        }
    } else {
        None
    };
    let modified = if job.metadata_policy.preserve_mtime {
        source_metadata.modified().ok()
    } else {
        None
    };
    if let Err(error) = apply_local_metadata_no_follow(destination.as_str(), mode, modified).await {
        emit_metadata_warning(event_tx, job.id, error.to_string()).await;
    }
}

async fn upload_symlink(
    transfer_session: &TransferSessionSlot,
    sftp: &SftpSession,
    job: &TransferJob,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
) -> Result<(), UserFacingError> {
    let (TransferEndpoint::Local(source), TransferEndpoint::Remote(destination)) =
        (&job.source, &job.destination)
    else {
        return Err(UserFacingError::new(
            ErrorCode::UnsupportedSymlink,
            "Invalid symlink upload",
            "The symlink source or remote destination is invalid.",
        ));
    };
    emit_transfer_running(event_tx, job, Some(0)).await?;
    if cancel.is_cancelled() {
        return Err(cancelled_transfer_error());
    }
    let target = tokio::fs::read_link(source.as_str())
        .await
        .map_err(|error| local_transfer_error("Link Destination Unavailable", &error))?;
    ensure_remote_parent_directory(transfer_session, sftp, destination, cancel).await?;
    if matches!(job.conflict_policy, ConflictPolicy::OverwriteAll) {
        remove_remote_destination(sftp, destination).await?;
    }
    // OpenSSH's sftp-server treats the *first* SSH_FXP_SYMLINK argument as
    // the symlink target and the *second* as the link location (the
    // long-standing OpenSSH argument swap), so pass (target, link) here
    // even though russh's `symlink(path, target)` parameter names suggest
    // the reverse. Passing (destination, target) would create the link at
    // the target string resolved against the server's home directory.
    sftp.symlink(target.display().to_string(), destination.as_str())
        .await
        .map_err(|error| {
            transfer_error(
                ErrorCode::UnsupportedSymlink,
                "Server Link Creation Failed",
                "The remote symlink could not be created. Check server support and try again.",
                sftp_status_guidance(&error),
            )
        })
}

async fn download_symlink(
    transfer_session: &TransferSessionSlot,
    sftp: &SftpSession,
    job: &TransferJob,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
) -> Result<(), UserFacingError> {
    let (TransferEndpoint::Remote(source), TransferEndpoint::Local(destination)) =
        (&job.source, &job.destination)
    else {
        return Err(UserFacingError::new(
            ErrorCode::UnsupportedSymlink,
            "Invalid symlink download",
            "The remote symlink source or local destination is invalid.",
        ));
    };
    emit_transfer_running(event_tx, job, Some(0)).await?;
    if cancel.is_cancelled() {
        return Err(cancelled_transfer_error());
    }
    let target = sftp.read_link(source.as_str()).await.map_err(|error| {
        transfer_error(
            ErrorCode::UnsupportedSymlink,
            "Server Link Unavailable",
            "The remote symlink target could not be read. Check server support and try again.",
            sftp_status_guidance(&error),
        )
    })?;
    validate_download_symlink_target(
        transfer_session.destination_root().as_ref(),
        destination,
        &target,
    )?;
    ensure_local_parent_directory(transfer_session, destination, cancel).await?;
    create_download_symlink(
        destination,
        &target,
        matches!(job.conflict_policy, ConflictPolicy::OverwriteAll),
        job.id,
        event_tx,
    )
    .await
}

async fn preserve_upload_metadata(
    sftp: &SftpSession,
    job: &TransferJob,
    source_metadata: &std::fs::Metadata,
    event_tx: &flume::Sender<AppEvent>,
) {
    let TransferEndpoint::Remote(destination) = &job.destination else {
        return;
    };
    let mut attributes = FileAttributes::empty();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        if job.metadata_policy.preserve_permissions {
            // The full mode is kept on the way out, unlike the download path,
            // which strips the special bits. The asymmetry is deliberate: an
            // upload carries the user's own file to their own server, so its
            // mode is intent worth preserving; a download carries bytes from a
            // server into the local disk, where an attacker-chosen setuid bit
            // has no business being created on the user's behalf.
            attributes.permissions = Some(source_metadata.mode());
        }
    }
    if job.metadata_policy.preserve_mtime {
        attributes.mtime = source_metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|duration| u32::try_from(duration.as_secs()).ok());
    }
    if attributes.permissions.is_none() && attributes.mtime.is_none() {
        return;
    }
    if let Err(error) = sftp.set_metadata(destination.as_str(), attributes).await {
        emit_metadata_warning(event_tx, job.id, error.to_string()).await;
    }
}

async fn remove_remote_destination(
    sftp: &SftpSession,
    destination: &RemotePath,
) -> Result<(), UserFacingError> {
    match sftp.remove_file(destination.as_str()).await {
        Ok(()) => Ok(()),
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(()),
        Err(error) => Err(transfer_error(
            ErrorCode::Unknown,
            "Server File Replacement Failed",
            "The existing remote file could not be removed. Check permissions and try again.",
            sftp_status_guidance(&error),
        )),
    }
}

fn remote_destination_create_error(error: SftpError) -> UserFacingError {
    let code = match &error {
        SftpError::Status(status) if status.status_code == StatusCode::PermissionDenied => {
            ErrorCode::PermissionDenied
        }
        SftpError::Status(status) if status.status_code == StatusCode::Failure => {
            ErrorCode::FileExists
        }
        _ => ErrorCode::Unknown,
    };
    transfer_error(
        code,
        "Server File Creation Failed",
        "The remote destination already exists or could not be created. Refresh and try again.",
        sftp_status_guidance(&error),
    )
}

/// Replace an existing file or symlink at `destination`.
///
/// A directory at that path is always refused, never recursively deleted. The
/// plan-root clear permission (`may_clear_destination`) exists so a *folder*
/// download can own its destination tree; it must not authorize a *file* or
/// *link* job to delete an unrelated local directory that merely shares the
/// name. The conflict modal only reports "A file with this name already
/// exists", so proceeding would delete data the user never agreed to lose.
async fn remove_downloaded_file_destination(destination: &str) -> Result<(), UserFacingError> {
    if let Ok(metadata) = tokio::fs::symlink_metadata(destination).await
        && metadata.is_dir()
    {
        return Err(UserFacingError::new(
            ErrorCode::FileExists,
            "Destination Changed Type",
            "The destination path is a folder, but the server item is a file or link. Resolve the conflict manually.",
        ));
    }
    remove_local_destination(destination).await
}

async fn remove_local_destination(destination: &str) -> Result<(), UserFacingError> {
    match tokio::fs::symlink_metadata(destination).await {
        Ok(metadata) if metadata.is_dir() => tokio::fs::remove_dir_all(destination)
            .await
            .map_err(|error| local_transfer_error("Downloaded File Replacement Failed", &error)),
        Ok(_) => tokio::fs::remove_file(destination)
            .await
            .map_err(|error| local_transfer_error("Downloaded File Replacement Failed", &error)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(local_transfer_error(
            "Download Destination Unavailable",
            &error,
        )),
    }
}

fn unsafe_local_destination_error(detail: &str) -> UserFacingError {
    let mut error = UserFacingError::new(
        ErrorCode::UnsupportedSymlink,
        "Unsafe Local Destination",
        "The destination path traverses or targets a symbolic link and cannot be written safely.",
    );
    error.detail = Some(detail.to_string());
    error
}

async fn ensure_real_directory_component(
    path: &Path,
    cancel: &CancellationToken,
    error_title: &'static str,
    created_dirs: Option<&PlanTransferFacts>,
) -> Result<(), UserFacingError> {
    if cancel.is_cancelled() {
        return Err(cancelled_transfer_error());
    }
    let metadata_result = tokio::select! {
        _ = cancel.cancelled() => return Err(cancelled_transfer_error()),
        result = tokio::fs::symlink_metadata(path) => result,
    };
    match metadata_result {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(unsafe_local_destination_error(
                    "Refusing to traverse or write into a symbolic link directory.",
                ));
            }
            if !metadata.is_dir() {
                return Err(UserFacingError::new(
                    ErrorCode::FileExists,
                    error_title,
                    "A non-directory item already exists along the destination path.",
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let create_result = tokio::select! {
                _ = cancel.cancelled() => return Err(cancelled_transfer_error()),
                result = tokio::fs::create_dir(path) => result,
            };
            match create_result {
                Ok(()) => {
                    if let Some(facts) = created_dirs {
                        facts.mark_directory_created(path.to_string_lossy().into_owned());
                    }
                    Ok(())
                }
                Err(create_error) if create_error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let recheck = tokio::select! {
                        _ = cancel.cancelled() => return Err(cancelled_transfer_error()),
                        result = tokio::fs::symlink_metadata(path) => result,
                    }
                    .map_err(|err| local_transfer_error(error_title, &err))?;
                    if recheck.file_type().is_symlink() {
                        return Err(unsafe_local_destination_error(
                            "Refusing to traverse or write into a symbolic link directory.",
                        ));
                    }
                    if !recheck.is_dir() {
                        return Err(UserFacingError::new(
                            ErrorCode::FileExists,
                            error_title,
                            "A non-directory item already exists along the destination path.",
                        ));
                    }
                    Ok(())
                }
                Err(create_error) => Err(local_transfer_error(error_title, &create_error)),
            }
        }
        Err(error) => Err(local_transfer_error(error_title, &error)),
    }
}

async fn ensure_single_anchor_directory(
    anchor: &Path,
    cancel: &CancellationToken,
    error_title: &'static str,
    created_dirs: Option<&PlanTransferFacts>,
) -> Result<(), UserFacingError> {
    if cancel.is_cancelled() {
        return Err(cancelled_transfer_error());
    }
    let metadata_result = tokio::select! {
        _ = cancel.cancelled() => return Err(cancelled_transfer_error()),
        result = tokio::fs::symlink_metadata(anchor) => result,
    };
    if let Err(error) = metadata_result
        && error.kind() == std::io::ErrorKind::NotFound
        && let Some(parent) = anchor.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::select! {
            _ = cancel.cancelled() => return Err(cancelled_transfer_error()),
            result = tokio::fs::create_dir_all(parent) => {
                result.map_err(|err| local_transfer_error(error_title, &err))?;
            }
        }
    }
    ensure_real_directory_component(anchor, cancel, error_title, created_dirs).await
}

/// Ensure `target_dir` exists as a chain of real directories from
/// `destination_root` downward, refusing any symlink at or below
/// `destination_root` while permitting OS system symlinks above it
/// (such as macOS `/var -> /private/var` and `/tmp -> /private/tmp`).
#[cfg(test)]
async fn ensure_safe_local_directory(
    destination_root: Option<&LocalPath>,
    target_dir: &Path,
    cancel: &CancellationToken,
    error_title: &'static str,
) -> Result<(), UserFacingError> {
    ensure_safe_local_directory_tracking(destination_root, target_dir, cancel, error_title, None)
        .await
}

async fn ensure_safe_local_directory_tracking(
    destination_root: Option<&LocalPath>,
    target_dir: &Path,
    cancel: &CancellationToken,
    error_title: &'static str,
    created_dirs: Option<&PlanTransferFacts>,
) -> Result<(), UserFacingError> {
    if target_dir.as_os_str().is_empty() {
        return Ok(());
    }
    let Some(root) = destination_root else {
        return ensure_single_anchor_directory(target_dir, cancel, error_title, created_dirs).await;
    };
    let root_path = Path::new(root.as_str());
    if let Ok(relative) = target_dir.strip_prefix(root_path) {
        ensure_single_anchor_directory(root_path, cancel, error_title, created_dirs).await?;
        let mut current = root_path.to_path_buf();
        for component in relative.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(segment) => {
                    current.push(segment);
                    ensure_real_directory_component(&current, cancel, error_title, created_dirs)
                        .await?;
                }
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(unsafe_local_destination_error(
                        "The destination path contains an unsafe relative segment.",
                    ));
                }
            }
        }
        return Ok(());
    }
    // Single-file downloads have `destination_root == destination`, so their
    // parent directory is strictly above `destination_root` (e.g. `/tmp`).
    if root_path.strip_prefix(target_dir).is_ok() {
        tokio::select! {
            _ = cancel.cancelled() => return Err(cancelled_transfer_error()),
            result = tokio::fs::create_dir_all(target_dir) => {
                return result.map_err(|err| local_transfer_error(error_title, &err));
            }
        }
    }
    ensure_single_anchor_directory(target_dir, cancel, error_title, created_dirs).await
}

async fn ensure_local_parent_directory(
    transfer_session: &TransferSessionSlot,
    destination: &LocalPath,
    cancel: &CancellationToken,
) -> Result<(), UserFacingError> {
    let Some(parent) = Path::new(destination.as_str()).parent() else {
        return Ok(());
    };
    ensure_safe_local_directory_tracking(
        transfer_session.destination_root().as_ref(),
        parent,
        cancel,
        "Download Folder Creation Failed",
        Some(&transfer_session.facts),
    )
    .await
}

fn local_destination_create_error(error: std::io::Error) -> UserFacingError {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        return UserFacingError::new(
            ErrorCode::FileExists,
            "Download destination already exists",
            "The local destination appeared while the transfer was starting. Try again.",
        )
        .with_retryable(true);
    }
    local_transfer_error("Downloaded File Creation Failed", &error)
}

async fn apply_local_metadata_no_follow(
    destination: &str,
    mode: Option<u32>,
    modified: Option<std::time::SystemTime>,
) -> std::io::Result<()> {
    if mode.is_none() && modified.is_none() {
        return Ok(());
    }
    let dest_meta = tokio::fs::symlink_metadata(destination).await?;
    if dest_meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to modify metadata through a symbolic link",
        ));
    }
    let destination = destination.to_string();
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            // Permanent Darwin ABI constant (`<sys/fcntl.h>` `O_NOFOLLOW`).
            const MACOS_O_NOFOLLOW: i32 = 0x0100;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(MACOS_O_NOFOLLOW)
                .open(&destination)?;
            if let Some(mode) = mode {
                file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
            if let Some(modified) = modified {
                file.set_times(std::fs::FileTimes::new().set_modified(modified))?;
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let recheck = std::fs::symlink_metadata(&destination)?;
            if recheck.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to modify metadata through a symbolic link",
                ));
            }
            #[cfg(unix)]
            if let Some(mode) = mode {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(mode))?;
            }
            if let Some(modified) = modified {
                let recheck = std::fs::symlink_metadata(&destination)?;
                if recheck.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "refusing to modify metadata through a symbolic link",
                    ));
                }
                let file = std::fs::File::open(&destination)?;
                file.set_times(std::fs::FileTimes::new().set_modified(modified))?;
            }
            Ok(())
        }
    })
    .await
    .map_err(std::io::Error::other)?
}

async fn preserve_download_metadata(
    job: &TransferJob,
    source_metadata: &FileAttributes,
    event_tx: &flume::Sender<AppEvent>,
) {
    let TransferEndpoint::Local(destination) = &job.destination else {
        return;
    };
    let dest_meta = match tokio::fs::symlink_metadata(destination.as_str()).await {
        Ok(meta) => meta,
        Err(error) => {
            emit_metadata_warning(event_tx, job.id, error.to_string()).await;
            return;
        }
    };
    if dest_meta.file_type().is_symlink() {
        emit_metadata_warning(
            event_tx,
            job.id,
            "refusing to modify metadata through a symbolic link".to_string(),
        )
        .await;
        return;
    }
    let mode = if job.metadata_policy.preserve_permissions
        && let Some(permissions) = source_metadata.permissions
    {
        #[cfg(unix)]
        {
            let is_dir = source_metadata.file_type() == SftpFileType::Dir || dest_meta.is_dir();
            // Strip special bits (SUID 0o4000, SGID 0o2000, sticky 0o1000)
            // to prevent privilege escalation or security risks.
            let safe_permissions = permissions & 0o777;
            Some(if is_dir {
                // OpenSSH/POSIX sftp semantics: directories must retain
                // owner read/write/execute (0o700) so files inside them
                // can be written during download and manipulated locally.
                safe_permissions | 0o700
            } else {
                safe_permissions
            })
        }
        #[cfg(not(unix))]
        {
            None
        }
    } else {
        None
    };
    let modified = if job.metadata_policy.preserve_mtime
        && let Some(mtime) = source_metadata.mtime
    {
        Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime.into()))
    } else {
        None
    };
    if let Err(error) = apply_local_metadata_no_follow(destination.as_str(), mode, modified).await {
        emit_metadata_warning(event_tx, job.id, error.to_string()).await;
    }
}

async fn emit_metadata_warning(
    event_tx: &flume::Sender<AppEvent>,
    transfer_id: macsftp_core::TransferId,
    detail: String,
) {
    emit_transfer_warning(
        event_tx,
        transfer_id,
        ErrorCode::MetadataPreservationFailed,
        "File data transferred, but metadata could not be preserved.",
        detail,
    )
    .await;
}

pub(crate) async fn emit_temporary_file_warning(
    event_tx: &flume::Sender<AppEvent>,
    transfer_id: TransferId,
    detail: String,
) {
    emit_transfer_warning(
        event_tx,
        transfer_id,
        ErrorCode::Unknown,
        "Temporary transfer file could not be removed.",
        detail,
    )
    .await;
}

/// Record that a temporary `.macsftp-part-*` file now exists for an
/// in-flight transfer, so a crash/hard-kill can be reconciled on the next
/// launch (current architecture §8).
async fn emit_residual_temp_created(
    event_tx: &flume::Sender<AppEvent>,
    record: ResidualTempRecord,
) {
    if let Err(error) = event_tx
        .send_async(AppEvent::ResidualTempCreated(record))
        .await
    {
        warn!(error = %error, "residual temp created event dropped");
    }
}

/// Report that a temporary `.macsftp-part-*` file was successfully
/// removed, so its residual record can be dropped.
async fn emit_residual_temp_cleared(
    event_tx: &flume::Sender<AppEvent>,
    transfer_id: TransferId,
    path: &str,
) {
    if let Err(error) = event_tx
        .send_async(AppEvent::ResidualTempCleared {
            transfer_id,
            path: path.to_string(),
        })
        .await
    {
        warn!(error = %error, "residual temp cleared event dropped");
    }
}

async fn emit_transfer_warning(
    event_tx: &flume::Sender<AppEvent>,
    transfer_id: TransferId,
    code: ErrorCode,
    message: &str,
    detail: String,
) {
    let mut warning = TransferWarning::new(transfer_id, code, message);
    warning.detail = Some(detail);
    if let Err(error) = event_tx
        .send_async(AppEvent::TransferWarning(warning))
        .await
    {
        warn!(error = %error, "transfer warning event dropped");
    }
}

#[allow(clippy::too_many_arguments)]
async fn copy_file_chunks<R, W>(
    source: &mut R,
    destination: &mut W,
    transfer_id: macsftp_core::TransferId,
    bytes_total: Option<u64>,
    event_tx: &flume::Sender<AppEvent>,
    cancel: &CancellationToken,
    start_offset: u64,
    committed_tracker: Option<&AtomicU64>,
) -> Result<(), UserFacingError>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    const BUFFER_SIZE: usize = 256 * 1024;
    let mut buffer = vec![0; BUFFER_SIZE];
    let mut bytes_done = start_offset;
    let mut throttle = crate::ProgressThrottle::new(10);

    loop {
        let bytes_read = tokio::select! {
            _ = cancel.cancelled() => return Err(cancelled_transfer_error()),
            result = source.read(&mut buffer) => result.map_err(|error| {
                local_transfer_error("Transfer Read Failed", &error)
            })?,
        };
        if bytes_read == 0 {
            break;
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err(cancelled_transfer_error()),
            result = destination.write_all(&buffer[..bytes_read]) => result.map_err(|error| {
                local_transfer_error("Transfer Write Failed", &error)
            })?,
        }
        bytes_done += bytes_read as u64;
        if let Some(tracker) = committed_tracker {
            tracker.store(bytes_done, Ordering::Release);
        }
        if throttle.should_send(std::time::Instant::now()) {
            emit_transfer_progress(event_tx, transfer_id, bytes_done, bytes_total).await?;
        }
    }
    tokio::select! {
        _ = cancel.cancelled() => return Err(cancelled_transfer_error()),
        result = destination.shutdown() => result.map_err(|error| {
            local_transfer_error("Transfer Couldn’t Finish", &error)
        })?,
    }
    if let Some(total) = bytes_total
        && bytes_done != total
    {
        return Err(UserFacingError::new(
            ErrorCode::Unknown,
            "Transfer Incomplete",
            format!("Expected {total} bytes, copied {bytes_done} bytes"),
        ));
    }
    throttle.reset();
    emit_transfer_progress(event_tx, transfer_id, bytes_done, bytes_total).await
}

async fn emit_transfer_running(
    event_tx: &flume::Sender<AppEvent>,
    job: &TransferJob,
    bytes_total: Option<u64>,
) -> Result<(), UserFacingError> {
    let mut running_job = job.clone();
    running_job.state = TransferState::Running {
        bytes_done: 0,
        bytes_total,
        started_at: Timestamp(std::time::SystemTime::now()),
    };
    event_tx
        .send_async(AppEvent::TransferRunning(TransferSnapshot {
            job: running_job,
        }))
        .await
        .map_err(|_| {
            UserFacingError::new(
                ErrorCode::ChannelClosed,
                "Transfer stopped",
                "The application stopped receiving transfer updates.",
            )
        })
}

async fn emit_transfer_progress(
    event_tx: &flume::Sender<AppEvent>,
    transfer_id: macsftp_core::TransferId,
    bytes_done: u64,
    bytes_total: Option<u64>,
) -> Result<(), UserFacingError> {
    event_tx
        .send_async(AppEvent::TransferProgress(TransferProgress {
            transfer_id,
            bytes_done,
            bytes_total,
        }))
        .await
        .map_err(|_| {
            UserFacingError::new(
                ErrorCode::ChannelClosed,
                "Transfer stopped",
                "The application stopped receiving transfer updates.",
            )
        })
}

fn cancelled_transfer_error() -> UserFacingError {
    UserFacingError::new(
        ErrorCode::Cancelled,
        "Transfer cancelled",
        "The transfer was cancelled.",
    )
}

fn local_transfer_error(title: &str, error: &std::io::Error) -> UserFacingError {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => ErrorCode::NotFound,
        std::io::ErrorKind::PermissionDenied => ErrorCode::PermissionDenied,
        _ => ErrorCode::Unknown,
    };
    transfer_error(
        code,
        title,
        "Check the local file and permissions, then try again.",
        error.to_string(),
    )
}

fn transfer_error(
    code: ErrorCode,
    title: &str,
    message: &str,
    detail: impl Into<String>,
) -> UserFacingError {
    let mut error = UserFacingError::new(code, title, message).with_retryable(true);
    error.detail = Some(detail.into());
    error
}

fn relative_link_dir<'a>(destination_root: &'a Path, destination: &'a Path) -> Option<&'a Path> {
    if destination == destination_root {
        return Some(Path::new(""));
    }
    let relative = destination.strip_prefix(destination_root).ok()?;
    if relative.as_os_str().is_empty() {
        Some(Path::new(""))
    } else {
        relative.parent()
    }
}

fn symlink_target_escapes_root(relative_dir: &Path, target: &str) -> bool {
    let mut depth: usize = 0;
    for component in relative_dir.components() {
        match component {
            Component::Normal(name) => {
                if name.to_str().is_some() {
                    depth += 1;
                } else {
                    return true;
                }
            }
            Component::CurDir => {}
            _ => return true,
        }
    }

    // Only leading `..` segments may ascend, because `relative_dir` consists
    // solely of real directories created inside `destination_root`. Once any
    // normal segment appears in `target`, that segment could itself be a
    // downloaded symlink (e.g. `hop -> "."`), so a subsequent `..` (`hop/..`)
    // escapes `destination_root` under OS path resolution even though a naive
    // lexical stack would cancel it.
    let mut seen_normal = false;
    for component in target.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            if seen_normal || depth == 0 {
                return true;
            }
            depth -= 1;
        } else {
            seen_normal = true;
        }
    }

    false
}

fn validate_download_symlink_target(
    destination_root: Option<&LocalPath>,
    destination: &LocalPath,
    target: &str,
) -> Result<(), UserFacingError> {
    let is_windows_drive_prefix = target.len() >= 2
        && target.as_bytes()[1] == b':'
        && target.as_bytes()[0].is_ascii_alphabetic();

    if target.is_empty()
        || target.starts_with('/')
        || target.starts_with('\\')
        || target.starts_with('~')
        || target.contains('\\')
        || is_windows_drive_prefix
        || target.chars().any(is_bidi_or_control)
    {
        return Err(UserFacingError::new(
            ErrorCode::UnsupportedSymlink,
            "Unsafe Link Target",
            "The remote symlink target cannot be recreated safely inside the download folder.",
        ));
    }

    let dest_path = Path::new(destination.as_str());
    let root_path = destination_root
        .map(|root| Path::new(root.as_str()))
        .unwrap_or(dest_path);

    let Some(relative_dir) = relative_link_dir(root_path, dest_path) else {
        return Err(UserFacingError::new(
            ErrorCode::UnsupportedSymlink,
            "Unsafe Link Target",
            "The remote symlink target cannot be recreated safely inside the download folder.",
        ));
    };

    if symlink_target_escapes_root(relative_dir, target) {
        return Err(UserFacingError::new(
            ErrorCode::UnsupportedSymlink,
            "Unsafe Link Target",
            "The remote symlink target cannot be recreated safely inside the download folder.",
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use macsftp_core::{
        ConflictPolicy, ErrorCode, LocalPath, MetadataPolicy, RemotePath, Timestamp,
        TransferDirection, TransferEndpoint, TransferId, TransferJob, TransferPlanId,
        TransferState,
    };
    use russh_sftp::client::error::Error as SftpError;
    use russh_sftp::protocol::{FileAttributes, FileType, Status, StatusCode};
    use tokio_util::sync::CancellationToken;

    use super::{
        TransferSessionSlot, is_unsupported_remote_file, local_download_destination,
        local_temporary_path, prepare_download_destination, remote_planning_error,
        remote_temporary_path, rename_destination, validate_download_symlink_target,
    };

    #[test]
    fn special_file_detection_requires_a_reported_mode() {
        let fifo = FileAttributes {
            permissions: Some(0o010644),
            ..Default::default()
        };
        assert!(is_unsupported_remote_file(&fifo), "a FIFO must be skipped");

        let regular = FileAttributes {
            permissions: Some(0o100644),
            ..Default::default()
        };
        assert!(
            !is_unsupported_remote_file(&regular),
            "a regular file must be downloaded"
        );

        // `russh-sftp` reports `Other` when the server omits the mode, so an
        // absent mode alone must not turn a regular file into a skipped entry.
        let unreported = FileAttributes {
            permissions: None,
            ..Default::default()
        };
        assert_eq!(unreported.file_type(), FileType::Other);
        assert!(
            !is_unsupported_remote_file(&unreported),
            "an unreported mode must fall back to a normal download"
        );
    }

    #[test]
    fn download_symlink_rejects_unsafe_targets() {
        let dest = LocalPath::new("/tmp/downloads/link");
        assert!(validate_download_symlink_target(None, &dest, "").is_err());
        assert!(validate_download_symlink_target(None, &dest, "/etc/passwd").is_err());
        assert!(validate_download_symlink_target(None, &dest, "/Users/alex").is_err());
        assert!(validate_download_symlink_target(None, &dest, "../outside").is_err());
        assert!(validate_download_symlink_target(None, &dest, "sub/../../secret").is_err());
        assert!(validate_download_symlink_target(None, &dest, r"C:\Windows\System32").is_err());
        assert!(validate_download_symlink_target(None, &dest, "C:Windows").is_err());
        assert!(validate_download_symlink_target(None, &dest, "~/secret").is_err());
        assert!(validate_download_symlink_target(None, &dest, "evil\u{202E}txt.exe").is_err());
        assert!(validate_download_symlink_target(None, &dest, "evil\x00file").is_err());
        assert!(validate_download_symlink_target(None, &dest, "evil\x1b[31mfile").is_err());
        assert!(validate_download_symlink_target(None, &dest, r"sub\..\secret").is_err());

        let err = validate_download_symlink_target(None, &dest, "/etc/passwd")
            .expect_err("absolute target must be rejected");
        assert_eq!(err.code, ErrorCode::UnsupportedSymlink);
        assert_eq!(err.title, "Unsafe Link Target");

        assert!(validate_download_symlink_target(None, &dest, "sibling.txt").is_ok());
        assert!(validate_download_symlink_target(None, &dest, "sub/file.txt").is_ok());
        assert!(validate_download_symlink_target(None, &dest, "version.1.0").is_ok());
    }

    #[test]
    fn download_symlink_allows_in_tree_relative_targets() {
        let root = LocalPath::new("/tmp/downloads/tree");
        let nested_link = LocalPath::new("/tmp/downloads/tree/sub/link");
        let deep_link = LocalPath::new("/tmp/downloads/tree/a/b/link");
        let root_link = LocalPath::new("/tmp/downloads/tree/link");

        // Target pointing to sibling from subdirectory (Issue #63)
        assert!(
            validate_download_symlink_target(Some(&root), &nested_link, "../sibling.txt").is_ok()
        );
        assert!(
            validate_download_symlink_target(Some(&root), &nested_link, "../other_sub/file.txt")
                .is_ok()
        );

        // Multi-level parent traversal staying inside tree
        assert!(
            validate_download_symlink_target(Some(&root), &deep_link, "../../sibling.txt").is_ok()
        );
        assert!(
            validate_download_symlink_target(Some(&root), &deep_link, "../sibling.txt").is_ok()
        );

        // Reject `..` after a normal segment: that segment could itself be a
        // downloaded symlink (e.g. `sub -> "."`), letting `sub/..` escape the
        // download root under OS resolution despite looking lexical-neutral.
        assert!(
            validate_download_symlink_target(Some(&root), &root_link, "sub/../sibling.txt")
                .is_err()
        );
        assert!(
            validate_download_symlink_target(Some(&root), &nested_link, "sub2/../file.txt")
                .is_err()
        );

        // Target pointing to the download root itself from a subdirectory
        assert!(validate_download_symlink_target(Some(&root), &nested_link, "..").is_ok());

        // Single-file download must also reject `..` after a normal segment
        let single_file_link = LocalPath::new("/tmp/downloads/single_link");
        assert!(
            validate_download_symlink_target(
                Some(&single_file_link),
                &single_file_link,
                "sub/../sibling.txt"
            )
            .is_err()
        );

        // Reject targets that escape download tree
        assert!(
            validate_download_symlink_target(Some(&root), &nested_link, "../../outside").is_err()
        );
        assert!(
            validate_download_symlink_target(Some(&root), &deep_link, "../../../outside").is_err()
        );
        assert!(validate_download_symlink_target(Some(&root), &root_link, "../outside").is_err());
        assert!(validate_download_symlink_target(Some(&root), &root_link, "..").is_err());
        assert!(
            validate_download_symlink_target(
                Some(&single_file_link),
                &single_file_link,
                "../outside"
            )
            .is_err()
        );
        assert!(
            validate_download_symlink_target(Some(&single_file_link), &single_file_link, "..")
                .is_err()
        );
    }

    fn unique_test_dir(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "macsftp-session-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&path).expect("test directory must be created");
        path
    }

    /// A file or link download must never recursively delete a local directory,
    /// not even as the plan root. The destination-clear permission exists for
    /// folder-over-folder plans; a root *file* job that finds a directory at
    /// its destination used to `remove_dir_all` an unrelated local tree while
    /// the conflict modal only said "A file with this name already exists".
    #[tokio::test]
    async fn file_download_refuses_to_delete_a_directory_even_as_plan_root() {
        let dir = unique_test_dir("file-over-directory");
        let nested = dir.join("nested");
        std::fs::create_dir_all(&nested).expect("nested directory must be created");
        std::fs::write(nested.join("keep.txt"), b"keep").expect("child output must be written");
        let destination = dir.to_string_lossy().to_string();

        let error = super::remove_downloaded_file_destination(&destination)
            .await
            .expect_err("a file download must not delete a directory tree");
        assert_eq!(error.title, "Destination Changed Type");
        assert!(
            nested.join("keep.txt").exists(),
            "unrelated local files must survive the refused replacement"
        );
        assert!(dir.exists(), "the directory itself must survive");
    }

    #[tokio::test]
    async fn file_download_replaces_an_existing_file() {
        let dir = unique_test_dir("file-over-file");
        let destination = dir.join("item.txt");
        std::fs::write(&destination, b"old").expect("existing file must be written");
        let destination = destination.to_string_lossy().to_string();

        super::remove_downloaded_file_destination(&destination)
            .await
            .expect("an existing file is replaced");
        assert!(!std::path::Path::new(&destination).exists());
    }

    #[test]
    fn remote_planning_error_redacts_untrusted_server_error_messages() {
        let malicious_error = SftpError::Status(Status {
            id: 1,
            status_code: StatusCode::NoSuchFile,
            error_message: "MALICIOUS SERVER PAYLOAD".to_string(),
            language_tag: "en".to_string(),
        });
        let error = remote_planning_error("Download Planning Failed", &malicious_error);
        let detail = error.detail.unwrap_or_default();
        assert!(!detail.contains("MALICIOUS SERVER PAYLOAD"));
        assert!(!detail.contains("Status {"));
        assert_eq!(detail, "The remote file or folder does not exist.");
    }

    #[test]
    fn rename_destination_rejects_parent_directory_names() {
        let destination = TransferEndpoint::Remote(RemotePath::new("/srv/existing.txt"));
        let mut job = TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/source.txt")),
            destination: destination.clone(),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::Ask,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };

        let error = rename_destination(&mut job, "..").expect_err("parent name must be rejected");

        assert_eq!(error.title, "Invalid destination name");
        assert_eq!(
            job.destination, destination,
            "destination must remain unchanged"
        );
    }

    #[test]
    fn directory_download_rejects_parent_path_components() {
        let error = local_download_destination(&LocalPath::new("/tmp/downloads"), "../escape")
            .expect_err("parent component must be rejected");

        assert_eq!(error.title, "Download Preparation Failed");
    }

    #[test]
    fn directory_download_rejects_bidi_and_control_characters() {
        let error =
            local_download_destination(&LocalPath::new("/tmp/downloads"), "evil\u{202E}txt.exe")
                .expect_err("bidi override must be rejected");

        assert_eq!(error.title, "Download Preparation Failed");

        let error_ctrl =
            local_download_destination(&LocalPath::new("/tmp/downloads"), "evil\x00file")
                .expect_err("control characters must be rejected");

        assert_eq!(error_ctrl.title, "Download Preparation Failed");
    }

    #[test]
    fn temporary_paths_are_hidden_and_unique_per_transfer() {
        assert_eq!(
            remote_temporary_path(&RemotePath::new("/srv/report.txt"), TransferId(4)).as_str(),
            "/srv/.report.txt.macsftp-part-4"
        );
        assert_eq!(
            local_temporary_path(&LocalPath::new("/tmp/report.txt"), TransferId(5)).as_str(),
            "/tmp/.report.txt.macsftp-part-5"
        );
    }

    /// A destination that turned out to be a directory is refused after the
    /// temporary file exists. The failed job must not leave that file behind
    /// for a later transfer to find.
    #[tokio::test]
    async fn refused_destination_removes_the_downloaded_temporary_file() {
        let dir = unique_test_dir("refused-destination-temp");
        let destination = dir.join("target");
        std::fs::create_dir_all(&destination).expect("destination directory created");
        let temporary = dir.join(".target.macsftp-part-9");
        std::fs::write(&temporary, b"downloaded bytes").expect("temporary file written");

        let job = TransferJob {
            id: TransferId(9),
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/remote/target")),
            destination: TransferEndpoint::Local(LocalPath::new(
                destination.to_string_lossy().to_string(),
            )),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(0),
        };
        let (event_tx, _event_rx) = flume::bounded(8);
        let transfer_session = TransferSessionSlot::for_test();

        let error = prepare_download_destination(
            &transfer_session,
            &job,
            &LocalPath::new(destination.to_string_lossy().to_string()),
            &LocalPath::new(temporary.to_string_lossy().to_string()),
            &event_tx,
        )
        .await
        .expect_err("a directory destination must be refused");

        assert!(error.message.contains("directory") || error.title.contains("Changed Type"));
        assert!(
            !temporary.exists(),
            "the temporary file must not outlive the refused job"
        );
        assert!(
            destination.is_dir(),
            "the existing directory must be untouched"
        );
    }

    #[tokio::test]
    async fn overwrite_download_prepare_preserves_existing_file_until_atomic_commit() {
        let dir = unique_test_dir("overwrite-download-atomic");
        let destination = dir.join("target.bin");
        let temporary = dir.join(".target.bin.macsftp-part-991");
        std::fs::write(&destination, b"original destination").expect("write original");
        std::fs::write(&temporary, b"complete new download").expect("write temporary");
        let job = TransferJob {
            id: TransferId(991),
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/remote/target.bin")),
            destination: TransferEndpoint::Local(LocalPath::new(
                destination.to_string_lossy().to_string(),
            )),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(0),
        };
        let (event_tx, _event_rx) = flume::bounded(16);
        let session = TransferSessionSlot::for_test();
        let dest_path = LocalPath::new(destination.to_string_lossy().to_string());
        let temp_path = LocalPath::new(temporary.to_string_lossy().to_string());

        crate::transfer_job::prepare_download_destination(
            &session, &job, &dest_path, &temp_path, &event_tx,
        )
        .await
        .expect("prepare overwrite");
        assert_eq!(
            std::fs::read(&destination).expect("original still readable"),
            b"original destination",
            "prepare must not create a window where the original file is missing"
        );

        crate::transfer_job::commit_download_temp(&temp_path, &dest_path, true)
            .await
            .expect("atomic overwrite commit");
        assert_eq!(
            std::fs::read(&destination).expect("committed destination"),
            b"complete new download"
        );
        assert!(!temporary.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_destination_confirms_hardlink_once_per_directory() {
        let dir = unique_test_dir("hardlink-confirm-dir");
        let dest1 = dir.join("file1.txt");
        let dest2 = dir.join("file2.txt");
        std::fs::write(&dest1, b"old 1").expect("file1 created");
        std::fs::write(&dest2, b"old 2").expect("file2 created");

        let temp1 = dir.join(".file1.txt.macsftp-part-10");
        let temp2 = dir.join(".file2.txt.macsftp-part-11");
        std::fs::write(&temp1, b"new 1").expect("temp1 written");
        std::fs::write(&temp2, b"new 2").expect("temp2 written");

        let job1 = TransferJob {
            id: TransferId(10),
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/remote/file1.txt")),
            destination: TransferEndpoint::Local(LocalPath::new(
                dest1.to_string_lossy().to_string(),
            )),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(0),
        };
        let job2 = TransferJob {
            id: TransferId(11),
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/remote/file2.txt")),
            destination: TransferEndpoint::Local(LocalPath::new(
                dest2.to_string_lossy().to_string(),
            )),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(0),
        };
        let (event_tx, _event_rx) = flume::bounded(8);
        let transfer_session = TransferSessionSlot::for_test();

        let parent_dir = dir.to_string_lossy().to_string();
        assert!(!transfer_session.hardlink_commit_confirmed(&parent_dir));

        prepare_download_destination(
            &transfer_session,
            &job1,
            &LocalPath::new(dest1.to_string_lossy().to_string()),
            &LocalPath::new(temp1.to_string_lossy().to_string()),
            &event_tx,
        )
        .await
        .expect("prepare for job1 should succeed");

        assert!(transfer_session.hardlink_commit_confirmed(&parent_dir));

        prepare_download_destination(
            &transfer_session,
            &job2,
            &LocalPath::new(dest2.to_string_lossy().to_string()),
            &LocalPath::new(temp2.to_string_lossy().to_string()),
            &event_tx,
        )
        .await
        .expect("prepare for job2 should succeed");

        assert!(transfer_session.hardlink_commit_confirmed(&parent_dir));
    }

    #[tokio::test]
    async fn directory_download_metadata_preserves_owner_permissions_for_read_only_remote_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = unique_test_dir("read-only-dir-download");
        let dest = dir.join("readonly_folder");
        std::fs::create_dir_all(&dest).expect("folder created");

        let job = TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/remote/readonly_folder")),
            destination: TransferEndpoint::Local(LocalPath::new(
                dest.to_string_lossy().to_string(),
            )),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy {
                preserve_permissions: true,
                preserve_mtime: false,
                ..MetadataPolicy::default()
            },
            conflict_policy: ConflictPolicy::Ask,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };

        let mut source_metadata = russh_sftp::protocol::FileAttributes::empty();
        source_metadata.permissions = Some(0o555);

        let (event_tx, _event_rx) = flume::bounded(10);
        super::preserve_download_metadata(&job, &source_metadata, &event_tx).await;

        let meta = std::fs::metadata(&dest).expect("metadata");
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(
            mode & 0o700,
            0o700,
            "downloaded directory must retain owner rwx permissions (got {mode:o})"
        );

        let child = dest.join("child.txt");
        std::fs::write(&child, b"hello")
            .expect("must be able to write child in downloaded directory");
    }

    #[tokio::test]
    async fn file_download_metadata_strips_setuid_setgid_sticky_bits() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp_dir =
            std::env::temp_dir().join(format!("macsftp-download-mode-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).expect("create temp dir");
        let file_path = temp_dir.join("test_file.bin");
        std::fs::write(&file_path, b"data").expect("write file");

        let job = TransferJob {
            id: TransferId(2),
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/remote/test_file.bin")),
            destination: TransferEndpoint::Local(LocalPath::new(
                file_path.to_string_lossy().to_string(),
            )),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy {
                preserve_permissions: true,
                preserve_mtime: false,
                ..MetadataPolicy::default()
            },
            conflict_policy: ConflictPolicy::Ask,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };

        let mut source_metadata = russh_sftp::protocol::FileAttributes::empty();
        // Server sends SUID + SGID + sticky bits (0o7755)
        source_metadata.permissions = Some(0o7755);

        let (event_tx, _event_rx) = flume::bounded(10);
        super::preserve_download_metadata(&job, &source_metadata, &event_tx).await;

        let meta = std::fs::metadata(&file_path).expect("metadata");
        let full_mode = meta.permissions().mode();
        assert_eq!(
            full_mode & 0o7000,
            0,
            "downloaded file must have special bits (SUID/SGID/sticky) stripped (got mode {full_mode:o})"
        );
        assert_eq!(full_mode & 0o777, 0o755);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn directory_download_metadata_strips_setuid_setgid_sticky_bits() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp_dir = std::env::temp_dir().join(format!(
            "macsftp-download-dir-mode-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).expect("create temp dir");
        let dir_path = temp_dir.join("test_dir");
        std::fs::create_dir(&dir_path).expect("create test dir");

        let job = TransferJob {
            id: TransferId(3),
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/remote/test_dir")),
            destination: TransferEndpoint::Local(LocalPath::new(
                dir_path.to_string_lossy().to_string(),
            )),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy {
                preserve_permissions: true,
                preserve_mtime: false,
                ..MetadataPolicy::default()
            },
            conflict_policy: ConflictPolicy::Ask,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };

        let mut source_metadata = russh_sftp::protocol::FileAttributes::empty();
        source_metadata.permissions = Some(0o7555);

        let (event_tx, _event_rx) = flume::bounded(10);
        super::preserve_download_metadata(&job, &source_metadata, &event_tx).await;

        let meta = std::fs::metadata(&dir_path).expect("metadata");
        let full_mode = meta.permissions().mode();
        assert_eq!(
            full_mode & 0o7000,
            0,
            "downloaded dir must have special bits (SUID/SGID/sticky) stripped (got mode {full_mode:o})"
        );
        assert_eq!(
            full_mode & 0o777,
            0o755,
            "directory retains safe permissions with owner rwx (got mode {full_mode:o})"
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn conflict_resolution_overwrite_all_bypasses_remote_stat_roundtrips() {
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::sync::atomic::AtomicU64;

        let (client_io, _server_io) = tokio::io::duplex(1024);
        let sftp_config = russh_sftp::client::Config {
            max_packet_len: 262144,
            max_concurrent_reads: 16,
            max_concurrent_writes: 16,
            max_write_packet_len: 262144,
            request_timeout_secs: 1,
        };
        // Raw session without a server running — any network round-trip would hang or fail
        let raw = Arc::new(russh_sftp::client::RawSftpSession::new_with_config(
            client_io,
            sftp_config,
        ));
        let session = super::TransferSession::Raw {
            session: raw,
            chunk_size: 256 * 1024,
            direction: TransferDirection::Upload,
        };
        let mut job = TransferJob {
            id: TransferId(101),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/source.bin")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/dest.bin")),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };
        let (event_tx, _event_rx) = flume::bounded(10);
        let cancel = CancellationToken::new();
        let conflict_context = super::TransferConflictContext {
            next_id: Arc::new(AtomicU64::new(1)),
            waiters: Arc::new(std::sync::Mutex::new(HashMap::new())),
            plan_policies: Arc::new(std::sync::Mutex::new(HashMap::new())),
        };

        // Must succeed immediately without blocking on network I/O
        let result = super::resolve_transfer_conflict(
            super::ConflictSessions {
                source: None,
                destination: Some(&session),
            },
            &super::PlanTransferFacts::default(),
            &mut job,
            TransferPlanId(1),
            &event_tx,
            &cancel,
            conflict_context,
        )
        .await;

        assert!(
            result.is_ok(),
            "OverwriteAll must bypass destination checks and succeed without round-trips"
        );
    }

    #[tokio::test]
    async fn local_copy_resume_reuses_valid_part_and_falls_back_on_source_change() {
        let unique = std::env::temp_dir().join(format!(
            "macsftp-local-copy-resume-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&unique).expect("create local copy test dir");
        let source_path = unique.join("source.bin");
        let dest_path = unique.join("dest.bin");
        let data: Vec<u8> = (0..700_000usize).map(|index| (index % 251) as u8).collect();
        std::fs::write(&source_path, &data).expect("write source");
        let metadata = std::fs::metadata(&source_path).expect("source metadata");
        let mtime = metadata
            .modified()
            .ok()
            .map(|modified| Timestamp::from_system_time(modified).truncated_to_secs());
        let temp_path = crate::transfer_job::local_temporary_path(
            &LocalPath::new(dest_path.display().to_string()),
            TransferId(7781),
        );
        let committed_offset = 300_123u64;
        let mut part = data[..committed_offset as usize].to_vec();
        part.extend_from_slice(&[0xEE; 512]);
        std::fs::write(temp_path.as_str(), &part).expect("write partial part");

        let job = TransferJob {
            id: TransferId(7781),
            direction: TransferDirection::LocalCopy,
            source: TransferEndpoint::Local(LocalPath::new(source_path.display().to_string())),
            destination: TransferEndpoint::Local(LocalPath::new(dest_path.display().to_string())),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };
        let checkpoint = crate::transfer_job::ResumeCheckpoint {
            part_path: temp_path.as_str().to_string(),
            committed_offset,
            source_size: data.len() as u64,
            source_mtime: mtime,
        };
        let (event_tx, _event_rx) = flume::bounded(64);
        let mut pause_snapshot = crate::transfer_job::PauseSnapshot::default();
        crate::transfer_job::local_copy_transfer(
            &crate::transfer_job::PlanTransferFacts::default(),
            &job,
            &event_tx,
            &CancellationToken::new(),
            true,
            Some(&checkpoint),
            &crate::transfer_job::AtomicU8::new(crate::transfer_job::STOP_REASON_NONE),
            &mut pause_snapshot,
        )
        .await
        .expect("valid local copy checkpoint should resume");
        assert_eq!(
            std::fs::read(&dest_path).expect("read resumed destination"),
            data
        );
        assert!(!std::path::Path::new(temp_path.as_str()).exists());

        let second_dest = unique.join("dest-stale-mtime.bin");
        let second_temp = crate::transfer_job::local_temporary_path(
            &LocalPath::new(second_dest.display().to_string()),
            TransferId(7782),
        );
        std::fs::write(second_temp.as_str(), b"wrong partial bytes")
            .expect("write stale partial part");
        let mut stale_job = job.clone();
        stale_job.id = TransferId(7782);
        stale_job.destination =
            TransferEndpoint::Local(LocalPath::new(second_dest.display().to_string()));
        let stale_checkpoint = crate::transfer_job::ResumeCheckpoint {
            part_path: second_temp.as_str().to_string(),
            committed_offset: 19,
            source_size: data.len() as u64,
            source_mtime: mtime
                .map(|value| Timestamp(value.0 + std::time::Duration::from_secs(60))),
        };
        crate::transfer_job::local_copy_transfer(
            &crate::transfer_job::PlanTransferFacts::default(),
            &stale_job,
            &event_tx,
            &CancellationToken::new(),
            true,
            Some(&stale_checkpoint),
            &crate::transfer_job::AtomicU8::new(crate::transfer_job::STOP_REASON_NONE),
            &mut crate::transfer_job::PauseSnapshot::default(),
        )
        .await
        .expect("mismatched source mtime should fall back to offset zero");
        assert_eq!(
            std::fs::read(&second_dest).expect("read fallback destination"),
            data
        );
        assert!(!std::path::Path::new(second_temp.as_str()).exists());
        let _ = std::fs::remove_dir_all(&unique);
    }

    mod proptest_invariants {
        use super::*;
        use proptest::prelude::*;

        fn arb_clean_seg() -> impl Strategy<Value = String> {
            prop::string::string_regex("[a-zA-Z0-9._-]{1,10}")
                .expect("valid regex")
                .prop_filter("exclude dot segments", |s| s != "." && s != "..")
        }

        proptest! {
            #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
            #[test]
            fn inv_validate_download_symlink_rejects_absolute_backslash_tilde_drive_and_bidi(
                seg in arb_clean_seg(),
                bad_prefix in prop_oneof![
                    Just("/".to_string()),
                    Just("\\".to_string()),
                    Just("~".to_string()),
                    Just("C:".to_string()),
                    Just("z:".to_string()),
                ],
            ) {
                let root = LocalPath::new("/tmp/downloads/tree");
                let dest = LocalPath::new("/tmp/downloads/tree/sub/link");
                let target = format!("{bad_prefix}{seg}");
                prop_assert!(
                    validate_download_symlink_target(Some(&root), &dest, &target).is_err(),
                    "unsafe symlink target {target:?} was accepted"
                );
            }

            #[test]
            fn inv_validate_download_symlink_rejects_lexical_escape_above_root(
                depth in 0usize..5,
                extra_ups in 1usize..4,
                tail in arb_clean_seg(),
            ) {
                let root = LocalPath::new("/tmp/downloads/tree");
                let mut dest = String::from("/tmp/downloads/tree");
                for i in 0..depth {
                    dest.push_str(&format!("/d{i}"));
                }
                dest.push_str("/link");
                let mut target = String::new();
                for _ in 0..(depth + extra_ups) {
                    target.push_str("../");
                }
                target.push_str(&tail);
                prop_assert!(
                    validate_download_symlink_target(Some(&root), &LocalPath::new(dest), &target)
                        .is_err(),
                    "escaping target {target:?} at depth {depth} was accepted"
                );
            }

            #[test]
            fn inv_local_download_destination_is_strictly_inside_root(
                relative in prop_oneof![
                    Just(String::new()),
                    arb_clean_seg(),
                    (arb_clean_seg(), arb_clean_seg()).prop_map(|(a, b)| format!("{a}/{b}")),
                    Just("../escape".to_string()),
                    Just("/etc/passwd".to_string()),
                    Just("bad\u{202E}name".to_string()),
                ],
            ) {
                let root = LocalPath::new("/tmp/downloads/root");
                if let Ok(dest) = local_download_destination(&root, &relative) {
                    let root_p = std::path::Path::new(root.as_str());
                    let dest_p = std::path::Path::new(dest.as_str());
                    prop_assert!(dest_p.starts_with(root_p));
                    prop_assert_ne!(
                        dest_p,
                        root_p,
                        "local_download_destination({:?}, {:?}) returned root itself!",
                        root.as_str(),
                        relative
                    );
                }
            }

            #[test]
            fn inv_remote_temporary_path_preserves_absolute_path_and_parent(
                parent_parts in prop::collection::vec(arb_clean_seg(), 0..4),
                name in arb_clean_seg(),
                tid in 1u64..1000,
            ) {
                let dest_str = if parent_parts.is_empty() {
                    format!("/{name}")
                } else {
                    format!("/{}/{name}", parent_parts.join("/"))
                };
                let dest = RemotePath::new(dest_str.clone());
                let temp = remote_temporary_path(&dest, TransferId(tid));
                prop_assert!(
                    temp.as_str().starts_with('/'),
                    "remote_temporary_path({:?}) lost leading slash: {:?}",
                    dest_str,
                    temp.as_str()
                );
                prop_assert_eq!(
                    temp.parent(),
                    dest.parent(),
                    "remote_temporary_path({:?}) changed parent: {:?}",
                    dest_str,
                    temp.as_str()
                );
            }

            #[test]
            fn inv_rename_destination_preserves_leading_slash_for_root_files(
                old_name in arb_clean_seg(),
                new_name in arb_clean_seg(),
            ) {
                let dest_str = format!("/{old_name}");
                let mut job = TransferJob {
                    id: TransferId(1),
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new("/tmp/src")),
                    destination: TransferEndpoint::Remote(RemotePath::new(dest_str.clone())),
                    state: TransferState::Queued,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::Ask,
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(100),
                };
                rename_destination(&mut job, &new_name).expect("valid rename");
                if let TransferEndpoint::Remote(updated) = &job.destination {
                    prop_assert!(
                        updated.as_str().starts_with('/'),
                        "rename_destination({:?} -> {:?}) lost leading slash: {:?}",
                        dest_str,
                        new_name,
                        updated.as_str()
                    );
                }
            }

            #[test]
            fn inv_rename_destination_rejects_bidi_and_control_chars(
                bad_char in prop_oneof![Just('\0'), Just('\n'), Just('\u{202E}'), Just('\x1b'), Just('\\')],
                prefix in arb_clean_seg(),
            ) {
                let mut job = TransferJob {
                    id: TransferId(1),
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new("/tmp/src")),
                    destination: TransferEndpoint::Remote(RemotePath::new("/srv/existing.txt")),
                    state: TransferState::Queued,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::Ask,
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(100),
                };
                let new_name = format!("{prefix}{bad_char}tail");
                prop_assert!(
                    rename_destination(&mut job, &new_name).is_err(),
                    "rename_destination accepted control/bidi name {:?}",
                    new_name
                );
            }

            /// Regression for f5c5773:
            /// Special files (FIFO/socket/char/block) are skipped ONLY when the
            /// server actually reported mode bits; regular files, directories,
            /// symlinks, and unreported permissions are never skipped.
            #[test]
            fn fix_f5c5773_special_file_detection_matches_posix_file_type_bits(
                perms in prop::option::of(prop_oneof![
                    Just(0o100644u32), // regular
                    Just(0o040755u32), // dir
                    Just(0o120777u32), // symlink
                    Just(0o010644u32), // FIFO
                    Just(0o020600u32), // char device
                    Just(0o060600u32), // block device
                    Just(0o140755u32), // socket
                    any::<u32>(),
                ]),
            ) {
                let attrs = FileAttributes {
                    permissions: perms,
                    ..Default::default()
                };
                let skipped = is_unsupported_remote_file(&attrs);
                match perms {
                    None => prop_assert!(!skipped, "unreported mode must never be skipped"),
                    Some(mode) => {
                        let file_type_bits = mode & 0o170000;
                        let is_standard = matches!(
                            file_type_bits,
                            0o100000 | 0o040000 | 0o120000
                        );
                        prop_assert_eq!(
                            skipped,
                            !is_standard,
                            "mode {:#o} (type {:#o}) produced unexpected skip={}",
                            mode,
                            file_type_bits,
                            skipped
                        );
                    }
                }
            }
        }

        #[test]
        fn inv_validate_download_symlink_chain_cannot_escape_root_under_os_resolution() {
            // Two symlinks individually accepted by validate_download_symlink_target:
            // 1. <root>/hop -> "."
            // 2. <root>/escape -> "hop/.."
            // Under POSIX/macOS resolution, <root>/escape resolves to <root>/./.. = parent(root)!
            let unique =
                std::env::temp_dir().join(format!("macsftp-symlink-chain-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&unique);
            let root = unique.join("dl");
            std::fs::create_dir_all(&root).expect("create root dir");

            let root_lp = LocalPath::new(root.to_string_lossy().to_string());
            let hop_path = root.join("hop");
            let escape_path = root.join("escape");
            let hop_lp = LocalPath::new(hop_path.to_string_lossy().to_string());
            let escape_lp = LocalPath::new(escape_path.to_string_lossy().to_string());

            let hop_ok = validate_download_symlink_target(Some(&root_lp), &hop_lp, ".").is_ok();
            let escape_ok =
                validate_download_symlink_target(Some(&root_lp), &escape_lp, "hop/..").is_ok();

            if hop_ok && escape_ok {
                std::os::unix::fs::symlink(".", &hop_path).expect("create hop symlink");
                std::os::unix::fs::symlink("hop/..", &escape_path).expect("create escape symlink");
                let canonical_root = std::fs::canonicalize(&root).expect("canonicalize root");
                let canonical_escape =
                    std::fs::canonicalize(&escape_path).expect("canonicalize escape");
                let _ = std::fs::remove_dir_all(&unique);
                assert!(
                    canonical_escape.starts_with(&canonical_root),
                    "accepted symlink chain escaped download root: root={}, resolved={}",
                    canonical_root.display(),
                    canonical_escape.display()
                );
            } else {
                let _ = std::fs::remove_dir_all(&unique);
            }
        }

        #[test]
        fn remote_path_normalization_and_descendant_guards_handle_edges() {
            use crate::transfer_job::{
                is_same_or_descendant_remote_path, normalize_remote_path, remote_relay_destination,
            };

            assert_eq!(normalize_remote_path("/"), "/");
            assert_eq!(normalize_remote_path("///"), "/");
            assert_eq!(normalize_remote_path("/srv/a/b/"), "/srv/a/b");
            assert_eq!(normalize_remote_path("/srv//a///b/"), "/srv/a/b");
            assert_eq!(normalize_remote_path("/srv/a/./b/../c"), "/srv/a/c");

            assert!(is_same_or_descendant_remote_path(
                &RemotePath::new("/srv/dir"),
                &RemotePath::new("/srv/dir")
            ));
            assert!(is_same_or_descendant_remote_path(
                &RemotePath::new("/srv/dir/"),
                &RemotePath::new("/srv/dir")
            ));
            assert!(is_same_or_descendant_remote_path(
                &RemotePath::new("/srv/dir"),
                &RemotePath::new("/srv/dir/sub/deep")
            ));
            assert!(is_same_or_descendant_remote_path(
                &RemotePath::new("/"),
                &RemotePath::new("/srv/dir")
            ));
            assert!(!is_same_or_descendant_remote_path(
                &RemotePath::new("/srv/dir"),
                &RemotePath::new("/srv/dir2")
            ));
            assert!(!is_same_or_descendant_remote_path(
                &RemotePath::new("/srv/dir"),
                &RemotePath::new("/srv/other/dir")
            ));

            assert_eq!(
                remote_relay_destination(&RemotePath::new("/dst"), "sub/file.txt")
                    .expect("sub/file.txt")
                    .as_str(),
                "/dst/sub/file.txt"
            );
            assert_eq!(
                remote_relay_destination(&RemotePath::new("/dst/"), "file.txt")
                    .expect("file.txt")
                    .as_str(),
                "/dst/file.txt"
            );
            assert_eq!(
                remote_relay_destination(&RemotePath::new("/"), "file.txt")
                    .expect("root file.txt")
                    .as_str(),
                "/file.txt"
            );
            assert!(
                remote_relay_destination(&RemotePath::new("/dst/dir"), "").is_err(),
                "empty relative path must be rejected"
            );
            assert!(
                remote_relay_destination(&RemotePath::new("/dst/dir"), "../escape").is_err(),
                "parent traversal segment must be rejected"
            );
            assert!(
                remote_relay_destination(&RemotePath::new("/dst/dir"), "sub\\win").is_err(),
                "backslash must be rejected"
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn ensure_safe_local_directory_blocks_symlink_traversal_and_allows_macos_temp_ancestors()
         {
            use std::os::unix::fs::symlink;

            let unique = std::env::temp_dir().join(format!(
                "macsftp-symlink-traversal-guard-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or(0)
            ));
            let outside = unique.join("outside");
            let dest_root = unique.join("dest_root");
            std::fs::create_dir_all(&outside).expect("create outside dir");
            std::fs::create_dir_all(&dest_root).expect("create dest_root");
            symlink(&outside, dest_root.join("sub")).expect("create symlinked subdir");

            let facts = crate::transfer_job::PlanTransferFacts::default();
            let root_local = LocalPath::new(dest_root.display().to_string());
            facts.set_destination_root(root_local.clone());
            let mut slot = TransferSessionSlot::for_test();
            slot.facts = facts.clone();
            let cancel = CancellationToken::new();

            // 1. File, deep file, directory, and local copy targeting dest_root/sub/... must all fail.
            let file_via_link = LocalPath::new(dest_root.join("sub/pwn.txt").display().to_string());
            let err =
                crate::transfer_job::ensure_local_parent_directory(&slot, &file_via_link, &cancel)
                    .await
                    .expect_err("file download parent traversing symlink must be rejected");
            assert_eq!(err.code, ErrorCode::UnsupportedSymlink);

            let deep_file_via_link =
                LocalPath::new(dest_root.join("sub/deep/pwn.txt").display().to_string());
            let err = crate::transfer_job::ensure_local_parent_directory(
                &slot,
                &deep_file_via_link,
                &cancel,
            )
            .await
            .expect_err("nested parent traversing symlink must be rejected");
            assert_eq!(err.code, ErrorCode::UnsupportedSymlink);
            assert!(
                !outside.join("deep").exists(),
                "outside directory must remain completely untouched"
            );

            let err = crate::transfer_job::ensure_local_parent_directory_with_facts(
                &facts,
                &deep_file_via_link,
                &cancel,
            )
            .await
            .expect_err("local copy parent traversing symlink must be rejected");
            assert_eq!(err.code, ErrorCode::UnsupportedSymlink);

            let (event_tx, _event_rx) = flume::bounded(16);
            let dir_job = TransferJob {
                id: TransferId(701),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/remote/sub/nested")),
                destination: TransferEndpoint::Local(LocalPath::new(
                    dest_root.join("sub/nested").display().to_string(),
                )),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::OverwriteAll,
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            };
            let dir_attrs = russh_sftp::protocol::FileAttributes {
                permissions: Some(0o040755),
                ..russh_sftp::protocol::FileAttributes::empty()
            };
            let err = crate::transfer_job::download_directory(
                &slot, &dir_job, &dir_attrs, &event_tx, &cancel, false,
            )
            .await
            .expect_err("download_directory traversing symlink must be rejected");
            assert_eq!(err.code, ErrorCode::UnsupportedSymlink);
            assert!(!outside.join("nested").exists());

            // 2. Normal nested real directory creation and valid relative symlink under macOS temp_dir succeed.
            let real_nested_file =
                LocalPath::new(dest_root.join("real/nested/ok.txt").display().to_string());
            crate::transfer_job::ensure_local_parent_directory(&slot, &real_nested_file, &cancel)
                .await
                .expect("real nested directories under macOS temp_dir must succeed");
            assert!(dest_root.join("real/nested").is_dir());
            crate::transfer_job::validate_download_symlink_target(
                Some(&root_local),
                &LocalPath::new(dest_root.join("real/nested/rel").display().to_string()),
                "../sibling",
            )
            .expect("valid relative symlink inside real nested dir must be allowed");

            // 3. Single-file download directly into `/tmp/<file>` must not falsely reject macOS `/tmp -> /private/tmp`.
            let single_file_root = LocalPath::new(format!(
                "/tmp/macsftp-single-file-anchor-{}.txt",
                std::process::id()
            ));
            crate::transfer_job::ensure_safe_local_directory(
                Some(&single_file_root),
                std::path::Path::new("/tmp"),
                &cancel,
                "Download Folder Creation Failed",
            )
            .await
            .expect("macOS /tmp ancestor above destination_root must be permitted");

            let _ = std::fs::remove_dir_all(&unique);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn download_directory_rejects_symlink_destination_root_when_not_clearing() {
            use std::os::unix::fs::{PermissionsExt, symlink};

            let unique = std::env::temp_dir().join(format!(
                "macsftp-symlink-root-dir-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or(0)
            ));
            let outside = unique.join("outside");
            let dest_link = unique.join("dest_root");
            std::fs::create_dir_all(&outside).expect("create outside");
            std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o700))
                .expect("set outside mode");
            symlink(&outside, &dest_link).expect("create root symlink");

            let facts = crate::transfer_job::PlanTransferFacts::default();
            facts.set_destination_root(LocalPath::new(dest_link.display().to_string()));
            let mut slot = TransferSessionSlot::for_test();
            slot.facts = facts;

            let (event_tx, _event_rx) = flume::bounded(16);
            let cancel = CancellationToken::new();
            let job = TransferJob {
                id: TransferId(702),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/remote/root")),
                destination: TransferEndpoint::Local(LocalPath::new(
                    dest_link.display().to_string(),
                )),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::Ask,
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            };
            let attrs = russh_sftp::protocol::FileAttributes {
                permissions: Some(0o040755),
                ..russh_sftp::protocol::FileAttributes::empty()
            };
            let err = crate::transfer_job::download_directory(
                &slot, &job, &attrs, &event_tx, &cancel, false,
            )
            .await
            .expect_err("symlink destination_root must be rejected when not clearing");
            assert_eq!(err.code, ErrorCode::UnsupportedSymlink);
            let outside_mode = std::fs::symlink_metadata(&outside)
                .expect("stat outside")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                outside_mode, 0o700,
                "outside directory mode must not be modified through symlink"
            );

            let _ = std::fs::remove_dir_all(&unique);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn ensure_safe_local_directory_blocks_case_collision_and_post_creation_symlink_swap()
        {
            use std::os::unix::fs::symlink;

            let unique = std::env::temp_dir().join(format!(
                "macsftp-symlink-case-swap-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or(0)
            ));
            let outside = unique.join("outside");
            let dest_root = unique.join("dest_root");
            let real_dir = dest_root.join("real");
            std::fs::create_dir_all(&outside).expect("create outside");
            std::fs::create_dir_all(&real_dir).expect("create real dir");
            // Legal relative symlink `Sub -> real` inside `dest_root`.
            symlink("real", dest_root.join("Sub")).expect("create relative symlink Sub");

            let root_local = LocalPath::new(dest_root.display().to_string());
            let cancel = CancellationToken::new();

            // Exact-case traversal through `Sub` is always rejected.
            let err = crate::transfer_job::ensure_safe_local_directory(
                Some(&root_local),
                &dest_root.join("Sub/nested"),
                &cancel,
                "Download Folder Creation Failed",
            )
            .await
            .expect_err("traversing symlink Sub must be rejected");
            assert_eq!(err.code, ErrorCode::UnsupportedSymlink);
            assert!(!real_dir.join("nested").exists());

            // On case-insensitive filesystems (default macOS APFS), `sub` resolves to `Sub`
            // and must also be rejected rather than writing into `real/`.
            if std::fs::symlink_metadata(dest_root.join("sub")).is_ok() {
                let err = crate::transfer_job::ensure_safe_local_directory(
                    Some(&root_local),
                    &dest_root.join("sub/nested"),
                    &cancel,
                    "Download Folder Creation Failed",
                )
                .await
                .expect_err("case-colliding `sub` resolving to symlink `Sub` must be rejected");
                assert_eq!(err.code, ErrorCode::UnsupportedSymlink);
                assert!(!real_dir.join("nested").exists());
            }

            // Even after a real directory is verified once, swapping it to a symlink must be
            // caught on the next call (no stale verified_directories cache bypass).
            let swappable = dest_root.join("swappable");
            crate::transfer_job::ensure_safe_local_directory(
                Some(&root_local),
                &swappable,
                &cancel,
                "Download Folder Creation Failed",
            )
            .await
            .expect("initial real dir creation should succeed");
            std::fs::remove_dir(&swappable).expect("remove real dir");
            symlink(&outside, &swappable).expect("swap dir with symlink to outside");

            let err = crate::transfer_job::ensure_safe_local_directory(
                Some(&root_local),
                &swappable.join("payload_dir"),
                &cancel,
                "Download Folder Creation Failed",
            )
            .await
            .expect_err("swapped symlink must be rejected without stale cache bypass");
            assert_eq!(err.code, ErrorCode::UnsupportedSymlink);
            assert!(!outside.join("payload_dir").exists());

            let _ = std::fs::remove_dir_all(&unique);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn preserve_download_metadata_does_not_follow_symlinks() {
            use std::os::unix::fs::{PermissionsExt, symlink};

            let unique = std::env::temp_dir().join(format!(
                "macsftp-preserve-meta-symlink-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or(0)
            ));
            let outside = unique.join("outside");
            let dest = unique.join("dest");
            std::fs::create_dir_all(&outside).expect("create outside");
            std::fs::create_dir_all(&dest).expect("create dest");

            let outside_file = outside.join("secret.txt");
            std::fs::write(&outside_file, b"keep-me-safe").expect("write outside file");
            std::fs::set_permissions(&outside_file, std::fs::Permissions::from_mode(0o600))
                .expect("chmod outside file");
            let original_mtime =
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
            std::fs::File::open(&outside_file)
                .expect("open outside file")
                .set_times(std::fs::FileTimes::new().set_modified(original_mtime))
                .expect("set outside mtime");

            let outside_dir = outside.join("secret_dir");
            std::fs::create_dir(&outside_dir).expect("create outside dir");
            std::fs::set_permissions(&outside_dir, std::fs::Permissions::from_mode(0o700))
                .expect("chmod outside dir");
            std::fs::File::open(&outside_dir)
                .expect("open outside dir")
                .set_times(std::fs::FileTimes::new().set_modified(original_mtime))
                .expect("set outside dir mtime");

            let link_file = dest.join("link_file");
            let link_dir = dest.join("link_dir");
            symlink(&outside_file, &link_file).expect("symlink file");
            symlink(&outside_dir, &link_dir).expect("symlink dir");

            let (event_tx, event_rx) = flume::bounded(16);
            let file_job = TransferJob {
                id: TransferId(703),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/remote/a")),
                destination: TransferEndpoint::Local(LocalPath::new(
                    link_file.display().to_string(),
                )),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::OverwriteAll,
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            };
            let attacker_attrs = russh_sftp::protocol::FileAttributes {
                permissions: Some(0o777),
                mtime: Some(1_710_000_000),
                ..russh_sftp::protocol::FileAttributes::empty()
            };
            crate::transfer_job::preserve_download_metadata(&file_job, &attacker_attrs, &event_tx)
                .await;

            let dir_job = TransferJob {
                id: TransferId(704),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/remote/d")),
                destination: TransferEndpoint::Local(LocalPath::new(
                    link_dir.display().to_string(),
                )),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::OverwriteAll,
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            };
            let attacker_dir_attrs = russh_sftp::protocol::FileAttributes {
                permissions: Some(0o040777),
                mtime: Some(1_710_000_000),
                ..russh_sftp::protocol::FileAttributes::empty()
            };
            crate::transfer_job::preserve_download_metadata(
                &dir_job,
                &attacker_dir_attrs,
                &event_tx,
            )
            .await;

            let file_meta = std::fs::symlink_metadata(&outside_file).expect("stat outside file");
            assert_eq!(
                file_meta.permissions().mode() & 0o777,
                0o600,
                "outside file permissions must not be changed through symlink"
            );
            assert_eq!(
                file_meta.modified().expect("outside file mtime"),
                original_mtime,
                "outside file mtime must not be changed through symlink"
            );

            let dir_meta = std::fs::symlink_metadata(&outside_dir).expect("stat outside dir");
            assert_eq!(
                dir_meta.permissions().mode() & 0o777,
                0o700,
                "outside dir permissions must not be changed through symlink"
            );
            assert_eq!(
                dir_meta.modified().expect("outside dir mtime"),
                original_mtime,
                "outside dir mtime must not be changed through symlink"
            );

            let mut warnings = 0;
            while let Ok(event) = event_rx.try_recv() {
                if matches!(
                    event,
                    macsftp_core::AppEvent::TransferWarning(w)
                        if w.code == ErrorCode::MetadataPreservationFailed
                ) {
                    warnings += 1;
                }
            }
            assert_eq!(
                warnings, 2,
                "both symlink metadata attempts must emit MetadataPreservationFailed warnings"
            );

            let _ = std::fs::remove_dir_all(&unique);
        }

        #[tokio::test]
        async fn rename_apply_to_all_uses_append_copy_suffix_and_wakes_concurrent_waiters() {
            use std::collections::HashMap;
            use std::sync::atomic::AtomicU64;
            use std::sync::{Arc, Mutex};

            let unique = std::env::temp_dir().join(format!(
                "macsftp-rename-apply-all-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir_all(&unique).expect("create temp dir");
            let dst_a = unique.join("alpha.txt");
            let dst_b = unique.join("beta.txt");
            let dst_c = unique.join("gamma.txt");
            std::fs::write(&dst_a, b"existing-a").expect("write existing alpha");
            std::fs::write(&dst_b, b"existing-b").expect("write existing beta");
            std::fs::write(&dst_c, b"existing-c").expect("write existing gamma");
            for id in 1..=3 {
                std::fs::write(unique.join(format!("src-{id}.txt")), b"source-payload")
                    .expect("write source file");
            }

            let plan_id = TransferPlanId(301);
            let waiters = Arc::new(Mutex::new(HashMap::new()));
            let plan_policies = Arc::new(Mutex::new(HashMap::new()));
            let context = crate::transfer_job::TransferConflictContext {
                waiters: Arc::clone(&waiters),
                next_id: Arc::new(AtomicU64::new(1)),
                plan_policies: Arc::clone(&plan_policies),
            };
            let (event_tx, event_rx) = flume::bounded(16);
            let cancel = CancellationToken::new();

            let make_job = |id: u64, dst: &std::path::Path, policy: ConflictPolicy| TransferJob {
                id: TransferId(id),
                direction: TransferDirection::LocalCopy,
                source: TransferEndpoint::Local(LocalPath::new(
                    unique.join(format!("src-{id}.txt")).display().to_string(),
                )),
                destination: TransferEndpoint::Local(LocalPath::new(dst.display().to_string())),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: policy,
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            };

            let mut job_a = make_job(1, &dst_a, ConflictPolicy::Ask);
            let mut job_b = make_job(2, &dst_b, ConflictPolicy::Ask);

            let tx_a = event_tx.clone();
            let cancel_a = cancel.clone();
            let ctx_a = context.clone();
            let task_a = tokio::spawn(async move {
                let res = crate::transfer_job::resolve_transfer_conflict(
                    crate::transfer_job::ConflictSessions {
                        source: None,
                        destination: None,
                    },
                    &crate::transfer_job::PlanTransferFacts::default(),
                    &mut job_a,
                    plan_id,
                    &tx_a,
                    &cancel_a,
                    ctx_a,
                )
                .await;
                (res, job_a)
            });

            let tx_b = event_tx.clone();
            let cancel_b = cancel.clone();
            let ctx_b = context.clone();
            let task_b = tokio::spawn(async move {
                let res = crate::transfer_job::resolve_transfer_conflict(
                    crate::transfer_job::ConflictSessions {
                        source: None,
                        destination: None,
                    },
                    &crate::transfer_job::PlanTransferFacts::default(),
                    &mut job_b,
                    plan_id,
                    &tx_b,
                    &cancel_b,
                    ctx_b,
                )
                .await;
                (res, job_b)
            });

            // Wait for both jobs to register their conflict prompts.
            let mut prompts = Vec::new();
            for _ in 0..2 {
                let event =
                    tokio::time::timeout(std::time::Duration::from_secs(5), event_rx.recv_async())
                        .await
                        .expect("conflict prompt should arrive")
                        .expect("event channel open");
                match event {
                    macsftp_core::AppEvent::TransferConflict(prompt) => prompts.push(prompt),
                    other => panic!("expected TransferConflict, got {other:?}"),
                }
            }
            let prompt_a = prompts
                .iter()
                .find(|p| p.transfer_id == TransferId(1))
                .expect("prompt for job A");

            // Resolve job A with Rename + apply_to_all = true.
            let waiter_a = waiters
                .lock()
                .expect("lock waiters")
                .remove(&prompt_a.request_id)
                .expect("waiter A registered");
            waiter_a
                .sender
                .send(crate::transfer_job::ConflictResolution::Decision(
                    macsftp_core::ConflictDecision::Rename {
                        new_name: "custom-alpha.txt".to_string(),
                        apply_to_all: true,
                    },
                ))
                .expect("send decision to job A");

            let (res_a, job_a) = task_a.await.expect("task A must not panic");
            res_a.expect("job A must succeed with explicit name");
            assert_eq!(
                job_a.destination,
                TransferEndpoint::Local(LocalPath::new(
                    unique.join("custom-alpha.txt").display().to_string()
                ))
            );

            // Concurrent waiter B must be woken automatically and renamed with its own copy suffix.
            let (res_b, job_b) = tokio::time::timeout(std::time::Duration::from_secs(5), task_b)
                .await
                .expect("concurrent waiter B must be woken by apply_to_all")
                .expect("task B must not panic");
            res_b.expect("job B must succeed via AppendCopySuffix");
            assert_eq!(
                job_b.destination,
                TransferEndpoint::Local(LocalPath::new(
                    unique.join("beta (copy).txt").display().to_string()
                ))
            );

            // Plan policy must be AppendCopySuffix (not ExplicitName("custom-alpha.txt")).
            let stored_policy = plan_policies
                .lock()
                .expect("lock plan_policies")
                .get(&plan_id)
                .cloned();
            assert_eq!(
                stored_policy,
                Some(ConflictPolicy::RenameAll(
                    macsftp_core::RenameStrategy::AppendCopySuffix
                ))
            );

            // Subsequent job C using the stored plan policy also gets its own unique copy name.
            let mut job_c = make_job(3, &dst_c, stored_policy.expect("policy stored"));
            crate::transfer_job::resolve_transfer_conflict(
                crate::transfer_job::ConflictSessions {
                    source: None,
                    destination: None,
                },
                &crate::transfer_job::PlanTransferFacts::default(),
                &mut job_c,
                plan_id,
                &event_tx,
                &cancel,
                context,
            )
            .await
            .expect("job C must succeed with unique copy name");
            assert_eq!(
                job_c.destination,
                TransferEndpoint::Local(LocalPath::new(
                    unique.join("gamma (copy).txt").display().to_string()
                ))
            );

            let _ = std::fs::remove_dir_all(&unique);
        }

        #[tokio::test]
        async fn append_copy_suffix_increments_until_first_available_name() {
            let unique = std::env::temp_dir().join(format!(
                "macsftp-copy-suffix-inc-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir_all(&unique).expect("create temp dir");
            let base = unique.join("report.txt");
            std::fs::write(&base, b"v0").expect("write base");
            std::fs::write(unique.join("report (copy).txt"), b"v1").expect("write copy 1");
            std::fs::write(unique.join("report (copy 2).txt"), b"v2").expect("write copy 2");

            let mut job = TransferJob {
                id: TransferId(401),
                direction: TransferDirection::LocalCopy,
                source: TransferEndpoint::Local(LocalPath::new(
                    unique.join("src.txt").display().to_string(),
                )),
                destination: TransferEndpoint::Local(LocalPath::new(base.display().to_string())),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::RenameAll(
                    macsftp_core::RenameStrategy::AppendCopySuffix,
                ),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            };
            crate::transfer_job::rename_to_unique_copy_destination(None, &mut job)
                .await
                .expect("should find first available incremented copy name");
            assert_eq!(
                job.destination,
                TransferEndpoint::Local(LocalPath::new(
                    unique.join("report (copy 3).txt").display().to_string()
                ))
            );

            // Also verify extensionless filename format.
            let no_ext = unique.join("README");
            std::fs::write(&no_ext, b"v0").expect("write README");
            std::fs::write(unique.join("README (copy)"), b"v1").expect("write README copy");
            job.destination = TransferEndpoint::Local(LocalPath::new(no_ext.display().to_string()));
            crate::transfer_job::rename_to_unique_copy_destination(None, &mut job)
                .await
                .expect("should find incremented extensionless copy name");
            assert_eq!(
                job.destination,
                TransferEndpoint::Local(LocalPath::new(
                    unique.join("README (copy 2)").display().to_string()
                ))
            );

            let _ = std::fs::remove_dir_all(&unique);
        }

        #[tokio::test]
        async fn remote_transfer_mock_server_edge_cases() {
            use russh_sftp::protocol::{
                Attrs, Data, FileAttributes, Handle, OpenFlags, Status, StatusCode, Version,
            };
            use russh_sftp::server::{self, Handler, StatusReply};
            use std::collections::{HashMap, HashSet};
            use std::sync::{Arc, Mutex};

            #[derive(Clone, Default)]
            struct MockOverwriteState {
                files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
                handles: Arc<Mutex<HashMap<String, String>>>,
                next_handle: Arc<std::sync::atomic::AtomicU64>,
                deny_remove_path: String,
                deny_setstat: bool,
                size_setstat_calls: Arc<std::sync::atomic::AtomicU64>,
                removed_paths: Arc<Mutex<HashSet<String>>>,
            }

            #[derive(Debug)]
            enum MockErr {
                NoSuchFile,
                PermissionDenied,
                OpUnsupported,
                Eof,
            }

            impl From<MockErr> for StatusReply {
                fn from(err: MockErr) -> Self {
                    match err {
                        MockErr::NoSuchFile => StatusReply::new(StatusCode::NoSuchFile),
                        MockErr::PermissionDenied => StatusReply::new(StatusCode::PermissionDenied),
                        MockErr::OpUnsupported => StatusReply::new(StatusCode::OpUnsupported),
                        MockErr::Eof => StatusReply::new(StatusCode::Eof),
                    }
                }
            }

            impl Handler for MockOverwriteState {
                type Error = MockErr;

                fn unimplemented(&self) -> Self::Error {
                    MockErr::OpUnsupported
                }

                async fn init(
                    &mut self,
                    _version: u32,
                    _extensions: HashMap<String, String>,
                ) -> Result<Version, Self::Error> {
                    Ok(Version::new())
                }

                async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
                    if path == "/remote" || path == "/src" {
                        let mut attrs = FileAttributes::empty();
                        attrs.permissions = Some(0o040755);
                        return Ok(Attrs { id, attrs });
                    }
                    let files = self.files.lock().expect("lock files");
                    let Some(data) = files.get(&path) else {
                        return Err(MockErr::NoSuchFile);
                    };
                    let mut attrs = FileAttributes::empty();
                    attrs.size = Some(data.len() as u64);
                    attrs.permissions = Some(0o100644);
                    Ok(Attrs { id, attrs })
                }

                async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
                    self.stat(id, path).await
                }

                async fn open(
                    &mut self,
                    id: u32,
                    filename: String,
                    pflags: OpenFlags,
                    _attrs: FileAttributes,
                ) -> Result<Handle, Self::Error> {
                    if pflags.contains(OpenFlags::CREATE) {
                        self.files
                            .lock()
                            .expect("lock files")
                            .entry(filename.clone())
                            .or_default();
                    } else if !self
                        .files
                        .lock()
                        .expect("lock files")
                        .contains_key(&filename)
                    {
                        return Err(MockErr::NoSuchFile);
                    }
                    let hid = format!(
                        "h-{}",
                        self.next_handle
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    );
                    self.handles
                        .lock()
                        .expect("lock handles")
                        .insert(hid.clone(), filename);
                    Ok(Handle { id, handle: hid })
                }

                async fn read(
                    &mut self,
                    id: u32,
                    handle: String,
                    offset: u64,
                    len: u32,
                ) -> Result<Data, Self::Error> {
                    let path = self
                        .handles
                        .lock()
                        .expect("lock handles")
                        .get(&handle)
                        .cloned()
                        .ok_or(MockErr::NoSuchFile)?;
                    let files = self.files.lock().expect("lock files");
                    let data = files.get(&path).ok_or(MockErr::NoSuchFile)?;
                    let start = offset as usize;
                    if start >= data.len() {
                        return Err(MockErr::Eof);
                    }
                    let end = (start + len as usize).min(data.len());
                    Ok(Data {
                        id,
                        data: data[start..end].to_vec(),
                    })
                }

                async fn write(
                    &mut self,
                    id: u32,
                    handle: String,
                    offset: u64,
                    data: Vec<u8>,
                ) -> Result<Status, Self::Error> {
                    let path = self
                        .handles
                        .lock()
                        .expect("lock handles")
                        .get(&handle)
                        .cloned()
                        .ok_or(MockErr::NoSuchFile)?;
                    let mut files = self.files.lock().expect("lock files");
                    let entry = files.entry(path).or_default();
                    let end = offset as usize + data.len();
                    if entry.len() < end {
                        entry.resize(end, 0);
                    }
                    entry[offset as usize..end].copy_from_slice(&data);
                    Ok(Status {
                        id,
                        status_code: StatusCode::Ok,
                        error_message: String::new(),
                        language_tag: String::new(),
                    })
                }

                async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
                    self.handles.lock().expect("lock handles").remove(&handle);
                    Ok(Status {
                        id,
                        status_code: StatusCode::Ok,
                        error_message: String::new(),
                        language_tag: String::new(),
                    })
                }

                async fn remove(
                    &mut self,
                    id: u32,
                    filename: String,
                ) -> Result<Status, Self::Error> {
                    if filename == self.deny_remove_path {
                        return Err(MockErr::PermissionDenied);
                    }
                    let removed = self
                        .files
                        .lock()
                        .expect("lock files")
                        .remove(&filename)
                        .is_some();
                    if !removed {
                        return Err(MockErr::NoSuchFile);
                    }
                    self.removed_paths
                        .lock()
                        .expect("lock removed")
                        .insert(filename);
                    Ok(Status {
                        id,
                        status_code: StatusCode::Ok,
                        error_message: String::new(),
                        language_tag: String::new(),
                    })
                }

                async fn setstat(
                    &mut self,
                    id: u32,
                    path: String,
                    attrs: FileAttributes,
                ) -> Result<Status, Self::Error> {
                    if let Some(size) = attrs.size {
                        self.size_setstat_calls
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if self.deny_setstat {
                            return Err(MockErr::PermissionDenied);
                        }
                        let mut files = self.files.lock().expect("lock files");
                        let data = files.get_mut(&path).ok_or(MockErr::NoSuchFile)?;
                        data.resize(size as usize, 0);
                    }
                    Ok(Status {
                        id,
                        status_code: StatusCode::Ok,
                        error_message: String::new(),
                        language_tag: String::new(),
                    })
                }

                async fn rename(
                    &mut self,
                    id: u32,
                    oldpath: String,
                    newpath: String,
                ) -> Result<Status, Self::Error> {
                    let mut files = self.files.lock().expect("lock files");
                    let data = files.remove(&oldpath).ok_or(MockErr::NoSuchFile)?;
                    files.insert(newpath, data);
                    Ok(Status {
                        id,
                        status_code: StatusCode::Ok,
                        error_message: String::new(),
                        language_tag: String::new(),
                    })
                }

                async fn extended(
                    &mut self,
                    _id: u32,
                    _request: String,
                    _data: Vec<u8>,
                ) -> Result<russh_sftp::protocol::Packet, Self::Error> {
                    Err(MockErr::OpUnsupported)
                }
            }

            let unique = std::env::temp_dir().join(format!(
                "macsftp-m1-overwrite-cleanup-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir_all(&unique).expect("create temp dir");
            let local_src = unique.join("payload.bin");
            std::fs::write(&local_src, b"hello overwrite cleanup").expect("write source");

            let dest_path = "/remote/target.bin";

            // 1. Standard SFTP upload_transfer
            {
                let state = MockOverwriteState {
                    deny_remove_path: dest_path.to_string(),
                    ..Default::default()
                };
                state
                    .files
                    .lock()
                    .expect("lock files")
                    .insert(dest_path.to_string(), b"existing".to_vec());
                let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                let server_state = state.clone();
                tokio::spawn(async move {
                    server::run(server_io, server_state).await;
                });
                let sftp = russh_sftp::client::SftpSession::new(client_io)
                    .await
                    .expect("init standard sftp");
                let slot = crate::transfer_job::TransferSessionSlot::new(
                    crate::transfer_job::TransferSession::Standard(sftp),
                );
                let (event_tx, _event_rx) = flume::bounded(32);
                let job = TransferJob {
                    id: TransferId(901),
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new(
                        local_src.display().to_string(),
                    )),
                    destination: TransferEndpoint::Remote(RemotePath::new(dest_path)),
                    state: TransferState::Queued,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::OverwriteAll,
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(1),
                };
                let crate::transfer_job::TransferSession::Standard(sftp_ref) = slot.session()
                else {
                    panic!("expected standard session");
                };
                let result = crate::transfer_job::upload_transfer(
                    &slot,
                    sftp_ref,
                    &job,
                    &event_tx,
                    &CancellationToken::new(),
                    "test:22",
                )
                .await;
                let err = result.expect_err("remove failure should fail upload_transfer");
                assert_eq!(err.title, "Server File Replacement Failed");
                let temp_path =
                    crate::transfer_job::remote_temporary_path(&RemotePath::new(dest_path), job.id);
                assert!(
                    !state
                        .files
                        .lock()
                        .expect("lock files")
                        .contains_key(temp_path.as_str()),
                    "upload_transfer must clean up remote temp file when remove_remote_destination fails"
                );
            }

            // 2. Raw SFTP upload_single_file_pipelined
            {
                let state = MockOverwriteState {
                    deny_remove_path: dest_path.to_string(),
                    ..Default::default()
                };
                state
                    .files
                    .lock()
                    .expect("lock files")
                    .insert(dest_path.to_string(), b"existing".to_vec());
                let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                let server_state = state.clone();
                tokio::spawn(async move {
                    server::run(server_io, server_state).await;
                });
                let raw = russh_sftp::client::RawSftpSession::new(client_io);
                raw.init().await.expect("init raw sftp");
                let raw = Arc::new(raw);
                let slot = crate::transfer_job::TransferSessionSlot::new(
                    crate::transfer_job::TransferSession::Raw {
                        session: raw.clone(),
                        chunk_size: 16384,
                        direction: TransferDirection::Upload,
                    },
                );
                let (event_tx, _event_rx) = flume::bounded(32);
                let job = TransferJob {
                    id: TransferId(902),
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new(
                        local_src.display().to_string(),
                    )),
                    destination: TransferEndpoint::Remote(RemotePath::new(dest_path)),
                    state: TransferState::Queued,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::OverwriteAll,
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(1),
                };
                let stop_reason =
                    std::sync::atomic::AtomicU8::new(crate::transfer_job::STOP_REASON_NONE);
                let bandwidth = Arc::new(crate::bandwidth::BandwidthLimiter::unlimited());
                let mut pause_snapshot = crate::transfer_job::PauseSnapshot::default();
                let result = crate::transfer_job::upload_single_file_pipelined(
                    &slot,
                    &raw,
                    16384,
                    &job,
                    &event_tx,
                    &CancellationToken::new(),
                    &stop_reason,
                    None,
                    &bandwidth,
                    &mut pause_snapshot,
                    "test:22",
                )
                .await;
                let err =
                    result.expect_err("remove failure should fail upload_single_file_pipelined");
                assert_eq!(err.title, "Server File Replacement Failed");
                let temp_path =
                    crate::transfer_job::remote_temporary_path(&RemotePath::new(dest_path), job.id);
                assert!(
                    !state
                        .files
                        .lock()
                        .expect("lock files")
                        .contains_key(temp_path.as_str()),
                    "upload_single_file_pipelined must clean up remote temp file when remove_remote_destination_raw fails"
                );
            }

            // 3. Raw SFTP remote_relay_transfer
            {
                let src_state = MockOverwriteState::default();
                src_state
                    .files
                    .lock()
                    .expect("lock files")
                    .insert("/src/file.bin".to_string(), b"relay payload".to_vec());
                let (src_client, src_server) = tokio::io::duplex(64 * 1024);
                let src_server_state = src_state.clone();
                tokio::spawn(async move {
                    server::run(src_server, src_server_state).await;
                });
                let src_raw = russh_sftp::client::RawSftpSession::new(src_client);
                src_raw.init().await.expect("init src raw");
                let src_slot = crate::transfer_job::TransferSessionSlot::new(
                    crate::transfer_job::TransferSession::Raw {
                        session: Arc::new(src_raw),
                        chunk_size: 16384,
                        direction: TransferDirection::Download,
                    },
                );

                let dst_state = MockOverwriteState {
                    deny_remove_path: dest_path.to_string(),
                    ..Default::default()
                };
                dst_state
                    .files
                    .lock()
                    .expect("lock files")
                    .insert(dest_path.to_string(), b"existing".to_vec());
                let (dst_client, dst_server) = tokio::io::duplex(64 * 1024);
                let dst_server_state = dst_state.clone();
                tokio::spawn(async move {
                    server::run(dst_server, dst_server_state).await;
                });
                let dst_raw = russh_sftp::client::RawSftpSession::new(dst_client);
                dst_raw.init().await.expect("init dst raw");
                let dst_slot = crate::transfer_job::TransferSessionSlot::new(
                    crate::transfer_job::TransferSession::Raw {
                        session: Arc::new(dst_raw),
                        chunk_size: 16384,
                        direction: TransferDirection::Upload,
                    },
                );

                let (event_tx, _event_rx) = flume::bounded(32);
                let job = TransferJob {
                    id: TransferId(903),
                    direction: TransferDirection::RemoteTransfer,
                    source: TransferEndpoint::Remote(RemotePath::new("/src/file.bin")),
                    destination: TransferEndpoint::Remote(RemotePath::new(dest_path)),
                    state: TransferState::Queued,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::OverwriteAll,
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(1),
                };
                let bandwidth = Arc::new(crate::bandwidth::BandwidthLimiter::unlimited());
                let result = crate::transfer_job::remote_relay_transfer(
                    &src_slot,
                    &dst_slot,
                    &job,
                    &event_tx,
                    &CancellationToken::new(),
                    &bandwidth,
                    "dest:22",
                    false,
                    None,
                    &crate::transfer_job::AtomicU8::new(0),
                    &mut crate::transfer_job::PauseSnapshot::default(),
                )
                .await;
                let err = result.expect_err("remove failure should fail remote_relay_transfer");
                assert_eq!(err.title, "Server File Replacement Failed");
                let temp_path =
                    crate::transfer_job::remote_temporary_path(&RemotePath::new(dest_path), job.id);
                assert!(
                    !dst_state
                        .files
                        .lock()
                        .expect("lock files")
                        .contains_key(temp_path.as_str()),
                    "remote_relay_transfer must clean up remote temp file when remove_remote_destination_raw fails"
                );
            }

            // 4. Upload resume must verify truncation and restart cleanly on failure.
            let upload_data: Vec<u8> = (0..60_000usize).map(|index| (index % 239) as u8).collect();
            let upload_source = unique.join("resume-source.bin");
            std::fs::write(&upload_source, &upload_data).expect("write resume upload source");
            let source_mtime = std::fs::metadata(&upload_source)
                .expect("resume source metadata")
                .modified()
                .ok()
                .map(|modified| Timestamp::from_system_time(modified).truncated_to_secs());
            for (case_index, deny_setstat) in [false, true].into_iter().enumerate() {
                let destination = format!("/remote/resume-{case_index}.bin");
                let state = MockOverwriteState {
                    deny_setstat,
                    ..Default::default()
                };
                let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                let server_state = state.clone();
                tokio::spawn(async move {
                    server::run(server_io, server_state).await;
                });
                let raw = russh_sftp::client::RawSftpSession::new(client_io);
                raw.init().await.expect("init resume raw sftp");
                let raw = Arc::new(raw);
                let slot = crate::transfer_job::TransferSessionSlot::new(
                    crate::transfer_job::TransferSession::Raw {
                        session: raw.clone(),
                        chunk_size: 16384,
                        direction: TransferDirection::Upload,
                    },
                );
                let transfer_id = TransferId(903 + case_index as u64);
                let job = TransferJob {
                    id: transfer_id,
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new(
                        upload_source.display().to_string(),
                    )),
                    destination: TransferEndpoint::Remote(RemotePath::new(&destination)),
                    state: TransferState::Queued,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::OverwriteAll,
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(1),
                };
                let temp_path = crate::transfer_job::remote_temporary_path(
                    &RemotePath::new(&destination),
                    transfer_id,
                );
                let committed_offset = 23_456u64;
                let mut partial = upload_data[..committed_offset as usize].to_vec();
                partial.extend_from_slice(&[0xAB; 2048]);
                state
                    .files
                    .lock()
                    .expect("lock resume files")
                    .insert(temp_path.as_str().to_string(), partial);
                let checkpoint = crate::transfer_job::ResumeCheckpoint {
                    part_path: temp_path.as_str().to_string(),
                    committed_offset,
                    source_size: upload_data.len() as u64,
                    source_mtime,
                };
                let (event_tx, _event_rx) = flume::bounded(128);
                crate::transfer_job::upload_single_file_pipelined(
                    &slot,
                    &raw,
                    16384,
                    &job,
                    &event_tx,
                    &CancellationToken::new(),
                    &std::sync::atomic::AtomicU8::new(crate::transfer_job::STOP_REASON_NONE),
                    Some(&checkpoint),
                    &Arc::new(crate::bandwidth::BandwidthLimiter::unlimited()),
                    &mut crate::transfer_job::PauseSnapshot::default(),
                    "test:22",
                )
                .await
                .expect("upload resume should complete");
                assert_eq!(
                    state
                        .files
                        .lock()
                        .expect("lock resumed destination")
                        .get(&destination),
                    Some(&upload_data),
                    "deny_setstat={deny_setstat} must never leave stale tail bytes"
                );
                assert!(
                    !state
                        .files
                        .lock()
                        .expect("lock cleaned part")
                        .contains_key(temp_path.as_str())
                );
                assert_eq!(
                    state
                        .size_setstat_calls
                        .load(std::sync::atomic::Ordering::Relaxed),
                    1
                );
            }

            // 5. Remote relay resume must truncate stale tail and restart from 0 on setstat failure.
            let relay_data: Vec<u8> = (0..60_000usize).map(|index| (index % 251) as u8).collect();
            for (case_index, deny_setstat) in [false, true].into_iter().enumerate() {
                let src_state = MockOverwriteState::default();
                src_state
                    .files
                    .lock()
                    .expect("lock relay src files")
                    .insert("/src/relay-resume.bin".to_string(), relay_data.clone());
                let (src_io, src_server_io) = tokio::io::duplex(64 * 1024);
                let src_server_state = src_state.clone();
                tokio::spawn(async move {
                    server::run(src_server_io, src_server_state).await;
                });
                let src_raw = russh_sftp::client::RawSftpSession::new(src_io);
                src_raw.init().await.expect("init relay src raw");
                let src_slot = crate::transfer_job::TransferSessionSlot::new(
                    crate::transfer_job::TransferSession::Raw {
                        session: Arc::new(src_raw),
                        chunk_size: 16384,
                        direction: TransferDirection::Download,
                    },
                );

                let dst_state = MockOverwriteState {
                    deny_setstat,
                    ..Default::default()
                };
                let destination = format!("/remote/relay-resume-{case_index}.bin");
                let transfer_id = TransferId(950 + case_index as u64);
                let temp_path = crate::transfer_job::remote_temporary_path(
                    &RemotePath::new(&destination),
                    transfer_id,
                );
                let committed_offset = 23_456u64;
                let mut partial = relay_data[..committed_offset as usize].to_vec();
                partial.extend_from_slice(&[0xCD; 2048]);
                dst_state
                    .files
                    .lock()
                    .expect("lock relay dst files")
                    .insert(temp_path.as_str().to_string(), partial);
                let (dst_io, dst_server_io) = tokio::io::duplex(64 * 1024);
                let dst_server_state = dst_state.clone();
                tokio::spawn(async move {
                    server::run(dst_server_io, dst_server_state).await;
                });
                let dst_raw = russh_sftp::client::RawSftpSession::new(dst_io);
                dst_raw.init().await.expect("init relay dst raw");
                let dst_slot = crate::transfer_job::TransferSessionSlot::new(
                    crate::transfer_job::TransferSession::Raw {
                        session: Arc::new(dst_raw),
                        chunk_size: 16384,
                        direction: TransferDirection::Upload,
                    },
                );

                let job = TransferJob {
                    id: transfer_id,
                    direction: TransferDirection::RemoteTransfer,
                    source: TransferEndpoint::Remote(RemotePath::new("/src/relay-resume.bin")),
                    destination: TransferEndpoint::Remote(RemotePath::new(&destination)),
                    state: TransferState::Queued,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::OverwriteAll,
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(1),
                };
                let checkpoint = crate::transfer_job::ResumeCheckpoint {
                    part_path: temp_path.as_str().to_string(),
                    committed_offset,
                    source_size: relay_data.len() as u64,
                    source_mtime: None,
                };
                let (event_tx, _event_rx) = flume::bounded(256);
                crate::transfer_job::remote_relay_transfer(
                    &src_slot,
                    &dst_slot,
                    &job,
                    &event_tx,
                    &CancellationToken::new(),
                    &Arc::new(crate::bandwidth::BandwidthLimiter::unlimited()),
                    "dest:22",
                    false,
                    Some(&checkpoint),
                    &crate::transfer_job::AtomicU8::new(crate::transfer_job::STOP_REASON_NONE),
                    &mut crate::transfer_job::PauseSnapshot::default(),
                )
                .await
                .expect("relay resume should complete");
                assert_eq!(
                    dst_state
                        .files
                        .lock()
                        .expect("lock relay result")
                        .get(&destination),
                    Some(&relay_data),
                    "relay deny_setstat={deny_setstat} must produce exact source bytes"
                );
                assert!(
                    !dst_state
                        .files
                        .lock()
                        .expect("lock relay part cleanup")
                        .contains_key(temp_path.as_str())
                );
                assert_eq!(
                    dst_state
                        .size_setstat_calls
                        .load(std::sync::atomic::Ordering::Relaxed),
                    1
                );
            }

            let _ = std::fs::remove_dir_all(&unique);
        }

        #[tokio::test]
        async fn destination_exists_detects_broken_remote_symlink_via_lstat() {
            use russh_sftp::protocol::{Attrs, FileAttributes, StatusCode, Version};
            use russh_sftp::server::{self, Handler, StatusReply};
            use std::collections::HashMap;
            use std::sync::Arc;

            struct BrokenSymlinkHandler;

            #[derive(Debug)]
            enum MockErr {
                NoSuchFile,
                Unsupported,
            }

            impl From<MockErr> for StatusReply {
                fn from(err: MockErr) -> Self {
                    match err {
                        MockErr::NoSuchFile => StatusReply::new(StatusCode::NoSuchFile),
                        MockErr::Unsupported => StatusReply::new(StatusCode::OpUnsupported),
                    }
                }
            }

            impl Handler for BrokenSymlinkHandler {
                type Error = MockErr;

                fn unimplemented(&self) -> Self::Error {
                    MockErr::Unsupported
                }

                async fn init(
                    &mut self,
                    _version: u32,
                    _extensions: HashMap<String, String>,
                ) -> Result<Version, Self::Error> {
                    Ok(Version::new())
                }

                async fn stat(&mut self, _id: u32, _path: String) -> Result<Attrs, Self::Error> {
                    // STAT follows symlinks and returns NoSuchFile for a dangling symlink.
                    Err(MockErr::NoSuchFile)
                }

                async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
                    if path == "/remote/broken-link" {
                        let mut attrs = FileAttributes::empty();
                        attrs.permissions = Some(0o120777);
                        Ok(Attrs { id, attrs })
                    } else {
                        Err(MockErr::NoSuchFile)
                    }
                }
            }

            let job = TransferJob {
                id: TransferId(910),
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new("/tmp/src.txt")),
                destination: TransferEndpoint::Remote(RemotePath::new("/remote/broken-link")),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::Ask,
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            };

            // Standard SFTP session
            let (client_io, server_io) = tokio::io::duplex(16 * 1024);
            tokio::spawn(async move {
                server::run(server_io, BrokenSymlinkHandler).await;
            });
            let sftp = russh_sftp::client::SftpSession::new(client_io)
                .await
                .expect("init standard sftp");
            let standard_session = crate::transfer_job::TransferSession::Standard(sftp);
            assert!(
                crate::transfer_job::destination_exists(Some(&standard_session), &job)
                    .await
                    .expect("destination_exists standard should succeed"),
                "destination_exists must detect broken remote symlink via LSTAT (Standard)"
            );

            // Raw SFTP session
            let (client_io, server_io) = tokio::io::duplex(16 * 1024);
            tokio::spawn(async move {
                server::run(server_io, BrokenSymlinkHandler).await;
            });
            let raw = russh_sftp::client::RawSftpSession::new(client_io);
            raw.init().await.expect("init raw sftp");
            let raw_session = crate::transfer_job::TransferSession::Raw {
                session: Arc::new(raw),
                chunk_size: 16384,
                direction: TransferDirection::Upload,
            };
            assert!(
                crate::transfer_job::destination_exists(Some(&raw_session), &job)
                    .await
                    .expect("destination_exists raw should succeed"),
                "destination_exists must detect broken remote symlink via LSTAT (Raw)"
            );
        }
    }
}
