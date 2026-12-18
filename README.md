# XRocksCache

XRocksCache 是一个**超低成本、高速硬盘读缓存**服务（单机、Redis RESP 兼容 String K/V，Rust 实现），核心解决**读多写少、容量远超内存**场景下的低成本高并发读问题。当前生产上线基线为阿里云 `cloud_essd / PL1`，优先验证 4C8G、100GiB 数据盘；PL0 不在上线支持范围内。

当前生产存储路径使用 RocksDB。XRocksCache 不自研 segment、SST 或 blob 文件格式，而是把 WAL、memtable、SST、blob files、compaction 和 blob GC 交给 RocksDB。

英文文档见 [README_EN.md](README_EN.md)。

## 产品定位与适用边界

- **核心定位**：超低成本高速硬盘读缓存，面向读密集（如 95%+ 读或纯读缓存）业务，用低配云主机 + 高速云盘承载数十至百 GiB 级缓存数据（支持 1KiB~5MiB 大 Value），替代高成本大内存 Redis。
- **读路径优先**：通过 RocksDB Block Cache、Bloom Filter、BlobDB（>= 16KiB 自动 KV 分离）以及只读 HTTP API，重点保障单点/批量读的吞吐与低延迟。
- **写路径定位**：**高吞吐写入与写密集负载不是本项目重点解决的问题**。写路径主动通过 `write-rate-mib` 写速率限制与磁盘水位线（`warn` / `slowdown` / `reject`）进行保护，以防止突增写入与 Compaction 挤压读性能或写满磁盘。

## 当前能力

- 服务端二进制：`xrockscache`（压测工具：`xrcbench`）
- 协议：Redis RESP2 常用命令 + 可选只读 HTTP API（`/get`、`/mget`、`/exists`、`/ttl`、`/status`、`/health`，详见 [HTTP 只读接口文档](docs/http-api.md)）
- 多库隔离：支持 Redis 风格多 DB（配置文件通过 `databases` 设置最大库数，默认 `16`，范围 `1..256`），每个 DB 独立存储在 `<dir>/rocksdb/db<N>`（`db1+` 首次写入时按需创建，共享 Block Cache 与统一磁盘水位线）；RESP 连接通过 `SELECT <index>` 切换 DB，HTTP 查询通过 `?db=<index>` 指定 DB，压测工具 `xrcbench` 支持 `-db <index>`
- 命令：`GET`、`MGET`、`SET`、`MSET`、`DEL`、`EXISTS`、`EXPIRE`、`PEXPIRE`、`TTL`、`PTTL`、`TYPE`、`STRLEN`、`SCAN`（支持 `MATCH`/`COUNT`/`TYPE`，且 `fill_cache(false)` 不污染热块缓存）、`INCR`、`DECR`、`INCRBY`、`DECRBY`、`PING`、`ECHO`、`AUTH`、`HELLO`、`QUIT`、`SELECT`、`INFO [section]`、`DBSIZE`、`CONFIG GET`（只读）、`TIME`、`CLIENT`、`COMMAND`（可直接通过 VPC 内网录入阿里云 DMS 或连接 Redis GUI 查看）
- 生产存储：RocksDB，面向文本/JSON 缓存默认启用 LZ4 压缩、leveled compaction、blob files、blob GC、TTL compaction filter；默认按读多写少策略分配内存（Block Cache 占 RocksDB 预算 70%、Pin L0 索引/布隆过滤器、剩余内存留给 OS Page Cache 加速大 Value Blob 读）并放宽 SST/Blob 文件句柄缓存上限
- 定时整理：支持配置每日低峰期全量 Compaction 时间（`compaction-schedule`，默认本机时间每日 `02:30`，设为 `off` 时回退为 12 小时周期兜底），避免白天业务高峰触发周期性全量重写
- 约束：key <= 512KiB，value <= 5MiB，写入 TTL <= 15 天
- 过期语义：读路径保证过期 key 不可见；RocksDB compaction filter 负责延迟物理清理
- 配置策略：主配置只保留业务参数，RocksDB 细节由程序根据 CPU、内存和数据盘剩余空间自动计算

## 阿里云 ESSD IOPS 规格与推荐参数

