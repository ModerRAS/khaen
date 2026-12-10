//! 对数扫频失真的离线验证：**已知失真的模拟喇叭**。
//!
//! 全部合成信号，不出声、不碰设备，CI 可常跑。
//!
//! 模拟喇叭有三类，各自有解析 THD，用来判断「管线量出来的数对不对」：
//!
//! 1. 三次非线性 `y = x + a3*x^3`（A·sin 输入）：
//!    THD3 = (a3·A^2/4) / (1 + 3/4·a3·A^2)，与频率无关，随电平按 A^2 长。
//! 2. 线性系统：THD 应为 0（真实管线里落在噪声地板以下）。
//! 3. 软削波 `tanh`：THD 随电平单调上升，用来验证包络的档位插值。

use khaen_calibration::deconvolve::deconvolve;
use khaen_calibration::microfft::rfft;
use khaen_calibration::recording::{RecordingProvenance, RetainedRecording};
use khaen_calibration::sweep_thd::{
    analyze, analyze_with_stimulus, SweepShape, SweepThdConfig, ThdNotRunReason, ThdStatus,
};

const SR: f64 = 48_000.0;
const CENTERS: [f64; 7] = [125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0];

fn shape(seconds: f64, peak_linear: f64) -> SweepShape {
    SweepShape {
        start_hz: 20.0,
        end_hz: 20_000.0,
        seconds,
        frames: (seconds * SR) as usize,
        fade_frames: (0.01 * SR) as usize,
        peak_linear,
        sample_rate_hz: SR,
    }
}

fn config(centers: Vec<f64>) -> SweepThdConfig {
    SweepThdConfig {
        harmonic_order: 3,
        window_fraction: 0.5,
        centers_hz: centers,
        min_fundamental_snr_db: 20.0,
        deconv_reg: 1e-5,
        tail_s: 0.3,
    }
}

/// 模拟录音：`delay` 个静音 + 非线性处理过的激励 + 尾巴。
fn mock_recording(stimulus: &[f64], delay: usize, nonlinearity: impl Fn(f64) -> f64) -> Vec<f64> {
    let mut out = vec![0.0f64; delay];
    out.extend(stimulus.iter().map(|value| nonlinearity(*value)));
    out.extend(vec![0.0f64; (0.3 * SR) as usize]);
    out
}

/// 三次非线性的解析 THD3（幅度比）。
fn cubic_thd3(a3: f64, amplitude: f64) -> f64 {
    let a2 = amplitude * amplitude;
    (a3 * a2 / 4.0) / (1.0 + 0.75 * a3 * a2)
}

fn cubic(a3: f64) -> impl Fn(f64) -> f64 {
    move |value| value + a3 * value * value * value
}

/// 独立的稳态单频参照：同一条非线性、同一个峰值幅度，FFT 读 1 次与 3 次谐波比。
fn sine_reference_thd(freq_hz: f64, amplitude: f64, nonlinearity: impl Fn(f64) -> f64) -> f64 {
    let n = 1usize << 16;
    let mut windowed = Vec::with_capacity(n);
    let mut window_sum = 0.0f64;
    for index in 0..n {
        let sine = amplitude * (2.0 * std::f64::consts::PI * freq_hz * index as f64 / SR).sin();
        let window = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * index as f64 / n as f64).cos();
        window_sum += window;
        windowed.push(nonlinearity(sine) * window);
    }
    let _ = window_sum;
    let spectrum = rfft(&windowed, n);
    // 主瓣功率求和（±2 bin）：Hann 窗的主瓣能量守恒，与单音落在格中间还是格上无关，
    // 这样参照不会因为栅栏损失（最高 -1.4 dB）偏出 10% 以上。
    let lobe_power = |hz: f64| {
        let center = (hz / (SR / n as f64)).round() as isize;
        let mut power = 0.0f64;
        for offset in -2isize..=2 {
            let index = center + offset;
            if index >= 0 && (index as usize) < spectrum.len() {
                power += spectrum[index as usize].norm_sqr();
            }
        }
        power.sqrt()
    };
    let fundamental = lobe_power(freq_hz);
    let third = lobe_power(3.0 * freq_hz);
    if fundamental <= 0.0 {
        return f64::NAN;
    }
    third / fundamental
}

