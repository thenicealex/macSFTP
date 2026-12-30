use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop};

mod directory_search;
pub use directory_search::*;
mod file_compare;
pub use file_compare::*;
mod file_preview;
pub use file_preview::*;
mod permissions;
pub use permissions::*;
mod remote_edit;
pub use remote_edit::*;
mod transfer_exclude;
pub use transfer_exclude::*;
mod connection_display;
pub use connection_display::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TabId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct WindowSessionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SessionId(pub u64);

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct TransferId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TransferPlanId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TrustRequestId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ConflictRequestId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct KeyboardInteractiveRequestId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ProfileId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Timestamp(pub SystemTime);

impl Timestamp {
    pub fn unix_epoch() -> Self {
        Self(UNIX_EPOCH)
    }

    pub fn from_secs_since_epoch(seconds: u64) -> Self {
        // Clamp to the maximum representable Unix `SystemTime` (`i64::MAX`
        // seconds on POSIX/macOS) so untrusted or synthetic timestamps never
        // panic on `SystemTime` addition overflow.
        let clamped = seconds.min(i64::MAX as u64);
        let time = UNIX_EPOCH
            .checked_add(Duration::from_secs(clamped))
            .unwrap_or(UNIX_EPOCH);
        Self(time)
    }

    /// Build a `Timestamp` from a `SystemTime` (e.g. a file mtime).
    /// Sub-second truncation or serialization collapses times before the Unix
    /// epoch to the epoch.
    pub fn from_system_time(time: SystemTime) -> Self {
        Self(time)
    }

    /// Truncate to whole seconds since the Unix epoch, discarding any
    /// sub-second component. SFTP servers report mtime at whole-second
    /// precision, so a snapshot derived from a local file's `SystemTime`
    /// (which carries nanoseconds) must be truncated to that granularity
    /// before it can be compared against a server listing without spurious
    /// divergence. Times before the epoch collapse to the epoch.
    pub fn truncated_to_secs(self) -> Self {
        let seconds = self
            .0
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        Self::from_secs_since_epoch(seconds)
    }
}

impl Default for Timestamp {
    fn default() -> Self {
        Self::unix_epoch()
    }
}

/// `SystemTime` has no built-in serde support, so we round-trip through a
/// signed Unix timestamp (seconds). Epoch-relative arithmetic keeps this
/// independent of platform time representations.
impl Serialize for Timestamp {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let seconds = self
            .0
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0);
        serializer.serialize_i64(seconds)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let seconds = i64::deserialize(deserializer)?;
        Ok(Self::from_secs_since_epoch(seconds.max(0) as u64))
    }
}

/// Characters that must never reach a user-visible name: C0/C1 controls and
/// the Unicode bidirectional formatting characters that can make a name
/// render differently from what is on disk (the "Trojan Source" class of
/// spoofing). Used to filter text typed into the UI as well as to reject
/// server-supplied names that would otherwise land on the local filesystem.
pub fn is_bidi_or_control(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{200E}' | '\u{200F}' | '\u{061C}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
        )
}

/// Validate that `path` is an absolute path to a macSFTP temporary transfer
/// file (`*.macsftp-part-<digits>` in the final path component, with no `..`
/// traversal, backslash, NUL, or control/Bidi characters).
///
/// Single source of truth shared by `storage` (`ResidualTempFile::load`),
/// `sftp` (`cleanup_local_temp`, `RemoveRemoteTempFile`), and `app`
/// (`reconcile_local_residual_temps` and remote residual cleanup dispatch).
pub fn is_valid_residual_temp_path(path: &str) -> bool {
    path.starts_with('/') && is_valid_temp_path_with_optional_probe(path, false)
}

/// Like [`is_valid_residual_temp_path`], also permitting the `.commit-probe`
/// suffix used by remote hardlink capability verification. Relative paths are
/// allowed here because in-flight remote temp cleanup resolves destinations
/// against the remote session's working directory.
pub fn is_valid_transfer_temp_path(path: &str) -> bool {
    is_valid_temp_path_with_optional_probe(path, true)
}

fn is_valid_temp_path_with_optional_probe(path: &str, allow_probe: bool) -> bool {
    if path.is_empty()
        || path.ends_with('/')
        || path.contains('\0')
        || path.contains('\\')
        || path.chars().any(is_bidi_or_control)
        || path.split('/').any(|component| component == "..")
    {
        return false;
    }
    let Some(file_name) = path.rsplit('/').next() else {
        return false;
    };
    if !file_name.starts_with('.') {
        return false;
    }
    let Some((prefix, suffix)) = file_name.rsplit_once(".macsftp-part-") else {
        return false;
    };
    if prefix.len() < 2 {
        return false;
    }
    let digits = if allow_probe {
        suffix.strip_suffix(".commit-probe").unwrap_or(suffix)
    } else {
        suffix
    };
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LocalPath(String);

impl LocalPath {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Parent directory, or `None` at the filesystem root.
    pub fn parent(&self) -> Option<Self> {
        parent_path(&self.0).map(Self)
    }

    /// Join a single path component (not a multi-segment path).
    pub fn join(&self, name: &str) -> Self {
        Self(join_path_component(&self.0, name))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct RemotePath(String);

impl RemotePath {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Parent directory, or `None` at the filesystem root.
    pub fn parent(&self) -> Option<Self> {
        parent_path(&self.0).map(Self)
    }

    /// Join a single path component (not a multi-segment path).
    pub fn join(&self, name: &str) -> Self {
        Self(join_path_component(&self.0, name))
    }

    /// Resolve a symlink target read from this path against its own directory.
    ///
    /// `readlink` returns the target exactly as stored: absolute, or relative
    /// to the link's directory. This is a purely lexical join, so it is only
    /// trustworthy when the target has no `..`: a `..` must be resolved against
    /// the server's real parent directory, which may differ from the logical
    /// path when that path itself passes through a symlink. The sftp actor
    /// therefore uses this only as a fallback when the server has no
    /// `REALPATH`, and only after rejecting targets that contain `..`. It is
    /// not a substitute for a server-side canonicalization.
    pub fn resolve_link_target(&self, target: &str) -> Self {
        if target.starts_with('/') {
            Self(normalize_remote_path(target))
        } else {
            let parent = self.parent().unwrap_or_else(|| Self::new("/"));
            Self(normalize_remote_path(&format!(
                "{}/{}",
                parent.0.trim_end_matches('/'),
                target
            )))
        }
    }
}

/// Lexically normalize an absolute POSIX-style path: collapse duplicate
/// slashes and resolve `.` / `..` without touching the filesystem.
fn normalize_remote_path(path: &str) -> String {
    let mut components: Vec<&str> = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            other => components.push(other),
        }
    }
    format!("/{}", components.join("/"))
}

/// Shared parent logic for slash-separated absolute paths.
/// `/a/b` → `/a`, `/a` → `/`, `/` → None.
fn parent_path(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rfind('/') {
        Some(0) => Some("/".to_string()),
        Some(index) => {
            let parent = trimmed[..index].trim_end_matches('/');
            if parent.is_empty() {
                Some("/".to_string())
            } else {
                Some(parent.to_string())
            }
        }
        None => None,
    }
}

fn join_path_component(parent: &str, name: &str) -> String {
    let name = name.trim_matches('/');
    let trimmed_parent = parent.trim_end_matches('/');
    if name.is_empty() {
        if trimmed_parent.is_empty() {
            "/".to_string()
        } else {
            trimmed_parent.to_string()
        }
    } else if trimmed_parent.is_empty() {
        format!("/{name}")
    } else {
        format!("{trimmed_parent}/{name}")
    }
}

/// Physical layout slot in the dual-pane workspace, orthogonal to [`FsSide`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneSlot {
    #[default]
    Left,
    Right,
}

impl PaneSlot {
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

/// Operation target backend for unified file ops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsSide {
    Local,
    Remote,
}

/// Pins an Fs op/event to a tab and its monotonic endpoint generation so stale
/// completions after reconnect or in-place target switches are rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsScope {
    Local { tab_id: TabId, read_epoch: u64 },
    Remote { tab_id: TabId, session_epoch: u64 },
}

impl FsScope {
    pub fn tab_id(&self) -> TabId {
        match self {
            Self::Local { tab_id, .. } | Self::Remote { tab_id, .. } => *tab_id,
        }
    }

    pub fn read_epoch(&self) -> Option<u64> {
        match self {
            Self::Local { read_epoch, .. } => Some(*read_epoch),
            Self::Remote { .. } => None,
        }
    }

    pub fn session_epoch(&self) -> Option<u64> {
        match self {
            Self::Local { .. } => None,
            Self::Remote { session_epoch, .. } => Some(*session_epoch),
        }
    }

    pub fn side(&self) -> FsSide {
        match self {
            Self::Local { .. } => FsSide::Local,
            Self::Remote { .. } => FsSide::Remote,
        }
    }
}

/// Path typed by backend so side and path kind stay a single source of truth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsPath {
    Local(LocalPath),
    Remote(RemotePath),
}

impl FsPath {
    pub fn as_local(&self) -> Option<&LocalPath> {
        match self {
            Self::Local(path) => Some(path),
            Self::Remote(_) => None,
        }
    }

    pub fn as_remote(&self) -> Option<&RemotePath> {
        match self {
            Self::Local(_) => None,
            Self::Remote(path) => Some(path),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Local(path) => path.as_str(),
            Self::Remote(path) => path.as_str(),
        }
    }

    pub fn parent(&self) -> Option<Self> {
        match self {
            Self::Local(path) => path.parent().map(Self::Local),
            Self::Remote(path) => path.parent().map(Self::Remote),
        }
    }

    pub fn join(&self, name: &str) -> Self {
        match self {
            Self::Local(path) => Self::Local(path.join(name)),
            Self::Remote(path) => Self::Remote(path.join(name)),
        }
    }

