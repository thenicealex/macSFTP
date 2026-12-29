use std::collections::HashSet;

use gpui_kit::{Context, UniformListScrollHandle, Window};
use macsftp_core::{
    ConnectionKey, ConnectionState, EntryPath, ErrorCode, FileKind, ModalRequest, RemoteEntry,
    RemotePath, RemoteSnapshot, RestoredTabTarget, TabId, UserFacingError, WindowEvent,
    sort_entries,
};

use tracing::debug;

use crate::resources::ActiveResources;

impl crate::workspace::Workspace {
    pub(crate) fn handle_window_event(
        &mut self,
        event: WindowEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.should_accept_event(&event) {
            debug!("dropped stale event");
            return;
        }

        match event {
            WindowEvent::TabConnecting { .. } => {}
            WindowEvent::HostKeyUnknown(prompt) => {
                let request_id = prompt.request_id;
                if let Some(tab) = self.state.find_tab_mut(prompt.tab_id) {
                    tab.await_host_key(prompt.session_id, prompt.request_id);
                    self.state.modals.active.push(ModalRequest::HostKey(prompt));
                    if self.top_overlay(cx)
                        == Some(crate::workspace::modals::OverlayKind::HostKeyTrust)
                        && self
                            .active_host_key_prompt()
                            .is_some_and(|active| active.request_id == request_id)
                    {
                        window.focus(&self.modal_focus, cx);
                    }
                }
            }
            WindowEvent::KeyboardInteractivePrompt(prompt) => {
                self.present_keyboard_interactive(prompt, window, cx);
            }
            WindowEvent::HostKeyMismatch(mismatch) => {
                if let Some(tab) = self.state.find_tab_mut(mismatch.scope.tab_id) {
                    let mut error = UserFacingError::new(
                        ErrorCode::HostKeyMismatch,
                        "Server Identity Changed",
                        format!(
                            "The identity of {}:{} differs from the saved one. \
                             Someone may be intercepting this connection. Connection blocked.",
                            mismatch.host, mismatch.port
                        ),
                    );
                    error.detail = Some(format!(
                        "Expected {}, got {}. Stored entries: \
                         ~/Library/Application Support/macSFTP/known_hosts and \
                         ~/.ssh/known_hosts.",
                        mismatch
                            .expected_fingerprint_sha256
                            .as_deref()
                            .unwrap_or("(unknown)"),
                        mismatch.actual_fingerprint_sha256
                    ));
                    tab.fail(error);
                }
            }
            WindowEvent::TabConnected(scoped) => {
                let tab_id = scoped.scope.tab_id;
                let remote_root = scoped.payload.remote_root;
                let profile_default_path = self
                    .state
                    .find_tab(tab_id)
                    .and_then(|tab| tab.remote())
                    .and_then(|remote| remote.profile_id)
                    .and_then(|profile_id| cx.resources().profiles.find_profile(profile_id))
                    .and_then(|profile| profile.default_remote_path.clone())
                    .filter(|path| !path.as_str().trim().is_empty());
                let active_slot = self.state.slot_of_active_tab(tab_id);
                let mut navigate_to_opt = None;
                if let Some(tab) = self.state.find_tab_mut(tab_id) {
                    if let Some(remote) = tab.remote_mut() {
                        let navigate_to = remote
                            .restored_target
                            .as_ref()
                            .and_then(|target| target.remote_path.clone())
                            .or(profile_default_path)
                            .unwrap_or_else(|| remote_root.clone());
                        if let Some(target) = remote.restored_target.as_mut() {
                            target.remote_path = None;
                        }
                        remote.pane.entries.clear();
                        remote.pane.path = Some(navigate_to.clone());
                        remote.pane.is_refreshing = false;
                        remote.pane.error = None;
                        navigate_to_opt = Some(navigate_to);
                    }
                    tab.complete_connect(
                        scoped.scope.session_id,
                        macsftp_core::Timestamp(std::time::SystemTime::now()),
                    );
                    tab.selection.selected_paths.clear();
                }
                if let Some(navigate_to) = navigate_to_opt {
                    if let Some(slot) = active_slot {
                        self.pane_ui_mut(slot).scroll = UniformListScrollHandle::new();
                    }
                    self.request_remote_directory(tab_id, navigate_to, cx);
                    self.clean_remote_residual_temps(tab_id, cx);
                    self.record_recent_for_tab(tab_id, cx);
                }
            }
            WindowEvent::TabDisconnected(scoped) => {
                let tab_id = scoped.scope.tab_id;
                let disconnected_key = self
                    .state
                    .find_tab(tab_id)
                    .and_then(|tab| tab.remote())
                    .and_then(|remote| remote.connection_key.as_deref())
                    .cloned();
                cx.resources_mut().edit_sessions.update_epoch_for_tab(
                    tab_id,
                    scoped.scope.session_epoch,
                    disconnected_key.as_ref(),
                );
                if let Some(tab) = self.state.find_tab_mut(tab_id) {
                    if let Some(remote) = tab.remote_mut() {
                        if let Some(remote_path) = remote.pane.path.take() {
                            match remote.restored_target.as_mut() {
                                Some(target) => target.remote_path = Some(remote_path),
                                None => {
                                    if let Some(settings) = remote.connection_settings.as_ref() {
                                        let host = settings.host.clone();
                                        let port = settings.port;
                                        let username = settings.username.clone();
                                        let profile_id = remote.profile_id;
                                        remote.restored_target =
                                            Some(Box::new(RestoredTabTarget {
                                                host,
                                                port,
                                                username,
                                                profile_id,
                                                remote_path: Some(remote_path),
                                            }));
                                    }
                                }
                            }
                        }
                        remote.pane.entries.clear();
                        remote.pane.path = None;
                        remote.pane.is_refreshing = false;
                        remote.pane.error = None;
                    }
                    tab.disconnect(scoped.payload.reason);
                }
                if let Some(key) = disconnected_key {
                    let still_connected = self.state.all_tabs().any(|tab| {
                        tab.remote().is_some_and(|remote| {
                            matches!(remote.connection, ConnectionState::Connected { .. })
                                && remote.connection_key.as_deref() == Some(&key)
                        })
                    });
                    if !still_connected {
                        cx.resources_mut()
                            .remote_dir_cache
                            .invalidate_connection(&key);
                    }
                }
                let had_modal = self.drain_expired_modals();
                if had_modal {
                    self.restore_focus_after_modal(window, cx);
                }
            }
            WindowEvent::AuthFailed(scoped) => {
                if let Some(tab) = self.state.find_tab_mut(scoped.scope.tab_id) {
                    tab.fail(scoped.payload.reason);
                }
                let had_modal = self.drain_expired_modals();
                if had_modal {
                    self.restore_focus_after_modal(window, cx);
                }
            }
            WindowEvent::RemoteDirLoading(scoped) => {
                if let Some(remote) = self
                    .state
                    .find_tab_mut(scoped.scope.tab_id)
                    .and_then(|tab| tab.remote_mut())
                    && remote.pane.path.as_ref() == Some(&scoped.payload.path)
                {
                    remote.pane.is_refreshing = true;
                    remote.pane.error = None;
                }
            }
            WindowEvent::RemoteDirLoaded(scoped) => {
                let tab_id = scoped.scope.tab_id;
                let loaded_path = scoped.payload.path;
                let mut entries = scoped.payload.entries;
                let active_slot = self.state.slot_of_active_tab(tab_id);
                let mut applied_listing: Option<Vec<(RemotePath, RemoteSnapshot)>> = None;
                let mut fanout: Option<(ConnectionKey, Vec<RemoteEntry>)> = None;
                if let Some(tab) = self.state.find_tab_mut(tab_id)
                    && tab
                        .remote()
                        .is_some_and(|remote| remote.pane.path.as_ref() == Some(&loaded_path))
                {
                    let sort = tab.sort.clone();
                    sort_entries(&mut entries, &sort);
                    if let Some(remote) = tab.remote_mut() {
                        if let Some(key) = remote.connection_key.as_deref().cloned() {
                            fanout = Some((key, entries.clone()));
                        }
                        remote.pane.entries = entries;
                        remote.pane.is_refreshing = false;
                        remote.pane.error = None;
                        applied_listing = Some(
                            remote
                                .pane
                                .entries
                                .iter()
                                .map(|entry| {
                                    (
                                        entry.path.clone(),
                                        RemoteSnapshot {
                                            size: entry.size,
                                            modified_at: entry.modified_at,
                                        },
                                    )
                                })
                                .collect(),
                        );
                    }
                    tab.selection.selected_paths.clear();
                    if let Some(slot) = active_slot {
                        self.pane_ui_mut(slot).scroll = UniformListScrollHandle::new();
                    }
                }
                if let Some((connection_key, raw_entries)) = fanout {
                    cx.resources_mut().remote_dir_cache.insert(
                        connection_key.clone(),
                        loaded_path.clone(),
                        raw_entries.clone(),
                        std::time::Instant::now(),
                    );
                    self.fanout_remote_dir_loaded(
                        tab_id,
                        &connection_key,
                        &loaded_path,
                        &raw_entries,
                    );
                }
                if let Some(listing) = applied_listing {
                    Self::resync_edit_baselines_on_refresh(tab_id, &listing, cx);
                    self.update_recent_remote_path_for_tab(tab_id, cx);
                    self.apply_pending_reveal(tab_id, cx);
                }
            }
            WindowEvent::RemoteSearchBatch(scoped) => {
                self.handle_remote_search_batch(&scoped.scope, scoped.payload);
            }
            WindowEvent::RemoteSearchCompleted(scoped) => {
                self.handle_remote_search_completed(&scoped.scope, scoped.payload);
            }
            WindowEvent::RemoteSearchFailed(scoped) => {
                self.handle_remote_search_failed(&scoped.scope, scoped.payload);
            }
            WindowEvent::RemoteEntryResolved(scoped) => {
                let tab_id = scoped.scope.tab_id;
                let session_epoch = scoped.scope.session_epoch;
                let resolution = scoped.payload;
                let entry = EntryPath::Remote(resolution.path.clone());
                let applies = self.state.is_visible_active_tab(tab_id)
                    && self
                        .state
                        .find_tab(tab_id)
                        .and_then(|tab| tab.remote())
                        .and_then(|remote| remote.pane.path.clone())
                        == resolution.path.parent();
                self.finish_link_check(tab_id, &entry, Some(session_epoch), cx);
                if applies {
                    if let Some(error) = &resolution.error {
                        self.status_message =
                            Some(format!("{}: {}", error.title, error.message).into());
                    } else {
                        match resolution.kind {
                            FileKind::Directory => {
                                self.navigate_tab_remote(
                                    tab_id,
                                    resolution.path,
                                    macsftp_core::HistoryOp::Push,
                                    cx,
                                );
                            }
                            FileKind::File => {
                                let io_path =
                                    resolution.target.unwrap_or_else(|| resolution.path.clone());
                                self.begin_edit_resolved_for_tab(
                                    tab_id,
                                    resolution.path,
                                    io_path,
                                    resolution.size,
                                    resolution.modified_at,
                                    cx,
                                );
                            }
                            FileKind::Symlink | FileKind::Other | FileKind::Unknown => {
                                self.status_message =
                                    Some("This item cannot be opened in the editor.".into());
                            }
                        }
                    }
                }
            }
            WindowEvent::RemoteEntryResolveFailed(failure) => {
                let applies = self.state.find_tab(failure.tab_id).is_some_and(|tab| {
                    tab.remote().is_some() && tab.session_epoch == failure.session_epoch
                });
                self.finish_link_check(
                    failure.tab_id,
                    &EntryPath::Remote(failure.path.clone()),
                    Some(failure.session_epoch),
                    cx,
                );
                if applies {
                    self.status_message =
                        Some(format!("{}: {}", failure.error.title, failure.error.message).into());
                }
            }
            WindowEvent::RemoteOperationFailed(scoped) => {
                if let Some(remote) = self
                    .state
                    .find_tab_mut(scoped.scope.tab_id)
                    .and_then(|tab| tab.remote_mut())
                    && scoped
                        .payload
                        .path
                        .as_ref()
                        .is_none_or(|path| remote.pane.path.as_ref() == Some(path))
                {
                    remote.pane.is_refreshing = false;
                    remote.pane.error = Some(scoped.payload.error.clone());
                }
                self.show_status(
                    format!(
                        "{}: {}",
                        scoped.payload.error.title, scoped.payload.error.message
                    )
                    .into(),
                    cx,
                );
            }
            WindowEvent::FsOperationFailed { scope, failure } => {
                let accept = match scope {
                    macsftp_core::FsScope::Local { tab_id, read_epoch } => self
                        .state
                        .find_tab(tab_id)
                        .is_some_and(|tab| tab.accepts_local_epoch(read_epoch)),
                    macsftp_core::FsScope::Remote {
                        tab_id,
                        session_epoch,
                    } => self.state.find_tab(tab_id).is_some_and(|tab| {
                        tab.remote().is_some() && tab.session_epoch == session_epoch
                    }),
                };
                if accept {
                    self.status_message =
                        Some(format!("{}: {}", failure.title, failure.message).into());
                }
            }
        }
        cx.notify();
    }

