<script setup lang="ts">
/**
 * 日志页（终版设计 prototype-v2/logs.html）——模型里的「诊断页」：只回答「出了什么事」。
 *
 * 数据：GET /api/system/logs?unit=daemon|rt-host&lines=N（journalctl 最近 N 行，只读）。
 * 过滤：daemon 只接受 unit/lines，输出**不带级别**；所以「warn / error」是按文本关键字过滤，
 *       页面上写明这一点，不让用户误以为是日志级别字段。
 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import RefreshButton from '@/components/RefreshButton.vue'
import {
  refreshSystemLogs,
  setSystemLogsAutoRefresh,
  setSystemLogsLines,
  setSystemLogsUnit,
  startSystemLogs,
  stopSystemLogs,
  systemLogsState
} from '@/stores/system'
import { LOG_LINE_OPTIONS, type LogUnit } from '@/api/system'

const { t } = useI18n({ useScope: 'global' })
const state = systemLogsState

type Filter = 'all' | 'warn' | 'error'
const filter = ref<Filter>('all')

const rawLines = computed<string[]>(() => state.data?.lines ?? [])

/** 关键字过滤：只认行文本里出现 warn/error（大小写不敏感），不是日志级别。 */
const lines = computed<string[]>(() => {
  if (filter.value === 'all') return rawLines.value
  const needle = filter.value
  return rawLines.value.filter((line) => line.toLowerCase().includes(needle))
})

const unavailable = computed(() => state.phase === 'error' && state.error?.category === 'unavailable')
const reason = computed(() => state.error?.reason ?? state.error?.detail ?? state.data?.reason ?? null)

function onUnit(value: LogUnit): void {
  setSystemLogsUnit(value)
}

function onLines(value: number): void {
  setSystemLogsLines(value)
}

function toggleAuto(): void {
  setSystemLogsAutoRefresh(!state.autoRefresh)
}

onMounted(() => {
  startSystemLogs()
})

onBeforeUnmount(() => {
  stopSystemLogs()
})
</script>

<template>
  <div class="logs-v2">
    <header class="k-pagehead">
      <h1>{{ t('logsV2.title') }}</h1>
      <div class="sub">{{ t('logsV2.sub') }}</div>
      <span class="k-spacer" />
      <span class="k-own k-own--readonly">{{ t('logsV2.readonly') }}</span>
      <RefreshButton :busy="state.loading" @click="refreshSystemLogs()" />
    </header>

    <section class="k-card">
      <div class="k-between">
        <h3>{{ t('logsV2.cardTitle') }}</h3>
        <div class="k-row tools">
          <div class="k-chips" role="group">
            <button
              v-for="option in (['all', 'warn', 'error'] as const)"
              :key="option"
              class="k-chip"
              :class="{ on: filter === option }"
              type="button"
              @click="filter = option"
            >
              {{ t('logsV2.filter.' + option) }}
            </button>
          </div>
          <select class="small-select" :value="state.unit" @change="onUnit(($event.target as HTMLSelectElement).value as LogUnit)">
            <option value="daemon">khaen-daemon</option>
            <option value="rt-host">khaen-rt-host</option>
          </select>
          <select class="small-select" :value="state.lines" @change="onLines(Number(($event.target as HTMLSelectElement).value))">
            <option v-for="option in LOG_LINE_OPTIONS" :key="option" :value="option">{{ option }}</option>
          </select>
          <button class="k-btn k-btn--sm ghost" type="button" :class="{ on: state.autoRefresh }" @click="toggleAuto">
            {{ t('logsV2.autoRefresh') }}
          </button>
        </div>
      </div>

      <p class="k-small k-dim">{{ t('logsV2.filterNote') }}</p>

      <p v-if="unavailable" class="k-small warn">
        {{ t('logsV2.unavailable') }}<span v-if="reason !== null"> — {{ reason }}</span>
      </p>
      <p v-else-if="lines.length === 0" class="k-small k-dim">{{ t('logsV2.empty') }}</p>
      <ol v-else class="log-lines">
        <li v-for="(line, index) in lines" :key="index" class="log-line">{{ line }}</li>
      </ol>

      <div class="k-row footer k-small k-dim">
        <span>{{ t('logsV2.count', { count: lines.length, total: rawLines.length }) }}</span>
        <span class="k-spacer" />
        <span v-if="state.autoRefresh">{{ t('logsV2.autoOn') }}</span>
      </div>
    </section>
  </div>
</template>

<style scoped>
.logs-v2 { display: flex; flex-direction: column; gap: 14px; }
h3 { margin: 0; font-size: 15px; }
.tools { gap: 8px; flex-wrap: wrap; align-items: center; }
.k-chips { display: inline-flex; gap: 6px; }
.k-chip {
  border: 1px solid var(--khaen-border); border-radius: 999px;
  padding: 4px 12px; background: transparent; color: var(--khaen-text-secondary);
  font-size: 12px; cursor: pointer;
}
.k-chip.on { border-color: var(--khaen-ok-line); background: var(--khaen-ok-bg); color: var(--khaen-ok-text); }
.small-select {
  padding: 4px 8px; border-radius: 8px; border: 1px solid var(--khaen-border);
  background: var(--khaen-bg); color: var(--khaen-text); font-size: 12px;
}
.log-lines {
  margin: 10px 0 0; padding: 12px 14px; list-style: none;
  background: var(--khaen-bg); border: 1px solid var(--khaen-border); border-radius: 10px;
  max-height: 560px; overflow: auto;
}
.log-line {
  font-family: var(--khaen-font-mono); font-size: 12px; line-height: 1.6;
  color: var(--khaen-text-secondary); white-space: pre-wrap; word-break: break-all;
}
.footer { margin-top: 10px; }
.warn { color: var(--khaen-warning); }
</style>
