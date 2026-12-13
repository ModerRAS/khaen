/**
 * 分组折叠状态的 Vue 包装（task-30）。
 *
 * 语义全在 ./collapsedGroups.ts 的纯函数里（node --test 锁住）；这里只做三件事：
 * 1. 首次 setup 时从 localStorage 读回用户的选择（刷新后保持）；
 * 2. 暴露 isOpen / toggle 给模板；
 * 3. 每次 toggle 落盘。storage 不可用（隐私模式/配额）只影响「刷新后保持」，不影响本次会话。
 *
 * 为什么不把状态放进 Pinia：折叠状态是「这个页面这一屏」的纯 UI 状态，
 * 页面之间不共享，跨页共享反而会串（devices 的 'input' 与 attrs 没有关系）。
 */
import { ref, watch } from 'vue'
import {
  groupStorageKey,
  initialOpenGroups,
  parseStoredGroups,
  reconcileOpenGroups,
  serializeOpenGroups,
  toggleOpenGroup,
  type GroupOpenState
} from './collapsedGroups'

export interface CollapsedGroups {
  /** 某组是否展开。 */
  isOpen: (id: string) => boolean
  /** 用户点标题：切换该组并落盘。 */
  toggle: (id: string) => void
}

function readStorage(key: string): string | null {
  try {
    return window.localStorage.getItem(key)
  } catch {
    // 隐私模式 / 禁用 storage：当作没有记录，页面仍然可用（只是刷新不保持）。
    return null
  }
}

function writeStorage(key: string, value: string): void {
  try {
    window.localStorage.setItem(key, value)
  } catch {
    // 落盘失败不影响本次会话的折叠；不弹错（折叠不是关键功能）。
  }
}

/**
 * @param pageId    页面标识（devices / attrs），决定 storage 键
 * @param ids       页面上分组的 id，按渲染顺序
 * @param openFirst 首次加载是否只展开第一组（false = 全部收起，留给「展开第一组也太长」的页面）
 */
export function useCollapsedGroups(pageId: string, ids: readonly string[], openFirst = true): CollapsedGroups {
  const storageKey = groupStorageKey(pageId)

  const stored: GroupOpenState | null = parseStoredGroups(readStorage(storageKey), ids)
  const initial: GroupOpenState = stored ?? initialOpenGroups(ids, openFirst)

  const open = ref<ReadonlySet<string>>(initial.open)
  const known = ref<ReadonlySet<string>>(initial.known)

  // 组集合变了（将来若按数据动态分组）：已存在的组沿用用户选择，新组默认收起。
  watch(
    () => ids.join('\u0000'),
    () => {
      const next = reconcileOpenGroups(open.value, known.value, ids)
      open.value = next.open
      known.value = next.known
    }
  )

  function isOpen(id: string): boolean {
    return open.value.has(id)
  }

  function toggle(id: string): void {
    open.value = toggleOpenGroup(open.value, id)
    writeStorage(storageKey, serializeOpenGroups(open.value))
  }

  return { isOpen, toggle }
}
