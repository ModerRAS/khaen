//! 纯 Rust SVG 折线图：无外部依赖、无时间戳 → 同输入输出逐字节确定。
//!
//! 特性：
//! - 线性 / 对数 x 轴（对数轴用 10 / 100 / 1k / 10k 风格刻度；`x <= 0` 的点忽略）；
//! - 自适应或显式 x/y 范围（y 自适应：最小/最大留 8% 边距；空数据给 (0, 1)；常数序列给 ±8% 或 ±1）；
//! - 浅灰网格、坐标轴与刻度标签、标题、x/y 轴标签、图下方图例（含虚线样式）；
//! - 每条非空 series 一条 `<polyline>`，用 `<clipPath>` 裁剪到绘图区；NaN/Inf 点跳过（相邻有效点相连）；
//!   x 非单调按输入顺序连线；
//! - 超长序列抽稀：按索引分桶，每桶保留首/尾与 min/max y（保峰），总数 ≤ `2 × plot_w` 且 ≤ 2000；
//! - 空 series / 全 NaN / 单点 / 常数序列均输出合法 SVG 且不 panic。
//!
//! 输出为 UTF-8 字符串；`write_svg` 自动创建父目录。

use std::fs;
use std::path::Path;

/// 折线图的一条数据序列。
#[derive(Clone, Debug)]
pub struct Series {
    /// 图例文本。
    pub label: String,
    /// x 数据（与 `y` 按索引对应；允许非单调；NaN/Inf 点跳过）。
    pub x: Vec<f64>,
    /// y 数据（NaN/Inf 点跳过）。
    pub y: Vec<f64>,
    /// 线条颜色（CSS 颜色字符串，如 `#1f77b4`）。
    pub color: String,
    /// 是否虚线（`stroke-dasharray="6 4"`）。
    pub dashed: bool,
}

impl Series {
    /// 实线序列。
    pub fn new(
        label: impl Into<String>,
        x: Vec<f64>,
        y: Vec<f64>,
        color: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            x,
            y,
            color: color.into(),
            dashed: false,
        }
    }

    /// 虚线序列（常用于目标/参考曲线）。
    pub fn dashed(
        label: impl Into<String>,
        x: Vec<f64>,
        y: Vec<f64>,
        color: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            x,
            y,
            color: color.into(),
            dashed: true,
        }
    }
}

/// 折线图选项。
#[derive(Clone, Debug)]
pub struct PlotOptions {
    /// 画布宽度（px，默认 960；过小时按 160 下限处理）。
    pub width: usize,
    /// 画布高度（px，默认 420；过小时按 120 下限处理）。
    pub height: usize,
    /// x 轴是否取 log10（true 时 `x <= 0` 的点忽略；`x_range` 仍以数据单位给出）。
    pub x_log: bool,
    /// 显式 x 范围（数据单位；对数轴要求两端 > 0）；None = 自适应。
    pub x_range: Option<(f64, f64)>,
    /// 显式 y 范围；None = 自适应（含 8% 边距；空数据给 (0, 1)）。
    pub y_range: Option<(f64, f64)>,
    /// x 轴目标刻度数（默认 8；对数轴按十倍频程取刻度，忽略该值）。
    pub x_ticks: usize,
    /// y 轴目标刻度数（默认 6）。
    pub y_ticks: usize,
}

impl Default for PlotOptions {
    fn default() -> Self {
        Self {
            width: 960,
            height: 420,
            x_log: false,
            x_range: None,
            y_range: None,
            x_ticks: 8,
            y_ticks: 6,
        }
    }
}

// ---------------------------------------------------------------------------
// 文本转义
// ---------------------------------------------------------------------------

fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn is_finite(v: f64) -> bool {
    v.is_finite()
}

// ---------------------------------------------------------------------------
// 刻度与数值格式
// ---------------------------------------------------------------------------

/// “好看”的步长：1 / 2 / 2.5 / 5 × 10^k，使刻度数接近 `target`。
fn nice_step(span: f64, target: usize) -> f64 {
    let target = target.max(2) as f64;
    let raw = span / target;
    if !(raw > 0.0) || !raw.is_finite() {
        return 1.0;
    }
    let mag = 10f64.powf(raw.log10().floor());
    let norm = raw / mag;
    let cand = [1.0f64, 2.0, 2.5, 5.0, 10.0];
    let mut step = 10.0 * mag;
    for &c in &cand {
        if c >= norm - 1e-12 {
            step = c * mag;
            break;
        }
    }
    step
}

/// 线性轴刻度：落在 `[lo, hi]` 内的步长整数倍（含 0，去掉 −0）。
fn nice_ticks(lo: f64, hi: f64, target: usize) -> Vec<f64> {
    let span = hi - lo;
    if !(span > 0.0) || !span.is_finite() {
        return vec![lo];
    }
    let step = nice_step(span, target);
    let k0 = (lo / step).ceil() as i64;
    let k1 = (hi / step).floor() as i64;
    let mut out = Vec::new();
    if k1 >= k0 && (k1 - k0) <= 200 {
        for k in k0..=k1 {
            let mut v = k as f64 * step;
            if v.abs() < step * 1e-9 {
                v = 0.0;
            }
            out.push(v);
        }
    }
    if out.is_empty() {
        out.push(lo);
        if hi > lo {
            out.push(hi);
        }
    }
    out
}

/// 由步长决定小数位数（使标签不出现浮点噪声）。
fn tick_decimals(step: f64) -> usize {
    let mut d = 0usize;
    let mut s = step.abs();
    if !(s > 0.0) || !s.is_finite() {
        return 0;
    }
    while d < 8 && (s - s.round()).abs() > 1e-9 {
        s *= 10.0;
        d += 1;
    }
    d
}

