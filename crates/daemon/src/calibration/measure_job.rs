//! measure-only job backend（T97，D-038）：把"测量"从全链 job 里单独拆出来。
//!
//! # 为什么
//!
//! 用户 2026-12-13 定：rt-host 是纯实时 I/O 盒、完全不知道校准存在；测量由专用工具独占
//! ALSA 设备完成（daemon 先停 rt-host，工具播预生成扫频并录回，daemon 再启回 rt-host）。
//! 旧 job（single_point_rt_host）把 validate/sweep/quality/solve/compile 串在一起，求解只
//! 吃 rt-host 内存里的测量结果，"测完再决定"没有可复用的数据。本 backend 只跑
//! `validate -> measure -> bundle`：通过 `MeasureTool` 适配器让工具把 WAV 写进
//! 工程目录，daemon 只做**索引与校验**（路径 + sha256 + 元数据），**不求解、不编译、
//! 不产 plan/design**。
//!
//! # 工程目录（D-038）
//!
//! `<state>/projects/<id>/` 是工程根：
//!
//! - `measurement/`：本次测量产物（本 job 写这里；`targets/ solution/ plan/` 属后续工作线，
//!   本任务不做）；
//!   - `capture/ch<channel>.wav`：工具写出的采集 WAV（daemon 逐字节重算 sha256）；
//!   - `tool-receipt.json`：工具回执（路径/sha256/采样率/声道/帧数/时间戳）；
//!   - `measurement.json`：daemon 的采集索引（schema `CAPTURE_INDEX_SCHEMA`；同一工程分批
//!     测量时按声道**累加**，见「跨批次合并」一节）；
//! - `manifest.sha256`：工程根下的 sha256sum 清单（每行 `<sha256>  <相对路径>`），覆盖
//!   `measurement/` 下全部文件；bundle 会重读清单并逐行复算，任何不符即失败。
//!
//! job 目录（`jobs/job-NNNN/`）仍按既有约定持有 `capture/capture-index.json`（工程索引的
//! 拷贝，登记进 job ledger 与 `artifacts.manifest.json`）和 `report.json`（汇总报告，
//! 明确写 plan/design/applied = false）。旧 kind 的计划与行为不变（D-029）。
//!
//! # 跨批次合并（T365）
//!
//! 同一工程可以分批测：先 `channels=[0,1]`、再 `channels=[2,3,4,5,7]`。写 `measurement.json`
//! 前必须读回**上一份**索引并合并，否则第二份会把第一份整份覆盖——磁盘上的 ch0/ch1.wav 还在，
//! 索引却不再列它们，后续求解会以为"这些声道没测过"（2026-12-14 N150 真机实测：第二批之后
//! `front` 组求解直接 `E_SOLVE_NO_CHANNELS`）。
//!
//! 合并规则（只有"读得出来、认得 schema、属于同一工程、条目全部成形"才合并）：
//!
//! - 本次测到的声道：用本次 job 的 capture 条目**替换**旧条目（同声道以最新一次为准）；
//! - 本次没测的声道：**原样保留**旧条目（artifact/sha256/bytes/frames/recorded_unix 不变）；
//! - `points`/`frames`/`total_bytes`/`sample_rates_hz` 按**合并后**的全部捕获重算；
//! - `job_id` 记最后写入的 job；`tool_receipt` 保持最后一份的形状（兼容旧读端），另加加法字段
//!   `tool_receipts: [{job_id, artifact, sha256, bytes}, ...]`（按时间序，最多 32 条，超出丢最旧）、
//!   `merged: true` 与 `merged_from_jobs`（参与合并的 job，最多 32 条）；
//! - 上一份索引不存在/不是 JSON/schema 不认识/属于别的工程/条目畸形：**整份不合并**（不猜、
//!   不半份合并），索引退回"只用本次捕获"，原因写进 `merge_skipped_reason`。
//!
//! 合并只搬索引条目，**不重读旧 WAV**：旧字节的身份是产生它的 job 校验过的；`bundle` 会按索引
//! 逐份复算，文件被删/被改会在那里如实失败。manifest 仍由 `write_project_manifest` 按
//! `measurement/` 下真实文件重算，旧 WAV 天然被覆盖。
//!
//! # 逐采集测量声明（T371）
//!
//! 2026-12-14 N150 + MOTU + UMIK-1 真机实测暴露两件事：① 同一 -24 dBFS 扫频下各声道链路增益
//! 差 **13 dB**（前置峰值 93 dB SPL、顶置 98–101、低音炮 107.9），所以电平必须**逐通道**给；
//! ② 低音炮必须**带限**扫频（全带宽扫过炮后几乎全静音，分析报 `E_ANALYSIS_ONSET`）。在这之前
//! 索引里只有一个"项目级"刺激声明（来自请求），同一工程里用不同电平/不同频段测出来的通道
//! 没法一起求解，只能拆成两个工程。
//!
//! 所以索引的**每个 capture 条目**可以带两个加法字段（既有字段与 schema 不变）：
//!
//! - `level_dbfs`：该通道**实际**驱动电平（dBFS）；
//! - `sweep`：该通道**生效**的扫频声明，字段
//!   `start_hz/end_hz/seconds/fade_ms/repeats/repeat_gap_seconds/pre_seconds/post_seconds`；
//! - `stimulus_source`：逐字段的人读来源（哪个回执键、pre 的两半怎么相加），只供排障。
//!
//! **生效口径**：`sweep.pre_seconds` **已经包含设备 settle**——采集文件里扫频起点在
//! settle + pre（先起录、settle 之后才放扫频），所以这里写的是
//! `回执 sweep.pre_seconds + 回执 devices.settle_ms/1000`（µs 取整），与 T368（`154ce43`）
//! 在求解侧推导缺省 stimulus 的口径**完全一致**。分析侧因此不需要知道 settle、也不会重复加。
//!
//! **缺字段不编**：上游（回执）没给的字段就不写进索引，读侧回落到请求里的 `stimulus`，再否则
//! `StimulusSpec::default()`。`pre_seconds` 尤其严格：回执有 `sweep.pre_seconds` 但**没有**
//! `devices.settle_ms` 时不写（只写 pre 会少算整段 settle，正是 T368 那个坑），来源说明里写明原因。
//!
//! 取值优先级（回执内部）：逐采集键（T369 的 `captures[].level_dbfs`/`.sweep`）> 回执根键
//! （T370b 的 `levels[channel].level_dbfs`、根 `sweep`）> 不写。**合并（T365）时这些字段跟着
//! 每条 capture 走**：两个不同电平/频段的 job 合并后，每个 capture 保留自己那一份，互不覆盖。
//!
//! # 按目标声压的闭环逐通道配平（T372b，D-050）
//!
//! 2026-12-14 真机依据（同一 -24 dBFS 扫频）：前置峰值 93 dB SPL、顶置 98–101 dB SPL、
//! 低音炮 **107.9 dB SPL**——同一个数字电平在不同声道差 13 dB 以上，而且大信号还有 6–8 dB
//! 压缩（顶置的隐含链路增益在 -24 dBFS 时 122.4/124.9 dB、降到 -44.9 dBFS 时 130.0/131.0 dB）。
//! 用户要求「不许超过 80 dB SPL」，并明确 D-050：**不能预测声压，要用闭环从低电平往上调**。
//!
//! 所以 `inputs.target_spl_db` 给了就走闭环（决策全部在 [`super::level_search`]，本模块只编排）：
//!
//! 1. **起始电平 = [`LevelSearchConfig::min_level_dbfs`]（默认 -60 dBFS）**，不是"预测"出来的。
//!    真机实测链路上第一轮是 57 / 70 / 77.9 dB SPL（前置/顶置/低音炮），**全部低于 80 dB 目标**。
//!    任务书里写的 `clamp(target_spl_db - 20.0, -60, -1)` 是量纲错的（target 是 dB SPL、电平是
//!    dBFS）：按字面算恒得 -1 dBFS = 允许的最高电平，真机第一轮就是 116–136 dB SPL，正是 D-050
//!    要禁止的「先放一声大的」。起点不用任何链路增益预测 ⇒ 任何链路都不可能在第一轮被推响。
//! 2. **每轮探针**：用 `probe.seconds`（默认 1 s，0.25..=5）与 `probe.repeats`（默认 1，1..=8）
//!    的**短扫频** + 当前逐通道电平 + 逐通道带限跑一次 worker，产物落在 **job 目录**的
//!    `probe/round-<N>/` 子目录（**不进工程 measurement 索引**：探针不是测量数据，不能进
//!    求解输入）。读每份采集 WAV 的峰值 → SPL = `spl_from_dbfs(peak_dbfs, UMIK_SENS_FACTOR_DB)`
//!    （dBFS + 112.2 - 0.011，与分析侧 `spl_peak_db` 同一份常数）→ 交给
//!    [`next_round`] 决定下一轮电平。
//! 3. **收敛后**才用**收敛后的逐通道电平**跑正式测量（`--sweep-seconds`/`--repeats` 都不传 =
//!    worker 缺省的 5 s × 3 遍），产物进工程索引与 manifest；索引里每个 capture 自带
//!    `level_dbfs`（T371），所以"这个采集是用多少 dBFS 测的"有唯一答案。
//! 4. **失败语义**：`Exhausted`/`Impossible` → job failed，`error.code` 用
//!    [`super::level_search`] 的稳定码，`error.message` 带**每一轮**的实测 SPL 与电平；
//!    `Invalid`（配置非法）→ [`E_LEVEL_SEARCH_INVALID`]。**绝不**拿最后一轮电平当收敛结果继续
//!    测（终态轮根本不给下一轮电平，见 `RoundStatus::is_terminal`）。
//! 5. **可观测**：job 目录里写 `level-search.json`（schema `LEVEL_SEARCH_SCHEMA`），
//!    `report.json` 的 `level_search` 段就是它（每轮每通道的实测 SPL + 本轮耗时 +
//!    状态 + 下一轮电平），收敛/失败都能看到全过程；没走闭环的 job 该段是 `null` 并给原因。
//!
//! **显式 `inputs.levels`**（逐通道 dBFS）给了就**完全不跑闭环**：直接用给定电平测一次
//! （目标声压此时不参与，也不再搜索）。`inputs.bands`（逐通道带限）与闭环相互独立：
//! 只给 bands 时行为与 T369 相同（带限扫频、电平走 `level_dbfs`/worker 缺省）。
//!
//! **时长安全**：每轮探针都会出声（默认每通道约 5.2 s：settle 1.2 + pre 1.5 + 1 s 扫频 +
//! post 1.5 s），所以 [`validate`] 在**碰设备之前**按"通道数 × 轮数 × 每轮估算时长"核对
//! [`MAX_PROBE_TOTAL_SECONDS`]，超出即失败（`E_MEASURE_INPUT`，不靠"跑一半被超时杀掉"）。
//! 每轮实际耗时逐轮记进 `level_search.rounds[].elapsed_seconds`。
//!
//! **采集不到声音就不许往上加**：探针峰值低于 [`PROBE_SILENCE_PEAK_DBFS`] 时按
//! [`E_LEVEL_SEARCH_IMPOSSIBLE`] 失败（麦克风/路由/静音断了），绝不把"没测到"当成
//! "还差 20 dB"去抬电平——那会在真机上把电平推到上限。
//!
//! # 失败诊断（T382）
//!
//! 2026-12-14 真机 job-0065 只剩一行 `E_MEASURE_TOOL` + "exit status: 4"：worker 到底卡在哪个 PCM、
//! 是不是还在跑、最后几行日志是什么全丢了。现在（[`MeasureError`]）：
//!
//! - 工具失败 -> [`tool_failure`]：`error.code` 稳定、`message` 人话，机器可读细节
//!   （`exit_code`/`worker_output` 尾部/`worker_pid`/`worker_reaped`/设备/持有者 pid…）走
//!   `StageFailure::details` ⇒ job `error.details`（REST **非空才出现**这个键）；
//! - 取消 -> `StageFailure::cancelled`（job 终态 cancelled，不冒充 failed），细节照常带；
//! - 测量 stage 失败时另写一份**失败版 `report.json`**（schema [`FAILURE_REPORT_SCHEMA`"]）
//!   作为 job 目录里的现场证据；写盘失败不掩盖第一现场的错误。
//!
//! # RT 线程边界
//!
//! 本模块只在 job 的非实时 stage 线程里跑（shell out 在适配器里、写盘/哈希/JSON 在这里），
//! 不触碰 rt-check 的 RT 路径；RT 线程不许引入文件 I/O 或分配。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use khaen_calibration::job::{
    sha256_hex, ArtifactKind, CalibrationJobBackend, FailureDetail, JobStage, StageCtx,
    StageFailure,
};
// T372b/校准链：dBFS -> dB SPL 只走麦克风/接口标定链（未标定时明确 calibrated=false）。
use khaen_calibration::mic_calibration::SplCalibration;
// T372b：探针采集 WAV 只在这里读峰值（不重做 IR/质量门；那是分析侧的活）。
use khaen_calibration::wav::parse_wav;

use super::level_search::{
    next_round, LevelProbe, LevelSearchConfig, LevelSearchError, RoundStatus,
    DEFAULT_MAX_LEVEL_DBFS, DEFAULT_MIN_LEVEL_DBFS, DEFAULT_TOLERANCE_DB,
    E_LEVEL_SEARCH_IMPOSSIBLE, E_LEVEL_SEARCH_INVALID, E_LEVEL_SEARCH_NOT_CONVERGED,
    MAX_TARGET_SPL_DB, MIN_TARGET_SPL_DB,
};
use super::measure_tool::{
    read_tool_receipt, MeasureError, MeasureRequest, MeasureTool, MeasuredCapture,
    TOOL_RECEIPT_FILE,
};
// T366：采集设备以已保存的 MicProfile 为准（与 REST 层同一个状态目录下的 mic.json）。
use super::mic::{MicProfileLoad, MicProfileStore};
use super::service::{RT_HOST_MAX_CHANNELS, RT_HOST_MAX_LEVEL_DBFS, RT_HOST_MIN_LEVEL_DBFS};

/// 工程目录名（daemon 状态目录下）。
pub const PROJECTS_DIR: &str = "projects";
/// 工程内的测量产物子目录（D-038：targets/solution/plan 是后续工作线）。
pub const PROJECT_MEASUREMENT_DIR: &str = "measurement";
/// 工程根下的 sha256sum 清单文件名。
pub const PROJECT_MANIFEST_FILE: &str = "manifest.sha256";
/// 工程测量目录内的 daemon 采集索引文件名。
pub const PROJECT_MEASUREMENT_INDEX: &str = "measurement.json";
/// job 目录内的采集索引 artifact（相对路径；登记进 job ledger / manifest）。
pub const CAPTURE_INDEX_ARTIFACT: &str = "capture/capture-index.json";
/// 不可变采集根目录（相对工程 measurement 目录）：每次测量的原始文件独立存放于 <root>/<job_id>/。
pub const CAPTURE_TAKES_DIR: &str = "captures";
/// 采集索引在 job.artifacts / REST 下载里的展示名（bare filename，store 白名单同名）。
pub const CAPTURE_INDEX_ARTIFACT_NAME: &str = "capture-index.json";
/// job 目录内的汇总报告 artifact。
pub const REPORT_ARTIFACT: &str = "report.json";
/// 采集索引 schema。
pub const CAPTURE_INDEX_SCHEMA: &str = "khaen-calibration-measure-capture-index/v1";
/// measure-only report schema。
pub const MEASURE_REPORT_SCHEMA: &str = "khaen-calibration-measure-report/v1";
/// 测量**失败**时 job 目录里 `report.json` 的 schema（T382：失败也是证据，不是没有报告）。
pub const FAILURE_REPORT_SCHEMA: &str = "khaen-calibration-measure-failure/v1";
/// 稳定错误码：job 输入非法（工程 id/通道/电平/采样率；API 层已校验，这里兜底）。
pub const E_MEASURE_INPUT: &str = "E_MEASURE_INPUT";
/// 稳定错误码：工程目录不可创建/不可写。
pub const E_MEASURE_PROJECT: &str = "E_MEASURE_PROJECT";
/// 稳定错误码：采集 WAV/索引/manifest 校验失败（不复制未校验的字节、不伪造索引）。
pub const E_MEASURE_CAPTURE: &str = "E_MEASURE_CAPTURE";
/// 单个采集 WAV 的大小上限。
pub const MAX_CAPTURE_WAV_BYTES: u64 = 64 * 1024 * 1024;
/// 单次测量全部采集 WAV 的总字节上限。
pub const MAX_CAPTURE_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
/// 工程 id 最大字符数。
pub const MAX_PROJECT_ID_CHARS: usize = 64;
/// 默认工程 id（未传 project 且未配置 KHAEN_CAL_MEASURE_PROJECT 时）。
pub const DEFAULT_PROJECT: &str = "default";
/// 环境变量：默认工程 id。
pub const PROJECT_ENV: &str = "KHAEN_CAL_MEASURE_PROJECT";
/// 环境变量：daemon 自己的播放设备（T366：编排测量时**显式**传给 worker）。
///
/// 未设置/空 = 不传 `--playback-device`（保留 worker 自己的缺省 `default`）。生产上与 rt-host 的
/// `KHAEN_ALSA_DEVICE` 同名同值，但必须写进 daemon 自己的 `/etc/khaen/daemon.env`——**不靠**
/// daemon 环境里恰好有 worker 需要的那两个变量（`KHAEN_UMIK_DEVICE` 只写在 rt-host 的 env 里）。
pub const PLAYBACK_DEVICE_ENV: &str = "KHAEN_ALSA_DEVICE";
/// 单次测量最多允许的通道数（与 rt-host 运行时上限同源）。
pub const MAX_MEASURE_CHANNELS: usize = RT_HOST_MAX_CHANNELS;
/// 测量采样率白名单（与 JobRequest 的部署口径一致）。
pub const ALLOWED_SAMPLE_RATES: [u32; 4] = [44_100, 48_000, 88_200, 96_000];
/// 索引里 `tool_receipts` 最多保留的回执条数（跨批次累加，超出丢最旧）。
pub const MAX_TOOL_RECEIPTS: usize = 32;
/// 索引里 `merged_from_jobs` 最多列出的 job 数（超出丢最旧）。
pub const MAX_MERGED_JOBS: usize = 32;

// ---------------------------------------------------------------------------
// T372b：按目标声压的闭环逐通道配平（D-050）
// ---------------------------------------------------------------------------

/// 稳定错误码（REST 400 侧，写在 `error.message` 首段）：`levels`/`bands` 的通道不是本次
/// `channels` 的子集。`CalibrationError.code` 是固定枚举（`invalid_request`），所以稳定码
/// 与字段名（`details.field`）一起才构成完整契约，见 docs/API.md §7.2.1。
pub const E_MEASURE_CHANNEL: &str = "E_MEASURE_CHANNEL";

/// job 目录内的电平搜索过程记录（`report.json` 的 `level_search` 段就是这份 JSON）。
pub const LEVEL_SEARCH_ARTIFACT: &str = "level-search.json";
/// 电平搜索记录 schema。
pub const LEVEL_SEARCH_SCHEMA: &str = "khaen-calibration-measure-level-search/v1";
/// 探针产物的子目录（job 的 artifacts 目录下；**不进**工程 measurement 索引）。
pub const PROBE_SUBDIR: &str = "probe";
/// 探针单遍扫频时长默认值（秒）：短扫频只为读电平，不用于求解。
pub const DEFAULT_PROBE_SECONDS: f64 = 1.0;
/// 探针单遍扫频时长下限（秒）。
pub const MIN_PROBE_SECONDS: f64 = 0.25;
/// 探针单遍扫频时长上限（秒）。
pub const MAX_PROBE_SECONDS: f64 = 5.0;
/// 探针重复遍数默认值（1 遍就够读峰值；正式测量仍是 3 遍）。
pub const DEFAULT_PROBE_REPEATS: u32 = 1;
/// 探针重复遍数下限。
pub const MIN_PROBE_REPEATS: u32 = 1;
/// 探针重复遍数上限。
pub const MAX_PROBE_REPEATS: u32 = 8;
/// 逐通道带限下限（Hz；与 worker 的 `--channel-band` 口径一致）。
pub const MIN_BAND_HZ: f64 = 20.0;
/// 逐通道带限上限（Hz）。
pub const MAX_BAND_HZ: f64 = 20_000.0;
/// 正式测量沿用的 worker 缺省单遍时长（秒）：daemon **不覆盖**，只用于预算估算与文档口径。
pub const FORMAL_SWEEP_SECONDS: f64 = 5.0;
/// 正式测量沿用的 worker 缺省重复遍数。
pub const FORMAL_REPEATS: u32 = 3;
/// 每通道每轮的固定开销（秒）：设备 settle 1.2 + pre 1.5 + post 1.5 + 重复间隔，向上取整到 6。
pub const PROBE_CHANNEL_OVERHEAD_SECONDS: f64 = 6.0;
/// 探针阶段总时长预算（秒）：超出就在**碰设备之前**失败，不靠 job 超时把一轮扫频打断。
pub const MAX_PROBE_TOTAL_SECONDS: f64 = 600.0;
/// 闭环单轮最大修正步长（dB）：`step = clamp(实测误差, ±max_step)`，从下往上时永远不会越过目标。
pub const LEVEL_SEARCH_MAX_STEP_DB: f64 = 12.0;
/// 闭环最多探针轮数（用满仍不收敛 = `E_LEVEL_SEARCH_NOT_CONVERGED`）。
pub const LEVEL_SEARCH_MAX_ROUNDS: u32 = 6;
/// 探针采集峰值的"没声音"下限（dBFS）：低于它判 `E_LEVEL_SEARCH_IMPOSSIBLE`——绝不把"没测到"
/// 当成"还差多少 dB"去抬电平（麦克风/路由断了会被推到上限）。
pub const PROBE_SILENCE_PEAK_DBFS: f64 = -70.0;

/// 一条逐通道驱动电平（`inputs.levels[]`，T372b）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeasureChannelLevel {
    /// 输出通道号。
    pub channel: u32,
    /// 该通道驱动电平（dBFS）。
    pub level_dbfs: f64,
}

/// 一条逐通道带限（`inputs.bands[]`，T372b；对应 worker 的 `--channel-band`，T369）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeasureChannelBand {
    /// 输出通道号。
    pub channel: u32,
    /// 扫频下界（Hz）。
    pub start_hz: f64,
    /// 扫频上界（Hz）。
    pub end_hz: f64,
}

/// 探针扫频形状（`inputs.probe`，T372b）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MeasureProbeSpec {
    /// 单遍扫频时长（秒；默认 1.0，允许 0.25..=5）。
    pub seconds: f64,
    /// 重复遍数（默认 1，允许 1..=8）。
    pub repeats: u32,
}

impl Default for MeasureProbeSpec {
    fn default() -> Self {
        Self {
            seconds: DEFAULT_PROBE_SECONDS,
            repeats: DEFAULT_PROBE_REPEATS,
        }
    }
}

impl MeasureProbeSpec {
    /// 校验探针形状：非有限/越界一律 `(字段, E_LEVEL_SEARCH_INVALID 原因)`。
    fn validate(&self) -> Result<(), (String, String)> {
        if !self.seconds.is_finite()
            || !(MIN_PROBE_SECONDS..=MAX_PROBE_SECONDS).contains(&self.seconds)
        {
            return Err((
                "inputs.probe.seconds".to_string(),
                format!(
                    "{E_LEVEL_SEARCH_INVALID}: inputs.probe.seconds must be a finite number in [{MIN_PROBE_SECONDS}, {MAX_PROBE_SECONDS}] (a short probe sweep), got {}",
                    self.seconds
                ),
            ));
        }
        if !(MIN_PROBE_REPEATS..=MAX_PROBE_REPEATS).contains(&self.repeats) {
            return Err((
                "inputs.probe.repeats".to_string(),
                format!(
                    "{E_LEVEL_SEARCH_INVALID}: inputs.probe.repeats must be in [{MIN_PROBE_REPEATS}, {MAX_PROBE_REPEATS}], got {}",
                    self.repeats
                ),
            ));
        }
        Ok(())
    }
}

/// T372b 的输入集合（目标声压 / 显式逐通道电平 / 逐通道带限 / 探针形状）。
///
/// 生产上它由 [`MeasureJobInputs`] 的同名字段填充；单独成形是为了让"闭环编排 + 执行器注入"
/// 能脱离 job 运行时单测（不碰设备、不出声）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MeasureLevelInputs {
    /// 目标峰值声压（dB SPL；Some = 走闭环搜索）。
    #[serde(default)]
    pub target_spl_db: Option<f64>,
    /// 显式的逐通道电平（Some = 不再搜索，直接用这些电平测一次）。
    #[serde(default)]
    pub levels: Option<Vec<MeasureChannelLevel>>,
    /// 逐通道带限（与闭环相互独立）。
    #[serde(default)]
    pub bands: Option<Vec<MeasureChannelBand>>,
    /// 探针扫频形状（只在闭环里用）。
    #[serde(default)]
    pub probe: Option<MeasureProbeSpec>,
}

impl MeasureLevelInputs {
    /// 四个字段全空 = 与 T371 完全一致的行为（不闭环、不带限、不覆盖扫频形状）。
    pub fn is_empty(&self) -> bool {
        self.target_spl_db.is_none()
            && self.levels.is_none()
            && self.bands.is_none()
            && self.probe.is_none()
    }

    /// 探针形状（缺省 = 短扫频 1 s × 1 遍）。
    pub fn probe_spec(&self) -> MeasureProbeSpec {
        self.probe.unwrap_or_default()
    }

    /// 显式逐通道电平（`(channel, dBFS)`，按通道号升序）。
    pub fn explicit_levels(&self) -> Option<Vec<(u32, f64)>> {
        let levels = self.levels.as_ref()?;
        let mut pairs: Vec<(u32, f64)> = levels
            .iter()
            .map(|entry| (entry.channel, entry.level_dbfs))
            .collect();
        pairs.sort_by_key(|(channel, _)| *channel);
        Some(pairs)
    }

    /// 逐通道带限（`(channel, start_hz, end_hz)`，按通道号升序）。
    pub fn channel_bands(&self) -> Vec<(u32, f64, f64)> {
        let mut bands: Vec<(u32, f64, f64)> = self
            .bands
            .as_ref()
            .map(|bands| {
                bands
                    .iter()
                    .map(|entry| (entry.channel, entry.start_hz, entry.end_hz))
                    .collect()
            })
            .unwrap_or_default();
        bands.sort_by_key(|(channel, _, _)| *channel);
        bands
    }

    /// 是否走闭环：给了目标声压、且没有给显式电平（显式电平优先，不再搜索）。
    pub fn wants_closed_loop(&self) -> bool {
        self.target_spl_db.is_some() && self.levels.is_none()
    }
}

/// 本轮 job 的驱动计划（正式测量用：逐通道电平 + 逐通道带限 + 扫频形状）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MeasureLevelPlan {
    /// 逐通道驱动电平（空 = 不传 `--channel-level-dbfs`）。
    pub channel_levels: Vec<(u32, f64)>,
    /// 逐通道带限（空 = 不传 `--channel-band`）。
    pub channel_bands: Vec<(u32, f64, f64)>,
    /// 单遍扫频时长（None = worker 缺省 5 s = 正式测量口径）。
    pub sweep_seconds: Option<f64>,
    /// 重复遍数（None = worker 缺省 3 遍 = 正式测量口径）。
    pub repeats: Option<u32>,
}

/// 本 job 的驱动计划决定（**纯函数**：显式 `levels` > 目标声压闭环 > T371 行为）。
#[derive(Clone, Debug, PartialEq)]
pub enum LevelPlanDecision {
    /// 显式逐通道电平：不跑闭环，只跑一次正式测量。
    Explicit(Vec<(u32, f64)>),
    /// 按目标声压闭环搜索（必须有显式通道列表，校验期已保证）。
    ClosedLoop {
        /// 目标峰值声压（dB SPL）。
        target_spl_db: f64,
        /// 要配平的通道。
        channels: Vec<u32>,
    },
    /// 两个都没给：T371 行为（电平取 `level_dbfs` / worker 缺省，不覆盖扫频形状）。
    Plain,
}

/// 驱动计划的决定（纯函数；生产执行在 [`MeasureJobBackend::level_plan`]）。
///
/// 显式 `levels` 与 `target_spl_db` 同时给时**电平优先**：闭环一次都不跑（用户已经把每一路
/// 电平定死了，再搜索就是覆盖用户的决定）。
pub fn level_plan_decision(
    level_inputs: &MeasureLevelInputs,
    channels: Option<&[u32]>,
) -> LevelPlanDecision {
    if let Some(levels) = level_inputs.explicit_levels() {
        return LevelPlanDecision::Explicit(levels);
    }
    match level_inputs.target_spl_db {
        Some(target_spl_db) => LevelPlanDecision::ClosedLoop {
            target_spl_db,
            channels: channels.unwrap_or_default().to_vec(),
        },
        None => LevelPlanDecision::Plain,
    }
}

/// 一轮探针的执行计划（交给可注入的执行器）。
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeRoundPlan {
    /// 轮次（从 1 开始）。
    pub round: u32,
    /// 本轮每通道驱动电平（首轮 = 起始电平）。
    pub channel_levels: Vec<(u32, f64)>,
    /// 逐通道带限（与正式测量同一条，探针才代表被测的那段频率）。
    pub channel_bands: Vec<(u32, f64, f64)>,
    /// 单遍扫频时长（秒）。
    pub seconds: f64,
    /// 重复遍数。
    pub repeats: u32,
}

impl ProbeRoundPlan {
    /// 某通道本轮实际用的电平（用于填 `LevelProbe::level_dbfs`；找不到给起始电平）。
    pub fn level_for(&self, channel: u32, fallback_dbfs: f64) -> f64 {
        self.channel_levels
            .iter()
            .find(|(planned, _)| *planned == channel)
            .map(|(_, level)| *level)
            .unwrap_or(fallback_dbfs)
    }
}

/// 一轮探针的实测结果：每通道实测峰值 SPL + 这一轮**真实耗时**（秒）。
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeRoundResult {
    /// 本轮每通道实测（`LevelProbe`：通道 / 实际电平 / 实测峰值 SPL）。
    pub probes: Vec<LevelProbe>,
    /// 本轮 worker 实际耗时（秒；含设备 settle，是"这一轮出了多久声"的真实账）。
    pub elapsed_seconds: f64,
}

/// 逐轮记录（`level_search.rounds[]`）：本轮实测 + 状态 + 下一轮电平 + 耗时 + 稳定码/原因。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LevelSearchRound {
    /// 轮次（从 1 开始）。
    pub round: u32,
    /// 本轮每通道实测（通道 / 实际电平 / 实测峰值 SPL）。
    pub probes: Vec<LevelProbe>,
    /// 本轮判决状态。
    pub status: RoundStatus,
    /// 下一轮每通道电平（终态轮为空）。
    pub next_levels: Vec<(u32, f64)>,
    /// 本轮 worker 实际耗时（秒）。
    pub elapsed_seconds: f64,
    /// 稳定错误码（`RoundStatus::code()`；Continue/Converged 为 None）。
    pub code: Option<String>,
    /// 非收敛终态的人读原因（带实测值与差多少 dB）。
    pub reason: Option<String>,
}

