//! Pure models and matching helpers for recursive local and remote directory search.
//!
//! No filesystem, network, or UI dependencies. Pattern matching supports
//! substring queries and `*`/`?` glob wildcards in linear-space iterative time.

use crate::{LocalEntry, RemoteEntry, RemotePath, TabId, UserFacingError};

/// Default maximum directory depth relative to the search root.
pub const DEFAULT_SEARCH_MAX_DEPTH: usize = 16;
/// Default maximum number of matching entries returned per search.
pub const DEFAULT_SEARCH_MAX_RESULTS: usize = 500;
/// Default maximum number of directories scanned per search.
pub const DEFAULT_SEARCH_MAX_DIRS: usize = 5_000;

/// Unique identifier for one recursive directory search request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DirectorySearchId(pub u64);

/// Command dispatched to the SFTP runtime to recursively search a remote folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRemoteDirCommand {
    pub tab_id: TabId,
    pub session_epoch: u64,
    pub search_id: DirectorySearchId,
    pub root: RemotePath,
    pub pattern: String,
    pub case_sensitive: bool,
    pub include_hidden: bool,
    pub max_depth: usize,
    pub max_results: usize,
    pub max_dirs: usize,
}

/// One matching remote entry with its parent path relative to the search root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSearchHit {
    pub entry: RemoteEntry,
    pub relative_parent: String,
}

/// One matching local entry with its parent path relative to the search root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSearchHit {
    pub entry: LocalEntry,
    pub relative_parent: String,
}

/// Incremental batch of remote search hits streamed from the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSearchBatch {
    pub search_id: DirectorySearchId,
    pub hits: Vec<RemoteSearchHit>,
    pub scanned_dirs: usize,
    pub skipped_dirs: usize,
}

/// Terminal summary emitted when a remote search finishes cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSearchCompleted {
    pub search_id: DirectorySearchId,
    pub scanned_dirs: usize,
    pub skipped_dirs: usize,
    pub matched_count: usize,
    pub truncated: bool,
}

/// Terminal error emitted when a remote search cannot start or loses its root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSearchFailed {
    pub search_id: DirectorySearchId,
    pub error: UserFacingError,
}

/// Return true if `name` matches `pattern`.
///
/// Patterns containing `*` or `?` are matched as full-name glob wildcards
/// (`*` = zero or more characters, `?` = any single character). All other
/// non-empty patterns are matched as substrings.
pub fn matches_search_pattern(name: &str, pattern: &str, case_sensitive: bool) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return false;
    }
    let has_wildcard = trimmed.contains('*') || trimmed.contains('?');
    if !has_wildcard {
        return if case_sensitive {
            name.contains(trimmed)
        } else {
            name.to_lowercase().contains(&trimmed.to_lowercase())
        };
    }

    let name_chars: Vec<char> = if case_sensitive {
        name.chars().collect()
    } else {
        name.to_lowercase().chars().collect()
    };
    let pat_chars: Vec<char> = if case_sensitive {
        trimmed.chars().collect()
    } else {
        trimmed.to_lowercase().chars().collect()
    };
    wildcard_match(&name_chars, &pat_chars)
}

pub(crate) fn wildcard_match(text: &[char], pattern: &[char]) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(saved_pi) = star_pi {
            pi = saved_pi + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

/// Compute `dir_path` relative to `root_path` for display (`""` when equal).
pub fn relative_parent_path(root_path: &str, dir_path: &str) -> String {
    let root = root_path.trim_end_matches('/');
    let dir = dir_path.trim_end_matches('/');
    if root == dir || (root.is_empty() && dir.is_empty()) {
        return String::new();
    }
    if root.is_empty() {
        return dir.trim_start_matches('/').to_string();
    }
    if let Some(rest) = dir.strip_prefix(root)
        && let Some(stripped) = rest.strip_prefix('/')
    {
        return stripped.to_string();
    }
    dir.to_string()
}

#[cfg(test)]
mod tests {
    use super::{matches_search_pattern, relative_parent_path};

    #[test]
    fn substring_matching_respects_case_flag_and_rejects_empty() {
        assert!(!matches_search_pattern("nginx.conf", "", false));
        assert!(!matches_search_pattern("nginx.conf", "   ", false));
        assert!(matches_search_pattern("Nginx.Conf", "nginx", false));
        assert!(!matches_search_pattern("Nginx.Conf", "nginx", true));
        assert!(matches_search_pattern("Nginx.Conf", "Nginx", true));
    }

    #[test]
    fn wildcard_matching_supports_star_and_question_without_backtracking_blowup() {
        assert!(matches_search_pattern("access.2026.log", "*.log", false));
        assert!(matches_search_pattern("ACCESS.LOG", "*.log", false));
        assert!(!matches_search_pattern("ACCESS.LOG", "*.log", true));
        assert!(matches_search_pattern("app1.rs", "app?.rs", true));
        assert!(!matches_search_pattern("app12.rs", "app?.rs", true));
        assert!(matches_search_pattern("a/b/c.txt", "*b*txt", true));
        // Pathological consecutive stars remain fast and return false cleanly.
        let long_name = "a".repeat(256);
        assert!(!matches_search_pattern(&long_name, "*a*a*a*a*a*b", true));
    }

    #[test]
    fn relative_parent_path_formats_root_and_nested_subpaths() {
        assert_eq!(relative_parent_path("/srv/app", "/srv/app"), "");
        assert_eq!(relative_parent_path("/srv/app/", "/srv/app"), "");
        assert_eq!(
            relative_parent_path("/srv/app", "/srv/app/config/prod"),
            "config/prod"
        );
        assert_eq!(relative_parent_path("/", "/"), "");
        assert_eq!(relative_parent_path("/", "/etc/nginx"), "etc/nginx");
    }

    #[test]
    fn remote_search_events_route_to_window() {
        use super::{
            DirectorySearchId, RemoteSearchBatch, RemoteSearchCompleted, RemoteSearchFailed,
        };
        use crate::{
            AppEvent, ErrorCode, RemoteEventScope, RemoteScoped, RoutedEvent, SessionId, TabId,
            UserFacingError, WindowEvent,
        };

        let scope = RemoteEventScope::new(TabId(1), SessionId(2), 3);
        let batch = AppEvent::RemoteSearchBatch(RemoteScoped::new(
            scope.clone(),
            RemoteSearchBatch {
                search_id: DirectorySearchId(1),
                hits: Vec::new(),
                scanned_dirs: 2,
                skipped_dirs: 0,
            },
        ));
        assert!(matches!(
            batch.route(),
            RoutedEvent::Window(WindowEvent::RemoteSearchBatch(_))
        ));

        let completed = AppEvent::RemoteSearchCompleted(RemoteScoped::new(
            scope.clone(),
            RemoteSearchCompleted {
                search_id: DirectorySearchId(1),
                scanned_dirs: 2,
                skipped_dirs: 0,
                matched_count: 1,
                truncated: false,
            },
        ));
        assert!(matches!(
            completed.route(),
            RoutedEvent::Window(WindowEvent::RemoteSearchCompleted(_))
        ));

        let failed = AppEvent::RemoteSearchFailed(RemoteScoped::new(
            scope,
            RemoteSearchFailed {
                search_id: DirectorySearchId(1),
                error: UserFacingError::new(ErrorCode::Unknown, "Failed", "Oops"),
            },
        ));
        assert!(matches!(
            failed.route(),
            RoutedEvent::Window(WindowEvent::RemoteSearchFailed(_))
        ));
    }
}
