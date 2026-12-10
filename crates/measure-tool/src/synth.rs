//! 合成 dry-run 出口：不碰设备，造一份"已知真值"的假采集，让整条分析链可在开发机验证。
//!
//! 移植自 run_p5.py 的 dryrun_synth（行 934-1091）。为什么值得单独做一块：
//! 反卷积 / H 组装 / 门禁 / 流偏移这四件事在设备上每验证一次都要发声、要等工作日时段，
//! 而且"数据不对"时很难分清是链路错还是房间/接线错。合成真值把链路错与设备错彻底分开：
//! 先证明"给已知响应，能原样收回来"，再上真设备。
//!
//! 与 Python 的差别：RNG 换成确定性 xorshift（Python 用 numpy RandomState(20261205)），
//! 所以具体数值不逐位相同；但流程、注入的流偏移、噪声量级与目标峰值一致。
//! 真值（arrival/gain/taps）由 SynthTruth 暴露，测试用它算 H_true 做相对误差比对。

use std::collections::BTreeMap;

use khaen_calibration::microfft::{irfft, next_pow2_at_least, rfft, C64};

use crate::emit::{EmitError, EmitOutput, EmitRequest, Emitter};
use crate::plan::{Plan, FS};
use crate::sweep::{write_raw_s24_3le, SweepSpec};

/// 确定性 RNG（xorshift64*）：同一个 seed 每次跑出同一份假采集。
///
/// 为什么不用 std 的：std 没有稳定 RNG；而"同一 seed 必须同一结果"是这个 dry-run 的
/// 核心价值（可复现的证据）。
pub struct Rng {
    state: u64,
}

impl Rng {
    /// 构造（state 不能为 0）。
    pub fn new(seed: u64) -> Rng {
        Rng {
            state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }

    /// 下一个 u64。
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// [0,1) 的浮点。
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// [lo, hi) 的浮点。
    pub fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next_f64()
    }

    /// [lo, hi] 的整数。
    pub fn range_i64(&mut self, lo: i64, hi: i64) -> i64 {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u64() % ((hi - lo + 1) as u64)) as i64
    }

    /// 标准正态（Box-Muller）。
    pub fn gauss(&mut self) -> f64 {
        let u1 = self.next_f64().max(1e-12);
        let u2 = self.next_f64();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
}

/// 合成配置。
#[derive(Clone, Debug, PartialEq)]
pub struct SynthConfig {
    /// RNG 种子
    pub seed: u64,
    /// 播放前预录秒数（决定直达声基准时刻）
    pub lead_s: f64,
    /// 播放后录制秒数
    pub tail_s: f64,
    /// 目标采集峰值（门禁要求 >= 0.05，这里造到 0.12 留余量）
    pub target_cap_peak: f64,
    /// 噪声标准差（白噪，模拟本底）
    pub noise_sigma: f64,
    /// 房间响应抽头数
    pub ir_len: usize,
    /// 麦间距折算的到达时刻散布（样本，<= +-43 才符合 30 cm 间距）
    pub mic_spread_samples: i64,
    /// 每个 (位置,喇叭) 的直达声基准时刻（相对 lead 的样本范围）
    pub base_arrival: (i64, i64),
    /// 每条采集流的启动延迟（样本；正 = 该流起步更晚 -> 同一事件更早出现）
    pub stream_lags: Vec<(String, i64)>,
}

impl Default for SynthConfig {
    fn default() -> SynthConfig {
        SynthConfig {
            seed: 0x2026_1205,
            lead_s: 1.5,
            tail_s: 1.5,
            target_cap_peak: 0.12,
            noise_sigma: 2e-5,
            ir_len: 4_096,
            mic_spread_samples: 40,
            base_arrival: (600, 960),
            stream_lags: vec![("umik".to_string(), 0), ("motu".to_string(), 173)],
        }
    }
}

