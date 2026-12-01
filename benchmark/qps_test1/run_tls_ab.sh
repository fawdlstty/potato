#!/usr/bin/env bash
# run_tls_ab.sh — 同二进制 env 开关 ABBA：每核拓扑（方案A）在 https 入口
# 的收益。N=per-core（POTATO_PER_CORE=1，18083），O=共享拓扑（18084），
# 两侧均为 serve2 potato-tls。每对 = N O O N 四连测各 4s，d1/d8 分测，
# 脏对剔除取中位。结果 /tmp/potato_vs/tls_pairs.csv。
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/target/release"
LOGDIR=/tmp/potato_vs
export SERVE_THREADS=12
mkdir -p "$LOGDIR"
PAIRS="${1:-4}"

# bench2 TLS 模式需要 serve2 potato-tls 先生成证书（/tmp/potato_tls_bench/）
pkill -x serve2 2>/dev/null || true; sleep 1
taskset -c 0-11 env POTATO_PER_CORE=1 POTATO_PER_CORE_THREADS=12 "$BIN/serve2" potato-tls 18083 > "$LOGDIR/tls_percore.log" 2>&1 &
taskset -c 0-11 "$BIN/serve2" potato-tls 18084 > "$LOGDIR/tls_shared.log" 2>&1 &
ready=0
for i in $(seq 1 60); do
  if curl -sk -o /dev/null --max-time 1 https://127.0.0.1:18083/hello \
     && curl -sk -o /dev/null --max-time 1 https://127.0.0.1:18084/hello; then
    ready=1; break
  fi
  sleep 0.5
done
[ "$ready" = 1 ] || { echo "tls servers not ready, check $LOGDIR/tls_*.log" >&2; exit 1; }

b() { taskset -c 12-19 env BENCH_THREADS=8 BENCH_TLS=1 "$BIN/bench2" "$1" 128 4 "$2" | sed -n 's/^QPS //p'; }

# 预热（池/页缓存/TLS 会话热身，不计入配对）
for p in 18083 18084; do taskset -c 12-19 env BENCH_THREADS=8 BENCH_TLS=1 "$BIN/bench2" "$p" 128 3 8 >/dev/null; done

CSV="$LOGDIR/tls_pairs.csv"
echo "depth,pair,n1,o1,o2,n2" > "$CSV"
for depth in 1 8; do
  for pair in $(seq 1 "$PAIRS"); do
    n1=$(b 18083 "$depth"); o1=$(b 18084 "$depth"); o2=$(b 18084 "$depth"); n2=$(b 18083 "$depth")
    echo "$depth,$pair,$n1,$o1,$o2,$n2" | tee -a "$CSV"
  done
done
pkill -x serve2 2>/dev/null || true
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
    print(f"depth={depth}: per-pair shared/percore {detail}")
    print(f"depth={depth}: clean={len(clean)}/{len(stats)} median(shared/percore)={med:.4f}"
          + (f" -> percore {'+' if med < 1 else ''}{(1 / med - 1) * 100:.1f}% vs shared" if clean else ""))
PYEOF
