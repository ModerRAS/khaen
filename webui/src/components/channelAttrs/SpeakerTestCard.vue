<script setup lang="ts">
/**
 * 逐喇叭测试卡（通道属性页底部，**唯一发声入口**）。
 *
 * 契约：POST /api/speaker-test { dac, ms, db, kind, audible, confirm }、POST /api/speaker-test/stop。
 * 规则（lead 2026-12-10 裁决）：
 * - 每行 = 角色名 + DAC 号 + ▶/■；右上「全部依次测」；
 * - 单次 2 s、−30 dBFS、显式 confirm；
 * - 同一时刻只允许一路在响；
 * - 「全部依次测」只能由用户点击触发（不自动播放），且随时可停；
 * - 能力门禁（B3）：先读 /api/meta 的 speaker_test 能力，daemon 明确说「未接线」时**预先禁用**并写出
 *   daemon 的原因（默认部署 KHAEN_SPEAKER_TEST 未开时点击必 503 not_wired —— 不许「点了才失败」）。
 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { audioProfileState, startSpeakerTest, stopSpeakerTest } from '@/stores/audioProfile'
import { ensureMeta, metaSpeakerTestReason, metaSpeakerTestState } from '@/stores/meta'
import type { ChannelAttrRow } from '@/api/channelAttrs'

const props = withDefaults(
  defineProps<{
    rows: ChannelAttrRow[]
    /** 单次播放时长（ms）：默认 1500（lead 裁决）。 */
    singleMs?: number
    /** 「全部依次测」每只时长（ms）：默认 1200。 */
    sweepMs?: number
  }>(),
  { singleMs: 1500, sweepMs: 1200 }
)

const { t } = useI18n({ useScope: 'global' })

onMounted(() => {
  // 能力快照通常已由 AppShell 预热；直接深链进入 /attrs 时这里保证也有数据。
  void ensureMeta()
})

/**
 * 测试音能力（B3）：wired 才允许点；not_wired 预先禁用并显示 daemon 原因；
 * unknown（老 daemon 没上报该字段）= 不禁用但如实标注「未上报」，不冒充可用。
 */
const capability = computed(() => metaSpeakerTestState())
const testBlocked = computed(() => capability.value === 'not_wired')
const testBlockedHint = computed<string | null>(() =>
  testBlocked.value
    ? t('speakerTestUi.notWired', { reason: metaSpeakerTestReason() ?? t('speakerTestUi.noReason') })
    : capability.value === 'unknown'
      ? t('speakerTestUi.capabilityUnknown')
      : null
)

/** 默认正弦 1 kHz：噪声更容易在低频激出房间共振，默认值选不吓人的那个。 */
const kind = ref<'sine' | 'noise'>('sine')
const activeDac = ref<number | null>(null)
const busy = ref(false)
const inline = ref<string | null>(null)
const runningAll = ref(false)
let timer: number | null = null
let cancelled = false

const testableRows = computed(() =>
  props.rows.filter((row) => row.index !== null).map((row) => ({
    dac: row.index as number,
    role: row.role ?? t('speakerTestUi.unassigned')
  }))
)

function clearTimer(): void {
  if (timer !== null) {
    window.clearTimeout(timer)
    timer = null
  }
}

function errorText(): string {
  const error = audioProfileState.error
  if (error === null) return t('speakerTestUi.failed')
  if (error.status === 409) return t('speakerTestUi.busy')
  // 出声门禁由 daemon 执行（khaen-sound gate）；403 的 reason 原样显示，不改写
  if (error.status === 403 || error.code === 'sound_window_closed') {
    return t('speakerTestUi.gateDenied', { reason: error.reason ?? error.detail ?? error.code })
  }
  if (error.status === 503 || error.code === 'not_wired') {
    return t('speakerTestUi.notWired', { reason: error.reason ?? error.detail ?? error.code })
  }
  return t('speakerTestUi.failedReason', { reason: error.detail ?? error.code })
}

async function stop(): Promise<void> {
  clearTimer()
  await stopSpeakerTest()
  activeDac.value = null
}

