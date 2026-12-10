//! 同源多流对齐的分组判据（纯逻辑：无 IO、无线程、无时钟）。
//!
//! 用户的原始要求：「AES67 的输出源是同一个源出来的多流，那就要同步；不是一个源出来的多流，
//! 肯定不需要同步」。**但「同源」不等于「共用时间戳基准」**——RFC 3550 说 RTP 时间戳初值随机，
//! 只有发送端在 SDP 里声明 `mediaclk:direct` 且 `ts-refclk:ptp` 时，时间戳才是媒体时钟样本计数、
//! 才可以在流之间比较。所以判据必须看 SDP，不能看「同一个 IP / 同一个设备」。
//!
//! 本模块只回答两件事：
//! 1. **单路**能不能参与对齐（`stream_group`）；
//! 2. **两路**能不能算同一组（`same_group`）。
//!
//! 判定不通过时必须给出**机读原因**，上层再映射成人话给界面。

use crate::sdp::{MediaClk, RefClk};

/// 一路流的时钟声明（来自 SDP）与运行期采样率。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamClock {
    /// `a=ts-refclk`（AES67 媒体面必需；解析失败为 None）。
    pub refclk: Option<RefClk>,
    /// `a=mediaclk`（可选）。
    pub mediaclk: Option<MediaClk>,
    /// 媒体采样率（不同率的时间戳不可比）。
    pub rate_hz: u32,
}

/// 为什么这一路不能参与跨流对齐（机读；`text()` 给界面用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UngroupedReason {
    /// 本机 PTP 未锁定：没有统一时间轴，任何跨流对齐都无意义。
    PtpUnlocked,
    /// 发送端没有声明 `mediaclk`。
    MediaclkMissing,
    /// 发送端声明 `mediaclk:sender`：时间戳基准随机，差分无意义。
    MediaclkSender,
    /// SDP 缺 `a=ts-refclk`。
    RefclkMissing,
    /// 发送端用本地时钟（`ts-refclk:local`）。
    RefclkLocal,
    /// 发送端用本地 MAC 时钟（`ts-refclk:localmac=`，legacy）。
    RefclkLocalMac,
    /// `ts-refclk:ptp` 未带 grandmaster id，无法确认主时钟。
    GmidMissing,
    /// 两路流的 PTP grandmaster 不同。
    GmidMismatch,
    /// 同一个 grandmaster 但 PTP domain 不同。
    DomainMismatch,
    /// 两路流采样率不同。
    RateMismatch,
}

impl UngroupedReason {
    /// 给界面的人话（**界面永远不显示枚举名**）。
    pub const fn text(self) -> &'static str {
        match self {
            Self::PtpUnlocked => "本机 PTP 未锁定，无法使用统一时间轴",
            Self::MediaclkMissing => "发送端没有声明媒体时钟，无法跨流对齐",
            Self::MediaclkSender => "发送端没有声明 direct 媒体时钟，无法跨流对齐",
            Self::RefclkMissing => "发送端没有声明时钟来源，无法跨流对齐",
            Self::RefclkLocal => "发送端使用本地时钟，跨流不可比",
            Self::RefclkLocalMac => "发送端声明本地 MAC 时钟（旧设备），跨流不可比",
            Self::GmidMissing => "发送端没有声明 PTP 主时钟，无法确认同一时间轴",
            Self::GmidMismatch => "各路流的 PTP 主时钟不同，不能当同一个时间轴",
            Self::DomainMismatch => "各路流在同一主时钟但 PTP 域不同",
            Self::RateMismatch => "各路流采样率不同，样本计数不可比",
        }
    }

    /// 机读码（与 status JSON 的 `reason_code` 一致）。
    pub const fn code(self) -> &'static str {
        match self {
            Self::PtpUnlocked => "ptp_unlocked",
            Self::MediaclkMissing => "mediaclk_missing",
            Self::MediaclkSender => "mediaclk_sender",
            Self::RefclkMissing => "refclk_missing",
            Self::RefclkLocal => "refclk_local",
            Self::RefclkLocalMac => "refclk_localmac",
            Self::GmidMissing => "gmid_missing",
            Self::GmidMismatch => "gmid_mismatch",
            Self::DomainMismatch => "domain_mismatch",
            Self::RateMismatch => "rate_mismatch",
        }
    }
}

/// 一组可共享时间轴的流：同一 grandmaster + 同一 PTP domain + 同一采样率。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupId {
    /// PTP grandmaster id（EUI-64）。
    pub grandmaster: [u8; 8],
    /// PTP domain。
    pub domain: u8,
    /// 采样率。
    pub rate_hz: u32,
}

