#!/usr/bin/env bash
set -euo pipefail

# XRocksCache 2C4G (阿里云 ecs.u2a-c1m2.large + 100GiB ESSD PL1) 生产压测脚本
#
# 设计要点：
#   1. 默认使用独立的 -db 15，与业务数据 db0 物理隔离（/data/xrockscache/rocksdb/db15）。
#   2. 包含三类关键场景：
#      - Stage 1: 热读基准（1KiB x 200K keys ≈ 200MiB，命中 2C4G 内存）
#      - Stage 2: 穿透 4GiB 内存真实冷读（16KiB x 6GiB 随机数据，验证 ESSD PL1 6,800 IOPS / 170MB/s 极限）
#      - Stage 3: 大 Value 读缓存阶梯（64KiB / 256KiB / 1MiB，每档 256MiB 随机数据）
#   3. 自动采集 INFO、进程 RSS、磁盘占用并输出 Markdown 汇总报告。
#
# 用法示例：
#   # 完整压测（约 12~15 分钟，含 6GiB 穿透内存冷读）：
#   XRC_PASSWORD='你的密码' sudo -E bash benchmark/run-2c4g-u2a.sh
#
#   # 快速冒烟压测（约 2~3 分钟，1GiB 冷读 + 10s 时长）：
#   QUICK=1 XRC_PASSWORD='你的密码' sudo -E bash benchmark/run-2c4g-u2a.sh
#
#   # 压测完成后清理隔离库 db15（不影响 db0 业务数据）：
#   sudo systemctl stop xrockscache && sudo rm -rf /data/xrockscache/rocksdb/db15 && sudo systemctl start xrockscache

XRC_ADDR="${XRC_ADDR:-127.0.0.1:6666}"
XRC_PASSWORD="${XRC_PASSWORD:-}"
XRC_DB="${XRC_DB:-15}"
QUICK="${QUICK:-0}"
DROP_CACHES="${DROP_CACHES:-1}"

if [[ -n "${XRCBENCH:-}" ]]; then
  BENCH_BIN="${XRCBENCH}"
elif command -v xrcbench >/dev/null 2>&1; then
  BENCH_BIN="$(command -v xrcbench)"
elif [[ -x /usr/local/xrockscache/bin/xrcbench ]]; then
  BENCH_BIN="/usr/local/xrockscache/bin/xrcbench"
else
  echo "未找到 xrcbench，请设置 XRCBENCH=/path/to/xrcbench" >&2
  exit 1
fi

if [[ "${QUICK}" == "1" ]]; then
  RUN_DUR="10s"
  WARMUP_DUR="3s"
  REPORT_INT="5s"
  COLD_DATASET="1GiB"
  BIG_DATASET="64MiB"
else
  RUN_DUR="30s"
  WARMUP_DUR="5s"
  REPORT_INT="10s"
  COLD_DATASET="6GiB"
  BIG_DATASET="256MiB"
fi

TS="$(date +%Y%m%d-%H%M%S)"
OUT_DIR="${RESULT_DIR:-/tmp/xrcbench-2c4g-u2a-${TS}}"
mkdir -p "${OUT_DIR}"

PASS_ARGS=()
if [[ -n "${XRC_PASSWORD}" ]]; then
  PASS_ARGS=(-password "${XRC_PASSWORD}")
fi

capture_snapshot() {
  local tag="$1"
  {
    echo "=== SNAPSHOT: ${tag} ($(date -Iseconds)) ==="
    ps -C xrockscache -o pid,pcpu,pmem,rss,vsz,nlwp,etime,args --no-headers 2>/dev/null || true
    free -m || true
    df -h /data 2>/dev/null || df -h . || true
    du -sh "/data/xrockscache/rocksdb/db${XRC_DB}" 2>/dev/null || true
  } > "${OUT_DIR}/sys_${tag}.txt"

  if command -v python3 >/dev/null 2>&1; then
    XRC_ADDR="${XRC_ADDR}" XRC_PASSWORD="${XRC_PASSWORD}" python3 - <<'PY' > "${OUT_DIR}/info_${tag}.txt" 2>/dev/null || true
import os, socket

host, port = os.environ["XRC_ADDR"].rsplit(":", 1)
pw = os.environ.get("XRC_PASSWORD", "")

def encode(args):
    parts = [f"*{len(args)}\r\n".encode()]
    for a in args:
        b = a.encode()
        parts.append(f"${len(b)}\r\n".encode() + b + b"\r\n")
    return b"".join(parts)

with socket.create_connection((host, int(port)), timeout=5) as s:
    if pw:
        s.sendall(encode(["AUTH", pw]))
        s.recv(1024)
    s.sendall(encode(["INFO"]))
    chunks = []
    s.settimeout(1.0)
    try:
        while True:
            d = s.recv(65536)
            if not d:
                break
            chunks.append(d)
            if len(d) < 65536:
                break
    except socket.timeout:
        pass
    print(b"".join(chunks).decode("utf-8", errors="replace"))
PY
  fi
}