/// 一次闭环电平搜索的全过程（= `report.json` 的 `level_search` 段 = `level-search.json`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LevelSearchRun {
    /// 目标峰值声压（dB SPL）。
    pub target_spl_db: f64,
    /// 收敛容差（dB）。
    pub tolerance_db: f64,
    /// 起始驱动电平（dBFS；= 允许的最低驱动电平，不是声压预测）。
    pub start_level_dbfs: f64,
    /// 单轮最大修正步长（dB）。
    pub max_step_db: f64,
    /// 最多探针轮数。
    pub max_rounds: u32,
    /// 探针扫频形状。
    pub probe: MeasureProbeSpec,
    /// 逐轮记录（含失败那一轮；**每一轮**都在）。
    pub rounds: Vec<LevelSearchRound>,
    /// 收敛后的逐通道电平（收敛时才有；失败时为空，绝不用最后一轮冒充）。
    pub final_levels: Vec<(u32, f64)>,
    /// 是否收敛。
    pub converged: bool,
    /// 探针阶段总耗时（秒；逐轮之和）。
    pub total_elapsed_seconds: f64,
}

/// 逐通道电平的 JSON 形状：`[{channel, level_dbfs}]`。
fn level_pairs_json(levels: &[(u32, f64)]) -> Value {
    Value::Array(
        levels
            .iter()
            .map(|(channel, level_dbfs)| json!({"channel": channel, "level_dbfs": level_dbfs}))
            .collect(),
    )
}

impl LevelSearchRun {
    /// `report.json` / `level-search.json` 的 JSON 形状（逐轮每通道实测 SPL 与耗时都在里面）。
    pub fn to_json(&self) -> Value {
        let rounds: Vec<Value> = self
            .rounds
            .iter()
            .map(|round| {
                json!({
                    "round": round.round,
                    "probes": round.probes,
                    "status": round.status,
                    "next_levels": level_pairs_json(&round.next_levels),
                    "elapsed_seconds": round.elapsed_seconds,
                    "code": round.code,
                    "reason": round.reason,
                })
            })
            .collect();
        json!({
            "target_spl_db": self.target_spl_db,
            "tolerance_db": self.tolerance_db,
            "start_level_dbfs": self.start_level_dbfs,
            "max_step_db": self.max_step_db,
            "max_rounds": self.max_rounds,
            "probe": {
                "seconds": self.probe.seconds,
                "repeats": self.probe.repeats,
            },
            "rounds": rounds,
            "final_levels": level_pairs_json(&self.final_levels),
            "converged": self.converged,
            "total_elapsed_seconds": self.total_elapsed_seconds,
        })
    }

    /// 人读的"每一轮到底测到了什么"（进 job 失败消息：绝不静默用最后一轮）。
    pub fn rounds_summary(&self) -> String {
        self.rounds
            .iter()
            .map(|round| {
                let probes: Vec<String> = round
                    .probes
                    .iter()
                    .map(|probe| {
                        let delta = self.target_spl_db - probe.spl_peak_db;
                        format!(
                            "ch{} {:.1} dBFS -> {:.1} dB SPL ({delta:+.1} dB)",
                            probe.channel, probe.level_dbfs, probe.spl_peak_db
                        )
                    })
                    .collect();
                format!(
                    "round {} [{}] {:.1} s: {}",
                    round.round,
                    round.status.as_str(),
                    round.elapsed_seconds,
                    probes.join("; ")
                )
            })
            .collect::<Vec<_>>()
            .join(" | ")
    }
}

/// 闭环搜索的结果：全过程（含失败时的每一轮）与失败原因（None = 收敛）。
///
/// 失败也返回全过程，是为了让调用方先把证据（`level-search.json`）落盘再报错——
/// 否则真机上"没收敛"只剩一行错误信息，每一轮测到多少 dB SPL 全丢了。
#[derive(Clone, Debug, PartialEq)]
pub struct LevelSearchOutcome {
    /// 全过程（每轮实测 + 耗时）。
    pub run: LevelSearchRun,
    /// 失败原因（None = 收敛）。
    pub failure: Option<StageFailure>,
}

/// 闭环电平搜索的编排（**纯逻辑 + 可注入执行器**：不碰设备、不读文件、不成声）。
///
/// `probe` 是唯一接缝：生产实现跑一次 worker 并读回实测 SPL
/// （[`probe_round`]），测试用闭包按「每 dB 电平 = 每 dB SPL」的线性/压缩链路给出实测值。
/// `on_round` 每轮结束后调用（报进度 + 检查取消）。
///
/// 决策全部在 [`next_round`]：本函数只负责"起始电平 -> 打一轮 -> 读实测 -> 问下一轮"，
/// 不解释、不兜底、不把失败轮当结果。
pub fn run_level_search<P, R>(
    config: &LevelSearchConfig,
    channels: &[u32],
    bands: &[(u32, f64, f64)],
    probe_spec: MeasureProbeSpec,
    mut probe: P,
    mut on_round: R,
) -> LevelSearchOutcome
where
    P: FnMut(&ProbeRoundPlan) -> Result<ProbeRoundResult, StageFailure>,
    R: FnMut(&LevelSearchRound) -> Result<(), StageFailure>,
{
    let start_level_dbfs = config.start_level_dbfs();
    let mut rounds: Vec<LevelSearchRound> = Vec::new();
    let mut total_elapsed_seconds = 0.0f64;
    // 首轮电平按通道号排序：下一轮由 next_round 给出（它本来就按通道升序），这样每轮的计划与
    // 报告顺序稳定，计划里的通道集合与回执里的通道集合可以直接比。
    let mut levels = config.initial_levels(channels);
    levels.sort_by_key(|(channel, _)| *channel);

    // 配置非法是"调用方给错"：没有一轮实测可跑，直接带着空过程返回。
    let finish_invalid = |message: LevelSearchError| LevelSearchOutcome {
        run: LevelSearchRun {
            target_spl_db: config.target_spl_db,
            tolerance_db: config.tolerance_db,
            start_level_dbfs,
            max_step_db: config.max_step_db,
            max_rounds: config.max_rounds,
            probe: probe_spec,
            rounds: Vec::new(),
            final_levels: Vec::new(),
            converged: false,
            total_elapsed_seconds: 0.0,
        },
        failure: Some(StageFailure::failed(
            E_LEVEL_SEARCH_INVALID,
            format!(
                "level search configuration rejected (field {:?}): {}",
                message.field(),
                message.message()
            ),
        )),
    };
    let config_error = config.validate().err();
    if let Some(error) = config_error {
        return finish_invalid(error);
    }
    if channels.is_empty() {
        return finish_invalid(LevelSearchError::new(
            E_LEVEL_SEARCH_INVALID,
            Some("channels"),
            "闭环电平搜索必须先知道要配平哪些通道（inputs.channels 为空）",
        ));
    }

    for round in 1..=config.max_rounds {
        let plan = ProbeRoundPlan {
            round,
            channel_levels: levels.clone(),
            channel_bands: bands.to_vec(),
            seconds: probe_spec.seconds,
            repeats: probe_spec.repeats,
        };
        let measured = match probe(&plan) {
            Ok(measured) => measured,
            Err(failure) => {
                return LevelSearchOutcome {
                    run: LevelSearchRun {
                        target_spl_db: config.target_spl_db,
                        tolerance_db: config.tolerance_db,
                        start_level_dbfs,
                        max_step_db: config.max_step_db,
                        max_rounds: config.max_rounds,
                        probe: probe_spec,
                        rounds,
                        final_levels: Vec::new(),
                        converged: false,
                        total_elapsed_seconds,
                    },
                    failure: Some(failure),
                };
            }
        };
        total_elapsed_seconds += measured.elapsed_seconds;
        let run_so_far =
            |rounds: Vec<LevelSearchRound>, final_levels: Vec<(u32, f64)>, converged| {
                LevelSearchRun {
                    target_spl_db: config.target_spl_db,
                    tolerance_db: config.tolerance_db,
                    start_level_dbfs,
                    max_step_db: config.max_step_db,
                    max_rounds: config.max_rounds,
                    probe: probe_spec,
                    rounds,
                    final_levels,
                    converged,
                    total_elapsed_seconds,
                }
            };
        let outcome = match next_round(config, round, &levels, &measured.probes) {
            Ok(outcome) => outcome,
            Err(error) => {
                // 配置在循环前已经校验过，这里只可能是"调用方给错"（防御性）：保留已经跑过的
                // 轮次作为证据，绝不把它们的实测值丢掉。
                return LevelSearchOutcome {
                    run: run_so_far(rounds, Vec::new(), false),
                    failure: Some(StageFailure::failed(
                        E_LEVEL_SEARCH_INVALID,
                        format!(
                            "level search round {round} rejected the levels/probes it was given (field {:?}): {}; the rounds that already ran are kept in the evidence",
                            error.field(),
                            error.message()
                        ),
                    )),
                };
            }
        };
        let entry = LevelSearchRound {
            round,
            probes: outcome.probes.clone(),
            status: outcome.status,
            next_levels: outcome.next_levels.clone().unwrap_or_default(),
            elapsed_seconds: measured.elapsed_seconds,
            code: outcome.code.clone(),
            reason: outcome.reason.clone(),
        };
        if let Err(failure) = on_round(&entry) {
            let mut all = rounds.clone();
            all.push(entry);
            return LevelSearchOutcome {
                run: run_so_far(all, Vec::new(), false),
                failure: Some(failure),
            };
        }
        rounds.push(entry);
        match outcome.status {
            RoundStatus::Continue => {
                // Continue 必有下一轮电平（终态轮才不给）；缺了就按"不可能"处理，不猜。
                let Some(next) = outcome.next_levels.clone() else {
                    return LevelSearchOutcome {
                        run: run_so_far(rounds, Vec::new(), false),
                        failure: Some(StageFailure::failed(
                            E_LEVEL_SEARCH_IMPOSSIBLE,
                            format!(
                                "level search round {round} is marked continue but carries no next levels: refusing to guess the next drive levels"
                            ),
                        )),
                    };
                };
                levels = next;
            }
            RoundStatus::Converged => {
                return LevelSearchOutcome {
                    run: run_so_far(rounds, levels.clone(), true),
                    failure: None,
                };
            }
            RoundStatus::Exhausted | RoundStatus::Impossible => {
                let failure = level_search_failure(config, &rounds);
                return LevelSearchOutcome {
                    run: run_so_far(rounds, Vec::new(), false),
                    failure: Some(failure),
                };
            }
        }
    }
    // 防御性兜底：max_rounds 轮都跑完还没终态（next_round 在第 max_rounds 轮必给 Exhausted，
    // 所以正常走不到这里）。绝不返回"已收敛"。
    LevelSearchOutcome {
        run: LevelSearchRun {
            target_spl_db: config.target_spl_db,
            tolerance_db: config.tolerance_db,
            start_level_dbfs,
            max_step_db: config.max_step_db,
            max_rounds: config.max_rounds,
            probe: probe_spec,
            rounds,
            final_levels: Vec::new(),
            converged: false,
            total_elapsed_seconds,
        },
        failure: Some(StageFailure::failed(
            E_LEVEL_SEARCH_NOT_CONVERGED,
            format!(
                "level search ran {} round(s) without reaching a terminal round: the search never reports convergence without a measured round inside the tolerance",
                config.max_rounds
            ),
        )),
    }
}

/// 非收敛终态 -> job 失败（稳定码 + **每一轮**实测值与耗时；绝不静默用最后一轮）。
fn level_search_failure(config: &LevelSearchConfig, rounds: &[LevelSearchRound]) -> StageFailure {
    let code = rounds
        .last()
        .and_then(|round| round.code.clone())
        .unwrap_or_else(|| E_LEVEL_SEARCH_NOT_CONVERGED.to_string());
    let reason = rounds
        .last()
        .and_then(|round| round.reason.clone())
        .unwrap_or_else(|| "level search ended without a converged round".to_string());
    let run = LevelSearchRun {
        target_spl_db: config.target_spl_db,
        tolerance_db: config.tolerance_db,
        start_level_dbfs: config.start_level_dbfs(),
        max_step_db: config.max_step_db,
        max_rounds: config.max_rounds,
        probe: MeasureProbeSpec::default(),
        rounds: rounds.to_vec(),
        final_levels: Vec::new(),
        converged: false,
        total_elapsed_seconds: rounds.iter().map(|round| round.elapsed_seconds).sum(),
    };
    StageFailure::failed(
        code,
        format!(
            "closed-loop level search for target {:.1} dB SPL did not converge: {}; every probed round (target {:.1}±{:.1} dB SPL, max {} rounds): {}",
            config.target_spl_db,
            reason,
            config.target_spl_db,
            config.tolerance_db,
            config.max_rounds,
            run.rounds_summary()
        ),
    )
}

/// measure-only job 的输入（REST：`inputs`；不读任何上传录音、也不碰 rt-host 会话）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MeasureJobInputs {
    /// 工程 id（None = 配置的默认工程）。
    #[serde(default)]
    pub project: Option<String>,
    /// 要测量的 DAC 通道（None = 工具自己的默认配置）。
    #[serde(default)]
    pub channels: Option<Vec<u32>>,
    /// 驱动电平（dBFS；None = 工具自己的默认配置）。
    #[serde(default)]
    pub level_dbfs: Option<f64>,
    /// 采样率（Hz；None = 工具自己的默认配置）。
    #[serde(default)]
    pub sample_rate_hz: Option<u32>,
    /// 目标峰值声压（dB SPL；T372b：Some = 走闭环逐通道配平，允许 60..=95）。
    #[serde(default)]
    pub target_spl_db: Option<f64>,
    /// 显式的逐通道驱动电平（T372b：Some = 不再搜索，直接用这些电平测一次）。
    #[serde(default)]
    pub levels: Option<Vec<MeasureChannelLevel>>,
    /// 逐通道带限（T372b：与闭环相互独立；None = 全带宽 20 Hz–20 kHz）。
    #[serde(default)]
    pub bands: Option<Vec<MeasureChannelBand>>,
    /// 探针扫频形状（T372b：只在闭环里用；None = 短扫频 1 s × 1 遍）。
    #[serde(default)]
    pub probe: Option<MeasureProbeSpec>,
    /// 多测点位置 id（None = 旧版单点采集，索引条目不带任何 position_* 字段）。
    #[serde(default)]
    pub position_id: Option<String>,
    /// 测点显示标签（只在给 position_id 时允许；trim 后非空且 <=128 字符）。
    #[serde(default)]
    pub position_label: Option<String>,
    /// 测点角色（只在给 position_id 时允许；恰好 "design" 或 "validation"）。
    #[serde(default)]
    pub position_role: Option<String>,
    /// 测点权重（只在给 position_id 时允许；有限数且在 0.05..=2.0）。
    #[serde(default)]
    pub position_weight: Option<f64>,
}

impl MeasureJobInputs {
    /// T372b 的四个新输入（目标声压 / 显式逐通道电平 / 逐通道带限 / 探针形状）。
    ///
    /// 四个都不给 = 空集合 = 与 T371 **逐字一致**的行为（不闭环、不带限、不覆盖扫频形状）。
    pub fn level_inputs(&self) -> MeasureLevelInputs {
        MeasureLevelInputs {
            target_spl_db: self.target_spl_db,
            levels: self.levels.clone(),
            bands: self.bands.clone(),
            probe: self.probe,
        }
    }
}

/// measure-only job 的配置（工程根 + 默认工程 + 工具适配器 + MicProfile 存储）。
#[derive(Clone)]
pub struct MeasureJobConfig {
    /// 工程根（daemon 状态目录下的 `projects/`）。
    pub projects_root: PathBuf,
    /// 默认工程 id（`KHAEN_CAL_MEASURE_PROJECT`）。
    pub default_project: String,
    /// 测量工具适配器。
    pub tool: Arc<dyn MeasureTool>,
    /// MicProfile 存储（T366b：与 daemon/REST 层**同一个**实例；采集设备只看它）。
    ///
    /// 显式注入而不是从 `projects_root` 推导状态目录：推导是隐式约定，布局一变就静默退回
    /// worker 的 `hw:0,0` 缺省（新装机器上采到的往往是 MOTU 自己的输入）。
    pub mic_profile: MicProfileStore,
}

impl MeasureJobConfig {
    /// 构造（默认工程从环境变量读一次，缺省 `default`）。
    ///
    /// `mic_profile` 是调用方手里那个 `MicProfileStore`（生产上即 `JobManagerCalibration`
    /// 与 REST 层共用的实例）：测量 job 的采集设备只从它读，见 [`Self::capture_device`]。
    pub fn new(
        projects_root: PathBuf,
        tool: Arc<dyn MeasureTool>,
        mic_profile: MicProfileStore,
    ) -> Self {
        Self {
            projects_root,
            default_project: default_project_from_env(),
            tool,
            mic_profile,
        }
    }

    /// 本 job 显式传给 worker 的采集设备（T366）：**以已保存的 MicProfile.device 为准**。
    ///
    /// 只从注入的 [`MicProfileStore`] 读（与 REST 层同一个状态目录/实例）；没有可用 profile 时
    /// 给 None——不猜设备，worker 退回自己的缺省 `hw:0,0`（新装机器上那通常是 MOTU 自己的输入，
    /// 采回来近似静音、质量门必然失败，2026-12-14 真机排查）。
    fn capture_device(&self) -> Option<String> {
        capture_device_from_profile(&self.mic_profile.load())
    }
}

/// 默认工程 id（`KHAEN_CAL_MEASURE_PROJECT`；空值/缺省回落 `DEFAULT_PROJECT`）。
pub fn default_project_from_env() -> String {
    std::env::var(PROJECT_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_PROJECT.to_string())
}

