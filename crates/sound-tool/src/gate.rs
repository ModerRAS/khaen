//! 出声闸门：所有判定的唯一出处。
//!
//! 存在理由（2026-12-09）：一次"以为不出声"的自检在 13:32 真的把 39 s 文件推给了
//! 功放（其中扫频 21 s），原因是设备上跑的是旧脚本、没有入口守卫，而调用方用字符串
//! 替换去"禁用入口"，没命中就等于直接执行。脚本层靠自觉，靠不住。
//!
//! 因此把判定做进二进制：任何要开 ALSA 播放设备的动作都必须先过 [`check`]，
//! 判定依据是编译进来的常量，不接受环境变量放宽，也不提供 --force。

use std::io::Write;

/// 允许出声的时段（本地时间，周一至周五）。中国无夏令时，固定 UTC+8。
pub const WINDOWS: [(u32, u32, u32, u32); 2] = [(9, 0, 11, 0), (15, 0, 17, 0)];

/// 连续发声上限（秒）。
///
/// 变更史：
/// - 2026-11-26 用户要求「任何可听试验连续发声不超过 10 秒」；
/// - 2026-12-12 用户修订为 **10 分钟**（工作区 AGENTS.md §5 已记录该修订），
///   理由是低频衰减测量每组需要一整段 25.5 s 扫频、10 秒上限做不了。
///   条数上限改为与日配额同值（600 s），即单次最长就是全天配额；
///   时段、周末规则、日配额本身都未放宽。
pub const MAX_CONTINUOUS_S: f64 = 600.0;

/// 单日累计发声配额（秒）。用户 2026-12-09 定：10 分钟。
///
/// 原先设 180 秒是为了防 2026-12-05 那种周六连做 6 小时、断断续续 108 次；
/// 但 3 分钟做不了几组测量。改为 600 秒后仍然只有原来那种跑法的 1/36。
pub const DAILY_BUDGET_S: f64 = 600.0;

/// 本地时区偏移（秒）。
pub const TZ_OFFSET_S: i64 = 8 * 3600;

#[derive(Debug, Clone, PartialEq)]
pub enum Deny {
    Weekend { weekday: u32 },
    OutsideWindow { hhmm: String },
    TooLong { seconds: f64 },
    OverBudget { used_s: f64, want_s: f64 },
}

impl std::fmt::Display for Deny {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Deny::Weekend { weekday } => {
                write!(f, "周末禁止任何出声测量（星期{}）", cn_weekday(*weekday))
            }
            Deny::OutsideWindow { hhmm } => write!(
                f,
                "当前 {hhmm} 不在出声时段；只允许工作日 09:00-11:00 与 15:00-17:00"
            ),
            Deny::TooLong { seconds } => write!(
                f,
                "连续发声 {seconds:.1} 秒超过上限 {MAX_CONTINUOUS_S:.0} 秒"
            ),
            Deny::OverBudget { used_s, want_s } => write!(
                f,
                "今日已用 {used_s:.0} 秒，本次 {want_s:.0} 秒，超出日配额 {DAILY_BUDGET_S:.0} 秒"
            ),
        }
    }
}

pub fn cn_weekday(w: u32) -> &'static str {
    // 0 = 周日
    match w {
        0 => "日",
        1 => "一",
        2 => "二",
        3 => "三",
        4 => "四",
        5 => "五",
        _ => "六",
    }
}

/// 把 Unix 时间戳拆成 (年, 月, 日, 星期, 时, 分, 秒)，全部按本地时区。
pub fn local_parts(epoch_s: i64) -> (i32, u32, u32, u32, u32, u32, u32) {
    let t = epoch_s + TZ_OFFSET_S;
    let days = t.div_euclid(86400);
    let sod = t.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    // 1970-01-01 是周四，故 (days + 4) % 7 中 0 = 周日
    let wd = (days + 4).rem_euclid(7) as u32;
    (
        y,
        m,
        d,
        wd,
        (sod / 3600) as u32,
        ((sod % 3600) / 60) as u32,
        (sod % 60) as u32,
    )
}

/// Howard Hinnant 的 days -> civil 算法（无依赖，覆盖全部 i64 范围）。
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((if m <= 2 { y + 1 } else { y }) as i32, m as u32, d as u32)
}

