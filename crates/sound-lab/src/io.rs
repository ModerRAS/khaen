//! io.rs —— 裸 f64（小端）、多声道 WAV、录音读入、SHA256。
//!
//! 裸 f64 的数值语义与 lowlab/src/io.rs 一致：无头部、纯 f64 小端序列，长度 = 字节数 / 8。

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

// ---------------------------------------------------------------- 裸 f64

pub fn read_f64(path: impl AsRef<Path>) -> Result<Vec<f64>> {
    let p = path.as_ref();
    let b = fs::read(p).with_context(|| format!("读不到 {}", p.display()))?;
    if b.len() % 8 != 0 {
        bail!("{} 字节数 {} 不是 8 的整数倍", p.display(), b.len());
    }
    let n = b.len() / 8;
    let mut o = Vec::with_capacity(n);
    for i in 0..n {
        let mut a = [0u8; 8];
        a.copy_from_slice(&b[i * 8..i * 8 + 8]);
        o.push(f64::from_le_bytes(a));
    }
    Ok(o)
}

pub fn write_f64(path: impl AsRef<Path>, x: &[f64]) -> Result<()> {
    let p = path.as_ref();
    create_parent(p)?;
    let mut b = Vec::with_capacity(x.len() * 8);
    for v in x {
        b.extend_from_slice(&v.to_le_bytes());
    }
    fs::write(p, b).with_context(|| format!("写不了 {}", p.display()))?;
    Ok(())
}

// ---------------------------------------------------------------- 文本

pub fn write_text(path: impl AsRef<Path>, s: &str) -> Result<()> {
    let p = path.as_ref();
    create_parent(p)?;
    fs::write(p, s).with_context(|| format!("写不了 {}", p.display()))?;
    Ok(())
}

pub fn read_text(path: impl AsRef<Path>) -> Result<String> {
    let p = path.as_ref();
    fs::read_to_string(p).with_context(|| format!("读不到 {}", p.display()))
}

pub fn ensure_dir(path: impl AsRef<Path>) -> Result<()> {
    fs::create_dir_all(path.as_ref())
        .with_context(|| format!("建不了目录 {}", path.as_ref().display()))?;
    Ok(())
}

fn create_parent(p: &Path) -> Result<()> {
    if let Some(d) = p.parent() {
        if !d.as_os_str().is_empty() {
            fs::create_dir_all(d)?;
        }
    }
    Ok(())
}

/// 相对路径按当前工作目录解析（命令行给的相对路径都走这个口径）。
pub fn resolve(path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| Path::new(".").to_path_buf())
            .join(p)
    }
}

// ---------------------------------------------------------------- SHA256

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

/// 文件指纹；不存在时返回 (0, "")。
pub fn file_ref(path: impl AsRef<Path>) -> (u64, String) {
    let p = path.as_ref();
    match fs::read(p) {
        Ok(b) => (b.len() as u64, sha256_hex(&b)),
        Err(_) => (0, String::new()),
    }
}

// ---------------------------------------------------------------- WAV 读写

/// 写多声道 24 bit WAV（PCM，声道交织，采样原样不夹带自动增益）。
pub fn write_wav24_multi(path: impl AsRef<Path>, chans: &[Vec<f64>], rate: u32) -> Result<()> {
    let p = path.as_ref();
    if chans.is_empty() {
        bail!("没有声道可写");
    }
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
    create_parent(p)?;
    let mut out = h;
    out.extend_from_slice(&body);
    fs::write(p, out).with_context(|| format!("写不了 {}", p.display()))?;
    Ok(())
}

pub struct WavInfo {
    pub channels: u16,
    pub bits: u16,
    pub rate: u32,
    /// 取第 0 声道（测量麦克风就是单声道；多声道文件取最左）
    pub mono: Vec<f64>,
}