fn assert_close(left: f64, right: f64, tolerance: f64, what: &str) {
    assert!(
        (left - right).abs() <= tolerance,
        "{what}: {left} vs {right} (tolerance {tolerance})"
    );
}

#[test]
fn known_cubic_thd_matches_analytic_formula() {
    let peak = 0.5;
    let a3 = 0.3;
    let shape = shape(2.0, peak);
    let stimulus = shape.render().expect("stimulus");
    let recording = mock_recording(&stimulus, 48, cubic(a3));
    let analysis = analyze(&recording, &shape, &config(CENTERS.to_vec())).expect("analysis");
    let expected = cubic_thd3(a3, peak);
    let mut checked = 0;
    for point in &analysis.points {
        if point.hz > 4000.0 {
            // 8 kHz 的 3 次谐波在扫频上限之外：必须标 Partial（下界），不进本断言。
            continue;
        }
        let measured = point.thd_percent().expect("measured THD") / 100.0;
        assert_eq!(point.status, ThdStatus::Measured, "{} Hz", point.hz);
        assert_close(measured, expected, expected * 0.02, "cubic THD3");
        checked += 1;
    }
    assert_eq!(checked, 6, "expected six fully measured points");
    // 8 kHz 只剩 2 次谐波可测且三次非线性没有 2 次谐波：本底之上没有东西可读，
    // 必须给 BelowNoiseFloor 而不是 0%。
    assert_eq!(analysis.measured_count(), 6);
    assert_eq!(
        analysis.point(8000.0).expect("point").status,
        ThdStatus::BelowNoiseFloor
    );
}

#[test]
fn sweep_thd_matches_direct_sine_reference() {
    // 管线 vs 完全独立的稳态单频参照（同一非线性、同一幅度）。
    let peak = 0.6;
    let a3 = 0.4;
    let shape = shape(2.0, peak);
    let stimulus = shape.render().expect("stimulus");
    let recording = mock_recording(&stimulus, 48, cubic(a3));
    let centers: Vec<f64> = CENTERS.iter().copied().filter(|hz| *hz <= 4000.0).collect();
    let analysis = analyze(&recording, &shape, &config(centers.clone())).expect("analysis");
    for hz in centers {
        let measured = analysis
            .point(hz)
            .and_then(|point| point.thd_percent())
            .expect("measured")
            / 100.0;
        let reference = sine_reference_thd(hz, peak, cubic(a3));
        assert_close(measured, reference, reference * 0.03, &format!("{hz} Hz"));
    }
}

#[test]
fn cubic_thd_grows_twelve_db_for_six_db_drive() {
    let a3 = 0.3;
    let mut results = Vec::new();
    for peak in [0.25f64, 0.5] {
        let shape = shape(2.0, peak);
        let stimulus = shape.render().expect("stimulus");
        let recording = mock_recording(&stimulus, 48, cubic(a3));
        let analysis = analyze(&recording, &shape, &config(vec![1000.0])).expect("analysis");
        let point = analysis.point(1000.0).expect("point");
        results.push(20.0 * point.thd_ratio.expect("thd").log10());
    }
    let growth = results[1] - results[0];
    assert_close(growth, 12.0, 1.0, "cubic THD growth for +6 dB drive");
}

#[test]
fn memoryless_nonlinearity_is_flat_across_frequency() {
    let peak = 0.5;
    let a3 = 0.3;
    let shape = shape(2.0, peak);
    let stimulus = shape.render().expect("stimulus");
    let recording = mock_recording(&stimulus, 48, cubic(a3));
    let centers: Vec<f64> = CENTERS.iter().copied().filter(|hz| *hz <= 4000.0).collect();
    let analysis = analyze(&recording, &shape, &config(centers.clone())).expect("analysis");
    let dbs: Vec<f64> = centers
        .iter()
        .map(|hz| {
            20.0 * analysis
                .point(*hz)
                .and_then(|point| point.thd_ratio)
                .expect("thd")
                .log10()
        })
        .collect();
    let max = dbs.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let min = dbs.iter().cloned().fold(f64::INFINITY, f64::min);
    assert!(
        max - min < 0.05,
        "memoryless THD should be frequency-flat, spread {:.3} dB",
        max - min
    );
}

