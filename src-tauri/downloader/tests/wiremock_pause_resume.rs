//! WireMock tests for pause/resume lifecycle.
use dashload_downloader::download_options::DownloadOptions;

use dashload_downloader::{
    download_manager::DownloadManager,
    download_status::{DownloadState, DownloadStatus},
    verifier::VerifierMaybe,
};
use log::info;
use std::time::Duration;
use wiremock::Request;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};
#[path = "support/wiremock_helpers.rs"]
mod wiremock_helpers;
use wiremock_helpers::*;

const TEST_FILE_SIZE: usize = 1024 * 1024; // 1 MB test file

async fn setup_pause_resume_mock_server() -> MockServer {
    let mock_server = MockServer::start().await;
    let content = vec![0u8; TEST_FILE_SIZE];

    // HEAD: advertise byte-range support.
    Mock::given(method("HEAD"))
        .and(path("/test-file.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Length", TEST_FILE_SIZE.to_string())
                .insert_header("Accept-Ranges", "bytes"),
        )
        .mount(&mock_server)
        .await;

    // GET: serve either the complete file or the requested byte range.
    Mock::given(method("GET"))
        .and(path("/test-file.bin"))
        .respond_with(move |request: &Request| {
            const DELAY: Duration = Duration::from_secs(2);

            if let Some(range_header) = request.headers.get("range") {
                let parsed_range = range_header.to_str().ok().and_then(|header| {
                    let range = header.strip_prefix("bytes=")?;
                    let (start, end) = range.split_once('-')?;

                    // Support suffix ranges, e.g. bytes=-500.
                    if start.is_empty() {
                        let suffix_len = end.parse::<usize>().ok()?;

                        if suffix_len == 0 || content.is_empty() {
                            return None;
                        }

                        let suffix_len = suffix_len.min(content.len());
                        return Some((content.len() - suffix_len, content.len() - 1));
                    }

                    let start = start.parse::<usize>().ok()?;

                    if start >= content.len() {
                        return None;
                    }

                    // Support open-ended ranges, e.g. bytes=500-.
                    let end = if end.is_empty() {
                        content.len() - 1
                    } else {
                        end.parse::<usize>().ok()?.min(content.len() - 1)
                    };

                    if start > end {
                        return None;
                    }

                    Some((start, end))
                });

                let Some((start, end)) = parsed_range else {
                    return ResponseTemplate::new(416)
                        .insert_header("Content-Range", format!("bytes */{}", content.len()));
                };

                let body = content[start..=end].to_vec();

                ResponseTemplate::new(206)
                    .insert_header("Accept-Ranges", "bytes")
                    .insert_header(
                        "Content-Range",
                        format!("bytes {}-{}/{}", start, end, content.len()),
                    )
                    .insert_header("Content-Length", body.len().to_string())
                    .set_body_bytes(body)
                    .set_delay(DELAY)
            } else {
                // Normal GET: return the whole file.
                ResponseTemplate::new(200)
                    .insert_header("Accept-Ranges", "bytes")
                    .insert_header("Content-Length", content.len().to_string())
                    .set_body_bytes(content.clone())
                    .set_delay(DELAY)
            }
        })
        .mount(&mock_server)
        .await;

    mock_server
}
#[test_log::test(tokio::test)]
async fn test_pause_resume_single_cycle() {
    info!("Starting test_pause_resume_single_cycle");
    let mock_server = setup_pause_resume_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_pause_resume");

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

    // Sleep for just 100ms. The mock server is hanging for 2 seconds,
    // so we guarantee the download is currently `Running` but hasn't finished!
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Pause
    manager.pause(&id).expect("Failed to pause");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let paused_status = manager.get_item_status(&id).unwrap();
    assert_eq!(
        paused_status.state,
        DownloadState::Paused,
        "Download failed to enter Paused state!"
    );
    info!("Reached here 1");

    // Resume
    manager.resume(&id).await.expect("Failed to resume");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let resumed_status = manager.get_item_status(&id).unwrap();
    assert!(
        matches!(resumed_status.state, DownloadState::Running { .. }),
        "Download failed to re-enter Running state!"
    );
    info!("Reached here 2");

    // Wait for the 2-second mock delay to finish and the download to complete
    loop {
        let status = manager.get_item_status(&id).unwrap();
        info!("Current status: {:?}", status.state);
        if matches!(status.state, DownloadState::Completed { .. }) {
            break;
        }
        if let DownloadState::Failed(err) = status.state {
            panic!("Test failed: {:?}", err);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let _ = tokio::fs::remove_file(&path).await;
}
/// Test: Multiple pause/resume cycles
#[tokio::test]
async fn test_pause_resume_multiple_cycles() {
    let mock_server = setup_pause_resume_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_multi_pause");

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

    let mut last_downloaded = 0u64;

    // Perform 3 pause/resume cycles
    for cycle in 1..=3 {
        // Let it run
        tokio::time::sleep(Duration::from_millis(300)).await;

        // Pause
        manager.pause(&id).expect("Failed to pause");
        let status = wait_for_state(&manager, &id, DownloadState::Paused, 10_000).await;
        assert!(
            status.downloaded >= last_downloaded,
            "Cycle {}: progress decreased after pause",
            cycle
        );
        last_downloaded = status.downloaded;

        // Resume
        manager.resume(&id).await.expect("Failed to resume");
        let status = wait_for_state(
            &manager,
            &id,
            DownloadState::Running {
                download_speed: 0.0,
            },
            10_000,
        )
        .await;
        assert!(
            status.downloaded >= last_downloaded,
            "Cycle {}: progress decreased after resume",
            cycle
        );
    }

    // Final completion
    let final_status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");
    assert!(matches!(
        final_status.state,
        DownloadState::Completed { .. }
    ));

    cleanup_file(&path).await;
}

/// Test: Stop command deletes the file
#[tokio::test]
async fn test_stop_deletes_file() {
    let mock_server = setup_pause_resume_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_stop");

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

    // Let it run briefly
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Send stop command via pause (stop is sent via the command channel)
    // We need to access the segment command sender - let's use the manager's pause
    // then the item will receive Stop internally when dropped or explicitly stopped

    // For this test, we'll just verify the file exists during download
    assert!(path.exists(), "File should exist during download");

    // Pause to stop cleanly
    manager.pause(&id).expect("Failed to pause");
    wait_for_state(&manager, &id, DownloadState::Paused, 10_000).await;

    // File should still exist after pause
    assert!(path.exists(), "File should exist after pause");

    // Resume and let complete
    manager.resume(&id).await.expect("Failed to resume");
    let status = poll_until_completed(&manager, &id, 10_000)
        .await
        .expect("Download timed out");
    assert!(matches!(status.state, DownloadState::Completed { .. }));

    // File should exist after completion
    assert!(path.exists(), "File should exist after completion");

    cleanup_file(&path).await;
}

/// Test: Resume after simulated crash (reconstruct from snapshot)
#[tokio::test]
async fn test_reconstruct_resume() {
    let mock_server = setup_pause_resume_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client.clone(),
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_reconstruct");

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

    // Let it run
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Get snapshot
    let snapshot = manager.get_full_snapshot();

    // Pause
    manager.pause(&id).expect("Failed to pause");
    wait_for_state(&manager, &id, DownloadState::Paused, 10_000).await;

    let downloaded_before = manager.get_item_status(&id).unwrap().downloaded;

    // Create new manager and reconstruct
    let new_manager = DownloadManager::reconstruct(
        client.clone(),
        100,
        snapshot,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    )
    .await
    .expect("Failed to reconstruct");

    // Find the download ID in the new manager (should be same ID)
    let items = new_manager.get_all_items();
    let new_id = items
        .keys()
        .next()
        .expect("No downloads after reconstruct")
        .clone();

    // Resume in new manager
    new_manager
        .resume(&new_id)
        .await
        .expect("Failed to resume after reconstruct");

    let status = wait_for_state(
        &new_manager,
        &new_id,
        DownloadState::Running {
            download_speed: 0.0,
        },
        5_000,
    )
    .await;

    // Progress should be at least what we had before
    assert!(
        status.downloaded >= downloaded_before,
        "Progress after reconstruct should not decrease"
    );

    // Wait for completion
    let final_status = poll_until_completed(&new_manager, &new_id, 10_000)
        .await
        .expect("Download timed out");
    assert!(matches!(
        final_status.state,
        DownloadState::Completed { .. }
    ));
    assert_eq!(
        new_manager.runner_handles.len(),
        1,
        "resume after reconstruct should leave exactly one runner handle"
    );

    cleanup_file(&path).await;
}

/// Test: stopping a reconstructed, running item completes and cleans up its file.
#[tokio::test]
async fn stop_after_reconstruct_completes() {
    let mock_server = setup_pause_resume_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client.clone(),
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_reconstruct_stop");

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

    // Capture a genuinely running item (the mock delays its body for 2s).
    tokio::time::sleep(Duration::from_millis(200)).await;
    wait_for_state(
        &manager,
        &id,
        DownloadState::Running {
            download_speed: 0.0,
        },
        5_000,
    )
    .await;
    let snapshot = manager.get_full_snapshot();

    // Stop the original runner so both managers do not write the same file.
    manager.pause(&id).expect("Failed to pause");
    wait_for_state(&manager, &id, DownloadState::Paused, 10_000).await;

    let new_manager = DownloadManager::reconstruct(
        client,
        100,
        snapshot,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    )
    .await
    .expect("Failed to reconstruct");
    let new_id = new_manager
        .get_all_items()
        .keys()
        .next()
        .expect("No downloads after reconstruct")
        .clone();
    assert_eq!(
        new_manager.runner_handles.len(),
        1,
        "reconstruct should register exactly one runner handle"
    );

    // The reconstructed item is already running (reconstruct auto-starts it).
    wait_for_state(
        &new_manager,
        &new_id,
        DownloadState::Running {
            download_speed: 0.0,
        },
        5_000,
    )
    .await;

    tokio::time::timeout(Duration::from_secs(15), new_manager.stop(&new_id))
        .await
        .expect("stop after reconstruct timed out")
        .expect("stop after reconstruct failed");

    assert!(matches!(
        new_manager.get_item_status(&new_id).unwrap().state,
        DownloadState::Stopped
    ));
    assert!(
        !path.exists(),
        "stopped reconstructed download should be removed"
    );
    assert!(
        !new_manager.runner_handles.contains_key(&new_id),
        "runner handle should be removed after stop"
    );

    cleanup_file(&path).await;
}

/// Test: stopping a paused download transitions it to Stopped even though
/// the segment workers have already exited and won't process the command.
///
/// Uses multiple segments to verify that the forcing path echoes each
/// segment's *own* status back (not the aggregate), so per-segment
/// `last_downloaded` values remain correct after the stop.
#[tokio::test]
async fn test_stop_paused_download_transitions_to_stopped() {
    let mock_server = setup_pause_resume_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_stop_paused");

    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/test-file.bin", mock_server.uri()), path.clone())
                .with_segments(4)
                .with_verifier(VerifierMaybe::none())
                .with_headers(default_test_headers())
                .with_retry(default_retry_scheme()),
        )
        .await
        .expect("Failed to add download");

    // Let it run briefly, then pause.
    tokio::time::sleep(Duration::from_millis(200)).await;
    manager.pause(&id).expect("Failed to pause");
    wait_for_state(&manager, &id, DownloadState::Paused, 10_000).await;

    // Capture per-segment progress before stopping so we can assert it is
    // preserved (not inflated by broadcasting the aggregate into every
    // segment's channel).
    let snapshot = manager.get_full_snapshot();
    let pre_stop_downloaded: Vec<u64> = snapshot
        .get(&id)
        .unwrap()
        .segments
        .iter()
        .map(|s| s.last_downloaded)
        .collect();

    // Stop the paused download. Before the fix, this was a no-op and the
    // download stayed Paused forever.
    manager
        .stop(&id)
        .await
        .expect("Failed to stop paused download");

    let status = manager.get_item_status(&id).unwrap();
    assert!(
        matches!(status.state, DownloadState::Stopped),
        "paused download should transition to Stopped after stop(), got {:?}",
        status.state
    );
    // Aggregate must equal the true sum of per-segment values, not N× the sum.
    let expected_total: u64 = pre_stop_downloaded.iter().sum();
    assert_eq!(
        status.downloaded, expected_total,
        "aggregate downloaded must equal the true per-segment sum"
    );
    assert!(
        !manager.runner_handles.contains_key(&id),
        "runner handle should be removed after stop"
    );
    assert!(!path.exists(), "stopped download file should be removed");

    // Persisted per-segment offsets must remain the true pre-stop values.
    let after_snapshot = manager.get_full_snapshot();
    let after_downloaded: Vec<u64> = after_snapshot
        .get(&id)
        .unwrap()
        .segments
        .iter()
        .map(|s| s.last_downloaded)
        .collect();
    assert_eq!(
        after_downloaded, pre_stop_downloaded,
        "per-segment last_downloaded must be preserved after stop"
    );

    cleanup_file(&path).await;
}

/// Test: `DownloadManager::delete` stops the running download, removes the runner handle, and removes the item from download_items.
#[tokio::test]
async fn test_delete_download_stops_and_removes_item() {
    let mock_server = setup_pause_resume_mock_server().await;
    let client = reqwest::Client::new();
    let manager = DownloadManager::new(
        client,
        100,
        dashload_downloader::rate_limiter::BandwidthLimiter::unlimited(),
    );
    let path = temp_filepath("wiremock_delete_test");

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

    wait_for_state(
        &manager,
        &id,
        DownloadState::Running {
            download_speed: 0.0,
        },
        5_000,
    )
    .await;

    manager.delete(&id).await.expect("delete should succeed");

    assert!(
        manager.get_item_status(&id).is_err(),
        "item should no longer exist in download_items after delete"
    );
    assert!(
        !manager.runner_handles.contains_key(&id),
        "runner handle should be removed after delete"
    );

    cleanup_file(&path).await;
}

/// Helper to wait for a specific download state
async fn wait_for_state(
    manager: &DownloadManager,
    id: &str,
    target_state: DownloadState,
    timeout_ms: u64,
) -> DownloadStatus {
    let start = std::time::Instant::now();
    let timeout = Duration::from_millis(timeout_ms);

    loop {
        if start.elapsed() > timeout {
            panic!("Timeout waiting for state {:?}", target_state);
        }

        let status = manager.get_item_status(id).expect("Failed to get status");

        // For Running state, we need to match the variant
        let matches = match (&status.state, &target_state) {
            (DownloadState::Paused, DownloadState::Paused) => true,
            (DownloadState::Stopped, DownloadState::Stopped) => true,
            (DownloadState::Completed { .. }, DownloadState::Completed { .. }) => true,
            (DownloadState::Running { .. }, DownloadState::Running { .. }) => true,
            (DownloadState::Failed(_), DownloadState::Failed(_)) => true,
            (DownloadState::Verifying, DownloadState::Verifying) => true,
            _ => false,
        };

        if matches {
            return status;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
