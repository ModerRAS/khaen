/**
 * i18n 入口（vue-i18n，Composition API 模式）。
 *
 * PLAN §12.2：
 * - 源语言 zh-CN，en-US 对等；缺失键回退 zh-CN 并 console.warn；
 * - 默认跟随浏览器语言（zh* → zh-CN，其余 → en-US），可切换并持久化到 localStorage['khaen.locale']；
 * - 所有模板文案一律 useI18n().t()，不在 .vue 里硬编码中文/英文。
 */
import { createI18n } from 'vue-i18n'
import zhCN from './zh-CN'
import enUS from './en-US'
import zhSpeakerRole from './messages/speakerRole.zh-CN'
import enSpeakerRole from './messages/speakerRole.en-US'
import zhSpeakerLayout from './messages/speakerLayout.zh-CN'
import enSpeakerLayout from './messages/speakerLayout.en-US'
import zhSpeakerTest from './messages/speakerTest.zh-CN'
import enSpeakerTest from './messages/speakerTest.en-US'
import zhDraftReview from './messages/draftReview.zh-CN'
import enDraftReview from './messages/draftReview.en-US'
import zhMeta from './messages/meta.zh-CN'
import enMeta from './messages/meta.en-US'
import zhMotu from './messages/motu.zh-CN'
import enMotu from './messages/motu.en-US'
import zhMode from './messages/mode.zh-CN'
import enMode from './messages/mode.en-US'
import zhLayout from './messages/layout.zh-CN'
import enLayout from './messages/layout.en-US'
import zhRoutingEdit from './messages/routingEdit.zh-CN'
import enRoutingEdit from './messages/routingEdit.en-US'
import zhCalibrationEdit from './messages/calibrationEdit.zh-CN'
import enCalibrationEdit from './messages/calibrationEdit.en-US'
import zhChannelsEdit from './messages/channelsEdit.zh-CN'
import zhAes67 from './messages/aes67.zh-CN'
import enChannelsEdit from './messages/channelsEdit.en-US'
import enAes67 from './messages/aes67.en-US'
import zhRoutingMatrix from './messages/routingMatrix.zh-CN'
import enRoutingMatrix from './messages/routingMatrix.en-US'
import zhAttrsPage from './messages/attrsPage.zh-CN'
import enAttrsPage from './messages/attrsPage.en-US'
import zhBassPage from './messages/bassPage.zh-CN'
import enBassPage from './messages/bassPage.en-US'
import zhRoutingV2 from './messages/routingV2.zh-CN'
import enRoutingV2 from './messages/routingV2.en-US'
import zhOverviewV2 from './messages/overviewV2.zh-CN'
import enOverviewV2 from './messages/overviewV2.en-US'
import zhVolumeV2 from './messages/volumeV2.zh-CN'
import enVolumeV2 from './messages/volumeV2.en-US'
import zhPlanV2 from './messages/planV2.zh-CN'
import enPlanV2 from './messages/planV2.en-US'
import zhCalibV2 from './messages/calibV2.zh-CN'
import enCalibV2 from './messages/calibV2.en-US'
import zhCalibV3 from './messages/calibV3.zh-CN'
import enCalibV3 from './messages/calibV3.en-US'
import zhSysV2 from './messages/sysV2.zh-CN'
import enSysV2 from './messages/sysV2.en-US'
import zhLogsV2 from './messages/logsV2.zh-CN'
import enLogsV2 from './messages/logsV2.en-US'
import zhChangeList from './messages/changeList.zh-CN'
import enChangeList from './messages/changeList.en-US'
import zhPending from './messages/pending.zh-CN'
import enPending from './messages/pending.en-US'
import zhUpdate from './messages/update.zh-CN'
import enUpdate from './messages/update.en-US'
import zhUiLayout from './messages/uiLayout.zh-CN'
import enUiLayout from './messages/uiLayout.en-US'
import zhConfirmGate from './messages/confirmGate.zh-CN'
import enConfirmGate from './messages/confirmGate.en-US'

