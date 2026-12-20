//! Recursive directory search modal (`⌘⇧F`) for both local and remote panes.
//!
//! Local searches run on GPUI's background executor via
//! `macsftp_platform::search_local_directory`. Remote searches stream hits from
//! an independent SFTP channel via `AppCommand::SearchRemoteDir` /
//! `WindowEvent::RemoteSearch*`. Selecting a hit navigates to the directory or
//! opens its parent folder and highlights the target entry.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::{
    Context, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    ScrollStrategy, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use macsftp_core::{
    AppCommand, DEFAULT_SEARCH_MAX_DEPTH, DEFAULT_SEARCH_MAX_DIRS, DEFAULT_SEARCH_MAX_RESULTS,
    DirectorySearchId, EntryPath, FileKind, FsPath, FsScope, HistoryOp, PaneTarget,
    RemoteEventScope, RemoteSearchBatch, RemoteSearchCompleted, RemoteSearchFailed,
    SearchRemoteDirCommand, TabId,
};
use macsftp_platform::{LocalDirectorySearchOptions, search_local_directory};
use macsftp_ui::{
    ActiveTheme, IconName, InputState, Scrollbar, ScrollbarState, TextRoleExt, format_size, icon,
    text_tooltip,
};

use crate::workspace::TextInputTarget;
use crate::workspace::Workspace;
use crate::workspace::modals::{NativeModalButtonRole, native_modal_button, native_modal_card};
use crate::workspace::overlay::OverlayFade;

/// Unified display row for both local and remote search results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirectorySearchHit {
    pub(crate) name: String,
    pub(crate) path: EntryPath,
    pub(crate) kind: FileKind,
    pub(crate) size: Option<u64>,
    pub(crate) relative_parent: String,
    pub(crate) is_hidden: bool,
}

/// View-local recursive directory search modal state bound to one tab.
pub(crate) struct DirectorySearchModalState {
    pub(crate) scope: FsScope,
    pub(crate) root: FsPath,
    pub(crate) query: InputState,
    pub(crate) case_sensitive: bool,
    pub(crate) include_hidden: bool,
    pub(crate) active_search_id: Option<DirectorySearchId>,
    pub(crate) local_cancel: Option<Arc<AtomicBool>>,
    pub(crate) searching: bool,
    pub(crate) hits: Vec<DirectorySearchHit>,
    pub(crate) selected: usize,
    pub(crate) scanned_dirs: usize,
    pub(crate) skipped_dirs: usize,
    pub(crate) truncated: bool,
    pub(crate) error: Option<SharedString>,
    pub(crate) results_scroll: gpui_kit::ScrollHandle,
    pub(crate) results_scrollbar: ScrollbarState,
}

impl Workspace {
    pub(crate) fn open_directory_search_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let slot = self.state.focused_slot;
        let Some(tab) = self.active_tab(slot) else {
            return;
        };
        let include_hidden = tab.show_hidden;
        let root = match &tab.target {
            PaneTarget::Empty => {
                self.show_status("Open a local or server folder before searching.".into(), cx);
                cx.notify();
                return;
            }
            PaneTarget::Local(local) => match local.path.clone() {
                Some(path) => FsPath::Local(path),
                None => {
                    self.show_status("Open a local folder before searching.".into(), cx);
                    cx.notify();
                    return;
                }
            },
            PaneTarget::Remote(remote) => match remote.pane.path.clone() {
                Some(path) => FsPath::Remote(path),
                None => {
                    self.show_status("Connect to the server before searching folders.".into(), cx);
                    cx.notify();
                    return;
                }
            },
        };
        let Some(scope) = self.fs_scope_for_slot(slot) else {
            self.show_status("Connect to the server before searching folders.".into(), cx);
            cx.notify();
            return;
        };

