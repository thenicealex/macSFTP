use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use macsftp_core::is_bidi_or_control;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenWithApp {
    pub display_name: String,
    pub app_path: PathBuf,
    pub bundle_id: Option<String>,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpenWithApplications {
    pub default_app: Option<OpenWithApp>,
    pub other_apps: Vec<OpenWithApp>,
}

#[derive(Debug)]
pub enum OpenWithError {
    InvalidPath(String),
    LaunchFailed(std::io::Error),
}

impl fmt::Display for OpenWithError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(reason) => write!(f, "invalid path: {reason}"),
            Self::LaunchFailed(error) => write!(f, "failed to launch application: {error}"),
        }
    }
}

impl std::error::Error for OpenWithError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidPath(_) => None,
            Self::LaunchFailed(error) => Some(error),
        }
    }
}

#[derive(Debug, Clone)]
struct RawAppCandidate {
    display_name: String,
    app_path: PathBuf,
    bundle_id: Option<String>,
    short_version: Option<String>,
}

fn validate_path<'a>(path: &'a Path, label: &str) -> Result<&'a str, OpenWithError> {
    if path.as_os_str().is_empty() {
        return Err(OpenWithError::InvalidPath(format!("{label} is empty")));
    }
    let Some(path_str) = path.to_str() else {
        return Err(OpenWithError::InvalidPath(format!(
            "{label} is not valid UTF-8"
        )));
    };
    if path_str.trim().is_empty() {
        return Err(OpenWithError::InvalidPath(format!("{label} is blank")));
    }
    if path_str.contains('\0') || path_str.chars().any(is_bidi_or_control) {
        return Err(OpenWithError::InvalidPath(format!(
            "{label} contains forbidden control characters"
        )));
    }
    Ok(path_str)
}

fn validate_app_path(app_path: &Path) -> Result<&str, OpenWithError> {
    let app_str = validate_path(app_path, "application path")?;
    if app_str.starts_with('-') {
        return Err(OpenWithError::InvalidPath(
            "application path must not start with '-'".to_string(),
        ));
    }
    Ok(app_str)
}

fn normalize_app_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let raw = path.to_string_lossy();
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        PathBuf::from("/")
    } else {
        PathBuf::from(trimmed)
    }
}

fn strip_app_extension(name: &str) -> String {
    let prefix_len = name.len().saturating_sub(4);
    if prefix_len > 0
        && let Some(suffix) = name.get(prefix_len..)
        && suffix.eq_ignore_ascii_case(".app")
        && let Some(prefix) = name.get(..prefix_len)
    {
        return prefix.to_string();
    }
    name.to_string()
}

fn fallback_display_name(app_path: &Path) -> String {
    if let Some(stem) = app_path.file_stem().and_then(|s| s.to_str())
        && !stem.is_empty()
    {
        return stem.to_string();
    }
    app_path.to_string_lossy().into_owned()
}

fn organize_applications(
    default_candidate: Option<RawAppCandidate>,
    candidates: Vec<RawAppCandidate>,
) -> OpenWithApplications {
    let mut seen_paths = HashSet::new();

    let default_entry = default_candidate.and_then(|candidate| {
        if candidate.app_path.as_os_str().is_empty() {
            return None;
        }
        let normalized = normalize_app_path(&candidate.app_path);
        seen_paths.insert(normalized);
        Some(candidate)
    });

    let mut other_entries = Vec::new();
    for candidate in candidates {
        if candidate.app_path.as_os_str().is_empty() {
            continue;
        }
        let normalized = normalize_app_path(&candidate.app_path);
        if seen_paths.insert(normalized) {
            other_entries.push(candidate);
        }
    }

    let mut name_counts: HashMap<String, usize> = HashMap::new();
    if let Some(entry) = &default_entry {
        *name_counts
            .entry(entry.display_name.to_lowercase())
            .or_insert(0) += 1;
    }
    for entry in &other_entries {
        *name_counts
            .entry(entry.display_name.to_lowercase())
            .or_insert(0) += 1;
    }

    let format_name = |entry: &RawAppCandidate| -> String {
        let count = name_counts
            .get(&entry.display_name.to_lowercase())
            .copied()
            .unwrap_or(0);
        if count > 1
            && let Some(version) = entry
                .short_version
                .as_deref()
                .map(str::trim)
                .filter(|version| !version.is_empty())
        {
            return format!("{} ({version})", entry.display_name);
        }
        entry.display_name.clone()
    };

    let default_app = default_entry.map(|entry| OpenWithApp {
        display_name: format_name(&entry),
        app_path: entry.app_path,
        bundle_id: entry.bundle_id,
        is_default: true,
    });

    let mut other_apps: Vec<OpenWithApp> = other_entries
        .into_iter()
        .map(|entry| OpenWithApp {
            display_name: format_name(&entry),
            app_path: entry.app_path,
            bundle_id: entry.bundle_id,
            is_default: false,
        })
        .collect();

    other_apps.sort_by(|left, right| {
        left.display_name
            .to_lowercase()
            .cmp(&right.display_name.to_lowercase())
            .then_with(|| left.display_name.cmp(&right.display_name))
            .then_with(|| left.app_path.cmp(&right.app_path))
    });

    OpenWithApplications {
        default_app,
        other_apps,
    }
}

