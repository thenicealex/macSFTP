use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use aws_lc_rs::digest::{SHA256, digest};
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use ssh_key::HashAlg;
use ssh_key::PublicKey;
use ssh_key::known_hosts::{Entry, HostPatterns, KnownHosts, Marker};
use tracing::warn;

/// Result of checking a server's host key against known_hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyCheckResult {
    /// The key matches a known_hosts entry for this host+port.
    Match,
    /// No entry exists for this host+port.
    NotFound,
    /// An entry exists but the key is different — potential MITM.
    Mismatch,
}

/// Classic git racy-clean guard: if a file was modified within this window,
/// a same-length overwrite may share the same filesystem timestamp tick, so
/// we re-hash instead of trusting `(len, modified)` alone.
const RACY_MTIME_WINDOW: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
    sha256: [u8; 32],
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let hash = digest(&SHA256, bytes);
    let mut output = [0u8; 32];
    output.copy_from_slice(hash.as_ref());
    output
}

fn empty_fingerprint() -> FileFingerprint {
    FileFingerprint {
        len: 0,
        modified: None,
        sha256: sha256_bytes(b""),
    }
}

fn metadata_matches_cached(
    cached: FileFingerprint,
    len: u64,
    modified: Option<SystemTime>,
) -> bool {
    if cached.len != len {
        return false;
    }
    let (Some(cached_modified), Some(current_modified)) = (cached.modified, modified) else {
        return false;
    };
    if cached_modified != current_modified {
        return false;
    }
    match SystemTime::now().duration_since(current_modified) {
        Ok(age) => age > RACY_MTIME_WINDOW,
        Err(_) => false,
    }
}

/// In-memory store of known_hosts entries loaded from multiple files.
///
/// Reads from both the app-owned known_hosts file and the user's
/// `~/.ssh/known_hosts`. Writes only to the app-owned file.
///
/// MVP subset (per `docs/architecture.md` §10):
/// - Supports plaintext host and `[host]:port` patterns.
/// - Supports common key types: ed25519, ecdsa, rsa.
/// - Supports plaintext and OpenSSH `|1|` hashed hostnames.
/// - Host names compare ASCII-case-insensitively, as DNS and OpenSSH do.
/// - Skips `@cert-authority` and wildcards in ordinary pins; a matching
///   `@revoked` entry, including `*`/`?`/`!` patterns, blocks the connection
///   through the mismatch path.
pub struct KnownHostsStore {
    app_entries: Vec<Entry>,
    user_entries: Vec<Entry>,
    app_path: Option<PathBuf>,
    user_path: Option<PathBuf>,
    /// Metadata + SHA-256 fingerprint currently reflected by the in-memory
    /// entries. Unchanged stable files skip reading and re-parsing entirely;
    /// `None` means "invalidate / never loaded".
    app_fingerprint: Option<FileFingerprint>,
    user_fingerprint: Option<FileFingerprint>,
}

impl KnownHostsStore {
    /// Load known_hosts from the app-owned file and optionally from
    /// `~/.ssh/known_hosts`.
    ///
    /// Parse failures on individual lines are skipped with a WARN log;
    /// the rest of the file is still loaded.
    pub fn load(app_path: &Path, user_path: Option<&Path>) -> Self {
        let (app_fingerprint, app_entries) = load_file_state(app_path);
        let (user_fingerprint, user_entries) = match user_path {
            Some(path) => load_file_state(path),
            None => (None, Vec::new()),
        };
        Self {
            app_entries,
            user_entries,
            app_path: Some(app_path.to_path_buf()),
            user_path: user_path.map(Path::to_path_buf),
            app_fingerprint,
            user_fingerprint,
        }
    }

    /// Create an empty store (for testing).
    pub fn empty() -> Self {
        Self {
            app_entries: Vec::new(),
            user_entries: Vec::new(),
            app_path: None,
            user_path: None,
            app_fingerprint: None,
            user_fingerprint: None,
        }
    }

    /// Reload entries from disk when either backing file changed since it was
    /// loaded. Must be called before trusting a key lookup on a shared store.
    ///
    /// Read errors other than `NotFound` keep the last successfully loaded
    /// entries and cached fingerprint, so a transient permission/IO failure
    /// cannot silently unpin trusted hosts. `NotFound` clears that file's
    /// entries.
    pub fn reload_if_changed(&mut self) {
        if let Some(path) = self.app_path.as_deref() {
            reload_file_if_changed(path, &mut self.app_fingerprint, &mut self.app_entries);
        }
        if let Some(path) = self.user_path.as_deref() {
            reload_file_if_changed(path, &mut self.user_fingerprint, &mut self.user_entries);
        }
    }

