//! Standalone bench for the per-frame file-list index derivation.
//!
//! `visible_entries.rs` is a pure module (only `macsftp_core` types), so it is
//! included directly instead of linking the whole GPUI application.
//! `harness = false`: timings come from the same `measure` helper as the core
//! `hot_paths` bench, so numbers are directly comparable.
//!
//! Every measured call goes through `black_box(&entries)` and consumes the
//! whole returned `Vec` through `black_box`, otherwise LLVM hoists the pure
//! loop out of the 60-frame repetition and reports a constant-folded time.

use std::hint::black_box;
use std::time::Instant;

#[allow(dead_code, unused_imports)]
#[path = "../src/workspace/visible_entries.rs"]
mod visible_entries;

use macsftp_core::{FileKind, LocalEntry, LocalPath};
use visible_entries::{
    count_visible_local, visible_counts_local, visible_local_indices, visible_local_indices_window,
};

const ENTRY_COUNT: usize = 50_000;
const VISIBLE_ROWS: usize = 60;
const FRAMES: usize = 60;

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
        "{name:<64} | median {:>9.3} ms | p95 {:>9.3} ms | {:>10.1} ns/op ({ops_per_iter} ops)",
        median.as_secs_f64() * 1000.0,
        p95.as_secs_f64() * 1000.0,
        per_op_ns,
    );
}

/// What the `uniform_list` closure does with the index map: look up the
/// on-screen rows. Consuming the values forces the Vec to really exist.
fn frame_work(indices: &[usize], rows: usize) -> usize {
    let mut acc = 0usize;
    for offset in 0..rows {
        acc = acc.wrapping_add(indices.get(offset).copied().unwrap_or(0));
    }
    acc
}

fn make_entries() -> Vec<LocalEntry> {
    (0..ENTRY_COUNT)
        .map(|i| {
            // Default app config hides dotfiles, so ~10% of rows are filtered.
            let name = if i % 10 == 0 {
                format!(".hidden-{i:06}.txt")
            } else {
                format!("file-{i:06}.txt")
            };
            LocalEntry {
                path: LocalPath::new(format!("/work/dir/{name}")),
                name,
                kind: FileKind::File,
                size: Some(i as u64),
                permissions: Some(0o644),
                modified_at: None,
                link_target: None,
                is_hidden: false,
            }
        })
        .collect()
}

fn main() {
    let entries = make_entries();
    let visible = visible_local_indices(&entries, false, "");
    assert_eq!(visible.len(), ENTRY_COUNT - ENTRY_COUNT / 10);

    println!("=== macsftp-app release visible-index benchmarks ===");
    println!(
        "entries={ENTRY_COUNT} visible={} rows={VISIBLE_ROWS} frames={FRAMES}",
        visible.len()
    );

    // One full derivation: the old `visible_indices()` allocates a
    // `Vec<usize>` with capacity = entries.len() (50_000 * 8 = 400_000 B).
    measure(
        "visible_indices 50k (default: hidden filter)",
        2,
        11,
        ENTRY_COUNT,
        || {
            // Keep this case byte-for-byte equivalent to the pre-change
            // baseline so the [profile.release] effect is measurable here.
            let indices = black_box(visible_local_indices(&entries, false, ""));
            black_box(indices.len());
        },
    );

    // The per-frame cost of the old render path: the whole 50k index map is
    // rebuilt on every frame even though only ~60 rows are on screen.
    measure(
        "visible_indices 50k / 60 rows x 60 frames (BEFORE: full Vec)",
        1,
        7,
        FRAMES,
        || {
            for _ in 0..FRAMES {
                let indices = visible_local_indices(black_box(&entries), false, "");
                black_box(frame_work(black_box(&indices), VISIBLE_ROWS));
            }
        },
    );

    // AFTER: only the on-screen rows are materialised each frame.
    let window = 0..VISIBLE_ROWS;
    let expected = visible_local_indices_window(&entries, false, "", window.clone());
    assert_eq!(
        expected,
        visible[..VISIBLE_ROWS.min(visible.len())],
        "window must equal the head of the full projection"
    );
    measure(
        "visible_indices_window 50k / 60 rows x 60 frames (AFTER)",
        2,
        11,
        FRAMES,
        || {
            for _ in 0..FRAMES {
                let indices =
                    visible_local_indices_window(black_box(&entries), false, "", window.clone());
                black_box(frame_work(black_box(&indices), VISIBLE_ROWS));
            }
        },
    );

    // Guard against constant folding: a different window on every frame.
    measure(
        "visible_indices_window 50k / 60 rows x 60 frames (varying window)",
        2,
        11,
        FRAMES,
        || {
            for frame in 0..FRAMES {
                let start = (frame % 8) * 3;
                let indices = visible_local_indices_window(
                    black_box(&entries),
                    false,
                    "",
                    black_box(start..start + VISIBLE_ROWS),
                );
                black_box(frame_work(black_box(&indices), VISIBLE_ROWS));
            }
        },
    );

    // Worst case for a window scan: scrolled near the bottom of a 50k list.
    // Still no full-listing allocation, but the scan has to walk to row 40k.
    let scrolled = 40_000..40_000 + VISIBLE_ROWS;
    measure(
        "visible_indices_window 50k / scrolled 40k x 60 frames",
        2,
        11,
        FRAMES,
        || {
            for _ in 0..FRAMES {
                let indices =
                    visible_local_indices_window(black_box(&entries), false, "", scrolled.clone());
                black_box(frame_work(black_box(&indices), VISIBLE_ROWS));
            }
        },
    );

    // (a) The two counts `render_pane` needs, scanned separately vs. merged.
    let query = "file-000";
    measure(
        "counts 50k x 60 frames (BEFORE: 2 full scans)",
        1,
        7,
        FRAMES,
        || {
            for _ in 0..FRAMES {
                black_box(count_visible_local(black_box(&entries), false, query));
                black_box(count_visible_local(black_box(&entries), false, ""));
            }
        },
    );
    let merged = visible_counts_local(&entries, false, query);
    assert_eq!(
        merged.with_query,
        count_visible_local(&entries, false, query)
    );
    assert_eq!(
        merged.after_hidden,
        count_visible_local(&entries, false, "")
    );
    measure(
        "counts 50k x 60 frames (AFTER: 1 merged scan)",
        1,
        7,
        FRAMES,
        || {
            for _ in 0..FRAMES {
                black_box(visible_counts_local(black_box(&entries), false, query));
            }
        },
    );
}
