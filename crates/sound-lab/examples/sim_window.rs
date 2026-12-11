//! 窗口彩排：把已渲染的 `play_*.wav` 经 plant 声学变成「设备会录到的」2 声道 raw。
//!
//! 目的：在没有声音的条件下，把窗口那条链路完整走一遍——
//! 渲染文件 → 声学 → 麦克风 raw（含前导/尾部、2 声道交织、24 bit）→ `bench-compare`。
//! 同时写一份假的 `<tag>_motu.raw`，验证它不会被当成录音。
//!
//! 用法：`cargo run -p khaen-sound-lab --example sim_window -- <wav目录> <plant目录> <输出目录>`

use std::path::Path;

use anyhow::{bail, Context, Result};

use khaen_sound_lab::cfg::LANE_PHYS;
use khaen_sound_lab::dsp::Fft;
use khaen_sound_lab::io;

const FS: f64 = 48000.0;
const LEAD_S: f64 = 2.5;
const TAIL_S: f64 = 3.5;
const N_MOTU_CH: usize = 20;
/// 模拟麦克风峰值电平：真机录音远低于 0 dBFS，这里定在 -20 dBFS，
/// 让彩排输出里的「麦克风峰值」也有真实量级（避免被误读成削顶）。
const MIC_PEAK_DBFS: f64 = -20.0;

fn main() -> Result<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a.len() < 3 {
        eprintln!("用法: sim_window <wav目录> <plant目录> <输出目录>");
        std::process::exit(2);
    }
    let wav_dir = Path::new(&a[0]);
    let plant_dir = Path::new(&a[1]);
    let out_dir = Path::new(&a[2]);
    io::ensure_dir(out_dir)?;

    let plants: Vec<Vec<f64>> = (0..LANE_PHYS.len())
        .map(|i| io::read_f64(plant_dir.join(format!("plant_{i}.f64"))))
        .collect::<Result<Vec<_>>>()
        .context("读 plant_*.f64")?;

    let mut wavs: Vec<_> = std::fs::read_dir(wav_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .map(|n| n.starts_with("play_") && n.ends_with(".wav"))
                .unwrap_or(false)
        })
        .collect();
    wavs.sort();
    if wavs.is_empty() {
        bail!("{} 里没有 play_*.wav", wav_dir.display());
    }

    let lead = (LEAD_S * FS) as usize;
    let tail = (TAIL_S * FS) as usize;
    for wav in &wavs {
        let name = wav
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let scheme = name
            .trim_start_matches("play_")
            .trim_end_matches(".wav")
            .to_string();
        let chans = io::read_wav24_multi(wav).with_context(|| format!("读 {name}"))?;
        let total = chans[0].len() + plants[0].len() - 1;
        let fft = Fft::new(total.next_power_of_two());
        let mut rec = vec![0.0f64; total];
        for (j, pj) in plants.iter().enumerate() {
            let c = fft.convolve(&chans[LANE_PHYS[j]], pj, total);
            for (t, v) in c.iter().enumerate() {
                rec[t] += v;
            }
        }
        let peak = rec.iter().fold(0.0f64, |m, v| m.max(v.abs())).max(1e-300);
        let mut mic = vec![0.0f64; lead + rec.len() + tail];
        let g = 10f64.powf(MIC_PEAK_DBFS / 20.0) / peak;
        for (t, v) in rec.iter().enumerate() {
            mic[lead + t] = v * g;
        }

        let mut bytes = Vec::with_capacity(mic.len() * 6);
        for v in mic.iter() {
            let q = (v.clamp(-0.9999, 0.9999) * 8_388_607.0).round() as i32;
            let u = (q & 0xFF_FFFF) as u32;
            bytes.extend_from_slice(&[
                (u & 0xFF) as u8,
                ((u >> 8) & 0xFF) as u8,
                ((u >> 16) & 0xFF) as u8,
            ]);
            bytes.extend_from_slice(&[0, 0, 0]);
        }
        std::fs::write(out_dir.join(format!("{scheme}_umik.raw")), &bytes)?;
        // 假 MOTU 输出：验证 find_recording 会把它排除（否则读进来的是 22 声道）
        let motu = vec![0u8; mic.len() * N_MOTU_CH * 3];
        std::fs::write(out_dir.join(format!("{scheme}_motu.raw")), &motu)?;

        println!(
            "  {scheme:<24} 麦克风 {:.1} s（前导 {LEAD_S} + 响应 {:.1} + 尾 {TAIL_S}）",
            mic.len() as f64 / FS,
            rec.len() as f64 / FS
        );
    }
    println!("  已写 {} 组模拟录音到 {}", wavs.len(), out_dir.display());
    Ok(())
}
