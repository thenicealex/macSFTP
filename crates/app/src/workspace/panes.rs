use std::path::Path;
use std::time::Instant;

use gpui_kit::{
    ClickEvent, ClipboardItem, Context, KeyDownEvent, ScrollStrategy, UniformListScrollHandle,
    Window, div,
};
use macsftp_core::{
    AppCommand, ConnectionState, DisconnectReason, EntryPath, FileKind, FileSortField, FsSide,
    HistoryOp, LocalPath, PaneSlot, PaneTarget, RemotePath, SortDirection, TabId,
};
use macsftp_platform::read_local_directory;
use tracing::warn;

use crate::resources::ActiveResources;
use crate::workspace::helpers::connected_transfer_session;
use crate::workspace::visible_entries::{
    QueryMatcher, VisibleCounts, count_visible_local, count_visible_remote, entry_signature_local,
    entry_signature_remote, first_prefix_match, is_dotfile, is_local_hidden, real_local_index_at,
    real_remote_index_at, visible_counts_local, visible_counts_remote, visible_local_indices,
    visible_local_indices_window, visible_remote_indices, visible_remote_indices_window,
};
use crate::workspace::*;

/// Visible-list page step for PageUp / PageDown (design §3).
pub const PAGE_SIZE: usize = 10;

/// The status line a local directory read announces while in flight; the
/// completed read retires exactly this line, nothing else.
const LOCAL_LOADING_STATUS: &str = "Loading files on your Mac…";

impl crate::workspace::Workspace {
    /// Flex weight of a pane slot in the shared content area.
    pub(crate) fn pane_split_weight(&self, slot: PaneSlot, content_width: gpui_kit::Pixels) -> f32 {
        let ratio = pane_split::clamp_split_ratio_for_width(self.pane_split_ratio, content_width);
        match slot {
            PaneSlot::Left => ratio,
            PaneSlot::Right => 1.0 - ratio,
        }
    }

