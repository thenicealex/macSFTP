//! Pure transfer exclusion rule matching and sanitization.
//!
//! No filesystem, network, or UI dependencies. Patterns use linear-space
//! iterative glob matching (`*` and `?`) reused from `directory_search`.
//! Trailing `/` restricts a pattern to directories only.

use crate::directory_search::wildcard_match;
use crate::is_bidi_or_control;

/// Built-in one-click preset patterns offered in Settings → General → Transfers.
pub const DEFAULT_TRANSFER_EXCLUDE_PRESETS: &[&str] = &[
    ".DS_Store",
    "node_modules/",
    ".git/",
    "target/",
    "__pycache__/",
    "*.log",
    "*.tmp",
];

/// Validate and normalize one user-entered transfer exclude pattern.
///
/// Patterns match a single entry name (with optional `*`/`?` wildcards) and
/// may end with `/` to match directories only. Empty strings, bare `/`,
/// control/Bidi characters, and embedded path separators are rejected.
pub fn normalize_exclude_pattern(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(is_bidi_or_control) {
        return None;
    }
    let is_dir_only = trimmed.ends_with('/');
    let body = trimmed.trim_end_matches('/');
    if body.is_empty() || body.contains('/') || body.contains('\\') || body == "." || body == ".." {
        return None;
    }
    if is_dir_only {
        Some(format!("{body}/"))
    } else {
        Some(body.to_string())
    }
}

/// Normalize, reject invalid entries, and deduplicate (case-insensitively)
/// while preserving insertion order.
pub fn sanitize_exclude_patterns(patterns: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::with_capacity(patterns.len());
    let mut cleaned = Vec::with_capacity(patterns.len());
    for raw in patterns.drain(..) {
        if let Some(normalized) = normalize_exclude_pattern(&raw)
            && seen.insert(normalized.to_lowercase())
        {
            cleaned.push(normalized);
        }
    }
    *patterns = cleaned;
}

/// Return `true` when an entry discovered during recursive directory planning
/// matches any configured exclude pattern.
///
/// Matching is case-insensitive full-name glob matching (`*` = zero or more
/// characters, `?` = any single character). Patterns ending with `/` match
/// directories only.
pub fn is_excluded_entry(name: &str, is_dir: bool, patterns: &[String]) -> bool {
    if patterns.is_empty() || name.is_empty() {
        return false;
    }
    let name_chars: Vec<char> = name.to_lowercase().chars().collect();
    for raw_pattern in patterns {
        let trimmed = raw_pattern.trim();
        if trimmed.is_empty() {
            continue;
        }
        let dir_only = trimmed.ends_with('/');
        if dir_only && !is_dir {
            continue;
        }
        let body = trimmed.trim_end_matches('/');
        if body.is_empty() {
            continue;
        }
        let pattern_chars: Vec<char> = body.to_lowercase().chars().collect();
        if wildcard_match(&name_chars, &pattern_chars) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{is_excluded_entry, normalize_exclude_pattern, sanitize_exclude_patterns};

    #[test]
    fn normalize_and_sanitize_accept_valid_globs_and_reject_unsafe_or_nested_paths() {
        assert_eq!(
            normalize_exclude_pattern("  .DS_Store  "),
            Some(".DS_Store".to_string())
        );
        assert_eq!(
            normalize_exclude_pattern("node_modules///"),
            Some("node_modules/".to_string())
        );
        assert_eq!(
            normalize_exclude_pattern("*.log"),
            Some("*.log".to_string())
        );
        assert_eq!(normalize_exclude_pattern(""), None);
        assert_eq!(normalize_exclude_pattern("   "), None);
        assert_eq!(normalize_exclude_pattern("/"), None);
        assert_eq!(normalize_exclude_pattern("."), None);
        assert_eq!(normalize_exclude_pattern(".."), None);
        assert_eq!(normalize_exclude_pattern("a/b"), None);
        assert_eq!(normalize_exclude_pattern("a\\b"), None);
        assert_eq!(normalize_exclude_pattern("bad\u{202E}name"), None);
        assert_eq!(normalize_exclude_pattern("bad\nname"), None);

        let mut list = vec![
            " .DS_Store ".to_string(),
            ".ds_store".to_string(),
            "node_modules//".to_string(),
            "a/b".to_string(),
            "*.tmp".to_string(),
            "NODE_MODULES/".to_string(),
        ];
        sanitize_exclude_patterns(&mut list);
        assert_eq!(list, vec![".DS_Store", "node_modules/", "*.tmp"]);
    }

    #[test]
    fn matching_uses_full_name_case_insensitive_globs_and_dir_only_suffix() {
        let patterns = vec![
            ".DS_Store".to_string(),
            "node_modules/".to_string(),
            "*.log".to_string(),
            "temp?.txt".to_string(),
        ];

        assert!(!is_excluded_entry(".DS_Store", false, &[]));
        assert!(is_excluded_entry(".DS_Store", false, &patterns));
        assert!(is_excluded_entry(".ds_store", true, &patterns));
        // Exact match, not substring.
        assert!(!is_excluded_entry("backup.DS_Store.txt", false, &patterns));

        // Trailing '/' matches directories only.
        assert!(is_excluded_entry("node_modules", true, &patterns));
        assert!(is_excluded_entry("NODE_MODULES", true, &patterns));
        assert!(!is_excluded_entry("node_modules", false, &patterns));
        assert!(!is_excluded_entry("node_modules_backup", true, &patterns));

        // Wildcards.
        assert!(is_excluded_entry("Server.LOG", false, &patterns));
        assert!(!is_excluded_entry("server.log.bak", false, &patterns));
        assert!(is_excluded_entry("temp1.txt", false, &patterns));
        assert!(!is_excluded_entry("temp12.txt", false, &patterns));

        // Pathological consecutive stars remain linear and return false cleanly.
        let long_name = "a".repeat(256);
        assert!(!is_excluded_entry(
            &long_name,
            false,
            &["*a*a*a*a*a*b".to_string()]
        ));
    }
}
