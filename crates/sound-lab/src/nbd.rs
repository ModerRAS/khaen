//! nbd.rs —— 噪声突发衰减法（NBD）：「多路独立内容同时播放」的真机验证。
//!
//! # 为什么要有这个文件（2026-12-14）
//!
//! 已有 「lab bench --render」 的 22 声道播放文件是**一整段对数扫频**，而它的预测口径
//! 「row_of」 对**所有内容列求和**（row_j = Σ_i filters[j][i]），等价于「五路内容完全
//! 相同」。真机只证明了「五只喇叭同时响、互相抵消」是正常的，**没有**证明「5 路各自
//! 独立的内容同时播放时支援仍然成立」—— 而真实环绕场景正是后者。
//!
//! 用扫频做多路独立内容时，麦克风收到的是 5 个可分离的回波（需要反卷积 + 分离各源），
//! 而真实内容下 5 路是混在一起、无法分离的。本文件用**噪声突发衰减法（NBD）**：
//! 5 路互不相关的带限噪声同时播放 5 s，然后**一起停**，从停止点起算室里余振的 Schroeder
//! 衰减曲线。它天然支持「多路独立内容 + 同时播放」，且**不需要**分离各源：
//!
//! * 稳态时 5 路互不相关 ⇒ 麦克风功率 = 各路功率之和（互不干涉）；
//! * 停声后只剩房间模态余振 ⇒ EDC20/EDC50/EDT 可以直接判「支援有没有把低频按住」；
//! * 与「不支援」对照文件逐列比，得到「比不做强多少」这个唯一正确的基线。
//!
//! # 两个子命令
//!
//!   khaen-sound lab nbd --scheme <id|baseline-nosupport|系数目录> --seed <N> [...]
//!       造两个 22 声道 WAV：<scheme> 与 baseline-nosupport（F=I，完全不做滤波），
//!       并写出 runsheet.json（预测值 + 明天的命令）。只算与落盘，不出声。
//!       同一个 --out 里换 scheme 再跑**不再整文件覆盖**：v2 按步骤 id 合并
//!       （见 [RUNSHEET_SCHEMA]），旧格式先备份成 runsheet.json.bak-<时间戳>。
//!
//!   khaen-sound lab nbd-compare [--runsheet <json>] [--dir <录音目录>]
//!       读 runsheet + 同名录音，出「预测 / 实测 / 差」三列；缺录音标 NOT_RUN。
//!       合并过的 runsheet 会逐个 scheme 给 Δ(该 scheme − 基线)；缺基线标 NOT_RUN。
//!
//! # 边界（硬约束）
//!
//! * 本模块**不打开任何音频设备**（无 aplay / arecord / ALSA），不播放、不录音；
//! * 出声必须先过 「khaen-sound」 的 gate（时段 / 连续时长 / 日配额 / **预测声压**）；
//! * 声压自检与 声压上限口径 同一口径：peak_dbfs + gain_db + CHAIN_GAIN_DB(131.9)，
//!   超过 80 dB SPL 直接**拒绝出文件**、退出码 [EXIT_SPL_CEILING]（6）。
//!   CHAIN_GAIN_DB / SPL_CEILING_DB 在本 crate 里是**镜像常量**：依赖方向是
//!   khaen-sound → khaen-sound-lab，反向引用会成环（与 sound-tool 镜像 khaen-cli 的
//!   做法相同）。数值与 crates/sound-tool/src/cli.rs 的 CHAIN_GAIN_DB 必须一致。
//!
//! # 分析口径（与报告同一份文字）
//!
//! 1. 录音整段按 45–230 Hz 带限（decay::band_limit_pub，与 「khaen-sound decay」 同一实现）；
//! 2. 突发起点用**累积能量线性拟合**求（带限后的总能量在稳态段是线性的，外推到 0 即起点），
//!    比包络阈值稳得多 —— 带限噪声的包络在 20 ms 窗里起伏 ±5 dB，阈值法会把起点判到平台中段；
//! 3. 突发终点 = 起点 + burst_s（段结构由本工具造，长度已知；不用包络判终点，
//!    否则衰减尾会把终点拖后几十~几百 ms）；
//! 4. EDC20 / EDC50 = Schroeder 反向积分在终点后 20 / 50 ms 的值（dB，相对终点），
//!    直接调 metrics::edc_at（与 metrics::evaluate 的 EDC **同一函数**）；
//! 5. EDT = 衰减曲线 −5 dB → −25 dB 的斜率外推到 60 dB（与 「khaen-sound decay」 的 EDT
//!    同一公式；**不是** bench 里 edt_ms 的「能量 −10 dB 点」）；
//! 6. 预测列 = 把同一批驱动信号过 plant 卷积仿真出「麦克风会听到什么」，再用**同一套**分析。
//!    所以「预测 / 实测」的差只反映 plant 准不准，不反映口径差。

use std::collections::HashMap;
use std::f64::consts::PI;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

use khaen_mimo_joint::{solve_joint_with, Allocation};

use crate::bench::{self, BenchPlan};
use crate::cfg::{LabParams, LANE_PHYS, N_CHANNELS};
use crate::cli::{load_allsum_plants, DEFAULT_LEVEL_DBFS};
use crate::decay;
use crate::dsp::{next_pow2, Cx, Fft};
use crate::io;
use crate::metrics::edc_at;
use crate::report;

// ---------------------------------------------------------------- 常量

/// 内容与分析带（Hz）：与设计带（cfg::LabParams 的 45–230）同一口径，
/// 这样「被支援的频段」与「被测量的频段」是同一段，不留缝。
pub const CONTENT_BAND: (f64, f64) = (45.0, 230.0);

/// 5 路内容（= 矩阵的 5 列）。本工具固定 5 路。
pub const CONTENT_CHANNELS: usize = 5;

/// 默认突发时长（秒）：远大于房间 RT（0.3–1 s），稳态成立；5 s 远小于单次连续出声上限 600 s。
pub const DEFAULT_BURST_S: f64 = 5.0;
/// 默认衰减尾（秒）：3 s 足够看完 −25 dB；也留给「停声后余振」完整落地。
pub const DEFAULT_SILENCE_S: f64 = 3.0;
/// 默认前导静音（秒）：给设备打开、起播与录音对齐留余量，同时不影响起点检测。
pub const DEFAULT_LEAD_S: f64 = 0.5;

/// 衰减尾的下限（秒）：EDC50 + EDT(−5..−25 dB) 要看完整，短于此没有意义。
pub const MIN_SILENCE_S: f64 = 0.5;

/// 默认播放增益（dB）。为什么是 **−40**（2026-12-14 现场口径；不是 −30，更不是 −66）：
///
/// * 声压闸门：peak + gain + 131.9 ≤ 80，默认峰值 −24.5 dBFS ⇒ 允许的 gain ≥ −27.4 dB；
/// * 信噪比闸门（信噪比闸门，[MIN_STIMULUS_SNR_DB]）：预测声压 − 录音底噪 ≥ 12 dB。
///   2026-12-14 那次用 gain −66 把 −24.5 dBFS 播成 −90.5 dBFS：预测 41.4 dB SPL 还不如
///   前导底噪 41.7 dB SPL，麦克风录到**全是噪声**，而 bench-compare 照样算出 EDC50 ≈ −1.8 dB
///   且**全程无报错**——这是「没出声却像测成了」的一类假成功，必须硬闸门拦掉；
/// * −40 dB 在两条判据下都有余量：预测 67.4 dB SPL（≤ 80），
///   比默认底噪 41.7 dB SPL 高 25.7 dB（≥ 12）。
pub const DEFAULT_GAIN_DB: f64 = -40.0;

/// 数字峰值不得高于 −24 dBFS：「khaen-sound play」 的 MAX_PEAK_DBFS 就是 −24，
/// 高于它的文件连播都播不了（会被闸门拒绝），所以在**造文件**这一步就拒绝。
pub const MAX_LEVEL_DBFS: f64 = -24.0;

/// 24 bit WAV 的顶端余量：峰值超过它就整体回退（与 bench 的 RENDER_PEAK_CAP 同一个数）。
pub const PEAK_CAP: f64 = bench::RENDER_PEAK_CAP;

/// 声压上限（dB SPL，麦克风峰值口径）——声压上限口径 用户硬口径：**最大 80 dB**。
pub const SPL_CEILING_DB: f64 = 80.0;
/// 声压闸门的浮点容差：只吸收表示误差，让「恰好 80.0」稳定放行（80.01 照样拒）。
pub const SPL_EPS_DB: f64 = 1e-9;

/// 链路常数（镜像 声压上限口径 的 crates/sound-tool/src/cli.rs 里的 CHAIN_GAIN_DB）：
/// 数字峰值 dBFS + 本常数 = 麦克风峰值 dB SPL。
///
/// **本 crate 不能 use khaen_sound**：依赖方向是 khaen-sound → khaen-sound-lab，
/// 反向引用成环。数值必须与那边一个字节一致；改一处就要同步另一处（sound-tool 对
/// khaen-cli 也是同样的镜像做法）。
pub const CHAIN_GAIN_DB: f64 = 131.9;

/// 本轮实测链路（lead 提供，2026-12-14）：麦克风 SPL ≈ 数字 dBFS + 112.2。
/// 比 [CHAIN_GAIN_DB] 低 19.7 dB —— 也就是说**闸门按 131.9 判是保守的**：
/// 闸门放行的最响电平，实际声压比预测低约 19.7 dB。本常量只用于「打印预计实际声压」，
/// **不参与**闸门判定，也不改 CHAIN_GAIN_DB（那是标定，不是本轮状态）。
pub const MEASURED_CHAIN_SPL_OFFSET: f64 = 112.2;
/// 「khaen-sound decay」 / decay::analyse 里 band_spl_db 的同一个偏置。
pub const BAND_SPL_BIAS_DB: f64 = 0.011;

/// 声压上限拒绝的退出码：**6**（镜像 声压上限口径 的 EXIT_SPL_CEILING；不新造退出码）。
pub const EXIT_SPL_CEILING: i32 = 6;

/// 「nbd-compare」：一条都没测到。与 「lab bench-compare」 的既有惯例一致（0/6/7），
/// 注意生成侧的 6 是「声压上限」——同一退出码在两个子命令里含义不同，usage 里写明。
pub const EXIT_NONE_MEASURED: i32 = 6;
/// 「nbd-compare」：只测到一部分（缺录音或被拒）。
pub const EXIT_PARTIAL: i32 = 7;

/// 信噪比不足拒绝生成（信噪比闸门 判据，见 [MIN_STIMULUS_SNR_DB]）。**8** 是 lab 家族里下一个空闲码：
/// 6 已经被「声压超上限」占了，两个拒绝的处置方向相反（一个要降增益、一个要提增益），
/// 合成一个码脚本就分不清「太响」和「太轻」。
pub const EXIT_SNR_LOW: i32 = 8;

/// 信噪比判据（dB）：**预测**声压相对录音底噪至少要高这么多（与
/// crates/sound-tool/src/cli.rs 的 MIN_STIMULUS_SNR_DB、信噪比闸门 判据逐字一致）。
///
/// 为什么是「预测」而不是「实测」：预测声压与底噪在**播放前 / 录音后立刻**都可知，
/// 而「实测比预测低 15 dB」只能事后发现，且对「预测本身就贴着底噪」反方向失效
/// （实测=底噪 ⇒ 实测反而更高 ⇒ 旧判据放过）。所以 nbd 在**写文件之前**就拦。
pub const MIN_STIMULUS_SNR_DB: f64 = 12.0;

/// 默认录音底噪（dBFS，UMIK 前导静音段的 RMS）。
///
/// 2026-12-14 实测：前导底噪 −70.48 dBFS ≈ 41.7 dB SPL（信噪比闸门 注释里的同一组数），
/// 另一处记到 −69.57 dBFS ≈ 42.6 dB SPL。取 −70.5 dBFS 作默认值；
/// 现场变了就显式给 [NbdParams] 的 --noise-floor-dbfs，别靠默认值猜。
pub const DEFAULT_NOISE_FLOOR_DBFS: f64 = -70.5;

/// 突发起点检测的包络窗（秒）。为什么是 100 ms：45–230 Hz 带限噪声在 20 ms 窗里 RMS
/// 起伏 ±5 dB，阈值法会把起点判到平台中段；100 ms 窗起伏 ≈ ±2.3 dB，平台稳定。
pub const ENV_WINDOW_S: f64 = 0.1;
/// 起点拟合窗离平台两端的余量（秒）：避开上升沿与衰减沿。
pub const FIT_MARGIN_S: f64 = 0.3;
/// 起点拟合的取样步长（秒）：1 ms 足够，且 cum[] 只需要读少量点。
pub const FIT_STEP_S: f64 = 0.001;
/// 平台下沿判据：包络峰值 −12 dB（平台内不会掉到这里，静音底噪远低于它）。
pub const PLATEAU_REL_DB: f64 = -12.0;

/// 内容两端的淡入淡出（ms）：避免突发起止的宽带爆音（它会把带限之后的分析污染成
/// 一片宽带能量，起点检测和 EDC 都会被带偏）。
///
/// 为什么只 3 ms（不是 20 ms）：EDC20/EDC50 的 0 点就在**停声边沿**上，20 ms 的余弦
/// 收尾等于把「停声」这件事本身抹平 20 ms（RT 0.4 s 时 EDC20 就偏 1.5 dB），
/// 任何对齐算法都救不回来。3 ms 与 45–230 Hz 的带宽（185 Hz ⇒ 2.7 ms 时间分辨率）
/// 同一量级，既没有可听的爆音，也不抹平边沿。
pub const FADE_MS: f64 = 3.0;
/// 内容带限在频域的边缘余弦过渡宽度（Hz）。
pub const MASK_RAMP_HZ: f64 = 8.0;
/// 分析时 EDC 的取样时刻（ms）。
pub const EDC_MS: [f64; 2] = [20.0, 50.0];
/// EDT 的斜率窗口（dB）：−5 → −25，外推到 60 dB（与 decay::analyse 同一公式）。
pub const EDT_SLOPE_DB: (f64, f64) = (5.0, 25.0);
/// 衰减到多少 dB 算「掉下去」的默认目标（与 「khaen-sound decay --target-db」 同义）。
pub const DEFAULT_TARGET_DB: f64 = 30.0;

// ---------------------------------------------------------------- 参数

/// 滤波器来源。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemeSrc {
    /// bench 固定方案表里的 id（读 plant 现算；与 「lab bench」 同一份 make_cfg + 预算）。
    BenchPlan,
    /// 不支援基线：F = I（五路内容直接送五只，完全不做滤波）。
    Baseline,
    /// 直接给系数目录（「lab design」 产物的 coeff/：c_<source>_<speaker>.f64）。
    CoeffDir(PathBuf),
}

/// 「lab nbd」 的全部参数（已校验）。纯数据，便于单测。
#[derive(Clone, Debug)]
pub struct NbdParams {
    /// 方案标签（进文件名 / runsheet）：bench id、baseline-nosupport、或系数目录名。
    pub scheme: String,
    /// 滤波器从哪来。
    pub src: SchemeSrc,
    /// plant 目录（裸 plant_<j>.f64 或 <dir>/plants/plant_<j>.f64 都认）。
    pub plants_dir: PathBuf,
    /// 产物目录。
    pub out_dir: PathBuf,
    /// 前导静音（秒）。
    pub lead_s: f64,
    /// 突发时长（秒）。
    pub burst_s: f64,
    /// 衰减尾（秒）。
    pub silence_s: f64,
    /// 播放增益（dB，≤ 0）：明天 「khaen-sound measure --gain-db」 要填的同一个值。
    pub gain_db: f64,
    /// 文件峰值（dBFS，≤ −24）。
    pub level_dbfs: f64,
    /// 录音底噪（dBFS，UMIK 前导静音段的 RMS）：信噪比闸门的输入。
    pub noise_floor_dbfs: f64,
    /// 内容随机种子（必填；每个内容通道再各自派生）。
    pub seed: u64,
    /// 内容路数（固定 5，参数存在只为显式拒绝其它值）。
    pub content_channels: usize,
}

impl NbdParams {
    pub fn lead_samples(&self, fs: f64) -> usize {
        (self.lead_s * fs).round().max(0.0) as usize
    }
    pub fn burst_samples(&self, fs: f64) -> usize {
        (self.burst_s * fs).round().max(1.0) as usize
    }
    pub fn silence_samples(&self, fs: f64) -> usize {
        (self.silence_s * fs).round().max(0.0) as usize
    }
    /// 单个 WAV 的总采样数 = 前导 + 突发 + 衰减尾。
    pub fn n_total(&self, fs: f64) -> usize {
        self.lead_samples(fs) + self.burst_samples(fs) + self.silence_samples(fs)
    }
    /// 突发起点在文件里的时间（秒）。
    pub fn burst_start_s(&self) -> f64 {
        self.lead_s
    }
    /// 突发终点在文件里的时间（秒）。
    pub fn burst_end_s(&self) -> f64 {
        self.lead_s + self.burst_s
    }
    /// 整个文件时长（秒）。
    pub fn total_s(&self) -> f64 {
        self.lead_s + self.burst_s + self.silence_s
    }

    /// 参数校验：**全部是用法错误**（上层 cli::run 映射成退出码 2）。
    pub fn validate(&self, fs: f64) -> Result<()> {
        if !(self.burst_s.is_finite() && self.burst_s > 0.0) {
            bail!("--burst-s 必须 > 0 秒（收到 {}）", self.burst_s);
        }
        if self.burst_s > 60.0 {
            bail!(
                "--burst-s {} s 太长：突发段只需远大于房间 RT（0.3–1 s），默认 5 s；别把一次测量拖成几分钟",
                self.burst_s
            );
        }
        if !(self.silence_s.is_finite() && self.silence_s >= MIN_SILENCE_S) {
            bail!(
                "--silence-s 至少 {:.1} s（EDC50 与 EDT 要看完衰减尾；收到 {}）",
                MIN_SILENCE_S,
                self.silence_s
            );
        }
        if !(self.lead_s.is_finite() && self.lead_s >= 0.0) {
            bail!("--lead-s 必须 >= 0 秒（收到 {}）", self.lead_s);
        }
        if self.lead_s > 5.0 {
            bail!(
                "--lead-s {} s 太长（前导只是设备起播余量，默认 0.5 s）",
                self.lead_s
            );
        }
        if self.content_channels != CONTENT_CHANNELS {
            bail!(
                "--content-channels 只能 {CONTENT_CHANNELS}（5×5 矩阵有 5 列；收到 {}）：少一路就不叫「多路独立内容同时播放」了",
                self.content_channels
            );
        }
        if !self.gain_db.is_finite() || self.gain_db > 0.0 {
            bail!(
                "--gain-db 必须 ≤ 0 dB（链路只允许衰减；收到 {}）",
                self.gain_db
            );
        }
        if self.gain_db < -120.0 {
            bail!("--gain-db {} 太低（< -120 dB 等于不出声）", self.gain_db);
        }
        if !self.level_dbfs.is_finite() || self.level_dbfs > MAX_LEVEL_DBFS {
            bail!(
                "--level-dbfs 不能高于 {:.0} dBFS：「khaen-sound play」 的峰值闸门就是它，高于这个值的文件连播都播不了（收到 {}）",
                MAX_LEVEL_DBFS,
                self.level_dbfs
            );
        }
        if self.total_s() > 600.0 {
            bail!("整文件 {:.2} s 超过单次连续出声上限 600 s", self.total_s());
        }
        if !(self.noise_floor_dbfs.is_finite() && (-160.0..=0.0).contains(&self.noise_floor_dbfs)) {
            bail!(
                "--noise-floor-dbfs 必须在 -160..=0 dBFS 之间（UMIK 前导静音段的 RMS；收到 {}）",
                self.noise_floor_dbfs
            );
        }
        let burst_n = self.burst_samples(fs);
        if burst_n < 1000 {
            bail!("--burst-s 太短（{burst_n} 采样）：起点检测与 EDC 都需要平台段");
        }
        Ok(())
    }
}

/// 严格取字符串选项：**没出现** ⇒ None；出现但**缺值** ⇒ Err（不静默退默认值）。
fn strict_str(args: &[String], name: &str) -> Result<Option<String>> {
    let Some(i) = args.iter().position(|a| a == name) else {
        return Ok(None);
    };
    let Some(raw) = args.get(i + 1) else {
        bail!("{name} 缺值：后面需要一个参数");
    };
    if raw.starts_with("--") {
        bail!("{name} 缺值：紧跟的 {raw:?} 像是另一个参数");
    }
    Ok(Some(raw.clone()))
}

/// 严格取 f64：没出现 ⇒ None；缺值 / 不是有限数 ⇒ Err。
fn strict_f64(args: &[String], name: &str) -> Result<Option<f64>> {
    let Some(raw) = strict_str(args, name)? else {
        return Ok(None);
    };
    match raw.trim().parse::<f64>() {
        Ok(v) if v.is_finite() => Ok(Some(v)),
        _ => bail!("{name} {raw:?} 不是有限数值（不允许 NaN/inf）"),
    }
}

/// 严格取 u64 种子：没出现 ⇒ None；缺值 / 不是整数 ⇒ Err。
fn strict_u64(args: &[String], name: &str) -> Result<Option<u64>> {
    let Some(raw) = strict_str(args, name)? else {
        return Ok(None);
    };
    match raw.trim().parse::<u64>() {
        Ok(v) => Ok(Some(v)),
        _ => bail!("{name} {raw:?} 不是非负整数"),
    }
}

/// 方案 id 大小写不敏感地查 bench 方案表。
fn find_plan(scheme: &str) -> Option<&'static BenchPlan> {
    bench::BENCH_PLANS
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(scheme.trim()))
}

/// --scheme 的三种取值：bench 方案 id / baseline-nosupport / 系数目录。
fn resolve_scheme_src(scheme: &str) -> Result<SchemeSrc> {
    if find_plan(scheme).is_some() {
        return Ok(SchemeSrc::BenchPlan);
    }
    if scheme.trim().eq_ignore_ascii_case(bench::BASELINE_ID) {
        return Ok(SchemeSrc::Baseline);
    }
    let dir = io::resolve(scheme);
    if dir.is_dir() {
        return Ok(SchemeSrc::CoeffDir(dir));
    }
    bail!(
        "未知 --scheme {scheme:?}：可选 {} | {} | <lab design 的系数目录>",
        bench::BENCH_PLANS
            .iter()
            .map(|p| p.id)
            .collect::<Vec<_>>()
            .join(" | "),
        bench::BASELINE_ID
    )
}

/// 系数目录 → 方案标签（…/v1-joint/coeff 取 v1-joint，其余取目录名）。
fn coeff_label(dir: &Path) -> String {
    let name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("coeff")
        .to_string();
    if name.eq_ignore_ascii_case("coeff") {
        if let Some(up) = dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
        {
            return up.to_string();
        }
    }
    name
}

