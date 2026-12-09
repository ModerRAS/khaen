//! 校准 -> 渲染的口径对齐验收（2026-12-09 集成要求）。
//!
//! 这里直接调用 `khaen_render` 自己的实现做对拍，而不是再抄一份期望值：
//! - 1/3 倍频程中心频率、band_edges、ms<->dBFS 三个基础量必须逐值相等；
//! - 同一段信号，本 crate 的频段电平必须等于 render 的 `band::Spectrum`；
//! - `khaen-render-levels` 写出来的 spec 必须能被 render 的解析器接受
//!   （字段名、必填项、band 递增、目标频段覆盖全部由它校验）。
//!
//! 三条里任何一条断了，说明「校准产物能直接喂给渲染」不再成立——这正是要红的时候。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use khaen_calibration::render_spec::{BandSpectrum, THIRD_OCTAVE_CENTERS};
use khaen_render::band::{band_edges as render_band_edges, ms_to_dbfs as render_ms_to_dbfs};

const BIN: &str = env!("CARGO_BIN_EXE_khaen-render-levels");

fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let number = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "khaen-render-levels-{}-{}-{}",
        std::process::id(),
        tag,
        number
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn run(args: &[String]) -> Output {
    Command::new(BIN)
        .args(args)
        .output()
        .expect("spawn khaen-render-levels")
}

fn arg(value: &str) -> String {
    value.to_string()
}

fn sine(freq_hz: f64, amplitude: f64, seconds: f64, rate: f64) -> Vec<f64> {
    let frames = (seconds * rate).round() as usize;
    (0..frames)
        .map(|index| amplitude * (2.0 * std::f64::consts::PI * freq_hz * index as f64 / rate).sin())
        .collect()
}

/// 宽带扫频（f0..f1 Hz），保证低频 7 个带都有能量。
fn chirp(f0: f64, f1: f64, seconds: f64, rate: f64) -> Vec<f64> {
    let frames = (seconds * rate).round() as usize;
    let mut phase = 0.0f64;
    let mut out = Vec::with_capacity(frames);
    for index in 0..frames {
        let u = index as f64 / frames as f64;
        let freq = f0 * (f1 / f0).powf(u);
        phase += 2.0 * std::f64::consts::PI * freq / rate;
        out.push(0.4 * phase.sin());
    }
    out
}

fn write_f64le(path: &Path, channels: &[Vec<f64>]) {
    let frames = channels[0].len();
    let mut bytes = Vec::with_capacity(frames * channels.len() * 8);
    for frame in 0..frames {
        for channel in channels {
            bytes.extend_from_slice(&channel[frame].to_le_bytes());
        }
    }
    std::fs::write(path, bytes).expect("write f64le");
}

/// render 没有暴露 dbfs_to_ms，用它的 ms_to_dbfs 口径反解一个均方值即可。
fn dbfs_to_ms(dbfs: f64) -> f64 {
    0.5 * 10f64.powf(dbfs / 10.0)
}

#[test]
fn centers_edges_and_level_conversion_match_render() {
    assert_eq!(
        THIRD_OCTAVE_CENTERS.to_vec(),
        khaen_render::band::THIRD_OCTAVE_CENTERS.to_vec()
    );
    for center in THIRD_OCTAVE_CENTERS {
        let (lo, hi) = render_band_edges(center);
        let (mine_lo, mine_hi) = khaen_calibration::render_spec::band_edges(center);
        assert_eq!(mine_lo, lo);
        assert_eq!(mine_hi, hi);
    }
    for value in [-40.0, -6.0206, 0.0, 3.0103] {
        let ms = dbfs_to_ms(value);
        assert_eq!(
            khaen_calibration::render_spec::ms_to_dbfs(ms),
            render_ms_to_dbfs(ms)
        );
        assert_eq!(
            khaen_calibration::render_spec::dbfs_to_ms(value),
            ms,
            "dbfs_to_ms must be the exact inverse"
        );
    }
}

#[test]
fn band_levels_match_render_spectrum_value_by_value() {
    let rate = 48_000.0;
    let signals: Vec<Vec<f64>> = vec![
        sine(1_000.0, 1.0, 0.5, rate),
        sine(100.0, 0.3, 0.5, rate),
        chirp(38.0, 1_100.0, 0.5, rate),
    ];
    for (index, signal) in signals.iter().enumerate() {
        let mine = BandSpectrum::of(signal, rate).expect("mine");
        let mine_levels = mine.center_levels_dbfs(&THIRD_OCTAVE_CENTERS);
        let theirs = khaen_render::band::Spectrum::of(signal, rate);
        for (band, center) in THIRD_OCTAVE_CENTERS.iter().enumerate() {
            let (lo, hi) = render_band_edges(*center);
            let want = theirs.band_dbfs(lo, hi);
            let got = mine_levels[band];
            if want.is_infinite() {
                assert!(
                    got.is_infinite(),
                    "signal {index} {center} Hz: {got} vs {want}"
                );
                continue;
            }
            // 两边的 FFT 实现不同（render 自带 DIT，本 crate 用 microfft），
            // 累加顺序差异在 -160 dB 量级会留下 1e-9 级的尾巴；1e-6 dB 足够区分
            // 「口径不同」（那会是 0.1 dB 以上）与「舍入不同」。
            assert!(
                (got - want).abs() < 1e-6,
                "signal {index} {center} Hz: {got} vs {want}"
            );
        }
        assert!((mine.bin_hz - rate / mine.nfft as f64).abs() < 1e-12);
    }
}

