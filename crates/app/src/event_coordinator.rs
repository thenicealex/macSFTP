use gpui_kit::base::Root;
use gpui_kit::{AnyWindowHandle, App, Context, Global, Task, Window, WindowHandle};
use macsftp_core::{
    AppCommand, AppEvent, CompareAdvance, CompareRequestId, ConflictRequest, EditCheckEvent,
    EditCheckOutcome, EditCheckResult, EditEffect, EditNotice, EditPhase, EditSessionId,
    EditTransferFinished, LocalFileFacts, LocalPath, PreviewAdvance, PreviewRequestId,
    ProcessEvent, RemotePath, RemoteSnapshot, RoutedEvent, TabId, Timestamp,
    TransferConflictPrompt, TransferDirection, TransferEndpoint, TransferEvent, TransferId,
    TransferPlanId, TransferPlanState, WindowEvent,
};
use macsftp_sftp::EventReceiver;
use macsftp_storage::residual_temp::{
    ResidualTempDelta, apply_batch_to_file, coalesce_residual_temp_deltas,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::warn;

use crate::edit_effects::{EditEffectHost, execute_edit_effects};
use crate::resources::{ActiveResources, ActiveTransfers, AppResources};
use crate::workspace::Workspace;
use crate::workspace::edit_notice_text;

/// Hook used to open the downloaded temp file in the user's editor. Production
/// always uses [`macsftp_platform::open_in_editor`]; tests swap in a recording
/// stub via [`set_edit_opener`]. A `thread_local` cell keeps this safe on the
/// single-threaded GPUI main loop (and one-thread `#[gpui_kit::test]`) without any
/// `unsafe`.
type EditorOpener = fn(&LocalPath, Option<&str>) -> std::io::Result<()>;

#[cfg(test)]
thread_local! {
    static EDIT_OPENER: std::cell::Cell<Option<EditorOpener>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn edit_opener() -> EditorOpener {
    EDIT_OPENER
        .with(|opener| opener.get())
        .unwrap_or(macsftp_platform::open_in_editor)
}

#[cfg(not(test))]
fn edit_opener() -> EditorOpener {
    macsftp_platform::open_in_editor
}

#[cfg(test)]
pub(crate) fn set_edit_opener(opener: EditorOpener) {
    EDIT_OPENER.with(|cell| cell.set(Some(opener)));
}

/// Open an edit-session temp file through the production editor launcher or
/// the test hook. Shared by the initial download-complete path and a later
/// request to reopen the same active edit.
pub(crate) fn open_edit_temp(temp: &LocalPath, editor: Option<&str>) -> std::io::Result<()> {
    edit_opener()(temp, editor)
}

#[cfg(test)]
pub(crate) type DiffLauncher = fn(&std::path::Path, &std::path::Path) -> std::io::Result<()>;

#[cfg(test)]
thread_local! {
    static DIFF_TOOL_NAME_OVERRIDE: std::cell::Cell<Option<Option<&'static str>>> =
        const { std::cell::Cell::new(None) };
    static DIFF_LAUNCHER: std::cell::Cell<Option<DiffLauncher>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) struct DiffToolOverrideGuard {
    previous_tool_name: Option<Option<&'static str>>,
    previous_launcher: Option<DiffLauncher>,
}

#[cfg(test)]
impl Drop for DiffToolOverrideGuard {
    fn drop(&mut self) {
        DIFF_TOOL_NAME_OVERRIDE.with(|cell| cell.set(self.previous_tool_name));
        DIFF_LAUNCHER.with(|cell| cell.set(self.previous_launcher));
    }
}

#[cfg(test)]
pub(crate) fn set_diff_tool_override(
    tool_name: Option<Option<&'static str>>,
    launcher: Option<DiffLauncher>,
) -> DiffToolOverrideGuard {
    let previous_tool_name = DIFF_TOOL_NAME_OVERRIDE.with(|cell| cell.replace(tool_name));
    let previous_launcher = DIFF_LAUNCHER.with(|cell| cell.replace(launcher));
    DiffToolOverrideGuard {
        previous_tool_name,
        previous_launcher,
    }
}

pub(crate) fn detected_diff_tool_name() -> Option<&'static str> {
    #[cfg(test)]
    if let Some(override_name) = DIFF_TOOL_NAME_OVERRIDE.with(|cell| cell.get()) {
        return override_name;
    }
    macsftp_platform::detect_default_diff_tool().map(|tool| tool.name())
}

#[derive(Clone, Copy)]
struct CapturedDiffLauncher {
    #[cfg(test)]
    tool_name: Option<&'static str>,
    #[cfg(test)]
    launcher: Option<DiffLauncher>,
}

impl CapturedDiffLauncher {
    fn capture() -> Self {
        Self {
            #[cfg(test)]
            tool_name: detected_diff_tool_name(),
            #[cfg(test)]
            launcher: DIFF_LAUNCHER.with(|cell| cell.get()),
        }
    }

    fn launch(
        self,
        left: &std::path::Path,
        right: &std::path::Path,
    ) -> Result<&'static str, String> {
        #[cfg(test)]
        if let Some(launcher) = self.launcher {
            let name = self.tool_name.unwrap_or("Diff Tool");
            return launcher(left, right)
                .map(|()| name)
                .map_err(|error| format!("Could not launch {name}: {error}"));
        }
        let Some(tool) = macsftp_platform::detect_default_diff_tool() else {
            return Err("No supported diff tool found (/usr/bin/opendiff or code).".to_string());
        };
        let name = tool.name();
        tool.launch(left, right)
            .map(|()| name)
            .map_err(|error| format!("Could not launch {name}: {error}"))
    }
}

/// Validate both comparison files and spawn the external diff tool on the
/// background executor. Captures any test hook on the foreground thread first.
///
/// Only removes `cleanup_dir` on failure; successful launches leave snapshots
/// in place because `opendiff` and `code --diff` read them asynchronously
/// after `spawn()` returns. Startup and quit clear `comparisons_dir`.
pub(crate) fn spawn_file_compare_launch(
    request_id: CompareRequestId,
    left: std::path::PathBuf,
    right: std::path::PathBuf,
    cleanup_dir: Option<LocalPath>,
    cx: &App,
) -> Task<Result<String, String>> {
    let captured = CapturedDiffLauncher::capture();
    cx.background_executor().spawn(async move {
        if !left.is_file() || !right.is_file() {
            if let Some(dir) = cleanup_dir.as_ref()
                && let Err(error) = macsftp_platform::cleanup_comparison_dir(dir)
            {
                warn!(request_id = request_id.0, error = %error, "could not remove comparison temp dir");
            }
            return Err(
                "The comparison copy is missing. Try Compare Selected Files again.".to_string(),
            );
        }
        match captured.launch(&left, &right) {
            Ok(tool_name) => Ok(format!("Opening comparison in {tool_name}…")),
            Err(message) => {
                if let Some(dir) = cleanup_dir.as_ref()
                    && let Err(error) = macsftp_platform::cleanup_comparison_dir(dir)
                {
                    warn!(request_id = request_id.0, error = %error, "could not remove comparison temp dir");
                }
                warn!(request_id = request_id.0, "could not launch diff tool for file comparison");
                Err(message)
            }
        }
    })
}

pub(crate) fn cleanup_comparison_dir_in_background(
    request_id: CompareRequestId,
    cleanup_dir: LocalPath,
    cx: &App,
) {
    cx.background_executor()
        .spawn(async move {
            if let Err(error) = macsftp_platform::cleanup_comparison_dir(&cleanup_dir) {
                warn!(request_id = request_id.0, error = %error, "could not remove comparison temp dir");
            }
        })
        .detach();
}

#[cfg(test)]
pub(crate) type QuickLookLauncher = fn(&std::path::Path) -> std::io::Result<()>;

#[cfg(test)]
thread_local! {
    static QUICK_LOOK_LAUNCHER: std::cell::Cell<Option<QuickLookLauncher>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) struct QuickLookOverrideGuard {
    previous: Option<QuickLookLauncher>,
}

#[cfg(test)]
impl Drop for QuickLookOverrideGuard {
    fn drop(&mut self) {
        QUICK_LOOK_LAUNCHER.with(|cell| cell.set(self.previous));
    }
}

#[cfg(test)]
pub(crate) fn set_quick_look_launcher_override(
    launcher: Option<QuickLookLauncher>,
) -> QuickLookOverrideGuard {
    let previous = QUICK_LOOK_LAUNCHER.with(|cell| cell.replace(launcher));
    QuickLookOverrideGuard { previous }
}

#[derive(Clone, Copy)]
struct CapturedQuickLookLauncher {
    #[cfg(test)]
    launcher: Option<QuickLookLauncher>,
}

impl CapturedQuickLookLauncher {
    fn capture() -> Self {
        Self {
            #[cfg(test)]
            launcher: QUICK_LOOK_LAUNCHER.with(|cell| cell.get()),
        }
    }

    fn launch(self, path: &std::path::Path) -> Result<(), String> {
        #[cfg(test)]
        if let Some(launcher) = self.launcher {
            return launcher(path).map_err(|error| format!("Could not open Quick Look: {error}"));
        }
        macsftp_platform::launch_quick_look(path)
            .map_err(|error| format!("Could not open Quick Look: {error}"))
    }
}

/// Validate the preview file and open macOS Quick Look on the background
/// executor. Captures any test hook on the foreground thread first.
///
/// Successful launches leave remote snapshots in place while `qlmanage` reads
/// them asynchronously; startup and quit clear `previews_dir`.
pub(crate) fn spawn_quick_look_launch(
    request_id: PreviewRequestId,
    path: std::path::PathBuf,
    cleanup_dir: Option<LocalPath>,
    cx: &App,
) -> Task<Result<String, String>> {
    let captured = CapturedQuickLookLauncher::capture();
    cx.background_executor().spawn(async move {
        if !path.is_file() {
            if let Some(dir) = cleanup_dir.as_ref()
                && let Err(error) = macsftp_platform::cleanup_preview_dir(dir)
            {
                warn!(request_id = request_id.0, error = %error, "could not remove preview temp dir");
            }
            return Err("The preview copy is missing. Try Quick Look again.".to_string());
        }
        match captured.launch(&path) {
            Ok(()) => Ok("Opened Quick Look.".to_string()),
            Err(message) => {
                if let Some(dir) = cleanup_dir.as_ref()
                    && let Err(error) = macsftp_platform::cleanup_preview_dir(dir)
                {
                    warn!(request_id = request_id.0, error = %error, "could not remove preview temp dir");
                }
                warn!(request_id = request_id.0, "could not launch Quick Look");
                Err(message)
            }
        }
    })
}

pub(crate) fn cleanup_preview_dir_in_background(
    request_id: PreviewRequestId,
    cleanup_dir: LocalPath,
    cx: &App,
) {
    cx.background_executor()
        .spawn(async move {
            if let Err(error) = macsftp_platform::cleanup_preview_dir(&cleanup_dir) {
                warn!(request_id = request_id.0, error = %error, "could not remove preview temp dir");
            }
        })
        .detach();
}

const RESIDUAL_TEMP_FLUSH_DEBOUNCE: Duration = Duration::from_millis(100);

#[derive(Default)]
struct ResidualTempPending {
    store_path: Option<LocalPath>,
    deltas: Vec<ResidualTempDelta>,
    flush_scheduled: bool,
}

#[derive(Clone, Default)]
struct ResidualTempFlusher {
    state: Arc<ResidualTempFlushState>,
}

#[derive(Default)]
struct ResidualTempFlushState {
    pending: Mutex<ResidualTempPending>,
    /// Serializes background and quit-time flushes so batches apply in order.
    io_lock: Mutex<()>,
}

impl ResidualTempFlusher {
    /// Record a pending delta and coalesce matching `Add` + `Remove` pairs.
    /// Returns `true` when the caller should spawn the debounced flush task.
    fn enqueue(&self, store_path: LocalPath, delta: ResidualTempDelta) -> bool {
        let mut pending = match self.state.pending.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        pending.store_path = Some(store_path);
        pending.deltas.push(delta);
        coalesce_residual_temp_deltas(&mut pending.deltas);
        if pending.deltas.is_empty() || pending.flush_scheduled {
            return false;
        }
        pending.flush_scheduled = true;
        true
    }

    fn flush_pending(&self) {
        let _io_guard = match self.state.io_lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let (store_path, deltas) = {
            let mut pending = match self.state.pending.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let deltas = std::mem::take(&mut pending.deltas);
            let store_path = pending.store_path.clone();
            pending.flush_scheduled = false;
            (store_path, deltas)
        };
        let Some(store_path) = store_path else {
            return;
        };
        if deltas.is_empty() {
            return;
        }
        if let Err(error) = apply_batch_to_file(&store_path, &deltas) {
            warn!(error = %error, "could not persist residual temp batch");
        }
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        match self.state.pending.lock() {
            Ok(guard) => guard.deltas.len(),
            Err(poisoned) => poisoned.into_inner().deltas.len(),
        }
    }
}

/// Flush any coalesced residual-temp mutations synchronously before shutdown.
pub fn flush_residual_temps_sync(cx: &mut App) {
    let Some(coordinator) = cx.try_global::<AppEventCoordinator>() else {
        return;
    };
    coordinator.residual_temp_flusher.flush_pending();
}

fn schedule_residual_temp_delta(store_path: LocalPath, delta: ResidualTempDelta, cx: &mut App) {
    let flusher = match cx.try_global::<AppEventCoordinator>() {
        Some(coordinator) => coordinator.residual_temp_flusher.clone(),
        None => {
            if let Err(error) = apply_batch_to_file(&store_path, &[delta]) {
                warn!(error = %error, "could not persist residual temp delta");
            }
            return;
        }
    };
    if flusher.enqueue(store_path, delta) {
        let executor = cx.background_executor().clone();
        cx.background_executor()
            .spawn(async move {
                executor.timer(RESIDUAL_TEMP_FLUSH_DEBOUNCE).await;
                flusher.flush_pending();
            })
            .detach();
    }
}

/// Owns the sole runtime event consumer for the process.
///
/// Process-wide transfer and persistence events are applied once here.
/// Window-scoped events are then delivered to each workspace, whose core
/// stale-event guard decides whether that window owns the referenced tab.
pub struct AppEventCoordinator {
    residual_temp_flusher: ResidualTempFlusher,
    local_dir_watcher: Option<macsftp_platform::LocalDirWatcher>,
    _event_drain: Task<()>,
    _local_event_drain: Task<()>,
    _local_dir_drain: Task<()>,
    _edit_watcher: Option<macsftp_platform::EditWatcher>,
}

impl Global for AppEventCoordinator {}

const EVENT_BATCH_DRAIN_LIMIT: usize = 64;

impl AppEventCoordinator {
    pub fn start(mut event_receiver: EventReceiver, cx: &mut App) -> Self {
        let event_drain = cx.spawn(async move |cx| {
            let mut batch = Vec::with_capacity(EVENT_BATCH_DRAIN_LIMIT);
            while let Some(event) = event_receiver.recv().await {
                batch.push(event);
                while batch.len() < EVENT_BATCH_DRAIN_LIMIT {
                    match event_receiver.try_recv() {
                        Some(event) => batch.push(event),
                        None => break,
                    }
                }
                cx.update(|cx| {
                    dispatch_events_batch(batch.drain(..), cx);
                });
            }
        });

        let (local_tx, mut local_rx) = tokio::sync::mpsc::channel::<AppEvent>(64);
        let edits_dir = cx.resources().app_paths.edits_dir.clone();
        let edit_run_id = cx.resources().edit_run_id.clone();
        let watch_root = std::path::PathBuf::from(edits_dir.as_str()).join(edit_run_id);

        let edit_watcher =
            match macsftp_platform::EditWatcher::start(watch_root, move |session_id, temp_path| {
                if let Err(error) = local_tx.try_send(AppEvent::LocalEditModified {
                    session_id,
                    temp_path,
                }) {
                    warn!(error = %error, "could not queue local edit modified event");
                }
            }) {
                Ok(watcher) => Some(watcher),
                Err(error) => {
                    warn!(error = %error, "could not start edit watcher");
                    None
                }
            };

        let local_event_drain = cx.spawn(async move |cx| {
            let mut batch = Vec::with_capacity(EVENT_BATCH_DRAIN_LIMIT);
            while let Some(event) = local_rx.recv().await {
                batch.push(event);
                while batch.len() < EVENT_BATCH_DRAIN_LIMIT {
                    match local_rx.try_recv() {
                        Ok(event) => batch.push(event),
                        Err(_) => break,
                    }
                }
                cx.update(|cx| {
                    dispatch_events_batch(batch.drain(..), cx);
                });
            }
        });

        let (local_dir_tx, mut local_dir_rx) = tokio::sync::mpsc::channel::<LocalPath>(64);
        let local_dir_watcher = match macsftp_platform::LocalDirWatcher::start(std::sync::Arc::new(
            move |changed_path| {
                if let Err(error) = local_dir_tx.try_send(changed_path) {
                    warn!(error = %error, "could not queue local directory change");
                }
            },
        )) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                warn!(error = %error, "could not start local directory watcher");
                None
            }
        };

        let local_dir_drain = cx.spawn(async move |cx| {
            let mut changed_paths = std::collections::HashSet::with_capacity(EVENT_BATCH_DRAIN_LIMIT);
            while let Some(path) = local_dir_rx.recv().await {
                changed_paths.insert(path);
                while changed_paths.len() < EVENT_BATCH_DRAIN_LIMIT {
                    match local_dir_rx.try_recv() {
                        Ok(path) => {
                            changed_paths.insert(path);
                        }
                        Err(_) => break,
                    }
                }
                let paths: Vec<LocalPath> = changed_paths.drain().collect();
                cx.update(|cx| {
                    reload_local_tabs_for_changed_paths(&paths, cx);
                });
            }
        });

        Self {
            residual_temp_flusher: ResidualTempFlusher::default(),
            local_dir_watcher,
            _event_drain: event_drain,
            _local_event_drain: local_event_drain,
            _local_dir_drain: local_dir_drain,
            _edit_watcher: edit_watcher,
        }
    }
}

/// Reload every `Local` tab across all windows showing any path in `paths`,
/// preserving selection and scroll positions.
fn reload_local_tabs_for_changed_paths(paths: &[LocalPath], cx: &mut App) {
    if paths.is_empty() {
        return;
    }
    for window in workspace_windows(cx) {
        let _closed = window.update(cx, |workspace, _window, cx| {
            for path in paths {
                workspace.reload_local_tabs_showing(path, cx);
            }
        });
    }
}

/// Synchronize the non-recursive `LocalDirWatcher` watch set with the active
/// `Local` tabs (left and right panes) across every open window.
pub(crate) fn sync_watched_local_dirs(cx: &mut App) {
    if !cx.has_global::<AppEventCoordinator>() {
        return;
    }
    let mut watched = std::collections::HashSet::new();
    for window in workspace_windows(cx) {
        if let Ok(workspace) = window.read(cx) {
            for slot in [macsftp_core::PaneSlot::Left, macsftp_core::PaneSlot::Right] {
                if let Some(path) = workspace
                    .active_tab(slot)
                    .and_then(|tab| tab.local())
                    .and_then(|local| local.path.clone())
                {
                    watched.insert(path);
                }
            }
        }
    }
    if let Some(watcher) = cx
        .global_mut::<AppEventCoordinator>()
        .local_dir_watcher
        .as_mut()
    {
        watcher.set_watched_paths(watched);
    }
}

/// Defer [`sync_watched_local_dirs`] so callers inside a `Workspace` `&mut self`
/// update never re-entrantly borrow their own entity while scanning windows.
pub(crate) fn schedule_sync_watched_local_dirs(cx: &mut App) {
    cx.defer(sync_watched_local_dirs);
}

fn dispatch_events_batch<I: IntoIterator<Item = AppEvent>>(events: I, cx: &mut App) {
    let mut refresh_windows = false;
    for event in events {
        match event.route() {
            RoutedEvent::Process(event) => refresh_windows |= dispatch_process_event(event, cx),
            RoutedEvent::Window(event) => dispatch_window_event(event, cx),
        }
    }
    if refresh_windows {
        cx.refresh_windows();
    }
}

/// Apply a process-owned event exactly once. Returns whether the transfer
/// drawer needs a refresh.
fn dispatch_process_event(event: ProcessEvent, cx: &mut App) -> bool {
    match event {
        ProcessEvent::Transfer(event) => {
            dispatch_transfer_event(&event, cx);
            true
        }
        ProcessEvent::EditCheck(event) => {
            apply_remote_edit_check_event(&event, cx);
            false
        }
        ProcessEvent::ResidualTempCreated(record) => {
            let resources = cx.resources_mut();
            let blocked = resources.residual_temps.initial_error().is_some();
            let store_path = resources.residual_temps.path().clone();
            resources.residual_temps.add(record.clone());
            if !blocked {
                schedule_residual_temp_delta(store_path, ResidualTempDelta::Add(record), cx);
            }
            false
        }
        ProcessEvent::ResidualTempCleared { transfer_id, path } => {
            let resources = cx.resources_mut();
            resources
                .in_flight_residual_cleanups
                .remove(&(transfer_id, path.clone()));
            let blocked = resources.residual_temps.initial_error().is_some();
            let store_path = resources.residual_temps.path().clone();
            resources.residual_temps.remove(transfer_id, &path);
            if !blocked {
                schedule_residual_temp_delta(
                    store_path,
                    ResidualTempDelta::Remove { transfer_id, path },
                    cx,
                );
            }
            false
        }
        ProcessEvent::LocalEditModified {
            session_id,
            temp_path,
        } => {
            handle_local_edit_modified(session_id, &temp_path, cx);
            false
        }
    }
}

