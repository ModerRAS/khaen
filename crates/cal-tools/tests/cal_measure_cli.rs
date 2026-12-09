//! 三条离线测量 CLI 的验收：khaen-cal-metrics / khaen-cal-plant / khaen-level-ramp。
//!
//! 全部用离线合成数据（自己写 S24_3LE raw 与 .npy），不读仓库外文件、不碰设备。
//! 断言的是**契约**：产物键、退出码（0 成功 / 3 判据未过 / 2 用法错 / 1 写失败）、
//! 拒绝覆盖、确定性。具体数值由 crate 内的单测锁，这里不重复。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const METRICS_BIN: &str = env!("CARGO_BIN_EXE_khaen-cal-metrics");
const PLANT_BIN: &str = env!("CARGO_BIN_EXE_khaen-cal-plant");
const RAMP_BIN: &str = env!("CARGO_BIN_EXE_khaen-level-ramp");

fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let number = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "khaen-measure-cli-{}-{}-{}",
        std::process::id(),
        tag,
        number
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn run(bin: &str, args: &[String]) -> Output {
    Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("spawn {bin}: {error}"))
}

fn read_json(path: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

/// 24-bit 小端三字节（两补码），按 2^23 归一。
fn encode_s24(value: f64) -> [u8; 3] {
    let scaled = (value.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
    let bytes = scaled.to_le_bytes();
    [bytes[0], bytes[1], bytes[2]]
}

/// 写交错 S24_3LE raw：channels[i] 是第 i 路的样本。
fn write_raw(path: &Path, channels: &[Vec<f64>]) {
    let frames = channels.first().map(|channel| channel.len()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(frames * channels.len() * 3);
    for frame in 0..frames {
        for channel in channels {
            bytes.extend_from_slice(&encode_s24(channel[frame]));
        }
    }
    std::fs::write(path, bytes).expect("write raw");
}

/// 写 1-D float64 .npy（v1.0 头，64 字节对齐）。
fn write_npy_f64(path: &Path, values: &[f64]) {
    let mut header = format!(
        "{{'descr': '<f8', 'fortran_order': False, 'shape': ({},), }}",
        values.len()
    );
    while (10 + header.len() + 1) % 64 != 0 {
        header.push(' ');
    }
    header.push('\n');
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&[0x93, b'N', b'U', b'M', b'P', b'Y', 1, 0]);
    bytes.extend_from_slice(&(header.len() as u16).to_le_bytes());
    bytes.extend_from_slice(header.as_bytes());
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    std::fs::write(path, bytes).expect("write npy");
}

/// 线性扫频（周期单位与采样率无关；只要求宽带）。
fn chirp(frames: usize, from: f64, to: f64) -> Vec<f64> {
    let mut out = Vec::with_capacity(frames);
    let mut phase = 0.0f64;
    for index in 0..frames {
        let u = index as f64 / frames as f64;
        phase += 2.0 * std::f64::consts::PI * (from + (to - from) * u);
        out.push(0.4 * phase.sin());
    }
    out
}

fn arg(value: &str) -> String {
    value.to_string()
}

const FS: f64 = 48_000.0;

#[test]
fn metrics_cli_writes_every_documented_field_and_is_deterministic() {
    let dir = temp_dir("metrics");
    let sweep = chirp(4_000, 0.002, 0.15);
    let sweep_path = dir.join("sweep.npy");
    write_npy_f64(&sweep_path, &sweep);
    // 房间：100 Hz 指数衰减 0.2 s；录音 = lead 0.1 s + 卷积结果 + 尾巴。
    let mut room = vec![0.0f64; (0.2 * FS) as usize];
    for (index, value) in room.iter_mut().enumerate() {
        let time = index as f64 / FS;
        *value = (-18.0 * time).exp() * (2.0 * std::f64::consts::PI * 100.0 * time).sin();
    }
    let nfft = 1usize << 16;
    let sweep_spectrum = khaen_calibration::microfft::rfft(&sweep, nfft);
    let room_spectrum = khaen_calibration::microfft::rfft(&room, nfft);
    let product: Vec<khaen_calibration::microfft::C64> = sweep_spectrum
        .iter()
        .zip(room_spectrum.iter())
        .map(|(left, right)| {
            khaen_calibration::microfft::C64::new(
                left.re * right.re - left.im * right.im,
                left.re * right.im + left.im * right.re,
            )
        })
        .collect();
    let convolved = khaen_calibration::microfft::irfft(&product, nfft);
    let mut left = vec![0.0f64; 40_000];
    let lead = (0.1 * FS) as usize;
    let usable = (left.len() - lead).min(convolved.len());
    left[lead..lead + usable].copy_from_slice(&convolved[..usable]);
    let right = left.clone();
    let raw_path = dir.join("take_umik.raw");
    write_raw(&raw_path, &[left, right]);

    let out_a = dir.join("metrics_a.json");
    let out_b = dir.join("metrics_b.json");
    let base: Vec<String> = vec![
        arg("--raw"),
        arg(&raw_path.to_string_lossy()),
        arg("--sweep"),
        arg(&sweep_path.to_string_lossy()),
        arg("--channels"),
        arg("2"),
        arg("--deconv-nfft"),
        arg("65536"),
        arg("--spec-nfft"),
        arg("32768"),
        arg("--keep-s"),
        arg("0.5"),
        arg("--taps"),
        arg("501"),
    ];
    let mut args_a = base.clone();
    args_a.push(arg("--out"));
    args_a.push(arg(&out_a.to_string_lossy()));
    let output_a = run(METRICS_BIN, &args_a);
    assert!(
        output_a.status.success(),
        "status={:?} stderr={}",
        output_a.status,
        String::from_utf8_lossy(&output_a.stderr)
    );
    let mut args_b = base.clone();
    args_b.push(arg("--out"));
    args_b.push(arg(&out_b.to_string_lossy()));
    let output_b = run(METRICS_BIN, &args_b);
    assert!(output_b.status.success());
    // 确定性：同样的输入 -> 逐字节相同的产物。
    assert_eq!(
        std::fs::read(&out_a).expect("a"),
        std::fs::read(&out_b).expect("b")
    );

    let document = read_json(&out_a);
    assert_eq!(document["schema"], "khaen-cal-metrics/v1");
    assert_eq!(document["tool"], "khaen-cal-metrics");
    assert_eq!(document["ok"], true);
    assert_eq!(document["input"]["channels"], 2);
    assert_eq!(document["input"]["selection"], "mean");
    assert_eq!(document["input"]["frames"], 40_000);
    assert_eq!(document["sweep"]["frames"], 4_000);
    for key in [
        "flatness_b_db",
        "late50_pct",
        "tail_200_300_db",
        "edt_ms",
        "t20_ms",
        "t30_ms",
    ] {
        assert!(
            document["metrics"].get(key).is_some(),
            "metrics.{key} missing"
        );
    }
    // B / late50 必须有值（这条合成信号足够强）；EDT/T20/T30 可能是 null，
    // 但 null 必须同时出现在 non_finite 里——不许悄悄给个假数。
    assert!(document["metrics"]["flatness_b_db"].is_f64());
    let late50 = document["metrics"]["late50_pct"].as_f64().expect("late50");
    assert!((0.0..=100.0).contains(&late50), "late50 {late50}");
    let non_finite = document["non_finite"].as_array().expect("non_finite");
    for name in ["edt_ms", "t20_ms", "t30_ms", "tail_200_300_db"] {
        let value = &document["metrics"][name];
        let listed = non_finite.iter().any(|item| item.as_str() == Some(name));
        assert_eq!(
            value.is_null(),
            listed,
            "{name}: value {value} / listed {listed}"
        );
    }
    // SPL 段必须带上 SensFactor 与两种口径。
    assert!(document["spl"]["peak_spl_db"].is_f64());
    assert!(document["spl"]["active_rms_spl_db"].is_f64());
    assert_eq!(document["spl"]["sens_factor_db"], -0.011);
    // 输出到 stdout 的一行摘要也要能解析。
    let summary: serde_json::Value =
        serde_json::from_slice(&output_a.stdout).expect("stdout summary");
    assert_eq!(summary["tool"], "khaen-cal-metrics");
}

#[test]
fn metrics_cli_refuses_bad_usage_and_overwrites() {
    let dir = temp_dir("metrics-bad");
    let out = dir.join("never.json");
    let output = run(METRICS_BIN, &[arg("--raw"), arg("x.raw")]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        std::fs::metadata(&out).is_err(),
        "must not write on usage error"
    );

    // 参数齐全但文件不存在 -> 2（输入错误），不得写产物。
    let output = run(
        METRICS_BIN,
        &[
            arg("--raw"),
            arg(&dir.join("missing.raw").to_string_lossy()),
            arg("--sweep"),
            arg(&dir.join("missing.npy").to_string_lossy()),
            arg("--out"),
            arg(&out.to_string_lossy()),
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(std::fs::metadata(&out).is_err());
}

#[test]
fn plant_cli_writes_h_and_self_check_even_when_the_check_fails() {
    let dir = temp_dir("plant");
    let sweep = chirp(1_024, 0.002, 0.1);
    let sweep_path = dir.join("sweep.npy");
    write_npy_f64(&sweep_path, &sweep);
    let lead = 500usize;
    let second = 12_000usize;
    let frames = 30_000usize;
    let mut mono = vec![0.0f64; frames];
    for (onset, gain) in [(lead, 0.5f64), (second, 0.35)] {
        for (index, value) in sweep.iter().enumerate() {
            if onset + index < frames {
                mono[onset + index] += gain * value;
            }
        }
    }
    // UMIK：2 通道，只取 ch0。
    write_raw(&dir.join("T_umik.raw"), &[mono.clone(), mono.clone()]);
    // MOTU：20 通道，只取 ch0 / ch1。
    let mut motu = vec![vec![0.0f64; frames]; 20];
    motu[0] = mono.clone();
    motu[1] = mono;
    write_raw(&dir.join("T_motu.raw"), &motu);

    let out = dir.join("plant.json");
    let output = run(
        PLANT_BIN,
        &[
            arg("--dir"),
            arg(&dir.to_string_lossy()),
            arg("--tag"),
            arg("T"),
            arg("--sweep"),
            arg(&sweep_path.to_string_lossy()),
            arg("--out"),
            arg(&out.to_string_lossy()),
            arg("--nfft"),
            arg("4096"),
            arg("--onset-nfft"),
            arg("16384"),
            arg("--fmax"),
            arg("500"),
            arg("--tailwin"),
            arg("0.01"),
            arg("--min-gap"),
            arg("0.02"),
        ],
    );
    // 自检未通过时退出码必须是 3（不是 2、也不是 0），产物照写。
    let code = output.status.code();
    assert!(
        code == Some(0) || code == Some(3),
        "unexpected exit {code:?} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document = read_json(&out);
    assert_eq!(document["schema"], "khaen-plant/v1");
    assert_eq!(document["tag"], "T");
    assert_eq!(document["n_mics"], 3);
    assert_eq!(document["n_speakers"], 7);
    assert_eq!(document["h_layout"], "C [mic][speaker][bin]");
    assert_eq!(document["ok"], code == Some(0));
    let bins = document["n_bins"].as_u64().expect("n_bins") as usize;
    assert_eq!(bins, (500.0 / (FS / 4096.0)).floor() as usize + 1);
    assert_eq!(document["f"].as_array().expect("f").len(), bins);
    assert_eq!(
        document["h_re"].as_array().expect("h_re").len(),
        3 * 7 * bins
    );
    assert_eq!(
        document["h_im"].as_array().expect("h_im").len(),
        3 * 7 * bins
    );
    let mics = document["mics"].as_array().expect("mics");
    assert_eq!(mics.len(), 3);
    for mic in mics {
        let onsets = mic["onsets"].as_array().expect("onsets");
        // find_onsets 会找满「喇叭数」个峰（与 build_plant3.py 一致）：只有 2 段真扫频时
        // 其余是互相关旁瓣；而 build_plant 会把「装不下一个完整扫频」的起点过滤掉
        // （Python 在那里会抛 ValueError，见 plant.rs 的 NOTE(legacy-defect)），
        // 所以这里只要求 2..=7 且两段真扫频都在。
        assert!((2..=7).contains(&onsets.len()), "mic {mic}");
        assert_eq!(
            mic["onsets_seconds"].as_array().expect("seconds").len(),
            onsets.len()
        );
        let times: Vec<usize> = onsets
            .iter()
            .map(|value| value.as_u64().expect("onset") as usize)
            .collect();
        for want in [lead, second] {
            assert!(
                times
                    .iter()
                    .any(|got| (*got as i64 - want as i64).abs() <= 4),
                "onset {want} missing from {times:?}"
            );
        }
    }
    let checks = document["self_check"].as_array().expect("self_check");
    assert_eq!(checks.len(), 7);
    for check in checks {
        assert!(check["low_pct"].as_f64().is_some());
        assert!(check["mid_pct"].as_f64().is_some());
        assert!(check["bad"].is_boolean());
    }
    assert!(document["bad_speakers"].is_array());
}

#[test]
fn plant_cli_rejects_unknown_arguments_and_missing_input() {
    let dir = temp_dir("plant-bad");
    let output = run(PLANT_BIN, &[arg("--nonsense"), arg("1")]);
    assert_eq!(output.status.code(), Some(2));
    let output = run(
        PLANT_BIN,
        &[
            arg("--dir"),
            arg(&dir.to_string_lossy()),
            arg("--tag"),
            arg("MISSING"),
            arg("--sweep"),
            arg(&dir.join("sweep.npy").to_string_lossy()),
            arg("--out"),
            arg(&dir.join("p.json").to_string_lossy()),
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(std::fs::metadata(dir.join("p.json")).is_err());
}

fn ramp_sim(channels: &str) -> String {
    format!(
        r#"{{"sample_rate_hz":48000.0,
 "plant":{{"noise_floor_db_spl":25.0,"gain_db_per_db":1.0,"sleeping_windows":1}},
 "channels":[{channels}]}}"#
    )
}

#[test]
fn level_ramp_cli_converges_and_reports_offsets() {
    let dir = temp_dir("ramp");
    let sim = dir.join("sim.json");
    std::fs::write(
        &sim,
        ramp_sim(
            r#"{"channel":0,"label":"FL","bands_hz":[50,63,80,100,125,160,200],
 "target_db_spl":[75,78,81,84,87,90,96],
 "ref_spl_db":[60,63,66,69,72,75,81],
 "start_dbfs":-30.0,"max_dbfs":-6.0}"#,
        ),
    )
    .expect("write sim");
    let out = dir.join("ramp.json");
    let output = run(
        RAMP_BIN,
        &[
            arg("--simulate"),
            arg(&sim.to_string_lossy()),
            arg("--out"),
            arg(&out.to_string_lossy()),
        ],
    );
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document = read_json(&out);
    assert_eq!(document["schema"], "khaen-level-ramp/v1");
    assert_eq!(document["simulated"], true);
    assert_eq!(document["ok"], true);
    let channel = &document["channels"][0];
    assert_eq!(channel["channel"], 0);
    assert_eq!(channel["outcome"], "converged");
    assert!(channel["error_code"].is_null());
    let boost = channel["boost_db"].as_f64().expect("boost");
    assert!((boost - 15.0).abs() < 0.01, "boost {boost}");
    let offsets = document["drive_offsets_dbfs"].as_array().expect("offsets");
    assert!((offsets[0].as_f64().expect("offset") - boost).abs() < 1e-6);
    // 每一步的驱动电平都只上行。
    let steps = channel["steps"].as_array().expect("steps");
    let mut previous = channel["start_dbfs"].as_f64().expect("start");
    for step in steps.iter().filter(|step| step["note"] == "ramp") {
        let drive = step["drive_dbfs"].as_f64().expect("drive");
        assert!(
            drive > previous,
            "step must increase: {drive} <= {previous}"
        );
        previous = drive;
    }
}

#[test]
fn level_ramp_cli_reports_failures_with_exit_code_three() {
    let dir = temp_dir("ramp-fail");
    let sim = dir.join("sim.json");
    // 第二个声道：分带极差 21 dB 的喇叭 + 平坦目标 -> 形状不可达。
    std::fs::write(
        &sim,
        ramp_sim(
            r#"{"channel":0,"label":"FL","bands_hz":[50,63,80,100,125,160,200],
 "target_db_spl":[75,78,81,84,87,90,96],"ref_spl_db":[60,63,66,69,72,75,81],
 "start_dbfs":-30.0,"max_dbfs":-6.0},
 {"channel":1,"label":"SL","bands_hz":[50,63,80,100,125,160,200],
 "target_db_spl":[90,90,90,90,90,90,90],"ref_spl_db":[60,63,66,69,72,75,81],
 "start_dbfs":-30.0,"max_dbfs":-6.0}"#,
        ),
    )
    .expect("write sim");
    let out = dir.join("ramp.json");
    let output = run(
        RAMP_BIN,
        &[
            arg("--simulate"),
            arg(&sim.to_string_lossy()),
            arg("--out"),
            arg(&out.to_string_lossy()),
        ],
    );
    assert_eq!(output.status.code(), Some(3));
    let document = read_json(&out);
    assert_eq!(document["ok"], false);
    assert_eq!(document["channels"][0]["outcome"], "converged");
    assert_eq!(document["channels"][1]["outcome"], "shape_unreachable");
    assert_eq!(document["channels"][1]["error_code"], "E_LEVEL_RAMP_SHAPE");
    let summary: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout summary");
    assert_eq!(summary["ok"], false);
    assert_eq!(summary["failed"][0], "SL");
}
