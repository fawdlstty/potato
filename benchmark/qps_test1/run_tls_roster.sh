#!/usr/bin/env bash
# run_tls_roster.sh <rival> <depth> [pairs]
#
# TLS 口径微 ABBA 配对采集（正本回填 ratio.md 用）：每对 = P R R P 四连测
# 各 4s。P=potato 共享拓扑基线（serve2 potato-tls 18080，env 不设）；
# R=对手方 TLS（serve_actix tls 18086 / serve_ntex tls 18083）。
# 比率 = median(R1,R2)/median(P1,P2)，>1 = potato 落后。
# 逐对追加 /tmp/potato_vs/tls_pairs.csv。
# 前置：bench2 BENCH_TLS=1 的信任根 /tmp/potato_tls_bench/cert.pem——对手方
# TLS 与 serve2 potato-tls 用同一证书生成逻辑，先起一次任一 TLS 服务即可；
# 本脚本开测前先起 serve2 potato-tls 预热顺带保证证书存在。
set -euo pipefail

# 杀进程助手：suite 以 sudo nice 起 root 属主服务端，非 sudo pkill 杀不掉会留孤儿
killx() { sudo -n pkill -x "$1" 2>/dev/null || pkill -x "$1" 2>/dev/null || true; }

RIVAL="${1:?usage: ./run_tls_roster.sh <actix|ntex> <depth> [pairs]}"
DEPTH="${2:?depth}"
PAIRS="${3:-3}"

# WSL2 mirrored 网络劫持 127/8 环回（RTT ~700µs），默认改走 docker0；
# 原生 Linux 上显式 BENCH_BIND_IP=127.0.0.1 恢复环回口径
BENCH_BIND_IP="${BENCH_BIND_IP:-172.17.0.1}"

DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/target/release"
OUT=/tmp/potato_vs/tls_pairs.csv
mkdir -p /tmp/potato_vs
[ -f "$OUT" ] || echo "ts,rival,depth,pair,p1,r1,r2,p2,ratio" >> "$OUT"

declare -A RPORT=( [actix]=18086 [ntex]=18083 )
declare -A RBIN=( [actix]=serve_actix [ntex]=serve_ntex )

[ -n "${RPORT[$RIVAL]:-}" ] || { echo "unknown tls rival: $RIVAL" >&2; exit 1; }
PORT_R="${RPORT[$RIVAL]}"
BIN_R="${RBIN[$RIVAL]}"

for b in serve2 serve_ntex serve_actix; do
    killx "$b" 2>/dev/null || true
done
for f in "$BIN/serve2" "$BIN/$BIN_R"; do
    [ -x "$f" ] || { echo "missing $f, build first" >&2; exit 1; }
done

cleanup() {
    killx serve2 2>/dev/null || true
    killx serve_ntex 2>/dev/null || true
    killx serve_actix 2>/dev/null || true
}
trap cleanup EXIT

wait_tls_port() {
    local port="$1" i
    for i in $(seq 1 200); do
        if curl -sk -o /dev/null --max-time 1 "https://$BENCH_BIND_IP:$port/hello"; then
            return 0
        fi
        sleep 0.1
    done
    echo "tls server on port $port not ready" >&2
    return 1
}

measure() {
    local port="$1" out
    out=$(taskset -c 12-19 env BENCH_THREADS=8 BENCH_TLS=1 BENCH_BIND_IP="$BENCH_BIND_IP" "$BIN/bench2" "$port" 128 4 "$DEPTH")
    echo "$out" | sed -n 's/^QPS //p'
}

start_potato() {
    taskset -c 0-11 "$BIN/serve2" potato-tls 18080 >/dev/null 2>&1 &
}

start_rival() {
    taskset -c 0-11 "$BIN/$BIN_R" tls "$PORT_R" >/dev/null 2>&1 &
}

ratios=()
for ((i = 1; i <= PAIRS; i++)); do
    start_potato
    wait_tls_port 18080
    p1=$(measure 18080)
    killx serve2 2>/dev/null || true
    sleep 0.3

    start_rival
    wait_tls_port "$PORT_R"
    r1=$(measure "$PORT_R")
    r2=$(measure "$PORT_R")
    killx "$BIN_R" 2>/dev/null || true
    sleep 0.3

    start_potato
    wait_tls_port 18080
    p2=$(measure 18080)
    killx serve2 2>/dev/null || true
    sleep 0.3

    ratio=$(awk "BEGIN{printf \"%.4f\", ($r1 + $r2) / 2 / (($p1 + $p2) / 2)}")
    ts=$(date +%s)
    echo "$ts,$RIVAL,$DEPTH,$i,$p1,$r1,$r2,$p2,$ratio" >> "$OUT"
    ratios+=("$ratio")
    echo "pair $i: p1=$p1 r1=$r1 r2=$r2 p2=$p2 ratio=$ratio"
done

echo "done. tls pair ratios: ${ratios[*]} (appended to $OUT)"
