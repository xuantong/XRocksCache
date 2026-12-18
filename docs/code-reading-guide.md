# XRocksCache Rust 代码阅读指南

英文文档见 [code-reading-guide_EN.md](code-reading-guide_EN.md)。

XRocksCache 使用 Rust 实现，围绕单机、读多写少、大容量磁盘缓存构建。建议按以下顺序阅读核心源码：

1. [src/main.rs](../src/main.rs)：进程入口、CLI 参数解析、日志初始化、RocksDB 自动调参调用、RESP 与 HTTP 服务并行启动以及优雅停机编排。
2. [src/config.rs](../src/config.rs)：解析 `xrockscache.conf` 业务配置（含 `workers auto`、`write-rate-mib`、`compaction-schedule`、`databases` 等），自动兼容忽略历史废弃配置键。
3. [src/resp.rs](../src/resp.rs)：RESP2 同步/异步协议编解码、有界读行（防止未鉴权 OOM）以及单请求与全局内存预算控制。
4. [src/server/mod.rs](../src/server/mod.rs)：TCP 连接管理、8:1 读写信号量隔离（`read_sem` / `write_sem`）、轻量无存储命令异步快路径、连接级任务回收与 `maxclients` 限制。
5. [src/server/commands.rs](../src/server/commands.rs)：Redis RESP2 命令分发与语义实现（含 `GET`/`MGET`/`GETDEL`/`GETEX`/`SET`/`SETEX`/`PSETEX`/`SETNX`/`MSET`/`DEL`/`UNLINK`/`EXISTS`/`EXPIRE`/`TTL`/`SCAN`/`INFO`/`CONFIG GET` 等）。
6. [src/httpapi.rs](../src/httpapi.rs)：基于 `axum` 的可选只读 HTTP API（`/get`、`/mget`、`/exists`、`/ttl`、`/status`、`/metrics` Prometheus 端点与 `/health`），含并发限流、超时中间件与常量时间 API Key 鉴权。
7. [src/store/tuning.rs](../src/store/tuning.rs) 与 [src/store/resources.rs](../src/store/resources.rs) / [src/store/sysinfo.rs](../src/store/sysinfo.rs)：探测宿主机与 cgroup v1/v2 有效 CPU、内存和磁盘空间，按读优先策略自动推导 Block Cache（70%）、WriteBuffer（20%）、SST/Blob 大小、后台并发及磁盘三级水位线。
8. [src/store/rocksdb_store.rs](../src/store/rocksdb_store.rs)：RocksDB 多 DB 物理隔离存储实现（`<dir>/rocksdb/db<N>`、`db1+` 惰性打开）、共享 `BlockCache` 与 `WriteBufferManager`、BlobDB（`>= 16KiB`）、TTL Compaction Filter、每日定时离峰 Compaction 线程、磁盘水位采样线程与无锁延迟直方图指标。
9. [src/store/write_limit.rs](../src/store/write_limit.rs)：共享前台写入速率限制器（`write-rate-mib`），确保突发写入平滑排队而不冲垮读路径。
10. [src/logging.rs](../src/logging.rs)：基于 `tracing` 的结构化日志（`text` / `json`）、按天切换、16MiB 大小轮转与按保留天数自动清理。
11. [src/bin/xrcbench.rs](../src/bin/xrcbench.rs)：与 RocksDB 解耦的纯 RESP 压测工具，支持 Zipfian/Uniform 分布、多 DB 与定时限速压测。
12. `tests/`：集成测试目录，覆盖配置解析、日志轮转、RESP 边界、存储语义、多 DB 隔离、HTTP/Prometheus 与 DMS 兼容命令。

## 存储与过期语义

- 每个值编码为固定 20 字节头部（Magic `XRC1` + Version + `expires_at_ms`）加原始字节载荷。
- **读取即时过期**：读路径在解码头部时比对当前时间戳，过期 Key 立即不可见。
- **延迟物理回收**：通过 RocksDB TTL Compaction Filter 在 Compaction 期间物理丢弃过期记录，配合每日 `compaction-schedule`（默认 `02:30`）在低峰期统一回收空间。
- **双层缓存协同**：RocksDB `BlockCache`（Pin L0 索引与 Bloom Filter）服务 `<16KiB` SST 热块与索引；宿主机约 60% 内存留给 Linux OS Page Cache 缓存 `>=16KiB` 的 Blob 文件。
