# Implementation Plan: Adding a Bandwidth Limiter to Dashload Downloader

This plan outlines the architecture, design, and step-by-step implementation for adding a global and/or per-download bandwidth limiter (rate limiter) to the `dashload-downloader` crate.

---

## 1. Architectural Overview & Design Choices

To support bandwidth limiting without overcomplicating data flows or blocking Tokio tasks inefficiently, we will implement a token-bucket or token-dispenser rate limiter pattern.

### Key Requirements
1. **Granularity**: Can be configured globally on the `DownloadManager` / shared via `Arc`, or set per-download in `DownloadOptions`. A global bandwidth limiter shared across all active downloads is the most common use-case for desktop apps (e.g., limiting total download speed to 5 MB/s).
2. **Integration Point**: Rate-limiting should happen inside `InPlaceSegment::stream_chunks` when writing/reading chunks from the response stream. Specifically, after receiving a chunk of bytes of size $N$, we acquire permission from the rate limiter for $N$ bytes before writing to disk and advancing progress.
3. **Token Bucket / Rate Limiter Design**:
   - We can either implement a simple async token bucket using `tokio::time::sleep` or use a standard token bucket crate (or implement a lightweight one using atomic state / mutex + instant tracking). Since adding external dependencies is straightforward, implementing a clean thread-safe token bucket or leaky bucket using standard Tokio primitives (`tokio::time::Instant`, `tokio::sync::Mutex` or atomic time tracking) keeps dependency bloat minimal while offering precise rate control.
   - Alternatively, a shared `BandwidthLimiter` struct wrapped in `Arc` with an internal `Mutex<TokenBucketState>` can expose an async `async fn acquire(&self, bytes: usize)` method.

---

## 2. Detailed Component Changes

### A. New Module: `bandwidth_limiter.rs`
Create a new module `pub mod bandwidth_limiter;` in `src/lib.rs`.

**`BandwidthLimiter` struct:**
- Fields:
  - `max_bytes_per_sec: Arc<AtomicU64>` (or stored behind a Mutex to allow dynamic updates at runtime).
  - `tokens: Mutex<f64>`
  - `last_refill: Mutex<Instant>`
- Methods:
  - `new(bytes_per_sec: u64) -> Self`
  - `async fn acquire(&self, bytes: usize)`: Calculates elapsed time since last refill, adds tokens up to capacity, and if necessary, sleeps (`tokio::time::sleep`) until enough tokens are available.
  - `pub fn set_rate(&self, bytes_per_sec: u64)`: Dynamic adjustment.

### B. Updating `DownloadManager` and `DownloadOptions`
- **`DownloadManager`**:
  - Add `pub bandwidth_limiter: Option<Arc<BandwidthLimiter>>` (or global rate configuration).
  - Add methods `pub fn set_bandwidth_limit(&self, bytes_per_sec: Option<u64>)`.
- **`DownloadOptions`**:
  - Add optional `bandwidth_limit: Option<u64>` (bytes per second) so individual downloads can have custom limits if desired.
- **`DownloadItem` / `InPlaceSegment`**:
  - Pass the shared or per-download `BandwidthLimiter` reference into `InPlaceSegment`.

### C. Streaming Integration (`InPlaceSegment::stream_chunks`)
In `src/in_place_segment.rs`:
```rust
if let Some(chunk) = next_chunk {
    let chunk_size = chunk.len() as u64;
    
    // If a bandwidth limiter is configured, acquire token allowance
    if let Some(limiter) = &self.bandwidth_limiter {
        limiter.acquire(chunk_size as usize).await;
    }

    file.write_all(&chunk).await?;
    *downloaded += chunk_size;
    ...
}
```

---

## 3. Step-by-Step Implementation Steps

### Step 1: Create `bandwidth_limiter.rs`
- Implement `BandwidthLimiter` with thread-safe token bucket logic using `tokio::sync::Mutex` and `tokio::time::Instant`.
- Add comprehensive unit tests verifying rate limiting accuracy and dynamic rate updates.

### Step 2: Expose Limiter in Options and Manager
- Update `DownloadOptions` to include `bandwidth_limit: Option<u64>`.
- Update `DownloadManager` to hold an optional global `Arc<BandwidthLimiter>` and methods to update it.
- Ensure serialization (`DownloadData`, session save/load) remains fully compatible (ignoring or serializing rate limit configs where appropriate).

### Step 3: Wire Limiter into `InPlaceSegment`
- Pass `bandwidth_limiter: Option<Arc<BandwidthLimiter>>` into `InPlaceSegment` during `create_from_data`.
- Invoke `limiter.acquire(chunk.len()).await` inside `stream_chunks` right before disk writes.

### Step 4: Add Integration Tests
- Write a wiremock integration test where a download is constrained by a bandwidth limiter and assert that the duration of the transfer scales accordingly (verifying the rate limiter actually throttles the throughput).

---

## 4. Edge Cases & Error Handling
1. **Paused / Stopped Downloads**: If a download is paused or stopped while `acquire().await` is sleeping, `tokio::select!` inside `get_next_chunk_or_cancel` or segment cancellation handles termination. However, `acquire()` should also check or be cancellable if needed, or operate on short chunk slices so cancellation remains responsive.
2. **Zero / Unlimited Rate**: If `bandwidth_limit` is `None` or `0`, bypass the limiter entirely with zero overhead.
