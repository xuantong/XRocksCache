#!/usr/bin/env bash
set -euo pipefail

# 在 WSL / Ubuntu 24.04 x86_64 环境下构建 Rust 生产发布包（含 xrockscache、xrcbench 与 systemd 部署脚本）。

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
VERSION="${XRC_VERSION:-0.3.0-rust}"
if [[ ! "${VERSION}" =~ ^[A-Za-z0-9._-]+$ || "$(uname -m)" != x86_64 ]]; then
  echo "版本号不合法或当前架构不是 x86_64" >&2
  exit 1
fi

CARGO_BIN="${CARGO_BIN:-$(command -v cargo || echo /home/${USER}/.cargo/bin/cargo)}"
TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/xrockscache-target}"
OS_ARCH="linux-amd64"
DIST_DIR="${PROJECT_DIR}/dist"
PACKAGE_NAME="xrockscache-${VERSION}-${OS_ARCH}"
STAGE_DIR="${DIST_DIR}/${PACKAGE_NAME}"

cd "${PROJECT_DIR}"

echo "==> [1/4] 编译 release 二进制 (xrockscache + xrcbench)..."
CARGO_TARGET_DIR="${TARGET_DIR}" "${CARGO_BIN}" build --release --bin xrockscache --bin xrcbench

BIN_SERVER="${TARGET_DIR}/release/xrockscache"
BIN_BENCH="${TARGET_DIR}/release/xrcbench"

echo "==> [2/4] 校验版本与动态库依赖..."
"${BIN_SERVER}" -version
"${BIN_BENCH}" version

mkdir -p "${DIST_DIR}"
rm -rf "${STAGE_DIR}" "${DIST_DIR}/${PACKAGE_NAME}.tar.gz" "${DIST_DIR}/${PACKAGE_NAME}.tar.gz.sha256"

mkdir -p "${STAGE_DIR}/bin" \
  "${STAGE_DIR}/conf" \
  "${STAGE_DIR}/docs" \
  "${STAGE_DIR}/install"

cp "${BIN_SERVER}" "${STAGE_DIR}/bin/xrockscache"
cp "${BIN_BENCH}" "${STAGE_DIR}/bin/xrcbench"
chmod 0755 "${STAGE_DIR}/bin/xrockscache" "${STAGE_DIR}/bin/xrcbench"

ldd "${STAGE_DIR}/bin/xrockscache" > "${STAGE_DIR}/install/runtime-deps.txt"
if grep -q 'not found' "${STAGE_DIR}/install/runtime-deps.txt"; then
  echo "发布程序存在缺失的运行依赖" >&2
  cat "${STAGE_DIR}/install/runtime-deps.txt" >&2
  exit 1
fi

{
  cat /etc/os-release
  getconf GNU_LIBC_VERSION
  "${CARGO_BIN}" --version
  git rev-parse HEAD 2>/dev/null || true
} > "${STAGE_DIR}/install/build-platform.txt"

echo "==> [3/4] 组装配置、文档与 systemd 安装脚本（统一转为 LF 换行）..."
cp xrockscache.conf "${STAGE_DIR}/conf/xrockscache.conf"
cp xrockscache-4c8g.conf "${STAGE_DIR}/conf/xrockscache-4c8g.conf"
cp deploy/xrockscache.service "${STAGE_DIR}/install/xrockscache.service"
cp deploy/xrockscache.env.example "${STAGE_DIR}/install/xrockscache.env.example"
cp deploy/install-linux.sh "${STAGE_DIR}/install/install-linux.sh"
cp LICENSE NOTICE README.md README_EN.md SECURITY.md SECURITY_EN.md "${STAGE_DIR}/"
cp docs/http-api.md docs/http-api_EN.md docs/write-rate.md docs/write-rate_EN.md "${STAGE_DIR}/docs/"

# 清理从 Windows 挂载盘复制文件可能带入的 CRLF
sed -i 's/\r$//' \
  "${STAGE_DIR}/conf/xrockscache.conf" \
  "${STAGE_DIR}/conf/xrockscache-4c8g.conf" \
  "${STAGE_DIR}/install/xrockscache.service" \
  "${STAGE_DIR}/install/xrockscache.env.example" \
  "${STAGE_DIR}/install/install-linux.sh"
chmod 0755 "${STAGE_DIR}/install/install-linux.sh"

echo "==> [4/4] 打包 tar.gz 与 sha256..."
(
  cd "${DIST_DIR}"
  tar --mode='u+rwX,go+rX,go-w' -czf "${PACKAGE_NAME}.tar.gz" "${PACKAGE_NAME}"
  sha256sum "${PACKAGE_NAME}.tar.gz" > "${PACKAGE_NAME}.tar.gz.sha256"
)

ls -lh "${DIST_DIR}/${PACKAGE_NAME}.tar.gz" "${STAGE_DIR}/bin/xrockscache" "${STAGE_DIR}/bin/xrcbench"
cat "${STAGE_DIR}/install/runtime-deps.txt"
echo "DONE: ${DIST_DIR}/${PACKAGE_NAME}.tar.gz"
