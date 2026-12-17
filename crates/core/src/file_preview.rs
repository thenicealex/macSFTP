//! State machine tracking read-only remote file previews (Quick Look).
//!
//! Performs no filesystem or network I/O and holds no GPUI/Tokio types.
//! Each remote preview receives a unique [`PreviewRequestId`] and isolates its
//! downloaded copy under `<previews_dir>/<run_id>/<request_id>/<name>`.
//! If a newer preview starts before an older download finishes, the older
//! request completes as [`PreviewAdvance::Superseded`] so stale Quick Look
//! windows never pop up out of order.

use crate::{LocalPath, TabId};

/// Unique identifier for one Quick Look preview request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PreviewRequestId(pub u64);

/// Outcome returned when a transfer event advances [`PreviewSessionStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewAdvance {
    /// The transfer did not belong to any active preview request.
    NotMatched,
    /// The latest preview download finished and can be opened in Quick Look.
    ReadyToLaunch {
        request_id: PreviewRequestId,
        owner_tab_id: TabId,
        file_path: LocalPath,
        cleanup_dir: LocalPath,
    },
    /// An older preview download finished after a newer preview was requested;
    /// remove `cleanup_dir` silently without opening Quick Look.
    Superseded {
        request_id: PreviewRequestId,
        cleanup_dir: LocalPath,
    },
    /// The preview download failed or was cancelled; remove `cleanup_dir`.
    /// `is_latest` tells the caller whether to surface the error in the status bar.
    Failed {
        request_id: PreviewRequestId,
        owner_tab_id: TabId,
        message: String,
        cleanup_dir: LocalPath,
        is_latest: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreviewSession {
    request_id: PreviewRequestId,
    owner_tab_id: TabId,
    cleanup_dir: LocalPath,
    destination: LocalPath,
}

/// Process-wide registry for in-flight remote Quick Look preview downloads.
#[derive(Debug, Clone)]
pub struct PreviewSessionStore {
    previews_dir: LocalPath,
    run_id: String,
    next_request_id: u64,
    latest_request_id: Option<PreviewRequestId>,
    sessions: Vec<PreviewSession>,
}

impl PreviewSessionStore {
    pub fn new(previews_dir: LocalPath, run_id: String) -> Self {
        Self {
            previews_dir,
            run_id,
            next_request_id: 1,
            latest_request_id: None,
            sessions: Vec::new(),
        }
    }

    /// Allocate the next unique preview request id and mark it as the latest
    /// preview intent (including local previews, so an older remote download
    /// finishing afterwards will not steal focus from a local Quick Look).
    pub fn allocate_request_id(&mut self) -> PreviewRequestId {
        let id = PreviewRequestId(self.next_request_id);
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.latest_request_id = Some(id);
        id
    }

    /// Root temp directory owned by `request_id`.
    pub fn request_dir(&self, request_id: PreviewRequestId) -> LocalPath {
        let root = self.previews_dir.as_str().trim_end_matches('/');
        LocalPath::new(format!("{root}/{}/{}", self.run_id, request_id.0))
    }

    /// Register a remote preview download waiting on `destination`.
    pub fn register(
        &mut self,
        request_id: PreviewRequestId,
        owner_tab_id: TabId,
        cleanup_dir: LocalPath,
        destination: LocalPath,
    ) {
        self.sessions.push(PreviewSession {
            request_id,
            owner_tab_id,
            cleanup_dir,
            destination,
        });
    }

    /// Advance the preview request waiting on `destination`.
    pub fn on_destination_finished(
        &mut self,
        destination: &LocalPath,
        outcome: Result<(), String>,
    ) -> PreviewAdvance {
        let Some(index) = self
            .sessions
            .iter()
            .position(|session| &session.destination == destination)
        else {
            return PreviewAdvance::NotMatched;
        };

        let session = self.sessions.swap_remove(index);
        let is_latest = self.latest_request_id == Some(session.request_id);
        match outcome {
            Ok(()) if is_latest => PreviewAdvance::ReadyToLaunch {
                request_id: session.request_id,
                owner_tab_id: session.owner_tab_id,
                file_path: session.destination,
                cleanup_dir: session.cleanup_dir,
            },
            Ok(()) => PreviewAdvance::Superseded {
                request_id: session.request_id,
                cleanup_dir: session.cleanup_dir,
            },
            Err(message) => PreviewAdvance::Failed {
                request_id: session.request_id,
                owner_tab_id: session.owner_tab_id,
                message,
                cleanup_dir: session.cleanup_dir,
                is_latest,
            },
        }
    }

    /// Drop a registered preview request (for example when command dispatch
    /// fails) and return its temp directory for cleanup.
    pub fn cancel_request(&mut self, request_id: PreviewRequestId) -> Option<LocalPath> {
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
    use super::{PreviewAdvance, PreviewSessionStore};
    use crate::{LocalPath, TabId};

    fn test_store() -> PreviewSessionStore {
        PreviewSessionStore::new(LocalPath::new("/tmp/macsftp-previews"), "run-1".to_string())
    }

    #[test]
    fn latest_preview_launches_on_completion_and_ignores_duplicates() {
        let mut store = test_store();
        let request_id = store.allocate_request_id();
        let dir = store.request_dir(request_id);
        let dest = LocalPath::new(format!("{}/report.pdf", dir.as_str()));
        store.register(request_id, TabId(2), dir.clone(), dest.clone());

        assert_eq!(
            store.on_destination_finished(&LocalPath::new("/unrelated/file"), Ok(())),
            PreviewAdvance::NotMatched
        );
        assert_eq!(
            store.on_destination_finished(&dest, Ok(())),
            PreviewAdvance::ReadyToLaunch {
                request_id,
                owner_tab_id: TabId(2),
                file_path: dest.clone(),
                cleanup_dir: dir,
            }
        );
        assert_eq!(store.active_count(), 0);
        assert_eq!(
            store.on_destination_finished(&dest, Ok(())),
            PreviewAdvance::NotMatched
        );
    }

    #[test]
    fn newer_preview_supersedes_earlier_in_flight_download() {
        let mut store = test_store();
        let first = store.allocate_request_id();
        let first_dir = store.request_dir(first);
        let first_dest = LocalPath::new(format!("{}/old.png", first_dir.as_str()));
        store.register(first, TabId(1), first_dir.clone(), first_dest.clone());

        let second = store.allocate_request_id();
        let second_dir = store.request_dir(second);
        let second_dest = LocalPath::new(format!("{}/new.png", second_dir.as_str()));
        store.register(second, TabId(1), second_dir.clone(), second_dest.clone());

        assert_eq!(
            store.on_destination_finished(&first_dest, Ok(())),
            PreviewAdvance::Superseded {
                request_id: first,
                cleanup_dir: first_dir,
            }
        );
        assert_eq!(
            store.on_destination_finished(&second_dest, Ok(())),
            PreviewAdvance::ReadyToLaunch {
                request_id: second,
                owner_tab_id: TabId(1),
                file_path: second_dest,
                cleanup_dir: second_dir,
            }
        );
        assert_eq!(store.active_count(), 0);
    }

    #[test]
    fn failure_reports_is_latest_accurately_and_cancel_returns_cleanup_dir() {
        let mut store = test_store();
        let first = store.allocate_request_id();
        let first_dir = store.request_dir(first);
        let first_dest = LocalPath::new(format!("{}/a.txt", first_dir.as_str()));
        store.register(first, TabId(3), first_dir.clone(), first_dest.clone());

        let second = store.allocate_request_id();
        let second_dir = store.request_dir(second);
        let second_dest = LocalPath::new(format!("{}/b.txt", second_dir.as_str()));
        store.register(second, TabId(3), second_dir.clone(), second_dest.clone());

        assert_eq!(
            store.on_destination_finished(&first_dest, Err("old failed".to_string())),
            PreviewAdvance::Failed {
                request_id: first,
                owner_tab_id: TabId(3),
                message: "old failed".to_string(),
                cleanup_dir: first_dir,
                is_latest: false,
            }
        );
        assert_eq!(
            store.on_destination_finished(&second_dest, Err("new failed".to_string())),
            PreviewAdvance::Failed {
                request_id: second,
                owner_tab_id: TabId(3),
                message: "new failed".to_string(),
                cleanup_dir: second_dir,
                is_latest: true,
            }
        );

        let third = store.allocate_request_id();
        let third_dir = store.request_dir(third);
        let third_dest = LocalPath::new(format!("{}/c.txt", third_dir.as_str()));
        store.register(third, TabId(4), third_dir.clone(), third_dest);
        assert_eq!(store.cancel_request(third), Some(third_dir));
        assert_eq!(store.cancel_request(third), None);
    }
}