    /// Check if a server's host key is known and matches.
    ///
    /// Checks app-owned entries first, then user entries. Returns
    /// `Mismatch` as soon as an entry for the host+port is found with
    /// a different key — this is a security-critical distinction from
    /// `NotFound`.
    pub fn check(&self, host: &str, port: u16, key: &PublicKey) -> HostKeyCheckResult {
        let pattern = host_pattern(host, port);
        let mut found_host = false;
        let mut found_matching_key = false;

        for entries in [&self.app_entries, &self.user_entries] {
            for entry in entries {
                if entry_matches_host(entry, &pattern) {
                    if entry.marker() == Some(&Marker::CertAuthority) {
                        continue;
                    }
                    // Compare key material only: stored entries may carry
                    // a comment, wire keys never do, and `PublicKey`'s
                    // `PartialEq` would treat that as a different key.
                    let key_matches = entry.public_key().key_data() == key.key_data();
                    if entry.marker() == Some(&Marker::Revoked) && key_matches {
                        return HostKeyCheckResult::Mismatch;
                    }
                    if entry.marker().is_none() {
                        found_host = true;
                        if key_matches {
                            found_matching_key = true;
                        }
                    }
                }
            }
        }
        if found_matching_key {
            HostKeyCheckResult::Match
        } else if found_host {
            HostKeyCheckResult::Mismatch
        } else {
            HostKeyCheckResult::NotFound
        }
    }

    /// Add a new trusted host key to the app-owned known_hosts file
    /// and to the in-memory store.
    ///
    /// Writes a plaintext `host` or `[host]:port` entry. Does not
    /// write hashed entries.
    pub fn add_trusted(
        &mut self,
        host: &str,
        port: u16,
        key: &PublicKey,
        app_path: &Path,
    ) -> Result<(), KnownHostsError> {
        if host.is_empty()
            || host.starts_with('@')
            || host.starts_with('|')
            || host.chars().any(|ch| {
                ch.is_whitespace()
                    || macsftp_core::is_bidi_or_control(ch)
                    || matches!(ch, ',' | '*' | '?' | '!' | '[' | ']')
            })
        {
            return Err(KnownHostsError::EntryFormat);
        }

        let pattern = host_pattern(host, port);
        let key_str = key.to_string();
        let line = format!("{pattern} {key_str}");

        // Parse back to verify the line is valid and round-trips to this exact
        // single literal host pattern (no multi-host list, marker, or hash).
        let entry: Entry = line.parse().map_err(|_| KnownHostsError::EntryFormat)?;
        let roundtrips_single_literal = entry.marker().is_none()
            && matches!(
                entry.host_patterns(),
                HostPatterns::Patterns(patterns) if patterns.len() == 1 && patterns[0] == pattern
            );
        if !roundtrips_single_literal {
            return Err(KnownHostsError::EntryFormat);
        }

        // Append under the storage advisory lock, never discarding existing
        // content.
        //
        // The file is read as BYTES, never as a UTF-8 string: one non-ASCII
        // comment byte used to make `read_to_string` fail, and the old
        // `unwrap_or_default()` then rewrote the file with only the new entry
        // — silently erasing every pinned host key. Any read error other than
        // "missing" now aborts instead of overwriting unreadable content, and
        // two windows trusting different hosts can no longer lose an entry to
        // a read-modify-write race.
        macsftp_storage::append_private_line_atomically(app_path, &line)
            .map_err(KnownHostsError::Io)?;

        self.app_entries.push(entry);
        // Force a re-read on the next check so concurrent external edits made
        // around our append are not masked by a guessed fingerprint.
        self.app_fingerprint = None;
        Ok(())
    }

    /// Fingerprint of the key currently stored for this host+port, if
    /// any — used to show the expected key in mismatch errors.
    ///
    /// Mirrors [`Self::check`]: skips `@cert-authority` entries and prefers a
    /// normal pinned host key over a `@revoked` entry.
    pub fn expected_fingerprint(&self, host: &str, port: u16) -> Option<String> {
        let pattern = host_pattern(host, port);
        let mut revoked_fallback = None;
        for entries in [&self.app_entries, &self.user_entries] {
            for entry in entries {
                if !entry_matches_host(entry, &pattern) {
                    continue;
                }
                match entry.marker() {
                    Some(Marker::CertAuthority) => continue,
                    Some(Marker::Revoked) => {
                        if revoked_fallback.is_none() {
                            revoked_fallback = Some(fingerprint_sha256(entry.public_key()));
                        }
                    }
                    None => return Some(fingerprint_sha256(entry.public_key())),
                }
            }
        }
        revoked_fallback
    }

    /// Total number of loaded entries (app + user).
    pub fn entry_count(&self) -> usize {
        self.app_entries.len() + self.user_entries.len()
    }
}

/// Format the host pattern for a known_hosts entry.
///
/// Port 22 (the SSH default) is written as a bare hostname.
/// Non-default ports use the `[host]:port` bracketed form.
///
/// The host is lowercased like OpenSSH does before writing or hashing it, so
/// retyping a pinned host in another case still finds its pin.
pub fn host_pattern(host: &str, port: u16) -> String {
    let host = host.to_ascii_lowercase();
    if port == 22 {
        host
    } else {
        format!("[{host}]:{port}")
    }
}

