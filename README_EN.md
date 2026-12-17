# XRocksCache

XRocksCache is an **ultra-low-cost, high-speed disk-backed read cache** (single-node, Redis RESP-compatible String K/V, implemented in Rust), designed primarily for **read-heavy workloads whose working set exceeds RAM**. The current production baseline is Alibaba Cloud `cloud_essd / PL1`, with 4C8G and a 100GiB data disk as the first validation target. PL0 is outside the supported production scope.

The production storage path uses RocksDB. XRocksCache delegates WAL, memtables, SST files, blob files, compaction, and blob GC to RocksDB instead of implementing its own segment, SST, or blob file format.

Chinese documentation is available in [README.md](README.md).

## Positioning and scope

- **Core focus**: An ultra-low-cost, high-speed disk read cache for read-heavy workloads (e.g. 95%+ reads or read-only cache tiers), serving tens to ~100 GiB of cached data (including large values up to 5MiB) on modest 2C4G/4C8G nodes instead of expensive high-memory Redis instances.
- **Read-first design**: Relies on RocksDB Block Cache, Bloom Filters, BlobDB (automatic KV separation for values >= 16KiB), and an optional read-only HTTP API to keep point and batch reads fast and predictable.
- **Write-path scope**: **High-throughput or write-heavy workloads are not the primary target of this project.** Writes are intentionally bounded by `write-rate-mib` rate limiting and disk watermarks (`warn` / `slowdown` / `reject`) to protect read latency and prevent disk exhaustion.

## Current features

- Server binary: `xrockscache` (benchmark tool: `xrcbench`)
- Protocol: common Redis RESP2 commands + optional read-only HTTP API (`/get`, `/mget`, `/exists`, `/ttl`, `/status`, `/health`; see [HTTP API guide](docs/http-api_EN.md))
- Multi-database isolation: Redis-style multi-DB support (`databases` in config, default `16`, range `1..256`), with each DB physically isolated under `<dir>/rocksdb/db<N>` (`db1+` opened lazily on first write, sharing one Block Cache and unified disk watermarks); select via `SELECT <index>` in RESP, `?db=<index>` in HTTP API, or `-db <index>` in `xrcbench`
- Commands: `GET`, `MGET`, `SET`, `MSET`, `DEL`, `EXISTS`, `EXPIRE`, `PEXPIRE`, `TTL`, `PTTL`, `TYPE`, `STRLEN`, `SCAN` (with `MATCH`/`COUNT`/`TYPE` and `fill_cache(false)` to protect hot block cache), `INCR`, `DECR`, `INCRBY`, `DECRBY`, `PING`, `ECHO`, `AUTH`, `HELLO`, `QUIT`, `SELECT`, `INFO [section]`, `DBSIZE`, `CONFIG GET` (read-only), `TIME`, `CLIENT`, `COMMAND` (ready for Alibaba Cloud DMS over VPC private network and standard Redis GUIs)
- Production storage: RocksDB with LZ4, leveled compaction, blob files, blob GC, and a TTL compaction filter
- Limits: key <= 512KiB, value <= 5MiB, write TTL <= 15 days
- Expiration semantics: the read path guarantees expired keys are invisible; the RocksDB compaction filter performs delayed physical cleanup
- Configuration strategy: the main config keeps business-facing settings, while RocksDB internals are derived automatically from CPU, memory, and data-disk free space

## Alibaba Cloud ESSD IOPS specs and recommended settings

Alibaba Cloud `cloud_essd / PL1` performance scales linearly with provisioned disk capacity (official formulas):
- **Single-disk IOPS**: `min(1800 + 50 × capacity_GiB, 50000)`
- **Single-disk throughput**: `min(120 + 0.5 × capacity_GiB, 350)` MB/s

Because XRocksCache is a read-first cache, keep foreground `write-rate-mib` around **20%–25%** of single-disk throughput so ample IOPS and bandwidth remain available for cold reads and background RocksDB compaction / Blob GC (see [write rate & IOPS parameter guide](docs/write-rate_EN.md)):

| Disk capacity (`disk-capacity-gib`) | ESSD PL1 IOPS | ESSD PL1 throughput | Recommended `write-rate-mib` | Recommended `workers` | Notes |
| :---: | :---: | :---: | :---: | :---: | :--- |
| **100 GiB** (default baseline) | 6,800 IOPS | 170 MB/s | **35** (default) | 2 (2C4G) / 4 (4C8G) | 4C8G production validation baseline |
| **200 GiB** | 11,800 IOPS | 220 MB/s | **45 – 50** | 4 (4C8G) | >10k IOPS; much stronger cold-read headroom |
| **300 GiB** | 16,800 IOPS | 270 MB/s | **60** | 4 – 8 | Suited for higher cold-read ratios or 64KiB–256KiB values |
| **500 GiB** | 26,800 IOPS | 350 MB/s (PL1 cap) | **70 – 80** | 8 (8C16G) | Hits PL1 throughput cap (350 MB/s from 460 GiB) |
| **1,000 GiB** | 50,000 IOPS (PL1 cap) | 350 MB/s (PL1 cap) | **80 – 100** | 8 – 16 | Hits both PL1 IOPS (from 964 GiB) and throughput caps |

> Notes:
> - Effective disk performance is `min(disk spec cap, ECS instance storage IOPS/bandwidth cap)`. Always verify the ECS instance family's storage bandwidth limit when sizing low-cost nodes.
> - `PL0` (only 3,000 IOPS / 125 MB/s at 100 GiB) cannot sustain tail latency under concurrent cold reads and compaction and is intentionally rejected.
> - Higher tiers (`PL2` from 461 GiB up to 100k IOPS, `PL3` from 1,261 GiB up to 1M IOPS, or ESSD AutoPL provisioned IOPS) require separate validation on the target disk spec.

## Build

See [deployment boundaries and release acceptance](docs/production-readiness_EN.md) for resource limits, upgrade notes, and pending environment validation. Passing tests does not establish the 100G / 10k QPS / 100ms targets.

Requires the Rust toolchain (`rustc` / `cargo`), a C++ compiler, and `libclang` (e.g. `apt-get install clang libclang-dev g++` on Debian/Ubuntu):

```bash
cargo build --release --bin xrockscache
cargo build --release --bin xrcbench
# Build benchmark tool standalone (without RocksDB or libclang)
cargo build --release --no-default-features --bin xrcbench
cargo test
```

## Run

```bash
./target/release/xrockscache -c xrockscache.conf
```

## Connect

```bash
redis-cli -p 6666 PING
redis-cli -p 6666 SET hello world EX 60
redis-cli -p 6666 GET hello
# Switch to db 1 (stored independently under <dir>/rocksdb/db1)
redis-cli -p 6666 -n 1 SET hello world_db1 EX 60
redis-cli -p 6666 -n 1 GET hello
```

## Historical baselines

- The minimal C++ version is preserved in the local Git tag `release_tag_cpp_baseline_20260907`
- The Go version is preserved in Git tag `go_tag`
