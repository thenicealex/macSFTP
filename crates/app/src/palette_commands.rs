//! Explicit command palette registry (phase 4).
//! Not reflective of all `actions!` — only user-facing commands with stable ids.
//! Each row carries the action it runs; the palette never calls a handler itself.

use gpui_kit::Action;

use crate::app_actions::{
    CancelAllTransfers, ChangePermissions, CloseTab, CompareSelectedFiles, CopyPath,
    DeleteSelection, DownloadSelection, FilterPane, FocusLeftPane, FocusRightPane, GoToPath,
    MoveTabToOppositePane, NavigateBack, NavigateForward, NewFolder, NewTab, OpenCommandPalette,
    OpenLogFolder, OpenProfiles, OpenSelectedEntry, OpenSettings, ParentDirectory,
    PauseAllTransfers, QuickLookSelection, ReconnectTab, RefreshPane, RenameEntry,
    ResumeAllTransfers, SearchDirectory, ShowAbout, ShowInFinder, ShowTransferDrawer,
    SortByDateModifiedAscending, SortByDateModifiedDescending, SortByNameAscending,
    SortByNameDescending, SortBySizeAscending, SortBySizeDescending, SwapActiveTabs,
    ToggleHiddenFiles, TransferSelection, UploadEditedFile, UploadSelection,
};

/// Coarse availability predicate for a palette entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteWhen {
    Always,
    HasTabs,
    HasActiveTab,
    FocusedRemoteConnected,
    CanTransferBetweenPanes,
    LocalRemoteTransferReady,
    CanCompareSelectedFiles,
}

/// One command exposed in the command palette.
#[derive(Debug, Clone, Copy)]
pub struct PaletteCommand {
    pub id: &'static str,
    pub title: &'static str,
    pub keywords: &'static [&'static str],
    pub keybinding: Option<&'static str>,
    pub when: PaletteWhen,
    /// The action this row runs — the same one the menu bar and keymap use.
    pub action: fn() -> Box<dyn Action>,
}

/// View-side facts used to evaluate [`PaletteWhen`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaletteContext {
    pub has_tabs: bool,
    pub has_active_tab: bool,
    pub focused_remote_connected: bool,
    pub can_transfer_between_panes: bool,
    pub local_remote_transfer_ready: bool,
    pub can_compare_selected_files: bool,
}

