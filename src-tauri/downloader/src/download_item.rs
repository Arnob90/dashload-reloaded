use crate::bandwidth_limiter::BandwidthLimiter;
use crate::download_data::DownloadData;
use crate::download_run_error::{DownloadRunError, FailureDetails};
use crate::download_status::{DownloadState, DownloadStatus};
use crate::in_place_segment::{InPlaceSegment, SegmentCommand};
use crate::verifier::{VerifierMaybe, VerifyError};
use atomic_time::AtomicDuration;
use futures::future::try_join_all;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::fs;
use tokio::sync::watch;
/// Options for download item creation.
pub enum CreateOpts {
    Segmented { num_segments: u64, filesize: u64 },
    Normal,
}

/// Verification state of the downloaded file.
#[derive(Clone)]
pub enum VerificationState {
    Verifying,
    Verified,
    VerifyFailed(FailureDetails),
}

/// Represents an individual download item being managed, containing multiple segments,
/// status channels, and verification handlers.
pub struct DownloadItem {
    /// The individual file segments comprising this download.
    pub segments: Vec<InPlaceSegment>,
    /// Watch receivers for tracking individual segment status updates.
    pub status_receivers: Vec<tokio::sync::watch::Receiver<DownloadStatus>>,
    /// Local file path where the download is saved.
    pub filepath: PathBuf,
    /// Source URL of the download.
    pub url: String,
    /// Shared, atomically-updatable polling rate.
    pub polling_rate: Arc<AtomicDuration>,
    /// Channel sender for issuing commands (pause, stop) to segments.
    pub segment_command_sender: watch::Sender<SegmentCommand>,
    /// Optional hash verifier for integrity checks.
    pub verifier: VerifierMaybe,
    /// Receiver for the final file verification result state.
    pub verify_result_receiver: watch::Receiver<VerificationState>,
    /// Sender for the final file verification result state.
    pub verify_result_sender: watch::Sender<VerificationState>,
    /// Retry scheme for download
    pub retry_scheme: crate::retry_scheme::RetryScheme,
    /// Time elapsed since the download started
    pub elapsed: AtomicDuration,
    /// Optional bandwidth limit in bytes per second (None for unlimited)
    pub bandwidth_limit: std::sync::Mutex<Option<u64>>,
    /// Shared handle used by all segments; replacing its limiter updates a
    /// running download without changing a limiter shared by other downloads.
    pub bandwidth_limiter: Arc<std::sync::Mutex<Option<Arc<BandwidthLimiter>>>>,
}

