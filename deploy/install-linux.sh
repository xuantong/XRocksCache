#!/usr/bin/env bash
set -euo pipefail

# XRocksCache Linux (Ubuntu 24.04 x86_64) 安装 / 升级脚本
# 默认将程序安装到 /usr/local/xrockscache，配置放到 /etc/xrockscache，
# 数据与日志放到 /data/xrockscache（请先将 100GiB ESSD 数据盘挂载至 /data）。
#
# 可通过环境变量覆盖默认目录：
#   XRC_DATA_DIR=/data/xrockscache sudo -E bash install/install-linux.sh

PREFIX="${XRC_INSTALL_PREFIX:-/usr/local/xrockscache}"
CONFIG_DIR="${XRC_CONFIG_DIR:-/etc/xrockscache}"
DATA_DIR="${XRC_DATA_DIR:-/data/xrockscache}"
LOG_DIR="${XRC_LOG_DIR:-${DATA_DIR}/logs}"
SERVICE_FILE="/etc/systemd/system/xrockscache.service"
PACKAGE_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"

if [[ "$(id -u)" != "0" ]]; then
  echo "请使用 root 或 sudo 执行安装脚本" >&2
  exit 1
fi

if [[ ! -x "${PACKAGE_DIR}/bin/xrockscache" ]]; then
  echo "未找到可执行文件：${PACKAGE_DIR}/bin/xrockscache" >&2
  exit 1
fi

echo "==> 校验二进制可执行性与版本"
"${PACKAGE_DIR}/bin/xrockscache" -version

# 检查数据盘挂载提醒（仅提醒，不阻断）
DATA_PARENT="$(dirname -- "${DATA_DIR}")"
if command -v mountpoint >/dev/null 2>&1; then
  if ! mountpoint -q "${DATA_DIR}" && ! mountpoint -q "${DATA_PARENT}"; then
    echo "警告：检测到 ${DATA_DIR}（及 ${DATA_PARENT}）当前似乎不是独立挂载的数据盘！"
    echo "      生产环境请务必先将 ESSD PL1 数据盘挂载至 /data，避免写入系统盘。"
  fi
fi

echo "==> 创建系统运行用户 xrockscache"
if ! id xrockscache >/dev/null 2>&1; then
  useradd --system --no-create-home --home-dir "${DATA_DIR}" --shell /usr/sbin/nologin xrockscache
fi

echo "==> 安装二进制文件至 ${PREFIX}/bin"
install -d -m 0755 "${PREFIX}/bin" "${CONFIG_DIR}" "${DATA_DIR}" "${LOG_DIR}"
install -m 0755 "${PACKAGE_DIR}/bin/xrockscache" "${PREFIX}/bin/xrockscache.new"
mv -f "${PREFIX}/bin/xrockscache.new" "${PREFIX}/bin/xrockscache"

if [[ -x "${PACKAGE_DIR}/bin/xrcbench" ]]; then
  install -m 0755 "${PACKAGE_DIR}/bin/xrcbench" "${PREFIX}/bin/xrcbench.new"
  mv -f "${PREFIX}/bin/xrcbench.new" "${PREFIX}/bin/xrcbench"
  ln -sf "${PREFIX}/bin/xrcbench" /usr/local/bin/xrcbench
fi

echo "==> 配置 ${CONFIG_DIR}"
if [[ ! -f "${CONFIG_DIR}/xrockscache.conf" ]]; then
  install -m 0640 -o root -g xrockscache "${PACKAGE_DIR}/conf/xrockscache.conf" "${CONFIG_DIR}/xrockscache.conf"
  # 首次安装时自动把数据目录、日志目录切换到数据盘，并默认开启内网 HTTP 只读状态接口
  sed -i \
    -e "s|^dir .*|dir ${DATA_DIR}|" \
    -e "s|^log-dir .*|log-dir ${LOG_DIR}|" \
    -e "s|^bind .*|bind 0.0.0.0|" \
    -e "s|^http-enabled .*|http-enabled yes|" \
    -e "s|^http-bind .*|http-bind 0.0.0.0|" \
    "${CONFIG_DIR}/xrockscache.conf"
  echo "已生成默认生产配置：${CONFIG_DIR}/xrockscache.conf"
else
  echo "检测到已有配置文件 ${CONFIG_DIR}/xrockscache.conf，保留原配置不覆盖。"
fi

install -m 0644 "${PACKAGE_DIR}/conf/xrockscache-4c8g.conf" "${CONFIG_DIR}/xrockscache-4c8g.conf"

if [[ ! -f "${CONFIG_DIR}/xrockscache.env" && -f "${PACKAGE_DIR}/install/xrockscache.env.example" ]]; then
  install -m 0640 -o root -g xrockscache "${PACKAGE_DIR}/install/xrockscache.env.example" "${CONFIG_DIR}/xrockscache.env"
fi

chown -R xrockscache:xrockscache "${DATA_DIR}" "${LOG_DIR}"
chmod 0750 "${DATA_DIR}" "${LOG_DIR}"

echo "==> 安装 systemd 服务单元 ${SERVICE_FILE}"
sed \
  -e "s|^WorkingDirectory=.*|WorkingDirectory=${DATA_DIR}|" \
  -e "s|^ExecStart=.*|ExecStart=${PREFIX}/bin/xrockscache -c ${CONFIG_DIR}/xrockscache.conf|" \
  -e "s|^EnvironmentFile=.*|EnvironmentFile=-${CONFIG_DIR}/xrockscache.env|" \
  "${PACKAGE_DIR}/install/xrockscache.service" > "${SERVICE_FILE}.new"
chmod 0644 "${SERVICE_FILE}.new"
mv -f "${SERVICE_FILE}.new" "${SERVICE_FILE}"

if command -v systemctl >/dev/null 2>&1; then
  systemctl daemon-reload
  echo ""
  echo "============================================================"
  echo "XRocksCache 安装完成！"
  echo "============================================================"
  echo "1. 强烈建议先设置 RESP 访问密码（供业务与阿里云 DMS 使用）："
  echo "   sudo nano ${CONFIG_DIR}/xrockscache.conf   # 取消注释并修改 requirepass"
  echo "2. 如需 HTTP API 鉴权密钥，请编辑："
  echo "   sudo nano ${CONFIG_DIR}/xrockscache.env    # 取消注释并设置 HTTP_API_KEYS"
  echo "3. 启动并设置开机自启："
  echo "   sudo systemctl enable --now xrockscache"
  echo "4. 查看运行状态与日志："
  echo "   sudo systemctl status xrockscache"
  echo "   sudo journalctl -u xrockscache -n 50 --no-pager"
  echo "5. 验收检查："
  echo "   curl -s http://127.0.0.1:8080/status"
  echo "============================================================"
else
  echo "未检测到 systemd，请手动运行：${PREFIX}/bin/xrockscache -c ${CONFIG_DIR}/xrockscache.conf"
fi
