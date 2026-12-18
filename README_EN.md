# XRocksCache

[![CI](https://github.com/xuantong/XRocksCache/actions/workflows/ci.yml/badge.svg)](https://github.com/xuantong/XRocksCache/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/xuantong/XRocksCache?include_prereleases)](https://github.com/xuantong/XRocksCache/releases)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.80%2B-orange.svg)](Cargo.toml)

[中文文档](README.md) | [Roadmap](ROADMAP_EN.md) | [Changelog](CHANGELOG_EN.md) | [Contributing](CONTRIBUTING_EN.md)

**XRocksCache** is an **ultra-low-cost, high-speed disk-backed read cache** written in Rust (single-node, Redis RESP2 compatible + optional read-only HTTP API), **built specifically for read-heavy workloads whose working set far exceeds RAM**.

On a modest **2C4G + 100GiB cloud SSD (~$20/month)**, live cloud benchmarks sustain **53.5k hot-read QPS (P99 1.05ms)**, **32.5k RAM-exceeding Zipfian mixed QPS (P99 2.00ms)**, and **1.2 GiB/s large-value read throughput**—cutting cache infrastructure cost by **~95%** compared to high-memory Redis instances.

> **Read before deploying (two essential prerequisites)**:
> 1. **Built for read-heavy workloads**: Targeted at 95%+ read or read-only cache tiers (including 1KiB–5MiB text/JSON values). **High-throughput writes and write-heavy workloads are not the target of this project.**
> 2. **Always size `write-rate-mib` to your disk's IOPS and throughput**: Configure `write-rate-mib` according to your attached disk spec (recommended **20%–25%** of single-disk throughput, e.g. `35` for a 170 MB/s disk) so foreground writes and background compaction never starve cold reads or degrade read tail latency.
>
> **Cloud validation status**: Configuration is fully cloud-agnostic and works on any cloud block volume or local NVMe SSD. **Full live benchmarks have currently been completed on Alibaba Cloud ECS + ESSD PL1**; multi-cloud baselines (AWS `gp3`, GCP `pd-ssd`, local NVMe, ARM64) will be added progressively.

---

## 60-Second Quick Start (One-Command Docker)

### Option 1: Run with Docker (Recommended)

```bash
docker run -d \
  --name xrockscache \
  --restart unless-stopped \
  -p 6666:6666 \
  -v xrockscache-data:/var/lib/xrockscache \
  ghcr.io/xuantong/xrockscache:latest
```

### Option 2: Run with Docker Compose

```bash
git clone https://github.com/xuantong/XRocksCache.git && cd XRocksCache
docker compose up -d
```

### Verify Immediately (Drop-In with Any Redis Client)

```bash
redis-cli -p 6666 PING
redis-cli -p 6666 SET user:1001 '{"name":"alice"}' EX 3600
redis-cli -p 6666 GET user:1001
# Run built-in standalone benchmark tool xrcbench directly inside the container
docker exec xrockscache xrcbench -addr 127.0.0.1:6666 -mode load -keys 10000 -val-size 1024
```

<details>
<summary>Zero-change client integration examples (Python / Go / Java / Node.js)</summary>

```python
# Python (redis-py)
import redis
r = redis.Redis(host="127.0.0.1", port=6666, db=0)
r.setex("doc:42", 3600, '{"title":"hello"}')
print(r.get("doc:42"))
```

```go
// Go (go-redis)
rdb := redis.NewClient(&redis.Options{Addr: "127.0.0.1:6666", DB: 0})
rdb.Set(ctx, "doc:42", `{"title":"hello"}`, time.Hour)
val, _ := rdb.Get(ctx, "doc:42").Result()
```

```java
// Java (Jedis)
try (Jedis jedis = new Jedis("127.0.0.1", 6666)) {
    jedis.setex("doc:42", 3600, "{\"title\":\"hello\"}");
    String val = jedis.get("doc:42");
}
```

```javascript
// Node.js (ioredis)
const Redis = require("ioredis");
const redis = new Redis({ host: "127.0.0.1", port: 6666 });
await redis.set("doc:42", JSON.stringify({ title: "hello" }), "EX", 3600);
console.log(await redis.get("doc:42"));
```

</details>

---

## Why XRocksCache?

### Architecture Overview

```mermaid
flowchart LR
    Client["Redis Clients / DMS / HTTP"] --> Proto["RESP2 TCP (6666) & Read-Only HTTP + /metrics (8080)"]
    Proto --> FastPath["Async Fast Path (PING/AUTH/SELECT)"]
    Proto --> ReadSem["Read Pool (8x Priority)"]
    Proto --> WriteSem["Write Pool + write-rate-mib Limiter"]
    ReadSem --> Cache["Block Cache (70% + Pin L0) & OS Page Cache (~60% RAM for Blobs)"]
    WriteSem --> Watermark["Disk Watermarks (85% warn / 90% slowdown / 95% reject)"]
    Cache --> Engine["RocksDB Multi-DB (LZ4 + BlobDB >= 16KiB + 02:30 Daily Compaction)"]
    Watermark --> Engine
```

### Positioning & Cost Comparison

| Dimension | In-Memory Redis | Apache Kvrocks | **XRocksCache** |
| :--- | :--- | :--- | :--- |
| **Core focus** | Full-featured in-memory DB | Full Redis replacement (cluster, replication, complex types) | **Zero-tuning, read-first, ultra-low-cost single-node disk read cache** |
| **60GiB cache est. monthly cost** | 64GiB+ RAM instance (~$400+/mo) | Mid/high-spec multi-core + large SSD | **2C4G + 100GiB SSD (~$20/mo, ~95% cost reduction)** |
| **Operational complexity** | Moderate | Higher (dozens of RocksDB & cluster knobs) | **Minimal (auto-tuned + daily 02:30 off-peak compaction + disk watermarks)** |
| **Large-value read protection** | Large values stall single thread | No foreground write limiter or read/write isolation | **BlobDB + 8:1 read/write isolation + `write-rate-mib` read protection** |
| **Built-in observability & APIs** | External exporter / proxy needed | RESP only | **Built-in read-only HTTP API + Prometheus `/metrics` + Grafana dashboard + DMS ready** |

> **When to choose what**: If you need write-heavy throughput, complex Redis data types (Hash/ZSet/Stream), or clustering/replication, choose **Redis / Valkey / Apache Kvrocks**. If you need a **dirt-cheap, zero-tuning, 95%+ read-heavy cache layer for tens of GiBs of text/JSON values**, XRocksCache is purpose-built for you.

---

## Maximum QPS Reference on 2C4G Across Disk IOPS Tiers

The table below provides recommended `write-rate-mib` values and maximum QPS reference ceilings on a **2C4G cloud instance** across disk IOPS/throughput tiers (anchored on Alibaba Cloud ESSD PL1 measurements; AWS `gp3`, GCP `pd-ssd`, and local NVMe volumes map directly by equivalent IOPS/throughput. **100 GiB / 6,800 IOPS numbers are live measurements**; higher tiers are projected references from live baselines and disk performance formulas—see [write rate & IOPS guide](docs/write-rate_EN.md)):

| Disk IOPS / throughput tier<br>(ESSD PL1 / equivalent SSD) | Recommended `write-rate-mib` | 2C4G max hot-read QPS<br>(`1KiB` in-RAM) | 2C4G RAM-exceeding hot mixed<br>(`16KiB` 95R/5W Zipfian) | 2C4G full random cold disk read<br>(`16KiB` 100% GET Uniform) | Best for |
| :---: | :---: | :---: | :---: | :---: | :--- |
| **6,800 IOPS / 170 MB/s**<br>(100 GiB PL1 baseline) | **35** (default) | **53,495** (measured) | **32,540** (measured) | **8,696** (measured, 136 MiB/s) | Best cost-efficiency starting baseline |
| **11,800 IOPS / 220 MB/s**<br>(200 GiB PL1 / equiv. gp3) | **45 – 50** | **~53,000** | **~35,000 – 38,000** | **~11,000 – 13,000** | >10k IOPS, much stronger cold-read & large-value headroom |
| **16,800 IOPS / 270 MB/s**<br>(300 GiB PL1 / equiv. gp3) | **60** | **~53,000** | **~38,000 – 40,000** | **~14,000 – 16,000** | Approaches 2 vCPU cold-read soft ceiling; ideal for high cold-read ratios |
| **26,800 IOPS / 350 MB/s**<br>(500 GiB PL1) | **70 – 80** | **~53,000** | **~40,000** (2C ceiling) | **~16,000 – 20,000** (2C ceiling) | High disk throughput; upgrade to **4C8G** to unlock full disk IOPS |
| **50,000 IOPS / 350+ MB/s**<br>(1,000 GiB PL1 / local NVMe) | **80 – 100** | **~53,000** (2× on 4C) | **~40,000** (60k–80k on 4C) | **~18,000 – 20,000** (4C/8C saturates disk) | Large 100GiB+ caches; pair with **4C8G / 8C16G** |

> Sizing & configuration notes:
> - **Match `write-rate-mib` to disk bandwidth**: Keep `write-rate-mib` around **20%–25%** of single-disk throughput. Background compaction rate limiting automatically scales to `≥ 2× write-rate-mib` to prevent write stalls.
> - **Verify instance storage bandwidth**: Effective disk performance is `min(disk spec cap, VM instance storage IOPS/bandwidth cap)`. Choose instances with explicit baseline storage bandwidth (e.g., `ecs.u2a`, `g`, `c` series) and avoid shared/burstable VM tiers or low-IOPS volumes (`PL0`).

---

## Key Features

- **Redis RESP2 compatibility**: `GET`, `MGET`, `GETDEL`, `GETEX`, `SET` (`EX`/`PX`/`NX`/`XX`/`GET`/`KEEPTTL`), `SETEX`, `PSETEX`, `SETNX`, `MSET`, `DEL`, `UNLINK`, `EXISTS`, `EXPIRE`, `PEXPIRE`, `TTL`, `PTTL`, `TYPE`, `STRLEN`, `SCAN` (`fill_cache(false)` protects hot Block Cache), `INCR`, `DECR`, `INCRBY`, `DECRBY`, `SELECT`, `INFO [section]`, `DBSIZE`, `CONFIG GET` (read-only), `TIME`, `PING`, `ECHO`, `AUTH`, `HELLO`, `CLIENT`, `COMMAND`, `QUIT`.
- **Physically isolated multi-DB**: Supports `databases` (default `16`, range `1..256`), isolated under `<dir>/rocksdb/db<N>` (`db1+` opened lazily on first write), sharing one Block Cache and unified disk watermarks.
- **Zero-tuning read-first storage**: Powered by RocksDB (LZ4, Leveled Compaction, BlobDB `>= 16KiB`, Blob GC, TTL Compaction Filter) with automatic CPU/RAM/disk derivation and daily off-peak compaction (`compaction-schedule 02:30` default).
- **Guardrails**: `key <= 512KiB`, `value <= 5MiB`, write `TTL <= 15 days`; immediate logical expiration on reads; automatic three-tier disk protection (`85% warn → 90% slowdown → 95% reject`).
- **Cloud-native observability**: Optional read-only HTTP API (`/get`, `/mget`, `/exists`, `/ttl`, `/status`, `/health`; see [HTTP API guide](docs/http-api_EN.md)), standard Prometheus **`/metrics`** endpoint (with lock-free GET/SET latency histograms), ready-to-import [Grafana dashboard](deploy/grafana-dashboard.json), plus Alibaba Cloud DMS and Redis GUI compatibility.

---

## Alibaba Cloud Live Benchmark (`ecs.u2a-c1m2.large` 2C4G + 100GiB ESSD PL1)

> Environment: Alibaba Cloud `ecs.u2a-c1m2.large` (2 vCPU / 4 GiB RAM, 20k/110k storage IOPS, 1.2/10 Gbps storage bandwidth), Ubuntu 24.04 (Linux 6.8), 100GiB `cloud_essd / PL1` data disk (6,800 IOPS / 170 MB/s, mounted at `/data` with `ext4 noatime`), executed via [benchmark/run-2c4g-u2a.sh](benchmark/run-2c4g-u2a.sh) on isolated `db15` (`write-rate-mib=35`, `8.86 GiB` on disk, 7.03M read hits, **0 errors**, zero impact on `db0`, `rocksdb_pending_compaction_bytes=162KiB`).

| Scenario | Read ratio / dist | Achieved QPS | Throughput (MiB/s) | GET P50 | GET P99 | SET P99 | Notes |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `1KiB × 200K` (~200MiB hot) | 100%R / Zipfian | **53,495** | 52.2 | 0.61 ms | **1.05 ms** | - | In-RAM hot-read ceiling on 2C4G |
| `1KiB × 200K` (~200MiB mixed) | 95%R / Zipfian | **52,428** | 51.2 | 0.61 ms | **1.06 ms** | 3.15 ms | GET P99 is `0.10 ms` at steady 5,000 QPS |
| `16KiB × 6GiB` load (BlobDB) | 100% SET | **2,070** | 32.3 | - | - | - | Steady near `write-rate-mib=35` with 0 stalls |
| `16KiB × 6GiB` **RAM-exceeding cold read** | 100%R / Uniform | **8,696** | 135.9 | 1.79 ms | **17.83 ms** | - | Full random disk reads after `drop_caches` |
| `16KiB × 6GiB` cold mixed (1,000 QPS) | 95%R / Uniform | **1,000** | 15.6 | 0.16 ms | **1.36 ms** | 1.79 ms | Read/write isolation keeps steady latency < 2ms |
| `16KiB × 6GiB` RAM-exceeding hot mixed | 95%R / Zipfian | **32,540** | 508.4 | 0.82 ms | **2.00 ms** | 11.14 ms | >32k QPS with 2ms GET P99 on 6GiB dataset / 4GiB RAM |
| `64KiB × 256MiB` (BlobDB 100R / 95R5W) | 100%R / 95%R | **15,151 / 11,300** | 947 / 706 | 0.99 / 0.13 ms | **2.72 / 1.10 ms** | 28.84 ms | Write rate-limiting does not block GETs |
| `256KiB × 256MiB` (BlobDB 100R / 95R5W) | 100%R / 95%R | **4,883 / 2,816** | 1,221 / 704 | 2.95 / 0.14 ms | **10.22 / 1.08 ms** | 115.34 ms | >1.2 GiB/s pure read; 1.08ms GET P99 under mixed load |
| `1MiB × 256MiB` (BlobDB 100R / 95R5W) | 100%R / 95%R | **1,189 / 659** | 1,189 / 659 | 5.90 / 0.59 ms | **18.61 / 3.11 ms** | 230.69 ms | 3.11ms GET P99 even under 1MiB mixed writes |

### Scaling & Upgrade Redlines for 2C4G + 100GiB PL1

| Upgrade action | Trigger signals (via Prometheus `/metrics`, DMS `INFO`, or `/status`) | Rationale |
| :--- | :--- | :--- |
| **Expand data disk<br>`100G → 200–300G PL1`** | Sustained disk cold-read QPS **> 4,500 – 5,500** (or disk IOPS > 5,000), or disk usage nears 85% `warn` watermark (~66 GiB) | 100GiB PL1 random cold-read ceiling reached ~8,696 QPS (136 MiB/s); keep 30%–40% headroom for writes and compaction |
| **Upgrade RAM<br>`2C4G → 2C8G`** | Hot working set exceeds **~2.5 GiB** (`rocksdb_block_cache_usage_bytes` saturated), driving higher cold-read ratios and sustained **GET P99 > 20–30 ms** | 2C4G effective hot cache is ~2.6GiB (~889MiB Block Cache + ~1.7GiB Page Cache); 2C8G expands it to ~6.2GiB |
| **Upgrade CPU<br>`2C → 4C8G`** | Sustained total QPS **> 20,000 – 30,000**, or CPU > 70% with host load > 4 and `rocksdb_l0_files` > 15 | 2C4G sustains 53k 1KiB hot QPS and 32k 6GiB Zipfian QPS; ample headroom for typical read-heavy workloads |
| **Expand disk + 4C8G + raise `write-rate-mib`** | Sustained write throughput regularly hits `35 MiB/s` (e.g., heavy large-value refills) causing elevated `SET P99` queuing | Upgrading CPU alone without more disk bandwidth and higher `write-rate-mib` cannot reduce rate-limiter queuing; pair 200–300GiB PL1 + 4C8G with `write-rate-mib 45–60` |

---

## Build from Source & Native Deployment

Requires the Rust toolchain (`rustc` / `cargo`), a C++ compiler, and `libclang` (Debian/Ubuntu: `sudo apt-get install -y clang libclang-dev g++ pkg-config`):

```bash
cargo build --release --bin xrockscache
cargo build --release --bin xrcbench
# Build benchmark tool standalone (without RocksDB or libclang)
cargo build --release --no-default-features --bin xrcbench
RUSTFLAGS="-D warnings" cargo test

# Start with zero-config defaults or a custom config file
./target/release/xrockscache
./target/release/xrockscache -c xrockscache.conf
```

- **Linux `systemd` deployment**: see `deploy/install-linux.sh` and `deploy/xrockscache.service`.
- **Documentation**: [HTTP & Prometheus API](docs/http-api_EN.md) | [Write Rate & IOPS Guide](docs/write-rate_EN.md) | [Code Reading Guide](docs/code-reading-guide_EN.md) | [Security Policy](SECURITY_EN.md) | [Roadmap](ROADMAP_EN.md).

## License & Historical Baselines

- Licensed under the [Apache-2.0](LICENSE) License.
- Historical baselines: the minimal C++ version is preserved in local tag `release_tag_cpp_baseline_20260907`, and the Go version in tag `go_tag`.
