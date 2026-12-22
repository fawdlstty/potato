#!/usr/bin/env bash
# run_ab_bin.sh <新二进制路径> <旧二进制路径> [路径] [depth] [秒数] [轮数] [方法]
#
# 环境变量：CONNS 连接数；SERVER_ENV_NEW/SERVER_ENV_OLD 服务端 env；
#   BENCH_CMD 覆压测客户端命令（默认 target/release/bench2，可指向 taskset 包装）
#
# 新旧 potato 二进制同窗 ABBA 对比（PRRP 顺序交替起始）：
#   奇数轮 R P P R，偶数轮 P R R P，每轮 2 对相邻配对，共 轮数×2 对。
#   P=patched(新, 端口 18081)  R=reference(旧, 端口 18091)
# 每次测量：pkill -x 精确名清场（含残留）→ 起服务端 → curl 探活等就绪 →
#   bench2 记 QPS → kill 服务端。
# 依赖：本目录 target/release/bench2（先 cargo build --release）。
set -u

NEW_BIN="${1:?usage: run_ab_bin.sh <新二进制路径> <旧二进制路径> [路径] [depth] [秒数] [轮数]}"
OLD_BIN="${2:?缺少旧二进制路径}"
BENCH_PATH="${3:-/hello}"
DEPTH="${4:-1}"
SECS="${5:-5}"
ROUNDS="${6:-3}"
PORT_NEW=18081
PORT_OLD=18091
CONNS="${CONNS:-128}"
SERVER_ENV_NEW="${SERVER_ENV_NEW:-}"
SERVER_ENV_OLD="${SERVER_ENV_OLD:-}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
METHOD="${7:-GET}"
# BENCH_CMD 可指向 taskset 包装（WFB 同形实验：客户端钉核），词法按 bash 分词
BENCH="${BENCH_CMD:-${SCRIPT_DIR}/target/release/bench2}"

if [ -z "${BENCH_CMD:-}" ]; then
    [ -x "$BENCH" ] || { echo "ERROR: bench2 不存在: $BENCH（先 cargo build --release）" >&2; exit 1; }
fi
[ -x "$NEW_BIN" ] || { echo "ERROR: 新二进制不存在: $NEW_BIN" >&2; exit 1; }
[ -x "$OLD_BIN" ] || { echo "ERROR: 旧二进制不存在: $OLD_BIN" >&2; exit 1; }

# ---- 编译风暴检查（只警告不拦截）----
NPROC="$(nproc)"
LOAD1="$(awk '{print $1}' /proc/loadavg)"
if awk -v l="$LOAD1" -v n="$NPROC" 'BEGIN { exit !(l > n/2) }'; then
    echo "WARN: load1=${LOAD1} > nproc/2=$((NPROC/2))，疑似编译/负载风暴，读数可能被污染（继续）"
fi
if pgrep -x cc1 >/dev/null 2>&1 || pgrep -x cc1plus >/dev/null 2>&1; then
    echo "WARN: 检测到 cc1/cc1plus 编译进程，读数可能被污染（继续）"
fi

NEW_NAME="$(basename "$NEW_BIN")"
OLD_NAME="$(basename "$OLD_BIN")"

clear_server() {
    # 按精确名逐个清场（残留服务端是比率的头号杀手），兜底 0.2s 让端口回落
    pkill -x serve2 2>/dev/null
    pkill -x serve_may_wfb 2>/dev/null
    pkill -x ohkami_wfb 2>/dev/null
    pkill -x hyper_wfb 2>/dev/null
    # 额外清场名（包装脚本 exec 后真实进程名与 NEW_BIN/OLD_NAME 不同时用）
    for _n in ${CLEAR_EXTRA:-}; do pkill -x "$_n" 2>/dev/null; done
    [ "$NEW_NAME" != "serve2" ] && [ "$NEW_NAME" != "serve_may_wfb" ] && [ "$NEW_NAME" != "ohkami_wfb" ] && [ "$NEW_NAME" != "hyper_wfb" ] && pkill -x "$NEW_NAME" 2>/dev/null
    [ "$OLD_NAME" != "serve2" ] && [ "$OLD_NAME" != "serve_may_wfb" ] && [ "$OLD_NAME" != "ohkami_wfb" ] && [ "$OLD_NAME" != "hyper_wfb" ] && pkill -x "$OLD_NAME" 2>/dev/null
    sleep 0.2
}

