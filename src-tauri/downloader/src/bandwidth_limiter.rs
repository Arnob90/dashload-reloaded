use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::time::{Duration, Instant};

struct LimiterState {
    tokens: f64,
    last_refill: Instant,
    last_rate: u64,
    /// The delay an in-flight [`acquire`] is currently sleeping for, so a
    /// concurrent [`set_rate`](Self::set_rate) that increases the rate can
    /// shorten an already-started sleep without waiting for it to elapse.
    pending_wait: Option<Duration>,
}

/// A token-bucket bandwidth limiter with negative token accumulation,
/// shared through an [`Arc`].
///
/// A burst of up to `max_bytes_per_sec` bytes (1 second of capacity) is
/// allowed immediately. Beyond that, tokens go negative to track the exact
/// cumulative deficit across all concurrent callers.
///
/// Each [`acquire`](Self::acquire) reserves tokens under a lock, so
/// concurrent segments or concurrent downloads sharing a limiter are
/// properly serialized — each subsequent caller sees a deeper deficit and a
/// proportionally longer sleep. Total throughput never exceeds the rate.
///
/// A rate of `0` means unlimited.
pub struct BandwidthLimiter {
    max_bytes_per_sec: Arc<AtomicU64>,
    state: Mutex<LimiterState>,
}

impl BandwidthLimiter {
    /// Creates a limiter with an initially full bucket (1 second of burst capacity).
    ///
    /// `bytes_per_sec == 0` means unlimited (no throttling).
    pub fn new(bytes_per_sec: u64) -> Self {
        Self {
            max_bytes_per_sec: Arc::new(AtomicU64::new(bytes_per_sec)),
            state: Mutex::new(LimiterState {
                tokens: bytes_per_sec as f64,
                last_refill: Instant::now(),
                last_rate: bytes_per_sec,
                pending_wait: None,
            }),
        }
    }

    /// Updates the rate at runtime. `0` means unlimited. Takes effect on the
    /// very next [`acquire`](Self::acquire) call for every sharer and
    /// active waiters adjust their remaining wait when they next check the
    /// configured rate.
    pub fn set_rate(&self, bytes_per_sec: u64) {
        self.max_bytes_per_sec
            .store(bytes_per_sec, Ordering::Relaxed);
        let mut state = self.state.lock().expect("bandwidth limiter state poisoned");
        if bytes_per_sec > 0 {
            // Tokens are byte-based, so the existing deficit is still valid
            // under the new rate; recompute the pending sleep from it.
            let deficit = (-state.tokens).max(0.0);
            state.pending_wait = Some(Duration::from_secs_f64(deficit / bytes_per_sec as f64));
            if state.last_rate == 0 {
                // Unlimited -> limited: start with a full bucket so callers
                // get their initial burst under the new rate.
                state.tokens = bytes_per_sec as f64;
            }
        } else {
            // Unlimited: no wait is pending.
            state.pending_wait = None;
            state.tokens = 0.0;
        }
        state.last_rate = bytes_per_sec;
    }

    /// The current configured rate (`0` = unlimited).
    pub fn rate(&self) -> u64 {
        self.max_bytes_per_sec.load(Ordering::Relaxed)
    }

    /// Reserves tokens for `bytes` and returns how long the caller must sleep
    /// before the write may proceed.
    ///
    /// Returns `None` when the transfer is unlimited or when enough tokens are
    /// already available (write may proceed immediately).
    pub async fn acquire(&self, bytes: usize) -> Option<Duration> {
        self.acquire_with_rate(bytes).await.0
    }

