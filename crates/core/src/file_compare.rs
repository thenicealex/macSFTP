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
    /// One required download failed or was cancelled. The first failure surfaces
    /// `message` and asks the caller to cancel `peer_destinations` downloads.
    ///
    /// When `peer_destinations` is non-empty the session stays registered until
    /// those peers report job-level completion; the caller must NOT delete
    /// `cleanup_dir` yet. When empty, the session was removed and `cleanup_dir`
    /// can be deleted immediately.
    Failed {
        request_id: CompareRequestId,
        owner_tab_id: TabId,
        message: String,
        cleanup_dir: LocalPath,
        peer_destinations: Vec<LocalPath>,
    },
    /// Every peer of an already-failed comparison reached a job-level terminal
    /// state. Remove `cleanup_dir` without reporting another error.
    CleanupAfterFailure {
        request_id: CompareRequestId,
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
    failed: bool,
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
            failed: false,
        });
        true
    }

    /// Advance the comparison waiting on `destination`. A finished session is
    /// removed so late events cannot launch a stale diff. A failed session stays
    /// registered until every peer destination also reaches a job-level terminal
    /// state, so its temp directory is never deleted under an active download.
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

        if self.sessions[index].failed {
            self.sessions[index]
                .pending_destinations
                .retain(|path| path != destination);
            if self.sessions[index].pending_destinations.is_empty() {
                let session = self.sessions.swap_remove(index);
                return CompareAdvance::CleanupAfterFailure {
                    request_id: session.request_id,
                    cleanup_dir: session.cleanup_dir,
                };
            }
            return CompareAdvance::Waiting;
        }

        match outcome {
            Err(message) => {
                self.sessions[index]
                    .pending_destinations
                    .retain(|path| path != destination);
                let peer_destinations = self.sessions[index].pending_destinations.clone();
                if peer_destinations.is_empty() {
                    let session = self.sessions.swap_remove(index);
                    return CompareAdvance::Failed {
                        request_id: session.request_id,
                        owner_tab_id: session.owner_tab_id,
                        message,
                        cleanup_dir: session.cleanup_dir,
                        peer_destinations,
                    };
                }
                self.sessions[index].failed = true;
                CompareAdvance::Failed {
                    request_id: self.sessions[index].request_id,
                    owner_tab_id: self.sessions[index].owner_tab_id,
                    message,
                    cleanup_dir: self.sessions[index].cleanup_dir.clone(),
                    peer_destinations,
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

    /// Abort a comparison whose download dispatch partially failed, keeping only
    /// destinations whose downloads were actually sent (`started_destinations`)
    /// in the peer wait set. Unsent downloads never touch disk and must not delay
    /// cleanup.
    pub fn fail_request(
        &mut self,
        request_id: CompareRequestId,
        started_destinations: &[LocalPath],
        message: String,
    ) -> Option<CompareAdvance> {
        let index = self
            .sessions
            .iter()
            .position(|session| session.request_id == request_id && !session.failed)?;
        self.sessions[index]
            .pending_destinations
            .retain(|path| started_destinations.contains(path));
        self.sessions[index].failed = true;
        let peer_destinations = self.sessions[index].pending_destinations.clone();
        if peer_destinations.is_empty() {
            let session = self.sessions.swap_remove(index);
            return Some(CompareAdvance::Failed {
                request_id: session.request_id,
                owner_tab_id: session.owner_tab_id,
                message,
                cleanup_dir: session.cleanup_dir,
                peer_destinations,
            });
        }
        Some(CompareAdvance::Failed {
            request_id: self.sessions[index].request_id,
            owner_tab_id: self.sessions[index].owner_tab_id,
            message,
            cleanup_dir: self.sessions[index].cleanup_dir.clone(),
            peer_destinations,
        })
    }

    pub fn is_failed_destination(&self, destination: &LocalPath) -> bool {
        self.sessions.iter().any(|session| {
            session.failed
                && session
                    .pending_destinations
                    .iter()
                    .any(|p| p == destination)
        })
    }

    /// Fallback cleanup when a cancelled peer never produces job-level terminal
    /// events (for example a disconnected runtime). Removes the failed session so
    /// subsequent late events are ignored.
    pub fn expire_failed_request(&mut self, request_id: CompareRequestId) -> Option<LocalPath> {
        let index = self
            .sessions
            .iter()
            .position(|session| session.request_id == request_id && session.failed)?;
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
    fn failure_on_one_side_waits_for_peer_quiescence_before_cleanup() {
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
                cleanup_dir: cleanup.clone(),
                peer_destinations: vec![right.clone()],
            }
        );
        assert_eq!(store.active_count(), 1);
        assert!(store.is_failed_destination(&right));

        // Peer failure (e.g. from cancellation) also quiesces without a second error.
        assert_eq!(
            store.on_destination_finished(&right, Err("cancelled".to_string())),
            CompareAdvance::CleanupAfterFailure {
                request_id,
                cleanup_dir: cleanup,
            }
        );
        assert_eq!(store.active_count(), 0);
        assert_eq!(
            store.on_destination_finished(&right, Ok(())),
            CompareAdvance::NotMatched
        );
        assert_eq!(
            store.on_destination_finished(&left, Err("duplicate".to_string())),
            CompareAdvance::NotMatched
        );
    }

    #[test]
    fn single_side_failure_removes_session_and_allows_immediate_cleanup() {
        let mut store = test_store();
        let request_id = store.allocate_request_id();
        let cleanup = store.request_dir(request_id);
        let right = store.side_path(request_id, CompareSide::Right, "b.log");
        assert!(store.register(
            request_id,
            TabId(3),
            cleanup.clone(),
            LocalPath::new("/local/a.log"),
            right.clone(),
            vec![right],
        ));
        assert_eq!(
            store.on_destination_finished(
                &store.side_path(request_id, CompareSide::Right, "b.log"),
                Err("Download failed.".to_string()),
            ),
            CompareAdvance::Failed {
                request_id,
                owner_tab_id: TabId(3),
                message: "Download failed.".to_string(),
                cleanup_dir: cleanup,
                peer_destinations: Vec::new(),
            }
        );
        assert_eq!(store.active_count(), 0);
    }

    #[test]
    fn fail_request_keeps_only_started_destinations_and_expiry_is_idempotent() {
        let mut store = test_store();
        let request_id = store.allocate_request_id();
        let cleanup = store.request_dir(request_id);
        let left = store.side_path(request_id, CompareSide::Left, "a");
        let right = store.side_path(request_id, CompareSide::Right, "b");

        assert!(store.register(
            request_id,
            TabId(2),
            cleanup.clone(),
            left.clone(),
            right.clone(),
            vec![left.clone(), right.clone()],
        ));
        // Only `left` was dispatched before the second command failed to send.
        assert_eq!(
            store.fail_request(
                request_id,
                std::slice::from_ref(&left),
                "Could not start".into()
            ),
            Some(CompareAdvance::Failed {
                request_id,
                owner_tab_id: TabId(2),
                message: "Could not start".into(),
                cleanup_dir: cleanup.clone(),
                peer_destinations: vec![left.clone()],
            })
        );
        assert!(
            store
                .fail_request(request_id, std::slice::from_ref(&left), "again".into())
                .is_none()
        );
        assert_eq!(store.expire_failed_request(request_id), Some(cleanup));
        assert_eq!(store.expire_failed_request(request_id), None);
        assert_eq!(
            store.on_destination_finished(&left, Ok(())),
            CompareAdvance::NotMatched
        );

        // When no started destination remains, fail_request removes immediately.
        let second = store.allocate_request_id();
        assert!(store.register(
            second,
            TabId(2),
            store.request_dir(second),
            left.clone(),
            right.clone(),
            vec![left.clone(), right.clone()],
        ));
        assert_eq!(
            store.fail_request(second, &[], "nothing started".into()),
            Some(CompareAdvance::Failed {
                request_id: second,
                owner_tab_id: TabId(2),
                message: "nothing started".into(),
                cleanup_dir: store.request_dir(second),
                peer_destinations: Vec::new(),
            })
        );
        assert_eq!(store.active_count(), 0);
    }

    #[test]
    fn register_rejects_empty_pending_list() {
        let mut store = test_store();
        assert!(!store.register(
            CompareRequestId(99),
            TabId(1),
            LocalPath::new("/tmp/x"),
            LocalPath::new("/tmp/a"),
            LocalPath::new("/tmp/b"),
            Vec::new(),
        ));
        assert_eq!(store.active_count(), 0);
    }
}
