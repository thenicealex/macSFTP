use macsftp_core::ResidualTempRecord;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

use super::StorageError;
use crate::{file_lock::FileLock, write_private_file_atomically};

/// A single pending mutation to `residual_temp.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResidualTempDelta {
    Add(ResidualTempRecord),
    Remove {
        transfer_id: macsftp_core::TransferId,
        path: String,
    },
}

/// Collapse redundant residual-temp persistence operations in place.
///
/// An `Add` followed by a `Remove` for the same `(transfer_id, path)` cancels
/// out completely so short-lived transfers avoid disk I/O and fsyncs.
/// Duplicate `Add`s keep the first record (matching `insert_record`), and
/// duplicate `Remove`s collapse to one.
pub fn coalesce_residual_temp_deltas(deltas: &mut Vec<ResidualTempDelta>) {
    enum KeyState {
        Add(ResidualTempRecord),
        Remove,
        RemoveThenAdd(ResidualTempRecord),
    }

    if deltas.len() <= 1 {
        return;
    }

    let mut by_key: HashMap<(macsftp_core::TransferId, String), (usize, KeyState)> =
        HashMap::with_capacity(deltas.len());
    for (seq, delta) in deltas.drain(..).enumerate() {
        match delta {
            ResidualTempDelta::Add(record) => {
                let key = (record.transfer_id, record.path.clone());
                match by_key.get_mut(&key) {
                    None => {
                        by_key.insert(key, (seq, KeyState::Add(record)));
                    }
                    Some((_, KeyState::Add(_))) => {}
                    Some((_, state @ KeyState::Remove)) => {
                        *state = KeyState::RemoveThenAdd(record);
                    }
                    Some((_, KeyState::RemoveThenAdd(_))) => {}
                }
            }
            ResidualTempDelta::Remove { transfer_id, path } => {
                let key = (transfer_id, path);
                match by_key.get_mut(&key) {
                    None => {
                        by_key.insert(key, (seq, KeyState::Remove));
                    }
                    Some((_, KeyState::Add(_))) => {
                        by_key.remove(&key);
                    }
                    Some((_, KeyState::Remove)) => {}
                    Some((_, state @ KeyState::RemoveThenAdd(_))) => {
                        *state = KeyState::Remove;
                    }
                }
            }
        }
    }

    let mut entries: Vec<_> = by_key.into_iter().collect();
    entries.sort_by_key(|(_, (seq, _))| *seq);
    for ((transfer_id, path), (_, state)) in entries {
        match state {
            KeyState::Add(record) => deltas.push(ResidualTempDelta::Add(record)),
            KeyState::Remove => deltas.push(ResidualTempDelta::Remove { transfer_id, path }),
            KeyState::RemoveThenAdd(record) => {
                deltas.push(ResidualTempDelta::Remove { transfer_id, path });
                deltas.push(ResidualTempDelta::Add(record));
            }
        }
    }
}

fn apply_deltas_to_records(
    records: &mut Vec<ResidualTempRecord>,
    deltas: Vec<ResidualTempDelta>,
) -> bool {
    let mut changed = false;
    for delta in deltas {
        match delta {
            ResidualTempDelta::Add(record) => {
                if !macsftp_core::is_valid_residual_temp_path(&record.path) {
                    continue;
                }
                let before = records.len();
                ResidualTempStore::insert_record(records, record);
                changed |= records.len() != before;
            }
            ResidualTempDelta::Remove { transfer_id, path } => {
                changed |= ResidualTempStore::remove_record(records, transfer_id, &path);
            }
        }
    }
    changed
}

/// Persist a batch of residual-temp mutations under a single advisory lock,
/// read, and atomic write. Coalesces redundant deltas before touching disk and
/// skips I/O entirely when the batch is empty or cancels out.
pub fn apply_batch_to_file(
    path: &macsftp_core::LocalPath,
    deltas: &[ResidualTempDelta],
) -> Result<(), StorageError> {
    if deltas.is_empty() {
        return Ok(());
    }
    let mut coalesced = deltas.to_vec();
    coalesce_residual_temp_deltas(&mut coalesced);
    if coalesced.is_empty() {
        return Ok(());
    }
    let _lock = FileLock::acquire(Path::new(path.as_str())).map_err(|error| StorageError::Io {
        path: path.as_str().to_string(),
        message: error.to_string(),
    })?;
    let mut staged = ResidualTempFile::load(path)?;
    if apply_deltas_to_records(&mut staged.records, coalesced) {
        staged.save(path)?;
    }
    Ok(())
}

