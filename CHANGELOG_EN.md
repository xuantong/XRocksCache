# Changelog

Chinese documentation is available in [CHANGELOG.md](CHANGELOG.md).

## [Unreleased]

### Added
- **Prometheus `/metrics` endpoint & Grafana dashboard**: Exposes QPS counters, lock-free GET/SET latency histograms, hit ratio, Block Cache usage, Blob total bytes, L0 file count, pending compaction bytes, and disk watermarks, paired with [deploy/grafana-dashboard.json](deploy/grafana-dashboard.json).
- **Extended Redis String command compatibility**: Added `SETEX`, `PSETEX`, `SETNX`, `UNLINK`, `GETDEL`, and `GETEX`.
- **Daily off-peak scheduled compaction**: Added `compaction-schedule` (default `02:30` local time; `off` falls back to 12h periodic compaction), disabling wall-clock-unaware daytime full SST rewrites.
- **Automated CI/CD & multi-arch Docker publishing**: Added GitHub Actions CI, multi-arch release builds (`linux-amd64` / `linux-arm64`), GHCR multi-arch Docker workflow, and `docker-compose.yml`.

### Changed
- **Cloud-agnostic configuration**: Removed hard-coded cloud-vendor checks for `disk-type` / `disk-pl` / `disk-capacity-gib` (legacy keys are gracefully ignored for zero-downtime upgrades); sizing now centers on disk-matched `write-rate-mib`.
- **Read-heavy RocksDB tuning**: Rebalanced RocksDB memory budget to 70% Block Cache (with pinned L0 index/Bloom filters) + 20% shared WriteBuffer and raised `per_db_max_open_files` to `512–2048`.
- Removed obsolete Go-era plan docs and scripts; refreshed Rust code guide and added [ROADMAP_EN.md](ROADMAP_EN.md).

## [0.3.0] - 2026-12

### Added
- Full Rust implementation of `xrockscache` server and standalone zero-RocksDB `xrcbench` benchmark tool.
- 8:1 read/write semaphore isolation, CPU-adaptive `workers auto`, shared `WriteBufferManager`, and `2×` background compaction rate-limiter matching.
- Physically isolated Redis-style multi-DB (`databases 1..=256`, lazy-opened `db1+`).
- DMS & Redis GUI compatibility commands (`SCAN`, `TYPE`, `STRLEN`, `CONFIG GET`, `INFO [section]`, `TIME`, `DBSIZE`) and HTTP `/status`.
- Completed live RAM-exceeding cold-read and large-value benchmarks on Alibaba Cloud `ecs.u2a-c1m2.large` (2C4G + 100GiB ESSD PL1).
