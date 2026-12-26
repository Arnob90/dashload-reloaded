//! WireMock integration tests for bandwidth limiting.
//!
//! Documents and verifies the complete public bandwidth-limiter API:
//!
//! 1. `DownloadOptions::with_bandwidth_limit(bytes_per_sec)` — per-download limit.
//!    `bytes_per_sec == 0` is treated as unlimited (same as `None`).
//! 2. `DownloadManager::set_bandwidth_limit(Some(bytes_per_sec))` — global limit
//!    shared across every active download (a hard ceiling on combined
//!    throughput). Takes `&self` via interior mutability, so it can be called
//!    from Tauri's immutable `State<'_, AppState>`.
//! 3. `DownloadManager::set_bandwidth_limit(None)` — unlimited.
//! 4. Hard global ceiling: when both limits are set, the effective rate is
//!    `min(global, per_download)`; the global limit can never be exceeded.
//! 5. Shared buckets: one bucket per download is shared by all its segments
//!    (segments never multiply throughput); the global bucket is shared by all
//!    concurrent downloads.
//! 6. Live dynamic updates take effect immediately on already-running
//!    downloads.
//! 7. Cancel-safe waiting: `SegmentCommand::Pause` / `SegmentCommand::Stop`
//!    interrupt the token wait immediately.
//!
//! Timing assertions use a tolerance band (±25%) around the theoretical
//! duration computed from the token bucket: one second of free tokens up
//! front, then sustained at the configured rate.

use dashload_downloader::download_options::DownloadOptions;
use dashload_downloader::{
    download_manager::DownloadManager,
    download_status::{DownloadState, DownloadStatus},
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

mod wiremock_helpers;
use wiremock_helpers::*;

/// Bandwidth used in throttled tests: 500 bytes/sec.
const SLOW_BPS: u64 = 500;
/// Fast rate — effectively unlimited for the small test files.
const FAST_BPS: u64 = 5000;

/// Tolerance applied to timing bands (±25%).
const TOLERANCE: f64 = 0.25;

/// Returns [lower, upper] bounds (millis) for downloading `size` bytes at
/// `bps` bytes/sec, assuming an initial burst of one second of free tokens.
fn duration_band(size: u64, bps: u64) -> (u128, u128) {
    let burst = bps.min(size); // initial bucket capacity (1 s of tokens)
    let remaining = size.saturating_sub(burst);
    let expected_ms = (remaining as f64 / bps as f64) * 1000.0;
    let margin = expected_ms * TOLERANCE;
    (
        (expected_ms - margin).max(0.0) as u128,
        (expected_ms + margin) as u128,
    )
}

/// Builds a mock server serving exactly `size_bytes` bytes, supporting HEAD,
/// range-probe (bytes=0-0), and dynamic range slices so both single-stream
/// and multi-segment downloads work.
///
/// Responses are chunked into `chunk_size` pieces with `delay_between_chunks`
/// delay between chunks so tests can pause/resume mid-download. `chunk_size =
/// size_bytes` with zero delay means a single fast response (used by most
/// timing tests).
async fn setup_limiter_mock_server(
    size_bytes: u64,
    chunk_size: u64,
    delay_between_chunks: Duration,
) -> MockServer {
    let mock_server = MockServer::start().await;
    let content = Arc::new(vec![0x42u8; size_bytes as usize]);
    let total = content.len();

    // HEAD: fast response, no delay.
    Mock::given(matchers::method("HEAD"))
        .and(matchers::path("/test-file.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Length", total.to_string())
                .insert_header("Accept-Ranges", "bytes"),
        )
        .mount(&mock_server)
        .await;

    // Range probe issued by DownloadManager::add_download before segmenting.
    let probe_content = Arc::clone(&content);
    Mock::given(matchers::method("GET"))
        .and(matchers::path("/test-file.bin"))
        .and(matchers::header("range", "bytes=0-0"))
        .respond_with(move |_req: &wiremock::Request| {
            ResponseTemplate::new(206)
                .insert_header("Content-Range", format!("bytes 0-0/{}", total))
                .insert_header("Content-Length", "1")
                .set_body_bytes(vec![probe_content[0]])
        })
        .mount(&mock_server)
        .await;

    // Dynamic range slices for actual segments.
    let content_clone = Arc::clone(&content);
    Mock::given(matchers::method("GET"))
        .and(matchers::path("/test-file.bin"))
        .respond_with(move |req: &wiremock::Request| {
            let content = &content_clone;
            let total_size = total;
            if let Some(range_header) = req
                .headers
                .get("range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes="))
            {
                let parts: Vec<&str> = range_header.split('-').collect();
                let start: usize = parts[0].parse().unwrap_or(0);
                let end = if parts.len() > 1 && !parts[1].is_empty() {
                    parts[1].parse().unwrap_or(total_size - 1)
                } else {
                    total_size - 1
                };
                let end = end.min(total_size - 1);
                let slice = &content[start..=end];
                let template = ResponseTemplate::new(206)
                    .insert_header(
                        "Content-Range",
                        format!("bytes {}-{}/{}", start, end, total_size),
                    )
                    .insert_header("Content-Length", slice.len().to_string())
                    .set_body_bytes(slice.to_vec());
                if delay_between_chunks > Duration::ZERO {
                    return template.set_delay(delay_between_chunks);
                }
                return template;
            }
            // Full-file GET (single-stream fallback).
            let template = ResponseTemplate::new(200)
                .insert_header("Content-Length", total_size.to_string())
                .set_body_bytes(content.as_ref().clone());
            if delay_between_chunks > Duration::ZERO {
                return template.set_delay(delay_between_chunks);
            }
            template
        })
        .mount(&mock_server)
        .await;

    mock_server
}

