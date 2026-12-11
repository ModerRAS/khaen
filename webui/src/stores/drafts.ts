/** 草稿检查器：把 useResource 的字段级 dirty 暴露到 Pinia devtools（只读诊断，不参与业务）。 */
import { defineStore } from 'pinia'
import type { FieldDiff } from '@/composables/useResource'

export interface DraftReport {
  id: string
  dirty: FieldDiff[]
  at: number
}

export const useDraftInspectorStore = defineStore('draftInspector', {
  state: () => ({ resources: {} as Record<string, DraftReport> }),
  actions: {
    report(id: string, dirty: FieldDiff[]): void {
      this.resources[id] = { id, dirty, at: Date.now() }
    }
  }
})
