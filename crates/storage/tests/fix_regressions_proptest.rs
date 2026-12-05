use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use macsftp_core::{
    AuthMethod, ConnectionRoute, EditorRule, LocalPath, ProfileId, RemotePath, is_bidi_or_control,
};
use macsftp_storage::{
    AppConfig, PrivateKeyPassphraseUpdate, ProfileAuthUpdate, ProfileSaveRequest, ProfileStore,
    RecentEndpoint, RecentEntryInput, RecentsStore,
};
use proptest::prelude::*;

fn unique_temp_json(label: &str) -> LocalPath {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    LocalPath::new(format!(
        "{}/macsftp-prop-{label}-{}-{seq}.json",
        std::env::temp_dir().display(),
        std::process::id(),
    ))
}

fn cleanup_store_files(path: &LocalPath) {
    let _ = std::fs::remove_file(path.as_str());
    let _ = std::fs::remove_file(format!("{}.lock", path.as_str()));
}

#[derive(Debug, Clone)]
enum ProfileOp {
    CreateKey(u8),
    UpdatePassphrase(usize, u8),
    SwitchToPassword(usize),
    SwitchToAgent(usize),
    Delete(usize),
}

fn arb_profile_op() -> impl Strategy<Value = ProfileOp> {
    prop_oneof![
        (0u8..3).prop_map(ProfileOp::CreateKey),
        (0usize..4, 0u8..4).prop_map(|(idx, kind)| ProfileOp::UpdatePassphrase(idx, kind)),
        (0usize..4).prop_map(ProfileOp::SwitchToPassword),
        (0usize..4).prop_map(ProfileOp::SwitchToAgent),
        (0usize..4).prop_map(ProfileOp::Delete),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, failure_persistence: None, ..ProptestConfig::default() })]

    /// Regression for 236564f, 251a9bd, 910885d:
    /// - PrivateKey tri-state passphrase never produces `has_passphrase=false` with `Some(ref)`
    /// - Every SecretRef matches `keychain:macsftp:{profile_id}:{kind}`
    /// - ProfileId high-water mark never reuses deleted ids
    /// - Profile revision strictly increases on every committed update
    #[test]
    fn fix_236564f_251a9bd_profile_store_tri_state_passphrase_and_revision_monotonicity(
        ops in prop::collection::vec(arb_profile_op(), 1..20),
    ) {
        let path = unique_temp_json("profiles");
        cleanup_store_files(&path);
        let mut store = ProfileStore::open_or_empty_memory(path.clone());
        let mut seen_ids: HashSet<ProfileId> = HashSet::new();
        let mut last_revisions: HashMap<ProfileId, u64> = HashMap::new();

        for (step, op) in ops.into_iter().enumerate() {
            match op {
                ProfileOp::CreateKey(kind) => {
                    let id = store.next_profile_id().expect("next profile id");
                    prop_assert!(
                        seen_ids.insert(id),
                        "profile id {:?} was reused after delete",
                        id
                    );
                    let passphrase = match kind {
                        0 => PrivateKeyPassphraseUpdate::NoPassphrase,
                        1 => PrivateKeyPassphraseUpdate::NotRemembered(format!("tmp-{step}")),
                        _ => PrivateKeyPassphraseUpdate::Remember(format!("sec-{step}")),
                    };
                    let outcome = store
                        .save_request(ProfileSaveRequest {
                            profile_id: id,
                            name: format!("Host {step}"),
                            host: format!("host{step}.example.com"),
                            port: 22,
                            username: "alice".to_string(),
                            auth: ProfileAuthUpdate::PrivateKey {
                                key_path: LocalPath::new("/Users/alice/.ssh/id_ed25519"),
                                passphrase,
                            },
                            route: ConnectionRoute::Direct,
                            default_remote_path: Some(RemotePath::new("/srv")),
                        })
                        .expect("create private-key profile");
                    prop_assert_eq!(outcome.profile.revision, 1);
                    last_revisions.insert(id, outcome.profile.revision);
                }
                ProfileOp::UpdatePassphrase(idx, kind) => {
                    let ids: Vec<ProfileId> = store.profiles().iter().map(|p| p.id).collect();
                    if ids.is_empty() {
                        continue;
                    }
                    let id = ids[idx % ids.len()];
                    let prev_rev = last_revisions[&id];
                    let passphrase = match kind {
                        0 => PrivateKeyPassphraseUpdate::KeepExisting,
                        1 => PrivateKeyPassphraseUpdate::NoPassphrase,
                        2 => PrivateKeyPassphraseUpdate::NotRemembered(format!("ask-{step}")),
                        _ => PrivateKeyPassphraseUpdate::Remember(format!("rem-{step}")),
                    };
                    let outcome = store
                        .save_request(ProfileSaveRequest {
                            profile_id: id,
                            name: format!("Host {step}"),
                            host: format!("host{step}.example.com"),
                            port: 2222,
                            username: "alice".to_string(),
                            auth: ProfileAuthUpdate::PrivateKey {
                                key_path: LocalPath::new("/Users/alice/.ssh/id_ed25519"),
                                passphrase,
                            },
                            route: ConnectionRoute::Direct,
                            default_remote_path: None,
                        })
                        .expect("update private-key passphrase");
                    prop_assert!(outcome.profile.revision > prev_rev);
                    last_revisions.insert(id, outcome.profile.revision);
                }
                ProfileOp::SwitchToPassword(idx) => {
                    let ids: Vec<ProfileId> = store.profiles().iter().map(|p| p.id).collect();
                    if ids.is_empty() {
                        continue;
                    }
                    let id = ids[idx % ids.len()];
                    let prev_rev = last_revisions[&id];
                    let outcome = store
                        .save_request(ProfileSaveRequest {
                            profile_id: id,
                            name: format!("Pw {step}"),
                            host: format!("pw{step}.example.com"),
                            port: 22,
                            username: "bob".to_string(),
                            auth: ProfileAuthUpdate::Password {
                                password: Some(format!("pw-secret-{step}")),
                            },
                            route: ConnectionRoute::Direct,
                            default_remote_path: None,
                        })
                        .expect("switch to password");
                    prop_assert!(outcome.profile.revision > prev_rev);
                    last_revisions.insert(id, outcome.profile.revision);
                }
                ProfileOp::SwitchToAgent(idx) => {
                    let ids: Vec<ProfileId> = store.profiles().iter().map(|p| p.id).collect();
                    if ids.is_empty() {
                        continue;
                    }
                    let id = ids[idx % ids.len()];
                    let prev_rev = last_revisions[&id];
                    let outcome = store
                        .save_request(ProfileSaveRequest {
                            profile_id: id,
                            name: format!("Agent {step}"),
                            host: format!("ag{step}.example.com"),
                            port: 22,
                            username: "bob".to_string(),
                            auth: ProfileAuthUpdate::SshAgent { socket_path: None },
                            route: ConnectionRoute::Direct,
                            default_remote_path: None,
                        })
                        .expect("switch to ssh agent");
                    prop_assert!(outcome.profile.revision > prev_rev);
                    last_revisions.insert(id, outcome.profile.revision);
                }
                ProfileOp::Delete(idx) => {
                    let ids: Vec<ProfileId> = store.profiles().iter().map(|p| p.id).collect();
                    if ids.is_empty() {
                        continue;
                    }
                    let id = ids[idx % ids.len()];
                    let _ = store
                        .delete_profile_and_credentials(id)
                        .expect("delete profile");
                    prop_assert!(store.find_profile(id).is_none());
                }
            }

            // Invariants after every committed transaction
            for profile in store.profiles() {
                prop_assert!(profile.revision >= 1);
                match &profile.auth {
                    AuthMethod::Password { secret_ref } => {
                        prop_assert_eq!(
                            secret_ref.as_str(),
                            format!("keychain:macsftp:{}:password", profile.id.0)
                        );
                    }
                    AuthMethod::PrivateKey {
                        has_passphrase,
                        passphrase_ref,
                        ..
                    } => {
                        if let Some(secret_ref) = passphrase_ref {
                            prop_assert!(*has_passphrase);
                            prop_assert_eq!(
                                secret_ref.as_str(),
                                format!("keychain:macsftp:{}:passphrase", profile.id.0)
                            );
                        }
                    }
                    AuthMethod::KeyboardInteractive | AuthMethod::SshAgent { .. } => {}
                }
            }
        }

        cleanup_store_files(&path);
    }

    /// Regression for 236564f & 6d393b8: Debug formatting of credential update structs
    /// must never leak password, passphrase, private-key path, or agent socket path.
    #[test]
    fn fix_236564f_profile_auth_update_debug_never_leaks_secrets(
        secret in "[A-Za-z0-9!@#$%^&*]{8,24}",
        key_path in "/Users/[a-z]{4,10}/\\.ssh/id_[a-z]{4,10}",
        sock_path in "/tmp/agent-[a-z0-9]{6,12}\\.sock",
    ) {
        let rem = PrivateKeyPassphraseUpdate::Remember(secret.clone());
        let not_rem = PrivateKeyPassphraseUpdate::NotRemembered(secret.clone());
        let rem_dbg = format!("{rem:?}");
        let not_rem_dbg = format!("{not_rem:?}");
        prop_assert!(!rem_dbg.contains(&secret));
        prop_assert!(!not_rem_dbg.contains(&secret));

        let pw = ProfileAuthUpdate::Password {
            password: Some(secret.clone()),
        };
        let pw_dbg = format!("{pw:?}");
        prop_assert!(!pw_dbg.contains(&secret));

        let pk = ProfileAuthUpdate::PrivateKey {
            key_path: LocalPath::new(key_path.clone()),
            passphrase: PrivateKeyPassphraseUpdate::Remember(secret.clone()),
        };
        let pk_dbg = format!("{pk:?}");
        prop_assert!(!pk_dbg.contains(&secret));
        prop_assert!(!pk_dbg.contains(&key_path));

        let agent = ProfileAuthUpdate::SshAgent {
            socket_path: Some(LocalPath::new(sock_path.clone())),
        };
        let agent_dbg = format!("{agent:?}");
        prop_assert!(!agent_dbg.contains(&sock_path));
    }
}

