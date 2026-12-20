use std::collections::HashSet;

use gpui_kit::{
    Context, FontWeight, IntoElement, KeyDownEvent, ParentElement, Styled, Window, div, prelude::*,
    px,
};
use macsftp_core::{
    AppCommand, BeginEdit, EditEffect, EditNotice, EditPhase, EditSessionId, EntryPath, LocalPath,
    RemotePath, RemoteSnapshot, TabId, Timestamp, UploadRequest, is_bidi_or_control,
};
use macsftp_ui::{ActiveTheme, IconName, TextRoleExt, format_size, icon};
use tracing::warn;

pub(crate) use macsftp_core::{ConflictChoice, PendingEdit, conflict_remote_path};

use crate::edit_effects::{EditEffectHost, execute_edit_effects};
use crate::event_coordinator::workspace_windows;
use crate::resources::{ActiveResources, AppResources};
use crate::workspace::Workspace;
use crate::workspace::helpers::connected_edit_session;
use crate::workspace::modals::{NativeModalButtonRole, native_modal_button, native_modal_card};
use crate::workspace::overlay::OverlayFade;

pub(crate) const EDIT_SIZE_WARN_THRESHOLD: u64 = 100 * 1024 * 1024;

/// Best-effort removal of a remote-edit session's temp directory
/// (`<edits>/<run>/<id>/`). NotFound is treated as success; any other failure
/// is logged so a leaked remote-file copy is at least diagnosable instead of
/// silent (audit APP-EDIT-003). Never records the remote path or file name.
pub(crate) fn cleanup_edit_temp_dir(temp_path: &LocalPath) {
    if let Some(parent) = std::path::Path::new(temp_path.as_str()).parent() {
        let session_dir = LocalPath::new(parent.to_string_lossy().to_string());
        if let Err(error) = macsftp_platform::cleanup_edit_session_dir(&session_dir) {
            warn!(error = %error, "could not remove edit session temp directory");
        }
    }
}

/// Display copy for one lifecycle notice.
pub(crate) fn edit_notice_text(notice: EditNotice) -> String {
    match notice {
        EditNotice::StillDownloading => "Your copy is still downloading.".into(),
        EditNotice::CheckingServerFile => "Checking the server file before uploading…".into(),
        EditNotice::ReviewConflictBeforeReopen => {
            "Review the server file’s changes before reopening.".into()
        }
        EditNotice::LinkRepointed { conflict: true } => {
            "The link now points somewhere else. Resolve the open edit before reopening it.".into()
        }
        EditNotice::LinkRepointed { conflict: false } => {
            "The link now points somewhere else. Finish the open edit before reopening it.".into()
        }
        EditNotice::PhaseBlocked(phase) => match phase {
            EditPhase::Downloading => "Your copy is still downloading.".into(),
            EditPhase::CheckingRemote => "The server file is already being checked.".into(),
            EditPhase::UploadingBack => "Your changes are already uploading.".into(),
            EditPhase::RemoteConflict => "Review the server file’s changes first.".into(),
            EditPhase::Editing => "Your copy is ready to edit.".into(),
        },
        EditNotice::WrongConnection => {
            "Reconnect to the original server before uploading your changes.".into()
        }
        EditNotice::CopyUnreadable => {
            "Your edited copy couldn’t be read. Check file permissions and try again.".into()
        }
        EditNotice::LocalChangedDuringCheck => {
            "Your copy changed during the check. Click Upload Changes again.".into()
        }
        EditNotice::ServerCheckFailed => {
            "The server file couldn’t be checked. Click Upload Changes to try again.".into()
        }
        EditNotice::UploadStartFailed => "The upload couldn’t start. Try again.".into(),
        EditNotice::DownloadFailed { file_name } => {
            format!("Could not download {file_name} for editing")
        }
        EditNotice::CopyOpen => "Your copy is open. After saving, click Upload Changes.".into(),
        EditNotice::CopyOpenFailed => "Your copy couldn’t be opened for editing.".into(),
        EditNotice::Uploaded => "Changes uploaded".into(),
        EditNotice::UploadFailed => "Upload failed. Click Upload Changes to try again.".into(),
        EditNotice::UnsafeFileName => {
            "The selected file has a name that cannot be saved safely.".into()
        }
    }
}