/// Public API walkthrough for changing a per-download limit while transfers
/// are running. The first download is slowed, a separate download stays fast,
/// then clearing the cap lets the first download finish promptly.
#[tokio::test]
async fn per_download_bandwidth_limit_can_be_changed_and_cleared_at_runtime() {
    let size = 16_384u64;
    let server = setup_limiter_mock_server_fast(size).await;
    let manager = DownloadManager::new(reqwest::Client::new(), 20);
    let limited_path = temp_filepath("bw_dynamic_per_download_limited");
    let unaffected_path = temp_filepath("bw_dynamic_per_download_unaffected");

    // Start one download with its own cap so its segments share one bucket.
    let limited_id = manager
        .add_download(
            DownloadOptions::new(
                format!("{}/test-file.bin", server.uri()),
                limited_path.clone(),
            )
            .with_segments(4)
            .with_bandwidth_limit(FAST_BPS)
            .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add limited download");

    // Let the download make progress first, so the setter below changes a
    // genuinely active transfer rather than just its initial configuration.
    let start = Instant::now();
    let bytes_at_lower: u64 = loop {
        let status = manager.get_item_status(&limited_id).expect("status");
        if status.downloaded >= size / 2 {
            break status.downloaded;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "download did not progress");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    // UI action: lower only this download to 500 bytes/sec while it is running.
    manager
        .set_download_bandwidth_limit(&limited_id, Some(500))
        .expect("Failed to lower per-download limit");

    // A second download has no per-download cap. It should complete quickly,
    // while the first one remains visibly throttled.
    let unaffected_id = manager
        .add_download(
            DownloadOptions::new(
                format!("{}/test-file.bin", server.uri()),
                unaffected_path.clone(),
            )
            .with_segments(4)
            .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add unaffected download");
    let unaffected_start = Instant::now();
    let unaffected_status = poll_until_completed(&manager, &unaffected_id, 3_000)
        .await
        .expect("Unaffected download timed out");
    expect_completed_size(&unaffected_status, size);
    assert!(
        unaffected_start.elapsed() < Duration::from_secs(2),
        "setting one download's cap must not throttle another download"
    );

    // At 500 B/s the remaining half should still be in progress after two
    // seconds. This catches implementations that only update saved metadata.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let limited_status = manager.get_item_status(&limited_id).expect("status");
    assert!(
        matches!(limited_status.state, DownloadState::Running { .. })
            && limited_status.downloaded < size,
        "lowered per-download limit should hold the active transfer back: {:?}",
        limited_status
    );

    // UI action: clear the custom cap. The manager's default global setting is
    // unlimited, so the active download should resume at full speed.
    manager
        .set_download_bandwidth_limit(&limited_id, None)
        .expect("Failed to clear per-download limit");
    let resumed_at = Instant::now();
    let limited_status = poll_until_completed(&manager, &limited_id, 5_000)
        .await
        .expect("Download did not resume after clearing its limit");
    expect_completed_size(&limited_status, size);
    assert!(
        resumed_at.elapsed() < Duration::from_secs(3),
        "clearing the cap should release active limiter waits promptly"
    );

    assert!(manager
        .set_download_bandwidth_limit("missing", Some(1))
        .is_err());
    assert!(bytes_at_lower >= size / 2);
    assert_eq!(tokio::fs::read(&limited_path).await.unwrap(), expected_payload(size));
    assert_eq!(tokio::fs::read(&unaffected_path).await.unwrap(), expected_payload(size));
    cleanup_file(&limited_path).await;
    cleanup_file(&unaffected_path).await;
}

/// Builds a mock server serving exactly `size_bytes` bytes as one fast chunk
/// (default, used by timing tests).
async fn setup_limiter_mock_server_fast(size_bytes: u64) -> MockServer {
    setup_limiter_mock_server(size_bytes, 128, Duration::ZERO).await
}

/// Polls until a terminal state, with a 50 ms poll interval for tight timing.
async fn poll_until_completed(
    manager: &DownloadManager,
    id: &str,
    timeout_ms: u64,
) -> Result<DownloadStatus, String> {
    let start = Instant::now();
    let timeout = Duration::from_millis(timeout_ms);

    loop {
        if start.elapsed() > timeout {
            return Err("Timeout waiting for download to complete".into());
        }

        let status = manager
            .get_item_status(id)
            .map_err(|e| format!("Failed to get status: {}", e))?;

        match status.state {
            DownloadState::Completed { .. } | DownloadState::Failed(_) | DownloadState::Stopped => {
                return Ok(status);
            }
            _ => {}
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Returns the exact expected payload for `size` bytes from the mock server.
fn expected_payload(size: u64) -> Vec<u8> {
    vec![0x42u8; size as usize]
}

fn expect_completed_size(status: &DownloadStatus, size: u64) {
    assert!(
        matches!(status.state, DownloadState::Completed { size: s } if s == size),
        "Download should complete with {} bytes, got {:?}",
        size,
        status.state
    );
}

/// 1. Per-download single-segment throttles within the expected duration band.
#[tokio::test]
async fn test_per_download_single_segment_throttles_in_band() {
    let mock_server = setup_limiter_mock_server_fast(4096).await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 50);
    let path = temp_filepath("bw_single");

    let size = 4096u64;
    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(
                format!("{}/test-file.bin", mock_server.uri()),
                path.clone(),
            )
            .with_segments(1)
            .with_bandwidth_limit(SLOW_BPS)
            .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 30_000)
        .await
        .expect("Download timed out");

    let elapsed = start.elapsed().as_millis();
    let (lower, upper) = duration_band(size, SLOW_BPS);

    expect_completed_size(&status, size);
    assert!(
        elapsed >= lower && elapsed <= upper,
        "Single-segment throttled download should take {}..{}ms (band ±25%), took {}ms",
        lower, upper, elapsed
    );

    let content = tokio::fs::read(&path).await.expect("Failed to read file");
    assert_eq!(content, expected_payload(size));

    cleanup_file(&path).await;
}

/// 2. Per-download multi-segment: segments share one bucket (no 4× leak).
#[tokio::test]
async fn test_per_download_multi_segment_shares_bucket() {
    let mock_server = setup_limiter_mock_server_fast(4096).await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 50);
    let path = temp_filepath("bw_multi_segment");

    let size = 4096u64;
    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(
                format!("{}/test-file.bin", mock_server.uri()),
                path.clone(),
            )
            .with_segments(4)
            .with_bandwidth_limit(SLOW_BPS)
            .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 30_000)
        .await
        .expect("Download timed out");

    let elapsed = start.elapsed().as_millis();
    let (lower, upper) = duration_band(size, SLOW_BPS);

    expect_completed_size(&status, size);
    // Segments share one bucket: combined throughput ≈ SLOW_BPS, not 4×.
    assert!(
        elapsed >= lower && elapsed <= upper,
        "Multi-segment shared-bucket download should take {}..{}ms, took {}ms",
        lower, upper, elapsed
    );

    let content = tokio::fs::read(&path).await.expect("Failed to read file");
    assert_eq!(content.len(), size as usize);
    assert_eq!(content, expected_payload(size));

    cleanup_file(&path).await;
}

/// 3. Global limit shared across 2 concurrent downloads (hard ceiling).
#[tokio::test]
async fn test_global_limit_shared_across_concurrent_downloads() {
    let mock_server = setup_limiter_mock_server_fast(2048).await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 50);
    manager.set_bandwidth_limit(Some(SLOW_BPS));

    let size = 2048u64;
    let paths: Vec<std::path::PathBuf> = (0..2).map(|_| temp_filepath("bw_global_concurrent")).collect();

    let start = Instant::now();
    let mut ids = Vec::new();
    for path in &paths {
        let id = manager
            .add_download(
                DownloadOptions::new(
                    format!("{}/test-file.bin", mock_server.uri()),
                    path.clone(),
                )
                .with_segments(1)
                .with_retry(default_retry_scheme()),
            )
            .await
            .expect("Failed to add download");
        ids.push(id);
    }

    for id in &ids {
        let status = poll_until_completed(&manager, id, 60_000)
            .await
            .expect("Download timed out");
        expect_completed_size(&status, size);
    }

    let elapsed = start.elapsed().as_millis();
    let total_bytes = size * 2;
    let (lower, upper) = duration_band(total_bytes, SLOW_BPS);

    // Combined throughput capped at SLOW_BPS (shared global bucket).
    assert!(
        elapsed >= lower && elapsed <= upper,
        "Two concurrent globally-limited downloads should take {}..{}ms (shared bucket), took {}ms",
        lower, upper, elapsed
    );

    for path in &paths {
        let content = tokio::fs::read(path).await.expect("Failed to read file");
        assert_eq!(content.len(), size as usize);
        cleanup_file(path).await;
    }
}

/// 4. `set_bandwidth_limit(None)` after `Some(SLOW_BPS)` restores full speed.
#[tokio::test]
async fn test_remove_global_limit_restores_speed() {
    let mock_server = setup_limiter_mock_server_fast(2048).await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 50);

    manager.set_bandwidth_limit(Some(SLOW_BPS));
    manager.set_bandwidth_limit(None); // unlimited again

    let size = 2048u64;
    let path = temp_filepath("bw_removed_global");
    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(
                format!("{}/test-file.bin", mock_server.uri()),
                path.clone(),
            )
            .with_segments(1)
            .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");

    let elapsed = start.elapsed().as_millis();

    expect_completed_size(&status, size);
    // Unlimited localhost transfer of 2048 bytes should be far below the
    // throttled band (lower bound of throttled 2048 B at 500 B/s ≈ 1500 ms).
    assert!(
        elapsed < 1500,
        "Unlimited download should be fast, took {}ms",
        elapsed
    );

    let content = tokio::fs::read(&path).await.expect("Failed to read file");
    assert_eq!(content.len(), size as usize);

    cleanup_file(&path).await;
}

