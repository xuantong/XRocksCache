# 更新日志 (Changelog)

英文文档见 [CHANGELOG_EN.md](CHANGELOG_EN.md)。

## [Unreleased]

### 新增
- **标准 Prometheus `/metrics` 端点与 Grafana 面板模板**：通过 HTTP 服务暴露 QPS、GET/SET 无锁延迟直方图、命中率、Block Cache 使用量、Blob 总量、L0 文件数、Pending Compaction 与磁盘水位线，配套 [deploy/grafana-dashboard.json](deploy/grafana-dashboard.json)。
- **更多 Redis String 兼容命令**：新增 `SETEX`、`PSETEX`、`SETNX`、`UNLINK`、`GETDEL`、`GETEX`。
- **每日离峰定时全量 Compaction**：新增 `compaction-schedule`（默认本机时间每日 `02:30`，设为 `off` 时回退 12 小时兜底），自动关闭白天随机时间全量重写。
- **自动化 CI/CD 与多架构镜像**：新增 GitHub Actions CI、多架构 Release 打包（`linux-amd64` / `linux-arm64`）、GHCR Docker 镜像发布流水线与 `docker-compose.yml`。

### 变更
- **去除云厂商硬绑定配置**：移除 `disk-type` / `disk-pl` / `disk-capacity-gib` 强校验（旧配置文件平滑兼容忽略），改为通用的按磁盘吞吐配置 `write-rate-mib`。
- **读多写少深度调优**：RocksDB 内存预算按 70% Block Cache（Pin L0 索引与布隆过滤器）+ 20% 共享 WriteBuffer 分配，单 DB `max_open_files` 放宽至 `512~2048`。
- 清理历史 Go 时代残留计划文档与脚本，刷新为 Rust 代码导览与 [ROADMAP.md](ROADMAP.md)。

## [0.3.0] - 2026-12

### 新增
- 全量 Rust 重写服务端 `xrockscache` 与零 RocksDB 依赖压测工具 `xrcbench`。
- 8:1 读写信号量隔离、CPU 自适应 `workers auto`、共享 `WriteBufferManager` 与 `2×` 后台 Compaction 限速保护。
- Redis 风格多 DB 物理隔离（`databases 1..=256`，`db1+` 惰性创建）。
- 阿里云 DMS 兼容命令（`SCAN`/`TYPE`/`STRLEN`/`CONFIG GET`/`INFO [section]`/`TIME`/`DBSIZE`）与 HTTP `/status` 状态接口。
- 完成阿里云 `ecs.u2a-c1m2.large`（2C4G + 100GiB ESSD PL1）完整穿透内存冷读与大 Value 实机压测。
