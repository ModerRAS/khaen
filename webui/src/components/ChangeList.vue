<script setup lang="ts">
/**
 * 变更清单（P1：页内版）。
 *
 * 语义先对齐（lead 2026-12-10）：khaen 的两阶段里**没有「保存但没生效」**这一档——
 * prepare 只是服务端草稿，commit 同时生效 + 写 model.json。所以这里只叫「清单 / 应用 / 放弃」，
 * 不出现「保存」按钮（那会撒谎）。
 *
 * 行格式固定：位置 · 旧值 → 新值。旧值一律来自 daemon 回读（不是草稿）。
 */
import { useI18n } from 'vue-i18n'

const { t } = useI18n({ useScope: 'global' })

export interface ChangeItem {
  key: string
  /** 位置：例如 「Zidoo · L → 0 L 左前置」 */
  label: string
  /** 旧值（daemon 回读，缺失写「未知」/「未连接」，不写 0） */
  from: string
  /** 新值（本地草稿） */
  to: string
}

withDefaults(defineProps<{ items: ChangeItem[]; open?: boolean }>(), { open: false })
</script>

<template>
  <details class="change-list" :open="open">
    <summary>{{ t('changeList.title', { count: items.length }) }}</summary>
    <p v-if="items.length === 0" class="k-small k-dim">{{ t('changeList.empty') }}</p>
    <table v-else class="k-table">
      <thead>
        <tr>
          <th>{{ t('changeList.colWhere') }}</th>
          <th>{{ t('changeList.colChange') }}</th>
        </tr>
      </thead>
      <tbody>
        <tr v-for="item in items" :key="item.key">
          <td>{{ item.label }}</td>
          <td class="k-mono">{{ item.from }} → {{ item.to }}</td>
        </tr>
      </tbody>
    </table>
    <div v-if="$slots.actions" class="k-row actions">
      <slot name="actions" />
    </div>
  </details>
</template>

<style scoped>
.change-list {
  border: 1px solid var(--khaen-border);
  border-radius: 10px;
  padding: 10px 14px;
  background: var(--khaen-panel);
}
.change-list summary { cursor: pointer; font-size: 13px; color: var(--khaen-text-secondary); }
.change-list table { margin-top: 8px; }
.change-list .actions { margin-top: 10px; gap: 8px; justify-content: flex-end; }
</style>
