//! Phase 1: create / rename / delete for local + remote panes.

use std::path::Path;

use gpui_kit::{
    Context, FontWeight, IntoElement, KeyDownEvent, ParentElement, SharedString, Styled, Window,
    div, px,
};
use macsftp_core::{
    AppCommand, CompareSide, ConnectionKey, ConnectionState, EntryPath, FileKind, FsCommand,
    FsEntryRef, FsOp, FsPath, FsScope, LocalPath, PaneSlot, PaneTarget, ProfileId, RemotePath,
    TabId, TransferDirection, TransferEndpoint, UserFacingError, format_octal_permissions,
    format_symbolic_permissions, is_bidi_or_control, normalize_permission_bits,
    parse_octal_permissions,
};
use macsftp_platform::{
    create_directory, delete_entry, local_fs_error, rename_entry, set_permissions,
};
use macsftp_ui::{ActiveTheme, IconName, InputState, TextRoleExt, format_size, icon, text_tooltip};

use crate::resources::ActiveResources;
use crate::workspace::helpers::{append_local_name, connected_transfer_session};
use crate::workspace::modals::{NativeModalButtonRole, native_modal_button, native_modal_card};
use crate::workspace::overlay::OverlayFade;
use crate::workspace::*;

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeleteLocation<'a> {
    Local,
    Remote(Option<&'a str>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DeleteConfirmPresentation {
    title: String,
    subtitle: String,
    icon: IconName,
    names: Vec<String>,
}

fn delete_entry_name(entry: &FsEntryRef) -> String {
    Path::new(entry.path.as_str())
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| entry.path.as_str().to_string())
}

fn delete_confirm_presentation(
    entries: &[FsEntryRef],
    location: DeleteLocation<'_>,
) -> DeleteConfirmPresentation {
    let count = entries.len();
    let names: Vec<String> = entries.iter().map(delete_entry_name).collect();
    let title = if count == 1 {
        format!("Delete \u{201C}{}\u{201D}?", names[0])
    } else {
        format!("Delete {count} items?")
    };
    let subtitle = match location {
        DeleteLocation::Remote(Some(host)) => format!("Permanent on {host}."),
        DeleteLocation::Remote(None) => "Permanent on remote server.".to_string(),
        DeleteLocation::Local => "Permanent on this Mac.".to_string(),
    };
    let icon = if !entries.is_empty() && entries.iter().all(|entry| entry.is_dir) {
        IconName::Folder
    } else {
        IconName::File
    };

    DeleteConfirmPresentation {
        title,
        subtitle,
        icon,
        names,
    }
}

/// Pending delete confirmation (view-local; not a core ModalRequest).
#[derive(Debug, Clone)]
pub(crate) struct DeleteConfirmState {
    pub scope: FsScope,
    pub entries: Vec<FsEntryRef>,
    pub dont_ask_again: bool,
}

/// View-local permissions (`chmod`) modal state.
#[derive(Debug, Clone)]
pub(crate) struct ChmodModalState {
    pub scope: FsScope,
    pub entries: Vec<FsEntryRef>,
    pub title: SharedString,
    pub mode: u32,
    pub octal_input: InputState,
    pub recursive: bool,
    pub has_directories: bool,
    pub error: Option<SharedString>,
}

#[derive(Debug, Clone)]
pub(crate) enum InlineEditKind {
    Rename { entry: FsEntryRef },
    NewFolder { parent: FsPath },
}

#[derive(Debug, Clone)]
pub(crate) struct InlineEditState {
    pub target_tab_id: TabId,
    pub slot: PaneSlot,
    pub kind: InlineEditKind,
    pub input: InputState,
    pub error: Option<SharedString>,
}

/// Warn before downloading remote files larger than 20 MiB for read-only Quick Look.
pub(crate) const PREVIEW_SIZE_WARN_THRESHOLD: u64 = 20 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(crate) enum CompareEndpointSelection {
    Local(LocalPath),
    Remote {
        tab_id: TabId,
        session_epoch: u64,
        profile_id: ProfileId,
        connection_key: Option<ConnectionKey>,
        path: RemotePath,
        size: Option<u64>,
    },
}

/// Pending dual-pane file comparison waiting on the large-file confirmation sheet.
#[derive(Debug, Clone)]
pub(crate) struct PendingFileCompare {
    pub(crate) left: CompareEndpointSelection,
    pub(crate) right: CompareEndpointSelection,
    pub(crate) total_remote_bytes: u64,
    pub(crate) remote_file_count: usize,
}

impl PendingFileCompare {
    pub(crate) fn references_tab(&self, tab_id: TabId) -> bool {
        matches!(
            &self.left,
            CompareEndpointSelection::Remote { tab_id: left_id, .. } if *left_id == tab_id
        ) || matches!(
            &self.right,
            CompareEndpointSelection::Remote { tab_id: right_id, .. } if *right_id == tab_id
        )
    }
}

/// Pending remote Quick Look preview waiting on the large-file confirmation sheet.
#[derive(Debug, Clone)]
pub(crate) struct PendingFilePreview {
    pub(crate) tab_id: TabId,
    pub(crate) session_epoch: u64,
    pub(crate) profile_id: ProfileId,
    pub(crate) connection_key: Option<ConnectionKey>,
    pub(crate) path: RemotePath,
    pub(crate) size: Option<u64>,
}

impl crate::workspace::Workspace {
    fn single_selected_file(&self, slot: PaneSlot) -> Option<CompareEndpointSelection> {
        let tab = self.active_tab(slot)?;
        if tab.selection.selected_paths.len() != 1 {
            return None;
        }
        let selected = tab.selection.selected_paths.first()?;
        match (&tab.target, selected) {
            (PaneTarget::Local(local), EntryPath::Local(path)) => {
                let entry = local.entries.iter().find(|entry| &entry.path == path)?;
                (entry.kind == FileKind::File)
                    .then(|| CompareEndpointSelection::Local(path.clone()))
            }
            (PaneTarget::Remote(remote), EntryPath::Remote(path)) => {
                let (session_epoch, profile_id) = connected_transfer_session(tab)?;
                let entry = remote
                    .pane
                    .entries
                    .iter()
                    .find(|entry| &entry.path == path)?;
                (entry.kind == FileKind::File).then(|| CompareEndpointSelection::Remote {
                    tab_id: tab.id,
                    session_epoch,
                    profile_id,
                    connection_key: remote.connection_key.as_deref().cloned(),
                    path: path.clone(),
                    size: entry.size,
                })
            }
            _ => None,
        }
    }

    pub(crate) fn can_compare_selected_files(&self) -> bool {
        self.single_selected_file(PaneSlot::Left).is_some()
            && self.single_selected_file(PaneSlot::Right).is_some()
    }

