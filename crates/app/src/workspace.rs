use std::path::Path;

use gpui_kit::{
    App, ClipboardItem, Context, FocusHandle, Focusable, IntoElement, ParentElement, Pixels, Point,
    Render, SharedString, Styled, Subscription, UniformListScrollHandle, Window, div, prelude::*,
    px,
};
use macsftp_core::{
    AppCommand, AppState, CommandDispatchError, ConflictRequestId, ConnectCommand, ConnectionKey,
    ConnectionPoolIdentity, ConnectionSettings, ConnectionState, EntryPath, LocalPath, PaneSlot,
    PaneTabState, PaneTarget, ProfileId, RemoteEventScope, RemotePath, RemoteSnapshot, TabId,
    WindowSessionId, is_bidi_or_control,
};
use macsftp_sftp::RuntimeClient;
use macsftp_storage::{
    AppearancePreference, ConfigError, RecentEntryInput, SessionPaneGroupSnapshot, SessionTabKind,
    SessionTabSnapshot, SessionWindowSnapshot,
};
use macsftp_ui::{ActiveTheme, ScrollbarState, Theme};
use tracing::warn;

/// How the workspace asks macOS to open or reveal a local path.
///
/// Both GPUI entry points (`open_with_system`, `reveal_path`) are
/// `unimplemented!()` on the test platform, so a test that clicked "Open" would
/// panic before it could assert anything. Routing them through one seam keeps
/// the production calls intact and lets tests record the request instead, the
/// same shape as the editor-launch hook in `event_coordinator`.
type SystemPathOpener = fn(&App, &Path);

/// The same seam for Finder reveals. Kept separate from the open hook so a test
/// can tell "opened" from "revealed" instead of accepting either.
type SystemPathRevealer = fn(&App, &Path);

