use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use macsftp_core::{
    AppState, AuthCredential, BeginEdit, ConflictChoice, ConflictPolicy, ConflictRequestId,
    ConnectionKey, ConnectionPoolIdentity, ConnectionSettings, DisconnectReason, DispatchRollback,
    EditCheckId, EditCheckOutcome, EditCheckResult, EditEffect, EditNotice, EditPhase,
    EditTransferFinished, ErrorCode, FileKind, FileSort, FileSortField, HostKeyPrompt, IdMatcher,
    KeyboardInteractivePrompt, KeyboardInteractiveRequestId, LocalEntry, LocalFileFacts, LocalPath,
    MetadataPolicy, ModalRequest, PaneNavHistory, PaneSlot, PaneTabState, PendingEdit, ProfileId,
    RemoteEditLifecycle, RemoteEventScope, RemotePath, RemoteScoped, RemoteSnapshot,
    ResolvedConnectionRoute, SessionId, SortDirection, TabConnected, TabId, Timestamp,
    TransferConflictPrompt, TransferDirection, TransferEndpoint, TransferEvent, TransferFailure,
    TransferId, TransferJob, TransferPlan, TransferPlanId, TransferPlanProgress,
    TransferPlanSnapshot, TransferPlanState, TransferProgress, TransferSnapshot, TransferState,
    TransferStore, TrustRequestId, UploadRequest, UserFacingError, WindowEvent,
    conflict_remote_path, is_bidi_or_control, sort_entries,
};
use proptest::prelude::*;

fn sample_error(retryable: bool) -> UserFacingError {
    UserFacingError::new(ErrorCode::Unknown, "Error", "Detail").with_retryable(retryable)
}

fn sample_job(id: u64, state: TransferState) -> TransferJob {
    TransferJob {
        id: TransferId(id),
        direction: TransferDirection::Upload,
        source: TransferEndpoint::Local(LocalPath::new(format!("/tmp/src-{id}"))),
        destination: TransferEndpoint::Remote(RemotePath::new(format!("/srv/dst-{id}"))),
        state,
        metadata_policy: MetadataPolicy::default(),
        conflict_policy: ConflictPolicy::Ask,
        warnings: Vec::new(),
        created_at: Timestamp::from_secs_since_epoch(1000 + id),
    }
}

fn sample_plan(plan_id: u64, root_job_id: u64) -> TransferPlanSnapshot {
    TransferPlanSnapshot {
        plan: TransferPlan {
            id: TransferPlanId(plan_id),
            root_job_id: TransferId(root_job_id),
            remote_connection_key: None,
            source_root: TransferEndpoint::Local(LocalPath::new(format!("/tmp/plan-{plan_id}"))),
            destination_root: TransferEndpoint::Remote(RemotePath::new(format!(
                "/srv/plan-{plan_id}"
            ))),
            state: TransferPlanState::Planning,
            planned_count: 0,
            total_bytes: Some(0),
            child_jobs: Vec::new(),
            conflict_policy: ConflictPolicy::Ask,
        },
        root_job: sample_job(root_job_id, TransferState::Planning),
    }
}

fn sample_connection_key(id: u64) -> ConnectionKey {
    ConnectionKey {
        host: format!("host-{id}.example.com"),
        port: 22,
        username: "alice".to_string(),
        identity: ConnectionPoolIdentity::Ephemeral(SessionId(id)),
    }
}

fn arb_segment() -> impl Strategy<Value = String> {
    prop::string::string_regex("[a-zA-Z0-9._-]{1,12}").expect("valid regex")
}

fn arb_clean_segment() -> impl Strategy<Value = String> {
    arb_segment().prop_filter("exclude dot segments", |s| s != "." && s != "..")
}

fn arb_abs_remote_path() -> impl Strategy<Value = String> {
    prop::collection::vec(arb_clean_segment(), 0..6).prop_map(|parts| {
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    })
}

fn arb_file_kind() -> impl Strategy<Value = FileKind> {
    prop_oneof![
        Just(FileKind::File),
        Just(FileKind::Directory),
        Just(FileKind::Symlink),
        Just(FileKind::Other),
        Just(FileKind::Unknown),
    ]
}

fn arb_sort() -> impl Strategy<Value = FileSort> {
    (
        prop_oneof![
            Just(FileSortField::Name),
            Just(FileSortField::Kind),
            Just(FileSortField::Size),
            Just(FileSortField::ModifiedAt),
        ],
        prop_oneof![
            Just(SortDirection::Ascending),
            Just(SortDirection::Descending)
        ],
        any::<bool>(),
    )
        .prop_map(|(field, direction, directories_first)| FileSort {
            field,
            direction,
            directories_first,
        })
}

fn arb_unicode_name() -> impl Strategy<Value = String> {
    prop_oneof![
        prop::string::string_regex("[a-zA-Z0-9._ -]{0,16}").expect("valid regex"),
        prop::collection::vec(
            prop_oneof![
                Just('a'),
                Just('A'),
                Just('z'),
                Just('Z'),
                Just('İ'),
                Just('i'),
                Just('I'),
                Just('ß'),
                Just('Σ'),
                Just('σ'),
                Just('ς'),
                Just('中'),
                Just('文'),
                Just('.'),
                Just('_'),
            ],
            0..10,
        )
        .prop_map(|chars| chars.into_iter().collect::<String>()),
    ]
}

fn arb_local_entry() -> impl Strategy<Value = LocalEntry> {
    (
        arb_unicode_name(),
        arb_file_kind(),
        prop::option::of(0u64..10_000),
        prop::option::of(0u64..2_000_000_000),
        any::<bool>(),
    )
        .prop_map(|(name, kind, size, secs, is_hidden)| LocalEntry {
            path: LocalPath::new(format!("/dir/{name}")),
            name,
            kind,
            size,
            permissions: None,
            modified_at: secs.map(Timestamp::from_secs_since_epoch),
            link_target: None,
            is_hidden,
        })
}

// ============================================================================
// 1. Path & Unicode Security Invariants
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn inv_resolve_link_target_always_returns_normalized_absolute_path(
        base in arb_abs_remote_path(),
        target_parts in prop::collection::vec(
            prop_oneof![arb_segment(), Just(".".to_string()), Just("..".to_string()), Just(String::new())],
            0..8
        ),
        absolute_target in any::<bool>(),
    ) {
        let target = if absolute_target {
            format!("/{}", target_parts.join("/"))
        } else {
            target_parts.join("/")
        };
        let resolved = RemotePath::new(base).resolve_link_target(&target);
        let s = resolved.as_str();
        prop_assert!(s.starts_with('/'), "resolved path must be absolute: {s:?}");
        prop_assert!(!s.contains("//"), "resolved path must not contain //: {s:?}");
        if s != "/" {
            prop_assert!(!s.ends_with('/'), "non-root resolved path must not end with /: {s:?}");
        }
        for comp in s.split('/').skip(1) {
            prop_assert!(comp != "." && comp != "..", "resolved path must not contain dot segments: {s:?}");
        }
    }

    #[test]
    fn inv_clean_join_then_parent_roundtrips(
        parent in arb_abs_remote_path(),
        name in arb_clean_segment(),
    ) {
        let joined = RemotePath::new(parent.clone()).join(&name);
        prop_assert_eq!(joined.parent(), Some(RemotePath::new(parent)));
    }

    #[test]
    fn inv_parent_of_any_absolute_path_has_no_trailing_slash(
        parts in prop::collection::vec(
            prop_oneof![arb_clean_segment(), Just(String::new())],
            1..6
        ),
    ) {
        let raw = format!("/{}", parts.join("/"));
        if let Some(parent) = RemotePath::new(raw.clone()).parent() {
            let p = parent.as_str();
            if p != "/" {
                prop_assert!(
                    !p.ends_with('/'),
                    "parent({raw:?}) leaked trailing slash: {p:?}"
                );
            }
        }
    }

    #[test]
    fn inv_join_empty_or_slashes_does_not_add_trailing_slash(
        parent in arb_abs_remote_path(),
        slashes in prop::string::string_regex("/{0,4}").expect("valid regex"),
    ) {
        let joined = RemotePath::new(parent.clone()).join(&slashes);
        let s = joined.as_str();
        if s != "/" {
            prop_assert!(
                !s.ends_with('/'),
                "RemotePath::new({parent:?}).join({slashes:?}) produced trailing slash {s:?}"
            );
        }
    }

    #[test]
    fn inv_is_bidi_or_control_rejects_all_trojan_source_and_controls(cp in 0u32..=0x10FFFF) {
        if let Some(ch) = char::from_u32(cp) {
            let expected = ch.is_control()
                || matches!(
                    ch,
                    '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
                );
            prop_assert_eq!(is_bidi_or_control(ch), expected);
        }
    }
}