阿里云 `cloud_essd / PL1` 性能随购买容量线性增长（官方公式）：
- **单盘 IOPS**：`min(1800 + 50 × 容量GiB, 50000)`
- **单盘吞吐**：`min(120 + 0.5 × 容量GiB, 350)` MB/s

作为读优先缓存，前台写限速 `write-rate-mib` 建议控制在单盘吞吐的 **20%~25%**，为随机读未命中与 RocksDB 后台 Compaction / Blob GC 预留充足的 IOPS 与带宽余量（详见 [写入限速与 IOPS 参数说明](docs/write-rate.md)）：

| 购买容量 (`disk-capacity-gib`) | ESSD PL1 理论 IOPS | ESSD PL1 理论吞吐 | 推荐 `write-rate-mib` | 推荐 `workers` | 适用说明 |
| :---: | :---: | :---: | :---: | :---: | :--- |
| **100 GiB**（默认基线） | 6,800 IOPS | 170 MB/s | **35**（默认） | 2 (2C4G) / 4 (4C8G) | 4C8G 上线验证基线 |
| **200 GiB** | 11,800 IOPS | 220 MB/s | **45 ~ 50** | 4 (4C8G) | IOPS 破万，冷读抗压明显提升 |
| **300 GiB** | 16,800 IOPS | 270 MB/s | **60** | 4 ~ 8 | 适合高冷读比或 64KiB~256KiB 中大 Value |
| **500 GiB** | 26,800 IOPS | 350 MB/s（PL1 上限） | **70 ~ 80** | 8 (8C16G) | 吞吐达 PL1 峰值（460GiB 起打满 350MB/s） |
| **1,000 GiB** | 50,000 IOPS（PL1 上限） | 350 MB/s（PL1 上限） | **80 ~ 100** | 8 ~ 16 | IOPS 与吞吐均达 PL1 上限（964GiB 起打满 5 万 IOPS） |

> 注意：
> - 实际可用性能取 `min(云盘规格上限, ECS 实例规格存储 IOPS/带宽上限)`，选购低配 ECS 时需同步核对实例规格的存储带宽。
> - `PL0`（100GiB 仅 3,000 IOPS / 125 MB/s）在随机冷读与 Compaction 并发时尾延迟不可控，不在支持范围内。
> - 若需更高单盘 IOPS/吞吐（如 `PL2` 起售 461GiB / 最高 10 万 IOPS、`PL3` 起售 1,261GiB / 最高 100 万 IOPS 或 ESSD AutoPL 预配置 IOPS），需在目标规格上单独压测验收。

## 本地压测参考（Docker 4C8G，非真实云盘验收）

> 说明：以下数据均在本地开发机 Docker 容器（限制 `--cpus=4 --memory=8g`，`xrockscache-4c8g.conf`：`workers=4`、`write-rate-mib=35`、`LZ4`、`BlobDB >= 16KiB`）通过 `xrcbench` 实测得到，**全部 0 错误**。本地数据集可大部分命中页缓存，主要用于验证 Rust 服务端与 RocksDB 路径的开销及大 Value 衰减趋势；真实云盘冷读表现需在目标阿里云 ECS + ESSD PL1 上单独压测（如 `benchmark/run-2c4g-u2a.sh`）。

### 1. 4C8G 混合负载（95% GET / 5% SET，Zipfian）

| 场景 | 目标 QPS | 实测 QPS | GET P50 | GET P99 | SET P99 | 错误数 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `1KiB`（200K keys, ~200MiB, `clients=64`） | 2,000 | 2,000 | 0.52 ms | 0.85 ms | 1.15 ms | 0 |
| `1KiB`（200K keys, ~200MiB, `clients=64`） | 5,000 | 4,999 | 0.53 ms | 0.90 ms | 1.18 ms | 0 |
| `1KiB`（200K keys, ~200MiB, `clients=64`） | 10,000 | 9,997 | 0.50 ms | 1.33 ms | 1.65 ms | 0 |
| `1KiB`（200K keys, ~200MiB, `clients=64`） | 无限制 | **19,100** | 3.28 ms | 5.64 ms | 5.96 ms | 0 |
| `32KiB` BlobDB（10K keys, ~320MiB, `clients=32`） | 1,000 | 1,000 | 0.57 ms | 1.00 ms | 2.42 ms | 0 |
| `32KiB` BlobDB（10K keys, ~320MiB, `clients=32`） | 3,000 | 3,000 | 0.55 ms | 0.88 ms | 2.49 ms | 0 |
| `32KiB` BlobDB（10K keys, ~320MiB, `clients=32`） | 无限制 | **11,712** | 2.59 ms | 4.65 ms | 6.82 ms | 0 |