fn dispatch_window_event(event: WindowEvent, cx: &mut App) {
    for window in workspace_windows(cx) {
        let event = event.clone();
        // A window can close between enumeration and update. The remaining
        // workspaces still receive the event.
        let _closed = window.update(cx, |workspace, window, cx| {
            workspace.handle_window_event(event, window, cx);
        });
    }
}

#[cfg(test)]
pub(crate) type NotificationSender = fn(&str, &str);

#[cfg(test)]
thread_local! {
    static NOTIFICATION_SENDER: std::cell::Cell<Option<NotificationSender>> =
        const { std::cell::Cell::new(None) };
    static NOTIFICATION_BACKGROUND_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) struct NotificationTestGuard {
    previous_sender: Option<NotificationSender>,
    previous_background: Option<bool>,
}

#[cfg(test)]
impl Drop for NotificationTestGuard {
    fn drop(&mut self) {
        NOTIFICATION_SENDER.with(|cell| cell.set(self.previous_sender));
        NOTIFICATION_BACKGROUND_OVERRIDE.with(|cell| cell.set(self.previous_background));
    }
}

#[cfg(test)]
pub(crate) fn set_notification_test_hooks(
    sender: Option<NotificationSender>,
    background_override: Option<bool>,
) -> NotificationTestGuard {
    let previous_sender = NOTIFICATION_SENDER.with(|cell| cell.replace(sender));
    let previous_background =
        NOTIFICATION_BACKGROUND_OVERRIDE.with(|cell| cell.replace(background_override));
    NotificationTestGuard {
        previous_sender,
        previous_background,
    }
}

fn is_app_in_background_for_notifications(cx: &App) -> bool {
    #[cfg(test)]
    if let Some(override_bg) = NOTIFICATION_BACKGROUND_OVERRIDE.with(|cell| cell.get()) {
        return override_bg;
    }
    cx.active_window().is_none()
}

fn deliver_system_notification(title: String, body: String, cx: &App) {
    #[cfg(test)]
    {
        if let Some(sender) = NOTIFICATION_SENDER.with(|cell| cell.get()) {
            sender(&title, &body);
        }
        let _ = cx;
    }
    #[cfg(not(test))]
    {
        cx.background_executor()
            .spawn(async move {
                if let Err(error) = macsftp_platform::send_system_notification(&title, &body) {
                    warn!(error = %error, "could not deliver macOS system notification");
                }
            })
            .detach();
    }
}

fn dispatch_transfer_event(event: &TransferEvent, cx: &mut App) {
    cx.apply_transfer_event(event, Timestamp(std::time::SystemTime::now()));
    if matches!(event, TransferEvent::Conflict(_)) {
        present_orphaned_transfer_conflicts(cx);
    }
    advance_edit_sessions(event, cx);
    advance_conflict_compare(event, cx);
    advance_file_compare(event, cx);
    advance_file_preview(event, cx);
    reload_panes_for_finished_plan(event, cx);
    notify_for_transfer_event(event, cx);
    quarantine_completed_download(event, cx);
    // Compact only after every post-hook has inspected child jobs and their
    // parent directories (critical for pane reloads and download quarantine).
    if let Some(plan_id) = cx.transfers().just_finished_plan {
        cx.compact_completed_plan(plan_id);
    }
}

fn is_internal_temp_endpoint(endpoint: &TransferEndpoint, cx: &App) -> bool {
    let TransferEndpoint::Local(local_path) = endpoint else {
        return false;
    };
    let path = std::path::Path::new(local_path.as_str());
    let paths = &cx.resources().app_paths;
    path.starts_with(paths.edits_dir.as_str())
        || path.starts_with(paths.comparisons_dir.as_str())
        || path.starts_with(paths.previews_dir.as_str())
}

/// Emit a redacted macOS system notification when a user-initiated transfer plan
/// completes, fails, or hits a conflict while no macSFTP window is active.
fn notify_for_transfer_event(event: &TransferEvent, cx: &App) {
    if !cx
        .resources()
        .config
        .config()
        .transfer_notifications_enabled
    {
        return;
    }
    if !is_app_in_background_for_notifications(cx) {
        return;
    }

    if matches!(event, TransferEvent::Conflict(_)) {
        deliver_system_notification(
            "Transfer Needs Attention".to_string(),
            "A file conflict needs your choice in macSFTP.".to_string(),
            cx,
        );
        return;
    }

    let plan_id = match event {
        TransferEvent::Completed { .. }
        | TransferEvent::Skipped { .. }
        | TransferEvent::Failed(_) => {
            let Some(plan_id) = cx.transfers().just_finished_plan else {
                return;
            };
            plan_id
        }
        TransferEvent::PlanFailed { plan_id, .. } => *plan_id,
        _ => return,
    };

    let Some(plan) = cx.transfers().find_plan(plan_id) else {
        return;
    };
    if is_internal_temp_endpoint(&plan.destination_root, cx)
        || is_internal_temp_endpoint(&plan.source_root, cx)
    {
        return;
    }

    let direction = cx
        .transfers()
        .find_job(plan.root_job_id)
        .or_else(|| {
            plan.child_jobs
                .first()
                .and_then(|id| cx.transfers().find_job(*id))
        })
        .map(|job| job.direction);
    let direction_label = match direction {
        Some(TransferDirection::Upload) => "Upload",
        Some(TransferDirection::Download) => "Download",
        Some(TransferDirection::LocalCopy) => "Copy",
        Some(TransferDirection::RemoteTransfer) | None => "Transfer",
    };

    match &plan.state {
        TransferPlanState::Completed => {
            let count = plan.planned_count.max(plan.child_jobs.len()).max(1);
            let item_word = if count == 1 { "item" } else { "items" };
            deliver_system_notification(
                format!("{direction_label} Complete"),
                format!("{count} {item_word} finished."),
                cx,
            );
        }
        TransferPlanState::Failed { .. } => {
            deliver_system_notification(
                format!("{direction_label} Failed"),
                "One or more transfers failed. Open macSFTP for details.".to_string(),
                cx,
            );
        }
        TransferPlanState::Queued
        | TransferPlanState::Planning
        | TransferPlanState::Paused
        | TransferPlanState::Cancelled => {}
    }
}

/// Feed one event through the same routing path as production. Tests use this
/// to drive process- and window-owned events without a live runtime.
#[cfg(test)]
pub(crate) fn dispatch_event(event: AppEvent, cx: &mut App) {
    dispatch_events_batch(std::iter::once(event), cx);
}

/// Mark a just-downloaded executable so macOS asks before running it.
///
/// An SFTP download keeps the remote permission bits, so a file the server
/// marked executable lands on disk executable. Opening such a file hands it to
/// LaunchServices, which runs `.command`-shaped content outright — and a
/// download carries no quarantine flag of its own, because it did not come
/// through a browser. Setting the attribute makes the first launch go through a
/// confirmation instead of executing silently.
///
/// Only launchable files are marked (see `quarantine_executable_download`), and the
/// work runs on the background executor: it is a `stat` plus at most two small
/// process spawns, none of which belongs on the UI thread.
fn quarantine_completed_download(event: &TransferEvent, cx: &mut App) {
    let TransferEvent::Completed { transfer_id } = event else {
        return;
    };
    let Some(job) = cx.transfers().find_job(*transfer_id) else {
        return;
    };
    if job.direction != TransferDirection::Download {
        return;
    }
    let TransferEndpoint::Local(path) = job.destination.clone() else {
        return;
    };
    // Remote-edit downloads land in the app's own edits directory and are
    // opened by the editor flow, not by the user double-clicking a listing.
    // Quarantining them would put a Gatekeeper prompt in front of every
    // "open for editing" of an executable file, for no gain: the file is not
    // reachable from the local pane.
    let edits_dir = std::path::Path::new(cx.resources().app_paths.edits_dir.as_str());
    let comparisons_dir = std::path::Path::new(cx.resources().app_paths.comparisons_dir.as_str());
    let previews_dir = std::path::Path::new(cx.resources().app_paths.previews_dir.as_str());
    let destination_path = std::path::Path::new(path.as_str());
    if destination_path.starts_with(edits_dir)
        || destination_path.starts_with(comparisons_dir)
        || destination_path.starts_with(previews_dir)
    {
        return;
    }
    cx.background_executor()
        .spawn(async move {
            if let Err(error) = macsftp_platform::quarantine_executable_download(&path) {
                // The xattr failure never mentions the path, so this stays
                // inside the "no paths in diagnostics" rule.
                warn!(error = %error, "could not mark a downloaded executable as quarantined");
            }
        })
        .detach();
}

/// Reload the panes a finished transfer wrote into.
///
/// The file panes render the last directory listing the runtime delivered, so
/// without this an upload or download completes and the new file is simply
/// absent until the user refreshes by hand. Each upload's remote destination
/// directory and each download's local destination directory is re-read once
/// per finished plan; a pane showing another folder is left alone.
///
/// Reloading is skipped while the plan is still outstanding, and a plan that
/// only touched edit temp files reloads nothing visible: its destination parent
/// is the edits directory, which no pane ever lists.
fn reload_panes_for_finished_plan(event: &TransferEvent, cx: &mut App) {
    let plan_id = match event {
        // A plan reaches its terminal state once its last job lands. The
        // reducer records that transition, because re-deriving it here would
        // mean scanning the plan's jobs on every one of thousands of
        // completions — the difference between one directory read at the end of
        // a directory transfer and a quadratic scan per file.
        TransferEvent::Completed { .. }
        | TransferEvent::Skipped { .. }
        | TransferEvent::Failed(_) => {
            let Some(plan_id) = cx.transfers().just_finished_plan else {
                return;
            };
            plan_id
        }
        // Plan-level outcomes are once per plan already.
        TransferEvent::PlanFailed { plan_id, .. } | TransferEvent::PlanCancelled { plan_id } => {
            *plan_id
        }
        _ => return,
    };

    // Read the directories out of the store before any window borrow: an
    // upload and a download of the same plan contribute different sides. One
    // pass over the jobs, with the plan's ids in a set, keeps this linear.
    let (root_job_id, child_ids, remote_connection_key) = {
        let Some(plan) = cx.transfers().find_plan(plan_id) else {
            return;
        };
        (
            plan.root_job_id,
            plan.child_jobs
                .iter()
                .copied()
                .collect::<std::collections::HashSet<TransferId>>(),
            plan.remote_connection_key.clone(),
        )
    };
    let mut local_directories = Vec::new();
    let mut remote_directories = Vec::new();
    // The root job is a real transfer row of its own: a download that publishes
    // no children is the root whose destination names the folder that received
    // the file.
    for job in &cx.transfers().jobs {
        if job.id != root_job_id && !child_ids.contains(&job.id) {
            continue;
        }
        match job.destination.parent_directory() {
            Some(TransferEndpoint::Local(path)) => local_directories.push(path),
            Some(TransferEndpoint::Remote(path)) => remote_directories.push(path),
            None => {}
        }
    }
    local_directories.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    local_directories.dedup();
    remote_directories.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    remote_directories.dedup();
    if local_directories.is_empty() && remote_directories.is_empty() {
        return;
    }

    for window in workspace_windows(cx) {
        let local_directories = local_directories.clone();
        let remote_directories = remote_directories.clone();
        let remote_connection_key = remote_connection_key.clone();
        let _closed = window.update(cx, |workspace, window, cx| {
            workspace.reload_visible_directories(
                &local_directories,
                &remote_directories,
                remote_connection_key.as_ref(),
                window,
                cx,
            );
        });
    }
}

/// Correlate a completed/failed transfer back to the edit session it belongs
/// to and let the lifecycle advance it. The lifecycle re-checks the job's
/// direction and remote endpoint against the session's phase, so a transfer
/// that merely shares the temp path cannot drive the session.
///
/// Runs process-wide, mirroring the transfer reducer, because edit sessions
/// live in the process-global [`AppResources`], not any single window.
fn advance_edit_sessions(event: &TransferEvent, cx: &mut App) {
    // Capture the transfer's full shape (direction + both endpoints) before
    // mutably borrowing resources below. Correlating on the local-path string
    // alone is not enough: an unrelated transfer whose local endpoint happens
    // to equal an edit temp path could otherwise drive — or tear down — the
    // edit session.
    //
    // Mirror `advance_conflict_compare`: planning failures, plan cancellations,
    // and skipped child jobs never reach `TransferFailed`, so they must also
    // release/unwind the edit session instead of leaving it stranded.
    let ((direction, source, destination), succeeded) = match event {
        TransferEvent::Completed { transfer_id } => {
            let Some(shape) = edit_transfer_shape_for_job(*transfer_id, cx) else {
                return;
            };
            (shape, true)
        }
        TransferEvent::Failed(failure) => {
            let Some(shape) = edit_transfer_shape_for_job(failure.transfer_id, cx) else {
                return;
            };
            (shape, false)
        }
        TransferEvent::Skipped { transfer_id } => {
            let Some(shape) = edit_transfer_shape_for_job(*transfer_id, cx) else {
                return;
            };
            (shape, false)
        }
        TransferEvent::PlanFailed { plan_id, .. } | TransferEvent::PlanCancelled { plan_id } => {
            let Some(shape) = edit_transfer_shape_for_plan(*plan_id, cx) else {
                return;
            };
            (shape, false)
        }
        _ => return,
    };
    if matches!(
        direction,
        TransferDirection::LocalCopy | TransferDirection::RemoteTransfer
    ) {
        return;
    }
    let local_path = match (&source, &destination) {
        (_, TransferEndpoint::Local(path)) => path.clone(),
        (TransferEndpoint::Local(path), _) => path.clone(),
        _ => return,
    };
    let finished = EditTransferFinished {
        direction,
        source,
        destination,
        succeeded,
    };
    let Some(session_id) = cx
        .resources()
        .edit_sessions
        .matching_transfer_session(&finished)
    else {
        return;
    };
    if !succeeded {
        let effects = cx
            .resources_mut()
            .edit_sessions
            .on_transfer_finished(finished, None);
        apply_edit_effects(cx, effects);
        return;
    }

    cx.spawn(async move |cx| {
        let facts_path = local_path.clone();
        let read_task = cx
            .background_executor()
            .spawn(async move { read_local_facts(&facts_path) });
        let local_facts = read_task.await;
        cx.update(|cx| {
            if cx
                .resources()
                .edit_sessions
                .matching_transfer_session(&finished)
                != Some(session_id)
            {
                return;
            }
            let effects = cx
                .resources_mut()
                .edit_sessions
                .on_transfer_finished(finished, local_facts);
            apply_edit_effects(cx, effects);
        });
    })
    .detach();
}

fn edit_transfer_shape_for_job(
    transfer_id: TransferId,
    cx: &App,
) -> Option<(TransferDirection, TransferEndpoint, TransferEndpoint)> {
    let job = cx.transfers().find_job(transfer_id)?;
    Some((job.direction, job.source.clone(), job.destination.clone()))
}

fn edit_transfer_shape_for_plan(
    plan_id: TransferPlanId,
    cx: &App,
) -> Option<(TransferDirection, TransferEndpoint, TransferEndpoint)> {
    let plan = cx.transfers().find_plan(plan_id)?;
    let direction = match (&plan.source_root, &plan.destination_root) {
        (TransferEndpoint::Remote(_), TransferEndpoint::Local(_)) => TransferDirection::Download,
        (TransferEndpoint::Local(_), TransferEndpoint::Remote(_)) => TransferDirection::Upload,
        _ => return None,
    };
    Some((
        direction,
        plan.source_root.clone(),
        plan.destination_root.clone(),
    ))
}

/// Read the facts the lifecycle needs about a local file; `None` when it cannot
/// be stat'ed (the lifecycle then keeps its existing baseline).
fn read_local_facts(path: &LocalPath) -> Option<LocalFileFacts> {
    let metadata = std::fs::metadata(path.as_str()).ok()?;
    let mtime = metadata.modified().ok()?;
    Some(LocalFileFacts {
        size: metadata.len(),
        mtime,
    })
}

/// The process-wide adapter for [`execute_edit_effects`]: effects arrive
/// outside any window's update, so dispatch and notices must first resolve the
/// window that owns the effect's tab.
struct ProcessEditHost<'a> {
    cx: &'a mut App,
}

impl EditEffectHost for ProcessEditHost<'_> {
    fn resources(&self) -> &AppResources {
        self.cx.resources()
    }

    fn resources_mut(&mut self) -> &mut AppResources {
        self.cx.resources_mut()
    }

    fn dispatch(&mut self, tab_id: TabId, command: AppCommand) -> bool {
        let client = workspace_windows(self.cx).into_iter().find_map(|window| {
            window
                .read(self.cx)
                .ok()
                .filter(|workspace| workspace.owns_tab(tab_id))
                .map(|workspace| workspace.runtime_client())
        });
        match client {
            Some(client) => client.try_send(command).is_ok(),
            None => {
                warn!(tab_id = ?tab_id, "no window owns the tab for an edit command");
                false
            }
        }
    }

    fn notify(&mut self, tab_id: TabId, notice: EditNotice) {
        show_edit_status(self.cx, tab_id, &edit_notice_text(notice));
    }

    fn sync_listing(&mut self, tab_id: TabId, path: &RemotePath, snapshot: RemoteSnapshot) -> bool {
        // Only one window/tab owns the tab, so stop after the first entry we
        // update.
        for window in workspace_windows(self.cx) {
            let synced = window.update(self.cx, |workspace, _window, _cx| {
                workspace.sync_remote_entry_snapshot(tab_id, path, snapshot)
            });
            if matches!(synced, Ok(true)) {
                return true;
            }
        }
        false
    }
}

/// Execute lifecycle effects produced by a process-wide event.
fn apply_edit_effects(cx: &mut App, effects: Vec<EditEffect>) {
    let mut host = ProcessEditHost { cx };
    execute_edit_effects(&mut host, effects);
}

/// Apply one authoritative remote-edit check result exactly once. Edit
/// sessions are process-global, so this runs here (not in any window) and
/// returns without broadcasting. The user action allocated the `EditCheckId`,
/// parked the session in `CheckingRemote`, and recorded the local file's mtime;
/// the lifecycle re-confirms all of that before an upload or conflict is
/// authorized, so a delayed result from an earlier retry cannot clobber a
/// concurrent remote change.
fn apply_remote_edit_check_event(event: &EditCheckEvent, cx: &mut App) {
    // Decode the three event shapes into a uniform (scope, result). The
    // dispatch-failure event carries no scope: routing never reached a live
    // actor, so it is correlated only by epoch/edit-session/check id rather
    // than a remote session. Both scoped and dispatch-failure events still
    // carry the tab/epoch that must match the stored session.
    let (scope, result) = match event {
        EditCheckEvent::Checked(scoped) => (
            Some(scoped.scope.clone()),
            EditCheckResult {
                tab_id: scoped.scope.tab_id,
                session_epoch: scoped.scope.session_epoch,
                session_id: scoped.payload.edit_session_id,
                check_id: scoped.payload.check_id,
                path: scoped.payload.path.clone(),
                outcome: EditCheckOutcome::Matched(scoped.payload.snapshot),
            },
        ),
        EditCheckEvent::CheckFailed(scoped) => (
            Some(scoped.scope.clone()),
            EditCheckResult {
                tab_id: scoped.scope.tab_id,
                session_epoch: scoped.scope.session_epoch,
                session_id: scoped.payload.edit_session_id,
                check_id: scoped.payload.check_id,
                path: scoped.payload.path.clone(),
                outcome: EditCheckOutcome::Failed,
            },
        ),
        EditCheckEvent::DispatchFailed(payload) => (
            None,
            EditCheckResult {
                tab_id: payload.tab_id,
                session_epoch: payload.session_epoch,
                session_id: payload.edit_session_id,
                check_id: payload.check_id,
                path: payload.path.clone(),
                outcome: EditCheckOutcome::Failed,
            },
        ),
    };

    // Owner resolution for scoped events: a live window must still own the
    // tab at the scope's epoch. The dispatch-failure event has no scope, so it
    // skips this and relies on the lifecycle's epoch/edit-session/check guard.
    if let Some(scope) = &scope {
        let owned = workspace_windows(cx).into_iter().any(|window| {
            window
                .read(cx)
                .is_ok_and(|workspace| workspace.accepts_remote_scope(scope))
        });
        if !owned {
            // No live window owns this tab/epoch: the result is stale.
            return;
        }
    }

    let Some(temp_path) = cx
        .resources()
        .edit_sessions
        .session(result.session_id)
        .map(|session| session.local_temp_path.clone())
    else {
        return;
    };

    // The local file selected for upload must remain unchanged while the remote
    // check is in flight. A later save requires another explicit upload.
    let current_local_mtime = std::fs::metadata(temp_path.as_str())
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .map(Timestamp::from_system_time);
    let result_session_id = result.session_id;
    let effects = cx
        .resources_mut()
        .edit_sessions
        .on_check_result(result, current_local_mtime);
    apply_edit_effects(cx, effects);
    let conflict_tab = cx
        .resources()
        .edit_sessions
        .session(result_session_id)
        .filter(|session| session.phase == EditPhase::RemoteConflict)
        .map(|session| session.tab_id);
    if let Some(tab_id) = conflict_tab {
        for window in workspace_windows(cx) {
            if let Err(error) = window.update(cx, |workspace, window, cx| {
                workspace.focus_edit_conflict_if_active(tab_id, window, cx);
            }) {
                warn!(%error, "could not focus edit conflict modal");
            }
        }
    }
    cx.refresh_windows();
}

