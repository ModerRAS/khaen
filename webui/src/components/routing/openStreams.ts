/**
 * 路由矩阵「流分组展开集合」的纯逻辑（2026-12-13 用户缺陷）。
 *
 * 旧实现（RoutingView.vue load()）每次刷新都执行
 *   openStreams = new Set([第一个流])
 * 结果：① 首屏只有第一个流展开，其余全折叠；② 用户改完一个格子、应用成功后 load()
 * 重跑，展开状态被冲掉——用户看到「配置一下它自己又变回折叠」。
 *
 * 现语义（唯一的真相，改动前先读这里）：
 * 1. **首次加载：所有流展开**（流数量少，用户就是要看每个流的通道详情）；
 * 2. **之后任何 load()：展开状态原样保留**——只把「数据里已经消失的流」从展开集合里删掉，
 *    新出现的流默认展开；仍然存在的流**不新增也不减少**（改一格后刷新 = 集合完全相同）；
 * 3. 折叠/展开只由用户操作（toggleStream / expandAll / collapseAll）改变，load() 不得覆盖。
 *
 * 为什么还要 known：新出现的流没有「用户意图」可继承，默认展开与首次加载一致；
 * 消失的 id 留在 known 里，避免「流暂时消失又回来」时把用户折叠过的流重新展开。
 */

/** 一次加载后的展开集合 + 已知流 id 集合（known 只增不减，见文件头注释）。 */
export interface StreamOpenState {
  /** 当前应展开的流 id。 */
  open: Set<string>
  /** 已经出现过的流 id（用于判断「新出现的流」）。 */
  known: Set<string>
}

/** 首次加载：全部展开。 */
export function initialOpenStreams(ids: readonly string[]): StreamOpenState {
  const open = new Set<string>()
  const known = new Set<string>()
  for (const id of ids) {
    open.add(id)
    known.add(id)
  }
  return { open, known }
}

/**
 * 刷新（load() 成功拿到新矩阵）后重算展开集合。
 *
 * @param previousOpen 上一次的展开集合（用户操作后的真实状态）
 * @param knownIds     已经出现过的流 id（初始与首次加载相同）
 * @param ids          新数据里的流 id，按后端顺序
 */
export function reconcileOpenStreams(
  previousOpen: ReadonlySet<string>,
  knownIds: ReadonlySet<string>,
  ids: readonly string[]
): StreamOpenState {
  const open = new Set<string>()
  for (const id of ids) {
    // 已知流：沿用用户状态；新出现的流：默认展开（与首次加载一致）。
    if (previousOpen.has(id) || !knownIds.has(id)) {
      open.add(id)
    }
  }
  const known = new Set(knownIds)
  for (const id of ids) {
    known.add(id)
  }
  return { open, known }
}

/** 用户点流名：切换单个流的展开状态。 */
export function toggleOpenStream(previousOpen: ReadonlySet<string>, id: string): Set<string> {
  const open = new Set(previousOpen)
  if (open.has(id)) {
    open.delete(id)
  } else {
    open.add(id)
  }
  return open
}
