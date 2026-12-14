use std::hint::black_box;
use std::time::{Duration, Instant};

use macsftp_core::{
    AppState, ConflictPolicy, FileKind, FileSort, FileSortField, IdMatcher, LocalEntry, LocalPath,
    MetadataPolicy, PaneTabState, RemoteEventScope, RemotePath, RemoteScoped, SessionId,
    SortDirection, TabConnected, TabId, Timestamp, TransferDirection, TransferEndpoint,
    TransferEvent, TransferId, TransferJob, TransferPlan, TransferPlanId, TransferPlanProgress,
    TransferPlanSnapshot, TransferPlanState, TransferState, TransferStore, WindowEvent,
    is_bidi_or_control, is_valid_residual_temp_path, sort_entries,
};

fn measure<F: FnMut()>(name: &str, warmup: usize, iters: usize, ops_per_iter: usize, mut f: F) {
    for _ in 0..warmup {
        f();
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let start = Instant::now();
        f();
        samples.push(start.elapsed());
    }
    samples.sort();
    let median = samples[samples.len() / 2];
    let p95 = samples[(samples.len() * 95 / 100).min(samples.len() - 1)];
    let per_op_ns = median.as_nanos() as f64 / ops_per_iter.max(1) as f64;
    println!(
        "{name:<48} | median {:>9.3} ms | p95 {:>9.3} ms | {:>8.1} ns/op ({ops_per_iter} ops)",
        median.as_secs_f64() * 1000.0,
        p95.as_secs_f64() * 1000.0,
        per_op_ns,
    );
}

fn make_entries(count: usize, unicode: bool) -> Vec<LocalEntry> {
    (0..count)
        .map(|i| {
            // Deterministic pseudo-random permutation so input is unsorted
            let scrambled = (i.wrapping_mul(2654435761)) % count;
            let kind = if scrambled.is_multiple_of(10) {
                FileKind::Directory
            } else {
                FileKind::File
            };
            let name = if unicode && scrambled.is_multiple_of(3) {
                format!("文档_Übersicht_{scrambled:06}_αβγ.txt")
            } else if scrambled.is_multiple_of(2) {
                format!("File_{scrambled:06}.rs")
            } else {
                format!("file_{scrambled:06}.log")
            };
            LocalEntry {
                path: LocalPath::new(format!("/work/dir/{name}")),
                name,
                kind,
                size: Some((scrambled as u64) * 137),
                permissions: Some(0o644),
                modified_at: Some(Timestamp::from_secs_since_epoch(
                    1_700_000_000 + (scrambled as u64 * 7) % 100_000,
                )),
                link_target: None,
                is_hidden: false,
            }
        })
        .collect()
}

fn make_job(id: u64, state: TransferState, now: Timestamp) -> TransferJob {
    TransferJob {
        id: TransferId(id),
        direction: TransferDirection::Upload,
        source: TransferEndpoint::Local(LocalPath::new(format!("/tmp/src/file_{id}.bin"))),
        destination: TransferEndpoint::Remote(RemotePath::new(format!("/srv/dst/file_{id}.bin"))),
        state,
        metadata_policy: MetadataPolicy::default(),
        conflict_policy: ConflictPolicy::Ask,
        warnings: Vec::new(),
        created_at: now,
    }
}

fn build_single_plan_store(child_count: usize, now: Timestamp) -> (TransferStore, Vec<TransferId>) {
    let mut store = TransferStore::default();
    let plan_id = TransferPlanId(1);
    let root = make_job(1, TransferState::Planning, now);
    store.apply_event(
        &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot {
            plan: TransferPlan {
                id: plan_id,
                root_job_id: root.id,
                remote_connection_key: None,
                source_root: root.source.clone(),
                destination_root: root.destination.clone(),
                state: TransferPlanState::Planning,
                planned_count: 0,
                total_bytes: Some(0),
                child_jobs: Vec::new(),
                conflict_policy: ConflictPolicy::Ask,
            },
            root_job: root,
        })),
        now,
    );

    let mut ids = Vec::with_capacity(child_count);
    let mut next_id = 2u64;
    let mut planned = 0usize;
    while planned < child_count {
        let batch_len = (child_count - planned).min(128);
        let mut batch = Vec::with_capacity(batch_len);
        for _ in 0..batch_len {
            let id = next_id;
            next_id += 1;
            ids.push(TransferId(id));
            batch.push(make_job(id, TransferState::Queued, now));
        }
        planned += batch_len;
        store.apply_event(
            &TransferEvent::PlanProgress(TransferPlanProgress {
                plan_id,
                child_jobs: batch,
                planned_count: planned,
                total_bytes: Some((planned as u64) * 4096),
            }),
            now,
        );
    }
    store.apply_event(&TransferEvent::PlanCompleted { plan_id }, now);
    (store, ids)
}

