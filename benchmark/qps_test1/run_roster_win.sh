#!/usr/bin/env bash
# run_roster_win.sh <rival> <depth> [pairs]
#
# run_roster.sh 的 Windows Git Bash 版（无 taskset/sudo/pkill/nice，用
# PowerShell ProcessorAffinity 复刻 Linux 核段隔离：服务端 0-11，客户端
# 12-19，宿主 32 逻辑核）。每对 = P R R P 四连测各 4s。
# P=potato 工作树（serve2.exe potato 18081，源码固定 ultraspeed(true) 调用，
# 无环境变量开关）；R=对手方（serve_actix.exe 18086 / serve_ntex.exe 18083）。
# 比率 = median(R1,R2)/median(P1,P2)，>1 = potato 落后。
# 逐对追加 /tmp/potato_vs_win/roster_pairs.csv。
# per-core 路数经 POTATO_PER_CORE_THREADS=12 显式对齐 Linux 口径（Linux 侧
# 由 taskset 0-11 使 available_parallelism()=12；Windows affinity 不改
# available_parallelism()，须实验台拓扑参数显式设定）。
# apex 对手方需 Windows 编译产物 apex_bench.exe（APEX_BIN 指定），缺失则报错退出。
set -euo pipefail

RIVAL="${1:?usage: ./run_roster_win.sh <actix|ntex|apex> <depth> [pairs]}"
DEPTH="${2:?depth}"
PAIRS="${3:-3}"

# Windows 原生无 mirrored 劫持，一律环回直连
BENCH_BIND_IP="${BENCH_BIND_IP:-127.0.0.1}"
export BENCH_BIND_IP

DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/target/release"
BINWIN=$(cygpath -w "$BIN")
OUT=/tmp/potato_vs_win/roster_pairs.csv
mkdir -p /tmp/potato_vs_win
[ -f "$OUT" ] || echo "ts,rival,depth,pair,p1,r1,r2,p2,ratio" >> "$OUT"

PORT_P=18081

# 核段隔离（对齐 Linux roster）：服务端 0-11，客户端 12-19
SRV_MASK=0xFFF
CLI_MASK=0xFF000

# 拓扑参数：与 Linux roster 的 export SERVE_THREADS=12 同机制（非 ultraspeed
# 开关；ultraspeed 已在 serve2 源码硬编码）
export SERVE_THREADS=12
export POTATO_PER_CORE_THREADS=12

# apex：C 微框架外部进程（端口写死 18088）
declare -A RPORT=( [actix]=18086 [ntex]=18083 [apex]=18088 )
declare -A RBIN=( [actix]=serve_actix [ntex]=serve_ntex [apex]=apex_bench )
APEX_BIN="${APEX_BIN:-$HOME/tmp/potato_vs/apex-bench/apex_bench.exe}"

[ -n "${RPORT[$RIVAL]:-}" ] || { echo "unknown rival: $RIVAL" >&2; exit 1; }
PORT_R="${RPORT[$RIVAL]}"
BIN_R="${RBIN[$RIVAL]}"

# Windows 进程清理助手：taskkill 双斜杠防 MSYS 路径转换
killx() { taskkill //F //IM "$1" >/dev/null 2>&1 || true; }

for b in serve2 "$BIN_R"; do
    killx "$b.exe"
done

for f in "$BIN/serve2.exe" "$BIN/bench2.exe"; do
    [ -f "$f" ] || { echo "missing $f, build first" >&2; exit 1; }
done
if [ "$RIVAL" = "apex" ]; then
    [ -f "$APEX_BIN" ] || { echo "missing $APEX_BIN (Windows 编译产物)" >&2; exit 1; }
else
    [ -f "$BIN/$BIN_R.exe" ] || { echo "missing $BIN/$BIN_R.exe" >&2; exit 1; }
fi

cleanup() {
    killx serve2.exe
    if [ "$RIVAL" = "apex" ]; then killx "$(basename "$APEX_BIN")"; else
        killx "$BIN_R.exe"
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

# 服务端：PowerShell 亲和启动（stdout 随 Hidden 窗丢弃）
start_potato() {
    powershell -NoProfile -Command "\$p = Start-Process -FilePath '$BINWIN\\serve2.exe' -ArgumentList 'potato','$PORT_P' -WorkingDirectory '$BINWIN' -WindowStyle Hidden -PassThru; \$p.ProcessorAffinity=[IntPtr]$SRV_MASK" >/dev/null
}

start_rival() {
    if [ "$RIVAL" = "apex" ]; then
        powershell -NoProfile -Command "\$p = Start-Process -FilePath '$(cygpath -w "$APEX_BIN")' -WorkingDirectory '$(cygpath -w "$(dirname "$APEX_BIN")")' -WindowStyle Hidden -PassThru; \$p.ProcessorAffinity=[IntPtr]$SRV_MASK" >/dev/null
    else
        powershell -NoProfile -Command "\$p = Start-Process -FilePath '$BINWIN\\$BIN_R.exe' -ArgumentList '$PORT_R' -WorkingDirectory '$BINWIN' -WindowStyle Hidden -PassThru; \$p.ProcessorAffinity=[IntPtr]$SRV_MASK" >/dev/null
    fi
}

# 客户端：亲和启动并等待退出，输出落临时文件取回
measure() {
    local port="$1" out tmpf tmpf_w
    tmpf="$BIN/qps_tmp_$$.txt"
    tmpf_w=$(cygpath -w "$tmpf")
    BENCH_THREADS=8 powershell -NoProfile -Command "\$p = Start-Process -FilePath '$BINWIN\\bench2.exe' -ArgumentList '$port','128','4','$DEPTH' -WorkingDirectory '$BINWIN' -NoNewWindow -PassThru -RedirectStandardOutput '$tmpf_w'; \$p.ProcessorAffinity=[IntPtr]$CLI_MASK; \$p.WaitForExit()" >/dev/null
    out=$(sed -n 's/^QPS //p' "$tmpf")
    rm -f "$tmpf"
    echo "$out"
}

# 预热（池/页缓存热身，不计入配对）
start_potato; wait_port "$PORT_P"
env BENCH_THREADS=8 "$BIN/bench2.exe" "$PORT_P" 128 3 8 >/dev/null
killx serve2.exe
sleep 0.3

ratios=()
for ((i = 1; i <= PAIRS; i++)); do
    start_potato; wait_port "$PORT_P"
    p1=$(measure "$PORT_P")
    killx serve2.exe
    sleep 0.3

    start_rival; wait_port "$PORT_R"
    r1=$(measure "$PORT_R")
    r2=$(measure "$PORT_R")
    if [ "$RIVAL" = "apex" ]; then killx "$(basename "$APEX_BIN")"; else
        killx "$BIN_R.exe"
    fi
    sleep 0.3

    start_potato; wait_port "$PORT_P"
    p2=$(measure "$PORT_P")
    killx serve2.exe
    sleep 0.3

    ratio=$(awk "BEGIN{printf \"%.4f\", ($r1 + $r2) / 2 / (($p1 + $p2) / 2)}")
    ts=$(date +%s)
    echo "$ts,$RIVAL,$DEPTH,$i,$p1,$r1,$r2,$p2,$ratio" >> "$OUT"
    ratios+=("$ratio")
    echo "pair $i: p1=$p1 r1=$r1 r2=$r2 p2=$p2 ratio=$ratio"
done

echo "done. $RIVAL depth=$DEPTH pair ratios: ${ratios[*]} (appended to $OUT)"
