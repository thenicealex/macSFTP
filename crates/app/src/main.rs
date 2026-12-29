mod app_actions;
mod app_menus;
mod assets;
mod edit_effects;
mod event_coordinator;
mod m7_regression;
mod palette_commands;
mod rate_sampler;
mod remote_dir_cache;
mod resources;
mod session_coordinator;
mod workspace;

use gpui_kit::{
    App, AppContext, Bounds, Global, Task, TaskExt as _, TitlebarOptions, WindowBounds,
    WindowHandle, WindowOptions, point, px, size,
};
use macsftp_core::RuntimeBridgeConfig;
use macsftp_platform::{AppPaths, prune_log_files, write_crash_marker};
use macsftp_sftp::{HostTrustConfig, RuntimeController};
use macsftp_storage::{AppearancePreference, ConfigStore, SessionStore, SessionWindowSnapshot};
use macsftp_ui::Theme;
use std::path::Path;
use tracing::{error, warn};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

use crate::app_actions::NewWindow;
use crate::app_menus::menu_bar;
use crate::assets::Assets;
use crate::event_coordinator::{
    AppEventCoordinator, flush_residual_temps_sync, present_orphaned_transfer_conflicts,
};
use crate::resources::{AppResources, SharedTransfers};
use crate::session_coordinator::{
    SessionCoordinator, checkpoint_after_window_closed, checkpoint_before_quit,
};
use crate::workspace::Workspace;

/// Display name used in the menu bar and as the window title while no tab is
/// open (§12.7). Single source: the application menu, the window title, and
/// the initial window options all read it from here.
pub(crate) const APP_NAME: &str = "macSFTP";

/// Owns the Tokio runtime controller for the app's lifetime so it can
/// be shut down explicitly (with timeout) when the app quits (ADR-002).
struct RuntimeHandle {
    controller: Option<RuntimeController>,
    /// Keeps the tracing file-appender worker alive for the app's
    /// lifetime; dropping it flushes buffered log lines.
    _log_guard: WorkerGuard,
}

impl Global for RuntimeHandle {}

const DEFAULT_LOG_FILTER: &str = concat!(
    "macsftp=info,macsftp_platform=info,macsftp_storage=info,",
    "macsftp_sftp=off,macsftp_sftp::connection=debug"
);

/// Install the global tracing subscriber. All diagnostics from the `sftp`
/// runtime, actor, and `app` UI flow through here.
///
/// - A non-blocking file appender writes to `log_path` (thread-safe for
///   the GPUI executor and the Tokio runtime both writing concurrently).
/// - `stderr` mirrors output for local development.
/// - `RUST_LOG` can override the filter for local development. By default,
///   SFTP diagnostics are limited to the audited connection-lifecycle target;
///   post-connect browsing and transfer events are not written.
///
/// Returns the [`WorkerGuard`] the caller must keep alive for the process.
fn init_logging(log_path: &str) -> WorkerGuard {
    let path = Path::new(log_path);
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "macsftp.log".to_string());
    if let Err(error) = prune_log_files(directory, file_name.as_str(), 7, 50 * 1024 * 1024) {
        eprintln!("macSFTP could not prune old diagnostic logs: {error}");
    }
    let appender = tracing_appender::rolling::daily(directory, file_name.as_str());
    let (non_blocking_writer, guard) = tracing_appender::non_blocking(appender);

    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));

    let file_layer = fmt::layer()
        .with_writer(non_blocking_writer)
        .with_ansi(false)
        .with_target(false);

    let stderr_layer = fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(true)
        .with_target(false);

    tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(stderr_layer)
        .init();

    guard
}

fn install_panic_hook(crash_marker_path: &str) {
    let crash_marker_path = crash_marker_path.to_string();
    std::panic::set_hook(Box::new(move |panic_info| {
        let location = panic_info.location();
        let source_file_name = location.and_then(|location| {
            Path::new(location.file())
                .file_name()
                .and_then(|name| name.to_str())
        });
        let source_line = location.map(std::panic::Location::line);
        if let Err(error) = write_crash_marker(
            Path::new(&crash_marker_path),
            env!("CARGO_PKG_VERSION"),
            source_file_name,
            source_line,
        ) {
            eprintln!("macSFTP encountered an error and could not write a crash marker: {error}");
        } else {
            eprintln!("macSFTP encountered an internal error; a crash marker was written");
        }
    }));
}