/// Surface an edit status message in the window that owns `tab_id`.
fn show_edit_status(cx: &mut App, tab_id: TabId, message: &str) {
    for window in workspace_windows(cx) {
        let shown = window.update(cx, |workspace, _window, cx| {
            workspace.set_edit_status(tab_id, message.to_string(), cx)
        });
        if matches!(shown, Ok(true)) {
            break;
        }
    }
}

///
/// Called after a conflict arrives, after a new window opens, and after a
/// window closes. If the owning window disappears, the prompt moves to the
/// active window without duplicating process-wide conflict state.
pub fn present_orphaned_transfer_conflicts(cx: &mut App) {
    let windows = workspace_windows(cx);
    if windows.is_empty() {
        return;
    }
    let pending = cx.transfers().pending_conflicts.clone();
    for conflict in pending {
        if windows.iter().any(|window| {
            window
                .read(cx)
                .is_ok_and(|workspace| workspace.has_transfer_conflict_modal(conflict.id))
        }) {
            continue;
        }
        let target = active_workspace_window(cx).unwrap_or(windows[0]);
        let prompt = conflict_prompt(conflict);
        let _closed = target.update(cx, |workspace, window, cx| {
            workspace.present_transfer_conflict(prompt, window, cx);
        });
    }
}

/// Routes events to application content even when the Base Root owns the window.
#[derive(Clone, Copy)]
pub(crate) enum WorkspaceWindow {
    Content(WindowHandle<Workspace>),
    Root(WindowHandle<Root>),
}

impl WorkspaceWindow {
    fn from_handle(window: AnyWindowHandle, cx: &App) -> Option<Self> {
        if let Some(content) = window.downcast::<Workspace>() {
            return Some(Self::Content(content));
        }
        let root = window.downcast::<Root>()?;
        root.read(cx)
            .ok()?
            .view()
            .clone()
            .downcast::<Workspace>()
            .ok()?;
        Some(Self::Root(root))
    }

    pub(crate) fn read<'a>(&self, cx: &'a App) -> gpui_kit::Result<&'a Workspace> {
        match self {
            Self::Content(window) => window.read(cx),
            Self::Root(window) => Ok(window
                .read(cx)?
                .view()
                .clone()
                .downcast::<Workspace>()
                .expect("workspace window must contain Workspace content")
                .read(cx)),
        }
    }

    pub(crate) fn update<R>(
        &self,
        cx: &mut App,
        update: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) -> R,
    ) -> gpui_kit::Result<R> {
        match self {
            Self::Content(window) => window.update(cx, update),
            Self::Root(window) => window.update(cx, |root, window, cx| {
                let workspace = root
                    .view()
                    .clone()
                    .downcast::<Workspace>()
                    .expect("workspace window must contain Workspace content");
                workspace.update(cx, |workspace, cx| update(workspace, window, cx))
            }),
        }
    }
}

pub(crate) fn workspace_windows(cx: &App) -> Vec<WorkspaceWindow> {
    cx.windows()
        .into_iter()
        .filter_map(|window| WorkspaceWindow::from_handle(window, cx))
        .collect()
}

fn active_workspace_window(cx: &App) -> Option<WorkspaceWindow> {
    cx.active_window()
        .and_then(|window| WorkspaceWindow::from_handle(window, cx))
}

fn conflict_prompt(conflict: ConflictRequest) -> TransferConflictPrompt {
    TransferConflictPrompt {
        request_id: conflict.id,
        plan_id: conflict.plan_id,
        transfer_id: conflict.transfer_id,
        source: conflict.source,
        destination: conflict.destination,
        source_size: conflict.source_size,
        source_modified_at: conflict.source_modified_at,
        destination_size: conflict.destination_size,
        destination_modified_at: conflict.destination_modified_at,
    }
}

fn handle_local_edit_modified(session_id: EditSessionId, temp_path: &str, cx: &mut App) {
    let path = LocalPath::new(temp_path.to_string());
    cx.spawn(async move |cx| {
        let facts_path = path.clone();
        let read_task = cx
            .background_executor()
            .spawn(async move { read_local_facts(&facts_path) });
        let facts = read_task.await;
        cx.update(|cx| {
            if cx
                .resources_mut()
                .edit_sessions
                .record_local_modified(session_id, &path, facts)
            {
                cx.refresh_windows();
            }
        });
    })
    .detach();
}

fn show_status_in_owning_window(tab_id: TabId, message: String, cx: &mut App) {
    for window in workspace_windows(cx) {
        if let Err(error) = window.update(cx, |workspace, _window, cx| {
            if workspace.owns_tab(tab_id) {
                workspace.show_status(message.clone().into(), cx);
                cx.notify();
            }
        }) {
            warn!(error = %error, "could not deliver comparison status to window");
        }
    }
}

fn advance_file_compare(event: &TransferEvent, cx: &mut App) {
    let (dest_path, outcome) = match event {
        TransferEvent::Completed { transfer_id } => {
            let Some(dest_path) = compare_destination_for_transfer(*transfer_id, cx) else {
                return;
            };
            (dest_path, Ok(()))
        }
        TransferEvent::Failed(failure) => {
            let Some(dest_path) = compare_destination_for_transfer(failure.transfer_id, cx) else {
                return;
            };
            (
                dest_path,
                Err("Download of file for comparison failed.".to_string()),
            )
        }
        TransferEvent::PlanFailed { plan_id, error } => {
            let Some(dest_path) = compare_destination_for_plan(*plan_id, cx) else {
                return;
            };
            (
                dest_path,
                Err(format!(
                    "Could not download file for comparison: {}",
                    error.title
                )),
            )
        }
        TransferEvent::PlanCancelled { plan_id } => {
            let Some(dest_path) = compare_destination_for_plan(*plan_id, cx) else {
                return;
            };
            if cx
                .resources()
                .compare_sessions
                .is_failed_destination(&dest_path)
            {
                // PlanCancelled fires before cancelled workers finish draining;
                // wait for their job-level terminal events before deleting files.
                return;
            }
            (
                dest_path,
                Err("Comparison download was cancelled.".to_string()),
            )
        }
        TransferEvent::Skipped { transfer_id } => {
            let Some(dest_path) = compare_destination_for_transfer(*transfer_id, cx) else {
                return;
            };
            (
                dest_path,
                Err("Comparison download was cancelled.".to_string()),
            )
        }
        _ => return,
    };

    let advance = cx
        .resources_mut()
        .compare_sessions
        .on_destination_finished(&dest_path, outcome);
    handle_compare_advance(advance, cx);
}

/// Maximum time to wait for cancelled peer downloads to report job-level
/// terminal events before removing the comparison temp directory anyway.
const COMPARE_PEER_CLEANUP_TIMEOUT_SECS: u64 = 15;

pub(crate) fn handle_compare_advance(advance: CompareAdvance, cx: &mut App) {
    match advance {
        CompareAdvance::NotMatched | CompareAdvance::Waiting => {}
        CompareAdvance::Failed {
            request_id,
            owner_tab_id,
            message,
            cleanup_dir,
            peer_destinations,
        } => {
            if peer_destinations.is_empty() {
                cleanup_comparison_dir_in_background(request_id, cleanup_dir, cx);
            } else {
                cancel_peer_compare_downloads(&peer_destinations, owner_tab_id, cx);
                cx.spawn(async move |cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(
                            COMPARE_PEER_CLEANUP_TIMEOUT_SECS,
                        ))
                        .await;
                    cx.update(|cx| {
                        if let Some(dir) = cx
                            .resources_mut()
                            .compare_sessions
                            .expire_failed_request(request_id)
                        {
                            cleanup_comparison_dir_in_background(request_id, dir, cx);
                        }
                    });
                })
                .detach();
            }
            show_status_in_owning_window(owner_tab_id, message, cx);
        }
        CompareAdvance::CleanupAfterFailure {
            request_id,
            cleanup_dir,
        } => {
            cleanup_comparison_dir_in_background(request_id, cleanup_dir, cx);
        }
        CompareAdvance::ReadyToLaunch {
            request_id,
            owner_tab_id,
            left_path,
            right_path,
            cleanup_dir,
        } => {
            let launch_task = spawn_file_compare_launch(
                request_id,
                std::path::PathBuf::from(left_path.as_str()),
                std::path::PathBuf::from(right_path.as_str()),
                Some(cleanup_dir),
                cx,
            );
            cx.spawn(async move |cx| {
                let message = match launch_task.await {
                    Ok(ok_message) => ok_message,
                    Err(error_message) => error_message,
                };
                cx.update(|cx| {
                    show_status_in_owning_window(owner_tab_id, message, cx);
                });
            })
            .detach();
        }
    }
}

fn advance_file_preview(event: &TransferEvent, cx: &mut App) {
    let (dest_path, outcome) = match event {
        TransferEvent::Completed { transfer_id } => {
            let Some(dest_path) = compare_destination_for_transfer(*transfer_id, cx) else {
                return;
            };
            (dest_path, Ok(()))
        }
        TransferEvent::Failed(failure) => {
            let Some(dest_path) = compare_destination_for_transfer(failure.transfer_id, cx) else {
                return;
            };
            (
                dest_path,
                Err("Download for Quick Look failed.".to_string()),
            )
        }
        TransferEvent::PlanFailed { plan_id, error } => {
            let Some(dest_path) = compare_destination_for_plan(*plan_id, cx) else {
                return;
            };
            (
                dest_path,
                Err(format!(
                    "Could not download file for Quick Look: {}",
                    error.title
                )),
            )
        }
        TransferEvent::PlanCancelled { plan_id } => {
            let Some(dest_path) = compare_destination_for_plan(*plan_id, cx) else {
                return;
            };
            (
                dest_path,
                Err("Quick Look download was cancelled.".to_string()),
            )
        }
        TransferEvent::Skipped { transfer_id } => {
            let Some(dest_path) = compare_destination_for_transfer(*transfer_id, cx) else {
                return;
            };
            (
                dest_path,
                Err("Quick Look download was cancelled.".to_string()),
            )
        }
        _ => return,
    };

    let advance = cx
        .resources_mut()
        .preview_sessions
        .on_destination_finished(&dest_path, outcome);
    match advance {
        PreviewAdvance::NotMatched => {}
        PreviewAdvance::Superseded {
            request_id,
            cleanup_dir,
        } => {
            cleanup_preview_dir_in_background(request_id, cleanup_dir, cx);
        }
        PreviewAdvance::Failed {
            request_id,
            owner_tab_id,
            message,
            cleanup_dir,
            is_latest,
        } => {
            cleanup_preview_dir_in_background(request_id, cleanup_dir, cx);
            if is_latest {
                show_status_in_owning_window(owner_tab_id, message, cx);
            }
        }
        PreviewAdvance::ReadyToLaunch {
            request_id,
            owner_tab_id,
            file_path,
            cleanup_dir,
        } => {
            let launch_task = spawn_quick_look_launch(
                request_id,
                std::path::PathBuf::from(file_path.as_str()),
                Some(cleanup_dir),
                cx,
            );
            cx.spawn(async move |cx| {
                let message = match launch_task.await {
                    Ok(ok_message) => ok_message,
                    Err(error_message) => error_message,
                };
                cx.update(|cx| {
                    show_status_in_owning_window(owner_tab_id, message, cx);
                });
            })
            .detach();
        }
    }
}

fn advance_conflict_compare(event: &TransferEvent, cx: &mut App) {
    let (dest_path, outcome) = match event {
        TransferEvent::Completed { transfer_id } => {
            let Some(dest_path) = compare_destination_for_transfer(*transfer_id, cx) else {
                return;
            };
            (dest_path, Ok(()))
        }
        TransferEvent::Failed(failure) => {
            let Some(dest_path) = compare_destination_for_transfer(failure.transfer_id, cx) else {
                return;
            };
            (
                dest_path,
                Err("Download of remote copy for comparison failed.".to_string()),
            )
        }
        // Planning and dispatch failures never reach `TransferFailed`, so a
        // plan that dies before its job runs would otherwise leave the modal
        // stuck on “Comparing…”. The plan's destination root identifies the
        // comparison request.
        TransferEvent::PlanFailed { plan_id, error } => {
            let Some(dest_path) = compare_destination_for_plan(*plan_id, cx) else {
                return;
            };
            (
                dest_path,
                Err(format!(
                    "Could not download the remote copy: {}",
                    error.title
                )),
            )
        }
        TransferEvent::PlanCancelled { plan_id } => {
            let Some(dest_path) = compare_destination_for_plan(*plan_id, cx) else {
                return;
            };
            (
                dest_path,
                Err("Comparison download was cancelled.".to_string()),
            )
        }
        // A child cancel emits only `TransferSkipped`; cancelling a plan root
        // is reported as `TransferPlanCancelled`. Both mean this comparison
        // download stopped before producing its copy.
        TransferEvent::Skipped { transfer_id } => {
            let Some(dest_path) = compare_destination_for_transfer(*transfer_id, cx) else {
                return;
            };
            (
                dest_path,
                Err("Comparison download was cancelled.".to_string()),
            )
        }
        _ => return,
    };
    apply_compare_outcome(&dest_path, outcome, cx);
}

fn cancel_peer_compare_downloads(
    peer_destinations: &[LocalPath],
    owner_tab_id: TabId,
    cx: &mut App,
) {
    let mut cancel_targets: Vec<(TransferId, Option<TransferPlanId>)> = Vec::new();
    for job in &cx.transfers().jobs {
        let TransferEndpoint::Local(path) = &job.destination else {
            continue;
        };
        if !peer_destinations.contains(path)
            || matches!(
                job.state,
                macsftp_core::TransferState::Completed
                    | macsftp_core::TransferState::Skipped
                    | macsftp_core::TransferState::Failed { .. }
            )
        {
            continue;
        }
        let Some(existing_plan_id) = cx.transfers().plan_id_for_job(job.id) else {
            continue;
        };
        let (transfer_id, plan_id) = match cx.transfers().find_plan(existing_plan_id) {
            Some(plan)
                if !matches!(
                    plan.state,
                    macsftp_core::TransferPlanState::Completed
                        | macsftp_core::TransferPlanState::Cancelled
                        | macsftp_core::TransferPlanState::Failed { .. }
                ) =>
            {
                (plan.root_job_id, Some(plan.id))
            }
            _ => (job.id, None),
        };
        if !cancel_targets.contains(&(transfer_id, plan_id)) {
            cancel_targets.push((transfer_id, plan_id));
        }
    }
    if cancel_targets.is_empty() {
        return;
    }

    let mut windows = workspace_windows(cx);
    windows.sort_by_key(|window| {
        !window
            .read(cx)
            .map(|workspace| workspace.owns_tab(owner_tab_id))
            .unwrap_or(false)
    });
    for window in windows {
        let sent_ids: Vec<TransferId> = match window.update(cx, |workspace, _window, cx| {
            let mut sent = Vec::new();
            for (transfer_id, plan_id) in &cancel_targets {
                if workspace.send_command(
                    AppCommand::CancelTransfer {
                        transfer_id: *transfer_id,
                        plan_id: *plan_id,
                    },
                    cx,
                ) {
                    sent.push(*transfer_id);
                }
            }
            sent
        }) {
            Ok(sent) => sent,
            Err(_) => continue,
        };
        for transfer_id in sent_ids {
            cx.mark_transfer_cancelling(transfer_id);
        }
        cx.refresh_windows();
        return;
    }
}

fn compare_destination_for_transfer(transfer_id: TransferId, cx: &App) -> Option<LocalPath> {
    let job = cx.transfers().find_job(transfer_id)?;
    match &job.destination {
        TransferEndpoint::Local(path) => Some(path.clone()),
        _ => None,
    }
}

fn compare_destination_for_plan(plan_id: TransferPlanId, cx: &App) -> Option<LocalPath> {
    let plan = cx.transfers().find_plan(plan_id)?;
    match &plan.destination_root {
        TransferEndpoint::Local(path) => Some(path.clone()),
        _ => None,
    }
}

