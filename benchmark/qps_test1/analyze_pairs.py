#!/usr/bin/env python3
"""analyze_pairs.py — 读 /tmp/potato_vs/pairs.csv，按 (rival, depth) 分组。

剔除两类坏对：
- 污染对：potato 两端点 p1/p2 相对差 >20%（测量环境不稳）；
- 崩盘对：两端点差 <=20% 但 p1、p2 绝对值双双 < 0.6x 组内干净中位
  （potato 一致地崩，整对作废）。

输出各组分对中位比率与样本数。
"""

import csv
import statistics
import sys
from collections import defaultdict

CSV_PATH = sys.argv[1] if len(sys.argv) > 1 else "/tmp/potato_vs/pairs.csv"
POLLUTION_SPREAD = 0.20
CRASH_FACTOR = 0.6


def load_rows(path):
    with open(path, newline="") as f:
        return list(csv.DictReader(f))


def endpoints(r):
    return float(r["p1"]), float(r["p2"]), float(r["r1"]), float(r["r2"])


def potato_median(rows):
    values = []
    for r in rows:
        p1, p2, _, _ = endpoints(r)
        values.extend((p1, p2))
    return statistics.median(values) if values else float("nan")


def main():
    rows = load_rows(CSV_PATH)
    groups = defaultdict(list)
    for r in rows:
        groups[(r["rival"], r["depth"])].append(r)

    print(f"csv={CSV_PATH} rows={len(rows)} groups={len(groups)}")
    for (rival, depth), rs in sorted(groups.items(), key=lambda kv: (kv[0][0], float(kv[0][1]))):
        # 第一轮：剔污染对（potato 两端点相对差 >20%）
        clean = []
        for r in rs:
            p1, p2, _, _ = endpoints(r)
            mean = (p1 + p2) / 2
            spread = abs(p1 - p2) / mean if mean else float("inf")
            if spread <= POLLUTION_SPREAD:
                clean.append(r)
        # 第二轮：剔崩盘对（双双 < 0.6x 干净中位）
        med = potato_median(clean)
        final = []
        for r in clean:
            p1, p2, _, _ = endpoints(r)
            if not (p1 < CRASH_FACTOR * med and p2 < CRASH_FACTOR * med):
                final.append(r)
        final_med = potato_median(final)
        ratios = []
        for r in final:
            p1, p2, r1, r2 = endpoints(r)
            pmed = (p1 + p2) / 2
            rmed = (r1 + r2) / 2
            ratios.append(rmed / pmed if pmed else float("nan"))
        ratio_med = statistics.median(ratios) if ratios else float("nan")
        print(
            f"rival={rival:<6} depth={depth:<3} "
            f"pairs={len(rs):<3} clean={len(final):<3} "
            f"potato_median={final_med:.0f} "
            f"ratio_median={ratio_med:.4f}"
        )


if __name__ == "__main__":
    main()