/// 规范化 ALSA 设备名：trim；空/缺失 = None（**不编**默认值，让 worker 用它自己的缺省）。
fn normalize_device_name(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// daemon 编排测量时显式传给 worker 的播放设备（T366）：只读 daemon 自己的
/// `KHAEN_ALSA_DEVICE`（未设置/空 = None = 不传，保留 worker 缺省）。
///
/// 不去猜 MOTU 的名字：设备名按机器而变（N150 上是 `hw:CARD=UltraLitemk5,DEV=0`），猜错比
/// 不传更糟——worker 会拿一个打不开的设备名失败，而不是退回它自己的缺省。
fn playback_device_from_env() -> Option<String> {
    let raw = std::env::var(PLAYBACK_DEVICE_ENV).ok();
    normalize_device_name(raw.as_deref())
}

/// 采集设备（T366）：已保存 `MicProfile.device`（如 `hw:CARD=U18dB,DEV=0`）；读不到 profile 就是
/// None（不编设备名，worker 退回自己的缺省 `hw:0,0`）。
fn capture_device_from_profile(load: &MicProfileLoad) -> Option<String> {
    load.profile
        .as_ref()
        .and_then(|profile| normalize_device_name(Some(profile.device.as_str())))
}

/// 工程 id 是否合法：ASCII 字母数字 + `-`/`_`，1..=64 字符，不含路径分隔符与 `..`。
pub fn is_valid_project_id(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_PROJECT_ID_CHARS
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && value != "."
        && value != ".."
}

/// 解析工程 id（输入优先，其次默认；非法值给出稳定字段原因）。
pub fn resolve_project_id(
    inputs: &MeasureJobInputs,
    default_project: &str,
) -> Result<String, (String, String)> {
    if let Some(project) = inputs.project.as_deref() {
        let project = project.trim();
        if !is_valid_project_id(project) {
            return Err((
                "inputs.project".to_string(),
                format!(
                    "inputs.project must be 1..={MAX_PROJECT_ID_CHARS} ASCII letters/digits/-/_ (no path separators), got {project:?}"
                ),
            ));
        }
        return Ok(project.to_string());
    }
    if !is_valid_project_id(default_project) {
        return Err((
            "project".to_string(),
            format!(
                "the configured default project {default_project:?} is not a valid project id (1..={MAX_PROJECT_ID_CHARS} ASCII letters/digits/-/_)"
            ),
        ));
    }
    Ok(default_project.to_string())
}

/// 多测点 position_id 的最大字节数（ASCII）。
const POSITION_ID_MAX_BYTES: usize = 64;
/// 多测点 position_label trim 后的最大字符数。
const POSITION_LABEL_MAX_CHARS: usize = 128;
/// 多测点 position_weight 允许区间。
pub(crate) const POSITION_WEIGHT_MIN: f64 = 0.05;
pub(crate) const POSITION_WEIGHT_MAX: f64 = 2.0;

/// position_id：1..=64 字节 ASCII [A-Za-z0-9_-]。
pub(crate) fn is_valid_position_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= POSITION_ID_MAX_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// position_label：trim 后非空且 <=128 字符。
pub(crate) fn is_valid_position_label(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed.chars().count() <= POSITION_LABEL_MAX_CHARS
}

/// position_role：恰好 "design" 或 "validation"。
pub(crate) fn is_valid_position_role(value: &str) -> bool {
    value == "design" || value == "validation"
}

/// position_weight：有限数且在 0.05..=2.0。
pub(crate) fn is_valid_position_weight(value: f64) -> bool {
    value.is_finite() && (POSITION_WEIGHT_MIN..=POSITION_WEIGHT_MAX).contains(&value)
}

/// 校验本 job 的多测点元数据；任何 position_* 都不给时是空操作（旧行为逐字不变）。
fn validate_measure_position_inputs(inputs: &MeasureJobInputs) -> Result<(), (String, String)> {
    let Some(position_id) = inputs.position_id.as_deref() else {
        for (field, present) in [
            ("position_label", inputs.position_label.is_some()),
            ("position_role", inputs.position_role.is_some()),
            ("position_weight", inputs.position_weight.is_some()),
        ] {
            if present {
                return Err((
                    format!("inputs.{field}"),
                    format!("inputs.{field} requires inputs.position_id"),
                ));
            }
        }
        return Ok(());
    };
    if !is_valid_position_id(position_id) {
        return Err((
            "inputs.position_id".to_string(),
            format!(
                "inputs.position_id must be 1..={POSITION_ID_MAX_BYTES} bytes of ASCII [A-Za-z0-9_-], got {position_id:?}"
            ),
        ));
    }
    if let Some(label) = inputs.position_label.as_deref() {
        if !is_valid_position_label(label) {
            return Err((
                "inputs.position_label".to_string(),
                format!(
                    "inputs.position_label must be non-empty after trimming and at most {POSITION_LABEL_MAX_CHARS} characters"
                ),
            ));
        }
    }
    if let Some(role) = inputs.position_role.as_deref() {
        if !is_valid_position_role(role) {
            return Err((
                "inputs.position_role".to_string(),
                "inputs.position_role must be exactly \"design\" or \"validation\"".to_string(),
            ));
        }
    }
    if let Some(weight) = inputs.position_weight {
        if !is_valid_position_weight(weight) {
            return Err((
                "inputs.position_weight".to_string(),
                format!(
                    "inputs.position_weight must be a finite number in [{POSITION_WEIGHT_MIN}, {POSITION_WEIGHT_MAX}]"
                ),
            ));
        }
    }
    Ok(())
}

/// 服务层/backend 共用的输入校验（返回 `(字段, 原因)`）。
pub fn validate_measure_inputs(inputs: &MeasureJobInputs) -> Result<(), (String, String)> {
    validate_measure_position_inputs(inputs)?;
    if let Some(channels) = &inputs.channels {
        if channels.is_empty() {
            return Err((
                "inputs.channels".to_string(),
                "inputs.channels must not be empty when provided".to_string(),
            ));
        }
        if channels.len() > MAX_MEASURE_CHANNELS {
            return Err((
                "inputs.channels".to_string(),
                format!(
                    "inputs.channels has {} entries; at most {MAX_MEASURE_CHANNELS} channels are supported",
                    channels.len()
                ),
            ));
        }
        let mut seen = Vec::with_capacity(channels.len());
        for channel in channels {
            if seen.contains(channel) {
                return Err((
                    "inputs.channels".to_string(),
                    format!("inputs.channels contains duplicate channel {channel}"),
                ));
            }
            seen.push(*channel);
        }
    }
    if let Some(level) = inputs.level_dbfs {
        if !level.is_finite() || !(RT_HOST_MIN_LEVEL_DBFS..=RT_HOST_MAX_LEVEL_DBFS).contains(&level)
        {
            return Err((
                "inputs.level_dbfs".to_string(),
                format!(
                    "inputs.level_dbfs must be a finite number in [{RT_HOST_MIN_LEVEL_DBFS}, {RT_HOST_MAX_LEVEL_DBFS}]"
                ),
            ));
        }
    }
    if let Some(sample_rate) = inputs.sample_rate_hz {
        if !ALLOWED_SAMPLE_RATES.contains(&sample_rate) {
            return Err((
                "inputs.sample_rate_hz".to_string(),
                format!(
                    "inputs.sample_rate_hz must be one of {ALLOWED_SAMPLE_RATES:?}, got {sample_rate}"
                ),
            ));
        }
    }
    // T372b：目标声压 / 显式逐通道电平 / 逐通道带限 / 探针形状。
    validate_measure_level_inputs(inputs.channels.as_deref(), &inputs.level_inputs())
}

/// 探针阶段的总时长估算（秒）：通道数 × 轮数 ×（每通道固定开销 + 单遍时长 × 遍数）。
///
/// 保守上界（每通道按 6 s 固定开销算：settle 1.2 + pre 1.5 + post 1.5 + 重复间隔），
/// 用来在**碰设备之前**判断整段探针能不能装进 [`MAX_PROBE_TOTAL_SECONDS`]。
pub fn probe_budget_seconds(channel_count: usize, rounds: u32, probe: MeasureProbeSpec) -> f64 {
    let per_channel = PROBE_CHANNEL_OVERHEAD_SECONDS + probe.seconds * f64::from(probe.repeats);
    per_channel * channel_count as f64 * f64::from(rounds.max(1))
}

/// 校验 T372b 的四个新输入（`levels`/`bands` 的通道必须是本次 `channels` 的子集）。
///
/// 返回 `(字段, 稳定码 + 原因)`：稳定码写在 message 首段（`E_MEASURE_CHANNEL` /
/// `E_LEVEL_SEARCH_INVALID`），`details.field` 由 REST 层带出——见 docs/API.md §7.2.1。
pub fn validate_measure_level_inputs(
    channels: Option<&[u32]>,
    level_inputs: &MeasureLevelInputs,
) -> Result<(), (String, String)> {
    if level_inputs.is_empty() {
        return Ok(());
    }
    // 空 channels 表示"worker 自己的缺省"，不是一个可校验的集合。
    let channel_set = channels.filter(|channels| !channels.is_empty());

    if let Some(target) = level_inputs.target_spl_db {
        if !target.is_finite() || !(MIN_TARGET_SPL_DB..=MAX_TARGET_SPL_DB).contains(&target) {
            return Err((
                "inputs.target_spl_db".to_string(),
                format!(
                    "{E_LEVEL_SEARCH_INVALID}: inputs.target_spl_db must be a finite number in [{MIN_TARGET_SPL_DB}, {MAX_TARGET_SPL_DB}] dB SPL, got {target}"
                ),
            ));
        }
    }

    // 闭环要按通道逐个配平：没有显式通道列表就没法给"每一路多少 dBFS"。
    if level_inputs.wants_closed_loop() && channel_set.is_none() {
        return Err((
            "inputs.channels".to_string(),
            format!(
                "{E_MEASURE_CHANNEL}: inputs.channels is required when inputs.target_spl_db is given: the closed-loop balance drives every channel at its own level, so the channel list cannot fall back to the worker default"
            ),
        ));
    }

    if let Some(levels) = &level_inputs.levels {
        if levels.is_empty() {
            return Err((
                "inputs.levels".to_string(),
                "inputs.levels must not be empty when provided (omit it to let the daemon search levels)"
                    .to_string(),
            ));
        }
        let mut seen: Vec<u32> = Vec::with_capacity(levels.len());
        for (index, entry) in levels.iter().enumerate() {
            if !entry.level_dbfs.is_finite()
                || !(RT_HOST_MIN_LEVEL_DBFS..=RT_HOST_MAX_LEVEL_DBFS).contains(&entry.level_dbfs)
            {
                return Err((
                    format!("inputs.levels[{index}].level_dbfs"),
                    format!(
                        "{E_LEVEL_SEARCH_INVALID}: inputs.levels[{index}].level_dbfs must be a finite number in [{RT_HOST_MIN_LEVEL_DBFS}, {RT_HOST_MAX_LEVEL_DBFS}] dBFS, got {}",
                        entry.level_dbfs
                    ),
                ));
            }
            if seen.contains(&entry.channel) {
                return Err((
                    "inputs.levels".to_string(),
                    format!(
                        "{E_MEASURE_CHANNEL}: inputs.levels names channel {} twice: one level per channel",
                        entry.channel
                    ),
                ));
            }
            seen.push(entry.channel);
        }
        let Some(channels) = channel_set else {
            return Err((
                "inputs.channels".to_string(),
                format!(
                    "{E_MEASURE_CHANNEL}: inputs.channels is required when inputs.levels is given: levels must name a subset of the channels this job measures"
                ),
            ));
        };
        for entry in levels {
            if !channels.contains(&entry.channel) {
                return Err((
                    "inputs.levels".to_string(),
                    format!(
                        "{E_MEASURE_CHANNEL}: inputs.levels names channel {} which is not in inputs.channels {channels:?}: a level can only be set for a channel this job actually measures",
                        entry.channel
                    ),
                ));
            }
        }
    }

    if let Some(bands) = &level_inputs.bands {
        if bands.is_empty() {
            return Err((
                "inputs.bands".to_string(),
                "inputs.bands must not be empty when provided (omit it to sweep the full 20 Hz-20 kHz band)"
                    .to_string(),
            ));
        }
        let mut seen: Vec<u32> = Vec::with_capacity(bands.len());
        for (index, entry) in bands.iter().enumerate() {
            for (name, hz) in [("start_hz", entry.start_hz), ("end_hz", entry.end_hz)] {
                if !hz.is_finite() || !(MIN_BAND_HZ..=MAX_BAND_HZ).contains(&hz) {
                    return Err((
                        format!("inputs.bands[{index}].{name}"),
                        format!(
                            "{E_LEVEL_SEARCH_INVALID}: inputs.bands[{index}].{name} must be a finite number in [{MIN_BAND_HZ}, {MAX_BAND_HZ}] Hz, got {hz}"
                        ),
                    ));
                }
            }
            if entry.start_hz >= entry.end_hz {
                return Err((
                    format!("inputs.bands[{index}].start_hz"),
                    format!(
                        "{E_LEVEL_SEARCH_INVALID}: inputs.bands[{index}].start_hz ({}) must be strictly below inputs.bands[{index}].end_hz ({})",
                        entry.start_hz, entry.end_hz
                    ),
                ));
            }
            if seen.contains(&entry.channel) {
                return Err((
                    "inputs.bands".to_string(),
                    format!(
                        "{E_MEASURE_CHANNEL}: inputs.bands names channel {} twice: one band per channel",
                        entry.channel
                    ),
                ));
            }
            seen.push(entry.channel);
        }
        let Some(channels) = channel_set else {
            return Err((
                "inputs.channels".to_string(),
                format!(
                    "{E_MEASURE_CHANNEL}: inputs.channels is required when inputs.bands is given: bands must name a subset of the channels this job measures"
                ),
            ));
        };
        for entry in bands {
            if !channels.contains(&entry.channel) {
                return Err((
                    "inputs.bands".to_string(),
                    format!(
                        "{E_MEASURE_CHANNEL}: inputs.bands names channel {} which is not in inputs.channels {channels:?}: a band can only be set for a channel this job actually measures",
                        entry.channel
                    ),
                ));
            }
        }
    }

    if let Some(probe) = level_inputs.probe {
        probe.validate()?;
    }
    Ok(())
}

/// measure-only job 的 backend：一次 job 一个实例（持有配置与输入）。
pub struct MeasureJobBackend {
    config: MeasureJobConfig,
    inputs: MeasureJobInputs,
    /// T372b：目标声压 / 显式逐通道电平 / 逐通道带限 / 探针形状（由 `inputs` 派生）。
    level_inputs: MeasureLevelInputs,
}

impl MeasureJobBackend {
    /// 构造。
    pub fn new(config: MeasureJobConfig, inputs: MeasureJobInputs) -> Self {
        let level_inputs = inputs.level_inputs();
        Self {
            config,
            inputs,
            level_inputs,
        }
    }

    /// 构造并显式注入 T372b 的输入（测试/嵌入用：不经过 REST 也能跑完整闭环编排）。
    pub fn with_level_inputs(
        config: MeasureJobConfig,
        inputs: MeasureJobInputs,
        level_inputs: MeasureLevelInputs,
    ) -> Self {
        Self {
            config,
            inputs,
            level_inputs,
        }
    }

    /// 本 job 的 T372b 输入。
    pub fn level_inputs(&self) -> &MeasureLevelInputs {
        &self.level_inputs
    }

    /// 解析本 job 的工程 id（输入非法给稳定码）。
    fn project(&self) -> Result<String, StageFailure> {
        resolve_project_id(&self.inputs, &self.config.default_project).map_err(|(field, reason)| {
            StageFailure::failed(E_MEASURE_INPUT, format!("{field}: {reason}"))
        })
    }

    fn project_dir(&self, project: &str) -> PathBuf {
        self.config.projects_root.join(project)
    }

    fn measurement_dir(&self, project: &str) -> PathBuf {
        self.project_dir(project).join(PROJECT_MEASUREMENT_DIR)
    }

    // -----------------------------------------------------------------
    // validate
    // -----------------------------------------------------------------

    fn validate(&mut self, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        ctx.cancel_token().check()?;
        // 真实测量会出声/采音：显式可闻授权（生产上 = 用户在界面点了开始校准）。
        if !ctx.request().audible_sweep_authorized {
            return Err(StageFailure::failed(
                E_MEASURE_INPUT,
                "a measure-only job plays an audible sweep: the job request must set audible_sweep_authorized=true",
            ));
        }
        validate_measure_inputs(&self.inputs).map_err(|(field, reason)| {
            StageFailure::failed(E_MEASURE_INPUT, format!("{field}: {reason}"))
        })?;
        // T372b：闭环探针每一轮都会出声，总时长必须在**碰设备之前**核过预算。
        self.validate_probe_budget()?;
        let project = self.project()?;
        let project_dir = self.project_dir(&project);
        super::measurement_positions::validate_measurement_position(
            &project_dir,
            &project,
            self.inputs.position_id.as_deref(),
            self.inputs.position_role.as_deref(),
            self.inputs.position_label.as_deref(),
            self.inputs.position_weight,
        )
        .map_err(|error| StageFailure::failed(E_MEASURE_INPUT, error.message()))?;
        let measurement_dir = self.measurement_dir(&project);
        fs::create_dir_all(&measurement_dir).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_PROJECT,
                format!(
                    "cannot create the project measurement directory {}: {error}",
                    measurement_dir.display()
                ),
            )
        })?;
        ctx.report_progress(1.0);
        Ok(())
    }

    // -----------------------------------------------------------------
    // measure：调用测量工具 -> 校验 WAV -> 写工程索引 + manifest
    // -----------------------------------------------------------------

    /// 本 job 要发给测量 worker 的请求（T366：设备在这里**显式**填好，不靠环境里恰好有）。
    ///
    /// - `capture_device`：已保存 MicProfile 的 `device`（读不到 = None，worker 用自己的缺省）；
    /// - `playback_device`：daemon 自己的 `KHAEN_ALSA_DEVICE`（未设置 = None）。
    fn measure_request(
        &self,
        project: &str,
        measurement_dir: &Path,
        plan: &MeasureLevelPlan,
    ) -> MeasureRequest {
        let route = self
            .config
            .mic_profile
            .load()
            .profile
            .map(|profile| profile.capture_route);
        let (capture_channels, capture_channel) = route
            .as_ref()
            .map(super::mic::CaptureRoute::worker_capture_selection)
            .unwrap_or((None, None));
        MeasureRequest {
            project: project.to_string(),
            measurement_dir: measurement_dir.to_path_buf(),
            channels: self.inputs.channels.clone(),
            // 逐通道电平与全局电平不同时传：给了逐通道电平，全局值不再出现（worker 里两个口径
            // 并存会让回执根键 level_dbfs 与逐采集的 level_dbfs 对不上）。
            level_dbfs: if plan.channel_levels.is_empty() {
                self.inputs.level_dbfs
            } else {
                None
            },
            sample_rate_hz: self.inputs.sample_rate_hz,
            audible: true,
            playback_device: playback_device_from_env(),
            capture_device: route
                .as_ref()
                .map(|route| route.device.clone())
                .or_else(|| self.config.capture_device()),
            capture_channels,
            capture_channel,
            channel_levels: plan.channel_levels.clone(),
            channel_bands: plan.channel_bands.clone(),
            sweep_seconds: plan.sweep_seconds,
            repeats: plan.repeats,
        }
    }

    /// T372b：探针阶段的总时长必须装进 [`MAX_PROBE_TOTAL_SECONDS`]。
    ///
    /// 在 `validate` 里算：**碰设备之前**失败，不让 job 超时把一轮扫频打断（被打断的扫频既
    /// 不是测量也不是探针，还会在真机上留下一声半截扫频）。
    fn validate_probe_budget(&self) -> Result<(), StageFailure> {
        if !self.level_inputs.wants_closed_loop() {
            return Ok(());
        }
        let channels = self.inputs.channels.clone().unwrap_or_default();
        let probe = self.level_inputs.probe_spec();
        let total = probe_budget_seconds(channels.len(), LEVEL_SEARCH_MAX_ROUNDS, probe);
        if total > MAX_PROBE_TOTAL_SECONDS {
            return Err(StageFailure::failed(
                E_MEASURE_INPUT,
                format!(
                    "the closed-loop level search would run up to {LEVEL_SEARCH_MAX_ROUNDS} probe round(s) on {} channel(s) at {} s x {} repeat(s) plus {PROBE_CHANNEL_OVERHEAD_SECONDS} s of settling/muting per channel = {total:.0} s, above the {MAX_PROBE_TOTAL_SECONDS:.0} s probe budget; shrink inputs.channels or inputs.probe.seconds/repeats",
                    channels.len(),
                    probe.seconds,
                    probe.repeats
                ),
            ));
        }
        Ok(())
    }

    /// 本 job 的闭环搜索配置（T372b，D-050）。
    ///
    /// 起始电平 = [`LevelSearchConfig::min_level_dbfs`]（默认 -60 dBFS）：**不是**声压预测，
    /// 而是"允许的最低驱动电平"。真机实测链路上第一轮是 57 / 70 / 77.9 dB SPL（前置/顶置/
    /// 低音炮），全部低于 80 dB 目标；任何链路都不可能在第一轮被推响。
    /// 步长上限 12 dB 且 `step = clamp(实测误差, ±max_step)`：从下往上时永远不越过目标。
    fn level_search_config(&self, target_spl_db: f64) -> LevelSearchConfig {
        LevelSearchConfig {
            target_spl_db,
            tolerance_db: DEFAULT_TOLERANCE_DB,
            max_rounds: LEVEL_SEARCH_MAX_ROUNDS,
            start_offset_db: DEFAULT_MIN_LEVEL_DBFS,
            max_step_db: LEVEL_SEARCH_MAX_STEP_DB,
            min_level_dbfs: DEFAULT_MIN_LEVEL_DBFS,
            max_level_dbfs: DEFAULT_MAX_LEVEL_DBFS,
        }
    }

    /// 决定本 job 的驱动计划（T372b）：**显式 levels > 闭环搜索 > 不覆盖（T371 行为）**。
    ///
    /// 闭环的全过程（每轮实测 SPL 与耗时）会先写进 job 目录的 `level-search.json`，
    /// 失败时也写——真机上"没收敛"必须能看到每一轮到底测到多少 dB SPL。
    fn level_plan(
        &mut self,
        ctx: &mut StageCtx<'_>,
        project: &str,
        mic_profile: &super::mic::MicProfile,
    ) -> Result<MeasureLevelPlan, StageFailure> {
        let bands = self.level_inputs.channel_bands();
        // 显式 levels > 闭环 > T371 行为（决策是纯函数，单测直接断言；这里只执行）。
        let target_spl_db = match level_plan_decision(
            &self.level_inputs,
            self.inputs.channels.as_deref(),
        ) {
            // ① 显式逐通道电平：完全不跑闭环（只跑一次正式测量）。
            LevelPlanDecision::Explicit(levels) => {
                return Ok(MeasureLevelPlan {
                    channel_levels: levels,
                    channel_bands: bands,
                    sweep_seconds: None,
                    repeats: None,
                })
            }
            // ② 都没给：T371 的行为（不传逐通道电平；带限照传）。
            LevelPlanDecision::Plain => {
                return Ok(MeasureLevelPlan {
                    channel_levels: Vec::new(),
                    channel_bands: bands,
                    sweep_seconds: None,
                    repeats: None,
                })
            }
            LevelPlanDecision::ClosedLoop { target_spl_db, .. } => {
                let calibration = mic_profile.spl_calibration();
                if !calibration.calibrated {
                    return Err(StageFailure::failed(
                            E_MEASURE_INPUT,
                            format!(
                                "target_spl_db={target_spl_db} requires a calibrated microphone/interface chain (sensitivity + preamp gain + ADC reference); current chain is uncalibrated: {}",
                                calibration.reasons.join("; ")
                            ),
                        ));
                }
                target_spl_db
            }
        };

        // ③ 闭环：从允许的最低驱动电平往上逼近目标声压。
        let channels = self.inputs.channels.clone().unwrap_or_default();
        let config = self.level_search_config(target_spl_db);
        let probe_spec = self.level_inputs.probe_spec();
        let probe_root = ctx.artifacts_dir().join(PROBE_SUBDIR);
        let tool = self.config.tool.clone();
        let calibration = mic_profile.spl_calibration();
        let route = &mic_profile.capture_route;
        let (capture_channels, capture_channel) = route.worker_capture_selection();
        let playback_device = playback_device_from_env();
        let context = ProbeContext {
            tool: &tool,
            probe_root: &probe_root,
            project,
            sample_rate_hz: self.inputs.sample_rate_hz,
            playback_device: playback_device.as_deref(),
            capture_device: Some(route.device.as_str()),
            capture_channels,
            capture_channel,
            calibration: Some(&calibration),
        };
        let start_level_dbfs = config.start_level_dbfs();
        let total_rounds = config.max_rounds.max(1);
        let mut finished_rounds = 0u32;
        let outcome = run_level_search(
            &config,
            &channels,
            &bands,
            probe_spec,
            |round_plan| probe_round(&context, round_plan, start_level_dbfs),
            |_round| {
                finished_rounds = finished_rounds.saturating_add(1);
                // 探针占 measure stage 的 5%..40%，正式测量接在后面。
                let ratio = f64::from(finished_rounds) / f64::from(total_rounds);
                ctx.report_progress((0.05 + 0.35 * ratio) as f32);
                ctx.cancel_token().check()
            },
        );
        // 证据先落盘（成功/失败都写；一个 job 只写一次，避免 E_ARTIFACT_IMMUTABLE）。
        if let Ok(bytes) = serde_json::to_vec_pretty(&outcome.run.to_json()) {
            let _ = ctx.write_artifact(
                ArtifactKind::Other("measure_level_search".to_string()),
                LEVEL_SEARCH_ARTIFACT,
                &bytes,
                LEVEL_SEARCH_SCHEMA,
            );
        }
        if let Some(failure) = outcome.failure {
            return Err(failure);
        }
        Ok(MeasureLevelPlan {
            channel_levels: outcome.run.final_levels,
            channel_bands: bands,
            sweep_seconds: None,
            repeats: None,
        })
    }

    fn run_measurement(&mut self, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        ctx.cancel_token().check()?;
        // 采集设备必须来自有效的已保存 MicProfile；不得静默退回测量工具的缺省设备。
        let mic_load = self.config.mic_profile.load();
        let mic_profile = match mic_load.profile {
            Some(profile) => profile,
            None => {
                return Err(StageFailure::failed(
                    E_MEASURE_INPUT,
                    format!(
                        "no valid saved microphone profile: {}; refusing to let the measurement worker fall back to its default capture device",
                        mic_load.reasons.join("; ")
                    ),
                ))
            }
        };
        let project = self.project()?;
        let project_dir = self.project_dir(&project);
        let measurement_dir = self.measurement_dir(&project);
        fs::create_dir_all(&measurement_dir).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_PROJECT,
                format!(
                    "cannot create the project measurement directory {}: {error}",
                    measurement_dir.display()
                ),
            )
        })?;
        // T372b：先决定驱动计划（显式逐通道电平 / 目标声压闭环 / 都不给 = T371 行为）。
        // 闭环的探针会出声，所以计划定完再检查一次取消（预算已在 validate 里核过）。
        let plan = self.level_plan(ctx, &project, &mic_profile)?;
        ctx.cancel_token().check()?;
        ctx.report_progress(0.5);
        // 每次采集写入按 job 隔离的不可变目录，成功校验后才更新有效索引；
        // 后续采集失败不会覆盖任何已提交的 A/B 录音。
        let job_id = ctx.job_id().to_string();
        let capture_dir = measurement_dir.join(CAPTURE_TAKES_DIR).join(&job_id);
        if capture_dir.exists() {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "capture directory {} already exists; refusing to overwrite an immutable capture",
                    capture_dir.display()
                ),
            ));
        }
        fs::create_dir_all(&capture_dir).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "cannot create immutable capture directory {}: {error}",
                    capture_dir.display()
                ),
            )
        })?;
        // T366：设备显式传给 worker（采集以 MicProfile 为准、播放取 daemon 自己的
        // KHAEN_ALSA_DEVICE），不依赖 daemon 环境里恰好有 worker 需要的那两个缺省变量。
        let request = self.measure_request(&project, &capture_dir, &plan);
        // 工具执行在非实时线程（本 stage）；任何失败都如实进 job error（不伪造测量数据）。
        // T382：worker 可取消（取消时 kill + wait 回收，不留占设备的进程）；失败时把 worker
        // 退出码/pid/是否回收/输出尾部写进 job `error.details` 与失败版 `report.json`。
        let cancel = ctx.cancel_token();
        if let Err(error) = self
            .config
            .tool
            .measure_cancellable(&request, &|| cancel.is_requested())
        {
            let failure = tool_failure("measurement tool failed", &error);
            self.record_tool_failure(ctx, &project, &error);
            return Err(failure);
        }
        ctx.report_progress(0.6);
        ctx.cancel_token().check()?;
        // 只认文件：读工具回执，逐份校验 WAV（路径在工程目录内、sha256/bytes/头字段一致）。
        let receipt = read_tool_receipt(&capture_dir)
            .map_err(|error| StageFailure::failed(error.code, error.message))?;
        let verified = verify_captures(&capture_dir, &receipt)?;
        // T371：每份采集自己的电平/扫频声明（回执畸形就失败，不把猜出来的声明写进工程索引）。
        let declarations = receipt_stimulus_declarations(&receipt)
            .map_err(|reason| StageFailure::failed(E_MEASURE_CAPTURE, reason))?;
        ctx.report_progress(0.8);
        let receipt_bytes = fs::read(capture_dir.join(TOOL_RECEIPT_FILE)).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "cannot re-read the measurement tool receipt {} to record its sha256: {error}",
                    capture_dir.join(TOOL_RECEIPT_FILE).display()
                ),
            )
        })?;
        // T365：同一工程分批测量要"累加"——写索引前读回上一份工程索引，把本次没测的声道并进来
        // （同声道以本次为准）。上一份读不出来就整份不合并（不猜），原因写进索引供排查。
        let index_path = measurement_dir.join(PROJECT_MEASUREMENT_INDEX);
        let previous_index = read_previous_index(&index_path, &project);
        let artifact_prefix = format!("{CAPTURE_TAKES_DIR}/{job_id}");
        let mut index = capture_index_json(
            &job_id,
            &project,
            &receipt,
            &receipt_bytes,
            &verified,
            &declarations,
            &self.inputs,
            previous_index,
            &artifact_prefix,
        );
        if let Some(object) = index.as_object_mut() {
            // M1-03：不只记录展示字段，还固化可复核的档案身份与版本。
            // id 标识“哪份麦克风校准/朝向/序列号”；version 还覆盖本次保存绑定到的采集设备与保存时刻。
            // 两段都不含秘密；保存新的有效档案（哪怕改 device）都会改变 version。
            let identity_material = format!(
                "khaen-mic-profile-id/v1\0{}\0{}\0{}",
                mic_profile.serial, mic_profile.orientation, mic_profile.cal_sha256
            );
            let profile_id = khaen_host::sha256_hex(identity_material.as_bytes());
            let version_material = format!(
                "khaen-mic-profile-version/v1\0{profile_id}\0{}\0{}",
                mic_profile.device, mic_profile.updated_at
            );
            let version = khaen_host::sha256_hex(version_material.as_bytes());
            object.insert(
                "mic_profile".to_string(),
                json!({
                    "profile_id": profile_id,
                    "version": version,
                    "device": mic_profile.device,
                    "serial": mic_profile.serial,
                    "orientation": mic_profile.orientation,
                    "cal_sha256": mic_profile.cal_sha256,
                    "updated_at": mic_profile.updated_at,
                    "format": mic_profile.format,
                    "vendor": mic_profile.vendor,
                    "model": mic_profile.model,
                    "sensitivity_dbv_per_pa": mic_profile.sensitivity_dbv_per_pa,
                    "capture_route": mic_profile.capture_route.to_json(),
                    "interface_calibration": mic_profile.interface_calibration.as_ref().map(super::mic::InterfaceCalibration::to_json),
                    "calibration": mic_profile.calibration_state_json(),
                    "source": "saved-profile",
                }),
            );
        }
        let index_bytes = serde_json::to_vec_pretty(&index).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!("cannot serialize the measurement index: {error}"),
            )
        })?;
        super::store::write_atomic(&index_path, &index_bytes, 0o644).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_PROJECT,
                format!(
                    "cannot write the measurement index {}: {error}",
                    index_path.display()
                ),
            )
        })?;
        // 工程根 manifest.sha256：覆盖 measurement/ 下全部文件（含索引与回执）。
        let (manifest_text, manifest_sha256) = write_project_manifest(&project_dir)?;
        let manifest_bytes = manifest_text.len();
        ctx.report_progress(0.9);
        // job 目录内的索引拷贝（登记进 job ledger 与 artifacts.manifest.json）。
        ctx.write_artifact(
            ArtifactKind::Other("measure_capture_index".to_string()),
            CAPTURE_INDEX_ARTIFACT,
            &index_bytes,
            CAPTURE_INDEX_SCHEMA,
        )?;
        // 让后面的 report 能引用本次 manifest 身份（重读校验时以磁盘上的为准）。
        let _ = (manifest_sha256, manifest_bytes);
        ctx.report_progress(1.0);
        Ok(())
    }

    /// T382：测量失败时把诊断写进 job 目录的 `report.json`（失败版）。
    ///
    /// 现场证据（worker 退出码、pid、是否回收、输出尾部）必须随 job 留得下来；写盘失败
    /// **不掩盖**真实错误（错误码/消息/`error.details` 已经是第一现场，这里只是耐久副本）。
    fn record_tool_failure(&self, ctx: &StageCtx<'_>, project: &str, error: &MeasureError) {
        let report = tool_failure_report(&ctx.job_id().to_string(), project, error);
        let Ok(bytes) = serde_json::to_vec_pretty(&report) else {
            return;
        };
        let _ = ctx.write_artifact(
            ArtifactKind::Other("measure_report".to_string()),
            REPORT_ARTIFACT,
            &bytes,
            FAILURE_REPORT_SCHEMA,
        );
    }

    // -----------------------------------------------------------------
    // bundle：复核工程 manifest + 写 report.json（不 apply、不产 plan）
    // -----------------------------------------------------------------

    fn bundle(&mut self, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        ctx.cancel_token().check()?;
        let project = self.project()?;
        let project_dir = self.project_dir(&project);
        let measurement_dir = self.measurement_dir(&project);
        let index_path = measurement_dir.join(PROJECT_MEASUREMENT_INDEX);
        let index_bytes = fs::read(&index_path).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "cannot read the measurement index {}: {error}; the measure-only job has no recorded measurement to bundle",
                    index_path.display()
                ),
            )
        })?;
        let index: Value = serde_json::from_slice(&index_bytes).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!("measurement index is not valid JSON: {error}"),
            )
        })?;
        let captures = index
            .get("captures")
            .and_then(Value::as_array)
            .filter(|captures| !captures.is_empty())
            .ok_or_else(|| {
                StageFailure::failed(
                    E_MEASURE_CAPTURE,
                    "measurement index has no non-empty captures array: refuse to report a measurement without captured WAV files",
                )
            })?;
        let mut entries = Vec::with_capacity(captures.len());
        let mut total_frames = 0u64;
        let mut total_bytes = 0u64;
        for capture in captures {
            ctx.cancel_token().check()?;
            let artifact = capture
                .get("artifact")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    StageFailure::failed(
                        E_MEASURE_CAPTURE,
                        "measurement index capture has no string field artifact",
                    )
                })?;
            let path = safe_join(&measurement_dir, artifact)?;
            let bytes = fs::read(&path).map_err(|error| {
                StageFailure::failed(
                    E_MEASURE_CAPTURE,
                    format!(
                        "captured WAV {} cannot be re-read for the bundle: {error}",
                        path.display()
                    ),
                )
            })?;
            let actual = sha256_hex(&bytes);
            let declared = capture
                .get("sha256")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    StageFailure::failed(
                        E_MEASURE_CAPTURE,
                        "measurement index capture has no string field sha256",
                    )
                })?;
            if !actual.eq_ignore_ascii_case(declared.trim()) {
                return Err(StageFailure::failed(
                    E_MEASURE_CAPTURE,
                    format!(
                        "captured WAV {artifact} hashes to {actual}, but the measurement index declares {}: the project measurement directory was modified after the job recorded it",
                        declared.trim()
                    ),
                ));
            }
            total_frames = total_frames
                .saturating_add(capture.get("frames").and_then(Value::as_u64).unwrap_or(0));
            total_bytes = total_bytes.saturating_add(bytes.len() as u64);
            entries.push(measure_report_capture_entry(capture, bytes.len(), &actual));
        }
        ctx.report_progress(0.5);
        let (manifest_text, manifest_sha256) = verify_project_manifest(&project_dir)?;
        // T372b：measure stage 写下的电平搜索证据（没走闭环时不存在 -> null + 原因）。
        let level_search = read_level_search_artifact(&ctx.artifacts_dir());
        ctx.report_progress(0.7);
        let report = json!({
            "schema": MEASURE_REPORT_SCHEMA,
            "job_id": ctx.job_id().to_string(),
            "kind": "single_point_measure",
            "generated_unix": unix_now(),
            "project": project,
            "project_dir": project_dir.display().to_string(),
            "measurement_dir": measurement_dir.display().to_string(),
            "tool": index.get("tool").cloned().unwrap_or(Value::Null),
            "tool_version": index.get("tool_version").cloned().unwrap_or(Value::Null),
            "recorded_unix": index.get("recorded_unix").cloned().unwrap_or(Value::Null),
            "imported_unix": index.get("imported_unix").cloned().unwrap_or(Value::Null),
            "measurement_index": {
                "artifact": CAPTURE_INDEX_ARTIFACT,
                "path": index_path.display().to_string(),
                "sha256": sha256_hex(&index_bytes),
                "bytes": index_bytes.len(),
            },
            "project_manifest": {
                "path": project_dir.join(PROJECT_MANIFEST_FILE).display().to_string(),
                "sha256": manifest_sha256,
                "bytes": manifest_text.len(),
            },
            "points": entries.len(),
            "frames": total_frames,
            "total_bytes": total_bytes,
            "captures": entries,
            "verdict": Value::Null,
            "verdict_reason": "a measure-only job records captured WAV bytes + sha256 into the project directory; it does not run a closed-loop quality gate, solve a design, compile a plan or apply anything, so it reports no PASS",
            "plan": {
                "available": false,
                "reason": "the measure-only job never solves or compiles: no plan.bin/compile-report.json is produced. targets/solution/plan are later project stages",
            },
            "design": {
                "available": false,
                "reason": "no design/quality artifact exists for this job; IR extraction, quality gates and the FIR design are daemon-offline work that consumes these WAV files",
            },
            "applied": false,
            // T372b：闭环逐通道配平的全过程（目标声压/容差/起始电平/每轮每通道实测 SPL 与耗时/
            // 状态/下一轮电平/收敛电平/是否收敛）。没走闭环时是 null（原因见 level_search_note）。
            "level_search": level_search.clone().unwrap_or(Value::Null),
            "level_search_note": if level_search.is_some() {
                "level_search records every probe round of the closed-loop per-channel drive balance (round -> per-channel measured SPL and elapsed seconds); the recorded captures were measured at final_levels"
            } else {
                "this job did not run the closed-loop level search: inputs.target_spl_db was not given (or explicit inputs.levels pinned every channel), so the drive levels come from inputs.level_dbfs / the worker default"
            },
            "notes": [
                "captured WAV files live in <project>/measurement/capture/ and are sealed by <project>/manifest.sha256 (sha256sum format)",
                "probe WAV files of the closed-loop level search live in <job artifacts>/probe/round-<N>/ and are NOT part of the project measurement index: they only carry the measured level of each channel",
                "every sha256 in this report was recomputed by the daemon from the bytes on disk and compared with the measurement index before the report was written",
                "the job never touches the running data plane: applying a plan is a separate project stage that does not exist yet",
            ],
        });
        let report_bytes = serde_json::to_vec_pretty(&report).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!("cannot serialize report.json: {error}"),
            )
        })?;
        ctx.write_artifact(
            ArtifactKind::Other("measure_report".to_string()),
            REPORT_ARTIFACT,
            &report_bytes,
            &format!("khaen-measure-report/{}", sha256_hex(&report_bytes)),
        )?;
        ctx.report_progress(1.0);
        Ok(())
    }
}

impl CalibrationJobBackend for MeasureJobBackend {
    fn run_stage(&mut self, stage: JobStage, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        match stage {
            JobStage::Validate => self.validate(ctx),
            JobStage::Measure => self.run_measurement(ctx),
            JobStage::Bundle => self.bundle(ctx),
            other => Err(StageFailure::failed(
                E_MEASURE_INPUT,
                format!(
                    "stage {} is not part of the single_point_measure plan (validate -> measure -> bundle)",
                    other.as_str()
                ),
            )),
        }
    }
}

/// 校验工具交回的每份采集 WAV（路径在工程测量目录内、sha256/bytes/头字段与回执一致）。
fn verify_captures(
    measurement_dir: &Path,
    receipt: &super::measure_tool::ToolReceipt,
) -> Result<Vec<VerifiedCapture>, StageFailure> {
    // 不做 fs::canonicalize：Windows 上某些 temp/subst 盘会返回 os error 1；改成"路径必须是
    // 工程测量目录下的普通相对路径"的词典序检查 + 逐组件拒绝 .. / 绝对路径。
    let mut verified = Vec::with_capacity(receipt.captures.len());
    let mut total_bytes = 0u64;
    let mut seen_channels: Vec<u32> = Vec::new();
    for capture in &receipt.captures {
        if seen_channels.contains(&capture.channel) {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "measurement tool reported channel {} twice: a channel must have exactly one capture",
                    capture.channel
                ),
            ));
        }
        seen_channels.push(capture.channel);
        let relative = capture.path.strip_prefix(measurement_dir).map_err(|_| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "measurement tool reported capture {} outside the project measurement directory {}: the daemon only records files the tool wrote into its requested output directory",
                    capture.path.display(),
                    measurement_dir.display()
                ),
            )
        })?;
        let mut normal = true;
        for component in relative.components() {
            if !matches!(component, Component::Normal(_)) {
                normal = false;
                break;
            }
        }
        if !normal || relative.as_os_str().is_empty() {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "measurement tool reported capture {} with a non-normal relative path: refusing to record a path that can escape the project measurement directory",
                    capture.path.display()
                ),
            ));
        }
        let metadata = fs::symlink_metadata(&capture.path).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} cannot be inspected: {error}",
                    capture.path.display()
                ),
            )
        })?;
        if !metadata.file_type().is_file() {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} is not a regular file",
                    capture.path.display()
                ),
            ));
        }
        let size = metadata.len();
        if size == 0 || size > MAX_CAPTURE_WAV_BYTES {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} is {size} bytes (expected 1..={MAX_CAPTURE_WAV_BYTES})",
                    capture.path.display()
                ),
            ));
        }
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > MAX_CAPTURE_TOTAL_BYTES {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "the measurement totals {total_bytes} bytes, above the {MAX_CAPTURE_TOTAL_BYTES} byte limit"
                ),
            ));
        }
        let bytes = fs::read(&capture.path).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} cannot be read: {error}",
                    capture.path.display()
                ),
            )
        })?;
        if bytes.len() as u64 != size {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} changed while it was read ({} bytes on disk, {} read)",
                    capture.path.display(),
                    size,
                    bytes.len()
                ),
            ));
        }
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(capture.sha256.trim()) {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} hashes to {actual}, but the measurement tool receipt declares {}: refusing to record unverified bytes",
                    capture.path.display(),
                    capture.sha256.trim()
                ),
            ));
        }
        let Some(header) = parse_wav_header(&bytes) else {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} is not a supported RIFF/WAVE file (PCM 16/24/32 or IEEE float 32, 1..=8 channels): refusing to record an unreadable capture",
                    capture.path.display()
                ),
            ));
        };
        if header.sample_rate_hz != capture.sample_rate_hz {
            return Err(capture_mismatch(
                capture,
                "sample_rate_hz",
                u64::from(header.sample_rate_hz),
            ));
        }
        if header.channels != capture.channels {
            return Err(capture_mismatch(
                capture,
                "channels",
                u64::from(header.channels),
            ));
        }
        if header.frames != capture.frames {
            return Err(capture_mismatch(capture, "frames", header.frames));
        }
        // artifact 是相对工程测量目录的路径（含工具自己建的 capture/ 段），不重复加前缀。
        let relative = relative.to_string_lossy().replace('\\', "/");
        verified.push(VerifiedCapture {
            channel: capture.channel,
            artifact: relative,
            bytes: bytes.len() as u64,
            sha256: actual,
            sample_rate_hz: header.sample_rate_hz,
            channels: header.channels,
            frames: header.frames,
            recorded_unix: capture.recorded_unix,
        });
    }
    if verified.is_empty() {
        return Err(StageFailure::failed(
            E_MEASURE_CAPTURE,
            "the measurement tool receipt carried no captures",
        ));
    }
    Ok(verified)
}

