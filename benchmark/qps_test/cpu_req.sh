#!/usr/bin/env bash
# cpu_req.sh <服务端二进制> <端口> <连接数> <秒数> [路径] [server_env...]
# 服务器 CPU-µs/req：/proc/<pid>/stat utime+stime 差 ÷ 请求数（requests=QPS×secs）
set -u
BIN="$1"; PORT="$2"; CONNS="$3"; SECS="$4"; PATH_="${5:-/}"
# METHOD 恒取末位位置参数（GET/POST/...），不匹配则视为 server env 且 METHOD=GET
#（兼容 `... [server_env...] METHOD` 与旧式 `... [server_env...]` 两种调用形态）
LAST="${@: -1}"
case "$LAST" in
  GET|POST|PUT|DELETE|HEAD|OPTIONS|PATCH) METHOD="$LAST"; shift $(( $# - 1 ));;
  *) METHOD="GET";;
esac
shift 5 2>/dev/null || shift $#
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BENCH="${SCRIPT_DIR}/target/release/bench2"

pkill -x "$(basename "$BIN")" 2>/dev/null; sleep 0.2
env "$@" "$BIN" "$PORT" >/dev/null 2>&1 &
PID=$!
for i in $(seq 1 100); do curl -s -m 1 "http://127.0.0.1:${PORT}${PATH_}" >/dev/null 2>&1 && break; sleep 0.1; done

ticks() { awk '{print $14+$15}' "/proc/$1/stat" 2>/dev/null || echo 0; }
CLK=$(getconf CLK_TCK)
T0=$(ticks $PID)
OUT=$(BENCH_BIND_IP=127.0.0.1 BENCH_METHOD="$METHOD" "$BENCH" "$PORT" "$CONNS" "$SECS" 1 "$PATH_" | tail -n 1)
T1=$(ticks $PID)
QPS=$(echo "$OUT" | awk '{print $2}')
kill $PID 2>/dev/null; wait $PID 2>/dev/null
DT=$((T1 - T0))
REQS=$(awk -v q="$QPS" -v s="$SECS" 'BEGIN{printf "%.0f", q*s}')
awk -v dt="$DT" -v clk="$CLK" -v reqs="$REQS" -v qps="$QPS" 'BEGIN{
  if (reqs>0) printf "cpu_us_per_req=%.2f qps=%s reqs=%s dt_ticks=%d\n", dt*1000000.0/clk/reqs, qps, reqs, dt
  else print "no requests"
}'
