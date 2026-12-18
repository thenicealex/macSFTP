use std::collections::HashSet;
use std::path::PathBuf;

use gpui_kit::Context;
use macsftp_core::{
    AppCommand, EntryPath, FileKind, FsSide, LocalPath, PaneSlot, PaneTarget, RemotePath, TabId,
    TransferEndpoint, is_bidi_or_control,
};
use tracing::warn;

use crate::resources::{ActiveResources, ActiveTransfers};
use crate::workspace::WorkspaceSurface;
use crate::workspace::helpers::*;

fn sanitize_external_drop_paths(paths: &[PathBuf]) -> Vec<LocalPath> {
    let mut seen = HashSet::new();
    let mut sanitized = Vec::with_capacity(paths.len());
    for path in paths {
        let Some(path_str) = path.to_str() else {
            continue;
        };
        if path_str.is_empty() || path_str.chars().any(is_bidi_or_control) {
            continue;
        }
        if seen.insert(path_str) {
            sanitized.push(LocalPath::new(path_str));
        }
    }
    sanitized
}

impl crate::workspace::Workspace {
    /// Whether the two active panes currently form a transferable pair
    /// (connected `Local ↔ Remote`, `Local ↔ Local`, or connected `Remote ↔ Remote`).
    pub(crate) fn can_transfer_between_active_panes(&self) -> bool {
        self.active_connected_local_remote_pair().is_some()
            || self.active_local_pair().is_some()
            || self.active_connected_remote_pair().is_some()
    }

    /// Resolve `(left_id, right_id)` when both active panes show local folders.
    pub(crate) fn active_local_pair(&self) -> Option<(TabId, TabId)> {
        let left = self.left_tab()?;
        let right = self.right_tab()?;
        match (left.fs_side(), right.fs_side()) {
            (Some(FsSide::Local), Some(FsSide::Local)) => Some((left.id, right.id)),
            _ => None,
        }
    }

    /// Resolve `(left_id, right_id)` when both active panes are connected remote tabs.
    pub(crate) fn active_connected_remote_pair(&self) -> Option<(TabId, TabId)> {
        let left = self.left_tab()?;
        let right = self.right_tab()?;
        if left.fs_side() != Some(FsSide::Remote) || right.fs_side() != Some(FsSide::Remote) {
            return None;
        }
        connected_transfer_session(left)?;
        connected_transfer_session(right)?;
        Some((left.id, right.id))
    }

    /// Resolve `(local_tab_id, remote_tab_id)` when the left and right active
    /// tabs form a `Local ↔ Remote` pair in either orientation.
    pub(crate) fn active_local_remote_pair(&self) -> Option<(TabId, TabId)> {
        let left = self.left_tab()?;
        let right = self.right_tab()?;
        match (left.fs_side(), right.fs_side()) {
            (Some(FsSide::Local), Some(FsSide::Remote)) => Some((left.id, right.id)),
            (Some(FsSide::Remote), Some(FsSide::Local)) => Some((right.id, left.id)),
            _ => None,
        }
    }

    /// Same as [`Self::active_local_remote_pair`], additionally requiring the
    /// remote tab to be connected.
    pub(crate) fn active_connected_local_remote_pair(&self) -> Option<(TabId, TabId)> {
        let (local_id, remote_id) = self.active_local_remote_pair()?;
        let remote_tab = self.state.find_tab(remote_id)?;
        connected_transfer_session(remote_tab)?;
        Some((local_id, remote_id))
    }

