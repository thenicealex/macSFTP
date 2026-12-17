//! Native (AppKit) context menus for local and remote file panes.
//!
//! The menu model is plain data ([`RichMenu`] / [`NativeMenu`]), so the item
//! set is unit tested without a window; only [`macsftp_native_menu`] touches
//! AppKit. The presenter keeps the GPUI window unborrowed while NSMenu tracks
//! the mouse and dispatches the selected item through the focused pane.

use std::path::{Path, PathBuf};

use gpui_kit::base::input::NativeMenu;
use gpui_kit::{Context, Pixels, Point, Window};
use macsftp_core::{EntryPath, FileKind, FsSide, LocalPath, PaneSlot, PaneTarget, TabId};
use macsftp_native_menu::{RichMenu, RichMenuItem};
use macsftp_platform::OpenWithApplications;
use tracing::{debug, warn};

use crate::app_actions::{
    ChangePermissions, CloseTabContextAction, CompareSelectedFiles, ConnectRecent, CopyFiles,
    CopyPath, CopyRecentEndpoint, DeleteSelection, DownloadSelection, ForgetRecent,
    MoveTabContextAction, NewFolder, NewTabInSlotAction, OpenSelectedEntry,
    OpenWithApplicationContextAction, OpenWithOtherContextAction, PasteFiles, QuickLookSelection,
    RefreshPane, RenameEntry, SearchDirectory, ShowInFinder, SwitchTabToLocalAction,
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

/// Resolved data needed to render Finder-style "Open With" submenu items.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OpenWithMenuContext<'a> {
    pub(crate) file_path: &'a str,
    pub(crate) apps: &'a OpenWithApplications,
}

/// Only local files and symlinks support the Finder-style "Open With" submenu.
pub(crate) fn should_show_open_with(side: FsSide, target: ContextMenuTarget) -> bool {
    matches!(
        (side, target),
        (
            FsSide::Local,
            ContextMenuTarget::Entry(FileKind::File | FileKind::Symlink)
        )
    )
}

