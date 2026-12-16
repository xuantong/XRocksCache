# XRocksCache

XRocksCache is a lightweight, single-node, Redis RESP-compatible String K/V cache service implemented in Rust. The current production baseline is Alibaba Cloud `cloud_essd / PL1`, with 4C8G and a 100GiB data disk as the first validation target. PL0 is outside the supported production scope.

The production storage path uses RocksDB. XRocksCache delegates WAL, memtables, SST files, blob files, compaction, and blob GC to RocksDB instead of implementing its own segment, SST, or blob file format.

Chinese documentation is available in [README.md](README.md).

## Current features

- Server binary: `xrockscache` (benchmark tool: `xrcbench`)
- Protocol: common Redis RESP2 commands + optional read-only HTTP API (`/get`, `/mget`, `/exists`, `/ttl`, `/health`; see [HTTP API guide](docs/http-api_EN.md))
- Commands: `GET`, `MGET`, `SET`, `MSET`, `DEL`, `EXISTS`, `EXPIRE`, `PEXPIRE`, `TTL`, `PTTL`, `INCR`, `DECR`, `INCRBY`, `DECRBY`, `PING`, `ECHO`, `AUTH`, `HELLO`, `QUIT`, `SELECT`, `INFO`, `DBSIZE`, `CLIENT`, `COMMAND`
- Production storage: RocksDB with LZ4, leveled compaction, blob files, blob GC, and a TTL compaction filter
- Limits: key <= 512KiB, value <= 5MiB, write TTL <= 15 days
- Expiration semantics: the read path guarantees expired keys are invisible; the RocksDB compaction filter performs delayed physical cleanup
- Configuration strategy: the main config keeps business-facing settings, while RocksDB internals are derived automatically from CPU, memory, and data-disk free space

## Build

See [deployment boundaries and release acceptance](docs/production-readiness_EN.md) for resource limits, upgrade notes, and pending environment validation. Passing tests does not establish the 100G / 10k QPS / 100ms targets.

Requires the Rust toolchain (`rustc` / `cargo`), a C++ compiler, and `libclang` (e.g. `apt-get install clang libclang-dev g++` on Debian/Ubuntu):

```bash
cargo build --release --bin xrockscache
cargo build --release --bin xrcbench
# Build benchmark tool standalone (without RocksDB or libclang)
cargo build --release --no-default-features --bin xrcbench
cargo test
```

## Run

```bash
./target/release/xrockscache -c xrockscache.conf
```

## Connect

```bash
redis-cli -p 6666 PING
redis-cli -p 6666 SET hello world EX 60
redis-cli -p 6666 GET hello
```

## Historical baselines

- The minimal C++ version is preserved in the local Git tag `release_tag_cpp_baseline_20260907`
- The Go version is preserved on the `master` branch
