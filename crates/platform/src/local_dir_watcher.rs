//! Non-recursive, debounced watcher for active local directories.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use macsftp_core::LocalPath;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tracing::{error, warn};

/// Default debounce window for coalescing bursts of directory changes.
pub const DEFAULT_LOCAL_WATCH_DEBOUNCE: Duration = Duration::from_millis(250);

/// Errors returned when starting a [`LocalDirWatcher`].
#[derive(Debug)]
pub enum LocalDirWatcherError {
    Init(String),
    SpawnThread(std::io::Error),
}

impl std::fmt::Display for LocalDirWatcherError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Init(message) => write!(
                formatter,
                "failed to initialize directory watcher: {message}"
            ),
            Self::SpawnThread(error) => {
                write!(
                    formatter,
                    "failed to spawn directory watcher thread: {error}"
                )
            }
        }
    }
}

impl std::error::Error for LocalDirWatcherError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Init(_) => None,
            Self::SpawnThread(error) => Some(error),
        }
    }
}

struct WatcherState {
    /// Maps each canonical directory path being watched to the caller-facing
    /// `LocalPath` values that resolve to it (handles symlinked paths such as
    /// `/var` vs `/private/var` on macOS).
    reported_by_canonical: HashMap<PathBuf, Vec<LocalPath>>,
    /// Debounced change deadlines keyed by caller-facing directory path.
    pending: HashMap<LocalPath, Instant>,
    stopped: bool,
    generation: u64,
}

/// Non-recursive filesystem watcher over a dynamic set of local directories.
///
/// Uses a `Mutex + Condvar` worker thread with a generation counter to avoid
/// lost wakeups and ensure immediate shutdown in `Drop` without Tokio.
pub struct LocalDirWatcher {
    watcher: RecommendedWatcher,
    /// Maps each currently watched canonical path back to the active count.
    watched_canonical: HashSet<PathBuf>,
    state: Arc<(Mutex<WatcherState>, Condvar)>,
    worker_handle: Option<std::thread::JoinHandle<()>>,
}

impl LocalDirWatcher {
    /// Start watching with the default 250ms debounce window.
    pub fn start(
        on_change: Arc<dyn Fn(LocalPath) + Send + Sync + 'static>,
    ) -> Result<Self, LocalDirWatcherError> {
        Self::start_with_debounce(DEFAULT_LOCAL_WATCH_DEBOUNCE, on_change)
    }

    /// Start watching with a custom debounce window.
    pub fn start_with_debounce(
        debounce_window: Duration,
        on_change: Arc<dyn Fn(LocalPath) + Send + Sync + 'static>,
    ) -> Result<Self, LocalDirWatcherError> {
        let state = Arc::new((
            Mutex::new(WatcherState {
                reported_by_canonical: HashMap::new(),
                pending: HashMap::new(),
                stopped: false,
                generation: 0,
            }),
            Condvar::new(),
        ));

        let callback_state = Arc::clone(&state);
        let watcher = RecommendedWatcher::new(
            move |result: Result<notify::Event, notify::Error>| {
                let event = match result {
                    Ok(event) => event,
                    Err(error) => {
                        warn!(%error, "local directory watcher reported an error");
                        return;
                    }
                };
                if matches!(event.kind, EventKind::Access(_)) {
                    return;
                }
                let mut guard = match callback_state.0.lock() {
                    Ok(guard) => guard,
                    Err(_) => return,
                };
                let mut touched = false;
                let deadline = Instant::now() + debounce_window;
                for event_path in event.paths {
                    touched |= record_event_path(&mut guard, &event_path, deadline);
                }
                if touched {
                    guard.generation = guard.generation.wrapping_add(1);
                    callback_state.1.notify_one();
                }
            },
            notify::Config::default(),
        )
        .map_err(|error| LocalDirWatcherError::Init(error.to_string()))?;

        let worker_state = Arc::clone(&state);
        let worker_handle = std::thread::Builder::new()
            .name("macsftp-local-dir-watcher".into())
            .spawn(move || run_debounce_loop(worker_state, on_change))
            .map_err(LocalDirWatcherError::SpawnThread)?;

        Ok(Self {
            watcher,
            watched_canonical: HashSet::new(),
            state,
            worker_handle: Some(worker_handle),
        })
    }

