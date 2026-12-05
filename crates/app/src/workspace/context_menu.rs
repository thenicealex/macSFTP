//! Native (AppKit) context menus for local and remote file panes.
//!
//! The menu model is plain data ([`NativeMenu`]), so the item set is unit
//! tested without a window; only [`macsftp_native_menu::show`] touches AppKit.
//! The presenter keeps the GPUI window unborrowed while NSMenu tracks the
//! mouse and dispatches the selected item through the focused pane.

use gpui_kit::base::input::NativeMenu;
use gpui_kit::{Context, Pixels, Point, Window};
use macsftp_core::{FileKind, FsSide, PaneSlot, PaneTarget, TabId};
use tracing::warn;

use crate::app_actions::{
    CloseTabContextAction, ConnectRecent, CopyFiles, CopyPath, CopyRecentEndpoint, DeleteSelection,
    DownloadSelection, ForgetRecent, MoveTabContextAction, NewFolder, NewTabInSlotAction,
    OpenSelectedEntry, PasteFiles, RefreshPane, RenameEntry, ShowInFinder, SwitchTabToLocalAction,
    ToggleHiddenFiles, TransferSelection, UploadSelection,
};
use crate::workspace::Workspace;
use crate::workspace::helpers::connected_transfer_session;

/// What the user targeted inside a file pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextMenuTarget {
    /// Blank area below the listing.
    Background,
    /// A listing row; the kind picks the open-vs-edit wording.
    Entry(FileKind),
}

/// Build the pane context menu.
///
/// HIG conventions: primary action first, the destructive item in its own
/// group, an ellipsis on items that still ask for input or confirmation, and
/// commands that exist but are unavailable right now are disabled instead of
/// hidden. `self_connected` gates single-pane remote actions, while
/// `can_transfer_to_opposite` gates cross-pane Upload/Download/Copy/Transfer
/// independently (e.g., a connected remote pane opposite a disconnected remote
/// pane keeps local file operations enabled while disabling cross-pane transfer).
pub(crate) fn file_context_menu(
    side: FsSide,
    target: ContextMenuTarget,
    self_connected: bool,
    can_transfer_to_opposite: bool,
    opposite_side: Option<FsSide>,
    can_paste: bool,
    show_hidden_files: bool,
) -> NativeMenu {
    let hidden_label = if show_hidden_files {
        "Hide Hidden Files"
    } else {
        "Show Hidden Files"
    };
    match (side, target) {
        (_, ContextMenuTarget::Background) => {
            let enabled = side == FsSide::Local || self_connected;
            NativeMenu::new()
                .menu_with_disabled("New Folder…", !enabled, Box::new(NewFolder))
                .separator()
                .menu_with_disabled("Refresh", !enabled, Box::new(RefreshPane))
                .separator()
                .menu(hidden_label, Box::new(ToggleHiddenFiles))
        }
        (FsSide::Local, ContextMenuTarget::Entry(_)) => {
            let menu = NativeMenu::new()
                .menu("Open", Box::new(OpenSelectedEntry))
                .separator();
            let menu = if opposite_side == Some(FsSide::Local) {
                menu.menu_with_disabled(
                    "Copy to Opposite Pane",
                    !can_transfer_to_opposite,
                    Box::new(TransferSelection),
                )
            } else {
                menu.menu_with_disabled(
                    "Upload",
                    !can_transfer_to_opposite,
                    Box::new(UploadSelection),
                )
            };
            menu.separator()
                .menu("Rename…", Box::new(RenameEntry))
                .menu("New Folder…", Box::new(NewFolder))
                .separator()
                .menu("Delete…", Box::new(DeleteSelection))
                .separator()
                .menu("Copy", Box::new(CopyFiles))
                .menu_with_disabled("Paste", !can_paste, Box::new(PasteFiles))
                .separator()
                .menu("Copy Path", Box::new(CopyPath))
                .menu("Show in Finder", Box::new(ShowInFinder))
                .separator()
                .menu(hidden_label, Box::new(ToggleHiddenFiles))
        }
        (FsSide::Remote, ContextMenuTarget::Entry(kind)) => {
            let open_label = match kind {
                FileKind::Directory | FileKind::Symlink => "Open",
                _ => "Open for Editing",
            };
            let menu = NativeMenu::new()
                .menu_with_disabled(open_label, !self_connected, Box::new(OpenSelectedEntry))
                .separator();
            let menu = if opposite_side == Some(FsSide::Remote) {
                menu.menu_with_disabled(
                    "Transfer to Opposite Pane",
                    !can_transfer_to_opposite,
                    Box::new(TransferSelection),
                )
            } else {
                menu.menu_with_disabled(
                    "Download",
                    !can_transfer_to_opposite,
                    Box::new(DownloadSelection),
                )
            };
            menu.separator()
                .menu_with_disabled("Rename…", !self_connected, Box::new(RenameEntry))
                .menu_with_disabled("New Folder…", !self_connected, Box::new(NewFolder))
                .separator()
                .menu_with_disabled("Delete…", !self_connected, Box::new(DeleteSelection))
                .separator()
                .menu("Copy", Box::new(CopyFiles))
                .menu_with_disabled("Paste", !can_paste || !self_connected, Box::new(PasteFiles))
                .separator()
                .menu("Copy Path", Box::new(CopyPath))
                .separator()
                .menu(hidden_label, Box::new(ToggleHiddenFiles))
        }
    }
}

