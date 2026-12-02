/**
 * 路由表与全局守卫（PLAN §5.1 / §5.2）。
 *
 * 已落地：/login（登录/初始化，公开）、/（概览）、/volume（音量与静音 + MOTU）、/mode（工作模式）、
 * /routing（路由矩阵，可编辑两阶段）、/layout（内容布局，可编辑两阶段）、/speakers（音频映射/Speaker Layout）、
 * /format（音频格式）、
 * /channels（方案与声道）、/calibration（校准列表）、
 * /calibration/wizard（8 步向导）、/calibration/jobs/:id（job 详情）、/system（系统信息）、/system/logs（日志）。
 * 菜单里已没有灰显页面；未注册的深链由 catch-all 重定向回 /（后续里程碑接入时再补 route record）。
 *
 * 守卫（M1 起真实生效）：
 * - 每次导航先 ensureSession()（结果缓存，401 由 store 清态）；
 * - 未登录访问受保护页 -> /login?next=<站内相对路径>；
 * - 已登录访问 /login -> 回跳 next（safeNext 拒绝开放重定向；不允许回跳 /login 自身）；
 * - 任意受保护 API 的 401 -> setUnauthorizedHandler 注册的跳转（/login?next=...&expired=1）。
 */
import { createRouter, createWebHistory, type RouteRecordRaw } from 'vue-router'
import AppShell from '@/components/AppShell.vue'
import LoginView from '@/views/LoginView.vue'
import OverviewView from '@/views/OverviewView.vue'
import VolumeView from '@/views/VolumeView.vue'
import ModeView from '@/views/ModeView.vue'
import LayoutView from '@/views/LayoutView.vue'
import SpeakerLayoutView from '@/views/SpeakerLayoutView.vue'
import FormatView from '@/views/FormatView.vue'
import Aes67View from '@/views/Aes67View.vue'
import ChannelsView from '@/views/ChannelsView.vue'
import RoutingView from '@/views/RoutingView.vue'
import CalibrationView from '@/views/CalibrationView.vue'
import CalibrationWizardView from '@/views/CalibrationWizardView.vue'
import CalibrationJobView from '@/views/CalibrationJobView.vue'
import SystemView from '@/views/SystemView.vue'
import SystemLogsView from '@/views/SystemLogsView.vue'
import { ensureSession, setUnauthorizedHandler } from '@/stores/session'
import { resolveNavigation } from './guard'

export { postLoginPath, safeNext } from './guard'

declare module 'vue-router' {
  interface RouteMeta {
    /** true = 无需会话即可访问（仅登录页）。 */
    public?: boolean
    /** true = 需要会话。 */
    requiresAuth?: boolean
    /** 页面标题 i18n 键（document.title / 顶栏标题）。 */
    titleKey?: string
  }
}

/** 侧栏导航项（全部已落地；页面内能力差异由页面按 /api/meta 如实标注）。 */
export interface NavItem {
  /** 路由名（与 route name 一致）。 */
  name: string
  path: string
  /** 菜单文案 i18n 键。 */
  titleKey: string
  /** @element-plus/icons-vue 的组件名（AppShell 内映射）。 */
  icon: string
  group: 'main' | 'system'
}

export const navItems: NavItem[] = [
  { name: 'overview', path: '/', titleKey: 'nav.overview', icon: 'Odometer', group: 'main' },
  { name: 'volume', path: '/volume', titleKey: 'nav.volume', icon: 'Headset', group: 'main' },
  { name: 'mode', path: '/mode', titleKey: 'nav.mode', icon: 'SwitchButton', group: 'main' },
  { name: 'channels', path: '/channels', titleKey: 'nav.channels', icon: 'Files', group: 'main' },
  { name: 'aes67', path: '/aes67', titleKey: 'nav.aes67', icon: 'Connection', group: 'main' },
  { name: 'routing', path: '/routing', titleKey: 'nav.routing', icon: 'Share', group: 'main' },
  { name: 'layout', path: '/layout', titleKey: 'nav.layout', icon: 'Grid', group: 'main' },
  { name: 'speakers', path: '/speakers', titleKey: 'nav.speakers', icon: 'Connection', group: 'main' },
  { name: 'format', path: '/format', titleKey: 'nav.format', icon: 'DataLine', group: 'main' },
  { name: 'calibration', path: '/calibration', titleKey: 'nav.calibration', icon: 'Timer', group: 'main' },
  { name: 'system', path: '/system', titleKey: 'nav.system', icon: 'Monitor', group: 'system' },
  { name: 'logs', path: '/system/logs', titleKey: 'nav.logs', icon: 'Document', group: 'system' }
]

