//! khaen 主机侧：块引擎、设备所有权、SPSC 传输与后端接口。
//!
//! 本 crate 只做"设备和块"这一层，不含控制协议（T25）与 daemon（T30）。
//! 实时约束：`BlockEngine::run_block` 与 `AudioBackend::capture/playout` 不得分配、加锁或做 IO。

pub mod admission;
pub mod aes67_bus;
pub mod aes67_input;
pub mod aes67_settings;
pub mod alsa_backend;
pub mod backend;
pub mod capture;
pub mod control;
pub mod electrical_latency;
pub mod engine;
pub mod graph;
pub mod input_latency;
pub mod input_probe;
pub mod output_stage;
pub mod owner;
pub mod ring;
pub mod runtime;
pub mod safety;
pub mod supervisor;

pub use admission::{admit, Admission, AdmissionLimits, Budget, Rejection};
pub use aes67_bus::{
    Aes67InputBus, Aes67InputBusStats, BusBlockOutcome, BusError, MAX_BUS_STREAMS,
};
pub use aes67_settings::{
    InputSettings, RuntimeInputs, SettingsError, StreamEntry,
    DEFAULT_FILE as DEFAULT_AES67_INPUT_FILE, FILE_ENV as AES67_INPUT_FILE_ENV,
    MAX_FILE_BYTES as MAX_AES67_INPUT_FILE_BYTES, SCHEMA as AES67_INPUT_SCHEMA,
};
pub use backend::{AudioBackend, BackendError, DeviceConfig, NullBackend};
pub use capture::{
    CaptureConfig, CaptureError, CaptureFillOutcome, CaptureFillStatus, CaptureInput, CaptureStats,
    PcmCapture,
};
pub use control::{ControlError, ControlState, PROTOCOL_VERSION};
pub use electrical_latency::{
    measure_exported_plan_electrical_latency, ElectricalLatencyError, ElectricalLatencyOptions,
    ElectricalLatencyReport, InputElectricalPeaks, OutputElectricalPeak,
};
pub use engine::{
    BlockEngine, EngineConfig, EngineError, EngineStats, GraphInfo, MuteReceipt, Passthrough,
    Processor, Silent, SlotEngine, DEFAULT_BLOCK_FRAMES, MAX_BLOCK_FRAMES,
};
pub use graph::{CompileError, PlanGraph};
pub use output_stage::{OutputStage, OutputStageStatus, DEFAULT_FADE_MS};
pub use owner::{DeviceGuard, DeviceId, OwnerError};
pub use ring::{channel, Consumer, Producer};
pub use runtime::{
    Aes67Receiver, DeviceDriver, NoDeviceDriver, PacketSource, PlanDraft, ReceiverConfig,
    ReceiverError, ReceiverStats, Runtime, RuntimeConfig, RuntimeError, RuntimeStatus,
    SupervisorOptions, UdpPacketSource, UnloadedPolicy,
};
pub use safety::{
    FaultReason, FaultRecord, FaultScope, Recoverability, RecoveryAction, RecoveryError,
    RuntimeState, SafetyPolicy, SafetyStatus, SafetySupervisor,
};
// 控制面的输入是方案 ABI v3 与方案文件 sha256；这里重导出，避免上层（daemon/测试）再直接依赖
// khaen-core，也保证"校验用的 sha256 实现"只有一份。
pub use khaen_core::plan;
pub use khaen_core::sha256::sha256_hex;