/// Build the native context menu for one pane tab.
///
/// Follows the same HIG rules as [`file_context_menu`]: unavailable commands
/// stay visible and disabled rather than shifting menu order, and `Close Tab`
/// sits in its own trailing group.
pub(crate) fn tab_context_menu(
    tab_id: TabId,
    slot: PaneSlot,
    is_local: bool,
    is_sole_empty: bool,
) -> NativeMenu {
    let move_label = match slot {
        PaneSlot::Left => "Move to Right Pane",
        PaneSlot::Right => "Move to Left Pane",
    };
    NativeMenu::new()
        .menu_with_disabled(
            move_label,
            is_sole_empty,
            Box::new(MoveTabContextAction {
                tab_id: tab_id.0,
                target_slot: slot.opposite(),
            }),
        )
        .menu_with_disabled(
            "Switch to Local Files",
            is_local,
            Box::new(SwitchTabToLocalAction { tab_id: tab_id.0 }),
        )
        .menu("New Tab", Box::new(NewTabInSlotAction { slot }))
        .separator()
        .menu_with_disabled(
            "Close Tab",
            is_sole_empty,
            Box::new(CloseTabContextAction { tab_id: tab_id.0 }),
        )
}

impl Workspace {
    /// Select the row under the pointer (Transmit-style right-click semantics)
    /// and present the native context menu for `slot` at `position`.
    pub(crate) fn show_file_context_menu(
        &mut self,
        slot: PaneSlot,
        entry_index: Option<usize>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(slot, window, cx);
        if let Some(index) = entry_index {
            self.select_index(slot, index, cx);
        }
        let Some(tab) = self.active_tab(slot) else {
            return;
        };
        let Some(side) = tab.fs_side() else {
            return;
        };
        let self_connected = side == FsSide::Local || connected_transfer_session(tab).is_some();
        let show_hidden_files = tab.show_hidden;
        let can_transfer_to_opposite = self.can_transfer_between_active_panes();
        let opposite_side = self
            .active_tab(slot.opposite())
            .and_then(|opposite| opposite.fs_side());
        let can_paste = self.can_paste_into_slot(slot);
        let target = match entry_index.and_then(|index| self.entry_kind_at(slot, index)) {
            Some(kind) => ContextMenuTarget::Entry(kind),
            None => ContextMenuTarget::Background,
        };
        let menu = file_context_menu(
            side,
            target,
            self_connected,
            can_transfer_to_opposite,
            opposite_side,
            can_paste,
            show_hidden_files,
        );
        if let Err(error) = macsftp_native_menu::show(menu, position, window, cx) {
            warn!(%error, "could not present the file context menu");
        }
    }

