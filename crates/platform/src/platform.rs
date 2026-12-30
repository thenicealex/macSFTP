mod diagnostics;
mod local_dir_watcher;
mod open_with;
mod ssh_config;
mod tailscale;

pub use diagnostics::{prune_log_files, write_crash_marker};
pub use local_dir_watcher::{LocalDirWatcher, LocalDirWatcherError};
pub use open_with::{
    OpenWithApp, OpenWithApplications, OpenWithError, list_applications_for_path,
    open_with_application,
};
pub use ssh_config::{load_default_ssh_config, load_ssh_config_for_home, parse_ssh_config_reader};
pub use tailscale::{load_tailnet_hosts, load_tailscale_nodes, parse_tailscale_status};

use macsftp_core::{FileKind, LocalEntry, LocalPath, Timestamp, is_bidi_or_control};

use notify::Watcher;
#[cfg(target_os = "macos")]
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// macOS `UF_HIDDEN` BSD file flag (`<sys/stat.h>`). Items with this flag
/// (such as `~/Library`) are hidden in Finder even without a leading dot.
#[cfg(target_os = "macos")]
const UF_HIDDEN: u32 = 0x0000_8000;

#[cfg(target_os = "macos")]
fn metadata_is_hidden(metadata: &std::fs::Metadata) -> bool {
    metadata.st_flags() & UF_HIDDEN != 0
}

#[cfg(not(target_os = "macos"))]
fn metadata_is_hidden(_metadata: &std::fs::Metadata) -> bool {
    false
}

/// Deep link to the macOS Local Network privacy pane. GPUI owns URL opening;
/// this crate owns the platform-specific destination.
pub const MACOS_LOCAL_NETWORK_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_LocalNetwork";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_file: LocalPath,
    pub profiles_file: LocalPath,
    pub known_hosts_file: LocalPath,
    /// Legacy file produced before transfer history became process-only.
    /// Startup removes it instead of loading a cross-launch catalog.
    pub legacy_transfer_history_file: LocalPath,
    pub residual_temp_file: LocalPath,
    pub session_file: LocalPath,
    pub recents_file: LocalPath,
    pub log_file: LocalPath,
    pub crash_marker_file: LocalPath,
    pub edits_dir: LocalPath,
    pub comparisons_dir: LocalPath,
    pub previews_dir: LocalPath,
}

impl AppPaths {
    pub fn from_home_dir(home_dir: impl AsRef<str>) -> Self {
        let home_dir = trim_trailing_slashes(home_dir.as_ref());
        let app_support_dir = format!("{home_dir}/Library/Application Support/macSFTP");
        let log_dir = format!("{home_dir}/Library/Logs/macSFTP");

        Self {
            config_file: LocalPath::new(format!("{app_support_dir}/config.json")),
            profiles_file: LocalPath::new(format!("{app_support_dir}/profiles.json")),
            known_hosts_file: LocalPath::new(format!("{app_support_dir}/known_hosts")),
            legacy_transfer_history_file: LocalPath::new(format!(
                "{app_support_dir}/transfer_history.json"
            )),
            residual_temp_file: LocalPath::new(format!("{app_support_dir}/residual_temp.json")),
            session_file: LocalPath::new(format!("{app_support_dir}/session.json")),
            recents_file: LocalPath::new(format!("{app_support_dir}/recents.json")),
            log_file: LocalPath::new(format!("{log_dir}/macsftp.log")),
            crash_marker_file: LocalPath::new(format!("{log_dir}/last-crash.txt")),
            edits_dir: LocalPath::new(format!("{app_support_dir}/edits")),
            comparisons_dir: LocalPath::new(format!("{app_support_dir}/comparisons")),
            previews_dir: LocalPath::new(format!("{app_support_dir}/previews")),
        }
    }

    /// Create the app support and log directories so writes (known_hosts,
    /// profiles, residual temp records, logs) succeed on first launch.
    pub fn ensure_directories(&self) -> std::io::Result<()> {
        for file in [
            &self.config_file,
            &self.profiles_file,
            &self.known_hosts_file,
            &self.residual_temp_file,
            &self.session_file,
            &self.recents_file,
            &self.log_file,
            &self.crash_marker_file,
        ] {
            if let Some(parent) = std::path::Path::new(file.as_str()).parent() {
                std::fs::create_dir_all(parent)?;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntryDraft {
    pub name: String,
    pub path: LocalPath,
    pub kind: FileKind,
    pub size: Option<u64>,
    pub permissions: Option<u32>,
    pub modified_at: Option<Timestamp>,
    pub link_target: Option<LocalPath>,
    pub is_hidden: bool,
}

impl LocalEntryDraft {
    pub fn into_entry(self) -> LocalEntry {
        LocalEntry {
            name: self.name,
            path: self.path,
            kind: self.kind,
            size: self.size,
            permissions: self.permissions,
            modified_at: self.modified_at,
            link_target: self.link_target,
            is_hidden: self.is_hidden,
        }
    }
}

/// Read the real local filesystem directory at `path` and return its
/// entries as `LocalEntry`s. Directories, regular files, and symlinks are
/// classified via `DirEntry::file_type` (which does not follow symlinks, so
/// a symlink's own kind is preserved). `DirEntry::metadata` also does not
/// follow the link, so a link reports its own size/permissions; broken
/// symlinks still appear with kind `Symlink` and their own attributes.
///
/// A link pointing at a directory is only followed when the user opens it
/// (see `Workspace::open_local_symlink`), so a listing never pays for a
/// per-entry stat.
///
/// On a directory that cannot be opened (missing, not a directory, or
/// permission denied) the `std::io::Error` from `read_dir` is returned so
/// the caller can surface it. Individual unreadable entries are *not* fatal:
/// they are surfaced with `FileKind::Unknown` and best-effort attributes so
/// the listing stays complete.
pub fn read_local_directory(path: &LocalPath) -> std::io::Result<Vec<LocalEntry>> {
    let mut entries: Vec<LocalEntry> = Vec::new();
    for entry in std::fs::read_dir(path.as_str())? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                // A single unreadable entry should not sink the whole listing.
                tracing::warn!(error = %error, "skipping unreadable local entry in {}", path.as_str());
                continue;
            }
        };

        let name = entry.file_name().to_string_lossy().into_owned();
        let full_path = LocalPath::new(entry.path().to_string_lossy().into_owned());

        let is_dotfile = name.starts_with('.');
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => {
                entries.push(
                    LocalEntryDraft {
                        name,
                        path: full_path,
                        kind: FileKind::Unknown,
                        size: None,
                        permissions: None,
                        modified_at: None,
                        link_target: None,
                        is_hidden: is_dotfile,
                    }
                    .into_entry(),
                );
                continue;
            }
        };

        let kind = if file_type.is_dir() {
            FileKind::Directory
        } else if file_type.is_symlink() {
            FileKind::Symlink
        } else if file_type.is_file() {
            FileKind::File
        } else {
            FileKind::Other
        };

        // `DirEntry::metadata` does not follow the link either, so a symlink
        // reports its own target-string size instead of the target's size.
        // The explicit `is_file` guard keeps the size column silent for a
        // link, since the link itself is not a transferable regular file.
        let (size, permissions, modified_at, is_hidden) = match entry.metadata() {
            Ok(metadata) => (
                if metadata.is_file() {
                    Some(metadata.len())
                } else {
                    None
                },
                Some(metadata.permissions().mode()),
                metadata.modified().ok().map(Timestamp::from_system_time),
                is_dotfile || metadata_is_hidden(&metadata),
            ),
            Err(_) => (None, None, None, is_dotfile),
        };

        let link_target = if file_type.is_symlink() {
            std::fs::read_link(entry.path())
                .ok()
                .map(|target| LocalPath::new(target.to_string_lossy().into_owned()))
        } else {
            None
        };

        entries.push(
            LocalEntryDraft {
                name,
                path: full_path,
                kind,
                size,
                permissions,
                modified_at,
                link_target,
                is_hidden,
            }
            .into_entry(),
        );
    }
    Ok(entries)
}

/// Parameters for a bounded, cancellable local recursive directory search.
#[derive(Debug, Clone)]
pub struct LocalDirectorySearchOptions {
    pub root: LocalPath,
    pub pattern: String,
    pub case_sensitive: bool,
    pub include_hidden: bool,
    pub max_depth: usize,
    pub max_results: usize,
    pub max_dirs: usize,
}

/// Summary returned when [`search_local_directory`] finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalDirectorySearchSummary {
    pub hits: Vec<macsftp_core::LocalSearchHit>,
    pub scanned_dirs: usize,
    pub skipped_dirs: usize,
    pub truncated: bool,
    pub cancelled: bool,
}

