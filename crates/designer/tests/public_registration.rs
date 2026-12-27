//! 公共测试注册（integrator 独占；crate khaen-designer）。
//!
//! 约定（见 rt-stack/README.md §测试约定）：
//! - leaf 测试文件放本目录的 <Txx>/ 子目录，例如 功能家族测试子目录；
//! - 合入时由 integrator 在本文件加 #[path = "<Txx>/<file>.rs"] mod ...; 行，
//!   不直接改 leaf 文件；cargo 只把本文件当 integration test 目标。
//!
//! 集成基线阶段：尚无 leaf 测试注册（0 tests 合法，见 evidence/集成基线/manifest.md）。

// linear（linear 设计器）集成测试；evidence/linear/manifest.md 请求 integrator 注册（34 tests）。
// `tests/其它自注册滤波家族` 等使用 src/*.rs 内 `#[cfg(test)] include!` 自注册，**不要**在此重复注册。
// 迁移说明：本 crate 从 legacy/pre-rewrite 原样迁入，算法与数值路径不改写。下列 clippy 建议
// 属风格/数值改写建议（部分会改变 NaN/边界语义）；迁移期统一在 crate 级允许，避免为过 lint
// 改动算术路径——行为回归由 tests/ 的冻结数值测试保护。理由与 mimo-design 迁移先例一致。
#![allow(clippy::manual_range_contains, clippy::bool_assert_comparison)]
// 本文件注册的 linear_contract 测试 调用 khaen_designer::linear（0.2.12 起标废弃，属于参考实现的冻结数值回归）。
// 这里显式静默是**有意**的：不是新路径，不要再往 linear 里加用例。总表见 docs/OBSOLETE.md。
#![allow(deprecated)]
#[path = "linear_contract/linear_contract.rs"]
mod linear_contract;
#[path = "linear_contract/linear_dod.rs"]
mod linear_dod;
#[path = "linear_contract/linear_vectors.rs"]
mod linear_vectors;
