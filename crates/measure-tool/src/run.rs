//! 主测量流程：按摆位循环，每个喇叭放一次、同时采集，逐组做门禁，最后组装 H。
//!
//! 移植自 run_p5.py 的 run_measure（行 577-832）。
//!
//! 结构上刻意保持"IO 全部在外面"：本模块只认识 Emitter trait（真设备 / 合成 dry-run 都是它
//! 的实现），所以整套循环（setup 展开、间隔硬约束、读采集、门禁、H 组装、流偏移）可以在
//! 没有设备的机器上跑完并断言。
//!
//! 对 Python 的偏离（都写在对应位置）：
//! - 不保存 H_perm（逐麦复数谱）：存的是「有效麦平均后的 H」+ 逐麦指标；
//!   Python 的 H_perm 只用于调试，重算成本高（5x7x3x10923 复数，~30 MB）。
//! - 产物是 H_measured.bin + .meta.json，不是 .npz：npz 需要 zip 实现，为零依赖取舍，
//!   元数据里给全了复现所需的形状/频率轴/名称/门限。见 docs 说明。
//! - 缺测组不是静默跳过：既有日志，也有 groups.json/failures.json 记录。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use khaen_calibration::measure::{read_s24_3le_file, ChannelSelection};
use khaen_calibration::microfft::C64;

use crate::emit::{EmitError, EmitRequest, Emitter};
use crate::gates::{analyze_capture, judge, reasons_text, GateFailure};
use crate::json::{obj, Json};
use crate::log::Log;
use crate::offsets::{self, OffsetEstimate};
use crate::plan::{Plan, FS};
use crate::sweep::SweepSpec;
use crate::wakeup::{WakeupConfig, WakeupOutcome};

/// 产物 schema（H_measured.meta.json 的 schema 字段）。
pub const H_SCHEMA: &str = "khaen-measure/H/v1";

/// 运行配置。
#[derive(Clone, Debug, PartialEq)]
pub struct RunConfig {
    /// 产物目录
    pub outdir: PathBuf,
    /// 扫频参数
    pub sweep: SweepSpec,
    /// 播放前预录秒数
    pub lead_s: f64,
    /// 播放后继续录的秒数
    pub tail_s: f64,
    /// 两次发声之间的强制静音（秒）
    pub min_gap_s: f64,
    /// 单次连续发声上限（秒；不得超过 khaen-sound 的 10 s）
    pub max_burst_s: f64,
    /// 反卷积变换长度
    pub nfft: usize,
    /// H 的频率上限（Hz；<=0 表示全带）
    pub f_max_hz: f64,
    /// 是否保留原始采集
    pub keep_raw: bool,
    /// 低音炮唤醒阶段（正式测量前的低频前奏）。
    pub wakeup: WakeupConfig,
}

impl Default for RunConfig {
    fn default() -> RunConfig {
        RunConfig {
            outdir: PathBuf::from("khaen-measure-out"),
            sweep: SweepSpec::default(),
            lead_s: 1.5,
            tail_s: 1.5,
            min_gap_s: 2.0,
            max_burst_s: 10.0,
            nfft: crate::plan::N_FFT,
            f_max_hz: 1_000.0,
            keep_raw: true,
            wakeup: WakeupConfig::default(),
        }
    }
}

/// 一组测量结果。
#[derive(Clone, Debug, PartialEq)]
pub struct GroupOutcome {
    /// setup 序号（1-based）
    pub setup: usize,
    /// 喇叭名
    pub speaker: String,
    /// 喇叭播放通道
    pub speaker_ch: usize,
    /// 麦名
    pub mic: String,
    /// 测点名
    pub position: String,
    /// 门禁不通过的理由（空 = 通过）
    pub reasons: Vec<GateFailure>,
    /// SNR（dB）
    pub snr_db: f64,
    /// 采集峰值
    pub cap_peak: f64,
    /// IR 峰位（-1 = 无数据）
    pub peak_idx: i64,
    /// IR 峰值
    pub peak_ir: f64,
}

impl GroupOutcome {
    /// 是否通过门禁。
    pub fn passed(&self) -> bool {
        self.reasons.is_empty()
    }

    /// 状态字符串（OK / FAILED）。
    pub fn status(&self) -> &'static str {
        if self.passed() {
            "OK"
        } else {
            "FAILED"
        }
    }
}

/// 一轮测量的全部结果。
#[derive(Clone, Debug, PartialEq)]
pub struct Measurement {
    /// 测点数
    pub n_positions: usize,
    /// 喇叭数
    pub n_speakers: usize,
    /// 麦数
    pub n_mics: usize,
    /// 频点步长（Hz）
    pub f_step_hz: f64,
    /// 合成后的 H：pos x speaker x bin（复数，只保留 <= f_max 的频点）
    pub h: Vec<C64>,
    /// 每个 (位置, 喇叭) 参与平均的有效麦数
    pub count: Vec<usize>,
    /// 有效标记：pos x speaker x mic
    pub valid: Vec<bool>,
    /// 逐组 SNR
    pub snr_db: Vec<f64>,
    /// 逐组采集峰值
    pub cap_peak: Vec<f64>,
    /// 逐组 IR 峰位（-1 = 无数据）
    pub peak_idx: Vec<i64>,
    /// 逐组 IR 峰值
    pub peak_ir: Vec<f64>,
    /// 全部组的结果（含失败）
    pub groups: Vec<GroupOutcome>,
    /// 采集流偏移估计
    pub offsets: OffsetEstimate,
    /// 实际发声次数
    pub bursts: usize,
    /// 累计可听时长（秒）
    pub audible_total_s: f64,
    /// 实际最小静音间隔（秒；没有第二组时为 None）
    pub min_gap_observed_s: Option<f64>,
    /// 逐喇叭的唤醒阶段结果（未开启时为空；产物里要写明「未执行」）。
    pub wakeup: Vec<WakeupOutcome>,
}

impl Measurement {
    /// 频点个数（= 选中的 bin 数）。
    pub fn n_bins(&self) -> usize {
        if self.n_positions == 0 || self.n_speakers == 0 || self.f_step_hz <= 0.0 {
            return 0;
        }
        self.h.len() / (self.n_positions * self.n_speakers)
    }

    /// bin 下标 -> 频率（Hz）。
    pub fn frequency_hz(&self, bin: usize) -> f64 {
        bin as f64 * self.f_step_hz
    }

    /// 取某个 (位置, 喇叭, bin) 的 H。
    pub fn h_at(&self, position: usize, speaker: usize, bin: usize) -> C64 {
        let bins = self.n_bins();
        self.h[(position * self.n_speakers + speaker) * bins + bin]
    }