/// Discover the default and alternative macOS applications that can open `path`.
#[cfg(target_os = "macos")]
pub fn list_applications_for_path(path: &Path) -> Result<OpenWithApplications, OpenWithError> {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSBundle, NSFileManager, NSString, NSURL};

    let path_str = validate_path(path, "file path")?;
    let file_url = NSURL::fileURLWithPath(&NSString::from_str(path_str));
    let workspace = NSWorkspace::sharedWorkspace();
    let file_manager = NSFileManager::defaultManager();
    let version_key = NSString::from_str("CFBundleShortVersionString");

    let inspect_url = |app_url: &NSURL| -> Option<RawAppCandidate> {
        if !app_url.isFileURL() {
            return None;
        }
        let path_ns = app_url.path()?;
        let app_path_str = path_ns.to_string();
        if app_path_str.is_empty() {
            return None;
        }
        let app_path = PathBuf::from(&app_path_str);
        if !app_path.exists() {
            return None;
        }

        let raw_name = file_manager.displayNameAtPath(&path_ns).to_string();
        let trimmed_name = strip_app_extension(raw_name.trim());
        let display_name = if trimmed_name.is_empty() {
            fallback_display_name(&app_path)
        } else {
            trimmed_name
        };

        let (bundle_id, short_version) = match NSBundle::bundleWithURL(app_url) {
            Some(bundle) => {
                let bundle_id = bundle
                    .bundleIdentifier()
                    .map(|id| id.to_string())
                    .filter(|id| !id.is_empty());
                let short_version = bundle
                    .objectForInfoDictionaryKey(&version_key)
                    .and_then(|value| value.downcast::<NSString>().ok())
                    .map(|value| value.to_string())
                    .filter(|value| !value.trim().is_empty());
                (bundle_id, short_version)
            }
            None => (None, None),
        };

        Some(RawAppCandidate {
            display_name,
            app_path,
            bundle_id,
            short_version,
        })
    };

    let default_candidate = workspace
        .URLForApplicationToOpenURL(&file_url)
        .and_then(|url| inspect_url(&url));

    let all_urls = workspace.URLsForApplicationsToOpenURL(&file_url);
    let count = all_urls.count();
    let mut candidates = Vec::with_capacity(count);
    for index in 0..count {
        let app_url = all_urls.objectAtIndex(index);
        if let Some(candidate) = inspect_url(&app_url) {
            candidates.push(candidate);
        }
    }

    Ok(organize_applications(default_candidate, candidates))
}

#[cfg(not(target_os = "macos"))]
pub fn list_applications_for_path(path: &Path) -> Result<OpenWithApplications, OpenWithError> {
    let _path_str = validate_path(path, "file path")?;
    Ok(OpenWithApplications::default())
}

/// Build the `/usr/bin/open` command that opens `file_path` with `app_path`.
///
/// Extracted so argument ordering (including `--` before `file_path`) can be
/// unit-tested without launching an external application.
fn build_open_with_command(
    file_path: &Path,
    app_path: &Path,
) -> Result<std::process::Command, OpenWithError> {
    let _file_str = validate_path(file_path, "file path")?;
    let _app_str = validate_app_path(app_path)?;
    let mut command = std::process::Command::new("/usr/bin/open");
    command.arg("-a").arg(app_path).arg("--").arg(file_path);
    Ok(command)
}

