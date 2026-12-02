#!/usr/bin/env bash
# 用户私有数据落盘权限门禁：打包的 libauri 必须把
#   用户词典 / 段习惯 / 输入历史
# 收成「目录 0700 / 文件 0600」。
#
# 用法：
#   bash scripts/gate-userdict-perms.sh [--lib <libauri.so>] [--deb <libauri1_*.deb>]
#
# 不指定来源时按顺序找：runtime/target/<multiarch>/release → runtime/target/release
# → /usr/lib/<multiarch>/libauri.so.1。
#
# 检查的是**产物**而不是源码：ctypes 加载 libauri，建 runtime + session，
# 触发 UserDictStore / SegmentHabit / InputHistory 的 open，然后断言：
#   1. 各目录 0700（旧 0777 必须在打开时被纠正）；
#   2. 既有宽权限文件（0666）被纠正为 0600；
#   3. 新建落盘文件为 0600（建文件时带 mode）；
#   4. 目录里不存在任何带 group/other 位的文件。
#
# 退出码：0 通过；非 0 拒收（勿发布）。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MULTIARCH="${DEB_HOST_MULTIARCH:-}"
if [ -z "${MULTIARCH}" ] && command -v dpkg-architecture >/dev/null 2>&1; then
  MULTIARCH="$(dpkg-architecture -qDEB_HOST_MULTIARCH 2>/dev/null || true)"
fi
[ -n "${MULTIARCH}" ] || MULTIARCH="$(uname -m)-linux-gnu"

die() { echo "ERROR: $*" >&2; exit 1; }

LIB=""
DEB=""
while [ $# -gt 0 ]; do
  case "$1" in
    --lib) LIB="${2:?--lib 需要路径}"; shift 2 ;;
    --deb) DEB="${2:?--deb 需要路径}"; shift 2 ;;
    -h|--help) sed -n '2,22p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "未知参数: $1" ;;
  esac
done

TMP_DIR=""
cleanup() {
  if [ -n "${TMP_DIR}" ]; then rm -rf "${TMP_DIR}"; fi
  return 0
}
trap cleanup EXIT

if [ -n "${DEB}" ]; then
  [ -f "${DEB}" ] || die "找不到 deb: ${DEB}"
  TMP_DIR="$(mktemp -d)"
  dpkg-deb -x "${DEB}" "${TMP_DIR}/root" || die "解包失败: ${DEB}"
  LIB="$(find "${TMP_DIR}/root/usr/lib" -name 'libauri.so*' -type f | head -1)"
  [ -n "${LIB}" ] || die "deb 里没有 libauri.so*：${DEB}"
  echo "== user-data perms gate: $(basename "${DEB}") =="
fi

if [ -z "${LIB}" ]; then
  for cand in \
    "${ROOT}/target/${MULTIARCH}/release/libauri.so" \
    "${ROOT}/target/release/libauri.so" \
    "/usr/lib/${MULTIARCH}/libauri.so.1"
  do
    if [ -f "${cand}" ]; then LIB="${cand}"; break; fi
  done
  echo "== user-data perms gate: 产线 libauri =="
fi
[ -n "${LIB}" ] && [ -f "${LIB}" ] || die "找不到 libauri（可用 --lib/--deb 指定；先跑 make -C deps/libauri build）"
echo "  lib: ${LIB}"

command -v python3 >/dev/null 2>&1 || die "需要 python3 驱动 ctypes 探针"

python3 - "${LIB}" <<'PY'
"""驱动真实 libauri：建 session 触发三路私有 store open，再断言权限。"""
import ctypes
import os
import pathlib
import shutil
import sys
import tempfile

LIB = sys.argv[1]

root = pathlib.Path(tempfile.mkdtemp(prefix="auri-userdata-gate-"))
ud = root / "userdict"
habit = root / "segment_habit"
history = root / "input_history"

for d, stubs in (
    (ud, ("userdict.txt", "inbox.tsv")),
    (habit, ("habit.bin",)),
    (history, ("history.bin",)),
):
    d.mkdir()
    for name in stubs:
        p = d / name
        # 段习惯 / 历史需要合法魔数头，否则 open 会 InvalidData。
        if name.endswith(".bin"):
            magic = b"AURISEG1" if name.startswith("habit") else b"AURIHIS1"
            # version=1/2 + empty entries 的最小 bincode 不可靠手写；
            # 用空文件：open 路径对空文件跳过 decode，仍会 tighten。
            p.write_bytes(b"")
        else:
            p.write_text("", encoding="utf-8")
        os.chmod(p, 0o666)
    os.chmod(d, 0o777)