fn apply_compare_outcome(dest_path: &LocalPath, outcome: Result<(), String>, cx: &mut App) {
    if !dest_path.as_str().contains("conflict-remote") {
        return;
    }
    let matching_session = cx
        .resources()
        .edit_sessions
        .sessions()
        .find(|session| {
            session.phase == EditPhase::RemoteConflict
                && crate::workspace::conflict_remote_path(&session.local_temp_path).as_str()
                    == dest_path.as_str()
        })
        .cloned();

    let Some(session) = matching_session else {
        return;
    };

    for window in workspace_windows(cx) {
        if let Err(error) = window.update(cx, |workspace, _window, cx| {
            if !workspace.owns_tab(session.tab_id) {
                return;
            }
            // Only the workspace that started this session's comparison may
            // consume its result; another tab's modal owns different state.
            if workspace.modal_inputs.conflict_compare_session != Some(session.id) {
                return;
            }
            workspace.modal_inputs.conflict_compare_loading = false;
            match &outcome {
                Ok(()) => {
                    workspace.modal_inputs.conflict_compare_error = None;
                    if let Some(tool) = macsftp_platform::detect_default_diff_tool() {
                        let local = std::path::Path::new(session.local_temp_path.as_str());
                        let remote = std::path::Path::new(dest_path.as_str());
                        if !local.is_file() || !remote.is_file() {
                            workspace.modal_inputs.conflict_compare_error = Some(
                                "The comparison copy is missing. Try Compare Changes again.".into(),
                            );
                        } else if let Err(error) = tool.launch(local, remote) {
                            warn!(error = %error, "could not launch diff tool after download");
                            workspace.modal_inputs.conflict_compare_error =
                                Some(format!("Could not launch {}: {}", tool.name(), error));
                        }
                    } else {
                        workspace.modal_inputs.conflict_compare_error = Some(
                            "No supported diff tool found (/usr/bin/opendiff or code).".into(),
                        );
                    }
                }
                Err(message) => {
                    workspace.modal_inputs.conflict_compare_error = Some(message.clone());
                }
            }
            cx.notify();
        }) {
            warn!(error = %error, "could not update conflict compare state");
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::base::Root;
    use gpui_kit::{AppContext as _, TestAppContext, WindowHandle};
    use macsftp_core::{
        AppCommand, AppEvent, AuthCredential, ConflictPolicy, ConflictRequestId, ConnectionKey,
        ConnectionPoolIdentity, ConnectionSettings, ConnectionState, EditCheckId, EditPhase,
        EditSession, EditSessionId, ErrorCode, FileKind, LocalPath, MetadataPolicy, ProfileId,
        RemoteEditSnapshotCheckFailed, RemoteEditSnapshotChecked, RemoteEditSnapshotDispatchFailed,
        RemoteEntry, RemoteEventScope, RemotePath, RemoteScoped, RemoteSnapshot,
        RuntimeBridgeConfig, SessionId, TabId, Timestamp, TransferConflictPrompt,
        TransferDirection, TransferEndpoint, TransferFailure, TransferId, TransferJob,
        TransferPlan, TransferPlanId, TransferPlanProgress, TransferPlanSnapshot,
        TransferPlanState, TransferState, UserFacingError, WindowSessionId,
    };
    use macsftp_platform::AppPaths;
    use macsftp_sftp::{BridgeChannels, RuntimeClient};
    use macsftp_storage::ConfigStore;
    use macsftp_ui::Theme;

    use super::{dispatch_event, present_orphaned_transfer_conflicts, set_edit_opener};
    use crate::app_actions;
    use crate::resources::{ActiveResources, ActiveTransfers, AppResources, SharedTransfers};
    use crate::workspace::Workspace;

    thread_local! {
        static OPENER_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    fn mock_edit_opener(_temp: &LocalPath, _editor: Option<&str>) -> std::io::Result<()> {
        OPENER_CALLS.with(|calls| calls.set(calls.get() + 1));
        Ok(())
    }

    /// The saved-profile connection identity shared by every edit fixture in
    /// this module; the coordinator never reads it, but `EditSession` requires
    /// a well-formed key.
    fn test_connection_key() -> ConnectionKey {
        ConnectionKey::new(
            &ConnectionSettings {
                host: "srv.example.com".into(),
                port: 22,
                username: "alex".into(),
                auth: AuthCredential::Password {
                    password: "unused".into(),
                },
                route: macsftp_core::ResolvedConnectionRoute::Direct,
            },
            ConnectionPoolIdentity::Ephemeral(SessionId(1)),
        )
    }

    fn seed_transfer(cx: &mut TestAppContext, job: TransferJob) {
        let plan = TransferPlan {
            id: TransferPlanId(job.id.0),
            root_job_id: job.id,
            remote_connection_key: None,
            source_root: job.source.clone(),
            destination_root: job.destination.clone(),
            state: TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: None,
            child_jobs: Vec::new(),
            conflict_policy: job.conflict_policy.clone(),
        };
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanStarted(Box::new(TransferPlanSnapshot {
                    plan,
                    root_job: job,
                })),
                cx,
            );
        });
    }

    /// Register a `Downloading` edit session whose temp path is a real file on
    /// disk (so the success path's mtime read succeeds) and seed a matching
    /// download job (id = `transfer_id`, destination = that temp path) into the
    /// transfer store. Returns the session id and its temp path.
    fn seed_downloading_edit(
        cx: &mut TestAppContext,
        label: &str,
        transfer_id: TransferId,
    ) -> (macsftp_core::EditSessionId, LocalPath) {
        // Mirror production's `<edits_dir>/<run>/<session>/<file>` layout: a per-call
        // session directory holding the temp file. The failure path removes
        // this directory, so it must NOT be the shared OS temp dir.
        let session_dir = std::env::temp_dir().join(format!(
            "macsftp-edit-{label}-{}-{}",
            std::process::id(),
            transfer_id.0
        ));
        std::fs::create_dir_all(&session_dir).expect("create edit session dir");
        let temp_file = session_dir.join("a.txt");
        std::fs::write(&temp_file, b"remote contents").expect("write edit temp file");
        let temp_path = LocalPath::new(temp_file.to_string_lossy().as_ref());

        let now = Timestamp::from_secs_since_epoch(10);
        let session_id = cx.update(|cx| {
            let id = cx.resources_mut().edit_sessions.next_id();
            let session = EditSession {
                id,
                remote_path: RemotePath::new("/srv/a.txt"),
                io_path: RemotePath::new("/srv/a.txt"),
                tab_id: TabId(1),
                session_epoch: 1,
                profile_id: ProfileId(1),
                connection_key: test_connection_key(),
                local_temp_path: temp_path.clone(),
                phase: EditPhase::Downloading,
                remote_snapshot: RemoteSnapshot {
                    size: Some(15),
                    modified_at: Some(now),
                },
                pending_check_id: None,
                checking_local_mtime: None,
                local_modified: false,
                local_baseline: None,
            };
            cx.resources_mut().edit_sessions.register(session);
            id
        });

        let job = TransferJob {
            id: transfer_id,
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
            destination: TransferEndpoint::Local(temp_path.clone()),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        seed_transfer(cx, job);

        (session_id, temp_path)
    }

    /// Register an `UploadingBack` edit session whose temp path is a real file
    /// on disk, and seed a matching UPLOAD job (id = `transfer_id`, *source* =
    /// that temp path, destination = the remote origin) into the transfer
    /// store. `baseline` becomes the session's `remote_snapshot` so a test can
    /// assert it gets rebased on success. Returns the session id and temp path.
    fn seed_uploading_back_edit(
        cx: &mut TestAppContext,
        label: &str,
        transfer_id: TransferId,
        baseline: RemoteSnapshot,
    ) -> (macsftp_core::EditSessionId, LocalPath) {
        let temp_file = std::env::temp_dir().join(format!(
            "macsftp-upload-{label}-{}-{}.txt",
            std::process::id(),
            transfer_id.0
        ));
        std::fs::write(&temp_file, b"locally edited contents").expect("write edit temp file");
        let temp_path = LocalPath::new(temp_file.to_string_lossy().as_ref());

        let now = Timestamp::from_secs_since_epoch(10);
        let session_id = cx.update(|cx| {
            let id = cx.resources_mut().edit_sessions.next_id();
            let session = EditSession {
                id,
                remote_path: RemotePath::new("/srv/a.txt"),
                io_path: RemotePath::new("/srv/a.txt"),
                tab_id: TabId(1),
                session_epoch: 1,
                profile_id: ProfileId(1),
                connection_key: test_connection_key(),
                local_temp_path: temp_path.clone(),
                phase: EditPhase::UploadingBack,
                remote_snapshot: baseline,
                pending_check_id: None,
                checking_local_mtime: None,
                local_modified: false,
                local_baseline: None,
            };
            cx.resources_mut().edit_sessions.register(session);
            id
        });

        let job = TransferJob {
            id: transfer_id,
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(temp_path.clone()),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        seed_transfer(cx, job);

        (session_id, temp_path)
    }

    /// Open a window whose first tab (`TabId(1)`, from the fresh `AppResources`
    /// counter — matching the seeded session's `tab_id`) has a remote listing
    /// holding a single entry for `/srv/a.txt` at the given stale
    /// `(size, modified_at)`. Returns the window so a test can read the entry
    /// back after dispatching the completion.
    fn window_with_stale_remote_entry(
        cx: &mut TestAppContext,
        size: Option<u64>,
        modified_at: Option<Timestamp>,
    ) -> WindowHandle<Workspace> {
        let channels = BridgeChannels::new(&RuntimeBridgeConfig::default());
        let client = RuntimeClient::new(channels.command_tx.clone());
        let window = cx
            .add_window(|window, cx| Workspace::new(client, WindowSessionId(1), None, window, cx));
        window
            .update(cx, |workspace, _window, _cx| {
                let tab = workspace
                    .left_tab_mut()
                    .expect("window opens with TabId(1) on left");
                tab.switch_to_remote("srv".to_string(), false);
                tab.remote_mut().expect("remote tab").pane.entries = vec![RemoteEntry {
                    name: "a.txt".to_string(),
                    path: RemotePath::new("/srv/a.txt"),
                    kind: FileKind::File,
                    size,
                    permissions: Some(0o644),
                    modified_at,
                    link_target: None,
                }];
            })
            .expect("seed the tab's remote listing");
        window
    }

    fn install_test_globals(cx: &mut TestAppContext, label: &str) {
        let app_paths = test_app_paths(label);
        let config = ConfigStore::with_defaults(app_paths.config_file.clone());
        cx.update(|cx| {
            Theme::dark().install(cx);
            app_actions::init(cx);
            cx.set_global(AppResources::load_for_test(app_paths, config));
            cx.set_global(SharedTransfers::default());
            set_edit_opener(mock_edit_opener);
        });
    }

    #[gpui_kit::test]
    fn download_completion_moves_edit_session_to_editing(cx: &mut TestAppContext) {
        install_test_globals(cx, "edit-editing");
        let transfer_id = TransferId(42);
        let (session_id, _temp_path) = seed_downloading_edit(cx, "editing", transfer_id);

        cx.update(|cx| {
            dispatch_event(AppEvent::TransferCompleted { transfer_id }, cx);
        });
        cx.run_until_parked();

        cx.read(|cx| {
            let session = cx
                .resources()
                .edit_sessions
                .session(session_id)
                .expect("edit session survives completion");
            assert_eq!(session.phase, EditPhase::Editing);
        });
        assert_eq!(
            OPENER_CALLS.with(|calls| calls.get()),
            1,
            "editor opened exactly once on success"
        );
    }

    #[gpui_kit::test]
    fn unrelated_transfer_sharing_temp_path_does_not_drive_edit_session(cx: &mut TestAppContext) {
        install_test_globals(cx, "edit-misattr");
        // A Downloading edit session for /srv/a.txt whose temp path the unrelated
        // transfer below will collide with.
        let edit_transfer = TransferId(60);
        let (session_id, temp_path) = seed_downloading_edit(cx, "misattr", edit_transfer);

        // A SEPARATE transfer that happens to write to the SAME local temp path
        // but is an UPLOAD to a DIFFERENT remote — e.g. a stray user transfer
        // whose destination collided. Its completion must NOT advance the edit
        // session out of Downloading (which would open the editor before the
        // real download landed).
        let now = Timestamp::from_secs_since_epoch(10);
        let unrelated = TransferId(61);
        let job = TransferJob {
            id: unrelated,
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(temp_path.clone()),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/unrelated.txt")),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        seed_transfer(cx, job);
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: unrelated,
                },
                cx,
            );
        });

        cx.read(|cx| {
            let session = cx
                .resources()
                .edit_sessions
                .session(session_id)
                .expect("edit session must survive an unrelated transfer");
            assert_eq!(
                session.phase,
                EditPhase::Downloading,
                "an unrelated transfer sharing the temp path must not advance the edit session"
            );
        });
        assert_eq!(
            OPENER_CALLS.with(|calls| calls.get()),
            0,
            "the editor must not open for an unrelated transfer"
        );
    }

    #[gpui_kit::test]
    fn download_failure_removes_session_and_surfaces_error(cx: &mut TestAppContext) {
        install_test_globals(cx, "edit-failed");
        // A window owning the session's tab (`TabId(1)`) so the failure status
        // has somewhere to land.
        let window = window_with_stale_remote_entry(cx, Some(15), None);
        let transfer_id = TransferId(43);
        let (session_id, temp_path) = seed_downloading_edit(cx, "failed", transfer_id);
        // The temp file's parent dir is the per-session directory the fix must
        // clean up on failure.
        let session_dir = std::path::Path::new(temp_path.as_str())
            .parent()
            .expect("temp file has a parent dir")
            .to_path_buf();
        assert!(
            session_dir.exists(),
            "session temp dir exists before failure"
        );

        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferFailed(TransferFailure {
                    transfer_id,
                    error: UserFacingError::new(
                        macsftp_core::ErrorCode::Unknown,
                        "boom",
                        "download exploded",
                    ),
                }),
                cx,
            );
        });

        cx.read(|cx| {
            assert!(
                cx.resources().edit_sessions.session(session_id).is_none(),
                "a failed download must remove the session, not park it as Failed"
            );
        });
        assert!(
            !session_dir.exists(),
            "the session's temp directory must be cleaned up on failure"
        );
        cx.read(|cx| {
            let workspace = window.read(cx).expect("window is open");
            let status = workspace
                .status_message_for_test()
                .expect("failure surfaces a status message");
            assert!(
                status.contains("a.txt"),
                "status names the file, was {status:?}"
            );
        });
        assert_eq!(
            OPENER_CALLS.with(|calls| calls.get()),
            0,
            "editor is not opened on failure"
        );
    }

    #[gpui_kit::test]
    fn upload_back_completion_rebases_snapshot_and_returns_to_editing(cx: &mut TestAppContext) {
        install_test_globals(cx, "upload-ok");
        let transfer_id = TransferId(50);
        // A stale baseline that must be overwritten by the uploaded file's own
        // (size, mtime) after the upload completes.
        let stale = RemoteSnapshot {
            size: Some(1),
            modified_at: Some(Timestamp::from_secs_since_epoch(1)),
        };
        // A window whose tab (`TabId(1)`) lists `/srv/a.txt` at the same stale
        // (size, mtime). Its listing baseline must be rebased alongside the
        // session snapshot so a second save is not judged against stale data.
        let window = window_with_stale_remote_entry(cx, stale.size, stale.modified_at);
        let (session_id, temp_path) = seed_uploading_back_edit(cx, "ok", transfer_id, stale);
        let disk_len = std::fs::metadata(temp_path.as_str())
            .expect("temp file exists")
            .len();

        cx.update(|cx| {
            dispatch_event(AppEvent::TransferCompleted { transfer_id }, cx);
        });
        cx.run_until_parked();

        let rebased = cx.read(|cx| {
            let session = cx
                .resources()
                .edit_sessions
                .session(session_id)
                .expect("session survives upload completion");
            assert_eq!(
                session.phase,
                EditPhase::Editing,
                "successful upload-back returns to Editing"
            );
            assert_eq!(
                session.remote_snapshot.size,
                Some(disk_len),
                "remote snapshot is rebased to the uploaded file's size"
            );
            assert!(
                session.remote_snapshot != stale,
                "the stale baseline must be replaced"
            );
            session.remote_snapshot
        });
        // The owning tab's listing entry must be rebased to the SAME values as
        // the session snapshot, so the next explicit upload check compares a
        // consistent baseline and does not flag a spurious RemoteConflict.
        cx.read(|cx| {
            let workspace = window.read(cx).expect("window is open");
            let synced = workspace
                .remote_entry_snapshot(TabId(1), &RemotePath::new("/srv/a.txt"))
                .expect("listing still holds the edited file");
            assert_eq!(
                synced, rebased,
                "the listing entry must be rebased to match the session snapshot"
            );
            assert!(
                synced != stale,
                "the stale listing baseline must be replaced"
            );
        });
        assert_eq!(
            OPENER_CALLS.with(|calls| calls.get()),
            0,
            "upload-back must not reopen the editor"
        );
    }

    #[gpui_kit::test]
    fn upload_back_truncates_rebased_snapshot_mtime_to_whole_seconds(cx: &mut TestAppContext) {
        install_test_globals(cx, "upload-trunc");
        let transfer_id = TransferId(52);
        let stale = RemoteSnapshot {
            size: Some(1),
            modified_at: Some(Timestamp::from_secs_since_epoch(1)),
        };
        let window = window_with_stale_remote_entry(cx, stale.size, stale.modified_at);
        let (session_id, temp_path) = seed_uploading_back_edit(cx, "trunc", transfer_id, stale);
        // Stamp the temp file with a mtime carrying a sub-second component, so a
        // naive rebase would store that fractional mtime and later disagree with
        // the server's whole-second listing.
        let sub_second = std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(1_234)
            + std::time::Duration::from_nanos(837_000_000);
        std::fs::File::open(temp_path.as_str())
            .expect("temp file exists")
            .set_times(std::fs::FileTimes::new().set_modified(sub_second))
            .expect("stamp sub-second mtime");

        cx.update(|cx| {
            dispatch_event(AppEvent::TransferCompleted { transfer_id }, cx);
        });
        cx.run_until_parked();

        cx.read(|cx| {
            let session = cx
                .resources()
                .edit_sessions
                .session(session_id)
                .expect("session survives upload completion");
            let modified = session
                .remote_snapshot
                .modified_at
                .expect("rebased snapshot carries a mtime");
            // The rebased mtime must equal its own whole-second truncation:
            // no fractional component survives.
            assert_eq!(
                modified,
                modified.truncated_to_secs(),
                "rebased snapshot mtime must be truncated to whole seconds"
            );
            assert_eq!(
                modified,
                Timestamp::from_secs_since_epoch(1_234),
                "the whole-second part of the local mtime is preserved"
            );
        });
        // The tab's listing entry is rebased to the same truncated value, so a
        // subsequent refresh with the server's whole-second mtime agrees.
        cx.read(|cx| {
            let workspace = window.read(cx).expect("window is open");
            let synced = workspace
                .remote_entry_snapshot(TabId(1), &RemotePath::new("/srv/a.txt"))
                .expect("listing still holds the edited file");
            assert_eq!(
                synced.modified_at,
                Some(Timestamp::from_secs_since_epoch(1_234)),
                "the listing baseline is also whole-second"
            );
        });
    }

    #[gpui_kit::test]
    fn upload_back_failure_returns_to_editing_without_rebasing(cx: &mut TestAppContext) {
        install_test_globals(cx, "upload-fail");
        let transfer_id = TransferId(51);
        let baseline = RemoteSnapshot {
            size: Some(7),
            modified_at: Some(Timestamp::from_secs_since_epoch(70)),
        };
        let (session_id, _temp_path) = seed_uploading_back_edit(cx, "fail", transfer_id, baseline);

        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferFailed(TransferFailure {
                    transfer_id,
                    error: UserFacingError::new(
                        macsftp_core::ErrorCode::Unknown,
                        "boom",
                        "upload exploded",
                    ),
                }),
                cx,
            );
        });

        cx.read(|cx| {
            let session = cx
                .resources()
                .edit_sessions
                .session(session_id)
                .expect("session survives upload failure");
            assert_eq!(
                session.phase,
                EditPhase::Editing,
                "failed upload-back returns to Editing so the user can retry"
            );
            assert_eq!(
                session.remote_snapshot, baseline,
                "a failed upload must not rebase the remote snapshot"
            );
        });
    }

    #[gpui_kit::test]
    fn download_plan_failed_plan_cancelled_and_skipped_release_edit_session(
        cx: &mut TestAppContext,
    ) {
        install_test_globals(cx, "edit-dl-terminal");

        // 1. PlanFailed
        let (session_failed, temp_failed) =
            seed_downloading_edit(cx, "dl-plan-fail", TransferId(151));
        let plan_failed_id = TransferPlanId(151);
        let plan_failed = TransferPlan {
            id: plan_failed_id,
            root_job_id: TransferId(151),
            remote_connection_key: None,
            source_root: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
            destination_root: TransferEndpoint::Local(temp_failed),
            state: TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: None,
            child_jobs: Vec::new(),
            conflict_policy: ConflictPolicy::default(),
        };
        let root_failed = cx.read(|cx| {
            cx.transfers()
                .find_job(TransferId(151))
                .expect("seeded download job")
                .clone()
        });
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanStarted(Box::new(TransferPlanSnapshot {
                    plan: plan_failed,
                    root_job: root_failed,
                })),
                cx,
            );
            dispatch_event(
                AppEvent::TransferPlanFailed {
                    plan_id: plan_failed_id,
                    error: UserFacingError::new(
                        macsftp_core::ErrorCode::NetworkError,
                        "plan failed",
                        "disconnected during planning",
                    ),
                },
                cx,
            );
        });
        cx.read(|cx| {
            assert!(
                cx.resources()
                    .edit_sessions
                    .session(session_failed)
                    .is_none(),
                "TransferPlanFailed must release Downloading edit session"
            );
        });

        // 2. PlanCancelled
        let (session_cancelled, temp_cancelled) =
            seed_downloading_edit(cx, "dl-plan-cancel", TransferId(152));
        let plan_cancelled_id = TransferPlanId(152);
        let plan_cancelled = TransferPlan {
            id: plan_cancelled_id,
            root_job_id: TransferId(152),
            remote_connection_key: None,
            source_root: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
            destination_root: TransferEndpoint::Local(temp_cancelled),
            state: TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: None,
            child_jobs: Vec::new(),
            conflict_policy: ConflictPolicy::default(),
        };
        let root_cancelled = cx.read(|cx| {
            cx.transfers()
                .find_job(TransferId(152))
                .expect("seeded download job")
                .clone()
        });
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanStarted(Box::new(TransferPlanSnapshot {
                    plan: plan_cancelled,
                    root_job: root_cancelled,
                })),
                cx,
            );
            dispatch_event(
                AppEvent::TransferPlanCancelled {
                    plan_id: plan_cancelled_id,
                },
                cx,
            );
        });
        cx.read(|cx| {
            assert!(
                cx.resources()
                    .edit_sessions
                    .session(session_cancelled)
                    .is_none(),
                "TransferPlanCancelled must release Downloading edit session"
            );
        });

        // 3. Skipped
        let (session_skipped, _temp_skipped) =
            seed_downloading_edit(cx, "dl-skipped", TransferId(153));
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferSkipped {
                    transfer_id: TransferId(153),
                },
                cx,
            );
        });
        cx.read(|cx| {
            assert!(
                cx.resources()
                    .edit_sessions
                    .session(session_skipped)
                    .is_none(),
                "TransferSkipped must release Downloading edit session"
            );
        });
    }

    #[gpui_kit::test]
    fn upload_back_plan_failed_plan_cancelled_and_skipped_return_to_editing(
        cx: &mut TestAppContext,
    ) {
        install_test_globals(cx, "edit-ul-terminal");
        let baseline = RemoteSnapshot {
            size: Some(7),
            modified_at: Some(Timestamp::from_secs_since_epoch(70)),
        };

        // 1. PlanFailed
        let (session_failed, temp_failed) =
            seed_uploading_back_edit(cx, "ul-plan-fail", TransferId(161), baseline);
        let plan_failed_id = TransferPlanId(161);
        let plan_failed = TransferPlan {
            id: plan_failed_id,
            root_job_id: TransferId(161),
            remote_connection_key: None,
            source_root: TransferEndpoint::Local(temp_failed),
            destination_root: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
            state: TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: None,
            child_jobs: Vec::new(),
            conflict_policy: ConflictPolicy::default(),
        };
        let root_failed = cx.read(|cx| {
            cx.transfers()
                .find_job(TransferId(161))
                .expect("seeded upload job")
                .clone()
        });
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanStarted(Box::new(TransferPlanSnapshot {
                    plan: plan_failed,
                    root_job: root_failed,
                })),
                cx,
            );
            dispatch_event(
                AppEvent::TransferPlanFailed {
                    plan_id: plan_failed_id,
                    error: UserFacingError::new(
                        macsftp_core::ErrorCode::NetworkError,
                        "plan failed",
                        "disconnected during upload planning",
                    ),
                },
                cx,
            );
        });
        cx.read(|cx| {
            let session = cx
                .resources()
                .edit_sessions
                .session(session_failed)
                .expect("session survives upload plan failure");
            assert_eq!(
                session.phase,
                EditPhase::Editing,
                "TransferPlanFailed must return UploadingBack session to Editing"
            );
            assert_eq!(session.remote_snapshot, baseline);
        });

        // 2. PlanCancelled
        let (session_cancelled, temp_cancelled) =
            seed_uploading_back_edit(cx, "ul-plan-cancel", TransferId(162), baseline);
        let plan_cancelled_id = TransferPlanId(162);
        let plan_cancelled = TransferPlan {
            id: plan_cancelled_id,
            root_job_id: TransferId(162),
            remote_connection_key: None,
            source_root: TransferEndpoint::Local(temp_cancelled),
            destination_root: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
            state: TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: None,
            child_jobs: Vec::new(),
            conflict_policy: ConflictPolicy::default(),
        };
        let root_cancelled = cx.read(|cx| {
            cx.transfers()
                .find_job(TransferId(162))
                .expect("seeded upload job")
                .clone()
        });
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanStarted(Box::new(TransferPlanSnapshot {
                    plan: plan_cancelled,
                    root_job: root_cancelled,
                })),
                cx,
            );
            dispatch_event(
                AppEvent::TransferPlanCancelled {
                    plan_id: plan_cancelled_id,
                },
                cx,
            );
        });
        cx.read(|cx| {
            let session = cx
                .resources()
                .edit_sessions
                .session(session_cancelled)
                .expect("session survives upload plan cancellation");
            assert_eq!(
                session.phase,
                EditPhase::Editing,
                "TransferPlanCancelled must return UploadingBack session to Editing"
            );
            assert_eq!(session.remote_snapshot, baseline);
        });

        // 3. Skipped
        let (session_skipped, _temp_skipped) =
            seed_uploading_back_edit(cx, "ul-skipped", TransferId(163), baseline);
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferSkipped {
                    transfer_id: TransferId(163),
                },
                cx,
            );
        });
        cx.read(|cx| {
            let session = cx
                .resources()
                .edit_sessions
                .session(session_skipped)
                .expect("session survives skipped upload");
            assert_eq!(
                session.phase,
                EditPhase::Editing,
                "TransferSkipped must return UploadingBack session to Editing"
            );
            assert_eq!(session.remote_snapshot, baseline);
        });
    }

    #[gpui_kit::test]
    fn transfer_events_are_reduced_once_and_conflict_has_one_window_owner(cx: &mut TestAppContext) {
        let app_paths = test_app_paths("single-owner");
        let config = ConfigStore::with_defaults(app_paths.config_file.clone());
        cx.update(|cx| {
            Theme::dark().install(cx);
            app_actions::init(cx);
            cx.set_global(AppResources::load_for_test(app_paths, config));
            cx.set_global(SharedTransfers::default());
        });

        let channels = BridgeChannels::new(&RuntimeBridgeConfig::default());
        let first_client = RuntimeClient::new(channels.command_tx.clone());
        let second_client = RuntimeClient::new(channels.command_tx.clone());
        let first = super::WorkspaceWindow::Root(cx.add_window(|window, cx| {
            let workspace =
                cx.new(|cx| Workspace::new(first_client, WindowSessionId(1), None, window, cx));
            Root::new(workspace, window, cx)
        }));
        let second = super::WorkspaceWindow::Root(cx.add_window(|window, cx| {
            let workspace =
                cx.new(|cx| Workspace::new(second_client, WindowSessionId(2), None, window, cx));
            Root::new(workspace, window, cx)
        }));

        let now = Timestamp::from_secs_since_epoch(10);
        let plan_id = TransferPlanId(1);
        let root_job = TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/source")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/source")),
            state: TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        let plan = TransferPlan {
            id: plan_id,
            root_job_id: root_job.id,
            remote_connection_key: None,
            source_root: root_job.source.clone(),
            destination_root: root_job.destination.clone(),
            state: TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: Some(0),
            child_jobs: Vec::new(),
            conflict_policy: ConflictPolicy::default(),
        };
        let child_job = TransferJob {
            id: TransferId(2),
            source: TransferEndpoint::Local(LocalPath::new("/tmp/source/a.txt")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/source/a.txt")),
            state: TransferState::Queued,
            ..root_job.clone()
        };
        let events = [
            AppEvent::TransferPlanStarted(Box::new(TransferPlanSnapshot { plan, root_job })),
            AppEvent::TransferPlanProgress(TransferPlanProgress {
                plan_id,
                child_jobs: vec![child_job.clone()],
                planned_count: 1,
                total_bytes: Some(4),
            }),
            AppEvent::TransferConflict(TransferConflictPrompt {
                request_id: ConflictRequestId(7),
                plan_id,
                transfer_id: child_job.id,
                source: child_job.source,
                destination: child_job.destination,
                source_size: Some(4),
                source_modified_at: Some(now),
                destination_size: None,
                destination_modified_at: None,
            }),
        ];
        cx.update(|cx| {
            for event in events.iter().chain(events.iter()) {
                dispatch_event(event.clone(), cx);
            }
            assert_eq!(cx.transfers().plans.len(), 1);
            assert_eq!(cx.transfers().jobs.len(), 2);
            assert_eq!(cx.transfers().pending_conflicts.len(), 1);
        });

        let owner_count = cx.read(|cx| {
            [first, second]
                .into_iter()
                .filter(|window| {
                    window.read(cx).is_ok_and(|workspace| {
                        workspace.has_transfer_conflict_modal(ConflictRequestId(7))
                    })
                })
                .count()
        });
        assert_eq!(owner_count, 1);

        let (owner, survivor) = cx.read(|cx| {
            if first
                .read(cx)
                .is_ok_and(|workspace| workspace.has_transfer_conflict_modal(ConflictRequestId(7)))
            {
                (first, second)
            } else {
                (second, first)
            }
        });
        cx.update(|cx| owner.update(cx, |_workspace, window, _cx| window.remove_window()))
            .expect("Base Root owner window should close");
        cx.update(present_orphaned_transfer_conflicts);
        assert!(cx.read(|cx| {
            survivor
                .read(cx)
                .is_ok_and(|workspace| workspace.has_transfer_conflict_modal(ConflictRequestId(7)))
        }));
    }

    fn test_app_paths(label: &str) -> AppPaths {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let home = std::env::temp_dir().join(format!(
            "macsftp-event-coordinator-{label}-{}-{sequence}",
            std::process::id()
        ));
        AppPaths::from_home_dir(home.to_string_lossy().as_ref())
    }

    /// Register a `CheckingRemote` edit session whose temp file is a real file
    /// on disk stamped at `checking_mtime`, with `pending_check_id =
    /// Some(check_id)` and `checking_local_mtime = Some(checking_mtime)`. The
    /// session's `remote_snapshot` baseline is `baseline`. Returns the session
    /// id and temp path.
    fn seed_checking_remote_edit(
        cx: &mut TestAppContext,
        label: &str,
        baseline: RemoteSnapshot,
        checking_mtime: Timestamp,
        check_id: EditCheckId,
    ) -> (EditSessionId, LocalPath) {
        let session_dir = std::env::temp_dir().join(format!(
            "macsftp-check-{label}-{}-{}",
            std::process::id(),
            label
        ));
        std::fs::create_dir_all(&session_dir).expect("create edit session dir");
        let temp_file = session_dir.join("a.txt");
        std::fs::write(&temp_file, b"locally edited contents").expect("write edit temp file");
        set_file_mtime(&temp_file, checking_mtime);
        let temp_path = LocalPath::new(temp_file.to_string_lossy().as_ref());

        let session_id = cx.update(|cx| {
            let id = cx.resources_mut().edit_sessions.next_id();
            let session = EditSession {
                id,
                remote_path: RemotePath::new("/srv/a.txt"),
                io_path: RemotePath::new("/srv/a.txt"),
                tab_id: TabId(1),
                session_epoch: 1,
                profile_id: ProfileId(1),
                connection_key: test_connection_key(),
                local_temp_path: temp_path.clone(),
                phase: EditPhase::CheckingRemote,
                remote_snapshot: baseline,
                pending_check_id: Some(check_id),
                checking_local_mtime: Some(checking_mtime),
                local_modified: false,
                local_baseline: None,
            };
            cx.resources_mut().edit_sessions.register(session);
            id
        });
        (session_id, temp_path)
    }

    /// Open a window whose first tab (`TabId(1)`) owns the session and is
    /// `Connected` at `epoch`, so the coordinator's owner-resolution accepts a
    /// check result scoped to that tab/epoch. Returns the window and its bridge
    /// channels so a test can read commands the coordinator dispatches.
    fn open_owning_window(
        cx: &mut TestAppContext,
        epoch: u64,
    ) -> (WindowHandle<Workspace>, BridgeChannels) {
        let channels = BridgeChannels::new(&RuntimeBridgeConfig::default());
        let client = RuntimeClient::new(channels.command_tx.clone());
        let window = cx
            .add_window(|window, cx| Workspace::new(client, WindowSessionId(1), None, window, cx));
        window
            .update(cx, |workspace, _window, _cx| {
                let tab = workspace
                    .left_tab_mut()
                    .expect("window opens with TabId(1) on left");
                tab.switch_to_remote("srv".to_string(), false);
                tab.session_epoch = epoch;
                tab.remote_mut().expect("remote tab").connection = ConnectionState::Connected {
                    session_id: SessionId(1),
                    session_epoch: epoch,
                    connected_at: Timestamp::from_secs_since_epoch(1),
                };
            })
            .expect("mark tab owning and connected");
        (window, channels)
    }

    /// Stamp `path`'s modified time to `mtime` so the coordinator's re-stat
    /// guard reads the exact `(size, mtime)` the save recorded.
    fn set_file_mtime(path: &std::path::Path, mtime: Timestamp) {
        std::fs::File::open(path)
            .expect("temp file exists")
            .set_times(std::fs::FileTimes::new().set_modified(mtime.0))
            .expect("stamp temp file mtime");
    }

    fn session_phase(cx: &mut TestAppContext, id: EditSessionId) -> EditPhase {
        cx.update(|cx| {
            cx.resources()
                .edit_sessions
                .session(id)
                .expect("session survives")
                .phase
                .clone()
        })
    }

    /// The authoritative check result for a `CheckingRemote` session, scoped to
    /// `tab_id`/`session_id`/`epoch` with `check_id` and the live `snapshot`.
    fn checked_event(
        tab_id: TabId,
        session_id: SessionId,
        epoch: u64,
        edit_session_id: EditSessionId,
        check_id: EditCheckId,
        snapshot: RemoteSnapshot,
    ) -> AppEvent {
        AppEvent::RemoteEditSnapshotChecked(RemoteScoped::new(
            RemoteEventScope::new(tab_id, session_id, epoch),
            RemoteEditSnapshotChecked {
                edit_session_id,
                check_id,
                path: RemotePath::new("/srv/a.txt"),
                snapshot,
            },
        ))
    }

    /// The authoritative check-failure result for a `CheckingRemote` session.
    fn check_failed_event(
        tab_id: TabId,
        session_id: SessionId,
        epoch: u64,
        edit_session_id: EditSessionId,
        check_id: EditCheckId,
    ) -> AppEvent {
        AppEvent::RemoteEditSnapshotCheckFailed(RemoteScoped::new(
            RemoteEventScope::new(tab_id, session_id, epoch),
            RemoteEditSnapshotCheckFailed {
                edit_session_id,
                check_id,
                path: RemotePath::new("/srv/a.txt"),
                error: UserFacingError::new(
                    ErrorCode::Unknown,
                    "Server Check Failed",
                    "The server file couldn’t be checked.",
                )
                .with_retryable(false),
            },
        ))
    }

    /// The runtime dispatch-failure result for a `CheckingRemote` session: no
    /// scope, only the epoch/edit-session/check tuple.
    fn dispatch_failed_event(
        tab_id: TabId,
        epoch: u64,
        edit_session_id: EditSessionId,
        check_id: EditCheckId,
    ) -> AppEvent {
        AppEvent::RemoteEditSnapshotDispatchFailed(RemoteEditSnapshotDispatchFailed {
            tab_id,
            session_epoch: epoch,
            edit_session_id,
            check_id,
            path: RemotePath::new("/srv/a.txt"),
            error: UserFacingError::new(
                ErrorCode::Unknown,
                "Server Check Failed",
                "The server file check couldn’t start.",
            )
            .with_retryable(true),
        })
    }

    #[gpui_kit::test]
    fn matching_remote_check_dispatches_one_upload(cx: &mut TestAppContext) {
        install_test_globals(cx, "matched-upload");
        let baseline = RemoteSnapshot {
            size: Some(11),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
        };
        let checking_mtime = Timestamp::from_secs_since_epoch(200);
        let (id, _temp) = seed_checking_remote_edit(
            cx,
            "matched-upload",
            baseline,
            checking_mtime,
            EditCheckId(1),
        );
        let (_window, channels) = open_owning_window(cx, 1);
        while channels.command_rx.try_recv().is_ok() {}

        cx.update(|cx| {
            dispatch_event(
                checked_event(TabId(1), SessionId(1), 1, id, EditCheckId(1), baseline),
                cx,
            );
        });

        assert_eq!(
            session_phase(cx, id),
            EditPhase::UploadingBack,
            "a matching remote check must move the session to UploadingBack"
        );
        let command = channels
            .command_rx
            .try_recv()
            .expect("exactly one upload must be dispatched");
        let AppCommand::StartTransfer(command) = command else {
            panic!("expected StartTransfer, got {command:?}");
        };
        assert_eq!(command.direction, TransferDirection::Upload);
        assert_eq!(
            command.destination,
            TransferEndpoint::Remote(RemotePath::new("/srv/a.txt"))
        );
        assert!(
            channels.command_rx.try_recv().is_err(),
            "no second command may be dispatched"
        );
    }

    #[gpui_kit::test]
    fn diverged_remote_check_enters_conflict_without_upload(cx: &mut TestAppContext) {
        install_test_globals(cx, "diverged-conflict");
        let baseline = RemoteSnapshot {
            size: Some(11),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
        };
        let checking_mtime = Timestamp::from_secs_since_epoch(200);
        let (id, _temp) = seed_checking_remote_edit(
            cx,
            "diverged-conflict",
            baseline,
            checking_mtime,
            EditCheckId(1),
        );
        let (window, channels) = open_owning_window(cx, 1);
        while channels.command_rx.try_recv().is_ok() {}

        // The actor reports a DIFFERENT size than the baseline: the remote was
        // changed by someone else during the edit.
        let diverged = RemoteSnapshot {
            size: Some(999),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
        };
        cx.update(|cx| {
            dispatch_event(
                checked_event(TabId(1), SessionId(1), 1, id, EditCheckId(1), diverged),
                cx,
            );
        });

        assert_eq!(
            session_phase(cx, id),
            EditPhase::RemoteConflict,
            "a diverged remote must flag a conflict, not blind-overwrite"
        );
        window
            .update(cx, |workspace, window, cx| {
                assert!(workspace.edit_conflict_has_focus(window, cx));
            })
            .expect("owning workspace remains open");
        assert!(
            channels.command_rx.try_recv().is_err(),
            "no upload may be dispatched when the remote diverged"
        );
    }

    #[gpui_kit::test]
    fn failed_remote_check_returns_to_editing_without_upload(cx: &mut TestAppContext) {
        install_test_globals(cx, "failed-editing");
        let baseline = RemoteSnapshot {
            size: Some(11),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
        };
        let checking_mtime = Timestamp::from_secs_since_epoch(200);
        let (id, _temp) = seed_checking_remote_edit(
            cx,
            "failed-editing",
            baseline,
            checking_mtime,
            EditCheckId(1),
        );
        let (_window, channels) = open_owning_window(cx, 1);
        while channels.command_rx.try_recv().is_ok() {}

        cx.update(|cx| {
            dispatch_event(
                check_failed_event(TabId(1), SessionId(1), 1, id, EditCheckId(1)),
                cx,
            );
        });

        // Returned to Editing so the user can explicitly retry.
        assert_eq!(
            session_phase(cx, id),
            EditPhase::Editing,
            "a failed check must return the session to Editing"
        );
        assert!(
            channels.command_rx.try_recv().is_err(),
            "no upload may be dispatched on a failed check"
        );
    }

    #[gpui_kit::test]
    fn stale_remote_check_after_reconnect_is_ignored_and_session_retries(cx: &mut TestAppContext) {
        install_test_globals(cx, "stale-reconnect");
        let baseline = RemoteSnapshot {
            size: Some(11),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
        };
        let checking_mtime = Timestamp::from_secs_since_epoch(200);
        let (id, _temp) = seed_checking_remote_edit(
            cx,
            "stale-reconnect",
            baseline,
            checking_mtime,
            EditCheckId(1),
        );
        // Simulate reconnect: the tab's epoch advances and the edit session is
        // reset out of CheckingRemote (as `update_epoch_for_tab` does).
        let (_window, channels) = open_owning_window(cx, 2);
        cx.update(|cx| {
            if let Some(session) = cx.resources_mut().edit_sessions.session_mut(id) {
                session.phase = EditPhase::Editing;
                session.pending_check_id = None;
                session.checking_local_mtime = None;
                session.session_epoch = 2;
            }
        });
        while channels.command_rx.try_recv().is_ok() {}

        // The OLD check result (epoch 1, the stale connection) arrives late.
        cx.update(|cx| {
            dispatch_event(
                checked_event(TabId(1), SessionId(1), 1, id, EditCheckId(1), baseline),
                cx,
            );
        });

        // It must NOT apply: the session stays Editing (ready to retry) and no
        // upload is dispatched for the stale result.
        assert_eq!(
            session_phase(cx, id),
            EditPhase::Editing,
            "a stale post-reconnect check result must be ignored"
        );
        assert!(
            channels.command_rx.try_recv().is_err(),
            "no upload may follow a stale check result"
        );
    }

    #[gpui_kit::test]
    fn stale_dispatch_failure_after_reconnect_does_not_reset_replacement_check(
        cx: &mut TestAppContext,
    ) {
        install_test_globals(cx, "stale-dispatch");
        let baseline = RemoteSnapshot {
            size: Some(11),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
        };
        let checking_mtime = Timestamp::from_secs_since_epoch(200);
        let (id, _temp) = seed_checking_remote_edit(
            cx,
            "stale-dispatch",
            baseline,
            checking_mtime,
            EditCheckId(2),
        );
        // Simulate reconnect: a NEW check (epoch 2, check_id 2) is now in
        // flight. The session is CheckingRemote again with the new epoch/id.
        let (_window, channels) = open_owning_window(cx, 2);
        cx.update(|cx| {
            if let Some(session) = cx.resources_mut().edit_sessions.session_mut(id) {
                session.session_epoch = 2;
                session.pending_check_id = Some(EditCheckId(2));
            }
        });
        while channels.command_rx.try_recv().is_ok() {}

        // A dispatch failure for the OLD check (epoch 1, check_id 1) arrives.
        cx.update(|cx| {
            dispatch_event(dispatch_failed_event(TabId(1), 1, id, EditCheckId(1)), cx);
        });

        // It must NOT reset/revert the replacement check.
        assert_eq!(
            session_phase(cx, id),
            EditPhase::CheckingRemote,
            "a stale dispatch failure must not revert the replacement check"
        );
        let pending = cx.update(|cx| {
            cx.resources()
                .edit_sessions
                .session(id)
                .expect("session survives")
                .pending_check_id
        });
        assert_eq!(
            pending,
            Some(EditCheckId(2)),
            "the live replacement check id must be preserved"
        );
    }

    #[gpui_kit::test]
    fn remote_check_event_is_applied_once_with_multiple_windows(cx: &mut TestAppContext) {
        install_test_globals(cx, "multi-window");
        let baseline = RemoteSnapshot {
            size: Some(11),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
        };
        let checking_mtime = Timestamp::from_secs_since_epoch(200);
        let (id, _temp) =
            seed_checking_remote_edit(cx, "multi-window", baseline, checking_mtime, EditCheckId(1));
        // Two windows, only the first owns the tab at epoch 1.
        let (_owning, channels) = open_owning_window(cx, 1);
        let other = cx.add_window(|window, cx| {
            Workspace::new(
                RuntimeClient::new(BridgeChannels::new(&RuntimeBridgeConfig::default()).command_tx),
                WindowSessionId(2),
                None,
                window,
                cx,
            )
        });
        other
            .update(cx, |workspace, _window, _cx| {
                let tab = workspace.left_tab_mut().expect("window opens with a tab");
                tab.switch_to_remote("srv".to_string(), false);
                tab.session_epoch = 1;
                tab.remote_mut().expect("remote tab").connection = ConnectionState::Connected {
                    session_id: SessionId(1),
                    session_epoch: 1,
                    connected_at: Timestamp::from_secs_since_epoch(1),
                };
            })
            .expect("second window owns a different tab id");
        while channels.command_rx.try_recv().is_ok() {}

        cx.update(|cx| {
            dispatch_event(
                checked_event(TabId(1), SessionId(1), 1, id, EditCheckId(1), baseline),
                cx,
            );
        });

        // Exactly one upload, applied by the coordinator (not broadcast).
        assert_eq!(session_phase(cx, id), EditPhase::UploadingBack);
        let command = channels
            .command_rx
            .try_recv()
            .expect("the single owning window receives the upload command");
        assert!(matches!(command, AppCommand::StartTransfer(_)));
        assert!(
            channels.command_rx.try_recv().is_err(),
            "the result is applied exactly once"
        );
    }

    #[gpui_kit::test]
    fn duplicate_remote_check_result_does_not_dispatch_second_upload(cx: &mut TestAppContext) {
        install_test_globals(cx, "duplicate");
        let baseline = RemoteSnapshot {
            size: Some(11),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
        };
        let checking_mtime = Timestamp::from_secs_since_epoch(200);
        let (id, _temp) =
            seed_checking_remote_edit(cx, "duplicate", baseline, checking_mtime, EditCheckId(1));
        let (_window, channels) = open_owning_window(cx, 1);
        while channels.command_rx.try_recv().is_ok() {}

        cx.update(|cx| {
            dispatch_event(
                checked_event(TabId(1), SessionId(1), 1, id, EditCheckId(1), baseline),
                cx,
            );
            // A duplicate of the same result arrives (e.g. at-least-once
            // delivery). The session is no longer CheckingRemote, so it is
            // ignored.
            dispatch_event(
                checked_event(TabId(1), SessionId(1), 1, id, EditCheckId(1), baseline),
                cx,
            );
        });

        assert!(
            matches!(
                channels.command_rx.try_recv(),
                Ok(AppCommand::StartTransfer(_))
            ),
            "exactly one upload is dispatched for the first result"
        );
        assert!(
            channels.command_rx.try_recv().is_err(),
            "the duplicate result must not dispatch a second upload"
        );
    }

    #[gpui_kit::test]
    fn late_result_from_prior_check_id_does_not_authorize_retry(cx: &mut TestAppContext) {
        install_test_globals(cx, "prior-check-id");
        let baseline = RemoteSnapshot {
            size: Some(11),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
        };
        let checking_mtime = Timestamp::from_secs_since_epoch(200);
        let (id, _temp) = seed_checking_remote_edit(
            cx,
            "prior-check-id",
            baseline,
            checking_mtime,
            EditCheckId(2),
        );
        let (_window, channels) = open_owning_window(cx, 1);
        while channels.command_rx.try_recv().is_ok() {}

        // A late result for the PREVIOUS check id (1) arrives; the live session
        // is on check id 2. It must be ignored.
        cx.update(|cx| {
            dispatch_event(
                checked_event(TabId(1), SessionId(1), 1, id, EditCheckId(1), baseline),
                cx,
            );
        });

        assert_eq!(
            session_phase(cx, id),
            EditPhase::CheckingRemote,
            "a result for a superseded check id must not transition the session"
        );
        assert!(
            channels.command_rx.try_recv().is_err(),
            "no upload may follow a superseded check result"
        );
    }

    #[gpui_kit::test]
    fn local_file_changed_during_remote_check_requires_another_upload(cx: &mut TestAppContext) {
        install_test_globals(cx, "changed-during");
        let baseline = RemoteSnapshot {
            size: Some(11),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
        };
        let checking_mtime = Timestamp::from_secs_since_epoch(200);
        let (id, temp_path) = seed_checking_remote_edit(
            cx,
            "changed-during",
            baseline,
            checking_mtime,
            EditCheckId(1),
        );
        let (_window, channels) = open_owning_window(cx, 1);
        while channels.command_rx.try_recv().is_ok() {}

        // The user re-saves while the remote check is in flight, so the temp
        // file's mtime no longer matches `checking_local_mtime`.
        set_file_mtime(
            std::path::Path::new(temp_path.as_str()),
            Timestamp::from_secs_since_epoch(300),
        );

        cx.update(|cx| {
            dispatch_event(
                checked_event(TabId(1), SessionId(1), 1, id, EditCheckId(1), baseline),
                cx,
            );
        });

        // The result does not authorize an upload: the session returns to
        // Editing and the user can request a fresh check for the newer save.
        assert_eq!(
            session_phase(cx, id),
            EditPhase::Editing,
            "a result whose temp mtime no longer matches must not upload"
        );
        assert!(
            channels.command_rx.try_recv().is_err(),
            "no upload may be dispatched for a changed local save"
        );
    }

    #[gpui_kit::test]
    fn local_edit_modified_suppresses_baseline_and_marks_dirty_on_change(cx: &mut TestAppContext) {
        install_test_globals(cx, "self-write-suppression");
        let session_dir = std::env::temp_dir().join(format!(
            "macsftp-selfwrite-{}-{}",
            std::process::id(),
            "suppression"
        ));
        std::fs::create_dir_all(&session_dir).expect("create session dir for self-write test");
        let temp_file = session_dir.join("file.txt");
        std::fs::write(&temp_file, b"initial content").expect("write temp file for test");
        let meta = std::fs::metadata(&temp_file).expect("read metadata of temp file");
        let initial_baseline = macsftp_core::LocalBaseline {
            size: meta.len(),
            mtime: meta.modified().expect("read initial mtime"),
        };
        let temp_path = LocalPath::new(temp_file.to_string_lossy().as_ref());

        let id = cx.update(|cx| {
            let id = cx.resources_mut().edit_sessions.next_id();
            let session = EditSession {
                id,
                remote_path: RemotePath::new("/srv/file.txt"),
                io_path: RemotePath::new("/srv/file.txt"),
                tab_id: TabId(1),
                session_epoch: 1,
                profile_id: ProfileId(1),
                connection_key: test_connection_key(),
                local_temp_path: temp_path.clone(),
                phase: EditPhase::Editing,
                remote_snapshot: RemoteSnapshot {
                    size: Some(initial_baseline.size),
                    modified_at: None,
                },
                pending_check_id: None,
                checking_local_mtime: None,
                local_modified: false,
                local_baseline: Some(initial_baseline),
            };
            cx.resources_mut().edit_sessions.register(session);
            id
        });

        // 1. Dispatch LocalEditModified when file is untouched (matches baseline)
        cx.update(|cx| {
            dispatch_event(
                AppEvent::LocalEditModified {
                    session_id: id,
                    temp_path: temp_path.as_str().to_string(),
                },
                cx,
            );
        });
        cx.run_until_parked();

        let modified_after_suppression = cx.read(|cx| {
            cx.resources()
                .edit_sessions
                .session(id)
                .expect("session exists")
                .local_modified
        });
        assert!(
            !modified_after_suppression,
            "untouched file matching baseline must be suppressed as self-write"
        );

        // 2. Modify the file on disk
        std::fs::write(&temp_file, b"initial content with modifications")
            .expect("modify temp file");

        cx.update(|cx| {
            dispatch_event(
                AppEvent::LocalEditModified {
                    session_id: id,
                    temp_path: temp_path.as_str().to_string(),
                },
                cx,
            );
        });
        cx.run_until_parked();

        let modified_after_change = cx.read(|cx| {
            cx.resources()
                .edit_sessions
                .session(id)
                .expect("session exists")
                .local_modified
        });
        assert!(
            modified_after_change,
            "modified file differing from baseline must be marked dirty"
        );

        std::fs::remove_dir_all(&session_dir).ok();
    }

    #[gpui_kit::test]
    fn conflict_compare_download_lifecycle_updates_workspace_state(cx: &mut TestAppContext) {
        install_test_globals(cx, "conflict-compare-lifecycle");
        let (window, channels) = open_owning_window(cx, 1);
        while channels.command_rx.try_recv().is_ok() {}

        let session_dir = std::env::temp_dir().join(format!(
            "macsftp-conflict-compare-test-{}-{}",
            std::process::id(),
            "lifecycle"
        ));
        std::fs::create_dir_all(&session_dir).expect("create test session dir");
        let temp_file = session_dir.join("conflict.txt");
        std::fs::write(&temp_file, b"local version").expect("write local version");
        let temp_path = LocalPath::new(temp_file.to_string_lossy().as_ref());
        let conflict_path = crate::workspace::conflict_remote_path(&temp_path);

        let _id = cx.update(|cx| {
            let id = cx.resources_mut().edit_sessions.next_id();
            let session = EditSession {
                id,
                remote_path: RemotePath::new("/srv/conflict.txt"),
                io_path: RemotePath::new("/srv/conflict.txt"),
                tab_id: TabId(1),
                session_epoch: 1,
                profile_id: ProfileId(1),
                connection_key: test_connection_key(),
                local_temp_path: temp_path.clone(),
                phase: EditPhase::RemoteConflict,
                remote_snapshot: RemoteSnapshot {
                    size: Some(20),
                    modified_at: None,
                },
                pending_check_id: None,
                checking_local_mtime: None,
                local_modified: true,
                local_baseline: None,
            };
            cx.resources_mut().edit_sessions.register(session);
            id
        });

        let transfer_id = TransferId(42);
        let job = TransferJob {
            id: transfer_id,
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/srv/conflict.txt")),
            destination: TransferEndpoint::Local(conflict_path.clone()),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(10),
        };
        seed_transfer(cx, job);

        window
            .update(cx, |workspace, _window, _cx| {
                workspace.modal_inputs.begin_conflict_compare(_id);
            })
            .expect("update workspace");

        // Simulate successful download of remote snapshot for comparison
        cx.update(|cx| {
            dispatch_event(AppEvent::TransferCompleted { transfer_id }, cx);
        });

        window
            .read_with(cx, |workspace, _cx| {
                assert!(
                    !workspace.modal_inputs.conflict_compare_loading,
                    "completed compare download must clear loading flag"
                );
                // The test never writes the downloaded copy, so the launch is
                // refused instead of spawning a real diff tool during tests.
                assert!(
                    workspace
                        .modal_inputs
                        .conflict_compare_error
                        .as_deref()
                        .is_some_and(|error| error.contains("comparison copy")),
                    "missing comparison copy must surface an actionable error"
                );
            })
            .expect("read workspace");

        // Now test failure case
        let fail_transfer_id = TransferId(43);
        let fail_job = TransferJob {
            id: fail_transfer_id,
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/srv/conflict.txt")),
            destination: TransferEndpoint::Local(conflict_path),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(10),
        };
        seed_transfer(cx, fail_job);

        window
            .update(cx, |workspace, _window, _cx| {
                workspace.modal_inputs.begin_conflict_compare(_id);
            })
            .expect("update workspace");

        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferFailed(TransferFailure {
                    transfer_id: fail_transfer_id,
                    error: UserFacingError::new(
                        ErrorCode::NetworkError,
                        "network error",
                        "download failed",
                    ),
                }),
                cx,
            );
        });

        window
            .read_with(cx, |workspace, _cx| {
                assert!(
                    !workspace.modal_inputs.conflict_compare_loading,
                    "failed compare download must clear loading flag"
                );
                assert!(
                    workspace.modal_inputs.conflict_compare_error.is_some(),
                    "failed compare download must surface error message"
                );
            })
            .expect("read workspace");

        // Cancelling a queued compare job emits only `TransferSkipped`; the
        // modal must not stay on “Comparing…”.
        let skipped_transfer_id = TransferId(45);
        let skipped_job = TransferJob {
            id: skipped_transfer_id,
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/srv/conflict.txt")),
            destination: TransferEndpoint::Local(crate::workspace::conflict_remote_path(
                &temp_path,
            )),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(10),
        };
        seed_transfer(cx, skipped_job);

        window
            .update(cx, |workspace, _window, _cx| {
                workspace.modal_inputs.begin_conflict_compare(_id);
            })
            .expect("update workspace");

        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferSkipped {
                    transfer_id: skipped_transfer_id,
                },
                cx,
            );
        });

        window
            .read_with(cx, |workspace, _cx| {
                assert!(
                    !workspace.modal_inputs.conflict_compare_loading,
                    "skipped compare download must clear loading flag"
                );
                assert!(
                    workspace
                        .modal_inputs
                        .conflict_compare_error
                        .as_deref()
                        .is_some_and(|error| error.contains("cancelled")),
                    "skipped compare download must surface the cancellation"
                );
            })
            .expect("read workspace");

        // Planning failures never produce TransferFailed; the plan event must
        // clear the loading state on its own.
        let plan_id = TransferPlanId(7);
        let plan_conflict_path = crate::workspace::conflict_remote_path(&temp_path);
        let plan = TransferPlan {
            id: plan_id,
            root_job_id: TransferId(44),
            remote_connection_key: None,
            source_root: TransferEndpoint::Remote(RemotePath::new("/srv/conflict.txt")),
            destination_root: TransferEndpoint::Local(plan_conflict_path),
            state: TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: None,
            child_jobs: Vec::new(),
            conflict_policy: ConflictPolicy::default(),
        };
        let root_job = TransferJob {
            id: TransferId(44),
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/srv/conflict.txt")),
            destination: plan.destination_root.clone(),
            state: TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(10),
        };
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanStarted(Box::new(TransferPlanSnapshot { plan, root_job })),
                cx,
            );
        });

        window
            .update(cx, |workspace, _window, _cx| {
                workspace.modal_inputs.begin_conflict_compare(_id);
            })
            .expect("update workspace");

        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanFailed {
                    plan_id,
                    error: UserFacingError::new(
                        ErrorCode::NetworkError,
                        "planning failed",
                        "could not reach the server",
                    ),
                },
                cx,
            );
        });

        window
            .read_with(cx, |workspace, _cx| {
                assert!(
                    !workspace.modal_inputs.conflict_compare_loading,
                    "plan failure must not leave the modal stuck on Comparing…"
                );
                assert!(
                    workspace
                        .modal_inputs
                        .conflict_compare_error
                        .as_deref()
                        .is_some_and(|error| error.contains("Could not download the remote copy")),
                    "plan failure must surface the reason"
                );
            })
            .expect("read workspace");

        std::fs::remove_dir_all(&session_dir).ok();
    }
}

