use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant};
use std::sync::atomic::{AtomicU64, Ordering};

pub struct BandwidthLimiter {
    max_bytes_per_sec: Arc<AtomicU64>,
    tokens: Mutex<f64>,
    last_refill: Mutex<Instant>,
}

impl BandwidthLimiter {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self {
            max_bytes_per_sec: Arc::new(AtomicU64::new(bytes_per_sec)),
            tokens: Mutex::new(bytes_per_sec as f64),
            last_refill: Mutex::new(Instant::now()),
        }
    }

    pub fn set_rate(&self, bytes_per_sec: u64) {
        self.max_bytes_per_sec.store(bytes_per_sec, Ordering::Relaxed);
    }

    pub async fn acquire(&self, bytes: usize) {
        let max_rate = self.max_bytes_per_sec.load(Ordering::Relaxed);
        if max_rate == 0 {
            return;
        }

        let bytes_f = bytes as f64;
        let capacity = max_rate as f64;

        let sleep_duration = {
            let mut tokens = self.tokens.lock().await;
            let mut last_refill = self.last_refill.lock().await;

            let now = Instant::now();
            let elapsed = now.duration_since(*last_refill).as_secs_f64();
            *tokens = (*tokens + elapsed * max_rate as f64).min(capacity);
            *last_refill = now;

            if *tokens >= bytes_f {
                // Enough tokens available: consume them and proceed immediately.
                *tokens -= bytes_f;
                None
            } else {
                // Consume everything available, then sleep for the deficit.
                // No retry loop: the sleep already covers the remaining bytes
                // at the sustained rate, so looping would over-wait.
                let available = *tokens;
                *tokens = 0.0;
                let deficit = bytes_f - available;
                Some(Duration::from_secs_f64(deficit / max_rate as f64))
            }
        };

        if let Some(duration) = sleep_duration {
            tokio::time::sleep(duration).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_bandwidth_limiter_basic() {
        let limiter = BandwidthLimiter::new(1000); // 1KB/s
        let start = Instant::now();
        // Acquire 500 bytes should be immediate
        limiter.acquire(500).await;
        let elapsed = start.elapsed();
        assert!(elapsed.as_millis() < 50);

        // Acquire another 1000 bytes should require sleeping
        limiter.acquire(1000).await;
        let elapsed_total = start.elapsed();
        assert!(elapsed_total.as_millis() >= 400); // roughly 500 bytes deficit / 1000 bytes/sec = 0.5s
    }

    #[tokio::test]
    async fn test_bandwidth_limiter_dynamic_rate_update() {
        let limiter = BandwidthLimiter::new(500); // 500 bytes/sec
        limiter.set_rate(5000); // increase to 5KB/s
        let start = Instant::now();
        limiter.acquire(1000).await;
        let elapsed = start.elapsed();
        // With 5KB/s, 1000 bytes takes 0.2s if bucket starts empty, but initialized full or fast enough
        assert!(elapsed.as_millis() < 300);
    }

    #[tokio::test]
    async fn test_bandwidth_limiter_zero_rate_unlimited() {
        let limiter = BandwidthLimiter::new(0); // 0 means unlimited
        let start = Instant::now();
        limiter.acquire(1_000_000).await;
        let elapsed = start.elapsed();
        assert!(elapsed.as_millis() < 20);
    }
}
