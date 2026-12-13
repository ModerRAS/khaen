//! khaen-measure —— 测量编排层（Python run_p5.py 的 Rust 移植）。
//!
//! 定位：这不是"又一个 DSP crate"。反卷积、S24_3LE 读写、扫频相位、门限数值口径的数学实现
//! 全在 khaen-calibration；出声的唯一合法入口是 khaen-sound 的闸门与二进制。本 crate 只负责
//! **编排**：计划怎么展开、什么时候放哪一段、采回来的东西怎么落到 (位置, 喇叭, 麦) 上、
//! 多支麦的流偏移怎么对齐、设备状态怎么（只读地）留证。
//!
//! 为什么要有这一层（背景/前因）：
//! - Python 版 run_p5.py 已验证可用（meas_next/REPORT.md 2026-12-04），但它是脚本：
//!   参数解析、numpy、子进程调用混在一起，没有可测的纯逻辑边界，改一次要整轮重来；
//! - CueMix/设备状态此前没有保护，Python 版还带一条"可选解除静音"的写设备路径；
//! - 2026-12-09 的误发声事故证明：脚本层的守卫靠不住，判定必须落到二进制里。
//!
//! 备选方案与否决理由：
//! - (A) 直接调 Python 脚本：否决。见上，且设备上 numpy 与交叉编译链不可兼得。
//! - (B) 把编排塞进 khaen-calibration：否决。calibration 是纯离线数学，编排要起进程、
//!   要看时间窗，混进去会让它"不碰设备"的承诺失效。
//! - (C) 自己再写一套反卷积/闸门：否决。两份判定 = 两个真相源，正是事故的形状。
//!
//! 分层（由内到外，越往下越纯）：
//! - plan / offsets / gates / json：纯逻辑，无 IO，开发机可全测；
//! - sweep：信号与 S24_3LE 落盘（薄封装，数学来自 calibration）；
//! - device / preflight：只读快照与闸门前置检查；
//! - emit：Emitter trait + khaen-sound 子进程出口 + 合成 dry-run 出口；
//! - run：把上面这些串成一轮测量，落 H 与失败清单。
//!
//! 写范围边界：本 crate 只新增自己的目录；不改 crates/calibration、crates/sound-tool、
//! 根 lib.rs 或根 Cargo.toml。
//!
//! 零外部依赖：只用 std + khaen-calibration / khaen-sound 的 path 依赖，便于交叉编译到 N150。

#![forbid(unsafe_code)]

pub mod cli;
pub mod device;
pub mod emit;
pub mod gates;
pub mod json;
pub mod log;
pub mod measure;
pub mod offsets;
pub mod plan;
pub mod preflight;
pub mod run;
pub mod sweep;
pub mod synth;

pub use device::{compare, DeviceSnapshot, SnapshotConfig, StateComparison};
pub use emit::{EmitError, EmitOutput, EmitRequest, Emitter};
pub use gates::{analyze_capture, judge, GateFailure, GroupMetrics};
pub use json::Json;
pub use log::Log;
pub use measure::{CaptureRecord, MeasureBackend, MeasureConfig, MeasureError, MeasureOutcome};
pub use offsets::{estimate, OffsetEstimate};
pub use plan::{
    default_mics, default_positions, default_setups, default_speakers, default_streams,
    tetra_offsets, Gates, MicSpec, Plan, PlanError, PlanOptions, PositionSpec, SetupSlot,
    SpeakerSpec, StreamSpec, FS, NCH_PLAY, N_FFT, PLAY_DEV, TETRA_EDGE_M, TIKHONOV,
};
pub use run::{run, Measurement, RunConfig, RunError};
pub use sweep::SweepSpec;
pub use synth::{SynthConfig, SynthEmitter, SynthTruth};