/// 测量工具/守卫失败 -> job stage 失败（T382）。
///
/// 取消保留 `cancelled` 语义（job 终态 = cancelled，不冒充 failed）；机器可读细节走
/// `StageFailure::details`（= job `error.details`，REST 只在非空时出现），**message 只有人话**。
fn tool_failure(context: &str, error: &MeasureError) -> StageFailure {
    let message = format!("{context}: {}", error.message);
    let failure = if error.cancelled {
        StageFailure::cancelled(message)
    } else {
        StageFailure::failed(error.code.clone(), message)
    };
    failure.with_details(failure_details(&error.details))
}

/// `MeasureError.details`（JSON 值）-> job 失败细节（扁平、可点）。
///
/// 只搬扁平标量：文本/整数/无符号/布尔/null。嵌套对象/数组不进 job 失败体——约定是
/// "点得到的键"；大块内容（例如完整的 worker 输出）写进失败版 `report.json`。
fn failure_details(details: &BTreeMap<String, Value>) -> BTreeMap<String, FailureDetail> {
    let mut mapped = BTreeMap::new();
    for (key, value) in details {
        let detail = if let Some(text) = value.as_str() {
            FailureDetail::Text(text.to_string())
        } else if let Some(flag) = value.as_bool() {
            FailureDetail::Bool(flag)
        } else if let Some(number) = value.as_i64() {
            FailureDetail::Integer(number)
        } else if let Some(number) = value.as_u64() {
            FailureDetail::Unsigned(number)
        } else if value.is_null() {
            FailureDetail::Null
        } else {
            // 嵌套对象/数组不进 job 失败体（扁平、可点）；大块内容走 report.json。
            continue;
        };
        mapped.insert(key.clone(), detail);
    }
    mapped
}

/// 测量阶段失败时 job 目录里的 `report.json`（失败版，schema `FAILURE_REPORT_SCHEMA`）。
///
/// 为什么失败也要写：2026-12-14 真机 job-0065 只剩一行 `E_MEASURE_TOOL` +
/// "exit status: 4"，worker 到底卡在哪个 PCM、是不是还在跑、最后几行日志是什么全丢了。
fn tool_failure_report(job_id: &str, project: &str, error: &MeasureError) -> Value {
    let worker_started = error
        .details
        .get("worker_started")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    json!({
        "schema": FAILURE_REPORT_SCHEMA,
        "job_id": job_id,
        "kind": "single_point_measure",
        "generated_unix": unix_now(),
        "project": project,
        "failed": true,
        "cancelled": error.cancelled,
        "error": {
            "code": error.code,
            "message": error.message,
            "details": error.details_json().unwrap_or_else(|| json!({})),
        },
        "verdict": Value::Null,
        "verdict_reason": "the measure stage failed, so nothing is recorded as measured: this report is the failure evidence (worker exit code / pid / whether it was reaped / output tail), never a PASS",
        "worker": {
            "started": worker_started,
            "exit_code": error.details.get("exit_code").cloned().unwrap_or(Value::Null),
            "pid": error.details.get("worker_pid").cloned().unwrap_or(Value::Null),
            "reaped": error.details.get("worker_reaped").cloned().unwrap_or(Value::Null),
            "timed_out": error.details.get("timed_out").cloned().unwrap_or(Value::Null),
            "output_tail": error.details.get("worker_output").cloned().unwrap_or(Value::Null),
        },
        "plan": {
            "available": false,
            "reason": "the measure stage failed before a plan could exist (the measure-only job never compiles a plan)",
        },
        "design": {
            "available": false,
            "reason": "the measure stage failed before a design could exist (no IR/quality/solve ran)",
        },
        "applied": false,
        "notes": [
            "this is the failure variant of report.json, written by the measure stage; the success variant (captures + sha256) is written by the bundle stage",
            "worker.output_tail keeps the last lines of the worker's stdout/stderr (at most 4096 bytes from the end)",
        ],
    })
}

fn capture_mismatch(capture: &MeasuredCapture, field: &str, actual: u64) -> StageFailure {
    StageFailure::failed(
        E_MEASURE_CAPTURE,
        format!(
            "captured WAV {} header {field} is {actual}, but the measurement tool receipt declares a different value: the receipt is not trusted over the bytes",
            capture.path.display()
        ),
    )
}

// ---------------------------------------------------------------------------
// T372b：探针（闭环电平搜索的一次测量）——worker 写进 job 目录，daemon 只读峰值
// ---------------------------------------------------------------------------

/// 一轮探针的执行上下文（真实实现只依赖这些；测试用闭包完全绕过它，不碰设备）。
struct ProbeContext<'a> {
    /// 测量工具适配器。
    tool: &'a Arc<dyn MeasureTool>,
    /// 探针产物根目录（job 的 artifacts 目录下的 `probe/`）。
    probe_root: &'a Path,
    /// 工程 id（写进回执；探针产物**不**落这个工程）。
    project: &'a str,
    /// 采样率（None = worker 缺省）。
    sample_rate_hz: Option<u32>,
    /// 播放设备（None = 不传，worker 用自己的缺省）。
    playback_device: Option<&'a str>,
    /// 采集设备（None = 不传，worker 用自己的缺省）。
    capture_device: Option<&'a str>,
    /// 采集宽度（None = worker 缺省 2）。
    capture_channels: Option<u16>,
    /// 单一输入端物理通道索引（None = worker 缺省 0）。
    capture_channel: Option<u16>,
    /// 本轮探针使用的标定链（None = 旧默认常数，仅测试/兼容路径）。
    calibration: Option<&'a SplCalibration>,
}

/// 跑一轮探针：worker 写进 `<job artifacts>/probe/round-<N>/`（**不进**工程 measurement 索引），
/// daemon 读回每通道采集的峰值 SPL。
///
/// 与正式测量的差别只有两处：输出目录是 job 目录下的临时子目录、扫频是 `plan.seconds`/
/// `plan.repeats` 的**短扫频**。设备、音频通路、UMIK 口径与正式测量完全同一条。
fn probe_round(
    context: &ProbeContext<'_>,
    plan: &ProbeRoundPlan,
    fallback_level_dbfs: f64,
) -> Result<ProbeRoundResult, StageFailure> {
    let round_dir = context.probe_root.join(format!("round-{}", plan.round));
    fs::create_dir_all(&round_dir).map_err(|error| {
        StageFailure::failed(
            E_MEASURE_PROJECT,
            format!(
                "cannot create the probe round directory {}: {error}",
                round_dir.display()
            ),
        )
    })?;
    let channels: Vec<u32> = plan
        .channel_levels
        .iter()
        .map(|(channel, _)| *channel)
        .collect();
    let request = MeasureRequest {
        project: context.project.to_string(),
        measurement_dir: round_dir.clone(),
        channels: Some(channels.clone()),
        // 逐通道电平走 channel_levels；不给全局 level_dbfs（否则 worker 里两个电平口径并存）。
        level_dbfs: None,
        sample_rate_hz: context.sample_rate_hz,
        audible: true,
        playback_device: context.playback_device.map(str::to_string),
        capture_device: context.capture_device.map(str::to_string),
        capture_channels: context.capture_channels,
        capture_channel: context.capture_channel,
        channel_levels: plan.channel_levels.clone(),
        channel_bands: plan.channel_bands.clone(),
        sweep_seconds: Some(plan.seconds),
        repeats: Some(plan.repeats),
    };
    let started = Instant::now();
    context.tool.measure(&request).map_err(|error| {
        tool_failure(
            &format!(
                "probe round {} (short sweep {} s x {} repeats on {} channel(s)) failed",
                plan.round,
                plan.seconds,
                plan.repeats,
                channels.len()
            ),
            &error,
        )
    })?;
    let elapsed_seconds = started.elapsed().as_secs_f64();
    let receipt = read_tool_receipt(&round_dir)
        .map_err(|error| StageFailure::failed(error.code, error.message))?;
    let mut probes = Vec::with_capacity(receipt.captures.len());
    let mut seen: Vec<u32> = Vec::with_capacity(receipt.captures.len());
    for capture in &receipt.captures {
        if seen.contains(&capture.channel) {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "probe round {} reports channel {} twice: one capture per channel",
                    plan.round, capture.channel
                ),
            ));
        }
        seen.push(capture.channel);
        if !channels.contains(&capture.channel) {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "probe round {} reports channel {} which was not asked for ({channels:?}): refusing to read a level this round did not drive",
                    plan.round, capture.channel
                ),
            ));
        }
        let spl_peak_db = probe_capture_peak_spl(&round_dir, capture, context.calibration)?;
        probes.push(LevelProbe {
            channel: capture.channel,
            level_dbfs: plan.level_for(capture.channel, fallback_level_dbfs),
            spl_peak_db,
        });
    }
    seen.sort_unstable();
    if seen != channels {
        return Err(StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!(
                "probe round {} captured channels {seen:?} but the round drove {channels:?}: a missing capture cannot be replaced by the previous level (that would report a SPL no round measured)",
                plan.round
            ),
        ));
    }
    probes.sort_by_key(|probe| probe.channel);
    Ok(ProbeRoundResult {
        probes,
        elapsed_seconds,
    })
}

/// 一份探针采集的峰值声压（dB SPL）：与分析侧 `spl_peak_db` **完全同源**——
/// 峰值 dBFS -> `spl_from_dbfs(peak_dbfs, UMIK_SENS_FACTOR_DB)`（即 dBFS + 112.2 - 0.011）。
///
/// 峰值低于 [`PROBE_SILENCE_PEAK_DBFS`] 时判 `E_LEVEL_SEARCH_IMPOSSIBLE`：链路没出声
/// （麦克风/路由/静音断了）时"还差 20 dB"的结论会把电平一路推到上限，真机上就是越调越响。
fn probe_capture_peak_spl(
    round_dir: &Path,
    capture: &MeasuredCapture,
    calibration: Option<&SplCalibration>,
) -> Result<f64, StageFailure> {
    let relative = capture.path.strip_prefix(round_dir).map_err(|_| {
        StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!(
                "probe capture {} is outside the probe round directory {}: the daemon only reads the WAV the worker wrote into its requested output directory",
                capture.path.display(),
                round_dir.display()
            ),
        )
    })?;
    let mut normal = true;
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            normal = false;
            break;
        }
    }
    if !normal || relative.as_os_str().is_empty() {
        return Err(StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!(
                "probe capture {} has a non-normal relative path: refusing to read a path that can escape the probe round directory",
                capture.path.display()
            ),
        ));
    }
    let bytes = fs::read(&capture.path).map_err(|error| {
        StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!(
                "probe capture {} cannot be read: {error}",
                capture.path.display()
            ),
        )
    })?;
    let actual = sha256_hex(&bytes);
    if !actual.eq_ignore_ascii_case(capture.sha256.trim()) {
        return Err(StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!(
                "probe capture {} hashes to {actual}, but the tool receipt declares {}: refusing to balance levels on unverified bytes",
                capture.path.display(),
                capture.sha256.trim()
            ),
        ));
    }
    let wav = parse_wav(&bytes).map_err(|error| {
        StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!(
                "probe capture {} is not a usable WAV: {error}",
                capture.path.display()
            ),
        )
    })?;
    let peak = super::analysis::clip_evidence(&wav.samples);
    if peak.peak_dbfs < PROBE_SILENCE_PEAK_DBFS {
        return Err(StageFailure::failed(
            E_LEVEL_SEARCH_IMPOSSIBLE,
            format!(
                "probe capture for channel {} peaks at {:.1} dBFS, below the {:.1} dBFS silence floor: the chain produced no usable signal (microphone/routing/mute state), so the search stops instead of raising the drive level - a missing capture is never read as 'still too quiet'",
                capture.channel, peak.peak_dbfs, PROBE_SILENCE_PEAK_DBFS
            ),
        ));
    }
    let legacy;
    let calibration = match calibration {
        Some(calibration) => calibration,
        None => {
            legacy = SplCalibration::from_umik_sens_factor(None, None);
            &legacy
        }
    };
    Ok(calibration.spl_from_dbfs(peak.peak_dbfs))
}

/// 读回 measure stage 写下的电平搜索证据（文件不存在 = 本 job 没走闭环）。
fn read_level_search_artifact(artifacts_dir: &Path) -> Option<Value> {
    let bytes = fs::read(artifacts_dir.join(LEVEL_SEARCH_ARTIFACT)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 校验过的一份采集（daemon 从字节重算的身份）。
struct VerifiedCapture {
    channel: u32,
    artifact: String,
    bytes: u64,
    sha256: String,
    sample_rate_hz: u32,
    channels: u16,
    frames: u64,
    recorded_unix: u64,
}

// ---------------------------------------------------------------------------
// 逐采集测量声明（T371）：电平 / 扫频形状从回执搬进索引，每条 capture 各带自己的那一份
// ---------------------------------------------------------------------------

/// 一层扫频声明（回执根键 `sweep` 与 T369 的逐采集 `captures[].sweep` 同形状）。
///
/// 八个字段全部 `Option`：上游没给就不写进索引，读侧回落（T371：不编、不猜）。
#[derive(Clone, Debug, Default, PartialEq)]
struct SweepDeclaration {
    start_hz: Option<f64>,
    end_hz: Option<f64>,
    seconds: Option<f64>,
    fade_ms: Option<f64>,
    repeats: Option<u32>,
    repeat_gap_seconds: Option<f64>,
    pre_seconds: Option<f64>,
    post_seconds: Option<f64>,
}

impl SweepDeclaration {
    /// 一个字段都没有（上游什么都没声明 -> 不写 `sweep` 键）。
    fn is_empty(&self) -> bool {
        self.start_hz.is_none()
            && self.end_hz.is_none()
            && self.seconds.is_none()
            && self.fade_ms.is_none()
            && self.repeats.is_none()
            && self.repeat_gap_seconds.is_none()
            && self.pre_seconds.is_none()
            && self.post_seconds.is_none()
    }

    /// 只写有的字段（不补默认值）。
    fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        if let Some(value) = self.start_hz {
            object.insert("start_hz".to_string(), json!(value));
        }
        if let Some(value) = self.end_hz {
            object.insert("end_hz".to_string(), json!(value));
        }
        if let Some(value) = self.seconds {
            object.insert("seconds".to_string(), json!(value));
        }
        if let Some(value) = self.fade_ms {
            object.insert("fade_ms".to_string(), json!(value));
        }
        if let Some(value) = self.repeats {
            object.insert("repeats".to_string(), json!(value));
        }
        if let Some(value) = self.repeat_gap_seconds {
            object.insert("repeat_gap_seconds".to_string(), json!(value));
        }
        if let Some(value) = self.pre_seconds {
            object.insert("pre_seconds".to_string(), json!(value));
        }
        if let Some(value) = self.post_seconds {
            object.insert("post_seconds".to_string(), json!(value));
        }
        Value::Object(object)
    }
}

/// 一份采集的测量声明（T371）：回执为这个通道实际用的电平与扫频形状 + 人读来源。
#[derive(Clone, Debug, Default, PartialEq)]
struct CaptureStimulus {
    /// DAC 通道（从回执里按它取声明）。
    channel: u32,
    /// 该通道实际驱动电平（dBFS；None = 回执没给，不写）。
    level_dbfs: Option<f64>,
    /// 该通道生效的扫频声明（`pre_seconds` 已含设备 settle）。
    sweep: SweepDeclaration,
    /// 逐字段来源（写进索引 `captures[].stimulus_source`，人读排障用）。
    source: serde_json::Map<String, Value>,
}

impl CaptureStimulus {
    /// 什么都取不到（回执没声明）：索引条目里不加任何 T371 字段。
    fn is_empty(&self) -> bool {
        self.level_dbfs.is_none() && self.sweep.is_empty() && self.source.is_empty()
    }
}

/// 微秒取整：settle 只到 ms 精度，取整不损失真实信息，也避免 `2.7000000000000002`
/// （与 T368 在 solve_job 里推导 pre_seconds 的写法同口径）。
fn round_microseconds(seconds: f64) -> f64 {
    (seconds * 1_000_000.0).round() / 1_000_000.0
}

/// 读一个 JSON 数字（整数/浮点都算）。缺失或 `null` = 上游没给（`Ok(None)`）；
/// 类型不对或非有限 = 回执畸形（`Err`，不猜）。
fn receipt_number(value: Option<&Value>, key: &str) -> Result<Option<f64>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(raw) => {
            let number = raw
                .as_f64()
                .ok_or_else(|| format!("{key} is not a JSON number ({raw})"))?;
            if !number.is_finite() {
                return Err(format!("{key} is not finite ({number})"));
            }
            Ok(Some(number))
        }
    }
}

/// 读一个计数字段（整数或整值浮点）。
fn receipt_count(value: Option<&Value>, key: &str) -> Result<Option<u32>, String> {
    let Some(number) = receipt_number(value, key)? else {
        return Ok(None);
    };
    if number < 0.0 || number.fract() != 0.0 || number > f64::from(u32::MAX) {
        return Err(format!(
            "{key} is {number}, but a repeat count must be a non-negative integer <= {}",
            u32::MAX
        ));
    }
    Ok(Some(number as u32))
}

