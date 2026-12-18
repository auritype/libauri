#!/bin/sh
# P3-P3 可自动化部分：per-UID personalization 服务的多进程/多 Profile/重启验收。
#
# 覆盖：
#   1. 同一 UID 两个独立客户端进程写同一 Profile，不丢更新；
#   2. 同一 daemon 服务两组 Profile，数据不混；
#   3. daemon kill/restart 后已落盘数据仍在；
#   4. 同一 Profile 第二个 daemon 被 profile lock 拒绝。
#
# 不覆盖（需要真实桌面/root）：
#   - GDM + XRDP/VNC 同 UID 双会话的真实 IBus engine 进程；
#   - 不同 UID 的真实隔离（需要创建用户/登录会话）。
# 这两项需要真实桌面手工验收（IBus engine 进程与多 UID 隔离），不在自动脚本覆盖内。
set -eu

# shellcheck disable=SC1007 # CDPATH= is an intentional env prefix for cd
REPO_DIR=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
BIN=${1:-"$REPO_DIR/target/release/auritype-personalizationd"}
case "$BIN" in
    /*) ;;
    *) BIN="$REPO_DIR/$BIN" ;;
esac

if [ ! -x "$BIN" ]; then
    echo "FAIL: daemon binary not executable: $BIN" >&2
    echo "Build: cargo build -p auri-personalizationd --release   (from repo root; or: make build)" >&2
    exit 2
fi

ROOT=$(mktemp -d "${TMPDIR:-/tmp}/auri-p3-accept.XXXXXX")
SOCK="$ROOT/run/auritype/personalization.sock"
HIST="$ROOT/profile-a/input_history"
HABIT="$ROOT/profile-a/segment_habit"
LOG="$ROOT/daemon.log"
PID=
FAILED=0

cleanup() {
    if [ -n "${PID:-}" ]; then
        kill "$PID" 2>/dev/null || true
        wait "$PID" 2>/dev/null || true
    fi
    rm -rf "$ROOT"
}
trap cleanup EXIT INT TERM

pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1" >&2; FAILED=1; }

wait_socket() {
    i=0
    while [ "$i" -lt 200 ]; do
        [ -S "$SOCK" ] && return 0
        i=$((i + 1))
        sleep 0.01
    done
    return 1
}

start_daemon() {
    rm -f "$SOCK"
    "$BIN" --socket "$SOCK" --history-dir "$HIST" --habit-dir "$HABIT" \
        >>"$LOG" 2>&1 &
    PID=$!
    wait_socket || { fail "daemon socket did not appear"; exit 1; }
}

stop_daemon() {
    [ -n "${PID:-}" ] || return 0
    kill "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
    PID=
}

# 独立 Python 进程 = 独立客户端进程；同一 UID 下共享 daemon。
client() {
    python3 - "$SOCK" "$@" <<'PY'
import json
import os
import socket
import sys

sock, action, hist, habit = sys.argv[1:5]
surface = sys.argv[5] if len(sys.argv) > 5 else ""
client_id = f"acceptance-{os.getpid()}"

def call(s, obj):
    s.sendall((json.dumps(obj) + "\n").encode())
    buf = b""
    while not buf.endswith(b"\n"):
        chunk = s.recv(65536)
        if not chunk:
            raise SystemExit("daemon closed connection")
        buf += chunk
    return json.loads(buf)

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock)
hello = call(s, {
    "op": "hello",
    "protocol_version": 1,
    "client_id": client_id,
    "history_dir": hist,
    "habit_dir": habit,
})
if hello.get("result") != "hello":
    raise SystemExit(f"hello failed: {hello}")
if action == "record":
    response = call(s, {
        "op": "record_layer",
        "client_id": client_id,
        "event_id": 1,
        "scheme": "full",
        "layer": "history",
        "input_key": "nihao",
        "surface": surface,
        "timestamp_ms": 1000,
    })
    if response.get("result") != "ack" or not response.get("changed"):
        raise SystemExit(f"record failed: {response}")
elif action == "recent":
    response = call(s, {
        "op": "recent",
        "scheme": "full",
        "now_ms": 2000,
        "limit": 16,
        "surfaces": [],
    })
    if response.get("result") != "recent":
        raise SystemExit(f"recent failed: {response}")
    print("\n".join(row["surface"] for row in response.get("samples", [])))
else:
    raise SystemExit(f"unknown action {action}")
s.close()
PY
}

contains() { case "$1" in *"$2"*) return 0 ;; *) return 1 ;; esac; }

start_daemon || exit 1

# 1) 同一 UID 两个客户端进程，同一 Profile。
client record "$HIST" "$HABIT" "你好" >/dev/null || fail "client A record"
client record "$HIST" "$HABIT" "泥壕" >/dev/null || fail "client B record"
OUT=$(client recent "$HIST" "$HABIT")
if contains "$OUT" "你好" && contains "$OUT" "泥壕"; then
    pass "same UID / same Profile: two client processes do not lose updates"
else
    fail "same Profile lost updates: $OUT"
fi

# 2) 同一 daemon 的第二组 Profile（自定义路径）。
HIST_B="$ROOT/custom-b/input_history"
HABIT_B="$ROOT/custom-b/segment_habit"
mkdir -p "$HIST_B" "$HABIT_B"
client record "$HIST_B" "$HABIT_B" "你号" >/dev/null || fail "profile B record"
OUT_A=$(client recent "$HIST" "$HABIT")
OUT_B=$(client recent "$HIST_B" "$HABIT_B")
if contains "$OUT_A" "你号"; then
    fail "profile B leaked into profile A"
elif contains "$OUT_B" "你号"; then
    pass "multi-profile: custom paths isolated in one daemon"
else
    fail "profile B did not persist: $OUT_B"
fi

# 3) daemon kill/restart 后数据仍在。
stop_daemon
start_daemon || exit 1
OUT_RESTART=$(client recent "$HIST" "$HABIT")
if contains "$OUT_RESTART" "你好" && contains "$OUT_RESTART" "泥壕"; then
    pass "daemon restart: profile A data persisted"
else
    fail "daemon restart lost data: $OUT_RESTART"
fi
OUT_RESTART_B=$(client recent "$HIST_B" "$HABIT_B")
if contains "$OUT_RESTART_B" "你号"; then
    pass "daemon restart: custom profile B persisted"
else
    fail "daemon restart lost profile B: $OUT_RESTART_B"
fi

# 4) 第二个 daemon 不能同时写同一 Profile。
if "$BIN" --socket "$ROOT/other.sock" --history-dir "$HIST" --habit-dir "$HABIT" \
    >>"$LOG" 2>&1; then
    fail "second daemon for same profile unexpectedly started"
else
    pass "profile lock rejects second daemon"
fi

# 环境信息：真实 GDM/XRDP、不同 UID 不在本脚本可自动化范围内。
echo "INFO: uid=$(id -u) sessions=$(loginctl list-sessions --no-legend 2>/dev/null | wc -l) xrdp=$(command -v xrdp 2>/dev/null || echo missing)"
if [ "$FAILED" -eq 0 ]; then
    echo "RESULT: PASS (automated subset)"
    exit 0
fi
echo "RESULT: FAIL" >&2
exit 1
