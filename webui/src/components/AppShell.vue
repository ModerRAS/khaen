<script setup lang="ts">
/**
 * 全局外壳（PLAN §11.2）：左侧导航 + 顶栏 + 内容区。
 *
 * - >=1280 侧栏展开 224px；<1280 强制折叠 64px（只留图标）；<768 变抽屉。
 * - 顶栏：页面标题 + 状态徽标组（接 /api/status 真实数据，缺失显示「—」）+ 刷新/主题/用户菜单。
 * - 内容区最大 1440px 居中，左右 24px。
 * - 全部导航项均已落地（无灰显/占位项）；页面能力差异由各页面按 /api/meta 自行如实标注。
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch, type Component } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { ElMessage } from 'element-plus'
import { useI18n } from 'vue-i18n'
import {
  ArrowLeft,
  ArrowRight,
  Check,
  Connection,
  DataLine,
  Document,
  Files,
  Grid,
  Headset,
  Menu,
  Monitor,
  Moon,
  Odometer,
  Refresh,
  SetUp,
  Share,
  Sunny,
  SwitchButton,
  Timer,
  User
} from '@element-plus/icons-vue'
import { navItems, type NavItem } from '@/router'
import { ensureMeta } from '@/stores/meta'
import { useTheme } from '@/composables/useTheme'
import { useViewport } from '@/composables/useViewport'
import { setLocale } from '@/i18n'
import { logout } from '@/stores/session'
import { resetPendingLayers } from '@/stores/pending'
import { dispatchMenuCommand } from '@/components/shell/menuCommands'
import { refreshStatus, statusState } from '@/stores/status'
import { isStatusStale } from '@/api/status'
import { loadReleaseVersion, releaseVersionState } from '@/stores/version'

import { appliedRecords, applyAllPending, discardAllPending, lastApplyNotice, pendingApplying, pendingCount, pendingGroups, setLastApplyNotice } from '@/stores/pending'
import { liveLabel, startLiveStream } from '@/stores/live'
const { t, locale } = useI18n({ useScope: 'global' })
const route = useRoute()
const router = useRouter()
const { isMobile, isNarrow } = useViewport()
const { mode: themeMode, resolved: themeResolved, setThemeMode, toggleTheme } = useTheme()

/** 菜单图标名 → 图标组件（不引第三方图标包）。 */
const ICONS: Record<string, Component> = {
  Odometer,
  Headset,
  Connection,
  SwitchButton,
  Files,
  Share,
  Grid,
  DataLine,
  SetUp,
  Timer,
  Monitor,
  Document
}

/** 前端包版本（构建期注入；未注入时为 local）。 */
const webVersion = typeof __APP_VERSION__ === 'string' ? __APP_VERSION__ : 'local'

const COLLAPSE_KEY = 'khaen.sidebar'

function readUserCollapsed(): boolean {
  try {
    return window.localStorage.getItem(COLLAPSE_KEY) === 'collapsed'
  } catch {
    return false
  }
}

const userCollapsed = ref(readUserCollapsed())
const drawerOpen = ref(false)
/** 登出请求进行中：菜单项禁用，避免重复触发。 */
const signingOut = ref(false)

/** <1280 自动折叠；用户显式折叠优先。 */
const collapsed = computed(() => !isMobile.value && (isNarrow.value || userCollapsed.value))



const hostLinkHealth = computed<'ok' | 'stale' | 'unknown'>(() => {
  const current = statusState.data
  if (current === null) {
    return 'unknown'
  }
  if (isStatusStale(current)) {
    return 'stale'
  }
  return current.host_link.connected === true ? 'ok' : 'unknown'
})

const hostLinkDotClass = computed(() => {
  if (hostLinkHealth.value === 'ok') {
    return 'connection-dot--ok'
  }
  return hostLinkHealth.value === 'stale' ? 'connection-dot--warn' : ''
})

const hostLinkText = computed(() => {
  if (hostLinkHealth.value === 'ok') {
    return t('shell.hostLinkConnected')
  }
  return hostLinkHealth.value === 'stale' ? t('shell.hostLinkStale') : t('shell.hostLinkNotWired')
})

function onRefresh(): void {
  void refreshStatus()
}

function toggleCollapsed(): void {
  userCollapsed.value = !userCollapsed.value
  try {
    window.localStorage.setItem(COLLAPSE_KEY, userCollapsed.value ? 'collapsed' : 'expanded')
  } catch {
    // 持久化失败不影响本次会话。
  }
}