/// Remove all edit temp files/dirs on quit (edit sessions are in-memory only,
/// so nothing needs to survive shutdown). Best-effort: quit proceeds
/// regardless. Mirrors the launch-time clear in `main`.
fn cleanup_edit_temps(cx: &App) {
    if !cx.has_global::<AppResources>() {
        return;
    }
    let dir = cx.global::<AppResources>().app_paths.edits_dir.clone();
    clear_edit_temps_dir(&dir);
}

/// Clear the edits directory — removing the per-session subdirectories and the
/// files inside them, then recreating it empty. Extracted from
/// `cleanup_edit_temps` so the real work is unit-testable without constructing
/// an `App` and its globals. Reuses the same `clear_edits_dir` helper as the
/// launch-time cleanup, so nested `<edits_dir>/<run-id>/<session-id>/<file>` layouts are
/// removed wholesale (a flat `remove_file` sweep would silently skip them).
fn clear_edit_temps_dir(edits_dir: &macsftp_core::LocalPath) {
    if let Err(error) = macsftp_platform::clear_edits_dir(edits_dir) {
        warn!(error = %error, "could not clear edits directory on quit");
    }
}

fn cleanup_comparison_temps(cx: &App) {
    if !cx.has_global::<AppResources>() {
        return;
    }
    let dir = cx
        .global::<AppResources>()
        .app_paths
        .comparisons_dir
        .clone();
    clear_comparison_temps_dir(&dir);
}

fn clear_comparison_temps_dir(comparisons_dir: &macsftp_core::LocalPath) {
    if let Err(error) = macsftp_platform::clear_comparisons_dir(comparisons_dir) {
        warn!(error = %error, "could not clear comparisons directory on quit");
    }
}

fn cleanup_preview_temps(cx: &App) {
    if !cx.has_global::<AppResources>() {
        return;
    }
    let dir = cx.global::<AppResources>().app_paths.previews_dir.clone();
    clear_preview_temps_dir(&dir);
}

fn clear_preview_temps_dir(previews_dir: &macsftp_core::LocalPath) {
    if let Err(error) = macsftp_platform::clear_previews_dir(previews_dir) {
        warn!(error = %error, "could not clear previews directory on quit");
    }
}

