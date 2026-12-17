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
- 生产存储：RocksDB，启用 LZ4、leveled compaction、blob files、blob GC、TTL compaction filter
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
