# 贡献指南

英文文档见 [CONTRIBUTING_EN.md](CONTRIBUTING_EN.md)。

感谢你对 XRocksCache 的关注与贡献！在提交 Issue 或 Pull Request 前，请先了解以下协作约定。

## 项目边界

XRocksCache 专注做**单机、极简、读多写少、超低成本的硬盘读缓存**。我们非常欢迎以下方向的贡献：
- 读路径性能优化、延迟稳定性与内存/句柄控制改进
- Redis String 兼容命令与客户端/监控生态（Prometheus、Grafana、DMS 等）完善
- 多云磁盘（AWS EBS `gp3`、GCP `pd-ssd`、本地 NVMe）及 ARM64 实机压测数据与部署脚本
- Bug 修复、测试覆盖率提升与文档清晰化

以下方向通常**不在**合并范围内：分布式集群、主从复制、Lua 脚本、复杂 Redis 数据结构、或破坏 Read-Your-Writes 一致性的异步写缓冲队列。

## 开发与测试环境

构建服务端需要 Rust 工具链（`rustc` / `cargo`）、C++ 编译器与 `libclang`（Debian/Ubuntu：`sudo apt-get install -y clang libclang-dev g++ pkg-config`）。

```bash
# 格式化检查
cargo fmt --all -- --check

# 静态检查（零警告）
cargo clippy --all-targets -- -D warnings

# 全量测试（零警告）
RUSTFLAGS="-D warnings" cargo test --all-targets

# 仅编译压测工具（无需 RocksDB 与 libclang）
cargo build --release --no-default-features --bin xrcbench
```

## 文档约定

- 用户文档拆分为中文主文件（如 `README.md`）和英文文件（如 `README_EN.md`），禁止在单文件内混写双语。
- 修改中文用户文档时，请同步更新对应 `_EN.md` 英文文档。
- 代码阅读导览见 [docs/code-reading-guide.md](docs/code-reading-guide.md)。
