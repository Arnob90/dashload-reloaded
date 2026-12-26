# Bandwidth Limiter Integration Progress

## Status: Core Backend Changes Complete, Frontend Needs Work

### Completed Backend Changes

1. **App Config (`src-tauri/src/config_file.rs`)**:
   - Added `global_bandwidth_limit: Option<u64>` field with `#[serde(default)]`
   - Defaults to `None` = unlimited
   - Existing config files deserialize cleanly (`#[serde(default)]` ensures backward compatibility)

2. **`DownloadManager::set_bandwidth_limit`** (already existed in HEAD):
   - Global limit setter: `set_bandwidth_limit(&self, bytes_per_sec: Option<u64>)`
   - `0` or `None` means unlimited
   - Takes effect immediately on all active downloads

3. **`DownloadManager::set_download_bandwidth_limit`** (already existed in HEAD):
   - Per-download limit setter: `set_download_bandwidth_limit(&self, id: &str, bytes_per_sec: Option<u64>)`
   - Effective rate = `min(global_limit, per_download_limit)` when both set
   - Changes apply to active segments immediately via `BandwidthLimiter::set_rate`

4. **`DownloadManager::new()`** initializes with `bandwidth_limiter: Arc::new(Mutex::new(Some(BandwidthLimiter::new(0))))` (unlimited by default)

5. **`DownloadItem` struct** fields:
   - `bandwidth_limit: Mutex<Option<u64>>` — stores per-download raw limit
   - `bandwidth_limiter: Arc<Mutex<Option<Arc<BandwidthLimiter>>>>` — shared slot for live swap

6. **Bandwidth limiter logic** in `download_item.rs:create_from_data`:
   - Computes effective limiter per download: `min(global, per_download)` ceiling
   - Shared bucket across all segments prevents 4x leak
   - Rate `0` means unlimited on either side

7. **Bandwidth limiter tests**: All 10 wiremock bandwidth limit tests pass, all 82 unit tests pass.

### Remaining Frontend Work (PROMPT.md requirements)

1. **Config struct (`src/code/typesOfBackend.ts`)**:
   - Add `global_bandwidth_limit` field to `ConfigSchema` Zod schema
   - Must be optional (serializes as JSON `null` when absent)

2. **DownloadOptions struct (`src/code/typesOfBackend.ts`)**:
   - Add `bandwidth_limit: Option<u64>` to `DownloadOptionsSchema`
   - Already exists in Rust but needs Zod schema for IPC roundtrip

3. **Frontend Global Settings UI (`src/components/adddownload/configMenu.tsx`)**:
   - Add bandwidth limit control to Global Settings view
   - Include **Unlimited** option alongside custom rate input
   - Display unit (KB/s matching backend)
   - Ensure changes persist to config file and apply to downloads

4. **Per-Download Context Menu (`src/components/downloadtable/downloadtable.tsx`)**:
   - Add bandwidth limit control to row context menu
   - Support setting per-download speed limit
   - Support resetting/selecting **Unlimited** (or fallback to global limit)

5. **Tauri commands** (`src-tauri/src/commands.rs`):
   - Expose `set_download_bandwidth_limit` as a Tauri command (currently not in `get_handlers!`)
   - May need `get_download_bandwidth_limit` for readback

6. **`useDownloads.ts` frontend hooks**:
   - May need `setConfigFile` integration to persist bandwidth limit globally
   - May need new mutation for `set_download_bandwidth_limit`

### Verification Plan

- Run `cargo test` — all 82+10 bandwidth limiter tests pass
- Run frontend build: `bun run build` or `bun run tauri build`
- Verify config deserialization roundtrip with `global_bandwidth_limit: null`
- Manually test: set global limit → downloads respect it; set per-download limit → download respects global ceiling