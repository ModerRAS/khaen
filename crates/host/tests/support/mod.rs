//! 测试共享件：**现场到达形态模型**（T343 的造流器；T347 的 ASRC 场景复用同一份）。
//!
//! 为什么放在 `tests/support/`：`tests/` 下每个顶层 `.rs` 是一个**独立测试 crate**，文件之间
//! 不能互相 `use`。原路径（T343）与 ASRC 路径（T347）必须用**同一个**到达模型，否则两条判据
//! （「同一到达序列 + 10 ms 缓冲 ⇒ 0 underrun」）没法对照，所以模型抽到这里，两边各自
//! `mod support;` 编译一份（子目录里的文件不会被当成独立测试目标）。

/// 现场到达形态模型（可复现、无外部依赖）。
///
/// 标称发送间隔严格 2 ms（500 pps）；到达延迟 = 一个有界的「尖峰 + 衰减」过程（网络/收包
/// 路径的排队延迟），因此：
/// - 平均到达间隔严格 2.000 ms（延迟过程有界 ⇒ 长期 Δdelay = 0）；
/// - 单次到达间隔最大 2 ms + 4.538 ms = **6.538 ms**（现场实测最大值，且没有 >8 ms 的洞）；
/// - 6% 的包带 0.4–1.45 ms 小尖峰（对应现场 p95 3.111 / p99 3.451 ms）；
/// - 每 25000 个包左右一个 2.538–4.538 ms 大尖峰（对应现场 29661 包里只出现一次的
///   max 6.538 ms —— 极值必须罕见，否则模型就不是现场了）；
/// - 尖峰之后按 7/8 衰减：接下来几个包间隔 < 2 ms（接收侧成串到达），这正是现场
///   「平均 500 pps」与「p50 略高于 2 ms」并存的形态。
///
/// 媒体速率 +0.2 ppm（发送端没有快慢）在 5 分钟里只累积约 3 帧（<1% 缓冲），这里不建模。
pub struct FieldArrival {
    state: u64,
    rng: u64,
}

impl FieldArrival {
    /// 固定种子：两条路径（原路径 / ASRC）跑的是**同一条**到达序列。
    pub fn new() -> Self {
        Self {
            state: 0,
            rng: 0x9e37_79b9_7f4a_7c15,
        }
    }

    fn next_u64(&mut self) -> u64 {
        // xorshift64*：确定性、无依赖。
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// 下一个到达间隔（ns）：2 ms + Δdelay，Δ ∈ [-2 ms, +4.538 ms]，且延迟有界。
    pub fn next_gap_ns(&mut self) -> u64 {
        const NOMINAL_NS: i64 = 2_000_000;
        const MAX_EXTRA_NS: u64 = 4_538_000;
        let roll = self.next_f64();
        let spike = if roll < 0.00004 {
            // 每 25000 包一次的大尖峰：对应现场 max 6.538 ms（29661 包出现 1 次）。
            2_538_000 + (self.next_f64() * 2_000_000.0) as u64
        } else if roll < 0.06004 {
            // 6% 小尖峰：对应现场 p95 3.111 / p99 3.451 ms。
            900_000 + (self.next_f64() * 550_000.0) as u64
        } else {
            0
        };
        let decayed = self.state * 7 / 8;
        let target = (decayed + spike).min(MAX_EXTRA_NS);
        let delta = target as i64 - self.state as i64;
        self.state = target;
        let gap = NOMINAL_NS + delta;
        u64::try_from(gap.max(200_000)).expect("gap")
    }
}

impl Default for FieldArrival {
    fn default() -> Self {
        Self::new()
    }
}
