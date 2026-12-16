#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "${script_dir}/.." && pwd)"
cd "${repo_root}"
mkdir -p "${script_dir}/bin"
cargo build --release --no-default-features --bin xrcbench
cp "${repo_root}/target/release/xrcbench" "${script_dir}/bin/xrcbench"
"${script_dir}/bin/xrcbench" version
