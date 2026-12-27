// 这些模块是已验证算法（lowlab / lookahead_core）的逐行搬运：索引导向的循环、
// 多参数的设计函数、手工切片搬运都是刻意保留 1:1 的，便于和已验收的数值对照。
// 因此只放开对应的风格 lint，不放开任何正确性 lint。
#![allow(clippy::needless_range_loop)]
#![allow(clippy::too_many_arguments)]
#![allow(clippy::type_complexity)]
#![allow(clippy::manual_div_ceil)]
#![allow(clippy::manual_checked_ops)]
#![allow(clippy::needless_borrow)]
#![allow(clippy::needless_borrows_for_generic_args)]
#![allow(clippy::manual_memcpy)]

//! khaen-sound-lab —— 低频支援实验链路（lab）。
//!
//! 为什么单独一个 crate（2026-12）：低频支援的算法（多列二次级校正 + 目标谱设计 +
//! EDC/起伏指标）已经在低实验室里验证过数值，但它必须能进设备二进制，
//! 和"出声闸门"放在一起才叫可用。所以：
//!
//! * 算法与工作流全在这里（本 crate），纯计算，不碰任何设备；
//! * 唯一出口是 khaen-sound 的 lab 子命令；
//! * **本 crate 永远不打开音频设备**：不调 aplay / arecord，不写 ALSA。
//!   需要出声的动作一律由 khaen-sound 的 gate 逻辑决定（见 crates/sound-tool/src/gate.rs）。
//!   lab 子命令的职责边界就是：算系数、造 WAV、解析已有录音、出报告。
//!
//! 数值口径以 lowlab（本地实验区，不入库）为准，验收基线见 cli::SELFCHECK。

// stdout 出口（标准输出统一出口：outln!/out! 的唯一实现，bench / cli / 所有子命令共用）。
// 必须用 #[macro_use] 且排在下面所有模块**之前**：macro_rules 是文本作用域，
// 排在后面的模块才看得见这两个宏（这样各模块不必再写一行 use）。
#[macro_use]
mod out;

pub mod bands;
pub mod bench;
pub mod cfg;
pub mod cli;
pub mod decay;
pub mod design;
pub mod dsp;
pub mod io;
pub mod metrics;
pub mod music;
pub mod nbd;
pub mod plantdiff;
pub mod report;

pub use cli::run;