#[cfg(test)]
thread_local! {
    static SYSTEM_PATH_OPENER: std::cell::Cell<Option<SystemPathOpener>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn system_path_opener() -> SystemPathOpener {
    SYSTEM_PATH_OPENER
        .with(|opener| opener.get())
        .unwrap_or(open_with_system)
}

#[cfg(not(test))]
fn system_path_opener() -> SystemPathOpener {
    open_with_system
}

fn open_with_system(cx: &App, path: &Path) {
    cx.open_with_system(path);
}

#[cfg(test)]
thread_local! {
    static SYSTEM_PATH_REVEALER: std::cell::Cell<Option<SystemPathRevealer>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_system_path_opener(opener: SystemPathOpener) {
    SYSTEM_PATH_OPENER.with(|cell| cell.set(Some(opener)));
}

#[cfg(test)]
pub(crate) fn set_system_path_revealer(revealer: SystemPathRevealer) {
    SYSTEM_PATH_REVEALER.with(|cell| cell.set(Some(revealer)));
}

#[cfg(test)]
fn system_path_revealer() -> SystemPathRevealer {
    SYSTEM_PATH_REVEALER
        .with(|revealer| revealer.get())
        .unwrap_or(reveal_path)
}

#[cfg(not(test))]
fn system_path_revealer() -> SystemPathRevealer {
    reveal_path
}

fn reveal_path(cx: &App, path: &Path) {
    cx.reveal_path(path);
}

/// Reveal `path` in Finder.
pub(crate) fn reveal_local_path(cx: &App, path: &Path) {
    (system_path_revealer())(cx, path);
}

/// Open `path` in its default application. Local files only: a downloaded
/// remote file keeps the remote exec bit, so this must never be handed a path
/// that came from the server.
pub(crate) fn open_local_path(cx: &mut App, path: &Path) {
    (system_path_opener())(cx, path);
}

/// Seam for launching a specific macOS application to open a local file.
pub(crate) type ApplicationPathOpener =
    fn(&Path, &Path) -> Result<(), macsftp_platform::OpenWithError>;

/// Seam for querying candidate applications for a local file off the UI thread.
pub(crate) type OpenWithAppsLister =
    fn(&Path) -> Result<macsftp_platform::OpenWithApplications, macsftp_platform::OpenWithError>;

/// Seam for presenting a native `RichMenu` without entering AppKit in headless tests.
pub(crate) type RichMenuPresenter =
    fn(macsftp_native_menu::RichMenu, Point<Pixels>, &mut Window, &mut App) -> std::io::Result<()>;

#[cfg(test)]
thread_local! {
    static APPLICATION_PATH_OPENER: std::cell::Cell<Option<ApplicationPathOpener>> =
        const { std::cell::Cell::new(None) };
    static OPEN_WITH_APPS_LISTER: std::cell::Cell<Option<OpenWithAppsLister>> =
        const { std::cell::Cell::new(None) };
    static RICH_MENU_PRESENTER: std::cell::Cell<Option<RichMenuPresenter>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_application_path_opener(opener: Option<ApplicationPathOpener>) {
    APPLICATION_PATH_OPENER.with(|cell| cell.set(opener));
}

#[cfg(test)]
pub(crate) fn set_open_with_apps_lister(lister: Option<OpenWithAppsLister>) {
    OPEN_WITH_APPS_LISTER.with(|cell| cell.set(lister));
}

#[cfg(test)]
pub(crate) fn set_rich_menu_presenter(presenter: Option<RichMenuPresenter>) {
    RICH_MENU_PRESENTER.with(|cell| cell.set(presenter));
}

#[cfg(test)]
pub(crate) fn application_path_opener() -> ApplicationPathOpener {
    APPLICATION_PATH_OPENER
        .with(|opener| opener.get())
        .unwrap_or(macsftp_platform::open_with_application)
}

#[cfg(not(test))]
fn application_path_opener() -> ApplicationPathOpener {
    macsftp_platform::open_with_application
}

#[cfg(test)]
pub(crate) fn open_with_apps_lister() -> OpenWithAppsLister {
    OPEN_WITH_APPS_LISTER
        .with(|lister| lister.get())
        .unwrap_or(macsftp_platform::list_applications_for_path)
}

#[cfg(not(test))]
pub(crate) fn open_with_apps_lister() -> OpenWithAppsLister {
    macsftp_platform::list_applications_for_path
}

#[cfg(test)]
fn rich_menu_presenter() -> RichMenuPresenter {
    RICH_MENU_PRESENTER
        .with(|presenter| presenter.get())
        .unwrap_or(macsftp_native_menu::show_rich)
}

#[cfg(not(test))]
fn rich_menu_presenter() -> RichMenuPresenter {
    macsftp_native_menu::show_rich
}

/// Present a native `RichMenu` at `position`.
pub(crate) fn present_rich_menu(
    menu: macsftp_native_menu::RichMenu,
    position: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) -> std::io::Result<()> {
    (rich_menu_presenter())(menu, position, window, cx)
}

use crate::app_actions::{
    ActivateNextTab, ActivatePrevTab, CancelActiveModal, CancelAllTransfers, ChangePermissions,
    CloseTab, CloseTabContextAction, CompareSelectedFiles, ConfirmTabSwitcher, ConnectRecent,
    CopyFiles, CopyPath, CopyRecentEndpoint, CopyVersionInfo, DeleteSelection, DownloadSelection,
    FilterPane, FocusLeftPane, FocusRightPane, ForgetRecent, GoToPath, MinimizeWindow,
    MoveTabContextAction, MoveTabToOppositePane, NavigateBack, NavigateForward, NewFolder, NewTab,
    NewTabInSlotAction, OpenCommandPalette, OpenLogFolder, OpenProfiles, OpenSelectedEntry,
    OpenSettings, OpenWithApplicationContextAction, OpenWithOtherContextAction, PageDown, PageUp,
    ParentDirectory, PasteFiles, PauseAllTransfers, QuickLookSelection, ReconnectTab, RefreshPane,
    RenameEntry, ResumeAllTransfers, SearchDirectory, SelectAllEntries, SelectFirstEntry,
    SelectLastEntry, SelectNextEntry, SelectNextEntryExtend, SelectPrevEntry,
    SelectPrevEntryExtend, ShowAbout, ShowInFinder, ShowTransferDrawer,
    SortByDateModifiedAscending, SortByDateModifiedDescending, SortByNameAscending,
    SortByNameDescending, SortBySizeAscending, SortBySizeDescending, SwapActiveTabs,
    SwitchTabToLocalAction, TabSwitcherNext, TabSwitcherPrev, ToggleHiddenFiles, TransferSelection,
    UploadEditedFile, UploadSelection, ZoomWindow,
};
use crate::resources::ActiveResources;
use crate::session_coordinator::SessionCoordinator;
use crate::workspace::profiles::SettingsSection;
use macsftp_core::{FileSortField, HistoryOp, RestoredTabTarget, SortDirection};

/// Status bar copy when the command channel is full (non-blocking drop).
pub(crate) const STATUS_BUSY_TRY_AGAIN: &str = "Busy. Try again in a moment.";
/// Status bar copy when the connection service can no longer accept commands.
pub(crate) const STATUS_CONNECTION_SERVICE_UNAVAILABLE: &str =
    "The connection service is unavailable.";

use crate::workspace::view_state::{PaneFilter, TypeSelect};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceSurface {
    Files,
    Settings,
}

/// Status line shown while an entry is being resolved (a local symlink stat or
/// a remote entry resolution). Shared so the completion path can tell whether
/// the message still belongs to it.
pub(crate) const LINK_CHECK_STATUS: &str = "Checking the link…";

/// The link check whose status line is currently showing. A late result for a
/// tab or path other than this one must not clear a newer message, and a
/// dropped result must still clear this one. `session_epoch` is set for remote
/// checks so a failure from a superseded session cannot clear a re-issued check
/// for the same path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingLinkCheck {
    tab_id: TabId,
    entry: EntryPath,
    session_epoch: Option<u64>,
}

pub struct Workspace {
    window_session_id: WindowSessionId,
    state: AppState,
    runtime_client: RuntimeClient,
    workspace_focus: FocusHandle,
    left_pane_focus: FocusHandle,
    right_pane_focus: FocusHandle,
    modal_focus: FocusHandle,
    surface: WorkspaceSurface,
    settings: view_state::SettingsUi,
    text_inputs: std::collections::HashMap<TextInputTarget, macsftp_ui::PlainInput>,
    transfer_drawer: view_state::TransferDrawerUi,

    default_local_path: LocalPath,
    status_message: Option<view_state::StatusLine>,
    /// Bumped on every `show_status` so an older expiry timer cannot clear a
    /// newer line that replaced it.
    status_generation: u64,
    /// Monotonically incremented on every context-menu request so a slower
    /// background "Open With" query cannot present a stale menu after another
    /// right-click.
    context_menu_request_id: u64,
    /// The link resolution whose “Checking the link…” line is still showing.
    pending_link_check: Option<PendingLinkCheck>,
    /// Monotonically incremented id for recursive directory search requests.
    next_search_id: u64,
    /// One-shot entry to highlight and scroll into view after a search hit
    /// navigates a tab into its parent directory.
    pending_reveal_paths: std::collections::HashMap<TabId, EntryPath>,
    config_error: Option<SharedString>,
    log_file: LocalPath,
    connect_form_ui: view_state::ConnectFormUi,

    pub(crate) modal_inputs: view_state::ModalInputsUi,
    /// Go to Path modal (`cmd-shift-g`).
    go_to_path: view_state::GoToPathUi,

    /// Command palette (`cmd-shift-p`).
    palette: view_state::CommandPaletteUi,

    tab_switcher: view_state::TabSwitcherUi,

    /// Files copied out of a pane, waiting to be pasted into another.
    file_clipboard: view_state::FileClipboard,
    /// Share of the content area given to the left pane, adjustable by
    /// dragging the divider between the panes.
    pane_split_ratio: f32,
    pane_split_drag: Option<view_state::PaneSplitDrag>,
    /// Conflict sheets the user dismissed with Escape. The job stays waiting;
    /// the orphan presenter must not immediately reopen a deferred prompt.
    deferred_transfer_conflicts: std::collections::HashSet<ConflictRequestId>,

    /// Per-slot view state (filter, type-select, scroll handles, selection anchor).
    left: view_state::PaneUi,
    right: view_state::PaneUi,
    _appearance_subscription: Subscription,
}

impl Workspace {
    pub fn new(
        runtime_client: RuntimeClient,
        window_session_id: WindowSessionId,
        restore_session: Option<SessionWindowSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let default_local_path = LocalPath::new(
            std::env::var("HOME")
                .ok()
                .filter(|home| !home.trim().is_empty())
                .unwrap_or_else(|| "/".to_string()),
        );

        let state = AppState::new();
        let config_error = cx.resources().config.initial_error().map(|_| {
            SharedString::from("Settings couldn’t be loaded. Default settings are being used.")
        });
        let log_file = cx.resources().app_paths.log_file.clone();

        let external_editor_input = {
            let current = cx
                .resources()
                .config
                .config()
                .external_editor
                .clone()
                .unwrap_or_default();
            cx.new(|cx| {
                gpui_kit::base::input::InputState::new(window, cx)
                    .placeholder("Default app")
                    .default_value(current)
            })
        };
        let external_editor_subscription = cx.subscribe_in(
            &external_editor_input,
            window,
            |workspace, _input, event, _window, cx| {
                if matches!(event, gpui_kit::base::input::InputEvent::Change) {
                    workspace.commit_external_editor(cx);
                    cx.notify();
                }
            },
        );

        let new_rule_pattern = cx.new(|cx| {
            gpui_kit::base::input::InputState::new(window, cx).placeholder("e.g. *.rs or *.png")
        });
        let new_rule_app = cx.new(|cx| {
            gpui_kit::base::input::InputState::new(window, cx)
                .placeholder("e.g. Visual Studio Code")
        });

        let appearance_subscription =
            cx.observe_window_appearance(window, |_workspace, window, cx| {
                if cx.resources().config.config().appearance == AppearancePreference::System {
                    Theme::for_appearance(window.appearance()).install(cx);
                    cx.notify();
                }
            });
        let mut workspace = Self {
            window_session_id,
            state,
            runtime_client,
            workspace_focus: cx.focus_handle(),
            left_pane_focus: cx.focus_handle(),
            right_pane_focus: cx.focus_handle(),
            modal_focus: cx.focus_handle(),
            surface: WorkspaceSurface::Files,

            transfer_drawer: view_state::TransferDrawerUi::new(),

            text_inputs: std::collections::HashMap::new(),
            settings: view_state::SettingsUi::new(
                external_editor_input,
                external_editor_subscription,
                new_rule_pattern,
                new_rule_app,
            ),

            default_local_path,
            status_message: None,
            status_generation: 0,
            context_menu_request_id: 0,
            pending_link_check: None,
            next_search_id: 1,
            pending_reveal_paths: std::collections::HashMap::new(),
            config_error,
            log_file,
            connect_form_ui: view_state::ConnectFormUi::new(
                cx.focus_handle(),
                cx.focus_handle(),
                cx.focus_handle(),
            ),

            modal_inputs: view_state::ModalInputsUi::new(),
            go_to_path: view_state::GoToPathUi::new(),
            palette: view_state::CommandPaletteUi::new(),
            tab_switcher: view_state::TabSwitcherUi::new(),
            file_clipboard: view_state::FileClipboard::default(),
            pane_split_ratio: pane_split::DEFAULT_SPLIT_RATIO,
            pane_split_drag: None,
            deferred_transfer_conflicts: std::collections::HashSet::new(),
            left: view_state::PaneUi::new(),
            right: view_state::PaneUi::new(),
            _appearance_subscription: appearance_subscription,
        };
        // Restored tabs remain disconnected until the user explicitly connects.
        if let Some(snapshot) = restore_session.as_ref() {
            if let Some(ratio) = snapshot.pane_split_ratio {
                workspace.pane_split_ratio = pane_split::clamp_split_ratio(ratio);
            }
            if let Some(height) = snapshot.transfer_drawer_height {
                workspace.transfer_drawer.height = drawer_height::clamp_drawer_height(
                    px(height),
                    drawer_height::content_area_height_from_viewport(window.viewport_size().height),
                );
            }
            workspace.restore_session_tabs(snapshot, window, cx);
        }
        // Invariant: neither left nor right pane may start empty.
        // Fresh windows open with Left = Local (default home) and Right = Empty launcher.
        if workspace.state.left.is_empty() {
            let tab_id = cx.resources().next_tab_id();
            let path = workspace.default_local_path.clone();
            let title = local_tab_title(&path);
            let show_hidden = cx.resources().config.config().show_local_hidden_files;
            workspace
                .state
                .left
                .open_and_activate_tab(PaneTabState::new_local(
                    tab_id,
                    title,
                    Some(path.clone()),
                    show_hidden,
                ));
            workspace.request_local_directory(tab_id, path, cx);
        }
        if workspace.state.right.is_empty() {
            let tab_id = cx.resources().next_tab_id();
            workspace
                .state
                .right
                .open_and_activate_tab(PaneTabState::new_empty(tab_id));
        }
        workspace.focus_pane(PaneSlot::Left, window, cx);
        workspace.register_runtime_tabs(cx);
        workspace
    }

    pub(crate) fn set_drawer_height(&mut self, height: Pixels, viewport_height: Pixels) {
        let content = drawer_height::content_area_height_from_viewport(viewport_height);
        self.transfer_drawer.height = drawer_height::clamp_drawer_height(height, content);
    }

    pub(crate) fn reset_drawer_height(&mut self, viewport_height: Pixels) {
        self.set_drawer_height(drawer_height::DEFAULT_DRAWER_HEIGHT, viewport_height);
    }

    pub(crate) fn reclamp_drawer_height(&mut self, viewport_height: Pixels) {
        self.set_drawer_height(self.transfer_drawer.height, viewport_height);
    }

    /// Rebuild disconnected tabs for both panes from a v3 window snapshot.
    /// Does not send `ConnectTab`.
    fn restore_session_tabs(
        &mut self,
        snapshot: &SessionWindowSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_pane_group(PaneSlot::Left, &snapshot.left_pane, cx);
        self.restore_pane_group(PaneSlot::Right, &snapshot.right_pane, cx);
        self.clear_filters();
        self.reset_scroll_positions();
        self.focus_pane(PaneSlot::Left, window, cx);
        cx.notify();
    }

    fn restore_pane_group(
        &mut self,
        slot: PaneSlot,
        group: &SessionPaneGroupSnapshot,
        cx: &mut Context<Self>,
    ) {
        if group.tabs.is_empty() {
            return;
        }
        let mut restored_ids = Vec::new();
        for snap in &group.tabs {
            let tab_id = cx.resources().next_tab_id();
            let raw_title = if snap.title.is_empty() {
                &snap.host
            } else {
                &snap.title
            };
            let title: String = raw_title
                .chars()
                .filter(|c| !is_bidi_or_control(*c))
                .collect();
            let mut tab = match snap.kind {
                SessionTabKind::Empty => {
                    let mut tab = PaneTabState::new_empty(tab_id);
                    tab.show_hidden = snap.show_hidden;
                    tab
                }
                SessionTabKind::Local => {
                    let local_path = snap
                        .path
                        .as_ref()
                        .map(|local| LocalPath::new(local.clone()))
                        .unwrap_or_else(|| self.default_local_path.clone());
                    let title = if title.is_empty() {
                        local_tab_title(&local_path)
                    } else {
                        title
                    };
                    PaneTabState::new_local(tab_id, title, Some(local_path), snap.show_hidden)
                }
                SessionTabKind::Remote => {
                    let title = if title.is_empty() {
                        "Restored Connection".to_string()
                    } else {
                        title
                    };
                    let mut tab = PaneTabState::new_remote(tab_id, title, snap.show_hidden);
                    if let Some(remote) = tab.remote_mut() {
                        remote.profile_id = snap.profile_id.map(ProfileId);
                        remote.connection = ConnectionState::Empty;
                        let remote_path =
                            snap.path.as_ref().map(|path| RemotePath::new(path.clone()));
                        remote.restored_target = Some(Box::new(RestoredTabTarget {
                            host: snap.host.clone(),
                            port: if snap.port == 0 { 22 } else { snap.port },
                            username: snap.username.clone(),
                            profile_id: snap.profile_id.map(ProfileId),
                            remote_path: remote_path.clone(),
                        }));
                        remote.pane.path = remote_path;
                    }
                    tab
                }
            };
            tab.sort = snap.sort.clone();
            let local_to_load = tab.local().and_then(|local| local.path.clone());
            self.state.pane_mut(slot).open_tab(tab);
            if let Some(local_path) = local_to_load {
                self.request_local_directory(tab_id, local_path, cx);
            }
            restored_ids.push(tab_id);
        }
        let active_index = group
            .active_tab_index
            .min(restored_ids.len().saturating_sub(1));
        if let Some(active_id) = restored_ids.get(active_index).copied() {
            self.state.pane_mut(slot).activate_tab(active_id);
        }
    }

    fn build_pane_group_snapshot(&self, slot: PaneSlot) -> SessionPaneGroupSnapshot {
        let pane = self.state.pane(slot);
        let tabs: Vec<SessionTabSnapshot> = pane
            .tabs()
            .iter()
            .map(|tab| match &tab.target {
                PaneTarget::Empty => SessionTabSnapshot {
                    kind: SessionTabKind::Empty,
                    title: tab.title.clone(),
                    profile_id: None,
                    host: String::new(),
                    port: 0,
                    username: String::new(),
                    path: None,
                    sort: tab.sort.clone(),
                    show_hidden: tab.show_hidden,
                },
                PaneTarget::Local(local) => SessionTabSnapshot {
                    kind: SessionTabKind::Local,
                    title: tab.title.clone(),
                    profile_id: None,
                    host: String::new(),
                    port: 0,
                    username: String::new(),
                    path: local.path.as_ref().map(|p| p.as_str().to_string()),
                    sort: tab.sort.clone(),
                    show_hidden: tab.show_hidden,
                },
                PaneTarget::Remote(remote) => {
                    let settings = remote.connection_settings.as_ref();
                    let restored = remote.restored_target.as_ref();
                    SessionTabSnapshot {
                        kind: SessionTabKind::Remote,
                        title: tab.title.clone(),
                        profile_id: remote.profile_id.map(|id| id.0),
                        host: settings
                            .map(|s| s.host.clone())
                            .or_else(|| restored.map(|r| r.host.clone()))
                            .unwrap_or_else(|| tab.title.clone()),
                        port: settings
                            .map(|s| s.port)
                            .or_else(|| restored.map(|r| r.port))
                            .unwrap_or(22),
                        username: settings
                            .map(|s| s.username.clone())
                            .or_else(|| restored.map(|r| r.username.clone()))
                            .unwrap_or_default(),
                        path: remote
                            .pane
                            .path
                            .as_ref()
                            .map(|p| p.as_str().to_string())
                            .or_else(|| {
                                restored.and_then(|r| {
                                    r.remote_path.as_ref().map(|path| path.as_str().to_string())
                                })
                            }),
                        sort: tab.sort.clone(),
                        show_hidden: tab.show_hidden,
                    }
                }
            })
            .collect();
        let active_tab_index = pane
            .active_tab_id()
            .and_then(|id| pane.tabs().iter().position(|t| t.id == id))
            .unwrap_or(0);
        SessionPaneGroupSnapshot {
            active_tab_index,
            tabs,
        }
    }

    pub(crate) fn build_session_snapshot(&self) -> SessionWindowSnapshot {
        SessionWindowSnapshot {
            id: self.window_session_id,
            left_pane: self.build_pane_group_snapshot(PaneSlot::Left),
            right_pane: self.build_pane_group_snapshot(PaneSlot::Right),
            pane_split_ratio: Some(self.pane_split_ratio),
            transfer_drawer_height: Some(f32::from(self.transfer_drawer.height)),
        }
    }

    pub(crate) fn pane_ui(&self, slot: PaneSlot) -> &view_state::PaneUi {
        match slot {
            PaneSlot::Left => &self.left,
            PaneSlot::Right => &self.right,
        }
    }

    pub(crate) fn pane_ui_mut(&mut self, slot: PaneSlot) -> &mut view_state::PaneUi {
        match slot {
            PaneSlot::Left => &mut self.left,
            PaneSlot::Right => &mut self.right,
        }
    }

    pub(crate) fn active_tab(&self, slot: PaneSlot) -> Option<&PaneTabState> {
        self.state.active_tab(slot)
    }

    pub(crate) fn active_tab_mut(&mut self, slot: PaneSlot) -> Option<&mut PaneTabState> {
        self.state.active_tab_mut(slot)
    }

    pub(crate) fn left_tab(&self) -> Option<&PaneTabState> {
        self.state.active_tab(PaneSlot::Left)
    }

    #[cfg(test)]
    pub(crate) fn left_tab_mut(&mut self) -> Option<&mut PaneTabState> {
        self.state.active_tab_mut(PaneSlot::Left)
    }

    pub(crate) fn right_tab(&self) -> Option<&PaneTabState> {
        self.state.active_tab(PaneSlot::Right)
    }

    #[cfg(test)]
    pub(crate) fn right_tab_mut(&mut self) -> Option<&mut PaneTabState> {
        self.state.active_tab_mut(PaneSlot::Right)
    }

    pub(crate) fn focused_tab(&self) -> Option<&PaneTabState> {
        self.state.focused_tab()
    }

    pub(crate) fn pane_focus(&self, slot: PaneSlot) -> &FocusHandle {
        match slot {
            PaneSlot::Left => &self.left_pane_focus,
            PaneSlot::Right => &self.right_pane_focus,
        }
    }

    pub(crate) fn scroll_handle(&self, slot: PaneSlot) -> &UniformListScrollHandle {
        &self.pane_ui(slot).scroll
    }

    pub(crate) fn transfer_scroll(&self) -> &gpui_kit::ScrollHandle {
        &self.transfer_drawer.scroll
    }
    pub(crate) fn transfer_scrollbar(&self) -> &ScrollbarState {
        &self.transfer_drawer.scrollbar
    }
    pub(crate) fn palette_scroll(&self) -> &gpui_kit::ScrollHandle {
        &self.palette.scroll
    }
    pub(crate) fn palette_scrollbar(&self) -> &ScrollbarState {
        &self.palette.scrollbar
    }
    pub(crate) fn profile_picker_scroll(&self) -> &gpui_kit::ScrollHandle {
        &self.settings.picker_scroll
    }
    pub(crate) fn profile_picker_scrollbar(&self) -> &ScrollbarState {
        &self.settings.picker_scrollbar
    }
    pub(crate) fn tab_switcher_scroll(&self) -> &gpui_kit::ScrollHandle {
        &self.tab_switcher.scroll
    }
    pub(crate) fn tab_switcher_scrollbar(&self) -> &ScrollbarState {
        &self.tab_switcher.scrollbar
    }
    pub(crate) fn pane_scrollbar(&self, slot: PaneSlot) -> &ScrollbarState {
        &self.pane_ui(slot).scrollbar
    }

    pub(crate) fn open_new_tab_in(
        &mut self,
        slot: PaneSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_id = cx.resources().next_tab_id();
        self.state
            .pane_mut(slot)
            .open_and_activate_tab(PaneTabState::new_empty(tab_id));
        self.clear_filter(slot);
        self.pane_ui_mut(slot).selection_anchor = None;
        self.pane_ui_mut(slot).scroll = UniformListScrollHandle::new();
        self.focus_pane(slot, window, cx);
        cx.notify();
    }

    pub(crate) fn open_new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_new_tab_in(self.state.focused_slot, window, cx);
    }

    /// Tear down a live remote session before switching `tab_id` in place to
    /// `Local` or `Empty`, with async fallback retry if the command channel is full.
    fn disconnect_remote_session_for_switch(&mut self, tab_id: TabId, cx: &mut Context<Self>) {
        if self
            .state
            .find_tab(tab_id)
            .is_none_or(|tab| tab.remote().is_none())
        {
            return;
        }
        cleanup_edit_sessions_for_tab(cx, tab_id);
        if self.send_command(AppCommand::DisconnectTab { tab_id }, cx) {
            self.mark_runtime_tab_released(tab_id, cx);
        } else {
            self.retry_disconnect_tab(tab_id, cx);
        }
    }

    pub(crate) fn switch_tab_to_local(
        &mut self,
        tab_id: TabId,
        path: LocalPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.find_tab(tab_id).is_none() {
            return;
        }
        self.disconnect_remote_session_for_switch(tab_id, cx);
        let cleared_overlay = self.clear_overlays_for_tab(tab_id, cx);
        let title = local_tab_title(&path);
        let show_hidden = cx.resources().config.config().show_local_hidden_files;
        if let Some(tab) = self.state.find_tab_mut(tab_id) {
            tab.switch_to_local(title, Some(path.clone()), show_hidden);
        }
        let drained = self.drain_expired_modals();
        if let Some(slot) = self.state.slot_of_active_tab(tab_id) {
            self.clear_filter(slot);
            self.pane_ui_mut(slot).selection_anchor = None;
            self.pane_ui_mut(slot).scroll = UniformListScrollHandle::new();
        }
        self.request_local_directory(tab_id, path, cx);
        if cleared_overlay || drained {
            self.restore_focus_after_modal(window, cx);
        }
        crate::event_coordinator::schedule_sync_watched_local_dirs(cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn switch_tab_to_empty(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.find_tab(tab_id).is_none() {
            return;
        }
        self.disconnect_remote_session_for_switch(tab_id, cx);
        let cleared_overlay = self.clear_overlays_for_tab(tab_id, cx);
        if let Some(tab) = self.state.find_tab_mut(tab_id) {
            tab.switch_to_empty();
        }
        let drained = self.drain_expired_modals();
        if let Some(slot) = self.state.slot_of_active_tab(tab_id) {
            self.clear_filter(slot);
            self.pane_ui_mut(slot).selection_anchor = None;
            self.pane_ui_mut(slot).scroll = UniformListScrollHandle::new();
        }
        if cleared_overlay || drained {
            self.restore_focus_after_modal(window, cx);
        }
        cx.notify();
    }

    /// Clear every view-local overlay bound to `tab_id` so closing (or
    /// switching) a tab never leaves a dangling sheet/prompt targeting it.
    pub(crate) fn clear_overlays_for_tab(&mut self, tab_id: TabId, cx: &mut Context<Self>) -> bool {
        let mut cleared = false;
        if self
            .modal_inputs
            .large_edit_confirm
            .as_ref()
            .is_some_and(|pending| pending.tab_id == tab_id)
        {
            self.modal_inputs.large_edit_confirm = None;
            cleared = true;
        }
        if self
            .modal_inputs
            .large_compare_confirm
            .as_ref()
            .is_some_and(|pending| pending.references_tab(tab_id))
        {
            self.modal_inputs.large_compare_confirm = None;
            cleared = true;
        }
        if self
            .modal_inputs
            .large_preview_confirm
            .as_ref()
            .is_some_and(|pending| pending.tab_id == tab_id)
        {
            self.modal_inputs.large_preview_confirm = None;
            cleared = true;
        }
        if self
            .modal_inputs
            .delete_confirm
            .as_ref()
            .is_some_and(|state| state.scope.tab_id() == tab_id)
        {
            self.modal_inputs.delete_confirm = None;
            cleared = true;
        }
        if self
            .modal_inputs
            .chmod_modal
            .as_ref()
            .is_some_and(|state| state.scope.tab_id() == tab_id)
        {
            self.modal_inputs.chmod_modal = None;
            self.text_inputs.remove(&TextInputTarget::ChmodOctal);
            cleared = true;
        }
        if self
            .modal_inputs
            .directory_search
            .as_ref()
            .is_some_and(|state| state.scope.tab_id() == tab_id)
        {
            self.abort_in_flight_directory_search(cx);
            self.modal_inputs.directory_search = None;
            self.text_inputs
                .remove(&TextInputTarget::DirectorySearchQuery);
            cleared = true;
        }
        self.pending_reveal_paths.remove(&tab_id);
        if self
            .modal_inputs
            .inline_edit
            .as_ref()
            .is_some_and(|edit| edit.target_tab_id == tab_id)
        {
            self.modal_inputs.inline_edit = None;
            self.text_inputs.remove(&TextInputTarget::InlineEdit);
            cleared = true;
        }
        if self.go_to_path.open && self.go_to_path.target_tab_id == Some(tab_id) {
            self.go_to_path.open = false;
            self.go_to_path.target_tab_id = None;
            self.go_to_path.target_slot = None;
            self.go_to_path.input.clear();
            self.go_to_path.error = None;
            self.go_to_path.select_on_first_render = false;
            self.text_inputs.remove(&TextInputTarget::GoToPath);
            cleared = true;
        }
        if self
            .connect_form_ui
            .form
            .as_ref()
            .is_some_and(|form| form.target_tab_id == Some(tab_id))
        {
            self.connect_form_ui.form = None;
            cleared = true;
        }
        self.clear_pending_link_check_for_tab(tab_id, cx);
        cleared
    }

    pub(crate) fn close_tab_by_id(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(slot) = self.state.locate_tab_slot(tab_id) else {
            return;
        };
        let was_remote = self
            .state
            .find_tab(tab_id)
            .is_some_and(|tab| tab.remote().is_some());
        let fallback_tab_id = cx.resources().next_tab_id();
        if self.state.close_tab(tab_id, fallback_tab_id).is_none() {
            return;
        }
        let cleared_overlay = self.clear_overlays_for_tab(tab_id, cx);
        cleanup_edit_sessions_for_tab(cx, tab_id);
        if self.tab_switcher.open {
            let recent_tabs = self.state.pane(self.state.focused_slot).recent_tabs();
            if recent_tabs.is_empty() {
                self.tab_switcher.open = false;
                self.tab_switcher.index = 0;
            } else {
                self.tab_switcher.index = self.tab_switcher.index.min(recent_tabs.len() - 1);
            }
        }
        if was_remote {
            if self.send_command(AppCommand::CloseTab { tab_id }, cx) {
                self.mark_runtime_tab_released(tab_id, cx);
            } else {
                self.retry_close_tab(tab_id, cx);
            }
        }
        let drained_modals = self.drain_expired_modals();
        self.clear_filter(slot);
        self.pane_ui_mut(slot).selection_anchor = None;
        self.pane_ui_mut(slot).scroll = UniformListScrollHandle::new();
        if cleared_overlay || drained_modals {
            self.restore_focus_after_modal(window, cx);
        }
        crate::event_coordinator::schedule_sync_watched_local_dirs(cx);
        cx.notify();
    }

    pub(crate) fn move_tab_to_slot(
        &mut self,
        tab_id: TabId,
        target_slot: PaneSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(source_slot) = self.state.locate_tab_slot(tab_id) else {
            return false;
        };
        let fallback_tab_id = cx.resources().next_tab_id();
        if !self
            .state
            .move_tab_to_slot(tab_id, target_slot, fallback_tab_id)
        {
            return false;
        }
        for slot in [source_slot, target_slot] {
            self.clear_filter(slot);
            self.pane_ui_mut(slot).selection_anchor = None;
            self.pane_ui_mut(slot).scroll = UniformListScrollHandle::new();
        }
        if self.tab_switcher.open {
            self.tab_switcher.open = false;
            self.tab_switcher.index = 0;
        }
        self.focus_pane(target_slot, window, cx);
        crate::event_coordinator::schedule_sync_watched_local_dirs(cx);
        cx.notify();
        true
    }

    pub(crate) fn move_focused_tab_to_opposite_pane(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source_slot = self.state.focused_slot;
        let Some(tab_id) = self.state.pane(source_slot).active_tab_id() else {
            return;
        };
        self.move_tab_to_slot(tab_id, source_slot.opposite(), window, cx);
    }

    pub(crate) fn swap_active_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.state.swap_active_tabs() {
            return false;
        }
        self.clear_filters();
        self.left.selection_anchor = None;
        self.right.selection_anchor = None;
        self.reset_scroll_positions();
        if self.tab_switcher.open {
            self.tab_switcher.open = false;
            self.tab_switcher.index = 0;
        }
        self.focus_pane(self.state.focused_slot, window, cx);
        crate::event_coordinator::schedule_sync_watched_local_dirs(cx);
        cx.notify();
        true
    }

    pub(crate) fn activate_tab_in(
        &mut self,
        slot: PaneSlot,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous_tab = self.state.pane(slot).active_tab_id();
        if self.state.pane_mut(slot).activate_tab(tab_id) {
            if self.tab_switcher.open {
                self.tab_switcher.open = false;
                self.tab_switcher.index = 0;
            }
            self.clear_filter(slot);
            self.pane_ui_mut(slot).selection_anchor = None;
            if let Some(previous_tab) = previous_tab.filter(|previous| *previous != tab_id) {
                self.clear_pending_link_check_for_tab(previous_tab, cx);
            }
            self.pane_ui_mut(slot).scroll = UniformListScrollHandle::new();
            self.focus_pane(slot, window, cx);
            crate::event_coordinator::schedule_sync_watched_local_dirs(cx);
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn activate_tab(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(slot) = self.state.locate_tab_slot(tab_id) {
            self.activate_tab_in(slot, tab_id, window, cx);
        }
    }

    /// Creation-order cycle for `cmd-shift-[` / `]` within the focused pane.
    pub(crate) fn activate_tab_in_direction(
        &mut self,
        offset: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let slot = self.state.focused_slot;
        let pane = self.state.pane(slot);
        let tabs = pane.tabs();
        if tabs.is_empty() {
            return;
        }
        let current_index = pane
            .active_tab_id()
            .and_then(|active_tab_id| tabs.iter().position(|tab| tab.id == active_tab_id))
            .unwrap_or(0);
        let tab_count = tabs.len() as isize;
        let next_index = (current_index as isize + offset).rem_euclid(tab_count) as usize;
        if let Some(next_tab) = tabs.get(next_index) {
            let next_tab_id = next_tab.id;
            self.activate_tab_in(slot, next_tab_id, window, cx);
        }
    }

    pub(crate) fn tab_switcher_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.state.pane(self.state.focused_slot).recent_tabs().len();
        if count == 0 {
            return;
        }
        if !self.tab_switcher.open {
            self.tab_switcher.open = true;
            self.tab_switcher.index = if count > 1 { 1 } else { 0 };
            window.focus(&self.modal_focus, cx);
        } else {
            self.tab_switcher.index = (self.tab_switcher.index + 1) % count;
        }
        cx.notify();
    }

    pub(crate) fn tab_switcher_prev(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.state.pane(self.state.focused_slot).recent_tabs().len();
        if count == 0 {
            return;
        }
        if !self.tab_switcher.open {
            self.tab_switcher.open = true;
            self.tab_switcher.index = count - 1;
            window.focus(&self.modal_focus, cx);
        } else {
            self.tab_switcher.index =
                (self.tab_switcher.index as isize - 1).rem_euclid(count as isize) as usize;
        }
        cx.notify();
    }

    pub(crate) fn close_tab_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tab_switcher.open {
            return;
        }
        self.tab_switcher.open = false;
        self.tab_switcher.index = 0;
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn confirm_tab_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tab_switcher.open {
            return;
        }
        let slot = self.state.focused_slot;
        let tab_id = self
            .state
            .pane(slot)
            .recent_tabs()
            .get(self.tab_switcher.index)
            .copied();
        self.tab_switcher.open = false;
        self.tab_switcher.index = 0;
        if let Some(tab_id) = tab_id {
            self.activate_tab_in(slot, tab_id, window, cx);
        }
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn reset_scroll_positions(&mut self) {
        self.left.scroll = UniformListScrollHandle::new();
        self.right.scroll = UniformListScrollHandle::new();
    }

    pub(crate) fn send_command(&mut self, command: AppCommand, cx: &mut Context<Self>) -> bool {
        match self.runtime_client.try_send(command) {
            Ok(()) => true,
            Err(CommandDispatchError::ChannelFull) => {
                self.show_status(STATUS_BUSY_TRY_AGAIN.into(), cx);
                cx.notify();
                false
            }
            Err(CommandDispatchError::ChannelClosed) => {
                self.show_status(STATUS_CONNECTION_SERVICE_UNAVAILABLE.into(), cx);
                cx.notify();
                false
            }
        }
    }

    fn register_runtime_tabs(&self, cx: &mut App) {
        if !cx.has_global::<SessionCoordinator>() {
            return;
        }
        let tab_ids = self.state.all_tabs().map(|tab| tab.id);
        cx.global_mut::<SessionCoordinator>().register_runtime_tabs(
            self.window_session_id,
            self.runtime_client.clone(),
            tab_ids,
        );
    }

    fn register_runtime_tab(&self, tab_id: TabId, cx: &mut App) {
        if cx.has_global::<SessionCoordinator>() {
            cx.global_mut::<SessionCoordinator>().register_runtime_tabs(
                self.window_session_id,
                self.runtime_client.clone(),
                std::iter::once(tab_id),
            );
        }
    }

    fn mark_runtime_tab_released(&self, tab_id: TabId, cx: &mut App) {
        if cx.has_global::<SessionCoordinator>() {
            cx.global_mut::<SessionCoordinator>()
                .mark_runtime_tab_released(self.window_session_id, tab_id);
        }
    }

    fn retry_close_tab(&self, tab_id: TabId, cx: &mut App) {
        let runtime_client = self.runtime_client.clone();
        let window_session_id = self.window_session_id;
        cx.spawn(async move |cx| {
            match runtime_client
                .send_async(AppCommand::CloseTab { tab_id })
                .await
            {
                Ok(()) => {
                    cx.update(|cx| {
                        if cx.has_global::<SessionCoordinator>() {
                            cx.global_mut::<SessionCoordinator>()
                                .mark_runtime_tab_released(window_session_id, tab_id);
                        }
                    });
                }
                Err(error) => {
                    warn!(
                        tab_id = tab_id.0,
                        ?error,
                        "failed to release closed tab session"
                    );
                }
            }
        })
        .detach();
    }

    fn retry_disconnect_tab(&self, tab_id: TabId, cx: &mut App) {
        let runtime_client = self.runtime_client.clone();
        let window_session_id = self.window_session_id;
        cx.spawn(async move |cx| {
            match runtime_client
                .send_async(AppCommand::DisconnectTab { tab_id })
                .await
            {
                Ok(()) => {
                    cx.update(|cx| {
                        if cx.has_global::<SessionCoordinator>() {
                            cx.global_mut::<SessionCoordinator>()
                                .mark_runtime_tab_released(window_session_id, tab_id);
                        }
                    });
                }
                Err(error) => {
                    warn!(
                        tab_id = tab_id.0,
                        ?error,
                        "failed to disconnect switched tab session"
                    );
                }
            }
        })
        .detach();
    }
    /// Clone of this window's runtime client for process-wide event handling
    /// that must dispatch to the session owning a tab. `RuntimeClient` is a
    /// cheap channel handle.
    pub(crate) fn runtime_client(&self) -> RuntimeClient {
        self.runtime_client.clone()
    }
    /// Whether this window holds the tab with `tab_id` in either pane.
    pub(crate) fn owns_tab(&self, tab_id: TabId) -> bool {
        self.state.find_tab(tab_id).is_some()
    }

    /// Whether this window owns the tab referenced by `scope` and that tab's
    /// session is still live at `scope`'s epoch.
    pub(crate) fn accepts_remote_scope(&self, scope: &RemoteEventScope) -> bool {
        self.state.accepts_remote_event(scope)
    }

    /// The ids of every tab this window currently holds across both panes.
    pub(crate) fn tab_ids(&self) -> Vec<TabId> {
        self.state.all_tabs().map(|tab| tab.id).collect()
    }

    #[cfg(test)]
    pub(crate) fn remote_entry_snapshot(
        &self,
        tab_id: TabId,
        remote_path: &RemotePath,
    ) -> Option<RemoteSnapshot> {
        let remote = self.state.find_tab(tab_id)?.remote()?;
        let entry = remote
            .pane
            .entries
            .iter()
            .find(|entry| &entry.path == remote_path)?;
        Some(RemoteSnapshot {
            size: entry.size,
            modified_at: entry.modified_at,
        })
    }

    pub(crate) fn sync_remote_entry_snapshot(
        &mut self,
        tab_id: TabId,
        remote_path: &RemotePath,
        snapshot: RemoteSnapshot,
    ) -> bool {
        let Some(remote) = self
            .state
            .find_tab_mut(tab_id)
            .and_then(|tab| tab.remote_mut())
        else {
            return false;
        };
        let Some(entry) = remote
            .pane
            .entries
            .iter_mut()
            .find(|entry| &entry.path == remote_path)
        else {
            return false;
        };
        entry.size = snapshot.size;
        entry.modified_at = snapshot.modified_at;
        true
    }
    /// Show `message` in this window's status bar, but only if this window owns
    /// `tab_id`. Returns `true` when it did (so a process-wide caller iterating
    /// windows can stop after the owning one). Used by the event coordinator to
    /// surface an edit-session failure, which has no single owning window of its
    /// own — the owner is the window holding the session's tab.
    pub(crate) fn set_edit_status(
        &mut self,
        tab_id: TabId,
        message: String,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.owns_tab(tab_id) {
            return false;
        }
        self.show_status(message.into(), cx);
        true
    }

    /// Put a transient line in the status bar and arrange for it to go away.
    ///
    /// The message reports the outcome of one action, so it must not outlive
    /// that moment: without an expiry the bar keeps showing it until the user
    /// happens to trigger something else, and a stale "Path copied" reads as the
    /// app's current state. The timer is dropped with the workspace, and a newer
    /// message replaces this one via its own timer; the generation check keeps an
    /// older timer from clearing a newer line.
    pub(crate) fn show_status(&mut self, message: view_state::StatusLine, cx: &mut Context<Self>) {
        self.status_generation = self.status_generation.wrapping_add(1);
        let generation = self.status_generation;
        self.status_message = Some(message);
        cx.notify();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |workspace, cx| {
            executor.timer(view_state::StatusLine::LIFETIME).await;
            let _ = workspace.update(cx, |workspace, cx| {
                if workspace.status_generation != generation {
                    return;
                }
                if workspace.status_message.take().is_some() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Add a tab to `slot` without going through the runtime, for tests.
    #[cfg(test)]
    pub(crate) fn open_tab_in_for_test(&mut self, slot: PaneSlot, tab: PaneTabState) {
        self.state.pane_mut(slot).open_tab(tab);
    }

    #[cfg(test)]
    pub(crate) fn tab_for_test(&self, tab_id: TabId) -> Option<&PaneTabState> {
        self.state.find_tab(tab_id)
    }

    #[cfg(test)]
    pub(crate) fn status_message_for_test(&self) -> Option<String> {
        self.status_message.as_ref().map(|s| s.message.to_string())
    }

    /// Show the shared “Checking the link…” line and remember which entry owns
    /// it, so a completion (or a dropped completion) can clear exactly this
    /// message. `session_epoch` is `Some` for remote checks and `None` for local
    /// ones.
    pub(crate) fn begin_link_check(
        &mut self,
        tab_id: TabId,
        entry: EntryPath,
        session_epoch: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        self.pending_link_check = Some(PendingLinkCheck {
            tab_id,
            entry,
            session_epoch,
        });
        self.show_status(LINK_CHECK_STATUS.into(), cx);
        cx.notify();
    }

    /// Whether the link check owned by `tab_id`/`entry`/`session_epoch` is still
    /// the one whose status line is showing.
    pub(crate) fn link_check_is_current(
        &self,
        tab_id: TabId,
        entry: &EntryPath,
        session_epoch: Option<u64>,
    ) -> bool {
        self.pending_link_check.as_ref().is_some_and(|check| {
            check.tab_id == tab_id && &check.entry == entry && check.session_epoch == session_epoch
        })
    }

    /// Clear the pending check and its status line, but only when it still
    /// belongs to `tab_id`/`entry`/`session_epoch`. A completed or dropped
    /// result calls this so a stale “Checking the link…” can never outlive its
    /// request, while a newer message is left untouched.
    pub(crate) fn finish_link_check(
        &mut self,
        tab_id: TabId,
        entry: &EntryPath,
        session_epoch: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if !self.link_check_is_current(tab_id, entry, session_epoch) {
            return;
        }
        self.pending_link_check = None;
        if self
            .status_message
            .as_ref()
            .is_some_and(|line| line.message == LINK_CHECK_STATUS)
        {
            self.status_message = None;
        }
        cx.notify();
    }

    /// Drop any pending link check (e.g. the tab it belonged to is gone).
    pub(crate) fn clear_pending_link_check_status(&mut self, cx: &mut Context<Self>) {
        if self.pending_link_check.take().is_some()
            && self
                .status_message
                .as_ref()
                .is_some_and(|line| line.message == LINK_CHECK_STATUS)
        {
            self.status_message = None;
        }
        cx.notify();
    }
    /// Drop a pending link check only when it belongs to `tab_id`. Used when the
    /// user switches away from a tab: the request can never show its result in
    /// the newly active tab, but a check started in the tab being activated must
    /// be left alone.
    pub(crate) fn clear_pending_link_check_for_tab(
        &mut self,
        tab_id: TabId,
        cx: &mut Context<Self>,
    ) {
        if self
            .pending_link_check
            .as_ref()
            .is_some_and(|check| check.tab_id == tab_id)
        {
            self.clear_pending_link_check_status(cx);
        }
    }
    pub(crate) fn request_connect_for_tab(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.state.find_tab(tab_id) else {
            return;
        };
        if let Some(remote) = tab.remote() {
            if crate::workspace::helpers::connection_in_flight(&remote.connection) {
                return;
            }
            if let Some(settings) = remote.connection_settings.clone() {
                let profile_id = remote.profile_id;
                self.connect_tab_with(tab_id, *settings, profile_id, window, cx);
                return;
            }
        }
        self.open_connect_form_for_tab(tab_id, window, cx);
    }

    pub(crate) fn request_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab_id) = self.state.pane(self.state.focused_slot).active_tab_id() else {
            return;
        };
        self.request_connect_for_tab(tab_id, window, cx);
    }

    pub(crate) fn connect_tab_with(
        &mut self,
        tab_id: TabId,
        settings: ConnectionSettings,
        profile_id: Option<ProfileId>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.state.find_tab(tab_id) else {
            return;
        };
        if tab.remote().is_some_and(|remote| {
            crate::workspace::helpers::connection_in_flight(&remote.connection)
        }) {
            return;
        }
        let was_remote = tab.remote().is_some();
        let next_epoch = tab.session_epoch.saturating_add(1);
        let is_reconnect = tab
            .remote()
            .is_some_and(|remote| matches!(remote.connection, ConnectionState::Connected { .. }));

        let session_id = cx.resources().next_session_id();
        let pool_identity = profile_id
            .and_then(|profile_id| cx.resources().profiles.auth_fingerprint(profile_id))
            .map(ConnectionPoolIdentity::Saved)
            .unwrap_or(ConnectionPoolIdentity::Ephemeral(session_id));
        let connection_key = ConnectionKey::new(&settings, pool_identity.clone());
        let sent = self.send_command(
            AppCommand::ConnectTab(ConnectCommand {
                tab_id,
                session_id,
                session_epoch: next_epoch,
                profile_id: profile_id.unwrap_or(ProfileId(0)),
                pool_identity,
                settings: settings.clone(),
            }),
            cx,
        );
        if !sent {
            return;
        }
        // Idempotently register the tab in SessionCoordinator whenever ConnectTab
        // enters the runtime, so in-place switches and replacement tabs never leak actors.
        self.register_runtime_tab(tab_id, cx);

        if !was_remote {
            self.clear_overlays_for_tab(tab_id, cx);
        }
        let default_remote_hidden = cx.resources().config.config().show_remote_hidden_files;
        if let Some(tab) = self.state.find_tab_mut(tab_id) {
            if !was_remote {
                tab.show_hidden = default_remote_hidden;
            }
            if is_reconnect {
                tab.begin_reconnect(session_id);
            } else {
                tab.begin_connect(session_id);
            }
            tab.title = settings.host.clone();
            if let Some(remote) = tab.remote_mut() {
                let target_matches_settings =
                    remote.restored_target.as_ref().is_some_and(|target| {
                        target.host == settings.host
                            && target.port == settings.port
                            && target.username == settings.username
                    });
                if !target_matches_settings {
                    remote.restored_target = None;
                }
                remote.profile_id = profile_id;
                remote.connection_key = Some(Box::new(connection_key.clone()));
                remote.connection_settings = Some(Box::new(settings));
            }
        }
        cx.resources_mut().edit_sessions.update_epoch_for_tab(
            tab_id,
            next_epoch,
            Some(&connection_key),
        );
        self.drain_expired_modals();
        cx.notify();
    }
    /// Record one config write result and keep the Settings banner in sync.
    ///
    /// Returns whether the write reached disk. Discrete preferences use
    /// `finish_config_change`, which also repaints other windows; the
    /// external-editor field calls this directly because its Change handler
    /// already notifies on every keystroke.
    fn record_config_result(
        &mut self,
        result: Result<(), ConfigError>,
        operation: &'static str,
    ) -> bool {
        match result {
            Ok(()) => {
                self.config_error = None;
                true
            }
            Err(error) => {
                warn!(error = %error, "could not save {}", operation);
                self.config_error =
                    Some("Settings couldn’t be saved. Check file permissions.".into());
                false
            }
        }
    }

    /// Apply a discrete preference write, then refresh every window so controls
    /// in other windows cannot keep a stale config snapshot.
    pub(crate) fn finish_config_change(
        &mut self,
        result: Result<(), ConfigError>,
        operation: &'static str,
        cx: &mut Context<Self>,
    ) -> bool {
        let applied = self.record_config_result(result, operation);
        if applied {
            cx.refresh_windows();
        }
        applied
    }

    pub(crate) fn set_appearance(
        &mut self,
        appearance: AppearancePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let result = cx.resources_mut().config.set_appearance(appearance);
        self.finish_config_change(result, "app config", cx);

        let theme = match appearance {
            AppearancePreference::System => Theme::for_appearance(window.appearance()),
            AppearancePreference::Light => Theme::one_light(),
            AppearancePreference::Dark => Theme::one_dark(),
        };
        theme.install(cx);
        cx.notify();
    }
    pub(crate) fn open_log_folder(&self, cx: &mut Context<Self>) {
        if let Some(directory) = Path::new(self.log_file.as_str()).parent() {
            reveal_local_path(cx, directory);
        }
    }
    pub(crate) fn open_local_network_settings(&self, cx: &mut Context<Self>) {
        cx.open_url(macsftp_platform::MACOS_LOCAL_NETWORK_SETTINGS_URL);
    }
    pub(crate) fn copy_version_info(&self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(format!(
            "macSFTP {} ({})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::ARCH
        )));
    }

    /// Record a successful connection in `recents.json` (deduped by host/port/user/profile).
    fn recent_endpoint_for_tab(tab: &PaneTabState) -> Option<macsftp_storage::RecentEndpoint> {
        let remote = tab.remote()?;
        let settings = remote.connection_settings.as_ref();
        let restored = remote.restored_target.as_ref();
        let host = settings
            .map(|s| s.host.clone())
            .or_else(|| restored.map(|r| r.host.clone()))
            .unwrap_or_default();
        let port = settings
            .map(|s| s.port)
            .or_else(|| restored.map(|r| r.port))
            .unwrap_or(22);
        let username = settings
            .map(|s| s.username.clone())
            .or_else(|| restored.map(|r| r.username.clone()))
            .unwrap_or_default();
        if host.is_empty() || username.is_empty() {
            return None;
        }
        Some(macsftp_storage::RecentEndpoint {
            host,
            port,
            username,
            profile_id: remote.profile_id.map(|id| id.0),
        })
    }

    pub(crate) fn record_recent_for_tab(&mut self, tab_id: TabId, cx: &mut Context<Self>) {
        let Some(tab) = self.state.find_tab(tab_id) else {
            return;
        };
        let Some(endpoint) = Self::recent_endpoint_for_tab(tab) else {
            return;
        };
        let display_name = endpoint.profile_id.and_then(|id| {
            cx.resources()
                .profiles
                .find_profile(ProfileId(id))
                .map(|profile| profile.name.clone())
        });
        let last_remote_path = tab
            .remote()
            .and_then(|remote| remote.pane.path.as_ref())
            .map(|path| path.as_str().to_string());
        let last_connected_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        if let Err(error) = cx.resources_mut().recents.upsert(RecentEntryInput {
            host: endpoint.host,
            port: endpoint.port,
            username: endpoint.username,
            profile_id: endpoint.profile_id,
            display_name,
            last_remote_path,
            last_connected_at,
        }) {
            warn!(error = %error, "could not save recents.json");
        }
    }

    pub(crate) fn update_recent_remote_path_for_tab(
        &mut self,
        tab_id: TabId,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.state.find_tab(tab_id) else {
            return;
        };
        let Some(remote_path) = tab.remote().and_then(|remote| remote.pane.path.as_ref()) else {
            return;
        };
        let Some(endpoint) = Self::recent_endpoint_for_tab(tab) else {
            return;
        };
        let path_str = remote_path.as_str().to_string();
        if let Err(error) = cx
            .resources_mut()
            .recents
            .update_last_remote_path(&endpoint, &path_str)
        {
            warn!(error = %error, "could not update last_remote_path in recents.json");
        }
    }

    /// Open a recent connection inside `target_tab_id`.
    pub(crate) fn open_recent_connection_for_tab(
        &mut self,
        target_tab_id: TabId,
        recent_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = cx
            .resources()
            .recents
            .entries()
            .iter()
            .find(|entry| entry.id == recent_id)
            .cloned()
        else {
            return;
        };

        let remote_path = entry
            .last_remote_path
            .as_ref()
            .map(|path| RemotePath::new(path.clone()));
        let default_remote_hidden = cx.resources().config.config().show_remote_hidden_files;
        if let Some(tab) = self.state.find_tab_mut(target_tab_id) {
            if tab.remote().is_none() {
                tab.switch_to_remote(entry.host.clone(), default_remote_hidden);
            }
            if let Some(remote) = tab.remote_mut() {
                remote.restored_target = Some(Box::new(RestoredTabTarget {
                    host: entry.host.clone(),
                    port: entry.port,
                    username: entry.username.clone(),
                    profile_id: entry.profile_id.map(ProfileId),
                    remote_path: remote_path.clone(),
                }));
                remote.profile_id = entry.profile_id.map(ProfileId);
                if let Some(path) = remote_path {
                    remote.pane.path = Some(path);
                }
            }
        }

        if let Some(profile_id) = entry.profile_id.map(ProfileId)
            && cx.resources().profiles.find_profile(profile_id).is_some()
        {
            // Seed target_tab_id before loading credentials so auto-connect targets this exact tab.
            let mut seed = connect_form::ConnectForm::empty();
            seed.target_tab_id = Some(target_tab_id);
            self.connect_form_ui.form = Some(seed);
            self.use_profile_and_auto_connect(profile_id, window, cx);
            return;
        }

        self.open_connect_form_for_tab(target_tab_id, window, cx);
    }

    pub(crate) fn open_recent_connection(
        &mut self,
        recent_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_recent_connection_in_slot(recent_id, self.state.focused_slot, window, cx);
    }

    pub(crate) fn open_recent_connection_in_slot(
        &mut self,
        recent_id: u64,
        slot: PaneSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target_tab_id) = self.state.pane(slot).active_tab_id() else {
            return;
        };
        self.state.focused_slot = slot;
        self.open_recent_connection_for_tab(target_tab_id, recent_id, window, cx);
    }

    fn pane_input_blocked(&self, cx: &App) -> bool {
        self.top_overlay(cx)
            .is_some_and(modals::OverlayKind::blocks_pane_input)
    }
}

fn local_tab_title(path: &LocalPath) -> String {
    let raw = path.as_str();
    if raw == "/" || raw.is_empty() {
        return "/".to_string();
    }
    Path::new(raw)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "Local".to_string())
}
impl Focusable for Workspace {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.workspace_focus.clone()
    }
}
impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_window_title(window);
        self.prepare_connect_inputs(window, cx);
        self.prepare_profile_inputs(window, cx);
        self.prepare_text_inputs(window, cx);
        let theme = cx.theme().clone();

        let drawer_height = gpui_kit::base::motion::spring(
            ("transfer-drawer", "height"),
            if self.transfer_drawer.open {
                self.transfer_drawer.height
            } else {
                px(0.0)
            },
            drawer_height::DRAWER_SPRING.with_travel(self.transfer_drawer.resize.is_none()),
            window,
            cx,
        );
        let drawer_mounted = self.transfer_drawer.open || drawer_height > px(0.0);

        let main_area = div()
            .flex()
            .flex_1()
            .min_h_0()
            .on_mouse_move(cx.listener(
                |workspace, event: &gpui_kit::MouseMoveEvent, window, cx| {
                    workspace.apply_pane_divider_drag(event.position.x, window, cx);
                },
            ))
            .when(self.pane_split_drag.is_some(), |row| {
                row.cursor_col_resize()
            })
            .child(self.render_pane(PaneSlot::Left, window, cx))
            .child(self.render_pane_divider(window, cx))
            .child(self.render_pane(PaneSlot::Right, window, cx))
            .into_any_element();

        let workspace_content = if self.surface == WorkspaceSurface::Settings {
            self.render_settings(window, cx)
        } else {
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(self.render_window_chrome(cx))
                .child(main_area)
                .when(drawer_mounted, |workspace_root| {
                    workspace_root.child(self.render_transfer_drawer(drawer_height, window, cx))
                })
                .child(self.render_status_bar(cx))
                .into_any_element()
        };

        div()
            .id("workspace")
            .key_context("Workspace")
            .track_focus(&self.workspace_focus)
            // Always attach so clear works even before the tree re-renders
            // after drag start (drawer_resize may still be None on last paint).
            // Releasing anywhere in the window also ends a pane divider drag:
            // the content row only sees releases over itself, so letting go
            // over the tab bar would otherwise leave the divider stuck to the
            // pointer.
            .on_mouse_up(
                gpui_kit::MouseButton::Left,
                cx.listener(|workspace, _event, _window, cx| {
                    workspace.finish_pane_divider_drag(cx);
                    if workspace.transfer_drawer.resize.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .on_action(cx.listener(|workspace, _: &NewTab, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.open_new_tab(window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &CloseTab, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                if let Some(active_tab_id) = workspace
                    .state
                    .pane(workspace.state.focused_slot)
                    .active_tab_id()
                {
                    workspace.close_tab_by_id(active_tab_id, window, cx);
                }
            }))
            .on_action(
                cx.listener(|workspace, _: &MoveTabToOppositePane, window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.move_focused_tab_to_opposite_pane(window, cx);
                }),
            )
            .on_action(cx.listener(|workspace, _: &SwapActiveTabs, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.swap_active_tabs(window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &ActivateNextTab, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.activate_tab_in_direction(1, window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &ActivatePrevTab, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.activate_tab_in_direction(-1, window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &TabSwitcherNext, window, cx| {
                if workspace.top_overlay(cx).is_some_and(|overlay| {
                    overlay != modals::OverlayKind::TabSwitcher && overlay.blocks_pane_input()
                }) {
                    return;
                }
                workspace.tab_switcher_next(window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &TabSwitcherPrev, window, cx| {
                if workspace.top_overlay(cx).is_some_and(|overlay| {
                    overlay != modals::OverlayKind::TabSwitcher && overlay.blocks_pane_input()
                }) {
                    return;
                }
                workspace.tab_switcher_prev(window, cx);
            }))
            .on_action(
                cx.listener(|workspace, _: &ConfirmTabSwitcher, window, cx| {
                    workspace.confirm_tab_switcher(window, cx);
                }),
            )
            .on_action(cx.listener(|workspace, _: &FocusLeftPane, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.focus_pane(PaneSlot::Left, window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &FocusRightPane, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.focus_pane(PaneSlot::Right, window, cx);
            }))
            .on_action(
                cx.listener(|workspace, _: &ShowTransferDrawer, _window, cx| {
                    workspace.transfer_drawer.open = !workspace.transfer_drawer.open;
                    cx.notify();
                }),
            )
            .on_action(cx.listener(|workspace, _: &RefreshPane, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.refresh_focused_pane(window, cx);
            }))
            .on_action(
                cx.listener(|workspace, _: &PauseAllTransfers, _window, cx| {
                    workspace.pause_all_transfers(cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, _: &ResumeAllTransfers, _window, cx| {
                    workspace.resume_all_transfers(cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, _: &CancelAllTransfers, _window, cx| {
                    workspace.cancel_all_transfers(cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, _: &TransferSelection, _window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.transfer_selection_to_opposite_pane(workspace.state.focused_slot, cx);
                }),
            )
            .on_action(cx.listener(|workspace, _: &UploadSelection, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.upload_selection(cx);
            }))
            .on_action(cx.listener(|workspace, _: &UploadEditedFile, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.upload_selected_edit(cx);
            }))
            .on_action(
                cx.listener(|workspace, _: &DownloadSelection, _window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.download_selection(cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, _: &CompareSelectedFiles, window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.compare_selected_files(window, cx);
                }),
            )
            .on_action(cx.listener(|workspace, _: &ReconnectTab, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.request_connect(window, cx);
            }))
            .on_action(
                cx.listener(|workspace, _: &OpenCommandPalette, window, cx| {
                    workspace.open_command_palette(window, cx);
                }),
            )
            .on_action(cx.listener(|workspace, _: &CancelActiveModal, window, cx| {
                workspace.cancel_active_modal(window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &SelectNextEntry, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.move_selection(workspace.state.focused_slot, 1, cx);
            }))
            .on_action(cx.listener(|workspace, _: &SelectPrevEntry, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.move_selection(workspace.state.focused_slot, -1, cx);
            }))
            .on_action(
                cx.listener(|workspace, _: &SelectNextEntryExtend, _window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.move_selection_extend(workspace.state.focused_slot, 1, cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, _: &SelectPrevEntryExtend, _window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.move_selection_extend(workspace.state.focused_slot, -1, cx);
                }),
            )
            .on_action(cx.listener(|workspace, _: &PageDown, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.page_selection(workspace.state.focused_slot, 1, cx);
            }))
            .on_action(cx.listener(|workspace, _: &PageUp, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.page_selection(workspace.state.focused_slot, -1, cx);
            }))
            .on_action(cx.listener(|workspace, _: &SelectFirstEntry, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                let slot = workspace.state.focused_slot;
                workspace.pane_type_select_mut(slot).clear();
                workspace.select_index(slot, 0, cx);
            }))
            .on_action(cx.listener(|workspace, _: &SelectLastEntry, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                let slot = workspace.state.focused_slot;
                workspace.pane_type_select_mut(slot).clear();
                let n = workspace.entry_count(slot);
                if n > 0 {
                    workspace.select_index(slot, n - 1, cx);
                }
            }))
            .on_action(cx.listener(|workspace, _: &SelectAllEntries, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.select_all_visible(workspace.state.focused_slot, cx);
            }))
            .on_action(cx.listener(|workspace, _: &OpenSelectedEntry, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.open_selected_entry(window, cx);
            }))
            .on_action(
                cx.listener(|workspace, _: &QuickLookSelection, window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.quick_look_selection(window, cx);
                }),
            )
            .on_action(cx.listener(|workspace, _: &ParentDirectory, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.go_to_parent_directory(window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &NavigateBack, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.navigate_focused(HistoryOp::Back, window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &NavigateForward, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.navigate_focused(HistoryOp::Forward, window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &GoToPath, window, cx| {
                workspace.open_go_to_path(window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &FilterPane, window, cx| {
                workspace.open_filter_pane(window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &CopyPath, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.copy_focused_path(cx);
            }))
            .on_action(cx.listener(|workspace, _: &CopyFiles, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.copy_files(cx);
            }))
            .on_action(cx.listener(|workspace, _: &PasteFiles, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.paste_files(cx);
            }))
            .on_action(cx.listener(|workspace, _: &ShowInFinder, _window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.reveal_local_selection(cx);
            }))
            .on_action(cx.listener(
                |workspace, action: &OpenWithApplicationContextAction, _window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.open_local_path_with_application(
                        Path::new(&action.file_path),
                        Path::new(&action.app_path),
                        cx,
                    );
                },
            ))
            .on_action(cx.listener(
                |workspace, action: &OpenWithOtherContextAction, window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.open_local_path_with_other(action.file_path.clone(), window, cx);
                },
            ))
            .on_action(
                cx.listener(|workspace, action: &ConnectRecent, window, cx| {
                    workspace.open_recent_connection_in_slot(action.id, action.slot, window, cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, action: &CopyRecentEndpoint, _window, cx| {
                    workspace.copy_recent_endpoint(action.id, cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, action: &ForgetRecent, _window, cx| {
                    workspace.forget_recent_connection(action.id, cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, action: &MoveTabContextAction, window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.move_tab_to_slot(
                        TabId(action.tab_id),
                        action.target_slot,
                        window,
                        cx,
                    );
                }),
            )
            .on_action(
                cx.listener(|workspace, action: &SwitchTabToLocalAction, window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    let tab_id = TabId(action.tab_id);
                    if workspace
                        .state
                        .find_tab(tab_id)
                        .is_some_and(|tab| tab.local().is_some())
                    {
                        return;
                    }
                    let path = workspace.default_local_path.clone();
                    workspace.switch_tab_to_local(tab_id, path, window, cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, action: &NewTabInSlotAction, window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.open_new_tab_in(action.slot, window, cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, action: &CloseTabContextAction, window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.close_tab_by_id(TabId(action.tab_id), window, cx);
                }),
            )
            .on_action(cx.listener(|workspace, _: &DeleteSelection, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.request_delete_selection(window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &RenameEntry, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.begin_rename_selection(window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &NewFolder, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.begin_new_folder(window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &ChangePermissions, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.open_chmod_modal(window, cx);
            }))
            .on_action(cx.listener(|workspace, _: &SearchDirectory, window, cx| {
                if workspace.pane_input_blocked(cx) {
                    return;
                }
                workspace.open_directory_search_modal(window, cx);
            }))
            .on_action(
                cx.listener(|workspace, _: &ToggleHiddenFiles, _window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.toggle_hidden_files(cx);
                }),
            )
            // View ▸ Sort By. The header's click-to-toggle stays on
            // `apply_sort_field`; these set both field and direction, because
            // one app-wide menu bar cannot mark a per-tab sort state, so the
            // header is where the active sort shows (§12.2, §12.3).
            .on_action(
                cx.listener(|workspace, _: &SortByNameAscending, _window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.set_sort(FileSortField::Name, SortDirection::Ascending, cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, _: &SortByNameDescending, _window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.set_sort(FileSortField::Name, SortDirection::Descending, cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, _: &SortBySizeAscending, _window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.set_sort(FileSortField::Size, SortDirection::Ascending, cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, _: &SortBySizeDescending, _window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.set_sort(FileSortField::Size, SortDirection::Descending, cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, _: &SortByDateModifiedAscending, _window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.set_sort(FileSortField::ModifiedAt, SortDirection::Ascending, cx);
                }),
            )
            .on_action(
                cx.listener(|workspace, _: &SortByDateModifiedDescending, _window, cx| {
                    if workspace.pane_input_blocked(cx) {
                        return;
                    }
                    workspace.set_sort(FileSortField::ModifiedAt, SortDirection::Descending, cx);
                }),
            )
            .on_action(cx.listener(|workspace, _: &OpenSettings, window, cx| {
                if workspace.can_switch_surface(cx) {
                    workspace.modal_inputs.about_open = false;
                    workspace.surface = WorkspaceSurface::Settings;
                    workspace.settings.section = SettingsSection::General;
                    workspace.workspace_focus.focus(window, cx);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|workspace, _: &OpenProfiles, window, cx| {
                if workspace.can_switch_surface(cx) {
                    workspace.modal_inputs.about_open = false;
                    workspace.surface = WorkspaceSurface::Settings;
                    workspace.set_settings_section(SettingsSection::Profiles, cx);
                    workspace.workspace_focus.focus(window, cx);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|workspace, _: &ShowAbout, window, cx| {
                if workspace.can_switch_surface(cx) {
                    workspace.modal_inputs.about_open = true;
                    window.focus(&workspace.modal_focus, cx);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|workspace, _: &OpenLogFolder, _window, cx| {
                workspace.open_log_folder(cx);
            }))
            .on_action(cx.listener(|workspace, _: &CopyVersionInfo, _window, cx| {
                workspace.copy_version_info(cx);
            }))
            .on_action(cx.listener(|_workspace, _: &MinimizeWindow, window, _cx| {
                window.minimize_window();
            }))
            .on_action(cx.listener(|_workspace, _: &ZoomWindow, window, _cx| {
                window.zoom_window();
            }))
            .flex()
            .flex_col()
            .relative()
            .size_full()
            .bg(theme.colors.background)
            .text_color(theme.colors.text)
            .font_family(theme.fonts.ui_family.clone())
            // Keep this bottom-to-top paint order in exact reverse of
            // `OverlayKind::ALL` (`crates/app/src/workspace/modals.rs`).
            .child(workspace_content)
            .children(self.render_connect_form_modal(window, cx))
            .children(self.render_keyboard_interactive_modal(window, cx))
            .children(self.render_host_key_modal(window, cx))
            .children(self.render_transfer_conflict_modal(window, cx))
            .children(self.render_directory_search_modal(window, cx))
            .children(self.render_chmod_modal(window, cx))
            .children(self.render_delete_confirm_modal(window, cx))
            .children(self.render_profile_delete_confirm_modal(window, cx))
            .children(self.render_large_preview_modal(window, cx))
            .children(self.render_large_compare_modal(window, cx))
            .children(self.render_large_edit_modal(window, cx))
            .children(self.render_edit_conflict_modal(window, cx))
            .children(self.render_go_to_path_modal(window, cx))
            .children(self.render_about(window, cx))
            .children(self.render_tab_switcher(window, cx))
            .children(self.render_command_palette(window, cx))
    }
}

mod command_palette;
mod connect_form;
mod connection_fields;
mod context_menu;
mod directory_search;
mod drawer_height;
mod event_handling;
mod file_ops;
mod helpers;
mod modals;
mod nav;
mod overlay;
mod pane_split;
mod panes;
mod profiles;
mod remote_edit;
mod render;
pub(crate) mod settings_render;
#[cfg(test)]
mod tests;
mod text_inputs;
mod transfer_render;
mod transfers;
pub(crate) mod view_state;
use text_inputs::TextInputTarget;
mod visible_entries;

#[cfg(test)]
pub(crate) use remote_edit::ConflictChoice;
pub(crate) use remote_edit::cleanup_edit_sessions_for_tab;
pub(crate) use remote_edit::cleanup_edit_temp_dir;
pub(crate) use remote_edit::cleanup_orphaned_edit_sessions;
pub(crate) use remote_edit::conflict_remote_path;
pub(crate) use remote_edit::edit_notice_text;
