# Baseline write rate and Alibaba Cloud ESSD IOPS sizing

Chinese documentation: [write-rate.md](write-rate.md).

## Alibaba Cloud ESSD IOPS specs and recommended parameters

The production baseline is Alibaba Cloud `cloud_essd / PL1`; the server defaults to `write-rate-mib 35` MiB/s (valid range 1–1024), and `PL0` is outside the supported scope. All connections share one database write budget without accumulating idle burst credits.

Official Alibaba Cloud ESSD single-disk performance formulas:
- **PL1 (from 20 GiB)**: `IOPS = min(1800 + 50 × capacity_GiB, 50000)`, `Throughput = min(120 + 0.5 × capacity_GiB, 350) MB/s`
- **PL2 (from 461 GiB, reference)**: `IOPS = min(1800 + 50 × capacity_GiB, 100000)`, `Throughput = min(120 + 0.5 × capacity_GiB, 750) MB/s`
- **PL3 (from 1,261 GiB, reference)**: `IOPS = min(1800 + 50 × capacity_GiB, 1000000)`, `Throughput = min(120 + 0.5 × capacity_GiB, 4000) MB/s`
- **PL0 (unsupported)**: `IOPS = min(1800 + 12 × capacity_GiB, 10000)`, `Throughput = min(100 + 0.25 × capacity_GiB, 180) MB/s`

Because XRocksCache is a **read-first disk cache** and RocksDB incurs WAL + flush + compaction / Blob GC write amplification (~2–3×), set foreground `write-rate-mib` to roughly **20%–25%** of single-disk throughput so >70% of IOPS and bandwidth stays available for cold reads and background compaction:

| `disk-capacity-gib` | PL1 IOPS | PL1 throughput | Recommended `write-rate-mib` | Recommended `workers` | Notes |
| :---: | :---: | :---: | :---: | :---: | :--- |
| **100** (default) | 6,800 | 170 MB/s | **35** | 2 (2C4G) / 4 (4C8G) | Initial validation baseline, not a final SLA |
| **200** | 11,800 | 220 MB/s | **45 – 50** | 4 | >10k IOPS; noticeably steadier cold-read latency |
| **300** | 16,800 | 270 MB/s | **60** | 4 – 8 | Suited for higher cold-read ratios or 64KiB–256KiB values |
| **500** | 26,800 | 350 MB/s (cap) | **70 – 80** | 8 | Hits PL1 throughput cap (350 MB/s from 460 GiB) |
| **1000** | 50,000 (cap) | 350 MB/s (cap) | **80 – 100** | 8 – 16 | Hits PL1 IOPS cap (50,000 from 964 GiB) and throughput cap |

> Sizing note: Effective performance is bounded by `min(disk spec cap, ECS instance storage IOPS/bandwidth cap)`. Size `write-rate-mib` against whichever limit is lower.

## Accounting and rate-limiting semantics

- Parameter validation (empty keys, size limits, TTL bounds, `KEEPTTL` conflicts) runs before reserving write budget; invalid requests never consume budget or sleep.
- `SET` accounts for `key + value + 20B header`; `MSET` reserves the full batch; `INCR`/`DECR`/`INCRBY`/`DECRBY` reserve `key + 20B integer text + 20B header`.
- `EXPIRE`/`PEXPIRE` inspect the current value size and charge the actual record bytes (without holding the key stripe lock while waiting); missing keys consume zero write budget.
- `DEL` and immediate expiration (`EXPIRE <= 0`) bypass both write rate limiting and disk reject watermarks to preserve a recovery path.
- Unsuccessful conditional writes (`SET NX` on existing key, `SET XX` on missing key) are evaluated after rate limiting and may still consume reservations.

Waiting occurs before key locking and is bounded to one second. Excess requests receive `ERR write rate limit exceeded`. Clients should use bounded backoff and must not blindly retry non-idempotent commands after ambiguous network timeouts. RocksDB backpressure and disk protection remain enabled. The limiter does not guarantee total request latency below 100ms.

On successful or failed exit, the capacity script stops the server, preserves logs, and deletes its temporary database. Use `bash dev/cleanup-capacity-wsl.sh` for the three explicitly named historical runs; active databases are rejected. Reports remain in `benchmark/results/`. Forced termination or a system crash may bypass exit cleanup and requires inspection.
