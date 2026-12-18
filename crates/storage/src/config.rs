use macsftp_core::LocalPath;
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::{file_lock::FileLock, write_private_file_atomically};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppearancePreference {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub version: u32,
    pub appearance: AppearancePreference,
    /// When true, delete actions open a confirmation modal first.
    pub confirm_delete: bool,
    /// When true, the local file pane shows dotfiles and macOS `UF_HIDDEN` items.
    pub show_local_hidden_files: bool,
    /// When true, the remote file pane shows dotfiles (`name` starts with `.`).
    pub show_remote_hidden_files: bool,
    /// 远程编辑用的外部编辑器应用名。None = 系统默认关联应用。
    #[serde(default)]
    pub external_editor: Option<String>,
    /// 外部编辑器扩展名/模式关联规则。
    #[serde(default)]
    pub editor_rules: Vec<macsftp_core::EditorRule>,
    /// Metadata carried from the source item by user-initiated transfers.
    /// Remote-edit uploads deliberately ignore this and keep the default: the
    /// edit baseline depends on the uploaded file preserving its mtime.
    #[serde(default)]
    pub metadata_policy: macsftp_core::MetadataPolicy,
    /// Optional upload and download bandwidth caps in KB/s (ADR-0009).
    #[serde(default)]
    pub transfer_bandwidth_limits: macsftp_core::TransferBandwidthLimitConfig,
    /// Glob/name patterns skipped when recursively expanding directories during
    /// user-initiated transfers (trailing `/` matches directories only).
    #[serde(default)]
    pub transfer_exclude_patterns: Vec<String>,
    /// When true, show macOS system notifications for background transfer
    /// completions, failures, and conflict prompts when no window is active.
    #[serde(default)]
    pub transfer_notifications_enabled: bool,
}

impl AppConfig {
    pub const CURRENT_VERSION: u32 = 1;

    pub fn sanitize(&mut self) {
        self.external_editor = self.external_editor.take().and_then(|e| {
            let t = e.trim();
            if t.is_empty() || t.starts_with('-') || t.chars().any(macsftp_core::is_bidi_or_control)
            {
                None
            } else {
                Some(t.to_string())
            }
        });
        self.editor_rules.retain(|rule| {
            let pattern = rule.pattern.trim();
            let app = rule.app_name.trim();
            !pattern.is_empty()
                && !pattern.chars().any(macsftp_core::is_bidi_or_control)
                && !app.is_empty()
                && !app.starts_with('-')
                && !app.chars().any(macsftp_core::is_bidi_or_control)
        });
        self.transfer_bandwidth_limits.sanitize();
        macsftp_core::sanitize_exclude_patterns(&mut self.transfer_exclude_patterns);
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            appearance: AppearancePreference::System,
            confirm_delete: true,
            show_local_hidden_files: false,
            show_remote_hidden_files: false,
            external_editor: None,
            editor_rules: Vec::new(),
            metadata_policy: macsftp_core::MetadataPolicy::default(),
            transfer_bandwidth_limits: macsftp_core::TransferBandwidthLimitConfig::default(),
            transfer_exclude_patterns: Vec::new(),
            transfer_notifications_enabled: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    RecoveryRequired { path: String },
    Io { path: String, message: String },
    Parse { message: String },
    UnsupportedVersion { found: u32, supported: u32 },
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RecoveryRequired { path } => write!(
                formatter,
                "refusing to overwrite unreadable application data at {path}"
            ),
            Self::Io { path, message } => write!(formatter, "could not access {path}: {message}"),
            Self::Parse { message } => write!(formatter, "could not parse config: {message}"),
            Self::UnsupportedVersion { found, supported } => write!(
                formatter,
                "config version {found} is newer than supported version {supported}"
            ),
        }
    }
}

/// Owns the config path and its current in-memory snapshot.
#[derive(Clone)]
pub struct ConfigStore {
    path: LocalPath,
    config: AppConfig,
    initial_error: Option<ConfigError>,
}

impl ConfigStore {
    pub fn open(path: LocalPath) -> Result<Self, ConfigError> {
        let config = Self::load_from_disk(&path)?;
        Ok(Self {
            path,
            config,
            initial_error: None,
        })
    }

