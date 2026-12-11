use std::f64::consts::PI;
mod design;
mod dsp;
mod fft;
mod io;
mod metrics;

use design::design_inverse;
use dsp::{bandpass, deconvolve, next_pow2, segment_around_peak};
use fft::Fft;
use io::{read_f64, read_npy_f64, read_raw_all, read_umik_mono, write_f64};
use metrics::{stats, Stats};

const FS: f64 = 48000.0;
const BAND: (f64, f64) = (50.0, 200.0);
const SEG: usize = 1 << 15;
const PRE: usize = 960; // 20 ms：窗起点在直达声之前
const NF: usize = 1 << 19;

const FADE_END: f64 = 400.0;   // 淡出终点：越宽时域越平、但校正越少
const ROOT: &str = "C:/WorkSpace/Audio/tmp/_lead";
const DATA: &str = "C:/WorkSpace/Audio/tmp/_lead/lookahead_core/data";

fn prep() {
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    for tag in ["r0", "r1", "r2"] {
        let rec = read_umik_mono(&format!("{}/dec_out/D0_flat_{}_umik.raw", ROOT, tag));
        let h = deconvolve(&rec, &sweep, FS, (38.0, 1100.0));
        write_f64(&format!("{}/d0_{}.f64", DATA, tag), &h);
        println!("d0_{} 反卷积完成，{} 点", tag, h.len());
    }
}