#[cfg(test)]
mod reload_tests {
    use super::*;
    use crate::app_actions;
    use crate::resources::{AppResources, SharedTransfers};
    use crate::workspace::Workspace;
    use gpui_kit::TestAppContext;
    use macsftp_core::{
        AppCommand, ConflictPolicy, ConnectionState, LocalPath, MetadataPolicy, RemotePath,
        RuntimeBridgeConfig, SessionId, Timestamp, TransferDirection, TransferEndpoint, TransferId,
        TransferJob, TransferPlan, TransferPlanId, TransferPlanSnapshot, TransferPlanState,
        TransferState, WindowSessionId,
    };
    use macsftp_sftp::{BridgeChannels, RuntimeClient};
    use macsftp_storage::ConfigStore;

    fn install_globals(cx: &mut TestAppContext, label: &str) {
        let home =
            std::env::temp_dir().join(format!("macsftp-reload-{label}-{}", std::process::id()));
        let app_paths = macsftp_platform::AppPaths::from_home_dir(home.to_string_lossy().as_ref());
        let config = ConfigStore::with_defaults(app_paths.config_file.clone());
        cx.update(|cx| {
            macsftp_ui::Theme::dark().install(cx);
            app_actions::init(cx);
            cx.set_global(AppResources::load_for_test(app_paths, config));
            cx.set_global(SharedTransfers::default());
        });
    }

