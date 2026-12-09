#!/usr/bin/env python3
"""自检：确认 khaen_lab 能复现已发表的数字。

整理工具的真正验收标准不是「能跑」，而是「结果和之前发布的一致」。
这里每一条都对应 docs/algorithms/modal/ 下一篇文档里的数字。

**重要警告（2026-12-09 自检发现）**
=====================================
「收尾时间 t(-10)」对带限方式极度敏感。同一个物理配置（不处理），实测：
    硬切 50-200 Hz -> 64 ms     FIR 2049 点 -> 37 ms
    FIR 8193 点    -> 49 ms     FIR 32769 点 -> 59 ms
    窄带 60-160 Hz -> 44 ms
跨度 25-64 ms。原因是带通越窄、滤波器振铃越慢，而 t10 量到的正是振铃。

因此：
  * t10 只能**在同一方法、同一种采集**内横向比较，不能跨方法/跨采集比；
  * 绝对值不要写进结论，只有大差异（>20 ms）才可信；
  * 平坦度 B 和晚到能量对方法不敏感，可以放心用。
本包统一用「FIR 8193 点时域线性带限」，并在结果里注明。

运行：python tools/tests/test_khaen_lab.py
"""
from __future__ import annotations

import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

from khaen_lab import dsp, io, metrics, qc  # noqa: E402

DATA = os.environ.get("KHAEN_DATA", r"C:/WorkSpace/Audio/tmp/_lead")

# (采集文件, 时长类型, 期望B, 期望晚到能量%)
# 注意：B 和晚到能量来自**不同的采集**（B 用 8-9 秒短采集，晚到能量用 17 秒长尾采集），
# 2026-12-09 自检发现原先混在一行里是错的，这里分开列。
KNOWN_FLATNESS = [
    ("len_out/A0_flat3_r0", 10.37, "无处理（LENGTH-TRADEOFF 基线）"),
    ("len_out/A0_flat3_r1", 10.39, "无处理 第二次"),
    ("len_out/A1_noc1_r0", 4.30, "1024 点 21 ms"),
    ("len_out/A2_noc1_r1", 4.67, "2048 点 43 ms"),
    ("len_out/H2_c1min_r0", 7.45, "1024 点 + 公共修正"),
    ("len_out/G2_c1min_r0", 4.10, "2048 点 + 公共修正"),
]
KNOWN_LATE = [
    ("dec_out/D0_flat_r1", 1.7, "无处理（METRICS §9）"),
    ("len_out/A1_noc1d_r0", 2.0, "1024 点 21 ms"),
    ("dec8b_out/E4_noc1_r0", 5.5, "4096 点 85 ms"),
    ("dec8b_out/E16_noc1_r0", 27.9, "16384 点 341 ms"),
]
TOL_B = 0.15
TOL_LATE = 0.6


def _load(rel):
    recording = io.load_mono(os.path.join(DATA, rel + "_umik.raw"))
    sweep = io.pick_sweep(DATA, len(recording) / io.FS)
    return dsp.deconvolve(recording, sweep)


def test_flatness() -> int:
    failures = 0
    print("%-26s %8s %8s  %s" % ("采集", "本次B", "已发布", "说明"))
    print("-" * 72)
    for rel, want, note in KNOWN_FLATNESS:
        path = os.path.join(DATA, rel + "_umik.raw")
        if not os.path.exists(path):
            print("%-26s 跳过（文件不存在）" % rel)
            continue
        got = metrics.flatness_b(_load(rel))
        ok = abs(got - want) <= TOL_B
        failures += 0 if ok else 1
        print("%-26s %8.2f %8.2f  %s %s"
              % (rel, got, want, "OK" if ok else "FAIL", note))
    return failures


def test_late_energy() -> int:
    failures = 0
    print()
    print("%-26s %9s %9s  %s" % ("采集", "本次晚到%", "已发布%", "说明"))
    print("-" * 72)
    for rel, want, note in KNOWN_LATE:
        path = os.path.join(DATA, rel + "_umik.raw")
        if not os.path.exists(path):
            print("%-26s 跳过（文件不存在）" % rel)
            continue
        got = metrics.late_energy_fraction(_load(rel))
        ok = abs(got - want) <= TOL_LATE
        failures += 0 if ok else 1
        print("%-26s %9.1f %9.1f  %s %s"
              % (rel, got, want, "OK" if ok else "FAIL", note))
    return failures