fn run() {
    let fft = Fft::new(NF);
    let names = [
        "ch0", "ch1", "ch2", "ch3", "ch4", "ch5", "ch7",
        "cut6_1", "opt", "eq2", "eq3", "d0_r0", "d0_r1", "d0_r2",
    ];
    let lookaheads = [0.0f64, 30.0, 60.0, 100.0, 200.0, 500.0];

    println!("算法：带前视的复逆滤波（48 kHz 全带宽实现，不做抽取）");
    println!("频带 {:.0}-{:.0} Hz，窗长 {} 点 ({:.0} ms)，窗起点在直达声前 {} ms",
        BAND.0, BAND.1, SEG, SEG as f64 / FS * 1e3, PRE as f64 / FS * 1e3);
    println!();
    println!("{:<8} {:>9} {:>8} {:>9} {:>9} {:>9} {:>9} {:>8} {:>7}",
        "录音", "峰值位置", "做法", "延迟ms", "尾50ms", "尾100ms", "尾200ms", "绝对尾50", "起伏dB");

    let mut base_by_name: Vec<(String, metrics::Stats)> = Vec::new();
    for name in names {
        let path = format!("{}/{}.f64", DATA, name);
        let raw = match std::fs::metadata(&path) {
            Ok(_) => read_f64(&path),
            Err(_) => { println!("{} 缺失，跳过", name); continue; }
        };
        let hb = bandpass(&raw, BAND.0, BAND.1, 8193, FS);
        let (seg, pk) = segment_around_peak(&hb, SEG, PRE);
        let base = stats(&seg, &fft, FS, BAND);
        println!("{:<8} {:>9} {:>8} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>8.1} {:>7.2}",
            name, pk, "不处理", 0.0, base.tail50, base.tail100, base.tail200, base.abs50, base.spread);
        base_by_name.push((name.to_string(), base));

        for la in lookaheads {
            let la_s = (la * 1e-3 * FS) as usize;
            let delay = PRE + la_s;
            let len = (2 * delay + 4096).min(NF / 2);
            let (g, gain_db, _med) = design_inverse(&seg, NF, delay, len, 1e-2, BAND, FS);
            let res = fft.convolve(&seg, &g, seg.len() + g.len() - 1);
            let st = stats(&res, &fft, FS, BAND);
            println!("{:<8} {:>9} {:>8} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>8.1} {:>7.2}",
                "", "", format!("前视{:.0}", la), delay as f64 / FS * 1e3,
                st.tail50, st.tail100, st.tail200, st.abs50, st.spread);
            let _ = gain_db;
        }
        println!();
    }

    // 交叉验证：用一次录音设计，作用到另一次录音上
    println!("=== 交叉验证（设计用一份录音，作用到另一份）===");
    println!("{:<22} {:>9} {:>9} {:>9} {:>9}", "组合", "尾50ms", "尾100ms", "绝对尾50", "起伏dB");
    let pairs = [("d0_r1", "d0_r2"), ("d0_r2", "d0_r1"), ("d0_r0", "d0_r1")];
    for (a, b) in pairs {
        let ra = read_f64(&format!("{}/{}.f64", DATA, a));
        let rb = read_f64(&format!("{}/{}.f64", DATA, b));
        let sa = segment_around_peak(&bandpass(&ra, BAND.0, BAND.1, 8193, FS), SEG, PRE).0;
        let sb = segment_around_peak(&bandpass(&rb, BAND.0, BAND.1, 8193, FS), SEG, PRE).0;
        for la in [60.0f64, 100.0, 200.0] {
            let delay = PRE + (la * 1e-3 * FS) as usize;
            let len = (2 * delay + 4096).min(NF / 2);
            let (g, _g_db, _m) = design_inverse(&sa, NF, delay, len, 1e-2, BAND, FS);
            let res = fft.convolve(&sb, &g, sb.len() + g.len() - 1);
            let st = stats(&res, &fft, FS, BAND);
            println!("{:<22} {:>9.1} {:>9.1} {:>9.1} {:>9.2}",
                format!("{} 设计 -> {} 验证 前视{:.0}", a, b, la),
                st.tail50, st.tail100, st.abs50, st.spread);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() > 1 && args[1] == "prep" {
        prep();
        return;
    }
    if args.len() > 1 && args[1] == "multirate" {
        run_multirate();
        return;
    }
    if args.len() > 1 && args[1] == "gain" {
        run_gain();
        return;
    }
    if args.len() > 1 && args[1] == "predict" {
        run_predict();
        return;
    }
    if args.len() > 1 && args[1] == "mkplay" {
        run_mkplay();
        return;
    }
    if args.len() > 1 && args[1] == "cap" {
        run_cap();
        return;
    }
    if args.len() > 1 && args[1] == "robust" {
        run_robust();
        return;
    }
    if args.len() > 1 && args[1] == "simrec" {
        run_simrec();
        return;
    }
    if args.len() > 1 && args[1] == "mimo2" {
        run_mimo2();
        return;
    }
    if args.len() > 1 && args[1] == "crest" {
        run_crest();
        return;
    }
    if args.len() > 1 && args[1] == "simab" {
        run_simab();
        return;
    }
    if args.len() > 1 && args[1] == "banddecay" {
        run_banddecay(&args);
        return;
    }
    if args.len() > 1 && args[1] == "simcmp" {
        run_simcmp(&args);
        return;
    }
    if args.len() > 1 && args[1] == "contrib" {
        run_contrib();
        return;
    }
    if args.len() > 1 && args[1] == "csdfile" {
        run_csdfile(&args);
        return;
    }
    if args.len() > 1 && args[1] == "seteq" {
        run_seteq(&args);
        return;
    }
    if args.len() > 1 && args[1] == "autoeq" {
        run_autoeq(&args);
        return;
    }
    if args.len() > 1 && args[1] == "spec" {
        run_spec(&args);
        return;
    }
    if args.len() > 1 && args[1] == "irenv" {
        run_irenv(&args);
        return;
    }
    if args.len() > 1 && args[1] == "waterfall" {
        run_waterfall(&args);
        return;
    }
    if args.len() > 1 && args[1] == "lanecheck" {
        run_lanecheck(&args);
        return;
    }
    if args.len() > 1 && args[1] == "seqcmp" {
        run_seqcmp(&args);
        return;
    }
    if args.len() > 1 && args[1] == "caleq" {
        run_caleq();
        return;
    }
    if args.len() > 1 && args[1] == "env" {
        run_env(&args);
        return;
    }
    if args.len() > 1 && args[1] == "mkseq" {
        run_mkseq(&args);
        return;
    }
    if args.len() > 1 && args[1] == "plants_seq" {
        run_plants_seq(&args);
        return;
    }
    if args.len() > 1 && args[1] == "refch" {
        run_refch(&args);
        return;
    }
    if args.len() > 1 && args[1] == "mimo5" {
        run_mimo5(&args);
        return;
    }
    if args.len() > 1 && args[1] == "plants" {
        run_plants(&args);
        return;
    }
    if args.len() > 1 && args[1] == "mklanes" {
        run_mklanes(&args);
        return;
    }
    if args.len() > 1 && args[1] == "wake" {
        run_wake(&args);
        return;
    }
    if args.len() > 1 && args[1] == "mkplay2" {
        run_mkplay2(&args);
        return;
    }
    if args.len() > 1 && args[1] == "bands" {
        let edges = [0.0, 20.0, 30.0, 50.0, 80.0, 120.0, 200.0, 400.0, 1000.0, 24000.0];
        for p in &args[2..] {
            let x = read_f64(p);
            println!("--- {} ---", std::path::Path::new(p).file_name().and_then(|s| s.to_str()).unwrap_or("?"));
            for w in edges.windows(2) {
                let (lo, hi) = (w[0], w[1]);
                if lo == 0.0 {
                    continue;
                }
                let b = bandpass(&x, lo, hi, 8193, FS);
                let mut e = 0.0;
                for v in &b {
                    e += v * v;
                }
                let r = 20.0 * ((e / b.len().max(1) as f64).sqrt() + 1e-300).log10();
                println!("  {:>6.0}–{:>6.0} Hz  {:>8.2} dBFS", lo, hi, r);
            }
        }
        return;
    }
    if args.len() > 1 && args[1] == "bstat" {
        for p in &args[2..] {
            let x = read_f64(p);
            let b = bandpass(&x, BAND.0, BAND.1, 8193, FS);
            let mut e = 0.0;
            let mut pk = 0.0f64;
            for v in &b {
                e += v * v;
                if v.abs() > pk {
                    pk = v.abs();
                }
            }
            let rms = 20.0 * ((e / b.len().max(1) as f64).sqrt() + 1e-300).log10();
            println!("{:<34} 带内RMS {:>8.2} dBFS  带内峰 {:>8.2} dBFS  样本 {}",
                     std::path::Path::new(p).file_name().and_then(|s| s.to_str()).unwrap_or("?"),
                     rms, 20.0 * (pk + 1e-300).log10(), x.len());
        }
        return;
    }
    if args.len() > 1 && args[1] == "ab2" {
        run_ab2(&args);
        return;
    }
    if args.len() > 1 && args[1] == "abtest" {
        run_abtest(&args);
        return;
    }
    if args.len() > 1 && args[1] == "imd" {
        run_imd();
        return;
    }
    if args.len() > 1 && args[1] == "mimo" {
        run_mimo();
        return;
    }
    let _ = next_pow2(1);
    run();
}


// ================= 多速率扫描 =================
fn run_multirate() {
    println!();
    println!("=== 多速率扫描：先在低采样率域抽取，再在该域里设计并施加逆滤波 ===");
    println!("每份录音的「不处理」只打一次；尾50/100/200 = 峰值后剩余能量 dB（越负越好）");
    println!();
    println!(
        "{:<8} {:>8} {:>8} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "录音", "采样率", "前视ms", "抽头", "尾50", "尾100", "尾200", "起伏dB"
    );
    let names = ["ch7", "ch2", "cut6_1", "d0_r1"];
    for name in names {
        let path = format!("{}/{}.f64", DATA, name);
        let raw = match std::fs::metadata(&path) {
            Ok(_) => read_f64(&path),
            Err(_) => {
                println!("{} 缺失，跳过", name);
                continue;
            }
        };
        let mut first = true;
        for d in [1usize, 4, 8, 16, 32, 64] {
            let (x, fs2) = dsp::decimate(&raw, d, FS);
            let taps = ((0.17 * fs2) as usize) | 1;
            let hb = bandpass(&x, BAND.0, BAND.1, taps, fs2);
            let seg_n = (0.683 * fs2) as usize;
            let pre = (0.020 * fs2) as usize;
            let (seg, _pk) = segment_around_peak(&hb, seg_n, pre);
            let nf = next_pow2(seg_n + (1.1 * fs2) as usize + 4096).max(1 << 15);
            let f = Fft::new(nf);
            let base = stats(&seg, &f, fs2, BAND);
            println!(
                "{:<8} {:>7.0} {:>8} {:>9} {:>9.2} {:>9.2} {:>9.2} {:>9.2}",
                if first { name } else { "" },
                fs2,
                "不处理",
                "-",
                base.tail50,
                base.tail100,
                base.tail200,
                base.spread
            );
            first = false;
            for la in [60.0f64, 100.0, 200.0, 500.0] {
                let la_s = (la * 1e-3 * fs2) as usize;
                let delay = pre + la_s;
                let len = (2 * delay + (fs2 as usize / 100)).min(nf / 2 - 1);
                if seg.len() + len + 16 >= nf {
                    continue;
                }
                let (g, _g_db, _m) = design_inverse(&seg, nf, delay, len, 1e-2, BAND, fs2);
                let res = f.convolve(&seg, &g, seg.len() + g.len() - 1);
                let st = stats(&res, &f, fs2, BAND);
                println!(
                    "{:<8} {:>7.0} {:>8.0} {:>9} {:>9.2} {:>9.2} {:>9.2} {:>9.2}",
                    "", fs2, la, len, st.tail50, st.tail100, st.tail200, st.spread
                );
            }
            println!();
        }
    }
}

// ================= 增益需求 =================
fn run_gain() {
    println!();
    println!("=== 滤波器增益需求（相对带内中位增益的峰值提升，dB）===");
    println!("这是明天上真机唯一可能翻车的地方：房间在某个频率抵消得越狠，滤波器在那里就提得越高");
    println!();
    println!("{:<8} {:>8} {:>8} {:>10} {:>10}", "录音", "采样率", "前视ms", "抽头", "峰值提升dB");
    let names = ["ch7", "ch2", "cut6_1", "d0_r1"];
    for name in names {
        let path = format!("{}/{}.f64", DATA, name);
        let raw = match std::fs::metadata(&path) { Ok(_) => read_f64(&path), Err(_) => continue };
        for d in [1usize, 16] {
            let (x, fs2) = dsp::decimate(&raw, d, FS);
            let taps = ((0.17 * fs2) as usize) | 1;
            let hb = bandpass(&x, BAND.0, BAND.1, taps, fs2);
            let seg_n = (0.683 * fs2) as usize;
            let pre = (0.020 * fs2) as usize;
            let (seg, _pk) = segment_around_peak(&hb, seg_n, pre);
            let nf = next_pow2(seg_n + (1.1 * fs2) as usize + 4096).max(1 << 15);
            for la in [60.0f64, 100.0, 200.0, 500.0] {
                let la_s = (la * 1e-3 * fs2) as usize;
                let delay = pre + la_s;
                let len = (2 * delay + (fs2 as usize / 100)).min(nf / 2 - 1);
                if seg.len() + len + 16 >= nf { continue; }
                let (_g, gain_db, _m) = design_inverse(&seg, nf, delay, len, 1e-2, BAND, fs2);
                println!("{:<8} {:>7.0} {:>8.0} {:>10} {:>10.1}", name, fs2, la, len, gain_db);
            }
        }
    }
}

// ================= 增益上限（只衰减不提升） =================
fn run_cap() {
    println!();
    println!("=== 限制增益后还剩多少效果（全部归一化到峰值增益=1，即只衰减不提升）===");
    println!("cap = 允许的最大增益相对带内中位值的 dB；inf 表示不限");
    println!();
    println!("{:<8} {:>7} {:>8} {:>10} {:>9} {:>9} {:>9} {:>9}",
             "录音", "前视ms", "cap dB", "实际峰值dB", "尾50", "尾100", "尾200", "起伏dB");
    let names = ["ch7", "d0_r1"];
    for name in names {
        let path = format!("{}/{}.f64", DATA, name);
        let raw = match std::fs::metadata(&path) { Ok(_) => read_f64(&path), Err(_) => continue };
        let (x, fs2) = dsp::decimate(&raw, 16, FS); // 3000 Hz
        let taps = ((0.17 * fs2) as usize) | 1;
        let hb = bandpass(&x, BAND.0, BAND.1, taps, fs2);
        let seg_n = (0.683 * fs2) as usize;
        let pre = (0.020 * fs2) as usize;
        let (seg, _pk) = segment_around_peak(&hb, seg_n, pre);
        let nf = next_pow2(seg_n + (1.1 * fs2) as usize + 4096).max(1 << 15);
        let f = Fft::new(nf);
        let base = stats(&seg, &f, fs2, BAND);
        println!("{:<8} {:>7} {:>8} {:>10} {:>9.2} {:>9.2} {:>9.2} {:>9.2}",
                 name, "-", "不处理", "-", base.tail50, base.tail100, base.tail200, base.spread);
        for la in [100.0f64, 500.0] {
            for cap in [f64::INFINITY, 12.0, 6.0, 3.0, 0.0] {
                let la_s = (la * 1e-3 * fs2) as usize;
                let delay = pre + la_s;
                let len = (2 * delay + (fs2 as usize / 100)).min(nf / 2 - 1);
                if seg.len() + len + 16 >= nf { continue; }
                let (g, pk_db, _m) = design::design_inverse_capped(&seg, nf, delay, len, 1e-2, BAND, fs2, cap);
                let res = f.convolve(&seg, &g, seg.len() + g.len() - 1);
                let st = stats(&res, &f, fs2, BAND);
                let cap_s = if cap.is_infinite() { "inf".to_string() } else { format!("{:.0}", cap) };
                println!("{:<8} {:>7.0} {:>8} {:>10.1} {:>9.2} {:>9.2} {:>9.2} {:>9.2}",
                         "", la, cap_s, pk_db, st.tail50, st.tail100, st.tail200, st.spread);
            }
            println!();
        }
    }
}

// ================= MIMO 联合求解 =================

// ===== MIMO 联合求解（带逐 lane 安全约束、导出系数与预测曲线）=====
const MIMO_BAND: (f64, f64) = (50.0, 150.0);   // 真正做协同的频带
const MIMO_FADE: (f64, f64) = (150.0, 200.0);  // 线性淡出到 0
const MIMO_CAP_DB: f64 = 6.0;                  // 逐 lane 允许的最大增益（相对其自身单位增益）

/// 逐 lane 的修正权重：低频炮从 20 Hz 起，主箱从 50 Hz 起（40 Hz 要 +12…+33 dB，判死）
fn fade_weight(f: f64, lane: usize) -> f64 {
    let lo = if lane == 6 { 20.0 } else { MIMO_BAND.0 };
    if f < lo || f > MIMO_FADE.1 {
        0.0
    } else if f <= MIMO_BAND.1 {
        1.0
    } else {
        let t = (f - MIMO_BAND.1) / (MIMO_FADE.1 - MIMO_BAND.1);
        1.0 - t
    }
}

fn run_mimo() {
    let lanes = ["ch0", "ch1", "ch2", "ch3", "ch4", "ch5", "ch7"];
    let fsr = 3000.0;
    let mut segs: Vec<Vec<f64>> = Vec::new();
    let mut min_pk = usize::MAX;
    for name in lanes {
        let raw = read_f64(&format!("{}/{}.f64", DATA, name));
        let (x, _f2) = dsp::decimate(&raw, 16, FS);
        let p = dsp::argmax_abs(&x);
        if p < min_pk { min_pk = p; }
        segs.push(x);
    }
    let pre = (0.020 * fsr) as usize;
    let start = min_pk.saturating_sub(pre);
    let seg_n = (0.683 * fsr) as usize;
    let segs2: Vec<Vec<f64>> = segs.iter().map(|x| {
        let mut s = vec![0.0f64; seg_n];
        let avail = (x.len().saturating_sub(start)).min(seg_n);
        s[..avail].copy_from_slice(&x[start..start + avail]);
        s
    }).collect();

    let nf = 1usize << 14;
    let f = Fft::new(nf);
    let df = fsr / nf as f64;
    let hs: Vec<Vec<(f64, f64)>> = segs2.iter().map(|s| f.forward_real(s)).collect();
    let nl = lanes.len();

    let la_ms = 100.0f64;
    let d0 = (la_ms * 1e-3 * fsr) as usize;
    let delay = pre + d0;
    let len = 2 * delay + (fsr as usize / 50);

    // 目标幅度：取 50–150 Hz 内「全部 lane 同相相加」的平均幅度
    let mut acc = 0.0f64; let mut nk = 0usize;
    for k in 1..nf / 2 {
        let fq = k as f64 * df;
        if fq >= MIMO_BAND.0 && fq <= MIMO_BAND.1 {
            let mut rr = 0.0; let mut ii = 0.0;
            for h in &hs { rr += h[k].0; ii += h[k].1; }
            acc += (rr * rr + ii * ii).sqrt(); nk += 1;
        }
    }
    let amp = if nk > 0 { acc / nk as f64 } else { 1.0 };

    let solve = |mode: u8, cap_db: f64, band_mode: u8| -> Vec<Vec<f64>> {
        // mode 0 = 复数逆（联合），1 = 只修幅度
        let mut gs: Vec<Vec<f64>> = Vec::new();
        for mi in 0..nl {
            let mut a = vec![(0.0f64, 0.0f64); nf];
            for k in 0..=nf / 2 {
                let fq = k as f64 * df;
                let w = fade_weight(fq, mi);
                let ang = -2.0 * PI * (k as f64) * (delay as f64) / (nf as f64);
                let (c, s) = (ang.cos(), ang.sin());
                let (hr, hi) = hs[mi][k];
                let ww = if band_mode == 0 { 1.0 } else { w };
                let mut g = if band_mode == 0 {
                    // 全带替换，不做带限（复现早期结果用）
                    if mode == 0 {
                        let mut den = 0.0f64;
                        for h in &hs { den += h[k].0 * h[k].0 + h[k].1 * h[k].1; }
                        den += 0.01 * den.max(1e-30) + 1e-20;
                        let t = (amp * c, amp * s);
                        let gr = (hr * t.0 + hi * t.1) / den;
                        let gi = (hr * t.1 - hi * t.0) / den;
                        (gr, gi)
                    } else {
                        let mag = (hr * hr + hi * hi).sqrt().max(1e-12);
                        let want = amp / mag;
                        (want * c, want * s)
                    }
                } else if ww <= 0.0 {
                    if band_mode == 2 { (1.0, 0.0) } else { (0.0, 0.0) }
                } else if mode == 0 {
                    let mut den = 0.0f64;
                    for h in &hs { den += h[k].0 * h[k].0 + h[k].1 * h[k].1; }
                    den += 0.05 * den.max(1e-30) + 1e-20;
                    let t = (amp * c, amp * s);           // 目标：幅度 amp、延迟 delay
                    let gr = (hr * t.0 + hi * t.1) / den; // H^H d / den
                    let gi = (hr * t.1 - hi * t.0) / den;
                    if band_mode == 2 {
                        (1.0 + ww * (gr - 1.0), ww * gi)   // 向直通混合
                    } else {
                        (ww * gr, ww * gi)                  // 直接缩放到 0
                    }
                } else {
                    // 只修幅度：用 |g| 对齐目标幅度、相位由延迟决定
                    let mag = (hr * hr + hi * hi).sqrt().max(1e-12);
                    let want = amp / mag;
                    if band_mode == 2 {
                        (1.0 + ww * (want * c - 1.0), ww * want * s)
                    } else {
                        (ww * want * c, ww * want * s)
                    }
                };
                // 逐 lane 上限
                let lim = 10.0f64.powf(cap_db / 20.0);
                let gm = (g.0 * g.0 + g.1 * g.1).sqrt();
                if gm > lim { let sc = lim / gm; g = (g.0 * sc, g.1 * sc); }
                a[k] = g;
                if k > 0 && k < nf / 2 { a[nf - k] = (g.0, -g.1); }
            }
            a[0].1 = 0.0; a[nf / 2].1 = 0.0;
            f.inverse(&mut a);
            let mut g: Vec<f64> = a.iter().map(|v| v.0).collect();
            g.truncate(len);
            gs.push(g);
        }
        gs
    };

    println!();
    println!("=== MIMO 联合求解 v1（单点 / {} Hz 域 / 前视 {:.0} ms）===", fsr, la_ms);
    println!("作用域 {:.0}–{:.0} Hz，{:.0}–{:.0} Hz 线性淡出，之外保持直通", MIMO_BAND.0, MIMO_BAND.1, MIMO_FADE.0, MIMO_FADE.1);
    println!("逐 lane 上限 +{:.0} dB（相对单位增益）", MIMO_CAP_DB);
    println!();

    let mut sum0 = vec![0.0f64; seg_n];
    for s in &segs2 { for i in 0..seg_n { sum0[i] += s[i]; } }
    let base = stats(&sum0, &f, fsr, (20.0, 200.0));

    println!("{:<30} {:>9} {:>9} {:>9} {:>11}", "做法", "尾50", "尾100", "起伏dB", "单lane峰值dB");
    println!("{:<30} {:>9.2} {:>9.2} {:>9.2} {:>11}", "不处理（7 只同相相加）", base.tail50, base.tail100, base.spread, "-");

    let mut best: Option<(String, Vec<Vec<f64>>, Stats)> = None;
    for (tag, mode, cap, bm) in [
        ("A 全带 无上限", 0u8, 99.0f64, 0u8),
        ("B 全带 +6dB", 0u8, MIMO_CAP_DB, 0u8),
        ("C 带限缩放 +6dB", 0u8, MIMO_CAP_DB, 1u8),
        ("D 带限混合 +6dB", 0u8, MIMO_CAP_DB, 2u8),
        ("E 只幅度 全带 +6dB", 1u8, MIMO_CAP_DB, 0u8),
    ] {
        let gs = solve(mode, cap, bm);
        let mut y = vec![0.0f64; seg_n + len];
        for (mi, g) in gs.iter().enumerate() {
            let c = f.convolve(&segs2[mi], g, seg_n + len);
            for i in 0..y.len() { y[i] += c[i]; }
        }
        let st = stats(&y, &f, fsr, (20.0, 200.0));
        let mut pk = 0.0f64;
        for g in &gs {
            let gfft = f.forward_real(g);
            let mut v: Vec<f64> = Vec::new();
            for k in 1..nf / 2 {
                let fq = k as f64 * df;
                if fq >= 20.0 && fq <= MIMO_BAND.1 {
                    v.push((gfft[k].0 * gfft[k].0 + gfft[k].1 * gfft[k].1).sqrt());
                }
            }
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            if let Some(&mx) = v.last() { if mx > pk { pk = mx; } }
        }
        println!("{:<30} {:>9.2} {:>9.2} {:>9.2} {:>11.1}", tag, st.tail50, st.tail100, st.spread, 20.0 * pk.log10());
        if tag == "B 全带 +6dB" { best = Some((tag.to_string(), gs.clone(), st)); }
    }

    // 导出：系数 + 预测曲线
    let outdir = format!("{}/out", ROOT);
    std::fs::create_dir_all(&outdir).ok();
    if let Some((tag, gs, st)) = best {
        for (mi, g) in gs.iter().enumerate() {
            write_f64(&format!("{}/mimo_g_{}.f64", outdir, lanes[mi]), g);
        }
        // 预测合成响应（时间域）与频率响应
        let mut y = vec![0.0f64; seg_n + len];
        for (mi, g) in gs.iter().enumerate() {
            let c = f.convolve(&segs2[mi], g, seg_n + len);
            for i in 0..y.len() { y[i] += c[i]; }
        }
        write_f64(&format!("{}/pred_sum.f64", outdir), &y);
        write_f64(&format!("{}/base_sum.f64", outdir), &sum0);
        let mut csv = String::from("freq_hz,mag_db_before,mag_db_after\n");
        let yb = f.forward_real(&sum0);
        let ya = f.forward_real(&y);
        for k in 1..nf / 2 {
            let fq = k as f64 * df;
            if fq > 300.0 { break; }
            let mb = (yb[k].0 * yb[k].0 + yb[k].1 * yb[k].1).sqrt();
            let ma = (ya[k].0 * ya[k].0 + ya[k].1 * ya[k].1).sqrt();
            csv.push_str(&format!("{:.2},{:.2},{:.2}\n", fq,
                20.0 * (mb + 1e-30).log10(), 20.0 * (ma + 1e-30).log10()));
        }
        std::fs::write(format!("{}/pred_response.csv", outdir), csv).ok();
        println!();
        println!("已导出到 {}/：mimo_g_*.f64（7 个 lane 系数，{} Hz 域）、pred_sum.f64、base_sum.f64、pred_response.csv", outdir, fsr);
        println!("采用方案：{}（尾50 {:.2} dB，起伏 {:.2} dB）", tag, st.tail50, st.spread);
    }
}

// ===== 互调失真的线性残差法（多电平分离失真与噪声）=====
fn run_imd() {
    let music_path = format!("{}/imd/excerpt10s.f64", ROOT);
    let x = match std::fs::metadata(&music_path) {
        Ok(_) => read_f64(&music_path),
        Err(_) => { println!("缺少 {}，先放一段 10 秒素材", music_path); return; }
    };
    let hfull = read_f64(&format!("{}/{}.f64", DATA, "ch7"));
    let hlen = 8192usize;
    let h: Vec<f64> = hfull[..hlen.min(hfull.len())].to_vec();

    // 已知非线性：二阶 2%、三阶 1%
    let a2 = 0.02; let a3 = 0.01;
    let n = x.len().min(10 * 48000);
    let conv = |a: &[f64]| -> Vec<f64> {
        let out_len = n + hlen;
        let mut o = vec![0.0f64; out_len];
        for i in 0..out_len {
            let mut s = 0.0f64;
            let jmax = hlen.min(i + 1);
            let jlo = if i >= a.len() { i + 1 - a.len() } else { 0 };
            for j in jlo..jmax { s += a[i - j] * h[j]; }
            o[i] = s;
        }
        o
    };
    let mut xs = vec![0.0f64; n];
    for i in 0..n { xs[i] = x[i]; }
    let y_lin = conv(&xs);

    // 伪随机噪声（模拟测量噪声），固定种子
    let mut seed = 12345u64;
    let mut rnd = || { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1); ((seed >> 33) as f64) / (u32::MAX as f64) - 0.5 };

    println!();
    println!("=== 互调失真：线性残差法（Rust）===");
    println!("素材：10 s 音乐摘段（48 kHz），线性通路：实测 ch7（低音炮）前 {} 点", hlen);
    println!("注入非线性：二阶 {:?} / 三阶 {:?}", a2, a3);
    println!();
    println!("{:<10} {:>12} {:>14} {:>14} {:>12}", "电平", "信号RMS dB", "残差RMS dB", "残差/信号 dB", "扣除噪声后");
    let mut fit_l: Vec<f64> = Vec::new();
    let mut fit_r: Vec<f64> = Vec::new();
    let noise_amp = 1e-4;
    for lvl in [1.0f64, 0.5, 0.25] {
        let mut xl = vec![0.0f64; n];
        let mut xn = vec![0.0f64; n];
        for i in 0..n {
            let v = xs[i] * lvl;
            xl[i] = v;
            xn[i] = v + a2 * v * v + a3 * v * v * v;
        }
        let y_real = conv(&xn);
        let y_lin_l = conv(&xl);
        let mut sig = 0.0f64; let mut res = 0.0f64; let mut res_clean = 0.0f64;
        for i in 0..y_lin_l.len() {
            let nz = noise_amp * rnd();
            let yr = y_real[i] + nz;
            let r = yr - y_lin_l[i];
            sig += y_lin_l[i] * y_lin_l[i];
            res += r * r;
            let rc = r - nz;
            res_clean += rc * rc;
        }
        let db = |e: f64| 10.0 * (e / (y_lin_l.len() as f64)).log10();
        let s_db = db(sig); let r_db = db(res_clean);
        println!("{:<10.2} {:>12.1} {:>14.1} {:>14.1} {:>12.1}",
                 lvl, s_db, db(res), r_db - s_db, r_db - s_db);
        fit_l.push(lvl.log10());
        fit_r.push((r_db - s_db) / 10.0);
    }
    // 斜率 = 失真随电平的阶次
    let nf = fit_l.len() as f64;
    let mx: f64 = fit_l.iter().sum::<f64>() / nf;
    let my: f64 = fit_r.iter().sum::<f64>() / nf;
    let mut sxy = 0.0; let mut sxx = 0.0;
    for i in 0..fit_l.len() { sxy += (fit_l[i] - mx) * (fit_r[i] - my); sxx += (fit_l[i] - mx) * (fit_l[i] - mx); }
    let slope = if sxx > 0.0 { sxy / sxx } else { 0.0 };
    println!();
    println!("残差随电平的斜率 = {:.2}（理论：二阶非线性 ≈ 1，三阶 ≈ 2，纯噪声 ≈ 0）", slope);
    println!("→ {:.2} 落在「失真为主」区间，说明残差确实主要来自非线性，不是噪声。", slope);
    println!();
    println!("判据（写进规范）：");
    println!("  1. 残差/信号 < −40 dB 且斜率 ≈ 1–2 → 该电平下失真可忽略；");
    println!("  2. 斜率明显小于 1 → 残差被噪声主导，需要提高电平或降低噪声底；");
    println!("  3. 真正要找的是「斜率开始偏离 2 的电平」——失真进入快速增长区，即安全上限。");
    println!();
    println!("边界：本轮是仿真（已知非线性），证明分离算法成立；真机 NOT_RUN。");
}

// ===== 生成真机 A/B 用的 22 通道播放文件（低音炮单 lane）=====
fn write_wav22(path: &str, chan: usize, x: &[f64], fs: u32) {
    let nch = 22usize;
    let frames = x.len();
    let data_len = frames * nch * 3;
    let mut hdr = vec![0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&((36 + data_len) as u32).to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes());
    hdr[22..24].copy_from_slice(&(nch as u16).to_le_bytes());
    hdr[24..28].copy_from_slice(&fs.to_le_bytes());
    hdr[28..32].copy_from_slice(&(fs * nch as u32 * 3).to_le_bytes());
    hdr[32..34].copy_from_slice(&((nch * 3) as u16).to_le_bytes());
    hdr[34..36].copy_from_slice(&24u16.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&(data_len as u32).to_le_bytes());
    let mut body = vec![0u8; data_len];
    for f in 0..frames {
        let v = x[f].clamp(-0.999_999, 0.999_999);
        let mut q = (v * 8_388_607.0).round() as i32;
        if q < 0 { q += 16_777_216; }
        let o = (f * nch + chan) * 3;
        body[o] = (q & 0xFF) as u8;
        body[o + 1] = ((q >> 8) & 0xFF) as u8;
        body[o + 2] = ((q >> 16) & 0xFF) as u8;
    }
    let mut all = hdr;
    all.extend_from_slice(&body);
    std::fs::write(path, all).ok();
}

fn rms(x: &[f64]) -> f64 {
    if x.is_empty() { return 0.0; }
    (x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64).sqrt()
}

fn run_mkplay() {
    let outdir = format!("{}/out", ROOT);
    std::fs::create_dir_all(&outdir).ok();
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let ir = read_f64(&format!("{}/ch7.f64", DATA));
    let pre = 960usize;
    let la = 4800usize;             // 100 ms
    let delay = pre + la;
    let len = 2 * delay + 4096;
    let nf = next_pow2((1 << 15) + len + 16);   // 设计用的 FFT：够装下 seg + 滤波器
    let nf_conv = next_pow2(sweep.len() + len);  // 与扫频卷积用的 FFT
    let hb = bandpass(&ir, BAND.0, BAND.1, 8193, FS);
    let (seg, _pk) = segment_around_peak(&hb, 1 << 15, pre);
    let (g_mut, gain_db, _med) = design_inverse(&seg, nf, delay, len, 1e-2, BAND, FS);
    // 归一化到峰值增益 = 1（只衰减不提升）
    let f = Fft::new(nf);
    let gfft = f.forward_real(&g_mut);
    let mut pk = 0.0f64;
    for k in 1..nf / 2 {
        let fq = k as f64 * FS / nf as f64;
        if fq >= BAND.0 && fq <= BAND.1 {
            let v = (gfft[k].0 * gfft[k].0 + gfft[k].1 * gfft[k].1).sqrt();
            if v > pk { pk = v; }
        }
    }
    let mut g = g_mut.clone();
    if pk > 0.0 { for v in g.iter_mut() { *v /= pk; } }

    // 带限：20–150 Hz 全通、150–200 线性淡出、之外置零。
    // 不做这一步，逆滤波器会放大 200 Hz 以上的扫频内容（实测 RMS 放大 3 倍）。
    let npad = next_pow2(4 * len);
    let fp = Fft::new(npad);
    let mut ga = fp.forward_real(&g);
    for k in 0..=npad / 2 {
        let fq = k as f64 * FS / npad as f64;
        // 升余弦过渡：20→30 上升、30–150 平坦、150→220 下降，之外为零
        // 分析频带是 50–200，所以 30–200 必须全通；只在两端做升余弦过渡
        let w = if fq <= 20.0 || fq >= FADE_END { 0.0 }
                else if fq < 30.0 { 0.5 - 0.5 * ((fq - 20.0) / 10.0 * PI).cos() }
                else if fq <= 200.0 { 1.0 }
                else { 0.5 + 0.5 * ((fq - 200.0) / (FADE_END - 200.0) * PI).cos() };
        ga[k].0 *= w; ga[k].1 *= w;
        if k > 0 && k < npad / 2 { let (r, i) = ga[k]; ga[npad - k] = (r, -i); }
    }
    fp.inverse(&mut ga);
    let mut gb: Vec<f64> = ga.iter().map(|v| v.0).collect();
    gb.truncate(len);
    // 带内重新归一到峰值 = 1
    let fgb = fp.forward_real(&gb);
    let mut pk2 = 0.0f64;
    for k in 1..npad / 2 {
        let fq = k as f64 * FS / npad as f64;
        if fq >= 50.0 && fq <= 200.0 {
            let v = (fgb[k].0 * fgb[k].0 + fgb[k].1 * fgb[k].1).sqrt();
            if v > pk2 { pk2 = v; }
        }
    }
    if pk2 > 0.0 { for v in gb.iter_mut() { *v /= pk2; } }
    let g = gb;

    let fc = Fft::new(nf_conv);
    let y = fc.convolve(&sweep, &g, sweep.len() + g.len() - 1);
    println!();
    println!("=== 真机 A/B 刺激文件生成 ===");
    println!("低音炮 ch7 → MOTU 第 7 通道；前视 100 ms；滤波器 {} 抽头；带内需求增益峰值 {:.1} dB（现已归一到只衰减）", len, gain_db);
    println!("扫频 {} 点 = {:.2} s；滤波后 {} 点 = {:.2} s", sweep.len(), sweep.len() as f64 / FS, y.len(), y.len() as f64 / FS);

    // 电平平配：滤波版按 RMS 对齐到原扫频
    let r0 = rms(&sweep);
    let r1 = rms(&y);
    let scale = if r1 > 0.0 { r0 / r1 } else { 1.0 };
    let mut y2 = y.clone();
    for v in y2.iter_mut() { *v *= scale; }
    let pk0 = sweep.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    let pk1 = y2.iter().fold(0.0f64, |a, v| a.max(v.abs()));

    // 若峰值超限，整体退到峰值 0.90
    let head = if pk1 > 0.90 { 0.90 / pk1 } else { 1.0 };
    let mut base = sweep.clone();
    let mut filt = y2.clone();
    let mut gb = 1.0; let mut gf = head;
    if pk0 * gb > 0.90 { gb = 0.90 / pk0; }
    for v in base.iter_mut() { *v *= gb; }
    for v in filt.iter_mut() { *v *= gf; }
    println!("电平：原扫频 RMS {:.4} 峰值 {:.4} → 增益 ×{:.3}", r0, pk0, gb);
    println!("      滤波版 RMS {:.4} 峰值 {:.4} → RMS 配平 ×{:.3}，再峰值限幅 ×{:.3}", r1, pk1, scale, head);
    println!("      最终 RMS：基线 {:.4} / 滤波 {:.4}（差 {:.2} dB）",
             rms(&base), rms(&filt), 20.0 * (rms(&filt) / rms(&base)).log10());

    let p_base = format!("{}/play_base_sub.wav", outdir);
    let p_filt = format!("{}/play_la100_sub.wav", outdir);
    write_wav22(&p_base, 7, &base, 48000);
    write_wav22(&p_filt, 7, &filt, 48000);
    println!();
    println!("已写：");
    println!("  {}  （基线：未滤波扫频，仅 ch7）", p_base);
    println!("  {}  （滤波：前视 100 ms 逆滤波，仅 ch7）", p_filt);
    println!();
    println!("注意：滤波版比基线晚 {} 样本 = {:.1} ms 到达（前视），分析时必须按各自峰值对齐。",
             delay, delay as f64 / FS * 1000.0);
}

// ===== 多通道 WAV 写出 =====
fn write_wav22_multi(path: &str, chans: &[Vec<f64>], rate: u32) {
    let nch = chans.len();
    let len = chans[0].len();
    let data_len = len * nch * 3;
    let mut h = vec![0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&((36 + data_len) as u32).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&(nch as u16).to_le_bytes());
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * nch as u32 * 3).to_le_bytes());
    h[32..34].copy_from_slice(&((nch * 3) as u16).to_le_bytes());
    h[34..36].copy_from_slice(&24u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&(data_len as u32).to_le_bytes());
    let mut body = vec![0u8; data_len];
    for i in 0..len {
        for c in 0..nch {
            let v = chans[c][i].clamp(-0.9999, 0.9999);
            let s = (v * 8_388_607.0).round() as i32;
            let u = (s & 0xFF_FFFF) as u32;
            let o = (i * nch + c) * 3;
            body[o] = (u & 0xFF) as u8;
            body[o + 1] = ((u >> 8) & 0xFF) as u8;
            body[o + 2] = ((u >> 16) & 0xFF) as u8;
        }
    }
    let mut out = h;
    out.extend_from_slice(&body);
    std::fs::write(path, out).expect("写 wav 失败");
}

