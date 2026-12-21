# Validation record

## 18 December 2026 · Linux process sampling

Local revision `28d19ec` passed the locked workspace build, 64 Rust tests,
formatting, Clippy with warnings denied and offline dependency checks.

The Linux test sampled real local processes. It checked positive elapsed
time, thread counts and start ticks, parent PID presence, omitted command
lines and five requested host pressure rows. Unit tests exercised counter
resets, PID reuse, malformed process names and unavailable PSI counters.

The tests establish local sampler behavior. Guest process identity, workload
restart attribution and per-device pressure require additional evidence.
The optional PSI stream describes the sampling host.

## 21 December 2026 · Integrated checks

Revision `ec7b014` includes the build profile change from #65. The workspace
build, all 65 tests, formatting, Clippy with warnings denied and dependency
checks passed together. The Linux sampler evidence retains the scope above.
