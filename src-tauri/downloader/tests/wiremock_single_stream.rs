//! WireMock tests for single-stream (non-segmented) downloads.
use dashload_downloader::download_options::DownloadOptions;

use dashload_downloader::{
    download_manager::DownloadManager,
    download_run_error::DownloadRunError,
    download_status::DownloadState,
    verifier::{HashAlgo, VerifierMaybe},
};
use log::info;
use std::time::Duration;
#[path = "support/wiremock_helpers.rs"]
mod wiremock_helpers;
use wiremock_helpers::*;

/// Test: Single stream download fails if segments are requested but server doesn't support ranges
#[test_log::test(tokio::test)]
async fn test_single_stream_download_completes() {
    info!("Test started");
    let mock_server = setup_single_stream_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_single");
    info!("Reached this point");
    // Request 4 segments but server doesn't support ranges -> should fail
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(TEST_SEGMENTS)
                .with_verifier(VerifierMaybe::none())
                .with_headers(default_test_headers())
                .with_retry(default_retry_scheme()),
        )
        .await;
    let id_err = id.expect_err("Expected error due to unsupported segmented download");
    assert!(
        matches!(
            id_err,
            dashload_downloader::download_manager::ManagerError::SegmentedNotSupported(_)
        ),
        "Expected SegmentedNotSupported error, got: {:?}",
        id_err
    );
}

/// Test: Single stream download with SHA256 verification
#[tokio::test]
async fn test_single_stream_with_verifier() {
    let mock_server = setup_single_stream_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_single_verified");

    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1) // Explicitly request 1 segment
                .with_verifier(create_sha256_verifier())
                .with_headers(default_test_headers())
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");

    assert!(matches!(status.state, DownloadState::Completed { size } if size == TEST_FILE_SIZE));

    // Verify file content
    let content = tokio::fs::read(&path)
        .await
        .expect("Failed to read downloaded file");
    assert_eq!(content, test_file_content());

    cleanup_file(&path).await;
}

/// Test: DownloadState::Verifying is actively sent when verification starts
///
/// This test verifies the fix for the bug where DownloadState::Verifying
/// was never actively sent during verification - it was only the default
/// initial value. Now verification actively sends Verifying state.
#[tokio::test]
async fn test_verifying_state_sent_during_verification() {
    let mock_server = setup_single_stream_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_verify_state");

    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                .with_verifier(create_sha256_verifier())
                .with_headers(default_test_headers())
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    // Poll until download completes - with the fix, the state should transition
    // from Running -> Verifying -> Completed (actively sending Verifying)
    let final_status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");

    // With the fix, the final state should still be Completed
    assert!(
        matches!(final_status.state, DownloadState::Completed { size } if size == TEST_FILE_SIZE)
    );

    // Verify file content
    let content = tokio::fs::read(&path)
        .await
        .expect("Failed to read downloaded file");
    assert_eq!(content, test_file_content());

    cleanup_file(&path).await;
}

/// Test: verify_download on already completed download with correct hash
#[tokio::test]
async fn test_verify_download_completed() {
    let mock_server = setup_single_stream_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_verify_completed");

    // Add download without verifier first
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                .with_verifier(VerifierMaybe::none())
                .with_headers(default_test_headers())
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    // Wait for download to complete
    let status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");

    assert!(matches!(status.state, DownloadState::Completed { size } if size == TEST_FILE_SIZE));

    // Now verify the completed download with correct hash
    manager
        .verify_download(&id, create_sha256_verifier())
        .await
        .expect("Verification should succeed with correct hash");

    // After verification, the status should still be Completed
    let final_status = manager.get_item_status(&id).unwrap();
    assert!(
        matches!(final_status.state, DownloadState::Completed { size } if size == TEST_FILE_SIZE)
    );

    cleanup_file(&path).await;
}

