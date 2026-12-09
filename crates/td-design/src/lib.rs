//! 时域参数化 MIMO 低频控制器设计（离线；纯 numpy/scipy 原型的 Rust 重写）。
//!
//! # 问题
//!
//! 把控制器直接写成 `(l, L)` 的**时域 FIR 抽头** `c`（L = 支持长度，单位采样）。
//! 频域响应 `G_l(k) = rfft(c_l, N)_k` 是 `c` 的**线性函数**（N = fs/df，与实测 fq 网格
//! 对齐，零插值）。于是
//!
//! `J(c) = sum_p sum_{k in idx} | sum_l Hc[p,l,k] G_l(k) - d_p(k) |^2   [拟合]`
//! `      + lam * sum_l sum_{k in all} s2(k) W2(k) |G_l(k)|^2         [正则]`
//! `      + sum_l sum_n wt(n) c_l(n)^2                                [可选时域惩罚]`
//!
//! 对 `c` 是标准二次型 → 正规方程 `A c = b`，A 自伴正定，CG 解。
//! 每次迭代 7 次 rfft + 7 次 irfft（O(N log N)），不构造矩阵。
//!
//! # 关键：**时域长度不是约束，是参数化本身**
//!
//! `c` 只有 L 个抽头，解不可能有 L 采样之后的能量；没有投影、没有交替投影、不会振荡。
//! 这是与 ADMM 那一路（频域解 + 支撑约束）最本质的区别。
//!
//! # 与 `design()` 的关系
//!
//! 目标 d、目标幅度 A、mask、W2、s2 标度、lam 的含义**全部照 `mimo-controller::design`**；
//! 唯一差别：`design()` 对时域长度没有任何约束（g 逐 bin 自由），这里 c 被限制成 L 个抽头。
//! `design()` 的带外处理是「g 乘 mask 硬切 0」；本式没有硬切，
//! 用 `W2 = (1/mask)^2`（mask 地板 1e-3 → W2 上限 1e6）把带外压到可忽略。
//! **正则项必须覆盖全部 bin**，否则带外无约束（踩过）。
//!
//! 当 `L = N` 时，收敛解逐 bin 等于 `design()` 的闭式解 —— 自检 T3 验证。
//!
//! # 半谱的 DC / Nyquist 因子
//!
//! 半谱约定（每个正频 bin 权重 1）下，`irfft` 对 DC 与 Nyquist 少算了因子 2，梯度必须补：
//! `dJ/dc = N*irfft(X) + X_0 + X_{N/2}*(-1)^n`。
//! 这个补正不是可选的：不补，梯度在 DC/Nyquist 上差一倍，CG 会收敛到错的极值点
//! （原型用 `dbg_grad.py` 与稠密矩阵梯度对到 1e-15 才确认）。

pub mod ruler;

pub use ruler::{cg_solve, solve_with_gain_cap, CgInfo, CgSolution, LamScanRow, TDSystem};

/// 默认采样率 [Hz]。
pub const FS_DEFAULT: f64 = 48_000.0;

/// 复数的极简表示（避免为一个设计器引入 num-complex）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct C64 {
    /// 实部。
    pub re: f64,
    /// 虚部。
    pub im: f64,
}

impl C64 {
    /// 构造。
    pub const fn new(re: f64, im: f64) -> Self {
        Self { re, im }
    }

    /// 模。
    pub fn norm(self) -> f64 {
        self.re.hypot(self.im)
    }

    /// 模平方。
    pub fn norm_sqr(self) -> f64 {
        self.re * self.re + self.im * self.im
    }
}
