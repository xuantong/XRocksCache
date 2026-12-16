# XRocksCache 智能体协作指南

本仓库已全量切换为 Rust 实现。切换前的 C++ 精简版保存在本地 Git tag `release_tag_cpp_baseline_20260907`，Go 版本保存在 Git tag `go_tag`。

## 项目边界

- 服务端二进制目标固定为 `xrockscache`，压测工具二进制为 `xrcbench`。
- 默认配置文件为 `xrockscache.conf`，4C8G 基线配置为 `xrockscache-4c8g.conf`。
- 项目聚焦单机 String K/V 缓存，不提供 Cluster、Replication、Lua、Search、Pub/Sub 或复杂 Redis 数据结构。
- 生产存储必须使用 RocksDB（通过 `rocksdb` crate 直接集成，启用 LZ4、leveled compaction、blob files、blob GC 与 TTL compaction filter）。
- key 最大 512KiB，value 最大 5MiB，写入 TTL 最长 15 天。
- 优先保证低成本 2C4G / 4C8G 云服务器上的可部署性、可压测性和 100ms 内延迟目标。

## 构建与测试

构建依赖 Rust 工具链（`cargo` / `rustc`）及 `libclang`（供 `librocksdb-sys` bindgen 使用）与 C++ 编译器：

```bash
cargo build --release --bin xrockscache
cargo build --release --bin xrcbench
cargo test
```

## 文档规则

- `AGENTS.md` 始终保持中文，不生成英文副本。
- 用户文档必须拆分为两份：中文主文件使用原文件名，例如 `README.md`；英文文件使用 `_EN.md` 结尾，例如 `README_EN.md`。
- 禁止在同一个用户文档中用 `## 中文` / `## English` 形式混写双语内容。
- 代码标识符、Rust crate/模块名、命令、配置键、日志字段、协议命令保持英文，不强行翻译。
- 修改中文用户文档时，必须同步修改对应 `_EN.md` 英文文档；新增中文用户文档时，也必须新增对应英文文档。

## Rust 语言开发规则

- 主 crate 名保持为 `xrockscache`，模块划分保持清晰：`src/main.rs` 负责启动与优雅停机编排，`src/config.rs` 负责配置解析，`src/resp.rs` 负责 RESP2 编解码与请求内存预算，`src/server/` 负责 RESP 命令语义，`src/httpapi.rs` 负责只读 HTTP API，`src/store/` 负责 RocksDB 存储与自动调参，`src/logging.rs` 负责按天与按大小轮转日志，`src/bin/xrcbench.rs` 负责压测工具。
- 集成测试统一放在仓库根目录 `tests/` 下。
- 提交前应执行 `cargo fmt` 和 `cargo test`。
- 存储层升级优先通过 `src/store/` 抽象扩展，不要把 RocksDB 细节泄漏到 RESP 命令层或 HTTP 层。
- 服务端日志必须使用 `tracing` + `src/logging.rs`，不要用 `println!` 打业务运行日志；文件日志必须保持按天切换、16MiB 轮转和保留期清理语义。
- 错误信息要保持 Redis 兼容风格时，继续使用 `ERR ...` / `WRONGPASS ...` / `NOAUTH ...` 等英文协议文本。
- 修改命令协议、TTL 语义、大小限制、磁盘水位线或 RocksDB 调参逻辑后，必须补充或更新 Rust 测试。
