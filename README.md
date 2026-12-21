# vxtelemetry

[Changelog](CHANGELOG.md) · [Validation status](VALIDATION.md)

Telemetry ingestion, Prometheus export, and reproducible results archiving for vxedge experiments. Ingestion rate and completeness are reported as metrics in their own right.

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![CI](https://github.com/vxedge/vxtelemetry/actions/workflows/ci.yml/badge.svg)](https://github.com/vxedge/vxtelemetry/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/tag/vxedge/vxtelemetry?label=release)](https://github.com/vxedge/vxtelemetry/tags)

`vxtelemetry` is the telemetry and results-archiving service of vxedge, a virtual vehicle with environmental parity, for packaged, measured SDV experiments. Every result ships with the manifest and image digests that produced it.

## Commands

| Command | What |
|---|---|
| `vxtelemetry ingest` | Scrape the workspace's targets on an interval; append their records to the ingest directory |
| `vxtelemetry sample` | Sample CPU% and RSS of processes matched by a cmdline regex |
| `vxtelemetry collect` | Bundle the ingest directory's records, the source workspace and reproducibility metadata (including image digests) into one `vxarchive/2` zip archive |
| `vxtelemetry verify` | Check an archive: every member against its index, the recorded workspace identity and the package digest. Exits 0 when all pass, 1 when one fails, 3 when nothing failed but the identity is not checkable (see below) |
| `vxtelemetry records` | Print an archive's records as JSON Lines |

`vxarchive/2` is the only archive format written and read. A `vxarchive/1` archive is refused
with an error (exit 1); the frozen result sets are republished in `vxarchive/2` (Zenodo
2026-11-v2).

### Verify outcomes

`verify` prints its result as JSON on stdout and one summary line on stderr. The index check is
the integrity result. The identity is then one of three outcomes:

- **checked:** `package/`, re-hashed under the recorded `workspace_identity_algorithm`, gives the
  recorded `workspace_sha256`;
- **mismatch:** it gives a different value (exit 1);
- **not checkable**, with the reason (exit 3 when nothing else failed). An archive that records no
  algorithm was written before identity algorithms were recorded, and its `package/` holds only
  the documents. One that records only `manifest_sha256` was written before workspace
  identities. `verify` never assumes an algorithm.

Exit code 2 is a usage error.

## Quickstart

```bash
cargo build
cargo test          # includes an ingest → collect end-to-end test
./target/debug/vxtelemetry --help
```

## What it produces

These archives are the `results/*.zip` inputs that vxedge judges, and that the frozen summaries in
[`vxperiments`](https://github.com/vxedge/vxperiments) came from. Each archive carries the
manifest sha256 that the frozen summaries quote.

## Links

- Site: <https://vxedge.dev>
- Architecture: [`docs/ARCHITECTURE.md`](https://github.com/vxedge/docs/blob/main/ARCHITECTURE.md)
- Results: [`docs/RESULTS.md`](https://github.com/vxedge/docs/blob/main/RESULTS.md)
- Contributing: [CONTRIBUTING](https://github.com/vxedge/.github/blob/main/CONTRIBUTING.md) · Security: [SECURITY](https://github.com/vxedge/.github/blob/main/SECURITY.md)
- License: Apache-2.0 ([`LICENSE`](LICENSE))

### Process sampling scope

The Linux sampler records the observer-visible PID, parent PID, boot-relative
start ticks, clock ticks per second, thread count, RSS in KiB and measured
monotonic interval in nanoseconds. The wall timestamp refers to the process
observation. A CPU rate requires consecutive observations of the same label,
PID and start ticks without a counter reset. One fully occupied CPU is 100%.
A parent PID alone cannot prove a parent identity across samples. Keep the
capture local to its host boot and PID namespace. A restart requires a separate
workload lifecycle record. Command lines are matched locally and omitted.

With a fresh output directory, `vxtelemetry sample --host-pressure` additionally
writes `host-pressure.jsonl`. Each row includes the Unix millisecond timestamp
and Linux PSI cumulative **some** totals for CPU, memory and I/O in microseconds.
Unsupported counters are null. Compare successive totals within one boot only.
These describe the host as a whole. They cannot attribute a stall to a guest.
