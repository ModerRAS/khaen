//! 离线房间实验台：模拟器只向外提供与测量同类的冲激响应。
//!
//! 算法入口是 [`SolveInput`]。房间形状、材料和音箱结构留在 [`SceneTruth`]，
//! 不进入求解。本 crate 不打开音频设备，也不改生产求解器。

pub mod adapt;
pub mod fdtd;
pub mod hybrid;
pub mod material;
pub mod report;
pub mod round2;
pub mod round3;
pub mod scene;
pub mod score;
pub mod selection;
pub mod solve_input;

pub use adapt::{replay_lf, solve_from_measurements, FrozenLf};
pub use fdtd::{simulate_ir, FdtdConfig, SourceDrive};
pub use report::{run_round1, Round1Report};
pub use scene::{random_scene, SceneTruth};
pub use score::{common_gain, edc50_db, first_arrival_sample, improvement_g};
pub use solve_input::{PositionRole, PositionSpec, SolveInput, SpeakerSpec, SystemConfig};

pub const FS_HZ: f64 = 48_000.0;
pub const C_M_S: f64 = 343.0;
pub const RHO: f64 = 1.204;