maybe_drop_page_cache() {
  if [[ "${DROP_CACHES}" == "1" && "$(id -u)" == "0" ]]; then
    echo "-> 清理 OS Page Cache（确保冷读真正打盘 ESSD PL1）..."
    sync
    echo 3 > /proc/sys/vm/drop_caches
  else
    echo "-> 跳过 drop_caches（需 root 且 DROP_CACHES=1）"
  fi
}

echo "============================================================"
echo "XRocksCache 2C4G (ecs.u2a-c1m2.large) 压测开始"
echo "  ADDR=${XRC_ADDR} | DB=${XRC_DB} | QUICK=${QUICK}"
echo "  COLD_DATASET=${COLD_DATASET} | RUN_DUR=${RUN_DUR} | OUT_DIR=${OUT_DIR}"
echo "============================================================"

# 记录宿主机硬件信息
{
  echo "Host: $(hostname)"
  echo "Kernel: $(uname -a)"
  echo "CPU: $(nproc) vCPU"
  free -h
  df -h /data 2>/dev/null || df -h .
} > "${OUT_DIR}/host.txt"
cat "${OUT_DIR}/host.txt"

capture_snapshot "00_initial"

# ------------------------------------------------------------------
# Stage 1: 热读基准（1KiB x 200,000 keys ≈ 200MiB，完全命中 2C4G 内存）
# ------------------------------------------------------------------
echo ""
echo "=== [Stage 1/3] 热读基准：1KiB x 200,000 keys (~200MiB) ==="
"${BENCH_BIN}" load \
  -addr "${XRC_ADDR}" "${PASS_ARGS[@]}" -db "${XRC_DB}" \
  -prefix "hot1k:" -keys 200000 -value-size 1KiB -value-pattern random \
  -value-pool 1024 -clients 8 -pipeline 64 -progress-interval 5s \
  -output "${OUT_DIR}/01_load_hot1k.json"

capture_snapshot "01_after_load_hot1k"

echo "-> Stage 1A: 1KiB 100% GET (Zipfian, clients=32, max)"
"${BENCH_BIN}" run \
  -addr "${XRC_ADDR}" "${PASS_ARGS[@]}" -db "${XRC_DB}" \
  -prefix "hot1k:" -keys 200000 -value-size 1KiB -value-pattern random \
  -value-pool 1024 -read-ratio 100 -distribution zipfian -clients 32 \
  -target-qps 0 -warmup "${WARMUP_DUR}" -duration "${RUN_DUR}" -report-interval "${REPORT_INT}" \
  -output "${OUT_DIR}/02_hot1k_r100_zipf_max.json"

for qps in 2000 5000 0; do
  label="qps${qps}"
  [[ "${qps}" == "0" ]] && label="max"
  echo "-> Stage 1B: 1KiB 95R/5W (Zipfian, clients=32, target=${label})"
  "${BENCH_BIN}" run \
    -addr "${XRC_ADDR}" "${PASS_ARGS[@]}" -db "${XRC_DB}" \
    -prefix "hot1k:" -keys 200000 -value-size 1KiB -value-pattern random \
    -value-pool 1024 -read-ratio 95 -distribution zipfian -clients 32 \
    -target-qps "${qps}" -warmup "${WARMUP_DUR}" -duration "${RUN_DUR}" -report-interval "${REPORT_INT}" \
    -output "${OUT_DIR}/03_hot1k_r95_zipf_${label}.json"
done

capture_snapshot "02_after_stage1"

# ------------------------------------------------------------------
# Stage 2: 穿透 4GiB 内存冷读压测（16KiB x 6GiB 随机数据，打盘 ESSD PL1）
# ------------------------------------------------------------------
echo ""
echo "=== [Stage 2/3] 穿透 4GiB 内存冷读压测：16KiB x ${COLD_DATASET} (BlobDB) ==="
echo "提示：受 write-rate-mib=35 保护，灌入 ${COLD_DATASET} 需数分钟，请耐心等待进度输出..."
"${BENCH_BIN}" load \
  -addr "${XRC_ADDR}" "${PASS_ARGS[@]}" -db "${XRC_DB}" \
  -prefix "cold16k:" -dataset-size "${COLD_DATASET}" -value-size 16KiB -value-pattern random \
  -value-pool 4096 -clients 8 -pipeline 16 -progress-interval 10s \
  -output "${OUT_DIR}/04_load_cold16k.json"