/// Recursively search a local directory using iterative BFS.
///
/// Never follows symbolic links when descending so symlink loops and out-of-tree
/// escapes are impossible. Individual unreadable subdirectories are counted in
/// `skipped_dirs` without aborting the search; only an unreadable root returns `Err`.
pub fn search_local_directory(
    options: &LocalDirectorySearchOptions,
    cancel: &std::sync::atomic::AtomicBool,
) -> std::io::Result<LocalDirectorySearchSummary> {
    let raw_root = options.root.as_str();
    if raw_root.is_empty()
        || raw_root.contains('\0')
        || raw_root.chars().any(macsftp_core::is_bidi_or_control)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid local search root path",
        ));
    }

    // Validate root readability up front so a missing or unreadable root fails cleanly.
    let root_entries = read_local_directory(&options.root)?;
    let mut hits = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    let mut scanned_dirs = 1usize;
    let mut skipped_dirs = 0usize;
    let mut truncated = false;

    let process_entries = |dir_path: &LocalPath,
                           depth: usize,
                           entries: Vec<LocalEntry>,
                           hits: &mut Vec<macsftp_core::LocalSearchHit>,
                           queue: &mut std::collections::VecDeque<(LocalPath, usize)>,
                           truncated: &mut bool| {
        let relative_parent =
            macsftp_core::relative_parent_path(options.root.as_str(), dir_path.as_str());
        for entry in entries {
            if !options.include_hidden && entry.is_hidden {
                continue;
            }
            if macsftp_core::matches_search_pattern(
                &entry.name,
                &options.pattern,
                options.case_sensitive,
            ) {
                if hits.len() < options.max_results {
                    hits.push(macsftp_core::LocalSearchHit {
                        entry: entry.clone(),
                        relative_parent: relative_parent.clone(),
                    });
                } else {
                    *truncated = true;
                }
            }
            if entry.kind == FileKind::Directory && depth < options.max_depth {
                queue.push_back((entry.path, depth + 1));
            }
        }
    };

    process_entries(
        &options.root,
        0,
        root_entries,
        &mut hits,
        &mut queue,
        &mut truncated,
    );

    while let Some((dir_path, depth)) = queue.pop_front() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(LocalDirectorySearchSummary {
                hits,
                scanned_dirs,
                skipped_dirs,
                truncated,
                cancelled: true,
            });
        }
        if hits.len() >= options.max_results || scanned_dirs >= options.max_dirs {
            truncated = true;
            break;
        }
        match read_local_directory(&dir_path) {
            Ok(entries) => {
                scanned_dirs += 1;
                process_entries(
                    &dir_path,
                    depth,
                    entries,
                    &mut hits,
                    &mut queue,
                    &mut truncated,
                );
            }
            Err(_) => {
                skipped_dirs += 1;
            }
        }
    }

    Ok(LocalDirectorySearchSummary {
        hits,
        scanned_dirs,
        skipped_dirs,
        truncated,
        cancelled: false,
    })
}

fn trim_trailing_slashes(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');

    if trimmed.is_empty() { "/" } else { trimmed }
}

/// Delete a local file or directory. Directories use recursive
/// `remove_dir_all` (phase 1: confirm-then-execute).
pub fn delete_entry(path: &LocalPath, is_dir: bool) -> std::io::Result<()> {
    let std_path = std::path::Path::new(path.as_str());
    if path.as_str().is_empty()
        || path.as_str() == "/"
        || path.as_str() == "."
        || path.as_str() == ".."
        || std_path.parent().is_none()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot delete filesystem root or empty path",
        ));
    }
    if is_dir {
        std::fs::remove_dir_all(path.as_str())
    } else {
        std::fs::remove_file(path.as_str())
    }
}

/// Rename or move a local path.
pub fn rename_entry(from: &LocalPath, to: &LocalPath) -> std::io::Result<()> {
    let from_path = std::path::Path::new(from.as_str());
    let to_path = std::path::Path::new(to.as_str());
    if from.as_str().is_empty()
        || from.as_str() == "/"
        || from_path.parent().is_none()
        || to.as_str().is_empty()
        || to.as_str() == "/"
        || to_path.parent().is_none()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot rename root or empty path",
        ));
    }
    std::fs::rename(from.as_str(), to.as_str())
}

/// Update POSIX 9-bit permissions (`0o000..=0o777`) on a local file or directory.
///
/// Refuses empty/root paths, control/bidi characters, and direct symlink targets.
/// When `recursive` is true on a directory, traverses iteratively, skips
/// symbolic links so permissions never escape the tree, and reads children
/// before applying tightened permissions to parent directories.
pub fn set_permissions(path: &LocalPath, mode: u32, recursive: bool) -> std::io::Result<()> {
    let raw = path.as_str();
    let std_path = std::path::Path::new(raw);
    if raw.is_empty()
        || raw == "/"
        || raw == "."
        || raw == ".."
        || std_path.parent().is_none()
        || raw.contains('\0')
        || raw.chars().any(macsftp_core::is_bidi_or_control)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot change permissions of root or invalid path",
        ));
    }

    let bits = macsftp_core::normalize_permission_bits(mode);
    let root_meta = std::fs::symlink_metadata(std_path)?;
    if root_meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot change permissions of a symbolic link",
        ));
    }

    if !recursive || !root_meta.is_dir() {
        return std::fs::set_permissions(std_path, std::fs::Permissions::from_mode(bits));
    }

    let mut stack = vec![std_path.to_path_buf()];
    let mut post_order_dirs = Vec::new();
    while let Some(current) = stack.pop() {
        let meta = std::fs::symlink_metadata(&current)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            for entry in std::fs::read_dir(&current)? {
                let entry = entry?;
                let file_type = entry.file_type()?;
                if file_type.is_symlink() {
                    continue;
                }
                stack.push(entry.path());
            }
            post_order_dirs.push(current);
        } else {
            std::fs::set_permissions(&current, std::fs::Permissions::from_mode(bits))?;
        }
    }
    for dir in post_order_dirs.into_iter().rev() {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(bits))?;
    }
    Ok(())
}

/// The LaunchServices attribute that makes macOS ask before opening a file.
const QUARANTINE_ATTR: &str = "com.apple.quarantine";

/// Whether `path` is a regular file carrying any executable bit, or a macOS
/// app bundle directory (`.app`, `.workflow`, `.action`).
pub fn is_executable_file(path: &LocalPath) -> bool {
    let std_path = std::path::Path::new(path.as_str());
    match std::fs::symlink_metadata(std_path) {
        Ok(metadata) => {
            if metadata.file_type().is_dir() {
                if let Some(ext) = std_path.extension().and_then(|e| e.to_str()) {
                    return ext.eq_ignore_ascii_case("app")
                        || ext.eq_ignore_ascii_case("workflow")
                        || ext.eq_ignore_ascii_case("action");
                }
                false
            } else if metadata.file_type().is_file() {
                metadata.permissions().mode() & 0o111 != 0
            } else {
                false
            }
        }
        Err(_) => false,
    }
}

/// Extensions macOS launches, mounts, installs or unpacks on open even though
/// the file has no execute bit. Archives and disk images are listed because the
/// attribute propagates to what they contain.
const LAUNCHABLE_EXTENSIONS: &[&str] = &[
    "7z",
    "applescript",
    "bz2",
    "cdr",
    "command",
    "configprofile",
    "dmg",
    "fileloc",
    "gz",
    "inetloc",
    "iso",
    "jar",
    "jnlp",
    "mobileconfig",
    "mpkg",
    "pkg",
    "rar",
    "scpt",
    "scptd",
    "sparsebundle",
    "sparseimage",
    "tar",
    "tbz",
    "terminal",
    "tgz",
    "tool",
    "txz",
    "url",
    "webloc",
    "xip",
    "xz",
    "zip",
];

/// Whether `path` is a regular file or bundle whose type alone makes opening it
/// launch something.
fn has_launchable_extension(path: &LocalPath) -> bool {
    let std_path = std::path::Path::new(path.as_str());
    let is_symlink = std::fs::symlink_metadata(std_path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(true);
    !is_symlink
        && std_path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                LAUNCHABLE_EXTENSIONS
                    .iter()
                    .any(|launchable| extension.eq_ignore_ascii_case(launchable))
            })
}