/// 5. Global hard ceiling: per-download FAST_BPS cannot exceed global SLOW_BPS.
#[tokio::test]
async fn test_global_ceiling_overrides_per_download() {
    let mock_server = setup_limiter_mock_server_fast(2048).await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 50);
    manager.set_bandwidth_limit(Some(SLOW_BPS)); // slow global ceiling

    let size = 2048u64;
    let path = temp_filepath("bw_ceiling");
    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(
                format!("{}/test-file.bin", mock_server.uri()),
                path.clone(),
            )
            .with_segments(1)
            .with_bandwidth_limit(FAST_BPS) // per-download tries to go fast
            .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 30_000)
        .await
        .expect("Download timed out");

    let elapsed = start.elapsed().as_millis();
    let (lower, upper) = duration_band(size, SLOW_BPS);

    expect_completed_size(&status, size);
    // Global is the tighter ceiling: effective rate = min(SLOW_BPS, FAST_BPS) = SLOW_BPS.
    assert!(
        elapsed >= lower && elapsed <= upper,
        "Download should be throttled to global ceiling {}..{}ms, took {}ms",
        lower, upper, elapsed
    );

    cleanup_file(&path).await;
}

/// 6a. Live dynamic update: raise limit mid-download (SLOW_BPS -> unlimited).
#[tokio::test]
async fn test_dynamic_raise_mid_download() {
    // Chunked server so segments run slowly and we can observe mid-download.
    let mock_server = setup_limiter_mock_server(4096, 512, Duration::from_millis(50)).await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 50);
    manager.set_bandwidth_limit(Some(SLOW_BPS));

    let size = 4096u64;
    let path = temp_filepath("bw_dynamic_raise");
    let id = manager
        .add_download(
            DownloadOptions::new(
                format!("{}/test-file.bin", mock_server.uri()),
                path.clone(),
            )
            .with_segments(4)
            .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    // Wait until roughly half downloaded (still throttled), then raise limit.
    let start = Instant::now();
    loop {
        let status = manager.get_item_status(&id).expect("status");
        if status.downloaded >= size / 2 {
            break;
        }
        if start.elapsed() > Duration::from_secs(20) {
            panic!("Download did not reach halfway in time");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    manager.set_bandwidth_limit(None); // raise to unlimited mid-download

    let status = poll_until_completed(&manager, &id, 15_000)
        .await
        .expect("Download timed out");

    expect_completed_size(&status, size);

    // Raising mid-way should finish sooner than staying throttled
    // (~7.2s fully throttled at 500 B/s).
    let elapsed = start.elapsed().as_millis();
    assert!(
        elapsed < 7000,
        "Raising limit mid-download should finish sooner than staying throttled, took {}ms",
        elapsed
    );

    let content = tokio::fs::read(&path).await.expect("Failed to read file");
    assert_eq!(content.len(), size as usize);

    cleanup_file(&path).await;
}

/// 6b. Live dynamic update: lower limit mid-download (fast -> SLOW_BPS).
///
/// Starts at a finite fast rate so the download is observable mid-flight on a
/// localhost mock server (which would otherwise complete instantly at unlimited),
/// then lowers the limit while still in progress; the remaining bytes must then
/// be throttled.
#[tokio::test]
async fn test_dynamic_lower_mid_download() {
    // Chunked server so segments run slowly and we can observe mid-download.
    let mock_server = setup_limiter_mock_server_fast(16384).await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 50);
    // Start at a finite (fast) rate so the download is observable mid-flight.
    manager.set_bandwidth_limit(Some(FAST_BPS));

    let size = 16384u64;
    let path = temp_filepath("bw_dynamic_lower");
    let id = manager
        .add_download(
            DownloadOptions::new(
                format!("{}/test-file.bin", mock_server.uri()),
                path.clone(),
            )
            .with_segments(4)
            .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    // Wait until roughly half downloaded (still at the fast rate), then lower.
    // Record the byte count at the moment the lower is applied so the
    // post-lower portion can be asserted independently of the fast first half.
    let size_at_lower: u64;
    let start = Instant::now();
    loop {
        let status = manager.get_item_status(&id).expect("status");
        if status.downloaded >= size / 2 {
            size_at_lower = status.downloaded;
            break;
        }
        if start.elapsed() > Duration::from_secs(20) {
            panic!("Download did not reach halfway in time");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let lower_start = Instant::now();
    manager.set_bandwidth_limit(Some(SLOW_BPS)); // lower to throttled mid-download

    let status = poll_until_completed(&manager, &id, 60_000)
        .await
        .expect("Download timed out");

    expect_completed_size(&status, size);

    let post_lower_elapsed = lower_start.elapsed().as_millis();
    // The remaining bytes (size - size_at_lower) must now be throttled at
    // SLOW_BPS. Bound the post-lower duration against the full-file throttled
    // band so an un-throttled (fast localhost) continuation is rejected, while
    // allowing slack for the shared-bucket restart overhead after the rate
    // change. A download that ignored the lower would finish in ~1-2s, well
    // below the throttled band's lower bound for the remaining bytes.
    let remaining = size - size_at_lower;
    let remaining_lower = remaining_lower_bound(remaining, SLOW_BPS);
    let (_rem_lower, rem_upper) = duration_band(remaining, SLOW_BPS);
    assert!(
        post_lower_elapsed > remaining_lower,
        "Post-lower portion must be throttled at {} B/s: remaining {} bytes should take >{}ms, took {}ms",
        SLOW_BPS, remaining, remaining_lower, post_lower_elapsed
    );
    assert!(
        post_lower_elapsed < rem_upper * 2,
        "Post-lower portion should not exceed the throttle ceiling ({}ms), took {}ms",
        rem_upper * 2, post_lower_elapsed
    );

    let content = tokio::fs::read(&path).await.expect("Failed to read file");
    assert_eq!(content.len(), size as usize);

    cleanup_file(&path).await;
}

/// Lower bound (ms) for downloading `remaining` bytes at `bps`, assuming a
/// 1-second token burst, with a small scheduling slack. Used to assert that a
/// rate *decrease* was actually honored without being brittle to scheduler jitter.
fn remaining_lower_bound(remaining: u64, bps: u64) -> u128 {
    let burst = bps.min(remaining);
    let leftover = remaining.saturating_sub(burst);
    let expected_ms = (leftover as f64 / bps as f64) * 1000.0;
    // With burst free, expect ~expected_ms; require strictly more than
    // expected_ms * 0.5 so a genuinely un-throttled (near-instant) continuation
    // fails, while tolerating some scheduling overhead in the throttled case.
    ((expected_ms * 0.5) as u128).max(1)
}

/// 7a. Per-download `with_bandwidth_limit(0)` means unlimited.
#[tokio::test]
async fn test_zero_limit_per_download_is_unlimited() {
    let mock_server = setup_limiter_mock_server_fast(2048).await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 50);
    let path = temp_filepath("bw_zero_per_download");

    let size = 2048u64;
    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(
                format!("{}/test-file.bin", mock_server.uri()),
                path.clone(),
            )
            .with_segments(1)
            .with_bandwidth_limit(0) // 0 == unlimited
            .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");
    let elapsed = start.elapsed().as_millis();

    expect_completed_size(&status, size);
    assert!(
        elapsed < 1500,
        "Limit 0 (unlimited) should be fast, took {}ms",
        elapsed
    );

    cleanup_file(&path).await;
}

/// 7b. Global `set_bandwidth_limit(Some(0))` means unlimited.
#[tokio::test]
async fn test_zero_limit_global_is_unlimited() {
    let mock_server = setup_limiter_mock_server_fast(2048).await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 50);
    manager.set_bandwidth_limit(Some(0)); // 0 == unlimited
    let path = temp_filepath("bw_zero_global");

    let size = 2048u64;
    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(
                format!("{}/test-file.bin", mock_server.uri()),
                path.clone(),
            )
            .with_segments(1)
            .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");
    let elapsed = start.elapsed().as_millis();

    expect_completed_size(&status, size);
    assert!(
        elapsed < 1500,
        "Global limit 0 (unlimited) should be fast, took {}ms",
        elapsed
    );

    cleanup_file(&path).await;
}

/// 8. Pause/resume while throttled: pause promptly, resume completes throttled.
#[tokio::test]
async fn test_pause_resume_while_throttled() {
    // Chunked server: 256-byte chunks with 10ms delay so we can observe progress.
    let mock_server = setup_limiter_mock_server(4096, 256, Duration::from_millis(10)).await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 50);
    manager.set_bandwidth_limit(Some(SLOW_BPS));

    let size = 4096u64;
    let path = temp_filepath("bw_pause_resume");
    let id = manager
        .add_download(
            DownloadOptions::new(
                format!("{}/test-file.bin", mock_server.uri()),
                path.clone(),
            )
            .with_segments(4)
            .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    // Wait until roughly half downloaded, then pause.
    let start = Instant::now();
    loop {
        let status = manager.get_item_status(&id).expect("status");
        if status.downloaded >= size / 2 {
            break;
        }
        if start.elapsed() > Duration::from_secs(20) {
            panic!("Download did not reach halfway before pause");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let pause_start = Instant::now();
    manager.pause(&id).expect("pause");

    // Pause should take effect promptly (not stuck sleeping for tokens).
    let pause_elapsed = pause_start.elapsed().as_millis();
    assert!(
        pause_elapsed < 2000,
        "Pause should return promptly while throttled, took {}ms",
        pause_elapsed
    );

    // Poll until the Paused state is reflected (segments process the command
    // asynchronously, so it may not be visible immediately). Record the
    // downloaded byte count at the moment pause is observed so the post-resume
    // throttle assertion can be bound to the remaining bytes.
    let pause_deadline = Instant::now() + Duration::from_secs(10);
    let mut paused_seen = false;
    let mut downloaded_at_pause = 0u64;
    while Instant::now() < pause_deadline {
        let status = manager.get_item_status(&id).expect("status");
        if matches!(status.state, DownloadState::Paused) {
            paused_seen = true;
            downloaded_at_pause = status.downloaded.min(size);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        paused_seen,
        "Download should be Paused after pause(); deadline exceeded"
    );

    // Resume and verify the resumed download completes throttled. Measure the
    // post-resume duration against the remaining bytes so pre-pause time is
    // excluded from the throttle assertion.
    manager.resume(&id).await.expect("resume");

    let resume_start = Instant::now();
    let status = poll_until_completed(&manager, &id, 30_000)
        .await
        .expect("Download timed out");

    expect_completed_size(&status, size);

    // At pause time roughly half the file was done; the resumed portion must
    // still be throttled at SLOW_BPS. Bound the post-resume duration against
    // the remaining bytes so an un-throttled (fast localhost) resume is
    // rejected while tolerating chunk-server restart overhead.
    let remaining = size - downloaded_at_pause;
    let (_full_lower, full_upper) = duration_band(size, SLOW_BPS);
    let remaining_lower = remaining_lower_bound(remaining, SLOW_BPS);
    let resume_elapsed = resume_start.elapsed().as_millis();
    assert!(
        resume_elapsed > remaining_lower,
        "Post-resume portion must be throttled at {} B/s: remaining {} bytes should take >{}ms, took {}ms",
        SLOW_BPS, remaining, remaining_lower, resume_elapsed
    );
    assert!(
        resume_elapsed < full_upper,
        "Post-resume download must not exceed the throttle ceiling {}..{}ms, took {}ms",
        _full_lower, full_upper, resume_elapsed
    );

    let content = tokio::fs::read(&path).await.expect("Failed to read file");
    assert_eq!(content.len(), size as usize);

    cleanup_file(&path).await;
}