    /// Replace the active set of watched directories (deduplicated).
    ///
    /// Newly added directories are watched with `RecursiveMode::NonRecursive`;
    /// removed directories are unwatched and dropped from any pending debounce
    /// window so late callbacks do not fire.
    pub fn set_watched_paths(&mut self, paths: impl IntoIterator<Item = LocalPath>) {
        let mut desired_by_canonical: HashMap<PathBuf, Vec<LocalPath>> = HashMap::new();
        let mut seen_reported: HashSet<LocalPath> = HashSet::new();

        for path in paths {
            if !seen_reported.insert(path.clone()) {
                continue;
            }
            let raw = Path::new(path.as_str());
            let canonical = std::fs::canonicalize(raw).unwrap_or_else(|_| raw.to_path_buf());
            desired_by_canonical
                .entry(canonical)
                .or_default()
                .push(path);
        }

        let to_unwatch: Vec<PathBuf> = self
            .watched_canonical
            .iter()
            .filter(|path| !desired_by_canonical.contains_key(*path))
            .cloned()
            .collect();

        for canonical in to_unwatch {
            if let Err(error) = self.watcher.unwatch(&canonical) {
                warn!(%error, path = %canonical.display(), "failed to unwatch local directory");
            }
            self.watched_canonical.remove(&canonical);
        }

        let mut active_by_canonical: HashMap<PathBuf, Vec<LocalPath>> = HashMap::new();
        for (canonical, reported_paths) in desired_by_canonical {
            if self.watched_canonical.contains(&canonical) {
                active_by_canonical.insert(canonical, reported_paths);
                continue;
            }
            match self.watcher.watch(&canonical, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.watched_canonical.insert(canonical.clone());
                    active_by_canonical.insert(canonical, reported_paths);
                }
                Err(error) => {
                    warn!(%error, path = %canonical.display(), "failed to watch local directory");
                }
            }
        }

        if let Ok(mut guard) = self.state.0.lock() {
            let state = &mut *guard;
            state.reported_by_canonical = active_by_canonical;
            let reported = &state.reported_by_canonical;
            state.pending.retain(|pending_path, _| {
                reported.values().any(|list| list.contains(pending_path))
            });
            state.generation = state.generation.wrapping_add(1);
            self.state.1.notify_one();
        }
    }

    /// Stop watching all active directories.
    pub fn unwatch_all(&mut self) {
        self.set_watched_paths(std::iter::empty());
    }

    /// Number of distinct canonical directories currently watched.
    pub fn watched_count(&self) -> usize {
        self.watched_canonical.len()
    }
}

impl Drop for LocalDirWatcher {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.0.lock() {
            guard.stopped = true;
            guard.pending.clear();
            self.state.1.notify_all();
        }
        if let Some(handle) = self.worker_handle.take()
            && let Err(panic_payload) = handle.join()
        {
            error!(
                ?panic_payload,
                "error joining local directory watcher thread"
            );
        }
    }
}

fn record_event_path(state: &mut WatcherState, event_path: &Path, deadline: Instant) -> bool {
    let mut matched = false;
    if let Some(reported_paths) = state.reported_by_canonical.get(event_path) {
        for reported in reported_paths {
            state.pending.insert(reported.clone(), deadline);
            matched = true;
        }
    }
    if let Some(parent) = event_path.parent()
        && let Some(reported_paths) = state.reported_by_canonical.get(parent)
    {
        for reported in reported_paths {
            state.pending.insert(reported.clone(), deadline);
            matched = true;
        }
    }
    matched
}