/// Mark a downloaded executable so LaunchServices asks before running it.
///
/// An SFTP download preserves the remote permission bits, so a file the
/// server marked executable lands on disk executable. Opening such a file
/// hands it to LaunchServices, which runs `.command`/`.app`-shaped content
/// outright. The quarantine attribute is the macOS mechanism for "this came
/// from somewhere else": it makes the first launch go through a confirmation
/// instead of executing silently.
///
/// Files that launch without an execute bit (see [`LAUNCHABLE_EXTENSIONS`]) are
/// marked too. Everything else is not: a document has nothing to launch, so
/// quarantining it would put a "downloaded from the internet" prompt in front
/// of every PDF for no safety gain. Files that already carry the attribute are
/// left alone, so a file the user has already confirmed is not asked about
/// again.
///
/// Returns whether the attribute was written.
pub fn quarantine_executable_download(path: &LocalPath) -> std::io::Result<bool> {
    if !is_executable_file(path) && !has_launchable_extension(path) {
        return Ok(false);
    }
    // `xattr` parses its trailing argument as a path, so hand it a canonical
    // one: a relative path (the local pane can be pointed at one) whose first
    // component starts with `-` would otherwise be read as an option.
    let canonical = std::fs::canonicalize(path.as_str())?;
    let canonical = canonical.to_string_lossy();
    if has_quarantine(&canonical) {
        return Ok(false);
    }
    let status = build_quarantine_command(&canonical).status()?;
    if status.success() {
        Ok(true)
    } else {
        Err(std::io::Error::other(format!(
            "could not mark the download as quarantined (xattr exit {status})"
        )))
    }
}

/// Whether the quarantine attribute is already present on `path`.
fn has_quarantine(path: &str) -> bool {
    std::process::Command::new("/usr/bin/xattr")
        .arg("-p")
        .arg(QUARANTINE_ATTR)
        .arg(path)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// The `xattr` invocation that writes a quarantine flag.
///
/// Format is `flags;hex-time;agent-name;hex-pid`; `0083` means "downloaded,
/// quarantine active, no user approval yet". Extracted so the argument wiring
/// is unit tested without spawning.
fn build_quarantine_command(path: &str) -> std::process::Command {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let pid = std::process::id();
    let mut command = std::process::Command::new("/usr/bin/xattr");
    command
        .arg("-w")
        .arg(QUARANTINE_ATTR)
        .arg(format!("0083;{now:x};macSFTP;{pid:x}"))
        .arg(path);
    command
}

/// Create a single directory under `parent` named `name` (not recursive).
pub fn create_directory(parent: &LocalPath, name: &str) -> std::io::Result<LocalPath> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\0')
        || name.chars().any(is_bidi_or_control)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid directory name",
        ));
    }
    let path = parent.join(name);
    std::fs::create_dir(path.as_str())?;
    Ok(path)
}

fn validate_temp_dir_path(path: &LocalPath, label: &str) -> std::io::Result<()> {
    let as_path = std::path::Path::new(path.as_str());
    if path.as_str().is_empty()
        || as_path.parent().is_none()
        || path.as_str() == "/"
        || as_path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid {label} directory path"),
        ));
    }
    Ok(())
}

/// Delete a managed temporary root directory and recreate it empty with 0700
/// permissions. NotFound is treated as success.
pub fn clear_temp_subdir(dir: &LocalPath, label: &str) -> std::io::Result<()> {
    validate_temp_dir_path(dir, label)?;
    match std::fs::remove_dir_all(dir.as_str()) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::create_dir_all(dir.as_str())?;
    std::fs::set_permissions(dir.as_str(), std::fs::Permissions::from_mode(0o700))
}

/// Delete the entire edits directory and recreate it empty. Startup calls this
/// to discard edit sessions from the previous run (sessions do not persist
/// across launches). NotFound is treated as success.
pub fn clear_edits_dir(edits_dir: &LocalPath) -> std::io::Result<()> {
    clear_temp_subdir(edits_dir, "edits")
}

/// Delete the entire comparisons directory and recreate it empty. Startup and
/// quit call this to discard temporary snapshots from file comparisons.
pub fn clear_comparisons_dir(comparisons_dir: &LocalPath) -> std::io::Result<()> {
    clear_temp_subdir(comparisons_dir, "comparisons")
}

/// Delete the entire previews directory and recreate it empty. Startup and
/// quit call this to discard temporary snapshots from Quick Look previews.
pub fn clear_previews_dir(previews_dir: &LocalPath) -> std::io::Result<()> {
    clear_temp_subdir(previews_dir, "previews")
}

/// Remove one managed temporary session directory (`<root>/<run>/<id>/`).
/// NotFound is treated as success so callers can best-effort clean up without
/// distinguishing "already gone" from a real error. Any other failure is
/// returned so the caller can log or record a residual (audit APP-EDIT-003).
pub fn cleanup_edit_session_dir(session_dir: &LocalPath) -> std::io::Result<()> {
    cleanup_temp_subdir(session_dir, "session")
}

/// Remove one failed or cancelled comparison request directory.
pub fn cleanup_comparison_dir(comparison_dir: &LocalPath) -> std::io::Result<()> {
    cleanup_temp_subdir(comparison_dir, "comparison")
}

/// Remove one failed, cancelled, or superseded preview request directory.
pub fn cleanup_preview_dir(preview_dir: &LocalPath) -> std::io::Result<()> {
    cleanup_temp_subdir(preview_dir, "preview")
}

fn cleanup_temp_subdir(dir: &LocalPath, label: &str) -> std::io::Result<()> {
    validate_temp_dir_path(dir, label)?;
    match std::fs::remove_dir_all(dir.as_str()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Map a local IO error into a user-facing error for Fs ops.
pub fn local_fs_error(title: &str, error: &std::io::Error) -> macsftp_core::UserFacingError {
    use macsftp_core::{ErrorCode, UserFacingError};
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => ErrorCode::NotFound,
        std::io::ErrorKind::PermissionDenied => ErrorCode::PermissionDenied,
        std::io::ErrorKind::AlreadyExists => ErrorCode::FileExists,
        _ => ErrorCode::Unknown,
    };
    let mut user_error = UserFacingError::new(
        code,
        title,
        "Check the path and permissions, then try again.",
    )
    .with_retryable(true);
    user_error.detail = Some(error.to_string());
    user_error
}

/// Construct a command to open a temporary edit file via macOS `open`.
///
/// When editor is `Some(app)`, use `open -a <app>` (the user pinned a specific
/// application, which forces that handler).
///
/// When editor is `None`, use `open -t` to open with the default **text
/// editor** rather than the file's default associated application. This is a
/// security boundary, not a preference: a bare `open <file>` dispatches by
/// content type through LaunchServices, so a remote file named `evil.command`,
/// `evil.terminal`, `evil.webloc`, or `evil.workflow` would be *executed* (or
/// navigate to an attacker URL) on a single click rather than edited — and the
/// download preserves the remote exec bit, so the file is already +x. `-t`
/// always routes to a text editor and never executes, closing that vector
/// regardless of the extension or mode. Editing a non-text file this way is a
/// deliberate tradeoff; a user who needs another app pins one via
/// `external_editor` (the `Some` branch).
///
/// Extracted for unit testing argument wiring without spawning.
pub fn build_open_command(temp: &LocalPath, editor: Option<&str>) -> std::process::Command {
    let mut cmd = std::process::Command::new("/usr/bin/open");
    let safe_editor = editor.and_then(|app| {
        let trimmed = app.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.chars().any(is_bidi_or_control)
        {
            None
        } else {
            Some(app)
        }
    });
    match safe_editor {
        None => {
            cmd.args(["-t", temp.as_str()]);
        }
        Some(app) => {
            cmd.args(["-a", app, temp.as_str()]);
        }
    }
    cmd
}

fn spawn_and_reap_editor(
    mut command: std::process::Command,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let (spawn_tx, spawn_rx) = std::sync::mpsc::sync_channel(1);
    let worker = std::thread::Builder::new()
        .name("macsftp-editor-reaper".into())
        .spawn(move || match command.spawn() {
            Ok(mut child) => {
                if let Err(error) = spawn_tx.send(Ok(())) {
                    tracing::warn!(%error, "editor launch result receiver was dropped");
                }
                match child.wait() {
                    Ok(status) if status.success() => {}
                    Ok(status) => {
                        tracing::warn!(%status, "editor open process exited unsuccessfully")
                    }
                    Err(error) => tracing::warn!(%error, "editor open process could not be reaped"),
                }
            }
            Err(error) => {
                if let Err(send_error) = spawn_tx.send(Err(error)) {
                    tracing::warn!(%send_error, "editor launch result receiver was dropped");
                }
            }
        })?;
    match spawn_rx.recv() {
        Ok(Ok(())) => Ok(worker),
        Ok(Err(error)) => {
            if worker.join().is_err() {
                tracing::warn!("editor reaper worker panicked after launch failure");
            }
            Err(error)
        }
        Err(error) => {
            if worker.join().is_err() {
                tracing::warn!("editor reaper worker panicked before launch acknowledgment");
            }
            Err(std::io::Error::other(format!(
                "editor launch worker stopped: {error}"
            )))
        }
    }
}

/// Open a temporary file for editing and reap the `/usr/bin/open` process off the UI thread.
pub fn open_in_editor(temp: &LocalPath, editor: Option<&str>) -> std::io::Result<()> {
    spawn_and_reap_editor(build_open_command(temp, editor)).map(drop)
}

/// Sanitize text passed to a macOS system notification: strip control and Bidi
/// override characters, collapse whitespace/newlines, and truncate on char bounds.
pub fn sanitize_notification_text(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars));
    let mut last_was_space = false;
    for ch in raw.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' {
            if !last_was_space && !cleaned.is_empty() {
                cleaned.push(' ');
                last_was_space = true;
            }
            continue;
        }
        if is_bidi_or_control(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !last_was_space && !cleaned.is_empty() {
                cleaned.push(' ');
                last_was_space = true;
            }
            continue;
        }
        cleaned.push(ch);
        last_was_space = false;
        if cleaned.chars().count() >= max_chars {
            break;
        }
    }
    cleaned.trim().to_string()
}