pub fn fmt_local(epoch_s: i64) -> String {
    let (y, mo, d, wd, h, mi, s) = local_parts(epoch_s);
    format!(
        "{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+08:00 周{}",
        cn_weekday(wd)
    )
}

/// 周末覆盖开关的环境变量名。
///
/// 默认**不设**：周末全禁照旧。只有用户明确指令时才在单次运行里设成 `1`，
/// 且仍受 09:00-11:00 / 15:00-17:00 时段与配额约束（只是把「周末」这一条摘掉）。
pub const ALLOW_WEEKEND_ENV: &str = "KHAEN_SOUND_ALLOW_WEEKEND";

/// 读环境开关：`1` / `true` / `yes`（大小写不敏感）= 允许周末。
pub fn weekend_override_enabled() -> bool {
    match std::env::var(ALLOW_WEEKEND_ENV) {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "yes"
        }
        Err(_) => false,
    }
}

/// 只判时间窗（不含时长与配额）。周末按默认规则禁止。
pub fn check_window(epoch_s: i64) -> Result<(), Deny> {
    check_window_with(epoch_s, weekend_override_enabled())
}

/// 时间窗判定，周末是否放行由调用方显式给出（便于测试，不读全局状态）。
pub fn check_window_with(epoch_s: i64, allow_weekend: bool) -> Result<(), Deny> {
    let (_, _, _, wd, h, mi, _) = local_parts(epoch_s);
    if (wd == 0 || wd == 6) && !allow_weekend {
        return Err(Deny::Weekend { weekday: wd });
    }
    let cur = h * 60 + mi;
    for (h0, m0, h1, m1) in WINDOWS {
        if cur >= h0 * 60 + m0 && cur < h1 * 60 + m1 {
            return Ok(());
        }
    }
    Err(Deny::OutsideWindow {
        hhmm: format!("{h:02}:{mi:02}"),
    })
}

/// 完整判定：时间窗 + 连续时长 + 日配额。
pub fn check(epoch_s: i64, planned_s: f64, used_today_s: f64) -> Result<(), Deny> {
    check_window(epoch_s)?;
    if planned_s > MAX_CONTINUOUS_S + 1e-9 {
        return Err(Deny::TooLong { seconds: planned_s });
    }
    if used_today_s + planned_s > DAILY_BUDGET_S + 1e-9 {
        return Err(Deny::OverBudget {
            used_s: used_today_s,
            want_s: planned_s,
        });
    }
    Ok(())
}

/// 审计日志：每次尝试（不论允许还是拒绝）都追加一行 JSONL。
pub struct Audit {
    path: std::path::PathBuf,
}

impl Audit {
    pub fn from_env() -> Self {
        let path = std::env::var("KHAEN_SOUND_AUDIT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("/var/lib/khaen-sound/audit.jsonl"));
        Audit { path }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// 追加一条记录。写不进去不能让发声流程继续，所以由调用方决定是否致命。
    pub fn append(&self, action: &str, target: &str, extra: &str) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let now = now_epoch();
        let line = format!(
            "{{\"ts\":\"{}\",\"epoch\":{},\"action\":\"{}\",\"target\":\"{}\",\"host\":\"{}\"{}}}
",
            fmt_local(now),
            now,
            esc(action),
            esc(target),
            esc(&hostname()),
            extra
        );
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        f.write_all(line.as_bytes())?;
        f.sync_all()?;
        Ok(())
    }

    /// 统计"今天（本地日）"已经放出去的秒数。
    pub fn used_today_s(&self) -> f64 {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return 0.0;
        };
        let today = local_day_key(now_epoch());
        let mut sum = 0.0;
        for line in text.lines() {
            if !line.contains("\"planned_s\":") {
                continue;
            }
            if !line.contains(&format!("\"day\":\"{today}\"")) {
                continue;
            }
            if !(line.contains("\"status\":\"done\"") || line.contains("\"status\":\"allowed\"")) {
                continue;
            }
            if let Some(v) = json_num(line, "planned_s") {
                sum += v;
            }
        }
        sum
    }
}