impl SynthConfig {
    /// 某条流的启动延迟（缺省 0）。
    pub fn stream_lag(&self, stream: &str) -> i64 {
        self.stream_lags
            .iter()
            .find(|(name, _)| name == stream)
            .map(|(_, lag)| *lag)
            .unwrap_or(0)
    }
}

/// 合成真值：每 (位置, 喇叭, 麦) 的房间响应、到达时刻与增益。
#[derive(Clone, Debug, PartialEq)]
pub struct SynthTruth {
    /// 测点数
    pub n_positions: usize,
    /// 喇叭数
    pub n_speakers: usize,
    /// 麦数
    pub n_mics: usize,
    /// 抽头数
    pub ir_len: usize,
    /// 房间响应（展平：[(pos*n_spk + spk)*n_mic + mic] * ir_len）
    pub taps: Vec<f64>,
    /// 到达时刻（样本，采集流内）
    pub arrival: Vec<i64>,
    /// 增益（把卷积结果峰值定标到 target_cap_peak）
    pub gain: Vec<f64>,
}

impl SynthTruth {
    fn index(&self, position: usize, speaker: usize, mic: usize) -> usize {
        (position * self.n_speakers + speaker) * self.n_mics + mic
    }

    /// 某组真值的抽头。
    pub fn taps_of(&self, position: usize, speaker: usize, mic: usize) -> &[f64] {
        let index = self.index(position, speaker, mic);
        &self.taps[index * self.ir_len..(index + 1) * self.ir_len]
    }

    /// 某组的到达时刻（样本）。
    pub fn arrival_of(&self, position: usize, speaker: usize, mic: usize) -> i64 {
        self.arrival[self.index(position, speaker, mic)]
    }

    /// 某组的增益。
    pub fn gain_of(&self, position: usize, speaker: usize, mic: usize) -> f64 {
        self.gain[self.index(position, speaker, mic)]
    }

    /// 写进采集流的那条"真值响应"（长度 nfft 的时域，含到达时刻、含增益）。
    pub fn true_response(
        &self,
        position: usize,
        speaker: usize,
        mic: usize,
        nfft: usize,
    ) -> Vec<f64> {
        let mut out = vec![0.0f64; nfft];
        let start = self.arrival_of(position, speaker, mic);
        let gain = self.gain_of(position, speaker, mic);
        if start < 0 {
            return out;
        }
        let start = start as usize;
        let taps = self.taps_of(position, speaker, mic);
        for (offset, tap) in taps.iter().enumerate() {
            let index = start + offset;
            if index >= nfft {
                break;
            }
            out[index] = tap * gain;
        }
        out
    }

    /// 真值响应的频谱（rfft，nfft/2+1 点）——测试用来和回收到的 H 比相对误差。
    pub fn true_spectrum(
        &self,
        position: usize,
        speaker: usize,
        mic: usize,
        nfft: usize,
    ) -> Vec<C64> {
        rfft(&self.true_response(position, speaker, mic, nfft), nfft)
    }
}

/// 合成出声道（不发声，只写文件）。
pub struct SynthEmitter {
    plan: Plan,
    sweep: SweepSpec,
    config: SynthConfig,
    truth: SynthTruth,
    rng: Rng,
}

