#!/usr/bin/env bash
# run_roster.sh <rival> <depth> [pairs]
#
# 明文口径跨框架微 ABBA 配对采集（run_tls_roster.sh 的明文版）：
# 每对 = P R R P 四连测各 4s。P=potato 工作树（serve2 potato 18081，
# 当前默认形态：方案A per-core 默认开 + 方案C 宏自动登记，无 env）；
# R=对手方明文（serve_actix 18086 / serve_ntex 18083）。
# 比率 = median(R1,R2)/median(P1,P2)，>1 = potato 落后。
# 逐对追加 /tmp/potato_vs/roster_pairs.csv（带 pbin 列区分 P 侧二进制）。
# base 同窗判决实验：P_BIN=serve2_base SERVER_ENV="POTATO_PER_CORE=1 POTATO_TEMPLATE=1" \
#   ./run_roster.sh ... （同口径跑基线快照 combo 配置，与正本历史读数比对判窗口漂移）。
# SERVER_ENV：P 侧附加 env（base 快照的方案A/C 仍走 env 开关，默认形态带 combo env）。
# SERVER_ENV_R：R 侧附加 env（base 对手方口径对齐用，如 POTATO_ULTRASPEED=1）。
set -euo pipefail

# 杀进程助手：suite 以 sudo nice 起 root 属主服务端，非 sudo pkill 杀不掉会留孤儿
killx() { sudo -n pkill -x "$1" 2>/dev/null || pkill -x "$1" 2>/dev/null || true; }

RIVAL="${1:?usage: ./run_roster.sh <actix|ntex|apex|base> <depth> [pairs]}"
DEPTH="${2:?depth}"
PAIRS="${3:-3}"

# WSL2 mirrored 网络劫持 127/8 环回（RTT ~700µs），默认改走 docker0；
# 原生 Linux 上显式 BENCH_BIND_IP=127.0.0.1 恢复环回口径
BENCH_BIND_IP="${BENCH_BIND_IP:-172.17.0.1}"

DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/target/release"
OUT=/tmp/potato_vs/roster_pairs.csv
mkdir -p /tmp/potato_vs
[ -f "$OUT" ] || echo "ts,pbin,rival,depth,pair,p1,r1,r2,p2,ratio" >> "$OUT"

P_BIN="${P_BIN:-serve2}"
P_ARG="${P_ARG:-potato}"
PORT_P=18081

# apex：C 微框架外部进程（不在本 workspace，APEX_BIN 指向编译产物，端口写死 18088）
# base：potato 基线快照二进制 serve2_base（新旧同窗顺序配对裁决用；P 侧换新
# 二进制、R 侧快照，比率>1 = 新二进制落后基线）
declare -A RPORT=( [actix]=18086 [ntex]=18083 [apex]=18088 [base]=18091 )
declare -A RBIN=( [actix]=serve_actix [ntex]=serve_ntex [apex]=apex_bench [base]=serve2_base )
APEX_BIN="${APEX_BIN:-$HOME/tmp/potato_vs/apex-bench/apex_bench}"

[ -n "${RPORT[$RIVAL]:-}" ] || { echo "unknown rival: $RIVAL" >&2; exit 1; }
PORT_R="${RPORT[$RIVAL]}"
BIN_R="${RBIN[$RIVAL]}"

# 核段隔离（脏窗口：跑分段与客户端段分离，桌面负载留低段）
SERVER_CPUS="${BENCH_SERVER_CPUS:-0-11}"
CLIENT_CPUS="${BENCH_CLIENT_CPUS:-12-19}"
export SERVE_THREADS=12
NICE_PREFIX=()
if [[ "${BENCH_NICE:-0}" == "1" ]]; then
  sudo -n true || { echo "BENCH_NICE=1 needs cached sudo credentials" >&2; exit 1; }
  NICE_PREFIX=(sudo -n nice -n -20)
fi

for b in "$P_BIN" "$BIN_R"; do
    killx "$b" 2>/dev/null || true
done
if [ "$RIVAL" = "apex" ]; then
    killx "$(basename "$APEX_BIN")" 2>/dev/null || true
fi
for f in "$BIN/$P_BIN" "$BIN/bench2"; do
    [ -x "$f" ] || { echo "missing $f, build first" >&2; exit 1; }
