//! khaen-dualrate-cal —— 双采样率低频 MIMO 与全频段联合校准系统（离线设计）。
//!
//! 信号架构（48 kHz 输入）：
//!
//! ```text
//! x[n] ─┬─ LR4 LP@fc ─→ 16×↓(3 kHz) ─→ W_LF(s×i FIR) ─→ 16×↑ ─┐
//!       └─ LR4 HP@fc ─→ 48 kHz ─────→ W_HF(s×1 FIR/PEQ) ─────┴─→ y = y_LF + y_HF
//! ```
//!
//! 统一系统模型（复数，位置 m、内容输入 i）：
//!
//! ```text
//! H_total,m,i(f) = Σ_s H_m,s(f) [ C_LP(f) W_LF[s,i](f) + C_HP(f) W_HF[s,i](f) ]
//! ```
//!
//! 与旧链的区别：**LR4 分频器本身进入两个求解器与联合目标函数**；目标按
//! `T_LF = T·C_LP/(C_LP+C_HP)`、`T_HF = T·C_HP/(C_LP+C_HP)` 分摊（和为 T），
//! 分支滤波器因此自然带上 LR4 全通相位的逆，交越区由联合阶段直接优化总响应。
//!
//! 模块：`model`（系统模型/目标/权重）、`crossover`（LR4）、`linalg`（FFT/CGLS）、
//! `lf_mimo`（LF 多位置 MIMO）、`hf_cal`（HF 常规校准）、`joint`（四阶段联合优化）、
//! `metrics`（统一指标）、`sim`（可复现模拟案例）、`plot`（SVG 图）、`export`（DSP 可执行导出）、
//! `hf_mixed_phase`（HF 混合相位设计核 → HF 支路 `W_HF`）。

#![allow(
    // 数值/DSP 代码大量按下标循环（频点/抽头/位置/扬声器），显式下标比迭代器更清晰且不易错位；
    // 超长参数表（配置 + 权重 + 位置/通道维度）为保持调用处显式、避免中间结构体而保留。
    // 以下均为风格类 lint，不涉及正确性；正确性由单元/集成测试覆盖。
    clippy::needless_range_loop,
    clippy::too_many_arguments,
    clippy::manual_memcpy,
    clippy::manual_is_multiple_of,
    clippy::manual_range_contains,
    clippy::manual_clamp,
    clippy::single_char_add_str,
    clippy::field_reassign_with_default,
    clippy::neg_cmp_op_on_partial_ord,
    clippy::assign_op_pattern,
    clippy::single_match
)]

pub mod budget_pipeline;
pub mod budget_report;
pub mod crossover;
pub mod export;
pub mod hf_cal;
pub mod hf_matrix_fir;
pub mod hf_matrix_oracle;
pub mod hf_mixed_phase;
pub mod joint;
pub mod lf_mimo;
pub mod linalg;
pub mod measured_plant;
pub mod metrics;
pub mod model;
pub mod multipoint_compromise;
pub mod plot;
pub mod selected_plan_time_domain;
pub mod sim;
pub mod single_point_budget;
pub mod system_budget;
pub mod system_budget_search;
pub mod verify;

pub use measured_plant::{plant_from_measured_irs, MeasuredPositionIrs};

pub use model::{
    DualRateConfig, HfMode, HfSolution, LfSolution, PhaseMode, PlantSet, TargetCurve, Weights,
};
