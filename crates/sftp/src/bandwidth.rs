//! Process-wide dynamic upload and download bandwidth limiter (ADR-0009).
//!
//! Uses two independent cooperative async token buckets (`upload` and `download`)
//! backed by `AtomicU64` rates (`0` = unlimited lock-free fast path). Every
//! `acquire` call selects against the job's `CancellationToken` and a live
//! rate-change `Notify`, so pausing, cancelling, or raising a limit wakes
//! waiting workers immediately.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use macsftp_core::TransferBandwidthLimits;
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Which directional bucket a network payload operation charges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BandwidthDirection {
    Upload,
    Download,
}

struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

struct TokenBucket {
    /// Bytes per second; `0` means unlimited.
    rate_bytes_per_sec: AtomicU64,
    state: Mutex<BucketState>,
    rate_changed: Notify,
}

impl TokenBucket {
    fn new(rate_bytes_per_sec: u64) -> Self {
        Self {
            rate_bytes_per_sec: AtomicU64::new(rate_bytes_per_sec),
            state: Mutex::new(BucketState {
                tokens: 0.0,
                last_refill: Instant::now(),
            }),
            rate_changed: Notify::new(),
        }
    }

    fn set_rate(&self, rate_bytes_per_sec: u64) {
        self.rate_bytes_per_sec
            .store(rate_bytes_per_sec, Ordering::Relaxed);
        self.rate_changed.notify_waiters();
    }

    #[cfg(test)]
    fn rate(&self) -> u64 {
        self.rate_bytes_per_sec.load(Ordering::Relaxed)
    }

    async fn acquire(&self, bytes: u64, cancel: &CancellationToken) -> Result<(), ()> {
        if bytes == 0 || self.rate_bytes_per_sec.load(Ordering::Relaxed) == 0 {
            return Ok(());
        }

        loop {
            let rate = self.rate_bytes_per_sec.load(Ordering::Relaxed);
            if rate == 0 {
                return Ok(());
            }
            if cancel.is_cancelled() {
                return Err(());
            }

            let wait_duration = {
                let mut state = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now.duration_since(state.last_refill).as_secs_f64();
                state.last_refill = now;

                // Cap burst to 1 second of the configured rate (with a small floor)
                // so idle periods do not accumulate unbounded credit.
                let burst = (rate as f64).max(65_536.0);
                state.tokens = (state.tokens + elapsed * rate as f64).min(burst);

                if state.tokens >= 0.0 {
                    state.tokens -= bytes as f64;
                    return Ok(());
                }
                let deficit = -state.tokens;
                Duration::from_secs_f64((deficit / rate as f64).clamp(0.001, 0.25))
            };

            let notified = self.rate_changed.notified();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(()),
                _ = notified => {}
                _ = tokio::time::sleep(wait_duration) => {}
            }
        }
    }
}

/// Shared process-wide bandwidth limiter with independent upload/download caps.
pub(crate) struct BandwidthLimiter {
    upload: TokenBucket,
    download: TokenBucket,
}

impl BandwidthLimiter {
    pub(crate) fn new(limits: TransferBandwidthLimits) -> Self {
        Self {
            upload: TokenBucket::new(limits.upload_bytes_per_sec.unwrap_or(0)),
            download: TokenBucket::new(limits.download_bytes_per_sec.unwrap_or(0)),
        }
    }

    pub(crate) fn unlimited() -> Self {
        Self::new(TransferBandwidthLimits::default())
    }

    pub(crate) fn set_limits(&self, limits: TransferBandwidthLimits) {
        self.upload
            .set_rate(limits.upload_bytes_per_sec.unwrap_or(0));
        self.download
            .set_rate(limits.download_bytes_per_sec.unwrap_or(0));
    }

    #[cfg(test)]
    pub(crate) fn limits(&self) -> TransferBandwidthLimits {
        let upload = self.upload.rate();
        let download = self.download.rate();
        TransferBandwidthLimits {
            upload_bytes_per_sec: (upload > 0).then_some(upload),
            download_bytes_per_sec: (download > 0).then_some(download),
        }
    }

