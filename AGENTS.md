# XRocksCache 智能体协作指南

## 项目边界

- 服务端二进制目标固定为 `xrockscache`，压测工具二进制为 `xrcbench`。
- 默认配置文件为 `xrockscache.conf`，4C8G 基线配置为 `xrockscache-4c8g.conf`。
- 产品核心定位为**超低成本高速硬盘读缓存**，聚焦单机、**读多写少**、面向**文本/JSON** 的 String K/V 缓存；高吞吐写入与写密集负载不是目标，不提供 Cluster、Replication、Lua、Search、Pub/Sub 或复杂 Redis 数据结构。
- 生产存储必须使用 RocksDB（通过 `rocksdb` crate 直接集成，启用 LZ4、leveled compaction、blob files、blob GC 与 TTL compaction filter）。面向文本场景必须保留 LZ4，不要通过关闭压缩换性能，也不要引入破坏 Read-Your-Writes 语义的异步写队列。
- 生产存储去云厂商硬绑定（历史 `disk-type`/`disk-pl`/`disk-capacity-gib` 配置键平滑兼容忽略）；当前已完成阿里云 `cloud_essd / PL1` 完整实机压测（拒绝低性能 `PL0`），其他云盘或本地 NVMe 均按单盘吞吐的 20%~25% 配置前台写限速 `write-rate-mib`，后台 Compaction 限速必须 ≥ 2× 前台写限速以防 Write Stall。
- key 最大 512KiB，value 最大 5MiB，写入 TTL 最长 15 天。
- 优先保证低成本 2C4G / 4C8G 云服务器上的可部署性、可压测性和 100ms 内延迟目标。

## 核心架构不变式

- **多 DB 物理隔离**：支持 `databases`（默认 `16`，范围 `1..=256`），每个 DB 独立存储在 `<dir>/rocksdb/db<N>`（`db1+` 首次写入惰性初始化），所有 DB 共享单一 `BlockCache`（容量占用统计取 `max` 而非求和）、单一 `WriteBufferManager` 与统一磁盘水位线。
- **读写隔离与读优先**：`workers auto` 按宿主机/cgroup 有效 CPU 核数自动适配，读/写信号量独立（8:1 读优先，读并发 `max(workers, cpu) × 8` 上限 256）防止写限速排队阻塞读路径；轻量无存储命令（`PING`/`ECHO`/`AUTH`/`HELLO`/`SELECT`/`CLIENT`/`COMMAND`/`QUIT`）走异步快路径不进 `spawn_blocking`。
- **读优先内存与句柄分配**：RocksDB 内存预算占宿主机 35%（其中 70% 给 `BlockCache` 并 Pin L0 索引/布隆过滤器、20% 给共享 `WriteBuffer`），其余约 60% 留给 Linux OS Page Cache 缓 `>=16KiB` 的 Blob 文件；`per_db_max_open_files` 保持在 `512~2048` 避免大数据集冷读频繁开关文件。
- **离峰定时 Compaction**：`compaction-schedule` 默认本机时间每日 `02:30`，启用时必须将 RocksDB 原生 `periodic_compaction_seconds` 置为 `0` 避免白天高峰突发全量重写，设为 `off` 时回退 12h 周期兜底；`Store::close()` 须先发停机信号、取消后台任务并 join 线程后再获取写锁关闭 DB，防止停机死锁。
- **DMS / 只读运维与云原生监控兼容**：保持 `SCAN` / `TYPE` / `STRLEN` / `CONFIG GET`（只读）/ `INFO [section]` / `TIME` / `DBSIZE`、HTTP `/status` 与标准 Prometheus `/metrics`（含 GET/SET 无锁延迟直方图）兼容，且 `SCAN` 必须保持 `fill_cache(false)` 防止管理扫描污染热块缓存。

## 构建、测试与发布

构建服务端依赖 Rust 工具链（`cargo` / `rustc`）、C++ 编译器与 `libclang`（供 `librocksdb-sys` bindgen 使用）；`xrcbench` 已与 RocksDB 解耦，可独立编译：

```bash
cargo build --release --bin xrockscache
cargo build --release --bin xrcbench
# 仅构建压测工具（无需 RocksDB 与 libclang）
cargo build --release --no-default-features --bin xrcbench
RUSTFLAGS="-D warnings" cargo test
```

- Linux x86_64 发布包通过 `dev/package-release-wsl.sh` 构建（产物输出到 `dist/`，不入库）；`systemd` 部署脚本位于 `deploy/`；阿里云 2C4G 压测脚本位于 `benchmark/run-2c4g-u2a.sh`。

## 文档规则

- `AGENTS.md` 始终保持中文，不生成英文副本。
- 用户文档必须拆分为两份：中文主文件使用原文件名，例如 `README.md`；英文文件使用 `_EN.md` 结尾，例如 `README_EN.md`。
- 禁止在同一个用户文档中用 `## 中文` / `## English` 形式混写双语内容。
- 代码标识符、Rust crate/模块名、命令、配置键、日志字段、协议命令保持英文，不强行翻译。
- 修改中文用户文档时，必须同步修改对应 `_EN.md` 英文文档；新增中文用户文档时，也必须新增对应英文文档。
- 面向用户的 `README.md` / `README_EN.md` 只保留云主机实机压测与选型指南，不放无参考意义的本机压测、代码演进对比或实现细节流水账（工程原理留在源码注释中）。
- 禁止在仓库根目录残留或提交临时分析/诊断报告类 Markdown 文件。

## Rust 语言开发规则

- 主 crate 名保持为 `xrockscache`，模块划分保持清晰：`src/main.rs` 负责启动与优雅停机编排，`src/config.rs` 负责配置解析，`src/resp.rs` 负责 RESP2 编解码与请求内存预算，`src/server/`（`mod.rs`、`commands.rs`）负责连接调度与 RESP 命令语义，`src/httpapi.rs` 负责只读 HTTP API，`src/store/`（`rocksdb_store.rs`、`tuning.rs`、`resources.rs`、`sysinfo.rs`、`write_limit.rs`、`types.rs`）负责 RocksDB 存储、限速、资源探测与自动调参，`src/logging.rs` 负责按天与按大小轮转日志，`src/bin/xrcbench.rs` 负责压测工具。
- 集成测试统一放在仓库根目录 `tests/` 下。
- 提交前应执行 `cargo fmt` 和 `RUSTFLAGS="-D warnings" cargo test`。
- 存储层升级优先通过 `src/store/` 抽象扩展，不要把 RocksDB 细节泄漏到 RESP 命令层或 HTTP 层。
- 服务端日志必须使用 `tracing` + `src/logging.rs`，不要用 `println!` 打业务运行日志；文件日志必须保持按天切换、16MiB 轮转和保留期清理语义。
- 错误信息要保持 Redis 兼容风格时，继续使用 `ERR ...` / `WRONGPASS ...` / `NOAUTH ...` 等英文协议文本。
- 修改命令协议、TTL 语义、大小限制、磁盘水位线、定时 Compaction 或 RocksDB 调参逻辑后，必须补充或更新 Rust 测试。
