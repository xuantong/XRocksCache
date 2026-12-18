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
- Production storage: RocksDB with LZ4 compression (optimized for text/JSON cache payloads), leveled compaction, blob files, blob GC, and a TTL compaction filter; read-heavy memory layout (70% of RocksDB memory budget to Block Cache with pinned L0 index/filter blocks, ~60% of host RAM left to OS Page Cache for Blob reads) and enlarged SST/Blob open-file handle limits
- Scheduled compaction: configurable daily off-peak full compaction window (`compaction-schedule`, default `02:30` local time; set `off` to fall back to 12-hour periodic compaction), preventing daytime periodic full SST rewrites during traffic peaks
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

## Local benchmark reference (Docker 4C8G, not cloud-disk acceptance)

> Note: Measured locally inside a Docker container (`--cpus=4 --memory=8g`, `xrockscache-4c8g.conf`: `workers=4`, `write-rate-mib=35`, `LZ4`, `BlobDB >= 16KiB`) using `xrcbench`, with **0 errors across all runs**. Because local datasets fit largely in host page cache, these numbers reflect server/RocksDB overhead and value-size scaling; cold-read disk performance must be validated separately on the target Alibaba Cloud ECS + ESSD PL1 node (see `benchmark/run-2c4g-u2a.sh`).

### 1. 4C8G mixed workload (95% GET / 5% SET, Zipfian)

| Scenario | Target QPS | Achieved QPS | GET P50 | GET P99 | SET P99 | Errors |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `1KiB` (200K keys, ~200MiB, `clients=64`) | 2,000 | 2,000 | 0.52 ms | 0.85 ms | 1.15 ms | 0 |
| `1KiB` (200K keys, ~200MiB, `clients=64`) | 5,000 | 4,999 | 0.53 ms | 0.90 ms | 1.18 ms | 0 |
| `1KiB` (200K keys, ~200MiB, `clients=64`) | 10,000 | 9,997 | 0.50 ms | 1.33 ms | 1.65 ms | 0 |
| `1KiB` (200K keys, ~200MiB, `clients=64`) | Max | **19,100** | 3.28 ms | 5.64 ms | 5.96 ms | 0 |
| `32KiB` BlobDB (10K keys, ~320MiB, `clients=32`) | 1,000 | 1,000 | 0.57 ms | 1.00 ms | 2.42 ms | 0 |
| `32KiB` BlobDB (10K keys, ~320MiB, `clients=32`) | 3,000 | 3,000 | 0.55 ms | 0.88 ms | 2.49 ms | 0 |
| `32KiB` BlobDB (10K keys, ~320MiB, `clients=32`) | Max | **11,712** | 2.59 ms | 4.65 ms | 6.82 ms | 0 |

### 2. Value-size scaling (1KiB – 4MiB, ~128MiB random dataset per tier, Zipfian)

| Value size | Load QPS (`write-rate-mib=35`) | 100% GET QPS | 100% GET P99 | 95R/5W QPS | 95R/5W GET P99 | 95R/5W SET P99 |
| :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **1 KiB** | 8,638 | **21,192** | 3.47 ms | 19,123 | 3.47 ms | 3.70 ms |
| **16 KiB** (BlobDB threshold) | 2,231 | **17,824** | 4.10 ms | 14,139 | 4.26 ms | 5.57 ms |
| **64 KiB** | 559 | **15,600** | 4.13 ms | 8,692 | 7.60 ms | 12.71 ms |
| **256 KiB** | 140 | **9,752** | 3.38 ms | 2,742 | 17.04 ms | 42.47 ms |
| **1 MiB** | 34.9 | **4,056** | 6.55 ms | 635 | 77.59 ms | 182.45 ms |
| **2 MiB** | 17.4 | **2,072** | 7.47 ms | 301 | 93.32 ms | 306.18 ms |
| **4 MiB** | 8.7 | **865** | 14.16 ms | 137 | 121.63 ms | 578.81 ms |

- **Read-path scaling**: Pure-read P99 stays within **3.4 – 14.2 ms** from `1KiB` all the way to `4MiB`, sustaining multi-GiB/s memory/page-cache read throughput.
- **Large-value write protection**: Under 95R/5W with `>= 1MiB` values, the default `write-rate-mib 35` (35 MiB/s) limiter intentionally queues writes to protect read latency and bound compaction pressure.
- **Disk watermark validation**: Verified in a 256MiB tmpfs container across `warn (85%)` → `slowdown (90%)` → `reject (95%)`; once `reject` triggers, writes immediately return `ERR disk usage exceeds reject watermark or free-space reserve` while reads and `DEL` recovery continue working.