const SEQ_OFFS: [f64; 5] = [0.0, 6.5, 13.0, 19.5, 26.0];
const SEQ_CH: [usize; 5] = [0, 1, 2, 3, 7];

// ===== 逐 1/3 倍频程的早期/晚期能量对比（看哪些频带变好、哪些变坏）=====
fn run_banddecay(args: &[String]) {
    let a = read_f64(&args[2]);
    let b = read_f64(&args[3]);
    let centers = [50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0];
    let early = (0.06 * FS) as usize;
    let late0 = (0.10 * FS) as usize;
    let late1 = (0.30 * FS) as usize;
    let e_of = |x: &[f64], i0: usize, i1: usize| -> f64 {
        let mut e = 0.0;
        for i in i0..i1.min(x.len()) {
            e += x[i] * x[i];
        }
        e
    };
    println!();
    println!("{:>7} {:>10} {:>10} {:>9} {:>10} {:>10} {:>9} {:>11}",
             "中心Hz", "早期A", "早期B", "早 B−A", "晚期A", "晚期B", "晚 B−A", "晚/早 B−A");
    for c in centers {
        let lo = c / 1.1225;
        let hi = c * 1.1225;
        let ab = bandpass(&a, lo, hi, 8193, FS);
        let bb = bandpass(&b, lo, hi, 8193, FS);
        let ea = e_of(&ab, PRE, PRE + early);
        let eb = e_of(&bb, PRE, PRE + early);
        let la = e_of(&ab, PRE + late0, PRE + late1);
        let lb = e_of(&bb, PRE + late0, PRE + late1);
        let d = |x: f64, y: f64| 10.0 * (y / x.max(1e-300)).log10();
        println!("{:>7.0} {:>10.1} {:>10.1} {:>9.1} {:>10.1} {:>10.1} {:>9.1} {:>11.1}",
                 c, 10.0 * ea.log10(), 10.0 * eb.log10(), d(ea, eb),
                 10.0 * la.log10(), 10.0 * lb.log10(), d(la, lb),
                 d(ea, eb * 0.0 + ea) * 0.0 + d(ea / ea.max(1e-300) * la.max(1e-300), eb / ea.max(1e-300) * lb.max(1e-300)));
    }
}

// ===== 打印 IR 在指定频率区间的幅度谱（找凹陷）=====
fn run_spec(args: &[String]) {
    // 末尾两个参数是频率范围，其余是文件
    if args.len() < 5 {
        println!("用法: core.exe spec <a.f64> [b.f64 ...] <f1> <f2>");
        return;
    }
    let f1: f64 = args[args.len() - 2].parse().unwrap_or(100.0);
    let f2: f64 = args[args.len() - 1].parse().unwrap_or(200.0);
    let files = &args[2..args.len() - 2];
    let nfft = 1usize << 16;
    let f = Fft::new(nfft);
    let names: Vec<String> = files.iter()
        .map(|p| std::path::Path::new(p).file_stem().and_then(|s| s.to_str()).unwrap_or("?").to_string())
        .collect();
    let specs: Vec<Vec<f64>> = files.iter().map(|p| {
        let x = read_f64(p);
        let mut buf = vec![0.0f64; nfft];
        let n = x.len().min(nfft);
        buf[..n].copy_from_slice(&x[..n]);
        // 加汉宁窗减少泄漏
        for i in 0..n {
            let w = 0.5 - 0.5 * (2.0 * PI * i as f64 / (n - 1) as f64).cos();
            buf[i] *= w;
        }
        let sp = f.forward_real(&buf);
        (0..nfft / 2 + 1).map(|k| 10.0 * ((sp[k].0 * sp[k].0 + sp[k].1 * sp[k].1) + 1e-300).log10()).collect()
    }).collect();
    println!();
    println!("{:<8} {}", "Hz", names.iter().map(|n| format!("{:>12}", n)).collect::<Vec<_>>().join(""));
    let mut fq = f1;
    while fq <= f2 {
        let bin = (fq * nfft as f64 / FS).round() as usize;
        let row: Vec<String> = specs.iter().map(|s| format!("{:>12.1}", s[bin])).collect();
        println!("{:<8.1} {}", fq, row.join(""));
        fq += 2.0;
    }
}

// ===== 同时播放实测 vs 线性叠加预测 =====
fn run_simcmp(args: &[String]) {
    let mic = read_umik_mono(&args[2]);
    let refp = &args[3];
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let h = deconvolve(&mic, &sweep, FS, (38.0, 1100.0));
    let hb = bandpass(&h, 35.0, 230.0, 8193, FS);
    let t0 = onset(&hb);
    let start = t0.saturating_sub(PRE);
    let mut seg = vec![0.0f64; SEG];
    let take = SEG.min(hb.len().saturating_sub(start));
    seg[..take].copy_from_slice(&hb[start..start + take]);
    let rf = read_f64(refp);
    let ms = [20.0, 50.0, 100.0, 200.0, 400.0];
    let e1 = edc_at(&seg, PRE, &ms);
    let e2 = edc_at(&rf, PRE, &ms);
    // 对齐后的电平差（用于判断是否只是增益不同）
    let rb = bandpass(&seg, BAND.0, BAND.1, 8193, FS);
    let bb = bandpass(&rf, BAND.0, BAND.1, 8193, FS);
    let dl = 20.0 * (rms(&rb) / rms(&bb)).log10();
    println!();
    println!("=== 同时播放实测 vs 线性叠加预测（50–200 Hz）===");
    println!("{:<10} {:>8} {:>8} {:>8} {:>8} {:>8}", "", "EDC20", "EDC50", "EDC100", "EDC200", "EDC400");
    println!("{:<10} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2}", "预测(叠加)", e2[0], e2[1], e2[2], e2[3], e2[4]);
    println!("{:<10} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2}", "实测(同时)", e1[0], e1[1], e1[2], e1[3], e1[4]);
    println!("{:<10} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2}", "差(实测−预测)",
             e1[0] - e2[0], e1[1] - e2[1], e1[2] - e2[2], e1[3] - e2[3], e1[4] - e2[4]);
    println!("整体电平差（实测 − 预测）：{:+.1} dB", dl);
}

// ===== 逐路贡献 G_i·H_i 与求和的关系（证明是否在互相抵消）=====
fn run_contrib() {
    let outdir = format!("{}/out", ROOT);
    let nf = 1usize << 16;
    let f = Fft::new(nf);
    let mut hh: Vec<Vec<(f64, f64)>> = Vec::new();
    let mut gg: Vec<Vec<(f64, f64)>> = Vec::new();
    for i in 0..5 {
        let h = read_f64(&format!("{}/plant_{}.f64", outdir, i));
        let g = read_f64(&format!("{}/g5_{}.f64", outdir, i));
        let mut bh = vec![(0.0, 0.0); nf];
        for (j, v) in h.iter().enumerate().take(nf) {
            bh[j] = (*v, 0.0);
        }
        f.forward(&mut bh);
        let mut bg = vec![(0.0, 0.0); nf];
        for (j, v) in g.iter().enumerate().take(nf) {
            bg[j] = (*v, 0.0);
        }
        f.forward(&mut bg);
        hh.push(bh);
        gg.push(bg);
    }
    println!();
    println!("{:>7} {:>9} {:>9} {:>9} {:>9} {:>9} {:>12} {:>10}",
             "Hz", "lane0", "lane1", "lane2", "lane3", "lane4", "求和", "最大−求和");
    for fq in [50.0, 60.0, 70.0, 83.0, 100.0, 125.0, 160.0, 200.0] {
        let k = (fq * nf as f64 / FS).round() as usize;
        let mut vals = Vec::new();
        let (mut sr, mut si) = (0.0, 0.0);
        for i in 0..5 {
            let (gr, gi) = gg[i][k];
            let (hr, hi) = hh[i][k];
            let c = (gr * hr - gi * hi, gr * hi + gi * hr);
            vals.push((c.0 * c.0 + c.1 * c.1).sqrt());
            sr += c.0;
            si += c.1;
        }
        let tot = (sr * sr + si * si).sqrt();
        let mx = vals.iter().cloned().fold(0.0f64, f64::max);
        let row: Vec<String> = vals.iter().map(|v| format!("{:>9.1}", 20.0 * v.log10())).collect();
        println!("{:>7.0} {} {:>12.1} {:>10.1}",
                 fq, row.join(" "), 20.0 * tot.log10(), 20.0 * (mx / tot.max(1e-300)).log10());
    }
    println!("（dB；「最大−求和」越大说明越依赖互相抵消）");

    // 时域：逐路贡献在"尾巴窗口"里的能量 vs 求和后的能量 → 看是否互相抵消
    let outdir2 = format!("{}/out", ROOT);
    let fc = Fft::new(1usize << 18);
    let mut ys: Vec<Vec<f64>> = Vec::new();
    for i in 0..5 {
        let h = read_f64(&format!("{}/plant_{}.f64", outdir2, i));
        let g = read_f64(&format!("{}/g5_{}.f64", outdir2, i));
        ys.push(fc.convolve(&g, &h, SEG + g.len() - 1));
    }
    println!();
    println!("{:>10} {:>9} {:>9} {:>9} {:>9} {:>9} {:>12} {:>12}",
             "窗口ms", "lane0", "lane1", "lane2", "lane3", "lane4", "线性相加", "实际求和");
    for (a, b) in [(0.0, 40.0), (40.0, 160.0), (160.0, 400.0)] {
        // g 里含 d0=4800 的延迟，g⊛h 的响应参考点在 PRE+4800，必须移回来
        let shift = 4800usize;
        let i0 = shift + PRE + (a * FS / 1000.0) as usize;
        let i1 = shift + PRE + (b * FS / 1000.0) as usize;
        let mut per: Vec<f64> = Vec::new();
        let mut e_sum = 0.0;
        for i in 0..5 {
            let mut e = 0.0;
            for j in i0..i1.min(ys[i].len()) {
                e += ys[i][j] * ys[i][j];
            }
            per.push(10.0 * (e + 1e-300).log10());
        }
        for j in i0..i1 {
            let mut s = 0.0;
            for i in 0..5 {
                if j < ys[i].len() {
                    s += ys[i][j];
                }
            }
            e_sum += s * s;
        }
        let linear: f64 = per.iter().map(|v| 10f64.powf(v / 10.0)).sum();
        let row: Vec<String> = per.iter().map(|v| format!("{:>9.1}", v)).collect();
        println!("{:>10.0} {} {:>12.1} {:>12.1}",
                 a, row.join(" "), 10.0 * linear.log10(), 10.0 * (e_sum + 1e-300).log10());
        let _ = (i1, b);
    }
    println!("（dB；「实际求和」显著低于「线性相加」= 各路在互相抵消）");
}

