//! 低频 MIMO 控制器设计（离线）：l×1 MIMO、逐频点闭式解、增益上限 λ 扫描、FIR 实现、留出点协议。
//!
//! # 为什么有这个 crate
//!
//! 原型在 `tmp/_lead/mimo/design.py`：这是「今天仍被多个脚本 import」的设计器，
//! 口径（目标 d、mask、W、λ 标度、增益上限规则）是所有实验的共同基准。
//! 改成 Rust 之后，其它设计器（时域参数化、ADMM、增益预算）都从这里取同一套词汇，
//! 不再各自复制一份 `make_mask` —— 复制过的口径一定会漂移。
//!
//! # 问题形式（照 Brännmark/Bahne/Ahlén, IEEE TASLP 21(6):1201-1216, 2013 定的）
//!
//! `H(f)` 是 p×l 复数（p = 测量点，l = 喇叭）—— MIMO 指 plant，不是控制器；
//! `g(f)` 是 l×1 复数（**单输入**、每喇叭一只 FIR）。逐频点最小化：
//!
//! `min_g || V (H g - d) ||^2 + lam || W g ||^2`
//!
//! 闭式解 `g = (H^H V^H V H + lam W^H W)^(-1) H^H V^H d`。默认 `V = I`。
//!
//! 目标 `d_i(f) = A * exp(-j 2 pi f (d0 + Delta_i))`，`Delta_i` 是**各点独立**的传播延迟。
//! 不许用统一延迟：`Delta_i` 的存在才让 g 不能退化成「把 H 求逆」。
//!
//! `lam` 的标度用相对形式 `lam * (trace(H^H H)/l) * W^H W`，于是 λ 与 H 的物理单位无关
//! （换话筒/换增益不用重扫）。`lam = None` 时按规则扫描，取**使 max|g| <= 增益上限**的最小 λ。
//!
//! # 模块
//!
//! - `band`：20–200 Hz 的 11 个 1/3-oct 带定义、mask、默认 W、目标幅度 A；
//! - `linalg`：复数小矩阵（l ≤ 8）的 Cholesky/高斯消元；
//! - `design`：主接口 `design()` 与指标 `evaluate()`、`delay_budget()`、`run_protocol()`；
//! - `fir`：`g -> FIR`、折叠能量、99.9% 能量抽头数、前振铃。

pub mod band;
pub mod design;
pub mod fir;
pub mod linalg;

pub use band::{
    default_w, make_mask, target_amp, BANDS_HZ, BAND_HI_HZ, BAND_LO_HZ, C_SOUND, FH_BAND_HZ,
    FL_BAND_HZ, FS_DEFAULT, LAM_GRID,
};
pub use design::{
    delay_budget, design, evaluate, run_protocol, summarise, DelayBudgetRow, DesignOptions,
    DesignResult, LamScanRow, Plant, ProtocolResult, ProtocolRow, Summarise,
};
pub use fir::{fir_metrics, ir_from_g, pre_ringing, FirMetrics, PreRinging};
pub use linalg::{cmat_solve, solve_hermitian};

pub use khaen_metrics as metrics;