/// Executes edit effects from inside a `Workspace` update, where the window
/// that owns the tab is borrowed rather than discovered.
struct WorkspaceEditHost<'a, 'ctx> {
    workspace: &'a mut Workspace,
    cx: &'a mut Context<'ctx, Workspace>,
}

impl EditEffectHost for WorkspaceEditHost<'_, '_> {
    fn resources(&self) -> &AppResources {
        self.cx.resources()
    }

    fn resources_mut(&mut self) -> &mut AppResources {
        self.cx.resources_mut()
    }

    fn dispatch(&mut self, _tab_id: TabId, command: AppCommand) -> bool {
        self.workspace.send_command(command, self.cx)
    }

    fn notify(&mut self, tab_id: TabId, notice: EditNotice) {
        let message = edit_notice_text(notice);
        self.workspace.set_edit_status(tab_id, message, self.cx);
    }

    fn sync_listing(&mut self, tab_id: TabId, path: &RemotePath, snapshot: RemoteSnapshot) -> bool {
        self.workspace
            .sync_remote_entry_snapshot(tab_id, path, snapshot)
    }
}

impl Workspace {
    /// Whether `tab_id` is currently live in this workspace or any other open
    /// window, used to avoid showing stale sibling-edit indicators for closed tabs.
    pub(crate) fn is_tab_alive_anywhere(&self, tab_id: TabId, cx: &gpui_kit::App) -> bool {
        if self.owns_tab(tab_id) {
            return true;
        }
        workspace_windows(cx).into_iter().any(|window| {
            window
                .read(cx)
                .is_ok_and(|workspace| workspace.owns_tab(tab_id))
        })
    }

    pub(crate) fn selected_edit_session(
        &self,
        cx: &gpui_kit::App,
    ) -> Option<(EditSessionId, EditPhase)> {
        let tab = self.focused_tab()?;
        tab.remote()?;
        let remote_path = tab
            .selection
            .selected_paths
            .iter()
            .find_map(|path| match path {
                EntryPath::Remote(path) => Some(path),
                EntryPath::Local(_) => None,
            })?;
        cx.resources()
            .edit_sessions
            .find_for_tab_path(tab.id, remote_path)
            .map(|session| (session.id, session.phase.clone()))
    }

    /// Whether the focused remote tab has selected a file that is actively open
    /// for editing in a different live tab on the same server connection.
    pub(crate) fn selected_sibling_edit_session(&self, cx: &gpui_kit::App) -> bool {
        let Some(tab) = self.focused_tab() else {
            return false;
        };
        let Some(connection_key) = tab
            .remote()
            .and_then(|remote| remote.connection_key.as_deref())
        else {
            return false;
        };
        let Some(remote_path) = tab
            .selection
            .selected_paths
            .iter()
            .find_map(|path| match path {
                EntryPath::Remote(path) => Some(path),
                EntryPath::Local(_) => None,
            })
        else {
            return false;
        };
        let Some(session) = cx
            .resources()
            .edit_sessions
            .find_active_for_connection_remote_path(connection_key, remote_path)
        else {
            return false;
        };
        session.tab_id != tab.id && self.is_tab_alive_anywhere(session.tab_id, cx)
    }

