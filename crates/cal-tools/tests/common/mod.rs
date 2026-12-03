//! cal_step CLI 集成测试共用工具：确定性信号、WAV 写入、产物断言。
//!
//! 只用离线合成数据（正弦/噪声/已知 IR），不读仓库外文件、不碰设备。

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use khaen_calibration::microfft::{irfft, next_pow2_at_least, rfft, C64};

/// 被测 CLI。
pub const BIN: &str = env!("CARGO_BIN_EXE_khaen-cal-step");

/// 每个测试独立的临时目录。
pub fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let number = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "khaen-cal-step-{}-{}-{}",
        std::process::id(),
        tag,
        number
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// 跑 CLI。
pub fn run(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .output()
        .expect("spawn khaen-cal-step")
}

/// 跑 CLI 并要求成功，返回 stdout/stderr 文本。
pub fn run_ok(args: &[&str]) -> String {
    let output = run(args);
    assert!(
        output.status.success(),
        "expected success, status={:?}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// 读 JSON 文件。
pub fn read_json(path: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

/// 断言产物列表里每个文件都存在且 sha256 与内容一致。
pub fn assert_artifacts(artifacts: &serde_json::Value) {
    let list = artifacts.as_array().expect("artifacts is an array");
    assert!(!list.is_empty(), "artifacts must not be empty");
    for artifact in list {
        let path = artifact["path"].as_str().expect("artifact path");
        let sha = artifact["sha256"].as_str().expect("artifact sha256");
        let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("read {path}: {error}"));
        let actual = khaen_calibration::job::sha256_hex(&bytes);
        assert_eq!(sha, actual, "sha256 mismatch for {path}");
    }
}

/// 写 16-bit PCM 单声道 WAV（44 字节标准头），返回文件字节。
pub fn write_wav_i16(path: &Path, rate: u32, samples: &[f64]) {
    let data: Vec<i16> = samples
        .iter()
        .map(|value| (value.clamp(-1.0, 1.0) * 32_767.0).round() as i16)
        .collect();
    let data_len = data.len() * 2;
    let mut bytes = Vec::with_capacity(44 + data_len);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data_len as u32).to_le_bytes());
    for value in data {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    std::fs::write(path, bytes).expect("write wav");
}

/// 写 IEEE float32 单声道 WAV（44 字节标准头）。
pub fn write_wav_f32(path: &Path, rate: u32, samples: &[f64]) {
    let data_len = samples.len() * 4;
    let mut bytes = Vec::with_capacity(44 + data_len);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&3u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 4).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes());
    bytes.extend_from_slice(&32u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data_len as u32).to_le_bytes());
    for value in samples {
        bytes.extend_from_slice(&(*value as f32).to_le_bytes());
    }
    std::fs::write(path, bytes).expect("write wav");
}

/// 确定性 64-bit LCG（测试专用）。
#[derive(Clone, Debug)]
pub struct Rng {
    state: u64,
}

impl Rng {
    /// 新随机源。
    pub fn new(seed: u64) -> Self {
        Self { state: seed | 1 }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self
            .state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.state
    }

    /// [0, 1)。
    pub fn uniform(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 1.0) / ((1u64 << 53) as f64)
    }

    /// 均值 0、方差 1。
    pub fn normal(&mut self) -> f64 {
        let first = self.uniform();
        let second = self.uniform();
        (-2.0 * first.ln()).sqrt() * (2.0 * std::f64::consts::PI * second).cos()
    }
}

/// 白噪声（均匀分布，峰值幅度 amplitude）。
pub fn white_noise(seed: u64, frames: usize, amplitude: f64) -> Vec<f64> {
    let mut rng = Rng::new(seed);
    (0..frames)
        .map(|_| amplitude * (2.0 * rng.uniform() - 1.0))
        .collect()
}

/// 正弦（幅度 amplitude）。
pub fn sine(freq_hz: f64, amplitude: f64, seconds: f64, rate: f64) -> Vec<f64> {
    let frames = (seconds * rate) as usize;
    (0..frames)
        .map(|index| amplitude * (2.0 * std::f64::consts::PI * freq_hz * index as f64 / rate).sin())
        .collect()
}

/// 静音。
pub fn silence(seconds: f64, rate: f64) -> Vec<f64> {
    vec![0.0; (seconds * rate) as usize]
}

/// 线性卷积（FFT）。
pub fn convolve(a: &[f64], b: &[f64]) -> Vec<f64> {
    let nfft = next_pow2_at_least(a.len() + b.len());
    let fa = rfft(a, nfft);
    let fb = rfft(b, nfft);
    let product: Vec<C64> = fa
        .iter()
        .zip(fb.iter())
        .map(|(left, right)| {
            C64::new(
                left.re * right.re - left.im * right.im,
                left.re * right.im + left.im * right.re,
            )
        })
        .collect();
    let result = irfft(&product, nfft);
    result[..a.len() + b.len() - 1].to_vec()
}

/// 归一化到指定峰值。
pub fn normalize(samples: &mut [f64], peak: f64) {
    let current = samples
        .iter()
        .fold(0.0f64, |acc, value| acc.max(value.abs()));
    if current > 0.0 {
        let gain = peak / current;
        for value in samples.iter_mut() {
            *value *= gain;
        }
    }
}

/// 用频域幅度 + 任意相位函数合成一条 FIR/IR（相位单位 rad，freq 为 Hz）。
pub fn fir_with_phase(
    magnitude: impl Fn(f64) -> f64,
    phase: impl Fn(f64) -> f64,
    rate: f64,
    nfft: usize,
) -> Vec<f64> {
    let bins = nfft / 2 + 1;
    let spec: Vec<C64> = (0..bins)
        .map(|bin| {
            let freq = bin as f64 * rate / nfft as f64;
            let mag = magnitude(freq);
            let angle = phase(freq);
            C64::new(mag * angle.cos(), mag * angle.sin())
        })
        .collect();
    irfft(&spec, nfft)
}

/// 用频域幅度 + 线性相位（delay 样本）合成一条 FIR/IR。
///
/// magnitude 只给幅度（dB 已在调用方换算），相位用 -2*pi*f*delay/rate 保证群延迟恒为 delay。
pub fn fir_from_magnitude(
    magnitude: impl Fn(f64) -> f64,
    rate: f64,
    nfft: usize,
    delay: f64,
) -> Vec<f64> {
    let bins = nfft / 2 + 1;
    let spec: Vec<C64> = (0..bins)
        .map(|bin| {
            let freq = bin as f64 * rate / nfft as f64;
            let mag = magnitude(freq);
            let phase = -2.0 * std::f64::consts::PI * freq * delay / rate;
            C64::new(mag * phase.cos(), mag * phase.sin())
        })
        .collect();
    irfft(&spec, nfft)
}