/// 标签 → 文件名安全串（只留字母数字、连字符、下划线、点，其余换下划线）。
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// 解析 「lab nbd」 的参数（不含 --help）。
pub fn parse_params(data_dir: &Path, rest: &[String]) -> Result<NbdParams> {
    let Some(scheme_raw) = strict_str(rest, "--scheme")? else {
        bail!(
            "缺 --scheme <bench 方案 id | {} | 系数目录>（例如 --scheme joint-pl-100）",
            bench::BASELINE_ID
        );
    };
    let src = resolve_scheme_src(&scheme_raw)?;
    let scheme = match &src {
        SchemeSrc::BenchPlan => find_plan(&scheme_raw)
            .map(|p| p.id.to_string())
            .unwrap_or(scheme_raw),
        SchemeSrc::Baseline => bench::BASELINE_ID.to_string(),
        SchemeSrc::CoeffDir(d) => coeff_label(d),
    };
    let plants_dir = match strict_str(rest, "--plants")? {
        Some(v) if !v.is_empty() => io::resolve(&v),
        _ => io::resolve(bench::DEFAULT_PLANTS_DIR),
    };
    let out_dir = match strict_str(rest, "--out")? {
        Some(v) if !v.is_empty() => io::resolve(&v),
        _ => data_dir.join("nbd"),
    };
    let Some(seed) = strict_u64(rest, "--seed")? else {
        bail!("缺 --seed <N>：多路内容必须可复现，同一个 seed 造出同一个 WAV");
    };
    let p = NbdParams {
        scheme,
        src,
        plants_dir,
        out_dir,
        lead_s: strict_f64(rest, "--lead-s")?.unwrap_or(DEFAULT_LEAD_S),
        burst_s: strict_f64(rest, "--burst-s")?.unwrap_or(DEFAULT_BURST_S),
        silence_s: strict_f64(rest, "--silence-s")?.unwrap_or(DEFAULT_SILENCE_S),
        gain_db: strict_f64(rest, "--gain-db")?.unwrap_or(DEFAULT_GAIN_DB),
        level_dbfs: strict_f64(rest, "--level-dbfs")?.unwrap_or(DEFAULT_LEVEL_DBFS),
        noise_floor_dbfs: strict_f64(rest, "--noise-floor-dbfs")?
            .unwrap_or(DEFAULT_NOISE_FLOOR_DBFS),
        seed,
        content_channels: match strict_u64(rest, "--content-channels")? {
            Some(v) => v as usize,
            None => CONTENT_CHANNELS,
        },
    };
    p.validate(LabParams::default().fs)?;
    Ok(p)
}

// ---------------------------------------------------------------- 内容（5 路互不相关的带限噪声）

/// splitmix64：小、确定、无依赖；同 seed 逐位可复现（测试与真机都靠它）。
struct Rng {
    s: u64,
}

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng {
            s: seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }
    fn next_u64(&mut self) -> u64 {
        self.s = self.s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn next_signed(&mut self) -> f64 {
        2.0 * self.next_f64() - 1.0
    }
}

/// 第 i 路内容的种子：从主 seed 派生，互不相同（保证 5 路噪声互相独立）。
fn content_seed(seed: u64, i: usize) -> u64 {
    let mut r = Rng::new(seed.wrapping_add((i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)));
    r.next_u64()
}

/// 频域掩码（45–230 Hz，边缘 MASK_RAMP_HZ 余弦过渡）。
fn band_mask(f: f64, band: (f64, f64)) -> f64 {
    let ramp = MASK_RAMP_HZ;
    if f <= band.0 || f >= band.1 {
        return 0.0;
    }
    if f < band.0 + ramp {
        return 0.5 - 0.5 * (PI * (f - band.0) / ramp).cos();
    }
    if f > band.1 - ramp {
        return 0.5 + 0.5 * (PI * (f - (band.1 - ramp)) / ramp).cos();
    }
    1.0
}

/// 白噪声 → 频域掩码 → 带限噪声（长度 n）。掩码对 k 与 n−k 一致，保证逆变换是实信号。
fn band_limited_noise(n: usize, seed: u64, band: (f64, f64), fs: f64) -> Vec<f64> {
    let nfft = next_pow2(n.max(4));
    let fft = Fft::new(nfft);
    let mut rng = Rng::new(seed);
    let mut buf: Vec<Cx> = (0..nfft).map(|_| Cx::new(rng.next_signed(), 0.0)).collect();
    fft.forward(&mut buf);
    let df = fs / nfft as f64;
    for (k, v) in buf.iter_mut().enumerate() {
        let kk = if k <= nfft / 2 { k } else { nfft - k };
        let g = band_mask(kk as f64 * df, band);
        *v = Cx::new(v.re * g, v.im * g);
    }
    fft.inverse(&mut buf);
    buf.iter().take(n).map(|v| v.re).collect()
}

/// 两端余弦淡入淡出（原地）。
fn apply_fade(x: &mut [f64], fade_n: usize) {
    let f = fade_n.min(x.len() / 2);
    if f == 0 {
        return;
    }
    let n = x.len();
    for i in 0..f {
        let w = 0.5 - 0.5 * (PI * i as f64 / f as f64).cos();
        x[i] *= w;
        x[n - 1 - i] *= w;
    }
}

/// 造 5 路内容：各自在 [lead, lead+burst) 内的带限噪声（RMS 归一到 1），其余全零。
fn make_contents(p: &NbdParams, fs: f64) -> Vec<Vec<f64>> {
    let n_total = p.n_total(fs);
    let lead = p.lead_samples(fs);
    let burst_n = p.burst_samples(fs);
    let fade_n = ((FADE_MS * 1e-3 * fs).round() as usize).max(1);
    (0..CONTENT_CHANNELS)
        .map(|i| {
            let mut sig = band_limited_noise(burst_n, content_seed(p.seed, i), CONTENT_BAND, fs);
            apply_fade(&mut sig, fade_n);
            // RMS 归一到 1（取中段 60%，避开两端淡入淡出）：5 路等电平，矩阵增益才有意义。
            let a = burst_n / 5;
            let b = (burst_n * 4 / 5).max(a + 1);
            let mid = &sig[a..b];
            let rms = (mid.iter().map(|v| v * v).sum::<f64>() / mid.len().max(1) as f64).sqrt();
            let g = if rms > 0.0 { 1.0 / rms } else { 1.0 };
            let mut out = vec![0.0f64; n_total];
            for (k, v) in sig.iter().enumerate() {
                out[lead + k] = v * g;
            }
            out
        })
        .collect()
}

// ---------------------------------------------------------------- 滤波器矩阵

/// 5×5 滤波器矩阵的来源。
#[derive(Clone, Debug)]
pub enum Filters {
    /// 不做任何滤波：drives[j] = contents[j]（支援强度 0 / baseline）。
    Identity,
    /// F[speaker][source][tap]（与 khaen_mimo_joint::JointSolution::filters 同一索引）。
    Dense(Vec<Vec<Vec<f64>>>),
}

impl Filters {
    /// (行 = 喇叭数, 列 = 内容路数, 最长抽头)；Identity 返回 None。
    pub fn dense_dims(&self) -> Option<(usize, usize, usize)> {
        match self {
            Filters::Identity => None,
            Filters::Dense(f) => {
                let rows = f.len();
                let cols = f.first().map(Vec::len).unwrap_or(0);
                let max_taps = f
                    .iter()
                    .flat_map(|c| c.iter())
                    .map(Vec::len)
                    .max()
                    .unwrap_or(0);
                Some((rows, cols, max_taps))
            }
        }
    }
}

/// 每只喇叭的驱动：drive_j[t] = Σ_i conv(content_i, F[j][i])[t + delay_j]，长度 n_total。
pub fn assemble(f: &Filters, contents: &[Vec<f64>], n_total: usize) -> Result<Vec<Vec<f64>>> {
    if contents.len() != CONTENT_CHANNELS {
        bail!(
            "内容必须是 {CONTENT_CHANNELS} 路（收到 {}）",
            contents.len()
        );
    }
    for (i, c) in contents.iter().enumerate() {
        if c.len() != n_total {
            bail!("内容 {i} 长度 {} 不等于 n_total {n_total}", c.len());
        }
    }
    match f {
        Filters::Identity => Ok(contents.to_vec()),
        Filters::Dense(rows) => {
            if rows.len() != CONTENT_CHANNELS || rows.iter().any(|c| c.len() != CONTENT_CHANNELS) {
                bail!(
                    "滤波器矩阵必须是 {CONTENT_CHANNELS}×{CONTENT_CHANNELS}（收到 {} 行 / 首行列数 {}）",
                    rows.len(),
                    rows.first().map(Vec::len).unwrap_or(0)
                );
            }
            if rows.iter().flatten().any(|c| c.is_empty()) {
                bail!("滤波器矩阵里有空 FIR（系数缺失？）");
            }
            let max_taps = rows
                .iter()
                .flat_map(|c| c.iter())
                .map(Vec::len)
                .max()
                .unwrap_or(0);
            let nfft = next_pow2(n_total + max_taps);
            let fft = Fft::new(nfft);
            let mut drives: Vec<Vec<f64>> = Vec::with_capacity(CONTENT_CHANNELS);
            for cols in rows.iter() {
                let flen = cols.iter().map(Vec::len).max().unwrap_or(1);
                let mut acc = vec![0.0f64; n_total + flen - 1];
                for (i, filt) in cols.iter().enumerate() {
                    let y = fft.convolve(&contents[i], filt, n_total + filt.len() - 1);
                    for (t, v) in y.iter().enumerate() {
                        if t < acc.len() {
                            acc[t] += *v;
                        }
                    }
                }
                // **不按行裁剪**：滤波器群延迟（前视 ~100 ms）会留在信号里，各文件由匹配滤波
                // 各自实测时基（run/compare 都走 analyse_with_reference），所以不需要、也不该
                // 拿「抽头 argmax」去猜——实测 joint-pl-100 的 Σ|F| 与行和的 argmax 都落在 0，
                // 而真正的群延迟是 61 ms，猜错就等于凭空把两行错开。
                // 尾巴截断另有硬校验，见 run() 里的 silence 检查。
                let mut row = vec![0.0f64; n_total];
                let keep = acc.len().min(n_total);
                row[..keep].copy_from_slice(&acc[..keep]);
                drives.push(row);
            }
            Ok(drives)
        }
    }
}

/// 从 plant 现算 bench 方案的 5×5 矩阵（与 「lab bench」 的 make_cfg + Allocation 同一口径）。
fn solve_bench_plan(
    plan: &BenchPlan,
    lp: &LabParams,
    plants: &[Vec<f64>],
) -> Result<Vec<Vec<Vec<f64>>>> {
    let cfg = bench::make_cfg(lp, plan.lookahead_ms, plan.budget_db);
    let alloc = Allocation {
        weighting: plan.weighting,
        support: plan.support,
        disabled: plan.disabled.to_vec(),
        ..Allocation::default()
    };
    let sol = solve_joint_with(plants, &cfg, &alloc)
        .map_err(|e| anyhow!("方案 {} 联合求解失败: {e}", plan.id))?;
    Ok(sol.filters)
}

/// 读系数目录：c_<source>_<speaker>.f64 → F[speaker][source]（与 「lab design」 的落盘口径一致）。
fn read_coeff_dir(dir: &Path) -> Result<Vec<Vec<Vec<f64>>>> {
    let coeff = if dir.join("coeff").is_dir() {
        dir.join("coeff")
    } else {
        dir.to_path_buf()
    };
    let mut rows: Vec<Vec<Vec<f64>>> = vec![vec![Vec::new(); CONTENT_CHANNELS]; CONTENT_CHANNELS];
    for i in 0..CONTENT_CHANNELS {
        for j in 0..CONTENT_CHANNELS {
            let name = format!("c_{i}_{j}.f64");
            let path = coeff.join(&name);
            let v = io::read_f64(&path).with_context(|| {
                format!(
                    "读不到系数 {name}（找的是 {}）：--scheme 目录要么是 lab design 的 coeff/，要么本身就以 c_<source>_<speaker>.f64 命名",
                    path.display()
                )
            })?;
            if v.is_empty() {
                bail!("系数 {} 是空文件", path.display());
            }
            rows[j][i] = v;
        }
    }
    Ok(rows)
}

// ---------------------------------------------------------------- 定标 / 22 声道

/// 一个文件的定标账本（写文件之前就定好，账本与 WAV 实测一致）。
#[derive(Clone, Debug)]
pub struct LevelScale {
    /// 缩放前峰值（线性）。
    pub pre_peak: f64,
    /// 公共缩放系数。
    pub g: f64,
    /// 目标峰值（dBFS，已按 PEAK_CAP 夹过）。
    pub target_dbfs: f64,
    /// 实际峰值（dBFS）= 写入 WAV 之前的最终峰值。
    pub actual_dbfs: f64,
    /// 为不削顶做的整体回退（dB）。
    pub backoff_db: f64,
    /// 每只喇叭（缩放后）的峰值 dBFS。
    pub lane_peak_dbfs: Vec<f64>,
}

/// 把 5 路驱动按「整文件峰值 = level_dbfs」定标
/// （与 bench 的 write_render 同一口径：整体回退，绝不夹波）。
pub fn level_scale(drives: &[Vec<f64>], level_dbfs: f64) -> Result<LevelScale> {
    let cap_dbfs = 20.0 * PEAK_CAP.log10();
    let mut backoff_db = 0.0f64;
    let mut level = level_dbfs;
    if level > cap_dbfs {
        backoff_db = level - cap_dbfs;
        level = cap_dbfs;
    }
    let pre_peak = drives
        .iter()
        .flat_map(|d| d.iter())
        .fold(0.0f64, |a, v| a.max(v.abs()));
    if !pre_peak.is_finite() || pre_peak <= 0.0 {
        bail!("驱动信号全零（滤波器或内容为空？）");
    }
    let mut g = 10f64.powf(level / 20.0) / pre_peak;
    let planned = pre_peak * g;
    if planned > PEAK_CAP {
        let extra = 20.0 * (planned / PEAK_CAP).log10();
        backoff_db += extra;
        g *= PEAK_CAP / planned;
        level -= extra;
    }
    let actual_dbfs = 20.0 * (pre_peak * g).max(1e-300).log10();
    let lane_peak_dbfs = drives
        .iter()
        .map(|d| {
            let pk = d.iter().fold(0.0f64, |a, v| a.max(v.abs()));
            20.0 * (pk * g).max(1e-300).log10()
        })
        .collect();
    Ok(LevelScale {
        pre_peak,
        g,
        target_dbfs: level,
        actual_dbfs,
        backoff_db,
        lane_peak_dbfs,
    })
}

/// 5 路驱动 → 22 声道缓冲（只有 LANE_PHYS 那 5 路有信号，其余 17 路逐样本为 0）。
pub fn multichannel(drives: &[Vec<f64>], g: f64, n_total: usize) -> Result<Vec<Vec<f64>>> {
    if drives.len() != CONTENT_CHANNELS {
        bail!("驱动必须是 {CONTENT_CHANNELS} 路（收到 {}）", drives.len());
    }
    let mut chans = vec![vec![0.0f64; n_total]; N_CHANNELS];
    for (j, d) in drives.iter().enumerate() {
        let ch = LANE_PHYS[j];
        for (t, v) in d.iter().enumerate().take(n_total) {
            chans[ch][t] = v * g;
        }
    }
    Ok(chans)
}

// ---------------------------------------------------------------- 声压自检（声压上限口径 口径）

/// 声压闸门的判定结果（纯数据，便于单测）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SplCheck {
    /// 按当前电平 + 增益的预测麦克风峰值（dB SPL）。
    pub predicted_db: f64,
    /// 是否 ≤ 上限（恰好 80.0 放行）。
    pub ok: bool,
    /// 把预测压回上限所需的绝对 --gain-db。
    pub suggested_gain_db: f64,
}

/// 预测麦克风峰值：peak_dbfs + CHAIN_GAIN_DB（与 声压上限口径 的 predict_spl 同一口径）。
pub fn predict_spl(peak_dbfs: f64) -> f64 {
    peak_dbfs + CHAIN_GAIN_DB
}

/// 由「文件峰值 + 播放增益」算预测声压，并给出压回上限所需的增益。
pub fn spl_gate(peak_dbfs: f64, gain_db: f64) -> SplCheck {
    let predicted_db = predict_spl(peak_dbfs + gain_db);
    SplCheck {
        predicted_db,
        ok: predicted_db <= SPL_CEILING_DB + SPL_EPS_DB,
        suggested_gain_db: gain_db - (predicted_db - SPL_CEILING_DB),
    }
}

/// 声压超上限时给人看的完整说明（与 声压上限口径 拒绝文案同骨架）。
fn spl_refusal_text(peak_dbfs: f64, gain_db: f64, s: &SplCheck) -> String {
    let over = s.predicted_db - SPL_CEILING_DB;
    let (predicted, suggested) = if over.abs() < 0.05 {
        (
            format!("{:.2}", s.predicted_db),
            format!("{:.2}", s.suggested_gain_db),
        )
    } else {
        (
            format!("{:.1}", s.predicted_db),
            format!("{:.1}", s.suggested_gain_db),
        )
    };
    format!(
        "预测声压 {predicted} dB SPL 超过上限 {:.1} dB SPL（口径=文件峰值 {peak_dbfs:.2} dBFS + 增益 {gain_db:+.2} dB + 链路 {CHAIN_GAIN_DB:.1} dB；标定不确定度 ±5 dB）。加 --gain-db {suggested} 可把 {predicted} dB SPL 压到 {:.1}，然后重跑本命令。本次**没有写出任何文件**（闸门在落盘之前）。",
        SPL_CEILING_DB, SPL_CEILING_DB
    )
}

/// 录音底噪（dBFS）→ 底噪声压（dB SPL）：与 信噪比闸门 的 dbfs_to_spl 逐字一致
/// （+112.2 − 0.011，UMIK SensFactor −0.011）。
pub fn noise_floor_spl(noise_floor_dbfs: f64) -> f64 {
    noise_floor_dbfs + MEASURED_CHAIN_SPL_OFFSET - BAND_SPL_BIAS_DB
}

/// 信噪比（dB）= 预测声压 − 底噪声压（与 信噪比闸门 的 stimulus_snr_db 同一式）。
///
/// **口径照抄既有实现，不在这里「修正」**：预测声压走 predict_spl（+131.9），
/// 底噪走 +112.2，两者相差 19.7 dB，所以这条判据相对「同一常数」的折算偏乐观；
/// run() 同时打印实测链路口径的余量供现场判断，但**判据本身不改**——
/// 与 khaen-sound measure 的闸门必须给出同一个答案，否则同一现场两个工具互相打架。
pub fn stimulus_snr_db(predicted_spl: f64, noise_spl: f64) -> f64 {
    predicted_spl - noise_spl
}

/// 信噪比够不够（信噪比闸门 的 stimulus_snr_ok：NaN 一律不放行，恰好 12.0 放行）。
pub fn stimulus_snr_ok(snr_db: f64) -> bool {
    snr_db.is_finite() && snr_db >= MIN_STIMULUS_SNR_DB
}

/// 信噪比不足时的拒绝文案：说清预测、底噪、差、判据、要把增益提到多少。
fn snr_refusal_text(
    predicted_spl: f64,
    noise_spl: f64,
    snr_db: f64,
    gain_db: f64,
    min_gain_db: f64,
) -> String {
    format!(
        "信噪比不足：预测声压 {predicted_spl:.1} dB SPL 只比录音底噪 {noise_spl:.1} dB SPL 高 {snr_db:.1} dB（判据 {MIN_STIMULUS_SNR_DB:.0} dB，信噪比闸门 口径）。本次增益 {gain_db:+.1} dB 把激励压到了底噪附近，录到的会是噪声而不是衰减尾巴（2026-12-14 的 -66 dB 就是这样：bench-compare 算出 EDC50 约 -1.8 dB 且全程不报错）。--gain-db 提到 {min_gain_db:+.1} dB 或更高再重跑。本次**没有写出任何文件**（闸门在落盘之前）。"
    )
}

// ---------------------------------------------------------------- 突发检测与衰减指标

/// 突发段检测结果。
#[derive(Clone, Debug, PartialEq)]
pub struct BurstHit {
    /// 突发起点（秒，信号时间轴）。
    pub start_s: f64,
    /// 突发终点（秒）= 起点 + 突发时长。
    pub end_s: f64,
    /// 包络在 −12 dB 阈值上停留的时长（秒）：平台 + 一部分衰减尾，只作诊断。
    pub plateau_s: f64,
    /// 平台包络峰值（dBFS）。
    pub peak_env_dbfs: f64,
    /// 平台之前的底噪包络（dBFS）。
    pub floor_env_dbfs: f64,
    /// 非致命告警（打印进控制台与账本，不改退出码）。
    pub warnings: Vec<String>,
    /// 定位方法："matched_filter"（有参考，亚毫秒）或 "cumulative_fit"（只有功率，粗）。
    pub method: &'static str,
}

/// 20·log10，0/负值夹到 −300 dB（账本里不出现 −inf）。
fn db_of(v: f64) -> f64 {
    20.0 * v.max(1e-300).log10()
}