### 2. Value 大小阶梯对比（1KiB ~ 4MiB，每档 ~128MiB 随机数据，Zipfian）

| Value 大小 | 灌库 QPS（`write-rate-mib=35`） | 纯读 100% GET QPS | 纯读 GET P99 | 95R/5W 混合 QPS | 95R/5W GET P99 | 95R/5W SET P99 |
| :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **1 KiB** | 8,638 | **21,192** | 3.47 ms | 19,123 | 3.47 ms | 3.70 ms |
| **16 KiB**（BlobDB 阈值） | 2,231 | **17,824** | 4.10 ms | 14,139 | 4.26 ms | 5.57 ms |
| **64 KiB** | 559 | **15,600** | 4.13 ms | 8,692 | 7.60 ms | 12.71 ms |
| **256 KiB** | 140 | **9,752** | 3.38 ms | 2,742 | 17.04 ms | 42.47 ms |
| **1 MiB** | 34.9 | **4,056** | 6.55 ms | 635 | 77.59 ms | 182.45 ms |
| **2 MiB** | 17.4 | **2,072** | 7.47 ms | 301 | 93.32 ms | 306.18 ms |
| **4 MiB** | 8.7 | **865** | 14.16 ms | 137 | 121.63 ms | 578.81 ms |

- **纯读表现**：从 `1KiB` 到 `4MiB` 全档位纯读 P99 稳定在 **3.4 ~ 14.2 ms**，大 Value 下也能稳定跑出数 GiB/s 级内存/页缓存读吞吐。
- **大 Value 写限速行为**：`>= 1MiB` 混合写入时，受默认 `write-rate-mib 35`（35 MiB/s）写预算保护，写请求会按设计排队以防止 Compaction 冲击读路径。
- **磁盘水位线实测**：在 256MiB tmpfs 容器中验证了 `warn (85%)` → `slowdown (90%)` → `reject (95%)` 三级水位线；触达 `reject` 后写入立即返回 `ERR disk usage exceeds reject watermark or free-space reserve`，读与 `DEL` 恢复路径保持正常。

## 阿里云实机压测（`ecs.u2a-c1m2.large` 2C4G + 100GiB ESSD PL1）

> 实机环境：阿里云 `ecs.u2a-c1m2.large`（2 vCPU / 4 GiB RAM，存储基准 2 万 IOPS / 1.2 Gbps、峰值 11 万 IOPS / 10 Gbps），Ubuntu 24.04（Linux 6.8），数据盘 100GiB `cloud_essd / PL1`（6,800 IOPS / 170 MB/s，挂载于 `/data`，`ext4 noatime`），通过 [benchmark/run-2c4g-u2a.sh](benchmark/run-2c4g-u2a.sh) 在隔离库 `db15` 实测（`read_workers=16 / write_workers=2`，`write-rate-mib=35`，总落盘 `8.86 GiB`，702.8 万次读命中、**0 错误**、`db0` 零污染、`rocksdb_pending_compaction_bytes=162KiB`）。

