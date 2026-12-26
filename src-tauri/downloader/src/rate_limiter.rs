use governor::{DefaultDirectRateLimiter, Quota, RateLimiter};
use std::num::NonZeroU32;
use std::sync::{Arc, RwLock};

/// Cap burst size so high limits (e.g. 10 MB/s) don't dump megabytes at t=0
/// while keeping small limits (e.g. 500 B/s) accurate.
const MAX_BURST_BYTES: u32 = 64 * 1024; // 64 KiB
#[derive(Debug)]
struct LimiterInner {
    limiter: DefaultDirectRateLimiter,
    burst: u32,
    rate: u64,
}

#[derive(Clone, Default, Debug)]
pub struct BandwidthLimiter {
    inner: Arc<RwLock<Option<Arc<LimiterInner>>>>,
}

impl BandwidthLimiter {
    pub fn unlimited() -> Self {
        Self::default()
    }

    pub fn new(bytes_per_sec: Option<u64>) -> Self {
        let this = Self::default();
        this.set_limit(bytes_per_sec);
        this
    }

    pub fn get_limit(&self) -> Option<u64> {
        self.inner.read().unwrap().as_ref().map(|inner| inner.rate)
    }

    /// Dynamically update the rate limit from `&self`.
    /// `None` or `Some(0)` disables throttling (unlimited).
    pub fn set_limit(&self, bytes_per_sec: Option<u64>) {
        let next = match bytes_per_sec {
            None | Some(0) => None,
            Some(bps) => {
                let rate = bps.min(u32::MAX as u64) as u32;
                let burst = rate.min(MAX_BURST_BYTES);
                let quota = Quota::per_second(NonZeroU32::new(rate).unwrap())
                    .allow_burst(NonZeroU32::new(burst).unwrap());
                Some(Arc::new(LimiterInner {
                    limiter: RateLimiter::direct(quota),
                    burst,
                    rate: rate as u64,
                }))
            }
        };

        *self.inner.write().unwrap() = next;
    }

    /// Waits until `bytes` are permitted by the limiter.
    /// Returns immediately with zero GCRA work when unlimited.
    pub async fn acquire(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }

        // Clone the Arc and drop the RwLock guard immediately before any `.await`!
        let current = self.inner.read().unwrap().clone();
        let Some(inner) = current else {
            return;
        };

        let mut remaining = bytes;
        while remaining > 0 {
            let take = remaining.min(inner.burst as usize) as u32;
            let cells = NonZeroU32::new(take).unwrap();
            let _ = inner.limiter.until_n_ready(cells).await;
            remaining -= take as usize;
        }
    }
}