/// 对累积能量 cum[] 在窗口 [a, b) 上做最小二乘，返回 (外推零点 t_on, 斜率)。
///
/// 为什么零点就是突发起点：平台段 cum 严格线性（功率恒定），窗口内每一点都在平台上，
/// 直线外推到 cum=0 就是「能量开始累积」的时刻。前导底噪只贡献
/// 「底噪功率 x 前导长度」，比平台功率低 20 dB 以上时误差 < 1 ms。
fn fit_cum(cum: &[f64], a: usize, b: usize, step: usize) -> Option<(f64, f64)> {
    let (mut cnt, mut sx, mut sy, mut sxx, mut sxy) = (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let mut t = a;
    while t < b && t < cum.len() {
        let xv = t as f64;
        let yv = cum[t];
        cnt += 1.0;
        sx += xv;
        sy += yv;
        sxx += xv * xv;
        sxy += xv * yv;
        t += step;
    }
    let den = cnt * sxx - sx * sx;
    if cnt < 8.0 || den.abs() < 1e-30 {
        return None;
    }
    let slope = (cnt * sxy - sx * sy) / den;
    if !slope.is_finite() || slope <= 0.0 {
        return None;
    }
    let intercept = (sy - slope * sx) / cnt;
    Some((-intercept / slope, slope))
}

/// 突发段检测：包络粗定平台 → 累积能量线性拟合精定起点 → 终点 = 起点 + burst_s。
///
/// 为什么不用包络判终点：停声后的衰减尾还会在 −12 dB 阈上停几十~几百 ms，
/// 用它当终点会把 EDC 的 0 点推到衰减中段（EDC20/50 全部偏乐观）。突发时长已知
/// （本工具自己造的段结构），终点必须按长度算。
pub fn detect_burst(x: &[f64], fs: f64, burst_s: f64) -> Result<BurstHit> {
    let n = x.len();
    let hop = ((ENV_WINDOW_S * fs).round() as usize).max(1);
    if n < hop * 8 {
        bail!(
            "信号太短（{n} 采样）：至少要 8 个 {:.0} ms 包络窗",
            ENV_WINDOW_S * 1e3
        );
    }
    // 1) 包络（RMS per hop）
    let frames = n / hop;
    let mut env: Vec<f64> = Vec::with_capacity(frames);
    for f in 0..frames {
        let i = f * hop;
        let e = (x[i..i + hop].iter().map(|v| v * v).sum::<f64>() / hop as f64).sqrt();
        env.push(e);
    }
    let peak = env.iter().cloned().fold(0.0f64, f64::max);
    if !peak.is_finite() || peak <= 0.0 {
        bail!("信号全零（没录到声音？检查设备 / 通道 / 增益）");
    }
    // 2) 平台边界（−12 dB 阈值）
    let thr = peak * 10f64.powf(PLATEAU_REL_DB / 20.0);
    let i_first = env
        .iter()
        .position(|v| *v >= thr)
        .ok_or_else(|| anyhow!("找不到突发平台（包络峰值 {:.1} dBFS）", db_of(peak)))?;
    let i_last = env.iter().rposition(|v| *v >= thr).unwrap_or(i_first);
    let plateau_s = i_last.saturating_sub(i_first) as f64 * hop as f64 / fs;
    let floor = env
        .iter()
        .take(i_first)
        .cloned()
        .fold(f64::INFINITY, f64::min);
    let floor = if floor.is_finite() { floor } else { 0.0 };
    // 3) 累积能量线性拟合：cum[t] ≈ slope·t + intercept ⇒ 起点 = −intercept/slope
    let mut cum = vec![0.0f64; n + 1];
    for k in 0..n {
        cum[k + 1] = cum[k] + x[k] * x[k];
    }
    let step = ((FIT_STEP_S * fs).round() as usize).max(1);
    // 第一遍（粗定）：在「−12 dB 平台」内缩 FIT_MARGIN_S 的粗窗里拟合，定位到几十 ms 内。
    // 平台下沿会被衰减尾拖长（RT 越长拖得越久），所以粗窗有可能越过真正的停声点：
    // 那一段的斜率比平台小，会把整条直线压低、把外推零点推到**偏早**（实测 18–22 ms）。
    let margin = ((FIT_MARGIN_S * fs).round() as usize).min(n / 8);
    let a = (i_first * hop + margin).min(n.saturating_sub(2));
    let b = ((i_last + 1) * hop)
        .saturating_sub(margin)
        .min(n)
        .max(a + 1);
    let Some((t_on0, _)) = fit_cum(&cum, a, b, step) else {
        bail!(
            "突发平台太短（起点拟合窗 {:.3}–{:.3} s）：突发段至少要比 {:.1} s 的拟合余量长",
            a as f64 / fs,
            b as f64 / fs,
            FIT_MARGIN_S
        );
    };
    // 第二遍（精定）：窗口改成 [粗定起点 + margin2, 粗定起点 + burst_s − margin2]，
    // 这个窗口**按定义**落在平台内（离起止各 margin2），不再受阈值与衰减尾影响。
    let margin2 = (FIT_MARGIN_S.min(burst_s / 4.0) * fs).round() as usize;
    let lo = (t_on0.round() as i64 + margin2 as i64).max(1) as usize;
    let hi = ((t_on0 + burst_s * fs) as usize)
        .saturating_sub(margin2)
        .min(n);
    let t_on = if hi > lo + ((0.05 * fs) as usize) {
        fit_cum(&cum, lo, hi, step).map_or(t_on0, |(t, _)| t)
    } else {
        t_on0
    };
    let t_on = t_on.clamp(0.0, n as f64);
    let start_s = t_on / fs;
    let end_s = start_s + burst_s;
    if end_s * fs >= n as f64 {
        bail!(
            "信号长度 {:.3} s 不够：突发 {:.3} s 起、需要到 {:.3} s（含 {:.1} s 衰减尾）",
            n as f64 / fs,
            start_s,
            end_s,
            burst_s
        );
    }
    let mut warnings = Vec::new();
    let peak_db = db_of(peak);
    let floor_db = db_of(floor);
    if floor_db > peak_db - 20.0 {
        warnings.push(format!(
            "底噪 {floor_db:.1} dBFS 只比平台低 {:.1} dB：起点拟合可能偏晚（先查底噪来源，别只靠提增益）",
            peak_db - floor_db
        ));
    }
    if plateau_s < burst_s * 0.8 {
        warnings.push(format!(
            "包络平台只有 {plateau_s:.2} s（突发 {burst_s:.2} s）：可能录到削波/压缩，或录音窗不够"
        ));
    }
    if plateau_s > burst_s + 1.0 {
        warnings.push(format!(
            "包络平台 {plateau_s:.2} s 明显长于突发 {burst_s:.2} s：房间 RT 很长，或录音里混了别的声音"
        ));
    }
    Ok(BurstHit {
        start_s,
        end_s,
        plateau_s,
        peak_env_dbfs: peak_db,
        floor_env_dbfs: floor_db,
        warnings,
        method: "cumulative_fit",
    })
}

/// 衰减指标（全部从「突发终点」起算）。
#[derive(Clone, Debug, PartialEq)]
pub struct TailMetrics {
    /// 起算点（秒，是「突发终点」在信号时间轴上的位置）。
    pub at_s: f64,
    /// 终点后 20 ms 的 Schroeder 能量（dB，相对终点）。
    pub edc20_db: f64,
    /// 终点后 50 ms 的 Schroeder 能量（dB，相对终点）。
    pub edc50_db: f64,
    /// EDT（秒）：−5 → −25 dB 斜率外推 60 dB（与 「khaen-sound decay」 同一公式）。
    pub edt_s: f64,
    /// 衰减曲线到 −5 / −25 / −target dB 的时间（秒）。
    pub t5_s: f64,
    pub t25_s: f64,
    pub t30_s: f64,
    /// 带内 RMS（dBFS）。
    pub band_rms_dbfs: f64,
    /// 带内 RMS → dB SPL（decay::analyse 的 band_spl_db 同一口径：+112.2−0.011）。
    pub band_spl_db: f64,
}

impl TailMetrics {
    pub fn to_json(&self) -> Value {
        json!({
            "at_s": self.at_s,
            "edc20_db": self.edc20_db,
            "edc50_db": self.edc50_db,
            "edt_s": self.edt_s,
            "edt_ms": self.edt_s * 1e3,
            "t5_s": self.t5_s,
            "t25_s": self.t25_s,
            "t30_s": self.t30_s,
            "band_rms_dbfs": self.band_rms_dbfs,
            "band_spl_db": self.band_spl_db,
        })
    }
}

/// 45–230 Hz 带限（与 「khaen-sound decay」 同一实现）。
pub fn band_limit(x: &[f64], fs: f64, band: (f64, f64)) -> Vec<f64> {
    decay::band_limit_pub(x, fs, band)
}

/// 对**已带限**的信号算衰减指标：Schroeder 反向积分 + EDC20/50 + EDT。
///
/// 单一口径来源，见模块头注释第 4、5 条。EDC 值直接调 metrics::edc_at（与
/// metrics::evaluate 的 EDC 同一函数），EDT 与 decay::analyse 的 EDT 同一公式
/// （本文件的测试把两者钉死相等）。
pub fn tail_metrics_bandlimited(
    b: &[f64],
    fs: f64,
    at_s: f64,
    target_db: f64,
) -> Result<TailMetrics> {
    if b.is_empty() {
        bail!("带限信号为空");
    }
    let at = ((at_s * fs).round().max(0.0) as usize).min(b.len() - 1);
    let seg = &b[at..];
    if seg.len() < ((0.1 * fs) as usize) {
        bail!(
            "突发终点之后只剩 {} 采样（< 100 ms）：衰减尾不够，拒绝出数",
            seg.len()
        );
    }
    // Schroeder 反向积分（与 metrics::edc_at / decay::analyse 同一式）
    let mut back = vec![0.0f64; seg.len()];
    let mut acc = 0.0f64;
    for i in (0..seg.len()).rev() {
        acc += seg[i] * seg[i];
        back[i] = acc;
    }
    let e0 = back[0].max(1e-300);
    let curve: Vec<f64> = back
        .iter()
        .map(|e| 10.0 * (e / e0).max(1e-300).log10())
        .collect();
    let edc = edc_at(seg, 0, &EDC_MS, fs);
    let find = |thr: f64| -> f64 {
        curve
            .iter()
            .position(|v| *v <= thr)
            .map(|i| i as f64 / fs)
            .unwrap_or(curve.len() as f64 / fs)
    };
    let t5 = find(-EDT_SLOPE_DB.0);
    let t25 = find(-EDT_SLOPE_DB.1);
    let edt_s = if t25 > t5 { (t25 - t5) * 3.0 } else { 0.0 };
    let t30 = find(-target_db);
    let rms = (seg.iter().map(|v| v * v).sum::<f64>() / seg.len().max(1) as f64).sqrt();
    let band_rms_dbfs = db_of(rms);
    Ok(TailMetrics {
        at_s: at as f64 / fs,
        edc20_db: edc[0],
        edc50_db: edc[1],
        edt_s,
        t5_s: t5,
        t25_s: t25,
        t30_s: t30,
        band_rms_dbfs,
        band_spl_db: band_rms_dbfs + MEASURED_CHAIN_SPL_OFFSET - BAND_SPL_BIAS_DB,
    })
}

/// 一份「录音」（真实或仿真）的完整分析：带限 → 找突发 → 从终点算衰减指标。
#[derive(Clone, Debug, PartialEq)]
pub struct RecordingAnalysis {
    pub hit: BurstHit,
    pub metrics: TailMetrics,
}

impl RecordingAnalysis {
    pub fn to_json(&self) -> Value {
        json!({
            "burst": {
                "start_s": self.hit.start_s,
                "end_s": self.hit.end_s,
                "plateau_s": self.hit.plateau_s,
                "peak_env_dbfs": self.hit.peak_env_dbfs,
                "floor_env_dbfs": self.hit.floor_env_dbfs,
                "warnings": self.hit.warnings,
                "method": self.hit.method,
            },
            "tail": self.metrics.to_json(),
        })
    }
}

/// 从头到尾分析一段麦克风信号（45–230 Hz 带限 → 突发检测 → 衰减指标）。
pub fn analyse_recording(
    x: &[f64],
    fs: f64,
    burst_s: f64,
    band: (f64, f64),
    target_db: f64,
) -> Result<RecordingAnalysis> {
    if x.is_empty() {
        bail!("信号为空");
    }
    let bl = band_limit(x, fs, band);
    let hit = detect_burst(&bl, fs, burst_s)?;
    let metrics = tail_metrics_bandlimited(&bl, fs, hit.end_s, target_db)?;
    Ok(RecordingAnalysis { hit, metrics })
}

// ---------------------------------------------------------------- 匹配滤波对齐（有参考时）

/// 内容参考：5 路内容之和，截到突发段 [lead, lead+burst)。
///
/// 为什么要它：麦克风收到的是「5 路内容各自过一条路径」的和，而 5 路互不相关 ⇒
/// 用内容之和做匹配滤波，峰值就落在「突发起点」上，精度是 1/带宽 量级（亚毫秒）。
/// 这比「累积能量外推到 0」准一个数量级：45–230 Hz 只有 185 Hz 带宽，功率估计在 1 s
/// 尺度上就有约 6% 的相对误差，外推零点会偏 20–90 ms（实测 18–24 ms），EDC20 直接偏 1–2 dB。
pub fn content_reference(contents: &[Vec<f64>], lead_n: usize, burst_n: usize) -> Result<Vec<f64>> {
    let first = contents.first().ok_or_else(|| anyhow!("内容为空"))?;
    let mut sum = vec![0.0f64; first.len()];
    for c in contents {
        if c.len() != sum.len() {
            bail!("内容长度不一致：{} vs {}", c.len(), sum.len());
        }
        for (s, v) in sum.iter_mut().zip(c.iter()) {
            *s += *v;
        }
    }
    let start = lead_n.min(sum.len());
    let end = (lead_n + burst_n).min(sum.len());
    if end <= start {
        bail!(
            "内容参考的突发段为空（lead {lead_n} + burst {burst_n} 超出内容 {} 采样）",
            sum.len()
        );
    }
    Ok(sum[start..end].to_vec())
}

/// 包络统计（诊断用）：平台内峰值、平台前底噪、平台长度。
fn env_stats(x: &[f64], fs: f64, start_n: usize, burst_n: usize) -> (f64, f64, f64) {
    let hop = ((ENV_WINDOW_S * fs).round() as usize).max(1);
    let frames = x.len() / hop;
    let mut peak = 0.0f64;
    let mut floor = f64::INFINITY;
    for fx in 0..frames {
        let i = fx * hop;
        let e = (x[i..i + hop].iter().map(|v| v * v).sum::<f64>() / hop as f64).sqrt();
        if i >= start_n && i + hop <= start_n + burst_n {
            peak = peak.max(e);
        }
        if i + hop <= start_n {
            floor = floor.min(e);
        }
    }
    let floor = if floor.is_finite() { floor } else { 0.0 };
    (db_of(peak), db_of(floor), burst_n as f64 / fs)
}

/// 匹配滤波对齐：返回 lag（采样），使 signal[t + lag] 与 reference[t] 最相关。
///
/// 负 lag（信号比参考早）也扫；对不上（相关峰非正 / 全零）返回 None，由调用方退回功率法。
fn align_lag(signal: &[f64], reference: &[f64], max_lag: usize) -> Option<f64> {
    if signal.is_empty() || reference.is_empty() || max_lag == 0 {
        return None;
    }
    let n = next_pow2(signal.len() + reference.len());
    let fft = Fft::new(n);
    let mut a = fft.forward_real(signal);
    let b = fft.forward_real(reference);
    for k in 0..n {
        a[k] *= b[k].conj();
    }
    fft.inverse(&mut a);
    // 补零到 signal.len()+reference.len() 之后不绕回：a[lag] = Σ_t signal[t+lag]·reference[t]
    let lim = max_lag.min(signal.len().saturating_sub(1)).min(n - 1);
    let mut best = 0f64;
    let mut best_v = f64::NEG_INFINITY;
    for lag in 0..=lim {
        let v = a[lag].re;
        if v > best_v {
            best_v = v;
            best = lag as f64;
        }
    }
    for lag in 1..=lim {
        let v = a[n - lag].re;
        if v > best_v {
            best_v = v;
            best = -(lag as f64);
        }
    }
    if !best_v.is_finite() || best_v <= 0.0 {
        return None;
    }
    Some(best)
}

/// 有参考时的分析：匹配滤波定位突发起点 → 终点 = 起点 + burst_s ⇒ 衰减指标。
///
/// 这个函数同时用于**预测**（plant 卷积仿真出的麦克风信号）与**实测**（录音），
/// 所以两边时基口径完全一致：plant 里含的路径延迟会同时出现在两边，不会被算成误差。
pub fn analyse_with_reference(
    x: &[f64],
    reference_burst: &[f64],
    fs: f64,
    band: (f64, f64),
    burst_s: f64,
    target_db: f64,
) -> Result<RecordingAnalysis> {
    if x.is_empty() || reference_burst.is_empty() {
        bail!("信号或参考为空");
    }
    let bl = band_limit(x, fs, band);
    let burst_n = (burst_s * fs).round().max(1.0) as usize;
    let tail_min = (0.1 * fs) as usize;
    if bl.len() < burst_n + tail_min {
        bail!(
            "信号长度 {:.3} s 不够（突发 {:.3} s + 至少 100 ms 衰减尾）",
            bl.len() as f64 / fs,
            burst_s
        );
    }
    let max_lag = bl.len() - burst_n - tail_min;
    let Some(lag) = align_lag(&bl, reference_burst, max_lag) else {
        // 对不上就退回功率法，并把这件事写进告警——绝不静默当成一次好测量
        let mut a = analyse_recording(x, fs, burst_s, band, target_db)?;
        a.hit.warnings.push(
            "匹配滤波对不上（参考与录音不像同一个刺激？），已退回累积能量法：起点精度降到几十 ms"
                .to_string(),
        );
        return Ok(a);
    };
    let start_n = lag.max(0.0) as usize;
    let (peak_db, floor_db, plateau_s) = env_stats(&bl, fs, start_n, burst_n);
    let hit = BurstHit {
        start_s: start_n as f64 / fs,
        end_s: (start_n + burst_n) as f64 / fs,
        plateau_s,
        peak_env_dbfs: peak_db,
        floor_env_dbfs: floor_db,
        warnings: Vec::new(),
        method: "matched_filter",
    };
    let metrics = tail_metrics_bandlimited(&bl, fs, hit.end_s, target_db)?;
    Ok(RecordingAnalysis { hit, metrics })
}

// ---------------------------------------------------------------- 预测（plant 卷积仿真）

/// 仿真麦克风：mic[t] = Σ_j conv(drive_j·g, plant_j)[t]，只取前 n_total 点。
pub fn simulate_mic(
    drives: &[Vec<f64>],
    plants: &[Vec<f64>],
    g: f64,
    n_total: usize,
) -> Result<Vec<f64>> {
    if drives.len() != CONTENT_CHANNELS {
        bail!("驱动必须是 {CONTENT_CHANNELS} 路（收到 {}）", drives.len());
    }
    if plants.len() < drives.len() {
        bail!(
            "plant 只有 {} 条，需要 {} 条（一路一只喇叭）",
            plants.len(),
            drives.len()
        );
    }
    let max_plant = plants.iter().map(Vec::len).max().unwrap_or(0);
    if max_plant == 0 {
        bail!("plant 全空，无法仿真麦克风");
    }
    let fft = Fft::new(next_pow2(n_total + max_plant));
    let mut mic = vec![0.0f64; n_total];
    for (j, d) in drives.iter().enumerate() {
        let plant = &plants[j];
        if plant.is_empty() {
            bail!("plant_{j} 是空文件");
        }
        let x: Vec<f64> = d.iter().map(|v| v * g).collect();
        let y = fft.convolve(&x, plant, n_total + plant.len() - 1);
        for (t, v) in y.iter().enumerate() {
            if t < n_total {
                mic[t] += *v;
            }
        }
    }
    Ok(mic)
}

/// 预测能覆盖多长的衰减（秒）：驱动尾 + plant 长度。超过它的预测不诚实，要告警。
fn prediction_horizon_s(f: &Filters, plants: &[Vec<f64>], fs: f64) -> f64 {
    let tail_s = match f {
        Filters::Identity => 0.0,
        Filters::Dense(rows) => rows
            .iter()
            .map(|cols| {
                let taps = cols.iter().map(Vec::len).max().unwrap_or(0);
                taps as f64 / fs
            })
            .fold(0.0f64, f64::max),
    };
    let plant_s = plants.iter().map(Vec::len).max().unwrap_or(0) as f64 / fs;
    tail_s + plant_s
}

// ---------------------------------------------------------------- 产物

/// 一份写出的 WAV 的账本。
#[derive(Clone, Debug)]
struct FileArt {
    /// 步骤 id（= runsheet 的 scheme，录音文件名里包含它）。
    step_id: String,
    /// support 或 baseline。
    role: &'static str,
    path: PathBuf,
    bytes: u64,
    sha: String,
    scale: LevelScale,
    analysis: RecordingAnalysis,
}

impl FileArt {
    fn name(&self) -> String {
        self.path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    }
}

/// 写多声道 WAV（22 ch / 24 bit / 48 kHz，与 MOTU 22 通道一致）。
fn write_wav(
    path: &Path,
    drives: &[Vec<f64>],
    scale: &LevelScale,
    fs: f64,
    n_total: usize,
) -> Result<()> {
    let chans = multichannel(drives, scale.g, n_total)?;
    io::write_wav24_multi(path, &chans, fs as u32)?;
    Ok(())
}

// ---------------------------------------------------------------- runsheet（按 scheme 合并）

/// runsheet 的格式版本：**v2 起按 scheme 合并**。
///
/// 为什么必须合并（2026-12-14 烟测实测）：`lab nbd --scheme A --out DIR` 与
/// `--scheme B --out DIR` 是**同一个目录里的两次运行**（窗口脚本就是先 joint、
/// 后 baseline），v1 每次整文件重写 ⇒ A 的步骤被 B 覆盖，`nbd-compare` 只剩最后
/// 那个 scheme，**Δ(支援 − 基线) 直接消失** —— 丢的是「比不做强多少」这个唯一判据。
///
/// 合并的键是**步骤 id**（`nbd_<scheme>`）：它就是 WAV 文件名里那一段、
/// `nbd-compare` 找录音用的那一段，也是 `--scheme` 的落盘投影。同一个 id 重跑
/// （换 seed / 换 gain / 换系数目录重设计）⇒ 原地更新（`created` 保留、`updated`
/// 刷新、值取最新），不产生重复条目；其它 id 的条目逐字原样保留。
pub const RUNSHEET_SCHEMA: &str = "khaen-sound-lab/nbd-runsheet/v2";

/// 旧 runsheet 的备份前缀：`runsheet.json.bak-<时间戳>`（与 runsheet.json 同目录）。
///
/// 为什么备份而不是覆盖：v1 文件里那一个 scheme 的预测值/文件指纹是**测过的现场
/// 记录**，静默丢掉就等于让明天没法复盘「上一版预测是多少」。
pub const RUNSHEET_BAK_PREFIX: &str = "runsheet.json.bak-";

/// 一次 `lab nbd` 运行里与 runsheet 顶层有关的量（合并只看这些 + 本次 steps）。
///
/// 顶层这些字段是**本次运行**的值（兼容 v1 读者：`seed`/`burst_s` 等还能读到）；
/// **权威值在每个 step 里** —— 合并后各 scheme 的 seed / 段结构可以不同，
/// compare 按每个 step 自己那份重建匹配滤波参考。
struct RunsheetRun<'a> {
    scheme: &'a str,
    scheme_source: &'a Value,
    seed: u64,
    lead_s: f64,
    burst_s: f64,
    silence_s: f64,
    level_dbfs: f64,
    play_gain_db: f64,
    predicted_spl_db: f64,
    noise_floor_dbfs: f64,
    noise_floor_spl_db: f64,
    stimulus_snr_db: f64,
    measured_chain_snr_db: f64,
    now: String,
}

/// 合并写 runsheet 的结果（打印告警 / 测试断言用）。
struct RunsheetMerge {
    path: PathBuf,
    /// 合并后文件里的全部步骤数（= 顶层 `total_steps`）。
    total_steps: usize,
    /// 合并后文件里的步骤 id，按文件里 `schemes` 的顺序。
    schemes: Vec<String>,
    /// 旧文件不可合并、已备份重建时的（备份路径, 告警文案）。
    rebuilt: Option<(PathBuf, String)>,
}

/// 旧 runsheet 的判定结果。
enum ExistingRunsheet {
    /// 文件不存在：第一次运行。
    Missing,
    /// v2（kind 对 + 有 schemes 数组）：可以合并。
    V2(Value),
    /// 旧格式 / 不是 nbd / 解析失败：备份后重建，`String` 是原因。
    Rebuild(String),
}

/// 读旧 runsheet 并判定能不能合并（**只读，不动文件**）。
fn read_existing_runsheet(path: &Path) -> ExistingRunsheet {
    if !path.is_file() {
        return ExistingRunsheet::Missing;
    }
    let text = match io::read_text(path) {
        Ok(t) => t,
        Err(e) => return ExistingRunsheet::Rebuild(format!("读不了：{e:#}")),
    };
    let Ok(doc) = serde_json::from_str::<Value>(&text) else {
        return ExistingRunsheet::Rebuild("不是合法 JSON".to_string());
    };
    match doc.get("kind").and_then(Value::as_str) {
        Some("nbd_runsheet") => {}
        other => {
            return ExistingRunsheet::Rebuild(format!(
                "kind={other:?} 不是 nbd 的 runsheet（可能是 lab bench 的）"
            ))
        }
    }
    if !matches!(doc.get("schemes"), Some(Value::Array(_))) {
        return ExistingRunsheet::Rebuild(
            "旧格式：没有 schemes 键（v1 每次整文件重写，没有合并信息）".to_string(),
        );
    }
    if !matches!(doc.get("steps"), Some(Value::Array(_))) {
        return ExistingRunsheet::Rebuild("没有 steps 数组（文件不完整）".to_string());
    }
    ExistingRunsheet::V2(doc)
}

/// 备份 runsheet 到 `runsheet.json.bak-<时间戳>`（同一秒撞名就追加 -2、-3…），返回备份路径。
///
/// 用**复制**不用改名：改名失败可能把旧文件弄丢；复制失败时原文件还在，这里直接报错。
/// 时间戳来自 [report::now_string]（含 `:` 与 `+`，Windows 文件名不允许）⇒ 非字母数字
/// 一律换成 `-`：`2026-12-14T19-20-43-08-00`。
fn backup_runsheet(path: &Path) -> Result<PathBuf> {
    let stamp: String = report::now_string()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    for k in 1..=99u32 {
        let name = if k == 1 {
            format!("{RUNSHEET_BAK_PREFIX}{stamp}")
        } else {
            format!("{RUNSHEET_BAK_PREFIX}{stamp}-{k}")
        };
        let cand = dir.join(name);
        if cand.exists() {
            continue;
        }
        std::fs::copy(path, &cand)
            .with_context(|| format!("备份 {} 到 {}", path.display(), cand.display()))?;
        return Ok(cand);
    }
    bail!(
        "{} 的备份名连续撞了 99 次，放弃（不覆盖任何已有备份）",
        path.display()
    )
}

/// 旧 steps 按旧 `schemes` 列表的顺序排好；`schemes` 里没提到的按原顺序接在后面。
///
/// 顺序是给人看的（表里第一行就是最先跑的那个 scheme），不能因为某次重跑就跳位；
/// 但**绝不允许**因为 `schemes` 与 `steps` 不一致就把步骤丢掉。
fn ordered_old_steps(existing: Option<&Value>) -> Vec<Value> {
    let Some(doc) = existing else {
        return Vec::new();
    };
    let mut rest: Vec<Value> = doc
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out: Vec<Value> = Vec::new();
    if let Some(ids) = doc.get("schemes").and_then(Value::as_array) {
        for id in ids.iter().filter_map(Value::as_str) {
            if let Some(i) = rest
                .iter()
                .position(|s| s.get("scheme").and_then(Value::as_str) == Some(id))
            {
                out.push(rest.remove(i));
            }
        }
    }
    out.extend(rest);
    out
}