fn main() {
    let app = gpui_kit::application().with_assets(Assets);
    // Native macOS behavior: the app stays alive with no windows open;
    // clicking the Dock icon opens a fresh window. gpui only fires this
    // when zero windows are open. Registered on the builder (not `App`);
    // the callback runs later, once the globals it reads are set.
    app.on_reopen(|cx: &mut App| {
        // `on_reopen` only runs with zero windows. Reap any edit sessions left
        // by an older build or interrupted close callback before a fresh tab
        // can encounter them through `find_active`.
        crate::workspace::cleanup_orphaned_edit_sessions(cx);
        let is_first_window = cx.windows().is_empty();
        open_workspace_window(cx, None, is_first_window).detach_and_log_err(cx);
    });
    app.run(|cx: &mut App| {
        macsftp_ui::init(cx);
        app_actions::init(cx);

        // Host trust files (architecture §10): read the user's known_hosts if
        // present, write only to the app-owned file.
        let home_dir = match std::env::var("HOME").ok().filter(|home| !home.trim().is_empty()) {
            Some(home) => home,
            None => {
                eprintln!(
                    "macSFTP requires the HOME environment variable to locate its secure application data."
                );
                std::process::exit(1);
            }
        };
        let app_paths = AppPaths::from_home_dir(&home_dir);
        if let Err(error) = app_paths.ensure_directories() {
            eprintln!("macSFTP could not create its application directories: {error}");
        }
        install_panic_hook(app_paths.crash_marker_file.as_str());
        let log_guard = init_logging(app_paths.log_file.as_str());
        let config_store = match ConfigStore::open(app_paths.config_file.clone()) {
            Ok(store) => store,
            Err(error) => {
                warn!(error = %error, "could not load app config; using defaults");
                ConfigStore::with_defaults_after_error(app_paths.config_file.clone(), error)
            }
        };
        let initial_theme = match config_store.config().appearance {
            AppearancePreference::System => Theme::for_appearance(cx.window_appearance()),
            AppearancePreference::Light => Theme::one_light(),
            AppearancePreference::Dark => Theme::one_dark(),
        };
        initial_theme.install(cx);
        let user_known_hosts = std::path::PathBuf::from(format!("{home_dir}/.ssh/known_hosts"));
        let trust_config = HostTrustConfig::new(
            std::path::PathBuf::from(app_paths.known_hosts_file.as_str()),
            user_known_hosts.exists().then_some(user_known_hosts),
        );

        let mut controller = RuntimeController::start(RuntimeBridgeConfig::default(), trust_config);
        let event_receiver = controller
            .take_event_receiver()
            .expect("runtime event receiver must be available at startup");
        cx.set_global(RuntimeHandle {
            controller: Some(controller),
            _log_guard: log_guard,
        });
        cx.on_app_quit(|cx| {
            checkpoint_before_quit(cx);
            flush_residual_temps_sync(cx);
            cleanup_edit_temps(cx);
            cleanup_comparison_temps(cx);
            cleanup_preview_temps(cx);
            if cx.has_global::<RuntimeHandle>()
                && let Some(controller) = cx.remove_global::<RuntimeHandle>().controller
            {
                controller.shutdown();
            }
            async {}
        })
        .detach();

        // Shared, process-wide app state: one instance per process, read
        // and written by every window (Cmd+N). Set before any window opens.
        cx.set_global(SessionCoordinator::new(SessionStore::open_or_empty(
            app_paths.session_file.clone(),
        )));
        // Clear any edit temp files left by a previous run before `app_paths`
        // is moved into `AppResources::load`; the edit-session registry it
        // builds starts empty, so on-disk edits must be cleared to match.
        if let Err(error) = macsftp_platform::clear_edits_dir(&app_paths.edits_dir) {
            warn!(error = %error, "could not clear stale edits directory at launch");
        }
        if let Err(error) = macsftp_platform::clear_comparisons_dir(&app_paths.comparisons_dir) {
            warn!(error = %error, "could not clear stale comparisons directory at launch");
        }
        if let Err(error) = macsftp_platform::clear_previews_dir(&app_paths.previews_dir) {
            warn!(error = %error, "could not clear stale previews directory at launch");
        }
        let initial_limits = config_store
            .config()
            .transfer_bandwidth_limits
            .to_limits();
        if (initial_limits.upload_bytes_per_sec.is_some()
            || initial_limits.download_bytes_per_sec.is_some())
            && let Some(controller) = cx.global::<RuntimeHandle>().controller.as_ref()
        {
            let _ = controller.client().try_send(
                macsftp_core::AppCommand::SetTransferBandwidthLimits(initial_limits),
            );
        }
        cx.set_global(AppResources::load(app_paths, config_store));
        cx.set_global(SharedTransfers::default());
        let event_coordinator = AppEventCoordinator::start(event_receiver, cx);
        cx.set_global(event_coordinator);
        // Long-lived loop that stats each open edit's temp file every second
        // and uploads saved changes back (or flags a remote conflict).
        cx.on_window_closed(|cx, _window_id| {
            checkpoint_after_window_closed(cx);
            crate::workspace::cleanup_orphaned_edit_sessions(cx);
            present_orphaned_transfer_conflicts(cx);
            crate::event_coordinator::schedule_sync_watched_local_dirs(cx);
        })
        .detach();

        // Cmd+N (and File > New Window) opens another independent window.
        // Registered at the App level so it fires regardless of which
        // window — if any — is focused.
        cx.on_action(|_: &NewWindow, cx: &mut App| {
            let is_first_window = cx.windows().is_empty();
            open_workspace_window(cx, None, is_first_window).detach_and_log_err(cx);
        });

        cx.set_menus(menu_bar());

        // A dropped `open_window` task cancels the window, so keep the restore
        // task alive: quitting on failure must wait until the task resolves.
        let restore = restore_workspace_windows(cx);
        cx.spawn(async move |cx| {
            match restore.await {
                Ok(()) => {
                    cx.update(crate::event_coordinator::schedule_sync_watched_local_dirs);
                }
                Err(error) => {
                    error!(error = ?error, "failed to open macSFTP window");
                    cx.update(|cx| cx.quit());
                }
            }
        })
        .detach();
    });
}