    /// Unified source-pane → opposite-pane transfer entry point.
    pub(crate) fn transfer_selection_to_opposite_pane(
        &mut self,
        source_slot: PaneSlot,
        cx: &mut Context<Self>,
    ) {
        let Some(source_tab) = self.active_tab(source_slot) else {
            return;
        };
        let Some(target_tab) = self.active_tab(source_slot.opposite()) else {
            return;
        };
        let source_id = source_tab.id;
        let target_id = target_tab.id;
        match (source_tab.fs_side(), target_tab.fs_side()) {
            (Some(FsSide::Local), Some(FsSide::Remote)) => {
                let sources = source_tab
                    .selection
                    .selected_paths
                    .iter()
                    .filter_map(|path| match path {
                        EntryPath::Local(path) => Some(path.clone()),
                        EntryPath::Remote(_) => None,
                    })
                    .collect();
                self.begin_upload_between(source_id, target_id, sources, cx);
            }
            (Some(FsSide::Remote), Some(FsSide::Local)) => {
                let sources = source_tab
                    .selection
                    .selected_paths
                    .iter()
                    .filter_map(|path| match path {
                        EntryPath::Remote(path) => Some(path.clone()),
                        EntryPath::Local(_) => None,
                    })
                    .collect();
                self.begin_download_between(source_id, target_id, sources, cx);
            }
            (Some(FsSide::Local), Some(FsSide::Local)) => {
                let sources = source_tab
                    .selection
                    .selected_paths
                    .iter()
                    .filter_map(|path| match path {
                        EntryPath::Local(path) => Some(path.clone()),
                        EntryPath::Remote(_) => None,
                    })
                    .collect();
                self.begin_local_copy_between(source_id, target_id, sources, cx);
            }
            (Some(FsSide::Remote), Some(FsSide::Remote)) => {
                let sources = source_tab
                    .selection
                    .selected_paths
                    .iter()
                    .filter_map(|path| match path {
                        EntryPath::Remote(path) => Some(path.clone()),
                        EntryPath::Local(_) => None,
                    })
                    .collect();
                self.begin_remote_transfer_between(source_id, target_id, sources, cx);
            }
            _ => {
                self.show_status(
                    "Open local folders or a server connection in the two panes to transfer files."
                        .into(),
                    cx,
                );
            }
        }
    }

    /// Whether dropping external macOS files onto `slot` can start a transfer.
    pub(crate) fn pane_accepts_external_drop(&self, slot: PaneSlot, cx: &gpui_kit::App) -> bool {
        if self.surface != WorkspaceSurface::Files || self.top_overlay(cx).is_some() {
            return false;
        }
        let Some(tab) = self.active_tab(slot) else {
            return false;
        };
        match &tab.target {
            PaneTarget::Local(local) => local.path.is_some(),
            PaneTarget::Remote(remote) => {
                connected_transfer_session(tab).is_some() && remote.pane.path.is_some()
            }
            PaneTarget::Empty => false,
        }
    }

    /// Handle files or folders dragged from Finder or another macOS app onto `slot`.
    pub(crate) fn begin_external_drop(
        &mut self,
        slot: PaneSlot,
        paths: &[PathBuf],
        cx: &mut Context<Self>,
    ) {
        if self.surface != WorkspaceSurface::Files || self.top_overlay(cx).is_some() {
            return;
        }
        if paths.is_empty() {
            return;
        }
        let Some(target_tab) = self.active_tab(slot) else {
            return;
        };
        let target_tab_id = target_tab.id;
        let target_side = target_tab.fs_side();
        let sources = sanitize_external_drop_paths(paths);
        if sources.is_empty() {
            self.show_status("Dropped items have no usable paths.".into(), cx);
            cx.notify();
            return;
        }
        match target_side {
            Some(FsSide::Remote) => {
                self.begin_upload_to_tab(target_tab_id, None, sources, cx);
            }
            Some(FsSide::Local) => {
                self.begin_local_copy_to_tab(target_tab_id, None, sources, cx);
            }
            None => {
                self.show_status(
                    "Open a local folder or connect to a server before dropping files here.".into(),
                    cx,
                );
                cx.notify();
            }
        }
    }

