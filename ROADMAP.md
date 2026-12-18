# XRocksCache 演进路线图 (Roadmap)

英文文档见 [ROADMAP_EN.md](ROADMAP_EN.md)。

XRocksCache 坚持 **“单机、极简、读多写少、超低成本硬盘读缓存”** 的核心定位，不向全功能分布式数据库膨胀。

## 已完成（v0.3.x）

- [x] 纯 Rust 实现服务端 `xrockscache` 与零 RocksDB 依赖压测工具 `xrcbench`
- [x] RocksDB 生产引擎集成（LZ4、Leveled Compaction、BlobDB `>= 16KiB`、Blob GC、TTL Compaction Filter）
- [x] 8:1 读写信号量隔离、CPU 自适应并发（`workers auto`）与共享 `WriteBufferManager`
- [x] Redis 风格多 DB 物理隔离（`databases 1..=256`，`db1+` 惰性打开）
- [x] 每日离峰定时全量 Compaction（`compaction-schedule`，默认 `02:30`）
- [x] 可选只读 HTTP API（`/get`、`/mget`、`/exists`、`/ttl`、`/status`、`/health`）与 Prometheus `/metrics` + Grafana 面板模板
- [x] 常用 Redis String 兼容命令（含 `SETEX`/`PSETEX`/`SETNX`/`UNLINK`/`GETDEL`/`GETEX`）与阿里云 DMS 只读兼容
- [x] 去除云厂商硬绑定配置，支持任意云盘与本地 NVMe SSD（已完成阿里云 2C4G + 100GiB ESSD PL1 完整实机压测）

## 计划中（v0.4 – v1.0）

- [ ] **多云与 ARM64 实机基准矩阵**：补充 AWS EBS `gp3`、GCP `pd-ssd`、本地 NVMe 以及 ARM64（倚天 / AWS Graviton）实机压测报告
- [ ] **RESP Pipelining 读路径批量优化**：降低高 RTT 跨可用区场景下的批量读延迟
- [ ] **安全运维增强**：可选开关的 `FLUSHDB`（默认关闭）、更细粒度的连接级限流与慢查询日志（`SLOWLOG`）
- [ ] **一键云原生部署**：提供 Helm Chart 与标准 Kubernetes StatefulSet 模板
- [ ] **v1.0 稳定版发布**：冻结配置、协议与磁盘编码兼容性承诺

## 明确不做（Non-Goals）

为保持极简、稳定与低资源开销，以下能力不在规划范围内：
- 分布式集群（Cluster / Sharding）与主从复制（Replication）
- Lua 脚本、事务（MULTI/EXEC）、Pub/Sub、全文检索
- 复杂 Redis 数据结构（Hash / List / Set / ZSet / Stream）
- 以牺牲 Read-Your-Writes 一致性为代价的异步写缓冲队列