/// 线性刻度标签（按步长自适应小数位；极大/极小值用科学计数）。
fn fmt_linear_tick(v: f64, step: f64) -> String {
    let mut v = v;
    if step > 0.0 && v.abs() < step * 1e-9 {
        v = 0.0;
    }
    if v != 0.0 && (v.abs() >= 1e7 || v.abs() < 1e-5) {
        return format!("{v:.2e}");
    }
    let d = tick_decimals(step);
    let s = format!("{:.*}", d, v);
    if s.starts_with("-0") && s[1..].chars().all(|c| c == '0' || c == '.') {
        s[1..].to_string()
    } else {
        s
    }
}

/// 去掉末尾 0 的短数值表示。
fn trim_num(x: f64) -> String {
    let s = format!("{x:.6}");
    let t = s.trim_end_matches('0').trim_end_matches('.');
    if t == "-0" || t.is_empty() {
        "0".to_string()
    } else {
        t.to_string()
    }
}

/// 对数轴标签：10 → "10"，100 → "100"，1000 → "1k"，10000 → "10k"，0.1 → "0.1"。
fn fmt_log_label(v: f64) -> String {
    let av = v.abs();
    if av >= 1e9 {
        return format!("{}G", trim_num(v / 1e9));
    }
    if av >= 1e6 {
        return format!("{}M", trim_num(v / 1e6));
    }
    if av >= 1e3 {
        return format!("{}k", trim_num(v / 1e3));
    }
    trim_num(v)
}

