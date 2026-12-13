/**
 * 危险操作「确认词」校验（2026-12-13 WebUI 验收 §5.2 未修项）。
 *
 * 背景：system 页「重启」卡的确认词原先直接写死英文 `restart`（i18n 里 zh-CN 也是 'restart'），
 * 中文界面要用户在不存在的提示下敲英文单词才能重启 —— 用户级可用性缺陷。
 *
 * 现在的口径（**只有这一份实现**，RestartCard.vue 调用它，不得再写第二套比较）：
 *   - 确认词来自 i18n 的 system.restart.confirmWord：中文界面「重启」，英文界面 `restart`；
 *   - 校验 = 归一化后**严格相等**（不做子串/前缀/模糊匹配，避免危险操作被弱化）；
 *   - 归一化只做两件事：去掉零宽字符（输入法偶发插入）、trim（JS 的 trim 已覆盖全角空格 U+3000）。
 *
 * 代价：中文用户必须能输入中文（有输入法即可），英文界面不受影响。
 * 违背信号：在别处再写一个 === 'restart' 的比较；为了「宽容」改成 includes / 忽略大小写的模糊匹配。
 */

/** 去掉输入法可能插入的零宽字符并 trim（U+3000 全角空格由 trim 一并处理）。 */
export function normalizeConfirmInput(value: string): string {
  return value.replace(/[\u200b-\u200d\ufeff]/g, '').trim()
}

/** 用户键入的确认词是否与当前语言的确认词一致（空期望值一律拒绝，避免「空输入即通过」）。 */
export function matchesConfirmWord(input: string, expected: string): boolean {
  const expectedText = normalizeConfirmInput(expected)
  if (expectedText.length === 0) {
    return false
  }
  return normalizeConfirmInput(input) === expectedText
}
