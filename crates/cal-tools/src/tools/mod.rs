//! 原 `khaen-cal-tools` 的 13 个离线校准 CLI 实现（库入口，`run(args) -> u8`）。

pub mod band_levels;
pub mod cal_metrics;
pub mod cal_plant;
pub mod cal_step_tool;
pub mod closed_loop;
pub mod closed_loop_run;
pub mod fir_plan;
pub mod level_ramp;
pub mod plan_levels;
pub mod render_levels;
pub mod scene_plan;
pub mod single_point;
pub mod sweep;