    /// 有效标记下标。
    pub fn index3(&self, position: usize, speaker: usize, mic: usize) -> usize {
        (position * self.n_speakers + speaker) * self.n_mics + mic
    }

    /// 通过的组数。
    pub fn passed_groups(&self) -> usize {
        self.groups.iter().filter(|group| group.passed()).count()
    }

    /// 失败的组。
    pub fn failed_groups(&self) -> Vec<&GroupOutcome> {
        self.groups.iter().filter(|group| !group.passed()).collect()
    }

    /// 成功的 (位置, 喇叭) 组合数（至少一只麦有效）。
    pub fn covered_pairs(&self) -> usize {
        self.count.iter().filter(|count| **count > 0).count()
    }
}

/// 运行错误。
#[derive(Clone, Debug, PartialEq)]
pub enum RunError {
    /// 出声道失败
    Emit(EmitError),
    /// 本地 IO 失败
    Io(String),
    /// 采集解码失败
    Decode(String),
    /// 分析失败
    Analyze(String),
    /// 配置不自洽
    Config(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Emit(error) => write!(f, "{error}"),
            RunError::Io(error) => write!(f, "IO：{error}"),
            RunError::Decode(error) => write!(f, "采集解码失败：{error}"),
            RunError::Analyze(error) => write!(f, "分析失败：{error}"),
            RunError::Config(error) => write!(f, "配置不自洽：{error}"),
        }
    }
}

impl std::error::Error for RunError {}

/// 距上次发声结束还需要等多久（纯函数，秒）。
///
/// 这是"任意两次发声之间强制静音"的唯一算术：与用户的 10 s 连续发声上限配套，
/// 目的不是省时间而是别把断续的扫频连成一段长声。
pub fn gap_wait_seconds(now_s: f64, last_end_s: Option<f64>, min_gap_s: f64) -> f64 {
    match last_end_s {
        Some(last) => (last + min_gap_s - now_s).max(0.0),
        None => 0.0,
    }
}

/// 强制静音间隔。
struct GapKeeper {
    origin: Instant,
    last_end_s: Option<f64>,
    min_gap_s: f64,
    gaps: Vec<f64>,
}

impl GapKeeper {
    fn new(min_gap_s: f64) -> GapKeeper {
        GapKeeper {
            origin: Instant::now(),
            last_end_s: None,
            min_gap_s,
            gaps: Vec::new(),
        }
    }

    fn now_s(&self) -> f64 {
        self.origin.elapsed().as_secs_f64()
    }

    /// 等到距上次发声结束 >= min_gap_s，记录实际间隔。
    fn wait(&mut self, log: &mut Log) {
        let now = self.now_s();
        let wait = gap_wait_seconds(now, self.last_end_s, self.min_gap_s);
        if wait > 0.0 {
            std::thread::sleep(Duration::from_secs_f64(wait));
        }
        let Some(last_end) = self.last_end_s else {
            return;
        };
        let gap = self.now_s() - last_end;
        self.gaps.push(gap);
        log.line(&format!(
            "    静音间隔 {gap:.2} s（要求 >= {:.2} s）{}",
            self.min_gap_s,
            if gap + 1e-3 >= self.min_gap_s {
                "OK"
            } else {
                "!! 不足"
            }
        ));
    }

    fn record_end(&mut self) {
        self.last_end_s = Some(self.now_s());
    }

    fn min(&self) -> Option<f64> {
        self.gaps
            .iter()
            .cloned()
            .fold(None, |acc: Option<f64>, gap| {
                Some(match acc {
                    Some(current) if current <= gap => current,
                    _ => gap,
                })
            })
    }
}

