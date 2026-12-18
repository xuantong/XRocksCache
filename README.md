# XRocksCache

[![CI](https://github.com/xuantong/XRocksCache/actions/workflows/ci.yml/badge.svg)](https://github.com/xuantong/XRocksCache/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/xuantong/XRocksCache?include_prereleases)](https://github.com/xuantong/XRocksCache/releases)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.80%2B-orange.svg)](Cargo.toml)

[English Documentation](README_EN.md) | [路线图](ROADMAP.md) | [更新日志](CHANGELOG.md) | [贡献指南](CONTRIBUTING.md)

**XRocksCache** 是一个用 Rust 编写的**超低成本、高速硬盘读缓存**（单机、兼容 Redis RESP2 协议与可选只读 HTTP API），**专为读多写少、缓存容量远超内存**的业务场景设计。

用一台低配 **2C4G + 100GiB 高速云盘（月成本约 ¥150）** 即可承载数十 GiB 级文本/JSON 缓存，实测跑出 **5.3 万 QPS 热读（P99 1.05ms）**、**穿透内存 3.25 万 QPS 热点混合（P99 2.00ms）** 与 **1.2 GiB/s 大 Value 吞吐**，以不到 **1/20 的硬件成本**替代高内存云 Redis。

> **上线必读（两条核心前提）**：
> 1. **专为读多写少场景适配**：聚焦 95%+ 读或纯读缓存业务（支持 1KiB ~ 5MiB 文本/JSON 大 Value）；**高吞吐写入与写密集负载不是本项目目标**。
> 2. **务必按挂载硬盘的 IOPS / 吞吐配置 `write-rate-mib`**：上线前必须设置 `write-rate-mib` 限定前台写盘速率（建议取单盘吞吐的 **20%~25%**，如 170 MB/s 盘设为 `35`），为冷读打盘与后台 Compaction 预留余量，守住读路径毫秒级 P99。
>
> **云平台测试声明**：XRocksCache 配置已完全去云厂商绑定，支持任意云盘与本地 NVMe SSD。**目前已在阿里云 ECS + ESSD PL1 上完成多轮完整实机压测**，AWS / GCP / 本地 NVMe 等其他环境基准测试将在后续逐步补齐。

---

## 60 秒极速启动（一键 Docker 部署）

### 方式 1：一条命令启动（推荐）

```bash
docker run -d \
  --name xrockscache \
  --restart unless-stopped \
  -p 6666:6666 \
  -v xrockscache-data:/var/lib/xrockscache \
  ghcr.io/xuantong/xrockscache:latest
```

### 方式 2：Docker Compose 启动

```bash
git clone https://github.com/xuantong/XRocksCache.git && cd XRocksCache
docker compose up -d
```

### 立即验证（任何 Redis 客户端开箱直连）

```bash
redis-cli -p 6666 PING
redis-cli -p 6666 SET user:1001 '{"name":"alice"}' EX 3600
redis-cli -p 6666 GET user:1001
# 镜像内置零依赖压测工具 xrcbench，可一键自测
docker exec xrockscache xrcbench -addr 127.0.0.1:6666 -mode load -keys 10000 -val-size 1024
```

<details>
<summary>多语言 Redis 客户端零改造接入示例（Python / Go / Java / Node.js）</summary>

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

## 为什么选择 XRocksCache？

### 架构一览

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

### 定位与成本对比

| 维度 | 内存 Redis | Apache Kvrocks | **XRocksCache** |
| :--- | :--- | :--- | :--- |
| **核心定位** | 全功能内存数据库 | 全功能持久化 Redis 替代（集群/复制/复杂结构） | **零调参、读优先、超低成本单机硬盘读缓存** |
| **60GiB 缓存参考月成本** | 需 64G+ 内存实例（约 ¥3,000+ / 月） | 推荐中高配多核 + 大盘 | **2C4G + 100G 云盘（约 ¥150 / 月，降本 ~95%）** |
| **运维复杂度** | 中等 | 较高（需调优大量 RocksDB 与集群参数） | **极低（全自动调参 + 每日 02:30 离峰整理 + 三级水位保护）** |
| **大 Value 读保护** | 大 Key 易阻塞单线程 | 无前台写限速与读写并发隔离 | **BlobDB + 8:1 读写隔离 + `write-rate-mib` 保护读延迟** |
| **原生观测与接口** | 需额外 Exporter / 网关 | 仅 RESP | **内置只读 HTTP API + Prometheus `/metrics` + Grafana 模板 + DMS 兼容** |

> **如何选型**：需要高并发写入、复杂数据结构（ZSet/Hash/Stream）或强一致主从集群，请直接选用 **Redis / Valkey / Apache Kvrocks**；如果你需要一个**极省钱、免调优、95%+ 读多写少、可扛几十 GiB 文本/JSON 大 Value 的读缓存层**，XRocksCache 正为此而生。

---

## 2C4G 搭配不同硬盘 IOPS 的最大 QPS 参考与推荐配置

下表基于 **2C4G 云主机** 给出不同磁盘 IOPS/吞吐档位对应的 `write-rate-mib` 推荐值与最大 QPS 参考（以阿里云 ESSD PL1 为实测锚点，其他云厂商如 AWS `gp3` / GCP `pd-ssd` / 本地 NVMe 可按同等 IOPS 与吞吐对应参考；其中 **100 GiB / 6,800 IOPS 为阿里云实机压测数据**，更高档位为基于实测基准与磁盘性能公式推算的参考值，详见 [写入限速与 IOPS 参数说明](docs/write-rate.md)）：

| 磁盘 IOPS / 吞吐档位<br>（参考 ESSD PL1 / 同级云盘） | 推荐 `write-rate-mib` | 2C4G 最大热读 QPS<br>(`1KiB` 内存命中) | 2C4G 穿透内存热点混合<br>(`16KiB` 95R/5W Zipfian) | 2C4G 全随机冷读打盘<br>(`16KiB` 100% GET Uniform) | 适用场景 |
| :---: | :---: | :---: | :---: | :---: | :--- |
| **6,800 IOPS / 170 MB/s**<br>(100 GiB PL1 基线) | **35**（默认） | **53,495**（实测） | **32,540**（实测） | **8,696**（实测, 136 MiB/s） | 低成本起步首选，性价比最高 |
| **11,800 IOPS / 220 MB/s**<br>(200 GiB PL1 / 同级 gp3) | **45 ~ 50** | **~53,000** | **~35,000 ~ 38,000** | **~11,000 ~ 13,000** | IOPS 破万，冷读与大 Value 抗压显著增强 |
| **16,800 IOPS / 270 MB/s**<br>(300 GiB PL1 / 同级 gp3) | **60** | **~53,000** | **~38,000 ~ 40,000** | **~14,000 ~ 16,000** | 接近 2 vCPU 冷读软顶，适合高冷读比业务 |
| **26,800 IOPS / 350 MB/s**<br>(500 GiB PL1) | **70 ~ 80** | **~53,000** | **~40,000**（2C 软顶） | **~16,000 ~ 20,000**（2C 软顶） | 盘吞吐达高位，建议升 **4C8G** 释放全部 IOPS |
| **50,000 IOPS / 350+ MB/s**<br>(1,000 GiB PL1 / 本地 NVMe) | **80 ~ 100** | **~53,000**（升 4C 可翻倍） | **~40,000**（升 4C 可至 6~8 万） | **~18,000 ~ 20,000**（升 4C/8C 释放全盘性能） | 大容量高冷读，推荐 **4C8G / 8C16G** 承载百 GiB 级缓存 |

> 选型与配置注意：
> - **严格按盘设限速**：`write-rate-mib` 决定允许写入磁盘的最大持续带宽，建议始终设为单盘理论吞吐的 **20%~25%**；后台 Compaction 限速会自动按 `≥ 2× write-rate-mib` 匹配，避免 Write Stall。
> - **核对云主机存储带宽上限**：实际磁盘性能取 `min(云盘规格上限, 云主机实例存储 IOPS/带宽上限)`，选购低配云主机时请优先选择带明确存储基准带宽的机型（如阿里云 `ecs.u2a` / `g` / `c` 系列），避开共享型 `ecs.e`、突发 `t5/t6` 与低性能 `PL0`。

---

## 核心能力

- **Redis RESP2 兼容**：支持 `GET`、`MGET`、`GETDEL`、`GETEX`、`SET`（`EX`/`PX`/`NX`/`XX`/`GET`/`KEEPTTL`）、`SETEX`、`PSETEX`、`SETNX`、`MSET`、`DEL`、`UNLINK`、`EXISTS`、`EXPIRE`、`PEXPIRE`、`TTL`、`PTTL`、`TYPE`、`STRLEN`、`SCAN`（`fill_cache(false)` 不污染热缓存）、`INCR`、`DECR`、`INCRBY`、`DECRBY`、`SELECT`、`INFO [section]`、`DBSIZE`、`CONFIG GET`（只读）、`TIME`、`PING`、`ECHO`、`AUTH`、`HELLO`、`CLIENT`、`COMMAND`、`QUIT`。
- **多库物理隔离**：支持 `databases`（默认 `16`，范围 `1..256`），每个 DB 独立存储在 `<dir>/rocksdb/db<N>`（`db1+` 首次写入按需创建），共享单一 Block Cache 与统一磁盘水位线。
- **读优先存储与零调参**：基于 RocksDB（LZ4、Leveled Compaction、BlobDB `>= 16KiB`、Blob GC、TTL Compaction Filter），根据 CPU/内存/磁盘空间自动推导全部内部参数；默认通过 `compaction-schedule 02:30` 在每日凌晨低峰期统一整理并物理回收过期数据。
- **产品硬约束**：`key <= 512KiB`，`value <= 5MiB`，写入 `TTL <= 15 天`；读路径保证过期 key 立即不可见；磁盘水位线 `85% warn → 90% slowdown → 95% reject` 自动拒写护盘。
- **开箱即用可观测性**：可选只读 HTTP API（`/get`、`/mget`、`/exists`、`/ttl`、`/status`、`/health`，详见 [HTTP 接口文档](docs/http-api.md)）、标准 Prometheus **`/metrics`** 端点（含 GET/SET 无锁延迟直方图）与 [Grafana 面板模板](deploy/grafana-dashboard.json)，同时兼容阿里云 DMS 与常见 Redis GUI。

---

## 阿里云实机压测（`ecs.u2a-c1m2.large` 2C4G + 100GiB ESSD PL1）

> 实机环境：阿里云 `ecs.u2a-c1m2.large`（2 vCPU / 4 GiB RAM，存储基准 2 万 IOPS / 1.2 Gbps、峰值 11 万 IOPS / 10 Gbps），Ubuntu 24.04（Linux 6.8），数据盘 100GiB `cloud_essd / PL1`（6,800 IOPS / 170 MB/s，挂载于 `/data`，`ext4 noatime`），通过 [benchmark/run-2c4g-u2a.sh](benchmark/run-2c4g-u2a.sh) 在隔离库 `db15` 实测（`write-rate-mib=35`，总落盘 `8.86 GiB`，702.8 万次读命中、**0 错误**、`db0` 零污染、`rocksdb_pending_compaction_bytes=162KiB`）。

| 场景 | 读比 / 分布 | 实测 QPS | 吞吐 (MiB/s) | GET P50 | GET P99 | SET P99 | 说明 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `1KiB × 200K`（~200MiB 热读） | 100%R / Zipfian | **53,495** | 52.2 | 0.61 ms | **1.05 ms** | - | 2C4G 内存命中热读极限 |
| `1KiB × 200K`（~200MiB 混合） | 95%R / Zipfian | **52,428** | 51.2 | 0.61 ms | **1.06 ms** | 3.15 ms | 5,000 QPS 稳态下 GET P99 仅 `0.10 ms` |
| `16KiB × 6GiB` 灌库（BlobDB） | 100% SET | **2,070** | 32.3 | - | - | - | 全程稳定贴近 `write-rate-mib=35`，0 stall |
| `16KiB × 6GiB` **穿透内存全冷读打盘** | 100%R / Uniform | **8,696** | 135.9 | 1.79 ms | **17.83 ms** | - | `drop_caches` 后全随机打盘，逼近 100G PL1 物理极限 |
| `16KiB × 6GiB` 穿透内存冷读混合（1,000 QPS） | 95%R / Uniform | **1,000** | 15.6 | 0.16 ms | **1.36 ms** | 1.79 ms | 读写隔离生效，冷读+写入稳态延迟 < 2ms |
| `16KiB × 6GiB` 穿透内存热点混合 | 95%R / Zipfian | **32,540** | 508.4 | 0.82 ms | **2.00 ms** | 11.14 ms | 6GiB > 4GiB 内存下破 3.2 万 QPS，P99 仅 2ms |
| `64KiB × 256MiB`（BlobDB 纯读 / 95R5W） | 100%R / 95%R | **15,151 / 11,300** | 947 / 706 | 0.99 / 0.13 ms | **2.72 / 1.10 ms** | 28.84 ms | 写限速排队不阻塞读请求 |
| `256KiB × 256MiB`（BlobDB 纯读 / 95R5W） | 100%R / 95%R | **4,883 / 2,816** | 1,221 / 704 | 2.95 / 0.14 ms | **10.22 / 1.08 ms** | 115.34 ms | 大 Value 读突破 1.2 GiB/s，混合读 P99 仅 1.08ms |
| `1MiB × 256MiB`（BlobDB 纯读 / 95R5W） | 100%R / 95%R | **1,189 / 659** | 1,189 / 659 | 5.90 / 0.59 ms | **18.61 / 3.11 ms** | 230.69 ms | 1MiB 混合读写下 GET P99 仅 3.11ms |

### 2C4G + 100GiB PL1 扩容升级红线（运维决策参考）

| 升级动作 | 触发监控信号（通过 Prometheus `/metrics`、DMS `INFO` 或 `/status` 观察） | 依据 |
| :--- | :--- | :--- |
| **扩数据盘容量<br>`100G → 200~300G PL1`** | 纯冷读打盘 QPS 持续 **> 4,500 ~ 5,500**（或云盘 IOPS 持续 > 5,000），或磁盘占用接近 85% `warn` 水位线（~66 GiB） | 100GiB PL1 实测全随机冷读上限 ~8,696 QPS（136 MiB/s），需预留 30%~40% 给写入与 Compaction |
| **升内存<br>`2C4G → 2C8G`** | 热数据集超过 **~2.5 GiB**（`rocksdb_block_cache_usage_bytes` 持续打满），冷读比例上升且业务 **GET P99 持续 > 20~30 ms** | 2C4G 有效热缓存 ~2.6GiB（Block Cache ~889MiB + Page Cache ~1.7GiB）；升 2C8G 后热缓存扩至 ~6.2GiB |
| **升 CPU<br>`2C → 4C8G`** | 总 QPS 持续 **> 20,000 ~ 30,000**，或长期 CPU > 70%、系统 Load 持续 > 4 且 `rocksdb_l0_files` 长期 > 15 | 2C4G 实测 1KiB 热读 5.3 万 QPS、6GiB 热点混合 3.2 万 QPS；常规读多写少场景 CPU 充裕 |
| **同步扩盘 + 升 4C8G + 调大 `write-rate-mib`** | 持续写入带宽长期逼近 `35 MiB/s`（如大 Value 高频回源）导致 `SET P99` 排队升高 | 仅升 CPU 不调大云盘与 `write-rate-mib` 无法降低限速排队延迟；扩至 200~300GiB PL1 + 4C8G 后可将 `write-rate-mib` 放宽至 `45~60` |

---

## 从源码构建与原生部署

需要 Rust 工具链（`rustc` / `cargo`）、C++ 编译器与 `libclang`（Debian/Ubuntu：`sudo apt-get install -y clang libclang-dev g++ pkg-config`）：

```bash
cargo build --release --bin xrockscache
cargo build --release --bin xrcbench
# 仅构建压测工具（无需 RocksDB 与 libclang）
cargo build --release --no-default-features --bin xrcbench
RUSTFLAGS="-D warnings" cargo test

# 零配置启动或指定配置文件启动
./target/release/xrockscache
./target/release/xrockscache -c xrockscache.conf
```

- **Linux `systemd` 生产部署**：见 `deploy/install-linux.sh` 与 `deploy/xrockscache.service`。
- **文档导航**：[HTTP 与 Prometheus 接口](docs/http-api.md) | [写入限速与 IOPS 指南](docs/write-rate.md) | [代码阅读指南](docs/code-reading-guide.md) | [安全策略](SECURITY.md) | [路线图](ROADMAP.md)。

## 开源协议与历史基线

- 本项目基于 [Apache-2.0](LICENSE) 开源协议发布。
- 历史参考基线：C++ 精简版保存于本地 tag `release_tag_cpp_baseline_20260907`，Go 版本保存于 tag `go_tag`。
