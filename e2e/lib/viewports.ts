/**
 * 视口矩阵（用户 2026-12-12 定稿：按常见屏幕比例覆盖，横竖屏成对）。
 *
 * 纪律：这里只放"用户会真实遇到的屏幕"，不要为了凑数加零散像素值。
 * 每一档都带 deviceScaleFactor（高 PPI 专项在 dpr.spec.ts 里单独扫）。
 */

export interface ViewportSpec {
  /** 可读名（截图文件名用，只含 [a-z0-9x-]）。 */
  id: string
  /** 屏幕比例标签，如 '4:3' / '22:9'。 */
  ratio: string
  /** landscape = 横屏，portrait = 竖屏。 */
  orientation: 'landscape' | 'portrait'
  width: number
  height: number
  /** deviceScaleFactor（真实 DPR）。 */
  dpr: number
  /** 代表设备（报告里用）。 */
  device: string
  /**
   * 是否触摸设备（对应 CSS 的 pointer: coarse）。
   * 手机档必须为 true：RoutingView 的 --pin hack 在 @media (pointer: coarse) 下也生效，
   * 横屏手机（880×360）宽度 >767 时只有靠这个才复现得出来。
   */
  touch?: boolean
}

/** 全矩阵：7 个比例 × 横竖 = 14 档（16:9 竖屏多一个大手机档）。 */
export const VIEWPORTS: ViewportSpec[] = [
  // 4:3 / 3:4 —— iPad 类、老显示器
  { id: '1024x768', ratio: '4:3', orientation: 'landscape', width: 1024, height: 768, dpr: 2, device: 'iPad 横 / 老 4:3 显示器' },
  { id: '768x1024', ratio: '3:4', orientation: 'portrait', width: 768, height: 1024, dpr: 2, device: 'iPad 竖' },

  // 16:10 / 10:16 —— 笔记本、平板
  { id: '1280x800', ratio: '16:10', orientation: 'landscape', width: 1280, height: 800, dpr: 2, device: '笔记本 / MacBook' },
  { id: '800x1280', ratio: '10:16', orientation: 'portrait', width: 800, height: 1280, dpr: 2, device: '小平板竖' },

  // 3:2 / 2:3 —— Surface 类
  { id: '1440x960', ratio: '3:2', orientation: 'landscape', width: 1440, height: 960, dpr: 2, device: 'Surface 横' },
  { id: '960x1440', ratio: '2:3', orientation: 'portrait', width: 960, height: 1440, dpr: 2, device: 'Surface 竖' },

  // 16:9 / 9:16 —— 显示器、小屏手机
  { id: '1920x1080', ratio: '16:9', orientation: 'landscape', width: 1920, height: 1080, dpr: 2, device: '1080p 显示器' },
  { id: '360x640', ratio: '9:16', orientation: 'portrait', width: 360, height: 640, dpr: 2, device: '小屏手机', touch: true },
  { id: '412x732', ratio: '9:16', orientation: 'portrait', width: 412, height: 732, dpr: 2, device: '主流 Android 大屏竖', touch: true },

  // 18:9 / 9:18 —— 全面屏手机
  { id: '720x360', ratio: '18:9', orientation: 'landscape', width: 720, height: 360, dpr: 2, device: '全面屏手机横', touch: true },
  { id: '360x720', ratio: '9:18', orientation: 'portrait', width: 360, height: 720, dpr: 2, device: '全面屏手机竖', touch: true },

  // 22:9 / 9:22 —— 超长条手机（用户这台最接近）
  { id: '880x360', ratio: '22:9', orientation: 'landscape', width: 880, height: 360, dpr: 3.5, device: '超长条手机横（用户机）', touch: true },
  { id: '360x880', ratio: '9:22', orientation: 'portrait', width: 360, height: 880, dpr: 3.5, device: '超长条手机竖（用户机）', touch: true }
]

/** Phase 2 的代表性视口（WebKit / Firefox 只跑这 4 档，别铺满 14 档）。 */
export const PHASE2_VIEWPORT_IDS = ['1024x768', '768x1024', '1920x1080', '360x880']

/** DPR 扫描：固定 CSS 视口 1280×800，只变 deviceScaleFactor。 */
export const DPR_VALUES = [1, 1.25, 1.5, 2, 2.75, 3, 3.5, 4]

/** 所有被测页面（vue-router 路由 + 截图名）。 */
export interface PageSpec {
  /** 路由路径。 */
  path: string
  /** 截图/报告用的短名。 */
  id: string
  /** 页面中文名。 */
  label: string
}

export const PAGES: PageSpec[] = [
  { path: '/', id: 'overview', label: '概览' },
  { path: '/volume', id: 'volume', label: '音量与静音' },
  { path: '/plan', id: 'plan', label: '方案' },
  { path: '/aes67', id: 'aes67', label: 'AES67 输入' },
  { path: '/devices', id: 'devices', label: '设备与映射' },
  { path: '/routing', id: 'routing', label: '路由矩阵' },
  { path: '/attrs', id: 'attrs', label: '通道属性' },
  { path: '/format', id: 'format', label: '音频格式' },
  { path: '/calibration', id: 'calibration', label: '校准' },
  { path: '/system', id: 'system', label: '系统' },
  { path: '/system/logs', id: 'logs', label: '系统日志' }
]

export function viewportById(id: string): ViewportSpec {
  const found = VIEWPORTS.find((v) => v.id === id)
  if (!found) throw new Error('unknown viewport id: ' + id)
  return found
}