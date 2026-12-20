//! Usage examples for the bandwidth limiter — doubles as documentation.
//!
//! This test exercises the complete public API surface:
//!
//! 1. `DownloadOptions::with_bandwidth_limit(bytes_per_sec)` — per-download limit
//! 2. `DownloadManager::set_bandwidth_limit(Some(bytes_per_sec))` — global limit
//! 3. `DownloadManager::set_bandwidth_limit(None)` — unlimited
//! 4. Per-download limit takes precedence over the global manager limit
//! 5. Dynamic rate updates on the global limiter affect subsequently added downloads

use dashload_downloader::download_options::DownloadOptions;
use dashload_downloader::{
    download_manager::DownloadManager,
    download_status::{DownloadState, DownloadStatus},
};
use std::time::Instant;
use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

mod wiremock_helpers;
use wiremock_helpers::*;

/// Small file size for fast, deterministic timing assertions.
const FILE_SIZE: u64 = 3000;
/// Slow rate: 500 bytes/sec -> a 3000-byte file takes several seconds.
const SLOW_BPS: u64 = 500;
/// Fast rate: effectively unlimited for a 3000-byte localhost transfer.
const FAST_BPS: u64 = 5000;

/// Mock server that serves FILE_SIZE bytes instantly for HEAD and GET.
async fn setup_fast_mock_server() -> MockServer {
    let mock_server = MockServer::start().await;
    let content = vec![0x42u8; FILE_SIZE as usize];

    Mock::given(matchers::method("HEAD"))
        .and(matchers::path("/test-file.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Length", FILE_SIZE.to_string()),
        )
        .mount(&mock_server)
        .await;

    Mock::given(matchers::method("GET"))
        .and(matchers::path("/test-file.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Length", FILE_SIZE.to_string())
                .set_body_bytes(content),
        )
        .mount(&mock_server)
        .await;

    mock_server
}

/// Polls until the download reaches a terminal state.
async fn poll_until_completed(
    manager: &DownloadManager,
    id: &str,
    timeout_ms: u64,
) -> Result<DownloadStatus, String> {
    let start = Instant::now();
    let timeout = std::time::Duration::from_millis(timeout_ms);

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

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// 1. Per-download limit: `DownloadOptions::with_bandwidth_limit` throttles that download.
#[tokio::test]
async fn example_per_download_limit_throttles() {
    let mock_server = setup_fast_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 100);
    let path = temp_filepath("example_per_download");

    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                .with_bandwidth_limit(SLOW_BPS)
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 30_000)
        .await
        .expect("Download timed out");

    let elapsed = start.elapsed();

    assert!(
        matches!(status.state, DownloadState::Completed { size } if size == FILE_SIZE),
        "Download should complete successfully, got {:?}",
        status.state
    );

    // 500 B/s limit on a 3000-byte file: ~500 bytes free from initial bucket,
    // remaining ~2500 bytes at 500 B/s -> at least ~3s of throttling.
    assert!(
        elapsed.as_millis() >= 3000,
        "Per-download limited download should take >= 3s, took {:?}",
        elapsed
    );

    let content = tokio::fs::read(&path)
        .await
        .expect("Failed to read downloaded file");
    assert_eq!(content.len(), FILE_SIZE as usize);

    cleanup_file(&path).await;
}

/// 2. Global limit: `DownloadManager::set_bandwidth_limit(Some(...))` throttles
/// downloads that have no per-download limit.
#[tokio::test]
async fn example_global_limit_throttles() {
    let mock_server = setup_fast_mock_server().await;
    let client = reqwest::Client::new();
    let mut manager = DownloadManager::new(client, 100);

    manager.set_bandwidth_limit(Some(SLOW_BPS));

    let path = temp_filepath("example_global");
    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 30_000)
        .await
        .expect("Download timed out");

    let elapsed = start.elapsed();

    assert!(
        matches!(status.state, DownloadState::Completed { size } if size == FILE_SIZE),
        "Download should complete successfully, got {:?}",
        status.state
    );

    assert!(
        elapsed.as_millis() >= 3000,
        "Globally limited download should take >= 3s, took {:?}",
        elapsed
    );

    cleanup_file(&path).await;
}

/// 3. Unlimited: no limit set (or `set_bandwidth_limit(None)`) completes quickly.
#[tokio::test]
async fn example_unlimited_is_fast() {
    let mock_server = setup_fast_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 100);
    let path = temp_filepath("example_unlimited");

    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");

    let elapsed = start.elapsed();

    assert!(
        matches!(status.state, DownloadState::Completed { size } if size == FILE_SIZE),
        "Download should complete successfully, got {:?}",
        status.state
    );

    assert!(
        elapsed.as_millis() < 1500,
        "Unlimited download should be fast, took {:?}",
        elapsed
    );

    cleanup_file(&path).await;
}

/// 4. Precedence: per-download limit overrides the global manager limit.
///
/// A slow global limit is set, but the download opts into a fast per-download
/// limit, so it completes quickly — proving per-download takes precedence.
#[tokio::test]
async fn example_per_download_overrides_global() {
    let mock_server = setup_fast_mock_server().await;
    let client = reqwest::Client::new();
    let mut manager = DownloadManager::new(client, 100);

    // Global limit is slow...
    manager.set_bandwidth_limit(Some(SLOW_BPS));
    // ...but this download requests a fast per-download limit.
    let path = temp_filepath("example_precedence");
    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                .with_bandwidth_limit(FAST_BPS)
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");

    let elapsed = start.elapsed();

    assert!(
        matches!(status.state, DownloadState::Completed { size } if size == FILE_SIZE),
        "Download should complete successfully, got {:?}",
        status.state
    );

    // Per-download fast limit: should complete quickly despite slow global.
    assert!(
        elapsed.as_millis() < 1500,
        "Per-download limit should override global slow limit, took {:?}",
        elapsed
    );

    cleanup_file(&path).await;
}

/// 5. Dynamic rate: changing the global limit affects subsequently added downloads.
///
/// Start with a slow global limit, add a (slow) download, then raise the limit
/// and add another download — the second should complete quickly.
#[tokio::test]
async fn example_dynamic_rate_update() {
    let mock_server = setup_fast_mock_server().await;
    let client = reqwest::Client::new();
    let mut manager = DownloadManager::new(client, 100);

    // Start with a slow global limit.
    manager.set_bandwidth_limit(Some(SLOW_BPS));

    let slow_path = temp_filepath("example_dynamic_slow");
    let slow_id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), slow_path.clone())
                .with_segments(1)
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add slow download");

    // Wait for the slow download to be in progress before raising the rate.
    poll_until_completed(&manager, &slow_id, 30_000)
        .await
        .expect("Slow download timed out");
    cleanup_file(&slow_path).await;

    // Raise the global limit; new downloads use the fast rate.
    manager.set_bandwidth_limit(Some(FAST_BPS));

    let fast_path = temp_filepath("example_dynamic_fast");
    let start = Instant::now();
    let fast_id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), fast_path.clone())
                .with_segments(1)
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add fast download");

    let status = poll_until_completed(&manager, &fast_id, 10_000)
        .await
        .expect("Fast download timed out");

    let elapsed = start.elapsed();

    assert!(
        matches!(status.state, DownloadState::Completed { size } if size == FILE_SIZE),
        "Download should complete successfully, got {:?}",
        status.state
    );

    assert!(
        elapsed.as_millis() < 1500,
        "Download after rate increase should be fast, took {:?}",
        elapsed
    );

    cleanup_file(&fast_path).await;
}