#[test]
fn cli_spec_is_accepted_by_the_render_parser() {
    let dir = temp_dir("spec");
    let rate = 48_000.0;
    let bands = [50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0];
    // 播放文件：与真机一致的多声道（这里 8 路，覆盖 0..7），每路都是 38–1100 Hz 扫频
    // （低频 7 个带都有能量，否则 reference_dbfs 会是 -inf 被拒）。
    let playback = chirp(38.0, 1_100.0, 0.5, rate);
    let playback_path = dir.join("play.f64");
    let playback_channels: Vec<Vec<f64>> = (0..8).map(|_| playback.clone()).collect();
    write_f64le(&playback_path, &playback_channels);
    let sweep_path = dir.join("sweep.f64");
    write_f64le(&sweep_path, &[chirp(38.0, 1_100.0, 0.2, rate)]);

    let ramp = serde_json::json!({
        "schema": "khaen-level-ramp/v1",
        "simulated": true,
        "ok": true,
        "channels": [
            {"channel": 0, "label": "FL", "bands_hz": bands,
             "measured_db_spl": [80.2, 79.8, 80.1, 79.9, 80.0, 80.3, 79.7],
             "outcome": "converged", "ok": true},
            {"channel": 7, "label": "SUB", "bands_hz": bands,
             "measured_db_spl": [80.0, 80.0, 80.0, 80.0, 80.0, 80.0, 80.0],
             "outcome": "converged", "ok": true}
        ]
    });
    let ramp_path = dir.join("ramp.json");
    std::fs::write(&ramp_path, serde_json::to_string(&ramp).expect("ramp json"))
        .expect("write ramp");
    let out = dir.join("spec.json");
    let output = run(&[
        arg("--ramp"),
        arg(&ramp_path.to_string_lossy()),
        arg("--playback"),
        arg(&playback_path.to_string_lossy()),
        arg("--playback-format"),
        arg("f64le"),
        arg("--playback-channels"),
        arg("8"),
        arg("--sweep"),
        arg(&sweep_path.to_string_lossy()),
        arg("--out"),
        arg(&out.to_string_lossy()),
        arg("--target-spl"),
        arg("80"),
        arg("--tolerance"),
        arg("0.5"),
        arg("--peak-ceiling"),
        arg("-24"),
        arg("--sub-channel"),
        arg("7"),
        arg("--speaker-map"),
        arg("0:0,6:7"),
    ]);
    assert!(
        output.status.success(),
        "status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    // 关键一步：交给 render 自己的解析器验收。
    let plan = khaen_render::plan::Plan::load(&out).expect("render must accept the spec");
    assert_eq!(plan.sample_rate, 48_000);
    assert_eq!(plan.peak_ceiling_dbfs, -24.0);
    assert_eq!(plan.target_spl_db, 80.0);
    assert_eq!(plan.speakers.len(), 2);
    assert_eq!(plan.speakers[0].channel, 0);
    assert_eq!(plan.speakers[1].channel, 7);
    // speaker-map 生效：0:0 与 6:7。
    assert_eq!(plan.speakers[1].speaker, 6);
    // 唤醒段默认打给 role=sub 的声道，也就是 --sub-channel 7。
    assert_eq!(plan.wake_channels(), vec![7]);
    let bands_out = &plan.speakers[0].bands;
    assert_eq!(bands_out.len(), 7);
    for (index, band) in bands_out.iter().enumerate() {
        assert_eq!(band.hz, bands[index]);
        let want_spl = ramp["channels"][0]["measured_db_spl"][index]
            .as_f64()
            .expect("spl");
        assert!((band.spl_db - want_spl).abs() < 1e-12);
        // reference_dbfs 必须等于「播放文件该声道该频段」的电平，用 render 自己的口径复算。
        let spectrum = khaen_render::band::Spectrum::of(&playback_channels[0], rate);
        let (lo, hi) = render_band_edges(band.hz);
        let want = spectrum.band_dbfs(lo, hi);
        assert!(
            (band.reference_dbfs - want).abs() < 1e-9,
            "band {} Hz: reference_dbfs {} vs {want}",
            band.hz,
            band.reference_dbfs
        );
        assert!((band.sensitivity_db() - (band.spl_db - band.reference_dbfs)).abs() < 1e-12);
    }
    // sweep 转存文件必须存在（Plan::load 已经按 spec 里的相对路径读过一次）。
    assert!(out.with_file_name("spec.json.sweep.f64").exists());
}

#[test]
fn cli_fails_when_the_ramp_has_no_measurement() {
    let dir = temp_dir("missing");
    let playback_path = dir.join("play.f64");
    write_f64le(&playback_path, &[chirp(38.0, 1_100.0, 0.2, 48_000.0)]);
    let sweep_path = dir.join("sweep.f64");
    write_f64le(&sweep_path, &[chirp(38.0, 1_100.0, 0.2, 48_000.0)]);
    let ramp = serde_json::json!({
        "channels": [
            {"channel": 0, "bands_hz": [50.0, 63.0],
             "measured_db_spl": [80.0, null]}
        ]
    });
    let ramp_path = dir.join("ramp.json");
    std::fs::write(&ramp_path, serde_json::to_string(&ramp).expect("json")).expect("write");
    let out = dir.join("spec.json");
    let output = run(&[
        arg("--ramp"),
        arg(&ramp_path.to_string_lossy()),
        arg("--playback"),
        arg(&playback_path.to_string_lossy()),
        arg("--playback-format"),
        arg("f64le"),
        arg("--playback-channels"),
        arg("1"),
        arg("--sweep"),
        arg(&sweep_path.to_string_lossy()),
        arg("--out"),
        arg(&out.to_string_lossy()),
    ]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "a null SPL must be a hard input error, stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(std::fs::metadata(&out).is_err());
}