fn rd_u16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn rd_u32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// 读 PCM WAV：16/24/32 bit 整数或 32 bit 浮点；任何声道数，只取第 0 声道。
pub fn read_wav_mono(path: impl AsRef<Path>) -> Result<WavInfo> {
    let p = path.as_ref();
    let b = fs::read(p).with_context(|| format!("读不到 {}", p.display()))?;
    if b.len() < 44 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        bail!("{} 不是 RIFF/WAVE", p.display());
    }
    let mut i = 12usize;
    let mut fmt = None;
    let mut data = None;
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let sz = rd_u32(&b, i + 4) as usize;
        let body = i + 8;
        if id == b"fmt " && body + 16 <= b.len() {
            fmt = Some((
                rd_u16(&b, body),
                rd_u16(&b, body + 2),
                rd_u32(&b, body + 4),
                rd_u16(&b, body + 14),
            ));
        } else if id == b"data" {
            data = Some((body, sz.min(b.len().saturating_sub(body))));
        }
        i = body + sz + (sz & 1);
    }
    let Some((afmt, channels, rate, bits)) = fmt else {
        bail!("{} 没有 fmt 块", p.display());
    };
    let Some((doff, dlen)) = data else {
        bail!("{} 没有 data 块", p.display());
    };
    if channels == 0 {
        bail!("{} 声道数为 0", p.display());
    }
    let nch = channels as usize;
    let bytes_per = ((bits as usize) + 7) / 8;
    if bytes_per == 0 {
        bail!("{} 位深为 0", p.display());
    }
    let frame = bytes_per * nch;
    let nframes = if frame == 0 { 0 } else { dlen / frame };
    let mut mono = Vec::with_capacity(nframes);
    for f in 0..nframes {
        let o = doff + f * frame;
        if o + bytes_per > b.len() {
            break;
        }
        let v = match (afmt, bits) {
            (3, 32) => f32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) as f64,
            (1, 16) => i16::from_le_bytes([b[o], b[o + 1]]) as f64 / 32768.0,
            (1, 24) => {
                let raw = (b[o] as i32) | ((b[o + 1] as i32) << 8) | ((b[o + 2] as i32) << 16);
                let v = if raw & 0x80_0000 != 0 {
                    raw - (1 << 24)
                } else {
                    raw
                };
                v as f64 / 8_388_608.0
            }
            (1, 32) => {
                i32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) as f64 / 2_147_483_648.0
            }
            (a, w) => bail!("不支持的 WAV 编码：format {} / {} bit", a, w),
        };
        mono.push(v);
    }
    Ok(WavInfo {
        channels,
        bits,
        rate,
        mono,
    })
}

/// 读 UMIK-1 原始录音（S24_3LE、2 通道、48 kHz），取左声道。
pub fn read_umik_mono(path: impl AsRef<Path>) -> Result<Vec<f64>> {
    let p = path.as_ref();
    let b = fs::read(p).with_context(|| format!("读不到 {}", p.display()))?;
    let n = b.len() / 6;
    let mut o = Vec::with_capacity(n);
    for i in 0..n {
        let q = i * 6;
        let v = (b[q] as i32) | ((b[q + 1] as i32) << 8) | ((b[q + 2] as i32) << 16);
        let s = if v >= 8_388_608 { v - 16_777_216 } else { v };
        o.push(s as f64 / 8_388_608.0);
    }
    Ok(o)
}

/// 按扩展名读录音：.wav / .f64 / .raw。
pub fn read_audio(path: impl AsRef<Path>) -> Result<Vec<f64>> {
    let p = path.as_ref();
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "wav" => Ok(read_wav_mono(p)?.mono),
        "f64" => read_f64(p),
        "raw" => read_umik_mono(p),
        other => bail!(
            "不认识的输入格式 .{}（支持 .wav / .f64 / .raw=UMIK S24_3LE）: {}",
            other,
            p.display()
        ),
    }
}