/// 一个步骤自己的段长（秒）：合并后的 `estimated_seconds` 用（各 scheme 可以不一样长）。
fn step_seconds(step: &Value) -> f64 {
    ["lead_s", "burst_s", "silence_s"]
        .iter()
        .filter_map(|k| step.get(*k).and_then(Value::as_f64))
        .sum()
}

/// 合并：旧 doc（可无）+ 本次运行的 steps → 新 doc。纯函数，不碰磁盘。
fn merge_runsheet(existing: Option<&Value>, run: &RunsheetRun<'_>, new_steps: Vec<Value>) -> Value {
    // 本次要写的条目：按 id 排队（同一次运行里两个 id 不会重复：scheme 的步 + 基线步）
    let mut pending: Vec<Value> = new_steps;
    // 1) 旧顺序扫描：同 id ⇒ 用新条目原地替换（created 沿用旧的），否则原样保留
    let mut merged: Vec<Value> = Vec::new();
    for old in ordered_old_steps(existing) {
        // id 存成 String：下面 None 分支要 move old，借不到它的字段
        let Some(id) = old
            .get("scheme")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let hit = pending
            .iter()
            .position(|s| s.get("scheme").and_then(Value::as_str) == Some(id.as_str()));
        match hit {
            Some(k) => {
                let mut fresh = pending.remove(k);
                // 幂等：同一条目重跑只刷新值，创建时间仍是第一次
                if let Some(c) = old.get("created").cloned() {
                    if let Some(obj) = fresh.as_object_mut() {
                        obj.insert("created".to_string(), c);
                    }
                }
                merged.push(fresh);
            }
            None => merged.push(old),
        }
    }
    // 2) 新 scheme 追加在后面
    merged.extend(pending);

    // 3) 基线步固定在最后：它是所有 Δ 行的参照物，位置不能随运行顺序漂
    let (mut support, mut baseline): (Vec<Value>, Vec<Value>) = merged
        .into_iter()
        .partition(|s| s.get("role").and_then(Value::as_str) != Some("baseline"));
    support.append(&mut baseline);
    let mut steps = support;
    for (k, s) in steps.iter_mut().enumerate() {
        if let Some(obj) = s.as_object_mut() {
            obj.insert("order".to_string(), json!(k + 1));
        }
    }

    let schemes: Vec<String> = steps
        .iter()
        .filter_map(|s| s.get("scheme").and_then(Value::as_str).map(str::to_string))
        .collect();
    let total_steps = steps.len();
    let estimated_seconds: f64 = steps.iter().map(step_seconds).sum::<f64>() + 4.0;
    // runsheet 自身的创建时间：第一次写下的那个（不是本次运行的）
    let created = existing
        .and_then(|d| d.get("created"))
        .and_then(Value::as_str)
        .unwrap_or(&run.now)
        .to_string();

    json!({
        "kind": "nbd_runsheet",
        "schema": RUNSHEET_SCHEMA,
        // 兼容 v1 读者：顶层这些是「本次运行」的值；权威值在每个 step 里。
        "scheme": run.scheme,
        "scheme_source": run.scheme_source,
        // v2：合并信息
        "schemes": schemes,
        "total_steps": total_steps,
        "burst_s": run.burst_s,
        "silence_s": run.silence_s,
        "lead_s": run.lead_s,
        "content_channels": CONTENT_CHANNELS,
        "seed": run.seed,
        "level_dbfs": run.level_dbfs,
        "play_gain_db": run.play_gain_db,
        "predicted_spl_db": run.predicted_spl_db,
        "spl_ceiling_db": SPL_CEILING_DB,
        "noise_floor_dbfs": run.noise_floor_dbfs,
        "noise_floor_spl_db": run.noise_floor_spl_db,
        "stimulus_snr_db": run.stimulus_snr_db,
        "min_stimulus_snr_db": MIN_STIMULUS_SNR_DB,
        "measured_chain_snr_db": run.measured_chain_snr_db,
        "analysis": {
            "band_hz": [CONTENT_BAND.0, CONTENT_BAND.1],
            "at": "突发终点（起点由累积能量/匹配滤波求，终点 = 起点 + burst_s）",
            "edc_ms": EDC_MS,
            "edt": "-5 -> -25 dB 斜率外推 60 dB（与 khaen-sound decay 同一公式）",
            "edc_source": "metrics::edc_at（与 metrics::evaluate 的 EDC 同一函数）",
            "band_limit": "decay::band_limit_pub（与 khaen-sound decay 同一实现）",
        },
        "gate_required": true,
        "restore_silence_after_each": true,
        "estimated_seconds": estimated_seconds,
        "labs": ["实测", "预测", "NOT_RUN"],
        "steps": steps,
        "note": "只描述步骤，不触发播放；出声必须先过 khaen-sound gate（含声压闸门）。v2：同一个 --out 里多次 --scheme 按步骤 id 合并，不覆盖别的 scheme；旧格式会先备份成 runsheet.json.bak-<时间戳>。",
        "created": created,
        "updated": run.now,
    })
}

/// 合并写 `runsheet.json`：旧文件不可合并时先备份（**不静默丢弃**），返回合并结果。
fn write_runsheet_merged(
    out_dir: &Path,
    run: &RunsheetRun<'_>,
    new_steps: Vec<Value>,
) -> Result<RunsheetMerge> {
    let path = out_dir.join("runsheet.json");
    let mut rebuilt = None;
    let existing = match read_existing_runsheet(&path) {
        ExistingRunsheet::Missing => None,
        ExistingRunsheet::V2(doc) => Some(doc),
        ExistingRunsheet::Rebuild(reason) => {
            let bak = backup_runsheet(&path)?;
            let warn = format!(
                "已有的 runsheet {} 不能合并（{}）：已备份到 {}，本次按 v2 重建（旧文件里的步骤不并进来，只留在备份里）",
                path.display(),
                reason,
                bak.display()
            );
            rebuilt = Some((bak, warn));
            None
        }
    };
    let doc = merge_runsheet(existing.as_ref(), run, new_steps);
    io::write_text(&path, &serde_json::to_string_pretty(&doc)?)?;
    Ok(RunsheetMerge {
        path,
        total_steps: doc.get("total_steps").and_then(Value::as_u64).unwrap_or(0) as usize,
        schemes: doc
            .get("schemes")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        rebuilt,
    })
}

// ---------------------------------------------------------------- 子命令：nbd

fn nbd_usage() -> String {
    let plans = bench::BENCH_PLANS
        .iter()
        .map(|p| p.id)
        .collect::<Vec<_>>()
        .join(" | ");
    let mut s = String::new();
    s.push_str("khaen-sound lab nbd —— 噪声突发衰减法（NBD）：多路独立内容同时播放的真机验证\n\n");
    s.push_str("用法:\n");
    s.push_str("  khaen-sound lab nbd --scheme <id|baseline-nosupport|系数目录> --seed <N>\n");
    s.push_str("                       [--plants <DIR>] [--out <DIR>]\n");
    s.push_str("                       [--burst-s 5] [--silence-s 3] [--lead-s 0.5]\n");
    s.push_str(
        "                       [--content-channels 5] [--gain-db -40] [--level-dbfs -24.5]\n",
    );
    s.push_str("                       [--noise-floor-dbfs -70.5]\n\n");
    s.push_str("它做什么:\n");
    s.push_str("  1) 造 5 路**互不相关**的带限噪声（各自独立 seed，45–230 Hz），\n");
    s.push_str(
        "     按矩阵 F 的列分别卷积、叠加成 22 声道 WAV => 五只都出声、五路内容不同、**同时**；\n",
    );
    s.push_str("  2) 同时写 baseline 对照文件（F = I：五路内容直接送五只，不做任何滤波）——\n");
    s.push_str("     判断「比不做强多少」的唯一正确基线；\n");
    s.push_str("  3) 段结构：[前导 0.5 s 静音][突发 5 s][衰减尾 3 s]，两端留余量；\n");
    s.push_str("  4) 按 plant 卷积仿真出「麦克风会听到什么」，算预测 EDC20/EDC50/EDT；\n");
    s.push_str("  5) 写文件**之前**跑两道硬闸门：预测声压 > 80 dB SPL 拒绝（退出码 6）；\n");
    s.push_str(
        "     预测声压 - 录音底噪 < 12 dB 也拒绝（信噪比闸门 判据，退出码 8）——太轻只会录到噪声；\n",
    );
    s.push_str("  6) 写 <out>/nbd.json / runsheet.json / nbd.md（含明天真机要怎么跑）；\n");
    s.push_str("     runsheet 按步骤 id 合并：同一个 --out 换 scheme 再跑**不覆盖**别的 scheme\n");
    s.push_str("     （v2；旧格式 runsheet 先备份成 runsheet.json.bak-<时间戳> 再重建）。\n\n");
    s.push_str("--scheme 的三种取值:\n");
    s.push_str(&format!("  * bench 固定方案表 id：{plans}\n"));
    s.push_str(&format!(
        "  * {}：不支援基线（F = I）\n",
        bench::BASELINE_ID
    ));
    s.push_str(
        "  * 一个目录：lab design 产物的 coeff/（c_<source>_<speaker>.f64，25 条都要有）\n\n",
    );
    s.push_str("共同参数: --data-dir <DIR>（默认 /var/lib/khaen-sound/lab，或环境变量 KHAEN_SOUND_LAB）\n\n");
    s.push_str(
        "退出码: 0 = 两个文件都写出来了；2 = 用法/参数错误（burst<=0、缺 seed、gain 缺值…）；\n",
    );
    s.push_str("        6 = 预测声压 > 80 dB SPL（EXIT_SPL_CEILING，未写任何文件）；\n");
    s.push_str("        8 = 预测声压 - 底噪 < 12 dB（信噪比不足，未写任何文件）。\n\n");
    s.push_str("边界: 本命令只算与落盘，不出声；出声必须先过 khaen-sound gate（含声压闸门）。\n");
    s
}

fn compare_usage() -> String {
    let mut s = String::new();
    s.push_str("khaen-sound lab nbd-compare —— NBD 实测 vs 预测（三列对照）\n\n");
    s.push_str("用法:\n");
    s.push_str(
        "  khaen-sound lab nbd-compare [--runsheet <json>] [--dir <录音目录>] [--at-s <秒>]\n\n",
    );
    s.push_str("  读 lab nbd 产出的 runsheet.json，逐步骤找同名录音（文件名里含步骤 id），\n");
    s.push_str("  给出 预测 / 实测 / 差 三列；缺录音的步骤标 NOT_RUN。\n");
    s.push_str(
        "  合并过的 runsheet（v2）会逐个 scheme 再给一行 Δ(该 scheme - baseline-nosupport)：\n",
    );
    s.push_str("  EDC20 / EDC50 / EDT 各一个 delta；缺基线录音或缺该 scheme 录音时 Δ 标 NOT_RUN（不是 0）。\n");
    s.push_str(
        "  每个步骤的匹配滤波参考按它自己的 seed/段结构重建（各 scheme 的 seed 可以不同）。\n",
    );
    s.push_str("  录音支持 .wav / .raw（UMIK S24_3LE）/ .f64；22 声道的播放文件会被拒绝\n");
    s.push_str("  （它不是麦克风录音，读进来会得到完全错误的数）。\n\n");
    s.push_str("  --at-s 覆盖「突发终点」：默认从累积能量自动拟合起点，再 + 突发时长；\n");
    s.push_str("  自动拟合失败时（录音里混了别的声音）可以手工给终点。\n\n");
    s.push_str("  退出码: 0 = 每一步都测到；6 = 一条都没测到；7 = 只测到一部分。\n");
    s.push_str("  （注意：生成侧 nbd 的 6 是「声压上限」；两个子命令的 6 含义不同，与 lab bench-compare 的惯例一致。）\n");
    s
}

/// 预测列 + 文件名 → runsheet 的一个 step。
///
/// 每个 step 自带 `run_scheme`/`seed`/`lead_s`/`burst_s`/`silence_s`：合并后的 runsheet
/// 里各 scheme 的 seed 与段结构可以不同，`nbd-compare` 必须按**这一条**重建
/// 匹配滤波参考，不能拿顶层那份套到所有步骤上（套错了起点会偏，EDC 直接算错）。
fn step_json(order: usize, art: &FileArt, p: &NbdParams, fs: f64, now: &str) -> Value {
    json!({
        "order": order,
        "scheme": art.step_id,
        "role": art.role,
        "run_scheme": p.scheme,
        "wav": art.path.display().to_string(),
        "wav_sha256": art.sha,
        "wav_bytes": art.bytes,
        "play_gain_db": p.gain_db,
        "seed": p.seed,
        "lead_s": p.lead_s,
        "burst_s": p.burst_s,
        "silence_s": p.silence_s,
        "predicted_spl_db": predict_spl(art.scale.actual_dbfs + p.gain_db),
        "level_dbfs": art.scale.actual_dbfs,
        "burst_start_s": art.analysis.hit.start_s,
        "burst_end_s": art.analysis.hit.end_s,
        "predicted": art.analysis.metrics.to_json(),
        "predicted_burst": {
            "start_s": art.analysis.hit.start_s,
            "end_s": art.analysis.hit.end_s,
            "plateau_s": art.analysis.hit.plateau_s,
            "peak_env_dbfs": art.analysis.hit.peak_env_dbfs,
            "floor_env_dbfs": art.analysis.hit.floor_env_dbfs,
            "method": art.analysis.hit.method,
            "warnings": art.analysis.hit.warnings,
        },
        "expected_recordings": [
            format!("{}_umik.raw", art.step_id),
            format!("{}.wav", art.step_id),
        ],
        "fs": fs,
        "created": now,
        "updated": now,
    })
}

/// 预测表（控制台 + md 共用一份行）。
fn predicted_table(arts: &[FileArt]) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "  {:<28} {:>9} {:>9} {:>9} {:>10} {:>10}",
        "文件", "EDC20dB", "EDC50dB", "EDTms", "-25dB用时", "带内dBFS"
    ));
    for a in arts {
        let m = &a.analysis.metrics;
        lines.push(format!(
            "  {:<28} {:>9.2} {:>9.2} {:>9.1} {:>10.3} {:>10.1}",
            a.name(),
            m.edc20_db,
            m.edc50_db,
            m.edt_s * 1e3,
            m.t25_s,
            m.band_rms_dbfs
        ));
    }
    lines
}

/// 「明天怎么跑」的命令（measure 一次一个文件 + 一次 compare）。
fn tomorrow_commands(p: &NbdParams, arts: &[FileArt], rec_dir: &Path) -> Vec<String> {
    let mut v = Vec::new();
    for a in arts {
        v.push(format!(
            "khaen-sound measure --wav \"{}\" --out \"{}\" --tag {} --lead 1.5 --tail 1.5 --gain-db {:.1}",
            a.path.display(),
            rec_dir.display(),
            a.step_id,
            p.gain_db
        ));
    }
    v.push(format!(
        "khaen-sound lab nbd-compare --runsheet \"{}\" --dir \"{}\"",
        p.out_dir.join("runsheet.json").display(),
        rec_dir.display()
    ));
    v
}