/// Build an `/usr/bin/osascript` command that displays a macOS notification by
/// passing sanitized title and body strictly as `argv` parameters (never
/// string-interpolated into AppleScript source).
pub(crate) fn build_notification_command(title: &str, body: &str) -> std::process::Command {
    let safe_title = sanitize_notification_text(title, 120);
    let safe_body = sanitize_notification_text(body, 240);
    let mut cmd = std::process::Command::new("/usr/bin/osascript");
    cmd.args([
        "-e",
        "on run argv",
        "-e",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "-e",
        "end run",
        "--",
        &safe_title,
        &safe_body,
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
    cmd
}

/// Deliver a macOS system notification via `/usr/bin/osascript` using safe `argv`
/// passing. Intended to be called from a background executor thread.
#[cfg(target_os = "macos")]
pub fn send_system_notification(title: &str, body: &str) -> std::io::Result<()> {
    let status = build_notification_command(title, body).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "osascript notification exited with status {status}"
        )))
    }
}

#[cfg(not(target_os = "macos"))]
pub fn send_system_notification(_title: &str, _body: &str) -> std::io::Result<()> {
    Ok(())
}

/// Open a file in macOS Quick Look via `/usr/bin/qlmanage -p` without blocking
/// the UI thread or leaving a zombie process.
pub fn launch_quick_look(path: &std::path::Path) -> std::io::Result<()> {
    let mut command = std::process::Command::new("/usr/bin/qlmanage");
    command
        .arg("-p")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (child_tx, child_rx) = std::sync::mpsc::channel::<std::process::Child>();
    std::thread::Builder::new()
        .name("macsftp-quicklook-reaper".into())
        .spawn(move || {
            while let Ok(mut child) = child_rx.recv() {
                if let Err(error) = child.wait() {
                    tracing::warn!(error = %error, "quick look process could not be reaped");
                }
            }
        })
        .map_err(std::io::Error::other)?;
    let child = command.spawn()?;
    if let Err(error) = child_tx.send(child) {
        let mut child = error.0;
        if let Err(kill_error) = child.kill() {
            tracing::warn!(error = %kill_error, "could not kill quick look process");
        }
        if let Err(wait_error) = child.wait() {
            tracing::warn!(error = %wait_error, "could not reap quick look process");
        }
        return Err(std::io::Error::other("quick look reaper is unavailable"));
    }
    Ok(())
}

/// External diff tools supported for visual conflict resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffTool {
    FileMerge(std::path::PathBuf),
    VsCode(std::path::PathBuf),
}

impl DiffTool {
    pub fn name(&self) -> &'static str {
        match self {
            Self::FileMerge(_) => "FileMerge (opendiff)",
            Self::VsCode(_) => "Visual Studio Code",
        }
    }

    /// Launch the diff tool comparing `local_path` and `remote_snapshot_path`.
    /// Uses `spawn()` ONLY (NEVER `output()`, as `opendiff` blocks the GUI).
    ///
    /// The child is reaped on a detached thread: `opendiff` stays alive for as
    /// long as its FileMerge window is open, and dropping a `Child` without
    /// waiting would leave a zombie for the rest of the app's lifetime.
    pub fn launch(
        &self,
        local_path: &std::path::Path,
        remote_path: &std::path::Path,
    ) -> std::io::Result<()> {
        let mut command = match self {
            Self::FileMerge(bin) => {
                let mut cmd = std::process::Command::new(bin);
                cmd.arg(local_path).arg(remote_path);
                cmd
            }
            Self::VsCode(bin) => {
                let mut cmd = std::process::Command::new(bin);
                cmd.arg("--diff").arg(local_path).arg(remote_path);
                cmd
            }
        };
        // Start the reaper first: if the thread cannot be created, the child
        // has not been spawned yet and nothing leaks.
        let (child_tx, child_rx) = std::sync::mpsc::channel::<std::process::Child>();
        std::thread::Builder::new()
            .name("macsftp-diff-reaper".into())
            .spawn(move || {
                while let Ok(mut child) = child_rx.recv() {
                    match child.wait() {
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                "diff tool process could not be reaped"
                            );
                        }
                    }
                }
            })
            .map_err(std::io::Error::other)?;
        let child = command.spawn()?;
        if let Err(error) = child_tx.send(child) {
            let mut child = error.0;
            if let Err(kill_error) = child.kill() {
                tracing::warn!(error = %kill_error, "could not kill the diff tool process");
            }
            if let Err(wait_error) = child.wait() {
                tracing::warn!(error = %wait_error, "could not reap the diff tool process");
            }
            return Err(std::io::Error::other("diff tool reaper is unavailable"));
        }
        Ok(())
    }
}

pub const DEFAULT_DIFF_CANDIDATES: &[&str] = &[
    "/usr/bin/opendiff",
    "/usr/local/bin/code",
    "/opt/homebrew/bin/code",
];

pub fn default_diff_candidates() -> Vec<std::path::PathBuf> {
    DEFAULT_DIFF_CANDIDATES
        .iter()
        .map(std::path::PathBuf::from)
        .collect()
}

/// Detect an available diff tool from candidate absolute paths.
/// First existing candidate wins.
pub fn detect_diff_tool(candidates: &[std::path::PathBuf]) -> Option<DiffTool> {
    for candidate in candidates {
        if candidate.is_file() {
            let file_name = candidate.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if file_name == "opendiff" {
                return Some(DiffTool::FileMerge(candidate.clone()));
            } else if file_name == "code" {
                return Some(DiffTool::VsCode(candidate.clone()));
            }
        }
    }
    None
}

/// Detect the default diff tool installed on this macOS system.
pub fn detect_default_diff_tool() -> Option<DiffTool> {
    detect_diff_tool(&default_diff_candidates())
}

/// Returns true if the file name matches temporary editor artifacts
/// that must be filtered out (`.*.swp`, `*~`, `*.tmp`, `4913`).
pub fn is_temp_artifact(file_name: &str) -> bool {
    if file_name == "4913" {
        return true;
    }
    if file_name.ends_with('~') || file_name.ends_with(".tmp") {
        return true;
    }
    if file_name.starts_with('.') && file_name.ends_with(".swp") {
        return true;
    }
    false
}

/// Parse an event path under `watch_root`, extracting `(session_id, full_path)`
/// when the path has the format `<watch_root>/<session_id>/<file_name>`
/// and `file_name` is not an editor temporary artifact.
pub fn parse_edit_event_path(
    watch_root: &std::path::Path,
    path: &std::path::Path,
) -> Option<(macsftp_core::EditSessionId, String)> {
    parse_edit_event_path_under(watch_root, watch_root, path)
}

/// Same as [`parse_edit_event_path`], but strips `watched_root` (which may be
/// canonicalized) and reports the path under `report_root` (the configured
/// root). FSEvents resolves symlinks, so the reported path must be rebuilt
/// from the configured root or it will not match an edit session's path.
fn parse_edit_event_path_under(
    report_root: &std::path::Path,
    watched_root: &std::path::Path,
    path: &std::path::Path,
) -> Option<(macsftp_core::EditSessionId, String)> {
    let relative = path
        .strip_prefix(watched_root)
        .ok()
        .map(|p| p.to_path_buf())
        .or_else(|| {
            let canon_root = watched_root.canonicalize().ok()?;
            let canon_path = path.canonicalize().ok()?;
            canon_path
                .strip_prefix(canon_root)
                .ok()
                .map(|p| p.to_path_buf())
        })?;
    let mut components = relative.components();
    let session_component = components.next()?.as_os_str().to_str()?;
    let file_component = components.next()?.as_os_str().to_str()?;
    if components.next().is_some() {
        return None;
    }
    if is_temp_artifact(file_component)
        || file_component.contains('\0')
        || file_component.chars().any(is_bidi_or_control)
    {
        return None;
    }
    let session_num: u64 = session_component.parse().ok()?;
    // Rebuild the path from the configured root instead of returning the
    // watcher's path: FSEvents reports resolved paths (`/private/var/...`),
    // while edit sessions store paths built from `edits_dir`. Returning the
    // resolved form would make every equality check against a session path
    // fail, silently disabling dirty detection.
    Some((
        macsftp_core::EditSessionId(session_num),
        report_root.join(&relative).to_string_lossy().to_string(),
    ))
}