/// 解析一层扫频声明（回执 `sweep` / 索引 `captures[].sweep` 同形状）。
///
/// 只认八个已知键：未知键**忽略**（将来加字段不至于让读取方失败）；类型不对整份拒绝。
fn sweep_from_object(
    object: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<SweepDeclaration, String> {
    Ok(SweepDeclaration {
        start_hz: receipt_number(object.get("start_hz"), &format!("{context}.start_hz"))?,
        end_hz: receipt_number(object.get("end_hz"), &format!("{context}.end_hz"))?,
        seconds: receipt_number(object.get("seconds"), &format!("{context}.seconds"))?,
        fade_ms: receipt_number(object.get("fade_ms"), &format!("{context}.fade_ms"))?,
        repeats: receipt_count(object.get("repeats"), &format!("{context}.repeats"))?,
        repeat_gap_seconds: receipt_number(
            object.get("repeat_gap_seconds"),
            &format!("{context}.repeat_gap_seconds"),
        )?,
        pre_seconds: receipt_number(object.get("pre_seconds"), &format!("{context}.pre_seconds"))?,
        post_seconds: receipt_number(
            object.get("post_seconds"),
            &format!("{context}.post_seconds"),
        )?,
    })
}

/// 回执里一条 `levels[]`（T370b）：通道 + 有效电平 + 来源字符串。
struct ReceiptLevel {
    channel: u32,
    level_dbfs: f64,
    origin: Option<String>,
}

/// 从回执里取每份采集的生效声明（T371），顺序/通道与 `receipt.captures` 一致。
///
/// 优先级：逐采集键（`captures[].level_dbfs` / `captures[].sweep`）> 回执根键
/// （`levels[channel].level_dbfs`、`level_dbfs`、`sweep`）> 不写。`pre_seconds` 最后再加上
/// `devices.settle_ms`（T368 口径：采集里扫频起点在 settle + pre）。
fn receipt_stimulus_declarations(
    receipt: &super::measure_tool::ToolReceipt,
) -> Result<Vec<CaptureStimulus>, String> {
    let context = "the measurement tool receipt";
    let Some(object) = receipt.raw.as_object() else {
        return Ok(Vec::new());
    };
    // 回执根键：这批测量共用的扫频形状（老 worker 只有这一份）。
    let root_sweep = match object.get("sweep") {
        None | Some(Value::Null) => None,
        Some(Value::Object(sweep)) => Some(sweep_from_object(sweep, &format!("{context} sweep"))?),
        Some(raw) => {
            return Err(format!(
                "{context} field sweep is not a JSON object ({raw})"
            ))
        }
    };
    let root_level = receipt_number(object.get("level_dbfs"), &format!("{context} level_dbfs"))?;
    let settle_ms = receipt_number(
        object
            .get("devices")
            .and_then(|devices| devices.get("settle_ms")),
        &format!("{context} devices.settle_ms"),
    )?;
    let levels = receipt_levels(object, context)?;
    let raw_captures: &[Value] = object
        .get("captures")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut declarations = Vec::with_capacity(receipt.captures.len());
    for capture in &receipt.captures {
        let channel = capture.channel;
        let channel_context = format!("{context} captures[channel={channel}]");
        let capture_object = raw_captures.iter().find_map(|entry| {
            let map = entry.as_object()?;
            let raw_channel = map.get("channel").and_then(Value::as_u64)?;
            (u32::try_from(raw_channel).ok() == Some(channel)).then_some(map)
        });
        let mut source = serde_json::Map::new();
        // 电平：逐采集 > levels[channel] > 根键 > 不写。
        let mut level_dbfs = None;
        if let Some(map) = capture_object {
            if let Some(level) = receipt_number(
                map.get("level_dbfs"),
                &format!("{channel_context}.level_dbfs"),
            )? {
                level_dbfs = Some(level);
                source.insert(
                    "level_dbfs".to_string(),
                    json!(format!(
                        "{channel_context}.level_dbfs (T369 per-capture level)"
                    )),
                );
            }
        }
        if level_dbfs.is_none() {
            if let Some(entry) = levels.iter().find(|entry| entry.channel == channel) {
                level_dbfs = Some(entry.level_dbfs);
                let origin = entry
                    .origin
                    .as_deref()
                    .map(|origin| format!(", origin {origin}"))
                    .unwrap_or_default();
                source.insert(
                    "level_dbfs".to_string(),
                    json!(format!(
                        "{context} levels[channel={channel}] level_dbfs {}{origin} (T370b per-channel level)",
                        entry.level_dbfs
                    )),
                );
            }
        }
        if level_dbfs.is_none() {
            if let Some(level) = root_level {
                level_dbfs = Some(level);
                source.insert(
                    "level_dbfs".to_string(),
                    json!(format!(
                        "{context} level_dbfs {level} (the global level of this job: the receipt declares no per-channel level)"
                    )),
                );
            }
        }
        // 扫频形状：逐采集 > 根键 > 不写。
        let mut sweep = SweepDeclaration::default();
        let mut sweep_context = None;
        if let Some(map) = capture_object {
            match map.get("sweep") {
                None | Some(Value::Null) => {}
                Some(Value::Object(inner)) => {
                    let inner_context = format!("{channel_context}.sweep");
                    sweep = sweep_from_object(inner, &inner_context)?;
                    sweep_context = Some(format!("{inner_context} (T369 per-capture sweep)"));
                }
                Some(raw) => {
                    return Err(format!(
                        "{channel_context}.sweep is not a JSON object ({raw})"
                    ))
                }
            }
        }
        // 逐采集的 sweep 是空对象（什么都没声明）时不算声明，仍然回落到根键。
        if sweep.is_empty() {
            sweep_context = None;
            if let Some(inner) = &root_sweep {
                sweep = inner.clone();
                sweep_context = Some(format!(
                    "{context} sweep (the shared sweep declaration of this job)"
                ));
            }
        }
        // pre_seconds：采集里扫频起点 = settle + pre，所以写进索引的值必须把 settle 加进去
        // （T368 / 154ce43 同口径）。两半缺一半就不写：只写 sweep.pre_seconds 会少算整段
        // settle，正是 T368 在真机上踩到的坑。
        if let Some(pre) = sweep.pre_seconds {
            let sweep_origin = sweep_context.as_deref().unwrap_or(&channel_context);
            match settle_ms {
                Some(settle_ms) => {
                    let derived = round_microseconds(pre + settle_ms / 1000.0);
                    sweep.pre_seconds = Some(derived);
                    source.insert(
                        "pre_seconds".to_string(),
                        json!(format!(
                            "{sweep_origin}.pre_seconds {pre} + {context} devices.settle_ms {settle_ms}/1000 = {derived} s: in the capture the sweep starts at settle + pre, so readers use this value as the playback start and never add settle again"
                        )),
                    );
                }
                None => {
                    sweep.pre_seconds = None;
                    source.insert(
                        "pre_seconds".to_string(),
                        json!(format!(
                            "omitted: {sweep_origin}.pre_seconds is {pre} but {context} has no devices.settle_ms, and sweep.pre_seconds alone would under-declare the playback start by the whole settle time (T368); readers fall back to the request instead of guessing"
                        )),
                    );
                }
            }
        }
        if let Some(origin) = sweep_context {
            if !sweep.is_empty() {
                source.insert("sweep".to_string(), json!(origin));
            }
        }
        declarations.push(CaptureStimulus {
            channel,
            level_dbfs,
            sweep,
            source,
        });
    }
    Ok(declarations)
}

/// 回执的 `levels[]`（T370b 逐通道有效电平与来源）；畸形一律拒绝（不猜）。
fn receipt_levels(
    object: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<Vec<ReceiptLevel>, String> {
    let Some(raw) = object.get("levels") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let entries = raw
        .as_array()
        .ok_or_else(|| format!("{context} field levels is not a JSON array ({raw})"))?;
    let mut levels = Vec::with_capacity(entries.len());
    for (position, entry) in entries.iter().enumerate() {
        let map = entry
            .as_object()
            .ok_or_else(|| format!("{context} levels[{position}] is not a JSON object"))?;
        let channel = map
            .get("channel")
            .and_then(Value::as_u64)
            .and_then(|channel| u32::try_from(channel).ok())
            .ok_or_else(|| {
                format!("{context} levels[{position}] has no unsigned integer field channel")
            })?;
        let level_dbfs = receipt_number(
            map.get("level_dbfs"),
            &format!("{context} levels[{position}].level_dbfs"),
        )?
        .ok_or_else(|| format!("{context} levels[{position}] has no numeric field level_dbfs"))?;
        let origin = match map.get("origin") {
            None | Some(Value::Null) => None,
            Some(Value::String(origin)) => Some(origin.clone()),
            Some(other) => {
                return Err(format!(
                    "{context} levels[{position}].origin is not a JSON string ({other})"
                ))
            }
        };
        levels.push(ReceiptLevel {
            channel,
            level_dbfs,
            origin,
        });
    }
    Ok(levels)
}

/// 本次 job 校验过的捕获 -> 索引条目（形状与上一份索引里的 captures 完全一致 + T371 加法字段）。
///
/// 逐采集声明按**声道**挂到对应条目上：合并时每条 capture 各带自己那一份电平/频段，
/// 不同 job 之间互不覆盖。
fn captured_entries(
    verified: &[VerifiedCapture],
    declarations: &[CaptureStimulus],
    position: &MeasureJobInputs,
    artifact_prefix: &str,
) -> Vec<Value> {
    verified
        .iter()
        .map(|capture| {
            let mut entry = json!({
                "channel": capture.channel,
                "artifact": format!("{artifact_prefix}/{}", capture.artifact),
                "bytes": capture.bytes,
                "sha256": capture.sha256,
                "sample_rate_hz": capture.sample_rate_hz,
                "channels": capture.channels,
                "frames": capture.frames,
                "recorded_unix": capture.recorded_unix,
            });
            // 回执什么都没声明就不加任何 T371 字段（读侧回落到请求/缺省，绝不编）。
            if let Some(declaration) = declarations
                .iter()
                .find(|declaration| declaration.channel == capture.channel)
                .filter(|declaration| !declaration.is_empty())
            {
                if let Some(level) = declaration.level_dbfs {
                    entry["level_dbfs"] = json!(level);
                }
                if !declaration.sweep.is_empty() {
                    entry["sweep"] = declaration.sweep.to_json();
                }
                if !declaration.source.is_empty() {
                    entry["stimulus_source"] = Value::Object(declaration.source.clone());
                }
            }
            // 多测点元数据：只在给了 position_id 时落盘；缺省时条目的键与旧版逐字一致。
            if let Some(position_id) = position.position_id.as_deref() {
                entry["position_id"] = json!(position_id);
                if let Some(label) = &position.position_label {
                    entry["position_label"] = json!(label);
                }
                if let Some(role) = &position.position_role {
                    entry["position_role"] = json!(role);
                }
                if let Some(weight) = position.position_weight {
                    entry["position_weight"] = json!(weight);
                }
            }
            entry
        })
        .collect()
}

/// 上一份工程索引的读取结果（T365 跨批次合并的来源）。
enum PreviousIndex {
    /// 可合并的旧索引内容。
    Usable(MergeSource),
    /// 不合并的原因（人读；原样写进索引的 `merge_skipped_reason`）。
    Unusable(String),
}

/// 可合并的上一份索引：旧捕获条目 + 写入历史（都按时间序，供累加）。
#[derive(Debug)]
struct MergeSource {
    /// 规范化后的旧捕获条目（本次没测的声道原样保留）。
    captures: Vec<Value>,
    /// 旧索引里参与过合并的 job（`merged_from_jobs` 的前缀）。
    jobs: Vec<String>,
    /// 旧索引的回执历史（`tool_receipts` 的前缀）。
    receipts: Vec<Value>,
}

/// 合并结果（写索引用）：捕获条目 + 历史 + 是否真的合并 / 不合并的原因。
struct IndexMerge {
    captures: Vec<Value>,
    merged: bool,
    jobs: Vec<String>,
    receipts: Vec<Value>,
    skipped_reason: Option<String>,
}

/// 读上一份工程索引；文件不存在也是 `Unusable`（第一次测量本来就没有可合并的东西）。
fn read_previous_index(index_path: &Path, project: &str) -> PreviousIndex {
    let bytes = match fs::read(index_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return PreviousIndex::Unusable(format!(
                "no previous measurement index at {}: this job is the first measurement recorded for project {project:?}",
                index_path.display()
            ))
        }
        Err(error) => {
            return PreviousIndex::Unusable(format!(
                "the previous measurement index {} cannot be read: {error}",
                index_path.display()
            ))
        }
    };
    let raw: Value = match serde_json::from_slice(&bytes) {
        Ok(raw) => raw,
        Err(error) => {
            return PreviousIndex::Unusable(format!(
                "the previous measurement index {} is not valid JSON: {error}",
                index_path.display()
            ))
        }
    };
    match parse_previous_index(&raw, project) {
        Ok(source) => PreviousIndex::Usable(source),
        Err(reason) => PreviousIndex::Unusable(reason),
    }
}

/// 纯函数：解析上一份索引（畸形一律 Err 原因；不做任何"尽量用"的猜测）。
fn parse_previous_index(raw: &Value, project: &str) -> Result<MergeSource, String> {
    let object = raw
        .as_object()
        .ok_or_else(|| "the previous measurement index is not a JSON object".to_string())?;
    let schema = object.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema != CAPTURE_INDEX_SCHEMA {
        return Err(format!(
            "the previous measurement index schema {schema:?} is not {CAPTURE_INDEX_SCHEMA:?}"
        ));
    }
    let previous_project = object.get("project").and_then(Value::as_str).unwrap_or("");
    if previous_project != project {
        return Err(format!(
            "the previous measurement index belongs to project {previous_project:?}, not {project:?}: refusing to merge captures across projects"
        ));
    }
    let job_id = object
        .get("job_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|job_id| !job_id.is_empty())
        .ok_or_else(|| {
            "the previous measurement index has no non-empty string field job_id".to_string()
        })?
        .to_string();
    let captures = object
        .get("captures")
        .and_then(Value::as_array)
        .ok_or_else(|| "the previous measurement index has no captures array".to_string())?;
    let mut normalized = Vec::with_capacity(captures.len());
    let mut seen: Vec<(u32, String)> = Vec::with_capacity(captures.len());
    for (position, capture) in captures.iter().enumerate() {
        let (channel, position_id, entry) = normalize_previous_capture(capture, position)?;
        let identity = (channel, position_id.clone());
        if seen.contains(&identity) {
            let detail = if position_id.is_empty() {
                "without position_id".to_string()
            } else {
                format!("with position_id {position_id:?}")
            };
            return Err(format!(
                "the previous measurement index lists channel {channel} twice {detail} (captures[{position}]): a merged index must keep exactly one capture per (channel, position_id)"
            ));
        }
        seen.push(identity);
        normalized.push(entry);
    }
    let jobs = previous_jobs(object, &job_id)?;
    let receipts = previous_receipts(object, &job_id)?;
    Ok(MergeSource {
        captures: normalized,
        jobs,
        receipts,
    })
}

/// 规范化一条旧捕获条目（只认本索引自己写的字段；值原样保留，畸形整条拒绝）。
/// 返回 `(channel, position_id, 条目)`；无 position_id 的旧条目返回空串（与旧行为同一身份键）。
fn normalize_previous_capture(
    capture: &Value,
    position: usize,
) -> Result<(u32, String, Value), String> {
    let context = format!("the previous measurement index captures[{position}]");
    let object = capture
        .as_object()
        .ok_or_else(|| format!("{context} is not a JSON object"))?;
    let channel = u32::try_from(index_field_u64(object, "channel", &context)?)
        .map_err(|_| format!("{context} channel does not fit u32"))?;
    let artifact = index_field_str(object, "artifact", &context)?.to_string();
    if !is_normal_relative_path(&artifact) {
        return Err(format!(
            "{context} artifact {artifact:?} is not a normal relative path: refusing to carry a capture path that can escape the project measurement directory"
        ));
    }
    let sha256 = index_field_sha256(object, &context)?;
    let bytes = index_field_u64(object, "bytes", &context)?;
    if bytes == 0 || bytes > MAX_CAPTURE_WAV_BYTES {
        return Err(format!(
            "{context} bytes {bytes} is outside 1..={MAX_CAPTURE_WAV_BYTES}"
        ));
    }
    let sample_rate_hz = u32::try_from(index_field_u64(object, "sample_rate_hz", &context)?)
        .map_err(|_| format!("{context} sample_rate_hz does not fit u32"))?;
    if sample_rate_hz == 0 {
        return Err(format!("{context} sample_rate_hz is 0"));
    }
    let channels = u16::try_from(index_field_u64(object, "channels", &context)?)
        .map_err(|_| format!("{context} channels does not fit u16"))?;
    if !(1..=8).contains(&channels) {
        return Err(format!("{context} channels {channels} is outside 1..=8"));
    }
    let frames = index_field_u64(object, "frames", &context)?;
    if frames == 0 {
        return Err(format!("{context} frames is 0"));
    }
    let recorded_unix = index_field_u64(object, "recorded_unix", &context)?;
    let mut entry = json!({
        "channel": channel,
        "artifact": artifact,
        "bytes": bytes,
        "sha256": sha256,
        "sample_rate_hz": sample_rate_hz,
        "channels": channels,
        "frames": frames,
        "recorded_unix": recorded_unix,
    });
    // T371：逐采集声明跟着条目走——两个不同电平/频段的 job 合并后，每条 capture 保留
    // 自己那一份。形状不对就整份不合并（与本函数其余字段同一判据：不猜、不平半份）。
    if let Some(raw) = object.get("level_dbfs") {
        let level = raw
            .as_f64()
            .filter(|level| level.is_finite())
            .ok_or_else(|| format!("{context} level_dbfs is not a finite number ({raw})"))?;
        entry["level_dbfs"] = json!(level);
    }
    if let Some(raw) = object.get("sweep") {
        let sweep = raw
            .as_object()
            .ok_or_else(|| format!("{context} sweep is not a JSON object ({raw})"))?;
        // 只校验已知字段的类型；未知键原样保留（将来加字段不会在合并时被丢掉）。
        sweep_from_object(sweep, &format!("{context} sweep"))?;
        entry["sweep"] = raw.clone();
    }
    if let Some(raw) = object.get("stimulus_source") {
        let source = raw
            .as_object()
            .ok_or_else(|| format!("{context} stimulus_source is not a JSON object ({raw})"))?;
        if let Some((key, value)) = source.iter().find(|(_, value)| !value.is_string()) {
            return Err(format!(
                "{context} stimulus_source.{key} is not a JSON string ({value})"
            ));
        }
        entry["stimulus_source"] = raw.clone();
    }
    let position_id = normalize_previous_position(object, &context, &mut entry)?;
    Ok((channel, position_id, entry))
}

/// 规范化旧条目的多测点元数据：无 position_id 时禁止任何 position_* 键；
/// 有则按与输入校验同一套规则校验，原值写回条目。返回身份用的 position_id（缺省空串）。
fn normalize_previous_position(
    object: &serde_json::Map<String, Value>,
    context: &str,
    entry: &mut Value,
) -> Result<String, String> {
    const POSITION_KEYS: [&str; 4] = [
        "position_id",
        "position_label",
        "position_role",
        "position_weight",
    ];
    let Some(raw_id) = object.get("position_id") else {
        for key in POSITION_KEYS.iter().skip(1) {
            if object.contains_key(*key) {
                return Err(format!("{context} has {key} without position_id"));
            }
        }
        return Ok(String::new());
    };
    let position_id = raw_id
        .as_str()
        .ok_or_else(|| format!("{context} position_id is not a JSON string ({raw_id})"))?;
    if !is_valid_position_id(position_id) {
        return Err(format!(
            "{context} position_id {position_id:?} must be 1..={POSITION_ID_MAX_BYTES} bytes of ASCII [A-Za-z0-9_-]"
        ));
    }
    entry["position_id"] = json!(position_id);
    if let Some(raw) = object.get("position_label") {
        let label = raw
            .as_str()
            .ok_or_else(|| format!("{context} position_label is not a JSON string ({raw})"))?;
        if !is_valid_position_label(label) {
            return Err(format!(
                "{context} position_label must be non-empty after trimming and at most {POSITION_LABEL_MAX_CHARS} characters"
            ));
        }
        entry["position_label"] = json!(label);
    }
    if let Some(raw) = object.get("position_role") {
        let role = raw
            .as_str()
            .ok_or_else(|| format!("{context} position_role is not a JSON string ({raw})"))?;
        if !is_valid_position_role(role) {
            return Err(format!(
                "{context} position_role must be exactly \"design\" or \"validation\", got {role:?}"
            ));
        }
        entry["position_role"] = json!(role);
    }
    if let Some(raw) = object.get("position_weight") {
        let weight = raw
            .as_f64()
            .filter(|weight| is_valid_position_weight(*weight))
            .ok_or_else(|| {
                format!(
                    "{context} position_weight must be a finite number in [{POSITION_WEIGHT_MIN}, {POSITION_WEIGHT_MAX}] ({raw})"
                )
            })?;
        entry["position_weight"] = json!(weight);
    }
    Ok(position_id.to_string())
}

/// 只允许普通相对路径组件（无盘符/绝对路径/`..`），与 `verify_captures` 同一判据。
fn is_normal_relative_path(relative: &str) -> bool {
    if relative.is_empty() {
        return false;
    }
    let path = Path::new(relative);
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn index_field_u64(
    object: &serde_json::Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<u64, String> {
    object
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{context} has no unsigned integer field {field}"))
}

fn index_field_str<'a>(
    object: &'a serde_json::Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<&'a str, String> {
    object
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{context} has no non-empty string field {field}"))
}

fn index_field_sha256(
    object: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<String, String> {
    let sha256 = index_field_str(object, "sha256", context)?;
    if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "{context} sha256 {sha256:?} is not 64 hex characters"
        ));
    }
    Ok(sha256.to_ascii_lowercase())
}

/// 旧索引里参与过合并的 job（按时间序；没有历史字段时就是它自己的 job_id）。
fn previous_jobs(
    object: &serde_json::Map<String, Value>,
    job_id: &str,
) -> Result<Vec<String>, String> {
    let mut jobs: Vec<String> = Vec::new();
    if let Some(raw) = object.get("merged_from_jobs") {
        let entries = raw.as_array().ok_or_else(|| {
            "the previous measurement index field merged_from_jobs is not an array".to_string()
        })?;
        for entry in entries {
            let job = entry
                .as_str()
                .map(str::trim)
                .filter(|job| !job.is_empty())
                .ok_or_else(|| {
                    "the previous measurement index merged_from_jobs has a non-string or empty entry"
                        .to_string()
                })?;
            if !jobs.iter().any(|existing| existing == job) {
                jobs.push(job.to_string());
            }
        }
    }
    // 旧索引自己的 job_id 一定写过这份索引（历史字段可能被手工删掉/截断）。
    if !jobs.iter().any(|job| job == job_id) {
        jobs.push(job_id.to_string());
    }
    Ok(jobs)
}

/// 旧索引的回执历史（按时间序）。
///
/// T365 之前的索引只有单条 `tool_receipt`（`{artifact, sha256, bytes}`）：历史由它与旧
/// `job_id` 合成一条——旧索引本来就是那样写的，不是猜。
fn previous_receipts(
    object: &serde_json::Map<String, Value>,
    job_id: &str,
) -> Result<Vec<Value>, String> {
    if let Some(raw) = object.get("tool_receipts") {
        let entries = raw.as_array().ok_or_else(|| {
            "the previous measurement index field tool_receipts is not an array".to_string()
        })?;
        let mut receipts = Vec::with_capacity(entries.len());
        for entry in entries {
            receipts.push(normalize_receipt_entry(entry)?);
        }
        return Ok(receipts);
    }
    let context = "the previous measurement index tool_receipt";
    let raw = object.get("tool_receipt").ok_or_else(|| {
        "the previous measurement index has neither tool_receipts nor tool_receipt: cannot tell which tool receipt it recorded".to_string()
    })?;
    let receipt = raw
        .as_object()
        .ok_or_else(|| format!("{context} is not a JSON object"))?;
    let artifact = index_field_str(receipt, "artifact", context)?;
    let sha256 = index_field_sha256(receipt, context)?;
    let bytes = index_field_u64(receipt, "bytes", context)?;
    Ok(vec![receipt_history_entry(
        job_id, artifact, &sha256, bytes,
    )])
}

/// 回执历史里的一条（加法字段 `tool_receipts` 的元素）。
fn receipt_history_entry(job_id: &str, artifact: &str, sha256: &str, bytes: u64) -> Value {
    json!({
        "job_id": job_id,
        "artifact": artifact,
        "sha256": sha256,
        "bytes": bytes,
    })
}

/// 规范化旧索引 `tool_receipts` 的一条（形状不对就整份不合并）。
fn normalize_receipt_entry(entry: &Value) -> Result<Value, String> {
    let context = "the previous measurement index tool_receipts entry";
    let object = entry
        .as_object()
        .ok_or_else(|| format!("{context} is not a JSON object"))?;
    let job_id = index_field_str(object, "job_id", context)?;
    let artifact = index_field_str(object, "artifact", context)?;
    let sha256 = index_field_sha256(object, context)?;
    let bytes = index_field_u64(object, "bytes", context)?;
    Ok(receipt_history_entry(job_id, artifact, &sha256, bytes))
}

/// 合并捕获条目：同 `(channel, position_id)` 用本次 job 的条目替换旧条目，
/// 其他声道/位置原样保留；按声道、position_id 升序（稳定排序保留同键先序）。
fn merge_capture_entries(previous: Vec<Value>, current: &[Value]) -> Vec<Value> {
    let measured: Vec<(u32, &str)> = current
        .iter()
        .filter_map(|entry| entry_channel(entry).map(|channel| (channel, entry_position_id(entry))))
        .collect();
    let mut merged: Vec<Value> = previous
        .into_iter()
        .filter(|entry| match entry_channel(entry) {
            Some(channel) => !measured.contains(&(channel, entry_position_id(entry))),
            None => true,
        })
        .collect();
    merged.extend(current.iter().cloned());
    merged.sort_by(|a, b| {
        let key = |entry: &Value| {
            (
                entry_channel(entry).unwrap_or(u32::MAX),
                entry_position_id(entry).to_string(),
            )
        };
        key(a).cmp(&key(b))
    });
    merged
}

/// 索引条目的 position_id（缺失 = 空串，与旧条目同一身份键）。
fn entry_position_id(entry: &Value) -> &str {
    entry
        .get("position_id")
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// 索引条目的声道（`None` = 条目里没有可用的 channel）。
fn entry_channel(entry: &Value) -> Option<u32> {
    entry
        .get("channel")
        .and_then(Value::as_u64)
        .and_then(|channel| u32::try_from(channel).ok())
}

/// 按合并后的**全部**捕获重算汇总（`points` 由 `captures.len()` 给出）。
fn capture_totals(captures: &[Value]) -> (Vec<u32>, u64, u64) {
    let mut sample_rates: Vec<u32> = Vec::new();
    let mut frames = 0u64;
    let mut total_bytes = 0u64;
    for capture in captures {
        if let Some(rate) = capture.get("sample_rate_hz").and_then(Value::as_u64) {
            let rate = rate as u32;
            if !sample_rates.contains(&rate) {
                sample_rates.push(rate);
            }
        }
        frames = frames.saturating_add(capture.get("frames").and_then(Value::as_u64).unwrap_or(0));
        total_bytes =
            total_bytes.saturating_add(capture.get("bytes").and_then(Value::as_u64).unwrap_or(0));
    }
    (sample_rates, frames, total_bytes)
}

/// 保留最新的 `limit` 条（超出丢最旧）。
fn truncate_oldest<T>(entries: &mut Vec<T>, limit: usize) {
    if entries.len() > limit {
        let excess = entries.len() - limit;
        entries.drain(0..excess);
    }
}

/// 把上一份索引并进本次捕获（累加而不是覆盖）；上一份不可用时退回"只用本次捕获"。
fn merge_previous_index(
    previous: PreviousIndex,
    current: Vec<Value>,
    job_id: &str,
    receipt_bytes: &[u8],
    artifact_prefix: &str,
) -> IndexMerge {
    let receipt_entry = receipt_history_entry(
        job_id,
        &format!("{artifact_prefix}/{TOOL_RECEIPT_FILE}"),
        &sha256_hex(receipt_bytes),
        receipt_bytes.len() as u64,
    );
    let (captures, merged, mut jobs, mut receipts, skipped_reason) = match previous {
        PreviousIndex::Usable(source) => {
            let mut jobs = source.jobs;
            jobs.retain(|job| job != job_id);
            jobs.push(job_id.to_string());
            let mut receipts = source.receipts;
            receipts.retain(|entry| entry.get("job_id").and_then(Value::as_str) != Some(job_id));
            receipts.push(receipt_entry);
            (
                merge_capture_entries(source.captures, &current),
                true,
                jobs,
                receipts,
                None,
            )
        }
        PreviousIndex::Unusable(reason) => (
            current,
            false,
            Vec::new(),
            vec![receipt_entry],
            Some(reason),
        ),
    };
    truncate_oldest(&mut jobs, MAX_MERGED_JOBS);
    truncate_oldest(&mut receipts, MAX_TOOL_RECEIPTS);
    IndexMerge {
        captures,
        merged,
        jobs,
        receipts,
        skipped_reason,
    }
}

/// 采集索引 JSON（daemon 侧；逐字段来自对字节的校验，不从回执里照抄未校验值）。
///
/// T365：`previous` 可用时把旧索引里本次没测的声道并进来（同一工程分批测量 = 累加）。
/// T371：`declarations` 是回执里逐采集的生效声明（电平/扫频形状），按声道写进 capture 条目。
#[allow(clippy::too_many_arguments)]
fn capture_index_json(
    job_id: &str,
    project: &str,
    receipt: &super::measure_tool::ToolReceipt,
    receipt_bytes: &[u8],
    verified: &[VerifiedCapture],
    declarations: &[CaptureStimulus],
    position: &MeasureJobInputs,
    previous: PreviousIndex,
    artifact_prefix: &str,
) -> Value {
    let merged = merge_previous_index(
        previous,
        captured_entries(verified, declarations, position, artifact_prefix),
        job_id,
        receipt_bytes,
        artifact_prefix,
    );
    let (sample_rates_hz, frames, total_bytes) = capture_totals(&merged.captures);
    let mut index = json!({
        "schema": CAPTURE_INDEX_SCHEMA,
        "job_id": job_id,
        "kind": "single_point_measure",
        "project": project,
        "tool": receipt.tool,
        "tool_version": receipt.tool_version,
        "recorded_unix": receipt.recorded_unix,
        "imported_unix": unix_now(),
        "sample_rates_hz": sample_rates_hz,
        "points": merged.captures.len(),
        "frames": frames,
        "total_bytes": total_bytes,
        "captures": merged.captures,
        "tool_receipt": {
            "artifact": format!("{artifact_prefix}/{TOOL_RECEIPT_FILE}"),
            "sha256": sha256_hex(receipt_bytes),
            "bytes": receipt_bytes.len(),
        },
        "tool_receipts": merged.receipts,
        "merged": merged.merged,
        "merged_from_jobs": merged.jobs,
        "source": "captured WAV bytes written by the measurement tool into the immutable per-job directory <project>/measurement/captures/<job_id>/capture/; the daemon recomputed every sha256 and checked every RIFF/WAVE header against the tool receipt before writing this index (the receipt is not trusted on its own)",
        "consumer": "daemon-offline calibration stages (IR extraction / quality gates / FIR solve / plan compile) read these WAV files + this index; no target/solution/plan exists yet",
    });
    if let Some(reason) = merged.skipped_reason {
        index["merge_skipped_reason"] = Value::String(reason);
    }
    index
}

/// 写工程根 manifest.sha256（覆盖 measurement/ 下全部文件，按路径排序）；返回（文本, sha256）。
fn write_project_manifest(project_dir: &Path) -> Result<(String, String), StageFailure> {
    let measurement_dir = project_dir.join(PROJECT_MEASUREMENT_DIR);
    let mut files = Vec::new();
    // 清单行号相对工程根（manifest.sha256 在工程根），所以前缀是 measurement/。
    collect_files(
        &measurement_dir,
        Path::new(PROJECT_MEASUREMENT_DIR),
        &mut files,
    )?;
    if files.is_empty() {
        return Err(StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!(
                "the project measurement directory {} has no files: refusing to seal an empty measurement",
                measurement_dir.display()
            ),
        ));
    }
    files.sort();
    let mut manifest = String::new();
    for relative in files {
        let path = project_dir.join(&relative);
        let bytes = fs::read(&path).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "cannot read {} while sealing the project: {error}",
                    path.display()
                ),
            )
        })?;
        manifest.push_str(&format!("{}  {}\n", sha256_hex(&bytes), relative));
    }
    let manifest_path = project_dir.join(PROJECT_MANIFEST_FILE);
    super::store::write_atomic(&manifest_path, manifest.as_bytes(), 0o644).map_err(|error| {
        StageFailure::failed(
            E_MEASURE_PROJECT,
            format!(
                "cannot write the project manifest {}: {error}",
                manifest_path.display()
            ),
        )
    })?;
    let sha256 = sha256_hex(manifest.as_bytes());
    Ok((manifest, sha256))
}

/// 校验工程根 manifest.sha256：逐行复算、拒绝越界路径，且 measurement/ 下每个文件都必须被清单覆盖。
fn verify_project_manifest(project_dir: &Path) -> Result<(String, String), StageFailure> {
    let manifest_path = project_dir.join(PROJECT_MANIFEST_FILE);
    let manifest_bytes = fs::read(&manifest_path).map_err(|error| {
        StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!(
                "cannot read the project manifest {}: {error}",
                manifest_path.display()
            ),
        )
    })?;
    let manifest = String::from_utf8(manifest_bytes.clone()).map_err(|error| {
        StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!(
                "project manifest {} is not valid UTF-8: {error}",
                manifest_path.display()
            ),
        )
    })?;
    let mut listed = Vec::new();
    for (index, line) in manifest.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Some((sha256, relative)) = line.split_once("  ") else {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "project manifest {} line {} is not \"<sha256>  <relative path>\"",
                    manifest_path.display(),
                    index + 1
                ),
            ));
        };
        let path = safe_join(project_dir, relative.trim())?;
        let bytes = fs::read(&path).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "project manifest lists {} but it cannot be read: {error}",
                    path.display()
                ),
            )
        })?;
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(sha256.trim()) {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "project manifest lists {} with sha256 {}, but the file hashes to {actual}",
                    path.display(),
                    sha256.trim()
                ),
            ));
        }
        listed.push(relative.trim().to_string());
    }
    let measurement_dir = project_dir.join(PROJECT_MEASUREMENT_DIR);
    let mut files = Vec::new();
    collect_files(
        &measurement_dir,
        Path::new(PROJECT_MEASUREMENT_DIR),
        &mut files,
    )?;
    for relative in &files {
        if !listed.iter().any(|item| item == relative) {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "the project measurement file {relative} is not covered by {}: the manifest is incomplete",
                    manifest_path.display()
                ),
            ));
        }
    }
    let sha256 = sha256_hex(&manifest_bytes);
    Ok((manifest, sha256))
}

/// 递归列出目录下的普通文件（相对 `prefix`；按字节序排序交给调用方）。
fn collect_files(dir: &Path, prefix: &Path, out: &mut Vec<String>) -> Result<(), StageFailure> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(StageFailure::failed(
                E_MEASURE_PROJECT,
                format!("cannot list {}: {error}", dir.display()),
            ))
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| {
            StageFailure::failed(
                E_MEASURE_PROJECT,
                format!("cannot list {}: {error}", dir.display()),
            )
        })?;
        let file_type = entry.file_type().map_err(|error| {
            StageFailure::failed(
                E_MEASURE_PROJECT,
                format!("cannot stat {}: {error}", entry.path().display()),
            )
        })?;
        let relative = prefix.join(entry.file_name());
        if file_type.is_dir() {
            collect_files(&entry.path(), &relative, out)?;
        } else if file_type.is_file() {
            out.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

/// 安全拼接：只允许普通相对路径组件（无 `..`/绝对路径/盘符）。
fn safe_join(root: &Path, relative: &str) -> Result<PathBuf, StageFailure> {
    let candidate = Path::new(relative);
    if candidate.is_absolute() {
        return Err(StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!("path {relative:?} must be relative to the project directory"),
        ));
    }
    let mut joined = root.to_path_buf();
    for component in candidate.components() {
        match component {
            Component::Normal(part) => joined.push(part),
            Component::CurDir => {}
            _ => {
                return Err(StageFailure::failed(
                    E_MEASURE_CAPTURE,
                    format!("path {relative:?} contains a non-normal component"),
                ))
            }
        }
    }
    Ok(joined)
}

/// 解析 RIFF/WAVE 头（PCM 16/24/32 或 IEEE float 32；帧数 = data 字节 / block_align）。
fn parse_wav_header(bytes: &[u8]) -> Option<WavHeader> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut format: Option<(u16, u16, u32, u16, u16)> = None;
    let mut data_size: Option<usize> = None;
    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let payload = offset + 8;
        let end = payload.checked_add(size)?;
        if end > bytes.len() {
            return None;
        }
        if id == b"fmt " {
            if size < 16 {
                return None;
            }
            let format_tag = u16::from_le_bytes([bytes[payload], bytes[payload + 1]]);
            let channels = u16::from_le_bytes([bytes[payload + 2], bytes[payload + 3]]);
            let sample_rate = u32::from_le_bytes([
                bytes[payload + 4],
                bytes[payload + 5],
                bytes[payload + 6],
                bytes[payload + 7],
            ]);
            let block_align = u16::from_le_bytes([bytes[payload + 12], bytes[payload + 13]]);
            let bits = u16::from_le_bytes([bytes[payload + 14], bytes[payload + 15]]);
            format = Some((format_tag, channels, sample_rate, block_align, bits));
        } else if id == b"data" {
            data_size = Some(size);
        }
        offset = end + (size % 2);
    }
    let (format_tag, channels, sample_rate_hz, block_align, bits) = format?;
    let data_size = data_size?;
    let bytes_per_sample = match (format_tag, bits) {
        (1, 16) => 2usize,
        (1, 24) => 3usize,
        (1, 32) => 4usize,
        (3, 32) => 4usize,
        _ => return None,
    };
    if channels == 0 || channels > 8 || sample_rate_hz == 0 {
        return None;
    }
    let expected_block_align = usize::from(channels).checked_mul(bytes_per_sample)?;
    if usize::from(block_align) != expected_block_align || block_align == 0 {
        return None;
    }
    if data_size % expected_block_align != 0 {
        return None;
    }
    Some(WavHeader {
        sample_rate_hz,
        channels,
        frames: (data_size / expected_block_align) as u64,
    })
}