    pub fn side(&self) -> FsSide {
        match self {
            Self::Local(_) => FsSide::Local,
            Self::Remote(_) => FsSide::Remote,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsEntryRef {
    pub path: FsPath,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsOp {
    Delete {
        entries: Vec<FsEntryRef>,
    },
    Rename {
        from: FsPath,
        to: FsPath,
    },
    CreateDirectory {
        parent: FsPath,
        name: String,
    },
    SetPermissions {
        entries: Vec<FsEntryRef>,
        mode: u32,
        recursive: bool,
    },
}

/// Unified create/rename/delete command (phase 1). Read paths stay on the
/// existing `ReadLocalDir` / `ReadRemoteDir` commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsCommand {
    pub scope: FsScope,
    pub op: FsOp,
}

impl FsOp {
    /// Directory listing that should refresh after a successful mutation.
    pub fn refresh_path(&self) -> Option<FsPath> {
        match self {
            Self::Delete { entries } | Self::SetPermissions { entries, .. } => {
                entries.first().and_then(|entry| entry.path.parent())
            }
            Self::Rename { from, .. } => from.parent(),
            Self::CreateDirectory { parent, .. } => Some(parent.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct SecretRef(String);

impl SecretRef {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Build a `SecretRef` that resolves to a Keychain entry for the given
    /// profile and secret kind. The actual secret is written to (and read
    /// from) the macOS Keychain; this is only the handle. The Keychain
    /// backend lives in `macsftp_storage::keychain` (architecture §11).
    pub fn keychain_ref(profile_id: ProfileId, kind: &str) -> Self {
        Self::new(format!("keychain:macsftp:{}:{}", profile_id.0, kind))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserFacingError {
    pub code: ErrorCode,
    pub title: String,
    pub message: String,
    pub detail: Option<String>,
    pub retryable: bool,
}

impl UserFacingError {
    pub fn new(code: ErrorCode, title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code,
            title: title.into(),
            message: message.into(),
            detail: None,
            retryable: false,
        }
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    AuthFailed,
    HostKeyMismatch,
    LocalNetworkPermissionDenied,
    PermissionDenied,
    FileExists,
    NotFound,
    UnsupportedSymlink,
    /// Remote sockets, FIFOs, and device nodes have no file content to transfer.
    UnsupportedFileType,
    MetadataPreservationFailed,
    ChannelClosed,
    /// Mid-session loss: no inbound traffic for ~60s (keepalive gave up).
    NetworkTimeout,
    /// Mid-session loss: any other local transport failure.
    NetworkError,
    /// Mid-session loss: the server sent an SSH DISCONNECT message.
    ServerDisconnected,
    Cancelled,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionProfile {
    pub id: ProfileId,
    pub revision: u64,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,
    #[serde(default)]
    pub route: ConnectionRoute,
    pub default_remote_path: Option<RemotePath>,
}

impl ConnectionProfile {
    pub fn new(
        id: ProfileId,
        name: impl Into<String>,
        host: impl Into<String>,
        username: impl Into<String>,
        auth: AuthMethod,
    ) -> Self {
        Self {
            id,
            revision: 1,
            name: name.into(),
            host: host.into(),
            port: 22,
            username: username.into(),
            auth,
            route: ConnectionRoute::Direct,
            default_remote_path: None,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ConnectionRoute {
    #[default]
    Direct,
    JumpHost {
        profile_id: ProfileId,
    },
    ProxyCommand {
        command: String,
    },
}

impl std::fmt::Debug for ConnectionRoute {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Direct => formatter.write_str("Direct"),
            Self::JumpHost { profile_id } => formatter
                .debug_struct("JumpHost")
                .field("profile_id", profile_id)
                .finish(),
            Self::ProxyCommand { .. } => formatter.write_str("ProxyCommand(<redacted>)"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthMethod {
    Password {
        secret_ref: SecretRef,
    },
    /// Private-key auth with an explicit three-state passphrase:
    ///
    /// 1. `has_passphrase: false` — the key is not encrypted;
    /// 2. `has_passphrase: true, passphrase_ref: None` — the key needs a
    ///    passphrase but it is not remembered (entered once per session);
    /// 3. `has_passphrase: true, passphrase_ref: Some` — the passphrase is
    ///    remembered in the Keychain under that ref.
    PrivateKey {
        key_path: LocalPath,
        /// Defaults to false so pre-tri-state files (which spelled this
        /// state as `remember_passphrase`) still deserialize.
        #[serde(default)]
        has_passphrase: bool,
        passphrase_ref: Option<SecretRef>,
    },
    KeyboardInteractive,
    SshAgent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        socket_path: Option<LocalPath>,
    },
}

impl AuthMethod {
    pub fn kind(&self) -> AuthMethodKind {
        match self {
            Self::Password { .. } => AuthMethodKind::Password,
            Self::PrivateKey { .. } => AuthMethodKind::PrivateKey,
            Self::KeyboardInteractive => AuthMethodKind::KeyboardInteractive,
            Self::SshAgent { .. } => AuthMethodKind::SshAgent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AuthMethodKind {
    Password,
    PrivateKey,
    KeyboardInteractive,
    SshAgent,
}

/// Everything needed to open one SSH connection, including the secret.
/// Secrets live in memory only for the connection attempt and are
/// zeroized on drop; they must never be logged, persisted to plain
/// files, or embedded in errors.
///
/// The UI collects these in the connect form and sends them with
/// `ConnectCommand`. When the user saves a profile, the secret is also
/// persisted to the macOS Keychain (keyed by the profile's `SecretRef`)
/// so it can be restored later; `Debug` is manually implemented to redact
/// auth.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct ConnectionSettings {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthCredential,
    pub route: ResolvedConnectionRoute,
}

#[derive(Clone, Default, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub enum ResolvedConnectionRoute {
    #[default]
    Direct,
    JumpHost {
        settings: Box<ConnectionSettings>,
    },
    ProxyCommand {
        command: String,
    },
}

impl ResolvedConnectionRoute {
    pub fn persisted_shape(&self) -> ConnectionRoute {
        match self {
            Self::Direct => ConnectionRoute::Direct,
            // A settings-only manual connection cannot manufacture a stable
            // saved profile reference. ProfileStore replaces this shape from
            // its ProfileSaveRequest when saving an editor draft.
            Self::JumpHost { .. } => ConnectionRoute::Direct,
            Self::ProxyCommand { command } => ConnectionRoute::ProxyCommand {
                command: command.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct ConnectionKey {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub identity: ConnectionPoolIdentity,
}

impl ConnectionKey {
    pub fn new(settings: &ConnectionSettings, identity: ConnectionPoolIdentity) -> Self {
        Self {
            host: settings.host.clone(),
            port: settings.port,
            username: settings.username.clone(),
            identity,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub enum AuthCredential {
    Password {
        password: String,
    },
    PrivateKey {
        key_path: String,
        passphrase: Option<String>,
    },
    KeyboardInteractive,
    SshAgent {
        socket_path: Option<String>,
    },
}

impl std::fmt::Debug for ConnectionSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConnectionSettings")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("auth", &"<redacted>")
            .field("route", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AuthFingerprint {
    pub method: AuthMethodKind,
    pub secret_ref: Option<SecretRef>,
    pub private_key_path_hash: Option<String>,
    pub profile_revision: u64,
    pub saved_profile_id: Option<ProfileId>,
    pub jump_profile_revision: Option<(ProfileId, u64)>,
}

impl AuthFingerprint {
    pub fn password(secret_ref: SecretRef, profile_revision: u64) -> Self {
        Self {
            method: AuthMethodKind::Password,
            secret_ref: Some(secret_ref),
            private_key_path_hash: None,
            profile_revision,
            saved_profile_id: None,
            jump_profile_revision: None,
        }
    }

    pub fn private_key(
        private_key_path_hash: impl Into<String>,
        passphrase_ref: Option<SecretRef>,
        profile_revision: u64,
    ) -> Self {
        Self {
            method: AuthMethodKind::PrivateKey,
            secret_ref: passphrase_ref,
            private_key_path_hash: Some(private_key_path_hash.into()),
            profile_revision,
            saved_profile_id: None,
            jump_profile_revision: None,
        }
    }

    pub fn keyboard_interactive(profile_revision: u64) -> Self {
        Self {
            method: AuthMethodKind::KeyboardInteractive,
            secret_ref: None,
            private_key_path_hash: None,
            profile_revision,
            saved_profile_id: None,
            jump_profile_revision: None,
        }
    }

    pub fn ssh_agent(profile_revision: u64) -> Self {
        Self {
            method: AuthMethodKind::SshAgent,
            secret_ref: None,
            private_key_path_hash: None,
            profile_revision,
            saved_profile_id: None,
            jump_profile_revision: None,
        }
    }

    pub fn with_saved_profile(mut self, profile_id: ProfileId) -> Self {
        self.saved_profile_id = Some(profile_id);
        self
    }

    pub fn with_jump_profile(mut self, profile_id: ProfileId, revision: u64) -> Self {
        self.jump_profile_revision = Some((profile_id, revision));
        self
    }
}

/// Non-secret identity used to decide whether an established SSH connection
/// can be reused. Saved profiles use only persisted credential references and
/// their revision; one-off connections are scoped to the UI-allocated session
/// and never share a physical connection across attempts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConnectionPoolIdentity {
    Saved(AuthFingerprint),
    Ephemeral(SessionId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeBridgeConfig {
    pub command_channel_capacity: usize,
    pub event_channel_capacity: usize,
    pub transfer_progress_hz: u8,
    pub shutdown_timeout: Duration,
}

impl Default for RuntimeBridgeConfig {
    fn default() -> Self {
        Self {
            command_channel_capacity: 256,
            event_channel_capacity: 1024,
            transfer_progress_hz: 10,
            shutdown_timeout: Duration::from_secs(3),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandDispatchError {
    ChannelFull,
    ChannelClosed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEventScope {
    pub tab_id: TabId,
    pub session_id: SessionId,
    pub session_epoch: u64,
}

impl RemoteEventScope {
    pub fn new(tab_id: TabId, session_id: SessionId, session_epoch: u64) -> Self {
        Self {
            tab_id,
            session_id,
            session_epoch,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AppState {
    pub left: PaneTabStore,
    pub right: PaneTabStore,
    pub focused_slot: PaneSlot,
    pub modals: ModalStore,
    // Deliberately no `SessionId` counter: `AppState` is per window, and a
    // `SessionId` also forms a manual connection's pool identity. A
    // per-window counter would hand two windows the same id and silently
    // reuse one authenticated physical SSH connection across independent
    // credentials. The process-wide allocator lives in the app resources.
}

impl AppState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pane(&self, slot: PaneSlot) -> &PaneTabStore {
        match slot {
            PaneSlot::Left => &self.left,
            PaneSlot::Right => &self.right,
        }
    }

    pub fn pane_mut(&mut self, slot: PaneSlot) -> &mut PaneTabStore {
        match slot {
            PaneSlot::Left => &mut self.left,
            PaneSlot::Right => &mut self.right,
        }
    }

    pub fn active_tab(&self, slot: PaneSlot) -> Option<&PaneTabState> {
        self.pane(slot).active_tab()
    }

    pub fn active_tab_mut(&mut self, slot: PaneSlot) -> Option<&mut PaneTabState> {
        self.pane_mut(slot).active_tab_mut()
    }

    pub fn focused_tab(&self) -> Option<&PaneTabState> {
        self.active_tab(self.focused_slot)
    }

    pub fn focused_tab_mut(&mut self) -> Option<&mut PaneTabState> {
        self.active_tab_mut(self.focused_slot)
    }

    pub fn opposite_tab(&self) -> Option<&PaneTabState> {
        self.active_tab(self.focused_slot.opposite())
    }

    pub fn opposite_tab_mut(&mut self) -> Option<&mut PaneTabState> {
        self.active_tab_mut(self.focused_slot.opposite())
    }

    pub fn find_tab(&self, tab_id: TabId) -> Option<&PaneTabState> {
        self.left
            .find_tab(tab_id)
            .or_else(|| self.right.find_tab(tab_id))
    }

    pub fn find_tab_mut(&mut self, tab_id: TabId) -> Option<&mut PaneTabState> {
        if self.left.find_tab(tab_id).is_some() {
            self.left.find_tab_mut(tab_id)
        } else {
            self.right.find_tab_mut(tab_id)
        }
    }

    pub fn locate_tab(&self, tab_id: TabId) -> Option<(PaneSlot, &PaneTabState)> {
        if let Some(tab) = self.left.find_tab(tab_id) {
            Some((PaneSlot::Left, tab))
        } else {
            self.right
                .find_tab(tab_id)
                .map(|tab| (PaneSlot::Right, tab))
        }
    }

    pub fn locate_tab_slot(&self, tab_id: TabId) -> Option<PaneSlot> {
        if self.left.find_tab(tab_id).is_some() {
            Some(PaneSlot::Left)
        } else if self.right.find_tab(tab_id).is_some() {
            Some(PaneSlot::Right)
        } else {
            None
        }
    }

    pub fn slot_of_active_tab(&self, tab_id: TabId) -> Option<PaneSlot> {
        if self.left.active_tab_id() == Some(tab_id) {
            Some(PaneSlot::Left)
        } else if self.right.active_tab_id() == Some(tab_id) {
            Some(PaneSlot::Right)
        } else {
            None
        }
    }

    pub fn is_visible_active_tab(&self, tab_id: TabId) -> bool {
        self.slot_of_active_tab(tab_id).is_some()
    }

    pub fn all_tabs(&self) -> impl Iterator<Item = &PaneTabState> {
        self.left.tabs().iter().chain(self.right.tabs().iter())
    }

    pub fn all_tabs_mut(&mut self) -> impl Iterator<Item = &mut PaneTabState> {
        self.left.tabs_mut().chain(self.right.tabs_mut())
    }

    /// Close `tab_id` while enforcing the non-empty pane invariant:
    /// - If `tab_id` is the sole `Empty` tab in its pane, this is a no-op and
    ///   returns `None`.
    /// - Otherwise removes `tab_id` and, if that pane became empty, atomically
    ///   inserts and activates a fresh `Empty` tab with `fallback_tab_id`
    ///   (never reusing the closed `tab_id`).
    pub fn close_tab(&mut self, tab_id: TabId, fallback_tab_id: TabId) -> Option<PaneTabState> {
        let slot = self.locate_tab_slot(tab_id)?;
        let pane = self.pane_mut(slot);
        if pane.tabs().len() == 1 && pane.find_tab(tab_id).is_some_and(PaneTabState::is_empty) {
            return None;
        }
        let removed = pane.close_tab(tab_id)?;
        if pane.is_empty() {
            debug_assert_ne!(
                fallback_tab_id, tab_id,
                "replacement Empty tab must allocate a fresh TabId"
            );
            pane.open_and_activate_tab(PaneTabState::new_empty(fallback_tab_id));
        }
        Some(removed)
    }

    /// Move `tab_id` to `target_slot` without changing its `TabId` or session
    /// state, preserving the non-empty source-pane invariant:
    /// - Returns `false` (no-op) if `tab_id` does not exist, is already in
    ///   `target_slot`, or is the sole `Empty` tab in its source pane.
    /// - Otherwise removes `tab_id` from its source pane, inserts a fresh
    ///   `Empty` tab (`fallback_tab_id`) if the source pane became empty, and
    ///   opens + activates the moved tab in `target_slot`.
    pub fn move_tab_to_slot(
        &mut self,
        tab_id: TabId,
        target_slot: PaneSlot,
        fallback_tab_id: TabId,
    ) -> bool {
        let Some(source_slot) = self.locate_tab_slot(tab_id) else {
            return false;
        };
        if source_slot == target_slot {
            return false;
        }
        let source_pane = self.pane_mut(source_slot);
        if source_pane.tabs().len() == 1
            && source_pane
                .find_tab(tab_id)
                .is_some_and(PaneTabState::is_empty)
        {
            return false;
        }
        let Some(moved) = source_pane.close_tab(tab_id) else {
            return false;
        };
        if source_pane.is_empty() {
            debug_assert_ne!(
                fallback_tab_id, tab_id,
                "replacement Empty tab must allocate a fresh TabId"
            );
            source_pane.open_and_activate_tab(PaneTabState::new_empty(fallback_tab_id));
        }
        self.pane_mut(target_slot).open_and_activate_tab(moved);
        true
    }

    /// Swap the currently active left and right `PaneTabState` entries in place,
    /// keeping each tab's `TabId`, epochs, connection, sort, hidden-file state,
    /// history, and selection intact while updating both panes' active and MRU
    /// tracking.
    pub fn swap_active_tabs(&mut self) -> bool {
        let (Some(left_active_id), Some(right_active_id)) =
            (self.left.active_tab_id, self.right.active_tab_id)
        else {
            return false;
        };
        let Some(left_pos) = self
            .left
            .tabs
            .iter()
            .position(|tab| tab.id == left_active_id)
        else {
            return false;
        };
        let Some(right_pos) = self
            .right
            .tabs
            .iter()
            .position(|tab| tab.id == right_active_id)
        else {
            return false;
        };
        let (Some(left_tab), Some(right_tab)) = (
            self.left.tabs.get_mut(left_pos),
            self.right.tabs.get_mut(right_pos),
        ) else {
            return false;
        };
        std::mem::swap(left_tab, right_tab);

        self.left.recent_tabs.retain(|id| *id != left_active_id);
        self.left.active_tab_id = Some(right_active_id);
        self.left.touch_recent_tab(right_active_id);

        self.right.recent_tabs.retain(|id| *id != right_active_id);
        self.right.active_tab_id = Some(left_active_id);
        self.right.touch_recent_tab(left_active_id);
        true
    }

    pub fn accepts_remote_event(&self, scope: &RemoteEventScope) -> bool {
        self.left.accepts_remote_event(scope) || self.right.accepts_remote_event(scope)
    }

    /// Single entry point for the GPUI event drain task to check
    /// whether an event should be processed or dropped as stale.
    ///
    /// Remote-scoped events (directory listings, connection state
    /// changes, host key prompts) are checked against live tabs across
    /// both panes. Window events without a remote scope (tab lifecycle,
    /// local directory listings) are always accepted.
    pub fn should_accept_event(&self, event: &WindowEvent) -> bool {
        match event.remote_scope() {
            Some(scope) => self.accepts_remote_event(&scope),
            None => true,
        }
    }

    /// Remove all modals whose session binding no longer matches a
    /// live tab session in either pane. Should be called after tab close,
    /// reconnect, endpoint switch, or any state change that invalidates
    /// pending modal requests.
    ///
    /// Returns the removed modal requests so the caller can log or
    /// clean up runtime-side resources (e.g. reject trust request
    /// oneshot channels).
    pub fn drain_expired_modals(&mut self) -> Vec<ModalRequest> {
        let left = &self.left;
        let right = &self.right;
        let accepts = |scope: &RemoteEventScope| {
            left.accepts_remote_event(scope) || right.accepts_remote_event(scope)
        };
        let mut expired = Vec::new();
        self.modals.active.retain(|request| {
            let is_expired = match request {
                ModalRequest::HostKey(prompt) => !accepts(&RemoteEventScope::new(
                    prompt.tab_id,
                    prompt.session_id,
                    prompt.session_epoch,
                )),
                ModalRequest::KeyboardInteractive(prompt) => !accepts(&prompt.scope),
                ModalRequest::TransferConflict(_) => false,
            };
            if is_expired {
                expired.push(request.clone());
                false
            } else {
                true
            }
        });
        expired
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaneTabStore {
    tabs: Vec<PaneTabState>,
    active_tab_id: Option<TabId>,
    recent_tabs: Vec<TabId>,
}

impl PaneTabStore {
    pub fn tabs(&self) -> &[PaneTabState] {
        &self.tabs
    }

    pub fn tabs_mut(&mut self) -> impl Iterator<Item = &mut PaneTabState> {
        self.tabs.iter_mut()
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    pub fn active_tab_id(&self) -> Option<TabId> {
        self.active_tab_id
    }

    pub fn recent_tabs(&self) -> &[TabId] {
        &self.recent_tabs
    }

    pub fn find_tab(&self, tab_id: TabId) -> Option<&PaneTabState> {
        self.tabs.iter().find(|tab| tab.id == tab_id)
    }

    pub fn find_tab_mut(&mut self, tab_id: TabId) -> Option<&mut PaneTabState> {
        self.tabs.iter_mut().find(|tab| tab.id == tab_id)
    }

    pub fn active_tab(&self) -> Option<&PaneTabState> {
        self.active_tab_id
            .and_then(|active_tab_id| self.find_tab(active_tab_id))
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut PaneTabState> {
        let active_tab_id = self.active_tab_id?;
        self.find_tab_mut(active_tab_id)
    }

    /// Centralized stale event guard for this pane's tabs.
    ///
    /// Returns `true` if the event scope matches a live remote tab session:
    /// the tab must exist, be in `PaneTarget::Remote`, its `session_epoch`
    /// must match, and the connection state must reference the same `session_id`.
    pub fn accepts_remote_event(&self, scope: &RemoteEventScope) -> bool {
        match self.find_tab(scope.tab_id) {
            Some(tab) => tab.accepts_remote_event(scope),
            None => false,
        }
    }

    /// Add a tab without changing an existing active tab. The new tab is
    /// placed at the front of the recent order, as when restoring a session.
    pub fn open_tab(&mut self, tab: PaneTabState) {
        let tab_id = tab.id;
        if self.active_tab_id.is_none() {
            self.active_tab_id = Some(tab_id);
        }
        self.tabs.push(tab);
        self.touch_recent_tab(tab_id);
    }

    /// Add a tab and immediately activate it.
    pub fn open_and_activate_tab(&mut self, tab: PaneTabState) {
        let tab_id = tab.id;
        self.tabs.push(tab);
        self.active_tab_id = Some(tab_id);
        self.touch_recent_tab(tab_id);
    }

    /// Activate an existing tab, returning whether it was found.
    pub fn activate_tab(&mut self, tab_id: TabId) -> bool {
        if self.find_tab(tab_id).is_none() {
            return false;
        }
        self.active_tab_id = Some(tab_id);
        self.touch_recent_tab(tab_id);
        true
    }

    fn touch_recent_tab(&mut self, tab_id: TabId) {
        self.recent_tabs.retain(|id| *id != tab_id);
        self.recent_tabs.insert(0, tab_id);
    }

    /// Remove a tab from this pane store. After this, any late-arriving
    /// remote event for this tab is rejected by `accepts_remote_event`
    /// because the tab no longer exists.
    ///
    /// If the closed tab was active, the first remaining tab becomes active.
    /// Callers enforcing the non-empty dual-pane invariant should use
    /// [`AppState::close_tab`].
    pub fn close_tab(&mut self, tab_id: TabId) -> Option<PaneTabState> {
        let position = self.tabs.iter().position(|tab| tab.id == tab_id)?;
        let removed = self.tabs.remove(position);
        self.recent_tabs.retain(|id| *id != tab_id);

        if self.active_tab_id == Some(tab_id) {
            self.active_tab_id = self.tabs.first().map(|tab| tab.id);
        }
        if let Some(active_tab_id) = self.active_tab_id {
            self.touch_recent_tab(active_tab_id);
        }

        Some(removed)
    }
}

#[derive(Debug)]
pub enum IdMatcher<'a> {
    Empty,
    Contiguous(u64, u64),
    Sorted(&'a [TransferId]),
    Set(std::collections::HashSet<TransferId>),
}

impl<'a> IdMatcher<'a> {
    pub fn new(ids: &'a [TransferId]) -> Self {
        if ids.is_empty() {
            return IdMatcher::Empty;
        }
        let first = ids[0].0;
        let last = ids[ids.len() - 1].0;
        let len = ids.len();
        if last >= first
            && (last - first) as usize == len - 1
            && (len <= 2 || ids.windows(2).all(|w| w[0].0 + 1 == w[1].0))
        {
            return IdMatcher::Contiguous(first, last);
        }
        if ids.windows(2).all(|w| w[0] <= w[1]) {
            IdMatcher::Sorted(ids)
        } else {
            IdMatcher::Set(ids.iter().copied().collect())
        }
    }

    #[inline]
    pub fn contains(&self, id: TransferId) -> bool {
        match self {
            IdMatcher::Empty => false,
            IdMatcher::Contiguous(first, last) => id.0 >= *first && id.0 <= *last,
            IdMatcher::Sorted(slice) => slice.binary_search(&id).is_ok(),
            IdMatcher::Set(set) => set.contains(&id),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            IdMatcher::Empty => 0,
            IdMatcher::Contiguous(first, last) => (*last - *first + 1) as usize,
            IdMatcher::Sorted(slice) => slice.len(),
            IdMatcher::Set(set) => set.len(),
        }
    }
}

fn plan_has_child(plan: &TransferPlan, transfer_id: TransferId) -> bool {
    let Some(&first) = plan.child_jobs.first() else {
        return false;
    };
    let Some(&last) = plan.child_jobs.last() else {
        return false;
    };
    // Plans built through `TransferStore::apply_event` keep `child_jobs`
    // strictly sorted, so both hits and misses resolve in O(log K) without
    // falling back to an O(K) linear scan when multiple plans interleave.
    if first <= last {
        if transfer_id < first || transfer_id > last {
            return false;
        }
        return plan.child_jobs.binary_search(&transfer_id).is_ok();
    }
    plan.child_jobs.contains(&transfer_id)
}

/// Minimum child-job count before a clean completed plan is compacted down to
/// its root summary job. Keeping smaller plans expanded preserves per-file
/// inspection and existing small-plan tests.
pub const COMPACT_PLAN_CHILD_THRESHOLD: usize = 64;

/// Zero-allocation summary counts across visible transfer jobs for the drawer
/// header, status bar, and window chrome pill.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransferSummaryCounts {
    /// `Running | Planning | Cancelling | WaitingForConflictDecision`.
    pub active: usize,
    /// `Paused`.
    pub paused: usize,
    /// `Queued`.
    pub queued: usize,
    /// `Completed | Skipped`.
    pub completed: usize,
    /// `Failed`.
    pub failed: usize,
    pub has_retryable_failed: bool,
    /// `Running | Planning | Queued`.
    pub pausable: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TransferStore {
    pub plans: Vec<TransferPlan>,
    pub jobs: Vec<TransferJob>,
    pub pending_conflicts: Vec<ConflictRequest>,
    /// The plan that just reached a terminal state during the event being
    /// applied, if any.
    ///
    /// The reducer is the only place that knows when a plan's last job landed,
    /// so it records the transition here instead of leaving every observer to
    /// re-derive it. Re-deriving is what makes a directory transfer quadratic:
    /// thousands of child completions, each scanning the plan's job list.
    /// Cleared at the start of every `apply_event`, so it describes exactly one
    /// event.
    pub just_finished_plan: Option<TransferPlanId>,
}

fn is_terminal_or_cancelling(state: &TransferState) -> bool {
    matches!(
        state,
        TransferState::Cancelling
            | TransferState::Completed
            | TransferState::Skipped
            | TransferState::Failed { .. }
    )
}

impl TransferStore {
    pub fn find_plan(&self, plan_id: TransferPlanId) -> Option<&TransferPlan> {
        self.plans.iter().find(|plan| plan.id == plan_id)
    }

    pub fn find_job_index(&self, transfer_id: TransferId) -> Option<usize> {
        if let Ok(index) = self.jobs.binary_search_by_key(&transfer_id, |job| job.id) {
            return Some(index);
        }
        self.jobs.iter().position(|job| job.id == transfer_id)
    }

    pub fn find_job(&self, transfer_id: TransferId) -> Option<&TransferJob> {
        self.find_job_index(transfer_id).map(|i| &self.jobs[i])
    }

    pub fn find_job_mut(&mut self, transfer_id: TransferId) -> Option<&mut TransferJob> {
        self.find_job_index(transfer_id).map(|i| &mut self.jobs[i])
    }

    /// The plan a job belongs to: either its root or one of its published
    /// children. Used to scope a cancellation, so the runtime can reclaim the
    /// records of a plan that never reaches the transfer manager.
    pub fn plan_id_for_job(&self, transfer_id: TransferId) -> Option<TransferPlanId> {
        self.plans
            .iter()
            .find(|plan| plan.root_job_id == transfer_id || plan_has_child(plan, transfer_id))
            .map(|plan| plan.id)
    }

    pub fn find_conflict(&self, request_id: ConflictRequestId) -> Option<&ConflictRequest> {
        self.pending_conflicts
            .iter()
            .find(|conflict| conflict.id == request_id)
    }

    /// Apply one runtime transfer event at the process-wide state boundary.
    ///
    /// The reducer is deliberately idempotent: replaying an event must not
    /// duplicate plans, jobs, warnings, or conflicts. Window views observe
    /// this store but never replay runtime transfer events themselves.
    pub fn apply_event(&mut self, event: &TransferEvent, now: Timestamp) -> bool {
        self.just_finished_plan = None;
        match event {
            TransferEvent::PlanStarted(snapshot) => {
                self.insert_plan(snapshot.plan.clone()) | self.insert_job(snapshot.root_job.clone())
            }
            TransferEvent::PlanProgress(progress) => {
                let mut changed = false;
                let Some(plan) = self
                    .plans
                    .iter_mut()
                    .find(|plan| plan.id == progress.plan_id)
                else {
                    return false;
                };
                // A terminal plan can no longer be extended. A late progress
                // (e.g. a child streamed before an async planning failure)
                // must not resurrect or grow a finished plan.
                if matches!(
                    plan.state,
                    TransferPlanState::Completed
                        | TransferPlanState::Cancelled
                        | TransferPlanState::Failed { .. }
                ) {
                    return false;
                }
                if progress.planned_count > plan.planned_count {
                    plan.planned_count = progress.planned_count;
                    plan.total_bytes = progress.total_bytes;
                    changed = true;
                }
                let batch_strictly_ascending = progress
                    .child_jobs
                    .windows(2)
                    .all(|window| window[0].id < window[1].id);
                let is_monotonically_ascending = batch_strictly_ascending
                    && match (plan.child_jobs.last(), progress.child_jobs.first()) {
                        (Some(last_id), Some(first_new)) => first_new.id > *last_id,
                        (None, Some(_)) => true,
                        _ => false,
                    };
                if is_monotonically_ascending {
                    plan.child_jobs.reserve(progress.child_jobs.len());
                    for child_job in &progress.child_jobs {
                        plan.child_jobs.push(child_job.id);
                    }
                    changed = true;
                } else {
                    let to_add: Vec<TransferId> = {
                        let matcher = IdMatcher::new(&plan.child_jobs);
                        let mut seen_in_batch =
                            std::collections::HashSet::with_capacity(progress.child_jobs.len());
                        progress
                            .child_jobs
                            .iter()
                            .filter_map(|job| {
                                (!matcher.contains(job.id) && seen_in_batch.insert(job.id))
                                    .then_some(job.id)
                            })
                            .collect()
                    };
                    if !to_add.is_empty() {
                        plan.child_jobs.extend(to_add);
                        plan.child_jobs.sort_unstable();
                        changed = true;
                    }
                }
                let is_monotonically_ascending_jobs = batch_strictly_ascending
                    && match (self.jobs.last(), progress.child_jobs.first()) {
                        (Some(last_job), Some(first_new)) => first_new.id > last_job.id,
                        (None, Some(_)) => true,
                        _ => false,
                    };
                if is_monotonically_ascending_jobs {
                    if !progress.child_jobs.is_empty() {
                        self.jobs.reserve(progress.child_jobs.len());
                        for child_job in &progress.child_jobs {
                            self.jobs.push(child_job.clone());
                        }
                        changed = true;
                    }
                } else {
                    for child_job in &progress.child_jobs {
                        changed |= self.insert_job(child_job.clone());
                    }
                }
                changed
            }
            TransferEvent::PlanCompleted { plan_id } => {
                let Some(plan_index) = self.plans.iter().position(|plan| plan.id == *plan_id)
                else {
                    return false;
                };
                if matches!(
                    self.plans[plan_index].state,
                    TransferPlanState::Completed
                        | TransferPlanState::Cancelled
                        | TransferPlanState::Failed { .. }
                ) {
                    return false;
                }
                let root_job_id = self.plans[plan_index].root_job_id;
                let first_child_id = self.plans[plan_index].child_jobs.first().copied();
                let empty = first_child_id.is_none();
                let plan_state = if empty {
                    TransferPlanState::Completed
                } else {
                    TransferPlanState::Queued
                };
                let root_state = if empty {
                    TransferState::Completed
                } else {
                    TransferState::Queued
                };
                let mut changed = false;
                if self.plans[plan_index].state != plan_state {
                    self.plans[plan_index].state = plan_state;
                    changed = true;
                }
                if let Some(index) = self.find_job_index(root_job_id) {
                    let root_job = &mut self.jobs[index];
                    if root_job.state != root_state {
                        root_job.state = root_state;
                        changed = true;
                    }
                }
                // If every published child already reached a terminal state
                // before `PlanCompleted` arrived, finalize the plan now that
                // planning is closed.
                if let Some(child_id) = first_child_id {
                    changed |= self.finalize_plan_for_job(child_id);
                } else if changed {
                    self.just_finished_plan = Some(*plan_id);
                }
                changed
            }
            TransferEvent::PlanCancelled { plan_id } => self.set_plan_cancelled(*plan_id),
            TransferEvent::PlanPaused { plan_id } => self.set_plan_paused(*plan_id),
            TransferEvent::PlanResumed { plan_id } => self.set_plan_resumed(*plan_id),
            TransferEvent::PlanFailed { plan_id, error } => self.set_plan_terminal_state(
                *plan_id,
                TransferPlanState::Failed {
                    error: Box::new(error.clone()),
                },
                TransferState::Failed {
                    retryable: error.retryable,
                    error: Box::new(error.clone()),
                },
            ),
            TransferEvent::Running(snapshot) => {
                if let Some(job_index) = self.find_job_index(snapshot.job.id) {
                    let existing = &mut self.jobs[job_index];
                    if is_terminal_or_cancelling(&existing.state) {
                        return false;
                    }
                    let mut updated = snapshot.job.clone();
                    let mut merged_warnings = existing.warnings.clone();
                    for warning in &snapshot.job.warnings {
                        if !merged_warnings.contains(warning) {
                            merged_warnings.push(warning.clone());
                        }
                    }
                    updated.warnings = merged_warnings;
                    if *existing == updated {
                        false
                    } else {
                        *existing = updated;
                        true
                    }
                } else {
                    self.upsert_job(snapshot.job.clone())
                }
            }
            TransferEvent::Conflict(prompt) => {
                if let Some(job_index) = self.find_job_index(prompt.transfer_id)
                    && is_terminal_or_cancelling(&self.jobs[job_index].state)
                {
                    return false;
                }
                let waiting = self.set_job_state(
                    prompt.transfer_id,
                    TransferState::WaitingForConflictDecision {
                        plan_id: prompt.plan_id,
                        request_id: prompt.request_id,
                    },
                );
                let conflict = ConflictRequest::new(
                    prompt.request_id,
                    prompt.plan_id,
                    prompt.transfer_id,
                    prompt.source.clone(),
                    prompt.destination.clone(),
                    now,
                )
                .with_source_details(prompt.source_size, prompt.source_modified_at)
                .with_destination_details(prompt.destination_size, prompt.destination_modified_at);
                waiting | self.upsert_conflict(conflict)
            }
            TransferEvent::Progress(progress) => {
                let Some(job_index) = self.find_job_index(progress.transfer_id) else {
                    return false;
                };
                let job = &mut self.jobs[job_index];
                if is_terminal_or_cancelling(&job.state) {
                    return false;
                }
                let started_at = match job.state {
                    TransferState::Running { started_at, .. } => started_at,
                    _ => now,
                };
                let state = TransferState::Running {
                    bytes_done: progress.bytes_done,
                    bytes_total: progress.bytes_total,
                    started_at,
                };
                if job.state == state {
                    false
                } else {
                    job.state = state;
                    true
                }
            }
            TransferEvent::Warning(warning) => {
                let Some(job_index) = self.find_job_index(warning.transfer_id) else {
                    return false;
                };
                let job = &mut self.jobs[job_index];
                if job.warnings.contains(warning) {
                    false
                } else {
                    job.warnings.push(warning.clone());
                    true
                }
            }
            TransferEvent::JobPaused {
                transfer_id,
                bytes_done,
                bytes_total,
            } => {
                let Some(job_index) = self.find_job_index(*transfer_id) else {
                    return false;
                };
                if is_terminal_or_cancelling(&self.jobs[job_index].state) {
                    return false;
                }
                let state = TransferState::Paused {
                    bytes_done: *bytes_done,
                    bytes_total: *bytes_total,
                };
                let job = &mut self.jobs[job_index];
                if job.state == state {
                    false
                } else {
                    job.state = state;
                    true
                }
            }
            TransferEvent::Completed { transfer_id } => {
                self.set_transfer_terminal(*transfer_id, TransferState::Completed)
            }
            TransferEvent::Skipped { transfer_id } => {
                self.set_transfer_terminal(*transfer_id, TransferState::Skipped)
            }
            TransferEvent::Failed(failure) => self.set_transfer_terminal(
                failure.transfer_id,
                TransferState::Failed {
                    retryable: failure.error.retryable,
                    error: Box::new(failure.error.clone()),
                },
            ),
        }
    }

    pub fn mark_cancelling(&mut self, transfer_id: TransferId) -> bool {
        let Some(job_index) = self.find_job_index(transfer_id) else {
            return false;
        };
        let job = &mut self.jobs[job_index];
        if matches!(
            job.state,
            TransferState::Queued | TransferState::Running { .. } | TransferState::Paused { .. }
        ) {
            job.state = TransferState::Cancelling;
            true
        } else {
            false
        }
    }

    pub fn has_paused(&self) -> bool {
        self.plans
            .iter()
            .any(|plan| plan.state == TransferPlanState::Paused)
            || self
                .jobs
                .iter()
                .any(|job| matches!(job.state, TransferState::Paused { .. }))
    }

    fn set_plan_paused(&mut self, plan_id: TransferPlanId) -> bool {
        let Some(plan_index) = self.plans.iter().position(|plan| plan.id == plan_id) else {
            return false;
        };
        if matches!(
            self.plans[plan_index].state,
            TransferPlanState::Completed
                | TransferPlanState::Cancelled
                | TransferPlanState::Failed { .. }
        ) {
            return false;
        }
        let mut changed = false;
        if self.plans[plan_index].state != TransferPlanState::Paused {
            self.plans[plan_index].state = TransferPlanState::Paused;
            changed = true;
        }
        let root_job_id = self.plans[plan_index].root_job_id;
        let pause_job = |job: &mut TransferJob| -> bool {
            match job.state {
                TransferState::Queued | TransferState::Planning => {
                    job.state = TransferState::Paused {
                        bytes_done: 0,
                        bytes_total: None,
                    };
                    true
                }
                TransferState::Running {
                    bytes_done,
                    bytes_total,
                    ..
                } => {
                    job.state = TransferState::Paused {
                        bytes_done,
                        bytes_total,
                    };
                    true
                }
                TransferState::WaitingForConflictDecision { .. } => {
                    job.state = TransferState::Paused {
                        bytes_done: 0,
                        bytes_total: None,
                    };
                    true
                }
                _ => false,
            }
        };
        if self.plans[plan_index].child_jobs.is_empty() {
            if let Some(root_idx) = self.find_job_index(root_job_id) {
                changed |= pause_job(&mut self.jobs[root_idx]);
            }
        } else if let Some(range) = self.child_jobs_slice_range(plan_index) {
            if let Some(root_idx) = self.find_job_index(root_job_id) {
                changed |= pause_job(&mut self.jobs[root_idx]);
            }
            for job in &mut self.jobs[range] {
                changed |= pause_job(job);
            }
        } else {
            let matcher = IdMatcher::new(&self.plans[plan_index].child_jobs);
            for job in &mut self.jobs {
                if job.id == root_job_id || matcher.contains(job.id) {
                    changed |= pause_job(job);
                }
            }
        }
        let conflicts_before = self.pending_conflicts.len();
        self.pending_conflicts
            .retain(|conflict| conflict.plan_id != plan_id);
        if self.pending_conflicts.len() != conflicts_before {
            changed = true;
        }
        // Pausing is non-terminal and must never set `just_finished_plan`.
        changed
    }

    fn set_plan_resumed(&mut self, plan_id: TransferPlanId) -> bool {
        let Some(plan_index) = self.plans.iter().position(|plan| plan.id == plan_id) else {
            return false;
        };
        if self.plans[plan_index].state != TransferPlanState::Paused {
            return false;
        }
        let mut changed = true;
        self.plans[plan_index].state = if self.plans[plan_index].child_jobs.is_empty() {
            TransferPlanState::Planning
        } else {
            TransferPlanState::Queued
        };
        let root_job_id = self.plans[plan_index].root_job_id;
        let resume_job = |job: &mut TransferJob, is_planning_root: bool| -> bool {
            if matches!(job.state, TransferState::Paused { .. }) {
                job.state = if is_planning_root {
                    TransferState::Planning
                } else {
                    TransferState::Queued
                };
                true
            } else {
                false
            }
        };
        if self.plans[plan_index].child_jobs.is_empty() {
            if let Some(root_idx) = self.find_job_index(root_job_id) {
                changed |= resume_job(&mut self.jobs[root_idx], true);
            }
        } else if let Some(range) = self.child_jobs_slice_range(plan_index) {
            if let Some(root_idx) = self.find_job_index(root_job_id) {
                changed |= resume_job(&mut self.jobs[root_idx], false);
            }
            for job in &mut self.jobs[range] {
                changed |= resume_job(job, false);
            }
        } else {
            let matcher = IdMatcher::new(&self.plans[plan_index].child_jobs);
            for job in &mut self.jobs {
                if job.id == root_job_id || matcher.contains(job.id) {
                    changed |= resume_job(job, false);
                }
            }
        }
        changed
    }

    /// Transition a retryable failed job back to `Queued` so subsequent
    /// `Running`, `Progress`, `Conflict`, and terminal events for the same
    /// `TransferId` are accepted instead of dropped as late events.
    ///
    /// If the job belongs to a finalized `Failed` plan, re-open the plan (and
    /// its `Failed` root job) to `Queued` so `finalize_plan_for_job` can
    /// finalize the plan once the retried job finishes.
    ///
    /// For an empty `Failed` planning root job (`plan.child_jobs.is_empty()`),
    /// `TransferManager` starts a brand-new plan with a fresh `TransferPlanId`
    /// and `root_job_id` and emits no further events for the old id; remove the
    /// superseded failed plan and root job instead of wedging them in `Queued`.
    pub fn mark_retrying(&mut self, transfer_id: TransferId) -> bool {
        let Some(job_index) = self.find_job_index(transfer_id) else {
            return false;
        };
        if !matches!(
            self.jobs[job_index].state,
            TransferState::Failed {
                retryable: true,
                ..
            }
        ) {
            return false;
        }
        if let Some(plan_index) = self.plans.iter().position(|plan| {
            plan.root_job_id == transfer_id
                && plan.child_jobs.is_empty()
                && matches!(plan.state, TransferPlanState::Failed { .. })
        }) {
            let plan_id = self.plans[plan_index].id;
            self.plans.remove(plan_index);
            self.jobs.remove(job_index);
            self.pending_conflicts.retain(|conflict| {
                conflict.plan_id != plan_id && conflict.transfer_id != transfer_id
            });
            return true;
        }
        self.jobs[job_index].state = TransferState::Queued;
        if let Some(plan) = self
            .plans
            .iter_mut()
            .find(|plan| plan_has_child(plan, transfer_id))
            && matches!(plan.state, TransferPlanState::Failed { .. })
        {
            plan.state = TransferPlanState::Queued;
            let root_job_id = plan.root_job_id;
            if let Some(root_index) = self.find_job_index(root_job_id)
                && matches!(self.jobs[root_index].state, TransferState::Failed { .. })
            {
                self.jobs[root_index].state = TransferState::Queued;
            }
        }
        true
    }

    pub fn remove_conflict(&mut self, request_id: ConflictRequestId) -> bool {
        let previous_len = self.pending_conflicts.len();
        self.pending_conflicts
            .retain(|conflict| conflict.id != request_id);
        self.pending_conflicts.len() != previous_len
    }

    fn insert_plan(&mut self, plan: TransferPlan) -> bool {
        if self.plans.iter().any(|existing| existing.id == plan.id) {
            false
        } else {
            self.plans.push(plan);
            true
        }
    }

    fn insert_job(&mut self, job: TransferJob) -> bool {
        match self.jobs.binary_search_by_key(&job.id, |j| j.id) {
            Ok(_) => false,
            Err(pos) => {
                self.jobs.insert(pos, job);
                true
            }
        }
    }

    fn upsert_job(&mut self, job: TransferJob) -> bool {
        match self.jobs.binary_search_by_key(&job.id, |j| j.id) {
            Ok(existing_index) => {
                let existing = &mut self.jobs[existing_index];
                if *existing == job {
                    false
                } else {
                    *existing = job;
                    true
                }
            }
            Err(pos) => {
                self.jobs.insert(pos, job);
                true
            }
        }
    }

    fn upsert_conflict(&mut self, conflict: ConflictRequest) -> bool {
        if let Some(existing) = self
            .pending_conflicts
            .iter_mut()
            .find(|existing| existing.id == conflict.id)
        {
            if *existing == conflict {
                false
            } else {
                *existing = conflict;
                true
            }
        } else {
            self.pending_conflicts.push(conflict);
            true
        }
    }

    fn set_job_state(&mut self, transfer_id: TransferId, state: TransferState) -> bool {
        let Some(job_index) = self.find_job_index(transfer_id) else {
            return false;
        };
        let job = &mut self.jobs[job_index];
        if job.state == state {
            false
        } else {
            job.state = state;
            true
        }
    }

    /// O(1) candidate slice check for a plan's child jobs. Requires contiguous
    /// numeric ids (`last_id - first_id == len - 1`) in addition to matching
    /// slice length so interleaved plans + `clear_terminal` gaps are rejected
    /// immediately without scanning. Callers must still verify element-wise id
    /// equality (either upfront via [`Self::child_jobs_slice_range`] or inline
    /// while iterating, as in [`Self::finalize_plan_for_job`]) to stay sound
    /// even if `child_jobs` or `jobs` were mutated out of order.
    fn candidate_child_jobs_slice_range(
        &self,
        plan_index: usize,
    ) -> Option<std::ops::RangeInclusive<usize>> {
        let plan = self.plans.get(plan_index)?;
        let wanted_len = plan.child_jobs.len();
        if wanted_len == 0 {
            return None;
        }
        let (first_id, last_id) = (plan.child_jobs.first()?, plan.child_jobs.last()?);
        if last_id.0 < first_id.0 || (last_id.0 - first_id.0) != (wanted_len - 1) as u64 {
            return None;
        }
        let first_idx = self.find_job_index(*first_id)?;
        let last_idx = self.find_job_index(*last_id)?;
        if last_idx >= first_idx && (last_idx - first_idx + 1) == wanted_len {
            Some(first_idx..=last_idx)
        } else {
            None
        }
    }

    pub fn child_jobs_slice_range(
        &self,
        plan_index: usize,
    ) -> Option<std::ops::RangeInclusive<usize>> {
        let range = self.candidate_child_jobs_slice_range(plan_index)?;
        let plan = self.plans.get(plan_index)?;
        if self.jobs[range.clone()]
            .iter()
            .zip(plan.child_jobs.iter())
            .all(|(job, child_id)| job.id == *child_id)
        {
            Some(range)
        } else {
            None
        }
    }

    fn set_plan_terminal_state(
        &mut self,
        plan_id: TransferPlanId,
        plan_state: TransferPlanState,
        job_state: TransferState,
    ) -> bool {
        let Some(plan_index) = self.plans.iter().position(|plan| plan.id == plan_id) else {
            return false;
        };
        let mut changed = false;
        if self.plans[plan_index].state != plan_state {
            self.plans[plan_index].state = plan_state;
            changed = true;
        }
        let root_job_id = self.plans[plan_index].root_job_id;
        if self.plans[plan_index].child_jobs.is_empty() {
            changed |= self.set_job_state(root_job_id, job_state);
        } else if let Some(range) = self.child_jobs_slice_range(plan_index) {
            changed |= self.set_job_state(root_job_id, job_state.clone());
            for job in &mut self.jobs[range] {
                if job.state != job_state {
                    job.state = job_state.clone();
                    changed = true;
                }
            }
        } else {
            let matcher = IdMatcher::new(&self.plans[plan_index].child_jobs);
            for job in &mut self.jobs {
                if (job.id == root_job_id || matcher.contains(job.id)) && job.state != job_state {
                    job.state = job_state.clone();
                    changed = true;
                }
            }
        }
        let conflicts_before = self.pending_conflicts.len();
        self.pending_conflicts
            .retain(|conflict| conflict.plan_id != plan_id);
        if self.pending_conflicts.len() != conflicts_before {
            changed = true;
        }
        if changed {
            self.just_finished_plan = Some(plan_id);
        }
        changed
    }

    /// Cancel a plan that is being planned, handed off, or transferred.
    ///
    /// Only jobs that have not reached a terminal state are marked `Skipped`;
    /// a cancel that loses the race with completion must not rewrite finished
    /// output. The plan becomes `Cancelled` only if at least one job was still
    /// cancellable, so a fully finished plan keeps its state.
    ///
    /// A plan with no children is marked `Completed` when planning ends even
    /// though its root is still queued, so the plan state alone cannot be used
    /// to decide whether work is outstanding.
    fn set_plan_cancelled(&mut self, plan_id: TransferPlanId) -> bool {
        let Some(plan_index) = self.plans.iter().position(|plan| plan.id == plan_id) else {
            return false;
        };
        if matches!(
            self.plans[plan_index].state,
            TransferPlanState::Cancelled | TransferPlanState::Failed { .. }
        ) {
            return false;
        }
        let root_job_id = self.plans[plan_index].root_job_id;
        let mut changed = false;
        if self.plans[plan_index].child_jobs.is_empty() {
            changed |= self.cancel_job_if_unfinished(root_job_id);
        } else if let Some(range) = self.child_jobs_slice_range(plan_index) {
            changed |= self.cancel_job_if_unfinished(root_job_id);
            for job in &mut self.jobs[range] {
                if !matches!(
                    job.state,
                    TransferState::Completed
                        | TransferState::Skipped
                        | TransferState::Failed { .. }
                ) {
                    job.state = TransferState::Skipped;
                    changed = true;
                }
            }
        } else {
            let matcher = IdMatcher::new(&self.plans[plan_index].child_jobs);
            for job in &mut self.jobs {
                if (job.id == root_job_id || matcher.contains(job.id))
                    && !matches!(
                        job.state,
                        TransferState::Completed
                            | TransferState::Skipped
                            | TransferState::Failed { .. }
                    )
                {
                    job.state = TransferState::Skipped;
                    changed = true;
                }
            }
        }
        let conflicts_before = self.pending_conflicts.len();
        self.pending_conflicts
            .retain(|conflict| conflict.plan_id != plan_id);
        if self.pending_conflicts.len() != conflicts_before {
            changed = true;
        }
        if !changed {
            return false;
        }
        if self.plans[plan_index].state != TransferPlanState::Cancelled {
            self.plans[plan_index].state = TransferPlanState::Cancelled;
            self.just_finished_plan = Some(plan_id);
            changed = true;
        }
        changed
    }

    fn cancel_job_if_unfinished(&mut self, transfer_id: TransferId) -> bool {
        let Some(job_index) = self.find_job_index(transfer_id) else {
            return false;
        };
        let job = &mut self.jobs[job_index];
        if matches!(
            job.state,
            TransferState::Completed | TransferState::Skipped | TransferState::Failed { .. }
        ) {
            return false;
        }
        job.state = TransferState::Skipped;
        true
    }

    fn set_transfer_terminal(&mut self, transfer_id: TransferId, state: TransferState) -> bool {
        let changed = self.set_job_state(transfer_id, state);
        let conflict_ids: Vec<_> = self
            .pending_conflicts
            .iter()
            .filter_map(|conflict| (conflict.transfer_id == transfer_id).then_some(conflict.id))
            .collect();
        let mut conflicts_changed = false;
        for request_id in conflict_ids {
            conflicts_changed |= self.remove_conflict(request_id);
        }
        changed | conflicts_changed | self.finalize_plan_for_job(transfer_id)
    }

    fn finalize_plan_for_job(&mut self, transfer_id: TransferId) -> bool {
        let Some(plan_index) = self
            .plans
            .iter()
            .position(|plan| plan_has_child(plan, transfer_id))
        else {
            // A plan that published no children has no child to finalize: its
            // root job finishing is the whole story, so record that instead of
            // leaving the plan unfinished forever.
            if let Some(plan) = self
                .plans
                .iter()
                .find(|plan| plan.root_job_id == transfer_id && plan.child_jobs.is_empty())
            {
                self.just_finished_plan = Some(plan.id);
            }
            return false;
        };
        if matches!(
            self.plans[plan_index].state,
            TransferPlanState::Planning
                | TransferPlanState::Paused
                | TransferPlanState::Completed
                | TransferPlanState::Cancelled
                | TransferPlanState::Failed { .. }
        ) {
            return false;
        }
        let wanted_len = self.plans[plan_index].child_jobs.len();
        let mut any_failed = false;
        let mut finished = 0usize;

        let mut used_fast_path = false;
        if let Some(range) = self.candidate_child_jobs_slice_range(plan_index) {
            let mut slice_valid = true;
            for (job, expected_id) in self.jobs[range]
                .iter()
                .rev()
                .zip(self.plans[plan_index].child_jobs.iter().rev())
            {
                if job.id != *expected_id {
                    slice_valid = false;
                    break;
                }
                match job.state {
                    TransferState::Completed | TransferState::Skipped => finished += 1,
                    TransferState::Failed { .. } => {
                        any_failed = true;
                        finished += 1;
                    }
                    _ => return false,
                }
            }
            used_fast_path = slice_valid;
        }

        if !used_fast_path {
            any_failed = false;
            finished = 0;
            // Probe the first child before scanning in reverse so both forward
            // (1..=N) and reverse (N..=1) completion orders reject in O(log N)
            // without constructing an O(K) IdMatcher on every completion.
            if let Some(&first_id) = self.plans[plan_index].child_jobs.first() {
                let Some(first_idx) = self.find_job_index(first_id) else {
                    return false;
                };
                if !matches!(
                    self.jobs[first_idx].state,
                    TransferState::Completed
                        | TransferState::Skipped
                        | TransferState::Failed { .. }
                ) {
                    return false;
                }
            }
            for &child_id in self.plans[plan_index].child_jobs.iter().rev() {
                let Some(job_index) = self.find_job_index(child_id) else {
                    return false;
                };
                match self.jobs[job_index].state {
                    TransferState::Completed | TransferState::Skipped => finished += 1,
                    TransferState::Failed { .. } => {
                        any_failed = true;
                        finished += 1;
                    }
                    _ => return false,
                }
            }
        }
        // A child that vanished from the store cannot be accounted for, so the
        // plan stays unfinished rather than claiming a completion it cannot see.
        if finished != wanted_len {
            return false;
        }

        let plan_id = self.plans[plan_index].id;
        let root_job_id = self.plans[plan_index].root_job_id;
        let (plan_state, root_state) = if any_failed {
            let error = UserFacingError::new(
                ErrorCode::Unknown,
                "Transfer finished with failures",
                "Some files could not be transferred.",
            );
            (
                TransferPlanState::Failed {
                    error: Box::new(error.clone()),
                },
                TransferState::Failed {
                    retryable: true,
                    error: Box::new(error),
                },
            )
        } else {
            (TransferPlanState::Completed, TransferState::Completed)
        };
        self.plans[plan_index].state = plan_state;
        if let Some(root_index) = self.find_job_index(root_job_id) {
            self.jobs[root_index].state = root_state;
        }
        self.just_finished_plan = Some(plan_id);
        true
    }

    /// Compact a clean completed multi-file plan down to its root summary job.
    ///
    /// Only compacts when the plan is `Completed`, has at least
    /// [`COMPACT_PLAN_CHILD_THRESHOLD`] child jobs, its root job is still in
    /// `self.jobs`, and every child finished as `Completed`/`Skipped` with no
    /// warnings. The plan retains `planned_count` and `total_bytes`, while the
    /// root job remains in `self.jobs` marked `Completed`.
    ///
    /// Callers (e.g. `AppEventCoordinator::dispatch_transfer_event`) must
    /// invoke this only AFTER post-hooks such as pane reloads and download
    /// quarantine have finished inspecting the child jobs.
    pub fn compact_completed_plan(&mut self, plan_id: TransferPlanId) -> bool {
        let Some(plan_index) = self.plans.iter().position(|plan| plan.id == plan_id) else {
            return false;
        };
        if self.plans[plan_index].state != TransferPlanState::Completed {
            return false;
        }
        if self.plans[plan_index].child_jobs.len() < COMPACT_PLAN_CHILD_THRESHOLD {
            return false;
        }
        let root_job_id = self.plans[plan_index].root_job_id;
        if self.find_job_index(root_job_id).is_none() {
            return false;
        }
        let range = self.child_jobs_slice_range(plan_index);
        let all_clean = if let Some(range) = &range {
            self.jobs[range.clone()].iter().all(|job| {
                matches!(job.state, TransferState::Completed | TransferState::Skipped)
                    && job.warnings.is_empty()
            })
        } else {
            self.plans[plan_index].child_jobs.iter().all(|child_id| {
                self.find_job(*child_id).is_some_and(|job| {
                    matches!(job.state, TransferState::Completed | TransferState::Skipped)
                        && job.warnings.is_empty()
                })
            })
        };
        if !all_clean {
            return false;
        }

        let root_job_id = self.plans[plan_index].root_job_id;
        if let Some(range) = range {
            let root_inside_range = self.jobs[range.clone()]
                .iter()
                .any(|job| job.id == root_job_id);
            if !root_inside_range {
                self.jobs.drain(range);
            } else {
                let matcher = IdMatcher::new(&self.plans[plan_index].child_jobs);
                self.jobs
                    .retain(|job| job.id == root_job_id || !matcher.contains(job.id));
            }
        } else {
            let matcher = IdMatcher::new(&self.plans[plan_index].child_jobs);
            self.jobs
                .retain(|job| job.id == root_job_id || !matcher.contains(job.id));
        }
        self.plans[plan_index].child_jobs.clear();
        self.plans[plan_index].child_jobs.shrink_to_fit();
        true
    }

    /// Iterate the jobs that belong in the Transfer Drawer without allocating
    /// a `Vec<&TransferJob>` for the result.
    ///
    /// Keeps the exact same visibility rules as [`Self::visible_jobs`].
    pub fn for_each_visible_job<'a>(&'a self, mut visit: impl FnMut(&'a TransferJob)) {
        // One membership structure for the whole projection. The previous
        // implementation built one `IdMatcher` per plan, probed every matcher
        // for every job (O(jobs x plans)), and rebuilt a HashSet per plan on
        // every call when child ids were unsorted. Union-ing the hidden ids
        // once keeps the exact same predicate —
        // `hidden_roots.contains(id) || any(matcher.contains(id))` — while
        // making each job cost one lookup.
        let mut hidden_roots = Vec::with_capacity(self.plans.len());
        let mut hide_children_of = Vec::with_capacity(self.plans.len());

        for (plan_idx, plan) in self.plans.iter().enumerate() {
            let show_root = if plan.child_jobs.is_empty()
                || matches!(plan.state, TransferPlanState::Planning)
                || matches!(plan.state, TransferPlanState::Cancelled)
            {
                true
            } else if matches!(plan.state, TransferPlanState::Failed { .. }) {
                let children_are_terminal =
                    if let Some(range) = self.child_jobs_slice_range(plan_idx) {
                        self.jobs[range].iter().all(|job| {
                            matches!(
                                job.state,
                                TransferState::Completed
                                    | TransferState::Skipped
                                    | TransferState::Failed { .. }
                            )
                        })
                    } else {
                        plan.child_jobs.iter().all(|child_id| {
                            self.find_job(*child_id).is_some_and(|job| {
                                matches!(
                                    job.state,
                                    TransferState::Completed
                                        | TransferState::Skipped
                                        | TransferState::Failed { .. }
                                )
                            })
                        })
                    };
                !children_are_terminal
            } else {
                false
            };

            if show_root {
                hide_children_of.push(plan_idx);
            } else {
                hidden_roots.push(plan.root_job_id);
            }
        }

        let hidden_len = hidden_roots.len()
            + hide_children_of
                .iter()
                .map(|&plan_idx| self.plans[plan_idx].child_jobs.len())
                .sum::<usize>();
        if hidden_len == 0 {
            for job in &self.jobs {
                visit(job);
            }
            return;
        }

        // Materialise the union of hidden roots + hidden children exactly once.
        let mut hidden_ids = Vec::with_capacity(hidden_len);
        hidden_ids.extend(hidden_roots.iter().copied());
        for plan_idx in hide_children_of {
            hidden_ids.extend(self.plans[plan_idx].child_jobs.iter().copied());
        }

        // A handful of hidden ids (e.g. one completed plan hiding only its
        // root) is cheaper to scan linearly than to hash every job.
        const LINEAR_HIDDEN_LIMIT: usize = 8;
        if hidden_len <= LINEAR_HIDDEN_LIMIT {
            for job in &self.jobs {
                if !hidden_ids.contains(&job.id) {
                    visit(job);
                }
            }
            return;
        }

        // Otherwise build ONE membership structure: an O(1) range check when
        // the union happens to be contiguous, or a single
        // `HashSet<TransferId>` (`IdMatcher::Set`) for gapped / interleaved /
        // unsorted ids. No per-plan matcher, no O(jobs x plans) probes.
        let hidden = match IdMatcher::new(&hidden_ids) {
            range @ IdMatcher::Contiguous(..) => range,
            set @ IdMatcher::Set(_) => set,
            // Sorted-but-gapped unions would need O(log n) binary searches;
            // one HashSet keeps every probe O(1).
            _ => IdMatcher::Set(hidden_ids.iter().copied().collect()),
        };

        for job in &self.jobs {
            if !hidden.contains(job.id) {
                visit(job);
            }
        }
    }

    /// Project the jobs that belong in the Transfer Drawer:
    /// - single-file plans show their root job;
    /// - multi-file plans show the root job while `Planning` / `Cancelled`
    ///   (or `Failed` before children reach terminal states), and switch to
    ///   child jobs once execution begins.
    pub fn visible_jobs(&self) -> Vec<&TransferJob> {
        let mut jobs = Vec::new();
        self.for_each_visible_job(|job| jobs.push(job));
        jobs
    }

    /// Compute drawer/chrome summary counts across visible jobs without
    /// allocating a `Vec<&TransferJob>`.
    pub fn summary_counts(&self) -> TransferSummaryCounts {
        let mut counts = TransferSummaryCounts::default();
        self.for_each_visible_job(|job| match &job.state {
            TransferState::Running { .. } | TransferState::Planning => {
                counts.active += 1;
                counts.pausable += 1;
            }
            TransferState::Cancelling | TransferState::WaitingForConflictDecision { .. } => {
                counts.active += 1;
            }
            TransferState::Paused { .. } => {
                counts.paused += 1;
            }
            TransferState::Queued => {
                counts.queued += 1;
                counts.pausable += 1;
            }
            TransferState::Completed | TransferState::Skipped => {
                counts.completed += 1;
            }
            TransferState::Failed { .. } => {
                counts.failed += 1;
                if job.is_retryable() {
                    counts.has_retryable_failed = true;
                }
            }
        });
        counts
    }

    pub fn cancellable_visible_job_ids(&self) -> Vec<TransferId> {
        self.visible_jobs()
            .into_iter()
            .filter(|job| job.is_cancellable())
            .map(|job| job.id)
            .collect()
    }

    pub fn retryable_visible_job_ids(&self) -> Vec<TransferId> {
        self.visible_jobs()
            .into_iter()
            .filter(|job| job.is_retryable())
            .map(|job| job.id)
            .collect()
    }

    pub fn clear_terminal(&mut self) -> bool {
        // Keep terminal child jobs belonging to non-terminal plans so
        // `finalize_plan_for_job` can still account for every child and
        // finalize the plan once its remaining children finish.
        let active_plan_children: std::collections::HashSet<TransferId> = self
            .plans
            .iter()
            .filter(|plan| {
                !plan.child_jobs.is_empty()
                    && matches!(
                        plan.state,
                        TransferPlanState::Planning | TransferPlanState::Queued
                    )
            })
            .flat_map(|plan| plan.child_jobs.iter().copied())
            .collect();

        let before = self.jobs.len();
        self.jobs.retain(|job| {
            !matches!(
                job.state,
                TransferState::Completed | TransferState::Skipped | TransferState::Failed { .. }
            ) || active_plan_children.contains(&job.id)
        });
        let remaining_ids: std::collections::HashSet<TransferId> =
            self.jobs.iter().map(|job| job.id).collect();
        self.plans.retain(|plan| {
            remaining_ids.contains(&plan.root_job_id)
                || plan.child_jobs.iter().any(|id| remaining_ids.contains(id))
        });
        self.jobs.len() != before
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModalStore {
    pub active: Vec<ModalRequest>,
}

impl ModalStore {
    pub fn find_request(&self, request_id: ModalRequestId) -> Option<&ModalRequest> {
        self.active
            .iter()
            .find(|request| request.request_id() == Some(request_id))
    }
}

/// Active endpoint hosted by a single [`PaneTabState`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PaneTarget {
    #[default]
    Empty,
    Local(LocalPaneState),
    Remote(Box<RemoteTabState>),
}

/// Remote browsing and connection state owned by a [`PaneTabState`] when its
/// target is [`PaneTarget::Remote`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteTabState {
    pub pane: RemotePaneState,
    pub connection: ConnectionState,
    pub profile_id: Option<ProfileId>,
    /// Cached credentials for reconnect-without-retyping. Populated for every
    /// successful connect: for saved profiles this mirrors what was last
    /// resolved from the Keychain, for manual entries it is the only copy and
    /// never persists anywhere. Zeroized on drop; Debug is fully redacted.
    /// MUST stay out of any serialized surface (session snapshots take only
    /// host/port/user).
    pub connection_settings: Option<Box<ConnectionSettings>>,
    /// Non-secret identity of this tab's current physical connection, built
    /// from `connection_settings` + pool identity at connect time — the same
    /// key the connection pool uses for reuse decisions. Remote editing reads
    /// it so dedup follows the physical connection rather than the profile
    /// record, which may be re-pointed at another host mid-connection.
    pub connection_key: Option<Box<ConnectionKey>>,
    /// Non-secret connection metadata restored from `session.json` or
    /// recents, consumed by reconnect prefill and snapshot building.
    pub restored_target: Option<Box<RestoredTabTarget>>,
}

/// Single-endpoint tab hosted in either [`PaneSlot::Left`] or [`PaneSlot::Right`].
///
/// Both `session_epoch` and `local_read_epoch` live directly on `PaneTabState`
/// (never inside `PaneTarget`) so in-place switches (`Remote -> Local -> Remote`
/// or `Local -> Remote -> Local`) never reset an epoch to `0` and never allow
/// late completions to match a recycled generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneTabState {
    pub id: TabId,
    pub title: String,
    pub session_epoch: u64,
    pub local_read_epoch: u64,
    pub target: PaneTarget,
    pub sort: FileSort,
    pub show_hidden: bool,
    pub nav: PaneNavHistory,
    pub selection: SelectionState,
}

impl PaneTabState {
    pub fn new_empty(id: TabId) -> Self {
        Self {
            id,
            title: "New Tab".to_string(),
            session_epoch: 0,
            local_read_epoch: 0,
            target: PaneTarget::Empty,
            sort: FileSort::default(),
            show_hidden: false,
            nav: PaneNavHistory::default(),
            selection: SelectionState::default(),
        }
    }

    pub fn new_local(
        id: TabId,
        title: impl Into<String>,
        path: Option<LocalPath>,
        show_hidden: bool,
    ) -> Self {
        Self {
            id,
            title: title.into(),
            session_epoch: 0,
            local_read_epoch: 0,
            target: PaneTarget::Local(LocalPaneState {
                path,
                entries: Vec::new(),
                error: None,
                is_loading: false,
            }),
            sort: FileSort::default(),
            show_hidden,
            nav: PaneNavHistory::default(),
            selection: SelectionState::default(),
        }
    }

    pub fn new_remote(id: TabId, title: impl Into<String>, show_hidden: bool) -> Self {
        Self {
            id,
            title: title.into(),
            session_epoch: 0,
            local_read_epoch: 0,
            target: PaneTarget::Remote(Box::default()),
            sort: FileSort::default(),
            show_hidden,
            nav: PaneNavHistory::default(),
            selection: SelectionState::default(),
        }
    }

    pub fn fs_side(&self) -> Option<FsSide> {
        match self.target {
            PaneTarget::Empty => None,
            PaneTarget::Local(_) => Some(FsSide::Local),
            PaneTarget::Remote(_) => Some(FsSide::Remote),
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self.target, PaneTarget::Empty)
    }

    pub fn local(&self) -> Option<&LocalPaneState> {
        match &self.target {
            PaneTarget::Local(local) => Some(local),
            PaneTarget::Empty | PaneTarget::Remote(_) => None,
        }
    }

    pub fn local_mut(&mut self) -> Option<&mut LocalPaneState> {
        match &mut self.target {
            PaneTarget::Local(local) => Some(local),
            PaneTarget::Empty | PaneTarget::Remote(_) => None,
        }
    }

    pub fn remote(&self) -> Option<&RemoteTabState> {
        match &self.target {
            PaneTarget::Remote(remote) => Some(remote),
            PaneTarget::Empty | PaneTarget::Local(_) => None,
        }
    }

    pub fn remote_mut(&mut self) -> Option<&mut RemoteTabState> {
        match &mut self.target {
            PaneTarget::Remote(remote) => Some(remote),
            PaneTarget::Empty | PaneTarget::Local(_) => None,
        }
    }

    /// Start a new background local directory read and return its generation.
    pub fn begin_local_read(&mut self) -> u64 {
        self.local_read_epoch = self.local_read_epoch.saturating_add(1);
        if let Some(local) = self.local_mut() {
            local.is_loading = true;
        }
        self.local_read_epoch
    }

    /// Clear the loading flag when the matching local read finishes.
    ///
    /// A stale epoch leaves a newer in-flight read marked loading.
    pub fn finish_local_read(&mut self, request_epoch: u64) {
        if self.local_read_epoch == request_epoch
            && let Some(local) = self.local_mut()
        {
            local.is_loading = false;
        }
    }

    /// Whether a local Fs callback for `request_epoch` still applies to this tab.
    pub fn accepts_local_epoch(&self, request_epoch: u64) -> bool {
        self.local().is_some() && self.local_read_epoch == request_epoch
    }

    /// Whether a finished local directory read may still be applied: the tab
    /// must still be `PaneTarget::Local`, must not have started a newer read,
    /// and must still be showing `requested_path`.
    pub fn accepts_local_result(&self, request_epoch: u64, requested_path: &LocalPath) -> bool {
        let Some(local) = self.local() else {
            return false;
        };
        self.local_read_epoch == request_epoch && local.path.as_ref() == Some(requested_path)
    }

    fn fence_current_target(&mut self) {
        match self.target {
            PaneTarget::Empty => {}
            PaneTarget::Local(_) => {
                self.local_read_epoch = self.local_read_epoch.saturating_add(1);
            }
            PaneTarget::Remote(_) => {
                self.session_epoch = self.session_epoch.saturating_add(1);
            }
        }
    }

    /// Switch this tab in place to the `Empty` launcher, monotonically bumping
    /// the epoch of whichever endpoint is being left.
    pub fn switch_to_empty(&mut self) {
        self.fence_current_target();
        self.target = PaneTarget::Empty;
        self.title = "New Tab".to_string();
        self.nav = PaneNavHistory::default();
        self.selection.selected_paths.clear();
    }

    /// Switch this tab in place to a `Local` endpoint, monotonically bumping
    /// the epoch of whichever endpoint is being left.
    pub fn switch_to_local(
        &mut self,
        title: impl Into<String>,
        path: Option<LocalPath>,
        show_hidden: bool,
    ) {
        self.fence_current_target();
        self.target = PaneTarget::Local(LocalPaneState {
            path,
            entries: Vec::new(),
            error: None,
            is_loading: false,
        });
        self.title = title.into();
        self.show_hidden = show_hidden;
        self.nav = PaneNavHistory::default();
        self.selection.selected_paths.clear();
    }

    /// Switch this tab in place to a fresh `Remote` endpoint, monotonically
    /// bumping the epoch of whichever endpoint is being left.
    pub fn switch_to_remote(&mut self, title: impl Into<String>, show_hidden: bool) {
        self.fence_current_target();
        self.target = PaneTarget::Remote(Box::default());
        self.title = title.into();
        self.show_hidden = show_hidden;
        self.nav = PaneNavHistory::default();
        self.selection.selected_paths.clear();
    }

    pub fn accepts_remote_event(&self, scope: &RemoteEventScope) -> bool {
        let Some(remote) = self.remote() else {
            return false;
        };
        self.id == scope.tab_id
            && self.session_epoch == scope.session_epoch
            && remote
                .connection
                .matches_session(scope.session_id, scope.session_epoch)
    }

    /// Begin a new remote connection attempt.
    ///
    /// If the tab is currently `Empty` or `Local`, transitions it in place to
    /// `PaneTarget::Remote` first (bumping `local_read_epoch` if leaving
    /// `Local`). Always increments `session_epoch` so all events from any
    /// previous remote session immediately become stale.
    pub fn begin_connect(&mut self, session_id: SessionId) {
        if !matches!(self.target, PaneTarget::Remote(_)) {
            self.fence_current_target();
            self.target = PaneTarget::Remote(Box::default());
            self.nav = PaneNavHistory::default();
            self.selection.selected_paths.clear();
        }
        self.session_epoch = self.session_epoch.saturating_add(1);
        if let PaneTarget::Remote(remote) = &mut self.target {
            remote.connection = ConnectionState::Connecting {
                session_id,
                session_epoch: self.session_epoch,
            };
        }
    }

    /// Transition to `AwaitingHostKey`. Called when the SSH handshake
    /// encounters an unknown host key and needs user confirmation.
    /// The `session_epoch` must already be set by `begin_connect`.
    pub fn await_host_key(&mut self, session_id: SessionId, request_id: TrustRequestId) {
        if let PaneTarget::Remote(remote) = &mut self.target {
            remote.connection = ConnectionState::AwaitingHostKey {
                session_id,
                session_epoch: self.session_epoch,
                request_id,
            };
        }
    }

    /// Transition to `Connected`. Called after the SSH handshake and
    /// SFTP subsystem negotiation succeed.
    pub fn complete_connect(&mut self, session_id: SessionId, connected_at: Timestamp) {
        if let PaneTarget::Remote(remote) = &mut self.target {
            remote.connection = ConnectionState::Connected {
                session_id,
                session_epoch: self.session_epoch,
                connected_at,
            };
        }
    }

    /// Begin a reconnect attempt.
    ///
    /// Increments `session_epoch` (same as `begin_connect`) and
    /// records the previous session id for diagnostics. Events from
    /// the old session are rejected by the epoch mismatch.
    pub fn begin_reconnect(&mut self, session_id: SessionId) {
        if let PaneTarget::Remote(remote) = &mut self.target {
            let previous_session_id = match &remote.connection {
                ConnectionState::Connected { session_id, .. } => *session_id,
                _ => SessionId::default(),
            };
            self.session_epoch = self.session_epoch.saturating_add(1);
            remote.connection = ConnectionState::Reconnecting {
                session_id,
                previous_session_id,
                session_epoch: self.session_epoch,
            };
        }
    }

    /// Transition to `Disconnected`. Called when the user requests
    /// disconnect or the connection is lost.
    pub fn disconnect(&mut self, reason: DisconnectReason) {
        if let PaneTarget::Remote(remote) = &mut self.target {
            remote.connection = ConnectionState::Disconnected { reason };
        }
    }

    /// Transition to `Failed`. Called when an unrecoverable error
    /// occurs (auth failure, host key mismatch, etc.).
    pub fn fail(&mut self, error: UserFacingError) {
        if let PaneTarget::Remote(remote) = &mut self.target {
            remote.connection = ConnectionState::Failed { error };
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LocalPaneState {
    pub path: Option<LocalPath>,
    pub entries: Vec<LocalEntry>,
    /// Latest recoverable local Fs error for the current path.
    pub error: Option<UserFacingError>,
    /// True while a directory read for this pane is still in flight.
    /// The file list uses this so a first load is not shown as an empty folder.
    pub is_loading: bool,
}

/// How a path change interacts with [`PaneNavHistory`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryOp {
    /// Record the previous path on the back stack and clear forward.
    Push,
    /// Change path without touching history (refresh-adjacent or rare replace).
    Replace,
    /// Pop back → go there; push current onto forward.
    Back,
    /// Pop forward → go there; push current onto back.
    Forward,
}

/// Back/forward stacks for one pane side.
///
/// Session navigation history is per-tab business state (like selection and
/// sort) but is intentionally not persisted across app restarts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaneNavHistory {
    pub back: Vec<String>,
    pub forward: Vec<String>,
}

impl PaneNavHistory {
    pub const MAX: usize = 50;

    /// Record a user navigation from `from` to `to`.
    ///
    /// No-op when `from` is missing or equal to `to`. Otherwise pushes `from`
    /// onto back, clears forward, and trims back to [`Self::MAX`].
    pub fn push_navigating_from(&mut self, from: Option<&str>, to: &str) {
        let Some(from) = from else {
            return;
        };
        if from == to {
            return;
        }
        self.back.push(from.to_string());
        if self.back.len() > Self::MAX {
            let excess = self.back.len() - Self::MAX;
            self.back.drain(0..excess);
        }
        self.forward.clear();
    }

    /// Pop the previous path; push `current` onto forward.
    pub fn go_back(&mut self, current: &str) -> Option<String> {
        let target = self.back.pop()?;
        self.forward.push(current.to_string());
        Some(target)
    }

    /// Pop the next path; push `current` onto back.
    pub fn go_forward(&mut self, current: &str) -> Option<String> {
        let target = self.forward.pop()?;
        self.back.push(current.to_string());
        Some(target)
    }

    pub fn can_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_forward(&self) -> bool {
        !self.forward.is_empty()
    }
}

/// Non-secret connection metadata restored from `session.json` or the
/// recents list, used for reconnect prefill and session snapshot building.
/// Deliberately secret-free: credentials live only in
/// [`RemoteTabState::connection_settings`] (memory, zeroized) and the Keychain.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RestoredTabTarget {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub profile_id: Option<ProfileId>,
    pub remote_path: Option<RemotePath>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemotePaneState {
    pub path: Option<RemotePath>,
    pub entries: Vec<RemoteEntry>,
    /// A directory request is in flight. The existing entries remain
    /// visible while this is true so refreshes do not flash empty.
    pub is_refreshing: bool,
    /// The latest recoverable directory error for the current path.
    /// Connection-level failures continue to live in `ConnectionState`.
    pub error: Option<UserFacingError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnectionState {
    #[default]
    Empty,
    Connecting {
        session_id: SessionId,
        session_epoch: u64,
    },
    AwaitingHostKey {
        session_id: SessionId,
        session_epoch: u64,
        request_id: TrustRequestId,
    },
    Connected {
        session_id: SessionId,
        session_epoch: u64,
        connected_at: Timestamp,
    },
    Reconnecting {
        session_id: SessionId,
        previous_session_id: SessionId,
        session_epoch: u64,
    },
    Disconnected {
        reason: DisconnectReason,
    },
    Failed {
        error: UserFacingError,
    },
}

impl ConnectionState {
    pub fn matches_session(&self, session_id: SessionId, session_epoch: u64) -> bool {
        matches!(
            self,
            Self::Connected {
                session_id: current_session_id,
                session_epoch: current_session_epoch,
                ..
            }
            | Self::Connecting {
                session_id: current_session_id,
                session_epoch: current_session_epoch,
            }
            | Self::AwaitingHostKey {
                session_id: current_session_id,
                session_epoch: current_session_epoch,
                ..
            }
            | Self::Reconnecting {
                session_id: current_session_id,
                session_epoch: current_session_epoch,
                ..
            } if *current_session_id == session_id && *current_session_epoch == session_epoch
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisconnectReason {
    UserRequested,
    RuntimeShutdown,
    ConnectionLost,
    Error(UserFacingError),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SelectionState {
    pub selected_paths: Vec<EntryPath>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EntryPath {
    Local(LocalPath),
    Remote(RemotePath),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileSort {
    pub field: FileSortField,
    pub direction: SortDirection,
    pub directories_first: bool,
}

impl Default for FileSort {
    fn default() -> Self {
        Self {
            field: FileSortField::Name,
            direction: SortDirection::Ascending,
            directories_first: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileSortField {
    Name,
    Kind,
    Size,
    ModifiedAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    Ascending,
    Descending,
}

/// Field accessors shared by local and remote entries so sorting lives
/// in `core` once instead of being duplicated per pane.
pub trait FileEntryFields {
    fn entry_name(&self) -> &str;
    fn entry_kind(&self) -> FileKind;
    fn entry_size(&self) -> Option<u64>;
    fn entry_modified_at(&self) -> Option<Timestamp>;
    /// Full path used as the stable tie-break so equal keys keep a
    /// deterministic order across re-sorts.
    fn entry_path_str(&self) -> &str;
}

impl FileEntryFields for LocalEntry {
    fn entry_name(&self) -> &str {
        &self.name
    }
    fn entry_kind(&self) -> FileKind {
        self.kind
    }
    fn entry_size(&self) -> Option<u64> {
        self.size
    }
    fn entry_modified_at(&self) -> Option<Timestamp> {
        self.modified_at
    }
    fn entry_path_str(&self) -> &str {
        self.path.as_str()
    }
}

impl FileEntryFields for RemoteEntry {
    fn entry_name(&self) -> &str {
        &self.name
    }
    fn entry_kind(&self) -> FileKind {
        self.kind
    }
    fn entry_size(&self) -> Option<u64> {
        self.size
    }
    fn entry_modified_at(&self) -> Option<Timestamp> {
        self.modified_at
    }
    fn entry_path_str(&self) -> &str {
        self.path.as_str()
    }
}

/// Sort entries per the documented default rules: directories first
/// (when enabled), then the selected field in the selected direction,
/// with the full path as a stable tie-break.
pub fn sort_entries<E: FileEntryFields>(entries: &mut [E], sort: &FileSort) {
    if entries.len() <= 1 {
        return;
    }
    if entries.iter().all(|entry| entry.entry_name().is_ascii()) {
        entries.sort_by(|a, b| compare_entries_ascii(a, b, sort));
        return;
    }
    // Precompute lowercase keys once into a single flat buffer so non-ASCII
    // directories do not re-run `chars().flat_map(char::to_lowercase)` O(N log N)
    // times inside the comparator. UTF-8 byte order is identical to Unicode
    // scalar (`char`) order, preserving exact equivalence with `compare_names`.
    let total_bytes: usize = entries.iter().map(|entry| entry.entry_name().len()).sum();
    let mut lower_buf = String::with_capacity(total_bytes);
    let mut ranges = Vec::with_capacity(entries.len());
    for entry in entries.iter() {
        let start = lower_buf.len();
        let name = entry.entry_name();
        if name.is_ascii() {
            lower_buf.push_str(name);
            lower_buf[start..].make_ascii_lowercase();
        } else {
            for ch in name.chars() {
                for lower in ch.to_lowercase() {
                    lower_buf.push(lower);
                }
            }
        }
        ranges.push((start, lower_buf.len()));
    }

    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by(|&ai, &bi| {
        let (a_start, a_end) = ranges[ai];
        let (b_start, b_end) = ranges[bi];
        compare_entries_with_lower(
            &entries[ai],
            &lower_buf[a_start..a_end],
            &entries[bi],
            &lower_buf[b_start..b_end],
            sort,
        )
    });
    apply_permutation(entries, order);
}

fn compare_entries_ascii<E: FileEntryFields>(a: &E, b: &E, sort: &FileSort) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    if sort.directories_first {
        let a_is_dir = a.entry_kind() == FileKind::Directory;
        let b_is_dir = b.entry_kind() == FileKind::Directory;
        match (a_is_dir, b_is_dir) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
    }

    let field_ordering = match sort.field {
        FileSortField::Name => compare_names_ascii(a.entry_name(), b.entry_name()),
        FileSortField::Kind => kind_rank(a.entry_kind())
            .cmp(&kind_rank(b.entry_kind()))
            .then_with(|| compare_names_ascii(a.entry_name(), b.entry_name())),
        FileSortField::Size => a
            .entry_size()
            .cmp(&b.entry_size())
            .then_with(|| compare_names_ascii(a.entry_name(), b.entry_name())),
        FileSortField::ModifiedAt => a
            .entry_modified_at()
            .map(|timestamp| timestamp.0)
            .cmp(&b.entry_modified_at().map(|timestamp| timestamp.0))
            .then_with(|| compare_names_ascii(a.entry_name(), b.entry_name())),
    };

    let directed = match sort.direction {
        SortDirection::Ascending => field_ordering,
        SortDirection::Descending => field_ordering.reverse(),
    };

    directed.then_with(|| a.entry_path_str().cmp(b.entry_path_str()))
}

fn compare_entries_with_lower<E: FileEntryFields>(
    a: &E,
    a_lower: &str,
    b: &E,
    b_lower: &str,
    sort: &FileSort,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    if sort.directories_first {
        let a_is_dir = a.entry_kind() == FileKind::Directory;
        let b_is_dir = b.entry_kind() == FileKind::Directory;
        match (a_is_dir, b_is_dir) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
    }

    let cmp_name = || {
        a_lower
            .cmp(b_lower)
            .then_with(|| a.entry_name().cmp(b.entry_name()))
    };
    let field_ordering = match sort.field {
        FileSortField::Name => cmp_name(),
        FileSortField::Kind => kind_rank(a.entry_kind())
            .cmp(&kind_rank(b.entry_kind()))
            .then_with(cmp_name),
        FileSortField::Size => a.entry_size().cmp(&b.entry_size()).then_with(cmp_name),
        FileSortField::ModifiedAt => a
            .entry_modified_at()
            .map(|timestamp| timestamp.0)
            .cmp(&b.entry_modified_at().map(|timestamp| timestamp.0))
            .then_with(cmp_name),
    };

    let directed = match sort.direction {
        SortDirection::Ascending => field_ordering,
        SortDirection::Descending => field_ordering.reverse(),
    };

    directed.then_with(|| a.entry_path_str().cmp(b.entry_path_str()))
}

fn apply_permutation<T>(slice: &mut [T], mut perm: Vec<usize>) {
    for i in 0..perm.len() {
        if perm[i] == i {
            continue;
        }
        let mut current = i;
        loop {
            let next = perm[current];
            perm[current] = current;
            if next == i {
                break;
            }
            slice.swap(current, next);
            current = next;
        }
    }
}

/// Case-insensitive ASCII name comparison with a case-sensitive fallback so
/// `README` and `readme` still order deterministically without heap allocation.
#[inline]
fn compare_names_ascii(a: &str, b: &str) -> std::cmp::Ordering {
    let a_iter = a.bytes().map(|byte| byte.to_ascii_lowercase());
    let b_iter = b.bytes().map(|byte| byte.to_ascii_lowercase());
    a_iter.cmp(b_iter).then_with(|| a.cmp(b))
}

fn kind_rank(kind: FileKind) -> u8 {
    match kind {
        FileKind::Directory => 0,
        FileKind::File => 1,
        FileKind::Symlink => 2,
        FileKind::Other => 3,
        FileKind::Unknown => 4,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub path: RemotePath,
    pub kind: FileKind,
    pub size: Option<u64>,
    pub permissions: Option<u32>,
    pub modified_at: Option<Timestamp>,
    pub link_target: Option<RemotePath>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
    pub name: String,
    pub path: LocalPath,
    pub kind: FileKind,
    pub size: Option<u64>,
    pub permissions: Option<u32>,
    pub modified_at: Option<Timestamp>,
    pub link_target: Option<LocalPath>,
    pub is_hidden: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Directory,
    Symlink,
    Other,
    Unknown,
}

/// Commands sent from UI/app to the SFTP runtime over a small bounded channel
/// (capacity 64); boxing `StartTransferCommand` at every call site is not justified.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppCommand {
    CloseTab {
        tab_id: TabId,
    },
    /// Release every browsing session owned by a window in one bounded
    /// command. Transfers keep their independent runtime-owned leases.
    CloseTabs {
        tab_ids: Vec<TabId>,
    },
    ConnectTab(ConnectCommand),
    DisconnectTab {
        tab_id: TabId,
    },
    ReadRemoteDir {
        tab_id: TabId,
        path: RemotePath,
    },
    /// Recursively search a connected remote directory on an independent SFTP
    /// channel so interactive browsing stays responsive.
    SearchRemoteDir(SearchRemoteDirCommand),
    /// Cooperatively cancel an in-flight remote directory search.
    CancelRemoteSearch {
        tab_id: TabId,
        search_id: DirectorySearchId,
    },
    /// Resolve a remote listing entry at the moment the user opens it. A
    /// listing keeps symlinks typed as symlinks (no per-entry stat), so the
    /// actor decides here whether the link resolves to a folder, a file, or
    /// nothing, and reports the target path for write-through editing.
    ///
    /// Carries the tab's epoch so the runtime can report "no live session"
    /// without inventing a session identity; the app accepts that failure only
    /// for the same epoch.
    ResolveRemoteEntry {
        tab_id: TabId,
        session_epoch: u64,
        path: RemotePath,
    },
    /// Best-effort delete of a residual remote temp file left by a
    /// previous run, routed to the connected session for `tab_id`.
    RemoveRemoteTempFile {
        tab_id: TabId,
        transfer_id: TransferId,
        path: RemotePath,
    },
    /// Create / rename / delete for local or remote (phase 1).
    Fs(FsCommand),
    StartTransfer(StartTransferCommand),
    /// Check live remote metadata immediately before an edit upload so a stale
    /// UI directory listing cannot authorize overwriting a concurrent remote
    /// change. Routed to the connected browsing actor for `tab_id`; the actor
    /// echoes back `edit_session_id` + `check_id` with its live scope.
    CheckRemoteEditSnapshot(CheckRemoteEditSnapshotCommand),
    CancelTransfer {
        transfer_id: TransferId,
        /// The plan the job belongs to, when the UI already knows it. The
        /// runtime uses it to reclaim pre-enqueue cancellation records if the
        /// plan never reaches the transfer manager.
        plan_id: Option<TransferPlanId>,
    },
    RetryTransfer {
        transfer_id: TransferId,
    },
    PauseTransferPlan {
        plan_id: TransferPlanId,
    },
    ResumeTransferPlan {
        plan_id: TransferPlanId,
    },
    PauseAllTransfers,
    ResumeAllTransfers,
    SetTransferBandwidthLimits(TransferBandwidthLimits),
    ResolveTransferConflict(ConflictDecisionCommand),
    AcceptHostKey(HostKeyDecisionCommand),
    RejectHostKey {
        request_id: TrustRequestId,
    },
    RespondKeyboardInteractive(KeyboardInteractiveResponse),
    CancelKeyboardInteractive {
        request_id: KeyboardInteractiveRequestId,
    },
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectCommand {
    pub tab_id: TabId,
    /// Session identity allocated by the UI/core side *before* the
    /// command is sent, so every event the new session emits echoes the
    /// tab's own `session_epoch` and passes the stale event guard.
    pub session_id: SessionId,
    pub session_epoch: u64,
    pub profile_id: ProfileId,
    pub pool_identity: ConnectionPoolIdentity,
    /// Connection target and credentials for this attempt. Persisted copies
    /// are resolved through the Keychain before the command is created.
    pub settings: ConnectionSettings,
}

/// Destination remote session identity for a `Remote -> Remote` relay transfer.
///
/// Field ownership convention on [`StartTransferCommand`] for
/// [`TransferDirection::RemoteTransfer`]:
/// - Top-level `tab_id` / `session_epoch` / `profile_id` identify the **source**
///   remote tab.
/// - `destination_remote` identifies the **destination** remote tab.
/// - `remote_connection_key` carries the **destination** remote tab's
///   [`ConnectionKey`] so post-transfer refreshes reload only tabs connected to
///   the destination server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTransferTarget {
    pub tab_id: TabId,
    pub session_epoch: u64,
    pub profile_id: ProfileId,
    pub connection_key: Option<ConnectionKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartTransferCommand {
    /// For `Upload`/`Download`, the remote tab; for `LocalCopy`, the source
    /// local tab; for `RemoteTransfer`, the **source** remote tab.
    pub tab_id: TabId,
    pub session_epoch: u64,
    pub profile_id: ProfileId,
    /// Connection key of the remote server whose directory should be refreshed
    /// on completion. For `RemoteTransfer`, this is the **destination** server's
    /// connection key.
    pub remote_connection_key: Option<ConnectionKey>,
    /// Populated only for [`TransferDirection::RemoteTransfer`], identifying the
    /// **destination** remote tab.
    pub destination_remote: Option<RemoteTransferTarget>,
    pub direction: TransferDirection,
    pub sources: Vec<TransferEndpoint>,
    pub destination: TransferEndpoint,
    pub metadata_policy: MetadataPolicy,
    pub conflict_policy: ConflictPolicy,
    /// Snapshot of exclusion patterns captured when the transfer started.
    /// Applied only when recursively expanding directory children so explicitly
    /// selected top-level items are never silently dropped.
    pub exclude_patterns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRemoteEditSnapshotCommand {
    pub tab_id: TabId,
    pub session_epoch: u64,
    pub edit_session_id: EditSessionId,
    pub check_id: EditCheckId,
    pub path: RemotePath,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictDecisionCommand {
    pub plan_id: TransferPlanId,
    pub request_id: ConflictRequestId,
    pub decision: ConflictDecision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyDecisionCommand {
    pub request_id: TrustRequestId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardInteractivePromptField {
    pub prompt: String,
    pub echo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardInteractivePrompt {
    pub request_id: KeyboardInteractiveRequestId,
    pub scope: RemoteEventScope,
    pub name: String,
    pub instruction: String,
    pub prompts: Vec<KeyboardInteractivePromptField>,
}

#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct KeyboardInteractiveResponse {
    #[zeroize(skip)]
    pub request_id: KeyboardInteractiveRequestId,
    pub responses: Vec<String>,
}

impl std::fmt::Debug for KeyboardInteractiveResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("KeyboardInteractiveResponse")
            .field("request_id", &self.request_id)
            .field("responses", &"<redacted>")
            .finish()
    }
}

impl KeyboardInteractiveResponse {
    pub fn take_responses(&mut self) -> Vec<String> {
        std::mem::take(&mut self.responses)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEvent {
    TabConnecting {
        tab_id: TabId,
    },
    HostKeyUnknown(HostKeyPrompt),
    HostKeyMismatch(HostKeyMismatch),
    TabConnected(RemoteScoped<TabConnected>),
    TabDisconnected(RemoteScoped<TabDisconnected>),
    AuthFailed(RemoteScoped<AuthFailure>),
    KeyboardInteractivePrompt(KeyboardInteractivePrompt),
    RemoteDirLoading(RemoteScoped<RemoteDirLoading>),
    RemoteDirLoaded(RemoteScoped<RemoteDirSnapshot>),
    RemoteSearchBatch(RemoteScoped<RemoteSearchBatch>),
    RemoteSearchCompleted(RemoteScoped<RemoteSearchCompleted>),
    RemoteSearchFailed(RemoteScoped<RemoteSearchFailed>),
    RemoteOperationFailed(RemoteScoped<RemoteOperationFailure>),
    /// Result of opening one remote entry. Carries the actor's live scope so a
    /// resolution that completes after a reconnect or tab close is dropped.
    RemoteEntryResolved(RemoteScoped<RemoteEntryResolution>),
    /// The runtime could not route an entry resolution to a live actor (session
    /// already gone, or its mailbox has no browsing actor). No legitimate
    /// `SessionId` exists here, so this is epoch-correlated: the UI clears its
    /// pending state only when the tab still matches `tab_id`/`session_epoch`.
    RemoteEntryResolveFailed(RemoteEntryResolveFailure),
    /// Create / rename / delete failure shared by local and remote.
    FsOperationFailed {
        scope: FsScope,
        failure: UserFacingError,
    },
    TransferPlanStarted(Box<TransferPlanSnapshot>),
    TransferPlanProgress(TransferPlanProgress),
    TransferPlanCompleted {
        plan_id: TransferPlanId,
    },
    TransferPlanCancelled {
        plan_id: TransferPlanId,
    },
    TransferPlanPaused {
        plan_id: TransferPlanId,
    },
    TransferPlanResumed {
        plan_id: TransferPlanId,
    },
    TransferPlanFailed {
        plan_id: TransferPlanId,
        error: UserFacingError,
    },
    TransferConflict(TransferConflictPrompt),
    TransferRunning(TransferSnapshot),
    TransferProgress(TransferProgress),
    TransferPaused {
        transfer_id: TransferId,
        bytes_done: u64,
        bytes_total: Option<u64>,
    },
    TransferWarning(TransferWarning),
    TransferCompleted {
        transfer_id: TransferId,
    },
    TransferSkipped {
        transfer_id: TransferId,
    },
    TransferFailed(TransferFailure),
    /// A temporary `.macsftp-part-*` file was created for an in-flight
    /// transfer. The app persists it so a crash or hard-kill can be
    /// reconciled on the next launch (current architecture §8).
    ResidualTempCreated(ResidualTempRecord),
    /// The temporary file for `transfer_id` at `path` was cleaned, so its
    /// residual record can be dropped.
    ResidualTempCleared {
        transfer_id: TransferId,
        path: String,
    },
    /// Live remote metadata for an edit session's path, read by the browsing
    /// actor immediately before upload. Carries the actor's live
    /// `(tab_id, session_id, session_epoch)` scope so the coordinator's stale
    /// guard applies.
    RemoteEditSnapshotChecked(RemoteScoped<RemoteEditSnapshotChecked>),
    /// The actor could not read the remote metadata (missing file, permission,
    /// transport). Also scoped: a stale scope must not surface a conflict for a
    /// replacement session.
    RemoteEditSnapshotCheckFailed(RemoteScoped<RemoteEditSnapshotCheckFailed>),
    /// The runtime could not even route the check command to a live actor
    /// (missing/stale session, full/disconnected queue). No legitimate
    /// `SessionId` exists here, so this is epoch-correlated rather than
    /// remote-session-scoped: the coordinator matches it only by the exact
    /// `tab_id`/`session_epoch`/`edit_session_id`/`check_id`/`path` tuple.
    RemoteEditSnapshotDispatchFailed(RemoteEditSnapshotDispatchFailed),
    /// A local edit file in `<edits_dir>/<edit_run_id>/<session_id>/...` was
    /// modified by an external editor. FSEvents watcher emits this.
    LocalEditModified {
        session_id: EditSessionId,
        temp_path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteScoped<T> {
    pub scope: RemoteEventScope,
    pub payload: T,
}

impl<T> RemoteScoped<T> {
    pub fn new(scope: RemoteEventScope, payload: T) -> Self {
        Self { scope, payload }
    }
}

/// An event applied once by the process-wide event coordinator.
///
/// These events mutate stores that live in `AppResources` or the shared
/// transfer store, so broadcasting them would let windows race to apply the
/// same outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessEvent {
    Transfer(TransferEvent),
    EditCheck(EditCheckEvent),
    /// A temporary `.macsftp-part-*` file was created for an in-flight
    /// transfer. The app persists it so a crash or hard-kill can be
    /// reconciled on the next launch (current architecture §8).
    ResidualTempCreated(ResidualTempRecord),
    /// The temporary file for `transfer_id` at `path` was cleaned, so its
    /// residual record can be dropped.
    ResidualTempCleared {
        transfer_id: TransferId,
        path: String,
    },
    /// A local edit file in `<edits_dir>/<edit_run_id>/<session_id>/...` was
    /// modified by an external editor. FSEvents watcher emits this.
    LocalEditModified {
        session_id: EditSessionId,
        temp_path: String,
    },
}

/// The transfer events `TransferStore` reduces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferEvent {
    PlanStarted(Box<TransferPlanSnapshot>),
    PlanProgress(TransferPlanProgress),
    PlanCompleted {
        plan_id: TransferPlanId,
    },
    PlanCancelled {
        plan_id: TransferPlanId,
    },
    PlanPaused {
        plan_id: TransferPlanId,
    },
    PlanResumed {
        plan_id: TransferPlanId,
    },
    PlanFailed {
        plan_id: TransferPlanId,
        error: UserFacingError,
    },
    Conflict(TransferConflictPrompt),
    Running(TransferSnapshot),
    Progress(TransferProgress),
    JobPaused {
        transfer_id: TransferId,
        bytes_done: u64,
        bytes_total: Option<u64>,
    },
    Warning(TransferWarning),
    Completed {
        transfer_id: TransferId,
    },
    Skipped {
        transfer_id: TransferId,
    },
    Failed(TransferFailure),
}

/// The authoritative remote-edit check outcomes, applied once by the
/// coordinator because edit sessions are process-global.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditCheckEvent {
    Checked(RemoteScoped<RemoteEditSnapshotChecked>),
    CheckFailed(RemoteScoped<RemoteEditSnapshotCheckFailed>),
    DispatchFailed(RemoteEditSnapshotDispatchFailed),
}

/// An event delivered to every window; each window's stale-event guard decides
/// whether it owns the referenced tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowEvent {
    TabConnecting {
        tab_id: TabId,
    },
    HostKeyUnknown(HostKeyPrompt),
    HostKeyMismatch(HostKeyMismatch),
    TabConnected(RemoteScoped<TabConnected>),
    TabDisconnected(RemoteScoped<TabDisconnected>),
    AuthFailed(RemoteScoped<AuthFailure>),
    KeyboardInteractivePrompt(KeyboardInteractivePrompt),
    RemoteDirLoading(RemoteScoped<RemoteDirLoading>),
    RemoteDirLoaded(RemoteScoped<RemoteDirSnapshot>),
    RemoteSearchBatch(RemoteScoped<RemoteSearchBatch>),
    RemoteSearchCompleted(RemoteScoped<RemoteSearchCompleted>),
    RemoteSearchFailed(RemoteScoped<RemoteSearchFailed>),
    RemoteOperationFailed(RemoteScoped<RemoteOperationFailure>),
    /// Result of opening one remote entry. Carries the actor's live scope so a
    /// resolution that completes after a reconnect or tab close is dropped.
    RemoteEntryResolved(RemoteScoped<RemoteEntryResolution>),
    /// The runtime could not route an entry resolution to a live actor (session
    /// already gone, or its mailbox has no browsing actor). No legitimate
    /// `SessionId` exists here, so this is epoch-correlated: the UI clears its
    /// pending state only when the tab still matches `tab_id`/`session_epoch`.
    RemoteEntryResolveFailed(RemoteEntryResolveFailure),
    /// Create / rename / delete failure shared by local and remote.
    FsOperationFailed {
        scope: FsScope,
        failure: UserFacingError,
    },
}

/// The single owner that applies an [`AppEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutedEvent {
    Process(ProcessEvent),
    Window(WindowEvent),
}

impl AppEvent {
    /// Split the runtime event into the one owner that applies it.
    ///
    /// Transfer, edit-check, residual-temp, and local-edit events mutate
    /// process-global state and are applied exactly once by the coordinator.
    /// Everything else is broadcast to the windows, whose stale-event guard
    /// decides whether they own the referenced tab.
    pub fn route(self) -> RoutedEvent {
        match self {
            Self::TabConnecting { tab_id } => {
                RoutedEvent::Window(WindowEvent::TabConnecting { tab_id })
            }
            Self::HostKeyUnknown(prompt) => {
                RoutedEvent::Window(WindowEvent::HostKeyUnknown(prompt))
            }
            Self::HostKeyMismatch(mismatch) => {
                RoutedEvent::Window(WindowEvent::HostKeyMismatch(mismatch))
            }
            Self::TabConnected(scoped) => RoutedEvent::Window(WindowEvent::TabConnected(scoped)),
            Self::TabDisconnected(scoped) => {
                RoutedEvent::Window(WindowEvent::TabDisconnected(scoped))
            }
            Self::AuthFailed(scoped) => RoutedEvent::Window(WindowEvent::AuthFailed(scoped)),
            Self::KeyboardInteractivePrompt(prompt) => {
                RoutedEvent::Window(WindowEvent::KeyboardInteractivePrompt(prompt))
            }
            Self::RemoteDirLoading(scoped) => {
                RoutedEvent::Window(WindowEvent::RemoteDirLoading(scoped))
            }
            Self::RemoteDirLoaded(scoped) => {
                RoutedEvent::Window(WindowEvent::RemoteDirLoaded(scoped))
            }
            Self::RemoteSearchBatch(scoped) => {
                RoutedEvent::Window(WindowEvent::RemoteSearchBatch(scoped))
            }
            Self::RemoteSearchCompleted(scoped) => {
                RoutedEvent::Window(WindowEvent::RemoteSearchCompleted(scoped))
            }
            Self::RemoteSearchFailed(scoped) => {
                RoutedEvent::Window(WindowEvent::RemoteSearchFailed(scoped))
            }
            Self::RemoteOperationFailed(scoped) => {
                RoutedEvent::Window(WindowEvent::RemoteOperationFailed(scoped))
            }
            Self::RemoteEntryResolved(scoped) => {
                RoutedEvent::Window(WindowEvent::RemoteEntryResolved(scoped))
            }
            Self::RemoteEntryResolveFailed(failure) => {
                RoutedEvent::Window(WindowEvent::RemoteEntryResolveFailed(failure))
            }
            Self::FsOperationFailed { scope, failure } => {
                RoutedEvent::Window(WindowEvent::FsOperationFailed { scope, failure })
            }
            Self::TransferPlanStarted(snapshot) => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::PlanStarted(snapshot)))
            }
            Self::TransferPlanProgress(progress) => RoutedEvent::Process(ProcessEvent::Transfer(
                TransferEvent::PlanProgress(progress),
            )),
            Self::TransferPlanCompleted { plan_id } => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::PlanCompleted {
                    plan_id,
                }))
            }
            Self::TransferPlanCancelled { plan_id } => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::PlanCancelled {
                    plan_id,
                }))
            }
            Self::TransferPlanPaused { plan_id } => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::PlanPaused {
                    plan_id,
                }))
            }
            Self::TransferPlanResumed { plan_id } => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::PlanResumed {
                    plan_id,
                }))
            }
            Self::TransferPlanFailed { plan_id, error } => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::PlanFailed {
                    plan_id,
                    error,
                }))
            }
            Self::TransferConflict(prompt) => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::Conflict(prompt)))
            }
            Self::TransferRunning(snapshot) => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::Running(snapshot)))
            }
            Self::TransferProgress(progress) => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::Progress(progress)))
            }
            Self::TransferPaused {
                transfer_id,
                bytes_done,
                bytes_total,
            } => RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::JobPaused {
                transfer_id,
                bytes_done,
                bytes_total,
            })),
            Self::TransferWarning(warning) => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::Warning(warning)))
            }
            Self::TransferCompleted { transfer_id } => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::Completed {
                    transfer_id,
                }))
            }
            Self::TransferSkipped { transfer_id } => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::Skipped {
                    transfer_id,
                }))
            }
            Self::TransferFailed(failure) => {
                RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::Failed(failure)))
            }
            Self::ResidualTempCreated(record) => {
                RoutedEvent::Process(ProcessEvent::ResidualTempCreated(record))
            }
            Self::ResidualTempCleared { transfer_id, path } => {
                RoutedEvent::Process(ProcessEvent::ResidualTempCleared { transfer_id, path })
            }
            Self::RemoteEditSnapshotChecked(scoped) => {
                RoutedEvent::Process(ProcessEvent::EditCheck(EditCheckEvent::Checked(scoped)))
            }
            Self::RemoteEditSnapshotCheckFailed(scoped) => {
                RoutedEvent::Process(ProcessEvent::EditCheck(EditCheckEvent::CheckFailed(scoped)))
            }
            Self::RemoteEditSnapshotDispatchFailed(payload) => RoutedEvent::Process(
                ProcessEvent::EditCheck(EditCheckEvent::DispatchFailed(payload)),
            ),
            Self::LocalEditModified {
                session_id,
                temp_path,
            } => RoutedEvent::Process(ProcessEvent::LocalEditModified {
                session_id,
                temp_path,
            }),
        }
    }
}

impl WindowEvent {
    /// Extract the remote event scope from tab-scoped events.
    ///
    /// Returns `Some` for events that originate from a remote session
    /// and must pass the stale event guard before mutating state.
    /// Returns `None` for window events (tab lifecycle, local directory
    /// listings) that don't depend on a specific session being live.
    ///
    /// `HostKeyUnknown` is included because the prompt carries the
    /// same `(tab_id, session_id, session_epoch)` triple — a stale
    /// host key prompt must not activate a modal for a new session.
    /// `HostKeyMismatch` is included for the same reason: a stale
    /// mismatch from a superseded session must not fail a replacement
    /// session, while a current mismatch must still hard-block.
    pub fn remote_scope(&self) -> Option<RemoteEventScope> {
        match self {
            Self::TabConnected(scoped) => Some(scoped.scope.clone()),
            Self::TabDisconnected(scoped) => Some(scoped.scope.clone()),
            Self::AuthFailed(scoped) => Some(scoped.scope.clone()),
            Self::KeyboardInteractivePrompt(prompt) => Some(prompt.scope.clone()),
            Self::RemoteDirLoading(scoped) => Some(scoped.scope.clone()),
            Self::RemoteDirLoaded(scoped) => Some(scoped.scope.clone()),
            Self::RemoteSearchBatch(scoped) => Some(scoped.scope.clone()),
            Self::RemoteSearchCompleted(scoped) => Some(scoped.scope.clone()),
            Self::RemoteSearchFailed(scoped) => Some(scoped.scope.clone()),
            Self::RemoteOperationFailed(scoped) => Some(scoped.scope.clone()),
            Self::RemoteEntryResolved(scoped) => Some(scoped.scope.clone()),
            // Epoch-correlated routing failure: filtered by tab + epoch in the
            // UI, because routing never reached a live actor.
            Self::RemoteEntryResolveFailed(_) => None,
            Self::HostKeyUnknown(prompt) => Some(RemoteEventScope::new(
                prompt.tab_id,
                prompt.session_id,
                prompt.session_epoch,
            )),
            Self::HostKeyMismatch(mismatch) => Some(mismatch.scope.clone()),
            // TabConnecting has no session yet. FsOperationFailed is filtered
            // in the app by tab_id + epoch (FsScope has no session_id, so it
            // cannot use the full remote guard without a false SessionId).
            Self::TabConnecting { .. } | Self::FsOperationFailed { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyPrompt {
    pub request_id: TrustRequestId,
    pub tab_id: TabId,
    pub session_id: SessionId,
    pub session_epoch: u64,
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustRequest {
    pub id: TrustRequestId,
    pub tab_id: TabId,
    pub session_id: SessionId,
    pub session_epoch: u64,
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint_sha256: String,
    pub expires_at: Timestamp,
}

impl TrustRequest {
    pub fn new(
        id: TrustRequestId,
        scope: RemoteEventScope,
        host: impl Into<String>,
        port: u16,
        algorithm: impl Into<String>,
        fingerprint_sha256: impl Into<String>,
        expires_at: Timestamp,
    ) -> Self {
        Self {
            id,
            tab_id: scope.tab_id,
            session_id: scope.session_id,
            session_epoch: scope.session_epoch,
            host: host.into(),
            port,
            algorithm: algorithm.into(),
            fingerprint_sha256: fingerprint_sha256.into(),
            expires_at,
        }
    }

    pub fn prompt(&self) -> HostKeyPrompt {
        HostKeyPrompt {
            request_id: self.id,
            tab_id: self.tab_id,
            session_id: self.session_id,
            session_epoch: self.session_epoch,
            host: self.host.clone(),
            port: self.port,
            algorithm: self.algorithm.clone(),
            fingerprint_sha256: self.fingerprint_sha256.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustDecision {
    TrustAndSave,
    Reject,
    RequestExpired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyMismatch {
    pub scope: RemoteEventScope,
    pub host: String,
    pub port: u16,
    pub expected_fingerprint_sha256: Option<String>,
    pub actual_fingerprint_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabConnected {
    pub remote_root: RemotePath,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabDisconnected {
    pub reason: DisconnectReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthFailure {
    pub reason: UserFacingError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteDirLoading {
    pub path: RemotePath,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteDirSnapshot {
    pub path: RemotePath,
    pub entries: Vec<RemoteEntry>,
}

/// What a remote listing entry resolves to when the user opens it.
///
/// The listing itself never stats symlinks (one round trip per entry), so this
/// is the single place that decides whether a link points at a folder, a file,
/// or nothing. `target` is the write-through path used for editing: for a file
/// it is the last link-free path in the chain, so uploads replace the real file
/// rather than one of the links.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntryResolution {
    /// The path the user opened, exactly as it appeared in the listing.
    pub path: RemotePath,
    pub kind: FileKind,
    /// Server-resolved destination for a file symlink (write-through target);
    /// `None` for a directory, a plain entry, or a broken link.
    pub target: Option<RemotePath>,
    /// Size/mtime of the resolved object (target for links), used as the edit
    /// baseline and for the large-file warning.
    pub size: Option<u64>,
    pub modified_at: Option<Timestamp>,
    /// Set when the link did not resolve (dangling, loop, permission, or a
    /// protocol error); the UI reports it without moving the pane.
    pub error: Option<UserFacingError>,
}

/// The runtime could not route an entry resolution to a live browsing actor.
/// Epoch-correlated rather than session-scoped, because no live session exists
/// to supply a `SessionId`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntryResolveFailure {
    pub tab_id: TabId,
    pub session_epoch: u64,
    pub path: RemotePath,
    pub error: UserFacingError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteOperationFailure {
    pub operation: String,
    /// The affected path when this operation targets one. Keeping it on
    /// the event lets the pane ignore a late failure for an older
    /// navigation request in the same session.
    pub path: Option<RemotePath>,
    pub error: UserFacingError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferSnapshot {
    pub job: TransferJob,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferPlanSnapshot {
    pub plan: TransferPlan,
    /// A plan root is displayed while the planner discovers child jobs.
    pub root_job: TransferJob,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferPlanProgress {
    pub plan_id: TransferPlanId,
    /// Newly discovered jobs since the previous planning update. The first
    /// child is emitted immediately; large trees are then delivered in
    /// bounded batches to preserve streaming feedback without one event per
    /// filesystem entry.
    pub child_jobs: Vec<TransferJob>,
    pub planned_count: usize,
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferProgress {
    pub transfer_id: TransferId,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferConflictPrompt {
    pub request_id: ConflictRequestId,
    pub plan_id: TransferPlanId,
    pub transfer_id: TransferId,
    pub source: TransferEndpoint,
    pub destination: TransferEndpoint,
    /// Best-effort source details for the conflict decision UI. Missing
    /// metadata must not prevent a user from resolving the conflict.
    pub source_size: Option<u64>,
    pub source_modified_at: Option<Timestamp>,
    /// Best-effort existing destination details captured during conflict detection.
    pub destination_size: Option<u64>,
    pub destination_modified_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictRequest {
    pub id: ConflictRequestId,
    pub plan_id: TransferPlanId,
    pub transfer_id: TransferId,
    pub source: TransferEndpoint,
    pub destination: TransferEndpoint,
    pub source_size: Option<u64>,
    pub source_modified_at: Option<Timestamp>,
    pub destination_size: Option<u64>,
    pub destination_modified_at: Option<Timestamp>,
    pub detected_at: Timestamp,
}

impl ConflictRequest {
    pub fn new(
        id: ConflictRequestId,
        plan_id: TransferPlanId,
        transfer_id: TransferId,
        source: TransferEndpoint,
        destination: TransferEndpoint,
        detected_at: Timestamp,
    ) -> Self {
        Self {
            id,
            plan_id,
            transfer_id,
            source,
            destination,
            source_size: None,
            source_modified_at: None,
            destination_size: None,
            destination_modified_at: None,
            detected_at,
        }
    }

    pub fn with_source_details(
        mut self,
        source_size: Option<u64>,
        source_modified_at: Option<Timestamp>,
    ) -> Self {
        self.source_size = source_size;
        self.source_modified_at = source_modified_at;
        self
    }

    pub fn with_destination_details(
        mut self,
        destination_size: Option<u64>,
        destination_modified_at: Option<Timestamp>,
    ) -> Self {
        self.destination_size = destination_size;
        self.destination_modified_at = destination_modified_at;
        self
    }

    pub fn prompt(&self) -> TransferConflictPrompt {
        TransferConflictPrompt {
            request_id: self.id,
            plan_id: self.plan_id,
            transfer_id: self.transfer_id,
            source: self.source.clone(),
            destination: self.destination.clone(),
            source_size: self.source_size,
            source_modified_at: self.source_modified_at,
            destination_size: self.destination_size,
            destination_modified_at: self.destination_modified_at,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EditSessionId(pub u64);

/// Stable identity for a single authoritative remote-metadata check issued
/// before an edit upload. UI/core is the sole allocator (`EditSessionStore::
/// next_check_id`); the runtime and the browsing actor only echo it back so a
/// delayed result from an earlier retry of the same local save can be rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EditCheckId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteSnapshot {
    pub size: Option<u64>,
    pub modified_at: Option<Timestamp>,
}

impl RemoteSnapshot {
    /// A copy with `modified_at` truncated to whole seconds. Used when a
    /// snapshot is derived from a LOCAL file's `SystemTime` (sub-second
    /// precision) so it matches the whole-second mtime an SFTP server — and
    /// therefore a future directory listing — will report.
    pub fn truncated_to_secs(self) -> Self {
        Self {
            size: self.size,
            modified_at: self.modified_at.map(Timestamp::truncated_to_secs),
        }
    }

    /// Whether two snapshots agree once both mtimes are truncated to whole
    /// seconds. Size must match exactly; mtime only at second granularity.
    /// This is the "sub-second noise only" test: `true` means the sole
    /// possible difference is nanoseconds within the same second, which is an
    /// artifact of our own local-file rebase, not a real remote change.
    pub fn agrees_at_second_granularity(self, other: Self) -> bool {
        self.truncated_to_secs() == other.truncated_to_secs()
    }
}

/// Live remote metadata the browsing actor read for an in-flight edit check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEditSnapshotChecked {
    pub edit_session_id: EditSessionId,
    pub check_id: EditCheckId,
    pub path: RemotePath,
    pub snapshot: RemoteSnapshot,
}

/// The browsing actor could not read the remote metadata for an in-flight edit
/// check. Deletion is treated as indeterminate/unsafe for overwrite, not
/// "unchanged": the local edit is preserved and retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEditSnapshotCheckFailed {
    pub edit_session_id: EditSessionId,
    pub check_id: EditCheckId,
    pub path: RemotePath,
    pub error: UserFacingError,
}

/// The runtime could not route an edit check command to a live actor. Carries
/// no `SessionId`: it reports that routing never reached a session, so it is
/// epoch-correlated rather than remote-session-scoped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEditSnapshotDispatchFailed {
    pub tab_id: TabId,
    pub session_epoch: u64,
    pub edit_session_id: EditSessionId,
    pub check_id: EditCheckId,
    pub path: RemotePath,
    pub error: UserFacingError,
}

/// The lifecycle phase of a remote-edit session. Every variant is a *live*
/// (non-terminal) phase: a session is only stored while it is actively being
/// downloaded, edited, uploaded back, or resolving a remote conflict. A
/// download that fails has no terminal `Failed` state — the session is removed
/// outright (see `advance_downloading` in the app), so [`find_active`] can
/// treat every stored session as re-edit-blocking.
///
/// [`find_active`]: EditSessionStore::find_active
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditPhase {
    Downloading,
    Editing,
    /// A live, authoritative remote-metadata check is in flight before upload.
    /// Both `pending_check_id` and `checking_local_mtime` are `Some` only here.
    CheckingRemote,
    UploadingBack,
    RemoteConflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalBaseline {
    pub size: u64,
    pub mtime: std::time::SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditSession {
    pub id: EditSessionId,
    /// The path the user opened, exactly as the listing showed it. Kept as the
    /// UI identity (dirty marker, selection, status copy).
    pub remote_path: RemotePath,
    /// The path every transfer and authoritative check acts on. For a plain
    /// file this equals `remote_path`; for a symlink it is the server-resolved
    /// target, so editing writes through the link instead of replacing the
    /// link itself.
    pub io_path: RemotePath,
    pub tab_id: TabId,
    pub session_epoch: u64,
    pub profile_id: ProfileId,
    /// Non-secret identity of the physical connection this edit was opened
    /// through, captured on the tab at connect time. Dedup keys on
    /// `(connection_key, io_path)` rather than `profile_id`: two manual
    /// connections to different servers (or a saved profile re-pointed at a
    /// new host) must never share one temp file for the same remote path.
    pub connection_key: ConnectionKey,
    pub local_temp_path: LocalPath,
    pub phase: EditPhase,
    pub remote_snapshot: RemoteSnapshot,
    /// The `EditCheckId` of an in-flight authoritative remote-metadata check,
    /// set when the phase enters `CheckingRemote` and cleared on every
    /// transition out of it. Binds a returned result to the exact check that
    /// initiated it, so a delayed result from an earlier request is rejected.
    pub pending_check_id: Option<EditCheckId>,
    /// The local file mtime captured when the upload check was dispatched. The result
    /// is only honored if the temp file still carries this exact mtime at
    /// result time; if the user saves again mid-flight the session requires a
    /// new explicit upload rather than authorizing a stale result.
    pub checking_local_mtime: Option<Timestamp>,
    /// Whether the local temporary file was modified by an external editor
    /// since the baseline was established.
    pub local_modified: bool,
    /// Baseline captured when entering `Editing` (or after successful upload)
    /// to suppress false dirty events from our own writes.
    pub local_baseline: Option<LocalBaseline>,
}

#[derive(Debug, Default)]
pub(crate) struct EditSessionStore {
    sessions: Vec<EditSession>,
    /// Authoritative remote snapshot observed when a session enters
    /// `RemoteConflict`. Kept separate from `EditSession::remote_snapshot` so
    /// `ConflictChoice::Later` preserves the pre-conflict baseline (and keeps
    /// detecting divergence on the next upload) while
    /// `ConflictChoice::DiscardLocal` seeds the replacement download with the
    /// latest observed server snapshot instead of looping on the stale one.
    conflict_snapshots: std::collections::HashMap<EditSessionId, RemoteSnapshot>,
    next_id: u64,
    next_check_id: u64,
}

impl EditSessionStore {
    pub fn new() -> Self {
        Self {
            sessions: Vec::new(),
            conflict_snapshots: std::collections::HashMap::new(),
            next_id: 1,
            next_check_id: 1,
        }
    }

    pub fn set_conflict_snapshot(&mut self, id: EditSessionId, snapshot: RemoteSnapshot) {
        self.conflict_snapshots.insert(id, snapshot);
    }

    pub fn take_conflict_snapshot(&mut self, id: EditSessionId) -> Option<RemoteSnapshot> {
        self.conflict_snapshots.remove(&id)
    }

    pub fn clear_conflict_snapshot(&mut self, id: EditSessionId) {
        self.conflict_snapshots.remove(&id);
    }

    pub fn next_id(&mut self) -> EditSessionId {
        let id = EditSessionId(self.next_id);
        self.next_id += 1;
        id
    }

    /// Allocate the next unique edit-check id. UI/core is the sole check-ID
    /// allocator; the runtime and browsing actor only echo the id back. A
    /// separate counter from `next_id` keeps the two id spaces distinct even
    /// though they are different types.
    pub fn next_check_id(&mut self) -> EditCheckId {
        let id = EditCheckId(self.next_check_id);
        self.next_check_id += 1;
        id
    }

    pub fn register(&mut self, session: EditSession) -> EditSessionId {
        let id = session.id;
        self.sessions.push(session);
        id
    }

    pub fn get(&self, id: EditSessionId) -> Option<&EditSession> {
        self.sessions.iter().find(|s| s.id == id)
    }

    pub fn get_mut(&mut self, id: EditSessionId) -> Option<&mut EditSession> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    pub fn find_by_temp_path(&self, path: &LocalPath) -> Option<&EditSession> {
        self.sessions.iter().find(|s| &s.local_temp_path == path)
    }

    pub fn find_for_tab_path(
        &self,
        tab_id: TabId,
        remote_path: &RemotePath,
    ) -> Option<&EditSession> {
        // Prefer a session whose write-through path is exactly this path; a
        // re-pointed link can otherwise match an older session by name alone.
        // Newest wins among equals so a reopened entry selects what the user
        // just opened instead of an arbitrary insertion order.
        self.sessions
            .iter()
            .rev()
            .filter(|session| session.tab_id == tab_id)
            .find(|session| &session.io_path == remote_path)
            .or_else(|| {
                self.sessions
                    .iter()
                    .rev()
                    .filter(|session| session.tab_id == tab_id)
                    .find(|session| &session.remote_path == remote_path)
            })
    }

    /// Find a live session created by opening `remote_path`, regardless of the
    /// target it was bound to. Dedup keys on `io_path`; this lookup exists only
    /// to detect a symlink that was re-pointed after its session was created.
    pub fn find_active_for_remote_path(
        &self,
        connection_key: &ConnectionKey,
        remote_path: &RemotePath,
    ) -> Option<&EditSession> {
        self.sessions.iter().rev().find(|session| {
            session.connection_key == *connection_key && &session.remote_path == remote_path
        })
    }

    /// Find a live session on `connection_key` covering `remote_path`
    /// (matching either its write-through `io_path` or its original
    /// `remote_path`, preferring `io_path` just like `find_for_tab_path`),
    /// regardless of which tab owns it. Used by sibling tabs to show a
    /// read-only "Editing in another tab" indicator.
    pub fn find_active_for_connection_remote_path(
        &self,
        connection_key: &ConnectionKey,
        remote_path: &RemotePath,
    ) -> Option<&EditSession> {
        self.sessions
            .iter()
            .rev()
            .filter(|session| session.connection_key == *connection_key)
            .find(|session| &session.io_path == remote_path)
            .or_else(|| {
                self.sessions
                    .iter()
                    .rev()
                    .filter(|session| session.connection_key == *connection_key)
                    .find(|session| &session.remote_path == remote_path)
            })
    }

    /// Find an active edit session for `(connection_key, io_path)`, used to
    /// dedup a re-edit of the same file on the same physical connection. Keyed
    /// on the write-through path, so opening a symlink and its target map to
    /// the same editor session instead of two writers racing on one file.
    /// Every stored session is in a live (non-terminal) [`EditPhase`] —
    /// `Downloading`, `Editing`, `UploadingBack`, or `RemoteConflict` —
    /// because failed downloads are removed rather than parked in a terminal
    /// phase. So matching on `(connection_key, io_path)` alone never
    /// wrongly blocks a re-edit against a dead session.
    pub fn find_active(
        &self,
        connection_key: &ConnectionKey,
        io_path: &RemotePath,
    ) -> Option<&EditSession> {
        self.sessions
            .iter()
            .find(|s| s.connection_key == *connection_key && &s.io_path == io_path)
    }

    pub fn remove(&mut self, id: EditSessionId) -> Option<EditSession> {
        let index = self.sessions.iter().position(|s| s.id == id)?;
        self.conflict_snapshots.remove(&id);
        Some(self.sessions.remove(index))
    }

    /// Remove every edit session belonging to `tab_id`, returning them so the
    /// caller can delete their on-disk temp directories. Used when a tab or its
    /// window closes: the session can never make progress once its owning tab is
    /// gone, and leaving it registered would make [`find_active`] block a future
    /// re-edit of the same file forever.
    ///
    /// [`find_active`]: EditSessionStore::find_active
    pub fn remove_for_tab(&mut self, tab_id: TabId) -> Vec<EditSession> {
        let mut removed = Vec::new();
        let mut index = 0;
        while index < self.sessions.len() {
            if self.sessions[index].tab_id == tab_id {
                let session = self.sessions.remove(index);
                self.conflict_snapshots.remove(&session.id);
                removed.push(session);
            } else {
                index += 1;
            }
        }
        removed
    }

    /// Refresh the `session_epoch` of edit sessions on `tab_id` whose
    /// `connection_key` matches `connection_key`. A session captures the tab's
    /// epoch when it is created, and a reconnect to the same server bumps the
    /// tab's epoch; sessions belonging to a *different* server must keep their
    /// original epoch so a cross-server reconnect can never authorize writes
    /// against the wrong host. Called on every (re)connect and disconnect.
    pub fn update_epoch_for_tab(
        &mut self,
        tab_id: TabId,
        session_epoch: u64,
        connection_key: Option<&ConnectionKey>,
    ) {
        for session in self.sessions.iter_mut().filter(|s| s.tab_id == tab_id) {
            // A check in flight at reconnect/disconnect time can never
            // complete: the actor that owned it is gone. Reset to `Editing`
            // and clear the pending check so the user can request a fresh
            // authoritative check against the replacement session.
            // `UploadingBack` is left untouched: that phase is owned by the
            // transfer lifecycle.
            if session.phase == EditPhase::CheckingRemote {
                session.phase = EditPhase::Editing;
                session.pending_check_id = None;
                session.checking_local_mtime = None;
            }
            if connection_key.is_some_and(|key| session.connection_key == *key) {
                session.session_epoch = session_epoch;
            }
        }
    }

    /// `Editing`-phase sessions belonging to `tab_id`. Used when a directory
    /// listing (re)loads for a tab: only `Editing` sessions should adopt benign
    /// sub-second mtime normalization. `RemoteConflict` sessions
    /// are deliberately excluded so a real, already-surfaced conflict is never
    /// masked by a refresh.
    pub fn editing_sessions_for_tab(&self, tab_id: TabId) -> impl Iterator<Item = &EditSession> {
        self.sessions
            .iter()
            .filter(move |s| s.phase == EditPhase::Editing && s.tab_id == tab_id)
    }

    pub fn conflict_sessions(&self) -> impl Iterator<Item = &EditSession> {
        self.sessions
            .iter()
            .filter(|s| s.phase == EditPhase::RemoteConflict)
    }

    pub fn sessions(&self) -> impl Iterator<Item = &EditSession> {
        self.sessions.iter()
    }

    /// The distinct `tab_id`s across all registered sessions. Used after a
    /// window closes to find sessions whose owning tab no longer exists in any
    /// surviving window so they can be torn down.
    pub fn session_tab_ids(&self) -> Vec<TabId> {
        let mut ids: Vec<TabId> = Vec::new();
        for session in &self.sessions {
            if !ids.contains(&session.tab_id) {
                ids.push(session.tab_id);
            }
        }
        ids
    }
}

/// External editor routing rule. Pattern matching is case-insensitive
/// and supports simple glob syntax with `*` and `?`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EditorRule {
    pub pattern: String,
    pub app_name: String,
}

impl EditorRule {
    pub fn new(pattern: impl Into<String>, app_name: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            app_name: app_name.into(),
        }
    }

    /// Case-insensitive match against a file name or path component.
    /// Supports `*` (zero or more characters, except `/`) and
    /// `?` (exactly one character, except `/`).
    pub fn matches(&self, file_name: &str) -> bool {
        let pattern_chars: Vec<char> = self.pattern.chars().collect();
        let text_chars: Vec<char> = file_name.chars().collect();
        match_glob(&pattern_chars, &text_chars)
    }
}

fn chars_eq_ci(a: char, b: char) -> bool {
    a.to_lowercase().eq(b.to_lowercase())
}

fn match_glob(pattern: &[char], text: &[char]) -> bool {
    // Iterative wildcard match with a single backtrack point. The recursive
    // version is exponential for patterns like `*a*a*a*b`, and rules come from
    // a user-editable config file.
    let mut pattern_index = 0;
    let mut text_index = 0;
    let mut star_pattern: Option<usize> = None;
    let mut star_text = 0;

    while text_index < text.len() {
        match pattern.get(pattern_index) {
            Some(&'*') => {
                star_pattern = Some(pattern_index);
                star_text = text_index;
                pattern_index += 1;
            }
            Some(&'?') if text[text_index] != '/' => {
                pattern_index += 1;
                text_index += 1;
            }
            Some(&candidate)
                if candidate != '*'
                    && candidate != '?'
                    && chars_eq_ci(candidate, text[text_index]) =>
            {
                pattern_index += 1;
                text_index += 1;
            }
            _ => {
                let Some(star) = star_pattern else {
                    return false;
                };
                if text[star_text] == '/' {
                    return false;
                }
                star_text += 1;
                text_index = star_text;
                pattern_index = star + 1;
            }
        }
    }

    while matches!(pattern.get(pattern_index), Some(&'*')) {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

/// Calculate the suffix length of a pattern (characters following the last `*`,
/// or the entire pattern length if no `*` exists).
pub fn pattern_suffix_len(pattern: &str) -> usize {
    pattern.rsplit('*').next().map_or(0, |s| s.len())
}

/// Sort rules in place by longest pattern suffix descending, preserving
/// original relative order on equal suffix lengths (stable sort).
pub fn sort_editor_rules(rules: &mut [EditorRule]) {
    rules.sort_by_key(|rule| std::cmp::Reverse(pattern_suffix_len(&rule.pattern)));
}

/// Evaluate editor rules against `file_name`:
/// Matches against `rules`, selecting the matching rule with the longest pattern suffix.
/// Ties in suffix length are resolved by first-match-wins.
/// Falls back to `fallback` if no rule matches.
pub fn resolve_editor_app<'a>(
    file_name: &str,
    rules: &'a [EditorRule],
    fallback: Option<&'a str>,
) -> Option<&'a str> {
    let mut best: Option<&EditorRule> = None;
    let mut best_len = 0;
    for rule in rules {
        if rule.matches(file_name) {
            let len = pattern_suffix_len(&rule.pattern);
            match best {
                None => {
                    best = Some(rule);
                    best_len = len;
                }
                Some(_) if len > best_len => {
                    best = Some(rule);
                    best_len = len;
                }
                _ => {}
            }
        }
    }
    best.map(|rule| rule.app_name.as_str()).or(fallback)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferFailure {
    pub transfer_id: TransferId,
    pub error: UserFacingError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferJob {
    pub id: TransferId,
    pub direction: TransferDirection,
    pub source: TransferEndpoint,
    pub destination: TransferEndpoint,
    pub state: TransferState,
    pub metadata_policy: MetadataPolicy,
    pub conflict_policy: ConflictPolicy,
    pub warnings: Vec<TransferWarning>,
    pub created_at: Timestamp,
}

impl TransferJob {
    pub fn is_cancellable(&self) -> bool {
        matches!(
            self.state,
            TransferState::Queued
                | TransferState::Running { .. }
                | TransferState::Planning
                | TransferState::WaitingForConflictDecision { .. }
        )
    }

    pub fn is_retryable(&self) -> bool {
        matches!(
            self.state,
            TransferState::Failed {
                retryable: true,
                ..
            }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferPlan {
    pub id: TransferPlanId,
    pub root_job_id: TransferId,
    pub remote_connection_key: Option<ConnectionKey>,
    pub source_root: TransferEndpoint,
    pub destination_root: TransferEndpoint,
    pub state: TransferPlanState,
    pub planned_count: usize,
    pub total_bytes: Option<u64>,
    pub child_jobs: Vec<TransferId>,
    pub conflict_policy: ConflictPolicy,
}

/// Persisted upload/download bandwidth limits in kilobytes per second (`None` = unlimited).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TransferBandwidthLimitConfig {
    pub upload_kbps: Option<u64>,
    pub download_kbps: Option<u64>,
}

impl TransferBandwidthLimitConfig {
    /// Normalize `Some(0)` to `None` so unlimited has one canonical representation.
    pub fn sanitize(&mut self) {
        if self.upload_kbps == Some(0) {
            self.upload_kbps = None;
        }
        if self.download_kbps == Some(0) {
            self.download_kbps = None;
        }
    }

    pub fn to_limits(self) -> TransferBandwidthLimits {
        TransferBandwidthLimits {
            upload_bytes_per_sec: self
                .upload_kbps
                .filter(|&kbps| kbps > 0)
                .map(|kbps| kbps.saturating_mul(1024)),
            download_bytes_per_sec: self
                .download_kbps
                .filter(|&kbps| kbps > 0)
                .map(|kbps| kbps.saturating_mul(1024)),
        }
    }
}

/// Runtime upload/download bandwidth caps in bytes per second (`None` = unlimited).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TransferBandwidthLimits {
    pub upload_bytes_per_sec: Option<u64>,
    pub download_bytes_per_sec: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferPlanState {
    Queued,
    Planning,
    Paused,
    Completed,
    Cancelled,
    Failed { error: Box<UserFacingError> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    Queued,
    Planning,
    WaitingForConflictDecision {
        plan_id: TransferPlanId,
        request_id: ConflictRequestId,
    },
    Running {
        bytes_done: u64,
        bytes_total: Option<u64>,
        started_at: Timestamp,
    },
    Paused {
        bytes_done: u64,
        bytes_total: Option<u64>,
    },
    Cancelling,
    Completed,
    Skipped,
    Failed {
        error: Box<UserFacingError>,
        retryable: bool,
    },
}

/// A temporary `.macsftp-part-*` file left behind by an in-flight
/// transfer. Recorded eagerly the moment the temp file is created so a
/// crash or hard-kill mid-transfer can be reconciled on the next launch
/// (current architecture §8). `transfer_id` + `path` together uniquely name
/// the temp file and double as the removal key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResidualTempRecord {
    /// `host:port` for remote temps (matches the connected profile), or
    /// `"local"` for download temps that are cleaned without a connection.
    pub connection_key: String,
    pub direction: TransferDirection,
    pub transfer_id: TransferId,
    pub path: String,
    pub created_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferWarning {
    pub transfer_id: TransferId,
    pub code: ErrorCode,
    pub message: String,
    pub detail: Option<String>,
}

impl TransferWarning {
    pub fn new(transfer_id: TransferId, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            transfer_id,
            code,
            message: message.into(),
            detail: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalRequest {
    HostKey(HostKeyPrompt),
    KeyboardInteractive(KeyboardInteractivePrompt),
    TransferConflict(TransferConflictPrompt),
}

impl ModalRequest {
    pub fn request_id(&self) -> Option<ModalRequestId> {
        match self {
            Self::HostKey(prompt) => Some(ModalRequestId::Trust(prompt.request_id)),
            Self::KeyboardInteractive(prompt) => {
                Some(ModalRequestId::KeyboardInteractive(prompt.request_id))
            }
            Self::TransferConflict(prompt) => Some(ModalRequestId::Conflict(prompt.request_id)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModalRequestId {
    Trust(TrustRequestId),
    KeyboardInteractive(KeyboardInteractiveRequestId),
    Conflict(ConflictRequestId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferDirection {
    Upload,
    Download,
    LocalCopy,
    RemoteTransfer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferEndpoint {
    Local(LocalPath),
    Remote(RemotePath),
}

impl TransferEndpoint {
    /// The directory that contains this endpoint, or `None` for a root path
    /// that has no parent left to reload.
    pub fn parent_directory(&self) -> Option<Self> {
        match self {
            Self::Local(path) => path.parent().map(Self::Local),
            Self::Remote(path) => path.parent().map(Self::Remote),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Local(path) => path.as_str(),
            Self::Remote(path) => path.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataPolicy {
    pub preserve_permissions: bool,
    pub preserve_mtime: bool,
    pub preserve_symlinks: bool,
}

impl Default for MetadataPolicy {
    fn default() -> Self {
        Self {
            preserve_permissions: true,
            preserve_mtime: true,
            preserve_symlinks: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ConflictPolicy {
    #[default]
    Ask,
    OverwriteAll,
    SkipAll,
    RenameAll(RenameStrategy),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RenameStrategy {
    AppendCopySuffix,
    ExplicitName(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictDecision {
    Overwrite {
        apply_to_all: bool,
    },
    Skip {
        apply_to_all: bool,
    },
    Rename {
        new_name: String,
        apply_to_all: bool,
    },
    CancelJob,
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = match self {
            Self::AuthFailed => "auth_failed",
            Self::HostKeyMismatch => "host_key_mismatch",
            Self::LocalNetworkPermissionDenied => "local_network_permission_denied",
            Self::PermissionDenied => "permission_denied",
            Self::FileExists => "file_exists",
            Self::NotFound => "not_found",
            Self::UnsupportedSymlink => "unsupported_symlink",
            Self::UnsupportedFileType => "unsupported_file_type",
            Self::MetadataPreservationFailed => "metadata_preservation_failed",
            Self::ChannelClosed => "channel_closed",
            Self::NetworkTimeout => "network_timeout",
            Self::NetworkError => "network_error",
            Self::ServerDisconnected => "server_disconnected",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        };
        formatter.write_str(code)
    }
}

/// One resolved concrete `Host` entry parsed from `~/.ssh/config`.
///
/// Wildcard-only blocks (such as `Host *`) are excluded from the selectable
/// host list, while their matching directives are merged using OpenSSH's
/// first-match-wins semantics before producing this entry.
#[derive(Clone, PartialEq, Eq)]
pub struct SshConfigHostEntry {
    pub alias: String,
    pub host_name: String,
    pub port: u16,
    pub username: Option<String>,
    pub identity_file: Option<LocalPath>,
    pub identity_agent: Option<LocalPath>,
}

impl std::fmt::Debug for SshConfigHostEntry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SshConfigHostEntry")
            .field("alias", &self.alias)
            .field("host_name", &self.host_name)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("has_identity_file", &self.identity_file.is_some())
            .field("has_identity_agent", &self.identity_agent.is_some())
            .finish()
    }
}

impl SshConfigHostEntry {
    /// Human-readable `[user@]host:port` summary for picker rows.
    pub fn endpoint_label(&self) -> String {
        match &self.username {
            Some(user) if !user.is_empty() => format!("{user}@{}:{}", self.host_name, self.port),
            _ => format!("{}:{}", self.host_name, self.port),
        }
    }

    /// Preferred authentication method kind inferred from parsed directives.
    pub fn suggested_auth_kind(&self) -> AuthMethodKind {
        if self.identity_file.is_some() {
            AuthMethodKind::PrivateKey
        } else {
            AuthMethodKind::SshAgent
        }
    }

    /// Build a `ConnectionProfile` template for importing this entry into
    /// Saved Connections via `ProfileStore::save_request`.
    pub fn to_auth_method(&self) -> AuthMethod {
        if let Some(key_path) = &self.identity_file {
            AuthMethod::PrivateKey {
                key_path: key_path.clone(),
                has_passphrase: false,
                passphrase_ref: None,
            }
        } else {
            AuthMethod::SshAgent {
                socket_path: self.identity_agent.clone(),
            }
        }
    }
}

/// Error returned when reading or parsing `~/.ssh/config` fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshConfigLoadError {
    HomeDirectoryUnavailable,
    ReadFailed { detail: String },
    ParseFailed { detail: String },
}

impl std::fmt::Display for SshConfigLoadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HomeDirectoryUnavailable => {
                formatter.write_str("Could not determine the user home directory")
            }
            Self::ReadFailed { detail } => {
                write!(formatter, "Could not read ~/.ssh/config: {detail}")
            }
            Self::ParseFailed { detail } => {
                write!(formatter, "Could not parse ~/.ssh/config: {detail}")
            }
        }
    }
}

impl std::error::Error for SshConfigLoadError {}

/// An online tailnet device discovered through `tailscale status --json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TailscaleNode {
    pub host_name: String,
    pub address: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailscaleLoadError {
    NotInstalled,
    CommandFailed,
    InvalidResponse,
    NotRunning,
    NeedsLogin,
    NeedsApproval,
}

impl std::fmt::Display for TailscaleLoadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInstalled => formatter.write_str("Tailscale is not installed or not on PATH"),
            Self::CommandFailed => formatter.write_str("Could not read Tailscale status"),
            Self::InvalidResponse => formatter.write_str("Could not parse Tailscale status"),
            Self::NotRunning => {
                formatter.write_str("Tailscale is not connected. Turn it on, then reload.")
            }
            Self::NeedsLogin => {
                formatter.write_str("Tailscale is signed out. Sign in, then reload.")
            }
            Self::NeedsApproval => {
                formatter.write_str("This Mac is waiting for approval by your tailnet admin.")
            }
        }
    }
}

impl std::error::Error for TailscaleLoadError {}

#[cfg(test)]
mod tests {
    use super::AppEvent;
    use super::{
        AppState, AuthCredential, AuthFingerprint, AuthMethod, AuthMethodKind, ConflictPolicy,
        ConflictRequest, ConflictRequestId, ConnectionKey, ConnectionPoolIdentity,
        ConnectionProfile, ConnectionSettings, ConnectionState, DisconnectReason, EditCheckId,
        EditPhase, EditSessionId, EditSessionStore, HostKeyMismatch, HostKeyPrompt, LocalPath,
        MetadataPolicy, ModalRequest, ModalRequestId, ProcessEvent, ProfileId,
        RemoteEditSnapshotCheckFailed, RemoteEditSnapshotChecked, RemoteEditSnapshotDispatchFailed,
        RemoteEventScope, RemotePath, RemoteScoped, RoutedEvent, RuntimeBridgeConfig, SecretRef,
        SessionId, TabId, Timestamp, TransferDirection, TransferEndpoint, TransferEvent,
        TransferId, TransferJob, TransferPlan, TransferPlanId, TransferPlanState, TransferState,
        TransferStore, TrustRequest, TrustRequestId, WindowEvent,
    };
    use super::{PaneSlot, PaneTabState, PaneTabStore};

    #[test]
    fn residual_temp_path_requires_absolute_path_and_transfer_temp_allows_relative() {
        assert!(super::is_valid_residual_temp_path(
            "/tmp/.download.bin.macsftp-part-42"
        ));
        assert!(super::is_valid_residual_temp_path(
            "/srv/.archive.tar.macsftp-part-7"
        ));
        assert!(super::is_valid_transfer_temp_path(
            "/srv/.archive.tar.macsftp-part-7.commit-probe"
        ));

        for invalid in [
            ".download.bin.macsftp-part-42",
            "uploads/.download.bin.macsftp-part-42",
            "/.macsftp-part-42",
            "/tmp/.download.bin.macsftp-part-",
            "/tmp/.macsftp-part-42/child",
            "relative/.a.macsftp-part-1/../../etc/passwd",
        ] {
            assert!(
                !super::is_valid_residual_temp_path(invalid),
                "expected residual temp path to be rejected: {invalid:?}"
            );
        }

        assert!(super::is_valid_transfer_temp_path(
            ".upload.txt.macsftp-part-9"
        ));
        assert!(super::is_valid_transfer_temp_path(
            ".upload.txt.macsftp-part-9.commit-probe"
        ));
        assert!(!super::is_valid_residual_temp_path(
            ".upload.txt.macsftp-part-9.commit-probe"
        ));
    }

    #[test]
    fn path_join_and_parent_round_trip() {
        assert_eq!(
            LocalPath::new("/home/alex").join("docs").as_str(),
            "/home/alex/docs"
        );
        assert_eq!(RemotePath::new("/").join("srv").as_str(), "/srv");
        assert_eq!(
            LocalPath::new("/home/alex/docs").parent(),
            Some(LocalPath::new("/home/alex"))
        );
    }

    #[test]
    fn fs_scope_and_path_side_mapping() {
        let local_scope = super::FsScope::Local {
            tab_id: TabId(1),
            read_epoch: 5,
        };
        assert_eq!(local_scope.tab_id(), TabId(1));
        assert_eq!(local_scope.read_epoch(), Some(5));
        assert_eq!(local_scope.session_epoch(), None);
        assert_eq!(local_scope.side(), super::FsSide::Local);

        let remote_scope = super::FsScope::Remote {
            tab_id: TabId(2),
            session_epoch: 7,
        };
        assert_eq!(remote_scope.read_epoch(), None);
        assert_eq!(remote_scope.session_epoch(), Some(7));
        assert_eq!(remote_scope.side(), super::FsSide::Remote);

        let local_path = super::FsPath::Local(LocalPath::new("/tmp/a"));
        let remote_path = super::FsPath::Remote(RemotePath::new("/srv/a"));
        assert_eq!(local_path.side(), super::FsSide::Local);
        assert_eq!(remote_path.side(), super::FsSide::Remote);
        assert_eq!(local_path.as_local().map(LocalPath::as_str), Some("/tmp/a"));
        assert_eq!(
            remote_path.as_remote().map(RemotePath::as_str),
            Some("/srv/a")
        );
    }

    #[test]
    fn fs_op_refresh_path_uses_parent_or_target_dir() {
        let delete = super::FsOp::Delete {
            entries: vec![super::FsEntryRef {
                path: super::FsPath::Local(LocalPath::new("/tmp/dir/file.txt")),
                is_dir: false,
            }],
        };
        assert_eq!(
            delete.refresh_path(),
            Some(super::FsPath::Local(LocalPath::new("/tmp/dir")))
        );

        let create = super::FsOp::CreateDirectory {
            parent: super::FsPath::Remote(RemotePath::new("/srv")),
            name: "new".into(),
        };
        assert_eq!(
            create.refresh_path(),
            Some(super::FsPath::Remote(RemotePath::new("/srv")))
        );
    }

    #[test]
    fn connection_profile_revision_starts_at_one() {
        let profile = ConnectionProfile::new(
            super::ProfileId(7),
            "Production",
            "example.com",
            "alex",
            AuthMethod::Password {
                secret_ref: SecretRef::new("profile-7-password"),
            },
        );

        assert_eq!(profile.revision, 1);
        assert_eq!(profile.port, 22);
    }

    #[test]
    fn auth_fingerprint_uses_profile_revision_without_secret_values() {
        let fingerprint = AuthFingerprint::password(SecretRef::new("secret-ref"), 3);

        assert_eq!(fingerprint.method, AuthMethodKind::Password);
        assert_eq!(fingerprint.profile_revision, 3);
        assert_eq!(fingerprint.secret_ref, Some(SecretRef::new("secret-ref")));
    }

    #[test]
    fn connection_key_uses_explicit_non_secret_identity() {
        let settings = ConnectionSettings {
            host: "example.com".into(),
            port: 22,
            username: "alex".into(),
            auth: AuthCredential::Password {
                password: "never-hashed".into(),
            },
            route: crate::ResolvedConnectionRoute::Direct,
        };

        let first = ConnectionKey::new(&settings, ConnectionPoolIdentity::Ephemeral(SessionId(1)));
        let second = ConnectionKey::new(&settings, ConnectionPoolIdentity::Ephemeral(SessionId(2)));

        assert_ne!(first, second);
        assert!(!format!("{first:?}").contains("never-hashed"));
    }

    #[test]
    fn trust_request_prompt_preserves_session_binding() {
        let request = TrustRequest::new(
            TrustRequestId(4),
            RemoteEventScope::new(TabId(1), SessionId(9), 2),
            "example.com",
            22,
            "ssh-ed25519",
            "SHA256:abc",
            Timestamp::from_secs_since_epoch(300),
        );
        let prompt = request.prompt();

        assert_eq!(prompt.request_id, TrustRequestId(4));
        assert_eq!(prompt.tab_id, TabId(1));
        assert_eq!(prompt.session_id, SessionId(9));
        assert_eq!(prompt.session_epoch, 2);
        assert_eq!(prompt.fingerprint_sha256, "SHA256:abc");
    }

    #[test]
    fn tab_accepts_only_current_remote_event_scope() {
        let mut tab = PaneTabState::new_remote(TabId(1), "example.com", false);
        tab.session_epoch = 2;
        tab.remote_mut().expect("remote tab").connection = ConnectionState::Connected {
            session_id: SessionId(9),
            session_epoch: 2,
            connected_at: Timestamp::from_secs_since_epoch(1),
        };

        assert!(tab.accepts_remote_event(&RemoteEventScope::new(TabId(1), SessionId(9), 2)));
        assert!(!tab.accepts_remote_event(&RemoteEventScope::new(TabId(1), SessionId(8), 2)));
        assert!(!tab.accepts_remote_event(&RemoteEventScope::new(TabId(1), SessionId(9), 1)));
        assert!(!tab.accepts_remote_event(&RemoteEventScope::new(TabId(2), SessionId(9), 2)));
    }

    #[test]
    fn tab_accepts_current_in_flight_remote_event_scope() {
        let mut tab = PaneTabState::new_remote(TabId(1), "example.com", false);
        tab.session_epoch = 2;
        tab.remote_mut().expect("remote tab").connection = ConnectionState::Connecting {
            session_id: SessionId(9),
            session_epoch: 2,
        };

        assert!(tab.accepts_remote_event(&RemoteEventScope::new(TabId(1), SessionId(9), 2)));
        assert!(!tab.accepts_remote_event(&RemoteEventScope::new(TabId(1), SessionId(8), 2)));
    }

    #[test]
    fn metadata_policy_preserves_requested_metadata_by_default() {
        let policy = MetadataPolicy::default();

        assert!(policy.preserve_permissions);
        assert!(policy.preserve_mtime);
        assert!(policy.preserve_symlinks);
    }

    #[test]
    fn private_key_auth_reports_kind() {
        let method = AuthMethod::PrivateKey {
            key_path: LocalPath::new("/Users/alex/.ssh/id_ed25519"),
            has_passphrase: true,
            passphrase_ref: Some(SecretRef::new("key-passphrase")),
        };

        assert_eq!(method.kind(), AuthMethodKind::PrivateKey);
    }

    #[test]
    fn runtime_bridge_defaults_match_adr_capacity_and_shutdown() {
        let config = RuntimeBridgeConfig::default();

        assert_eq!(config.command_channel_capacity, 256);
        assert_eq!(config.event_channel_capacity, 1024);
        assert_eq!(config.transfer_progress_hz, 10);
        assert_eq!(config.shutdown_timeout, std::time::Duration::from_secs(3));
    }

    #[test]
    fn app_state_keeps_long_lived_state_in_stores() {
        let mut state = AppState::new();
        state
            .left
            .open_tab(PaneTabState::new_remote(TabId(1), "example.com", false));

        let active_tab = match state.left.active_tab() {
            Some(tab) => tab,
            None => panic!("active tab should be found in the left tab store"),
        };

        assert_eq!(active_tab.id, TabId(1));
        assert!(state.modals.active.is_empty());
    }

    #[test]
    fn conflict_request_prompt_binds_apply_to_all_to_transfer_plan() {
        let conflict = ConflictRequest::new(
            ConflictRequestId(2),
            TransferPlanId(8),
            TransferId(13),
            TransferEndpoint::Local(LocalPath::new("/Users/alex/report.txt")),
            TransferEndpoint::Remote(RemotePath::new("/srv/report.txt")),
            Timestamp::from_secs_since_epoch(99),
        )
        .with_source_details(Some(42), Some(Timestamp::from_secs_since_epoch(100)));
        let prompt = conflict.prompt();

        assert_eq!(prompt.request_id, ConflictRequestId(2));
        assert_eq!(prompt.plan_id, TransferPlanId(8));
        assert_eq!(prompt.transfer_id, TransferId(13));
        assert_eq!(prompt.source_size, Some(42));
        assert_eq!(
            prompt.source_modified_at,
            Some(Timestamp::from_secs_since_epoch(100))
        );
    }

    #[test]
    fn modal_store_finds_bound_request_ids() {
        let request = TrustRequest::new(
            TrustRequestId(4),
            RemoteEventScope::new(TabId(1), SessionId(9), 2),
            "example.com",
            22,
            "ssh-ed25519",
            "SHA256:abc",
            Timestamp::from_secs_since_epoch(300),
        );
        let mut state = AppState::new();
        state
            .modals
            .active
            .push(ModalRequest::HostKey(request.prompt()));

        assert_eq!(
            state
                .modals
                .find_request(ModalRequestId::Trust(TrustRequestId(4)))
                .map(ModalRequest::request_id),
            Some(Some(ModalRequestId::Trust(TrustRequestId(4))))
        );
    }

    // ── Stale event guard tests ───────────────────────────────────

    /// Helper: create a connected remote tab with a known session.
    fn connected_tab(tab_id: u64, session_id: u64, epoch: u64) -> PaneTabState {
        let mut tab = PaneTabState::new_remote(TabId(tab_id), "example.com", false);
        tab.session_epoch = epoch;
        tab.remote_mut().expect("remote tab").connection = ConnectionState::Connected {
            session_id: SessionId(session_id),
            session_epoch: epoch,
            connected_at: Timestamp::from_secs_since_epoch(100),
        };
        tab
    }

    #[test]
    fn tab_store_rejects_event_for_closed_tab() {
        let mut state = AppState::new();
        let tab = connected_tab(1, 10, 1);
        state.right.open_tab(tab);

        // While the tab exists, the event is accepted.
        let live_event = WindowEvent::RemoteDirLoaded(RemoteScoped::new(
            RemoteEventScope::new(TabId(1), SessionId(10), 1),
            super::RemoteDirSnapshot {
                path: RemotePath::new("/home/alex"),
                entries: Vec::new(),
            },
        ));
        assert!(
            state.should_accept_event(&live_event),
            "event for a live tab should be accepted"
        );

        // Close the tab — the same event must now be rejected.
        state.close_tab(TabId(1), TabId(2));
        assert!(
            !state.should_accept_event(&live_event),
            "event for a closed tab must be rejected"
        );
    }

    #[test]
    fn tab_store_rejects_old_session_event_after_reconnect() {
        let mut state = AppState::new();
        let mut tab = PaneTabState::new_remote(TabId(1), "example.com", false);
        // First connection: epoch 1, session 10.
        tab.begin_connect(SessionId(10));
        tab.complete_connect(SessionId(10), Timestamp::from_secs_since_epoch(100));
        state.right.open_tab(tab);

        // Reconnect: epoch becomes 2, new session 11.
        state
            .find_tab_mut(TabId(1))
            .expect("tab must exist")
            .begin_reconnect(SessionId(11));
        state
            .find_tab_mut(TabId(1))
            .expect("tab must exist")
            .complete_connect(SessionId(11), Timestamp::from_secs_since_epoch(200));

        // Old session's TabDisconnected must not overwrite the new Connected state.
        let stale_disconnect = WindowEvent::TabDisconnected(RemoteScoped::new(
            RemoteEventScope::new(TabId(1), SessionId(10), 1),
            super::TabDisconnected {
                reason: DisconnectReason::ConnectionLost,
            },
        ));
        assert!(
            !state.should_accept_event(&stale_disconnect),
            "old session disconnect must not overwrite new session"
        );

        // New session's event is accepted.
        let live_event = WindowEvent::RemoteDirLoaded(RemoteScoped::new(
            RemoteEventScope::new(TabId(1), SessionId(11), 2),
            super::RemoteDirSnapshot {
                path: RemotePath::new("/home/alex"),
                entries: Vec::new(),
            },
        ));
        assert!(
            state.should_accept_event(&live_event),
            "new session event should be accepted"
        );
    }

    #[test]
    fn host_key_modal_expired_after_reconnect() {
        let mut state = AppState::new();
        let mut tab = PaneTabState::new_remote(TabId(1), "example.com", false);
        tab.begin_connect(SessionId(10)); // epoch → 1
        tab.await_host_key(SessionId(10), TrustRequestId(5));
        state.right.open_tab(tab);

        // Push a host key modal bound to epoch 1.
        state
            .modals
            .active
            .push(ModalRequest::HostKey(HostKeyPrompt {
                request_id: TrustRequestId(5),
                tab_id: TabId(1),
                session_id: SessionId(10),
                session_epoch: 1,
                host: "example.com".to_string(),
                port: 22,
                algorithm: "ssh-ed25519".to_string(),
                fingerprint_sha256: "SHA256:abc".to_string(),
            }));

        // Reconnect: epoch → 2. The old modal is now stale.
        state
            .find_tab_mut(TabId(1))
            .expect("tab must exist")
            .begin_reconnect(SessionId(11));

        let expired = state.drain_expired_modals();
        assert_eq!(expired.len(), 1, "stale host key modal should be drained");
        assert!(state.modals.active.is_empty(), "no modals should remain");
    }

    #[test]
    fn transfer_events_route_to_the_process_owner() {
        // Transfer events flow to the global TransferStore, never through a
        // window's stale-event guard, so tab survival is irrelevant.
        let transfer_progress = AppEvent::TransferProgress(super::TransferProgress {
            transfer_id: TransferId(42),
            bytes_done: 1024,
            bytes_total: Some(4096),
        });
        assert!(matches!(
            transfer_progress.route(),
            RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::Progress(_)))
        ));

        let transfer_completed = AppEvent::TransferCompleted {
            transfer_id: TransferId(42),
        };
        assert!(matches!(
            transfer_completed.route(),
            RoutedEvent::Process(ProcessEvent::Transfer(TransferEvent::Completed { .. }))
        ));
    }

    #[test]
    fn transfer_store_replay_does_not_duplicate_plans_jobs_or_conflicts() {
        let now = Timestamp::from_secs_since_epoch(10);
        let plan_id = TransferPlanId(1);
        let root_job = super::TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/source")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/source")),
            state: super::TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        let plan = super::TransferPlan {
            id: plan_id,
            root_job_id: root_job.id,
            remote_connection_key: None,
            source_root: root_job.source.clone(),
            destination_root: root_job.destination.clone(),
            state: super::TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: Some(0),
            child_jobs: Vec::new(),
            conflict_policy: super::ConflictPolicy::default(),
        };
        let started =
            TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot { plan, root_job }));
        let child_job = super::TransferJob {
            id: TransferId(2),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/source/a.txt")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/source/a.txt")),
            state: super::TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        let progress = TransferEvent::PlanProgress(super::TransferPlanProgress {
            plan_id,
            child_jobs: vec![child_job.clone()],
            planned_count: 1,
            total_bytes: Some(4),
        });
        let conflict = TransferEvent::Conflict(super::TransferConflictPrompt {
            request_id: ConflictRequestId(7),
            plan_id,
            transfer_id: child_job.id,
            source: child_job.source.clone(),
            destination: child_job.destination.clone(),
            source_size: Some(4),
            source_modified_at: Some(now),
            destination_size: None,
            destination_modified_at: None,
        });

        let mut store = super::TransferStore::default();
        for event in [
            &started, &progress, &conflict, &started, &progress, &conflict,
        ] {
            store.apply_event(event, now);
        }

        assert_eq!(store.plans.len(), 1);
        assert_eq!(store.jobs.len(), 2);
        assert_eq!(store.plans[0].child_jobs, vec![TransferId(2)]);
        assert_eq!(store.pending_conflicts.len(), 1);
        assert!(matches!(
            store.jobs[1].state,
            super::TransferState::WaitingForConflictDecision { .. }
        ));
    }

    #[test]
    fn transfer_store_terminal_events_finalize_root_plan_idempotently() {
        let now = Timestamp::from_secs_since_epoch(10);
        let plan_id = TransferPlanId(1);
        let root_job = super::TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
            destination: TransferEndpoint::Local(LocalPath::new("/tmp/a.txt")),
            state: super::TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        let plan = super::TransferPlan {
            id: plan_id,
            root_job_id: root_job.id,
            remote_connection_key: None,
            source_root: root_job.source.clone(),
            destination_root: root_job.destination.clone(),
            state: super::TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: Some(0),
            child_jobs: Vec::new(),
            conflict_policy: super::ConflictPolicy::default(),
        };
        let child_job = super::TransferJob {
            id: TransferId(2),
            state: super::TransferState::Queued,
            ..root_job.clone()
        };
        let mut store = super::TransferStore::default();
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot { plan, root_job })),
            now,
        );
        store.apply_event(
            &TransferEvent::PlanProgress(super::TransferPlanProgress {
                plan_id,
                child_jobs: vec![child_job],
                planned_count: 1,
                total_bytes: Some(4),
            }),
            now,
        );
        store.apply_event(&TransferEvent::PlanCompleted { plan_id }, now);
        let completed = TransferEvent::Completed {
            transfer_id: TransferId(2),
        };
        assert!(store.apply_event(&completed, now));
        assert!(!store.apply_event(&completed, now));

        assert_eq!(store.plans[0].state, super::TransferPlanState::Completed);
        assert_eq!(store.jobs[0].state, super::TransferState::Completed);
        assert_eq!(store.jobs[1].state, super::TransferState::Completed);
    }

    #[test]
    fn transfer_plan_failure_terminalizes_every_published_child() {
        let now = Timestamp::from_secs_since_epoch(10);
        let plan_id = TransferPlanId(1);
        let root_job = super::TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/source")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/source")),
            state: super::TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        let plan = super::TransferPlan {
            id: plan_id,
            root_job_id: root_job.id,
            remote_connection_key: None,
            source_root: root_job.source.clone(),
            destination_root: root_job.destination.clone(),
            state: super::TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: Some(0),
            child_jobs: Vec::new(),
            conflict_policy: super::ConflictPolicy::default(),
        };
        let child_a = super::TransferJob {
            id: TransferId(2),
            state: super::TransferState::Queued,
            ..root_job.clone()
        };
        let child_b = super::TransferJob {
            id: TransferId(3),
            state: super::TransferState::Queued,
            ..root_job.clone()
        };
        let error = super::UserFacingError::new(
            super::ErrorCode::Unknown,
            "Planning failed",
            "Could not read the directory.",
        )
        .with_retryable(true);

        let mut store = TransferStore::default();
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot {
                plan: plan.clone(),
                root_job: root_job.clone(),
            })),
            now,
        );
        store.apply_event(
            &TransferEvent::PlanProgress(super::TransferPlanProgress {
                plan_id,
                child_jobs: vec![child_a.clone(), child_b.clone()],
                planned_count: 2,
                total_bytes: Some(8),
            }),
            now,
        );

        let applied = store.apply_event(
            &TransferEvent::PlanFailed {
                plan_id,
                error: error.clone(),
            },
            now,
        );
        assert!(applied, "a terminal planning event must change state");

        assert_eq!(
            store.plans[0].state,
            super::TransferPlanState::Failed {
                error: Box::new(error.clone())
            }
        );
        let expected_job = super::TransferState::Failed {
            retryable: error.retryable,
            error: Box::new(error.clone()),
        };
        assert_eq!(store.jobs[0].state, expected_job, "root must be failed");
        assert_eq!(store.jobs[1].state, expected_job, "child A must be failed");
        assert_eq!(store.jobs[2].state, expected_job, "child B must be failed");

        assert!(
            !store.apply_event(
                &TransferEvent::PlanFailed {
                    plan_id,
                    error: error.clone()
                },
                now
            ),
            "replaying a terminal event must be a no-op"
        );
    }

    #[test]
    fn transfer_plan_cancellation_skips_every_published_child() {
        let now = Timestamp::from_secs_since_epoch(10);
        let plan_id = TransferPlanId(1);
        let root_job = super::TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/source")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/source")),
            state: super::TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        let plan = super::TransferPlan {
            id: plan_id,
            root_job_id: root_job.id,
            remote_connection_key: None,
            source_root: root_job.source.clone(),
            destination_root: root_job.destination.clone(),
            state: super::TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: Some(0),
            child_jobs: Vec::new(),
            conflict_policy: super::ConflictPolicy::default(),
        };
        let child_a = super::TransferJob {
            id: TransferId(2),
            state: super::TransferState::Queued,
            ..root_job.clone()
        };
        let child_b = super::TransferJob {
            id: TransferId(3),
            state: super::TransferState::Queued,
            ..root_job.clone()
        };

        let mut store = TransferStore::default();
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot {
                plan: plan.clone(),
                root_job: root_job.clone(),
            })),
            now,
        );
        store.apply_event(
            &TransferEvent::PlanProgress(super::TransferPlanProgress {
                plan_id,
                child_jobs: vec![child_a, child_b],
                planned_count: 2,
                total_bytes: Some(8),
            }),
            now,
        );

        let applied = store.apply_event(&TransferEvent::PlanCancelled { plan_id }, now);
        assert!(applied, "a terminal planning event must change state");

        assert_eq!(store.plans[0].state, super::TransferPlanState::Cancelled);
        let skipped = super::TransferState::Skipped;
        assert_eq!(store.jobs[0].state, skipped, "root must be skipped");
        assert_eq!(store.jobs[1].state, skipped, "child A must be skipped");
        assert_eq!(store.jobs[2].state, skipped, "child B must be skipped");

        assert!(
            !store.apply_event(&TransferEvent::PlanCancelled { plan_id }, now),
            "replaying a terminal event must be a no-op"
        );
    }

    #[test]
    fn plan_cancel_keeps_finished_jobs_and_their_plan_state() {
        let now = Timestamp::from_secs_since_epoch(10);
        let plan_id = TransferPlanId(1);
        let root_job = super::TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/source")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/source")),
            state: super::TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        let plan = super::TransferPlan {
            id: plan_id,
            root_job_id: root_job.id,
            remote_connection_key: None,
            source_root: root_job.source.clone(),
            destination_root: root_job.destination.clone(),
            state: super::TransferPlanState::Queued,
            planned_count: 0,
            total_bytes: Some(0),
            child_jobs: Vec::new(),
            conflict_policy: super::ConflictPolicy::default(),
        };
        let mut store = TransferStore::default();
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot { plan, root_job })),
            now,
        );

        // A childless plan becomes `Completed` when planning ends, then its
        // root finishes. A late cancel must not rewrite either of them.
        store.apply_event(&TransferEvent::PlanCompleted { plan_id }, now);
        store.apply_event(
            &TransferEvent::Completed {
                transfer_id: TransferId(1),
            },
            now,
        );
        assert!(!store.apply_event(&TransferEvent::PlanCancelled { plan_id }, now));

        assert_eq!(store.jobs[0].state, super::TransferState::Completed);
        assert_eq!(store.plans[0].state, super::TransferPlanState::Completed);
    }

    #[test]
    fn plan_cancel_skips_only_unfinished_jobs() {
        let now = Timestamp::from_secs_since_epoch(10);
        let plan_id = TransferPlanId(1);
        let root_job = super::TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/source")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/source")),
            state: super::TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        let plan = super::TransferPlan {
            id: plan_id,
            root_job_id: root_job.id,
            remote_connection_key: None,
            source_root: root_job.source.clone(),
            destination_root: root_job.destination.clone(),
            state: super::TransferPlanState::Queued,
            planned_count: 0,
            total_bytes: Some(0),
            child_jobs: Vec::new(),
            conflict_policy: super::ConflictPolicy::default(),
        };
        let child = super::TransferJob {
            id: TransferId(2),
            state: super::TransferState::Queued,
            ..root_job.clone()
        };
        let mut store = TransferStore::default();
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot { plan, root_job })),
            now,
        );
        store.apply_event(
            &TransferEvent::PlanProgress(super::TransferPlanProgress {
                plan_id,
                child_jobs: vec![child],
                planned_count: 1,
                total_bytes: Some(1),
            }),
            now,
        );

        store.apply_event(
            &TransferEvent::Completed {
                transfer_id: TransferId(1),
            },
            now,
        );
        let applied = store.apply_event(&TransferEvent::PlanCancelled { plan_id }, now);
        assert!(applied, "the still-queued child must be cancelled");

        assert_eq!(
            store.jobs[0].state,
            super::TransferState::Completed,
            "finished work must stay completed"
        );
        assert_eq!(store.jobs[1].state, super::TransferState::Skipped);
        assert_eq!(store.plans[0].state, super::TransferPlanState::Cancelled);
    }

    #[test]
    fn transfer_store_handles_ten_thousand_child_jobs_on_terminal_and_cancel() {
        let now = Timestamp::from_secs_since_epoch(10);
        let plan_id = TransferPlanId(1);
        let root_job = super::TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/source")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/source")),
            state: super::TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        let child_jobs: Vec<_> = (2..=10_001)
            .map(|i| super::TransferJob {
                id: TransferId(i),
                state: if i % 2 == 0 {
                    super::TransferState::Queued
                } else {
                    super::TransferState::Completed
                },
                ..root_job.clone()
            })
            .collect();
        let plan = super::TransferPlan {
            id: plan_id,
            root_job_id: root_job.id,
            remote_connection_key: None,
            source_root: root_job.source.clone(),
            destination_root: root_job.destination.clone(),
            state: super::TransferPlanState::Planning,
            planned_count: 10_000,
            total_bytes: Some(10_000),
            child_jobs: (2..=10_001).map(TransferId).collect(),
            conflict_policy: super::ConflictPolicy::default(),
        };

        let mut store = TransferStore::default();
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot { plan, root_job })),
            now,
        );
        for chunk in child_jobs.chunks(1000) {
            store.apply_event(
                &TransferEvent::PlanProgress(super::TransferPlanProgress {
                    plan_id,
                    child_jobs: chunk.to_vec(),
                    planned_count: 10_000,
                    total_bytes: Some(10_000),
                }),
                now,
            );
        }

        // Cancelling skips all non-terminal children in a single O(N) pass.
        assert!(store.apply_event(&TransferEvent::PlanCancelled { plan_id }, now));
        assert_eq!(store.plans[0].state, super::TransferPlanState::Cancelled);
        for job in &store.jobs {
            if job.id == TransferId(1) || job.id.0 % 2 == 0 {
                assert_eq!(job.state, super::TransferState::Skipped);
            } else {
                assert_eq!(job.state, super::TransferState::Completed);
            }
        }
    }

    #[test]
    fn id_matcher_correctness() {
        use super::IdMatcher;

        // Empty
        let empty_matcher = IdMatcher::new(&[]);
        assert!(!empty_matcher.contains(TransferId(1)));
        assert_eq!(empty_matcher.len(), 0);

        // Contiguous
        let contiguous_ids: Vec<TransferId> = (10..=20).map(TransferId).collect();
        let contig_matcher = IdMatcher::new(&contiguous_ids);
        assert!(matches!(contig_matcher, IdMatcher::Contiguous(10, 20)));
        assert!(contig_matcher.contains(TransferId(10)));
        assert!(contig_matcher.contains(TransferId(15)));
        assert!(contig_matcher.contains(TransferId(20)));
        assert!(!contig_matcher.contains(TransferId(9)));
        assert!(!contig_matcher.contains(TransferId(21)));
        assert_eq!(contig_matcher.len(), 11);

        // Sorted with gaps
        let sorted_ids = vec![TransferId(2), TransferId(5), TransferId(8), TransferId(10)];
        let sorted_matcher = IdMatcher::new(&sorted_ids);
        assert!(matches!(sorted_matcher, IdMatcher::Sorted(_)));
        assert!(sorted_matcher.contains(TransferId(5)));
        assert!(sorted_matcher.contains(TransferId(8)));
        assert!(!sorted_matcher.contains(TransferId(6)));
        assert_eq!(sorted_matcher.len(), 4);

        // Unsorted
        let unsorted_ids = vec![TransferId(10), TransferId(2), TransferId(8)];
        let set_matcher = IdMatcher::new(&unsorted_ids);
        assert!(matches!(set_matcher, IdMatcher::Set(_)));
        assert!(set_matcher.contains(TransferId(2)));
        assert!(set_matcher.contains(TransferId(8)));
        assert!(set_matcher.contains(TransferId(10)));
        assert!(!set_matcher.contains(TransferId(5)));
        assert_eq!(set_matcher.len(), 3);
    }

    #[test]
    fn transfer_store_fast_finalize_with_ten_thousand_jobs() {
        let now = Timestamp::from_secs_since_epoch(10);
        let plan_id = TransferPlanId(42);
        let root_job = super::TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/src")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/dest")),
            state: super::TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        let plan = super::TransferPlan {
            id: plan_id,
            root_job_id: root_job.id,
            remote_connection_key: None,
            source_root: root_job.source.clone(),
            destination_root: root_job.destination.clone(),
            state: super::TransferPlanState::Planning,
            planned_count: 5_000,
            total_bytes: Some(5_000),
            child_jobs: Vec::new(),
            conflict_policy: super::ConflictPolicy::default(),
        };