function navTitle(item: NavItem): string {
  return t(item.titleKey)
}

function navigate(item: NavItem): void {
  drawerOpen.value = false
  void router.push(item.path)
}

/**
 * 登出：调 POST /api/auth/logout（session store 负责清 csrf/已登录态），
 * 清掉跨页草稿层（下一个人登录看到上一手未应用的改动 = 假状态），随后回登录页。
 * finally 里做清理与跳转：登出请求失败也必须离开（宁可多登录一次，不显示「假在线」）。
 */
async function signOut(): Promise<void> {
  if (signingOut.value) {
    return
  }
  signingOut.value = true
  try {
    await logout()
  } finally {
    resetPendingLayers()
    signingOut.value = false
    drawerOpen.value = false
    await router.replace({ name: 'login' })
  }
}

/**
 * 打开系统页的「修改密码」卡片（用户菜单里的 system:password 命令）。
 * T439：卡片在系统页「高级」折叠 <details> 里——只改 hash 浏览器不会展开它，重复点同一个 hash 也不会触发路由变化；
 * 所以路由到位后再广播窗口事件，由 SystemView 负责展开 details 并滚到卡片（真展开逻辑只在那里）。
 */
async function gotoPassword(): Promise<void> {
  drawerOpen.value = false
  await router.push({ name: 'system', hash: '#system-password' })
  await nextTick()
  window.dispatchEvent(new Event('khaen:open-password-card'))
}

/**
 * 用户菜单命令分发：真实逻辑在 components/shell/menuCommands.ts（可单测）。
 * 这里只组装依赖，不在这里再写一遍命令名——D-03 的根因就是两处命令名不一致。
 */
function onMenuCommand(command: unknown): void {
  dispatchMenuCommand(command, {
    signOut: () => {
      void signOut()
    },
    setThemeMode,
    setLocale,
    gotoPassword
  })
}

function onKeydown(event: KeyboardEvent): void {
  if (event.key === 'Escape') {
    drawerOpen.value = false
  }
}

watch(
  () => route.fullPath,
  () => {
    drawerOpen.value = false
  }
)

/* ------------------------------------------------ 版本可见：60s 轮询 /healthz */

/** 60s 轮询 daemon release 版本；变化说明设备换了包，提示刷新（不自动 reload，避免打断操作）。 */
const POLL_MS = 60_000
let pollTimer: number | null = null
let lastSeenVersion: string | null = null
const upgradeAvailable = ref(false)

function checkVersion(): void {
  const current = releaseVersionState.version
  if (current === null) {
    return
  }
  if (lastSeenVersion === null) {
    lastSeenVersion = current
    return
  }
  if (current !== lastSeenVersion) {
    upgradeAvailable.value = true
  }
}

function reloadPage(): void {
  window.location.reload()
}

let disposeLive: (() => void) | null = null

onMounted(() => {
  window.addEventListener('keydown', onKeydown)
  // 顶栏/侧栏版本号 = release 版本（来自匿名 /healthz；失败保持「—」，绝不拿 webui 版本冒充）。
  void loadReleaseVersion()
  // 能力快照预热（GET /api/meta）：页面首屏即可按真实能力渲染入口；失败保持 unknown 由页面标注。
  void ensureMeta()

  // 实时数字（SSE /api/events）：只补充会变的计数；断线由浏览器重连，UI 只提示。
  disposeLive = startLiveStream()

  lastSeenVersion = releaseVersionState.version
  pollTimer = window.setInterval(() => {
    void loadReleaseVersion(true).then(checkVersion)
  }, POLL_MS)
})

onBeforeUnmount(() => {
  disposeLive?.()
  disposeLive = null
  if (pollTimer !== null) {
    window.clearInterval(pollTimer)
    pollTimer = null
  }
})
onBeforeUnmount(() => window.removeEventListener('keydown', onKeydown))
/* --- 跨页「未应用的改动」：顶栏常驻入口 + 一次性应用/放弃（OpenWrt 式，P2 必做） --- */
const pendingOpen = ref(false)
const pendingBusy = ref(false)
const pendingError = ref<string | null>(null)
const pendingProgress = ref<string | null>(null)

/** 已生效记录的时间（本地时区，24 小时制）。 */
function appliedTime(at: number): string {
  return new Date(at).toLocaleTimeString(locale.value === 'en-US' ? 'en-US' : 'zh-CN', { hour12: false })
}

function explainReason(reason: string): string {
  return /forbidden/i.test(reason) ? t('pending.forbiddenHint') + ' (' + reason + ')' : reason
}

