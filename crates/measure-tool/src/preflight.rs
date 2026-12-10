//! 出声闸门的编排层前置检查。
//!
//! 判定本体在 khaen-sound 的 gate 模块（WINDOWS / MAX_CONTINUOUS_S / DAILY_BUDGET_S），
//! 这里**不放宽任何一条**，只做两件事：
//! 1) 把整轮计划提前问一遍："现在能不能开始、整轮会不会超日配额"——避免跑到一半被闸门拒掉、
//!    留下半轮数据；
//! 2) 复用 khaen_sound::gate::Deny 作为唯一拒绝类型（同一条文案，不复制）。
//!
//! 与 Python 的差别：run_p5.py 逐次调用，从不检查日配额；本模块在开头就把
//! used_today + 整轮累计可听时长 一起算进去（更严，不是放宽）。
//!
//! 真正的强制点仍然是 khaen-sound 二进制本身：它每次 measure/play 都会重新判定并写审计日志。
//! 本模块的检查只是"提前告知"，绝不能当成唯一门禁。

use khaen_sound::gate::{self, Deny};

/// 当前 Unix 秒。时钟来源与 khaen-sound 同一处（gate::now_epoch），避免两套时间。
pub fn now_epoch() -> i64 {
    gate::now_epoch()
}

/// 整轮前置检查。
///
/// - now_epoch_s：当前 Unix 秒（测试可注入）
/// - used_today_s：审计日志里今日已用秒数
/// - per_burst_s：单次连续发声时长（= 扫频长度）
/// - total_audible_s：整轮累计可听时长（= 次数 x 单次）
pub fn preflight(
    now_epoch_s: i64,
    used_today_s: f64,
    per_burst_s: f64,
    total_audible_s: f64,
) -> Result<(), Deny> {
    gate::check_window(now_epoch_s)?;
    if per_burst_s > gate::MAX_CONTINUOUS_S + 1e-9 {
        return Err(Deny::TooLong {
            seconds: per_burst_s,
        });
    }
    if used_today_s + total_audible_s > gate::DAILY_BUDGET_S + 1e-9 {
        return Err(Deny::OverBudget {
            used_s: used_today_s,
            want_s: total_audible_s,
        });
    }
    Ok(())
}

/// 一次 burst 的检查（与 khaen-sound 的 measure/play 同一判定）。
pub fn check_burst(now_epoch_s: i64, used_today_s: f64, burst_s: f64) -> Result<(), Deny> {
    gate::check(now_epoch_s, burst_s, used_today_s)
}

/// 前置检查的人话结论（日志用）。
pub fn describe(now_epoch_s: i64, per_burst_s: f64, total_audible_s: f64) -> String {
    format!(
        "闸门前置检查：现在 {}；单次 {:.2} s（上限 {:.0} s）；整轮累计可听 {:.1} s（日配额 {:.0} s）",
        gate::fmt_local(now_epoch_s),
        per_burst_s,
        gate::MAX_CONTINUOUS_S,
        total_audible_s,
        gate::DAILY_BUDGET_S
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
        let year = if month <= 2 { year - 1 } else { year } as i64;
        let era = if year >= 0 { year } else { year - 399 } / 400;
        let yoe = year - era * 400;
        let mp = if month > 2 {
            i64::from(month) - 3
        } else {
            i64::from(month) + 9
        };
        let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// 本地时间 -> Unix 秒（中国无夏令时，固定 UTC+8）
    fn epoch_local(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> i64 {
        days_from_civil(year, month, day) * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60
            - gate::TZ_OFFSET_S
    }

    #[test]
    fn weekday_morning_inside_the_window_is_allowed() {
        // 2026-12-10 周四 10:00
        let now = epoch_local(2026, 12, 10, 10, 0);
        assert!(preflight(now, 0.0, 5.0, 210.0).is_ok());
        assert!(check_burst(now, 0.0, 5.0).is_ok());
    }

    #[test]
    fn weekend_is_denied_even_inside_hours() {
        // 2026-12-05 周六 10:00
        let saturday = epoch_local(2026, 12, 5, 10, 0);
        assert!(matches!(
            preflight(saturday, 0.0, 5.0, 210.0),
            Err(Deny::Weekend { .. })
        ));
        // 2026-12-06 周日 16:00
        let sunday = epoch_local(2026, 12, 6, 16, 0);
        assert!(matches!(
            preflight(sunday, 0.0, 5.0, 210.0),
            Err(Deny::Weekend { .. })
        ));
    }

    #[test]
    fn outside_windows_is_denied_including_the_1332_incident_shape() {
        for (hour, minute) in [(8u32, 59u32), (11, 0), (12, 0), (13, 32), (17, 0), (22, 0)] {
            let now = epoch_local(2026, 12, 10, hour, minute);
            assert!(
                matches!(
                    preflight(now, 0.0, 5.0, 210.0),
                    Err(Deny::OutsideWindow { .. })
                ),
                "{hour:02}:{minute:02} 应当被拒"
            );
        }
    }

    #[test]
    fn continuous_audio_limit_is_the_gate_constant() {
        let now = epoch_local(2026, 12, 10, 10, 0);
        assert!(preflight(now, 0.0, gate::MAX_CONTINUOUS_S, 500.0).is_ok());
        assert!(matches!(
            preflight(now, 0.0, gate::MAX_CONTINUOUS_S + 0.1, 0.1),
            Err(Deny::TooLong { .. })
        ));
    }

    #[test]
    fn whole_run_budget_is_checked_up_front() {
        let now = epoch_local(2026, 12, 10, 10, 0);
        // 42 次 x 5 s = 210 s；日配额 600 s
        assert!(preflight(now, 0.0, 5.0, 210.0).is_ok());
        // 今天已经用了 400 s：400 + 210 = 610 > 600 -> 必须在开跑前就拒
        assert!(matches!(
            preflight(now, 400.0, 5.0, 210.0),
            Err(Deny::OverBudget { used_s, want_s })
                if (used_s - 400.0).abs() < 1e-9 && (want_s - 210.0).abs() < 1e-9
        ));
        // 边界：正好用满 600 s 允许（等号通过）
        assert!(preflight(now, 390.0, 5.0, 210.0).is_ok());
        assert!(matches!(
            preflight(now, 390.1, 5.0, 210.0),
            Err(Deny::OverBudget { .. })
        ));
    }

    #[test]
    fn describe_mentions_the_gate_constants() {
        let now = epoch_local(2026, 12, 10, 10, 0);
        let text = describe(now, 5.0, 210.0);
        assert!(text.contains("2026-12-10T10:00:00+08:00"), "{text}");
        assert!(text.contains("周四"), "{text}");
        assert!(text.contains("10"), "{text}");
        assert!(text.contains("600"), "{text}");
    }
}