    pub(crate) fn begin_local_copy_between(
        &mut self,
        source_tab_id: TabId,
        target_tab_id: TabId,
        sources: Vec<LocalPath>,
        cx: &mut Context<Self>,
    ) {
        self.begin_local_copy_to_tab(target_tab_id, Some(source_tab_id), sources, cx);
    }

    fn begin_local_copy_to_tab(
        &mut self,
        target_tab_id: TabId,
        source_tab_id: Option<TabId>,
        sources: Vec<LocalPath>,
        cx: &mut Context<Self>,
    ) {
        let source_tab = match source_tab_id {
            Some(tab_id) => {
                let Some(tab) = self.state.find_tab(tab_id) else {
                    return;
                };
                Some(tab)
            }
            None => None,
        };
        let Some(target_tab) = self.state.find_tab(target_tab_id) else {
            return;
        };
        let Some(target_directory) = target_tab.local().and_then(|local| local.path.clone()) else {
            self.show_status("Choose a destination folder on your Mac.".into(), cx);
            cx.notify();
            return;
        };
        if sources.is_empty() {
            self.show_status("Select files or folders on your Mac to copy.".into(), cx);
            cx.notify();
            return;
        }

        let source_is_dir = sources.len() == 1
            && (source_tab.and_then(|tab| tab.local()).is_some_and(|local| {
                local
                    .entries
                    .iter()
                    .any(|entry| entry.path == sources[0] && entry.kind == FileKind::Directory)
            }) || std::fs::symlink_metadata(sources[0].as_str())
                .is_ok_and(|metadata| metadata.file_type().is_dir()));
        let destination = if sources.len() == 1 && !source_is_dir {
            match append_local_copy_name(&target_directory, &sources[0]) {
                Ok(path) => path,
                Err(message) => {
                    self.show_status(message.into(), cx);
                    cx.notify();
                    return;
                }
            }
        } else {
            target_directory
        };
        let metadata_policy = cx.resources().config.config().metadata_policy.clone();
        let exclude_patterns = cx
            .resources()
            .config
            .config()
            .transfer_exclude_patterns
            .clone();
        let command = AppCommand::StartTransfer(macsftp_core::StartTransferCommand {
            tab_id: source_tab_id.unwrap_or(target_tab_id),
            session_epoch: 0,
            profile_id: macsftp_core::ProfileId::default(),
            remote_connection_key: None,
            destination_remote: None,
            direction: macsftp_core::TransferDirection::LocalCopy,
            sources: sources.into_iter().map(TransferEndpoint::Local).collect(),
            destination: TransferEndpoint::Local(destination),
            metadata_policy,
            conflict_policy: Default::default(),
            exclude_patterns,
        });
        if self.send_command(command, cx) {
            self.transfer_drawer.open = true;
            self.show_status("Preparing copy…".into(), cx);
            cx.notify();
        }
    }

    pub(crate) fn begin_upload_between(
        &mut self,
        local_tab_id: TabId,
        remote_tab_id: TabId,
        sources: Vec<LocalPath>,
        cx: &mut Context<Self>,
    ) {
        self.begin_upload_to_tab(remote_tab_id, Some(local_tab_id), sources, cx);
    }