static PALETTE_COMMANDS: &[PaletteCommand] = &[
    PaletteCommand {
        id: "NewTab",
        title: "New Tab",
        keywords: &["connection", "open", "connect", "tab", "new tab", "local"],
        keybinding: Some("⌘T"),
        when: PaletteWhen::Always,
        action: || Box::new(NewTab),
    },
    PaletteCommand {
        id: "CloseTab",
        title: "Close Tab",
        keywords: &["close", "dismiss"],
        keybinding: Some("⌘W"),
        when: PaletteWhen::HasTabs,
        action: || Box::new(CloseTab),
    },
    PaletteCommand {
        id: "MoveTabToOppositePane",
        title: "Move Tab to Opposite Pane",
        keywords: &["move", "tab", "pane", "left", "right", "opposite"],
        keybinding: None,
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(MoveTabToOppositePane),
    },
    PaletteCommand {
        id: "SwapActiveTabs",
        title: "Swap Active Tabs",
        keywords: &["swap", "panes", "tabs", "flip", "left", "right"],
        keybinding: None,
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(SwapActiveTabs),
    },
    PaletteCommand {
        id: "RefreshPane",
        title: "Refresh",
        keywords: &["reload", "update", "list"],
        keybinding: Some("⌘R"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(RefreshPane),
    },
    PaletteCommand {
        id: "FocusLeftPane",
        title: "Focus Left Pane",
        keywords: &["left", "pane", "local", "side", "focus left pane"],
        keybinding: Some("⌘1"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(FocusLeftPane),
    },
    PaletteCommand {
        id: "FocusRightPane",
        title: "Focus Right Pane",
        keywords: &[
            "right",
            "pane",
            "remote",
            "side",
            "server",
            "focus right pane",
        ],
        keybinding: Some("⌘2"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(FocusRightPane),
    },
    PaletteCommand {
        id: "OpenSelectedEntry",
        title: "Open",
        keywords: &["enter", "open selected", "open file", "launch"],
        keybinding: Some("↩"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(OpenSelectedEntry),
    },
    PaletteCommand {
        id: "QuickLookSelection",
        title: "Quick Look",
        keywords: &["preview", "quick look", "space", "inspect", "view"],
        keybinding: Some("⌘Y"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(QuickLookSelection),
    },
    PaletteCommand {
        id: "TransferSelection",
        title: "Transfer to Opposite Pane",
        keywords: &["transfer", "upload", "download", "send", "copy", "opposite"],
        keybinding: None,
        when: PaletteWhen::CanTransferBetweenPanes,
        action: || Box::new(TransferSelection),
    },
    PaletteCommand {
        id: "UploadSelection",
        title: "Upload",
        keywords: &["put", "send", "transfer", "upload selection"],
        keybinding: Some("⌘U"),
        when: PaletteWhen::LocalRemoteTransferReady,
        action: || Box::new(UploadSelection),
    },
    PaletteCommand {
        id: "UploadEditedFile",
        title: "Upload Edited File",
        keywords: &["upload", "edit", "save", "remote edit", "changes"],
        keybinding: Some("⌘⇧U"),
        when: PaletteWhen::FocusedRemoteConnected,
        action: || Box::new(UploadEditedFile),
    },
    PaletteCommand {
        id: "DownloadSelection",
        title: "Download",
        keywords: &["get", "receive", "transfer", "download selection"],
        keybinding: Some("⌘D"),
        when: PaletteWhen::LocalRemoteTransferReady,
        action: || Box::new(DownloadSelection),
    },
    PaletteCommand {
        id: "CompareSelectedFiles",
        title: "Compare Selected Files",
        keywords: &["diff", "compare", "side by side", "two panes"],
        keybinding: Some("⌘⇧D"),
        when: PaletteWhen::CanCompareSelectedFiles,
        action: || Box::new(CompareSelectedFiles),
    },
    PaletteCommand {
        id: "PauseAllTransfers",
        title: "Pause All Transfers",
        keywords: &["pause", "suspend", "hold", "transfers", "queue"],
        keybinding: None,
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(PauseAllTransfers),
    },
    PaletteCommand {
        id: "ResumeAllTransfers",
        title: "Resume All Transfers",
        keywords: &["resume", "continue", "unpause", "transfers", "queue"],
        keybinding: None,
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(ResumeAllTransfers),
    },
    PaletteCommand {
        id: "CancelAllTransfers",
        title: "Cancel All Transfers",
        keywords: &["stop", "abort", "cancel", "transfers", "queue"],
        keybinding: Some("⌘."),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(CancelAllTransfers),
    },
    PaletteCommand {
        id: "ShowTransferDrawer",
        title: "Transfers",
        keywords: &[
            "queue",
            "jobs",
            "progress",
            "show transfers",
            "hide transfers",
            "toggle transfers",
        ],
        keybinding: Some("⌘J"),
        when: PaletteWhen::Always,
        action: || Box::new(ShowTransferDrawer),
    },
    PaletteCommand {
        id: "OpenSettings",
        title: "Settings…",
        keywords: &["preferences", "options", "config", "open settings"],
        keybinding: Some("⌘,"),
        when: PaletteWhen::Always,
        action: || Box::new(OpenSettings),
    },
    PaletteCommand {
        id: "OpenProfiles",
        title: "Manage Servers…",
        keywords: &[
            "server",
            "servers",
            "manage servers",
            "connections",
            "profile",
            "credentials",
            "settings",
            "manage profiles",
        ],
        keybinding: None,
        when: PaletteWhen::Always,
        action: || Box::new(OpenProfiles),
    },
    PaletteCommand {
        id: "ShowAbout",
        title: "About macSFTP",
        keywords: &["version", "info"],
        keybinding: None,
        when: PaletteWhen::Always,
        action: || Box::new(ShowAbout),
    },
    PaletteCommand {
        id: "DeleteSelection",
        title: "Delete",
        keywords: &["remove", "trash", "rm", "delete selection"],
        keybinding: Some("⌘⌫"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(DeleteSelection),
    },
    PaletteCommand {
        id: "RenameEntry",
        title: "Rename",
        keywords: &["mv", "move", "name"],
        keybinding: Some("F2"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(RenameEntry),
    },
    PaletteCommand {
        id: "NewFolder",
        title: "New Folder",
        keywords: &["mkdir", "directory", "create"],
        keybinding: Some("⌘⇧N"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(NewFolder),
    },
    PaletteCommand {
        id: "ChangePermissions",
        title: "Permissions…",
        keywords: &["chmod", "permissions", "mode", "rwx", "octal"],
        keybinding: Some("⌘⇧I"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(ChangePermissions),
    },
    PaletteCommand {
        id: "FilterPane",
        title: "Filter Files",
        keywords: &["search", "find", "narrow", "filter pane"],
        keybinding: Some("⌘F"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(FilterPane),
    },
    PaletteCommand {
        id: "SearchDirectory",
        title: "Search Folder…",
        keywords: &[
            "search",
            "find",
            "recursive",
            "glob",
            "wildcard",
            "remote search",
        ],
        keybinding: Some("⌘⇧F"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(SearchDirectory),
    },
    PaletteCommand {
        id: "GoToPath",
        title: "Go to Folder",
        keywords: &["jump", "cd", "location", "go to path"],
        keybinding: Some("⌘⇧G"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(GoToPath),
    },
    // Sort sets field and direction explicitly, mirroring View ▸ Sort By: the
    // palette row and the menu item read the same way, and neither has to
    // show which sort is active (§12.2).
    PaletteCommand {
        id: "SortByNameAscending",
        title: "Sort by Name (A→Z)",
        keywords: &["sort", "order", "name", "ascending"],
        keybinding: None,
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(SortByNameAscending),
    },
    PaletteCommand {
        id: "SortByNameDescending",
        title: "Sort by Name (Z→A)",
        keywords: &["sort", "order", "name", "descending", "reverse"],
        keybinding: None,
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(SortByNameDescending),
    },
    PaletteCommand {
        id: "SortBySizeAscending",
        title: "Sort by Size (Smallest First)",
        keywords: &["sort", "order", "size", "ascending"],
        keybinding: None,
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(SortBySizeAscending),
    },
    PaletteCommand {
        id: "SortBySizeDescending",
        title: "Sort by Size (Largest First)",
        keywords: &["sort", "order", "size", "descending", "reverse"],
        keybinding: None,
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(SortBySizeDescending),
    },
    PaletteCommand {
        id: "SortByDateModifiedAscending",
        title: "Sort by Last Modified (Oldest First)",
        keywords: &["sort", "order", "modified", "date", "ascending"],
        keybinding: None,
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(SortByDateModifiedAscending),
    },
    PaletteCommand {
        id: "SortByDateModifiedDescending",
        title: "Sort by Last Modified (Newest First)",
        keywords: &["sort", "order", "modified", "date", "descending", "reverse"],
        keybinding: None,
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(SortByDateModifiedDescending),
    },
    PaletteCommand {
        id: "NavigateBack",
        title: "Back",
        keywords: &["history", "previous"],
        keybinding: Some("⌘["),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(NavigateBack),
    },
    PaletteCommand {
        id: "NavigateForward",
        title: "Forward",
        keywords: &["history", "next"],
        keybinding: Some("⌘]"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(NavigateForward),
    },
    // Toolbar parent-directory control (⌘↑). Display string is the source of
    // truth for path-bar tooltips via `labeled_shortcut`.
    PaletteCommand {
        id: "ParentDirectory",
        title: "Up One Level",
        keywords: &["up", "cd..", "parent", "folder", "parent directory"],
        keybinding: Some("⌘↑"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(ParentDirectory),
    },
    PaletteCommand {
        id: "ToggleHiddenFiles",
        title: "Show Hidden Files",
        keywords: &["dotfiles", "hidden", "toggle"],
        keybinding: Some("⌘⇧."),
        when: PaletteWhen::Always,
        action: || Box::new(ToggleHiddenFiles),
    },
    PaletteCommand {
        id: "CopyPath",
        title: "Copy Path",
        keywords: &["clipboard", "path"],
        keybinding: Some("⌘⇧C"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(CopyPath),
    },
    PaletteCommand {
        id: "ShowInFinder",
        title: "Show in Finder",
        keywords: &["reveal", "finder", "locate", "show in finder"],
        keybinding: None,
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(ShowInFinder),
    },
    PaletteCommand {
        id: "ReconnectTab",
        title: "Reconnect",
        keywords: &["retry", "connect", "session"],
        keybinding: Some("⌘⇧R"),
        when: PaletteWhen::HasActiveTab,
        action: || Box::new(ReconnectTab),
    },
    PaletteCommand {
        id: "OpenLogFolder",
        title: "Show Logs",
        keywords: &["logs", "diagnostics", "debug", "open log folder"],
        keybinding: None,
        when: PaletteWhen::Always,
        action: || Box::new(OpenLogFolder),
    },
    PaletteCommand {
        id: "OpenCommandPalette",
        title: "Find an Action",
        keywords: &["commands", "actions", "search", "command palette"],
        keybinding: Some("⌘⇧P"),
        when: PaletteWhen::Always,
        action: || Box::new(OpenCommandPalette),
    },
];

pub fn all_palette_commands() -> &'static [PaletteCommand] {
    PALETTE_COMMANDS
}

/// Display key chord for a registry id (e.g. `"RefreshPane"` → `Some("⌘R")`).
/// Tooltips should use this (or [`labeled_shortcut`]) so path-bar strings cannot
/// drift from palette rows. Actual key bindings live in `app_actions`; these
/// strings are display-only.
pub fn keybinding_for(command_id: &str) -> Option<&'static str> {
    all_palette_commands()
        .iter()
        .find(|command| command.id == command_id)
        .and_then(|command| command.keybinding)
}

/// `"Refresh"` + `"RefreshPane"` → `"Refresh (⌘R)"`. Falls back to `label` alone
/// when the id is missing or has no keybinding.
pub fn labeled_shortcut(label: &str, command_id: &str) -> String {
    match keybinding_for(command_id) {
        Some(key) => format!("{label} ({key})"),
        None => label.to_string(),
    }
}

/// Filter the registry by `when` and scored case-insensitive fuzzy matching
/// across `title` and `keywords`. Empty/whitespace queries keep the exact
/// original registration order.
pub fn filter_palette_commands(query: &str, ctx: &PaletteContext) -> Vec<&'static PaletteCommand> {
    let needle = query.trim();
    if needle.is_empty() {
        return all_palette_commands()
            .iter()
            .filter(|command| when_matches(command.when, ctx))
            .collect();
    }

    let needle_ascii = needle.is_ascii().then(|| needle.to_ascii_lowercase());
    let needle_unicode = if needle_ascii.is_none() {
        Some(needle.to_lowercase().chars().collect::<Vec<char>>())
    } else {
        None
    };

    let mut scored: Vec<(i32, usize, usize, &'static PaletteCommand)> = all_palette_commands()
        .iter()
        .enumerate()
        .filter(|(_, command)| when_matches(command.when, ctx))
        .filter_map(|(index, command)| {
            let score =
                command_match_score(command, needle_ascii.as_deref(), needle_unicode.as_deref())?;
            Some((score, command.title.len(), index, command))
        })
        .collect();

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    scored
        .into_iter()
        .map(|(_, _, _, command)| command)
        .collect()
}

fn when_matches(when: PaletteWhen, ctx: &PaletteContext) -> bool {
    match when {
        PaletteWhen::Always => true,
        PaletteWhen::HasTabs => ctx.has_tabs,
        PaletteWhen::HasActiveTab => ctx.has_active_tab,
        PaletteWhen::FocusedRemoteConnected => ctx.focused_remote_connected,
        PaletteWhen::CanTransferBetweenPanes => ctx.can_transfer_between_panes,
        PaletteWhen::LocalRemoteTransferReady => ctx.local_remote_transfer_ready,
        PaletteWhen::CanCompareSelectedFiles => ctx.can_compare_selected_files,
    }
}

fn command_match_score(
    command: &PaletteCommand,
    needle_ascii: Option<&str>,
    needle_unicode: Option<&[char]>,
) -> Option<i32> {
    let title = command.title.trim_end_matches('…');
    let title_score = match (needle_ascii, needle_unicode) {
        (Some(needle), _) => fuzzy_score_str(title, Some(needle), None),
        (None, Some(needle)) => fuzzy_score_str(title, None, Some(needle)),
        (None, None) => None,
    };

    // Slightly favor title hits over keyword hits so a title acronym (e.g.
    // "st" → "Swap Active Tabs") outranks an incidental keyword match while
    // exact keywords (e.g. "mkdir", "diff") still surface at the top.
    const KEYWORD_PENALTY: i32 = 25;
    let best_keyword_score = command
        .keywords
        .iter()
        .filter_map(|keyword| match (needle_ascii, needle_unicode) {
            (Some(needle), _) => fuzzy_score_str(keyword, Some(needle), None),
            (None, Some(needle)) => fuzzy_score_str(keyword, None, Some(needle)),
            (None, None) => None,
        })
        .max()
        .map(|score| score - KEYWORD_PENALTY);

    match (title_score, best_keyword_score) {
        (Some(title), Some(keyword)) => Some(title.max(keyword)),
        (title, keyword) => title.or(keyword),
    }
}

fn fuzzy_score_str(
    candidate: &str,
    needle_ascii: Option<&str>,
    needle_unicode: Option<&[char]>,
) -> Option<i32> {
    if let Some(needle) = needle_ascii
        && candidate.is_ascii()
    {
        let haystack: Vec<u8> = candidate
            .bytes()
            .map(|byte| byte.to_ascii_lowercase())
            .collect();
        let needle_bytes = needle.as_bytes();
        return score_subsequence(&haystack, needle_bytes, |index| {
            index == 0 || is_word_separator_byte(haystack[index - 1])
        });
    }

    let haystack_chars: Vec<char> = candidate.to_lowercase().chars().collect();
    let owned_needle;
    let needle_chars = if let Some(chars) = needle_unicode {
        chars
    } else {
        let needle = needle_ascii?;
        owned_needle = needle.chars().collect::<Vec<char>>();
        &owned_needle
    };

    score_subsequence(&haystack_chars, needle_chars, |index| {
        index == 0 || is_word_separator_char(haystack_chars[index - 1])
    })
}

fn is_word_separator_byte(byte: u8) -> bool {
    matches!(byte, b' ' | b'-' | b'_' | b'/' | b'(' | b')' | b'.')
}

fn is_word_separator_char(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '-' | '_' | '/' | '(' | ')' | '.' | '…' | '→' | '\t'
    )
}

fn find_subslice<T: PartialEq>(haystack: &[T], needle: &[T]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn score_subsequence<T: Copy + Eq>(
    haystack: &[T],
    needle: &[T],
    is_boundary: impl Fn(usize) -> bool,
) -> Option<i32> {
    const BASE_MATCH: i32 = 10;
    const START_BONUS: i32 = 40;
    const BOUNDARY_BONUS: i32 = 35;
    const CONSECUTIVE_BONUS: i32 = 25;
    const GAP_PENALTY: i32 = 1;
    const EXACT_BONUS: i32 = 200;
    const PREFIX_BONUS: i32 = 120;
    const BOUNDARY_SUBSTRING_BONUS: i32 = 70;
    const MIDWORD_SUBSTRING_BONUS: i32 = 25;
    const MAX_LEADING_PENALTY: i32 = 15;

    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > haystack.len() {
        return None;
    }

    let n = haystack.len();
    let mut prev: Vec<Option<i32>> = vec![None; n];
    let mut cur: Vec<Option<i32>> = vec![None; n];

    let mut matched_first = false;
    for (j, &ch) in haystack.iter().enumerate() {
        if ch == needle[0] {
            let bonus = if j == 0 {
                START_BONUS
            } else if is_boundary(j) {
                BOUNDARY_BONUS
            } else {
                0
            };
            let leading_penalty = (j as i32).min(MAX_LEADING_PENALTY);
            prev[j] = Some(BASE_MATCH + bonus - leading_penalty);
            matched_first = true;
        }
    }
    if !matched_first {
        return None;
    }

    for &needle_ch in &needle[1..] {
        cur.fill(None);
        let mut best_prior: Option<i32> = None;
        let mut matched_any = false;

        for (j, &hay_ch) in haystack.iter().enumerate() {
            if let Some(score) = best_prior {
                best_prior = Some(score - GAP_PENALTY);
            }
            if j >= 2
                && let Some(prior_score) = prev[j - 2]
            {
                let candidate = prior_score - GAP_PENALTY;
                best_prior = Some(match best_prior {
                    Some(existing) => existing.max(candidate),
                    None => candidate,
                });
            }

            if hay_ch == needle_ch {
                let consecutive = if j > 0 {
                    prev[j - 1].map(|score| score + BASE_MATCH + CONSECUTIVE_BONUS)
                } else {
                    None
                };
                let non_consecutive = best_prior.map(|score| {
                    let bonus = if is_boundary(j) { BOUNDARY_BONUS } else { 0 };
                    score + BASE_MATCH + bonus
                });
                let best = match (consecutive, non_consecutive) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                if best.is_some() {
                    cur[j] = best;
                    matched_any = true;
                }
            }
        }

        if !matched_any {
            return None;
        }
        std::mem::swap(&mut prev, &mut cur);
    }

    let mut score = prev.into_iter().flatten().max()?;

    if haystack == needle {
        score += EXACT_BONUS;
    }
    if haystack.starts_with(needle) {
        score += PREFIX_BONUS;
    }
    if let Some(pos) = find_subslice(haystack, needle) {
        if is_boundary(pos) {
            score += BOUNDARY_SUBSTRING_BONUS + BOUNDARY_BONUS;
        } else {
            score += MIDWORD_SUBSTRING_BONUS;
        }
    }

    Some(score)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_matches_title_case_insensitive() {
        let ctx = PaletteContext {
            has_tabs: true,
            has_active_tab: true,
            focused_remote_connected: false,
            can_transfer_between_panes: false,
            local_remote_transfer_ready: false,
            can_compare_selected_files: false,
        };
        let hits = filter_palette_commands("new ta", &ctx);
        assert!(hits.iter().any(|c| c.id == "NewTab"));
    }

    #[test]
    fn filter_hides_when_predicate_fails() {
        let ctx = PaletteContext {
            has_tabs: false,
            has_active_tab: false,
            focused_remote_connected: false,
            can_transfer_between_panes: false,
            local_remote_transfer_ready: false,
            can_compare_selected_files: false,
        };
        let hits = filter_palette_commands("download", &ctx);
        assert!(!hits.iter().any(|c| c.id == "DownloadSelection"));
        let edited_hits = filter_palette_commands("edited", &ctx);
        assert!(!edited_hits.iter().any(|c| c.id == "UploadEditedFile"));
        let compare_hits = filter_palette_commands("compare", &ctx);
        assert!(!compare_hits.iter().any(|c| c.id == "CompareSelectedFiles"));
    }

    #[test]
    fn empty_query_returns_only_when_matching() {
        let ctx = PaletteContext {
            has_tabs: true,
            has_active_tab: false,
            focused_remote_connected: false,
            can_transfer_between_panes: false,
            local_remote_transfer_ready: false,
            can_compare_selected_files: false,
        };
        let hits = filter_palette_commands("", &ctx);
        assert!(hits.iter().any(|c| c.id == "NewTab"));
        assert!(hits.iter().any(|c| c.id == "CloseTab"));
        assert!(!hits.iter().any(|c| c.id == "RefreshPane"));
        assert!(!hits.iter().any(|c| c.id == "DownloadSelection"));
        assert!(!hits.iter().any(|c| c.id == "TransferSelection"));
        assert!(!hits.iter().any(|c| c.id == "CompareSelectedFiles"));
    }

    #[test]
    fn local_pair_exposes_transfer_selection_without_upload_or_download() {
        let ctx = PaletteContext {
            has_tabs: true,
            has_active_tab: true,
            focused_remote_connected: false,
            can_transfer_between_panes: true,
            local_remote_transfer_ready: false,
            can_compare_selected_files: true,
        };
        let hits = filter_palette_commands("", &ctx);
        assert!(hits.iter().any(|c| c.id == "TransferSelection"));
        assert!(hits.iter().any(|c| c.id == "CompareSelectedFiles"));
        assert!(!hits.iter().any(|c| c.id == "UploadSelection"));
        assert!(!hits.iter().any(|c| c.id == "DownloadSelection"));
    }

    #[test]
    fn filter_matches_keywords() {
        let ctx = PaletteContext {
            has_tabs: true,
            has_active_tab: true,
            focused_remote_connected: true,
            can_transfer_between_panes: true,
            local_remote_transfer_ready: true,
            can_compare_selected_files: true,
        };
        let hits = filter_palette_commands("mkdir", &ctx);
        assert!(hits.iter().any(|c| c.id == "NewFolder"));
        let diff_hits = filter_palette_commands("diff", &ctx);
        assert!(diff_hits.iter().any(|c| c.id == "CompareSelectedFiles"));
        let profile_hits = filter_palette_commands("credentials", &ctx);
        assert!(profile_hits.iter().any(|c| c.id == "OpenProfiles"));
    }

    #[test]
    fn registry_includes_required_mvp_ids() {
        let by_id: std::collections::HashMap<&str, &PaletteCommand> = all_palette_commands()
            .iter()
            .map(|command| (command.id, command))
            .collect();
        let required = [
            ("NewTab", Some("⌘T")),
            ("CloseTab", Some("⌘W")),
            ("MoveTabToOppositePane", None),
            ("SwapActiveTabs", None),
            ("RefreshPane", Some("⌘R")),
            ("FocusLeftPane", Some("⌘1")),
            ("FocusRightPane", Some("⌘2")),
            ("OpenSelectedEntry", Some("↩")),
            ("QuickLookSelection", Some("⌘Y")),
            ("TransferSelection", None),
            ("UploadSelection", Some("⌘U")),
            ("UploadEditedFile", Some("⌘⇧U")),
            ("DownloadSelection", Some("⌘D")),
            ("CompareSelectedFiles", Some("⌘⇧D")),
            ("ShowTransferDrawer", Some("⌘J")),
            ("OpenSettings", Some("⌘,")),
            ("OpenProfiles", None),
            ("ShowAbout", None),
            ("DeleteSelection", Some("⌘⌫")),
            ("RenameEntry", Some("F2")),
            ("NewFolder", Some("⌘⇧N")),
            ("ChangePermissions", Some("⌘⇧I")),
            ("FilterPane", Some("⌘F")),
            ("SearchDirectory", Some("⌘⇧F")),
            ("GoToPath", Some("⌘⇧G")),
            ("NavigateBack", Some("⌘[")),
            ("NavigateForward", Some("⌘]")),
            ("ParentDirectory", Some("⌘↑")),
            ("ToggleHiddenFiles", Some("⌘⇧.")),
            ("CopyPath", Some("⌘⇧C")),
            ("ShowInFinder", None),
            ("ReconnectTab", Some("⌘⇧R")),
            ("OpenLogFolder", None),
            ("OpenCommandPalette", Some("⌘⇧P")),
            ("SortByNameAscending", None),
            ("SortByNameDescending", None),
            ("SortBySizeAscending", None),
            ("SortBySizeDescending", None),
            ("SortByDateModifiedAscending", None),
            ("SortByDateModifiedDescending", None),
        ];
        for (id, keybinding) in required {
            let command = by_id.get(id).unwrap_or_else(|| panic!("missing id: {id}"));
            assert_eq!(command.keybinding, keybinding, "keybinding for {id}");
        }
    }

    #[test]
    fn every_row_dispatches_its_registered_action() {
        for command in all_palette_commands() {
            assert_eq!(
                (command.action)().name(),
                format!("macsftp::{}", command.id),
                "row {} must run its own action",
                command.id
            );
        }
    }

    #[test]
    fn labeled_shortcut_matches_registry_for_toolbar_tooltips() {
        // Path-bar / status-bar tooltips (Task 5 discoverability) must show the
        // same chords as palette rows. Keep this table in sync with render.rs.
        let cases = [
            ("New Tab", "NewTab", "New Tab (⌘T)"),
            ("Refresh", "RefreshPane", "Refresh (⌘R)"),
            ("Up One Level", "ParentDirectory", "Up One Level (⌘↑)"),
            ("Back", "NavigateBack", "Back (⌘[)"),
            ("Forward", "NavigateForward", "Forward (⌘])"),
            ("New Folder", "NewFolder", "New Folder (⌘⇧N)"),
            ("Delete", "DeleteSelection", "Delete (⌘⌫)"),
            (
                "Show Transfers",
                "ShowTransferDrawer",
                "Show Transfers (⌘J)",
            ),
            (
                "Show Hidden Files",
                "ToggleHiddenFiles",
                "Show Hidden Files (⌘⇧.)",
            ),
            (
                "Hide Hidden Files",
                "ToggleHiddenFiles",
                "Hide Hidden Files (⌘⇧.)",
            ),
            ("Upload", "UploadSelection", "Upload (⌘U)"),
            ("Download", "DownloadSelection", "Download (⌘D)"),
            ("Copy Path", "CopyPath", "Copy Path (⌘⇧C)"),
            ("Reconnect", "ReconnectTab", "Reconnect (⌘⇧R)"),
        ];
        for (label, id, expected) in cases {
            assert_eq!(labeled_shortcut(label, id), expected, "tooltip for {id}");
            assert!(keybinding_for(id).is_some(), "key present for {id}");
        }
    }

    #[test]
    fn labeled_shortcut_falls_back_without_key() {
        assert_eq!(
            labeled_shortcut("About macSFTP", "ShowAbout"),
            "About macSFTP"
        );
        assert_eq!(labeled_shortcut("Unknown", "NotACommand"), "Unknown");
    }

    fn full_context() -> PaletteContext {
        PaletteContext {
            has_tabs: true,
            has_active_tab: true,
            focused_remote_connected: true,
            can_transfer_between_panes: true,
            local_remote_transfer_ready: true,
            can_compare_selected_files: true,
        }
    }

    #[test]
    fn empty_and_whitespace_queries_preserve_registration_order() {
        let ctx = full_context();
        let expected: Vec<&str> = all_palette_commands().iter().map(|c| c.id).collect();
        let empty_ids: Vec<&str> = filter_palette_commands("", &ctx)
            .into_iter()
            .map(|c| c.id)
            .collect();
        let ws_ids: Vec<&str> = filter_palette_commands("   \t  ", &ctx)
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(empty_ids, expected);
        assert_eq!(ws_ids, expected);
    }

    #[test]
    fn fuzzy_matches_acronyms_and_subsequences() {
        let ctx = full_context();
        let cmp_hits = filter_palette_commands("cmp", &ctx);
        assert_eq!(
            cmp_hits.first().map(|c| c.id),
            Some("CompareSelectedFiles"),
            "cmp should rank Compare Selected Files first, got {:?}",
            cmp_hits.iter().map(|c| c.id).collect::<Vec<_>>()
        );

        let qkl_hits = filter_palette_commands("qkl", &ctx);
        assert_eq!(
            qkl_hits.first().map(|c| c.id),
            Some("QuickLookSelection"),
            "qkl should rank Quick Look first, got {:?}",
            qkl_hits.iter().map(|c| c.id).collect::<Vec<_>>()
        );

        let sat_hits = filter_palette_commands("sat", &ctx);
        assert_eq!(
            sat_hits.first().map(|c| c.id),
            Some("SwapActiveTabs"),
            "sat should rank Swap Active Tabs first as an exact acronym, got {:?}",
            sat_hits.iter().map(|c| c.id).collect::<Vec<_>>()
        );

        let st_ids: Vec<&str> = filter_palette_commands("st", &ctx)
            .into_iter()
            .map(|c| c.id)
            .collect();
        let rank_of = |id: &str| {
            st_ids
                .iter()
                .position(|candidate| *candidate == id)
                .unwrap_or_else(|| panic!("expected {id} in results for 'st': {st_ids:?}"))
        };
        assert!(
            rank_of("SwapActiveTabs") < rank_of("SortBySizeDescending"),
            "title acronym SwapActiveTabs should outrank mid-word substring 'Largest': {st_ids:?}"
        );
        assert!(
            rank_of("SwapActiveTabs") < rank_of("OpenSettings"),
            "title acronym SwapActiveTabs should outrank non-boundary 'Settings': {st_ids:?}"
        );
        assert!(
            rank_of("SwapActiveTabs") < rank_of("RefreshPane"),
            "title acronym SwapActiveTabs should outrank keyword mid-word 'list': {st_ids:?}"
        );
        assert!(
            st_ids.contains(&"CancelAllTransfers"),
            "keyword prefix 'stop' should match 'st': {st_ids:?}"
        );
    }

    #[test]
    fn prefix_and_substring_outrank_scattered_subsequence() {
        let ctx = full_context();
        let open_hits = filter_palette_commands("open", &ctx);
        assert_eq!(
            open_hits.first().map(|c| c.id),
            Some("OpenSelectedEntry"),
            "exact title match 'Open' must rank above longer titles and keywords"
        );

        let rename_hits = filter_palette_commands("ren", &ctx);
        assert_eq!(rename_hits.first().map(|c| c.id), Some("RenameEntry"));

        let diff_hits = filter_palette_commands("diff", &ctx);
        assert_eq!(
            diff_hits.first().map(|c| c.id),
            Some("CompareSelectedFiles")
        );
    }

    #[test]
    fn non_matching_query_returns_empty() {
        let ctx = full_context();
        assert!(filter_palette_commands("zzzzqqq", &ctx).is_empty());
        assert!(filter_palette_commands("cmpz", &ctx).is_empty());
    }

    #[test]
    fn unicode_query_handles_case_folding_without_panicking() {
        let ctx = full_context();
        // Ensure non-ASCII queries take the Unicode path safely.
        assert!(filter_palette_commands("café", &ctx).is_empty());
        let arrow_hits = filter_palette_commands("A→Z", &ctx);
        assert!(arrow_hits.iter().any(|c| c.id == "SortByNameAscending"));
    }
}