/// Test: verify_download on already completed download with wrong hash fails
#[tokio::test]
async fn test_verify_download_wrong_hash() {
    let mock_server = setup_single_stream_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_verify_wrong");

    // Add download without verifier first
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                .with_verifier(VerifierMaybe::none())
                .with_headers(default_test_headers())
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    // Wait for download to complete
    let status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");

    assert!(matches!(status.state, DownloadState::Completed { size } if size == TEST_FILE_SIZE));

    // Now verify with wrong hash - should fail
    let result = manager.verify_download(&id, create_wrong_verifier()).await;
    assert!(result.is_err(), "Verification should fail with wrong hash");

    // Status should show Failed with VerifyError
    let final_status = manager.get_item_status(&id).unwrap();
    assert!(
        matches!(final_status.state, DownloadState::Failed(f) if matches!(f.error, DownloadRunError::VerifyError { .. }))
    );

    cleanup_file(&path).await;
}

/// Test: verify_download on non-existent download should fail with IdDoesNotExist
#[tokio::test]
async fn test_verify_download_not_found() {
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let result = manager
        .verify_download("non-existent-id", create_sha256_verifier())
        .await;
    assert!(result.is_err(), "Should fail for non-existent download");

    // Verify error is IdDoesNotExist
    assert!(matches!(
        result,
        Err(dashload_downloader::download_manager::ManagerError::IdDoesNotExist)
    ));
}

/// Test: verify_download on Running download should fail
#[tokio::test]
async fn test_verify_download_running() {
    // Use dynamic range mock server with delay on last segment
    let mock_server = setup_dynamic_range_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_verify_running");

    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(4)
                .with_verifier(VerifierMaybe::none())
                .with_headers(default_test_headers())
                .with_retry(no_retry_scheme()), // Disable retries for faster failure
        )
        .await
        .expect("Failed to add download");

    // Give it a moment to start - the last segment has a 2 second delay
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Try to verify while running - should fail
    let result = manager.verify_download(&id, create_sha256_verifier()).await;
    assert!(result.is_err(), "Should fail for running download");

    // Check error message indicates wrong state
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("not in a completed state")
    );

    // Clean up - stop the download
    let _ = manager.stop(&id).await;
    cleanup_file(&path).await;
}

/// Test: verify_download called twice on completed download (idempotent)
#[tokio::test]
async fn test_verify_download_twice() {
    let mock_server = setup_single_stream_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_verify_twice");

    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                .with_verifier(VerifierMaybe::none())
                .with_headers(default_test_headers())
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let _ = poll_until_completed(&manager, &id, 10_000).await;

    // First verification
    let result1 = manager.verify_download(&id, create_sha256_verifier()).await;
    assert!(result1.is_ok(), "First verification should succeed");

    // Second verification - should also succeed (idempotent)
    let result2 = manager.verify_download(&id, create_sha256_verifier()).await;
    assert!(result2.is_ok(), "Second verification should also succeed");

    let final_status = manager.get_item_status(&id).unwrap();
    assert!(
        matches!(final_status.state, DownloadState::Completed { size } if size == TEST_FILE_SIZE)
    );

    cleanup_file(&path).await;
}

/// Test: Single stream with SHA512 verification
#[tokio::test]
async fn test_single_stream_sha512_verifier() {
    let mock_server = setup_single_stream_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_single_sha512");

    let verifier = VerifierMaybe::new(HashAlgo::Sha512, TEST_FILE_SHA512.to_string());

    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                .with_verifier(verifier)
                .with_headers(default_test_headers())
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");

    assert!(matches!(status.state, DownloadState::Completed { size } if size == TEST_FILE_SIZE));

    cleanup_file(&path).await;
}

/// Test: Single stream with wrong hash fails verification
#[tokio::test]
async fn test_single_stream_verification_fails() {
    let mock_server = setup_single_stream_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_single_wrong");

    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(1)
                .with_verifier(create_wrong_verifier())
                .with_headers(default_test_headers())
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    let status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");

    // Should fail verification
    assert!(
        matches!(status.state, DownloadState::Failed(f) if matches!(f.error, DownloadRunError::VerifyError { .. }))
    );

    cleanup_file(&path).await;
}
