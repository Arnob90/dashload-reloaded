//! Rate limiter tests double as examples of configuring limits in an application.
use dashload_downloader::download_manager::{DownloadManager, ManagerError};
use dashload_downloader::download_options::DownloadOptions;
use dashload_downloader::download_status::DownloadState;
use dashload_downloader::rate_limiter::BandwidthLimiter;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::Instant;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const SPEED_TOLERANCE: f64 = 0.25;

struct RangePayload(Vec<u8>);

impl Respond for RangePayload {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let Some(range) = request
            .headers
            .get("range")
            .and_then(|value| value.to_str().ok())
        else {
            return ResponseTemplate::new(200).set_body_bytes(self.0.clone());
        };
        let Some((start, end)) = range
            .strip_prefix("bytes=")
            .and_then(|range| range.split_once('-'))
            .and_then(|(start, end)| {
                Some((start.parse::<usize>().ok()?, end.parse::<usize>().ok()?))
            })
        else {
            return ResponseTemplate::new(416);
        };
        if start > end || end >= self.0.len() {
            return ResponseTemplate::new(416);
        }
        ResponseTemplate::new(206)
            .insert_header(
                "content-range",
                format!("bytes {start}-{end}/{}", self.0.len()),
            )
            .set_body_bytes(self.0[start..=end].to_vec())
    }
}

fn manager_with_global_limit(bytes_per_sec: Option<u64>) -> DownloadManager {
    DownloadManager::new(
        reqwest::Client::new(),
        50,
        BandwidthLimiter::new(bytes_per_sec),
    )
}

async fn serve_payload(server: &MockServer, route: &str, payload: &[u8]) {
    // HEAD lets the manager discover the known file size; GET serves the bytes.
    Mock::given(method("HEAD"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).insert_header("content-length", payload.len()))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(payload.to_vec()))
        .mount(server)
        .await;
}

fn temp_path(dir: &TempDir, name: &str) -> PathBuf {
    dir.path().join(name)
}

async fn await_completion(manager: &DownloadManager, id: &str) {
    tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            let status = manager.get_item_status(id).expect("download status exists");
            match status.state {
                DownloadState::Completed { .. } => return,
                DownloadState::Failed(ref failure) => panic!("download failed: {failure:?}"),
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .expect("download completion timed out");
}

fn assert_rate_near(label: &str, bytes: u64, elapsed: Duration, target_bps: u64) {
    let observed_bps = bytes as f64 / elapsed.as_secs_f64();
    let low = target_bps as f64 * (1.0 - SPEED_TOLERANCE);
    let high = target_bps as f64 * (1.0 + SPEED_TOLERANCE);
    assert!(
        (low..=high).contains(&observed_bps),
        "{label}: expected {target_bps} B/s ±25%, observed {observed_bps:.0} B/s for {bytes} bytes in {elapsed:?}"
    );
}

async fn download_and_measure(
    manager: &DownloadManager,
    server: &MockServer,
    dir: &TempDir,
    route: &str,
    name: &str,
    payload: &[u8],
) -> (String, Duration, PathBuf) {
    serve_payload(server, route, payload).await;
    let output = temp_path(dir, name);
    let started = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}{}", server.uri(), route), output.clone())
                .with_segments(1),
        )
        .await
        .expect("download should be accepted");
    await_completion(manager, &id).await;
    (id, started.elapsed(), output)
}

#[tokio::test]
async fn bandwidth_limiter_usage_and_sustained_speed() {
    // Rates use bytes per second. `None` and `Some(0)` both disable throttling.
    let limiter = BandwidthLimiter::unlimited();
    assert_eq!(limiter.get_limit(), None);
    limiter.acquire(0).await;
    limiter.set_limit(Some(8 * 1024));
    assert_eq!(limiter.get_limit(), Some(8 * 1024));

    // Consume the initial burst before timing the sustained rate window.
    limiter.acquire(8 * 1024).await;
    let bytes = 4 * 8 * 1024;
    let started = Instant::now();
    limiter.acquire(bytes).await;
    assert_rate_near("direct limiter", bytes as u64, started.elapsed(), 8 * 1024);

    // Clones share dynamic settings, and both documented unlimited values work.
    let shared = limiter.clone();
    shared.set_limit(Some(16 * 1024));
    assert_eq!(limiter.get_limit(), Some(16 * 1024));
    shared.set_limit(Some(0));
    assert_eq!(limiter.get_limit(), None);
    shared.set_limit(Some(8 * 1024));
    shared.set_limit(None);
    assert_eq!(limiter.get_limit(), None);
}

