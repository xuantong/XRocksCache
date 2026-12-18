# XRocksCache

XRocksCache 是一个**超低成本、高速硬盘读缓存**服务（单机、Redis RESP 兼容 String K/V，Rust 实现），**专为读多写少、缓存容量远超内存**的业务场景打造。用极低成本的 **2C4G + 100GiB ESSD PL1** 即可跑出 **5.3 万 QPS 热读（P99 1.05ms）**、**穿透内存 3.25 万 QPS 热点混合（P99 2.00ms）** 与 **1.2 GiB/s 大 Value 读吞吐**，替代高昂的大内存 Redis 实例。

> **上线必读（两条核心前提）**：
> 1. **专为读多写少场景适配**：重点服务 95%+ 读或纯读缓存业务（支持 1KiB ~ 5MiB 文本/JSON 大 Value）；**高吞吐写入与写密集负载不是本项目目标**。
> 2. **务必按硬盘 IOPS / 吞吐配置 `write-rate-mib`**：上线前必须根据云盘规格设置 `write-rate-mib` 限定前台写盘速率（建议取单盘吞吐的 **20%~25%**，如 100GiB PL1 设为 `35`），为随机冷读与 RocksDB 后台 Compaction 预留足够 IOPS 与带宽，避免写入冲击读延迟。

英文文档见 [README_EN.md](README_EN.md)。

## 2C4G 搭配不同云盘 IOPS 的最大 QPS 参考与推荐配置

阿里云 `cloud_essd / PL1` 性能随购买容量线性增长（官方公式）：
- **单盘 IOPS**：`min(1800 + 50 × 容量GiB, 50000)`
- **单盘吞吐**：`min(120 + 0.5 × 容量GiB, 350)` MB/s

下表基于 **2C4G（如 `ecs.u2a-c1m2.large`）** 给出不同云盘容量与 IOPS 规格对应的 `write-rate-mib` 推荐值及适配的最大 QPS 参考（其中 **100 GiB 为阿里云实机压测数据**，200 GiB 及以上为基于 100 GiB 实测基准、PL1 性能公式与 2 vCPU 算力上限推算的参考值；详见 [写入限速与 IOPS 参数说明](docs/write-rate.md)）：

| 云盘容量 (`disk-capacity-gib`) | ESSD PL1 IOPS / 吞吐 | 推荐 `write-rate-mib` | 2C4G 最大热读 QPS<br>(`1KiB` 内存命中) | 2C4G 穿透内存热点混合<br>(`16KiB` 95R/5W Zipfian) | 2C4G 全随机冷读打盘<br>(`16KiB` 100% GET Uniform) | 适用场景 |
| :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| **100 GiB**（默认基线） | 6,800 IOPS / 170 MB/s | **35**（默认） | **53,495**（实测） | **32,540**（实测） | **8,696**（实测, 136 MiB/s） | 低成本起步首选，性价比最高 |
| **200 GiB** | 11,800 IOPS / 220 MB/s | **45 ~ 50** | **~53,000** | **~35,000 ~ 38,000** | **~11,000 ~ 13,000** | IOPS 破万，冷读与大 Value 抗压显著增强 |
| **300 GiB** | 16,800 IOPS / 270 MB/s | **60** | **~53,000** | **~38,000 ~ 40,000** | **~14,000 ~ 16,000** | 接近 2 vCPU 冷读软顶，适合高冷读比业务 |
| **500 GiB** | 26,800 IOPS / 350 MB/s | **70 ~ 80** | **~53,000** | **~40,000**（2C 软顶） | **~16,000 ~ 20,000**（2C 软顶） | 盘吞吐达 PL1 峰值，建议升 **4C8G** 释放全部 IOPS |
| **1,000 GiB** | 50,000 IOPS / 350 MB/s | **80 ~ 100** | **~53,000**（升 4C 可翻倍） | **~40,000**（升 4C 可至 6~8 万） | **~18,000 ~ 20,000**（升 4C/8C 可压榨至盘上限） | PL1 满配规格，推荐 **4C8G / 8C16G** 承载百 GiB 级缓存 |

> 选型与配置注意：
> - **严格按盘设限速**：`write-rate-mib` 决定允许写入云盘的最大持续带宽，建议始终保持在单盘理论吞吐的 **20%~25%**；同时后台 Compaction 限速会自动按 `2× write-rate-mib` 匹配，避免 Write Stall。
> - **ECS 实例存储带宽匹配**：实际盘性能取 `min(云盘规格上限, ECS 实例规格存储 IOPS/带宽上限)`。优先选择带明确存储基准带宽的 `ecs.u2a` / `g` / `c` 系列，避开共享型 `ecs.e` 或突发 `t5/t6`。
> - **拒绝 `PL0`**：`PL0`（100GiB 仅 3,000 IOPS / 125 MB/s）在随机冷读与 Compaction 并发时尾延迟不可控，不在支持范围内。若需 `PL2` / `PL3` 或 ESSD AutoPL 预配置 IOPS，请在目标规格上单独压测验收。

## 产品定位与当前能力