/// 跑一整轮测量。
pub fn run(
    plan: &Plan,
    config: &RunConfig,
    emitter: &mut dyn Emitter,
    log: &mut Log,
) -> Result<Measurement, RunError> {
    let reference = config.sweep.samples();
    if reference.is_empty() {
        return Err(RunError::Config("扫频长度为 0".to_string()));
    }
    let burst_s = reference.len() as f64 / FS;
    if burst_s > config.max_burst_s + 1e-9 {
        return Err(RunError::Config(format!(
            "扫频 {burst_s:.2} s 超过单次发声上限 {:.2} s —— 拒绝启动",
            config.max_burst_s
        )));
    }
    if !config.nfft.is_power_of_two() {
        return Err(RunError::Config(format!(
            "变换长度 {} 不是 2 的幂",
            config.nfft
        )));
    }
    if reference.len() > config.nfft {
        return Err(RunError::Config(format!(
            "扫频 {} 点超过变换长度 {}",
            reference.len(),
            config.nfft
        )));
    }
    config
        .wakeup
        .check(config.max_burst_s)
        .map_err(RunError::Config)?;
    // 唤醒前奏不得比测量扫频更响。
    //
    // 前奏是 8 s **持续低频**，是整个流程里最容易扰邻的一段；低音炮只需要「有能量」被叫醒，
    // 不需要更响。把它设成比测量还响，是纯粹的风险没有对应的收益，所以在启动前直接拒。
    if config.wakeup.enabled && config.wakeup.amp_db > config.sweep.amp_db + 1e-9 {
        return Err(RunError::Config(format!(
            "唤醒前奏 {:.1} dBFS 高于测量扫频 {:.1} dBFS —— 前奏是 {:.1} s 持续低频，不能比测量更响",
            config.wakeup.amp_db,
            config.sweep.amp_db,
            config.wakeup.seconds
        )));
    }

    // 变换长度必须装得下整个峰位窗：否则采集会被截断到 nfft，直达声绕回窗口头部，
    // 每组都会"峰位越界 + SNR 崩"（Python 版默认 nfft=2^19 >= 采集窗，所以没暴露）。
    let (_, peak_hi) = crate::gates::peak_window(config.lead_s, &plan.gates);
    if peak_hi >= config.nfft as i64 {
        return Err(RunError::Config(format!(
            "变换长度 {} 小于峰位窗上界 {}：直达声会绕回窗口头部，请提高 --nfft（默认 {}）",
            config.nfft,
            peak_hi,
            crate::plan::N_FFT
        )));
    }

    let outdir = config.outdir.clone();
    let capture_dir = outdir.join("captures");
    std::fs::create_dir_all(&capture_dir)
        .map_err(|error| RunError::Io(format!("建目录 {}: {error}", capture_dir.display())))?;

    let n_positions = plan.positions.len();
    let n_speakers = plan.speakers.len();
    let n_mics = plan.mics.len();
    if n_positions == 0 || n_speakers == 0 || n_mics == 0 {
        return Err(RunError::Config("计划的测点/喇叭/麦不能为空".to_string()));
    }

    // 频率选择：与 Python 一致，f_full = rfftfreq(nfft, 1/FS) 后取 f <= f_max。
    let f_step_hz = FS / config.nfft as f64;
    let total_bins = config.nfft / 2 + 1;
    let n_bins = if config.f_max_hz > 0.0 {
        let limit = (config.f_max_hz / f_step_hz).floor() as usize + 1;
        limit.min(total_bins)
    } else {
        total_bins
    };

    let mut h_sum = vec![C64::new(0.0, 0.0); n_positions * n_speakers * n_bins];
    let mut count = vec![0usize; n_positions * n_speakers];
    let mut valid = vec![false; n_positions * n_speakers * n_mics];
    let mut snr_db = vec![f64::NAN; n_positions * n_speakers * n_mics];
    let mut cap_peak = vec![f64::NAN; n_positions * n_speakers * n_mics];
    let mut peak_idx = vec![-1i64; n_positions * n_speakers * n_mics];
    let mut peak_ir = vec![f64::NAN; n_positions * n_speakers * n_mics];
    let mut groups: Vec<GroupOutcome> = Vec::new();
    let mut gap_keeper = GapKeeper::new(config.min_gap_s);
    let mut bursts = 0usize;
    let mut audible_total_s = 0.0f64;
    let mut wakeups: Vec<WakeupOutcome> = Vec::new();
    let mut woken: Vec<usize> = Vec::new();

    log.line(&format!(
        "{} | 出口：{}",
        config.sweep.describe(),
        emitter.describe()
    ));
    log.line(&format!(
        "变换长度 {}（{} 个频点，f 上限 {:.0} Hz）；采集窗 ceil(lead+burst+tail)+1 = {:.0} s",
        config.nfft,
        n_bins,
        config.f_max_hz,
        (config.lead_s + burst_s + config.tail_s).ceil() + 1.0
    ));

    let burst_wav = outdir.join("_burst.wav");
    let wakeup_wav = outdir.join("_wakeup.wav");
    for setup_index in 0..plan.setups.len() {
        let mapping = plan.setup_mapping(setup_index);
        if mapping.is_empty() {
            log.line(&format!("Setup {}：没有任何麦在位，跳过", setup_index + 1));
            continue;
        }
        let setup_names: Vec<String> = mapping
            .iter()
            .map(|(mic, position)| {
                format!(
                    "{}@{}",
                    plan.mics[*mic].name, plan.positions[*position].name
                )
            })
            .collect();
        log.line("");
        log.line(&"-".repeat(74));
        log.line(&format!(
            "Setup {}/{}：{}",
            setup_index + 1,
            plan.setups.len(),
            setup_names.join(", ")
        ));
        log.line(&"-".repeat(74));
        let streams = plan.setup_streams(setup_index);

        for (speaker_index, speaker) in plan.speakers.iter().enumerate() {
            let tag = format!("s{}_{}_spk{}", setup_index + 1, speaker.name, speaker.ch);
            crate::sweep::write_play_wav(
                &burst_wav,
                &reference,
                speaker.ch,
                crate::plan::NCH_PLAY,
                FS as u32,
            )
            .map_err(|error| RunError::Io(format!("写 {}: {error}", burst_wav.display())))?;
            log.line("");
            log.line(&format!(
                "[{}/{}] 喇叭 {} (play ch {})",
                speaker_index + 1,
                n_speakers,
                speaker.name,
                speaker.ch
            ));
            // ---- 唤醒阶段 ----
            //
            // 每只喇叭在**整轮运行里只做一次**（换 setup 不重做）：唤醒是功放/炮的待机状态，
            // 一旦被叫醒就保持，重复做只是白烧声音预算（7 只 x 8 s x N 个 setup）。
            //
            // 不做唤醒的后果不是报错，而是**静音被当成测量结果**：见 wakeup 模块文档。
            if config.wakeup.enabled && !woken.contains(&speaker_index) {
                let prelude = crate::wakeup::prelude_samples(&config.wakeup, FS);
                crate::sweep::write_play_wav(
                    &wakeup_wav,
                    &prelude,
                    speaker.ch,
                    crate::plan::NCH_PLAY,
                    FS as u32,
                )
                .map_err(|error| RunError::Io(format!("写 {}: {error}", wakeup_wav.display())))?;
                log.line(&format!(
                    "  唤醒前奏 {:.1} s：{}（{:.0}–{:.0} Hz，种子 {}）",
                    config.wakeup.seconds,
                    config.wakeup.signal_id(),
                    config.wakeup.f_lo_hz,
                    config.wakeup.f_hi_hz,
                    config.wakeup.seed
                ));
                gap_keeper.wait(log);
                let mut outcome =
                    WakeupOutcome::skipped(&speaker.name, speaker.ch, config.wakeup.seconds);
                let request = EmitRequest {
                    setup: setup_index,
                    speaker: speaker_index,
                    tag: format!("s{}_spk{}_wake", setup_index + 1, speaker.name),
                    wav: wakeup_wav.clone(),
                    capture_dir: capture_dir.clone(),
                    lead_s: config.wakeup.lead_s,
                    tail_s: config.wakeup.tail_s,
                    burst_s: config.wakeup.burst_s(),
                    streams: streams.clone(),
                };
                match emitter.emit(&request) {
                    Ok(output) => {
                        gap_keeper.record_end();
                        // 唤醒也是声音：必须计入可听总量与发声次数，否则预算账是假的。
                        bursts += 1;
                        audible_total_s += output.planned_s;
                        outcome.executed = true;
                        outcome.audible_s = output.planned_s;
                        outcome.signal = config.wakeup.signal_id().to_string();
                        for (mic, _position) in &mapping {
                            let mic_spec = &plan.mics[*mic];
                            let Some(stream) = plan.stream_of(mic_spec) else {
                                continue;
                            };
                            let Some(path) = output.capture_of(&stream.name) else {
                                log.line(&format!("    !! 流 {} 没有唤醒采集文件", stream.name));
                                continue;
                            };
                            let recording = match read_s24_3le_file(
                                path,
                                stream.nch,
                                ChannelSelection::Single(mic_spec.ch),
                            ) {
                                Ok(recording) => recording,
                                Err(error) => {
                                    log.line(&format!(
                                        "    !! 唤醒采集读取失败 {}: {error}",
                                        path.display()
                                    ));
                                    continue;
                                }
                            };
                            let judged = crate::wakeup::analyze_stream(
                                &stream.name,
                                &mic_spec.name,
                                &recording.samples,
                                &config.wakeup,
                                &plan.gates,
                                FS,
                            );
                            log.line(&format!(
                                "    {:9} 唤醒 {:<8} 启动={:<9} 峰值={:.4} 噪声={:.5}",
                                mic_spec.name,
                                if judged.responded { "OK" } else { "无响应" },
                                match judged.startup_ms {
                                    Some(ms) => format!("{ms:.0} ms"),
                                    None => "-".to_string(),
                                },
                                judged.peak,
                                judged.noise_rms
                            ));
                            outcome.streams.push(judged);
                        }
                        if !outcome.responded() {
                            log.line(&format!(
                                "    !! 唤醒后 {} 仍无响应：这只喇叭的数据不可信，不要当有效测量用",
                                speaker.name
                            ));
                        }
                    }
                    Err(error) => {
                        gap_keeper.record_end();
                        log.line(&format!(
                            "  !! 唤醒发声失败：{error} —— 继续测量，但本喇叭结果存疑"
                        ));
                    }
                }
                woken.push(speaker_index);
                wakeups.push(outcome);
            }

            gap_keeper.wait(log);
            let request = EmitRequest {
                setup: setup_index,
                speaker: speaker_index,
                tag: tag.clone(),
                wav: burst_wav.clone(),
                capture_dir: capture_dir.clone(),
                lead_s: config.lead_s,
                tail_s: config.tail_s,
                burst_s,
                streams: streams.clone(),
            };
            let emitted = emitter.emit(&request);
            gap_keeper.record_end();
            let output = match emitted {
                Ok(output) => output,
                Err(error) => {
                    // 与 Python 一致：本组记为 FAILED 后继续，不中断整轮。
                    log.line(&format!(
                        "  !! 本组播放/采集失败：{error} —— 记为 FAILED 后继续"
                    ));
                    for (mic, position) in &mapping {
                        groups.push(GroupOutcome {
                            setup: setup_index + 1,
                            speaker: speaker.name.clone(),
                            speaker_ch: speaker.ch,
                            mic: plan.mics[*mic].name.clone(),
                            position: plan.positions[*position].name.clone(),
                            reasons: vec![GateFailure::BurstFailed {
                                message: error.to_string(),
                            }],
                            snr_db: f64::NAN,
                            cap_peak: f64::NAN,
                            peak_idx: -1,
                            peak_ir: f64::NAN,
                        });
                    }
                    continue;
                }
            };
            bursts += 1;
            audible_total_s += output.planned_s;

            for (mic, position) in &mapping {
                let mic_spec = &plan.mics[*mic];
                let Some(stream) = plan.stream_of(mic_spec) else {
                    return Err(RunError::Config(format!(
                        "麦 {} 的采集流 {} 不存在",
                        mic_spec.name, mic_spec.stream
                    )));
                };
                let Some(capture_path) = output.capture_of(&stream.name) else {
                    log.line(&format!(
                        "  !! 流 {} 没有采集文件，麦 {} 记为 empty_capture",
                        stream.name, mic_spec.name
                    ));
                    groups.push(GroupOutcome {
                        setup: setup_index + 1,
                        speaker: speaker.name.clone(),
                        speaker_ch: speaker.ch,
                        mic: mic_spec.name.clone(),
                        position: plan.positions[*position].name.clone(),
                        reasons: vec![GateFailure::EmptyCapture],
                        snr_db: f64::NAN,
                        cap_peak: 0.0,
                        peak_idx: -1,
                        peak_ir: f64::NAN,
                    });
                    continue;
                };
                let recording = read_s24_3le_file(
                    capture_path,
                    stream.nch,
                    ChannelSelection::Single(mic_spec.ch),
                )
                .map_err(|error| {
                    RunError::Decode(format!(
                        "{} 流 {} 通道 {}: {error}",
                        capture_path.display(),
                        stream.name,
                        mic_spec.ch
                    ))
                })?;
                let index = (position * n_speakers + speaker_index) * n_mics + mic;
                let metrics = match analyze_capture(
                    &recording.samples,
                    &reference,
                    config.lead_s,
                    &plan.gates,
                    config.nfft,
                ) {
                    Ok(metrics) => metrics,
                    Err(error) => {
                        log.line(&format!(
                            "    {:9} @{:4} 分析失败：{error} <- 记为 FAILED",
                            mic_spec.name, plan.positions[*position].name
                        ));
                        groups.push(GroupOutcome {
                            setup: setup_index + 1,
                            speaker: speaker.name.clone(),
                            speaker_ch: speaker.ch,
                            mic: mic_spec.name.clone(),
                            position: plan.positions[*position].name.clone(),
                            reasons: vec![GateFailure::EmptyCapture],
                            snr_db: f64::NAN,
                            cap_peak: 0.0,
                            peak_idx: -1,
                            peak_ir: f64::NAN,
                        });
                        continue;
                    }
                };
                let reasons = judge(&metrics, config.lead_s, &plan.gates);
                snr_db[index] = metrics.snr_db;
                cap_peak[index] = metrics.cap_peak;
                peak_idx[index] = metrics.peak_idx as i64;
                peak_ir[index] = metrics.peak_ir;
                let pair = position * n_speakers + speaker_index;
                if reasons.is_empty() {
                    valid[index] = true;
                    count[pair] += 1;
                    let base = pair * n_bins;
                    for bin in 0..n_bins {
                        let current = h_sum[base + bin];
                        let addition = metrics.spectrum[bin];
                        h_sum[base + bin] =
                            C64::new(current.re + addition.re, current.im + addition.im);
                    }
                }
                log.line(&format!(
                    "    {:9} @{:4} peak_idx={:<7} SNR={:6.1} dB cap_peak={:.4} {}{}",
                    mic_spec.name,
                    plan.positions[*position].name,
                    metrics.peak_idx,
                    metrics.snr_db,
                    metrics.cap_peak,
                    if reasons.is_empty() { "OK" } else { "FAILED" },
                    if reasons.is_empty() {
                        String::new()
                    } else {
                        format!(" <- {}", reasons_text(&reasons))
                    }
                ));
                groups.push(GroupOutcome {
                    setup: setup_index + 1,
                    speaker: speaker.name.clone(),
                    speaker_ch: speaker.ch,
                    mic: mic_spec.name.clone(),
                    position: plan.positions[*position].name.clone(),
                    reasons,
                    snr_db: metrics.snr_db,
                    cap_peak: metrics.cap_peak,
                    peak_idx: metrics.peak_idx as i64,
                    peak_ir: metrics.peak_ir,
                });
            }
            if !config.keep_raw {
                for stream_name in &streams {
                    if let Some(path) = output.capture_of(stream_name) {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_file(&burst_wav);

    // 平均：只对有效麦求均值（与 Python 的 got = [mi for mi if valid] 一致）
    let mut h = vec![C64::new(0.0, 0.0); n_positions * n_speakers * n_bins];
    for pair in 0..n_positions * n_speakers {
        let total = count[pair];
        if total == 0 {
            continue;
        }
        for bin in 0..n_bins {
            let sum = h_sum[pair * n_bins + bin];
            h[pair * n_bins + bin] = C64::new(sum.re / total as f64, sum.im / total as f64);
        }
    }

    // 相对流偏移
    let mut observations: Vec<Vec<f64>> = vec![Vec::new(); n_mics];
    for position in 0..n_positions {
        for speaker_index in 0..n_speakers {
            for (mic, slot) in observations.iter_mut().enumerate() {
                let index = (position * n_speakers + speaker_index) * n_mics + mic;
                if valid[index] && peak_idx[index] >= 0 {
                    slot.push(peak_idx[index] as f64);
                }
            }
        }
    }
    let estimate = offsets::estimate(&observations, FS);
    log.line("");
    let mic_names: Vec<String> = plan.mics.iter().map(|mic| mic.name.clone()).collect();
    for line in offsets::describe(&mic_names, &estimate).lines() {
        log.line(line);
    }
    log.line(&format!(
        "  相对采集流偏移（样本，参考 = 第一只麦）：{:?}",
        estimate.relative
    ));

    let measurement = Measurement {
        n_positions,
        n_speakers,
        n_mics,
        f_step_hz,
        h,
        count,
        valid,
        snr_db,
        cap_peak,
        peak_idx,
        peak_ir,
        groups,
        offsets: estimate,
        bursts,
        audible_total_s,
        min_gap_observed_s: gap_keeper.min(),
        wakeup: wakeups,
    };

    write_artifacts(plan, config, &measurement, log)?;
    Ok(measurement)
}

/// 唤醒阶段的 JSON（产物里必须写明「执行了没有、启动了多久」）。
fn wakeup_json(measurement: &Measurement) -> Json {
    Json::Arr(
        measurement
            .wakeup
            .iter()
            .map(|item| {
                obj(vec![
                    ("speaker".to_string(), Json::s(&item.speaker)),
                    ("channel".to_string(), Json::Num(item.channel as f64)),
                    ("executed".to_string(), Json::Bool(item.executed)),
                    ("requested_s".to_string(), Json::Num(item.requested_s)),
                    ("audible_s".to_string(), Json::Num(item.audible_s)),
                    ("signal".to_string(), Json::s(&item.signal)),
                    ("responded".to_string(), Json::Bool(item.responded())),
                    (
                        "slowest_startup_ms".to_string(),
                        match item.slowest_startup_ms() {
                            Some(value) => Json::Num(value),
                            None => Json::Null,
                        },
                    ),
                    (
                        "streams".to_string(),
                        Json::Arr(
                            item.streams
                                .iter()
                                .map(|stream| {
                                    obj(vec![
                                        ("stream".to_string(), Json::s(&stream.stream)),
                                        ("mic".to_string(), Json::s(&stream.mic)),
                                        ("responded".to_string(), Json::Bool(stream.responded)),
                                        (
                                            "startup_ms".to_string(),
                                            match stream.startup_ms {
                                                Some(value) => Json::Num(value),
                                                None => Json::Null,
                                            },
                                        ),
                                        ("peak".to_string(), Json::Num(stream.peak)),
                                        ("noise_rms".to_string(), Json::Num(stream.noise_rms)),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                ])
            })
            .collect(),
    )
}
/// 写产物（H_measured.bin / H_measured.meta.json / groups.json / failures.json）。
pub fn write_artifacts(
    plan: &Plan,
    config: &RunConfig,
    measurement: &Measurement,
    log: &mut Log,
) -> Result<(), RunError> {
    let outdir = &config.outdir;
    std::fs::create_dir_all(outdir)
        .map_err(|error| RunError::Io(format!("建目录 {}: {error}", outdir.display())))?;

    // ---- H_measured.bin：pos x speaker x bin 的 (re,im) 小端 f32 对 ----
    let mut bytes = Vec::with_capacity(measurement.h.len() * 8);
    for value in &measurement.h {
        bytes.extend_from_slice(&(value.re as f32).to_le_bytes());
        bytes.extend_from_slice(&(value.im as f32).to_le_bytes());
    }
    let bin_path = outdir.join("H_measured.bin");
    std::fs::write(&bin_path, &bytes)
        .map_err(|error| RunError::Io(format!("写 {}: {error}", bin_path.display())))?;

    // ---- H_measured.meta.json ----
    let meta = vec![
        ("schema".to_string(), Json::s(H_SCHEMA)),
        ("tool".to_string(), Json::s("khaen-measure")),
        (
            "created_epoch_s".to_string(),
            Json::Num(crate::device::now_epoch_s() as f64),
        ),
        ("fs".to_string(), Json::Num(FS)),
        ("nfft".to_string(), Json::Num(config.nfft as f64)),
        ("n_bins".to_string(), Json::Num(measurement.n_bins() as f64)),
        ("f_step_hz".to_string(), Json::Num(measurement.f_step_hz)),
        (
            "n_positions".to_string(),
            Json::Num(measurement.n_positions as f64),
        ),
        (
            "n_speakers".to_string(),
            Json::Num(measurement.n_speakers as f64),
        ),
        ("n_mics".to_string(), Json::Num(measurement.n_mics as f64)),
        ("bursts".to_string(), Json::Num(measurement.bursts as f64)),
        (
            "audible_total_s".to_string(),
            Json::Num(measurement.audible_total_s),
        ),
        (
            "wakeup_executed".to_string(),
            Json::Bool(measurement.wakeup.iter().any(|item| item.executed)),
        ),
        ("wakeup".to_string(), wakeup_json(measurement)),
        (
            "h_layout".to_string(),
            Json::s("pos, speaker, bin -> (f32 re, f32 im) little-endian"),
        ),
        (
            "sweep".to_string(),
            obj(vec![
                ("f1".to_string(), Json::Num(config.sweep.f1)),
                ("f2".to_string(), Json::Num(config.sweep.f2)),
                ("seconds".to_string(), Json::Num(config.sweep.seconds)),
                ("fade_s".to_string(), Json::Num(config.sweep.fade_s)),
                ("amp_db".to_string(), Json::Num(config.sweep.amp_db)),
                ("tikhonov".to_string(), Json::Num(crate::plan::TIKHONOV)),
            ]),
        ),
        (
            "gates".to_string(),
            obj(vec![
                ("peak_min".to_string(), Json::Num(plan.gates.peak_min)),
                ("snr_min".to_string(), Json::Num(plan.gates.snr_min)),
                ("clip_abs".to_string(), Json::Num(plan.gates.clip_abs)),
                (
                    "peak_pos_lo_ms".to_string(),
                    Json::Num(plan.gates.peak_pos_lo_ms),
                ),
                (
                    "peak_pos_hi_ms".to_string(),
                    Json::Num(plan.gates.peak_pos_hi_ms),
                ),
                ("noise_sec".to_string(), Json::Num(plan.gates.noise_sec)),
            ]),
        ),
        (
            "lead_tail".to_string(),
            obj(vec![
                ("lead_s".to_string(), Json::Num(config.lead_s)),
                ("tail_s".to_string(), Json::Num(config.tail_s)),
                ("min_gap_s".to_string(), Json::Num(config.min_gap_s)),
            ]),
        ),
        (
            "lis".to_string(),
            Json::Arr(vec![
                Json::Num(plan.lis[0]),
                Json::Num(plan.lis[1]),
                Json::Num(plan.lis[2]),
            ]),
        ),
        (
            "positions".to_string(),
            Json::Arr(
                plan.positions
                    .iter()
                    .map(|position| {
                        let absolute = position.absolute(plan.lis);
                        obj(vec![
                            ("name".to_string(), Json::s(position.name.clone())),
                            ("desc".to_string(), Json::s(position.desc.clone())),
                            (
                                "offset".to_string(),
                                Json::Arr(vec![
                                    Json::Num(position.offset[0]),
                                    Json::Num(position.offset[1]),
                                    Json::Num(position.offset[2]),
                                ]),
                            ),
                            (
                                "absolute".to_string(),
                                Json::Arr(vec![
                                    Json::Num(absolute[0]),
                                    Json::Num(absolute[1]),
                                    Json::Num(absolute[2]),
                                ]),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "speakers".to_string(),
            Json::Arr(
                plan.speakers
                    .iter()
                    .map(|speaker| {
                        obj(vec![
                            ("name".to_string(), Json::s(speaker.name.clone())),
                            ("ch".to_string(), Json::Num(speaker.ch as f64)),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "mics".to_string(),
            Json::Arr(
                plan.mics
                    .iter()
                    .map(|mic| {
                        obj(vec![
                            ("name".to_string(), Json::s(mic.name.clone())),
                            ("stream".to_string(), Json::s(mic.stream.clone())),
                            ("ch".to_string(), Json::Num(mic.ch as f64)),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "setups".to_string(),
            Json::Arr(
                plan.setups
                    .iter()
                    .map(|setup| {
                        Json::Arr(
                            setup
                                .iter()
                                .map(|slot| {
                                    obj(vec![
                                        ("mic".to_string(), Json::s(slot.mic.clone())),
                                        ("pos".to_string(), Json::s(slot.pos.clone())),
                                    ])
                                })
                                .collect(),
                        )
                    })
                    .collect(),
            ),
        ),
        (
            "valid".to_string(),
            Json::Arr(
                measurement
                    .valid
                    .iter()
                    .map(|flag| Json::Bool(*flag))
                    .collect(),
            ),
        ),
        (
            "h_count".to_string(),
            Json::Arr(
                measurement
                    .count
                    .iter()
                    .map(|count| Json::Num(*count as f64))
                    .collect(),
            ),
        ),
        (
            "snr_db".to_string(),
            Json::Arr(
                measurement
                    .snr_db
                    .iter()
                    .map(|value| Json::Num(*value))
                    .collect(),
            ),
        ),
        (
            "cap_peak".to_string(),
            Json::Arr(
                measurement
                    .cap_peak
                    .iter()
                    .map(|value| Json::Num(*value))
                    .collect(),
            ),
        ),
        (
            "peak_idx".to_string(),
            Json::Arr(
                measurement
                    .peak_idx
                    .iter()
                    .map(|value| Json::Num(*value as f64))
                    .collect(),
            ),
        ),
        (
            "peak_ir".to_string(),
            Json::Arr(
                measurement
                    .peak_ir
                    .iter()
                    .map(|value| Json::Num(*value))
                    .collect(),
            ),
        ),
        (
            "stream_offset_samples".to_string(),
            Json::Arr(
                measurement
                    .offsets
                    .relative
                    .iter()
                    .map(|value| Json::Num(*value as f64))
                    .collect(),
            ),
        ),
        (
            "stream_offset_detail".to_string(),
            Json::Arr(
                measurement
                    .offsets
                    .mics
                    .iter()
                    .map(|mic| {
                        obj(vec![
                            (
                                "median_samples".to_string(),
                                mic.median_samples.map(Json::Num).unwrap_or(Json::Null),
                            ),
                            ("spread_samples".to_string(), Json::Num(mic.spread_samples)),
                            (
                                "observations".to_string(),
                                Json::Num(mic.observations as f64),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ),
    ];
    let meta_json = Json::Obj(meta);
    let meta_path = outdir.join("H_measured.meta.json");
    std::fs::write(&meta_path, meta_json.to_pretty(1) + "\n")
        .map_err(|error| RunError::Io(format!("写 {}: {error}", meta_path.display())))?;

    // ---- groups.json / failures.json ----
    let group_json = |group: &GroupOutcome| {
        obj(vec![
            ("setup".to_string(), Json::Num(group.setup as f64)),
            ("speaker".to_string(), Json::s(group.speaker.clone())),
            ("speaker_ch".to_string(), Json::Num(group.speaker_ch as f64)),
            ("mic".to_string(), Json::s(group.mic.clone())),
            ("position".to_string(), Json::s(group.position.clone())),
            ("status".to_string(), Json::s(group.status())),
            (
                "reasons".to_string(),
                Json::Arr(
                    group
                        .reasons
                        .iter()
                        .map(|reason| Json::s(reason.to_string()))
                        .collect(),
                ),
            ),
            ("snr_db".to_string(), Json::Num(group.snr_db)),
            ("cap_peak".to_string(), Json::Num(group.cap_peak)),
            ("peak_idx".to_string(), Json::Num(group.peak_idx as f64)),
            ("peak_ir".to_string(), Json::Num(group.peak_ir)),
        ])
    };
    let failed: Vec<&GroupOutcome> = measurement.failed_groups();
    let groups_path = outdir.join("groups.json");
    std::fs::write(
        &groups_path,
        obj(vec![
            ("tool".to_string(), Json::s("khaen-measure")),
            (
                "n_groups".to_string(),
                Json::Num(measurement.groups.len() as f64),
            ),
            (
                "n_passed".to_string(),
                Json::Num(measurement.passed_groups() as f64),
            ),
            ("n_failed".to_string(), Json::Num(failed.len() as f64)),
            (
                "groups".to_string(),
                Json::Arr(measurement.groups.iter().map(group_json).collect()),
            ),
        ])
        .to_pretty(1)
            + "\n",
    )
    .map_err(|error| RunError::Io(format!("写 {}: {error}", groups_path.display())))?;

    let failures_path = outdir.join("failures.json");
    std::fs::write(
        &failures_path,
        obj(vec![
            ("tool".to_string(), Json::s("khaen-measure")),
            (
                "n_groups".to_string(),
                Json::Num(measurement.groups.len() as f64),
            ),
            ("n_failed".to_string(), Json::Num(failed.len() as f64)),
            (
                "failures".to_string(),
                Json::Arr(failed.iter().map(|group| group_json(group)).collect()),
            ),
        ])
        .to_pretty(1)
            + "\n",
    )
    .map_err(|error| RunError::Io(format!("写 {}: {error}", failures_path.display())))?;

    log.line("");
    log.line(&format!(
        "H 已写 {}（{} 个频点，{} 个 (位置,喇叭) 组合，缺测 {} 个）",
        bin_path.display(),
        measurement.n_bins(),
        measurement.n_positions * measurement.n_speakers,
        measurement.n_positions * measurement.n_speakers - measurement.covered_pairs()
    ));
    log.line(&format!("元数据 {}", meta_path.display()));
    log.line(&format!(
        "{} 与 {} 已写（失败 {} / {} 组）",
        groups_path.display(),
        failures_path.display(),
        failed.len(),
        measurement.groups.len()
    ));
    Ok(())
}

/// 汇总文本（对应 Python run_measure 末尾的「汇总」段落）。
pub fn summarize(plan: &Plan, measurement: &Measurement) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let passed = measurement.passed_groups();
    let failed = measurement.failed_groups();
    let _ = writeln!(
        out,
        "成功 {} 组 / 失败 {} 组（共 {} 组）",
        passed,
        failed.len(),
        measurement.groups.len()
    );
    let min_gap = measurement
        .min_gap_observed_s
        .map(|gap| format!("{gap:.2} s"))
        .unwrap_or_else(|| "n/a（只有一组）".to_string());
    let _ = writeln!(
        out,
        "发声 {} 次（含唤醒），累计可听 {:.2} s，最小静音间隔 {}",
        measurement.bursts, measurement.audible_total_s, min_gap
    );
    // 唤醒阶段必须显式出现在摘要里：没写就等于「不知道做没做」，
    // 而低音炮没被唤醒时测到的静音会算出看似正常的延迟。
    if measurement.wakeup.is_empty() {
        let _ = writeln!(out, "唤醒阶段：未执行（未开启或无喇叭）");
    } else {
        let _ = writeln!(out, "唤醒阶段：");
        for item in &measurement.wakeup {
            let state = if !item.executed {
                "未执行".to_string()
            } else if item.responded() {
                match item.slowest_startup_ms() {
                    Some(ms) => format!("已唤醒（最慢启动 {ms:.0} ms）"),
                    None => "已唤醒".to_string(),
                }
            } else {
                "!! 无响应 —— 该喇叭数据不可信".to_string()
            };
            let _ = writeln!(out, "  ch{} {:6} : {}", item.channel, item.speaker, state);
        }
    }
    if !failed.is_empty() {
        let _ = writeln!(out, "失败清单（前 20 条）：");
        for group in failed.iter().take(20) {
            let _ = writeln!(
                out,
                "  setup{} {:6} {:9} @{:4} : {}",
                group.setup,
                group.speaker,
                group.mic,
                group.position,
                reasons_text(&group.reasons)
            );
        }
        // 与 Python 的提示一致：值/SNR/峰位三类失败各给一条方向
        let mut hints: Vec<&str> = Vec::new();
        for group in &failed {
            for reason in &group.reasons {
                match reason {
                    GateFailure::CapturePeak { .. } => {
                        let hint = "有组采集峰值过小：MOTU 两路很可能是全零（48V/增益/大缓冲），先跑一次 <=5 s 试播预检";
                        if !hints.contains(&hint) {
                            hints.push(hint);
                        }
                    }
                    GateFailure::Snr { .. } => {
                        let hint =
                            "SNR 门禁比历史实测（15..33 dB）更严：确认后可用 --snr-min 15 重跑判定";
                        if !hints.contains(&hint) {
                            hints.push(hint);
                        }
                    }
                    GateFailure::PeakPosition { .. } => {
                        let hint = "峰位越界：检查 --lead / 采集是否延迟启动";
                        if !hints.contains(&hint) {
                            hints.push(hint);
                        }
                    }
                    GateFailure::Clipped { .. } => {}
                    GateFailure::BurstFailed { .. } | GateFailure::EmptyCapture => {
                        let hint = "有组没拿到数据（采集失败/空文件）：先确认 arecord 能出数，再用 <=5 s 试播确认";
                        if !hints.contains(&hint) {
                            hints.push(hint);
                        }
                    }
                }
            }
        }
        for hint in hints {
            let _ = writeln!(out, "  提示：{hint}");
        }
    }
    let _ = writeln!(
        out,
        "计划：{} 只喇叭 x {} 个位置 x {} 只麦",
        plan.speakers.len(),
        plan.positions.len(),
        plan.mics.len()
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::{EmitError, EmitOutput, EmitRequest, Emitter};
    use crate::plan::{Plan, PlanOptions};

    struct NeverEmitter {
        calls: usize,
    }

    impl Emitter for NeverEmitter {
        fn emit(&mut self, _request: &EmitRequest) -> Result<EmitOutput, EmitError> {
            self.calls += 1;
            Err(EmitError::Denied("测试里不该真的发声".to_string()))
        }
        fn describe(&self) -> String {
            "never 出口（测试用）".to_string()
        }
        fn makes_sound(&self) -> bool {
            false
        }
    }

    fn small_plan() -> Plan {
        let config = Json::parse(
            r#"{"speakers": [{"name": "ch0", "ch": 0}],
                "setups": [[{"mic": "UMIK-1", "pos": "P0"}]]}"#,
        )
        .expect("json");
        Plan::build(&PlanOptions {
            config: Some(config),
            ..PlanOptions::default()
        })
        .expect("plan")
    }

    fn config_with(outdir: &std::path::Path) -> RunConfig {
        RunConfig {
            outdir: outdir.to_path_buf(),
            sweep: SweepSpec {
                seconds: 0.05,
                ..SweepSpec::default()
            },
            lead_s: 0.3,
            tail_s: 0.05,
            min_gap_s: 0.0,
            // lead 0.3 s -> 峰位窗上界 17280，必须 < nfft
            nfft: 32_768,
            f_max_hz: 500.0,
            keep_raw: false,
            // 这些测试验证的是 H 组装与编排；唤醒阶段单独测，
            // 开着它会让「发声次数/emit 调用数」的断言多出一次前奏。
            wakeup: WakeupConfig {
                enabled: false,
                ..WakeupConfig::default()
            },
            ..RunConfig::default()
        }
    }

    #[test]
    fn gap_wait_pure_arithmetic() {
        // 没有上一次发声 -> 不用等
        assert_eq!(gap_wait_seconds(10.0, None, 2.0), 0.0);
        // 上一次结束在 10.0 s，间隔要求 2.0 s，现在 10.5 s -> 还要等 1.5 s
        assert!((gap_wait_seconds(10.5, Some(10.0), 2.0) - 1.5).abs() < 1e-9);
        // 正好到点 -> 不等（等号通过）
        assert_eq!(gap_wait_seconds(12.0, Some(10.0), 2.0), 0.0);
        // 已经超时 -> 不等（不追补）
        assert_eq!(gap_wait_seconds(20.0, Some(10.0), 2.0), 0.0);
        // 间隔 0 -> 永远不等
        assert_eq!(gap_wait_seconds(10.0, Some(10.0), 0.0), 0.0);
    }

    #[test]
    fn sweep_longer_than_the_continuous_limit_is_refused_before_any_sound() {
        let dir = std::env::temp_dir().join(format!("khaen-measure-limit-{}", std::process::id()));
        let plan = small_plan();
        let mut config = config_with(&dir);
        config.sweep.seconds = 12.0; // 超过 max_burst_s = 10
        let mut emitter = NeverEmitter { calls: 0 };
        let mut log = Log::memory();
        let error = run(&plan, &config, &mut emitter, &mut log).expect_err("必须拒绝");
        assert!(matches!(error, RunError::Config(_)), "{error:?}");
        assert!(error.to_string().contains("超过单次发声上限"), "{error}");
        assert_eq!(emitter.calls, 0, "拒绝必须在发出任何一次之前");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nfft_that_cannot_hold_the_peak_window_is_refused() {
        // lead 1.5 s -> 峰位窗上界 74880；nfft 65536 装不下（直达声会绕回）
        let dir = std::env::temp_dir().join(format!("khaen-measure-nfft-{}", std::process::id()));
        let plan = small_plan();
        let mut config = config_with(&dir);
        config.lead_s = 1.5;
        config.nfft = 65_536;
        let mut emitter = NeverEmitter { calls: 0 };
        let mut log = Log::memory();
        let error = run(&plan, &config, &mut emitter, &mut log).expect_err("必须拒绝");
        assert!(matches!(error, RunError::Config(_)), "{error:?}");
        assert!(error.to_string().contains("峰位窗上界"), "{error}");
        assert_eq!(emitter.calls, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn emitter_failure_is_recorded_per_group_and_the_run_continues() {
        let dir =
            std::env::temp_dir().join(format!("khaen-measure-emitfail-{}", std::process::id()));
        let plan = small_plan();
        let config = config_with(&dir);
        let mut emitter = NeverEmitter { calls: 0 };
        let mut log = Log::memory();
        let measurement = run(&plan, &config, &mut emitter, &mut log).expect("整轮不中断");
        // 1 个 setup x 1 只喇叭 = 1 次尝试；失败记为 burst_failed 而不是崩
        assert_eq!(emitter.calls, 1);
        assert_eq!(measurement.groups.len(), 1);
        assert!(!measurement.groups[0].passed());
        assert!(format!("{}", measurement.groups[0].reasons[0]).contains("burst_failed"));
        assert_eq!(measurement.bursts, 0);
        // 失败也要落盘（不能因为整轮失败就没有产物）
        assert!(dir.join("failures.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wakeup_prelude_louder_than_the_measurement_sweep_is_refused() {
        // 前奏是 8 s 持续低频，是整个流程里最容易扰邻的一段。
        // 它只需要有能量把炮叫醒，不需要比测量更响——更响是纯风险、零收益。
        let dir =
            std::env::temp_dir().join(format!("khaen-measure-wakeup-loud-{}", std::process::id()));
        let plan = small_plan();
        let mut config = config_with(&dir);
        config.sweep.amp_db = -24.0;
        config.wakeup.enabled = true;
        config.wakeup.seconds = 0.05;
        config.wakeup.amp_db = -12.0;
        let mut emitter = NeverEmitter { calls: 0 };
        let mut log = Log::memory();
        let error = run(&plan, &config, &mut emitter, &mut log).expect_err("必须拒绝");
        assert!(matches!(error, RunError::Config(_)), "{error:?}");
        assert!(error.to_string().contains("高于测量扫频"), "{error}");
        assert_eq!(emitter.calls, 0, "拒绝必须在发出任何一次之前");

        // 同幅度放行
        config.wakeup.amp_db = -24.0;
        assert!(config.wakeup.check(config.max_burst_s).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn wakeup_attempts_one_extra_burst_before_the_first_sweep() {
        // 唤醒阶段的编排位置：每次运行的每只喇叭**只放一次**，且必须在正式扫频之前。
        // 这里的出口永远失败，所以只看「多了一次尝试」与「产物里有这条记录」。
        let dir = std::env::temp_dir().join(format!("khaen-measure-wakeup-{}", std::process::id()));
        let plan = small_plan();
        let mut config = config_with(&dir);
        config.wakeup.enabled = true;
        config.wakeup.seconds = 0.05;
        let mut emitter = NeverEmitter { calls: 0 };
        let mut log = Log::memory();
        let measurement = run(&plan, &config, &mut emitter, &mut log).expect("整轮不中断");
        assert_eq!(emitter.calls, 2, "1 次唤醒 + 1 次扫频");
        assert_eq!(measurement.wakeup.len(), 1, "每只喇叭只唤醒一次");
        assert_eq!(measurement.wakeup[0].channel, plan.speakers[0].ch);
        // 唤醒发声失败：不能算成已执行，也不能计入可听时长
        assert!(!measurement.wakeup[0].executed);
        assert_eq!(measurement.bursts, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn frequency_selection_matches_f_max() {
        let dir = std::env::temp_dir().join(format!("khaen-measure-bins-{}", std::process::id()));
        let mut config = config_with(&dir);
        config.nfft = 16_384;
        config.f_max_hz = 500.0;
        let measurement = Measurement {
            n_positions: 1,
            n_speakers: 1,
            n_mics: 1,
            f_step_hz: FS / config.nfft as f64,
            h: vec![C64::new(1.0, 0.0); 342],
            count: vec![1],
            valid: vec![true],
            snr_db: vec![40.0],
            cap_peak: vec![0.1],
            peak_idx: vec![1],
            peak_ir: vec![1.0],
            groups: Vec::new(),
            offsets: crate::offsets::estimate(&[], FS),
            bursts: 1,
            audible_total_s: 0.05,
            min_gap_observed_s: None,
            wakeup: Vec::new(),
        };
        assert_eq!(measurement.n_bins(), 342);
        assert!((measurement.frequency_hz(1) - FS / 16_384.0).abs() < 1e-12);
        assert_eq!(measurement.h_at(0, 0, 0), C64::new(1.0, 0.0));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