async function applyAll(): Promise<void> {
  if (pendingBusy.value || pendingCount.value === 0) return
  pendingBusy.value = true
  pendingError.value = null
  pendingProgress.value = null
  try {
    const result = await applyAllPending((group, index, total) => {
      pendingProgress.value = t('pending.progress', { group, index, total })
    })
    if (result.failedGroup !== null) {
      setLastApplyNotice(t('pending.partial', { applied: result.appliedGroups.length, total: result.appliedGroups.length + 1, group: result.failedGroup, reason: explainReason(result.reason ?? '') }))
      pendingError.value = t('pending.partial', {
        applied: result.appliedGroups.length,
        total: result.appliedGroups.length + 1,
        group: result.failedGroup,
        reason: result.reason ?? t('common.unknown')
      })
      return
    }
    pendingOpen.value = false
    ElMessage.success(t('pending.done', { count: result.appliedGroups.length }))
    await refreshStatus()
  } finally {
    pendingBusy.value = false
    pendingProgress.value = null
  }
}

async function discardAll(): Promise<void> {
  if (pendingBusy.value) return
  pendingBusy.value = true
  pendingError.value = null
  try {
    await discardAllPending()
    pendingOpen.value = false
    ElMessage.info(t('pending.discarded'))
  } finally {
    pendingBusy.value = false
  }
}

</script>