    pub(crate) fn compare_selected_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if crate::event_coordinator::detected_diff_tool_name().is_none() {
            self.show_status(
                "No supported diff tool found (/usr/bin/opendiff or code).".into(),
                cx,
            );
            cx.notify();
            return;
        }
        let Some(left) = self.single_selected_file(PaneSlot::Left) else {
            let message = if self.active_tab(PaneSlot::Left).is_some_and(|tab| {
                tab.remote().is_some() && connected_transfer_session(tab).is_none()
            }) {
                "Connect to the server before comparing files."
            } else {
                "Select one file in each pane to compare."
            };
            self.show_status(message.into(), cx);
            cx.notify();
            return;
        };
        let Some(right) = self.single_selected_file(PaneSlot::Right) else {
            let message = if self.active_tab(PaneSlot::Right).is_some_and(|tab| {
                tab.remote().is_some() && connected_transfer_session(tab).is_none()
            }) {
                "Connect to the server before comparing files."
            } else {
                "Select one file in each pane to compare."
            };
            self.show_status(message.into(), cx);
            cx.notify();
            return;
        };

        let mut total_remote_bytes: u64 = 0;
        let mut remote_file_count: usize = 0;
        for endpoint in [&left, &right] {
            if let CompareEndpointSelection::Remote { size, .. } = endpoint {
                remote_file_count += 1;
                total_remote_bytes = total_remote_bytes.saturating_add(size.unwrap_or(0));
            }
        }
        let pending = PendingFileCompare {
            left,
            right,
            total_remote_bytes,
            remote_file_count,
        };
        if total_remote_bytes > crate::workspace::remote_edit::EDIT_SIZE_WARN_THRESHOLD {
            self.modal_inputs.large_compare_confirm = Some(pending);
            window.focus(&self.modal_focus, cx);
            cx.notify();
            return;
        }
        self.start_file_compare(pending, cx);
    }

    pub(crate) fn confirm_large_compare(&mut self, cx: &mut Context<Self>) {
        let Some(mut pending) = self.modal_inputs.large_compare_confirm.take() else {
            return;
        };
        if crate::event_coordinator::detected_diff_tool_name().is_none() {
            self.show_status(
                "No supported diff tool found (/usr/bin/opendiff or code).".into(),
                cx,
            );
            cx.notify();
            return;
        }
        for endpoint in [&mut pending.left, &mut pending.right] {
            if let CompareEndpointSelection::Remote {
                tab_id,
                session_epoch,
                profile_id,
                connection_key,
                ..
            } = endpoint
            {
                let Some(tab) = self.state.find_tab(*tab_id) else {
                    self.show_status("Connect to the server before comparing files.".into(), cx);
                    cx.notify();
                    return;
                };
                let Some((live_epoch, live_profile_id)) = connected_transfer_session(tab) else {
                    self.show_status("Connect to the server before comparing files.".into(), cx);
                    cx.notify();
                    return;
                };
                *session_epoch = live_epoch;
                *profile_id = live_profile_id;
                *connection_key = tab
                    .remote()
                    .and_then(|remote| remote.connection_key.as_deref().cloned());
            }
        }
        self.start_file_compare(pending, cx);
    }

    pub(crate) fn cancel_large_compare(&mut self, cx: &mut Context<Self>) {
        self.modal_inputs.large_compare_confirm = None;
        cx.notify();
    }

    fn start_file_compare(&mut self, pending: PendingFileCompare, cx: &mut Context<Self>) {
        if let (CompareEndpointSelection::Local(left), CompareEndpointSelection::Local(right)) =
            (&pending.left, &pending.right)
        {
            let request_id = cx.resources_mut().compare_sessions.allocate_request_id();
            let left_path = std::path::PathBuf::from(left.as_str());
            let right_path = std::path::PathBuf::from(right.as_str());
            self.show_status("Opening comparison…".into(), cx);
            cx.notify();
            let launch_task = crate::event_coordinator::spawn_file_compare_launch(
                request_id, left_path, right_path, None, cx,
            );
            cx.spawn(async move |workspace, cx| {
                let message = match launch_task.await {
                    Ok(ok_message) => ok_message,
                    Err(error_message) => error_message,
                };
                let _ = workspace.update(cx, |workspace, cx| {
                    workspace.show_status(message.into(), cx);
                    cx.notify();
                });
            })
            .detach();
            return;
        }

        let Some(owner_tab_id) = self
            .focused_tab()
            .map(|tab| tab.id)
            .or_else(|| self.active_tab(PaneSlot::Left).map(|tab| tab.id))
            .or_else(|| self.active_tab(PaneSlot::Right).map(|tab| tab.id))
        else {
            return;
        };
        let metadata_policy = cx.resources().config.config().metadata_policy.clone();
        let (request_id, cleanup_dir) = {
            let store = &mut cx.resources_mut().compare_sessions;
            let request_id = store.allocate_request_id();
            let cleanup_dir = store.request_dir(request_id);
            (request_id, cleanup_dir)
        };

        let mut pending_destinations = Vec::new();
        let mut commands = Vec::new();
        let mut resolved_paths = Vec::with_capacity(2);
        for (side, endpoint) in [
            (CompareSide::Left, pending.left),
            (CompareSide::Right, pending.right),
        ] {
            match endpoint {
                CompareEndpointSelection::Local(path) => {
                    resolved_paths.push(path);
                }
                CompareEndpointSelection::Remote {
                    tab_id,
                    session_epoch,
                    profile_id,
                    connection_key,
                    path,
                    ..
                } => {
                    let side_dir =
                        LocalPath::new(format!("{}/{}", cleanup_dir.as_str(), side.as_str()));
                    let destination = match append_local_name(&side_dir, &path) {
                        Ok(destination) => destination,
                        Err(message) => {
                            self.show_status(message.into(), cx);
                            cx.notify();
                            return;
                        }
                    };
                    pending_destinations.push(destination.clone());
                    resolved_paths.push(destination.clone());
                    commands.push(AppCommand::StartTransfer(
                        macsftp_core::StartTransferCommand {
                            tab_id,
                            session_epoch,
                            profile_id,
                            remote_connection_key: connection_key,
                            destination_remote: None,
                            direction: TransferDirection::Download,
                            sources: vec![TransferEndpoint::Remote(path)],
                            destination: TransferEndpoint::Local(destination),
                            metadata_policy: metadata_policy.clone(),
                            conflict_policy: Default::default(),
                            exclude_patterns: Vec::new(),
                        },
                    ));
                }
            }
        }
        let left_local = resolved_paths[0].clone();
        let right_local = resolved_paths[1].clone();

        if !cx.resources_mut().compare_sessions.register(
            request_id,
            owner_tab_id,
            cleanup_dir.clone(),
            left_local,
            right_local,
            pending_destinations.clone(),
        ) {
            return;
        }
        for (index, command) in commands.into_iter().enumerate() {
            if !self.send_command(command, cx) {
                let started_destinations = pending_destinations[..index].to_vec();
                if let Some(advance) = cx.resources_mut().compare_sessions.fail_request(
                    request_id,
                    &started_destinations,
                    "Could not start comparison download. Try again.".to_string(),
                ) {
                    crate::event_coordinator::handle_compare_advance(advance, cx);
                } else {
                    self.show_status("Could not start comparison download. Try again.".into(), cx);
                    cx.notify();
                }
                return;
            }
        }
        self.show_status("Preparing comparison…".into(), cx);
        cx.notify();
    }

    pub(crate) fn render_large_compare_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let open = self.modal_inputs.large_compare_confirm.is_some();
        let fade = OverlayFade::sample("large-compare", open, window, cx);
        let pending = self.modal_inputs.large_compare_confirm.as_ref()?;
        let theme = cx.theme().clone();
        let formatted_size = format_size(Some(pending.total_remote_bytes));
        let (title, body) = if pending.remote_file_count <= 1 {
            (
                "Compare Large File?",
                format!("This will download a large file ({formatted_size}) to compare. Continue?"),
            )
        } else {
            (
                "Compare Large Files?",
                format!("These files total {formatted_size} to download for comparison. Continue?"),
            )
        };

        let card = native_modal_card(&theme, 300.0)
            .items_center()
            .key_context("LargeCompareConfirmModal")
            .track_focus(&self.modal_focus)
            .on_key_down(cx.listener(|workspace, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter"
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.shift
                {
                    cx.stop_propagation();
                    workspace.confirm_large_compare(cx);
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
                    .child(title),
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
                            "large-compare-cancel",
                            "Cancel",
                            NativeModalButtonRole::Secondary,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.cancel_large_compare(cx);
                                workspace.restore_focus_after_modal(window, cx);
                            },
                        )),
                    )
                    .child(
                        native_modal_button(
                            "large-compare-confirm",
                            "Compare",
                            NativeModalButtonRole::Primary,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.confirm_large_compare(cx);
                                workspace.restore_focus_after_modal(window, cx);
                            },
                        )),
                    ),
            );

        Some(
            crate::workspace::modals::modal_scrim("large-compare-scrim", &theme, fade.opacity())
                .child(card)
                .into_any_element(),
        )
    }

    pub(crate) fn quick_look_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let slot = self.state.focused_slot;
        let Some(tab) = self.active_tab(slot) else {
            return;
        };
        if tab.remote().is_some() && connected_transfer_session(tab).is_none() {
            self.show_status("Connect to the server before previewing files.".into(), cx);
            cx.notify();
            return;
        }
        let Some(selection) = self.single_selected_file(slot) else {
            self.show_status("Select a single file to preview.".into(), cx);
            cx.notify();
            return;
        };
        match selection {
            CompareEndpointSelection::Local(path) => {
                let request_id = cx.resources_mut().preview_sessions.allocate_request_id();
                let target_path = std::path::PathBuf::from(path.as_str());
                self.show_status("Opening Quick Look…".into(), cx);
                cx.notify();
                let launch_task = crate::event_coordinator::spawn_quick_look_launch(
                    request_id,
                    target_path,
                    None,
                    cx,
                );
                cx.spawn(async move |workspace, cx| {
                    let message = match launch_task.await {
                        Ok(ok_message) => ok_message,
                        Err(error_message) => error_message,
                    };
                    let _ = workspace.update(cx, |workspace, cx| {
                        workspace.show_status(message.into(), cx);
                        cx.notify();
                    });
                })
                .detach();
            }
            CompareEndpointSelection::Remote {
                tab_id,
                session_epoch,
                profile_id,
                connection_key,
                path,
                size,
            } => {
                let pending = PendingFilePreview {
                    tab_id,
                    session_epoch,
                    profile_id,
                    connection_key,
                    path,
                    size,
                };
                if size.unwrap_or(0) > PREVIEW_SIZE_WARN_THRESHOLD {
                    self.modal_inputs.large_preview_confirm = Some(pending);
                    window.focus(&self.modal_focus, cx);
                    cx.notify();
                    return;
                }
                self.start_file_preview(pending, cx);
            }
        }
    }

    pub(crate) fn confirm_large_preview(&mut self, cx: &mut Context<Self>) {
        let Some(mut pending) = self.modal_inputs.large_preview_confirm.take() else {
            return;
        };
        let Some(tab) = self.state.find_tab(pending.tab_id) else {
            self.show_status("Connect to the server before previewing files.".into(), cx);
            cx.notify();
            return;
        };
        let Some((live_epoch, live_profile_id)) = connected_transfer_session(tab) else {
            self.show_status("Connect to the server before previewing files.".into(), cx);
            cx.notify();
            return;
        };
        pending.session_epoch = live_epoch;
        pending.profile_id = live_profile_id;
        pending.connection_key = tab
            .remote()
            .and_then(|remote| remote.connection_key.as_deref().cloned());
        self.start_file_preview(pending, cx);
    }

    pub(crate) fn cancel_large_preview(&mut self, cx: &mut Context<Self>) {
        self.modal_inputs.large_preview_confirm = None;
        cx.notify();
    }

    fn start_file_preview(&mut self, pending: PendingFilePreview, cx: &mut Context<Self>) {
        let metadata_policy = cx.resources().config.config().metadata_policy.clone();
        let (request_id, cleanup_dir) = {
            let store = &mut cx.resources_mut().preview_sessions;
            let request_id = store.allocate_request_id();
            let cleanup_dir = store.request_dir(request_id);
            (request_id, cleanup_dir)
        };
        let destination = match append_local_name(&cleanup_dir, &pending.path) {
            Ok(destination) => destination,
            Err(message) => {
                self.show_status(message.into(), cx);
                cx.notify();
                return;
            }
        };
        cx.resources_mut().preview_sessions.register(
            request_id,
            pending.tab_id,
            cleanup_dir.clone(),
            destination.clone(),
        );
        let command = AppCommand::StartTransfer(macsftp_core::StartTransferCommand {
            tab_id: pending.tab_id,
            session_epoch: pending.session_epoch,
            profile_id: pending.profile_id,
            remote_connection_key: pending.connection_key,
            destination_remote: None,
            direction: TransferDirection::Download,
            sources: vec![TransferEndpoint::Remote(pending.path)],
            destination: TransferEndpoint::Local(destination),
            metadata_policy,
            conflict_policy: Default::default(),
            exclude_patterns: Vec::new(),
        });
        if !self.send_command(command, cx) {
            if let Some(dir) = cx
                .resources_mut()
                .preview_sessions
                .cancel_request(request_id)
            {
                crate::event_coordinator::cleanup_preview_dir_in_background(request_id, dir, cx);
            }
            self.show_status("Could not start Quick Look download. Try again.".into(), cx);
            cx.notify();
            return;
        }
        self.show_status("Preparing preview…".into(), cx);
        cx.notify();
    }

    pub(crate) fn render_large_preview_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let open = self.modal_inputs.large_preview_confirm.is_some();
        let fade = OverlayFade::sample("large-preview", open, window, cx);
        let size = self.modal_inputs.large_preview_confirm.as_ref()?.size;
        let theme = cx.theme().clone();
        let body = match size {
            Some(size) => format!(
                "This is a large file ({}). Download a temporary copy for Quick Look?",
                format_size(Some(size))
            ),
            None => "This is a large file. Download a temporary copy for Quick Look?".to_string(),
        };

        let card = native_modal_card(&theme, 300.0)
            .items_center()
            .key_context("LargePreviewConfirmModal")
            .track_focus(&self.modal_focus)
            .on_key_down(cx.listener(|workspace, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter"
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.shift
                {
                    cx.stop_propagation();
                    workspace.confirm_large_preview(cx);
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
                    .child("Preview Large File?"),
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
                            "large-preview-cancel",
                            "Cancel",
                            NativeModalButtonRole::Secondary,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.cancel_large_preview(cx);
                                workspace.restore_focus_after_modal(window, cx);
                            },
                        )),
                    )
                    .child(
                        native_modal_button(
                            "large-preview-confirm",
                            "Preview",
                            NativeModalButtonRole::Primary,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.confirm_large_preview(cx);
                                workspace.restore_focus_after_modal(window, cx);
                            },
                        )),
                    ),
            );

        Some(
            crate::workspace::modals::modal_scrim("large-preview-scrim", &theme, fade.opacity())
                .child(card)
                .into_any_element(),
        )
    }

    pub(crate) fn selected_fs_entries(&self, slot: PaneSlot) -> Vec<FsEntryRef> {
        let Some(tab) = self.active_tab(slot) else {
            return Vec::new();
        };
        let selected = &tab.selection.selected_paths;
        match &tab.target {
            PaneTarget::Empty => Vec::new(),
            PaneTarget::Local(local) => local
                .entries
                .iter()
                .filter(|entry| selected.contains(&EntryPath::Local(entry.path.clone())))
                .map(|entry| FsEntryRef {
                    path: FsPath::Local(entry.path.clone()),
                    is_dir: entry.kind == FileKind::Directory,
                })
                .collect(),
            PaneTarget::Remote(remote) => remote
                .pane
                .entries
                .iter()
                .filter(|entry| selected.contains(&EntryPath::Remote(entry.path.clone())))
                .map(|entry| FsEntryRef {
                    path: FsPath::Remote(entry.path.clone()),
                    is_dir: entry.kind == FileKind::Directory,
                })
                .collect(),
        }
    }

    pub(crate) fn fs_scope_for_tab(&self, tab_id: TabId) -> Option<FsScope> {
        let tab = self.state.find_tab(tab_id)?;
        match &tab.target {
            PaneTarget::Empty => None,
            PaneTarget::Local(_) => Some(FsScope::Local {
                tab_id: tab.id,
                read_epoch: tab.local_read_epoch,
            }),
            PaneTarget::Remote(remote) => match remote.connection {
                ConnectionState::Connected { session_epoch, .. } => Some(FsScope::Remote {
                    tab_id: tab.id,
                    session_epoch,
                }),
                _ => None,
            },
        }
    }

    pub(crate) fn fs_scope_for_slot(&self, slot: PaneSlot) -> Option<FsScope> {
        let tab_id = self.state.pane(slot).active_tab_id()?;
        self.fs_scope_for_tab(tab_id)
    }

    pub(crate) fn request_delete_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let slot = self.state.focused_slot;
        let entries = self.selected_fs_entries(slot);
        if entries.is_empty() {
            self.show_status("Select files or folders to delete.".into(), cx);
            cx.notify();
            return;
        }
        let Some(scope) = self.fs_scope_for_slot(slot) else {
            self.show_status("Connect to the server before deleting files.".into(), cx);
            cx.notify();
            return;
        };
        if cx.resources().config.config().confirm_delete {
            self.modal_inputs.delete_confirm = Some(DeleteConfirmState {
                scope,
                entries,
                dont_ask_again: false,
            });
            window.focus(&self.modal_focus, cx);
            cx.notify();
        } else {
            self.dispatch_fs(
                FsCommand {
                    scope,
                    op: FsOp::Delete { entries },
                },
                window,
                cx,
            );
        }
    }

    pub(crate) fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.modal_inputs.delete_confirm.take() else {
            return;
        };
        if state.dont_ask_again {
            let result = cx.resources_mut().config.set_confirm_delete(false);
            self.finish_config_change(result, "confirm_delete", cx);
        }
        self.dispatch_fs(
            FsCommand {
                scope: state.scope,
                op: FsOp::Delete {
                    entries: state.entries,
                },
            },
            window,
            cx,
        );
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn cancel_delete_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.modal_inputs.delete_confirm = None;
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn open_chmod_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let slot = self.state.focused_slot;
        let Some(tab) = self.active_tab(slot) else {
            return;
        };
        let Some(scope) = self.fs_scope_for_slot(slot) else {
            self.show_status(
                "Connect to the server before changing permissions.".into(),
                cx,
            );
            cx.notify();
            return;
        };

        let selected = &tab.selection.selected_paths;
        let mut entries = Vec::new();
        let mut known_modes: Vec<u32> = Vec::new();
        let mut has_symlink = false;
        match &tab.target {
            PaneTarget::Empty => {}
            PaneTarget::Local(local) => {
                for entry in &local.entries {
                    if selected.contains(&EntryPath::Local(entry.path.clone())) {
                        if entry.kind == FileKind::Symlink {
                            has_symlink = true;
                        }
                        if let Some(perm) = entry.permissions {
                            known_modes.push(normalize_permission_bits(perm));
                        }
                        entries.push(FsEntryRef {
                            path: FsPath::Local(entry.path.clone()),
                            is_dir: entry.kind == FileKind::Directory,
                        });
                    }
                }
            }
            PaneTarget::Remote(remote) => {
                for entry in &remote.pane.entries {
                    if selected.contains(&EntryPath::Remote(entry.path.clone())) {
                        if entry.kind == FileKind::Symlink {
                            has_symlink = true;
                        }
                        if let Some(perm) = entry.permissions {
                            known_modes.push(normalize_permission_bits(perm));
                        }
                        entries.push(FsEntryRef {
                            path: FsPath::Remote(entry.path.clone()),
                            is_dir: entry.kind == FileKind::Directory,
                        });
                    }
                }
            }
        }

        if entries.is_empty() {
            self.show_status("Select files or folders to change permissions.".into(), cx);
            cx.notify();
            return;
        }
        if has_symlink {
            self.show_status(
                "Symbolic link permissions cannot be changed directly.".into(),
                cx,
            );
            cx.notify();
            return;
        }

        let has_directories = entries.iter().any(|entry| entry.is_dir);
        let initial_mode = if known_modes.len() == entries.len()
            && known_modes
                .first()
                .is_some_and(|first| known_modes.iter().all(|mode| mode == first))
        {
            known_modes[0]
        } else if entries.iter().all(|entry| entry.is_dir) {
            0o755
        } else {
            0o644
        };

        let title: SharedString = if entries.len() == 1 {
            let name = Path::new(entries[0].path.as_str())
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| entries[0].path.as_str().to_string());
            format!("Permissions for \u{201C}{name}\u{201D}").into()
        } else {
            format!("Permissions for {} items", entries.len()).into()
        };

        let mut octal_input = InputState::new();
        octal_input.set_value(format_octal_permissions(initial_mode));
        self.text_inputs.remove(&TextInputTarget::ChmodOctal);
        self.modal_inputs.chmod_modal = Some(ChmodModalState {
            scope,
            entries,
            title,
            mode: initial_mode,
            octal_input,
            recursive: false,
            has_directories,
            error: None,
        });
        window.focus(&self.modal_focus, cx);
        cx.notify();
    }

    pub(crate) fn toggle_chmod_bit(&mut self, bit: u32, cx: &mut Context<Self>) {
        let Some(state) = self.modal_inputs.chmod_modal.as_mut() else {
            return;
        };
        state.mode = normalize_permission_bits(state.mode ^ bit);
        state
            .octal_input
            .set_value(format_octal_permissions(state.mode));
        state.error = None;
        cx.notify();
    }

    pub(crate) fn update_chmod_octal_input(&mut self, value: String) {
        let Some(state) = self.modal_inputs.chmod_modal.as_mut() else {
            return;
        };
        state.octal_input.set_value(value.clone());
        match parse_octal_permissions(&value) {
            Ok(mode) => {
                state.mode = mode;
                state.error = None;
            }
            Err(message) => {
                state.error = Some(message.into());
            }
        }
    }

    pub(crate) fn toggle_chmod_recursive(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = self.modal_inputs.chmod_modal.as_mut()
            && state.has_directories
        {
            state.recursive = !state.recursive;
            cx.notify();
        }
    }

    pub(crate) fn submit_chmod_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parsed = {
            let Some(state) = self.modal_inputs.chmod_modal.as_mut() else {
                return;
            };
            match parse_octal_permissions(state.octal_input.value()) {
                Ok(mode) => {
                    state.mode = mode;
                    state.error = None;
                    Ok(mode)
                }
                Err(message) => {
                    state.error = Some(message.into());
                    Err(())
                }
            }
        };
        let Ok(mode) = parsed else {
            cx.notify();
            return;
        };
        let Some(state) = self.modal_inputs.chmod_modal.take() else {
            return;
        };
        self.text_inputs.remove(&TextInputTarget::ChmodOctal);
        self.dispatch_fs(
            FsCommand {
                scope: state.scope,
                op: FsOp::SetPermissions {
                    entries: state.entries,
                    mode,
                    recursive: state.recursive && state.has_directories,
                },
            },
            window,
            cx,
        );
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn cancel_chmod_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.modal_inputs.chmod_modal = None;
        self.text_inputs.remove(&TextInputTarget::ChmodOctal);
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn render_chmod_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let open = self.modal_inputs.chmod_modal.is_some();
        let fade = OverlayFade::sample("chmod-modal", open, window, cx);
        let state = self.modal_inputs.chmod_modal.as_ref()?;
        let theme = cx.theme().clone();
        let symbolic = format_symbolic_permissions(state.mode);
        let octal_preview = format_octal_permissions(state.mode);
        let can_apply = state.error.is_none();

        let bit_rows = [
            (
                "Owner",
                [
                    (0o400_u32, "R", "Read"),
                    (0o200_u32, "W", "Write"),
                    (0o100_u32, "X", "Execute"),
                ],
            ),
            (
                "Group",
                [
                    (0o040_u32, "R", "Read"),
                    (0o020_u32, "W", "Write"),
                    (0o010_u32, "X", "Execute"),
                ],
            ),
            (
                "Others",
                [
                    (0o004_u32, "R", "Read"),
                    (0o002_u32, "W", "Write"),
                    (0o001_u32, "X", "Execute"),
                ],
            ),
        ];

        let mut matrix = div()
            .mt(px(12.0))
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(10.0))
            .rounded(px(6.0))
            .bg(theme.colors.surface)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .child(div().w(px(72.0)))
                    .child(
                        div()
                            .flex_1()
                            .text_center()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .child("Read"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_center()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .child("Write"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_center()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .child("Execute"),
                    ),
            );

        for (row_label, bits) in bit_rows {
            let mut row = div().w_full().flex().items_center().child(
                div()
                    .w(px(72.0))
                    .text_role(&theme, theme.typography.body)
                    .text_color(theme.colors.text)
                    .child(row_label),
            );
            for (bit, short, perm_label) in bits {
                let checked = state.mode & bit != 0;
                let id: SharedString = format!("chmod-bit-{bit:03o}").into();
                let bit_tooltip = format!("{row_label} {perm_label} ({bit:03o})");
                row = row.child(
                    div().flex_1().flex().justify_center().child(
                        div()
                            .id(id)
                            .w(px(28.0))
                            .h(px(22.0))
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(if checked {
                                theme.colors.accent
                            } else {
                                theme.colors.border
                            })
                            .bg(if checked {
                                theme.colors.accent
                            } else {
                                theme.colors.elevated_surface
                            })
                            .when(!checked, |btn| {
                                btn.hover(|style| {
                                    style
                                        .bg(theme.colors.element_hover)
                                        .text_color(theme.colors.text)
                                })
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .tooltip(text_tooltip(bit_tooltip))
                            .text_role(&theme, theme.typography.label)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if checked {
                                theme.colors.switch_knob
                            } else {
                                theme.colors.text_muted
                            })
                            .on_click(cx.listener(move |workspace, _event, _window, cx| {
                                workspace.toggle_chmod_bit(bit, cx);
                            }))
                            .child(short),
                    ),
                );
            }
            matrix = matrix.child(row);
        }

        let octal_row = div()
            .mt(px(12.0))
            .w_full()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(
                div()
                    .text_role(&theme, theme.typography.body)
                    .text_color(theme.colors.text)
                    .child("Octal"),
            )
            .child(div().w(px(84.0)).child(self.render_text_input(
                TextInputTarget::ChmodOctal,
                "chmod-octal-input",
                cx,
            )))
            .child(
                div()
                    .flex_1()
                    .text_right()
                    .font_family(theme.fonts.mono_family.clone())
                    .text_role(&theme, theme.typography.secondary)
                    .text_color(theme.colors.text_muted)
                    .child(format!("{symbolic} ({octal_preview})")),
            );

        let mut card = native_modal_card(&theme, 336.0)
            .key_context("ChmodModal")
            .track_focus(&self.modal_focus)
            .on_key_down(cx.listener(|workspace, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    workspace.cancel_chmod_modal(window, cx);
                } else if event.keystroke.key == "enter"
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.shift
                {
                    cx.stop_propagation();
                    workspace.submit_chmod_modal(window, cx);
                }
            }))
            .child(
                div()
                    .w_full()
                    .truncate()
                    .text_role(&theme, theme.typography.title)
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.colors.text)
                    .child(state.title.clone()),
            )
            .child(matrix)
            .child(octal_row);

        if let Some(error) = &state.error {
            card = card.child(
                div()
                    .mt(px(6.0))
                    .w_full()
                    .text_role(&theme, theme.typography.label)
                    .text_color(theme.colors.error)
                    .child(error.clone()),
            );
        }

        if state.has_directories {
            let recursive = state.recursive;
            card = card.child(
                div()
                    .id("chmod-recursive-toggle")
                    .mt(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .cursor_pointer()
                    .on_click(cx.listener(|workspace, _event, _window, cx| {
                        workspace.toggle_chmod_recursive(cx);
                    }))
                    .child(
                        div()
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded(px(3.0))
                            .border_1()
                            .border_color(if recursive {
                                theme.colors.accent
                            } else {
                                theme.colors.border
                            })
                            .bg(if recursive {
                                theme.colors.accent
                            } else {
                                theme.colors.surface
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.switch_knob)
                            .child(if recursive { "✓" } else { "" }),
                    )
                    .child(
                        div()
                            .text_role(&theme, theme.typography.secondary)
                            .text_color(theme.colors.text)
                            .child("Apply recursively to enclosed items"),
                    ),
            );
        }

        let apply_button = native_modal_button(
            "chmod-apply",
            "Apply",
            NativeModalButtonRole::Primary,
            &theme,
        )
        .flex_1()
        .min_w_0()
        .opacity(if can_apply { 1.0 } else { 0.45 })
        .on_click(cx.listener(move |workspace, _event, window, cx| {
            if can_apply {
                workspace.submit_chmod_modal(window, cx);
            }
        }));

        card = card.child(
            div()
                .mt(px(18.0))
                .w_full()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    native_modal_button(
                        "chmod-cancel",
                        "Cancel",
                        NativeModalButtonRole::Secondary,
                        &theme,
                    )
                    .flex_1()
                    .min_w_0()
                    .on_click(cx.listener(|workspace, _event, window, cx| {
                        workspace.cancel_chmod_modal(window, cx);
                    })),
                )
                .child(apply_button),
        );

        Some(
            crate::workspace::modals::modal_scrim("chmod-modal-scrim", &theme, fade.opacity())
                .child(card)
                .into_any_element(),
        )
    }

    pub(crate) fn begin_rename_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let slot = self.state.focused_slot;
        let Some(tab) = self.active_tab(slot) else {
            return;
        };
        let target_tab_id = tab.id;
        let is_remote = tab.remote().is_some();
        let mut entries = self.selected_fs_entries(slot);
        if entries.len() != 1 {
            self.show_status("Select one file or folder to rename.".into(), cx);
            cx.notify();
            return;
        }
        if is_remote && self.fs_scope_for_tab(target_tab_id).is_none() {
            self.show_status("Connect to the server before renaming files.".into(), cx);
            cx.notify();
            return;
        }
        let entry = entries.remove(0);
        let name = Path::new(entry.path.as_str())
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.text_inputs.remove(&TextInputTarget::InlineEdit);
        self.modal_inputs.inline_edit = Some(InlineEditState {
            target_tab_id,
            slot,
            kind: InlineEditKind::Rename { entry },
            input: InputState::with_value(name),
            error: None,
        });
        window.focus(self.pane_focus(slot), cx);
        cx.notify();
    }

    pub(crate) fn begin_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let slot = self.state.focused_slot;
        let Some(tab) = self.active_tab(slot) else {
            return;
        };
        let target_tab_id = tab.id;
        let parent = match &tab.target {
            PaneTarget::Empty => None,
            PaneTarget::Local(local) => local.path.clone().map(FsPath::Local),
            PaneTarget::Remote(remote) => {
                if self.fs_scope_for_tab(target_tab_id).is_none() {
                    self.status_message =
                        Some("Connect to the server before creating a folder.".into());
                    cx.notify();
                    return;
                }
                remote.pane.path.clone().map(FsPath::Remote)
            }
        };
        let Some(parent) = parent else {
            self.show_status("No folder is open.".into(), cx);
            cx.notify();
            return;
        };
        self.text_inputs.remove(&TextInputTarget::InlineEdit);
        self.modal_inputs.inline_edit = Some(InlineEditState {
            target_tab_id,
            slot,
            kind: InlineEditKind::NewFolder { parent },
            input: InputState::with_value("Untitled Folder"),
            error: None,
        });
        window.focus(self.pane_focus(slot), cx);
        cx.notify();
    }

    pub(crate) fn cancel_inline_edit(&mut self, cx: &mut Context<Self>) {
        self.modal_inputs.inline_edit = None;
        cx.notify();
    }

    pub(crate) fn submit_inline_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.modal_inputs.inline_edit.clone() else {
            return;
        };
        let Some(target_tab) = self.state.find_tab(edit.target_tab_id) else {
            self.modal_inputs.inline_edit = None;
            self.text_inputs.remove(&TextInputTarget::InlineEdit);
            self.show_status("The target tab was closed.".into(), cx);
            self.restore_focus_after_modal(window, cx);
            cx.notify();
            return;
        };
        let name = edit.input.value().trim().to_string();
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\0')
        {
            if let Some(edit) = &mut self.modal_inputs.inline_edit {
                edit.error = Some("Enter a name without slashes.".into());
            }
            cx.notify();
            return;
        }
        if name.chars().any(is_bidi_or_control) {
            if let Some(edit) = &mut self.modal_inputs.inline_edit {
                edit.error = Some("The name contains invalid control characters.".into());
            }
            cx.notify();
            return;
        }
        let collision = match &target_tab.target {
            PaneTarget::Empty => false,
            PaneTarget::Local(local) => local.entries.iter().any(|e| e.name == name),
            PaneTarget::Remote(remote) => remote.pane.entries.iter().any(|e| e.name == name),
        };
        if collision {
            if let Some(edit) = &mut self.modal_inputs.inline_edit {
                edit.error = Some("A file or folder with this name already exists.".into());
            }
            cx.notify();
            return;
        }
        let Some(scope) = self.fs_scope_for_tab(edit.target_tab_id) else {
            self.show_status("Not Connected".into(), cx);
            cx.notify();
            return;
        };
        let op = match edit.kind {
            InlineEditKind::Rename { entry } => {
                let parent = match entry.path.parent() {
                    Some(parent) => parent,
                    None => {
                        if let Some(edit) = &mut self.modal_inputs.inline_edit {
                            edit.error = Some("The top-level folder can’t be renamed.".into());
                        }
                        cx.notify();
                        return;
                    }
                };
                FsOp::Rename {
                    from: entry.path,
                    to: parent.join(&name),
                }
            }
            InlineEditKind::NewFolder { parent } => FsOp::CreateDirectory { parent, name },
        };
        self.modal_inputs.inline_edit = None;
        self.dispatch_fs(FsCommand { scope, op }, window, cx);
        self.restore_focus_after_modal(window, cx);
    }

    pub(crate) fn handle_inline_edit_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.modal_inputs.inline_edit.is_none() {
            return;
        }
        let keystroke = &event.keystroke;
        if keystroke.key == "escape" && !keystroke.modifiers.modified() {
            cx.stop_propagation();
            self.cancel_inline_edit(cx);
            self.restore_focus_after_modal(window, cx);
            return;
        }
        if keystroke.key == "enter" && !keystroke.modifiers.modified() {
            cx.stop_propagation();
            self.submit_inline_edit(window, cx);
        }
    }

    /// Execute a create/rename/delete. Local filesystem work runs on GPUI's
    /// background executor; remote work is forwarded to the Tokio actor.
    pub(crate) fn dispatch_fs(
        &mut self,
        command: FsCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command.scope {
            FsScope::Local { tab_id, read_epoch } => {
                self.execute_local_fs(tab_id, read_epoch, command.op, window, cx)
            }
            FsScope::Remote { .. } => {
                if !self.send_command(AppCommand::Fs(command), cx) {
                    return;
                }
                self.show_status("Working…".into(), cx);
                cx.notify();
            }
        }
    }

    fn execute_local_fs(
        &mut self,
        tab_id: TabId,
        read_epoch: u64,
        op: FsOp,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let refresh_path = match op.refresh_path() {
            Some(FsPath::Local(path)) => Some(path),
            _ => None,
        };
        let origin_window_id = self.window_session_id;
        self.show_status("Working…".into(), cx);
        cx.notify();
        let operation_task = cx
            .background_executor()
            .spawn(async move { execute_local_fs_operation(&op) });
        cx.spawn(async move |workspace, cx| {
            let result = operation_task.await;
            let mut sync_other_windows_path: Option<LocalPath> = None;
            let _ = workspace.update(cx, |workspace, cx| match result {
                Ok(()) => {
                    if let Some(path) = refresh_path {
                        if workspace
                            .state
                            .find_tab(tab_id)
                            .is_some_and(|tab| tab.accepts_local_epoch(read_epoch))
                        {
                            workspace.request_local_directory(tab_id, path.clone(), cx);
                        }
                        // Reload every sibling local tab in this window showing `path`
                        // while preserving its selection and scroll position.
                        let sibling_tabs: Vec<TabId> = workspace
                            .state
                            .all_tabs()
                            .filter(|tab| {
                                tab.id != tab_id
                                    && tab
                                        .local()
                                        .is_some_and(|local| local.path.as_ref() == Some(&path))
                            })
                            .map(|tab| tab.id)
                            .collect();
                        for sibling_id in sibling_tabs {
                            workspace.reload_local_directory(sibling_id, path.clone(), cx);
                        }
                        sync_other_windows_path = Some(path);
                    } else {
                        workspace.status_message = None;
                        cx.notify();
                    }
                }
                Err(failure) => {
                    if workspace
                        .state
                        .find_tab(tab_id)
                        .is_some_and(|tab| tab.accepts_local_epoch(read_epoch))
                    {
                        workspace.report_local_fs_failure(tab_id, failure, cx);
                    }
                }
            });
            // Sync matching local tabs in all other open windows without
            // re-entering this window's entity borrow.
            if let Some(path) = sync_other_windows_path {
                cx.update(|cx| {
                    for window in crate::event_coordinator::workspace_windows(cx) {
                        let is_other_window = window
                            .read(cx)
                            .is_ok_and(|ws| ws.window_session_id != origin_window_id);
                        if !is_other_window {
                            continue;
                        }
                        let path = path.clone();
                        let _closed = window.update(cx, |other_workspace, _window, cx| {
                            other_workspace.reload_local_tabs_showing(&path, cx);
                        });
                    }
                });
            }
        })
        .detach();
    }

    fn report_local_fs_failure(
        &mut self,
        _tab_id: TabId,
        failure: UserFacingError,
        cx: &mut Context<Self>,
    ) {
        // Keep the listing visible; reports via status bar only.
        self.show_status(format!("{}: {}", failure.title, failure.message).into(), cx);
        cx.notify();
    }

    pub(crate) fn reveal_local_selection(&mut self, cx: &mut Context<Self>) {
        let slot = self.state.focused_slot;
        let is_local = self
            .active_tab(slot)
            .is_some_and(|tab| tab.local().is_some());
        let entries = if is_local {
            self.selected_fs_entries(slot)
        } else {
            Vec::new()
        };
        let Some(entry) = entries.first() else {
            self.show_status("Select one file or folder to show in Finder.".into(), cx);
            cx.notify();
            return;
        };
        if let Some(path) = entry.path.as_local() {
            crate::workspace::reveal_local_path(cx, Path::new(path.as_str()));
        }
    }

    fn delete_confirm_location(&self, scope: &FsScope) -> DeleteLocation<'_> {
        match scope {
            FsScope::Local { .. } => DeleteLocation::Local,
            FsScope::Remote { tab_id, .. } => {
                let host = self.state.find_tab(*tab_id).and_then(|tab| {
                    let remote = tab.remote()?;
                    remote
                        .connection_settings
                        .as_deref()
                        .map(|settings| settings.host.as_str())
                        .filter(|host| !host.is_empty())
                        .or_else(|| {
                            remote
                                .restored_target
                                .as_deref()
                                .map(|target| target.host.as_str())
                                .filter(|host| !host.is_empty())
                        })
                        .or_else(|| {
                            let title = tab.title.as_str();
                            (!title.is_empty()).then_some(title)
                        })
                });
                DeleteLocation::Remote(host)
            }
        }
    }

    pub(crate) fn render_delete_confirm_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let open = self.modal_inputs.delete_confirm.is_some();
        let fade = OverlayFade::sample("delete-confirm", open, window, cx);
        let state = self.modal_inputs.delete_confirm.as_ref()?;
        let theme = cx.theme().clone();
        let presentation =
            delete_confirm_presentation(&state.entries, self.delete_confirm_location(&state.scope));

        let names = presentation.names.clone();
        let show_name_list = names.len() > 1;
        let card = native_modal_card(&theme, 360.0)
            .items_center()
            .key_context("DeleteConfirmModal")
            .track_focus(&self.modal_focus)
            .on_key_down(cx.listener(|workspace, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    workspace.cancel_delete_confirm(window, cx);
                } else if event.keystroke.key == "enter" && event.keystroke.modifiers.platform {
                    // cmd-enter confirms; bare enter stays on Cancel (default).
                    cx.stop_propagation();
                    workspace.confirm_delete(window, cx);
                }
            }))
            .child(
                icon(presentation.icon, theme.colors.text_muted)
                    .w(px(36.0))
                    .h(px(36.0)),
            )
            .child(
                div()
                    .mt(px(14.0))
                    .w_full()
                    .text_center()
                    .text_role(&theme, theme.typography.title)
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.colors.text)
                    .child(presentation.title),
            )
            .child(
                div()
                    .mt(px(6.0))
                    .w_full()
                    .text_center()
                    .text_role(&theme, theme.typography.body)
                    .text_color(theme.colors.text_muted)
                    .child(presentation.subtitle),
            )
            .when(show_name_list, |card| {
                card.child(
                    div()
                        .id("delete-confirm-names")
                        .debug_selector(|| "delete-confirm-names".into())
                        .mt(px(12.0))
                        .w_full()
                        .max_h(px(132.0))
                        .overflow_y_scroll()
                        .rounded(theme.sizes.button_radius)
                        .bg(theme.colors.surface)
                        .px(px(10.0))
                        .py(px(8.0))
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .children(names.into_iter().map(|name| {
                            div()
                                .w_full()
                                .text_role(&theme, theme.typography.secondary)
                                .text_color(theme.colors.text)
                                .child(name)
                        })),
                )
            })
            .child(
                div()
                    .mt(px(20.0))
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        native_modal_button(
                            "delete-cancel",
                            "Cancel",
                            NativeModalButtonRole::Secondary,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.cancel_delete_confirm(window, cx);
                            },
                        )),
                    )
                    .child(
                        native_modal_button(
                            "delete-confirm",
                            "Delete",
                            NativeModalButtonRole::Destructive,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.confirm_delete(window, cx);
                            },
                        )),
                    ),
            );

        Some(
            div()
                .id("delete-confirm-scrim")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .bg(theme.scrim())
                .opacity(fade.opacity())
                .child(card)
                .into_any_element(),
        )
    }
}