    /// Charge `bytes` against `direction`, waiting cooperatively if the bucket
    /// is in debt. Returns `Err(())` immediately if `cancel` is triggered.
    pub(crate) async fn acquire(
        &self,
        direction: BandwidthDirection,
        bytes: u64,
        cancel: &CancellationToken,
    ) -> Result<(), ()> {
        match direction {
            BandwidthDirection::Upload => self.upload.acquire(bytes, cancel).await,
            BandwidthDirection::Download => self.download.acquire(bytes, cancel).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use macsftp_core::TransferBandwidthLimits;
    use tokio::time::Instant;
    use tokio_util::sync::CancellationToken;

    use super::{BandwidthDirection, BandwidthLimiter};

    #[tokio::test]
    async fn unlimited_fast_path_returns_immediately() {
        let limiter = BandwidthLimiter::unlimited();
        let cancel = CancellationToken::new();
        let start = Instant::now();
        for _ in 0..100 {
            limiter
                .acquire(BandwidthDirection::Upload, 256 * 1024, &cancel)
                .await
                .expect("unlimited upload succeeds");
            limiter
                .acquire(BandwidthDirection::Download, 256 * 1024, &cancel)
                .await
                .expect("unlimited download succeeds");
        }
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn upload_and_download_buckets_are_independent() {
        let limiter = BandwidthLimiter::new(TransferBandwidthLimits {
            upload_bytes_per_sec: Some(20_000),
            download_bytes_per_sec: None,
        });
        let cancel = CancellationToken::new();

        // First upload consumes debt; second upload must wait ~100ms.
        limiter
            .acquire(BandwidthDirection::Upload, 4_000, &cancel)
            .await
            .expect("first upload chunk");

        // Download remains unlimited and completes immediately even while upload is in debt.
        let dl_start = Instant::now();
        limiter
            .acquire(BandwidthDirection::Download, 1_000_000, &cancel)
            .await
            .expect("unlimited download chunk");
        assert!(dl_start.elapsed() < Duration::from_millis(20));

        let ul_start = Instant::now();
        limiter
            .acquire(BandwidthDirection::Upload, 4_000, &cancel)
            .await
            .expect("second upload chunk");
        assert!(
            ul_start.elapsed() >= Duration::from_millis(120),
            "throttled upload should pace according to rate, elapsed {:?}",
            ul_start.elapsed()
        );
    }

    #[tokio::test]
    async fn cancellation_and_live_limit_removal_interrupt_wait_immediately() {
        let limiter = Arc::new(BandwidthLimiter::new(TransferBandwidthLimits {
            upload_bytes_per_sec: Some(1_000),
            download_bytes_per_sec: Some(1_000),
        }));

        // 1. Cancellation wakes a blocked acquire immediately.
        let cancel = CancellationToken::new();
        limiter
            .acquire(BandwidthDirection::Upload, 50_000, &cancel)
            .await
            .expect("put upload bucket into large debt");
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_clone.cancel();
        });
        let start = Instant::now();
        assert!(
            limiter
                .acquire(BandwidthDirection::Upload, 1_000, &cancel)
                .await
                .is_err(),
            "cancelled acquire must return Err(())"
        );
        assert!(start.elapsed() < Duration::from_millis(200));

        // 2. Raising limit to unlimited wakes a blocked acquire immediately.
        let active = CancellationToken::new();
        limiter
            .acquire(BandwidthDirection::Download, 50_000, &active)
            .await
            .expect("put download bucket into large debt");
        let limiter_clone = Arc::clone(&limiter);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            limiter_clone.set_limits(TransferBandwidthLimits::default());
        });
        let start = Instant::now();
        limiter
            .acquire(BandwidthDirection::Download, 1_000, &active)
            .await
            .expect("clearing limit must wake blocked acquire");
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(limiter.limits(), TransferBandwidthLimits::default());
    }
}
