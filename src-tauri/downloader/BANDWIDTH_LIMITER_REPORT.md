# Bandwidth Limiter — Usage Report

This report explains how to use the bandwidth limiter API implemented in the `dashload-downloader` crate.

---

## 1. Architecture Overview

The limiter is a token-bucket rate limiter exposed through `BandwidthLimiter`:

| Feature | Mechanism |
|---|---|
| Rate unit | Bytes per second |
| Unlimited | `None` or `0` bytes/sec |
| Dynamic adjustment | `set_rate()` changes the limit at runtime |
| Shared state | `Arc<BandwidthLimiter>` can be shared across all segments / downloads |

Rate limiting happens inside `InPlaceSegment::stream_chunks` right before writing each chunk to disk, so both single-stream and segmented downloads are throttled.

---

## 2. Per-Download Limit (via `DownloadOptions`)

Each download can have its own limit:

```rust
use dashload_downloader::download_options::DownloadOptions;
use dashload_downloader::download_manager::DownloadManager;

let opts = DownloadOptions::new(
    "https://example.com/large-file.bin",
    "/tmp/large-file.bin",
)
.with_segments(4)
.bandwidth_limit(1_000_000) // 1 MB/s cap for this download only
```

The manager reads `opts.bandwidth_limit` and installs a `BandwidthLimiter` on every segment of that download.

---

## 3. Global Limit (via `DownloadManager`)

To limit *total* bandwidth across **all** active downloads, use the manager-level API:

```rust
use dashload_downloader::download_manager::DownloadManager;

// After constructing the manager:
let manager: DownloadManager = DownloadManager::new(client.clone(), 100);

// Limit everything to 2 MB/s:
manager.set_bandwidth_limit(Some(2_000_000));

// Later, remove the limit entirely:
manager.set_bandwidth_limit(None);

// Or adjust dynamically while downloads are running:
manager.set_bandwidth_limit(Some(500_000)); // tighten to 500 KB/s
```

**Important:** `set_bandwidth_limit` takes `&mut self` because it mutates the manager's shared limiter state. Call it before spawning new downloads, or when you have mutable access to the manager instance.

---

## 4. Using `BandwidthLimiter` Directly

If you want to rate-limit your own async code outside of downloads:

```rust
use dashload_downloader::bandwidth_limiter::BandwidthLimiter;
use std::sync::Arc;
use tokio::time::Instant;

let limiter = Arc::new(BandwidthLimiter::new(10_000)); // 10 KB/s

// Throttle writes to a file:
limiter.acquire(chunk.len()).await;
file.write_all(&chunk).await?;

// Change the limit at runtime:
limiter.set_rate(1_000); // tighten to 1 KB/s

// Unlimited again:
limiter.set_rate(0);
```

Because `acquire()` is async and sleeps only when the token bucket is empty, it is cancellation-safe: if the download is paused or stopped, the surrounding `tokio::select!` in `stream_chunks` will interrupt the sleep promptly.

---

## 5. Complete Example

```rust
use dashload_downloader::{
    download_manager::DownloadManager,
    download_options::DownloadOptions,
    reqwest::Client,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = DownloadManager::default_client();
    let manager = DownloadManager::new(client.clone(), 100);

    // Global cap: 1 MB/s for everything this manager handles
    manager.set_bandwidth_limit(Some(1_000_000));

    // One download gets its own stricter limit (overrides nothing globally;
    // it just installs a separate limiter on its segments)
    let opts = DownloadOptions::new(
        "https://example.com/file.iso",
        "/tmp/file.iso",
    )
    .with_segments(8)
    .bandwidth_limit(500_000); // 500 KB/s just for this download

    let id = manager.add_download(opts).await?;
    println!("Download started with ID: {}", id);

    Ok(())
}
```

---

## 6. Serialization Note

`bandwidth_limit` is included in `DownloadOptions` and `DownloadData` serialization, so session save/load round-trips preserve the configured limit (a `None` value serializes as JSON `null`).

---

## 7. Summary of Public API

| Type | Method / Field | Purpose |
|---|---|---|
| `BandwidthLimiter` | `new(bytes_per_sec)` | Create a limiter |
| `BandwidthLimiter` | `acquire(bytes).await` | Throttle to the given byte count |
| `BandwidthLimiter` | `set_rate(bytes_per_sec)` | Change limit at runtime |
| `DownloadOptions` | `bandwidth_limit: Option<u64>` | Per-download bytes/sec |
| `DownloadOptions` | `.bandwidth_limit(n)` | Builder convenience (if exposed) |
| `DownloadManager` | `set_bandwidth_limit(&mut self, Option<u64>)` | Global limit for all downloads |
| `InPlaceSegment` | `bandwidth_limiter: Option<Arc<BandwidthLimiter>>` | Internal, wired automatically |
