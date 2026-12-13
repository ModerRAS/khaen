/**
 * i18n 分片：uiLayout（zh-CN）—— 手机端分组折叠（task-30）专用。
 *
 * 规则（scripts/i18n-check.mjs 强制）：只放本区域新增键；不得重复基础文件已有键；
 * zh-CN / en-US 键集对等；顶层命名空间 uiLayout.* 由本分片独占。
 *
 * 为什么单独开分片：另一个子代理（task-29）正在改 zh-CN / en-US 与其它分片的文案，
 * 本任务新增的键集中放在这里，避免两个人在同一批文件里互相覆盖。
 */
const messages = {
  uiLayout: {
    group: {
      toggleAria: '{title}：展开或收起'
    },
    devices: {
      inputSummary: '{device} · {channels} 路输入',
      outputSummary: '{channels} 路输出 · {rate}',
      mappingSummary: '{channels} 个通道 · {mapped} 个已映射'
    },
    attrs: {
      tableTitle: '通道属性表',
      tableSummary: '{channels} 个通道 · {assigned} 个已分配',
      speakerSummary: '{count} 个可测通道',
      notesTitle: '说明',
      notesSummary: '延迟与滤波器口径'
    }
  }
}

export default messages