cfg = root / "config.toml"
cfg.write_text(
    f'[userdict]\npath = "{ud}"\n\n'
    f'[segment_habit]\npath = "{habit}"\n\n'
    f'[input_history]\npath = "{history}"\n',
    encoding="utf-8",
)

os.environ["AURI_CONFIG_PATH"] = str(cfg)
os.environ["AURI_SYSTEM_CONFIG_PATH"] = str(root / "absent-system.toml")
os.environ["XDG_DATA_HOME"] = str(root / "data")
os.environ["XDG_CONFIG_HOME"] = str(root / "cfg")

try:
    lib = ctypes.CDLL(LIB)
except OSError as exc:
    sys.exit(f"无法加载 libauri（{LIB}）：{exc}")


class _Callbacks(ctypes.Structure):
    _fields_ = [("size", ctypes.c_size_t), ("tail", ctypes.c_byte * 512)]


callbacks = _Callbacks()
callbacks.size = ctypes.sizeof(callbacks)
rt = ctypes.c_void_p()
status = lib.auri_create(ctypes.byref(callbacks), None, ctypes.byref(rt))
if status != 0:
    sys.exit(f"auri_create 失败: status={status}")

sid = ctypes.c_uint64(0)
status = lib.auri_create_session(rt, ctypes.byref(sid))
if status != 0:
    sys.exit(f"auri_create_session 失败: status={status}")

import time
# UserDictStore::open may run asynchronously; wait briefly for codespace dir flush.
ud_space = ud / "pinyin"
deadline = time.monotonic() + 3.0
while time.monotonic() < deadline:
    if ((ud_space / "WAL.ldb").is_file() and (ud_space / "userdict.txt").is_file()) or (
        (ud / "WAL.ldb").is_file() and (ud / "userdict.txt").is_file()
    ):
        break
    time.sleep(0.05)

problems = []


def mode_of(path: pathlib.Path) -> int:
    return path.stat().st_mode & 0o777


def check_private_dir(label: str, d: pathlib.Path, required_files: list[str]) -> None:
    if not d.is_dir():
        problems.append(f"{label} 目录未创建: {d}")
        return
    if mode_of(d) != 0o700:
        problems.append(f"{label} 目录权限 {mode_of(d):04o}，要求 0700")
    for name in required_files:
        f = d / name
        if not f.is_file():
            problems.append(f"{label} 缺少 {name}（未 open/flush？）")
            continue
        if mode_of(f) != 0o600:
            problems.append(f"{label}/{name} 权限 {mode_of(f):04o}，要求 0600")
    for f in sorted(d.rglob("*")):
        if f.is_file() and mode_of(f) & 0o077:
            problems.append(f"{label}/{f.relative_to(d)} 仍带 group/other 位（{mode_of(f):04o}）")
        elif f.is_dir() and mode_of(f) & 0o077:
            problems.append(f"{label}/{f.relative_to(d)}/ 目录仍带 group/other 位（{mode_of(f):04o}）")


# 用户词典（ADR-0020 码空间子目录 userdict/pinyin/，兼容旧平铺结构）
if ud_space.is_dir():
    check_private_dir("userdict", ud, [])
    check_private_dir("userdict/pinyin", ud_space, ["WAL.ldb", "userdict.txt"])
else:
    check_private_dir("userdict", ud, ["WAL.ldb", "userdict.txt"])
# 段习惯 / 输入历史：open 认领空库并 flush → habit.bin / history.bin 0600
check_private_dir("segment_habit", habit, ["habit.bin"])
check_private_dir("input_history", history, ["history.bin"])

lib.auri_destroy(rt)
shutil.rmtree(root, ignore_errors=True)

if problems:
    print("  FAIL 用户私有数据权限未收窄:", file=sys.stderr)
    for p in problems:
        print(f"    - {p}", file=sys.stderr)
    sys.exit(1)

print("  OK userdict/segment_habit/input_history：目录 0700 / 文件 0600")
PY