fn launch_and_reap(mut command: std::process::Command) -> std::io::Result<()> {
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("macsftp-open-with-reaper".into())
        .spawn(move || {
            let result = command.spawn().and_then(|mut child| child.wait());
            if let Err(error) = result_tx.send(result) {
                tracing::warn!(%error, "Open With result receiver was dropped");
            }
        })?;
    match result_rx.recv() {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(std::io::Error::other(format!(
            "/usr/bin/open exited with {status}"
        ))),
        Ok(Err(error)) => Err(error),
        Err(error) => Err(std::io::Error::other(format!(
            "Open With reaper stopped: {error}"
        ))),
    }
}

/// Launch `app_path` to open `file_path` without blocking the caller.
#[cfg(target_os = "macos")]
pub fn open_with_application(file_path: &Path, app_path: &Path) -> Result<(), OpenWithError> {
    let command = build_open_with_command(file_path, app_path)?;
    launch_and_reap(command).map_err(OpenWithError::LaunchFailed)
}

#[cfg(not(target_os = "macos"))]
pub fn open_with_application(file_path: &Path, app_path: &Path) -> Result<(), OpenWithError> {
    let _command = build_open_with_command(file_path, app_path)?;
    Err(OpenWithError::LaunchFailed(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "open with application requires macOS",
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn raw_app(
        display_name: &str,
        app_path: &str,
        bundle_id: Option<&str>,
        short_version: Option<&str>,
    ) -> RawAppCandidate {
        RawAppCandidate {
            display_name: display_name.to_string(),
            app_path: PathBuf::from(app_path),
            bundle_id: bundle_id.map(str::to_string),
            short_version: short_version.map(str::to_string),
        }
    }

    #[test]
    fn organize_applications_deduplicates_excludes_default_and_sorts_case_insensitively() {
        let default_app = raw_app(
            "TextEdit",
            "/System/Applications/TextEdit.app",
            Some("com.apple.TextEdit"),
            Some("1.19"),
        );
        let candidates = vec![
            raw_app("zed", "/Applications/Zed.app", Some("dev.zed.Zed"), None),
            // Duplicate of default app with trailing slash.
            raw_app(
                "TextEdit",
                "/System/Applications/TextEdit.app/",
                Some("com.apple.TextEdit"),
                Some("1.19"),
            ),
            raw_app(
                "BBEdit",
                "/Applications/BBEdit.app",
                Some("com.barebones.bbedit"),
                None,
            ),
            // Duplicate candidate path.
            raw_app(
                "BBEdit",
                "/Applications/BBEdit.app/",
                Some("com.barebones.bbedit"),
                None,
            ),
            raw_app(
                "alpha",
                "/Applications/Alpha.app",
                Some("com.example.alpha"),
                None,
            ),
            // Empty path must be ignored.
            raw_app("Broken", "", None, None),
        ];

        let organized = organize_applications(Some(default_app), candidates);

        let default = organized
            .default_app
            .expect("default app must be preserved");
        assert_eq!(default.display_name, "TextEdit");
        assert!(default.is_default);

        let names: Vec<&str> = organized
            .other_apps
            .iter()
            .map(|app| app.display_name.as_str())
            .collect();
        assert_eq!(names, vec!["alpha", "BBEdit", "zed"]);
        assert!(organized.other_apps.iter().all(|app| !app.is_default));
    }

    #[test]
    fn organize_applications_disambiguates_duplicate_display_names_with_version() {
        let default_app = raw_app(
            "Xcode",
            "/Applications/Xcode.app",
            Some("com.apple.dt.Xcode"),
            Some("16.0"),
        );
        let candidates = vec![raw_app(
            "Xcode",
            "/Applications/Xcode-beta.app",
            Some("com.apple.dt.Xcode"),
            Some("16.2"),
        )];

        let organized = organize_applications(Some(default_app), candidates);

        let default = organized
            .default_app
            .expect("default app must be present when disambiguated");
        assert_eq!(default.display_name, "Xcode (16.0)");
        assert_eq!(organized.other_apps.len(), 1);
        assert_eq!(organized.other_apps[0].display_name, "Xcode (16.2)");
    }

    #[test]
    fn build_open_with_command_protects_dash_prefixed_filenames_with_double_dash() {
        let cmd = build_open_with_command(
            Path::new("-leading-dash.txt"),
            Path::new("/System/Applications/TextEdit.app"),
        )
        .expect("dash-prefixed file path must be accepted safely");

        assert_eq!(cmd.get_program(), OsStr::new("/usr/bin/open"));
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                OsStr::new("-a"),
                OsStr::new("/System/Applications/TextEdit.app"),
                OsStr::new("--"),
                OsStr::new("-leading-dash.txt"),
            ]
        );
    }

    #[test]
    fn path_validation_rejects_empty_control_chars_and_dash_prefixed_app() {
        assert!(matches!(
            list_applications_for_path(Path::new("")),
            Err(OpenWithError::InvalidPath(_))
        ));
        assert!(matches!(
            list_applications_for_path(Path::new("   ")),
            Err(OpenWithError::InvalidPath(_))
        ));
        assert!(matches!(
            list_applications_for_path(Path::new("/tmp/bad\0file.txt")),
            Err(OpenWithError::InvalidPath(_))
        ));
        assert!(matches!(
            list_applications_for_path(Path::new("/tmp/bad\nfile.txt")),
            Err(OpenWithError::InvalidPath(_))
        ));
        assert!(matches!(
            build_open_with_command(Path::new("/tmp/a.txt"), Path::new("")),
            Err(OpenWithError::InvalidPath(_))
        ));
        assert!(matches!(
            build_open_with_command(Path::new("/tmp/a.txt"), Path::new("-evil")),
            Err(OpenWithError::InvalidPath(_))
        ));
        assert!(matches!(
            build_open_with_command(
                Path::new("/tmp/a\u{202E}txt"),
                Path::new("/Applications/A.app")
            ),
            Err(OpenWithError::InvalidPath(_))
        ));
    }

    #[test]
    fn launch_and_reap_returns_nonzero_exit_status() {
        let command = std::process::Command::new("/usr/bin/false");
        let error =
            super::launch_and_reap(command).expect_err("nonzero process exit must be reported");
        assert!(error.to_string().contains("exited with"));
    }

    #[test]
    fn strip_app_extension_handles_multibyte_utf8_and_edge_cases() {
        assert_eq!(strip_app_extension("文本编辑"), "文本编辑");
        assert_eq!(strip_app_extension("备忘录"), "备忘录");
        assert_eq!(strip_app_extension("微信"), "微信");
        assert_eq!(strip_app_extension("微信.app"), "微信");
        assert_eq!(strip_app_extension("App.APP"), "App");
        assert_eq!(strip_app_extension(".app"), ".app");
        assert_eq!(strip_app_extension("a"), "a");
        assert_eq!(strip_app_extension(""), "");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_discovers_applications_for_real_txt_file() {
        let unique = TEST_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = std::env::temp_dir().join(format!(
            "macsftp-open-with-test-{}-{unique}.txt",
            std::process::id()
        ));
        std::fs::write(&temp_path, "hello macSFTP open with")
            .expect("temp txt file must be created");

        let result = list_applications_for_path(&temp_path);
        if let Err(error) = std::fs::remove_file(&temp_path) {
            panic!("failed to clean up temp test file: {error}");
        }

        let apps = result.expect("application discovery for .txt must succeed on macOS");
        assert!(
            apps.default_app.is_some() || !apps.other_apps.is_empty(),
            "macOS must report at least one handler for .txt files"
        );
        if let Some(default_app) = &apps.default_app {
            assert!(default_app.is_default);
            assert!(!default_app.display_name.is_empty());
            assert!(default_app.app_path.exists());
            let default_canonical = normalize_app_path(&default_app.app_path);
            assert!(
                apps.other_apps
                    .iter()
                    .all(|other| normalize_app_path(&other.app_path) != default_canonical),
                "default application must not be duplicated in other_apps"
            );
        }
    }
}