/// 对数轴刻度（返回 log10 坐标）：优先十倍频程（10^k），不足 2 个时补充 2×/5×10^k。
fn log_ticks(x0: f64, x1: f64) -> Vec<f64> {
    if !(x1 > x0) || !x0.is_finite() || !x1.is_finite() {
        return vec![0.5 * (x0 + x1)];
    }
    let k0 = (x0 - 1e-9).ceil() as i32;
    let k1 = (x1 + 1e-9).floor() as i32;
    let mut out: Vec<f64> = Vec::new();
    if k1 >= k0 {
        let count = (k1 - k0 + 1) as usize;
        let stride = if count > 24 { (count / 12).max(1) } else { 1 };
        let mut k = k0;
        while k <= k1 {
            let t = k as f64;
            if t >= x0 - 1e-9 && t <= x1 + 1e-9 {
                out.push(t);
            }
            k += stride as i32;
        }
    }
    if out.len() < 2 {
        // 范围不足一个十倍频程：补充 2×/5×10^k，仍按 log10 排序。
        for k in (k0 - 1)..=(k1 + 1) {
            let base = 10f64.powi(k);
            for &m in &[2.0f64, 5.0] {
                let val = m * base;
                if val > 0.0 {
                    let t = val.log10();
                    if t >= x0 - 1e-9 && t <= x1 + 1e-9 && !out.iter().any(|v| (v - t).abs() < 1e-9)
                    {
                        out.push(t);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    }
    if out.is_empty() {
        out.push(0.5 * (x0 + x1));
    }
    out
}

// ---------------------------------------------------------------------------
// 范围与抽稀
// ---------------------------------------------------------------------------

const X_PAD_FRAC: f64 = 0.03;
const Y_PAD_FRAC: f64 = 0.08;

/// 自动范围：空数据回退 `empty`；单点/常数给 ±8%（或 ±1）；否则留 `pad_frac` 边距。
fn auto_range(vals: &[f64], pad_frac: f64, empty: (f64, f64)) -> (f64, f64) {
    let mut mn = f64::INFINITY;
    let mut mx = f64::NEG_INFINITY;
    for &v in vals {
        if v.is_finite() {
            mn = mn.min(v);
            mx = mx.max(v);
        }
    }
    if !mn.is_finite() || !mx.is_finite() {
        return empty;
    }
    let span = mx - mn;
    if span <= 0.0 {
        if mn == 0.0 {
            (-1.0, 1.0)
        } else {
            let d = mn.abs() * pad_frac;
            (mn - d, mn + d)
        }
    } else {
        let pad = span * pad_frac;
        (mn - pad, mx + pad)
    }
}

/// 抽稀：按索引分桶，每桶保留首/尾与 min/max y（保峰），保持输入顺序。
/// 输入点数 ≤ cap 时原样返回；否则输出点数 ≤ cap + 4。
fn downsample_indices(points: &[(f64, f64)], cap: usize) -> Vec<usize> {
    let n = points.len();
    let cap = cap.max(2);
    if n <= cap {
        return (0..n).collect();
    }
    let buckets = ((cap / 2).max(1)).min(n);
    let mut out: Vec<usize> = Vec::with_capacity(cap + 4);
    for b in 0..buckets {
        let start = b * n / buckets;
        let end = (((b + 1) * n / buckets).max(start + 1)).min(n);
        if start >= end {
            continue;
        }
        let mut imin = start;
        let mut imax = start;
        for i in (start + 1)..end {
            if points[i].1 < points[imin].1 {
                imin = i;
            }
            if points[i].1 > points[imax].1 {
                imax = i;
            }
        }
        let mut cand = [imin, imax, start, end - 1];
        cand.sort_unstable();
        let mut last: Option<usize> = None;
        for idx in cand {
            if last != Some(idx) {
                out.push(idx);
                last = Some(idx);
            }
        }
    }
    out
}

/// 估算文本宽度（px）：ASCII 约 0.58em，非 ASCII（中文等）约 0.98em。
fn text_width(s: &str, font_size: f64) -> f64 {
    s.chars()
        .map(|c| {
            if c.is_ascii() {
                font_size * 0.58
            } else {
                font_size * 0.98
            }
        })
        .sum()
}

// ---------------------------------------------------------------------------
// 主入口
// ---------------------------------------------------------------------------

/// 生成完整 SVG 字符串（确定性：同输入 → 逐字节相同输出；无时间戳/随机 id）。
///
/// - 画布白底；标题；绘图区边框；浅灰网格；x/y 刻度与标签；xlabel/ylabel；图下方图例。
/// - 每条有有效数据的 series 输出一条 `<polyline>`（`clip-path` 裁剪到绘图区）；
///   NaN/Inf 点跳过（相邻有效点相连）；x 非单调时按输入顺序连线。
/// - y 范围：`opts.y_range` 合法时直接使用；否则自适应（数据 min/max 留 8% 边距；空数据 (0,1)；
///   常数序列 ±8% 或 ±1）。x 范围同理，留 3% 边距。
/// - 对数 x 轴：`x <= 0` 的点忽略；刻度按十倍频程（10/100/1k/10k…）。
/// - 抽稀：有效点数超过 `2×plot_w`（上限 2000）时按索引分桶保留每桶首/尾与 min/max y，保峰且保序。
pub fn line_plot_svg(
    title: &str,
    xlabel: &str,
    ylabel: &str,
    series: &[Series],
    opts: &PlotOptions,
) -> String {
    let w = opts.width.max(160) as f64;
    let h = opts.height.max(120) as f64;
    let width_attr = w as usize;
    let height_attr = h as usize;

    // ---- 布局 ----
    let left = (w * 0.30).clamp(34.0, 72.0);
    let right = (w * 0.08).clamp(10.0, 22.0);
    let plot_top = 40.0f64;
    let plot_left = left;
    let plot_right = (w - right).max(plot_left + 40.0);
    let plot_w = (plot_right - plot_left).max(10.0);
    let avail_w = plot_w;

    // 图例排布（底部，自动换行）。
    let legend_font = 12.0f64;
    let mut legend_rows: Vec<Vec<(usize, f64)>> = Vec::new();
    {
        let mut row: Vec<(usize, f64)> = Vec::new();
        let mut cur = 0.0f64;
        for (i, s) in series.iter().enumerate() {
            let tw = text_width(&s.label, legend_font);
            let iw = 26.0 + 6.0 + tw + 18.0;
            if !row.is_empty() && cur + iw > avail_w {
                legend_rows.push(std::mem::take(&mut row));
                cur = 0.0;
            }
            row.push((i, iw));
            cur += iw;
        }
        if !row.is_empty() {
            legend_rows.push(row);
        }
    }
    let row_h = 20.0f64;
    let legend_h = if legend_rows.is_empty() {
        0.0
    } else {
        10.0 + row_h * legend_rows.len() as f64
    };
    let bottom_pad = 10.0f64;
    let legend_top = h - bottom_pad - legend_h;
    let mut plot_bottom = legend_top - 46.0;
    if plot_bottom < plot_top + 30.0 {
        plot_bottom = plot_top + 30.0;
    }
    let plot_h = (plot_bottom - plot_top).max(10.0);

    // ---- 数据预处理（跳过 NaN/Inf；对数轴跳过 x <= 0）----
    let mut valid: Vec<Vec<(f64, f64)>> = Vec::with_capacity(series.len());
    let mut all_x: Vec<f64> = Vec::new();
    let mut all_y: Vec<f64> = Vec::new();
    for s in series {
        let n = s.x.len().min(s.y.len());
        let mut pts: Vec<(f64, f64)> = Vec::with_capacity(n);
        for i in 0..n {
            let x = s.x[i];
            let y = s.y[i];
            if !is_finite(x) || !is_finite(y) {
                continue;
            }
            let tx = if opts.x_log {
                if x > 0.0 {
                    x.log10()
                } else {
                    continue;
                }
            } else {
                x
            };
            if !is_finite(tx) {
                continue;
            }
            pts.push((tx, y));
            all_x.push(tx);
            all_y.push(y);
        }
        valid.push(pts);
    }

    // ---- x 范围（内部为变换后坐标：log 轴为 log10）----
    let empty_x = if opts.x_log { (-1.0, 1.0) } else { (0.0, 1.0) };
    let x_auto = auto_range(&all_x, X_PAD_FRAC, empty_x);
    let (x0, x1) = match opts.x_range {
        Some((a, b)) => {
            let tr = if opts.x_log {
                if a > 0.0 && b > 0.0 {
                    Some((a.log10(), b.log10()))
                } else {
                    None
                }
            } else {
                Some((a, b))
            };
            match tr {
                Some((ta, tb)) if ta.is_finite() && tb.is_finite() && tb > ta => (ta, tb),
                _ => x_auto,
            }
        }
        None => x_auto,
    };
    let (x0, x1) = if x1 > x0 && x0.is_finite() && x1.is_finite() {
        (x0, x1)
    } else {
        (0.0, 1.0)
    };

    // ---- y 范围：优先取绘图区内的点；若无则退回全部有效点 ----
    let mut in_x_y: Vec<f64> = Vec::new();
    let eps_x = (x1 - x0) * 1e-9;
    for pts in &valid {
        for &(tx, y) in pts {
            if tx >= x0 - eps_x && tx <= x1 + eps_x {
                in_x_y.push(y);
            }
        }
    }
    let y_vals = if in_x_y.is_empty() { &all_y } else { &in_x_y };
    let y_auto = auto_range(y_vals, Y_PAD_FRAC, (0.0, 1.0));
    let (y0, y1) = match opts.y_range {
        Some((a, b)) if a.is_finite() && b.is_finite() && b > a => (a, b),
        _ => y_auto,
    };
    let (y0, y1) = if y1 > y0 && y0.is_finite() && y1.is_finite() {
        (y0, y1)
    } else {
        (0.0, 1.0)
    };

    // ---- 映射（y 轴向下）----
    let map_x = |tx: f64| -> f64 { plot_left + (tx - x0) / (x1 - x0) * plot_w };
    let map_y = |y: f64| -> f64 { plot_bottom - (y - y0) / (y1 - y0) * plot_h };
    let clamp_x =
        |px: f64| -> f64 { px.clamp(plot_left - 4.0 * plot_w, plot_right + 4.0 * plot_w) };
    let clamp_y =
        |py: f64| -> f64 { py.clamp(plot_top - 4.0 * plot_h, plot_bottom + 4.0 * plot_h) };

    // ---- 刻度 ----
    let xtick_pairs: Vec<(f64, String)> = if opts.x_log {
        log_ticks(x0, x1)
            .into_iter()
            .map(|t| (t, fmt_log_label(10f64.powf(t))))
            .collect()
    } else {
        let step = nice_step(x1 - x0, opts.x_ticks.max(2));
        nice_ticks(x0, x1, opts.x_ticks.max(2))
            .into_iter()
            .map(|v| (v, fmt_linear_tick(v, step)))
            .collect()
    };
    let ystep = nice_step(y1 - y0, opts.y_ticks.max(2));
    let yticks: Vec<(f64, String)> = nice_ticks(y0, y1, opts.y_ticks.max(2))
        .into_iter()
        .map(|v| (v, fmt_linear_tick(v, ystep)))
        .collect();

    // ---- 输出 ----
    let mut out = String::with_capacity(4096 + 96 * series.len());
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width_attr}\" height=\"{height_attr}\" viewBox=\"0 0 {width_attr} {height_attr}\" font-family=\"'Segoe UI', 'Microsoft YaHei', 'PingFang SC', 'Noto Sans CJK SC', Arial, sans-serif\">\n"
    ));
    // 白底
    out.push_str(&format!(
        "<rect x=\"0\" y=\"0\" width=\"{w:.0}\" height=\"{h:.0}\" fill=\"#ffffff\"/>\n"
    ));
    // 裁剪定义
    out.push_str(&format!(
        "<defs><clipPath id=\"plot-clip\"><rect x=\"{plot_left:.2}\" y=\"{plot_top:.2}\" width=\"{plot_w:.2}\" height=\"{plot_h:.2}\"/></clipPath></defs>\n"
    ));
    // 标题
    if !title.is_empty() {
        let cx = w / 2.0;
        out.push_str(&format!(
            "<text x=\"{cx:.2}\" y=\"24\" text-anchor=\"middle\" font-size=\"16\" font-weight=\"600\" fill=\"#111827\">{}</text>\n",
            escape_text(title)
        ));
    }
    // 绘图区底色 + 边框
    out.push_str(&format!(
        "<rect x=\"{plot_left:.2}\" y=\"{plot_top:.2}\" width=\"{plot_w:.2}\" height=\"{plot_h:.2}\" fill=\"#ffffff\" stroke=\"#9ca3af\" stroke-width=\"1\"/>\n"
    ));
    // 网格
    for (t, _) in &xtick_pairs {
        let px = map_x(*t);
        if px >= plot_left - 0.01 && px <= plot_right + 0.01 {
            out.push_str(&format!(
                "<line x1=\"{px:.2}\" y1=\"{plot_top:.2}\" x2=\"{px:.2}\" y2=\"{plot_bottom:.2}\" stroke=\"#e5e7eb\" stroke-width=\"1\"/>\n"
            ));
        }
    }
    for (t, _) in &yticks {
        let py = map_y(*t);
        if py >= plot_top - 0.01 && py <= plot_bottom + 0.01 {
            out.push_str(&format!(
                "<line x1=\"{plot_left:.2}\" y1=\"{py:.2}\" x2=\"{plot_right:.2}\" y2=\"{py:.2}\" stroke=\"#e5e7eb\" stroke-width=\"1\"/>\n"
            ));
        }
    }
    // x 刻度 + 标签
    let ty_x = plot_bottom + 17.0;
    for (t, label) in &xtick_pairs {
        let px = map_x(*t);
        if px < plot_left - 0.5 || px > plot_right + 0.5 {
            continue;
        }
        out.push_str(&format!(
            "<line x1=\"{px:.2}\" y1=\"{plot_bottom:.2}\" x2=\"{px:.2}\" y2=\"{:.2}\" stroke=\"#6b7280\" stroke-width=\"1\"/>\n",
            plot_bottom + 4.0
        ));
        out.push_str(&format!(
            "<text x=\"{px:.2}\" y=\"{ty_x:.2}\" text-anchor=\"middle\" font-size=\"11\" fill=\"#4b5563\">{}</text>\n",
            escape_text(label)
        ));
    }
    // y 刻度 + 标签
    let tx_y = plot_left - 8.0;
    for (t, label) in &yticks {
        let py = map_y(*t);
        if py < plot_top - 0.5 || py > plot_bottom + 0.5 {
            continue;
        }
        out.push_str(&format!(
            "<line x1=\"{:.2}\" y1=\"{py:.2}\" x2=\"{plot_left:.2}\" y2=\"{py:.2}\" stroke=\"#6b7280\" stroke-width=\"1\"/>\n",
            plot_left - 4.0
        ));
        out.push_str(&format!(
            "<text x=\"{tx_y:.2}\" y=\"{:.2}\" text-anchor=\"end\" font-size=\"11\" fill=\"#4b5563\">{}</text>\n",
            py + 4.0,
            escape_text(label)
        ));
    }
    // 轴标签
    if !xlabel.is_empty() {
        out.push_str(&format!(
            "<text x=\"{:.2}\" y=\"{:.2}\" text-anchor=\"middle\" font-size=\"13\" fill=\"#374151\">{}</text>\n",
            plot_left + plot_w / 2.0,
            plot_bottom + 36.0,
            escape_text(xlabel)
        ));
    }
    if !ylabel.is_empty() {
        let ylx = if left >= 56.0 { 16.0 } else { 9.0 };
        let cy = plot_top + plot_h / 2.0;
        out.push_str(&format!(
            "<text x=\"{ylx:.2}\" y=\"{cy:.2}\" transform=\"rotate(-90 {ylx:.2} {cy:.2})\" text-anchor=\"middle\" font-size=\"13\" fill=\"#374151\">{}</text>\n",
            escape_text(ylabel)
        ));
    }

    // ---- 数据折线 ----
    let cap = ((plot_w * 2.0).ceil() as usize).clamp(64, 2000);
    for (si, s) in series.iter().enumerate() {
        let pts = &valid[si];
        if pts.is_empty() {
            continue;
        }
        let idx = downsample_indices(pts, cap);
        let mut points = String::with_capacity(idx.len() * 14);
        for (j, &i) in idx.iter().enumerate() {
            let (tx, y) = pts[i];
            let px = clamp_x(map_x(tx));
            let py = clamp_y(map_y(y));
            if j > 0 {
                points.push(' ');
            }
            points.push_str(&format!("{px:.2},{py:.2}"));
        }
        let color = escape_attr(&s.color);
        let dash = if s.dashed {
            " stroke-dasharray=\"6 4\""
        } else {
            ""
        };
        out.push_str(&format!(
            "<polyline fill=\"none\" stroke=\"{color}\" stroke-width=\"1.8\" stroke-linejoin=\"round\" stroke-linecap=\"round\"{dash} clip-path=\"url(#plot-clip)\" points=\"{points}\"/>\n"
        ));
    }

    // ---- 图例（底部）----
    for (ri, row) in legend_rows.iter().enumerate() {
        let row_y = legend_top + 16.0 + ri as f64 * row_h;
        let ly = row_y - 4.0;
        let mut x = plot_left;
        for &(si, iw) in row {
            let s = &series[si];
            let color = escape_attr(&s.color);
            let dash = if s.dashed {
                " stroke-dasharray=\"6 4\""
            } else {
                ""
            };
            out.push_str(&format!(
                "<line x1=\"{x:.2}\" y1=\"{ly:.2}\" x2=\"{:.2}\" y2=\"{ly:.2}\" stroke=\"{color}\" stroke-width=\"2\"{dash}/>\n",
                x + 26.0
            ));
            let lx = x + 32.0;
            out.push_str(&format!(
                "<text x=\"{lx:.2}\" y=\"{row_y:.2}\" font-size=\"{legend_font}\" fill=\"#1f2937\">{}</text>\n",
                escape_text(&s.label)
            ));
            x += iw;
        }
    }

    out.push_str("</svg>\n");
    out
}

/// 写 SVG 文件（UTF-8；自动创建父目录）。
pub fn write_svg(path: &Path, svg: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, svg)
}