/// Open a new top-level workspace window. Shared by the initial launch,
/// the `NewWindow` action (Cmd+N / File > New Window), and the Dock-icon
/// reopen hook so all three construct a window identically.
///
/// Each window mints its own `RuntimeClient` from the one process-wide
/// [`RuntimeController`] and shares `AppResources`/`SharedTransfers` with
/// every other window. Runtime events are consumed once by
/// [`AppEventCoordinator`].
///
/// gpui-kit 0.13 opens windows asynchronously, so the returned task resolves
/// once the window exists; callers must await or detach it (dropping it
/// cancels the window). `is_first_window` is computed by the caller because
/// pending open tasks have not yet inserted their windows into `App`.
fn open_workspace_window(
    cx: &mut App,
    restore_session: Option<SessionWindowSnapshot>,
    is_first_window: bool,
) -> Task<gpui_kit::Result<WindowHandle<gpui_kit::base::Root>>> {
    let runtime_client = {
        let handle = cx.global::<RuntimeHandle>();
        let controller = handle
            .controller
            .as_ref()
            .expect("runtime controller must be running while opening a window");
        controller.client()
    };

    let window_session_id = restore_session
        .as_ref()
        .map(|snapshot| snapshot.id)
        .unwrap_or_else(|| cx.global_mut::<SessionCoordinator>().allocate_window_id());

    // The first window (including one reopened after the last closed) opens
    // centered at the default size. Additional windows pass `None` so gpui
    // cascades them off the active window instead of stacking exactly on
    // top of it.
    let window_bounds = if is_first_window {
        Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1200.0), px(800.0)),
            cx,
        )))
    } else {
        None
    };

    let window = cx.open_window(
        WindowOptions {
            window_bounds,
            window_min_size: Some(size(px(720.0), px(480.0))),
            // Transparent custom titlebar: the tab bar is the top chrome
            // (see render_tab_bar). The native traffic lights stay, placed
            // inside its 34px strip; the tab bar reserves room for them.
            // The title itself is never drawn (transparent titlebars hide
            // it) but it names the window in Mission Control and the Window
            // menu; the workspace then follows the active tab (§12.7).
            titlebar: Some(TitlebarOptions {
                title: Some(APP_NAME.into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(12.0), px(11.0))),
            }),
            ..Default::default()
        },
        // The builder is `'static`: it owns the client, window id and restore
        // snapshot instead of borrowing anything from this function.
        move |window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(
                    runtime_client,
                    window_session_id,
                    restore_session,
                    window,
                    cx,
                )
            });
            cx.new(|cx| gpui_kit::base::Root::new(workspace, window, cx))
        },
    );
    cx.spawn(async move |cx| {
        let window = window.await?;
        cx.update(|cx| {
            cx.global_mut::<SessionCoordinator>()
                .register_window(window_session_id);
            present_orphaned_transfer_conflicts(cx);
            cx.activate(true);
        });
        Ok(window)
    })
}

fn restore_workspace_windows(cx: &mut App) -> Task<gpui_kit::Result<()>> {
    let session = cx.global_mut::<SessionCoordinator>().take_restore_session();
    let is_first_window = cx.windows().is_empty();
    // A fresh launch has no saved windows: open one without an active-window
    // restore. Otherwise restore each snapshot and remember which one was
    // active so it can be raised once all windows exist.
    let (snapshots, active_window_index) = if session.windows.is_empty() {
        (vec![None], None)
    } else {
        let index = session
            .active_window_index
            .min(session.windows.len().saturating_sub(1));
        (session.windows.into_iter().map(Some).collect(), Some(index))
    };

    let mut tasks = Vec::with_capacity(snapshots.len());
    for (index, snapshot) in snapshots.into_iter().enumerate() {
        tasks.push(open_workspace_window(
            cx,
            snapshot,
            is_first_window && index == 0,
        ));
    }

    cx.spawn(async move |cx| {
        let mut active_window = None;
        for (index, task) in tasks.into_iter().enumerate() {
            let window = task.await?;
            if Some(index) == active_window_index {
                active_window = Some(window);
            }
        }
        cx.update(|cx| {
            if let Some(window) = active_window {
                window.update(cx, |_workspace, window, _cx| window.activate_window())?;
            }
            cx.activate(true);
            Ok(())
        })
    })
}

