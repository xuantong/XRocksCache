# XRocksCache

XRocksCache is an **ultra-low-cost, high-speed disk-backed read cache** (single-node, Redis RESP-compatible String K/V, implemented in Rust), **built specifically for read-heavy workloads whose dataset far exceeds RAM**. On a modest **2C4G + 100GiB ESSD PL1** cloud instance, live benchmarks sustain **53.5k hot-read QPS (P99 1.05ms)**, **32.5k RAM-exceeding Zipfian mixed QPS (P99 2.00ms)**, and **1.2 GiB/s large-value read throughput**, offering a fraction-of-the-cost alternative to large-memory Redis instances.

> **Read before deploying (two essential prerequisites)**:
> 1. **Built for read-heavy workloads**: Targeted at 95%+ read or read-only cache tiers (including 1KiB–5MiB text/JSON values). **High-throughput writes and write-heavy workloads are not the target of this project.**
> 2. **Always size `write-rate-mib` to your disk's IOPS and throughput**: Before going live, configure `write-rate-mib` according to the attached disk spec (recommended **20%–25%** of single-disk throughput, e.g. `35` for 100GiB PL1) so foreground writes and background RocksDB compaction never starve cold reads or degrade read tail latency.

Chinese documentation is available in [README.md](README.md).

## Maximum QPS reference on 2C4G across disk IOPS tiers

Alibaba Cloud `cloud_essd / PL1` performance scales linearly with provisioned disk capacity (official formulas):
- **Single-disk IOPS**: `min(1800 + 50 × capacity_GiB, 50000)`
- **Single-disk throughput**: `min(120 + 0.5 × capacity_GiB, 350)` MB/s

The table below gives recommended `write-rate-mib` values and maximum QPS reference ceilings on **2C4G (e.g., `ecs.u2a-c1m2.large`)** across PL1 disk tiers (**100 GiB figures are live Alibaba Cloud measurements**; 200 GiB+ figures are projected references derived from the 100 GiB live baseline, official PL1 IOPS/throughput formulas, and 2 vCPU compute ceilings; see [write rate & IOPS parameter guide](docs/write-rate_EN.md)):

| Disk capacity (`disk-capacity-gib`) | ESSD PL1 IOPS / throughput | Recommended `write-rate-mib` | 2C4G max hot-read QPS<br>(`1KiB` in-RAM) | 2C4G RAM-exceeding hot mixed<br>(`16KiB` 95R/5W Zipfian) | 2C4G full random cold disk read<br>(`16KiB` 100% GET Uniform) | Best for |
| :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| **100 GiB** (default baseline) | 6,800 IOPS / 170 MB/s | **35** (default) | **53,495** (measured) | **32,540** (measured) | **8,696** (measured, 136 MiB/s) | Best cost-efficiency starting baseline |
| **200 GiB** | 11,800 IOPS / 220 MB/s | **45 – 50** | **~53,000** | **~35,000 – 38,000** | **~11,000 – 13,000** | >10k IOPS, much stronger cold-read & large-value headroom |
| **300 GiB** | 16,800 IOPS / 270 MB/s | **60** | **~53,000** | **~38,000 – 40,000** | **~14,000 – 16,000** | Approaches 2 vCPU cold-read soft ceiling; ideal for high cold-read ratios |
| **500 GiB** | 26,800 IOPS / 350 MB/s | **70 – 80** | **~53,000** | **~40,000** (2C ceiling) | **~16,000 – 20,000** (2C ceiling) | Hits PL1 350 MB/s cap; upgrade to **4C8G** to unlock full disk IOPS |
| **1,000 GiB** | 50,000 IOPS / 350 MB/s | **80 – 100** | **~53,000** (2× on 4C) | **~40,000** (60k–80k on 4C) | **~18,000 – 20,000** (pair with 4C/8C to saturate disk) | Max PL1 tier; pair with **4C8G / 8C16G** for 100GiB+ caches |

> Sizing & configuration notes:
> - **Match `write-rate-mib` to disk IOPS/bandwidth**: Keep `write-rate-mib` around **20%–25%** of single-disk throughput. Background compaction rate limiting automatically scales to at least `2× write-rate-mib` to prevent RocksDB write stalls.
> - **Verify ECS instance storage bandwidth**: Effective disk performance is `min(disk spec cap, ECS instance storage IOPS/bandwidth cap)`. Prefer instance families with explicit baseline storage bandwidth (`ecs.u2a`, `g`, `c` series) and avoid shared `ecs.e` or burstable `t5/t6` instances.
> - **No `PL0`**: `PL0` (only 3,000 IOPS / 125 MB/s at 100 GiB) cannot maintain tail latency under concurrent cold reads and compaction and is intentionally rejected. Higher tiers (`PL2`, `PL3`, or ESSD AutoPL provisioned IOPS) require separate target validation.

## Positioning and features

