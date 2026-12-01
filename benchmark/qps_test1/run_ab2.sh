#!/usr/bin/env bash
# run_ab2.sh — 新旧 potato 同机紧邻 ABBA 配对（优化前后二进制对比专用）
# N=优化版 serve2 (18081)，O=基线快照 serve2_047 (18091)
# 每对 = N O O N 四连测各 4s，比率 = median(O)/median(N)，默认 4 对
# 结果 /tmp/potato_vs/ab_pairs.csv，末尾打脏对剔除后的中位汇总
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/target/release"
LOGDIR=/tmp/potato_vs
export SERVE_THREADS=12
mkdir -p "$LOGDIR"
PAIRS="${1:-4}"

pkill -x serve2 2>/dev/null || true; pkill -x serve2_047 2>/dev/null || true; sleep 1
taskset -c 0-11 "$BIN/serve2" potato 18081 > "$LOGDIR/ab_new.log" 2>&1 &
taskset -c 0-11 "$BIN/serve2_047" potato 18091 > "$LOGDIR/ab_old.log" 2>&1 &
for i in $(seq 1 60); do
  if ss -tln | grep -q ':18081 ' && ss -tln | grep -q ':18091 '; then break; fi
  sleep 0.5
done

b() { taskset -c 12-19 env BENCH_THREADS=8 "$BIN/bench2" "$1" 128 4 "$2" | sed -n 's/^QPS //p'; }

# 预热（JIT/池/页缓存热身，不计入配对）
for p in 18081 18091; do taskset -c 12-19 env BENCH_THREADS=8 "$BIN/bench2" "$p" 128 3 8 >/dev/null; done

CSV="$LOGDIR/ab_pairs.csv"
echo "depth,pair,n1,o1,o2,n2" > "$CSV"
for depth in 1 8; do
  for pair in $(seq 1 "$PAIRS"); do
    n1=$(b 18081 "$depth"); o1=$(b 18091 "$depth"); o2=$(b 18091 "$depth"); n2=$(b 18081 "$depth")
    echo "$depth,$pair,$n1,$o1,$o2,$n2" | tee -a "$CSV"
  done
done
pkill -x serve2 2>/dev/null || true
pkill -x serve2_047 2>/dev/null || true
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
    # 脏对剔除：端点差 >20%（污染对）；随后绝对值塌方对（两端点中位 < 0.6×干净中位）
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
