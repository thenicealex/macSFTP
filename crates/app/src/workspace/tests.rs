// Tests use unwrap/expect for fixtures; production keeps unwrap_used deny.
#![allow(clippy::unwrap_used)]
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, IntoElement, Pixels, Render, ScrollDelta, ScrollEvent,
    TestAppContext, VisualTestContext, Window, div, point, px, size,
};
use macsftp_core::{
    AppCommand, AuthCredential, AuthMethod, AuthMethodKind, ConflictDecision, ConflictPolicy,
    ConflictRequestId, ConnectionKey, ConnectionPoolIdentity, ConnectionProfile,
    ConnectionSettings, ConnectionState, DisconnectReason, EditPhase, EntryPath, ErrorCode,
    FileKind, FileSortField, FsSide, HostKeyPrompt, KeyboardInteractivePrompt,
    KeyboardInteractivePromptField, KeyboardInteractiveRequestId, LocalPath, MetadataPolicy,
    PaneSlot, PaneTabState, PaneTarget, ProfileId, RemoteDirSnapshot, RemoteEntry,
    RemoteEntryResolution, RemoteEventScope, RemoteOperationFailure, RemotePath, RemoteScoped,
    RestoredTabTarget, RuntimeBridgeConfig, SessionId, SortDirection, TabConnected,
    TabDisconnected, TabId, Timestamp, TransferConflictPrompt, TransferDirection, TransferEndpoint,
    TransferEvent, TransferId, TransferJob, TransferPlanId, TransferPlanProgress,
    TransferPlanSnapshot, TransferPlanState, TransferState, TrustRequestId, UserFacingError,
    WindowEvent, WindowSessionId,
};
use macsftp_core::{EditSession, EditSessionId, RemoteSnapshot};
use macsftp_platform::AppPaths;
use macsftp_sftp::{BridgeChannels, RuntimeClient};
use macsftp_storage::{
    AppearancePreference, ConfigError, PrivateKeyPassphraseUpdate, ProfileAuthUpdate,
    ProfileSaveRequest, SessionFile, SessionPaneGroupSnapshot, SessionStore, SessionTabKind,
    SessionTabSnapshot, SessionWindowSnapshot,
};
use macsftp_ui::{ActiveTheme as _, Appearance, Theme};

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::{
    STATUS_BUSY_TRY_AGAIN, STATUS_CONNECTION_SERVICE_UNAVAILABLE, Workspace, WorkspaceSurface,
};
use crate::app_actions::{
    self, ActivateNextTab, ActivatePrevTab, CancelActiveModal, CloseTab, ConnectRecent, CopyPath,
    FilterPane, GoToPath, NavigateBack, NewTab, OpenProfiles, OpenSettings, PageDown,
    SelectAllEntries, SelectNextEntry, SelectNextEntryExtend, SelectPrevEntry, ShowAbout,
    ShowTransferDrawer, SortByNameAscending, SortBySizeAscending, SortBySizeDescending,
    ToggleHiddenFiles,
};
use crate::resources::{ActiveResources, ActiveTransfers};
use crate::session_coordinator::SessionCoordinator;
use crate::workspace::ConflictChoice;
use crate::workspace::connect_form::ConnectForm;
use crate::workspace::drawer_height::TransferDrawerResize;
use crate::workspace::helpers::format_recent_label;
use crate::workspace::overlay::{OVERLAY_FADE, OverlayFade};
use crate::workspace::profiles::{PassphrasePolicy, ProfileEditorState, ProfileRouteKind};
use crate::workspace::profiles::{SettingsSection, profile_matches_filter};
use crate::workspace::render::DragPayload;
use crate::workspace::transfer_render::{PROGRESS_SMOOTHING, painted_progress};
use macsftp_core::HistoryOp;
use macsftp_ui::InputState;

const TEST_REMOTE_ROOT: &str = "/home/tester";
/// In a fresh dual-pane window, Left opens as Local (`TabId(1)`) and Right opens
/// as Empty (`TabId(2)`), which becomes the default remote tab in legacy tests.
const DEFAULT_LOCAL_TAB_ID: TabId = TabId(1);
const DEFAULT_REMOTE_TAB_ID: TabId = TabId(2);

fn save_profile_fixture(cx: &mut App, profile: ConnectionProfile) -> ConnectionProfile {
    let auth = match &profile.auth {
        AuthMethod::Password { .. } => ProfileAuthUpdate::Password {
            password: Some("test-password".into()),
        },
        AuthMethod::PrivateKey { key_path, .. } => ProfileAuthUpdate::PrivateKey {
            key_path: key_path.clone(),
            passphrase: PrivateKeyPassphraseUpdate::NoPassphrase,
        },
        AuthMethod::KeyboardInteractive => ProfileAuthUpdate::KeyboardInteractive,
        AuthMethod::SshAgent { socket_path } => ProfileAuthUpdate::SshAgent {
            socket_path: socket_path.clone(),
        },
    };
    cx.resources_mut()
        .profiles
        .save_request(ProfileSaveRequest {
            profile_id: profile.id,
            name: profile.name,
            host: profile.host,
            port: profile.port,
            username: profile.username,
            auth,
            route: profile.route,
            default_remote_path: profile.default_remote_path,
        })
        .expect("save profile fixture")
        .profile
}

fn save_settings_fixture(
    cx: &mut App,
    profile_id: ProfileId,
    name: &str,
    settings: &ConnectionSettings,
) -> ConnectionProfile {
    let auth = match &settings.auth {
        AuthCredential::Password { password } => ProfileAuthUpdate::Password {
            password: Some(password.clone()),
        },
        AuthCredential::PrivateKey {
            key_path,
            passphrase,
        } => ProfileAuthUpdate::PrivateKey {
            key_path: LocalPath::new(key_path.clone()),
            passphrase: passphrase
                .as_ref()
                .map(|passphrase| PrivateKeyPassphraseUpdate::Remember(passphrase.clone()))
                .unwrap_or(PrivateKeyPassphraseUpdate::NoPassphrase),
        },
        AuthCredential::KeyboardInteractive => ProfileAuthUpdate::KeyboardInteractive,
        AuthCredential::SshAgent { socket_path } => ProfileAuthUpdate::SshAgent {
            socket_path: socket_path.as_ref().map(LocalPath::new),
        },
    };
    let route = match &settings.route {
        macsftp_core::ResolvedConnectionRoute::Direct => macsftp_core::ConnectionRoute::Direct,
        macsftp_core::ResolvedConnectionRoute::ProxyCommand { command } => {
            macsftp_core::ConnectionRoute::ProxyCommand {
                command: command.clone(),
            }
        }
        macsftp_core::ResolvedConnectionRoute::JumpHost { .. } => {
            panic!("test fixtures must save jump routes through ProfileSaveRequest")
        }
    };
    cx.resources_mut()
        .profiles
        .save_request(ProfileSaveRequest {
            profile_id,
            name: name.into(),
            host: settings.host.clone(),
            port: settings.port,
            username: settings.username.clone(),
            auth,
            route,
            default_remote_path: None,
        })
        .expect("save settings fixture")
        .profile
}

/// Per-process unique sequence so parallel test invocations never share a
/// temp directory (AGENTS.md §9; audit TEST-001).
static TEMP_DIR_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn unique_temp_dir(label: &str) -> std::path::PathBuf {
    let sequence = TEMP_DIR_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "macsftp-app-test-{label}-{}-{sequence}",
        std::process::id()
    ))
}

fn edit_session_fixture(
    id: EditSessionId,
    remote_path: RemotePath,
    local_temp_path: LocalPath,
) -> EditSession {
    EditSession {
        id,
        io_path: remote_path.clone(),
        remote_path,
        tab_id: DEFAULT_REMOTE_TAB_ID,
        session_epoch: 1,
        profile_id: ProfileId(0),
        connection_key: manual_connection_key(),
        local_temp_path,
        phase: EditPhase::Editing,
        remote_snapshot: RemoteSnapshot {
            size: Some(10),
            modified_at: None,
        },
        pending_check_id: None,
        checking_local_mtime: None,
        local_modified: false,
        local_baseline: None,
    }
}

fn write_edit_temp_fixture(
    cx: &mut App,
    file_name: &str,
    contents: &[u8],
) -> (EditSessionId, LocalPath) {
    let session_id = cx.resources_mut().edit_sessions.next_id();
    let temp_path = LocalPath::new(format!(
        "{}/{}/{}/{file_name}",
        cx.resources().app_paths.edits_dir.as_str(),
        cx.resources().edit_run_id,
        session_id.0
    ));
    let parent = std::path::Path::new(temp_path.as_str())
        .parent()
        .expect("edit temp has a parent directory");
    std::fs::create_dir_all(parent).expect("create edit temp directory");
    std::fs::write(temp_path.as_str(), contents).expect("write edit temp");
    (session_id, temp_path)
}

fn write_unique_temp_file(
    label: &str,
    file_name: &str,
    contents: &[u8],
) -> (std::path::PathBuf, LocalPath) {
    let dir = unique_temp_dir(label);
    std::fs::create_dir_all(&dir).expect("create temp fixture directory");
    let file = dir.join(file_name);
    std::fs::write(&file, contents).expect("write temp fixture file");
    let path = LocalPath::new(file.to_string_lossy().to_string());
    (dir, path)
}

thread_local! {
    static REOPENED_EDIT_PATHS: RefCell<Vec<LocalPath>> = const { RefCell::new(Vec::new()) };
    /// Paths the workspace asked macOS to open, in call order.
    static OPENED_SYSTEM_PATHS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Paths the workspace asked Finder to reveal, in call order.
    static REVEALED_PATHS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn record_edit_reopen(temp: &LocalPath, _editor: Option<&str>) -> std::io::Result<()> {
    REOPENED_EDIT_PATHS.with(|paths| paths.borrow_mut().push(temp.clone()));
    Ok(())
}

fn record_system_open(_cx: &App, path: &std::path::Path) {
    OPENED_SYSTEM_PATHS.with(|paths| paths.borrow_mut().push(path.display().to_string()));
}

fn record_system_reveal(_cx: &App, path: &std::path::Path) {
    REVEALED_PATHS.with(|paths| paths.borrow_mut().push(path.display().to_string()));
}

/// Record every system open/reveal instead of reaching LaunchServices, which the
/// test platform implements as `unimplemented!()`.
fn install_system_path_seams() {
    crate::workspace::set_system_path_opener(record_system_open);
    crate::workspace::set_system_path_revealer(record_system_reveal);
}

fn init_workspace(
    cx: &mut TestAppContext,
) -> (Entity<Workspace>, VisualTestContext, BridgeChannels) {
    init_workspace_with_paths(cx, temp_app_paths(), false)
}

fn fill_command_channel(channels: &BridgeChannels) {
    while channels
        .command_tx
        .try_send(AppCommand::CloseTab { tab_id: TabId(999) })
        .is_ok()
    {}
    assert!(
        channels.command_tx.is_full(),
        "command channel must be full"
    );
}

fn set_left_local_path(
    workspace: &mut Workspace,
    path: LocalPath,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let tab_id = workspace.left_tab().expect("left tab must exist").id;
    if workspace
        .state
        .find_tab(tab_id)
        .is_some_and(|tab| tab.local().is_some())
    {
        workspace.navigate_tab_local(tab_id, path, HistoryOp::Replace, window, cx);
    } else {
        workspace.switch_tab_to_local(tab_id, path, window, cx);
    }
}

fn connect_right_with(
    workspace: &mut Workspace,
    settings: ConnectionSettings,
    profile_id: Option<ProfileId>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let tab_id = workspace.right_tab().expect("right tab must exist").id;
    workspace.connect_tab_with(tab_id, settings, profile_id, window, cx);
}

impl Workspace {
    fn begin_edit(
        &mut self,
        remote_path: RemotePath,
        size: Option<u64>,
        modified_at: Option<Timestamp>,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab_id) = self.right_tab().map(|tab| tab.id) {
            self.begin_edit_for_tab(tab_id, remote_path, size, modified_at, cx);
        }
    }

    fn begin_edit_resolved(
        &mut self,
        remote_path: RemotePath,
        io_path: RemotePath,
        size: Option<u64>,
        modified_at: Option<Timestamp>,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab_id) = self.right_tab().map(|tab| tab.id) {
            self.begin_edit_resolved_for_tab(tab_id, remote_path, io_path, size, modified_at, cx);
        }
    }

    fn navigate_pane_local(
        &mut self,
        path: LocalPath,
        op: HistoryOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab_id) = self.left_tab().map(|tab| tab.id) {
            self.navigate_tab_local(tab_id, path, op, window, cx);
        }
    }

    fn navigate_pane_remote(&mut self, path: RemotePath, op: HistoryOp, cx: &mut Context<Self>) {
        if let Some(tab_id) = self.right_tab().map(|tab| tab.id) {
            self.navigate_tab_remote(tab_id, path, op, cx);
        }
    }

    fn begin_upload(&mut self, sources: Vec<LocalPath>, cx: &mut Context<Self>) {
        if let (Some(local_id), Some(remote_id)) = (
            self.left_tab().map(|tab| tab.id),
            self.right_tab().map(|tab| tab.id),
        ) {
            self.begin_upload_between(local_id, remote_id, sources, cx);
        }
    }

    fn begin_download(&mut self, sources: Vec<RemotePath>, cx: &mut Context<Self>) {
        if let (Some(local_id), Some(remote_id)) = (
            self.left_tab().map(|tab| tab.id),
            self.right_tab().map(|tab| tab.id),
        ) {
            self.begin_download_between(remote_id, local_id, sources, cx);
        }
    }

    fn apply_sort_field(&mut self, field: FileSortField, cx: &mut Context<Self>) {
        self.apply_sort_field_for(self.state.focused_slot, field, cx);
    }
}

fn set_local_path_and_wait(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
    path: LocalPath,
) {
    workspace.update_in(cx, |workspace, window, cx| {
        set_left_local_path(workspace, path, window, cx);
    });
    cx.run_until_parked();
    cx.run_until_parked();
}

fn init_workspace_with_paths(
    cx: &mut TestAppContext,
    app_paths: AppPaths,
    restore_session: bool,
) -> (Entity<Workspace>, VisualTestContext, BridgeChannels) {
    let config = macsftp_storage::ConfigStore::with_defaults(app_paths.config_file.clone());
    let mut session_coordinator =
        SessionCoordinator::new(SessionStore::open_or_empty(app_paths.session_file.clone()));
    let restore_snapshot = restore_session
        .then(|| session_coordinator.take_restore_session())
        .and_then(|session| session.windows.into_iter().next());
    let window_session_id = restore_snapshot
        .as_ref()
        .map(|snapshot| snapshot.id)
        .unwrap_or_else(|| session_coordinator.allocate_window_id());
    session_coordinator.register_window(window_session_id);
    cx.update(|cx| {
        Theme::dark().install(cx);
        app_actions::init(cx);
        // Shared globals must exist before `Workspace::new` (which reads
        // them). A fresh `AppResources` per test → fresh tab-id counter
        // starting at 1, keeping each test isolated.
        cx.set_global(crate::resources::AppResources::load_for_test(
            app_paths, config,
        ));
        cx.set_global(session_coordinator);
        cx.set_global(crate::resources::SharedTransfers::default());
    });
    let channels = BridgeChannels::new(&RuntimeBridgeConfig::default());
    let client = RuntimeClient::new(channels.command_tx.clone());
    let window = cx.add_window(|window, cx| {
        let workspace =
            cx.new(|cx| Workspace::new(client, window_session_id, restore_snapshot, window, cx));
        gpui_kit::base::Root::new(workspace, window, cx)
    });
    let workspace = window
        .root(cx)
        .expect("component root view should be available")
        .read_with(cx, |root, _| root.view().clone().downcast::<Workspace>())
        .expect("component root must retain Workspace content");
    let visual_cx = VisualTestContext::from_window(window.into(), cx);
    (workspace, visual_cx, channels)
}

/// A unique temp `AppPaths` per call so parallel tests never share a
/// `profiles.json` (current architecture §14: tests must not clobber each other's files).
fn temp_app_paths() -> AppPaths {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    let home = format!(
        "{}/macsftp-test-home-{}-{}",
        std::env::temp_dir().display(),
        std::process::id(),
        seq
    );
    let app_paths = AppPaths::from_home_dir(&home);
    // Mirror production main.rs: create the app support dirs so the
    // profiles.json write succeeds (otherwise save hits ENOENT).
    let _ = app_paths.ensure_directories();
    app_paths
}

fn test_settings() -> ConnectionSettings {
    ConnectionSettings {
        host: "mock.example.com".to_string(),
        port: 22,
        username: "tester".to_string(),
        auth: AuthCredential::Password {
            password: "secret".to_string(),
        },
        route: macsftp_core::ResolvedConnectionRoute::Direct,
    }
}

/// The connection identity a manual (`connect_with(test_settings(), None)`)
/// tab captures: the same key production derives in `connect_with` from
/// these settings and an ephemeral session id. Tests that need a different
/// physical connection build variants of it.
fn test_connection_key(session_id: SessionId) -> ConnectionKey {
    ConnectionKey::new(
        &test_settings(),
        ConnectionPoolIdentity::Ephemeral(session_id),
    )
}

#[gpui_kit::test]
fn local_network_recovery_opens_the_macos_privacy_pane(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.open_local_network_settings(cx);
    });

    assert_eq!(
        cx.opened_url().as_deref(),
        Some(macsftp_platform::MACOS_LOCAL_NETWORK_SETTINGS_URL)
    );
}

/// Drive the mock connect flow up to the host key prompt: send the
/// connect command on the Right tab and inject the actor's `HostKeyUnknown` event.
fn connect_and_prompt(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> HostKeyPrompt {
    let tab_id = workspace.update_in(cx, |workspace, window, cx| {
        let tab_id = workspace.right_tab().expect("right tab").id;
        workspace.connect_tab_with(tab_id, test_settings(), None, window, cx);
        tab_id
    });
    let prompt = HostKeyPrompt {
        request_id: TrustRequestId(1),
        tab_id,
        session_id: SessionId(1),
        session_epoch: 1,
        host: "mock.example.com".to_string(),
        port: 22,
        algorithm: "ssh-ed25519".to_string(),
        fingerprint_sha256: "SHA256:mock".to_string(),
    };
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.handle_window_event(WindowEvent::HostKeyUnknown(prompt.clone()), window, cx);
    });
    prompt
}

#[gpui_kit::test]
fn new_tab_and_close_tab_actions_manage_tab_store(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.state.left.tabs().len(),
            1,
            "left starts with one local tab"
        );
        assert_eq!(workspace.state.left.active_tab_id(), Some(TabId(1)));
        assert_eq!(
            workspace.state.right.tabs().len(),
            1,
            "right starts with one empty tab"
        );
        assert_eq!(workspace.state.right.active_tab_id(), Some(TabId(2)));
        assert!(matches!(
            workspace.right_tab().expect("right tab").target,
            PaneTarget::Empty
        ));
    });

    cx.dispatch_action(NewTab);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.left.tabs().len(), 2);
        assert_eq!(
            workspace.state.left.active_tab_id(),
            Some(TabId(3)),
            "new tab becomes active in focused pane"
        );
    });

    cx.dispatch_action(CloseTab);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.left.tabs().len(), 1);
        assert_eq!(
            workspace.state.left.active_tab_id(),
            Some(TabId(1)),
            "closing the active tab activates the remaining tab"
        );
    });

    cx.dispatch_action(CloseTab);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.state.left.tabs().len(),
            1,
            "closing the last tab replaces it with a fresh Empty tab"
        );
        let replacement = workspace.left_tab().expect("replacement empty tab");
        assert_ne!(
            replacement.id,
            TabId(1),
            "replacement must allocate fresh TabId"
        );
        assert!(matches!(replacement.target, PaneTarget::Empty));
    });
}

#[gpui_kit::test]
fn tab_switching_cycles_through_tabs(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.dispatch_action(NewTab); // left tabs: 1, 3 — active 3

    cx.dispatch_action(ActivateNextTab);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.left.active_tab_id(), Some(TabId(1)));
    });

    cx.dispatch_action(ActivatePrevTab);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.left.active_tab_id(), Some(TabId(3)));
    });
}

#[gpui_kit::test]
fn keyboard_shortcut_opens_new_tab(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    cx.simulate_keystrokes("cmd-t");
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.state.left.tabs().len(),
            2,
            "cmd-t must dispatch NewTab via the Workspace key context"
        );
    });
}

#[gpui_kit::test]
fn keyboard_selection_moves_through_local_entries(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    // Point the local pane at a real, deterministic directory so the
    // selection indices are stable (directory-first sort: beta, alpha, gamma).
    let dir = unique_temp_dir("sel");
    std::fs::create_dir_all(&dir).expect("create temp dir");
    std::fs::write(dir.join("alpha.txt"), b"a").expect("write alpha.txt");
    std::fs::create_dir(dir.join("beta")).expect("create beta dir");
    std::fs::write(dir.join("gamma.txt"), b"g").expect("write gamma.txt");
    let local_root = LocalPath::new(dir.to_string_lossy().into_owned());

    set_local_path_and_wait(&workspace, &mut cx, local_root.clone());

    cx.dispatch_action(SelectNextEntry);
    cx.dispatch_action(SelectNextEntry);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.focused_slot, PaneSlot::Left);
        let tab = workspace.left_tab().expect("active left tab must exist");
        let expected = EntryPath::Local(tab.local().expect("local").entries[1].path.clone());
        assert_eq!(tab.selection.selected_paths, vec![expected]);
    });

    cx.dispatch_action(SelectPrevEntry);
    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.left_tab().expect("active left tab must exist");
        let expected = EntryPath::Local(tab.local().expect("local").entries[0].path.clone());
        assert_eq!(tab.selection.selected_paths, vec![expected]);
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn page_down_moves_by_ten_on_visible_list(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("page-down");
    for i in 0..15 {
        std::fs::write(fixture.join(format!("f{i:02}.txt")), b"x").expect("write file");
    }

    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert_eq!(
            workspace.entry_count(PaneSlot::Left),
            15,
            "fixture has 15 plain files"
        );
        workspace.select_index(PaneSlot::Left, 0, cx);
    });

    cx.run_until_parked();
    let visible_rows = cx
        .debug_bounds("left-list-container-viewport")
        .map(|viewport| ((viewport.size.height / px(28.0)).floor() as usize).max(1))
        .expect("left list viewport");
    cx.dispatch_action(PageDown);
    workspace.read_with(&cx, |workspace, _cx| {
        assert_eq!(
            workspace.selected_index(PaneSlot::Left),
            Some(visible_rows.min(14)),
            "page down steps by the rows currently on screen"
        );
        let tab = workspace.left_tab().expect("active tab");
        assert_eq!(
            tab.selection.selected_paths.len(),
            1,
            "page down single-selects"
        );
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn shift_down_extends_selection_range(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("shift-range");
    for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        std::fs::write(fixture.join(name), b"x").expect("write file");
    }

    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert_eq!(workspace.entry_count(PaneSlot::Left), 5);
        // Anchor at visible index 1, then extend to 3.
        workspace.select_index(PaneSlot::Left, 1, cx);
        workspace.extend_selection_to(PaneSlot::Left, 3, cx);
        let tab = workspace.left_tab().expect("active tab");
        assert_eq!(
            tab.selection.selected_paths.len(),
            3,
            "closed range [1,3] yields three paths"
        );
    });

    // Shift-down from the active edge continues the range.
    cx.dispatch_action(SelectNextEntryExtend);
    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.left_tab().expect("active tab");
        assert_eq!(
            tab.selection.selected_paths.len(),
            4,
            "shift-down grows selection by one"
        );
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn mouse_click_supports_cmd_toggle_and_shift_range(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("mouse-multiselect");
    for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        std::fs::write(fixture.join(name), b"x").expect("write file");
    }

    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert_eq!(workspace.entry_count(PaneSlot::Left), 5);

        let make_click = |modifiers: gpui_kit::Modifiers| {
            gpui_kit::ClickEvent::Mouse(gpui_kit::MouseClickEvent {
                down: gpui_kit::MouseDownEvent {
                    button: gpui_kit::MouseButton::Left,
                    position: Default::default(),
                    modifiers,
                    click_count: 1,
                    first_mouse: false,
                },
                up: gpui_kit::MouseUpEvent {
                    button: gpui_kit::MouseButton::Left,
                    position: Default::default(),
                    modifiers,
                    click_count: 1,
                },
            })
        };

        // Plain click on index 1 selects only index 1.
        let plain_click = make_click(Default::default());
        workspace.on_row_clicked(PaneSlot::Left, 1, &plain_click, window, cx);
        assert_eq!(
            workspace
                .left_tab()
                .expect("tab")
                .selection
                .selected_paths
                .len(),
            1
        );

        // ⌘-click on index 3 adds index 3 to the selection (total 2).
        let cmd_click = make_click(gpui_kit::Modifiers {
            platform: true,
            ..Default::default()
        });
        workspace.on_row_clicked(PaneSlot::Left, 3, &cmd_click, window, cx);
        assert_eq!(
            workspace
                .left_tab()
                .expect("tab")
                .selection
                .selected_paths
                .len(),
            2,
            "cmd-click adds a row to selection"
        );

        // ⌘-click on index 1 again deselects it (leaving only index 3).
        workspace.on_row_clicked(PaneSlot::Left, 1, &cmd_click, window, cx);
        let selected = &workspace.left_tab().expect("tab").selection.selected_paths;
        assert_eq!(
            selected.len(),
            1,
            "cmd-click on selected row toggles it off"
        );
        assert_eq!(
            selected[0],
            workspace.entry_path_at(PaneSlot::Left, 3).expect("path")
        );

        // Plain click on index 0 resets selection to only index 0.
        workspace.on_row_clicked(PaneSlot::Left, 0, &plain_click, window, cx);
        assert_eq!(
            workspace
                .left_tab()
                .expect("tab")
                .selection
                .selected_paths
                .len(),
            1
        );

        // Shift-click on index 3 extends range from 0 to 3 (4 items).
        let shift_click = make_click(gpui_kit::Modifiers {
            shift: true,
            ..Default::default()
        });
        workspace.on_row_clicked(PaneSlot::Left, 3, &shift_click, window, cx);
        assert_eq!(
            workspace
                .left_tab()
                .expect("tab")
                .selection
                .selected_paths
                .len(),
            4,
            "shift-click extends range [0, 3]"
        );
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn shift_selection_replaces_filtered_out_anchor(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let tab = workspace
            .left_tab_mut()
            .expect("workspace has an active left tab");
        tab.local_mut().expect("local").entries = ["a.txt", "b.txt", "c.txt", "d.txt"]
            .into_iter()
            .map(|name| macsftp_core::LocalEntry {
                name: name.into(),
                path: LocalPath::new(format!("/selection/{name}")),
                kind: FileKind::File,
                size: None,
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            })
            .collect();
        workspace.select_index(PaneSlot::Left, 0, cx);
        workspace.left.filter.query = "b".into();
        workspace.extend_selection_to(PaneSlot::Left, 0, cx);
        workspace.left.filter.query.clear();
        workspace.move_selection_extend(PaneSlot::Left, 1, cx);
        let selected = &workspace
            .left_tab()
            .expect("active tab survives selection")
            .selection
            .selected_paths;
        assert_eq!(
            selected,
            &vec![
                EntryPath::Local(LocalPath::new("/selection/b.txt")),
                EntryPath::Local(LocalPath::new("/selection/c.txt")),
            ],
            "extending after filtering must use the replacement anchor"
        );
    });
}

#[gpui_kit::test]
fn shift_selection_preserves_visible_range_when_anchor_is_filtered(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let tab = workspace
            .left_tab_mut()
            .expect("workspace has an active left tab");
        tab.local_mut().expect("local").entries = ["a.txt", "b-match.txt", "c-match.txt"]
            .into_iter()
            .map(|name| macsftp_core::LocalEntry {
                name: name.into(),
                path: LocalPath::new(format!("/selection/{name}")),
                kind: FileKind::File,
                size: None,
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            })
            .collect();
        workspace.select_index(PaneSlot::Left, 0, cx);
        workspace.extend_selection_to(PaneSlot::Left, 2, cx);
        workspace.left.filter.query = "match".into();
        workspace.move_selection_extend(PaneSlot::Left, 1, cx);
        assert_eq!(
            workspace
                .left_tab()
                .expect("active tab survives filtering")
                .selection
                .selected_paths,
            vec![
                EntryPath::Local(LocalPath::new("/selection/b-match.txt")),
                EntryPath::Local(LocalPath::new("/selection/c-match.txt")),
            ],
            "a hidden anchor must not discard the remaining visible selection"
        );
    });
}

#[gpui_kit::test]
fn large_directory_selection_smoke(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let local_entries: Vec<macsftp_core::LocalEntry> = (0..10_000)
            .map(|index| macsftp_core::LocalEntry {
                name: format!("entry-{index:05}.txt"),
                path: LocalPath::new(format!("/selection/entry-{index:05}.txt")),
                kind: FileKind::File,
                size: None,
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            })
            .collect();
        let remote_entries: Vec<RemoteEntry> = local_entries
            .iter()
            .map(|entry| RemoteEntry {
                name: entry.name.clone(),
                path: RemotePath::new(entry.path.as_str()),
                kind: entry.kind,
                size: None,
                permissions: None,
                modified_at: None,
                link_target: None,
            })
            .collect();
        workspace
            .left_tab_mut()
            .expect("left tab")
            .local_mut()
            .expect("local")
            .entries = local_entries;
        let right = workspace.right_tab_mut().expect("right tab");
        right.switch_to_remote("srv", false);
        right.remote_mut().expect("remote").pane.entries = remote_entries;

        for side in [PaneSlot::Left, PaneSlot::Right] {
            workspace.pane_filter_mut(side).query = "ENTRY".into();
            let started = std::time::Instant::now();
            workspace.select_all_visible(side, cx);
            assert_eq!(
                workspace
                    .active_tab(side)
                    .expect("active tab")
                    .selection
                    .selected_paths
                    .len(),
                10_000
            );
            let select_all_elapsed = started.elapsed();
            workspace.select_index(side, 0, cx);
            let started = std::time::Instant::now();
            workspace.extend_selection_to(side, 9_999, cx);
            assert_eq!(
                workspace
                    .active_tab(side)
                    .expect("active tab")
                    .selection
                    .selected_paths
                    .len(),
                10_000
            );
            let range_elapsed = started.elapsed();
            let started = std::time::Instant::now();
            workspace.move_selection_extend(side, -1, cx);
            assert_eq!(
                workspace
                    .active_tab(side)
                    .expect("active tab")
                    .selection
                    .selected_paths
                    .len(),
                9_999
            );
            eprintln!(
                "10k {side:?}: select-all={select_all_elapsed:?}, range={range_elapsed:?}, shrink={:?}",
                started.elapsed()
            );
            let started = std::time::Instant::now();
            workspace.extend_type_select(side, "entry-09999", std::time::Instant::now(), cx);
            let type_select_elapsed = started.elapsed();
            assert_eq!(
                workspace.selected_index(side),
                Some(9_999),
                "a typed prefix selects its entry in a 10k listing"
            );
            eprintln!("10k {side:?}: type-select={type_select_elapsed:?}");
            workspace.pane_filter_mut(side).query = "absent".into();
            workspace.select_all_visible(side, cx);
            assert!(
                workspace
                    .active_tab(side)
                    .expect("active tab")
                    .selection
                    .selected_paths
                    .is_empty()
            );
        }
    });
}

#[gpui_kit::test]
fn select_all_selects_all_visible(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("select-all");
    std::fs::write(fixture.join(".hidden"), b"h").expect("write hidden");
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(fixture.join(name), b"x").expect("write visible");
    }

    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, _window, _cx| {
        assert_eq!(
            workspace.entry_count(PaneSlot::Left),
            3,
            "dotfile hidden by default"
        );
    });

    cx.dispatch_action(SelectAllEntries);
    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.left_tab().expect("active tab");
            assert_eq!(
                tab.selection.selected_paths.len(),
                3,
                "cmd-a selects only visible entries"
            );
            assert!(
                tab.selection
                    .selected_paths
                    .iter()
                    .all(|path| matches!(path, EntryPath::Local(local) if !local.as_str().contains("/.hidden"))),
                "hidden path must not be selected"
            );
        });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn connection_entry_preserves_geometry_and_keyboard_activation(cx: &mut TestAppContext) {
    for key in ["enter", "space"] {
        let (workspace, mut cx, _channels) = init_workspace(cx);
        cx.simulate_resize(size(px(720.0), px(480.0)));
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("connect-remote-right")
                .expect("connection entry is visible")
                .size,
            size(px(160.0), px(34.0))
        );
        let entry = cx
            .debug_bounds("connect-remote-right")
            .expect("connection entry is visible");
        cx.simulate_event(gpui_kit::MouseDownEvent {
            position: entry.center(),
            button: gpui_kit::MouseButton::Left,
            click_count: 1,
            ..Default::default()
        });
        cx.simulate_event(gpui_kit::MouseUpEvent {
            position: point(entry.left() - px(10.0), entry.center().y),
            button: gpui_kit::MouseButton::Left,
            click_count: 1,
            ..Default::default()
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let keystroke = gpui_kit::Keystroke::parse(key).expect("button activation key is valid");
        let mut keystroke = keystroke;
        if key == "space" {
            keystroke.key_char = Some(" ".into());
        }
        cx.simulate_event(gpui_kit::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(gpui_kit::KeyUpEvent { keystroke });
        workspace.read_with(&cx, |workspace, _| {
            assert!(
                workspace.pane_filter(PaneSlot::Right).query.is_empty(),
                "button activation must not start a file filter"
            );
            assert!(
                workspace.connect_form_ui.form.is_some(),
                "keyboard activation opens the existing connection form"
            );
        });
    }
}

#[gpui_kit::test]
fn dual_pane_sort_headers_keep_distinct_controls(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let right_id = workspace.right_tab().expect("right tab fixture").id;
        workspace.switch_tab_to_local(right_id, LocalPath::new("/right"), window, cx);
        workspace
            .state
            .right
            .active_tab_mut()
            .expect("right tab remains active")
            .switch_to_local("Right", Some(LocalPath::new("/right")), false);
        let left = workspace.left_tab_mut().expect("left tab fixture");
        let local = left.local_mut().expect("left tab is local");
        local.entries = vec![macsftp_core::LocalEntry {
            name: "left.txt".into(),
            path: LocalPath::new("/left/left.txt"),
            kind: FileKind::File,
            size: Some(1),
            permissions: None,
            modified_at: None,
            link_target: None,
            is_hidden: false,
        }];
        let right = workspace.right_tab_mut().expect("right tab fixture");
        let local = right.local_mut().expect("right tab is local");
        local.entries = vec![macsftp_core::LocalEntry {
            name: "right.txt".into(),
            path: LocalPath::new("/right/right.txt"),
            kind: FileKind::File,
            size: Some(2),
            permissions: None,
            modified_at: None,
            link_target: None,
            is_hidden: false,
        }];
        cx.notify();
    });
    cx.simulate_resize(size(px(900.0), px(600.0)));
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));

    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace
                .left_tab()
                .and_then(|tab| tab.local())
                .is_some_and(|local| !local.entries.is_empty()),
            "left pane fixture must contain a sortable listing"
        );
        assert!(
            workspace
                .right_tab()
                .and_then(|tab| tab.local())
                .is_some_and(|local| !local.entries.is_empty()),
            "right pane fixture must contain a sortable listing"
        );
    });

    for field in ["sort-name", "sort-size", "sort-modified"] {
        let (left, right) = match field {
            "sort-name" => (
                cx.debug_bounds("file-header-sort-name-left"),
                cx.debug_bounds("file-header-sort-name-right"),
            ),
            "sort-size" => (
                cx.debug_bounds("file-header-sort-size-left"),
                cx.debug_bounds("file-header-sort-size-right"),
            ),
            _ => (
                cx.debug_bounds("file-header-sort-modified-left"),
                cx.debug_bounds("file-header-sort-modified-right"),
            ),
        };
        let left = left.expect("left pane sort control must render");
        let right = right.expect("right pane sort control must render");
        assert_ne!(left, right, "pane sort controls must be distinct: {field}");
    }
}

#[gpui_kit::test]
fn compact_workspace_centers_empty_content(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();
    workspace.update(&mut cx, |workspace, cx| {
        let local = workspace
            .left_tab_mut()
            .expect("fixture has an active left tab")
            .local_mut()
            .expect("left tab is local");
        local.entries.clear();
        local.error = None;
        cx.notify();
    });
    for appearance in [AppearancePreference::Light, AppearancePreference::Dark] {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_appearance(appearance, window, cx);
        });
        for dimensions in [size(px(720.0), px(480.0)), size(px(1200.0), px(800.0))] {
            cx.simulate_resize(dimensions);
            cx.run_until_parked();
            for (content, viewport) in [
                ("empty-state-message", "left-list-container-viewport"),
                ("pane-empty-card-right", "right-list-container-viewport"),
            ] {
                let content = cx.debug_bounds(content).expect("empty content is visible");
                let viewport = cx.debug_bounds(viewport).expect("pane viewport is visible");
                assert!(
                    (content.center().y - viewport.center().y).abs() < px(2.0),
                    "empty content is vertically centered: {content:?} in {viewport:?}"
                );
                assert!(content.left() >= viewport.left() && content.right() <= viewport.right());
            }
        }
    }
}

/// The path bar's three rules must keep the clusters apart: navigation, the
/// breadcrumb trail, file actions, and transfer actions. Each pane is about
/// 360 points wide in this window, so the trail also has to survive the narrow
/// case with every segment still laid out inside its own cluster.
#[gpui_kit::test]
fn path_bar_rules_keep_the_clusters_apart(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        set_left_local_path(workspace, LocalPath::new("/tmp/test"), window, cx);
    });
    cx.simulate_resize(size(px(720.0), px(480.0)));
    cx.run_until_parked();

    let navigation_rule = cx
        .debug_bounds("path-bar-separator-left-navigation-breadcrumb")
        .expect("rule after the navigation cluster");
    let first_segment = cx
        .debug_bounds("breadcrumb-segment-left-0")
        .expect("first breadcrumb segment");
    let last_segment = cx
        .debug_bounds("breadcrumb-segment-left-2")
        .expect("last breadcrumb segment");
    let actions_rule = cx
        .debug_bounds("path-bar-separator-left-breadcrumb-file-actions")
        .expect("rule after the breadcrumb");
    let transfer_rule = cx
        .debug_bounds("path-bar-separator-left-file-actions-transfer")
        .expect("rule before the transfer cluster");

    // The rules are hairlines, not filler: one pixel wide and shorter than the
    // bar, so they read as grouping rather than as a border.
    for rule in [navigation_rule, actions_rule, transfer_rule] {
        assert_eq!(rule.size.width, px(1.0), "the rule is a hairline: {rule:?}");
        assert!(
            rule.size.height <= px(16.0),
            "the rule must stay shorter than the bar: {rule:?}"
        );
    }
    assert!(
        navigation_rule.left() < actions_rule.left() && actions_rule.left() < transfer_rule.left(),
        "the rules run navigation, breadcrumb, actions, transfer: \
         {navigation_rule:?} {actions_rule:?} {transfer_rule:?}"
    );
    assert!(
        navigation_rule.right() <= first_segment.left(),
        "the breadcrumb starts after the navigation rule: \
         {navigation_rule:?} {first_segment:?}"
    );
    let trail = cx
        .debug_bounds("path-breadcrumb-left")
        .expect("the breadcrumb trail is laid out");
    assert!(
        trail.left() >= navigation_rule.right() && trail.right() <= actions_rule.left(),
        "the trail is its own cluster between the rules: {trail:?}"
    );
    // Segment geometry is font dependent, so the guard stays structural: the
    // trail keeps its segments ordered, and the last one is never dropped.
    assert!(
        first_segment.left() < last_segment.left(),
        "the trail keeps its order: {first_segment:?} {last_segment:?}"
    );
    let viewport = cx
        .debug_bounds("left-list-container-viewport")
        .expect("left pane viewport");
    assert!(
        first_segment.left() >= viewport.left() && first_segment.right() <= viewport.right(),
        "the breadcrumb starts inside the pane: {first_segment:?} in {viewport:?}"
    );

    // A trail longer than its slot must not push the rules around: the trail is
    // the flexible element, the clusters and their rules keep their places.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        set_left_local_path(
            workspace,
            LocalPath::new("/tmp/macsftp-path-bar-test-is-longer-than-its-slot"),
            window,
            cx,
        );
    });
    cx.run_until_parked();
    for (selector, before) in [
        (
            "path-bar-separator-left-navigation-breadcrumb",
            navigation_rule.left(),
        ),
        (
            "path-bar-separator-left-file-actions-transfer",
            transfer_rule.left(),
        ),
    ] {
        let after = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} must stay laid out"))
            .left();
        assert_eq!(
            after, before,
            "a long path must not move {selector}: {after:?} was {before:?}"
        );
    }
    assert!(
        cx.debug_bounds("breadcrumb-segment-left-2").is_some(),
        "the last path component stays in the trail, however long the path is"
    );
}

#[gpui_kit::test]
fn command_palette_fits_inside_short_window(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.simulate_resize(size(px(720.0), px(480.0)));
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_command_palette(window, cx);
    });
    cx.run_until_parked();

    let card = cx
        .debug_bounds("command-palette-card")
        .expect("command palette card is rendered");
    assert_eq!(card.top(), px(48.0), "palette top padding is 48px");
    assert!(
        card.bottom() <= px(480.0),
        "palette card bottom {:?} must fit within 480px viewport",
        card.bottom()
    );
}

/// A classified error leads with its title and keeps the message on a second,
/// quieter line instead of splicing both into one line with a dash.
#[gpui_kit::test]
fn error_state_splits_title_and_message_onto_two_lines(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update(&mut cx, |workspace, cx| {
        let tab = workspace
            .right_tab_mut()
            .expect("fixture has an active right tab");
        tab.switch_to_remote("srv", false);
        tab.remote_mut().expect("remote").connection = ConnectionState::Failed {
            error: macsftp_core::UserFacingError::new(
                macsftp_core::ErrorCode::PermissionDenied,
                "Can’t open this folder",
                "You don’t have permission to view it.",
            ),
        };
        cx.notify();
    });
    cx.simulate_resize(size(px(720.0), px(480.0)));
    cx.run_until_parked();

    let title = cx.debug_bounds("empty-state-message").expect("error title");
    let detail = cx
        .debug_bounds("empty-state-detail")
        .expect("error message");
    assert!(
        title.bottom() <= detail.top(),
        "the message sits under the title: {title:?} {detail:?}"
    );
    let viewport = cx
        .debug_bounds("right-list-container-viewport")
        .expect("right pane viewport");
    assert!(
        title.left() >= viewport.left() && detail.right() <= viewport.right(),
        "both lines stay inside the pane: {title:?} {detail:?} in {viewport:?}"
    );
}

#[gpui_kit::test]
fn compact_workspace_scrolls_recent_connections(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update(&mut cx, |_workspace, cx| {
        for index in 0..6 {
            cx.resources_mut()
                .recents
                .upsert(macsftp_storage::RecentEntryInput {
                    host: format!("recent-{index}.example.com"),
                    port: 22,
                    username: "operator".into(),
                    profile_id: None,
                    display_name: None,
                    last_remote_path: None,
                    last_connected_at: index,
                })
                .expect("seed recent connection fixture");
        }
        cx.notify();
    });
    cx.simulate_resize(size(px(720.0), px(480.0)));
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("pane-empty-right-scrollbar-thumb")
            .is_some(),
        "short windows expose a scrollbar for all recent connections"
    );
    let viewport = cx
        .debug_bounds("right-list-container-viewport")
        .expect("right viewport exists");
    let connect = cx
        .debug_bounds("connect-remote-right")
        .expect("Connect stays pinned above recent connections");
    assert!(
        connect.top() >= viewport.top() && connect.bottom() <= viewport.bottom(),
        "Connect stays visible while recent connections overflow: {connect:?} in {viewport:?}"
    );
    let position = viewport.center();
    cx.simulate_event(ScrollEvent {
        position,
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        ..Default::default()
    });
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.right.empty_scroll.offset().y < px(0.0))
    });
}

#[gpui_kit::test]
fn compact_workspace_centers_recent_connections_that_fit(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update(&mut cx, |_workspace, cx| {
        for index in 0..3 {
            cx.resources_mut()
                .recents
                .upsert(macsftp_storage::RecentEntryInput {
                    host: format!("recent-{index}.example.com"),
                    port: 22,
                    username: "operator".into(),
                    profile_id: None,
                    display_name: None,
                    last_remote_path: None,
                    last_connected_at: index,
                })
                .expect("seed recent connection fixture");
        }
        cx.notify();
    });
    for dimensions in [size(px(720.0), px(480.0)), size(px(1200.0), px(800.0))] {
        cx.simulate_resize(dimensions);
        cx.run_until_parked();
        let viewport = cx
            .debug_bounds("right-list-container-viewport")
            .expect("right viewport exists");
        let connect = cx
            .debug_bounds("connect-remote-right")
            .expect("Connect stays on the empty remote pane");
        for selector in ["recent-right-1", "recent-right-2", "recent-right-3"] {
            let row = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} stays visible"));
            assert!(
                row.top() >= viewport.top() && row.bottom() <= viewport.bottom(),
                "a short recent list stays fully visible: {row:?} in {viewport:?}"
            );
        }
        assert!(
            connect.top() >= viewport.top() && connect.bottom() <= viewport.bottom(),
            "Connect stays visible with a short recent list: {connect:?} in {viewport:?}"
        );
    }
}

#[gpui_kit::test]
fn transfer_drawer_buttons_preserve_resized_height(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update(&mut cx, |workspace, cx| {
        workspace.set_drawer_height(px(180.0), px(900.0));
        cx.notify();
    });
    cx.run_until_parked();
    let collapse = cx
        .debug_bounds("hide-transfer-drawer")
        .expect("drawer has a collapse button");
    cx.simulate_click(collapse.center(), gpui_kit::Modifiers::default());
    workspace.read_with(&cx, |workspace, _| assert!(!workspace.transfer_drawer.open));
    cx.run_until_parked();
    let reopen = cx
        .debug_bounds("status-transfers")
        .expect("footer keeps the transfer toggle visible");
    cx.simulate_click(reopen.center(), gpui_kit::Modifiers::default());
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.transfer_drawer.open);
        assert_eq!(workspace.transfer_drawer.height, px(180.0));
    });
}

#[gpui_kit::test]
fn transfer_drawer_toggles_via_action(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.transfer_drawer.open, "drawer starts open");
    });

    cx.dispatch_action(ShowTransferDrawer);
    workspace.read_with(&cx, |workspace, _| {
        assert!(!workspace.transfer_drawer.open);
    });

    cx.dispatch_action(ShowTransferDrawer);
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.transfer_drawer.open);
    });
}

#[gpui_kit::test]
fn transfer_drawer_default_height(cx: &mut TestAppContext) {
    let (workspace, _cx, _channels) = init_workspace(cx);
    workspace.read_with(&_cx, |workspace, _| {
        assert_eq!(
            workspace.transfer_drawer.height,
            crate::workspace::drawer_height::DEFAULT_DRAWER_HEIGHT
        );
    });
}

#[gpui_kit::test]
fn transfer_drawer_height_survives_toggle(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update(&mut cx, |workspace, _cx| {
        workspace.set_drawer_height(gpui_kit::px(180.0), gpui_kit::px(900.0));
    });
    cx.dispatch_action(ShowTransferDrawer);
    cx.dispatch_action(ShowTransferDrawer);
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.transfer_drawer.open);
        assert_eq!(workspace.transfer_drawer.height, gpui_kit::px(180.0));
    });
}

// ---------------------------------------------------------------------------
// Motion (WS1): the drawer spring, the drag override, the overlay fade, and
// the eased transfer progress bar.
// ---------------------------------------------------------------------------

/// One visible frame: advance the simulated clock, then draw. Motion state is
/// sampled while rendering, so a test that advances without drawing sees
/// nothing move; `Duration::ZERO` draws at the current time.
fn advance_frame(cx: &mut VisualTestContext, by: std::time::Duration) {
    cx.executor().advance_clock(by);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

/// The height the drawer paints right now; `None` once a closing spring has
/// settled and taken it out of the tree.
fn mounted_drawer_height(cx: &mut VisualTestContext) -> Option<Pixels> {
    cx.debug_bounds("transfer-drawer")
        .map(|bounds| bounds.size.height)
}

/// Layout is not bit-exact, so heights are compared with a hair of tolerance —
/// far tighter than any jump a user could see.
fn assert_height(actual: Option<Pixels>, expected: Pixels, what: &str) {
    let actual = actual.unwrap_or_else(|| panic!("{what}: the drawer is not mounted"));
    assert!(
        (actual.as_f32() - expected.as_f32()).abs() < 0.05,
        "{what}: painted {actual:?}, expected {expected:?}"
    );
}

/// The value a probe view pushed on its most recent render.
fn last_sample(samples: &Rc<RefCell<Vec<f32>>>) -> f32 {
    *samples
        .borrow()
        .last()
        .expect("the probe pushes one sample per render")
}

#[gpui_kit::test]
fn transfer_drawer_springs_shut_and_unmounts_only_at_zero(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();
    let open_height = mounted_drawer_height(&mut cx).expect("the drawer starts mounted");
    assert!(open_height > px(0.0));

    cx.dispatch_action(ShowTransferDrawer);
    advance_frame(&mut cx, std::time::Duration::from_millis(60));
    let first = mounted_drawer_height(&mut cx).expect("still mounted on the way out");
    assert!(
        first < open_height && first > px(0.0),
        "closing travels from {open_height:?} toward zero instead of jumping: {first:?}"
    );

    advance_frame(&mut cx, std::time::Duration::from_millis(60));
    let second = mounted_drawer_height(&mut cx).expect("still mounted on the way out");
    assert!(
        second < first,
        "the spring keeps closing: {second:?} < {first:?}"
    );

    for _ in 0..15 {
        advance_frame(&mut cx, std::time::Duration::from_millis(100));
    }
    assert_eq!(
        mounted_drawer_height(&mut cx),
        None,
        "a settled spring leaves the tree at exactly zero"
    );
    workspace.read_with(&cx, |workspace, _| {
        assert!(!workspace.transfer_drawer.open);
        assert!(
            workspace.transfer_drawer.height > px(0.0),
            "the stored height survives the animation"
        );
    });
}

#[gpui_kit::test]
fn transfer_drawer_opens_from_zero_and_settles_at_the_stored_height(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();
    let stored = workspace.read_with(&cx, |workspace, _| workspace.transfer_drawer.height);
    assert!(stored > px(0.0));

    cx.dispatch_action(ShowTransferDrawer);
    for _ in 0..15 {
        advance_frame(&mut cx, std::time::Duration::from_millis(100));
    }
    assert_eq!(mounted_drawer_height(&mut cx), None, "closed first");

    cx.dispatch_action(ShowTransferDrawer);
    advance_frame(&mut cx, std::time::Duration::from_millis(60));
    let growing = mounted_drawer_height(&mut cx).expect("an opening drawer is mounted at once");
    assert!(
        growing > px(0.0) && growing < stored,
        "opening grows from zero rather than popping back: {growing:?} of {stored:?}"
    );

    for _ in 0..15 {
        advance_frame(&mut cx, std::time::Duration::from_millis(100));
    }
    assert_height(
        mounted_drawer_height(&mut cx),
        stored,
        "a settled spring lands on the stored height",
    );
}

#[gpui_kit::test]
fn a_resize_drag_shows_the_stored_height_without_spring_travel(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();
    let open_height = mounted_drawer_height(&mut cx).expect("the drawer starts open");

    let dragged_to = open_height + px(60.0);
    workspace.update(&mut cx, |workspace, cx| {
        workspace.transfer_drawer.resize = Some(TransferDrawerResize {
            start_height: open_height,
            start_y: px(0.0),
        });
        workspace.set_drawer_height(dragged_to, px(900.0));
        cx.notify();
    });
    cx.run_until_parked();
    assert_height(
        mounted_drawer_height(&mut cx),
        dragged_to,
        "while a drag is live the pointer owns the height",
    );
}

#[gpui_kit::test]
fn reduced_motion_snaps_the_drawer_closed(cx: &mut TestAppContext) {
    let (_workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();
    assert!(
        mounted_drawer_height(&mut cx).is_some(),
        "the drawer starts open"
    );

    cx.update(|_, cx| cx.set_reduce_motion(true));
    cx.dispatch_action(ShowTransferDrawer);
    cx.run_until_parked();
    assert_eq!(
        mounted_drawer_height(&mut cx),
        None,
        "with reduce motion on, the drawer is gone in the same frame"
    );
}

/// Reports the opacity `OverlayFade` samples, driven by `open`.
struct OverlayFadeProbe {
    open: Rc<Cell<bool>>,
    samples: Rc<RefCell<Vec<f32>>>,
}

impl Render for OverlayFadeProbe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fade = OverlayFade::sample("overlay-fade-probe", self.open.get(), window, cx);
        self.samples.borrow_mut().push(fade.opacity());
        div()
    }
}

#[gpui_kit::test]
fn an_overlay_fades_in_from_transparent_and_lands_opaque(cx: &mut TestAppContext) {
    let open = Rc::new(Cell::new(false));
    let samples = Rc::new(RefCell::new(Vec::new()));
    let window = cx.open_window(size(px(200.0), px(200.0)), {
        let open = open.clone();
        let samples = samples.clone();
        move |_, _| OverlayFadeProbe { open, samples }
    });
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();
    assert_eq!(
        last_sample(&samples),
        0.0,
        "a hidden surface is fully transparent"
    );

    samples.borrow_mut().clear();
    open.set(true);
    advance_frame(&mut cx, std::time::Duration::ZERO);
    assert_eq!(
        last_sample(&samples),
        0.0,
        "the opening frame starts transparent"
    );

    advance_frame(&mut cx, std::time::Duration::from_millis(60));
    let part_way = last_sample(&samples);
    assert!(
        part_way > 0.0 && part_way < 1.0,
        "the fade is in flight: {part_way}"
    );

    advance_frame(&mut cx, OVERLAY_FADE);
    assert_eq!(last_sample(&samples), 1.0, "the fade lands fully opaque");

    // Reduce motion skips every frame in between, in both directions.
    cx.update(|_, cx| cx.set_reduce_motion(true));
    open.set(false);
    advance_frame(&mut cx, std::time::Duration::ZERO);
    assert_eq!(last_sample(&samples), 0.0, "no exit is played");
    open.set(true);
    advance_frame(&mut cx, std::time::Duration::ZERO);
    assert_eq!(
        last_sample(&samples),
        1.0,
        "under reduce motion the surface is opaque at once"
    );
}

#[gpui_kit::test]
fn a_dismissed_overlay_settles_without_playing_an_exit(cx: &mut TestAppContext) {
    let open = Rc::new(Cell::new(true));
    let samples = Rc::new(RefCell::new(Vec::new()));
    let window = cx.open_window(size(px(200.0), px(200.0)), {
        let open = open.clone();
        let samples = samples.clone();
        move |_, _| OverlayFadeProbe { open, samples }
    });
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    advance_frame(&mut cx, OVERLAY_FADE);
    assert_eq!(
        last_sample(&samples),
        1.0,
        "the surface has finished fading in"
    );

    samples.borrow_mut().clear();
    open.set(false);
    advance_frame(&mut cx, std::time::Duration::ZERO);
    assert_eq!(
        last_sample(&samples),
        0.0,
        "a dismissed surface is fully transparent on the frame it closes"
    );
}

/// Reports the fraction `painted_progress` hands to the bar, driven by
/// `reported`.
struct ProgressProbe {
    reported: Rc<Cell<f32>>,
    samples: Rc<RefCell<Vec<f32>>>,
}

impl Render for ProgressProbe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let painted = painted_progress(TransferId(7), self.reported.get(), window, cx);
        self.samples.borrow_mut().push(painted);
        div()
    }
}

#[gpui_kit::test]
fn painted_progress_eases_toward_the_reported_fraction(cx: &mut TestAppContext) {
    let reported = Rc::new(Cell::new(0.25));
    let samples = Rc::new(RefCell::new(Vec::new()));
    let window = cx.open_window(size(px(200.0), px(200.0)), {
        let reported = reported.clone();
        let samples = samples.clone();
        move |_, _| ProgressProbe { reported, samples }
    });
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();
    assert_eq!(
        last_sample(&samples),
        0.25,
        "a row that appears mid-transfer shows the real value at once"
    );

    reported.set(0.75);
    advance_frame(&mut cx, std::time::Duration::ZERO);
    assert!(
        (last_sample(&samples) - 0.25).abs() < 0.01,
        "the bar does not jump to a newly reported value"
    );

    advance_frame(&mut cx, PROGRESS_SMOOTHING / 2);
    let part_way = last_sample(&samples);
    assert!(
        part_way > 0.25 && part_way < 0.75,
        "the bar is chasing the value: {part_way}"
    );

    advance_frame(&mut cx, PROGRESS_SMOOTHING);
    assert_eq!(last_sample(&samples), 0.75, "it arrives exactly");

    // Reduce motion paints the reported value in the same frame.
    cx.update(|_, cx| cx.set_reduce_motion(true));
    reported.set(0.5);
    advance_frame(&mut cx, std::time::Duration::ZERO);
    assert_eq!(
        last_sample(&samples),
        0.5,
        "reduce motion paints the reported fraction directly"
    );
}

#[gpui_kit::test]
fn transfer_drawer_reset_height(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update(&mut cx, |workspace, _cx| {
        workspace.set_drawer_height(gpui_kit::px(360.0), gpui_kit::px(900.0));
        workspace.reset_drawer_height(gpui_kit::px(900.0));
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.transfer_drawer.height,
            crate::workspace::drawer_height::DEFAULT_DRAWER_HEIGHT
        );
    });
}

#[gpui_kit::test]
fn transfer_drawer_min_height_does_not_close(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update(&mut cx, |workspace, _cx| {
        // Simulate dragging the handle all the way down.
        workspace.set_drawer_height(gpui_kit::px(1.0), gpui_kit::px(900.0));
    });
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.transfer_drawer.open,
            "clamping to min height must not auto-close the drawer"
        );
        assert_eq!(
            workspace.transfer_drawer.height,
            crate::workspace::drawer_height::MIN_DRAWER_HEIGHT
        );
        assert!(workspace.transfer_drawer.resize.is_none());
    });
}

#[gpui_kit::test]
fn transfer_drawer_resize_delta_grows_when_dragging_up(cx: &mut TestAppContext) {
    // Logic mirror of on_drag_move: new_height = start_height + (start_y - current_y).
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update(&mut cx, |workspace, _cx| {
        let start = crate::workspace::drawer_height::TransferDrawerResize {
            start_height: gpui_kit::px(240.0),
            start_y: gpui_kit::px(500.0),
        };
        workspace.transfer_drawer.resize = Some(start.clone());
        let current_y = gpui_kit::px(400.0); // drag up → taller
        let new_height = start.start_height + (start.start_y - current_y);
        workspace.set_drawer_height(new_height, gpui_kit::px(900.0));
        workspace.transfer_drawer.resize = None;
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.transfer_drawer.height, gpui_kit::px(340.0));
        assert!(workspace.transfer_drawer.resize.is_none());
        assert!(workspace.transfer_drawer.open);
    });
}

#[gpui_kit::test]
fn settings_action_switches_surface_and_persists_appearance(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    cx.dispatch_action(OpenSettings);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.surface, WorkspaceSurface::Settings);
        assert_eq!(
            workspace.settings.section,
            SettingsSection::General,
            "OpenSettings resets to General"
        );
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.set_appearance(AppearancePreference::Light, window, cx);
    });
    workspace.read_with(&cx, |_workspace, cx| {
        assert_eq!(
            cx.resources().config.config().appearance,
            AppearancePreference::Light
        );
        assert_eq!(cx.global::<Theme>().appearance, Appearance::Light);
    });

    cx.dispatch_action(CancelActiveModal);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.surface, WorkspaceSurface::Files);
    });
}

#[gpui_kit::test]
fn settings_sections_render_and_toggles_persist(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.dispatch_action(OpenSettings);
    cx.simulate_resize(size(px(760.0), px(480.0)));
    cx.run_until_parked();

    cx.update(|window, cx| {
        window.render_frame(cx);
        let toggle = window.find("settings-confirm-delete");
        assert_eq!(toggle.label(), Some("Confirm before delete"));
        assert_eq!(toggle.role(), Some(gpui_kit::Role::Button));
        assert_eq!(
            window.find("settings-show-local-hidden-files").label(),
            Some("Show hidden local files")
        );
        assert_eq!(
            window.find("settings-show-remote-hidden-files").label(),
            Some("Show hidden server files")
        );
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("settings-general-scroll-scrollbar-thumb")
            .is_some(),
        "the General form must scroll instead of clipping in a short window"
    );

    // A taller window keeps every switch visible so the test can click each
    // one instead of calling its setter directly.
    cx.simulate_resize(size(px(760.0), px(860.0)));
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.render_frame(cx);
        window.click("settings-confirm-delete", cx);
        window.render_frame(cx);
        window.click("settings-show-local-hidden-files", cx);
        window.render_frame(cx);
        window.click("settings-show-remote-hidden-files", cx);
        window.render_frame(cx);
        window.click("settings-preserve-mtime", cx);
        window.render_frame(cx);
        window.click("settings-preserve-permissions", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-confirm-delete").checked(),
            Some(false),
            "the clicked switch must repaint in its new state"
        );
        assert_eq!(
            window.find("settings-show-local-hidden-files").checked(),
            Some(true)
        );
        assert_eq!(
            window.find("settings-show-remote-hidden-files").checked(),
            Some(true)
        );
        assert_eq!(
            window.find("settings-preserve-mtime").checked(),
            Some(false)
        );
        assert_eq!(
            window.find("settings-preserve-permissions").checked(),
            Some(false)
        );
    });
    workspace.read_with(&cx, |_workspace, cx| {
        let config = cx.resources().config.config();
        assert!(!config.confirm_delete);
        assert!(config.show_local_hidden_files);
        assert!(config.show_remote_hidden_files);
        assert!(!config.metadata_policy.preserve_mtime);
        assert!(!config.metadata_policy.preserve_permissions);
    });

    // A config error is surfaced on every section, not only General.
    for section in [
        SettingsSection::General,
        SettingsSection::Editor,
        SettingsSection::Profiles,
    ] {
        workspace.update_in(&mut cx, |workspace, _window, cx| {
            workspace.config_error = Some("Settings couldn’t be saved.".into());
            workspace.settings.section = section;
            cx.notify();
        });
        cx.update(|window, cx| window.render_frame(cx));
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("settings-config-error").is_some(),
            "the config error banner must be visible on {section:?}"
        );
    }

    // The sidebar entry is a Base Button, so it is keyboard reachable and
    // dispatches the section change like a pointer click.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.config_error = None;
        workspace.settings.section = SettingsSection::General;
        cx.notify();
    });
    cx.update(|window, cx| {
        window.render_frame(cx);
        window.click("settings-section-editor", cx);
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.settings.section, SettingsSection::Editor);
    });
    cx.update(|window, cx| {
        window.render_frame(cx);
        window.find("settings-external-editor-input");
    });
}

#[gpui_kit::test]
fn config_write_results_share_error_state(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert!(!workspace.finish_config_change(
            Err(ConfigError::Parse {
                message: "bad config".into(),
            }),
            "test setting",
            cx,
        ));
        assert_eq!(
            workspace.config_error.as_deref(),
            Some("Settings couldn’t be saved. Check file permissions."),
            "every config write failure must publish the same settings error"
        );

        assert!(workspace.finish_config_change(Ok(()), "test setting", cx));
        assert!(
            workspace.config_error.is_none(),
            "a later successful write must clear the settings error"
        );
    });
}

#[gpui_kit::test]
fn settings_switch_is_keyboard_reachable_and_activates(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.dispatch_action(OpenSettings);
    cx.simulate_resize(size(px(760.0), px(760.0)));
    cx.run_until_parked();

    let mut reached = false;
    cx.update(|window, cx| {
        for _ in 0..12 {
            window.focus_next(cx);
            window.render_frame(cx);
            if window.find("settings-confirm-delete").focused() == Some(true) {
                reached = true;
                break;
            }
        }
    });
    assert!(reached, "Tab traversal must reach the confirm switch");

    let mut space = gpui_kit::Keystroke::parse("space").expect("space key must parse");
    space.key_char = Some(" ".into());
    cx.simulate_event(gpui_kit::KeyDownEvent {
        keystroke: space.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_event(gpui_kit::KeyUpEvent { keystroke: space });
    workspace.read_with(&cx, |_workspace, cx| {
        assert!(
            !cx.resources().config.config().confirm_delete,
            "Space must activate the focused switch"
        );
    });
}

#[gpui_kit::test]
fn open_profiles_action_opens_settings_profiles_section(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    cx.dispatch_action(OpenProfiles);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.surface, WorkspaceSurface::Settings);
        assert_eq!(
            workspace.settings.section,
            SettingsSection::Profiles,
            "OpenProfiles opens Settings on the Profiles section"
        );
    });
}

#[gpui_kit::test]
fn settings_profiles_section_lists_saved_profiles(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |ws, _window, cx| {
        let profile = macsftp_core::ConnectionProfile::new(
            ProfileId(1),
            "Work Server",
            "example.com",
            "alex",
            AuthMethod::Password {
                secret_ref: macsftp_core::SecretRef::keychain_ref(ProfileId(1), "password"),
            },
        );
        save_profile_fixture(cx, profile);
        ws.surface = WorkspaceSurface::Settings;
        ws.set_settings_section(SettingsSection::Profiles, cx);
        assert_eq!(ws.settings.section, SettingsSection::Profiles);
        let n = cx.resources().profiles.profiles().len();
        assert!(n >= 1, "expected at least one saved profile");
        assert!(
            ws.settings.selected_profile_id.is_some(),
            "selected defaults to first when entering Profiles with a non-empty list"
        );
        assert_eq!(
            ws.settings.selected_profile_id,
            Some(ProfileId(1)),
            "first saved profile is selected"
        );
        assert!(
            ws.settings.profile_editor.is_some(),
            "entering Profiles with a selection opens the editor"
        );
    });
}

#[gpui_kit::test]
fn settings_servers_compact_opens_detail_and_returns_to_list(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let profile = macsftp_core::ConnectionProfile::new(
            ProfileId(1),
            "Work Server",
            "box.example.ts.net",
            "alex",
            AuthMethod::Password {
                secret_ref: macsftp_core::SecretRef::keychain_ref(ProfileId(1), "password"),
            },
        );
        save_profile_fixture(cx, profile);
        workspace.surface = WorkspaceSurface::Settings;
        workspace.set_settings_section(SettingsSection::Profiles, cx);
    });
    cx.simulate_resize(size(px(720.0), px(480.0)));
    cx.run_until_parked();
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("settings-servers-list").is_some(),
        "compact Servers starts on the list"
    );
    assert!(
        cx.debug_bounds("settings-servers-detail").is_none(),
        "compact Servers hides the editor until a server is opened"
    );

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.select_profile_in_settings(ProfileId(1), cx);
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("settings-servers-detail").is_some(),
        "opening a server shows the editor"
    );
    assert!(
        cx.debug_bounds("settings-servers-list").is_none(),
        "compact editor replaces the list"
    );

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.close_servers_detail(cx);
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("settings-servers-list").is_some(),
        "Back returns to the server list"
    );
    assert!(cx.debug_bounds("settings-servers-detail").is_none());
}

#[gpui_kit::test]
fn settings_servers_reopening_the_same_editor_keeps_unsaved_edits(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let profile = |id: u64, host: &str| {
            macsftp_core::ConnectionProfile::new(
                ProfileId(id),
                format!("Server {id}"),
                host,
                "alex",
                AuthMethod::KeyboardInteractive,
            )
        };
        save_profile_fixture(cx, profile(1, "one.example.com"));
        save_profile_fixture(cx, profile(2, "two.example.com"));
        workspace.surface = WorkspaceSurface::Settings;
        workspace.set_settings_section(SettingsSection::Profiles, cx);
        let host = |workspace: &Workspace| {
            workspace
                .settings
                .profile_editor
                .as_ref()
                .expect("editor is open")
                .host
                .value()
                .to_string()
        };

        // An untouched editor still picks up changes saved elsewhere.
        save_profile_fixture(cx, profile(1, "changed.example.com"));
        workspace.select_profile_in_settings(ProfileId(1), cx);
        assert_eq!(host(workspace), "changed.example.com");

        workspace
            .settings
            .profile_editor
            .as_mut()
            .expect("editor is open")
            .host = InputState::with_value("draft.example.com");
        workspace.close_servers_detail(cx);
        workspace.select_profile_in_settings(ProfileId(1), cx);
        assert!(workspace.settings.servers_detail_open);
        assert_eq!(host(workspace), "draft.example.com");

        workspace.close_servers_detail(cx);
        workspace.select_profile_in_settings(ProfileId(2), cx);
        assert_eq!(host(workspace), "two.example.com");

        workspace.close_servers_detail(cx);
        workspace.start_new_profile(cx);
        workspace
            .settings
            .profile_editor
            .as_mut()
            .expect("editor is open")
            .host = InputState::with_value("new.example.com");
        workspace.close_servers_detail(cx);
        workspace.start_new_profile(cx);
        assert!(workspace.settings.servers_detail_open);
        assert_eq!(host(workspace), "new.example.com");
    });
}

#[gpui_kit::test]
fn settings_profile_list_overflow_uses_custom_scrollbar(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        for id in 1..=12 {
            let host = if id == 1 {
                "a-very-long-production-hostname.internal.example.com".to_string()
            } else {
                format!("host-{id}.example.com")
            };
            let profile = macsftp_core::ConnectionProfile::new(
                ProfileId(id),
                format!("Server {id}"),
                host,
                format!("operator-{id}"),
                AuthMethod::Password {
                    secret_ref: macsftp_core::SecretRef::keychain_ref(ProfileId(id), "password"),
                },
            );
            save_profile_fixture(cx, profile);
        }
        workspace.surface = WorkspaceSurface::Settings;
        workspace.set_settings_section(SettingsSection::Profiles, cx);
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.settings.selected_profile_id, Some(ProfileId(1)));
    });
    cx.simulate_resize(size(px(720.0), px(480.0)));
    cx.run_until_parked();
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("settings-profile-list-scroll-scrollbar-thumb")
            .is_some(),
        "overflowing profile lists expose the shared custom scrollbar"
    );
}

#[gpui_kit::test]
fn settings_new_profile_save_persists(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |ws, _window, cx| {
        ws.surface = WorkspaceSurface::Settings;
        ws.set_settings_section(SettingsSection::Profiles, cx);
        ws.start_new_profile(cx);

        let editor = ws
            .settings
            .profile_editor
            .as_mut()
            .expect("start_new_profile opens editor");
        assert!(editor.is_new);
        editor.name = InputState::with_value("Prod");
        editor.host = InputState::with_value("sftp.example.com");
        editor.port = InputState::with_value("22");
        editor.username = InputState::with_value("deploy");
        editor.password.set_value("s3cret");
        editor.default_remote_path = InputState::with_value("/var/www");

        ws.save_profile_editor(cx);

        assert_eq!(
            cx.resources().profiles.profiles().len(),
            1,
            "save must persist one profile"
        );
        let profile = &cx.resources().profiles.profiles()[0];
        assert_eq!(profile.name, "Prod");
        assert_eq!(profile.host, "sftp.example.com");
        assert_eq!(profile.username, "deploy");
        assert_eq!(
            profile.default_remote_path.as_ref().map(|p| p.as_str()),
            Some("/var/www")
        );

        let loaded = cx
            .resources()
            .profiles
            .load_connection_settings(profile.id)
            .expect("saved profile credential must load");
        let AuthCredential::Password { password } = &loaded.auth else {
            panic!("expected password auth");
        };
        assert_eq!(password, "s3cret", "password must be stored in Keychain");

        let editor = ws
            .settings
            .profile_editor
            .as_ref()
            .expect("editor remains after save");
        assert!(!editor.is_new, "saved editor is no longer new");
        assert!(editor.secret_present_hint);
        assert!(editor.error.is_none());
        assert_eq!(ws.settings.selected_profile_id, Some(profile.id));
    });
}

#[gpui_kit::test]
fn profile_editor_saves_jump_and_proxy_routes(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        save_settings_fixture(cx, ProfileId(1), "Bastion", &test_settings());
        workspace.start_new_profile(cx);
        let editor = workspace
            .settings
            .profile_editor
            .as_mut()
            .expect("new profile editor opens");
        editor.name.set_value("Internal");
        editor.host.set_value("internal.example");
        editor.username.set_value("deploy");
        editor.auth_method = AuthMethodKind::SshAgent;
        editor.route_kind = ProfileRouteKind::JumpHost;
        editor.jump_profile_id = Some(ProfileId(1));
        workspace.save_profile_editor(cx);

        let target_id = workspace
            .settings
            .selected_profile_id
            .expect("saved target is selected");
        assert!(matches!(
            cx.resources()
                .profiles
                .find_profile(target_id)
                .expect("target saved")
                .route,
            macsftp_core::ConnectionRoute::JumpHost {
                profile_id: ProfileId(1)
            }
        ));

        workspace.load_profile_editor(target_id, cx);
        let editor = workspace
            .settings
            .profile_editor
            .as_mut()
            .expect("target editor reloads");
        editor.route_kind = ProfileRouteKind::ProxyCommand;
        editor.proxy_command.set_value("ssh -W %h:%p gateway");
        workspace.save_profile_editor(cx);
        assert!(matches!(
            &cx.resources()
                .profiles
                .find_profile(target_id)
                .expect("target updated")
                .route,
            macsftp_core::ConnectionRoute::ProxyCommand { command }
                if command == "ssh -W %h:%p gateway"
        ));
    });
}

#[gpui_kit::test]
fn profile_editor_scrolls_at_minimum_window_size(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let scroll = workspace.read_with(&cx, |workspace, _| workspace.settings.editor_scroll.clone());
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let mut editor = ProfileEditorState::blank();
        editor.host.set_value("internal.example");
        editor.username.set_value("deploy");
        editor.auth_method = AuthMethodKind::SshAgent;
        editor.route_kind = ProfileRouteKind::ProxyCommand;
        editor.proxy_command.set_value("ssh -W %h:%p bastion");
        workspace.surface = WorkspaceSurface::Settings;
        workspace.settings.section = SettingsSection::Profiles;
        workspace.settings.profile_editor = Some(editor);
        workspace.settings.servers_detail_open = true;
        cx.notify();
    });
    cx.simulate_resize(size(px(720.0), px(480.0)));
    cx.run_until_parked();
    cx.run_until_parked();

    let thumb_before = cx
        .debug_bounds("settings-profile-editor-scroll-scrollbar-thumb")
        .expect("minimum-height profile editor must expose its custom scrollbar");
    cx.simulate_event(ScrollEvent {
        position: point(px(600.0), px(400.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        ..Default::default()
    });
    assert!(scroll.offset().y < px(0.0));
    let thumb_after = cx
        .debug_bounds("settings-profile-editor-scroll-scrollbar-thumb")
        .expect("scrollbar thumb remains rendered after wheel input");
    assert!(thumb_after.top() > thumb_before.top());
}

#[gpui_kit::test]
fn profile_editor_passphrase_policy_round_trip_to_ask_every_time(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |ws, _window, cx| {
        let settings = ConnectionSettings {
            host: "srv.example.com".into(),
            port: 22,
            username: "alex".into(),
            auth: AuthCredential::PrivateKey {
                key_path: "~/.ssh/id_ed25519".into(),
                passphrase: Some("old-secret".into()),
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };
        save_settings_fixture(cx, ProfileId(1), "Keyed", &settings);

        ws.surface = WorkspaceSurface::Settings;
        ws.load_profile_editor(ProfileId(1), cx);

        let editor = ws
            .settings
            .profile_editor
            .as_mut()
            .expect("load_profile_editor opens editor");
        assert_eq!(editor.passphrase_policy, PassphrasePolicy::Remember);
        assert!(editor.secret_present_hint);
        assert!(
            editor.passphrase.value().is_empty(),
            "secrets are never prefilled"
        );

        // Switching to ask-every-time with an empty input drops the
        // remembered secret while keeping the has-passphrase flag.
        editor.passphrase_policy = PassphrasePolicy::AskEveryTime;
        ws.save_profile_editor(cx);

        let profile = cx
            .resources()
            .profiles
            .find_profile(ProfileId(1))
            .expect("profile kept after save");
        let AuthMethod::PrivateKey {
            has_passphrase,
            passphrase_ref,
            ..
        } = &profile.auth
        else {
            panic!("expected private-key auth");
        };
        assert!(*has_passphrase, "the key still requires a passphrase");
        assert!(
            passphrase_ref.is_none(),
            "remembered secret must be dropped"
        );
        let saved_secret = cx
            .resources()
            .profiles
            .has_saved_secret(ProfileId(1))
            .expect("keychain query succeeds");
        assert!(!saved_secret);
    });
}

#[gpui_kit::test]
fn settings_edit_host_keeps_keychain_secret_when_password_blank(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |ws, _window, cx| {
        let profile_id = ProfileId(1);
        let settings = ConnectionSettings {
            host: "old.example.com".into(),
            port: 22,
            username: "alex".into(),
            auth: AuthCredential::Password {
                password: "original-pass".into(),
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };
        save_settings_fixture(cx, profile_id, "Work", &settings);

        ws.surface = WorkspaceSurface::Settings;
        ws.load_profile_editor(profile_id, cx);

        let editor = ws
            .settings
            .profile_editor
            .as_mut()
            .expect("load_profile_editor opens editor");
        assert!(!editor.is_new);
        assert!(
            editor.password.value().is_empty(),
            "password must not be prefilled"
        );
        editor.host = InputState::with_value("new.example.com");
        // password left empty on purpose

        ws.save_profile_editor(cx);

        let profile = cx
            .resources()
            .profiles
            .find_profile(profile_id)
            .expect("profile still present");
        assert_eq!(profile.host, "new.example.com");
        let loaded = cx
            .resources()
            .profiles
            .load_connection_settings(profile_id)
            .expect("saved profile credential must load");
        let AuthCredential::Password { password } = &loaded.auth else {
            panic!("expected password auth retained");
        };
        assert_eq!(
            password, "original-pass",
            "blank password on edit must keep existing Keychain secret"
        );
    });
}

#[gpui_kit::test]
fn settings_new_password_profile_requires_password(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |ws, _window, cx| {
        ws.surface = WorkspaceSurface::Settings;
        ws.start_new_profile(cx);

        let editor = ws
            .settings
            .profile_editor
            .as_mut()
            .expect("start_new_profile opens editor");
        editor.host = InputState::with_value("example.com");
        editor.username = InputState::with_value("alex");
        // password left empty

        ws.save_profile_editor(cx);

        assert!(
            cx.resources().profiles.profiles().is_empty(),
            "validation failure must not write profiles.json"
        );
        let editor = ws.settings.profile_editor.as_ref().expect("editor remains");
        assert!(editor.is_new);
        assert_eq!(
            editor.error.as_ref().map(|s| s.as_ref()),
            Some("Enter a password."),
            "empty password on new profile is a validation error"
        );
    });
}

#[gpui_kit::test]
fn delete_profile_requires_confirmation(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    let profile_id = ProfileId(1);
    workspace.update_in(&mut cx, |ws, window, cx| {
        let settings = ConnectionSettings {
            host: "example.com".into(),
            port: 22,
            username: "alex".into(),
            auth: AuthCredential::Password {
                password: "hunter2".into(),
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };
        save_settings_fixture(cx, profile_id, "Work Server", &settings);

        ws.surface = WorkspaceSurface::Settings;
        ws.set_settings_section(SettingsSection::Profiles, cx);
        assert_eq!(ws.settings.selected_profile_id, Some(profile_id));

        // Request only arms the confirm state — store and Keychain stay intact.
        ws.request_delete_profile(profile_id, window, cx);
        assert_eq!(ws.settings.profile_delete_confirm, Some(profile_id));
        assert!(
            cx.resources().profiles.find_profile(profile_id).is_some(),
            "request_delete must not remove the profile yet"
        );
        let loaded = cx
            .resources()
            .profiles
            .load_connection_settings(profile_id)
            .expect("profile credential must load");
        let AuthCredential::Password { password } = &loaded.auth else {
            panic!("expected password auth");
        };
        assert_eq!(
            password, "hunter2",
            "request_delete must not remove Keychain secrets yet"
        );

        // Cancel leaves everything as-is.
        ws.cancel_delete_profile(window, cx);
        assert!(ws.settings.profile_delete_confirm.is_none());
        assert!(
            cx.resources().profiles.find_profile(profile_id).is_some(),
            "cancel must keep the profile"
        );

        // Confirm deletes profile + Keychain entry and clears settings selection.
        ws.request_delete_profile(profile_id, window, cx);
        ws.confirm_delete_profile(window, cx);
        assert!(ws.settings.profile_delete_confirm.is_none());
        assert!(
            cx.resources().profiles.profiles().is_empty(),
            "confirm must delete the profile from the store"
        );
        assert!(
            ws.settings.selected_profile_id.is_none(),
            "deleted selection clears selected_profile_id when no profiles remain"
        );
        assert!(
            ws.settings.profile_editor.is_none(),
            "editor closes when the selected profile is deleted and none remain"
        );
    });
}

/// Regression for the profiles-audit consistency risk: deleting a
/// profile used to leave recents entries and live tabs pointing at the
/// dead id. The stale recents linkage broke upsert dedupe (manual
/// reconnects created duplicate entries) and future session snapshots
/// kept propagating the dead reference.
#[gpui_kit::test]
fn deleting_profile_decouples_recents_and_live_tabs(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    let profile_id = ProfileId(4);
    workspace.update_in(&mut cx, |ws, window, cx| {
        let settings = ConnectionSettings {
            host: "rec.example.com".into(),
            port: 22,
            username: "alex".into(),
            auth: AuthCredential::Password {
                password: "hunter2".into(),
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };
        save_settings_fixture(cx, profile_id, "Prod", &settings);
        match cx
            .resources_mut()
            .recents
            .upsert(macsftp_storage::RecentEntryInput {
                host: "rec.example.com".into(),
                port: 22,
                username: "alex".into(),
                profile_id: Some(profile_id.0),
                display_name: Some("Prod".into()),
                last_remote_path: Some("/home/alex".into()),
                last_connected_at: 100,
            }) {
            Ok(_) => {}
            Err(error) => panic!("seed recent entry: {error}"),
        }

        {
            let tab = ws.right_tab_mut().expect("default right tab");
            tab.switch_to_remote("rec.example.com", false);
            let remote = tab.remote_mut().expect("remote");
            remote.profile_id = Some(profile_id);
            remote.restored_target = Some(Box::new(RestoredTabTarget {
                host: "rec.example.com".into(),
                port: 22,
                username: "alex".into(),
                profile_id: Some(profile_id),
                remote_path: None,
            }));
        }

        ws.request_delete_profile(profile_id, window, cx);
        ws.confirm_delete_profile(window, cx);

        // The recents entry survives as plain manual-connection history.
        let entries = cx.resources().recents.entries();
        assert_eq!(entries.len(), 1, "entry is kept, not removed");
        assert_eq!(entries[0].profile_id, None, "stale link must be dropped");
        assert_eq!(entries[0].display_name.as_deref(), Some("Prod"));

        let tab = ws.right_tab().expect("tab kept after delete");
        let remote = tab.remote().expect("remote");
        assert_eq!(remote.profile_id, None, "live tab must lose the dead link");
        assert_eq!(
            remote
                .restored_target
                .as_ref()
                .map(|target| target.profile_id),
            Some(None),
            "restored target must lose the dead link"
        );
    });
}

#[test]
fn profile_matches_filter_name_host_user() {
    let profile = macsftp_core::ConnectionProfile::new(
        ProfileId(1),
        "Work Server",
        "example.com",
        "alex",
        AuthMethod::Password {
            secret_ref: macsftp_core::SecretRef::new("test-ref"),
        },
    );
    assert!(profile_matches_filter(&profile, ""));
    assert!(profile_matches_filter(&profile, "   "));
    assert!(profile_matches_filter(&profile, "work"));
    assert!(profile_matches_filter(&profile, "WORK"));
    assert!(profile_matches_filter(&profile, "example"));
    assert!(profile_matches_filter(&profile, "alex"));
    assert!(!profile_matches_filter(&profile, "nomatch"));
}

#[gpui_kit::test]
fn settings_profile_filter_narrows_list(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |ws, _window, cx| {
        let work = macsftp_core::ConnectionProfile::new(
            ProfileId(1),
            "Work Server",
            "work.example.com",
            "alex",
            AuthMethod::Password {
                secret_ref: macsftp_core::SecretRef::keychain_ref(ProfileId(1), "password"),
            },
        );
        let home = macsftp_core::ConnectionProfile::new(
            ProfileId(2),
            "Home NAS",
            "nas.local",
            "admin",
            AuthMethod::Password {
                secret_ref: macsftp_core::SecretRef::keychain_ref(ProfileId(2), "password"),
            },
        );
        save_profile_fixture(cx, work);
        save_profile_fixture(cx, home);

        let all = cx.resources().profiles.profiles().to_vec();
        assert_eq!(all.len(), 2);
        assert_eq!(
            ws.filtered_profiles(&all).len(),
            2,
            "empty filter matches every profile"
        );

        ws.settings.profile_filter.set_value("nas.local");
        let filtered = ws.filtered_profiles(&all);
        assert_eq!(filtered.len(), 1, "filter must narrow to one host");
        assert_eq!(filtered[0].id, ProfileId(2));
        assert_eq!(filtered[0].host, "nas.local");

        ws.settings.profile_filter.set_value("nomatch");
        assert!(
            ws.filtered_profiles(&all).is_empty(),
            "non-matching filter yields no profiles"
        );
    });
}

#[gpui_kit::test]
fn about_action_opens_and_escape_closes_overlay(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    cx.dispatch_action(ShowAbout);
    workspace.update_in(&mut cx, |workspace, window, _| {
        assert!(workspace.modal_inputs.about_open);
        assert!(
            workspace.modal_focus.is_focused(window),
            "About should receive focus when opened"
        );
    });

    cx.dispatch_action(CancelActiveModal);
    workspace.read_with(&cx, |workspace, _| {
        assert!(!workspace.modal_inputs.about_open)
    });
}

#[gpui_kit::test]
fn about_escape_restores_pane_focus(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |ws, window, cx| {
        // Simulate focus having left the pane (e.g. after interacting with About).
        window.focus(&ws.modal_focus, cx);
        ws.modal_inputs.about_open = true;
        ws.cancel_active_modal(window, cx);
        assert!(!ws.modal_inputs.about_open, "Esc must close About");
        let pane = ws.pane_focus(ws.state.focused_slot).clone();
        assert!(
            pane.is_focused(window),
            "Esc from About must restore pane focus"
        );
    });
}

#[gpui_kit::test]
fn about_close_button_restores_pane_focus(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |ws, window, cx| {
        window.focus(&ws.modal_focus, cx);
        ws.modal_inputs.about_open = true;
        ws.close_about(window, cx);
        assert!(!ws.modal_inputs.about_open, "Close must dismiss About");
        let pane = ws.pane_focus(ws.state.focused_slot).clone();
        assert!(
            pane.is_focused(window),
            "About Close button must restore pane focus"
        );
    });
}

#[gpui_kit::test]
fn go_to_path_escape_restores_pane_focus(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.open_go_to_path(window, cx);
        assert!(ws.go_to_path.open);
        assert!(
            ws.modal_focus.is_focused(window),
            "open_go_to_path focuses modal_focus"
        );
        ws.cancel_active_modal(window, cx);
        assert!(!ws.go_to_path.open);
        let pane = ws.pane_focus(ws.state.focused_slot).clone();
        assert!(
            pane.is_focused(window),
            "Esc from Go to Path restores pane focus"
        );
    });
}

// ── Runtime bridge wiring ─────────────────────────────────────

#[gpui_kit::test]
fn connect_sends_command_with_ui_allocated_session(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });

    // The command carries the identity the tab now exposes.
    let command = channels
        .command_rx
        .try_recv()
        .expect("connect command must be enqueued");
    match command {
        AppCommand::ConnectTab(connect) => {
            assert_eq!(connect.tab_id, DEFAULT_REMOTE_TAB_ID);
            assert_eq!(connect.session_id, SessionId(1));
            assert_eq!(connect.session_epoch, 1);
            assert_eq!(
                connect.pool_identity,
                ConnectionPoolIdentity::Ephemeral(SessionId(1))
            );
        }
        other => panic!("expected ConnectTab, got {other:?}"),
    }

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        assert_eq!(tab.session_epoch, 1);
        assert_eq!(
            tab.remote().expect("remote").connection,
            ConnectionState::Connecting {
                session_id: SessionId(1),
                session_epoch: 1,
            }
        );
    });

    // A second connect while in flight must be a no-op.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "no duplicate connect while a session attempt is in flight"
    );
}

#[gpui_kit::test]
fn host_key_prompt_opens_modal_and_accept_returns_to_connecting(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let prompt = connect_and_prompt(&workspace, &mut cx);
    let _ = channels.command_rx.try_recv(); // drop the ConnectTab command

    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.modals.active.len(), 1, "modal is open");
        let tab = workspace.right_tab().expect("tab must exist");
        assert_eq!(
            tab.remote().expect("remote").connection,
            ConnectionState::AwaitingHostKey {
                session_id: SessionId(1),
                session_epoch: 1,
                request_id: prompt.request_id,
            }
        );
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.accept_host_key(prompt.request_id, window, cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("accept command must be enqueued");
    assert!(
        matches!(command, AppCommand::AcceptHostKey(decision) if decision.request_id == prompt.request_id),
        "expected AcceptHostKey with the modal's request id"
    );
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.state.modals.active.is_empty(), "modal is closed");
        let tab = workspace.right_tab().expect("tab must exist");
        assert_eq!(
            tab.remote().expect("remote").connection,
            ConnectionState::Connecting {
                session_id: SessionId(1),
                session_epoch: 1,
            }
        );
    });
}

#[gpui_kit::test]
fn keyboard_interactive_prompt_submits_redacted_responses(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    let request_id = KeyboardInteractiveRequestId(7);
    let prompt = KeyboardInteractivePrompt {
        request_id,
        scope: RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1),
        name: "Verification".into(),
        instruction: "Enter the code".into(),
        prompts: vec![KeyboardInteractivePromptField {
            prompt: "Code:".into(),
            echo: false,
        }],
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::KeyboardInteractivePrompt(prompt.clone()),
            window,
            cx,
        );
        let inputs = workspace
            .modal_inputs
            .keyboard_interactive
            .get_mut(&request_id)
            .expect("prompt creates input state");
        inputs.inputs[0].state_mut().set_value("123456");
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("keyboard-interactive-scrim").is_some(),
        "keyboard-interactive prompt must render an actionable modal"
    );
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.submit_keyboard_interactive(request_id, window, cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("interactive response is dispatched");
    match command {
        AppCommand::RespondKeyboardInteractive(response) => {
            assert_eq!(response.request_id, request_id);
            assert_eq!(response.responses, vec!["123456"]);
            assert!(!format!("{response:?}").contains("123456"));
        }
        other => panic!("expected keyboard-interactive response, got {other:?}"),
    }
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.active_keyboard_interactive_prompt().is_none());
        assert!(workspace.modal_inputs.keyboard_interactive.is_empty());
    });
}

#[gpui_kit::test]
fn keyboard_interactive_prompt_supports_clipboard_paste(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    let request_id = KeyboardInteractiveRequestId(8);
    let prompt = KeyboardInteractivePrompt {
        request_id,
        scope: RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1),
        name: "Verification".into(),
        instruction: "Enter the code".into(),
        prompts: vec![KeyboardInteractivePromptField {
            prompt: "Code:".into(),
            echo: false,
        }],
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::KeyboardInteractivePrompt(prompt.clone()),
            window,
            cx,
        );
    });
    cx.run_until_parked();

    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("987654".into()));

    workspace.update_in(&mut cx, |workspace, window, cx| {
        let key_event = gpui_kit::KeyDownEvent {
            keystroke: gpui_kit::Keystroke {
                modifiers: gpui_kit::Modifiers {
                    platform: true,
                    ..Default::default()
                },
                key: "v".into(),
                key_char: None,
            },
            is_held: false,
            prefer_character_input: false,
        };
        workspace.handle_keyboard_interactive_key(&key_event, window, cx);
    });

    workspace.read_with(&cx, |workspace, _| {
        let inputs = workspace
            .modal_inputs
            .keyboard_interactive
            .get(&request_id)
            .expect("modal inputs exist");
        assert_eq!(
            inputs.inputs[0].state().value(),
            "987654",
            "Cmd+V must paste clipboard contents into keyboard-interactive input"
        );
    });
}

#[gpui_kit::test]
fn stale_keyboard_interactive_prompt_is_dropped(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::KeyboardInteractivePrompt(KeyboardInteractivePrompt {
                request_id: KeyboardInteractiveRequestId(9),
                scope: RemoteEventScope::new(TabId(1), SessionId(99), 0),
                name: String::new(),
                instruction: String::new(),
                prompts: Vec::new(),
            }),
            window,
            cx,
        );
    });
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.active_keyboard_interactive_prompt().is_none());
        assert!(workspace.modal_inputs.keyboard_interactive.is_empty());
    });
}

#[gpui_kit::test]
fn keyboard_interactive_inputs_are_isolated_per_tab(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let prompt = |request_id, tab_id| KeyboardInteractivePrompt {
        request_id: KeyboardInteractiveRequestId(request_id),
        scope: RemoteEventScope::new(TabId(tab_id), SessionId(tab_id), 1),
        name: String::new(),
        instruction: String::new(),
        prompts: vec![KeyboardInteractivePromptField {
            prompt: "Code:".into(),
            echo: false,
        }],
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.present_keyboard_interactive(prompt(1, DEFAULT_REMOTE_TAB_ID.0), window, cx);
        workspace
            .state
            .right
            .open_tab(PaneTabState::new_remote(TabId(3), "second", false));
        workspace.present_keyboard_interactive(prompt(2, 3), window, cx);
        assert_eq!(workspace.modal_inputs.keyboard_interactive.len(), 2);
        workspace.cancel_keyboard_interactive(KeyboardInteractiveRequestId(2), window, cx);
        assert!(
            workspace
                .modal_inputs
                .keyboard_interactive
                .contains_key(&KeyboardInteractiveRequestId(1))
        );
        assert!(
            !workspace
                .modal_inputs
                .keyboard_interactive
                .contains_key(&KeyboardInteractiveRequestId(2))
        );
    });
    assert!(matches!(
        channels.command_rx.try_recv(),
        Ok(AppCommand::CancelKeyboardInteractive {
            request_id: KeyboardInteractiveRequestId(2)
        })
    ));
}

#[gpui_kit::test]
fn full_command_channel_keeps_host_key_prompt_actionable(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let prompt = connect_and_prompt(&workspace, &mut cx);
    fill_command_channel(&channels);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.accept_host_key(prompt.request_id, window, cx);
    });

    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.active_host_key_prompt().is_some());
        assert!(matches!(
            workspace.right_tab().expect("tab").remote().expect("remote").connection,
            ConnectionState::AwaitingHostKey { request_id, .. }
                if request_id == prompt.request_id
        ));
        assert_eq!(
            workspace
                .status_message
                .as_ref()
                .map(|message| message.as_ref()),
            Some(STATUS_BUSY_TRY_AGAIN)
        );
    });
}

#[gpui_kit::test]
fn reject_host_key_disconnects_tab(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let prompt = connect_and_prompt(&workspace, &mut cx);
    let _ = channels.command_rx.try_recv();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.reject_host_key(prompt.request_id, window, cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("reject command must be enqueued");
    assert!(matches!(
        command,
        AppCommand::RejectHostKey { request_id } if request_id == prompt.request_id
    ));
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.state.modals.active.is_empty());
        let tab = workspace.right_tab().expect("tab must exist");
        assert_eq!(
            tab.remote().expect("remote").connection,
            ConnectionState::Disconnected {
                reason: DisconnectReason::UserRequested,
            }
        );
    });
}

#[gpui_kit::test]
fn cancel_connect_sends_disconnect_and_clears_connecting(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
        let right_id = workspace.right_tab().expect("right tab").id;
        assert!(matches!(
            workspace
                .right_tab()
                .expect("tab")
                .remote()
                .expect("remote")
                .connection,
            ConnectionState::Connecting { .. }
        ));
        workspace.cancel_connect_for_tab(right_id, window, cx);
        let tab = workspace.right_tab().expect("tab");
        let remote = tab.remote().expect("remote");
        assert_eq!(
            remote.connection,
            ConnectionState::Disconnected {
                reason: DisconnectReason::UserRequested,
            }
        );
        assert!(remote.pane.entries.is_empty());
        assert!(remote.pane.path.is_none());
        assert!(!remote.pane.is_refreshing);
        assert!(remote.pane.error.is_none());
    });

    let mut saw_disconnect = false;
    while let Ok(command) = channels.command_rx.try_recv() {
        if matches!(command, AppCommand::DisconnectTab { .. }) {
            saw_disconnect = true;
        }
    }
    assert!(saw_disconnect, "DisconnectTab must be sent");
}

#[gpui_kit::test]
fn full_command_channel_does_not_fake_cancel_connect(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let right_id = workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
        workspace.right_tab().expect("right tab").id
    });
    fill_command_channel(&channels);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.cancel_connect_for_tab(right_id, window, cx);
    });

    workspace.read_with(&cx, |workspace, _| {
        assert!(matches!(
            workspace
                .right_tab()
                .expect("tab")
                .remote()
                .expect("remote")
                .connection,
            ConnectionState::Connecting { .. }
        ));
    });
}

#[gpui_kit::test]
fn new_transfer_conflict_resets_apply_to_all(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let prompt = TransferConflictPrompt {
        request_id: ConflictRequestId(70),
        plan_id: TransferPlanId(30),
        transfer_id: TransferId(90),
        source: TransferEndpoint::Local(LocalPath::new("/tmp/source.txt")),
        destination: TransferEndpoint::Remote(RemotePath::new("/srv/existing.txt")),
        source_size: None,
        source_modified_at: None,
        destination_size: None,
        destination_modified_at: None,
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.modal_inputs.conflict_apply_to_all = true;
        workspace.present_transfer_conflict(prompt, window, cx);
        assert!(!workspace.modal_inputs.conflict_apply_to_all);
    });
}

#[gpui_kit::test]
fn custom_conflict_rename_validates_and_sends_plan_scoped_decision(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let prompt = TransferConflictPrompt {
        request_id: ConflictRequestId(7),
        plan_id: TransferPlanId(3),
        transfer_id: TransferId(9),
        source: TransferEndpoint::Local(LocalPath::new("/tmp/source.txt")),
        destination: TransferEndpoint::Remote(RemotePath::new("/srv/existing.txt")),
        source_size: Some(11),
        source_modified_at: Some(macsftp_core::Timestamp::from_secs_since_epoch(42)),
        destination_size: None,
        destination_modified_at: None,
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        cx.apply_transfer_event(
            &TransferEvent::Conflict(prompt.clone()),
            Timestamp(std::time::SystemTime::now()),
        );
        workspace.present_transfer_conflict(prompt.clone(), window, cx);
        assert_eq!(
            workspace.modal_inputs.conflict_rename.value(),
            "existing (copy).txt"
        );
        let pending = cx
            .transfers()
            .pending_conflicts
            .last()
            .expect("conflict should be recorded for the drawer");
        assert_eq!(pending.source_size, Some(11));
        assert_eq!(
            pending.source_modified_at,
            Some(macsftp_core::Timestamp::from_secs_since_epoch(42))
        );

        workspace.modal_inputs.conflict_rename.set_value("..");
        workspace.submit_transfer_rename(false, window, cx);
        assert!(workspace.modal_inputs.conflict_rename_error.is_some());
        assert!(workspace.active_transfer_conflict_prompt().is_some());

        workspace
            .modal_inputs
            .conflict_rename
            .set_value("renamed.txt");
        workspace.submit_transfer_rename(true, window, cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("custom rename decision must be enqueued");
    let AppCommand::ResolveTransferConflict(command) = command else {
        panic!("expected custom rename decision");
    };
    assert_eq!(command.plan_id, TransferPlanId(3));
    assert_eq!(command.request_id, ConflictRequestId(7));
    assert_eq!(
        command.decision,
        ConflictDecision::Rename {
            new_name: "renamed.txt".to_string(),
            apply_to_all: true,
        }
    );
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.state.modals.active.is_empty());
        assert!(workspace.modal_inputs.conflict_rename_error.is_none());
    });
}

#[gpui_kit::test]
fn full_command_channel_keeps_transfer_conflict_modal(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let prompt = TransferConflictPrompt {
        request_id: ConflictRequestId(7),
        plan_id: TransferPlanId(3),
        transfer_id: TransferId(9),
        source: TransferEndpoint::Local(LocalPath::new("/tmp/source.txt")),
        destination: TransferEndpoint::Remote(RemotePath::new("/srv/existing.txt")),
        source_size: Some(11),
        source_modified_at: None,
        destination_size: None,
        destination_modified_at: None,
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        cx.apply_transfer_event(
            &TransferEvent::Conflict(prompt.clone()),
            Timestamp(std::time::SystemTime::now()),
        );
        workspace.present_transfer_conflict(prompt.clone(), window, cx);
    });
    fill_command_channel(&channels);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.resolve_transfer_conflict(
            &prompt,
            ConflictDecision::Overwrite {
                apply_to_all: false,
            },
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.has_transfer_conflict_modal(prompt.request_id));
    });
    assert!(
        cx.cx.read(|cx| cx
            .transfers()
            .pending_conflicts
            .iter()
            .any(|pending| { pending.id == prompt.request_id })),
        "global conflict must remain retryable"
    );
}

#[gpui_kit::test]
fn stale_host_key_prompt_is_dropped(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    // A prompt from a previous epoch (0) must not open a modal.
    let stale_prompt = HostKeyPrompt {
        request_id: TrustRequestId(99),
        tab_id: DEFAULT_REMOTE_TAB_ID,
        session_id: SessionId(9),
        session_epoch: 0,
        host: "mock.example.com".to_string(),
        port: 22,
        algorithm: "ssh-ed25519".to_string(),
        fingerprint_sha256: "SHA256:stale".to_string(),
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(WindowEvent::HostKeyUnknown(stale_prompt), window, cx);
    });

    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.state.modals.active.is_empty(),
            "stale prompt must not open a modal"
        );
        let tab = workspace.right_tab().expect("tab must exist");
        assert!(
            matches!(
                tab.remote().expect("remote").connection,
                ConnectionState::Connecting { .. }
            ),
            "connection state must be untouched"
        );
    });
}

#[gpui_kit::test]
fn tab_connected_event_requests_the_real_remote_root(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        let remote = tab.remote().expect("remote");
        assert!(matches!(
            remote.connection,
            ConnectionState::Connected { .. }
        ));
        assert!(remote.pane.entries.is_empty());
        assert_eq!(remote.pane.path, Some(RemotePath::new(TEST_REMOTE_ROOT)));
        assert!(remote.pane.is_refreshing);
    });

    assert!(matches!(
        channels.command_rx.try_recv(),
        Ok(AppCommand::ReadRemoteDir { tab_id, path })
            if tab_id == DEFAULT_REMOTE_TAB_ID && path == RemotePath::new(TEST_REMOTE_ROOT)
    ));
}

#[gpui_kit::test]
fn session_snapshot_never_contains_cached_credentials(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace
            .right_tab_mut()
            .expect("initial right tab must exist");
        tab.switch_to_remote("mock.example.com", false);
        tab.remote_mut().expect("remote").restored_target = Some(Box::new(RestoredTabTarget {
            host: "mock.example.com".into(),
            port: 22,
            username: "tester".into(),
            profile_id: None,
            remote_path: Some(RemotePath::new("/home/restored")),
        }));
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new("/home/root"),
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        let remote = tab.remote().expect("remote");
        assert_eq!(
            remote.pane.path,
            Some(RemotePath::new("/home/restored")),
            "TabConnected must navigate to the restored path, not remote_root"
        );
        assert!(
            remote
                .restored_target
                .as_ref()
                .and_then(|target| target.remote_path.as_ref())
                .is_none(),
            "restored path preference must be cleared after first connect"
        );
    });

    assert!(matches!(
        channels.command_rx.try_recv(),
        Ok(AppCommand::ReadRemoteDir { tab_id, path })
            if tab_id == DEFAULT_REMOTE_TAB_ID && path == RemotePath::new("/home/restored")
    ));
}

#[gpui_kit::test]
fn classified_disconnect_reasons_reach_the_connection_state(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope.clone(),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });

    let network_timeout = macsftp_core::UserFacingError::new(
        macsftp_core::ErrorCode::NetworkTimeout,
        "Connection Lost",
        "No response from the server for about a minute.",
    )
    .with_retryable(true);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabDisconnected(RemoteScoped::new(
                scope.clone(),
                TabDisconnected {
                    reason: DisconnectReason::Error(network_timeout),
                },
            )),
            window,
            cx,
        );
        let tab = workspace.right_tab().expect("tab must exist");
        let remote = tab.remote().expect("remote");
        let macsftp_core::ConnectionState::Disconnected {
            reason: DisconnectReason::Error(error),
        } = &remote.connection
        else {
            panic!("expected Disconnected(Error), got {:?}", remote.connection);
        };
        assert_eq!(error.code, macsftp_core::ErrorCode::NetworkTimeout);
        assert!(remote.pane.entries.is_empty());
    });

    // A stale-epoch repeat of the same event must not resurrect state.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let stale_scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 0);
        workspace.handle_window_event(
            WindowEvent::TabDisconnected(RemoteScoped::new(
                stale_scope,
                TabDisconnected {
                    reason: DisconnectReason::UserRequested,
                },
            )),
            window,
            cx,
        );
        let tab = workspace.right_tab().expect("tab must exist");
        assert!(matches!(
            &tab.remote().expect("remote").connection,
            macsftp_core::ConnectionState::Disconnected {
                reason: DisconnectReason::Error(error),
            } if error.code == macsftp_core::ErrorCode::NetworkTimeout
        ));
    });
}

#[gpui_kit::test]
fn disconnect_preserves_last_remote_path_for_session_restore(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}

    // User navigated deeper while connected.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace
            .right_tab_mut()
            .expect("tab must exist")
            .remote_mut()
            .expect("remote")
            .pane
            .path = Some(RemotePath::new("/home/tester/projects"));
        workspace.handle_window_event(
            WindowEvent::TabDisconnected(RemoteScoped::new(
                RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1),
                TabDisconnected {
                    reason: DisconnectReason::UserRequested,
                },
            )),
            window,
            cx,
        );
        let tab = workspace.right_tab().expect("tab must exist");
        assert!(
            tab.remote().expect("remote").pane.path.is_none(),
            "live remote path is cleared on disconnect"
        );
        let snapshot = workspace.build_session_snapshot();
        assert_eq!(
            snapshot.right_pane.tabs[0].path.as_deref(),
            Some("/home/tester/projects"),
            "session snapshot must keep the last remote path after disconnect"
        );
    });
}

#[gpui_kit::test]
fn tab_connected_upserts_recents(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |_workspace, cx| {
        let entries = cx.resources().recents.entries();
        assert_eq!(
            entries.len(),
            1,
            "successful connect must upsert one recent"
        );
        assert_eq!(entries[0].host, "mock.example.com");
        assert_eq!(entries[0].port, 22);
        assert_eq!(entries[0].username, "tester");
        assert_eq!(
            entries[0].last_remote_path.as_deref(),
            Some(TEST_REMOTE_ROOT)
        );
        assert!(entries[0].profile_id.is_none());
        assert!(entries[0].display_name.is_none());
        assert!(entries[0].last_connected_at > 0);
    });
}

#[gpui_kit::test]
fn tab_connected_dedupes_recents(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    // First successful connect.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}

    // Navigate, disconnect, then connect again with the same host/user/port.
    // Disconnect stashes the last live remote path for reconnect/recents.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace
            .right_tab_mut()
            .expect("tab must exist")
            .remote_mut()
            .expect("remote")
            .pane
            .path = Some(RemotePath::new("/tmp"));
        workspace.handle_window_event(
            WindowEvent::TabDisconnected(RemoteScoped::new(
                RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1),
                TabDisconnected {
                    reason: DisconnectReason::UserRequested,
                },
            )),
            window,
            cx,
        );
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    // begin_connect bumps session_epoch to 2.
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(2), 2);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    // Actor root differs; reconnect must prefer the stashed path.
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |_workspace, cx| {
        let entries = cx.resources().recents.entries();
        assert_eq!(
            entries.len(),
            1,
            "same host/port/user must dedupe to one recent entry"
        );
        assert_eq!(entries[0].host, "mock.example.com");
        assert_eq!(entries[0].username, "tester");
        assert_eq!(entries[0].last_remote_path.as_deref(), Some("/tmp"));
    });
}

#[gpui_kit::test]
fn remote_dir_loaded_updates_recent_last_remote_path(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope.clone(),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}

    // Navigate to a different remote directory and apply RemoteDirLoaded.
    let target = RemotePath::new("/var/log");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.navigate_pane_remote(target.clone(), HistoryOp::Push, cx);
        workspace.handle_window_event(
            WindowEvent::RemoteDirLoaded(RemoteScoped::new(
                scope,
                macsftp_core::RemoteDirSnapshot {
                    path: target.clone(),
                    entries: Vec::new(),
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |_workspace, cx| {
        let entries = cx.resources().recents.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].last_remote_path.as_deref(),
            Some("/var/log"),
            "RemoteDirLoaded must update last_remote_path in recents"
        );
    });
}

#[gpui_kit::test]
fn tab_connected_uses_profile_default_remote_path_when_no_restored_target(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let profile_id = ProfileId(7);
    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        cx.resources_mut()
            .profiles
            .save_request(ProfileSaveRequest {
                profile_id,
                name: "szbl".into(),
                host: "mock.example.com".into(),
                port: 22,
                username: "tester".into(),
                auth: ProfileAuthUpdate::Password {
                    password: Some("pw".into()),
                },
                route: macsftp_core::ConnectionRoute::Direct,
                default_remote_path: Some(RemotePath::new("/srv/szbl")),
            })
            .expect("save profile");
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), Some(profile_id), window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        assert_eq!(
            tab.remote()
                .expect("remote")
                .pane
                .path
                .as_ref()
                .map(|path| path.as_str()),
            Some("/srv/szbl"),
            "TabConnected must use profile default_remote_path when no restored_target exists"
        );
    });
}

#[gpui_kit::test]
fn connect_with_clears_mismatched_restored_target(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.right_tab_mut().expect("tab must exist");
        tab.switch_to_remote("old.example.com", false);
        tab.remote_mut().expect("remote").restored_target = Some(Box::new(RestoredTabTarget {
            host: "old.example.com".into(),
            port: 22,
            username: "olduser".into(),
            profile_id: None,
            remote_path: Some(RemotePath::new("/stale/old/path")),
        }));
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        assert_eq!(
            tab.remote()
                .expect("remote")
                .pane
                .path
                .as_ref()
                .map(|path| path.as_str()),
            Some(TEST_REMOTE_ROOT),
            "connecting to a different endpoint must not inherit stale restored_target path"
        );
    });
}

#[test]
fn format_recent_label_uses_display_name_when_present() {
    use macsftp_storage::RecentEntry;

    let with_name = RecentEntry {
        id: 1,
        host: "example.com".into(),
        port: 22,
        username: "alex".into(),
        profile_id: Some(3),
        display_name: Some("Prod".into()),
        last_remote_path: None,
        last_connected_at: 1,
    };
    assert_eq!(
        format_recent_label(&with_name),
        "Prod · alex@example.com:22"
    );

    let without_name = RecentEntry {
        display_name: None,
        ..with_name.clone()
    };
    assert_eq!(format_recent_label(&without_name), "alex@example.com:22");

    let custom_port = RecentEntry {
        port: 2222,
        display_name: None,
        ..with_name
    };
    assert_eq!(format_recent_label(&custom_port), "alex@example.com:2222");
}

#[gpui_kit::test]
fn connect_recent_action_routes_to_captured_pane_slot(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    let recent_id = workspace.update_in(&mut cx, |_workspace, _window, cx| {
        cx.resources_mut()
            .recents
            .upsert(macsftp_storage::RecentEntryInput {
                host: "clicked.example.com".into(),
                port: 2222,
                username: "clicked-user".into(),
                profile_id: None,
                display_name: None,
                last_remote_path: Some("/clicked-slot".into()),
                last_connected_at: 1,
            })
            .expect("seed recent entry");
        cx.resources().recents.entries()[0].id
    });

    let (left_tab_id, right_tab_id) = workspace.update_in(&mut cx, |workspace, window, cx| {
        let left_tab_id = workspace.left_tab().expect("left tab").id;
        let right_tab_id = workspace.right_tab().expect("right tab").id;
        workspace.focus_pane(PaneSlot::Right, window, cx);
        (left_tab_id, right_tab_id)
    });

    cx.dispatch_action(ConnectRecent {
        id: recent_id,
        slot: PaneSlot::Left,
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.left_tab().expect("left tab").id, left_tab_id);
        assert_eq!(workspace.right_tab().expect("right tab").id, right_tab_id);
    });

    workspace.read_with(&cx, |workspace, _| {
        let form = workspace.connect_form_ui.form.as_ref().expect("form opens");
        assert_eq!(
            form.target_tab_id,
            Some(workspace.left_tab().expect("left tab").id)
        );
        assert_eq!(form.host.value(), "clicked.example.com");
        assert_eq!(workspace.state.focused_slot, PaneSlot::Left);
        assert_eq!(
            workspace
                .left_tab()
                .and_then(|tab| tab.remote()?.pane.path.as_ref())
                .map(|p| p.as_str()),
            Some("/clicked-slot")
        );
        assert!(
            workspace.right_tab().and_then(|tab| tab.remote()).is_none(),
            "the unclicked pane must not be converted to the recent endpoint"
        );
    });
    assert!(channels.command_rx.try_recv().is_err());
}

#[gpui_kit::test]
fn open_recent_without_profile_prefills_form(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    let recent_id = workspace.update_in(&mut cx, |_workspace, _window, cx| {
        cx.resources_mut()
            .recents
            .upsert(macsftp_storage::RecentEntryInput {
                host: "recent.example.com".into(),
                port: 2222,
                username: "alex".into(),
                profile_id: None,
                display_name: None,
                last_remote_path: Some("/var/www".into()),
                last_connected_at: 1,
            })
            .expect("seed recent without profile");
        cx.resources().recents.entries()[0].id
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Right, window, cx);
        workspace.open_recent_connection(recent_id, window, cx);
    });

    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("form must open when recent has no profile");
        assert_eq!(form.host.value(), "recent.example.com");
        assert_eq!(form.port.value(), "2222");
        assert_eq!(form.username.value(), "alex");
        assert!(form.source_profile_id.is_none());
        let tab = workspace.right_tab().expect("tab exists");
        let remote = tab.remote().expect("remote");
        assert!(
            !matches!(remote.connection, ConnectionState::Connecting { .. }),
            "must not auto-connect without a profile/secret"
        );
        assert_eq!(
            remote.pane.path.as_ref().map(|path| path.as_str()),
            Some("/var/www"),
            "last_remote_path must seed tab.remote.path for post-connect nav"
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "no ConnectTab without credentials"
    );
}

#[gpui_kit::test]
fn open_recent_with_profile_and_keychain_connects(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        save_settings_fixture(
            cx,
            ProfileId(1),
            "Deploy box",
            &ConnectionSettings {
                host: "profile.example.com".into(),
                port: 22,
                username: "deploy".into(),
                auth: AuthCredential::Password {
                    password: "s3cret".into(),
                },
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        );
    });

    let (saved_id, recent_id) = workspace.update_in(&mut cx, |_workspace, _window, cx| {
        let profiles = cx.resources().profiles.profiles();
        assert_eq!(profiles.len(), 1, "profile saved");
        let saved_id = profiles[0].id;
        cx.resources_mut()
            .recents
            .upsert(macsftp_storage::RecentEntryInput {
                host: "profile.example.com".into(),
                port: 22,
                username: "deploy".into(),
                profile_id: Some(saved_id.0),
                display_name: Some("Deploy box".into()),
                last_remote_path: Some("/home/deploy".into()),
                last_connected_at: 2,
            })
            .expect("seed recent with profile");
        let recent_id = cx.resources().recents.entries()[0].id;
        (saved_id, recent_id)
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Right, window, cx);
        // Close any leftover form so open_recent owns the path.
        workspace.connect_form_ui.form = None;
        workspace.open_recent_connection(recent_id, window, cx);
    });
    cx.run_until_parked();

    let command = channels
        .command_rx
        .try_recv()
        .expect("open recent with profile+keychain must send ConnectTab");
    match command {
        AppCommand::ConnectTab(connect) => {
            assert_eq!(connect.settings.host, "profile.example.com");
            assert_eq!(connect.settings.port, 22);
            assert_eq!(connect.settings.username, "deploy");
            assert_eq!(connect.profile_id, saved_id);
        }
        other => panic!("expected ConnectTab, got {other:?}"),
    }
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.connect_form_ui.form.is_none(),
            "form closes when auto-connect succeeds"
        );
        let tab = workspace.right_tab().expect("tab exists");
        let remote = tab.remote().expect("remote");
        assert_eq!(tab.title, "profile.example.com");
        assert_eq!(remote.profile_id, Some(saved_id));
        assert!(
            matches!(remote.connection, ConnectionState::Connecting { .. }),
            "tab must enter Connecting after open recent"
        );
        assert_eq!(
            remote.pane.path.as_ref().map(|path| path.as_str()),
            Some("/home/deploy"),
            "last_remote_path must seed tab.remote.path on auto-connect"
        );
    });
}

#[gpui_kit::test]
fn open_recent_with_missing_keychain_password_keeps_form_open(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        save_settings_fixture(
            cx,
            ProfileId(1),
            "Missing secret box",
            &ConnectionSettings {
                host: "missing-secret.example.com".into(),
                port: 22,
                username: "deploy".into(),
                auth: AuthCredential::Password {
                    password: "s3cret".into(),
                },
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        );
    });

    let recent_id = workspace.update_in(&mut cx, |_workspace, _window, cx| {
        let profiles = cx.resources().profiles.profiles();
        assert_eq!(profiles.len(), 1, "profile saved");
        let saved = &profiles[0];
        let saved_id = saved.id;
        let profiles_path = cx.resources().profiles.path().clone();
        cx.resources_mut().profiles =
            macsftp_storage::ProfileStore::open_or_empty_memory(profiles_path);
        assert!(
            cx.resources()
                .profiles
                .load_connection_settings(saved_id)
                .is_err(),
            "secret must be gone before open recent"
        );
        cx.resources_mut()
            .recents
            .upsert(macsftp_storage::RecentEntryInput {
                host: "missing-secret.example.com".into(),
                port: 22,
                username: "deploy".into(),
                profile_id: Some(saved_id.0),
                display_name: Some("Missing secret box".into()),
                last_remote_path: Some("/srv".into()),
                last_connected_at: 3,
            })
            .expect("seed recent with profile");
        cx.resources().recents.entries()[0].id
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Right, window, cx);
        workspace.connect_form_ui.form = None;
        workspace.open_recent_connection(recent_id, window, cx);
    });

    assert!(
        channels.command_rx.try_recv().is_err(),
        "must not ConnectTab when Keychain password is missing"
    );
    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("form stays open so user can re-enter password");
        assert_eq!(form.host.value(), "missing-secret.example.com");
        assert_eq!(form.username.value(), "deploy");
        assert!(
            form.password.value().is_empty(),
            "password field empty when Keychain secret missing"
        );
        let tab = workspace.right_tab().expect("tab exists");
        assert!(
            !matches!(
                tab.remote().expect("remote").connection,
                ConnectionState::Connecting { .. }
            ),
            "must not enter Connecting with empty password"
        );
    });
}

#[gpui_kit::test]
fn drag_local_file_onto_remote_pane_begins_upload(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });

    // TabConnected also enqueues a ReadRemoteDir; drain it so the next
    // receive is the transfer we trigger.
    while channels.command_rx.try_recv().is_ok() {}

    // The drop handler on the remote pane delegates to begin_upload with
    // the dragged local path.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_upload(vec![LocalPath::new("/tmp/foo.txt")], cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("drag-to-upload must enqueue a StartTransfer");
    match command {
        AppCommand::StartTransfer(cmd) => {
            assert_eq!(cmd.direction, TransferDirection::Upload);
            assert_eq!(
                cmd.sources,
                vec![TransferEndpoint::Local(LocalPath::new("/tmp/foo.txt"))]
            );
            assert_eq!(
                cmd.destination,
                TransferEndpoint::Remote(RemotePath::new("/home/tester/foo.txt"))
            );
        }
        other => panic!("expected StartTransfer, got {other:?}"),
    }
}

#[gpui_kit::test]
fn drag_remote_file_onto_local_pane_begins_download(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });

    // TabConnected also enqueues a ReadRemoteDir; drain it so the next
    // receive is the transfer we trigger.
    while channels.command_rx.try_recv().is_ok() {}

    // The drop handler on the local pane delegates to begin_download with
    // the dragged remote path.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_download(vec![RemotePath::new("/home/tester/bar.txt")], cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("drag-to-download must enqueue a StartTransfer");
    match command {
        AppCommand::StartTransfer(cmd) => {
            assert_eq!(cmd.direction, TransferDirection::Download);
            assert_eq!(
                cmd.sources,
                vec![TransferEndpoint::Remote(RemotePath::new(
                    "/home/tester/bar.txt"
                ))]
            );
            assert!(matches!(cmd.destination, TransferEndpoint::Local(_)));
        }
        other => panic!("expected StartTransfer, got {other:?}"),
    }
}

#[gpui_kit::test]
fn transfers_use_the_configured_metadata_policy(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}

    let policy = MetadataPolicy {
        preserve_permissions: false,
        preserve_mtime: false,
        preserve_symlinks: true,
    };
    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        cx.resources_mut()
            .config
            .set_metadata_preserve_mtime(false)
            .expect("persist metadata mtime");
        cx.resources_mut()
            .config
            .set_metadata_preserve_permissions(false)
            .expect("persist metadata permissions");
    });

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_upload(vec![LocalPath::new("/tmp/foo.txt")], cx);
    });
    let upload = channels
        .command_rx
        .try_recv()
        .expect("upload must enqueue a StartTransfer");
    let AppCommand::StartTransfer(upload) = upload else {
        panic!("expected StartTransfer for upload, got {upload:?}");
    };
    assert_eq!(upload.metadata_policy, policy);

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_download(vec![RemotePath::new("/home/tester/bar.txt")], cx);
    });
    let download = channels
        .command_rx
        .try_recv()
        .expect("download must enqueue a StartTransfer");
    let AppCommand::StartTransfer(download) = download else {
        panic!("expected StartTransfer for download, got {download:?}");
    };
    assert_eq!(download.metadata_policy, policy);
}

#[gpui_kit::test]
fn directory_selection_starts_a_download_plan(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    let _ = channels.command_rx.try_recv();

    let source = RemotePath::new("/home/tester/project");
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace
            .left_tab_mut()
            .expect("left tab")
            .local_mut()
            .expect("local")
            .path = Some(LocalPath::new("/tmp/downloads"));
        let right = workspace.right_tab_mut().expect("right tab should exist");
        right.remote_mut().expect("remote").pane.entries = vec![RemoteEntry {
            name: "project".to_string(),
            path: source.clone(),
            kind: FileKind::Directory,
            size: None,
            permissions: Some(0o755),
            modified_at: None,
            link_target: None,
        }];
        right.selection.selected_paths = vec![EntryPath::Remote(source.clone())];
        workspace.download_selection(cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("directory download command must be enqueued");
    let AppCommand::StartTransfer(command) = command else {
        panic!("expected directory download transfer command");
    };
    assert_eq!(command.direction, TransferDirection::Download);
    assert_eq!(
        command.sources,
        vec![TransferEndpoint::Remote(RemotePath::new(
            "/home/tester/project"
        ))]
    );
    assert_eq!(
        command.destination,
        TransferEndpoint::Local(LocalPath::new("/tmp/downloads/project"))
    );
}

/// Drive a workspace to Connected so `begin_edit` sees a live transfer
/// session, then drain the command channel (TabConnected enqueues a
/// ReadRemoteDir) so the next receive is the command under test.
fn connect_and_drain(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
    channels: &BridgeChannels,
) {
    connect_and_drain_with(workspace, cx, channels, test_settings(), None);
}

/// `connect_and_drain` for an explicit settings/profile combination, e.g.
/// connecting through a saved profile.
fn connect_and_drain_with(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
    channels: &BridgeChannels,
    settings: ConnectionSettings,
    profile_id: Option<ProfileId>,
) {
    let tab_id = workspace.update_in(cx, |workspace, window, cx| {
        let tab_id = workspace.right_tab().expect("right tab").id;
        workspace.connect_tab_with(tab_id, settings, profile_id, window, cx);
        tab_id
    });
    let _ = channels.command_rx.try_recv();
    let scope = RemoteEventScope::new(tab_id, SessionId(1), 1);
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}
}

/// Complete a pending (re)connect handshake on the active Right tab with the given
/// session id/epoch and drain the resulting command.
fn complete_connect(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
    channels: &BridgeChannels,
    session_id: SessionId,
    epoch: u64,
) {
    let tab_id = workspace.read_with(cx, |workspace, _| {
        workspace.right_tab().expect("right tab").id
    });
    let scope = RemoteEventScope::new(tab_id, session_id, epoch);
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}
}

/// The connection key a tab captured at its last connect attempt, read
/// from inside a `read_with`/`update` closure (whose `cx` derefs to
/// `&App`).
fn tab_connection_key_in_cx(workspace: &Workspace, _cx: &App, tab_id: TabId) -> ConnectionKey {
    workspace
        .state
        .find_tab(tab_id)
        .and_then(|tab| tab.remote())
        .and_then(|remote| remote.connection_key.as_deref().cloned())
        .expect("tab must hold a captured connection key")
}

/// The key the first manual `connect_with(test_settings(), None)` captures:
/// session ids are allocated from 1, so a fresh tab's first connection is
/// `Ephemeral(SessionId(1))`.
fn manual_connection_key() -> ConnectionKey {
    test_connection_key(SessionId(1))
}

#[gpui_kit::test]
fn edit_small_file_starts_download_to_edits_dir(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let entry = RemoteEntry {
        name: "notes.txt".to_string(),
        path: RemotePath::new("/home/tester/notes.txt"),
        kind: FileKind::File,
        size: Some(2_048),
        permissions: Some(0o644),
        modified_at: Some(Timestamp::from_secs_since_epoch(100)),
        link_target: None,
    };

    let (edits_dir, edit_run_id) = workspace.read_with(&cx, |_workspace, cx| {
        (
            cx.resources().app_paths.edits_dir.as_str().to_string(),
            cx.resources().edit_run_id.clone(),
        )
    });

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit(entry.path.clone(), entry.size, entry.modified_at, cx);
    });

    // A single Downloading session is registered, temp path landing under
    // <edits_dir>/<run-id>/<session-id>/<filename>.
    let expected_temp = workspace.read_with(&cx, |workspace, cx| {
        assert!(
            workspace.modal_inputs.large_edit_confirm.is_none(),
            "a small file must not raise the large-file confirmation"
        );
        let store = &cx.resources().edit_sessions;
        let session = store
            .find_active(&manual_connection_key(), &entry.path)
            .expect("small-file edit must register an active session");
        assert_eq!(session.phase, EditPhase::Downloading);
        assert_eq!(session.remote_path, entry.path);
        let expected = format!("{}/{}/{}/notes.txt", edits_dir, edit_run_id, session.id.0);
        assert_eq!(
            session.local_temp_path.as_str(),
            expected,
            "temp path must be <edits_dir>/<run-id>/<id>/<filename>"
        );
        expected
    });

    // The download command targets that temp path.
    let command = channels
        .command_rx
        .try_recv()
        .expect("begin_edit must enqueue a StartTransfer download");
    let AppCommand::StartTransfer(command) = command else {
        panic!("expected StartTransfer for edit download, got {command:?}");
    };
    assert_eq!(command.direction, TransferDirection::Download);
    assert_eq!(
        command.sources,
        vec![TransferEndpoint::Remote(entry.path.clone())]
    );
    assert_eq!(
        command.destination,
        TransferEndpoint::Local(LocalPath::new(expected_temp))
    );
}

#[gpui_kit::test]
fn duplicate_edit_reopens_existing_temp_without_downloading(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    REOPENED_EDIT_PATHS.with(|paths| paths.borrow_mut().clear());
    crate::event_coordinator::set_edit_opener(record_edit_reopen);

    let remote_path = RemotePath::new("/home/tester/notes.txt");
    let (session_id, temp_path) = workspace.update_in(&mut cx, |_workspace, _window, cx| {
        let (session_id, temp_path) = write_edit_temp_fixture(cx, "notes.txt", b"existing edit");
        cx.resources_mut().edit_sessions.register(EditSession {
            remote_snapshot: RemoteSnapshot {
                size: Some(13),
                modified_at: Some(Timestamp::from_secs_since_epoch(100)),
            },
            ..edit_session_fixture(session_id, remote_path.clone(), temp_path.clone())
        });
        (session_id, temp_path)
    });

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit(
            remote_path.clone(),
            Some(13),
            Some(Timestamp::from_secs_since_epoch(100)),
            cx,
        );
    });

    REOPENED_EDIT_PATHS.with(|paths| {
        assert_eq!(
            paths.borrow().as_slice(),
            std::slice::from_ref(&temp_path),
            "a second edit must reopen the existing temp file"
        );
    });
    workspace.read_with(&cx, |workspace, cx| {
        let session = cx
            .resources()
            .edit_sessions
            .find_active(&manual_connection_key(), &remote_path)
            .expect("the existing edit session remains active");
        assert_eq!(session.id, session_id);
        assert_eq!(session.phase, EditPhase::Editing);
        assert!(
            !cx.resources().edit_sessions.session_tab_ids().is_empty(),
            "the existing edit session remains registered"
        );
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("Your copy is open. After saving, click Upload Changes.")
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "reopening an existing edit must not dispatch another download"
    );
}

#[gpui_kit::test]
fn symlink_edit_uploads_through_to_the_resolved_target(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    let link_path = RemotePath::new("/home/tester/latest.txt");
    let target_path = RemotePath::new("/home/tester/releases/2.txt");

    let (session_id, _temp_path) = workspace.update_in(&mut cx, |workspace, _window, cx| {
        let (session_id, temp_path) =
            write_edit_temp_fixture(cx, "2.txt", b"modified through link");
        cx.resources_mut().edit_sessions.register(EditSession {
            io_path: target_path.clone(),
            remote_snapshot: RemoteSnapshot {
                size: Some(9),
                modified_at: Some(Timestamp::from_secs_since_epoch(100)),
            },
            ..edit_session_fixture(session_id, link_path.clone(), temp_path.clone())
        });
        let tab = workspace.right_tab_mut().expect("right tab");
        tab.selection.selected_paths = vec![EntryPath::Remote(link_path.clone())];
        workspace.state.focused_slot = PaneSlot::Right;
        cx.refresh_windows();
        (session_id, temp_path)
    });

    // Selecting the link in the pane still maps to its edit session.
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.selected_edit_session(cx),
            Some((session_id, EditPhase::Editing))
        );
    });

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.upload_selected_edit(cx);
    });
    let command = channels
        .command_rx
        .try_recv()
        .expect("upload must check the live remote target");
    let AppCommand::CheckRemoteEditSnapshot(command) = command else {
        panic!("expected CheckRemoteEditSnapshot, got {command:?}");
    };
    assert_eq!(
        command.path, target_path,
        "the authoritative check must stat the file the link points at"
    );
    assert_eq!(
        command.edit_session_id, session_id,
        "the check stays bound to the link's edit session"
    );
}

#[gpui_kit::test]
fn upload_modified_file_is_explicit_and_checks_remote_first(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    cx.run_until_parked();
    let remote_path = RemotePath::new("/home/tester/notes.txt");

    let session_id = workspace.update_in(&mut cx, |workspace, _window, cx| {
        let (session_id, temp_path) = write_edit_temp_fixture(cx, "notes.txt", b"modified locally");
        cx.resources_mut().edit_sessions.register(EditSession {
            remote_snapshot: RemoteSnapshot {
                size: Some(13),
                modified_at: Some(Timestamp::from_secs_since_epoch(100)),
            },
            ..edit_session_fixture(session_id, remote_path.clone(), temp_path)
        });
        let tab = workspace.right_tab_mut().expect("right tab");
        tab.selection.selected_paths = vec![EntryPath::Remote(remote_path.clone())];
        workspace.state.focused_slot = PaneSlot::Right;
        cx.refresh_windows();
        session_id
    });

    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.selected_edit_session(cx),
            Some((session_id, EditPhase::Editing))
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "opening an editable copy must not monitor or upload local saves automatically"
    );

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.upload_selected_edit(cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("explicit upload must request a live remote check");
    let AppCommand::CheckRemoteEditSnapshot(command) = command else {
        panic!("expected CheckRemoteEditSnapshot, got {command:?}");
    };
    assert_eq!(command.edit_session_id, session_id);
    assert_eq!(command.path, remote_path);
    workspace.read_with(&cx, |_workspace, cx| {
        let session = cx
            .resources()
            .edit_sessions
            .session(session_id)
            .expect("edit session remains live");
        assert_eq!(session.phase, EditPhase::CheckingRemote);
        assert_eq!(session.pending_check_id, Some(command.check_id));
        assert!(session.checking_local_mtime.is_some());
    });
}

#[gpui_kit::test]
fn edit_metadata_failure_preserves_session_and_temp_directory(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    let remote_path = RemotePath::new("/home/tester/notes.txt");
    let temp_dir = unique_temp_dir("edit-metadata-failure");
    std::fs::create_dir_all(&temp_dir).expect("create edit temp directory");
    let preserved_file = temp_dir.join("notes.txt");
    std::fs::write(&preserved_file, b"important local edits").expect("write local edit");
    let invalid_temp_path = LocalPath::new(format!(
        "{}/unreadable\0notes.txt",
        temp_dir.to_string_lossy()
    ));

    let session_id = workspace.update_in(&mut cx, |workspace, _window, cx| {
        let session_id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            remote_snapshot: RemoteSnapshot {
                size: Some(21),
                modified_at: Some(Timestamp::from_secs_since_epoch(100)),
            },
            ..edit_session_fixture(session_id, remote_path.clone(), invalid_temp_path)
        });
        workspace
            .right_tab_mut()
            .expect("right tab")
            .selection
            .selected_paths = vec![EntryPath::Remote(remote_path)];
        workspace.state.focused_slot = PaneSlot::Right;
        workspace.upload_selected_edit(cx);
        session_id
    });

    workspace.read_with(&cx, |workspace, cx| {
        let session = cx
            .resources()
            .edit_sessions
            .session(session_id)
            .expect("metadata failure keeps the edit session retryable");
        assert_eq!(session.phase, EditPhase::Editing);
        assert!(session.pending_check_id.is_none());
        assert!(session.checking_local_mtime.is_none());
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("Your edited copy couldn’t be read. Check file permissions and try again.")
        );
    });
    assert!(
        preserved_file.exists(),
        "metadata failure must not delete the edit session directory"
    );
    assert!(
        channels.command_rx.try_recv().is_err(),
        "metadata failure must not authorize a remote check or upload"
    );

    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        cx.resources_mut().edit_sessions.remove(session_id);
    });
    std::fs::remove_dir_all(temp_dir).expect("remove edit metadata fixture");
}

#[gpui_kit::test]
fn edit_reaps_orphaned_existing_session_and_retries(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    let remote_path = RemotePath::new("/home/tester/notes.txt");
    let (stale_dir, stale_temp) = write_unique_temp_file("stale-edit", "notes.txt", b"stale");
    let stale_id = workspace.update_in(&mut cx, |_workspace, _window, cx| {
        let id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            tab_id: TabId(999),
            remote_snapshot: RemoteSnapshot {
                size: Some(5),
                modified_at: None,
            },
            ..edit_session_fixture(id, remote_path.clone(), stale_temp)
        });
        id
    });

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit(
            remote_path.clone(),
            Some(2_048),
            Some(Timestamp::from_secs_since_epoch(100)),
            cx,
        );
    });

    workspace.read_with(&cx, |_workspace, cx| {
        assert!(cx.resources().edit_sessions.session(stale_id).is_none());
        let fresh = cx
            .resources()
            .edit_sessions
            .find_active(&manual_connection_key(), &remote_path)
            .expect("orphaned session must be replaced by a fresh download");
        assert_ne!(fresh.id, stale_id);
        assert_eq!(fresh.phase, EditPhase::Downloading);
    });
    assert!(
        matches!(
            channels.command_rx.try_recv(),
            Ok(AppCommand::StartTransfer(_))
        ),
        "re-editing after a stale session must dispatch a fresh download"
    );
    assert!(
        !stale_dir.exists(),
        "reaping the stale session must remove its temp directory"
    );
}

#[gpui_kit::test]
fn edit_large_file_requires_confirmation_first(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let entry = RemoteEntry {
        name: "huge.bin".to_string(),
        path: RemotePath::new("/home/tester/huge.bin"),
        kind: FileKind::File,
        size: Some(200 * 1024 * 1024), // > 100 MiB threshold
        permissions: Some(0o644),
        modified_at: Some(Timestamp::from_secs_since_epoch(200)),
        link_target: None,
    };

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit(entry.path.clone(), entry.size, entry.modified_at, cx);
    });

    // A large file arms the confirmation and does not download or register
    // a session yet.
    workspace.read_with(&cx, |workspace, cx| {
        let pending = workspace
            .modal_inputs
            .large_edit_confirm
            .as_ref()
            .expect("large file must arm the confirmation");
        assert_eq!(pending.remote_path, entry.path);
        assert_eq!(pending.size, entry.size);
        assert!(
            cx.resources()
                .edit_sessions
                .find_active(&manual_connection_key(), &entry.path)
                .is_none(),
            "no session may be registered before the user confirms"
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "no StartTransfer may be sent before the user confirms"
    );
}

#[gpui_kit::test]
fn closing_tab_clears_its_large_edit_confirmation(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit(
            RemotePath::new("/home/tester/huge.bin"),
            Some(200 * 1024 * 1024),
            Some(Timestamp::from_secs_since_epoch(200)),
            cx,
        );
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.close_tab_by_id(DEFAULT_REMOTE_TAB_ID, window, cx);
    });

    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.modal_inputs.large_edit_confirm.is_none(),
            "closing the owning tab must dismiss its large-file confirmation"
        );
    });
}

#[gpui_kit::test]
fn closing_another_tab_preserves_large_edit_confirmation(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit(
            RemotePath::new("/home/tester/huge.bin"),
            Some(200 * 1024 * 1024),
            Some(Timestamp::from_secs_since_epoch(200)),
            cx,
        );
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_new_tab(window, cx);
        let new_tab_id = workspace.left_tab().expect("new tab").id;
        workspace.close_tab_by_id(new_tab_id, window, cx);
    });

    workspace.read_with(&cx, |workspace, _| {
        let pending = workspace
            .modal_inputs
            .large_edit_confirm
            .as_ref()
            .expect("closing another tab must preserve the confirmation");
        assert_eq!(pending.tab_id, DEFAULT_REMOTE_TAB_ID);
    });
}

#[gpui_kit::test]
fn confirm_large_edit_starts_download(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let entry = RemoteEntry {
        name: "huge.bin".to_string(),
        path: RemotePath::new("/home/tester/huge.bin"),
        kind: FileKind::File,
        size: Some(200 * 1024 * 1024), // > 100 MiB threshold
        permissions: Some(0o644),
        modified_at: Some(Timestamp::from_secs_since_epoch(200)),
        link_target: None,
    };

    // Arm the large-file confirmation.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit(entry.path.clone(), entry.size, entry.modified_at, cx);
    });
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.modal_inputs.large_edit_confirm.is_some(),
            "large file must arm the confirmation"
        );
    });

    // Confirming the large-file edit clears the pending state and starts the
    // download.
    workspace.update(&mut cx, |workspace, cx| {
        workspace.confirm_large_edit(cx);
    });

    let expected_temp = workspace.read_with(&cx, |workspace, cx| {
        assert!(
            workspace.modal_inputs.large_edit_confirm.is_none(),
            "confirming must clear the pending large-file edit"
        );
        let store = &cx.resources().edit_sessions;
        let session = store
            .find_active(&manual_connection_key(), &entry.path)
            .expect("confirm must register an active download session");
        assert_eq!(session.phase, EditPhase::Downloading);
        session.local_temp_path.clone()
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("confirm_large_edit must enqueue a StartTransfer download");
    let AppCommand::StartTransfer(command) = command else {
        panic!("expected StartTransfer for edit download, got {command:?}");
    };
    assert_eq!(command.direction, TransferDirection::Download);
    assert_eq!(
        command.sources,
        vec![TransferEndpoint::Remote(entry.path.clone())]
    );
    assert_eq!(command.destination, TransferEndpoint::Local(expected_temp));
}

#[gpui_kit::test]
fn confirm_large_edit_uses_refreshed_epoch_after_reconnect(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels); // Connected at epoch 1

    let entry = RemoteEntry {
        name: "huge.bin".to_string(),
        path: RemotePath::new("/home/tester/huge.bin"),
        kind: FileKind::File,
        size: Some(200 * 1024 * 1024),
        permissions: Some(0o644),
        modified_at: Some(Timestamp::from_secs_since_epoch(200)),
        link_target: None,
    };

    // Arm the large-file confirmation while at epoch 1.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit(entry.path.clone(), entry.size, entry.modified_at, cx);
    });
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.modal_inputs.large_edit_confirm.is_some());
    });

    // While the modal is up, the tab reconnects → epoch bumps to 2. Complete
    // the handshake so the tab is Connected again (a reconnect in flight
    // would correctly defer the edit; here we test the refreshed-epoch
    // dispatch once reconnected).
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    let reconnect_scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(2), 2);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                reconnect_scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}
    let live_epoch = workspace.read_with(&cx, |workspace, _| {
        workspace
            .state
            .find_tab(DEFAULT_REMOTE_TAB_ID)
            .expect("tab exists")
            .session_epoch
    });
    assert_eq!(live_epoch, 2, "reconnect must bump the tab epoch");

    // Confirming must dispatch the download with the REFRESHED epoch, not the
    // stale epoch 1 captured when the modal opened (which the runtime would
    // silently drop, stranding the session in Downloading).
    workspace.update(&mut cx, |workspace, cx| {
        workspace.confirm_large_edit(cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("confirm_large_edit must enqueue a StartTransfer download");
    let AppCommand::StartTransfer(command) = command else {
        panic!("expected StartTransfer for edit download, got {command:?}");
    };
    assert_eq!(
        command.session_epoch, live_epoch,
        "download must carry the refreshed epoch, not the stale captured one"
    );
}

#[gpui_kit::test]
fn open_remote_file_starts_edit(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let file_path = RemotePath::new("/home/tester/notes.txt");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.right_tab_mut().expect("right tab");
        tab.remote_mut().expect("remote").pane.entries = vec![RemoteEntry {
            name: "notes.txt".to_string(),
            path: file_path.clone(),
            kind: FileKind::File,
            size: Some(2_048),
            permissions: Some(0o644),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
            link_target: None,
        }];
        tab.selection.selected_paths = vec![EntryPath::Remote(file_path.clone())];
        // Opening a remote file (Enter, double-click or the pane context menu)
        // resolves through the focused pane's selection.
        workspace.focus_pane(PaneSlot::Right, window, cx);
        workspace.open_selected_entry(window, cx);
    });

    // A small remote file goes straight to a Downloading edit session (no
    // large-file confirmation).
    workspace.read_with(&cx, |workspace, cx| {
        assert!(
            workspace.modal_inputs.large_edit_confirm.is_none(),
            "a small file must not raise the large-file confirmation"
        );
        let session = cx
            .resources()
            .edit_sessions
            .find_active(&manual_connection_key(), &file_path)
            .expect("opening a remote file registers an edit session");
        assert_eq!(session.phase, EditPhase::Downloading);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("opening a remote file must enqueue a StartTransfer download");
    let AppCommand::StartTransfer(command) = command else {
        panic!("expected StartTransfer for edit download, got {command:?}");
    };
    assert_eq!(command.direction, TransferDirection::Download);
    assert_eq!(command.sources, vec![TransferEndpoint::Remote(file_path)]);
}

#[gpui_kit::test]
fn open_remote_directory_navigates_instead_of_editing(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let dir_path = RemotePath::new("/home/tester/project");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.right_tab_mut().expect("right tab");
        tab.remote_mut().expect("remote").pane.entries = vec![RemoteEntry {
            name: "project".to_string(),
            path: dir_path.clone(),
            kind: FileKind::Directory,
            size: None,
            permissions: Some(0o755),
            modified_at: None,
            link_target: None,
        }];
        tab.selection.selected_paths = vec![EntryPath::Remote(dir_path.clone())];
        workspace.focus_pane(PaneSlot::Right, window, cx);
        workspace.open_selected_entry(window, cx);
    });

    // A directory is not editable: it navigates instead of arming an edit.
    workspace.read_with(&cx, |workspace, cx| {
        assert!(
            workspace.modal_inputs.large_edit_confirm.is_none(),
            "a directory must not arm any edit confirmation"
        );
        assert!(
            cx.resources()
                .edit_sessions
                .find_active(&manual_connection_key(), &dir_path)
                .is_none(),
            "opening a directory must not register an edit session"
        );
        let tab = workspace.right_tab().expect("right tab");
        assert_eq!(
            tab.remote().expect("remote").pane.path.as_ref(),
            Some(&dir_path),
            "opening a directory navigates into it"
        );
    });
    let command = channels
        .command_rx
        .try_recv()
        .expect("navigation must ask the runtime for the directory");
    assert!(
        !matches!(command, AppCommand::StartTransfer(_)),
        "a directory must not start an edit download, got {command:?}"
    );
}

#[gpui_kit::test]
fn settings_external_editor_typing_persists_and_round_trips(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    // Open Settings → Editor and focus the external-editor field, then type
    // a value through the real key handler the GUI routes to.
    cx.dispatch_action(OpenSettings);
    let config_path = workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.settings.section = SettingsSection::Editor;
        cx.notify();
        workspace.focus_external_editor(window, cx);
        cx.resources().app_paths.config_file.clone()
    });

    cx.simulate_keystrokes("v i m");

    // Committed to the in-memory config on every keystroke.
    workspace.read_with(&cx, |_workspace, cx| {
        assert_eq!(
            cx.resources().config.config().external_editor.as_deref(),
            Some("vim"),
            "typing must commit the external editor to config"
        );
    });

    // And persisted to config.json (round-trips through a fresh store).
    let reloaded = macsftp_storage::ConfigStore::open(config_path.clone())
        .expect("config.json must be readable after commit");
    assert_eq!(
        reloaded.config().external_editor.as_deref(),
        Some("vim"),
        "external editor must persist to disk"
    );

    // Clearing the field (empty → None) removes the override and round-trips.
    cx.simulate_keystrokes("cmd-a backspace");
    workspace.read_with(&cx, |_workspace, cx| {
        assert_eq!(
            cx.resources().config.config().external_editor,
            None,
            "an empty value clears the override"
        );
    });
    let reloaded = macsftp_storage::ConfigStore::open(config_path)
        .expect("config.json must be readable after clearing");
    assert_eq!(
        reloaded.config().external_editor,
        None,
        "cleared override must persist to disk"
    );
}

#[gpui_kit::test]
fn component_input_keeps_unicode_and_focus_across_redraws(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.dispatch_action(OpenSettings);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.settings.section = SettingsSection::Editor;
        cx.notify();
        workspace.focus_external_editor(window, cx);
    });
    cx.simulate_input("编辑器");
    workspace.update(&mut cx, |_workspace, cx| cx.notify());
    cx.simulate_input(" app");
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.settings.external_editor_input.read(cx).value(),
            "编辑器 app"
        );
        assert_eq!(
            cx.resources().config.config().external_editor.as_deref(),
            Some("编辑器 app")
        );
    });
    cx.simulate_keystrokes("cmd-a");
    cx.simulate_input("vim");
    workspace.read_with(&cx, |_workspace, cx| {
        assert_eq!(
            cx.resources().config.config().external_editor.as_deref(),
            Some("vim")
        );
    });
    cx.simulate_keystrokes("escape");
    workspace.read_with(&cx, |workspace, _cx| {
        assert_eq!(
            workspace.surface,
            WorkspaceSurface::Files,
            "Escape must leave Settings when the input has focus"
        );
    });
}

/// Register a `RemoteConflict` edit session directly in the store and return
/// its id, so the conflict-resolution tests can drive
/// `resolve_edit_conflict` without replaying a full download cycle.
fn register_conflict_session(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
    remote_path: RemotePath,
    temp_path: LocalPath,
) -> EditSessionId {
    workspace.update(cx, |workspace, cx| {
        let (session_epoch, profile_id, connection_key) =
            if let Some(tab) = workspace.state.find_tab_mut(DEFAULT_REMOTE_TAB_ID) {
                if let Some((epoch, key)) = crate::workspace::helpers::connected_edit_session(tab) {
                    let profile_id = tab
                        .remote()
                        .and_then(|remote| remote.profile_id)
                        .unwrap_or(ProfileId(0));
                    (epoch, profile_id, key)
                } else {
                    let key = manual_connection_key();
                    tab.begin_connect(SessionId(1));
                    tab.complete_connect(SessionId(1), Timestamp::from_secs_since_epoch(100));
                    if let Some(remote) = tab.remote_mut() {
                        remote.connection_key = Some(Box::new(key.clone()));
                    }
                    (tab.session_epoch, ProfileId(0), key)
                }
            } else {
                (1, ProfileId(0), manual_connection_key())
            };
        let id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            phase: EditPhase::RemoteConflict,
            session_epoch,
            profile_id,
            connection_key,
            remote_snapshot: RemoteSnapshot {
                size: Some(10),
                modified_at: Some(Timestamp::from_secs_since_epoch(100)),
            },
            ..edit_session_fixture(id, remote_path, temp_path)
        });
        id
    })
}

#[gpui_kit::test]
fn resolve_conflict_overwrite_uploads(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    let remote_path = RemotePath::new("/home/tester/edit.txt");
    let temp_path = LocalPath::new("/tmp/edits/1/edit.txt");
    let id = register_conflict_session(&workspace, &mut cx, remote_path.clone(), temp_path.clone());
    while channels.command_rx.try_recv().is_ok() {}

    workspace.update(&mut cx, |workspace, cx| {
        workspace.resolve_edit_conflict(id, ConflictChoice::Overwrite, cx);
    });

    workspace.read_with(&cx, |_workspace, cx| {
        let session = cx
            .resources()
            .edit_sessions
            .session(id)
            .expect("session survives an overwrite");
        assert_eq!(session.phase, EditPhase::UploadingBack);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("overwrite must enqueue a StartTransfer upload");
    let AppCommand::StartTransfer(command) = command else {
        panic!("expected StartTransfer for upload, got {command:?}");
    };
    assert_eq!(command.direction, TransferDirection::Upload);
    assert_eq!(
        command.sources,
        vec![TransferEndpoint::Local(temp_path.clone())]
    );
    assert_eq!(
        command.destination,
        TransferEndpoint::Remote(remote_path.clone())
    );
}

#[gpui_kit::test]
fn full_command_channel_restores_conflict_and_surfaces_upload_failure(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    let id = register_conflict_session(
        &workspace,
        &mut cx,
        RemotePath::new("/home/tester/edit.txt"),
        LocalPath::new("/tmp/macsftp-conflict-dispatch/edit.txt"),
    );
    while channels.command_rx.try_recv().is_ok() {}
    fill_command_channel(&channels);

    workspace.update(&mut cx, |workspace, cx| {
        workspace.resolve_edit_conflict(id, ConflictChoice::Overwrite, cx);
    });

    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            cx.resources()
                .edit_sessions
                .session(id)
                .map(|session| session.phase.clone()),
            Some(EditPhase::RemoteConflict),
            "an upload that never entered the channel must restore the conflict"
        );
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("The upload couldn’t start. Try again.")
        );
    });
}

#[gpui_kit::test]
fn resolve_conflict_double_overwrite_dispatches_once(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    let remote_path = RemotePath::new("/home/tester/edit.txt");
    let temp_path = LocalPath::new("/tmp/edits/1/edit.txt");
    let id = register_conflict_session(&workspace, &mut cx, remote_path, temp_path);
    while channels.command_rx.try_recv().is_ok() {}

    // Two clicks before the modal is torn down. The phase guard must make the
    // second a no-op (the first moved the session out of RemoteConflict), so
    // only ONE upload command is dispatched.
    workspace.update(&mut cx, |workspace, cx| {
        workspace.resolve_edit_conflict(id, ConflictChoice::Overwrite, cx);
        workspace.resolve_edit_conflict(id, ConflictChoice::Overwrite, cx);
    });

    assert!(
        channels.command_rx.try_recv().is_ok(),
        "the first overwrite must dispatch an upload"
    );
    assert!(
        channels.command_rx.try_recv().is_err(),
        "a double-click overwrite must not dispatch a second upload"
    );
}

#[gpui_kit::test]
fn resolve_conflict_later_returns_to_editing(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    let id = register_conflict_session(
        &workspace,
        &mut cx,
        RemotePath::new("/home/tester/edit.txt"),
        LocalPath::new("/tmp/edits/1/edit.txt"),
    );
    while channels.command_rx.try_recv().is_ok() {}

    workspace.update(&mut cx, |workspace, cx| {
        workspace.resolve_edit_conflict(id, ConflictChoice::Later, cx);
    });

    workspace.read_with(&cx, |_workspace, cx| {
        let session = cx
            .resources()
            .edit_sessions
            .session(id)
            .expect("session survives a Later choice");
        assert_eq!(session.phase, EditPhase::Editing);
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "Later must not enqueue any command"
    );
}

#[gpui_kit::test]
fn resolve_conflict_discard_local_redownloads(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    let remote_path = RemotePath::new("/home/tester/edit.txt");
    let id = register_conflict_session(
        &workspace,
        &mut cx,
        remote_path.clone(),
        LocalPath::new("/tmp/edits/1/edit.txt"),
    );
    while channels.command_rx.try_recv().is_ok() {}

    workspace.update(&mut cx, |workspace, cx| {
        workspace.resolve_edit_conflict(id, ConflictChoice::DiscardLocal, cx);
    });

    // The conflicted session is gone; a fresh Downloading session replaces it.
    workspace.read_with(&cx, |_workspace, cx| {
        let store = &cx.resources().edit_sessions;
        assert!(
            store.session(id).is_none(),
            "discarding must remove the conflicted session"
        );
        let fresh = store
            .find_active(&manual_connection_key(), &remote_path)
            .expect("discard must re-register a fresh session");
        assert_eq!(fresh.phase, EditPhase::Downloading);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("discard must enqueue a StartTransfer download");
    let AppCommand::StartTransfer(command) = command else {
        panic!("expected StartTransfer for re-download, got {command:?}");
    };
    assert_eq!(command.direction, TransferDirection::Download);
    assert_eq!(
        command.sources,
        vec![TransferEndpoint::Remote(remote_path.clone())]
    );
}

#[gpui_kit::test]
fn edit_dedup_follows_captured_connection_key_not_profile_id(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let remote_path = RemotePath::new("/srv/config.json");
    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        // A live edit session opened through a DIFFERENT physical
        // connection (another manual connection to another server) that
        // happens to carry the same ProfileId(0) placeholder.
        let id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            tab_id: TabId(99),
            connection_key: test_connection_key(SessionId(7)),
            ..edit_session_fixture(
                id,
                remote_path.clone(),
                LocalPath::new("/tmp/edits/other/config.json"),
            )
        });
    });
    while channels.command_rx.try_recv().is_ok() {}

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit(
            remote_path.clone(),
            Some(2_048),
            Some(Timestamp::from_secs_since_epoch(100)),
            cx,
        );
    });

    // The foreign-connection session must not be reopened or block the
    // edit; this connection downloads its own temp copy instead.
    workspace.read_with(&cx, |_workspace, cx| {
        let store = &cx.resources().edit_sessions;
        assert_eq!(store.editing_sessions_for_tab(TabId(99)).count(), 1);
        assert_eq!(
            store
                .editing_sessions_for_tab(TabId(99))
                .next()
                .map(|s| s.connection_key.clone()),
            Some(test_connection_key(SessionId(7))),
            "the foreign session must be untouched"
        );
        let fresh = store
            .find_active(&manual_connection_key(), &remote_path)
            .expect("this connection must start its own edit session")
            .id;
        assert_ne!(
            fresh,
            EditSessionId(1),
            "the edit must not reuse the foreign session"
        );
        assert_eq!(
            store.session(EditSessionId(1)).map(|s| s.phase.clone()),
            Some(EditPhase::Editing)
        );
    });
    assert!(
        matches!(
            channels.command_rx.try_recv(),
            Ok(AppCommand::StartTransfer(_))
        ),
        "a different connection must dispatch a fresh download despite ProfileId(0)"
    );
}

#[gpui_kit::test]
fn saved_profile_host_change_does_not_hit_old_connections_edit(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    // Connect through a saved profile (auth fingerprint → Saved identity).
    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        let profile_settings = ConnectionSettings {
            host: "old.example.com".into(),
            port: 22,
            username: "alex".into(),
            auth: AuthCredential::Password {
                password: "profile-pass".into(),
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };
        save_settings_fixture(cx, ProfileId(1), "Prod", &profile_settings);
    });
    connect_and_drain_with(
        &workspace,
        &mut cx,
        &channels,
        ConnectionSettings {
            host: "old.example.com".into(),
            port: 22,
            username: "alex".into(),
            auth: AuthCredential::Password {
                password: "profile-pass".into(),
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        },
        Some(ProfileId(1)),
    );

    // A live edit from the old-host connection.
    let remote_path = RemotePath::new("/srv/config.json");
    let old_key = workspace.update(&mut cx, |workspace, cx| {
        let key = tab_connection_key_in_cx(workspace, cx, DEFAULT_REMOTE_TAB_ID);
        assert!(
            matches!(key.identity, ConnectionPoolIdentity::Saved(_)),
            "a saved-profile connection must capture a Saved identity"
        );
        let id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            profile_id: ProfileId(1),
            connection_key: key.clone(),
            ..edit_session_fixture(
                id,
                remote_path.clone(),
                LocalPath::new("/tmp/edits/old/config.json"),
            )
        });
        key
    });
    while channels.command_rx.try_recv().is_ok() {}

    // The profile is re-pointed at another host mid-life; the tab then
    // reconnects with the same profile id.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let updated_profile_settings = ConnectionSettings {
            host: "new.example.com".into(),
            port: 22,
            username: "alex".into(),
            auth: AuthCredential::Password {
                password: "profile-pass".into(),
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };
        save_settings_fixture(cx, ProfileId(1), "Prod", &updated_profile_settings);
        connect_right_with(
            workspace,
            ConnectionSettings {
                host: "new.example.com".into(),
                port: 22,
                username: "alex".into(),
                auth: AuthCredential::Password {
                    password: "profile-pass".into(),
                },
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
            Some(ProfileId(1)),
            window,
            cx,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}
    complete_connect(&workspace, &mut cx, &channels, SessionId(2), 2);

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit(
            remote_path.clone(),
            Some(2_048),
            Some(Timestamp::from_secs_since_epoch(100)),
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, cx| {
        let store = &cx.resources().edit_sessions;
        let reconnected = store
            .find_active(
                &tab_connection_key_in_cx(workspace, cx, DEFAULT_REMOTE_TAB_ID),
                &remote_path,
            )
            .expect("the reconnected tab must open a fresh edit");
        assert_eq!(reconnected.phase, EditPhase::Downloading);
        assert_ne!(
            reconnected.connection_key, old_key,
            "the old connection's key must not match after the host change"
        );
    });
}

#[gpui_kit::test]
fn reconnect_same_target_reuses_edit_session_for_upload(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let settings = test_settings();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        save_settings_fixture(cx, ProfileId(1), "Prod", &settings);
        connect_right_with(workspace, settings.clone(), Some(ProfileId(1)), window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}
    complete_connect(&workspace, &mut cx, &channels, SessionId(1), 1);

    let remote_path = RemotePath::new("/home/tester/notes.txt");
    let temp_path = LocalPath::new("/tmp/edits/notes.txt");
    std::fs::create_dir_all(std::path::Path::new(temp_path.as_str()).parent().unwrap()).unwrap();
    std::fs::write(temp_path.as_str(), b"edited").unwrap();
    let id = register_conflict_session(&workspace, &mut cx, remote_path.clone(), temp_path.clone());
    let expected_key = workspace.read_with(&cx, |workspace, cx| {
        tab_connection_key_in_cx(workspace, cx, DEFAULT_REMOTE_TAB_ID)
    });
    while channels.command_rx.try_recv().is_ok() {}

    // Reconnect without changing host/user/auth: the epoch bumps and the
    // saved profile's captured ConnectionKey is identical.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, settings.clone(), Some(ProfileId(1)), window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}
    complete_connect(&workspace, &mut cx, &channels, SessionId(2), 2);

    workspace.update(&mut cx, |workspace, cx| {
        assert!(workspace.owns_tab(TabId(1)));
        let found = cx
            .resources()
            .edit_sessions
            .find_active(&expected_key, &remote_path)
            .expect("same-target reconnect must keep the session findable");
        assert_eq!(found.id, id, "session survives the reconnect");
        assert_eq!(
            found.phase,
            EditPhase::RemoteConflict,
            "the conflict is preserved verbatim across the reconnect"
        );

        // The explicit upload path still works off the preserved session:
        // resolve as overwrite and expect an upload command carrying the
        // REFRESHED epoch.
        workspace.resolve_edit_conflict(id, ConflictChoice::Overwrite, cx);
    });
    let command = channels
        .command_rx
        .try_recv()
        .expect("overwrite must enqueue a StartTransfer upload");
    let AppCommand::StartTransfer(command) = command else {
        panic!("expected StartTransfer for upload, got {command:?}");
    };
    assert_eq!(command.direction, TransferDirection::Upload);
    assert_eq!(command.session_epoch, 2, "upload must carry the new epoch");
    assert_eq!(
        command.profile_id,
        ProfileId(1),
        "transfer routing keeps the saved ProfileId"
    );
    assert_eq!(
        command.destination,
        TransferEndpoint::Remote(remote_path.clone())
    );
}

#[gpui_kit::test]
fn resolve_edit_conflict_and_compare_refuse_wrong_server_connection(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let server_a = test_settings();
    let mut server_b = test_settings();
    server_b.host = "other.example.com".into();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        save_settings_fixture(cx, ProfileId(1), "Server A", &server_a);
        save_settings_fixture(cx, ProfileId(2), "Server B", &server_b);
        connect_right_with(workspace, server_a.clone(), Some(ProfileId(1)), window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}
    complete_connect(&workspace, &mut cx, &channels, SessionId(1), 1);

    let remote_path = RemotePath::new("/home/tester/config.toml");
    let temp_path = LocalPath::new("/tmp/edits/cross-server-config.toml");
    let id = register_conflict_session(&workspace, &mut cx, remote_path, temp_path);

    // Switch the same tab to Server B.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, server_b.clone(), Some(ProfileId(2)), window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}
    complete_connect(&workspace, &mut cx, &channels, SessionId(2), 2);

    workspace.update(&mut cx, |workspace, cx| {
        let session = cx
            .resources()
            .edit_sessions
            .session(id)
            .expect("session survives cross-server switch");
        assert_eq!(
            session.session_epoch, 1,
            "session on Server A must not inherit Server B's session epoch"
        );

        workspace.resolve_edit_conflict(id, ConflictChoice::Overwrite, cx);
        assert_eq!(
            cx.resources()
                .edit_sessions
                .session(id)
                .map(|s| s.phase.clone()),
            Some(EditPhase::RemoteConflict),
            "Overwrite against Server B must be refused"
        );
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("Reconnect to the original server before uploading your changes.")
        );

        workspace.resolve_edit_conflict(id, ConflictChoice::DiscardLocal, cx);
        assert_eq!(
            cx.resources()
                .edit_sessions
                .session(id)
                .map(|s| s.phase.clone()),
            Some(EditPhase::RemoteConflict),
            "DiscardLocal against Server B must be refused"
        );

        workspace.compare_edit_conflict(id, cx);
        assert!(
            !workspace.modal_inputs.conflict_compare_loading,
            "Compare against Server B must not stay stuck loading"
        );
        assert!(
            workspace.modal_inputs.conflict_compare_error.is_some(),
            "Compare against Server B must surface an error"
        );
    });

    while let Ok(command) = channels.command_rx.try_recv() {
        assert!(
            !matches!(command, AppCommand::StartTransfer(_)),
            "no transfer may be dispatched against Server B: {command:?}"
        );
    }
}

#[gpui_kit::test]
fn older_directory_result_does_not_replace_a_newer_requested_path(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(TabId(1), SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope.clone(),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    let _ = channels.command_rx.try_recv();

    let older_path = RemotePath::new("/home/tester/older");
    let newer_path = RemotePath::new("/home/tester/newer");
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.request_remote_directory(DEFAULT_REMOTE_TAB_ID, older_path.clone(), cx);
        workspace.request_remote_directory(DEFAULT_REMOTE_TAB_ID, newer_path.clone(), cx);
    });
    let _ = channels.command_rx.try_recv();
    let _ = channels.command_rx.try_recv();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteDirLoaded(RemoteScoped::new(
                scope.clone(),
                RemoteDirSnapshot {
                    path: older_path,
                    entries: vec![RemoteEntry {
                        name: "stale.txt".to_string(),
                        path: RemotePath::new("/home/tester/older/stale.txt"),
                        kind: FileKind::File,
                        size: Some(1),
                        permissions: Some(0o644),
                        modified_at: None,
                        link_target: None,
                    }],
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        let remote = tab.remote().expect("remote");
        assert_eq!(remote.pane.path.as_ref(), Some(&newer_path));
        assert!(
            remote.pane.entries.is_empty(),
            "stale listing must be ignored"
        );
        assert!(remote.pane.is_refreshing, "newer request is still loading");
    });
}

#[gpui_kit::test]
fn current_directory_failure_shows_recoverable_pane_error(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope.clone(),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    let _ = channels.command_rx.try_recv();

    let missing_path = RemotePath::new("/home/tester/missing");
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.request_remote_directory(DEFAULT_REMOTE_TAB_ID, missing_path.clone(), cx);
    });
    let _ = channels.command_rx.try_recv();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteOperationFailed(RemoteScoped::new(
                scope,
                RemoteOperationFailure {
                    operation: "Read remote directory".to_string(),
                    path: Some(missing_path.clone()),
                    error: UserFacingError::new(
                        ErrorCode::NotFound,
                        "The server folder wasn’t found.",
                        "This folder no longer exists. Go up one level or refresh.",
                    )
                    .with_retryable(true),
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        let remote = tab.remote().expect("remote");
        assert_eq!(remote.pane.path.as_ref(), Some(&missing_path));
        assert!(!remote.pane.is_refreshing);
        assert_eq!(
            remote.pane.error.as_ref().map(|error| error.code),
            Some(ErrorCode::NotFound)
        );
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.state.focused_slot = PaneSlot::Right;
        workspace.refresh_focused_pane(window, cx);
    });
    assert!(matches!(
        channels.command_rx.try_recv(),
        Ok(AppCommand::ReadRemoteDir { tab_id, path })
            if tab_id == DEFAULT_REMOTE_TAB_ID && path == missing_path
    ));
    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        let remote = tab.remote().expect("remote");
        assert!(remote.pane.is_refreshing);
        assert!(remote.pane.error.is_none(), "retry clears the pane error");
    });
}

#[gpui_kit::test]
fn remote_listing_applies_the_tab_sort(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope.clone(),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    let _ = channels.command_rx.try_recv();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteDirLoaded(RemoteScoped::new(
                scope,
                RemoteDirSnapshot {
                    path: RemotePath::new(TEST_REMOTE_ROOT),
                    entries: vec![
                        RemoteEntry {
                            name: "zeta.txt".to_string(),
                            path: RemotePath::new("/home/tester/zeta.txt"),
                            kind: FileKind::File,
                            size: Some(1),
                            permissions: Some(0o644),
                            modified_at: None,
                            link_target: None,
                        },
                        RemoteEntry {
                            name: "alpha-dir".to_string(),
                            path: RemotePath::new("/home/tester/alpha-dir"),
                            kind: FileKind::Directory,
                            size: None,
                            permissions: Some(0o755),
                            modified_at: None,
                            link_target: None,
                        },
                        RemoteEntry {
                            name: "alpha.txt".to_string(),
                            path: RemotePath::new("/home/tester/alpha.txt"),
                            kind: FileKind::File,
                            size: Some(1),
                            permissions: Some(0o644),
                            modified_at: None,
                            link_target: None,
                        },
                    ],
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        let names: Vec<&str> = tab
            .remote()
            .expect("remote")
            .pane
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["alpha-dir", "alpha.txt", "zeta.txt"]);
    });
}

/// Connect the workspace and land its tab on `TEST_REMOTE_ROOT` so a
/// subsequent `RemoteDirLoaded` for that path is accepted. Returns the
/// remote scope for building further events.
fn connect_and_land_on_root(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
    channels: &BridgeChannels,
) -> RemoteEventScope {
    let tab_id = workspace.update_in(cx, |workspace, window, cx| {
        let tab_id = workspace.right_tab().expect("right tab").id;
        workspace.connect_tab_with(tab_id, test_settings(), None, window, cx);
        tab_id
    });
    let _ = channels.command_rx.try_recv();
    let scope = RemoteEventScope::new(tab_id, SessionId(1), 1);
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope.clone(),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    let _ = channels.command_rx.try_recv();
    scope
}

/// Register an `Editing` edit session on `TabId(1)` for
/// `/home/tester/doc.txt` with `snapshot` as its remote baseline.
fn seed_editing_session_on_tab1(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
    snapshot: RemoteSnapshot,
) -> EditSessionId {
    workspace.update_in(cx, |_workspace, _window, cx| {
        let id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            profile_id: ProfileId(1),
            remote_snapshot: snapshot,
            ..edit_session_fixture(
                id,
                RemotePath::new("/home/tester/doc.txt"),
                LocalPath::new("/tmp/edits/doc.txt"),
            )
        });
        id
    })
}

fn remote_dir_loaded_with_doc(
    scope: RemoteEventScope,
    size: Option<u64>,
    modified_at: Option<Timestamp>,
) -> WindowEvent {
    WindowEvent::RemoteDirLoaded(RemoteScoped::new(
        scope,
        RemoteDirSnapshot {
            path: RemotePath::new(TEST_REMOTE_ROOT),
            entries: vec![RemoteEntry {
                name: "doc.txt".to_string(),
                path: RemotePath::new("/home/tester/doc.txt"),
                kind: FileKind::File,
                size,
                permissions: Some(0o644),
                modified_at,
                link_target: None,
            }],
        },
    ))
}

fn session_snapshot(
    workspace: &Entity<Workspace>,
    cx: &VisualTestContext,
    id: EditSessionId,
) -> RemoteSnapshot {
    workspace.read_with(cx, |_workspace, cx| {
        cx.resources()
            .edit_sessions
            .session(id)
            .expect("edit session survives refresh")
            .remote_snapshot
    })
}

#[gpui_kit::test]
fn refresh_adopts_listing_when_only_sub_second_mtime_differs(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let scope = connect_and_land_on_root(&workspace, &mut cx, &channels);
    // Session baseline carries a sub-second mtime (as an upload-back rebase
    // could historically leave); the same whole second, same size.
    let sub_second = Timestamp::from_system_time(
        std::time::UNIX_EPOCH
            + std::time::Duration::from_nanos(1_000 * 1_000_000_000 + 837_000_000),
    );
    let baseline = RemoteSnapshot {
        size: Some(20),
        modified_at: Some(sub_second),
    };
    let id = seed_editing_session_on_tab1(&workspace, &mut cx, baseline);

    // The server lists the file at the WHOLE-second mtime, same size — the
    // difference is pure sub-second noise from our own write.
    let listed = RemoteSnapshot {
        size: Some(20),
        modified_at: Some(Timestamp::from_secs_since_epoch(1_000)),
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            remote_dir_loaded_with_doc(scope, listed.size, listed.modified_at),
            window,
            cx,
        );
    });

    let after = session_snapshot(&workspace, &cx, id);
    assert_eq!(
        after, listed,
        "the session baseline must adopt the listing's exact values, \
             normalizing away the sub-second drift"
    );
    // The explicit upload check flags a conflict when `listing != baseline`. After
    // adoption the session no longer diverges from the same listing, so the
    // next explicit upload would proceed instead of popping RemoteConflict.
    let diverged = after != listed;
    assert!(
        !diverged,
        "adopted baseline must not diverge from the listing (no false conflict)"
    );
}

#[gpui_kit::test]
fn refresh_preserves_baseline_when_remote_genuinely_changed(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let scope = connect_and_land_on_root(&workspace, &mut cx, &channels);
    let baseline = RemoteSnapshot {
        size: Some(20),
        modified_at: Some(Timestamp::from_secs_since_epoch(1_000)),
    };
    let id = seed_editing_session_on_tab1(&workspace, &mut cx, baseline);

    // The server lists the file at a DIFFERENT whole second — someone else
    // changed it. This must NOT be silently adopted.
    let changed = RemoteSnapshot {
        size: Some(20),
        modified_at: Some(Timestamp::from_secs_since_epoch(2_000)),
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            remote_dir_loaded_with_doc(scope, changed.size, changed.modified_at),
            window,
            cx,
        );
    });

    let after = session_snapshot(&workspace, &cx, id);
    assert_eq!(
        after, baseline,
        "a genuine remote change must not be adopted as the new baseline"
    );
    // The explicit divergence check (baseline != current listing) still
    // fires, so the RemoteConflict path remains reachable.
    assert_ne!(
        after, changed,
        "the preserved baseline still diverges from the changed listing"
    );
    let diverged = after != changed;
    assert!(
        diverged,
        "a genuine remote change must remain detectable as divergence"
    );
}

#[gpui_kit::test]
fn refresh_preserves_baseline_when_size_changed_at_same_second(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let scope = connect_and_land_on_root(&workspace, &mut cx, &channels);
    let baseline = RemoteSnapshot {
        size: Some(20),
        modified_at: Some(Timestamp::from_secs_since_epoch(1_000)),
    };
    let id = seed_editing_session_on_tab1(&workspace, &mut cx, baseline);

    // Same whole second, DIFFERENT size → a real change, not mtime noise.
    let bigger = RemoteSnapshot {
        size: Some(21),
        modified_at: Some(Timestamp::from_secs_since_epoch(1_000)),
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            remote_dir_loaded_with_doc(scope, bigger.size, bigger.modified_at),
            window,
            cx,
        );
    });

    let after = session_snapshot(&workspace, &cx, id);
    assert_eq!(
        after, baseline,
        "a size change at the same second must not be adopted"
    );
}

#[gpui_kit::test]
fn navigate_back_restores_previous_local_path(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, parent) = temp_local_fixture("nav-back");
    let child_dir = fixture.join("child");
    std::fs::create_dir(&child_dir).expect("child dir");
    std::fs::write(child_dir.join("note.txt"), b"hi").expect("child file");
    let child = LocalPath::new(child_dir.to_string_lossy().into_owned());

    workspace.update_in(&mut cx, |workspace, window, cx| {
        // Seed current path without history (same as open_new_tab / refresh).
        set_left_local_path(workspace, parent.clone(), window, cx);
        assert_eq!(
            workspace
                .left_tab()
                .and_then(|tab| tab.local())
                .and_then(|local| local.path.clone())
                .as_ref()
                .map(LocalPath::as_str),
            Some(parent.as_str())
        );

        workspace.navigate_pane_local(child.clone(), HistoryOp::Push, window, cx);
        assert_eq!(
            workspace
                .left_tab()
                .and_then(|tab| tab.local())
                .and_then(|local| local.path.clone())
                .as_ref()
                .map(LocalPath::as_str),
            Some(child.as_str())
        );
        assert!(
            workspace.pane_can_navigate_back(PaneSlot::Left),
            "push must enable back"
        );
        assert!(
            !workspace.pane_can_navigate_forward(PaneSlot::Left),
            "push clears forward"
        );

        workspace.navigate_pane_local(LocalPath::new(String::new()), HistoryOp::Back, window, cx);
        assert_eq!(
            workspace
                .left_tab()
                .and_then(|tab| tab.local())
                .and_then(|local| local.path.clone())
                .as_ref()
                .map(LocalPath::as_str),
            Some(parent.as_str()),
            "back restores parent"
        );
        assert!(
            workspace.pane_can_navigate_forward(PaneSlot::Left),
            "back enables forward"
        );

        workspace.navigate_pane_local(
            LocalPath::new(String::new()),
            HistoryOp::Forward,
            window,
            cx,
        );
        assert_eq!(
            workspace
                .left_tab()
                .and_then(|tab| tab.local())
                .and_then(|local| local.path.clone())
                .as_ref()
                .map(LocalPath::as_str),
            Some(child.as_str()),
            "forward restores child"
        );
    });

    // Keyboard action path (cmd-[).
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.state.focused_slot = PaneSlot::Left;
        workspace.navigate_pane_local(child.clone(), HistoryOp::Push, window, cx);
    });
    cx.dispatch_action(NavigateBack);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace
                .left_tab()
                .and_then(|tab| tab.local())
                .and_then(|local| local.path.as_ref().map(LocalPath::as_str)),
            Some(parent.as_str()),
            "NavigateBack action restores previous local path"
        );
    });

    // Refresh must not push history.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.state.focused_slot = PaneSlot::Left;
        let back_len_before = workspace.left_tab().expect("tab").nav.back.len();
        workspace.refresh_focused_pane(window, cx);
        let back_len_after = workspace.left_tab().expect("tab").nav.back.len();
        assert_eq!(
            back_len_before, back_len_after,
            "refresh must not push history"
        );
    });

    // Closing the tab drops its nav state with it (no side table left).
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab_id = workspace.left_tab().expect("tab").id;
        assert!(workspace.state.find_tab(tab_id).is_some());
        workspace.close_tab_by_id(tab_id, window, cx);
        assert!(
            workspace.state.find_tab(tab_id).is_none(),
            "close_tab must remove the tab owning the nav state"
        );
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn go_to_path_navigates_local_with_push_history(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, parent) = temp_local_fixture("go-to-path");
    let child_dir = fixture.join("child");
    std::fs::create_dir(&child_dir).expect("child dir");
    let child = LocalPath::new(child_dir.to_string_lossy().into_owned());

    workspace.update_in(&mut cx, |workspace, window, cx| {
        set_left_local_path(workspace, parent.clone(), window, cx);
        workspace.state.focused_slot = PaneSlot::Left;
        workspace.open_go_to_path(window, cx);
        assert!(workspace.go_to_path.open);
        workspace.go_to_path.input.set_value(child.as_str());
        workspace.submit_go_to_path(window, cx);
        assert!(!workspace.go_to_path.open);
        assert_eq!(
            workspace
                .left_tab()
                .and_then(|tab| tab.local())
                .and_then(|local| local.path.as_ref().map(LocalPath::as_str)),
            Some(child.as_str()),
            "submit_go_to_path must navigate to entered local path"
        );
        assert!(
            workspace.pane_can_navigate_back(PaneSlot::Left),
            "go to path must push history"
        );
    });

    // Missing path stays on current directory and reports an error.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_go_to_path(window, cx);
        workspace
            .go_to_path
            .input
            .set_value(format!("{}/does-not-exist", parent.as_str()));
        workspace.submit_go_to_path(window, cx);
        assert!(
            workspace.go_to_path.open,
            "modal stays open on missing path"
        );
        assert_eq!(
            workspace.go_to_path.error.as_ref().map(|s| s.as_ref()),
            Some("This location wasn’t found.")
        );
        assert_eq!(
            workspace
                .left_tab()
                .and_then(|tab| tab.local())
                .and_then(|local| local.path.as_ref().map(LocalPath::as_str)),
            Some(child.as_str()),
            "failed go to path must not change current path"
        );
    });

    // Esc / CancelActiveModal closes the modal.
    cx.dispatch_action(CancelActiveModal);
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            !workspace.go_to_path.open,
            "CancelActiveModal closes go to path"
        );
    });

    // Action opens the modal again.
    cx.dispatch_action(GoToPath);
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.go_to_path.open, "GoToPath action opens modal");
    });

    // Empty path is rejected.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.go_to_path.input.clear();
        workspace.submit_go_to_path(window, cx);
        assert!(workspace.go_to_path.open);
        assert_eq!(
            workspace.go_to_path.error.as_ref().map(|s| s.as_ref()),
            Some("Enter a full folder path.")
        );
    });

    // A file path is rejected (must be a directory).
    let file_path = fixture.join("note.txt");
    std::fs::write(&file_path, b"x").expect("write file");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_go_to_path(window, cx);
        workspace
            .go_to_path
            .input
            .set_value(file_path.to_string_lossy().as_ref());
        workspace.submit_go_to_path(window, cx);
        assert!(
            workspace.go_to_path.open,
            "modal stays open when target is a file"
        );
        assert_eq!(
            workspace.go_to_path.error.as_ref().map(|s| s.as_ref()),
            Some("This location isn’t a folder.")
        );
        assert_eq!(
            workspace
                .left_tab()
                .and_then(|tab| tab.local())
                .and_then(|local| local.path.as_ref().map(LocalPath::as_str)),
            Some(child.as_str()),
            "file path must not navigate"
        );
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn navigate_clears_type_to_filter_query(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, parent) = temp_local_fixture("nav-clears-filter");
    let child_dir = fixture.join("sub");
    std::fs::create_dir(&child_dir).expect("child");
    std::fs::write(fixture.join("alpha.txt"), b"a").expect("alpha");
    std::fs::write(fixture.join("beta.txt"), b"b").expect("beta");
    let child = LocalPath::new(child_dir.to_string_lossy().into_owned());

    set_local_path_and_wait(&workspace, &mut cx, parent);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.state.focused_slot = PaneSlot::Left;
        workspace.left.filter.query = "alpha".into();
        workspace.left.filter.explicit_focus = true;
        assert_eq!(workspace.entry_count(PaneSlot::Left), 1);
        workspace.navigate_pane_local(child, HistoryOp::Push, window, cx);
        assert!(
            workspace.left.filter.query.is_empty(),
            "navigate must clear filter query"
        );
        assert!(
            !workspace.left.filter.explicit_focus,
            "navigate must clear filter focus"
        );
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn go_to_path_remote_requests_directory_with_push(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope.clone(),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    // TabConnected requests the remote root listing.
    let _ = channels.command_rx.try_recv();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteDirLoaded(RemoteScoped::new(
                scope,
                RemoteDirSnapshot {
                    path: RemotePath::new(TEST_REMOTE_ROOT),
                    entries: vec![],
                },
            )),
            window,
            cx,
        );

        workspace.state.focused_slot = PaneSlot::Right;
        workspace.open_go_to_path(window, cx);
        workspace
            .go_to_path
            .input
            .set_value(format!("{TEST_REMOTE_ROOT}/docs"));
        workspace.submit_go_to_path(window, cx);
        assert!(!workspace.go_to_path.open);
        assert!(
            workspace.pane_can_navigate_back(PaneSlot::Right),
            "remote go to path must push history"
        );
    });

    assert!(matches!(
        channels.command_rx.try_recv(),
        Ok(AppCommand::ReadRemoteDir { tab_id, path })
            if tab_id == DEFAULT_REMOTE_TAB_ID && path.as_str() == format!("{TEST_REMOTE_ROOT}/docs")
    ));
}

#[gpui_kit::test]
fn remote_navigation_and_refresh_keep_the_previous_listing_visible(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope.clone(),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    let _ = channels.command_rx.try_recv();

    let child_path = RemotePath::new("/home/tester/child");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteDirLoaded(RemoteScoped::new(
                scope,
                RemoteDirSnapshot {
                    path: RemotePath::new(TEST_REMOTE_ROOT),
                    entries: vec![RemoteEntry {
                        name: "child".to_string(),
                        path: child_path.clone(),
                        kind: FileKind::Directory,
                        size: None,
                        permissions: Some(0o755),
                        modified_at: None,
                        link_target: None,
                    }],
                },
            )),
            window,
            cx,
        );
        workspace.state.focused_slot = PaneSlot::Right;
        workspace.open_entry_at(PaneSlot::Right, 0, window, cx);
    });
    assert!(matches!(
        channels.command_rx.try_recv(),
        Ok(AppCommand::ReadRemoteDir { tab_id, path })
            if tab_id == DEFAULT_REMOTE_TAB_ID && path == child_path
    ));
    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        let remote = tab.remote().expect("remote");
        assert_eq!(remote.pane.path.as_ref(), Some(&child_path));
        assert_eq!(remote.pane.entries.len(), 1);
        assert!(remote.pane.is_refreshing);
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.go_to_parent_directory(window, cx);
    });
    assert!(matches!(
        channels.command_rx.try_recv(),
        Ok(AppCommand::ReadRemoteDir { tab_id, path })
            if tab_id == DEFAULT_REMOTE_TAB_ID && path == RemotePath::new(TEST_REMOTE_ROOT)
    ));

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.refresh_focused_pane(window, cx);
    });
    assert!(matches!(
        channels.command_rx.try_recv(),
        Ok(AppCommand::ReadRemoteDir { tab_id, path })
            if tab_id == DEFAULT_REMOTE_TAB_ID && path == RemotePath::new(TEST_REMOTE_ROOT)
    ));
}

#[gpui_kit::test]
fn remote_symlink_entry_is_resolved_on_open_instead_of_edited(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let link_path = RemotePath::new("/home/tester/latest");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.right_tab_mut().expect("right tab");
        tab.remote_mut().expect("remote").pane.entries = vec![RemoteEntry {
            name: "latest".to_string(),
            path: link_path.clone(),
            kind: FileKind::Symlink,
            size: Some(12),
            permissions: Some(0o777),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
            link_target: None,
        }];
        tab.selection.selected_paths = vec![EntryPath::Remote(link_path.clone())];
        workspace.focus_pane(PaneSlot::Right, window, cx);
        workspace.open_selected_entry(window, cx);
    });

    assert!(
        matches!(
            channels.command_rx.try_recv(),
            Ok(AppCommand::ResolveRemoteEntry {
                tab_id,
                session_epoch: 1,
                path,
            }) if tab_id == DEFAULT_REMOTE_TAB_ID && path == link_path
        ),
        "a link must be resolved by the actor, not guessed from the listing"
    );
    workspace.read_with(&cx, |_workspace, cx| {
        assert!(
            cx.resources()
                .edit_sessions
                .find_active(&manual_connection_key(), &link_path)
                .is_none(),
            "a link is not edited before its target type is known"
        );
    });
}

#[gpui_kit::test]
fn resolved_remote_directory_link_navigates_by_its_listed_path(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let link_path = RemotePath::new("/home/tester/latest");
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteEntryResolved(RemoteScoped::new(
                scope,
                RemoteEntryResolution {
                    path: link_path.clone(),
                    kind: FileKind::Directory,
                    target: None,
                    size: None,
                    modified_at: None,
                    error: None,
                },
            )),
            window,
            cx,
        );
    });

    assert!(matches!(
        channels.command_rx.try_recv(),
        Ok(AppCommand::ReadRemoteDir { tab_id, path })
            if tab_id == DEFAULT_REMOTE_TAB_ID && path == link_path
    ));
    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        assert_eq!(
            tab.remote().expect("remote").pane.path.as_ref(),
            Some(&link_path)
        );
    });
}

#[gpui_kit::test]
fn resolved_remote_file_link_edits_the_write_through_target(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let link_path = RemotePath::new("/home/tester/latest.txt");
    let target_path = RemotePath::new("/home/tester/releases/2.txt");
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteEntryResolved(RemoteScoped::new(
                scope,
                RemoteEntryResolution {
                    path: link_path.clone(),
                    kind: FileKind::File,
                    target: Some(target_path.clone()),
                    size: Some(2_048),
                    modified_at: Some(Timestamp::from_secs_since_epoch(120)),
                    error: None,
                },
            )),
            window,
            cx,
        );
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("a resolved file link must start an edit download");
    let AppCommand::StartTransfer(command) = command else {
        panic!("expected StartTransfer for edit download, got {command:?}");
    };
    assert_eq!(command.direction, TransferDirection::Download);
    assert_eq!(
        command.sources,
        vec![TransferEndpoint::Remote(target_path.clone())],
        "the download must follow the link, not copy the link itself"
    );
    workspace.read_with(&cx, |_workspace, cx| {
        let session = cx
            .resources()
            .edit_sessions
            .find_active(&manual_connection_key(), &target_path)
            .expect("session is keyed by the write-through path");
        assert_eq!(session.remote_path, link_path, "UI identity stays the link");
        assert_eq!(session.io_path, target_path);
    });
}

#[gpui_kit::test]
fn remote_entry_resolution_is_dropped_when_the_pane_moved_on(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let link_path = RemotePath::new("/home/tester/latest");
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        // The pane has navigated into a different directory since the request.
        workspace
            .right_tab_mut()
            .expect("right tab")
            .remote_mut()
            .expect("remote")
            .pane
            .path = Some(RemotePath::new("/home/tester/archive"));
        workspace.handle_window_event(
            WindowEvent::RemoteEntryResolved(RemoteScoped::new(
                scope,
                RemoteEntryResolution {
                    path: link_path.clone(),
                    kind: FileKind::Directory,
                    target: None,
                    size: None,
                    modified_at: None,
                    error: None,
                },
            )),
            window,
            cx,
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "a resolution for a directory the pane left must not navigate"
    );
    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        assert_eq!(
            tab.remote().expect("remote").pane.path.as_ref(),
            Some(&RemotePath::new("/home/tester/archive")),
            "the newer navigation wins"
        );
    });
}

#[gpui_kit::test]
fn remote_entry_resolution_for_a_non_active_tab_is_ignored(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let second_id = TabId(99);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        // A second, genuinely connected tab in Right that is not active. Both
        // tabs pass the core scope guard, so this exercises the app's
        // visible-active-tab check rather than the stale-event guard.
        let mut second = PaneTabState::new_remote(second_id, "second", false);
        second.session_epoch = 1;
        let remote = second.remote_mut().expect("remote");
        remote.connection = ConnectionState::Connected {
            session_id: SessionId(2),
            session_epoch: 1,
            connected_at: Timestamp::from_secs_since_epoch(1),
        };
        remote.pane.path = Some(RemotePath::new("/srv/other"));
        workspace.state.right.open_tab(second);
        assert!(workspace.state.right.activate_tab(DEFAULT_REMOTE_TAB_ID));
        workspace.begin_link_check(
            second_id,
            EntryPath::Remote(RemotePath::new("/srv/other/latest")),
            Some(1),
            cx,
        );
    });

    let scope = RemoteEventScope::new(second_id, SessionId(2), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteEntryResolved(RemoteScoped::new(
                scope,
                RemoteEntryResolution {
                    path: RemotePath::new("/srv/other/latest"),
                    kind: FileKind::Directory,
                    target: None,
                    size: None,
                    modified_at: None,
                    error: None,
                },
            )),
            window,
            cx,
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "the active tab must not navigate for another tab's resolution"
    );
    workspace.read_with(&cx, |workspace, _| {
        let active = workspace.right_tab().expect("active tab");
        assert_eq!(
            active.remote().expect("remote").pane.path.as_ref(),
            Some(&RemotePath::new(TEST_REMOTE_ROOT))
        );
        let second = workspace.state.find_tab(second_id).expect("second tab");
        assert_eq!(
            second.remote().expect("remote").pane.path.as_ref(),
            Some(&RemotePath::new("/srv/other")),
            "the other tab keeps its own path"
        );
        assert_eq!(
            workspace.status_message_for_test(),
            None,
            "dropping the result still clears its own pending status"
        );
    });
}

#[gpui_kit::test]
fn dropped_entry_resolution_clears_the_pending_check_status(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let link_path = RemotePath::new("/home/tester/latest");
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_link_check(
            DEFAULT_REMOTE_TAB_ID,
            EntryPath::Remote(link_path.clone()),
            Some(1),
            cx,
        );
    });

    // The pane left while the actor was still resolving.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace
            .right_tab_mut()
            .expect("right tab")
            .remote_mut()
            .expect("remote")
            .pane
            .path = Some(RemotePath::new("/home/tester/archive"));
        workspace.handle_window_event(
            WindowEvent::RemoteEntryResolved(RemoteScoped::new(
                RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1),
                RemoteEntryResolution {
                    path: link_path,
                    kind: FileKind::Directory,
                    target: None,
                    size: None,
                    modified_at: None,
                    error: None,
                },
            )),
            window,
            cx,
        );
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test(),
            None,
            "a dropped resolution must not leave “Checking the link…” behind"
        );
    });
}

/// An older request's result must not clear the status of a newer request for
/// a different entry. (Whether the older result also navigates is unchanged
/// `applies` semantics: the pane's current path still matches its parent.)
#[gpui_kit::test]
fn older_link_result_does_not_clear_a_newer_check_status(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let first = RemotePath::new("/home/tester/first");
    let second = RemotePath::new("/home/tester/second");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.begin_link_check(TabId(1), EntryPath::Remote(first.clone()), Some(1), cx);
        // A second request supersedes the first one's status.
        workspace.begin_link_check(TabId(1), EntryPath::Remote(second), Some(1), cx);
        workspace.handle_window_event(
            WindowEvent::RemoteEntryResolved(RemoteScoped::new(
                RemoteEventScope::new(TabId(1), SessionId(1), 1),
                RemoteEntryResolution {
                    path: first,
                    kind: FileKind::Directory,
                    target: None,
                    size: None,
                    modified_at: None,
                    error: None,
                },
            )),
            window,
            cx,
        );
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("Checking the link…"),
            "the newer request's status must survive the older result"
        );
    });
}

#[gpui_kit::test]
fn cancelled_local_link_check_clears_its_status(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("symlink-stale");
    let target = fixture.join("releases").join("2");
    std::fs::create_dir_all(&target).expect("target dir");
    let link = fixture.join("latest");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).expect("create directory symlink");
    #[cfg(not(unix))]
    return;

    set_local_path_and_wait(&workspace, &mut cx, base.clone());
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.left_tab().expect("left tab");
        let index = tab
            .local()
            .expect("local")
            .entries
            .iter()
            .position(|entry| entry.path.as_str() == link.to_string_lossy())
            .expect("link is listed");
        workspace.open_entry_at(PaneSlot::Left, index, window, cx);
        // Leave the link's directory before the background stat completes.
        set_left_local_path(
            workspace,
            LocalPath::new(target.to_string_lossy().into_owned()),
            window,
            cx,
        );
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test(),
            None,
            "a discarded local link result must clear its pending status"
        );
        let tab = workspace.left_tab().expect("tab must exist");
        assert_eq!(
            tab.local()
                .expect("local")
                .path
                .as_ref()
                .map(LocalPath::as_str),
            Some(target.to_string_lossy().as_ref()),
            "the pane stays where the user navigated, not the late link result"
        );
    });
}

#[gpui_kit::test]
fn stale_epoch_entry_resolution_is_dropped_by_the_state_guard(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        // Reconnect: the tab's epoch moves past the event's scope.
        workspace.right_tab_mut().expect("right tab").session_epoch = 2;
        workspace.handle_window_event(
            WindowEvent::RemoteEntryResolved(RemoteScoped::new(
                scope,
                RemoteEntryResolution {
                    path: RemotePath::new("/home/tester/latest"),
                    kind: FileKind::Directory,
                    target: None,
                    size: None,
                    modified_at: None,
                    error: None,
                },
            )),
            window,
            cx,
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "a resolution from the superseded session must not navigate"
    );
}

#[gpui_kit::test]
fn opening_a_link_then_its_target_reuses_one_edit_session(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let link_path = RemotePath::new("/home/tester/latest.txt");
    let target_path = RemotePath::new("/home/tester/releases/2.txt");

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit_resolved(
            link_path.clone(),
            target_path.clone(),
            Some(2_048),
            Some(Timestamp::from_secs_since_epoch(100)),
            cx,
        );
    });
    let first = channels
        .command_rx
        .try_recv()
        .expect("opening the link starts a download");
    let AppCommand::StartTransfer(first) = first else {
        panic!("expected StartTransfer, got {first:?}");
    };
    assert_eq!(
        first.sources,
        vec![TransferEndpoint::Remote(target_path.clone())]
    );

    // Opening the real target afterwards must hit the same write-through
    // session, not create a second editor for one file.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit_resolved(
            target_path.clone(),
            target_path.clone(),
            Some(2_048),
            Some(Timestamp::from_secs_since_epoch(100)),
            cx,
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "the target must not start a second edit download"
    );
    workspace.read_with(&cx, |_workspace, cx| {
        let matching = cx
            .resources()
            .edit_sessions
            .sessions()
            .filter(|session| session.io_path == target_path)
            .count();
        assert_eq!(matching, 1, "one write-through session per target");
    });
}

#[gpui_kit::test]
fn repointed_link_does_not_create_a_second_session_on_the_same_path(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let link_path = RemotePath::new("/home/tester/latest.txt");
    let old_target = RemotePath::new("/home/tester/releases/1.txt");
    let new_target = RemotePath::new("/home/tester/releases/2.txt");

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit_resolved(link_path.clone(), old_target.clone(), Some(1_024), None, cx);
    });
    let _ = channels.command_rx.try_recv().expect("first edit download");

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit_resolved(link_path.clone(), new_target.clone(), Some(2_048), None, cx);
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "an open session bound to the old target must block a silent rebind"
    );
    workspace.read_with(&cx, |workspace, _cx| {
        assert!(
            workspace
                .status_message_for_test()
                .is_some_and(|message| message.contains("points somewhere else")),
            "the ambiguity must be explained, not silently resolved"
        );
    });
}

#[gpui_kit::test]
fn remote_edit_rejects_unsafe_file_names(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    // Bidi override characters
    let unsafe_bidi = RemotePath::new("/home/tester/evil\u{202E}txt.sh");
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit_resolved(
            unsafe_bidi.clone(),
            unsafe_bidi.clone(),
            Some(1_024),
            None,
            cx,
        );
    });
    assert!(channels.command_rx.try_recv().is_err());
    workspace.read_with(&cx, |workspace, _cx| {
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("The selected file has a name that cannot be saved safely.")
        );
    });

    // Control characters / null byte
    let unsafe_control = RemotePath::new("/home/tester/evil\0file");
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_edit_resolved(
            unsafe_control.clone(),
            unsafe_control.clone(),
            Some(1_024),
            None,
            cx,
        );
    });
    assert!(channels.command_rx.try_recv().is_err());
    workspace.read_with(&cx, |workspace, _cx| {
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("The selected file has a name that cannot be saved safely.")
        );
    });
}

#[gpui_kit::test]
fn link_edit_conflict_compare_downloads_the_write_through_target(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let link_path = RemotePath::new("/home/tester/latest.txt");
    let target_path = RemotePath::new("/home/tester/releases/2.txt");
    let (_temp_dir, temp_path) = write_unique_temp_file("link-compare", "2.txt", b"local");

    let session_id = workspace.update_in(&mut cx, |_workspace, _window, cx| {
        let id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            io_path: target_path.clone(),
            phase: EditPhase::RemoteConflict,
            remote_snapshot: RemoteSnapshot {
                size: Some(5),
                modified_at: None,
            },
            local_modified: true,
            ..edit_session_fixture(id, link_path.clone(), temp_path.clone())
        });
        id
    });

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.compare_edit_conflict(session_id, cx);
    });
    let command = channels
        .command_rx
        .try_recv()
        .expect("compare dispatches a download");
    let AppCommand::StartTransfer(command) = command else {
        panic!("expected StartTransfer, got {command:?}");
    };
    assert_eq!(
        command.sources,
        vec![TransferEndpoint::Remote(target_path)],
        "the comparison must fetch the file the link points at"
    );
}

#[gpui_kit::test]
fn refresh_does_not_resync_a_write_through_session_baseline(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let link_path = RemotePath::new("/home/tester/latest.txt");
    let target_path = RemotePath::new("/home/tester/releases/2.txt");
    let (_temp_dir, temp_path) = write_unique_temp_file("link-resync", "2.txt", b"local");

    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        let id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            io_path: target_path.clone(),
            remote_snapshot: RemoteSnapshot {
                size: Some(100),
                modified_at: Some(Timestamp::from_secs_since_epoch(100)),
            },
            ..edit_session_fixture(id, link_path.clone(), temp_path.clone())
        });
    });

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        // The listing reports the link's own lstat values (small, different
        // mtime). They must not overwrite the target's baseline.
        workspace
            .right_tab_mut()
            .expect("right tab")
            .remote_mut()
            .expect("remote")
            .pane
            .path = Some(RemotePath::new(TEST_REMOTE_ROOT));
        workspace.handle_window_event(
            WindowEvent::RemoteDirLoaded(RemoteScoped::new(
                scope,
                RemoteDirSnapshot {
                    path: RemotePath::new(TEST_REMOTE_ROOT),
                    entries: vec![RemoteEntry {
                        name: "latest.txt".to_string(),
                        path: link_path.clone(),
                        kind: FileKind::Symlink,
                        size: Some(12),
                        permissions: Some(0o777),
                        modified_at: Some(Timestamp::from_secs_since_epoch(999)),
                        link_target: None,
                    }],
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |_workspace, cx| {
        let session = cx
            .resources()
            .edit_sessions
            .find_active(&manual_connection_key(), &target_path)
            .expect("session survives the refresh");
        assert_eq!(
            session.remote_snapshot,
            RemoteSnapshot {
                size: Some(100),
                modified_at: Some(Timestamp::from_secs_since_epoch(100)),
            },
            "a link's own lstat values must not replace the target baseline"
        );
    });
}

#[gpui_kit::test]
fn entry_resolve_routing_failure_clears_its_pending_check(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let link_path = RemotePath::new("/home/tester/latest");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.begin_link_check(
            DEFAULT_REMOTE_TAB_ID,
            EntryPath::Remote(link_path.clone()),
            Some(1),
            cx,
        );
        workspace.handle_window_event(
            WindowEvent::RemoteEntryResolveFailed(macsftp_core::RemoteEntryResolveFailure {
                tab_id: DEFAULT_REMOTE_TAB_ID,
                session_epoch: 1,
                path: link_path.clone(),
                error: UserFacingError::new(
                    ErrorCode::ChannelClosed,
                    "Open Item Failed",
                    "The remote session is busy. Try again.",
                ),
            }),
            window,
            cx,
        );
    });
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace
                .status_message_for_test()
                .is_some_and(|message| message.contains("Open Item Failed")),
            "a routing failure must replace the pending “Checking the link…” state"
        );
        assert!(
            !workspace.link_check_is_current(
                DEFAULT_REMOTE_TAB_ID,
                &EntryPath::Remote(link_path.clone()),
                Some(1)
            ),
            "the pending check must be cleared by its own failure"
        );
    });
}

#[gpui_kit::test]
fn same_path_failure_from_a_superseded_epoch_keeps_the_newer_check(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let link_path = RemotePath::new("/home/tester/latest");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        // The user reopened the same path after a reconnect; the pending check
        // belongs to the new epoch.
        workspace.begin_link_check(TabId(1), EntryPath::Remote(link_path.clone()), Some(2), cx);
        workspace.handle_window_event(
            WindowEvent::RemoteEntryResolveFailed(macsftp_core::RemoteEntryResolveFailure {
                tab_id: TabId(1),
                session_epoch: 2,
                path: link_path.clone(),
                error: UserFacingError::new(ErrorCode::ChannelClosed, "Open Item Failed", "new"),
            }),
            window,
            cx,
        );
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.begin_link_check(TabId(1), EntryPath::Remote(link_path.clone()), Some(3), cx);
        // A late failure from the superseded epoch names the same path.
        workspace.handle_window_event(
            WindowEvent::RemoteEntryResolveFailed(macsftp_core::RemoteEntryResolveFailure {
                tab_id: TabId(1),
                session_epoch: 2,
                path: link_path.clone(),
                error: UserFacingError::new(
                    ErrorCode::ChannelClosed,
                    "Open Item Failed",
                    "stale same-path failure",
                ),
            }),
            window,
            cx,
        );
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("Checking the link…"),
            "a same-path failure from another epoch must not clear the newer check"
        );
    });
}

#[gpui_kit::test]
fn unresolved_remote_link_reports_an_error_without_moving_the_pane(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let link_path = RemotePath::new("/home/tester/broken");
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteEntryResolved(RemoteScoped::new(
                scope,
                RemoteEntryResolution {
                    path: link_path.clone(),
                    kind: FileKind::Symlink,
                    target: None,
                    size: None,
                    modified_at: None,
                    error: Some(UserFacingError::new(
                        ErrorCode::NotFound,
                        "Server Link Unavailable",
                        "The link target does not exist.",
                    )),
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace
                .status_message
                .as_ref()
                .is_some_and(|message| message.contains("Server Link Unavailable")),
            "the failure must be visible in the status bar"
        );
        let tab = workspace.right_tab().expect("tab must exist");
        assert_eq!(
            tab.remote().expect("remote").pane.path.as_ref(),
            Some(&RemotePath::new(TEST_REMOTE_ROOT)),
            "a broken link must not navigate the pane"
        );
    });
    assert!(channels.command_rx.try_recv().is_err());
}

#[gpui_kit::test]
fn disconnect_event_clears_remote_pane_and_expires_modal(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let _prompt = connect_and_prompt(&workspace, &mut cx);
    let _ = channels.command_rx.try_recv();

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabDisconnected(RemoteScoped::new(
                scope,
                TabDisconnected {
                    reason: DisconnectReason::ConnectionLost,
                },
            )),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        let remote = tab.remote().expect("remote");
        assert_eq!(
            remote.connection,
            ConnectionState::Disconnected {
                reason: DisconnectReason::ConnectionLost,
            }
        );
        assert!(remote.pane.entries.is_empty());
        assert!(
            workspace.state.modals.active.is_empty(),
            "host key modal must expire when its session disconnects"
        );
    });
}

#[gpui_kit::test]
fn request_connect_opens_form_then_reuses_session_credentials(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    // First connect request on Right: no credentials yet — the form opens
    // and no command is sent.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Right, window, cx);
        workspace.request_connect(window, cx);
    });
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.connect_form_ui.form.is_some(), "form must open");
    });
    assert!(channels.command_rx.try_recv().is_err(), "no command yet");

    // Fill the form and submit.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let form = workspace
            .connect_form_ui
            .form
            .as_mut()
            .expect("form is open");
        form.host.set_value("server.example.com");
        form.port.set_value("2200");
        form.username.set_value("alex");
        form.password.set_value("secret");
        workspace.submit_connect_form(window, cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("submit must send ConnectTab");
    match command {
        AppCommand::ConnectTab(connect) => {
            assert_eq!(connect.settings.host, "server.example.com");
            assert_eq!(connect.settings.port, 2200);
            assert_eq!(connect.settings.username, "alex");
        }
        other => panic!("expected ConnectTab, got {other:?}"),
    }
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.connect_form_ui.form.is_none(),
            "form closes on submit"
        );
        let tab = workspace.right_tab().expect("tab must exist");
        assert_eq!(tab.title, "server.example.com");
        assert!(matches!(
            tab.remote().expect("remote").connection,
            ConnectionState::Connecting { .. }
        ));
    });

    // Simulate a disconnect, then reconnect: credentials are reused
    // without reopening the form.
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabDisconnected(RemoteScoped::new(
                scope,
                TabDisconnected {
                    reason: DisconnectReason::ConnectionLost,
                },
            )),
            window,
            cx,
        );
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.request_connect(window, cx);
    });
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.connect_form_ui.form.is_none(),
            "cached credentials must skip the form"
        );
    });
    let command = channels
        .command_rx
        .try_recv()
        .expect("reconnect must send ConnectTab");
    match command {
        AppCommand::ConnectTab(connect) => {
            assert_eq!(connect.settings.host, "server.example.com");
            assert_eq!(connect.session_epoch, 2, "reconnect bumps the epoch");
        }
        other => panic!("expected ConnectTab, got {other:?}"),
    }
}

#[gpui_kit::test]
fn connect_component_inputs_support_clipboard_and_mixed_secret_focus(cx: &mut TestAppContext) {
    use crate::workspace::connect_form::ConnectField;
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx)
    });
    cx.simulate_input("server.example");
    cx.simulate_keystrokes("cmd-a cmd-c tab cmd-a cmd-v");
    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("Connect form must remain open");
        assert_eq!(form.host.value(), "server.example");
        assert_eq!(
            form.port.value(),
            "server.example",
            "clipboard paste must replace the selection in the focused field"
        );
        assert_eq!(form.focused_field, ConnectField::Port);
    });
    cx.simulate_keystrokes("cmd-a");
    cx.simulate_input("2222");
    cx.simulate_keystrokes("tab");
    cx.simulate_input("deploy");
    workspace.update(&mut cx, |_workspace, cx| cx.notify());
    cx.simulate_keystrokes("tab s e c r e t");
    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("Connect form must remain open");
        assert_eq!(form.focused_field, ConnectField::Password);
        assert_eq!(form.password.value(), "secret");
        assert!(
            !form.inputs.contains_key(&ConnectField::Password),
            "secrets must never enter a component input"
        );
        assert!(!form.inputs.contains_key(&ConnectField::Passphrase));
    });
    cx.simulate_keystrokes("shift-tab cmd-a");
    cx.simulate_input("new-user");
    cx.simulate_keystrokes("enter");
    let command = channels
        .command_rx
        .try_recv()
        .expect("Enter must submit the existing Connect action");
    let AppCommand::ConnectTab(connect) = command else {
        panic!("Connect form must submit ConnectTab");
    };
    assert_eq!(connect.settings.host, "server.example");
    assert_eq!(connect.settings.port, 2222);
    assert_eq!(connect.settings.username, "new-user");
}

#[gpui_kit::test]
fn profile_component_input_preserves_invalid_draft_and_clears_error_on_edit(
    cx: &mut TestAppContext,
) {
    use crate::workspace::profiles::{ProfileEditorField, SettingsSection};
    let (workspace, mut cx, _) = init_workspace(cx);
    workspace.update(&mut cx, |workspace, cx| {
        workspace.surface = WorkspaceSurface::Settings;
        workspace.settings.section = SettingsSection::Profiles;
        workspace.start_new_profile(cx);
    });
    cx.simulate_input("example.com");
    cx.simulate_keystrokes("tab cmd-a");
    cx.simulate_input("99999");
    cx.simulate_keystrokes("enter");
    workspace.read_with(&cx, |workspace, cx| {
        let editor = workspace
            .settings
            .profile_editor
            .as_ref()
            .expect("invalid draft must remain editable");
        assert_eq!(editor.port.value(), "99999");
        assert_eq!(editor.focused_field, ProfileEditorField::Port);
        assert!(editor.error.is_some());
        assert!(
            cx.resources().profiles.profiles().is_empty(),
            "invalid forms must not persist a profile"
        );
    });
    cx.simulate_keystrokes("cmd-a");
    cx.simulate_input("2200");
    workspace.read_with(&cx, |workspace, _| {
        let editor = workspace
            .settings
            .profile_editor
            .as_ref()
            .expect("draft remains open");
        assert_eq!(editor.port.value(), "2200");
        assert!(
            editor.error.is_none(),
            "editing an ordinary field must clear the stale form error"
        );
    });
}

#[gpui_kit::test]
fn ordinary_modal_input_keeps_selection_across_redraw_and_supports_undo(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_go_to_path(window, cx)
    });
    cx.simulate_input("/目录/path");
    cx.simulate_keystrokes("cmd-a");
    workspace.update(&mut cx, |_workspace, cx| cx.notify());
    cx.update(|_window, cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("/replacement".into()))
    });
    cx.simulate_keystrokes("cmd-v");
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.go_to_path.input.value(), "/replacement")
    });
    cx.simulate_keystrokes("cmd-z");
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.go_to_path.input.value(), "/目录/path")
    });
    cx.simulate_keystrokes("escape");
    workspace.read_with(&cx, |workspace, _| assert!(!workspace.go_to_path.open));
}

#[gpui_kit::test]
fn ordinary_input_preserves_ime_composition_across_parent_redraw(cx: &mut TestAppContext) {
    use super::TextInputTarget;
    use gpui_kit::EntityInputHandler as _;
    let (workspace, mut cx, _) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_go_to_path(window, cx)
    });
    let input = workspace.read_with(&cx, |workspace, _| {
        workspace
            .text_inputs
            .get(&TextInputTarget::GoToPath)
            .expect("open path dialog must own a component input")
            .state()
            .clone()
    });
    input.update_in(&mut cx, |input, window, cx| {
        input.replace_and_mark_text_in_range(None, "zhong", None, window, cx)
    });
    workspace.update(&mut cx, |_workspace, cx| cx.notify());
    input.update_in(&mut cx, |input, window, cx| {
        assert!(
            input.marked_text_range(window, cx).is_some(),
            "unrelated redraw must preserve the IME preedit range"
        );
        input.replace_text_in_range(None, "中文", window, cx);
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.go_to_path.input.value(), "中文")
    });
}

#[gpui_kit::test]
fn ordinary_input_theme_change_preserves_composition_and_focus(cx: &mut TestAppContext) {
    use gpui_kit::EntityInputHandler as _;
    use gpui_kit::Focusable as _;
    let (workspace, mut cx, _) = init_workspace(cx);
    cx.dispatch_action(OpenSettings);
    let input = workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.settings.section = SettingsSection::Editor;
        cx.notify();
        workspace.focus_external_editor(window, cx);
        workspace.settings.external_editor_input.clone()
    });
    input.update_in(&mut cx, |input, window, cx| {
        input.replace_and_mark_text_in_range(None, "zhong", None, window, cx);
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.set_appearance(AppearancePreference::Light, window, cx);
    });
    input.update_in(&mut cx, |input, window, cx| {
        assert!(input.focus_handle(cx).is_focused(window));
        assert!(
            input.marked_text_range(window, cx).is_some(),
            "theme repaint must preserve preedit"
        );
        input.replace_text_in_range(None, "中文", window, cx);
    });
    workspace.read_with(&cx, |_workspace, cx| {
        assert_eq!(
            cx.resources().config.config().external_editor.as_deref(),
            Some("中文")
        );
    });
}

#[gpui_kit::test]
fn ordinary_input_readonly_and_disabled_survive_parent_redraw(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    cx.dispatch_action(OpenSettings);
    let input = workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.settings.section = SettingsSection::Editor;
        cx.notify();
        workspace.focus_external_editor(window, cx);
        workspace.settings.external_editor_input.clone()
    });
    cx.simulate_input("vim");
    input.update(&mut cx, |input, cx| input.set_readonly(true, cx));
    workspace.update(&mut cx, |_workspace, cx| cx.notify());
    cx.simulate_keystrokes("cmd-a cmd-c backspace");
    cx.simulate_input("replacement");
    cx.update(|_window, cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("vim".into()),
            "read-only fields remain copyable"
        );
    });
    input.read_with(&cx, |input, _| assert_eq!(input.value(), "vim"));
    input.update(&mut cx, |input, cx| {
        input.set_readonly(false, cx);
        input.set_disabled(true, cx);
    });
    workspace.update(&mut cx, |_workspace, cx| cx.notify());
    cx.simulate_keystrokes("backspace cmd-v");
    cx.simulate_input("replacement");
    input.read_with(&cx, |input, _| {
        assert!(
            input.presentation().is_disabled(),
            "rendering must not reset disabled state"
        );
        assert_eq!(input.value(), "vim");
    });
    input.update(&mut cx, |input, cx| input.set_disabled(false, cx));
    cx.simulate_keystrokes("cmd-a");
    cx.simulate_input("code");
    workspace.read_with(&cx, |_workspace, cx| {
        assert_eq!(
            cx.resources().config.config().external_editor.as_deref(),
            Some("code")
        );
    });
}

#[gpui_kit::test]
fn replaced_connect_form_ignores_changes_from_its_old_component(cx: &mut TestAppContext) {
    use crate::workspace::connect_form::{ConnectField, ConnectForm};
    let (workspace, mut cx, _) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx)
    });
    let old_input = workspace.read_with(&cx, |workspace, _| {
        workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("Connect form must be open")
            .inputs
            .get(&ConnectField::Host)
            .expect("host field must own a component input")
            .state()
            .clone()
    });
    workspace.update(&mut cx, |workspace, cx| {
        let mut replacement = ConnectForm::empty();
        replacement.host.set_value("replacement.example");
        workspace.connect_form_ui.form = Some(replacement);
        cx.notify();
    });
    old_input.update_in(&mut cx, |input, window, cx| {
        input.set_value("stale.example", window, cx);
        cx.emit(gpui_kit::base::input::InputEvent::Change);
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace
                .connect_form_ui
                .form
                .as_ref()
                .expect("replacement form must remain open")
                .host
                .value(),
            "replacement.example"
        )
    });
}

#[gpui_kit::test]
fn open_connect_form_resets_profile_picker(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.open_connect_form(window, cx);
        let form = ws.connect_form_ui.form.as_mut().expect("form opens");
        form.profile_picker_open = true;
        form.profile_picker_filter.set_value("partial");
        ws.close_connect_form(window, cx);
        ws.open_connect_form(window, cx);
        let form = ws.connect_form_ui.form.as_ref().expect("form reopens");
        assert!(
            !form.profile_picker_open,
            "reopening connect form must reset profile_picker_open"
        );
        assert!(
            form.profile_picker_filter.value().is_empty(),
            "reopening connect form must clear profile_picker_filter"
        );
    });
}

#[gpui_kit::test]
fn connect_picker_select_profile_prefills_form(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
    });
    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        save_settings_fixture(
            cx,
            ProfileId(1),
            "Work",
            &ConnectionSettings {
                host: "example.com".into(),
                port: 22,
                username: "alex".into(),
                auth: AuthCredential::Password {
                    password: "hunter2".into(),
                },
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        );
    });

    let saved_id = workspace.read_with(&cx, |_workspace, cx| {
        let profiles = cx.resources().profiles.profiles();
        assert_eq!(profiles.len(), 1, "one profile saved");
        assert_eq!(profiles[0].name, "Work");
        profiles[0].id
    });

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let form = workspace
            .connect_form_ui
            .form
            .as_mut()
            .expect("form is open");
        form.host.set_value("other.example.com");
        form.username.set_value("other");
        form.password.clear();
        form.profile_picker_open = true;
        form.profile_picker_filter.set_value("work");
        workspace.select_connect_profile(saved_id, cx);
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("form open after select");
        assert_eq!(form.source_profile_id, Some(saved_id));
        assert_eq!(form.host.value(), "example.com");
        assert_eq!(form.username.value(), "alex");
        assert_eq!(
            form.password.value(),
            "hunter2",
            "secret restored from Keychain"
        );
        assert!(
            !form.profile_picker_open,
            "selecting a profile must close the picker"
        );
        assert!(
            form.profile_picker_filter.value().is_empty(),
            "selecting a profile must clear the picker filter"
        );
    });
}

#[gpui_kit::test]
fn connect_picker_filter_narrows_profiles(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        let work = macsftp_core::ConnectionProfile::new(
            ProfileId(1),
            "Work Server",
            "work.example.com",
            "alex",
            AuthMethod::Password {
                secret_ref: macsftp_core::SecretRef::keychain_ref(ProfileId(1), "password"),
            },
        );
        let home = macsftp_core::ConnectionProfile::new(
            ProfileId(2),
            "Home NAS",
            "nas.local",
            "admin",
            AuthMethod::Password {
                secret_ref: macsftp_core::SecretRef::keychain_ref(ProfileId(2), "password"),
            },
        );
        save_profile_fixture(cx, work);
        save_profile_fixture(cx, home);

        workspace.open_connect_form(window, cx);
        {
            let form = workspace.connect_form_ui.form.as_mut().expect("form opens");
            form.profile_picker_open = true;
        }

        assert_eq!(
            workspace.filtered_connect_profiles(cx).len(),
            2,
            "empty filter matches every profile"
        );

        {
            let form = workspace.connect_form_ui.form.as_mut().expect("form opens");
            form.profile_picker_filter.set_value("work");
        }
        let filtered = workspace.filtered_connect_profiles(cx);
        assert_eq!(filtered.len(), 1, "filter must narrow to one profile");
        assert_eq!(filtered[0].id, ProfileId(1));
        assert_eq!(filtered[0].name, "Work Server");

        {
            let form = workspace.connect_form_ui.form.as_mut().expect("form opens");
            form.profile_picker_filter.set_value("nomatch");
        }
        assert!(
            workspace.filtered_connect_profiles(cx).is_empty(),
            "non-matching filter yields no profiles"
        );
    });
}

#[gpui_kit::test]
fn escape_closes_profile_picker_before_connect_form(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
        let form = workspace.connect_form_ui.form.as_mut().expect("form opens");
        form.profile_picker_open = true;
        form.profile_picker_filter.set_value("work");

        workspace.cancel_active_modal(window, cx);
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("first Esc must keep Connect open");
        assert!(
            !form.profile_picker_open,
            "first Esc must close the profile picker only"
        );
        assert!(
            form.profile_picker_filter.value().is_empty(),
            "closing the picker must clear its filter"
        );

        workspace.cancel_active_modal(window, cx);
        assert!(
            workspace.connect_form_ui.form.is_none(),
            "second Esc must close the Connect form"
        );
    });
}

#[gpui_kit::test]
fn connect_picker_enter_selects_first_filtered_profile(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        let work = macsftp_core::ConnectionProfile::new(
            ProfileId(1),
            "Work",
            "work.example.com",
            "alex",
            AuthMethod::Password {
                secret_ref: macsftp_core::SecretRef::keychain_ref(ProfileId(1), "password"),
            },
        );
        let home = macsftp_core::ConnectionProfile::new(
            ProfileId(2),
            "Home",
            "home.example.com",
            "root",
            AuthMethod::Password {
                secret_ref: macsftp_core::SecretRef::keychain_ref(ProfileId(2), "password"),
            },
        );
        save_profile_fixture(cx, work);
        save_profile_fixture(cx, home);
        let settings = ConnectionSettings {
            host: "work.example.com".into(),
            port: 22,
            username: "alex".into(),
            auth: AuthCredential::Password {
                password: "secret".into(),
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };
        save_settings_fixture(cx, ProfileId(1), "Work", &settings);

        workspace.open_connect_form(window, cx);
        {
            let form = workspace.connect_form_ui.form.as_mut().expect("form");
            form.profile_picker_open = true;
            form.profile_picker_filter.set_value("work");
        }
        // Simulate Enter while picker is open (handle_connect_form_key path).
        let first_id = workspace
            .filtered_connect_profiles(cx)
            .first()
            .map(|p| p.id)
            .expect("filter matches Work");
        assert_eq!(first_id, ProfileId(1));
        workspace.select_connect_profile(first_id, cx);

        let form = workspace.connect_form_ui.form.as_ref().expect("form");
        assert_eq!(form.source_profile_id, Some(ProfileId(1)));
        assert_eq!(form.host.value(), "work.example.com");
        assert!(!form.profile_picker_open);
    });

    // Selecting a profile must not enqueue ConnectTab.
    assert!(
        channels.command_rx.try_recv().is_err(),
        "profile select must not auto-connect"
    );
}

#[gpui_kit::test]
fn editing_target_on_profile_form_clears_saved_password_and_detaches_profile(
    cx: &mut TestAppContext,
) {
    use gpui_kit::EntityInputHandler as _;
    let (workspace, mut cx, channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        let work = macsftp_core::ConnectionProfile::new(
            ProfileId(1),
            "Work",
            "work.example.com",
            "alex",
            AuthMethod::Password {
                secret_ref: macsftp_core::SecretRef::keychain_ref(ProfileId(1), "password"),
            },
        );
        save_profile_fixture(cx, work);
        let settings = ConnectionSettings {
            host: "work.example.com".into(),
            port: 22,
            username: "alex".into(),
            auth: AuthCredential::Password {
                password: "work-super-secret".into(),
            },
            route: macsftp_core::ResolvedConnectionRoute::Direct,
        };
        save_settings_fixture(cx, ProfileId(1), "Work", &settings);

        workspace.open_connect_form(window, cx);
        workspace.select_connect_profile(ProfileId(1), cx);
        workspace.prepare_connect_inputs(window, cx);
    });
    cx.run_until_parked();
    let host_input = workspace.update_in(&mut cx, |workspace, _window, _cx| {
        let form = workspace.connect_form_ui.form.as_ref().expect("form");
        assert_eq!(form.source_profile_id, Some(ProfileId(1)));
        assert_eq!(form.password.value(), "work-super-secret");

        form.inputs
            .get(&crate::workspace::connect_form::ConnectField::Host)
            .expect("host input")
            .state()
            .clone()
    });

    // Edit the Host field to a different server
    host_input.update_in(&mut cx, |input, window, cx| {
        let len = input.text().len();
        input.replace_text_in_range(Some(0..len), "evil.example.com", window, cx);
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        // The form must have cleared the password and detached from the profile
        let form = workspace.connect_form_ui.form.as_ref().expect("form");
        assert_eq!(
            form.source_profile_id, None,
            "editing host must detach from profile"
        );
        assert!(
            form.password.value().is_empty(),
            "editing host must clear the saved password so it never travels to a different server"
        );

        workspace.submit_connect_form(window, cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("submit must send ConnectTab");
    match command {
        macsftp_core::AppCommand::ConnectTab(cmd) => {
            assert_eq!(cmd.settings.host, "evil.example.com");
            assert_eq!(cmd.profile_id, ProfileId(0), "must not link to profile 1");
            assert!(
                matches!(
                    cmd.pool_identity,
                    macsftp_core::ConnectionPoolIdentity::Ephemeral(_)
                ),
                "must use ephemeral pool identity"
            );
            match &cmd.settings.auth {
                AuthCredential::Password { password } => {
                    assert_ne!(
                        password.as_str(),
                        "work-super-secret",
                        "must never send saved password to changed host"
                    );
                }
                _ => panic!("expected password auth"),
            }
        }
        _ => panic!("expected ConnectTab"),
    }
}

#[gpui_kit::test]
fn leave_settings_discards_unsaved_new_profile_draft(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.surface = WorkspaceSurface::Settings;
        workspace.set_settings_section(SettingsSection::Profiles, cx);
        workspace.start_new_profile(cx);
        {
            let editor = workspace
                .settings
                .profile_editor
                .as_mut()
                .expect("new profile draft");
            editor.host.set_value("draft.example.com");
            editor.username.set_value("draft-user");
        }
        assert!(
            workspace
                .settings
                .profile_editor
                .as_ref()
                .is_some_and(|e| e.is_new),
            "draft should be open"
        );

        workspace.leave_settings(window, cx);

        assert_eq!(workspace.surface, WorkspaceSurface::Files);
        assert!(
            workspace.settings.profile_editor.is_none(),
            "leave Settings must discard unsaved New draft"
        );
        assert!(
            cx.resources().profiles.profiles().is_empty(),
            "discarded draft must not write profiles.json"
        );
    });
}

#[gpui_kit::test]
fn connect_manual_entry_clears_profile_link_and_secrets(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
    });
    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        save_settings_fixture(
            cx,
            ProfileId(1),
            "Work",
            &ConnectionSettings {
                host: "example.com".into(),
                port: 22,
                username: "alex".into(),
                auth: AuthCredential::Password {
                    password: "hunter2".into(),
                },
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
        );
    });

    let saved_id = workspace.read_with(&cx, |_workspace, cx| {
        cx.resources().profiles.profiles()[0].id
    });

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.select_connect_profile(saved_id, cx);
        let form = workspace
            .connect_form_ui
            .form
            .as_mut()
            .expect("form is open");
        form.profile_picker_open = true;
        form.profile_picker_filter.set_value("work");
        form.switch_to_manual_entry();
    });

    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("form stays open after manual entry");
        assert!(
            form.source_profile_id.is_none(),
            "manual entry must clear source_profile_id"
        );
        assert!(
            form.password.value().is_empty(),
            "manual entry must clear password"
        );
        assert!(
            form.profile_picker_filter.value().is_empty(),
            "manual entry must clear picker filter"
        );
        assert_eq!(
            form.host.value(),
            "example.com",
            "manual entry keeps host metadata"
        );
        assert_eq!(form.username.value(), "alex");
        assert!(
            !form.profile_picker_open,
            "manual entry must close the picker"
        );
    });
}

#[gpui_kit::test]
fn connect_form_validates_before_sending(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
    });

    // Empty host: submit is rejected with an inline error.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.submit_connect_form(window, cx);
    });
    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("form stays open");
        assert!(form.error.is_some(), "validation error must be shown");
    });
    assert!(channels.command_rx.try_recv().is_err());

    // Bad port is rejected too.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let form = workspace
            .connect_form_ui
            .form
            .as_mut()
            .expect("form is open");
        form.host.set_value("h");
        form.username.set_value("u");
        form.port.set_value("99999");
        workspace.submit_connect_form(window, cx);
    });
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace
                .connect_form_ui
                .form
                .as_ref()
                .expect("open")
                .error
                .is_some()
        );
    });
    assert!(channels.command_rx.try_recv().is_err());
}

#[test]
fn connect_form_builds_interactive_and_agent_credentials() {
    let mut form = ConnectForm::empty();
    form.host.set_value("server.example");
    form.username.set_value("alex");
    form.set_auth_method(AuthMethodKind::KeyboardInteractive);
    let interactive = form
        .build_settings()
        .expect("keyboard-interactive requires no stored secret");
    assert!(matches!(
        interactive.auth,
        AuthCredential::KeyboardInteractive
    ));

    form.set_auth_method(AuthMethodKind::SshAgent);
    form.agent_socket.set_value("/tmp/test-agent.sock");
    let agent = form
        .build_settings()
        .expect("agent socket is optional but valid when provided");
    assert!(matches!(
        agent.auth,
        AuthCredential::SshAgent {
            socket_path: Some(ref path)
        } if path == "/tmp/test-agent.sock"
    ));
}

#[gpui_kit::test]
fn connect_form_validation_rejects_unsafe_inputs() {
    let mut form = ConnectForm::empty();
    form.host.set_value("server.example");
    form.username.set_value("alex");
    form.set_auth_method(AuthMethodKind::KeyboardInteractive);

    form.host.set_value("server with space");
    assert!(form.build_settings().is_err());

    form.host.set_value("server\u{202E}bidi");
    assert!(form.build_settings().is_err());

    form.host.set_value("server.example");
    form.username.set_value("user with space");
    assert!(form.build_settings().is_err());

    form.username.set_value("user\u{202E}bidi");
    assert!(form.build_settings().is_err());

    form.username.set_value("alex");
    form.set_auth_method(AuthMethodKind::PrivateKey);
    form.key_path.set_value("/path/to/\u{202E}key");
    assert!(form.build_settings().is_err());
}

#[gpui_kit::test]
fn escape_closes_connect_form(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
    });

    cx.simulate_keystrokes("escape");
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.connect_form_ui.form.is_none(),
            "escape must close the connect form"
        );
    });
}

#[gpui_kit::test]
fn host_key_mismatch_fails_tab_and_blocks(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::HostKeyMismatch(macsftp_core::HostKeyMismatch {
                scope: macsftp_core::RemoteEventScope::new(
                    DEFAULT_REMOTE_TAB_ID,
                    macsftp_core::SessionId(1),
                    1,
                ),
                host: "mock.example.com".to_string(),
                port: 22,
                expected_fingerprint_sha256: Some("SHA256:expected".to_string()),
                actual_fingerprint_sha256: "SHA256:actual".to_string(),
            }),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        match &tab.remote().expect("remote").connection {
            ConnectionState::Failed { error } => {
                assert_eq!(error.code, macsftp_core::ErrorCode::HostKeyMismatch);
                assert!(
                    !error.retryable,
                    "mismatch must not be presented as retryable"
                );
            }
            other => panic!("expected Failed connection state, got {other:?}"),
        }
        assert!(
            workspace.state.modals.active.is_empty(),
            "mismatch must not open a trust modal"
        );
    });
}

#[gpui_kit::test]
fn stale_host_key_mismatch_does_not_fail_replacement_session(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();

    // Reconnect: bump the tab to epoch 2 / session 2.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabDisconnected(RemoteScoped::new(
                RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1),
                TabDisconnected {
                    reason: DisconnectReason::UserRequested,
                },
            )),
            window,
            cx,
        );
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(2), 2),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });

    // A stale mismatch from the OLD session (epoch 1) must be dropped by
    // the central stale-event guard and must NOT fail the replacement.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::HostKeyMismatch(macsftp_core::HostKeyMismatch {
                scope: RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1),
                host: "mock.example.com".to_string(),
                port: 22,
                expected_fingerprint_sha256: Some("SHA256:expected".to_string()),
                actual_fingerprint_sha256: "SHA256:actual".to_string(),
            }),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("tab must exist");
        assert!(
            !matches!(
                tab.remote().expect("remote").connection,
                ConnectionState::Failed { .. }
            ),
            "stale mismatch must not fail the replacement session"
        );
        assert!(
            workspace.state.modals.active.is_empty(),
            "stale mismatch must not open a trust modal"
        );
    });
}

#[gpui_kit::test]
fn close_tab_notifies_runtime(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
        workspace.focus_pane(PaneSlot::Right, window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}

    cx.dispatch_action(CloseTab);

    let command = channels
        .command_rx
        .try_recv()
        .expect("close command must be enqueued");
    assert!(matches!(
        command,
        AppCommand::CloseTab { tab_id } if tab_id == DEFAULT_REMOTE_TAB_ID
    ));
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.right.tabs().len(), 1);
        assert_ne!(
            workspace.right_tab().expect("replacement").id,
            DEFAULT_REMOTE_TAB_ID
        );
    });
}

#[gpui_kit::test]
fn full_command_channel_eventually_releases_closed_tab(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}
    fill_command_channel(&channels);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.close_tab_by_id(DEFAULT_REMOTE_TAB_ID, window, cx);
    });
    channels
        .command_rx
        .try_recv()
        .expect("free one command slot for lifecycle retry");
    cx.run_until_parked();

    assert!(
        channels.command_rx.try_iter().any(|command| matches!(
            command,
            AppCommand::CloseTab { tab_id } if tab_id == DEFAULT_REMOTE_TAB_ID
        )),
        "the detached lifecycle retry must enqueue the real close command"
    );
}

#[gpui_kit::test]
fn window_release_notifies_runtime_for_all_remaining_tabs(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.cx.update(|cx| {
        cx.on_window_closed(|cx, _| crate::session_coordinator::checkpoint_after_window_closed(cx))
            .detach();
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_new_tab(window, cx);
    });

    workspace.update_in(&mut cx, |_workspace, window, _cx| window.remove_window());
    cx.run_until_parked();

    let command = channels
        .command_rx
        .try_recv()
        .expect("window release command must be enqueued");
    assert_eq!(
        command,
        AppCommand::CloseTabs {
            tab_ids: vec![TabId(1), TabId(2)],
        }
    );
}

#[gpui_kit::test]
fn completed_child_jobs_finalize_root_plan(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let now = Timestamp(std::time::SystemTime::now());

    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        let plan_id = TransferPlanId(1);
        let root_job_id = TransferId(1);
        let _child_job_id = TransferId(2);

        let plan = macsftp_core::TransferPlan {
            id: plan_id,
            root_job_id,
            remote_connection_key: None,
            source_root: TransferEndpoint::Local(LocalPath::new("/tmp/src")),
            destination_root: TransferEndpoint::Remote(RemotePath::new("/tmp/dest")),
            state: TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: None,
            child_jobs: Vec::new(),
            conflict_policy: ConflictPolicy::default(),
        };
        let root_job = TransferJob {
            id: root_job_id,
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/src")),
            destination: TransferEndpoint::Remote(RemotePath::new("/tmp/dest")),
            state: TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        cx.apply_transfer_event(
            &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot { plan, root_job })),
            now,
        );

        cx.apply_transfer_event(&TransferEvent::PlanCompleted { plan_id }, now);

        // Without children, planning completion should finalize the root
        // job immediately so it does not linger in the Queued section.
        let root_job = cx
            .transfers()
            .jobs
            .iter()
            .find(|job| job.id == root_job_id)
            .expect("root job exists");
        assert_eq!(root_job.state, TransferState::Completed);
        let plan = cx
            .transfers()
            .plans
            .iter()
            .find(|p| p.id == plan_id)
            .expect("plan exists");
        assert_eq!(plan.state, TransferPlanState::Completed);
    });

    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        let plan_id = TransferPlanId(2);
        let root_job_id = TransferId(10);
        let child_job_id = TransferId(11);

        let plan = macsftp_core::TransferPlan {
            id: plan_id,
            root_job_id,
            remote_connection_key: None,
            source_root: TransferEndpoint::Local(LocalPath::new("/tmp/src2")),
            destination_root: TransferEndpoint::Remote(RemotePath::new("/tmp/dest2")),
            state: TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: None,
            child_jobs: vec![child_job_id],
            conflict_policy: ConflictPolicy::default(),
        };
        let root_job = TransferJob {
            id: root_job_id,
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/src2")),
            destination: TransferEndpoint::Remote(RemotePath::new("/tmp/dest2")),
            state: TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        cx.apply_transfer_event(
            &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot { plan, root_job })),
            now,
        );
        cx.apply_transfer_event(&TransferEvent::PlanCompleted { plan_id }, now);

        // Plan completion with children keeps root in Queued.
        let root_job = cx
            .transfers()
            .jobs
            .iter()
            .find(|job| job.id == root_job_id)
            .expect("root job exists");
        assert_eq!(root_job.state, TransferState::Queued);

        let child_job = TransferJob {
            id: child_job_id,
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/src2/file.txt")),
            destination: TransferEndpoint::Remote(RemotePath::new("/tmp/dest2/file.txt")),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        cx.apply_transfer_event(
            &TransferEvent::PlanProgress(TransferPlanProgress {
                plan_id,
                child_jobs: vec![child_job],
                planned_count: 1,
                total_bytes: Some(100),
            }),
            now,
        );
        cx.apply_transfer_event(
            &TransferEvent::Completed {
                transfer_id: child_job_id,
            },
            now,
        );

        // After the last child completes, the root plan/job must finalize.
        let root_job = cx
            .transfers()
            .jobs
            .iter()
            .find(|job| job.id == root_job_id)
            .expect("root job exists");
        assert_eq!(root_job.state, TransferState::Completed);
        let plan = cx
            .transfers()
            .plans
            .iter()
            .find(|p| p.id == plan_id)
            .expect("plan exists");
        assert_eq!(plan.state, TransferPlanState::Completed);
    });
}

fn temp_local_fixture(label: &str) -> (std::path::PathBuf, LocalPath) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "macsftp-fs-ops-{label}-{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    (
        dir.clone(),
        LocalPath::new(dir.to_string_lossy().into_owned()),
    )
}

#[gpui_kit::test]
fn upload_pasted_directory_after_source_pane_navigates_uses_directory_root(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("upload-navigated-source");
    let source = fixture.join("bundle");
    std::fs::create_dir_all(&source).expect("source directory fixture");
    let source_path = LocalPath::new(source.to_string_lossy().into_owned());
    workspace.update_in(&mut cx, |workspace, window, cx| {
        set_left_local_path(workspace, base, window, cx);
        connect_right_with(workspace, test_settings(), None, window, cx);
        let right_id = workspace.right_tab().expect("right tab").id;
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                RemoteEventScope::new(right_id, SessionId(1), 1),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
        workspace.state.focused_slot = PaneSlot::Left;
        workspace.begin_upload_between(
            DEFAULT_LOCAL_TAB_ID,
            right_id,
            vec![source_path.clone()],
            cx,
        );
    });
    let command = std::iter::from_fn(|| channels.command_rx.try_recv().ok())
        .find_map(|command| match command {
            AppCommand::StartTransfer(command) => Some(command),
            _ => None,
        })
        .expect("upload command");
    assert_eq!(
        command.destination,
        TransferEndpoint::Remote(RemotePath::new(TEST_REMOTE_ROOT))
    );
    assert!(
        matches!(command.sources.as_slice(), [TransferEndpoint::Local(path)] if path == &source_path)
    );
    let _result = std::fs::remove_dir_all(fixture);
}

#[gpui_kit::test]
fn local_directory_symlink_navigates_into_its_target(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("symlink-dir");
    let target = fixture.join("releases").join("2");
    std::fs::create_dir_all(&target).expect("target dir");
    std::fs::write(target.join("note.txt"), b"hi").expect("target file");
    let link = fixture.join("latest");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).expect("create directory symlink");
    #[cfg(not(unix))]
    return;

    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.left_tab().expect("left tab");
        let index = tab
            .local()
            .expect("local")
            .entries
            .iter()
            .position(|entry| entry.kind == FileKind::Symlink)
            .expect("the listing keeps the link typed as a symlink");
        workspace.open_entry_at(PaneSlot::Left, index, window, cx);
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.left_tab().expect("tab must exist");
        assert_eq!(
            tab.local()
                .expect("local")
                .path
                .as_ref()
                .map(LocalPath::as_str),
            Some(link.to_string_lossy().as_ref()),
            "the pane enters the link by its own path, not the target's"
        );
    });
}

#[gpui_kit::test]
fn local_file_symlink_is_not_opened_as_a_folder(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("symlink-file");
    std::fs::write(fixture.join("note.txt"), b"hi").expect("target file");
    let link = fixture.join("latest.txt");
    #[cfg(unix)]
    std::os::unix::fs::symlink(fixture.join("note.txt"), &link).expect("create file symlink");
    #[cfg(not(unix))]
    return;

    install_system_path_seams();
    OPENED_SYSTEM_PATHS.with(|paths| paths.borrow_mut().clear());

    set_local_path_and_wait(&workspace, &mut cx, base.clone());
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.left_tab().expect("left tab");
        let index = tab
            .local()
            .expect("local")
            .entries
            .iter()
            .position(|entry| entry.path.as_str() == link.to_string_lossy())
            .expect("link is listed");
        workspace.open_entry_at(PaneSlot::Left, index, window, cx);
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.left_tab().expect("tab must exist");
        assert_eq!(
            tab.local().expect("local").path.as_ref(),
            Some(&base),
            "a file link must not navigate"
        );
    });
    OPENED_SYSTEM_PATHS.with(|paths| {
        assert_eq!(
            *paths.borrow(),
            vec![link.to_string_lossy().to_string()],
            "a link to a file opens the file itself, following the link"
        );
    });
}

#[gpui_kit::test]
fn hidden_files_filtered_by_default(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("hidden-files");
    std::fs::write(fixture.join(".secret"), b"secret").expect("write hidden");
    std::fs::write(fixture.join("visible.txt"), b"ok").expect("write visible");

    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let tab = workspace.left_tab().expect("left tab");
        assert_eq!(
            tab.local().expect("local").entries.len(),
            2,
            "stored listing keeps every entry"
        );
        assert_eq!(
            workspace.entry_count(PaneSlot::Left),
            1,
            "dotfiles hidden by default"
        );
        let path = workspace
            .entry_path_at(PaneSlot::Left, 0)
            .expect("one visible path");
        match path {
            EntryPath::Local(local) => {
                assert!(
                    local.as_str().ends_with("visible.txt"),
                    "visible row should be visible.txt, got {}",
                    local.as_str()
                );
            }
            EntryPath::Remote(_) => panic!("local path expected"),
        }

        workspace.state.focused_slot = PaneSlot::Left;
        workspace.toggle_hidden_files(cx);
        assert!(
            workspace.left_tab().expect("left tab").show_hidden,
            "left tab toggle enables show_hidden on that tab"
        );
        assert!(
            !cx.resources().config.config().show_local_hidden_files,
            "per-tab toggle must not overwrite global config.json default"
        );
        assert!(
            !workspace.right_tab().expect("right tab").show_hidden,
            "left toggle leaves right tab hidden state unchanged"
        );
        assert_eq!(
            workspace.entry_count(PaneSlot::Left),
            2,
            "both entries after show_hidden"
        );

        workspace.toggle_hidden_files_for(PaneSlot::Right, cx);
        assert!(
            workspace.right_tab().expect("right tab").show_hidden,
            "right tab toggles independently"
        );
        workspace.toggle_hidden_files_for(PaneSlot::Right, cx);
        assert!(!workspace.right_tab().expect("right tab").show_hidden);
    });

    cx.dispatch_action(ToggleHiddenFiles);
    workspace.read_with(&cx, |workspace, _cx| {
        assert!(
            !workspace.left_tab().expect("left tab").show_hidden,
            "action toggles focused tab back to false"
        );
        assert_eq!(workspace.entry_count(PaneSlot::Left), 1);
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn explicit_filter_reduces_visible_local_entries(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("type-to-filter");
    std::fs::write(fixture.join("a.txt"), b"a").expect("write a");
    std::fs::write(fixture.join("b.txt"), b"b").expect("write b");

    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, _window, _cx| {
        assert_eq!(
            workspace.entry_count(PaneSlot::Left),
            2,
            "both files visible before filter"
        );

        workspace.left.filter.query = "a".into();
        workspace
            .left
            .filter
            .input
            .set_value(workspace.left.filter.query.clone());
        assert_eq!(
            workspace.entry_count(PaneSlot::Left),
            1,
            "filter query reduces to matching names"
        );
        let path = workspace
            .entry_path_at(PaneSlot::Left, 0)
            .expect("one match");
        match path {
            EntryPath::Local(local) => {
                assert!(
                    local.as_str().ends_with("a.txt"),
                    "matched a.txt, got {}",
                    local.as_str()
                );
            }
            EntryPath::Remote(_) => panic!("local path expected"),
        }
        assert_eq!(
            workspace.count_after_hidden(PaneSlot::Left),
            2,
            "total after hidden ignores name filter"
        );

        workspace.clear_filter(PaneSlot::Left);
        assert_eq!(
            workspace.entry_count(PaneSlot::Left),
            2,
            "clear restores full list"
        );
        assert!(!workspace.left.filter.is_active());
    });

    // cmd-f / FilterPane opens explicit focus without requiring a query.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_filter_pane(window, cx);
        assert!(workspace.left.filter.explicit_focus);
        assert!(workspace.left.filter.is_active());
        workspace.left.filter.query = "b".into();
        assert_eq!(workspace.entry_count(PaneSlot::Left), 1);
    });
    cx.dispatch_action(FilterPane);
    workspace.read_with(&cx, |workspace, _cx| {
        assert!(
            workspace.left.filter.explicit_focus,
            "FilterPane action sets explicit_focus"
        );
    });

    // Tab switch clears filters.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_new_tab(window, cx);
        assert!(!workspace.left.filter.is_active());
        assert!(!workspace.right.filter.is_active());
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

/// Type one printable key through the real key path (`key_char` is set the
/// way the platform sets it for letters).
fn type_letter(cx: &mut VisualTestContext, key: &str) {
    let mut keystroke = gpui_kit::Keystroke::parse_with_os(key, gpui_kit::OperatingSystem::Mac)
        .expect("printable key parses");
    keystroke.key_char = Some(key.to_string());
    cx.simulate_event(gpui_kit::KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_event(gpui_kit::KeyUpEvent { keystroke });
}

fn selected_local_name(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> String {
    workspace.read_with(cx, |workspace, _cx| {
        let index = workspace
            .selected_index(PaneSlot::Left)
            .expect("a local row is selected");
        match workspace
            .entry_path_at(PaneSlot::Left, index)
            .expect("the selected row maps to a path")
        {
            EntryPath::Local(path) => path
                .as_str()
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string(),
            EntryPath::Remote(_) => panic!("local path expected"),
        }
    })
}

fn type_select_prefix(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
    typed: &str,
    now: Instant,
) {
    workspace.update_in(cx, |workspace, _window, cx| {
        workspace.extend_type_select(PaneSlot::Left, typed, now, cx);
    });
}

#[gpui_kit::test]
fn typing_letters_jumps_selection_without_filtering(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("type-select-keys");
    std::fs::write(fixture.join("alpha.txt"), b"a").expect("write alpha");
    std::fs::write(fixture.join("beta.txt"), b"b").expect("write beta");
    std::fs::write(fixture.join("brand.txt"), b"c").expect("write brand");

    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });

    type_letter(&mut cx, "b");

    assert_eq!(
        selected_local_name(&workspace, &cx),
        "beta.txt",
        "a typed letter selects the first matching entry"
    );
    workspace.read_with(&cx, |workspace, _cx| {
        assert_eq!(
            workspace.entry_count(PaneSlot::Left),
            3,
            "type-select must not narrow the list"
        );
        assert!(
            workspace.filter_query(PaneSlot::Left).is_empty(),
            "type-select must not fill the filter field"
        );
    });
    cx.update(|window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find(("left-file-row", 1usize)).selected(),
            Some(true),
            "the jumped row reports its selection to accessibility"
        );
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn type_select_accumulates_the_prefix_and_cycles_matches(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("type-select-prefix");
    std::fs::write(fixture.join("alpha.txt"), b"a").expect("write alpha");
    std::fs::write(fixture.join("beta.txt"), b"b").expect("write beta");
    std::fs::write(fixture.join("brand.txt"), b"c").expect("write brand");

    set_local_path_and_wait(&workspace, &mut cx, base);
    let start = Instant::now();

    type_select_prefix(&workspace, &mut cx, "b", start);
    assert_eq!(selected_local_name(&workspace, &cx), "beta.txt");

    // "br" continues the same session while the keystrokes stay close.
    type_select_prefix(&workspace, &mut cx, "r", start + Duration::from_millis(50));
    assert_eq!(
        selected_local_name(&workspace, &cx),
        "brand.txt",
        "letters typed in quick succession extend one prefix"
    );

    // A pause starts a new prefix; the same letter then scans past the
    // current row to the next match.
    type_select_prefix(
        &workspace,
        &mut cx,
        "b",
        start + Duration::from_millis(2000),
    );
    assert_eq!(
        selected_local_name(&workspace, &cx),
        "beta.txt",
        "a stale prefix restarts and scans past the selected row"
    );

    // Nothing matches "bz", so the session falls back to the typed letter.
    type_select_prefix(
        &workspace,
        &mut cx,
        "z",
        start + Duration::from_millis(2100),
    );
    assert_eq!(
        selected_local_name(&workspace, &cx),
        "beta.txt",
        "unmatched prefixes leave the selection alone"
    );
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.pane_type_select(PaneSlot::Left).prefix(),
            "z",
            "an unmatched prefix restarts on the character just typed"
        );
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn file_list_rows_header_and_status_bar_expose_a11y_roles(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("a11y-roles");
    std::fs::write(fixture.join("alpha.txt"), b"a").expect("write alpha");
    std::fs::create_dir(fixture.join("docs")).expect("create docs");

    set_local_path_and_wait(&workspace, &mut cx, base);
    cx.update(|window, cx| {
        window.render_frame(cx);

        let folder = window.find(("left-file-row", 0usize));
        let folder_label = folder.label().expect("folder rows expose a label");
        assert!(
            folder_label.contains("docs") && folder_label.contains(", folder"),
            "folders sort first and read as folders: {folder_label}"
        );

        let row = window.find(("left-file-row", 1usize));
        assert_eq!(row.role(), Some(gpui_kit::Role::ListItem));
        let row_label = row.label().expect("rows expose a label");
        assert!(
            row_label.contains("alpha.txt") && row_label.contains(", file"),
            "row label names the entry and its kind: {row_label}"
        );

        let list = window.find("left-file-list");
        assert_eq!(list.role(), Some(gpui_kit::Role::List));
        assert_eq!(list.label(), Some("Left local files"));

        let header = window
            .within("left-file-pane")
            .find_all_by_role(gpui_kit::Role::Button)
            .into_iter()
            .find(|element| {
                element
                    .label()
                    .is_some_and(|label| label.starts_with("Sort by Name"))
            })
            .expect("Name sort control is accessible");
        assert_eq!(header.role(), Some(gpui_kit::Role::Button));
        let header_label = header.label().expect("sort columns expose a label");
        assert!(
            header_label.starts_with("Sort by Name"),
            "sort column label: {header_label}"
        );

        let status = window.find("status-bar");
        assert_eq!(status.role(), Some(gpui_kit::Role::Status));
        let status_label = status.label().expect("the status bar exposes a label");
        assert!(
            status_label.contains("Local"),
            "status label carries the focused pane state: {status_label}"
        );
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn local_directory_respects_tab_sort_by_size(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("macsftp-sort-{}-{}", std::process::id(), seq));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("big.bin"), vec![0u8; 100]).unwrap();
        std::fs::write(dir.join("small.bin"), vec![0u8; 1]).unwrap();
        (
            dir.clone(),
            LocalPath::new(dir.to_string_lossy().into_owned()),
        )
    };
    workspace.update_in(&mut cx, |workspace, _window, _cx| {
        if let Some(tab) = workspace.left_tab_mut() {
            tab.sort.field = FileSortField::Size;
            tab.sort.direction = SortDirection::Ascending;
        }
    });
    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.read_with(&cx, |workspace, _| {
        let names: Vec<_> = workspace
            .left_tab()
            .unwrap()
            .local()
            .unwrap()
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        // directories_first: only files here — small before big when ascending size
        let small_i = names.iter().position(|n| *n == "small.bin").unwrap();
        let big_i = names.iter().position(|n| *n == "big.bin").unwrap();
        assert!(small_i < big_i, "expected size ascending, got {names:?}");
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn sort_actions_set_field_and_direction_explicitly(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    // The default sort is Name ascending. An explicit command is a no-op
    // there, where the column header's click-to-toggle would flip to Z→A.
    cx.dispatch_action(SortByNameAscending);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        let sort = &workspace.left_tab().unwrap().sort;
        assert_eq!(sort.field, FileSortField::Name);
        assert_eq!(sort.direction, SortDirection::Ascending);
    });

    let (fixture, base) = temp_local_fixture("sort-actions");
    std::fs::write(fixture.join("alpha.txt"), b"a").unwrap();
    std::fs::write(fixture.join("beta.txt"), b"12345").unwrap();
    cx.dispatch_action(SortBySizeDescending);
    cx.run_until_parked();
    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.read_with(&cx, |workspace, _| {
        let sort = &workspace.left_tab().unwrap().sort;
        assert_eq!(sort.field, FileSortField::Size);
        assert_eq!(sort.direction, SortDirection::Descending);
        let names: Vec<_> = workspace
            .left_tab()
            .unwrap()
            .local()
            .unwrap()
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["beta.txt", "alpha.txt"], "largest first");
    });

    // Dispatching again re-sorts the listing in place, not just the state.
    cx.dispatch_action(SortBySizeAscending);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        let names: Vec<_> = workspace
            .left_tab()
            .unwrap()
            .local()
            .unwrap()
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["alpha.txt", "beta.txt"], "smallest first");
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn window_title_follows_the_active_tab(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        // Fresh window has Left = Local and Right = Empty; Empty side is omitted.
        let left_title = workspace.left_tab().unwrap().title.clone();
        assert_eq!(workspace.window_title(), left_title);

        // When Right becomes Remote, window title shows "LeftTitle — RightTitle".
        let right = workspace.right_tab_mut().unwrap();
        right.switch_to_remote("example.com".to_string(), false);
        assert_eq!(
            workspace.window_title(),
            format!("{left_title} — example.com")
        );

        // Switching both active tabs to Empty falls back to crate::APP_NAME.
        let left_id = workspace.left_tab().unwrap().id;
        let right_id = workspace.right_tab().unwrap().id;
        workspace.switch_tab_to_empty(left_id, window, cx);
        assert_eq!(workspace.window_title(), "example.com");
        workspace.switch_tab_to_empty(right_id, window, cx);
        assert_eq!(workspace.window_title(), crate::APP_NAME);
    });
}

#[gpui_kit::test]
fn apply_sort_field_toggles_direction_on_same_column(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    workspace.update(&mut cx, |workspace, cx| {
        workspace.apply_sort_field(FileSortField::Name, cx);
        // default was already Name Ascending → becomes Descending
        assert_eq!(
            workspace.left_tab().unwrap().sort.direction,
            SortDirection::Descending
        );
        workspace.apply_sort_field(FileSortField::Size, cx);
        let sort = &workspace.left_tab().unwrap().sort;
        assert_eq!(sort.field, FileSortField::Size);
        assert_eq!(sort.direction, SortDirection::Ascending);
    });
}

#[gpui_kit::test]
fn delete_confirm_modal_lists_selection_and_dir_warning(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("delete-confirm");
    std::fs::write(fixture.join("a.txt"), b"a").expect("file");
    std::fs::create_dir(fixture.join("subdir")).expect("dir");

    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let paths: Vec<EntryPath> = workspace
            .left_tab()
            .expect("tab")
            .local()
            .expect("local")
            .entries
            .iter()
            .map(|e| EntryPath::Local(e.path.clone()))
            .collect();
        if let Some(tab) = workspace.left_tab_mut() {
            tab.selection.selected_paths = paths;
        }
        workspace.state.focused_slot = PaneSlot::Left;
        workspace.request_delete_selection(window, cx);
        let confirm = workspace
            .modal_inputs
            .delete_confirm
            .as_ref()
            .expect("confirm modal open");
        assert_eq!(confirm.entries.len(), 2);
        assert!(confirm.entries.iter().any(|e| e.is_dir));
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn dont_ask_again_persists_and_skips_next_confirm(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("dont-ask");
    std::fs::write(fixture.join("gone.txt"), b"x").expect("file");

    set_local_path_and_wait(&workspace, &mut cx, base.clone());
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let path = workspace
            .left_tab()
            .expect("tab")
            .local()
            .expect("local")
            .entries
            .iter()
            .find(|e| e.name == "gone.txt")
            .map(|e| e.path.clone())
            .expect("gone.txt");
        if let Some(tab) = workspace.left_tab_mut() {
            tab.selection.selected_paths = vec![EntryPath::Local(path)];
        }
        workspace.state.focused_slot = PaneSlot::Left;
        workspace.request_delete_selection(window, cx);
        if let Some(state) = &mut workspace.modal_inputs.delete_confirm {
            state.dont_ask_again = true;
        }
        workspace.confirm_delete(window, cx);
        assert!(
            !cx.resources().config.config().confirm_delete,
            "confirm_delete should persist false"
        );
    });
    cx.run_until_parked();
    assert!(!fixture.join("gone.txt").exists());

    // Create another file and delete without modal.
    std::fs::write(fixture.join("second.txt"), b"y").expect("second");
    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let path = workspace
            .left_tab()
            .expect("tab")
            .local()
            .expect("local")
            .entries
            .iter()
            .find(|e| e.name == "second.txt")
            .map(|e| e.path.clone())
            .expect("second.txt");
        if let Some(tab) = workspace.left_tab_mut() {
            tab.selection.selected_paths = vec![EntryPath::Local(path)];
        }
        workspace.request_delete_selection(window, cx);
        assert!(workspace.modal_inputs.delete_confirm.is_none());
    });
    cx.run_until_parked();
    assert!(!fixture.join("second.txt").exists());
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn local_new_folder_and_rename_via_inline_edit(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("inline-edit");

    set_local_path_and_wait(&workspace, &mut cx, base.clone());
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.state.focused_slot = PaneSlot::Left;
        workspace.begin_new_folder(window, cx);
        if let Some(edit) = &mut workspace.modal_inputs.inline_edit {
            edit.input.set_value("Created Folder");
        }
        workspace.submit_inline_edit(window, cx);
    });
    cx.run_until_parked();
    assert!(fixture.join("Created Folder").is_dir());

    // Reload so listing includes the new folder, then rename it.
    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let path = workspace
            .left_tab()
            .expect("tab")
            .local()
            .expect("local")
            .entries
            .iter()
            .find(|e| e.name == "Created Folder")
            .map(|e| e.path.clone())
            .expect("folder entry");
        if let Some(tab) = workspace.left_tab_mut() {
            tab.selection.selected_paths = vec![EntryPath::Local(path)];
        }
        workspace.begin_rename_selection(window, cx);
        if let Some(edit) = &mut workspace.modal_inputs.inline_edit {
            edit.input.set_value("Renamed Folder");
        }
        workspace.submit_inline_edit(window, cx);
    });
    cx.run_until_parked();
    assert!(!fixture.join("Created Folder").exists());
    assert!(fixture.join("Renamed Folder").is_dir());
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn fs_operation_failed_sets_pane_error(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.right_tab_mut().expect("right tab");
        tab.switch_to_remote("srv", false);
        let tab_id = tab.id;
        let epoch = tab.session_epoch;
        workspace.handle_window_event(
            WindowEvent::FsOperationFailed {
                scope: macsftp_core::FsScope::Remote {
                    tab_id,
                    session_epoch: epoch,
                },
                failure: UserFacingError::new(
                    ErrorCode::PermissionDenied,
                    "The item couldn’t be deleted.",
                    "You don’t have permission.",
                ),
            },
            window,
            cx,
        );
        assert!(
            workspace
                .status_message
                .as_ref()
                .is_some_and(|m| m.contains("The item couldn’t be deleted."))
        );
    });
}

#[gpui_kit::test]
fn status_bar_selection_count_tracks_focused_pane(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("status-selection");
    std::fs::write(fixture.join("a.txt"), b"a").expect("file a");
    std::fs::write(fixture.join("b.txt"), b"b").expect("file b");
    std::fs::write(fixture.join("c.txt"), b"c").expect("file c");

    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, _window, _cx| {
        let local_paths: Vec<EntryPath> = workspace
            .left_tab()
            .expect("left tab")
            .local()
            .expect("local")
            .entries
            .iter()
            .take(2)
            .map(|entry| EntryPath::Local(entry.path.clone()))
            .collect();
        assert_eq!(local_paths.len(), 2);

        if let Some(tab) = workspace.left_tab_mut() {
            tab.selection.selected_paths = local_paths.clone();
        }
        if let Some(right) = workspace.right_tab_mut() {
            right.switch_to_remote("srv", false);
            right.selection.selected_paths = vec![EntryPath::Remote(RemotePath::new(format!(
                "{TEST_REMOTE_ROOT}/remote-only.txt"
            )))];
        }

        workspace.state.focused_slot = PaneSlot::Left;
        assert_eq!(
            workspace.focused_selection_count(),
            2,
            "left focus should count only left selections"
        );

        workspace.state.focused_slot = PaneSlot::Right;
        assert_eq!(
            workspace.focused_selection_count(),
            1,
            "right focus should count only right selections"
        );

        if let Some(tab) = workspace.right_tab_mut() {
            tab.selection.selected_paths.clear();
        }
        assert_eq!(workspace.focused_selection_count(), 0);
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn activate_tab_updates_mru_front(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    // Left starts with TabId(1); NewTab adds TabId(3) and TabId(4) to Left.
    cx.dispatch_action(NewTab);
    cx.dispatch_action(NewTab);
    workspace.read_with(&cx, |ws, _| {
        assert_eq!(ws.state.left.recent_tabs().first(), Some(&TabId(4)));
        assert_eq!(
            ws.state.left.recent_tabs(),
            vec![TabId(4), TabId(3), TabId(1)]
        );
    });

    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.activate_tab(TabId(3), window, cx);
    });
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.activate_tab(TabId(4), window, cx);
    });
    workspace.read_with(&cx, |ws, _| {
        assert_eq!(
            ws.state.left.recent_tabs()[0],
            TabId(4),
            "most recent activation is front"
        );
        let pos3 = ws
            .state
            .left
            .recent_tabs()
            .iter()
            .position(|id| *id == TabId(3))
            .expect("tab 3 stays in mru");
        let pos1 = ws
            .state
            .left
            .recent_tabs()
            .iter()
            .position(|id| *id == TabId(1))
            .expect("tab 1 stays in mru");
        assert!(pos3 < pos1, "tab 3 was activated more recently than tab 1");
    });
}

#[gpui_kit::test]
fn cmd_shift_tab_still_creation_order(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    cx.dispatch_action(NewTab); // left: 1, 3 active 3
    cx.dispatch_action(NewTab); // left: 1, 3, 4 active 4
    // Scramble MRU so it differs from creation order: activate 1, then 4.
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.activate_tab(TabId(1), window, cx);
    });
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.activate_tab(TabId(4), window, cx);
    });
    workspace.read_with(&cx, |ws, _| {
        assert_eq!(
            ws.state.left.recent_tabs(),
            vec![TabId(4), TabId(1), TabId(3)]
        );
        assert_eq!(ws.state.left.active_tab_id(), Some(TabId(4)));
    });

    // From tab 1 in creation order: ActivateNextTab → tab 3 (not MRU next).
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.activate_tab(TabId(1), window, cx);
    });
    cx.dispatch_action(ActivateNextTab);
    workspace.read_with(&cx, |ws, _| {
        assert_eq!(
            ws.state.left.active_tab_id(),
            Some(TabId(3)),
            "cmd-shift-] must walk creation order, not MRU"
        );
    });
}

#[gpui_kit::test]
fn close_tab_removes_from_mru(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    cx.dispatch_action(NewTab); // TabId(3)
    cx.dispatch_action(NewTab); // TabId(4)
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.activate_tab(TabId(3), window, cx);
    });
    workspace.read_with(&cx, |ws, _| {
        assert!(ws.state.left.recent_tabs().contains(&TabId(4)));
    });
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.close_tab_by_id(TabId(4), window, cx);
    });
    workspace.read_with(&cx, |ws, _| {
        assert!(!ws.state.left.recent_tabs().contains(&TabId(4)));
        assert_eq!(ws.state.left.recent_tabs().len(), 2);
    });
}

#[gpui_kit::test]
fn close_tab_tears_down_its_edit_sessions_and_temp_dir(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    cx.dispatch_action(NewTab); // TabId(3)

    // A real temp dir on disk so the cleanup has something to remove,
    // mirroring production's `<edits>/<run>/<id>/<file>` layout.
    let (session_dir, temp_path) = write_unique_temp_file("close-tab", "doc.txt", b"edited");

    let id = workspace.update_in(&mut cx, |_ws, _window, cx| {
        let id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            tab_id: TabId(3),
            profile_id: ProfileId(1),
            remote_snapshot: RemoteSnapshot {
                size: Some(6),
                modified_at: None,
            },
            ..edit_session_fixture(id, RemotePath::new("/srv/doc.txt"), temp_path.clone())
        });
        id
    });

    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.close_tab_by_id(TabId(3), window, cx);
    });

    workspace.read_with(&cx, |_ws, cx| {
        assert!(
            cx.resources().edit_sessions.session(id).is_none(),
            "closing a tab must remove its edit sessions so re-edit is not blocked"
        );
    });
    assert!(
        !session_dir.exists(),
        "closing a tab must delete its edit session's temp directory"
    );
    std::fs::remove_dir_all(&session_dir).ok();
}

#[gpui_kit::test]
fn window_closed_callback_reaps_orphaned_edit_session(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    let app = cx.cx.clone();
    cx.update(|_window, cx| {
        cx.on_window_closed(|cx, _| crate::workspace::cleanup_orphaned_edit_sessions(cx))
            .detach();
    });
    let (session_dir, temp_path) =
        write_unique_temp_file("close-window-edit", "doc.txt", b"edited");
    let id = workspace.update_in(&mut cx, |_workspace, _window, cx| {
        let id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            profile_id: ProfileId(1),
            remote_snapshot: RemoteSnapshot {
                size: Some(6),
                modified_at: None,
            },
            ..edit_session_fixture(id, RemotePath::new("/srv/doc.txt"), temp_path)
        });
        id
    });

    workspace.update_in(&mut cx, |_workspace, window, _cx| window.remove_window());

    assert!(
        app.read(|cx| cx.resources().edit_sessions.session(id).is_none()),
        "the real window-close callback must remove orphaned edit sessions"
    );
    assert!(!session_dir.exists());
}

#[gpui_kit::test]
fn close_active_tab_touches_mru_with_new_active(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    cx.dispatch_action(NewTab); // left mru: 3, 1
    cx.dispatch_action(NewTab); // left mru: 4, 3, 1; active 4
    workspace.update_in(&mut cx, |ws, window, cx| {
        assert_eq!(ws.state.left.active_tab_id(), Some(TabId(4)));
        assert_eq!(ws.state.left.recent_tabs()[0], TabId(4));
        ws.close_tab_by_id(TabId(4), window, cx);
        let active = ws.state.left.active_tab_id().expect("a tab remains");
        assert_ne!(active, TabId(4));
        assert_eq!(
            ws.state.left.recent_tabs().first().copied(),
            Some(active),
            "after closing the active tab, MRU front must match the new active tab"
        );
    });
}

#[gpui_kit::test]
fn tab_switcher_next_and_enter_activates_mru(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    cx.dispatch_action(NewTab); // left mru: 3, 1
    cx.dispatch_action(NewTab); // left mru: 4, 3, 1 active 4
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.tab_switcher_next(window, cx);
        assert!(ws.tab_switcher.open);
        assert_eq!(ws.tab_switcher.index, 1, "first open starts at MRU[1]");
        assert_eq!(ws.state.left.recent_tabs()[1], TabId(3));
        ws.confirm_tab_switcher(window, cx);
        assert!(!ws.tab_switcher.open);
        assert_eq!(ws.state.left.active_tab_id(), Some(TabId(3)));
        assert_eq!(ws.state.left.recent_tabs()[0], TabId(3));
    });
}

#[gpui_kit::test]
fn tab_switcher_esc_cancels_without_switch(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    cx.dispatch_action(NewTab); // TabId(3)
    cx.dispatch_action(NewTab); // TabId(4) active
    workspace.update_in(&mut cx, |ws, window, cx| {
        assert_eq!(ws.state.left.active_tab_id(), Some(TabId(4)));
        ws.tab_switcher_next(window, cx);
        assert_eq!(ws.tab_switcher.index, 1);
        ws.cancel_active_modal(window, cx);
        assert!(!ws.tab_switcher.open);
        assert_eq!(
            ws.state.left.active_tab_id(),
            Some(TabId(4)),
            "Esc must not change the active tab"
        );
    });
}

#[gpui_kit::test]
fn overflowing_tab_switcher_renders_custom_scrollbar(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    for _ in 0..20 {
        cx.dispatch_action(NewTab);
    }
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.tab_switcher_next(window, cx);
    });
    cx.run_until_parked();
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));

    let track = cx
        .debug_bounds("tab-switcher-scrollbar")
        .expect("an overflowing tab switcher must render the custom scrollbar track");
    let thumb = cx
        .debug_bounds("tab-switcher-scrollbar-thumb")
        .expect("an overflowing tab switcher must render the custom scrollbar thumb");
    assert!(track.contains(&thumb.center()));
}

#[gpui_kit::test]
fn cancel_modal_closes_palette_before_switcher(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    cx.dispatch_action(NewTab);
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.tab_switcher_next(window, cx);
        assert!(ws.tab_switcher.open);
        ws.open_command_palette(window, cx);
        assert!(ws.palette.open);
        ws.cancel_active_modal(window, cx);
        assert!(!ws.palette.open, "palette closes first");
        assert!(ws.tab_switcher.open, "switcher remains until next Esc");
        ws.cancel_active_modal(window, cx);
        assert!(!ws.tab_switcher.open);
    });
}

#[gpui_kit::test]
fn command_palette_keeps_focus_above_open_profile_picker(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    cx.simulate_resize(size(px(900.0), px(600.0)));
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
    });
    cx.run_until_parked();

    let trigger = cx
        .debug_bounds("profile-picker-trigger")
        .expect("profile picker trigger is rendered");
    cx.simulate_mouse_down(
        trigger.center(),
        gpui_kit::MouseButton::Left,
        Default::default(),
    );
    cx.simulate_mouse_up(
        trigger.center(),
        gpui_kit::MouseButton::Left,
        Default::default(),
    );
    cx.run_until_parked();
    assert!(workspace.read_with(&cx, |workspace, _| {
        workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("connect form opens")
            .profile_picker_open
    }));

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_command_palette(window, cx);
    });
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.prepare_text_inputs(window, cx);
        assert!(
            workspace.text_inputs[&crate::workspace::TextInputTarget::CommandPalette]
                .is_focused(window, cx),
            "palette input must actually own focus before connect inputs are prepared again"
        );
        workspace.prepare_connect_inputs(window, cx);
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::CommandPalette)
        );
        assert!(
            workspace.text_inputs[&crate::workspace::TextInputTarget::CommandPalette]
                .is_focused(window, cx),
            "profile picker preparation must preserve palette focus"
        );
    });
}

#[gpui_kit::test]
fn command_palette_filters_and_runs_new_tab(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    workspace.update_in(&mut cx, |ws, window, cx| {
        assert_eq!(ws.state.left.tabs().len(), 1);
        ws.open_command_palette(window, cx);
        assert!(ws.palette.open);
        ws.palette.input.set_value("new tab");
        // rebuild selection to first hit
        ws.palette.selected = 0;
        ws.execute_palette_selected(window, cx);
        assert!(!ws.palette.open);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |ws, _| {
        assert_eq!(ws.state.left.tabs().len(), 2);
    });
}

#[gpui_kit::test]
fn command_palette_manage_profiles_opens_profiles_section(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.open_command_palette(window, cx);
        ws.palette.input.set_value("manage profiles");
        ws.palette.selected = 0;
        ws.execute_palette_selected(window, cx);
        assert!(!ws.palette.open);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |ws, _| {
        assert_eq!(ws.surface, WorkspaceSurface::Settings);
        assert_eq!(ws.settings.section, SettingsSection::Profiles);
    });
}

#[gpui_kit::test]
fn palette_surface_switch_uses_the_action_guard(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.open_go_to_path(window, cx);
        assert!(ws.go_to_path.open);

        ws.open_command_palette(window, cx);
        ws.palette.input.set_value("settings");
        ws.palette.selected = 0;
        assert_eq!(ws.filtered_palette_commands()[0].id, "OpenSettings");
        ws.execute_palette_selected(window, cx);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |ws, _| {
        assert_eq!(
            ws.surface,
            WorkspaceSurface::Files,
            "an open modal blocks the surface switch"
        );
        assert!(ws.go_to_path.open, "the modal stays open");
    });

    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.cancel_active_modal(window, cx);
        assert!(!ws.go_to_path.open);

        ws.open_command_palette(window, cx);
        ws.palette.input.set_value("settings");
        ws.palette.selected = 0;
        ws.execute_palette_selected(window, cx);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |ws, _| {
        assert_eq!(ws.surface, WorkspaceSurface::Settings);
        assert_eq!(ws.settings.section, SettingsSection::General);
    });
}

#[gpui_kit::test]
fn palette_runs_from_the_settings_surface(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.surface = WorkspaceSurface::Settings;
        assert!(ws.transfer_drawer.open, "the drawer ships open");
        ws.open_command_palette(window, cx);
        ws.palette.input.set_value("show transfers");
        ws.palette.selected = 0;
        ws.execute_palette_selected(window, cx);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |ws, _| {
        assert!(!ws.transfer_drawer.open, "the row toggled the drawer");
        assert_eq!(ws.surface, WorkspaceSurface::Settings);
    });
}

#[gpui_kit::test]
fn command_palette_esc_closes_before_other_modals(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.open_go_to_path(window, cx);
        assert!(ws.go_to_path.open);
        ws.open_command_palette(window, cx);
        assert!(ws.palette.open);
        ws.cancel_active_modal(window, cx);
        assert!(!ws.palette.open, "Esc closes palette first");
        assert!(ws.go_to_path.open, "underlying go-to-path stays open");
        ws.cancel_active_modal(window, cx);
        assert!(!ws.go_to_path.open);
    });
}

#[gpui_kit::test]
fn show_in_finder_without_a_local_selection_says_so(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("show-in-finder");
    set_local_path_and_wait(&workspace, &mut cx, base);

    workspace.update_in(&mut cx, |ws, window, cx| {
        assert!(
            ws.selected_index(PaneSlot::Left).is_none(),
            "the fixture folder is empty"
        );
        ws.open_command_palette(window, cx);
        ws.palette.input.set_value("show in finder");
        ws.palette.selected = 0;
        ws.execute_palette_selected(window, cx);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |ws, _| {
        assert_eq!(
            ws.status_message_for_test().as_deref(),
            Some("Select one file or folder to show in Finder.")
        );
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn restore_session_rebuilds_tabs_without_connect(cx: &mut TestAppContext) {
    let app_paths = temp_app_paths();
    let mut store = SessionStore::open_or_empty(app_paths.session_file.clone());
    store.replace(SessionFile {
        version: SessionFile::CURRENT_VERSION,
        active_window_index: 0,
        windows: vec![SessionWindowSnapshot {
            pane_split_ratio: None,
            transfer_drawer_height: None,
            id: WindowSessionId(9),
            left_pane: SessionPaneGroupSnapshot {
                active_tab_index: 0,
                tabs: vec![SessionTabSnapshot {
                    kind: SessionTabKind::Local,
                    title: "local-dir".into(),
                    profile_id: None,
                    host: String::new(),
                    port: 0,
                    username: String::new(),
                    path: Some("/tmp".into()),
                    sort: Default::default(),
                    show_hidden: true,
                }],
            },
            right_pane: SessionPaneGroupSnapshot {
                active_tab_index: 1,
                tabs: vec![
                    SessionTabSnapshot {
                        kind: SessionTabKind::Remote,
                        title: "alpha.example".into(),
                        profile_id: Some(3),
                        host: "alpha.example".into(),
                        port: 22,
                        username: "alice".into(),
                        path: Some("/home/alice/proj".into()),
                        sort: Default::default(),
                        show_hidden: false,
                    },
                    SessionTabSnapshot {
                        kind: SessionTabKind::Remote,
                        title: "beta.example".into(),
                        profile_id: None,
                        host: "beta.example".into(),
                        port: 2222,
                        username: "bob".into(),
                        path: Some("/var/www".into()),
                        sort: Default::default(),
                        show_hidden: false,
                    },
                    SessionTabSnapshot {
                        kind: SessionTabKind::Remote,
                        title: "gamma.example".into(),
                        profile_id: None,
                        host: "gamma.example".into(),
                        port: 22,
                        username: "carol".into(),
                        path: None,
                        sort: Default::default(),
                        show_hidden: false,
                    },
                ],
            },
        }],
    });
    store
        .save()
        .expect("session.json must save for restore test");

    let (workspace, cx, channels) = init_workspace_with_paths(cx, app_paths, true);

    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.left.tabs().len(), 1);
        assert!(workspace.state.left.tabs()[0].show_hidden);
        assert_eq!(workspace.state.right.tabs().len(), 3);
        let right_tabs = workspace.state.right.tabs();
        assert_eq!(right_tabs[0].title, "alpha.example");
        assert_eq!(right_tabs[1].title, "beta.example");
        assert_eq!(right_tabs[2].title, "gamma.example");
        assert_eq!(
            right_tabs[0].remote().expect("remote").profile_id,
            Some(ProfileId(3))
        );
        assert_eq!(
            right_tabs[0].remote().expect("remote").pane.path,
            Some(RemotePath::new("/home/alice/proj"))
        );
        assert_eq!(
            right_tabs[1].remote().expect("remote").pane.path,
            Some(RemotePath::new("/var/www"))
        );
        for tab in right_tabs {
            assert_eq!(
                tab.remote().expect("remote").connection,
                ConnectionState::Empty,
                "restored tabs must not auto-connect"
            );
        }
        assert_eq!(
            workspace.state.right.active_tab_id(),
            Some(right_tabs[1].id),
            "active_tab_index 1 selects the second restored right tab"
        );
        assert_eq!(
            workspace.state.right.recent_tabs(),
            &[right_tabs[1].id, right_tabs[2].id, right_tabs[0].id],
            "restore promotes the active tab after rebuilding recent order"
        );
    });

    assert!(
        channels.command_rx.try_recv().is_err(),
        "restore must not enqueue ConnectTab or any other command"
    );
}

#[gpui_kit::test]
fn build_session_snapshot_round_trips_active_tab_and_paths(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        {
            let left = workspace.left_tab_mut().expect("default left tab");
            left.title = "local-a".into();
            left.local_mut().expect("local").path = Some(LocalPath::new("/tmp/local-a"));
            left.show_hidden = true;
        }
        {
            let right = workspace.right_tab_mut().expect("default right tab");
            right.switch_to_remote("first-host", false);
            let remote = right.remote_mut().expect("remote");
            remote.profile_id = Some(ProfileId(9));
            remote.pane.path = Some(RemotePath::new("/home/a"));
        }
        workspace.open_new_tab_in(PaneSlot::Right, window, cx);
        {
            let right2 = workspace.right_tab_mut().expect("second right tab");
            right2.switch_to_remote("second-host", true);
            right2.remote_mut().expect("remote").pane.path = Some(RemotePath::new("/home/b"));
        }
        let first_right_id = workspace.state.right.tabs()[0].id;
        workspace.activate_tab_in(PaneSlot::Right, first_right_id, window, cx);

        let snapshot = workspace.build_session_snapshot();
        assert_eq!(snapshot.left_pane.active_tab_index, 0);
        assert_eq!(snapshot.left_pane.tabs.len(), 1);
        assert_eq!(snapshot.left_pane.tabs[0].kind, SessionTabKind::Local);
        assert_eq!(
            snapshot.left_pane.tabs[0].path.as_deref(),
            Some("/tmp/local-a")
        );
        assert!(snapshot.left_pane.tabs[0].show_hidden);

        assert_eq!(snapshot.right_pane.active_tab_index, 0);
        assert_eq!(snapshot.right_pane.tabs.len(), 2);
        assert_eq!(snapshot.right_pane.tabs[0].kind, SessionTabKind::Remote);
        assert_eq!(snapshot.right_pane.tabs[0].title, "first-host");
        assert_eq!(snapshot.right_pane.tabs[0].profile_id, Some(9));
        assert_eq!(snapshot.right_pane.tabs[0].path.as_deref(), Some("/home/a"));
        assert_eq!(snapshot.right_pane.tabs[1].title, "second-host");
        assert_eq!(snapshot.right_pane.tabs[1].path.as_deref(), Some("/home/b"));
        assert!(snapshot.right_pane.tabs[1].show_hidden);
    });
}

#[gpui_kit::test]
fn session_snapshot_never_persists_credentials(cx: &mut TestAppContext) {
    let app_paths = temp_app_paths();
    let session_path = app_paths.session_file.clone();
    let (workspace, mut cx, _channels) = init_workspace_with_paths(cx, app_paths, false);

    workspace.update_in(&mut cx, |workspace, _window, _cx| {
        let tab = workspace.right_tab_mut().expect("default right tab");
        tab.switch_to_remote("saved-host", false);
        tab.remote_mut().expect("remote").connection_settings =
            Some(Box::new(ConnectionSettings {
                host: "saved-host".into(),
                port: 2222,
                username: "deploy".into(),
                auth: AuthCredential::Password {
                    password: "not-persisted".into(),
                },
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            }));
        SessionFile {
            version: SessionFile::CURRENT_VERSION,
            active_window_index: 0,
            windows: vec![workspace.build_session_snapshot()],
        }
        .save(&session_path)
        .expect("session snapshot should save");
    });

    let raw = std::fs::read_to_string(session_path.as_str()).expect("read session.json");
    assert!(
        !raw.contains("not-persisted"),
        "password must never appear in session.json: {raw}"
    );
}

/// App-level wiring: after workspace init, `SharedTransfers.rates` is
/// reachable via `ActiveTransfers` and produces speed from observes.
#[gpui_kit::test]
fn rate_book_observe_produces_speed_snapshot(cx: &mut TestAppContext) {
    use std::time::{Duration, Instant};

    let (workspace, mut cx, _channels) = init_workspace(cx);
    let transfer_id = TransferId(7);
    let t0 = Instant::now();

    workspace.update(&mut cx, |_workspace, cx| {
        cx.observe_transfer_rate(transfer_id, 0, t0);
        cx.observe_transfer_rate(transfer_id, 1_000_000, t0 + Duration::from_secs(1));
        let snap = cx.rates().snapshot(
            transfer_id,
            1_000_000,
            Some(2_000_000),
            t0 + Duration::from_secs(1),
        );
        assert!(
            snap.speed_bps
                .is_some_and(|speed| speed > 900_000.0 && speed < 1_100_000.0),
            "expected ~1 MB/s after two observes 1s apart, got {:?}",
            snap.speed_bps
        );
        assert!(!snap.stalled);
        let detail = crate::rate_sampler::format_running_detail(1_000_000, Some(2_000_000), &snap);
        assert!(
            detail.contains("MB/s") || detail.contains("KB/s"),
            "detail should include speed: {detail}"
        );
        assert!(
            detail.contains("Time Remaining"),
            "detail should include ETA: {detail}"
        );
    });
}

#[test]
fn user_status_strings_avoid_internal_jargon() {
    let banlist = [
        "runtime",
        "actor",
        "channel",
        "session epoch",
        "appcommand",
        "crate",
    ];
    for message in [STATUS_BUSY_TRY_AGAIN, STATUS_CONNECTION_SERVICE_UNAVAILABLE] {
        let lower = message.to_lowercase();
        for word in banlist {
            assert!(
                !lower.contains(word),
                "status string {message:?} must not contain internal jargon {word:?}"
            );
        }
    }
    assert_eq!(STATUS_BUSY_TRY_AGAIN, "Busy. Try again in a moment.");
    assert_eq!(
        STATUS_CONNECTION_SERVICE_UNAVAILABLE,
        "The connection service is unavailable."
    );
}

/// Regenerates `docs/visual-evidence/workspace-ux` from this checkout through
/// gpui's headless Metal renderer: the real scene, text system and rasterizer,
/// but no on-screen window, so captures are deterministic and do not need
/// screen-recording permission.
///
/// Ignored by default because it writes repository files. Run it explicitly:
/// `cargo test -p macsftp-app regenerate_workspace_ux_evidence -- --ignored --nocapture`.
/// It writes PNGs (the renderer hands back RGBA); convert them to the committed
/// JPEGs with `sips -s format jpeg` as the evidence README describes.
#[test]
#[ignore = "writes docs/visual-evidence/workspace-ux; run explicitly with -- --ignored"]
fn regenerate_workspace_ux_evidence() {
    use gpui_kit::HeadlessAppContext;

    let output_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/visual-evidence/workspace-ux");
    std::fs::create_dir_all(&output_dir).expect("evidence directory must be writable");

    let app_paths = temp_app_paths();
    // A short fixed path keeps the breadcrumb trail fully readable at a 360 pt
    // pane; the capture asserts the folder is empty before using it.
    let fixture = std::path::PathBuf::from("/tmp/test");
    std::fs::create_dir_all(&fixture).expect("empty local fixture must be creatable");
    assert!(
        std::fs::read_dir(&fixture)
            .expect("local fixture must be readable")
            .next()
            .is_none(),
        "/tmp/test must be an empty folder for the capture; delete its contents"
    );

    let config = macsftp_storage::ConfigStore::with_defaults(app_paths.config_file.clone());
    let mut session_coordinator =
        SessionCoordinator::new(SessionStore::open_or_empty(app_paths.session_file.clone()));
    let window_session_id = session_coordinator.allocate_window_id();
    session_coordinator.register_window(window_session_id);

    // `MacPlatform` may only be built on the main thread; its text system may
    // not. Building it directly gives the same `font-kit` text system the app
    // runs with (gpui-kit enables that feature for shipped builds).
    let mut cx = HeadlessAppContext::with_platform(
        std::sync::Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        std::sync::Arc::new(crate::assets::Assets),
        gpui_kit::platform::current_headless_renderer,
    );
    cx.update(|cx| {
        // The evidence shows settled surfaces. Motion is sampled per frame, so
        // a headless capture would otherwise catch a fade part way through.
        cx.set_reduce_motion(true);
        Theme::one_light().install(cx);
        app_actions::init(cx);
        cx.set_global(crate::resources::AppResources::load_for_test(
            app_paths, config,
        ));
        cx.set_global(session_coordinator);
        cx.set_global(crate::resources::SharedTransfers::default());
    });

    let channels = BridgeChannels::new(&RuntimeBridgeConfig::default());
    let client = RuntimeClient::new(channels.command_tx.clone());
    // gpui-kit 0.13 requires a `'static` open_window builder and resolves the
    // window through a Task. Shared slots replace the borrowed locals: the
    // builder records the workspace entity, and a detached continuation keeps
    // the task alive and records its result for the headless dispatcher to run.
    let workspace_slot: Rc<RefCell<Option<Entity<Workspace>>>> = Rc::new(RefCell::new(None));
    let opened: Rc<RefCell<Option<Result<gpui_kit::AnyWindowHandle, String>>>> =
        Rc::new(RefCell::new(None));
    cx.update(|cx| {
        let workspace_slot = workspace_slot.clone();
        let opened = opened.clone();
        let task = gpui_kit::open_window(
            gpui_kit::WindowOptions {
                window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds {
                    origin: Default::default(),
                    size: size(px(720.0), px(480.0)),
                })),
                focus: false,
                show: false,
                ..Default::default()
            },
            cx,
            move |window, cx| {
                let workspace =
                    cx.new(|cx| Workspace::new(client, window_session_id, None, window, cx));
                *workspace_slot.borrow_mut() = Some(workspace.clone());
                cx.new(|cx| gpui_kit::base::Root::new(workspace, window, cx))
            },
        );
        cx.spawn(async move |_| {
            let result = task
                .await
                .map(|(window, _)| window)
                .map_err(|error| error.to_string());
            *opened.borrow_mut() = Some(result);
        })
        .detach();
    });
    cx.run_until_parked();
    let window = opened
        .borrow_mut()
        .take()
        .expect("headless window task must finish")
        .expect("headless window must open");
    let workspace = workspace_slot
        .borrow_mut()
        .take()
        .expect("root builder must capture the workspace entity");

    let capture = |cx: &mut HeadlessAppContext, name: &str| {
        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .expect("frame draw must succeed");
        let path = output_dir.join(name);
        cx.capture_screenshot(window)
            .expect("headless Metal renderer must produce an image")
            .save(&path)
            .expect("evidence image must be saved as PNG");
        println!("wrote {}", path.display());
    };

    // Capture 1 (light): fresh window, no recents, centered first-connection card.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.set_appearance(AppearancePreference::Light, window, cx);
                set_left_local_path(
                    workspace,
                    LocalPath::new(fixture.to_string_lossy().into_owned()),
                    window,
                    cx,
                );
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    cx.run_until_parked();
    capture(&mut cx, "light-720x480.png");

    // Capture 2 (dark): the connection entry carries keyboard focus, reached by
    // Tab traversal the way a keyboard user gets there. The focus ring is the
    // only element painting a half-alpha border, so finding that quad in the
    // painted scene proves the entry is focused.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.set_appearance(AppearancePreference::Dark, window, cx);
            })
            .expect("workspace must be live");
    });
    cx.update_window(window, |_, window, cx| {
        let focus_ring = gpui_kit::Hsla {
            a: 0.5,
            ..cx.global::<Theme>().colors.border_focused
        };
        let mut focused = false;
        for _ in 0..24 {
            window.dispatch_keystroke(
                gpui_kit::Keystroke::parse("tab").expect("tab must be a valid keystroke"),
                cx,
            );
            window.draw(cx).clear(cx);
            if window
                .painted_quads()
                .iter()
                .any(|quad| quad.border_color == focus_ring)
            {
                focused = true;
                break;
            }
        }
        assert!(
            focused,
            "Tab traversal must focus the connection entry: no focus ring in the painted scene"
        );
    })
    .expect("window update must succeed");
    capture(&mut cx, "dark-720x480.png");

    // Capture 3 (light): six recent connections, scrolled to the last row.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.set_appearance(AppearancePreference::Light, window, cx);
            })
            .expect("workspace must be live");
        workspace.update(cx, |_workspace, cx| {
            for index in 1..=6 {
                cx.resources_mut()
                    .recents
                    .upsert(macsftp_storage::RecentEntryInput {
                        host: format!("demo-{index}.example.com"),
                        port: 22,
                        username: "demo".into(),
                        profile_id: None,
                        display_name: Some(format!("Demo Server {index}")),
                        last_remote_path: None,
                        last_connected_at: index,
                    })
                    .expect("seed recent connection fixture");
            }
            cx.notify();
        });
    });
    cx.update_window(window, |_, window, cx| {
        window.blur(cx);
        for _ in 0..4 {
            window.dispatch_event(
                gpui_kit::PlatformInput::Scroll(ScrollEvent {
                    position: point(px(540.0), px(260.0)),
                    delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
                    ..Default::default()
                }),
                cx,
            );
        }
    })
    .expect("window update must succeed");
    cx.run_until_parked();
    capture(&mut cx, "light-recents-scroll-720x480.png");

    // Capture 4 (light): a classified connection failure. The remote pane hides
    // the path bar and file header, leads with the error title, and keeps its
    // message on a second line next to the single-line empty state.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, _window, cx| {
                let tab = workspace
                    .right_tab_mut()
                    .expect("the capture window has a right tab");
                tab.switch_to_remote("prod.example.com", false);
                tab.remote_mut().expect("remote").connection = ConnectionState::Failed {
                    error: macsftp_core::UserFacingError::new(
                        macsftp_core::ErrorCode::NetworkTimeout,
                        "The server stopped responding",
                        "No answer for 30 seconds while listing /var/www. \
                         The network may have dropped.",
                    )
                    .with_retryable(true),
                };
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    capture(&mut cx, "light-failed-connection-720x480.png");

    // Capture 5 (light): the command palette over the ordinary workspace — the
    // scrim token and the popover step of the elevation scale.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                let tab = workspace
                    .right_tab_mut()
                    .expect("the capture window has a right tab");
                tab.switch_to_empty();
                workspace.open_command_palette(window, cx);
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    capture(&mut cx, "light-palette-720x480.png");

    // Capture 6 (light): two tabs. The inactive tab keeps its close button
    // hidden until the pointer reaches it, while the active tab shows it.
    // A fresh tab opens the user's home folder, so pin it to the fixture:
    // otherwise the capture embeds this machine's home listing.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.cancel_active_modal(window, cx);
                workspace.open_new_tab(window, cx);
                set_left_local_path(
                    workspace,
                    LocalPath::new(fixture.to_string_lossy().into_owned()),
                    window,
                    cx,
                );
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    cx.run_until_parked();
    capture(&mut cx, "light-two-tabs-720x480.png");

    // Capture 7 (light): Finder-style type-select. Typing "b" jumps the
    // selection to the first matching name and leaves the rest of the list
    // visible — the filter bar stays empty, unlike the old type-to-filter.
    //
    // The capture must read the same on every run, so this folder has a fixed
    // path instead of a per-run temp directory. It is the test's own fixture:
    // it only writes into an empty folder (creating it when missing and leaving
    // it empty again), so it can neither overwrite nor delete an entry it did
    // not create.
    const TYPE_SELECT_FIXTURE: &str = "/tmp/macsftp-type-select";
    const TYPE_SELECT_ENTRIES: [&str; 5] = [
        "alpha.txt",
        "beta-report.pdf",
        "brand-audit.log",
        "charlie.txt",
        "docs",
    ];
    let type_select_fixture = std::path::PathBuf::from(TYPE_SELECT_FIXTURE);
    std::fs::create_dir_all(&type_select_fixture).expect("type-select fixture must be creatable");
    let leftovers: Vec<String> = std::fs::read_dir(&type_select_fixture)
        .expect("fixture must be readable")
        .map(|entry| {
            entry
                .expect("fixture entries must be readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "{TYPE_SELECT_FIXTURE} is not empty ({leftovers:?}); the capture writes only into an \
         empty folder and leaves it empty, so move its contents away first"
    );
    for name in TYPE_SELECT_ENTRIES {
        let path = type_select_fixture.join(name);
        if name == "docs" {
            std::fs::create_dir_all(&path).expect("fixture folder");
        } else {
            std::fs::write(&path, b"evidence").expect("fixture file");
        }
    }
    // The listing carries a "Last Modified" column at minute precision and the
    // entries are written fresh on every run, so their real times would change
    // the pixels from run to run and break the byte-identical rerun guarantee.
    // Pin them to one instant (the column renders a UTC civil time); the folder
    // is included because writing the entries inside it bumps its time.
    let fixed_mtime =
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_767_323_045); // 2026-01-02 03:04:05 UTC
    for name in TYPE_SELECT_ENTRIES {
        let path = type_select_fixture.join(name);
        let handle = if name == "docs" {
            std::fs::File::open(&path).expect("fixture folder must be openable")
        } else {
            std::fs::File::options()
                .write(true)
                .open(&path)
                .expect("fixture file must be openable for writing")
        };
        handle
            .set_times(std::fs::FileTimes::new().set_modified(fixed_mtime))
            .expect("fixture times must be settable");
    }
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                set_left_local_path(
                    workspace,
                    LocalPath::new(type_select_fixture.to_string_lossy().into_owned()),
                    window,
                    cx,
                );
                workspace.focus_pane(PaneSlot::Left, window, cx);
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        let mut keystroke = gpui_kit::Keystroke::parse("b").expect("keystroke parses");
        keystroke.key_char = Some("b".into());
        window.dispatch_keystroke(keystroke, cx);
    })
    .expect("window update must succeed");
    cx.run_until_parked();
    capture(&mut cx, "light-type-select-720x480.png");
    for name in TYPE_SELECT_ENTRIES {
        let path = type_select_fixture.join(name);
        if name == "docs" {
            std::fs::remove_dir_all(&path).expect("fixture folder removal");
        } else {
            std::fs::remove_file(&path).expect("fixture file removal");
        }
    }

    // Capture 8 (light): Settings → General. One surface, three sections, and
    // the immediate-effect switches that replaced the old dead-end prompts.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.surface = WorkspaceSurface::Settings;
                workspace.settings.section = SettingsSection::General;
                window.focus(&workspace.workspace_focus, cx);
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    capture(&mut cx, "light-settings-general-720x480.png");

    // Capture 9 (dark): Settings → Editor. The editor page owns the external
    // editor field and the association rules that used to crowd General.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.set_appearance(AppearancePreference::Dark, window, cx);
                workspace.settings.section = SettingsSection::Editor;
                window.focus(&workspace.workspace_focus, cx);
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    capture(&mut cx, "dark-settings-editor-720x480.png");

    // Capture 10 (light): Settings → Saved Connections. Two profiles give the
    // list/editor split real content; passwords stay in the in-memory fixture
    // keychain and never reach the rendered frame.
    cx.update(|cx| {
        workspace.update(cx, |_workspace, cx| {
            for (index, (name, host, username)) in [
                ("Production", "prod.example.com", "deploy"),
                ("Staging", "staging.example.com", "alex"),
            ]
            .into_iter()
            .enumerate()
            {
                cx.resources_mut()
                    .profiles
                    .save_request(ProfileSaveRequest {
                        profile_id: ProfileId(index as u64 + 1),
                        name: name.into(),
                        host: host.into(),
                        port: 22,
                        username: username.into(),
                        auth: ProfileAuthUpdate::Password {
                            password: Some("fixture-password".into()),
                        },
                        route: macsftp_core::ConnectionRoute::Direct,
                        default_remote_path: None,
                    })
                    .expect("seed profile fixture");
            }
        });
    });
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.set_appearance(AppearancePreference::Light, window, cx);
                workspace.set_settings_section(SettingsSection::Profiles, cx);
                window.focus(&workspace.workspace_focus, cx);
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    capture(&mut cx, "light-settings-saved-connections-720x480.png");

    // Capture 10b (light): long connection values at the minimum window. The
    // list truncates its name and endpoint, and the compact editor stacks
    // labels above the fields so a long host keeps the detail width.
    cx.update(|cx| {
        workspace.update(cx, |_workspace, cx| {
            cx.resources_mut()
                .profiles
                .save_request(ProfileSaveRequest {
                    profile_id: ProfileId(3),
                    name: "Production EU West (Read-Only Mirror)".into(),
                    host: "prod-eu-west-mirror-01.internal.example.corporate".into(),
                    port: 22,
                    username: "deployment-service-account".into(),
                    auth: ProfileAuthUpdate::Password {
                        password: Some("fixture-password".into()),
                    },
                    route: macsftp_core::ConnectionRoute::Direct,
                    default_remote_path: Some(macsftp_core::RemotePath::new(
                        "/srv/mirrors/production/current",
                    )),
                })
                .expect("seed long profile fixture");
        });
    });
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.set_appearance(AppearancePreference::Light, window, cx);
                workspace.set_settings_section(SettingsSection::Profiles, cx);
                workspace.select_profile_in_settings(ProfileId(3), cx);
                window.focus(&workspace.workspace_focus, cx);
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    cx.run_until_parked();
    capture(&mut cx, "light-settings-saved-connections-long-720x480.png");

    // Capture 10c (light): a long rule pattern and app name truncate inside the
    // row instead of pushing Remove out of the card.
    cx.update(|cx| {
        workspace.update(cx, |_workspace, cx| {
            cx.resources_mut()
                .config
                .set_editor_rules(vec![macsftp_core::EditorRule::new(
                    "*.very-long-extension-name.component.tsx",
                    "Visual Studio Code - Insiders Preview",
                )])
                .expect("seed long editor rule fixture");
        });
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.set_settings_section(SettingsSection::Editor, cx);
                window.focus(&workspace.workspace_focus, cx);
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    capture(&mut cx, "light-settings-editor-long-720x480.png");

    // Capture 11 (dark): Settings → General. The switch track and knob tokens
    // must keep their contrast when the surface and controls both go dark.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.set_appearance(AppearancePreference::Dark, window, cx);
                workspace.settings.section = SettingsSection::General;
                window.focus(&workspace.workspace_focus, cx);
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    capture(&mut cx, "dark-settings-general-720x480.png");

    // Captures 12–14 (light): Settings → General at the desktop widths it has
    // to hold. The form keeps its 640 pt measure centered, so a wider window
    // adds outer margin instead of stretching the controls or the sidebar.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.set_appearance(AppearancePreference::Light, window, cx);
                workspace.settings.section = SettingsSection::General;
                window.focus(&workspace.workspace_focus, cx);
                cx.notify();
            })
            .expect("workspace must be live");
    });
    for (width, height) in [(1024.0, 720.0), (1280.0, 800.0), (1440.0, 900.0)] {
        cx.update_window(window, |_, window, cx| {
            window.resize(size(px(width), px(height)));
            // The test platform only records the new bounds; this is the
            // callback a real platform fires to relayout the root view.
            window.bounds_changed(cx);
        })
        .expect("window resize must succeed");
        cx.run_until_parked();
        cx.run_until_parked();
        capture(
            &mut cx,
            &format!(
                "light-settings-general-{}x{}.png",
                width as u32, height as u32
            ),
        );
    }

    // Capture 14b (light): Saved Connections at a desktop width. Above the
    // 820pt threshold the editor returns to its 112px label column beside the
    // fields, with the long profile still holding the detail width.
    cx.update_window(window, |_, window, cx| {
        window.resize(size(px(1280.0), px(800.0)));
        window.bounds_changed(cx);
    })
    .expect("window resize must succeed");
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.set_settings_section(SettingsSection::Profiles, cx);
                workspace.select_profile_in_settings(ProfileId(3), cx);
                window.focus(&workspace.workspace_focus, cx);
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    cx.run_until_parked();
    capture(&mut cx, "light-settings-saved-connections-1280x800.png");

    // Capture 15 (light): the workspace at the default desktop size. The shell
    // keeps its fixed chrome and splits the remaining width between the panes.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.surface = WorkspaceSurface::Files;
                set_left_local_path(
                    workspace,
                    LocalPath::new(fixture.to_string_lossy().into_owned()),
                    window,
                    cx,
                );
                window.focus(&workspace.workspace_focus, cx);
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.update_window(window, |_, window, cx| {
        window.resize(size(px(1280.0), px(800.0)));
        window.bounds_changed(cx);
    })
    .expect("window resize must succeed");
    cx.run_until_parked();
    cx.run_until_parked();
    capture(&mut cx, "light-1280x800.png");

    // Capture 16 (light): the Connect form with its password field focused and
    // filled. The secret field follows the Base input contract — same height,
    // radius, type and focus ring as the ordinary fields — while rendering
    // bullets.
    cx.update_window(window, |_, window, cx| {
        window.resize(size(px(720.0), px(480.0)));
        window.bounds_changed(cx);
    })
    .expect("window resize must succeed");
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                use crate::workspace::connect_form::ConnectField;
                workspace.set_appearance(AppearancePreference::Light, window, cx);
                workspace.open_connect_form(window, cx);
                let form = workspace
                    .connect_form_ui
                    .form
                    .as_mut()
                    .expect("Connect form must be open");
                form.password.set_value("fixture-secret".to_string());
                form.focused_field = ConnectField::Password;
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    cx.run_until_parked();
    capture(&mut cx, "light-connect-form-720x480.png");

    // Capture 16b (light): a saved Jump Host server shows the read-only route
    // on the Connect form so the user can see how the session will travel.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                let jump = ConnectionProfile::new(
                    ProfileId(1),
                    "Bastion",
                    "bastion.example.com",
                    "jump",
                    AuthMethod::SshAgent { socket_path: None },
                );
                save_profile_fixture(cx, jump);
                let mut app = ConnectionProfile::new(
                    ProfileId(2),
                    "App",
                    "app.example.com",
                    "alex",
                    AuthMethod::Password {
                        secret_ref: macsftp_core::SecretRef::keychain_ref(ProfileId(2), "password"),
                    },
                );
                app.route = macsftp_core::ConnectionRoute::JumpHost {
                    profile_id: ProfileId(1),
                };
                save_profile_fixture(cx, app);
                workspace.select_connect_profile(ProfileId(2), cx);
                window.focus(&workspace.modal_focus, cx);
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    cx.run_until_parked();
    capture(&mut cx, "light-connect-form-route-720x480.png");

    // Capture 17 (light): the delete confirmation. It shares the task-modal
    // padding, the 5px nested-list radius and the token-derived danger badge.
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.close_connect_form(window, cx);
                let tab = workspace.left_tab().expect("capture window has a left tab");
                let tab_id = tab.id;
                let read_epoch = tab.local_read_epoch;
                workspace.modal_inputs.delete_confirm = Some(super::file_ops::DeleteConfirmState {
                    scope: macsftp_core::FsScope::Local { tab_id, read_epoch },
                    entries: vec![
                        macsftp_core::FsEntryRef {
                            path: macsftp_core::FsPath::Local(LocalPath::new(
                                "/tmp/test/beta-report.pdf",
                            )),
                            is_dir: false,
                        },
                        macsftp_core::FsEntryRef {
                            path: macsftp_core::FsPath::Local(LocalPath::new("/tmp/test/releases")),
                            is_dir: true,
                        },
                    ],
                    dont_ask_again: false,
                });
                window.focus(&workspace.modal_focus, cx);
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    cx.run_until_parked();
    capture(&mut cx, "light-delete-confirm-720x480.png");

    // Capture 18 (dark): the keyboard-interactive prompt, with one masked and
    // one echoed field, on the dark surface.
    let request_id = KeyboardInteractiveRequestId(91);
    cx.update(|cx| {
        workspace
            .downgrade()
            .update_in(cx, |workspace, window, cx| {
                workspace.modal_inputs.delete_confirm = None;
                workspace.set_appearance(AppearancePreference::Dark, window, cx);
                let tab = workspace
                    .right_tab()
                    .expect("capture window has a right tab");
                let prompt = KeyboardInteractivePrompt {
                    request_id,
                    scope: RemoteEventScope::new(tab.id, SessionId(1), tab.session_epoch),
                    name: "Two-Factor Verification".into(),
                    instruction: "Enter the 6-digit code from your authenticator app.".into(),
                    prompts: vec![
                        KeyboardInteractivePromptField {
                            prompt: "Verification code".into(),
                            echo: false,
                        },
                        KeyboardInteractivePromptField {
                            prompt: "Device label (optional)".into(),
                            echo: true,
                        },
                    ],
                };
                workspace.present_keyboard_interactive(prompt, window, cx);
                let inputs = workspace
                    .modal_inputs
                    .keyboard_interactive
                    .get_mut(&request_id)
                    .expect("prompt creates input state");
                inputs.inputs[0].state_mut().set_value("123456");
                inputs.inputs[1].state_mut().set_value("Studio Mac");
                cx.notify();
            })
            .expect("workspace must be live");
    });
    cx.run_until_parked();
    cx.run_until_parked();
    capture(&mut cx, "dark-keyboard-interactive-720x480.png");
}

/// Local pane with a real, sorted fixture listing; returns the fixture dir so
/// the caller can clean it up.
fn workspace_with_local_files(
    cx: &mut TestAppContext,
    label: &str,
    names: &[&str],
) -> (std::path::PathBuf, Entity<Workspace>, VisualTestContext) {
    let (fixture, base) = temp_local_fixture(label);
    for name in names {
        std::fs::write(fixture.join(name), b"x").expect("fixture file");
    }
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.simulate_resize(size(px(900.0), px(600.0)));
    set_local_path_and_wait(&workspace, &mut cx, base);
    (fixture, workspace, cx)
}

fn right_click_local_pane(cx: &mut VisualTestContext, position: gpui_kit::Point<gpui_kit::Pixels>) {
    cx.simulate_event(gpui_kit::MouseDownEvent {
        position,
        button: gpui_kit::MouseButton::Right,
        click_count: 1,
        ..Default::default()
    });
    cx.simulate_event(gpui_kit::MouseUpEvent {
        position,
        button: gpui_kit::MouseButton::Right,
        click_count: 1,
        ..Default::default()
    });
    cx.run_until_parked();
}

fn local_visible_entry(
    workspace: &Entity<Workspace>,
    cx: &VisualTestContext,
    visible_index: usize,
) -> EntryPath {
    workspace
        .read_with(cx, |workspace, _cx| {
            workspace.entry_path_at(PaneSlot::Left, visible_index)
        })
        .unwrap_or_else(|| panic!("fixture lists a row at visible index {visible_index}"))
}

/// Right-click selects the row under the pointer before the menu opens, so
/// every menu command targets exactly what was clicked.
#[gpui_kit::test]
fn right_click_selects_the_row_under_the_pointer(cx: &mut TestAppContext) {
    let (fixture, workspace, mut cx) =
        workspace_with_local_files(cx, "context-menu-row", &["a.txt", "b.txt", "c.txt"]);
    let row_height = workspace.read_with(&cx, |_workspace, cx| cx.theme().sizes.file_row_height);
    let expected = local_visible_entry(&workspace, &cx, 1);
    let viewport = cx
        .debug_bounds("left-list-container-viewport")
        .expect("left list viewport is laid out");

    right_click_local_pane(
        &mut cx,
        point(viewport.center().x, viewport.top() + row_height * 1.5),
    );

    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.focused_slot, PaneSlot::Left);
        let tab = workspace.left_tab().expect("left tab");
        assert_eq!(tab.selection.selected_paths, vec![expected]);
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

/// A right click collapses a multi-selection onto the clicked row; the menu
/// commands then act on that single row (Transmit semantics).
#[gpui_kit::test]
fn right_click_collapses_a_multi_selection_to_the_clicked_row(cx: &mut TestAppContext) {
    let (fixture, workspace, mut cx) = workspace_with_local_files(
        cx,
        "context-menu-collapse",
        &["a.txt", "b.txt", "c.txt", "d.txt"],
    );
    cx.dispatch_action(SelectAllEntries);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.left_tab().expect("left tab");
        assert_eq!(tab.selection.selected_paths.len(), 4, "all rows selected");
    });

    let row_height = workspace.read_with(&cx, |_workspace, cx| cx.theme().sizes.file_row_height);
    let expected = local_visible_entry(&workspace, &cx, 2);
    let viewport = cx
        .debug_bounds("left-list-container-viewport")
        .expect("left list viewport is laid out");
    right_click_local_pane(
        &mut cx,
        point(viewport.center().x, viewport.top() + row_height * 2.5),
    );

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.left_tab().expect("left tab");
        assert_eq!(tab.selection.selected_paths, vec![expected]);
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

/// A right click below the last row opens the blank-area menu without
/// disturbing the selection.
#[gpui_kit::test]
fn right_click_on_blank_space_keeps_the_selection(cx: &mut TestAppContext) {
    let (fixture, workspace, mut cx) =
        workspace_with_local_files(cx, "context-menu-blank", &["a.txt", "b.txt"]);
    let expected = local_visible_entry(&workspace, &cx, 0);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.select_index(PaneSlot::Left, 0, cx);
    });
    cx.run_until_parked();

    let viewport = cx
        .debug_bounds("left-list-container-viewport")
        .expect("left list viewport is laid out");
    right_click_local_pane(
        &mut cx,
        point(viewport.center().x, viewport.bottom() - px(8.0)),
    );

    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.focused_slot, PaneSlot::Left);
        let tab = workspace.left_tab().expect("left tab");
        assert_eq!(tab.selection.selected_paths, vec![expected]);
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn copy_path_copies_the_right_clicked_entry(cx: &mut TestAppContext) {
    let (fixture, workspace, mut cx) =
        workspace_with_local_files(cx, "copy-path-entry", &["a.txt", "b.txt", "c.txt"]);
    let row_height = workspace.read_with(&cx, |_workspace, cx| cx.theme().sizes.file_row_height);
    let expected = local_visible_entry(&workspace, &cx, 1);
    let expected_text = match expected {
        EntryPath::Local(path) => path.as_str().to_string(),
        EntryPath::Remote(_) => panic!("local fixture must select a local path"),
    };
    let viewport = cx
        .debug_bounds("left-list-container-viewport")
        .expect("left list viewport is laid out");

    right_click_local_pane(
        &mut cx,
        point(viewport.center().x, viewport.top() + row_height * 1.5),
    );
    cx.dispatch_action(CopyPath);
    cx.run_until_parked();

    cx.update(|_window, cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(expected_text.clone()),
            "Copy Path copies the entry's own path, not its folder"
        );
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some(format!("Path copied: {expected_text}").as_str())
        );
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn copy_path_copies_a_multi_selection_one_path_per_line(cx: &mut TestAppContext) {
    let (fixture, workspace, mut cx) =
        workspace_with_local_files(cx, "copy-path-multi", &["a.txt", "b.txt", "c.txt"]);
    cx.dispatch_action(SelectAllEntries);
    cx.run_until_parked();
    let expected: Vec<String> = (0..3)
        .map(|index| match local_visible_entry(&workspace, &cx, index) {
            EntryPath::Local(path) => path.as_str().to_string(),
            EntryPath::Remote(_) => panic!("local fixture must list local paths"),
        })
        .collect();

    cx.dispatch_action(CopyPath);
    cx.run_until_parked();

    cx.update(|_window, cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(expected.join("\n")),
            "every selected entry contributes one clipboard line"
        );
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("3 paths copied")
        );
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

/// With nothing selected the toolbar button and shortcut still have a useful
/// meaning: the path of the folder the pane is showing.
#[gpui_kit::test]
fn copy_path_falls_back_to_the_pane_folder_when_nothing_is_selected(cx: &mut TestAppContext) {
    let (fixture, workspace, mut cx) =
        workspace_with_local_files(cx, "copy-path-empty", &["a.txt"]);
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace
                .left_tab()
                .expect("left tab")
                .selection
                .selected_paths
                .is_empty(),
            "a freshly listed folder has no selection"
        );
    });

    cx.dispatch_action(CopyPath);
    cx.run_until_parked();

    let folder = LocalPath::new(fixture.to_string_lossy().into_owned());
    cx.update(|_window, cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(folder.as_str().to_string()),
            "an empty selection copies the current folder"
        );
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn copy_path_copies_a_remote_entry_even_while_disconnected(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let scope = connect_and_land_on_root(&workspace, &mut cx, &channels);
    let remote_path = RemotePath::new(format!("{TEST_REMOTE_ROOT}/doc.txt"));
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteDirLoaded(RemoteScoped::new(
                scope,
                RemoteDirSnapshot {
                    path: RemotePath::new(TEST_REMOTE_ROOT),
                    entries: vec![RemoteEntry {
                        name: "doc.txt".to_string(),
                        path: remote_path.clone(),
                        kind: FileKind::File,
                        size: Some(10),
                        permissions: Some(0o644),
                        modified_at: None,
                        link_target: None,
                    }],
                },
            )),
            window,
            cx,
        );
        workspace.state.focused_slot = PaneSlot::Right;
        workspace.select_index(PaneSlot::Right, 0, cx);
    });
    cx.run_until_parked();

    cx.dispatch_action(CopyPath);
    cx.run_until_parked();

    cx.update(|_window, cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(remote_path.as_str().to_string()),
            "Copy Path needs no live session to read a listed remote path"
        );
    });
}

#[gpui_kit::test]
fn remote_row_shows_dirty_indicator_when_locally_modified(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    cx.run_until_parked();

    let remote_path = RemotePath::new("/home/tester/notes.txt");
    let session_dir = std::env::temp_dir().join(format!(
        "macsftp-dirty-indicator-{}-{}",
        std::process::id(),
        "test"
    ));
    std::fs::create_dir_all(&session_dir).expect("create session dir");
    let temp_file = session_dir.join("notes.txt");
    std::fs::write(&temp_file, b"content").expect("write temp file");
    let temp_path = LocalPath::new(temp_file.to_string_lossy().to_string());

    let session_id = workspace.update_in(&mut cx, |workspace, _window, cx| {
        let tab = workspace.right_tab_mut().expect("right tab should exist");
        tab.remote_mut().expect("remote").pane.entries = vec![RemoteEntry {
            name: "notes.txt".to_string(),
            path: remote_path.clone(),
            kind: FileKind::File,
            size: Some(100),
            permissions: Some(0o644),
            modified_at: None,
            link_target: None,
        }];
        tab.selection.selected_paths = vec![EntryPath::Remote(remote_path.clone())];

        let id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            remote_snapshot: RemoteSnapshot {
                size: Some(7),
                modified_at: None,
            },
            ..edit_session_fixture(id, remote_path.clone(), temp_path)
        });
        id
    });

    cx.update(|window, cx| {
        window.render_frame(cx);
        let row = window
            .within("right-file-pane")
            .find(("right-file-row", 0usize));
        let label = row.label().expect("row exposes a label");
        assert!(
            !label.starts_with("●"),
            "unmodified edit session must not show dirty dot: {label}"
        );
    });

    // Mark session dirty
    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        if let Some(session) = cx.resources_mut().edit_sessions.session_mut(session_id) {
            session.local_modified = true;
        }
        cx.refresh_windows();
    });

    cx.update(|window, cx| {
        window.render_frame(cx);
        let row = window
            .within("right-file-pane")
            .find(("right-file-row", 0usize));
        let label = row.label().expect("row exposes a label");
        assert!(
            label.starts_with("●"),
            "locally modified edit session must show dirty dot: {label}"
        );
    });

    std::fs::remove_dir_all(&session_dir).ok();
}

#[gpui_kit::test]
fn upload_edited_file_action_dispatches_check(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    cx.run_until_parked();

    let remote_path = RemotePath::new("/home/tester/notes.txt");
    let (session_dir, temp_path) = write_unique_temp_file("upload-action", "notes.txt", b"content");

    let session_id = workspace.update_in(&mut cx, |workspace, _window, cx| {
        let id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            remote_snapshot: RemoteSnapshot {
                size: Some(7),
                modified_at: None,
            },
            local_modified: true,
            ..edit_session_fixture(id, remote_path.clone(), temp_path)
        });
        let tab = workspace.right_tab_mut().expect("right tab");
        tab.selection.selected_paths = vec![EntryPath::Remote(remote_path.clone())];
        workspace.state.focused_slot = PaneSlot::Right;
        id
    });

    cx.dispatch_action(crate::app_actions::UploadEditedFile);

    let command = channels
        .command_rx
        .try_recv()
        .expect("UploadEditedFile action must dispatch remote check");
    let AppCommand::CheckRemoteEditSnapshot(cmd) = command else {
        panic!("expected CheckRemoteEditSnapshot, got {command:?}");
    };
    assert_eq!(cmd.edit_session_id, session_id);
    assert_eq!(cmd.path, remote_path);

    std::fs::remove_dir_all(&session_dir).ok();
}

#[gpui_kit::test]
fn settings_editor_rules_ui_add_and_remove(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |ws, window, cx| {
        ws.settings.section = SettingsSection::General;
        ws.settings.new_rule_pattern.update(cx, |input, cx| {
            input.set_value("*.rs", window, cx);
        });
        ws.settings.new_rule_app.update(cx, |input, cx| {
            input.set_value("RustRover", window, cx);
        });
        ws.add_editor_rule(window, cx);

        let rules = cx.resources().config.config().editor_rules.clone();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "*.rs");
        assert_eq!(rules[0].app_name, "RustRover");

        ws.remove_editor_rule(0, cx);
        let rules_after = cx.resources().config.config().editor_rules.clone();
        assert!(rules_after.is_empty(), "rule should be removed");
    });
}

#[gpui_kit::test]
fn compare_edit_conflict_dispatches_download_transfer(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    cx.run_until_parked();

    let remote_path = RemotePath::new("/home/tester/notes.txt");
    let (session_dir, temp_path) =
        write_unique_temp_file("compare-conflict", "notes.txt", b"content");

    let session_id = workspace.update_in(&mut cx, |_ws, _window, cx| {
        let id = cx.resources_mut().edit_sessions.next_id();
        cx.resources_mut().edit_sessions.register(EditSession {
            phase: EditPhase::RemoteConflict,
            remote_snapshot: RemoteSnapshot {
                size: Some(7),
                modified_at: None,
            },
            local_modified: true,
            ..edit_session_fixture(id, remote_path.clone(), temp_path.clone())
        });
        id
    });

    workspace.update_in(&mut cx, |ws, _window, cx| {
        ws.compare_edit_conflict(session_id, cx);
        assert!(
            ws.modal_inputs.conflict_compare_loading,
            "starting compare must set conflict_compare_loading"
        );
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("compare_edit_conflict must dispatch StartTransfer");
    let AppCommand::StartTransfer(cmd) = command else {
        panic!("expected StartTransfer, got {command:?}");
    };
    assert_eq!(cmd.tab_id, DEFAULT_REMOTE_TAB_ID);
    assert_eq!(cmd.sources, vec![TransferEndpoint::Remote(remote_path)]);
    let expected_dest = crate::workspace::conflict_remote_path(&temp_path);
    assert_eq!(cmd.destination, TransferEndpoint::Local(expected_dest));

    std::fs::remove_dir_all(&session_dir).ok();
}

/// A drag carries the whole pane selection, so dragging one row out of a
/// multi-selection moves every selected file instead of silently dropping all
/// but the row under the pointer.
#[gpui_kit::test]
fn drag_payload_expands_to_the_selection_when_the_row_is_selected(cx: &mut TestAppContext) {
    let (fixture, workspace, mut cx) =
        workspace_with_local_files(cx, "drag-payload", &["a.txt", "b.txt", "c.txt"]);
    cx.dispatch_action(SelectAllEntries);
    cx.run_until_parked();

    let selected: Vec<EntryPath> = (0..3)
        .map(|index| local_visible_entry(&workspace, &cx, index))
        .collect();
    let dragged = selected[1].clone();
    let payload = DragPayload::new(
        DEFAULT_LOCAL_TAB_ID,
        PaneSlot::Left,
        FsSide::Local,
        dragged.clone(),
        true,
        selected.len(),
    );
    assert_eq!(payload.item_count, selected.len());
    assert_eq!(
        payload.resolve_paths(&selected),
        selected,
        "dragging a selected row carries the whole selection"
    );
    assert_eq!(payload.path, dragged, "the payload keeps the grabbed row");

    // A row outside the selection drags alone.
    let unselected = EntryPath::Local(LocalPath::new("/tmp/elsewhere.txt"));
    let lone = DragPayload::new(
        DEFAULT_LOCAL_TAB_ID,
        PaneSlot::Left,
        FsSide::Local,
        unselected.clone(),
        false,
        selected.len(),
    );
    assert_eq!(lone.item_count, 1);
    assert_eq!(lone.resolve_paths(&selected), vec![unselected]);
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn drag_payload_with_an_empty_selection_carries_just_the_row(cx: &mut TestAppContext) {
    let (fixture, workspace, cx) = workspace_with_local_files(cx, "drag-payload-empty", &["a.txt"]);
    let row = local_visible_entry(&workspace, &cx, 0);
    let payload = DragPayload::new(
        DEFAULT_LOCAL_TAB_ID,
        PaneSlot::Left,
        FsSide::Local,
        row.clone(),
        false,
        0,
    );
    assert_eq!(payload.item_count, 1);
    assert_eq!(payload.resolve_paths(&[]), vec![row]);
    let _ = std::fs::remove_dir_all(&fixture);
}

/// Dropping several local files on the remote pane uploads all of them.
#[gpui_kit::test]
fn dropping_a_multi_selection_uploads_every_selected_file(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    let (fixture, base) = temp_local_fixture("drop-multi-upload");
    for name in ["one.txt", "two.txt"] {
        std::fs::write(fixture.join(name), b"x").expect("fixture file");
    }
    set_local_path_and_wait(&workspace, &mut cx, base.clone());
    cx.dispatch_action(SelectAllEntries);
    cx.run_until_parked();
    let selected = workspace.update(&mut cx, |workspace, _| {
        workspace
            .left_tab()
            .expect("left tab")
            .selection
            .selected_paths
            .clone()
    });
    assert_eq!(selected.len(), 2, "both files are selected");

    // The drop handler is a thin adapter over `begin_upload`; driving the same
    // expansion it performs keeps the assertion on the command that reaches the
    // runtime.
    let payload = DragPayload::new(
        DEFAULT_LOCAL_TAB_ID,
        PaneSlot::Left,
        FsSide::Local,
        selected[0].clone(),
        true,
        selected.len(),
    );
    workspace.update(&mut cx, |workspace, cx| {
        workspace.begin_upload(payload.local_sources(&selected), cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("dropping the selection must enqueue a StartTransfer");
    match command {
        AppCommand::StartTransfer(command) => {
            assert_eq!(
                command.sources.len(),
                2,
                "both dragged files reach the transfer command"
            );
            assert!(matches!(command.destination, TransferEndpoint::Remote(_)));
        }
        other => panic!("expected StartTransfer, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&fixture);
}

/// Downloading several server files queues one plan per source: the remote
/// planner resolves a single remote tree against one local destination, so a
/// multi-source command would be rejected at planning time.
#[gpui_kit::test]
fn multi_file_download_queues_one_plan_per_source(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace
            .left_tab_mut()
            .expect("left tab")
            .local_mut()
            .expect("local")
            .path = Some(LocalPath::new("/tmp/downloads"));
        let right = workspace.right_tab_mut().expect("right tab");
        let entries: Vec<RemoteEntry> = ["one.txt", "two.txt", "three.txt"]
            .iter()
            .map(|name| RemoteEntry {
                name: (*name).to_string(),
                path: RemotePath::new(format!("{TEST_REMOTE_ROOT}/{name}")),
                kind: FileKind::File,
                size: Some(1),
                permissions: Some(0o644),
                modified_at: None,
                link_target: None,
            })
            .collect();
        right.selection.selected_paths = entries
            .iter()
            .map(|entry| EntryPath::Remote(entry.path.clone()))
            .collect();
        right.remote_mut().expect("remote").pane.entries = entries;
        workspace.download_selection(cx);
    });

    let mut destinations = Vec::new();
    while let Ok(command) = channels.command_rx.try_recv() {
        if let AppCommand::StartTransfer(command) = command {
            assert_eq!(command.direction, TransferDirection::Download);
            assert_eq!(
                command.sources.len(),
                1,
                "each download plan carries exactly one remote source"
            );
            assert!(
                matches!(command.destination, TransferEndpoint::Local(_)),
                "the destination is the local folder"
            );
            match command.destination {
                TransferEndpoint::Local(path) => destinations.push(path.as_str().to_string()),
                TransferEndpoint::Remote(_) => {
                    panic!("a download destination is local")
                }
            }
        }
    }
    assert_eq!(
        destinations,
        vec![
            "/tmp/downloads/one.txt".to_string(),
            "/tmp/downloads/two.txt".to_string(),
            "/tmp/downloads/three.txt".to_string()
        ],
        "every selected file gets its own download, named after the source"
    );
}

/// A folder download still targets `<local folder>/<folder name>`: the remote
/// planner recreates the tree from that root.
#[gpui_kit::test]
fn folder_download_keeps_the_selected_folder_name(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    let source = RemotePath::new("/home/tester/project");

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace
            .left_tab_mut()
            .expect("left tab")
            .local_mut()
            .expect("local")
            .path = Some(LocalPath::new("/tmp/downloads"));
        let right = workspace.right_tab_mut().expect("right tab");
        right.remote_mut().expect("remote").pane.entries = vec![RemoteEntry {
            name: "project".to_string(),
            path: source.clone(),
            kind: FileKind::Directory,
            size: None,
            permissions: Some(0o755),
            modified_at: None,
            link_target: None,
        }];
        right.selection.selected_paths = vec![EntryPath::Remote(source.clone())];
        workspace.download_selection(cx);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("a folder download is enqueued");
    let AppCommand::StartTransfer(command) = command else {
        panic!("expected StartTransfer");
    };
    assert_eq!(
        command.destination,
        TransferEndpoint::Local(LocalPath::new("/tmp/downloads/project"))
    );
}

/// Double-clicking (or pressing Enter on) a local file hands it to its default
/// application — the Finder convention. Before this, the row did nothing at all.
#[gpui_kit::test]
fn opening_a_local_file_hands_it_to_the_system(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    install_system_path_seams();
    OPENED_SYSTEM_PATHS.with(|paths| paths.borrow_mut().clear());
    let (fixture, base) = temp_local_fixture("open-local-file");
    std::fs::write(fixture.join("note.txt"), b"hi").expect("fixture file");
    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });
    cx.run_until_parked();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_entry_at(PaneSlot::Left, 0, window, cx);
    });
    cx.run_until_parked();

    let expected = fixture.join("note.txt").display().to_string();
    OPENED_SYSTEM_PATHS.with(|paths| {
        assert_eq!(
            *paths.borrow(),
            vec![expected],
            "opening a local file requests the system default application"
        );
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace
                .left_tab()
                .expect("tab")
                .local()
                .expect("local")
                .path,
            Some(base_for_pane(&fixture)),
            "opening a file must not navigate the pane"
        );
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

fn base_for_pane(fixture: &std::path::Path) -> LocalPath {
    LocalPath::new(fixture.to_string_lossy().into_owned())
}

#[gpui_kit::test]
fn opening_large_remote_file_focuses_confirmation_modal(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    workspace.update_in(&mut cx, |workspace, _window, _cx| {
        workspace
            .right_tab_mut()
            .expect("tab")
            .remote_mut()
            .expect("remote")
            .pane
            .entries = vec![RemoteEntry {
            name: "huge.bin".into(),
            path: RemotePath::new("/home/tester/huge.bin"),
            kind: FileKind::File,
            size: Some(200 * 1024 * 1024),
            permissions: Some(0o644),
            modified_at: None,
            link_target: None,
        }];
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_entry_at(PaneSlot::Right, 0, window, cx);
        assert!(workspace.modal_inputs.large_edit_confirm.is_some());
        assert!(
            workspace.modal_focus.is_focused(window),
            "large edit confirmation receives focus when opened"
        );
    });
}

/// Opening a remote file still edits a temp copy; it must never reach the
/// system open path, because a download keeps the remote exec bit.
#[gpui_kit::test]
fn opening_a_remote_file_never_reaches_the_system_opener(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    install_system_path_seams();
    OPENED_SYSTEM_PATHS.with(|paths| paths.borrow_mut().clear());
    connect_and_drain(&workspace, &mut cx, &channels);

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace
            .right_tab_mut()
            .expect("tab")
            .remote_mut()
            .expect("remote")
            .pane
            .entries = vec![RemoteEntry {
            name: "run.sh".to_string(),
            path: RemotePath::new("/home/tester/run.sh"),
            kind: FileKind::File,
            size: Some(4),
            permissions: Some(0o755),
            modified_at: None,
            link_target: None,
        }];
        workspace.state.focused_slot = PaneSlot::Right;
        workspace.select_index(PaneSlot::Right, 0, cx);
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_entry_at(PaneSlot::Right, 0, window, cx);
    });
    cx.run_until_parked();

    OPENED_SYSTEM_PATHS.with(|paths| {
        assert!(
            paths.borrow().is_empty(),
            "a remote file must be edited in a temp copy, not executed: {:?}",
            paths.borrow()
        );
    });
    assert!(
        matches!(
            channels.command_rx.try_recv(),
            Ok(AppCommand::StartTransfer(_))
        ),
        "the remote open starts an edit download instead"
    );
}

/// A status line reports one action's outcome; it must not outlive that moment.
///
/// The fixture's home-folder listing is allowed to settle first: its completed
/// read retires its own loading line, and that path must not touch a message
/// set afterwards.
#[gpui_kit::test]
fn a_status_line_expires_after_its_lifetime(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();
    workspace.update(&mut cx, |workspace, cx| {
        workspace.show_status("Path copied: /tmp/a".into(), cx);
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("Path copied: /tmp/a")
        );
    });

    cx.cx
        .executor()
        .advance_clock(crate::workspace::view_state::StatusLine::LIFETIME);
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test(),
            None,
            "the line is gone once its lifetime elapses"
        );
    });
}

/// A newer line must survive an older line's timer firing.
#[gpui_kit::test]
fn a_newer_status_line_is_not_cleared_by_an_older_timer(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();
    workspace.update(&mut cx, |workspace, cx| {
        workspace.show_status("first".into(), cx);
    });
    cx.cx
        .executor()
        .advance_clock(crate::workspace::view_state::StatusLine::LIFETIME / 2);
    workspace.update(&mut cx, |workspace, cx| {
        workspace.show_status("second".into(), cx);
    });

    // Past the first line's deadline (t=6s), still inside the second line's
    // (shown at t=3s, deadline t=9s). Only the generation check keeps the older
    // timer from clearing the newer line.
    cx.cx.executor().advance_clock(
        crate::workspace::view_state::StatusLine::LIFETIME / 2 + Duration::from_millis(1),
    );
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("second"),
            "the older expiry must not clear the newer message"
        );
    });
}

/// A completed download offers reveal, and the button reveals the file it wrote.
#[gpui_kit::test]
fn a_completed_download_reveals_its_destination(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    install_system_path_seams();
    REVEALED_PATHS.with(|paths| paths.borrow_mut().clear());
    let destination = LocalPath::new("/tmp/downloads/report.pdf");
    workspace.update(&mut cx, |_workspace, cx| {
        seed_finished_transfer(
            cx,
            TransferId(70),
            TransferDirection::Download,
            TransferEndpoint::Remote(RemotePath::new("/srv/report.pdf")),
            TransferEndpoint::Local(destination.clone()),
        );
    });
    cx.run_until_parked();

    workspace.update(&mut cx, |workspace, cx| {
        workspace.reveal_transfer_destination(TransferId(70), cx);
    });
    cx.run_until_parked();

    REVEALED_PATHS.with(|paths| {
        assert_eq!(
            *paths.borrow(),
            vec![destination.as_str().to_string()],
            "reveal points at the downloaded file"
        );
    });
}

/// An upload's destination lives on the server, so revealing it must say so
/// rather than opening a meaningless local path.
#[gpui_kit::test]
fn revealing_a_remote_destination_reports_instead_of_opening_it(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    install_system_path_seams();
    REVEALED_PATHS.with(|paths| paths.borrow_mut().clear());
    workspace.update(&mut cx, |_workspace, cx| {
        seed_finished_transfer(
            cx,
            TransferId(71),
            TransferDirection::Upload,
            TransferEndpoint::Local(LocalPath::new("/tmp/dest/report.pdf")),
            TransferEndpoint::Remote(RemotePath::new("/srv/report.pdf")),
        );
    });
    cx.run_until_parked();

    workspace.update(&mut cx, |workspace, cx| {
        workspace.reveal_transfer_destination(TransferId(71), cx);
    });
    cx.run_until_parked();

    REVEALED_PATHS.with(|paths| {
        assert!(
            paths.borrow().is_empty(),
            "a remote destination is never revealed locally"
        );
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("This file is on the server.")
        );
    });
}

/// Publish a plan whose single job is already `Completed`.
fn seed_finished_transfer(
    cx: &mut gpui_kit::App,
    id: TransferId,
    direction: TransferDirection,
    source: TransferEndpoint,
    destination: TransferEndpoint,
) {
    use crate::resources::ActiveTransfers as _;
    use macsftp_core::{
        ConflictPolicy, MetadataPolicy, Timestamp, TransferJob, TransferPlan, TransferPlanId,
        TransferPlanSnapshot, TransferPlanState, TransferState,
    };
    let job = TransferJob {
        id,
        direction,
        source,
        destination,
        state: TransferState::Queued,
        metadata_policy: MetadataPolicy::default(),
        conflict_policy: ConflictPolicy::default(),
        warnings: Vec::new(),
        created_at: Timestamp::from_secs_since_epoch(1),
    };
    let plan = TransferPlan {
        id: TransferPlanId(id.0),
        root_job_id: id,
        remote_connection_key: None,
        source_root: job.source.clone(),
        destination_root: job.destination.clone(),
        state: TransferPlanState::Queued,
        planned_count: 1,
        total_bytes: None,
        child_jobs: Vec::new(),
        conflict_policy: job.conflict_policy.clone(),
    };
    cx.apply_transfer_event(
        &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot {
            plan,
            root_job: job,
        })),
        Timestamp::from_secs_since_epoch(1),
    );
    cx.apply_transfer_event(
        &TransferEvent::Completed { transfer_id: id },
        Timestamp::from_secs_since_epoch(2),
    );
}

/// Go to Folder opens pre-filled with the pane's current path, selected, so
/// navigating to a sibling directory means typing one segment instead of the
/// whole path.
#[gpui_kit::test]
fn go_to_path_prefills_the_current_folder(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("goto-prefill");
    set_local_path_and_wait(&workspace, &mut cx, base.clone());
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Left, window, cx);
        workspace.open_go_to_path(window, cx);
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.go_to_path.open);
        assert_eq!(
            workspace.go_to_path.input.value(),
            fixture.to_string_lossy(),
            "the dialog starts from the folder being shown"
        );
        assert!(
            !workspace.go_to_path.select_on_first_render,
            "the selection was applied to the fresh field"
        );
    });

    // The same path round-trips: pressing Enter with the prefill navigates to
    // where the pane already is and does not error.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.submit_go_to_path(window, cx);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert!(!workspace.go_to_path.open);
        assert_eq!(
            workspace
                .left_tab()
                .expect("tab")
                .local()
                .expect("local")
                .path,
            Some(base),
            "the pane stays on the pre-filled folder"
        );
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

/// Submitting an edited prefill navigates to the edited path: the selection
/// must have left the field editable, not read-only.
#[gpui_kit::test]
fn go_to_path_prefill_is_editable(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("goto-edit");
    let sibling = fixture.join("other");
    std::fs::create_dir_all(&sibling).expect("sibling dir");
    set_local_path_and_wait(&workspace, &mut cx, base.clone());
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Left, window, cx);
        workspace.open_go_to_path(window, cx);
    });
    cx.run_until_parked();

    // Simulate the user editing the selected prefill down to the fixture root
    // and pressing Enter.
    workspace.update(&mut cx, |workspace, _cx| {
        workspace
            .go_to_path
            .input
            .set_value(fixture.to_string_lossy().into_owned());
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.submit_go_to_path(window, cx);
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace
                .left_tab()
                .expect("tab")
                .local()
                .expect("local")
                .path,
            Some(base_for_pane(&fixture)),
            "the edited prefill navigated to the fixture root"
        );
    });
    let _ = std::fs::remove_dir_all(&fixture);
    let _ = std::fs::remove_dir_all(&sibling);
}

/// The password field starts masked and its Show/Hide toggle flips the mask
/// without touching the stored value. A fresh form always starts masked.
#[gpui_kit::test]
fn password_reveal_toggles_the_mask(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
    });
    cx.run_until_parked();

    workspace.update(&mut cx, |workspace, _cx| {
        let form = workspace
            .connect_form_ui
            .form
            .as_mut()
            .expect("the connect form opened");
        form.password.set_value("s3cret-password");
        assert!(!form.show_password, "a fresh form starts masked");
    });
    cx.run_until_parked();

    // Masked by default: the toggle reads "Show".
    cx.update(|window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find(("connect-reveal", 3usize)).label(),
            Some("Show"),
            "a fresh form offers Show, not Hide"
        );
    });

    // Show: the flag flips, the value stays, the toggle reads "Hide".
    workspace.update(&mut cx, |workspace, _cx| {
        let form = workspace.connect_form_ui.form.as_mut().expect("form");
        form.show_password = true;
    });
    cx.update(|window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find(("connect-reveal", 3usize)).label(),
            Some("Hide"),
            "the revealed field offers Hide"
        );
    });

    // Hide again: the value survives, the mask returns.
    workspace.update(&mut cx, |workspace, _cx| {
        let form = workspace.connect_form_ui.form.as_mut().expect("form");
        form.show_password = false;
        assert_eq!(form.password.value(), "s3cret-password");
    });

    // A form opened from a saved profile starts masked too, even when the
    // previous form was left revealed.
    workspace.update(&mut cx, |workspace, _cx| {
        let form = workspace.connect_form_ui.form.as_mut().expect("form");
        form.show_password = true;
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        let form = workspace.connect_form_ui.form.as_ref().expect("form");
        assert!(
            !form.show_password,
            "a reopened form starts masked, never inheriting the reveal"
        );
    });
}

#[gpui_kit::test]
fn right_clicking_recent_row_focuses_pane_and_stops_bubbling(cx: &mut TestAppContext) {
    let (workspace, mut cx, _) = init_workspace(cx);
    let recent_id = workspace.update_in(&mut cx, |_workspace, _window, cx| {
        cx.resources_mut()
            .recents
            .upsert(macsftp_storage::RecentEntryInput {
                host: "recent.example.com".into(),
                port: 22,
                username: "alice".into(),
                profile_id: None,
                display_name: Some("Recent".into()),
                last_remote_path: None,
                last_connected_at: 1,
            })
            .expect("seed recent row");
        cx.resources().recents.entries()[0].id
    });
    cx.run_until_parked();

    assert_eq!(
        recent_id, 1,
        "the isolated recent store allocates its first id"
    );
    let row = cx
        .debug_bounds("recent-right-1")
        .expect("right pane recent row is visible");
    let request_id_before =
        workspace.read_with(&cx, |workspace, _| workspace.context_menu_request_id);
    right_click_local_pane(&mut cx, row.center());

    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.focused_slot, PaneSlot::Right);
        assert_eq!(
            workspace.context_menu_request_id,
            request_id_before + 1,
            "the row opens only its own context menu, without bubbling into the pane"
        );
    });
}

/// The recent-connections context menu targets the exact row: reconnecting,
/// copying its endpoint, or forgetting that one entry — nothing disabled,
/// because none of it needs a session.
#[gpui_kit::test]
fn recent_connections_menu_targets_the_row(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    cx.run_until_parked();

    // The successful connect registered the recent entry this menu targets.
    let recent_id = workspace.read_with(&cx, |_, cx| {
        cx.resources()
            .recents
            .entries()
            .first()
            .expect("a successful connect registers a recent")
            .id
    });

    workspace.update(&mut cx, |workspace, cx| {
        workspace.forget_recent_connection(recent_id, cx);
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, cx| {
        assert!(
            cx.resources().recents.entries().is_empty(),
            "forgetting removes the targeted entry"
        );
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("Removed from Recent Connections.")
        );
    });

    // Forgetting an already-gone id is a no-op, not an error.
    workspace.update(&mut cx, |workspace, cx| {
        workspace.forget_recent_connection(recent_id + 100, cx);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |_, cx| {
        assert!(
            cx.resources().recents.entries().is_empty(),
            "the no-op forget leaves the store alone"
        );
    });
}

/// Copying a recent connection's endpoint puts `user@host:port` on the
/// clipboard — the string a terminal needs — without connecting.
#[gpui_kit::test]
fn copying_a_recent_endpoint_copies_user_host_port(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    cx.run_until_parked();

    let recent_id = workspace.read_with(&cx, |_, cx| {
        cx.resources()
            .recents
            .entries()
            .first()
            .expect("recent registered")
            .id
    });
    cx.update(|_window, cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("".into())));

    workspace.update(&mut cx, |workspace, cx| {
        workspace.copy_recent_endpoint(recent_id, cx);
    });
    cx.update(|_window, cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("tester@mock.example.com:22".to_string()),
            "the endpoint is user@host:port"
        );
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("Endpoint copied: tester@mock.example.com:22")
        );
    });
}

/// The divider between the panes sets how much width each side gets, and the
/// split survives a window resize because it is stored as a ratio.
#[gpui_kit::test]
fn pane_divider_sets_the_split_between_the_panes(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.simulate_resize(size(px(1200.0), px(800.0)));
    cx.run_until_parked();

    let local_before = cx
        .debug_bounds("left-file-pane")
        .expect("left pane is laid out");
    let remote_before = cx
        .debug_bounds("right-file-pane")
        .expect("right pane is laid out");
    let divider = cx
        .debug_bounds("pane-divider")
        .expect("the divider is laid out");
    assert!(
        divider.left() >= local_before.right() - px(1.0)
            && divider.right() <= remote_before.left() + px(1.0),
        "the divider sits between the panes: {divider:?} {local_before:?} {remote_before:?}"
    );
    let total = local_before.size.width + remote_before.size.width;
    let local_share = local_before.size.width / total;
    assert!(
        (local_share - 0.5).abs() < 0.02,
        "the panes start evenly split: {local_share}"
    );

    // Dragging the divider gives the left pane less room.
    workspace.update(&mut cx, |workspace, cx| {
        workspace.pane_split_ratio = 0.3;
        cx.notify();
    });
    cx.run_until_parked();
    let local_after = cx
        .debug_bounds("left-file-pane")
        .expect("left pane is laid out");
    let remote_after = cx
        .debug_bounds("right-file-pane")
        .expect("right pane is laid out");
    let total_after = local_after.size.width + remote_after.size.width;
    let share = local_after.size.width / total_after;
    assert!(
        (share - 0.3).abs() < 0.02,
        "the divider's ratio drives the split: {share}"
    );

    // The ratio survives a window resize that still leaves room for it.
    cx.simulate_resize(size(px(1400.0), px(900.0)));
    cx.run_until_parked();
    let local_resized = cx
        .debug_bounds("left-file-pane")
        .expect("left pane is laid out");
    let remote_resized = cx
        .debug_bounds("right-file-pane")
        .expect("right pane is laid out");
    let total_resized = local_resized.size.width + remote_resized.size.width;
    let share_resized = local_resized.size.width / total_resized;
    assert!(
        (share_resized - 0.3).abs() < 0.02,
        "the ratio survives a resize: {share_resized}"
    );
}

/// The divider stops where a pane would become unusable.
#[gpui_kit::test]
fn pane_divider_stops_at_the_usable_limits(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.simulate_resize(size(px(1200.0), px(800.0)));
    cx.run_until_parked();

    workspace.update(&mut cx, |workspace, cx| {
        workspace.pane_split_ratio = 0.0;
        cx.notify();
    });
    cx.run_until_parked();
    let local = cx
        .debug_bounds("left-file-pane")
        .expect("left pane is laid out");
    let remote = cx
        .debug_bounds("right-file-pane")
        .expect("right pane is laid out");
    assert!(
        local.size.width > px(0.0) && remote.size.width > px(0.0),
        "neither pane collapses: {local:?} {remote:?}"
    );
    assert!(
        local.size.width / (local.size.width + remote.size.width) >= 0.2,
        "the local pane keeps a usable share"
    );
    assert!(
        local.size.width >= crate::workspace::pane_split::MIN_PANE_WIDTH,
        "the pane keeps enough width for its path bar: {local:?}"
    );
}

/// A download whose source cannot be named still queues the other sources and
/// says how many started, instead of cancelling the ones already queued.
#[gpui_kit::test]
fn a_download_with_an_unusable_name_keeps_the_other_sources(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace
            .left_tab_mut()
            .expect("left tab")
            .local_mut()
            .expect("local")
            .path = Some(LocalPath::new("/tmp/downloads"));
        let right = workspace.right_tab_mut().expect("right tab");
        // A name with a control character cannot become a local file name.
        let entries = vec![
            RemoteEntry {
                name: "good.txt".to_string(),
                path: RemotePath::new("/home/tester/good.txt"),
                kind: FileKind::File,
                size: Some(1),
                permissions: Some(0o644),
                modified_at: None,
                link_target: None,
            },
            RemoteEntry {
                name: "bad\u{1}name.txt".to_string(),
                path: RemotePath::new("/home/tester/bad\u{1}name.txt"),
                kind: FileKind::File,
                size: Some(1),
                permissions: Some(0o644),
                modified_at: None,
                link_target: None,
            },
        ];
        right.selection.selected_paths = entries
            .iter()
            .map(|entry| EntryPath::Remote(entry.path.clone()))
            .collect();
        right.remote_mut().expect("remote").pane.entries = entries;
        workspace.download_selection(cx);
    });

    let mut queued = 0;
    while let Ok(command) = channels.command_rx.try_recv() {
        if matches!(command, AppCommand::StartTransfer(_)) {
            queued += 1;
        }
    }
    assert_eq!(queued, 1, "the usable source is still downloaded");
    workspace.read_with(&cx, |workspace, _| {
        let message = workspace.status_message_for_test().unwrap_or_default();
        assert!(
            message.contains("1 could not be started"),
            "the user is told one item did not start: {message:?}"
        );
    });
}

/// A divider drag keeps working after the pointer leaves the divider's own
/// five points — which is the first thing a horizontal drag does. Drag events
/// are dispatched by hitbox, so a listener on the divider would stop firing.
#[gpui_kit::test]
fn a_divider_drag_continues_after_the_pointer_leaves_the_divider(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.simulate_resize(size(px(1000.0), px(700.0)));
    cx.run_until_parked();

    let divider = cx
        .debug_bounds("pane-divider")
        .expect("the divider is laid out");
    let start = divider.center();

    // Grab the divider.
    cx.simulate_event(gpui_kit::MouseDownEvent {
        position: start,
        button: gpui_kit::MouseButton::Left,
        click_count: 1,
        ..Default::default()
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.pane_split_drag.is_some(),
            "the press starts a divider drag"
        );
    });

    // Move well past the divider's box, the way a real drag does.
    let target_x = start.x + px(180.0);
    cx.simulate_event(gpui_kit::MouseMoveEvent {
        position: point(target_x, start.y),
        ..Default::default()
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.pane_split_ratio > 0.5,
            "the drag kept tracking the pointer away from the divider: {}",
            workspace.pane_split_ratio
        );
    });

    // Releasing anywhere ends it.
    cx.simulate_event(gpui_kit::MouseUpEvent {
        position: point(target_x, start.y),
        button: gpui_kit::MouseButton::Left,
        click_count: 1,
        ..Default::default()
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.pane_split_drag.is_none(), "the drag ends");
    });
}

/// The divider's anchor is its own position, not the pointer's: grabbing it
/// near an edge must not make it jump to the pointer on the first move.
#[gpui_kit::test]
fn grabbing_the_divider_off_centre_does_not_move_it(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.simulate_resize(size(px(1000.0), px(700.0)));
    cx.run_until_parked();

    let divider = cx
        .debug_bounds("pane-divider")
        .expect("the divider is laid out");
    // Press on the divider's left edge rather than its centre.
    let grab = point(divider.left() + px(0.5), divider.center().y);
    cx.simulate_event(gpui_kit::MouseDownEvent {
        position: grab,
        button: gpui_kit::MouseButton::Left,
        click_count: 1,
        ..Default::default()
    });
    cx.run_until_parked();
    let ratio_after_grab = workspace.read_with(&cx, |workspace, _| workspace.pane_split_ratio);

    // A one-pixel move keeps the split essentially unchanged.
    cx.simulate_event(gpui_kit::MouseMoveEvent {
        position: point(grab.x + px(1.0), grab.y),
        ..Default::default()
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        let moved = (workspace.pane_split_ratio - ratio_after_grab).abs();
        assert!(
            moved < 0.01,
            "a one-pixel drag barely moves the split, not to the pointer: {moved}"
        );
    });
}

/// Releasing the divider drag outside the content row still ends it: otherwise
/// letting go over the tab bar would leave the divider stuck to the pointer.
#[gpui_kit::test]
fn releasing_a_divider_drag_outside_the_content_ends_it(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.simulate_resize(size(px(1000.0), px(700.0)));
    cx.run_until_parked();

    let divider = cx
        .debug_bounds("pane-divider")
        .expect("the divider is laid out");
    let start = divider.center();
    cx.simulate_event(gpui_kit::MouseDownEvent {
        position: start,
        button: gpui_kit::MouseButton::Left,
        click_count: 1,
        ..Default::default()
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.pane_split_drag.is_some(), "the drag started");
    });

    // Release over the tab bar, above the content row.
    cx.simulate_event(gpui_kit::MouseUpEvent {
        position: point(start.x, px(6.0)),
        button: gpui_kit::MouseButton::Left,
        click_count: 1,
        ..Default::default()
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.pane_split_drag.is_none(),
            "a release anywhere in the window ends the drag"
        );
    });
}

/// An entry that is not a regular file has no application to open it with, and
/// handing a FIFO or socket to LaunchServices can block. The pane says so
/// instead of trying.
#[gpui_kit::test]
fn opening_a_non_regular_local_entry_reports_instead_of_launching(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    install_system_path_seams();
    OPENED_SYSTEM_PATHS.with(|paths| paths.borrow_mut().clear());

    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.left_tab_mut().expect("left tab");
        tab.local_mut().expect("local").entries = vec![macsftp_core::LocalEntry {
            name: "daemon.sock".to_string(),
            path: LocalPath::new("/tmp/daemon.sock"),
            kind: FileKind::Other,
            size: None,
            permissions: None,
            modified_at: None,
            link_target: None,
            is_hidden: false,
        }];
        workspace.state.focused_slot = PaneSlot::Left;
        workspace.open_entry_at(PaneSlot::Left, 0, window, cx);
    });
    cx.run_until_parked();

    OPENED_SYSTEM_PATHS.with(|paths| {
        assert!(
            paths.borrow().is_empty(),
            "a socket is never handed to LaunchServices: {:?}",
            paths.borrow()
        );
    });
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("This item can’t be opened."),
            "the user is told why nothing opened"
        );
    });
}

/// Leaving a sign-in method drops the secret that belonged to it, and a reveal
/// never survives the switch: coming back has to ask before showing characters.
#[gpui_kit::test]
fn switching_the_sign_in_method_drops_the_old_secret_and_the_reveal(cx: &mut TestAppContext) {
    use macsftp_core::AuthMethodKind;

    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
    });
    cx.run_until_parked();

    workspace.update(&mut cx, |workspace, _cx| {
        let form = workspace.connect_form_ui.form.as_mut().expect("form");
        form.password.set_value("s3cret-password");
        form.show_password = true;
        form.set_auth_method(AuthMethodKind::PrivateKey);
        assert!(
            form.password.value().is_empty(),
            "the password stops living in the form once the method changes"
        );
        assert!(
            !form.show_password,
            "the reveal does not survive the switch"
        );

        form.passphrase.set_value("key-passphrase");
        form.show_passphrase = true;
        form.set_auth_method(AuthMethodKind::Password);
        assert!(
            form.passphrase.value().is_empty(),
            "the passphrase goes the same way"
        );
        assert!(!form.show_passphrase);
    });

    // Returning to a method asks again rather than remembering the reveal.
    workspace.update(&mut cx, |workspace, _cx| {
        let form = workspace.connect_form_ui.form.as_mut().expect("form");
        form.set_auth_method(AuthMethodKind::SshAgent);
        assert!(!form.show_password, "an agent sign-in reveals nothing");
    });
}

/// The drawer is not virtualized, so a section builds a bounded page of rows
/// and offers the rest behind a control. A mass transfer has one row per file.
#[gpui_kit::test]
fn a_long_transfer_section_pages_its_rows(cx: &mut TestAppContext) {
    use macsftp_core::{
        ConflictPolicy, MetadataPolicy, TransferJob, TransferPlan, TransferPlanSnapshot,
        TransferPlanState, TransferState,
    };

    let (workspace, mut cx, _channels) = init_workspace(cx);
    let total = crate::workspace::view_state::TransferDrawerUi::MAX_VISIBLE_ROWS + 5;
    workspace.update(&mut cx, |_workspace, cx| {
        for index in 0..total {
            let id = macsftp_core::TransferId(500 + index as u64);
            let job = TransferJob {
                id,
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new(format!("/tmp/{index}.txt"))),
                destination: TransferEndpoint::Remote(RemotePath::new(format!("/srv/{index}.txt"))),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: macsftp_core::Timestamp::from_secs_since_epoch(1),
            };
            let plan = TransferPlan {
                id: macsftp_core::TransferPlanId(id.0),
                root_job_id: id,
                remote_connection_key: None,
                source_root: job.source.clone(),
                destination_root: job.destination.clone(),
                state: TransferPlanState::Queued,
                planned_count: 1,
                total_bytes: None,
                child_jobs: Vec::new(),
                conflict_policy: ConflictPolicy::default(),
            };
            let now = macsftp_core::Timestamp::from_secs_since_epoch(1);
            cx.apply_transfer_event(
                &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot {
                    plan,
                    root_job: job,
                })),
                now,
            );
            cx.apply_transfer_event(
                &TransferEvent::Completed { transfer_id: id },
                macsftp_core::Timestamp::from_secs_since_epoch(2),
            );
        }
        cx.notify();
    });
    cx.simulate_resize(size(px(900.0), px(700.0)));
    cx.run_until_parked();
    // A tall drawer keeps the section header and the page inside the scroll
    // viewport, so the test can click them by position.
    workspace.update(&mut cx, |workspace, _cx| {
        workspace.set_drawer_height(px(600.0), px(700.0));
    });
    cx.run_until_parked();

    // The Completed section starts collapsed, so nothing is built for it yet.
    let row_present = |cx: &mut VisualTestContext, id: u64| {
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.try_find(("transfer-row", id)).is_some()
        })
    };
    assert!(
        !row_present(&mut cx, 500),
        "a collapsed section builds no rows"
    );

    // Expanding it builds only the first page.
    cx.dispatch_action(ShowTransferDrawer);
    let toggle = cx
        .debug_bounds("toggle-completed")
        .expect("the Completed section header is visible");
    cx.simulate_click(toggle.center(), gpui_kit::Modifiers::default());
    cx.run_until_parked();
    assert!(
        row_present(&mut cx, 500),
        "the first row of the page is built"
    );
    let page_end = 500 + crate::workspace::view_state::TransferDrawerUi::MAX_VISIBLE_ROWS as u64;
    assert!(
        !row_present(&mut cx, page_end),
        "rows past the page are not built"
    );
    assert!(
        cx.debug_bounds("toggle-completed-more").is_some(),
        "the rest is offered behind a control"
    );

    // The control reveals them. Its own row sits past the page, below the
    // drawer's viewport, so this drives the transition the control fires
    // instead of clicking a position that is scrolled out of view.
    workspace.update(&mut cx, |workspace, cx| {
        workspace.transfer_drawer.set_showing_all(
            crate::workspace::view_state::TransferSection::Completed,
            true,
        );
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        row_present(&mut cx, page_end),
        "showing all builds the remaining rows"
    );
}

/// "Cancel All Transfers" is reachable the way every frequent command is: a
/// chord, a menu item and a palette entry, all naming the same action.
#[gpui_kit::test]
fn cancel_all_transfers_is_reachable_from_chord_menu_and_palette(cx: &mut TestAppContext) {
    use crate::app_actions::CancelAllTransfers;

    assert_eq!(
        crate::palette_commands::labeled_shortcut("Cancel All Transfers", "CancelAllTransfers"),
        "Cancel All Transfers (⌘.)",
        "the registry knows the chord, so tooltips and palette rows agree"
    );
    assert!(
        crate::palette_commands::all_palette_commands()
            .iter()
            .any(|command| command.id == "CancelAllTransfers"),
        "the palette lists the command"
    );

    let (workspace, mut cx, channels) = init_workspace(cx);
    // Two running transfers, each its own plan.
    for index in 0..2u64 {
        let id = TransferId(700 + index);
        let job = macsftp_core::TransferJob {
            id,
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new(format!("/tmp/{index}.txt"))),
            destination: TransferEndpoint::Remote(RemotePath::new(format!("/srv/{index}.txt"))),
            state: TransferState::Running {
                bytes_done: 0,
                bytes_total: Some(10),
                started_at: macsftp_core::Timestamp::from_secs_since_epoch(1),
            },
            metadata_policy: macsftp_core::MetadataPolicy::default(),
            conflict_policy: macsftp_core::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: macsftp_core::Timestamp::from_secs_since_epoch(1),
        };
        let plan = macsftp_core::TransferPlan {
            id: macsftp_core::TransferPlanId(id.0),
            root_job_id: id,
            remote_connection_key: None,
            source_root: job.source.clone(),
            destination_root: job.destination.clone(),
            state: macsftp_core::TransferPlanState::Queued,
            planned_count: 1,
            total_bytes: Some(10),
            child_jobs: Vec::new(),
            conflict_policy: macsftp_core::ConflictPolicy::default(),
        };
        cx.update(|_window, cx| {
            cx.apply_transfer_event(
                &TransferEvent::PlanStarted(Box::new(macsftp_core::TransferPlanSnapshot {
                    plan,
                    root_job: job,
                })),
                macsftp_core::Timestamp::from_secs_since_epoch(1),
            );
        });
    }
    while channels.command_rx.try_recv().is_ok() {}

    cx.dispatch_action(CancelAllTransfers);

    let mut cancelled = Vec::new();
    while let Ok(command) = channels.command_rx.try_recv() {
        if let AppCommand::CancelTransfer { transfer_id, .. } = command {
            cancelled.push(transfer_id);
        }
    }
    cancelled.sort_by_key(|id| id.0);
    assert_eq!(
        cancelled,
        vec![TransferId(700), TransferId(701)],
        "the chord cancels every running transfer"
    );
    let _ = &workspace;
}

#[gpui_kit::test]
fn retry_failed_transfers_dispatches_only_retryable_visible_jobs(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let now = macsftp_core::Timestamp::from_secs_since_epoch(1);
    let make_job = |id: u64, state: TransferState| macsftp_core::TransferJob {
        id: TransferId(id),
        direction: TransferDirection::Upload,
        source: TransferEndpoint::Local(LocalPath::new(format!("/tmp/{id}.txt"))),
        destination: TransferEndpoint::Remote(RemotePath::new(format!("/srv/{id}.txt"))),
        state,
        metadata_policy: macsftp_core::MetadataPolicy::default(),
        conflict_policy: macsftp_core::ConflictPolicy::default(),
        warnings: Vec::new(),
        created_at: now,
    };
    let seed_event = |id: u64, state: TransferState| {
        let job = make_job(id, state.clone());
        let plan_state = match &state {
            TransferState::Failed { error, .. } => macsftp_core::TransferPlanState::Failed {
                error: error.clone(),
            },
            TransferState::Completed => macsftp_core::TransferPlanState::Completed,
            _ => macsftp_core::TransferPlanState::Queued,
        };
        let plan = macsftp_core::TransferPlan {
            id: macsftp_core::TransferPlanId(id),
            root_job_id: TransferId(id),
            remote_connection_key: None,
            source_root: job.source.clone(),
            destination_root: job.destination.clone(),
            state: plan_state,
            planned_count: 1,
            total_bytes: Some(10),
            child_jobs: Vec::new(),
            conflict_policy: macsftp_core::ConflictPolicy::default(),
        };
        TransferEvent::PlanStarted(Box::new(macsftp_core::TransferPlanSnapshot {
            plan,
            root_job: job,
        }))
    };

    cx.update(|_window, cx| {
        cx.apply_transfer_event(
            &seed_event(
                800,
                TransferState::Failed {
                    retryable: true,
                    error: Box::new(
                        macsftp_core::UserFacingError::new(
                            macsftp_core::ErrorCode::NetworkTimeout,
                            "Timed out",
                            "Try again.",
                        )
                        .with_retryable(true),
                    ),
                },
            ),
            now,
        );
        cx.apply_transfer_event(
            &seed_event(
                801,
                TransferState::Failed {
                    retryable: false,
                    error: Box::new(macsftp_core::UserFacingError::new(
                        macsftp_core::ErrorCode::PermissionDenied,
                        "Denied",
                        "Check permissions.",
                    )),
                },
            ),
            now,
        );
        cx.apply_transfer_event(&seed_event(802, TransferState::Completed), now);
    });
    while channels.command_rx.try_recv().is_ok() {}

    cx.update(|window, cx| {
        workspace.update(cx, |workspace, _cx| {
            workspace.transfer_drawer.open = true;
        });
        window.render_frame(cx);
        assert!(
            window.find("retry-failed-transfers").label().is_some(),
            "Retry Failed button must render when retryable failed jobs exist"
        );
        workspace.update(cx, |workspace, cx| {
            workspace.retry_failed_transfers(cx);
        });
        assert!(
            cx.transfers().find_job(TransferId(800)).is_none(),
            "retried empty failed planning root must be removed so the replacement plan is not shadowed"
        );
    });

    let mut retried = Vec::new();
    while let Ok(command) = channels.command_rx.try_recv() {
        if let AppCommand::RetryTransfer { transfer_id } = command {
            retried.push(transfer_id);
        }
    }
    assert_eq!(
        retried,
        vec![TransferId(800)],
        "only retryable failed visible jobs should be retried"
    );
}

#[gpui_kit::test]
fn retry_transfer_transitions_store_and_accepts_subsequent_running_and_completion(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let now = Timestamp::from_secs_since_epoch(600);
    let plan_id = TransferPlanId(88);
    let root_id = TransferId(900);
    let child_id = TransferId(901);

    let make_job = |id: TransferId, state: TransferState| TransferJob {
        id,
        direction: TransferDirection::Download,
        source: TransferEndpoint::Remote(RemotePath::new("/srv/retry.bin")),
        destination: TransferEndpoint::Local(LocalPath::new("/tmp/retry.bin")),
        state,
        metadata_policy: MetadataPolicy::default(),
        conflict_policy: ConflictPolicy::Ask,
        warnings: Vec::new(),
        created_at: now,
    };

    cx.update(|_window, cx| {
        cx.apply_transfer_event(
            &TransferEvent::PlanStarted(Box::new(macsftp_core::TransferPlanSnapshot {
                plan: macsftp_core::TransferPlan {
                    id: plan_id,
                    root_job_id: root_id,
                    remote_connection_key: None,
                    source_root: TransferEndpoint::Remote(RemotePath::new("/srv")),
                    destination_root: TransferEndpoint::Local(LocalPath::new("/tmp")),
                    state: TransferPlanState::Planning,
                    planned_count: 0,
                    total_bytes: None,
                    child_jobs: Vec::new(),
                    conflict_policy: ConflictPolicy::Ask,
                },
                root_job: make_job(root_id, TransferState::Planning),
            })),
            now,
        );
        cx.apply_transfer_event(
            &TransferEvent::PlanProgress(macsftp_core::TransferPlanProgress {
                plan_id,
                planned_count: 1,
                total_bytes: Some(100),
                child_jobs: vec![make_job(child_id, TransferState::Queued)],
            }),
            now,
        );
        cx.apply_transfer_event(&TransferEvent::PlanCompleted { plan_id }, now);
        cx.apply_transfer_event(
            &TransferEvent::Failed(macsftp_core::TransferFailure {
                transfer_id: child_id,
                error: macsftp_core::UserFacingError::new(
                    macsftp_core::ErrorCode::NetworkTimeout,
                    "Timed out",
                    "Try again.",
                )
                .with_retryable(true),
            }),
            now,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}

    workspace.update(&mut cx, |workspace, cx| {
        workspace.retry_transfer(child_id, cx);
    });
    assert!(matches!(
        channels.command_rx.try_recv(),
        Ok(AppCommand::RetryTransfer { transfer_id }) if transfer_id == child_id
    ));

    cx.update(|_window, cx| {
        assert!(cx.apply_transfer_event(
            &TransferEvent::Running(macsftp_core::TransferSnapshot {
                job: make_job(
                    child_id,
                    TransferState::Running {
                        bytes_done: 0,
                        bytes_total: Some(100),
                        started_at: now,
                    },
                ),
            }),
            now,
        ));
        assert!(cx.apply_transfer_event(
            &TransferEvent::Completed {
                transfer_id: child_id,
            },
            now,
        ));
        assert_eq!(
            cx.transfers().find_plan(plan_id).map(|p| &p.state),
            Some(&TransferPlanState::Completed)
        );
        assert_eq!(cx.transfers().just_finished_plan, Some(plan_id));
    });
}

/// Finder's Cmd-C / Cmd-V for files: copy on one side, paste on the other, and
/// the paste is the transfer that moves them.
#[gpui_kit::test]
fn copying_then_pasting_into_the_server_pane_uploads(cx: &mut TestAppContext) {
    use crate::app_actions::{CopyFiles, PasteFiles};

    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    let (fixture, base) = temp_local_fixture("copy-paste");
    for name in ["one.txt", "two.txt"] {
        std::fs::write(fixture.join(name), b"x").expect("fixture file");
    }
    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });
    cx.dispatch_action(SelectAllEntries);
    cx.run_until_parked();

    cx.dispatch_action(CopyFiles);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.file_clipboard.paths().len(),
            2,
            "both selected files are remembered"
        );
    });

    // Pasting on the server side is the upload.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Right, window, cx);
    });
    cx.dispatch_action(PasteFiles);
    cx.run_until_parked();

    let command = channels
        .command_rx
        .try_recv()
        .expect("pasting into the server pane starts a transfer");
    match command {
        AppCommand::StartTransfer(command) => {
            assert_eq!(command.direction, TransferDirection::Upload);
            assert_eq!(command.sources.len(), 2, "both copied files move");
        }
        other => panic!("expected StartTransfer, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&fixture);
}

/// Pasting into the pane the files already live in says so rather than doing
/// nothing: a copy within one folder needs a server-side copy this client does
/// not have.
#[gpui_kit::test]
fn pasting_into_the_same_pane_reports_instead_of_moving(cx: &mut TestAppContext) {
    use crate::app_actions::{CopyFiles, PasteFiles};

    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    let (fixture, base) = temp_local_fixture("copy-paste-same");
    std::fs::write(fixture.join("one.txt"), b"x").expect("fixture file");
    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });
    cx.dispatch_action(SelectAllEntries);
    cx.run_until_parked();
    while channels.command_rx.try_recv().is_ok() {}

    cx.dispatch_action(CopyFiles);
    cx.dispatch_action(PasteFiles);
    cx.run_until_parked();

    assert!(
        channels.command_rx.try_recv().is_err(),
        "a same-folder paste starts no transfer"
    );
    workspace.read_with(&cx, |workspace, _| {
        let message = workspace.status_message_for_test().unwrap_or_default();
        assert!(
            message.contains("already in this folder"),
            "the user is told why nothing moved: {message:?}"
        );
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

/// Pasting with nothing copied reports instead of silently doing nothing.
#[gpui_kit::test]
fn pasting_an_empty_file_clipboard_reports(cx: &mut TestAppContext) {
    use crate::app_actions::PasteFiles;

    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.dispatch_action(PasteFiles);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.status_message_for_test().as_deref(),
            Some("Nothing to paste.")
        );
    });
}

/// The divider position and the drawer height are part of the window the user
/// left, so a restart should not put them back to the defaults.
#[gpui_kit::test]
fn the_window_layout_survives_a_restart(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.simulate_resize(size(px(1000.0), px(800.0)));
    workspace.update(&mut cx, |workspace, cx| {
        workspace.pane_split_ratio = 0.62;
        workspace.set_drawer_height(px(220.0), px(800.0));
        cx.notify();
    });
    cx.run_until_parked();

    let snapshot = workspace.read_with(&cx, |workspace, _| workspace.build_session_snapshot());
    assert_eq!(snapshot.pane_split_ratio, Some(0.62));
    assert_eq!(snapshot.transfer_drawer_height, Some(220.0));

    // Reopen a window from that snapshot with the same globals.
    let client = RuntimeClient::new(
        BridgeChannels::new(&RuntimeBridgeConfig::default())
            .command_tx
            .clone(),
    );
    let restored = cx.cx.add_window(|window, cx| {
        Workspace::new(client, WindowSessionId(9), Some(snapshot), window, cx)
    });
    cx.run_until_parked();

    restored
        .read_with(&cx, |workspace, _| {
            assert_eq!(
                workspace.pane_split_ratio, 0.62,
                "the divider reopens where it was left"
            );
            assert_eq!(
                workspace.transfer_drawer.height,
                px(220.0),
                "the drawer reopens at the height it was left"
            );
        })
        .expect("restored window is open");
}

#[gpui_kit::test]
fn connect_form_prefills_from_ssh_config_entry(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
        let form = workspace
            .connect_form_ui
            .form
            .as_mut()
            .expect("connect form opens");
        form.ssh_config.loaded = true;
        form.ssh_config.entries = vec![macsftp_core::SshConfigHostEntry {
            alias: "prod-web".to_string(),
            host_name: "10.20.30.40".to_string(),
            port: 2222,
            username: Some("deploy".to_string()),
            identity_file: Some(LocalPath::new("/Users/tester/.ssh/id_prod")),
            identity_agent: None,
        }];
        form.ssh_config_picker_open = true;
        workspace.select_connect_ssh_config_host("prod-web", cx);
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("connect form remains open");
        assert_eq!(form.source_profile_id, None);
        assert!(!form.ssh_config_picker_open);
        assert_eq!(form.host.value(), "10.20.30.40");
        assert_eq!(form.port.value(), "2222");
        assert_eq!(form.username.value(), "deploy");
        assert_eq!(form.auth_method, AuthMethodKind::PrivateKey);
        assert_eq!(form.key_path.value(), "/Users/tester/.ssh/id_prod");
    });
}

#[gpui_kit::test]
fn connect_form_prefills_from_tailscale_node(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
        let form = workspace
            .connect_form_ui
            .form
            .as_mut()
            .expect("connect form opens");
        form.fields.username = macsftp_ui::InputState::with_value("alice".to_string());
        form.tailscale.loaded = true;
        form.tailscale.entries = vec![macsftp_core::TailscaleNode {
            host_name: "rex".to_string(),
            address: "rex.tail02c2b7.ts.net".to_string(),
        }];
        form.tailscale_picker_open = true;
        workspace.select_connect_tailscale_host("rex.tail02c2b7.ts.net", window, cx);
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("connect form remains open");
        assert_eq!(form.source_profile_id, None);
        assert!(!form.tailscale_picker_open);
        assert_eq!(form.host.value(), "rex.tail02c2b7.ts.net");
        assert_eq!(form.port.value(), "22");
        assert_eq!(form.username.value(), "alice");
        assert!(matches!(
            form.route,
            macsftp_core::ResolvedConnectionRoute::Direct
        ));
    });
}

#[gpui_kit::test]
fn tailscale_picker_reload_keeps_a_valid_selection(cx: &mut TestAppContext) {
    let node = |address: &str| macsftp_core::TailscaleNode {
        host_name: address.to_string(),
        address: address.to_string(),
    };
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
        let form = workspace
            .connect_form_ui
            .form
            .as_mut()
            .expect("connect form opens");
        let state = &mut form.tailscale;
        state.apply_load_result(Ok(vec![node("a"), node("b"), node("c")]));
        state.selected_index = 2;
        state.apply_load_result(Ok(vec![node("c"), node("d")]));
        assert_eq!(state.selected_index, 0, "selection follows the device");
        state.selected_index = 1;
        state.apply_load_result(Ok(vec![node("e")]));
        assert_eq!(
            state.selected_index, 0,
            "a vanished device resets selection"
        );
        workspace.toggle_connect_tailscale_picker(window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("enter enter");
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("connect form remains open");
        assert_eq!(form.host.value(), "e");
    });
}

#[gpui_kit::test]
fn settings_servers_label_tailscale_by_tailnet_membership(cx: &mut TestAppContext) {
    use crate::workspace::profiles::{profile_list_label, set_tailnet_hosts_loader};
    let (workspace, mut cx, _channels) = init_workspace(cx);
    set_tailnet_hosts_loader(Some(|| {
        let mut hosts = macsftp_core::TailnetHosts::default();
        hosts.insert("rex");
        Ok(hosts)
    }));
    let profile = |host: &str| {
        macsftp_core::ConnectionProfile::new(
            ProfileId(1),
            "Box",
            host,
            "alex",
            AuthMethod::KeyboardInteractive,
        )
    };
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.surface = WorkspaceSurface::Settings;
        workspace.set_settings_section(SettingsSection::Profiles, cx);
    });
    cx.run_until_parked();
    set_tailnet_hosts_loader(None);
    workspace.read_with(&cx, |workspace, _| {
        let tailnet = workspace.settings.tailnet.hosts.as_ref();
        assert!(
            tailnet.is_some(),
            "opening Servers loads tailnet membership"
        );
        assert!(profile_list_label(&profile("rex"), tailnet).ends_with("Tailscale"));
        assert!(profile_list_label(&profile("100.64.9.9"), tailnet).ends_with("SSH"));
    });

    set_tailnet_hosts_loader(Some(|| {
        Err(macsftp_core::TailscaleLoadError::CommandFailed)
    }));
    workspace.update(&mut cx, |workspace, cx| workspace.refresh_tailnet_hosts(cx));
    cx.run_until_parked();
    set_tailnet_hosts_loader(None);
    workspace.read_with(&cx, |workspace, _| {
        assert!(!workspace.settings.tailnet.loading);
        let tailnet = workspace.settings.tailnet.hosts.as_ref();
        assert!(
            tailnet.is_some_and(|hosts| hosts.contains("rex")),
            "a failed refresh keeps the last known tailnet"
        );
    });
}

#[gpui_kit::test]
fn tailscale_picker_ignores_a_load_from_a_closed_form(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let generation = |workspace: &Workspace| {
            workspace
                .connect_form_ui
                .form
                .as_ref()
                .expect("connect form opens")
                .tailscale
                .load_generation
        };
        workspace.open_connect_form(window, cx);
        workspace.load_connect_tailscale_nodes(cx);
        let stale = generation(workspace);
        workspace.close_connect_form(window, cx);
        workspace.open_connect_form(window, cx);
        workspace.load_connect_tailscale_nodes(cx);
        let current = generation(workspace);

        let nodes = vec![macsftp_core::TailscaleNode {
            host_name: "rex".to_string(),
            address: "rex.example.ts.net".to_string(),
        }];
        workspace.apply_connect_tailscale_result(current, Ok(nodes.clone()));
        workspace.apply_connect_tailscale_result(
            stale,
            Err(macsftp_core::TailscaleLoadError::CommandFailed),
        );
        let state = &workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("connect form remains open")
            .tailscale;
        assert_eq!(state.entries, nodes);
        assert!(state.error.is_none());
    });
}

#[gpui_kit::test]
fn tailscale_picker_is_top_overlay_and_escape_keeps_connect_form(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
        workspace.toggle_connect_tailscale_picker(window, cx);
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::ConnectTailscalePicker)
        );
    });

    workspace.update(&mut cx, |workspace, cx| {
        workspace.toggle_connect_ssh_config_picker(cx);
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("connect form remains open");
        assert!(!form.tailscale_picker_open);
        assert!(form.ssh_config_picker_open);
    });
    cx.run_until_parked();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.toggle_connect_tailscale_picker(window, cx);
    });
    let profile_trigger = cx
        .debug_bounds("profile-picker-trigger")
        .expect("profile picker trigger must render");
    cx.simulate_click(profile_trigger.center(), gpui_kit::Modifiers::default());
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("connect form remains open");
        assert!(!form.tailscale_picker_open);
        assert!(!form.ssh_config_picker_open);
        assert!(form.profile_picker_open);
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.toggle_connect_tailscale_picker(window, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(CancelActiveModal);
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::ConnectForm)
        );
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("escape closes the picker but keeps the Connect form");
        assert!(!form.tailscale_picker_open);
    });
}

#[gpui_kit::test]
fn tailscale_picker_keyboard_selects_node_without_submitting_connect(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
        let form = workspace
            .connect_form_ui
            .form
            .as_mut()
            .expect("connect form opens");
        form.tailscale.loaded = true;
        form.tailscale.entries = vec![
            macsftp_core::TailscaleNode {
                host_name: "rex".to_string(),
                address: "rex.tail02c2b7.ts.net".to_string(),
            },
            macsftp_core::TailscaleNode {
                host_name: "nas".to_string(),
                address: "100.2.2.2".to_string(),
            },
        ];
        workspace.toggle_connect_tailscale_picker(window, cx);
    });
    cx.run_until_parked();

    // Enter on the trigger focuses the list; Down moves to the second node;
    // Enter selects it rather than submitting the Connect form.
    cx.simulate_keystrokes("enter down enter");
    cx.run_until_parked();
    assert!(
        channels.command_rx.try_recv().is_err(),
        "keyboard selection must not submit Connect"
    );
    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("connect form remains open");
        assert!(!form.tailscale_picker_open);
        assert_eq!(form.host.value(), "100.2.2.2");
        assert_eq!(form.port.value(), "22");
    });

    // Enter while a regular field has focus must also not submit Connect
    // while the Tailscale picker is open.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.toggle_connect_tailscale_picker(window, cx);
        workspace.focus_connect_field(window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(
        channels.command_rx.try_recv().is_err(),
        "Enter must never submit Connect while the picker is open"
    );
    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("connect form remains open");
        assert!(form.tailscale_picker_open);
    });
}

#[gpui_kit::test]
fn tailscale_picker_restores_focus_when_stacked_overlay_closes(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
        workspace.toggle_connect_tailscale_picker(window, cx);
        workspace.palette.open = true;
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::CommandPalette)
        );
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.palette.open = false;
        workspace.restore_focus_after_modal(window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::ConnectForm)
        );
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("escape must reach the Connect form");
        assert!(!form.tailscale_picker_open);
    });
}

#[gpui_kit::test]
fn launcher_tailscale_action_opens_connect_picker(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    cx.update(|window, cx| {
        window.render_frame(cx);
        window.click("open-tailscale-right", cx);
    });
    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("Tailscale launcher action opens Connect form");
        assert!(form.tailscale_picker_open);
        assert!(form.tailscale.loading);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        let form = workspace
            .connect_form_ui
            .form
            .as_ref()
            .expect("Connect form remains open after loader finishes");
        assert!(!form.tailscale.loading);
    });
}

#[gpui_kit::test]
fn settings_imports_selected_ssh_config_hosts_via_save_request(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update(&mut cx, |workspace, cx| {
        workspace.surface = WorkspaceSurface::Settings;
        workspace.set_settings_section(SettingsSection::Profiles, cx);
        workspace.settings.ssh_config_import_open = true;
        workspace.settings.ssh_config.loaded = true;
        workspace.settings.ssh_config.entries = vec![
            macsftp_core::SshConfigHostEntry {
                alias: "bastion".to_string(),
                host_name: "bastion.example.com".to_string(),
                port: 22,
                username: Some("ops".to_string()),
                identity_file: None,
                identity_agent: Some(LocalPath::new("/tmp/agent.sock")),
            },
            macsftp_core::SshConfigHostEntry {
                alias: "db".to_string(),
                host_name: "db.internal".to_string(),
                port: 2202,
                username: Some("postgres".to_string()),
                identity_file: Some(LocalPath::new("/Users/tester/.ssh/id_db")),
                identity_agent: None,
            },
        ];
        workspace
            .settings
            .ssh_config_selected_aliases
            .insert("bastion".to_string());
        workspace
            .settings
            .ssh_config_selected_aliases
            .insert("db".to_string());
        workspace.import_selected_ssh_config_hosts(cx);
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, cx| {
        assert!(!workspace.settings.ssh_config_import_open);
        let profiles = cx.resources().profiles.profiles();
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[0].name, "bastion");
        assert_eq!(profiles[0].host, "bastion.example.com");
        assert_eq!(profiles[0].username, "ops");
        assert_eq!(
            profiles[0].auth,
            AuthMethod::SshAgent {
                socket_path: Some(LocalPath::new("/tmp/agent.sock")),
            }
        );
        assert_eq!(profiles[1].name, "db");
        assert_eq!(profiles[1].port, 2202);
        assert_eq!(
            profiles[1].auth,
            AuthMethod::PrivateKey {
                key_path: LocalPath::new("/Users/tester/.ssh/id_db"),
                has_passphrase: false,
                passphrase_ref: None,
            }
        );
    });
}

#[gpui_kit::test]
fn dismissing_top_modal_keeps_focus_on_next_queued_modal(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    let conflict_prompt = TransferConflictPrompt {
        request_id: ConflictRequestId(10),
        plan_id: TransferPlanId(1),
        transfer_id: TransferId(1),
        source: TransferEndpoint::Local(LocalPath::new("/tmp/a.txt")),
        destination: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
        source_size: Some(10),
        source_modified_at: None,
        destination_size: None,
        destination_modified_at: None,
    };
    let host_key_prompt = HostKeyPrompt {
        request_id: TrustRequestId(20),
        tab_id: DEFAULT_REMOTE_TAB_ID,
        session_id: SessionId(1),
        session_epoch: 1,
        host: "example.com".to_string(),
        port: 22,
        algorithm: "ssh-ed25519".to_string(),
        fingerprint_sha256: "SHA256:test".to_string(),
    };

    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.right_tab_mut().expect("right tab");
        tab.begin_connect(SessionId(1));
        workspace.present_transfer_conflict(conflict_prompt.clone(), window, cx);
        workspace.handle_window_event(WindowEvent::HostKeyUnknown(host_key_prompt), window, cx);
    });
    cx.run_until_parked();

    // HostKeyTrust sits above TransferConflict; dismissing it must keep focus
    // on modal_focus while TransferConflict remains queued.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.accept_host_key(TrustRequestId(20), window, cx);
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::TransferConflict)
        );
        assert!(
            workspace.modal_focus.is_focused(window),
            "focus must stay on modal_focus while TransferConflict is still queued"
        );
        assert!(!workspace.left_pane_focus.is_focused(window));
    });

    // Resolving the final modal returns focus to the active file pane.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.resolve_transfer_conflict(
            &conflict_prompt,
            ConflictDecision::Skip {
                apply_to_all: false,
            },
            window,
            cx,
        );
        assert_eq!(workspace.top_overlay(cx), None);
        assert!(
            workspace.left_pane_focus.is_focused(window),
            "focus must return to the active pane once all modals are dismissed"
        );
    });
}

#[gpui_kit::test]
fn background_tab_handshake_prompts_do_not_steal_focus_from_active_pane(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    // Put Right TabId(2) into Connecting, then open TabId(3) in Right so TabId(2) is in background.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace
            .state
            .find_tab_mut(DEFAULT_REMOTE_TAB_ID)
            .expect("right tab")
            .begin_connect(SessionId(1));
        workspace.open_new_tab_in(PaneSlot::Right, window, cx);
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });
    cx.run_until_parked();

    // Background tab receives HostKeyUnknown: must NOT steal focus from Left pane.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert_eq!(workspace.state.right.active_tab_id(), Some(TabId(3)));
        assert!(workspace.left_pane_focus.is_focused(window));

        workspace.handle_window_event(
            WindowEvent::HostKeyUnknown(HostKeyPrompt {
                request_id: TrustRequestId(30),
                tab_id: DEFAULT_REMOTE_TAB_ID,
                session_id: SessionId(1),
                session_epoch: 1,
                host: "bg.example.com".to_string(),
                port: 22,
                algorithm: "ssh-ed25519".to_string(),
                fingerprint_sha256: "SHA256:bg".to_string(),
            }),
            window,
            cx,
        );
        assert!(
            workspace.left_pane_focus.is_focused(window),
            "background HostKeyUnknown must not steal focus from active pane"
        );
        assert!(!workspace.modal_focus.is_focused(window));

        // Background tab receives KeyboardInteractivePrompt: must NOT steal focus either.
        workspace.handle_window_event(
            WindowEvent::KeyboardInteractivePrompt(KeyboardInteractivePrompt {
                request_id: KeyboardInteractiveRequestId(31),
                scope: RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1),
                name: "2FA".to_string(),
                instruction: "Enter code".to_string(),
                prompts: vec![KeyboardInteractivePromptField {
                    prompt: "Code:".to_string(),
                    echo: false,
                }],
            }),
            window,
            cx,
        );
        assert!(
            workspace.left_pane_focus.is_focused(window),
            "background KeyboardInteractivePrompt must not steal focus from active pane"
        );
        assert!(!workspace.modal_focus.is_focused(window));
    });
}

#[gpui_kit::test]
fn accept_and_reject_host_key_update_prompt_tab_not_active_tab(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    let (tab_a, tab_b) = workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab_a = workspace.right_tab().expect("right tab").id;
        workspace
            .state
            .find_tab_mut(tab_a)
            .expect("tab a")
            .begin_connect(SessionId(1));
        workspace.open_new_tab_in(PaneSlot::Right, window, cx);
        let tab_b = workspace.right_tab().expect("second right tab").id;
        workspace
            .state
            .find_tab_mut(tab_b)
            .expect("tab b")
            .begin_connect(SessionId(2));
        workspace.handle_window_event(
            WindowEvent::HostKeyUnknown(HostKeyPrompt {
                request_id: TrustRequestId(40),
                tab_id: tab_a,
                session_id: SessionId(1),
                session_epoch: 1,
                host: "one.example.com".to_string(),
                port: 22,
                algorithm: "ssh-ed25519".to_string(),
                fingerprint_sha256: "SHA256:one".to_string(),
            }),
            window,
            cx,
        );
        workspace.handle_window_event(
            WindowEvent::HostKeyUnknown(HostKeyPrompt {
                request_id: TrustRequestId(41),
                tab_id: tab_b,
                session_id: SessionId(2),
                session_epoch: 1,
                host: "two.example.com".to_string(),
                port: 22,
                algorithm: "ssh-ed25519".to_string(),
                fingerprint_sha256: "SHA256:two".to_string(),
            }),
            window,
            cx,
        );
        (tab_a, tab_b)
    });

    // tab_b is active, but accepting TrustRequestId(40) must update tab_a.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert_eq!(workspace.state.right.active_tab_id(), Some(tab_b));
        workspace.accept_host_key(TrustRequestId(40), window, cx);
        assert!(matches!(
            workspace
                .state
                .find_tab(tab_a)
                .expect("tab a")
                .remote()
                .expect("remote")
                .connection,
            ConnectionState::Connecting {
                session_id: SessionId(1),
                session_epoch: 1
            }
        ));
        assert!(matches!(
            workspace
                .state
                .find_tab(tab_b)
                .expect("tab b")
                .remote()
                .expect("remote")
                .connection,
            ConnectionState::AwaitingHostKey {
                request_id: TrustRequestId(41),
                ..
            }
        ));
    });

    // Now put tab_a back into AwaitingHostKey with TrustRequestId(42) and
    // reject it while tab_b is still active.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::HostKeyUnknown(HostKeyPrompt {
                request_id: TrustRequestId(42),
                tab_id: tab_a,
                session_id: SessionId(1),
                session_epoch: 1,
                host: "one.example.com".to_string(),
                port: 22,
                algorithm: "ssh-ed25519".to_string(),
                fingerprint_sha256: "SHA256:one".to_string(),
            }),
            window,
            cx,
        );
        workspace.reject_host_key(TrustRequestId(42), window, cx);
        assert!(matches!(
            workspace
                .state
                .find_tab(tab_a)
                .expect("tab a")
                .remote()
                .expect("remote")
                .connection,
            ConnectionState::Disconnected {
                reason: DisconnectReason::UserRequested
            }
        ));
        assert!(
            matches!(
                workspace
                    .state
                    .find_tab(tab_b)
                    .expect("tab b")
                    .remote()
                    .expect("remote")
                    .connection,
                ConnectionState::AwaitingHostKey {
                    request_id: TrustRequestId(41),
                    ..
                }
            ),
            "rejecting Tab A's host key must not disconnect active Tab B"
        );
    });
}

#[gpui_kit::test]
fn edit_conflict_is_top_overlay_blocks_pane_input_and_escape_returns_to_editing(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    let id = register_conflict_session(
        &workspace,
        &mut cx,
        RemotePath::new("/home/tester/conflict.txt"),
        LocalPath::new("/tmp/edits/1/conflict.txt"),
    );
    cx.run_until_parked();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::EditConflict)
        );
        assert!(crate::workspace::modals::OverlayKind::EditConflict.blocks_pane_input());
        assert!(!workspace.can_switch_surface(cx));
        window.focus(&workspace.modal_focus, cx);
    });

    // Keyboard tab/pane actions must not penetrate EditConflict.
    cx.dispatch_action(NewTab);
    cx.dispatch_action(crate::app_actions::FocusRightPane);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.left.tabs().len(), 1);
        assert_eq!(workspace.state.focused_slot, PaneSlot::Left);
    });

    // Escape routes through CancelActiveModal -> ConflictChoice::Later -> Editing.
    cx.simulate_keystrokes("escape");
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(workspace.top_overlay(cx), None);
        assert_eq!(
            cx.resources()
                .edit_sessions
                .session(id)
                .map(|session| session.phase.clone()),
            Some(EditPhase::Editing)
        );
    });
}

#[gpui_kit::test]
fn overlays_bind_to_target_tab_id_and_abort_safely_when_closed(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();

    // Open a second Local tab in Left (`TabId(3)`) so TabId(1) remains alive when it closes.
    let second_left = workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_new_tab_in(PaneSlot::Left, window, cx);
        let tab_id = workspace.left_tab().expect("new left tab").id;
        let path = workspace.default_local_path.clone();
        workspace.switch_tab_to_local(tab_id, path, window, cx);
        tab_id
    });
    while channels.command_rx.try_recv().is_ok() {}

    // 1. ConnectForm captures target_tab_id and aborts if its target tab is gone.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
        let form = workspace
            .connect_form_ui
            .form
            .as_mut()
            .expect("connect form opens");
        assert_eq!(form.target_tab_id, Some(second_left));
        form.host.set_value("example.com");
        form.username.set_value("alice");
        form.password.set_value("secret");
        // Simulate a stale target tab (closed without clearing) to assert the submit guard.
        form.target_tab_id = Some(TabId(999));
        workspace.submit_connect_form(window, cx);
        assert!(workspace.connect_form_ui.form.is_none());
        assert_eq!(
            workspace
                .status_message
                .as_deref()
                .map(|msg| msg.to_string()),
            Some("The target tab was closed.".to_string())
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "stale ConnectForm must not send ConnectTab for another tab"
    );

    // 2. GoToPath captures target_tab_id and aborts safely if its target tab is gone.
    let tab1_local_before = workspace.read_with(&cx, |workspace, _| {
        workspace
            .state
            .find_tab(TabId(1))
            .expect("tab 1")
            .local()
            .expect("local")
            .path
            .clone()
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_go_to_path(window, cx);
        assert_eq!(workspace.go_to_path.target_tab_id, Some(second_left));
        workspace.go_to_path.input.set_value("/tmp");
        workspace.go_to_path.target_tab_id = Some(TabId(999));
        workspace.submit_go_to_path(window, cx);
        assert!(!workspace.go_to_path.open);
        assert_eq!(
            workspace
                .state
                .find_tab(TabId(1))
                .expect("tab 1")
                .local()
                .expect("local")
                .path,
            tab1_local_before,
            "stale GoToPath must not navigate another tab"
        );
    });

    // 3. InlineEdit captures target_tab_id and aborts safely if its target tab is gone.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.begin_new_folder(window, cx);
        let edit = workspace
            .modal_inputs
            .inline_edit
            .as_mut()
            .expect("inline edit opens");
        assert_eq!(edit.target_tab_id, second_left);
        edit.target_tab_id = TabId(999);
        workspace.submit_inline_edit(window, cx);
        assert!(workspace.modal_inputs.inline_edit.is_none());
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "stale InlineEdit must not dispatch filesystem operations"
    );

    // 4. close_tab_by_id clears overlays bound to the closed tab automatically.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
        workspace.go_to_path.open = true;
        workspace.go_to_path.target_tab_id = Some(second_left);
        workspace.modal_inputs.inline_edit = Some(crate::workspace::file_ops::InlineEditState {
            target_tab_id: second_left,
            slot: PaneSlot::Left,
            kind: crate::workspace::file_ops::InlineEditKind::NewFolder {
                parent: macsftp_core::FsPath::Local(LocalPath::new("/tmp")),
            },
            input: InputState::with_value("folder"),
            error: None,
        });
        workspace.modal_inputs.delete_confirm =
            Some(crate::workspace::file_ops::DeleteConfirmState {
                scope: macsftp_core::FsScope::Local {
                    tab_id: second_left,
                    read_epoch: 0,
                },
                entries: vec![],
                dont_ask_again: false,
            });
        workspace.close_tab_by_id(second_left, window, cx);
        assert!(workspace.connect_form_ui.form.is_none());
        assert!(!workspace.go_to_path.open);
        assert!(workspace.modal_inputs.inline_edit.is_none());
        assert!(workspace.modal_inputs.delete_confirm.is_none());
    });
}

#[gpui_kit::test]
fn blocking_modal_guards_workspace_tab_and_pane_keyboard_actions(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    let remote_tab_id = workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.right_tab_mut().expect("right tab");
        let tab_id = tab.id;
        tab.begin_connect(SessionId(1));
        workspace.handle_window_event(
            WindowEvent::HostKeyUnknown(HostKeyPrompt {
                request_id: TrustRequestId(55),
                tab_id,
                session_id: SessionId(1),
                session_epoch: 1,
                host: "guard.example.com".to_string(),
                port: 22,
                algorithm: "ssh-ed25519".to_string(),
                fingerprint_sha256: "SHA256:guard".to_string(),
            }),
            window,
            cx,
        );
        tab_id
    });
    cx.run_until_parked();

    // Keyboard actions must be blocked while HostKeyTrust is active.
    cx.dispatch_action(NewTab);
    cx.dispatch_action(CloseTab);
    cx.dispatch_action(crate::app_actions::FocusRightPane);
    cx.dispatch_action(crate::app_actions::TabSwitcherNext);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.state.left.tabs().len(),
            1,
            "NewTab and CloseTab must not fire while a blocking modal is open"
        );
        assert_eq!(
            workspace.state.focused_slot,
            PaneSlot::Left,
            "FocusRightPane must not steal focus while a blocking modal is open"
        );
        assert!(
            !workspace.tab_switcher.open,
            "TabSwitcherNext must not open while a blocking modal is open"
        );
    });

    // Programmatic close_tab_by_id closes the remote tab, replaces it with a
    // fresh Empty tab, and drains its modal.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.close_tab_by_id(remote_tab_id, window, cx);
        assert_eq!(workspace.state.right.tabs().len(), 1);
        assert_ne!(
            workspace.right_tab().expect("replacement").id,
            remote_tab_id
        );
        assert!(workspace.state.modals.active.is_empty());
    });
}

// ── ADR-0007 dual-pane decoupled tabs & position-independent sessions ─────────

#[gpui_kit::test]
fn remote_left_local_right_bidirectional_transfers_and_smart_shortcuts(cx: &mut TestAppContext) {
    use crate::app_actions::{CopyFiles, DownloadSelection, PasteFiles, UploadSelection};

    let (workspace, mut cx, channels) = init_workspace(cx);
    let (fixture, local_dir) = temp_local_fixture("swapped-transfers");
    std::fs::write(fixture.join("upload.txt"), b"local-data").expect("write upload fixture");

    // Put Remote on Left (`TabId(1)`) and Local on Right (`TabId(2)`).
    let (left_remote_id, right_local_id) = workspace.update_in(&mut cx, |workspace, window, cx| {
        let left_id = workspace.left_tab().expect("left tab").id;
        let right_id = workspace.right_tab().expect("right tab").id;
        workspace.connect_tab_with(left_id, test_settings(), None, window, cx);
        workspace.switch_tab_to_local(right_id, local_dir.clone(), window, cx);
        (left_id, right_id)
    });
    cx.run_until_parked();
    cx.run_until_parked();
    while channels.command_rx.try_recv().is_ok() {}

    let scope = RemoteEventScope::new(left_remote_id, SessionId(1), 1);
    let remote_file = RemotePath::new("/home/tester/server.txt");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope.clone(),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
        workspace.handle_window_event(
            WindowEvent::RemoteDirLoaded(RemoteScoped::new(
                scope,
                RemoteDirSnapshot {
                    path: RemotePath::new(TEST_REMOTE_ROOT),
                    entries: vec![RemoteEntry {
                        name: "server.txt".to_string(),
                        path: remote_file.clone(),
                        kind: FileKind::File,
                        size: Some(42),
                        permissions: Some(0o644),
                        modified_at: None,
                        link_target: None,
                    }],
                },
            )),
            window,
            cx,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}

    // 1. Unified transfer from Left (Remote) -> Right (Local) downloads.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert!(workspace.can_transfer_between_active_panes());
        workspace.select_index(PaneSlot::Left, 0, cx);
        workspace.transfer_selection_to_opposite_pane(PaneSlot::Left, cx);
    });
    match channels
        .command_rx
        .try_recv()
        .expect("Left(Remote)->Right(Local) must start download")
    {
        AppCommand::StartTransfer(cmd) => {
            assert_eq!(cmd.tab_id, left_remote_id);
            assert_eq!(cmd.direction, TransferDirection::Download);
            assert_eq!(
                cmd.sources,
                vec![TransferEndpoint::Remote(remote_file.clone())]
            );
            assert_eq!(
                cmd.destination,
                TransferEndpoint::Local(local_dir.join("server.txt"))
            );
        }
        other => panic!("expected download StartTransfer, got {other:?}"),
    }

    // 2. Unified transfer from Right (Local) -> Left (Remote) uploads.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.select_index(PaneSlot::Right, 0, cx);
        workspace.transfer_selection_to_opposite_pane(PaneSlot::Right, cx);
    });
    match channels
        .command_rx
        .try_recv()
        .expect("Right(Local)->Left(Remote) must start upload")
    {
        AppCommand::StartTransfer(cmd) => {
            assert_eq!(cmd.tab_id, left_remote_id);
            assert_eq!(cmd.direction, TransferDirection::Upload);
            assert_eq!(
                cmd.destination,
                TransferEndpoint::Remote(RemotePath::new("/home/tester/upload.txt"))
            );
        }
        other => panic!("expected upload StartTransfer, got {other:?}"),
    }

    // 3. Smart shortcuts ⌘U / ⌘D resolve swapped Remote-Left / Local-Right automatically.
    cx.dispatch_action(UploadSelection);
    assert!(
        matches!(
            channels.command_rx.try_recv(),
            Ok(AppCommand::StartTransfer(cmd)) if cmd.direction == TransferDirection::Upload && cmd.tab_id == left_remote_id
        ),
        "⌘U must upload from Right(Local) to Left(Remote)"
    );
    cx.dispatch_action(DownloadSelection);
    assert!(
        matches!(
            channels.command_rx.try_recv(),
            Ok(AppCommand::StartTransfer(cmd)) if cmd.direction == TransferDirection::Download && cmd.tab_id == left_remote_id
        ),
        "⌘D must download from Left(Remote) to Right(Local)"
    );

    // 4. CopyFiles in Left(Remote) + PasteFiles in Right(Local) downloads; reverse uploads.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });
    cx.dispatch_action(CopyFiles);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert_eq!(
            workspace.file_clipboard.source_tab_id(),
            Some(left_remote_id)
        );
        assert!(workspace.can_paste_into_slot(PaneSlot::Right));
        workspace.focus_pane(PaneSlot::Right, window, cx);
    });
    cx.dispatch_action(PasteFiles);
    assert!(matches!(
        channels.command_rx.try_recv(),
        Ok(AppCommand::StartTransfer(cmd)) if cmd.direction == TransferDirection::Download
    ));

    cx.dispatch_action(CopyFiles);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert_eq!(
            workspace.file_clipboard.source_tab_id(),
            Some(right_local_id)
        );
        assert!(workspace.can_paste_into_slot(PaneSlot::Left));
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });
    cx.dispatch_action(PasteFiles);
    assert!(matches!(
        channels.command_rx.try_recv(),
        Ok(AppCommand::StartTransfer(cmd)) if cmd.direction == TransferDirection::Upload
    ));

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn same_endpoint_combinations_disable_transfer_and_show_status_guidance(cx: &mut TestAppContext) {
    use crate::app_actions::{CopyFiles, DownloadSelection, PasteFiles, UploadSelection};

    let (workspace, mut cx, channels) = init_workspace(cx);
    let (fixture_a, dir_a) = temp_local_fixture("same-local-a");
    let (fixture_b, dir_b) = temp_local_fixture("same-local-b");
    std::fs::write(fixture_a.join("a.txt"), b"a").expect("file a");
    std::fs::write(fixture_b.join("b.txt"), b"b").expect("file b");

    // 1. Local ↔ Local: TransferSelection & Copy/Paste initiate LocalCopy,
    // while ⌘U (UploadSelection) / ⌘D (DownloadSelection) stay scoped to Local ↔ Remote.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        set_left_local_path(workspace, dir_a.clone(), window, cx);
        let right_id = workspace.right_tab().expect("right tab").id;
        workspace.switch_tab_to_local(right_id, dir_b.clone(), window, cx);
    });
    cx.run_until_parked();
    cx.run_until_parked();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert!(
            workspace.can_transfer_between_active_panes(),
            "Local ↔ Local must enable cross-pane copy"
        );
        workspace.select_index(PaneSlot::Left, 0, cx);
        workspace.transfer_selection_to_opposite_pane(PaneSlot::Left, cx);
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });
    assert!(
        matches!(
            channels.command_rx.try_recv(),
            Ok(AppCommand::StartTransfer(cmd))
                if cmd.direction == TransferDirection::LocalCopy
                    && cmd.remote_connection_key.is_none()
        ),
        "TransferSelection between two Local panes must emit LocalCopy"
    );

    // ⌘U / ⌘D must NOT hijack Local ↔ Local copies.
    cx.dispatch_action(UploadSelection);
    cx.dispatch_action(DownloadSelection);
    assert!(
        channels.command_rx.try_recv().is_err(),
        "⌘U/⌘D must remain scoped to Local ↔ Remote pairs"
    );

    // ⌘C in Left(Local) + ⌘V in Right(Local) starts a LocalCopy.
    cx.dispatch_action(CopyFiles);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert!(workspace.can_paste_into_slot(PaneSlot::Right));
        workspace.focus_pane(PaneSlot::Right, window, cx);
    });
    cx.dispatch_action(PasteFiles);
    assert!(
        matches!(
            channels.command_rx.try_recv(),
            Ok(AppCommand::StartTransfer(cmd)) if cmd.direction == TransferDirection::LocalCopy
        ),
        "Copy + Paste across two Local panes must emit LocalCopy"
    );

    // 2. Remote ↔ Remote: disconnected disables transfer; connected enables
    //    TransferSelection & Copy/Paste while ⌘U/⌘D stay scoped to Local ↔ Remote.
    let (left_id, right_id) = workspace.update_in(&mut cx, |workspace, window, cx| {
        let left_id = workspace.left_tab().expect("left").id;
        let right_id = workspace.right_tab().expect("right").id;
        workspace.connect_tab_with(left_id, test_settings(), None, window, cx);
        workspace.connect_tab_with(right_id, test_settings(), None, window, cx);
        (left_id, right_id)
    });
    while channels.command_rx.try_recv().is_ok() {}
    // Only Left connected, Right still Connecting -> transfer must stay disabled.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                RemoteEventScope::new(left_id, SessionId(1), 1),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
        assert!(!workspace.can_transfer_between_active_panes());
        workspace.transfer_selection_to_opposite_pane(PaneSlot::Left, cx);
        assert!(
            workspace
                .status_message_for_test()
                .unwrap_or_default()
                .contains("Connect both servers before transferring.")
        );
    });
    while channels.command_rx.try_recv().is_ok() {}

    // Now connect Right as well -> Remote ↔ Remote becomes transferable via
    // TransferSelection & Copy/Paste, while ⌘U/⌘D remain strictly Local ↔ Remote.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                RemoteEventScope::new(right_id, SessionId(2), 1),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
        workspace.handle_window_event(
            WindowEvent::RemoteDirLoaded(RemoteScoped::new(
                RemoteEventScope::new(left_id, SessionId(1), 1),
                RemoteDirSnapshot {
                    path: RemotePath::new(TEST_REMOTE_ROOT),
                    entries: vec![RemoteEntry {
                        name: "remote.bin".to_string(),
                        path: RemotePath::new(format!("{TEST_REMOTE_ROOT}/remote.bin")),
                        kind: FileKind::File,
                        size: Some(128),
                        modified_at: None,
                        permissions: None,
                        link_target: None,
                    }],
                },
            )),
            window,
            cx,
        );
        workspace.select_index(PaneSlot::Left, 0, cx);
        workspace.focus_pane(PaneSlot::Left, window, cx);
        assert!(workspace.can_transfer_between_active_panes());
    });
    while channels.command_rx.try_recv().is_ok() {}

    cx.dispatch_action(crate::app_actions::TransferSelection);
    assert!(
        matches!(
            channels.command_rx.try_recv(),
            Ok(AppCommand::StartTransfer(cmd))
                if cmd.direction == TransferDirection::RemoteTransfer
                    && cmd.tab_id == left_id
                    && cmd.destination_remote.as_ref().is_some_and(|dst| dst.tab_id == right_id)
        ),
        "TransferSelection between two connected Remote panes must emit RemoteTransfer"
    );

    cx.dispatch_action(UploadSelection);
    cx.dispatch_action(DownloadSelection);
    assert!(
        channels.command_rx.try_recv().is_err(),
        "⌘U/⌘D must remain scoped to Local ↔ Remote pairs"
    );

    cx.dispatch_action(CopyFiles);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert!(workspace.can_paste_into_slot(PaneSlot::Right));
        workspace.focus_pane(PaneSlot::Right, window, cx);
    });
    cx.dispatch_action(PasteFiles);
    assert!(
        matches!(
            channels.command_rx.try_recv(),
            Ok(AppCommand::StartTransfer(cmd)) if cmd.direction == TransferDirection::RemoteTransfer
        ),
        "Copy + Paste across two connected Remote panes must emit RemoteTransfer"
    );

    let _ = std::fs::remove_dir_all(&fixture_a);
    let _ = std::fs::remove_dir_all(&fixture_b);
}

#[gpui_kit::test]
fn move_tab_to_opposite_pane_and_swap_active_tabs_preserve_live_session(cx: &mut TestAppContext) {
    use crate::app_actions::{MoveTabToOppositePane, SwapActiveTabs};

    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    // Customize Right remote tab's sort & show_hidden before moving.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let right = workspace.right_tab_mut().expect("right remote tab");
        right.sort.field = FileSortField::Size;
        right.sort.direction = SortDirection::Descending;
        right.show_hidden = true;
        workspace.focus_pane(PaneSlot::Right, window, cx);
    });

    // Move sole Right tab (`TabId(2)`) to Left.
    cx.dispatch_action(MoveTabToOppositePane);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.focused_slot, PaneSlot::Left);
        let moved = workspace
            .left_tab()
            .expect("moved tab is now active on Left");
        assert_eq!(moved.id, DEFAULT_REMOTE_TAB_ID);
        assert_eq!(moved.session_epoch, 1);
        assert!(matches!(
            moved.remote().expect("still remote").connection,
            ConnectionState::Connected { .. }
        ));
        assert_eq!(moved.sort.field, FileSortField::Size);
        assert_eq!(moved.sort.direction, SortDirection::Descending);
        assert!(moved.show_hidden);

        // Vacated Right pane gets a fresh Empty tab with a brand-new TabId.
        let replacement = workspace
            .right_tab()
            .expect("vacated pane must stay non-empty");
        assert_ne!(replacement.id, DEFAULT_REMOTE_TAB_ID);
        assert!(matches!(replacement.target, PaneTarget::Empty));
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "moving a connected tab across panes must not send DisconnectTab or CloseTab"
    );

    // Swap active tabs: connected remote tab returns to Right, Empty moves to Left.
    cx.dispatch_action(SwapActiveTabs);
    workspace.read_with(&cx, |workspace, _| {
        let right = workspace.right_tab().expect("right tab after swap");
        assert_eq!(right.id, DEFAULT_REMOTE_TAB_ID);
        assert_eq!(right.session_epoch, 1);
        assert!(matches!(
            right.remote().expect("still remote").connection,
            ConnectionState::Connected { .. }
        ));
        assert!(matches!(
            workspace.left_tab().expect("left tab after swap").target,
            PaneTarget::Empty
        ));
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "swapping active tabs must preserve the live session without reconnecting"
    );
}

#[gpui_kit::test]
fn per_tab_sort_and_hidden_files_are_independent_and_inherit_config_defaults(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, dir) = temp_local_fixture("per-tab-defaults");

    // Global config default is respected when a new tab becomes Local.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        cx.resources_mut()
            .config
            .set_show_local_hidden_files(true)
            .expect("set global default");
        let right_id = workspace.right_tab().expect("right tab").id;
        workspace.switch_tab_to_local(right_id, dir.clone(), window, cx);
    });
    cx.run_until_parked();

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert!(
            !workspace.left_tab().expect("left").show_hidden,
            "existing left tab keeps its own show_hidden"
        );
        assert!(
            workspace.right_tab().expect("right").show_hidden,
            "newly switched local tab inherits config.show_local_hidden_files"
        );

        // Toggling Right does NOT mutate Left or global config.json.
        workspace.toggle_hidden_files_for(PaneSlot::Right, cx);
        assert!(!workspace.right_tab().expect("right").show_hidden);
        assert!(
            cx.resources().config.config().show_local_hidden_files,
            "per-tab toggle must not overwrite config.json"
        );

        // Sorting Left leaves Right's sort untouched.
        workspace.set_sort_for(
            PaneSlot::Left,
            FileSortField::Size,
            SortDirection::Descending,
            cx,
        );
        assert_eq!(
            workspace.left_tab().expect("left").sort.field,
            FileSortField::Size
        );
        assert_eq!(
            workspace.left_tab().expect("left").sort.direction,
            SortDirection::Descending
        );
        assert_eq!(
            workspace.right_tab().expect("right").sort.field,
            FileSortField::Name
        );
        assert_eq!(
            workspace.right_tab().expect("right").sort.direction,
            SortDirection::Ascending
        );
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn dual_empty_tabs_scroll_independently_and_launch_local_files_in_place(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        for index in 0..6 {
            cx.resources_mut()
                .recents
                .upsert(macsftp_storage::RecentEntryInput {
                    host: format!("dual-empty-{index}.example.com"),
                    port: 22,
                    username: "operator".into(),
                    profile_id: None,
                    display_name: None,
                    last_remote_path: None,
                    last_connected_at: index,
                })
                .expect("seed recent");
        }
        let left_id = workspace.left_tab().expect("left").id;
        workspace.switch_tab_to_empty(left_id, window, cx);
    });
    cx.simulate_resize(size(px(720.0), px(480.0)));
    cx.run_until_parked();

    let left_viewport = cx
        .debug_bounds("left-list-container-viewport")
        .expect("left empty viewport");
    let right_viewport = cx
        .debug_bounds("right-list-container-viewport")
        .expect("right empty viewport");
    assert!(cx.debug_bounds("pane-empty-card-left").is_some());
    assert!(cx.debug_bounds("pane-empty-card-right").is_some());
    assert!(cx.debug_bounds("connect-remote-left").is_some());
    assert!(cx.debug_bounds("connect-remote-right").is_some());
    assert!(left_viewport.right() <= right_viewport.left());

    // Scroll only Left; Right's empty_scroll stays at 0.
    cx.simulate_event(ScrollEvent {
        position: left_viewport.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        ..Default::default()
    });
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.left.empty_scroll.offset().y < px(0.0));
        assert_eq!(workspace.right.empty_scroll.offset().y, px(0.0));
        assert_eq!(workspace.window_title(), crate::APP_NAME);
    });

    // Switch Left Empty tab to Local Files in place.
    let (fixture, local_dir) = temp_local_fixture("empty-to-local");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let left_id = workspace.left_tab().expect("left").id;
        workspace.switch_tab_to_local(left_id, local_dir.clone(), window, cx);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace
                .left_tab()
                .expect("left")
                .local()
                .expect("local")
                .path,
            Some(local_dir)
        );
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn same_directory_local_mutation_syncs_sibling_tabs_and_remote_dir_loaded_fans_out(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let (fixture, shared_dir) = temp_local_fixture("same-dir-sync");

    // 1. Two Local tabs showing the same folder: creating a folder in Left reloads Right too.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        set_left_local_path(workspace, shared_dir.clone(), window, cx);
        let right_id = workspace.right_tab().expect("right").id;
        workspace.switch_tab_to_local(right_id, shared_dir.clone(), window, cx);
    });
    cx.run_until_parked();
    cx.run_until_parked();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Left, window, cx);
        workspace.begin_new_folder(window, cx);
        if let Some(edit) = &mut workspace.modal_inputs.inline_edit {
            edit.input.set_value("SyncedFolder");
        }
        workspace.submit_inline_edit(window, cx);
    });
    cx.run_until_parked();
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace
                .left_tab()
                .expect("left")
                .local()
                .expect("local")
                .entries
                .iter()
                .any(|entry| entry.name == "SyncedFolder"),
            "left tab must list SyncedFolder"
        );
        assert!(
            workspace
                .right_tab()
                .expect("right")
                .local()
                .expect("local")
                .entries
                .iter()
                .any(|entry| entry.name == "SyncedFolder"),
            "sibling local tab showing same folder must also reload SyncedFolder"
        );
    });

    // 2. Two Remote tabs on the same (ConnectionKey, path) with different sorts:
    // RemoteDirLoaded on Left fans out to Right with Right's own sort + selection pruning.
    let shared_key = test_connection_key(SessionId(55));
    let shared_remote = RemotePath::new("/srv/shared");
    let (left_id, right_id) = workspace.update_in(&mut cx, |workspace, _window, _cx| {
        let left = workspace.left_tab_mut().expect("left");
        let left_id = left.id;
        left.switch_to_remote("srv", false);
        left.session_epoch = 1;
        left.sort.field = FileSortField::Name;
        left.sort.direction = SortDirection::Ascending;
        let left_remote = left.remote_mut().expect("left remote");
        left_remote.connection = ConnectionState::Connected {
            session_id: SessionId(1),
            session_epoch: 1,
            connected_at: Timestamp::from_secs_since_epoch(1),
        };
        left_remote.connection_key = Some(Box::new(shared_key.clone()));
        left_remote.pane.path = Some(shared_remote.clone());

        let right = workspace.right_tab_mut().expect("right");
        let right_id = right.id;
        right.switch_to_remote("srv", false);
        right.session_epoch = 1;
        right.sort.field = FileSortField::Size;
        right.sort.direction = SortDirection::Descending;
        right.selection.selected_paths = vec![
            EntryPath::Remote(RemotePath::new("/srv/shared/a-small.txt")),
            EntryPath::Remote(RemotePath::new("/srv/shared/deleted.txt")),
        ];
        let right_remote = right.remote_mut().expect("right remote");
        right_remote.connection = ConnectionState::Connected {
            session_id: SessionId(2),
            session_epoch: 1,
            connected_at: Timestamp::from_secs_since_epoch(1),
        };
        right_remote.connection_key = Some(Box::new(shared_key.clone()));
        right_remote.pane.path = Some(shared_remote.clone());
        (left_id, right_id)
    });
    while channels.command_rx.try_recv().is_ok() {}

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteDirLoaded(RemoteScoped::new(
                RemoteEventScope::new(left_id, SessionId(1), 1),
                RemoteDirSnapshot {
                    path: shared_remote.clone(),
                    entries: vec![
                        RemoteEntry {
                            name: "a-small.txt".into(),
                            path: RemotePath::new("/srv/shared/a-small.txt"),
                            kind: FileKind::File,
                            size: Some(10),
                            permissions: Some(0o644),
                            modified_at: None,
                            link_target: None,
                        },
                        RemoteEntry {
                            name: "z-big.txt".into(),
                            path: RemotePath::new("/srv/shared/z-big.txt"),
                            kind: FileKind::File,
                            size: Some(9_000),
                            permissions: Some(0o644),
                            modified_at: None,
                            link_target: None,
                        },
                    ],
                },
            )),
            window,
            cx,
        );
    });

    assert!(
        channels.command_rx.try_recv().is_err(),
        "sibling fan-out must reuse cloned entries without extra SFTP RTT"
    );
    workspace.read_with(&cx, |workspace, _| {
        let left_names: Vec<&str> = workspace
            .state
            .find_tab(left_id)
            .expect("left")
            .remote()
            .expect("remote")
            .pane
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        let right_tab = workspace.state.find_tab(right_id).expect("right");
        let right_names: Vec<&str> = right_tab
            .remote()
            .expect("remote")
            .pane
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            left_names,
            vec!["a-small.txt", "z-big.txt"],
            "left tab keeps Name Ascending order"
        );
        assert_eq!(
            right_names,
            vec!["z-big.txt", "a-small.txt"],
            "right tab must receive fanned-out entries re-sorted by its own Size Descending order"
        );
        assert_eq!(
            right_tab.selection.selected_paths,
            vec![EntryPath::Remote(RemotePath::new(
                "/srv/shared/a-small.txt"
            ))],
            "disappeared entries must be pruned from sibling selection"
        );
    });

    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn dual_pane_concurrent_modals_prioritize_focused_slot_and_surface_opposite_pane(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (left_id, right_id) = workspace.update_in(&mut cx, |workspace, window, cx| {
        let left_id = workspace.left_tab().expect("left").id;
        let right_id = workspace.right_tab().expect("right").id;
        workspace
            .left_tab_mut()
            .expect("left")
            .begin_connect(SessionId(1));
        workspace
            .right_tab_mut()
            .expect("right")
            .begin_connect(SessionId(2));
        workspace.handle_window_event(
            WindowEvent::HostKeyUnknown(HostKeyPrompt {
                request_id: TrustRequestId(101),
                tab_id: left_id,
                session_id: SessionId(1),
                session_epoch: 1,
                host: "left.example.com".into(),
                port: 22,
                algorithm: "ssh-ed25519".into(),
                fingerprint_sha256: "SHA256:left".into(),
            }),
            window,
            cx,
        );
        workspace.handle_window_event(
            WindowEvent::HostKeyUnknown(HostKeyPrompt {
                request_id: TrustRequestId(102),
                tab_id: right_id,
                session_id: SessionId(2),
                session_epoch: 1,
                host: "right.example.com".into(),
                port: 22,
                algorithm: "ssh-ed25519".into(),
                fingerprint_sha256: "SHA256:right".into(),
            }),
            window,
            cx,
        );
        (left_id, right_id)
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.state.focused_slot = PaneSlot::Left;
        assert_eq!(
            workspace
                .active_host_key_prompt()
                .map(|p| (p.request_id, p.tab_id)),
            Some((TrustRequestId(101), left_id)),
            "focused Left pane's prompt wins over Right pane's prompt"
        );

        workspace.state.focused_slot = PaneSlot::Right;
        assert_eq!(
            workspace
                .active_host_key_prompt()
                .map(|p| (p.request_id, p.tab_id)),
            Some((TrustRequestId(102), right_id)),
            "focused Right pane's prompt wins when Right is focused"
        );

        // Dismissing Right's prompt surfaces Left's prompt even while Right stays focused.
        workspace.accept_host_key(TrustRequestId(102), window, cx);
        assert_eq!(
            workspace
                .active_host_key_prompt()
                .map(|p| (p.request_id, p.tab_id)),
            Some((TrustRequestId(101), left_id)),
            "opposite pane's pending modal surfaces once focused pane has none"
        );
        assert!(
            workspace.modal_focus.is_focused(window),
            "focus must stay on modal_focus while opposite pane's modal remains"
        );
    });
}

#[gpui_kit::test]
fn clean_remote_residual_temps_dedups_in_flight_and_clears_on_cleared_event(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let settings = test_settings();
    let temp_path = "/srv/.report.txt.macsftp-part-77";
    let record = macsftp_core::ResidualTempRecord {
        connection_key: format!("{}:{}", settings.host, settings.port),
        direction: TransferDirection::Upload,
        transfer_id: TransferId(77),
        path: temp_path.into(),
        created_at: Timestamp::from_secs_since_epoch(1),
    };

    let (left_id, right_id) = workspace.update_in(&mut cx, |workspace, window, cx| {
        let profile = save_settings_fixture(cx, ProfileId(77), "Mock Server", &settings);
        cx.resources_mut()
            .residual_temps
            .add_and_save(record.clone())
            .expect("seed residual temp record");
        let left_id = workspace.left_tab().expect("left").id;
        let right_id = workspace.right_tab().expect("right").id;
        workspace.connect_tab_with(left_id, settings.clone(), Some(profile.id), window, cx);
        workspace.connect_tab_with(right_id, settings.clone(), Some(profile.id), window, cx);
        (left_id, right_id)
    });
    while channels.command_rx.try_recv().is_ok() {}

    // Both Left and Right connect to the same server: residual cleanup must fire ONCE.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        for (tab_id, session_id) in [(left_id, SessionId(1)), (right_id, SessionId(2))] {
            let epoch = workspace
                .state
                .find_tab(tab_id)
                .expect("tab exists")
                .session_epoch;
            workspace.handle_window_event(
                WindowEvent::TabConnected(RemoteScoped::new(
                    RemoteEventScope::new(tab_id, session_id, epoch),
                    TabConnected {
                        remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                    },
                )),
                window,
                cx,
            );
        }
    });

    let mut clean_commands = 0;
    while let Ok(command) = channels.command_rx.try_recv() {
        if matches!(command, AppCommand::RemoveRemoteTempFile { .. }) {
            clean_commands += 1;
        }
    }
    assert_eq!(
        clean_commands, 1,
        "concurrent connections to the same server must deduplicate in-flight residual cleanups"
    );

    workspace.read_with(&cx, |_workspace, cx| {
        assert!(
            cx.resources()
                .in_flight_residual_cleanups
                .contains(&(TransferId(77), temp_path.to_string()))
        );
    });

    // ResidualTempCleared removes the in-flight dedup entry and persists removal.
    cx.update(|_window, cx| {
        crate::event_coordinator::dispatch_event(
            macsftp_core::AppEvent::ResidualTempCleared {
                transfer_id: TransferId(77),
                path: temp_path.into(),
            },
            cx,
        );
    });
    workspace.read_with(&cx, |_workspace, cx| {
        assert!(
            !cx.resources()
                .in_flight_residual_cleanups
                .contains(&(TransferId(77), temp_path.to_string())),
            "ResidualTempCleared must clear the in-flight dedup entry"
        );
    });
}

#[gpui_kit::test]
fn tab_drag_payload_cross_pane_drop_preserves_live_session_and_rejects_same_pane_or_sole_empty(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);
    cx.simulate_resize(size(px(960.0), px(600.0)));
    cx.run_until_parked();

    let (remote_tab_id, initial_epoch) = workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("connected right tab");
        assert!(matches!(
            tab.remote().expect("remote").connection,
            ConnectionState::Connected { .. }
        ));
        (tab.id, tab.session_epoch)
    });

    // Helper: perform a pointer drag from `from` to `to` past GPUI's drag threshold.
    let drag_between = |cx: &mut gpui_kit::VisualTestContext,
                        from: gpui_kit::Point<Pixels>,
                        to: gpui_kit::Point<Pixels>| {
        cx.simulate_mouse_down(
            from,
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        cx.simulate_mouse_move(
            point(from.x + px(12.0), from.y),
            Some(gpui_kit::MouseButton::Left),
            gpui_kit::Modifiers::default(),
        );
        cx.simulate_mouse_move(
            to,
            Some(gpui_kit::MouseButton::Left),
            gpui_kit::Modifiers::default(),
        );
        cx.simulate_mouse_up(
            to,
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        cx.run_until_parked();
    };

    // 1. Same-pane drop is a pure no-op.
    let tab_center = cx
        .debug_bounds("pane-active-tab-right")
        .expect("right tab bounds")
        .center();
    let right_bar_target = cx
        .debug_bounds("pane-tab-bar-right")
        .expect("right tab bar bounds");
    drag_between(
        &mut cx,
        tab_center,
        point(
            right_bar_target.right() - px(40.0),
            right_bar_target.center().y,
        ),
    );
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.state.locate_tab_slot(remote_tab_id),
            Some(PaneSlot::Right),
            "dropping a tab onto its own tab bar must be a no-op"
        );
        assert_eq!(
            workspace
                .state
                .find_tab(remote_tab_id)
                .expect("tab still exists")
                .session_epoch,
            initial_epoch
        );
    });

    // 2. Cross-pane drop onto Left tab bar moves the tab preserving TabId & session_epoch.
    let left_bar_center = cx
        .debug_bounds("pane-tab-bar-left")
        .expect("left tab bar bounds")
        .center();
    drag_between(&mut cx, tab_center, left_bar_center);

    while let Ok(command) = channels.command_rx.try_recv() {
        assert!(
            !matches!(
                command,
                AppCommand::DisconnectTab { .. } | AppCommand::CloseTab { .. }
            ),
            "dragging a connected tab across panes must not disconnect it: {command:?}"
        );
    }

    let sole_empty_right_id = workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.state.locate_tab_slot(remote_tab_id),
            Some(PaneSlot::Left),
            "cross-pane drop must move tab into Left"
        );
        assert_eq!(
            workspace.state.focused_slot,
            PaneSlot::Left,
            "cross-pane drop must focus the target pane"
        );
        let moved = workspace.state.find_tab(remote_tab_id).expect("moved tab");
        assert_eq!(moved.session_epoch, initial_epoch);
        assert!(matches!(
            moved.remote().expect("remote").connection,
            ConnectionState::Connected { .. }
        ));
        let right = workspace
            .right_tab()
            .expect("vacated pane receives Empty tab");
        assert!(right.is_empty());
        assert_ne!(
            right.id, remote_tab_id,
            "replacement Empty tab must have a fresh TabId"
        );
        assert_eq!(workspace.state.right.tabs().len(), 1);
        right.id
    });

    // 3. The sole Empty tab on Right is not draggable and cannot be moved to Left.
    let left_count_before = workspace.read_with(&cx, |w, _| w.state.left.tabs().len());
    let empty_tab_center = cx
        .debug_bounds("pane-active-tab-right")
        .expect("sole empty tab bounds")
        .center();
    let left_bar_center = cx
        .debug_bounds("pane-tab-bar-left")
        .expect("left tab bar bounds")
        .center();
    drag_between(&mut cx, empty_tab_center, left_bar_center);

    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.state.locate_tab_slot(sole_empty_right_id),
            Some(PaneSlot::Right),
            "a pane's sole Empty tab must not be draggable to the opposite pane"
        );
        assert_eq!(
            workspace.state.left.tabs().len(),
            left_count_before,
            "dragging a sole Empty tab must not inflate tabs in the opposite pane"
        );
    });
}

#[gpui_kit::test]
fn tab_context_menu_actions_move_switch_to_local_open_new_and_close_target_tab(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let (remote_tab_id, connected_epoch) = workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Left, window, cx);
        let remote = workspace.right_tab().expect("right remote tab");
        (remote.id, remote.session_epoch)
    });
    cx.run_until_parked();

    // NewTabInSlotAction opens a new Empty tab specifically in Right even while Left is focused.
    cx.dispatch_action(app_actions::NewTabInSlotAction {
        slot: PaneSlot::Right,
    });
    cx.run_until_parked();
    let right_empty_id = workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.state.right.tabs().len(), 2);
        let active = workspace.right_tab().expect("new active right tab");
        assert!(active.is_empty());
        assert_ne!(active.id, remote_tab_id);
        active.id
    });

    // MoveTabContextAction moves the INACTIVE remote tab from Right to Left preserving its live session.
    cx.dispatch_action(app_actions::MoveTabContextAction {
        tab_id: remote_tab_id.0,
        target_slot: PaneSlot::Left,
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.state.locate_tab_slot(remote_tab_id),
            Some(PaneSlot::Left)
        );
        let moved = workspace.state.find_tab(remote_tab_id).expect("moved tab");
        assert_eq!(moved.session_epoch, connected_epoch);
        assert!(matches!(
            moved.remote().expect("remote").connection,
            ConnectionState::Connected { .. }
        ));
    });

    // SwitchTabToLocalAction disconnects the old remote session, bumps session_epoch, and switches to Local.
    cx.dispatch_action(app_actions::SwitchTabToLocalAction {
        tab_id: remote_tab_id.0,
    });
    cx.run_until_parked();
    let mut saw_disconnect = false;
    while let Ok(command) = channels.command_rx.try_recv() {
        if matches!(command, AppCommand::DisconnectTab { tab_id } if tab_id == remote_tab_id) {
            saw_disconnect = true;
        }
    }
    assert!(
        saw_disconnect,
        "Switch to Local Files on a connected remote tab must disconnect its runtime actor"
    );
    workspace.read_with(&cx, |workspace, _| {
        let switched = workspace
            .state
            .find_tab(remote_tab_id)
            .expect("switched tab");
        assert!(switched.local().is_some());
        assert!(
            switched.session_epoch > connected_epoch,
            "in-place switch to Local must fence late remote events by bumping session_epoch"
        );
    });

    // CloseTabContextAction closes the targeted tab, while sole Empty tab on Right remains protected.
    cx.dispatch_action(app_actions::CloseTabContextAction {
        tab_id: remote_tab_id.0,
    });
    cx.dispatch_action(app_actions::CloseTabContextAction {
        tab_id: right_empty_id.0,
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert!(workspace.state.find_tab(remote_tab_id).is_none());
        assert_eq!(
            workspace.state.right.active_tab_id(),
            Some(right_empty_id),
            "sole Empty tab must not be closed via context menu action"
        );
    });
}

#[gpui_kit::test]
fn sibling_tab_shows_editing_in_another_tab_without_upload_button(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let settings = test_settings();
    let remote_path = RemotePath::new(format!("{TEST_REMOTE_ROOT}/notes.txt"));
    let remote_entry = RemoteEntry {
        name: "notes.txt".into(),
        path: remote_path.clone(),
        kind: FileKind::File,
        size: Some(64),
        permissions: Some(0o644),
        modified_at: None,
        link_target: None,
    };

    let (left_id, right_id, connection_key) =
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let profile = save_settings_fixture(cx, ProfileId(88), "Sibling Server", &settings);
            let left_id = workspace.left_tab().expect("left").id;
            let right_id = workspace.right_tab().expect("right").id;
            workspace.connect_tab_with(left_id, settings.clone(), Some(profile.id), window, cx);
            workspace.connect_tab_with(right_id, settings.clone(), Some(profile.id), window, cx);
            for (tab_id, session_id) in [(left_id, SessionId(1)), (right_id, SessionId(2))] {
                let epoch = workspace.state.find_tab(tab_id).expect("tab").session_epoch;
                workspace.handle_window_event(
                    WindowEvent::TabConnected(RemoteScoped::new(
                        RemoteEventScope::new(tab_id, session_id, epoch),
                        TabConnected {
                            remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                        },
                    )),
                    window,
                    cx,
                );
                let tab = workspace.state.find_tab_mut(tab_id).expect("tab");
                tab.remote_mut().expect("remote").pane.entries = vec![remote_entry.clone()];
                tab.selection.selected_paths = vec![EntryPath::Remote(remote_path.clone())];
            }
            let connection_key = workspace
                .state
                .find_tab(right_id)
                .expect("right")
                .remote()
                .expect("remote")
                .connection_key
                .as_deref()
                .expect("connection key")
                .clone();

            let (session_id, temp_path) = write_edit_temp_fixture(cx, "notes.txt", b"edited notes");
            let right_epoch = workspace
                .state
                .find_tab(right_id)
                .expect("right")
                .session_epoch;
            cx.resources_mut().edit_sessions.register(EditSession {
                tab_id: right_id,
                session_epoch: right_epoch,
                connection_key: connection_key.clone(),
                local_modified: true,
                ..edit_session_fixture(session_id, remote_path.clone(), temp_path)
            });
            workspace.focus_pane(PaneSlot::Right, window, cx);
            (left_id, right_id, connection_key)
        });
    while channels.command_rx.try_recv().is_ok() {}
    cx.simulate_resize(size(px(960.0), px(600.0)));
    cx.run_until_parked();

    // Owner tab (Right): Upload Changes is visible; sibling indicator is absent.
    workspace.read_with(&cx, |workspace, cx| {
        assert!(workspace.selected_edit_session(cx).is_some());
        assert!(!workspace.selected_sibling_edit_session(cx));
    });
    assert!(
        cx.debug_bounds("upload-modified-file").is_some(),
        "owning tab must render Upload Changes control"
    );
    assert!(
        cx.debug_bounds("editing-in-another-tab").is_none(),
        "owning tab must not render Editing in another tab indicator"
    );

    // Sibling tab (Left) on the same server: shows read-only indicator, hides Upload Changes.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert_eq!(
            workspace
                .state
                .find_tab(left_id)
                .expect("left")
                .remote()
                .expect("remote")
                .connection_key
                .as_deref(),
            Some(&connection_key)
        );
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, cx| {
        assert!(workspace.selected_edit_session(cx).is_none());
        assert!(workspace.selected_sibling_edit_session(cx));
    });
    assert!(
        cx.debug_bounds("editing-in-another-tab").is_some(),
        "sibling tab must show Editing in another tab in status bar"
    );
    assert!(
        cx.debug_bounds("upload-modified-file").is_none(),
        "sibling tab must never expose another tab's Upload Changes button"
    );

    // Triggering UploadEditedFile on the sibling tab must not check or upload.
    cx.dispatch_action(app_actions::UploadEditedFile);
    cx.run_until_parked();
    while let Ok(command) = channels.command_rx.try_recv() {
        assert!(
            !matches!(command, AppCommand::CheckRemoteEditSnapshot(_)),
            "sibling tab must not initiate edit upload for another tab's session"
        );
    }
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace
                .status_message_for_test()
                .is_some_and(|msg| msg.contains("another tab")),
            "sibling upload attempt should explain that another tab owns the edit"
        );
    });

    // Closing the owning tab cleans up its edit session and clears the sibling indicator.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.close_tab_by_id(right_id, window, cx);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert!(!workspace.selected_sibling_edit_session(cx));
    });
    assert!(
        cx.debug_bounds("editing-in-another-tab").is_none(),
        "closing the owning tab must clear the sibling edit indicator"
    );
}

#[gpui_kit::test]
fn narrow_and_split_boundary_dual_pane_tab_bars_and_breadcrumbs_do_not_overflow(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let left_id = workspace.left_tab().expect("left").id;
        let right_id = workspace.right_tab().expect("right").id;
        workspace.switch_tab_to_local(
            left_id,
            LocalPath::new("/tmp/macsftp-narrow-pane-long-segment-left"),
            window,
            cx,
        );
        workspace.switch_tab_to_local(
            right_id,
            LocalPath::new("/tmp/macsftp-narrow-pane-long-segment-right"),
            window,
            cx,
        );
        // Open 5 additional tabs in each pane to exercise horizontal tab-strip scrolling.
        for _ in 0..5 {
            workspace.open_new_tab_in(PaneSlot::Left, window, cx);
            workspace.open_new_tab_in(PaneSlot::Right, window, cx);
        }
        workspace.activate_tab_in(PaneSlot::Left, left_id, window, cx);
        workspace.activate_tab_in(PaneSlot::Right, right_id, window, cx);
    });

    for (window_size, split_ratio, label) in [
        (size(px(720.0), px(480.0)), 0.5_f32, "720x480 compact"),
        (size(px(1200.0), px(600.0)), 0.20_f32, "300pt/20% split"),
    ] {
        workspace.update(&mut cx, |workspace, cx| {
            workspace.pane_split_ratio = split_ratio;
            cx.notify();
        });
        cx.simulate_resize(window_size);
        cx.run_until_parked();

        let chrome = cx
            .debug_bounds("window-chrome")
            .expect("window chrome must render");
        let palette_trigger = cx
            .debug_bounds("window-command-palette-trigger")
            .expect("command palette trigger must render");
        let compare = cx
            .debug_bounds("window-compare-files")
            .expect("compare selected files control must render");
        let swap = cx
            .debug_bounds("swap-active-tabs")
            .expect("swap active tabs control must render");
        let separator = cx
            .debug_bounds("window-chrome-separator")
            .expect("window chrome separator must render");
        let profiles = cx
            .debug_bounds("window-profiles")
            .expect("profiles control must render");
        let settings = cx
            .debug_bounds("window-settings")
            .expect("settings control must render");
        assert!(
            palette_trigger.left()
                >= chrome.left() + px(crate::workspace::render::TRAFFIC_LIGHT_RESERVE)
                && palette_trigger.right() <= compare.left()
                && compare.right() <= swap.left()
                && swap.right() <= separator.left()
                && separator.right() <= profiles.left()
                && profiles.right() <= settings.left()
                && settings.right() <= chrome.right(),
            "{label}: window toolbar controls must sit clear of traffic lights without overlap inside chrome: palette={palette_trigger:?} compare={compare:?} swap={swap:?} sep={separator:?} profiles={profiles:?} settings={settings:?} chrome={chrome:?}"
        );
        let chrome_center = chrome.left() + chrome.size.width / 2.0;
        let palette_center = palette_trigger.left() + palette_trigger.size.width / 2.0;
        assert!(
            (palette_center - chrome_center).abs() <= px(1.0),
            "{label}: command palette trigger must stay centered on window chrome: palette_center={palette_center:?} chrome_center={chrome_center:?} palette={palette_trigger:?} chrome={chrome:?}"
        );

        for (
            slot_tag,
            pane_sel,
            tab_bar_sel,
            strip_sel,
            new_tab_sel,
            crumb_sel,
            last_seg_sel,
            nav_rule_sel,
            act_rule_sel,
            xfer_rule_sel,
        ) in [
            (
                "left",
                "left-file-pane",
                "pane-tab-bar-left",
                "pane-tab-strip-left",
                "new-tab-left",
                "path-breadcrumb-left",
                "breadcrumb-segment-left-2",
                "path-bar-separator-left-navigation-breadcrumb",
                "path-bar-separator-left-breadcrumb-file-actions",
                "path-bar-separator-left-file-actions-transfer",
            ),
            (
                "right",
                "right-file-pane",
                "pane-tab-bar-right",
                "pane-tab-strip-right",
                "new-tab-right",
                "path-breadcrumb-right",
                "breadcrumb-segment-right-2",
                "path-bar-separator-right-navigation-breadcrumb",
                "path-bar-separator-right-breadcrumb-file-actions",
                "path-bar-separator-right-file-actions-transfer",
            ),
        ] {
            let pane = cx.debug_bounds(pane_sel).expect("pane bounds");
            let tab_bar = cx.debug_bounds(tab_bar_sel).expect("pane tab bar bounds");
            let strip = cx.debug_bounds(strip_sel).expect("pane tab strip bounds");
            let new_tab = cx
                .debug_bounds(new_tab_sel)
                .expect("pane new-tab button bounds");

            assert!(
                tab_bar.left() >= pane.left() && tab_bar.right() <= pane.right(),
                "{label} ({slot_tag}): tab bar must stay within pane: {tab_bar:?} in {pane:?}"
            );
            assert!(
                strip.right() <= new_tab.left() && new_tab.right() <= tab_bar.right(),
                "{label} ({slot_tag}): scrolling tab strip must not push + button past pane edge: strip={strip:?} plus={new_tab:?} bar={tab_bar:?}"
            );

            let breadcrumb = cx.debug_bounds(crumb_sel).expect("breadcrumb bounds");
            let last_seg = cx
                .debug_bounds(last_seg_sel)
                .expect("last breadcrumb segment");
            let nav_rule = cx.debug_bounds(nav_rule_sel).expect("navigation rule");
            let actions_rule = cx.debug_bounds(act_rule_sel).expect("actions rule");
            let transfer_rule = cx.debug_bounds(xfer_rule_sel).expect("transfer rule");
            assert!(
                nav_rule.right() <= breadcrumb.left()
                    && breadcrumb.right() <= actions_rule.left()
                    && actions_rule.right() < transfer_rule.left()
                    && transfer_rule.right() < pane.right(),
                "{label} ({slot_tag}): path bar clusters must fit inside pane without overflow: nav={nav_rule:?} crumb={breadcrumb:?} act={actions_rule:?} xfer={transfer_rule:?} pane={pane:?}"
            );
            assert!(
                last_seg.size.width > px(0.0) && last_seg.left() >= pane.left(),
                "{label} ({slot_tag}): last breadcrumb segment must remain visible: {last_seg:?}"
            );
        }
    }
}

#[gpui_kit::test]
fn in_place_remote_local_remote_switch_keeps_epochs_monotonic_and_rejects_stale_callbacks(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let (tab_id, epoch_remote_1) = workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.right_tab().expect("connected right tab");
        (tab.id, tab.session_epoch)
    });
    assert_eq!(epoch_remote_1, 1);

    // Switch in place: Remote (epoch 1) -> Local (starts a background local read on a missing path).
    let (epoch_after_local, local_epoch_before_remote) =
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.switch_tab_to_local(
                tab_id,
                LocalPath::new("/nonexistent-macsftp-stale-dir-phase1d"),
                window,
                cx,
            );
            let tab = workspace.state.find_tab(tab_id).expect("tab exists");
            assert!(tab.local().is_some());
            (tab.session_epoch, tab.local_read_epoch)
        });
    assert!(
        epoch_after_local > epoch_remote_1,
        "switching Remote -> Local must strictly increment session_epoch"
    );

    // Immediately switch back in place: Local -> Remote before the background local read settles.
    let (epoch_remote_2, local_epoch_after_remote) =
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.connect_tab_with(tab_id, test_settings(), None, window, cx);
            let tab = workspace.state.find_tab(tab_id).expect("tab exists");
            (tab.session_epoch, tab.local_read_epoch)
        });
    assert!(
        epoch_remote_2 > epoch_after_local,
        "switching back to Remote must keep session_epoch strictly monotonic: {epoch_remote_2} vs {epoch_after_local}"
    );
    assert!(
        local_epoch_after_remote > local_epoch_before_remote,
        "leaving Local must increment local_read_epoch to fence in-flight local reads"
    );

    // Let the in-flight stale local directory read finish on the background executor.
    cx.run_until_parked();

    // Complete connection at the new epoch.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                RemoteEventScope::new(tab_id, SessionId(2), epoch_remote_2),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });

    // Late remote event from epoch 1 and stale FsScope::Local failure must both be rejected.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let stale_scope = RemoteEventScope::new(tab_id, SessionId(1), epoch_remote_1);
        assert!(
            !workspace.accepts_remote_scope(&stale_scope),
            "stale epoch 1 scope must be rejected after Remote -> Local -> Remote"
        );
        workspace.handle_window_event(
            WindowEvent::TabDisconnected(RemoteScoped::new(
                stale_scope,
                TabDisconnected {
                    reason: DisconnectReason::UserRequested,
                },
            )),
            window,
            cx,
        );

        workspace.handle_window_event(
            WindowEvent::FsOperationFailed {
                scope: macsftp_core::FsScope::Local {
                    tab_id,
                    read_epoch: local_epoch_before_remote,
                },
                failure: UserFacingError::new(
                    ErrorCode::PermissionDenied,
                    "Stale Local Failure",
                    "Must be dropped",
                ),
            },
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, _| {
        let tab = workspace.state.find_tab(tab_id).expect("tab exists");
        let remote = tab.remote().expect("tab remains Remote");
        assert!(matches!(
            remote.connection,
            ConnectionState::Connected {
                session_id: SessionId(2),
                ..
            }
        ));
        assert!(
            remote.pane.error.is_none(),
            "stale local failure must not pollute the new remote pane"
        );
    });
}

#[gpui_kit::test]
fn closing_last_content_tab_allocates_fresh_tab_id_drops_late_events_and_releases_coordinator(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let (old_tab_id, old_epoch, window_id) = workspace.read_with(&cx, |workspace, cx| {
        let tab = workspace.right_tab().expect("connected right tab");
        let tracked = cx
            .global::<SessionCoordinator>()
            .tracked_runtime_tabs(workspace.window_session_id);
        assert!(
            tracked.contains(&tab.id),
            "connected tab must be tracked in SessionCoordinator"
        );
        (tab.id, tab.session_epoch, workspace.window_session_id)
    });

    // Close the sole content tab in Right.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.close_tab_by_id(old_tab_id, window, cx);
    });

    let mut saw_close_cmd = false;
    while let Ok(command) = channels.command_rx.try_recv() {
        if matches!(command, AppCommand::CloseTab { tab_id } if tab_id == old_tab_id) {
            saw_close_cmd = true;
        }
    }
    assert!(
        saw_close_cmd,
        "closing the last remote tab must emit AppCommand::CloseTab for old_tab_id"
    );

    let replacement_id = workspace.read_with(&cx, |workspace, cx| {
        let replacement = workspace
            .right_tab()
            .expect("closing last tab must insert replacement Empty tab");
        assert!(replacement.is_empty());
        assert_ne!(
            replacement.id, old_tab_id,
            "replacement Empty tab must allocate a fresh TabId"
        );
        let tracked = cx
            .global::<SessionCoordinator>()
            .tracked_runtime_tabs(window_id);
        assert!(
            !tracked.contains(&old_tab_id),
            "SessionCoordinator must release closed tab_id once CloseTab is sent"
        );
        replacement.id
    });

    // Late events carrying the old TabId must be rejected cleanly without affecting replacement_id.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let old_scope = RemoteEventScope::new(old_tab_id, SessionId(1), old_epoch);
        assert!(!workspace.accepts_remote_scope(&old_scope));
        workspace.handle_window_event(
            WindowEvent::HostKeyUnknown(HostKeyPrompt {
                request_id: TrustRequestId(99),
                tab_id: old_tab_id,
                session_id: SessionId(1),
                session_epoch: old_epoch,
                host: "mock.example.com".into(),
                port: 22,
                algorithm: "ssh-ed25519".into(),
                fingerprint_sha256: "SHA256:stale".into(),
            }),
            window,
            cx,
        );
    });

    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.right_tab().expect("replacement").id,
            replacement_id
        );
        assert!(workspace.right_tab().expect("replacement").is_empty());
        assert!(
            workspace.top_overlay(cx).is_none(),
            "late HostKeyUnknown for closed TabId must not open a modal"
        );
    });
}

#[gpui_kit::test]
fn large_dual_pane_10k_entries_and_rapid_tab_switching_render_smoke(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    connect_and_drain(&workspace, &mut cx, &channels);

    let local_entries: Vec<macsftp_core::LocalEntry> = (0..10_000)
        .map(|index| macsftp_core::LocalEntry {
            name: format!("local-{index:05}.txt"),
            path: LocalPath::new(format!("/smoke-local/local-{index:05}.txt")),
            kind: FileKind::File,
            size: Some(index as u64),
            permissions: None,
            modified_at: None,
            link_target: None,
            is_hidden: false,
        })
        .collect();
    let remote_entries: Vec<RemoteEntry> = (0..10_000)
        .map(|index| RemoteEntry {
            name: format!("remote-{index:05}.txt"),
            path: RemotePath::new(format!("{TEST_REMOTE_ROOT}/remote-{index:05}.txt")),
            kind: FileKind::File,
            size: Some(index as u64),
            permissions: Some(0o644),
            modified_at: None,
            link_target: None,
        })
        .collect();

    let (left_primary, left_secondary, right_primary, right_secondary) =
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let left_primary = workspace.left_tab().expect("left").id;
            let right_primary = workspace.right_tab().expect("right").id;
            let left_tab = workspace.state.find_tab_mut(left_primary).expect("left");
            // Fence the initial home-directory background read from Workspace::new.
            left_tab.local_read_epoch = left_tab.local_read_epoch.saturating_add(1);
            let left_local = left_tab.local_mut().expect("local");
            left_local.path = Some(LocalPath::new("/smoke-local"));
            left_local.entries = local_entries;
            workspace
                .state
                .find_tab_mut(right_primary)
                .expect("right")
                .remote_mut()
                .expect("remote")
                .pane
                .entries = remote_entries;

            workspace.open_new_tab_in(PaneSlot::Left, window, cx);
            let left_secondary = workspace.left_tab().expect("left 2").id;
            workspace.open_new_tab_in(PaneSlot::Right, window, cx);
            let right_secondary = workspace.right_tab().expect("right 2").id;
            (left_primary, left_secondary, right_primary, right_secondary)
        });

    cx.simulate_resize(size(px(1024.0), px(640.0)));
    let started = std::time::Instant::now();
    for _ in 0..8 {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.activate_tab_in(PaneSlot::Left, left_primary, window, cx);
            workspace.activate_tab_in(PaneSlot::Right, right_primary, window, cx);
        });
        cx.run_until_parked();
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.activate_tab_in(PaneSlot::Left, left_secondary, window, cx);
            workspace.activate_tab_in(PaneSlot::Right, right_secondary, window, cx);
        });
        cx.run_until_parked();
    }
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.activate_tab_in(PaneSlot::Left, left_primary, window, cx);
        workspace.activate_tab_in(PaneSlot::Right, right_primary, window, cx);
    });
    cx.run_until_parked();
    let elapsed = started.elapsed();

    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.entry_count(PaneSlot::Left), 10_000);
        assert_eq!(workspace.entry_count(PaneSlot::Right), 10_000);
        assert_eq!(workspace.state.left.active_tab_id(), Some(left_primary));
        assert_eq!(workspace.state.right.active_tab_id(), Some(right_primary));
    });
    assert!(
        cx.debug_bounds("left-list-container-viewport").is_some()
            && cx.debug_bounds("right-list-container-viewport").is_some(),
        "both virtualized 10k lists must render cleanly after rapid dual-pane tab switching (elapsed={elapsed:?})"
    );
}

#[gpui_kit::test]
fn local_to_local_copy_entries_palette_refresh_and_no_quarantine(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let (fixture_src, src_dir) = temp_local_fixture("local-copy-app-src");
    let (fixture_dst, dst_dir) = temp_local_fixture("local-copy-app-dst");
    let src_script = fixture_src.join("tool.sh");
    let dst_script = fixture_dst.join("tool.sh");
    std::fs::write(&src_script, b"#!/bin/sh\necho hi\n").expect("write src script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&src_script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod +x");
    }

    let (left_id, right_id) = workspace.update_in(&mut cx, |workspace, window, cx| {
        set_left_local_path(workspace, src_dir.clone(), window, cx);
        let left_id = workspace.left_tab().expect("left").id;
        let right_id = workspace.right_tab().expect("right").id;
        workspace.switch_tab_to_local(right_id, dst_dir.clone(), window, cx);
        (left_id, right_id)
    });
    cx.run_until_parked();
    cx.run_until_parked();

    // 1. Command palette exposes TransferSelection, NOT UploadSelection or DownloadSelection.
    workspace.read_with(&cx, |workspace, _| {
        let palette = workspace.filtered_palette_commands();
        assert!(palette.iter().any(|c| c.id == "TransferSelection"));
        assert!(!palette.iter().any(|c| c.id == "UploadSelection"));
        assert!(!palette.iter().any(|c| c.id == "DownloadSelection"));
    });

    // 2. DragPayload drop path (Left Local -> Right Local) via begin_local_copy_between.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let payload = DragPayload::new(
            left_id,
            PaneSlot::Left,
            FsSide::Local,
            EntryPath::Local(LocalPath::new(src_script.display().to_string())),
            false,
            0,
        );
        workspace.begin_local_copy_between(left_id, right_id, payload.local_sources(&[]), cx);
    });
    let start_cmd = match channels.command_rx.try_recv() {
        Ok(AppCommand::StartTransfer(cmd)) => cmd,
        other => panic!("expected LocalCopy StartTransfer, got {other:?}"),
    };
    assert_eq!(start_cmd.direction, TransferDirection::LocalCopy);
    assert_eq!(
        start_cmd.destination,
        TransferEndpoint::Local(LocalPath::new(dst_script.display().to_string()))
    );

    // 3. Simulate completed LocalCopy of an executable file into dst_dir:
    //    - target local pane must auto-refresh to show tool.sh;
    //    - macOS download quarantine xattr must NOT be applied.
    std::fs::copy(&src_script, &dst_script).expect("copy script to dst");
    let root_job = TransferJob {
        id: TransferId(901),
        direction: TransferDirection::LocalCopy,
        source: TransferEndpoint::Local(LocalPath::new(src_script.display().to_string())),
        destination: TransferEndpoint::Local(LocalPath::new(dst_script.display().to_string())),
        state: TransferState::Planning,
        metadata_policy: MetadataPolicy::default(),
        conflict_policy: ConflictPolicy::Ask,
        warnings: Vec::new(),
        created_at: Timestamp::from_secs_since_epoch(1),
    };
    let child_job = TransferJob {
        id: TransferId(902),
        state: TransferState::Queued,
        ..root_job.clone()
    };
    let plan = macsftp_core::TransferPlan {
        id: TransferPlanId(90),
        root_job_id: root_job.id,
        remote_connection_key: None,
        source_root: root_job.source.clone(),
        destination_root: root_job.destination.clone(),
        state: TransferPlanState::Planning,
        planned_count: 0,
        total_bytes: Some(0),
        child_jobs: Vec::new(),
        conflict_policy: ConflictPolicy::Ask,
    };

    let app_cx: &mut TestAppContext = &mut cx;
    app_cx.update(|cx| {
        crate::event_coordinator::dispatch_event(
            macsftp_core::AppEvent::TransferPlanStarted(Box::new(
                macsftp_core::TransferPlanSnapshot { plan, root_job },
            )),
            cx,
        );
        crate::event_coordinator::dispatch_event(
            macsftp_core::AppEvent::TransferPlanProgress(macsftp_core::TransferPlanProgress {
                plan_id: TransferPlanId(90),
                child_jobs: vec![child_job],
                planned_count: 1,
                total_bytes: Some(18),
            }),
            cx,
        );
        crate::event_coordinator::dispatch_event(
            macsftp_core::AppEvent::TransferPlanCompleted {
                plan_id: TransferPlanId(90),
            },
            cx,
        );
        crate::event_coordinator::dispatch_event(
            macsftp_core::AppEvent::TransferCompleted {
                transfer_id: TransferId(902),
            },
            cx,
        );
    });
    cx.run_until_parked();
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        let right_entries = &workspace
            .right_tab()
            .expect("right local tab")
            .local()
            .expect("local")
            .entries;
        assert!(
            right_entries.iter().any(|entry| entry.name == "tool.sh"),
            "completed LocalCopy must auto-reload target local pane: {right_entries:?}"
        );
    });

    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("/usr/bin/xattr")
            .args(["-p", "com.apple.quarantine"])
            .arg(&dst_script)
            .output()
            .expect("run xattr");
        assert!(
            !output.status.success(),
            "LocalCopy must NEVER apply com.apple.quarantine xattr"
        );
    }

    let _ = std::fs::remove_dir_all(&fixture_src);
    let _ = std::fs::remove_dir_all(&fixture_dst);
}

#[gpui_kit::test]
fn remote_to_remote_transfer_entries_palette_and_destination_scoped_refresh(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    let mut src_settings = test_settings();
    src_settings.host = "src-server.example.com".to_string();
    let mut dst_settings = test_settings();
    dst_settings.host = "dst-server.example.com".to_string();

    let (left_id, right_id) = workspace.update_in(&mut cx, |workspace, window, cx| {
        let left_id = workspace.left_tab().expect("left").id;
        let right_id = workspace.right_tab().expect("right").id;
        workspace.connect_tab_with(
            left_id,
            src_settings.clone(),
            Some(ProfileId(11)),
            window,
            cx,
        );
        workspace.connect_tab_with(
            right_id,
            dst_settings.clone(),
            Some(ProfileId(22)),
            window,
            cx,
        );
        (left_id, right_id)
    });
    while channels.command_rx.try_recv().is_ok() {}

    // Both servers show the EXACT SAME directory path `/srv/shared`, so a
    // destination-scoped refresh must ONLY reload `right_id` (dst server) and
    // never touch `left_id` (src server).
    let shared_dir = RemotePath::new("/srv/shared");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        for (tab_id, session_id) in [(left_id, SessionId(1)), (right_id, SessionId(2))] {
            workspace.handle_window_event(
                WindowEvent::TabConnected(RemoteScoped::new(
                    RemoteEventScope::new(tab_id, session_id, 1),
                    TabConnected {
                        remote_root: shared_dir.clone(),
                    },
                )),
                window,
                cx,
            );
            workspace.handle_window_event(
                WindowEvent::RemoteDirLoaded(RemoteScoped::new(
                    RemoteEventScope::new(tab_id, session_id, 1),
                    RemoteDirSnapshot {
                        path: shared_dir.clone(),
                        entries: vec![
                            RemoteEntry {
                                name: "alpha.bin".to_string(),
                                path: RemotePath::new("/srv/shared/alpha.bin"),
                                kind: FileKind::File,
                                size: Some(10),
                                modified_at: None,
                                permissions: None,
                                link_target: None,
                            },
                            RemoteEntry {
                                name: "beta.bin".to_string(),
                                path: RemotePath::new("/srv/shared/beta.bin"),
                                kind: FileKind::File,
                                size: Some(20),
                                modified_at: None,
                                permissions: None,
                                link_target: None,
                            },
                        ],
                    },
                )),
                window,
                cx,
            );
        }
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}

    let (src_key, dst_key) = workspace.read_with(&cx, |workspace, _| {
        let palette = workspace.filtered_palette_commands();
        assert!(palette.iter().any(|c| c.id == "TransferSelection"));
        assert!(!palette.iter().any(|c| c.id == "UploadSelection"));
        assert!(!palette.iter().any(|c| c.id == "DownloadSelection"));
        (
            workspace
                .left_tab()
                .and_then(|t| t.remote())
                .and_then(|r| r.connection_key.as_deref().cloned())
                .expect("src key"),
            workspace
                .right_tab()
                .and_then(|t| t.remote())
                .and_then(|r| r.connection_key.as_deref().cloned())
                .expect("dst key"),
        )
    });
    assert_ne!(src_key, dst_key);

    // 1. Multi-source DragPayload drop emits one single-source RemoteTransfer plan per item
    //    with tab_id = source, destination_remote = Some(target), remote_connection_key = target_key.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let selected = vec![
            EntryPath::Remote(RemotePath::new("/srv/shared/alpha.bin")),
            EntryPath::Remote(RemotePath::new("/srv/shared/beta.bin")),
        ];
        let payload = DragPayload::new(
            left_id,
            PaneSlot::Left,
            FsSide::Remote,
            selected[0].clone(),
            true,
            selected.len(),
        );
        workspace.begin_remote_transfer_between(
            left_id,
            right_id,
            payload.remote_sources(&selected),
            cx,
        );
    });
    let mut emitted = Vec::new();
    while let Ok(AppCommand::StartTransfer(cmd)) = channels.command_rx.try_recv() {
        emitted.push(cmd);
    }
    assert_eq!(
        emitted.len(),
        2,
        "multi-source relay emits 1 plan per source"
    );
    for (cmd, name) in emitted.iter().zip(["alpha.bin", "beta.bin"]) {
        assert_eq!(cmd.direction, TransferDirection::RemoteTransfer);
        assert_eq!(cmd.tab_id, left_id);
        assert_eq!(cmd.profile_id, ProfileId(11));
        assert_eq!(cmd.remote_connection_key.as_ref(), Some(&dst_key));
        let target = cmd
            .destination_remote
            .as_ref()
            .expect("destination_remote must be populated");
        assert_eq!(target.tab_id, right_id);
        assert_eq!(target.profile_id, ProfileId(22));
        assert_eq!(target.connection_key.as_ref(), Some(&dst_key));
        assert_eq!(
            cmd.sources,
            vec![TransferEndpoint::Remote(RemotePath::new(format!(
                "/srv/shared/{name}"
            )))]
        );
        assert_eq!(
            cmd.destination,
            TransferEndpoint::Remote(RemotePath::new(format!("/srv/shared/{name}")))
        );
    }

    // 2. Completing a RemoteTransfer plan refreshes ONLY the destination server tab (`right_id`),
    //    leaving the source server tab (`left_id`) showing the exact same path untouched!
    let root_job = TransferJob {
        id: TransferId(951),
        direction: TransferDirection::RemoteTransfer,
        source: TransferEndpoint::Remote(RemotePath::new("/srv/shared/alpha.bin")),
        destination: TransferEndpoint::Remote(RemotePath::new("/srv/shared/alpha.bin")),
        state: TransferState::Planning,
        metadata_policy: MetadataPolicy::default(),
        conflict_policy: ConflictPolicy::Ask,
        warnings: Vec::new(),
        created_at: Timestamp::from_secs_since_epoch(1),
    };
    let child_job = TransferJob {
        id: TransferId(952),
        state: TransferState::Queued,
        ..root_job.clone()
    };
    let plan = macsftp_core::TransferPlan {
        id: TransferPlanId(95),
        root_job_id: root_job.id,
        remote_connection_key: Some(dst_key.clone()),
        source_root: root_job.source.clone(),
        destination_root: root_job.destination.clone(),
        state: TransferPlanState::Planning,
        planned_count: 0,
        total_bytes: Some(0),
        child_jobs: Vec::new(),
        conflict_policy: ConflictPolicy::Ask,
    };

    let app_cx: &mut TestAppContext = &mut cx;
    app_cx.update(|cx| {
        crate::event_coordinator::dispatch_event(
            macsftp_core::AppEvent::TransferPlanStarted(Box::new(
                macsftp_core::TransferPlanSnapshot { plan, root_job },
            )),
            cx,
        );
        crate::event_coordinator::dispatch_event(
            macsftp_core::AppEvent::TransferPlanProgress(macsftp_core::TransferPlanProgress {
                plan_id: TransferPlanId(95),
                child_jobs: vec![child_job],
                planned_count: 1,
                total_bytes: Some(10),
            }),
            cx,
        );
        crate::event_coordinator::dispatch_event(
            macsftp_core::AppEvent::TransferPlanCompleted {
                plan_id: TransferPlanId(95),
            },
            cx,
        );
        crate::event_coordinator::dispatch_event(
            macsftp_core::AppEvent::TransferCompleted {
                transfer_id: TransferId(952),
            },
            cx,
        );
    });

    let mut reloaded_tabs = Vec::new();
    while let Ok(command) = channels.command_rx.try_recv() {
        if let AppCommand::ReadRemoteDir { tab_id, path } = command {
            reloaded_tabs.push((tab_id, path));
        }
    }
    assert_eq!(
        reloaded_tabs,
        vec![(right_id, shared_dir)],
        "completed RemoteTransfer must reload ONLY the destination server tab, never the source tab"
    );
}

struct OpenWithSeamReset;

impl Drop for OpenWithSeamReset {
    fn drop(&mut self) {
        crate::workspace::set_application_path_opener(None);
        crate::workspace::set_open_with_apps_lister(None);
        crate::workspace::set_rich_menu_presenter(None);
    }
}

#[gpui_kit::test]
fn open_with_application_action_launches_app_and_reports_errors_to_status(cx: &mut TestAppContext) {
    thread_local! {
        static LAUNCHED: std::cell::RefCell<Vec<(String, String)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    fn stub_opener(
        file_path: &std::path::Path,
        app_path: &std::path::Path,
    ) -> Result<(), macsftp_platform::OpenWithError> {
        let file = file_path.to_string_lossy().into_owned();
        let app = app_path.to_string_lossy().into_owned();
        if app.contains("Broken.app") {
            return Err(macsftp_platform::OpenWithError::InvalidPath(
                "simulated launch failure".to_string(),
            ));
        }
        LAUNCHED.with(|calls| calls.borrow_mut().push((file, app)));
        Ok(())
    }

    let _reset = OpenWithSeamReset;
    LAUNCHED.with(|calls| calls.borrow_mut().clear());
    crate::workspace::set_application_path_opener(Some(stub_opener));

    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    cx.update(|window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.focus_pane(PaneSlot::Left, window, cx);
        });
    });
    cx.dispatch_action(crate::app_actions::OpenWithApplicationContextAction {
        file_path: "/tmp/notes.txt".to_string(),
        app_path: "/Applications/Zed.app".to_string(),
    });
    cx.run_until_parked();

    LAUNCHED.with(|calls| {
        assert_eq!(
            *calls.borrow(),
            vec![(
                "/tmp/notes.txt".to_string(),
                "/Applications/Zed.app".to_string()
            )]
        );
    });
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.status_message.is_none(),
            "successful Open With must not show an error status"
        );
    });

    cx.dispatch_action(crate::app_actions::OpenWithApplicationContextAction {
        file_path: "/tmp/notes.txt".to_string(),
        app_path: "/Applications/Broken.app".to_string(),
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        let status = workspace
            .status_message
            .as_ref()
            .expect("failed Open With must surface a status message");
        assert!(
            status.message.contains("Couldn’t open with application"),
            "unexpected status message: {}",
            status.message
        );
    });
}

#[gpui_kit::test]
fn consecutive_file_context_menu_requests_drop_stale_async_open_with_query(
    cx: &mut TestAppContext,
) {
    #[derive(Debug, PartialEq, Eq)]
    struct RecordedMenu {
        open_with_target: Option<String>,
        open_with_labels: Vec<String>,
    }

    thread_local! {
        static PRESENTED: std::cell::RefCell<Vec<RecordedMenu>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn stub_lister(
        _path: &std::path::Path,
    ) -> Result<macsftp_platform::OpenWithApplications, macsftp_platform::OpenWithError> {
        Ok(macsftp_platform::OpenWithApplications {
            default_app: Some(macsftp_platform::OpenWithApp {
                display_name: "TextEdit".to_string(),
                app_path: std::path::PathBuf::from("/System/Applications/TextEdit.app"),
                bundle_id: Some("com.apple.TextEdit".to_string()),
                is_default: true,
            }),
            other_apps: vec![macsftp_platform::OpenWithApp {
                display_name: "Zed".to_string(),
                app_path: std::path::PathBuf::from("/Applications/Zed.app"),
                bundle_id: Some("dev.zed.Zed".to_string()),
                is_default: false,
            }],
        })
    }

    fn record_menu(
        menu: macsftp_native_menu::RichMenu,
        _position: gpui_kit::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> std::io::Result<()> {
        let mut open_with_target = None;
        let mut open_with_labels = Vec::new();
        for item in &menu.items {
            if let macsftp_native_menu::RichMenuItem::Submenu { label, items, .. } = item
                && label == "Open With"
            {
                for child in items {
                    if let macsftp_native_menu::RichMenuItem::Action { label, action, .. } = child {
                        open_with_labels.push(label.clone());
                        if let Some(other) = action
                            .as_any()
                            .downcast_ref::<crate::app_actions::OpenWithOtherContextAction>(
                        ) {
                            open_with_target = Some(other.file_path.clone());
                        }
                    }
                }
            }
        }
        PRESENTED.with(|menus| {
            menus.borrow_mut().push(RecordedMenu {
                open_with_target,
                open_with_labels,
            });
        });
        Ok(())
    }

    let _reset = OpenWithSeamReset;
    PRESENTED.with(|menus| menus.borrow_mut().clear());
    crate::workspace::set_open_with_apps_lister(Some(stub_lister));
    crate::workspace::set_rich_menu_presenter(Some(record_menu));

    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    let dir = LocalPath::new("/tmp/open-with-race");
    let docs_dir = macsftp_core::LocalEntry {
        name: "docs".to_string(),
        path: LocalPath::new("/tmp/open-with-race/docs"),
        kind: FileKind::Directory,
        size: None,
        permissions: None,
        modified_at: None,
        link_target: None,
        is_hidden: false,
    };
    let alpha = macsftp_core::LocalEntry {
        name: "alpha.txt".to_string(),
        path: LocalPath::new("/tmp/open-with-race/alpha.txt"),
        kind: FileKind::File,
        size: Some(12),
        permissions: None,
        modified_at: None,
        link_target: None,
        is_hidden: false,
    };
    let beta = macsftp_core::LocalEntry {
        name: "beta.txt".to_string(),
        path: LocalPath::new("/tmp/open-with-race/beta.txt"),
        kind: FileKind::File,
        size: Some(24),
        permissions: None,
        modified_at: None,
        link_target: None,
        is_hidden: false,
    };

    cx.update(|window, cx| {
        workspace.update(cx, |workspace, cx| {
            let tab_id = workspace.left_tab().expect("left tab must exist").id;
            if let Some(local) = workspace
                .state
                .find_tab_mut(tab_id)
                .and_then(|tab| tab.local_mut())
            {
                local.path = Some(dir.clone());
                local.entries = vec![docs_dir.clone(), alpha.clone(), beta.clone()];
                local.error = None;
            }
            let pos = gpui_kit::point(px(10.0), px(10.0));
            // Trigger two async Open With requests back-to-back: alpha.txt then beta.txt.
            workspace.show_file_context_menu(PaneSlot::Left, Some(1), pos, window, cx);
            workspace.show_file_context_menu(PaneSlot::Left, Some(2), pos, window, cx);
        });
    });
    cx.run_until_parked();

    PRESENTED.with(|menus| {
        let menus = menus.borrow();
        assert_eq!(
            menus.len(),
            1,
            "stale first context-menu request must be dropped"
        );
        assert_eq!(
            menus[0].open_with_target.as_deref(),
            Some("/tmp/open-with-race/beta.txt")
        );
        assert_eq!(
            menus[0].open_with_labels,
            vec!["TextEdit (default)", "Zed", "Other…"]
        );
    });

    // Now trigger an async file request followed immediately by a synchronous
    // directory context menu; only the directory menu (no Open With) must appear.
    PRESENTED.with(|menus| menus.borrow_mut().clear());
    cx.update(|window, cx| {
        workspace.update(cx, |workspace, cx| {
            let pos = gpui_kit::point(px(10.0), px(10.0));
            workspace.show_file_context_menu(PaneSlot::Left, Some(1), pos, window, cx);
            workspace.show_file_context_menu(PaneSlot::Left, Some(0), pos, window, cx);
        });
    });
    cx.run_until_parked();

    PRESENTED.with(|menus| {
        let menus = menus.borrow();
        assert_eq!(
            menus.len(),
            1,
            "synchronous directory menu must cancel the earlier async file request"
        );
        assert!(menus[0].open_with_target.is_none());
        assert!(menus[0].open_with_labels.is_empty());
    });
}

#[gpui_kit::test]
fn open_with_lister_failure_degrades_to_other_only_submenu(cx: &mut TestAppContext) {
    thread_local! {
        static SUBMENU_LABELS: std::cell::RefCell<Vec<Vec<String>>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn failing_lister(
        _path: &std::path::Path,
    ) -> Result<macsftp_platform::OpenWithApplications, macsftp_platform::OpenWithError> {
        Err(macsftp_platform::OpenWithError::InvalidPath(
            "simulated discovery failure".to_string(),
        ))
    }

    fn record_submenu(
        menu: macsftp_native_menu::RichMenu,
        _position: gpui_kit::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> std::io::Result<()> {
        let mut labels = Vec::new();
        for item in &menu.items {
            if let macsftp_native_menu::RichMenuItem::Submenu { label, items, .. } = item
                && label == "Open With"
            {
                for child in items {
                    if let macsftp_native_menu::RichMenuItem::Action { label, .. } = child {
                        labels.push(label.clone());
                    }
                }
            }
        }
        SUBMENU_LABELS.with(|recorded| recorded.borrow_mut().push(labels));
        Ok(())
    }

    let _reset = OpenWithSeamReset;
    SUBMENU_LABELS.with(|recorded| recorded.borrow_mut().clear());
    crate::workspace::set_open_with_apps_lister(Some(failing_lister));
    crate::workspace::set_rich_menu_presenter(Some(record_submenu));

    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    cx.update(|window, cx| {
        workspace.update(cx, |workspace, cx| {
            let tab_id = workspace.left_tab().expect("left tab must exist").id;
            if let Some(local) = workspace
                .state
                .find_tab_mut(tab_id)
                .and_then(|tab| tab.local_mut())
            {
                local.path = Some(LocalPath::new("/tmp/open-with-fallback"));
                local.entries = vec![macsftp_core::LocalEntry {
                    name: "notes.txt".to_string(),
                    path: LocalPath::new("/tmp/open-with-fallback/notes.txt"),
                    kind: FileKind::File,
                    size: Some(10),
                    permissions: None,
                    modified_at: None,
                    link_target: None,
                    is_hidden: false,
                }];
                local.error = None;
            }
            workspace.show_file_context_menu(
                PaneSlot::Left,
                Some(0),
                gpui_kit::point(px(12.0), px(12.0)),
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();

    SUBMENU_LABELS.with(|recorded| {
        assert_eq!(*recorded.borrow(), vec![vec!["Other…".to_string()]]);
    });
}

#[gpui_kit::test]
fn overlay_precedence_matches_visual_z_order_for_modals_above_settings_and_connect_form(
    cx: &mut TestAppContext,
) {
    use crate::workspace::modals::OverlayKind;

    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    // 1. TransferConflict sits visually above both SettingsSurface and ConnectForm.
    let conflict_prompt = TransferConflictPrompt {
        request_id: ConflictRequestId(1),
        plan_id: TransferPlanId(1),
        transfer_id: TransferId(1),
        source: TransferEndpoint::Local(LocalPath::new("/tmp/a.txt")),
        destination: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
        source_size: Some(10),
        source_modified_at: None,
        destination_size: None,
        destination_modified_at: None,
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.surface = WorkspaceSurface::Settings;
        workspace.present_transfer_conflict(conflict_prompt.clone(), window, cx);
        assert_eq!(
            workspace.top_overlay(cx),
            Some(OverlayKind::TransferConflict),
            "TransferConflict must outrank SettingsSurface"
        );
    });

    cx.update(|window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.open_connect_form(window, cx);
            assert_eq!(
                workspace.top_overlay(cx),
                Some(OverlayKind::TransferConflict),
                "TransferConflict must outrank ConnectForm"
            );
            workspace.connect_form_ui.form = None;
            workspace.resolve_transfer_conflict(
                &conflict_prompt,
                ConflictDecision::Skip {
                    apply_to_all: false,
                },
                window,
                cx,
            );
        });
    });

    // 2. EditConflict sits visually above SettingsSurface, and Escape dismisses
    //    EditConflict first without closing SettingsSurface.
    let conflict_id = register_conflict_session(
        &workspace,
        &mut cx,
        RemotePath::new("/home/tester/zorder-conflict.txt"),
        LocalPath::new("/tmp/edits/zorder/conflict.txt"),
    );
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.top_overlay(cx),
            Some(OverlayKind::EditConflict),
            "EditConflict must outrank SettingsSurface"
        );
    });

    cx.dispatch_action(CancelActiveModal);
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.surface,
            WorkspaceSurface::Settings,
            "Escape on EditConflict must not dismiss SettingsSurface underneath"
        );
        assert_eq!(
            workspace.top_overlay(cx),
            Some(OverlayKind::SettingsSurface),
            "SettingsSurface remains active after EditConflict is dismissed"
        );
        assert_eq!(
            cx.resources()
                .edit_sessions
                .session(conflict_id)
                .map(|session| session.phase.clone()),
            Some(EditPhase::Editing)
        );
    });

    // 3. About is painted after GoToPath, so About must outrank GoToPath.
    workspace.update(&mut cx, |workspace, cx| {
        workspace.go_to_path.open = true;
        workspace.modal_inputs.about_open = true;
        assert_eq!(
            workspace.top_overlay(cx),
            Some(OverlayKind::About),
            "About is painted above GoToPath and must outrank it"
        );
    });
}

#[gpui_kit::test]
fn pane_shortcuts_are_blocked_when_overlay_blocks_pane_input(cx: &mut TestAppContext) {
    use crate::app_actions::{
        CopyFiles, CopyPath, DeleteSelection, DownloadSelection, NavigateForward, NewFolder,
        OpenSelectedEntry, ParentDirectory, PasteFiles, ReconnectTab, RefreshPane, RenameEntry,
        SelectNextEntry, SortByDateModifiedDescending, SortByNameDescending, SortBySizeDescending,
        TransferSelection, UploadEditedFile, UploadSelection,
    };

    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();

    let dir_a =
        std::env::temp_dir().join(format!("macsftp-shortcut-gate-a-{}", std::process::id()));
    let dir_b =
        std::env::temp_dir().join(format!("macsftp-shortcut-gate-b-{}", std::process::id()));
    std::fs::create_dir_all(&dir_a).expect("create dir_a");
    std::fs::create_dir_all(&dir_b).expect("create dir_b");
    let sub_dir = dir_b.join("a-subdir");
    std::fs::create_dir_all(&sub_dir).expect("create a-subdir");
    let file_b = dir_b.join("sample.txt");
    std::fs::write(&file_b, b"hello").expect("write sample.txt");

    let path_a = LocalPath::new(dir_a.to_string_lossy().as_ref());
    let path_b = LocalPath::new(dir_b.to_string_lossy().as_ref());

    // Populate navigation history (dir_a -> dir_b), disable confirm_delete so an
    // unguarded DeleteSelection would immediately delete on disk, select the first
    // entry (a-subdir), and open SettingsSurface.
    let initial_selection = cx.update(|window, cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
            "sentinel-clipboard".to_string(),
        ));
        workspace.update(cx, |workspace, cx| {
            workspace.set_confirm_delete_setting(false, cx);
            let tab_id = workspace.left_tab().expect("left tab").id;
            workspace.navigate_tab_local(tab_id, path_a.clone(), HistoryOp::Push, window, cx);
            workspace.navigate_tab_local(tab_id, path_b.clone(), HistoryOp::Push, window, cx);
            workspace.select_index(PaneSlot::Left, 0, cx);
            let selected = workspace
                .left_tab()
                .expect("left tab")
                .selection
                .selected_paths
                .clone();
            workspace.surface = WorkspaceSurface::Settings;
            workspace.workspace_focus.focus(window, cx);
            cx.notify();
            selected
        })
    });
    cx.run_until_parked();

    // Drain any commands emitted during setup.
    while channels.command_rx.try_recv().is_ok() {}

    // Dispatch all pane shortcuts while SettingsSurface (blocks_pane_input) is open.
    cx.dispatch_action(RefreshPane);
    cx.dispatch_action(ReconnectTab);
    cx.dispatch_action(UploadSelection);
    cx.dispatch_action(UploadEditedFile);
    cx.dispatch_action(DownloadSelection);
    cx.dispatch_action(TransferSelection);
    cx.dispatch_action(NavigateBack);
    cx.dispatch_action(NavigateForward);
    cx.dispatch_action(ToggleHiddenFiles);
    cx.dispatch_action(SortByNameDescending);
    cx.dispatch_action(SortBySizeDescending);
    cx.dispatch_action(SortByDateModifiedDescending);
    cx.dispatch_action(DeleteSelection);
    cx.dispatch_action(RenameEntry);
    cx.dispatch_action(NewFolder);
    cx.dispatch_action(OpenSelectedEntry);
    cx.dispatch_action(ParentDirectory);
    cx.dispatch_action(CopyPath);
    cx.dispatch_action(SelectNextEntry);
    cx.dispatch_action(CopyFiles);
    cx.dispatch_action(PasteFiles);
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _cx| {
        let tab = workspace.left_tab().expect("left tab");
        assert!(
            !tab.show_hidden,
            "ToggleHiddenFiles must be blocked behind SettingsSurface"
        );
        assert_eq!(
            tab.sort.field,
            FileSortField::Name,
            "SortBy* actions must be blocked behind SettingsSurface"
        );
        assert_eq!(
            tab.sort.direction,
            SortDirection::Ascending,
            "SortBy* actions must be blocked behind SettingsSurface"
        );
        assert_eq!(
            tab.local().and_then(|local| local.path.as_ref()),
            Some(&path_b),
            "NavigateBack / NavigateForward / OpenSelectedEntry / ParentDirectory must be blocked behind SettingsSurface"
        );
        assert_eq!(
            tab.selection.selected_paths, initial_selection,
            "SelectNextEntry must be blocked behind SettingsSurface"
        );
        assert!(
            workspace.modal_inputs.inline_edit.is_none(),
            "RenameEntry / NewFolder must not open hidden inline_edit behind SettingsSurface"
        );
        assert!(
            workspace.modal_inputs.delete_confirm.is_none(),
            "DeleteSelection must not open delete confirmation behind SettingsSurface"
        );
        assert!(
            workspace.file_clipboard.is_empty(),
            "CopyFiles must be blocked behind SettingsSurface"
        );
    });
    assert!(
        sub_dir.exists() && file_b.exists(),
        "DeleteSelection must not delete files behind SettingsSurface even with confirm_delete == false"
    );
    let clipboard_text = cx.update(|_window, cx| {
        cx.read_from_clipboard()
            .and_then(|item| item.text().map(|s| s.to_string()))
    });
    assert_eq!(
        clipboard_text.as_deref(),
        Some("sentinel-clipboard"),
        "CopyPath must not overwrite clipboard behind SettingsSurface"
    );
    assert!(
        channels.command_rx.try_recv().is_err(),
        "pane shortcuts behind SettingsSurface must not emit runtime commands"
    );

    // Escape (CancelActiveModal) must still close SettingsSurface because no hidden
    // inline_edit was created to swallow it.
    cx.dispatch_action(CancelActiveModal);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _cx| {
        assert_eq!(
            workspace.surface,
            WorkspaceSurface::Files,
            "CancelActiveModal must still close SettingsSurface"
        );
    });

    std::fs::remove_dir_all(&dir_a).expect("remove dir_a");
    std::fs::remove_dir_all(&dir_b).expect("remove dir_b");
}

#[gpui_kit::test]
fn external_drop_onto_connected_remote_pane_uploads_files_and_directories(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    let _ = channels.command_rx.try_recv();
    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}

    // 1. Single external file targets `<remote_root>/<filename>`.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert!(
            workspace.pane_accepts_external_drop(PaneSlot::Right, cx),
            "connected remote pane with path must accept external drops"
        );
        workspace.begin_external_drop(
            PaneSlot::Right,
            &[std::path::PathBuf::from("/tmp/external-report.txt")],
            cx,
        );
        assert!(
            workspace.transfer_drawer.open,
            "external upload must open transfer drawer"
        );
    });
    let command = channels
        .command_rx
        .try_recv()
        .expect("single external file drop must emit StartTransfer");
    match command {
        AppCommand::StartTransfer(transfer) => {
            assert_eq!(transfer.direction, TransferDirection::Upload);
            assert_eq!(
                transfer.sources,
                vec![TransferEndpoint::Local(LocalPath::new(
                    "/tmp/external-report.txt"
                ))]
            );
            assert_eq!(
                transfer.destination,
                TransferEndpoint::Remote(RemotePath::new(format!(
                    "{TEST_REMOTE_ROOT}/external-report.txt"
                )))
            );
        }
        other => panic!("expected StartTransfer, got {other:?}"),
    }

    // 2. Single external directory targets `<remote_root>` directly.
    let drop_dir =
        std::env::temp_dir().join(format!("macsftp-external-drop-dir-{}", std::process::id()));
    std::fs::create_dir_all(&drop_dir).expect("create temp drop directory");
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_external_drop(PaneSlot::Right, std::slice::from_ref(&drop_dir), cx);
    });
    let command = channels
        .command_rx
        .try_recv()
        .expect("directory external drop must emit StartTransfer");
    match command {
        AppCommand::StartTransfer(transfer) => {
            assert_eq!(transfer.direction, TransferDirection::Upload);
            assert_eq!(
                transfer.destination,
                TransferEndpoint::Remote(RemotePath::new(TEST_REMOTE_ROOT))
            );
        }
        other => panic!("expected StartTransfer, got {other:?}"),
    }
    std::fs::remove_dir_all(&drop_dir).expect("remove temp drop directory");

    // 3. Multiple external files deduplicate identical paths and target `<remote_root>`.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_external_drop(
            PaneSlot::Right,
            &[
                std::path::PathBuf::from("/tmp/one.txt"),
                std::path::PathBuf::from("/tmp/two.txt"),
                std::path::PathBuf::from("/tmp/one.txt"),
            ],
            cx,
        );
    });
    let command = channels
        .command_rx
        .try_recv()
        .expect("multi-file external drop must emit StartTransfer");
    match command {
        AppCommand::StartTransfer(transfer) => {
            assert_eq!(transfer.direction, TransferDirection::Upload);
            assert_eq!(
                transfer.sources,
                vec![
                    TransferEndpoint::Local(LocalPath::new("/tmp/one.txt")),
                    TransferEndpoint::Local(LocalPath::new("/tmp/two.txt")),
                ]
            );
            assert_eq!(
                transfer.destination,
                TransferEndpoint::Remote(RemotePath::new(TEST_REMOTE_ROOT))
            );
        }
        other => panic!("expected StartTransfer, got {other:?}"),
    }
}

#[gpui_kit::test]
fn external_drop_onto_local_pane_starts_local_copy(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let expected_local_dir = workspace.read_with(&cx, |workspace, cx| {
        assert!(
            workspace.pane_accepts_external_drop(PaneSlot::Left, cx),
            "left local pane with path must accept external drops"
        );
        workspace
            .left_tab()
            .and_then(|tab| tab.local())
            .and_then(|local| local.path.clone())
            .expect("left tab has default local path")
    });

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_external_drop(
            PaneSlot::Left,
            &[std::path::PathBuf::from("/tmp/finder-notes.md")],
            cx,
        );
        assert!(workspace.transfer_drawer.open);
    });

    let command = channels
        .command_rx
        .try_recv()
        .expect("external drop onto local pane must emit LocalCopy StartTransfer");
    match command {
        AppCommand::StartTransfer(transfer) => {
            assert_eq!(transfer.direction, TransferDirection::LocalCopy);
            assert_eq!(
                transfer.sources,
                vec![TransferEndpoint::Local(LocalPath::new(
                    "/tmp/finder-notes.md"
                ))]
            );
            assert_eq!(
                transfer.destination,
                TransferEndpoint::Local(LocalPath::new(
                    std::path::Path::new(expected_local_dir.as_str())
                        .join("finder-notes.md")
                        .display()
                        .to_string()
                ))
            );
        }
        other => panic!("expected LocalCopy StartTransfer, got {other:?}"),
    }
}

#[gpui_kit::test]
fn external_drop_onto_empty_or_disconnected_pane_shows_status_without_command(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    // 1. Default right pane is Empty.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert!(!workspace.pane_accepts_external_drop(PaneSlot::Right, cx));
        workspace.begin_external_drop(
            PaneSlot::Right,
            &[std::path::PathBuf::from("/tmp/dropped.txt")],
            cx,
        );
        assert!(
            workspace
                .status_message
                .as_ref()
                .is_some_and(|line| line.message.contains("before dropping files")),
            "dropping onto Empty pane must explain how to prepare the pane"
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "dropping onto Empty pane must not emit a command"
    );

    // 2. Disconnected remote tab on the right pane.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert!(!workspace.pane_accepts_external_drop(PaneSlot::Right, cx));
        workspace.begin_external_drop(
            PaneSlot::Right,
            &[std::path::PathBuf::from("/tmp/dropped.txt")],
            cx,
        );
        assert!(
            workspace.status_message.as_ref().is_some_and(|line| line
                .message
                .contains("Connect to the server before uploading")),
            "dropping onto disconnected remote pane must prompt to connect"
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "dropping onto disconnected remote pane must not emit a command"
    );
}

#[gpui_kit::test]
fn external_drop_filters_unsafe_paths_and_respects_overlays_and_settings(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);

    // 1. Unsafe bidi / control paths are rejected without emitting a transfer.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.begin_external_drop(
            PaneSlot::Left,
            &[
                std::path::PathBuf::from("/tmp/bad\u{202E}name.txt"),
                std::path::PathBuf::from("/tmp/bad\nname.txt"),
            ],
            cx,
        );
        assert!(
            workspace
                .status_message
                .as_ref()
                .is_some_and(|line| line.message.contains("no usable paths")),
            "all-unsafe external paths must surface a clear status message"
        );
    });
    assert!(channels.command_rx.try_recv().is_err());

    // 2. Settings surface blocks external drops.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.surface = WorkspaceSurface::Settings;
        assert!(!workspace.pane_accepts_external_drop(PaneSlot::Left, cx));
        workspace.begin_external_drop(
            PaneSlot::Left,
            &[std::path::PathBuf::from("/tmp/valid.txt")],
            cx,
        );
        workspace.surface = WorkspaceSurface::Files;
    });
    assert!(channels.command_rx.try_recv().is_err());

    // 3. Blocking overlay (About) blocks external drops.
    cx.dispatch_action(ShowAbout);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert!(workspace.top_overlay(cx).is_some());
        assert!(!workspace.pane_accepts_external_drop(PaneSlot::Left, cx));
        workspace.begin_external_drop(
            PaneSlot::Left,
            &[std::path::PathBuf::from("/tmp/valid.txt")],
            cx,
        );
    });
    assert!(channels.command_rx.try_recv().is_err());
}

#[gpui_kit::test]
fn compare_selected_files_gates_selection_connection_and_diff_tool(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();

    // 1. Missing diff tool surfaces an actionable status and emits no transfer.
    {
        let _guard = crate::event_coordinator::set_diff_tool_override(Some(None), None);
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.compare_selected_files(window, cx);
            assert!(
                workspace
                    .status_message
                    .as_ref()
                    .is_some_and(|line| line.message.contains("No supported diff tool")),
                "missing diff tool must surface clear status"
            );
        });
        assert!(channels.command_rx.try_recv().is_err());
    }

    // 2. With a diff tool available, Empty right pane or non-file selection is rejected.
    let _guard = crate::event_coordinator::set_diff_tool_override(Some(Some("MockDiff")), None);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let left = workspace.left_tab_mut().expect("left tab");
        left.local_mut().expect("local").entries = vec![
            macsftp_core::LocalEntry {
                name: "dir".into(),
                path: LocalPath::new("/tmp/dir"),
                kind: FileKind::Directory,
                size: None,
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            },
            macsftp_core::LocalEntry {
                name: "a.txt".into(),
                path: LocalPath::new("/tmp/a.txt"),
                kind: FileKind::File,
                size: Some(12),
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            },
        ];
        left.selection.selected_paths = vec![EntryPath::Local(LocalPath::new("/tmp/dir"))];
        assert!(
            !workspace.can_compare_selected_files(),
            "directory selection must not enable CompareSelectedFiles"
        );
        let left = workspace.left_tab_mut().expect("left tab");
        left.selection.selected_paths = vec![EntryPath::Local(LocalPath::new("/tmp/a.txt"))];
        assert!(
            !workspace.can_compare_selected_files(),
            "Empty opposite pane must not enable CompareSelectedFiles"
        );
        workspace.compare_selected_files(window, cx);
        assert!(
            workspace
                .status_message
                .as_ref()
                .is_some_and(|line| line.message.contains("Select one file in each pane")),
            "empty right pane must prompt to select one file in each pane"
        );
    });
    assert!(channels.command_rx.try_recv().is_err());

    // 3. Disconnected remote pane on the right blocks comparison.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert!(!workspace.can_compare_selected_files());
        workspace.compare_selected_files(window, cx);
        assert!(
            workspace
                .status_message
                .as_ref()
                .is_some_and(|line| line.message.contains("Connect to the server")),
            "disconnected remote pane must prompt to connect"
        );
    });
    assert!(channels.command_rx.try_recv().is_err());
}

#[gpui_kit::test]
fn compare_selected_local_files_launches_diff_directly_without_transfers(cx: &mut TestAppContext) {
    use std::sync::{Mutex, OnceLock};

    static LOCAL_PAIR: OnceLock<Mutex<Vec<(std::path::PathBuf, std::path::PathBuf)>>> =
        OnceLock::new();
    fn recording_launcher(left: &std::path::Path, right: &std::path::Path) -> std::io::Result<()> {
        LOCAL_PAIR
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .expect("lock local pair")
            .push((left.to_path_buf(), right.to_path_buf()));
        Ok(())
    }
    LOCAL_PAIR
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .expect("clear local pair")
        .clear();
    let _guard = crate::event_coordinator::set_diff_tool_override(
        Some(Some("MockDiff")),
        Some(recording_launcher),
    );

    let dir = unique_temp_dir("compare-local-pair");
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let file_a = dir.join("left.txt");
    let file_b = dir.join("right.txt");
    std::fs::write(&file_a, b"alpha").expect("write left");
    std::fs::write(&file_b, b"beta").expect("write right");
    let left_local = LocalPath::new(file_a.to_string_lossy().into_owned());
    let right_local = LocalPath::new(file_b.to_string_lossy().into_owned());

    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let left = workspace.left_tab_mut().expect("left tab");
        left.local_mut().expect("local").entries = vec![macsftp_core::LocalEntry {
            name: "left.txt".into(),
            path: left_local.clone(),
            kind: FileKind::File,
            size: Some(5),
            permissions: None,
            modified_at: None,
            link_target: None,
            is_hidden: false,
        }];
        left.selection.selected_paths = vec![EntryPath::Local(left_local.clone())];

        let right = workspace.right_tab_mut().expect("right tab");
        right.switch_to_local(
            "Right",
            Some(LocalPath::new(dir.to_string_lossy().as_ref())),
            false,
        );
        right.local_mut().expect("right local").entries = vec![macsftp_core::LocalEntry {
            name: "right.txt".into(),
            path: right_local.clone(),
            kind: FileKind::File,
            size: Some(4),
            permissions: None,
            modified_at: None,
            link_target: None,
            is_hidden: false,
        }];
        right.selection.selected_paths = vec![EntryPath::Local(right_local.clone())];
        assert!(workspace.can_compare_selected_files());
        assert!(workspace.palette_context().can_compare_selected_files);
        cx.notify();
    });

    cx.dispatch_action(crate::app_actions::CompareSelectedFiles);
    cx.run_until_parked();
    cx.run_until_parked();

    assert!(
        channels.command_rx.try_recv().is_err(),
        "Local-to-Local comparison must not issue any StartTransfer command"
    );
    let launched = LOCAL_PAIR
        .get()
        .expect("launched mutex")
        .lock()
        .expect("lock")
        .clone();
    assert_eq!(launched, vec![(file_a, file_b)]);
    std::fs::remove_dir_all(&dir).ok();
}

#[gpui_kit::test]
fn compare_selected_remote_files_isolates_identical_names_into_left_and_right_dirs(
    cx: &mut TestAppContext,
) {
    let _guard = crate::event_coordinator::set_diff_tool_override(Some(Some("MockDiff")), None);
    let (workspace, mut cx, channels) = init_workspace(cx);

    let mut left_settings = test_settings();
    left_settings.host = "left.example.com".to_string();
    let mut right_settings = test_settings();
    right_settings.host = "right.example.com".to_string();

    let (left_id, right_id) = workspace.update_in(&mut cx, |workspace, window, cx| {
        let left_id = workspace.left_tab().expect("left").id;
        let right_id = workspace.right_tab().expect("right").id;
        workspace.connect_tab_with(left_id, left_settings, Some(ProfileId(1)), window, cx);
        workspace.connect_tab_with(right_id, right_settings, Some(ProfileId(2)), window, cx);
        (left_id, right_id)
    });
    while channels.command_rx.try_recv().is_ok() {}

    workspace.update_in(&mut cx, |workspace, window, cx| {
        for (tab_id, session_id, path) in [
            (left_id, SessionId(1), "/etc/nginx/nginx.conf"),
            (right_id, SessionId(2), "/etc/nginx/nginx.conf"),
        ] {
            workspace.handle_window_event(
                WindowEvent::TabConnected(RemoteScoped::new(
                    RemoteEventScope::new(tab_id, session_id, 1),
                    TabConnected {
                        remote_root: RemotePath::new("/etc/nginx"),
                    },
                )),
                window,
                cx,
            );
            let tab = workspace.state.find_tab_mut(tab_id).expect("tab");
            tab.remote_mut().expect("remote").pane.entries = vec![RemoteEntry {
                name: "nginx.conf".into(),
                path: RemotePath::new(path),
                kind: FileKind::File,
                size: Some(256),
                permissions: None,
                modified_at: None,
                link_target: None,
            }];
            tab.selection.selected_paths = vec![EntryPath::Remote(RemotePath::new(path))];
        }
        assert!(workspace.can_compare_selected_files());
    });
    while channels.command_rx.try_recv().is_ok() {}

    cx.dispatch_action(crate::app_actions::CompareSelectedFiles);
    cx.run_until_parked();

    let first = channels
        .command_rx
        .try_recv()
        .expect("first remote comparison download");
    let second = channels
        .command_rx
        .try_recv()
        .expect("second remote comparison download");
    assert!(channels.command_rx.try_recv().is_err());

    let extract_dest = |cmd: AppCommand| match cmd {
        AppCommand::StartTransfer(transfer) => {
            assert_eq!(transfer.direction, TransferDirection::Download);
            match transfer.destination {
                TransferEndpoint::Local(path) => path,
                other => panic!("expected Local destination, got {other:?}"),
            }
        }
        other => panic!("expected StartTransfer, got {other:?}"),
    };
    let dest_left = extract_dest(first);
    let dest_right = extract_dest(second);
    assert!(
        dest_left.as_str().ends_with("/left/nginx.conf"),
        "left download must land under /left/nginx.conf, got {}",
        dest_left.as_str()
    );
    assert!(
        dest_right.as_str().ends_with("/right/nginx.conf"),
        "right download must land under /right/nginx.conf, got {}",
        dest_right.as_str()
    );
    assert_ne!(dest_left, dest_right);
}

#[gpui_kit::test]
fn compare_large_remote_file_prompts_modal_and_handles_cancel_confirm_and_tab_clear(
    cx: &mut TestAppContext,
) {
    let _guard = crate::event_coordinator::set_diff_tool_override(Some(Some("MockDiff")), None);
    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        let left = workspace.left_tab_mut().expect("left");
        left.local_mut().expect("local").entries = vec![macsftp_core::LocalEntry {
            name: "baseline.bin".into(),
            path: LocalPath::new("/tmp/baseline.bin"),
            kind: FileKind::File,
            size: Some(1024),
            permissions: None,
            modified_at: None,
            link_target: None,
            is_hidden: false,
        }];
        left.selection.selected_paths = vec![EntryPath::Local(LocalPath::new("/tmp/baseline.bin"))];
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    let huge_size = crate::workspace::remote_edit::EDIT_SIZE_WARN_THRESHOLD + 1;
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
        let right = workspace.right_tab_mut().expect("right");
        right.remote_mut().expect("remote").pane.entries = vec![RemoteEntry {
            name: "dump.bin".into(),
            path: RemotePath::new(format!("{TEST_REMOTE_ROOT}/dump.bin")),
            kind: FileKind::File,
            size: Some(huge_size),
            permissions: None,
            modified_at: None,
            link_target: None,
        }];
        right.selection.selected_paths = vec![EntryPath::Remote(RemotePath::new(format!(
            "{TEST_REMOTE_ROOT}/dump.bin"
        )))];
    });
    while channels.command_rx.try_recv().is_ok() {}

    // 1. Triggering CompareSelectedFiles opens LargeCompareConfirm without downloading yet.
    cx.dispatch_action(crate::app_actions::CompareSelectedFiles);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::LargeCompareConfirm)
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "large comparison must wait for user confirmation"
    );

    // 2. Escape (CancelActiveModal) dismisses the modal without downloading.
    cx.dispatch_action(CancelActiveModal);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(workspace.top_overlay(cx), None);
    });
    assert!(channels.command_rx.try_recv().is_err());

    // 3. Re-opening and clearing overlays for the remote tab drops the pending modal.
    cx.dispatch_action(crate::app_actions::CompareSelectedFiles);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert!(workspace.clear_overlays_for_tab(DEFAULT_REMOTE_TAB_ID, cx));
        assert_eq!(workspace.top_overlay(cx), None);
    });

    // 4. Re-opening and confirming dispatches the remote download.
    cx.dispatch_action(crate::app_actions::CompareSelectedFiles);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.confirm_large_compare(cx);
        assert_eq!(workspace.top_overlay(cx), None);
    });
    match channels
        .command_rx
        .try_recv()
        .expect("confirming large compare must enqueue download")
    {
        AppCommand::StartTransfer(transfer) => {
            assert_eq!(transfer.direction, TransferDirection::Download);
        }
        other => panic!("expected StartTransfer, got {other:?}"),
    }
}

#[gpui_kit::test]
fn quick_look_local_file_launches_directly_and_space_coexists_with_type_select(
    cx: &mut TestAppContext,
) {
    use std::sync::{Mutex, OnceLock};

    static PREVIEWED: OnceLock<Mutex<Vec<std::path::PathBuf>>> = OnceLock::new();
    fn recording_launcher(path: &std::path::Path) -> std::io::Result<()> {
        PREVIEWED
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .expect("lock previewed")
            .push(path.to_path_buf());
        Ok(())
    }
    PREVIEWED
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .expect("clear previewed")
        .clear();
    let _guard =
        crate::event_coordinator::set_quick_look_launcher_override(Some(recording_launcher));

    let dir = unique_temp_dir("quick-look-local");
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let file_a = dir.join("my file.txt");
    let file_b = dir.join("my notes.txt");
    std::fs::write(&file_a, b"hello").expect("write file_a");
    std::fs::write(&file_b, b"world").expect("write file_b");
    let path_a = LocalPath::new(file_a.to_string_lossy().into_owned());
    let path_b = LocalPath::new(file_b.to_string_lossy().into_owned());

    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let left = workspace.left_tab_mut().expect("left tab");
        left.local_mut().expect("local").entries = vec![
            macsftp_core::LocalEntry {
                name: "my file.txt".into(),
                path: path_a.clone(),
                kind: FileKind::File,
                size: Some(5),
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            },
            macsftp_core::LocalEntry {
                name: "my notes.txt".into(),
                path: path_b.clone(),
                kind: FileKind::File,
                size: Some(5),
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            },
        ];
        left.selection.selected_paths = vec![EntryPath::Local(path_a.clone())];
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });

    // 1. Pressing Space with no active type-select prefix opens Quick Look directly.
    cx.simulate_keystrokes("space");
    cx.run_until_parked();
    cx.run_until_parked();
    assert!(
        channels.command_rx.try_recv().is_err(),
        "local Quick Look must not emit StartTransfer"
    );
    let launched = PREVIEWED
        .get()
        .expect("previewed mutex")
        .lock()
        .expect("lock")
        .clone();
    assert_eq!(launched, vec![file_a.clone()]);

    // 2. Typing "my n" (with a space inside the active type-select window) keeps
    // type-select working and does not trigger Quick Look.
    PREVIEWED
        .get()
        .expect("previewed mutex")
        .lock()
        .expect("lock")
        .clear();
    cx.simulate_keystrokes("m y space n");
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        let selected = &workspace
            .left_tab()
            .expect("left tab")
            .selection
            .selected_paths;
        assert_eq!(selected, &vec![EntryPath::Local(path_b.clone())]);
    });
    assert!(
        PREVIEWED
            .get()
            .expect("previewed mutex")
            .lock()
            .expect("lock")
            .is_empty(),
        "space inside an active type-select prefix must not trigger Quick Look"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[gpui_kit::test]
fn quick_look_rejects_directories_multi_select_and_disconnected_remote(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        let left = workspace.left_tab_mut().expect("left");
        left.local_mut().expect("local").entries = vec![
            macsftp_core::LocalEntry {
                name: "folder".into(),
                path: LocalPath::new("/tmp/folder"),
                kind: FileKind::Directory,
                size: None,
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            },
            macsftp_core::LocalEntry {
                name: "a.txt".into(),
                path: LocalPath::new("/tmp/a.txt"),
                kind: FileKind::File,
                size: Some(4),
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            },
            macsftp_core::LocalEntry {
                name: "b.txt".into(),
                path: LocalPath::new("/tmp/b.txt"),
                kind: FileKind::File,
                size: Some(4),
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            },
        ];
        left.selection.selected_paths = vec![EntryPath::Local(LocalPath::new("/tmp/folder"))];
        workspace.quick_look_selection(window, cx);
        assert!(
            workspace
                .status_message
                .as_ref()
                .is_some_and(|line| line.message.contains("Select a single file")),
            "directory selection must prompt for a single file"
        );

        let left = workspace.left_tab_mut().expect("left");
        left.selection.selected_paths = vec![
            EntryPath::Local(LocalPath::new("/tmp/a.txt")),
            EntryPath::Local(LocalPath::new("/tmp/b.txt")),
        ];
        workspace.quick_look_selection(window, cx);
        assert!(
            workspace
                .status_message
                .as_ref()
                .is_some_and(|line| line.message.contains("Select a single file")),
            "multi-selection must prompt for a single file"
        );

        connect_right_with(workspace, test_settings(), None, window, cx);
        workspace.focus_pane(PaneSlot::Right, window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.quick_look_selection(window, cx);
        assert!(
            workspace
                .status_message
                .as_ref()
                .is_some_and(|line| line.message.contains("Connect to the server")),
            "disconnected remote pane must prompt to connect"
        );
    });
    assert!(channels.command_rx.try_recv().is_err());
}

#[gpui_kit::test]
fn quick_look_remote_file_downloads_and_prompts_above_twenty_mib(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
        workspace.focus_pane(PaneSlot::Right, window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    let large_size = crate::workspace::file_ops::PREVIEW_SIZE_WARN_THRESHOLD + 1;
    let small_path = RemotePath::new(format!("{TEST_REMOTE_ROOT}/readme.md"));
    let large_path = RemotePath::new(format!("{TEST_REMOTE_ROOT}/video.mov"));
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
        let right = workspace.right_tab_mut().expect("right");
        right.remote_mut().expect("remote").pane.entries = vec![
            RemoteEntry {
                name: "readme.md".into(),
                path: small_path.clone(),
                kind: FileKind::File,
                size: Some(2048),
                permissions: None,
                modified_at: None,
                link_target: None,
            },
            RemoteEntry {
                name: "video.mov".into(),
                path: large_path.clone(),
                kind: FileKind::File,
                size: Some(large_size),
                permissions: None,
                modified_at: None,
                link_target: None,
            },
        ];
        right.selection.selected_paths = vec![EntryPath::Remote(small_path.clone())];
    });
    while channels.command_rx.try_recv().is_ok() {}

    // 1. Small remote file starts preview download immediately into previews_dir.
    cx.dispatch_action(crate::app_actions::QuickLookSelection);
    cx.run_until_parked();
    match channels
        .command_rx
        .try_recv()
        .expect("small remote Quick Look must enqueue Download")
    {
        AppCommand::StartTransfer(transfer) => {
            assert_eq!(transfer.direction, TransferDirection::Download);
            match transfer.destination {
                TransferEndpoint::Local(path) => {
                    assert!(
                        path.as_str().contains("/previews/")
                            && path.as_str().ends_with("/readme.md"),
                        "preview must download under previews_dir, got {}",
                        path.as_str()
                    );
                }
                other => panic!("expected Local destination, got {other:?}"),
            }
        }
        other => panic!("expected StartTransfer, got {other:?}"),
    }

    // 2. Remote file above 20 MiB opens LargePreviewConfirm modal without downloading.
    workspace.update_in(&mut cx, |workspace, _window, _cx| {
        let right = workspace.right_tab_mut().expect("right");
        right.selection.selected_paths = vec![EntryPath::Remote(large_path.clone())];
    });
    cx.dispatch_action(crate::app_actions::QuickLookSelection);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::LargePreviewConfirm)
        );
    });
    assert!(channels.command_rx.try_recv().is_err());

    // 3. Escape dismisses the modal without downloading.
    cx.dispatch_action(CancelActiveModal);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(workspace.top_overlay(cx), None);
    });
    assert!(channels.command_rx.try_recv().is_err());

    // 4. Re-opening and clearing overlays for the tab drops the modal.
    cx.dispatch_action(crate::app_actions::QuickLookSelection);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert!(workspace.clear_overlays_for_tab(DEFAULT_REMOTE_TAB_ID, cx));
        assert_eq!(workspace.top_overlay(cx), None);
    });

    // 5. Re-opening and pressing Return confirms and dispatches the download.
    cx.dispatch_action(crate::app_actions::QuickLookSelection);
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(workspace.top_overlay(cx), None);
    });
    match channels
        .command_rx
        .try_recv()
        .expect("confirming large preview must enqueue Download")
    {
        AppCommand::StartTransfer(transfer) => {
            assert_eq!(transfer.direction, TransferDirection::Download);
        }
        other => panic!("expected StartTransfer, got {other:?}"),
    }
}

#[gpui_kit::test]
fn chmod_modal_prefills_syncs_bits_octal_validates_and_dispatches_remote_fs_op(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
        workspace.focus_pane(PaneSlot::Right, window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    let file_path = RemotePath::new(format!("{TEST_REMOTE_ROOT}/deploy.sh"));
    let dir_path = RemotePath::new(format!("{TEST_REMOTE_ROOT}/scripts"));
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope,
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
        let right = workspace.right_tab_mut().expect("right");
        right.remote_mut().expect("remote").pane.entries = vec![
            RemoteEntry {
                name: "deploy.sh".into(),
                path: file_path.clone(),
                kind: FileKind::File,
                size: Some(64),
                permissions: Some(0o100_644),
                modified_at: None,
                link_target: None,
            },
            RemoteEntry {
                name: "scripts".into(),
                path: dir_path.clone(),
                kind: FileKind::Directory,
                size: None,
                permissions: Some(0o040_755),
                modified_at: None,
                link_target: None,
            },
        ];
        right.selection.selected_paths = vec![EntryPath::Remote(file_path.clone())];
    });
    while channels.command_rx.try_recv().is_ok() {}

    // 1. Open ChmodModal on single file: prefills 644, no recursive toggle.
    cx.dispatch_action(crate::app_actions::ChangePermissions);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::ChmodModal)
        );
        let state = workspace
            .modal_inputs
            .chmod_modal
            .as_ref()
            .expect("chmod modal open");
        assert_eq!(state.mode, 0o644);
        assert_eq!(state.octal_input.value(), "644");
        assert!(!state.has_directories);

        // Toggle owner execute bit -> 744.
        workspace.toggle_chmod_bit(0o100, cx);
        let state = workspace
            .modal_inputs
            .chmod_modal
            .as_ref()
            .expect("chmod modal open");
        assert_eq!(state.mode, 0o744);
        assert_eq!(state.octal_input.value(), "744");

        // Special bits (4755) are rejected and block submission.
        workspace.update_chmod_octal_input("4755".to_string());
        assert!(
            workspace
                .modal_inputs
                .chmod_modal
                .as_ref()
                .expect("chmod modal")
                .error
                .is_some()
        );
        workspace.submit_chmod_modal(window, cx);
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::ChmodModal),
            "invalid octal must keep ChmodModal open"
        );

        // Leading-zero 4-digit 0755 is accepted and dispatches FsOp::SetPermissions.
        workspace.update_chmod_octal_input("0755".to_string());
        let state = workspace
            .modal_inputs
            .chmod_modal
            .as_ref()
            .expect("chmod modal");
        assert_eq!(state.mode, 0o755);
        assert!(state.error.is_none());
        workspace.submit_chmod_modal(window, cx);
        assert_eq!(workspace.top_overlay(cx), None);
    });

    match channels
        .command_rx
        .try_recv()
        .expect("submitting chmod modal must dispatch AppCommand::Fs")
    {
        AppCommand::Fs(cmd) => match cmd.op {
            macsftp_core::FsOp::SetPermissions {
                entries,
                mode,
                recursive,
            } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].path, macsftp_core::FsPath::Remote(file_path));
                assert_eq!(mode, 0o755);
                assert!(!recursive);
            }
            other => panic!("expected FsOp::SetPermissions, got {other:?}"),
        },
        other => panic!("expected AppCommand::Fs, got {other:?}"),
    }

    // 2. Directory selection exposes recursive toggle, clears on tab overlay clear,
    //    and dispatches recursive=true when toggled.
    workspace.update_in(&mut cx, |workspace, _window, _cx| {
        let right = workspace.right_tab_mut().expect("right");
        right.selection.selected_paths = vec![EntryPath::Remote(dir_path.clone())];
    });
    cx.dispatch_action(crate::app_actions::ChangePermissions);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert!(
            workspace
                .modal_inputs
                .chmod_modal
                .as_ref()
                .expect("chmod modal")
                .has_directories
        );
        assert!(workspace.clear_overlays_for_tab(DEFAULT_REMOTE_TAB_ID, cx));
        assert_eq!(workspace.top_overlay(cx), None);
    });

    cx.dispatch_action(crate::app_actions::ChangePermissions);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.toggle_chmod_recursive(cx);
        workspace.update_chmod_octal_input("750".to_string());
        workspace.submit_chmod_modal(window, cx);
    });
    match channels
        .command_rx
        .try_recv()
        .expect("submitting recursive chmod must dispatch AppCommand::Fs")
    {
        AppCommand::Fs(cmd) => match cmd.op {
            macsftp_core::FsOp::SetPermissions {
                entries,
                mode,
                recursive,
            } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].path, macsftp_core::FsPath::Remote(dir_path));
                assert!(entries[0].is_dir);
                assert_eq!(mode, 0o750);
                assert!(recursive);
            }
            other => panic!("expected FsOp::SetPermissions, got {other:?}"),
        },
        other => panic!("expected AppCommand::Fs, got {other:?}"),
    }
}

#[gpui_kit::test]
fn chmod_modal_updates_local_file_permissions_and_rejects_symlinks_and_escape(
    cx: &mut TestAppContext,
) {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = unique_temp_dir("chmod-local-ui");
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let file = dir.join("script.sh");
    let link = dir.join("script-link");
    std::fs::write(&file, b"#!/bin/sh\n").expect("write script");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).expect("set 0644");
    std::os::unix::fs::symlink(&file, &link).expect("create symlink");
    let file_local = LocalPath::new(file.to_string_lossy().into_owned());
    let link_local = LocalPath::new(link.to_string_lossy().into_owned());

    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let left = workspace.left_tab_mut().expect("left tab");
        left.local_mut().expect("local").entries = vec![
            macsftp_core::LocalEntry {
                name: "script.sh".into(),
                path: file_local.clone(),
                kind: FileKind::File,
                size: Some(10),
                permissions: Some(0o644),
                modified_at: None,
                link_target: None,
                is_hidden: false,
            },
            macsftp_core::LocalEntry {
                name: "script-link".into(),
                path: link_local.clone(),
                kind: FileKind::Symlink,
                size: None,
                permissions: None,
                modified_at: None,
                link_target: Some(file_local.clone()),
                is_hidden: false,
            },
        ];
        left.selection.selected_paths = vec![EntryPath::Local(link_local.clone())];
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });

    // 1. Direct symlink selection is refused with clear status message.
    cx.dispatch_action(crate::app_actions::ChangePermissions);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(workspace.top_overlay(cx), None);
        assert!(
            workspace
                .status_message
                .as_ref()
                .is_some_and(|line| line.message.contains("Symbolic link")),
            "direct symlink chmod must surface clear status"
        );
    });

    // 2. Selecting regular file opens ChmodModal; Escape dismisses without changing mode.
    workspace.update_in(&mut cx, |workspace, _window, _cx| {
        workspace
            .left_tab_mut()
            .expect("left tab")
            .selection
            .selected_paths = vec![EntryPath::Local(file_local.clone())];
    });
    cx.dispatch_action(crate::app_actions::ChangePermissions);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::ChmodModal)
        );
    });
    cx.dispatch_action(CancelActiveModal);
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, cx| {
        assert_eq!(workspace.top_overlay(cx), None);
    });
    assert_eq!(
        std::fs::metadata(&file)
            .expect("stat file")
            .permissions()
            .mode()
            & 0o777,
        0o644
    );

    // 3. Re-opening and applying 755 updates the local file permissions on disk.
    cx.dispatch_action(crate::app_actions::ChangePermissions);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.update_chmod_octal_input("755".to_string());
        workspace.submit_chmod_modal(window, cx);
    });
    cx.run_until_parked();
    cx.run_until_parked();

    assert!(
        channels.command_rx.try_recv().is_err(),
        "local chmod runs on background executor without sending remote AppCommand::Fs"
    );
    assert_eq!(
        std::fs::metadata(&file)
            .expect("stat file after chmod")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn directory_search_remote_streams_ignores_stale_reveals_hit_and_cancels(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
        workspace.focus_pane(PaneSlot::Right, window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope.clone(),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}

    // 1. Open modal and start remote search.
    cx.dispatch_action(crate::app_actions::SearchDirectory);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::DirectorySearchModal)
        );
        workspace.update_directory_search_query("*.conf".to_string());
        workspace.start_directory_search(cx);
    });

    let search_id = match channels
        .command_rx
        .try_recv()
        .expect("start_directory_search must dispatch SearchRemoteDir")
    {
        AppCommand::SearchRemoteDir(cmd) => {
            assert_eq!(cmd.tab_id, DEFAULT_REMOTE_TAB_ID);
            assert_eq!(cmd.pattern, "*.conf");
            cmd.search_id
        }
        other => panic!("expected SearchRemoteDir, got {other:?}"),
    };

    let target_parent = RemotePath::new(format!("{TEST_REMOTE_ROOT}/etc"));
    let target_file = RemotePath::new(format!("{TEST_REMOTE_ROOT}/etc/app.conf"));
    let hit_entry = RemoteEntry {
        name: "app.conf".into(),
        path: target_file.clone(),
        kind: FileKind::File,
        size: Some(128),
        permissions: Some(0o644),
        modified_at: None,
        link_target: None,
    };

    // 2. Stale search_id batch is ignored; matching search_id batch + completed populates hits.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteSearchBatch(RemoteScoped::new(
                scope.clone(),
                macsftp_core::RemoteSearchBatch {
                    search_id: macsftp_core::DirectorySearchId(search_id.0 + 99),
                    hits: vec![macsftp_core::RemoteSearchHit {
                        entry: hit_entry.clone(),
                        relative_parent: "stale".into(),
                    }],
                    scanned_dirs: 1,
                    skipped_dirs: 0,
                },
            )),
            window,
            cx,
        );
        assert!(
            workspace
                .modal_inputs
                .directory_search
                .as_ref()
                .expect("modal open")
                .hits
                .is_empty(),
            "stale search_id must be ignored"
        );

        workspace.handle_window_event(
            WindowEvent::RemoteSearchBatch(RemoteScoped::new(
                scope.clone(),
                macsftp_core::RemoteSearchBatch {
                    search_id,
                    hits: vec![macsftp_core::RemoteSearchHit {
                        entry: hit_entry.clone(),
                        relative_parent: "etc".into(),
                    }],
                    scanned_dirs: 3,
                    skipped_dirs: 0,
                },
            )),
            window,
            cx,
        );
        workspace.handle_window_event(
            WindowEvent::RemoteSearchCompleted(RemoteScoped::new(
                scope.clone(),
                macsftp_core::RemoteSearchCompleted {
                    search_id,
                    scanned_dirs: 3,
                    skipped_dirs: 0,
                    matched_count: 1,
                    truncated: false,
                },
            )),
            window,
            cx,
        );
        let state = workspace
            .modal_inputs
            .directory_search
            .as_ref()
            .expect("modal open");
        assert!(!state.searching);
        assert_eq!(state.hits.len(), 1);

        // 3. Activating hit navigates to parent and highlights target when RemoteDirLoaded arrives.
        workspace.activate_directory_search_hit(0, window, cx);
        assert_eq!(workspace.top_overlay(cx), None);
    });

    match channels
        .command_rx
        .try_recv()
        .expect("activating remote file hit must request parent ReadRemoteDir")
    {
        AppCommand::ReadRemoteDir { tab_id, path } => {
            assert_eq!(tab_id, DEFAULT_REMOTE_TAB_ID);
            assert_eq!(path, target_parent);
        }
        other => panic!("expected ReadRemoteDir, got {other:?}"),
    }

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::RemoteDirLoaded(RemoteScoped::new(
                scope.clone(),
                macsftp_core::RemoteDirSnapshot {
                    path: target_parent.clone(),
                    entries: vec![hit_entry.clone()],
                },
            )),
            window,
            cx,
        );
        assert_eq!(
            workspace
                .right_tab()
                .expect("right tab")
                .selection
                .selected_paths,
            vec![EntryPath::Remote(target_file.clone())],
            "RemoteDirLoaded must select the pending reveal target"
        );
    });

    // 4. Escape while searching sends CancelRemoteSearch.
    cx.dispatch_action(crate::app_actions::SearchDirectory);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.update_directory_search_query("*.log".to_string());
        workspace.start_directory_search(cx);
    });
    let second_id = match channels.command_rx.try_recv().expect("second search") {
        AppCommand::SearchRemoteDir(cmd) => cmd.search_id,
        other => panic!("expected SearchRemoteDir, got {other:?}"),
    };
    cx.dispatch_action(CancelActiveModal);
    cx.run_until_parked();
    match channels
        .command_rx
        .try_recv()
        .expect("Escape must cancel in-flight remote search")
    {
        AppCommand::CancelRemoteSearch { tab_id, search_id } => {
            assert_eq!(tab_id, DEFAULT_REMOTE_TAB_ID);
            assert_eq!(search_id, second_id);
        }
        other => panic!("expected CancelRemoteSearch, got {other:?}"),
    }

    // 5. clear_overlays_for_tab while searching closes modal and sends CancelRemoteSearch.
    cx.dispatch_action(crate::app_actions::SearchDirectory);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.update_directory_search_query("*.txt".to_string());
        workspace.start_directory_search(cx);
    });
    let third_id = match channels.command_rx.try_recv().expect("third search") {
        AppCommand::SearchRemoteDir(cmd) => cmd.search_id,
        other => panic!("expected SearchRemoteDir, got {other:?}"),
    };
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert!(workspace.clear_overlays_for_tab(DEFAULT_REMOTE_TAB_ID, cx));
        assert_eq!(workspace.top_overlay(cx), None);
    });
    match channels
        .command_rx
        .try_recv()
        .expect("clear_overlays_for_tab must cancel in-flight remote search")
    {
        AppCommand::CancelRemoteSearch { tab_id, search_id } => {
            assert_eq!(tab_id, DEFAULT_REMOTE_TAB_ID);
            assert_eq!(search_id, third_id);
        }
        other => panic!("expected CancelRemoteSearch, got {other:?}"),
    }
}

#[gpui_kit::test]
fn directory_search_local_runs_in_background_and_reveals_nested_file(cx: &mut TestAppContext) {
    let root = unique_temp_dir("local-search-ui");
    let nested_dir = root.join("sub/deep");
    std::fs::create_dir_all(&nested_dir).expect("create nested dir");
    let target = nested_dir.join("notes.md");
    std::fs::write(&target, b"# hello\n").expect("write notes.md");

    let root_local = LocalPath::new(root.to_string_lossy().into_owned());
    let nested_local = LocalPath::new(nested_dir.to_string_lossy().into_owned());
    let target_local = LocalPath::new(target.to_string_lossy().into_owned());

    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let left_id = workspace.left_tab().expect("left tab").id;
        workspace.set_tab_local_path(left_id, root_local.clone(), window, cx);
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });
    cx.run_until_parked();

    cx.dispatch_action(crate::app_actions::SearchDirectory);
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::DirectorySearchModal)
        );
        workspace.update_directory_search_query("*.md".to_string());
        workspace.start_directory_search(cx);
    });
    cx.run_until_parked();
    cx.run_until_parked();

    assert!(
        channels.command_rx.try_recv().is_err(),
        "local search must run on background executor without SFTP runtime commands"
    );

    workspace.update_in(&mut cx, |workspace, window, cx| {
        let state = workspace
            .modal_inputs
            .directory_search
            .as_ref()
            .expect("modal open");
        assert!(!state.searching);
        assert_eq!(state.hits.len(), 1);
        assert_eq!(state.hits[0].name, "notes.md");
        assert_eq!(state.hits[0].relative_parent, "sub/deep");
        workspace.activate_directory_search_hit(0, window, cx);
    });
    cx.run_until_parked();
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        let left = workspace.left_tab().expect("left tab");
        assert_eq!(
            left.local().expect("local").path.as_ref(),
            Some(&nested_local)
        );
        assert_eq!(
            left.selection.selected_paths,
            vec![EntryPath::Local(target_local.clone())]
        );
    });
    let _ = std::fs::remove_dir_all(&root);
}

#[gpui_kit::test]
fn transfer_pause_resume_actions_and_settings_bandwidth_limits_dispatch_commands(
    cx: &mut TestAppContext,
) {
    use macsftp_core::{
        TransferBandwidthLimits, TransferEvent, TransferPlan, TransferPlanId, TransferPlanProgress,
        TransferPlanSnapshot, TransferPlanState, TransferProgress,
    };

    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();
    while channels.command_rx.try_recv().is_ok() {}

    // 1. Seed a running transfer plan in SharedTransfers and verify Pause/Resume commands.
    let plan_id = TransferPlanId(42);
    let root_id = TransferId(420);
    let child_id = TransferId(421);
    let now = Timestamp::from_secs_since_epoch(100);
    let root_job = TransferJob {
        id: root_id,
        direction: TransferDirection::Download,
        source: TransferEndpoint::Remote(RemotePath::new("/srv/archive.tar")),
        destination: TransferEndpoint::Local(LocalPath::new("/tmp/archive.tar")),
        state: TransferState::Planning,
        metadata_policy: MetadataPolicy::default(),
        conflict_policy: ConflictPolicy::OverwriteAll,
        warnings: Vec::new(),
        created_at: now,
    };
    let child_job = TransferJob {
        id: child_id,
        state: TransferState::Queued,
        ..root_job.clone()
    };
    cx.update(|_window, cx| {
        cx.apply_transfer_event(
            &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot {
                plan: TransferPlan {
                    id: plan_id,
                    root_job_id: root_id,
                    source_root: root_job.source.clone(),
                    destination_root: root_job.destination.clone(),
                    remote_connection_key: None,
                    state: TransferPlanState::Planning,
                    planned_count: 1,
                    total_bytes: Some(2_000_000),
                    child_jobs: Vec::new(),
                    conflict_policy: ConflictPolicy::OverwriteAll,
                },
                root_job,
            })),
            now,
        );
        cx.apply_transfer_event(
            &TransferEvent::PlanProgress(TransferPlanProgress {
                plan_id,
                planned_count: 1,
                total_bytes: Some(2_000_000),
                child_jobs: vec![child_job],
            }),
            now,
        );
        cx.apply_transfer_event(&TransferEvent::PlanCompleted { plan_id }, now);
        cx.apply_transfer_event(
            &TransferEvent::Progress(TransferProgress {
                transfer_id: child_id,
                bytes_done: 500_000,
                bytes_total: Some(2_000_000),
            }),
            now,
        );
    });

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.pause_transfer_job(child_id, cx);
    });
    assert_eq!(
        channels.command_rx.try_recv().ok(),
        Some(AppCommand::PauseTransferPlan { plan_id })
    );

    // Applying PlanPaused clears rate sampler and keeps just_finished_plan == None.
    cx.update(|_window, cx| {
        assert!(cx.apply_transfer_event(&TransferEvent::PlanPaused { plan_id }, now));
        assert_eq!(cx.transfers().just_finished_plan, None);
        assert!(cx.transfers().has_paused());
    });

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.resume_transfer_job(child_id, cx);
    });
    assert_eq!(
        channels.command_rx.try_recv().ok(),
        Some(AppCommand::ResumeTransferPlan { plan_id })
    );

    // Global PauseAllTransfers / ResumeAllTransfers actions dispatch cleanly.
    cx.dispatch_action(crate::app_actions::PauseAllTransfers);
    cx.run_until_parked();
    assert_eq!(
        channels.command_rx.try_recv().ok(),
        Some(AppCommand::PauseAllTransfers)
    );

    cx.dispatch_action(crate::app_actions::ResumeAllTransfers);
    cx.run_until_parked();
    assert_eq!(
        channels.command_rx.try_recv().ok(),
        Some(AppCommand::ResumeAllTransfers)
    );

    // 2. Settings → General bandwidth limits validate, persist, and dispatch live command.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace
            .settings
            .upload_limit_input
            .set_value("abc".to_string());
        workspace
            .settings
            .download_limit_input
            .set_value("1024".to_string());
        workspace.commit_bandwidth_limits(cx);
        assert!(
            workspace.config_error.is_some(),
            "non-numeric bandwidth limit must surface inline config_error"
        );
    });
    assert!(
        channels.command_rx.try_recv().is_err(),
        "invalid bandwidth input must not dispatch SetTransferBandwidthLimits"
    );

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace
            .settings
            .upload_limit_input
            .set_value("512".to_string());
        workspace
            .settings
            .download_limit_input
            .set_value("0".to_string());
        workspace.commit_bandwidth_limits(cx);
        assert!(workspace.config_error.is_none());
        let saved = cx.resources().config.config().transfer_bandwidth_limits;
        assert_eq!(saved.upload_kbps, Some(512));
        assert_eq!(saved.download_kbps, None);
    });
    assert_eq!(
        channels.command_rx.try_recv().ok(),
        Some(AppCommand::SetTransferBandwidthLimits(
            TransferBandwidthLimits {
                upload_bytes_per_sec: Some(512 * 1024),
                download_bytes_per_sec: None,
            }
        ))
    );
}

#[gpui_kit::test]
fn settings_transfer_exclude_patterns_persist_and_propagate_to_user_transfers(
    cx: &mut TestAppContext,
) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    cx.run_until_parked();
    while channels.command_rx.try_recv().is_ok() {}

    // 1. Invalid nested path is rejected with inline config_error.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace
            .settings
            .exclude_pattern_input
            .set_value("src/nested".to_string());
        workspace.add_transfer_exclude_pattern(cx);
        assert!(
            workspace.config_error.is_some(),
            "nested path pattern must surface inline config_error"
        );
        assert!(
            cx.resources()
                .config
                .config()
                .transfer_exclude_patterns
                .is_empty()
        );
    });

    // 2. Comma-separated input + preset addition + removal persist cleanly.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace
            .settings
            .exclude_pattern_input
            .set_value("*.log, .DS_Store".to_string());
        workspace.add_transfer_exclude_pattern(cx);
        assert!(workspace.config_error.is_none());
        assert!(workspace.settings.exclude_pattern_input.value().is_empty());

        workspace.add_transfer_exclude_preset("node_modules/", cx);
        assert_eq!(
            cx.resources().config.config().transfer_exclude_patterns,
            vec!["*.log", ".DS_Store", "node_modules/"]
        );

        workspace.remove_transfer_exclude_pattern(1, cx);
        assert_eq!(
            cx.resources().config.config().transfer_exclude_patterns,
            vec!["*.log", "node_modules/"]
        );
    });

    // 3. User-initiated upload carries the configured exclude_patterns snapshot.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        connect_right_with(workspace, test_settings(), None, window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}

    let scope = RemoteEventScope::new(DEFAULT_REMOTE_TAB_ID, SessionId(1), 1);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.handle_window_event(
            WindowEvent::TabConnected(RemoteScoped::new(
                scope.clone(),
                TabConnected {
                    remote_root: RemotePath::new(TEST_REMOTE_ROOT),
                },
            )),
            window,
            cx,
        );
    });
    while channels.command_rx.try_recv().is_ok() {}

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let left_id = workspace.left_tab().expect("left tab").id;
        workspace.begin_upload_between(
            left_id,
            DEFAULT_REMOTE_TAB_ID,
            vec![LocalPath::new("/tmp/project")],
            cx,
        );
    });
    match channels
        .command_rx
        .try_recv()
        .expect("upload must dispatch StartTransfer")
    {
        AppCommand::StartTransfer(cmd) => {
            assert_eq!(cmd.exclude_patterns, vec!["*.log", "node_modules/"]);
        }
        other => panic!("expected StartTransfer, got {other:?}"),
    }
}

#[gpui_kit::test]
fn window_chrome_toolbar_triggers_palette_profiles_and_settings(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    let palette_trigger = cx
        .debug_bounds("window-command-palette-trigger")
        .expect("window command palette trigger must render");
    cx.simulate_click(palette_trigger.center(), gpui_kit::Modifiers::default());
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.palette.open,
            "clicking toolbar pill must open command palette"
        );
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.close_command_palette(window, cx);
    });
    cx.run_until_parked();

    let profiles_button = cx
        .debug_bounds("window-profiles")
        .expect("window profiles button must render");
    cx.simulate_click(profiles_button.center(), gpui_kit::Modifiers::default());
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.surface, WorkspaceSurface::Settings);
        assert_eq!(workspace.settings.section, SettingsSection::Profiles);
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.leave_settings(window, cx);
    });
    cx.run_until_parked();

    let settings_button = cx
        .debug_bounds("window-settings")
        .expect("window settings button must render");
    cx.simulate_click(settings_button.center(), gpui_kit::Modifiers::default());
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(workspace.surface, WorkspaceSurface::Settings);
        assert_eq!(workspace.settings.section, SettingsSection::General);
    });
}

#[gpui_kit::test]
fn directory_search_arrow_keys_work_while_query_input_is_focused(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_directory_search_modal(window, cx);
        if let Some(state) = workspace.modal_inputs.directory_search.as_mut() {
            state.hits = (0..12)
                .map(
                    |index| crate::workspace::directory_search::DirectorySearchHit {
                        name: format!("file-{index:02}.rs"),
                        path: EntryPath::Local(LocalPath::new(format!("/tmp/file-{index:02}.rs"))),
                        kind: FileKind::File,
                        size: Some(128),
                        relative_parent: "src".to_string(),
                        is_hidden: false,
                    },
                )
                .collect();
            state.selected = 0;
        }
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("down down up");
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        let state = workspace
            .modal_inputs
            .directory_search
            .as_ref()
            .expect("directory search modal must remain open");
        assert_eq!(
            state.selected, 1,
            "down/up keys must navigate search hits while query input is focused"
        );
    });
}

#[test]
fn window_chrome_transfer_pill_prioritizes_active_failed_paused_queued_and_limits() {
    use crate::workspace::render::{WindowTransferPillTone, window_chrome_transfer_pill};

    assert!(window_chrome_transfer_pill(0, 0, 0, 0, 0, None, None).is_none());

    let limit_only =
        window_chrome_transfer_pill(0, 0, 0, 0, 0, None, Some("↑ 500 KB/s".into())).expect("limit");
    assert_eq!(limit_only.label.as_ref(), "↑ 500 KB/s");
    assert_eq!(limit_only.tone, WindowTransferPillTone::Accent);

    let waiting = window_chrome_transfer_pill(1, 0, 0, 0, 1, None, None).expect("waiting");
    assert_eq!(waiting.label.as_ref(), "Needs choice");
    assert_eq!(waiting.tone, WindowTransferPillTone::Warning);

    let active = window_chrome_transfer_pill(
        2,
        1,
        3,
        1,
        0,
        Some(2.0 * 1024.0 * 1024.0),
        Some("↓ 5 MB/s".into()),
    )
    .expect("active");
    assert!(active.label.contains("2 active"), "got {}", active.label);
    assert!(
        active.label.contains("1 failed"),
        "failed work stays visible beside active work, got {}",
        active.label
    );
    assert_eq!(active.tone, WindowTransferPillTone::Error);
    assert!(active.tooltip.contains("↓ 5 MB/s"));

    let failed = window_chrome_transfer_pill(0, 1, 0, 2, 0, None, None).expect("failed");
    assert_eq!(failed.label.as_ref(), "2 failed");
    assert_eq!(failed.tone, WindowTransferPillTone::Error);

    let paused = window_chrome_transfer_pill(0, 1, 2, 0, 0, None, None).expect("paused");
    assert_eq!(paused.label.as_ref(), "1 paused");
    assert_eq!(paused.tone, WindowTransferPillTone::Warning);

    let queued = window_chrome_transfer_pill(0, 0, 3, 0, 0, None, None).expect("queued");
    assert_eq!(queued.label.as_ref(), "3 queued");
    assert_eq!(queued.tone, WindowTransferPillTone::Accent);
}

#[gpui_kit::test]
fn window_chrome_transfer_pill_appears_when_collapsed_and_opens_drawer(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    // Idle with drawer open: pill stays hidden.
    assert!(cx.debug_bounds("window-transfer-pill").is_none());

    // Configure a bandwidth limit and collapse the drawer: pill appears clear of traffic lights.
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let mut limits = cx.resources().config.config().transfer_bandwidth_limits;
        limits.upload_kbps = Some(512);
        let _ = cx
            .resources_mut()
            .config
            .set_transfer_bandwidth_limits(limits);
        workspace.transfer_drawer.open = false;
        cx.notify();
    });
    cx.run_until_parked();

    let chrome = cx
        .debug_bounds("window-chrome")
        .expect("window chrome must render");
    let pill = cx
        .debug_bounds("window-transfer-pill")
        .expect("transfer pill must render when drawer is collapsed and limit is active");
    let palette = cx
        .debug_bounds("window-command-palette-trigger")
        .expect("palette trigger must render");
    assert!(
        pill.left() >= chrome.left() + px(crate::workspace::render::TRAFFIC_LIGHT_RESERVE)
            && pill.right() <= palette.left(),
        "transfer pill must sit between traffic lights and palette trigger: pill={pill:?} palette={palette:?} chrome={chrome:?}"
    );

    // Clicking the pill opens the transfer drawer and hides the pill.
    cx.simulate_click(pill.center(), gpui_kit::Modifiers::default());
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.transfer_drawer.open,
            "clicking transfer pill must open the transfer drawer"
        );
    });
    assert!(cx.debug_bounds("window-transfer-pill").is_none());
}

#[gpui_kit::test]
fn search_overlays_dismiss_on_scrim_click_and_stay_open_on_card_click(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();

    // 1. Command Palette: clicking inside the card keeps it open; clicking scrim closes it.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_command_palette(window, cx);
    });
    cx.run_until_parked();

    let palette_card = cx
        .debug_bounds("command-palette-card")
        .expect("command palette card must render");
    cx.simulate_click(
        gpui_kit::point(
            palette_card.left() + px(16.0),
            palette_card.top() + px(16.0),
        ),
        gpui_kit::Modifiers::default(),
    );
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.palette.open,
            "clicking inside command palette card must not close it"
        );
    });

    let palette_scrim = cx
        .debug_bounds("command-palette-scrim")
        .expect("command palette scrim must render");
    cx.simulate_click(
        gpui_kit::point(
            palette_scrim.left() + px(8.0),
            palette_scrim.top() + px(8.0),
        ),
        gpui_kit::Modifiers::default(),
    );
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            !workspace.palette.open,
            "clicking empty scrim backdrop must close command palette"
        );
    });

    // 2. Directory Search Modal: clicking inside the card keeps it open; clicking scrim closes it.
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_directory_search_modal(window, cx);
    });
    cx.run_until_parked();

    let search_card = cx
        .debug_bounds("directory-search-card")
        .expect("directory search card must render");
    cx.simulate_click(
        gpui_kit::point(search_card.left() + px(16.0), search_card.top() + px(16.0)),
        gpui_kit::Modifiers::default(),
    );
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.modal_inputs.directory_search.is_some(),
            "clicking inside directory search card must not close it"
        );
    });

    let search_scrim = cx
        .debug_bounds("directory-search-scrim")
        .expect("directory search scrim must render");
    cx.simulate_click(
        gpui_kit::point(search_scrim.left() + px(8.0), search_scrim.top() + px(8.0)),
        gpui_kit::Modifiers::default(),
    );
    cx.run_until_parked();
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace.modal_inputs.directory_search.is_none(),
            "clicking empty scrim backdrop must close directory search modal"
        );
    });
}

#[gpui_kit::test]
fn host_key_mismatch_pane_hides_retry_and_shows_fingerprints(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update(&mut cx, |workspace, cx| {
        let tab = workspace
            .right_tab_mut()
            .expect("fixture has an active right tab");
        tab.switch_to_remote("prod.example.com", false);
        let mut error = UserFacingError::new(
            ErrorCode::HostKeyMismatch,
            "Server Identity Changed",
            "The identity of prod.example.com:22 differs from the saved one.",
        );
        error.detail = Some(
            "Expected SHA256:expected-fingerprint, got SHA256:actual-fingerprint.".to_string(),
        );
        tab.remote_mut().expect("remote").connection = ConnectionState::Failed { error };
        cx.notify();
    });
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("retry-connect-remote-right").is_none(),
        "a host-key mismatch must not offer Try Again"
    );
    assert!(
        cx.debug_bounds("edit-connection-failed-right").is_some(),
        "the mismatch pane must offer Edit Connection"
    );
    let detail = cx
        .debug_bounds("empty-state-detail")
        .expect("mismatch fingerprints must be visible");
    let title = cx
        .debug_bounds("empty-state-message")
        .expect("mismatch title");
    assert!(
        title.bottom() <= detail.top(),
        "fingerprints sit under the title: {title:?} {detail:?}"
    );
}

#[gpui_kit::test]
fn failed_remote_pane_hides_file_chrome(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update(&mut cx, |workspace, cx| {
        let tab = workspace
            .right_tab_mut()
            .expect("fixture has an active right tab");
        tab.switch_to_remote("prod.example.com", false);
        tab.remote_mut().expect("remote").connection = ConnectionState::Failed {
            error: UserFacingError::new(
                ErrorCode::NetworkTimeout,
                "The server stopped responding",
                "No answer for 30 seconds.",
            )
            .with_retryable(true),
        };
        cx.notify();
    });
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("file-header-sort-name-right").is_none(),
        "a failed remote pane must not keep the file-table header"
    );
    assert!(
        cx.debug_bounds("path-bar-separator-right-navigation-breadcrumb")
            .is_none(),
        "a failed remote pane must not keep the path bar"
    );
    assert!(
        cx.debug_bounds("retry-connect-remote-right").is_some(),
        "a retryable failure still offers Try Again"
    );
}

#[gpui_kit::test]
fn local_pane_shows_loading_instead_of_empty_folder(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    cx.run_until_parked();
    workspace.update(&mut cx, |workspace, cx| {
        let tab = workspace
            .left_tab_mut()
            .expect("fixture has an active left tab");
        let local = tab.local_mut().expect("left tab starts local");
        local.entries.clear();
        local.error = None;
        local.is_loading = true;
        cx.notify();
    });
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("loading-state-message").is_some(),
        "an unfinished local read must show Loading files"
    );
    assert!(
        cx.debug_bounds("empty-state-message").is_none(),
        "an unfinished local read must not claim the folder is empty"
    );
}

#[gpui_kit::test]
fn connect_form_shows_jump_host_and_proxy_command_routes(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |_workspace, _window, cx| {
        let jump = ConnectionProfile::new(
            ProfileId(1),
            "Bastion",
            "bastion.example.com",
            "jump",
            AuthMethod::SshAgent { socket_path: None },
        );
        save_profile_fixture(cx, jump);
        let mut app = ConnectionProfile::new(
            ProfileId(2),
            "App",
            "app.example.com",
            "alex",
            AuthMethod::SshAgent { socket_path: None },
        );
        app.route = macsftp_core::ConnectionRoute::JumpHost {
            profile_id: ProfileId(1),
        };
        save_profile_fixture(cx, app);
        let mut proxied = ConnectionProfile::new(
            ProfileId(3),
            "Proxy",
            "proxy.example.com",
            "alex",
            AuthMethod::SshAgent { socket_path: None },
        );
        proxied.route = macsftp_core::ConnectionRoute::ProxyCommand {
            command: "ssh -W %h:%p bastion".into(),
        };
        save_profile_fixture(cx, proxied);
    });

    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_connect_form(window, cx);
        workspace.select_connect_profile(ProfileId(2), cx);
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("connect-route").is_some(),
        "selecting a jump-host server must show the route on the connect form"
    );

    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.select_connect_profile(ProfileId(3), cx);
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("connect-route").is_some(),
        "selecting a ProxyCommand server must show the route on the connect form"
    );
    assert!(
        cx.debug_bounds("connect-proxy-warning").is_some(),
        "ProxyCommand must warn that the command runs on this Mac"
    );
}

#[gpui_kit::test]
fn collapsed_transfer_status_uses_text_not_color_alone(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let now = Timestamp::from_secs_since_epoch(1);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.transfer_drawer.open = false;
        cx.notify();
    });
    cx.update(|_window, cx| {
        cx.apply_transfer_event(
            &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot {
                plan: macsftp_core::TransferPlan {
                    id: TransferPlanId(40),
                    root_job_id: TransferId(40),
                    remote_connection_key: None,
                    source_root: TransferEndpoint::Local(LocalPath::new("/tmp/wait.txt")),
                    destination_root: TransferEndpoint::Remote(RemotePath::new("/srv/wait.txt")),
                    state: TransferPlanState::Queued,
                    planned_count: 1,
                    total_bytes: Some(10),
                    child_jobs: Vec::new(),
                    conflict_policy: ConflictPolicy::default(),
                },
                root_job: TransferJob {
                    id: TransferId(40),
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new("/tmp/wait.txt")),
                    destination: TransferEndpoint::Remote(RemotePath::new("/srv/wait.txt")),
                    state: TransferState::WaitingForConflictDecision {
                        plan_id: TransferPlanId(40),
                        request_id: ConflictRequestId(40),
                    },
                    metadata_policy: macsftp_core::MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::default(),
                    warnings: Vec::new(),
                    created_at: now,
                },
            })),
            now,
        );
    });
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("status-transfers-summary").is_some(),
        "the collapsed status bar must spell out transfer state in text"
    );
    let pill = cx
        .debug_bounds("window-transfer-pill")
        .expect("collapsed chrome must show a transfer summary");
    assert!(pill.size.width > px(0.0));
}

#[gpui_kit::test]
fn cancelled_transfer_row_says_cancelled_not_skipped(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let now = Timestamp::from_secs_since_epoch(1);
    cx.update(|_window, cx| {
        cx.apply_transfer_event(
            &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot {
                plan: macsftp_core::TransferPlan {
                    id: TransferPlanId(50),
                    root_job_id: TransferId(50),
                    remote_connection_key: None,
                    source_root: TransferEndpoint::Local(LocalPath::new("/tmp/cancel.txt")),
                    destination_root: TransferEndpoint::Remote(RemotePath::new("/srv/cancel.txt")),
                    state: TransferPlanState::Queued,
                    planned_count: 1,
                    total_bytes: Some(10),
                    child_jobs: Vec::new(),
                    conflict_policy: ConflictPolicy::default(),
                },
                root_job: TransferJob {
                    id: TransferId(50),
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new("/tmp/cancel.txt")),
                    destination: TransferEndpoint::Remote(RemotePath::new("/srv/cancel.txt")),
                    state: TransferState::Queued,
                    metadata_policy: macsftp_core::MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::default(),
                    warnings: Vec::new(),
                    created_at: now,
                },
            })),
            now,
        );
        cx.apply_transfer_event(
            &TransferEvent::PlanCancelled {
                plan_id: TransferPlanId(50),
            },
            now,
        );
    });
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.transfer_drawer.open = true;
        workspace.transfer_drawer.set_expanded(
            crate::workspace::view_state::TransferSection::Completed,
            true,
        );
        cx.notify();
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |_workspace, cx| {
        let job = cx
            .transfers()
            .find_job(TransferId(50))
            .expect("cancelled job remains visible");
        assert_eq!(job.state, TransferState::Skipped);
        assert_eq!(
            cx.transfers()
                .find_plan(TransferPlanId(50))
                .expect("plan")
                .state,
            TransferPlanState::Cancelled
        );
    });
    assert!(
        cx.debug_bounds("transfer-state-50").is_some(),
        "the cancelled row must expose its state label"
    );
    workspace.read_with(&cx, |_workspace, cx| {
        let job = cx
            .transfers()
            .find_job(TransferId(50))
            .expect("cancelled job remains visible");
        assert_eq!(
            crate::workspace::transfer_render::transfer_job_status_label(job, cx.transfers()),
            "Cancelled"
        );
    });
}

#[gpui_kit::test]
fn escape_defers_transfer_conflict_without_cancelling_the_job(cx: &mut TestAppContext) {
    let (workspace, mut cx, channels) = init_workspace(cx);
    let prompt = TransferConflictPrompt {
        request_id: ConflictRequestId(11),
        plan_id: TransferPlanId(4),
        transfer_id: TransferId(12),
        source: TransferEndpoint::Local(LocalPath::new("/tmp/source.txt")),
        destination: TransferEndpoint::Remote(RemotePath::new("/srv/existing.txt")),
        source_size: Some(11),
        source_modified_at: None,
        destination_size: None,
        destination_modified_at: None,
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        cx.apply_transfer_event(
            &TransferEvent::Conflict(prompt.clone()),
            Timestamp(std::time::SystemTime::now()),
        );
        workspace.present_transfer_conflict(prompt.clone(), window, cx);
        workspace.cancel_active_modal(window, cx);
    });
    while channels.command_rx.try_recv().is_ok() {}

    workspace.read_with(&cx, |workspace, cx| {
        assert!(
            !workspace.has_transfer_conflict_modal(prompt.request_id),
            "Escape hides the conflict sheet"
        );
        assert!(
            cx.transfers()
                .pending_conflicts
                .iter()
                .any(|pending| pending.id == prompt.request_id),
            "Escape must leave the job waiting for a choice"
        );
        assert_eq!(
            workspace.top_overlay(cx),
            None,
            "a deferred conflict is not a blocking overlay"
        );
    });
}

#[gpui_kit::test]
fn command_palette_cannot_cover_an_unresolved_transfer_conflict(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let prompt = TransferConflictPrompt {
        request_id: ConflictRequestId(13),
        plan_id: TransferPlanId(5),
        transfer_id: TransferId(14),
        source: TransferEndpoint::Local(LocalPath::new("/tmp/source.txt")),
        destination: TransferEndpoint::Remote(RemotePath::new("/srv/existing.txt")),
        source_size: Some(11),
        source_modified_at: None,
        destination_size: None,
        destination_modified_at: None,
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.open_command_palette(window, cx);
        assert!(workspace.palette.open);
        workspace.present_transfer_conflict(prompt.clone(), window, cx);
        workspace.open_command_palette(window, cx);
    });
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, cx| {
        assert!(
            !workspace.palette.open,
            "the command palette must not cover an unresolved conflict"
        );
        assert_eq!(
            workspace.top_overlay(cx),
            Some(crate::workspace::modals::OverlayKind::TransferConflict)
        );
    });
}

#[gpui_kit::test]
fn compact_launcher_keeps_connect_visible_while_recents_scroll(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update(&mut cx, |_workspace, cx| {
        for index in 0..6 {
            cx.resources_mut()
                .recents
                .upsert(macsftp_storage::RecentEntryInput {
                    host: format!("recent-{index}.example.com"),
                    port: 22,
                    username: "operator".into(),
                    profile_id: None,
                    display_name: None,
                    last_remote_path: None,
                    last_connected_at: index,
                })
                .expect("seed recent connection fixture");
        }
        cx.notify();
    });
    cx.simulate_resize(size(px(720.0), px(480.0)));
    cx.run_until_parked();

    let viewport = cx
        .debug_bounds("right-list-container-viewport")
        .expect("right viewport exists");
    let connect = cx
        .debug_bounds("connect-remote-right")
        .expect("Connect stays on the empty remote pane");
    assert!(
        connect.top() >= viewport.top() && connect.bottom() <= viewport.bottom(),
        "Connect must stay inside the short pane: {connect:?} in {viewport:?}"
    );

    let position = viewport.center();
    cx.simulate_event(ScrollEvent {
        position,
        delta: ScrollDelta::Pixels(point(px(0.0), px(-160.0))),
        ..Default::default()
    });
    cx.run_until_parked();
    let connect_after = cx
        .debug_bounds("connect-remote-right")
        .expect("Connect remains after scrolling recents");
    assert!(
        connect_after.top() >= viewport.top() && connect_after.bottom() <= viewport.bottom(),
        "scrolling recent connections must not hide Connect: {connect_after:?} in {viewport:?}"
    );
}

#[gpui_kit::test]
fn narrow_pane_keeps_the_name_column_readable(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("narrow-name");
    std::fs::write(fixture.join("quarterly-report.pdf"), b"x").expect("write file");
    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update(&mut cx, |workspace, cx| {
        workspace.pane_split_ratio = 0.20;
        cx.notify();
    });
    cx.simulate_resize(size(px(1200.0), px(600.0)));
    cx.run_until_parked();

    let name = cx
        .debug_bounds("file-header-sort-name-left")
        .expect("name header");
    assert!(
        name.size.width >= px(96.0),
        "a narrow pane must keep the name column readable: {name:?}"
    );
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn narrow_breadcrumb_keeps_the_current_directory_readable(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let left_id = workspace.left_tab().expect("left").id;
        workspace.switch_tab_to_local(
            left_id,
            LocalPath::new("/tmp/macsftp-narrow-pane-long-segment-left"),
            window,
            cx,
        );
        workspace.pane_split_ratio = 0.20;
        cx.notify();
    });
    cx.simulate_resize(size(px(1200.0), px(600.0)));
    cx.run_until_parked();

    let last = cx
        .debug_bounds("breadcrumb-segment-left-2")
        .or_else(|| cx.debug_bounds("breadcrumb-segment-left-1"))
        .expect("current directory segment");
    assert!(
        last.size.width >= px(72.0),
        "the current directory must stay readable in a narrow pane: {last:?}"
    );
}

#[gpui_kit::test]
fn keyboard_selection_scrolls_just_into_view(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("keyboard-scroll");
    for index in 0..40 {
        std::fs::write(fixture.join(format!("f{index:02}.txt")), b"x").expect("write file");
    }
    set_local_path_and_wait(&workspace, &mut cx, base);
    cx.simulate_resize(size(px(720.0), px(480.0)));
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.select_index(PaneSlot::Left, 0, cx);
    });
    cx.run_until_parked();

    for _ in 0..24 {
        cx.dispatch_action(SelectNextEntry);
        cx.run_until_parked();
    }

    workspace.read_with(&cx, |workspace, _| {
        let selected = workspace
            .selected_index(PaneSlot::Left)
            .expect("keyboard selection");
        let handle = workspace.scroll_handle(PaneSlot::Left);
        let state = handle.0.borrow();
        let scrolled = -state.base_handle.offset().y;
        let viewport = state
            .last_item_size
            .expect("list viewport is measured")
            .item
            .height;
        let row_height = px(28.0);
        let item_top = row_height * selected as f32;
        let item_bottom = item_top + row_height;
        assert!(
            scrolled > px(0.0),
            "moving past the first screen must scroll the list: selected={selected} scrolled={scrolled:?}"
        );
        assert!(
            item_top >= scrolled && item_bottom <= scrolled + viewport,
            "the selected row must stay inside the viewport: selected={selected} scrolled={scrolled:?} viewport={viewport:?}"
        );
        assert!(
            scrolled < item_top,
            "the selected row must stay at the bottom edge, not jump to the top: selected={selected} scrolled={scrolled:?}"
        );
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn page_down_moves_by_the_visible_row_count(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("page-visible");
    for index in 0..40 {
        std::fs::write(fixture.join(format!("f{index:02}.txt")), b"x").expect("write file");
    }
    set_local_path_and_wait(&workspace, &mut cx, base);
    cx.simulate_resize(size(px(720.0), px(480.0)));
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.select_index(PaneSlot::Left, 0, cx);
    });
    cx.run_until_parked();

    let visible_rows = cx
        .debug_bounds("left-list-container-viewport")
        .map(|viewport| ((viewport.size.height / px(28.0)).floor() as usize).max(1))
        .expect("left list viewport");
    cx.dispatch_action(PageDown);
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.selected_index(PaneSlot::Left),
            Some(visible_rows),
            "page down steps by the rows currently on screen"
        );
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn arrow_keys_end_type_select(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("arrow-type-select");
    std::fs::write(fixture.join("alpha.txt"), b"a").expect("write alpha");
    std::fs::write(fixture.join("beta.txt"), b"b").expect("write beta");
    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.focus_pane(PaneSlot::Left, window, cx);
    });
    type_letter(&mut cx, "b");
    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.pane_type_select(PaneSlot::Left).prefix(),
            "b",
            "typing starts a type-select prefix"
        );
    });
    cx.dispatch_action(SelectNextEntry);
    workspace.read_with(&cx, |workspace, _| {
        assert!(
            workspace
                .pane_type_select(PaneSlot::Left)
                .prefix()
                .is_empty(),
            "arrow keys must end type-select"
        );
    });
    let _ = std::fs::remove_dir_all(&fixture);
}

#[gpui_kit::test]
fn compact_settings_escape_returns_to_the_server_list(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        let profile = macsftp_core::ConnectionProfile::new(
            ProfileId(1),
            "Work Server",
            "box.example.com",
            "alex",
            AuthMethod::Password {
                secret_ref: macsftp_core::SecretRef::keychain_ref(ProfileId(1), "password"),
            },
        );
        save_profile_fixture(cx, profile);
        workspace.surface = WorkspaceSurface::Settings;
        workspace.set_settings_section(SettingsSection::Profiles, cx);
    });
    cx.simulate_resize(size(px(720.0), px(480.0)));
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.select_profile_in_settings(ProfileId(1), cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(CancelActiveModal);
    cx.run_until_parked();

    workspace.read_with(&cx, |workspace, _| {
        assert_eq!(
            workspace.surface,
            WorkspaceSurface::Settings,
            "Escape on a compact server editor returns to the list"
        );
    });
    assert!(
        cx.debug_bounds("settings-servers-list").is_some(),
        "the compact server list is visible again"
    );
    assert!(cx.debug_bounds("settings-servers-detail").is_none());
}

#[gpui_kit::test]
fn compact_settings_import_cancel_returns_to_the_server_list(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.surface = WorkspaceSurface::Settings;
        workspace.set_settings_section(SettingsSection::Profiles, cx);
        workspace.open_ssh_config_import(cx);
    });
    cx.simulate_resize(size(px(720.0), px(480.0)));
    cx.run_until_parked();
    workspace.update_in(&mut cx, |workspace, _window, cx| {
        workspace.close_ssh_config_import(cx);
    });
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("settings-servers-list").is_some(),
        "cancelling import returns to the compact server list"
    );
    assert!(cx.debug_bounds("settings-servers-detail").is_none());
}

#[gpui_kit::test]
fn delete_confirm_lists_the_selected_file_names(cx: &mut TestAppContext) {
    let (workspace, mut cx, _channels) = init_workspace(cx);
    let (fixture, base) = temp_local_fixture("delete-names");
    std::fs::write(fixture.join("alpha-report.pdf"), b"a").expect("file");
    std::fs::write(fixture.join("beta-notes.txt"), b"b").expect("file");
    set_local_path_and_wait(&workspace, &mut cx, base);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let paths: Vec<EntryPath> = workspace
            .left_tab()
            .expect("tab")
            .local()
            .expect("local")
            .entries
            .iter()
            .map(|entry| EntryPath::Local(entry.path.clone()))
            .collect();
        if let Some(tab) = workspace.left_tab_mut() {
            tab.selection.selected_paths = paths;
        }
        workspace.state.focused_slot = PaneSlot::Left;
        workspace.request_delete_selection(window, cx);
    });
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("delete-confirm-names").is_some(),
        "the delete confirmation lists the files that will be removed"
    );
    let _ = std::fs::remove_dir_all(&fixture);
}