struct DebounceState {
    pending: std::collections::HashMap<macsftp_core::EditSessionId, (String, Instant)>,
    stopped: bool,
    /// Bumped by the notify callback. The worker compares it after emitting to
    /// detect an insert that happened while it was not holding the lock; a
    /// plain `notify_one` before `wait` starts would otherwise be lost and the
    /// save would stay undelivered until some unrelated event arrived.
    generation: u64,
}

/// Process-wide watcher on `<edits_dir>/<edit_run_id>/` monitoring for
/// external editor modifications.
pub struct EditWatcher {
    _watcher: notify::RecommendedWatcher,
    state: Arc<(Mutex<DebounceState>, Condvar)>,
    worker_handle: Option<std::thread::JoinHandle<()>>,
}

impl EditWatcher {
    /// Start watching the edit run directory with the default 700ms debounce.
    pub fn start(
        watch_root: std::path::PathBuf,
        on_modified: impl Fn(macsftp_core::EditSessionId, String) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        Self::start_with_debounce(watch_root, Duration::from_millis(700), on_modified)
    }

    /// Start watching `watch_root` recursively, debouncing events per session
    /// for `debounce_duration`.
    pub fn start_with_debounce(
        watch_root: std::path::PathBuf,
        debounce_duration: Duration,
        on_modified: impl Fn(macsftp_core::EditSessionId, String) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        // Ensure directory exists at startup before watching.
        std::fs::create_dir_all(&watch_root)?;
        let canonical_root = match watch_root.canonicalize() {
            Ok(root) => root,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "could not canonicalize the edit watch root; events may not match session paths"
                );
                watch_root.clone()
            }
        };

        let state = Arc::new((
            Mutex::new(DebounceState {
                pending: std::collections::HashMap::new(),
                stopped: false,
                generation: 0,
            }),
            Condvar::new(),
        ));

        let report_root = watch_root.clone();
        let watch_root_clone = canonical_root.clone();
        let state_clone = Arc::clone(&state);
        let mut watcher = notify::RecommendedWatcher::new(
            move |res: Result<notify::Event, notify::Error>| {
                let event = match res {
                    Ok(event) => event,
                    Err(error) => {
                        tracing::warn!(error = %error, "edit watcher reported an error");
                        return;
                    }
                };
                for path in event.paths {
                    if let Some((session_id, path_str)) =
                        parse_edit_event_path_under(&report_root, &watch_root_clone, &path)
                        && let Ok(mut guard) = state_clone.0.lock()
                    {
                        let deadline = Instant::now() + debounce_duration;
                        guard.pending.insert(session_id, (path_str, deadline));
                        guard.generation = guard.generation.wrapping_add(1);
                        state_clone.1.notify_one();
                    }
                }
            },
            notify::Config::default(),
        )
        .map_err(|e| std::io::Error::other(e.to_string()))?;

        watcher
            .watch(&canonical_root, notify::RecursiveMode::Recursive)
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        let state_worker = Arc::clone(&state);
        let on_modified = Arc::new(on_modified);
        let worker_handle = std::thread::Builder::new()
            .name("macsftp-edit-debouncer".into())
            .spawn(move || {
                loop {
                    let mut to_emit = Vec::new();
                    let (wait_opt, observed_generation) = {
                        let mut guard = match state_worker.0.lock() {
                            Ok(g) => g,
                            Err(_) => break,
                        };
                        if guard.stopped {
                            break;
                        }
                        let now = Instant::now();
                        let ready_ids: Vec<macsftp_core::EditSessionId> = guard
                            .pending
                            .iter()
                            .filter(|(_, (_, deadline))| *deadline <= now)
                            .map(|(id, _)| *id)
                            .collect();

                        for id in ready_ids {
                            if let Some((path, _)) = guard.pending.remove(&id) {
                                to_emit.push((id, path));
                            }
                        }

                        let earliest = guard.pending.values().map(|(_, d)| *d).min();
                        let wait_opt = match earliest {
                            None => None,
                            Some(d) if d > now => Some(d - now),
                            Some(_) => Some(Duration::from_millis(10)),
                        };
                        (wait_opt, guard.generation)
                    };

                    for (id, path) in to_emit {
                        on_modified(id, path);
                    }

                    let guard = match state_worker.0.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    if guard.stopped {
                        break;
                    }
                    // A save may have arrived after `wait_opt` was computed;
                    // recompute instead of sleeping on the stale decision.
                    if guard.generation != observed_generation {
                        continue;
                    }
                    match wait_opt {
                        None => {
                            if state_worker.1.wait(guard).is_err() {
                                break;
                            }
                        }
                        Some(timeout) => {
                            if state_worker.1.wait_timeout(guard, timeout).is_err() {
                                break;
                            }
                        }
                    }
                }
            })?;

        Ok(Self {
            _watcher: watcher,
            state,
            worker_handle: Some(worker_handle),
        })
    }
}

impl Drop for EditWatcher {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.0.lock() {
            guard.stopped = true;
            self.state.1.notify_all();
        }
        if let Some(handle) = self.worker_handle.take()
            && let Err(e) = handle.join()
        {
            tracing::error!("error joining edit debouncer thread: {:?}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    use macsftp_core::{FileKind, LocalPath, Timestamp};

    use super::{
        AppPaths, LocalEntryDraft, build_quarantine_command, create_directory, delete_entry,
        is_executable_file, quarantine_executable_download, read_local_directory, rename_entry,
        spawn_and_reap_editor,
    };

    /// Per-process unique sequence so parallel test invocations never share a
    /// temp directory (AGENTS.md §9; audit TEST-001).
    static TEMP_DIR_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> std::path::PathBuf {
        let sequence = TEMP_DIR_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "macsftp-platform-test-{label}-{}-{sequence}",
            std::process::id()
        ))
    }

    #[test]
    fn editor_reaper_worker_exits_after_reaping_child() {
        let directory = unique_temp_dir("editor-reaper-lifecycle");
        std::fs::create_dir_all(&directory)
            .expect("test temp directory should be created for editor reaper files");
        let script_path = directory.join("fake-open.sh");
        let script = "#!/bin/sh\n/bin/sleep 0.5\n: > \"$MACSFTP_REAPER_MARKER\"\n".to_owned();
        std::fs::write(&script_path, script).expect("fake open command should be written");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("fake open metadata should be readable")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions)
            .expect("fake open command should be executable");