    /// A connected window showing `/srv` on the server and `/tmp/dest` locally.
    fn connected_window(
        cx: &mut TestAppContext,
    ) -> (gpui_kit::WindowHandle<Workspace>, BridgeChannels) {
        let channels = BridgeChannels::new(&RuntimeBridgeConfig::default());
        let client = RuntimeClient::new(channels.command_tx.clone());
        let window = cx
            .add_window(|window, cx| Workspace::new(client, WindowSessionId(1), None, window, cx));
        window
            .update(cx, |workspace, _window, _cx| {
                let left = workspace
                    .left_tab_mut()
                    .expect("window opens with a left tab");
                left.local_mut().expect("left tab is local").path =
                    Some(LocalPath::new("/tmp/dest"));
                let right = workspace
                    .right_tab_mut()
                    .expect("window opens with a right tab");
                right.switch_to_remote("srv".to_string(), false);
                right.session_epoch = 1;
                let remote = right.remote_mut().expect("right tab is remote");
                remote.connection = ConnectionState::Connected {
                    session_id: SessionId(1),
                    session_epoch: 1,
                    connected_at: Timestamp::from_secs_since_epoch(1),
                };
                remote.pane.path = Some(RemotePath::new("/srv"));
            })
            .expect("seed pane paths");
        (window, channels)
    }

    fn start_plan(cx: &mut TestAppContext, root_job: TransferJob) {
        start_plan_with_key(cx, root_job, None);
    }