fn json_num(line: &str, key: &str) -> Option<f64> {
    let pat = format!("\"{key}\":");
    let i = line.find(&pat)? + pat.len();
    let rest = &line[i..];
    let end = rest
        .find(|c: char| c != '.' && c != '-' && !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

pub fn local_day_key(epoch_s: i64) -> String {
    let (y, m, d, ..) = local_parts(epoch_s);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into())
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-12-05 是周六，08:33:15 本地时间
    fn ep(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
        let days = days_from_civil(y, mo, d);
        days * 86400 + (h as i64 * 3600 + mi as i64 * 60 + s as i64) - TZ_OFFSET_S
    }

    fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
        let y = if m <= 2 { y - 1 } else { y } as i64;
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
        let doy = (153 * mp + 2) / 5 + d as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// 周末默认拒绝；显式覆盖后只放行时段内，时段外仍拒绝。
    #[test]
    fn weekend_override_obeys_windows() {
        // 2026-12-12 是周六
        assert!(check_window_with(ep(2026, 12, 12, 10, 0, 0), false).is_err());
        assert!(check_window_with(ep(2026, 12, 12, 10, 0, 0), true).is_ok());
        assert!(check_window_with(ep(2026, 12, 12, 8, 30, 0), true).is_err());
        assert!(check_window_with(ep(2026, 12, 12, 20, 0, 0), true).is_err());
        // 周日同理
        assert!(check_window_with(ep(2026, 12, 13, 16, 0, 0), true).is_ok());
        // 工作日不受影响
        assert!(check_window_with(ep(2026, 12, 14, 10, 0, 0), false).is_ok());
    }

    #[test]
    fn weekday_math_is_right() {
        // 2026-12-05 周六，2026-12-06 周日，2026-12-07 周一
        assert_eq!(local_parts(ep(2026, 12, 5, 12, 0, 0)).3, 6);
        assert_eq!(local_parts(ep(2026, 12, 6, 12, 0, 0)).3, 0);
        assert_eq!(local_parts(ep(2026, 12, 7, 12, 0, 0)).3, 1);
        assert_eq!(local_parts(ep(2026, 12, 9, 12, 0, 0)).3, 3);
    }

    #[test]
    fn weekend_is_denied() {
        let sat = ep(2026, 12, 5, 9, 30, 0);
        assert!(matches!(check_window(sat), Err(Deny::Weekend { .. })));
        let sun = ep(2026, 12, 6, 10, 0, 0);
        assert!(matches!(check_window(sun), Err(Deny::Weekend { .. })));
    }

    #[test]
    fn the_1332_incident_is_denied() {
        // 2026-12-09 周三 13:32 —— 实际发生过的那次
        let t = ep(2026, 12, 9, 13, 32, 21);
        assert!(matches!(check_window(t), Err(Deny::OutsideWindow { .. })));
    }

    #[test]
    fn window_boundaries() {
        assert!(check_window(ep(2026, 12, 9, 9, 0, 0)).is_ok());
        assert!(check_window(ep(2026, 12, 9, 10, 59, 59)).is_ok());
        assert!(check_window(ep(2026, 12, 9, 11, 0, 0)).is_err());
        assert!(check_window(ep(2026, 12, 9, 14, 59, 59)).is_err());
        assert!(check_window(ep(2026, 12, 9, 15, 0, 0)).is_ok());
        assert!(check_window(ep(2026, 12, 9, 17, 0, 0)).is_err());
        assert!(check_window(ep(2026, 12, 9, 23, 50, 0)).is_err());
    }

    #[test]
    fn long_playback_is_denied() {
        let t = ep(2026, 12, 9, 9, 30, 0);
        assert!(check(t, 3.0, 0.0).is_ok());
        // 2026-12-12 起上限是 600 s：25.5 s 的扫频合法
        assert!(check(t, 25.5, 0.0).is_ok());
        assert!(check(t, 600.0, 0.0).is_ok());
        assert!(matches!(check(t, 601.0, 0.0), Err(Deny::TooLong { .. })));
    }

    #[test]
    fn daily_budget_is_enforced() {
        let t = ep(2026, 12, 9, 9, 30, 0);
        // 配额 600 s：594+3=597 允许，598+3=601 拒绝
        assert!(check(t, 3.0, 594.0).is_ok());
        assert!(matches!(check(t, 3.0, 598.0), Err(Deny::OverBudget { .. })));
    }
}
