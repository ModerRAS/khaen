//! FIR 滤波器工具箱：线性相位 / 最小相位 / 砖墙 / 变迹 / 分频 / 目标导入。
//!
//! 纯数学设计器：无 I/O、无硬件、无仓库外路径依赖。迁自 v1 `khaen-designer`
//! （`legacy/pre-rewrite`），公共 API 与测试用例保持原样。

// 迁移说明：本 crate 从 legacy/pre-rewrite 原样迁入，算法与数值路径不改写。下列 clippy 建议
// 属风格/数值改写建议（部分会改变 NaN/边界语义）；迁移期统一在 crate 级允许，避免为过 lint
// 改动算术路径——行为回归由 tests/ 的冻结数值测试保护。理由与 mimo-design 迁移先例一致。
#![allow(
    clippy::approx_constant,
    clippy::bool_comparison,
    clippy::chunks_exact_to_as_chunks,
    clippy::collapsible_if,
    clippy::doc_lazy_continuation,
    clippy::doc_overindented_list_items,
    clippy::field_reassign_with_default,
    clippy::if_same_then_else,
    clippy::int_plus_one,
    clippy::len_zero,
    clippy::manual_clamp,
    clippy::manual_contains,
    clippy::manual_div_ceil,
    clippy::manual_is_multiple_of,
    clippy::needless_range_loop,
    clippy::neg_cmp_op_on_partial_ord,
    clippy::question_mark,
    clippy::single_element_loop,
    clippy::too_many_arguments,
    clippy::unnecessary_map_or,
    clippy::useless_borrows_in_formatting,
    clippy::useless_format,
    clippy::vec_init_then_push
)]
// 废弃标注（since 0.2.12，总表见 `docs/OBSOLETE.md`）：其余 7 个模块（6 个家族设计器 + 报告器）已无任何
// 生产调用方，标 #[deprecated]；corrected 原在此列，已于 2026-12-16 解除废弃（用户裁定：当初只是没人用
// 被标；现为 corrected 设计核，见 `docs/OBSOLETE.md` §8；dualrate-cal 当前未接入、仍用自身 hf_cal），
// 不再标废弃。本 crate 内仍有交叉引用（crossover 用 linear 的测量工具、各模块尾 include! 的自注册测试），
// 所以在 crate 级静默；**外部消费者使用那 7 个模块时仍会收到 deprecation warning**——这正是要的信号。
// 在用的 crossover / modal_peq / targets / phase / corrected **不标废弃**。
#![allow(deprecated)]

#[deprecated(
    since = "0.2.12",
    note = "设计期工具，零生产调用方（0.2.12 前已无引用）；仅作参考实现，见 docs/OBSOLETE.md"
)]
pub mod apodizing;
#[deprecated(
    since = "0.2.12",
    note = "设计期工具，零生产调用方（0.2.12 前已无引用）；仅作参考实现，见 docs/OBSOLETE.md"
)]
pub mod brickwall;
pub mod corrected;
pub mod crossover;
#[deprecated(
    since = "0.2.12",
    note = "设计期工具：家族设计零调用方；crossover 仍用其 5 个测量项，见 docs/OBSOLETE.md"
)]
pub mod linear;
#[deprecated(
    since = "0.2.12",
    note = "设计期工具，零生产调用方（0.2.12 前已无引用）；仅作参考实现，见 docs/OBSOLETE.md"
)]
pub mod min_fast;
#[deprecated(
    since = "0.2.12",
    note = "设计期工具，零生产调用方（0.2.12 前已无引用）；仅作参考实现，见 docs/OBSOLETE.md"
)]
pub mod min_slow;
pub mod mixed_phase;
pub mod mixed_phase_budget;
pub mod modal_peq;
#[deprecated(
    since = "0.2.12",
    note = "设计期工具，零生产调用方（0.2.12 前已无引用）；仅作参考实现，见 docs/OBSOLETE.md"
)]
pub mod nos;
pub mod phase;
#[deprecated(
    since = "0.2.12",
    note = "独立 oracle 报告器，零生产调用方；仅作数值对照参考，见 docs/OBSOLETE.md"
)]
pub mod report;
pub mod targets;