    pub(crate) fn upload_selected_edit(&mut self, cx: &mut Context<Self>) {
        let Some((session_id, phase)) = self.selected_edit_session(cx) else {
            let message = if self.selected_sibling_edit_session(cx) {
                "This file is being edited in another tab. Switch to that tab to upload changes."
            } else {
                "Select a server file you’ve already opened for editing."
            };
            self.status_message = Some(message.into());
            cx.notify();
            return;
        };
        if phase != EditPhase::Editing {
            self.show_edit_notice(EditNotice::PhaseBlocked(phase), cx);
            cx.notify();
            return;
        }

        let Some(session) = cx.resources().edit_sessions.session(session_id) else {
            return;
        };
        let Some(tab) = self.state.find_tab(session.tab_id) else {
            return;
        };
        let Some((session_epoch, connection_key)) = connected_edit_session(tab) else {
            self.show_status("Reconnect before uploading your changes.".into(), cx);
            cx.notify();
            return;
        };

        let checking_local_mtime = match std::fs::metadata(session.local_temp_path.as_str())
            .and_then(|metadata| metadata.modified())
        {
            Ok(modified) => macsftp_core::Timestamp::from_system_time(modified),
            Err(error) => {
                warn!(error = %error, "edited temp file is unavailable");
                self.show_edit_notice(EditNotice::CopyUnreadable, cx);
                cx.notify();
                return;
            }
        };

        let request = cx.resources_mut().edit_sessions.request_upload(
            session_id,
            session_epoch,
            &connection_key,
            checking_local_mtime,
        );
        match request {
            UploadRequest::Check(command) => {
                if self.send_command(AppCommand::CheckRemoteEditSnapshot(command), cx) {
                    self.show_edit_notice(EditNotice::CheckingServerFile, cx);
                } else {
                    cx.resources_mut().edit_sessions.revert_check(session_id);
                    self.show_edit_notice(EditNotice::UploadStartFailed, cx);
                }
            }
            UploadRequest::Rejected(notice) => self.show_edit_notice(notice, cx),
        }
        cx.notify();
    }

    pub(crate) fn begin_edit_for_tab(
        &mut self,
        tab_id: TabId,
        remote_path: RemotePath,
        size: Option<u64>,
        modified_at: Option<Timestamp>,
        cx: &mut Context<Self>,
    ) {
        self.begin_edit_resolved_for_tab(
            tab_id,
            remote_path.clone(),
            remote_path,
            size,
            modified_at,
            cx,
        );
    }

    /// Start (or reopen) an edit session for `remote_path` in `tab_id`, writing
    /// through to `io_path`.
    pub(crate) fn begin_edit_resolved_for_tab(
        &mut self,
        tab_id: TabId,
        remote_path: RemotePath,
        io_path: RemotePath,
        size: Option<u64>,
        modified_at: Option<Timestamp>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.state.find_tab(tab_id) else {
            return;
        };
        let Some((session_epoch, connection_key)) = connected_edit_session(tab) else {
            self.show_status("Connect to the server before editing.".into(), cx);
            cx.notify();
            return;
        };
        let profile_id = tab
            .remote()
            .and_then(|remote| remote.profile_id)
            .unwrap_or_default();
        let Some(file_name) = std::path::Path::new(remote_path.as_str())
            .file_name()
            .and_then(|name| name.to_str())
        else {
            self.show_status("The selected file has no usable name.".into(), cx);
            cx.notify();
            return;
        };
        if file_name.is_empty() || file_name.chars().any(is_bidi_or_control) {
            self.show_status(
                "The selected file has a name that cannot be saved safely.".into(),
                cx,
            );
            cx.notify();
            return;
        }
        if remote_path != io_path {
            let Some(io_name) = std::path::Path::new(io_path.as_str())
                .file_name()
                .and_then(|name| name.to_str())
            else {
                self.show_status("The selected file has no usable name.".into(), cx);
                cx.notify();
                return;
            };
            if io_name.is_empty() || io_name.chars().any(is_bidi_or_control) {
                self.show_status(
                    "The selected file has a name that cannot be saved safely.".into(),
                    cx,
                );
                cx.notify();
                return;
            }
        }
        let mut live_tabs: HashSet<TabId> = self.tab_ids().into_iter().collect();
        for window in workspace_windows(cx) {
            if let Ok(workspace) = window.read(cx) {
                live_tabs.extend(workspace.tab_ids());
            }
        }
        let pending = PendingEdit {
            remote_path,
            io_path,
            size,
            modified_at,
            session_epoch,
            connection_key,
            tab_id,
            profile_id,
        };
        match cx
            .resources_mut()
            .edit_sessions
            .begin(pending, |tab_id| live_tabs.contains(&tab_id))
        {
            BeginEdit::Handled(effects) => {
                self.apply_edit_effects(effects, cx);
                cx.notify();
            }
            BeginEdit::Start { pending, effects } => {
                self.apply_edit_effects(effects, cx);
                if pending.size.unwrap_or(0) > EDIT_SIZE_WARN_THRESHOLD {
                    self.modal_inputs.large_edit_confirm = Some(pending);
                    cx.notify();
                    return;
                }
                self.start_edit_download(pending, cx);
            }
        }
    }

