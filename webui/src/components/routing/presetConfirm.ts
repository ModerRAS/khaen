/**
 * 「点预设」前的确认文案（T367，D-09 的补充）。
 *
 * 背景：预设是**立刻写入并生效**的动作（不是草稿）。原先只有「有未保存改动」时才弹确认，
 * 没草稿时一点就改整台机器的路由 —— 和「改矩阵 → 点应用」的两阶段心智不一致，也容易误触。
 * 现在两种情况都确认，只是文案不同：
 *   - 有草稿：告诉用户会丢掉几项未保存改动（沿用既有文案）；
 *   - 没草稿：告诉用户这一下会立刻写入并生效。
 *
 * 抽成纯函数，判定可单测（弹窗本身不测）。
 */
export interface PresetConfirmTexts {
  /** 确认框标题的 i18n key。 */
  titleKey: string
  /** 确认框正文的 i18n key。 */
  messageKey: string
  /** 确认按钮的 i18n key。 */
  okKey: string
  /** 这次确认是否会丢弃用户未保存的改动。 */
  discardsDrafts: boolean
}

/** 按有没有未保存改动，选一套确认文案。 */
export function presetConfirmTexts(pendingCount: number): PresetConfirmTexts {
  const discardsDrafts = pendingCount > 0
  return discardsDrafts
    ? {
        titleKey: 'routingV2.discardDraftsConfirmTitle',
        messageKey: 'routingV2.discardDraftsConfirm',
        okKey: 'routingV2.discardDraftsConfirmOk',
        discardsDrafts: true
      }
    : {
        titleKey: 'routingV2.presetConfirmTitle',
        messageKey: 'routingV2.presetConfirm',
        okKey: 'routingV2.presetConfirmOk',
        discardsDrafts: false
      }
}