#[test]
fn linear_system_has_no_measurable_distortion() {
    let shape = shape(2.0, 0.5);
    let stimulus = shape.render().expect("stimulus");
    let recording = mock_recording(&stimulus, 48, |value| 0.5 * value);
    let analysis = analyze(&recording, &shape, &config(CENTERS.to_vec())).expect("analysis");
    for point in &analysis.points {
        if let Some(percent) = point.thd_percent() {
            assert!(
                percent < 1e-3,
                "{} Hz: linear system reported {percent} % THD",
                point.hz
            );
        }
    }
}

#[test]
fn fundamental_level_matches_known_gain() {
    // 反卷积按激励归一化，所以基频电平应当就是系统增益（dB）。
    for (gain, expected_db) in [(1.0f64, 0.0f64), (0.5, -6.0206)] {
        let shape = shape(2.0, 0.5);
        let stimulus = shape.render().expect("stimulus");
        let recording = mock_recording(&stimulus, 48, move |value| gain * value);
        let analysis = analyze(&recording, &shape, &config(vec![1000.0])).expect("analysis");
        let point = analysis.point(1000.0).expect("point");
        assert_close(point.fundamental_dbfs, expected_db, 0.2, "fundamental dB");
    }
}

#[test]
fn out_of_range_centers_are_not_run_not_zero() {
    let shape = shape(2.0, 0.5);
    let stimulus = shape.render().expect("stimulus");
    let recording = mock_recording(&stimulus, 48, cubic(0.3));
    let mut config = config(vec![10.0, 1000.0, 25_000.0]);
    config.centers_hz = vec![10.0, 1000.0, 25_000.0];
    let analysis = analyze(&recording, &shape, &config).expect("analysis");
    for hz in [10.0, 25_000.0] {
        let point = analysis.point(hz).expect("point");
        assert_eq!(
            point.status,
            ThdStatus::NotRun(ThdNotRunReason::OutOfSweepRange),
            "{hz} Hz should be out of range"
        );
        assert!(
            point.thd_ratio.is_none(),
            "{hz} Hz must not invent a number"
        );
    }
}

#[test]
fn high_center_reports_partial_harmonics_as_a_lower_bound() {
    // 非对称（二次）非线性：8 kHz 处 2 次谐波 16 kHz 仍在扫频带内（可测），
    // 3 次谐波 24 kHz 超出扫频上限 → 必须标 Partial 并把丢掉的阶次写清楚。
    let shape = shape(2.0, 0.5);
    let stimulus = shape.render().expect("stimulus");
    let recording = mock_recording(&stimulus, 48, |value| value + 0.5 * value * value);
    let analysis = analyze(&recording, &shape, &config(vec![8000.0])).expect("analysis");
    let point = analysis.point(8000.0).expect("point");
    match &point.status {
        ThdStatus::Partial { dropped_orders } => {
            assert_eq!(
                dropped_orders,
                &vec![3u8],
                "3rd harmonic is above the swept band"
            );
        }
        other => panic!("expected Partial, got {other:?}"),
    }
    // 2 次谐波解析值：b2*A^2/2 = 0.0625，相对基频 A=0.5 → 12.5%。
    let measured = point
        .thd_percent()
        .expect("visible 2nd harmonic gives a number");
    assert_close(measured, 12.5, 0.6, "2nd harmonic THD at 8 kHz");
}

#[test]
fn noise_masks_small_distortion_and_no_number_is_reported() {
    let shape = shape(2.0, 0.5);
    let stimulus = shape.render().expect("stimulus");
    // 很轻的非线性 + 很响的噪声：失真量低于本底，管线必须拒绝给数字。
    let mut recording = mock_recording(&stimulus, 48, cubic(1e-4));
    let mut state = 12_345u64;
    for sample in recording.iter_mut() {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let uniform = ((state >> 11) as f64 + 1.0) / ((1u64 << 53) as f64);
        *sample += 0.05 * (2.0 * uniform - 1.0);
    }
    let analysis = analyze(&recording, &shape, &config(vec![1000.0])).expect("analysis");
    let point = analysis.point(1000.0).expect("point");
    assert!(
        !point.has_thd(),
        "distortion below the noise floor must not produce a number (status {:?})",
        point.status
    );
    assert!(point.status == ThdStatus::BelowNoiseFloor);
}