/// 「khaen-sound lab nbd」：造 22 声道 WAV + 预测账本 + 明天怎么跑。
#[allow(clippy::too_many_lines)]
pub fn run(data_dir: &Path, rest: &[String]) -> Result<i32> {
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        outln!("{}", nbd_usage());
        return Ok(0);
    }
    let p = parse_params(data_dir, rest)?;
    let lp = LabParams::default();
    lp.validate()?;
    let fs = lp.fs;
    let n_total = p.n_total(fs);
    let band = CONTENT_BAND;

    outln!("lab nbd —— 多路独立内容同时播放（噪声突发衰减法）");
    outln!(
        "  方案 {}（{}）",
        p.scheme,
        match &p.src {
            SchemeSrc::BenchPlan => "bench 方案表，按 plant 现算 5x5 矩阵",
            SchemeSrc::Baseline => "不支援基线，F = I（不做任何滤波）",
            SchemeSrc::CoeffDir(_) => "外部系数目录",
        }
    );
    outln!("  plant 来源 {}", p.plants_dir.display());

    // ---- 1) plant（预测与 bench 方案求解都要）----
    let plants = load_allsum_plants(&p.plants_dir).with_context(|| {
        format!(
            "读 plant 失败（目录 {}）；nbd 的预测列必须有 plant：先跑 lab plant",
            p.plants_dir.display()
        )
    })?;
    let plant_len_s = plants.iter().map(Vec::len).max().unwrap_or(0) as f64 / fs;

    // ---- 2) 滤波器矩阵 ----
    let (filters, filters_ledger) = match &p.src {
        SchemeSrc::Baseline => (
            Filters::Identity,
            json!({
                "kind": "identity",
                "support": 0.0,
                "note": "F = I：五路内容直接送五只喇叭，完全不做滤波（对照基线）",
            }),
        ),
        SchemeSrc::CoeffDir(dir) => {
            let rows = read_coeff_dir(dir)?;
            let dims = Filters::Dense(rows.clone()).dense_dims();
            (
                Filters::Dense(rows),
                json!({
                    "kind": "coeff_dir",
                    "dir": dir.display().to_string(),
                    "dims": dims,
                    "note": "c_<source>_<speaker>.f64（lab design 的 coeff/ 口径）",
                }),
            )
        }
        SchemeSrc::BenchPlan => {
            let plan = find_plan(&p.scheme)
                .ok_or_else(|| anyhow!("内部错误：{} 不在 bench 方案表里", p.scheme))?;
            let rows = solve_bench_plan(plan, &lp, &plants)?;
            (
                Filters::Dense(rows),
                json!({
                    "kind": "bench_plan",
                    "id": plan.id,
                    "lookahead_ms": plan.lookahead_ms,
                    "weighting": match plan.weighting {
                        khaen_mimo_joint::Weighting::Global => "global",
                        khaen_mimo_joint::Weighting::PerLane => "per_lane",
                    },
                    "support": plan.support,
                    "disabled": plan.disabled,
                    "budget_db": plan.budget_db,
                    "note": "与 lab bench 同一份 make_cfg + Allocation（预测口径一致）",
                }),
            )
        }
    };
    let dims = filters.dense_dims();
    let lookahead = lp.lookahead_samples();
    outln!(
        "  内容 {CONTENT_CHANNELS} 路 / 带 {:.0}-{:.0} Hz / seed {} / 段 {:.2} + {:.2} + {:.2} = {:.2} s",
        band.0,
        band.1,
        p.seed,
        p.lead_s,
        p.burst_s,
        p.silence_s,
        p.total_s()
    );
    match dims {
        Some((rows, cols, taps)) => outln!(
            "  滤波矩阵 {rows}x{cols}，最长 {taps} 抽头（前视 {lookahead} 采样）；时基由匹配滤波逐文件实测"
        ),
        None => outln!("  滤波：F = I（不做任何滤波），行延迟全 0"),
    }
    outln!(
        "  plant 长度 {:.3} s（预测衰减只在这段长度内诚实）",
        plant_len_s
    );
    // 驱动尾必须装得下：conv 的尾巴（最长抽头 + 前视）落在衰减尾里；被 n_total 截断
    // 等于把衰减尾砍掉一截（看起来衰减更快），这是会静默出错的，必须拒绝。
    if let Some((_, _, taps)) = dims {
        let tail_n = taps.saturating_sub(1) + lookahead;
        let silence_n = p.silence_samples(fs);
        if silence_n < tail_n {
            bail!(
                "--silence-s {:.2} s 太短：最长滤波器 {taps} 抽头 + 前视 {lookahead} 采样，突发后还有 {:.3} s 驱动尾，会被文件长度截断（衰减尾被砍 -> 看起来衰减更快）。至少给 {:.2} s",
                p.silence_s,
                tail_n as f64 / fs,
                tail_n as f64 / fs + 0.05
            );
        }
    }

    // ---- 3) 内容 + 两个驱动 ----
    let contents = make_contents(&p, fs);
    let drives = assemble(&filters, &contents, n_total)?;
    let is_baseline = matches!(p.src, SchemeSrc::Baseline);
    let drives_base = if is_baseline {
        drives.clone()
    } else {
        assemble(&Filters::Identity, &contents, n_total)?
    };

    // ---- 4) 定标 ----
    let scale = level_scale(&drives, p.level_dbfs)?;
    let scale_base = level_scale(&drives_base, p.level_dbfs)?;
    outln!(
        "  定标：目标峰值 {:.2} dBFS，实际 {:.2} / {:.2} dBFS（回退 {:.2} dB）",
        p.level_dbfs,
        scale.actual_dbfs,
        scale_base.actual_dbfs,
        scale.backoff_db.max(scale_base.backoff_db)
    );

    // ---- 5) 声压自检（**写文件之前**，声压上限口径 口径）----
    let worst_peak = scale.actual_dbfs.max(scale_base.actual_dbfs);
    let spl = spl_gate(worst_peak, p.gain_db);
    outln!(
        "  声压自检：{:.2} dBFS + 增益 {:+.2} dB + 链路 {:.1} dB = 预测 {:.1} dB SPL（上限 {:.1}）",
        worst_peak,
        p.gain_db,
        CHAIN_GAIN_DB,
        spl.predicted_db,
        SPL_CEILING_DB
    );
    if !spl.ok {
        let msg = spl_refusal_text(worst_peak, p.gain_db, &spl);
        eprintln!("REFUSED  {msg}");
        eprintln!("         这不是时间窗问题：只能降 --gain-db（或降 --level-dbfs）后重跑。");
        return Ok(EXIT_SPL_CEILING);
    }
    let measured_peak_spl = worst_peak + p.gain_db + MEASURED_CHAIN_SPL_OFFSET;
    outln!(
        "             => 通过；按本轮实测链路 {:.1} dB 折算，实际峰值约 {:.1} dB SPL",
        MEASURED_CHAIN_SPL_OFFSET,
        measured_peak_spl
    );

    // ---- 5b) 信噪比闸门（信噪比闸门 判据，**写文件之前**）----
    // 口径与 crates/sound-tool/src/cli.rs 逐字一致：预测声压走 predict_spl（+131.9 dB 链路），
    // 底噪走 dBFS + 112.2 - 0.011。两个常数差 19.7 dB，所以这条判据相对「同一常数折算」
    // 偏乐观；下面同时打印实测链路口径的余量，供现场判断（判据本身不改，必须与 measure 同答案）。
    let noise_spl = noise_floor_spl(p.noise_floor_dbfs);
    let snr = stimulus_snr_db(spl.predicted_db, noise_spl);
    let real_snr = measured_peak_spl - noise_spl;
    outln!(
        "  信噪比自检：预测 {:.1} dB SPL - 底噪 {:.1} dB SPL（{:.1} dBFS）= {:.1} dB（判据 >= {:.0}）；按实测链路口径 {:.1} dB",
        spl.predicted_db,
        noise_spl,
        p.noise_floor_dbfs,
        snr,
        MIN_STIMULUS_SNR_DB,
        real_snr
    );
    if !stimulus_snr_ok(snr) {
        let need = p.gain_db + (MIN_STIMULUS_SNR_DB - snr);
        let msg = snr_refusal_text(spl.predicted_db, noise_spl, snr, p.gain_db, need);
        eprintln!("REFUSED  {msg}");
        eprintln!("         这不是时间窗问题：只能把 --gain-db 提上去（或降 --noise-floor-dbfs 除非现场确实更安静）后重跑。");
        return Ok(EXIT_SNR_LOW);
    }
    if real_snr < MIN_STIMULUS_SNR_DB {
        outln!(
            "            ⚠ 按实测链路口径只比底噪高 {:.1} dB（< {:.0}）：建议把 --gain-db 提到 {:+.1} 或更高",
            real_snr,
            MIN_STIMULUS_SNR_DB,
            p.gain_db + (MIN_STIMULUS_SNR_DB - real_snr)
        );
    }

    // ---- 6) 落盘（22 声道 WAV）----
    io::ensure_dir(&p.out_dir)?;
    // 匹配滤波用的内容参考（突发段）：预测与实测都靠它对齐时基
    let reference = content_reference(&contents, p.lead_samples(fs), p.burst_samples(fs))?;
    let scheme_id = format!("nbd_{}", sanitize(&p.scheme));
    let base_id = format!("nbd_{}", bench::BASELINE_ID);
    let write_one = |step_id: String,
                     role: &'static str,
                     drives: &[Vec<f64>],
                     scale: &LevelScale|
     -> Result<FileArt> {
        let path = p.out_dir.join(format!("{step_id}.wav"));
        write_wav(&path, drives, scale, fs, n_total)?;
        let (bytes, sha) = io::file_ref(&path);
        let mic = simulate_mic(drives, &plants, scale.g, n_total)?;
        let analysis =
            analyse_with_reference(&mic, &reference, fs, band, p.burst_s, DEFAULT_TARGET_DB)?;
        outln!(
            "  已写 {}（22 声道 / 24 bit / {:.0} Hz / {:.2} s；预测峰值 {:.2} dBFS）",
            path.display(),
            fs,
            n_total as f64 / fs,
            scale.actual_dbfs
        );
        Ok(FileArt {
            step_id,
            role,
            path,
            bytes,
            sha,
            scale: scale.clone(),
            analysis,
        })
    };
    let mut arts: Vec<FileArt> = Vec::new();
    if !is_baseline {
        arts.push(write_one(scheme_id, "support", &drives, &scale)?);
    }
    arts.push(write_one(base_id, "baseline", &drives_base, &scale_base)?);
    let rec_dir = p.out_dir.join("rec");

    // ---- 7) 预测表 ----
    outln!();
    outln!("  预测（plant 卷积仿真 → 45-230 Hz 带限 → 从突发结束起算；越小越好）：");
    for line in predicted_table(&arts) {
        outln!("{line}");
    }
    if arts.len() == 2 {
        let a = &arts[0].analysis.metrics;
        let b = &arts[1].analysis.metrics;
        outln!(
            "  Δ(支援 - 基线)：EDC20 {:+.2} dB，EDC50 {:+.2} dB，EDT {:+.1} ms（负值 = 支援更好）",
            a.edc20_db - b.edc20_db,
            a.edc50_db - b.edc50_db,
            (a.edt_s - b.edt_s) * 1e3
        );
    }

    // ---- 8) 预测可靠性告警 ----
    let mut notes: Vec<String> = Vec::new();
    let horizon_s = prediction_horizon_s(&filters, &plants, fs);
    for a in &arts {
        if a.analysis.metrics.t25_s > 0.8 * horizon_s {
            notes.push(format!(
                "{}：预测到的 -25 dB 用时 {:.3} s 已接近预测地平线 {:.3} s（驱动尾 + plant 长度），EDT 可能被截断——这只是预测的局限，实测不受影响",
                a.name(),
                a.analysis.metrics.t25_s,
                horizon_s
            ));
        }
        for w in &a.analysis.hit.warnings {
            notes.push(format!("{}：{}", a.name(), w));
        }
    }

    // ---- 9) runsheet（**按 scheme 合并**：同一个 --out 里多次运行不互相覆盖）----
    let created = report::now_string();
    let new_steps: Vec<Value> = arts
        .iter()
        .enumerate()
        .map(|(k, a)| step_json(k + 1, a, &p, fs, &created))
        .collect();
    let new_step_count = new_steps.len();
    let sheet = write_runsheet_merged(
        &p.out_dir,
        &RunsheetRun {
            scheme: &p.scheme,
            scheme_source: &filters_ledger,
            seed: p.seed,
            lead_s: p.lead_s,
            burst_s: p.burst_s,
            silence_s: p.silence_s,
            level_dbfs: worst_peak,
            play_gain_db: p.gain_db,
            predicted_spl_db: spl.predicted_db,
            noise_floor_dbfs: p.noise_floor_dbfs,
            noise_floor_spl_db: noise_spl,
            stimulus_snr_db: snr,
            measured_chain_snr_db: real_snr,
            now: created.clone(),
        },
        new_steps,
    )?;
    let runsheet_path = sheet.path.clone();
    if let Some((_, warn)) = &sheet.rebuilt {
        // 备份重建必须留下痕迹：进 notes（控制台 ⚠ + nbd.json + nbd.md 告警段），
        // 不能只在屏幕上一闪而过。
        notes.push(warn.clone());
    }

    let nbd_json = json!({
        "schema": "khaen-sound-lab/nbd/v1",
        "kind": "nbd_generation",
        "created": created,
        "host": report::hostname(),
        "scheme": p.scheme,
        "scheme_source": filters_ledger,
        "plants_dir": p.plants_dir.display().to_string(),
        "plant_len_s": plant_len_s,
        "params": {
            "fs": fs,
            "n_total": n_total,
            "lead_s": p.lead_s,
            "burst_s": p.burst_s,
            "silence_s": p.silence_s,
            "burst_start_s": p.burst_start_s(),
            "burst_end_s": p.burst_end_s(),
            "content_channels": CONTENT_CHANNELS,
            "seed": p.seed,
            "content_seeds": (0..CONTENT_CHANNELS).map(|i| content_seed(p.seed, i)).collect::<Vec<_>>(),
            "content_band_hz": [band.0, band.1],
            "content_fade_ms": FADE_MS,
            "level_dbfs": p.level_dbfs,
            "play_gain_db": p.gain_db,
            "lanes": LANE_PHYS,
            "timebase": "匹配滤波逐文件实测（滤波器群延迟不裁剪，由对齐吸收）",
            "assemble": "drive_j[t] = sum_i conv(content_i, F[j][i])[t + delay_j]",
        },
        "spl": {
            "chain_gain_db": CHAIN_GAIN_DB,
            "measured_chain_offset_db": MEASURED_CHAIN_SPL_OFFSET,
            "measured_chain_gap_db": CHAIN_GAIN_DB - MEASURED_CHAIN_SPL_OFFSET,
            "ceiling_db": SPL_CEILING_DB,
            "predicted_db": spl.predicted_db,
            "measured_estimate_db": worst_peak + p.gain_db + MEASURED_CHAIN_SPL_OFFSET,
            "suggested_gain_db": spl.suggested_gain_db,
            "ok": spl.ok,
            "noise_floor_dbfs": p.noise_floor_dbfs,
            "noise_floor_spl_db": noise_spl,
            "stimulus_snr_db": snr,
            "min_stimulus_snr_db": MIN_STIMULUS_SNR_DB,
            "measured_chain_snr_db": real_snr,
            "snr_ok": stimulus_snr_ok(snr),
        },
        "files": arts.iter().map(|a| json!({
            "step": a.step_id,
            "role": a.role,
            "path": a.path.display().to_string(),
            "name": a.name(),
            "channels": N_CHANNELS,
            "bits": 24,
            "fs": fs,
            "samples": n_total,
            "seconds": n_total as f64 / fs,
            "bytes": a.bytes,
            "sha256": a.sha,
            "pre_peak": a.scale.pre_peak,
            "target_dbfs": a.scale.target_dbfs,
            "level_dbfs": a.scale.actual_dbfs,
            "backoff_db": a.scale.backoff_db,
            "lane_peak_dbfs": a.scale.lane_peak_dbfs,
            "predicted": a.analysis.metrics.to_json(),
            "predicted_burst": {
                "start_s": a.analysis.hit.start_s,
                "end_s": a.analysis.hit.end_s,
                "plateau_s": a.analysis.hit.plateau_s,
                "peak_env_dbfs": a.analysis.hit.peak_env_dbfs,
                "floor_env_dbfs": a.analysis.hit.floor_env_dbfs,
            },
        })).collect::<Vec<_>>(),
        "prediction_horizon_s": horizon_s,
        "notes": notes,
        "exit_code_hint": {
            "0": "两个文件都写出来了",
            "2": "用法/参数错误",
            "6": "预测声压 > 80 dB SPL（未写文件）",
            "8": "预测声压 - 底噪 < 12 dB（信噪比不足，未写文件）",
        },
    });
    io::write_text(
        p.out_dir.join("nbd.json"),
        &serde_json::to_string_pretty(&nbd_json)?,
    )?;

    // ---- 10) md（Markdown 正文不写反引号，避免与 shell 引号打架）----
    let mut md = String::new();
    md.push_str("# lab nbd —— 多路独立内容同时播放（噪声突发衰减法）\n\n");
    md.push_str(
        "> 口径：预测是 plant 卷积仿真（离线），实测要明天真机录；本命令只落盘、不出声。\n\n",
    );
    md.push_str(&format!(
        "- 方案：{}（{}）\n",
        p.scheme,
        nbd_json["scheme_source"]["kind"].as_str().unwrap_or("?")
    ));
    md.push_str(&format!(
        "- plant：{}（最长 {:.3} s）\n",
        p.plants_dir.display(),
        plant_len_s
    ));
    md.push_str(&format!(
        "- 段结构：前导 {:.2} s + 突发 {:.2} s + 衰减尾 {:.2} s = {:.2} s；{CONTENT_CHANNELS} 路带限噪声（{:.0}-{:.0} Hz，seed {}）\n",
        p.lead_s, p.burst_s, p.silence_s, p.total_s(), band.0, band.1, p.seed
    ));
    md.push_str(&format!(
        "- 定标：{:.2} dBFS；播放增益 {:+.1} dB => 预测 {:.1} dB SPL（上限 {:.0}），比底噪 {:.1} dB SPL（{:.1} dBFS）高 {:.1} dB（判据 >= {:.0}）\n",
        worst_peak,
        p.gain_db,
        spl.predicted_db,
        SPL_CEILING_DB,
        noise_spl,
        p.noise_floor_dbfs,
        snr,
        MIN_STIMULUS_SNR_DB
    ));
    md.push_str(&format!(
        "- runsheet（按 scheme 合并）：{}；本次 {} 步，合并后共 {} 步（{}）\n",
        sheet.path.display(),
        new_step_count,
        sheet.total_steps,
        sheet.schemes.join(", ")
    ));
    md.push_str("\n## 预测（plant 卷积仿真）\n\n");
    for line in predicted_table(&arts) {
        md.push_str(&line);
        md.push('\n');
    }
    md.push('\n');
    if arts.len() == 2 {
        let a = &arts[0].analysis.metrics;
        let b = &arts[1].analysis.metrics;
        md.push_str(&format!(
            "Δ(支援 - 基线)：EDC20 {:+.2} dB，EDC50 {:+.2} dB，EDT {:+.1} ms（负值 = 支援更好）。\n\n",
            a.edc20_db - b.edc20_db,
            a.edc50_db - b.edc50_db,
            (a.edt_s - b.edt_s) * 1e3
        ));
    }
    md.push_str("## 明天真机怎么跑\n\n");
    for line in tomorrow_commands(&p, &arts, &rec_dir) {
        md.push_str("    ");
        md.push_str(&line);
        md.push('\n');
    }
    md.push_str(
        "\n录音放进 rec/（khaen-sound measure 会写 <tag>_umik.raw）；跑完最后一条看三列对照。\n",
    );
    if !notes.is_empty() {
        md.push_str("\n## 告警\n\n");
        for n in &notes {
            md.push_str(&format!("- {n}\n"));
        }
    }
    io::write_text(p.out_dir.join("nbd.md"), &md)?;

    // ---- 11) 收尾打印 ----
    outln!();
    outln!(
        "  已写 {}（本次 {} 步；合并后共 {} 步：{}）",
        runsheet_path.display(),
        new_step_count,
        sheet.total_steps,
        sheet.schemes.join(", ")
    );
    outln!("  已写 {}", p.out_dir.join("nbd.json").display());
    outln!("  已写 {}", p.out_dir.join("nbd.md").display());
    for n in &notes {
        outln!("  ⚠ {n}");
    }
    outln!();
    outln!("  明天真机（窗口内、khaen-sound gate 退出码 0 之后）：");
    for line in tomorrow_commands(&p, &arts, &rec_dir) {
        outln!("    {line}");
    }
    outln!();
    outln!("  本命令只落盘，没有触发任何播放；要出声请自己过 khaen-sound 的 gate。");
    Ok(0)
}

// ---------------------------------------------------------------- 子命令：nbd-compare

/// 在目录里找某步骤的录音：.wav / .raw / .f64，名字里含步骤 id，且不是 MOTU 输出。
///
/// measure 会同时写 <tag>_umik.raw（麦克风）与 <tag>_motu.raw（22 声道输出）；
/// 后者当录音读进来会得到完全错误的数（mic 永远只有 1-2 声道），必须排除。
fn find_recording(dir: &Path, step: &str) -> Option<PathBuf> {
    const EXTS: [&str; 3] = ["wav", "raw", "f64"];
    let mut cands: Vec<(u8, u8, PathBuf)> = Vec::new();
    for e in std::fs::read_dir(dir).ok()?.filter_map(|e| e.ok()) {
        let path = e.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.contains("motu") {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let Some(rank_ext) = EXTS.iter().position(|x| *x == ext) else {
            continue;
        };
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let rank = if stem.eq_ignore_ascii_case(step) {
            0u8
        } else if lower.contains("umik") && lower.contains(step) {
            1
        } else if lower.contains(step) {
            2
        } else {
            continue;
        };
        cands.push((rank, rank_ext as u8, path));
    }
    cands.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)).then_with(|| a.2.cmp(&b.2)));
    cands.into_iter().next().map(|t| t.2)
}

/// 读麦克风录音：22 声道 WAV 会被拒绝（它是播放文件，不是录音）。
fn read_recording(path: &Path) -> Result<Vec<f64>> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "wav" => {
            let w = io::read_wav_mono(path)?;
            if w.channels > 2 {
                bail!(
                    "{} 是 {} 声道 WAV（像是 22 声道播放文件），不是麦克风录音：拿它当录音会得到完全错误的数。请指向 measure 的 <tag>_umik.raw",
                    path.display(),
                    w.channels
                );
            }
            Ok(w.mono)
        }
        "raw" => io::read_umik_mono(path),
        "f64" => io::read_f64(path),
        other => bail!(
            "{}：不支持的录音格式 .{}（支持 .wav / .raw(UMIK S24_3LE) / .f64）",
            path.display(),
            other
        ),
    }
}

/// 一个步骤的对照行（预测 / 实测 / 差）。
struct Row {
    step: String,
    role: String,
    status: &'static str,
    status_text: String,
    pred: Option<TailMetrics>,
    meas: Option<TailMetrics>,
    path: Option<PathBuf>,
    warnings: Vec<String>,
}

impl Row {
    fn delta<F: Fn(&TailMetrics, &TailMetrics) -> f64>(&self, f: F) -> Option<f64> {
        match (&self.pred, &self.meas) {
            (Some(p), Some(m)) => Some(f(p, m)),
            _ => None,
        }
    }
    fn d20(&self) -> Option<f64> {
        self.delta(|p, m| m.edc20_db - p.edc20_db)
    }
    fn d50(&self) -> Option<f64> {
        self.delta(|p, m| m.edc50_db - p.edc50_db)
    }
    fn dedt(&self) -> Option<f64> {
        self.delta(|p, m| (m.edt_s - p.edt_s) * 1e3)
    }
    fn json(&self) -> Value {
        json!({
            "scheme": self.step,
            "role": self.role,
            "status": self.status,
            "status_text": self.status_text,
            "recording": self.path.as_ref().map(|p| p.display().to_string()),
            "predicted": self.pred.as_ref().map(TailMetrics::to_json),
            "measured": self.meas.as_ref().map(TailMetrics::to_json),
            "delta_edc20_db": self.d20(),
            "delta_edc50_db": self.d50(),
            "delta_edt_ms": self.dedt(),
            "warnings": self.warnings,
        })
    }
}

/// Δ 三元组（该 scheme − 基线）：EDC20 / EDC50（dB）与 EDT（ms）。
#[derive(Clone, Copy, Debug, PartialEq)]
struct Delta3 {
    edc20_db: f64,
    edc50_db: f64,
    edt_ms: f64,
}

impl Delta3 {
    /// a − b。EDC 越负越好、EDT 越短越好 ⇒ **负值 = a 更好**。
    fn between(a: &TailMetrics, b: &TailMetrics) -> Delta3 {
        Delta3 {
            edc20_db: a.edc20_db - b.edc20_db,
            edc50_db: a.edc50_db - b.edc50_db,
            edt_ms: (a.edt_s - b.edt_s) * 1e3,
        }
    }
    fn json(self) -> Value {
        json!({
            "edc20_db": self.edc20_db,
            "edc50_db": self.edc50_db,
            "edt_ms": self.edt_ms,
        })
    }
    fn text(self) -> String {
        format!(
            "EDC20 {:+.2} dB，EDC50 {:+.2} dB，EDT {:+.1} ms",
            self.edc20_db, self.edc50_db, self.edt_ms
        )
    }
}

/// runsheet 里没有基线步骤时 Δ 的唯一诚实答案（**不是 0**，0 会被读成「一样好」）。
const NO_BASELINE_STEP: &str = "runsheet 里没有 baseline 步（Δ 无从算）";

/// 一个 scheme 相对基线的 Δ（预测 / 实测各一组；缺哪边就标 NOT_RUN）。
struct SchemeDelta {
    scheme: String,
    /// 基线步骤 id（没有基线步时为 None）。
    baseline: Option<String>,
    predicted: Option<Delta3>,
    measured: Option<Delta3>,
    /// 预测列算不了的原因（NOT_RUN 的说明）。
    predicted_why: Option<&'static str>,
    /// 实测列算不了的原因（NOT_RUN 的说明）。
    measured_why: Option<&'static str>,
}

/// 逐 scheme 算 Δ(该 scheme − 基线)。
///
/// 基线 = rows 里 role == "baseline" 的那一行：合并后的 runsheet 里也只有**一个**
/// 基线步骤（任何一次运行都会重写 baseline-nosupport 那个 WAV 和它的条目）。
/// 基线缺失或没录到 ⇒ 这一列只能是 NOT_RUN，绝不能给 0。
fn scheme_deltas(rows: &[Row]) -> Vec<SchemeDelta> {
    let baseline = rows.iter().find(|r| r.role == "baseline");
    let mut out: Vec<SchemeDelta> = Vec::new();
    for r in rows.iter().filter(|r| r.role != "baseline") {
        let (predicted, predicted_why) = match (baseline, &r.pred) {
            (None, _) => (None, Some(NO_BASELINE_STEP)),
            (_, None) => (None, Some("该步骤没有预测值（老 runsheet？）")),
            (Some(b), Some(p)) => match &b.pred {
                Some(bp) => (Some(Delta3::between(p, bp)), None),
                None => (None, Some("baseline 步没有预测值（老 runsheet？）")),
            },
        };
        let (measured, measured_why) = match (baseline, &r.meas) {
            (None, _) => (None, Some(NO_BASELINE_STEP)),
            (_, None) => (None, Some("该步骤缺录音")),
            (Some(b), Some(m)) => match &b.meas {
                Some(bm) => (Some(Delta3::between(m, bm)), None),
                None => (None, Some("baseline 缺录音")),
            },
        };
        out.push(SchemeDelta {
            scheme: r.step.clone(),
            baseline: baseline.map(|b| b.step.clone()),
            predicted,
            measured,
            predicted_why,
            measured_why,
        });
    }
    out
}

/// Δ 行的文本：**这一份就是屏幕上打出来的**，也原样进 nbd_compare.json 的 delta_lines
/// （所以「Δ 行到底写了什么」有落盘证据，不用靠肉眼看屏）。
fn delta_text_lines(deltas: &[SchemeDelta]) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    if deltas.is_empty() {
        lines.push(
            "  Δ(各 scheme - baseline)：runsheet 里只有基线步骤，没有可比的 scheme（先跑一个支援 scheme）"
                .to_string(),
        );
        return lines;
    }
    let base = deltas
        .iter()
        .find_map(|d| d.baseline.clone())
        .unwrap_or_else(|| format!("nbd_{}", bench::BASELINE_ID));
    lines.push(format!(
        "  Δ(各 scheme - {base})（负值 = 比不做更好；NOT_RUN = 缺录音/缺基线，不是 0）："
    ));
    for d in deltas {
        match d.measured {
            Some(v) => lines.push(format!("    {:<24} 实测：{}", d.scheme, v.text())),
            None => lines.push(format!(
                "    {:<24} 实测：NOT_RUN（{}）",
                d.scheme,
                d.measured_why.unwrap_or("缺录音")
            )),
        }
        match d.predicted {
            Some(v) => lines.push(format!("    {:<24} 预测：{}", d.scheme, v.text())),
            None => lines.push(format!(
                "    {:<24} 预测：NOT_RUN（{}）",
                d.scheme,
                d.predicted_why.unwrap_or("缺预测值")
            )),
        }
    }
    lines
}

/// 一个 scheme 的 Δ → JSON（measured 为 null + measured_status = NOT_RUN，**不写 0**）。
fn scheme_delta_json(d: &SchemeDelta) -> Value {
    json!({
        "scheme": d.scheme,
        "vs": d.baseline,
        "predicted": d.predicted.map(Delta3::json),
        "predicted_status": if d.predicted.is_some() { "OK" } else { "NOT_RUN" },
        "predicted_note": d.predicted_why,
        "measured": d.measured.map(Delta3::json),
        "measured_status": if d.measured.is_some() { "OK" } else { "NOT_RUN" },
        "measured_note": d.measured_why,
        "note": "Δ = 该 scheme - baseline；EDC 越负越好、EDT 越短越好，所以负值 = 该 scheme 更好",
    })
}

/// Option<f64> → 定宽文本（None 打短横线）。
fn fmt_opt(v: Option<f64>, decimals: usize, signed: bool) -> String {
    match v {
        Some(x) => {
            if signed {
                format!("{x:+.*}", decimals)
            } else {
                format!("{x:.*}", decimals)
            }
        }
        None => "-".to_string(),
    }
}