#[derive(Debug, Clone)]
enum RecentOp {
    Upsert {
        host_idx: u8,
        port: u16,
        profile_id: Option<u64>,
        remote_path: String,
    },
    UpdatePath {
        host_idx: u8,
        port: u16,
        profile_id: Option<u64>,
        remote_path: String,
    },
    ForgetProfile(u64),
    ForgetFirst,
}

fn arb_recent_op() -> impl Strategy<Value = RecentOp> {
    let port = prop_oneof![Just(22u16), Just(2222u16)];
    let pid = prop_oneof![Just(None), (1u64..=3).prop_map(Some)];
    let rpath = prop_oneof![
        Just("/".to_string()),
        Just("/srv/app".to_string()),
        Just("/var/log".to_string()),
    ];
    prop_oneof![
        (0u8..25, port.clone(), pid.clone(), rpath.clone()).prop_map(
            |(host_idx, port, profile_id, remote_path)| RecentOp::Upsert {
                host_idx,
                port,
                profile_id,
                remote_path,
            }
        ),
        (0u8..5, port, pid, rpath).prop_map(|(host_idx, port, profile_id, remote_path)| {
            RecentOp::UpdatePath {
                host_idx,
                port,
                profile_id,
                remote_path,
            }
        }),
        (1u64..=3).prop_map(RecentOp::ForgetProfile),
        Just(RecentOp::ForgetFirst),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 40, failure_persistence: None, ..ProptestConfig::default() })]

    /// Regression for e5cdf08, 0bd731e, 6aa183c:
    /// - RecentsStore stays capped at MAX_ENTRIES with unique entry ids
    /// - forget_profile decouples every matching entry so none reference the deleted profile
    /// - Subsequent manual upsert deduplicates into the decoupled entry rather than duplicating it
    /// - update_last_remote_path updates only the matching endpoint's path
    #[test]
    fn fix_e5cdf08_0bd731e_6aa183c_recents_store_dedup_forget_profile_and_remote_path(
        ops in prop::collection::vec(arb_recent_op(), 1..30),
    ) {
        let path = unique_temp_json("recents");
        cleanup_store_files(&path);
        let mut store = RecentsStore::open_or_empty(path.clone());

        for (step, op) in ops.into_iter().enumerate() {
            match op {
                RecentOp::Upsert {
                    host_idx,
                    port,
                    profile_id,
                    remote_path,
                } => {
                    let host = format!("h{host_idx}.example.com");
                    store
                        .upsert(RecentEntryInput {
                            host: host.clone(),
                            port,
                            username: "alice".to_string(),
                            profile_id,
                            display_name: Some(format!("Server {host_idx}")),
                            last_remote_path: Some(remote_path.clone()),
                            last_connected_at: 1000 + step as u64,
                        })
                        .expect("upsert recent");
                    prop_assert_eq!(store.entries()[0].host.as_str(), host.as_str());
                    prop_assert_eq!(
                        store.entries()[0].last_remote_path.as_deref(),
                        Some(remote_path.as_str())
                    );
                }
                RecentOp::UpdatePath {
                    host_idx,
                    port,
                    profile_id,
                    remote_path,
                } => {
                    let endpoint = RecentEndpoint {
                        host: format!("h{host_idx}.example.com"),
                        port,
                        username: "alice".to_string(),
                        profile_id,
                    };
                    let _ = store
                        .update_last_remote_path(&endpoint, &remote_path)
                        .expect("update last remote path");
                    if let Some(found) = store.entries().iter().find(|e| e.matches_endpoint(&endpoint)) {
                        prop_assert_eq!(
                            found.last_remote_path.as_deref(),
                            Some(remote_path.as_str())
                        );
                    }
                }
                RecentOp::ForgetProfile(pid) => {
                    let had_profile_entries: Vec<(String, u16, String)> = store
                        .entries()
                        .iter()
                        .filter(|e| e.profile_id == Some(pid))
                        .map(|e| (e.host.clone(), e.port, e.username.clone()))
                        .collect();
                    let _ = store.forget_profile(pid).expect("forget profile");
                    prop_assert!(
                        store.entries().iter().all(|e| e.profile_id != Some(pid)),
                        "entries still referenced forgotten profile {pid}"
                    );
                    // Reconnecting manually to a forgotten profile's endpoint must dedup
                    if let Some((host, port, username)) = had_profile_entries.first() {
                        let count_before = store
                            .entries()
                            .iter()
                            .filter(|e| {
                                e.host == *host
                                    && e.port == *port
                                    && e.username == *username
                                    && e.profile_id.is_none()
                            })
                            .count();
                        store
                            .upsert(RecentEntryInput {
                                host: host.clone(),
                                port: *port,
                                username: username.clone(),
                                profile_id: None,
                                display_name: None,
                                last_remote_path: Some("/".to_string()),
                                last_connected_at: 2000 + step as u64,
                            })
                            .expect("manual upsert after forget_profile");
                        let count_after = store
                            .entries()
                            .iter()
                            .filter(|e| {
                                e.host == *host
                                    && e.port == *port
                                    && e.username == *username
                                    && e.profile_id.is_none()
                            })
                            .count();
                        prop_assert_eq!(count_after, count_before);
                    }
                }
                RecentOp::ForgetFirst => {
                    if let Some(first_id) = store.entries().first().map(|e| e.id) {
                        let removed = store.forget(first_id).expect("forget recent");
                        prop_assert!(removed);
                        prop_assert!(store.entries().iter().all(|e| e.id != first_id));
                    }
                }
            }

            prop_assert!(store.entries().len() <= RecentsStore::MAX_ENTRIES);
            let unique_ids: HashSet<u64> = store.entries().iter().map(|e| e.id).collect();
            prop_assert_eq!(unique_ids.len(), store.entries().len());
        }

        cleanup_store_files(&path);
    }

    /// Regression for ce4ece7 & f2a9ea0:
    /// AppConfig::sanitize is idempotent and rejects leading '-' flag injection
    /// and control/Bidi characters in external_editor and editor_rules.
    #[test]
    fn fix_ce4ece7_f2a9ea0_app_config_sanitize_idempotent_and_blocks_flag_injection(
        editor in prop::option::of(prop_oneof![
            Just("  Visual Studio Code  ".to_string()),
            Just("-a /bin/sh".to_string()),
            Just("   ".to_string()),
            Just("Code\u{202E}app".to_string()),
            Just("Code\0app".to_string()),
            "[A-Za-z0-9 .-]{0,16}",
        ]),
        rules in prop::collection::vec(
            (
                prop_oneof![
                    Just("*.rs".to_string()),
                    Just("".to_string()),
                    Just("bad\u{202E}.rs".to_string()),
                    "[a-z*.]{0,8}",
                ],
                prop_oneof![
                    Just("Zed".to_string()),
                    Just("-evil".to_string()),
                    Just("  ".to_string()),
                    Just("App\0".to_string()),
                    "[A-Za-z -]{0,10}",
                ],
            ),
            0..8,
        ),
    ) {
        let mut cfg = AppConfig {
            external_editor: editor,
            editor_rules: rules
                .into_iter()
                .map(|(pattern, app_name)| EditorRule { pattern, app_name })
                .collect(),
            ..AppConfig::default()
        };

        cfg.sanitize();
        let once = cfg.clone();
        cfg.sanitize();
        prop_assert_eq!(&cfg, &once, "AppConfig::sanitize must be idempotent");

        if let Some(ref ed) = cfg.external_editor {
            prop_assert!(!ed.is_empty());
            prop_assert!(!ed.starts_with('-'));
            prop_assert!(!ed.chars().any(is_bidi_or_control));
        }
        for rule in &cfg.editor_rules {
            let pat = rule.pattern.trim();
            let app = rule.app_name.trim();
            prop_assert!(!pat.is_empty());
            prop_assert!(!pat.chars().any(is_bidi_or_control));
            prop_assert!(!app.is_empty());
            prop_assert!(!app.starts_with('-'));
            prop_assert!(!app.chars().any(is_bidi_or_control));
        }
    }
}