/// Build the Finder-style "Open With" submenu items for `file_path`.
pub(crate) fn build_open_with_items(
    file_path: &str,
    apps: &OpenWithApplications,
) -> Vec<RichMenuItem> {
    let mut items = Vec::new();
    if let Some(default_app) = &apps.default_app {
        items.push(RichMenuItem::Action {
            label: format!("{} (default)", default_app.display_name),
            disabled: false,
            icon_app_path: Some(default_app.app_path.clone()),
            action: Box::new(OpenWithApplicationContextAction {
                file_path: file_path.to_string(),
                app_path: default_app.app_path.to_string_lossy().into_owned(),
            }),
        });
    }
    if apps.default_app.is_some() && !apps.other_apps.is_empty() {
        items.push(RichMenuItem::Separator);
    }
    for app in &apps.other_apps {
        items.push(RichMenuItem::Action {
            label: app.display_name.clone(),
            disabled: false,
            icon_app_path: Some(app.app_path.clone()),
            action: Box::new(OpenWithApplicationContextAction {
                file_path: file_path.to_string(),
                app_path: app.app_path.to_string_lossy().into_owned(),
            }),
        });
    }
    if apps.default_app.is_some() || !apps.other_apps.is_empty() {
        items.push(RichMenuItem::Separator);
    }
    items.push(RichMenuItem::Action {
        label: "Other…".to_string(),
        disabled: false,
        icon_app_path: None,
        action: Box::new(OpenWithOtherContextAction {
            file_path: file_path.to_string(),
        }),
    });
    items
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
#[allow(clippy::too_many_arguments)]
pub(crate) fn file_context_menu(
    side: FsSide,
    target: ContextMenuTarget,
    self_connected: bool,
    can_transfer_to_opposite: bool,
    opposite_side: Option<FsSide>,
    can_paste: bool,
    show_hidden_files: bool,
    open_with: Option<OpenWithMenuContext<'_>>,
    can_compare_selected: bool,
) -> RichMenu {
    let hidden_label = if show_hidden_files {
        "Hide Hidden Files"
    } else {
        "Show Hidden Files"
    };
    match (side, target) {
        (_, ContextMenuTarget::Background) => {
            let enabled = side == FsSide::Local || self_connected;
            RichMenu::new()
                .action_with_options("New Folder…", !enabled, None, Box::new(NewFolder))
                .action_with_options("Search Folder…", !enabled, None, Box::new(SearchDirectory))
                .separator()
                .action_with_options("Refresh", !enabled, None, Box::new(RefreshPane))
                .separator()
                .action(hidden_label, Box::new(ToggleHiddenFiles))
        }
        (FsSide::Local, ContextMenuTarget::Entry(kind)) => {
            let mut menu = RichMenu::new().action("Open", Box::new(OpenSelectedEntry));
            if should_show_open_with(side, ContextMenuTarget::Entry(kind))
                && let Some(open_with) = open_with
            {
                menu = menu.submenu(
                    "Open With",
                    false,
                    build_open_with_items(open_with.file_path, open_with.apps),
                );
            }
            if kind == FileKind::File {
                menu = menu.action("Quick Look", Box::new(QuickLookSelection));
            }
            let menu = menu.separator();
            let menu = if opposite_side == Some(FsSide::Local) {
                menu.action_with_options(
                    "Copy to Opposite Pane",
                    !can_transfer_to_opposite,
                    None,
                    Box::new(TransferSelection),
                )
            } else {
                menu.action_with_options(
                    "Upload",
                    !can_transfer_to_opposite,
                    None,
                    Box::new(UploadSelection),
                )
            };
            let menu = if kind == FileKind::File {
                menu.action_with_options(
                    "Compare Selected Files",
                    !can_compare_selected,
                    None,
                    Box::new(CompareSelectedFiles),
                )
            } else {
                menu
            };
            menu.separator()
                .action("Rename…", Box::new(RenameEntry))
                .action("New Folder…", Box::new(NewFolder))
                .action("Permissions…", Box::new(ChangePermissions))
                .separator()
                .action("Delete…", Box::new(DeleteSelection))
                .separator()
                .action("Copy", Box::new(CopyFiles))
                .action_with_options("Paste", !can_paste, None, Box::new(PasteFiles))
                .separator()
                .action("Copy Path", Box::new(CopyPath))
                .action("Show in Finder", Box::new(ShowInFinder))
                .separator()
                .action(hidden_label, Box::new(ToggleHiddenFiles))
        }
        (FsSide::Remote, ContextMenuTarget::Entry(kind)) => {
            let open_label = match kind {
                FileKind::Directory | FileKind::Symlink => "Open",
                _ => "Open for Editing",
            };
            let mut menu = RichMenu::new().action_with_options(
                open_label,
                !self_connected,
                None,
                Box::new(OpenSelectedEntry),
            );
            if kind == FileKind::File {
                menu = menu.action_with_options(
                    "Quick Look",
                    !self_connected,
                    None,
                    Box::new(QuickLookSelection),
                );
            }
            let menu = menu.separator();
            let menu = if opposite_side == Some(FsSide::Remote) {
                menu.action_with_options(
                    "Transfer to Opposite Pane",
                    !can_transfer_to_opposite,
                    None,
                    Box::new(TransferSelection),
                )
            } else {
                menu.action_with_options(
                    "Download",
                    !can_transfer_to_opposite,
                    None,
                    Box::new(DownloadSelection),
                )
            };
            let menu = if kind == FileKind::File {
                menu.action_with_options(
                    "Compare Selected Files",
                    !can_compare_selected,
                    None,
                    Box::new(CompareSelectedFiles),
                )
            } else {
                menu
            };
            menu.separator()
                .action_with_options("Rename…", !self_connected, None, Box::new(RenameEntry))
                .action_with_options("New Folder…", !self_connected, None, Box::new(NewFolder))
                .action_with_options(
                    "Permissions…",
                    !self_connected,
                    None,
                    Box::new(ChangePermissions),
                )
                .separator()
                .action_with_options("Delete…", !self_connected, None, Box::new(DeleteSelection))
                .separator()
                .action("Copy", Box::new(CopyFiles))
                .action_with_options(
                    "Paste",
                    !can_paste || !self_connected,
                    None,
                    Box::new(PasteFiles),
                )
                .separator()
                .action("Copy Path", Box::new(CopyPath))
                .separator()
                .action(hidden_label, Box::new(ToggleHiddenFiles))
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
        self.context_menu_request_id = self.context_menu_request_id.wrapping_add(1);
        let request_id = self.context_menu_request_id;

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
        let tab_id = tab.id;
        let entry_info = entry_index.and_then(|index| self.entry_info_at(slot, index));
        let target = match entry_info.as_ref() {
            Some((kind, _)) => ContextMenuTarget::Entry(*kind),
            None => ContextMenuTarget::Background,
        };

        if should_show_open_with(side, target)
            && let Some((_, Some(file_path))) = entry_info
        {
            let lister = crate::workspace::open_with_apps_lister();
            let query_path = PathBuf::from(file_path.as_str());
            let apps_task = cx
                .background_executor()
                .spawn(async move { (lister)(&query_path) });
            cx.spawn_in(window, async move |workspace, cx| {
                let apps_result = apps_task.await;
                if let Err(error) = workspace.update_in(cx, |workspace, window, cx| {
                    if !workspace
                        .is_context_menu_request_current(request_id, slot, tab_id, &file_path)
                    {
                        return;
                    }
                    let apps = match apps_result {
                        Ok(apps) => apps,
                        Err(error) => {
                            warn!(
                                %error,
                                "could not list Open With applications; falling back to Other"
                            );
                            OpenWithApplications::default()
                        }
                    };
                    let Some(menu) = workspace.build_file_context_menu(
                        slot,
                        target,
                        Some(OpenWithMenuContext {
                            file_path: file_path.as_str(),
                            apps: &apps,
                        }),
                    ) else {
                        return;
                    };
                    if let Err(error) =
                        crate::workspace::present_rich_menu(menu, position, window, cx)
                    {
                        warn!(%error, "could not present the file context menu");
                    }
                }) {
                    debug!(%error, "workspace closed before Open With menu query completed");
                }
            })
            .detach();
            return;
        }

        let Some(menu) = self.build_file_context_menu(slot, target, None) else {
            return;
        };
        if let Err(error) = crate::workspace::present_rich_menu(menu, position, window, cx) {
            warn!(%error, "could not present the file context menu");
        }
    }

    fn build_file_context_menu(
        &self,
        slot: PaneSlot,
        target: ContextMenuTarget,
        open_with: Option<OpenWithMenuContext<'_>>,
    ) -> Option<RichMenu> {
        let tab = self.active_tab(slot)?;
        let side = tab.fs_side()?;
        let self_connected = side == FsSide::Local || connected_transfer_session(tab).is_some();
        let show_hidden_files = tab.show_hidden;
        let can_transfer_to_opposite = self.can_transfer_between_active_panes();
        let opposite_side = self
            .active_tab(slot.opposite())
            .and_then(|opposite| opposite.fs_side());
        let can_paste = self.can_paste_into_slot(slot);
        let can_compare_selected = self.can_compare_selected_files();
        Some(file_context_menu(
            side,
            target,
            self_connected,
            can_transfer_to_opposite,
            opposite_side,
            can_paste,
            show_hidden_files,
            open_with,
            can_compare_selected,
        ))
    }

    fn is_context_menu_request_current(
        &self,
        request_id: u64,
        slot: PaneSlot,
        tab_id: TabId,
        file_path: &LocalPath,
    ) -> bool {
        if self.context_menu_request_id != request_id {
            return false;
        }
        let Some(tab) = self.active_tab(slot) else {
            return false;
        };
        if tab.id != tab_id {
            return false;
        }
        let Some(local) = tab.local() else {
            return false;
        };
        let selected_matches = tab.selection.selected_paths.len() == 1
            && matches!(
                tab.selection.selected_paths.first(),
                Some(EntryPath::Local(selected)) if selected == file_path
            );
        let entry_present = local.entries.iter().any(|entry| &entry.path == file_path);
        selected_matches && entry_present
    }

    /// Launch a specific application for a local file targeted by "Open With".
    pub(crate) fn open_local_path_with_application(
        &mut self,
        file_path: &Path,
        app_path: &Path,
        cx: &mut Context<Self>,
    ) {
        let file_path = file_path.to_path_buf();
        let app_path = app_path.to_path_buf();
        let opener = crate::workspace::application_path_opener();
        let task = cx
            .background_executor()
            .spawn(async move { opener(&file_path, &app_path) });
        let workspace = cx.entity().downgrade();
        cx.spawn(async move |_app, cx| {
            let result = task.await;
            if let Err(error) = result {
                warn!(%error, "could not open local file with application");
                if let Err(update_error) = workspace.update(cx, |workspace, cx| {
                    workspace.show_status(
                        format!("Couldn’t open with application: {error}").into(),
                        cx,
                    );
                }) {
                    debug!(%update_error, "workspace closed before Open With launch failed");
                }
            }
        })
        .detach();
    }

    /// Present the native macOS application picker for "Open With ▸ Other…".
    pub(crate) fn open_local_path_with_other(
        &mut self,
        file_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = cx.entity().downgrade();
        if let Err(error) =
            macsftp_native_menu::pick_application(window, cx, move |selected_app, _window, cx| {
                let Some(app_path) = selected_app else {
                    return;
                };
                if let Err(update_error) = workspace.update(cx, |workspace, cx| {
                    workspace.open_local_path_with_application(
                        Path::new(&file_path),
                        &app_path,
                        cx,
                    );
                }) {
                    debug!(
                        error = %update_error,
                        "workspace closed before Open With application picker completed"
                    );
                }
            })
        {
            warn!(%error, "could not present application picker for Open With");
            self.show_status(
                format!("Couldn’t open application chooser: {error}").into(),
                cx,
            );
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
        self.context_menu_request_id = self.context_menu_request_id.wrapping_add(1);
        let menu = NativeMenu::new()
            .menu(
                "Connect",
                Box::new(ConnectRecent {
                    id: recent_id,
                    slot: self.state.focused_slot,
                }),
            )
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
        self.context_menu_request_id = self.context_menu_request_id.wrapping_add(1);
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

    /// Kind (and local path, when local) of the entry at a visible index.
    fn entry_info_at(
        &self,
        slot: PaneSlot,
        visible_index: usize,
    ) -> Option<(FileKind, Option<LocalPath>)> {
        let real_index = self.real_index_at(slot, visible_index)?;
        let tab = self.active_tab(slot)?;
        match &tab.target {
            PaneTarget::Empty => None,
            PaneTarget::Local(local) => local
                .entries
                .get(real_index)
                .map(|entry| (entry.kind, Some(entry.path.clone()))),
            PaneTarget::Remote(remote) => remote
                .pane
                .entries
                .get(real_index)
                .map(|entry| (entry.kind, None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::Action;
    use gpui_kit::base::input::NativeMenuItem;
    use macsftp_platform::OpenWithApp;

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

    fn rich_layout(items: &[RichMenuItem]) -> Vec<(Option<&str>, bool)> {
        items
            .iter()
            .map(|item| match item {
                RichMenuItem::Separator => (None, false),
                RichMenuItem::Action {
                    label, disabled, ..
                }
                | RichMenuItem::Submenu {
                    label, disabled, ..
                } => (Some(label.as_str()), *disabled),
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

    fn assert_rich_action<A: Action + 'static>(menu: &RichMenu, label: &str) {
        let item = menu
            .items
            .iter()
            .find(|item| matches!(item, RichMenuItem::Action { label: item_label, .. } if item_label == label))
            .unwrap_or_else(|| panic!("menu must contain {label}"));
        let RichMenuItem::Action { action, .. } = item else {
            panic!("{label} must be an action item");
        };
        assert!(
            action.as_any().is::<A>(),
            "{label} must dispatch {}",
            std::any::type_name::<A>()
        );
    }

    fn find_submenu<'a>(menu: &'a RichMenu, label: &str) -> Option<&'a [RichMenuItem]> {
        menu.items.iter().find_map(|item| match item {
            RichMenuItem::Submenu {
                label: item_label,
                items,
                ..
            } if item_label == label => Some(items.as_slice()),
            _ => None,
        })
    }

    fn sample_app(name: &str, path: &str, is_default: bool) -> OpenWithApp {
        OpenWithApp {
            display_name: name.to_string(),
            app_path: PathBuf::from(path),
            bundle_id: None,
            is_default,
        }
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
            None,
            false,
        );
        assert_eq!(
            rich_layout(&menu.items),
            vec![
                (Some("Open"), false),
                (None, false),
                (Some("Upload"), false),
                (None, false),
                (Some("Rename…"), false),
                (Some("New Folder…"), false),
                (Some("Permissions…"), false),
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
        assert_rich_action::<OpenSelectedEntry>(&menu, "Open");
        assert_rich_action::<UploadSelection>(&menu, "Upload");
        assert_rich_action::<RenameEntry>(&menu, "Rename…");
        assert_rich_action::<NewFolder>(&menu, "New Folder…");
        assert_rich_action::<ChangePermissions>(&menu, "Permissions…");
        assert_rich_action::<DeleteSelection>(&menu, "Delete…");
        assert_rich_action::<CopyPath>(&menu, "Copy Path");
        assert_rich_action::<ShowInFinder>(&menu, "Show in Finder");
        assert_rich_action::<ToggleHiddenFiles>(&menu, "Show Hidden Files");
    }

    #[test]
    fn local_file_menu_leads_with_open_and_open_with() {
        let apps = OpenWithApplications {
            default_app: Some(sample_app(
                "TextEdit",
                "/System/Applications/TextEdit.app",
                true,
            )),
            other_apps: vec![sample_app("Zed", "/Applications/Zed.app", false)],
        };
        let menu = file_context_menu(
            FsSide::Local,
            ContextMenuTarget::Entry(FileKind::File),
            true,
            true,
            Some(FsSide::Remote),
            true,
            false,
            Some(OpenWithMenuContext {
                file_path: "/tmp/notes.txt",
                apps: &apps,
            }),
            true,
        );
        let items = rich_layout(&menu.items);
        assert_eq!(items[0], (Some("Open"), false));
        assert_eq!(items[1], (Some("Open With"), false));
        assert_eq!(items[2], (Some("Quick Look"), false));
        assert_eq!(items[3], (None, false));
        assert_eq!(items[4], (Some("Upload"), false));
        assert_eq!(items[5], (Some("Compare Selected Files"), false));
        assert_rich_action::<OpenSelectedEntry>(&menu, "Open");
        assert_rich_action::<QuickLookSelection>(&menu, "Quick Look");
        assert_rich_action::<UploadSelection>(&menu, "Upload");
        assert_rich_action::<CompareSelectedFiles>(&menu, "Compare Selected Files");
        assert!(find_submenu(&menu, "Open With").is_some());
    }

    #[test]
    fn open_with_submenu_formats_default_others_and_other_item() {
        let apps = OpenWithApplications {
            default_app: Some(sample_app(
                "TextEdit",
                "/System/Applications/TextEdit.app",
                true,
            )),
            other_apps: vec![
                sample_app("BBEdit", "/Applications/BBEdit.app", false),
                sample_app("Zed", "/Applications/Zed.app", false),
            ],
        };
        let items = build_open_with_items("/tmp/notes.txt", &apps);
        assert_eq!(
            rich_layout(&items),
            vec![
                (Some("TextEdit (default)"), false),
                (None, false),
                (Some("BBEdit"), false),
                (Some("Zed"), false),
                (None, false),
                (Some("Other…"), false),
            ]
        );
        match &items[0] {
            RichMenuItem::Action {
                icon_app_path,
                action,
                ..
            } => {
                assert_eq!(
                    icon_app_path.as_deref(),
                    Some(Path::new("/System/Applications/TextEdit.app"))
                );
                let open_action = action
                    .as_any()
                    .downcast_ref::<OpenWithApplicationContextAction>()
                    .expect("default item must dispatch OpenWithApplicationContextAction");
                assert_eq!(open_action.file_path, "/tmp/notes.txt");
                assert_eq!(open_action.app_path, "/System/Applications/TextEdit.app");
            }
            _ => panic!("expected default action at index 0"),
        }
        match &items[5] {
            RichMenuItem::Action {
                icon_app_path,
                action,
                ..
            } => {
                assert!(icon_app_path.is_none(), "Other… must have no icon");
                let other_action = action
                    .as_any()
                    .downcast_ref::<OpenWithOtherContextAction>()
                    .expect("Other… must dispatch OpenWithOtherContextAction");
                assert_eq!(other_action.file_path, "/tmp/notes.txt");
            }
            _ => panic!("expected Other… action at index 5"),
        }
    }

    #[test]
    fn open_with_submenu_handles_default_only_others_only_and_empty() {
        let only_default = OpenWithApplications {
            default_app: Some(sample_app(
                "TextEdit",
                "/System/Applications/TextEdit.app",
                true,
            )),
            other_apps: Vec::new(),
        };
        assert_eq!(
            rich_layout(&build_open_with_items("/tmp/a.txt", &only_default)),
            vec![
                (Some("TextEdit (default)"), false),
                (None, false),
                (Some("Other…"), false),
            ]
        );

        let only_others = OpenWithApplications {
            default_app: None,
            other_apps: vec![sample_app("Zed", "/Applications/Zed.app", false)],
        };
        assert_eq!(
            rich_layout(&build_open_with_items("/tmp/a.txt", &only_others)),
            vec![(Some("Zed"), false), (None, false), (Some("Other…"), false),]
        );

        let empty = OpenWithApplications::default();
        assert_eq!(
            rich_layout(&build_open_with_items("/tmp/a.txt", &empty)),
            vec![(Some("Other…"), false)]
        );
    }

    #[test]
    fn open_with_appears_only_for_local_files_and_symlinks() {
        let apps = OpenWithApplications {
            default_app: Some(sample_app(
                "TextEdit",
                "/System/Applications/TextEdit.app",
                true,
            )),
            other_apps: Vec::new(),
        };
        let open_with = Some(OpenWithMenuContext {
            file_path: "/tmp/item",
            apps: &apps,
        });

        for kind in [FileKind::File, FileKind::Symlink] {
            let menu = file_context_menu(
                FsSide::Local,
                ContextMenuTarget::Entry(kind),
                true,
                true,
                Some(FsSide::Remote),
                true,
                false,
                open_with,
                false,
            );
            assert!(
                find_submenu(&menu, "Open With").is_some(),
                "local {kind:?} must include Open With"
            );
        }

        for kind in [FileKind::Directory, FileKind::Other, FileKind::Unknown] {
            let menu = file_context_menu(
                FsSide::Local,
                ContextMenuTarget::Entry(kind),
                true,
                true,
                Some(FsSide::Remote),
                true,
                false,
                open_with,
                false,
            );
            assert!(
                find_submenu(&menu, "Open With").is_none(),
                "local {kind:?} must not include Open With"
            );
        }

        for kind in [
            FileKind::File,
            FileKind::Symlink,
            FileKind::Directory,
            FileKind::Other,
            FileKind::Unknown,
        ] {
            let menu = file_context_menu(
                FsSide::Remote,
                ContextMenuTarget::Entry(kind),
                true,
                true,
                Some(FsSide::Local),
                true,
                false,
                open_with,
                false,
            );
            assert!(
                find_submenu(&menu, "Open With").is_none(),
                "remote {kind:?} must not include Open With"
            );
        }

        let local_bg = file_context_menu(
            FsSide::Local,
            ContextMenuTarget::Background,
            true,
            true,
            Some(FsSide::Remote),
            true,
            false,
            open_with,
            false,
        );
        assert!(find_submenu(&local_bg, "Open With").is_none());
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
            None,
            true,
        );
        assert_eq!(rich_layout(&menu.items)[0], (Some("Open"), false));
        assert_eq!(rich_layout(&menu.items)[1], (Some("Quick Look"), false));
        assert_eq!(
            rich_layout(&menu.items)[3],
            (Some("Copy to Opposite Pane"), false)
        );
        assert_eq!(
            rich_layout(&menu.items)[4],
            (Some("Compare Selected Files"), false)
        );
        assert_rich_action::<QuickLookSelection>(&menu, "Quick Look");
        assert_rich_action::<TransferSelection>(&menu, "Copy to Opposite Pane");
        assert_rich_action::<CompareSelectedFiles>(&menu, "Compare Selected Files");
        assert_rich_action::<PasteFiles>(&menu, "Paste");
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
            None,
            true,
        );
        assert_eq!(
            rich_layout(&menu.items),
            vec![
                (Some("Open for Editing"), false),
                (Some("Quick Look"), false),
                (None, false),
                (Some("Download"), false),
                (Some("Compare Selected Files"), false),
                (None, false),
                (Some("Rename…"), false),
                (Some("New Folder…"), false),
                (Some("Permissions…"), false),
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
        assert_rich_action::<OpenSelectedEntry>(&menu, "Open for Editing");
        assert_rich_action::<QuickLookSelection>(&menu, "Quick Look");
        assert_rich_action::<DownloadSelection>(&menu, "Download");
        assert_rich_action::<ChangePermissions>(&menu, "Permissions…");
        assert_rich_action::<CompareSelectedFiles>(&menu, "Compare Selected Files");
        assert_rich_action::<ToggleHiddenFiles>(&menu, "Hide Hidden Files");
        assert!(
            rich_layout(&menu.items)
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
            None,
            false,
        );
        for (label, disabled) in rich_layout(&menu.items) {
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
            None,
            true,
        );
        assert_eq!(
            rich_layout(&enabled.items)[0],
            (Some("Open for Editing"), false)
        );
        assert_eq!(rich_layout(&enabled.items)[1], (Some("Quick Look"), false));
        assert_eq!(
            rich_layout(&enabled.items)[3],
            (Some("Transfer to Opposite Pane"), false)
        );
        assert_eq!(
            rich_layout(&enabled.items)[4],
            (Some("Compare Selected Files"), false)
        );
        assert_rich_action::<QuickLookSelection>(&enabled, "Quick Look");
        assert_rich_action::<TransferSelection>(&enabled, "Transfer to Opposite Pane");
        assert_rich_action::<CompareSelectedFiles>(&enabled, "Compare Selected Files");
        assert_rich_action::<PasteFiles>(&enabled, "Paste");

        let opposite_disconnected = file_context_menu(
            FsSide::Remote,
            ContextMenuTarget::Entry(FileKind::File),
            true,
            false,
            Some(FsSide::Remote),
            false,
            false,
            None,
            false,
        );
        for (label, disabled) in rich_layout(&opposite_disconnected.items) {
            match label {
                Some("Transfer to Opposite Pane")
                | Some("Compare Selected Files")
                | Some("Paste") => {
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
            None,
            false,
        );
        assert_eq!(rich_layout(&disconnected.items)[0], (Some("Open"), false));
        assert_eq!(
            rich_layout(&disconnected.items)[1],
            (Some("Quick Look"), false)
        );
        assert_eq!(rich_layout(&disconnected.items)[3], (Some("Upload"), true));
        assert_eq!(
            rich_layout(&disconnected.items)[4],
            (Some("Compare Selected Files"), true)
        );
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
            None,
            false,
        );
        for (label, disabled) in rich_layout(&menu.items) {
            match label {
                Some("Paste") => assert!(disabled, "nothing is copied yet"),
                Some("Copy") => assert!(!disabled, "Copy only needs the selection"),
                _ => {}
            }
        }
        assert_rich_action::<CopyFiles>(&menu, "Copy");
        assert_rich_action::<PasteFiles>(&menu, "Paste");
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
            None,
            false,
        );
        assert_eq!(
            rich_layout(&menu.items),
            vec![
                (Some("New Folder…"), false),
                (Some("Search Folder…"), false),
                (None, false),
                (Some("Refresh"), false),
                (None, false),
                (Some("Show Hidden Files"), false),
            ]
        );
        assert_rich_action::<NewFolder>(&menu, "New Folder…");
        assert_rich_action::<SearchDirectory>(&menu, "Search Folder…");
        assert_rich_action::<RefreshPane>(&menu, "Refresh");
        assert_rich_action::<ToggleHiddenFiles>(&menu, "Show Hidden Files");

        let offline = file_context_menu(
            FsSide::Remote,
            ContextMenuTarget::Background,
            false,
            false,
            Some(FsSide::Local),
            true,
            true,
            None,
            false,
        );
        assert_eq!(
            rich_layout(&offline.items),
            vec![
                (Some("New Folder…"), true),
                (Some("Search Folder…"), true),
                (None, false),
                (Some("Refresh"), true),
                (None, false),
                (Some("Hide Hidden Files"), false),
            ],
            "a disconnected remote pane disables session commands while keeping hidden-files toggle enabled"
        );
        assert_rich_action::<ToggleHiddenFiles>(&offline, "Hide Hidden Files");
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