fn build_interleaved_two_plan_store(
    per_plan: usize,
    now: Timestamp,
) -> (TransferStore, Vec<TransferId>, Vec<TransferId>) {
    let mut store = TransferStore::default();
    for p in 1..=2u64 {
        let root = make_job(p, TransferState::Planning, now);
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot {
                plan: TransferPlan {
                    id: TransferPlanId(p),
                    root_job_id: root.id,
                    remote_connection_key: None,
                    source_root: root.source.clone(),
                    destination_root: root.destination.clone(),
                    state: TransferPlanState::Planning,
                    planned_count: 0,
                    total_bytes: Some(0),
                    child_jobs: Vec::new(),
                    conflict_policy: ConflictPolicy::Ask,
                },
                root_job: root,
            })),
            now,
        );
    }

    let mut p1_ids = Vec::with_capacity(per_plan);
    let mut p2_ids = Vec::with_capacity(per_plan);
    let mut next_id = 3u64;
    let mut planned = 0usize;
    while planned < per_plan {
        let chunk = (per_plan - planned).min(64);
        let mut b1 = Vec::with_capacity(chunk);
        let mut b2 = Vec::with_capacity(chunk);
        for _ in 0..chunk {
            let id1 = next_id;
            next_id += 1;
            let id2 = next_id;
            next_id += 1;
            p1_ids.push(TransferId(id1));
            p2_ids.push(TransferId(id2));
            b1.push(make_job(id1, TransferState::Queued, now));
            b2.push(make_job(id2, TransferState::Queued, now));
        }
        planned += chunk;
        store.apply_event(
            &TransferEvent::PlanProgress(TransferPlanProgress {
                plan_id: TransferPlanId(1),
                child_jobs: b1,
                planned_count: planned,
                total_bytes: Some((planned as u64) * 4096),
            }),
            now,
        );
        store.apply_event(
            &TransferEvent::PlanProgress(TransferPlanProgress {
                plan_id: TransferPlanId(2),
                child_jobs: b2,
                planned_count: planned,
                total_bytes: Some((planned as u64) * 4096),
            }),
            now,
        );
    }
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
    (store, p1_ids, p2_ids)
}

/// Build `plan_count` plans that are still in `Planning` with their children
/// published. `visible_jobs()` then hides every child (one `IdMatcher` per
/// plan) and shows only the roots, which is the O(jobs x plans) worst case the
/// transfer drawer hits while a large directory tree is being enumerated.
///
/// `interleaved = true` gives each plan a sorted but gapped id sequence, so
/// `IdMatcher::new` falls back to `Sorted` (binary search per matcher); the
/// contiguous layout gets the `Contiguous` range fast path.
fn build_multi_plan_visible_store(
    plan_count: u64,
    per_plan: usize,
    interleaved: bool,
    now: Timestamp,
) -> TransferStore {
    let mut store = TransferStore::default();
    for p in 1..=plan_count {
        let root = make_job(p, TransferState::Planning, now);
        store.apply_event(
            &TransferEvent::PlanStarted(Box::new(TransferPlanSnapshot {
                plan: TransferPlan {
                    id: TransferPlanId(p),
                    root_job_id: root.id,
                    remote_connection_key: None,
                    source_root: root.source.clone(),
                    destination_root: root.destination.clone(),
                    state: TransferPlanState::Planning,
                    planned_count: 0,
                    total_bytes: Some(0),
                    child_jobs: Vec::new(),
                    conflict_policy: ConflictPolicy::Ask,
                },
                root_job: root,
            })),
            now,
        );
    }

    let first_child = plan_count + 1;
    for p in 0..plan_count {
        let mut batch = Vec::with_capacity(per_plan);
        for i in 0..per_plan {
            let id = if interleaved {
                first_child + (i as u64) * plan_count + p
            } else {
                first_child + p * (per_plan as u64) + i as u64
            };
            batch.push(make_job(id, TransferState::Queued, now));
        }
        store.apply_event(
            &TransferEvent::PlanProgress(TransferPlanProgress {
                plan_id: TransferPlanId(p + 1),
                child_jobs: batch,
                planned_count: per_plan,
                total_bytes: Some((per_plan as u64) * 4096),
            }),
            now,
        );
    }
    // Deliberately leave the plans in `Planning`: that is the state where every
    // plan contributes a hidden-child matcher instead of just one hidden root.
    store
}

