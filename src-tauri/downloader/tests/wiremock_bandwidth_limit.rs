//! WireMock integration tests for bandwidth limiting.
//!
//! These tests verify that:
//! 1. A per-download bandwidth limit (via `DownloadOptions`) throttles throughput.
//! 2. A global bandwidth limit (via `DownloadManager::set_bandwidth_limit`) throttles throughput.
//! 3. No bandwidth limit (`None`) completes at full speed.

use dashload_downloader::download_options::DownloadOptions;
use dashload_downloader::{
    download_manager::DownloadManager,
    download_status::{DownloadState, DownloadStatus},
};
use std::time::Instant;
use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

mod wiremock_helpers;
use wiremock_helpers::*;

/// A small file size that makes timing assertions practical without making tests too slow.
const TEST_FILE_SIZE: u64 = 3000;
/// Bandwidth limit used in throttled tests: 500 bytes/sec.
const LIMIT_BPS: u64 = 500;

/// Builds a minimal mock server that serves `TEST_FILE_SIZE` bytes instantly
/// for both HEAD and GET (no range support needed for single-stream downloads).
async fn setup_fast_mock_server() -> MockServer {
    let mock_server = MockServer::start().await;
    let content = vec![0x42u8; TEST_FILE_SIZE as usize];

    Mock::given(matchers::method("HEAD"))
        .and(matchers::path("/test-file.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Length", TEST_FILE_SIZE.to_string()),
        )
        .mount(&mock_server)
        .await;

    Mock::given(matchers::method("GET"))
        .and(matchers::path("/test-file.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Length", TEST_FILE_SIZE.to_string())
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

/// Test: Per-download bandwidth limit throttles throughput.
///
/// With a 3000-byte file and a 500 bytes/sec limit, the first 500 bytes are
/// free (initial token bucket), leaving 2500 bytes that require at least
/// 2500 / 500 = 5 seconds of throttling.
#[tokio::test]
async fn test_per_download_bandwidth_limit_throttles() {
    let mock_server = setup_fast_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 100);
    let path = temp_filepath("bw_per_download");

    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                .with_bandwidth_limit(LIMIT_BPS)
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 30_000)
        .await
        .expect("Download timed out");

    let elapsed = start.elapsed();

    assert!(
        matches!(status.state, DownloadState::Completed { size } if size == TEST_FILE_SIZE),
        "Download should complete successfully, got {:?}",
        status.state
    );

    // With a 500 bytes/sec limit on a 3000-byte file, expect at least ~4 seconds
    // (500 bytes free from initial bucket, remaining 2500 bytes at 500 B/s = 5 s).
    // We use a conservative lower bound to avoid flakiness on slow CI.
    assert!(
        elapsed.as_millis() >= 3000,
        "Bandwidth-limited download should take at least ~3s, took {:?}",
        elapsed
    );

    // Sanity: the full file was downloaded.
    let content = tokio::fs::read(&path)
        .await
        .expect("Failed to read downloaded file");
    assert_eq!(content.len(), TEST_FILE_SIZE as usize);

    cleanup_file(&path).await;
}

/// Test: No bandwidth limit completes quickly.
///
/// Without a limit, the same 3000-byte file over localhost should finish in
/// well under a second.
#[tokio::test]
async fn test_no_bandwidth_limit_is_fast() {
    let mock_server = setup_fast_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(client, 100);
    let path = temp_filepath("bw_unlimited");

    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                // No bandwidth limit set (defaults to None / unlimited)
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");

    let elapsed = start.elapsed();

    assert!(
        matches!(status.state, DownloadState::Completed { size } if size == TEST_FILE_SIZE),
        "Download should complete successfully, got {:?}",
        status.state
    );

    // Unlimited localhost download should be much faster than the throttled case.
    assert!(
        elapsed.as_millis() < 1500,
        "Unlimited download should complete quickly, took {:?}",
        elapsed
    );

    cleanup_file(&path).await;
}

/// Test: Global bandwidth limit via `DownloadManager::set_bandwidth_limit`.
///
/// Setting a global limit on the manager throttles downloads added through it.
#[tokio::test]
async fn test_global_bandwidth_limit_throttles() {
    let mock_server = setup_fast_mock_server().await;
    let client = reqwest::Client::new();
    let mut manager = DownloadManager::new(client, 100);

    // Apply a global limit before adding downloads.
    manager.set_bandwidth_limit(Some(LIMIT_BPS));

    let path = temp_filepath("bw_global");
    let start = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                // No per-download limit; the global manager limit applies.
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 30_000)
        .await
        .expect("Download timed out");

    let elapsed = start.elapsed();

    assert!(
        matches!(status.state, DownloadState::Completed { size } if size == TEST_FILE_SIZE),
        "Download should complete successfully, got {:?}",
        status.state
    );

    assert!(
        elapsed.as_millis() >= 3000,
        "Globally limited download should take at least ~3s, took {:?}",
        elapsed
    );

    cleanup_file(&path).await;
}

/// Test: Removing the global bandwidth limit restores full speed.
#[tokio::test]
async fn test_remove_global_bandwidth_limit_restores_speed() {
    let mock_server = setup_fast_mock_server().await;
    let client = reqwest::Client::new();
    let mut manager = DownloadManager::new(client, 100);

    // Start with a limit...
    manager.set_bandwidth_limit(Some(LIMIT_BPS));
    // ...then remove it before adding the download.
    manager.set_bandwidth_limit(None);

    let path = temp_filepath("bw_removed");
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
        matches!(status.state, DownloadState::Completed { size } if size == TEST_FILE_SIZE),
        "Download should complete successfully, got {:?}",
        status.state
    );

    assert!(
        elapsed.as_millis() < 1500,
        "Download after removing global limit should be fast, took {:?}",
        elapsed
    );

    cleanup_file(&path).await;
}