#[test]
fn truncated_deconvolution_cannot_see_harmonics_which_is_why_the_recording_is_kept() {
    let a3 = 0.3;
    let shape = shape(2.0, 0.5);
    let stimulus = shape.render().expect("stimulus");
    let recording = mock_recording(&stimulus, 48, cubic(a3));

    // 1) 现有 `deconvolve` 的产物：截断到 sweep + tail。
    let tail_frames = (0.3 * SR) as usize;
    let seg_len = shape.frames + tail_frames;
    let truncated = deconvolve(&recording[..seg_len], &stimulus, tail_frames, 1e-5);
    assert_eq!(truncated.len(), shape.frames + tail_frames);

    // 2) 三次谐波在线性 IR **之前** 0.318 s 出现（负时间轴），在圆周卷积里表现为
    //    数组尾部 nfft - lead 处的能量；nfft 由「段 + 扫频」决定，而 §deconvolve§ 只保留
    //    [0, sweep+tail)，于是谐波段整个落在保留下来的范围之外。
    let lead_third = shape.harmonic_lead_seconds(3);
    let lead_samples = (lead_third * SR) as usize;
    let nfft = khaen_calibration::microfft::next_pow2_at_least(seg_len + stimulus.len());
    assert!(
        nfft - lead_samples >= truncated.len(),
        "harmonic window (wrapped at nfft-{lead_samples}) must sit outside the kept [0,{}) range",
        truncated.len()
    );

    // 3) 回到原始录音（不截断）就能把它量出来。
    let analysis = analyze(&recording, &shape, &config(vec![1000.0])).expect("analysis");
    let measured = analysis.point(1000.0).and_then(|point| point.thd_percent());
    assert!(measured.is_some_and(|percent| percent > 1.0));
}

#[test]
fn retained_recording_round_trip_keeps_the_same_thd() {
    let shape = shape(2.0, 0.5);
    let stimulus = shape.render().expect("stimulus");
    let recording = mock_recording(&stimulus, 48, cubic(0.3));
    let config = config(vec![1000.0]);
    let direct = analyze(&recording, &shape, &config).expect("analysis");

    let provenance = RecordingProvenance {
        session_id: "cal-thd".to_string(),
        speaker: "FL".to_string(),
        slot: 0,
        playback_channel: 0,
        stage: "measure".to_string(),
        drive_level_dbfs: 20.0 * 0.5f64.log10(),
        sweep_start_hz: shape.start_hz,
        sweep_end_hz: shape.end_hz,
        sweep_seconds: shape.seconds,
        start_sample: 0,
        repeats: 1,
    };
    let retained = RetainedRecording::new(SR, recording.clone(), provenance.clone())
        .expect("retained recording");
    let bytes = retained.to_wav_f32();
    let back = RetainedRecording::from_wav_f32(&bytes, provenance).expect("read back");
    let reanalyzed = analyze(&back.samples, &shape, &config).expect("re-analysis");

    let first = direct
        .point(1000.0)
        .and_then(|p| p.thd_percent())
        .expect("thd");
    let second = reanalyzed
        .point(1000.0)
        .and_then(|p| p.thd_percent())
        .expect("thd");
    assert_close(second, first, first * 0.001, "THD after WAV round trip");
    assert_eq!(back.samples.len(), recording.len());
}

#[test]
fn analysis_digest_tracks_the_recording_content() {
    let shape = shape(1.0, 0.5);
    let stimulus = shape.render().expect("stimulus");
    let recording = mock_recording(&stimulus, 48, cubic(0.3));
    let config = config(vec![1000.0]);
    let first = analyze(&recording, &shape, &config).expect("analysis");
    let mut other = recording.clone();
    other[100] += 1e-6;
    let second = analyze(&other, &shape, &config).expect("analysis");
    assert_eq!(first.recording_sha256.len(), 64);
    assert_ne!(first.recording_sha256, second.recording_sha256);
}

#[test]
fn mismatched_stimulus_length_is_rejected() {
    let shape = shape(1.0, 0.5);
    let stimulus = shape.render().expect("stimulus");
    let err = analyze_with_stimulus(
        &vec![0.0; shape.frames + 100],
        &shape,
        &stimulus[..stimulus.len() - 1],
        &config(vec![1000.0]),
    )
    .unwrap_err();
    assert_eq!(err.code(), khaen_calibration::sweep_thd::BAD_INPUT);
}