    fn begin_upload_to_tab(
        &mut self,
        remote_tab_id: TabId,
        local_tab_id: Option<TabId>,
        sources: Vec<LocalPath>,
        cx: &mut Context<Self>,
    ) {
        let local_tab = match local_tab_id {
            Some(tab_id) => {
                let Some(tab) = self.state.find_tab(tab_id) else {
                    return;
                };
                Some(tab)
            }
            None => None,
        };
        let Some(remote_tab) = self.state.find_tab(remote_tab_id) else {
            return;
        };
        let Some((session_epoch, profile_id)) = connected_transfer_session(remote_tab) else {
            self.show_status("Connect to the server before uploading.".into(), cx);
            cx.notify();
            return;
        };
        let Some(remote_state) = remote_tab.remote() else {
            self.show_status("Connect to the server before uploading.".into(), cx);
            cx.notify();
            return;
        };
        let Some(remote_directory) = remote_state.pane.path.clone() else {
            self.show_status("Choose a destination folder on the server.".into(), cx);
            cx.notify();
            return;
        };
        if sources.is_empty() {
            self.show_status("Select files or folders on your Mac to upload.".into(), cx);
            cx.notify();
            return;
        }

        let source_is_dir = sources.len() == 1
            && local_tab
                .and_then(|tab| tab.local())
                .and_then(|local| local.entries.iter().find(|entry| entry.path == sources[0]))
                .map(|entry| entry.kind == FileKind::Directory)
                .or_else(|| {
                    std::fs::symlink_metadata(sources[0].as_str())
                        .ok()
                        .map(|metadata| metadata.file_type().is_dir())
                })
                .unwrap_or(false);
        let destination = if sources.len() == 1 && !source_is_dir {
            match append_remote_name(&remote_directory, &sources[0]) {
                Some(path) => path,
                None => {
                    self.show_status("The selected upload item has no usable name.".into(), cx);
                    cx.notify();
                    return;
                }
            }
        } else {
            remote_directory
        };
        let remote_connection_key = remote_state.connection_key.as_deref().cloned();
        let metadata_policy = cx.resources().config.config().metadata_policy.clone();
        let exclude_patterns = cx
            .resources()
            .config
            .config()
            .transfer_exclude_patterns
            .clone();
        let command = AppCommand::StartTransfer(macsftp_core::StartTransferCommand {
            tab_id: remote_tab_id,
            session_epoch,
            profile_id,
            remote_connection_key,
            destination_remote: None,
            direction: macsftp_core::TransferDirection::Upload,
            sources: sources.into_iter().map(TransferEndpoint::Local).collect(),
            destination: TransferEndpoint::Remote(destination),
            metadata_policy,
            conflict_policy: Default::default(),
            exclude_patterns,
        });
        if self.send_command(command, cx) {
            self.transfer_drawer.open = true;
            self.show_status("Preparing upload…".into(), cx);
            cx.notify();
        }
    }

    pub(crate) fn begin_download_between(
        &mut self,
        remote_tab_id: TabId,
        local_tab_id: TabId,
        sources: Vec<RemotePath>,
        cx: &mut Context<Self>,
    ) {
        let Some(remote_tab) = self.state.find_tab(remote_tab_id) else {
            return;
        };
        let Some(local_tab) = self.state.find_tab(local_tab_id) else {
            return;
        };
        let Some((session_epoch, profile_id)) = connected_transfer_session(remote_tab) else {
            self.show_status("Connect to the server before downloading.".into(), cx);
            cx.notify();
            return;
        };
        let Some(local_directory) = local_tab.local().and_then(|local| local.path.clone()) else {
            self.show_status("Choose a destination folder on your Mac.".into(), cx);
            cx.notify();
            return;
        };
        if sources.is_empty() {
            self.show_status(
                "Select files or folders on the server to download.".into(),
                cx,
            );
            cx.notify();
            return;
        }

        let destination_for = |source: &RemotePath| -> Result<LocalPath, &'static str> {
            append_local_name(&local_directory, source)
        };
        let remote_connection_key = remote_tab
            .remote()
            .and_then(|remote| remote.connection_key.as_deref().cloned());
        let metadata_policy = cx.resources().config.config().metadata_policy.clone();
        let exclude_patterns = cx
            .resources()
            .config
            .config()
            .transfer_exclude_patterns
            .clone();