## Alibaba Cloud live benchmark (`ecs.u2a-c1m2.large` 2C4G + 100GiB ESSD PL1)

> Environment: Alibaba Cloud `ecs.u2a-c1m2.large` (2 vCPU / 4 GiB RAM, 20k/110k storage IOPS, 1.2/10 Gbps storage bandwidth), Ubuntu 24.04 (Linux 6.8), 100GiB `cloud_essd / PL1` data disk (6,800 IOPS / 170 MB/s, mounted at `/data` with `ext4 noatime`), executed via [benchmark/run-2c4g-u2a.sh](benchmark/run-2c4g-u2a.sh) on isolated `db15` (`read_workers=16 / write_workers=2`, `write-rate-mib=35`, `8.86 GiB` on disk, 7.03M read hits, **0 errors**, zero impact on `db0`, `rocksdb_pending_compaction_bytes=162KiB`).

| Scenario | Read ratio / dist | Achieved QPS | Throughput (MiB/s) | GET P50 | GET P99 | SET P99 | Notes |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `1KiB × 200K` (~200MiB hot) | 100%R / Zipfian | **53,495** | 52.2 | 0.61 ms | **1.05 ms** | - | In-RAM hot-read ceiling on 2C4G |
| `1KiB × 200K` (~200MiB mixed) | 95%R / Zipfian | **52,428** | 51.2 | 0.61 ms | **1.06 ms** | 3.15 ms | GET P99 is `0.10 ms` at steady 5,000 QPS |
| `16KiB × 6GiB` load (BlobDB) | 100% SET | **2,070** | 32.3 | - | - | - | Steady near `write-rate-mib=35` with zero write stalls |
| `16KiB × 6GiB` **RAM-exceeding cold read** | 100%R / Uniform | **8,696** | 135.9 | 1.79 ms | **17.83 ms** | - | Full random disk reads after `drop_caches` |
| `16KiB × 6GiB` cold mixed (1,000 QPS) | 95%R / Uniform | **1,000** | 15.6 | 0.16 ms | **1.36 ms** | 1.79 ms | Read/write isolation keeps steady latency < 2ms |
| `16KiB × 6GiB` RAM-exceeding hot mixed | 95%R / Zipfian | **32,540** | 508.4 | 0.82 ms | **2.00 ms** | 11.14 ms | >32k QPS with 2ms GET P99 on 6GiB dataset / 4GiB RAM |
| `64KiB × 256MiB` (BlobDB 100R / 95R5W) | 100%R / 95%R | **15,151 / 11,300** | 947 / 706 | 0.99 / 0.13 ms | **2.72 / 1.10 ms** | 28.84 ms | Write rate-limiting no longer blocks GETs |
| `256KiB × 256MiB` (BlobDB 100R / 95R5W) | 100%R / 95%R | **4,883 / 2,816** | 1,221 / 704 | 2.95 / 0.14 ms | **10.22 / 1.08 ms** | 115.34 ms | >1.2 GiB/s pure read; 1.08ms GET P99 under mixed load |
| `1MiB × 256MiB` (BlobDB 100R / 95R5W) | 100%R / 95%R | **1,189 / 659** | 1,189 / 659 | 5.90 / 0.59 ms | **18.61 / 3.11 ms** | 230.69 ms | 3.11ms GET P99 even under 1MiB mixed writes |

### Scaling & upgrade redlines for 2C4G + 100GiB PL1

| Upgrade action | Trigger signals (via DMS `INFO` or `/status`) | Rationale |
| :--- | :--- | :--- |
| **Expand data disk<br>`100G → 200–300G PL1`** | Sustained disk cold-read QPS **> 4,500 – 5,500** (or disk IOPS > 5,000), or disk usage nears 85% `warn` watermark (~66 GiB) | 100GiB PL1 random cold-read ceiling reached ~8,696 QPS (136 MiB/s); keep 30%–40% headroom for writes and compaction |
| **Upgrade RAM<br>`2C4G → 2C8G`** | Hot working set exceeds **~2.5 GiB** (`rocksdb_block_cache_usage_bytes` saturated), driving higher cold-read ratios and sustained **GET P99 > 20–30 ms** | 2C4G effective hot cache is ~2.5GiB (762MiB Block Cache + ~1.8GiB Page Cache); 2C8G expands it to ~6.2GiB |
| **Upgrade CPU<br>`2C → 4C8G`** | Sustained total QPS **> 20,000 – 30,000**, or CPU > 70% with host load > 4 and `rocksdb_l0_files` > 15 | 2C4G sustains 53k 1KiB hot QPS and 32k 6GiB Zipfian QPS; ample headroom for typical read-heavy workloads |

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