| 场景 | 读比 / 分布 | 实测 QPS | 吞吐 (MiB/s) | GET P50 | GET P99 | SET P99 | 说明 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `1KiB × 200K`（~200MiB 热读） | 100%R / Zipfian | **53,495** | 52.2 | 0.61 ms | **1.05 ms** | - | 2C4G 内存命中热读极限 |
| `1KiB × 200K`（~200MiB 混合） | 95%R / Zipfian | **52,428** | 51.2 | 0.61 ms | **1.06 ms** | 3.15 ms | 5,000 QPS 稳态下 GET P99 仅 `0.10 ms` |
| `16KiB × 6GiB` 灌库（BlobDB） | 100% SET | **2,070** | 32.3 | - | - | - | 全程稳定贴近 `write-rate-mib=35`，无 stall |
| `16KiB × 6GiB` **穿透内存全冷读打盘** | 100%R / Uniform | **8,696** | 135.9 | 1.79 ms | **17.83 ms** | - | `drop_caches` 后全随机打盘，逼近 100G PL1 物理极限 |
| `16KiB × 6GiB` 穿透内存冷读混合（1,000 QPS） | 95%R / Uniform | **1,000** | 15.6 | 0.16 ms | **1.36 ms** | 1.79 ms | 读写隔离生效，冷读+写入稳态延迟 < 2ms |
| `16KiB × 6GiB` 穿透内存热点混合 | 95%R / Zipfian | **32,540** | 508.4 | 0.82 ms | **2.00 ms** | 11.14 ms | 6GiB > 4GiB 内存下破 3.2 万 QPS，P99 仅 2ms |
| `64KiB × 256MiB`（BlobDB 纯读 / 95R5W） | 100%R / 95%R | **15,151 / 11,300** | 947 / 706 | 0.99 / 0.13 ms | **2.72 / 1.10 ms** | 28.84 ms | 写限速排队不再阻塞读请求 |
| `256KiB × 256MiB`（BlobDB 纯读 / 95R5W） | 100%R / 95%R | **4,883 / 2,816** | 1,221 / 704 | 2.95 / 0.14 ms | **10.22 / 1.08 ms** | 115.34 ms | 大 Value 读突破 1.2 GiB/s，混合读 P99 仅 1.08ms |
| `1MiB × 256MiB`（BlobDB 纯读 / 95R5W） | 100%R / 95%R | **1,189 / 659** | 1,189 / 659 | 5.90 / 0.59 ms | **18.61 / 3.11 ms** | 230.69 ms | 1MiB 混合读写下 GET P99 仅 3.11ms |

### 2C4G + 100GiB PL1 扩容升级红线（运维决策参考）

| 升级动作 | 触发监控信号（通过 DMS `INFO` 或 `/status` 观察） | 依据 |
| :--- | :--- | :--- |
| **扩数据盘容量<br>`100G → 200~300G PL1`** | 纯冷读打盘 QPS 持续 **> 4,500 ~ 5,500**（或云盘 IOPS 持续 > 5,000），或磁盘占用接近 85% `warn` 水位线（~66 GiB） | 100GiB PL1 实测全随机冷读上限 ~8,696 QPS（136 MiB/s），需预留 30%~40% 给写入与 Compaction；扩盘同步提升容量与 IOPS |
| **升内存<br>`2C4G → 2C8G`** | 热数据集超过 **~2.5 GiB**（`rocksdb_block_cache_usage_bytes` 持续打满），冷读比例上升且业务 **GET P99 持续 > 20~30 ms** | 2C4G 有效热缓存 ~2.5GiB（Block Cache 762MiB + Page Cache ~1.8GiB）；升 2C8G 后热缓存扩至 ~6.2GiB |
| **升 CPU<br>`2C → 4C8G`** | 总 QPS 持续 **> 20,000 ~ 30,000**，或长期 CPU > 70%、系统 Load 持续 > 4 且 `rocksdb_l0_files` 长期 > 15 | 2C4G 实测 1KiB 热读 5.3 万 QPS、6GiB 热点混合 3.2 万 QPS；常规读多写少场景 CPU 非常充裕 |

## 构建

资源限制、升级注意事项与待完成的环境验收见 [部署边界与上线验收](docs/production-readiness.md)。测试通过不代表 100G / 1 万 QPS / 100ms 目标已验收。

需要 Rust 工具链（`rustc` / `cargo`）、C++ 编译器与 `libclang`（如 Debian/Ubuntu 下安装 `clang libclang-dev g++`）：

```bash
cargo build --release --bin xrockscache
cargo build --release --bin xrcbench
# 仅构建压测工具（不依赖 RocksDB 与 libclang）
cargo build --release --no-default-features --bin xrcbench
cargo test
```

## 运行

```bash
./target/release/xrockscache -c xrockscache.conf
```

## 连接

```bash
redis-cli -p 6666 PING
redis-cli -p 6666 SET hello world EX 60
redis-cli -p 6666 GET hello
# 切换至 db 1（与 db 0 独立存储于 <dir>/rocksdb/db1）
redis-cli -p 6666 -n 1 SET hello world_db1 EX 60
redis-cli -p 6666 -n 1 GET hello
```

## 历史基线

- C++ 精简版保存在本地 Git tag `release_tag_cpp_baseline_20260907`
- Go 版本保存在 Git tag `go_tag`