/// 读回本模块写的 24 bit PCM 多声道 WAV（严格：canonical 44 字节头、fmt=1、bits=24）。
/// 用途：验证渲染链路——通道映射、定标、24 bit 量化是否和预测一致。
pub fn read_wav24_multi(path: impl AsRef<Path>) -> Result<Vec<Vec<f64>>> {
    let p = path.as_ref();
    let b = fs::read(p).with_context(|| format!("读不到 {}", p.display()))?;
    if b.len() < 44 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        bail!("{} 不是 RIFF/WAVE", p.display());
    }
    // 按块遍历：ffmpeg 写 24 bit 时会用 WAVE_FORMAT_EXTENSIBLE（65534），
    // 那时 fmt 块 40 字节、data 也不在第 44 字节。硬编码偏移一读就错，所以真解析。
    let mut pos = 12usize;
    let mut fmt_tag = 0u16;
    let mut nch = 0usize;
    let mut bits = 0u16;
    let mut data_at = 0usize;
    let mut data_len = 0usize;
    while pos + 8 <= b.len() {
        let id = &b[pos..pos + 4];
        let sz = u32::from_le_bytes([b[pos + 4], b[pos + 5], b[pos + 6], b[pos + 7]]) as usize;
        let body = pos + 8;
        if id == b"fmt " {
            fmt_tag = rd_u16(&b, body);
            nch = rd_u16(&b, body + 2) as usize;
            bits = rd_u16(&b, body + 14);
            // 65534 = EXTENSIBLE：真正的格式在 SubFormat GUID 的头 2 字节
            if fmt_tag == 65534 && sz >= 40 {
                fmt_tag = rd_u16(&b, body + 24);
            }
        } else if id == b"data" {
            data_at = body;
            data_len = sz.min(b.len().saturating_sub(body));
        }
        pos = body + sz + (sz & 1);
    }
    if fmt_tag != 1 {
        bail!(
            "{} 的 fmt={}，只支持 PCM(1)/EXTENSIBLE-PCM",
            p.display(),
            fmt_tag
        );
    }
    if bits != 24 {
        bail!("{} 是 {} bit，只支持 24 bit", p.display(), bits);
    }
    if nch == 0 || data_at == 0 {
        bail!("{} 缺 fmt/data 块", p.display());
    }
    let frame = nch * 3;
    let n = data_len / frame;
    let mut out = vec![vec![0.0f64; n]; nch];
    for i in 0..n {
        for c in 0..nch {
            let o = data_at + (i * nch + c) * 3;
            let u = (b[o] as u32) | ((b[o + 1] as u32) << 8) | ((b[o + 2] as u32) << 16);
            let s = if u & 0x0080_0000 != 0 {
                (u | 0xFF00_0000) as i32
            } else {
                u as i32
            };
            out[c][i] = f64::from(s) / 8_388_607.0;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn f64_roundtrip() {
        let dir = std::env::temp_dir().join("khaen-sound-lab-io-test");
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("x.f64");
        let x: Vec<f64> = (0..1000).map(|i| i as f64 * 0.5 - 3.0).collect();
        write_f64(&p, &x).unwrap();
        let y = read_f64(&p).unwrap();
        assert_eq!(x.len(), y.len());
        for i in 0..x.len() {
            assert_eq!(x[i], y[i]);
        }
        let _ = fs::remove_file(&p);
    }
    #[test]
    fn wav24_roundtrip_two_channels() {
        let dir = std::env::temp_dir().join("khaen-sound-lab-io-test");
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("w.wav");
        let n = 1000usize;
        let a: Vec<f64> = (0..n).map(|i| 0.5 * (i as f64 * 0.01).sin()).collect();
        let b: Vec<f64> = (0..n).map(|i| -0.25 * (i as f64 * 0.02).cos()).collect();
        write_wav24_multi(&p, &[a.clone(), b.clone()], 48000).unwrap();
        let w = read_wav_mono(&p).unwrap();
        assert_eq!(w.channels, 2);
        assert_eq!(w.bits, 24);
        assert_eq!(w.rate, 48000);
        assert_eq!(w.mono.len(), n);
        for i in 0..n {
            assert!((w.mono[i] - a[i]).abs() < 1e-6, "{} {}", w.mono[i], a[i]);
        }
        let _ = fs::remove_file(&p);
    }
    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
    #[test]
    fn file_ref_reports_len_and_hash() {
        let dir = std::env::temp_dir().join("khaen-sound-lab-io-test");
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("h.bin");
        fs::write(&p, b"abc").unwrap();
        let (len, h) = file_ref(&p);
        assert_eq!(len, 3);
        assert_eq!(h.len(), 64);
        let _ = fs::remove_file(&p);
    }
}