    /// Fan out a fresh remote listing to any sibling connected tab in this
    /// window showing the same `(connection_key, path)` with zero extra SFTP
    /// round trips, preserving each sibling tab's own sort and pruning removed
    /// selection paths.
    fn fanout_remote_dir_loaded(
        &mut self,
        source_tab_id: TabId,
        connection_key: &ConnectionKey,
        loaded_path: &RemotePath,
        entries: &[RemoteEntry],
    ) {
        let valid_paths: HashSet<&RemotePath> = entries.iter().map(|entry| &entry.path).collect();
        for tab in self.state.all_tabs_mut() {
            if tab.id == source_tab_id {
                continue;
            }
            let matches = tab.remote().is_some_and(|remote| {
                matches!(remote.connection, ConnectionState::Connected { .. })
                    && remote.connection_key.as_deref() == Some(connection_key)
                    && remote.pane.path.as_ref() == Some(loaded_path)
            });
            if !matches {
                continue;
            }
            let sort = tab.sort.clone();
            let mut cloned = entries.to_vec();
            sort_entries(&mut cloned, &sort);
            if let Some(remote) = tab.remote_mut() {
                remote.pane.entries = cloned;
                remote.pane.is_refreshing = false;
                remote.pane.error = None;
            }
            tab.selection.selected_paths.retain(|path| match path {
                EntryPath::Remote(remote_path) => valid_paths.contains(remote_path),
                EntryPath::Local(_) => false,
            });
        }
    }

    fn resync_edit_baselines_on_refresh(
        tab_id: TabId,
        listing: &[(RemotePath, RemoteSnapshot)],
        cx: &mut Context<Self>,
    ) {
        cx.resources_mut()
            .edit_sessions
            .adopt_listing_baselines(tab_id, listing);
    }
}
