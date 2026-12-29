/// Versioned, non-secret application preferences stored in `config.json`.
pub mod config;
pub use config::{AppConfig, AppearancePreference, ConfigError, ConfigStore};

mod atomic_file;
pub use atomic_file::{
    AtomicWriteError, append_private_line_atomically, write_private_file_atomically,
};

/// Cross-instance advisory locking for store write transactions.
mod file_lock;

/// macOS Keychain backend for credential persistence (architecture §11).
mod keychain;
pub use keychain::KeychainError;

mod profile_file;
pub use profile_file::StorageError;

mod profiles;
pub use profiles::{
    PrivateKeyPassphraseUpdate, ProfileAuthUpdate, ProfileCredentialLoader, ProfileDeleteOutcome,
    ProfileMutationError, ProfileSaveOutcome, ProfileSaveRequest, ProfileStore,
};

/// Recent successful connections (current architecture §11): `recents.json`.
pub mod recents;
pub use recents::{RecentEndpoint, RecentEntry, RecentEntryInput, RecentsFile, RecentsStore};

pub mod residual_temp;
pub use residual_temp::ResidualTempStore;

/// Restorable workspace windows and tabs (current architecture §11): `session.json`.
pub mod session;
pub use session::{
    SessionFile, SessionPaneGroupSnapshot, SessionStore, SessionTabKind, SessionTabSnapshot,
    SessionWindowSnapshot,
};
