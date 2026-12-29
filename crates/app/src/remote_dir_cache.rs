//! Bounded LRU cache for remote directory listings.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use macsftp_core::{ConnectionKey, RemoteEntry, RemotePath};

pub const DEFAULT_MAX_DIRS: usize = 32;
pub const DEFAULT_MAX_TOTAL_ENTRIES: usize = 50_000;
pub const DEFAULT_SOFT_TTL: Duration = Duration::from_secs(60);

type CacheKey = (ConnectionKey, RemotePath);

#[derive(Debug, Clone)]
pub struct CachedRemoteDir {
    pub entries: Vec<RemoteEntry>,
    pub cached_at: Instant,
    pub is_stale: bool,
}

/// Bounded LRU cache keyed by `(ConnectionKey, RemotePath)` with both
/// directory-count and total-entry budgets plus a soft TTL for background
/// revalidation.
#[derive(Debug)]
pub struct RemoteDirCache {
    max_dirs: usize,
    max_total_entries: usize,
    soft_ttl: Duration,
    total_entries: usize,
    entries: HashMap<CacheKey, CachedRemoteDir>,
    /// Front = least recently used, back = most recently used.
    lru_order: VecDeque<CacheKey>,
}

impl Default for RemoteDirCache {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAX_DIRS,
            DEFAULT_MAX_TOTAL_ENTRIES,
            DEFAULT_SOFT_TTL,
        )
    }
}

impl RemoteDirCache {
    pub fn new(max_dirs: usize, max_total_entries: usize, soft_ttl: Duration) -> Self {
        Self {
            max_dirs,
            max_total_entries,
            soft_ttl,
            total_entries: 0,
            entries: HashMap::new(),
            lru_order: VecDeque::new(),
        }
    }

    pub fn get(
        &mut self,
        key: &ConnectionKey,
        path: &RemotePath,
        now: Instant,
    ) -> Option<(&[RemoteEntry], bool)> {
        let cache_key = (key.clone(), path.clone());
        if !self.entries.contains_key(&cache_key) {
            return None;
        }

        self.touch_mru(&cache_key);
        let entry = self.entries.get_mut(&cache_key)?;
        if !entry.is_stale && now.saturating_duration_since(entry.cached_at) >= self.soft_ttl {
            entry.is_stale = true;
        }
        Some((entry.entries.as_slice(), entry.is_stale))
    }

    pub fn insert(
        &mut self,
        key: ConnectionKey,
        path: RemotePath,
        entries: Vec<RemoteEntry>,
        now: Instant,
    ) {
        let cache_key = (key, path);
        self.remove_key(&cache_key);

        let new_len = entries.len();
        if self.max_dirs == 0 || new_len > self.max_total_entries {
            return;
        }

        while self.entries.len() >= self.max_dirs
            || self.total_entries.saturating_add(new_len) > self.max_total_entries
        {
            if !self.evict_lru() {
                return;
            }
        }

        self.total_entries = self.total_entries.saturating_add(new_len);
        self.lru_order.push_back(cache_key.clone());
        self.entries.insert(
            cache_key,
            CachedRemoteDir {
                entries,
                cached_at: now,
                is_stale: false,
            },
        );
    }

    pub fn invalidate_path(&mut self, key: &ConnectionKey, path: &RemotePath) {
        let cache_key = (key.clone(), path.clone());
        self.remove_key(&cache_key);
    }