    /// Read the config file from disk, treating a missing file as defaults.
    /// Shared by `open` and the locked write transaction so both enforce the
    /// same version guard.
    fn load_from_disk(path: &LocalPath) -> Result<AppConfig, ConfigError> {
        #[derive(Deserialize)]
        struct LegacyHiddenFields {
            show_hidden_files: Option<bool>,
            show_local_hidden_files: Option<bool>,
            show_remote_hidden_files: Option<bool>,
        }

        let mut config = match std::fs::read_to_string(path.as_str()) {
            Ok(contents) => {
                let mut parsed: AppConfig =
                    serde_json::from_str(&contents).map_err(|error| ConfigError::Parse {
                        message: error.to_string(),
                    })?;
                if let Ok(legacy) = serde_json::from_str::<LegacyHiddenFields>(&contents)
                    && let Some(legacy_show) = legacy.show_hidden_files
                {
                    if legacy.show_local_hidden_files.is_none() {
                        parsed.show_local_hidden_files = legacy_show;
                    }
                    if legacy.show_remote_hidden_files.is_none() {
                        parsed.show_remote_hidden_files = legacy_show;
                    }
                }
                parsed
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => AppConfig::default(),
            Err(error) => {
                return Err(ConfigError::Io {
                    path: path.as_str().to_string(),
                    message: error.to_string(),
                });
            }
        };

        if config.version > AppConfig::CURRENT_VERSION {
            return Err(ConfigError::UnsupportedVersion {
                found: config.version,
                supported: AppConfig::CURRENT_VERSION,
            });
        }
        config.sanitize();
        Ok(config)
    }

    /// Fallback used after a read error. It keeps the original path but does
    /// not touch the unreadable file until a recovery action is implemented.
    pub fn with_defaults(path: LocalPath) -> Self {
        Self {
            path,
            config: AppConfig::default(),
            initial_error: None,
        }
    }

    pub fn with_defaults_after_error(path: LocalPath, error: ConfigError) -> Self {
        Self {
            path,
            config: AppConfig::default(),
            initial_error: Some(error),
        }
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub fn initial_error(&self) -> Option<&ConfigError> {
        self.initial_error.as_ref()
    }

    /// Apply one field change through a serialized read-modify-write cycle:
    /// hold the advisory lock, reload what other app instances wrote, apply,
    /// save. On any failure the in-memory snapshot is rolled back so it
    /// never claims a state that did not reach disk.
    fn modify(&mut self, apply: impl FnOnce(&mut AppConfig)) -> Result<(), ConfigError> {
        let previous = self.config.clone();
        let result = self.modify_under_lock(apply);
        match result {
            Ok(()) => {
                self.initial_error = None;
                Ok(())
            }
            Err(error) => {
                self.config = previous;
                Err(error)
            }
        }
    }

    fn modify_under_lock(&mut self, apply: impl FnOnce(&mut AppConfig)) -> Result<(), ConfigError> {
        if self.initial_error.is_some() {
            return Err(ConfigError::RecoveryRequired {
                path: self.path.as_str().to_string(),
            });
        }
        let _lock =
            FileLock::acquire(Path::new(self.path.as_str())).map_err(|error| ConfigError::Io {
                path: self.path.as_str().to_string(),
                message: error.to_string(),
            })?;
        self.config = Self::load_from_disk(&self.path)?;
        apply(&mut self.config);
        self.config.sanitize();
        self.save()
    }

    pub fn set_appearance(&mut self, appearance: AppearancePreference) -> Result<(), ConfigError> {
        self.modify(|config| config.appearance = appearance)
    }

    pub fn set_confirm_delete(&mut self, confirm_delete: bool) -> Result<(), ConfigError> {
        self.modify(|config| config.confirm_delete = confirm_delete)
    }

    pub fn set_show_local_hidden_files(
        &mut self,
        show_local_hidden_files: bool,
    ) -> Result<(), ConfigError> {
        self.modify(|config| config.show_local_hidden_files = show_local_hidden_files)
    }

    pub fn set_show_remote_hidden_files(
        &mut self,
        show_remote_hidden_files: bool,
    ) -> Result<(), ConfigError> {
        self.modify(|config| config.show_remote_hidden_files = show_remote_hidden_files)
    }

    pub fn set_external_editor(&mut self, editor: Option<String>) -> Result<(), ConfigError> {
        self.modify(|config| config.external_editor = editor)
    }

    pub fn set_editor_rules(
        &mut self,
        rules: Vec<macsftp_core::EditorRule>,
    ) -> Result<(), ConfigError> {
        self.modify(|config| config.editor_rules = rules)
    }

    /// Update one metadata field through the same serialized read-modify-write
    /// cycle as every other preference. A whole-policy setter would let two
    /// windows overwrite each other's change from stale snapshots.
    pub fn set_metadata_preserve_mtime(&mut self, preserve_mtime: bool) -> Result<(), ConfigError> {
        self.modify(|config| config.metadata_policy.preserve_mtime = preserve_mtime)
    }

    pub fn set_metadata_preserve_permissions(
        &mut self,
        preserve_permissions: bool,
    ) -> Result<(), ConfigError> {
        self.modify(|config| config.metadata_policy.preserve_permissions = preserve_permissions)
    }

    pub fn set_transfer_bandwidth_limits(
        &mut self,
        mut limits: macsftp_core::TransferBandwidthLimitConfig,
    ) -> Result<(), ConfigError> {
        limits.sanitize();
        self.modify(|config| config.transfer_bandwidth_limits = limits)
    }

    pub fn set_transfer_exclude_patterns(
        &mut self,
        mut patterns: Vec<String>,
    ) -> Result<(), ConfigError> {
        macsftp_core::sanitize_exclude_patterns(&mut patterns);
        self.modify(|config| config.transfer_exclude_patterns = patterns)
    }

    pub fn set_transfer_notifications_enabled(&mut self, enabled: bool) -> Result<(), ConfigError> {
        self.modify(|config| config.transfer_notifications_enabled = enabled)
    }

    fn save(&self) -> Result<(), ConfigError> {
        if self.initial_error.is_some() {
            return Err(ConfigError::RecoveryRequired {
                path: self.path.as_str().to_string(),
            });
        }
        let json =
            serde_json::to_string_pretty(&self.config).map_err(|error| ConfigError::Parse {
                message: error.to_string(),
            })?;
        write_private_file_atomically(std::path::Path::new(self.path.as_str()), json.as_bytes())
            .map_err(|error| ConfigError::Io {
                path: self.path.as_str().to_string(),
                message: error.to_string(),
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use macsftp_core::LocalPath;

    use super::{AppConfig, AppearancePreference, ConfigError, ConfigStore};

    static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn temp_config_path(label: &str) -> LocalPath {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::SeqCst);
        LocalPath::new(format!(
            "{}/macsftp-config-{label}-{}-{sequence}.json",
            std::env::temp_dir().display(),
            std::process::id()
        ))
    }

    fn cleanup(path: &LocalPath) {
        let _result = std::fs::remove_file(path.as_str());
        let _result = std::fs::remove_file(format!("{}.tmp", path.as_str()));
    }

    #[test]
    fn missing_config_uses_defaults_without_creating_a_file() {
        let path = temp_config_path("missing");
        cleanup(&path);

        let store = ConfigStore::open(path.clone()).expect("missing config should use defaults");

        assert_eq!(store.config(), &AppConfig::default());
        assert!(!std::path::Path::new(path.as_str()).exists());
    }

    #[test]
    fn appearance_round_trips_and_unknown_fields_are_ignored() {
        let path = temp_config_path("round-trip");
        std::fs::write(
            path.as_str(),
            r#"{"version":1,"appearance":"light","future_setting":true}"#,
        )
        .expect("fixture config should be writable");

        let mut store = ConfigStore::open(path.clone()).expect("config should parse");
        assert_eq!(store.config().appearance, AppearancePreference::Light);
        store
            .set_appearance(AppearancePreference::Dark)
            .expect("config should save atomically");

        let restored = ConfigStore::open(path.clone()).expect("saved config should reload");
        assert_eq!(restored.config().appearance, AppearancePreference::Dark);
        cleanup(&path);
    }

    #[test]
    fn concurrent_instances_do_not_silently_lose_config_toggles() {
        let path = temp_config_path("concurrent");
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
        cleanup(&path);
        std::fs::write(
            path.as_str(),
            r#"{"version":1,"appearance":"system","confirm_delete":true,"show_local_hidden_files":false,"show_remote_hidden_files":false}"#,
        )
        .expect("seed config");

        // Both instances open before either writes: their snapshots predate
        // each other's change.
        let mut first = ConfigStore::open(path.clone()).expect("first instance");
        let mut second = ConfigStore::open(path.clone()).expect("second instance");

        first
            .set_appearance(AppearancePreference::Dark)
            .expect("first instance saves appearance");
        second
            .set_show_local_hidden_files(true)
            .expect("second instance saves local hidden files");

        let final_config = ConfigStore::open(path.clone())
            .expect("reload after both writes")
            .config()
            .clone();
        assert_eq!(
            final_config.appearance,
            AppearancePreference::Dark,
            "second writer must not erase the first writer's change"
        );
        assert!(final_config.show_local_hidden_files);
        assert!(!final_config.show_remote_hidden_files);
        cleanup(&path);
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
    }

    #[test]
    fn confirm_delete_defaults_true_and_round_trips() {
        let path = temp_config_path("confirm-delete");
        cleanup(&path);

        let store = ConfigStore::open(path.clone()).expect("defaults");
        assert!(store.config().confirm_delete);

        // Missing field on disk still defaults to true.
        std::fs::write(path.as_str(), r#"{"version":1,"appearance":"system"}"#)
            .expect("write partial config");
        let mut store = ConfigStore::open(path.clone()).expect("parse partial");
        assert!(store.config().confirm_delete);
        store
            .set_confirm_delete(false)
            .expect("persist confirm_delete");

        let restored = ConfigStore::open(path.clone()).expect("reload");
        assert!(!restored.config().confirm_delete);
        cleanup(&path);
    }

    #[test]
    fn show_hidden_files_defaults_false_and_round_trips_independently() {
        let path = temp_config_path("hidden");
        cleanup(&path);

        let store = ConfigStore::open(path.clone()).expect("defaults");
        assert!(!store.config().show_local_hidden_files);
        assert!(!store.config().show_remote_hidden_files);

        // Missing fields on disk still default to false.
        std::fs::write(path.as_str(), r#"{"version":1,"appearance":"system"}"#)
            .expect("write partial config");
        let mut store = ConfigStore::open(path.clone()).expect("parse partial");
        assert!(!store.config().show_local_hidden_files);
        assert!(!store.config().show_remote_hidden_files);

        store
            .set_show_local_hidden_files(true)
            .expect("persist show_local_hidden_files");
        let restored = ConfigStore::open(path.clone()).expect("reload");
        assert!(restored.config().show_local_hidden_files);
        assert!(!restored.config().show_remote_hidden_files);

        store
            .set_show_remote_hidden_files(true)
            .expect("persist show_remote_hidden_files");
        let restored = ConfigStore::open(path.clone()).expect("reload");
        assert!(restored.config().show_local_hidden_files);
        assert!(restored.config().show_remote_hidden_files);
        cleanup(&path);
    }

    #[test]
    fn legacy_show_hidden_files_migrates_to_both_panes() {
        let path = temp_config_path("legacy-hidden");
        cleanup(&path);

        std::fs::write(
            path.as_str(),
            r#"{"version":1,"appearance":"system","show_hidden_files":true}"#,
        )
        .expect("write legacy config");
        let store = ConfigStore::open(path.clone()).expect("parse legacy config");
        assert!(store.config().show_local_hidden_files);
        assert!(store.config().show_remote_hidden_files);

        // Explicit per-pane values take precedence over legacy key.
        std::fs::write(
            path.as_str(),
            r#"{"version":1,"show_hidden_files":true,"show_local_hidden_files":false,"show_remote_hidden_files":true}"#,
        )
        .expect("write mixed config");
        let store = ConfigStore::open(path.clone()).expect("parse mixed config");
        assert!(!store.config().show_local_hidden_files);
        assert!(store.config().show_remote_hidden_files);
        cleanup(&path);
    }

    #[test]
    fn malformed_and_future_configs_are_not_silently_accepted() {
        let malformed_path = temp_config_path("malformed");
        std::fs::write(malformed_path.as_str(), "{").expect("malformed fixture should be writable");
        assert!(matches!(
            ConfigStore::open(malformed_path.clone()),
            Err(ConfigError::Parse { .. })
        ));

        let future_path = temp_config_path("future");
        std::fs::write(
            future_path.as_str(),
            r#"{"version":2,"appearance":"system"}"#,
        )
        .expect("future-version fixture should be writable");
        assert_eq!(
            ConfigStore::open(future_path.clone()).err(),
            Some(ConfigError::UnsupportedVersion {
                found: 2,
                supported: 1,
            })
        );

        cleanup(&malformed_path);
        cleanup(&future_path);
    }

    #[test]
    fn fallback_after_parse_error_blocks_writes_and_preserves_config() {
        let path = temp_config_path("corrupt-write-block");
        cleanup(&path);
        std::fs::write(path.as_str(), "{not json").expect("write corrupt config fixture");
        let error = ConfigStore::open(path.clone())
            .err()
            .expect("corrupt config must fail");
        let mut store = ConfigStore::with_defaults_after_error(path.clone(), error);

        assert!(matches!(
            store.set_show_local_hidden_files(true),
            Err(ConfigError::RecoveryRequired { .. })
        ));
        assert!(!store.config().show_local_hidden_files);
        assert_eq!(
            std::fs::read_to_string(path.as_str()).expect("read preserved corrupt config"),
            "{not json"
        );
        cleanup(&path);
    }

    #[test]
    fn external_editor_defaults_none_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("macsftp-editor-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create editor config dir");
        let path = LocalPath::new(dir.join("config.json").to_string_lossy().to_string());
        let mut store = ConfigStore::with_defaults(path.clone());
        assert_eq!(store.config().external_editor, None);
        store
            .set_external_editor(Some("Visual Studio Code".to_string()))
            .expect("persist editor");
        let restored = ConfigStore::open(path).expect("reopen");
        assert_eq!(
            restored.config().external_editor.as_deref(),
            Some("Visual Studio Code")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn editor_rules_defaults_empty_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("macsftp-rules-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create rules config dir");
        let path = LocalPath::new(dir.join("config.json").to_string_lossy().to_string());
        let mut store = ConfigStore::with_defaults(path.clone());
        assert!(store.config().editor_rules.is_empty());

        let rules = vec![
            macsftp_core::EditorRule::new("*.py", "PyCharm"),
            macsftp_core::EditorRule::new("*.md", "Typora"),
        ];
        store
            .set_editor_rules(rules.clone())
            .expect("persist rules");
        let restored = ConfigStore::open(path).expect("reopen");
        assert_eq!(restored.config().editor_rules, rules);

        // Verify JSON serialization format
        let json = serde_json::to_string(&restored.config()).expect("serialize");
        assert!(json.contains("editor_rules"));
        assert!(json.contains("*.py"));
        assert!(json.contains("PyCharm"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn metadata_policy_defaults_true_and_round_trips() {
        let path = temp_config_path("metadata-policy");
        cleanup(&path);

        let store = ConfigStore::open(path.clone()).expect("defaults");
        assert_eq!(
            store.config().metadata_policy,
            macsftp_core::MetadataPolicy::default()
        );
        assert!(store.config().metadata_policy.preserve_mtime);
        assert!(store.config().metadata_policy.preserve_permissions);

        // A config written before this field existed loads with the defaults.
        std::fs::write(
            path.as_str(),
            r#"{"version":1,"appearance":"system","confirm_delete":true}"#,
        )
        .expect("write legacy config");
        let mut store = ConfigStore::open(path.clone()).expect("parse legacy config");
        assert_eq!(
            store.config().metadata_policy,
            macsftp_core::MetadataPolicy::default()
        );

        store
            .set_metadata_preserve_permissions(false)
            .expect("persist metadata permissions");

        let restored = ConfigStore::open(path.clone()).expect("reload");
        assert!(!restored.config().metadata_policy.preserve_permissions);
        assert!(
            restored.config().metadata_policy.preserve_mtime,
            "changing one metadata field must leave the other unchanged"
        );
        assert_eq!(
            restored.config().version,
            AppConfig::CURRENT_VERSION,
            "adding a serde-default field must not require a version bump"
        );
        let json = serde_json::to_string(&restored.config()).expect("serialize");
        assert!(json.contains("metadata_policy"));
        assert!(json.contains("preserve_permissions"));
        cleanup(&path);
    }

    #[test]
    fn concurrent_metadata_field_updates_do_not_overwrite_each_other() {
        let path = temp_config_path("metadata-concurrent");
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
        cleanup(&path);

        // Both instances open before either writes, so each starts from the
        // same snapshot; field-level setters must still preserve both changes.
        let mut first = ConfigStore::open(path.clone()).expect("first instance");
        let mut second = ConfigStore::open(path.clone()).expect("second instance");
        first
            .set_metadata_preserve_mtime(false)
            .expect("first instance saves mtime");
        second
            .set_metadata_preserve_permissions(false)
            .expect("second instance saves permissions");

        let final_config = ConfigStore::open(path.clone())
            .expect("reload after both writes")
            .config()
            .clone();
        assert!(!final_config.metadata_policy.preserve_mtime);
        assert!(!final_config.metadata_policy.preserve_permissions);
        cleanup(&path);
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
    }

    #[test]
    fn transfer_bandwidth_limits_round_trip_and_normalize_zero() {
        let path = temp_config_path("bandwidth-limits");
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
        cleanup(&path);

        let mut store = ConfigStore::open(path.clone()).expect("open default config");
        assert_eq!(
            store.config().transfer_bandwidth_limits,
            macsftp_core::TransferBandwidthLimitConfig::default()
        );
        store
            .set_transfer_bandwidth_limits(macsftp_core::TransferBandwidthLimitConfig {
                upload_kbps: Some(2048),
                download_kbps: Some(0),
            })
            .expect("save bandwidth limits");

        let reloaded = ConfigStore::open(path.clone()).expect("reload bandwidth limits");
        assert_eq!(
            reloaded.config().transfer_bandwidth_limits.upload_kbps,
            Some(2048)
        );
        assert_eq!(
            reloaded.config().transfer_bandwidth_limits.download_kbps,
            None,
            "Some(0) must normalize to None"
        );
        cleanup(&path);
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
    }

    #[test]
    fn transfer_exclude_patterns_round_trip_and_sanitize() {
        let path = temp_config_path("exclude-patterns");
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
        cleanup(&path);

        let mut store = ConfigStore::open(path.clone()).expect("open default config");
        assert!(store.config().transfer_exclude_patterns.is_empty());

        store
            .set_transfer_exclude_patterns(vec![
                " .DS_Store ".to_string(),
                ".ds_store".to_string(),
                "node_modules//".to_string(),
                "bad/nested".to_string(),
                "*.log".to_string(),
            ])
            .expect("save exclude patterns");

        let reloaded = ConfigStore::open(path.clone()).expect("reload exclude patterns");
        assert_eq!(
            reloaded.config().transfer_exclude_patterns,
            vec![".DS_Store", "node_modules/", "*.log"]
        );
        cleanup(&path);
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
    }

    #[test]
    fn transfer_notifications_enabled_defaults_true_and_round_trips() {
        let path = temp_config_path("transfer-notifications");
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
        cleanup(&path);

        let mut store = ConfigStore::open(path.clone()).expect("open default config");
        assert!(store.config().transfer_notifications_enabled);

        store
            .set_transfer_notifications_enabled(false)
            .expect("disable notifications");
        let reloaded = ConfigStore::open(path.clone()).expect("reload disabled config");
        assert!(!reloaded.config().transfer_notifications_enabled);

        cleanup(&path);
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
    }
}