    fn start_plan_with_key(
        cx: &mut TestAppContext,
        root_job: TransferJob,
        remote_connection_key: Option<macsftp_core::ConnectionKey>,
    ) {
        let plan = TransferPlan {
            id: TransferPlanId(root_job.id.0),
            root_job_id: root_job.id,
            remote_connection_key,
            source_root: root_job.source.clone(),
            destination_root: root_job.destination.clone(),
            state: TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: None,
            child_jobs: Vec::new(),
            conflict_policy: root_job.conflict_policy.clone(),
        };
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanStarted(Box::new(TransferPlanSnapshot { plan, root_job })),
                cx,
            );
        });
    }

    /// Publish one child job for `plan_id`: the shape a real planner emits
    /// before any bytes move. Returns the child's id.
    fn add_child(
        cx: &mut TestAppContext,
        plan_id: TransferPlanId,
        index: u64,
        direction: TransferDirection,
        source: TransferEndpoint,
        destination: TransferEndpoint,
    ) -> TransferId {
        let child = TransferJob {
            id: TransferId(plan_id.0 * 100 + index),
            direction,
            source,
            destination,
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };
        let id = child.id;
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanProgress(macsftp_core::TransferPlanProgress {
                    plan_id,
                    child_jobs: vec![child],
                    planned_count: 1,
                    total_bytes: None,
                }),
                cx,
            );
        });
        id
    }

    fn finish_planning(cx: &mut TestAppContext, plan_id: TransferPlanId) {
        cx.update(|cx| {
            dispatch_event(AppEvent::TransferPlanCompleted { plan_id }, cx);
        });
    }

    fn finished_transfer(cx: &mut TestAppContext, transfer_id: TransferId) {
        cx.update(|cx| dispatch_event(AppEvent::TransferCompleted { transfer_id }, cx));
        cx.run_until_parked();
        cx.run_until_parked();
    }

    /// A finished download reloads the local pane that received the file, so
    /// the new name appears without the user pressing ⌘R.
    #[gpui_kit::test]
    fn a_finished_download_reloads_the_local_pane(cx: &mut TestAppContext) {
        install_globals(cx, "download");
        let destination_dir =
            std::env::temp_dir().join(format!("macsftp-reload-dest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&destination_dir);
        std::fs::create_dir_all(&destination_dir).expect("destination fixture");
        let destination = LocalPath::new(destination_dir.to_string_lossy().into_owned());

        let (window, channels) = connected_window(cx);
        window
            .update(cx, |workspace, _window, _cx| {
                workspace
                    .left_tab_mut()
                    .expect("left tab")
                    .local_mut()
                    .expect("local tab")
                    .path = Some(destination.clone());
            })
            .expect("point the local pane at the fixture");
        start_plan(
            cx,
            TransferJob {
                id: TransferId(1),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv/downloaded.txt")),
                destination: TransferEndpoint::Local(destination.join("downloaded.txt")),
                state: TransferState::Planning,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        // The single-file download plan publishes no children; the file the
        // runtime just wrote is simulated here.
        std::fs::write(destination_dir.join("downloaded.txt"), b"data").expect("write download");
        while channels.command_rx.try_recv().is_ok() {}

        finished_transfer(cx, TransferId(1));

        window
            .read_with(cx, |workspace, _cx| {
                let names: Vec<&str> = workspace
                    .left_tab()
                    .expect("left tab")
                    .local()
                    .expect("local tab")
                    .entries
                    .iter()
                    .map(|entry| entry.name.as_str())
                    .collect();
                assert_eq!(
                    names,
                    vec!["downloaded.txt"],
                    "the local pane lists the file the transfer wrote"
                );
            })
            .expect("window is open");
        let _ = std::fs::remove_dir_all(&destination_dir);
    }

    /// A finished upload asks the runtime to re-read the remote folder that
    /// received the file.
    #[gpui_kit::test]
    fn a_finished_upload_reloads_the_remote_pane(cx: &mut TestAppContext) {
        install_globals(cx, "upload");
        let (_window, channels) = connected_window(cx);
        let plan_id = TransferPlanId(2);
        start_plan(
            cx,
            TransferJob {
                id: TransferId(2),
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new("/tmp/dest")),
                destination: TransferEndpoint::Remote(RemotePath::new("/srv")),
                state: TransferState::Planning,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        let child = add_child(
            cx,
            plan_id,
            0,
            TransferDirection::Upload,
            TransferEndpoint::Local(LocalPath::new("/tmp/dest/a.txt")),
            TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
        );
        finish_planning(cx, plan_id);
        while channels.command_rx.try_recv().is_ok() {}

        finished_transfer(cx, child);

        let mut reads = Vec::new();
        while let Ok(command) = channels.command_rx.try_recv() {
            if let AppCommand::ReadRemoteDir { path, .. } = command {
                reads.push(path);
            }
        }
        assert_eq!(
            reads,
            vec![RemotePath::new("/srv")],
            "the upload's destination folder is re-read exactly once"
        );
    }

    /// A finished download of an executable marks the file so macOS asks
    /// before running it. The download preserved the remote execute bit, and
    /// nothing else would put a quarantine flag on an SFTP download.
    #[gpui_kit::test]
    fn a_downloaded_executable_is_marked_for_launch_services(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;

        install_globals(cx, "quarantine-download");
        let dir =
            std::env::temp_dir().join(format!("macsftp-quarantine-app-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let script = dir.join("run.command");
        std::fs::write(&script, b"#!/bin/sh\necho hi\n").expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");
        let destination = LocalPath::new(script.to_string_lossy().into_owned());

        let plan_id = TransferPlanId(21);
        start_plan(
            cx,
            TransferJob {
                id: TransferId(21),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv/run.command")),
                destination: TransferEndpoint::Local(destination.clone()),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        let _ = plan_id;

        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: TransferId(21),
                },
                cx,
            );
        });
        // The marking runs on the background executor.
        cx.run_until_parked();
        cx.run_until_parked();

        let status = std::process::Command::new("/usr/bin/xattr")
            .arg("-p")
            .arg("com.apple.quarantine")
            .arg(destination.as_str())
            .output()
            .expect("query the attribute");
        assert!(
            status.status.success(),
            "the downloaded executable is quarantined: {:?}",
            String::from_utf8_lossy(&status.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Remote-edit downloads are opened by the editor flow, not by the user
    /// clicking a listing, so they are not quarantined: a Gatekeeper prompt in
    /// front of every "open for editing" would be noise with no safety gain.
    #[gpui_kit::test]
    fn a_remote_edit_download_is_not_quarantined(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;

        install_globals(cx, "quarantine-edit");
        let edits_dir = cx.update(|cx| cx.resources().app_paths.edits_dir.clone());
        let session_dir = std::path::PathBuf::from(edits_dir.as_str()).join("test-edit-run");
        let _ = std::fs::remove_dir_all(&session_dir);
        std::fs::create_dir_all(&session_dir).expect("edit session dir");
        let script = session_dir.join("run.sh");
        std::fs::write(&script, b"#!/bin/sh\n").expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");
        let destination = LocalPath::new(script.to_string_lossy().into_owned());

        start_plan(
            cx,
            TransferJob {
                id: TransferId(31),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv/run.sh")),
                destination: TransferEndpoint::Local(destination.clone()),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: TransferId(31),
                },
                cx,
            );
        });
        cx.run_until_parked();
        cx.run_until_parked();

        let status = std::process::Command::new("/usr/bin/xattr")
            .arg("-p")
            .arg("com.apple.quarantine")
            .arg(destination.as_str())
            .output()
            .expect("query the attribute");
        assert!(
            !status.status.success(),
            "an edit download keeps no quarantine flag"
        );
        let _ = std::fs::remove_dir_all(&session_dir);
    }

    /// A tab in the background is reloaded too: coming back to a stale listing
    /// after a transfer finished is the exact confusion the reload prevents.
    #[gpui_kit::test]
    fn a_background_tab_showing_the_destination_is_reloaded(cx: &mut TestAppContext) {
        install_globals(cx, "reload-background");
        let dir =
            std::env::temp_dir().join(format!("macsftp-reload-background-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        std::fs::write(dir.join("landed.txt"), b"x").expect("write download");
        let destination_dir = LocalPath::new(dir.to_string_lossy().into_owned());

        let (window, channels) = connected_window(cx);
        // A second tab showing the folder the download lands in, then focus the
        // first tab so the second one is in the background.
        let background_tab = window
            .update(cx, |workspace, _window, cx| {
                let tab_id = cx.resources().next_tab_id();
                let tab = macsftp_core::PaneTabState::new_local(
                    tab_id,
                    "background",
                    Some(destination_dir.clone()),
                    false,
                );
                workspace.open_tab_in_for_test(macsftp_core::PaneSlot::Left, tab);
                tab_id
            })
            .expect("add the background tab");

        start_plan(
            cx,
            TransferJob {
                id: TransferId(41),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv/landed.txt")),
                destination: TransferEndpoint::Local(destination_dir.join("landed.txt")),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        while channels.command_rx.try_recv().is_ok() {}

        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: TransferId(41),
                },
                cx,
            );
        });
        cx.run_until_parked();
        cx.run_until_parked();

        window
            .read_with(cx, |workspace, _cx| {
                let tab = workspace
                    .tab_for_test(background_tab)
                    .expect("background tab");
                assert!(
                    tab.local()
                        .expect("background local tab")
                        .entries
                        .iter()
                        .any(|entry| entry.name == "landed.txt"),
                    "the background tab lists the file the transfer wrote"
                );
            })
            .expect("window is open");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The reducer records the plan's terminal transition, and that record is
    /// what the reload keys on: re-deriving it per completion would make a
    /// directory transfer quadratic.
    #[gpui_kit::test]
    fn a_plan_completion_is_recorded_when_its_last_job_lands(cx: &mut TestAppContext) {
        install_globals(cx, "plan-finished");
        let plan_id = TransferPlanId(11);
        start_plan(
            cx,
            TransferJob {
                id: TransferId(11),
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new("/tmp/dest")),
                destination: TransferEndpoint::Remote(RemotePath::new("/srv")),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        let child = add_child(
            cx,
            plan_id,
            0,
            TransferDirection::Upload,
            TransferEndpoint::Local(LocalPath::new("/tmp/dest/a.txt")),
            TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
        );
        finish_planning(cx, plan_id);
        cx.run_until_parked();
        cx.read(|cx| {
            assert_eq!(
                cx.transfers().just_finished_plan,
                None,
                "publishing a child does not finish the plan"
            );
        });

        cx.update(|cx| {
            dispatch_event(AppEvent::TransferCompleted { transfer_id: child }, cx);
        });
        cx.read(|cx| {
            assert_eq!(
                cx.transfers().just_finished_plan,
                Some(plan_id),
                "the last child finishing is recorded as the plan's completion"
            );
        });
    }

    /// A plan with many children reloads the pane exactly once, when the last
    /// child lands. Reloading on every child's completion would issue one
    /// directory read per transferred file.
    #[gpui_kit::test]
    fn a_multi_file_plan_reloads_the_pane_only_once(cx: &mut TestAppContext) {
        install_globals(cx, "reload-once");
        let (_window, channels) = connected_window(cx);
        let plan_id = TransferPlanId(9);
        start_plan(
            cx,
            TransferJob {
                id: TransferId(9),
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new("/tmp/dest")),
                destination: TransferEndpoint::Remote(RemotePath::new("/srv")),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        let children: Vec<TransferId> = (0..5)
            .map(|index| {
                add_child(
                    cx,
                    plan_id,
                    index as u64,
                    TransferDirection::Upload,
                    TransferEndpoint::Local(LocalPath::new(format!("/tmp/dest/{index}.txt"))),
                    TransferEndpoint::Remote(RemotePath::new(format!("/srv/{index}.txt"))),
                )
            })
            .collect();
        finish_planning(cx, plan_id);
        while channels.command_rx.try_recv().is_ok() {}

        // Four of five children land: the plan is still running, so the pane
        // must not be re-read yet.
        for child in &children[..4] {
            cx.update(|cx| {
                dispatch_event(
                    AppEvent::TransferCompleted {
                        transfer_id: *child,
                    },
                    cx,
                );
            });
        }
        cx.run_until_parked();
        assert!(
            channels.command_rx.try_recv().is_err(),
            "a running plan must not re-read the directory"
        );

        // The last child finishes the plan; now the pane is re-read, once.
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: children[4],
                },
                cx,
            );
        });
        cx.run_until_parked();
        let mut reads = 0;
        while let Ok(command) = channels.command_rx.try_recv() {
            if matches!(command, AppCommand::ReadRemoteDir { .. }) {
                reads += 1;
            }
        }
        assert_eq!(reads, 1, "the finished plan re-reads the pane exactly once");
    }

    /// A plan for a folder elsewhere must not yank a pane that is showing a
    /// different directory.
    #[gpui_kit::test]
    fn a_finished_upload_leaves_panes_on_other_folders_alone(cx: &mut TestAppContext) {
        install_globals(cx, "elsewhere");
        let (_window, channels) = connected_window(cx);
        let plan_id = TransferPlanId(3);
        start_plan(
            cx,
            TransferJob {
                id: TransferId(3),
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new("/tmp/dest")),
                destination: TransferEndpoint::Remote(RemotePath::new("/elsewhere")),
                state: TransferState::Planning,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        let child = add_child(
            cx,
            plan_id,
            0,
            TransferDirection::Upload,
            TransferEndpoint::Local(LocalPath::new("/tmp/dest/a.txt")),
            TransferEndpoint::Remote(RemotePath::new("/elsewhere/a.txt")),
        );
        finish_planning(cx, plan_id);
        while channels.command_rx.try_recv().is_ok() {}

        finished_transfer(cx, child);

        assert!(
            channels.command_rx.try_recv().is_err(),
            "the remote pane shows /srv, so /elsewhere is not re-read"
        );
    }

    /// When a multi-file transfer finishes because its last child fails, files
    /// written by earlier completed children are already on disk/server and the
    /// destination directory must still be re-read.
    #[gpui_kit::test]
    fn a_partially_failed_plan_reloads_the_destination_on_final_failure(cx: &mut TestAppContext) {
        install_globals(cx, "partial-failure");
        let (_window, channels) = connected_window(cx);
        let plan_id = TransferPlanId(51);
        start_plan(
            cx,
            TransferJob {
                id: TransferId(51),
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new("/tmp/dest")),
                destination: TransferEndpoint::Remote(RemotePath::new("/srv")),
                state: TransferState::Planning,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        let child_ok = add_child(
            cx,
            plan_id,
            0,
            TransferDirection::Upload,
            TransferEndpoint::Local(LocalPath::new("/tmp/dest/ok.txt")),
            TransferEndpoint::Remote(RemotePath::new("/srv/ok.txt")),
        );
        let child_fail = add_child(
            cx,
            plan_id,
            1,
            TransferDirection::Upload,
            TransferEndpoint::Local(LocalPath::new("/tmp/dest/fail.txt")),
            TransferEndpoint::Remote(RemotePath::new("/srv/fail.txt")),
        );
        finish_planning(cx, plan_id);
        while channels.command_rx.try_recv().is_ok() {}

        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: child_ok,
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert!(
            channels.command_rx.try_recv().is_err(),
            "must not reload while the second child is still pending"
        );

        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferFailed(macsftp_core::TransferFailure {
                    transfer_id: child_fail,
                    error: macsftp_core::UserFacingError::new(
                        macsftp_core::ErrorCode::PermissionDenied,
                        "Permission Denied",
                        "Could not write fail.txt",
                    ),
                }),
                cx,
            );
        });
        cx.run_until_parked();

        let mut reads = Vec::new();
        while let Ok(command) = channels.command_rx.try_recv() {
            if let AppCommand::ReadRemoteDir { path, .. } = command {
                reads.push(path);
            }
        }
        assert_eq!(
            reads,
            vec![RemotePath::new("/srv")],
            "final TransferFailed terminating the plan must trigger destination reload"
        );
    }

    /// Two connected tabs on different servers showing the exact same `/tmp`
    /// path: completing an upload to Server A must reload only Server A's tab
    /// and never Server B's tab.
    #[gpui_kit::test]
    fn a_finished_upload_only_reloads_tabs_matching_its_remote_connection_key(
        cx: &mut TestAppContext,
    ) {
        install_globals(cx, "scoped-reload");
        let (window, channels) = connected_window(cx);
        let key_a = macsftp_core::ConnectionKey {
            host: "server-a.example.com".to_string(),
            port: 22,
            username: "alice".to_string(),
            identity: macsftp_core::ConnectionPoolIdentity::Ephemeral(SessionId(1)),
        };
        let key_b = macsftp_core::ConnectionKey {
            host: "server-b.example.com".to_string(),
            port: 22,
            username: "bob".to_string(),
            identity: macsftp_core::ConnectionPoolIdentity::Ephemeral(SessionId(2)),
        };

        let (tab_a, tab_b) = window
            .update(cx, |workspace, _window, cx| {
                let tab_a_id = {
                    let tab = workspace
                        .right_tab_mut()
                        .expect("window opens with a remote right tab");
                    let remote = tab.remote_mut().expect("right tab is remote");
                    remote.pane.path = Some(RemotePath::new("/tmp"));
                    remote.connection_key = Some(Box::new(key_a.clone()));
                    tab.id
                };
                let tab_b_id = cx.resources().next_tab_id();
                let mut tab_b = macsftp_core::PaneTabState::new_remote(tab_b_id, "server-b", false);
                tab_b.session_epoch = 1;
                let remote_b = tab_b.remote_mut().expect("server-b is remote");
                remote_b.connection = ConnectionState::Connected {
                    session_id: SessionId(2),
                    session_epoch: 1,
                    connected_at: Timestamp::from_secs_since_epoch(1),
                };
                remote_b.connection_key = Some(Box::new(key_b.clone()));
                remote_b.pane.path = Some(RemotePath::new("/tmp"));
                workspace.open_tab_in_for_test(macsftp_core::PaneSlot::Right, tab_b);
                (tab_a_id, tab_b_id)
            })
            .expect("seed two server tabs");

        let plan_id = TransferPlanId(61);
        start_plan_with_key(
            cx,
            TransferJob {
                id: TransferId(61),
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new("/tmp/dest")),
                destination: TransferEndpoint::Remote(RemotePath::new("/tmp")),
                state: TransferState::Planning,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
            Some(key_a),
        );
        let child = add_child(
            cx,
            plan_id,
            0,
            TransferDirection::Upload,
            TransferEndpoint::Local(LocalPath::new("/tmp/dest/upload.txt")),
            TransferEndpoint::Remote(RemotePath::new("/tmp/upload.txt")),
        );
        finish_planning(cx, plan_id);
        while channels.command_rx.try_recv().is_ok() {}

        finished_transfer(cx, child);

        let mut reloaded_tabs = Vec::new();
        while let Ok(command) = channels.command_rx.try_recv() {
            if let AppCommand::ReadRemoteDir { tab_id, path } = command {
                reloaded_tabs.push((tab_id, path));
            }
        }
        assert_eq!(
            reloaded_tabs,
            vec![(tab_a, RemotePath::new("/tmp"))],
            "only Server A's tab may be reloaded; Server B ({tab_b:?}) must stay untouched"
        );
    }

    #[gpui_kit::test]
    fn a_file_compare_download_is_not_quarantined(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;

        install_globals(cx, "quarantine-compare");
        let comparisons_dir = cx.update(|cx| cx.resources().app_paths.comparisons_dir.clone());
        let request_dir = std::path::PathBuf::from(comparisons_dir.as_str()).join("run-1/1/left");
        let _ = std::fs::remove_dir_all(&request_dir);
        std::fs::create_dir_all(&request_dir).expect("create comparison side dir");
        let script = request_dir.join("deploy.sh");
        std::fs::write(&script, b"#!/bin/sh\n").expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");
        let destination = LocalPath::new(script.to_string_lossy().into_owned());

        start_plan(
            cx,
            TransferJob {
                id: TransferId(71),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv/deploy.sh")),
                destination: TransferEndpoint::Local(destination.clone()),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: TransferId(71),
                },
                cx,
            );
        });
        cx.run_until_parked();
        cx.run_until_parked();

        let status = std::process::Command::new("/usr/bin/xattr")
            .arg("-p")
            .arg("com.apple.quarantine")
            .arg(destination.as_str())
            .output()
            .expect("query quarantine attribute");
        assert!(
            !status.status.success(),
            "a file-comparison download must not be tagged with com.apple.quarantine"
        );
        let _ = std::fs::remove_dir_all(comparisons_dir.as_str());
    }

    #[gpui_kit::test]
    fn dual_remote_file_compare_waits_for_both_and_launches_once_without_edit_session(
        cx: &mut TestAppContext,
    ) {
        use std::sync::{Mutex, OnceLock};

        static LAUNCHED: OnceLock<Mutex<Vec<(std::path::PathBuf, std::path::PathBuf)>>> =
            OnceLock::new();
        fn recording_launcher(
            left: &std::path::Path,
            right: &std::path::Path,
        ) -> std::io::Result<()> {
            LAUNCHED
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .expect("lock launched pairs")
                .push((left.to_path_buf(), right.to_path_buf()));
            Ok(())
        }
        LAUNCHED
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .expect("clear launched pairs")
            .clear();
        let _guard = set_diff_tool_override(Some(Some("MockDiff")), Some(recording_launcher));

        install_globals(cx, "dual-remote-compare");
        let (window, _channels) = connected_window(cx);
        let owner_tab_id = window
            .read_with(cx, |workspace, _cx| {
                workspace.left_tab().expect("left tab").id
            })
            .expect("read left tab");

        let (cleanup_dir, left_dest, right_dest) = cx.update(|cx| {
            let store = &mut cx.resources_mut().compare_sessions;
            let request_id = store.allocate_request_id();
            let cleanup_dir = store.request_dir(request_id);
            let left_dest =
                store.side_path(request_id, macsftp_core::CompareSide::Left, "app.conf");
            let right_dest =
                store.side_path(request_id, macsftp_core::CompareSide::Right, "app.conf");
            assert!(store.register(
                request_id,
                owner_tab_id,
                cleanup_dir.clone(),
                left_dest.clone(),
                right_dest.clone(),
                vec![left_dest.clone(), right_dest.clone()],
            ));
            (cleanup_dir, left_dest, right_dest)
        });

        let left_path = std::path::PathBuf::from(left_dest.as_str());
        let right_path = std::path::PathBuf::from(right_dest.as_str());
        std::fs::create_dir_all(left_path.parent().expect("left parent")).expect("left dir");
        std::fs::create_dir_all(right_path.parent().expect("right parent")).expect("right dir");
        std::fs::write(&left_path, b"left=1").expect("write left snapshot");
        std::fs::write(&right_path, b"right=2").expect("write right snapshot");

        start_plan(
            cx,
            TransferJob {
                id: TransferId(81),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv-a/app.conf")),
                destination: TransferEndpoint::Local(left_dest.clone()),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        start_plan(
            cx,
            TransferJob {
                id: TransferId(82),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv-b/app.conf")),
                destination: TransferEndpoint::Local(right_dest.clone()),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );

        // First side completes: must still wait and not launch yet.
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: TransferId(81),
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert!(
            LAUNCHED
                .get()
                .expect("launched mutex")
                .lock()
                .expect("lock")
                .is_empty(),
            "must not launch diff tool before both remote downloads finish"
        );

        // Second side completes: launches once with both paths, keeps snapshots,
        // and never creates a RemoteEdit session.
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: TransferId(82),
                },
                cx,
            );
        });
        cx.run_until_parked();
        cx.run_until_parked();

        let launched = LAUNCHED
            .get()
            .expect("launched mutex")
            .lock()
            .expect("lock")
            .clone();
        assert_eq!(launched, vec![(left_path.clone(), right_path.clone())]);
        assert!(
            left_path.is_file() && right_path.is_file(),
            "snapshots must stay on disk while the external diff tool reads them"
        );
        cx.update(|cx| {
            assert_eq!(
                cx.resources().edit_sessions.sessions().count(),
                0,
                "file comparison must never register a remote-edit session"
            );
            assert_eq!(cx.resources().compare_sessions.active_count(), 0);
        });
        let _ = std::fs::remove_dir_all(cleanup_dir.as_str());
    }

    #[gpui_kit::test]
    fn failed_file_compare_cancels_peer_and_cleans_only_after_peer_quiesces(
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn counting_launcher(
            _left: &std::path::Path,
            _right: &std::path::Path,
        ) -> std::io::Result<()> {
            CALLS.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        CALLS.store(0, Ordering::SeqCst);
        let _guard = set_diff_tool_override(Some(Some("MockDiff")), Some(counting_launcher));

        install_globals(cx, "failed-remote-compare");
        let (window, channels) = connected_window(cx);
        while channels.command_rx.try_recv().is_ok() {}
        let owner_tab_id = window
            .read_with(cx, |workspace, _cx| {
                workspace.left_tab().expect("left tab").id
            })
            .expect("read left tab");

        let (cleanup_dir, left_dest, right_dest) = cx.update(|cx| {
            let store = &mut cx.resources_mut().compare_sessions;
            let request_id = store.allocate_request_id();
            let cleanup_dir = store.request_dir(request_id);
            let left_dest = store.side_path(request_id, macsftp_core::CompareSide::Left, "a.txt");
            let right_dest = store.side_path(request_id, macsftp_core::CompareSide::Right, "b.txt");
            assert!(store.register(
                request_id,
                owner_tab_id,
                cleanup_dir.clone(),
                left_dest.clone(),
                right_dest.clone(),
                vec![left_dest.clone(), right_dest.clone()],
            ));
            (cleanup_dir, left_dest, right_dest)
        });

        let left_path = std::path::PathBuf::from(left_dest.as_str());
        std::fs::create_dir_all(left_path.parent().expect("left parent")).expect("left dir");
        std::fs::write(&left_path, b"partial").expect("write left snapshot");

        start_plan(
            cx,
            TransferJob {
                id: TransferId(91),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv-a/a.txt")),
                destination: TransferEndpoint::Local(left_dest.clone()),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        start_plan(
            cx,
            TransferJob {
                id: TransferId(92),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv-b/b.txt")),
                destination: TransferEndpoint::Local(right_dest.clone()),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );

        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanFailed {
                    plan_id: TransferPlanId(91),
                    error: macsftp_core::UserFacingError::new(
                        macsftp_core::ErrorCode::PermissionDenied,
                        "Permission Denied",
                        "Cannot read a.txt",
                    ),
                },
                cx,
            );
        });
        cx.run_until_parked();

        let cancel_command = channels
            .command_rx
            .try_recv()
            .expect("peer cancellation command must be dispatched");
        assert!(
            matches!(
                cancel_command,
                AppCommand::CancelTransfer {
                    transfer_id: TransferId(92),
                    plan_id: Some(TransferPlanId(92)),
                }
            ),
            "unexpected command: {cancel_command:?}"
        );
        assert!(
            std::path::Path::new(cleanup_dir.as_str()).exists(),
            "cleanup dir must survive while the peer download is still active"
        );

        // PlanCancelled is emitted before cancelled workers exit; it must not
        // trigger deletion of the peer's directory.
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanCancelled {
                    plan_id: TransferPlanId(92),
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert!(
            std::path::Path::new(cleanup_dir.as_str()).exists(),
            "PlanCancelled alone must not remove the directory under draining workers"
        );

        // Job-level terminal event for the peer means its worker has exited.
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferSkipped {
                    transfer_id: TransferId(92),
                },
                cx,
            );
        });
        cx.run_until_parked();
        cx.run_until_parked();
        assert!(
            !std::path::Path::new(cleanup_dir.as_str()).exists(),
            "cleanup runs once the peer job reaches a terminal state"
        );
        cx.read(|cx| assert_eq!(cx.resources().compare_sessions.active_count(), 0));

        // Late completion from the peer side must be ignored and never launch diff.
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: TransferId(92),
                },
                cx,
            );
        });
        cx.run_until_parked();

        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            0,
            "late peer completion after failure must never launch the diff tool"
        );
    }

    #[gpui_kit::test]
    fn a_file_preview_download_is_not_quarantined(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;

        install_globals(cx, "quarantine-preview");
        let previews_dir = cx.update(|cx| cx.resources().app_paths.previews_dir.clone());
        let request_dir = std::path::PathBuf::from(previews_dir.as_str()).join("run-1/1");
        let _ = std::fs::remove_dir_all(&request_dir);
        std::fs::create_dir_all(&request_dir).expect("create preview dir");
        let script = request_dir.join("inspect.sh");
        std::fs::write(&script, b"#!/bin/sh\n").expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");
        let destination = LocalPath::new(script.to_string_lossy().into_owned());

        start_plan(
            cx,
            TransferJob {
                id: TransferId(101),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv/inspect.sh")),
                destination: TransferEndpoint::Local(destination.clone()),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: TransferId(101),
                },
                cx,
            );
        });
        cx.run_until_parked();
        cx.run_until_parked();

        let status = std::process::Command::new("/usr/bin/xattr")
            .arg("-p")
            .arg("com.apple.quarantine")
            .arg(destination.as_str())
            .output()
            .expect("query quarantine attribute");
        assert!(
            !status.status.success(),
            "a Quick Look preview download must not be tagged with com.apple.quarantine"
        );
        let _ = std::fs::remove_dir_all(previews_dir.as_str());
    }

    #[gpui_kit::test]
    fn remote_quick_look_launches_latest_and_silently_cleans_superseded_request(
        cx: &mut TestAppContext,
    ) {
        use std::sync::{Mutex, OnceLock};

        static PREVIEWED: OnceLock<Mutex<Vec<std::path::PathBuf>>> = OnceLock::new();
        fn recording_launcher(path: &std::path::Path) -> std::io::Result<()> {
            PREVIEWED
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .expect("lock previewed paths")
                .push(path.to_path_buf());
            Ok(())
        }
        PREVIEWED
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .expect("clear previewed paths")
            .clear();
        let _guard = set_quick_look_launcher_override(Some(recording_launcher));

        install_globals(cx, "quick-look-supersede");
        let (window, _channels) = connected_window(cx);
        let owner_tab_id = window
            .read_with(cx, |workspace, _cx| {
                workspace.left_tab().expect("left tab").id
            })
            .expect("read left tab");

        let (old_dir, old_dest, new_dir, new_dest) = cx.update(|cx| {
            let store = &mut cx.resources_mut().preview_sessions;
            let old_id = store.allocate_request_id();
            let old_dir = store.request_dir(old_id);
            let old_dest = LocalPath::new(format!("{}/old.pdf", old_dir.as_str()));
            store.register(old_id, owner_tab_id, old_dir.clone(), old_dest.clone());

            let new_id = store.allocate_request_id();
            let new_dir = store.request_dir(new_id);
            let new_dest = LocalPath::new(format!("{}/new.pdf", new_dir.as_str()));
            store.register(new_id, owner_tab_id, new_dir.clone(), new_dest.clone());

            (old_dir, old_dest, new_dir, new_dest)
        });

        let old_path = std::path::PathBuf::from(old_dest.as_str());
        let new_path = std::path::PathBuf::from(new_dest.as_str());
        std::fs::create_dir_all(old_path.parent().expect("old parent")).expect("old dir");
        std::fs::create_dir_all(new_path.parent().expect("new parent")).expect("new dir");
        std::fs::write(&old_path, b"old").expect("write old");
        std::fs::write(&new_path, b"new").expect("write new");

        start_plan(
            cx,
            TransferJob {
                id: TransferId(111),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv/old.pdf")),
                destination: TransferEndpoint::Local(old_dest),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );
        start_plan(
            cx,
            TransferJob {
                id: TransferId(112),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv/new.pdf")),
                destination: TransferEndpoint::Local(new_dest),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );

        // Older request finishes first: must be superseded and cleaned up without launching.
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: TransferId(111),
                },
                cx,
            );
        });
        cx.run_until_parked();
        cx.run_until_parked();
        assert!(
            !std::path::Path::new(old_dir.as_str()).exists(),
            "superseded preview temp dir must be cleaned up"
        );
        assert!(
            PREVIEWED
                .get()
                .expect("previewed mutex")
                .lock()
                .expect("lock")
                .is_empty(),
            "superseded preview must not launch Quick Look"
        );

        // Latest request finishes: launches Quick Look once, keeps snapshot, no edit session.
        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferCompleted {
                    transfer_id: TransferId(112),
                },
                cx,
            );
        });
        cx.run_until_parked();
        cx.run_until_parked();

        let launched = PREVIEWED
            .get()
            .expect("previewed mutex")
            .lock()
            .expect("lock")
            .clone();
        assert_eq!(launched, vec![new_path.clone()]);
        assert!(new_path.is_file());
        cx.update(|cx| {
            assert_eq!(
                cx.resources().edit_sessions.sessions().count(),
                0,
                "Quick Look preview must never create a remote-edit session"
            );
            assert_eq!(cx.resources().preview_sessions.active_count(), 0);
        });
        let _ = std::fs::remove_dir_all(new_dir.as_str());
    }

    #[gpui_kit::test]
    fn failed_file_preview_cleans_temp_dir(cx: &mut TestAppContext) {
        install_globals(cx, "quick-look-failed");
        let (window, _channels) = connected_window(cx);
        let owner_tab_id = window
            .read_with(cx, |workspace, _cx| {
                workspace.left_tab().expect("left tab").id
            })
            .expect("read left tab");

        let (cleanup_dir, dest) = cx.update(|cx| {
            let store = &mut cx.resources_mut().preview_sessions;
            let request_id = store.allocate_request_id();
            let cleanup_dir = store.request_dir(request_id);
            let dest = LocalPath::new(format!("{}/secret.log", cleanup_dir.as_str()));
            store.register(request_id, owner_tab_id, cleanup_dir.clone(), dest.clone());
            (cleanup_dir, dest)
        });

        let dest_path = std::path::PathBuf::from(dest.as_str());
        std::fs::create_dir_all(dest_path.parent().expect("parent")).expect("dir");
        std::fs::write(&dest_path, b"partial").expect("write partial");

        start_plan(
            cx,
            TransferJob {
                id: TransferId(121),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv/secret.log")),
                destination: TransferEndpoint::Local(dest),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::default(),
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            },
        );

        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanFailed {
                    plan_id: TransferPlanId(121),
                    error: macsftp_core::UserFacingError::new(
                        macsftp_core::ErrorCode::PermissionDenied,
                        "Permission Denied",
                        "Cannot read secret.log",
                    ),
                },
                cx,
            );
        });
        cx.run_until_parked();
        cx.run_until_parked();

        assert!(
            !std::path::Path::new(cleanup_dir.as_str()).exists(),
            "failed preview must remove its temporary directory"
        );
    }

    #[gpui_kit::test]
    fn background_transfer_notifications_fire_for_plan_complete_fail_and_conflict(
        cx: &mut TestAppContext,
    ) {
        use std::cell::RefCell;

        thread_local! {
            static CAPTURED: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
        }
        fn record(title: &str, body: &str) {
            CAPTURED.with(|list| {
                list.borrow_mut()
                    .push((title.to_string(), body.to_string()))
            });
        }
        CAPTURED.with(|list| list.borrow_mut().clear());

        install_globals(cx, "bg-notifications");

        // 1. Background + enabled: plan completion emits once with redacted text.
        {
            let _guard = super::set_notification_test_hooks(Some(record), Some(true));
            let plan_id = TransferPlanId(501);
            let root_id = TransferId(501);
            let child_a = TransferId(502);
            let child_b = TransferId(503);
            let root_job = TransferJob {
                id: root_id,
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new("/Users/secret/project")),
                destination: TransferEndpoint::Remote(RemotePath::new("/srv/secret/project")),
                state: TransferState::Planning,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::OverwriteAll,
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(1),
            };
            let job_a = TransferJob {
                id: child_a,
                state: TransferState::Queued,
                ..root_job.clone()
            };
            let job_b = TransferJob {
                id: child_b,
                state: TransferState::Queued,
                ..root_job.clone()
            };
            cx.update(|cx| {
                dispatch_event(
                    AppEvent::TransferPlanStarted(Box::new(TransferPlanSnapshot {
                        plan: TransferPlan {
                            id: plan_id,
                            root_job_id: root_id,
                            remote_connection_key: None,
                            source_root: root_job.source.clone(),
                            destination_root: root_job.destination.clone(),
                            state: TransferPlanState::Planning,
                            planned_count: 2,
                            total_bytes: Some(200),
                            child_jobs: Vec::new(),
                            conflict_policy: ConflictPolicy::OverwriteAll,
                        },
                        root_job,
                    })),
                    cx,
                );
                dispatch_event(
                    AppEvent::TransferPlanProgress(macsftp_core::TransferPlanProgress {
                        plan_id,
                        planned_count: 2,
                        total_bytes: Some(200),
                        child_jobs: vec![job_a, job_b],
                    }),
                    cx,
                );
                dispatch_event(AppEvent::TransferPlanCompleted { plan_id }, cx);
                dispatch_event(
                    AppEvent::TransferCompleted {
                        transfer_id: child_a,
                    },
                    cx,
                );
                dispatch_event(
                    AppEvent::TransferCompleted {
                        transfer_id: child_b,
                    },
                    cx,
                );
            });
            CAPTURED.with(|list| {
                let items = list.borrow();
                assert_eq!(items.len(), 1, "multi-file plan must notify exactly once");
                assert_eq!(items[0].0, "Upload Complete");
                assert_eq!(items[0].1, "2 items finished.");
                assert!(!items[0].1.contains("secret"));
            });

            // 2. Transfer conflict notifies immediately while in background.
            CAPTURED.with(|list| list.borrow_mut().clear());
            cx.update(|cx| {
                dispatch_event(
                    AppEvent::TransferConflict(TransferConflictPrompt {
                        request_id: macsftp_core::ConflictRequestId(1),
                        plan_id,
                        transfer_id: child_a,
                        source: TransferEndpoint::Local(LocalPath::new("/Users/secret/a.txt")),
                        destination: TransferEndpoint::Remote(RemotePath::new("/srv/secret/a.txt")),
                        source_size: Some(10),
                        source_modified_at: None,
                        destination_size: None,
                        destination_modified_at: None,
                    }),
                    cx,
                );
            });
            CAPTURED.with(|list| {
                let items = list.borrow();
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].0, "Transfer Needs Attention");
                assert!(!items[0].1.contains("secret"));
            });

            // 3. Plan failure notifies once.
            CAPTURED.with(|list| list.borrow_mut().clear());
            start_plan(
                cx,
                TransferJob {
                    id: TransferId(510),
                    direction: TransferDirection::Download,
                    source: TransferEndpoint::Remote(RemotePath::new("/srv/secret/fail.bin")),
                    destination: TransferEndpoint::Local(LocalPath::new("/tmp/fail.bin")),
                    state: TransferState::Queued,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::default(),
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(2),
                },
            );
            cx.update(|cx| {
                dispatch_event(
                    AppEvent::TransferPlanFailed {
                        plan_id: TransferPlanId(510),
                        error: macsftp_core::UserFacingError::new(
                            macsftp_core::ErrorCode::PermissionDenied,
                            "Permission Denied",
                            "Cannot read file",
                        ),
                    },
                    cx,
                );
            });
            CAPTURED.with(|list| {
                let items = list.borrow();
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].0, "Download Failed");
            });

            // 4. Internal preview/edit temp download never notifies.
            CAPTURED.with(|list| list.borrow_mut().clear());
            let preview_dest = cx.update(|cx| {
                LocalPath::new(format!(
                    "{}/req/file.txt",
                    cx.resources().app_paths.previews_dir.as_str()
                ))
            });
            start_plan(
                cx,
                TransferJob {
                    id: TransferId(520),
                    direction: TransferDirection::Download,
                    source: TransferEndpoint::Remote(RemotePath::new("/srv/file.txt")),
                    destination: TransferEndpoint::Local(preview_dest),
                    state: TransferState::Queued,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::OverwriteAll,
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(3),
                },
            );
            cx.update(|cx| {
                dispatch_event(
                    AppEvent::TransferCompleted {
                        transfer_id: TransferId(520),
                    },
                    cx,
                );
            });
            CAPTURED.with(|list| {
                assert!(
                    list.borrow().is_empty(),
                    "internal preview downloads must never trigger system notifications"
                );
            });
        }

        // 5. Foreground window active suppresses notifications.
        CAPTURED.with(|list| list.borrow_mut().clear());
        {
            let _guard = super::set_notification_test_hooks(Some(record), Some(false));
            cx.update(|cx| {
                dispatch_event(
                    AppEvent::TransferConflict(TransferConflictPrompt {
                        request_id: macsftp_core::ConflictRequestId(2),
                        plan_id: TransferPlanId(501),
                        transfer_id: TransferId(502),
                        source: TransferEndpoint::Local(LocalPath::new("/tmp/a")),
                        destination: TransferEndpoint::Remote(RemotePath::new("/srv/a")),
                        source_size: Some(1),
                        source_modified_at: None,
                        destination_size: None,
                        destination_modified_at: None,
                    }),
                    cx,
                );
            });
            CAPTURED.with(|list| {
                assert!(
                    list.borrow().is_empty(),
                    "foreground window must suppress system notifications"
                );
            });
        }

        // 6. Disabling transfer_notifications_enabled suppresses notifications even in background.
        CAPTURED.with(|list| list.borrow_mut().clear());
        {
            let _guard = super::set_notification_test_hooks(Some(record), Some(true));
            cx.update(|cx| {
                let config_parent =
                    std::path::Path::new(cx.resources().app_paths.config_file.as_str())
                        .parent()
                        .expect("config file parent");
                std::fs::create_dir_all(config_parent).expect("create temp config dir");
                cx.resources_mut()
                    .config
                    .set_transfer_notifications_enabled(false)
                    .expect("disable notifications");
                dispatch_event(
                    AppEvent::TransferConflict(TransferConflictPrompt {
                        request_id: macsftp_core::ConflictRequestId(3),
                        plan_id: TransferPlanId(501),
                        transfer_id: TransferId(502),
                        source: TransferEndpoint::Local(LocalPath::new("/tmp/a")),
                        destination: TransferEndpoint::Remote(RemotePath::new("/srv/a")),
                        source_size: Some(1),
                        source_modified_at: None,
                        destination_size: None,
                        destination_modified_at: None,
                    }),
                    cx,
                );
            });
            CAPTURED.with(|list| {
                assert!(
                    list.borrow().is_empty(),
                    "disabled setting must suppress system notifications"
                );
            });
        }
    }

    #[test]
    fn residual_temp_flusher_cancels_same_batch_create_and_clear() {
        let store_path = LocalPath::new(format!(
            "{}/macsftp-flusher-cancel-{}.json",
            std::env::temp_dir().display(),
            std::process::id()
        ));
        let _ = std::fs::remove_file(store_path.as_str());
        let flusher = super::ResidualTempFlusher::default();
        let temp_path = "/srv/.ephemeral.txt.macsftp-part-99".to_string();
        let record = macsftp_core::ResidualTempRecord {
            connection_key: "example.com:22".to_string(),
            direction: TransferDirection::Upload,
            transfer_id: TransferId(99),
            path: temp_path.clone(),
            created_at: Timestamp::from_secs_since_epoch(1),
        };

        assert!(
            flusher.enqueue(
                store_path.clone(),
                super::ResidualTempDelta::Add(record),
            ),
            "first add should request a debounced flush"
        );
        assert_eq!(flusher.pending_len(), 1);
        assert!(
            !flusher.enqueue(
                store_path.clone(),
                super::ResidualTempDelta::Remove {
                    transfer_id: TransferId(99),
                    path: temp_path,
                },
            ),
            "cancelling remove must not schedule another flush"
        );
        assert_eq!(
            flusher.pending_len(),
            0,
            "same-batch create+clear must leave zero pending disk deltas"
        );

        flusher.flush_pending();
        assert!(
            !std::path::Path::new(store_path.as_str()).exists(),
            "flushing cancelled deltas must not touch disk"
        );
    }

    #[gpui_kit::test]
    fn dispatch_transfer_event_compacts_large_clean_plan_after_post_hooks(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        install_globals(cx, "compact-after-hooks");
        let plan_id = TransferPlanId(800);
        let root_id = TransferId(800);
        let child_count = macsftp_core::COMPACT_PLAN_CHILD_THRESHOLD;
        let now = Timestamp::from_secs_since_epoch(10);
        let dest_dir = std::env::temp_dir().join(format!(
            "macsftp-compact-hook-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let root_job = TransferJob {
            id: root_id,
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/srv/bundle")),
            destination: TransferEndpoint::Local(LocalPath::new(dest_dir.to_string_lossy())),
            state: TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: now,
        };
        let children: Vec<TransferJob> = (1..=child_count)
            .map(|offset| TransferJob {
                id: TransferId(800 + offset as u64),
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new(format!(
                    "/srv/bundle/sub/file-{offset}.txt"
                ))),
                destination: TransferEndpoint::Local(LocalPath::new(
                    dest_dir
                        .join("sub")
                        .join(format!("file-{offset}.txt"))
                        .to_string_lossy(),
                )),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::OverwriteAll,
                warnings: Vec::new(),
                created_at: now,
            })
            .collect();

        cx.update(|cx| {
            dispatch_event(
                AppEvent::TransferPlanStarted(Box::new(TransferPlanSnapshot {
                    plan: TransferPlan {
                        id: plan_id,
                        root_job_id: root_id,
                        remote_connection_key: None,
                        source_root: root_job.source.clone(),
                        destination_root: root_job.destination.clone(),
                        state: TransferPlanState::Planning,
                        planned_count: child_count,
                        total_bytes: Some((child_count as u64) * 16),
                        child_jobs: Vec::new(),
                        conflict_policy: ConflictPolicy::OverwriteAll,
                    },
                    root_job,
                })),
                cx,
            );
            dispatch_event(
                AppEvent::TransferPlanProgress(macsftp_core::TransferPlanProgress {
                    plan_id,
                    planned_count: child_count,
                    total_bytes: Some((child_count as u64) * 16),
                    child_jobs: children,
                }),
                cx,
            );
            dispatch_event(AppEvent::TransferPlanCompleted { plan_id }, cx);
            for offset in 1..=child_count {
                dispatch_event(
                    AppEvent::TransferCompleted {
                        transfer_id: TransferId(800 + offset as u64),
                    },
                    cx,
                );
            }

            let store = cx.transfers();
            let plan = store.find_plan(plan_id).expect("plan remains as summary");
            assert_eq!(plan.state, TransferPlanState::Completed);
            assert_eq!(plan.planned_count, child_count);
            assert!(
                plan.child_jobs.is_empty(),
                "clean completed plan must compact after post-hooks run"
            );
            assert_eq!(store.jobs.len(), 1);
            assert_eq!(store.jobs[0].id, root_id);
        });
    }

    #[gpui_kit::test]
    fn reload_local_tabs_for_changed_paths_reloads_matching_tab_only(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        install_globals(cx, "local-dir-watcher-reload");
        let base = std::env::temp_dir().join(format!(
            "macsftp-watch-reload-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let watched_dir = base.join("watched");
        let other_dir = base.join("other");
        std::fs::create_dir_all(&watched_dir).expect("create watched dir");
        std::fs::create_dir_all(&other_dir).expect("create other dir");
        let initial_file = watched_dir.join("keep.txt");
        std::fs::write(&initial_file, b"keep").expect("write initial file");
        let other_file = other_dir.join("other.txt");
        std::fs::write(&other_file, b"other").expect("write other file");

        let watched_path = LocalPath::new(watched_dir.to_string_lossy());
        let other_path = LocalPath::new(other_dir.to_string_lossy());
        let initial_entry = macsftp_core::EntryPath::Local(LocalPath::new(
            initial_file.to_string_lossy(),
        ));

        let (workspace, _channels) = connected_window(cx);
        workspace
            .update(cx, |workspace, window, cx| {
                let tab_id = workspace
                    .left_tab()
                    .expect("left active tab")
                    .id;
                workspace.switch_tab_to_local(tab_id, watched_path.clone(), window, cx);
            })
            .expect("set watched local tab");
        cx.run_until_parked();

        workspace
            .update(cx, |workspace, _window, _cx| {
                let tab = workspace.left_tab_mut().expect("watched tab");
                tab.selection.selected_paths = vec![initial_entry.clone()];
            })
            .expect("select initial file");

        let added_file = watched_dir.join("added.txt");
        std::fs::write(&added_file, b"added").expect("write added file");

        // Unrelated directory change must not touch the watched tab's entries.
        cx.update(|cx| {
            super::reload_local_tabs_for_changed_paths(&[other_path], cx);
        });
        cx.run_until_parked();
        workspace
            .read_with(cx, |workspace, _cx| {
                let names: Vec<&str> = workspace
                    .left_tab()
                    .expect("watched tab")
                    .local()
                    .expect("local pane")
                    .entries
                    .iter()
                    .map(|entry| entry.name.as_str())
                    .collect();
                assert_eq!(names, vec!["keep.txt"]);
            })
            .expect("verify unrelated change ignored");

        // Matching directory change reloads the listing and keeps selection.
        cx.update(|cx| {
            super::reload_local_tabs_for_changed_paths(&[watched_path], cx);
        });
        cx.run_until_parked();
        workspace
            .read_with(cx, |workspace, _cx| {
                let tab = workspace.left_tab().expect("watched tab");
                let names: Vec<&str> = tab
                    .local()
                    .expect("local pane")
                    .entries
                    .iter()
                    .map(|entry| entry.name.as_str())
                    .collect();
                assert_eq!(names, vec!["added.txt", "keep.txt"]);
                assert_eq!(tab.selection.selected_paths, vec![initial_entry]);
            })
            .expect("verify matching change reloaded and preserved selection");

        if let Err(error) = std::fs::remove_dir_all(&base) {
            tracing::warn!(%error, "could not remove local watcher test dir");
        }
    }
}
