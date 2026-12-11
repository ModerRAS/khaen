/**
 * useResource：把「服务端真值」与「本地草稿」形式化。
 *
 * - data：只读，服务端回读的真值（视图显示「当前」只许读它）；
 * - draft：本地草稿（视图编辑只许改它）；
 * - dirty：字段级差异列表 [{path, from, to}]，不是布尔；
 * - commit()：写草稿 → 强制 readback → 逐字段比对 → 返回 field-level mismatch；
 * - rollback()：草稿回到上一次服务端真值。
 *
 * 纪律：视图不得给 data 赋值（data 已 readonly 包装）；提交失败必须把 daemon 的
 * code/message 原样带出，不能吞成「未知错误」。
 */
import { computed, readonly, ref, watch, type ComputedRef, type Ref } from 'vue'

export interface FieldDiff {
  /** 字段路径，例如 streams[0].channels、outputs[2].role */
  path: string
  from: unknown
  to: unknown
}

export interface ResourceError {
  code: string | null
  message: string
}

export interface ResourceCommitResult {
  ok: boolean
  /** 写完后 readback 与本次写入值的字段级差异 */
  mismatch: FieldDiff[]
  error: ResourceError | null
}

export interface UseResourceOptions<T> {
  /** 读服务端真值（readback 用同一个函数） */
  read: () => Promise<T>
  /** 写草稿；失败必须 throw（保留原始 code/message） */
  write: (draft: T) => Promise<void>
  /** 可选：外部已有的服务端只读源（如 computed） */
  data?: Ref<T | null> | ComputedRef<T | null>
  /** 可选：外部已有的草稿 ref */
  draft?: Ref<T | null>
  /** 可选：把字段级 dirty 报告给 devtools（例如 Pinia 的 draftInspector）。 */
  report?: (dirty: FieldDiff[]) => void
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

export function cloneValue<T>(value: T): T {
  // 不用 structuredClone：Vue 的 reactive proxy 会抛 DataCloneError。
  if (Array.isArray(value)) {
    return value.map((item) => cloneValue(item)) as unknown as T
  }
  if (isRecord(value)) {
    const out: Record<string, unknown> = {}
    for (const [key, item] of Object.entries(value)) {
      out[key] = cloneValue(item)
    }
    return out as T
  }
  return value
}

/** 深比较，返回字段级差异（数组按下标、对象按键；缺失键记 undefined）。 */
export function diffFields(from: unknown, to: unknown, base = ''): FieldDiff[] {
  if (Object.is(from, to)) {
    return []
  }
  if (Array.isArray(from) || Array.isArray(to)) {
    const left = Array.isArray(from) ? from : []
    const right = Array.isArray(to) ? to : []
    const out: FieldDiff[] = []
    const length = Math.max(left.length, right.length)
    for (let index = 0; index < length; index += 1) {
      const path = base + '[' + String(index) + ']'
      out.push(...diffFields(left[index], right[index], path))
    }
    return out
  }
  if (isRecord(from) || isRecord(to)) {
    const left = isRecord(from) ? from : {}
    const right = isRecord(to) ? to : {}
    const keys = new Set([...Object.keys(left), ...Object.keys(right)])
    const out: FieldDiff[] = []
    for (const key of keys) {
      const path = base.length === 0 ? key : base + '.' + key
      out.push(...diffFields(left[key], right[key], path))
    }
    return out
  }
  return [{ path: base, from, to }]
}

function describeError(cause: unknown): ResourceError {
  if (isRecord(cause)) {
    const code = typeof cause.code === 'string' ? cause.code : null
    const message = typeof cause.message === 'string' ? cause.message : String(cause)
    return { code, message }
  }
  return { code: null, message: cause instanceof Error ? cause.message : String(cause) }
}

export interface Resource<T> {
  data: Readonly<Ref<T | null>>
  draft: Ref<T | null>
  dirty: ComputedRef<FieldDiff[]>
  busy: Ref<boolean>
  load: () => Promise<T | null>
  commit: () => Promise<ResourceCommitResult>
  rollback: () => void
}

export function useResource<T>(options: UseResourceOptions<T>): Resource<T> {
  const internalData = ref<T | null>(null) as Ref<T | null>
  const internalDraft = ref<T | null>(null) as Ref<T | null>
  const busy = ref(false)

  const dataSource: Ref<T | null> | ComputedRef<T | null> = options.data ?? internalData
  const draftRef: Ref<T | null> = options.draft ?? internalDraft

  const dirty = computed<FieldDiff[]>(() => diffFields(dataSource.value, draftRef.value))
  if (options.report !== undefined) {
    watch(dirty, (value) => options.report?.(value.map((item) => ({ ...item }))), { immediate: true })
  }

  async function load(): Promise<T | null> {
    const fresh = await options.read()
    if (options.data === undefined) {
      internalData.value = fresh
    }
    if (options.draft === undefined) {
      internalDraft.value = cloneValue(fresh)
    }
    return fresh
  }

  async function commit(): Promise<ResourceCommitResult> {
    const current = draftRef.value
    if (current === null) {
      return { ok: true, mismatch: [], error: null }
    }
    const expected = cloneValue(current)
    busy.value = true
    try {
      await options.write(cloneValue(expected))
    } catch (cause) {
      busy.value = false
      return { ok: false, mismatch: [], error: describeError(cause) }
    }
    try {
      const fresh = await options.read()
      if (options.data === undefined) {
        internalData.value = fresh
      }
      const mismatch = diffFields(expected, fresh)
      if (mismatch.length === 0 && options.draft === undefined) {
        internalDraft.value = cloneValue(fresh)
      }
      busy.value = false
      return { ok: mismatch.length === 0, mismatch, error: null }
    } catch (cause) {
      busy.value = false
      return { ok: false, mismatch: [], error: describeError(cause) }
    }
  }

  function rollback(): void {
    if (options.draft === undefined) {
      internalDraft.value = dataSource.value === null ? null : cloneValue(dataSource.value)
    }
  }

  return {
    data: readonly(dataSource) as unknown as Readonly<Ref<T | null>>,
    draft: draftRef,
    dirty,
    busy,
    load,
    commit,
    rollback
  }
}