// ---------------------------------------------------------------------------
// 单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn get_attr(s: &str, key: &str) -> f64 {
        let k = format!("{key}=\"");
        let i = s.find(&k).unwrap_or_else(|| panic!("attr {key} not found")) + k.len();
        let j = s[i..].find('\"').unwrap() + i;
        s[i..j]
            .parse::<f64>()
            .unwrap_or_else(|_| panic!("attr {key} not numeric: {}", &s[i..j]))
    }

    fn polyline_count(svg: &str) -> usize {
        svg.matches("<polyline").count()
    }

    /// 解析第一条 polyline 的点（保留字符串顺序）。
    fn first_polyline_points(svg: &str) -> Vec<(f64, f64)> {
        let start = svg.find("<polyline").expect("polyline");
        let p = &svg[start..];
        let ps = p.find("points=\"").expect("points attr") + "points=\"".len();
        let pe = p[ps..].find('\"').expect("points end") + ps;
        let body = &p[ps..pe];
        body.split_whitespace()
            .map(|pair| {
                let mut it = pair.split(',');
                let x = it.next().unwrap().parse::<f64>().unwrap();
                let y = it.next().unwrap().parse::<f64>().unwrap();
                (x, y)
            })
            .collect()
    }

    fn clip_rect(svg: &str) -> (f64, f64, f64, f64) {
        let cp = svg.find("<clipPath id=\"plot-clip\"").expect("clipPath");
        let seg = &svg[cp..];
        let x = get_attr(seg, "x");
        let y = get_attr(seg, "y");
        let w = get_attr(seg, "width");
        let h = get_attr(seg, "height");
        (x, y, w, h)
    }

    fn sample_log_data() -> (Vec<f64>, Vec<f64>, Vec<f64>) {
        let x: Vec<f64> = (0..200)
            .map(|i| 20.0 * 1000f64.powf(i as f64 / 199.0))
            .collect();
        // y 取约 −5…+7 范围（避免 y 刻度出现 10，从而让下面“x 无 10 Hz 刻度”的断言无歧义）
        let y1: Vec<f64> = x.iter().map(|f| 3.0 * (f / 100.0).log10()).collect();
        let y2: Vec<f64> = x.iter().map(|f| -2.0 * (f / 100.0).log10()).collect();
        (x, y1, y2)
    }

    #[test]
    fn basic_svg_structure_log_axis_legend_and_determinism() {
        let (x, y1, y2) = sample_log_data();
        let series = vec![
            Series::new("目标（0 dB）", x.clone(), y1, "#111111"),
            Series::dashed("基线 <未校准>", x.clone(), y2, "#1f77b4"),
        ];
        let opts = PlotOptions {
            width: 960,
            height: 420,
            x_log: true,
            x_range: Some((20.0, 20000.0)),
            y_range: None,
            x_ticks: 8,
            y_ticks: 6,
        };
        let svg = line_plot_svg(
            "频率响应 <测试>",
            "Frequency (Hz)",
            "Magnitude (dB)",
            &series,
            &opts,
        );
        // 基本合法性
        assert!(svg.starts_with("<?xml"), "应含 XML 声明");
        assert!(svg.contains("<svg "));
        assert!(svg.contains("xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(svg.contains("width=\"960\""));
        assert!(svg.contains("height=\"420\""));
        assert!(svg.contains("viewBox=\"0 0 960 420\""));
        assert!(svg.trim_end().ends_with("</svg>"));
        // 白底
        assert!(svg.contains("fill=\"#ffffff\""));
        // 标题/轴标签（XML 转义）
        assert!(svg.contains("频率响应 &lt;测试&gt;"), "标题未转义/缺失");
        assert!(svg.contains("Frequency (Hz)"), "xlabel 缺失");
        assert!(svg.contains("Magnitude (dB)"), "ylabel 缺失");
        // 图例（含转义与虚线样式）
        assert!(svg.contains(">目标（0 dB）</text>"), "图例 label1 缺失");
        assert!(
            svg.contains(">基线 &lt;未校准&gt;</text>"),
            "图例 label2 未转义/缺失"
        );
        // 每条 series 一条 polyline，且都裁剪到绘图区
        assert_eq!(polyline_count(&svg), 2, "polyline 数应等于 series 数");
        assert!(svg.contains("<clipPath id=\"plot-clip\">"));
        assert_eq!(svg.matches("clip-path=\"url(#plot-clip)\"").count(), 2);
        // 虚线：series 线 + 图例线 → 至少 2 处
        assert!(
            svg.matches("stroke-dasharray=\"6 4\"").count() >= 2,
            "虚线样式缺失"
        );
        // 浅灰网格 + 边框
        assert!(svg.contains("stroke=\"#e5e7eb\""), "网格缺失");
        assert!(svg.matches("<line ").count() >= 5, "网格/刻度线过少");
        // 对数轴刻度：10/100/1k/10k 风格（x 范围 20–20k：十倍频程 100、1k、10k）
        assert!(svg.contains(">100</text>"), "缺少 100 刻度");
        assert!(svg.contains(">1k</text>"), "缺少 1k 刻度");
        assert!(svg.contains(">10k</text>"), "缺少 10k 刻度");
        assert!(!svg.contains(">10</text>"), "10 Hz 在范围外不应作为刻度");
        // 无 NaN/Inf 数值
        assert!(
            !svg.contains("NaN")
                && !svg.contains("nan")
                && !svg.contains("Inf")
                && !svg.contains("inf")
        );
        // 确定性：同输入 → 相同字符串
        let svg2 = line_plot_svg(
            "频率响应 <测试>",
            "Frequency (Hz)",
            "Magnitude (dB)",
            &series,
            &opts,
        );
        assert_eq!(svg, svg2, "同输入输出应逐字节相同");
        // 显式 y 范围生效：[-20, 10] → 刻度含 -20 与 10
        let opts_y = PlotOptions {
            y_range: Some((-20.0, 10.0)),
            ..opts.clone()
        };
        let svgy = line_plot_svg("t", "x", "y", &series, &opts_y);
        assert!(svgy.contains(">-20</text>"), "y 刻度 -20 缺失");
        assert!(svgy.contains(">10</text>"), "y 刻度 10 缺失");
    }

    #[test]
    fn linear_axis_ticks_and_auto_ranges() {
        let x = vec![0.0, 1.0, 2.0, 3.0, 4.0];
        let y = vec![0.0, 1.0, 4.0, 9.0, 16.0];
        let series = vec![Series::new("quadratic", x, y, "#2ca02c")];
        let svg = line_plot_svg(
            "Quadratic",
            "t (s)",
            "value",
            &series,
            &PlotOptions::default(),
        );
        assert!(svg.contains("<svg "));
        assert_eq!(polyline_count(&svg), 1);
        assert!(!svg.contains("NaN") && !svg.contains("inf") && !svg.contains("Inf"));
        // x 自适应（0..4，留 3% 边距）→ 刻度 0..4
        for lab in [
            ">0</text>",
            ">1</text>",
            ">2</text>",
            ">3</text>",
            ">4</text>",
        ] {
            assert!(svg.contains(lab), "x 刻度 {lab} 缺失");
        }
        // y 自适应（0..16，留 8% 边距）→ 步长 5 → 0,5,10,15
        for lab in [">5</text>", ">10</text>", ">15</text>"] {
            assert!(svg.contains(lab), "y 刻度 {lab} 缺失");
        }
        // 显式 y_range (0, 10)：步长 2 → 含 10；不再含 15
        let opts = PlotOptions {
            y_range: Some((0.0, 10.0)),
            ..PlotOptions::default()
        };
        let svg2 = line_plot_svg("Quadratic", "t (s)", "value", &series, &opts);
        assert!(svg2.contains(">10</text>"));
        assert!(!svg2.contains(">15</text>"));
        // 数据点落在绘图区内（首/尾点被保留，连接成折线）
        let pts = first_polyline_points(&svg);
        assert_eq!(pts.len(), 5);
        let (rx, ry, rw, rh) = clip_rect(&svg);
        for &(px, py) in &pts {
            assert!(px >= rx - 0.2 && px <= rx + rw + 0.2, "px {px} 超出绘图区");
            assert!(py >= ry - 0.2 && py <= ry + rh + 0.2, "py {py} 超出绘图区");
        }
        // 单调 x 数据 → 折线 x 单调递增；y 反转（y 轴向下）→ 最大值在上方
        assert!(pts.windows(2).all(|w| w[1].0 > w[0].0));
        assert!(pts[4].1 < pts[0].1);
    }

    #[test]
    fn log_axis_skips_nonpositive_and_handles_empty_nan_single_and_constant() {
        // x <= 0 的点在对数轴忽略，不 panic
        let x = vec![-10.0, -1.0, 0.0, 1.0, 10.0, 100.0, 1000.0, 20000.0];
        let y = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let opts = PlotOptions {
            x_log: true,
            x_range: Some((20.0, 20000.0)),
            ..PlotOptions::default()
        };
        let svg = line_plot_svg(
            "log",
            "Hz",
            "dB",
            &[Series::new("s", x, y, "#000000")],
            &opts,
        );
        assert!(svg.contains("<svg "));
        assert_eq!(polyline_count(&svg), 1);
        assert!(!svg.contains("NaN") && !svg.contains("inf") && !svg.contains("Inf"));
        // 仅 x <= 0 的序列：没有 polyline，仍是合法 SVG
        let svg_bad = line_plot_svg(
            "log",
            "Hz",
            "dB",
            &[Series::new(
                "neg",
                vec![-5.0, 0.0, -1.0],
                vec![1.0, 2.0, 3.0],
                "#000000",
            )],
            &opts,
        );
        assert!(svg_bad.contains("<svg "));
        assert_eq!(polyline_count(&svg_bad), 0);
        assert!(!svg_bad.contains("NaN") && !svg_bad.contains("inf") && !svg_bad.contains("Inf"));

        // 空 series：不 panic，无 polyline，合法 SVG
        let svg_empty = line_plot_svg("空", "x", "y", &[], &PlotOptions::default());
        assert!(svg_empty.contains("<svg ") && svg_empty.trim_end().ends_with("</svg>"));
        assert_eq!(polyline_count(&svg_empty), 0);
        assert!(!svg_empty.contains("NaN") && !svg_empty.contains("inf"));

        // 全 NaN/Inf：无 polyline，y 范围回退 (0,1)，无 NaN 文本
        let all_bad = Series::new(
            "bad",
            vec![1.0, 2.0, 3.0, 4.0],
            vec![f64::NAN, f64::INFINITY, f64::NEG_INFINITY, f64::NAN],
            "#000000",
        );
        let svg_nan = line_plot_svg("nan", "x", "y", &[all_bad], &PlotOptions::default());
        assert_eq!(polyline_count(&svg_nan), 0);
        assert!(svg_nan.contains(">0</text>") || svg_nan.contains(">0.0</text>"));
        assert!(!svg_nan.contains("NaN") && !svg_nan.contains("inf") && !svg_nan.contains("Inf"));
        assert!(svg_nan.contains(">bad</text>"), "图例仍应显示 label");

        // 部分 NaN：有效点相连（跳过 NaN），仍是一条 polyline，无 NaN 文本
        let gaps = Series::new(
            "gaps",
            vec![0.0, 1.0, 2.0, 3.0, 4.0],
            vec![1.0, f64::NAN, 3.0, f64::INFINITY, 5.0],
            "#000000",
        );
        let svg_gap = line_plot_svg("gaps", "x", "y", &[gaps], &PlotOptions::default());
        assert_eq!(polyline_count(&svg_gap), 1);
        let pts = first_polyline_points(&svg_gap);
        assert_eq!(pts.len(), 3, "NaN/Inf 应被跳过，仅 3 个有效点");
        assert!(!svg_gap.contains("NaN") && !svg_gap.contains("inf") && !svg_gap.contains("Inf"));

        // 单点：合法 SVG、一条 polyline、有限坐标
        let single = Series::new("single", vec![1.0], vec![2.0], "#000000");
        let svg_single = line_plot_svg("single", "x", "y", &[single], &PlotOptions::default());
        assert!(svg_single.contains("<svg "));
        assert_eq!(polyline_count(&svg_single), 1);
        let pts = first_polyline_points(&svg_single);
        assert_eq!(pts.len(), 1);
        assert!(pts[0].0.is_finite() && pts[0].1.is_finite());
        let (rx, ry, rw, rh) = clip_rect(&svg_single);
        assert!(rw > 0.0 && rh > 0.0 && rx.is_finite() && ry.is_finite());
        assert!(pts[0].0 >= rx - 0.2 && pts[0].0 <= rx + rw + 0.2);
        assert!(pts[0].1 >= ry - 0.2 && pts[0].1 <= ry + rh + 0.2);

        // 常数序列 y=3：范围 ±8% → 2.76..3.24 → 刻度 2.8..3.2（含 3.0），不除零
        let c3 = Series::new("c3", vec![0.0, 1.0, 2.0], vec![3.0, 3.0, 3.0], "#000000");
        let svg_c3 = line_plot_svg("c3", "x", "y", &[c3], &PlotOptions::default());
        assert_eq!(polyline_count(&svg_c3), 1);
        assert!(svg_c3.contains(">3.0</text>"), "常数 3.0 应出现在 y 刻度");
        assert!(svg_c3.contains(">2.8</text>"), "常数 y 下界刻度 2.8 缺失");
        assert!(!svg_c3.contains("NaN") && !svg_c3.contains("inf"));
        let pts = first_polyline_points(&svg_c3);
        assert_eq!(pts.len(), 3);
        assert!(pts.iter().all(|p| p.0.is_finite() && p.1.is_finite()));

        // 常数序列 y=0：范围 (-1, 1) → 刻度含 0.0 与 1.0
        let c0 = Series::new("c0", vec![0.0, 1.0, 2.0], vec![0.0, 0.0, 0.0], "#000000");
        let svg_c0 = line_plot_svg("c0", "x", "y", &[c0], &PlotOptions::default());
        assert!(svg_c0.contains(">0.0</text>"), "y=0 常数序列的 0 刻度缺失");
        assert!(svg_c0.contains(">1.0</text>"), "y=0 常数序列的 1 刻度缺失");
        assert!(!svg_c0.contains("NaN") && !svg_c0.contains("inf"));

        // 常数 x：x 自动范围不除零
        let cx = Series::new("cx", vec![5.0, 5.0, 5.0], vec![1.0, 2.0, 3.0], "#000000");
        let svg_cx = line_plot_svg("cx", "x", "y", &[cx], &PlotOptions::default());
        let pts = first_polyline_points(&svg_cx);
        assert_eq!(pts.len(), 3);
        assert!(pts.iter().all(|p| p.0.is_finite() && p.1.is_finite()));
        // 非法显式 range / 非有限 range 回退自适应，不 panic / 不产生 NaN
        let weird = PlotOptions {
            x_range: Some((5.0, 5.0)),
            y_range: Some((f64::NAN, 1.0)),
            ..PlotOptions::default()
        };
        let wseries = Series::new("w", vec![1.0, 2.0], vec![3.0, 4.0], "#000000");
        let svg_w = line_plot_svg("weird", "x", "y", &[wseries], &weird);
        assert_eq!(polyline_count(&svg_w), 1);
        assert!(!svg_w.contains("NaN") && !svg_w.contains("inf") && !svg_w.contains("Inf"));
        // 对数轴显式 x_range 含 <= 0 → 回退自适应（跳过非正点）
        let bad_log = PlotOptions {
            x_log: true,
            x_range: Some((0.0, 100.0)),
            ..PlotOptions::default()
        };
        let blseries = Series::new("bl", vec![0.0, 10.0, 100.0], vec![1.0, 2.0, 3.0], "#000000");
        let svg_bl = line_plot_svg("bl", "Hz", "dB", &[blseries], &bad_log);
        assert_eq!(polyline_count(&svg_bl), 1);
        assert!(!svg_bl.contains("NaN") && !svg_bl.contains("inf") && !svg_bl.contains("Inf"));
    }

    #[test]
    fn downsampling_preserves_peaks_order_and_is_deterministic() {
        let n = 10_000usize;
        let x: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let mut y: Vec<f64> = (0..n).map(|i| (i as f64 * 0.01).sin()).collect();
        y[2500] = -40.0; // 深谷
        y[5000] = 40.0; // 尖峰
        let series = vec![Series::new("长序列", x, y, "#2ca02c")];
        let opts = PlotOptions {
            x_range: Some((0.0, 10000.0)),
            y_range: None,
            ..PlotOptions::default()
        };
        let svg = line_plot_svg("抽稀测试", "x", "y", &series, &opts);
        assert_eq!(polyline_count(&svg), 1);
        let pts = first_polyline_points(&svg);
        let n_pts = pts.len();
        // 抽稀生效：明显少于 10000，且不超过上限 2000
        assert!(n_pts < 5000, "抽稀后仍 {n_pts} 点");
        assert!(n_pts <= 2000, "抽稀后 {n_pts} 点超过上限 2000");
        assert!(n_pts >= 100, "抽稀后 {n_pts} 点过少（丢失形状）");
        // 保峰：spike/dip 极值点被保留，且 x 位置正确（映射自 clip 矩形）
        let (rx, ry, rw, rh) = clip_rect(&svg);
        // y 自适应：min=-40, max=40 → 8% 边距 → (-46.4, 46.4)
        let y_lo = -46.4f64;
        let y_hi = 46.4f64;
        let expect_py = |v: f64| ry + rh - (v - y_lo) / (y_hi - y_lo) * rh;
        let expect_px = |v: f64| rx + (v - 0.0) / 10000.0 * rw;
        // 最大数据值 40 → 最小像素 y
        let mut peak = pts[0];
        for p in &pts {
            if p.1 < peak.1 {
                peak = *p;
            }
        }
        assert!(
            (peak.1 - expect_py(40.0)).abs() < 0.05,
            "尖峰 y 像素 {:.2} 应 ≈ {:.2}（峰值未保留）",
            peak.1,
            expect_py(40.0)
        );
        assert!(
            (peak.0 - expect_px(5000.0)).abs() < 0.05,
            "尖峰 x 像素 {:.2} 应 ≈ {:.2}",
            peak.0,
            expect_px(5000.0)
        );
        // 最小数据值 -40 → 最大像素 y
        let mut dip = pts[0];
        for p in &pts {
            if p.1 > dip.1 {
                dip = *p;
            }
        }
        assert!(
            (dip.1 - expect_py(-40.0)).abs() < 0.05,
            "深谷 y 像素 {:.2} 应 ≈ {:.2}（谷值未保留）",
            dip.1,
            expect_py(-40.0)
        );
        assert!(
            (dip.0 - expect_px(2500.0)).abs() < 0.05,
            "深谷 x 像素 {:.2} 应 ≈ {:.2}",
            dip.0,
            expect_px(2500.0)
        );
        // 保序：x 单调不减（输入 x 递增）
        assert!(
            pts.windows(2).all(|w| w[1].0 >= w[0].0 - 1e-9),
            "抽稀后 x 顺序被破坏"
        );
        // 确定性：同输入两次输出逐字节相同
        let x2: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let mut y2: Vec<f64> = (0..n).map(|i| (i as f64 * 0.01).sin()).collect();
        y2[2500] = -40.0;
        y2[5000] = 40.0;
        let svg2 = line_plot_svg(
            "抽稀测试",
            "x",
            "y",
            &[Series::new("长序列", x2, y2, "#2ca02c")],
            &opts,
        );
        assert_eq!(svg, svg2);
        // 短序列不抽稀：点数保持不变
        let short = vec![Series::new(
            "short",
            (0..10).map(|i| i as f64).collect(),
            (0..10).map(|i| i as f64).collect(),
            "#000000",
        )];
        let svg_s = line_plot_svg("s", "x", "y", &short, &PlotOptions::default());
        assert_eq!(first_polyline_points(&svg_s).len(), 10);
    }

    #[test]
    fn write_svg_creates_parent_dirs_and_writes_utf8() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!(
            "khaen_dualrate_plot_test_{}_{}",
            std::process::id(),
            nonce
        ));
        let path = base.join("nested").join("deep").join("plot.svg");
        let svg = line_plot_svg(
            "写出测试",
            "频率 (Hz)",
            "幅度 (dB)",
            &[
                Series::new(
                    "目标",
                    vec![20.0, 100.0, 20000.0],
                    vec![0.0, 0.0, 0.0],
                    "#111111",
                ),
                Series::dashed(
                    "基线",
                    vec![20.0, 100.0, 20000.0],
                    vec![-3.0, 1.0, -6.0],
                    "#1f77b4",
                ),
            ],
            &PlotOptions {
                x_log: true,
                ..PlotOptions::default()
            },
        );
        write_svg(&path, &svg).expect("write_svg 应自动创建父目录");
        let meta = std::fs::metadata(&path).expect("文件应存在");
        assert!(meta.len() > 0, "写出文件非空");
        let back = std::fs::read_to_string(&path).expect("读回 UTF-8");
        assert_eq!(back, svg);
        assert!(back.contains("<svg ") && back.contains("写出测试"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
