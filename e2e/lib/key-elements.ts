/**
 * 每个页面「用户必须看到才能操作」的关键元素清单。
 *
 * 纪律（D-031 第 5 条）：做不到全量就按页面挑清单，并在报告里把清单列出来。
 * 这里给的是**基线清单**（几乎所有页面共用）+ 每页专属补充。
 */
import type { KeyElementSpec } from './checks'

/** 所有页面共用的基线清单。 */
export const BASE_KEY_ELEMENTS: KeyElementSpec[] = [
  // 这三个是「页面到底有没有渲染出来」的硬指标，缺一即 FAIL。
  { name: '页面标题', selector: '.k-pagehead h1', required: true },
  { name: '主内容区', selector: 'main.app-main', required: true },
  { name: '内容容器', selector: '.app-content', required: true },
  { name: '卡片', selector: '.k-card', max: 4 },
  { name: '页面按钮', selector: '.app-content .k-btn', max: 6 },
  { name: '原生按钮', selector: '.app-content button:not(.k-btn)', max: 6 },
  { name: '表单控件', selector: '.app-content input, .app-content select, .app-content textarea', max: 6 },
  { name: '表头单元格', selector: '.k-table thead th', max: 6 },
  { name: '表格首列单元格', selector: '.k-table tbody tr td:first-child', max: 5 }
]

/** 每页专属补充元素。 */
export const PAGE_KEY_ELEMENTS: Record<string, KeyElementSpec[]> = {
  overview: [{ name: '状态统计行', selector: '.k-stat, .k-statrow', max: 6 }],
  volume: [
    { name: '逐 lane 控件', selector: '.app-content input[type=range]', max: 4 },
    { name: '静音按钮', selector: '.app-content button', max: 6 }
  ],
  plan: [{ name: '方案列表项', selector: '.k-card li, .k-table tbody tr', max: 5 }],
  aes67: [
    { name: 'AES67 卡片', selector: '.k-card', max: 4 },
    { name: 'AES67 表格行', selector: '.k-table tbody tr', max: 5 }
  ],
  devices: [
    { name: '设备卡片', selector: '.k-card', max: 6 },
    { name: '预设下拉框', selector: '.app-content select, .app-content .el-select', max: 4 }
  ],
  routing: [
    { name: '矩阵容器', selector: '.k-mx-wrap' },
    { name: '矩阵表头', selector: '.k-mx-head, .k-mx th', max: 4 },
    { name: '矩阵格子', selector: '.k-mx-cell, .k-mx td', max: 6 }
  ],
  attrs: [{ name: '通道属性行', selector: '.k-table tbody tr', max: 5 }],
  format: [{ name: '格式控件', selector: '.app-content select, .app-content input', max: 6 }],
  calibration: [{ name: '校准卡片', selector: '.k-card', max: 5 }],
  system: [{ name: '系统信息行', selector: '.k-table tbody tr', max: 6 }],
  logs: [{ name: '日志行', selector: 'pre, .k-log, .k-mono', max: 3 }]
}

export function keyElementsFor(pageId: string): KeyElementSpec[] {
  return [...BASE_KEY_ELEMENTS, ...(PAGE_KEY_ELEMENTS[pageId] ?? [])]
}
