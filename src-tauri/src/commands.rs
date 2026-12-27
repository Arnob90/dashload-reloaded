use crate::api_error::ApiError;
use downloader::download_data::DownloadData;
use downloader::download_manager::{DownloadManager, ManagerError};
use downloader::download_options::DownloadOptions;
use downloader::download_status::DownloadStatus;
use downloader::get_download_info::{get_download_info, DownloadInfo, DownloadInfoGetError};
use downloader::request_headers::RequestHeaders;
use downloader::serialization_error::DataSerializationError;
use downloader::verifier::VerifierMaybe;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use tauri::ipc::Invoke;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::{oneshot, watch};

/// Resolves cross-platform app data path: %APPDATA%/bundle_id/downloads.json
pub fn get_session_file_path(app: &AppHandle) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let app_data_dir = app.path().app_data_dir()?;
    if !app_data_dir.exists() {
        std::fs::create_dir_all(&app_data_dir)?;
    }
    Ok(app_data_dir.join("downloads.json"))
}

// Ensure these fields are pub if created in lib.rs
pub struct AppState {
    pub client: reqwest::Client,
    pub download_manager: DownloadManager,
    pub config: watch::Sender<crate::config_file::Config>,
    pub config_rx: watch::Receiver<crate::config_file::Config>,
}

#[tauri::command]
async fn set_config_file(
    state: State<'_, AppState>,
    config: crate::config_file::Config,
) -> Result<(), ()> {
    // Persist to disk so config survives restarts.
    if let Err(e) = confy::store("dashload", None, &config) {
        eprintln!("Warning: Failed to save config file: {:?}", e);
        return Err(());
    }
    // Broadcast the new config to any watchers and update polling interval.
    let _ = state.config.send(config.clone());
    // Hot-swap the DownloadManager polling interval when config changes.
    let _ = state
        .download_manager
        .set_poll_every(config.polling_rate_ms);
    let _ = state
        .download_manager
        .set_global_rate_limit(config.global_rate_limit);
    Ok(())
}
#[tauri::command]
fn get_global_rate_limit(state: State<'_, AppState>) -> Option<u64> {
    state.download_manager.global_rate_limiter.get_limit()
}

#[tauri::command]
async fn set_per_download_rate_limit(
    state: State<'_, AppState>,
    id: &str,
    limit: Option<u64>,
) -> Result<(), ApiError<ManagerError>> {
    state.download_manager.set_item_rate_limit(id, limit)?;
    Ok(())
}

#[tauri::command]
async fn add_download(
    state: State<'_, AppState>,
    opts: DownloadOptions,
) -> Result<String, ApiError<ManagerError>> {
    Ok(state.download_manager.add_download(opts).await?)
}

#[tauri::command]
async fn open_file(app: AppHandle) -> Option<String> {
    let (sender, receiver) = oneshot::channel::<Option<String>>();
    app.dialog().file().pick_folder(move |folder_chosen| {
        let chosen_folder_str = folder_chosen.map(|f| f.to_string());
        let _ = sender.send(chosen_folder_str);
    });
    match receiver.await {
        Ok(file_path_option) => Some(file_path_option?),
        Err(_) => None,
    }
}
#[tauri::command]
async fn get_config_file(state: State<'_, AppState>) -> Result<crate::config_file::Config, ()> {
    let rx = state.config.subscribe();
    let config = rx.borrow().clone();
    drop(rx);
    Ok(config)
}

#[tauri::command]
fn get_status(state: State<'_, AppState>) -> HashMap<String, DownloadStatus> {
    state.download_manager.get_all_items()
}

#[tauri::command]
fn get_item_status(
    state: State<'_, AppState>,
    id: &str,
) -> Result<DownloadStatus, ApiError<ManagerError>> {
    Ok(state.download_manager.get_item_status(id)?)
}

#[tauri::command]
async fn get_download_metadata(
    state: State<'_, AppState>,
    url: &str,
    request_headers: RequestHeaders,
) -> Result<DownloadInfo, ApiError<DownloadInfoGetError>> {
    let headers = request_headers
        .to_header_map()
        .map_err(|e| DownloadInfoGetError::RequestError(e.to_string()))?;
    Ok(get_download_info(state.client.clone(), url, headers).await?)
}

#[tauri::command]
fn pause(state: State<'_, AppState>, id: &str) -> Result<(), ApiError<ManagerError>> {
    state.download_manager.pause(id)?;
    Ok(())
}

#[tauri::command]
async fn resume(state: State<'_, AppState>, id: &str) -> Result<(), ApiError<ManagerError>> {
    state.download_manager.resume(id).await?;
    Ok(())
}

#[tauri::command]
fn get_data(state: State<'_, AppState>) -> HashMap<String, DownloadData> {
    state.download_manager.get_full_snapshot()
}

#[tauri::command]
async fn retry_download(
    state: State<'_, AppState>,
    id: &str,
) -> Result<String, ApiError<ManagerError>> {
    Ok(state.download_manager.retry(id).await?)
}

#[tauri::command]
async fn save_session(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), ApiError<DataSerializationError>> {
    let path = get_session_file_path(&app)
        .map_err(|e| ApiError::new(DataSerializationError::IoError(e.to_string())))?;
    state.download_manager.save_session(&path).await?;
    Ok(())
}

#[tauri::command]
async fn delete_download(
    state: State<'_, AppState>,
    id: &str,
) -> Result<(), ApiError<ManagerError>> {
    state.download_manager.delete(id).await?;
    Ok(())
}

#[tauri::command]
async fn stop_download(state: State<'_, AppState>, id: &str) -> Result<(), ApiError<ManagerError>> {
    state.download_manager.stop(id).await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VerifyDownloadRequest {
    id: String,
    verifier: VerifierMaybe,
}

#[tauri::command]
async fn verify_download(
    state: State<'_, AppState>,
    request: VerifyDownloadRequest,
) -> Result<(), ApiError<ManagerError>> {
    state
        .download_manager
        .verify_download(&request.id, request.verifier)
        .await?;
    Ok(())
}

pub fn get_handlers() -> impl Fn(Invoke<tauri::Wry>) -> bool {
    tauri::generate_handler![
        add_download,
        open_file,
        get_status,
        get_item_status,
        get_download_metadata,
        pause,
        resume,
        retry_download,
        get_data,
        save_session,
        delete_download,
        get_config_file,
        set_config_file,
        stop_download,
        verify_download,
        get_global_rate_limit,
        set_per_download_rate_limit
    ]
}