struct WavHeader {
    sample_rate_hz: u32,
    channels: u16,
    frames: u64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// report.json 的单条 capture 摘要：保留索引中可选的多测点元数据（存在才带，旧报告形状不变）。
fn measure_report_capture_entry(capture: &Value, bytes_len: usize, actual: &str) -> Value {
    let mut entry = json!({
        "channel": capture.get("channel").cloned().unwrap_or(Value::Null),
        "sample_rate_hz": capture.get("sample_rate_hz").cloned().unwrap_or(Value::Null),
        "channels": capture.get("channels").cloned().unwrap_or(Value::Null),
        "frames": capture.get("frames").cloned().unwrap_or(Value::Null),
        "recorded_unix": capture.get("recorded_unix").cloned().unwrap_or(Value::Null),
        "bytes": bytes_len,
        "sha256": actual,
        "artifact": capture.get("artifact").cloned().unwrap_or(Value::Null),
    });
    for key in [
        "position_id",
        "position_label",
        "position_role",
        "position_weight",
    ] {
        if let Some(value) = capture.get(key) {
            entry[key] = value.clone();
        }
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibration::measure_tool::{
        FakeMeasure, MeasureError, ToolReceipt, E_MEASURE_DEVICE_BUSY, E_MEASURE_TOOL,
        MEASUREMENT_CAPTURE_DIR,
    };

    fn temp_project(tag: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-measure-job-{}-{tag}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp dir");
        path
    }

    /// 默认配置：MicProfile 存储也指向同一个临时状态目录（T366b：显式注入的 store）。
    fn config(root: PathBuf) -> MeasureJobConfig {
        let mic_profile = MicProfileStore::new(&root);
        config_with_mic(root, mic_profile)
    }

    fn config_with_mic(root: PathBuf, mic_profile: MicProfileStore) -> MeasureJobConfig {
        MeasureJobConfig {
            projects_root: root.join(PROJECTS_DIR),
            default_project: DEFAULT_PROJECT.to_string(),
            tool: FakeMeasure::new(),
            mic_profile,
        }
    }

    #[test]
    fn project_ids_are_strict_and_resolved_from_inputs_or_config() {
        for valid in ["demo", "living-room_2", "a"] {
            assert!(is_valid_project_id(valid), "{valid}");
        }
        for invalid in ["", "..", "../escape", "a/b", "a\\b", "a.b", &"x".repeat(65)] {
            assert!(!is_valid_project_id(invalid), "{invalid:?}");
        }
        let inputs = MeasureJobInputs {
            project: Some("demo".to_string()),
            channels: None,
            level_dbfs: None,
            sample_rate_hz: None,
            ..MeasureJobInputs::default()
        };
        assert_eq!(
            resolve_project_id(&inputs, DEFAULT_PROJECT).expect("explicit project"),
            "demo"
        );
        let inputs = MeasureJobInputs {
            project: None,
            channels: None,
            level_dbfs: None,
            sample_rate_hz: None,
            ..MeasureJobInputs::default()
        };
        assert_eq!(
            resolve_project_id(&inputs, DEFAULT_PROJECT).expect("default project"),
            DEFAULT_PROJECT
        );
        let bad = MeasureJobInputs {
            project: Some("../escape".to_string()),
            channels: None,
            level_dbfs: None,
            sample_rate_hz: None,
            ..MeasureJobInputs::default()
        };
        let (field, reason) = resolve_project_id(&bad, DEFAULT_PROJECT).expect_err("bad project");
        assert_eq!(field, "inputs.project");
        assert!(reason.contains("path separators"), "{reason}");
    }

    #[test]
    fn measure_inputs_reject_duplicate_channels_and_out_of_range_levels() {
        let ok = MeasureJobInputs {
            project: None,
            channels: Some(vec![0, 1]),
            level_dbfs: Some(-12.0),
            sample_rate_hz: Some(48_000),
            ..MeasureJobInputs::default()
        };
        validate_measure_inputs(&ok).expect("valid inputs");
        for (name, inputs) in [
            (
                "empty channels",
                MeasureJobInputs {
                    project: None,
                    channels: Some(Vec::new()),
                    level_dbfs: None,
                    sample_rate_hz: None,
                    ..MeasureJobInputs::default()
                },
            ),
            (
                "duplicate channels",
                MeasureJobInputs {
                    project: None,
                    channels: Some(vec![0, 0]),
                    level_dbfs: None,
                    sample_rate_hz: None,
                    ..MeasureJobInputs::default()
                },
            ),
            (
                "level too high",
                MeasureJobInputs {
                    project: None,
                    channels: None,
                    level_dbfs: Some(1.0),
                    sample_rate_hz: None,
                    ..MeasureJobInputs::default()
                },
            ),
            (
                "unsupported rate",
                MeasureJobInputs {
                    project: None,
                    channels: None,
                    level_dbfs: None,
                    sample_rate_hz: Some(7_000),
                    ..MeasureJobInputs::default()
                },
            ),
        ] {
            let (field, _) = validate_measure_inputs(&inputs).expect_err(name);
            assert!(field.starts_with("inputs."), "{name}: {field}");
        }
    }

    /// 往注入的 store 里写一份已保存的 MicProfile（T366b：采集设备只认这个 store）。
    fn save_profile(store: &MicProfileStore, device: &str) {
        use crate::calibration::mic::{CaptureRoute, MicParsed, MicProfile};
        let cal_sha256 = "a".repeat(64);
        let profile = MicProfile {
            device: device.to_string(),
            serial: "7187696".to_string(),
            orientation: "0deg".to_string(),
            cal_sha256: cal_sha256.clone(),
            cal_filename: "umik1_90deg.txt".to_string(),
            cal_path: store
                .calibration_path(&cal_sha256)
                .expect("content-addressed calibration path")
                .display()
                .to_string(),
            parsed: MicParsed {
                serno: "7187696".to_string(),
                sens_factor_db: None,
                points: 2,
                format: "umik_txt".to_string(),
                reference_mv_per_pa: None,
                sensitivity_dbv_per_pa: None,
                source_was_inverted: false,
            },
            updated_at: "2026-12-14T00:00:00Z".to_string(),
            format: "umik_txt".to_string(),
            vendor: None,
            model: None,
            sensitivity_dbv_per_pa: None,
            capture_route: CaptureRoute::legacy(device.to_string()),
            interface_calibration: None,
        };
        store.save(profile).expect("save microphone profile");
    }

    fn measure_inputs() -> MeasureJobInputs {
        MeasureJobInputs {
            project: Some("demo".to_string()),
            channels: Some(vec![0]),
            level_dbfs: None,
            sample_rate_hz: None,
            ..MeasureJobInputs::default()
        }
    }

    /// T366：发给 worker 的请求里带着已保存 MicProfile 的采集设备（不是 worker 的 hw:0,0 缺省），
    /// 播放设备只来自 daemon 自己的 `KHAEN_ALSA_DEVICE`（T366b：profile 来自**注入的** store）。
    #[test]
    fn measure_request_carries_the_saved_capture_device() {
        let root = temp_project("request-device");
        let mic_profile = MicProfileStore::new(&root);
        save_profile(&mic_profile, "hw:CARD=U18dB,DEV=0");
        let backend =
            MeasureJobBackend::new(config_with_mic(root.clone(), mic_profile), measure_inputs());
        let measurement_dir = root
            .join(PROJECTS_DIR)
            .join("demo")
            .join(PROJECT_MEASUREMENT_DIR);
        let request =
            backend.measure_request("demo", &measurement_dir, &MeasureLevelPlan::default());
        assert_eq!(
            request.capture_device.as_deref(),
            Some("hw:CARD=U18dB,DEV=0"),
            "{request:?}"
        );
        let expected_playback = std::env::var(PLAYBACK_DEVICE_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        assert_eq!(request.playback_device, expected_playback, "{request:?}");
        assert!(request.audible, "{request:?}");
        assert_eq!(request.channels, Some(vec![0]), "{request:?}");
        assert_eq!(request.measurement_dir, measurement_dir, "{request:?}");
        let _ = fs::remove_dir_all(root);
    }

    /// T366：没有可用 profile 时**不编**采集设备（None = 不传 --capture-device，worker 用缺省）。
    #[test]
    fn measure_request_omits_devices_when_no_profile_is_saved() {
        let root = temp_project("request-no-profile");
        let mic_profile = MicProfileStore::new(&root);
        let backend =
            MeasureJobBackend::new(config_with_mic(root.clone(), mic_profile), measure_inputs());
        let measurement_dir = root
            .join(PROJECTS_DIR)
            .join("demo")
            .join(PROJECT_MEASUREMENT_DIR);
        let request =
            backend.measure_request("demo", &measurement_dir, &MeasureLevelPlan::default());
        assert_eq!(request.capture_device, None, "{request:?}");
        // 损坏的 profile 同样不猜设备。
        let calibration_dir = root.join(crate::calibration::mic::MIC_DIR);
        fs::create_dir_all(&calibration_dir).expect("calibration dir");
        fs::write(
            calibration_dir.join(crate::calibration::mic::MIC_PROFILE_FILE),
            b"{ not json",
        )
        .expect("write corrupt profile");
        let request =
            backend.measure_request("demo", &measurement_dir, &MeasureLevelPlan::default());
        assert_eq!(request.capture_device, None, "{request:?}");
        let _ = fs::remove_dir_all(root);
    }

    /// T366b：采集设备只来自**注入的** store——工程根旁边有 mic.json 也不会被推导出来
    /// （旧实现按 `projects_root.parent()` 推导状态目录，这条用例就是它的回归测试）。
    #[test]
    fn capture_device_comes_only_from_the_injected_store() {
        let root = temp_project("request-injected-store");
        // 旧推导会找到的目录：确实写着一份有效 profile。
        save_profile(&MicProfileStore::new(&root), "hw:CARD=U18dB,DEV=0");
        let measurement_dir = root
            .join(PROJECTS_DIR)
            .join("demo")
            .join(PROJECT_MEASUREMENT_DIR);
        // 注入一个空的 store（另一个目录）：请求里不许出现采集设备。
        let empty = MicProfileStore::new(&root.join("empty-state"));
        let backend =
            MeasureJobBackend::new(config_with_mic(root.clone(), empty), measure_inputs());
        let request =
            backend.measure_request("demo", &measurement_dir, &MeasureLevelPlan::default());
        assert_eq!(request.capture_device, None, "{request:?}");
        // 换成持有 profile 的 store：同一个请求立刻带上已保存的设备。
        let backend = MeasureJobBackend::new(
            config_with_mic(root.clone(), MicProfileStore::new(&root)),
            measure_inputs(),
        );
        let request =
            backend.measure_request("demo", &measurement_dir, &MeasureLevelPlan::default());
        assert_eq!(
            request.capture_device.as_deref(),
            Some("hw:CARD=U18dB,DEV=0"),
            "{request:?}"
        );
        let _ = fs::remove_dir_all(root);
    }

    /// T366：设备名规范化（trim；空/缺失 = None）与"不猜"的边界（load 来自注入的 store）。
    #[test]
    fn device_names_are_normalized_and_never_invented() {
        assert_eq!(PLAYBACK_DEVICE_ENV, "KHAEN_ALSA_DEVICE");
        assert_eq!(normalize_device_name(None), None);
        assert_eq!(normalize_device_name(Some("")), None);
        assert_eq!(normalize_device_name(Some("   ")), None);
        assert_eq!(
            normalize_device_name(Some(" hw:CARD=UltraLitemk5,DEV=0 ")),
            Some("hw:CARD=UltraLitemk5,DEV=0".to_string())
        );
        let root = temp_project("device-normalize");
        let missing = MicProfileStore::new(&root).load();
        assert_eq!(capture_device_from_profile(&missing), None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn wav_header_parsing_reads_rate_channels_and_frames_from_the_bytes() {
        let pcm = vec![0u8; 3 * 2 * 10]; // 10 帧 × 2 声道 × 24-bit
        let wav = khaen_calibration::stage_backend::encode_wav_pcm24_interleaved(&pcm, 2, 48_000);
        let header = parse_wav_header(&wav).expect("valid wav");
        assert_eq!(header.sample_rate_hz, 48_000);
        assert_eq!(header.channels, 2);
        assert_eq!(header.frames, 10);
        // 非法/截断的字节不解析成功（不猜采样率）。
        assert!(parse_wav_header(b"not a wav").is_none());
        assert!(parse_wav_header(&wav[..30]).is_none());
    }

    #[test]
    fn dead_code_free_backend_reports_no_plan() {
        // 计划与 stage 名称与 khaen-calibration 的冻结表一致（只增不改）。
        assert_eq!(
            khaen_calibration::job::JobKind::SinglePointMeasure
                .plan()
                .iter()
                .map(|stage| stage.as_str())
                .collect::<Vec<_>>(),
            ["validate", "measure", "bundle"]
        );
        // 工程根不在目标目录时也能构造配置（真实创建发生在 validate）。
        let root = temp_project("config");
        let config = config(root.clone());
        assert_eq!(config.projects_root, root.join(PROJECTS_DIR));
        let _ = fs::remove_dir_all(root);
    }

    // -----------------------------------------------------------------
    // T365：跨批次合并（tmpdir + 直接调用内部函数，不连真 daemon）
    // -----------------------------------------------------------------

    fn hex(seed: u8) -> String {
        format!("{seed:02x}").repeat(32)
    }

    fn receipt_stub() -> ToolReceipt {
        ToolReceipt {
            tool: "fake-measure".to_string(),
            tool_version: Some("test".to_string()),
            recorded_unix: 1_700_000_500,
            captures: Vec::new(),
            raw: json!({}),
        }
    }

    fn capture_entry(channel: u32, sha_seed: u8, bytes: u64) -> Value {
        json!({
            "channel": channel,
            "artifact": format!("capture/ch{channel}.wav"),
            "bytes": bytes,
            "sha256": hex(sha_seed),
            "sample_rate_hz": 48_000,
            "channels": 2,
            "frames": 4_096,
            "recorded_unix": 1_700_000_000u64 + u64::from(channel),
        })
    }

    fn position_capture(
        channel: u32,
        position_id: Option<&str>,
        sha_seed: u8,
        bytes: u64,
    ) -> Value {
        let mut entry = capture_entry(channel, sha_seed, bytes);
        if let Some(position_id) = position_id {
            entry["position_id"] = json!(position_id);
        }
        entry
    }

    fn previous_index_json(job_id: &str, project: &str, captures: Vec<Value>) -> Value {
        json!({
            "schema": CAPTURE_INDEX_SCHEMA,
            "job_id": job_id,
            "kind": "single_point_measure",
            "project": project,
            "tool": "fake-measure",
            "tool_version": "test",
            "recorded_unix": 1_700_000_000u64,
            "imported_unix": 1_700_000_001u64,
            "sample_rates_hz": [48_000],
            "points": captures.len(),
            "frames": 4_096u64 * captures.len() as u64,
            "total_bytes": 1u64,
            "captures": captures,
            "tool_receipt": {
                "artifact": TOOL_RECEIPT_FILE,
                "sha256": hex(0x11),
                "bytes": 10,
            },
            "tool_receipts": [{
                "job_id": job_id,
                "artifact": TOOL_RECEIPT_FILE,
                "sha256": hex(0x11),
                "bytes": 10,
            }],
        })
    }

    fn write_index(measurement_dir: &Path, index: &Value) {
        fs::create_dir_all(measurement_dir).expect("measurement dir");
        fs::write(
            measurement_dir.join(PROJECT_MEASUREMENT_INDEX),
            serde_json::to_vec_pretty(index).expect("serialize index"),
        )
        .expect("write index");
    }

    fn verified_capture(channel: u32, sha_seed: u8, bytes: u64) -> VerifiedCapture {
        VerifiedCapture {
            channel,
            artifact: format!("capture/ch{channel}.wav"),
            bytes,
            sha256: hex(sha_seed),
            sample_rate_hz: 48_000,
            channels: 2,
            frames: 4_096,
            recorded_unix: 1_700_000_500 + u64::from(channel),
        }
    }

    /// 一次分批测量的后半段：读回旧索引，再用本次捕获生成新索引（回执没有 T371 声明）。
    fn next_batch(
        measurement_dir: &Path,
        job_id: &str,
        receipt_bytes: &[u8],
        measured: &[VerifiedCapture],
    ) -> Value {
        next_batch_with_receipt(
            measurement_dir,
            job_id,
            &receipt_stub(),
            receipt_bytes,
            measured,
        )
    }

    /// 同上，但用给定回执：T371 的逐采集电平/扫频声明从 `receipt.raw` 里取。
    fn next_batch_with_receipt(
        measurement_dir: &Path,
        job_id: &str,
        receipt: &ToolReceipt,
        receipt_bytes: &[u8],
        measured: &[VerifiedCapture],
    ) -> Value {
        let declarations =
            receipt_stimulus_declarations(receipt).expect("per-capture stimulus declarations");
        capture_index_json(
            job_id,
            "demo",
            receipt,
            receipt_bytes,
            measured,
            &declarations,
            &MeasureJobInputs::default(),
            read_previous_index(&measurement_dir.join(PROJECT_MEASUREMENT_INDEX), "demo"),
            &format!("{CAPTURE_TAKES_DIR}/{job_id}"),
        )
    }

    /// 同上，但带本 job 的多测点位置元数据（旧调用走 `MeasureJobInputs::default()` 完全不变）。
    fn next_batch_with_position(
        measurement_dir: &Path,
        job_id: &str,
        receipt_bytes: &[u8],
        measured: &[VerifiedCapture],
        position: &MeasureJobInputs,
    ) -> Value {
        let receipt = receipt_stub();
        let declarations =
            receipt_stimulus_declarations(&receipt).expect("per-capture stimulus declarations");
        capture_index_json(
            job_id,
            "demo",
            &receipt,
            receipt_bytes,
            measured,
            &declarations,
            position,
            read_previous_index(&measurement_dir.join(PROJECT_MEASUREMENT_INDEX), "demo"),
            &format!("{CAPTURE_TAKES_DIR}/{job_id}"),
        )
    }

    /// 回执原文换成给定 JSON（T371：回执新增 `levels`/`devices`/`sweep` 与逐采集键）。
    ///
    /// `channels` 必须与本次"测到的"通道一致：逐采集声明是按 `receipt.captures` 里的通道
    /// 挂到索引条目上的（生产上这张表就是 worker 回执里校验过的采集）。
    fn receipt_with_raw(raw: Value, channels: &[u32]) -> ToolReceipt {
        let captures = channels
            .iter()
            .map(
                |channel| crate::calibration::measure_tool::MeasuredCapture {
                    channel: *channel,
                    path: PathBuf::from(format!("ch{channel}.wav")),
                    sha256: hex(0xa0),
                    bytes: 1_234,
                    sample_rate_hz: 48_000,
                    channels: 2,
                    frames: 4_096,
                    recorded_unix: 1_700_000_500 + u64::from(*channel),
                },
            )
            .collect();
        ToolReceipt {
            captures,
            raw,
            ..receipt_stub()
        }
    }

    /// T365 验收 1：旧索引有 ch0/ch1、新 job 只测 ch2 -> 合并成 3 条，ch0/ch1 的 sha/bytes 未变。
    #[test]
    fn merge_keeps_captures_of_channels_the_new_job_did_not_measure() {
        let root = temp_project("merge-keep");
        let measurement_dir = root.join("measurement");
        write_index(
            &measurement_dir,
            &previous_index_json(
                "job-0035",
                "demo",
                vec![capture_entry(0, 0xa0, 1_234), capture_entry(1, 0xb0, 2_345)],
            ),
        );
        let receipt_bytes = b"receipt-0036";
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            receipt_bytes,
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["points"], json!(3), "{index}");
        assert_eq!(index["merged"], json!(true), "{index}");
        assert_eq!(
            index["merged_from_jobs"],
            json!(["job-0035", "job-0036"]),
            "{index}"
        );
        assert_eq!(index["merge_skipped_reason"], Value::Null, "{index}");
        let captures = index["captures"].as_array().expect("captures");
        assert_eq!(captures.len(), 3, "{index}");
        // 本次没测的声道：artifact/sha256/bytes/frames/recorded_unix 原样保留。
        assert_eq!(captures[0]["channel"], json!(0));
        assert_eq!(captures[0]["artifact"], json!("capture/ch0.wav"));
        assert_eq!(captures[0]["sha256"], json!(hex(0xa0)));
        assert_eq!(captures[0]["bytes"], json!(1_234));
        assert_eq!(captures[0]["frames"], json!(4_096));
        assert_eq!(captures[0]["recorded_unix"], json!(1_700_000_000u64));
        assert_eq!(captures[1]["channel"], json!(1));
        assert_eq!(captures[1]["sha256"], json!(hex(0xb0)));
        assert_eq!(captures[1]["bytes"], json!(2_345));
        // 本次测的声道：本次 job 的条目。
        assert_eq!(captures[2]["channel"], json!(2));
        assert_eq!(captures[2]["sha256"], json!(hex(0xc0)));
        assert_eq!(captures[2]["bytes"], json!(3_456));
        // 汇总按合并后的全部捕获重算。
        assert_eq!(index["frames"], json!(4_096 * 3), "{index}");
        assert_eq!(
            index["total_bytes"],
            json!(1_234 + 2_345 + 3_456),
            "{index}"
        );
        assert_eq!(index["sample_rates_hz"], json!([48_000]), "{index}");
        // job_id 是最后写入的；tool_receipt 保持单条形状；tool_receipts 按时间序累加。
        assert_eq!(index["job_id"], json!("job-0036"), "{index}");
        assert_eq!(
            index["tool_receipt"]["sha256"],
            json!(sha256_hex(receipt_bytes)),
            "{index}"
        );
        assert_eq!(
            index["tool_receipts"],
            json!([
                {
                    "job_id": "job-0035",
                    "artifact": TOOL_RECEIPT_FILE,
                    "sha256": hex(0x11),
                    "bytes": 10,
                },
                {
                    "job_id": "job-0036",
                    "artifact": format!("{CAPTURE_TAKES_DIR}/job-0036/{TOOL_RECEIPT_FILE}"),
                    "sha256": sha256_hex(receipt_bytes),
                    "bytes": receipt_bytes.len(),
                },
            ]),
            "{index}"
        );
        let _ = fs::remove_dir_all(root);
    }

    /// T365 验收 2：旧索引有 ch0/ch1、新 job 也测了 ch1（新 sha）-> ch1 只有一条且是新 sha。
    #[test]
    fn merge_replaces_a_remeasured_channel_with_the_newest_capture() {
        let root = temp_project("merge-replace");
        let measurement_dir = root.join("measurement");
        write_index(
            &measurement_dir,
            &previous_index_json(
                "job-0035",
                "demo",
                vec![capture_entry(0, 0xa0, 1_234), capture_entry(1, 0xb0, 2_345)],
            ),
        );
        let receipt_bytes = b"receipt-0036";
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            receipt_bytes,
            &[verified_capture(1, 0xd0, 9_999)],
        );
        assert_eq!(index["points"], json!(2), "{index}");
        let captures = index["captures"].as_array().expect("captures");
        assert_eq!(captures.len(), 2, "{index}");
        assert_eq!(captures[0]["channel"], json!(0));
        assert_eq!(captures[0]["sha256"], json!(hex(0xa0)), "{index}");
        let channel_one: Vec<&Value> = captures
            .iter()
            .filter(|capture| capture["channel"] == json!(1))
            .collect();
        assert_eq!(channel_one.len(), 1, "重测的声道不许出现两条: {index}");
        assert_eq!(channel_one[0]["sha256"], json!(hex(0xd0)), "{index}");
        assert_eq!(channel_one[0]["bytes"], json!(9_999), "{index}");
        // 重测不重复计数：frames/total_bytes 按合并后的两条算。
        assert_eq!(index["frames"], json!(4_096 * 2), "{index}");
        assert_eq!(index["total_bytes"], json!(1_234 + 9_999), "{index}");
        assert_eq!(
            index["merged_from_jobs"],
            json!(["job-0035", "job-0036"]),
            "{index}"
        );
        let _ = fs::remove_dir_all(root);
    }

    /// T365 验收 3：旧索引不存在 / JSON 坏掉 -> 与旧行为一致（只有本次捕获），并写
    /// merge_skipped_reason。
    #[test]
    fn merge_skips_when_the_previous_index_is_missing_or_corrupt() {
        let root = temp_project("merge-skip");
        let measurement_dir = root.join("measurement");
        fs::create_dir_all(&measurement_dir).expect("measurement dir");
        // ① 第一次测量：工程里还没有旧索引。
        let index = next_batch(
            &measurement_dir,
            "job-0035",
            b"receipt-0035",
            &[verified_capture(0, 0xa0, 1_234)],
        );
        assert_eq!(index["points"], json!(1), "{index}");
        assert_eq!(index["merged"], json!(false), "{index}");
        assert_eq!(index["merged_from_jobs"], json!([]), "{index}");
        assert_eq!(index["captures"][0]["channel"], json!(0), "{index}");
        let reason = index["merge_skipped_reason"].as_str().unwrap_or("");
        assert!(reason.contains("no previous measurement index"), "{index}");
        // 不合并时回执历史从本次起算。
        assert_eq!(
            index["tool_receipts"].as_array().map(Vec::len),
            Some(1),
            "{index}"
        );
        // ② 旧索引存在但不是 JSON：也不猜，只用本次捕获。
        fs::write(
            measurement_dir.join(PROJECT_MEASUREMENT_INDEX),
            b"{not json",
        )
        .expect("write broken index");
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            b"receipt-0036",
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["points"], json!(1), "{index}");
        assert_eq!(index["merged"], json!(false), "{index}");
        assert_eq!(index["captures"][0]["channel"], json!(2), "{index}");
        let reason = index["merge_skipped_reason"].as_str().unwrap_or("");
        assert!(reason.contains("not valid JSON"), "{index}");
        let _ = fs::remove_dir_all(root);
    }

    /// T365：旧索引属于别的工程 / 有条目畸形 -> 整份不合并（不跨工程、不半份合并）。
    #[test]
    fn merge_skips_when_the_previous_index_is_foreign_or_malformed() {
        let root = temp_project("merge-foreign");
        let measurement_dir = root.join("measurement");
        // ① 属于别的工程：不许把别的工程的捕获搬进来。
        write_index(
            &measurement_dir,
            &previous_index_json("job-0035", "other", vec![capture_entry(0, 0xa0, 1_234)]),
        );
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            b"receipt-0036",
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(false), "{index}");
        assert_eq!(index["points"], json!(1), "{index}");
        let reason = index["merge_skipped_reason"].as_str().unwrap_or("");
        assert!(reason.contains("belongs to project"), "{index}");
        // ② 同工程但有畸形条目（缺 sha256）：整份不合并，不平半份。
        let mut broken = previous_index_json(
            "job-0035",
            "demo",
            vec![capture_entry(0, 0xa0, 1_234), capture_entry(1, 0xb0, 2_345)],
        );
        broken["captures"][1]
            .as_object_mut()
            .expect("capture object")
            .remove("sha256");
        write_index(&measurement_dir, &broken);
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            b"receipt-0036",
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(false), "{index}");
        assert_eq!(index["points"], json!(1), "畸形索引不半份合并: {index}");
        assert_eq!(index["merged_from_jobs"], json!([]), "{index}");
        let reason = index["merge_skipped_reason"].as_str().unwrap_or("");
        assert!(reason.contains("captures[1]"), "{index}");
        let _ = fs::remove_dir_all(root);
    }

