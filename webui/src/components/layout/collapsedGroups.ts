/**
 * 手机端「分组折叠」的纯逻辑（task-30 / 2026-12-13，用户口径「移动端每个页面要短、要能一眼看完」）。
 *
 * 为什么要有这个文件：/devices 与 /attrs 在 412 宽下 3100–4500px 高，用户一屏只能看到表格的几行。
 * 做法是 <768px 把长内容收成「分组标题 + 摘要」，点标题展开；≥768px 一处不改（还是完整表格）。
 * 折叠状态必须**跨刷新保留**（否则用户每刷新一次就要重新点开）。
 *
 * 这里只有纯函数：没有 Vue、没有 DOM、没有 localStorage。视图层（useCollapsedGroups.ts /
 * MobileGroup.vue）负责渲染与读写 storage，所以这里的语义可以用 node --test 直接锁住。
 *
 * 语义（唯一的真相，改动前先读这里）：
 * 1. **首次加载**（storage 里没有记录）：按页面策略来——要么只展开第一组（openFirst = true），
 *    要么全部收起（openFirst = false）。默认视图必须短：绝不允许「全部展开」。
 * 2. **之后任何刷新**：已存在的组**原样沿用用户的选择**，只有用户点击才能改；
 *    新出现的组默认**收起**（后端多给一组，不应该把手机页面撑长）；
 *    消失的 id 从展开集合里删掉，但留在 known 里——它再回来时恢复用户的选择，而不是被当成新组。
 * 3. 「用户全折叠」与「没有存过」必须区分开：前者序列化成 []（解析出空集合），
 *    后者解析成 null（回退到首次加载策略）。否则用户把一组收起来、刷新后被默认策略重新撑开。
 */

/** 一次加载后的展开集合 + 已知组 id 集合（known 只增不减，见文件头注释）。 */
export interface GroupOpenState {
  /** 当前应展开的组 id。 */
  open: Set<string>
  /** 已经出现过的组 id（用于判断「新出现的组」）。 */
  known: Set<string>
}

/** localStorage 键前缀（带 schema 版本：组名/组数变化时直接换版本，不读旧语义）。 */
export const GROUP_STORAGE_PREFIX = 'khaen.ui.groups.v1.'

/** 某个页面的折叠状态存储键。 */
export function groupStorageKey(pageId: string): string {
  return GROUP_STORAGE_PREFIX + pageId
}

/**
 * 首次加载（storage 里没有该页记录）。
 *
 * @param ids     页面上的组 id，按渲染顺序
 * @param openFirst true = 只展开第一组；false = 全部收起（页面更长的那组适合全收起）
 */
export function initialOpenGroups(ids: readonly string[], openFirst = true): GroupOpenState {
  const open = new Set<string>()
  const known = new Set<string>()
  for (const id of ids) {
    known.add(id)
  }
  if (openFirst && ids.length > 0) {
    open.add(ids[0])
  }
  return { open, known }
}

/** 某组当前是否展开。 */
export function isGroupOpen(open: ReadonlySet<string>, id: string): boolean {
  return open.has(id)
}

/** 用户点标题：只切换这一个组，不改入参集合。 */
export function toggleOpenGroup(previousOpen: ReadonlySet<string>, id: string): Set<string> {
  const open = new Set(previousOpen)
  if (open.has(id)) {
    open.delete(id)
  } else {
    open.add(id)
  }
  return open
}

/** 落 storage 的字符串（排序后序列化：同样的集合永远得到同样的字符串，便于比对/测试）。 */
export function serializeOpenGroups(open: ReadonlySet<string>): string {
  return JSON.stringify([...open].sort())
}

/**
 * 读回 storage。
 *
 * 返回 null = **没有可用的记录**（没有键 / 空串 / 坏 JSON / 不是数组），调用方回退到首次加载策略；
 * 返回空集合 = 用户自己把组全收起来了，必须原样尊重。
 * 未知 id（旧版本遗留、已下线的组）直接丢弃：不能让旧键把不存在的组算进展开集合。
 */
export function parseStoredGroups(raw: string | null, ids: readonly string[]): GroupOpenState | null {
  if (raw === null || raw.trim().length === 0) {
    return null
  }
  let parsed: unknown
  try {
    parsed = JSON.parse(raw)
  } catch {
    return null
  }
  if (!Array.isArray(parsed)) {
    return null
  }
  const known = new Set(ids)
  const open = new Set<string>()
  for (const item of parsed) {
    if (typeof item === 'string' && known.has(item)) {
      open.add(item)
    }
  }
  return { open, known }
}

/**
 * 刷新（数据/组集合变了）后重算展开集合。
 *
 * 已存在的组沿用用户状态；**新出现的组默认收起**（与「手机页面要短」一致，
 * 也与首次加载只开一组同源）；消失的组从 open 删掉但保留在 known 里。
 */
export function reconcileOpenGroups(
  previousOpen: ReadonlySet<string>,
  knownIds: ReadonlySet<string>,
  ids: readonly string[]
): GroupOpenState {
  const open = new Set<string>()
  for (const id of ids) {
    if (knownIds.has(id) && previousOpen.has(id)) {
      open.add(id)
    }
  }
  const known = new Set<string>(knownIds)
  for (const id of ids) {
    known.add(id)
  }
  return { open, known }
}