def test_t10_ordering() -> int:
    """t10 只验证「大小关系」，不验证绝对值。

    已发布的结论是：短滤波器与不处理相当，长滤波器显著变长。
    这个大小关系必须在两种带限方法下都成立。
    """
    print()
    print("=== t10 大小关系（只验排序，不验绝对值）===")
    groups = [("dec_out/D0_flat_r1", "len_out/A1_noc1d_r0", "len_out/A2_noc1d_r0"),
              ("dec8b_out/E4_noc1_r0", "dec8b_out/E16_noc1_r0")]
    failures = 0
    print("21 ms 档 vs 不处理：应当相差不大（< 20 ms）")
    short = [_load(r) for r in groups[0]]
    vals = [metrics.t10_ms(h) for h in short]
    spread = max(vals) - min(vals)
    ok = spread < 20
    print("  不处理 %.0f / 1024点 %.0f / 2048点 %.0f ms  跨度 %.0f ms %s"
          % (*vals, spread, "OK" if ok else "FAIL"))
    failures += 0 if ok else 1

    print("85 ms vs 341 ms：341 应当明显更长（> 2 倍）")
    a = metrics.t10_ms(_load(groups[1][0]))
    b = metrics.t10_ms(_load(groups[1][1]))
    ok = b > 2 * a
    print("  85ms %.0f ms  341ms %.0f ms  比值 %.1f  %s"
          % (a, b, b / a, "OK" if ok else "FAIL"))
    failures += 0 if ok else 1
    return failures


def test_qc() -> int:
    print()
    print("=== QC 拦截能力 ===")
    failures = 0
    bad = os.path.join(DATA, "ver_out/X1536_noc1_r0_umik.raw")
    good = os.path.join(DATA, "ver_out/X1536_noc1_r1_umik.raw")
    if os.path.exists(bad):
        r = qc.check_capture(io.load_mono(bad), 2.0, 9.0, ref_peak=0.50)
        ok = not r.ok
        failures += 0 if ok else 1
        print("  坏采集（起振晚264ms/峰值减半）-> %s %s" % (r, "OK" if ok else "FAIL"))
    if os.path.exists(good):
        r = qc.check_capture(io.load_mono(good), 2.0, 9.0, ref_peak=0.50)
        ok = r.ok
        failures += 0 if ok else 1
        print("  好采集 -> %s %s" % (r, "OK" if ok else "FAIL"))
    return failures




def test_no_folding() -> int:
    """回归测试：设计器不许再产生循环折叠造成的假鼓包。

    详见 docs/algorithms/modal/BUMP-ROOT-CAUSE-2026-12-09.md。
    判据：341 ms 那档，150-350 ms 的能量占比**最大值**必须 < 5%。
    折叠版：最大 49.2%、平均 33.3%；截断版：最大 4.0%、平均 1.9%。
    用最大值而不是单通道：不同通道残余差别很大（通道2剩4.0%，通道0剩0.9%），
    拿单通道的数报整体会低估。
    """
    print()
    print("=== 循环折叠回归测试 ===")
    bench = os.path.join(DATA, "bench")
    if bench not in sys.path:
        sys.path.insert(0, bench)
    try:
        import pipeline_v2 as P
    except Exception as exc:                        # noqa: BLE001
        print("  跳过（无法导入 pipeline_v2: %s）" % exc)
        return 0

    plant = os.path.join(DATA, "H_seq.npz")
    if not os.path.exists(plant):
        print("  跳过（传递函数文件不存在）")
        return 0

    _, fq, Hc, delta, _, _ = P.load_plant(plant)
    failures = 0
    for taps, limit in ((16384, 5.0), (8192, 2.0)):
        irs, _ = P.design_mimo(fq, Hc, delta, d0_ms=5.0, taps=taps, truncate=True)
        lateness = []
        for s in range(irs.shape[0]):
            e = irs[s] ** 2
            span = int(0.15 * 48000), int(0.35 * 48000)
            lateness.append(100 * e[span[0]:span[1]].sum() / e.sum())
        worst = max(lateness)
        ok = worst < limit
        failures += 0 if ok else 1
        print("  %d 点：150-350ms 最大能量占比 %.1f%%（上限 %.0f%%）%s"
              % (taps, worst, limit, "OK" if ok else "FAIL"))
    return failures

def main() -> int:
    print("=== 1. 平坦度 B（对方法不敏感，验证绝对值）===")
    f = test_flatness()
    print()
    print("=== 2. 晚到能量（对方法不敏感，验证绝对值）===")
    f += test_late_energy()
    f += test_t10_ordering()
    f += test_qc()
    f += test_no_folding()
    print()
    print("失败 %d 项" % f)
    return 0 if f == 0 else 1


if __name__ == "__main__":
    sys.exit(main())