#!/usr/bin/env bash
# run_micro_ab.sh <BIN_NEW> <BIN_OLD> [rounds] — 微基准 A/B 同窗紧邻交替
# 每轮 N O O N 各 1 次（绑 CLIENT_CPUS 单核 + nice -20），stage ns/iter 取
# 各自中位，比率 = median(old)/median(new)，<1 = NEW 更快（正增益）。
set -euo pipefail

CLIENT_CPUS="${BENCH_CLIENT_CPUS:-31}"
ROUNDS="${3:-5}"
BIN_NEW="${1:?usage: $0 <bin-new> <bin-old> [rounds]}"
BIN_OLD="${2:?usage: $0 <bin-new> <bin-old> [rounds]}"
DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/target/release"
NICE=()
if [[ "${BENCH_NICE:-0}" == "1" ]]; then
  sudo -n true || { echo "BENCH_NICE=1 needs cached sudo credentials" >&2; exit 1; }
  NICE=(sudo -n nice -n -20)
fi
[ -x "$BIN/$BIN_NEW" ] || { echo "missing $BIN/$BIN_NEW" >&2; exit 1; }
[ -x "$BIN/$BIN_OLD" ] || { echo "missing $BIN/$BIN_OLD" >&2; exit 1; }

run() { "${NICE[@]}" taskset -c "$CLIENT_CPUS" "$BIN/$1" "$2" \
  | awk -v s="$3" '$1 == "STAGE" && $2 == s { print $3; print $4 }'; }

CSV=/tmp/potato_vs/micro_pairs.csv
mkdir -p /tmp/potato_vs
echo "stage,round,n1,o1,o2,n2" > "$CSV"
# 暖机轮（不计入配对）：页缓存/分支预测/频率稳定
run "$BIN_NEW" 200000 resp >/dev/null
run "$BIN_OLD" 200000 resp >/dev/null
for round in $(seq 1 "$ROUNDS"); do
  for stage in resp parse; do
    n1=$(run "$BIN_NEW" 200000 "$stage" | paste -sd+ | bc)
    o1=$(run "$BIN_OLD" 200000 "$stage" | paste -sd+ | bc)
    o2=$(run "$BIN_OLD" 200000 "$stage" | paste -sd+ | bc)
    n2=$(run "$BIN_NEW" 200000 "$stage" | paste -sd+ | bc)
    echo "$stage,$round,$n1,$o1,$o2,$n2" | tee -a "$CSV"
  done
done

python3 - "$CSV" <<'PYEOF'
import csv, statistics, sys
rows = list(csv.DictReader(open(sys.argv[1])))
for stage in sorted({r['stage'] for r in rows}):
    stats = []
    for r in (x for x in rows if x['stage'] == stage):
        nm = statistics.median((float(r['n1']), float(r['n2'])))
        om = statistics.median((float(r['o1']), float(r['o2'])))
        stats.append((r['round'], om / nm, nm, om))
    med = statistics.median([s[1] for s in stats])
    print(f"stage={stage}: per-round old/new {' '.join(f'#{s[0]}:{s[1]:.4f}' for s in stats)}"
          f" median(old/new)={med:.4f} -> new {'+' if med < 1 else ''}{(1 / med - 1) * 100:.1f}%"
          f" (new {stats[0][2]:.1f}ns old {stats[0][3]:.1f}ns)")
PYEOF
