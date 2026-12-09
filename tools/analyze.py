#!/usr/bin/env python3
"""analyze.py -- 分析一批采集，打印平坦度/收尾时间/晚到能量/二次隆起。

用法：
    python analyze.py <采集目录> <扫频目录> [--configs configs.json]

默认配置表覆盖 2026-12-08/09 那批数据。加 --json 输出机器可读结果。
"""
from __future__ import annotations

import argparse
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import numpy as np

from khaen_lab import dsp, io, metrics


def analyze_one(capture_path: str, sweep_dir: str) -> dict:
    recording = io.load_mono(capture_path)
    seconds = len(recording) / io.FS
    sweep = io.pick_sweep(sweep_dir, seconds)
    impulse = dsp.deconvolve(recording, sweep)
    return metrics.summary(impulse)


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="分析采集数据")
    ap.add_argument("capture_dir", help="包含 *_umik.raw 的目录")
    ap.add_argument("sweep_dir", help="包含 sweep_hi.npy / sweep_dec2.npy 的目录")
    ap.add_argument("--pattern", default="", help="只分析文件名含该子串的采集")
    ap.add_argument("--json", action="store_true", help="输出 JSON")
    args = ap.parse_args(argv)

    names = sorted(f for f in os.listdir(args.capture_dir)
                   if f.endswith("_umik.raw") and args.pattern in f)
    if not names:
        print("没有匹配的采集", file=sys.stderr)
        return 1

    rows = []
    for name in names:
        path = os.path.join(args.capture_dir, name)
        try:
            r = analyze_one(path, args.sweep_dir)
        except Exception as exc:                      # noqa: BLE001
            print("跳过 %s: %s" % (name, exc), file=sys.stderr)
            continue
        r["file"] = name.replace("_umik.raw", "")
        rows.append(r)

    if args.json:
        print(json.dumps(rows, ensure_ascii=False, indent=2))
        return 0

    print("%-26s %9s %9s %10s %s" % ("采集", "平坦度dB", "收尾ms", "晚到能量%", "二次隆起"))
    print("-" * 78)
    for r in rows:
        bump = r["second_bump"]
        bump_text = ("谷%.0fms→峰%.0fms 抬%.1fdB" % bump) if bump else "无"
        print("%-26s %9.2f %9.1f %10.1f %s"
              % (r["file"], r["flatness_b_db"], r["t10_ms"],
                 r["late_energy_pct"], bump_text))
    return 0


if __name__ == "__main__":
    sys.exit(main())