#[cfg(test)]
mod tests {
    use tracing::Level;
    use tracing_subscriber::prelude::*;

    use super::DEFAULT_LOG_FILTER;

    #[test]
    fn default_filter_limits_sftp_logs_to_connection_lifecycle() {
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(DEFAULT_LOG_FILTER));

        tracing::subscriber::with_default(subscriber, || {
            assert!(tracing::enabled!(
                target: "macsftp_sftp::connection",
                Level::DEBUG
            ));
            assert!(!tracing::enabled!(
                target: "macsftp_sftp::runtime",
                Level::ERROR
            ));
            assert!(!tracing::enabled!(target: "russh", Level::ERROR));
        });
    }

    #[test]
    fn clear_edit_temps_dir_removes_nested_session_dirs() {
        // Mirror the real on-disk layout: edit temps live in per-session
        // SUBDIRECTORIES (`<edits_dir>/<run-id>/<session-id>/<file>`), not as flat
        // files. A `remove_file` sweep would silently skip the subdirs and
        // leave everything behind; this asserts the nested layout is cleared.
        let base =
            std::env::temp_dir().join(format!("macsftp-quit-cleanup-{}", std::process::id()));
        std::fs::remove_dir_all(&base).ok();
        let edits_dir = macsftp_core::LocalPath::new(base.to_string_lossy().to_string());
        let session_dir = base.join("1");
        std::fs::create_dir_all(&session_dir).expect("create session temp dir");
        let temp_file = session_dir.join("config.json");
        std::fs::write(&temp_file, b"{\"k\":1}").expect("write temp file");

        super::clear_edit_temps_dir(&edits_dir);

        assert!(!temp_file.exists(), "nested temp file should be removed");
        assert!(
            !session_dir.exists(),
            "per-session subdir should be removed"
        );
        assert!(
            base.exists(),
            "edits_dir itself should be recreated empty by clear_edits_dir"
        );
        assert_eq!(
            std::fs::read_dir(&base).expect("read edits dir").count(),
            0,
            "edits_dir should be empty after cleanup"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn clear_comparison_temps_dir_removes_nested_request_dirs() {
        let base = std::env::temp_dir().join(format!(
            "macsftp-compare-quit-cleanup-{}",
            std::process::id()
        ));
        std::fs::remove_dir_all(&base).ok();
        let comparisons_dir = macsftp_core::LocalPath::new(base.to_string_lossy().to_string());
        let left_dir = base.join("run-1/1/left");
        std::fs::create_dir_all(&left_dir).expect("create comparison side dir");
        let snapshot = left_dir.join("nginx.conf");
        std::fs::write(&snapshot, b"server {}").expect("write snapshot");

        super::clear_comparison_temps_dir(&comparisons_dir);

        assert!(!snapshot.exists(), "nested snapshot should be removed");
        assert!(base.exists(), "comparisons_dir should be recreated empty");
        assert_eq!(
            std::fs::read_dir(&base)
                .expect("read comparisons dir")
                .count(),
            0
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn clear_preview_temps_dir_removes_nested_request_dirs() {
        let base = std::env::temp_dir().join(format!(
            "macsftp-preview-quit-cleanup-{}",
            std::process::id()
        ));
        std::fs::remove_dir_all(&base).ok();
        let previews_dir = macsftp_core::LocalPath::new(base.to_string_lossy().to_string());
        let request_dir = base.join("run-1/1");
        std::fs::create_dir_all(&request_dir).expect("create preview request dir");
        let snapshot = request_dir.join("diagram.png");
        std::fs::write(&snapshot, b"png").expect("write preview snapshot");

        super::clear_preview_temps_dir(&previews_dir);

        assert!(
            !snapshot.exists(),
            "nested preview snapshot should be removed"
        );
        assert!(base.exists(), "previews_dir should be recreated empty");
        assert_eq!(
            std::fs::read_dir(&base).expect("read previews dir").count(),
            0
        );
        std::fs::remove_dir_all(&base).ok();
    }
}
