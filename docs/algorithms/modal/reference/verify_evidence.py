#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
verify_evidence.py -- 用 evidence/ 里的 CSV 独立复核 SUMMARY/MIMO 文档里的头部数字。

不读原始 WAV/RAW（那些是设备上的一次性文件），只读随仓库提交的频带电平摘要：
  reference/MIMO-SINGLEPOINT-2026-12-05-bands.csv   (config, band, level)
  reference/MIMO-SINGLEPOINT-2026-12-05-summary.csv (config, spread)

它做两件事：
  1. 从 bands.csv 重新按 p95-p5 算每个 config 的散布，并与 summary.csv 里记的值比对（≤0.05 dB）；
  2. 检查结论级断言（改善幅度、重复性、被否方案确实更差）。

用法：
    python verify_evidence.py            # 打印表 + PASS/FAIL，全部通过退出码 0
    python verify_evidence.py -v         # 额外打印每个 config 的 11 个频带

注意：这里只覆盖 1/3-oct 口径（bands.csv 存的是 11 个带电平）。1 Hz 口径需要原始复频响，
不在仓库里；文档中 1 Hz 列的复现需要设备上的 RAW 文件，属 NOT_RUN。
"""

from __future__ import annotations

import csv
import os
import sys

import numpy as np

HERE = os.path.dirname(os.path.abspath(__file__))
# CSV 与本脚本同目录（reference/）。khaen 的 .gitignore 忽略所有 evidence/，所以摘要不放那里。
BANDS_CSV = os.path.join(HERE, "MIMO-SINGLEPOINT-2026-12-05-bands.csv")
SUM_CSV = os.path.join(HERE, "MIMO-SINGLEPOINT-2026-12-05-summary.csv")

TOL_SPREAD = 0.05          # 重算与记录值允许差
FLAT_EXPECT = 12.09
REC_EXPECT = 3.93
MIN_IMPROVEMENT = 6.0      # 目标量级是 2-3 dB，这里要求远高于它
MAX_REPEAT_SPREAD = 0.10


def load_bands():
    per = {}
    with open(BANDS_CSV, newline="", encoding="utf-8") as f:
        for row in csv.DictReader(f):
            per.setdefault(row["config"], []).append((float(row["band_hz"]), float(row["level_db_rel_mean"])))
    return {k: sorted(v) for k, v in per.items()}


def load_summary():
    with open(SUM_CSV, newline="", encoding="utf-8") as f:
        return {r["config"]: r for r in csv.DictReader(f)}


def spread(levels):
    v = np.asarray([x for _, x in levels], dtype=float)
    p5, p95 = np.percentile(v, [5.0, 95.0])
    return float(p95 - p5), int(v.size)


def main(argv):
    verbose = "-v" in argv
    per = load_bands()
    summ = load_summary()
    fails = []

    print("%-22s %10s %10s  %s" % ("config", "recomputed", "recorded", "note"))
    for name, rec in summ.items():
        if name not in per:
            fails.append("missing band rows for %r" % name)
            continue
        sp, n = spread(per[name])
        want = float(rec["spread_third_oct_db"])
        ok = abs(sp - want) <= TOL_SPREAD
        if not ok:
            fails.append("%s: recomputed %.3f != recorded %.3f" % (name, sp, want))
        print("%-22s %10.3f %10.3f  %s" % (name, sp, want, "ok" if ok else "MISMATCH"))
        if verbose:
            print("      bands: " + " ".join("%g:%.1f" % (b, l) for b, l in per[name]))

    print()
    rec_sp = float(summ["mimo16k+c1"]["spread_third_oct_db"])
    flat_sp = float(summ["flat"]["spread_third_oct_db"])

    def check(label, cond, detail):
        print("[%s] %s -- %s" % ("PASS" if cond else "FAIL", label, detail))
        if not cond:
            fails.append("%s: %s" % (label, detail))

    check("flat band spread", abs(flat_sp - FLAT_EXPECT) <= 0.1, "%.2f dB (doc %.2f)" % (flat_sp, FLAT_EXPECT))
    check("recommended spread", abs(rec_sp - REC_EXPECT) <= 0.1, "%.2f dB (doc %.2f)" % (rec_sp, REC_EXPECT))
    check("improvement far above 2-3 dB", (flat_sp - rec_sp) >= MIN_IMPROVEMENT,
          "%.2f dB" % (flat_sp - rec_sp))

    reps = [float(summ[k]["spread_third_oct_db"]) for k in ("mimo16k+c1", "mimo16k+c1_rep2", "mimo16k+c1_rep3")]
    check("repeatability", (max(reps) - min(reps)) <= MAX_REPEAT_SPREAD,
          "%s -> range %.2f dB" % (reps, max(reps) - min(reps)))

    rejected = [k for k in summ if summ[k]["note"].startswith("被否")]
    worse = all(float(summ[k]["spread_third_oct_db"]) > rec_sp for k in rejected)
    check("all rejected options worse than recommended", worse,
          "%d options, min %.2f dB" % (len(rejected), min(float(summ[k]["spread_third_oct_db"]) for k in rejected)))

    print()
    if fails:
        print("FAILED (%d):" % len(fails))
        for f in fails:
            print("  - " + f)
        return 1
    print("ALL CHECKS PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))