    pub(crate) fn start_edit_download(&mut self, mut pending: PendingEdit, cx: &mut Context<Self>) {
        if let Some(remote) = self
            .state
            .find_tab(pending.tab_id)
            .and_then(|tab| tab.remote())
        {
            pending.profile_id = remote.profile_id.unwrap_or_default();
        }
        let started = match cx.resources_mut().edit_sessions.start_download(pending) {
            Ok(started) => started,
            Err(notice) => {
                self.show_edit_notice(notice, cx);
                cx.notify();
                return;
            }
        };
        if self.send_command(started.command, cx) {
            self.show_status("Opening your copy…".into(), cx);
        } else {
            // The command never entered the channel (full/closed). The
            // Downloading session has no in-flight transfer to advance it, so
            // it would strand; roll it back and delete its temp directory.
            let effects = cx
                .resources_mut()
                .edit_sessions
                .abort_download(started.session_id);
            self.apply_edit_effects(effects, cx);
        }
        cx.notify();
    }

    /// User confirmed the large-file edit warning: proceed with the download.
    /// The `PendingEdit` was captured when the modal opened; the connection may
    /// have changed while it was up (a reconnect bumps the tab's epoch, a
    /// disconnect drops it). Re-validate against the live tab and refresh the
    /// epoch before downloading, so we never dispatch with a stale epoch (which
    /// the runtime silently drops, stranding the session in `Downloading`).
    pub(crate) fn confirm_large_edit(&mut self, cx: &mut Context<Self>) {
        let Some(mut pending) = self.modal_inputs.large_edit_confirm.take() else {
            return;
        };
        let Some(tab) = self.state.find_tab(pending.tab_id) else {
            // The tab closed while the modal was open; nothing to edit into.
            self.show_status("Connect to the server before editing.".into(), cx);
            cx.notify();
            return;
        };
        let Some((session_epoch, connection_key)) = connected_edit_session(tab) else {
            self.show_status("Connect to the server before editing.".into(), cx);
            cx.notify();
            return;
        };
        pending.session_epoch = session_epoch;
        pending.connection_key = connection_key;
        pending.profile_id = tab
            .remote()
            .and_then(|remote| remote.profile_id)
            .unwrap_or_default();
        self.start_edit_download(pending, cx);
    }

    /// User dismissed the large-file edit warning: drop the pending edit.
    pub(crate) fn cancel_large_edit(&mut self, cx: &mut Context<Self>) {
        self.modal_inputs.large_edit_confirm = None;
        cx.notify();
    }

    /// Resolve a `RemoteConflict` edit session per the user's `choice`.
    pub(crate) fn resolve_edit_conflict(
        &mut self,
        id: EditSessionId,
        choice: ConflictChoice,
        cx: &mut Context<Self>,
    ) {
        let Some((phase, tab_id)) = cx
            .resources()
            .edit_sessions
            .session(id)
            .map(|session| (session.phase.clone(), session.tab_id))
        else {
            return;
        };
        // Only a session actually in RemoteConflict may be resolved. The
        // conflict modal is rendered from a snapshot, so a double-click (two
        // clicks before the modal is torn down) can dispatch this twice; the
        // guard makes the second call a no-op instead of, e.g., firing a second
        // Overwrite upload. Existence alone is not enough — the first click may
        // have already moved the session to UploadingBack/Editing.
        if phase != EditPhase::RemoteConflict {
            return;
        }
        let current_connection_key = self
            .state
            .find_tab(tab_id)
            .and_then(connected_edit_session)
            .map(|(_, key)| key);
        self.modal_inputs.reset_conflict_compare();
        let effects = cx.resources_mut().edit_sessions.resolve_conflict(
            id,
            choice,
            current_connection_key.as_ref(),
        );
        self.apply_edit_effects(effects, cx);
        cx.notify();
    }