/// Compute the SHA256 fingerprint of a public key, formatted as
/// `SHA256:base64...` — the same format OpenSSH uses.
pub fn fingerprint_sha256(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

/// Get the algorithm name of a public key (e.g. "ssh-ed25519").
pub fn key_algorithm(key: &PublicKey) -> String {
    key.algorithm().as_str().to_string()
}

/// Check if a known_hosts entry matches a host pattern built by
/// [`host_pattern`].
///
/// Wildcards only count for `@revoked` entries. Ignoring them there would let a
/// key the user revoked everywhere (`@revoked * ...`) through, while ignoring
/// them in an ordinary pin only costs an extra trust prompt.
fn entry_matches_host(entry: &Entry, pattern: &str) -> bool {
    match entry.host_patterns() {
        HostPatterns::Patterns(patterns) if entry.marker() == Some(&Marker::Revoked) => {
            pattern_list_matches(patterns, pattern)
        }
        HostPatterns::Patterns(patterns) => patterns
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(pattern)),
        HostPatterns::HashedName { salt, hash } => {
            let Ok(mut mac) = <Hmac<Sha1> as KeyInit>::new_from_slice(salt) else {
                return false;
            };
            mac.update(pattern.as_bytes());
            mac.verify_slice(hash).is_ok()
        }
    }
}

/// OpenSSH pattern-list semantics: a matching `!pattern` rejects the host no
/// matter what else in the list matches.
fn pattern_list_matches(patterns: &[String], host: &str) -> bool {
    let mut matched = false;
    for candidate in patterns {
        if let Some(negated) = candidate.strip_prefix('!') {
            if wildcard_matches(negated, host) {
                return false;
            }
        } else if wildcard_matches(candidate, host) {
            matched = true;
        }
    }
    matched
}

/// Match `*` (any run, including empty) and `?` (one character), ignoring ASCII
/// case. Backtracks only to the last `*`, so a hostile pattern stays quadratic.
fn wildcard_matches(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let mut pattern_index = 0;
    let mut text_index = 0;
    let mut last_star: Option<(usize, usize)> = None;
    while let Some(text_byte) = text.get(text_index) {
        match pattern.get(pattern_index) {
            Some(b'*') => {
                last_star = Some((pattern_index, text_index));
                pattern_index += 1;
            }
            Some(byte) if *byte == b'?' || byte.eq_ignore_ascii_case(text_byte) => {
                pattern_index += 1;
                text_index += 1;
            }
            _ => {
                let Some((star_index, star_text_index)) = last_star else {
                    return false;
                };
                last_star = Some((star_index, star_text_index + 1));
                pattern_index = star_index + 1;
                text_index = star_text_index + 1;
            }
        }
    }
    pattern.iter().skip(pattern_index).all(|byte| *byte == b'*')
}

/// Load a known_hosts file, skipping unparseable content with a WARN.
/// Returns `(None, ...)` on non-NotFound read errors so callers can distinguish
/// "unreadable" (keep old pins) from "missing/empty" (clear pins).
fn load_file_state(path: &Path) -> (Option<FileFingerprint>, Vec<Entry>) {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (Some(empty_fingerprint()), Vec::new());
        }
        Err(error) => {
            warn!(path = %path.display(), error = %error, "known_hosts: failed to read file metadata; keeping previously loaded entries");
            return (None, Vec::new());
        }
    };
    let modified = metadata.modified().ok();
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (Some(empty_fingerprint()), Vec::new());
        }
        Err(error) => {
            warn!(path = %path.display(), error = %error, "known_hosts: failed to read file; keeping previously loaded entries");
            return (None, Vec::new());
        }
    };
    let fingerprint = FileFingerprint {
        len: bytes.len() as u64,
        modified,
        sha256: sha256_bytes(&bytes),
    };
    let entries = parse_entries(&bytes, path);
    (Some(fingerprint), entries)
}

fn reload_file_if_changed(
    path: &Path,
    cached_fingerprint: &mut Option<FileFingerprint>,
    entries: &mut Vec<Entry>,
) {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let empty = empty_fingerprint();
            if *cached_fingerprint != Some(empty) {
                entries.clear();
                *cached_fingerprint = Some(empty);
            }
            return;
        }
        Err(error) => {
            warn!(path = %path.display(), error = %error, "known_hosts: failed to read file metadata; keeping previously loaded entries");
            return;
        }
    };

    let len = metadata.len();
    let modified = metadata.modified().ok();
    if let Some(cached) = *cached_fingerprint
        && metadata_matches_cached(cached, len, modified)
    {
        return;
    }

    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let empty = empty_fingerprint();
            if *cached_fingerprint != Some(empty) {
                entries.clear();
                *cached_fingerprint = Some(empty);
            }
            return;
        }
        Err(error) => {
            warn!(path = %path.display(), error = %error, "known_hosts: failed to read file; keeping previously loaded entries");
            return;
        }
    };

    let sha256 = sha256_bytes(&bytes);
    let fingerprint = FileFingerprint {
        len: bytes.len() as u64,
        modified,
        sha256,
    };
    if cached_fingerprint.is_some_and(|cached| cached.sha256 == sha256) {
        *cached_fingerprint = Some(fingerprint);
        return;
    }
    *entries = parse_entries(&bytes, path);
    *cached_fingerprint = Some(fingerprint);
}

