#!/usr/bin/env bash
# ADR-0019 门禁：libauri 不得静态依赖云端 / 网络 / Secret Service 栈。
#
# 用法：
#   bash scripts/check-libauri-no-cloud.sh [--no-lib] [--lib <libauri.so>]
#
# 1. cargo tree -p auri -e normal：依赖图中出现 reqwest|hyper|rustls|native-tls|tokio|
#    secret-service|auri-cloud-ai（含 hyper-util、tokio-rustls 等同前缀 crate）即失败。
# 2. 若存在 libauri.so（--lib 指定，或 deps/libauri/target/**/release/libauri.so，或已装系统库），
#    再对 nm -D / strings 做符号黑名单；DT_NEEDED 看不见静态链入，所以只作多层审计之一。
#    --no-lib 只跑 cargo tree。找不到 .so 时跳过第 2 步（不算失败）。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LIB=""
SKIP_LIB=0
while [ $# -gt 0 ]; do
  case "$1" in
    --no-lib) SKIP_LIB=1; shift ;;
    --lib)    LIB="${2:?--lib 需要路径}"; shift 2 ;;
    -h|--help) sed -n '2,12p' "${BASH_SOURCE[0]}"; exit 0 ;;
    *) echo "ERROR: unknown arg: $1" >&2; exit 2 ;;
  esac
done

die() { echo "ERROR: $*" >&2; exit 1; }
ok()  { echo "  OK  $*"; }

# --- 1. cargo tree ---------------------------------------------------------
DEP_RE='^(reqwest|hyper|rustls|native-tls|tokio|secret-service|auri-cloud-ai)[A-Za-z0-9_-]* v'
echo "== cargo tree -p auri -e normal =="
tree_out="$(cargo tree --manifest-path "${ROOT}/Cargo.toml" -p auri -e normal --prefix none)" \
  || die "cargo tree 失败"
bad="$(printf '%s\n' "${tree_out}" | grep -E "${DEP_RE}" | sort -u || true)"
if [ -n "${bad}" ]; then
  printf '%s\n' "${bad}" >&2
  die "libauri 依赖图含云端/网络栈（ADR-0019 禁止）"
fi
ok "auri 依赖图无 reqwest/hyper/rustls/native-tls/tokio/secret-service/auri-cloud-ai"

# --- 2. 产物符号黑名单（可选）-----------------------------------------------
if [ "${SKIP_LIB}" -eq 1 ]; then
  echo "  SKIP .so 符号审计（--no-lib）"
  exit 0
fi
if [ -z "${LIB}" ]; then
  LIB="$(find "${ROOT}/target" -path '*/release/libauri.so' -type f \
           -printf '%T@ %p\n' 2>/dev/null | sort -rn | head -1 | cut -d' ' -f2- || true)"
fi
if [ -z "${LIB}" ] || [ ! -f "${LIB}" ]; then
  echo "  SKIP .so 符号审计（未找到 libauri.so；可用 --lib 指定）"
  exit 0
fi

echo "== symbol blacklist: ${LIB} =="
SYM_RE='reqwest|hyper::|hyper_util|rustls|native_tls|tokio::|tokio_|secret_service|auri_cloud_ai|zbus::'
command -v nm >/dev/null 2>&1 || die "需要 nm（binutils）"
command -v strings >/dev/null 2>&1 || die "需要 strings（binutils）"
hits="$( { nm -D --defined-only "${LIB}" 2>/dev/null; strings -a "${LIB}"; } \
          | grep -E "${SYM_RE}" | sort -u | head -20 || true)"
if [ -n "${hits}" ]; then
  printf '%s\n' "${hits}" >&2
  die "${LIB} 含云端协议栈符号（可能是旧产物；重编：make -C deps/libauri build）"
fi
ok "nm/strings 无云端协议栈符号"
echo
echo "CHECK OK"