    pub(crate) fn compare_edit_conflict(&mut self, id: EditSessionId, cx: &mut Context<Self>) {
        let Some((phase, tab_id, profile_id)) = cx
            .resources()
            .edit_sessions
            .session(id)
            .map(|session| (session.phase.clone(), session.tab_id, session.profile_id))
        else {
            return;
        };
        if phase != EditPhase::RemoteConflict {
            return;
        }
        if macsftp_platform::detect_default_diff_tool().is_none() {
            self.modal_inputs.begin_conflict_compare(id);
            self.modal_inputs.conflict_compare_loading = false;
            self.modal_inputs.conflict_compare_error =
                Some("No supported diff tool found (/usr/bin/opendiff or code).".into());
            cx.notify();
            return;
        }
        // Always re-download. A snapshot from an earlier comparison is stale
        // once the server file changes again, and diffing against it would
        // present old remote content as if it were current.
        self.modal_inputs.begin_conflict_compare(id);

        let live_tab = self.state.find_tab(tab_id);
        let live_profile_id = live_tab
            .and_then(|tab| tab.remote())
            .and_then(|remote| remote.profile_id)
            .unwrap_or(profile_id);
        let live_connection_key = live_tab
            .and_then(connected_edit_session)
            .map(|(_, key)| key);

        let Some(command) = cx.resources().edit_sessions.plan_conflict_compare(
            id,
            live_profile_id,
            live_connection_key.as_ref(),
        ) else {
            self.modal_inputs.conflict_compare_loading = false;
            self.modal_inputs.conflict_compare_error =
                Some(edit_notice_text(EditNotice::WrongConnection));
            cx.notify();
            return;
        };

        if !self.send_command(command, cx) {
            self.modal_inputs.conflict_compare_loading = false;
            self.modal_inputs.conflict_compare_error =
                Some("Could not start comparison download. Try again.".into());
        }
        cx.notify();
    }

    /// Surface one lifecycle notice in this window's status bar.
    pub(crate) fn show_edit_notice(&mut self, notice: EditNotice, cx: &mut Context<Self>) {
        self.show_status(edit_notice_text(notice).into(), cx);
    }

    /// Execute lifecycle effects produced by a user action in this window.
    ///
    /// The policy lives in [`crate::edit_effects`]; this adapter supplies the
    /// window's own runtime client, tab-scoped status, and listing.
    pub(crate) fn apply_edit_effects(&mut self, effects: Vec<EditEffect>, cx: &mut Context<Self>) {
        let mut host = WorkspaceEditHost {
            workspace: self,
            cx,
        };
        execute_edit_effects(&mut host, effects);
    }

    /// Active edit-conflict session owned by the focused pane's active tab, or
    /// falling back to the opposite pane's active tab. Single source of truth
    /// shared by `OverlayKind::EditConflict`, `CancelActiveModal`, and
    /// `render_edit_conflict_modal`.
    pub(crate) fn active_edit_conflict_session(&self, cx: &gpui_kit::App) -> Option<EditSessionId> {
        for tab_id in self.visible_tab_ids_by_priority().into_iter().flatten() {
            if let Some(session) = cx
                .resources()
                .edit_sessions
                .conflict_sessions()
                .find(|session| session.tab_id == tab_id)
            {
                return Some(session.id);
            }
        }
        None
    }

    pub(crate) fn render_large_edit_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let open = self.modal_inputs.large_edit_confirm.is_some();
        let fade = OverlayFade::sample("large-edit", open, window, cx);
        let size = self.modal_inputs.large_edit_confirm.as_ref()?.size;
        let theme = cx.theme().clone();
        let body = match size {
            Some(size) => format!(
                "This is a large file ({}). Download a copy to edit?",
                format_size(Some(size))
            ),
            None => "This is a large file. Download a copy to edit?".to_string(),
        };

