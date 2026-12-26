# Bandwidth Limiter Fix

The in-flight wait loop previously used the limiter's shared `pending_wait` as if it belonged to the current segment. This could extend one segment's sleep based on another segment's reservation. A later retry-based fix also re-acquired the same chunk after a rate change, reserving its bytes twice.

`BandwidthLimiter::acquire_with_rate` now returns the rate used for each reservation. While waiting, the segment checks for rate changes and rescales only its remaining reserved byte deficit. This keeps the shared bucket reservation intact, applies live increases and decreases, and still allows pause/stop commands to interrupt the wait.

Verification:

- `cargo test --test wiremock_bandwidth_limit`: 10 passed.
- `cargo test`: all tests passed; 5 live network tests remained ignored.
- `git diff --check`: clean.