    /// Present the recent-connection row menu: reconnect, copy the endpoint,
    /// or forget the entry.
    pub(crate) fn show_recent_context_menu(
        &mut self,
        recent_id: u64,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let menu = NativeMenu::new()
            .menu("Connect", Box::new(ConnectRecent { id: recent_id }))
            .menu(
                "Copy user@host:port",
                Box::new(CopyRecentEndpoint { id: recent_id }),
            )
            .separator()
            .menu(
                "Remove from Recent Connections",
                Box::new(ForgetRecent { id: recent_id }),
            );
        if let Err(error) = macsftp_native_menu::show(menu, position, window, cx) {
            warn!(%error, "could not present the recent connections menu");
        }
    }

    /// Present the native context menu for a tab in `slot`.
    pub(crate) fn show_tab_context_menu(
        &mut self,
        slot: PaneSlot,
        tab_id: TabId,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.state.pane(slot);
        let Some(tab) = pane.find_tab(tab_id) else {
            return;
        };
        let is_local = tab.local().is_some();
        let is_sole_empty = pane.tabs().len() == 1 && tab.is_empty();
        let menu = tab_context_menu(tab_id, slot, is_local, is_sole_empty);
        if let Err(error) = macsftp_native_menu::show(menu, position, window, cx) {
            warn!(%error, "could not present the tab context menu");
        }
    }