export const LOCALES = ['zh-CN', 'en-US'] as const
export type Locale = (typeof LOCALES)[number]

/** 回退语言（源语言）。 */
export const FALLBACK_LOCALE: Locale = 'zh-CN'

const STORAGE_KEY = 'khaen.locale'

export function isLocale(value: unknown): value is Locale {
  return typeof value === 'string' && (LOCALES as readonly string[]).includes(value)
}

/** 优先级：localStorage → 浏览器语言 → zh-CN。 */
export function detectLocale(): Locale {
  try {
    const stored = window.localStorage.getItem(STORAGE_KEY)
    if (isLocale(stored)) {
      return stored
    }
  } catch {
    // localStorage 不可用（隐私模式等）：忽略，继续按浏览器语言判断。
  }
  const candidates: string[] =
    typeof navigator === 'undefined'
      ? []
      : navigator.languages && navigator.languages.length > 0
        ? [...navigator.languages]
        : [navigator.language]
  for (const candidate of candidates) {
    if (typeof candidate !== 'string') {
      continue
    }
    const lower = candidate.toLowerCase()
    if (lower.startsWith('zh')) {
      return 'zh-CN'
    }
    if (lower.startsWith('en')) {
      return 'en-US'
    }
  }
  return FALLBACK_LOCALE
}

export const i18n = createI18n({
  legacy: false,
  globalInjection: true,
  locale: detectLocale(),
  fallbackLocale: FALLBACK_LOCALE,
  messages: {
    'zh-CN': { ...zhCN, ...zhDraftReview, ...zhMeta, ...zhMotu, ...zhMode, ...zhLayout, ...zhRoutingEdit, ...zhCalibrationEdit, ...zhChannelsEdit, ...zhAes67, ...zhRoutingMatrix, ...zhAttrsPage, ...zhBassPage, ...zhRoutingV2, ...zhOverviewV2, ...zhVolumeV2, ...zhPlanV2, ...zhCalibV2, ...zhCalibV3, ...zhSysV2, ...zhLogsV2, ...zhChangeList, ...zhPending, ...zhUpdate, ...zhUiLayout, ...zhSpeakerRole, ...zhSpeakerLayout, ...zhSpeakerTest, ...zhConfirmGate },
    'en-US': { ...enUS, ...enDraftReview, ...enMeta, ...enMotu, ...enMode, ...enLayout, ...enRoutingEdit, ...enCalibrationEdit, ...enChannelsEdit, ...enAes67, ...enRoutingMatrix, ...enAttrsPage, ...enBassPage, ...enRoutingV2, ...enOverviewV2, ...enVolumeV2, ...enPlanV2, ...enCalibV2, ...enCalibV3, ...enSysV2, ...enLogsV2, ...enChangeList, ...enPending, ...enUpdate, ...enUiLayout, ...enSpeakerRole, ...enSpeakerLayout, ...enSpeakerTest, ...enConfirmGate }
  },
  missingWarn: true,
  fallbackWarn: true,
  missing: (locale: string, key: string): string => {
    console.warn('[i18n] missing key:', locale, key)
    return key
  }
})

export function currentLocale(): Locale {
  const value: unknown = i18n.global.locale.value
  return isLocale(value) ? value : FALLBACK_LOCALE
}

/** 切换语言：立即生效（无需刷新），写 localStorage 与 <html lang>。 */
export function setLocale(next: Locale): void {
  i18n.global.locale.value = next
  try {
    window.localStorage.setItem(STORAGE_KEY, next)
  } catch {
    // 忽略持久化失败：本次会话内仍然生效。
  }
  document.documentElement.setAttribute('lang', next)
}

/** 应用启动时同步 <html lang>（首帧语言由 i18n 初始化决定，无需防闪脚本）。 */
export function initLocale(): void {
  document.documentElement.setAttribute('lang', currentLocale())
}