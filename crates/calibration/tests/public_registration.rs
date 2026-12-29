//! 公共测试注册（crate khaen-calibration）。
//!
//! 约定：leaf 测试文件放 tests/<group>/ 子目录，由本文件用 `#[path = "<group>/<file>.rs"] mod ...;`
//! 注册为集成测试目标（cargo 只把本文件当 integration test 目标；子目录里的 `main.rs` 除外）。
//! 其余 leaf 测试经各 src 模块末尾的 `#[cfg(test)] include!(...)` 进入 lib 单测，**不要**在此重复注册。
//!
//! 已迁入的 job 契约与 sweep 契约在此注册；positions/peq_fit/phase_fit 由
//! positions/peq_fit/phase_fit 模块自注册。其余依赖未迁入 host 侧模块
//! （capture/stage_backend/compile_apply/fit_wiring）的测试暂不注册，见迁移报告。

// 校准 job 公共契约集成测试（5 tests）。
#[path = "job_contract/job_contract.rs"]
mod job_contract;

// 逐输出扫频 / 渲染时间轴公共契约集成测试。
#[path = "sweep_contract/sweep_contract.rs"]
mod sweep_contract;