        let total = sources.len();
        let mut queued = 0;
        let mut skipped = 0;
        for (index, source) in sources.into_iter().enumerate() {
            let destination = match destination_for(&source) {
                Ok(destination) => destination,
                Err(message) => {
                    skipped += 1;
                    self.show_status(message.into(), cx);
                    continue;
                }
            };
            let command = AppCommand::StartTransfer(macsftp_core::StartTransferCommand {
                tab_id: remote_tab_id,
                session_epoch,
                profile_id,
                remote_connection_key: remote_connection_key.clone(),
                destination_remote: None,
                direction: macsftp_core::TransferDirection::Download,
                sources: vec![TransferEndpoint::Remote(source)],
                destination: TransferEndpoint::Local(destination),
                metadata_policy: metadata_policy.clone(),
                conflict_policy: Default::default(),
                exclude_patterns: exclude_patterns.clone(),
            });
            if !self.send_command(command, cx) {
                skipped += total - index;
                break;
            }
            queued += 1;
        }
        if queued > 0 {
            self.transfer_drawer.open = true;
        }
        let message = match (queued, skipped) {
            (0, _) => "Could not start the download. Try again.".to_string(),
            (1, 0) => "Preparing download…".to_string(),
            (queued, 0) => format!("Preparing {queued} downloads…"),
            (queued, skipped) => {
                format!("Preparing {queued} downloads… {skipped} could not be started.")
            }
        };
        self.show_status(message.into(), cx);
        cx.notify();
    }

    pub(crate) fn begin_remote_transfer_between(
        &mut self,
        source_tab_id: TabId,
        target_tab_id: TabId,
        sources: Vec<RemotePath>,
        cx: &mut Context<Self>,
    ) {
        let Some(source_tab) = self.state.find_tab(source_tab_id) else {
            return;
        };
        let Some(target_tab) = self.state.find_tab(target_tab_id) else {
            return;
        };
        let Some((source_epoch, source_profile_id)) = connected_transfer_session(source_tab) else {
            self.show_status("Connect both servers before transferring.".into(), cx);
            cx.notify();
            return;
        };
        let Some((target_epoch, target_profile_id)) = connected_transfer_session(target_tab) else {
            self.show_status("Connect both servers before transferring.".into(), cx);
            cx.notify();
            return;
        };
        let Some(target_remote) = target_tab.remote() else {
            self.show_status("Connect both servers before transferring.".into(), cx);
            cx.notify();
            return;
        };
        let Some(target_directory) = target_remote.pane.path.clone() else {
            self.show_status(
                "Choose a destination folder on the destination server.".into(),
                cx,
            );
            cx.notify();
            return;
        };
        if sources.is_empty() {
            self.show_status(
                "Select files or folders on the server to transfer.".into(),
                cx,
            );
            cx.notify();
            return;
        }

        let target_connection_key = target_remote.connection_key.as_deref().cloned();
        let metadata_policy = cx.resources().config.config().metadata_policy.clone();
        let exclude_patterns = cx
            .resources()
            .config
            .config()
            .transfer_exclude_patterns
            .clone();

        let total = sources.len();
        let mut queued = 0;
        let mut skipped = 0;
        for (index, source) in sources.into_iter().enumerate() {
            let destination = match append_remote_name_from_remote(&target_directory, &source) {
                Ok(destination) => destination,
                Err(message) => {
                    skipped += 1;
                    self.show_status(message.into(), cx);
                    continue;
                }
            };
            let command = AppCommand::StartTransfer(macsftp_core::StartTransferCommand {
                tab_id: source_tab_id,
                session_epoch: source_epoch,
                profile_id: source_profile_id,
                remote_connection_key: target_connection_key.clone(),
                destination_remote: Some(macsftp_core::RemoteTransferTarget {
                    tab_id: target_tab_id,
                    session_epoch: target_epoch,
                    profile_id: target_profile_id,
                    connection_key: target_connection_key.clone(),
                }),
                direction: macsftp_core::TransferDirection::RemoteTransfer,
                sources: vec![TransferEndpoint::Remote(source)],
                destination: TransferEndpoint::Remote(destination),
                metadata_policy: metadata_policy.clone(),
                conflict_policy: Default::default(),
                exclude_patterns: exclude_patterns.clone(),
            });
            if !self.send_command(command, cx) {
                skipped += total - index;
                break;
            }
            queued += 1;
        }
        if queued > 0 {
            self.transfer_drawer.open = true;
        }
        let message = match (queued, skipped) {
            (0, _) => "Could not start the transfer. Try again.".to_string(),
            (1, 0) => "Preparing transfer…".to_string(),
            (queued, 0) => format!("Preparing {queued} transfers…"),
            (queued, skipped) => {
                format!("Preparing {queued} transfers… {skipped} could not be started.")
            }
        };
        self.show_status(message.into(), cx);
        cx.notify();
    }

    /// Smart-compatibility `⌘U` upload: automatically finds the active Local
    /// and Remote tabs regardless of which pane holds which.
    pub(crate) fn upload_selection(&mut self, cx: &mut Context<Self>) {
        if let Some((local_tab_id, remote_tab_id)) = self.active_local_remote_pair() {
            let sources: Vec<LocalPath> = self
                .state
                .find_tab(local_tab_id)
                .map(|tab| {
                    tab.selection
                        .selected_paths
                        .iter()
                        .filter_map(|path| match path {
                            EntryPath::Local(path) => Some(path.clone()),
                            EntryPath::Remote(_) => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            self.begin_upload_between(local_tab_id, remote_tab_id, sources, cx);
            return;
        }
        let sides = (
            self.left_tab().and_then(|tab| tab.fs_side()),
            self.right_tab().and_then(|tab| tab.fs_side()),
        );
        match sides {
            (Some(FsSide::Local), Some(FsSide::Local)) => self.show_status(
                "Use Transfer to Opposite Pane to copy between local folders. Upload requires a server connection in one pane."
                    .into(),
                cx,
            ),
            (Some(FsSide::Remote), Some(FsSide::Remote)) => self.show_status(
                "Use Transfer to Opposite Pane to transfer between servers. Upload requires a local folder in one pane."
                    .into(),
                cx,
            ),
            _ => self.show_status("Connect to the server before uploading.".into(), cx),
        }
    }

    /// Smart-compatibility `⌘D` download: automatically finds the active Remote
    /// and Local tabs regardless of which pane holds which.
    pub(crate) fn download_selection(&mut self, cx: &mut Context<Self>) {
        if let Some((local_tab_id, remote_tab_id)) = self.active_local_remote_pair() {
            let sources: Vec<RemotePath> = self
                .state
                .find_tab(remote_tab_id)
                .map(|tab| {
                    tab.selection
                        .selected_paths
                        .iter()
                        .filter_map(|path| match path {
                            EntryPath::Remote(path) => Some(path.clone()),
                            EntryPath::Local(_) => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            self.begin_download_between(remote_tab_id, local_tab_id, sources, cx);
            return;
        }
        let sides = (
            self.left_tab().and_then(|tab| tab.fs_side()),
            self.right_tab().and_then(|tab| tab.fs_side()),
        );
        match sides {
            (Some(FsSide::Local), Some(FsSide::Local)) => self.show_status(
                "Use Transfer to Opposite Pane to copy between local folders. Download requires a server connection in one pane."
                    .into(),
                cx,
            ),
            (Some(FsSide::Remote), Some(FsSide::Remote)) => self.show_status(
                "Use Transfer to Opposite Pane to transfer between servers. Download requires a local folder in one pane."
                    .into(),
                cx,
            ),
            _ => self.show_status("Connect to the server before downloading.".into(), cx),
        }
    }

    pub(crate) fn cancel_transfer(
        &mut self,
        transfer_id: macsftp_core::TransferId,
        cx: &mut Context<Self>,
    ) {
        let plan_id = cx.transfers().plan_id_for_job(transfer_id);
        if self.send_command(
            AppCommand::CancelTransfer {
                transfer_id,
                plan_id,
            },
            cx,
        ) {
            cx.mark_transfer_cancelling(transfer_id);
            cx.notify();
        }
    }

    /// Retries the job's original plan, including the metadata and conflict
    /// policies captured when it started; a Settings change applies only to
    /// new transfers.
    pub(crate) fn retry_transfer(
        &mut self,
        transfer_id: macsftp_core::TransferId,
        cx: &mut Context<Self>,
    ) {
        if self.send_command(AppCommand::RetryTransfer { transfer_id }, cx) {
            cx.mark_transfer_retrying(transfer_id);
            cx.notify();
        }
    }

    pub(crate) fn clean_remote_residual_temps(&mut self, tab_id: TabId, cx: &mut Context<Self>) {
        let connection_key = {
            let Some(remote) = self.state.find_tab(tab_id).and_then(|tab| tab.remote()) else {
                return;
            };
            let Some(profile_id) = remote.profile_id else {
                return;
            };
            let Some(profile) = cx.resources().profiles.find_profile(profile_id) else {
                return;
            };
            format!("{}:{}", profile.host, profile.port)
        };
        let pending: Vec<_> = cx
            .resources()
            .residual_temps
            .remote_records_for(&connection_key)
            .cloned()
            .collect();
        for record in pending {
            if !macsftp_core::is_valid_residual_temp_path(&record.path) {
                warn!(
                    path = %record.path,
                    "skipping remote residual temp file that does not match .macsftp-part- pattern or contains forbidden characters"
                );
                continue;
            }
            let dedup_key = (record.transfer_id, record.path.clone());
            if !cx
                .resources_mut()
                .in_flight_residual_cleanups
                .insert(dedup_key.clone())
            {
                continue;
            }
            if !self.send_command(
                AppCommand::RemoveRemoteTempFile {
                    tab_id,
                    transfer_id: record.transfer_id,
                    path: RemotePath::new(record.path.clone()),
                },
                cx,
            ) {
                cx.resources_mut()
                    .in_flight_residual_cleanups
                    .remove(&dedup_key);
            }
        }
    }

    pub(crate) fn cancel_all_transfers(&mut self, cx: &mut Context<Self>) {
        let job_ids = cx.transfers().cancellable_visible_job_ids();
        for id in job_ids {
            self.cancel_transfer(id, cx);
        }
    }

    pub(crate) fn pause_transfer_job(
        &mut self,
        transfer_id: macsftp_core::TransferId,
        cx: &mut Context<Self>,
    ) {
        let Some(plan_id) = cx.transfers().plan_id_for_job(transfer_id) else {
            return;
        };
        if self.send_command(AppCommand::PauseTransferPlan { plan_id }, cx) {
            cx.notify();
        }
    }

    pub(crate) fn resume_transfer_job(
        &mut self,
        transfer_id: macsftp_core::TransferId,
        cx: &mut Context<Self>,
    ) {
        let Some(plan_id) = cx.transfers().plan_id_for_job(transfer_id) else {
            return;
        };
        if self.send_command(AppCommand::ResumeTransferPlan { plan_id }, cx) {
            cx.notify();
        }
    }

    pub(crate) fn pause_all_transfers(&mut self, cx: &mut Context<Self>) {
        if self.send_command(AppCommand::PauseAllTransfers, cx) {
            cx.notify();
        }
    }

    pub(crate) fn resume_all_transfers(&mut self, cx: &mut Context<Self>) {
        if self.send_command(AppCommand::ResumeAllTransfers, cx) {
            cx.notify();
        }
    }

    pub(crate) fn retry_failed_transfers(&mut self, cx: &mut Context<Self>) {
        let job_ids = cx.transfers().retryable_visible_job_ids();
        for id in job_ids {
            self.retry_transfer(id, cx);
        }
    }

    pub(crate) fn clear_transfer_records(&mut self, cx: &mut Context<Self>) {
        if cx.clear_terminal_transfers() {
            self.transfer_drawer.collapse_all_sections();
            cx.notify();
        }
    }
}