#[tokio::test]
async fn global_limit_caps_single_stream_download_and_preserves_bytes() {
    let target = 16 * 1024;
    let payload = vec![0x5a; target as usize * 8]; // long enough to average out the initial burst
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();

    // Pass a limited BandwidthLimiter to the manager to cap every download.
    let manager = manager_with_global_limit(Some(target));
    let (_, elapsed, output) = download_and_measure(
        &manager,
        &server,
        &dir,
        "/global.bin",
        "global.bin",
        &payload,
    )
    .await;
    assert_rate_near("global item speed", payload.len() as u64, elapsed, target);
    assert_eq!(tokio::fs::read(output).await.unwrap(), payload);
}

#[tokio::test]
async fn item_limit_caps_download_and_unknown_ids_are_rejected() {
    let target = 16 * 1024;
    let payload = vec![0x37; target as usize * 8];
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let manager = manager_with_global_limit(None);
    assert!(matches!(
        manager.set_item_rate_limit("missing", Some(target)),
        Err(ManagerError::IdDoesNotExist)
    ));

    serve_payload(&server, "/item.bin", &payload).await;
    let output = temp_path(&dir, "item.bin");
    let started = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/item.bin", server.uri()), output.clone())
                .with_segments(1)
                .with_rate_limit(Some(target)),
        )
        .await
        .unwrap();
    await_completion(&manager, &id).await;
    assert_rate_near(
        "item speed",
        payload.len() as u64,
        started.elapsed(),
        target,
    );
    assert_eq!(tokio::fs::read(output).await.unwrap(), payload);
}

#[tokio::test]
async fn stricter_global_and_item_limit_controls_download_speed() {
    let global_target = 24 * 1024;
    let item_target = 12 * 1024;
    let payload = vec![0xa5; item_target as usize * 8];
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let manager = manager_with_global_limit(Some(global_target));

    serve_payload(&server, "/combined.bin", &payload).await;
    let output = temp_path(&dir, "combined.bin");
    let started = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/combined.bin", server.uri()), output.clone())
                .with_segments(1)
                .with_rate_limit(Some(item_target)),
        )
        .await
        .unwrap();
    await_completion(&manager, &id).await;
    assert_rate_near(
        "combined speed",
        payload.len() as u64,
        started.elapsed(),
        item_target,
    );
    assert_eq!(tokio::fs::read(output).await.unwrap(), payload);
}

#[tokio::test]
async fn concurrent_downloads_share_the_global_limit() {
    let target = 16 * 1024;
    let payload = vec![0xc3; target as usize * 6];
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let manager = manager_with_global_limit(Some(target));
    // Start both transfers together so the measurement is aggregate throughput.
    let second_payload = vec![0x6d; target as usize * 6];
    serve_payload(&server, "/second.bin", &second_payload).await;
    let second_path = temp_path(&dir, "second.bin");
    let first_path2 = temp_path(&dir, "first-concurrent.bin");
    serve_payload(&server, "/third.bin", &payload).await;
    let started = Instant::now();
    let first_concurrent = manager
        .add_download(
            DownloadOptions::new(format!("{}/third.bin", server.uri()), first_path2.clone())
                .with_segments(1),
        )
        .await
        .unwrap();
    let second = manager
        .add_download(
            DownloadOptions::new(format!("{}/second.bin", server.uri()), second_path.clone())
                .with_segments(1),
        )
        .await
        .unwrap();
    await_completion(&manager, &first_concurrent).await;
    await_completion(&manager, &second).await;
    let elapsed = started.elapsed();
    let total = (payload.len() + second_payload.len()) as u64;
    assert_rate_near("aggregate global speed", total, elapsed, target);
    assert_eq!(tokio::fs::read(first_path2).await.unwrap(), payload);
    assert_eq!(tokio::fs::read(second_path).await.unwrap(), second_payload);
}

#[tokio::test]
async fn segmented_downloads_share_the_per_item_limit() {
    let target = 16 * 1024;
    let payload = vec![0x91; target as usize * 8];
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/segmented.bin"))
        .respond_with(ResponseTemplate::new(200).insert_header("content-length", payload.len()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/segmented.bin"))
        .respond_with(RangePayload(payload.clone()))
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let output = temp_path(&dir, "segmented.bin");
    let manager = manager_with_global_limit(None);
    let started = Instant::now();
    let id = manager
        .add_download(
            DownloadOptions::new(format!("{}/segmented.bin", server.uri()), output.clone())
                .with_segments(4)
                .with_rate_limit(Some(target)),
        )
        .await
        .unwrap();
    await_completion(&manager, &id).await;
    assert_rate_near(
        "segmented item speed",
        payload.len() as u64,
        started.elapsed(),
        target,
    );
    assert_eq!(tokio::fs::read(output).await.unwrap(), payload);
}