impl SynthEmitter {
    /// 按计划与扫频参数生成真值表。
    pub fn new(plan: &Plan, sweep: &SweepSpec, config: SynthConfig) -> SynthEmitter {
        let n_positions = plan.positions.len();
        let n_speakers = plan.speakers.len();
        let n_mics = plan.mics.len();
        let ir_len = config.ir_len.max(1);
        let mut rng = Rng::new(config.seed);
        let mut taps = vec![0.0f64; n_positions * n_speakers * n_mics * ir_len];
        let mut arrival = vec![0i64; n_positions * n_speakers * n_mics];
        let mut gain = vec![0.0f64; n_positions * n_speakers * n_mics];
        let reference = sweep.samples();

        let lead_samples = (config.lead_s * FS) as i64;
        for position in 0..n_positions {
            for speaker in 0..n_speakers {
                let base =
                    lead_samples + rng.range_i64(config.base_arrival.0, config.base_arrival.1);
                for (mic, mic_spec) in plan.mics.iter().enumerate().take(n_mics) {
                    let stream_lag = config.stream_lag(mic_spec.stream.as_str());
                    let mic_dev =
                        rng.range_i64(-config.mic_spread_samples, config.mic_spread_samples);
                    let index = (position * n_speakers + speaker) * n_mics + mic;
                    arrival[index] = base + mic_dev - stream_lag;

                    let base_gain = 10.0f64.powf(rng.range(-3.0, -2.2));
                    let mut ir = vec![0.0f64; ir_len];
                    ir[0] = base_gain;
                    for _ in 0..6 {
                        let delay = rng.range_i64(20, 400) as usize;
                        let sign = if rng.next_f64() > 0.3 { 1.0 } else { -1.0 };
                        let amplitude = base_gain * rng.range(0.1, 0.5) * sign;
                        if delay < ir_len {
                            ir[delay] += amplitude;
                        }
                    }
                    // 增益定标：让卷积结果的峰值 = target_cap_peak
                    let response = convolve_fft(&reference, &ir);
                    let peak = response
                        .iter()
                        .fold(0.0f64, |acc, value| acc.max(value.abs()));
                    gain[index] = if peak > 1e-12 {
                        config.target_cap_peak / peak
                    } else {
                        0.0
                    };
                    taps[index * ir_len..(index + 1) * ir_len].copy_from_slice(&ir);
                }
            }
        }
        SynthEmitter {
            plan: plan.clone(),
            sweep: *sweep,
            config,
            truth: SynthTruth {
                n_positions,
                n_speakers,
                n_mics,
                ir_len,
                taps,
                arrival,
                gain,
            },
            rng,
        }
    }

    /// 真值表（测试比对用）。
    pub fn truth(&self) -> &SynthTruth {
        &self.truth
    }
}

impl Emitter for SynthEmitter {
    fn emit(&mut self, request: &EmitRequest) -> Result<EmitOutput, EmitError> {
        if let Err(error) = std::fs::create_dir_all(&request.capture_dir) {
            return Err(EmitError::Io(format!(
                "建目录 {}: {error}",
                request.capture_dir.display()
            )));
        }
        let reference = self.sweep.samples();
        // 时长一律以**请求**为准，不能用自己的扫频长度：
        // 请求时长可能长于扫频（如更长的前奏），用后者会把可听时长算少，
        // 而 audible_total_s 是要对声音预算负责的数字，算少等于给预算造假。
        // （合成波形仍由扫频参考卷积而来——dry-run 只为验证编排，不追求预听真实性。）
        let burst_s = request.burst_s.max(0.0);
        let window = (request.lead_s + burst_s + request.tail_s).ceil();
        let frames = (window * FS) as usize + (FS as usize) / 4;
        if frames == 0 {
            return Err(EmitError::Io("合成窗口为 0".to_string()));
        }
        // 每条流一个 nch x frames 的矩阵（Python 也是先建整块再叠加）
        let mut matrices: BTreeMap<String, Vec<Vec<f64>>> = BTreeMap::new();
        for name in &request.streams {
            let Some(spec) = self.plan.streams.iter().find(|spec| &spec.name == name) else {
                return Err(EmitError::Parse(format!("未知采集流 {name}")));
            };
            matrices.insert(name.clone(), vec![vec![0.0f64; frames]; spec.nch]);
        }

        for (mic, position) in self.plan.setup_mapping(request.setup) {
            let mic_spec = &self.plan.mics[mic];
            let Some(matrix) = matrices.get_mut(&mic_spec.stream) else {
                continue;
            };
            if mic_spec.ch >= matrix.len() {
                return Err(EmitError::Parse(format!(
                    "麦 {} 的通道 {} 超出流 {} 的 {} 通道",
                    mic_spec.name,
                    mic_spec.ch,
                    mic_spec.stream,
                    matrix.len()
                )));
            }
            let taps = self.truth.taps_of(position, request.speaker, mic);
            let gain = self.truth.gain_of(position, request.speaker, mic);
            let response = convolve_fft(&reference, taps);
            let start = self.truth.arrival_of(position, request.speaker, mic);
            if start < 0 {
                continue;
            }
            let start = start as usize;
            let channel = &mut matrix[mic_spec.ch];
            for (offset, value) in response.iter().enumerate() {
                let index = start + offset;
                if index >= frames {
                    break;
                }
                channel[index] += value * gain;
            }
        }

        // 本底噪声 + 落盘
        let mut captures = Vec::new();
        for (name, matrix) in matrices {
            let with_noise: Vec<Vec<f64>> = matrix
                .into_iter()
                .map(|channel| {
                    channel
                        .into_iter()
                        .map(|value| value + self.rng.gauss() * self.config.noise_sigma)
                        .collect()
                })
                .collect();
            let path = request
                .capture_dir
                .join(format!("{}_{}.raw", request.tag, name));
            if let Err(error) = write_raw_s24_3le(&path, &with_noise) {
                return Err(EmitError::Io(format!("写 {}: {error}", path.display())));
            }
            captures.push((name, path));
        }
        Ok(EmitOutput {
            captures,
            planned_s: burst_s,
        })
    }

