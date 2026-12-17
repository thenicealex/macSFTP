//! State machine tracking dual-pane file comparisons backed by temporary downloads.
//!
//! Performs no filesystem or network I/O and holds no GPUI/Tokio types.
//! Each comparison receives a unique [`CompareRequestId`] and isolates remote
//! downloads under `<comparisons_dir>/<run_id>/<request_id>/{left,right}/<name>`
//! so identical filenames from both panes never collide.

use crate::{LocalPath, TabId};

/// Unique identifier for one dual-pane file comparison request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CompareRequestId(pub u64);

/// Side of the workspace contributing one file to a comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareSide {
    Left,
    Right,
}

impl CompareSide {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

/// Outcome returned when a transfer event advances [`CompareSessionStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareAdvance {
    /// The transfer did not belong to any active comparison request.
    NotMatched,
    /// One download completed while the opposite side is still in flight.
    Waiting,
    /// Every required download finished; the diff tool can be launched now.
    ReadyToLaunch {
        request_id: CompareRequestId,
        owner_tab_id: TabId,
        left_path: LocalPath,
        right_path: LocalPath,
        cleanup_dir: LocalPath,
    },
    /// One required download failed or was cancelled; discard remaining results
    /// and remove `cleanup_dir`.
    Failed {
        request_id: CompareRequestId,
        owner_tab_id: TabId,
        message: String,
        cleanup_dir: LocalPath,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompareSession {
    request_id: CompareRequestId,
    owner_tab_id: TabId,
    cleanup_dir: LocalPath,
    left_path: LocalPath,
    right_path: LocalPath,
    pending_destinations: Vec<LocalPath>,
}

/// Process-wide registry for in-flight dual-pane file comparison downloads.
#[derive(Debug, Clone)]
pub struct CompareSessionStore {
    comparisons_dir: LocalPath,
    run_id: String,
    next_request_id: u64,
    sessions: Vec<CompareSession>,
}

impl CompareSessionStore {
    pub fn new(comparisons_dir: LocalPath, run_id: String) -> Self {
        Self {
            comparisons_dir,
            run_id,
            next_request_id: 1,
            sessions: Vec::new(),
        }
    }

    pub fn allocate_request_id(&mut self) -> CompareRequestId {
        let id = CompareRequestId(self.next_request_id);
        self.next_request_id = self.next_request_id.saturating_add(1);
        id
    }

    /// Root temp directory owned by `request_id`.
    pub fn request_dir(&self, request_id: CompareRequestId) -> LocalPath {
        let root = self.comparisons_dir.as_str().trim_end_matches('/');
        LocalPath::new(format!("{root}/{}/{}", self.run_id, request_id.0))
    }

    /// Local download path for one side of `request_id`.
    pub fn side_path(
        &self,
        request_id: CompareRequestId,
        side: CompareSide,
        file_name: &str,
    ) -> LocalPath {
        let root = self.request_dir(request_id);
        LocalPath::new(format!("{}/{}/{}", root.as_str(), side.as_str(), file_name))
    }

    /// Register a comparison request waiting on one or two download targets.
    /// Returns `false` if `pending_destinations` is empty (nothing to await).
    pub fn register(
        &mut self,
        request_id: CompareRequestId,
        owner_tab_id: TabId,
        cleanup_dir: LocalPath,
        left_path: LocalPath,
        right_path: LocalPath,
        pending_destinations: Vec<LocalPath>,
    ) -> bool {
        if pending_destinations.is_empty() {
            return false;
        }
        self.sessions.push(CompareSession {
            request_id,
            owner_tab_id,
            cleanup_dir,
            left_path,
            right_path,
            pending_destinations,
        });
        true
    }

    /// Advance the comparison waiting on `destination`. Once a session either
    /// completes or fails it is removed so late events from the opposite side
    /// cannot launch a stale diff or report a second error.
    pub fn on_destination_finished(
        &mut self,
        destination: &LocalPath,
        outcome: Result<(), String>,
    ) -> CompareAdvance {
        let Some(index) = self.sessions.iter().position(|session| {
            session
                .pending_destinations
                .iter()
                .any(|path| path == destination)
        }) else {
            return CompareAdvance::NotMatched;
        };

        match outcome {
            Err(message) => {
                let session = self.sessions.swap_remove(index);
                CompareAdvance::Failed {
                    request_id: session.request_id,
                    owner_tab_id: session.owner_tab_id,
                    message,
                    cleanup_dir: session.cleanup_dir,
                }
            }
            Ok(()) => {
                self.sessions[index]
                    .pending_destinations
                    .retain(|path| path != destination);
                if self.sessions[index].pending_destinations.is_empty() {
                    let session = self.sessions.swap_remove(index);
                    CompareAdvance::ReadyToLaunch {
                        request_id: session.request_id,
                        owner_tab_id: session.owner_tab_id,
                        left_path: session.left_path,
                        right_path: session.right_path,
                        cleanup_dir: session.cleanup_dir,
                    }
                } else {
                    CompareAdvance::Waiting
                }
            }
        }
    }

    /// Drop a registered request (for example when dispatching its second
    /// download fails) and return its temp directory for cleanup.
    pub fn cancel_request(&mut self, request_id: CompareRequestId) -> Option<LocalPath> {
        let index = self
            .sessions
            .iter()
            .position(|session| session.request_id == request_id)?;
        Some(self.sessions.swap_remove(index).cleanup_dir)
    }

    pub fn active_count(&self) -> usize {
        self.sessions.len()
    }
}

#[cfg(test)]
mod tests {
    use super::{CompareAdvance, CompareRequestId, CompareSessionStore, CompareSide};
    use crate::{LocalPath, TabId};

    fn test_store() -> CompareSessionStore {
        CompareSessionStore::new(
            LocalPath::new("/tmp/macsftp-comparisons"),
            "run-1".to_string(),
        )
    }

    #[test]
    fn side_paths_isolate_identical_filenames_per_request_and_side() {
        let mut store = test_store();
        let first = store.allocate_request_id();
        let second = store.allocate_request_id();
        assert_ne!(first, second);

        let left = store.side_path(first, CompareSide::Left, "nginx.conf");
        let right = store.side_path(first, CompareSide::Right, "nginx.conf");
        let other = store.side_path(second, CompareSide::Left, "nginx.conf");
        assert_eq!(
            left.as_str(),
            "/tmp/macsftp-comparisons/run-1/1/left/nginx.conf"
        );
        assert_eq!(
            right.as_str(),
            "/tmp/macsftp-comparisons/run-1/1/right/nginx.conf"
        );
        assert_eq!(
            other.as_str(),
            "/tmp/macsftp-comparisons/run-1/2/left/nginx.conf"
        );
        assert_ne!(left, right);
        assert_ne!(left, other);
    }

    #[test]
    fn single_remote_download_launches_on_completion() {
        let mut store = test_store();
        let request_id = store.allocate_request_id();
        let cleanup = store.request_dir(request_id);
        let left = LocalPath::new("/local/a.conf");
        let right = store.side_path(request_id, CompareSide::Right, "a.conf");

        assert!(store.register(
            request_id,
            TabId(1),
            cleanup.clone(),
            left.clone(),
            right.clone(),
            vec![right.clone()],
        ));
        assert_eq!(
            store.on_destination_finished(&LocalPath::new("/unrelated/file"), Ok(())),
            CompareAdvance::NotMatched
        );
        assert_eq!(
            store.on_destination_finished(&right, Ok(())),
            CompareAdvance::ReadyToLaunch {
                request_id,
                owner_tab_id: TabId(1),
                left_path: left,
                right_path: right.clone(),
                cleanup_dir: cleanup,
            }
        );
        assert_eq!(store.active_count(), 0);
        assert_eq!(
            store.on_destination_finished(&right, Ok(())),
            CompareAdvance::NotMatched
        );
    }

    #[test]
    fn dual_remote_comparison_waits_for_both_sides_in_any_order() {
        let mut store = test_store();
        let request_id = store.allocate_request_id();
        let cleanup = store.request_dir(request_id);
        let left = store.side_path(request_id, CompareSide::Left, "app.toml");
        let right = store.side_path(request_id, CompareSide::Right, "app.toml");

        assert!(store.register(
            request_id,
            TabId(7),
            cleanup.clone(),
            left.clone(),
            right.clone(),
            vec![left.clone(), right.clone()],
        ));
        assert_eq!(
            store.on_destination_finished(&right, Ok(())),
            CompareAdvance::Waiting
        );
        assert_eq!(store.active_count(), 1);
        assert_eq!(
            store.on_destination_finished(&left, Ok(())),
            CompareAdvance::ReadyToLaunch {
                request_id,
                owner_tab_id: TabId(7),
                left_path: left,
                right_path: right,
                cleanup_dir: cleanup,
            }
        );
        assert_eq!(store.active_count(), 0);
    }

    #[test]
    fn failure_on_one_side_clears_session_and_ignores_late_peer_result() {
        let mut store = test_store();
        let request_id = store.allocate_request_id();
        let cleanup = store.request_dir(request_id);
        let left = store.side_path(request_id, CompareSide::Left, "a.log");
        let right = store.side_path(request_id, CompareSide::Right, "b.log");

        assert!(store.register(
            request_id,
            TabId(3),
            cleanup.clone(),
            left.clone(),
            right.clone(),
            vec![left.clone(), right.clone()],
        ));
        assert_eq!(
            store.on_destination_finished(&left, Err("Download failed.".to_string())),
            CompareAdvance::Failed {
                request_id,
                owner_tab_id: TabId(3),
                message: "Download failed.".to_string(),
                cleanup_dir: cleanup,
            }
        );
        assert_eq!(store.active_count(), 0);
        assert_eq!(
            store.on_destination_finished(&right, Ok(())),
            CompareAdvance::NotMatched
        );
        assert_eq!(
            store.on_destination_finished(&right, Err("late failure".to_string())),
            CompareAdvance::NotMatched
        );
    }

    #[test]
    fn register_rejects_empty_pending_list_and_cancel_returns_cleanup_dir() {
        let mut store = test_store();
        let id = CompareRequestId(99);
        assert!(!store.register(
            id,
            TabId(1),
            LocalPath::new("/tmp/x"),
            LocalPath::new("/tmp/a"),
            LocalPath::new("/tmp/b"),
            Vec::new(),
        ));
        assert_eq!(store.active_count(), 0);

        let request_id = store.allocate_request_id();
        let cleanup = store.request_dir(request_id);
        let left = store.side_path(request_id, CompareSide::Left, "a");
        assert!(store.register(
            request_id,
            TabId(2),
            cleanup.clone(),
            left.clone(),
            LocalPath::new("/local/b"),
            vec![left],
        ));
        assert_eq!(store.cancel_request(request_id), Some(cleanup));
        assert_eq!(store.cancel_request(request_id), None);
    }
}