- **Read-first architecture**: Combines RocksDB Block Cache, Bloom Filters, BlobDB (automatic KV separation for `>= 16KiB`), 8:1 read/write semaphore isolation, and an optional read-only HTTP API to keep read throughput high and tail latency in the single-digit millisecond range.
- **Write-path protection**: Bounded by `write-rate-mib` rate limiting and three-tier disk watermarks (`warn 85%` → `slowdown 90%` → `reject 95%`, rejecting new writes at `reject` while preserving reads and `DEL` recovery) to prevent write bursts from hurting read latency or filling the disk.
- **Binaries**: Server binary `xrockscache` plus standalone benchmark tool `xrcbench` (zero RocksDB dependency).
- **Protocols**: Common Redis RESP2 commands + optional read-only HTTP API (`/get`, `/mget`, `/exists`, `/ttl`, `/status`, `/health`; see [HTTP API guide](docs/http-api_EN.md)).
- **Multi-database isolation**: Redis-style multi-DB (`databases`, default `16`, range `1..256`), physically isolated under `<dir>/rocksdb/db<N>` (`db1+` opened lazily on first write, sharing one Block Cache and unified disk watermarks); selectable via RESP `SELECT`, HTTP `?db=`, and `xrcbench -db`.
- **Commands**: `GET`, `MGET`, `SET`, `MSET`, `DEL`, `EXISTS`, `EXPIRE`, `PEXPIRE`, `TTL`, `PTTL`, `TYPE`, `STRLEN`, `SCAN` (with `MATCH`/`COUNT`/`TYPE` and `fill_cache(false)` to protect hot Block Cache), `INCR`, `DECR`, `INCRBY`, `DECRBY`, `PING`, `ECHO`, `AUTH`, `HELLO`, `QUIT`, `SELECT`, `INFO [section]`, `DBSIZE`, `CONFIG GET` (read-only), `TIME`, `CLIENT`, `COMMAND` (ready for Alibaba Cloud DMS over VPC private network and standard Redis GUIs).
- **Read-heavy storage & off-peak scheduled compaction**: Uses `LZ4` compression (ideal for text/JSON cache payloads), Leveled Compaction, BlobDB + Blob GC, and a TTL compaction filter; allocates RocksDB RAM as **70% Block Cache (with pinned L0 index/filter blocks) + 20% shared WriteBuffer**, leaving ~60% of host RAM to the OS Page Cache for Blob reads, and raises `per_db_max_open_files` to `512–2048`; defaults to `compaction-schedule 02:30` for daily off-peak full compaction and TTL reclamation (disabling random daytime full-SST rewrites).
- **Guardrails**: `key <= 512KiB`, `value <= 5MiB`, write `TTL <= 15 days`; expired keys are immediately invisible on reads.

## Alibaba Cloud live benchmark (`ecs.u2a-c1m2.large` 2C4G + 100GiB ESSD PL1)

> Environment: Alibaba Cloud `ecs.u2a-c1m2.large` (2 vCPU / 4 GiB RAM, 20k/110k storage IOPS, 1.2/10 Gbps storage bandwidth), Ubuntu 24.04 (Linux 6.8), 100GiB `cloud_essd / PL1` data disk (6,800 IOPS / 170 MB/s, mounted at `/data` with `ext4 noatime`), executed via [benchmark/run-2c4g-u2a.sh](benchmark/run-2c4g-u2a.sh) on isolated `db15` (`read_workers=16 / write_workers=2`, `write-rate-mib=35`, `8.86 GiB` on disk, 7.03M read hits, **0 errors**, zero impact on `db0`, `rocksdb_pending_compaction_bytes=162KiB`).

| Scenario | Read ratio / dist | Achieved QPS | Throughput (MiB/s) | GET P50 | GET P99 | SET P99 | Notes |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `1KiB × 200K` (~200MiB hot) | 100%R / Zipfian | **53,495** | 52.2 | 0.61 ms | **1.05 ms** | - | In-RAM hot-read ceiling on 2C4G |
| `1KiB × 200K` (~200MiB mixed) | 95%R / Zipfian | **52,428** | 51.2 | 0.61 ms | **1.06 ms** | 3.15 ms | GET P99 is `0.10 ms` at steady 5,000 QPS |
| `16KiB × 6GiB` load (BlobDB) | 100% SET | **2,070** | 32.3 | - | - | - | Steady near `write-rate-mib=35` with 0 stalls |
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
| **Upgrade RAM<br>`2C4G → 2C8G`** | Hot working set exceeds **~2.5 GiB** (`rocksdb_block_cache_usage_bytes` saturated), driving higher cold-read ratios and sustained **GET P99 > 20–30 ms** | 2C4G effective hot cache is ~2.6GiB (~889MiB Block Cache + ~1.7GiB Page Cache); 2C8G expands it to ~6.2GiB |
| **Upgrade CPU<br>`2C → 4C8G`** | Sustained total QPS **> 20,000 – 30,000**, or CPU > 70% with host load > 4 and `rocksdb_l0_files` > 15 | 2C4G sustains 53k 1KiB hot QPS and 32k 6GiB Zipfian QPS; ample headroom for typical read-heavy workloads |
| **Expand disk + 4C8G + raise `write-rate-mib`** | Sustained write throughput regularly hits `35 MiB/s` (e.g., heavy large-value refills) causing elevated `SET P99` queuing | Upgrading CPU alone without more disk bandwidth and higher `write-rate-mib` cannot reduce rate-limiter queuing; pair 200–300GiB PL1 + 4C8G with `write-rate-mib 45–60` |

## Build

See [deployment boundaries and release acceptance](docs/production-readiness_EN.md) for resource limits, upgrade notes, and environment validation.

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