- **读路径优先**：通过 RocksDB Block Cache、Bloom Filter、BlobDB（`>= 16KiB` 自动 KV 分离）、8:1 读写信号量隔离以及可选只读 HTTP API，重点保障高并发读吞吐与毫秒级尾延迟。
- **写路径保护**：通过 `write-rate-mib` 写速率限制与三级磁盘水位线（`warn 85%` → `slowdown 90%` → `reject 95%`，触达 `reject` 自动拒写保护读与 `DEL` 恢复）兜底，严防突增写入挤垮读服务或打满磁盘。
- **服务端与压测工具**：服务端二进制 `xrockscache`，自带零 RocksDB 依赖压测工具 `xrcbench`。
- **协议与生态**：兼容常用 Redis RESP2 命令 + 可选只读 HTTP API（`/get`、`/mget`、`/exists`、`/ttl`、`/status`、`/health`，详见 [HTTP 只读接口文档](docs/http-api.md)）。
- **多库隔离**：支持 Redis 风格多 DB（`databases`，默认 `16`，范围 `1..256`），每个 DB 独立存储在 `<dir>/rocksdb/db<N>`（`db1+` 首次写入按需创建，共享 Block Cache 与统一磁盘水位线）；支持 RESP `SELECT`、HTTP `?db=` 与 `xrcbench -db`。
- **完整命令集**：`GET`、`MGET`、`SET`、`MSET`、`DEL`、`EXISTS`、`EXPIRE`、`PEXPIRE`、`TTL`、`PTTL`、`TYPE`、`STRLEN`、`SCAN`（支持 `MATCH`/`COUNT`/`TYPE`，且 `fill_cache(false)` 不污染热块缓存）、`INCR`、`DECR`、`INCRBY`、`DECRBY`、`PING`、`ECHO`、`AUTH`、`HELLO`、`QUIT`、`SELECT`、`INFO [section]`、`DBSIZE`、`CONFIG GET`（只读）、`TIME`、`CLIENT`、`COMMAND`（可直接通过 VPC 内网录入阿里云 DMS 或连接 Redis GUI 查看）。
- **读优先存储与离峰定时整理**：面向文本/JSON 缓存默认启用 `LZ4` 压缩、Leveled Compaction、BlobDB 与 Blob GC、TTL Compaction Filter；RocksDB 内存预算按 **70% Block Cache（Pin L0 索引与布隆过滤器）+ 20% 共享 WriteBuffer** 分配，剩余约 60% 宿主机内存留给 OS Page Cache 加速大 Value Blob 读，并放宽单 DB `max_open_files` 至 `512~2048`；默认通过 `compaction-schedule 02:30` 在每日凌晨 2:30 低峰期统一全量整理并回收过期数据（关闭白天随机全量重写）。
- **产品硬约束**：`key <= 512KiB`，`value <= 5MiB`，写入 `TTL <= 15 天`；读路径严格保证过期 key 不可见。

## 阿里云实机压测（`ecs.u2a-c1m2.large` 2C4G + 100GiB ESSD PL1）

> 实机环境：阿里云 `ecs.u2a-c1m2.large`（2 vCPU / 4 GiB RAM，存储基准 2 万 IOPS / 1.2 Gbps、峰值 11 万 IOPS / 10 Gbps），Ubuntu 24.04（Linux 6.8），数据盘 100GiB `cloud_essd / PL1`（6,800 IOPS / 170 MB/s，挂载于 `/data`，`ext4 noatime`），通过 [benchmark/run-2c4g-u2a.sh](benchmark/run-2c4g-u2a.sh) 在隔离库 `db15` 实测（`read_workers=16 / write_workers=2`，`write-rate-mib=35`，总落盘 `8.86 GiB`，702.8 万次读命中、**0 错误**、`db0` 零污染、`rocksdb_pending_compaction_bytes=162KiB`）。

| 场景 | 读比 / 分布 | 实测 QPS | 吞吐 (MiB/s) | GET P50 | GET P99 | SET P99 | 说明 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `1KiB × 200K`（~200MiB 热读） | 100%R / Zipfian | **53,495** | 52.2 | 0.61 ms | **1.05 ms** | - | 2C4G 内存命中热读极限 |
| `1KiB × 200K`（~200MiB 混合） | 95%R / Zipfian | **52,428** | 51.2 | 0.61 ms | **1.06 ms** | 3.15 ms | 5,000 QPS 稳态下 GET P99 仅 `0.10 ms` |
| `16KiB × 6GiB` 灌库（BlobDB） | 100% SET | **2,070** | 32.3 | - | - | - | 全程稳定贴近 `write-rate-mib=35`，0 stall |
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
| **升内存<br>`2C4G → 2C8G`** | 热数据集超过 **~2.5 GiB**（`rocksdb_block_cache_usage_bytes` 持续打满），冷读比例上升且业务 **GET P99 持续 > 20~30 ms** | 2C4G 有效热缓存 ~2.6GiB（Block Cache ~889MiB + Page Cache ~1.7GiB）；升 2C8G 后热缓存扩至 ~6.2GiB |
| **升 CPU<br>`2C → 4C8G`** | 总 QPS 持续 **> 20,000 ~ 30,000**，或长期 CPU > 70%、系统 Load 持续 > 4 且 `rocksdb_l0_files` 长期 > 15 | 2C4G 实测 1KiB 热读 5.3 万 QPS、6GiB 热点混合 3.2 万 QPS；常规读多写少场景 CPU 非常充裕 |
| **同步扩盘 + 升 4C8G + 调大 `write-rate-mib`** | 持续写入带宽长期逼近 `35 MiB/s`（如大 Value 高频回源）导致 `SET P99` 排队升高 | 仅升 CPU 不调大云盘与 `write-rate-mib` 无法降低限速排队延迟；扩至 200~300GiB PL1 + 4C8G 后可将 `write-rate-mib` 放宽至 `45~60` |

## 构建

资源限制、升级注意事项与环境验收见 [部署边界与上线验收](docs/production-readiness.md)。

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