/// 单路能否参与跨流对齐。
///
/// 检查顺序：**先本机、后发送端**。本机 PTP 未锁是唯一「本地可修」的原因，
/// 优先报出来比报一个改不了的发送端问题更有用。
pub fn stream_group(clock: &StreamClock, ptp_locked: bool) -> Result<GroupId, UngroupedReason> {
    if !ptp_locked {
        return Err(UngroupedReason::PtpUnlocked);
    }
    let mediaclk = clock.mediaclk.ok_or(UngroupedReason::MediaclkMissing)?;
    if !mediaclk.direct {
        return Err(UngroupedReason::MediaclkSender);
    }
    let refclk = clock.refclk.ok_or(UngroupedReason::RefclkMissing)?;
    let ptp = match refclk {
        RefClk::Ptp(ptp) => ptp,
        RefClk::Local => return Err(UngroupedReason::RefclkLocal),
        RefClk::LocalMac(_) => return Err(UngroupedReason::RefclkLocalMac),
    };
    if !ptp.has_grandmaster {
        return Err(UngroupedReason::GmidMissing);
    }
    Ok(GroupId {
        grandmaster: ptp.grandmaster,
        domain: ptp.domain,
        rate_hz: clock.rate_hz,
    })
}

/// 两路能否算同一组。
pub fn same_group(a: GroupId, b: GroupId) -> Result<(), UngroupedReason> {
    if a.grandmaster != b.grandmaster {
        return Err(UngroupedReason::GmidMismatch);
    }
    if a.domain != b.domain {
        return Err(UngroupedReason::DomainMismatch);
    }
    if a.rate_hz != b.rate_hz {
        return Err(UngroupedReason::RateMismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdp::PtpRefClk;

    const GM: [u8; 8] = [0x02, 0x4E, 0x53, 0x50, 0, 0, 0, 1];

    fn clock(refclk: Option<RefClk>, direct: Option<bool>) -> StreamClock {
        StreamClock {
            refclk,
            mediaclk: direct.map(|direct| MediaClk {
                direct,
                offset_sec: 0,
            }),
            rate_hz: 48_000,
        }
    }

    fn ptp(gm: [u8; 8], domain: u8, has: bool) -> RefClk {
        RefClk::Ptp(PtpRefClk {
            domain,
            has_grandmaster: has,
            grandmaster: gm,
        })
    }

    #[test]
    fn direct_plus_ptp_is_groupable() {
        let c = clock(Some(ptp(GM, 0, true)), Some(true));
        let id = stream_group(&c, true).expect("groupable");
        assert_eq!(id.grandmaster, GM);
        assert_eq!(id.domain, 0);
        assert_eq!(id.rate_hz, 48_000);
    }

    #[test]
    fn each_blocking_condition_has_its_own_reason() {
        let good = Some(ptp(GM, 0, true));
        assert_eq!(
            stream_group(&clock(good, Some(true)), false),
            Err(UngroupedReason::PtpUnlocked)
        );
        assert_eq!(
            stream_group(&clock(good, None), true),
            Err(UngroupedReason::MediaclkMissing)
        );
        assert_eq!(
            stream_group(&clock(good, Some(false)), true),
            Err(UngroupedReason::MediaclkSender)
        );
        assert_eq!(
            stream_group(&clock(None, Some(true)), true),
            Err(UngroupedReason::RefclkMissing)
        );
        assert_eq!(
            stream_group(&clock(Some(RefClk::Local), Some(true)), true),
            Err(UngroupedReason::RefclkLocal)
        );
        assert_eq!(
            stream_group(&clock(Some(RefClk::LocalMac([0x02; 6])), Some(true)), true),
            Err(UngroupedReason::RefclkLocalMac)
        );
        assert_eq!(
            stream_group(&clock(Some(ptp(GM, 0, false)), Some(true)), true),
            Err(UngroupedReason::GmidMissing)
        );
    }

    #[test]
    fn local_ptp_state_is_reported_before_sender_problems() {
        // 同时有两类问题时，先报本地可修的那条。
        let c = clock(Some(RefClk::Local), Some(false));
        assert_eq!(stream_group(&c, false), Err(UngroupedReason::PtpUnlocked));
    }

    #[test]
    fn cross_stream_mismatches_are_distinguished() {
        let a = GroupId {
            grandmaster: GM,
            domain: 0,
            rate_hz: 48_000,
        };
        assert_eq!(same_group(a, a), Ok(()));
        assert_eq!(
            same_group(
                a,
                GroupId {
                    grandmaster: [0x02; 8],
                    ..a
                }
            ),
            Err(UngroupedReason::GmidMismatch)
        );
        assert_eq!(
            same_group(a, GroupId { domain: 1, ..a }),
            Err(UngroupedReason::DomainMismatch)
        );
        assert_eq!(
            same_group(
                a,
                GroupId {
                    rate_hz: 44_100,
                    ..a
                }
            ),
            Err(UngroupedReason::RateMismatch)
        );
    }

    #[test]
    fn every_reason_has_human_text_and_code() {
        for reason in [
            UngroupedReason::PtpUnlocked,
            UngroupedReason::MediaclkMissing,
            UngroupedReason::MediaclkSender,
            UngroupedReason::RefclkMissing,
            UngroupedReason::RefclkLocal,
            UngroupedReason::RefclkLocalMac,
            UngroupedReason::GmidMissing,
            UngroupedReason::GmidMismatch,
            UngroupedReason::DomainMismatch,
            UngroupedReason::RateMismatch,
        ] {
            assert!(!reason.text().is_empty(), "text");
            assert!(!reason.code().is_empty(), "code");
            // 人话里不允许出现枚举名 / 下划线码。
            assert!(
                !reason.text().contains('_'),
                "text must be human: {}",
                reason.text()
            );
        }
    }
}
