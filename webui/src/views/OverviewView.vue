<script setup lang="ts">
/**
 * 概览页（终版设计 prototype-v2/index.html）。
 *
 * 只回答两件事：**现在正常吗**、**有事要做吗**。
 * 数据源唯一：GET /api/status（共享 5s 轮询）。字段缺失一律「未知」，不补 0、不推测。
 */
import { computed, onMounted } from 'vue'
import { useI18n } from 'vue-i18n'
import RefreshButton from '@/components/RefreshButton.vue'
import { refreshStatus, statusState } from '@/stores/status'

const { t } = useI18n({ useScope: 'global' })

const data = computed(() => statusState.data)

const runValue = computed(() => data.value?.state.value ?? t('overviewV2.unknown'))
const runTone = computed<'ok' | 'warn' | 'bad'>(() => {
  const value = data.value?.state.value ?? null
  if (value === null) return 'warn'
  if (value === 'running') return 'ok'
  if (value === 'faulted') return 'bad'
  return 'warn'
})

const mutedText = computed(() => {
  const muted = data.value?.state.muted ?? null
  if (muted === null) return t('overviewV2.unknown')
  return muted ? t('overviewV2.muted') : t('overviewV2.unmuted')
})

/** 采样率显示：整 kHz 用 kHz（48000 → 48 kHz），否则原样 Hz。 */
const clockRate = computed(() => {
  const format = data.value?.format
  const rate = format?.device_rate ?? format?.plan_rate ?? null
  if (rate === null) return t('overviewV2.unknown')
  return rate % 1000 === 0 ? String(rate / 1000) + ' kHz' : String(rate) + ' Hz'
})

const clockAsserted = computed<boolean | null>(() => data.value?.format.rate_asserted ?? null)

const clockBadge = computed(() =>
  clockAsserted.value === null
    ? t('overviewV2.unknown')
    : clockAsserted.value
      ? t('overviewV2.asserted')
      : t('overviewV2.notAsserted')
)

const faultText = computed(() => data.value?.state.last_error ?? t('overviewV2.noFault'))
const hasFault = computed(() => (data.value?.state.last_error ?? null) !== null)

const todoBadge = computed(() => (hasFault.value ? 'bad' : data.value?.state.muted === true ? 'warn' : 'ok'))
const todoText = computed(() => {
  if (hasFault.value) return t('overviewV2.todoFault', { reason: faultText.value })
  if (data.value?.state.muted === true) return t('overviewV2.todoMuted')
  return t('overviewV2.todoNone')
})

function num(value: number | null | undefined): string {
  if (value === null || value === undefined) return t('overviewV2.unknown')
  return value.toLocaleString('en-US')
}

onMounted(() => {
  void refreshStatus()
})
</script>