        let mut store = TransferStore::default();
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot {
                plan,
                root_job: root_job.clone(),
            })),
            now,
        );

        // Stream 5,000 jobs in batches of 250
        for batch_idx in 0..20 {
            let start = 2 + batch_idx * 250;
            let end = start + 250;
            let batch: Vec<_> = (start..end)
                .map(|id| super::TransferJob {
                    id: TransferId(id),
                    state: super::TransferState::Queued,
                    ..root_job.clone()
                })
                .collect();
            store.apply_event(
                &TransferEvent::PlanProgress(super::TransferPlanProgress {
                    plan_id,
                    child_jobs: batch,
                    planned_count: 5_000,
                    total_bytes: Some(5_000),
                }),
                now,
            );
        }
        assert_eq!(store.plans[0].child_jobs.len(), 5_000);
        assert_eq!(store.jobs.len(), 5_001);
        store.apply_event(&TransferEvent::PlanCompleted { plan_id }, now);

        // Completing the first child should fast-reject without scanning all 5,000 jobs
        let start = std::time::Instant::now();
        store.apply_event(
            &TransferEvent::Completed {
                transfer_id: TransferId(2),
            },
            now,
        );
        let elapsed_first = start.elapsed();
        assert!(
            elapsed_first.as_millis() < 50,
            "first child completion took too long: {elapsed_first:?}"
        );
        assert_eq!(store.plans[0].state, super::TransferPlanState::Queued);
        assert_eq!(store.just_finished_plan, None);

        // Complete all remaining children except the last one
        for id in 3..=5000 {
            store.apply_event(
                &TransferEvent::Completed {
                    transfer_id: TransferId(id),
                },
                now,
            );
        }
        assert_eq!(store.plans[0].state, super::TransferPlanState::Queued);

        // Completing the final child (5001) transitions the plan to Completed
        store.apply_event(
            &TransferEvent::Completed {
                transfer_id: TransferId(5001),
            },
            now,
        );
        assert_eq!(store.plans[0].state, super::TransferPlanState::Completed);
        assert_eq!(store.just_finished_plan, Some(plan_id));
        assert_eq!(store.jobs[0].state, super::TransferState::Completed);
    }

    #[test]
    fn multiple_plans_binary_search_and_sliced_finalization() {
        let now = Timestamp::from_secs_since_epoch(1);
        let mut store = TransferStore::default();

        let plan_1_id = TransferPlanId(1);
        let root_1 = super::TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/dir1")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/dir1")),
            state: super::TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot {
                plan: super::TransferPlan {
                    id: plan_1_id,
                    root_job_id: root_1.id,
                    remote_connection_key: None,
                    source_root: root_1.source.clone(),
                    destination_root: root_1.destination.clone(),
                    state: super::TransferPlanState::Planning,
                    planned_count: 1000,
                    total_bytes: Some(1000),
                    child_jobs: Vec::new(),
                    conflict_policy: super::ConflictPolicy::default(),
                },
                root_job: root_1.clone(),
            })),
            now,
        );

        let batch_1: Vec<_> = (2..=1001)
            .map(|id| super::TransferJob {
                id: TransferId(id),
                state: super::TransferState::Queued,
                ..root_1.clone()
            })
            .collect();
        store.apply_event(
            &TransferEvent::PlanProgress(super::TransferPlanProgress {
                plan_id: plan_1_id,
                child_jobs: batch_1,
                planned_count: 1000,
                total_bytes: Some(1000),
            }),
            now,
        );
        store.apply_event(&TransferEvent::PlanCompleted { plan_id: plan_1_id }, now);

        let plan_2_id = TransferPlanId(2);
        let root_2 = super::TransferJob {
            id: TransferId(1002),
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/srv/dir2")),
            destination: TransferEndpoint::Local(LocalPath::new("/tmp/dir2")),
            state: super::TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot {
                plan: super::TransferPlan {
                    id: plan_2_id,
                    root_job_id: root_2.id,
                    remote_connection_key: None,
                    source_root: root_2.source.clone(),
                    destination_root: root_2.destination.clone(),
                    state: super::TransferPlanState::Planning,
                    planned_count: 1000,
                    total_bytes: Some(1000),
                    child_jobs: Vec::new(),
                    conflict_policy: super::ConflictPolicy::default(),
                },
                root_job: root_2.clone(),
            })),
            now,
        );

        let batch_2: Vec<_> = (1003..=2002)
            .map(|id| super::TransferJob {
                id: TransferId(id),
                state: super::TransferState::Queued,
                ..root_2.clone()
            })
            .collect();
        store.apply_event(
            &TransferEvent::PlanProgress(super::TransferPlanProgress {
                plan_id: plan_2_id,
                child_jobs: batch_2,
                planned_count: 1000,
                total_bytes: Some(1000),
            }),
            now,
        );
        store.apply_event(&TransferEvent::PlanCompleted { plan_id: plan_2_id }, now);

        assert_eq!(store.jobs.len(), 2002);
        assert_eq!(store.find_job_index(TransferId(500)), Some(499));
        assert_eq!(store.find_job_index(TransferId(1500)), Some(1499));
        assert_eq!(
            store.find_job(TransferId(500)).map(|j| j.id),
            Some(TransferId(500))
        );

        // Complete Plan 1's children; Plan 2 must remain unfinished
        for id in 2..=1001 {
            store.apply_event(
                &TransferEvent::Completed {
                    transfer_id: TransferId(id),
                },
                now,
            );
        }

        assert_eq!(store.plans[0].state, super::TransferPlanState::Completed);
        assert_eq!(store.just_finished_plan, Some(plan_1_id));
        assert_eq!(store.plans[1].state, super::TransferPlanState::Queued);

        // Complete Plan 2's children
        for id in 1003..=2002 {
            store.apply_event(
                &TransferEvent::Completed {
                    transfer_id: TransferId(id),
                },
                now,
            );
        }

        assert_eq!(store.plans[1].state, super::TransferPlanState::Completed);
        assert_eq!(store.just_finished_plan, Some(plan_2_id));
    }

    #[test]
    fn interleaved_plan_jobs_maintain_sorted_job_indices() {
        let mut store = super::TransferStore::default();
        let now = Timestamp::from_secs_since_epoch(10);

        let plan_1_id = TransferPlanId(1);
        let root_1 = super::TransferJob {
            id: TransferId(10),
            direction: super::TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/remote/one")),
            destination: TransferEndpoint::Local(LocalPath::new("/tmp/one")),
            state: super::TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot {
                plan: super::TransferPlan {
                    id: plan_1_id,
                    root_job_id: root_1.id,
                    remote_connection_key: None,
                    source_root: root_1.source.clone(),
                    destination_root: root_1.destination.clone(),
                    state: super::TransferPlanState::Planning,
                    planned_count: 2,
                    total_bytes: Some(200),
                    child_jobs: Vec::new(),
                    conflict_policy: super::ConflictPolicy::default(),
                },
                root_job: root_1.clone(),
            })),
            now,
        );

        // Later job arrives first (e.g. from plan 2)
        let plan_2_id = TransferPlanId(2);
        let root_2 = super::TransferJob {
            id: TransferId(20),
            direction: super::TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/remote/two")),
            destination: TransferEndpoint::Local(LocalPath::new("/tmp/two")),
            state: super::TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot {
                plan: super::TransferPlan {
                    id: plan_2_id,
                    root_job_id: root_2.id,
                    remote_connection_key: None,
                    source_root: root_2.source.clone(),
                    destination_root: root_2.destination.clone(),
                    state: super::TransferPlanState::Planning,
                    planned_count: 1,
                    total_bytes: Some(100),
                    child_jobs: Vec::new(),
                    conflict_policy: super::ConflictPolicy::default(),
                },
                root_job: root_2.clone(),
            })),
            now,
        );

        // Now interleaved child jobs arrive for plan 1 with IDs smaller than root_2
        let child_1 = super::TransferJob {
            id: TransferId(11),
            state: super::TransferState::Queued,
            ..root_1.clone()
        };
        let child_2 = super::TransferJob {
            id: TransferId(12),
            state: super::TransferState::Queued,
            ..root_1.clone()
        };
        store.apply_event(
            &TransferEvent::PlanProgress(super::TransferPlanProgress {
                plan_id: plan_1_id,
                child_jobs: vec![child_1, child_2],
                planned_count: 2,
                total_bytes: Some(200),
            }),
            now,
        );

        // All jobs in store.jobs must be strictly ascending by ID
        let ids: Vec<_> = store.jobs.iter().map(|j| j.id.0).collect();
        assert_eq!(ids, vec![10, 11, 12, 20]);

        // Binary search find_job_index works in O(log N)
        assert_eq!(store.find_job_index(TransferId(10)), Some(0));
        assert_eq!(store.find_job_index(TransferId(11)), Some(1));
        assert_eq!(store.find_job_index(TransferId(12)), Some(2));
        assert_eq!(store.find_job_index(TransferId(20)), Some(3));
        assert_eq!(store.find_job_index(TransferId(99)), None);
    }

    #[test]
    fn transfer_plan_progress_after_terminal_event_is_ignored() {
        let now = Timestamp::from_secs_since_epoch(10);
        let plan_id = TransferPlanId(1);
        let root_job = super::TransferJob {
            id: TransferId(1),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/source")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/source")),
            state: super::TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        let plan = super::TransferPlan {
            id: plan_id,
            root_job_id: root_job.id,
            remote_connection_key: None,
            source_root: root_job.source.clone(),
            destination_root: root_job.destination.clone(),
            state: super::TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: Some(0),
            child_jobs: Vec::new(),
            conflict_policy: super::ConflictPolicy::default(),
        };
        let child_a = super::TransferJob {
            id: TransferId(2),
            state: super::TransferState::Queued,
            ..root_job.clone()
        };
        let late_child = super::TransferJob {
            id: TransferId(99),
            state: super::TransferState::Queued,
            ..root_job.clone()
        };

        let mut store = TransferStore::default();
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot {
                plan: plan.clone(),
                root_job: root_job.clone(),
            })),
            now,
        );
        store.apply_event(
            &TransferEvent::PlanProgress(super::TransferPlanProgress {
                plan_id,
                child_jobs: vec![child_a],
                planned_count: 1,
                total_bytes: Some(4),
            }),
            now,
        );
        store.apply_event(
            &TransferEvent::PlanFailed {
                plan_id,
                error: super::UserFacingError::new(
                    super::ErrorCode::Unknown,
                    "Planning failed",
                    "stop",
                ),
            },
            now,
        );

        let late_changed = store.apply_event(
            &TransferEvent::PlanProgress(super::TransferPlanProgress {
                plan_id,
                child_jobs: vec![late_child],
                planned_count: 2,
                total_bytes: Some(8),
            }),
            now,
        );
        assert!(
            !late_changed,
            "late progress on a terminal plan must be ignored"
        );
        assert_eq!(store.plans[0].child_jobs, vec![TransferId(2)]);
        assert_eq!(store.jobs.len(), 2, "late child must not be inserted");
        assert_eq!(store.plans[0].planned_count, 1);
    }

    #[test]
    fn window_events_expose_their_remote_scope() {
        let scope = RemoteEventScope::new(TabId(3), SessionId(7), 2);

        let dir_loaded = WindowEvent::RemoteDirLoaded(RemoteScoped::new(
            scope.clone(),
            super::RemoteDirSnapshot {
                path: RemotePath::new("/srv"),
                entries: Vec::new(),
            },
        ));
        assert_eq!(dir_loaded.remote_scope(), Some(scope));

        let tab_connected = WindowEvent::TabConnected(RemoteScoped::new(
            RemoteEventScope::new(TabId(1), SessionId(5), 1),
            super::TabConnected {
                remote_root: RemotePath::new("/home/alex"),
            },
        ));
        assert!(tab_connected.remote_scope().is_some());
    }

    #[test]
    fn remote_scope_extracts_from_host_key_unknown() {
        let prompt = HostKeyPrompt {
            request_id: TrustRequestId(9),
            tab_id: TabId(2),
            session_id: SessionId(4),
            session_epoch: 3,
            host: "example.com".to_string(),
            port: 22,
            algorithm: "ssh-ed25519".to_string(),
            fingerprint_sha256: "SHA256:xyz".to_string(),
        };
        let event = WindowEvent::HostKeyUnknown(prompt);

        let scope = event
            .remote_scope()
            .expect("HostKeyUnknown should have a scope");
        assert_eq!(scope.tab_id, TabId(2));
        assert_eq!(scope.session_id, SessionId(4));
        assert_eq!(scope.session_epoch, 3);
    }

    #[test]
    fn remote_scope_extracts_from_host_key_mismatch() {
        let scope = RemoteEventScope::new(TabId(4), SessionId(6), 3);
        let event = WindowEvent::HostKeyMismatch(HostKeyMismatch {
            scope: scope.clone(),
            host: "example.com".to_string(),
            port: 22,
            expected_fingerprint_sha256: Some("SHA256:expected".to_string()),
            actual_fingerprint_sha256: "SHA256:actual".to_string(),
        });

        assert_eq!(event.remote_scope(), Some(scope));
    }

    #[test]
    fn process_events_route_away_from_windows() {
        let events = [
            AppEvent::TransferProgress(super::TransferProgress {
                transfer_id: TransferId(1),
                bytes_done: 0,
                bytes_total: Some(100),
            }),
            AppEvent::TransferCompleted {
                transfer_id: TransferId(1),
            },
            AppEvent::LocalEditModified {
                session_id: EditSessionId(4),
                temp_path: "/tmp/a".to_string(),
            },
        ];

        for event in events {
            assert!(
                matches!(event.route(), RoutedEvent::Process(_)),
                "process-owned events must be routed before any window sees them"
            );
        }
    }

    #[test]
    fn tab_store_open_close_lifecycle() {
        let mut store = PaneTabStore::default();

        // Open first tab — becomes active.
        let tab1 = PaneTabState::new_remote(TabId(1), "host-a", false);
        store.open_tab(tab1);
        assert_eq!(store.active_tab_id, Some(TabId(1)));
        assert_eq!(store.tabs.len(), 1);

        // Open second tab — first remains active.
        let tab2 = PaneTabState::new_remote(TabId(2), "host-b", false);
        store.open_tab(tab2);
        assert_eq!(store.active_tab_id, Some(TabId(1)));
        assert_eq!(store.tabs.len(), 2);

        // Close active tab — second tab becomes active.
        let removed = store.close_tab(TabId(1));
        assert!(removed.is_some(), "close_tab should return the removed tab");
        assert_eq!(store.active_tab_id, Some(TabId(2)));
        assert_eq!(store.tabs.len(), 1);

        // Close last tab — no active tab.
        store.close_tab(TabId(2));
        assert_eq!(store.active_tab_id, None);
        assert!(store.tabs.is_empty());

        // Close non-existent tab — returns None.
        assert!(store.close_tab(TabId(99)).is_none());
    }

    #[test]
    fn tab_store_remembers_distinct_activation_histories() {
        let mut first = PaneTabStore::default();
        for id in 1..=3 {
            first.open_tab(PaneTabState::new_remote(TabId(id), "host", false));
        }
        let mut second = first.clone();

        assert!(first.activate_tab(TabId(2)));
        assert!(first.activate_tab(TabId(1)));
        assert!(second.activate_tab(TabId(3)));
        assert!(second.activate_tab(TabId(1)));

        assert_eq!(first.recent_tabs(), &[TabId(1), TabId(2), TabId(3)]);
        assert_eq!(second.recent_tabs(), &[TabId(1), TabId(3), TabId(2)]);
        assert_ne!(first, second);
    }

    #[test]
    fn tab_store_recency_tracks_open_activate_and_close() {
        let mut store = PaneTabStore::default();
        for id in 1..=3 {
            store.open_tab(PaneTabState::new_remote(TabId(id), "host", false));
        }
        assert_eq!(store.active_tab_id(), Some(TabId(1)));
        assert_eq!(store.recent_tabs(), &[TabId(3), TabId(2), TabId(1)]);
        assert!(store.activate_tab(TabId(2)));
        assert!(store.activate_tab(TabId(2)));
        assert_eq!(store.recent_tabs(), &[TabId(2), TabId(3), TabId(1)]);
        assert!(!store.activate_tab(TabId(99)));
        assert_eq!(store.active_tab_id(), Some(TabId(2)));
        assert_eq!(store.recent_tabs(), &[TabId(2), TabId(3), TabId(1)]);

        assert!(store.close_tab(TabId(2)).is_some());
        assert_eq!(store.active_tab_id(), Some(TabId(1)));
        assert_eq!(store.recent_tabs(), &[TabId(1), TabId(3)]);
        assert!(store.close_tab(TabId(99)).is_none());
        assert!(store.close_tab(TabId(3)).is_some());
        assert_eq!(store.active_tab_id(), Some(TabId(1)));
        assert_eq!(store.recent_tabs(), &[TabId(1)]);
        assert!(store.close_tab(TabId(1)).is_some());
        assert_eq!(store.active_tab_id(), None);
        assert!(store.recent_tabs().is_empty());
    }

    #[test]
    fn begin_connect_increments_session_epoch() {
        let mut tab = PaneTabState::new_remote(TabId(1), "example.com", false);
        assert_eq!(tab.session_epoch, 0);

        tab.begin_connect(SessionId(10));
        assert_eq!(tab.session_epoch, 1);
        assert!(matches!(
            tab.remote().expect("remote tab").connection,
            ConnectionState::Connecting {
                session_id: SessionId(10),
                session_epoch: 1,
            }
        ));

        // Reconnect increments again.
        tab.begin_reconnect(SessionId(11));
        assert_eq!(tab.session_epoch, 2);
        assert!(matches!(
            tab.remote().expect("remote tab").connection,
            ConnectionState::Reconnecting {
                session_id: SessionId(11),
                session_epoch: 2,
                ..
            }
        ));
    }

    #[test]
    fn stale_host_key_unknown_event_rejected_after_reconnect() {
        let mut state = AppState::new();
        let mut tab = PaneTabState::new_remote(TabId(1), "example.com", false);
        tab.begin_connect(SessionId(10)); // epoch 1
        state.left.open_tab(tab);

        // Reconnect: epoch 2.
        state
            .find_tab_mut(TabId(1))
            .expect("tab must exist")
            .begin_reconnect(SessionId(11));

        // Old host key prompt (epoch 1) should be rejected.
        let stale_prompt = WindowEvent::HostKeyUnknown(HostKeyPrompt {
            request_id: TrustRequestId(1),
            tab_id: TabId(1),
            session_id: SessionId(10),
            session_epoch: 1,
            host: "example.com".to_string(),
            port: 22,
            algorithm: "ssh-ed25519".to_string(),
            fingerprint_sha256: "SHA256:old".to_string(),
        });
        assert!(
            !state.should_accept_event(&stale_prompt),
            "stale host key prompt must be rejected after reconnect"
        );

        // New host key prompt (epoch 2) should be accepted.
        let live_prompt = WindowEvent::HostKeyUnknown(HostKeyPrompt {
            request_id: TrustRequestId(2),
            tab_id: TabId(1),
            session_id: SessionId(11),
            session_epoch: 2,
            host: "example.com".to_string(),
            port: 22,
            algorithm: "ssh-ed25519".to_string(),
            fingerprint_sha256: "SHA256:new".to_string(),
        });
        assert!(
            state.should_accept_event(&live_prompt),
            "current host key prompt should be accepted"
        );
    }

    #[test]
    fn app_state_rejects_host_key_mismatch_from_old_session() {
        let mut state = AppState::new();
        state.right.open_tab(connected_tab(1, 11, 2));

        let event = WindowEvent::HostKeyMismatch(HostKeyMismatch {
            scope: RemoteEventScope::new(TabId(1), SessionId(10), 1),
            host: "example.com".to_string(),
            port: 22,
            expected_fingerprint_sha256: Some("SHA256:expected".to_string()),
            actual_fingerprint_sha256: "SHA256:actual".to_string(),
        });

        assert!(
            !state.should_accept_event(&event),
            "stale host key mismatch must be rejected"
        );
    }

    #[test]
    fn app_state_accepts_host_key_mismatch_from_current_session() {
        let mut state = AppState::new();
        state.right.open_tab(connected_tab(1, 11, 2));

        let event = WindowEvent::HostKeyMismatch(HostKeyMismatch {
            scope: RemoteEventScope::new(TabId(1), SessionId(11), 2),
            host: "example.com".to_string(),
            port: 22,
            expected_fingerprint_sha256: Some("SHA256:expected".to_string()),
            actual_fingerprint_sha256: "SHA256:actual".to_string(),
        });

        assert!(
            state.should_accept_event(&event),
            "current host key mismatch must be accepted"
        );
    }

    // ── Default sort rules (architecture §12) ──────────────────────────────

    fn remote_entry(name: &str, kind: super::FileKind, size: Option<u64>) -> super::RemoteEntry {
        super::RemoteEntry {
            name: name.to_string(),
            path: RemotePath::new(format!("/srv/{name}")),
            kind,
            size,
            permissions: None,
            modified_at: None,
            link_target: None,
        }
    }

    #[test]
    fn default_sort_puts_directories_first_then_name_ascending() {
        use super::FileKind;

        let mut entries = vec![
            remote_entry("zeta.txt", FileKind::File, Some(10)),
            remote_entry("Alpha", FileKind::Directory, None),
            remote_entry("beta.txt", FileKind::File, Some(5)),
            remote_entry("Gamma", FileKind::Directory, None),
        ];
        super::sort_entries(&mut entries, &super::FileSort::default());

        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "Gamma", "beta.txt", "zeta.txt"]);
    }

    #[test]
    fn name_sort_is_case_insensitive_with_stable_fallback() {
        use super::FileKind;

        let mut entries = vec![
            remote_entry("readme", FileKind::File, None),
            remote_entry("README", FileKind::File, None),
            remote_entry("banana", FileKind::File, None),
        ];
        super::sort_entries(&mut entries, &super::FileSort::default());

        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        // Case-insensitive: banana < readme/README; the equal-fold pair
        // orders deterministically by the case-sensitive fallback.
        assert_eq!(names, ["banana", "README", "readme"]);
    }

    #[test]
    fn size_sort_descending_keeps_directories_first() {
        use super::{FileKind, FileSort, FileSortField, SortDirection};

        let mut entries = vec![
            remote_entry("small.txt", FileKind::File, Some(1)),
            remote_entry("big.txt", FileKind::File, Some(1000)),
            remote_entry("dir", FileKind::Directory, None),
        ];
        super::sort_entries(
            &mut entries,
            &FileSort {
                field: FileSortField::Size,
                direction: SortDirection::Descending,
                directories_first: true,
            },
        );

        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["dir", "big.txt", "small.txt"]);
    }

    #[test]
    fn sort_ties_break_by_full_path_for_stability() {
        use super::FileKind;

        let mut entries = vec![
            super::RemoteEntry {
                name: "same.txt".to_string(),
                path: RemotePath::new("/srv/b/same.txt"),
                kind: FileKind::File,
                size: None,
                permissions: None,
                modified_at: None,
                link_target: None,
            },
            super::RemoteEntry {
                name: "same.txt".to_string(),
                path: RemotePath::new("/srv/a/same.txt"),
                kind: FileKind::File,
                size: None,
                permissions: None,
                modified_at: None,
                link_target: None,
            },
        ];
        super::sort_entries(&mut entries, &super::FileSort::default());

        assert_eq!(entries[0].path.as_str(), "/srv/a/same.txt");
        assert_eq!(entries[1].path.as_str(), "/srv/b/same.txt");
    }

    #[test]
    fn sort_entries_handles_ten_thousand_entries() {
        use super::FileKind;

        let mut entries: Vec<super::LocalEntry> = (0..10_000)
            .rev()
            .map(|i| super::LocalEntry {
                name: format!("file-{i:05}.txt"),
                path: LocalPath::new(format!("/tmp/file-{i:05}.txt")),
                kind: if i % 10 == 0 {
                    FileKind::Directory
                } else {
                    FileKind::File
                },
                size: Some(i as u64),
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            })
            .collect();

        super::sort_entries(&mut entries, &super::FileSort::default());

        // Directories first, then files sorted ascending
        assert_eq!(entries[0].kind, FileKind::Directory);
        assert_eq!(entries[0].name, "file-00000.txt");
        assert_eq!(entries[999].kind, FileKind::Directory);
        assert_eq!(entries[999].name, "file-09990.txt");
        assert_eq!(entries[1000].kind, FileKind::File);
        assert_eq!(entries[1000].name, "file-00001.txt");
        assert_eq!(entries[9999].name, "file-09999.txt");
    }

    #[test]
    fn sort_entries_handles_unicode_names() {
        use super::FileKind;

        let mut entries = vec![
            remote_entry("文档.txt", FileKind::File, None),
            remote_entry("alpha.txt", FileKind::File, None),
            remote_entry("中文.txt", FileKind::File, None),
            remote_entry("Alpha.txt", FileKind::File, None),
        ];
        super::sort_entries(&mut entries, &super::FileSort::default());
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["Alpha.txt", "alpha.txt", "中文.txt", "文档.txt"]);
    }

    #[test]
    fn path_parent_walks_to_root() {
        assert_eq!(
            RemotePath::new("/home/alex/docs").parent(),
            Some(RemotePath::new("/home/alex"))
        );
        assert_eq!(
            RemotePath::new("/home").parent(),
            Some(RemotePath::new("/"))
        );
        assert_eq!(RemotePath::new("/").parent(), None);
        assert_eq!(
            LocalPath::new("/Users/alex/").parent(),
            Some(LocalPath::new("/Users"))
        );
    }

    #[test]
    fn symlink_target_resolves_against_the_link_directory() {
        assert_eq!(
            RemotePath::new("/srv/links/latest").resolve_link_target("releases/1.2/app"),
            RemotePath::new("/srv/links/releases/1.2/app")
        );
        assert_eq!(
            RemotePath::new("/srv/links/latest").resolve_link_target("/opt/app"),
            RemotePath::new("/opt/app")
        );
        // Lexical normalization is only trustworthy without `..`: the actor
        // uses it only as a REALPATH-less fallback and rejects any target that
        // contains `..`, because a symlinked parent changes what `..` means.
        assert_eq!(
            RemotePath::new("/srv/a/link").resolve_link_target("../b//./c"),
            RemotePath::new("/srv/b/c")
        );
        assert_eq!(
            RemotePath::new("/link").resolve_link_target("../../escape"),
            RemotePath::new("/escape")
        );
    }

    #[test]
    fn entry_resolution_lookup_prefers_the_write_through_path() {
        let mut store = EditSessionStore::new();
        // Older session: the link was opened when it still pointed at
        // releases/1.txt.
        let old_id = store.next_id();
        let mut old = sample_edit_session(EditPhase::Editing);
        old.id = old_id;
        old.remote_path = RemotePath::new("/srv/latest.txt");
        old.io_path = RemotePath::new("/srv/releases/1.txt");
        store.register(old);

        // Newer session: the same link now points at releases/2.txt, so a
        // second session exists whose `remote_path` matches the old one.
        let new_id = store.next_id();
        let mut new = sample_edit_session(EditPhase::Editing);
        new.id = new_id;
        new.remote_path = RemotePath::new("/srv/latest.txt");
        new.io_path = RemotePath::new("/srv/releases/2.txt");
        store.register(new);

        // Looking up the real target must select the session bound to it, not
        // the older link session that happens to share the path name.
        assert_eq!(
            store
                .find_for_tab_path(crate::TabId(1), &RemotePath::new("/srv/releases/2.txt"))
                .map(|session| session.id),
            Some(new_id)
        );
        // A bare link path with two candidates resolves to the newest session,
        // never an arbitrary insertion order.
        assert_eq!(
            store
                .find_for_tab_path(crate::TabId(1), &RemotePath::new("/srv/latest.txt"))
                .map(|session| session.id),
            Some(new_id)
        );
        assert_eq!(
            store
                .find_active_for_remote_path(
                    &sample_connection_key(),
                    &RemotePath::new("/srv/latest.txt")
                )
                .map(|session| session.io_path.clone()),
            Some(RemotePath::new("/srv/releases/2.txt")),
            "the opened-link lookup reports the target it is bound to"
        );
    }

    #[test]
    fn edit_dedup_follows_the_write_through_target() {
        let mut store = EditSessionStore::new();
        let id = store.next_id();
        let mut session = sample_edit_session(EditPhase::Editing);
        session.id = id;
        session.remote_path = RemotePath::new("/srv/latest.txt");
        session.io_path = RemotePath::new("/srv/releases/2.txt");
        store.register(session);

        // Opening the link or its target must find the same session, or two
        // editors would race on one file with independent baselines.
        assert!(
            store
                .find_active(
                    &sample_connection_key(),
                    &RemotePath::new("/srv/releases/2.txt")
                )
                .is_some()
        );
        assert!(
            store
                .find_active(
                    &sample_connection_key(),
                    &RemotePath::new("/srv/latest.txt")
                )
                .is_none(),
            "dedup keys on the write-through path, not the link"
        );
        assert!(
            store
                .find_for_tab_path(crate::TabId(1), &RemotePath::new("/srv/latest.txt"))
                .is_some(),
            "selection still matches the path the user sees"
        );
    }

    #[test]
    fn local_entries_sort_with_same_rules() {
        use super::FileKind;

        let mut entries = vec![
            super::LocalEntry {
                name: "notes.txt".to_string(),
                path: LocalPath::new("/Users/alex/notes.txt"),
                kind: FileKind::File,
                size: Some(3),
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            },
            super::LocalEntry {
                name: "Documents".to_string(),
                path: LocalPath::new("/Users/alex/Documents"),
                kind: FileKind::Directory,
                size: None,
                permissions: None,
                modified_at: None,
                link_target: None,
                is_hidden: false,
            },
        ];
        super::sort_entries(&mut entries, &super::FileSort::default());

        assert_eq!(entries[0].name, "Documents");
        assert_eq!(entries[1].name, "notes.txt");
    }

    #[test]
    fn timestamp_serializes_as_unix_seconds() {
        let ts = Timestamp::from_secs_since_epoch(1_234_567_890);
        let json = serde_json::to_string(&ts).expect("serialize");
        assert_eq!(json, "1234567890");
        let restored: Timestamp = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored, ts);
    }

    #[test]
    fn edit_phase_and_snapshot_construct() {
        let snap = crate::RemoteSnapshot {
            size: Some(10),
            modified_at: Some(crate::Timestamp::from_secs_since_epoch(5)),
        };
        assert_eq!(snap.size, Some(10));
        assert_eq!(crate::EditSessionId(3), crate::EditSessionId(3));
        let phase = crate::EditPhase::Editing;
        assert_eq!(phase, crate::EditPhase::Editing);
    }

    fn sample_edit_session(phase: crate::EditPhase) -> crate::EditSession {
        crate::EditSession {
            id: crate::EditSessionId(1),
            remote_path: crate::RemotePath::new("/srv/a.txt"),
            io_path: crate::RemotePath::new("/srv/a.txt"),
            tab_id: crate::TabId(1),
            session_epoch: 1,
            profile_id: crate::ProfileId(1),
            connection_key: sample_connection_key(),
            local_temp_path: crate::LocalPath::new("/tmp/edits/1/a.txt"),
            phase,
            remote_snapshot: crate::RemoteSnapshot {
                size: Some(10),
                modified_at: Some(crate::Timestamp::from_secs_since_epoch(100)),
            },
            pending_check_id: None,
            checking_local_mtime: None,
            local_modified: false,
            local_baseline: None,
        }
    }

    #[test]
    fn timestamp_truncated_to_secs_drops_sub_second_component() {
        let sub_second = crate::Timestamp::from_system_time(
            std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_234_837),
        );
        let truncated = sub_second.truncated_to_secs();
        assert_eq!(truncated, crate::Timestamp::from_secs_since_epoch(1_234));
        // Already whole-second timestamps are unchanged.
        let whole = crate::Timestamp::from_secs_since_epoch(1_234);
        assert_eq!(whole.truncated_to_secs(), whole);
    }

    #[test]
    fn snapshot_agrees_at_second_granularity_absorbs_sub_second_noise() {
        let sub_second = crate::RemoteSnapshot {
            size: Some(20),
            modified_at: Some(crate::Timestamp::from_system_time(
                std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_234_837),
            )),
        };
        let whole_second = crate::RemoteSnapshot {
            size: Some(20),
            modified_at: Some(crate::Timestamp::from_secs_since_epoch(1_234)),
        };
        // Same size + same whole second, differing only by sub-second noise.
        assert!(sub_second.agrees_at_second_granularity(whole_second));
        // truncated_to_secs makes them byte-for-byte equal.
        assert_eq!(sub_second.truncated_to_secs(), whole_second);
        // A different whole second is a real change, not noise.
        let next_second = crate::RemoteSnapshot {
            size: Some(20),
            modified_at: Some(crate::Timestamp::from_secs_since_epoch(1_235)),
        };
        assert!(!sub_second.agrees_at_second_granularity(next_second));
        // A different size is a real change even at the same second.
        let bigger = crate::RemoteSnapshot {
            size: Some(21),
            modified_at: Some(crate::Timestamp::from_secs_since_epoch(1_234)),
        };
        assert!(!whole_second.agrees_at_second_granularity(bigger));
    }

    #[test]
    fn editing_sessions_for_tab_excludes_other_tabs_and_non_editing() {
        let mut store = crate::EditSessionStore::new();
        let mut with = |tab: u64, phase: crate::EditPhase| {
            let id = store.next_id();
            let mut session = sample_edit_session(phase);
            session.id = id;
            session.tab_id = crate::TabId(tab);
            store.register(session);
            id
        };
        let editing_tab1 = with(1, crate::EditPhase::Editing);
        let _conflict_tab1 = with(1, crate::EditPhase::RemoteConflict);
        let _editing_tab2 = with(2, crate::EditPhase::Editing);

        let ids: Vec<_> = store
            .editing_sessions_for_tab(crate::TabId(1))
            .map(|s| s.id)
            .collect();
        assert_eq!(
            ids,
            vec![editing_tab1],
            "only the Editing session on tab 1 is yielded"
        );
    }

    #[test]
    fn remote_edit_snapshot_events_are_remote_scoped() {
        let scope = RemoteEventScope::new(TabId(1), SessionId(2), 3);
        let checked = AppEvent::RemoteEditSnapshotChecked(RemoteScoped::new(
            scope.clone(),
            RemoteEditSnapshotChecked {
                edit_session_id: EditSessionId(4),
                check_id: EditCheckId(5),
                path: RemotePath::new("/srv/a.txt"),
                snapshot: crate::RemoteSnapshot {
                    size: Some(10),
                    modified_at: Some(Timestamp::from_secs_since_epoch(100)),
                },
            },
        ));
        let failed = AppEvent::RemoteEditSnapshotCheckFailed(RemoteScoped::new(
            scope.clone(),
            RemoteEditSnapshotCheckFailed {
                edit_session_id: EditSessionId(4),
                check_id: EditCheckId(5),
                path: RemotePath::new("/srv/a.txt"),
                error: crate::UserFacingError::new(
                    crate::ErrorCode::Unknown,
                    "Could not check remote file",
                    "detail",
                ),
            },
        ));
        let dispatch_failed =
            AppEvent::RemoteEditSnapshotDispatchFailed(RemoteEditSnapshotDispatchFailed {
                tab_id: TabId(1),
                session_epoch: 3,
                edit_session_id: EditSessionId(4),
                check_id: EditCheckId(5),
                path: RemotePath::new("/srv/a.txt"),
                error: crate::UserFacingError::new(
                    crate::ErrorCode::Unknown,
                    "Could not check remote file",
                    "detail",
                ),
            });

        // The two actor outcomes carry the live scope for the edit-check sink.
        let AppEvent::RemoteEditSnapshotChecked(checked_payload) = &checked else {
            panic!("expected a checked outcome");
        };
        assert_eq!(checked_payload.scope, scope);
        let AppEvent::RemoteEditSnapshotCheckFailed(failed_payload) = &failed else {
            panic!("expected a failed outcome");
        };
        assert_eq!(failed_payload.scope, scope);

        // All three outcomes are applied by the process-owned edit-check sink,
        // so no window's stale-event guard sees them. The dispatch failure is
        // epoch-correlated and carries no scope.
        for event in [checked, failed, dispatch_failed] {
            assert!(matches!(
                event.route(),
                RoutedEvent::Process(ProcessEvent::EditCheck(_))
            ));
        }
    }

    #[test]
    fn store_find_active_treats_checking_remote_as_live() {
        let mut store = EditSessionStore::new();
        let mut session = sample_edit_session(EditPhase::CheckingRemote);
        session.id = store.next_id();
        store.register(session);
        // find_active matches on (connection_key, remote_path) alone and every
        // stored session is a live phase, so CheckingRemote must be returned
        // and block a re-edit of the same file.
        assert!(
            store
                .find_active(&sample_connection_key(), &RemotePath::new("/srv/a.txt"))
                .is_some(),
            "a CheckingRemote session is still an active edit"
        );
    }

    #[test]
    fn store_reconnect_resets_checking_remote_for_retry() {
        let mut store = EditSessionStore::new();
        let mut session = sample_edit_session(EditPhase::CheckingRemote);
        session.id = store.next_id();
        session.pending_check_id = Some(EditCheckId(9));
        session.checking_local_mtime = Some(Timestamp::from_secs_since_epoch(200));
        store.register(session.clone());

        store.update_epoch_for_tab(crate::TabId(1), 2, Some(&sample_connection_key()));

        let stored = store
            .find_active(&sample_connection_key(), &RemotePath::new("/srv/a.txt"))
            .expect("session survives reconnect");
        assert_eq!(
            stored.phase,
            EditPhase::Editing,
            "a CheckingRemote session reverts to Editing on reconnect"
        );
        assert_eq!(
            stored.pending_check_id, None,
            "pending check id is cleared on reconnect"
        );
        assert_eq!(
            stored.checking_local_mtime, None,
            "checking local mtime is cleared on reconnect"
        );
        assert_eq!(stored.session_epoch, 2, "epoch is bumped on reconnect");
    }

    /// The connection identity every edit-session fixture shares; tests that
    /// exercise dedup build variants of it (different host or session).
    fn sample_connection_key() -> ConnectionKey {
        ConnectionKey::new(
            &ConnectionSettings {
                host: "srv.example.com".into(),
                port: 22,
                username: "alex".into(),
                auth: AuthCredential::Password {
                    password: "unused".into(),
                },
                route: crate::ResolvedConnectionRoute::Direct,
            },
            ConnectionPoolIdentity::Saved(AuthFingerprint {
                method: AuthMethodKind::Password,
                secret_ref: Some(SecretRef::keychain_ref(ProfileId(1), "password")),
                private_key_path_hash: None,
                profile_revision: 1,
                saved_profile_id: Some(ProfileId(1)),
                jump_profile_revision: None,
            }),
        )
    }

    fn store_session(
        id_hint: u64,
        profile: u64,
        path: &str,
        phase: crate::EditPhase,
    ) -> crate::EditSession {
        let mut session = sample_edit_session(phase);
        session.id = crate::EditSessionId(id_hint);
        session.remote_path = crate::RemotePath::new(path);
        session.profile_id = crate::ProfileId(profile);
        session.local_temp_path = crate::LocalPath::new(format!("/tmp/edits/{id_hint}"));
        session
    }

    #[test]
    fn store_register_find_and_remove() {
        let mut store = crate::EditSessionStore::new();
        let id = store.next_id();
        let mut s = store_session(id.0, 1, "/srv/a.txt", crate::EditPhase::Downloading);
        s.id = id;
        store.register(s);
        assert!(
            store
                .find_by_temp_path(&crate::LocalPath::new(format!("/tmp/edits/{}", id.0)))
                .is_some()
        );
        assert!(
            store
                .find_active(&sample_connection_key(), &RemotePath::new("/srv/a.txt"))
                .is_some()
        );
        assert!(store.get(id).is_some());
        assert!(store.remove(id).is_some());
        assert!(store.get(id).is_none());
    }

    #[test]
    fn store_dedup_by_connection_key_and_remote_path() {
        let mut store = crate::EditSessionStore::new();
        let id1 = store.next_id();
        let mut s1 = store_session(id1.0, 1, "/srv/a.txt", crate::EditPhase::Editing);
        s1.id = id1;
        store.register(s1);
        // 同 connection+path 已有活跃会话可被查到；不同 path 或不同物理连接
        // （另一台服务器 / 另一条手工连接）查不到。
        assert!(
            store
                .find_active(&sample_connection_key(), &RemotePath::new("/srv/a.txt"))
                .is_some()
        );
        assert!(
            store
                .find_active(&sample_connection_key(), &RemotePath::new("/srv/b.txt"))
                .is_none()
        );
        // Same profile record re-pointed at another host: the old session must
        // not be hit (its key carries the old host).
        let other_host = ConnectionKey::new(
            &ConnectionSettings {
                host: "other.example.com".into(),
                port: 22,
                username: "alex".into(),
                auth: AuthCredential::Password {
                    password: "unused".into(),
                },
                route: crate::ResolvedConnectionRoute::Direct,
            },
            ConnectionPoolIdentity::Ephemeral(SessionId(9)),
        );
        assert!(
            store
                .find_active(&other_host, &RemotePath::new("/srv/a.txt"))
                .is_none(),
            "a different physical connection must not reuse another connection's edit"
        );
        // Two manual connections to two servers share ProfileId(0), so only the
        // Ephemeral(SessionId) half of the key can tell them apart.
        let manual_a = ConnectionKey::new(
            &ConnectionSettings {
                host: "a.example.com".into(),
                port: 22,
                username: "alex".into(),
                auth: AuthCredential::Password {
                    password: "unused".into(),
                },
                route: crate::ResolvedConnectionRoute::Direct,
            },
            ConnectionPoolIdentity::Ephemeral(SessionId(1)),
        );
        let manual_b = ConnectionKey::new(
            &ConnectionSettings {
                host: "b.example.com".into(),
                port: 22,
                username: "alex".into(),
                auth: AuthCredential::Password {
                    password: "unused".into(),
                },
                route: crate::ResolvedConnectionRoute::Direct,
            },
            ConnectionPoolIdentity::Ephemeral(SessionId(2)),
        );
        let id2 = store.next_id();
        let mut s2 = store_session(id2.0, 0, "/srv/a.txt", crate::EditPhase::Editing);
        s2.id = id2;
        s2.connection_key = manual_a.clone();
        store.register(s2);
        assert!(
            store
                .find_active(&manual_a, &RemotePath::new("/srv/a.txt"))
                .is_some()
        );
        assert!(
            store
                .find_active(&manual_b, &RemotePath::new("/srv/a.txt"))
                .is_none(),
            "two manual connections to different servers must not share an edit"
        );
    }

    #[test]
    fn store_find_active_matches_live_phases_only() {
        // Every stored phase is live, so `find_active` must return a session in
        // any of them (blocking a duplicate edit)...
        for phase in [
            crate::EditPhase::Downloading,
            crate::EditPhase::Editing,
            crate::EditPhase::UploadingBack,
            crate::EditPhase::RemoteConflict,
        ] {
            let mut store = crate::EditSessionStore::new();
            let id = store.next_id();
            let mut s = store_session(id.0, 1, "/srv/a.txt", phase.clone());
            s.id = id;
            store.register(s);
            assert!(
                store
                    .find_active(&sample_connection_key(), &RemotePath::new("/srv/a.txt"))
                    .is_some(),
                "a live {phase:?} session must block a re-edit"
            );
            // ...and once a (e.g. failed) session is removed, the same file is
            // free to be edited again.
            store.remove(id);
            assert!(
                store
                    .find_active(&sample_connection_key(), &RemotePath::new("/srv/a.txt"))
                    .is_none(),
                "removing the session must unblock re-editing (was {phase:?})"
            );
        }
    }

    #[test]
    fn store_conflict_sessions_filters_phase() {
        let mut store = crate::EditSessionStore::new();
        let a = store.next_id();
        let mut sa = store_session(a.0, 1, "/a", crate::EditPhase::RemoteConflict);
        sa.id = a;
        store.register(sa);
        let b = store.next_id();
        let mut sb = store_session(b.0, 1, "/b", crate::EditPhase::Editing);
        sb.id = b;
        store.register(sb);
        assert_eq!(store.conflict_sessions().count(), 1);
    }

    /// Register a session on an explicit tab so tab-scoped store operations can
    /// be exercised. `store_session` alone always uses `TabId(1)`.
    fn store_session_on_tab(
        store: &mut crate::EditSessionStore,
        tab: u64,
        path: &str,
        epoch: u64,
    ) -> crate::EditSessionId {
        let id = store.next_id();
        let mut session = store_session(id.0, 1, path, crate::EditPhase::Editing);
        session.id = id;
        session.tab_id = crate::TabId(tab);
        session.session_epoch = epoch;
        store.register(session);
        id
    }

    #[test]
    fn store_remove_for_tab_removes_only_that_tab_and_returns_them() {
        let mut store = crate::EditSessionStore::new();
        let a = store_session_on_tab(&mut store, 1, "/srv/a.txt", 1);
        let b = store_session_on_tab(&mut store, 1, "/srv/b.txt", 1);
        let other = store_session_on_tab(&mut store, 2, "/srv/c.txt", 1);

        let removed = store.remove_for_tab(crate::TabId(1));

        let removed_ids: std::collections::HashSet<_> = removed.iter().map(|s| s.id).collect();
        assert_eq!(removed_ids, std::collections::HashSet::from([a, b]));
        assert!(store.get(a).is_none(), "tab-1 session a removed");
        assert!(store.get(b).is_none(), "tab-1 session b removed");
        assert!(store.get(other).is_some(), "tab-2 session untouched");
    }

    #[test]
    fn store_update_epoch_for_tab_refreshes_only_that_tab() {
        let mut store = crate::EditSessionStore::new();
        let a = store_session_on_tab(&mut store, 1, "/srv/a.txt", 1);
        let other = store_session_on_tab(&mut store, 2, "/srv/c.txt", 1);

        let matching_key = store
            .get(a)
            .expect("session a exists")
            .connection_key
            .clone();
        store.update_epoch_for_tab(crate::TabId(1), 5, Some(&matching_key));

        assert_eq!(
            store.get(a).expect("session a survives").session_epoch,
            5,
            "tab-1 session epoch refreshed to the reconnect epoch"
        );
        assert_eq!(
            store.get(other).expect("session c survives").session_epoch,
            1,
            "tab-2 session epoch left untouched"
        );
    }

    #[test]
    fn clear_terminal_removes_completed_jobs_and_orphaned_plans() {
        let mut store = TransferStore {
            just_finished_plan: None,
            jobs: vec![
                TransferJob {
                    id: TransferId(1),
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new("/tmp/a.txt")),
                    destination: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
                    state: TransferState::Completed,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::Ask,
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(0),
                },
                TransferJob {
                    id: TransferId(2),
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new("/tmp/b.txt")),
                    destination: TransferEndpoint::Remote(RemotePath::new("/srv/b.txt")),
                    state: TransferState::Running {
                        bytes_done: 512,
                        bytes_total: Some(1024),
                        started_at: Timestamp::from_secs_since_epoch(0),
                    },
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::Ask,
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(0),
                },
            ],
            plans: vec![TransferPlan {
                id: TransferPlanId(1),
                root_job_id: TransferId(1),
                remote_connection_key: None,
                source_root: TransferEndpoint::Local(LocalPath::new("/tmp")),
                destination_root: TransferEndpoint::Remote(RemotePath::new("/srv")),
                state: TransferPlanState::Completed,
                planned_count: 1,
                total_bytes: Some(10),
                child_jobs: vec![TransferId(1)],
                conflict_policy: ConflictPolicy::Ask,
            }],
            pending_conflicts: Vec::new(),
        };

        let changed = store.clear_terminal();
        assert!(changed);
        assert_eq!(store.jobs.len(), 1);
        assert_eq!(store.jobs[0].id, TransferId(2));
        assert_eq!(
            store.plans.len(),
            0,
            "orphaned plan should be removed with its last job"
        );
    }

    #[test]
    fn clear_terminal_preserves_plan_with_remaining_jobs() {
        let mut store = TransferStore {
            just_finished_plan: None,
            jobs: vec![
                TransferJob {
                    id: TransferId(1),
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new("/tmp/a.txt")),
                    destination: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
                    state: TransferState::Completed,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::Ask,
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(0),
                },
                TransferJob {
                    id: TransferId(2),
                    direction: TransferDirection::Upload,
                    source: TransferEndpoint::Local(LocalPath::new("/tmp/b.txt")),
                    destination: TransferEndpoint::Remote(RemotePath::new("/srv/b.txt")),
                    state: TransferState::Running {
                        bytes_done: 0,
                        bytes_total: Some(1024),
                        started_at: Timestamp::from_secs_since_epoch(0),
                    },
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::Ask,
                    warnings: Vec::new(),
                    created_at: Timestamp::from_secs_since_epoch(0),
                },
            ],
            plans: vec![TransferPlan {
                id: TransferPlanId(1),
                root_job_id: TransferId(9),
                remote_connection_key: None,
                source_root: TransferEndpoint::Local(LocalPath::new("/tmp")),
                destination_root: TransferEndpoint::Remote(RemotePath::new("/srv")),
                state: TransferPlanState::Queued,
                planned_count: 2,
                total_bytes: Some(20),
                child_jobs: vec![TransferId(1), TransferId(2)],
                conflict_policy: ConflictPolicy::Ask,
            }],
            pending_conflicts: Vec::new(),
        };

        assert!(
            !store.clear_terminal(),
            "completed child of an active plan must not be cleared before the plan finalizes"
        );
        assert_eq!(store.jobs.len(), 2);
        assert_eq!(store.plans.len(), 1, "plan kept because job 2 still exists");
    }

    #[test]
    fn clear_terminal_returns_false_when_nothing_to_clear() {
        let mut store = TransferStore {
            just_finished_plan: None,
            jobs: vec![TransferJob {
                id: TransferId(1),
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new("/tmp/a.txt")),
                destination: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
                state: TransferState::Queued,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::Ask,
                warnings: Vec::new(),
                created_at: Timestamp::from_secs_since_epoch(0),
            }],
            plans: Vec::new(),
            pending_conflicts: Vec::new(),
        };

        assert!(!store.clear_terminal());
    }

    #[test]
    fn local_read_guard_rejects_stale_epochs_and_paths() {
        let path_a = LocalPath::new("/tmp/a");
        let path_b = LocalPath::new("/tmp/b");
        let mut tab = PaneTabState::new_local(TabId(1), "t", Some(path_a.clone()), false);

        let first = tab.begin_local_read();

        // Matching epoch + matching path applies.
        assert!(tab.accepts_local_result(first, &path_a));
        assert!(tab.accepts_local_epoch(first));

        // A newer request invalidates the in-flight result.
        let second = tab.begin_local_read();
        assert!(!tab.accepts_local_result(first, &path_a));
        assert!(!tab.accepts_local_epoch(first));

        // Same epoch but navigated elsewhere does not apply.
        tab.local_mut().expect("local tab").path = Some(path_b.clone());
        assert!(!tab.accepts_local_result(second, &path_a));
    }

    #[test]
    fn begin_local_read_marks_the_pane_loading_until_the_matching_read_finishes() {
        let path = LocalPath::new("/tmp/loading");
        let mut tab = PaneTabState::new_local(TabId(1), "t", Some(path), false);
        assert!(
            !tab.local().expect("local tab").is_loading,
            "a fresh local pane is not loading"
        );

        let first = tab.begin_local_read();
        assert!(
            tab.local().expect("local tab").is_loading,
            "starting a local read must mark the pane loading so the UI does not call it empty"
        );

        tab.finish_local_read(first.saturating_sub(1));
        assert!(
            tab.local().expect("local tab").is_loading,
            "a stale finish must not clear a newer in-flight read"
        );

        tab.finish_local_read(first);
        assert!(
            !tab.local().expect("local tab").is_loading,
            "the matching read must clear loading"
        );
    }

    #[test]
    fn local_read_epoch_dies_with_the_tab() {
        // The guard lives on PaneTabState, so closing a tab cannot leave a
        // stale side-table entry behind for a future tab to collide with.
        let mut state = AppState::default();
        state.left.open_tab(PaneTabState::new_local(
            TabId(1),
            "one",
            Some(LocalPath::new("/tmp")),
            false,
        ));
        let tab_id = state.left.active_tab_id().expect("tab must exist");
        let epoch = state
            .find_tab_mut(tab_id)
            .expect("tab must exist")
            .begin_local_read();
        assert_eq!(epoch, 1);

        state.close_tab(tab_id, TabId(2));
        assert_ne!(
            state.left.active_tab_id(),
            Some(tab_id),
            "replacement tab must never reuse the closed id"
        );
        assert_eq!(state.left.active_tab_id(), Some(TabId(2)));
        assert!(
            state
                .left
                .active_tab()
                .expect("replacement tab exists")
                .is_empty()
        );
    }

    #[test]
    fn pane_nav_history_push_back_forward_and_trim() {
        use super::PaneNavHistory as History;

        let mut history = History::default();
        history.push_navigating_from(Some("/a"), "/b");
        assert_eq!(history.back, vec!["/a".to_string()]);
        assert!(history.forward.is_empty());

        // Same-path navigation records nothing.
        history.push_navigating_from(Some("/b"), "/b");
        assert_eq!(history.back.len(), 1);

        // Missing current path records nothing.
        history.push_navigating_from(None, "/z");
        assert_eq!(history.back.len(), 1);

        // Back on an empty stack returns nothing and records no forward.
        let mut empty = History::default();
        assert_eq!(empty.go_back("/here"), None);
        assert!(empty.forward.is_empty());

        assert_eq!(history.go_back("/b"), Some("/a".to_string()));
        assert_eq!(history.forward, vec!["/b".to_string()]);
        assert_eq!(history.go_forward("/a"), Some("/b".to_string()));
        assert!(history.back.contains(&"/a".to_string()));

        // A fresh push clears forward.
        history.push_navigating_from(Some("/b"), "/c");
        assert!(history.forward.is_empty());

        // Back stack trims to MAX.
        for i in 0..(History::MAX + 5) {
            history.push_navigating_from(Some(&format!("/{i}")), &format!("/{}", i + 1));
        }
        assert_eq!(history.back.len(), History::MAX);
    }

    #[test]
    fn new_connection_capabilities_are_redacted_and_classified() {
        let settings = crate::ConnectionSettings {
            host: "target.example".into(),
            port: 22,
            username: "alex".into(),
            auth: crate::AuthCredential::SshAgent { socket_path: None },
            route: crate::ResolvedConnectionRoute::ProxyCommand {
                command: "secret-proxy --token hidden".into(),
            },
        };
        let debug = format!("{settings:?}");
        assert!(!debug.contains("secret-proxy"));
        assert!(!debug.contains("hidden"));
        let route_debug = format!(
            "{:?}",
            crate::ConnectionRoute::ProxyCommand {
                command: "proxy --token hidden".into(),
            }
        );
        assert!(!route_debug.contains("hidden"));
        assert_eq!(
            crate::AuthMethod::KeyboardInteractive.kind(),
            crate::AuthMethodKind::KeyboardInteractive
        );
        assert_eq!(
            crate::AuthMethod::SshAgent { socket_path: None }.kind(),
            crate::AuthMethodKind::SshAgent
        );
    }

    #[test]
    fn keyboard_interactive_prompt_is_remote_scoped() {
        let scope = crate::RemoteEventScope::new(crate::TabId(2), crate::SessionId(3), 4);
        let event =
            crate::WindowEvent::KeyboardInteractivePrompt(crate::KeyboardInteractivePrompt {
                request_id: crate::KeyboardInteractiveRequestId(5),
                scope: scope.clone(),
                name: "Verification".into(),
                instruction: "Enter code".into(),
                prompts: vec![crate::KeyboardInteractivePromptField {
                    prompt: "Code:".into(),
                    echo: false,
                }],
            });
        assert_eq!(event.remote_scope(), Some(scope));
    }

    #[test]
    fn editor_rule_matches_case_insensitive_and_glob() {
        let rule_py = crate::EditorRule::new("*.py", "VSCode");
        assert!(rule_py.matches("main.py"));
        assert!(rule_py.matches("MAIN.PY"));
        assert!(rule_py.matches("script.Py"));
        assert!(!rule_py.matches("main.rs"));
        // '*' must not match '/'
        assert!(!rule_py.matches("sub/main.py"));

        let rule_docker = crate::EditorRule::new("Dockerfile*", "VSCode");
        assert!(rule_docker.matches("Dockerfile"));
        assert!(rule_docker.matches("dockerfile.dev"));
        assert!(rule_docker.matches("DOCKERFILE.PROD"));
        assert!(!rule_docker.matches("other.txt"));

        let rule_single = crate::EditorRule::new("test_?.rs", "RustRover");
        assert!(rule_single.matches("test_1.rs"));
        assert!(rule_single.matches("TEST_A.RS"));
        assert!(!rule_single.matches("test_12.rs"));
        assert!(!rule_single.matches("test_.rs"));
        // '?' must not match '/'
        assert!(!rule_single.matches("test_/.rs"));

        let rule_exact = crate::EditorRule::new("Makefile", "Sublime");
        assert!(rule_exact.matches("Makefile"));
        assert!(rule_exact.matches("makefile"));
        assert!(rule_exact.matches("MAKEFILE"));
        assert!(!rule_exact.matches("Makefile.bak"));
    }

    #[test]
    fn editor_rule_glob_does_not_backtrack_exponentially() {
        // A pattern with many stars against a long non-match is the classic
        // exponential case for naive recursion; the matcher must stay linear.
        let pathological = crate::EditorRule::new("*a*a*a*a*a*a*a*a*a*a*b", "Slow");
        assert!(!pathological.matches(&"a".repeat(200)));

        let long_match = crate::EditorRule::new("*a*a*b", "Fast");
        assert!(long_match.matches(&format!("{}b", "a".repeat(200))));
    }

    #[test]
    fn editor_rules_longest_suffix_first_and_fallback() {
        let rules = vec![
            crate::EditorRule::new("*.gz", "GzipViewer"),
            crate::EditorRule::new("*.tar.gz", "ArchiveUtility"),
            crate::EditorRule::new("*.json", "JSONEditor1"),
            crate::EditorRule::new("*.json", "JSONEditor2"),
        ];

        // Longest suffix wins even when *.gz is defined earlier in the slice
        assert_eq!(
            crate::resolve_editor_app("backup.tar.gz", &rules, None),
            Some("ArchiveUtility")
        );
        // Single extension matches when tar.gz does not
        assert_eq!(
            crate::resolve_editor_app("data.gz", &rules, None),
            Some("GzipViewer")
        );
        // Ties in suffix length resolve with first-match-wins
        assert_eq!(
            crate::resolve_editor_app("settings.json", &rules, None),
            Some("JSONEditor1")
        );
        // Fallback is used when no rule matches
        assert_eq!(
            crate::resolve_editor_app("readme.txt", &rules, Some("DefaultText")),
            Some("DefaultText")
        );
        assert_eq!(crate::resolve_editor_app("readme.txt", &rules, None), None);
    }

    #[test]
    fn sort_editor_rules_orders_by_suffix_length_descending() {
        let mut rules = vec![
            crate::EditorRule::new("*.gz", "GzipViewer"),
            crate::EditorRule::new("Dockerfile", "DockerApp"),
            crate::EditorRule::new("*.tar.gz", "ArchiveUtility"),
            crate::EditorRule::new("*.txt", "TextA"),
            crate::EditorRule::new("*.md", "TextB"),
        ];

        crate::sort_editor_rules(&mut rules);

        // Dockerfile has suffix length 10
        assert_eq!(rules[0].pattern, "Dockerfile");
        // *.tar.gz has suffix length 7
        assert_eq!(rules[1].pattern, "*.tar.gz");
        // *.txt, *.md, *.gz all have suffix length 3 or 4:
        // .tar.gz (7), .gz (3), .txt (4), .md (3)
        assert_eq!(rules[2].pattern, "*.txt");
        // Equal suffix lengths preserve relative order: *.gz came before *.md
        assert_eq!(rules[3].pattern, "*.gz");
        assert_eq!(rules[4].pattern, "*.md");
    }
    /// Finishing a plan with thousands of files must not be quadratic: the
    /// reducer sees one completion per file, and a per-completion scan of the
    /// plan's jobs would freeze the UI thread for the whole transfer.
    #[test]
    fn finishing_a_large_plan_stays_linear() {
        const CHILDREN: u64 = 2_000;
        let now = Timestamp::from_secs_since_epoch(1);
        let plan_id = TransferPlanId(1);
        let job = |id: u64, state: super::TransferState| super::TransferJob {
            id: TransferId(id),
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new(format!("/tmp/{id}"))),
            destination: TransferEndpoint::Remote(RemotePath::new(format!("/srv/{id}"))),
            state,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };

        let mut store = super::TransferStore::default();
        store.plans.push(super::TransferPlan {
            id: plan_id,
            root_job_id: TransferId(1),
            remote_connection_key: None,
            source_root: TransferEndpoint::Local(LocalPath::new("/tmp")),
            destination_root: TransferEndpoint::Remote(RemotePath::new("/srv")),
            state: super::TransferPlanState::Queued,
            planned_count: CHILDREN as usize,
            total_bytes: None,
            child_jobs: (0..CHILDREN).map(|index| TransferId(index + 2)).collect(),
            conflict_policy: super::ConflictPolicy::default(),
        });
        store.jobs.push(job(
            1,
            super::TransferState::Running {
                bytes_done: 0,
                bytes_total: None,
                started_at: now,
            },
        ));
        for index in 0..CHILDREN {
            store
                .jobs
                .push(job(index + 2, super::TransferState::Queued));
        }

        let started = std::time::Instant::now();
        for index in 0..CHILDREN {
            store.apply_event(
                &TransferEvent::Completed {
                    transfer_id: TransferId(index + 2),
                },
                now,
            );
        }
        let elapsed = started.elapsed();

        assert_eq!(
            store.plans[0].state,
            super::TransferPlanState::Completed,
            "the plan finishes once every child has landed"
        );
        assert_eq!(
            store.just_finished_plan,
            Some(plan_id),
            "the final completion is the one that is recorded"
        );
        // A quadratic reducer takes minutes here; the linear one is
        // milliseconds. The bound is loose so a loaded CI machine cannot flake.
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "finishing {CHILDREN} children took {elapsed:?}"
        );
    }

    #[test]
    fn child_jobs_slice_range_and_fast_cancel_and_failure() {
        let now = Timestamp::from_system_time(std::time::SystemTime::UNIX_EPOCH);
        let plan_id = TransferPlanId(1);
        const CHILDREN: u64 = 1000;

        let job = |id: u64, state: super::TransferState| super::TransferJob {
            id: TransferId(id),
            direction: super::TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/test")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/test")),
            state,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };

        let mut store = super::TransferStore::default();
        store.plans.push(super::TransferPlan {
            id: plan_id,
            root_job_id: TransferId(1),
            remote_connection_key: None,
            source_root: TransferEndpoint::Local(LocalPath::new("/tmp")),
            destination_root: TransferEndpoint::Remote(RemotePath::new("/srv")),
            state: super::TransferPlanState::Queued,
            planned_count: CHILDREN as usize,
            total_bytes: None,
            child_jobs: (0..CHILDREN).map(|index| TransferId(index + 2)).collect(),
            conflict_policy: super::ConflictPolicy::default(),
        });
        store.jobs.push(job(1, super::TransferState::Queued));
        for index in 0..CHILDREN {
            store
                .jobs
                .push(job(index + 2, super::TransferState::Queued));
        }

        let range = store.child_jobs_slice_range(0).expect("slice range exists");
        assert_eq!(range, 1..=CHILDREN as usize);

        // Cancel the plan and ensure all children become Skipped quickly
        let started = std::time::Instant::now();
        store.apply_event(&TransferEvent::PlanCancelled { plan_id }, now);
        let elapsed = started.elapsed();

        assert_eq!(store.plans[0].state, super::TransferPlanState::Cancelled);
        assert_eq!(store.jobs[0].state, super::TransferState::Skipped);
        assert!(
            store.jobs[1..]
                .iter()
                .all(|j| j.state == super::TransferState::Skipped)
        );
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "cancelling {CHILDREN} children took {elapsed:?}"
        );
    }

    #[test]
    fn file_sort_serde_round_trip_and_defaults() {
        let sort = super::FileSort {
            field: super::FileSortField::ModifiedAt,
            direction: super::SortDirection::Descending,
            directories_first: false,
        };
        let json = serde_json::to_string(&sort).expect("FileSort must serialize");
        assert!(
            json.contains("\"modified_at\"") && json.contains("\"descending\""),
            "enum variants must use snake_case: {json}"
        );
        let decoded: super::FileSort =
            serde_json::from_str(&json).expect("FileSort must deserialize");
        assert_eq!(decoded, sort);

        let from_empty: super::FileSort =
            serde_json::from_str("{}").expect("empty object must use FileSort::default()");
        assert_eq!(from_empty, super::FileSort::default());

        let partial: super::FileSort =
            serde_json::from_str(r#"{"field":"size"}"#).expect("partial object must fill defaults");
        assert_eq!(
            partial,
            super::FileSort {
                field: super::FileSortField::Size,
                direction: super::SortDirection::Ascending,
                directories_first: true,
            }
        );
    }

    #[test]
    fn transfer_store_preserves_plan_remote_connection_key() {
        let now = Timestamp::from_secs_since_epoch(100);
        let plan_id = TransferPlanId(77);
        let key = sample_connection_key();
        let root_job = super::TransferJob {
            id: TransferId(77),
            direction: super::TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/a.txt")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
            state: super::TransferState::Planning,
            metadata_policy: super::MetadataPolicy::default(),
            conflict_policy: super::ConflictPolicy::default(),
            warnings: Vec::new(),
            created_at: now,
        };
        let plan = super::TransferPlan {
            id: plan_id,
            root_job_id: root_job.id,
            remote_connection_key: Some(key.clone()),
            source_root: root_job.source.clone(),
            destination_root: root_job.destination.clone(),
            state: super::TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: None,
            child_jobs: Vec::new(),
            conflict_policy: super::ConflictPolicy::default(),
        };
        let mut store = super::TransferStore::default();
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot { plan, root_job })),
            now,
        );

        let stored = store.find_plan(plan_id).expect("plan must be stored");
        assert_eq!(stored.remote_connection_key, Some(key));
    }

    #[test]
    fn pane_slot_opposite_str_and_serde() {
        assert_eq!(PaneSlot::Left.opposite(), PaneSlot::Right);
        assert_eq!(PaneSlot::Right.opposite(), PaneSlot::Left);
        assert_eq!(PaneSlot::Left.as_str(), "left");
        assert_eq!(PaneSlot::Right.as_str(), "right");
        assert_eq!(
            serde_json::to_string(&PaneSlot::Left).expect("serialize Left"),
            "\"left\""
        );
        assert_eq!(
            serde_json::from_str::<PaneSlot>("\"right\"").expect("deserialize Right"),
            PaneSlot::Right
        );
    }

    #[test]
    fn in_place_target_switches_keep_epochs_monotonic_and_fence_stale_work() {
        let path = LocalPath::new("/tmp/work");
        let mut tab = PaneTabState::new_remote(TabId(1), "server-a", false);
        tab.begin_connect(SessionId(10));
        let first_remote_epoch = tab.session_epoch;
        tab.complete_connect(SessionId(10), Timestamp::from_secs_since_epoch(10));
        let first_remote_scope = RemoteEventScope::new(TabId(1), SessionId(10), first_remote_epoch);
        assert!(tab.accepts_remote_event(&first_remote_scope));

        // Remote -> Local: bumps session_epoch and rejects late remote events.
        tab.switch_to_local("work", Some(path.clone()), true);
        assert_eq!(tab.fs_side(), Some(super::FsSide::Local));
        assert!(tab.show_hidden);
        assert!(tab.session_epoch > first_remote_epoch);
        assert!(!tab.accepts_remote_event(&first_remote_scope));

        let first_local_epoch = tab.begin_local_read();
        assert!(tab.accepts_local_result(first_local_epoch, &path));

        // Local -> Remote: bumps local_read_epoch and rejects late local reads.
        tab.switch_to_remote("server-b", false);
        assert_eq!(tab.fs_side(), Some(super::FsSide::Remote));
        assert!(!tab.accepts_local_result(first_local_epoch, &path));
        assert!(!tab.accepts_local_epoch(first_local_epoch));
        assert!(tab.local_read_epoch > first_local_epoch);

        // Connecting again never resets session_epoch to 0 or reuses first_remote_epoch.
        tab.begin_connect(SessionId(10));
        assert!(tab.session_epoch > first_remote_epoch);
        assert!(!tab.accepts_remote_event(&first_remote_scope));
        assert!(tab.accepts_remote_event(&RemoteEventScope::new(
            TabId(1),
            SessionId(10),
            tab.session_epoch
        )));

        // Remote -> Local again: next local_read_epoch never collides with first_local_epoch.
        let second_remote_epoch = tab.session_epoch;
        tab.switch_to_local("work", Some(path.clone()), false);
        assert!(tab.session_epoch > second_remote_epoch);
        let second_local_epoch = tab.begin_local_read();
        assert!(second_local_epoch > first_local_epoch);
        assert!(!tab.accepts_local_result(first_local_epoch, &path));
        assert!(tab.accepts_local_result(second_local_epoch, &path));

        // Local -> Empty fences local reads too.
        tab.switch_to_empty();
        assert!(tab.is_empty());
        assert_eq!(tab.fs_side(), None);
        assert!(!tab.accepts_local_epoch(second_local_epoch));
    }

    #[test]
    fn app_state_close_tab_enforces_non_empty_pane_and_fresh_tab_id() {
        let mut state = AppState::new();
        state.left.open_tab(PaneTabState::new_local(
            TabId(1),
            "Home",
            Some(LocalPath::new("/Users/alex")),
            false,
        ));
        state.right.open_tab(PaneTabState::new_empty(TabId(2)));

        // Closing the sole Empty tab on the right is a no-op.
        assert!(state.close_tab(TabId(2), TabId(99)).is_none());
        assert_eq!(state.right.tabs().len(), 1);
        assert_eq!(state.right.active_tab_id(), Some(TabId(2)));

        // Closing the sole Local tab on the left replaces it with a fresh Empty tab.
        let removed = state
            .close_tab(TabId(1), TabId(3))
            .expect("sole content tab should close");
        assert_eq!(removed.id, TabId(1));
        assert_eq!(state.left.tabs().len(), 1);
        assert_eq!(state.left.active_tab_id(), Some(TabId(3)));
        assert!(
            state
                .left
                .active_tab()
                .expect("replacement exists")
                .is_empty()
        );
        assert!(state.find_tab(TabId(1)).is_none());

        // Closing the replacement sole Empty tab is now also a no-op.
        assert!(state.close_tab(TabId(3), TabId(4)).is_none());
        assert_eq!(state.left.active_tab_id(), Some(TabId(3)));
    }

    #[test]
    fn app_state_move_tab_to_slot_preserves_session_and_keeps_source_non_empty() {
        let mut state = AppState::new();
        let mut remote = PaneTabState::new_remote(TabId(10), "prod", true);
        remote.sort = super::FileSort {
            field: super::FileSortField::Size,
            direction: super::SortDirection::Descending,
            directories_first: false,
        };
        remote.begin_connect(SessionId(5));
        remote.complete_connect(SessionId(5), Timestamp::from_secs_since_epoch(42));
        let scope = RemoteEventScope::new(TabId(10), SessionId(5), remote.session_epoch);

        state.right.open_tab(remote);
        state.left.open_tab(PaneTabState::new_empty(TabId(1)));

        // Moving to same slot is a no-op.
        assert!(!state.move_tab_to_slot(TabId(10), PaneSlot::Right, TabId(99)));
        // Moving sole Empty tab is a no-op.
        assert!(!state.move_tab_to_slot(TabId(1), PaneSlot::Right, TabId(99)));

        // Move remote tab from Right -> Left: Right gets fresh Empty TabId(20).
        assert!(state.move_tab_to_slot(TabId(10), PaneSlot::Left, TabId(20)));
        assert_eq!(state.locate_tab_slot(TabId(10)), Some(PaneSlot::Left));
        assert_eq!(state.left.active_tab_id(), Some(TabId(10)));
        assert_eq!(state.right.tabs().len(), 1);
        assert_eq!(state.right.active_tab_id(), Some(TabId(20)));
        assert!(
            state
                .right
                .active_tab()
                .expect("fallback exists")
                .is_empty()
        );

        // Live session, sort, and hidden state survive the move untouched.
        assert!(state.accepts_remote_event(&scope));
        let moved = state.find_tab(TabId(10)).expect("moved tab exists");
        assert!(moved.show_hidden);
        assert_eq!(moved.sort.field, super::FileSortField::Size);
        assert_eq!(state.slot_of_active_tab(TabId(10)), Some(PaneSlot::Left));
        assert!(state.is_visible_active_tab(TabId(10)));
        assert!(!state.is_visible_active_tab(TabId(1)));
    }

    #[test]
    fn app_state_swap_active_tabs_preserves_identity_state_and_mru() {
        let mut state = AppState::new();
        let left_bg =
            PaneTabState::new_local(TabId(1), "bg-left", Some(LocalPath::new("/a")), false);
        let mut left_active =
            PaneTabState::new_local(TabId(2), "active-left", Some(LocalPath::new("/b")), true);
        left_active.sort.field = super::FileSortField::Size;
        left_active.begin_local_read();

        let mut right_active = PaneTabState::new_remote(TabId(3), "prod", false);
        right_active.sort.direction = super::SortDirection::Descending;
        right_active.begin_connect(SessionId(7));
        right_active.complete_connect(SessionId(7), Timestamp::from_secs_since_epoch(55));
        let remote_scope =
            RemoteEventScope::new(TabId(3), SessionId(7), right_active.session_epoch);
        let right_bg = PaneTabState::new_empty(TabId(4));

        state.left.open_tab(left_bg);
        state.left.open_and_activate_tab(left_active);
        state.right.open_tab(right_bg);
        state.right.open_and_activate_tab(right_active);

        assert!(state.swap_active_tabs());

        // Active tabs swapped in place without changing TabId or state.
        assert_eq!(state.left.active_tab_id(), Some(TabId(3)));
        assert_eq!(state.right.active_tab_id(), Some(TabId(2)));
        assert_eq!(state.left.recent_tabs(), &[TabId(3), TabId(1)]);
        assert_eq!(state.right.recent_tabs(), &[TabId(2), TabId(4)]);
        assert!(state.accepts_remote_event(&remote_scope));
        assert_eq!(
            state.left.active_tab().expect("left active").sort.direction,
            super::SortDirection::Descending
        );
        assert_eq!(
            state
                .right
                .active_tab()
                .expect("right active")
                .local_read_epoch,
            1
        );
        assert!(state.right.active_tab().expect("right active").show_hidden);
        assert_eq!(
            state.right.active_tab().expect("right active").sort.field,
            super::FileSortField::Size
        );
    }

    #[test]
    fn drain_expired_modals_checks_both_panes_and_in_place_switches() {
        let mut state = AppState::new();
        let mut left_remote = PaneTabState::new_remote(TabId(1), "left-host", false);
        left_remote.begin_connect(SessionId(1));
        left_remote.await_host_key(SessionId(1), TrustRequestId(1));
        state.left.open_tab(left_remote);

        let mut right_remote = PaneTabState::new_remote(TabId(2), "right-host", false);
        right_remote.begin_connect(SessionId(2));
        right_remote.await_host_key(SessionId(2), TrustRequestId(2));
        state.right.open_tab(right_remote);

        for (req_id, tab_id, sess_id, host) in [(1, 1, 1, "left-host"), (2, 2, 2, "right-host")] {
            state
                .modals
                .active
                .push(ModalRequest::HostKey(HostKeyPrompt {
                    request_id: TrustRequestId(req_id),
                    tab_id: TabId(tab_id),
                    session_id: SessionId(sess_id),
                    session_epoch: 1,
                    host: host.to_string(),
                    port: 22,
                    algorithm: "ssh-ed25519".to_string(),
                    fingerprint_sha256: "SHA256:abc".to_string(),
                }));
        }

        // Both modals are live across left & right panes.
        assert!(state.drain_expired_modals().is_empty());

        // Switching left tab to Local invalidates its modal while keeping right's modal.
        state
            .find_tab_mut(TabId(1))
            .expect("left tab exists")
            .switch_to_local("Local", Some(LocalPath::new("/tmp")), false);
        let expired = state.drain_expired_modals();
        assert_eq!(expired.len(), 1);
        assert_eq!(state.modals.active.len(), 1);
        assert!(matches!(
            &state.modals.active[0],
            ModalRequest::HostKey(prompt) if prompt.tab_id == TabId(2)
        ));
    }

    #[test]
    fn edit_session_store_finds_active_session_across_tabs_by_connection_and_path() {
        let mut store = EditSessionStore::new();
        let key = sample_connection_key();
        let id = store.next_id();
        store.register(super::EditSession {
            id,
            tab_id: TabId(1),
            session_epoch: 1,
            profile_id: ProfileId(1),
            connection_key: key.clone(),
            remote_path: RemotePath::new("/srv/link.txt"),
            io_path: RemotePath::new("/srv/target.txt"),
            local_temp_path: LocalPath::new("/tmp/edit/target.txt"),
            remote_snapshot: super::RemoteSnapshot {
                size: Some(10),
                modified_at: None,
            },
            phase: EditPhase::Editing,
            pending_check_id: None,
            checking_local_mtime: None,
            local_modified: false,
            local_baseline: None,
        });

        assert_eq!(
            store
                .find_active_for_connection_remote_path(&key, &RemotePath::new("/srv/target.txt"))
                .map(|s| s.id),
            Some(id)
        );
        assert_eq!(
            store
                .find_active_for_connection_remote_path(&key, &RemotePath::new("/srv/link.txt"))
                .map(|s| s.id),
            Some(id)
        );
        assert!(
            store
                .find_active_for_connection_remote_path(&key, &RemotePath::new("/srv/other.txt"))
                .is_none()
        );
    }

    #[test]
    fn late_running_and_conflict_events_are_ignored_for_cancelling_and_terminal_jobs() {
        use super::{ErrorCode, TransferConflictPrompt, TransferSnapshot, UserFacingError};

        let now = Timestamp::from_secs_since_epoch(100);
        let plan_id = TransferPlanId(1);
        let states = [
            TransferState::Cancelling,
            TransferState::Completed,
            TransferState::Skipped,
            TransferState::Failed {
                retryable: true,
                error: Box::new(UserFacingError::new(
                    ErrorCode::Unknown,
                    "Failed",
                    "Transfer failed",
                )),
            },
        ];

        for (index, state) in states.into_iter().enumerate() {
            let mut store = TransferStore::default();
            let transfer_id = TransferId(500 + index as u64);
            let mut job = TransferJob {
                id: transfer_id,
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
                destination: TransferEndpoint::Local(LocalPath::new("/tmp/a.txt")),
                state: state.clone(),
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::Ask,
                warnings: Vec::new(),
                created_at: now,
            };
            store.upsert_job(job.clone());

            // Late Running event must be ignored and leave state & is_cancellable() untouched.
            job.state = TransferState::Running {
                bytes_done: 0,
                bytes_total: Some(100),
                started_at: now,
            };
            assert!(
                !store.apply_event(
                    &TransferEvent::Running(TransferSnapshot { job: job.clone() }),
                    now,
                ),
                "late Running event must be ignored for state {state:?}"
            );
            let current = store.find_job(transfer_id).expect("job exists");
            assert_eq!(current.state, state);
            assert!(
                !current.is_cancellable(),
                "is_cancellable() must remain false for state {state:?}"
            );

            // Late Conflict event must also be ignored and leave pending_conflicts empty.
            assert!(
                !store.apply_event(
                    &TransferEvent::Conflict(TransferConflictPrompt {
                        request_id: ConflictRequestId(900 + index as u64),
                        plan_id,
                        transfer_id,
                        source: job.source.clone(),
                        destination: job.destination.clone(),
                        source_size: Some(100),
                        source_modified_at: Some(now),
                        destination_size: None,
                        destination_modified_at: None,
                    }),
                    now,
                ),
                "late Conflict event must be ignored for state {state:?}"
            );
            assert_eq!(
                store.find_job(transfer_id).expect("job exists").state,
                state
            );
            assert!(
                store.pending_conflicts.is_empty(),
                "late Conflict event must not populate pending_conflicts"
            );
        }
    }

    #[test]
    fn running_event_on_queued_job_transitions_to_running_and_preserves_existing_warnings() {
        use super::{ErrorCode, TransferSnapshot, TransferWarning};

        let now = Timestamp::from_secs_since_epoch(200);
        let mut store = TransferStore::default();
        let transfer_id = TransferId(601);
        let existing_warning = TransferWarning {
            transfer_id,
            code: ErrorCode::MetadataPreservationFailed,
            message: "Existing warning".to_string(),
            detail: Some("detail".to_string()),
        };
        let queued_job = TransferJob {
            id: transfer_id,
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/a.txt")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/a.txt")),
            state: TransferState::Queued,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::Ask,
            warnings: vec![existing_warning.clone()],
            created_at: now,
        };
        store.upsert_job(queued_job.clone());

        let running_snapshot = TransferJob {
            state: TransferState::Running {
                bytes_done: 0,
                bytes_total: Some(512),
                started_at: now,
            },
            warnings: Vec::new(),
            ..queued_job
        };
        assert!(store.apply_event(
            &TransferEvent::Running(TransferSnapshot {
                job: running_snapshot,
            }),
            now,
        ));
        let updated = store.find_job(transfer_id).expect("job exists");
        assert!(matches!(
            updated.state,
            TransferState::Running {
                bytes_done: 0,
                bytes_total: Some(512),
                ..
            }
        ));
        assert_eq!(
            updated.warnings,
            vec![existing_warning],
            "Running snapshot must preserve warnings already recorded on the job"
        );
    }

    #[test]
    fn clear_terminal_does_not_wedge_active_multi_file_plan() {
        use super::{TransferPlanProgress, TransferPlanSnapshot, TransferSnapshot};

        let now = Timestamp::from_secs_since_epoch(300);
        let mut store = TransferStore::default();
        let plan_id = TransferPlanId(42);
        let root_id = TransferId(100);
        let child_1 = TransferId(101);
        let child_2 = TransferId(102);
        let standalone_done = TransferId(200);

        let make_job = |id: TransferId, state: TransferState| TransferJob {
            id,
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new(format!("/srv/{}.txt", id.0))),
            destination: TransferEndpoint::Local(LocalPath::new(format!("/tmp/{}.txt", id.0))),
            state,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::Ask,
            warnings: Vec::new(),
            created_at: now,
        };

        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot {
                plan: TransferPlan {
                    id: plan_id,
                    root_job_id: root_id,
                    remote_connection_key: None,
                    source_root: TransferEndpoint::Remote(RemotePath::new("/srv")),
                    destination_root: TransferEndpoint::Local(LocalPath::new("/tmp")),
                    state: TransferPlanState::Planning,
                    planned_count: 0,
                    total_bytes: None,
                    child_jobs: Vec::new(),
                    conflict_policy: ConflictPolicy::Ask,
                },
                root_job: make_job(root_id, TransferState::Planning),
            })),
            now,
        );
        store.apply_event(
            &TransferEvent::PlanProgress(TransferPlanProgress {
                plan_id,
                planned_count: 2,
                total_bytes: Some(200),
                child_jobs: vec![
                    make_job(child_1, TransferState::Queued),
                    make_job(child_2, TransferState::Queued),
                ],
            }),
            now,
        );
        store.apply_event(&TransferEvent::PlanCompleted { plan_id }, now);
        store.upsert_job(make_job(standalone_done, TransferState::Completed));

        // Child 1 completes while child 2 is still running.
        store.apply_event(
            &TransferEvent::Completed {
                transfer_id: child_1,
            },
            now,
        );
        store.apply_event(
            &TransferEvent::Running(TransferSnapshot {
                job: make_job(
                    child_2,
                    TransferState::Running {
                        bytes_done: 50,
                        bytes_total: Some(100),
                        started_at: now,
                    },
                ),
            }),
            now,
        );

        // Clearing terminal jobs removes the unrelated standalone job, but must
        // keep child_1 intact so the active plan can still finalize.
        assert!(store.clear_terminal());
        assert!(store.find_job(standalone_done).is_none());
        assert!(
            store.find_job(child_1).is_some(),
            "terminal child of an active plan must be retained until the plan finalizes"
        );

        // When child 2 finishes, the plan must finalize to Completed and set just_finished_plan.
        assert!(store.apply_event(
            &TransferEvent::Completed {
                transfer_id: child_2,
            },
            now,
        ));
        assert_eq!(
            store.find_plan(plan_id).map(|p| &p.state),
            Some(&TransferPlanState::Completed),
            "active multi-file plan must finalize after clear_terminal"
        );
        assert_eq!(
            store.find_job(root_id).map(|j| &j.state),
            Some(&TransferState::Completed),
            "root job must transition to Completed when plan finalizes"
        );
        assert_eq!(store.just_finished_plan, Some(plan_id));

        // Once the plan is terminal, clear_terminal removes the plan and all its jobs.
        assert!(store.clear_terminal());
        assert!(store.jobs.is_empty());
        assert!(store.plans.is_empty());
    }

    #[test]
    fn retrying_failed_child_job_accepts_running_conflict_and_finalizes_plan() {
        use super::{
            ErrorCode, TransferConflictPrompt, TransferFailure, TransferPlanProgress,
            TransferPlanSnapshot, TransferProgress, TransferSnapshot, UserFacingError,
        };

        let now = Timestamp::from_secs_since_epoch(400);
        let mut store = TransferStore::default();
        let plan_id = TransferPlanId(77);
        let root_id = TransferId(300);
        let child_1 = TransferId(301);
        let child_2 = TransferId(302);

        let make_job = |id: TransferId, state: TransferState| TransferJob {
            id,
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new(format!("/srv/{}.txt", id.0))),
            destination: TransferEndpoint::Local(LocalPath::new(format!("/tmp/{}.txt", id.0))),
            state,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::Ask,
            warnings: Vec::new(),
            created_at: now,
        };

        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot {
                plan: TransferPlan {
                    id: plan_id,
                    root_job_id: root_id,
                    remote_connection_key: None,
                    source_root: TransferEndpoint::Remote(RemotePath::new("/srv")),
                    destination_root: TransferEndpoint::Local(LocalPath::new("/tmp")),
                    state: TransferPlanState::Planning,
                    planned_count: 0,
                    total_bytes: None,
                    child_jobs: Vec::new(),
                    conflict_policy: ConflictPolicy::Ask,
                },
                root_job: make_job(root_id, TransferState::Planning),
            })),
            now,
        );
        store.apply_event(
            &TransferEvent::PlanProgress(TransferPlanProgress {
                plan_id,
                planned_count: 2,
                total_bytes: Some(200),
                child_jobs: vec![
                    make_job(child_1, TransferState::Queued),
                    make_job(child_2, TransferState::Queued),
                ],
            }),
            now,
        );
        store.apply_event(&TransferEvent::PlanCompleted { plan_id }, now);

        store.apply_event(
            &TransferEvent::Completed {
                transfer_id: child_1,
            },
            now,
        );
        store.apply_event(
            &TransferEvent::Failed(TransferFailure {
                transfer_id: child_2,
                error: UserFacingError::new(
                    ErrorCode::NetworkTimeout,
                    "Timed out",
                    "Connection timed out.",
                )
                .with_retryable(true),
            }),
            now,
        );
        assert!(matches!(
            store.find_plan(plan_id).map(|p| &p.state),
            Some(TransferPlanState::Failed { .. })
        ));
        assert_eq!(store.just_finished_plan, Some(plan_id));

        // Retry child_2: job and finalized Failed parent plan must re-open to Queued.
        assert!(store.mark_retrying(child_2));
        assert_eq!(
            store.find_job(child_2).map(|j| &j.state),
            Some(&TransferState::Queued)
        );
        assert_eq!(
            store.find_plan(plan_id).map(|p| &p.state),
            Some(&TransferPlanState::Queued)
        );
        assert_eq!(
            store.find_job(root_id).map(|j| &j.state),
            Some(&TransferState::Queued)
        );

        // Subsequent Running, Progress, Conflict, Running, and Completed events must all be accepted.
        let running_job = make_job(
            child_2,
            TransferState::Running {
                bytes_done: 0,
                bytes_total: Some(100),
                started_at: now,
            },
        );
        assert!(store.apply_event(
            &TransferEvent::Running(TransferSnapshot {
                job: running_job.clone(),
            }),
            now,
        ));
        assert!(store.apply_event(
            &TransferEvent::Progress(TransferProgress {
                transfer_id: child_2,
                bytes_done: 50,
                bytes_total: Some(100),
            }),
            now,
        ));
        let conflict_id = ConflictRequestId(901);
        assert!(store.apply_event(
            &TransferEvent::Conflict(TransferConflictPrompt {
                request_id: conflict_id,
                plan_id,
                transfer_id: child_2,
                source: running_job.source.clone(),
                destination: running_job.destination.clone(),
                source_size: Some(100),
                source_modified_at: Some(now),
                destination_size: None,
                destination_modified_at: None,
            }),
            now,
        ));
        assert!(store.find_conflict(conflict_id).is_some());
        assert!(store.apply_event(
            &TransferEvent::Running(TransferSnapshot { job: running_job }),
            now,
        ));
        assert!(store.apply_event(
            &TransferEvent::Completed {
                transfer_id: child_2,
            },
            now,
        ));
        assert_eq!(
            store.find_job(child_2).map(|j| &j.state),
            Some(&TransferState::Completed)
        );
        assert_eq!(
            store.find_plan(plan_id).map(|p| &p.state),
            Some(&TransferPlanState::Completed)
        );
        assert_eq!(
            store.find_job(root_id).map(|j| &j.state),
            Some(&TransferState::Completed)
        );
        assert_eq!(store.just_finished_plan, Some(plan_id));
    }

    #[test]
    fn mark_retrying_rejects_non_retryable_failed_and_allows_cancel_after_retry() {
        use super::{ErrorCode, TransferSnapshot, UserFacingError};

        let now = Timestamp::from_secs_since_epoch(401);
        let mut store = TransferStore::default();
        let make_job = |id: TransferId, state: TransferState| TransferJob {
            id,
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/x.txt")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/x.txt")),
            state,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::Ask,
            warnings: Vec::new(),
            created_at: now,
        };

        let non_retryable = TransferId(401);
        let retryable = TransferId(402);
        store.upsert_job(make_job(
            non_retryable,
            TransferState::Failed {
                retryable: false,
                error: Box::new(UserFacingError::new(
                    ErrorCode::PermissionDenied,
                    "Denied",
                    "No access.",
                )),
            },
        ));
        store.upsert_job(make_job(
            retryable,
            TransferState::Failed {
                retryable: true,
                error: Box::new(
                    UserFacingError::new(ErrorCode::NetworkTimeout, "Timeout", "Timed out.")
                        .with_retryable(true),
                ),
            },
        ));

        assert!(!store.mark_retrying(non_retryable));
        assert!(store.mark_retrying(retryable));
        assert!(store.apply_event(
            &TransferEvent::Running(TransferSnapshot {
                job: make_job(
                    retryable,
                    TransferState::Running {
                        bytes_done: 10,
                        bytes_total: Some(100),
                        started_at: now,
                    },
                ),
            }),
            now,
        ));
        assert!(
            store.mark_cancelling(retryable),
            "retried job in Running state must be cancellable"
        );
        assert_eq!(
            store.find_job(retryable).map(|j| &j.state),
            Some(&TransferState::Cancelling)
        );
    }

    #[test]
    fn mark_retrying_on_failed_planning_root_removes_superseded_plan_instead_of_wedging_queued() {
        use super::{ErrorCode, TransferPlanSnapshot, UserFacingError};

        let now = Timestamp::from_secs_since_epoch(402);
        let mut store = TransferStore::default();
        let plan_id = TransferPlanId(99);
        let root_id = TransferId(450);

        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot {
                plan: TransferPlan {
                    id: plan_id,
                    root_job_id: root_id,
                    remote_connection_key: None,
                    source_root: TransferEndpoint::Remote(RemotePath::new("/srv/dir")),
                    destination_root: TransferEndpoint::Local(LocalPath::new("/tmp/dir")),
                    state: TransferPlanState::Planning,
                    planned_count: 0,
                    total_bytes: None,
                    child_jobs: Vec::new(),
                    conflict_policy: ConflictPolicy::Ask,
                },
                root_job: TransferJob {
                    id: root_id,
                    direction: TransferDirection::Download,
                    source: TransferEndpoint::Remote(RemotePath::new("/srv/dir")),
                    destination: TransferEndpoint::Local(LocalPath::new("/tmp/dir")),
                    state: TransferState::Planning,
                    metadata_policy: MetadataPolicy::default(),
                    conflict_policy: ConflictPolicy::Ask,
                    warnings: Vec::new(),
                    created_at: now,
                },
            })),
            now,
        );
        store.apply_event(
            &TransferEvent::PlanFailed {
                plan_id,
                error: UserFacingError::new(
                    ErrorCode::NetworkTimeout,
                    "Planning failed",
                    "Could not scan remote directory.",
                )
                .with_retryable(true),
            },
            now,
        );

        assert!(store.mark_retrying(root_id));
        assert!(
            store.find_job(root_id).is_none(),
            "superseded failed planning root job must be removed rather than wedged in Queued"
        );
        assert!(
            store.find_plan(plan_id).is_none(),
            "superseded failed planning plan must be removed when retried"
        );
    }

    #[test]
    fn transfer_store_pause_resume_and_bandwidth_config_invariants() {
        let mut cfg = crate::TransferBandwidthLimitConfig {
            upload_kbps: Some(0),
            download_kbps: Some(512),
        };
        cfg.sanitize();
        assert_eq!(cfg.upload_kbps, None);
        assert_eq!(cfg.download_kbps, Some(512));
        assert_eq!(
            cfg.to_limits(),
            crate::TransferBandwidthLimits {
                upload_bytes_per_sec: None,
                download_bytes_per_sec: Some(512 * 1024),
            }
        );

        let now = Timestamp::from_secs_since_epoch(10);
        let plan_id = TransferPlanId(10);
        let root_id = TransferId(100);
        let child_id = TransferId(101);
        let mut store = TransferStore::default();
        let root_job = TransferJob {
            id: root_id,
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/srv/big.bin")),
            destination: TransferEndpoint::Local(LocalPath::new("/tmp/big.bin")),
            state: TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::OverwriteAll,
            warnings: Vec::new(),
            created_at: now,
        };
        let child_job = TransferJob {
            id: child_id,
            state: TransferState::Queued,
            ..root_job.clone()
        };
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(crate::TransferPlanSnapshot {
                plan: TransferPlan {
                    id: plan_id,
                    root_job_id: root_id,
                    source_root: root_job.source.clone(),
                    destination_root: root_job.destination.clone(),
                    remote_connection_key: None,
                    state: TransferPlanState::Planning,
                    planned_count: 1,
                    total_bytes: Some(1_000_000),
                    child_jobs: Vec::new(),
                    conflict_policy: ConflictPolicy::OverwriteAll,
                },
                root_job,
            })),
            now,
        );
        store.apply_event(
            &TransferEvent::PlanProgress(crate::TransferPlanProgress {
                plan_id,
                planned_count: 1,
                total_bytes: Some(1_000_000),
                child_jobs: vec![child_job],
            }),
            now,
        );
        store.apply_event(&TransferEvent::PlanCompleted { plan_id }, now);
        store.apply_event(
            &TransferEvent::Progress(crate::TransferProgress {
                transfer_id: child_id,
                bytes_done: 250_000,
                bytes_total: Some(1_000_000),
            }),
            now,
        );

        // Pausing preserves bytes_done and never sets just_finished_plan.
        assert!(store.apply_event(&TransferEvent::PlanPaused { plan_id }, now));
        assert_eq!(store.just_finished_plan, None);
        assert!(store.has_paused());
        assert_eq!(
            store.find_plan(plan_id).expect("plan").state,
            TransferPlanState::Paused
        );
        assert_eq!(
            store.find_job(child_id).expect("child").state,
            TransferState::Paused {
                bytes_done: 250_000,
                bytes_total: Some(1_000_000),
            }
        );

        // JobPaused updates byte progress while paused.
        assert!(store.apply_event(
            &TransferEvent::JobPaused {
                transfer_id: child_id,
                bytes_done: 300_000,
                bytes_total: Some(1_000_000),
            },
            now
        ));
        assert_eq!(
            store.find_job(child_id).expect("child").state,
            TransferState::Paused {
                bytes_done: 300_000,
                bytes_total: Some(1_000_000),
            }
        );

        // Resuming moves plan and paused jobs back to Queued.
        assert!(store.apply_event(&TransferEvent::PlanResumed { plan_id }, now));
        assert!(!store.has_paused());
        assert_eq!(
            store.find_plan(plan_id).expect("plan").state,
            TransferPlanState::Queued
        );
        assert_eq!(
            store.find_job(child_id).expect("child").state,
            TransferState::Queued
        );
    }

    #[test]
    fn store_update_epoch_for_tab_skips_sessions_on_different_connection() {
        let mut store = crate::EditSessionStore::new();
        let key_a = crate::ConnectionKey {
            host: "server-a.example.com".into(),
            port: 22,
            username: "alex".into(),
            identity: crate::ConnectionPoolIdentity::Ephemeral(crate::SessionId(1)),
        };
        let key_b = crate::ConnectionKey {
            host: "server-b.example.com".into(),
            port: 22,
            username: "alex".into(),
            identity: crate::ConnectionPoolIdentity::Ephemeral(crate::SessionId(2)),
        };

        let id_a = store.next_id();
        let mut session_a =
            store_session(id_a.0, 1, "/srv/a.txt", crate::EditPhase::CheckingRemote);
        session_a.id = id_a;
        session_a.tab_id = crate::TabId(1);
        session_a.session_epoch = 1;
        session_a.connection_key = key_a.clone();
        session_a.pending_check_id = Some(crate::EditCheckId(7));
        store.register(session_a);

        let id_b = store.next_id();
        let mut session_b =
            store_session(id_b.0, 1, "/srv/b.txt", crate::EditPhase::RemoteConflict);
        session_b.id = id_b;
        session_b.tab_id = crate::TabId(1);
        session_b.session_epoch = 1;
        session_b.connection_key = key_b.clone();
        store.register(session_b);

        store.update_epoch_for_tab(crate::TabId(1), 5, Some(&key_b));

        let after_a = store.get(id_a).expect("session a survives");
        assert_eq!(
            after_a.session_epoch, 1,
            "session on server A must NOT inherit server B's session epoch"
        );
        assert_eq!(
            after_a.phase,
            crate::EditPhase::Editing,
            "in-flight check from replaced actor must still reset to Editing"
        );
        assert_eq!(after_a.pending_check_id, None);

        let after_b = store.get(id_b).expect("session b survives");
        assert_eq!(
            after_b.session_epoch, 5,
            "session on matching server B must receive the new epoch"
        );
    }

    #[test]
    fn empty_plan_completed_sets_just_finished_plan() {
        use super::TransferPlanSnapshot;

        let now = Timestamp::from_secs_since_epoch(500);
        let mut store = TransferStore::default();
        let plan_id = TransferPlanId(91);
        let root_id = TransferId(901);

        let root_job = TransferJob {
            id: root_id,
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/empty_dir")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/empty_dir")),
            state: TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::Ask,
            warnings: Vec::new(),
            created_at: now,
        };

        assert!(store.apply_event(
            &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot {
                plan: TransferPlan {
                    id: plan_id,
                    root_job_id: root_id,
                    remote_connection_key: None,
                    source_root: root_job.source.clone(),
                    destination_root: root_job.destination.clone(),
                    state: TransferPlanState::Planning,
                    planned_count: 0,
                    total_bytes: Some(0),
                    child_jobs: Vec::new(),
                    conflict_policy: ConflictPolicy::Ask,
                },
                root_job,
            })),
            now,
        ));
        assert_eq!(store.just_finished_plan, None);

        assert!(store.apply_event(&TransferEvent::PlanCompleted { plan_id }, now));
        assert_eq!(
            store.find_plan(plan_id).map(|plan| &plan.state),
            Some(&TransferPlanState::Completed)
        );
        assert_eq!(
            store.find_job(root_id).map(|job| &job.state),
            Some(&TransferState::Completed)
        );
        assert_eq!(
            store.just_finished_plan,
            Some(plan_id),
            "completing a 0-child plan must record just_finished_plan so panes refresh"
        );

        // A duplicate PlanCompleted on an already-completed empty plan is a no-op.
        assert!(!store.apply_event(&TransferEvent::PlanCompleted { plan_id }, now));
        assert_eq!(store.just_finished_plan, None);
    }

    #[test]
    fn summary_counts_match_visible_jobs_across_mixed_states() {
        use super::{ErrorCode, TransferSummaryCounts, UserFacingError};

        let now = Timestamp::from_secs_since_epoch(1);
        let mut store = TransferStore::default();
        let err = UserFacingError::new(ErrorCode::Unknown, "fail", "detail");
        let states = [
            TransferState::Planning,
            TransferState::Running {
                bytes_done: 10,
                bytes_total: Some(100),
                started_at: now,
            },
            TransferState::Cancelling,
            TransferState::WaitingForConflictDecision {
                plan_id: TransferPlanId(1),
                request_id: ConflictRequestId(1),
            },
            TransferState::Paused {
                bytes_done: 5,
                bytes_total: Some(100),
            },
            TransferState::Queued,
            TransferState::Completed,
            TransferState::Skipped,
            TransferState::Failed {
                retryable: false,
                error: Box::new(err.clone()),
            },
            TransferState::Failed {
                retryable: true,
                error: Box::new(err),
            },
        ];

        for (index, state) in states.into_iter().enumerate() {
            let id = TransferId(index as u64 + 1);
            store.jobs.push(TransferJob {
                id,
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new(format!("/tmp/s{index}"))),
                destination: TransferEndpoint::Remote(RemotePath::new(format!("/srv/d{index}"))),
                state,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::Ask,
                warnings: Vec::new(),
                created_at: now,
            });
        }

        // Add a multi-file plan whose root must be hidden once execution starts.
        let plan_id = TransferPlanId(99);
        let root_id = TransferId(100);
        let child_id = TransferId(101);
        store.plans.push(TransferPlan {
            id: plan_id,
            root_job_id: root_id,
            remote_connection_key: None,
            source_root: TransferEndpoint::Local(LocalPath::new("/tmp/dir")),
            destination_root: TransferEndpoint::Remote(RemotePath::new("/srv/dir")),
            state: TransferPlanState::Queued,
            planned_count: 1,
            total_bytes: Some(10),
            child_jobs: vec![child_id],
            conflict_policy: ConflictPolicy::Ask,
        });
        for (id, state) in [
            (root_id, TransferState::Planning),
            (child_id, TransferState::Queued),
        ] {
            store.jobs.push(TransferJob {
                id,
                direction: TransferDirection::Upload,
                source: TransferEndpoint::Local(LocalPath::new(format!("/tmp/p{}", id.0))),
                destination: TransferEndpoint::Remote(RemotePath::new(format!("/srv/p{}", id.0))),
                state,
                metadata_policy: MetadataPolicy::default(),
                conflict_policy: ConflictPolicy::Ask,
                warnings: Vec::new(),
                created_at: now,
            });
        }

        let summary = store.summary_counts();
        let visible = store.visible_jobs();
        let expected_active = visible
            .iter()
            .filter(|j| {
                matches!(
                    j.state,
                    TransferState::Running { .. }
                        | TransferState::Planning
                        | TransferState::Cancelling
                        | TransferState::WaitingForConflictDecision { .. }
                )
            })
            .count();
        let expected_paused = visible
            .iter()
            .filter(|j| matches!(j.state, TransferState::Paused { .. }))
            .count();
        let expected_queued = visible
            .iter()
            .filter(|j| matches!(j.state, TransferState::Queued))
            .count();
        let expected_completed = visible
            .iter()
            .filter(|j| matches!(j.state, TransferState::Completed | TransferState::Skipped))
            .count();
        let expected_failed = visible
            .iter()
            .filter(|j| matches!(j.state, TransferState::Failed { .. }))
            .count();
        let expected_pausable = visible
            .iter()
            .filter(|j| {
                matches!(
                    j.state,
                    TransferState::Running { .. } | TransferState::Planning | TransferState::Queued
                )
            })
            .count();
        let expected_retryable = visible
            .iter()
            .any(|j| matches!(j.state, TransferState::Failed { .. }) && j.is_retryable());

        assert_eq!(
            summary,
            TransferSummaryCounts {
                active: expected_active,
                paused: expected_paused,
                queued: expected_queued,
                completed: expected_completed,
                failed: expected_failed,
                has_retryable_failed: expected_retryable,
                pausable: expected_pausable,
            }
        );
        assert_eq!(summary.active, 4);
        assert_eq!(summary.paused, 1);
        assert_eq!(summary.queued, 2);
        assert_eq!(summary.completed, 2);
        assert_eq!(summary.failed, 2);
        assert!(summary.has_retryable_failed);
        assert_eq!(summary.pausable, 4);
    }

    fn make_plan_with_children(
        plan_id: TransferPlanId,
        base_id: u64,
        child_count: usize,
        now: Timestamp,
    ) -> TransferStore {
        let mut store = TransferStore::default();
        let root_id = TransferId(base_id);
        let root_job = TransferJob {
            id: root_id,
            direction: TransferDirection::Upload,
            source: TransferEndpoint::Local(LocalPath::new("/tmp/dir")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/dir")),
            state: TransferState::Planning,
            metadata_policy: MetadataPolicy::default(),
            conflict_policy: ConflictPolicy::Ask,
            warnings: Vec::new(),
            created_at: now,
        };
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(super::TransferPlanSnapshot {
                plan: TransferPlan {
                    id: plan_id,
                    root_job_id: root_id,
                    remote_connection_key: None,
                    source_root: root_job.source.clone(),
                    destination_root: root_job.destination.clone(),
                    state: TransferPlanState::Planning,
                    planned_count: 0,
                    total_bytes: Some(0),
                    child_jobs: Vec::new(),
                    conflict_policy: ConflictPolicy::Ask,
                },
                root_job: root_job.clone(),
            })),
            now,
        );
        let batch: Vec<_> = (1..=child_count as u64)
            .map(|offset| TransferJob {
                id: TransferId(base_id + offset),
                state: TransferState::Queued,
                ..root_job.clone()
            })
            .collect();
        store.apply_event(
            &TransferEvent::PlanProgress(super::TransferPlanProgress {
                plan_id,
                child_jobs: batch,
                planned_count: child_count,
                total_bytes: Some(child_count as u64 * 1024),
            }),
            now,
        );
        store.apply_event(&TransferEvent::PlanCompleted { plan_id }, now);
        store
    }

    #[test]
    fn compact_completed_plan_compacts_large_clean_plan_and_keeps_summary() {
        let now = Timestamp::from_secs_since_epoch(1);
        let plan_id = TransferPlanId(1);
        let mut store = make_plan_with_children(plan_id, 1, 100, now);

        for id in 2..=101 {
            store.apply_event(
                &TransferEvent::Completed {
                    transfer_id: TransferId(id),
                },
                now,
            );
        }

        // Compaction must NOT run inside apply_event so post-hooks can still
        // inspect child jobs and their parent directories.
        assert_eq!(store.jobs.len(), 101);
        assert!(store.compact_completed_plan(plan_id));
        let plan = store.find_plan(plan_id).expect("plan must remain");
        assert_eq!(plan.state, TransferPlanState::Completed);
        assert_eq!(plan.planned_count, 100);
        assert_eq!(plan.total_bytes, Some(100 * 1024));
        assert!(plan.child_jobs.is_empty(), "clean 100-child plan compacts");
        assert_eq!(store.jobs.len(), 1, "only root summary job remains");
        assert_eq!(store.jobs[0].id, TransferId(1));
        assert_eq!(store.jobs[0].state, TransferState::Completed);
        assert!(!store.compact_completed_plan(plan_id));
    }

    #[test]
    fn compact_completed_plan_skips_small_warned_or_failed_plans() {
        use super::{ErrorCode, TransferFailure, TransferWarning, UserFacingError};

        let now = Timestamp::from_secs_since_epoch(1);

        // 1. Small plan (< COMPACT_PLAN_CHILD_THRESHOLD) stays expanded.
        let small_id = TransferPlanId(2);
        let mut small = make_plan_with_children(small_id, 1, 10, now);
        for id in 2..=11 {
            small.apply_event(
                &TransferEvent::Completed {
                    transfer_id: TransferId(id),
                },
                now,
            );
        }
        assert_eq!(small.plans[0].child_jobs.len(), 10);
        assert_eq!(small.jobs.len(), 11);
        assert!(!small.compact_completed_plan(small_id));

        // 2. Large plan with a warning on a child stays expanded.
        let warned_id = TransferPlanId(3);
        let mut warned = make_plan_with_children(warned_id, 1, 80, now);
        warned
            .find_job_mut(TransferId(42))
            .expect("child 42 exists")
            .warnings
            .push(TransferWarning::new(
                TransferId(42),
                ErrorCode::Unknown,
                "chmod denied",
            ));
        for id in 2..=81 {
            warned.apply_event(
                &TransferEvent::Completed {
                    transfer_id: TransferId(id),
                },
                now,
            );
        }
        assert_eq!(warned.plans[0].child_jobs.len(), 80);
        assert_eq!(warned.jobs.len(), 81);
        assert!(!warned.compact_completed_plan(warned_id));

        // 3. Large plan with a failed child stays expanded.
        let failed_id = TransferPlanId(4);
        let mut failed = make_plan_with_children(failed_id, 1, 80, now);
        failed.apply_event(
            &TransferEvent::Failed(TransferFailure {
                transfer_id: TransferId(50),
                error: UserFacingError::new(ErrorCode::Unknown, "boom", "detail"),
            }),
            now,
        );
        for id in 2..=81 {
            if id != 50 {
                failed.apply_event(
                    &TransferEvent::Completed {
                        transfer_id: TransferId(id),
                    },
                    now,
                );
            }
        }
        assert!(matches!(
            failed.plans[0].state,
            TransferPlanState::Failed { .. }
        ));
        assert_eq!(failed.plans[0].child_jobs.len(), 80);
        assert_eq!(failed.jobs.len(), 81);
        assert!(!failed.compact_completed_plan(failed_id));
    }

    #[test]
    fn boxed_failed_states_stay_compact() {
        // Boxing `UserFacingError` keeps every `Queued`/`Completed` job and
        // plan free of the error struct's inline `String` fields.
        assert!(
            std::mem::size_of::<TransferPlanState>() <= 24,
            "TransferPlanState grew to {} bytes",
            std::mem::size_of::<TransferPlanState>()
        );
        assert!(
            std::mem::size_of::<TransferState>() <= 48,
            "TransferState grew to {} bytes",
            std::mem::size_of::<TransferState>()
        );
    }
}