    pub(crate) fn divider_position(
        &self,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<gpui_kit::Pixels> {
        let content_width = window.viewport_size().width;
        if content_width <= gpui_kit::px(0.0) {
            return None;
        }
        let ratio = pane_split::clamp_split_ratio_for_width(self.pane_split_ratio, content_width);
        let usable = (content_width - pane_split::DIVIDER_WIDTH).max(gpui_kit::px(0.0));
        Some(usable * ratio + pane_split::DIVIDER_WIDTH / 2.0)
    }

    pub(crate) fn focus_pane(
        &mut self,
        slot: PaneSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.focused_slot = slot;
        window.focus(self.pane_focus(slot), cx);
        cx.notify();
    }

    pub(crate) fn pane_filter(&self, slot: PaneSlot) -> &PaneFilter {
        &self.pane_ui(slot).filter
    }

    pub(crate) fn pane_filter_mut(&mut self, slot: PaneSlot) -> &mut PaneFilter {
        &mut self.pane_ui_mut(slot).filter
    }

    pub(crate) fn pane_type_select(&self, slot: PaneSlot) -> &TypeSelect {
        &self.pane_ui(slot).type_select
    }

    pub(crate) fn pane_type_select_mut(&mut self, slot: PaneSlot) -> &mut TypeSelect {
        &mut self.pane_ui_mut(slot).type_select
    }

    pub(crate) fn filter_query(&self, slot: PaneSlot) -> &str {
        self.pane_filter(slot).query.as_str()
    }

    /// Whether the active tab in `slot` currently shows hidden entries.
    pub(crate) fn show_hidden_files(&self, slot: PaneSlot) -> bool {
        self.active_tab(slot).is_some_and(|tab| tab.show_hidden)
    }

    /// Indices of stored entries that currently appear in `slot`'s active file list.
    pub(crate) fn visible_indices(&self, slot: PaneSlot) -> Vec<usize> {
        let Some(tab) = self.active_tab(slot) else {
            return Vec::new();
        };
        let show_hidden = tab.show_hidden;
        let query = self.filter_query(slot);
        match &tab.target {
            PaneTarget::Empty => Vec::new(),
            PaneTarget::Local(local) => visible_local_indices(&local.entries, show_hidden, query),
            PaneTarget::Remote(remote) => {
                visible_remote_indices(&remote.pane.entries, show_hidden, query)
            }
        }
    }

    /// Clear the cached visible counts and index projection for `slot`.
    pub(crate) fn invalidate_visible_cache(&self, slot: PaneSlot) {
        self.pane_ui(slot)
            .projection_cache
            .borrow_mut()
            .invalidate();
    }

    fn projection_cache_key(
        &self,
        tab: &PaneTabState,
        query: &str,
    ) -> Option<view_state::ProjectionCacheKey> {
        let (entries_ptr, entries_len, first_sig, mid_sig, last_sig) = match &tab.target {
            PaneTarget::Empty => return None,
            PaneTarget::Local(local) => {
                let len = local.entries.len();
                if len <= view_state::PROJECTION_CACHE_MIN_ENTRIES {
                    return None;
                }
                (
                    local.entries.as_ptr() as usize,
                    len,
                    entry_signature_local(&local.entries[0]),
                    entry_signature_local(&local.entries[len / 2]),
                    entry_signature_local(&local.entries[len - 1]),
                )
            }
            PaneTarget::Remote(remote) => {
                let len = remote.pane.entries.len();
                if len <= view_state::PROJECTION_CACHE_MIN_ENTRIES {
                    return None;
                }
                (
                    remote.pane.entries.as_ptr() as usize,
                    len,
                    entry_signature_remote(&remote.pane.entries[0]),
                    entry_signature_remote(&remote.pane.entries[len / 2]),
                    entry_signature_remote(&remote.pane.entries[len - 1]),
                )
            }
        };
        Some(view_state::ProjectionCacheKey {
            tab_id: tab.id,
            entries_ptr,
            entries_len,
            first_sig,
            mid_sig,
            last_sig,
            show_hidden: tab.show_hidden,
            query: query.to_string(),
            sort: tab.sort.clone(),
        })
    }

    /// Both per-frame list counts from a single pass over the listing.
    /// `render_pane` uses this instead of calling `entry_count()` and
    /// `count_after_hidden()` separately (two full scans).
    pub(crate) fn visible_counts(&self, slot: PaneSlot) -> VisibleCounts {
        let Some(tab) = self.active_tab(slot) else {
            return VisibleCounts::default();
        };
        let show_hidden = tab.show_hidden;
        let query = self.filter_query(slot);
        if show_hidden && query.is_empty() {
            let len = match &tab.target {
                PaneTarget::Empty => 0,
                PaneTarget::Local(local) => local.entries.len(),
                PaneTarget::Remote(remote) => remote.pane.entries.len(),
            };
            return VisibleCounts {
                with_query: len,
                after_hidden: len,
            };
        }
        let cache_key = self.projection_cache_key(tab, query);
        if let Some(key) = cache_key.as_ref() {
            let cache = self.pane_ui(slot).projection_cache.borrow();
            if cache.key.as_ref() == Some(key) {
                return cache.counts;
            }
        }
        let counts = match &tab.target {
            PaneTarget::Empty => VisibleCounts::default(),
            PaneTarget::Local(local) => visible_counts_local(&local.entries, show_hidden, query),
            PaneTarget::Remote(remote) => {
                visible_counts_remote(&remote.pane.entries, show_hidden, query)
            }
        };
        if let Some(key) = cache_key {
            let mut cache = self.pane_ui(slot).projection_cache.borrow_mut();
            cache.key = Some(key);
            cache.counts = counts;
            cache.visible_indices = None;
        }
        counts
    }

    /// Real indices for just the rows `uniform_list` is about to paint.
    /// Unlike `visible_indices()` this does not allocate one `usize` per
    /// stored entry on every frame.
    pub(crate) fn visible_indices_window(
        &self,
        slot: PaneSlot,
        window: std::ops::Range<usize>,
    ) -> Vec<usize> {
        let Some(tab) = self.active_tab(slot) else {
            return Vec::new();
        };
        let show_hidden = tab.show_hidden;
        let query = self.filter_query(slot);
        if let Some(key) = self.projection_cache_key(tab, query) {
            if let Some(indices) = {
                let cache = self.pane_ui(slot).projection_cache.borrow();
                if cache.key.as_ref() == Some(&key) {
                    cache.visible_indices.as_ref().map(|all| {
                        let start = window.start.min(all.len());
                        let end = window.end.min(all.len());
                        all[start..end].to_vec()
                    })
                } else {
                    None
                }
            } {
                return indices;
            }
            let cache_matches = {
                let cache = self.pane_ui(slot).projection_cache.borrow();
                cache.key.as_ref() == Some(&key)
            };
            if cache_matches {
                let all = match &tab.target {
                    PaneTarget::Empty => Vec::new(),
                    PaneTarget::Local(local) => {
                        visible_local_indices(&local.entries, show_hidden, query)
                    }
                    PaneTarget::Remote(remote) => {
                        visible_remote_indices(&remote.pane.entries, show_hidden, query)
                    }
                };
                let start = window.start.min(all.len());
                let end = window.end.min(all.len());
                let slice = all[start..end].to_vec();
                let mut cache = self.pane_ui(slot).projection_cache.borrow_mut();
                if cache.key.as_ref() == Some(&key) {
                    cache.visible_indices = Some(all);
                }
                return slice;
            }
        }
        match &tab.target {
            PaneTarget::Empty => Vec::new(),
            PaneTarget::Local(local) => {
                visible_local_indices_window(&local.entries, show_hidden, query, window)
            }
            PaneTarget::Remote(remote) => {
                visible_remote_indices_window(&remote.pane.entries, show_hidden, query, window)
            }
        }
    }

    /// Visible count after hidden-files filter only (ignores name query).
    /// The render path now takes this from `visible_counts()` in the same
    /// pass as the row count; this helper remains for the filter invariant
    /// test.
    #[cfg(test)]
    pub(crate) fn count_after_hidden(&self, slot: PaneSlot) -> usize {
        let Some(tab) = self.active_tab(slot) else {
            return 0;
        };
        let show_hidden = tab.show_hidden;
        match &tab.target {
            PaneTarget::Empty => 0,
            PaneTarget::Local(local) => {
                if show_hidden {
                    local.entries.len()
                } else {
                    local
                        .entries
                        .iter()
                        .filter(|entry| !is_local_hidden(entry))
                        .count()
                }
            }
            PaneTarget::Remote(remote) => {
                if show_hidden {
                    remote.pane.entries.len()
                } else {
                    remote
                        .pane
                        .entries
                        .iter()
                        .filter(|entry| !is_dotfile(&entry.name))
                        .count()
                }
            }
        }
    }

    pub(crate) fn entry_count(&self, slot: PaneSlot) -> usize {
        let Some(tab) = self.active_tab(slot) else {
            return 0;
        };
        let show_hidden = tab.show_hidden;
        let query = self.filter_query(slot);
        match &tab.target {
            PaneTarget::Empty => 0,
            PaneTarget::Local(local) => count_visible_local(&local.entries, show_hidden, query),
            PaneTarget::Remote(remote) => {
                count_visible_remote(&remote.pane.entries, show_hidden, query)
            }
        }
    }

    pub(crate) fn real_index_at(&self, slot: PaneSlot, visible_index: usize) -> Option<usize> {
        let tab = self.active_tab(slot)?;
        let show_hidden = tab.show_hidden;
        let query = self.filter_query(slot);
        match &tab.target {
            PaneTarget::Empty => None,
            PaneTarget::Local(local) => {
                real_local_index_at(&local.entries, visible_index, show_hidden, query)
            }
            PaneTarget::Remote(remote) => {
                real_remote_index_at(&remote.pane.entries, visible_index, show_hidden, query)
            }
        }
    }

    pub(crate) fn entry_path_at(&self, slot: PaneSlot, visible_index: usize) -> Option<EntryPath> {
        let real_index = self.real_index_at(slot, visible_index)?;
        self.entry_path_at_stored_index(slot, real_index)
    }

    fn entry_path_at_stored_index(&self, slot: PaneSlot, real_index: usize) -> Option<EntryPath> {
        let tab = self.active_tab(slot)?;
        match &tab.target {
            PaneTarget::Empty => None,
            PaneTarget::Local(local) => local
                .entries
                .get(real_index)
                .map(|entry| EntryPath::Local(entry.path.clone())),
            PaneTarget::Remote(remote) => remote
                .pane
                .entries
                .get(real_index)
                .map(|entry| EntryPath::Remote(entry.path.clone())),
        }
    }

    /// Visible-list index of the first selected path in `slot`, if any.
    pub(crate) fn selected_index(&self, slot: PaneSlot) -> Option<usize> {
        let tab = self.active_tab(slot)?;
        let selected = tab.selection.selected_paths.first()?;
        self.visible_index_of_path(slot, selected)
    }

    /// Visible-list index of `path` in `slot`, if currently shown.
    pub(crate) fn visible_index_of_path(&self, slot: PaneSlot, path: &EntryPath) -> Option<usize> {
        let tab = self.active_tab(slot)?;
        let show_hidden = tab.show_hidden;
        let query = self.filter_query(slot);
        let matcher = QueryMatcher::new(query);
        match (&tab.target, path) {
            (PaneTarget::Local(local), EntryPath::Local(local_path)) => {
                let mut visible_idx = 0;
                for entry in &local.entries {
                    if !show_hidden && is_local_hidden(entry) {
                        continue;
                    }
                    if !matcher.is_empty() && !matcher.matches(&entry.name) {
                        continue;
                    }
                    if &entry.path == local_path {
                        return Some(visible_idx);
                    }
                    visible_idx += 1;
                }
                None
            }
            (PaneTarget::Remote(remote), EntryPath::Remote(remote_path)) => {
                let mut visible_idx = 0;
                for entry in &remote.pane.entries {
                    if !show_hidden && is_dotfile(&entry.name) {
                        continue;
                    }
                    if !matcher.is_empty() && !matcher.matches(&entry.name) {
                        continue;
                    }
                    if &entry.path == remote_path {
                        return Some(visible_idx);
                    }
                    visible_idx += 1;
                }
                None
            }
            _ => None,
        }
    }

    fn selection_visible_bounds(&self, slot: PaneSlot) -> Option<(usize, usize)> {
        let tab = self.active_tab(slot)?;
        if tab.selection.selected_paths.is_empty() {
            return None;
        }
        if tab.selection.selected_paths.len() == 1 {
            let single = tab.selection.selected_paths.first()?;
            let index = self.visible_index_of_path(slot, single)?;
            return Some((index, index));
        }
        let selected: std::collections::HashSet<_> = tab.selection.selected_paths.iter().collect();
        let visible = self.visible_indices(slot);
        let mut selected_visible = visible
            .iter()
            .enumerate()
            .filter_map(|(index, &real_index)| {
                let path = self.entry_path_at_stored_index(slot, real_index)?;
                selected.contains(&path).then_some(index)
            });
        let lo = selected_visible.next()?;
        let hi = selected_visible.next_back().unwrap_or(lo);
        Some((lo, hi))
    }

    fn selection_edge_visible_index(&self, slot: PaneSlot) -> Option<usize> {
        let (lo, hi) = self.selection_visible_bounds(slot)?;
        let anchor_index = self
            .pane_ui(slot)
            .selection_anchor
            .as_ref()
            .and_then(|path| self.visible_index_of_path(slot, path));
        Some(match anchor_index {
            Some(anchor) if anchor == lo => hi,
            Some(anchor) if anchor == hi => lo,
            _ => hi,
        })
    }

    pub(crate) fn select_index(
        &mut self,
        slot: PaneSlot,
        visible_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.entry_path_at(slot, visible_index) else {
            return;
        };
        self.pane_ui_mut(slot).selection_anchor = Some(path.clone());
        if let Some(tab) = self.active_tab_mut(slot) {
            tab.selection.selected_paths = vec![path];
        }
        self.scroll_handle(slot)
            .scroll_to_item(visible_index, ScrollStrategy::Nearest);
        cx.notify();
    }

    pub(crate) fn move_selection(&mut self, slot: PaneSlot, offset: isize, cx: &mut Context<Self>) {
        let entry_count = self.entry_count(slot);
        if entry_count == 0 {
            return;
        }
        self.pane_type_select_mut(slot).clear();
        let next_index = match self.selected_index(slot) {
            Some(current) => {
                (current as isize + offset).clamp(0, entry_count as isize - 1) as usize
            }
            None => 0,
        };
        self.select_index(slot, next_index, cx);
    }

    pub(crate) fn extend_selection_to(
        &mut self,
        slot: PaneSlot,
        visible_index: usize,
        cx: &mut Context<Self>,
    ) {
        let visible = self.visible_indices(slot);
        if visible.is_empty() {
            return;
        }
        let end = visible_index.min(visible.len() - 1);
        let anchor_is_none = self.pane_ui(slot).selection_anchor.is_none();
        let start = self
            .pane_ui(slot)
            .selection_anchor
            .as_ref()
            .and_then(|path| self.visible_index_of_path(slot, path))
            .or_else(|| self.selection_visible_bounds(slot).map(|(first, _)| first))
            .unwrap_or(if anchor_is_none { 0 } else { end });
        let anchor = visible
            .get(start)
            .and_then(|&real_index| self.entry_path_at_stored_index(slot, real_index));
        self.pane_ui_mut(slot).selection_anchor = anchor;
        let (lo, hi) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let paths = visible
            .get(lo..=hi)
            .unwrap_or(&[])
            .iter()
            .filter_map(|&real_index| self.entry_path_at_stored_index(slot, real_index))
            .collect();
        if let Some(tab) = self.active_tab_mut(slot) {
            tab.selection.selected_paths = paths;
        }
        self.scroll_handle(slot)
            .scroll_to_item(end, ScrollStrategy::Nearest);
        cx.notify();
    }

    pub(crate) fn move_selection_extend(
        &mut self,
        slot: PaneSlot,
        offset: isize,
        cx: &mut Context<Self>,
    ) {
        let entry_count = self.entry_count(slot);
        if entry_count == 0 {
            return;
        }
        self.pane_type_select_mut(slot).clear();
        let current = self.selected_index(slot).unwrap_or(0);
        let edge = self.selection_edge_visible_index(slot).unwrap_or(current);
        let next = (edge as isize + offset).clamp(0, entry_count as isize - 1) as usize;
        self.extend_selection_to(slot, next, cx);
    }

    pub(crate) fn select_all_visible(&mut self, slot: PaneSlot, cx: &mut Context<Self>) {
        let paths: Vec<_> = self
            .visible_indices(slot)
            .into_iter()
            .filter_map(|real_index| self.entry_path_at_stored_index(slot, real_index))
            .collect();
        self.pane_ui_mut(slot).selection_anchor = paths.first().cloned();
        if let Some(tab) = self.active_tab_mut(slot) {
            tab.selection.selected_paths = paths;
        }
        cx.notify();
    }

    pub(crate) fn page_selection(
        &mut self,
        slot: PaneSlot,
        direction: isize,
        cx: &mut Context<Self>,
    ) {
        let entry_count = self.entry_count(slot);
        if entry_count == 0 {
            return;
        }
        self.pane_type_select_mut(slot).clear();
        let current = self.selected_index(slot).unwrap_or(0);
        let next = (current as isize + direction * self.visible_page_size(slot) as isize)
            .clamp(0, entry_count as isize - 1) as usize;
        self.select_index(slot, next, cx);
    }

    fn visible_page_size(&self, slot: PaneSlot) -> usize {
        let row_height = px(28.0);
        self.scroll_handle(slot)
            .0
            .borrow()
            .last_item_size
            .map(|size| ((size.item.height / row_height).floor() as usize).max(1))
            .unwrap_or(PAGE_SIZE)
    }

    pub(crate) fn open_entry_at(
        &mut self,
        slot: PaneSlot,
        visible_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(real_index) = self.real_index_at(slot, visible_index) else {
            return;
        };
        let Some(tab) = self.active_tab(slot) else {
            return;
        };
        let tab_id = tab.id;
        match &tab.target {
            PaneTarget::Empty => {}
            PaneTarget::Local(local) => {
                let Some(entry) = local.entries.get(real_index) else {
                    return;
                };
                match entry.kind {
                    FileKind::Directory => {
                        let path = entry.path.clone();
                        self.navigate_tab_local(tab_id, path, HistoryOp::Push, window, cx);
                    }
                    FileKind::Symlink => {
                        let path = entry.path.clone();
                        self.open_local_symlink(tab_id, path, window, cx);
                    }
                    FileKind::File => {
                        let path = entry.path.clone();
                        open_local_path(cx, Path::new(path.as_str()));
                    }
                    FileKind::Other | FileKind::Unknown => {
                        self.show_status("This item can’t be opened.".into(), cx);
                    }
                }
            }
            PaneTarget::Remote(remote) => {
                let Some(entry) = remote.pane.entries.get(real_index) else {
                    return;
                };
                match entry.kind {
                    FileKind::Directory => {
                        let path = entry.path.clone();
                        self.navigate_tab_remote(tab_id, path, HistoryOp::Push, cx);
                    }
                    FileKind::Symlink => {
                        let path = entry.path.clone();
                        self.resolve_remote_entry(tab_id, path, cx);
                    }
                    _ => {
                        let (path, size, modified_at) =
                            (entry.path.clone(), entry.size, entry.modified_at);
                        self.begin_edit_for_tab(tab_id, path, size, modified_at, cx);
                        if self.modal_inputs.large_edit_confirm.is_some() {
                            window.focus(&self.modal_focus, cx);
                        }
                    }
                }
            }
        }
    }

    fn open_local_symlink(
        &mut self,
        tab_id: TabId,
        path: LocalPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.state.find_tab(tab_id) else {
            return;
        };
        let read_epoch = tab.local_read_epoch;
        let parent = path.parent();
        let entry = EntryPath::Local(path.clone());
        self.begin_link_check(tab_id, entry.clone(), None, cx);
        let probe = path.clone();
        let stat_task = cx
            .background_executor()
            .spawn(async move { std::fs::metadata(probe.as_str()) });
        cx.spawn_in(window, async move |workspace, cx| {
            let result = stat_task.await;
            let _ = workspace.update_in(cx, |workspace, window, cx| {
                let still_applicable = workspace.state.is_visible_active_tab(tab_id)
                    && workspace.state.find_tab(tab_id).is_some_and(|tab| {
                        tab.accepts_local_epoch(read_epoch)
                            && tab.local().and_then(|local| local.path.clone()) == parent
                    });
                workspace.finish_link_check(tab_id, &entry, None, cx);
                if !still_applicable {
                    return;
                }
                match result {
                    Ok(metadata) if metadata.is_dir() => {
                        workspace.navigate_tab_local(tab_id, path, HistoryOp::Push, window, cx);
                    }
                    Ok(_) => {
                        open_local_path(cx, Path::new(path.as_str()));
                    }
                    Err(error) => {
                        workspace.status_message =
                            Some(format!("The link could not be followed: {error}").into());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn resolve_remote_entry(
        &mut self,
        tab_id: TabId,
        path: RemotePath,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(tab) = self.state.find_tab(tab_id) else {
            return false;
        };
        let Some((session_epoch, _)) = connected_transfer_session(tab) else {
            self.show_status("Connect to the server before opening this item.".into(), cx);
            cx.notify();
            return false;
        };
        if !self.send_command(
            AppCommand::ResolveRemoteEntry {
                tab_id,
                session_epoch,
                path: path.clone(),
            },
            cx,
        ) {
            return false;
        }
        self.begin_link_check(tab_id, EntryPath::Remote(path), Some(session_epoch), cx);
        true
    }

    pub(crate) fn open_selected_entry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let slot = self.state.focused_slot;
        if let Some(index) = self.selected_index(slot) {
            self.open_entry_at(slot, index, window, cx);
        }
    }

    pub(crate) fn toggle_hidden_files(&mut self, cx: &mut Context<Self>) {
        self.toggle_hidden_files_for(self.state.focused_slot, cx);
    }

    /// Toggle hidden files for the active tab in `slot` only (per-tab state,
    /// does not overwrite global `config.json`).
    pub(crate) fn toggle_hidden_files_for(&mut self, slot: PaneSlot, cx: &mut Context<Self>) {
        if let Some(tab) = self.active_tab_mut(slot) {
            tab.show_hidden = !tab.show_hidden;
            self.invalidate_visible_cache(slot);
            cx.notify();
        }
    }

    pub(crate) fn set_tab_local_path(
        &mut self,
        tab_id: TabId,
        path: LocalPath,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_slot = self.state.slot_of_active_tab(tab_id);
        let mut requested = false;
        if let Some(tab) = self.state.find_tab_mut(tab_id)
            && let Some(local) = tab.local_mut()
        {
            local.path = Some(path.clone());
            local.error = None;
            tab.title = super::local_tab_title(&path);
            tab.selection.selected_paths.clear();
            requested = true;
        }
        if requested {
            self.request_local_directory(tab_id, path, cx);
        }
        if let Some(slot) = active_slot {
            self.pane_ui_mut(slot).scroll = UniformListScrollHandle::new();
        }
        crate::event_coordinator::schedule_sync_watched_local_dirs(cx);
        cx.notify();
    }

    pub(crate) fn request_local_directory(
        &mut self,
        tab_id: TabId,
        path: LocalPath,
        cx: &mut Context<Self>,
    ) {
        self.read_local_directory(tab_id, path, false, cx);
    }

    /// Re-read a local folder without disturbing what the user is looking at.
    pub(crate) fn reload_local_directory(
        &mut self,
        tab_id: TabId,
        path: LocalPath,
        cx: &mut Context<Self>,
    ) {
        self.read_local_directory(tab_id, path, true, cx);
    }

    /// Reload every `Local` tab in this window currently showing `path` while
    /// preserving each tab's selection and scroll position.
    pub(crate) fn reload_local_tabs_showing(&mut self, path: &LocalPath, cx: &mut Context<Self>) {
        let matching_tabs: Vec<TabId> = self
            .state
            .all_tabs()
            .filter(|tab| {
                tab.local()
                    .is_some_and(|local| local.path.as_ref() == Some(path))
            })
            .map(|tab| tab.id)
            .collect();
        for tab_id in matching_tabs {
            self.reload_local_directory(tab_id, path.clone(), cx);
        }
    }

    fn read_local_directory(
        &mut self,
        tab_id: TabId,
        path: LocalPath,
        preserve_view: bool,
        cx: &mut Context<Self>,
    ) {
        let is_visible_active = self.state.is_visible_active_tab(tab_id);
        let Some(tab) = self.state.find_tab_mut(tab_id) else {
            return;
        };
        if tab.local().is_none() {
            return;
        }
        let request_epoch = tab.begin_local_read();
        if !preserve_view && is_visible_active {
            self.show_status(LOCAL_LOADING_STATUS.into(), cx);
        }
        let read_path = path.clone();
        let read_task = cx
            .background_executor()
            .spawn(async move { read_local_directory(&read_path) });
        cx.spawn(async move |workspace, cx| {
            let result = read_task.await;
            let _ = workspace.update(cx, |workspace, cx| {
                let active_slot = workspace.state.slot_of_active_tab(tab_id);
                let is_active = active_slot.is_some();
                let Some(tab) = workspace.state.find_tab_mut(tab_id) else {
                    return;
                };
                if !tab.accepts_local_result(request_epoch, &path) {
                    return;
                }
                tab.finish_local_read(request_epoch);
                let sort = tab.sort.clone();
                match result {
                    Ok(mut entries) => {
                        macsftp_core::sort_entries(&mut entries, &sort);
                        if preserve_view && !tab.selection.selected_paths.is_empty() {
                            let valid_paths: std::collections::HashSet<&LocalPath> =
                                entries.iter().map(|entry| &entry.path).collect();
                            tab.selection
                                .selected_paths
                                .retain(|selected| match selected {
                                    EntryPath::Local(local_path) => {
                                        valid_paths.contains(local_path)
                                    }
                                    EntryPath::Remote(_) => false,
                                });
                        }
                        if let Some(local) = tab.local_mut() {
                            local.entries = entries;
                            local.error = None;
                        }
                        if is_active
                            && !preserve_view
                            && workspace
                                .status_message
                                .as_ref()
                                .is_some_and(|line| line.message == LOCAL_LOADING_STATUS)
                        {
                            workspace.status_message = None;
                        }
                    }
                    Err(error) => {
                        let failure = macsftp_platform::local_fs_error(
                            "The folder on your Mac couldn’t be loaded.",
                            &error,
                        );
                        if let Some(local) = tab.local_mut() {
                            local.entries.clear();
                            local.error = Some(failure);
                        }
                        if is_active {
                            workspace.status_message =
                                Some(format!("Cannot open {}: {error}", path.as_str()).into());
                        }
                        warn!(
                            error = %error,
                            "could not read local directory {}",
                            path.as_str()
                        );
                    }
                }
                if let Some(slot) = active_slot {
                    workspace.invalidate_visible_cache(slot);
                    if !preserve_view {
                        workspace.pane_ui_mut(slot).scroll = UniformListScrollHandle::new();
                    }
                }
                if !preserve_view {
                    workspace.apply_pending_reveal(tab_id, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn set_sort_for(
        &mut self,
        slot: PaneSlot,
        field: FileSortField,
        direction: SortDirection,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.active_tab_mut(slot) else {
            return;
        };
        if tab.sort.field == field && tab.sort.direction == direction {
            return;
        }
        tab.sort.field = field;
        tab.sort.direction = direction;
        let sort = tab.sort.clone();
        match &mut tab.target {
            PaneTarget::Empty => {}
            PaneTarget::Local(local) => macsftp_core::sort_entries(&mut local.entries, &sort),
            PaneTarget::Remote(remote) => {
                macsftp_core::sort_entries(&mut remote.pane.entries, &sort)
            }
        }
        self.invalidate_visible_cache(slot);
        cx.notify();
    }

    pub(crate) fn set_sort(
        &mut self,
        field: FileSortField,
        direction: SortDirection,
        cx: &mut Context<Self>,
    ) {
        self.set_sort_for(self.state.focused_slot, field, direction, cx);
    }

    pub(crate) fn apply_sort_field_for(
        &mut self,
        slot: PaneSlot,
        field: FileSortField,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.active_tab(slot) else {
            return;
        };
        let direction = if tab.sort.field == field {
            match tab.sort.direction {
                SortDirection::Ascending => SortDirection::Descending,
                SortDirection::Descending => SortDirection::Ascending,
            }
        } else {
            SortDirection::Ascending
        };
        self.set_sort_for(slot, field, direction, cx);
    }

    pub(crate) fn request_remote_directory(
        &mut self,
        tab_id: TabId,
        path: RemotePath,
        cx: &mut Context<Self>,
    ) -> bool {
        self.read_remote_directory(tab_id, path, false, cx)
    }

    fn reload_remote_directory(&mut self, tab_id: TabId, path: RemotePath, cx: &mut Context<Self>) {
        self.read_remote_directory(tab_id, path, true, cx);
    }

    fn read_remote_directory(
        &mut self,
        tab_id: TabId,
        path: RemotePath,
        preserve_view: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.send_command(
            AppCommand::ReadRemoteDir {
                tab_id,
                path: path.clone(),
            },
            cx,
        ) {
            return false;
        }
        let cache_key = self
            .state
            .find_tab(tab_id)
            .and_then(|tab| tab.remote())
            .and_then(|remote| remote.connection_key.as_deref().cloned());
        if preserve_view && let Some(key) = &cache_key {
            cx.resources_mut()
                .remote_dir_cache
                .invalidate_path(key, &path);
        }
        let cached_entries = (!preserve_view)
            .then_some(cache_key)
            .flatten()
            .and_then(|key| {
                cx.resources_mut()
                    .remote_dir_cache
                    .get(&key, &path, Instant::now())
                    .map(|(entries, _is_stale)| entries.to_vec())
            });
        let active_slot = self.state.slot_of_active_tab(tab_id);
        if let Some(tab) = self.state.find_tab_mut(tab_id) {
            let sort = tab.sort.clone();
            if let Some(remote) = tab.remote_mut() {
                remote.pane.path = Some(path);
                remote.pane.is_refreshing = true;
                remote.pane.error = None;
                if let Some(mut entries) = cached_entries {
                    macsftp_core::sort_entries(&mut entries, &sort);
                    remote.pane.entries = entries;
                }
            }
            if !preserve_view {
                tab.selection.selected_paths.clear();
            }
        }
        if let Some(slot) = active_slot {
            self.invalidate_visible_cache(slot);
        }
        cx.notify();
        true
    }

    pub(crate) fn go_to_parent_directory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let slot = self.state.focused_slot;
        let Some(tab) = self.active_tab(slot) else {
            return;
        };
        let tab_id = tab.id;
        match &tab.target {
            PaneTarget::Empty => {}
            PaneTarget::Local(local) => {
                if let Some(parent) = local.path.as_ref().and_then(LocalPath::parent) {
                    self.navigate_tab_local(tab_id, parent, HistoryOp::Push, window, cx);
                }
            }
            PaneTarget::Remote(remote) => {
                if let Some(parent) = remote.pane.path.as_ref().and_then(RemotePath::parent) {
                    self.navigate_tab_remote(tab_id, parent, HistoryOp::Push, cx);
                }
            }
        }
    }

    /// Refresh reloads the focused pane's current directory without pushing history.
    pub(crate) fn refresh_focused_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let slot = self.state.focused_slot;
        let Some(tab) = self.active_tab(slot) else {
            return;
        };
        let tab_id = tab.id;
        match &tab.target {
            PaneTarget::Empty => {}
            PaneTarget::Local(local) => {
                if let Some(path) = local.path.clone() {
                    self.set_tab_local_path(tab_id, path, window, cx);
                }
            }
            PaneTarget::Remote(remote) => {
                if let Some(path) = remote.pane.path.clone() {
                    if let Some(key) = remote.connection_key.as_deref().cloned() {
                        cx.resources_mut()
                            .remote_dir_cache
                            .invalidate_path(&key, &path);
                    }
                    self.request_remote_directory(tab_id, path, cx);
                }
            }
        }
    }

    /// Re-read the folders a finished transfer wrote into across both panes
    /// (active and inactive tabs), scoping remote reloads by `remote_connection_key`.
    pub(crate) fn reload_visible_directories(
        &mut self,
        local_directories: &[LocalPath],
        remote_directories: &[RemotePath],
        remote_connection_key: Option<&macsftp_core::ConnectionKey>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches: Vec<(TabId, Option<LocalPath>, Option<RemotePath>)> = self
            .state
            .all_tabs()
            .filter_map(|tab| match &tab.target {
                PaneTarget::Empty => None,
                PaneTarget::Local(local) => local
                    .path
                    .clone()
                    .filter(|path| local_directories.contains(path))
                    .map(|path| (tab.id, Some(path), None)),
                PaneTarget::Remote(remote) => {
                    let connected = matches!(remote.connection, ConnectionState::Connected { .. });
                    if !connected {
                        return None;
                    }
                    let key_matches = match remote_connection_key {
                        Some(plan_key) => remote.connection_key.as_deref() == Some(plan_key),
                        None => true,
                    };
                    if !key_matches {
                        return None;
                    }
                    remote
                        .pane
                        .path
                        .clone()
                        .filter(|path| remote_directories.contains(path))
                        .map(|path| (tab.id, None, Some(path)))
                }
            })
            .collect();
        for (tab_id, local, remote) in matches {
            if let Some(path) = local {
                self.reload_local_directory(tab_id, path, cx);
            }
            if let Some(path) = remote {
                self.reload_remote_directory(tab_id, path, cx);
            }
        }
    }

    pub(crate) fn clear_filter(&mut self, slot: PaneSlot) {
        self.pane_filter_mut(slot).clear();
        self.pane_type_select_mut(slot).clear();
        self.text_inputs.remove(&if slot == PaneSlot::Left {
            TextInputTarget::LeftFilter
        } else {
            TextInputTarget::RightFilter
        });
    }

    pub(crate) fn clear_filters(&mut self) {
        self.clear_filter(PaneSlot::Left);
        self.clear_filter(PaneSlot::Right);
    }

    /// `cmd-f`: show the filter bar and route keys into the focused pane's filter input.
    pub(crate) fn open_filter_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter_input_blocked(cx) {
            return;
        }
        let slot = self.state.focused_slot;
        let filter = self.pane_filter_mut(slot);
        filter.explicit_focus = true;
        filter.input.set_value(filter.query.clone());
        self.focus_pane(slot, window, cx);
        self.focus_text_input(
            if slot == PaneSlot::Left {
                TextInputTarget::LeftFilter
            } else {
                TextInputTarget::RightFilter
            },
            window,
            cx,
        );
        cx.notify();
    }

    fn filter_input_blocked(&self, cx: &gpui_kit::App) -> bool {
        self.any_overlay_blocking(crate::workspace::modals::OverlayKind::blocks_pane_input, cx)
            || self.surface != WorkspaceSurface::Files
    }

    pub(crate) fn handle_type_select_key(
        &mut self,
        slot: PaneSlot,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.filter_input_blocked(cx) {
            return;
        }

        let keystroke = &event.keystroke;

        if keystroke.key == "escape" && !keystroke.modifiers.modified() {
            if self.pane_filter(slot).is_active() {
                cx.stop_propagation();
                self.clear_filter(slot);
                window.focus(self.pane_focus(slot), cx);
                cx.notify();
            } else if !self.pane_type_select(slot).prefix().is_empty() {
                cx.stop_propagation();
                self.pane_type_select_mut(slot).clear();
                cx.notify();
            }
            return;
        }

        if self.pane_filter(slot).explicit_focus {
            return;
        }

        let modifiers = keystroke.modifiers;
        if modifiers.platform || modifiers.control || modifiers.alt || modifiers.function {
            return;
        }

        if keystroke.key == "backspace" {
            if self.pane_type_select(slot).prefix().is_empty() {
                return;
            }
            cx.stop_propagation();
            let prefix = self.pane_type_select_mut(slot).pop().to_string();
            self.jump_to_type_select_match(slot, &prefix, cx);
            return;
        }

        if keystroke.key == "space"
            && !modifiers.modified()
            && !self
                .pane_type_select(slot)
                .has_active_prefix(Instant::now())
        {
            cx.stop_propagation();
            self.state.focused_slot = slot;
            self.quick_look_selection(window, cx);
            return;
        }

        if let Some(key_char) = &keystroke.key_char
            && !key_char.chars().any(char::is_control)
        {
            cx.stop_propagation();
            self.extend_type_select(slot, key_char, Instant::now(), cx);
        }
    }

    pub(crate) fn extend_type_select(
        &mut self,
        slot: PaneSlot,
        typed: &str,
        now: Instant,
        cx: &mut Context<Self>,
    ) {
        self.pane_type_select_mut(slot).extend(typed, now);
        let mut prefix = self.pane_type_select(slot).prefix().to_string();
        let mut target = self.first_type_select_match(slot, &prefix);
        if target.is_none() && prefix.chars().count() > 1 {
            self.pane_type_select_mut(slot).restart(typed, now);
            prefix = typed.to_string();
            target = self.first_type_select_match(slot, &prefix);
        }
        match target {
            Some(index) => self.select_index(slot, index, cx),
            None => cx.notify(),
        }
    }

    fn jump_to_type_select_match(&mut self, slot: PaneSlot, prefix: &str, cx: &mut Context<Self>) {
        match self.first_type_select_match(slot, prefix) {
            Some(index) => self.select_index(slot, index, cx),
            None => cx.notify(),
        }
    }

    fn first_type_select_match(&self, slot: PaneSlot, prefix: &str) -> Option<usize> {
        let names = self.visible_names(slot);
        let from = self
            .selected_index(slot)
            .map(|index| index + 1)
            .unwrap_or(0);
        first_prefix_match(&names, from, prefix)
    }

    fn visible_names(&self, slot: PaneSlot) -> Vec<&str> {
        let Some(tab) = self.active_tab(slot) else {
            return Vec::new();
        };
        let show_hidden = tab.show_hidden;
        let query = self.filter_query(slot);
        let matcher = QueryMatcher::new(query);
        match &tab.target {
            PaneTarget::Empty => Vec::new(),
            PaneTarget::Local(local) => local
                .entries
                .iter()
                .filter(|entry| {
                    (show_hidden || !is_local_hidden(entry))
                        && (matcher.is_empty() || matcher.matches(&entry.name))
                })
                .map(|entry| entry.name.as_str())
                .collect(),
            PaneTarget::Remote(remote) => remote
                .pane
                .entries
                .iter()
                .filter(|entry| {
                    (show_hidden || !is_dotfile(&entry.name))
                        && (matcher.is_empty() || matcher.matches(&entry.name))
                })
                .map(|entry| entry.name.as_str())
                .collect(),
        }
    }

    pub(crate) fn navigate_focused(
        &mut self,
        op: HistoryOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.focused_tab() else {
            return;
        };
        let tab_id = tab.id;
        match tab.fs_side() {
            Some(FsSide::Local) => {
                self.navigate_tab_local(tab_id, LocalPath::new(String::new()), op, window, cx);
            }
            Some(FsSide::Remote) => {
                self.navigate_tab_remote(tab_id, RemotePath::new(String::new()), op, cx);
            }
            None => {}
        }
    }

    pub(crate) fn navigate_tab_local(
        &mut self,
        tab_id: TabId,
        path: LocalPath,
        op: HistoryOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.state.find_tab(tab_id) else {
            return;
        };
        let Some(local) = tab.local() else {
            return;
        };
        let current = local.path.clone();

        let target = match op {
            HistoryOp::Push => {
                let Some(tab) = self.state.find_tab_mut(tab_id) else {
                    return;
                };
                tab.nav
                    .push_navigating_from(current.as_ref().map(|p| p.as_str()), path.as_str());
                path
            }
            HistoryOp::Replace => path,
            HistoryOp::Back => {
                let Some(current_path) = current.as_ref() else {
                    return;
                };
                let Some(tab) = self.state.find_tab_mut(tab_id) else {
                    return;
                };
                let Some(target) = tab.nav.go_back(current_path.as_str()) else {
                    return;
                };
                LocalPath::new(target)
            }
            HistoryOp::Forward => {
                let Some(current_path) = current.as_ref() else {
                    return;
                };
                let Some(tab) = self.state.find_tab_mut(tab_id) else {
                    return;
                };
                let Some(target) = tab.nav.go_forward(current_path.as_str()) else {
                    return;
                };
                LocalPath::new(target)
            }
        };

        self.set_tab_local_path(tab_id, target, window, cx);
        if let Some(slot) = self.state.slot_of_active_tab(tab_id) {
            self.clear_filter(slot);
            self.pane_ui_mut(slot).selection_anchor = None;
        }
    }

    pub(crate) fn navigate_tab_remote(
        &mut self,
        tab_id: TabId,
        path: RemotePath,
        op: HistoryOp,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.state.find_tab(tab_id) else {
            return;
        };
        let Some(remote) = tab.remote() else {
            return;
        };
        let current = remote.pane.path.clone();

        let target = match op {
            HistoryOp::Push | HistoryOp::Replace => path,
            HistoryOp::Back => {
                let Some(target) = tab.nav.back.last() else {
                    return;
                };
                RemotePath::new(target.clone())
            }
            HistoryOp::Forward => {
                let Some(target) = tab.nav.forward.last() else {
                    return;
                };
                RemotePath::new(target.clone())
            }
        };

        if !self.request_remote_directory(tab_id, target.clone(), cx) {
            return;
        }

        match op {
            HistoryOp::Push => {
                if let Some(tab) = self.state.find_tab_mut(tab_id) {
                    tab.nav.push_navigating_from(
                        current.as_ref().map(|path| path.as_str()),
                        target.as_str(),
                    );
                }
            }
            HistoryOp::Replace => {}
            HistoryOp::Back => {
                if let Some(current_path) = current.as_ref()
                    && let Some(tab) = self.state.find_tab_mut(tab_id)
                {
                    debug_assert_eq!(
                        tab.nav.go_back(current_path.as_str()).as_deref(),
                        Some(target.as_str()),
                        "peeked remote back target must still be current",
                    );
                }
            }
            HistoryOp::Forward => {
                if let Some(current_path) = current.as_ref()
                    && let Some(tab) = self.state.find_tab_mut(tab_id)
                {
                    debug_assert_eq!(
                        tab.nav.go_forward(current_path.as_str()).as_deref(),
                        Some(target.as_str()),
                        "peeked remote forward target must still be current",
                    );
                }
            }
        }

        if let Some(slot) = self.state.slot_of_active_tab(tab_id) {
            self.clear_filter(slot);
            self.pane_ui_mut(slot).selection_anchor = None;
        }
    }

    pub(crate) fn pane_can_navigate_back(&self, slot: PaneSlot) -> bool {
        self.active_tab(slot).is_some_and(|tab| tab.nav.can_back())
    }

    pub(crate) fn pane_can_navigate_forward(&self, slot: PaneSlot) -> bool {
        self.active_tab(slot)
            .is_some_and(|tab| tab.nav.can_forward())
    }

    pub(crate) fn copy_focused_path(&mut self, cx: &mut Context<Self>) {
        let slot = self.state.focused_slot;
        let mut paths: Vec<String> = self
            .selected_fs_entries(slot)
            .iter()
            .map(|entry| entry.path.as_str().to_string())
            .collect();
        if paths.is_empty() {
            let folder = self.active_tab(slot).and_then(|tab| match &tab.target {
                PaneTarget::Empty => None,
                PaneTarget::Local(local) => local.path.as_ref().map(|p| p.as_str().to_string()),
                PaneTarget::Remote(remote) => {
                    remote.pane.path.as_ref().map(|p| p.as_str().to_string())
                }
            });
            paths.extend(folder);
        }
        let Some(first_path) = paths.first().cloned() else {
            return;
        };
        let message = if paths.len() == 1 {
            format!("Path copied: {first_path}")
        } else {
            format!("{} paths copied", paths.len())
        };
        cx.write_to_clipboard(ClipboardItem::new_string(paths.join("\n")));
        self.show_status(message.into(), cx);
        cx.notify();
    }

    pub(crate) fn copy_files(&mut self, cx: &mut Context<Self>) {
        let slot = self.state.focused_slot;
        let Some(source_tab_id) = self.state.pane(slot).active_tab_id() else {
            return;
        };
        let paths = self
            .selected_fs_entries(slot)
            .into_iter()
            .map(|entry| match entry.path {
                macsftp_core::FsPath::Local(path) => EntryPath::Local(path),
                macsftp_core::FsPath::Remote(path) => EntryPath::Remote(path),
            })
            .collect::<Vec<_>>();
        if paths.is_empty() {
            self.show_status("Select files or folders to copy.".into(), cx);
            return;
        }
        let text = paths
            .iter()
            .map(|path| match path {
                EntryPath::Local(path) => path.as_str().to_string(),
                EntryPath::Remote(path) => path.as_str().to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n");
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let count = paths.len();
        self.file_clipboard.set(source_tab_id, slot, paths);
        self.show_status(
            if count == 1 {
                "Copied 1 item.".into()
            } else {
                format!("Copied {count} items.").into()
            },
            cx,
        );
    }

    pub(crate) fn can_paste_into_slot(&self, target_slot: PaneSlot) -> bool {
        if self.file_clipboard.is_empty() {
            return false;
        }
        let Some(source_tab_id) = self.file_clipboard.source_tab_id() else {
            return false;
        };
        let Some(source_tab) = self.state.find_tab(source_tab_id) else {
            return false;
        };
        let Some(target_tab) = self.active_tab(target_slot) else {
            return false;
        };
        if source_tab.id == target_tab.id {
            return false;
        }
        match (source_tab.fs_side(), target_tab.fs_side()) {
            (Some(FsSide::Local), Some(FsSide::Remote)) => {
                connected_transfer_session(target_tab).is_some()
            }
            (Some(FsSide::Remote), Some(FsSide::Local)) => {
                connected_transfer_session(source_tab).is_some()
            }
            (Some(FsSide::Local), Some(FsSide::Local)) => {
                target_tab.local().is_some_and(|local| local.path.is_some())
            }
            (Some(FsSide::Remote), Some(FsSide::Remote)) => {
                connected_transfer_session(source_tab).is_some()
                    && connected_transfer_session(target_tab).is_some()
            }
            _ => false,
        }
    }

    pub(crate) fn paste_files(&mut self, cx: &mut Context<Self>) {
        let target_slot = self.state.focused_slot;
        if self.file_clipboard.is_empty() {
            self.show_status("Nothing to paste.".into(), cx);
            return;
        }
        let Some(source_tab_id) = self.file_clipboard.source_tab_id() else {
            self.show_status("Nothing to paste.".into(), cx);
            return;
        };
        let Some(source_side) = self
            .state
            .find_tab(source_tab_id)
            .and_then(|tab| tab.fs_side())
        else {
            self.show_status("The source tab is no longer open.".into(), cx);
            return;
        };
        let Some(target_tab) = self.active_tab(target_slot) else {
            return;
        };
        let target_tab_id = target_tab.id;
        let Some(target_side) = target_tab.fs_side() else {
            self.show_status(
                "Open a folder or connect to a server before pasting.".into(),
                cx,
            );
            return;
        };
        if source_tab_id == target_tab_id {
            let message = if self.file_clipboard.source_slot() == Some(target_slot) {
                "Those items are already in this folder. Copying within one folder is not supported yet."
            } else {
                "Those items are already in this tab. Copying within one folder is not supported yet."
            };
            self.show_status(message.into(), cx);
            return;
        }
        let copied = self.file_clipboard.paths().to_vec();
        match (source_side, target_side) {
            (FsSide::Local, FsSide::Remote) => {
                let sources: Vec<LocalPath> = copied
                    .iter()
                    .filter_map(|path| match path {
                        EntryPath::Local(local) => Some(local.clone()),
                        EntryPath::Remote(_) => None,
                    })
                    .collect();
                if sources.is_empty() {
                    self.show_status("Nothing to paste.".into(), cx);
                    return;
                }
                self.begin_upload_between(source_tab_id, target_tab_id, sources, cx);
            }
            (FsSide::Remote, FsSide::Local) => {
                let sources: Vec<RemotePath> = copied
                    .iter()
                    .filter_map(|path| match path {
                        EntryPath::Remote(remote) => Some(remote.clone()),
                        EntryPath::Local(_) => None,
                    })
                    .collect();
                if sources.is_empty() {
                    self.show_status("Nothing to paste.".into(), cx);
                    return;
                }
                self.begin_download_between(source_tab_id, target_tab_id, sources, cx);
            }
            (FsSide::Local, FsSide::Local) => {
                let sources: Vec<LocalPath> = copied
                    .iter()
                    .filter_map(|path| match path {
                        EntryPath::Local(local) => Some(local.clone()),
                        EntryPath::Remote(_) => None,
                    })
                    .collect();
                if sources.is_empty() {
                    self.show_status("Nothing to paste.".into(), cx);
                    return;
                }
                self.begin_local_copy_between(source_tab_id, target_tab_id, sources, cx);
            }
            (FsSide::Remote, FsSide::Remote) => {
                let sources: Vec<RemotePath> = copied
                    .iter()
                    .filter_map(|path| match path {
                        EntryPath::Remote(remote) => Some(remote.clone()),
                        EntryPath::Local(_) => None,
                    })
                    .collect();
                if sources.is_empty() {
                    self.show_status("Nothing to paste.".into(), cx);
                    return;
                }
                self.begin_remote_transfer_between(source_tab_id, target_tab_id, sources, cx);
            }
        }
    }

    pub(crate) fn toggle_selection_at(
        &mut self,
        slot: PaneSlot,
        visible_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.entry_path_at(slot, visible_index) else {
            return;
        };
        self.pane_ui_mut(slot).selection_anchor = Some(path.clone());
        if let Some(tab) = self.active_tab_mut(slot) {
            if let Some(position) = tab.selection.selected_paths.iter().position(|p| p == &path) {
                tab.selection.selected_paths.remove(position);
            } else {
                tab.selection.selected_paths.push(path);
            }
        }
        cx.notify();
    }

    pub(crate) fn on_row_clicked(
        &mut self,
        slot: PaneSlot,
        index: usize,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(slot, window, cx);
        if event.click_count() >= 2 {
            self.open_entry_at(slot, index, window, cx);
        } else {
            let modifiers = event.modifiers();
            if modifiers.shift {
                self.extend_selection_to(slot, index, cx);
            } else if modifiers.platform || modifiers.secondary(cx) {
                self.toggle_selection_at(slot, index, cx);
            } else {
                self.select_index(slot, index, cx);
            }
        }
    }

    /// Cancel an in-flight connect/reconnect (or host-key wait) for `tab_id`.
    pub(crate) fn cancel_connect_for_tab(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(remote) = self.state.find_tab(tab_id).and_then(|tab| tab.remote()) else {
            return;
        };
        match &remote.connection {
            ConnectionState::AwaitingHostKey { request_id, .. } => {
                let request_id = *request_id;
                self.reject_host_key(request_id, window, cx);
                return;
            }
            ConnectionState::Connecting { .. } | ConnectionState::Reconnecting { .. } => {}
            _ => return,
        }
        if !self.send_command(AppCommand::DisconnectTab { tab_id }, cx) {
            return;
        }
        if let Some(tab) = self.state.find_tab_mut(tab_id) {
            tab.disconnect(DisconnectReason::UserRequested);
            if let Some(remote) = tab.remote_mut() {
                remote.pane.entries.clear();
                remote.pane.path = None;
                remote.pane.is_refreshing = false;
                remote.pane.error = None;
            }
        }
        self.drain_expired_modals();
        self.focus_pane(self.state.focused_slot, window, cx);
        cx.notify();
    }
}

impl crate::workspace::Workspace {
    pub(crate) fn copy_recent_endpoint(&mut self, recent_id: u64, cx: &mut Context<Self>) {
        let Some(endpoint) = cx
            .resources()
            .recents
            .entries()
            .iter()
            .find(|entry| entry.id == recent_id)
            .map(|entry| format!("{}@{}:{}", entry.username, entry.host, entry.port))
        else {
            return;
        };
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(endpoint.clone()));
        self.show_status(format!("Endpoint copied: {endpoint}").into(), cx);
    }

    pub(crate) fn forget_recent_connection(&mut self, recent_id: u64, cx: &mut Context<Self>) {
        match cx.resources_mut().recents.forget(recent_id) {
            Ok(true) => {
                self.show_status("Removed from Recent Connections.".into(), cx);
                cx.refresh_windows();
            }
            Ok(false) => {}
            Err(error) => {
                warn!(%error, "could not forget a recent connection");
                self.show_status(
                    "The recent connection couldn’t be removed. Try again.".into(),
                    cx,
                );
            }
        }
    }
}

/// The divider between the left and right panes.
pub(crate) fn render_pane_divider(theme: &macsftp_ui::Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id("pane-divider")
        .debug_selector(|| "pane-divider".into())
        .flex_none()
        .w(pane_split::DIVIDER_WIDTH)
        .h_full()
        .relative()
        .cursor_col_resize()
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(pane_split::DIVIDER_WIDTH / 2.0 - pane_split::DIVIDER_RULE_WIDTH / 2.0)
                .w(pane_split::DIVIDER_RULE_WIDTH)
                .bg(theme.colors.border),
        )
}
