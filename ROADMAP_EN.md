# XRocksCache Roadmap

Chinese documentation is available in [ROADMAP.md](ROADMAP.md).

XRocksCache stays laser-focused on being a **minimal, single-node, read-heavy, ultra-low-cost disk-backed read cache** rather than growing into a sprawling distributed database.

## Shipped (v0.3.x)

- [x] Pure Rust server (`xrockscache`) and standalone zero-RocksDB benchmark tool (`xrcbench`)
- [x] RocksDB production engine (LZ4, Leveled Compaction, BlobDB `>= 16KiB`, Blob GC, TTL Compaction Filter)
- [x] 8:1 read/write semaphore isolation, CPU-adaptive concurrency (`workers auto`), and shared `WriteBufferManager`
- [x] Physically isolated Redis-style multi-DB (`databases 1..=256`, lazy-opened `db1+`)
- [x] Configurable daily off-peak full compaction (`compaction-schedule`, default `02:30` local time)
- [x] Optional read-only HTTP API (`/get`, `/mget`, `/exists`, `/ttl`, `/status`, `/health`) plus Prometheus `/metrics` and Grafana dashboard template
- [x] Broad Redis String compatibility (`SETEX`, `PSETEX`, `SETNX`, `UNLINK`, `GETDEL`, `GETEX`) and DMS read-only compatibility
- [x] Cloud-agnostic configuration supporting any cloud block storage or local NVMe SSD (live-benchmarked on Alibaba Cloud 2C4G + 100GiB ESSD PL1)

## Planned (v0.4 – v1.0)

- [ ] **Multi-cloud & ARM64 live benchmarks**: Add live benchmark baselines on AWS EBS `gp3`, GCP `pd-ssd`, local NVMe, and ARM64 instances (Graviton / Yitian)
- [ ] **RESP pipelining read-path batching**: Further reduce round-trip overhead in cross-AZ high-RTT deployments
- [ ] **Operational ergonomics**: Opt-in `FLUSHDB` (disabled by default) and lightweight `SLOWLOG` diagnostics
- [ ] **Cloud-native deployment templates**: Official Helm Chart and Kubernetes StatefulSet manifests
- [ ] **v1.0 GA release**: Long-term stability guarantees for configuration, protocol, and on-disk record format

## Explicit Non-Goals

To keep XRocksCache tiny, predictable, and zero-tuning:
- Distributed clustering / sharding or built-in replication
- Lua scripting, transactions (`MULTI`/`EXEC`), Pub/Sub, or full-text search
- Complex Redis data types (Hash, List, Set, Sorted Set, Stream)
- Asynchronous write-behind queues that break Read-Your-Writes semantics