capture_snapshot "03_after_load_cold16k"
maybe_drop_page_cache

echo "-> Stage 2A: 16KiB ${COLD_DATASET} 100% GET (Uniform 全随机打盘, clients=32)"
"${BENCH_BIN}" run \
  -addr "${XRC_ADDR}" "${PASS_ARGS[@]}" -db "${XRC_DB}" \
  -prefix "cold16k:" -dataset-size "${COLD_DATASET}" -value-size 16KiB -value-pattern random \
  -value-pool 4096 -read-ratio 100 -distribution uniform -clients 32 \
  -target-qps 0 -warmup "${WARMUP_DUR}" -duration "${RUN_DUR}" -report-interval "${REPORT_INT}" \
  -output "${OUT_DIR}/05_cold16k_r100_uniform_max.json"

echo "-> Stage 2B: 16KiB ${COLD_DATASET} 95R/5W (Uniform 全随机打盘, clients=32, target=1000)"
"${BENCH_BIN}" run \
  -addr "${XRC_ADDR}" "${PASS_ARGS[@]}" -db "${XRC_DB}" \
  -prefix "cold16k:" -dataset-size "${COLD_DATASET}" -value-size 16KiB -value-pattern random \
  -value-pool 4096 -read-ratio 95 -distribution uniform -clients 32 \
  -target-qps 1000 -warmup "${WARMUP_DUR}" -duration "${RUN_DUR}" -report-interval "${REPORT_INT}" \
  -output "${OUT_DIR}/06_cold16k_r95_uniform_qps1000.json"

echo "-> Stage 2C: 16KiB ${COLD_DATASET} 95R/5W (Zipfian 热点分布, clients=32, max)"
"${BENCH_BIN}" run \
  -addr "${XRC_ADDR}" "${PASS_ARGS[@]}" -db "${XRC_DB}" \
  -prefix "cold16k:" -dataset-size "${COLD_DATASET}" -value-size 16KiB -value-pattern random \
  -value-pool 4096 -read-ratio 95 -distribution zipfian -clients 32 \
  -target-qps 0 -warmup "${WARMUP_DUR}" -duration "${RUN_DUR}" -report-interval "${REPORT_INT}" \
  -output "${OUT_DIR}/07_cold16k_r95_zipf_max.json"

capture_snapshot "04_after_stage2"

# ------------------------------------------------------------------
# Stage 3: 大 Value 读缓存阶梯（64KiB / 256KiB / 1MiB，每档 256MiB）
# ------------------------------------------------------------------
echo ""
echo "=== [Stage 3/3] 大 Value 读缓存阶梯 (64KiB / 256KiB / 1MiB, 每档 ${BIG_DATASET}) ==="
run_big_tier() {
  local idx="$1"
  local vsize="$2"
  local lcli="$3"
  local pipe="$4"
  local rcli="$5"
  local pool="$6"
  local prefix="big_${vsize}:"

  echo "-> Load ${vsize} x ${BIG_DATASET}..."
  "${BENCH_BIN}" load \
    -addr "${XRC_ADDR}" "${PASS_ARGS[@]}" -db "${XRC_DB}" \
    -prefix "${prefix}" -dataset-size "${BIG_DATASET}" -value-size "${vsize}" -value-pattern random \
    -value-pool "${pool}" -clients "${lcli}" -pipeline "${pipe}" -progress-interval 5s \
    -output "${OUT_DIR}/${idx}a_load_${vsize}.json"

  echo "-> Run ${vsize} 100% GET (Zipfian, clients=${rcli})..."
  "${BENCH_BIN}" run \
    -addr "${XRC_ADDR}" "${PASS_ARGS[@]}" -db "${XRC_DB}" \
    -prefix "${prefix}" -dataset-size "${BIG_DATASET}" -value-size "${vsize}" -value-pattern random \
    -value-pool "${pool}" -read-ratio 100 -distribution zipfian -clients "${rcli}" \
    -target-qps 0 -warmup "${WARMUP_DUR}" -duration "${RUN_DUR}" -report-interval "${REPORT_INT}" \
    -output "${OUT_DIR}/${idx}b_r100_${vsize}.json"

  echo "-> Run ${vsize} 95R/5W (Zipfian, clients=${rcli})..."
  "${BENCH_BIN}" run \
    -addr "${XRC_ADDR}" "${PASS_ARGS[@]}" -db "${XRC_DB}" \
    -prefix "${prefix}" -dataset-size "${BIG_DATASET}" -value-size "${vsize}" -value-pattern random \
    -value-pool "${pool}" -read-ratio 95 -distribution zipfian -clients "${rcli}" \
    -target-qps 0 -warmup "${WARMUP_DUR}" -duration "${RUN_DUR}" -report-interval "${REPORT_INT}" \
    -output "${OUT_DIR}/${idx}c_r95_${vsize}.json"
}