        let card = native_modal_card(&theme, 300.0)
            .items_center()
            .key_context("LargeEditConfirmModal")
            .track_focus(&self.modal_focus)
            .on_key_down(cx.listener(|workspace, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter"
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.shift
                {
                    cx.stop_propagation();
                    workspace.confirm_large_edit(cx);
                    workspace.restore_focus_after_modal(window, cx);
                }
            }))
            .child(
                icon(IconName::File, theme.colors.text_muted)
                    .w(px(36.0))
                    .h(px(36.0)),
            )
            .child(
                div()
                    .mt(px(14.0))
                    .w_full()
                    .text_center()
                    .truncate()
                    .text_role(&theme, theme.typography.title)
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.colors.text)
                    .child("Edit Large File?"),
            )
            .child(
                div()
                    .mt(px(6.0))
                    .w_full()
                    .text_center()
                    .text_role(&theme, theme.typography.body)
                    .text_color(theme.colors.text_muted)
                    .child(body),
            )
            .child(
                div()
                    .mt(px(20.0))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        native_modal_button(
                            "large-edit-cancel",
                            "Cancel",
                            NativeModalButtonRole::Secondary,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.cancel_large_edit(cx);
                                workspace.restore_focus_after_modal(window, cx);
                            },
                        )),
                    )
                    .child(
                        native_modal_button(
                            "large-edit-confirm",
                            "Open",
                            NativeModalButtonRole::Primary,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.confirm_large_edit(cx);
                                workspace.restore_focus_after_modal(window, cx);
                            },
                        )),
                    ),
            );

        Some(
            crate::workspace::modals::modal_scrim("large-edit-scrim", &theme, fade.opacity())
                .child(card)
                .into_any_element(),
        )
    }

    pub(crate) fn render_edit_conflict_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        // One lookup feeds both the fade and the body, so the two can never
        // disagree about whether a conflict is up.
        let conflict = self.active_edit_conflict_session(cx);
        let fade = OverlayFade::sample("edit-conflict", conflict.is_some(), window, cx);
        let id = conflict?;
        let theme = cx.theme().clone();

        // Probe once per conflict session, not once per frame: detection hits
        // the filesystem and this modal can stay open for a long time.
        let diff_tool_available = match self.modal_inputs.conflict_diff_tool {
            Some((cached_id, available)) if cached_id == id => available,
            _ => {
                let available = macsftp_platform::detect_default_diff_tool().is_some();
                self.modal_inputs.conflict_diff_tool = Some((id, available));
                available
            }
        };
        let (is_loading, compare_error) = self
            .modal_inputs
            .conflict_compare_for(id)
            .unwrap_or((false, None));

        let target_label = cx
            .resources()
            .edit_sessions
            .session(id)
            .and_then(|session| self.modal_target_context(session.tab_id));
        let card = native_modal_card(&theme, 400.0)
            .gap(px(14.0))
            .key_context("EditConflictModal")
            .track_focus(&self.modal_focus)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        icon(IconName::File, theme.colors.text_muted)
                            .w(px(34.0))
                            .h(px(34.0)),
                    )
                    .child(
                        div()
                            .mt(px(4.0))
                            .w_full()
                            .text_center()
                            .truncate()
                            .text_role(&theme, theme.typography.title)
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.colors.text)
                            .child("Server File Changed"),
                    )
                    .when_some(target_label, |header, context| {
                        header.child(
                            div()
                                .text_center()
                                .text_role(&theme, theme.typography.label)
                                .text_color(theme.colors.text_muted)
                                .child(context),
                        )
                    })
                    .child(
                        crate::workspace::modals::modal_secondary_text(
                            &theme,
                            "The server file changed after you opened it. Replacing it will discard those changes.",
                        )
                        .text_center(),
                    ),
            )
            .when(!diff_tool_available, |card| {
                card.child(
                    crate::workspace::modals::modal_secondary_text(
                        &theme,
                        "No supported diff tool found (/usr/bin/opendiff or code).",
                    )
                    .text_center(),
                )
            })
            .when_some(compare_error, |card, error| {
                card.child(
                    div()
                        .text_center()
                        .text_role(&theme, theme.typography.secondary)
                        .text_color(theme.colors.error)
                        .child(error.to_string()),
                )
            })
            .child(
                div()
                    .mt(px(4.0))
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child({
                        let is_disabled = !diff_tool_available || is_loading;
                        let mut compare_button = native_modal_button(
                            "edit-conflict-compare",
                            if is_loading {
                                "Comparing…"
                            } else {
                                "Compare Changes…"
                            },
                            NativeModalButtonRole::Secondary,
                            &theme,
                        )
                        .w_full();
                        if !is_disabled {
                            compare_button = compare_button.on_click(cx.listener(
                                move |workspace, _event, _window, cx| {
                                    workspace.compare_edit_conflict(id, cx);
                                },
                            ));
                        }
                        div()
                            .w_full()
                            .when(is_disabled, |this| this.opacity(0.5))
                            .child(compare_button)
                    })
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                native_modal_button(
                                    "edit-conflict-later",
                                    "Later",
                                    NativeModalButtonRole::Secondary,
                                    &theme,
                                )
                                .flex_1()
                                .min_w_0()
                                .on_click(cx.listener(
                                    move |workspace, _event, window, cx| {
                                        workspace.resolve_edit_conflict(
                                            id,
                                            ConflictChoice::Later,
                                            cx,
                                        );
                                        workspace.restore_focus_after_modal(window, cx);
                                    },
                                )),
                            )
                            .child(
                                native_modal_button(
                                    "edit-conflict-discard",
                                    "Discard",
                                    NativeModalButtonRole::Secondary,
                                    &theme,
                                )
                                .flex_1()
                                .min_w_0()
                                .on_click(cx.listener(
                                    move |workspace, _event, window, cx| {
                                        workspace.resolve_edit_conflict(
                                            id,
                                            ConflictChoice::DiscardLocal,
                                            cx,
                                        );
                                        workspace.restore_focus_after_modal(window, cx);
                                    },
                                )),
                            )
                            .child(
                                native_modal_button(
                                    "edit-conflict-overwrite",
                                    "Replace",
                                    NativeModalButtonRole::Destructive,
                                    &theme,
                                )
                                .flex_1()
                                .min_w_0()
                                .on_click(cx.listener(
                                    move |workspace, _event, window, cx| {
                                        workspace.resolve_edit_conflict(
                                            id,
                                            ConflictChoice::Overwrite,
                                            cx,
                                        );
                                        workspace.restore_focus_after_modal(window, cx);
                                    },
                                )),
                            ),
                    ),
            );

        Some(
            div()
                .id("edit-conflict-scrim")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.scrim())
                .opacity(fade.opacity())
                .child(card)
                .into_any_element(),
        )
    }
}