/** 侧栏分组（与 PLAN §11.2 一致：主功能 / 系统）。 */
export const navGroups: Array<{ key: 'main' | 'system'; labelKey: string; items: NavItem[] }> = [
  { key: 'main', labelKey: 'navGroup.main', items: navItems.filter((item) => item.group === 'main') },
  { key: 'system', labelKey: 'navGroup.system', items: navItems.filter((item) => item.group === 'system') }
]

const routes: RouteRecordRaw[] = [
  {
    path: '/login',
    name: 'login',
    component: LoginView,
    meta: { public: true, titleKey: 'login.pageTitle' }
  },
  {
    path: '/',
    component: AppShell,
    children: [
      {
        path: '',
        name: 'overview',
        component: OverviewView,
        meta: { requiresAuth: true, titleKey: 'nav.overview' }
      },
      {
        path: 'redesign',
        name: 'redesign',
        component: () => import('../views/RedesignPreviewView.vue'),
        meta: { requiresAuth: true, titleKey: 'nav.overview' }
      },
      {
        path: 'volume',
        name: 'volume',
        component: VolumeView,
        meta: { requiresAuth: true, titleKey: 'nav.volume' }
      },
      {
        path: 'mode',
        name: 'mode',
        component: ModeView,
        meta: { requiresAuth: true, titleKey: 'nav.mode' }
      },
      {
        path: 'format',
        name: 'format',
        component: FormatView,
        meta: { requiresAuth: true, titleKey: 'nav.format' }
      },
      {
        path: 'channels',
        name: 'channels',
        component: ChannelsView,
        meta: { requiresAuth: true, titleKey: 'nav.channels' }
      },
      {
        path: 'aes67',
        name: 'aes67',
        component: Aes67View,
        meta: { requiresAuth: true, titleKey: 'nav.aes67' }
      },
      {
        path: 'routing',
        name: 'routing',
        component: RoutingView,
        meta: { requiresAuth: true, titleKey: 'nav.routing' }
      },
      {
        path: 'layout',
        name: 'layout',
        component: LayoutView,
        meta: { requiresAuth: true, titleKey: 'nav.layout' }
      },
      {
        path: 'speakers',
        name: 'speakers',
        component: SpeakerLayoutView,
        meta: { requiresAuth: true, titleKey: 'nav.speakers' }
      },
      {
        path: 'calibration',
        name: 'calibration',
        component: CalibrationView,
        meta: { requiresAuth: true, titleKey: 'nav.calibration' }
      },
      {
        path: 'calibration/wizard',
        name: 'calibration-wizard',
        component: CalibrationWizardView,
        meta: { requiresAuth: true, titleKey: 'calibration.wizard.pageTitle' }
      },
      {
        path: 'calibration/jobs/:id',
        name: 'calibration-job',
        component: CalibrationJobView,
        meta: { requiresAuth: true, titleKey: 'calibration.job.pageTitle' }
      },
      {
        path: 'system',
        name: 'system',
        component: SystemView,
        meta: { requiresAuth: true, titleKey: 'nav.system' }
      },
      {
        path: 'system/logs',
        name: 'logs',
        component: SystemLogsView,
        meta: { requiresAuth: true, titleKey: 'nav.logs' }
      }
    ]
  },
  { path: '/:pathMatch(.*)*', redirect: '/' }
]

export const router = createRouter({
  history: createWebHistory(),
  scrollBehavior: () => ({ top: 0 }),
  routes
})

router.beforeEach(async (to) => {
  const status = await ensureSession()
  const decision = resolveNavigation(
    {
      name: typeof to.name === 'string' ? to.name : null,
      fullPath: to.fullPath,
      query: to.query as Record<string, unknown>,
      meta: to.meta
    },
    status
  )

  if (decision.kind === 'login') {
    return decision.next === '/' ? { name: 'login' } : { name: 'login', query: { next: decision.next } }
  }
  if (decision.kind === 'redirect') {
    return decision.path
  }
  return true
})

/**
 * 受保护 API 返回 401（会话过期/被清除）时的统一跳转。
 * 只在需要认证的页面上保留 next；已经在登录页则不重复导航（避免循环）。
 */
setUnauthorizedHandler(() => {
  const current = router.currentRoute.value
  if (current.name === 'login') {
    return
  }
  const query: Record<string, string> = { expired: '1' }
  if (current.meta.requiresAuth === true) {
    query.next = current.fullPath
  }
  void router.replace({ name: 'login', query })
})