// ============================================================================
// 2. Timestamp & RemoteSnapshot Invariants
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn inv_timestamp_serde_roundtrip_whole_seconds(secs in 0u64..4_102_444_800u64) {
        let ts = Timestamp::from_secs_since_epoch(secs);
        let json = serde_json::to_string(&ts).expect("serialize timestamp");
        let back: Timestamp = serde_json::from_str(&json).expect("deserialize timestamp");
        prop_assert_eq!(back, ts);
    }

    #[test]
    fn inv_timestamp_deserialize_never_panics_for_any_i64(secs in any::<i64>()) {
        let json = secs.to_string();
        let parsed: Result<Timestamp, _> = serde_json::from_str(&json);
        prop_assert!(parsed.is_ok(), "deserializing {secs} failed: {parsed:?}");
    }

    #[test]
    fn inv_timestamp_from_secs_never_panics(secs in any::<u64>()) {
        let _ = Timestamp::from_secs_since_epoch(secs);
    }

    #[test]
    fn inv_remote_snapshot_agrees_is_equivalence_relation(
        size_a in prop::option::of(0u64..100),
        size_b in prop::option::of(0u64..100),
        size_c in prop::option::of(0u64..100),
        sec_a in prop::option::of(0u64..10),
        nsec_a in 0u32..1_000_000_000,
        sec_b in prop::option::of(0u64..10),
        nsec_b in 0u32..1_000_000_000,
        sec_c in prop::option::of(0u64..10),
        nsec_c in 0u32..1_000_000_000,
    ) {
        let make = |size, sec: Option<u64>, nsec| RemoteSnapshot {
            size,
            modified_at: sec.map(|s| Timestamp::from_system_time(UNIX_EPOCH + Duration::new(s, nsec))),
        };
        let a = make(size_a, sec_a, nsec_a);
        let b = make(size_b, sec_b, nsec_b);
        let c = make(size_c, sec_c, nsec_c);

        // Reflexive
        prop_assert!(a.agrees_at_second_granularity(a));
        // Symmetric
        prop_assert_eq!(a.agrees_at_second_granularity(b), b.agrees_at_second_granularity(a));
        // Transitive
        if a.agrees_at_second_granularity(b) && b.agrees_at_second_granularity(c) {
            prop_assert!(a.agrees_at_second_granularity(c));
        }
        // Idempotent truncation
        prop_assert_eq!(a.truncated_to_secs().truncated_to_secs(), a.truncated_to_secs());
    }
}

// ============================================================================
// 3. FileSort Total-Order & Idempotence Invariants
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn inv_sort_entries_is_total_order_idempotent_and_respects_directories_first(
        mut entries in prop::collection::vec(arb_local_entry(), 0..40),
        sort in arb_sort(),
    ) {
        // Assign unique paths so tie-break is strictly unique
        for (idx, entry) in entries.iter_mut().enumerate() {
            entry.path = LocalPath::new(format!("/dir/{idx}/{}", entry.name));
        }
        let original_paths: BTreeSet<String> =
            entries.iter().map(|e| e.path.as_str().to_string()).collect();

        sort_entries(&mut entries, &sort);

        // Multiset preserved
        let sorted_paths: BTreeSet<String> =
            entries.iter().map(|e| e.path.as_str().to_string()).collect();
        prop_assert_eq!(sorted_paths, original_paths);

        // Idempotent
        let after_first = entries.clone();
        sort_entries(&mut entries, &sort);
        prop_assert_eq!(&entries, &after_first);

        // Reversed input yields identical deterministic result
        let mut reversed = after_first.clone();
        reversed.reverse();
        sort_entries(&mut reversed, &sort);
        prop_assert_eq!(&reversed, &after_first);

        // Directories-first invariant
        if sort.directories_first {
            let mut seen_non_dir = false;
            for entry in &entries {
                if entry.kind == FileKind::Directory {
                    prop_assert!(!seen_non_dir, "directory appeared after non-directory");
                } else {
                    seen_non_dir = true;
                }
            }
        }

        // Exact equivalence against unoptimized Unicode char-iterator reference comparator
        let mut reference = after_first.clone();
        reference.reverse();
        reference.sort_by(|a, b| {
            use std::cmp::Ordering;
            if sort.directories_first {
                match (a.kind == FileKind::Directory, b.kind == FileKind::Directory) {
                    (true, false) => return Ordering::Less,
                    (false, true) => return Ordering::Greater,
                    _ => {}
                }
            }
            let cmp_name = |x: &str, y: &str| {
                x.chars()
                    .flat_map(char::to_lowercase)
                    .cmp(y.chars().flat_map(char::to_lowercase))
                    .then_with(|| x.cmp(y))
            };
            let kind_rank = |k: FileKind| match k {
                FileKind::Directory => 0u8,
                FileKind::File => 1,
                FileKind::Symlink => 2,
                FileKind::Other => 3,
                FileKind::Unknown => 4,
            };
            let field_ord = match sort.field {
                FileSortField::Name => cmp_name(&a.name, &b.name),
                FileSortField::Kind => kind_rank(a.kind)
                    .cmp(&kind_rank(b.kind))
                    .then_with(|| cmp_name(&a.name, &b.name)),
                FileSortField::Size => a
                    .size
                    .cmp(&b.size)
                    .then_with(|| cmp_name(&a.name, &b.name)),
                FileSortField::ModifiedAt => a
                    .modified_at
                    .map(|t| t.0)
                    .cmp(&b.modified_at.map(|t| t.0))
                    .then_with(|| cmp_name(&a.name, &b.name)),
            };
            let directed = match sort.direction {
                SortDirection::Ascending => field_ord,
                SortDirection::Descending => field_ord.reverse(),
            };
            directed.then_with(|| a.path.as_str().cmp(b.path.as_str()))
        });
        prop_assert_eq!(&after_first, &reference);
    }
}

// ============================================================================
// 4. PaneNavHistory State-Machine Invariants
// ============================================================================

#[derive(Debug, Clone)]
enum NavAction {
    Push(Option<String>, String),
    Back(String),
    Forward(String),
}

