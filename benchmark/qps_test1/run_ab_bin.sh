#!/usr/bin/env bash
# run_ab_bin.sh <BIN_NEW> <BIN_OLD> [pairs]
# 任意两个 serve2 二进制的同机紧邻 ABBA 配对（run_ab2.sh 的通用化）。
# N=<BIN_NEW> (18081)，O=<BIN_OLD> (18091)，每对 N O O N 四连测各 4s，
# 比率 = median(O)/median(N)，<1 = NEW 更快。结果 /tmp/potato_vs/ab_bin_pairs.csv
set -euo pipefail

# 核段可用环境变量覆盖（脏窗口隔离：把跑分段上移、低段留给桌面其他负载，
# 如 BENCH_SERVER_CPUS=20-31 BENCH_CLIENT_CPUS=12-19）；默认历史口径
SERVER_CPUS="${BENCH_SERVER_CPUS:-0-11}"
CLIENT_CPUS="${BENCH_CLIENT_CPUS:-12-19}"
# BENCH_NICE=1：跑分进程提 nice -20（需先在调用方 sudo -v 缓存凭据），
# 桌面同核负载（仿真/数据库等）不再抢占跑分线程；CFS 下跑分组权重最高。
NICE_PREFIX=()
if [[ "${BENCH_NICE:-0}" == "1" ]]; then
  sudo -n true || { echo "BENCH_NICE=1 needs cached sudo credentials (run: echo <pw> | sudo -S -v)" >&2; exit 1; }
  NICE_PREFIX=(sudo -n nice -n -20)
fi

DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/target/release"
LOGDIR=/tmp/potato_vs
export SERVE_THREADS=12
mkdir -p "$LOGDIR"
BIN_NEW="${1:?usage: $0 <bin-new> <bin-old> [pairs]}"
BIN_OLD="${2:?usage: $0 <bin-new> <bin-old> [pairs]}"
PAIRS="${3:-4}"
[ -x "$BIN/$BIN_NEW" ] || { echo "missing $BIN/$BIN_NEW" >&2; exit 1; }
[ -x "$BIN/$BIN_OLD" ] || { echo "missing $BIN/$BIN_OLD" >&2; exit 1; }

cleanup() { pkill -x "$BIN_NEW" 2>/dev/null || true; pkill -x "$BIN_OLD" 2>/dev/null || true; }
trap cleanup EXIT
pkill -x "$BIN_NEW" 2>/dev/null || true
pkill -x "$BIN_OLD" 2>/dev/null || true
sleep 1

"${NICE_PREFIX[@]}" taskset -c "$SERVER_CPUS" env ${SERVER_ENV:-} ${SERVER_ENV_NEW:-} "$BIN/$BIN_NEW" potato 18081 > "$LOGDIR/ab_new.log" 2>&1 &
"${NICE_PREFIX[@]}" taskset -c "$SERVER_CPUS" env ${SERVER_ENV:-} ${SERVER_ENV_OLD:-} "$BIN/$BIN_OLD" potato 18091 > "$LOGDIR/ab_old.log" 2>&1 &
for i in $(seq 1 60); do
  if ss -tln | grep -q ':18081 ' && ss -tln | grep -q ':18091 '; then break; fi
  sleep 0.5
done

# BENCH_PATH：可选请求路径（默认 /hello；/pipe = potato 普通管线通道）
BENCH_PATH="${BENCH_PATH:-/hello}"
b() { "${NICE_PREFIX[@]}" taskset -c "$CLIENT_CPUS" env BENCH_THREADS=8 "$BIN/bench2" "$1" 128 4 "$2" "$BENCH_PATH" | sed -n 's/^QPS //p'; }

# 预热（池/页缓存热身，不计入配对）
for p in 18081 18091; do "${NICE_PREFIX[@]}" taskset -c "$CLIENT_CPUS" env BENCH_THREADS=8 "$BIN/bench2" "$p" 128 3 8 >/dev/null; done

CSV="$LOGDIR/ab_bin_pairs.csv"
echo "depth,pair,n1,o1,o2,n2" > "$CSV"
for depth in 1 8; do
  for pair in $(seq 1 "$PAIRS"); do
    n1=$(b 18081 "$depth"); o1=$(b 18091 "$depth"); o2=$(b 18091 "$depth"); n2=$(b 18081 "$depth")
    echo "$depth,$pair,$n1,$o1,$o2,$n2" | tee -a "$CSV"
  done
done
cleanup
sleep 1

python3 - "$CSV" <<'PYEOF'
import csv, statistics, sys
rows = list(csv.DictReader(open(sys.argv[1])))
for depth in ('1', '8'):
    sub = [x for x in rows if x['depth'] == depth]
    stats = []
    for r in sub:
        nm = statistics.median((float(r['n1']), float(r['n2'])))
        om = statistics.median((float(r['o1']), float(r['o2'])))
        stats.append((r['pair'], om / nm, nm, om, float(r['n1']), float(r['n2']), float(r['o1']), float(r['o2'])))
    clean = [s for s in stats if max(s[4], s[5]) / min(s[4], s[5]) <= 1.2 and max(s[6], s[7]) / min(s[6], s[7]) <= 1.2]
    if clean:
        ref = statistics.median([min(s[2], s[3]) for s in clean])
        clean = [s for s in clean if min(s[2], s[3]) >= 0.6 * ref and min(s[2], s[3]) >= 0.6 * ref]
    med = statistics.median([s[1] for s in clean]) if clean else float('nan')
    detail = ' '.join(f"#{s[0]}:{s[1]:.3f}" for s in stats)
    print(f"depth={depth}: per-pair old/new {detail}")
    print(f"depth={depth}: clean={len(clean)}/{len(stats)} median(old/new)={med:.4f}"
          + (f" -> new {'+' if med < 1 else ''}{(1 / med - 1) * 100:.1f}% vs old" if clean else ""))
PYEOF