wait_ready() { # $1=port
    local port="$1" i
    for i in $(seq 1 100); do
        if curl -s -m 1 "http://127.0.0.1:${port}${BENCH_PATH}" >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.1
    done
    echo "ERROR: 端口 ${port} 服务端 10s 未就绪" >&2
    exit 1
}

run_one() { # $1=bin $2=port $3=env字符串 ; stdout=QPS 数字
    local bin="$1" port="$2" qps=""
    local server_env="${3:-}"
    clear_server
    # shellcheck disable=SC2086 —— bash 分词正是多 env 传递所需
    # SERVER_PREFIX：服务端启动前缀（WFB 复刻钉核用，如 "taskset -c 0-3"），词法按 bash 分词
    # shellcheck disable=SC2086 —— bash 分词正是多 env 传递所需
    env $server_env ${SERVER_PREFIX:-} "$bin" "$port" >/dev/null 2>&1 &
    local pid=$!
    if ! wait_ready "$port"; then
        kill "$pid" 2>/dev/null
        exit 1
    fi
    # shellcheck disable=SC2086 —— BENCH 可为 taskset 包装，词法按 bash 分词
    qps="$(BENCH_BIND_IP=127.0.0.1 $BENCH "$port" "$CONNS" "$SECS" "$DEPTH" "$BENCH_PATH" "$METHOD" | tail -n 1 | awk '{print $2}')"
    kill "$pid" 2>/dev/null
    wait "$pid" 2>/dev/null
    if [ -z "$qps" ] || ! printf '%s' "$qps" | grep -Eq '^[0-9]+$'; then
        echo "ERROR: bench2 输出异常（qps='${qps}'），测量中止" >&2
        exit 1
    fi
    printf '%s' "$qps"
}

echo "== ABBA run_ab_bin.sh: path=${BENCH_PATH} depth=${DEPTH} secs=${SECS} rounds=${ROUNDS} conns=${CONNS} method=${METHOD}"
echo "== new=${NEW_BIN} (port ${PORT_NEW})"
echo "== old=${OLD_BIN} (port ${PORT_OLD})"

PAIRS=()
RATIOS=()
PAIR_NO=0
for ((r = 1; r <= ROUNDS; r++)); do
    if (( r % 2 == 1 )); then
        SEQ=(R P P R)
    else
        SEQ=(P R R P)
    fi
    VALS=()
    for role in "${SEQ[@]}"; do
        if [ "$role" = "P" ]; then
            qps="$(run_one "$NEW_BIN" "$PORT_NEW" "$SERVER_ENV_NEW")"
        else
            qps="$(run_one "$OLD_BIN" "$PORT_OLD" "$SERVER_ENV_OLD")"
        fi
        VALS+=("$qps")
        echo "round ${r}/${ROUNDS} [${role}] QPS ${qps}"
    done
    # 相邻两组各成一对：pair=(SEQ[0],SEQ[1]) 与 (SEQ[2],SEQ[3])，比率一律 new/old
    for base in 0 2; do
        a_role="${SEQ[$base]}"; b_role="${SEQ[$((base + 1))]}"
        a="${VALS[$base]}"; b="${VALS[$((base + 1))]}"
        if [ "$a_role" = "P" ]; then
            new_qps="$a"; old_qps="$b"
        else
            new_qps="$b"; old_qps="$a"
        fi
        ratio="$(awk -v n="$new_qps" -v o="$old_qps" 'BEGIN { if (o <= 0) print "nan"; else printf "%.4f", n/o }')"
        PAIR_NO=$((PAIR_NO + 1))
        line="$(printf 'pair %2d: new=%-9s old=%-9s ratio(new/old)=%s' "$PAIR_NO" "$new_qps" "$old_qps" "$ratio")"
        echo "$line"
        PAIRS+=("$line")
        RATIOS+=("$ratio")
    done
done
clear_server

MEDIAN="$(printf '%s\n' "${RATIOS[@]}" | grep -E '^[0-9.]+$' | sort -g | awk '
    { a[NR] = $1 }
    END {
        if (NR == 0) { print "nan"; exit }
        if (NR % 2 == 1) printf "%.4f", a[(NR + 1) / 2];
        else printf "%.4f", (a[NR / 2] + a[NR / 2 + 1]) / 2
    }')"

echo "-------------------------------------------"
printf '%s\n' "${PAIRS[@]}"
echo "ratio(new/old) median=${MEDIAN}"