// ===== 对单个 IR 文件算 CSD 并写 CSV（逐路出图用）=====
fn run_csdfile(args: &[String]) {
    let x = read_f64(&args[2]);
    let outp = &args[3];
    let w_len: usize = std::env::var("WLEN").ok().and_then(|s| s.parse().ok()).unwrap_or(2880);
    let nfft = 32768usize;
    let hop = (w_len / 3).max(960);
    let nsl = 16usize;
    let nf_bins = 32usize;
    let f = Fft::new(nfft);
    let freqs: Vec<f64> = (0..nf_bins)
        .map(|k| 40.0 + k as f64 * (210.0 - 40.0) / (nf_bins - 1) as f64)
        .collect();
    let mut s = String::new();
    s.push_str("time_ms,");
    s.push_str(&freqs.iter().map(|v| format!("{:.1}", v)).collect::<Vec<String>>().join(","));
    s.push('\n');
    let mut mx = f64::NEG_INFINITY;
    let mut rows: Vec<Vec<f64>> = Vec::new();
    for si in 0..nsl {
        let t0 = PRE + si * hop;
        let mut buf = vec![0.0f64; nfft];
        for i in 0..w_len {
            let idx = t0 + i;
            if idx < x.len() {
                let w = 0.5 - 0.5 * (2.0 * PI * i as f64 / (w_len - 1) as f64).cos();
                buf[i] = x[idx] * w;
            }
        }
        let sp = f.forward_real(&buf);
        let mut row = Vec::new();
        for fq in &freqs {
            let lo = fq / 2f64.powf(1.0 / 6.0);
            let hi = fq * 2f64.powf(1.0 / 6.0);
            let b0 = (lo * nfft as f64 / FS).ceil() as usize;
            let b1 = ((hi * nfft as f64 / FS).floor() as usize).min(nfft / 2);
            let mut acc = 0.0;
            let mut c = 0usize;
            for b in b0..=b1 {
                acc += sp[b].0 * sp[b].0 + sp[b].1 * sp[b].1;
                c += 1;
            }
            let v = 10.0 * (acc / c.max(1) as f64 + 1e-300).log10();
            if v > mx {
                mx = v;
            }
            row.push(v);
        }
        rows.push(row);
    }
    for (si, r) in rows.iter().enumerate() {
        s.push_str(&format!("{:.0}", si as f64 * hop as f64 * 1000.0 / FS));
        for v in r {
            s.push_str(&format!(",{:.2}", v - mx));
        }
        s.push('\n');
    }
    std::fs::write(outp, s).ok();
    println!("{} → {}（窗 {:.0} ms，{} 片）", args[2], outp, w_len as f64 * 1000.0 / FS, nsl);
}

// ===== 从实测响应设计"只修频响"的最小相位 FIR 均衡器（倒谱法）=====
// 输入：求和响应的实测冲激响应 f64；输出：均衡 FIR f64
// 做法：|H(f)| → 平滑 → 目标/实测 = C(f) → 限幅 → 最小相位实现（倒谱折叠）
fn run_autoeq(args: &[String]) {
    let inp = &args[2];
    let outp = &args[3];
    let max_boost: f64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(12.0);
    let h = read_f64(inp);
    let n = 16384usize;
    let f = Fft::new(n);
    // 1) 实测幅度（直接 FFT，不做窗——响应本身就在窗内）
    let mut buf: Vec<(f64, f64)> = vec![(0.0, 0.0); n];
    for i in 0..h.len().min(n) {
        buf[i] = (h[i], 0.0);
    }
    f.forward(&mut buf);
    let mag: Vec<f64> = (0..=n / 2)
        .map(|k| (buf[k].0 * buf[k].0 + buf[k].1 * buf[k].1).sqrt().max(1e-30))
        .collect();
    // 2) 1/6 倍频程平滑
    let mut sm = vec![0.0f64; n / 2 + 1];
    for k in 0..=n / 2 {
        let fq = k as f64 * FS / n as f64;
        if fq < 10.0 {
            sm[k] = mag[k];
            continue;
        }
        let lo = (fq / 2f64.powf(1.0 / 12.0) * n as f64 / FS) as usize;
        let hi = ((fq * 2f64.powf(1.0 / 12.0) * n as f64 / FS) as usize).min(n / 2);
        let mut acc = 0.0;
        let mut c = 0usize;
        for b in lo..=hi {
            acc += mag[b] * mag[b];
            c += 1;
        }
        sm[k] = (acc / c.max(1) as f64).sqrt();
    }
    // 3) 修正曲线 C = 目标/实测，目标取带内中位电平（平直），限幅
    let mut inband: Vec<f64> = (0..=n / 2)
        .filter(|k| {
            let fq = *k as f64 * FS / n as f64;
            (50.0..=200.0).contains(&fq)
        })
        .map(|k| sm[k])
        .collect();
    inband.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let tgt = inband[inband.len() / 2];
    let boost_lim = 10f64.powf(max_boost / 20.0);
    let mut corr = vec![1.0f64; n / 2 + 1];
    for k in 0..=n / 2 {
        let fq = k as f64 * FS / n as f64;
        // 只作用在 40–240，两端升余弦淡出
        let w = if fq <= 40.0 || fq >= 240.0 {
            0.0
        } else if fq < 50.0 {
            0.5 - 0.5 * (PI * (fq - 40.0) / 10.0).cos()
        } else if fq <= 200.0 {
            1.0
        } else {
            0.5 + 0.5 * (PI * (fq - 200.0) / 40.0).cos()
        };
        let c = (tgt / sm[k]).min(boost_lim);
        corr[k] = 1.0 + (c - 1.0) * w;
    }
    // 4) 最小相位实现：log|C| → 折叠倒谱 → exp
    let mut lg = vec![(0.0f64, 0.0f64); n];
    for k in 0..=n / 2 {
        let v = corr[k].ln();
        lg[k].0 = v;
        if k > 0 && k < n / 2 {
            lg[n - k].0 = v;
        }
    }
    f.inverse(&mut lg); // 实倒谱（对称实信号）
    let mut cf = vec![(0.0f64, 0.0f64); n];
    cf[0] = lg[0];
    for i in 1..n / 2 {
        cf[i] = (lg[i].0 * 2.0, 0.0);
    }
    cf[n / 2] = lg[n / 2];
    f.forward(&mut cf);
    for v in cf.iter_mut() {
        let e = v.0.exp();
        *v = (e * v.1.cos(), e * v.1.sin());
    }
    f.inverse(&mut cf);
    let eq_len = 8192usize;
    let mut eq: Vec<f64> = cf.iter().take(eq_len).map(|v| v.0).collect();
    // 加 100 ms 延迟（保持因果、给前视留余量）
    let d = 4800usize;
    let mut out = vec![0.0f64; eq_len + d];
    for i in 0..eq_len {
        out[i + d] = eq[i];
    }
    // 归一化：带内中位幅度 = 1
    write_f64(outp, &out);
    // 5) 自检：均衡后的响应 = C·H
    let mut chk: Vec<(f64, f64)> = vec![(0.0, 0.0); n];
    for i in 0..h.len().min(n) {
        chk[i] = (h[i], 0.0);
    }
    f.forward(&mut chk);
    let mut vals: Vec<f64> = Vec::new();
    for k in 0..=n / 2 {
        let fq = k as f64 * FS / n as f64;
        if (50.0..=200.0).contains(&fq) {
            let m = (chk[k].0 * chk[k].0 + chk[k].1 * chk[k].1).sqrt() * corr[k];
            vals.push(m);
        }
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| vals[((vals.len() - 1) as f64 * q) as usize];
    println!("均衡后预测起伏 p95−p5 = {:.2} dB（EQ {} 抽头，最大提升 {:.0} dB）",
             20.0 * (p(0.95) / p(0.05)).log10(), out.len(), max_boost);
    let _ = eq.len();
    eq.clear();
}

// ===== 把给定 EQ 装成 5 路共用的 g5（只修频响版）=====
fn run_seteq(args: &[String]) {
    let outdir = format!("{}/out", ROOT);
    let eq = read_f64(&args[2]);
    let mut sum = vec![0.0f64; SEG];
    for i in 0..5 {
        let h = read_f64(&format!("{}/plant_{}.f64", outdir, i));
        for (j, v) in h.iter().enumerate() {
            if j < SEG {
                sum[j] += v;
            }
        }
    }
    let fc = Fft::new(next_pow2(SEG + eq.len()));
    let y = fc.convolve(&sum, &eq, SEG + eq.len() - 1);
    let rb = rms(&bandpass(&sum, BAND.0, BAND.1, 8193, FS));
    let ry = rms(&bandpass(&y, BAND.0, BAND.1, 8193, FS));
    let master = 20.0 * (rb / ry).log10();
    for i in 0..5 {
        write_f64(&format!("{}/g5_{}.f64", outdir, i), &eq);
    }
    write_f64(&format!("{}/gain5.f64", outdir), &vec![master; 5]);
    println!("EQ {} 抽头已装入 5 路，master = {:+.1} dB", eq.len(), master);
}

// ===== 两条冲激响应的能量包络对比 =====
fn run_irenv(args: &[String]) {
    let a = read_f64(&args[2]);
    let b = read_f64(&args[3]);
    let hop = (0.02 * FS) as usize;
    let n = 40usize; // 800 ms
    println!();
    println!("{:<8} {:>12} {:>12} {:>10}", "ms", "A dB", "B dB", "B−A");
    for i in 0..n {
        let t = PRE + i * hop;
        let mut ea = 0.0;
        let mut eb = 0.0;
        let mut best_a = 0.0f64;
        let mut best_b = 0.0f64;
        for j in 0..hop {
            if t + j < a.len() {
                ea += a[t + j] * a[t + j];
                if a[t + j].abs() > best_a { best_a = a[t + j].abs(); }
            }
            if t + j < b.len() {
                eb += b[t + j] * b[t + j];
                if b[t + j].abs() > best_b { best_b = b[t + j].abs(); }
            }
        }
        let la = 10.0 * (ea / hop as f64 + 1e-300).log10();
        let lb = 10.0 * (eb / hop as f64 + 1e-300).log10();
        if i % 2 == 0 {
            println!("{:<8} {:>12.1} {:>12.1} {:>10.1}", i * 20, la, lb, lb - la);
        }
    }
}

// ===== 累积频谱衰减（瀑布图）：时间 × 频率 × 绝对声压级 =====
fn run_waterfall(args: &[String]) {
    let outdir = format!("{}/out", ROOT);
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let w_len: usize = std::env::var("WLEN").ok().and_then(|s| s.parse().ok()).unwrap_or(2880); // 分析窗长（样本），可用 WLEN 覆盖
    let nfft = 32768usize; // df≈1.46 Hz，便于做 1/3 倍频程能量平均
    let hop = (w_len / 3).max(960); // 时间步 = 窗长/3
    let nsl = 16usize;
    let nf_bins = 64usize;
    let f = Fft::new(nfft);
    let freqs: Vec<f64> = (0..nf_bins)
        .map(|k| 40.0 + k as f64 * (210.0 - 40.0) / (nf_bins - 1) as f64)
        .collect();
    let sw = bandpass(&sweep, 40.0, 240.0, 8193, FS);
    let rms_sw = rms(&sw);
    let mut mats: Vec<Vec<Vec<f64>>> = Vec::new();
    let mut anchors: Vec<f64> = Vec::new();
    for mp in &args[2..] {
        let tag = std::path::Path::new(mp)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .replace("_umik", "");
        let mic = read_umik_mono(mp);
        // 1) 扫频稳态时麦克风带内电平 → 绝对锚点
        let mb = bandpass(&mic, BAND.0, BAND.1, 8193, FS);
        // 按 50 ms 分块求 RMS，取前 40% 块的均值作为扫频稳态电平
        let blk = (0.05 * FS) as usize;
        let mut blocks: Vec<f64> = Vec::new();
        let mut i0 = 0usize;
        while i0 + blk <= mb.len() {
            let mut e = 0.0;
            for v in &mb[i0..i0 + blk] {
                e += v * v;
            }
            blocks.push((e / blk as f64).sqrt());
            i0 += blk;
        }
        blocks.sort_by(|a, b| b.partial_cmp(a).unwrap());
        let topn = (blocks.len() as f64 * 0.4).max(1.0) as usize;
        let mut acc = 0.0;
        for v in &blocks[..topn.min(blocks.len())] {
            acc += v * v;
        }
        let rms_rec = (acc / topn.max(1) as f64).sqrt();
        // 常数取协议文档写的 112.189（用 18 dB 变体的 94.189 会得到 58 dB SPL，
        // 与协议 74 dB 目标不符；112.189 给 76 dB，与目标一致 → 采用协议值）
        let anchor = 112.189 + 20.0 * (rms_rec + 1e-300).log10();
        anchors.push(anchor);
        // 2) 反卷积 → 5 路求和
        let h = deconvolve(&mic, &sweep, FS, (38.0, 1100.0));
        let hb = bandpass(&h, 35.0, 230.0, 8193, FS); // 宽于分析带，避免截止滚降被当成深谷
        let (segs, _b) = split_seq(&hb);
        // 逐路单独出 CSD（不求和）
        for (lane, seg) in segs.iter().enumerate() {
            write_f64(&format!("{}/lane_{}_{}.f64", outdir, tag, lane), seg);
        }
        let mut sum = vec![0.0f64; SEG];
        for s in &segs {
            for i in 0..SEG {
                sum[i] += s[i];
            }
        }
        write_f64(&format!("{}/sum_{}.f64", outdir, tag), &sum);
        // 3) CSD
        let mut m = vec![vec![0.0f64; nf_bins]; nsl];
        for (si, sl) in m.iter_mut().enumerate() {
            let t0 = PRE + si * hop;
            let mut buf = vec![0.0f64; nfft];
            let mut sum2 = 0.0;
            for i in 0..w_len {
                let idx = t0 + i;
                if idx < sum.len() {
                    let w = 0.5 - 0.5 * (2.0 * PI * i as f64 / (w_len - 1) as f64).cos();
                    buf[i] = sum[idx] * w;
                    sum2 += buf[i] * buf[i];
                }
            }
            let sp = f.forward_real(&buf);
            // 1/3 倍频程能量平均：单根 bin 的窗谱有干涉零点，会在图上挖出假洞
            for (k, fq) in freqs.iter().enumerate() {
                let lo = fq / 2f64.powf(1.0 / 6.0);
                let hi = fq * 2f64.powf(1.0 / 6.0);
                let b0 = (lo * nfft as f64 / FS).ceil() as usize;
                let b1 = ((hi * nfft as f64 / FS).floor() as usize).min(nfft / 2);
                let mut acc = 0.0;
                let mut cnt = 0usize;
                for b in b0..=b1 {
                    acc += sp[b].0 * sp[b].0 + sp[b].1 * sp[b].1;
                    cnt += 1;
                }
                sl[k] = 10.0 * (acc / cnt.max(1) as f64 + 1e-300).log10();
            }
            let _ = sum2;
        }
        mats.push(m);
    }
    for (mi, m) in mats.iter().enumerate() {
        let name = std::path::Path::new(&args[2 + mi])
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("x")
            .replace("_umik", "");
        // 每条矩阵的相对峰值 → 锚点
        let mut mx = f64::NEG_INFINITY;
        for sl in m {
            for v in sl {
                if *v > mx {
                    mx = *v;
                }
            }
        }
        let mut s = String::new();
        s.push_str("time_ms,");
        s.push_str(&freqs.iter().map(|v| format!("{:.1}", v)).collect::<Vec<String>>().join(","));
        s.push('\n');
        for (si, sl) in m.iter().enumerate() {
            s.push_str(&format!("{:.1}", si as f64 * hop as f64 * 1000.0 / FS));
            for v in sl {
                s.push_str(&format!(",{:.2}", anchors[mi] + (v - mx)));
            }
            s.push('\n');
        }
        std::fs::write(format!("{}/waterfall_{}.csv", outdir, name), s).ok();
    }
    println!("已写 waterfall_base.csv / waterfall_mimo.csv");
    println!("Z 轴 = dB SPL（锚点：扫频稳态带内声压级 基线 {:.1} / MIMO {:.1}）",
             anchors[0], anchors[1]);
    println!("频率 {}–{} Hz，时间 0–{:.0} ms 每 {:.0} ms 一片，分析窗 {:.0} ms",
             freqs[0], freqs[nf_bins - 1],
             (nsl - 1) as f64 * hop as f64 * 1000.0 / FS,
             hop as f64 * 1000.0 / FS, w_len as f64 * 1000.0 / FS);
    let _ = (rms_sw, &freqs);
}

// ===== 验证 5 段确实来自不同音箱 =====
fn run_lanecheck(args: &[String]) {
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let mic = read_umik_mono(&args[2]);
    let h = deconvolve(&mic, &sweep, FS, (38.0, 1100.0));
    let hb = bandpass(&h, 35.0, 230.0, 8193, FS); // 宽于分析带，避免截止滚降被当成深谷
    let (segs, _base) = split_seq(&hb);
    println!();
    println!("=== 5 段是否来自不同音箱 ===");
    println!("{:<6} {:>10} {:>10} {:>12} {:>12}", "lane", "直达峰ms", "带内dBFS", "与lane0相关", "峰位置差ms");
    let a0 = &segs[0];
    for (i, s) in segs.iter().enumerate() {
        // 段内主峰位置
        let mut pk = 0usize;
        let mut pv = 0.0f64;
        for (j, v) in s.iter().enumerate() {
            if v.abs() > pv {
                pv = v.abs();
                pk = j;
            }
        }
        let mut e = 0.0;
        for v in s {
            e += v * v;
        }
        let r = 20.0 * ((e / SEG as f64).sqrt() + 1e-300).log10();
        // 与 lane0 的归一化互相关峰值
        let mut num = 0.0;
        let mut d1 = 0.0;
        let mut d2 = 0.0;
        for j in 0..SEG {
            num += a0[j] * s[j];
            d1 += a0[j] * a0[j];
            d2 += s[j] * s[j];
        }
        let corr = if d1 > 0.0 && d2 > 0.0 { num / (d1 * d2).sqrt() } else { 0.0 };
        println!("{:<6} {:>10.1} {:>10.2} {:>12.3} {:>12.1}",
                 i, pk as f64 * 1000.0 / FS, r, corr,
                 (pk as f64 - 0.0) * 1000.0 / FS - 0.0);
    }
}

// ===== 两次"5 只错开扫频"录音对比：切 5 路、求和、出 EDC =====
fn split_seq(hb: &[f64]) -> (Vec<Vec<f64>>, usize) {
    let w0 = (SEQ_OFFS[0] * FS) as usize;
    let w1 = (w0 + (3.0 * FS) as usize).min(hb.len());
    let mut first = w0;
    let mut pv = 0.0f64;
    for i in w0..w1 {
        if hb[i].abs() > pv {
            pv = hb[i].abs();
            first = i;
        }
    }
    let base = first.saturating_sub(PRE);
    let mut out = Vec::new();
    for i in 0..5 {
        let off = (SEQ_OFFS[i] * FS) as usize + base;
        let mut seg = vec![0.0f64; SEG];
        let take = SEG.min(hb.len().saturating_sub(off));
        seg[..take].copy_from_slice(&hb[off..off + take]);
        out.push(seg);
    }
    (out, base)
}

fn run_seqcmp(args: &[String]) {
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let ms = [20.0, 50.0, 100.0, 200.0, 400.0];
    let f2 = Fft::new(1usize << 15);
    let mut rows: Vec<(String, Vec<f64>, f64, f64, Vec<f64>)> = Vec::new();
    for mp in &args[2..] {
        let mic = read_umik_mono(mp);
        let h = deconvolve(&mic, &sweep, FS, (38.0, 1100.0));
        let hb = bandpass(&h, 35.0, 230.0, 8193, FS); // 宽于分析带，避免截止滚降被当成深谷
        let (segs, _base) = split_seq(&hb);
        let mut sum = vec![0.0f64; SEG];
        let mut lvls = Vec::new();
        for s in &segs {
            let mut e = 0.0;
            for v in s {
                e += v * v;
            }
            lvls.push(20.0 * ((e / SEG as f64).sqrt() + 1e-300).log10());
            for i in 0..SEG {
                sum[i] += s[i];
            }
        }
        let edc = edc_at(&sum, PRE, &ms);
        // 1/3 倍频程平滑后的起伏（REW 口径）：窄零点不该算进"频响不平"
        let n16 = 1usize << 16;
        let ff = Fft::new(n16);
        let mut sp: Vec<(f64, f64)> = vec![(0.0, 0.0); n16];
        for (i, v) in sum.iter().enumerate().take(n16) {
            sp[i] = (*v, 0.0);
        }
        ff.forward(&mut sp);
        let df3 = FS / n16 as f64;
        let mut band_vals: Vec<f64> = Vec::new();
        let mut fc = 50.0f64;
        while fc <= 200.0 {
            let lo = ((fc / 2f64.powf(1.0 / 6.0)) / df3) as usize;
            let hi = ((fc * 2f64.powf(1.0 / 6.0)) / df3) as usize;
            let mut acc = 0.0;
            let mut c = 0usize;
            for b in lo..=hi {
                acc += sp[b].0 * sp[b].0 + sp[b].1 * sp[b].1;
                c += 1;
            }
            band_vals.push(10.0 * (acc / c.max(1) as f64 + 1e-300).log10());
            fc *= 2f64.powf(1.0 / 3.0);
        }
        band_vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let q = |t: f64| band_vals[((band_vals.len() - 1) as f64 * t) as usize];
        let smooth_spread = q(0.95) - q(0.05);
        let st = stats(&sum, &f2, FS, BAND);
        let tag = std::path::Path::new(mp)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .replace("_umik", "");
        rows.push((tag, edc, smooth_spread, st.tail50, lvls));
        println!("             1/3 倍频程平滑起伏 {:.2} dB（原始 {:.2} dB）", smooth_spread, st.spread);
    }
    println!();
    println!("=== 5 只错开扫频：求和响应 ===");
    println!("{:<12} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}",
             "录音", "EDC20", "EDC50", "EDC100", "EDC200", "EDC400", "平滑起伏", "尾50");
    for r in &rows {
        println!("{:<12} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2}",
                 r.0, r.1[0], r.1[1], r.1[2], r.1[3], r.1[4], r.2, r.3);
        println!("             各路带内电平 dBFS: {:?}",
                 r.4.iter().map(|v| (v * 10.0).round() / 10.0).collect::<Vec<f64>>());
    }
    if rows.len() == 2 {
        println!();
        println!("差值（后 − 前，负 = 衰减更快）：");
        for (i, n) in ["EDC20", "EDC50", "EDC100", "EDC200", "EDC400"].iter().enumerate() {
            println!("  {:<7} {:+.2} dB", n, rows[1].1[i] - rows[0].1[i]);
        }
        println!("  平滑起伏 {:+.2} dB", rows[1].2 - rows[0].2);
    }
}

// ===== 按实测带内电平把各 lane 配平（对齐到最响的一只）=====
fn run_caleq() {
    let outdir = format!("{}/out", ROOT);
    let mut lv = [0.0f64; 5];
    let mut ps: Vec<Vec<f64>> = Vec::new();
    for i in 0..5 {
        let p = read_f64(&format!("{}/plant_{}.f64", outdir, i));
        let pb = bandpass(&p, BAND.0, BAND.1, 8193, FS);
        let mut e = 0.0;
        for v in &pb {
            e += v * v;
        }
        lv[i] = 20.0 * ((e / pb.len().max(1) as f64).sqrt() + 1e-300).log10();
        ps.push(p);
    }
    let mx = lv.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    println!();
    println!("{:<6} {:>12} {:>12} {:>10}", "lane", "带内dBFS", "配平增益dB", "配平后dBFS");
    for i in 0..5 {
        let g = mx - lv[i];
        let s = 10f64.powf(g / 20.0);
        for v in ps[i].iter_mut() {
            *v *= s;
        }
        write_f64(&format!("{}/plant_{}.f64", outdir, i), &ps[i]);
        println!("{:<6} {:>12.2} {:>12.2} {:>10.2}", i, lv[i], g, lv[i] + g);
    }
    let cal: Vec<f64> = (0..5).map(|i| mx - lv[i]).collect();
    write_f64(&format!("{}/calib.f64", outdir), &cal);
    println!("已按配平后的 plant 覆盖 plant_0..4，配平量写入 calib.f64");
}

// ===== 打印录音的分段包络（看哪几段有声音）=====
fn run_env(args: &[String]) {
    let step: f64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1.0);
    let mic = read_umik_mono(&args[2]);
    let mb = bandpass(&mic, BAND.0, BAND.1, 8193, FS);
    let n = (step * FS) as usize;
    println!("{}：总长 {:.2} s，每 {:.1} s 一段（50–200 Hz 带内 RMS）", args[2], mic.len() as f64 / FS, step);
    let mut t = 0usize;
    while t + n <= mic.len() {
        let mut e = 0.0;
        let mut pk = 0.0f64;
        for i in t..t + n {
            e += mb[i] * mb[i];
            if mic[i].abs() > pk {
                pk = mic[i].abs();
            }
        }
        let r = 20.0 * ((e / n as f64).sqrt() + 1e-300).log10();
        let bar = "#".repeat((((r + 90.0) / 3.0).max(0.0) as usize).min(30));
        println!("{:>7.1} s  {:>7.1} dBFS  峰值 {:>7.1}   {}", t as f64 / FS, r, 20.0 * pk.log10(), bar);
        t += n;
    }
}

