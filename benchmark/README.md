# XRocksCache 压测套件

英文文档见 [README_EN.md](README_EN.md)。

本目录用于验证 XRocksCache 在低成本 2C4G 与 4C8G 机器上的容量、QPS 与延迟边界。压测客户端 `xrcbench` 使用 Rust 独立实现（可通过 `cargo build --release --no-default-features --bin xrcbench` 无 RocksDB 依赖编译），支持 `-db <index>` 指定目标库。

## 工具

`qps` 与 `attempted_qps` 按实际测量耗时（含最后一个在途请求）计算，`elapsed_seconds` 记录该耗时。目标速率模式在窗口结束后停止补发积压请求，延迟仍从计划发送时刻计算；过载时实际吞吐会低于目标值。预加载只有收到批次成功响应后才计数，重连成功不代表写入成功。

- `xrcbench load`：按确定性 key 范围装载数据。
- `xrcbench run`：执行 GET/SET 压测，输出 QPS、p50/p95/p99/p999、错误数、miss 数和时间序列 JSON。
- `run_case.sh`：按一个数据集/value 大小运行矩阵。
- `run-2c4g-u2a.sh`：面向阿里云 `ecs.u2a-c1m2.large`（2C4G + 100GiB ESSD PL1）的一键三阶段压测脚本（热读基准 + 6GiB 穿透内存冷读打盘 + 64KiB/256KiB/1MiB 大 Value 阶梯），默认使用隔离库 `-db 15` 并自动生成 Markdown 报告。
- `collect_metrics.sh`：采集进程 RSS、CPU、I/O、磁盘容量和 `INFO ALL`。
- `summarize.py`：把单个 JSON 或目录汇总成 CSV。

## 构建压测工具

```bash
cd benchmark
bash ./build.sh
```

## 装载数据

```bash
./bin/xrcbench load \
  --addr 10.0.0.10:6666 \
  --dataset-size 10GiB \
  --value-size 1KiB \
  --clients 8 \
  --pipeline 64 \
  --output results/10g_1k/load.json
```

`dataset-size` 表示逻辑 value 总量，不包含 key、metadata、WAL、SST 索引、Bloom filter 和写放大。容量结论必须同时记录实际落盘大小。

## 闭环压测

闭环模式用于观察固定客户端数量下服务端能跑到哪里：

```bash
./bin/xrcbench run \
  --addr 10.0.0.10:6666 \
  --dataset-size 10GiB \
  --value-size 1KiB \
  --clients 16 \
  --read-ratio 95 \
  --distribution zipfian \
  --warmup 30s \
  --duration 5m \
  --output results/10g_1k/r95_zipfian_closed.json
```

## 开放环压测

开放环模式用于 SLA 验收。延迟从计划发送时间开始计算，因此包含客户端排队，不隐藏 coordinated omission：

```bash
./bin/xrcbench run \
  --addr 10.0.0.10:6666 \
  --dataset-size 10GiB \
  --value-size 1KiB \
  --clients 16 \
  --read-ratio 95 \
  --distribution zipfian \
  --target-qps 10000 \
  --warmup 30s \
  --duration 10m \
  --output results/10g_1k/r95_zipfian_10000qps.json
```

主验收门槛：2C4G 与 4C8G 均需要在 95% GET / 5% SET、Zipfian、1KiB 随机 value、开放环 10,000 QPS 下，GET/SET p99 均不超过 100ms，且无错误、无非预期 miss、无 OOM、无持续 write stall。

## 采集服务端指标

```bash
XRC_HOST=127.0.0.1 XRC_PORT=6666 \
  bash ./collect_metrics.sh "$(pidof xrockscache)" results/10g_1k/server /data/xrockscache
```

启用认证时通过环境变量设置 `XRC_PASSWORD`。不要把密码写入压测结果文件。

## 阿里云 2C4G (`ecs.u2a-c1m2.large` + 100GiB ESSD PL1) 一键压测

```bash
# 快速冒烟（约 2~3 分钟，1GiB 冷读 + 10s 时长，使用隔离库 db15）
QUICK=1 XRC_PASSWORD='你的密码' sudo -E bash benchmark/run-2c4g-u2a.sh

# 完整验收压测（约 12~15 分钟，含 6GiB 穿透 4GiB 内存冷读与大 Value 阶梯）
XRC_PASSWORD='你的密码' sudo -E bash benchmark/run-2c4g-u2a.sh
```

压测报告保存在 `/tmp/xrcbench-2c4g-u2a-<时间戳>/SUMMARY.md`。压测完成后若需释放 `db15` 空间（不影响 `db0`）：

```bash
sudo systemctl stop xrockscache && sudo rm -rf /data/xrockscache/rocksdb/db15 && sudo systemctl start xrockscache
```