    fn describe(&self) -> String {
        format!(
            "合成 dry-run 出口（不发声）：seed={} 目标峰值 {:.2}，真值响应写进假采集",
            self.config.seed, self.config.target_cap_peak
        )
    }

    fn makes_sound(&self) -> bool {
        false
    }
}

/// FFT 卷积：signal (*) ir，返回 signal.len()+ir.len()-1 个样本。
///
/// 为什么用 FFT 而不是直接卷积：5 s 扫频 x 4096 抽头 = 1.7e9 次乘加，
/// 42 组就是分钟级；FFT 是 2^19 点两次，毫秒级。实现直接用 khaen-calibration 的
/// microfft（同一份 radix-2），不另写。
pub fn convolve_fft(signal: &[f64], ir: &[f64]) -> Vec<f64> {
    if signal.is_empty() || ir.is_empty() {
        return Vec::new();
    }
    let nfft = next_pow2_at_least(signal.len() + ir.len());
    let a = rfft(signal, nfft);
    let b = rfft(ir, nfft);
    let product: Vec<C64> = a
        .iter()
        .zip(b.iter())
        .map(|(left, right)| {
            C64::new(
                left.re * right.re - left.im * right.im,
                left.re * right.im + left.im * right.re,
            )
        })
        .collect();
    let full = irfft(&product, nfft);
    full[..signal.len() + ir.len() - 1].to_vec()
}