fn parse_entries(bytes: &[u8], path: &Path) -> Vec<Entry> {
    // Decode lossily so one non-UTF-8 comment cannot hide every other pinned
    // entry: unreadable bytes only affect the line that contains them, and the
    // parser below skips that line with a WARN. Entry lines themselves are
    // ASCII in practice, so a pinned key is never mangled by this conversion.
    let input = String::from_utf8_lossy(bytes);

    input
        .lines()
        .enumerate()
        .filter_map(|(index, line)| match KnownHosts::new(line).next() {
            None => None,
            Some(Ok(entry)) => Some(entry),
            Some(Err(error)) => {
                warn!(
                    path = %path.display(),
                    line = index + 1,
                    error = %error,
                    "known_hosts: ignored unparseable line"
                );
                None
            }
        })
        .collect()
}

/// Errors from known_hosts operations.
#[derive(Debug)]
pub enum KnownHostsError {
    Io(std::io::Error),
    EntryFormat,
}

impl std::fmt::Display for KnownHostsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "known_hosts IO error: {error}"),
            Self::EntryFormat => write!(formatter, "known_hosts entry format error"),
        }
    }
}

impl std::error::Error for KnownHostsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::EntryFormat => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssh_key::public::{Ed25519PublicKey, KeyData};
    use std::io::Write;

    /// Deterministic ed25519 public key for testing. Distinct seeds
    /// produce distinct keys; no RNG dependency needed.
    fn test_key(seed: u8) -> PublicKey {
        let mut bytes = [0u8; Ed25519PublicKey::BYTE_SIZE];
        bytes[0] = seed;
        bytes[31] = seed.wrapping_add(1);
        PublicKey::from(KeyData::from(Ed25519PublicKey(bytes)))
    }

    fn write_temp_known_hosts(label: &str, content: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "macsftp_test_known_hosts_{label}_{}.txt",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).expect("create temp file");
        file.write_all(content.as_bytes()).expect("write temp file");
        path
    }

    fn hashed_pattern(pattern: &str) -> HostPatterns {
        let salt = b"macsftp-hashed-host-test".to_vec();
        let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(&salt)
            .expect("HMAC accepts an arbitrary OpenSSH known_hosts salt");
        mac.update(pattern.as_bytes());
        let bytes = mac.finalize().into_bytes();
        let mut hash = [0u8; 20];
        hash.copy_from_slice(&bytes);
        HostPatterns::HashedName { salt, hash }
    }

    #[test]
    fn reload_picks_up_external_edits_revocation_and_removal_without_mtime_sleep() {
        let key1 = test_key(101);
        let key2 = test_key(102);
        let path = write_temp_known_hosts(
            "reload_external",
            &format!("example.com {}\n", key1.to_string()),
        );
        let mut store = KnownHostsStore::load(&path, None);
        assert_eq!(
            store.check("example.com", 22, &key1),
            HostKeyCheckResult::Match
        );

        // External rewrite within the same timestamp tick must be detected.
        std::fs::write(&path, format!("example.com {}\n", key2.to_string()))
            .expect("rewrite known_hosts");
        store.reload_if_changed();
        assert_eq!(
            store.check("example.com", 22, &key1),
            HostKeyCheckResult::Mismatch
        );
        assert_eq!(
            store.check("example.com", 22, &key2),
            HostKeyCheckResult::Match
        );

        // External revocation of the new key blocks it too.
        std::fs::write(
            &path,
            format!("@revoked example.com {}\n", key2.to_string()),
        )
        .expect("write revoked entry");
        store.reload_if_changed();
        assert_eq!(
            store.check("example.com", 22, &key2),
            HostKeyCheckResult::Mismatch
        );

        // Deleting the file removes its pins rather than serving stale trust.
        std::fs::remove_file(&path).expect("delete known_hosts");
        store.reload_if_changed();
        assert_eq!(
            store.check("example.com", 22, &key2),
            HostKeyCheckResult::NotFound
        );
    }

    #[test]
    fn reload_keeps_previous_pins_on_read_error_and_add_trusted_survives_reload() {
        let key1 = test_key(103);
        let key2 = test_key(104);
        let path = write_temp_known_hosts(
            "reload_error_keep",
            &format!("example.com {}\n", key1.to_string()),
        );
        let mut store = KnownHostsStore::load(&path, None);
        assert_eq!(
            store.check("example.com", 22, &key1),
            HostKeyCheckResult::Match
        );

        // Point the app file at a directory to force a non-NotFound read error.
        let original_path = store.app_path.clone();
        store.app_path = Some(std::env::temp_dir().to_path_buf());
        store.reload_if_changed();
        assert_eq!(
            store.check("example.com", 22, &key1),
            HostKeyCheckResult::Match,
            "read error must not erase pinned keys"
        );
        store.app_path = original_path;

        // Entries added by add_trusted survive subsequent reloads without duplication.
        store
            .add_trusted("second.example", 22, &key2, &path)
            .expect("add_trusted");
        store.reload_if_changed();
        store.reload_if_changed();
        assert_eq!(store.entry_count(), 2);
        assert_eq!(
            store.check("example.com", 22, &key1),
            HostKeyCheckResult::Match
        );
        assert_eq!(
            store.check("second.example", 22, &key2),
            HostKeyCheckResult::Match
        );

        std::fs::remove_file(path).expect("remove temp file");
    }

    #[test]
    fn host_pattern_uses_bare_hostname_for_port_22() {
        assert_eq!(host_pattern("example.com", 22), "example.com");
    }

    #[test]
    fn host_pattern_uses_brackets_for_non_default_port() {
        assert_eq!(host_pattern("example.com", 2222), "[example.com]:2222");
    }

    #[test]
    fn hashed_host_entry_matches_only_the_original_host_pattern() {
        let key = test_key(77);
        let pattern = hashed_pattern("[hashed.example.com]:2222").to_string();
        let key_line = key.to_string();
        let path = write_temp_known_hosts("hashed", &format!("{pattern} {key_line}\n"));
        let store = KnownHostsStore::load(&path, None);

        assert_eq!(
            store.check("hashed.example.com", 2222, &key),
            HostKeyCheckResult::Match
        );
        assert_eq!(
            store.check("other.example.com", 2222, &key),
            HostKeyCheckResult::NotFound
        );
        std::fs::remove_file(path).expect("remove hashed known_hosts fixture");
    }

    #[test]
    fn revoked_matching_host_is_always_blocked() {
        let key = test_key(78);
        let key_line = key.to_string();
        let path = write_temp_known_hosts(
            "revoked",
            &format!("@revoked revoked.example.com {key_line}\n"),
        );
        let store = KnownHostsStore::load(&path, None);

        assert_eq!(
            store.check("revoked.example.com", 22, &key),
            HostKeyCheckResult::Mismatch
        );
        std::fs::remove_file(path).expect("remove revoked known_hosts fixture");
    }

    #[test]
    fn fingerprint_sha256_starts_with_prefix() {
        let key = test_key(1);
        let fp = fingerprint_sha256(&key);
        assert!(
            fp.starts_with("SHA256:"),
            "fingerprint should start with SHA256: prefix, got: {fp}"
        );
    }

    #[test]
    fn key_algorithm_returns_ssh_ed25519() {
        let key = test_key(2);
        assert_eq!(key_algorithm(&key), "ssh-ed25519");
    }

    #[test]
    fn empty_store_returns_not_found() {
        let store = KnownHostsStore::empty();
        let key = test_key(3);
        assert_eq!(
            store.check("example.com", 22, &key),
            HostKeyCheckResult::NotFound
        );
    }

    #[test]
    fn add_trusted_then_check_matches() {
        let mut store = KnownHostsStore::empty();
        let key = test_key(4);
        let path = std::env::temp_dir().join(format!(
            "macsftp_test_known_hosts_add_{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        store
            .add_trusted("example.com", 22, &key, &path)
            .expect("add_trusted should succeed");

        assert_eq!(
            store.check("example.com", 22, &key),
            HostKeyCheckResult::Match
        );
        assert_eq!(store.entry_count(), 1);

        // Verify the file was written.
        let content = std::fs::read_to_string(&path).expect("read file");
        assert!(
            content.contains("example.com"),
            "file should contain the host pattern"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn add_trusted_rejects_unsafe_host_strings() {
        let mut store = KnownHostsStore::empty();
        let key = test_key(4);
        let path = std::env::temp_dir().join(format!(
            "macsftp_test_known_hosts_unsafe_{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        assert!(matches!(
            store.add_trusted("", 22, &key, &path),
            Err(KnownHostsError::EntryFormat)
        ));
        assert!(matches!(
            store.add_trusted("example.com\nmalicious", 22, &key, &path),
            Err(KnownHostsError::EntryFormat)
        ));
        assert!(matches!(
            store.add_trusted("example.com\rmalicious", 22, &key, &path),
            Err(KnownHostsError::EntryFormat)
        ));
        assert!(matches!(
            store.add_trusted("example.com extra", 22, &key, &path),
            Err(KnownHostsError::EntryFormat)
        ));
        assert!(matches!(
            store.add_trusted("example\t.com", 22, &key, &path),
            Err(KnownHostsError::EntryFormat)
        ));
        assert!(matches!(
            store.add_trusted("evil\u{202E}host.com", 22, &key, &path),
            Err(KnownHostsError::EntryFormat)
        ));
        assert!(matches!(
            store.add_trusted("evil\0host.com", 22, &key, &path),
            Err(KnownHostsError::EntryFormat)
        ));
        assert_eq!(store.entry_count(), 0);
        assert!(!path.exists());
    }

    #[test]
    fn check_detects_mismatch() {
        let mut store = KnownHostsStore::empty();
        let key1 = test_key(5);
        let path = std::env::temp_dir().join(format!(
            "macsftp_test_known_hosts_mismatch_{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        store
            .add_trusted("example.com", 22, &key1, &path)
            .expect("add_trusted");

        let key2 = test_key(6);
        assert_eq!(
            store.check("example.com", 22, &key2),
            HostKeyCheckResult::Mismatch
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn check_with_non_default_port() {
        let mut store = KnownHostsStore::empty();
        let key = test_key(7);
        let path = std::env::temp_dir().join(format!(
            "macsftp_test_known_hosts_port_{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        store
            .add_trusted("example.com", 2222, &key, &path)
            .expect("add_trusted");

        assert_eq!(
            store.check("example.com", 2222, &key),
            HostKeyCheckResult::Match
        );
        // Port 22 should NOT match.
        assert_eq!(
            store.check("example.com", 22, &key),
            HostKeyCheckResult::NotFound
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_file_parses_valid_entries() {
        let key = test_key(8);
        let key_line = key.to_string();
        let content = format!("example.com {key_line}\n[host2.com]:2222 {key_line}\n\n# comment\n");
        let path = write_temp_known_hosts("valid", &content);

        let store = KnownHostsStore::load(&path, None);
        assert!(store.entry_count() >= 2, "should parse at least 2 entries");

        assert_eq!(
            store.check("example.com", 22, &key),
            HostKeyCheckResult::Match
        );
        assert_eq!(
            store.check("host2.com", 2222, &key),
            HostKeyCheckResult::Match
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_file_skips_unparseable_lines() {
        // Mix of valid and invalid lines — invalid ones should be
        // skipped, valid ones should still load.
        let key = test_key(55);
        let key_line = key.to_string();
        let content =
            format!("example.com {key_line}\nthis is not valid\nanother.example.com {key_line}\n");
        let path = write_temp_known_hosts("unparseable", &content);

        let store = KnownHostsStore::load(&path, None);

        assert_eq!(store.entry_count(), 2);
        assert_eq!(
            store.check("example.com", 22, &key),
            HostKeyCheckResult::Match
        );
        assert_eq!(
            store.check("another.example.com", 22, &key),
            HostKeyCheckResult::Match
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn check_scans_all_keys_for_the_same_host_before_mismatch() {
        let stale_key = test_key(56);
        let current_key = test_key(57);
        let content = format!(
            "example.com {}\nexample.com {}\n",
            stale_key.to_string(),
            current_key.to_string()
        );
        let path = write_temp_known_hosts("multiple_keys", &content);
        let store = KnownHostsStore::load(&path, None);

        assert_eq!(
            store.check("example.com", 22, &current_key),
            HostKeyCheckResult::Match
        );

        std::fs::remove_file(path).expect("remove multiple-key known_hosts fixture");
    }

    #[test]
    fn revoked_entry_only_blocks_its_own_key() {
        let revoked_key = test_key(58);
        let current_key = test_key(59);
        let content = format!(
            "@revoked example.com {}\nexample.com {}\n",
            revoked_key.to_string(),
            current_key.to_string()
        );
        let path = write_temp_known_hosts("revoked_key_specific", &content);
        let store = KnownHostsStore::load(&path, None);

        assert_eq!(
            store.check("example.com", 22, &current_key),
            HostKeyCheckResult::Match
        );
        assert_eq!(
            store.check("example.com", 22, &revoked_key),
            HostKeyCheckResult::Mismatch
        );

        std::fs::remove_file(path).expect("remove revoked-key known_hosts fixture");
    }

    #[test]
    fn revoked_key_wins_even_when_a_normal_entry_appears_first() {
        let revoked_key = test_key(60);
        let content = format!(
            "example.com {}\n@revoked example.com {}\n",
            revoked_key.to_string(),
            revoked_key.to_string()
        );
        let path = write_temp_known_hosts("revoked_after_normal", &content);
        let store = KnownHostsStore::load(&path, None);

        assert_eq!(
            store.check("example.com", 22, &revoked_key),
            HostKeyCheckResult::Mismatch
        );

        std::fs::remove_file(path).expect("remove revoked-after-normal fixture");
    }

    #[test]
    fn check_matches_entry_with_comment() {
        // Entries in a user's known_hosts often carry a trailing
        // comment; the wire key never does. They must still match.
        let key = test_key(30);
        let content = format!("example.com {} some-comment@host\n", key.to_string());
        let path = write_temp_known_hosts("comment", &content);

        let store = KnownHostsStore::load(&path, None);
        assert_eq!(
            store.check("example.com", 22, &key),
            HostKeyCheckResult::Match,
            "a comment on the stored entry must not cause a mismatch"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn expected_fingerprint_returns_stored_key_fingerprint() {
        let mut store = KnownHostsStore::empty();
        let key = test_key(9);
        let path = std::env::temp_dir().join(format!(
            "macsftp_test_known_hosts_expected_{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        assert_eq!(store.expected_fingerprint("example.com", 22), None);
        store
            .add_trusted("example.com", 22, &key, &path)
            .expect("add_trusted");
        assert_eq!(
            store.expected_fingerprint("example.com", 22),
            Some(fingerprint_sha256(&key))
        );

        let _ = std::fs::remove_file(&path);
    }

    /// A trust store that cannot be read must never be replaced by a file
    /// containing only the new entry. Doing so silently erases every pinned
    /// host key and turns the next connections into "unknown host" prompts,
    /// which is exactly the state a user is most likely to click through.
    #[test]
    fn add_trusted_preserves_non_utf8_comments_and_pinned_entries() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "macsftp_test_known_hosts_nonutf8_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        // A valid pinned entry plus a comment byte sequence that is not UTF-8.
        let mut original = format!("pinned.example ssh-ed25519 {}\n", test_key(11).to_string());
        original.push_str("# hostname: caf");
        let mut bytes = original.into_bytes();
        bytes.push(0xE9); // invalid UTF-8 on its own, like a Latin-1 comment
        bytes.push(b'\n');
        std::fs::write(&path, &bytes).expect("fixture must be written");

        let mut store = KnownHostsStore::empty();
        let result = store.add_trusted("new.example", 22, &test_key(12), &path);

        assert!(
            result.is_ok(),
            "a non-UTF-8 comment must not block trusting a new host"
        );
        let after = std::fs::read(&path).expect("file must still exist");
        assert!(
            after.starts_with(&bytes),
            "existing pinned entries and comments must survive verbatim"
        );
        assert!(
            after
                .windows(b"new.example".len())
                .any(|window| window == b"new.example"),
            "the new entry must be appended"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn add_trusted_appends_to_existing_file() {
        let key1 = test_key(10);
        let key2 = test_key(20);
        let path = std::env::temp_dir().join(format!(
            "macsftp_test_known_hosts_append_{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let mut store = KnownHostsStore::empty();
        store
            .add_trusted("host1.com", 22, &key1, &path)
            .expect("first add");
        store
            .add_trusted("host2.com", 22, &key2, &path)
            .expect("second add");

        assert_eq!(store.entry_count(), 2);
        assert_eq!(
            store.check("host1.com", 22, &key1),
            HostKeyCheckResult::Match
        );
        assert_eq!(
            store.check("host2.com", 22, &key2),
            HostKeyCheckResult::Match
        );

        let _ = std::fs::remove_file(&path);
    }

    mod proptest_invariants {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
            #[test]
            fn inv_add_trusted_roundtrips_and_never_poisons_other_hosts(
                host in prop_oneof![
                    "[a-z0-9.-]{1,16}",
                    Just("::1".to_string()),
                    Just("victim.com,attacker.com".to_string()),
                    Just("*.example.com".to_string()),
                    Just("host?.example.com".to_string()),
                    Just("!victim.com".to_string()),
                    Just("[victim.com]".to_string()),
                    Just("|1|abc|def".to_string()),
                    Just("@revoked".to_string()),
                ],
                port in prop_oneof![Just(22u16), Just(2222u16)],
            ) {
                let key = test_key(77);
                let path = std::env::temp_dir().join(format!(
                    "macsftp-kh-prop-{}-{}.txt",
                    std::process::id(),
                    port
                ));
                let _ = std::fs::remove_file(&path);

                let mut store = KnownHostsStore::empty();
                let res = store.add_trusted(&host, port, &key, &path);
                let _ = std::fs::remove_file(&path);
                if res.is_ok() {
                    prop_assert_eq!(
                        store.check(&host, port, &key),
                        HostKeyCheckResult::Match,
                        "add_trusted({:?}, {}) returned Ok but check() did not Match!",
                        host,
                        port
                    );
                    if host != "victim.com" {
                        prop_assert_eq!(
                            store.check("victim.com", port, &key),
                            HostKeyCheckResult::NotFound,
                            "add_trusted({:?}, {}) poisoned unrelated host victim.com!",
                            host,
                            port
                        );
                    }
                }
            }
        }

        #[test]
        fn inv_expected_fingerprint_consistent_with_check_on_cert_authority() {
            let ca_key = test_key(88);
            let wire_key = test_key(89);
            let content = format!("@cert-authority example.com {}\n", ca_key.to_string());
            let path = write_temp_known_hosts("ca_expected_fp", &content);
            let store = KnownHostsStore::load(&path, None);
            let _ = std::fs::remove_file(&path);

            // check() explicitly skips @cert-authority, returning NotFound.
            assert_eq!(
                store.check("example.com", 22, &wire_key),
                HostKeyCheckResult::NotFound
            );
            // expected_fingerprint() must agree and not report a CA key as the host's pinned key.
            assert_eq!(
                store.expected_fingerprint("example.com", 22),
                None,
                "expected_fingerprint returned a @cert-authority key even though check() skips it"
            );
        }
    }

    #[test]
    fn wildcard_revoked_entry_blocks_key_on_every_matching_host() {
        let revoked_key = test_key(92);
        let other_key = test_key(93);
        // `@revoked *` is the form ssh(1) documents for a compromised key. A
        // pin for the same key must not win over the revocation.
        let content = format!(
            "example.com {key}\n@revoked * {key}\n",
            key = revoked_key.to_string()
        );
        let path = write_temp_known_hosts("revoked_wildcard", &content);
        let store = KnownHostsStore::load(&path, None);
        std::fs::remove_file(path).expect("remove wildcard-revoked known_hosts fixture");

        for (host, port) in [("example.com", 22), ("unpinned.test", 2222)] {
            assert_eq!(
                store.check(host, port, &revoked_key),
                HostKeyCheckResult::Mismatch,
                "a key revoked for every host must be blocked on {host}:{port}"
            );
        }
        assert_eq!(
            store.check("unpinned.test", 22, &other_key),
            HostKeyCheckResult::NotFound,
            "a wildcard revocation must not block unrelated keys"
        );
    }

    #[test]
    fn revoked_patterns_honor_wildcards_and_negation() {
        let revoked_key = test_key(94);
        let content = format!(
            "@revoked *.corp.test,!safe.corp.test,db?.test {}\n",
            revoked_key.to_string()
        );
        let path = write_temp_known_hosts("revoked_patterns", &content);
        let store = KnownHostsStore::load(&path, None);
        std::fs::remove_file(path).expect("remove revoked-pattern known_hosts fixture");

        for (host, expected) in [
            ("web.corp.test", HostKeyCheckResult::Mismatch),
            ("WEB.Corp.Test", HostKeyCheckResult::Mismatch),
            ("db1.test", HostKeyCheckResult::Mismatch),
            ("safe.corp.test", HostKeyCheckResult::NotFound),
            ("db12.test", HostKeyCheckResult::NotFound),
            ("corp.test", HostKeyCheckResult::NotFound),
        ] {
            assert_eq!(store.check(host, 22, &revoked_key), expected, "{host}");
        }
    }

    #[test]
    fn host_lookup_ignores_ascii_case_for_plain_and_hashed_pins() {
        let pinned_key = test_key(95);
        let attacker_key = test_key(96);
        let content = format!("Example.com {}\n", pinned_key.to_string());
        let path = write_temp_known_hosts("host_case", &content);
        let mut store = KnownHostsStore::load(&path, None);
        std::fs::remove_file(path).expect("remove host-case known_hosts fixture");
        // OpenSSH lowercases the host before hashing it.
        let hashed: Entry = format!(
            "{} {}",
            hashed_pattern("[hashed.test]:2222").to_string(),
            pinned_key.to_string()
        )
        .parse()
        .expect("parse hashed known_hosts entry");
        store.user_entries.push(hashed);

        for (host, port) in [
            ("EXAMPLE.com", 22),
            ("example.com", 22),
            ("Hashed.Test", 2222),
        ] {
            assert_eq!(
                store.check(host, port, &pinned_key),
                HostKeyCheckResult::Match,
                "{host}:{port}"
            );
            assert_eq!(
                store.check(host, port, &attacker_key),
                HostKeyCheckResult::Mismatch,
                "retyping {host}:{port} in another case must not downgrade a mismatch to a trust prompt"
            );
        }
    }

    #[test]
    fn standalone_revoked_entry_allows_trust_prompt_for_different_key() {
        let revoked_key = test_key(90);
        let replacement_key = test_key(91);
        let content = format!("@revoked example.com {}\n", revoked_key.to_string());
        let path = write_temp_known_hosts("standalone_revoked_new_key", &content);
        let store = KnownHostsStore::load(&path, None);

        assert_eq!(
            store.check("example.com", 22, &revoked_key),
            HostKeyCheckResult::Mismatch,
            "matching revoked key must still be blocked as Mismatch"
        );
        assert_eq!(
            store.check("example.com", 22, &replacement_key),
            HostKeyCheckResult::NotFound,
            "a standalone @revoked entry must return NotFound for a different unrevoked key"
        );

        std::fs::remove_file(path).expect("remove standalone-revoked known_hosts fixture");
    }

    #[test]
    fn metadata_matches_cached_applies_racy_clean_window() {
        let now = SystemTime::now();
        let old = now - Duration::from_secs(10);
        let fp = FileFingerprint {
            len: 128,
            modified: Some(old),
            sha256: [7u8; 32],
        };
        assert!(metadata_matches_cached(fp, 128, Some(old)));
        assert!(!metadata_matches_cached(fp, 129, Some(old)));
        assert!(!metadata_matches_cached(fp, 128, None));
        assert!(!metadata_matches_cached(
            fp,
            128,
            Some(old + Duration::from_secs(1))
        ));

        let recent_fp = FileFingerprint {
            len: 128,
            modified: Some(now),
            sha256: [7u8; 32],
        };
        assert!(
            !metadata_matches_cached(recent_fp, 128, Some(now)),
            "recently modified file must re-hash inside the racy-clean window"
        );
    }
}