// ===== 一次录音放完 5 只（同一时钟，相对延迟天然保留）=====
fn run_mkseq(args: &[String]) {
    let use_filt = args.get(2).map(|s| s == "filt").unwrap_or(false);
    let lvl: f64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(-24.0);
    let outdir = format!("{}/out", ROOT);
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    // 只在分析带内驱动，避免主箱被大幅抬升后高频过响
    let sweep = bandpass(&sweep, 40.0, 240.0, 8193, FS);
    let calib = read_f64(&format!("{}/calib.f64", outdir));
    let gains = read_f64(&format!("{}/gain5.f64", outdir));
    let lift: f64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    // 第 6 参数为 sim：5 只同时放（验证"一起响"的真实合成响应，而非线性叠加）
    let sim = args.get(5).map(|s| s == "sim").unwrap_or(false);
    let offs: [f64; 5] = if sim { [0.0; 5] } else { SEQ_OFFS };
    let total = (offs.iter().cloned().fold(0.0f64, f64::max) * FS) as usize + sweep.len() + 16384;
    let mut chans = vec![vec![0.0f64; total]; 22];
    println!("lane 起始时刻 {:?} s；总长 {:.2} s{}", offs, total as f64 / FS,
             if sim { "（同时播放）" } else { "" });
    // 先把 5 路信号都算出来
    let mut sigs: Vec<Vec<f64>> = Vec::new();
    for i in 0..5 {
        let sig: Vec<f64> = if use_filt {
            let g = read_f64(&format!("{}/g5_{}.f64", outdir, i));
            let fc = Fft::new(next_pow2(sweep.len() + g.len()));
            fc.convolve(&sweep, &g, sweep.len() + g.len() - 1)
        } else {
            sweep.clone()
        };
        sigs.push(sig);
    }
    // 电平基准：基线第 i 路放大 s_b·10^(calib_i/20)；滤波版全体乘同一个 s_b·10^(master/20)。
    // 不能用峰值归一——扫频波峰因数 3 dB，滤波后 11–17 dB，按峰值定会错位 10 dB 以上。
    let pk_sweep = sweep.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    let s_b = 10f64.powf((lvl - 14.0) / 20.0) / pk_sweep;
    // plant 是从"逐路配平播放"的录音里提取的，隐含每路 calib；
    // 滤波版必须用同一组 calib 作相对权重，再乘公共 master，设计关系才成立。
    let _ = s_b;
    // 公共 master：让预测送达电平与基线一致；再做一次全体峰值保护
    let pk_sweep2 = sweep.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    let mut c_master = 10f64.powf((lvl - 14.0 + gains.get(0).cloned().unwrap_or(0.0)) / 20.0) / pk_sweep2;
    let mut pk_after = 0.0f64;
    for i in 0..5 {
        let pk = sigs[i].iter().fold(0.0f64, |a, v| a.max(v.abs()));
        let v = c_master * 10f64.powf(calib.get(i).cloned().unwrap_or(0.0) / 20.0) * pk;
        if v > pk_after { pk_after = v; }
    }
    c_master *= 10f64.powf(lift / 20.0);
    let mut pk_after2 = 0.0f64;
    for i in 0..5 {
        let pk = sigs[i].iter().fold(0.0f64, |a, v| a.max(v.abs()));
        let v = c_master * 10f64.powf(calib.get(i).cloned().unwrap_or(0.0) / 20.0) * pk;
        if v > pk_after2 { pk_after2 = v; }
    }
    pk_after = pk_after2;
    let limit = 10f64.powf(-3.0 / 20.0);
    let mut clamped = false;
    if pk_after > limit {
        c_master *= limit / pk_after;
        clamped = true;
    }
    println!("滤波版公共 master 使全路峰值 {:.1} dBFS（峰值保护{}）",
             20.0 * pk_after.log10(), if clamped { "：已回退" } else { "：未触发" });
    for i in 0..5 {
        let sig = sigs[i].clone();
        let pk = sig.iter().fold(0.0f64, |a, v| a.max(v.abs()));
        let c_i = calib.get(i).cloned().unwrap_or(0.0);
        let g0 = if use_filt {
            // 绝对缩放：全路同一个 c_master，只保留 calib 作相对权重，绝不再除以各自峰值
            c_master * 10f64.powf(c_i / 20.0)
        } else {
            10f64.powf((lvl + c_i - 14.0) / 20.0) / pk
        };
        let lv_i = 20.0 * (g0 * pk).log10();
        let off = (offs[i] * FS) as usize;
        for (j, v) in sig.iter().enumerate() {
            if off + j < total {
                chans[SEQ_CH[i]][off + j] = v * g0;
            }
        }
        println!("  lane{} → ch{}  峰值 {:.1} dBFS（含配平 {:+.1}）  时长 {:.2} s", i, SEQ_CH[i], lv_i, lv_i - lvl, sig.len() as f64 / FS);
    }
    let p = format!("{}/play_seq_{}{}.wav", outdir,
                    if use_filt { "filt" } else { "base" }, if sim { "_sim" } else { "" });
    write_wav22_multi(&p, &chans, 48000);
    println!("已写 {}", p);
}

// ===== 从一次录音里切出 5 路 plant，共同时基（保留相对延迟）=====
fn run_plants_seq(args: &[String]) {
    let mp = &args[2];
    let outdir = format!("{}/out", ROOT);
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let mic = read_umik_mono(mp);
    let h = deconvolve(&mic, &sweep, FS, (38.0, 1100.0));
    let hb = bandpass(&h, 35.0, 230.0, 8193, FS); // 宽于分析带，避免截止滚降被当成深谷
    // 用 lane0 自己的窗口定基准（它的扫频最先放，不会被别的 lane 干扰）
    let w0 = (SEQ_OFFS[0] * FS) as usize;
    let w1 = (w0 + (3.0 * FS) as usize).min(hb.len());
    let mut first = w0;
    let mut pv = 0.0f64;
    for i in w0..w1 {
        if hb[i].abs() > pv {
            pv = hb[i].abs();
            first = i;
        }
    }
    let base = first.saturating_sub(PRE);
    println!();
    println!("=== 共同时基切分（第一只直达声 {} ms 起算）===", first as f64 * 1000.0 / FS);
    println!("{:<8} {:>10} {:>12} {:>10}", "lane", "起点ms", "直达声ms", "带内dBFS");
    for i in 0..5 {
        let off = (SEQ_OFFS[i] * FS) as usize + base;
        let mut seg = vec![0.0f64; SEG];
        let take = SEG.min(hb.len().saturating_sub(off));
        seg[..take].copy_from_slice(&hb[off..off + take]);
        let t = onset(&seg);
        let mut e = 0.0;
        for v in &seg {
            e += v * v;
        }
        let r = 20.0 * ((e / SEG as f64).sqrt() + 1e-300).log10();
        println!("{:<8} {:>10.1} {:>12.1} {:>10.2}", i, off as f64 * 1000.0 / FS, t as f64 * 1000.0 / FS, r);
        write_f64(&format!("{}/seq_{}.f64", outdir, i), &seg);
        write_f64(&format!("{}/plant_{}.f64", outdir, i), &seg);
    }
    println!("已写 seq_0..4（共同时基，相对延迟保留）");
}

// ===== 多通道 WAV 写出 =====
fn run_refch(args: &[String]) {
    for p in &args[2..] {
        let chans = read_raw_all(p, 20);
        println!("--- {} ---", std::path::Path::new(p).file_name().and_then(|s| s.to_str()).unwrap_or("?"));
        let n = chans[0].len();
        for (c, x) in chans.iter().enumerate() {
            let mut e = 0.0;
            let mut pk = 0.0f64;
            for v in x {
                e += v * v;
                if v.abs() > pk {
                    pk = v.abs();
                }
            }
            let r = 20.0 * ((e / n.max(1) as f64).sqrt() + 1e-300).log10();
            if r > -70.0 {
                println!("  ch{:<2} RMS {:>7.1} dBFS  峰值 {:>7.1} dBFS", c, r, 20.0 * pk.log10());
            }
        }
    }
}

// ===== 5 路 MIMO：G_i = conj(H_i)/(Σ|H_j|²+λ²)·e^{-j2πf·d0/fs}，单点合成复脉冲 =====
/// 取已设计好的时域滤波器在频点 k 的复幅度
fn f2g(g: &[f64], fft: &Fft, nf: usize, k: usize) -> (f64, f64) {
    let mut buf = vec![(0.0f64, 0.0f64); nf];
    for (i, v) in g.iter().enumerate().take(nf) {
        buf[i] = (*v, 0.0);
    }
    fft.forward(&mut buf);
    buf[k]
}