    /// T365：回执/job 历史按时间序累加、最多 32 条（超出丢最旧）；旧版索引只有单条
    /// tool_receipt 时用它 + job_id 起一条历史（旧索引本来就那样写，不是猜）。
    #[test]
    fn merge_history_is_chronological_and_capped() {
        let root = temp_project("merge-history");
        let measurement_dir = root.join("measurement");
        let jobs: Vec<String> = (0..40u32).map(|index| format!("job-{index:04}")).collect();
        let receipts: Vec<Value> = jobs
            .iter()
            .enumerate()
            .map(|(index, job)| {
                json!({
                    "job_id": job,
                    "artifact": TOOL_RECEIPT_FILE,
                    "sha256": hex(index as u8),
                    "bytes": 10 + index as u64,
                })
            })
            .collect();
        let mut previous =
            previous_index_json("job-0039", "demo", vec![capture_entry(0, 0xa0, 1_234)]);
        previous["merged_from_jobs"] = json!(jobs);
        previous["tool_receipts"] = json!(receipts);
        write_index(&measurement_dir, &previous);
        let receipt_bytes = b"receipt-0040";
        let index = next_batch(
            &measurement_dir,
            "job-0040",
            receipt_bytes,
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(true), "{index}");
        let merged_jobs = index["merged_from_jobs"].as_array().expect("merged jobs");
        assert_eq!(merged_jobs.len(), MAX_MERGED_JOBS, "{index}");
        assert_eq!(
            merged_jobs.first().and_then(Value::as_str),
            Some("job-0009")
        );
        assert_eq!(merged_jobs.last().and_then(Value::as_str), Some("job-0040"));
        let receipts = index["tool_receipts"].as_array().expect("receipts");
        assert_eq!(receipts.len(), MAX_TOOL_RECEIPTS, "{index}");
        assert_eq!(
            receipts.last().and_then(|entry| entry["job_id"].as_str()),
            Some("job-0040"),
            "{index}"
        );
        assert_eq!(
            receipts.last().and_then(|entry| entry["sha256"].as_str()),
            Some(sha256_hex(receipt_bytes).as_str()),
            "{index}"
        );
        // 旧版索引（只有单条 tool_receipt、没有 tool_receipts）也能沿用出历史。
        let mut legacy =
            previous_index_json("job-0035", "demo", vec![capture_entry(0, 0xa0, 1_234)]);
        legacy
            .as_object_mut()
            .expect("index object")
            .remove("tool_receipts");
        write_index(&measurement_dir, &legacy);
        let receipt_bytes = b"receipt-0036";
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            receipt_bytes,
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(true), "{index}");
        assert_eq!(
            index["tool_receipts"],
            json!([
                {
                    "job_id": "job-0035",
                    "artifact": TOOL_RECEIPT_FILE,
                    "sha256": hex(0x11),
                    "bytes": 10,
                },
                {
                    "job_id": "job-0036",
                    "artifact": format!("{CAPTURE_TAKES_DIR}/job-0036/{TOOL_RECEIPT_FILE}"),
                    "sha256": sha256_hex(receipt_bytes),
                    "bytes": receipt_bytes.len(),
                },
            ]),
            "{index}"
        );
        let _ = fs::remove_dir_all(root);
    }

    // -----------------------------------------------------------------
    // 逐采集测量声明（T371）：电平 / 扫频形状跟着每条 capture 走
    // -----------------------------------------------------------------

    /// 一份全带宽的根键扫频声明（老 worker 的形状：一批测量共用一份）。
    fn full_band_root_sweep(seconds: f64) -> Value {
        json!({
            "start_hz": 20.0,
            "end_hz": 20_000.0,
            "seconds": seconds,
            "fade_ms": 10.0,
            "repeats": 3,
            "repeat_gap_seconds": 0.5,
            "pre_seconds": 1.5,
            "post_seconds": 1.5,
        })
    }

    /// T371 验收 ①：两个 job 用不同电平/不同频段测不同通道，合并后**每个 capture 保留自己
    /// 那一份** level_dbfs / sweep（互不覆盖）。
    #[test]
    fn merged_captures_keep_their_own_level_and_sweep() {
        let root = temp_project("merge-per-capture-stimulus");
        let measurement_dir = root.join("measurement");
        // job-0035：全带宽、-24 dBFS、settle 1200 ms（根键声明，T370b 之前的老形状）。
        let first = receipt_with_raw(
            json!({
                "level_dbfs": -24.0,
                "devices": { "settle_ms": 1_200 },
                "sweep": full_band_root_sweep(5.0),
                "captures": [],
            }),
            &[0],
        );
        let index = next_batch_with_receipt(
            &measurement_dir,
            "job-0035",
            &first,
            b"receipt-0035",
            &[verified_capture(0, 0xa0, 1_234)],
        );
        let capture = &index["captures"][0];
        assert_eq!(capture["level_dbfs"], json!(-24.0), "{index}");
        assert_eq!(capture["sweep"]["start_hz"], json!(20.0), "{index}");
        assert_eq!(capture["sweep"]["end_hz"], json!(20_000.0), "{index}");
        // pre = 回执 sweep.pre_seconds 1.5 + devices.settle_ms 1200/1000 = 2.7（T368 口径）。
        assert_eq!(capture["sweep"]["pre_seconds"], json!(2.7), "{index}");
        write_index(&measurement_dir, &index);

        // job-0036：低音炮 8 号通道带限 20–200 Hz、单独给了 -6 dBFS（T369 逐采集键）。
        let second = receipt_with_raw(
            json!({
                "level_dbfs": -24.0,
                "devices": { "settle_ms": 1_200 },
                "sweep": full_band_root_sweep(5.0),
                "captures": [{
                    "channel": 8,
                    "level_dbfs": -6.0,
                    "sweep": {
                        "start_hz": 20.0,
                        "end_hz": 200.0,
                        "seconds": 8.0,
                        "fade_ms": 10.0,
                        "repeats": 2,
                        "repeat_gap_seconds": 1.0,
                        "pre_seconds": 0.8,
                        "post_seconds": 2.0,
                    },
                }],
            }),
            &[8],
        );
        let index = next_batch_with_receipt(
            &measurement_dir,
            "job-0036",
            &second,
            b"receipt-0036",
            &[verified_capture(8, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(true), "{index}");
        assert_eq!(index["points"], json!(2), "{index}");
        let captures = index["captures"].as_array().expect("captures");
        assert_eq!(captures.len(), 2, "{index}");
        // ch0 还是 job-0035 那一份：合并没有把它的电平/频段覆盖成低音炮的。
        assert_eq!(captures[0]["channel"], json!(0), "{index}");
        assert_eq!(captures[0]["level_dbfs"], json!(-24.0), "{index}");
        assert_eq!(captures[0]["sweep"]["end_hz"], json!(20_000.0), "{index}");
        assert_eq!(captures[0]["sweep"]["seconds"], json!(5.0), "{index}");
        assert_eq!(captures[0]["sweep"]["pre_seconds"], json!(2.7), "{index}");
        // ch8 是 job-0036 自己那一份：不同电平、不同频段、不同 pre（0.8 + 1.2 = 2.0）。
        assert_eq!(captures[1]["channel"], json!(8), "{index}");
        assert_eq!(captures[1]["level_dbfs"], json!(-6.0), "{index}");
        assert_eq!(captures[1]["sweep"]["start_hz"], json!(20.0), "{index}");
        assert_eq!(captures[1]["sweep"]["end_hz"], json!(200.0), "{index}");
        assert_eq!(captures[1]["sweep"]["seconds"], json!(8.0), "{index}");
        assert_eq!(captures[1]["sweep"]["repeats"], json!(2), "{index}");
        assert_eq!(captures[1]["sweep"]["pre_seconds"], json!(2.0), "{index}");
        // 来源逐条写清：谁说明低音炮这条的电平是从 captures[channel=8] 来的。
        let level_source = captures[1]["stimulus_source"]["level_dbfs"]
            .as_str()
            .unwrap_or("");
        assert!(
            level_source.contains("captures[channel=8].level_dbfs"),
            "{level_source}"
        );
        let sweep_source = captures[1]["stimulus_source"]["sweep"]
            .as_str()
            .unwrap_or("");
        assert!(
            sweep_source.contains("captures[channel=8].sweep"),
            "{sweep_source}"
        );
        let pre_source = captures[1]["stimulus_source"]["pre_seconds"]
            .as_str()
            .unwrap_or("");
        assert!(
            pre_source.contains("devices.settle_ms 1200"),
            "{pre_source}"
        );
        // ch0 的来源指向回执根键（同一份索引里两种来源并存）。
        let root_source = captures[0]["stimulus_source"]["sweep"]
            .as_str()
            .unwrap_or("");
        assert!(root_source.contains("sweep"), "{root_source}");
        let _ = fs::remove_dir_all(root);
    }

    /// T371：pre_seconds 写进索引时**只加一次**设备 settle；缺 settle 时不写（不猜，写明原因）。
    #[test]
    fn capture_sweep_pre_seconds_adds_the_device_settle_exactly_once() {
        let root = temp_project("per-capture-pre");
        let measurement_dir = root.join("measurement");
        let receipt = receipt_with_raw(
            json!({
                "level_dbfs": -24.0,
                "devices": { "settle_ms": 1_200, "playback": "hw:1,0", "capture": "hw:2,0" },
                "sweep": full_band_root_sweep(5.0),
            }),
            &[0],
        );
        let index = next_batch_with_receipt(
            &measurement_dir,
            "job-0035",
            &receipt,
            b"receipt-0035",
            &[verified_capture(0, 0xa0, 1_234)],
        );
        let capture = &index["captures"][0];
        assert_eq!(capture["sweep"]["pre_seconds"], json!(2.7), "{index}");
        let source = capture["stimulus_source"]["pre_seconds"]
            .as_str()
            .unwrap_or("");
        assert!(source.contains("devices.settle_ms 1200"), "{source}");
        assert!(source.contains("1.5"), "{source}");
        assert!(source.contains("never add settle"), "{source}");
        // 缺 devices.settle_ms：pre_seconds 不写（只写 sweep.pre_seconds 会少算整段 settle）。
        let receipt = receipt_with_raw(
            json!({
                "level_dbfs": -24.0,
                "sweep": full_band_root_sweep(5.0),
            }),
            &[1],
        );
        let index = next_batch_with_receipt(
            &measurement_dir,
            "job-0036",
            &receipt,
            b"receipt-0036",
            &[verified_capture(1, 0xb0, 2_345)],
        );
        let capture = &index["captures"][0];
        let sweep = capture["sweep"].as_object().expect("sweep object");
        assert!(
            !sweep.contains_key("pre_seconds"),
            "缺 settle 时不许写 pre_seconds: {index}"
        );
        // 其余扫频字段照写（缺的只有 pre）。
        assert_eq!(sweep.get("start_hz"), Some(&json!(20.0)), "{index}");
        let source = capture["stimulus_source"]["pre_seconds"]
            .as_str()
            .unwrap_or("");
        assert!(source.contains("omitted"), "{source}");
        assert!(source.contains("devices.settle_ms"), "{source}");
        let _ = fs::remove_dir_all(root);
    }

    /// T371：回执什么都没声明时索引不加任何新字段（读侧回落请求/缺省，绝不编）。
    #[test]
    fn capture_stimulus_is_omitted_when_the_receipt_declares_nothing() {
        let root = temp_project("per-capture-none");
        let measurement_dir = root.join("measurement");
        let index = next_batch(
            &measurement_dir,
            "job-0035",
            b"receipt-0035",
            &[verified_capture(0, 0xa0, 1_234)],
        );
        let capture = index["captures"][0].as_object().expect("capture object");
        for field in ["level_dbfs", "sweep", "stimulus_source"] {
            assert!(
                !capture.contains_key(field),
                "回执没声明就不写 {field}: {index}"
            );
        }
        // 既有字段一个不少（T371 只做加法）。
        for field in [
            "channel",
            "artifact",
            "bytes",
            "sha256",
            "sample_rate_hz",
            "channels",
            "frames",
            "recorded_unix",
        ] {
            assert!(capture.contains_key(field), "缺既有字段 {field}: {index}");
        }
        let _ = fs::remove_dir_all(root);
    }

    /// T371：旧索引里的逐采集声明畸形 -> 整份不合并（与本模块其余字段同一判据）；
    /// 旧索引没有这些字段（T371 之前写的）-> 正常合并，新捕获带自己的声明。
    #[test]
    fn a_malformed_capture_stimulus_in_the_previous_index_skips_the_merge() {
        let root = temp_project("merge-bad-stimulus");
        let measurement_dir = root.join("measurement");
        let mut previous =
            previous_index_json("job-0035", "demo", vec![capture_entry(0, 0xa0, 1_234)]);
        previous["captures"][0]["level_dbfs"] = json!("loud");
        write_index(&measurement_dir, &previous);
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            b"receipt-0036",
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(false), "{index}");
        assert_eq!(index["points"], json!(1), "{index}");
        let reason = index["merge_skipped_reason"].as_str().unwrap_or("");
        assert!(reason.contains("level_dbfs"), "{index}");
        // T371 之前写的旧索引（没有逐采集声明）：合并照旧，新捕获带自己的那一份。
        write_index(
            &measurement_dir,
            &previous_index_json("job-0035", "demo", vec![capture_entry(0, 0xa0, 1_234)]),
        );
        let receipt = receipt_with_raw(
            json!({
                "level_dbfs": -24.0,
                "devices": { "settle_ms": 1_200 },
                "sweep": full_band_root_sweep(5.0),
            }),
            &[2],
        );
        let index = next_batch_with_receipt(
            &measurement_dir,
            "job-0036",
            &receipt,
            b"receipt-0036",
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(true), "{index}");
        let captures = index["captures"].as_array().expect("captures");
        assert_eq!(captures.len(), 2, "{index}");
        assert_eq!(captures[0]["channel"], json!(0), "{index}");
        assert!(captures[0].get("level_dbfs").is_none(), "{index}");
        assert_eq!(captures[1]["channel"], json!(2), "{index}");
        assert_eq!(captures[1]["level_dbfs"], json!(-24.0), "{index}");
        assert_eq!(captures[1]["sweep"]["pre_seconds"], json!(2.7), "{index}");
        let _ = fs::remove_dir_all(root);
    }

    // =================================================================
    // T372b：按目标声压的闭环逐通道配平（D-050）
    // =================================================================

    /// 线性链路：1 dB 电平 = 1 dB SPL，链路增益 128 dB（真机 117–137 dB 的量级）。
    /// 起始 -60 dBFS -> 68 dB SPL，一步 +12 dB 正好到 80 dB SPL：两轮收敛。
    fn linear_chain(_channel: u32, level_dbfs: f64) -> f64 {
        level_dbfs + 128.0
    }

    /// 压缩链路（2026-12-14 真机顶置的形态）：-44.9 dBFS 以下 130 dB 增益，往上只剩 0.53 dB/dB。
    fn compressive_chain(_channel: u32, level_dbfs: f64) -> f64 {
        const KNEE_LEVEL_DBFS: f64 = -44.9;
        const KNEE_SPL_DB: f64 = 85.1;
        const HIGH_LEVEL_DBFS: f64 = -24.0;
        const HIGH_SPL_DB: f64 = 93.0;
        if level_dbfs <= KNEE_LEVEL_DBFS {
            level_dbfs + 130.0
        } else {
            KNEE_SPL_DB
                + (level_dbfs - KNEE_LEVEL_DBFS) * (HIGH_SPL_DB - KNEE_SPL_DB)
                    / (HIGH_LEVEL_DBFS - KNEE_LEVEL_DBFS)
        }
    }

    /// 1 dB 只换来 0.2 dB SPL 的陡压缩：电平一路顶到上限还是差得远（用它验 Impossible）。
    fn headroom_chain(_channel: u32, level_dbfs: f64) -> f64 {
        30.0 + 0.2 * (level_dbfs + 60.0)
    }

    /// 每 dB 只换来 0.1 dB SPL 的极端压缩：6 轮里每一步都还没到顶，但轮次用完了（用它验 Exhausted）。
    fn creeping_chain(_channel: u32, level_dbfs: f64) -> f64 {
        70.0 + 0.1 * (level_dbfs + 60.0)
    }

    /// 生产口径的闭环配置（与 MeasureJobBackend::level_search_config 同一组常数）。
    fn search_config(target_spl_db: f64) -> LevelSearchConfig {
        LevelSearchConfig {
            target_spl_db,
            tolerance_db: DEFAULT_TOLERANCE_DB,
            max_rounds: LEVEL_SEARCH_MAX_ROUNDS,
            start_offset_db: DEFAULT_MIN_LEVEL_DBFS,
            max_step_db: LEVEL_SEARCH_MAX_STEP_DB,
            min_level_dbfs: DEFAULT_MIN_LEVEL_DBFS,
            max_level_dbfs: DEFAULT_MAX_LEVEL_DBFS,
        }
    }

    /// 用可注入的探针闭包跑一次闭环；返回全过程与每一轮的计划（断言电平/扫频形状用）。
    fn drive_closed_loop(
        config: &LevelSearchConfig,
        channels: &[u32],
        chain: &dyn Fn(u32, f64) -> f64,
    ) -> (LevelSearchOutcome, Vec<ProbeRoundPlan>) {
        let mut plans: Vec<ProbeRoundPlan> = Vec::new();
        let outcome = run_level_search(
            config,
            channels,
            &[],
            MeasureProbeSpec::default(),
            |plan| {
                plans.push(plan.clone());
                Ok(ProbeRoundResult {
                    probes: plan
                        .channel_levels
                        .iter()
                        .map(|(channel, level_dbfs)| LevelProbe {
                            channel: *channel,
                            level_dbfs: *level_dbfs,
                            spl_peak_db: chain(*channel, *level_dbfs),
                        })
                        .collect(),
                    elapsed_seconds: 5.2,
                })
            },
            |_round| Ok(()),
        );
        (outcome, plans)
    }

    /// 硬约束（D-050）：**任何一轮**探针的实测 SPL 都不得超过 target + tolerance。
    fn assert_never_probed_above(outcome: &LevelSearchOutcome, ceiling_db: f64) {
        assert!(!outcome.run.rounds.is_empty(), "闭环至少要跑一轮");
        for round in &outcome.run.rounds {
            for probe in &round.probes {
                assert!(
                    probe.spl_peak_db <= ceiling_db + 1e-9,
                    "第 {} 轮通道 {} 实测 {:.2} dB SPL 超过上限 {ceiling_db:.2} dB SPL",
                    round.round,
                    probe.channel,
                    probe.spl_peak_db
                );
            }
        }
    }

    // ① 输入解析/校验
    #[test]
    fn level_inputs_accept_a_sane_plan_and_reject_out_of_range_values() {
        let channels = vec![0u32, 7];
        let ok = MeasureLevelInputs {
            target_spl_db: Some(80.0),
            levels: Some(vec![MeasureChannelLevel {
                channel: 0,
                level_dbfs: -40.0,
            }]),
            bands: Some(vec![MeasureChannelBand {
                channel: 7,
                start_hz: 20.0,
                end_hz: 200.0,
            }]),
            probe: Some(MeasureProbeSpec {
                seconds: 0.5,
                repeats: 2,
            }),
        };
        validate_measure_level_inputs(Some(&channels), &ok).expect("合法输入");

        // 目标声压越界/非有限 -> E_LEVEL_SEARCH_INVALID + 字段名
        for target in [59.9, 95.1, f64::NAN] {
            let mut inputs = ok.clone();
            inputs.target_spl_db = Some(target);
            let (field, reason) =
                validate_measure_level_inputs(Some(&channels), &inputs).expect_err("target");
            assert_eq!(field, "inputs.target_spl_db", "{reason}");
            assert!(reason.starts_with(E_LEVEL_SEARCH_INVALID), "{reason}");
        }

        // 探针形状越界 -> 字段名指到 inputs.probe.seconds/.repeats
        for (probe, field) in [
            (
                MeasureProbeSpec {
                    seconds: 0.2,
                    repeats: 1,
                },
                "inputs.probe.seconds",
            ),
            (
                MeasureProbeSpec {
                    seconds: 6.0,
                    repeats: 1,
                },
                "inputs.probe.seconds",
            ),
            (
                MeasureProbeSpec {
                    seconds: 1.0,
                    repeats: 0,
                },
                "inputs.probe.repeats",
            ),
            (
                MeasureProbeSpec {
                    seconds: 1.0,
                    repeats: 9,
                },
                "inputs.probe.repeats",
            ),
        ] {
            let mut inputs = ok.clone();
            inputs.probe = Some(probe);
            let (got, reason) =
                validate_measure_level_inputs(Some(&channels), &inputs).expect_err("probe");
            assert_eq!(got, field, "{reason}");
            assert!(reason.starts_with(E_LEVEL_SEARCH_INVALID), "{reason}");
        }

        // 一个字段都不给 = 空集合（T371 行为），校验照样过。
        validate_measure_level_inputs(None, &MeasureLevelInputs::default()).expect("空输入合法");
    }

    // ① 输入解析/校验：通道必须是本次 channels 的子集
    #[test]
    fn level_and_band_channels_must_belong_to_this_jobs_channels() {
        let channels = vec![0u32, 1];
        // 只给 levels / 只给 bands 的输入（其余字段缺省）。
        let levels_inputs = |levels: Vec<MeasureChannelLevel>| MeasureLevelInputs {
            levels: Some(levels),
            ..MeasureLevelInputs::default()
        };
        let bands_inputs = |bands: Vec<MeasureChannelBand>| MeasureLevelInputs {
            bands: Some(bands),
            ..MeasureLevelInputs::default()
        };

        let (field, reason) = validate_measure_level_inputs(
            Some(&channels),
            &levels_inputs(vec![MeasureChannelLevel {
                channel: 3,
                level_dbfs: -40.0,
            }]),
        )
        .expect_err("level channel");
        assert_eq!(field, "inputs.levels");
        assert!(reason.starts_with(E_MEASURE_CHANNEL), "{reason}");

        let (field, reason) = validate_measure_level_inputs(
            Some(&channels),
            &levels_inputs(vec![
                MeasureChannelLevel {
                    channel: 0,
                    level_dbfs: -40.0,
                },
                MeasureChannelLevel {
                    channel: 0,
                    level_dbfs: -30.0,
                },
            ]),
        )
        .expect_err("duplicate");
        assert_eq!(field, "inputs.levels");
        assert!(reason.starts_with(E_MEASURE_CHANNEL), "{reason}");

        let (field, reason) = validate_measure_level_inputs(
            Some(&channels),
            &levels_inputs(vec![MeasureChannelLevel {
                channel: 0,
                level_dbfs: 1.0,
            }]),
        )
        .expect_err("level range");
        assert_eq!(field, "inputs.levels[0].level_dbfs");
        assert!(reason.starts_with(E_LEVEL_SEARCH_INVALID), "{reason}");

        for (band, field) in [
            (
                MeasureChannelBand {
                    channel: 1,
                    start_hz: 10.0,
                    end_hz: 200.0,
                },
                "inputs.bands[0].start_hz",
            ),
            (
                MeasureChannelBand {
                    channel: 1,
                    start_hz: 20.0,
                    end_hz: 25_000.0,
                },
                "inputs.bands[0].end_hz",
            ),
            (
                MeasureChannelBand {
                    channel: 1,
                    start_hz: 200.0,
                    end_hz: 20.0,
                },
                "inputs.bands[0].start_hz",
            ),
        ] {
            let (got, reason) =
                validate_measure_level_inputs(Some(&channels), &bands_inputs(vec![band]))
                    .expect_err("band");
            assert_eq!(got, field, "{reason}");
            assert!(reason.starts_with(E_LEVEL_SEARCH_INVALID), "{reason}");
        }

        let (field, reason) = validate_measure_level_inputs(
            Some(&channels),
            &bands_inputs(vec![MeasureChannelBand {
                channel: 4,
                start_hz: 20.0,
                end_hz: 200.0,
            }]),
        )
        .expect_err("band channel");
        assert_eq!(field, "inputs.bands");
        assert!(reason.starts_with(E_MEASURE_CHANNEL), "{reason}");

        // 闭环必须有显式通道列表（不能拿 worker 缺省的单通道去配平多路）。
        let target_only = MeasureLevelInputs {
            target_spl_db: Some(80.0),
            ..MeasureLevelInputs::default()
        };
        let (field, reason) =
            validate_measure_level_inputs(None, &target_only).expect_err("no channels");
        assert_eq!(field, "inputs.channels");
        assert!(reason.starts_with(E_MEASURE_CHANNEL), "{reason}");
    }

    // ② 回归：省略全部新参数 -> 请求与今天逐字一致
    #[test]
    fn omitting_every_new_input_keeps_todays_request() {
        let inputs = measure_inputs();
        validate_measure_inputs(&inputs).expect("老请求仍然合法");
        assert!(
            inputs.level_inputs().is_empty(),
            "老请求不该凭空长出电平搜索字段"
        );
        assert_eq!(
            level_plan_decision(&inputs.level_inputs(), inputs.channels.as_deref()),
            LevelPlanDecision::Plain,
            "没给 target/levels 就绝不跑闭环"
        );
        let root = temp_project("no-level-plan");
        let backend = MeasureJobBackend::new(config(root.clone()), inputs);
        let measurement_dir = root
            .join(PROJECTS_DIR)
            .join("demo")
            .join(PROJECT_MEASUREMENT_DIR);
        let request =
            backend.measure_request("demo", &measurement_dir, &MeasureLevelPlan::default());
        assert!(request.channel_levels.is_empty(), "{request:?}");
        assert!(request.channel_bands.is_empty(), "{request:?}");
        assert_eq!(request.sweep_seconds, None, "{request:?}");
        assert_eq!(request.repeats, None, "{request:?}");
        assert_eq!(request.level_dbfs, None, "{request:?}");
        let _ = fs::remove_dir_all(root);
    }

    // ③ 闭环：线性链路两轮收敛，且任何一轮都不越过目标
    #[test]
    fn a_linear_chain_converges_in_two_rounds_without_ever_probing_above_the_target() {
        let config = search_config(80.0);
        // 128 dB 链路：-60 dBFS -> 68 dB SPL，一步 +12 -> -48 dBFS -> 80 dB SPL 收敛。
        let (outcome, plans) = drive_closed_loop(&config, &[0], &linear_chain);
        assert!(outcome.failure.is_none(), "{:?}", outcome.failure);
        assert!(outcome.run.converged, "{:?}", outcome.run.rounds);
        assert_eq!(outcome.run.rounds.len(), 2, "{:?}", outcome.run.rounds);
        assert_eq!(outcome.run.rounds[0].status, RoundStatus::Continue);
        assert_eq!(outcome.run.rounds[1].status, RoundStatus::Converged);
        assert_eq!(outcome.run.final_levels, vec![(0, -48.0)]);
        // 起始电平 = 允许的最低驱动电平（不是声压预测）。
        assert_eq!(plans[0].channel_levels, vec![(0, DEFAULT_MIN_LEVEL_DBFS)]);
        assert_eq!(plans[1].channel_levels, vec![(0, -48.0)]);
        // 探针用的是短扫频（1 s x 1 遍）。
        assert_eq!(plans[0].seconds, DEFAULT_PROBE_SECONDS);
        assert_eq!(plans[0].repeats, DEFAULT_PROBE_REPEATS);
        // 硬约束：任何一轮都没测到 target + tolerance 以上。
        assert_never_probed_above(&outcome, 80.0 + DEFAULT_TOLERANCE_DB);
        // 逐轮耗时被记录（2 轮 x 5.2 s）。
        assert!((outcome.run.total_elapsed_seconds - 10.4).abs() < 1e-9);
        for round in &outcome.run.rounds {
            assert!((round.elapsed_seconds - 5.2).abs() < 1e-9);
        }
    }

    // ③ 闭环：压缩链路也不越过目标（从下往上逼近）
    #[test]
    fn a_compressive_chain_converges_without_ever_probing_above_the_target() {
        let config = search_config(80.0);
        let (outcome, plans) = drive_closed_loop(&config, &[2], &compressive_chain);
        assert!(outcome.run.converged, "{:?}", outcome.run.rounds);
        assert_never_probed_above(&outcome, 80.0 + DEFAULT_TOLERANCE_DB);
        // 电平单调上行（从下往上，不来回振）。
        let levels: Vec<f64> = plans.iter().map(|plan| plan.channel_levels[0].1).collect();
        for pair in levels.windows(2) {
            assert!(pair[1] > pair[0], "电平必须单调上行：{levels:?}");
        }
        let last = outcome.run.rounds.last().expect("至少一轮");
        assert!(
            (last.probes[0].spl_peak_db - 80.0).abs() <= DEFAULT_TOLERANCE_DB,
            "{last:?}"
        );
    }

    // ③ 闭环：13 dB 增益差的通道各自收敛
    #[test]
    fn channels_with_a_13_db_gain_difference_are_balanced_independently() {
        let config = search_config(80.0);
        // 前置 117 dB、低音炮 137 dB（真机实测差 13 dB 以上）：目标都是 80 dB SPL。
        let (outcome, _plans) = drive_closed_loop(&config, &[0, 7], &|channel, level| {
            level + if channel == 0 { 117.0 } else { 137.0 }
        });
        assert!(outcome.run.converged, "{:?}", outcome.run.rounds);
        assert_never_probed_above(&outcome, 80.0 + DEFAULT_TOLERANCE_DB);
        let final_levels = &outcome.run.final_levels;
        assert_eq!(final_levels.len(), 2, "{final_levels:?}");
        assert!(
            (final_levels[0].1 - (-37.0)).abs() <= DEFAULT_TOLERANCE_DB,
            "{final_levels:?}"
        );
        assert!(
            (final_levels[1].1 - (-57.0)).abs() <= DEFAULT_TOLERANCE_DB,
            "{final_levels:?}"
        );
    }

    // ⑤ 不收敛 -> 失败码 + 每一轮实测/耗时都在错误里（不静默用最后一轮）
    #[test]
    fn a_target_that_can_never_be_reached_fails_with_every_round_in_the_error() {
        let config = search_config(80.0);
        let (outcome, plans) = drive_closed_loop(&config, &[1], &creeping_chain);
        assert!(!outcome.run.converged);
        assert_eq!(
            outcome.run.rounds.len(),
            LEVEL_SEARCH_MAX_ROUNDS as usize,
            "{:?}",
            outcome.run.rounds
        );
        assert_eq!(plans.len(), LEVEL_SEARCH_MAX_ROUNDS as usize);
        assert!(
            outcome.run.final_levels.is_empty(),
            "没收敛就没有 final_levels（绝不用最后一轮冒充）"
        );
        let failure = outcome.failure.expect("不收敛必须失败");
        assert_eq!(failure.code, E_LEVEL_SEARCH_NOT_CONVERGED);
        assert!(!failure.cancelled, "这是真失败，不是取消");
        for round in &outcome.run.rounds {
            let probe = &round.probes[0];
            assert!(
                failure
                    .message
                    .contains(&format!("{:.1} dBFS", probe.level_dbfs)),
                "{}",
                failure.message
            );
            assert!(
                failure
                    .message
                    .contains(&format!("{:.1} dB SPL", probe.spl_peak_db)),
                "{}",
                failure.message
            );
            assert!(
                failure.message.contains(&format!("round {}", round.round)),
                "{}",
                failure.message
            );
        }
        // 报告形状：每一轮都在 JSON 里（失败也能落盘成 evidence）。
        let json = outcome.run.to_json();
        assert_eq!(json["converged"], json!(false));
        assert_eq!(json["final_levels"], json!([]));
        assert_eq!(json["rounds"].as_array().map(Vec::len), Some(6));
    }

    // ⑤ 目标不可达（电平顶到上限仍差）-> E_LEVEL_SEARCH_IMPOSSIBLE，同样带每一轮数据
    #[test]
    fn a_channel_that_runs_out_of_drive_headroom_fails_as_impossible() {
        let config = search_config(80.0);
        let (outcome, _plans) = drive_closed_loop(&config, &[1], &headroom_chain);
        assert!(!outcome.run.converged);
        assert!(!outcome.run.rounds.is_empty());
        assert!(
            outcome.run.final_levels.is_empty(),
            "不可达就没有 final_levels"
        );
        let failure = outcome.failure.expect("不可达必须失败");
        assert_eq!(failure.code, E_LEVEL_SEARCH_IMPOSSIBLE);
        // 最后一轮的电平已经顶到允许的上限（不是"再多打几轮"能解决的）。
        let last_level = outcome.run.rounds.last().expect("至少一轮").probes[0].level_dbfs;
        assert!(
            (last_level - DEFAULT_MAX_LEVEL_DBFS).abs() < 1e-6,
            "最后一轮电平 {last_level} dBFS 应顶到上限 {DEFAULT_MAX_LEVEL_DBFS}",
        );
        assert!(
            failure.message.contains(&format!("{last_level:.1} dBFS")),
            "{}",
            failure.message
        );
    }
    // ⑥ 显式 levels 完全不跑闭环（决策层面 + 请求层面）
    #[test]
    fn explicit_levels_win_over_the_target_and_skip_the_search() {
        let inputs = MeasureLevelInputs {
            target_spl_db: Some(80.0),
            levels: Some(vec![MeasureChannelLevel {
                channel: 0,
                level_dbfs: -42.0,
            }]),
            ..MeasureLevelInputs::default()
        };
        assert!(!inputs.wants_closed_loop(), "给了显式电平就不搜索");
        assert_eq!(
            level_plan_decision(&inputs, Some(&[0])),
            LevelPlanDecision::Explicit(vec![(0, -42.0)]),
            "显式电平优先于目标声压：闭环一次都不跑"
        );
        assert_eq!(
            level_plan_decision(
                &MeasureLevelInputs {
                    target_spl_db: Some(80.0),
                    ..MeasureLevelInputs::default()
                },
                Some(&[0, 7])
            ),
            LevelPlanDecision::ClosedLoop {
                target_spl_db: 80.0,
                channels: vec![0, 7]
            }
        );
        assert_eq!(
            level_plan_decision(&MeasureLevelInputs::default(), Some(&[0])),
            LevelPlanDecision::Plain
        );
    }

    // ④ 正式测量用收敛后的电平 + worker 缺省的正式参数（5 s x 3 遍）
    #[test]
    fn the_formal_measurement_carries_the_converged_levels_and_the_worker_default_sweep() {
        let root = temp_project("formal-request");
        // 同时给了全局电平：逐通道电平在场时全局值必须**不传**（两个口径不许并存）。
        let inputs = MeasureJobInputs {
            level_dbfs: Some(-30.0),
            ..measure_inputs()
        };
        let backend = MeasureJobBackend::new(config(root.clone()), inputs);
        let measurement_dir = root
            .join(PROJECTS_DIR)
            .join("demo")
            .join(PROJECT_MEASUREMENT_DIR);
        let plan = MeasureLevelPlan {
            channel_levels: vec![(0, -37.0), (7, -57.0)],
            channel_bands: vec![(7, 20.0, 200.0)],
            sweep_seconds: None,
            repeats: None,
        };
        let request = backend.measure_request("demo", &measurement_dir, &plan);
        assert_eq!(request.channel_levels, vec![(0, -37.0), (7, -57.0)]);
        assert_eq!(request.channel_bands, vec![(7, 20.0, 200.0)]);
        assert_eq!(request.level_dbfs, None, "逐通道电平与全局电平不同时出现");
        assert_eq!(request.sweep_seconds, None, "正式测量不带探针的短扫频");
        assert_eq!(request.repeats, None, "正式测量不带探针的 1 遍");
        assert_eq!(request.measurement_dir, measurement_dir);
        let _ = fs::remove_dir_all(root);
    }

    // ④ + 探针读取：walk 一遍真实路径（假 worker 写 WAV，daemon 读回 SPL）
    #[test]
    fn a_probe_round_reads_the_measured_spl_from_the_capture_wav() {
        let root = temp_project("probe-round");
        let probe_root = root.join("artifacts").join(PROBE_SUBDIR);
        let tool = PeakFakeMeasure::new(130.0);
        let tool_dyn: std::sync::Arc<dyn MeasureTool> = tool.clone();
        let context = ProbeContext {
            tool: &tool_dyn,
            probe_root: &probe_root,
            project: "demo",
            sample_rate_hz: Some(48_000),
            playback_device: None,
            capture_device: Some("hw:CARD=U18dB,DEV=0"),
            capture_channels: None,
            capture_channel: None,
            calibration: None,
        };
        let plan = ProbeRoundPlan {
            round: 1,
            channel_levels: vec![(0, -50.0), (7, -57.5)],
            channel_bands: vec![(7, 20.0, 200.0)],
            seconds: 1.0,
            repeats: 1,
        };
        let result = probe_round(&context, &plan, DEFAULT_MIN_LEVEL_DBFS).expect("探针一轮");
        assert_eq!(result.probes.len(), 2, "{result:?}");
        for probe in &result.probes {
            let expected = probe.level_dbfs + 130.0;
            assert!(
                (probe.spl_peak_db - expected).abs() < 0.1,
                "{probe:?} 期望 {expected:.2} dB SPL"
            );
        }
        // 请求形状：短扫频 + 逐通道电平/带限，输出目录在探针子目录里（不是工程目录）。
        let calls = tool.calls();
        assert_eq!(calls.len(), 1, "一轮只跑一次 worker");
        let request = &calls[0];
        assert_eq!(request.channel_levels, vec![(0, -50.0), (7, -57.5)]);
        assert_eq!(request.channel_bands, vec![(7, 20.0, 200.0)]);
        assert_eq!(request.sweep_seconds, Some(1.0), "探针用短扫频");
        assert_eq!(request.repeats, Some(1), "探针只跑 1 遍");
        assert_eq!(request.level_dbfs, None, "逐通道电平不叠加全局电平");
        assert_eq!(request.measurement_dir, probe_root.join("round-1"));
        assert_eq!(
            request.capture_device.as_deref(),
            Some("hw:CARD=U18dB,DEV=0")
        );
        assert!(result.elapsed_seconds >= 0.0);
        let _ = fs::remove_dir_all(root);
    }

    // 安全：采集没声音时停住，绝不把电平往上推
    #[test]
    fn a_silent_probe_capture_stops_instead_of_raising_the_level() {
        let root = temp_project("probe-silent");
        let probe_root = root.join("artifacts").join(PROBE_SUBDIR);
        // 链路增益 -220 dB：采到的峰值远低于静音门（模拟麦克风/路由/静音断了）。
        let tool = PeakFakeMeasure::new(-220.0);
        let tool_dyn: std::sync::Arc<dyn MeasureTool> = tool.clone();
        let context = ProbeContext {
            tool: &tool_dyn,
            probe_root: &probe_root,
            project: "demo",
            sample_rate_hz: None,
            playback_device: None,
            capture_device: None,
            capture_channels: None,
            capture_channel: None,
            calibration: None,
        };
        let plan = ProbeRoundPlan {
            round: 1,
            channel_levels: vec![(3, -60.0)],
            channel_bands: Vec::new(),
            seconds: 1.0,
            repeats: 1,
        };
        let failure = probe_round(&context, &plan, DEFAULT_MIN_LEVEL_DBFS).expect_err("静音采集");
        assert_eq!(failure.code, E_LEVEL_SEARCH_IMPOSSIBLE);
        assert!(
            failure.message.contains("silence floor"),
            "{}",
            failure.message
        );
        assert_eq!(tool.calls().len(), 1, "读数失败就停，不再往上打一轮");
        let _ = fs::remove_dir_all(root);
    }

    // 报告形状：level_search 段的字段（含每轮每通道 SPL 与耗时）
    #[test]
    fn the_level_search_report_records_every_round_of_every_channel() {
        let config = search_config(80.0);
        let (outcome, _plans) = drive_closed_loop(&config, &[0], &linear_chain);
        let json = outcome.run.to_json();
        assert_eq!(json["target_spl_db"], json!(80.0));
        assert_eq!(json["tolerance_db"], json!(DEFAULT_TOLERANCE_DB));
        assert_eq!(json["start_level_dbfs"], json!(DEFAULT_MIN_LEVEL_DBFS));
        assert_eq!(json["max_step_db"], json!(LEVEL_SEARCH_MAX_STEP_DB));
        assert_eq!(json["max_rounds"], json!(LEVEL_SEARCH_MAX_ROUNDS));
        assert_eq!(json["probe"]["seconds"], json!(DEFAULT_PROBE_SECONDS));
        assert_eq!(json["probe"]["repeats"], json!(DEFAULT_PROBE_REPEATS));
        assert_eq!(json["converged"], json!(true));
        assert_eq!(
            json["final_levels"],
            json!([{ "channel": 0, "level_dbfs": -48.0 }])
        );
        let rounds = json["rounds"].as_array().expect("rounds");
        assert_eq!(rounds.len(), 2, "{json}");
        assert_eq!(rounds[0]["round"], json!(1));
        assert_eq!(rounds[0]["status"], json!("continue"));
        assert_eq!(
            rounds[0]["probes"],
            json!([{ "channel": 0, "level_dbfs": -60.0, "spl_peak_db": 68.0 }]),
            "{json}"
        );
        assert_eq!(
            rounds[0]["next_levels"],
            json!([{ "channel": 0, "level_dbfs": -48.0 }]),
            "{json}"
        );
        assert_eq!(rounds[0]["elapsed_seconds"], json!(5.2));
        assert_eq!(rounds[1]["status"], json!("converged"));
        assert_eq!(rounds[1]["next_levels"], json!([]));
    }

    // 时长安全：探针预算在碰设备之前就核（超就 validate 失败）
    #[test]
    fn probe_budget_is_checked_before_any_sound_is_played() {
        // 默认：8 通道 x 6 轮 x (6 + 1 s) = 336 s，装在 600 s 预算里。
        let default_total =
            probe_budget_seconds(8, LEVEL_SEARCH_MAX_ROUNDS, MeasureProbeSpec::default());
        assert!(default_total <= MAX_PROBE_TOTAL_SECONDS, "{default_total}");
        // 宽松请求（5 s x 8 遍 x 6 轮 x 22 通道）远超预算 -> validate 里直接失败。
        let heavy = MeasureProbeSpec {
            seconds: 5.0,
            repeats: 8,
        };
        let total = probe_budget_seconds(22, LEVEL_SEARCH_MAX_ROUNDS, heavy);
        assert!(total > MAX_PROBE_TOTAL_SECONDS, "{total}");
        let root = temp_project("probe-budget");
        let inputs = MeasureJobInputs {
            project: Some("demo".to_string()),
            channels: Some((0..22).collect()),
            level_dbfs: None,
            sample_rate_hz: None,
            ..MeasureJobInputs::default()
        };
        let level_inputs = MeasureLevelInputs {
            target_spl_db: Some(80.0),
            probe: Some(heavy),
            ..MeasureLevelInputs::default()
        };
        let backend =
            MeasureJobBackend::with_level_inputs(config(root.clone()), inputs, level_inputs);
        let failure = backend.validate_probe_budget().expect_err("超预算");
        assert_eq!(failure.code, E_MEASURE_INPUT);
        assert!(
            failure.message.contains("probe budget"),
            "{}",
            failure.message
        );
        let _ = fs::remove_dir_all(root);
    }

    /// 探针用的假 worker（T372b）：不碰设备、不出声；按「电平 + 链路增益 = SPL」造一份峰值已知的
    /// 采集 WAV + 合法回执，并记下 daemon 真的传了什么。
    struct PeakFakeMeasure {
        gain_db: f64,
        calls: std::sync::Mutex<Vec<MeasureRequest>>,
    }

    impl PeakFakeMeasure {
        fn new(gain_db: f64) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                gain_db,
                calls: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> Vec<MeasureRequest> {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl MeasureTool for PeakFakeMeasure {
        fn name(&self) -> &str {
            "peak-fake-measure"
        }

        fn measure(&self, request: &MeasureRequest) -> Result<(), MeasureError> {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request.clone());
            let capture_dir = request.measurement_dir.join(MEASUREMENT_CAPTURE_DIR);
            fs::create_dir_all(&capture_dir).map_err(|error| {
                MeasureError::tool(format!("cannot create {}: {error}", capture_dir.display()))
            })?;
            let sample_rate_hz = request.sample_rate_hz.unwrap_or(48_000);
            let capture_channels = 2u16;
            let frames = 4_096usize;
            let channels = request
                .channels
                .clone()
                .filter(|channels| !channels.is_empty())
                .unwrap_or_else(|| vec![0]);
            let mut captures = Vec::with_capacity(channels.len());
            for channel in channels {
                let level_dbfs = request
                    .channel_levels
                    .iter()
                    .find(|(planned, _)| *planned == channel)
                    .map(|(_, level)| *level)
                    .or(request.level_dbfs)
                    .unwrap_or(0.0);
                // daemon 读回的口径：SPL = peak_dbfs + SPL_OFFSET_DB + sens；这里反推峰值。
                let peak_dbfs = level_dbfs + self.gain_db
                    - khaen_calibration::measure::SPL_OFFSET_DB
                    - khaen_calibration::measure::UMIK_SENS_FACTOR_DB;
                let bytes = wav_with_peak_dbfs(peak_dbfs, capture_channels, sample_rate_hz, frames);
                let path = capture_dir.join(format!("ch{channel}.wav"));
                fs::write(&path, &bytes).map_err(|error| {
                    MeasureError::tool(format!("cannot write {}: {error}", path.display()))
                })?;
                captures.push(json!({
                    "channel": channel,
                    "path": path.display().to_string(),
                    "sha256": sha256_hex(&bytes),
                    "bytes": bytes.len(),
                    "sample_rate_hz": sample_rate_hz,
                    "channels": capture_channels,
                    "frames": frames,
                    "recorded_unix": 1_700_000_000u64 + u64::from(channel),
                    "level_dbfs": level_dbfs,
                }));
            }
            let receipt = json!({
                "schema": "khaen-measure-tool-receipt/v1",
                "tool": self.name(),
                "tool_version": "test",
                "recorded_unix": 1_700_000_000u64,
                "audible": request.audible,
                "project": request.project,
                "sample_rate_hz": sample_rate_hz,
                "captures": captures,
            });
            let bytes = serde_json::to_vec_pretty(&receipt)
                .map_err(|error| MeasureError::tool(format!("receipt: {error}")))?;
            fs::write(request.measurement_dir.join(TOOL_RECEIPT_FILE), bytes)
                .map_err(|error| MeasureError::tool(format!("receipt write: {error}")))?;
            Ok(())
        }
    }

    /// 造一份峰值已知的 24-bit PCM WAV（第一帧 = 目标峰值，其余静音；每个声道同一信号）。
    fn wav_with_peak_dbfs(
        peak_dbfs: f64,
        channels: u16,
        sample_rate_hz: u32,
        frames: usize,
    ) -> Vec<u8> {
        let amplitude = if peak_dbfs.is_finite() {
            10.0f64.powf(peak_dbfs / 20.0)
        } else {
            0.0
        };
        let full_scale = 8_388_607.0f64;
        let mut pcm = Vec::with_capacity(frames * usize::from(channels) * 3);
        for frame in 0..frames {
            let value = if frame == 0 {
                amplitude.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let sample = (value * full_scale).round() as i32;
            let bytes = sample.to_le_bytes();
            for _ in 0..channels {
                pcm.extend_from_slice(&bytes[0..3]);
            }
        }
        khaen_calibration::stage_backend::encode_wav_pcm24_interleaved(
            &pcm,
            channels,
            sample_rate_hz,
        )
    }

    /// T382：失败测试用的测量工具（只返回预置的 `MeasureError`，不碰设备、不出声）。
    struct FailingMeasure {
        error: MeasureError,
    }

    impl MeasureTool for FailingMeasure {
        fn name(&self) -> &str {
            "failing-measure"
        }

        fn measure(&self, _request: &MeasureRequest) -> Result<(), MeasureError> {
            Err(self.error.clone())
        }
    }

    /// T382 ③：工具失败 -> job stage 失败带 `exit_code`/`worker_output` 细节，message 只有人话。
    #[test]
    fn a_measure_tool_failure_carries_the_exit_code_and_the_output_tail() {
        let error = MeasureError::tool(
            "measurement worker \"khaen measure-worker\" exited with a failure status (exit status: 4; worker_pid=4242; worker_reaped=true; elapsed_ms=812)",
        )
        .with_detail("worker_started", true)
        .with_detail("exit_code", 4u32)
        .with_detail("worker_pid", 4242u32)
        .with_detail("worker_reaped", true)
        .with_detail("worker_output", "stdout:\npcm open failed: Device or resource busy\n");
        let failure = tool_failure("measurement tool failed", &error);
        assert_eq!(failure.code, E_MEASURE_TOOL);
        assert!(!failure.cancelled);
        assert!(
            failure.message.starts_with("measurement tool failed: "),
            "{}",
            failure.message
        );
        assert!(
            failure.message.contains("exit status: 4"),
            "{}",
            failure.message
        );
        // 人话 message 里不许塞 JSON（排障字段全部进 details）。
        assert!(
            !failure.message.contains("{\""),
            "message 不许带 JSON: {}",
            failure.message
        );
        let details = failure.details.as_ref().expect("details 必须存在");
        assert_eq!(details.get("exit_code"), Some(&FailureDetail::Integer(4)));
        assert_eq!(
            details.get("worker_pid"),
            Some(&FailureDetail::Integer(4242))
        );
        assert_eq!(
            details.get("worker_reaped"),
            Some(&FailureDetail::Bool(true))
        );
        assert_eq!(
            details.get("worker_started"),
            Some(&FailureDetail::Bool(true))
        );
        match details.get("worker_output") {
            Some(FailureDetail::Text(output)) => {
                assert!(output.contains("pcm open failed"), "{output}");
            }
            other => panic!("worker_output 必须是文本: {other:?}"),
        }
    }

    /// T382 ①：守卫失败（设备仍被占）经 job 失败路径带设备名与持有者 pid。
    #[test]
    fn a_busy_device_failure_carries_the_device_and_holder_to_the_job_error() {
        let error = MeasureError::new(
            E_MEASURE_DEVICE_BUSY,
            "the measurement device hw:CARD=UltraLitemk5,DEV=0 is still in use after 5.0 s (21 probe(s) every 250ms): card0/pcm0p/sub0 reports state=RUNNING, owner_pid=4711",
        )
        .with_detail("reason", "device_held")
        .with_detail("device", "hw:CARD=UltraLitemk5,DEV=0")
        .with_detail("holder_pid", 4711u32)
        .with_detail("pcm_node", "card0/pcm0p/sub0")
        .with_detail("state", "RUNNING");
        let failure = tool_failure("measurement tool failed", &error);
        assert_eq!(failure.code, E_MEASURE_DEVICE_BUSY);
        assert!(
            failure.message.contains("hw:CARD=UltraLitemk5,DEV=0"),
            "{}",
            failure.message
        );
        assert!(failure.message.contains("4711"), "{}", failure.message);
        let details = failure.details.as_ref().expect("details");
        assert_eq!(
            details.get("device"),
            Some(&FailureDetail::Text(
                "hw:CARD=UltraLitemk5,DEV=0".to_string()
            ))
        );
        assert_eq!(
            details.get("holder_pid"),
            Some(&FailureDetail::Integer(4711))
        );
        assert_eq!(
            details.get("reason"),
            Some(&FailureDetail::Text("device_held".to_string()))
        );
    }

    /// T382 ④：取消保留 `cancelled` 语义（job 终态 cancelled），但诊断细节照常带。
    #[test]
    fn a_cancelled_measurement_stays_a_cancellation_with_its_details() {
        let mut error = MeasureError::cancelled(
            "the measurement was cancelled while worker \"khaen measure-worker\" was running; the worker was killed and reaped (worker_pid=99)",
        );
        error
            .details
            .insert("worker_started".to_string(), Value::Bool(true));
        error.details.insert("worker_pid".to_string(), json!(99));
        error
            .details
            .insert("worker_reaped".to_string(), Value::Bool(true));
        let failure = tool_failure("measurement tool failed", &error);
        assert!(failure.cancelled, "取消不能冒充 failed");
        assert_eq!(failure.code, "CANCELLED");
        assert!(failure.message.contains("cancelled"), "{}", failure.message);
        assert_eq!(
            failure
                .details
                .as_ref()
                .and_then(|details| details.get("worker_reaped")),
            Some(&FailureDetail::Bool(true))
        );
    }

    /// T382：失败版 report.json 如实记 worker pid 与是否回收（不可回收 = `worker_reaped:false`）。
    #[test]
    fn the_failure_report_records_worker_reaped_and_the_pid() {
        let error = MeasureError::tool("measurement worker failed")
            .with_detail("worker_started", true)
            .with_detail("exit_code", Value::Null)
            .with_detail("worker_pid", 4242u32)
            .with_detail("worker_reaped", false)
            .with_detail("timed_out", true)
            .with_detail("worker_output", "stdout:\nstill holding the pcm\n");
        let report = tool_failure_report("job-0007", "demo", &error);
        assert_eq!(report["schema"], json!(FAILURE_REPORT_SCHEMA));
        assert_eq!(report["job_id"], json!("job-0007"));
        assert_eq!(report["project"], json!("demo"));
        assert_eq!(report["failed"], json!(true));
        assert_eq!(report["error"]["code"], json!(E_MEASURE_TOOL));
        assert_eq!(report["error"]["details"]["exit_code"], Value::Null);
        assert_eq!(report["error"]["details"]["worker_reaped"], json!(false));
        assert_eq!(report["worker"]["started"], json!(true));
        assert_eq!(report["worker"]["pid"], json!(4242));
        assert_eq!(
            report["worker"]["reaped"],
            json!(false),
            "回收失败必须如实写 false"
        );
        assert_eq!(report["worker"]["timed_out"], json!(true));
        assert!(report["worker"]["output_tail"]
            .as_str()
            .expect("output_tail")
            .contains("still holding the pcm"));
        assert_eq!(report["verdict"], Value::Null);
        assert_eq!(report["applied"], json!(false));
    }

    /// T382：探针轮（闭环）失败同样带 worker 细节（闭环路径不许丢诊断）。
    #[test]
    fn a_probe_round_failure_carries_the_worker_details() {
        let root = temp_project("probe-tool-failure");
        let probe_root = root.join("artifacts").join(PROBE_SUBDIR);
        let tool: Arc<dyn MeasureTool> = Arc::new(FailingMeasure {
            error: MeasureError::tool(
                "measurement worker exited with a failure status (exit status: 4; worker_pid=7; worker_reaped=true)",
            )
            .with_detail("exit_code", 4u32)
            .with_detail("worker_pid", 7u32)
            .with_detail("worker_output", "stdout:\npcm busy\n"),
        });
        let context = ProbeContext {
            tool: &tool,
            probe_root: &probe_root,
            project: "demo",
            sample_rate_hz: Some(48_000),
            playback_device: None,
            capture_device: None,
            capture_channels: None,
            capture_channel: None,
            calibration: None,
        };
        let plan = ProbeRoundPlan {
            round: 1,
            channel_levels: vec![(0, -60.0)],
            channel_bands: Vec::new(),
            seconds: 1.0,
            repeats: 1,
        };
        let failure =
            probe_round(&context, &plan, DEFAULT_MIN_LEVEL_DBFS).expect_err("worker 失败");
        assert_eq!(failure.code, E_MEASURE_TOOL);
        assert!(
            failure.message.contains("probe round 1"),
            "{}",
            failure.message
        );
        assert!(
            failure.message.contains("exit status: 4"),
            "{}",
            failure.message
        );
        let details = failure.details.as_ref().expect("探针失败也要 details");
        assert_eq!(details.get("exit_code"), Some(&FailureDetail::Integer(4)));
        let _ = fs::remove_dir_all(root);
    }

    // -----------------------------------------------------------------
    // 多测点位置元数据：输入校验 / 落盘 / 跨批次合并
    // -----------------------------------------------------------------

    #[test]
    fn measure_inputs_validate_position_metadata() {
        let mut inputs = MeasureJobInputs {
            position_id: Some("H03_s-W".to_string()),
            position_label: Some("  Main  ".to_string()),
            position_role: Some("design".to_string()),
            position_weight: Some(0.05),
            ..MeasureJobInputs::default()
        };
        validate_measure_inputs(&inputs).expect("valid design position");
        inputs.position_role = Some("validation".to_string());
        inputs.position_weight = Some(2.0);
        inputs.position_id = Some("a".repeat(64));
        inputs.position_label = Some("x".repeat(128));
        validate_measure_inputs(&inputs).expect("boundary values are valid");

        let cases: Vec<(&str, MeasureJobInputs, &str)> = vec![
            (
                "label without id",
                MeasureJobInputs {
                    position_label: Some("L".to_string()),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_label",
            ),
            (
                "role without id",
                MeasureJobInputs {
                    position_role: Some("design".to_string()),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_role",
            ),
            (
                "weight without id",
                MeasureJobInputs {
                    position_weight: Some(1.0),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_weight",
            ),
            (
                "empty id",
                MeasureJobInputs {
                    position_id: Some(String::new()),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_id",
            ),
            (
                "too long id",
                MeasureJobInputs {
                    position_id: Some("a".repeat(65)),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_id",
            ),
            (
                "bad character in id",
                MeasureJobInputs {
                    position_id: Some("H 03".to_string()),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_id",
            ),
            (
                "non-ascii id",
                MeasureJobInputs {
                    position_id: Some("位置".to_string()),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_id",
            ),
            (
                "blank label",
                MeasureJobInputs {
                    position_id: Some("H03".to_string()),
                    position_label: Some("   ".to_string()),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_label",
            ),
            (
                "too long label",
                MeasureJobInputs {
                    position_id: Some("H03".to_string()),
                    position_label: Some("x".repeat(129)),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_label",
            ),
            (
                "unknown role",
                MeasureJobInputs {
                    position_id: Some("H03".to_string()),
                    position_role: Some("Design".to_string()),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_role",
            ),
            (
                "nan weight",
                MeasureJobInputs {
                    position_id: Some("H03".to_string()),
                    position_weight: Some(f64::NAN),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_weight",
            ),
            (
                "infinite weight",
                MeasureJobInputs {
                    position_id: Some("H03".to_string()),
                    position_weight: Some(f64::INFINITY),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_weight",
            ),
            (
                "weight below minimum",
                MeasureJobInputs {
                    position_id: Some("H03".to_string()),
                    position_weight: Some(0.049),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_weight",
            ),
            (
                "weight above maximum",
                MeasureJobInputs {
                    position_id: Some("H03".to_string()),
                    position_weight: Some(2.001),
                    ..MeasureJobInputs::default()
                },
                "inputs.position_weight",
            ),
        ];
        for (name, inputs, field) in cases {
            let (reported, reason) = validate_measure_inputs(&inputs).expect_err(name);
            assert_eq!(reported, field, "{name}: {reason}");
            assert!(!reason.is_empty(), "{name}");
        }
    }

    #[test]
    fn capture_entries_persist_position_metadata_only_when_given() {
        let verified = [
            verified_capture(0, 0xa0, 1_234),
            verified_capture(1, 0xb0, 2_345),
        ];
        // 旧输入：没有 position 字段 -> 条目与旧版逐键逐值一致（不出现任何 position_* 键）。
        let legacy = captured_entries(
            &verified,
            &[],
            &MeasureJobInputs::default(),
            "captures/job-legacy",
        );
        assert_eq!(
            legacy[0],
            json!({
                "channel": 0,
                "artifact": "captures/job-legacy/capture/ch0.wav",
                "bytes": 1_234,
                "sha256": hex(0xa0),
                "sample_rate_hz": 48_000,
                "channels": 2,
                "frames": 4_096,
                "recorded_unix": 1_700_000_500u64,
            })
        );
        for entry in &legacy {
            let object = entry.as_object().expect("entry object");
            assert!(object.keys().all(|key| !key.starts_with("position_")));
            assert_eq!(object.len(), 8);
        }

        // 只给 position_id：只落 position_id，其余可选键不出现。
        let id_only = MeasureJobInputs {
            position_id: Some("H03".to_string()),
            ..MeasureJobInputs::default()
        };
        let entries = captured_entries(&verified, &[], &id_only, "captures/job-a");
        assert_eq!(entries[0]["position_id"], json!("H03"));
        assert_eq!(entries[1]["position_id"], json!("H03"));
        for entry in &entries {
            let object = entry.as_object().expect("entry object");
            assert!(!object.contains_key("position_label"));
            assert!(!object.contains_key("position_role"));
            assert!(!object.contains_key("position_weight"));
        }

        // 给全四个字段：只在该 job 的每个采集条目上加四个键。
        let full = MeasureJobInputs {
            position_id: Some("H03".to_string()),
            position_label: Some("Main".to_string()),
            position_role: Some("validation".to_string()),
            position_weight: Some(1.25),
            ..MeasureJobInputs::default()
        };
        let entries = captured_entries(&verified, &[], &full, "captures/job-b");
        for entry in &entries {
            assert_eq!(entry["position_id"], json!("H03"));
            assert_eq!(entry["position_label"], json!("Main"));
            assert_eq!(entry["position_role"], json!("validation"));
            assert_eq!(entry["position_weight"], json!(1.25));
        }

        // 没有 position_id 时，即便绕过校验给了其它 position_* 字段也一个都不写。
        let orphan = MeasureJobInputs {
            position_label: Some("Main".to_string()),
            position_role: Some("design".to_string()),
            position_weight: Some(1.0),
            ..MeasureJobInputs::default()
        };
        let entries = captured_entries(&verified, &[], &orphan, "captures/job-c");
        for entry in &entries {
            assert!(entry
                .as_object()
                .expect("entry object")
                .keys()
                .all(|key| !key.starts_with("position_")));
        }
    }

    #[test]
    fn merge_retains_positions_per_channel_and_replaces_same_position() {
        let root = temp_project("merge-multi-position");
        let measurement_dir = root.join("measurement");
        let mut design_a = position_capture(0, Some("A"), 0xa0, 111);
        design_a["position_label"] = json!("Old A");
        design_a["position_role"] = json!("design");
        design_a["position_weight"] = json!(0.75);
        let previous = previous_index_json(
            "job-old",
            "demo",
            vec![
                capture_entry(0, 0x90, 100),
                design_a,
                position_capture(0, Some("B"), 0xb0, 222),
                position_capture(1, Some("A"), 0xc0, 333),
                capture_entry(1, 0xd0, 444),
            ],
        );
        write_index(&measurement_dir, &previous);

        let position = MeasureJobInputs {
            position_id: Some("B".to_string()),
            position_label: Some("New B".to_string()),
            ..MeasureJobInputs::default()
        };
        let index = next_batch_with_position(
            &measurement_dir,
            "job-new",
            b"receipt-new",
            &[verified_capture(0, 0xbb, 555)],
            &position,
        );
        assert_eq!(index["merged"], json!(true), "{index}");
        assert_eq!(index["points"], json!(5), "{index}");
        let captures = index["captures"].as_array().expect("captures array");
        let identities: Vec<(u64, &str)> = captures
            .iter()
            .map(|entry| {
                (
                    entry["channel"].as_u64().expect("channel"),
                    entry["position_id"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            identities,
            vec![(0, ""), (0, "A"), (0, "B"), (1, ""), (1, "A")]
        );
        assert_eq!(captures[0]["sha256"], json!(hex(0x90)));
        assert_eq!(captures[1]["sha256"], json!(hex(0xa0)));
        assert_eq!(captures[1]["position_label"], json!("Old A"));
        assert_eq!(captures[1]["position_role"], json!("design"));
        assert_eq!(captures[1]["position_weight"], json!(0.75));
        assert_eq!(captures[2]["sha256"], json!(hex(0xbb)));
        assert_eq!(captures[2]["bytes"], json!(555));
        assert_eq!(captures[2]["position_label"], json!("New B"));
        assert_eq!(captures[3]["sha256"], json!(hex(0xd0)));
        assert_eq!(captures[4]["sha256"], json!(hex(0xc0)));

        // 直接合并：同一通道不同 position_id 全保留，且按 (channel, position_id) 稳定排序。
        let merged = merge_capture_entries(
            vec![
                position_capture(0, Some("Z"), 0x01, 10),
                position_capture(0, Some("B"), 0x02, 20),
            ],
            &[position_capture(0, Some("A"), 0x03, 30)],
        );
        let ordered: Vec<&str> = merged
            .iter()
            .map(|entry| entry["position_id"].as_str().expect("position id"))
            .collect();
        assert_eq!(ordered, vec!["A", "B", "Z"]);
        assert_eq!(merged[0]["sha256"], json!(hex(0x03)));
        assert_eq!(merged[1]["sha256"], json!(hex(0x02)));
        assert_eq!(merged[2]["sha256"], json!(hex(0x01)));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn merge_rejects_duplicate_identity_and_malformed_position_metadata() {
        let duplicate_legacy = previous_index_json(
            "job-old",
            "demo",
            vec![capture_entry(0, 0xa0, 100), capture_entry(0, 0xb0, 100)],
        );
        let error = parse_previous_index(&duplicate_legacy, "demo").expect_err("legacy duplicate");
        assert!(error.contains("channel 0 twice"), "{error}");

        let duplicate_same_position = previous_index_json(
            "job-old",
            "demo",
            vec![
                position_capture(0, Some("A"), 0xa0, 100),
                position_capture(0, Some("A"), 0xb0, 100),
            ],
        );
        let error =
            parse_previous_index(&duplicate_same_position, "demo").expect_err("same position");
        assert!(error.contains("channel 0"), "{error}");
        assert!(error.contains("position"), "{error}");

        let distinct_positions = previous_index_json(
            "job-old",
            "demo",
            vec![
                position_capture(0, Some("A"), 0xa0, 100),
                position_capture(0, Some("B"), 0xb0, 100),
            ],
        );
        let source = parse_previous_index(&distinct_positions, "demo").expect("two positions");
        assert_eq!(source.captures.len(), 2);

        let cases: Vec<(&str, Value)> = vec![
            (
                "position_label without id",
                json!({ "position_label": "L" }),
            ),
            (
                "position_role without id",
                json!({ "position_role": "design" }),
            ),
            (
                "position_weight without id",
                json!({ "position_weight": 1.0 }),
            ),
            ("null position_id", json!({ "position_id": null })),
            ("empty position_id", json!({ "position_id": "" })),
            ("unsafe position_id", json!({ "position_id": "bad/id" })),
            ("non-ascii position_id", json!({ "position_id": "位置" })),
            ("long position_id", json!({ "position_id": "a".repeat(65) })),
            (
                "blank label",
                json!({ "position_id": "A", "position_label": "   " }),
            ),
            (
                "long label",
                json!({ "position_id": "A", "position_label": "x".repeat(129) }),
            ),
            (
                "label wrong type",
                json!({ "position_id": "A", "position_label": 7 }),
            ),
            (
                "bad role",
                json!({ "position_id": "A", "position_role": "other" }),
            ),
            (
                "role wrong type",
                json!({ "position_id": "A", "position_role": true }),
            ),
            (
                "weight too small",
                json!({ "position_id": "A", "position_weight": 0.01 }),
            ),
            (
                "weight too large",
                json!({ "position_id": "A", "position_weight": 2.1 }),
            ),
            (
                "weight wrong type",
                json!({ "position_id": "A", "position_weight": "heavy" }),
            ),
        ];
        for (name, patch) in cases {
            let mut index =
                previous_index_json("job-old", "demo", vec![capture_entry(1, 0xa0, 1_234)]);
            let target = index["captures"][0]
                .as_object_mut()
                .expect("capture object");
            for (key, value) in patch.as_object().expect("patch object") {
                target.insert(key.clone(), value.clone());
            }
            let error = parse_previous_index(&index, "demo").expect_err(name);
            assert!(error.contains("captures[0]"), "{name}: {error}");
        }

        // 落盘流程：上一份索引带畸形位置元数据 -> 整份不合并（不半份采用），原因写进索引。
        let root = temp_project("merge-malformed-position");
        let measurement_dir = root.join("measurement");
        let mut broken = previous_index_json(
            "job-old",
            "demo",
            vec![position_capture(0, Some("A"), 0xa0, 100)],
        );
        broken["captures"][0]["position_label"] = json!("orphan label without id");
        broken["captures"][0]
            .as_object_mut()
            .expect("capture object")
            .remove("position_id");
        write_index(&measurement_dir, &broken);
        let index = next_batch_with_position(
            &measurement_dir,
            "job-new",
            b"receipt-new",
            &[verified_capture(1, 0xb0, 200)],
            &MeasureJobInputs::default(),
        );
        assert_eq!(index["merged"], json!(false), "{index}");
        assert_eq!(index["points"], json!(1), "{index}");
        let reason = index["merge_skipped_reason"].as_str().unwrap_or("");
        assert!(reason.contains("captures[0]"), "{index}");
        assert!(reason.contains("position_label"), "{index}");
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn measure_report_capture_entry_preserves_position_metadata_only_when_present() {
        let mut capture = json!({
            "channel": 0,
            "artifact": "captures/ch0.wav",
            "sha256": "old",
            "bytes": 10,
            "frames": 5,
            "sample_rate_hz": 48000,
            "channels": 1,
            "recorded_unix": 123,
        });
        let plain = measure_report_capture_entry(&capture, 10, "old");
        assert!(plain.get("position_id").is_none());
        assert!(plain.get("position_label").is_none());
        assert!(plain.get("position_role").is_none());
        assert!(plain.get("position_weight").is_none());
        assert_eq!(plain["channel"], json!(0));
        assert_eq!(plain["artifact"], json!("captures/ch0.wav"));

        capture["position_id"] = json!("seat-left");
        capture["position_label"] = json!("Left seat");
        capture["position_role"] = json!("validation");
        capture["position_weight"] = json!(0.5);
        let positioned = measure_report_capture_entry(&capture, 12, "new-sha");
        assert_eq!(positioned["position_id"], json!("seat-left"));
        assert_eq!(positioned["position_label"], json!("Left seat"));
        assert_eq!(positioned["position_role"], json!("validation"));
        assert_eq!(positioned["position_weight"], json!(0.5));
        assert_eq!(positioned["bytes"], json!(12));
        assert_eq!(positioned["sha256"], json!("new-sha"));
        assert_eq!(positioned["artifact"], json!("captures/ch0.wav"));
    }
}