<template>
  <div
    class="app-shell"
    :class="{
      'app-shell--collapsed': collapsed,
      'app-shell--mobile': isMobile,
      'is-drawer-open': drawerOpen
    }"
  >
    <header v-if="isMobile" class="app-header">
      <el-button text class="touch-target" :aria-label="t('shell.menu')" @click="drawerOpen = true">
        <el-icon :size="20"><Menu /></el-icon>
      </el-button>
    </header>

    <aside v-if="!isMobile || drawerOpen" class="app-sidebar">
      <div class="brand">
        <span class="brand__name">khaen<span class="brand__dot">·</span>dsp</span>
        <el-button
          v-if="!isMobile"
          text
          class="brand__collapse"
          :aria-label="collapsed ? t('shell.expand') : t('shell.collapse')"
          @click="toggleCollapsed"
        >
          <el-icon :size="16"><ArrowRight v-if="collapsed" /><ArrowLeft v-else /></el-icon>
        </el-button>
      </div>

      <nav class="nav">
        <a
          v-for="item in navItems"
          :key="item.name"
          class="nav-item"
          :class="{ 'is-active': route.name === item.name }"
          :href="item.path"
          :title="navTitle(item)"
          @click.prevent="navigate(item)"
        >
          <el-icon :size="20"><component :is="ICONS[item.icon]" /></el-icon>
          <span v-if="!collapsed" class="nav-item__label">{{ t(item.titleKey) }}</span>
        </a>
      </nav>

      <div v-if="!collapsed" class="sidebar-version">
        <span>{{ t('shell.footerWeb', { version: webVersion }) }}</span>
        <span class="sidebar-version__dot">·</span>
        <span>{{ releaseVersionState.label === null ? t('shell.footerDaemonUnknown') : t('shell.footerDaemon', { version: releaseVersionState.label }) }}</span>
      </div>

      <div class="sidebar-footer">
        <span class="connection-dot" :class="hostLinkDotClass" :title="hostLinkText" aria-hidden="true" />
        <span class="k-spacer" />
        <el-button text class="touch-target" :aria-label="t('common.refresh')" :loading="statusState.refreshing" @click="onRefresh">
          <el-icon v-if="!statusState.refreshing" :size="16"><Refresh /></el-icon>
        </el-button>
        <el-button text class="touch-target" :aria-label="t('topbar.themeToggle')" @click="toggleTheme">
          <el-icon :size="16"><Sunny v-if="themeResolved === 'dark'" /><Moon v-else /></el-icon>
        </el-button>
        <el-dropdown trigger="click" @command="onMenuCommand">
          <el-button text class="touch-target" :aria-label="t('topbar.userMenu')">
            <el-icon :size="16"><User /></el-icon>
          </el-button>
          <template #dropdown>
            <el-dropdown-menu>
              <el-dropdown-item command="theme:system">
                <span class="menu-line">
                  <el-icon v-if="themeMode === 'system'"><Check /></el-icon>
                  <span>{{ t('theme.system') }}</span>
                </span>
              </el-dropdown-item>
              <el-dropdown-item command="theme:dark">
                <span class="menu-line">
                  <el-icon v-if="themeMode === 'dark'"><Check /></el-icon>
                  <span>{{ t('theme.dark') }}</span>
                </span>
              </el-dropdown-item>
              <el-dropdown-item command="theme:light">
                <span class="menu-line">
                  <el-icon v-if="themeMode === 'light'"><Check /></el-icon>
                  <span>{{ t('theme.light') }}</span>
                </span>
              </el-dropdown-item>
              <!-- T439: menuCommands already dispatches locale:* and system:password, but these entries were missing here.
                   Locale items check the active locale; change-password jumps to /system#system-password. -->
              <el-dropdown-item command="locale:zh-CN" divided>
                <span class="menu-line">
                  <el-icon v-if="locale === 'zh-CN'"><Check /></el-icon>
                  <span>{{ t('locale.zhCN') }}</span>
                </span>
              </el-dropdown-item>
              <el-dropdown-item command="locale:en-US">
                <span class="menu-line">
                  <el-icon v-if="locale === 'en-US'"><Check /></el-icon>
                  <span>{{ t('locale.enUS') }}</span>
                </span>
              </el-dropdown-item>
              <el-dropdown-item command="system:password" divided>{{ t('topbar.changePassword') }}</el-dropdown-item>
              <el-dropdown-item command="auth:logout" divided>{{ t('topbar.logout') }}</el-dropdown-item>
            </el-dropdown-menu>
          </template>
        </el-dropdown>
      </div>
    </aside>

    <Teleport to="body">
    <button
      v-if="pendingCount > 0 || appliedRecords.length > 0"
      type="button"
      class="pending-chip"
      :aria-label="pendingCount > 0 ? t('pending.open', { count: pendingCount }) : t('pending.openApplied', { count: appliedRecords.length })"
      @click="pendingOpen = true"
    >
      {{ pendingCount > 0 ? t('pending.chip', { count: pendingCount }) : t('pending.chipApplied', { count: appliedRecords.length }) }}
    </button>

    <div v-if="pendingOpen" class="pending-mask" @click.self="pendingOpen = false">
      <div
        class="pending-panel"
        role="dialog"
        aria-modal="true"
        style="width: min(620px, 100%); max-height: 80vh; overflow-y: auto; display: flex; flex-direction: column; gap: 10px; padding: 16px 18px; border-radius: 14px; border: 1px solid var(--khaen-border-strong); background: var(--khaen-panel)"
      >
        <div class="k-between">
          <h3>{{ pendingCount > 0 ? t('pending.title') : t('pending.titleApplied') }}</h3>
          <button type="button" class="k-btn k-btn--sm ghost" @click="pendingOpen = false">×</button>
        </div>
        <p class="k-small k-dim">{{ t('pending.hint') }}</p>

        <div v-for="group in pendingGroups" :key="group.key" class="pending-group">
          <div class="pending-group__name">{{ group.group }} · {{ group.entries.length }}</div>
          <table class="k-table">
            <tbody>
              <tr v-for="entry in group.entries" :key="entry.key">
                <td>{{ entry.label }}</td>
                <td class="k-mono">{{ entry.from }} → {{ entry.to }}</td>
              </tr>
            </tbody>
          </table>
        </div>

        <div v-if="appliedRecords.length > 0" class="pending-applied">
          <div class="pending-group__name">{{ t('pending.appliedTitle') }}</div>
          <div v-for="record in appliedRecords" :key="record.key + '-' + record.at" class="pending-applied__row">
            <div class="k-between">
              <span>{{ record.group }}</span>
              <span class="k-small k-dim">{{ appliedTime(record.at) }} · {{ t('pending.appliedBadge') }}</span>
            </div>
            <ul class="pending-applied__list">
              <li v-for="entry in record.entries" :key="entry.key" class="k-small k-mono">
                {{ entry.label }} · {{ entry.from }} → {{ entry.to }}
              </li>
            </ul>
          </div>
        </div>

        <p v-if="pendingProgress !== null" class="k-small k-dim">{{ pendingProgress }}</p>
        <p v-if="pendingError !== null" class="k-small pending-error">{{ pendingError }}</p>

        <div v-if="pendingCount > 0" class="k-row pending-actions">
          <button type="button" class="k-btn ghost" :disabled="pendingBusy" @click="discardAll">{{ t('pending.discard') }}</button>
          <span class="k-spacer" />
          <button type="button" class="k-btn primary" :disabled="pendingBusy" @click="applyAll">
            {{ pendingBusy ? t('pending.applying') : t('pending.apply') }}
          </button>
        </div>
      </div>
    </div>
    </Teleport>

    <div v-if="drawerOpen" class="drawer-backdrop" @click="drawerOpen = false" />

    <main class="app-main">
      <div v-if="upgradeAvailable" class="upgrade-bar" role="status">
        <span>{{ t('shell.upgradeAvailable') }}</span>
        <button type="button" class="k-btn k-btn--sm" @click="reloadPage">{{ t('common.refresh') }}</button>
      </div>
      <div class="app-content">
        <!-- 页面状态跨页保留：草稿要能在「未应用的改动」里累积（同页回来不丢输入） -->
        <p v-if="liveLabel === 'offline'" class="live-note" role="status">{{ t('pending.liveOffline') }}</p>
        <p v-else-if="liveLabel === 'paused'" class="live-note paused" role="status">{{ t('pending.livePaused') }}</p>
        <p v-if="lastApplyNotice" class="apply-notice" role="status">
          {{ lastApplyNotice }}
          <button type="button" class="notice-close" @click="setLastApplyNotice(null)">×</button>
        </p>
        <div class="page-lock" :class="{ locked: pendingApplying }">
          <p v-if="pendingApplying" class="lock-note" role="status">{{ t('pending.locked') }}</p>
          <router-view v-slot="{ Component }">
            <keep-alive>
              <component :is="Component" />
            </keep-alive>
          </router-view>
        </div>
      </div>
    </main>
  </div>