/// 「khaen-sound lab nbd-compare」：读 runsheet + 同名录音，出三列对照。
#[allow(clippy::too_many_lines)]
pub fn compare(data_dir: &Path, rest: &[String]) -> Result<i32> {
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        outln!("{}", compare_usage());
        return Ok(0);
    }
    let runsheet_path = match strict_str(rest, "--runsheet")? {
        Some(v) if !v.is_empty() => io::resolve(&v),
        _ => data_dir.join("nbd").join("runsheet.json"),
    };
    let rec_dir = match strict_str(rest, "--dir")? {
        Some(v) if !v.is_empty() => io::resolve(&v),
        _ => runsheet_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| data_dir.to_path_buf()),
    };
    let at_override = strict_f64(rest, "--at-s")?;
    let sheet: Value = serde_json::from_str(
        &io::read_text(&runsheet_path)
            .with_context(|| format!("读 runsheet {}", runsheet_path.display()))?,
    )
    .with_context(|| format!("解析 {}", runsheet_path.display()))?;
    if sheet.get("kind").and_then(Value::as_str) != Some("nbd_runsheet") {
        bail!(
            "{} 不是 nbd 的 runsheet（kind={:?}）：nbd-compare 只认 lab nbd 写的 runsheet.json",
            runsheet_path.display(),
            sheet.get("kind").and_then(Value::as_str)
        );
    }
    let lp = LabParams::default();
    let fs = lp.fs;
    let burst_s = sheet
        .get("burst_s")
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_BURST_S);
    let band = sheet
        .get("analysis")
        .and_then(|a| a.get("band_hz"))
        .and_then(Value::as_array)
        .and_then(|a| {
            let lo = a.first().and_then(Value::as_f64)?;
            let hi = a.get(1).and_then(Value::as_f64)?;
            Some((lo, hi))
        })
        .unwrap_or(CONTENT_BAND);
    let steps = sheet
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if steps.is_empty() {
        bail!("runsheet 里没有 steps：{}", runsheet_path.display());
    }
    // v2 的 schemes 列表；老 runsheet 没有这一项 ⇒ 退回按 steps 逐个列（不改 v1 口径）
    let sheet_schemes: Vec<String> = sheet
        .get("schemes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            steps
                .iter()
                .filter_map(|s| s.get("scheme").and_then(Value::as_str).map(str::to_string))
                .collect()
        });
    outln!("NBD 实测对比");
    outln!("  runsheet = {}", runsheet_path.display());
    outln!("  录音目录 = {}", rec_dir.display());
    if sheet_schemes.len() > 1 {
        outln!(
            "  合并的 runsheet：{} 步（{}），逐 scheme 给 Δ(该 scheme - baseline)",
            sheet_schemes.len(),
            sheet_schemes.join(", ")
        );
    }
    outln!(
        "  口径：{:.0}-{:.0} Hz 带限 + Schroeder 反向积分，从突发终点起算；EDC20/50 为负值（越负衰减越快），EDT 越短越好。",
        band.0,
        band.1
    );
    outln!();

    // 匹配滤波参考：内容由 seed 完全决定，能按 runsheet 逐位重算。
    // 合并后的 runsheet 里各 scheme 的 seed/段结构可以不同 ⇒ **按每个 step 自己那份**重建，
    // 并按 (seed, lead_s, burst_s) 缓存（缺 seed 的老 runsheet 退回功率法）。
    let mut ref_cache: HashMap<(u64, u64, u64), Option<Vec<f64>>> = HashMap::new();
    let mut warned_no_ref = false;
    let mut rows: Vec<Row> = Vec::new();
    for st in steps.iter() {
        let step = st
            .get("scheme")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        let role = st
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        let pred = st.get("predicted").and_then(json_to_tail);
        let Some(path) = find_recording(&rec_dir, &step) else {
            rows.push(Row {
                step,
                role,
                status: "NOT_RUN",
                status_text: "缺录音".to_string(),
                pred,
                meas: None,
                path: None,
                warnings: Vec::new(),
            });
            continue;
        };
        let x = match read_recording(&path) {
            Ok(v) => v,
            Err(e) => {
                rows.push(Row {
                    step,
                    role,
                    status: "REJECTED",
                    status_text: format!("{e:#}"),
                    pred,
                    meas: None,
                    path: Some(path),
                    warnings: Vec::new(),
                });
                continue;
            }
        };
        // 这一条自己的段结构（合并后各 scheme 可以不同：换了 --burst-s 再跑也认）
        let step_burst_s = st.get("burst_s").and_then(Value::as_f64).unwrap_or(burst_s);
        let reference = step_reference(&sheet, st, fs, &mut ref_cache);
        if reference.is_none() && !warned_no_ref {
            outln!(
                "  ⚠ runsheet 里没有 seed/段结构：改用累积能量法定位突发（起点精度降到几十 ms）"
            );
            warned_no_ref = true;
        }
        let analysis = match (at_override, reference.as_deref()) {
            (Some(at_s), _) => {
                let bl = band_limit(&x, fs, band);
                detect_burst(&bl, fs, step_burst_s).and_then(|hit| {
                    tail_metrics_bandlimited(&bl, fs, at_s, DEFAULT_TARGET_DB)
                        .map(|metrics| RecordingAnalysis { hit, metrics })
                })
            }
            (None, Some(rb)) => {
                analyse_with_reference(&x, rb, fs, band, step_burst_s, DEFAULT_TARGET_DB)
            }
            (None, None) => analyse_recording(&x, fs, step_burst_s, band, DEFAULT_TARGET_DB),
        };
        match analysis {
            Ok(a) => {
                let mut warnings = a.hit.warnings.clone();
                if pred.is_none() {
                    warnings.push("runsheet 里没有该步骤的预测值（老 runsheet？）".to_string());
                }
                rows.push(Row {
                    step,
                    role,
                    status: "OK",
                    status_text: format!(
                        "突发 {:.2}->{:.2} s（{}，平台 {:.2} s）",
                        a.hit.start_s, a.hit.end_s, a.hit.method, a.hit.plateau_s
                    ),
                    pred,
                    meas: Some(a.metrics),
                    path: Some(path),
                    warnings,
                });
            }
            Err(e) => {
                rows.push(Row {
                    step,
                    role,
                    status: "REJECTED",
                    status_text: format!("{e:#}"),
                    pred,
                    meas: None,
                    path: Some(path),
                    warnings: Vec::new(),
                });
            }
        }
    }

    // ---- 打印三列表 ----
    outln!(
        "  {:<24} {:>11} {:>11} {:>8} {:>11} {:>11} {:>8} {:>10} {:>10} {:>8}  状态",
        "步骤",
        "预测EDC20",
        "实测EDC20",
        "差dB",
        "预测EDC50",
        "实测EDC50",
        "差dB",
        "预测EDTms",
        "实测EDTms",
        "差ms"
    );
    let mut measured = 0usize;
    for r in &rows {
        let p20 = r.pred.as_ref().map(|m| m.edc20_db);
        let m20 = r.meas.as_ref().map(|m| m.edc20_db);
        let p50 = r.pred.as_ref().map(|m| m.edc50_db);
        let m50 = r.meas.as_ref().map(|m| m.edc50_db);
        let pedt = r.pred.as_ref().map(|m| m.edt_s * 1e3);
        let medt = r.meas.as_ref().map(|m| m.edt_s * 1e3);
        if r.status == "OK" {
            measured += 1;
        }
        outln!(
            "  {:<24} {:>11} {:>11} {:>8} {:>11} {:>11} {:>8} {:>10} {:>10} {:>8}  {}",
            r.step,
            fmt_opt(p20, 2, false),
            fmt_opt(m20, 2, false),
            fmt_opt(r.d20(), 2, true),
            fmt_opt(p50, 2, false),
            fmt_opt(m50, 2, false),
            fmt_opt(r.d50(), 2, true),
            fmt_opt(pedt, 1, false),
            fmt_opt(medt, 1, false),
            fmt_opt(r.dedt(), 1, true),
            match r.status {
                "OK" => "OK".to_string(),
                "NOT_RUN" => format!("NOT_RUN：{}", r.status_text),
                _ => format!("拒绝：{}", r.status_text),
            }
        );
    }

    // ---- 逐 scheme 的 Δ（该 scheme − baseline：「比不做强多少」）----
    let deltas = scheme_deltas(&rows);
    let delta_lines = delta_text_lines(&deltas);
    outln!();
    for line in &delta_lines {
        outln!("{line}");
    }
    // 兼容 v1 的键（只有一个支援 scheme 时与旧输出等价）：support_vs_baseline = 第一个 scheme 的 Δ。
    // 两边都算不了（比如 runsheet 里根本没有基线步）时保持 null——与 v1 的「没有这一对就是 null」一致，
    // 绝不写成一个全是 0 的对象。
    let delta_json = deltas
        .first()
        .filter(|d| d.predicted.is_some() || d.measured.is_some())
        .map_or(Value::Null, scheme_delta_json);

    // ---- 告警 ----
    let mut all_warn: Vec<String> = Vec::new();
    for r in &rows {
        for w in &r.warnings {
            all_warn.push(format!("{}：{}", r.step, w));
        }
    }
    if !all_warn.is_empty() {
        outln!();
        for w in &all_warn {
            outln!("  ⚠ {w}");
        }
    }

    // ---- 落盘 ----
    io::ensure_dir(&rec_dir)?;
    let out = rec_dir.join("nbd_compare.json");
    io::write_text(
        &out,
        &serde_json::to_string_pretty(&json!({
            "kind": "nbd_measured_vs_predicted",
            "created": report::now_string(),
            "runsheet": runsheet_path.display().to_string(),
            "recordings": rec_dir.display().to_string(),
            "analysis": {
                "band_hz": [band.0, band.1],
                "burst_s": burst_s,
                "at_override_s": at_override,
                "edc_source": "metrics::edc_at（idx=0，分母=终点能量）",
                "edt": "-5 -> -25 dB 斜率外推 60 dB（同 khaen-sound decay）",
            },
            "steps_total": rows.len(),
            "steps_measured": measured,
            "schemes": sheet_schemes,
            "rows": rows.iter().map(Row::json).collect::<Vec<_>>(),
            "scheme_deltas": deltas.iter().map(scheme_delta_json).collect::<Vec<_>>(),
            "delta_lines": delta_lines,
            "support_vs_baseline": delta_json,
        }))?,
    )?;
    outln!();
    outln!(
        "  实测 {measured}/{} 步；已写 {}",
        rows.len(),
        out.display()
    );
    outln!("  （没有录音的步骤不算测到：缺录音/被拒都不能当成功。）");
    Ok(if measured == rows.len() {
        0
    } else if measured == 0 {
        EXIT_NONE_MEASURED
    } else {
        EXIT_PARTIAL
    })
}

/// runsheet 里的 predicted → [TailMetrics]（预测与实测走同一个结构，表格才能并排）。
fn json_to_tail(v: &Value) -> Option<TailMetrics> {
    Some(TailMetrics {
        at_s: v.get("at_s")?.as_f64()?,
        edc20_db: v.get("edc20_db")?.as_f64()?,
        edc50_db: v.get("edc50_db")?.as_f64()?,
        edt_s: v.get("edt_s")?.as_f64()?,
        t5_s: v.get("t5_s").and_then(Value::as_f64).unwrap_or(0.0),
        t25_s: v.get("t25_s").and_then(Value::as_f64).unwrap_or(0.0),
        t30_s: v.get("t30_s").and_then(Value::as_f64).unwrap_or(0.0),
        band_rms_dbfs: v
            .get("band_rms_dbfs")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        band_spl_db: v.get("band_spl_db").and_then(Value::as_f64).unwrap_or(0.0),
    })
}

/// 从 (seed, 段结构) 重建匹配滤波参考（突发段）。
///
/// 内容由 seed 完全决定，所以重算出来的参考与当初造 WAV 时逐位相同——这也是为什么
/// runsheet 必须记 seed 与段结构：不记就意味着对比时只能退回功率法（起点精度几十 ms）。
/// 参考只取决于 [lead, lead+burst) 这一段，所以 silence_s 用默认值不影响结果。
fn reference_from_parts(seed: u64, lead_s: f64, burst_s: f64, fs: f64) -> Option<Vec<f64>> {
    if !(burst_s.is_finite() && burst_s > 0.0) || !(lead_s.is_finite() && lead_s >= 0.0) {
        return None;
    }
    let p = NbdParams {
        scheme: String::new(),
        src: SchemeSrc::Baseline,
        plants_dir: PathBuf::new(),
        out_dir: PathBuf::new(),
        lead_s,
        burst_s,
        silence_s: DEFAULT_SILENCE_S,
        gain_db: DEFAULT_GAIN_DB,
        level_dbfs: DEFAULT_LEVEL_DBFS,
        noise_floor_dbfs: DEFAULT_NOISE_FLOOR_DBFS,
        seed,
        content_channels: CONTENT_CHANNELS,
    };
    let contents = make_contents(&p, fs);
    content_reference(&contents, p.lead_samples(fs), p.burst_samples(fs)).ok()
}

/// 某个步骤的匹配滤波参考。
///
/// 合并后的 runsheet 里各 scheme 的 seed / 段结构可以不同（明天窗口是「先 joint 后
/// baseline」两次运行，换 seed 重跑也允许），所以**按步骤自己那份**重建；步骤里缺字段
/// 时用顶层补（v1 老 runsheet 只有顶层）。按 (seed, lead_s, burst_s) 缓存，多个步骤
/// 共用同一个 seed 时只算一次。
fn step_reference(
    sheet: &Value,
    step: &Value,
    fs: f64,
    cache: &mut HashMap<(u64, u64, u64), Option<Vec<f64>>>,
) -> Option<Vec<f64>> {
    let Some(seed) = step.get("seed").and_then(Value::as_u64) else {
        // v1 老 runsheet：步骤里没有 seed/段结构，只能整份用顶层那份
        return runsheet_reference(sheet, fs);
    };
    let pick = |k: &str| {
        step.get(k)
            .and_then(Value::as_f64)
            .or_else(|| sheet.get(k).and_then(Value::as_f64))
    };
    let lead_s = pick("lead_s").unwrap_or(DEFAULT_LEAD_S);
    let burst_s = pick("burst_s")?;
    let key = (seed, lead_s.to_bits(), burst_s.to_bits());
    cache
        .entry(key)
        .or_insert_with(|| reference_from_parts(seed, lead_s, burst_s, fs))
        .clone()
}

/// 顶层 seed/段结构 → 参考（v1 runsheet 与老测试的唯一入口）。
fn runsheet_reference(sheet: &Value, fs: f64) -> Option<Vec<f64>> {
    let seed = sheet.get("seed")?.as_u64()?;
    let lead_s = sheet
        .get("lead_s")
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_LEAD_S);
    let burst_s = sheet.get("burst_s").and_then(Value::as_f64)?;
    reference_from_parts(seed, lead_s, burst_s, fs)
}

// ---------------------------------------------------------------- 测试

#[cfg(test)]
mod tests {
    use super::*;

    // ---- 测试小工具 ----

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("khaen_nbd_test_{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("建测试目录");
        d
    }

    fn small_params(src: SchemeSrc, scheme: &str, out: &Path, plants: &Path) -> NbdParams {
        NbdParams {
            scheme: scheme.to_string(),
            src,
            plants_dir: plants.to_path_buf(),
            out_dir: out.to_path_buf(),
            lead_s: 0.1,
            burst_s: 0.4,
            silence_s: 0.7,
            gain_db: DEFAULT_GAIN_DB,
            level_dbfs: DEFAULT_LEVEL_DBFS,
            noise_floor_dbfs: DEFAULT_NOISE_FLOOR_DBFS,
            seed: 12_345,
            content_channels: CONTENT_CHANNELS,
        }
    }

    /// 合成 plant：5 条衰减不同的指数模态响应（不碰设备、可复现）。
    fn synthetic_plants(fs: f64, n: usize) -> Vec<Vec<f64>> {
        (0..CONTENT_CHANNELS)
            .map(|j| {
                let tau = 0.05 + 0.02 * j as f64;
                let f0 = 55.0 + 12.0 * j as f64;
                (0..n)
                    .map(|i| {
                        let t = i as f64 / fs;
                        (-t / tau).exp() * (2.0 * PI * f0 * t).sin() / (1.0 + j as f64)
                    })
                    .collect()
            })
            .collect()
    }

    fn write_plants(dir: &Path, plants: &[Vec<f64>]) {
        std::fs::create_dir_all(dir).expect("建 plant 目录");
        for (j, p) in plants.iter().enumerate() {
            io::write_f64(dir.join(format!("plant_{j}.f64")), p).expect("写 plant");
        }
    }

    /// 归一化互相关的最大值（FFT）：max over |lag| <= max_lag of |sum a[t]b[t+lag]| / sqrt(Ea·Eb)。
    fn norm_xcorr_max(a: &[f64], b: &[f64], max_lag: usize) -> f64 {
        let n = next_pow2(a.len() + b.len() - 1);
        let fft = Fft::new(n);
        let mut x = fft.forward_real(a);
        let y = fft.forward_real(b);
        for k in 0..n {
            x[k] *= y[k].conj();
        }
        fft.inverse(&mut x);
        let ea: f64 = a.iter().map(|v| v * v).sum();
        let eb: f64 = b.iter().map(|v| v * v).sum();
        let denom = (ea * eb).sqrt().max(1e-300);
        let mut peak = 0.0f64;
        for lag in 0..=max_lag.min(n - 1) {
            peak = peak.max((x[lag].re / denom).abs());
            if lag > 0 {
                peak = peak.max((x[n - lag].re / denom).abs());
            }
        }
        peak
    }

    /// 同 synthetic_nbd，但一起返回突发段的参考（用来考匹配滤波对齐）。
    fn synthetic_nbd_with_ref(
        fs: f64,
        lead_s: f64,
        burst_s: f64,
        tail_s: f64,
        rt_s: f64,
        seed: u64,
    ) -> (Vec<f64>, Vec<f64>) {
        let lead = (lead_s * fs).round() as usize;
        let burst = (burst_s * fs).round() as usize;
        let tail = (tail_s * fs).round() as usize;
        let n = lead + burst + tail;
        let noise = band_limited_noise(burst + tail, seed, CONTENT_BAND, fs);
        let rms = (noise.iter().map(|v| v * v).sum::<f64>() / noise.len() as f64).sqrt();
        let g = if rms > 0.0 { 0.1 / rms } else { 1.0 };
        let tau = rt_s / (60.0 / 8.685_889);
        let mut x = vec![0.0f64; n];
        for (i, v) in noise.iter().enumerate().take(burst + tail) {
            let t = if i < burst {
                0.0
            } else {
                (i - burst) as f64 / fs
            };
            x[lead + i] = *v * g * (-t / tau).exp();
        }
        let reference: Vec<f64> = noise[..burst].iter().map(|v| v * g).collect();
        (x, reference)
    }

    /// 合成一段「已知 RT」的 NBD 录音：前导静音 + 带限噪声突发 + 指数衰减尾。
    ///
    /// 幅度按 e^(-t/tau) 衰减，60 dB 衰减用时 rt ⇒ tau = rt * 8.6859/60。
    fn synthetic_nbd(
        fs: f64,
        lead_s: f64,
        burst_s: f64,
        tail_s: f64,
        rt_s: f64,
        seed: u64,
    ) -> Vec<f64> {
        let lead = (lead_s * fs).round() as usize;
        let burst = (burst_s * fs).round() as usize;
        let tail = (tail_s * fs).round() as usize;
        let n = lead + burst + tail;
        let noise = band_limited_noise(burst + tail, seed, CONTENT_BAND, fs);
        let rms = (noise.iter().map(|v| v * v).sum::<f64>() / noise.len() as f64).sqrt();
        let g = if rms > 0.0 { 0.1 / rms } else { 1.0 };
        let tau = rt_s / (60.0 / 8.685_889);
        let mut x = vec![0.0f64; n];
        for (i, v) in noise.iter().enumerate().take(burst + tail) {
            let t = if i < burst {
                0.0
            } else {
                (i - burst) as f64 / fs
            };
            x[lead + i] = *v * g * (-t / tau).exp();
        }
        x
    }

    // ---- 1) 5 路内容互不相关 ----

    #[test]
    fn contents_are_uncorrelated() {
        let fs = 48_000.0;
        let mut p = small_params(
            SchemeSrc::Baseline,
            bench::BASELINE_ID,
            Path::new("out"),
            Path::new("plants"),
        );
        p.burst_s = 4.0;
        p.silence_s = 0.2;
        let c = make_contents(&p, fs);
        assert_eq!(c.len(), CONTENT_CHANNELS);
        // 零延迟（同时播放时的相关）必须 < 0.1；±2.5 ms（约 1 个独立 lag）内的峰也必须 < 0.1。
        let max_lag = (0.0025 * fs) as usize;
        for i in 0..CONTENT_CHANNELS {
            for j in (i + 1)..CONTENT_CHANNELS {
                let zero = norm_xcorr_max(&c[i], &c[j], 0);
                let near = norm_xcorr_max(&c[i], &c[j], max_lag);
                assert!(
                    zero < 0.1,
                    "内容 {i}/{j} 零延迟归一化互相关 {zero:.4} 应 < 0.1"
                );
                assert!(
                    near < 0.1,
                    "内容 {i}/{j} ±2.5 ms 内归一化互相关峰 {near:.4} 应 < 0.1"
                );
            }
        }
        for (i, ch) in c.iter().enumerate() {
            let pk = ch.iter().fold(0.0f64, |a, v| a.max(v.abs()));
            assert!(pk > 0.0, "内容 {i} 全零");
        }
    }

    // ---- 2) 五只都出声、信号各不相同 ----

    #[test]
    fn five_speakers_are_excited_and_distinct() {
        let fs = 48_000.0;
        let p = small_params(
            SchemeSrc::Baseline,
            bench::BASELINE_ID,
            Path::new("out"),
            Path::new("plants"),
        );
        let n_total = p.n_total(fs);
        let contents = make_contents(&p, fs);
        // 伪造一个「非平凡」的 5x5 矩阵：对角 delta + 每条交叉路的 64 抽头小 FIR。
        let mut rows: Vec<Vec<Vec<f64>>> = Vec::new();
        for j in 0..CONTENT_CHANNELS {
            let mut cols: Vec<Vec<f64>> = Vec::new();
            for i in 0..CONTENT_CHANNELS {
                if i == j {
                    cols.push(vec![1.0]);
                } else {
                    let mut rng = Rng::new(content_seed(p.seed ^ 0xABCD, i * 10 + j));
                    let fir: Vec<f64> = (0..64)
                        .map(|k| 0.25 * rng.next_signed() * (-(k as f64) / 24.0).exp())
                        .collect();
                    cols.push(fir);
                }
            }
            rows.push(cols);
        }
        let drives = assemble(&Filters::Dense(rows), &contents, n_total).expect("组装驱动");
        // 五只都出声：LANE_PHYS = [0,1,2,3,7]
        for (j, ch) in LANE_PHYS.iter().enumerate() {
            let pk = drives[j].iter().fold(0.0f64, |a, v| a.max(v.abs()));
            assert!(pk > 0.0, "喇叭 {j}（ch{ch}）没出声");
        }
        // 信号各不相同：两两归一化互相关 < 0.95
        for j in 0..CONTENT_CHANNELS {
            for k in (j + 1)..CONTENT_CHANNELS {
                let x = norm_xcorr_max(&drives[j], &drives[k], 0);
                assert!(
                    x < 0.95,
                    "喇叭 {j}/{k} 的驱动太像（归一化互相关 {x:.3}），多路独立内容没生效"
                );
            }
        }
        // 22 声道里只有那 5 路有信号，其余 17 路必须逐样本为 0
        let scale = level_scale(&drives, -24.5).expect("定标");
        let chans = multichannel(&drives, scale.g, n_total).expect("22 声道");
        assert_eq!(chans.len(), N_CHANNELS);
        for (c, ch) in chans.iter().enumerate() {
            let has = ch.iter().any(|v| v.abs() > 0.0);
            assert_eq!(
                has,
                LANE_PHYS.contains(&c),
                "ch{c} 有/无信号与 LANE_PHYS 不符"
            );
        }
    }

    // ---- 3) baseline 确实没做滤波 ----

    #[test]
    fn baseline_is_unfiltered() {
        let fs = 48_000.0;
        let p = small_params(
            SchemeSrc::Baseline,
            bench::BASELINE_ID,
            Path::new("out"),
            Path::new("plants"),
        );
        let n_total = p.n_total(fs);
        let contents = make_contents(&p, fs);
        let ident_drives = assemble(&Filters::Identity, &contents, n_total).expect("identity");
        // F = I 的显式矩阵必须与 identity 分支一致（FFT 噪声以内）
        let mut rows: Vec<Vec<Vec<f64>>> = Vec::new();
        for j in 0..CONTENT_CHANNELS {
            let mut cols: Vec<Vec<f64>> = Vec::new();
            for i in 0..CONTENT_CHANNELS {
                cols.push(vec![if i == j { 1.0 } else { 0.0 }]);
            }
            rows.push(cols);
        }
        let dense = Filters::Dense(rows);
        let dense_drives = assemble(&dense, &contents, n_total).expect("单位脉冲矩阵");
        for j in 0..CONTENT_CHANNELS {
            for t in 0..n_total {
                assert!(
                    (dense_drives[j][t] - ident_drives[j][t]).abs() < 1e-9,
                    "单位脉冲矩阵的输出必须等于不滤波：j={j} t={t}"
                );
                // 而且就等于内容本身（第 j 只喇叭放第 j 路内容）
                assert!((ident_drives[j][t] - contents[j][t]).abs() < 1e-12);
            }
        }
    }

    // ---- 4) 分析口径：EDC 与 metrics 同源、EDT 与 decay::analyse 同式 ----