impl DownloadItem {
    /// Creates a new `DownloadItem` from persistent `DownloadData`, pre-allocating the file if fresh.
    pub async fn create_from_data(
        client: reqwest::Client,
        mut download_data: DownloadData,
        polling_rate: Arc<AtomicDuration>,
        global_bandwidth_limiter: Option<Arc<BandwidthLimiter>>,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        // 1. Pre-allocate target file on disk if filesize is known
        let file_exists = tokio::fs::metadata(&download_data.filepath).await.is_ok();
        let has_progress = download_data.segments.iter().any(|s| s.last_downloaded > 0);
        let is_fresh = !file_exists || !has_progress;
        if is_fresh {
            for segment in download_data.segments.iter_mut() {
                segment.last_downloaded = 0;
            }
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(is_fresh)
            .open(&download_data.filepath)
            .await?;
        if let Some(filesize) = download_data.length
            && is_fresh
        {
            file.set_len(filesize).await?;
        }

        // 2. Generate segment data definitions
        let segment_datas = download_data.segments;
        
        // 3. Build the effective limiter for this download.
        //    - Per-download limit wins over global only up to the global hard
        //      ceiling: when both are set the download runs at min(global, per_download).
        //    - A single bucket is shared by every segment of this download so
        //      segments do not multiply throughput (4 x 500 B/s != 2000 B/s).
        //    - `0` on either side means unlimited.
        let bandwidth_limiter = match (download_data.bandwidth_limit, global_bandwidth_limiter.as_ref())
        {
            (Some(per_download), Some(global)) => {
                let effective = match global.rate() {
                    0 => per_download, // global unlimited -> per-download governs
                    g if g <= per_download => g, // global is the tighter ceiling
                    _ => per_download, // per-download is tighter
                };
                Some(Arc::new(crate::bandwidth_limiter::BandwidthLimiter::new(effective)))
            }
            (Some(per_download), None) => {
                Some(Arc::new(crate::bandwidth_limiter::BandwidthLimiter::new(per_download)))
            }
            (None, Some(global)) => Some(global.clone()),
            (None, None) => None,
        };
        
        // 4. Initialize InPlaceSegments and collect their receivers
        let bandwidth_limiter = Arc::new(std::sync::Mutex::new(bandwidth_limiter));
        let mut segments = Vec::new();
        let mut status_receivers = Vec::new();
        let (segment_commander, reciever) = watch::channel(SegmentCommand::Nothing);
        for data in segment_datas {
            let req_reciever = reciever.clone();
            let (segment, rx) = InPlaceSegment::new(
                client.clone(),
                data,
                polling_rate.clone(),
                req_reciever,
                download_data.state.clone(),
                download_data.retry_scheme.clone(),
                bandwidth_limiter.clone(),
            )
            .await?;
            segments.push(segment);
            status_receivers.push(rx);
        }
        let (sender, receiver) = watch::channel(VerificationState::Verifying);
        let item = Arc::new(Self {
            segments,
            status_receivers,
            filepath: download_data.filepath,
            url: download_data.url,
            polling_rate,
            segment_command_sender: segment_commander,
            verifier: download_data.verifier.clone(),
            verify_result_receiver: receiver,
            verify_result_sender: sender,
            retry_scheme: download_data.retry_scheme,
            elapsed: AtomicDuration::new(Duration::from_millis(download_data.elapsed_ms)),
            bandwidth_limit: std::sync::Mutex::new(download_data.bandwidth_limit),
            bandwidth_limiter,
        });
        Ok(item)
    }
    pub async fn verify(
        &self,
        filepath: PathBuf,
        verifier: VerifierMaybe,
    ) -> Result<bool, VerifyError> {
        tokio::task::spawn_blocking(move || verifier.verify_with_hash(&filepath))
            .await
            .map_err(|e| {
                VerifyError::IOError(std::io::Error::other(format!(
                    "Verification task panicked {}",
                    e
                )))
            })?
    }

    /// Starts all segments concurrently, manages pause/stop lifecycles, and triggers post-download verification.
    pub async fn start(&self) -> Result<(), DownloadRunError> {
        let mut futures = Vec::new();
        for segment in &self.segments {
            futures.push(segment.start());
        }
        tokio::select! {
            results = try_join_all(futures) => {
                if *self.segment_command_sender.borrow() == SegmentCommand::Stop {
                    //TODO: Warn user if file deletion fails
                    let _ = tokio::fs::remove_file(&self.filepath).await;
                }
                if *self.segment_command_sender.borrow() == SegmentCommand::Pause {
                    return Ok(());
                }
                results?;
            }
            _ = self.increment_elapsed_task() => {
            }
        }
        // Run all segment workers concurrently
        let verify_clone = self.verifier.clone();
        let filepath_clone = self.filepath.clone();
        // Signal that verification is starting
        let _ = self.verify_result_sender.send(VerificationState::Verifying);
        let verified =
            tokio::task::spawn_blocking(move || verify_clone.verify_with_hash(&filepath_clone))
                .await
                .map_err(|e| DownloadRunError::DiskError {
                    message: format!("Verification task panicked {}", e),
                    path: None,
                })?;
        match verified {
            Ok(true) => {}
            Ok(false) => unreachable!("verify_with_hash returns Err on mismatch"),
            Err(VerifyError::HashMismatch { expected, actual }) => {
                let err = DownloadRunError::VerifyError { expected, actual };
                let details = FailureDetails::new(err.clone());
                let _ = self
                    .verify_result_sender
                    .send(VerificationState::VerifyFailed(details));
                return Err(err);
            }
            Err(VerifyError::IOError(io)) => {
                let err = DownloadRunError::DiskError {
                    message: format!("IO error during verification: {}", io),
                    path: Some(self.filepath.display().to_string()),
                };
                let details = FailureDetails::new(err.clone());
                let _ = self
                    .verify_result_sender
                    .send(VerificationState::VerifyFailed(details));
                return Err(err);
            }
        }
        let _ = self.verify_result_sender.send(VerificationState::Verified);
        Ok(())
    }

    pub async fn increment_elapsed_task(&self) {
        let mut last_tick = tokio::time::Instant::now();
        let mut interval =
            tokio::time::interval(self.polling_rate.load(std::sync::atomic::Ordering::SeqCst));
        loop {
            interval.tick().await;
            let elapsed_since_last_tick = last_tick.elapsed();
            let current_status = self.get_status();
            if matches!(current_status.state, DownloadState::Running { .. }) {
                self.elapsed.fetch_saturating_add(
                    elapsed_since_last_tick,
                    std::sync::atomic::Ordering::SeqCst,
                );
            }
            match current_status.state {
                DownloadState::Stopped
                | DownloadState::Completed { .. }
                | DownloadState::Failed(_)
                | DownloadState::Paused => {
                    break;
                }
                _ => {}
            }
            last_tick = tokio::time::Instant::now();
        }
    }

    /// Computes aggregated status across all active segment receivers (Instantaneous).
    pub fn get_status(&self) -> DownloadStatus {
        let mut total_downloaded: u64 = 0;
        let mut total_speed: f64 = 0.0;
        let mut total_filesize: Option<u64> = Some(0);
        let mut all_completed = true;
        let mut all_retrying = true;
        let mut any_failed = None;
        let mut any_paused = false;
        let mut any_stopped = false;
        let mut total_retry_attempts_across_segments: u32 = 0;
        let mut longest_wait_secs_before_retry: u64 = 0;

        for rx in &self.status_receivers {
            let status = rx.borrow();
            total_downloaded += status.downloaded;

            if let Some(t) = status.total {
                total_filesize = total_filesize.map(|acc| acc + t);
            } else {
                total_filesize = None;
            }

            match &status.state {
                DownloadState::Running { download_speed } => {
                    total_speed += download_speed;
                    all_completed = false;
                    all_retrying = false;
                }
                DownloadState::Completed { .. } => {
                    all_retrying = false;
                }
                DownloadState::Failed(failure) => {
                    any_failed = Some(failure.clone());
                    all_completed = false;
                    all_retrying = false;
                }
                DownloadState::Paused => {
                    any_paused = true;
                    all_completed = false;
                    all_retrying = false;
                }
                DownloadState::Stopped => {
                    all_completed = false;
                    any_stopped = true;
                    all_retrying = false;
                }
                DownloadState::Verifying => {
                    all_retrying = false;
                }
                DownloadState::Retrying {
                    attempt,
                    max_attempts: _,
                    wait_secs,
                } => {
                    all_completed = false;
                    total_retry_attempts_across_segments += *attempt;
                    longest_wait_secs_before_retry = longest_wait_secs_before_retry.max(*wait_secs);
                }
            }
        }

        let mut overall_state = if let Some(err) = any_failed {
            DownloadState::Failed(err)
        } else if all_completed {
            DownloadState::Completed {
                size: total_downloaded,
            }
        } else if any_paused {
            DownloadState::Paused
        } else if any_stopped {
            DownloadState::Stopped
        } else if all_retrying {
            DownloadState::Retrying {
                attempt: total_retry_attempts_across_segments,
                max_attempts: self.retry_scheme.max_attempts,
                wait_secs: longest_wait_secs_before_retry,
            }
        } else {
            DownloadState::Running {
                download_speed: total_speed,
            }
        };
        if let DownloadState::Completed { .. } = overall_state {
            overall_state = match &*self.verify_result_receiver.borrow() {
                VerificationState::Verifying => DownloadState::Verifying,
                VerificationState::VerifyFailed(details) => DownloadState::Failed(details.clone()),
                VerificationState::Verified => overall_state,
            }
        }

        DownloadStatus {
            total: total_filesize,
            downloaded: total_downloaded,
            state: overall_state,
        }
    }

    /// Generates up-to-date DownloadData payload for JSON serialization
    pub fn snapshot_data(&self) -> DownloadData {
        DownloadData {
            url: self.url.clone(),
            filepath: self.filepath.clone(),
            length: self.get_total_filesize(),
            segments: self
                .segments
                .iter()
                .map(|segment| segment.snapshot())
                .collect(),
            state: self.get_status().state,
            verifier: self.verifier.clone(),
            retry_scheme: self.retry_scheme.clone(),
            elapsed_ms: self
                .elapsed
                .load(std::sync::atomic::Ordering::SeqCst)
                .as_millis() as u64,
            bandwidth_limit: *self.bandwidth_limit.lock().expect("bandwidth limit poisoned"),
        }
    }

    /// Helper to get total filesize across segments
    fn get_total_filesize(&self) -> Option<u64> {
        let mut total_size = 0;
        for rx in &self.status_receivers {
            let status = rx.borrow();
            total_size += status.total?;
        }
        Some(total_size)
    }
    pub fn pause(&self) {
        let _ = self.segment_command_sender.send(SegmentCommand::Pause);
    }
    pub async fn stop(&self) {
        let _ = self.segment_command_sender.send(SegmentCommand::Stop);
        // When a download is already paused, the segment workers have exited
        // and won't process the Stop command. Force each segment to Stopped and
        // remove the partial file so the UI reflects the user's intent.
        // Echo each segment's *own* status back with only the state replaced —
        // broadcasting the aggregate would corrupt every segment's channel
        // (get_status sums all receivers, and snapshot() persists the inflated
        // value as last_downloaded for every segment).
        let current = self.get_status();
        if matches!(current.state, DownloadState::Paused) {
            for (segment, rx) in self.segments.iter().zip(&self.status_receivers) {
                let mut status = rx.borrow().clone();
                status.state = DownloadState::Stopped;
                let _ = segment.sender.send(status);
            }
            let _ = tokio::fs::remove_file(&self.filepath).await;
        }
    }
}