/// 合成出口的默认配置（与某份计划/扫频对齐 lead/tail）。
pub fn default_config(lead_s: f64, tail_s: f64) -> SynthConfig {
    SynthConfig {
        lead_s,
        tail_s,
        ..SynthConfig::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::Plan;
    use std::path::PathBuf;

    fn short_sweep() -> SweepSpec {
        SweepSpec {
            seconds: 0.05,
            ..SweepSpec::default()
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "khaen-measure-synth-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn rng_is_deterministic_per_seed_and_well_ranged() {
        let mut left = Rng::new(42);
        let mut right = Rng::new(42);
        for _ in 0..16 {
            assert_eq!(left.next_u64(), right.next_u64());
        }
        let mut rng = Rng::new(7);
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        let mut sum = 0.0;
        for _ in 0..10_000 {
            let value = rng.next_f64();
            assert!((0.0..1.0).contains(&value));
            min = min.min(value);
            max = max.max(value);
            sum += value;
        }
        assert!(min < 0.01 && max > 0.99);
        assert!((sum / 10_000.0 - 0.5).abs() < 0.02);
        // 整数区间是闭区间
        let mut rng = Rng::new(9);
        for _ in 0..1_000 {
            let value = rng.range_i64(-40, 40);
            assert!((-40..=40).contains(&value));
        }
    }

    #[test]
    fn truth_applies_per_stream_lag_and_stays_inside_the_mic_spread() {
        let plan = Plan::default();
        let config = SynthConfig {
            lead_s: 0.2,
            tail_s: 0.2,
            ..SynthConfig::default()
        };
        let emitter = SynthEmitter::new(&plan, &short_sweep(), config);
        let truth = emitter.truth();
        // UMIK 在 umik 流、两只 MOTU 麦在 motu 流：到达时刻差必须包含 173 样本的流延迟
        for position in 0..plan.positions.len() {
            for speaker in 0..plan.speakers.len() {
                let umik = truth.arrival_of(position, speaker, 0);
                let motu1 = truth.arrival_of(position, speaker, 1);
                let motu2 = truth.arrival_of(position, speaker, 2);
                // 与 lead*FS 的偏差：base(600..960) + mic_dev(-40..40) - lag
                assert!(umik > (0.2 * FS) as i64 + 600 - 41);
                assert!(umik < (0.2 * FS) as i64 + 960 + 41);
                // motu 流晚 173 样本 -> 到达时刻比 umik 早约 173 +- 40
                let delta = umik - motu1;
                assert!((delta - 173).abs() <= 2 * 40, "delta={delta}");
                assert!((motu1 - motu2).abs() <= 2 * 40);
            }
        }
    }

    #[test]
    fn truth_spectrum_peaks_at_the_arrival_delay() {
        let plan = Plan::default();
        let emitter = SynthEmitter::new(
            &plan,
            &short_sweep(),
            SynthConfig {
                lead_s: 0.1,
                tail_s: 0.1,
                ..SynthConfig::default()
            },
        );
        let truth = emitter.truth();
        let nfft = 8_192;
        let spectrum = truth.true_spectrum(0, 0, 0, nfft);
        let ir = irfft(&spectrum, nfft);
        let peak = ir
            .iter()
            .enumerate()
            .fold((0usize, 0.0f64), |best, (index, value)| {
                if value.abs() > best.1 {
                    (index, value.abs())
                } else {
                    best
                }
            });
        assert_eq!(peak.0 as i64, truth.arrival_of(0, 0, 0));
    }

    #[test]
    fn emit_writes_raw_files_of_the_expected_shape() {
        let plan = Plan::default();
        let sweep = short_sweep();
        let mut emitter = SynthEmitter::new(
            &plan,
            &sweep,
            SynthConfig {
                lead_s: 0.1,
                tail_s: 0.1,
                noise_sigma: 0.0,
                ..SynthConfig::default()
            },
        );
        let dir = temp_dir("emit");
        let request = EmitRequest {
            setup: 0,
            speaker: 0,
            tag: "s1_ch0_spk0".to_string(),
            wav: dir.join("_burst.wav"),
            capture_dir: dir.clone(),
            lead_s: 0.1,
            tail_s: 0.1,
            burst_s: sweep.seconds,
            streams: plan.setup_streams(0),
        };
        let output = emitter.emit(&request).expect("emit");
        assert_eq!(output.captures.len(), 2);
        for (name, path) in &output.captures {
            let nch = plan
                .streams
                .iter()
                .find(|spec| &spec.name == name)
                .map(|spec| spec.nch)
                .expect("stream");
            let bytes = std::fs::metadata(path).expect("metadata").len() as usize;
            assert!(bytes > 0);
            assert_eq!(bytes % (nch * 3), 0, "字节数必须是整帧");
        }
        // 解码 UMIK 流第 0 路：峰值应接近目标峰值（0.12）
        let umik_path = output.capture_of("umik").expect("umik");
        let recording = khaen_calibration::measure::read_s24_3le_file(
            umik_path,
            2,
            khaen_calibration::measure::ChannelSelection::Single(0),
        )
        .expect("decode");
        let peak = recording
            .samples
            .iter()
            .fold(0.0f64, |acc, value| acc.max(value.abs()));
        assert!((peak - 0.12).abs() < 0.02, "peak={peak}");
        assert!(!emitter.makes_sound(), "合成出口绝不能标成会发声");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn emit_is_reproducible_for_the_same_seed() {
        let plan = Plan::default();
        let sweep = short_sweep();
        let config = SynthConfig {
            lead_s: 0.05,
            tail_s: 0.05,
            ..SynthConfig::default()
        };
        let dir = temp_dir("repro");
        let mut paths = Vec::new();
        for round in 0..2 {
            let mut emitter = SynthEmitter::new(&plan, &sweep, config.clone());
            let request = EmitRequest {
                setup: 0,
                speaker: 0,
                tag: format!("round{round}"),
                wav: dir.join("_burst.wav"),
                capture_dir: dir.clone(),
                lead_s: 0.05,
                tail_s: 0.05,
                burst_s: sweep.seconds,
                streams: vec!["umik".to_string()],
            };
            let output = emitter.emit(&request).expect("emit");
            paths.push(output.captures[0].1.clone());
        }
        let left = std::fs::read(&paths[0]).expect("read");
        let right = std::fs::read(&paths[1]).expect("read");
        assert_eq!(left, right, "同一 seed 必须产出逐字节相同的假采集");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn convolve_fft_matches_a_naive_convolution() {
        let signal: Vec<f64> = (0..64).map(|index| (index as f64 * 0.3).sin()).collect();
        let ir = vec![0.5, -0.25, 0.125];
        let fast = convolve_fft(&signal, &ir);
        // 直接卷积
        let mut naive = vec![0.0f64; signal.len() + ir.len() - 1];
        for (index, value) in signal.iter().enumerate() {
            for (tap, coefficient) in ir.iter().enumerate() {
                naive[index + tap] += value * coefficient;
            }
        }
        assert_eq!(fast.len(), naive.len());
        for (index, (left, right)) in fast.iter().zip(naive.iter()).enumerate() {
            assert!(
                (left - right).abs() < 1e-9,
                "index {index}: {left} vs {right}"
            );
        }
    }

    #[test]
    fn planned_s_follows_the_request_not_the_sweep_length() {
        // 请求时长比扫频长的情况（如将来更长的前奏）：可听时长必须按**请求**算。
        // 用扫频长度算会把总可听时长算少，而 audible_total_s 是给声音预算用的数字。
        let plan = Plan::default();
        let sweep = short_sweep();
        let mut emitter = SynthEmitter::new(
            &plan,
            &sweep,
            SynthConfig {
                lead_s: 0.1,
                tail_s: 0.1,
                noise_sigma: 0.0,
                ..SynthConfig::default()
            },
        );
        let dir = temp_dir("longer-burst");
        let request = EmitRequest {
            setup: 0,
            speaker: 0,
            tag: "s1_ch7_wake".to_string(),
            wav: dir.join("_burst.wav"),
            capture_dir: dir.clone(),
            lead_s: 0.1,
            tail_s: 0.1,
            // 比扫频长：模拟一个比扫频更长的请求
            burst_s: 8.0,
            streams: plan.setup_streams(0),
        };
        let output = emitter.emit(&request).expect("emit");
        assert_eq!(output.planned_s, 8.0, "planned_s 必须等于请求的 burst_s");
        assert!(
            output.planned_s > sweep.seconds,
            "这个测试只有在请求长于扫频时才有意义"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