</template>

<style scoped>
.live-note { margin: 0 0 8px; padding: 6px 10px; border-radius: 8px; border: 1px solid rgba(248,113,113,.35); background: rgba(248,113,113,.12); color: #f87171; font-size: 12px; }
.live-note.paused { border-color: rgba(251,191,36,.35); background: rgba(251,191,36,.12); color: #fbbf24; }
.apply-notice { margin: 0 0 10px; padding: 8px 12px; border-radius: 8px; border: 1px solid rgba(251,191,36,.35); background: rgba(251,191,36,.12); color: #fbbf24; font-size: 12px; display: flex; gap: 8px; align-items: center; }
.notice-close { margin-left: auto; background: none; border: 0; color: inherit; cursor: pointer; font-size: 14px; line-height: 1; }
.page-lock.locked :deep(*) { pointer-events: none; }
.page-lock .lock-note { position: fixed; top: 12px; left: 50%; transform: translateX(-50%); z-index: 60; padding: 6px 12px; border-radius: 8px; background: rgba(251,191,36,.15); color: #fbbf24; font-size: 12px; }
.pending-chip {
  position: fixed;
  bottom: 18px;
  right: 18px;
  z-index: 40;
  padding: 6px 14px;
  border-radius: 999px;
  border: 1px solid var(--khaen-ok-line);
  background: var(--khaen-ok-bg);
  color: var(--khaen-ok-text);
  font-size: 12px;
  cursor: pointer;
}
.pending-mask {
  position: fixed; inset: 0; z-index: 3600;
  display: flex; align-items: flex-start; justify-content: flex-end;
  background: rgba(0, 0, 0, 0.5);
  padding: 64px 18px 18px;
}
.pending-panel {
  width: min(620px, 100%);
  max-height: 80vh;
  overflow-y: auto;
  display: flex; flex-direction: column; gap: 10px;
  padding: 16px 18px;
  border-radius: 14px;
  border: 1px solid var(--khaen-border-strong);
  background: var(--khaen-panel);
}
.pending-panel h3 { margin: 0; font-size: 15px; }
.pending-group__name { font-size: 12px; color: var(--khaen-text-muted); margin: 6px 0 4px; }
.pending-error { color: var(--khaen-danger); }
.pending-actions { margin-top: 6px; gap: 8px; }
.pending-applied { margin-top: 8px; }
.pending-applied__row { padding: 6px 0; border-top: 1px dashed rgba(143,163,184,.25); }
.pending-applied__list { margin: 4px 0 0; padding-left: 16px; color: var(--khaen-text-secondary); }

.topbar__version {
  display: inline-flex;
  align-items: baseline;
  gap: var(--khaen-space-1);
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--khaen-text-muted);
  font-size: var(--khaen-font-aux);
}

/* 窄屏只留版本值（v0.1.2），避免「版本 v0…」被截断 */
@media (max-width: 767px) {
  .topbar__version-label {
    display: none;
  }
}

.menu-line {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}

.menu-line__flag {
  margin-left: auto;
  padding-left: 16px;
  color: var(--khaen-text-muted);
  font-size: 11px;
}
</style>