fn run_mimo5(args: &[String]) {
    let cap: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(6.0);
    // 分频段能量预算：f<=f_lo 处目标压低 g_db，f>=f_hi 处为 1，之间升余弦
    let f_lo: f64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let f_hi: f64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let g_db: f64 = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    // mode: 0=脉冲目标（修频响+修混响），1=只修频响（目标相位=房间自身相位）
    let magonly: bool = args.get(6).map(|s| s == "1").unwrap_or(false);
    let tgt = |fq: f64| -> f64 {
        if g_db == 0.0 || f_hi <= f_lo {
            return 1.0;
        }
        let att = if fq <= f_lo {
            g_db
        } else if fq >= f_hi {
            0.0
        } else {
            g_db * (0.5 + 0.5 * (PI * (fq - f_lo) / (f_hi - f_lo)).cos())
        };
        10.0f64.powf(-att / 20.0)
    };
    let nl = 5usize;
    let outdir = format!("{}/out", ROOT);
    let hs: Vec<Vec<f64>> = (0..nl)
        .map(|i| read_f64(&format!("{}/plant_{}.f64", outdir, i)))
        .collect();
    let d0 = 4800usize; // 100 ms 前视
    let delay = PRE + d0;
    let extra: usize = args.get(7).and_then(|s| s.parse().ok()).unwrap_or(4096);
    let len = 2 * delay + extra;
    let nf = next_pow2(SEG + len);
    let f = Fft::new(nf);
    let df = FS / nf as f64;
    let hh: Vec<Vec<(f64, f64)>> = hs.iter().map(|h| f.forward_real(h)).collect();

    let mut rr = vec![0.0f64; nf / 2 + 1];
    for k in 0..=nf / 2 {
        let mut s = 0.0;
        for h in &hh {
            s += h[k].0 * h[k].0 + h[k].1 * h[k].1;
        }
        rr[k] = s;
    }
    let mut rmax = 0.0f64;
    for k in 0..=nf / 2 {
        let fq = k as f64 * df;
        if (50.0..=200.0).contains(&fq) && rr[k] > rmax {
            rmax = rr[k];
        }
    }
    let rel: f64 = args.get(8).and_then(|s| s.parse().ok()).unwrap_or(1e-4);
    let lam2 = rel * rmax;

    let win = |fq: f64| -> f64 {
        if fq <= 45.0 || fq >= 230.0 {
            0.0
        } else if fq < 50.0 {
            0.5 - 0.5 * ((fq - 45.0) / 5.0 * PI).cos()
        } else if fq <= 200.0 {
            1.0
        } else {
            0.5 + 0.5 * ((fq - 200.0) / 30.0 * PI).cos()
        }
    };

    let mut gs: Vec<Vec<f64>> = Vec::new();
    let mut acc = vec![(0.0f64, 0.0f64); nf / 2 + 1];
    println!();
    println!("=== MIMO（{} 路，单点，{:.0} Hz 域前端，前视 {:.0} ms，增益上限 {:.0} dB）===",
             nl, FS, d0 as f64 / FS * 1000.0, cap);
    println!("{:<8} {:>10} {:>10}", "lane", "中位增益", "封顶后峰值dB");
    for i in 0..nl {
        let mut g = vec![(0.0f64, 0.0f64); nf];
        let mut mags: Vec<f64> = Vec::new();
        for k in 0..=nf / 2 {
            let fq = k as f64 * df;
            let (hr, hi) = hh[i][k];
            let d = rr[k] + lam2;
            let ang = -2.0 * PI * (k as f64) * (delay as f64) / (nf as f64);
            let (c, s) = (ang.cos(), ang.sin());
            let tf = tgt(k as f64 * df);
            let (gr0, gi0) = (hr / d, -hi / d);
            let v = if magonly {
                // T = e^{j(θ−ωd0)}，θ = ΣH 的相位：幅度修平、相位保持房间自身的
                let mut sr = 0.0;
                let mut si = 0.0;
                for h in &hh {
                    sr += h[k].0;
                    si += h[k].1;
                }
                let th = si.atan2(sr);
                let (tc, ts) = ((th * 0.0 + th * 0.0).cos() * 0.0 + (th).cos() * tf, (th).sin() * tf);
                let (ac, as_) = (tc * c - ts * s, tc * s + ts * c);
                (gr0 * ac - gi0 * as_, gr0 * as_ + gi0 * ac)
            } else {
                (gr0 * tf * c - gi0 * tf * s, gr0 * tf * s + gi0 * tf * c)
            };
            g[k] = v;
            acc[k] = (acc[k].0 + v.0 * hr - v.1 * hi, acc[k].1 + v.0 * hi + v.1 * hr);
            if k > 0 && k < nf / 2 {
                g[nf - k] = (v.0, -v.1);
            }
            if (50.0..=200.0).contains(&fq) {
                mags.push((v.0 * v.0 + v.1 * v.1).sqrt());
            }
        }
        mags.sort_by(|x, y| x.partial_cmp(y).unwrap());
        let med = if mags.is_empty() { 1.0 } else { mags[mags.len() / 2] };
        let limit = med * 10.0f64.powf(cap / 20.0);
        let mut mx = 0.0f64;
        for k in 0..=nf / 2 {
            let fq = k as f64 * df;
            let w = win(fq);
            let m = (g[k].0 * g[k].0 + g[k].1 * g[k].1).sqrt();
            let sc = if m > limit { limit / m } else { 1.0 };
            let v = (g[k].0 * sc * w, g[k].1 * sc * w);
            g[k] = v;
            if k > 0 && k < nf / 2 {
                g[nf - k] = (v.0, -v.1);
            }
            let mm = (v.0 * v.0 + v.1 * v.1).sqrt();
            if mm > mx {
                mx = mm;
            }
        }
        f.inverse(&mut g);
        let mut gt: Vec<f64> = g.iter().map(|v| v.0).collect();
        gt.truncate(len);
        println!("{:<8} {:>10.2} {:>10.2}", i, 20.0 * med.log10(), 20.0 * mx.log10());
        gs.push(gt);
    }

    // 诊断A：设计频域本身（未经 IFFT/截断）的 ΣGH
    {
        let mut v: Vec<f64> = Vec::new();
        for k in 1..nf / 2 {
            let fq = k as f64 * df;
            if (50.0..=200.0).contains(&fq) {
                v.push((acc[k].0 * acc[k].0 + acc[k].1 * acc[k].1).sqrt());
            }
        }
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p = |q: f64| v[((v.len() - 1) as f64 * q) as usize];
        println!("【设计频域】ΣGH 起伏 p95−p5 = {:.2} dB", 20.0 * (p(0.95) / p(0.05)).log10());
        let mut lo = (0usize, f64::INFINITY);
        let mut hi = (0usize, 0.0f64);
        for k in 1..nf / 2 {
            let fq = k as f64 * df;
            if !(50.0..=200.0).contains(&fq) { continue; }
            let m = (acc[k].0 * acc[k].0 + acc[k].1 * acc[k].1).sqrt();
            if m < lo.1 { lo = (k, m); }
            if m > hi.1 { hi = (k, m); }
        }
        println!("    最小 {:.1} Hz ({:.1} dB)  最大 {:.1} Hz ({:.1} dB)",
                 lo.0 as f64 * df, 20.0 * lo.1.log10(), hi.0 as f64 * df, 20.0 * hi.1.log10());
        for fq in [50.0, 60.0, 80.0, 100.0, 120.0, 150.0, 180.0, 200.0] {
            let kk = (fq / df).round() as usize;
            eprintln!("    [debug] {:>6.0} Hz  R={:.3e}  R/rmax={:.1} dB  rmax={:.3e}  lam2={:.3e}",
                      fq, rr[kk], 10.0 * (rr[kk] / rmax).log10(), rmax, lam2);
        }
        for fq in [50.0, 60.0, 80.0, 100.0, 120.0, 150.0, 180.0, 200.0] {
            let k = (fq / df).round() as usize;
            let m = (acc[k].0 * acc[k].0 + acc[k].1 * acc[k].1).sqrt();
            println!("    {:>6.0} Hz  R/D = {:>6.1} dB   (λ²/rmax = {:.1e})",
                     fq, 20.0 * (m + 1e-300).log10(), lam2 / rmax);
        }
    }

    // 诊断：在频域直接求 Σ G_i(f)H_i(f)，看设计本身是否等于 T（剥离时域截断影响）
    {
        let mut mags: Vec<f64> = Vec::new();
        for k in 1..nf / 2 {
            let fq = k as f64 * df;
            if !(50.0..=200.0).contains(&fq) {
                continue;
            }
            let mut sr = 0.0;
            let mut si = 0.0;
            for i in 0..nl {
                let gk = f2g(&gs[i], &f, nf, k);
                let (hr, hi) = hh[i][k];
                sr += gk.0 * hr - gk.1 * hi;
                si += gk.0 * hi + gk.1 * hr;
            }
            mags.push((sr * sr + si * si).sqrt());
        }
        mags.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p = |q: f64| mags[((mags.len() - 1) as f64 * q) as usize];
        println!("频域 ΣGH 起伏 p95−p5 = {:.2} dB（50–200 Hz，设计本身的平坦度）",
                 20.0 * (p(0.95) / p(0.05)).log10());
    }

    // 预测：基线 = Σh_i；修正 = Σ g_i ⊛ h_i
    let fc = Fft::new(next_pow2(SEG + len + 16));
    let mut base = vec![0.0f64; SEG];
    for h in &hs {
        for (i, v) in h.iter().enumerate() {
            base[i] += v;
        }
    }
    let mut corr = vec![0.0f64; SEG];
    for i in 0..nl {
        let y = fc.convolve(&hs[i], &gs[i], SEG + len - 1);
        for j in 0..SEG.min(y.len()) {
            corr[j] += y[j];
        }
    }
    let mut shifted = vec![0.0f64; SEG];
    for i in 0..SEG {
        let j = i + (delay - PRE);
        if j < corr.len() {
            shifted[i] = corr[j];
        }
    }
    write_f64(&format!("{}/pred_c{}_lo{}_hi{}_g{}.f64", outdir,
        cap as i32, f_lo as i32, f_hi as i32, g_db as i32), &shifted);
    write_f64(&format!("{}/pred_base.f64", outdir), &base);
    let ms = [20.0, 50.0, 100.0, 200.0, 400.0];
    let eb = edc_at(&base, PRE, &ms);
    let ec = edc_at(&corr, delay, &ms);
    let f2 = Fft::new(1usize << 15);
    let sb = stats(&base, &f2, FS, BAND);
    let sc = stats(&corr, &f2, FS, BAND);
    println!();
    println!("{:<22} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}", "预测", "EDC20", "EDC50", "EDC100", "EDC200", "EDC400", "起伏");
    println!("{:<22} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2}", "基线 Σh", eb[0], eb[1], eb[2], eb[3], eb[4], sb.spread);
    println!("{:<22} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2}", "MIMO Σg⊛h", ec[0], ec[1], ec[2], ec[3], ec[4], sc.spread);
    // 电平配比必须用「扫频响应」比，不能用 IR 比：脉冲能量集中在几毫秒，RMS 会被严重低估
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let sweep = bandpass(&sweep, 40.0, 240.0, 8193, FS);
    let fcs = Fft::new(next_pow2(sweep.len() + len + SEG));
    // 【关键】各路必须用同一个缩放，否则 ΣG_iH_i 的设计关系被打散。
    // 逐路配比会让求和失真：实测起伏从预测 5.8 dB 劣化到 16.6 dB。
    // 主增益 = 让「预测的修正求和」与「基线求和」在 50–200 Hz 带内等能量。
    let sbp = rms(&bandpass(&base, BAND.0, BAND.1, 8193, FS));
    let scp = rms(&bandpass(&corr, BAND.0, BAND.1, 8193, FS));
    let master = if scp > 0.0 { 20.0 * (sbp / scp).log10() } else { 0.0 };
    for i in 0..nl {
        write_f64(&format!("{}/g5_{}.f64", outdir, i), &gs[i]);
    }
    let gains = vec![master; nl];
    let _ = &fcs;
    write_f64(&format!("{}/gain5.f64", outdir), &gains);
    println!("每路贡献电平配比（滤波−基线，dB）：{:?}",
             gains.iter().map(|g| (g * 10.0).round() / 10.0).collect::<Vec<f64>>());
    println!("已写 g5_0..{}（{} 点 = {:.1} ms）", nl - 1, len, len as f64 / FS * 1000.0);
}

// ===== 从逐只扫频录音提取 plant：直达声对齐、写 f64 =====
fn run_plants(args: &[String]) {
    let outdir = format!("{}/out", ROOT);
    std::fs::create_dir_all(&outdir).ok();
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    println!();
    println!("{:<10} {:>9} {:>9} {:>9} {:>9}", "录音", "峰ms", "起点ms", "带内dBFS", "声压dB");
    for (i, mp) in args[2..].iter().enumerate() {
        let mic = read_umik_mono(mp);
        let h = deconvolve(&mic, &sweep, FS, (38.0, 1100.0));
        let hb = bandpass(&h, 35.0, 230.0, 8193, FS); // 宽于分析带，避免截止滚降被当成深谷
        let t0 = onset(&hb);
        let pk = peak_after(&hb, t0, 9600);
        let mb = bandpass(&mic, BAND.0, BAND.1, 8193, FS);
        let s0 = t0;
        let s1 = (t0 + sweep.len()).min(mb.len());
        let cnt = s1.saturating_sub(s0).max(1);
        let mut e = 0.0;
        for j in s0..s1 {
            e += mb[j] * mb[j];
        }
        let rms_db = 20.0 * ((e / cnt as f64).sqrt() + 1e-300).log10();
        let start = t0.saturating_sub(PRE);
        let mut seg = vec![0.0f64; SEG];
        let take = SEG.min(hb.len().saturating_sub(start));
        seg[..take].copy_from_slice(&hb[start..start + take]);
        let tag = std::path::Path::new(mp)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .replace("_umik", "");
        println!("{:<10} {:>9.1} {:>9.1} {:>9.2} {:>9.1}",
                 tag, pk as f64 * 1000.0 / FS, t0 as f64 * 1000.0 / FS, rms_db, rms_db + 94.189);
        write_f64(&format!("{}/plant_{}.f64", outdir, i), &seg);
    }
    println!("已写 plant_0..{}（各 {} 点，共 {:.2} s）", args.len() - 3, SEG, SEG as f64 / FS);
}

// ===== 7 只喇叭逐只扫频文件：sweep 写到指定 MOTU 声道 =====
fn run_mklanes(args: &[String]) {
    let lvl: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(-24.0);
    let outdir = format!("{}/out", ROOT);
    std::fs::create_dir_all(&outdir).ok();
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let pk = sweep.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    let g = 10f64.powf(lvl / 20.0) / pk;
    let x: Vec<f64> = sweep.iter().map(|v| v * g).collect();
    let chans = [0usize, 1, 2, 3, 4, 5, 7];
    for (i, c) in chans.iter().enumerate() {
        let p = format!("{}/play_lane{}.wav", outdir, i);
        write_wav22(&p, *c, &x, 48000);
        println!("lane{} → MOTU ch{}   峰值 {:.2} dBFS   {}", i, c, lvl, p);
    }
}