fn execute_local_fs_operation(op: &FsOp) -> Result<(), UserFacingError> {
    match op {
        FsOp::Delete { entries } => {
            for entry in entries {
                let Some(path) = entry.path.as_local() else {
                    return Err(UserFacingError::new(
                        macsftp_core::ErrorCode::Unknown,
                        "Invalid local path",
                        "Delete paths must be local.",
                    ));
                };
                let std_path = std::path::Path::new(path.as_str());
                if path.as_str().is_empty()
                    || path.as_str() == "/"
                    || path.as_str() == "."
                    || path.as_str() == ".."
                    || std_path.parent().is_none()
                {
                    return Err(UserFacingError::new(
                        macsftp_core::ErrorCode::Unknown,
                        "Invalid Path",
                        "The root directory cannot be deleted.",
                    ));
                }
                delete_entry(path, entry.is_dir)
                    .map_err(|error| local_fs_error("The item couldn’t be deleted.", &error))?;
            }
            Ok(())
        }
        FsOp::Rename { from, to } => {
            let (Some(from), Some(to)) = (from.as_local(), to.as_local()) else {
                return Err(UserFacingError::new(
                    macsftp_core::ErrorCode::Unknown,
                    "Invalid local path",
                    "Rename paths must be local.",
                ));
            };
            let from_path = std::path::Path::new(from.as_str());
            let to_path = std::path::Path::new(to.as_str());
            if from.as_str().is_empty()
                || from.as_str() == "/"
                || from_path.parent().is_none()
                || to.as_str().is_empty()
                || to.as_str() == "/"
                || to_path.parent().is_none()
            {
                return Err(UserFacingError::new(
                    macsftp_core::ErrorCode::Unknown,
                    "Invalid Path",
                    "The root directory cannot be renamed.",
                ));
            }
            if to.as_str().contains('\0') || to.as_str().chars().any(is_bidi_or_control) {
                return Err(UserFacingError::new(
                    macsftp_core::ErrorCode::Unknown,
                    "Invalid name",
                    "The destination name is invalid or contains forbidden characters.",
                ));
            }
            rename_entry(from, to)
                .map_err(|error| local_fs_error("The item couldn’t be renamed.", &error))
        }
        FsOp::CreateDirectory { parent, name } => {
            let Some(parent) = parent.as_local() else {
                return Err(UserFacingError::new(
                    macsftp_core::ErrorCode::Unknown,
                    "Invalid local path",
                    "Create-folder parent must be local.",
                ));
            };
            if name.is_empty()
                || name == "."
                || name == ".."
                || name.contains('/')
                || name.contains('\0')
                || name.chars().any(is_bidi_or_control)
            {
                return Err(UserFacingError::new(
                    macsftp_core::ErrorCode::Unknown,
                    "Invalid folder name",
                    "The folder name is invalid or contains forbidden characters.",
                ));
            }
            create_directory(parent, name)
                .map(|_| ())
                .map_err(|error| local_fs_error("The folder couldn’t be created.", &error))
        }
        FsOp::SetPermissions {
            entries,
            mode,
            recursive,
        } => {
            for entry in entries {
                let Some(path) = entry.path.as_local() else {
                    return Err(UserFacingError::new(
                        macsftp_core::ErrorCode::Unknown,
                        "Invalid local path",
                        "Permission paths must be local.",
                    ));
                };
                set_permissions(path, *mode, *recursive && entry.is_dir)
                    .map_err(|error| local_fs_error("Permissions couldn’t be updated.", &error))?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod delete_confirm_presentation_tests {
    use macsftp_core::{FsEntryRef, FsPath, LocalPath, RemotePath};
    use macsftp_ui::IconName;

    use super::{DeleteLocation, delete_confirm_presentation};

    fn local_entry(path: &str, is_dir: bool) -> FsEntryRef {
        FsEntryRef {
            path: FsPath::Local(LocalPath::new(path)),
            is_dir,
        }
    }

    fn remote_entry(path: &str, is_dir: bool) -> FsEntryRef {
        FsEntryRef {
            path: FsPath::Remote(RemotePath::new(path)),
            is_dir,
        }
    }

    #[test]
    fn single_remote_file_uses_quoted_name_and_host_subtitle() {
        let presentation = delete_confirm_presentation(
            &[remote_entry("/GDmolRNA/results/fit_8vm8_R.pdb", false)],
            DeleteLocation::Remote(Some("10.68.247.110")),
        );

        assert_eq!(presentation.title, "Delete \u{201C}fit_8vm8_R.pdb\u{201D}?");
        assert_eq!(presentation.subtitle, "Permanent on 10.68.247.110.");
        assert_eq!(presentation.icon, IconName::File);
    }

    #[test]
    fn single_local_folder_uses_quoted_name_and_folder_icon() {
        let presentation = delete_confirm_presentation(
            &[local_entry("/tmp/project-assets", true)],
            DeleteLocation::Local,
        );

        assert_eq!(presentation.title, "Delete \u{201C}project-assets\u{201D}?");
        assert_eq!(presentation.subtitle, "Permanent on this Mac.");
        assert_eq!(presentation.icon, IconName::Folder);
    }

    #[test]
    fn mixed_selection_reports_item_count_and_file_icon() {
        let entries: Vec<FsEntryRef> = (0..10)
            .map(|index| local_entry(&format!("/tmp/item-{index}"), index < 2))
            .collect();
        let presentation = delete_confirm_presentation(&entries, DeleteLocation::Local);

        assert_eq!(presentation.title, "Delete 10 items?");
        assert_eq!(presentation.subtitle, "Permanent on this Mac.");
        assert_eq!(presentation.icon, IconName::File);
        assert_eq!(presentation.names.len(), 10);
        assert_eq!(presentation.names[0], "item-0");
        assert_eq!(presentation.names[9], "item-9");
    }

    #[test]
    fn local_fs_op_rejects_unsafe_names() {
        use super::execute_local_fs_operation;
        use macsftp_core::FsOp;

        let parent = FsPath::Local(LocalPath::new("/tmp"));
        let op = FsOp::CreateDirectory {
            parent: parent.clone(),
            name: "unsafe\u{202E}dir".to_string(),
        };
        assert!(execute_local_fs_operation(&op).is_err());

        let op = FsOp::CreateDirectory {
            parent: parent.clone(),
            name: "../escape".to_string(),
        };
        assert!(execute_local_fs_operation(&op).is_err());

        let op = FsOp::Rename {
            from: FsPath::Local(LocalPath::new("/tmp/old.txt")),
            to: FsPath::Local(LocalPath::new("/tmp/unsafe\u{202E}new.txt")),
        };
        assert!(execute_local_fs_operation(&op).is_err());

        let op = FsOp::Delete {
            entries: vec![macsftp_core::FsEntryRef {
                path: FsPath::Local(LocalPath::new("/")),
                is_dir: true,
            }],
        };
        assert!(execute_local_fs_operation(&op).is_err());

        let op = FsOp::Rename {
            from: FsPath::Local(LocalPath::new("/")),
            to: FsPath::Local(LocalPath::new("/tmp/renamed")),
        };
        assert!(execute_local_fs_operation(&op).is_err());
    }
}