    pub fn invalidate_connection(&mut self, key: &ConnectionKey) {
        let keys_to_remove: Vec<CacheKey> = self
            .entries
            .keys()
            .filter(|(entry_key, _)| entry_key == key)
            .cloned()
            .collect();
        for cache_key in keys_to_remove {
            self.remove_key(&cache_key);
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub fn total_entries(&self) -> usize {
        self.total_entries
    }

    #[cfg(test)]
    pub fn clear(&mut self) {
        self.entries.clear();
        self.lru_order.clear();
        self.total_entries = 0;
    }

    fn touch_mru(&mut self, cache_key: &CacheKey) {
        if self.lru_order.back() == Some(cache_key) {
            return;
        }
        self.lru_order.retain(|existing| existing != cache_key);
        self.lru_order.push_back(cache_key.clone());
    }

    fn remove_key(&mut self, cache_key: &CacheKey) -> bool {
        let Some(removed) = self.entries.remove(cache_key) else {
            return false;
        };
        self.total_entries = self.total_entries.saturating_sub(removed.entries.len());
        self.lru_order.retain(|existing| existing != cache_key);
        true
    }

    fn evict_lru(&mut self) -> bool {
        while let Some(oldest) = self.lru_order.pop_front() {
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_entries = self.total_entries.saturating_sub(removed.entries.len());
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use macsftp_core::{ConnectionPoolIdentity, FileKind, SessionId};

    fn conn(id: u64) -> ConnectionKey {
        ConnectionKey {
            host: format!("host-{id}.example.com"),
            port: 22,
            username: "alice".to_string(),
            identity: ConnectionPoolIdentity::Ephemeral(SessionId(id)),
        }
    }

    fn dir_entries(prefix: &str, count: usize) -> Vec<RemoteEntry> {
        (0..count)
            .map(|i| RemoteEntry {
                name: format!("{prefix}-{i}"),
                path: RemotePath::new(format!("/{prefix}/{i}")),
                kind: FileKind::File,
                size: Some(i as u64),
                permissions: Some(0o644),
                modified_at: None,
                link_target: None,
            })
            .collect()
    }

    #[test]
    fn evicts_least_recently_used_directory_when_max_dirs_exceeded() {
        let now = Instant::now();
        let mut cache = RemoteDirCache::new(2, 100, Duration::from_secs(60));
        let key = conn(1);
        let p1 = RemotePath::new("/one");
        let p2 = RemotePath::new("/two");
        let p3 = RemotePath::new("/three");

        cache.insert(key.clone(), p1.clone(), dir_entries("one", 2), now);
        cache.insert(key.clone(), p2.clone(), dir_entries("two", 3), now);
        // Touch p1 so p2 becomes the LRU entry.
        assert!(cache.get(&key, &p1, now).is_some());

        cache.insert(key.clone(), p3.clone(), dir_entries("three", 4), now);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_entries(), 6);
        assert!(cache.get(&key, &p1, now).is_some());
        assert!(cache.get(&key, &p2, now).is_none());
        assert!(cache.get(&key, &p3, now).is_some());
    }

    #[test]
    fn evicts_until_total_entry_budget_fits_and_skips_oversized_dir() {
        let now = Instant::now();
        let mut cache = RemoteDirCache::new(10, 10, Duration::from_secs(60));
        let key = conn(1);
        let p1 = RemotePath::new("/a");
        let p2 = RemotePath::new("/b");
        let p3 = RemotePath::new("/c");
        let oversized = RemotePath::new("/huge");

        cache.insert(key.clone(), p1.clone(), dir_entries("a", 4), now);
        cache.insert(key.clone(), p2.clone(), dir_entries("b", 4), now);
        assert_eq!(cache.total_entries(), 8);

        cache.insert(key.clone(), p3.clone(), dir_entries("c", 5), now);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_entries(), 9);
        assert!(cache.get(&key, &p1, now).is_none());
        assert!(cache.get(&key, &p2, now).is_some());
        assert!(cache.get(&key, &p3, now).is_some());

        cache.insert(key.clone(), oversized.clone(), dir_entries("huge", 11), now);
        assert!(cache.get(&key, &oversized, now).is_none());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_entries(), 9);
    }

    #[test]
    fn marks_entry_stale_after_soft_ttl_and_resets_on_reinsert() {
        let start = Instant::now();
        let ttl = Duration::from_secs(60);
        let mut cache = RemoteDirCache::new(4, 100, ttl);
        let key = conn(1);
        let path = RemotePath::new("/var/log");

        cache.insert(key.clone(), path.clone(), dir_entries("log", 2), start);
        let (_, is_stale) = cache
            .get(&key, &path, start + Duration::from_secs(59))
            .expect("entry should be cached");
        assert!(!is_stale);

        let (_, is_stale) = cache
            .get(&key, &path, start + Duration::from_secs(60))
            .expect("entry should still be returned when stale");
        assert!(is_stale);

        // Fresh insert resets staleness.
        cache.insert(
            key.clone(),
            path.clone(),
            dir_entries("log", 3),
            start + Duration::from_secs(61),
        );
        assert_eq!(cache.total_entries(), 3);
        let (entries, is_stale) = cache
            .get(&key, &path, start + Duration::from_secs(70))
            .expect("refreshed entry should be cached");
        assert_eq!(entries.len(), 3);
        assert!(!is_stale);
    }

    #[test]
    fn invalidates_single_path_and_entire_connection() {
        let now = Instant::now();
        let mut cache = RemoteDirCache::default();
        let conn_a = conn(1);
        let conn_b = conn(2);
        let p1 = RemotePath::new("/etc");
        let p2 = RemotePath::new("/tmp");

        cache.insert(conn_a.clone(), p1.clone(), dir_entries("etc", 2), now);
        cache.insert(conn_a.clone(), p2.clone(), dir_entries("tmp", 3), now);
        cache.insert(conn_b.clone(), p1.clone(), dir_entries("b-etc", 4), now);

        cache.invalidate_path(&conn_a, &p1);
        assert!(cache.get(&conn_a, &p1, now).is_none());
        assert!(cache.get(&conn_a, &p2, now).is_some());
        assert!(cache.get(&conn_b, &p1, now).is_some());
        assert_eq!(cache.total_entries(), 7);

        cache.invalidate_connection(&conn_a);
        assert!(cache.get(&conn_a, &p2, now).is_none());
        assert!(cache.get(&conn_b, &p1, now).is_some());
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_entries(), 4);

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.total_entries(), 0);
    }
}
