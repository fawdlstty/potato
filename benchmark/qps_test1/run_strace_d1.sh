#!/usr/bin/env bash
# run_strace_d1.sh <服务端 bin 含参数...> <strace 输出文件>
#
# strace 定量：timeout -s KILL -k 3 6 strace -f -s 0
#   -e trace=%network,read,write,writev,readv -o <输出文件> taskset 0-11 <bin...>
# 前后各配 bench2 压 4s（depth=1，BENCH_THREADS=8，conns=128）：
#   先裸跑服务端 warmup 压 4s，再起 strace 包裹的服务端压 4s（采集窗口）。
set -euo pipefail

if [ "$#" -lt 2 ]; then
    echo "usage: ./run_strace_d1.sh <bin名含参数...> <输出文件>" >&2
    exit 1
fi

OUT="${!#}"
ARGS=("${@:1:$#-1}")
SRV_BIN="${ARGS[0]}"
SRV_NAME="$(basename "$SRV_BIN")"

DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/target/release"

# 服务端口取参数末尾的纯数字，缺省 18080
PORT=18080
if [[ "${ARGS[${#ARGS[@]}-1]}" =~ ^[0-9]+$ ]]; then
    PORT="${ARGS[${#ARGS[@]}-1]}"
fi

command -v strace >/dev/null || { echo "strace not found" >&2; exit 1; }

cleanup() {
    pkill -x "$SRV_NAME" 2>/dev/null || true
}
trap cleanup EXIT
cleanup || true

wait_port() {
    local port="$1" i
    for i in $(seq 1 100); do
        if curl -s -o /dev/null --max-time 1 "http://127.0.0.1:$port/hello"; then
            return 0
        fi
        sleep 0.1
    done
    echo "server on port $port not ready" >&2
    return 1
}

bench_once() {
    taskset -c 12-19 env BENCH_THREADS=8 "$BIN/bench2" "$PORT" 128 4 1
}

# ---- 前置：裸跑 warmup 压 4s ----
taskset -c 0-11 "${ARGS[@]}" >/dev/null 2>&1 &
wait_port "$PORT"
echo "warmup bench2 (4s, depth=1):"
bench_once
pkill -x "$SRV_NAME" 2>/dev/null || true
sleep 0.3

# ---- 采集：strace 包裹服务端 6s，窗口内压 4s ----
echo "strace window (6s) with bench2 (4s, depth=1):"
timeout -s KILL -k 3 6 \
    strace -f -s 0 -e trace=%network,read,write,writev,readv \
    -o "$OUT" \
    taskset -c 0-11 "${ARGS[@]}" >/dev/null 2>&1 &
STRACE_PID=$!
wait_port "$PORT"
bench_once
wait "$STRACE_PID" || true

echo "strace done: $OUT ($(wc -l < "$OUT") lines)"
