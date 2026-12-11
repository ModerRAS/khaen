use std::fs;

/// 读裸 f64 小端序列。
pub fn read_f64(path: &str) -> Vec<f64> {
    let b = fs::read(path).unwrap_or_else(|e| panic!("读不到 {}: {}", path, e));
    let n = b.len() / 8;
    let mut o = Vec::with_capacity(n);
    for i in 0..n {
        let mut a = [0u8; 8];
        a.copy_from_slice(&b[i * 8..i * 8 + 8]);
        o.push(f64::from_le_bytes(a));
    }
    o
}

pub fn write_f64(path: &str, x: &[f64]) {
    let mut b = Vec::with_capacity(x.len() * 8);
    for v in x {
        b.extend_from_slice(&v.to_le_bytes());
    }
    fs::write(path, b).unwrap_or_else(|e| panic!("写不了 {}: {}", path, e));
}

/// 读 .npy（只支持 <f8 一维）。
pub fn read_npy_f64(path: &str) -> Vec<f64> {
    let b = fs::read(path).unwrap_or_else(|e| panic!("读不到 {}: {}", path, e));
    let hl = u16::from_le_bytes([b[8], b[9]]) as usize;
    let st = 10 + hl;
    let n = (b.len() - st) / 8;
    let mut o = Vec::with_capacity(n);
    for i in 0..n {
        let q = st + i * 8;
        let mut a = [0u8; 8];
        a.copy_from_slice(&b[q..q + 8]);
        o.push(f64::from_le_bytes(a));
    }
    o
}

/// 读任意声道数的 S24_3LE 裸录音，返回每声道一份。
pub fn read_raw_all(path: &str, nch: usize) -> Vec<Vec<f64>> {
    let b = fs::read(path).unwrap_or_else(|e| panic!("读不到 {}: {}", path, e));
    let n = b.len() / (3 * nch);
    let mut out = vec![Vec::with_capacity(n); nch];
    for i in 0..n {
        for c in 0..nch {
            let q = (i * nch + c) * 3;
            let v = (b[q] as i32) | ((b[q + 1] as i32) << 8) | ((b[q + 2] as i32) << 16);
            let s = if v >= 8_388_608 { v - 16_777_216 } else { v };
            out[c].push(s as f64 / 8_388_608.0);
        }
    }
    out
}

/// 读 UMIK-1 原始录音（S24_3LE、2 通道、48 kHz），取左声道。
pub fn read_umik_mono(path: &str) -> Vec<f64> {
    let b = fs::read(path).unwrap_or_else(|e| panic!("读不到 {}: {}", path, e));
    let n = b.len() / 6;
    let mut o = Vec::with_capacity(n);
    for i in 0..n {
        let q = i * 6;
        let v = (b[q] as i32) | ((b[q + 1] as i32) << 8) | ((b[q + 2] as i32) << 16);
        let s = if v >= 8_388_608 { v - 16_777_216 } else { v };
        o.push(s as f64 / 8_388_608.0);
    }
    o
}