<template>
  <div class="overview-v2">
    <header class="k-pagehead">
      <h1>{{ t('overviewV2.title') }}</h1>
      <div class="sub">{{ t('overviewV2.sub') }}</div>
      <span class="k-spacer" />
      <span class="k-own k-own--readonly">{{ t('overviewV2.readonly') }}</span>
      <RefreshButton :busy="statusState.refreshing" @click="refreshStatus" />
    </header>

    <p v-if="statusState.data === null && statusState.phase === 'loading'" class="k-small k-dim">
      {{ t('overviewV2.loading') }}
    </p>

    <section class="k-grid c4 tiles">
      <div class="k-card">
        <div class="k-tile">
          <div class="t">{{ t('overviewV2.tileRun') }}</div>
          <div class="v big" :class="'tone--' + runTone">{{ runValue }}</div>
        </div>
        <div class="src">{{ t('overviewV2.srcRun') }}</div>
      </div>
      <div class="k-card">
        <div class="k-tile">
          <div class="t">{{ t('overviewV2.tileMuted') }}</div>
          <div class="v big">{{ mutedText }}</div>
        </div>
        <div class="src">{{ t('overviewV2.srcMuted') }}</div>
      </div>
      <div class="k-card">
        <div class="k-tile">
          <div class="t">{{ t('overviewV2.tileClock') }}</div>
          <div class="v big">{{ clockRate }}</div>
          <span class="k-badge tile-badge" :class="clockAsserted === true ? 'ok' : clockAsserted === false ? 'warn' : ''">
            {{ clockBadge }}
          </span>
        </div>
        <div class="src">{{ t('overviewV2.srcClock') }}</div>
      </div>
      <div class="k-card">
        <div class="k-tile">
          <div class="t">{{ t('overviewV2.tileFault') }}</div>
          <div class="v big" :class="{ 'tone--bad': hasFault, 'v--wrap': hasFault }">{{ faultText }}</div>
        </div>
        <div class="src">{{ t('overviewV2.srcFault') }}</div>
      </div>
    </section>

    <section class="k-grid c2">
      <div class="k-card">
        <h3>{{ t('overviewV2.inputTitle') }}</h3>
        <div class="src">{{ t('overviewV2.srcInput') }}</div>
        <div class="facts">
          <div class="k-between k-small">
            <span class="k-muted">{{ t('overviewV2.packets') }}</span>
            <span class="k-mono">{{ num(data?.input.packets) }}</span>
          </div>
          <div class="k-between k-small">
            <span class="k-muted">{{ t('overviewV2.underruns') }}</span>
            <span class="k-mono">{{ num(data?.input.underruns) }}</span>
          </div>
          <div class="k-between k-small">
            <span class="k-muted">{{ t('overviewV2.jitter') }}</span>
            <span class="k-mono">
              {{ data?.input.jitter_fill === null || data?.input.jitter_fill === undefined
                ? t('overviewV2.unknown')
                : t('overviewV2.frames', { count: data.input.jitter_fill }) }}
            </span>
          </div>
        </div>
      </div>

      <div class="k-card">
        <h3>{{ t('overviewV2.outputTitle') }}</h3>
        <div class="src">{{ t('overviewV2.srcOutput') }}</div>
        <div class="facts">
          <div class="k-between k-small">
            <span class="k-muted">{{ t('overviewV2.blocks') }}</span>
            <span class="k-mono">{{ num(data?.output.blocks) }}</span>
          </div>
          <div class="k-between k-small">
            <span class="k-muted">{{ t('overviewV2.xruns') }}</span>
            <span class="k-mono">{{ num(data?.output.xruns) }}</span>
          </div>
          <div class="k-between k-small">
            <span class="k-muted">{{ t('overviewV2.outErrors') }}</span>
            <span class="k-mono">{{ num(data?.output.out_errors) }}</span>
          </div>
        </div>
      </div>
    </section>

    <section class="k-card">
      <div class="k-between">
        <h3>{{ t('overviewV2.todoTitle') }}</h3>
        <span class="k-badge" :class="todoBadge">{{ todoText }}</span>
      </div>
      <p class="hint todo-hint">{{ t('overviewV2.todoHint') }}</p>
    </section>
  </div>
</template>

<style scoped>
.overview-v2 {
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.tiles .k-card {
  padding: 16px;
}

.src {
  margin-top: 10px;
  font-family: var(--khaen-font-mono);
  font-size: var(--khaen-font-micro);
  color: var(--khaen-text-muted);
}

.facts {
  display: flex;
  flex-direction: column;
  gap: 8px;
  margin-top: 14px;
}

.tile-badge {
  margin-top: 8px;
}

.v.big {
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

/*
 * 故障原文是**一整句 daemon message**，不能按短数字处理：
 * 2026-12-13 验收发现它被 nowrap+ellipsis 截成一行省略号，手机上等于看不到失败原因。
 * 有故障时改成可换行的小字号块（值仍然原样，不截断）。
 */
.v--wrap {
  white-space: normal;
  overflow: visible;
  text-overflow: clip;
  font-size: 14px;
  line-height: 1.45;
  overflow-wrap: anywhere;
}

.tone--ok { color: var(--khaen-success); }
.tone--warn { color: var(--khaen-warning); }
.tone--bad { color: var(--khaen-danger); }

.todo-hint {
  margin-top: 8px;
}

@media (max-width: 767px) {
  .tiles {
    grid-template-columns: minmax(0, 1fr);
  }

  /* 「来源：status.state」这类技术来源行在手机上是纯高度浪费（用户口径：移动端要短）。 */
  .src {
    display: none;
  }

  .tiles .k-card {
    padding: 12px;
  }
}
</style>