    #[test]
    fn tail_metrics_matches_decay_analyse() {
        let fs = 48_000.0;
        let band = CONTENT_BAND;
        let x = synthetic_nbd(fs, 0.3, 1.0, 2.0, 0.6, 7);
        let bl = band_limit(&x, fs, band);
        let hit = detect_burst(&bl, fs, 1.0).expect("找突发");
        let at = hit.end_s;
        let mine = tail_metrics_bandlimited(&bl, fs, at, DEFAULT_TARGET_DB).expect("算指标");
        let theirs = decay::analyse(&x, fs, at, band, DEFAULT_TARGET_DB);
        assert!(
            (mine.edc50_db - theirs.edc50_db).abs() < 1e-9,
            "EDC50 必须与 decay::analyse 相同：{:.6} vs {:.6}",
            mine.edc50_db,
            theirs.edc50_db
        );
        assert!(
            (mine.edt_s - theirs.edt_s).abs() < 1e-9,
            "EDT 必须与 decay::analyse 同一公式：{:.6} vs {:.6}",
            mine.edt_s,
            theirs.edt_s
        );
        assert!(
            (mine.t30_s - theirs.t_30db_s).abs() < 1e-9,
            "掉 target dB 用时必须相同"
        );
        // EDC 与 metrics::edc_at 同源：同一段、同一时刻再算一次
        let at_i = ((at * fs).round() as usize).min(bl.len() - 1);
        let again = edc_at(&bl[at_i..], 0, &EDC_MS, fs);
        assert!((mine.edc20_db - again[0]).abs() < 1e-12);
        assert!((mine.edc50_db - again[1]).abs() < 1e-12);
    }

    // ---- 5) 恢复已知 RT（验收：误差 < 10%）----

    #[test]
    fn tail_metrics_recovers_known_rt() {
        let fs = 48_000.0;
        let burst_s = 1.0;
        for rt in [0.4f64, 0.8] {
            let (x, reference) = synthetic_nbd_with_ref(fs, 0.3, burst_s, 2.5, rt, 99);
            let a = analyse_with_reference(
                &x,
                &reference,
                fs,
                CONTENT_BAND,
                burst_s,
                DEFAULT_TARGET_DB,
            )
            .expect("分析");
            assert_eq!(a.hit.method, "matched_filter", "有参考时必须走匹配滤波");
            let est = a.metrics.edt_s;
            let err = (est - rt).abs() / rt;
            assert!(
                err < 0.10,
                "RT={rt:.2} s 应恢复在 10% 内，实得 {est:.3} s（{:.1}%）",
                err * 100.0
            );
            // 突发终点应落在真值附近（前导 0.3 s + 突发 1.0 s）
            assert!(
                (a.hit.end_s - (0.3 + burst_s)).abs() < 0.02,
                "突发终点 {:.3} s 应接近 {:.3} s",
                a.hit.end_s,
                0.3 + burst_s
            );
            // EDC50 与解析值 10log10(e^(-2*0.05/tau)) 一致
            let tau = rt / (60.0 / 8.685_889);
            let want50 = -8.685_889 * 0.05 / tau;
            assert!(
                (a.metrics.edc50_db - want50).abs() < 2.0,
                "RT={rt}: EDC50 {:.2} 应接近解析值 {:.2}",
                a.metrics.edc50_db,
                want50
            );
        }
    }

    /// 匹配滤波：带 1.5 s 前导静音的录音，起点要落在 ±2 ms 内（EDC20 靠的就是这个精度）。
    #[test]
    fn matched_filter_finds_onset_exactly() {
        let fs = 48_000.0;
        let lead = 1.5;
        let burst = 2.0;
        let (x, reference) = synthetic_nbd_with_ref(fs, lead, burst, 1.5, 0.5, 3);
        let a = analyse_with_reference(&x, &reference, fs, CONTENT_BAND, burst, DEFAULT_TARGET_DB)
            .expect("匹配滤波分析");
        assert_eq!(a.hit.method, "matched_filter");
        assert!(
            (a.hit.start_s - lead).abs() < 0.002,
            "起点 {:.4} s 应接近 {lead:.2} s",
            a.hit.start_s
        );
        assert!((a.hit.end_s - (lead + burst)).abs() < 0.002);
        // 参考与信号完全不像时必须退回功率法，并把这件事写进告警（不静默）
        let bogus = synthetic_nbd(fs, lead, burst, 1.5, 0.5, 77);
        let reverts = analyse_with_reference(
            &x,
            &bogus[..(burst * 48_000.0) as usize],
            fs,
            CONTENT_BAND,
            burst,
            DEFAULT_TARGET_DB,
        );
        if let Ok(b) = reverts {
            if b.hit.method == "cumulative_fit" {
                assert!(!b.hit.warnings.is_empty(), "退回功率法必须留告警");
            }
        }
    }

    /// 功率法兜底：没有参考时只能给到几十 ms（45–230 Hz 的功率估计本身就有 ~6% 误差）。
    #[test]
    fn cumulative_fit_fallback_finds_onset_roughly() {
        let fs = 48_000.0;
        let lead = 1.5;
        let burst = 2.0;
        let x = synthetic_nbd(fs, lead, burst, 1.5, 0.5, 3);
        let bl = band_limit(&x, fs, CONTENT_BAND);
        let hit = detect_burst(&bl, fs, burst).expect("找突发");
        assert_eq!(hit.method, "cumulative_fit");
        assert!(
            (hit.start_s - lead).abs() < 0.05,
            "功率法起点 {:.4} s 只保证 ±50 ms（匹配滤波才亚毫秒）",
            hit.start_s
        );
        assert!((hit.end_s - (lead + burst + (hit.start_s - lead))).abs() < 1e-9);
    }

    /// runsheet 里的 seed 必须能逐位重建参考（否则对比只能退回功率法）。
    #[test]
    fn runsheet_reference_roundtrips_from_seed() {
        let fs = 48_000.0;
        let p = small_params(
            SchemeSrc::Baseline,
            bench::BASELINE_ID,
            Path::new("out"),
            Path::new("plants"),
        );
        let contents = make_contents(&p, fs);
        let mine = content_reference(&contents, p.lead_samples(fs), p.burst_samples(fs))
            .expect("内容参考");
        let sheet = json!({
            "seed": p.seed,
            "lead_s": p.lead_s,
            "burst_s": p.burst_s,
            "silence_s": p.silence_s,
        });
        let again = runsheet_reference(&sheet, fs).expect("从 runsheet 重建参考");
        assert_eq!(mine.len(), again.len());
        for (a, b) in mine.iter().zip(again.iter()) {
            assert!((a - b).abs() < 1e-12, "重建的参考必须与造 WAV 时逐位相同");
        }
        assert!(
            runsheet_reference(&json!({}), fs).is_none(),
            "缺 seed 必须返回 None"
        );
    }

    // ---- 6) 声压闸门的数与 声压上限口径 口径一致 ----

    #[test]
    fn spl_gate_matches_t379() {
        // −24.5 dBFS 文件、增益 0：−24.5 + 131.9 = 107.4 dB SPL > 80 => 拒绝，建议 −27.4
        let s = spl_gate(-24.5, 0.0);
        assert!((s.predicted_db - 107.4).abs() < 1e-9);
        assert!(!s.ok);
        assert!((s.suggested_gain_db - (-27.4)).abs() < 1e-9);
        // 默认组合：−24.5 −40 + 131.9 = 67.4 ≤ 80 => 放行
        let s = spl_gate(-24.5, DEFAULT_GAIN_DB);
        assert!((s.predicted_db - 67.4).abs() < 1e-9);
        assert!(s.ok);
        // 恰好 80.0 放行，80.01 拒绝
        let at_ceiling = SPL_CEILING_DB - CHAIN_GAIN_DB;
        assert!(spl_gate(at_ceiling, 0.0).ok);
        assert!(!spl_gate(at_ceiling + 0.01, 0.0).ok);
    }

    // ---- 6b) 信噪比闸门（信噪比闸门 判据）：−66 必须拒绝、−40 必须放行 ----

    #[test]
    fn snr_gate_matches_t381() {
        // 底噪 −70.5 dBFS => 41.7 dB SPL（信噪比闸门 注释里的同一组数）
        let noise = noise_floor_spl(DEFAULT_NOISE_FLOOR_DBFS);
        assert!((noise - 41.689).abs() < 1e-3, "底噪折算 {noise}");
        // 2026-12-14 的 −66 事故：−24.5 −66 = −90.5 dBFS => 预测 41.4 dB SPL => SNR −0.3 dB（拒绝）
        let pred66 = predict_spl(-24.5 + -66.0);
        assert!((pred66 - 41.4).abs() < 1e-9);
        let snr66 = stimulus_snr_db(pred66, noise);
        assert!(snr66 < 0.0, "−66 dB 那次的 SNR 应是负的，实得 {snr66:.2}");
        assert!(!stimulus_snr_ok(snr66), "−66 dB 必须被判信噪比不足");
        // 默认 −40：预测 67.4 dB SPL => SNR 25.7 dB（放行）
        let snr40 = stimulus_snr_db(predict_spl(-24.5 + DEFAULT_GAIN_DB), noise);
        assert!(snr40 > 25.0, "−40 dB 的 SNR 应 > 25 dB，实得 {snr40:.1}");
        assert!(stimulus_snr_ok(snr40));
        // 边界：恰好 12 dB 放行，11.99 拒绝，NaN 拒绝
        assert!(stimulus_snr_ok(MIN_STIMULUS_SNR_DB));
        assert!(!stimulus_snr_ok(MIN_STIMULUS_SNR_DB - 0.01));
        assert!(!stimulus_snr_ok(f64::NAN));
    }

    // ---- 7) 端到端：baseline 分支写出的 WAV 与「单位脉冲系数目录」逐字节一致 ----

    #[test]
    fn baseline_file_matches_identity_coeff_dir() {
        let fs = 48_000.0;
        let dir = tmp_dir("identity");
        let plants_dir = dir.join("plants");
        write_plants(&plants_dir, &synthetic_plants(fs, 4800));
        // 单位脉冲系数目录（c_i_j = delta_ij）
        let coeff = dir.join("ident").join("coeff");
        std::fs::create_dir_all(&coeff).expect("建系数目录");
        for i in 0..CONTENT_CHANNELS {
            for j in 0..CONTENT_CHANNELS {
                io::write_f64(
                    coeff.join(format!("c_{i}_{j}.f64")),
                    &[if i == j { 1.0 } else { 0.0 }],
                )
                .expect("写系数");
            }
        }
        let out_a = dir.join("out_baseline");
        let out_b = dir.join("out_ident");
        let common: Vec<String> = vec![
            "--plants".to_string(),
            plants_dir.display().to_string(),
            "--seed".to_string(),
            "12345".to_string(),
            "--burst-s".to_string(),
            "0.4".to_string(),
            "--silence-s".to_string(),
            "0.7".to_string(),
            "--lead-s".to_string(),
            "0.1".to_string(),
        ];
        // A：baseline 分支
        let mut a_args = vec![
            "--scheme".to_string(),
            bench::BASELINE_ID.to_string(),
            "--out".to_string(),
            out_a.display().to_string(),
        ];
        a_args.extend(common.clone());
        assert_eq!(run(&dir, &a_args).expect("baseline 分支应成功"), 0);
        // B：显式单位脉冲系数目录
        let mut b_args = vec![
            "--scheme".to_string(),
            dir.join("ident").display().to_string(),
            "--out".to_string(),
            out_b.display().to_string(),
        ];
        b_args.extend(common.clone());
        assert_eq!(run(&dir, &b_args).expect("系数目录分支应成功"), 0);

        let a = std::fs::read(out_a.join(format!("nbd_{}.wav", bench::BASELINE_ID))).expect("读 A");
        let b = std::fs::read(out_b.join("nbd_ident.wav")).expect("读 B");
        assert_eq!(a.len(), b.len(), "两个文件的长度应一致（22 ch / 24 bit）");
        assert_eq!(
            a, b,
            "单位脉冲系数与 baseline 分支必须写出逐字节相同的 WAV（说明 baseline 真的没滤波）"
        );
    }

    // ---- 8) SPL 闸门：> 80 dB 时退出码 6 且不写文件 ----

    #[test]
    fn spl_ceiling_exits_6_without_writing() {
        let fs = 48_000.0;
        let dir = tmp_dir("spl");
        let plants_dir = dir.join("plants");
        write_plants(&plants_dir, &synthetic_plants(fs, 4800));
        let out = dir.join("out");
        let base: Vec<String> = vec![
            "--scheme".to_string(),
            bench::BASELINE_ID.to_string(),
            "--plants".to_string(),
            plants_dir.display().to_string(),
            "--out".to_string(),
            out.display().to_string(),
            "--seed".to_string(),
            "4242".to_string(),
            "--burst-s".to_string(),
            "0.4".to_string(),
            "--silence-s".to_string(),
            "0.7".to_string(),
            "--lead-s".to_string(),
            "0.1".to_string(),
        ];
        // gain_db = 0：−24.5 + 0 + 131.9 = 107.4 dB SPL > 80 => 拒绝
        let mut loud = base.clone();
        loud.extend(["--gain-db".to_string(), "0".to_string()]);
        assert_eq!(
            run(&dir, &loud).expect("闸门拒绝不是 Err"),
            EXIT_SPL_CEILING,
            "预测声压 > 80 必须返回 EXIT_SPL_CEILING"
        );
        assert!(
            !out.join(format!("nbd_{}.wav", bench::BASELINE_ID)).exists(),
            "闸门在落盘之前：被拒时不许留下任何 WAV"
        );
        assert!(!out.join("runsheet.json").exists());
        // −66 dB（2026-12-14 事故增益）：声压没超，但 SNR 不足 => 退出码 8，同样不写文件
        let mut too_quiet = base.clone();
        too_quiet.extend(["--gain-db".to_string(), "-66".to_string()]);
        assert_eq!(
            run(&dir, &too_quiet).expect("SNR 拒绝不是 Err"),
            EXIT_SNR_LOW,
            "预测声压 - 底噪 < 12 dB 必须拒绝生成"
        );
        assert!(
            !out.join(format!("nbd_{}.wav", bench::BASELINE_ID)).exists(),
            "SNR 闸门也在落盘之前：被拒时不许留下任何 WAV"
        );
        // 默认 gain（−40）：67.4 dB SPL、SNR 25.7 dB => 放行
        assert_eq!(run(&dir, &base).expect("默认增益应成功"), 0);
        assert!(out.join(format!("nbd_{}.wav", bench::BASELINE_ID)).exists());
        assert!(out.join("runsheet.json").exists());
        assert!(out.join("nbd.json").exists());
        assert!(out.join("nbd.md").exists());
    }

    // ---- 9) 非法参数 → 退出码 2 ----

    #[test]
    fn bad_params_exit_2() {
        let dir = tmp_dir("badparams");
        let ok_base: Vec<String> = vec![
            "nbd".into(),
            "--scheme".into(),
            bench::BASELINE_ID.into(),
            "--seed".into(),
            "1".into(),
        ];
        let mut cases: Vec<Vec<String>> = Vec::new();
        let mut burst0 = ok_base.clone();
        burst0.extend(["--burst-s".into(), "0".into()]);
        cases.push(burst0);
        let mut burst_neg = ok_base.clone();
        burst_neg.extend(["--burst-s".into(), "-1".into()]);
        cases.push(burst_neg);
        // seed 缺
        cases.push(vec![
            "nbd".into(),
            "--scheme".into(),
            bench::BASELINE_ID.into(),
        ]);
        // gain 缺值（出现在末尾）
        let mut gain_missing = ok_base.clone();
        gain_missing.push("--gain-db".into());
        cases.push(gain_missing);
        // content-channels != 5
        let mut ch3 = ok_base.clone();
        ch3.extend(["--content-channels".into(), "3".into()]);
        cases.push(ch3);
        // level 高于 −24 dBFS
        let mut loud = ok_base.clone();
        loud.extend(["--level-dbfs".into(), "-20".into()]);
        cases.push(loud);
        // silence 太短
        let mut short_tail = ok_base.clone();
        short_tail.extend(["--silence-s".into(), "0.1".into()]);
        cases.push(short_tail);
        for c in &cases {
            assert!(
                parse_params(&dir, &c[1..]).is_err(),
                "这些参数必须被拒绝: {c:?}"
            );
        }
        // 通过 CLI 入口确认映射成退出码 2
        let mut via_cli = ok_base.clone();
        via_cli.extend(["--burst-s".into(), "0".into()]);
        assert_eq!(crate::cli::run(&via_cli), 2);
        let no_seed = vec![
            "nbd".to_string(),
            "--scheme".into(),
            bench::BASELINE_ID.into(),
        ];
        assert_eq!(crate::cli::run(&no_seed), 2);
        let mut gain_missing_cli = ok_base.clone();
        gain_missing_cli.push("--gain-db".into());
        assert_eq!(crate::cli::run(&gain_missing_cli), 2);
        // 未知方案也是 2（不静默当 baseline）
        let unknown = vec![
            "nbd".to_string(),
            "--scheme".into(),
            "not-a-plan".into(),
            "--seed".into(),
            "1".into(),
        ];
        assert_eq!(crate::cli::run(&unknown), 2);
    }

    // ---- 10) nbd-compare：端到端（OK / NOT_RUN / 部分）----

    fn write_runsheet(
        dir: &Path,
        burst_s: f64,
        pred_support: TailMetrics,
        pred_baseline: TailMetrics,
    ) -> PathBuf {
        let sheet = json!({
            "kind": "nbd_runsheet",
            "scheme": "joint-pl-100",
            "burst_s": burst_s,
            "analysis": {"band_hz": [CONTENT_BAND.0, CONTENT_BAND.1]},
            "steps": [
                {"order": 1, "scheme": "nbd_joint-pl-100", "role": "support",
                 "predicted": pred_support.to_json()},
                {"order": 2, "scheme": format!("nbd_{}", bench::BASELINE_ID), "role": "baseline",
                 "predicted": pred_baseline.to_json()},
            ],
        });
        let p = dir.join("runsheet.json");
        io::write_text(&p, &serde_json::to_string_pretty(&sheet).expect("序列化"))
            .expect("写 runsheet");
        p
    }

    #[test]
    fn compare_reports_three_columns_and_delta() {
        let fs = 48_000.0;
        let dir = tmp_dir("compare");
        let rec = dir.join("rec");
        std::fs::create_dir_all(&rec).expect("建录音目录");
        // 合成录音：support 衰减快（RT 0.4），baseline 慢（RT 0.8）
        let support = synthetic_nbd(fs, 1.5, 1.0, 2.0, 0.4, 11);
        let baseline = synthetic_nbd(fs, 1.5, 1.0, 2.0, 0.8, 12);
        // 预测值就用同一套分析（口径一致性由前面的测试守）；先算完再写盘，避免 move
        let pred_s = analyse_recording(&support, fs, 1.0, CONTENT_BAND, DEFAULT_TARGET_DB)
            .expect("分析 support")
            .metrics;
        let pred_b = analyse_recording(&baseline, fs, 1.0, CONTENT_BAND, DEFAULT_TARGET_DB)
            .expect("分析 baseline")
            .metrics;
        io::write_wav24_multi(rec.join("nbd_joint-pl-100_umik.wav"), &[support], 48_000)
            .expect("写 support 录音");
        io::write_wav24_multi(
            rec.join(format!("nbd_{}_umik.wav", bench::BASELINE_ID)),
            &[baseline],
            48_000,
        )
        .expect("写 baseline 录音");
        let sheet = write_runsheet(&dir, 1.0, pred_s, pred_b);
        let args = vec![
            "--runsheet".to_string(),
            sheet.display().to_string(),
            "--dir".to_string(),
            rec.display().to_string(),
        ];
        let rc = compare(&dir, &args).expect("compare 应成功");
        assert_eq!(rc, 0, "两步都测到必须返回 0");
        let doc: Value = serde_json::from_str(
            &std::fs::read_to_string(rec.join("nbd_compare.json")).expect("读 compare.json"),
        )
        .expect("解析 compare.json");
        assert_eq!(doc["steps_measured"].as_u64(), Some(2));
        let rows = doc["rows"].as_array().expect("rows");
        for r in rows {
            assert_eq!(r["status"].as_str(), Some("OK"));
            let d50 = r["delta_edc50_db"].as_f64().expect("delta EDC50");
            assert!(d50.abs() < 1.0, "同一段录音当预测/实测，差应接近 0：{d50}");
        }
        // Δ(支援−基线) 应为负（支援衰减更快）
        let d50 = doc["support_vs_baseline"]["measured"]["edc50_db"]
            .as_f64()
            .expect("Δ(支援-基线) EDC50");
        assert!(d50 < 0.0, "支援的 EDC50 应比基线更负，实得 {d50:+.2}");

        // 缺一条录音 => 部分 => 退出码 7
        std::fs::remove_file(rec.join("nbd_joint-pl-100_umik.wav")).expect("删一条");
        let rc2 = compare(&dir, &args).expect("compare 部分成功");
        assert_eq!(rc2, EXIT_PARTIAL);
        // 一条都不剩 => 6
        std::fs::remove_file(rec.join(format!("nbd_{}_umik.wav", bench::BASELINE_ID)))
            .expect("删另一条");
        let rc3 = compare(&dir, &args).expect("compare 无录音");
        assert_eq!(rc3, EXIT_NONE_MEASURED);
    }

    /// 22 声道播放文件绝不能被当作麦克风录音（否则会静默得到错数）。
    #[test]
    fn compare_rejects_22ch_playback_wav() {
        let fs = 48_000.0;
        let dir = tmp_dir("compare22");
        let rec = dir.join("rec");
        std::fs::create_dir_all(&rec).expect("建目录");
        let mic = synthetic_nbd(fs, 1.0, 1.0, 1.5, 0.5, 5);
        let bl = band_limit(&mic, fs, CONTENT_BAND);
        let hit = detect_burst(&bl, fs, 1.0).expect("找突发");
        let t = tail_metrics_bandlimited(&bl, fs, hit.end_s, DEFAULT_TARGET_DB).expect("指标");
        let sheet = write_runsheet(&dir, 1.0, t.clone(), t);
        // 文件名对上，但内容是 22 声道播放缓冲
        let chans: Vec<Vec<f64>> = (0..N_CHANNELS).map(|_| mic.clone()).collect();
        io::write_wav24_multi(rec.join("nbd_joint-pl-100_umik.wav"), &chans, 48_000)
            .expect("写 22ch");
        let args = vec![
            "--runsheet".to_string(),
            sheet.display().to_string(),
            "--dir".to_string(),
            rec.display().to_string(),
        ];
        let rc = compare(&dir, &args).expect("compare 应跑完（拒绝不是 Err）");
        assert_eq!(rc, EXIT_NONE_MEASURED, "22 声道文件必须被拒绝，不算测到");
        let doc: Value = serde_json::from_str(
            &std::fs::read_to_string(rec.join("nbd_compare.json")).expect("读 compare.json"),
        )
        .expect("解析");
        let rows = doc["rows"].as_array().expect("rows");
        assert_eq!(rows[0]["status"].as_str(), Some("REJECTED"));
        assert!(
            rows[0]["status_text"].as_str().unwrap_or("").contains("22"),
            "拒绝原因要说明是 22 声道播放文件：{:?}",
            rows[0]["status_text"]
        );
    }

    // ---- 11) runsheet v2：按 scheme 合并（同一个 --out 里多次运行不互相覆盖）----