fn run_debounce_loop(
    state: Arc<(Mutex<WatcherState>, Condvar)>,
    on_change: Arc<dyn Fn(LocalPath) + Send + Sync + 'static>,
) {
    loop {
        let mut ready_paths = Vec::new();
        let (wait_opt, observed_generation) = {
            let mut guard = match state.0.lock() {
                Ok(guard) => guard,
                Err(_) => break,
            };
            if guard.stopped {
                break;
            }
            let now = Instant::now();
            let due_keys: Vec<LocalPath> = guard
                .pending
                .iter()
                .filter(|(_, deadline)| **deadline <= now)
                .map(|(path, _)| path.clone())
                .collect();
            for key in due_keys {
                if guard.pending.remove(&key).is_some() {
                    ready_paths.push(key);
                }
            }
            let earliest = guard.pending.values().copied().min();
            let wait_opt = match earliest {
                None => None,
                Some(deadline) if deadline > now => Some(deadline - now),
                Some(_) => Some(Duration::from_millis(5)),
            };
            (wait_opt, guard.generation)
        };

        for path in ready_paths {
            on_change(path);
        }

        let guard = match state.0.lock() {
            Ok(guard) => guard,
            Err(_) => break,
        };
        if guard.stopped {
            break;
        }
        if guard.generation != observed_generation {
            continue;
        }
        match wait_opt {
            None => {
                if state.1.wait(guard).is_err() {
                    break;
                }
            }
            Some(timeout) => {
                if state.1.wait_timeout(guard, timeout).is_err() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    use super::*;

    static TEMP_DIR_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let sequence = TEMP_DIR_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "macsftp-local-dir-watcher-{label}-{}-{sequence}",
            std::process::id()
        ))
    }

    #[test]
    fn debounces_burst_of_writes_into_single_callback() {
        let dir = unique_temp_dir("debounce");
        std::fs::create_dir_all(&dir).expect("temp watch directory should be created");
        let watch_path = LocalPath::new(dir.to_string_lossy().into_owned());

        let (sender, receiver) = mpsc::channel();
        let mut watcher = LocalDirWatcher::start(Arc::new(move |changed| {
            let _send_result = sender.send(changed);
        }))
        .expect("local dir watcher should start");

        // Duplicate entries should deduplicate to one watched directory.
        watcher.set_watched_paths([watch_path.clone(), watch_path.clone()]);
        assert_eq!(watcher.watched_count(), 1);

        // Give the OS watcher a brief moment to attach.
        std::thread::sleep(Duration::from_millis(100));

        for index in 0..3 {
            std::fs::write(
                dir.join(format!("file-{index}.txt")),
                format!("data-{index}"),
            )
            .expect("test file should be written");
            std::thread::sleep(Duration::from_millis(20));
        }

        let first = receiver
            .recv_timeout(Duration::from_secs(3))
            .expect("watcher should invoke callback after debounced file creation");
        assert_eq!(first, watch_path);

        // Drain brief follow-up window to verify the burst coalesced.
        let extra = receiver.recv_timeout(Duration::from_millis(450));
        assert!(
            extra.is_err(),
            "burst of writes within debounce window should coalesce into one callback, got extra {extra:?}"
        );

        watcher.unwatch_all();
        assert_eq!(watcher.watched_count(), 0);
        drop(watcher);
        std::fs::remove_dir_all(&dir).expect("temp watch directory should be cleaned up");
    }

    #[test]
    fn unwatch_and_drop_stop_callbacks_cleanly() {
        let dir = unique_temp_dir("unwatch");
        std::fs::create_dir_all(&dir).expect("temp watch directory should be created");
        let watch_path = LocalPath::new(dir.to_string_lossy().into_owned());

        let (sender, receiver) = mpsc::channel();
        let mut watcher = LocalDirWatcher::start_with_debounce(
            Duration::from_millis(100),
            Arc::new(move |changed| {
                let _send_result = sender.send(changed);
            }),
        )
        .expect("local dir watcher should start");

        watcher.set_watched_paths([watch_path]);
        assert_eq!(watcher.watched_count(), 1);
        watcher.unwatch_all();
        assert_eq!(watcher.watched_count(), 0);

        std::fs::write(dir.join("after-unwatch.txt"), "ignored")
            .expect("post-unwatch test file should be written");
        assert!(
            receiver.recv_timeout(Duration::from_millis(300)).is_err(),
            "unwatched directory should not trigger callbacks"
        );

        drop(watcher);
        std::fs::remove_dir_all(&dir).expect("temp watch directory should be cleaned up");
    }
}