fn arb_nav_action() -> impl Strategy<Value = NavAction> {
    let path = prop_oneof![
        Just("/".to_string()),
        Just("/a".to_string()),
        Just("/b".to_string()),
        Just("/c".to_string()),
        Just("/d".to_string()),
    ];
    prop_oneof![
        (prop::option::of(path.clone()), path.clone()).prop_map(|(f, t)| NavAction::Push(f, t)),
        path.clone().prop_map(NavAction::Back),
        path.prop_map(NavAction::Forward),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn inv_pane_nav_history_bounded_and_reversible(
        actions in prop::collection::vec(arb_nav_action(), 0..120),
    ) {
        let mut history = PaneNavHistory::default();
        for action in actions {
            match action {
                NavAction::Push(from, to) => {
                    let before = history.clone();
                    history.push_navigating_from(from.as_deref(), &to);
                    if from.is_none() || from.as_deref() == Some(to.as_str()) {
                        prop_assert_eq!(&history, &before);
                    } else {
                        prop_assert!(history.forward.is_empty());
                        prop_assert_eq!(history.back.last().map(String::as_str), from.as_deref());
                    }
                }
                NavAction::Back(current) => {
                    let snapshot = history.clone();
                    if let Some(target) = history.go_back(&current) {
                        // Round-trip via go_forward restores exact state
                        let back = history.go_forward(&target);
                        prop_assert_eq!(back.as_deref(), Some(current.as_str()));
                        prop_assert_eq!(&history, &snapshot);
                        // Re-apply go_back to continue sequence
                        let _ = history.go_back(&current);
                    }
                }
                NavAction::Forward(current) => {
                    let snapshot = history.clone();
                    if let Some(target) = history.go_forward(&current) {
                        let fwd = history.go_back(&target);
                        prop_assert_eq!(fwd.as_deref(), Some(current.as_str()));
                        prop_assert_eq!(&history, &snapshot);
                        let _ = history.go_forward(&current);
                    }
                }
            }
            prop_assert!(
                history.back.len() + history.forward.len() <= PaneNavHistory::MAX,
                "total history depth {} exceeded MAX {}",
                history.back.len() + history.forward.len(),
                PaneNavHistory::MAX
            );
            prop_assert_eq!(history.can_back(), !history.back.is_empty());
            prop_assert_eq!(history.can_forward(), !history.forward.is_empty());
        }
    }
}

// ============================================================================
// 5. Dual-Pane TabStore, Stale Event Guard & Modal Expiry Invariants
// ============================================================================

#[derive(Debug, Clone)]
enum TabAction {
    OpenNew(PaneSlot, bool),
    Activate(u64),
    Close(u64),
    MoveToOpposite(u64),
    SwapActive,
    SwitchToLocal(u64),
    SwitchToEmpty(u64),
    BeginConnect(u64),
    AwaitHostKey(u64),
    CompleteConnect(u64),
    BeginReconnect(u64),
    Disconnect(u64),
    Fail(u64),
    AddHostKeyModal(u64),
    AddKbiModal(u64),
    AddConflictModal,
    DrainExpiredModals,
}

fn arb_slot() -> impl Strategy<Value = PaneSlot> {
    prop_oneof![Just(PaneSlot::Left), Just(PaneSlot::Right)]
}

fn arb_tab_action() -> impl Strategy<Value = TabAction> {
    prop_oneof![
        (arb_slot(), any::<bool>()).prop_map(|(s, is_remote)| TabAction::OpenNew(s, is_remote)),
        (1u64..=10).prop_map(TabAction::Activate),
        (1u64..=10).prop_map(TabAction::Close),
        (1u64..=10).prop_map(TabAction::MoveToOpposite),
        Just(TabAction::SwapActive),
        (1u64..=10).prop_map(TabAction::SwitchToLocal),
        (1u64..=10).prop_map(TabAction::SwitchToEmpty),
        (1u64..=10).prop_map(TabAction::BeginConnect),
        (1u64..=10).prop_map(TabAction::AwaitHostKey),
        (1u64..=10).prop_map(TabAction::CompleteConnect),
        (1u64..=10).prop_map(TabAction::BeginReconnect),
        (1u64..=10).prop_map(TabAction::Disconnect),
        (1u64..=10).prop_map(TabAction::Fail),
        (1u64..=10).prop_map(TabAction::AddHostKeyModal),
        (1u64..=10).prop_map(TabAction::AddKbiModal),
        Just(TabAction::AddConflictModal),
        Just(TabAction::DrainExpiredModals),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn inv_app_state_tab_store_stale_guard_and_modal_expiry(
        actions in prop::collection::vec(arb_tab_action(), 1..100),
    ) {
        let mut app = AppState::new();
        app.left.open_tab(PaneTabState::new_local(
            TabId(1),
            "Local",
            Some(LocalPath::new("/tmp")),
            false,
        ));
        app.right.open_tab(PaneTabState::new_empty(TabId(2)));
        let mut next_tab_id = 3u64;
        let mut next_session_id = 1u64;
        let mut next_req_id = 1u64;
        let mut retired_scopes: Vec<RemoteEventScope> = Vec::new();
        let mut active_sessions: std::collections::HashMap<TabId, (SessionId, u64)> =
            std::collections::HashMap::new();

        for action in actions {
            match action {
                TabAction::OpenNew(slot, is_remote) => {
                    let id = TabId(next_tab_id);
                    next_tab_id += 1;
                    let tab = if is_remote {
                        PaneTabState::new_remote(id, format!("Tab {}", id.0), false)
                    } else {
                        PaneTabState::new_empty(id)
                    };
                    app.pane_mut(slot).open_tab(tab);
                }
                TabAction::Activate(raw) => {
                    let id = TabId(raw);
                    if let Some(slot) = app.locate_tab_slot(id) {
                        let ok = app.pane_mut(slot).activate_tab(id);
                        prop_assert!(ok);
                        prop_assert_eq!(app.pane(slot).active_tab_id(), Some(id));
                        prop_assert_eq!(app.pane(slot).recent_tabs().first().copied(), Some(id));
                    }
                }
                TabAction::Close(raw) => {
                    let id = TabId(raw);
                    let fallback = TabId(next_tab_id);
                    next_tab_id += 1;
                    let removed = app.close_tab(id, fallback);
                    if removed.is_some() {
                        if let Some((sid, epoch)) = active_sessions.remove(&id) {
                            retired_scopes.push(RemoteEventScope::new(id, sid, epoch));
                        }
                        prop_assert!(app.find_tab(id).is_none());
                    }
                }
                TabAction::MoveToOpposite(raw) => {
                    let id = TabId(raw);
                    if let Some(source_slot) = app.locate_tab_slot(id) {
                        let target_slot = source_slot.opposite();
                        let fallback = TabId(next_tab_id);
                        next_tab_id += 1;
                        let moved = app.move_tab_to_slot(id, target_slot, fallback);
                        if moved {
                            prop_assert_eq!(app.locate_tab_slot(id), Some(target_slot));
                            prop_assert_eq!(app.pane(target_slot).active_tab_id(), Some(id));
                        }
                    }
                }
                TabAction::SwapActive => {
                    let prev_left = app.left.active_tab_id();
                    let prev_right = app.right.active_tab_id();
                    if app.swap_active_tabs() {
                        prop_assert_eq!(app.left.active_tab_id(), prev_right);
                        prop_assert_eq!(app.right.active_tab_id(), prev_left);
                    }
                }
                TabAction::SwitchToLocal(raw) => {
                    let id = TabId(raw);
                    if let Some(tab) = app.find_tab_mut(id) {
                        if let Some((old_sid, old_epoch)) = active_sessions.remove(&id) {
                            retired_scopes.push(RemoteEventScope::new(id, old_sid, old_epoch));
                        }
                        tab.switch_to_local("Local", Some(LocalPath::new("/tmp")), false);
                    }
                }
                TabAction::SwitchToEmpty(raw) => {
                    let id = TabId(raw);
                    if let Some(tab) = app.find_tab_mut(id) {
                        if let Some((old_sid, old_epoch)) = active_sessions.remove(&id) {
                            retired_scopes.push(RemoteEventScope::new(id, old_sid, old_epoch));
                        }
                        tab.switch_to_empty();
                    }
                }
                TabAction::BeginConnect(raw) => {
                    let id = TabId(raw);
                    if let Some(tab) = app.find_tab_mut(id) {
                        if let Some((old_sid, old_epoch)) = active_sessions.remove(&id) {
                            retired_scopes.push(RemoteEventScope::new(id, old_sid, old_epoch));
                        }
                        let sid = SessionId(next_session_id);
                        next_session_id += 1;
                        tab.begin_connect(sid);
                        active_sessions.insert(id, (sid, tab.session_epoch));
                    }
                }
                TabAction::AwaitHostKey(raw) => {
                    let id = TabId(raw);
                    if let Some(&(sid, _)) = active_sessions.get(&id)
                        && let Some(tab) = app.find_tab_mut(id)
                    {
                        let req = TrustRequestId(next_req_id);
                        next_req_id += 1;
                        tab.await_host_key(sid, req);
                    }
                }
                TabAction::CompleteConnect(raw) => {
                    let id = TabId(raw);
                    if let Some(&(sid, _)) = active_sessions.get(&id)
                        && let Some(tab) = app.find_tab_mut(id)
                    {
                        tab.complete_connect(sid, Timestamp::from_secs_since_epoch(100));
                    }
                }
                TabAction::BeginReconnect(raw) => {
                    let id = TabId(raw);
                    if let Some(tab) = app.find_tab_mut(id)
                        && tab.remote().is_some()
                    {
                        if let Some((old_sid, old_epoch)) = active_sessions.remove(&id) {
                            retired_scopes.push(RemoteEventScope::new(id, old_sid, old_epoch));
                        }
                        let sid = SessionId(next_session_id);
                        next_session_id += 1;
                        tab.begin_reconnect(sid);
                        active_sessions.insert(id, (sid, tab.session_epoch));
                    }
                }
                TabAction::Disconnect(raw) => {
                    let id = TabId(raw);
                    if let Some(tab) = app.find_tab_mut(id)
                        && tab.remote().is_some()
                    {
                        if let Some((old_sid, old_epoch)) = active_sessions.remove(&id) {
                            retired_scopes.push(RemoteEventScope::new(id, old_sid, old_epoch));
                        }
                        tab.disconnect(DisconnectReason::ConnectionLost);
                    }
                }
                TabAction::Fail(raw) => {
                    let id = TabId(raw);
                    if let Some(tab) = app.find_tab_mut(id)
                        && tab.remote().is_some()
                    {
                        if let Some((old_sid, old_epoch)) = active_sessions.remove(&id) {
                            retired_scopes.push(RemoteEventScope::new(id, old_sid, old_epoch));
                        }
                        tab.fail(sample_error(false));
                    }
                }
                TabAction::AddHostKeyModal(raw) => {
                    let id = TabId(raw);
                    let (sid, epoch) = active_sessions
                        .get(&id)
                        .copied()
                        .unwrap_or((SessionId(999), 999));
                    let req = TrustRequestId(next_req_id);
                    next_req_id += 1;
                    app.modals.active.push(ModalRequest::HostKey(HostKeyPrompt {
                        request_id: req,
                        tab_id: id,
                        session_id: sid,
                        session_epoch: epoch,
                        host: "example.com".to_string(),
                        port: 22,
                        algorithm: "ssh-ed25519".to_string(),
                        fingerprint_sha256: "SHA256:test".to_string(),
                    }));
                }
                TabAction::AddKbiModal(raw) => {
                    let id = TabId(raw);
                    let (sid, epoch) = active_sessions
                        .get(&id)
                        .copied()
                        .unwrap_or((SessionId(999), 999));
                    let req = KeyboardInteractiveRequestId(next_req_id);
                    next_req_id += 1;
                    app.modals.active.push(ModalRequest::KeyboardInteractive(
                        KeyboardInteractivePrompt {
                            request_id: req,
                            scope: RemoteEventScope::new(id, sid, epoch),
                            name: String::new(),
                            instruction: String::new(),
                            prompts: Vec::new(),
                        },
                    ));
                }
                TabAction::AddConflictModal => {
                    let req = ConflictRequestId(next_req_id);
                    next_req_id += 1;
                    app.modals.active.push(ModalRequest::TransferConflict(
                        TransferConflictPrompt {
                            request_id: req,
                            plan_id: TransferPlanId(1),
                            transfer_id: TransferId(1),
                            source: TransferEndpoint::Local(LocalPath::new("/tmp/a")),
                            destination: TransferEndpoint::Remote(RemotePath::new("/srv/a")),
                            source_size: Some(10),
                            source_modified_at: Some(Timestamp::from_secs_since_epoch(100)),
                            destination_size: None,
                            destination_modified_at: None,
                        },
                    ));
                }
                TabAction::DrainExpiredModals => {
                    let conflicts_before = app
                        .modals
                        .active
                        .iter()
                        .filter(|m| matches!(m, ModalRequest::TransferConflict(_)))
                        .count();
                    let expired = app.drain_expired_modals();
                    // No TransferConflict modal is ever expired by tab changes
                    for req in &expired {
                        prop_assert!(!matches!(req, ModalRequest::TransferConflict(_)));
                    }
                    let conflicts_after = app
                        .modals
                        .active
                        .iter()
                        .filter(|m| matches!(m, ModalRequest::TransferConflict(_)))
                        .count();
                    prop_assert_eq!(conflicts_before, conflicts_after);
                    // Every remaining remote modal must still be accepted
                    for req in &app.modals.active {
                        match req {
                            ModalRequest::HostKey(prompt) => {
                                let scope = RemoteEventScope::new(
                                    prompt.tab_id,
                                    prompt.session_id,
                                    prompt.session_epoch,
                                );
                                prop_assert!(app.accepts_remote_event(&scope));
                            }
                            ModalRequest::KeyboardInteractive(prompt) => {
                                prop_assert!(app.accepts_remote_event(&prompt.scope));
                            }
                            ModalRequest::TransferConflict(_) => {}
                        }
                    }
                }
            }

            // Dual-pane structural invariants: neither pane ever becomes empty,
            // TabIds are globally unique across left + right, and MRU matches tabs.
            let left_ids: HashSet<TabId> = app.left.tabs().iter().map(|t| t.id).collect();
            let right_ids: HashSet<TabId> = app.right.tabs().iter().map(|t| t.id).collect();
            prop_assert!(!app.left.is_empty(), "left pane must never be empty");
            prop_assert!(!app.right.is_empty(), "right pane must never be empty");
            prop_assert!(left_ids.is_disjoint(&right_ids), "left/right TabIds must be disjoint");
            for slot in [PaneSlot::Left, PaneSlot::Right] {
                let pane = app.pane(slot);
                let tab_ids: HashSet<TabId> = pane.tabs().iter().map(|t| t.id).collect();
                let recent_ids: HashSet<TabId> = pane.recent_tabs().iter().copied().collect();
                prop_assert_eq!(tab_ids.len(), pane.tabs().len());
                prop_assert_eq!(recent_ids.len(), pane.recent_tabs().len());
                prop_assert_eq!(tab_ids, recent_ids);
                let active = pane.active_tab_id().expect("non-empty pane must have active tab");
                prop_assert!(pane.find_tab(active).is_some());
            }

            // Stale-event guard: EVERY retired scope MUST be rejected
            for stale in &retired_scopes {
                let evt = WindowEvent::TabConnected(RemoteScoped::new(
                    stale.clone(),
                    TabConnected {
                        remote_root: RemotePath::new("/"),
                    },
                ));
                prop_assert!(
                    !app.should_accept_event(&evt),
                    "stale scope {stale:?} was accepted!"
                );
            }
        }
    }
}

// ============================================================================
// 6. IdMatcher Equivalence Oracle
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn inv_id_matcher_matches_slice_contains_without_panic(
        raw_ids in prop::collection::vec(
            prop_oneof![0u64..10, Just(u64::MAX - 1), Just(u64::MAX)],
            0..12
        ),
        queries in prop::collection::vec(
            prop_oneof![0u64..12, Just(u64::MAX - 1), Just(u64::MAX)],
            0..10
        ),
    ) {
        let ids: Vec<TransferId> = raw_ids.into_iter().map(TransferId).collect();
        let matcher = IdMatcher::new(&ids);
        for q in queries {
            let tid = TransferId(q);
            prop_assert_eq!(matcher.contains(tid), ids.contains(&tid));
        }
    }

    #[test]
    fn inv_id_matcher_new_does_not_overflow_on_u64_max_interior(
        first in 0u64..10,
    ) {
        let ids = [TransferId(first), TransferId(u64::MAX), TransferId(first + 2)];
        let matcher = IdMatcher::new(&ids);
        prop_assert!(matcher.contains(TransferId(u64::MAX)));
        prop_assert!(!matcher.contains(TransferId(first + 1)));
    }
}

// ============================================================================
// 7. TransferStore Invariants & Counterexample Probes
// ============================================================================

#[test]
fn inv_transfer_store_child_jobs_slice_range_never_includes_foreign_plan_jobs() {
    // Reproduces cross-plan corruption with strictly monotonic TransferIds:
    // Plan 1: root=1, children=[2, 4, 5]
    // Plan 2: root=0, children=[3] (interleaved concurrent transfer)
    // Child 4 completes -> user runs clear_terminal() -> Plan 1 cancels ->
    // child_jobs_slice_range(Plan 1) mistakenly covers [2, 3, 5], cancelling Plan 2's job 3!
    let mut store = TransferStore::default();
    let now = Timestamp::from_secs_since_epoch(1000);

    store.apply_event(
        &TransferEvent::PlanStarted(Box::new(sample_plan(2, 0))),
        now,
    );
    store.apply_event(
        &TransferEvent::PlanStarted(Box::new(sample_plan(1, 1))),
        now,
    );

    store.apply_event(
        &TransferEvent::PlanProgress(TransferPlanProgress {
            plan_id: TransferPlanId(1),
            child_jobs: vec![sample_job(2, TransferState::Queued)],
            planned_count: 1,
            total_bytes: Some(10),
        }),
        now,
    );
    store.apply_event(
        &TransferEvent::PlanProgress(TransferPlanProgress {
            plan_id: TransferPlanId(2),
            child_jobs: vec![sample_job(3, TransferState::Queued)],
            planned_count: 1,
            total_bytes: Some(10),
        }),
        now,
    );
    store.apply_event(
        &TransferEvent::PlanProgress(TransferPlanProgress {
            plan_id: TransferPlanId(1),
            child_jobs: vec![
                sample_job(4, TransferState::Queued),
                sample_job(5, TransferState::Queued),
            ],
            planned_count: 3,
            total_bytes: Some(30),
        }),
        now,
    );
    store.apply_event(
        &TransferEvent::PlanCompleted {
            plan_id: TransferPlanId(1),
        },
        now,
    );
    store.apply_event(
        &TransferEvent::PlanCompleted {
            plan_id: TransferPlanId(2),
        },
        now,
    );

    // Plan 1 child 4 finishes. Clearing terminal jobs keeps active-plan children
    // intact, so simulate a gap in `store.jobs` directly to verify that
    // `child_jobs_slice_range` still rejects interleaved foreign plan jobs.
    store.apply_event(
        &TransferEvent::Completed {
            transfer_id: TransferId(4),
        },
        now,
    );
    assert!(!store.clear_terminal());
    store.jobs.retain(|job| job.id != TransferId(4));

    // Invariant: child_jobs_slice_range(plan 1) must NEVER include Plan 2's job 3!
    let plan1_idx = store
        .plans
        .iter()
        .position(|p| p.id == TransferPlanId(1))
        .expect("plan 1 exists");
    if let Some(range) = store.child_jobs_slice_range(plan1_idx) {
        for job in &store.jobs[range] {
            assert!(
                store.plans[plan1_idx].child_jobs.contains(&job.id),
                "child_jobs_slice_range included foreign job {:?} not in plan 1!",
                job.id
            );
        }
    }

    // Even more directly: cancelling Plan 1 must NOT mutate Plan 2's job 3!
    store.apply_event(
        &TransferEvent::PlanCancelled {
            plan_id: TransferPlanId(1),
        },
        now,
    );
    let plan2_job = store.find_job(TransferId(3)).expect("plan 2 job 3 exists");
    assert_eq!(
        plan2_job.state,
        TransferState::Queued,
        "cancelling Plan 1 corrupted Plan 2's active job 3!"
    );
}

#[test]
fn inv_transfer_store_planning_plan_must_not_finalize_before_plan_completed() {
    let mut store = TransferStore::default();
    let now = Timestamp::from_secs_since_epoch(1000);

    store.apply_event(
        &TransferEvent::PlanStarted(Box::new(sample_plan(1, 1))),
        now,
    );
    store.apply_event(
        &TransferEvent::PlanProgress(TransferPlanProgress {
            plan_id: TransferPlanId(1),
            child_jobs: vec![sample_job(2, TransferState::Queued)],
            planned_count: 1,
            total_bytes: Some(10),
        }),
        now,
    );
    // Child 2 finishes while plan is still in Planning (before PlanCompleted).
    store.apply_event(
        &TransferEvent::Completed {
            transfer_id: TransferId(2),
        },
        now,
    );

    let plan = store.find_plan(TransferPlanId(1)).expect("plan 1 exists");
    assert_eq!(
        plan.state,
        TransferPlanState::Planning,
        "plan finalized prematurely to {:?} before PlanCompleted!",
        plan.state
    );
}

#[test]
fn inv_transfer_store_plan_cancelled_clears_pending_conflicts() {
    let mut store = TransferStore::default();
    let now = Timestamp::from_secs_since_epoch(1000);

    store.apply_event(
        &TransferEvent::PlanStarted(Box::new(sample_plan(1, 1))),
        now,
    );
    store.apply_event(
        &TransferEvent::PlanProgress(TransferPlanProgress {
            plan_id: TransferPlanId(1),
            child_jobs: vec![sample_job(2, TransferState::Queued)],
            planned_count: 1,
            total_bytes: Some(10),
        }),
        now,
    );
    store.apply_event(
        &TransferEvent::PlanCompleted {
            plan_id: TransferPlanId(1),
        },
        now,
    );
    store.apply_event(
        &TransferEvent::Conflict(TransferConflictPrompt {
            request_id: ConflictRequestId(99),
            plan_id: TransferPlanId(1),
            transfer_id: TransferId(2),
            source: TransferEndpoint::Local(LocalPath::new("/tmp/a")),
            destination: TransferEndpoint::Remote(RemotePath::new("/srv/a")),
            source_size: Some(10),
            source_modified_at: Some(now),
            destination_size: None,
            destination_modified_at: None,
        }),
        now,
    );
    assert_eq!(store.pending_conflicts.len(), 1);

    store.apply_event(
        &TransferEvent::PlanCancelled {
            plan_id: TransferPlanId(1),
        },
        now,
    );
    assert!(
        store.pending_conflicts.is_empty(),
        "PlanCancelled left stale pending_conflicts: {:?}",
        store.pending_conflicts
    );
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn inv_transfer_store_plan_progress_unknown_plan_leaks_no_orphans(
        batch_ids in prop::collection::vec(2u64..10, 1..6),
    ) {
        let mut store = TransferStore::default();
        let now = Timestamp::from_secs_since_epoch(1000);
        let jobs: Vec<TransferJob> = batch_ids
            .iter()
            .map(|&id| sample_job(id, TransferState::Queued))
            .collect();
        store.apply_event(
            &TransferEvent::PlanProgress(TransferPlanProgress {
                plan_id: TransferPlanId(1),
                child_jobs: jobs,
                planned_count: batch_ids.len(),
                total_bytes: Some(100),
            }),
            now,
        );
        prop_assert!(
            store.jobs.is_empty(),
            "PlanProgress for unknown plan leaked orphan jobs: {:?}",
            store.jobs.iter().map(|j| j.id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn inv_transfer_store_plan_progress_preserves_sorted_unique_jobs(
        batch_ids in prop::collection::vec(2u64..10, 2..6),
    ) {
        let mut store = TransferStore::default();
        let now = Timestamp::from_secs_since_epoch(1000);
        store.apply_event(&TransferEvent::PlanStarted(Box::new(sample_plan(1, 1))), now);
        let jobs: Vec<TransferJob> = batch_ids
            .iter()
            .map(|&id| sample_job(id, TransferState::Queued))
            .collect();
        store.apply_event(
            &TransferEvent::PlanProgress(TransferPlanProgress {
                plan_id: TransferPlanId(1),
                child_jobs: jobs,
                planned_count: batch_ids.len(),
                total_bytes: Some(100),
            }),
            now,
        );
        for w in store.jobs.windows(2) {
            prop_assert!(
                w[0].id < w[1].id,
                "store.jobs lost strict sort/uniqueness: {:?}",
                store.jobs.iter().map(|j| j.id).collect::<Vec<_>>()
            );
        }
        if let Some(plan) = store.find_plan(TransferPlanId(1)) {
            let unique: HashSet<TransferId> = plan.child_jobs.iter().copied().collect();
            prop_assert_eq!(
                unique.len(),
                plan.child_jobs.len(),
                "plan.child_jobs contains duplicate ids: {:?}",
                plan.child_jobs
            );
        }
    }

    #[test]
    fn inv_transfer_store_apply_event_is_idempotent_on_valid_monotonic_sequences(
        child_count in 1usize..6,
        cancel_at in prop::option::of(0usize..6),
    ) {
        let mut store = TransferStore::default();
        let now = Timestamp::from_secs_since_epoch(1000);

        let mut events = vec![TransferEvent::PlanStarted(Box::new(sample_plan(1, 1)))];
        let children: Vec<TransferJob> = (0..child_count)
            .map(|i| sample_job((i + 2) as u64, TransferState::Queued))
            .collect();
        events.push(TransferEvent::PlanProgress(TransferPlanProgress {
            plan_id: TransferPlanId(1),
            child_jobs: children.clone(),
            planned_count: child_count,
            total_bytes: Some((child_count as u64) * 10),
        }));
        events.push(TransferEvent::PlanCompleted { plan_id: TransferPlanId(1) });
        for (idx, child) in children.iter().enumerate() {
            if cancel_at == Some(idx) {
                events.push(TransferEvent::PlanCancelled { plan_id: TransferPlanId(1) });
            }
            events.push(TransferEvent::Running(TransferSnapshot {
                job: sample_job(
                    child.id.0,
                    TransferState::Running {
                        bytes_done: 0,
                        bytes_total: Some(10),
                        started_at: now,
                    },
                ),
            }));
            events.push(TransferEvent::Progress(TransferProgress {
                transfer_id: child.id,
                bytes_done: 5,
                bytes_total: Some(10),
            }));
            if idx % 3 == 0 {
                events.push(TransferEvent::Failed(TransferFailure {
                    transfer_id: child.id,
                    error: sample_error(true),
                }));
            } else {
                events.push(TransferEvent::Completed { transfer_id: child.id });
            }
        }

        for event in &events {
            let _ = store.apply_event(event, now);
            let snapshot_after_first = store.clone();
            let second_changed = store.apply_event(event, now);
            prop_assert!(!second_changed, "replaying {event:?} mutated store");
            prop_assert_eq!(&store.plans, &snapshot_after_first.plans);
            prop_assert_eq!(&store.jobs, &snapshot_after_first.jobs);
            prop_assert_eq!(&store.pending_conflicts, &snapshot_after_first.pending_conflicts);
        }
    }
}

// ============================================================================
// 8. RemoteEditLifecycle Invariants & Counterexample Probes
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn inv_conflict_remote_path_never_collides_with_temp_file(
        file_name in prop_oneof![
            arb_clean_segment(),
            Just("compare".to_string()),
            Just("Compare".to_string()),
            Just("COMPARE".to_string()),
            Just(".macsftp-compare".to_string()),
            Just("compare.txt".to_string()),
        ]
    ) {
        let session_dir = "/tmp/edits/run-1/1";
        let temp_path = LocalPath::new(format!("{session_dir}/{file_name}"));
        let compare_path = conflict_remote_path(&temp_path);
        let compare_p = Path::new(compare_path.as_str());
        let temp_p = Path::new(temp_path.as_str());
        // Must stay inside session_dir, nested in a subdirectory (so FSEvents ignores it),
        // and its subdirectory must never collide with the edited filename (even case-insensitively).
        prop_assert!(compare_p.starts_with(Path::new(session_dir)));
        prop_assert!(!compare_p.starts_with(temp_p));
        let rel = compare_p
            .strip_prefix(Path::new(session_dir))
            .expect("compare path stays inside session dir");
        let compare_subdir = rel
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .expect("compare path has subdirectory");
        prop_assert!(
            !compare_subdir.eq_ignore_ascii_case(&file_name),
            "compare subdir {:?} collided (case-insensitively) with edited file {:?}",
            compare_subdir,
            file_name
        );
        prop_assert!(compare_path.as_str().contains("conflict-remote"));
    }

    #[test]
    fn inv_remote_edit_stale_check_never_authorizes_upload(
        wrong_tab in any::<bool>(),
        wrong_epoch in any::<bool>(),
        wrong_check_id in any::<bool>(),
        wrong_path in any::<bool>(),
        local_mtime_changed in any::<bool>(),
    ) {
        prop_assume!(wrong_tab || wrong_epoch || wrong_check_id || wrong_path || local_mtime_changed);

        let mut lc = RemoteEditLifecycle::new(LocalPath::new("/tmp/edits"), "run-1".to_string());
        let conn = sample_connection_key(1);
        let snap = RemoteSnapshot {
            size: Some(42),
            modified_at: Some(Timestamp::from_secs_since_epoch(500)),
        };
        let pending = PendingEdit {
            remote_path: RemotePath::new("/srv/app.conf"),
            io_path: RemotePath::new("/srv/app.conf"),
            size: snap.size,
            modified_at: snap.modified_at,
            session_epoch: 1,
            connection_key: conn.clone(),
            tab_id: TabId(1),
            profile_id: ProfileId(1),
        };
        let started = lc.start_download(pending).expect("start download");
        let _ = lc.on_transfer_finished(
            EditTransferFinished {
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(RemotePath::new("/srv/app.conf")),
                destination: TransferEndpoint::Local(started.temp_path.clone()),
                succeeded: true,
            },
            Some(LocalFileFacts {
                size: 42,
                mtime: UNIX_EPOCH + Duration::from_secs(500),
            }),
        );

        let check_mtime = Timestamp::from_secs_since_epoch(600);
        let check_cmd = match lc.request_upload(started.session_id, 1, &conn, check_mtime) {
            UploadRequest::Check(cmd) => cmd,
            UploadRequest::Rejected(notice) => panic!("unexpected rejection: {notice:?}"),
        };

        let result = EditCheckResult {
            tab_id: if wrong_tab { TabId(99) } else { TabId(1) },
            session_epoch: if wrong_epoch { 2 } else { 1 },
            session_id: started.session_id,
            check_id: if wrong_check_id {
                EditCheckId(check_cmd.check_id.0 + 1)
            } else {
                check_cmd.check_id
            },
            path: if wrong_path {
                RemotePath::new("/srv/other.conf")
            } else {
                RemotePath::new("/srv/app.conf")
            },
            outcome: EditCheckOutcome::Matched(snap),
        };
        let current_mtime = if local_mtime_changed {
            Some(Timestamp::from_secs_since_epoch(601))
        } else {
            Some(check_mtime)
        };

        let effects = lc.on_check_result(result, current_mtime);
        prop_assert!(
            !effects.iter().any(|e| matches!(e, EditEffect::Dispatch { .. })),
            "stale/mismatched check authorized upload dispatch: {effects:?}"
        );
        let session = lc.session(started.session_id).expect("session still exists");
        prop_assert_ne!(&session.phase, &EditPhase::UploadingBack);
    }
}

#[test]
fn inv_remote_edit_discard_local_refreshes_baseline_for_subsequent_upload() {
    let mut lc = RemoteEditLifecycle::new(LocalPath::new("/tmp/edits"), "run-1".to_string());
    let conn = sample_connection_key(1);
    let old_remote = RemoteSnapshot {
        size: Some(10),
        modified_at: Some(Timestamp::from_secs_since_epoch(100)),
    };
    let new_remote = RemoteSnapshot {
        size: Some(20),
        modified_at: Some(Timestamp::from_secs_since_epoch(200)),
    };

    let pending = PendingEdit {
        remote_path: RemotePath::new("/srv/app.conf"),
        io_path: RemotePath::new("/srv/app.conf"),
        size: old_remote.size,
        modified_at: old_remote.modified_at,
        session_epoch: 1,
        connection_key: conn.clone(),
        tab_id: TabId(1),
        profile_id: ProfileId(1),
    };
    let started = lc.start_download(pending).expect("start download");
    let _ = lc.on_transfer_finished(
        EditTransferFinished {
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/srv/app.conf")),
            destination: TransferEndpoint::Local(started.temp_path.clone()),
            succeeded: true,
        },
        Some(LocalFileFacts {
            size: 10,
            mtime: UNIX_EPOCH + Duration::from_secs(100),
        }),
    );

    // User edits & clicks Upload -> remote diverged to new_remote -> RemoteConflict
    let check_mtime = Timestamp::from_secs_since_epoch(150);
    let check_cmd = match lc.request_upload(started.session_id, 1, &conn, check_mtime) {
        UploadRequest::Check(cmd) => cmd,
        UploadRequest::Rejected(notice) => panic!("unexpected reject: {notice:?}"),
    };
    let _ = lc.on_check_result(
        EditCheckResult {
            tab_id: TabId(1),
            session_epoch: 1,
            session_id: started.session_id,
            check_id: check_cmd.check_id,
            path: RemotePath::new("/srv/app.conf"),
            outcome: EditCheckOutcome::Matched(new_remote),
        },
        Some(check_mtime),
    );
    assert_eq!(
        lc.session(started.session_id).expect("session").phase,
        EditPhase::RemoteConflict
    );

    // User chooses DiscardLocal to re-download the latest server version (new_remote)
    let effects = lc.resolve_conflict(
        started.session_id,
        ConflictChoice::DiscardLocal,
        Some(&conn),
    );
    let new_session_id = effects
        .iter()
        .find_map(|e| match e {
            EditEffect::Dispatch { session_id, .. } => Some(*session_id),
            _ => None,
        })
        .expect("DiscardLocal dispatches fresh download");
    let new_temp = lc
        .session(new_session_id)
        .expect("new session")
        .local_temp_path
        .clone();

    // Fresh download of new_remote finishes
    let _ = lc.on_transfer_finished(
        EditTransferFinished {
            direction: TransferDirection::Download,
            source: TransferEndpoint::Remote(RemotePath::new("/srv/app.conf")),
            destination: TransferEndpoint::Local(new_temp),
            succeeded: true,
        },
        Some(LocalFileFacts {
            size: 20,
            mtime: UNIX_EPOCH + Duration::from_secs(200),
        }),
    );

    // User makes a new edit and clicks Upload; server is STILL at new_remote (unchanged!).
    let check_mtime_2 = Timestamp::from_secs_since_epoch(250);
    let check_cmd_2 = match lc.request_upload(new_session_id, 1, &conn, check_mtime_2) {
        UploadRequest::Check(cmd) => cmd,
        UploadRequest::Rejected(notice) => panic!("unexpected reject: {notice:?}"),
    };
    let upload_effects = lc.on_check_result(
        EditCheckResult {
            tab_id: TabId(1),
            session_epoch: 1,
            session_id: new_session_id,
            check_id: check_cmd_2.check_id,
            path: RemotePath::new("/srv/app.conf"),
            outcome: EditCheckOutcome::Matched(new_remote),
        },
        Some(check_mtime_2),
    );
    assert!(
        upload_effects
            .iter()
            .any(|e| matches!(e, EditEffect::Dispatch { .. })),
        "after DiscardLocal + fresh download of new_remote, uploading against unchanged new_remote falsely entered {:?}!",
        lc.session(new_session_id).map(|s| &s.phase)
    );
}

#[test]
fn inv_remote_edit_dispatch_failed_revert_check_preserves_phase_invariant() {
    let mut lc = RemoteEditLifecycle::new(LocalPath::new("/tmp/edits"), "run-1".to_string());
    let conn = sample_connection_key(1);
    let pending = PendingEdit {
        remote_path: RemotePath::new("/srv/app.conf"),
        io_path: RemotePath::new("/srv/app.conf"),
        size: Some(10),
        modified_at: Some(Timestamp::from_secs_since_epoch(100)),
        session_epoch: 1,
        connection_key: conn,
        tab_id: TabId(1),
        profile_id: ProfileId(1),
    };
    let started = lc.start_download(pending).expect("start download");
    // Ensure begin on same path doesn't duplicate
    let begin_again = lc.begin(
        PendingEdit {
            remote_path: RemotePath::new("/srv/app.conf"),
            io_path: RemotePath::new("/srv/app.conf"),
            size: Some(10),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
            session_epoch: 1,
            connection_key: sample_connection_key(1),
            tab_id: TabId(1),
            profile_id: ProfileId(1),
        },
        |_| true,
    );
    assert!(matches!(
        begin_again,
        BeginEdit::Handled(ref effects)
            if effects.contains(&EditEffect::Notice {
                tab_id: TabId(1),
                notice: EditNotice::StillDownloading,
            })
    ));

    // Rollback AbortDownload cleans up cleanly
    let effects = lc.dispatch_failed(started.session_id, DispatchRollback::AbortDownload);
    assert!(lc.session(started.session_id).is_none());
    assert_eq!(effects.len(), 1);
}

// ============================================================================
// 9. Secret Redaction Invariants
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn inv_connection_settings_debug_never_leaks_secrets(
        secret in "[A-Za-z0-9!@#$%^&*]{8,24}",
        key_path in "/Users/[a-z]{4,10}/\\.ssh/id_[a-z]{4,10}",
        proxy_cmd in "ssh -W %h:%p [a-z]{6,12}",
    ) {
        let pw_settings = ConnectionSettings {
            host: "server.example.com".to_string(),
            port: 22,
            username: "deploy".to_string(),
            auth: AuthCredential::Password {
                password: secret.clone(),
            },
            route: ResolvedConnectionRoute::ProxyCommand {
                command: proxy_cmd.clone(),
            },
        };
        let dbg_pw = format!("{pw_settings:?}");
        prop_assert!(!dbg_pw.contains(&secret), "password leaked into Debug: {dbg_pw}");
        prop_assert!(!dbg_pw.contains(&proxy_cmd), "ProxyCommand leaked into Debug: {dbg_pw}");

        let key_settings = ConnectionSettings {
            host: "server.example.com".to_string(),
            port: 22,
            username: "deploy".to_string(),
            auth: AuthCredential::PrivateKey {
                key_path: key_path.clone(),
                passphrase: Some(secret.clone()),
            },
            route: ResolvedConnectionRoute::Direct,
        };
        let dbg_key = format!("{key_settings:?}");
        prop_assert!(!dbg_key.contains(&secret), "passphrase leaked into Debug: {dbg_key}");
        prop_assert!(!dbg_key.contains(&key_path), "private key path leaked into Debug: {dbg_key}");
    }

    /// Regression for c476909: edit sessions deduplicate by physical ConnectionKey,
    /// never by ProfileId alone (so two distinct servers with the same profile id
    /// or ephemeral session id never collide onto one temp copy).
    #[test]
    fn fix_c476909_remote_edit_dedup_keys_on_physical_connection_not_profile_id(
        conn_a in 1u64..100,
        conn_b in 101u64..200,
        file_name in arb_clean_segment(),
    ) {
        let mut lc = RemoteEditLifecycle::new(LocalPath::new("/tmp/edits"), "run-1".to_string());
        let remote = RemotePath::new(format!("/srv/{file_name}"));
        let shared_profile = ProfileId(7);

        let p_a = PendingEdit {
            remote_path: remote.clone(),
            io_path: remote.clone(),
            size: Some(10),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
            session_epoch: 1,
            connection_key: sample_connection_key(conn_a),
            tab_id: TabId(1),
            profile_id: shared_profile,
        };
        let _ = lc.start_download(p_a).expect("start edit on conn_a");

        // Same profile_id & remote_path on a different physical connection MUST start a separate edit
        let p_b = PendingEdit {
            remote_path: remote.clone(),
            io_path: remote,
            size: Some(10),
            modified_at: Some(Timestamp::from_secs_since_epoch(100)),
            session_epoch: 1,
            connection_key: sample_connection_key(conn_b),
            tab_id: TabId(2),
            profile_id: shared_profile,
        };
        let decision = lc.begin(p_b, |_| true);
        prop_assert!(
            matches!(decision, BeginEdit::Start { .. }),
            "different physical connection was wrongly deduplicated: {decision:?}"
        );
    }

    /// Regression for 200151b & 7f32b5c:
    /// - adopt_listing_baselines never mutates write-through symlink sessions
    ///   (io_path != remote_path) and only adopts when snapshots agree at whole-second granularity
    /// - failed initial download always removes the session and emits DeleteTempDir
    #[test]
    fn fix_200151b_7f32b5c_listing_adoption_and_failed_download_cleanup(
        is_symlink in any::<bool>(),
        listed_secs in 98u64..103u64,
        listed_size in prop_oneof![Just(10u64), Just(99u64)],
        download_succeeds in any::<bool>(),
    ) {
        let mut lc = RemoteEditLifecycle::new(LocalPath::new("/tmp/edits"), "run-1".to_string());
        let conn = sample_connection_key(1);
        let remote_path = RemotePath::new("/srv/link.conf");
        let io_path = if is_symlink {
            RemotePath::new("/srv/real/target.conf")
        } else {
            remote_path.clone()
        };
        let initial = RemoteSnapshot {
            size: Some(10),
            modified_at: Some(Timestamp::from_system_time(
                UNIX_EPOCH + Duration::new(100, 500_000_000),
            )),
        };
        let started = lc
            .start_download(PendingEdit {
                remote_path: remote_path.clone(),
                io_path: io_path.clone(),
                size: initial.size,
                modified_at: initial.modified_at,
                session_epoch: 1,
                connection_key: conn,
                tab_id: TabId(1),
                profile_id: ProfileId(1),
            })
            .expect("start download");

        let effects = lc.on_transfer_finished(
            EditTransferFinished {
                direction: TransferDirection::Download,
                source: TransferEndpoint::Remote(io_path),
                destination: TransferEndpoint::Local(started.temp_path.clone()),
                succeeded: download_succeeds,
            },
            download_succeeds.then_some(LocalFileFacts {
                size: 10,
                mtime: UNIX_EPOCH + Duration::from_secs(100),
            }),
        );

        if !download_succeeds {
            prop_assert!(lc.session(started.session_id).is_none());
            let deleted_temp = effects.iter().any(|e| {
                matches!(
                    e,
                    EditEffect::DeleteTempDir { path } if path == &started.temp_path
                )
            });
            prop_assert!(deleted_temp, "failed download did not emit DeleteTempDir");
            return Ok(());
        }

        let listed = RemoteSnapshot {
            size: Some(listed_size),
            modified_at: Some(Timestamp::from_secs_since_epoch(listed_secs)),
        };
        lc.adopt_listing_baselines(TabId(1), &[(remote_path, listed)]);
        let after = lc
            .session(started.session_id)
            .expect("session exists")
            .remote_snapshot;
        if is_symlink || !initial.agrees_at_second_granularity(listed) {
            prop_assert_eq!(after, initial);
        } else {
            prop_assert_eq!(after, listed);
        }
    }
}

// ============================================================================
// 9. visible_jobs() optimisation equivalence (hidden-id set vs. per-plan
//    IdMatcher + hidden_roots Vec + O(jobs x plans) matcher scan)
// ============================================================================

/// Literal transcription of the pre-optimisation `visible_jobs()` filter,
/// kept as the oracle for the property test. It intentionally uses the slow
/// `Vec::contains` on hidden roots and one `IdMatcher` per plan.
fn naive_visible_job_ids(store: &TransferStore) -> Vec<TransferId> {
    let mut hidden_roots = Vec::with_capacity(store.plans.len());
    let mut hidden_matchers = Vec::with_capacity(store.plans.len());

    for (plan_idx, plan) in store.plans.iter().enumerate() {
        let show_root = if plan.child_jobs.is_empty()
            || matches!(plan.state, TransferPlanState::Planning)
            || matches!(plan.state, TransferPlanState::Cancelled)
        {
            true
        } else if matches!(plan.state, TransferPlanState::Failed { .. }) {
            let children_are_terminal = if let Some(range) = store.child_jobs_slice_range(plan_idx)
            {
                store.jobs[range].iter().all(|job| {
                    matches!(
                        job.state,
                        TransferState::Completed
                            | TransferState::Skipped
                            | TransferState::Failed { .. }
                    )
                })
            } else {
                plan.child_jobs.iter().all(|child_id| {
                    store.find_job(*child_id).is_some_and(|job| {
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
            hidden_matchers.push(IdMatcher::new(&plan.child_jobs));
        } else {
            hidden_roots.push(plan.root_job_id);
        }
    }

    store
        .jobs
        .iter()
        .filter(|job| {
            !hidden_roots.contains(&job.id)
                && !hidden_matchers
                    .iter()
                    .any(|matcher| matcher.contains(job.id))
        })
        .map(|job| job.id)
        .collect()
}

#[derive(Debug, Clone)]
enum VisibleStep {
    StartPlan { plan_id: u64 },
    Progress { plan_id: u64, ids: Vec<u64> },
    CompletePlan { plan_id: u64 },
    CancelPlan { plan_id: u64 },
    FailPlan { plan_id: u64 },
    RunJob { id: u64 },
    CompleteJob { id: u64 },
    FailJob { id: u64 },
    SkipJob { id: u64 },
    UnsortChildren { plan_id: u64 },
    ClearTerminal,
}

fn arb_visible_step() -> impl Strategy<Value = VisibleStep> {
    prop_oneof![
        3 => (1u64..=4).prop_map(|plan_id| VisibleStep::StartPlan { plan_id }),
        8 => (1u64..=4, prop::collection::vec(2u64..=30, 1..=5))
            .prop_map(|(plan_id, ids)| VisibleStep::Progress { plan_id, ids }),
        2 => (1u64..=4).prop_map(|plan_id| VisibleStep::CompletePlan { plan_id }),
        2 => (1u64..=4).prop_map(|plan_id| VisibleStep::CancelPlan { plan_id }),
        2 => (1u64..=4).prop_map(|plan_id| VisibleStep::FailPlan { plan_id }),
        3 => (2u64..=30).prop_map(|id| VisibleStep::RunJob { id }),
        5 => (2u64..=30).prop_map(|id| VisibleStep::CompleteJob { id }),
        3 => (2u64..=30).prop_map(|id| VisibleStep::FailJob { id }),
        2 => (2u64..=30).prop_map(|id| VisibleStep::SkipJob { id }),
        2 => (1u64..=4).prop_map(|plan_id| VisibleStep::UnsortChildren { plan_id }),
        1 => Just(VisibleStep::ClearTerminal),
    ]
}

fn apply_visible_step(store: &mut TransferStore, step: &VisibleStep, now: Timestamp) {
    match step {
        VisibleStep::StartPlan { plan_id } => {
            store.apply_event(
                &TransferEvent::PlanStarted(Box::new(sample_plan(*plan_id, *plan_id))),
                now,
            );
        }
        VisibleStep::Progress { plan_id, ids } => {
            let child_jobs = ids
                .iter()
                .map(|&id| sample_job(id, TransferState::Queued))
                .collect();
            store.apply_event(
                &TransferEvent::PlanProgress(TransferPlanProgress {
                    plan_id: TransferPlanId(*plan_id),
                    child_jobs,
                    planned_count: ids.len(),
                    total_bytes: Some((ids.len() as u64) * 10),
                }),
                now,
            );
        }
        VisibleStep::CompletePlan { plan_id } => {
            store.apply_event(
                &TransferEvent::PlanCompleted {
                    plan_id: TransferPlanId(*plan_id),
                },
                now,
            );
        }
        VisibleStep::CancelPlan { plan_id } => {
            store.apply_event(
                &TransferEvent::PlanCancelled {
                    plan_id: TransferPlanId(*plan_id),
                },
                now,
            );
        }
        VisibleStep::FailPlan { plan_id } => {
            store.apply_event(
                &TransferEvent::PlanFailed {
                    plan_id: TransferPlanId(*plan_id),
                    error: sample_error(true),
                },
                now,
            );
        }
        VisibleStep::RunJob { id } => {
            let job = sample_job(
                *id,
                TransferState::Running {
                    bytes_done: 0,
                    bytes_total: Some(10),
                    started_at: now,
                },
            );
            store.apply_event(&TransferEvent::Running(TransferSnapshot { job }), now);
        }
        VisibleStep::CompleteJob { id } => {
            store.apply_event(
                &TransferEvent::Completed {
                    transfer_id: TransferId(*id),
                },
                now,
            );
        }
        VisibleStep::FailJob { id } => {
            store.apply_event(
                &TransferEvent::Failed(TransferFailure {
                    transfer_id: TransferId(*id),
                    error: sample_error(true),
                }),
                now,
            );
        }
        VisibleStep::SkipJob { id } => {
            store.apply_event(
                &TransferEvent::Skipped {
                    transfer_id: TransferId(*id),
                },
                now,
            );
        }
        // `plans` / `child_jobs` are public: an out-of-order child list is a
        // reachable state and forces `IdMatcher::Set` (HashSet rebuild) in the
        // oracle, so the equivalence has to hold there too.
        VisibleStep::UnsortChildren { plan_id } => {
            if let Some(plan) = store
                .plans
                .iter_mut()
                .find(|plan| plan.id == TransferPlanId(*plan_id))
            {
                plan.child_jobs.reverse();
            }
        }
        VisibleStep::ClearTerminal => {
            store.clear_terminal();
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]
    #[test]
    fn inv_visible_jobs_matches_naive_recompute_after_arbitrary_event_sequences(
        steps in prop::collection::vec(arb_visible_step(), 1..40),
    ) {
        let now = Timestamp::from_secs_since_epoch(1000);
        let mut store = TransferStore::default();
        for (index, step) in steps.iter().enumerate() {
            apply_visible_step(&mut store, step, now);
            let optimized: Vec<TransferId> = store
                .visible_jobs()
                .into_iter()
                .map(|job| job.id)
                .collect();
            let naive = naive_visible_job_ids(&store);
            prop_assert_eq!(
                optimized,
                naive,
                "visible_jobs diverged after step {}: {:?}",
                index,
                step
            );
        }
    }
}