    /// Kind of the entry at a visible index, used for menu item wording.
    fn entry_kind_at(&self, slot: PaneSlot, visible_index: usize) -> Option<FileKind> {
        let real_index = self.real_index_at(slot, visible_index)?;
        let tab = self.active_tab(slot)?;
        match &tab.target {
            PaneTarget::Empty => None,
            PaneTarget::Local(local) => local.entries.get(real_index).map(|entry| entry.kind),
            PaneTarget::Remote(remote) => {
                remote.pane.entries.get(real_index).map(|entry| entry.kind)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::Action;
    use gpui_kit::base::input::NativeMenuItem;

    /// `(label, disabled)` per item; separators have no label.
    fn layout(menu: &NativeMenu) -> Vec<(Option<&str>, bool)> {
        menu.items
            .iter()
            .map(|item| match item {
                NativeMenuItem::Separator => (None, false),
                NativeMenuItem::Action {
                    label, disabled, ..
                } => (Some(label.as_ref()), *disabled),
            })
            .collect()
    }

    fn assert_action<A: Action + 'static>(menu: &NativeMenu, label: &str) {
        let item = menu
            .items
            .iter()
            .find(|item| matches!(item, NativeMenuItem::Action { label: item_label, .. } if item_label.as_ref() == label))
            .unwrap_or_else(|| panic!("menu must contain {label}"));
        let NativeMenuItem::Action { action, .. } = item else {
            panic!("{label} must be an action item");
        };
        assert!(
            action.as_any().is::<A>(),
            "{label} must dispatch {}",
            std::any::type_name::<A>()
        );
    }

    #[test]
    fn local_directory_menu_groups_open_transfer_edit_delete_and_path() {
        let menu = file_context_menu(
            FsSide::Local,
            ContextMenuTarget::Entry(FileKind::Directory),
            true,
            true,
            Some(FsSide::Remote),
            true,
            false,
        );
        assert_eq!(
            layout(&menu),
            vec![
                (Some("Open"), false),
                (None, false),
                (Some("Upload"), false),
                (None, false),
                (Some("Rename…"), false),
                (Some("New Folder…"), false),
                (None, false),
                (Some("Delete…"), false),
                (None, false),
                (Some("Copy"), false),
                (Some("Paste"), false),
                (None, false),
                (Some("Copy Path"), false),
                (Some("Show in Finder"), false),
                (None, false),
                (Some("Show Hidden Files"), false),
            ]
        );
        assert_action::<OpenSelectedEntry>(&menu, "Open");
        assert_action::<UploadSelection>(&menu, "Upload");
        assert_action::<RenameEntry>(&menu, "Rename…");
        assert_action::<NewFolder>(&menu, "New Folder…");
        assert_action::<DeleteSelection>(&menu, "Delete…");
        assert_action::<CopyPath>(&menu, "Copy Path");
        assert_action::<ShowInFinder>(&menu, "Show in Finder");
        assert_action::<ToggleHiddenFiles>(&menu, "Show Hidden Files");
    }

    #[test]
    fn local_file_menu_leads_with_open() {
        let menu = file_context_menu(
            FsSide::Local,
            ContextMenuTarget::Entry(FileKind::File),
            true,
            true,
            Some(FsSide::Remote),
            true,
            false,
        );
        assert_eq!(layout(&menu)[0], (Some("Open"), false));
        assert_action::<OpenSelectedEntry>(&menu, "Open");
        assert_action::<UploadSelection>(&menu, "Upload");
    }

    #[test]
    fn local_to_local_menu_offers_copy_to_opposite_pane() {
        let menu = file_context_menu(
            FsSide::Local,
            ContextMenuTarget::Entry(FileKind::File),
            true,
            true,
            Some(FsSide::Local),
            true,
            false,
        );
        assert_eq!(layout(&menu)[0], (Some("Open"), false));
        assert_eq!(layout(&menu)[2], (Some("Copy to Opposite Pane"), false));
        assert_action::<TransferSelection>(&menu, "Copy to Opposite Pane");
        assert_action::<PasteFiles>(&menu, "Paste");
    }

    #[test]
    fn remote_file_menu_opens_for_editing_and_keeps_local_only_items_out() {
        let menu = file_context_menu(
            FsSide::Remote,
            ContextMenuTarget::Entry(FileKind::File),
            true,
            true,
            Some(FsSide::Local),
            true,
            true,
        );
        assert_eq!(
            layout(&menu),
            vec![
                (Some("Open for Editing"), false),
                (None, false),
                (Some("Download"), false),
                (None, false),
                (Some("Rename…"), false),
                (Some("New Folder…"), false),
                (None, false),
                (Some("Delete…"), false),
                (None, false),
                (Some("Copy"), false),
                (Some("Paste"), false),
                (None, false),
                (Some("Copy Path"), false),
                (None, false),
                (Some("Hide Hidden Files"), false),
            ]
        );
        assert_action::<OpenSelectedEntry>(&menu, "Open for Editing");
        assert_action::<DownloadSelection>(&menu, "Download");
        assert_action::<ToggleHiddenFiles>(&menu, "Hide Hidden Files");
        assert!(
            layout(&menu)
                .iter()
                .all(|(label, _)| *label != Some("Show in Finder")),
            "Show in Finder only reveals local paths"
        );
    }

    #[test]
    fn disconnected_remote_menu_disables_session_commands_but_keeps_copy_path() {
        let menu = file_context_menu(
            FsSide::Remote,
            ContextMenuTarget::Entry(FileKind::Directory),
            false,
            false,
            Some(FsSide::Local),
            true,
            false,
        );
        for (label, disabled) in layout(&menu) {
            match label {
                Some("Copy Path") => assert!(!disabled, "Copy Path works offline"),
                Some("Copy") => assert!(!disabled, "Copy works offline"),
                Some("Show Hidden Files") => {
                    assert!(!disabled, "Show Hidden Files works offline")
                }
                Some(_) => assert!(disabled, "{label:?} needs the session"),
                None => {}
            }
        }
    }

    #[test]
    fn remote_to_remote_menu_offers_transfer_to_opposite_pane() {
        let enabled = file_context_menu(
            FsSide::Remote,
            ContextMenuTarget::Entry(FileKind::File),
            true,
            true,
            Some(FsSide::Remote),
            true,
            false,
        );
        assert_eq!(layout(&enabled)[0], (Some("Open for Editing"), false));
        assert_eq!(
            layout(&enabled)[2],
            (Some("Transfer to Opposite Pane"), false)
        );
        assert_action::<TransferSelection>(&enabled, "Transfer to Opposite Pane");
        assert_action::<PasteFiles>(&enabled, "Paste");

        let opposite_disconnected = file_context_menu(
            FsSide::Remote,
            ContextMenuTarget::Entry(FileKind::File),
            true,
            false,
            Some(FsSide::Remote),
            false,
            false,
        );
        for (label, disabled) in layout(&opposite_disconnected) {
            match label {
                Some("Transfer to Opposite Pane") | Some("Paste") => {
                    assert!(
                        disabled,
                        "{label:?} requires opposite Remote pane to be connected / clipboard"
                    )
                }
                Some(_) => assert!(
                    !disabled,
                    "{label:?} must stay enabled for connected remote"
                ),
                None => {}
            }
        }
    }

    #[test]
    fn local_upload_waits_for_a_remote_session() {
        let disconnected = file_context_menu(
            FsSide::Local,
            ContextMenuTarget::Entry(FileKind::File),
            true,
            false,
            Some(FsSide::Remote),
            true,
            false,
        );
        assert_eq!(layout(&disconnected)[0], (Some("Open"), false));
        assert_eq!(layout(&disconnected)[2], (Some("Upload"), true));
    }

    #[test]
    fn paste_waits_for_a_copied_selection() {
        let menu = file_context_menu(
            FsSide::Local,
            ContextMenuTarget::Entry(FileKind::File),
            true,
            true,
            Some(FsSide::Remote),
            false,
            false,
        );
        for (label, disabled) in layout(&menu) {
            match label {
                Some("Paste") => assert!(disabled, "nothing is copied yet"),
                Some("Copy") => assert!(!disabled, "Copy only needs the selection"),
                _ => {}
            }
        }
        assert_action::<CopyFiles>(&menu, "Copy");
        assert_action::<PasteFiles>(&menu, "Paste");
    }

    #[test]
    fn background_menu_offers_new_folder_then_refresh_and_hidden_toggle() {
        let menu = file_context_menu(
            FsSide::Local,
            ContextMenuTarget::Background,
            true,
            false,
            None,
            true,
            false,
        );
        assert_eq!(
            layout(&menu),
            vec![
                (Some("New Folder…"), false),
                (None, false),
                (Some("Refresh"), false),
                (None, false),
                (Some("Show Hidden Files"), false),
            ]
        );
        assert_action::<NewFolder>(&menu, "New Folder…");
        assert_action::<RefreshPane>(&menu, "Refresh");
        assert_action::<ToggleHiddenFiles>(&menu, "Show Hidden Files");

        let offline = file_context_menu(
            FsSide::Remote,
            ContextMenuTarget::Background,
            false,
            false,
            Some(FsSide::Local),
            true,
            true,
        );
        assert_eq!(
            layout(&offline),
            vec![
                (Some("New Folder…"), true),
                (None, false),
                (Some("Refresh"), true),
                (None, false),
                (Some("Hide Hidden Files"), false),
            ],
            "a disconnected remote pane disables session commands while keeping hidden-files toggle enabled"
        );
        assert_action::<ToggleHiddenFiles>(&offline, "Hide Hidden Files");
    }

    #[test]
    fn tab_context_menu_reflects_slot_endpoint_and_sole_empty_invariants() {
        let sole_empty_right = tab_context_menu(TabId(2), PaneSlot::Right, false, true);
        assert_eq!(
            layout(&sole_empty_right),
            vec![
                (Some("Move to Left Pane"), true),
                (Some("Switch to Local Files"), false),
                (Some("New Tab"), false),
                (None, false),
                (Some("Close Tab"), true),
            ]
        );
        assert_action::<MoveTabContextAction>(&sole_empty_right, "Move to Left Pane");
        assert_action::<SwitchTabToLocalAction>(&sole_empty_right, "Switch to Local Files");
        assert_action::<NewTabInSlotAction>(&sole_empty_right, "New Tab");
        assert_action::<CloseTabContextAction>(&sole_empty_right, "Close Tab");

        let local_left = tab_context_menu(TabId(1), PaneSlot::Left, true, false);
        assert_eq!(
            layout(&local_left),
            vec![
                (Some("Move to Right Pane"), false),
                (Some("Switch to Local Files"), true),
                (Some("New Tab"), false),
                (None, false),
                (Some("Close Tab"), false),
            ]
        );

        let remote_left = tab_context_menu(TabId(3), PaneSlot::Left, false, false);
        assert_eq!(
            layout(&remote_left),
            vec![
                (Some("Move to Right Pane"), false),
                (Some("Switch to Local Files"), false),
                (Some("New Tab"), false),
                (None, false),
                (Some("Close Tab"), false),
            ]
        );
    }
}
