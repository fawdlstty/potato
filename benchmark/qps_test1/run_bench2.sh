#!/usr/bin/env bash
# run_bench2.sh <rival> <depth> [pairs]
#
# 微 ABBA 配对采集：每对 = P R R P 四连测各 4s（P=potato 变体 serve2 potato
# 18080；R=对手方 bin 对应端口；rival 为 raw 时调 serve2 raw 18082）。
# 比率 = median(R1,R2)/median(P1,P2)。逐对追加 /tmp/potato_vs/pairs.csv。
# 服务端 taskset 0-11，bench2 taskset 12-19（BENCH_THREADS=8，conns=128）。
set -euo pipefail

RIVAL="${1:?usage: ./run_bench2.sh <rival|raw|ntex|hyper|axum|actix|may> <depth> [pairs]}"
DEPTH="${2:?depth}"
PAIRS="${3:-3}"

DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/target/release"
OUT=/tmp/potato_vs/pairs.csv
mkdir -p /tmp/potato_vs
[ -f "$OUT" ] || echo "ts,rival,depth,pair,p1,r1,r2,p2,ratio" >> "$OUT"

declare -A RPORT=( [raw]=18082 [ntex]=18083 [hyper]=18084 [axum]=18085 [actix]=18086 [may]=18087 )
declare -A RBIN=( [raw]=serve2 [ntex]=serve_ntex [hyper]=serve_hyper [axum]=serve_axum [actix]=serve_actix [may]=serve_may )

[ -n "${RPORT[$RIVAL]:-}" ] || { echo "unknown rival: $RIVAL" >&2; exit 1; }
PORT_R="${RPORT[$RIVAL]}"
BIN_R="${RBIN[$RIVAL]}"
[ -n "${BIN_R:-}" ] || { echo "unknown rival: $RIVAL" >&2; exit 1; }

for b in serve2 serve_ntex serve_hyper serve_axum serve_actix serve_may; do
    pkill -x "$b" 2>/dev/null || true
done
[ -x "$BIN/serve2" ] || { echo "missing $BIN/serve2, build first" >&2; exit 1; }
if [ "$BIN_R" != "serve2" ] && [ ! -x "$BIN/$BIN_R" ]; then
    echo "missing $BIN/$BIN_R, build first" >&2
    exit 1
fi

cleanup() {
    pkill -x serve2 2>/dev/null || true
    pkill -x serve_ntex 2>/dev/null || true
    pkill -x serve_hyper 2>/dev/null || true
    pkill -x serve_axum 2>/dev/null || true
    pkill -x serve_actix 2>/dev/null || true
    pkill -x serve_may 2>/dev/null || true
}
trap cleanup EXIT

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

# measure <port> -> prints QPS value
measure() {
    local port="$1" out
    out=$(taskset -c 12-19 env BENCH_THREADS=8 "$BIN/bench2" "$port" 128 4 "$DEPTH")
    echo "$out" | sed -n 's/^QPS //p'
}

start_rival() {
    if [ "$BIN_R" = "serve2" ]; then
        taskset -c 0-11 "$BIN/serve2" raw "$PORT_R" >/dev/null 2>&1 &
    else
        taskset -c 0-11 "$BIN/$BIN_R" >/dev/null 2>&1 &
    fi
}

start_potato() {
    taskset -c 0-11 "$BIN/serve2" potato 18080 >/dev/null 2>&1 &
}

ratios=()
for ((i = 1; i <= PAIRS; i++)); do
    start_potato
    wait_port 18080
    p1=$(measure 18080)
    pkill -x serve2 2>/dev/null || true
    sleep 0.3

    start_rival
    wait_port "$PORT_R"
    r1=$(measure "$PORT_R")
    r2=$(measure "$PORT_R")
    pkill -x "$BIN_R" 2>/dev/null || true
    sleep 0.3

    start_potato
    wait_port 18080
    p2=$(measure 18080)
    pkill -x serve2 2>/dev/null || true
    sleep 0.3

    ratio=$(awk "BEGIN{printf \"%.4f\", ($r1 + $r2) / 2 / (($p1 + $p2) / 2)}")
    ts=$(date +%s)
    echo "$ts,$RIVAL,$DEPTH,$i,$p1,$r1,$r2,$p2,$ratio" >> "$OUT"
    ratios+=("$ratio")
    echo "pair $i: p1=$p1 r1=$r1 r2=$r2 p2=$p2 ratio=$ratio"
done

echo "done. pair ratios: ${ratios[*]} (appended to $OUT)"
