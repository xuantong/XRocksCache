# XRocksCache Rust Code Reading Guide

Chinese documentation is available in [code-reading-guide.md](code-reading-guide.md).

XRocksCache is implemented in Rust for single-node, read-heavy, disk-backed caching. Recommended reading order:

1. [src/main.rs](../src/main.rs): Process entrypoint, CLI argument parsing, logging setup, RocksDB auto-tuning, concurrent RESP/HTTP server startup, and graceful shutdown orchestration.
2. [src/config.rs](../src/config.rs): Parses `xrockscache.conf` business-facing options (`workers auto`, `write-rate-mib`, `compaction-schedule`, `databases`, etc.) while gracefully ignoring deprecated vendor-specific keys.
3. [src/resp.rs](../src/resp.rs): Sync/async RESP2 codec, bounded line readers (preventing unauthenticated OOM), and per-request / global memory budgeting.
4. [src/server/mod.rs](../src/server/mod.rs): TCP connection lifecycle, 8:1 read/write semaphore isolation (`read_sem` / `write_sem`), async fast path for non-storage commands, `JoinSet` task reaping, and `maxclients` enforcement.
5. [src/server/commands.rs](../src/server/commands.rs): Redis RESP2 command dispatch and semantics (`GET`, `MGET`, `GETDEL`, `GETEX`, `SET`, `SETEX`, `PSETEX`, `SETNX`, `MSET`, `DEL`, `UNLINK`, `EXISTS`, `EXPIRE`, `TTL`, `SCAN`, `INFO`, `CONFIG GET`, etc.).
6. [src/httpapi.rs](../src/httpapi.rs): Optional read-only HTTP API built on `axum` (`/get`, `/mget`, `/exists`, `/ttl`, `/status`, Prometheus `/metrics`, `/health`) with concurrency limits, request timeouts, and constant-time API key auth.
7. [src/store/tuning.rs](../src/store/tuning.rs), [src/store/resources.rs](../src/store/resources.rs), and [src/store/sysinfo.rs](../src/store/sysinfo.rs): Detects host and cgroup v1/v2 CPU, memory, and disk headroom to derive read-heavy Block Cache (70%), WriteBuffer (20%), SST/Blob sizes, background jobs, and three-tier disk watermarks.
8. [src/store/rocksdb_store.rs](../src/store/rocksdb_store.rs): Physically isolated multi-DB RocksDB storage (`<dir>/rocksdb/db<N>`, lazy-opened `db1+`), shared `BlockCache` and `WriteBufferManager`, BlobDB (`>= 16KiB`), TTL Compaction Filter, daily off-peak compaction scheduler, disk watermark sampler, and lock-free latency histograms.
9. [src/store/write_limit.rs](../src/store/write_limit.rs): Shared foreground write-rate limiter (`write-rate-mib`) that paces write bursts without blocking reads.
10. [src/logging.rs](../src/logging.rs): `tracing`-based structured logging (`text` / `json`) with daily rotation, 16MiB size rollover, and retention cleanup.
11. [src/bin/xrcbench.rs](../src/bin/xrcbench.rs): Standalone RESP benchmark tool decoupled from RocksDB, supporting Zipfian/Uniform distributions, multi-DB isolation, and target-QPS pacing.
12. `tests/`: Integration tests covering config parsing, log rotation, RESP edge cases, storage semantics, multi-DB isolation, HTTP/Prometheus endpoints, and DMS compatibility commands.

## Storage and expiration semantics

- Every record is stored with a fixed 20-byte header (`XRC1` magic + version + `expires_at_ms`) followed by the raw value payload.
- **Immediate logical expiration**: Reads inspect `expires_at_ms` and hide expired entries immediately.
- **Lazy physical reclamation**: A RocksDB TTL compaction filter drops expired records during compaction, paired with daily off-peak `compaction-schedule` (default `02:30` local time).
- **Two-tier caching**: RocksDB `BlockCache` (with pinned L0 index and Bloom filters) serves `<16KiB` SST blocks and indexes, while ~60% of host RAM stays available to the Linux OS Page Cache for `>=16KiB` Blob files.
