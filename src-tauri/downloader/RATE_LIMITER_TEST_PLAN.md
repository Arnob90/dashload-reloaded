# Rate limiter test plan

## Purpose

Test the `BandwidthLimiter` and its integration with downloads while making the
tests readable examples of the supported API. Use deterministic local HTTP
fixtures (for example, `wiremock` or a small `axum` server) so the suite does
not depend on public hosts or network speed.

## Usage shown by the tests

Each test should include short comments explaining the setting it demonstrates.
The examples should cover constructing an unlimited or limited limiter,
passing the global limiter to `DownloadManager::new`, setting the manager-wide
limit with `set_global_rate_limit`, and setting or clearing a single download's
limit with `set_item_rate_limit`. Show that rates are bytes per second and that
`None` and `Some(0)` mean unlimited. The integration examples should create a
download using `DownloadOptions`, wait for completion, and inspect its status
and output file.

Example setup (keep current public signatures in sync if they change):

```rust
let manager = DownloadManager::new(
    reqwest::Client::new(),
    100,
    BandwidthLimiter::unlimited(),
);
manager.set_global_rate_limit(Some(32 * 1024)); // 32 KiB/s for all downloads
let id = manager.add_download(options).await?;
manager.set_item_rate_limit(&id, Some(16 * 1024))?; // 16 KiB/s for this download
```

## Test matrix

### `BandwidthLimiter` unit behavior

- `unlimited()` and `new(None)` report no limit and permit acquisitions without
  meaningful delay.
- `new(Some(rate))` and `set_limit(Some(rate))` report the configured positive
  byte rate.
- `set_limit(None)` and `set_limit(Some(0))` clear the limit; acquiring bytes
  then returns promptly. Document both supported ways to disable throttling.
- `acquire(0)` returns immediately for limited and unlimited instances.
- Acquiring more than the configured burst size completes in multiple permitted
  portions without panic or integer overflow.
- Cloned limiters share state: changing a clone's limit changes the original's
  observed limit and affects subsequent acquisitions.
- Boundary values: 1 B/s, a rate around the 64 KiB burst cap, and a rate above
  `u32::MAX` (assert the documented clamp behavior).

### Measured limiter throughput

- Measure a sequence of acquisitions totaling several seconds of traffic, not a
  single short sleep. Use a monotonic clock and calculate `bytes / elapsed`.
- Cover low rate, ordinary rate, and a rate above the burst cap. Keep the
  measured average within a stated tolerance of the configured rate; start with
  ±25% for multi-second runs to absorb scheduler and timer variation. Explain
  that the initial permitted burst makes short windows unsuitable for strict
  speed assertions.
- For unlimited mode, assert prompt completion using a generous timeout rather
  than a fragile exact speed expectation.

### Download integration and scope

- With a local endpoint returning a known payload, verify an item limit alone
  slows the transfer to its configured average (±25%) and the output bytes are
  intact.
- Verify a global limit applies to a download with no item limit.
- Verify both limits together: the effective single-download speed is bounded
  by the stricter limit (±25%), and the file completes correctly.
- Run two downloads concurrently with a shared global limit. Measure aggregate
  bytes over elapsed time and assert the sum stays near the global rate (±25%),
  while each download also makes progress. Do not require equal per-download
  fairness unless the limiter promises it.
- Apply, raise, lower, and clear limits while a sufficiently large local
  download is active. Show the setter calls and verify later measurement windows
  reflect the new setting within a tolerance; avoid asserting an instantaneous
  transition because already acquired chunks may still be in flight.
- Verify `set_item_rate_limit` on an unknown ID returns
  `ManagerError::IdDoesNotExist`.
- Verify pause/resume and retry do not lose the item limit; verify a restored
  download's saved item limit is used. Show the persisted configuration path if
  the serialization API is used by the fixture.
- Cover single-stream and multi-segment downloads. For segmented downloads,
  confirm the per-item limit caps their combined throughput, not each segment
  independently.
- Verify disabling the global limit leaves an item limit effective, and
  disabling the item limit leaves the global limit effective.

## Speed assertion method

Use a local fixed-size response large enough to run for at least 4–6 seconds at
the tested limit. Measure the complete transfer with `tokio::time::Instant`,
then compute `observed_bps = payload_bytes as f64 / elapsed.as_secs_f64()`.
Assert `observed_bps` is between `target_bps * 0.75` and `target_bps * 1.25`.
Use separate aggregate measurement for concurrent downloads. Log target,
observed rate, byte count, and duration in assertion diagnostics. Keep these
tests off wall-clock public services; they are timing-sensitive by nature and
should use conservative payloads and margins.

## Test organization

- Put deterministic API and acquisition tests in `src/rate_limiter.rs` under a
  `#[cfg(test)]` module.
- Put local-server download behavior in a dedicated integration test such as
  `tests/rate_limiter_test.rs`, reusing the repository's `wiremock`/`tempfile`
  dependencies and existing download completion polling patterns.
- Keep comments next to setup and assertions so each case doubles as practical
  usage documentation. Prefer helper functions for local payload setup,
  completion polling, and rate calculation, with parameter names in bytes and
  seconds to reinforce units.

## Completion criteria

- Every supported public configuration path has a direct example and test.
- Tests cover unlimited, item-only, global-only, combined, concurrent, and
  runtime-updated limits.
- All rate claims are measured over sustained transfers and use explicit,
  documented tolerances.
- Integration fixtures are local and verify both speed and payload integrity.
