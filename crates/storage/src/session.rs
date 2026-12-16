use macsftp_core::{FileSort, LocalPath, WindowSessionId, is_bidi_or_control};
use serde::{Deserialize, Serialize};
use tracing::info;

use super::StorageError;
use crate::write_private_file_atomically;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionTabKind {
    #[default]
    Empty,
    Local,
    Remote,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTabSnapshot {
    #[serde(default)]
    pub kind: SessionTabKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub sort: FileSort,
    #[serde(default)]
    pub show_hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionPaneGroupSnapshot {
    #[serde(default)]
    pub active_tab_index: usize,
    #[serde(default)]
    pub tabs: Vec<SessionTabSnapshot>,
}

// `PartialEq` only: the remembered layout is an `f32`, which has no `Eq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionWindowSnapshot {
    pub id: WindowSessionId,
    #[serde(default)]
    pub left_pane: SessionPaneGroupSnapshot,
    #[serde(default)]
    pub right_pane: SessionPaneGroupSnapshot,
    /// Share of the content area the left pane took, so a window reopens with
    /// the balance the user left it at. `serde(default)` keeps sessions written
    /// without a recorded layout loading cleanly.
    #[serde(default)]
    pub pane_split_ratio: Option<f32>,
    /// Transfer drawer height in points.
    #[serde(default)]
    pub transfer_drawer_height: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionFile {
    pub version: u32,
    #[serde(default)]
    pub active_window_index: usize,
    #[serde(default)]
    pub windows: Vec<SessionWindowSnapshot>,
}

#[derive(Deserialize)]
struct SessionVersion {
    version: u32,
}

fn sanitize_pane_group(pane: &mut SessionPaneGroupSnapshot) {
    if pane.tabs.is_empty() {
        pane.active_tab_index = 0;
    } else if pane.active_tab_index >= pane.tabs.len() {
        pane.active_tab_index = pane.tabs.len() - 1;
    }
    for tab in &mut pane.tabs {
        if tab.kind == SessionTabKind::Remote && tab.port == 0 {
            tab.port = 22;
        }
        if tab.title.chars().any(is_bidi_or_control) {
            tab.title = tab
                .title
                .chars()
                .filter(|c| !is_bidi_or_control(*c))
                .collect();
            if tab.title.is_empty() {
                tab.title = match tab.kind {
                    SessionTabKind::Empty => "New Tab".to_string(),
                    SessionTabKind::Local => "Local".to_string(),
                    SessionTabKind::Remote => "Restored Connection".to_string(),
                };
            }
        }
        if tab.host.chars().any(is_bidi_or_control) {
            tab.host = tab
                .host
                .chars()
                .filter(|c| !is_bidi_or_control(*c))
                .collect();
        }
        if tab.username.chars().any(is_bidi_or_control) {
            tab.username = tab
                .username
                .chars()
                .filter(|c| !is_bidi_or_control(*c))
                .collect();
        }
        if let Some(path) = &mut tab.path
            && path.chars().any(is_bidi_or_control)
        {
            *path = path.chars().filter(|c| !is_bidi_or_control(*c)).collect();
        }
        if tab.path.as_ref().is_some_and(String::is_empty) {
            tab.path = None;
        }
    }
}

impl SessionFile {
    pub const CURRENT_VERSION: u32 = 3;

    pub fn empty() -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            active_window_index: 0,
            windows: Vec::new(),
        }
    }

    pub fn sanitize(&mut self) {
        for window in &mut self.windows {
            window.pane_split_ratio = window
                .pane_split_ratio
                .filter(|ratio| ratio.is_finite() && *ratio > 0.0 && *ratio < 1.0);
            window.transfer_drawer_height = window
                .transfer_drawer_height
                .filter(|height| height.is_finite() && *height > 0.0);
            sanitize_pane_group(&mut window.left_pane);
            sanitize_pane_group(&mut window.right_pane);
        }
    }

    pub fn load(path: &LocalPath) -> Result<Self, StorageError> {
        let mut session = match std::fs::read_to_string(path.as_str()) {
            Ok(contents) => {
                let version: SessionVersion =
                    serde_json::from_str(&contents).map_err(|error| StorageError::Parse {
                        message: error.to_string(),
                    })?;
                match version.version {
                    0..=2 => {
                        info!(
                            legacy_version = version.version,
                            current_version = Self::CURRENT_VERSION,
                            "resetting legacy session.json to default dual-pane state"
                        );
                        Self::empty()
                    }
                    Self::CURRENT_VERSION => {
                        serde_json::from_str(&contents).map_err(|error| StorageError::Parse {
                            message: error.to_string(),
                        })?
                    }
                    unsupported => {
                        return Err(StorageError::UnsupportedVersion {
                            found: unsupported,
                            supported: Self::CURRENT_VERSION,
                        });
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::empty(),
            Err(error) => {
                return Err(StorageError::Io {
                    path: path.as_str().to_string(),
                    message: error.to_string(),
                });
            }
        };
        session.sanitize();
        Ok(session)
    }

    pub fn save(&self, path: &LocalPath) -> Result<(), StorageError> {
        let json = serde_json::to_string_pretty(self).map_err(|error| StorageError::Parse {
            message: error.to_string(),
        })?;
        write_private_file_atomically(std::path::Path::new(path.as_str()), json.as_bytes()).map_err(
            |error| StorageError::Io {
                path: path.as_str().to_string(),
                message: error.to_string(),
            },
        )
    }
}

pub struct SessionStore {
    path: LocalPath,
    file: SessionFile,
    initial_error: Option<StorageError>,
}

impl SessionStore {
    pub fn open(path: LocalPath) -> Result<Self, StorageError> {
        let file = SessionFile::load(&path)?;
        Ok(Self {
            path,
            file,
            initial_error: None,
        })
    }

    pub fn open_or_empty(path: LocalPath) -> Self {
        match Self::open(path.clone()) {
            Ok(store) => store,
            Err(error) => Self {
                path,
                file: SessionFile::empty(),
                initial_error: Some(error),
            },
        }
    }

    pub fn path(&self) -> &LocalPath {
        &self.path
    }

    pub fn file(&self) -> &SessionFile {
        &self.file
    }

    pub fn initial_error(&self) -> Option<&StorageError> {
        self.initial_error.as_ref()
    }

    pub fn replace(&mut self, file: SessionFile) {
        self.file = file;
    }

    pub fn save(&self) -> Result<(), StorageError> {
        if self.initial_error.is_some() {
            return Err(StorageError::RecoveryRequired {
                path: self.path.as_str().to_string(),
            });
        }
        self.file.save(&self.path)
    }

    /// Preserve an unreadable/unsupported session file, then atomically write
    /// the current in-memory snapshot and reopen the normal save path.
    pub fn recover_and_save(&mut self) -> Result<Option<LocalPath>, StorageError> {
        if self.initial_error.is_none() {
            self.save()?;
            return Ok(None);
        }

        let original = match std::fs::read(self.path.as_str()) {
            Ok(original) => Some(original),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(StorageError::Io {
                    path: self.path.as_str().to_string(),
                    message: error.to_string(),
                });
            }
        };
        let backup_path = original.as_ref().map(|original| {
            let backup_path = next_recovery_backup_path(&self.path)?;
            write_private_file_atomically(std::path::Path::new(backup_path.as_str()), original)
                .map(|()| backup_path)
                .map_err(|error| StorageError::Io {
                    path: self.path.as_str().to_string(),
                    message: error.to_string(),
                })
        });
        let backup_path = backup_path.transpose()?;

        self.file.save(&self.path)?;
        self.initial_error = None;
        Ok(backup_path)
    }
}

fn next_recovery_backup_path(path: &LocalPath) -> Result<LocalPath, StorageError> {
    let base = format!("{}.corrupt", path.as_str());
    if !std::path::Path::new(&base).exists() {
        return Ok(LocalPath::new(base));
    }
    for suffix in 1u64..=u64::MAX {
        let candidate = format!("{base}.{suffix}");
        if !std::path::Path::new(&candidate).exists() {
            return Ok(LocalPath::new(candidate));
        }
    }
    Err(StorageError::Io {
        path: path.as_str().to_string(),
        message: "no recovery backup name is available".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use macsftp_core::LocalPath;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_path(label: &str) -> LocalPath {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        LocalPath::new(format!(
            "{}/macsftp-session-{}-{}-{}.json",
            std::env::temp_dir().display(),
            label,
            std::process::id(),
            seq
        ))
    }

    #[test]
    fn session_round_trip_preserves_dual_pane_tabs_sort_and_hidden() {
        use macsftp_core::{FileSortField, SortDirection};

        let path = temp_path("roundtrip");
        let mut store = SessionStore::open_or_empty(path.clone());
        let custom_sort = FileSort {
            field: FileSortField::ModifiedAt,
            direction: SortDirection::Descending,
            directories_first: false,
        };
        store.replace(SessionFile {
            version: SessionFile::CURRENT_VERSION,
            active_window_index: 0,
            windows: vec![SessionWindowSnapshot {
                id: WindowSessionId(7),
                left_pane: SessionPaneGroupSnapshot {
                    active_tab_index: 0,
                    tabs: vec![
                        SessionTabSnapshot {
                            kind: SessionTabKind::Local,
                            title: "Home".into(),
                            profile_id: None,
                            host: String::new(),
                            port: 0,
                            username: String::new(),
                            path: Some("/Users/alex".into()),
                            sort: custom_sort.clone(),
                            show_hidden: true,
                        },
                        SessionTabSnapshot {
                            kind: SessionTabKind::Empty,
                            title: "New Tab".into(),
                            profile_id: None,
                            host: String::new(),
                            port: 0,
                            username: String::new(),
                            path: None,
                            sort: FileSort::default(),
                            show_hidden: false,
                        },
                    ],
                },
                right_pane: SessionPaneGroupSnapshot {
                    active_tab_index: 1,
                    tabs: vec![
                        SessionTabSnapshot {
                            kind: SessionTabKind::Remote,
                            title: "a.example".into(),
                            profile_id: Some(3),
                            host: "a.example".into(),
                            port: 22,
                            username: "alex".into(),
                            path: Some("/home/alex".into()),
                            sort: FileSort::default(),
                            show_hidden: false,
                        },
                        SessionTabSnapshot {
                            kind: SessionTabKind::Remote,
                            title: "b.example".into(),
                            profile_id: None,
                            host: "b.example".into(),
                            port: 2222,
                            username: "root".into(),
                            path: None,
                            sort: FileSort {
                                field: FileSortField::Size,
                                direction: SortDirection::Ascending,
                                directories_first: true,
                            },
                            show_hidden: true,
                        },
                    ],
                },
                pane_split_ratio: Some(0.55),
                transfer_drawer_height: Some(180.0),
            }],
        });
        store.save().expect("save session");
        let reloaded = SessionStore::open(path).expect("reopen");
        let window = &reloaded.file().windows[0];
        assert_eq!(window.id, WindowSessionId(7));
        assert_eq!(window.left_pane.active_tab_index, 0);
        assert_eq!(window.left_pane.tabs.len(), 2);
        assert_eq!(window.left_pane.tabs[0].kind, SessionTabKind::Local);
        assert_eq!(window.left_pane.tabs[0].sort, custom_sort);
        assert!(window.left_pane.tabs[0].show_hidden);
        assert_eq!(window.left_pane.tabs[1].kind, SessionTabKind::Empty);

        assert_eq!(window.right_pane.active_tab_index, 1);
        assert_eq!(window.right_pane.tabs.len(), 2);
        assert_eq!(window.right_pane.tabs[0].kind, SessionTabKind::Remote);
        assert_eq!(window.right_pane.tabs[0].profile_id, Some(3));
        assert_eq!(window.right_pane.tabs[1].port, 2222);
        assert!(window.right_pane.tabs[1].show_hidden);
        assert_eq!(window.right_pane.tabs[1].sort.field, FileSortField::Size);
    }

    #[test]
    fn legacy_version_one_and_two_reset_cleanly_without_initial_error() {
        let fixtures = [
            (
                "legacy-v1",
                r#"{"version":1,"active_tab_index":1,"tabs":[{"title":"a","host":"a","port":22,"username":"u"}]}"#,
            ),
            (
                "legacy-v2",
                r#"{"version":2,"active_window_index":0,"windows":[{"id":1,"active_tab_index":0,"tabs":[{"title":"a","host":"a","port":22,"username":"u","local_path":"/tmp","remote_path":"/srv"}]}]}"#,
            ),
        ];
        for (label, payload) in fixtures {
            let path = temp_path(label);
            std::fs::write(path.as_str(), payload).expect("write legacy session fixture");

            let store = SessionStore::open_or_empty(path.clone());
            assert!(
                store.initial_error().is_none(),
                "{label} must reset cleanly without setting initial_error"
            );
            assert_eq!(store.file().version, SessionFile::CURRENT_VERSION);
            assert!(store.file().windows.is_empty());
            // Normal save remains enabled (not blocked by RecoveryRequired).
            store
                .save()
                .expect("normal save must succeed after clean legacy reset");
            std::fs::remove_file(path.as_str()).expect("clean up fixture");
        }
    }

    #[test]
    fn corrupt_json_open_or_empty_yields_empty() {
        let path = temp_path("corrupt");
        std::fs::write(path.as_str(), "{not json").expect("write corrupt");
        let store = SessionStore::open_or_empty(path.clone());
        assert!(store.file().windows.is_empty());
        assert!(store.initial_error().is_some());
        assert!(matches!(
            store.save(),
            Err(StorageError::RecoveryRequired { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(path.as_str()).expect("read preserved corrupt session"),
            "{not json"
        );
    }

    #[test]
    fn recover_and_save_preserves_corrupt_input_then_reopens_writes() {
        let path = temp_path("recover-corrupt");
        std::fs::write(path.as_str(), "{not json").expect("write corrupt session");
        let mut store = SessionStore::open_or_empty(path.clone());
        let mut replacement = SessionFile::empty();
        replacement.active_window_index = 2;
        store.replace(replacement);

        let backup = store
            .recover_and_save()
            .expect("recovery should preserve and replace corrupt input")
            .expect("corrupt input should produce a backup");

        assert_eq!(
            std::fs::read_to_string(backup.as_str()).expect("read recovery backup"),
            "{not json"
        );
        assert!(store.initial_error().is_none());
        assert_eq!(
            SessionFile::load(&path)
                .expect("replacement session should be readable")
                .active_window_index,
            2
        );
        store
            .save()
            .expect("normal saves should resume after recovery");

        std::fs::remove_file(path.as_str()).expect("remove recovered session");
        std::fs::remove_file(backup.as_str()).expect("remove recovery backup");
    }

    #[test]
    fn unsupported_version_open_or_empty_yields_empty() {
        let path = temp_path("badver");
        std::fs::write(
            path.as_str(),
            r#"{"version":99,"active_tab_index":0,"tabs":[{"title":"x","host":"x","port":22,"username":"u"}]}"#,
        )
        .expect("write");
        let store = SessionStore::open_or_empty(path);
        assert!(store.file().windows.is_empty());
        assert!(store.initial_error().is_some());
    }

    #[test]
    fn serialized_session_has_no_secret_keys() {
        let path = temp_path("nosecret");
        let mut store = SessionStore::open_or_empty(path.clone());
        store.replace(SessionFile {
            version: SessionFile::CURRENT_VERSION,
            active_window_index: 0,
            windows: vec![SessionWindowSnapshot {
                id: WindowSessionId(1),
                left_pane: SessionPaneGroupSnapshot::default(),
                right_pane: SessionPaneGroupSnapshot {
                    active_tab_index: 0,
                    tabs: vec![SessionTabSnapshot {
                        kind: SessionTabKind::Remote,
                        title: "h".into(),
                        profile_id: None,
                        host: "h".into(),
                        port: 22,
                        username: "u".into(),
                        path: Some("/srv".into()),
                        sort: FileSort::default(),
                        show_hidden: false,
                    }],
                },
                pane_split_ratio: None,
                transfer_drawer_height: None,
            }],
        });
        store.save().expect("save");
        let raw = std::fs::read_to_string(path.as_str()).expect("read");
        for forbidden in ["password", "passphrase", "secret", "auth", "key_path"] {
            assert!(
                !raw.to_lowercase().contains(forbidden),
                "session json must not contain {forbidden}: {raw}"
            );
        }
    }

    #[test]
    fn failed_save_preserves_previous_session_file() {
        use std::os::unix::fs::PermissionsExt;

        let directory = format!("{}.dir", temp_path("preserve-on-failure").as_str());
        std::fs::create_dir_all(&directory).expect("create protected session directory");
        let path = LocalPath::new(format!("{directory}/session.json"));
        let mut original = SessionFile::empty();
        original.active_window_index = 3;
        original.save(&path).expect("save original session");
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500))
            .expect("make session directory read-only");

        let replacement = SessionFile::empty();
        assert!(replacement.save(&path).is_err());

        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .expect("restore session directory permissions");
        let reloaded = SessionFile::load(&path).expect("original session should remain readable");
        assert_eq!(reloaded.active_window_index, 3);
        std::fs::remove_dir_all(directory).expect("remove protected session directory");
    }

    /// A session file written by a NEWER release (v4 or v99) is not "corrupt":
    /// the recovery guidance differs (upgrade vs restore), so it must be
    /// classified as UnsupportedVersion rather than Parse.
    #[test]
    fn newer_session_version_reports_unsupported_version() {
        for future_version in [4u32, 99u32] {
            let path = temp_path(&format!("future-v{future_version}"));
            let fixture = format!(r#"{{"version": {future_version}}}"#);
            std::fs::write(path.as_str(), &fixture).expect("write future fixture");

            let error = SessionStore::open(path.clone())
                .err()
                .expect("future version must be rejected");
            assert!(matches!(
                &error,
                StorageError::UnsupportedVersion { found, supported }
                    if *found == future_version && *supported == SessionFile::CURRENT_VERSION
            ));
            // The future-version bytes are preserved untouched.
            assert_eq!(
                std::fs::read_to_string(path.as_str()).expect("reread fixture"),
                fixture
            );
        }
    }

    /// The remembered layout is an `f32` in JSON, so it has to survive a
    /// write/read round trip exactly — otherwise a restart would nudge the
    /// divider every time.
    #[test]
    fn remembered_layout_round_trips_through_json() {
        let snapshot = SessionWindowSnapshot {
            id: WindowSessionId(3),
            left_pane: SessionPaneGroupSnapshot::default(),
            right_pane: SessionPaneGroupSnapshot::default(),
            pane_split_ratio: Some(0.62),
            transfer_drawer_height: Some(220.5),
        };
        let file = SessionFile {
            version: SessionFile::CURRENT_VERSION,
            active_window_index: 0,
            windows: vec![snapshot.clone()],
        };
        let json = serde_json::to_string(&file).expect("serialize the session");
        let back: SessionFile = serde_json::from_str(&json).expect("deserialize the session");
        assert_eq!(back.windows.first(), Some(&snapshot));
    }

    /// A v3 session written without optional layout/sort/hidden fields loads with defaults.
    #[test]
    fn a_session_without_optional_fields_loads_with_defaults() {
        let json = r#"{"version":3,"active_window_index":0,"windows":[{"id":1,"left_pane":{"tabs":[{"kind":"local","title":"Local","path":"/tmp"}]},"right_pane":{"tabs":[]}}]}"#;
        let file: SessionFile = serde_json::from_str(json).expect("minimal v3 session loads");
        let window = file.windows.first().expect("one window");
        assert_eq!(window.pane_split_ratio, None);
        assert_eq!(window.transfer_drawer_height, None);
        assert_eq!(window.left_pane.tabs[0].sort, FileSort::default());
        assert!(!window.left_pane.tabs[0].show_hidden);
    }

    #[test]
    fn session_sanitize_filters_nan_port_zero_bidi_and_clamps_active_indices() {
        let mut session = SessionFile {
            version: SessionFile::CURRENT_VERSION,
            active_window_index: 0,
            windows: vec![SessionWindowSnapshot {
                id: WindowSessionId(1),
                pane_split_ratio: Some(f32::NAN),
                transfer_drawer_height: Some(-100.0),
                left_pane: SessionPaneGroupSnapshot {
                    active_tab_index: 99,
                    tabs: vec![SessionTabSnapshot {
                        kind: SessionTabKind::Local,
                        title: "local\u{202E}dir".into(),
                        profile_id: None,
                        host: String::new(),
                        port: 0,
                        username: String::new(),
                        path: Some("/tmp".into()),
                        sort: FileSort::default(),
                        show_hidden: false,
                    }],
                },
                right_pane: SessionPaneGroupSnapshot {
                    active_tab_index: 5,
                    tabs: vec![SessionTabSnapshot {
                        kind: SessionTabKind::Remote,
                        title: "evil\u{202E}tab".into(),
                        profile_id: None,
                        host: "ex\u{202E}ample.com".into(),
                        port: 0,
                        username: "us\u{200E}er".into(),
                        path: None,
                        sort: FileSort::default(),
                        show_hidden: false,
                    }],
                },
            }],
        };
        session.sanitize();
        let window = &session.windows[0];
        assert_eq!(window.pane_split_ratio, None);
        assert_eq!(window.transfer_drawer_height, None);
        assert_eq!(window.left_pane.active_tab_index, 0);
        assert_eq!(window.left_pane.tabs[0].port, 0);
        assert_eq!(window.left_pane.tabs[0].title, "localdir");
        assert_eq!(window.right_pane.active_tab_index, 0);
        assert_eq!(window.right_pane.tabs[0].port, 22);
        assert_eq!(window.right_pane.tabs[0].title, "eviltab");
        assert_eq!(window.right_pane.tabs[0].host, "example.com");
        assert_eq!(window.right_pane.tabs[0].username, "user");
    }

    #[test]
    fn session_sanitize_strips_bidi_and_control_chars_from_tab_paths() {
        let mut session = SessionFile {
            version: SessionFile::CURRENT_VERSION,
            active_window_index: 0,
            windows: vec![SessionWindowSnapshot {
                id: WindowSessionId(1),
                pane_split_ratio: None,
                transfer_drawer_height: None,
                left_pane: SessionPaneGroupSnapshot {
                    active_tab_index: 0,
                    tabs: vec![
                        SessionTabSnapshot {
                            kind: SessionTabKind::Local,
                            title: "Local".into(),
                            profile_id: None,
                            host: String::new(),
                            port: 0,
                            username: String::new(),
                            path: Some("/Users/alex/pro\u{202E}ject\0\n".into()),
                            sort: FileSort::default(),
                            show_hidden: false,
                        },
                        SessionTabSnapshot {
                            kind: SessionTabKind::Local,
                            title: "OnlyBidi".into(),
                            profile_id: None,
                            host: String::new(),
                            port: 0,
                            username: String::new(),
                            path: Some("\u{202E}\0".into()),
                            sort: FileSort::default(),
                            show_hidden: false,
                        },
                    ],
                },
                right_pane: SessionPaneGroupSnapshot {
                    active_tab_index: 0,
                    tabs: vec![SessionTabSnapshot {
                        kind: SessionTabKind::Remote,
                        title: "Remote".into(),
                        profile_id: None,
                        host: "example.com".into(),
                        port: 22,
                        username: "alex".into(),
                        path: Some("/srv/\u{2066}deploy\u{2069}/current".into()),
                        sort: FileSort::default(),
                        show_hidden: false,
                    }],
                },
            }],
        };

        session.sanitize();

        let window = &session.windows[0];
        assert_eq!(
            window.left_pane.tabs[0].path.as_deref(),
            Some("/Users/alex/project")
        );
        assert_eq!(
            window.left_pane.tabs[1].path, None,
            "path containing only bidi/control characters must sanitize to None"
        );
        assert_eq!(
            window.right_pane.tabs[0].path.as_deref(),
            Some("/srv/deploy/current")
        );
    }
}