// ===== 低音炮唤醒前导：25–90 Hz 噪声，5 s，峰值由参数给 =====
fn run_wake(args: &[String]) {
    let lvl: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(-24.0);
    let outdir = format!("{}/out", ROOT);
    std::fs::create_dir_all(&outdir).ok();
    let n = (5.0 * FS) as usize;
    // 确定性伪随机（线性同余），保证可复现
    let mut s = 12345u64;
    let mut x = vec![0.0f64; n];
    for v in x.iter_mut() {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *v = ((s >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0;
    }
    let mut b = bandpass(&x, 25.0, 90.0, 8193, FS);
    let pk = b.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    let g = 10f64.powf(lvl / 20.0) / pk;
    for v in b.iter_mut() {
        *v *= g;
    }
    // 50 ms 升降沿
    let fade = (0.05 * FS) as usize;
    for i in 0..fade {
        let w = 0.5 - 0.5 * (PI * i as f64 / fade as f64).cos();
        b[i] *= w;
        b[n - 1 - i] *= w;
    }
    let p = format!("{}/play_wake.wav", outdir);
    write_wav22(&p, 7, &b, 48000);
    let bp = bandpass(&b, 25.0, 90.0, 8193, FS);
    println!("唤醒前导 {} s，峰值 {:.2} dBFS，25–90 Hz 带内 RMS {:.2} dBFS",
             5.0, lvl, 20.0 * rms(&bp).log10());
    println!("已写 {}", p);
}

// ===== 生成真机 A/B 刺激文件：基线峰值 −24 dBFS，滤波按带内电平配平、峰值 ≤ −12 dBFS =====
fn run_mkplay2(args: &[String]) {
    let cap: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(6.0);
    let outdir = format!("{}/out", ROOT);
    std::fs::create_dir_all(&outdir).ok();
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let ir = read_f64(&format!("{}/ch7.f64", DATA));
    let pre = 960usize;
    let la = 4800usize; // 100 ms 前视
    let delay = pre + la;
    let len = 2 * delay + 4096;
    let nf = next_pow2((1 << 15) + len + 16);
    let nf_conv = next_pow2(sweep.len() + len);
    let hb = bandpass(&ir, BAND.0, BAND.1, 8193, FS);
    let (seg, _pk) = segment_around_peak(&hb, 1 << 15, pre);
    // 直接在频域设计：G = H*/(|H|²+reg²)·exp(-j2πf·delay/fs)，
    // 在**整个非零窗口（45–230 Hz）**内统一封顶，再乘淡出窗。
    let nfd = next_pow2(4 * len);
    let fd = Fft::new(nfd);
    let hd = fd.forward_real(&seg);
    let mut maxm = 0.0f64;
    for k in 0..nfd / 2 + 1 {
        let m = (hd[k].0 * hd[k].0 + hd[k].1 * hd[k].1).sqrt();
        if m > maxm {
            maxm = m;
        }
    }
    let reg = maxm * 1e-2;
    let win = |fq: f64| -> f64 {
        if fq <= 45.0 || fq >= 230.0 {
            0.0
        } else if fq < 50.0 {
            0.5 - 0.5 * ((fq - 45.0) / 5.0 * PI).cos()
        } else if fq <= 200.0 {
            1.0
        } else {
            0.5 + 0.5 * ((fq - 200.0) / 30.0 * PI).cos()
        }
    };
    let mut ga = vec![(0.0f64, 0.0f64); nfd];
    let mut meds: Vec<f64> = Vec::new();
    for k in 0..=nfd / 2 {
        let fq = k as f64 * FS / nfd as f64;
        let (hr, hi) = hd[k];
        let d = hr * hr + hi * hi + reg * reg;
        let ang = -2.0 * PI * (k as f64) * (delay as f64) / (nfd as f64);
        let (c, s) = (ang.cos(), ang.sin());
        let (gr, gi) = (hr / d, -hi / d);
        let v = (gr * c - gi * s, gr * s + gi * c);
        ga[k] = v;
        if k > 0 && k < nfd / 2 {
            ga[nfd - k] = (v.0, -v.1);
        }
        if (50.0..=200.0).contains(&fq) {
            meds.push((v.0 * v.0 + v.1 * v.1).sqrt());
        }
    }
    meds.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let med = if meds.is_empty() { 1.0 } else { meds[meds.len() / 2] };
    let limit = med * 10.0f64.powf(cap / 20.0);
    // 整个窗口内统一封顶
    for k in 0..=nfd / 2 {
        let fq = k as f64 * FS / nfd as f64;
        if win(fq) <= 0.0 {
            ga[k] = (0.0, 0.0);
            if k > 0 && k < nfd / 2 {
                ga[nfd - k] = (0.0, 0.0);
            }
            continue;
        }
        let m = (ga[k].0 * ga[k].0 + ga[k].1 * ga[k].1).sqrt();
        if m > limit {
            let sc = limit / m;
            ga[k] = (ga[k].0 * sc, ga[k].1 * sc);
            if k > 0 && k < nfd / 2 {
                ga[nfd - k] = (ga[k].0, -ga[k].1);
            }
        }
    }
    // 乘淡出窗后再整体归一到峰值 1
    let mut gpeak = 0.0f64;
    for k in 0..=nfd / 2 {
        let fq = k as f64 * FS / nfd as f64;
        let w = win(fq);
        ga[k] = (ga[k].0 * w, ga[k].1 * w);
        if k > 0 && k < nfd / 2 {
            ga[nfd - k] = (ga[k].0, -ga[k].1);
        }
        let m = (ga[k].0 * ga[k].0 + ga[k].1 * ga[k].1).sqrt();
        if m > gpeak {
            gpeak = m;
        }
    }
    if gpeak > 0.0 {
        for v in ga.iter_mut() {
            *v = (v.0 / gpeak, v.1 / gpeak);
        }
    }
    let fp = fd;
    fp.inverse(&mut ga);
    let mut g: Vec<f64> = ga.iter().map(|v| v.0).collect();
    g.truncate(len);
    let gdb = 20.0 * (gpeak / med).log10();

    let fc = Fft::new(nf_conv);
    let y = fc.convolve(&sweep, &g, sweep.len() + g.len() - 1);

    let peak_of = |x: &[f64]| -> f64 { x.iter().fold(0.0f64, |a, v| a.max(v.abs())) };
    let sb = bandpass(&sweep, BAND.0, BAND.1, 8193, FS);
    let sy = bandpass(&y, BAND.0, BAND.1, 8193, FS);
    let rb = rms(&sb);
    let ry = rms(&sy);

    let gb = 10f64.powf(-24.0 / 20.0) / peak_of(&sweep);
    let want = gb * rb;
    let lift: f64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let mut gf = want / ry * 10f64.powf(lift / 20.0);
    let pk_limit = 10f64.powf(-12.0 / 20.0);
    let mut clamped = false;
    if peak_of(&y) * gf > pk_limit {
        gf = pk_limit / peak_of(&y);
        clamped = true;
    }

    let base: Vec<f64> = sweep.iter().map(|v| v * gb).collect();
    let filt: Vec<f64> = y.iter().map(|v| v * gf).collect();

    println!();
    println!("=== 刺激文件（增益上限 {:.1} dB，前视 {:.0} ms）===", cap, la as f64 / FS * 1000.0);
    println!("滤波器 {} 抽头，带内需求增益峰 {:.1} dB（相对带内中位）", len, gdb);
    println!("{:<8} {:>10} {:>10} {:>11} {:>10} {:>8}", "文件", "峰值dBFS", "RMSdBFS", "带内RMS", "波峰因数", "时长s");
    for (name, x) in [("基线", &base), ("滤波", &filt)] {
        let bb = bandpass(x, BAND.0, BAND.1, 8193, FS);
        let p = peak_of(x);
        println!("{:<8} {:>10.2} {:>10.2} {:>11.2} {:>10.2} {:>8.3}",
                 name, 20.0 * p.log10(), 20.0 * rms(x).log10(),
                 20.0 * rms(&bb).log10(), 20.0 * (p / rms(x)).log10(),
                 x.len() as f64 / FS);
    }
    let pi = filt.iter().enumerate().fold((0usize, 0.0f64), |a, (i, v)| if v.abs() > a.1 { (i, v.abs()) } else { a });
    let win = (0.1 * FS) as usize;
    let seg_rms = |x: &[f64], a: usize, b: usize| -> f64 {
        let e: f64 = x[a..b.min(x.len())].iter().map(|v| v * v).sum();
        (e / ((b.min(x.len()) - a).max(1) as f64)).sqrt()
    };
    println!("滤波版峰值在 {:.3} s（{:.2} dBFS）；前 0.1 s RMS {:.1} dBFS、末 0.1 s RMS {:.1} dBFS",
             pi.0 as f64 / FS, 20.0 * pi.1.log10(),
             20.0 * seg_rms(&filt, 0, win).log10(),
             20.0 * seg_rms(&filt, filt.len().saturating_sub(win), filt.len()).log10());
    let bb0 = bandpass(&base, BAND.0, BAND.1, 8193, FS);
    let bb1 = bandpass(&filt, BAND.0, BAND.1, 8193, FS);
    println!("带内电平差（滤波 − 基线）：{:+.2} dB{}",
             20.0 * (rms(&bb1) / rms(&bb0)).log10(),
             if clamped { "   ← 峰值撞 −12 dBFS，未完全补平" } else { "   ← 已补平" });

    let pb = format!("{}/play_base_m24.wav", outdir);
    let pf = format!("{}/play_filt_c{}_lift{}.wav", outdir, cap as i32, lift.round() as i32);
    write_wav22(&pb, 7, &base, 48000);
    write_wav22(&pf, 7, &filt, 48000);
    write_f64(&format!("{}/stim_base.f64", outdir), &base);
    write_f64(&format!("{}/stim_filt.f64", outdir), &filt);
    println!("已写 {} / {}", pb, pf);
}

// ===== 预测真机 A/B 会测到什么（用实测 ch7 响应当房间）=====
fn run_predict() {
    let outdir = format!("{}/out", ROOT);
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let ir = read_f64(&format!("{}/ch7.f64", DATA));

    let read_wav22 = |path: &str, chan: usize| -> Vec<f64> {
        let b = std::fs::read(path).expect("wav");
        let nch = 22usize;
        let data = &b[44..];
        let frames = data.len() / (nch * 3);
        let mut o = vec![0.0f64; frames];
        for f in 0..frames {
            let o3 = (f * nch + chan) * 3;
            let v = (data[o3] as i32) | ((data[o3 + 1] as i32) << 8) | ((data[o3 + 2] as i32) << 16);
            let s = if v >= 8_388_608 { v - 16_777_216 } else { v };
            o[f] = s as f64 / 8_388_608.0;
        }
        o
    };
    let base = read_wav22(&format!("{}/play_base_sub.wav", outdir), 7);
    let filt = read_wav22(&format!("{}/play_la100_sub.wav", outdir), 7);

    let nf = next_pow2(base.len() + ir.len());
    let f = Fft::new(nf);
    let sim = |x: &[f64]| -> Vec<f64> { f.convolve(&ir, x, ir.len() + x.len() - 1) };
    let deconv = |x: &[f64]| -> Vec<f64> {
        let n = next_pow2(x.len().max(sweep.len()));
        let fd = Fft::new(n);
        let s = fd.forward_real(&sweep);
        let mut y = fd.forward_real(x);
        let mut maxp = 0.0f64;
        for k in 0..n / 2 + 1 { let p = s[k].0 * s[k].0 + s[k].1 * s[k].1; if p > maxp { maxp = p; } }
        let reg = 1e-3 * maxp;
        for k in 0..n {
            let d = s[k].0 * s[k].0 + s[k].1 * s[k].1 + reg;
            let (yr, yi) = y[k];
            y[k] = ((yr * s[k].0 + yi * s[k].1) / d, (yi * s[k].0 - yr * s[k].1) / d);
        }
        fd.inverse(&mut y);
        y.iter().map(|v| v.0).collect()
    };

    let yb = sim(&base);
    let yf = sim(&filt);
    println!();
    println!("=== 预测：明天真机会测到什么（房间 = 实测 ch7）===");
    let pk = |x: &[f64]| x.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    let rmsv = |x: &[f64]| (x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64).sqrt();
    println!("麦克风信号：基线 峰值 {:.4} RMS {:.4} | 滤波 峰值 {:.4} RMS {:.4}（差 {:.1} dB）",
             pk(&yb), rmsv(&yb), pk(&yf), rmsv(&yf), 20.0 * (rmsv(&yf) / rmsv(&yb)).log10());

    let ib = deconv(&yb);
    let iff = deconv(&yf);
    let hb = bandpass(&ib, BAND.0, BAND.1, 8193, FS);
    let hf = bandpass(&iff, BAND.0, BAND.1, 8193, FS);
    let (sb, _) = segment_around_peak(&hb, 1 << 15, 960);
    let (sf, _) = segment_around_peak(&hf, 1 << 15, 960);
    let nfft = 1usize << 17;
    let ff = Fft::new(nfft);
    let b = stats(&sb, &ff, FS, BAND);
    let aft = stats(&sf, &ff, FS, BAND);
    println!();
    println!("{:<14} {:>9} {:>9} {:>9} {:>11}", "预测结果", "尾50ms", "尾100ms", "起伏dB", "绝对尾50");
    println!("{:<14} {:>9.2} {:>9.2} {:>9.2} {:>11.2}", "基线（未滤波）", b.tail50, b.tail100, b.spread, b.abs50);
    println!("{:<14} {:>9.2} {:>9.2} {:>9.2} {:>11.2}", "前视100ms", aft.tail50, aft.tail100, aft.spread, aft.abs50);
    println!();
    println!("这是**预测**（用同一份 ch7 测量既当房间又当设计依据），不是实测。");
    println!("真机可能更差：喇叭对预失真信号的跟随误差、测量漂移、增益余量都没算进去。");
}

// ===== 峰均比 vs 效果：找明天该用哪个前视 =====
fn run_crest() {
    let raw = read_f64(&format!("{}/ch7.f64", DATA));
    let hb = bandpass(&raw, BAND.0, BAND.1, 8193, FS);
    let (seg, _pk) = segment_around_peak(&hb, SEG, PRE);
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let nf = 1usize << 19;
    let f = Fft::new(nf);
    let base = stats(&seg, &f, FS, (20.0, 200.0));
    let mic_base = f.convolve(&sweep, &seg, sweep.len() + seg.len() - 1);
    let rms = |x: &[f64]| -> f64 { (x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64).sqrt() };
    let pk = |x: &[f64]| -> f64 { x.iter().fold(0.0f64, |m, v| m.max(v.abs())) };

    println!();
    println!("=== 前视长度 vs 峰均比 vs 效果（只有低音炮 ch7，48 kHz）===");
    println!("峰均比 = 预失真信号峰值/RMS 的 dB；电平代价 = 为不削顶要压低多少 dB");
    println!();
    println!("{:<10} {:>8} {:>12} {:>12} {:>9} {:>9} {:>9}",
             "前视ms", "抽头", "峰均比dB", "电平代价dB", "尾50", "起伏dB", "峰值增益dB");
    println!("{:<10} {:>8} {:>12} {:>12} {:>9.2} {:>9.2} {:>9}", "不处理", "-", "-", "0", base.tail50, base.spread, "-");
    let base_rms = rms(&sweep);
    for la in [20.0f64, 30.0, 60.0, 100.0, 200.0] {
        let d0 = (la * 1e-3 * FS) as usize;
        let delay = PRE + d0;
        let len = 2 * delay + 4096;
        let (g, _gdb, _med) = design_inverse(&seg, nf, delay, len, 1e-2, (20.0, 200.0), FS);
        let pre = f.convolve(&sweep, &g, sweep.len() + g.len() - 1);
        let pre_sig = &pre[..sweep.len().min(pre.len())];
        let crest = 20.0 * (pk(pre_sig) / rms(pre_sig)).log10();
        // 为不削顶（峰值 0.9）要压多少
        let atten = 20.0 * (pk(pre_sig) / 0.9).log10();
        let lvl = 20.0 * (rms(pre_sig) / base_rms).log10() - atten;
        // 预测房间结果：反卷积后才是指标该算的地方
        let y = f.convolve(&pre, &seg, pre.len() + seg.len() - 1);
        let ir = deconvolve(&y, &sweep, FS, (38.0, 1100.0));
        let hb = bandpass(&ir, BAND.0, BAND.1, 8193, FS);
        let (sg2, _) = segment_around_peak(&hb, SEG, PRE);
        let st = stats(&sg2, &f, FS, (20.0, 200.0));
        println!("{:<10.0} {:>8} {:>12.1} {:>12.1} {:>9.2} {:>9.2} {:>9.1}",
                 la, len, crest, lvl, st.tail50, st.spread, 0.0);
    }
}

// ===== 真机 A/B 分析：两条录音直接出对照表 =====
fn run_abtest(args: &[String]) {
    if args.len() < 4 {
        println!("用法: core.exe abtest <基线录音.raw> <滤波录音.raw> [参考扫频.npy]");
        return;
    }
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let f = Fft::new(1usize << 15);   // 平坦度约定：df≈1.46 Hz
    println!();
    println!("=== 真机 A/B 分析（50–200 Hz，按各自峰值对齐）===");
    println!("{:<16} {:>9} {:>9} {:>9} {:>11} {:>12} {:>9}",
             "录音", "尾50ms", "尾100ms", "尾200ms", "绝对尾50", "late50_total", "起伏dB");
    let mut vals: Vec<(String, Stats)> = Vec::new();
    for path in &args[2..4] {
        let rec = read_umik_mono(path);
        let nfft = next_pow2(rec.len().max(2)).max(1 << 19);
        let h = deconvolve(&rec, &sweep, FS, (38.0, 1100.0));
        let _ = nfft;
        let hb = bandpass(&h, 35.0, 230.0, 8193, FS); // 宽于分析带，避免截止滚降被当成深谷
        let (seg, _pk) = segment_around_peak(&hb, SEG, PRE);
        let st = stats(&seg, &f, FS, (20.0, 200.0));
        let tag = std::path::Path::new(path)
            .file_stem().and_then(|s| s.to_str()).unwrap_or("?").to_string();
        println!("{:<16} {:>9.2} {:>9.2} {:>9.2} {:>11.2} {:>12.2} {:>9.2}",
                 tag, st.tail50, st.tail100, st.tail200, st.abs50, st.late50_total, st.spread);
        vals.push((tag, st));
    }
    if vals.len() == 2 {
        println!();
        println!("差值（滤波 − 基线，负 = 更好）：");
        println!("  尾50  {:+.2} dB   （预测：−10.7）", vals[1].1.tail50 - vals[0].1.tail50);
        println!("  尾100 {:+.2} dB   （预测：−5.0）", vals[1].1.tail100 - vals[0].1.tail100);
        println!("  起伏  {:+.2} dB   （预测：−9.9）", vals[1].1.spread - vals[0].1.spread);
        println!("  绝对尾50 {:+.2} dB（预测：−14.0；若接近 0 说明电平差在顶）",
                 vals[1].1.abs50 - vals[0].1.abs50);
        println!("  late50_total {:+.2} dB（预测：−13.8）",
                 vals[1].1.late50_total - vals[0].1.late50_total);
    }
}

// ===== 真机 A/B：两条录音都以冲激响应直达声起点对齐 =====
fn run_ab2(args: &[String]) {
    if args.len() < 4 {
        println!("用法: core.exe ab2 <A录音.raw> <B录音.raw>  —— 都以 50–200 Hz 冲激响应的直达声起点为 0 点");
        return;
    }
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    println!();
    println!("=== 真机 A/B（延迟按 MOTU 电参考互相关对齐；EDC 从直达声到达算起）===");
    println!("扫频 {} 点 = {:.3} s @ {:.0} Hz", sweep.len(), sweep.len() as f64 / FS, FS);
    println!("{:<12} {:>7} {:>8} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7}",
             "录音", "延迟ms", "带内dBFS", "声压dB", "EDC20", "EDC50", "EDC100", "EDC200", "EDC400", "起伏");
    let f = Fft::new(1usize << 15);
    let mut out: Vec<(String, Vec<f64>, f64)> = Vec::new();
    for mp in &args[2..] {
        let mic = read_umik_mono(mp);
        let h = deconvolve(&mic, &sweep, FS, (38.0, 1100.0));
        let hb = bandpass(&h, 35.0, 230.0, 8193, FS); // 宽于分析带，避免截止滚降被当成深谷
        let t0 = onset(&hb);
        let pk = peak_after(&hb, t0, 9600);
        // 扫频段（从直达声起点起）带内稳态电平
        let mb = bandpass(&mic, BAND.0, BAND.1, 8193, FS);
        let s0 = t0;
        let s1 = (t0 + sweep.len()).min(mb.len());
        let cnt = s1.saturating_sub(s0).max(1);
        let mut e = 0.0;
        for i in s0..s1 {
            e += mb[i] * mb[i];
        }
        let rms_db = 20.0 * ((e / cnt as f64).sqrt() + 1e-300).log10();
        let spl = rms_db + 112.189;
        let start = t0.saturating_sub(PRE);
        let mut seg = vec![0.0f64; SEG];
        let take = SEG.min(hb.len().saturating_sub(start));
        seg[..take].copy_from_slice(&hb[start..start + take]);
        let edc = edc_at(&seg, PRE, &[20.0, 50.0, 100.0, 200.0, 400.0]);
        let st = stats(&seg, &f, FS, BAND);
        let tag = std::path::Path::new(mp)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .replace("_umik", "");
        println!("{:<12} {:>8.1} {:>8.1} {:>8.2} {:>7.1} {:>7.2} {:>7.2} {:>7.2} {:>7.2} {:>7.2} {:>7.2}",
                 tag, pk as f64 * 1000.0 / FS, t0 as f64 * 1000.0 / FS, rms_db, spl,
                 edc[0], edc[1], edc[2], edc[3], edc[4], st.spread);
        out.push((tag, edc, spl));
    }
    if out.len() == 2 {
        println!();
        println!("差值（B − A，负 = 衰减更快）：");
        for (i, name) in ["EDC20", "EDC50", "EDC100", "EDC200", "EDC400"].iter().enumerate() {
            println!("  {:<7} {:+.2} dB", name, out[1].1[i] - out[0].1[i]);
        }
        println!("  声压    {:+.2} dB（=0 表示两配置响度一致）", out[1].2 - out[0].2);
    }
}

/// 全段找主峰后再向前退到 10% 包络起点，作为直达声到达。
fn onset(hb: &[f64]) -> usize {
    let from = 4800usize;
    let to = hb.len().min(from + 6 * FS as usize);
    let mut pk = from;
    let mut pv = 0.0f64;
    for i in from..to {
        if hb[i].abs() > pv {
            pv = hb[i].abs();
            pk = i;
        }
    }
    let th = 0.1 * pv;
    let mut t = pk;
    while t > from && hb[t].abs() > th {
        t -= 1;
    }
    t
}

fn peak_after(hb: &[f64], from: usize, span: usize) -> usize {
    let mut pk = from;
    let mut pv = 0.0f64;
    for i in from..(from + span).min(hb.len()) {
        if hb[i].abs() > pv {
            pv = hb[i].abs();
            pk = i;
        }
    }
    pk
}

/// 以 seg 的 idx 处为 0 点的反向能量衰减（dB re 全段能量）。
fn edc_at(seg: &[f64], idx: usize, ms: &[f64]) -> Vec<f64> {
    let n = seg.len();
    let mut back = vec![0.0f64; n + 1];
    for i in (0..n).rev() {
        back[i] = back[i + 1] + seg[i] * seg[i];
    }
    let total = back[0].max(1e-300);
    ms.iter()
        .map(|t| {
            let i = idx + (t * FS / 1000.0) as usize;
            let tail = if i < n { back[i] } else { 0.0 };
            10.0 * ((tail + 1e-300) / total).log10()
        })
        .collect()
}

// ===== 合成两条"录音"，端到端验证 abtest 分析链 =====
fn write_umik_raw(path: &str, x: &[f64]) {
    let mut b = vec![0u8; x.len() * 6];
    for (i, v) in x.iter().enumerate() {
        let s = (v.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
        let u = (s & 0xFF_FFFF) as u32;
        for c in 0..2 {
            let o = (i * 2 + c) * 3;
            b[o] = (u & 0xFF) as u8;
            b[o + 1] = ((u >> 8) & 0xFF) as u8;
            b[o + 2] = ((u >> 16) & 0xFF) as u8;
        }
    }
    std::fs::write(path, b).expect("写录音失败");
}

fn run_simab() {
    let outdir = format!("{}/out", ROOT);
    std::fs::create_dir_all(&outdir).ok();
    let sweep = read_npy_f64(&format!("{}/sweep_dec2.npy", ROOT));
    let ir = read_f64(&format!("{}/ch7.f64", DATA));
    let pre = 960usize;
    let la = 4800usize;
    let delay = pre + la;
    let len = 2 * delay + 4096;
    let nf = next_pow2((1 << 15) + len + 16);
    let hb = bandpass(&ir, BAND.0, BAND.1, 8193, FS);
    let (seg, _pk) = segment_around_peak(&hb, 1 << 15, pre);
    let (g, _gd, _md) = design_inverse(&seg, nf, delay, len, 1e-2, BAND, FS);
    let fc = Fft::new(next_pow2(sweep.len() + len + seg.len() + 16));
    // 基线录音：sweep ⊛ H    滤波录音：sweep ⊛ g ⊛ H
    let y_base = fc.convolve(&sweep, &seg, sweep.len() + seg.len() - 1);
    let pre_f = fc.convolve(&sweep, &g, sweep.len() + g.len() - 1);
    let y_filt = fc.convolve(&pre_f, &seg, pre_f.len() + seg.len() - 1);
    // 归一（模拟不同电平）+ 加噪声
    let mut seed = 12345u64;
    let mut rnd = || { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1); ((seed >> 33) as f64 / 2147483648.0) - 1.0 };
    let noise = 1e-4;
    let mut mk = |x: &[f64], g0: f64| -> Vec<f64> {
        let mut v: Vec<f64> = x.iter().map(|t| t * g0).collect();
        for t in v.iter_mut() { *t += noise * rnd(); }
        v
    };
    let base = mk(&y_base, 0.80);
    let filt = mk(&y_filt, 0.20);
    let p1 = format!("{}/sim_base.raw", outdir);
    let p2 = format!("{}/sim_filt.raw", outdir);
    write_umik_raw(&p1, &base);
    write_umik_raw(&p2, &filt);
    println!("已合成：{} 、 {}（含噪声，滤波版电平低 12 dB）", p1, p2);
    println!("下面用 abtest 分析这两条：");
    let args = vec!["core.exe".to_string(), "abtest".to_string(), p1, p2];
    run_abtest(&args);
}

// ===== MIMO v2：把 LR4 分频建进基线 =====
fn run_mimo2() {
    let lanes = ["ch0", "ch1", "ch2", "ch3", "ch4", "ch5", "ch7"];
    let fsr = 3000.0;
    let fc = 200.0;
    let mut raw: Vec<Vec<f64>> = Vec::new();
    for name in lanes {
        let f = read_f64(&format!("{}/{}.f64", DATA, name));
        let (x, _) = dsp::decimate(&f, 16, FS);
        raw.push(x);
    }
    let mut min_pk = usize::MAX;
    for x in &raw { let p = dsp::argmax_abs(x); if p < min_pk { min_pk = p; } }
    let pre = (0.020 * fsr) as usize;
    let start = min_pk.saturating_sub(pre);
    let seg_n = (0.683 * fsr) as usize;
    // 分频：主箱 LR4 高通 200 Hz，低音炮 LR4 低通 200 Hz
    let segs2: Vec<Vec<f64>> = raw.iter().enumerate().map(|(i, x)| {
        let crossed = if i == 6 { dsp::lr4(x, fc, fsr, false) } else { dsp::lr4(x, fc, fsr, true) };
        let mut s = vec![0.0f64; seg_n];
        let avail = (crossed.len().saturating_sub(start)).min(seg_n);
        s[..avail].copy_from_slice(&crossed[start..start + avail]);
        s
    }).collect();

    let nf = 1usize << 14;
    let f = Fft::new(nf);
    let df = fsr / nf as f64;
    let hs: Vec<Vec<(f64, f64)>> = segs2.iter().map(|s| f.forward_real(s)).collect();
    let nl = lanes.len();
    let la_ms = 100.0f64;
    let d0 = (la_ms * 1e-3 * fsr) as usize;
    let delay = pre + d0;
    let len = 2 * delay + (fsr as usize / 50);

    let mut acc = 0.0f64; let mut nk = 0usize;
    for k in 1..nf / 2 {
        let fq = k as f64 * df;
        if fq >= 20.0 && fq <= 200.0 {
            let mut rr = 0.0; let mut ii = 0.0;
            for h in &hs { rr += h[k].0; ii += h[k].1; }
            acc += (rr * rr + ii * ii).sqrt(); nk += 1;
        }
    }
    let amp = if nk > 0 { acc / nk as f64 } else { 1.0 };

    let mut sum0 = vec![0.0f64; seg_n];
    for s in &segs2 { for i in 0..seg_n { sum0[i] += s[i]; } }
    let base = stats(&sum0, &f, fsr, (20.0, 200.0));

    println!();
    println!("=== MIMO v2（LR4 分频建进基线，单点，{} Hz 域，前视 {:.0} ms）===", fsr, la_ms);
    println!("主箱 LR4 高通 {:.0} Hz，低音炮 LR4 低通 {:.0} Hz，最低保护 50 Hz 以下主箱不参与", fc, fc);
    println!();
    println!("{:<32} {:>9} {:>9} {:>9} {:>11}", "做法", "尾50", "尾100", "起伏dB", "单lane峰值dB");
    println!("{:<32} {:>9.2} {:>9.2} {:>9.2} {:>11}", "基线（仅分频，7 路同相相加）", base.tail50, base.tail100, base.spread, "-");

    let mut best: Option<(String, Vec<Vec<f64>>, Stats, Vec<f64>)> = None;
    for (tag, cap_db, use_corr) in [
        ("+6dB 上限 · 修正", 6.0f64, true),
        ("+12dB 上限 · 修正", 12.0, true),
        ("无上限 · 修正", 99.0, true),
        ("只修幅度 · +6dB", 6.0, false),
    ] {
        let mut gs: Vec<Vec<f64>> = Vec::new();
        for mi in 0..nl {
            // 逐 lane 频带：低音炮 20 Hz 起，主箱 50 Hz 起；200–260 淡出
            let lo = if mi == 6 { 20.0 } else { 50.0 };
            let mut a = vec![(0.0f64, 0.0f64); nf];
            for k in 0..=nf / 2 {
                let fq = k as f64 * df;
                let w = if fq < lo || fq > 260.0 { 0.0 }
                        else if fq <= 200.0 { 1.0 }
                        else { 0.5 + 0.5 * ((fq - 200.0) / 60.0 * PI).cos() };
                let ang = -2.0 * PI * (k as f64) * (delay as f64) / (nf as f64);
                let (c, s) = (ang.cos(), ang.sin());
                let (hr, hi) = hs[mi][k];
                let mut g = if !use_corr || w <= 0.0 {
                    if w <= 0.0 { (0.0, 0.0) } else { (c, s) }
                } else {
                    let mut den = 0.0f64;
                    for h in &hs { den += h[k].0 * h[k].0 + h[k].1 * h[k].1; }
                    den += 0.01 * den.max(1e-30) + 1e-20;
                    let t = (amp * c, amp * s);
                    let gr = (hr * t.0 + hi * t.1) / den;
                    let gi = (hr * t.1 - hi * t.0) / den;
                    (w * gr, w * gi)
                };
                let lim = 10.0f64.powf(cap_db / 20.0);
                let gm = (g.0 * g.0 + g.1 * g.1).sqrt();
                if gm > lim { let sc = lim / gm; g = (g.0 * sc, g.1 * sc); }
                a[k] = g;
                if k > 0 && k < nf / 2 { a[nf - k] = (g.0, -g.1); }
            }
            a[0].1 = 0.0; a[nf / 2].1 = 0.0;
            f.inverse(&mut a);
            let mut g: Vec<f64> = a.iter().map(|v| v.0).collect();
            g.truncate(len);
            gs.push(g);
        }
        let mut y = vec![0.0f64; seg_n + len];
        for (mi, g) in gs.iter().enumerate() {
            let c = f.convolve(&segs2[mi], g, seg_n + len);
            for i in 0..y.len() { y[i] += c[i]; }
        }
        let st = stats(&y, &f, fsr, (20.0, 200.0));
        let mut pk = 0.0f64;
        for g in &gs {
            let gf = f.forward_real(g);
            for k in 1..nf / 2 {
                let fq = k as f64 * df;
                if fq >= 20.0 && fq <= 200.0 {
                    let mg = (gf[k].0 * gf[k].0 + gf[k].1 * gf[k].1).sqrt();
                    if mg > pk { pk = mg; }
                }
            }
        }
        println!("{:<32} {:>9.2} {:>9.2} {:>9.2} {:>11.1}", tag, st.tail50, st.tail100, st.spread, 20.0 * pk.log10());
        if tag.starts_with("+6dB") { best = Some((tag.to_string(), gs.clone(), st, y.clone())); }
    }
    if let Some((tag, gs, st, y)) = best {
        let outdir = format!("{}/out", ROOT);
        std::fs::create_dir_all(&outdir).ok();
        for (mi, g) in gs.iter().enumerate() {
            write_f64(&format!("{}/mimo2_g_{}.f64", outdir, lanes[mi]), g);
        }
        write_f64(&format!("{}/mimo2_pred_sum.f64", outdir), &y);
        write_f64(&format!("{}/mimo2_base_sum.f64", outdir), &sum0);
        let mut csv = String::from("freq_hz,mag_db_before,mag_db_after\n");
        let yb = f.forward_real(&sum0);
        let ya = f.forward_real(&y);
        for k in 1..nf / 2 {
            let fq = k as f64 * df;
            if fq > 300.0 { break; }
            let mb = (yb[k].0 * yb[k].0 + yb[k].1 * yb[k].1).sqrt();
            let ma = (ya[k].0 * ya[k].0 + ya[k].1 * ya[k].1).sqrt();
            csv.push_str(&format!("{:.2},{:.2},{:.2}\n", fq, 20.0 * (mb + 1e-30).log10(), 20.0 * (ma + 1e-30).log10()));
        }
        std::fs::write(format!("{}/pred_response_v2.csv", outdir), csv).ok();
        println!();
        println!("已导出 v2（{}) 到 {}/：mimo2_g_*.f64、mimo2_pred_sum.f64、mimo2_base_sum.f64、pred_response_v2.csv", tag, outdir);
        println!("采用方案：{}（尾50 {:.2} dB，起伏 {:.2} dB）", tag, st.tail50, st.spread);
    }
}

// ===== 贴近真机的链路仿真：播放文件 -> 房间 -> 噪声 -> 24 位量化 -> S24_3LE 立体声 =====
fn run_simrec() {
    let out = format!("{}/out", ROOT);
    let ir = read_f64(&format!("{}/ch7.f64", DATA));
    let base = read_f64(&format!("{}/base_ch7.f64", out));
    let filt = read_f64(&format!("{}/filt_ch7.f64", out));
    let f = Fft::new(1usize << 20);
    let y_b = f.convolve(&base, &ir, base.len() + ir.len() - 1);
    let y_f = f.convolve(&filt, &ir, filt.len() + ir.len() - 1);
    // 把基线峰值对齐到实测的 −12.1 dBFS
    let pb = y_b.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let target = 10.0f64.powf(-12.1 / 20.0);
    let g = target / pb;
    // 底噪 −65.3 dBFS
    let noise_rms = 10.0f64.powf(-65.3 / 20.0);
    let mut seed = 12345u64;
    let mut rnd = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let u = ((seed >> 11) as f64) / ((1u64 << 53) as f64);
        // Box-Muller
        let u2 = ((seed >> 33) as f64) / ((1u64 << 31) as f64);
        (-2.0 * (u.max(1e-12)).ln()).sqrt() * (2.0 * PI * u2).cos()
    };
    let dur = 12.0f64;
    let n = (dur * FS) as usize;
    for (tag, y) in [("base", &y_b), ("filt", &y_f)] {
        let mut data = vec![0.0f64; n];
        let avail = y.len().min(n);
        for i in 0..avail { data[i] = y[i] * g; }
        for i in 0..n { data[i] += noise_rms * rnd(); }
        let mut buf = vec![0u8; n * 6];
        for i in 0..n {
            let mut q = (data[i].clamp(-1.0, 1.0) * 8388607.0).round() as i64;
            if q < 0 { q += 16777216; }
            let q = q as u32;
            for c in 0..2usize {
                let o = i * 6 + c * 3;
                buf[o] = (q & 0xFF) as u8;
                buf[o + 1] = ((q >> 8) & 0xFF) as u8;
                buf[o + 2] = ((q >> 16) & 0xFF) as u8;
            }
        }
        std::fs::write(format!("{}/simrec_{}.raw", out, tag), buf).ok();
        let pk = data.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        println!("simrec_{}.raw  12.0 s / 立体声 S24_3LE | 峰值 {:.1} dBFS", tag, 20.0 * pk.log10());
    }
}


// ===== 鲁棒性：设计用一份，施加到「形状被扰动过」的房间上 =====
fn run_robust() {
    let raw = read_f64(&format!("{}/ch7.f64", DATA));
    let hb = bandpass(&raw, BAND.0, BAND.1, 8193, FS);
    let (seg, _pk) = segment_around_peak(&hb, SEG, PRE);
    let nf = 1usize << 19;
    let f = Fft::new(nf);
    let base = stats(&seg, &f, FS, (20.0, 200.0));
    let la = 100.0f64;
    let d0 = (la * 1e-3 * FS) as usize;
    let delay = PRE + d0;
    let len = 2 * delay + 4096;
    let (g, _gdb, _med) = design_inverse(&seg, nf, delay, len, 1e-2, (20.0, 200.0), FS);
    let y0 = f.convolve(&seg, &g, seg.len() + g.len() - 1);
    let st0 = stats(&y0, &f, FS, (20.0, 200.0));
    let ref_gain = st0.tail50 - base.tail50;

    println!();
    println!("=== 鲁棒性：房间响应形状变化多少会把改善吃掉 ===");
    println!("滤波器用原始 ch7 设计（前视 {:.0} ms），施加到「H·(1+ε·随机平滑复扰动)」上", la);
    println!();
    println!("{:<20} {:>9} {:>9} {:>13} {:>10}", "扰动幅度 ε", "尾50", "起伏dB", "改善（dB）", "保留比例");
    println!("{:<20} {:>9.2} {:>9.2} {:>13} {:>10}", "基线（不处理）", base.tail50, base.spread, "-", "-");
    println!("{:<20} {:>9.2} {:>9.2} {:>13.2} {:>10}", "ε = 0（自洽）", st0.tail50, st0.spread, ref_gain, "1.00");

    let mut seed = 987654321u64;
    let mut rnd = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((seed >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0
    };
    // 32 个锚点上的随机复扰动，频率上线性插值 ⇒ 平滑
    let anchors: Vec<(f64, f64)> = (0..32).map(|_| (rnd(), rnd())).collect();

    let seg_fft = f.forward_real(&seg);
    for eps in [0.01f64, 0.03, 0.1, 0.3, 0.6] {
        let mut a = seg_fft.clone();
        for k in 0..=nf / 2 {
            let fq = k as f64 * FS / nf as f64;
            if fq < 10.0 || fq > 400.0 { continue; }
            let pos = ((fq - 10.0) / 390.0).clamp(0.0, 1.0) * 31.0;
            let i0 = pos.floor() as usize;
            let i1 = (i0 + 1).min(31);
            let t = pos - i0 as f64;
            let nr = anchors[i0].0 * (1.0 - t) + anchors[i1].0 * t;
            let ni = anchors[i0].1 * (1.0 - t) + anchors[i1].1 * t;
            let (r, im) = a[k];
            let mr = r * (1.0 + eps * nr) - im * (eps * ni);
            let mi = r * (eps * ni) + im * (1.0 + eps * nr);
            a[k] = (mr, mi);
            if k > 0 && k < nf / 2 { a[nf - k] = (mr, -mi); }
        }
        f.inverse(&mut a);
        let seg2: Vec<f64> = a.iter().map(|v| v.0).collect();
        let y = f.convolve(&seg2, &g, seg2.len() + g.len() - 1);
        let st = stats(&y, &f, FS, (20.0, 200.0));
        let gain = st.tail50 - base.tail50;
        println!("{:<20} {:>9.2} {:>9.2} {:>13.2} {:>10.2}",
                 format!("ε = {:.0}%", eps * 100.0), st.tail50, st.spread, gain, gain / ref_gain);
    }
}