        self.abort_in_flight_directory_search(cx);
        self.text_inputs
            .remove(&TextInputTarget::DirectorySearchQuery);
        self.modal_inputs.directory_search = Some(DirectorySearchModalState {
            scope,
            root,
            query: InputState::new(),
            case_sensitive: false,
            include_hidden,
            active_search_id: None,
            local_cancel: None,
            searching: false,
            hits: Vec::new(),
            selected: 0,
            scanned_dirs: 0,
            skipped_dirs: 0,
            truncated: false,
            error: None,
            results_scroll: gpui_kit::ScrollHandle::new(),
            results_scrollbar: ScrollbarState::new(),
        });
        window.focus(&self.modal_focus, cx);
        cx.notify();
    }

    pub(crate) fn update_directory_search_query(&mut self, value: String) {
        if let Some(state) = self.modal_inputs.directory_search.as_mut() {
            state.query.set_value(value);
            state.error = None;
        }
    }

    pub(crate) fn toggle_directory_search_case_sensitive(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = self.modal_inputs.directory_search.as_mut() {
            state.case_sensitive = !state.case_sensitive;
            cx.notify();
        }
    }

    pub(crate) fn toggle_directory_search_include_hidden(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = self.modal_inputs.directory_search.as_mut() {
            state.include_hidden = !state.include_hidden;
            cx.notify();
        }
    }

    pub(crate) fn start_directory_search(&mut self, cx: &mut Context<Self>) {
        let Some((scope, root, pattern, case_sensitive, include_hidden)) =
            self.modal_inputs.directory_search.as_ref().map(|state| {
                (
                    state.scope.clone(),
                    state.root.clone(),
                    state.query.value().trim().to_string(),
                    state.case_sensitive,
                    state.include_hidden,
                )
            })
        else {
            return;
        };

        if pattern.is_empty() {
            if let Some(state) = self.modal_inputs.directory_search.as_mut() {
                state.error = Some("Enter a file name or wildcard pattern (e.g. *.log).".into());
            }
            cx.notify();
            return;
        }

        self.abort_in_flight_directory_search(cx);
        let search_id = DirectorySearchId(self.next_search_id);
        self.next_search_id = self.next_search_id.saturating_add(1);

        if let Some(state) = self.modal_inputs.directory_search.as_mut() {
            state.active_search_id = Some(search_id);
            state.searching = true;
            state.hits.clear();
            state.selected = 0;
            state.scanned_dirs = 0;
            state.skipped_dirs = 0;
            state.truncated = false;
            state.error = None;
            state.results_scroll = gpui_kit::ScrollHandle::new();
            state.results_scrollbar = ScrollbarState::new();
        }

        match (scope, root) {
            (FsScope::Local { .. }, FsPath::Local(root_path)) => {
                let cancel = Arc::new(AtomicBool::new(false));
                if let Some(state) = self.modal_inputs.directory_search.as_mut() {
                    state.local_cancel = Some(cancel.clone());
                }
                let options = LocalDirectorySearchOptions {
                    root: root_path,
                    pattern,
                    case_sensitive,
                    include_hidden,
                    max_depth: DEFAULT_SEARCH_MAX_DEPTH,
                    max_results: DEFAULT_SEARCH_MAX_RESULTS,
                    max_dirs: DEFAULT_SEARCH_MAX_DIRS,
                };
                let task = cx
                    .background_executor()
                    .spawn(async move { search_local_directory(&options, &cancel) });
                cx.spawn(async move |workspace, cx| {
                    let result = task.await;
                    let _ = workspace.update(cx, |workspace, cx| {
                        let Some(state) = workspace.modal_inputs.directory_search.as_mut() else {
                            return;
                        };
                        if state.active_search_id != Some(search_id) {
                            return;
                        }
                        state.searching = false;
                        state.local_cancel = None;
                        match result {
                            Ok(summary) if summary.cancelled => {}
                            Ok(summary) => {
                                state.hits = summary
                                    .hits
                                    .into_iter()
                                    .map(|hit| DirectorySearchHit {
                                        name: hit.entry.name,
                                        path: EntryPath::Local(hit.entry.path),
                                        kind: hit.entry.kind,
                                        size: hit.entry.size,
                                        relative_parent: hit.relative_parent,
                                        is_hidden: hit.entry.is_hidden,
                                    })
                                    .collect();
                                state.scanned_dirs = summary.scanned_dirs;
                                state.skipped_dirs = summary.skipped_dirs;
                                state.truncated = summary.truncated;
                                state.selected = 0;
                            }
                            Err(error) => {
                                state.error =
                                    Some(format!("Folder couldn’t be searched: {error}").into());
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            (
                FsScope::Remote {
                    tab_id,
                    session_epoch,
                },
                FsPath::Remote(root_path),
            ) => {
                let command = AppCommand::SearchRemoteDir(SearchRemoteDirCommand {
                    tab_id,
                    session_epoch,
                    search_id,
                    root: root_path,
                    pattern,
                    case_sensitive,
                    include_hidden,
                    max_depth: DEFAULT_SEARCH_MAX_DEPTH,
                    max_results: DEFAULT_SEARCH_MAX_RESULTS,
                    max_dirs: DEFAULT_SEARCH_MAX_DIRS,
                });
                if !self.send_command(command, cx)
                    && let Some(state) = self.modal_inputs.directory_search.as_mut()
                {
                    state.searching = false;
                    state.error = Some("Could not start server search. Try again.".into());
                }
            }
            _ => {
                if let Some(state) = self.modal_inputs.directory_search.as_mut() {
                    state.searching = false;
                    state.error = Some("Invalid folder scope for search.".into());
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn abort_in_flight_directory_search(&mut self, cx: &mut Context<Self>) {
        let cancel_remote = {
            let Some(state) = self.modal_inputs.directory_search.as_mut() else {
                return;
            };
            if let Some(flag) = state.local_cancel.take() {
                flag.store(true, Ordering::Relaxed);
            }
            let was_searching = state.searching;
            state.searching = false;
            match (&state.scope, state.active_search_id) {
                (FsScope::Remote { tab_id, .. }, Some(search_id)) if was_searching => {
                    Some((*tab_id, search_id))
                }
                _ => None,
            }
        };
        if let Some((tab_id, search_id)) = cancel_remote {
            let _ = self.send_command(AppCommand::CancelRemoteSearch { tab_id, search_id }, cx);
        }
    }

    pub(crate) fn cancel_directory_search_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.abort_in_flight_directory_search(cx);
        self.modal_inputs.directory_search = None;
        self.text_inputs
            .remove(&TextInputTarget::DirectorySearchQuery);
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn handle_remote_search_batch(
        &mut self,
        scope: &RemoteEventScope,
        batch: RemoteSearchBatch,
    ) {
        let Some(state) = self.modal_inputs.directory_search.as_mut() else {
            return;
        };
        if state.scope.tab_id() != scope.tab_id || state.active_search_id != Some(batch.search_id) {
            return;
        }
        state.scanned_dirs = batch.scanned_dirs;
        state.skipped_dirs = batch.skipped_dirs;
        for hit in batch.hits {
            let is_hidden = hit.entry.name.starts_with('.');
            state.hits.push(DirectorySearchHit {
                name: hit.entry.name,
                path: EntryPath::Remote(hit.entry.path),
                kind: hit.entry.kind,
                size: hit.entry.size,
                relative_parent: hit.relative_parent,
                is_hidden,
            });
        }
    }

    pub(crate) fn handle_remote_search_completed(
        &mut self,
        scope: &RemoteEventScope,
        completed: RemoteSearchCompleted,
    ) {
        let Some(state) = self.modal_inputs.directory_search.as_mut() else {
            return;
        };
        if state.scope.tab_id() != scope.tab_id
            || state.active_search_id != Some(completed.search_id)
        {
            return;
        }
        state.searching = false;
        state.scanned_dirs = completed.scanned_dirs;
        state.skipped_dirs = completed.skipped_dirs;
        state.truncated = completed.truncated;
    }

    pub(crate) fn handle_remote_search_failed(
        &mut self,
        scope: &RemoteEventScope,
        failed: RemoteSearchFailed,
    ) {
        let Some(state) = self.modal_inputs.directory_search.as_mut() else {
            return;
        };
        if state.scope.tab_id() != scope.tab_id || state.active_search_id != Some(failed.search_id)
        {
            return;
        }
        state.searching = false;
        state.error = Some(failed.error.message.into());
    }

    pub(crate) fn move_directory_search_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(state) = self.modal_inputs.directory_search.as_mut() else {
            return;
        };
        if state.hits.is_empty() {
            return;
        }
        let max_index = state.hits.len() - 1;
        state.selected = (state.selected as isize + delta).clamp(0, max_index as isize) as usize;
        state.results_scroll.scroll_to_item(state.selected);
        cx.notify();
    }

    pub(crate) fn activate_directory_search_hit(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((tab_id, hit)) = self
            .modal_inputs
            .directory_search
            .as_ref()
            .and_then(|state| {
                state
                    .hits
                    .get(index)
                    .cloned()
                    .map(|hit| (state.scope.tab_id(), hit))
            })
        else {
            return;
        };

        self.abort_in_flight_directory_search(cx);
        self.modal_inputs.directory_search = None;
        self.text_inputs
            .remove(&TextInputTarget::DirectorySearchQuery);

        if hit.is_hidden
            && let Some(tab) = self.state.find_tab_mut(tab_id)
        {
            tab.show_hidden = true;
        }

        match (&hit.path, hit.kind) {
            (EntryPath::Local(path), FileKind::Directory) => {
                self.pending_reveal_paths.remove(&tab_id);
                self.navigate_tab_local(tab_id, path.clone(), HistoryOp::Push, window, cx);
            }
            (EntryPath::Remote(path), FileKind::Directory) => {
                self.pending_reveal_paths.remove(&tab_id);
                self.navigate_tab_remote(tab_id, path.clone(), HistoryOp::Push, cx);
            }
            (EntryPath::Local(path), _) => {
                if let Some(parent) = path.parent() {
                    let already_in_parent = self
                        .state
                        .find_tab(tab_id)
                        .and_then(|tab| tab.local())
                        .is_some_and(|local| local.path.as_ref() == Some(&parent));
                    if already_in_parent {
                        self.select_and_scroll_entry_in_tab(tab_id, hit.path, cx);
                    } else {
                        self.pending_reveal_paths.insert(tab_id, hit.path);
                        self.navigate_tab_local(tab_id, parent, HistoryOp::Push, window, cx);
                    }
                }
            }
            (EntryPath::Remote(path), _) => {
                if let Some(parent) = path.parent() {
                    let already_in_parent = self
                        .state
                        .find_tab(tab_id)
                        .and_then(|tab| tab.remote())
                        .is_some_and(|remote| remote.pane.path.as_ref() == Some(&parent));
                    if already_in_parent {
                        self.select_and_scroll_entry_in_tab(tab_id, hit.path, cx);
                    } else {
                        self.pending_reveal_paths.insert(tab_id, hit.path);
                        self.navigate_tab_remote(tab_id, parent, HistoryOp::Push, cx);
                    }
                }
            }
        }
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    /// Apply a queued search-result reveal once the destination directory finishes loading.
    pub(crate) fn apply_pending_reveal(&mut self, tab_id: TabId, cx: &mut Context<Self>) {
        let Some(target) = self.pending_reveal_paths.remove(&tab_id) else {
            return;
        };
        self.select_and_scroll_entry_in_tab(tab_id, target, cx);
    }

    fn select_and_scroll_entry_in_tab(
        &mut self,
        tab_id: TabId,
        target: EntryPath,
        cx: &mut Context<Self>,
    ) {
        let active_slot = self.state.slot_of_active_tab(tab_id);
        if let Some(slot) = active_slot {
            self.clear_filter(slot);
        }
        let exists = self
            .state
            .find_tab(tab_id)
            .is_some_and(|tab| match (&tab.target, &target) {
                (PaneTarget::Local(local), EntryPath::Local(local_path)) => {
                    local.entries.iter().any(|entry| &entry.path == local_path)
                }
                (PaneTarget::Remote(remote), EntryPath::Remote(remote_path)) => remote
                    .pane
                    .entries
                    .iter()
                    .any(|entry| &entry.path == remote_path),
                _ => false,
            });
        if !exists {
            return;
        }
        if let Some(tab) = self.state.find_tab_mut(tab_id) {
            tab.selection.selected_paths = vec![target.clone()];
        }
        if let Some(slot) = active_slot {
            self.pane_ui_mut(slot).selection_anchor = Some(target.clone());
            let count = self.entry_count(slot);
            if let Some(visible_index) = (0..count).find(|&idx| {
                self.entry_path_at(slot, idx)
                    .is_some_and(|path| path == target)
            }) {
                self.scroll_handle(slot)
                    .scroll_to_item(visible_index, ScrollStrategy::Center);
            }
        }
        cx.notify();
    }

    pub(crate) fn render_directory_search_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let open = self.modal_inputs.directory_search.is_some();
        let fade = OverlayFade::sample("directory-search", open, window, cx);
        let state = self.modal_inputs.directory_search.as_ref()?;
        let theme = cx.theme().clone();
        let is_remote = matches!(state.scope, FsScope::Remote { .. });
        let header_title = if is_remote {
            "Search Server Folder"
        } else {
            "Search Local Folder"
        };

        let status_summary: SharedString = if state.searching {
            format!(
                "Searching… {} matches across {} folders",
                state.hits.len(),
                state.scanned_dirs
            )
            .into()
        } else if state.active_search_id.is_some() {
            let mut line = format!(
                "{} {} in {} {}",
                state.hits.len(),
                if state.hits.len() == 1 {
                    "match"
                } else {
                    "matches"
                },
                state.scanned_dirs,
                if state.scanned_dirs == 1 {
                    "folder"
                } else {
                    "folders"
                }
            );
            if state.truncated {
                line.push_str(" (limit reached)");
            }
            if state.skipped_dirs > 0 {
                line.push_str(&format!(" · {} unreadable skipped", state.skipped_dirs));
            }
            line.into()
        } else {
            "Supports substring and * / ? wildcards.".into()
        };

        let case_sensitive = state.case_sensitive;
        let include_hidden = state.include_hidden;
        let toggles = div()
            .mt(px(8.0))
            .w_full()
            .flex()
            .items_center()
            .gap(px(14.0))
            .child(
                div()
                    .id("search-toggle-case")
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .on_click(cx.listener(|workspace, _event, _window, cx| {
                        workspace.toggle_directory_search_case_sensitive(cx);
                    }))
                    .child(
                        div()
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded(px(3.0))
                            .border_1()
                            .border_color(if case_sensitive {
                                theme.colors.accent
                            } else {
                                theme.colors.border
                            })
                            .bg(if case_sensitive {
                                theme.colors.accent
                            } else {
                                theme.colors.surface
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.switch_knob)
                            .child(if case_sensitive { "✓" } else { "" }),
                    )
                    .child(
                        div()
                            .text_role(&theme, theme.typography.secondary)
                            .text_color(theme.colors.text)
                            .child("Match case"),
                    ),
            )
            .child(
                div()
                    .id("search-toggle-hidden")
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .on_click(cx.listener(|workspace, _event, _window, cx| {
                        workspace.toggle_directory_search_include_hidden(cx);
                    }))
                    .child(
                        div()
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded(px(3.0))
                            .border_1()
                            .border_color(if include_hidden {
                                theme.colors.accent
                            } else {
                                theme.colors.border
                            })
                            .bg(if include_hidden {
                                theme.colors.accent
                            } else {
                                theme.colors.surface
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.switch_knob)
                            .child(if include_hidden { "✓" } else { "" }),
                    )
                    .child(
                        div()
                            .text_role(&theme, theme.typography.secondary)
                            .text_color(theme.colors.text)
                            .child("Include hidden"),
                    ),
            );

        let mut results_list = div()
            .id("directory-search-results")
            .w_full()
            .h(px(240.0))
            .rounded(px(6.0))
            .bg(theme.colors.surface)
            .p(px(4.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .overflow_y_scroll()
            .scrollbar_width(px(0.0))
            .track_scroll(&state.results_scroll);

        if state.hits.is_empty() {
            let empty_copy = if state.searching {
                "Scanning folders…"
            } else if state.active_search_id.is_some() {
                "No matching items found."
            } else {
                "Type a pattern and press Return to search."
            };
            results_list = results_list.items_center().justify_center().child(
                div()
                    .text_role(&theme, theme.typography.secondary)
                    .text_color(theme.colors.text_muted)
                    .child(empty_copy),
            );
        } else {
            for (index, hit) in state.hits.iter().enumerate() {
                let is_selected = index == state.selected;
                let row_icon = match hit.kind {
                    FileKind::Directory => IconName::Folder,
                    _ => IconName::File,
                };
                let subtitle: SharedString = if hit.relative_parent.is_empty() {
                    ".".into()
                } else {
                    hit.relative_parent.clone().into()
                };
                let size_label: SharedString = if hit.kind == FileKind::Directory {
                    "Folder".into()
                } else {
                    format_size(hit.size)
                };
                let row_id: SharedString = format!("search-hit-{index}").into();
                let full_path_tooltip = match &hit.path {
                    EntryPath::Local(path) => path.as_str().to_string(),
                    EntryPath::Remote(path) => path.as_str().to_string(),
                };
                results_list = results_list.child(
                    div()
                        .id(row_id)
                        .w_full()
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(5.0))
                        .bg(if is_selected {
                            theme.colors.element_selected
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|style| style.bg(theme.colors.element_hover))
                        .cursor_pointer()
                        .tooltip(text_tooltip(full_path_tooltip))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .on_click(cx.listener(move |workspace, _event, window, cx| {
                            workspace.activate_directory_search_hit(index, window, cx);
                        }))
                        .child(
                            icon(row_icon, theme.colors.text_muted)
                                .w(px(14.0))
                                .h(px(14.0)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .truncate()
                                        .text_role(&theme, theme.typography.body)
                                        .text_color(theme.colors.text)
                                        .child(hit.name.clone()),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_role(&theme, theme.typography.label)
                                        .text_color(theme.colors.text_muted)
                                        .child(subtitle),
                                ),
                        )
                        .child(
                            div()
                                .text_role(&theme, theme.typography.label)
                                .text_color(theme.colors.text_muted)
                                .child(size_label),
                        ),
                );
            }
        }

        let results_area = div()
            .mt(px(10.0))
            .w_full()
            .h(px(240.0))
            .relative()
            .child(results_list)
            .child(Scrollbar::vertical(
                "directory-search-results-scrollbar",
                state.results_scroll.clone(),
                &state.results_scrollbar,
                window,
                cx,
            ));

        let searching = state.searching;
        let selected_index = state.selected;
        let has_hits = !state.hits.is_empty();
        let root_path_text = state.root.as_str().to_string();
        let mut card = native_modal_card(&theme, 520.0)
            .id("directory-search-card")
            .debug_selector(|| "directory-search-card".into())
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .key_context("DirectorySearchModal")
            .capture_action(cx.listener(
                |workspace, _: &gpui_kit::base::input::MoveUp, _window, cx| {
                    cx.stop_propagation();
                    workspace.move_directory_search_selection(-1, cx);
                },
            ))
            .capture_action(cx.listener(
                |workspace, _: &gpui_kit::base::input::MoveDown, _window, cx| {
                    cx.stop_propagation();
                    workspace.move_directory_search_selection(1, cx);
                },
            ))
            .track_focus(&self.modal_focus)
            .on_key_down(
                cx.listener(move |workspace, event: &KeyDownEvent, window, cx| {
                    match event.keystroke.key.as_str() {
                        "escape" => {
                            cx.stop_propagation();
                            workspace.cancel_directory_search_modal(window, cx);
                        }
                        "down" => {
                            cx.stop_propagation();
                            workspace.move_directory_search_selection(1, cx);
                        }
                        "up" => {
                            cx.stop_propagation();
                            workspace.move_directory_search_selection(-1, cx);
                        }
                        "enter" if event.keystroke.modifiers.platform && has_hits => {
                            cx.stop_propagation();
                            workspace.activate_directory_search_hit(selected_index, window, cx);
                        }
                        _ => {}
                    }
                }),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_baseline()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_role(&theme, theme.typography.title)
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.colors.text)
                            .child(header_title),
                    )
                    .child(
                        div()
                            .id("directory-search-root-path")
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_right()
                            .font_family(theme.fonts.mono_family.clone())
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .tooltip(text_tooltip(root_path_text.clone()))
                            .child(root_path_text),
                    ),
            )
            .child(
                div()
                    .mt(px(10.0))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().flex_1().min_w_0().child(self.render_text_input(
                        TextInputTarget::DirectorySearchQuery,
                        "directory-search-query-input",
                        cx,
                    )))
                    .child(
                        native_modal_button(
                            "directory-search-action",
                            if searching { "Stop" } else { "Search" },
                            if searching {
                                NativeModalButtonRole::Secondary
                            } else {
                                NativeModalButtonRole::Primary
                            },
                            &theme,
                        )
                        .on_click(cx.listener(
                            move |workspace, _event, _window, cx| {
                                if searching {
                                    workspace.abort_in_flight_directory_search(cx);
                                    cx.notify();
                                } else {
                                    workspace.start_directory_search(cx);
                                }
                            },
                        )),
                    ),
            )
            .child(toggles);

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

        card = card.child(results_area).child(
            div()
                .mt(px(10.0))
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .truncate()
                                .text_role(&theme, theme.typography.label)
                                .text_color(theme.colors.text_muted)
                                .child(status_summary),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_role(&theme, theme.typography.label)
                                .text_color(theme.colors.text_disabled)
                                .child("↑↓ to select · ⌘Return to open · Esc to close"),
                        ),
                )
                .child(
                    native_modal_button(
                        "directory-search-close",
                        "Close",
                        NativeModalButtonRole::Secondary,
                        &theme,
                    )
                    .on_click(cx.listener(|workspace, _event, window, cx| {
                        workspace.cancel_directory_search_modal(window, cx);
                    })),
                ),
        );

        Some(
            crate::workspace::modals::modal_scrim("directory-search-scrim", &theme, fade.opacity())
                .debug_selector(|| "directory-search-scrim".into())
                .on_mouse_down(
                    gpui_kit::MouseButton::Left,
                    cx.listener(|workspace, _event, window, cx| {
                        workspace.cancel_directory_search_modal(window, cx);
                    }),
                )
                .child(card)
                .into_any_element(),
        )
    }
}