async function play(dac: number): Promise<boolean> {
  inline.value = null
  if (activeDac.value !== null) {
    await stopSpeakerTest()
    activeDac.value = null
  }
  const ack = await startSpeakerTest({
    dac,
    ms: props.singleMs,
    kind: kind.value,
    ...(kind.value === 'sine' ? { freq_hz: 1000 } : {}),
    db: -30,
    audible: true,
    confirm: true
  })
  if (ack === null) {
    inline.value = errorText()
    return false
  }
  activeDac.value = dac
  return true
}

async function onRow(dac: number): Promise<void> {
  if (busy.value) return
  if (activeDac.value === dac) {
    busy.value = true
    try {
      await stop()
    } finally {
      busy.value = false
    }
    return
  }
  busy.value = true
  try {
    await play(dac)
    if (activeDac.value === dac) {
      clearTimer()
      timer = window.setTimeout(() => {
        activeDac.value = null
        timer = null
      }, props.singleMs)
    }
  } finally {
    busy.value = false
  }
}

/** 全部依次测：用户点击才开始；每只 1.2 s、间隔 0.4 s；随时可停。 */
async function runAll(): Promise<void> {
  if (runningAll.value) {
    cancelled = true
    await stop()
    runningAll.value = false
    return
  }
  cancelled = false
  runningAll.value = true
  for (const row of testableRows.value) {
    if (cancelled) break
    const ok = await play(row.dac)
    if (!ok) break
    await new Promise<void>((resolve) => {
      timer = window.setTimeout(() => {
        timer = null
        resolve()
      }, props.sweepMs + 100)
    })
    activeDac.value = null
    await new Promise<void>((resolve) => window.setTimeout(resolve, 400))
  }
  activeDac.value = null
  runningAll.value = false
}

onBeforeUnmount(() => {
  cancelled = true
  clearTimer()
})
</script>

<template>
  <section class="k-card speaker-test">
    <div class="k-between">
      <h3>{{ t('speakerTestUi.cardTitle') }}</h3>
      <div class="k-row tools">
        <select v-model="kind" class="kind-select" :aria-label="t('speakerTestUi.kind')">
          <option value="sine">{{ t('speakerTestUi.kindSine') }}</option>
          <option value="noise">{{ t('speakerTestUi.kindNoise') }}</option>
        </select>
        <button
          class="k-btn k-btn--sm"
          type="button"
          :disabled="testableRows.length === 0 || (testBlocked && !runningAll)"
          @click="runAll"
        >
          {{ runningAll ? t('speakerTestUi.stopAll') : t('speakerTestUi.testAll') }}
        </button>
      </div>
    </div>
    <p class="k-small k-dim">{{ t('speakerTestUi.cardHint') }}</p>
    <p v-if="testBlockedHint !== null" class="k-small" :class="{ 'inline-msg': testBlocked }" role="status">
      {{ testBlockedHint }}
    </p>
    <p v-if="inline !== null" class="k-small inline-msg">{{ inline }}</p>

    <ul class="speaker-test__list">
      <li v-for="row in testableRows" :key="row.dac">
        <span class="role">{{ row.role }}</span>
        <span class="dac k-mono">DAC {{ row.dac }}</span>
        <button
          class="k-btn k-btn--sm"
          :class="{ primary: activeDac === row.dac }"
          type="button"
          :disabled="busy || (testBlocked && activeDac !== row.dac)"
          @click="onRow(row.dac)"
        >
          {{ activeDac === row.dac ? t('speakerTestUi.stop') : t('speakerTestUi.play') }}
        </button>
      </li>
    </ul>
  </section>
</template>

<style scoped>
.speaker-test__list {
  list-style: none;
  margin: 10px 0 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.speaker-test__list li {
  display: flex;
  align-items: center;
  gap: 12px;
}
.speaker-test__list .role {
  min-width: 90px;
  font-weight: 600;
}
.speaker-test__list .dac {
  min-width: 70px;
  color: var(--khaen-text-dim);
  font-size: 12px;
}
.kind-select {
  padding: 5px 8px;
  border-radius: 8px;
  border: 1px solid var(--khaen-border);
  background: var(--khaen-bg);
  color: var(--khaen-text);
  font-size: 12px;
}
.tools { gap: 8px; }
.inline-msg {
  color: var(--khaen-warning);
}
</style>
