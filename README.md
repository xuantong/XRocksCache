# XRocksCache

XRocksCache 是一个轻量级、单机、Redis RESP 兼容的 String K/V 缓存服务（Rust 实现）。当前生产上线基线为阿里云 `cloud_essd / PL1`，优先验证 4C8G、100GiB 数据盘；PL0 不在上线支持范围内。

当前生产存储路径使用 RocksDB。XRocksCache 不自研 segment、SST 或 blob 文件格式，而是把 WAL、memtable、SST、blob files、compaction 和 blob GC 交给 RocksDB。

英文文档见 [README_EN.md](README_EN.md)。

## 当前能力

- 服务端二进制：`xrockscache`（压测工具：`xrcbench`）
- 协议：Redis RESP2 常用命令 + 可选只读 HTTP API（`/get`、`/mget`、`/exists`、`/ttl`、`/health`，详见 [HTTP 只读接口文档](docs/http-api.md)）
- 命令：`GET`、`MGET`、`SET`、`MSET`、`DEL`、`EXISTS`、`EXPIRE`、`PEXPIRE`、`TTL`、`PTTL`、`INCR`、`DECR`、`INCRBY`、`DECRBY`、`PING`、`ECHO`、`AUTH`、`HELLO`、`QUIT`、`SELECT`、`INFO`、`DBSIZE`、`CLIENT`、`COMMAND`
- 生产存储：RocksDB，启用 LZ4、leveled compaction、blob files、blob GC、TTL compaction filter
- 约束：key <= 512KiB，value <= 5MiB，写入 TTL <= 15 天
- 过期语义：读路径保证过期 key 不可见；RocksDB compaction filter 负责延迟物理清理
- 配置策略：主配置只保留业务参数，RocksDB 细节由程序根据 CPU、内存和数据盘剩余空间自动计算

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
```

## 历史基线

- C++ 精简版保存在本地 Git tag `release_tag_cpp_baseline_20260907`
- Go 版本保存在 `master` 分支