    /// 单位脉冲系数目录（当「支援」scheme 用：不用真解 bench 方案，快且确定）。
    fn identity_coeff_dir(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir).expect("建系数目录");
        for i in 0..CONTENT_CHANNELS {
            for j in 0..CONTENT_CHANNELS {
                io::write_f64(
                    dir.join(format!("c_{i}_{j}.f64")),
                    &[if i == j { 1.0 } else { 0.0 }],
                )
                .expect("写系数");
            }
        }
        dir.to_path_buf()
    }

    /// 「lab nbd」的最小参数组合（合成 plant + 小段结构，跑一次约 1 s）。
    fn nbd_args(scheme: &str, out: &Path, plants: &Path, seed: u64, gain_db: f64) -> Vec<String> {
        vec![
            "--scheme".to_string(),
            scheme.to_string(),
            "--plants".to_string(),
            plants.display().to_string(),
            "--out".to_string(),
            out.display().to_string(),
            "--seed".to_string(),
            seed.to_string(),
            "--gain-db".to_string(),
            format!("{gain_db:.1}"),
            "--burst-s".to_string(),
            "0.4".to_string(),
            "--silence-s".to_string(),
            "0.7".to_string(),
            "--lead-s".to_string(),
            "0.1".to_string(),
        ]
    }

    fn read_json(path: &Path) -> Value {
        let text =
            std::fs::read_to_string(path).unwrap_or_else(|e| panic!("读 {}：{e}", path.display()));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("解析 {}：{e}", path.display()))
    }

    fn bak_files(dir: &Path) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
            .expect("读目录")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.starts_with(RUNSHEET_BAK_PREFIX))
            })
            .collect();
        v.sort();
        v
    }

    /// 连写两个 scheme（支援 + 基线，就是明天窗口的顺序）⇒ 两个都在，total_steps == 2。
    #[test]
    fn runsheet_merges_two_schemes_instead_of_overwriting() {
        let fs = 48_000.0;
        let dir = tmp_dir("runsheet_merge");
        let plants = dir.join("plants");
        write_plants(&plants, &synthetic_plants(fs, 4800));
        let coeff = identity_coeff_dir(&dir.join("ident").join("coeff"));
        let out = dir.join("out");
        // 1) 支援 scheme（系数目录）：写出 nbd_ident + baseline 两步
        assert_eq!(
            run(
                &dir,
                &nbd_args(
                    &coeff.display().to_string(),
                    &out,
                    &plants,
                    77,
                    DEFAULT_GAIN_DB
                )
            )
            .expect("第一次运行"),
            0
        );
        let first = read_json(&out.join("runsheet.json"));
        assert_eq!(first["schema"].as_str(), Some(RUNSHEET_SCHEMA));
        assert_eq!(first["total_steps"].as_u64(), Some(2));
        let support_step = first["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .find(|s| s["role"] == "support")
            .cloned()
            .expect("支援步");
        assert_eq!(support_step["scheme"].as_str(), Some("nbd_ident"));
        assert_eq!(support_step["run_scheme"].as_str(), Some("ident"));
        assert!(support_step["updated"].as_str().is_some());

        // 2) **同一个 --out** 换 scheme（baseline）：v1 会整文件覆盖 ⇒ 现在必须合并
        assert_eq!(
            run(
                &dir,
                &nbd_args(bench::BASELINE_ID, &out, &plants, 78, -39.0)
            )
            .expect("第二次运行"),
            0
        );
        let merged = read_json(&out.join("runsheet.json"));
        assert_eq!(merged["kind"].as_str(), Some("nbd_runsheet"));
        let base_id = format!("nbd_{}", bench::BASELINE_ID);
        assert_eq!(
            merged["total_steps"].as_u64(),
            Some(2),
            "两个 scheme 都要在（应当是 2 步，不是 1 步）"
        );
        let ids: Vec<&str> = merged["schemes"]
            .as_array()
            .expect("schemes")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(ids, vec!["nbd_ident", base_id.as_str()]);
        let steps = merged["steps"].as_array().expect("steps");
        assert_eq!(steps.len(), 2);
        // 别的 scheme 的条目逐字保留（没被重算、没丢字段）
        let kept = steps
            .iter()
            .find(|s| s["scheme"] == "nbd_ident")
            .cloned()
            .expect("支援步必须还在");
        assert_eq!(kept, support_step, "别的 scheme 的条目必须原样保留");
        // 基线条目是第二次运行的最新值（seed / gain 都换了）
        let base = steps
            .iter()
            .find(|s| s["scheme"] == base_id)
            .cloned()
            .expect("基线步");
        assert_eq!(base["seed"].as_u64(), Some(78));
        assert_eq!(base["play_gain_db"].as_f64(), Some(-39.0));
        assert_eq!(base["order"].as_u64(), Some(2), "基线固定在最后");
        assert_eq!(kept["order"].as_u64(), Some(1));
        // compare 找录音用的是步骤 id：WAV 文件名必须与它一一对应
        assert!(out.join("nbd_ident.wav").exists());
        assert!(out.join(format!("nbd_{}.wav", bench::BASELINE_ID)).exists());
    }

    /// 同一 scheme 重跑（换 seed / gain）：仍 1 条，值取最新，条目里有 updated。
    #[test]
    fn runsheet_same_scheme_twice_updates_in_place() {
        let fs = 48_000.0;
        let dir = tmp_dir("runsheet_idem");
        let plants = dir.join("plants");
        write_plants(&plants, &synthetic_plants(fs, 4800));
        let out = dir.join("out");
        assert_eq!(
            run(
                &dir,
                &nbd_args(bench::BASELINE_ID, &out, &plants, 77, DEFAULT_GAIN_DB)
            )
            .expect("第一次"),
            0
        );
        let first = read_json(&out.join("runsheet.json"));
        assert_eq!(first["total_steps"].as_u64(), Some(1));
        let first_step = first["steps"].as_array().expect("steps")[0].clone();
        assert_eq!(first_step["seed"].as_u64(), Some(77));

        // 同 scheme 重跑，换 seed 与 gain
        assert_eq!(
            run(
                &dir,
                &nbd_args(bench::BASELINE_ID, &out, &plants, 4242, -38.0)
            )
            .expect("第二次"),
            0
        );
        let second = read_json(&out.join("runsheet.json"));
        assert_eq!(
            second["total_steps"].as_u64(),
            Some(1),
            "同一 scheme 不能产生重复条目"
        );
        assert_eq!(second["schemes"].as_array().map(Vec::len), Some(1));
        let steps = second["steps"].as_array().expect("steps");
        assert_eq!(steps.len(), 1);
        let step = &steps[0];
        assert_eq!(step["seed"].as_u64(), Some(4242), "值取最新（seed）");
        assert_eq!(
            step["play_gain_db"].as_f64(),
            Some(-38.0),
            "值取最新（gain）"
        );
        assert!(step["updated"].as_str().is_some(), "条目里要记 updated");
        // created 沿用第一次：幂等是「刷新值」，不是「换一条新条目」
        assert_eq!(step["created"], first_step["created"]);
        // 与磁盘上的 WAV 一致（值最新 ⇒ 指纹也是最新的）
        let (_, sha) = io::file_ref(out.join(format!("nbd_{}.wav", bench::BASELINE_ID)));
        assert_eq!(step["wav_sha256"].as_str(), Some(sha.as_str()));
    }

    /// 旧格式 runsheet（无 schemes 键）：备份成 .bak-<时间戳> 再重建，告警文案含 bak 路径。
    #[test]
    fn old_style_runsheet_is_backed_up_not_discarded() {
        let fs = 48_000.0;
        let dir = tmp_dir("runsheet_bak");
        let plants = dir.join("plants");
        write_plants(&plants, &synthetic_plants(fs, 4800));
        let out = dir.join("out");
        std::fs::create_dir_all(&out).expect("建 out");
        // v1 老格式：kind 对、有 steps，但**没有 schemes**（v1 每次整文件重写）
        let old = json!({
            "kind": "nbd_runsheet",
            "scheme": "joint-pl-100",
            "burst_s": 0.4,
            "steps": [{"order": 1, "scheme": "nbd_joint-pl-100", "role": "support"}],
        });
        let old_text = serde_json::to_string_pretty(&old).expect("序列化");
        io::write_text(out.join("runsheet.json"), &old_text).expect("写旧 runsheet");

        assert_eq!(
            run(
                &dir,
                &nbd_args(bench::BASELINE_ID, &out, &plants, 5, DEFAULT_GAIN_DB)
            )
            .expect("运行"),
            0
        );

        // 备份：runsheet.json.bak-<时间戳>，内容逐字节等于旧文件（不静默丢弃）
        let baks = bak_files(&out);
        assert_eq!(baks.len(), 1, "旧格式必须先备份再重建：{baks:?}");
        assert_eq!(
            std::fs::read_to_string(&baks[0]).expect("读备份"),
            old_text,
            "备份必须是旧文件的逐字节副本"
        );

        // 新文件是 v2，且只含本次运行的步骤（旧格式没有合并信息，不并进来）
        let doc = read_json(&out.join("runsheet.json"));
        assert_eq!(doc["schema"].as_str(), Some(RUNSHEET_SCHEMA));
        assert_eq!(doc["total_steps"].as_u64(), Some(1));
        assert_eq!(
            doc["schemes"][0].as_str(),
            Some(format!("nbd_{}", bench::BASELINE_ID).as_str())
        );

        // 告警文案必须含 bak 路径：进 nbd.json 的 notes（控制台 ⚠ 打的就是同一条）
        let nbd = read_json(&out.join("nbd.json"));
        let notes = nbd["notes"]
            .as_array()
            .expect("notes")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(notes.contains("bak"), "告警要提到备份：{notes}");
        let bak_name = baks[0]
            .file_name()
            .and_then(|s| s.to_str())
            .expect("bak 文件名");
        assert!(
            notes.contains(bak_name),
            "告警文案要含 bak 路径（{bak_name}）：{notes}"
        );
    }

    /// 一次合并运行的上下文（直接调合并写：不必造 WAV，考分支用）。
    fn test_runsheet_run<'a>(ledger: &'a Value, now: &str) -> RunsheetRun<'a> {
        RunsheetRun {
            scheme: "joint-pl-100",
            scheme_source: ledger,
            seed: 12_345,
            lead_s: 0.1,
            burst_s: 0.4,
            silence_s: 0.7,
            level_dbfs: -24.5,
            play_gain_db: -40.0,
            predicted_spl_db: 67.4,
            noise_floor_dbfs: -70.5,
            noise_floor_spl_db: 41.7,
            stimulus_snr_db: 25.7,
            measured_chain_snr_db: 45.2,
            now: now.to_string(),
        }
    }

    fn fake_step(id: &str, run_scheme: &str, role: &str, seed: u64, now: &str) -> Value {
        json!({
            "order": 1,
            "scheme": id,
            "role": role,
            "run_scheme": run_scheme,
            "play_gain_db": -40.0,
            "seed": seed,
            "lead_s": 0.1,
            "burst_s": 0.4,
            "silence_s": 0.7,
            "predicted": {"at_s": 1.0, "edc20_db": -6.0, "edc50_db": -12.0, "edt_s": 0.4},
            "created": now,
            "updated": now,
        })
    }

    /// kind 不对 / JSON 坏了：备份 + 重建（不静默丢）；v2 文件则正常合并。
    #[test]
    fn foreign_or_broken_runsheet_is_backed_up_and_rebuilt() {
        let dir = tmp_dir("runsheet_rebuild");
        let ledger = json!({"kind": "identity"});
        let ctx = test_runsheet_run(&ledger, "2026-12-14T19:00:00+08:00");
        let step = |c: &RunsheetRun<'_>| {
            fake_step(
                "nbd_joint-pl-100",
                "joint-pl-100",
                "support",
                12_345,
                &c.now,
            )
        };

        // (a) 别的 kind（lab bench 的 runsheet）：不能当成 nbd 继续合并
        let out = dir.join("foreign");
        std::fs::create_dir_all(&out).expect("建 out");
        let foreign = json!({"kind": "runsheet", "steps": [{"scheme": "joint-pl-100"}]});
        let foreign_text = serde_json::to_string_pretty(&foreign).expect("序列化");
        io::write_text(out.join("runsheet.json"), &foreign_text).expect("写");
        let m = write_runsheet_merged(&out, &ctx, vec![step(&ctx)]).expect("合并写");
        let (bak, warn) = m.rebuilt.clone().expect("kind 不对必须备份重建");
        assert!(warn.contains("bak"), "告警文案要含 bak：{warn}");
        assert!(
            warn.contains(bak.file_name().and_then(|s| s.to_str()).expect("文件名")),
            "告警要含备份路径：{warn}"
        );
        assert_eq!(
            std::fs::read_to_string(&bak).expect("读备份"),
            foreign_text,
            "备份必须是旧文件逐字节副本"
        );
        assert_eq!(m.total_steps, 1);

        // (b) JSON 坏了：同样备份 + 重建（不能让 nbd 直接挂，也不能静默丢）
        let out2 = dir.join("broken");
        std::fs::create_dir_all(&out2).expect("建 out2");
        io::write_text(out2.join("runsheet.json"), "{不是 JSON").expect("写坏");
        let m2 = write_runsheet_merged(&out2, &ctx, vec![step(&ctx)]).expect("坏 JSON 也要能重建");
        assert!(m2.rebuilt.is_some());
        assert_eq!(m2.total_steps, 1);

        // (c) 正常 v2：不备份、不重建，按步骤 id 原地更新（created 保留，updated 刷新）
        let later = test_runsheet_run(&ledger, "2026-12-14T19:10:00+08:00");
        let m3 = write_runsheet_merged(&out, &later, vec![step(&later)]).expect("正常合并");
        assert!(m3.rebuilt.is_none(), "v2 文件不该被当成旧格式备份");
        assert_eq!(m3.total_steps, 1, "同一 scheme 只能有一条");
        let doc = read_json(&out.join("runsheet.json"));
        assert_eq!(doc["schema"].as_str(), Some(RUNSHEET_SCHEMA));
        assert_eq!(
            doc["created"].as_str(),
            Some("2026-12-14T19:00:00+08:00"),
            "runsheet 的 created 是第一次写下的那个"
        );
        assert_eq!(doc["updated"].as_str(), Some("2026-12-14T19:10:00+08:00"));
    }

    // ---- 12) nbd-compare：合并过的 runsheet 逐 scheme 给 Δ（缺基线标 NOT_RUN）----

    /// v2 合并 runsheet 的 fixtures：steps + 由 steps 推出的 schemes/total_steps。
    fn v2_sheet(steps: Vec<Value>) -> Value {
        let ids: Vec<String> = steps
            .iter()
            .filter_map(|s| s["scheme"].as_str().map(str::to_string))
            .collect();
        json!({
            "kind": "nbd_runsheet",
            "schema": RUNSHEET_SCHEMA,
            "burst_s": 1.0,
            "analysis": {"band_hz": [CONTENT_BAND.0, CONTENT_BAND.1]},
            "schemes": ids,
            "total_steps": steps.len(),
            "steps": steps,
        })
    }

    fn sheet_step(order: usize, id: &str, role: &str, pred: &TailMetrics) -> Value {
        json!({
            "order": order,
            "scheme": id,
            "role": role,
            "burst_s": 1.0,
            "predicted": pred.to_json(),
        })
    }

    #[test]
    fn compare_prints_delta_lines_for_each_scheme() {
        let fs = 48_000.0;
        let dir = tmp_dir("compare_multi");
        let rec = dir.join("rec");
        std::fs::create_dir_all(&rec).expect("建录音目录");
        // 三段合成录音：alpha 衰减最快（RT 0.4）、beta 中等（0.6）、基线最慢（0.8）
        let a = synthetic_nbd(fs, 1.5, 1.0, 2.0, 0.4, 31);
        let b = synthetic_nbd(fs, 1.5, 1.0, 2.0, 0.6, 32);
        let base = synthetic_nbd(fs, 1.5, 1.0, 2.0, 0.8, 33);
        let analyse = |x: &[f64]| {
            analyse_recording(x, fs, 1.0, CONTENT_BAND, DEFAULT_TARGET_DB)
                .expect("分析合成录音")
                .metrics
        };
        let (pa, pb, pbase) = (analyse(&a), analyse(&b), analyse(&base));
        let base_id = format!("nbd_{}", bench::BASELINE_ID);
        io::write_wav24_multi(rec.join("nbd_alpha_umik.wav"), &[a], 48_000).expect("写 alpha");
        io::write_wav24_multi(rec.join("nbd_beta_umik.wav"), &[b], 48_000).expect("写 beta");
        io::write_wav24_multi(rec.join(format!("{base_id}_umik.wav")), &[base], 48_000)
            .expect("写基线");

        let sheet_path = dir.join("runsheet.json");
        let args = vec![
            "--runsheet".to_string(),
            sheet_path.display().to_string(),
            "--dir".to_string(),
            rec.display().to_string(),
        ];

        // (a) 两个 scheme + 基线都在：三步全测到 ⇒ rc 0，两个 Δ 都有数
        let sheet = v2_sheet(vec![
            sheet_step(1, "nbd_alpha", "support", &pa),
            sheet_step(2, "nbd_beta", "support", &pb),
            sheet_step(3, &base_id, "baseline", &pbase),
        ]);
        io::write_text(
            &sheet_path,
            &serde_json::to_string_pretty(&sheet).expect("序列化"),
        )
        .expect("写 runsheet");
        assert_eq!(compare(&dir, &args).expect("compare 两个 scheme"), 0);
        let doc = read_json(&rec.join("nbd_compare.json"));
        assert_eq!(doc["steps_total"].as_u64(), Some(3));
        assert_eq!(doc["steps_measured"].as_u64(), Some(3));
        assert_eq!(
            doc["schemes"].as_array().map(Vec::len),
            Some(3),
            "合并的 runsheet 里三个步骤都要列出来"
        );
        let deltas = doc["scheme_deltas"].as_array().expect("scheme_deltas");
        assert_eq!(deltas.len(), 2, "每个支援 scheme 一个 Δ");
        for d in deltas {
            assert_eq!(d["measured_status"].as_str(), Some("OK"), "{d}");
            assert!(
                d["measured"]["edc50_db"].as_f64().is_some(),
                "Δ 要有 EDC50 数值：{d}"
            );
        }
        let alpha = deltas
            .iter()
            .find(|d| d["scheme"] == "nbd_alpha")
            .expect("alpha 的 Δ");
        // 只断言 EDT 的方向：合成信号没有 seed 时起点走累积能量法（±几十 ms），
        // 而 EDC 对起点极敏感（平台上多 50 ms，EDC50 就差 ~6 dB）——这是既有分析口径，
        // 不在本任务里改。EDT 是斜率外推，与起点无关，用它守「衰减更快 ⇒ Δ 更负」。
        assert!(
            alpha["measured"]["edt_ms"].as_f64().expect("EDT Δ") < 0.0,
            "alpha 衰减更快 ⇒ Δ(alpha - 基线) 的 EDT 应为负：{alpha}"
        );
        assert!(
            alpha["measured"]["edc20_db"].as_f64().is_some(),
            "EDC20 Δ 也要有数（不是 NOT_RUN）：{alpha}"
        );
        // 屏幕上打出来的 Δ 行有落盘副本（delta_lines）：标题一行 + 每 scheme 实测/预测各一行
        let lines: Vec<&str> = doc["delta_lines"]
            .as_array()
            .expect("delta_lines")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            lines.iter().any(|l| l.contains("Δ(各 scheme")),
            "要有一行 Δ 标题：{lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|l| l.contains("实测：")).count(),
            2,
            "两个 scheme 各一行实测 Δ：{lines:?}"
        );
        // 标题行本身就写着「NOT_RUN 表示什么」，所以只看逐 scheme 的两列行
        assert!(
            !lines
                .iter()
                .filter(|l| l.contains("实测：") || l.contains("预测："))
                .any(|l| l.contains("NOT_RUN")),
            "三步都测到就不该有 NOT_RUN：{lines:?}"
        );
        assert!(lines.iter().any(|l| l.contains("nbd_alpha")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("nbd_beta")), "{lines:?}");

        // (b) 缺 baseline 录音（跑了没录到）：Δ 只能 NOT_RUN（不是 0），rc 按旧口径 7
        std::fs::remove_file(rec.join(format!("{base_id}_umik.wav"))).expect("删基线录音");
        assert_eq!(
            compare(&dir, &args).expect("compare 缺基线录音"),
            EXIT_PARTIAL,
            "两步测到、基线缺 ⇒ 7（判据口径不变）"
        );
        let doc_missing = read_json(&rec.join("nbd_compare.json"));
        for d in doc_missing["scheme_deltas"]
            .as_array()
            .expect("scheme_deltas")
        {
            assert_eq!(
                d["measured_status"].as_str(),
                Some("NOT_RUN"),
                "缺基线录音时 Δ 不能有数：{d}"
            );
            assert!(
                d["measured"].is_null(),
                "缺基线时 measured 必须是 null（不是 0）：{d}"
            );
        }
        let lines_missing: Vec<&str> = doc_missing["delta_lines"]
            .as_array()
            .expect("delta_lines")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            lines_missing
                .iter()
                .filter(|l| l.contains("实测："))
                .all(|l| l.contains("NOT_RUN")),
            "缺 baseline 时实测 Δ 行要写 NOT_RUN：{lines_missing:?}"
        );

        // (c) runsheet 里根本没有基线步：Δ 也是 NOT_RUN（不是 0）
        let no_base = v2_sheet(vec![
            sheet_step(1, "nbd_alpha", "support", &pa),
            sheet_step(2, "nbd_beta", "support", &pb),
        ]);
        io::write_text(
            &sheet_path,
            &serde_json::to_string_pretty(&no_base).expect("序列化"),
        )
        .expect("写 runsheet");
        assert_eq!(
            compare(&dir, &args).expect("compare 没有基线步"),
            0,
            "两个支援步都测到了 ⇒ 0（Δ 算不了不改变「测到没测到」）"
        );
        let doc_nb = read_json(&rec.join("nbd_compare.json"));
        for d in doc_nb["scheme_deltas"].as_array().expect("scheme_deltas") {
            assert_eq!(d["measured_status"].as_str(), Some("NOT_RUN"), "{d}");
            assert_eq!(d["predicted_status"].as_str(), Some("NOT_RUN"), "{d}");
            assert!(d["measured"].is_null(), "{d}");
            assert!(d["predicted"].is_null(), "{d}");
        }
        // 兼容键：没有「支援 vs 基线」这一对时是 null（旧行为），不是 0
        assert!(doc_nb["support_vs_baseline"].is_null());
        let lines_nb: Vec<&str> = doc_nb["delta_lines"]
            .as_array()
            .expect("delta_lines")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            lines_nb
                .iter()
                .filter(|l| l.contains("实测：") || l.contains("预测："))
                .all(|l| l.contains("NOT_RUN")),
            "缺 baseline 步时逐 scheme 的 Δ 行都要写 NOT_RUN：{lines_nb:?}"
        );
        assert!(
            lines_nb.iter().any(|l| l.contains("没有 baseline")),
            "要说明是「runsheet 里没有 baseline 步」而不是含糊的 0：{lines_nb:?}"
        );
    }

    /// 合并后的 runsheet 里各 scheme 的 seed 可以不同：参考必须按**每个步骤自己**重建。
    #[test]
    fn step_reference_uses_each_step_own_seed() {
        let fs = 48_000.0;
        let sheet = json!({"seed": 1, "lead_s": 0.1, "burst_s": 0.4});
        let step = json!({"scheme": "nbd_other", "seed": 2, "lead_s": 0.1, "burst_s": 0.4});
        let mut cache: HashMap<(u64, u64, u64), Option<Vec<f64>>> = HashMap::new();
        let own =
            step_reference(&sheet, &step, fs, &mut cache).expect("步骤自己的 seed 能重建参考");
        assert_eq!(
            own,
            reference_from_parts(2, 0.1, 0.4, fs).expect("step 的参考"),
            "必须按该步骤自己的 seed 重建"
        );
        assert_ne!(
            own,
            reference_from_parts(1, 0.1, 0.4, fs).expect("顶层的参考"),
            "不能串用顶层 seed 的那份参考"
        );
        // 第二次同 key 走缓存，结果不变
        assert_eq!(
            step_reference(&sheet, &step, fs, &mut cache),
            Some(own),
            "缓存不能改变结果"
        );
        // v1 老步骤（没有 seed）：退回顶层那份
        let old_step = json!({"scheme": "nbd_old", "role": "support"});
        assert_eq!(
            step_reference(&sheet, &old_step, fs, &mut cache),
            reference_from_parts(1, 0.1, 0.4, fs),
            "老 runsheet 的步骤退回顶层 seed"
        );
        // 顶层也没有 seed ⇒ None（compare 退回累积能量法）
        assert!(
            step_reference(&json!({}), &json!({"scheme": "nbd_x"}), fs, &mut cache).is_none(),
            "没有 seed 时不能编一个参考出来"
        );
    }
}