/// Remove every edit session belonging to `tab_id` and delete each one's
/// on-disk temp directory. Called when a tab or its window closes (and on
/// disconnect): the session can no longer make progress once its owning tab is
/// gone, and leaving it registered would strand its temp files and — because
/// sessions are deduplicated by `(connection_key, io_path)` regardless of tab —
/// permanently block re-editing the same file. Best-effort on the filesystem;
/// a temp dir that was never created is ignored.
///
/// Takes `&mut App` (not `Context<Workspace>`) so it can run from both the
/// tab-close path (where `Context` derefs to `App`) and the window-closed hook.
pub(crate) fn cleanup_edit_sessions_for_tab(cx: &mut gpui_kit::App, tab_id: TabId) {
    let removed = cx.resources_mut().edit_sessions.remove_for_tab(tab_id);
    for session in removed {
        cleanup_edit_temp_dir(&session.local_temp_path);
    }
}

/// Garbage-collect edit sessions orphaned by a window close. A tab-close cleans
/// up its own sessions eagerly, but closing a whole window destroys its tabs
/// without routing each through `close_tab_by_id`; this sweep removes any edit
/// session whose owning tab is no longer held by *any* surviving window. Called
/// from the window-closed hook and again before reopening from zero windows.
/// Enumerating live windows first, then removing the unmatched sessions,
/// avoids a borrow conflict on `cx`.
pub(crate) fn cleanup_orphaned_edit_sessions(cx: &mut gpui_kit::App) {
    let live_tabs: std::collections::HashSet<TabId> =
        crate::event_coordinator::workspace_windows(cx)
            .into_iter()
            .filter_map(|window| window.read(cx).ok().map(|workspace| workspace.tab_ids()))
            .flatten()
            .collect();
    let orphaned: Vec<TabId> = cx
        .resources()
        .edit_sessions
        .session_tab_ids()
        .into_iter()
        .filter(|tab_id| !live_tabs.contains(tab_id))
        .collect();
    for tab_id in orphaned {
        cleanup_edit_sessions_for_tab(cx, tab_id);
    }
}
