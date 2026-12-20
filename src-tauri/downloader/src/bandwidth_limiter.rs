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

        let mut tokens = self.tokens.lock().await;
        let mut last_refill = self.last_refill.lock().await;

        let now = Instant::now();
        let elapsed = now.duration_since(*last_refill).as_secs_f64();
        
        // Refill tokens
        let new_tokens = elapsed * max_rate as f64;
        *tokens = (*tokens + new_tokens).min(max_rate as f64);
        *last_refill = now;

        if *tokens < bytes as f64 {
            let needed = bytes as f64 - *tokens;
            let sleep_time = Duration::from_secs_f64(needed / max_rate as f64);
            tokio::time::sleep(sleep_time).await;
            *tokens = 0.0;
        } else {
            *tokens -= bytes as f64;
        }
    }
}