        let mut command = std::process::Command::new(&script_path);
        let marker_path = directory.join("worker-finished");
        command.env("MACSFTP_REAPER_MARKER", &marker_path);
        let start = std::time::Instant::now();
        let worker =
            spawn_and_reap_editor(command).expect("worker should report successful child spawn");
        let returned_after = start.elapsed();
        assert!(
            returned_after < std::time::Duration::from_millis(400),
            "open helper must return before the slow child exits; returned after {returned_after:?}"
        );
        assert!(
            !marker_path.exists(),
            "slow child should not have completed when open helper returns"
        );
        worker
            .join()
            .expect("one-shot reaper worker should exit after waiting for child");
        assert!(
            marker_path.exists(),
            "child should complete before worker exits"
        );
    }

    #[test]
    fn local_network_settings_url_targets_macos_system_settings() {
        assert!(super::MACOS_LOCAL_NETWORK_SETTINGS_URL.starts_with("x-apple.systempreferences:"));
        assert!(super::MACOS_LOCAL_NETWORK_SETTINGS_URL.contains("Privacy_LocalNetwork"));
    }

    #[test]
    fn builds_expected_macos_app_paths() {
        let paths = AppPaths::from_home_dir("/Users/alex/");

        assert_eq!(
            paths.config_file.as_str(),
            "/Users/alex/Library/Application Support/macSFTP/config.json"
        );
        assert_eq!(
            paths.profiles_file.as_str(),
            "/Users/alex/Library/Application Support/macSFTP/profiles.json"
        );
        assert_eq!(
            paths.known_hosts_file.as_str(),
            "/Users/alex/Library/Application Support/macSFTP/known_hosts"
        );
        assert_eq!(
            paths.log_file.as_str(),
            "/Users/alex/Library/Logs/macSFTP/macsftp.log"
        );
        assert_eq!(
            paths.crash_marker_file.as_str(),
            "/Users/alex/Library/Logs/macSFTP/last-crash.txt"
        );
        assert_eq!(
            paths.session_file.as_str(),
            "/Users/alex/Library/Application Support/macSFTP/session.json"
        );
        assert_eq!(
            paths.recents_file.as_str(),
            "/Users/alex/Library/Application Support/macSFTP/recents.json"
        );
    }

    #[test]
    fn converts_local_entry_draft_to_core_entry() {
        let entry = LocalEntryDraft {
            name: "data".to_string(),
            path: LocalPath::new("/Users/alex/data"),
            kind: FileKind::Directory,
            size: None,
            permissions: Some(0o755),
            modified_at: Some(Timestamp::from_secs_since_epoch(10)),
            link_target: None,
            is_hidden: true,
        }
        .into_entry();

        assert_eq!(entry.name, "data");
        assert_eq!(entry.path.as_str(), "/Users/alex/data");
        assert_eq!(entry.kind, FileKind::Directory);
        assert_eq!(entry.permissions, Some(0o755));
        assert!(entry.is_hidden);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reads_macos_uf_hidden_flag_on_non_dotfiles() {
        let dir = unique_temp_dir("uf_hidden");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let visible_file = dir.join("visible.txt");
        let flagged_file = dir.join("LibraryLike");
        let dot_file = dir.join(".env");
        std::fs::write(&visible_file, b"a").expect("write visible");
        std::fs::write(&flagged_file, b"b").expect("write flagged");
        std::fs::write(&dot_file, b"c").expect("write dotfile");

        let status = std::process::Command::new("/usr/bin/chflags")
            .arg("hidden")
            .arg(&flagged_file)
            .status()
            .expect("run chflags hidden");
        assert!(status.success(), "chflags hidden must succeed");

        let base = LocalPath::new(dir.to_string_lossy().into_owned());
        let entries = read_local_directory(&base).expect("read dir");
        let hidden_by_name: std::collections::HashMap<_, _> = entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.is_hidden))
            .collect();

        assert_eq!(hidden_by_name.get("visible.txt"), Some(&false));
        assert_eq!(hidden_by_name.get("LibraryLike"), Some(&true));
        assert_eq!(hidden_by_name.get(".env"), Some(&true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_real_directory_entries() {
        let dir = unique_temp_dir("read_local");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let base = LocalPath::new(dir.to_string_lossy().into_owned());

        std::fs::write(dir.join("note.txt"), b"hello").expect("write note.txt");
        std::fs::create_dir(dir.join("subdir")).expect("create subdir");
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("note.txt"), dir.join("link.txt"))
            .expect("create symlink");

        let entries = read_local_directory(&base).expect("directory is readable");
        let by_name: std::collections::HashMap<_, _> = entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.kind))
            .collect();

        assert_eq!(by_name.get("note.txt"), Some(&FileKind::File));
        assert_eq!(by_name.get("subdir"), Some(&FileKind::Directory));
        assert_eq!(by_name.get("link.txt"), Some(&FileKind::Symlink));

        let note = entries
            .iter()
            .find(|e| e.name == "note.txt")
            .expect("note.txt present");
        assert_eq!(note.size, Some(5));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_directory_returns_io_error() {
        let result = read_local_directory(&LocalPath::new(
            "/nonexistent/macsftp/path/that/does/not/exist",
        ));
        assert!(result.is_err());
    }

    fn temp_ops_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "macsftp-platform-ops-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp ops dir");
        dir
    }

    #[test]
    fn delete_file_and_empty_directory() {
        let dir = temp_ops_dir("delete-simple");
        let file = dir.join("note.txt");
        std::fs::write(&file, b"hi").expect("write file");
        let empty = dir.join("empty");
        std::fs::create_dir(&empty).expect("create empty");

        delete_entry(&LocalPath::new(file.to_string_lossy().into_owned()), false)
            .expect("delete file");
        assert!(!file.exists());

        delete_entry(&LocalPath::new(empty.to_string_lossy().into_owned()), true)
            .expect("delete empty dir");
        assert!(!empty.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_non_empty_directory_recursively() {
        let dir = temp_ops_dir("delete-recursive");
        let nested = dir.join("nested");
        std::fs::create_dir_all(&nested).expect("nested");
        std::fs::write(nested.join("a.txt"), b"a").expect("write nested");

        delete_entry(&LocalPath::new(dir.to_string_lossy().into_owned()), true)
            .expect("recursive delete");
        assert!(!dir.exists());
    }

    #[test]
    fn rename_and_create_directory() {
        let dir = temp_ops_dir("rename-create");
        let base = LocalPath::new(dir.to_string_lossy().into_owned());
        let from = base.join("old.txt");
        std::fs::write(from.as_str(), b"x").expect("write");
        let to = base.join("new.txt");
        rename_entry(&from, &to).expect("rename");
        assert!(!std::path::Path::new(from.as_str()).exists());
        assert!(std::path::Path::new(to.as_str()).exists());

        let created = create_directory(&base, "folder").expect("create dir");
        assert!(std::path::Path::new(created.as_str()).is_dir());

        assert!(create_directory(&base, "..").is_err());
        assert!(create_directory(&base, "sub/folder").is_err());
        assert!(create_directory(&base, "bad\u{202E}dir").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_missing_path_returns_error() {
        let result = delete_entry(&LocalPath::new("/nonexistent/macsftp/delete-me"), false);
        assert!(result.is_err());
    }

    #[test]
    fn delete_and_rename_reject_root_or_empty_path() {
        assert!(delete_entry(&LocalPath::new("/"), true).is_err());
        assert!(delete_entry(&LocalPath::new(""), true).is_err());
        assert!(delete_entry(&LocalPath::new("."), true).is_err());
        assert!(delete_entry(&LocalPath::new(".."), true).is_err());

        assert!(rename_entry(&LocalPath::new("/"), &LocalPath::new("/tmp/test")).is_err());
        assert!(rename_entry(&LocalPath::new("/tmp/test"), &LocalPath::new("/")).is_err());
        assert!(rename_entry(&LocalPath::new(""), &LocalPath::new("/tmp/test")).is_err());
        assert!(super::clear_edits_dir(&LocalPath::new("/")).is_err());
        assert!(super::cleanup_edit_session_dir(&LocalPath::new("/")).is_err());
    }

    #[test]
    fn app_paths_expose_edits_dir_under_app_support() {
        let paths = super::AppPaths::from_home_dir("/Users/tester");
        assert_eq!(
            paths.edits_dir.as_str(),
            "/Users/tester/Library/Application Support/macSFTP/edits"
        );
    }

    #[test]
    fn clear_edits_dir_removes_contents_and_recreates() {
        let base = std::env::temp_dir().join(format!("macsftp-edits-clear-{}", std::process::id()));
        let edits = macsftp_core::LocalPath::new(base.to_string_lossy().to_string());
        std::fs::create_dir_all(base.join("session-1")).expect("create session dir");
        std::fs::write(base.join("session-1/a.txt"), b"x").expect("write temp file");
        super::clear_edits_dir(&edits).expect("clear edits dir");
        assert!(base.exists());
        assert_eq!(std::fs::read_dir(&base).expect("read edits dir").count(), 0);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn clear_comparisons_dir_and_validation_guard_invalid_paths() {
        let base = unique_temp_dir("comparisons-clear");
        let comparisons = LocalPath::new(base.to_string_lossy().to_string());
        std::fs::create_dir_all(base.join("run-1/1/left")).expect("create comparison dir");
        std::fs::write(base.join("run-1/1/left/a.txt"), b"left").expect("write snapshot");
        super::clear_comparisons_dir(&comparisons).expect("clear comparisons dir");
        assert!(base.exists());
        assert_eq!(
            std::fs::read_dir(&base)
                .expect("read comparisons dir")
                .count(),
            0
        );
        let paths = super::AppPaths::from_home_dir("/Users/example");
        assert_eq!(
            paths.comparisons_dir.as_str(),
            "/Users/example/Library/Application Support/macSFTP/comparisons"
        );
        for invalid in ["", "/", "/tmp/../escape"] {
            assert!(
                super::clear_comparisons_dir(&LocalPath::new(invalid)).is_err(),
                "must reject invalid comparison dir {invalid:?}"
            );
            assert!(
                super::cleanup_comparison_dir(&LocalPath::new(invalid)).is_err(),
                "must reject invalid comparison cleanup dir {invalid:?}"
            );
        }
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn clear_previews_dir_and_validation_guard_invalid_paths() {
        let base = unique_temp_dir("previews-clear");
        let previews = LocalPath::new(base.to_string_lossy().to_string());
        std::fs::create_dir_all(base.join("run-1/1")).expect("create preview dir");
        std::fs::write(base.join("run-1/1/photo.png"), b"png").expect("write snapshot");
        super::clear_previews_dir(&previews).expect("clear previews dir");
        assert!(base.exists());
        assert_eq!(
            std::fs::read_dir(&base).expect("read previews dir").count(),
            0
        );
        let paths = super::AppPaths::from_home_dir("/Users/example");
        assert_eq!(
            paths.previews_dir.as_str(),
            "/Users/example/Library/Application Support/macSFTP/previews"
        );
        for invalid in ["", "/", "/tmp/../escape"] {
            assert!(
                super::clear_previews_dir(&LocalPath::new(invalid)).is_err(),
                "must reject invalid previews dir {invalid:?}"
            );
            assert!(
                super::cleanup_preview_dir(&LocalPath::new(invalid)).is_err(),
                "must reject invalid preview cleanup dir {invalid:?}"
            );
        }
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn set_permissions_updates_single_recursive_and_skips_symlinks_and_root() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = unique_temp_dir("chmod-local");
        let outside = unique_temp_dir("chmod-outside");
        std::fs::create_dir_all(root.join("sub")).expect("create sub dir");
        std::fs::create_dir_all(&outside).expect("create outside dir");

        let single = root.join("script.sh");
        let nested = root.join("sub/data.txt");
        let external = outside.join("secret.txt");
        let link = root.join("sub/escape-link");
        std::fs::write(&single, b"#!/bin/sh\n").expect("write single");
        std::fs::write(&nested, b"nested").expect("write nested");
        std::fs::write(&external, b"secret").expect("write external");
        std::fs::set_permissions(&external, std::fs::Permissions::from_mode(0o600))
            .expect("set external 0600");
        std::os::unix::fs::symlink(&external, &link).expect("create symlink");

        // 1. Single file chmod masks special bits and updates mode.
        let single_path = LocalPath::new(single.to_string_lossy().to_string());
        super::set_permissions(&single_path, 0o4755, false).expect("chmod single file");
        let mode = std::fs::metadata(&single)
            .expect("stat single")
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o755);

        // 2. Direct symlink target is refused.
        let link_path = LocalPath::new(link.to_string_lossy().to_string());
        assert!(super::set_permissions(&link_path, 0o777, false).is_err());

        // 3. Recursive chmod updates directory and nested file without touching symlink target.
        let sub_path = LocalPath::new(root.join("sub").to_string_lossy().to_string());
        super::set_permissions(&sub_path, 0o750, true).expect("recursive chmod");
        assert_eq!(
            std::fs::metadata(&nested)
                .expect("stat nested")
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
        assert_eq!(
            std::fs::metadata(root.join("sub"))
                .expect("stat sub")
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
        assert_eq!(
            std::fs::metadata(&external)
                .expect("stat external")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "recursive local chmod must never follow symlinks"
        );

        // 4. Root and invalid paths are rejected.
        for invalid in ["", "/", ".", "..", "/tmp/bad\u{202E}name"] {
            assert!(
                super::set_permissions(&LocalPath::new(invalid), 0o644, true).is_err(),
                "must reject invalid chmod path {invalid:?}"
            );
        }

        // Restore writable mode before removing temp dirs.
        let _ = super::set_permissions(&sub_path, 0o700, true);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn search_local_directory_matches_wildcards_skips_symlink_loops_and_respects_limits() {
        use std::sync::atomic::AtomicBool;

        let root = unique_temp_dir("local-search");
        std::fs::create_dir_all(root.join("src/nested")).expect("create nested");
        std::fs::create_dir_all(root.join(".hidden-dir")).expect("create hidden dir");
        std::fs::write(root.join("app.log"), b"root").expect("write root log");
        std::fs::write(root.join("src/nested/server.log"), b"nested").expect("write nested log");
        std::fs::write(root.join(".hidden-dir/secret.log"), b"hidden").expect("write hidden log");
        // Symlink cycle back to root must never loop.
        std::os::unix::fs::symlink(&root, root.join("src/loop-link")).expect("create loop link");

        let cancel = AtomicBool::new(false);
        let summary = super::search_local_directory(
            &super::LocalDirectorySearchOptions {
                root: LocalPath::new(root.to_string_lossy().to_string()),
                pattern: "*.log".to_string(),
                case_sensitive: false,
                include_hidden: false,
                max_depth: 8,
                max_results: 50,
                max_dirs: 100,
            },
            &cancel,
        )
        .expect("local search succeeds");
        let mut pairs: Vec<(&str, &str)> = summary
            .hits
            .iter()
            .map(|h| (h.entry.name.as_str(), h.relative_parent.as_str()))
            .collect();
        pairs.sort();
        assert_eq!(pairs, vec![("app.log", ""), ("server.log", "src/nested")]);
        assert!(!summary.truncated);
        assert!(!summary.cancelled);

        // Including hidden files finds .hidden-dir/secret.log; max_results=1 truncates.
        let truncated = super::search_local_directory(
            &super::LocalDirectorySearchOptions {
                root: LocalPath::new(root.to_string_lossy().to_string()),
                pattern: "*.log".to_string(),
                case_sensitive: false,
                include_hidden: true,
                max_depth: 8,
                max_results: 1,
                max_dirs: 100,
            },
            &cancel,
        )
        .expect("truncated search succeeds");
        assert_eq!(truncated.hits.len(), 1);
        assert!(truncated.truncated);

        // Pre-cancelled search returns cancelled=true cleanly.
        let pre_cancel = AtomicBool::new(true);
        let cancelled = super::search_local_directory(
            &super::LocalDirectorySearchOptions {
                root: LocalPath::new(root.to_string_lossy().to_string()),
                pattern: "*.log".to_string(),
                case_sensitive: false,
                include_hidden: false,
                max_depth: 8,
                max_results: 50,
                max_dirs: 100,
            },
            &pre_cancel,
        )
        .expect("cancelled search succeeds");
        assert!(cancelled.cancelled);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cleanup_edit_session_dir_removes_contents() {
        let session = LocalPath::new(
            unique_temp_dir("edit-session")
                .to_string_lossy()
                .to_string(),
        );
        std::fs::create_dir_all(format!("{}/nested", session.as_str()))
            .expect("create session dir");
        std::fs::write(format!("{}/nested/a.txt", session.as_str()), b"x")
            .expect("write temp file");
        super::cleanup_edit_session_dir(&session).expect("cleanup edit session dir");
        assert!(!std::path::Path::new(session.as_str()).exists());
    }

    #[test]
    fn cleanup_edit_session_dir_treats_missing_as_success() {
        let session = LocalPath::new(
            unique_temp_dir("edit-session-missing")
                .to_string_lossy()
                .to_string(),
        );
        super::cleanup_edit_session_dir(&session).expect("missing dir is not an error");
    }

    #[test]
    fn build_open_command_uses_text_editor_when_no_editor() {
        // The None branch must force `-t` (default TEXT editor), never a bare
        // `open <file>` that would dispatch by content type and EXECUTE a
        // remote-named .command/.terminal/.webloc/.workflow file.
        let cmd = super::build_open_command(&LocalPath::new("/tmp/edits/1/a.txt"), None);
        assert_eq!(cmd.get_program(), "/usr/bin/open");
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(args, vec!["-t", "/tmp/edits/1/a.txt"]);
    }

    #[test]
    fn build_open_command_uses_named_editor() {
        let cmd = super::build_open_command(
            &LocalPath::new("/tmp/edits/1/a.txt"),
            Some("Visual Studio Code"),
        );
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(args, vec!["-a", "Visual Studio Code", "/tmp/edits/1/a.txt"]);
    }

    #[test]
    fn build_open_command_rejects_unsafe_editor() {
        for unsafe_editor in ["-a", "--help", "   ", "evil\0app", "app\u{202E}name"] {
            let cmd = super::build_open_command(
                &LocalPath::new("/tmp/edits/1/a.txt"),
                Some(unsafe_editor),
            );
            let args: Vec<_> = cmd
                .get_args()
                .map(|a| a.to_string_lossy().to_string())
                .collect();
            assert_eq!(
                args,
                vec!["-t", "/tmp/edits/1/a.txt"],
                "editor {unsafe_editor:?} should fall back to -t"
            );
        }
    }

    #[test]
    fn is_temp_artifact_identifies_editor_files() {
        assert!(super::is_temp_artifact("4913"));
        assert!(super::is_temp_artifact(".test.swp"));
        assert!(super::is_temp_artifact(".main.py.swp"));
        assert!(super::is_temp_artifact("file.txt~"));
        assert!(super::is_temp_artifact("draft.tmp"));
        assert!(!super::is_temp_artifact("main.py"));
        assert!(!super::is_temp_artifact("test.swp"));
        assert!(!super::is_temp_artifact("Dockerfile"));
    }

    #[test]
    fn parse_edit_event_path_extracts_session_and_filters_artifacts() {
        let root = std::path::Path::new("/app/edits/run1");
        let valid = root.join("42/main.py");
        assert_eq!(
            super::parse_edit_event_path(root, &valid),
            Some((
                macsftp_core::EditSessionId(42),
                valid.to_string_lossy().to_string()
            ))
        );

        // Temp artifacts rejected
        let vim_swp = root.join("42/.main.py.swp");
        assert_eq!(super::parse_edit_event_path(root, &vim_swp), None);

        let vim_4913 = root.join("42/4913");
        assert_eq!(super::parse_edit_event_path(root, &vim_4913), None);

        let backup = root.join("42/main.py~");
        assert_eq!(super::parse_edit_event_path(root, &backup), None);

        // Not in watch root
        let outside = std::path::Path::new("/tmp/42/main.py");
        assert_eq!(super::parse_edit_event_path(root, outside), None);

        // Non-numeric session
        let bad_session = root.join("abc/main.py");
        assert_eq!(super::parse_edit_event_path(root, &bad_session), None);

        // Nested directory inside session
        let nested = root.join("42/subdir/main.py");
        assert_eq!(super::parse_edit_event_path(root, &nested), None);
    }

    #[test]
    fn detect_diff_tool_selects_first_matching_candidate() {
        let dir = unique_temp_dir("diff-tool-test");
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let code_bin = dir.join("code");
        let opendiff_bin = dir.join("opendiff");
        std::fs::write(&code_bin, b"#!/bin/sh\n").expect("write code");
        std::fs::write(&opendiff_bin, b"#!/bin/sh\n").expect("write opendiff");

        // opendiff first in candidates
        let candidates1 = vec![opendiff_bin.clone(), code_bin.clone()];
        assert_eq!(
            super::detect_diff_tool(&candidates1),
            Some(super::DiffTool::FileMerge(opendiff_bin.clone()))
        );

        // code first in candidates
        let candidates2 = vec![code_bin.clone(), opendiff_bin.clone()];
        assert_eq!(
            super::detect_diff_tool(&candidates2),
            Some(super::DiffTool::VsCode(code_bin.clone()))
        );

        // missing paths
        let missing = vec![dir.join("nonexistent1"), dir.join("nonexistent2")];
        assert_eq!(super::detect_diff_tool(&missing), None);

        if let Err(e) = std::fs::remove_dir_all(&dir) {
            eprintln!("cleanup error: {e}");
        }
    }

    #[test]
    fn edit_watcher_emits_debounced_event() {
        let dir = unique_temp_dir("watcher-test");
        let run_dir = dir.join("run1");
        let session_dir = run_dir.join("7");
        std::fs::create_dir_all(&session_dir).expect("create session dir");
        let target_file = session_dir.join("doc.txt");
        std::fs::write(&target_file, b"initial content").expect("write initial");

        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = super::EditWatcher::start_with_debounce(
            run_dir.clone(),
            std::time::Duration::from_millis(50),
            move |session_id, path| match tx.send((session_id, path)) {
                Ok(_) => {}
                Err(e) => eprintln!("send err: {e}"),
            },
        );
        let watcher = match watcher {
            Ok(w) => w,
            Err(e) => panic!("failed to start watcher: {e}"),
        };

        // Sleep briefly to ensure FSEvents is live
        std::thread::sleep(std::time::Duration::from_millis(100));

        // Write modified content
        std::fs::write(&target_file, b"updated content").expect("write modified");

        let event = rx.recv_timeout(std::time::Duration::from_secs(3));
        assert!(event.is_ok(), "expected to receive debounced event");
        let (session_id, path) = match event {
            Ok((id, p)) => (id, p),
            Err(e) => panic!("failed to receive event: {e}"),
        };
        assert_eq!(session_id, macsftp_core::EditSessionId(7));
        // The watcher reports paths built from its configured root, not the
        // FSEvents-resolved path, so they compare equal to edit session paths.
        let expected_path = run_dir
            .join("7")
            .join("doc.txt")
            .to_string_lossy()
            .to_string();
        assert_eq!(path, expected_path);

        drop(watcher);
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            eprintln!("cleanup error: {e}");
        }
    }
    /// A fresh fixture directory, unique per test so parallel runs do not share it.
    fn quarantine_fixture(label: &str) -> (std::path::PathBuf, LocalPath) {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "macsftp-quarantine-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        (
            dir.clone(),
            LocalPath::new(dir.to_string_lossy().into_owned()),
        )
    }

    #[test]
    fn quarantine_command_writes_the_launch_services_attribute() {
        let command = build_quarantine_command("/tmp/script.sh");
        assert_eq!(command.get_program(), "/usr/bin/xattr");
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.len(), 4, "{args:?}");
        assert_eq!(args[0], "-w");
        assert_eq!(args[1], "com.apple.quarantine");
        assert!(args[2].starts_with("0083;"), "flag field: {:?}", args[2]);
        assert!(args[2].contains(";macSFTP;"), "agent field: {:?}", args[2]);
        assert_eq!(args[3], "/tmp/script.sh");
    }

    #[test]
    fn only_regular_files_with_an_execute_bit_count_as_executable() {
        let (dir, base) = quarantine_fixture("kind");
        let plain = base.join("note.txt");
        std::fs::write(plain.as_str(), b"hi").expect("write plain");
        assert!(!is_executable_file(&plain), "a data file is not executable");

        let script = base.join("run.sh");
        std::fs::write(script.as_str(), b"#!/bin/sh\n").expect("write script");
        std::fs::set_permissions(script.as_str(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");
        assert!(
            is_executable_file(&script),
            "a script with +x is executable"
        );

        // A directory is traversable, which is not the same as runnable.
        assert!(
            !is_executable_file(&base),
            "a directory is never an executable download"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_downloaded_executable_gets_quarantined_once() {
        let (dir, base) = quarantine_fixture("mark");
        let script = base.join("run.command");
        std::fs::write(script.as_str(), b"#!/bin/sh\necho hi\n").expect("write script");
        std::fs::set_permissions(script.as_str(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");

        let marked = quarantine_executable_download(&script).expect("mark the download");
        assert!(marked, "an executable download is marked");
        let again = quarantine_executable_download(&script).expect("second mark is a no-op");
        assert!(!again, "the attribute is not rewritten once present");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A path whose components start with `-` still gets marked correctly:
    /// the attribute call is handed a canonical absolute path, so `xattr` can
    /// never read part of the path as an option.
    #[test]
    fn a_path_with_dash_components_is_marked_correctly() {
        let (dir, base) = quarantine_fixture("dash");
        let dashed = base.join("-dashed");
        std::fs::create_dir_all(dashed.as_str()).expect("dashed dir");
        let script = dashed.join("-run.sh");
        std::fs::write(script.as_str(), b"#!/bin/sh\n").expect("write script");
        std::fs::set_permissions(script.as_str(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");

        let marked = quarantine_executable_download(&script).expect("mark the download");
        assert!(marked, "a dashed path is still marked");

        let status = std::process::Command::new("/usr/bin/xattr")
            .arg("-p")
            .arg("com.apple.quarantine")
            .arg(script.as_str())
            .output()
            .expect("query the attribute");
        assert!(
            status.status.success(),
            "the attribute landed on the intended file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// None of these needs an execute bit to run something once opened, so the
    /// mode alone is not enough to decide.
    #[test]
    fn a_launchable_download_without_an_execute_bit_is_quarantined() {
        let (dir, base) = quarantine_fixture("launchable");
        for name in [
            "setup.terminal",
            "installer.PKG",
            "image.dmg",
            "bundle.zip",
            "source.tar.gz",
            "link.fileloc",
            "script.scpt",
            "tool.jar",
        ] {
            let file = base.join(name);
            std::fs::write(file.as_str(), b"payload").expect("write launchable file");
            std::fs::set_permissions(file.as_str(), std::fs::Permissions::from_mode(0o644))
                .expect("clear execute bits");
            assert!(
                quarantine_executable_download(&file).expect("mark the download"),
                "{name} must be quarantined"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plain_download_is_left_alone() {
        let (dir, base) = quarantine_fixture("plain");
        let document = base.join("report.pdf");
        std::fs::write(document.as_str(), b"%PDF-1.4").expect("write document");

        let marked = quarantine_executable_download(&document).expect("no-op on a document");
        assert!(
            !marked,
            "a document is not quarantined: it has nothing to launch"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notification_command_passes_sanitized_argv_without_interpolation() {
        let cmd = super::build_notification_command(
            "-Upload\u{202E} Complete\n",
            "\"quoted\" \t 3 items\x00 finished",
        );
        assert_eq!(cmd.get_program(), "/usr/bin/osascript");
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "-e",
                "on run argv",
                "-e",
                "display notification (item 2 of argv) with title (item 1 of argv)",
                "-e",
                "end run",
                "--",
                "-Upload Complete",
                "\"quoted\" 3 items finished",
            ]
        );
    }
}