fn main() {
    let now = Timestamp::from_secs_since_epoch(1_700_000_000);
    println!("=== macsftp-core release hot-path benchmarks ===");

    // 1. Directory sorting
    let ascii_10k = make_entries(10_000, false);
    let unicode_10k = make_entries(10_000, true);
    let ascii_50k = make_entries(50_000, false);

    let sort_name = FileSort::default();
    let sort_size = FileSort {
        field: FileSortField::Size,
        direction: SortDirection::Descending,
        directories_first: true,
    };
    let sort_mtime = FileSort {
        field: FileSortField::ModifiedAt,
        direction: SortDirection::Descending,
        directories_first: true,
    };

    measure("sort_entries 10k ASCII (Name)", 2, 11, 10_000, || {
        let mut v = ascii_10k.clone();
        sort_entries(&mut v, &sort_name);
        black_box(v);
    });
    measure("sort_entries 10k Unicode (Name)", 2, 11, 10_000, || {
        let mut v = unicode_10k.clone();
        sort_entries(&mut v, &sort_name);
        black_box(v);
    });
    measure("sort_entries 50k ASCII (Name)", 1, 7, 50_000, || {
        let mut v = ascii_50k.clone();
        sort_entries(&mut v, &sort_name);
        black_box(v);
    });
    measure("sort_entries 10k ASCII (Size)", 2, 11, 10_000, || {
        let mut v = ascii_10k.clone();
        sort_entries(&mut v, &sort_size);
        black_box(v);
    });
    measure("sort_entries 10k ASCII (ModifiedAt)", 2, 11, 10_000, || {
        let mut v = ascii_10k.clone();
        sort_entries(&mut v, &sort_mtime);
        black_box(v);
    });

    // 2. TransferStore planning, completion, visible_jobs, cancel, clear
    measure(
        "TransferStore plan 10k (batches of 128)",
        1,
        7,
        10_000,
        || {
            let (store, _) = build_single_plan_store(10_000, now);
            black_box(store);
        },
    );

    let (base_2k, ids_2k) = build_single_plan_store(2_000, now);
    measure("TransferStore complete 2k contiguous", 1, 9, 2_000, || {
        let mut store = base_2k.clone();
        for &id in &ids_2k {
            store.apply_event(&TransferEvent::Completed { transfer_id: id }, now);
        }
        black_box(store);
    });

    let (base_10k, ids_10k) = build_single_plan_store(10_000, now);
    measure(
        "TransferStore complete 10k contiguous",
        1,
        5,
        10_000,
        || {
            let mut store = base_10k.clone();
            for &id in &ids_10k {
                store.apply_event(&TransferEvent::Completed { transfer_id: id }, now);
            }
            black_box(store);
        },
    );

    let (inter_2k, p1_ids, p2_ids) = build_interleaved_two_plan_store(1_000, now);
    measure(
        "TransferStore complete 2k INTERLEAVED (2 plans)",
        1,
        5,
        2_000,
        || {
            let mut store = inter_2k.clone();
            for (&id1, &id2) in p1_ids.iter().zip(p2_ids.iter()) {
                store.apply_event(&TransferEvent::Completed { transfer_id: id1 }, now);
                store.apply_event(&TransferEvent::Completed { transfer_id: id2 }, now);
            }
            black_box(store);
        },
    );

    measure(
        "TransferStore visible_jobs() on 10k (1 plan)",
        2,
        15,
        10_000,
        || {
            let visible = base_10k.visible_jobs();
            black_box(visible.len());
        },
    );

    // 2b. visible_jobs() with many plans: one IdMatcher per plan, scanned for
    // every job. 20 plans x 500 children = 10k child jobs.
    const PLAN_COUNT: u64 = 20;
    const PER_PLAN: usize = 500;
    let many_contiguous = build_multi_plan_visible_store(PLAN_COUNT, PER_PLAN, false, now);
    let many_interleaved = build_multi_plan_visible_store(PLAN_COUNT, PER_PLAN, true, now);
    measure(
        "visible_jobs 10k / 20 plans (contiguous ids)",
        2,
        11,
        10_000,
        || {
            let visible = many_contiguous.visible_jobs();
            black_box(visible.len());
        },
    );
    measure(
        "visible_jobs 10k / 20 plans (INTERLEAVED ids)",
        2,
        11,
        10_000,
        || {
            let visible = many_interleaved.visible_jobs();
            black_box(visible.len());
        },
    );
    // Synthetic but reachable state (all store fields are public): unsorted
    // child_jobs force `IdMatcher::new` to rebuild a HashSet per plan per call.
    let mut many_unsorted = many_interleaved.clone();
    for plan in &mut many_unsorted.plans {
        plan.child_jobs.reverse();
    }
    measure(
        "visible_jobs 10k / 20 plans (UNSORTED child_jobs)",
        2,
        11,
        10_000,
        || {
            let visible = many_unsorted.visible_jobs();
            black_box(visible.len());
        },
    );
    measure(
        "visible_jobs 10k / 20 plans x60 (frame loop)",
        1,
        5,
        60,
        || {
            for _ in 0..60 {
                let visible = many_interleaved.visible_jobs();
                black_box(visible.len());
            }
        },
    );

    measure("TransferStore PlanCancelled on 10k", 1, 7, 10_000, || {
        let mut store = base_10k.clone();
        store.apply_event(
            &TransferEvent::PlanCancelled {
                plan_id: TransferPlanId(1),
            },
            now,
        );
        black_box(store);
    });

    let mut completed_10k = base_10k.clone();
    for &id in &ids_10k {
        completed_10k.apply_event(&TransferEvent::Completed { transfer_id: id }, now);
    }
    measure(
        "TransferStore clear_terminal() on 10k",
        1,
        9,
        10_000,
        || {
            let mut store = completed_10k.clone();
            let changed = store.clear_terminal();
            black_box(changed);
        },
    );

    // 3. IdMatcher
    let sorted_gapped: Vec<TransferId> = (0..10_000u64).map(|i| TransferId(i * 2)).collect();
    let unsorted_ids: Vec<TransferId> = (0..10_000u64)
        .map(|i| TransferId((i.wrapping_mul(2654435761)) % 20_000))
        .collect();
    measure(
        "IdMatcher::new + 10k contains (contiguous)",
        2,
        15,
        10_000,
        || {
            let m = IdMatcher::new(&ids_10k);
            let mut hits = 0usize;
            for &id in &ids_10k {
                if m.contains(id) {
                    hits += 1;
                }
            }
            black_box(hits);
        },
    );
    measure(
        "IdMatcher::new + 10k contains (sorted gap)",
        2,
        15,
        10_000,
        || {
            let m = IdMatcher::new(&sorted_gapped);
            let mut hits = 0usize;
            for &id in &sorted_gapped {
                if m.contains(id) {
                    hits += 1;
                }
            }
            black_box(hits);
        },
    );
    measure(
        "IdMatcher::new + 10k contains (unsorted)",
        2,
        15,
        10_000,
        || {
            let m = IdMatcher::new(&unsorted_ids);
            let mut hits = 0usize;
            for &id in &unsorted_ids {
                if m.contains(id) {
                    hits += 1;
                }
            }
            black_box(hits);
        },
    );

    // 4. Path & security validation hot paths
    let base_link = RemotePath::new("/srv/releases/2026/app/current");
    measure(
        "RemotePath::resolve_link_target x10k",
        2,
        15,
        10_000,
        || {
            let mut len = 0usize;
            for i in 0..10_000usize {
                let p = base_link.resolve_link_target(if i.is_multiple_of(2) {
                    "../shared/config/app.toml"
                } else {
                    "/opt/app/./bin/../lib/core.so"
                });
                len += p.as_str().len();
            }
            black_box(len);
        },
    );

    let temp_paths: Vec<String> = (0..10_000)
        .map(|i| format!("/srv/uploads/dir/sub/.archive_{i}.tar.gz.macsftp-part-{i}"))
        .collect();
    measure("is_valid_residual_temp_path x10k", 2, 15, 10_000, || {
        let mut ok = 0usize;
        for p in &temp_paths {
            if is_valid_residual_temp_path(p) {
                ok += 1;
            }
        }
        black_box(ok);
    });

    measure(
        "is_bidi_or_control scan 10k filenames",
        2,
        15,
        10_000,
        || {
            let mut bad = 0usize;
            for e in &ascii_10k {
                if e.name.chars().any(is_bidi_or_control) {
                    bad += 1;
                }
            }
            black_box(bad);
        },
    );

    // 5. Stale event guard
    let mut app = AppState::new();
    for i in 1..=20u64 {
        let mut tab = PaneTabState::new_remote(TabId(i), format!("Tab {i}"), false);
        tab.begin_connect(SessionId(i));
        tab.complete_connect(SessionId(i), now);
        if i <= 10 {
            app.left.open_tab(tab);
        } else {
            app.right.open_tab(tab);
        }
    }
    let live_event = WindowEvent::TabConnected(RemoteScoped::new(
        RemoteEventScope::new(TabId(20), SessionId(20), 1),
        TabConnected {
            remote_root: RemotePath::new("/"),
        },
    ));
    let stale_event = WindowEvent::TabConnected(RemoteScoped::new(
        RemoteEventScope::new(TabId(20), SessionId(20), 0),
        TabConnected {
            remote_root: RemotePath::new("/"),
        },
    ));
    measure(
        "AppState::should_accept_event x10k (20 tabs)",
        2,
        15,
        10_000,
        || {
            let mut accepted = 0usize;
            for i in 0..10_000usize {
                let evt = if i.is_multiple_of(2) {
                    &live_event
                } else {
                    &stale_event
                };
                if app.should_accept_event(evt) {
                    accepted += 1;
                }
            }
            black_box(accepted);
        },
    );

    let _ = Duration::ZERO;
}
