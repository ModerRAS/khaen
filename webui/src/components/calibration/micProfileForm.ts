/**
 * 校准第 3 步的 MicProfile 表单逻辑（D-05）。
 *
 * 为什么需要它：daemon 在创建 rt-host 真实测量 job 之前要求**已保存**的 MicProfile
 * （crates/daemon/src/calibration/backend.rs::start_rt_host_job → 409 mic_profile_missing），
 * 而 MicProfile 只能由 PUT /api/calibration/mic 写入：device + orientation + cal_sha256
 * （serial 可省略，daemon 用校准文件里的 SERNO 填）。
 *
 * 旧向导只把 sha256 写进 wizard config，从不写 MicProfile → 第 4 步「开始」永远失败。
 * 这里把「表单 → PUT 载荷」的校验做成纯函数：缺设备/缺 sha 时返回具体原因键，
 * 页面据此把原因显示出来（不静默禁用、不猜测字段）。
 */
import type { MicOrientation, MicProfileUpdate } from '../../api/mic.ts'

/** 表单状态（device 来自 rt-host cal_status 的 umik.device 或用户手填）。 */
export interface MicProfileDraft {
  device: string
  orientation: MicOrientation
  /** 校准文件 sha256（来自 POST /api/calibration/mic/calibration 的回执，或已保存的 profile/wizard）。 */
  calSha256: string | null
}

/** 原因键（i18n：calibV2.*，两种语言都必须有）。 */
export type MicProfileIssueKey = 'calibV2.micProfileNeedsDevice' | 'calibV2.micProfileNeedsCal'

export type MicProfilePlan =
  | { ok: true; update: MicProfileUpdate }
  | { ok: false; reasonKey: MicProfileIssueKey }

/** daemon 的 device 校验（auth 之外）：非空、无路径分隔符、无控制字符。 */
function normalizeDevice(raw: string): string | null {
  const device = raw.trim()
  if (device.length === 0) {
    return null
  }
  for (const character of device) {
    const code = character.codePointAt(0) ?? 0
    if (code < 0x20 || code === 0x7f) {
      return null
    }
    if (character === '/' || character === '\\') {
      return null
    }
  }
  return device
}

/**
 * 把表单变成 PUT /api/calibration/mic 的载荷；缺字段时给出原因（不发送半成品）。
 * 注意：serial 有意不发给 daemon（让它用校准文件 SERNO），避免用户手填序列号与文件不一致被 400。
 */
export function buildMicProfileUpdate(draft: MicProfileDraft): MicProfilePlan {
  const device = normalizeDevice(draft.device)
  if (device === null) {
    return { ok: false, reasonKey: 'calibV2.micProfileNeedsDevice' }
  }
  const sha = typeof draft.calSha256 === 'string' ? draft.calSha256.trim().toLowerCase() : ''
  if (!/^[0-9a-f]{64}$/.test(sha)) {
    return { ok: false, reasonKey: 'calibV2.micProfileNeedsCal' }
  }
  return {
    ok: true,
    update: { device, orientation: draft.orientation, cal_sha256: sha }
  }
}

/** 已保存 profile 是否满足真实测量前置（daemon 只要求 profile 存在）。 */
export function micProfileReady(profile: { device: string; orientation: string; cal_sha256: string } | null): boolean {
  if (profile === null) {
    return false
  }
  return (
    profile.device.trim().length > 0 &&
    (profile.orientation === '0deg' || profile.orientation === '90deg') &&
    /^[0-9a-f]{64}$/.test(profile.cal_sha256)
  )
}