run_big_tier "08" "64KiB"  8 16 16 256
run_big_tier "09" "256KiB" 4  8 16 128
run_big_tier "10" "1MiB"   4  4  8  64

capture_snapshot "05_final"

# ------------------------------------------------------------------
# 生成 Markdown 汇总报告
# ------------------------------------------------------------------
if command -v python3 >/dev/null 2>&1; then
  OUT_DIR="${OUT_DIR}" python3 - <<'PY' | tee "${OUT_DIR}/SUMMARY.md"
import glob, json, os

out_dir = os.environ["OUT_DIR"]
files = sorted(glob.glob(os.path.join(out_dir, "*.json")))

print("# XRocksCache 2C4G (ecs.u2a-c1m2.large + 100GiB ESSD PL1) 压测汇总\n")
print("| 用例 | 模式 | Value | Keys | 读比 / 分布 | 目标 QPS | 实测 QPS | 吞吐 (MiB/s) | GET P50 | GET P99 | SET P99 | 错误 |")
print("| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |")

for fp in files:
    name = os.path.basename(fp).replace(".json", "")
    with open(fp, "r", encoding="utf-8") as f:
        d = json.load(f)
    cfg = d["config"]
    mode = d["mode"]
    vb = cfg["value_bytes"]
    vlabel = f"{vb // 1048576}MiB" if vb >= 1048576 else f"{vb // 1024}KiB"
    qps = d.get("qps", 0.0)
    mib_s = qps * vb / (1024 * 1024)
    errs = d.get("errors", 0)
    if mode == "load":
        print(f"| `{name}` | load | {vlabel} | {cfg['keys']} | 100% SET | - | **{qps:,.1f}** | {mib_s:.1f} | - | - | - | {errs} |")
    else:
        rr = int(round(cfg.get("read_ratio", 0)))
        dist = cfg.get("distribution", "")
        tq = cfg.get("target_qps", 0)
        tq_s = "max" if not tq else f"{int(tq):,}"
        g = d.get("get", {})
        s = d.get("set", {})
        sp99 = f"{s.get('p99_ms', 0):.2f} ms" if s.get("count", 0) > 0 else "-"
        print(
            f"| `{name}` | run | {vlabel} | {cfg['keys']} | {rr}%R / {dist} | {tq_s} | "
            f"**{qps:,.1f}** | {mib_s:.1f} | {g.get('p50_ms', 0):.2f} ms | {g.get('p99_ms', 0):.2f} ms | {sp99} | {errs} |"
        )

print("\n## 最终服务状态（INFO 关键字段）\n")
info_path = os.path.join(out_dir, "info_05_final.txt")
if os.path.exists(info_path):
    keep = (
        "used_memory_human:", "maxmemory_human:", "keyspace_hits:", "keyspace_misses:",
        "get_hit_ratio:", "disk_watermark_level:", "disk_usage_bytes:", "disk_free_bytes:",
        "rocksdb_l0_files:", "rocksdb_pending_compaction_bytes:", "rocksdb_background_errors:",
        "db0:", "db15:"
    )
    print("```text")
    with open(info_path, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if any(line.startswith(k) for k in keep):
                print(line)
    print("```")
PY
fi

echo ""
echo "============================================================"
echo "压测完成！完整结果与汇总报告保存在：${OUT_DIR}"
echo "汇总文件：${OUT_DIR}/SUMMARY.md"
echo ""
echo "如需清理压测数据（仅删除隔离库 db${XRC_DB}，不影响 db0）："
echo "  sudo systemctl stop xrockscache && sudo rm -rf /data/xrockscache/rocksdb/db${XRC_DB} && sudo systemctl start xrockscache"
echo "============================================================"