/// On-disk envelope for residual temporary-transfer files (current architecture §8
/// residual). The versioned wrapper lets the record format evolve without
/// breaking older writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResidualTempFile {
    pub version: u32,
    pub records: Vec<ResidualTempRecord>,
}

impl ResidualTempFile {
    pub const CURRENT_VERSION: u32 = 1;

    pub fn new() -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            records: Vec::new(),
        }
    }

    /// Read the residual-temp file from `path`. A missing file is an empty
    /// store (first launch); other IO or parse failures surface as
    /// `StorageError`. A file written by a newer release is rejected as
    /// `UnsupportedVersion` instead of being silently read and rewritten
    /// lossily.
    pub fn load(path: &macsftp_core::LocalPath) -> Result<Self, StorageError> {
        match std::fs::read_to_string(path.as_str()) {
            Ok(contents) => {
                let parsed: ResidualTempFile =
                    serde_json::from_str(&contents).map_err(|error| StorageError::Parse {
                        message: error.to_string(),
                    })?;
                if parsed.version == 0 || parsed.version > Self::CURRENT_VERSION {
                    return Err(StorageError::UnsupportedVersion {
                        found: parsed.version,
                        supported: Self::CURRENT_VERSION,
                    });
                }
                let mut valid_records = Vec::with_capacity(parsed.records.len());
                for record in parsed.records {
                    if macsftp_core::is_valid_residual_temp_path(&record.path) {
                        valid_records.push(record);
                    }
                }
                Ok(Self {
                    version: parsed.version,
                    records: valid_records,
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(ResidualTempFile::new())
            }
            Err(error) => Err(StorageError::Io {
                path: path.as_str().to_string(),
                message: error.to_string(),
            }),
        }
    }

    /// Atomically write the file via a temp file + rename, so a crash
    /// mid-write can't leave a truncated file.
    pub fn save(&self, path: &macsftp_core::LocalPath) -> Result<(), StorageError> {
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

impl Default for ResidualTempFile {
    fn default() -> Self {
        Self::new()
    }
}

/// Disk-backed residual-temp store. Owns the `residual_temp.json` path
/// and the in-memory `ResidualTempFile`, keeping them in sync. Records are
/// keyed by `(transfer_id, path)` so a temp file created in a previous
/// runtime session (which may reuse transfer ids) is reconciled by its
/// full identity, not just its id.
pub struct ResidualTempStore {
    path: macsftp_core::LocalPath,
    records: Vec<ResidualTempRecord>,
    initial_error: Option<StorageError>,
}

impl ResidualTempStore {
    /// Open the store at `path`, loading any existing records.
    pub fn open(path: macsftp_core::LocalPath) -> Result<Self, StorageError> {
        let file = ResidualTempFile::load(&path)?;
        Ok(Self {
            path,
            records: file.records,
            initial_error: None,
        })
    }

    /// Like `open`, but never fails: a missing or unreadable file yields
    /// an empty store. An unreadable file blocks writes so recovery data is
    /// not overwritten.
    pub fn open_or_empty(path: macsftp_core::LocalPath) -> Self {
        match Self::open(path.clone()) {
            Ok(store) => store,
            Err(error) => Self {
                path,
                records: Vec::new(),
                initial_error: Some(error),
            },
        }
    }

    pub fn path(&self) -> &macsftp_core::LocalPath {
        &self.path
    }

    pub fn records(&self) -> &[ResidualTempRecord] {
        &self.records
    }

    pub fn initial_error(&self) -> Option<&StorageError> {
        self.initial_error.as_ref()
    }

    /// All local residual records (cleaned at launch without a connection).
    /// Local records use the `"local"` connection-key sentinel or have download/local-copy direction.
    pub fn local_records(&self) -> impl Iterator<Item = &ResidualTempRecord> {
        self.records.iter().filter(|record| {
            record.connection_key == "local"
                || matches!(
                    record.direction,
                    macsftp_core::TransferDirection::Download
                        | macsftp_core::TransferDirection::LocalCopy
                )
        })
    }

    /// All remote residual records (upload or remote-to-remote relay) for a given `host:port` connection key.
    pub fn remote_records_for(
        &self,
        connection_key: &str,
    ) -> impl Iterator<Item = &ResidualTempRecord> {
        self.records.iter().filter(move |record| {
            record.connection_key == connection_key
                && matches!(
                    record.direction,
                    macsftp_core::TransferDirection::Upload
                        | macsftp_core::TransferDirection::RemoteTransfer
                )
        })
    }

    fn insert_record(records: &mut Vec<ResidualTempRecord>, record: ResidualTempRecord) {
        if !records
            .iter()
            .any(|r| r.transfer_id == record.transfer_id && r.path == record.path)
        {
            records.push(record);
        }
    }

    fn remove_record(
        records: &mut Vec<ResidualTempRecord>,
        transfer_id: macsftp_core::TransferId,
        path: &str,
    ) -> bool {
        let before = records.len();
        records.retain(|record| record.transfer_id != transfer_id || record.path != path);
        records.len() != before
    }

    /// Append a freshly created residual temp record.
    ///
    /// In-memory only; pair with [`Self::save`] or prefer
    /// [`Self::add_and_save`], which also survives concurrent instances.
    pub fn add(&mut self, record: ResidualTempRecord) {
        // De-dupe by full identity; a re-created temp for the same
        // transfer+path just refreshes the existing record.
        Self::insert_record(&mut self.records, record);
    }

    /// Remove the record matching `(transfer_id, path)`.
    ///
    /// In-memory only; pair with [`Self::save`] or prefer
    /// [`Self::remove_and_save`]. Returns true if a record was removed.
    pub fn remove(&mut self, transfer_id: macsftp_core::TransferId, path: &str) -> bool {
        Self::remove_record(&mut self.records, transfer_id, path)
    }

    /// Flush the in-memory records to disk atomically.
    pub fn save(&self) -> Result<(), StorageError> {
        if self.initial_error.is_some() {
            return Err(StorageError::RecoveryRequired {
                path: self.path.as_str().to_string(),
            });
        }
        ResidualTempFile {
            version: ResidualTempFile::CURRENT_VERSION,
            records: self.records.clone(),
        }
        .save(&self.path)
    }

    /// Register a record and persist it through a serialized read-modify-
    /// write cycle: hold the advisory lock, reload what other app instances
    /// wrote, apply, save. Losing a registration would leave a
    /// `.macsftp-part` file that launch cleanup can never identify.
    pub fn add_and_save(&mut self, record: ResidualTempRecord) -> Result<(), StorageError> {
        self.modify(|records| Self::insert_record(records, record))
    }

    /// Drop a registration and persist under the advisory lock. Returns
    /// whether a record was removed.
    pub fn remove_and_save(
        &mut self,
        transfer_id: macsftp_core::TransferId,
        path: &str,
    ) -> Result<bool, StorageError> {
        let mut removed = false;
        self.modify(|records| removed = Self::remove_record(records, transfer_id, path))?;
        Ok(removed)
    }

    /// Apply a batch of mutations under a single advisory lock and atomic
    /// write, skipping disk I/O if the coalesced batch is empty or makes no
    /// changes.
    pub fn apply_batch_and_save(
        &mut self,
        deltas: &[ResidualTempDelta],
    ) -> Result<(), StorageError> {
        if self.initial_error.is_some() {
            return Err(StorageError::RecoveryRequired {
                path: self.path.as_str().to_string(),
            });
        }
        if deltas.is_empty() {
            return Ok(());
        }
        let mut coalesced = deltas.to_vec();
        coalesce_residual_temp_deltas(&mut coalesced);
        if coalesced.is_empty() {
            return Ok(());
        }
        let _lock =
            FileLock::acquire(Path::new(self.path.as_str())).map_err(|error| StorageError::Io {
                path: self.path.as_str().to_string(),
                message: error.to_string(),
            })?;
        let mut staged = ResidualTempFile::load(&self.path)?;
        if apply_deltas_to_records(&mut staged.records, coalesced) {
            staged.save(&self.path)?;
        }
        self.records = staged.records;
        Ok(())
    }

    fn modify(
        &mut self,
        apply: impl FnOnce(&mut Vec<ResidualTempRecord>),
    ) -> Result<(), StorageError> {
        if self.initial_error.is_some() {
            return Err(StorageError::RecoveryRequired {
                path: self.path.as_str().to_string(),
            });
        }
        let _lock =
            FileLock::acquire(Path::new(self.path.as_str())).map_err(|error| StorageError::Io {
                path: self.path.as_str().to_string(),
                message: error.to_string(),
            })?;
        // Reload so registrations another instance made since our last sync
        // survive this write instead of being clobbered by a stale snapshot.
        let mut staged = ResidualTempFile::load(&self.path)?;
        apply(&mut staged.records);
        staged.save(&self.path)?;
        self.records = staged.records;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use macsftp_core::{LocalPath, ResidualTempRecord, Timestamp, TransferDirection, TransferId};

    use super::{
        ResidualTempDelta, ResidualTempFile, ResidualTempStore, StorageError, apply_batch_to_file,
        coalesce_residual_temp_deltas,
    };

    // Unique temp path per call so concurrent tests never clobber each
    // other's residual_temp.json (current architecture §14).
    fn temp_path() -> LocalPath {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        LocalPath::new(format!(
            "{}/macsftp-residual-{}-{}.json",
            std::env::temp_dir().display(),
            std::process::id(),
            seq
        ))
    }

    fn sample(is_remote: bool, transfer_id: u64, path: &str) -> ResidualTempRecord {
        ResidualTempRecord {
            connection_key: if is_remote {
                "example.com:22".to_string()
            } else {
                "local".to_string()
            },
            direction: TransferDirection::Upload,
            transfer_id: TransferId(transfer_id),
            path: path.to_string(),
            created_at: Timestamp::from_secs_since_epoch(0),
        }
    }

    #[test]
    fn round_trips_through_disk() {
        let path = temp_path();
        let mut store = ResidualTempStore::open_or_empty(path.clone());
        assert!(store.records().is_empty());

        store.add(sample(true, 1, "/srv/.a.txt.macsftp-part-1"));
        store.add(sample(false, 2, "/tmp/.b.txt.macsftp-part-2"));
        store.save().expect("save");

        let reopened = ResidualTempStore::open_or_empty(path);
        assert_eq!(reopened.records().len(), 2);
    }

    #[test]
    fn load_filters_unsafe_residual_paths() {
        let path = temp_path();
        let valid = sample(false, 1, "/tmp/.valid.txt.macsftp-part-1");
        let non_part = sample(false, 2, "/etc/passwd");
        let bidi = sample(false, 3, "/tmp/.evil\u{202E}part.txt.macsftp-part-2");
        let null = sample(false, 4, "/tmp/.null\0.txt.macsftp-part-3");
        let file = ResidualTempFile {
            version: 1,
            records: vec![valid, non_part, bidi, null],
        };
        file.save(&path).expect("save file");

        let store = ResidualTempStore::open(path).expect("open store");
        assert_eq!(store.records().len(), 1);
        assert_eq!(store.records()[0].path, "/tmp/.valid.txt.macsftp-part-1");
    }

    /// A residual file written by a NEWER release must not be silently read
    /// and rewritten with lossy contents; it is version-incompatible input,
    /// classified as UnsupportedVersion like the other stores.
    #[test]
    fn newer_residual_file_version_is_rejected() {
        let path = temp_path();
        std::fs::write(
            path.as_str(),
            r#"{"version": 99, "records": [], "future_field": true}"#,
        )
        .expect("write future residual fixture");
        let raw_before = std::fs::read(path.as_str()).expect("read fixture before");

        let error = ResidualTempStore::open(path.clone())
            .err()
            .expect("future version must be rejected");
        assert!(matches!(
            error,
            StorageError::UnsupportedVersion { found: 99, .. }
        ));
        assert_eq!(
            match error {
                StorageError::UnsupportedVersion { supported, .. } => supported,
                _ => unreachable!("checked above"),
            },
            ResidualTempFile::CURRENT_VERSION
        );

        // Writes stay blocked so recovery data is never overwritten.
        let mut blocked = ResidualTempStore::open_or_empty(path.clone());
        assert!(blocked.initial_error().is_some());
        assert!(matches!(
            blocked.add_and_save(sample(true, 1, "/srv/.a.txt.macsftp-part-1")),
            Err(StorageError::RecoveryRequired { .. })
        ));
        assert_eq!(
            std::fs::read(path.as_str()).expect("read fixture after"),
            raw_before
        );
    }

    /// Two app instances must not erase each other's registrations: the
    /// second writer reloads under the advisory lock first. Losing a record
    /// would leave a `.macsftp-part` file that cleanup can never identify.
    #[test]
    fn concurrent_instances_do_not_lose_residual_records() {
        let path = temp_path();
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
        let mut first = ResidualTempStore::open_or_empty(path.clone());
        let mut second = ResidualTempStore::open_or_empty(path.clone());

        first
            .add_and_save(sample(true, 1, "/srv/.a.txt.macsftp-part-1"))
            .expect("first instance registers");
        // `second` opened before the seed; its stale snapshot must not wipe
        // what `first` recorded.
        second
            .add_and_save(sample(false, 2, "/tmp/.b.txt.macsftp-part-2"))
            .expect("second instance registers");

        let reloaded = ResidualTempStore::open_or_empty(path.clone());
        assert_eq!(reloaded.records().len(), 2, "both records must survive");

        let _ = std::fs::remove_file(path.as_str());
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
    }

    #[test]
    fn missing_file_loads_empty() {
        let store = ResidualTempStore::open_or_empty(temp_path());
        assert!(store.records().is_empty());
    }

    #[test]
    fn corrupt_file_blocks_writes_and_is_preserved() {
        let path = temp_path();
        std::fs::write(path.as_str(), "{not json").expect("write corrupt residual fixture");
        let store = ResidualTempStore::open_or_empty(path.clone());

        assert!(store.records().is_empty());
        assert!(store.initial_error().is_some());
        assert!(matches!(
            store.save(),
            Err(crate::StorageError::RecoveryRequired { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(path.as_str()).expect("read preserved residual fixture"),
            "{not json"
        );
    }

    #[test]
    fn local_and_remote_queries_filter_correctly() {
        let mut store = ResidualTempStore::open_or_empty(temp_path());
        store.add(sample(true, 1, "/srv/.a.txt.macsftp-part-1"));
        store.add(sample(false, 2, "/tmp/.b.txt.macsftp-part-2"));
        store.add(sample(true, 3, "/srv/.c.txt.macsftp-part-3"));

        let locals: Vec<_> = store.local_records().cloned().collect();
        assert_eq!(locals.len(), 1);
        assert_eq!(locals[0].transfer_id, TransferId(2));

        let remotes: Vec<_> = store
            .remote_records_for("example.com:22")
            .cloned()
            .collect();
        assert_eq!(remotes.len(), 2);
    }

    #[test]
    fn remove_drops_by_identity() {
        let mut store = ResidualTempStore::open_or_empty(temp_path());
        store.add(sample(true, 1, "/srv/.a.txt.macsftp-part-1"));
        assert!(store.remove(TransferId(1), "/srv/.a.txt.macsftp-part-1"));
        assert!(store.records().is_empty());
        // Removing a missing identity is a no-op.
        assert!(!store.remove(TransferId(1), "/srv/.a.txt.macsftp-part-1"));
    }

    #[test]
    fn add_dedupes_by_identity() {
        let mut store = ResidualTempStore::open_or_empty(temp_path());
        store.add(sample(true, 1, "/srv/.a.txt.macsftp-part-1"));
        store.add(sample(true, 1, "/srv/.a.txt.macsftp-part-1"));
        assert_eq!(store.records().len(), 1);
    }

    mod proptest_invariants {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
            #[test]
            fn inv_residual_temp_load_only_accepts_part_filenames_without_traversal(
                raw_path in prop_oneof![
                    Just("/tmp/.file.macsftp-part-1".to_string()),
                    Just("/tmp/.macsftp-part-1/important.doc".to_string()),
                    Just("/tmp/.macsftp-part-1/../../etc/hosts".to_string()),
                    Just("/srv/normal.txt".to_string()),
                ],
            ) {
                let file_path = temp_path();
                let payload = ResidualTempFile {
                    version: ResidualTempFile::CURRENT_VERSION,
                    records: vec![sample(false, 1, &raw_path)],
                };
                payload.save(&file_path).expect("save fixture");
                let loaded = ResidualTempFile::load(&file_path).expect("load fixture");
                let _ = std::fs::remove_file(file_path.as_str());

                for record in &loaded.records {
                    let p = std::path::Path::new(&record.path);
                    let has_parent_dir = p
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir));
                    prop_assert!(
                        !has_parent_dir,
                        "ResidualTempFile::load accepted traversal path: {:?}",
                        record.path
                    );
                    let file_name = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("");
                    prop_assert!(
                        file_name.contains(".macsftp-part-"),
                        "ResidualTempFile::load accepted non-part target filename {:?} via ancestor dir in {:?}",
                        file_name,
                        record.path
                    );
                }
            }
        }
    }

    #[test]
    fn remote_transfer_residuals_are_routed_to_remote_records_only() {
        let path = temp_path();
        let mut store = ResidualTempStore::open_or_empty(path.clone());
        store.add(ResidualTempRecord {
            connection_key: "dest.example:22".into(),
            direction: macsftp_core::TransferDirection::RemoteTransfer,
            transfer_id: macsftp_core::TransferId(42),
            path: "/srv/.file.txt.macsftp-part-42".into(),
            created_at: macsftp_core::Timestamp::from_secs_since_epoch(1),
        });
        assert_eq!(store.local_records().count(), 0);
        assert_eq!(store.remote_records_for("dest.example:22").count(), 1);
        assert_eq!(store.remote_records_for("other.example:22").count(), 0);
    }

    #[test]
    fn failed_save_keeps_residual_records_in_memory_unchanged() {
        use std::os::unix::fs::PermissionsExt;

        let directory = format!("{}.dir", temp_path().as_str());
        std::fs::create_dir_all(&directory).expect("create protected residual directory");
        let path = LocalPath::new(format!("{directory}/residual_temp.json"));
        let mut store = ResidualTempStore::open_or_empty(path);
        store
            .add_and_save(sample(true, 1, "/srv/.a.txt.macsftp-part-1"))
            .expect("seed initial residual record and lock file");
        let before = store.records().to_vec();

        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500))
            .expect("make residual directory read-only so atomic save fails");

        assert!(
            store
                .add_and_save(sample(false, 2, "/tmp/.b.txt.macsftp-part-2"))
                .is_err(),
            "add_and_save must fail when directory is read-only"
        );
        assert_eq!(
            store.records(),
            before.as_slice(),
            "failed add_and_save must not mutate in-memory records"
        );

        assert!(
            store
                .remove_and_save(TransferId(1), "/srv/.a.txt.macsftp-part-1")
                .is_err(),
            "remove_and_save must fail when directory is read-only"
        );
        assert_eq!(
            store.records(),
            before.as_slice(),
            "failed remove_and_save must not mutate in-memory records"
        );

        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .expect("restore residual directory permissions");
        std::fs::remove_dir_all(&directory).expect("clean up protected residual directory");
    }

    #[test]
    fn coalesce_cancels_add_remove_and_dedupes_repeats() {
        let a = sample(true, 1, "/srv/.a.txt.macsftp-part-1");
        let a_dup = sample(false, 1, "/srv/.a.txt.macsftp-part-1");
        let b = sample(true, 2, "/srv/.b.txt.macsftp-part-2");
        let c = sample(true, 3, "/srv/.c.txt.macsftp-part-3");

        let mut deltas = vec![
            ResidualTempDelta::Add(a.clone()),
            ResidualTempDelta::Add(b.clone()),
            ResidualTempDelta::Add(b.clone()),
            ResidualTempDelta::Remove {
                transfer_id: TransferId(1),
                path: "/srv/.a.txt.macsftp-part-1".to_string(),
            },
            ResidualTempDelta::Remove {
                transfer_id: TransferId(3),
                path: "/srv/.c.txt.macsftp-part-3".to_string(),
            },
            ResidualTempDelta::Remove {
                transfer_id: TransferId(3),
                path: "/srv/.c.txt.macsftp-part-3".to_string(),
            },
            ResidualTempDelta::Add(a_dup.clone()),
            ResidualTempDelta::Remove {
                transfer_id: TransferId(1),
                path: "/srv/.a.txt.macsftp-part-1".to_string(),
            },
            ResidualTempDelta::Remove {
                transfer_id: TransferId(4),
                path: "/srv/.d.txt.macsftp-part-4".to_string(),
            },
            ResidualTempDelta::Add(c.clone()),
            ResidualTempDelta::Remove {
                transfer_id: TransferId(4),
                path: "/srv/.d.txt.macsftp-part-4".to_string(),
            },
        ];
        coalesce_residual_temp_deltas(&mut deltas);

        assert_eq!(
            deltas,
            vec![
                ResidualTempDelta::Add(b),
                ResidualTempDelta::Remove {
                    transfer_id: TransferId(3),
                    path: "/srv/.c.txt.macsftp-part-3".to_string(),
                },
                ResidualTempDelta::Add(c),
                ResidualTempDelta::Remove {
                    transfer_id: TransferId(4),
                    path: "/srv/.d.txt.macsftp-part-4".to_string(),
                },
            ]
        );
    }

    #[test]
    fn apply_batch_persists_multiple_mutations_and_skips_empty_or_cancelled_batches() {
        let empty_path = temp_path();
        let _ = std::fs::remove_file(empty_path.as_str());
        apply_batch_to_file(&empty_path, &[]).expect("empty batch succeeds");
        assert!(
            !std::path::Path::new(empty_path.as_str()).exists(),
            "empty batch must not create a file"
        );

        let cancelled = vec![
            ResidualTempDelta::Add(sample(true, 10, "/srv/.fast.txt.macsftp-part-10")),
            ResidualTempDelta::Remove {
                transfer_id: TransferId(10),
                path: "/srv/.fast.txt.macsftp-part-10".to_string(),
            },
        ];
        apply_batch_to_file(&empty_path, &cancelled).expect("cancelled batch succeeds");
        assert!(
            !std::path::Path::new(empty_path.as_str()).exists(),
            "cancelled add+remove batch must not create a file"
        );

        let path = temp_path();
        let _ = std::fs::remove_file(path.as_str());
        let mut store = ResidualTempStore::open_or_empty(path.clone());
        let first = sample(true, 1, "/srv/.a.txt.macsftp-part-1");
        let second = sample(false, 2, "/tmp/.b.txt.macsftp-part-2");
        let third = sample(true, 3, "/srv/.c.txt.macsftp-part-3");
        let invalid = sample(true, 4, "/etc/passwd");

        store
            .apply_batch_and_save(&[
                ResidualTempDelta::Add(first.clone()),
                ResidualTempDelta::Add(second.clone()),
                ResidualTempDelta::Add(third.clone()),
                ResidualTempDelta::Add(invalid),
                ResidualTempDelta::Remove {
                    transfer_id: TransferId(2),
                    path: second.path.clone(),
                },
            ])
            .expect("batch save succeeds");

        let reopened = ResidualTempStore::open(path.clone()).expect("reopen after batch");
        assert_eq!(reopened.records(), &[first, third]);

        let _ = std::fs::remove_file(path.as_str());
        let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
    }
}