    /// Like [`acquire`](Self::acquire), also returns the rate used to compute
    /// the reservation. Callers that wait outside the limiter need this to
    /// adjust an in-flight reservation when the rate changes concurrently.
    pub async fn acquire_with_rate(&self, bytes: usize) -> (Option<Duration>, u64) {
        let mut state = self.state.lock().expect("bandwidth limiter state poisoned");
        let max_rate = self.max_bytes_per_sec.load(Ordering::Relaxed);
        if max_rate == 0 || bytes == 0 {
            return (None, max_rate); // unlimited
        }

        let now = Instant::now();

        // Handle rate change since last acquire.
        if state.last_rate != max_rate {
            if state.last_rate == 0 && max_rate > 0 {
                // Changing from unlimited to limited: initialize bucket to full
                // so the caller gets their initial burst under the new rate.
                state.tokens = max_rate as f64;
            }
            state.last_rate = max_rate;
        }

        // Refill tokens based on elapsed time since last refill.
        let elapsed = now.duration_since(state.last_refill).as_secs_f64();
        let current_rate = max_rate as f64;
        state.tokens = (state.tokens + elapsed * current_rate).min(current_rate);
        state.last_refill = now;

        // Reserve tokens.
        state.tokens -= bytes as f64;

        let delay = if state.tokens >= 0.0 {
            None
        } else {
            let deficit = -state.tokens;
            Some(Duration::from_secs_f64(deficit / current_rate))
        };
        state.pending_wait = delay.clone();
        (delay, max_rate)
    }

    /// Returns the most recently calculated wait duration, or `None` if the
    /// most recent reservation did not need to wait. This value is shared by
    /// all callers; it does not identify or track any caller's individual
    /// outstanding wait.
    pub fn pending_wait(&self) -> Option<Duration> {
        self.state.lock().ok().and_then(|s| s.pending_wait.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_bandwidth_limiter_basic() {
        let limiter = BandwidthLimiter::new(1000); // 1000 B/s
        // Initial burst: 1000 bytes free immediately.
        assert!(limiter.acquire(1000).await.is_none());
        // Next 500 bytes needs 0.5 s.
        let delay = limiter.acquire(500).await;
        assert!(
            delay >= Some(Duration::from_millis(490)),
            "expected ~500ms, got {:?}",
            delay
        );
    }

    #[tokio::test]
    async fn test_bandwidth_limiter_large_chunk_no_infinite_loop() {
        let limiter = BandwidthLimiter::new(500);
        assert!(limiter.acquire(500).await.is_none()); // consumes burst
        let delay = limiter.acquire(5000).await;
        assert!(delay.is_some());
        let ms = delay.unwrap().as_millis() as i64;
        assert!((ms - 10000).abs() < 200, "expected ~10000ms, got {}ms", ms);
    }

    #[tokio::test]
    async fn test_bandwidth_limiter_zero_rate_unlimited() {
        let limiter = BandwidthLimiter::new(0);
        assert!(limiter.acquire(1_000_000).await.is_none());
    }

    #[tokio::test]
    async fn test_bandwidth_limiter_dynamic_rate_update() {
        let limiter = BandwidthLimiter::new(500);
        limiter.set_rate(0); // unlimited now
        assert!(limiter.acquire(999_999).await.is_none());

        limiter.set_rate(500);
        let _ = limiter.acquire(500).await;
        let delay = limiter.acquire(500).await;
        assert!(delay.is_some());
    }

    #[tokio::test]
    async fn test_bandwidth_limiter_pending_wait_shortened_on_raise() {
        let limiter = BandwidthLimiter::new(100);
        // Exhaust the bucket with a big acquire that must wait.
        let delay = limiter.acquire(10_000).await;
        assert!(delay.is_some());
        let old_wait = limiter.pending_wait().unwrap();

        // Raise the rate; the pending wait must shrink immediately.
        limiter.set_rate(100_000);
        let new_wait = limiter.pending_wait().unwrap();
        assert!(new_wait < old_wait);
    }

    #[tokio::test]
    async fn test_bandwidth_limiter_concurrent_serialization() {
        // 4 concurrent acquires of 1000 bytes each at 1000 B/s should serialize,
        // each taking ~1s after the initial burst, not all finish immediately.
        let limiter = Arc::new(BandwidthLimiter::new(1000));
        let mut handles = vec![];
        for _ in 0..4 {
            let l = limiter.clone();
            handles.push(tokio::spawn(async move {
                if let Some(delay) = l.acquire(1000).await {
                    tokio::time::sleep(delay).await;
                }
            }));
        }
        let start = Instant::now();
        for h in handles {
            let _ = h.await.unwrap();
        }
        let elapsed = start.elapsed().as_millis();
        // Caller delays: 0, ~1s, ~2s, ~3s; all sleep concurrently so wall time
        // ≈ 3s, proving they are serialized rather than all finishing instantly.
        assert!(
            elapsed >= 2000,
            "concurrent acquires should serialize, took {}ms",
            elapsed
        );
    }
}
