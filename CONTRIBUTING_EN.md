# Contributing to XRocksCache

Chinese documentation is available in [CONTRIBUTING.md](CONTRIBUTING.md).

Thank you for your interest in contributing to XRocksCache! Please review these guidelines before opening an issue or pull request.

## Project Scope

XRocksCache is focused on being a **minimal, single-node, read-heavy, ultra-low-cost disk-backed read cache**. We enthusiastically welcome contributions in:
- Read-path performance, tail-latency stability, and memory/FD ergonomics
- Redis String compatibility commands and observability integrations (Prometheus, Grafana, Redis GUIs)
- Multi-cloud disk benchmarks (AWS EBS `gp3`, GCP `pd-ssd`, local NVMe) and ARM64 validation
- Bug fixes, test coverage improvements, and clearer documentation

Out of scope: distributed clustering, replication, Lua scripting, complex Redis data types, or asynchronous write-behind queues that violate Read-Your-Writes semantics.

## Local Development & Verification

Building the server requires the Rust toolchain (`rustc` / `cargo`), a C++ compiler, and `libclang` (Debian/Ubuntu: `sudo apt-get install -y clang libclang-dev g++ pkg-config`).

```bash
# Formatting check
cargo fmt --all -- --check

# Clippy lints (zero warnings)
cargo clippy --all-targets -- -D warnings

# Full test suite (zero warnings)
RUSTFLAGS="-D warnings" cargo test --all-targets

# Build standalone benchmark CLI (no RocksDB or libclang needed)
cargo build --release --no-default-features --bin xrcbench
```

## Documentation Rules

- User documentation is maintained as paired files: Chinese (`<name>.md`) and English (`<name>_EN.md`). Do not mix both languages inside a single file.
- Whenever you update a user doc, update its paired translation in the same pull request.
- See [docs/code-reading-guide_EN.md](docs/code-reading-guide_EN.md) for a walkthrough of the codebase.