done
if [ "$RIVAL" = "apex" ]; then
    [ -x "$APEX_BIN" ] || { echo "missing $APEX_BIN (先编译 apex libapex.a + bench_hello.c)" >&2; exit 1; }
else
    [ -x "$BIN/$BIN_R" ] || { echo "missing $BIN/$BIN_R" >&2; exit 1; }
fi

cleanup() {
    killx "$P_BIN" 2>/dev/null || true
    if [ "$RIVAL" = "apex" ]; then killx "$(basename "$APEX_BIN")" 2>/dev/null || true; else
        killx "$BIN_R" 2>/dev/null || true
    fi
}
trap cleanup EXIT

wait_port() {
    local port="$1" i
    for i in $(seq 1 200); do
        if curl -s -o /dev/null --max-time 1 "http://$BENCH_BIND_IP:$port/hello"; then
            return 0
        fi
        sleep 0.1
    done
    echo "server on port $port not ready" >&2
    return 1
}

measure() {
    local port="$1" out
    out=$("${NICE_PREFIX[@]}" taskset -c "$CLIENT_CPUS" env BENCH_THREADS=8 BENCH_BIND_IP="$BENCH_BIND_IP" "$BIN/bench2" "$port" 128 4 "$DEPTH")
    echo "$out" | sed -n 's/^QPS //p'
}

start_potato() {
    "${NICE_PREFIX[@]}" taskset -c "$SERVER_CPUS" env ${SERVER_ENV:-} "$BIN/$P_BIN" "$P_ARG" "$PORT_P" >/dev/null 2>&1 &
}

start_rival() {
    if [ "$RIVAL" = "apex" ]; then
        "${NICE_PREFIX[@]}" taskset -c "$SERVER_CPUS" "$APEX_BIN" >/dev/null 2>&1 &
    elif [ "$RIVAL" = "base" ]; then
        # serve2 家族二进制需要 <variant> <port> 双参数
        "${NICE_PREFIX[@]}" taskset -c "$SERVER_CPUS" env ${SERVER_ENV_R:-} "$BIN/$BIN_R" potato "$PORT_R" >/dev/null 2>&1 &
    else
        "${NICE_PREFIX[@]}" taskset -c "$SERVER_CPUS" env ${SERVER_ENV_R:-} "$BIN/$BIN_R" "$PORT_R" >/dev/null 2>&1 &
    fi
}

# 预热（池/页缓存热身，不计入配对）
start_potato; wait_port "$PORT_P"
"${NICE_PREFIX[@]}" taskset -c "$CLIENT_CPUS" env BENCH_THREADS=8 "$BIN/bench2" "$PORT_P" 128 3 8 >/dev/null
killx "$P_BIN" 2>/dev/null || true
sleep 0.3

ratios=()
for ((i = 1; i <= PAIRS; i++)); do
    start_potato; wait_port "$PORT_P"
    p1=$(measure "$PORT_P")
    killx "$P_BIN" 2>/dev/null || true
    sleep 0.3

    start_rival; wait_port "$PORT_R"
    r1=$(measure "$PORT_R")
    r2=$(measure "$PORT_R")
    if [ "$RIVAL" = "apex" ]; then killx apex_bench 2>/dev/null || true; else
        killx "$BIN_R" 2>/dev/null || true
    fi
    sleep 0.3

    start_potato; wait_port "$PORT_P"
    p2=$(measure "$PORT_P")
    killx "$P_BIN" 2>/dev/null || true
    sleep 0.3

    ratio=$(awk "BEGIN{printf \"%.4f\", ($r1 + $r2) / 2 / (($p1 + $p2) / 2)}")
    ts=$(date +%s)
    echo "$ts,$P_BIN,$RIVAL,$DEPTH,$i,$p1,$r1,$r2,$p2,$ratio" >> "$OUT"
    ratios+=("$ratio")
    echo "pair $i: p1=$p1 r1=$r1 r2=$r2 p2=$p2 ratio=$ratio"
done

echo "done. $RIVAL depth=$DEPTH ($P_BIN) pair ratios: ${ratios[*]} (appended to $OUT)"
