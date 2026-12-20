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
import type { AudioProfileErrorInfo } from '@/api/audioProfile'
import { formatDaemonErrorInfo } from '@/api/daemonError'
import { ensureMeta, metaSpeakerTestReason, metaSpeakerTestState } from '@/stores/meta'
import ConfirmDialog from '@/components/common/ConfirmDialog.vue'
import { speakerSweepConfirm, speakerTestConfirm } from '@/components/common/confirmGate'
import { useConfirmGate } from '@/components/common/useConfirmGate'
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
// T481：依次测的间隔等待；取消/停止成功时必须唤醒它，否则 startAll 的 Promise 会永久悬挂。
let sweepWaitResolve: (() => void) | null = null
let cancelled = false

const testableRows = computed(() =>
  props.rows.filter((row) => row.index !== null).map((row) => ({
    dac: row.index as number,
    role: row.role ?? t('speakerTestUi.unassigned')
  }))
)

/**
 * 测试音会立刻让房间出声（工作区规则：出声必须落在允许的时间窗内且用户当轮明确许可），
 * 所以「播放」与「全部依次测」都先走统一确认门（T378）：单击只摆确认框、一个请求都不发；
 * 用户点确认后才执行，执行期间重复点击也不会发第二次。
 */
type SpeakerTestAction = { kind: 'single'; dac: number } | { kind: 'all' }

const {
  prompt: confirmRequest,
  running: confirmRunning,
  ask: askConfirm,
  approve: approveConfirm,
  cancel: cancelConfirm
} = useConfirmGate<SpeakerTestAction>(async (action) => {
  if (action.kind === 'all') {
    // 依次测是几十秒的长动作：确认后立刻开跑，不把确认框挂在整轮循环上。
    void startAll()
    return
  }
  await startSingle(action.dac)
})

function clearTimer(): void {
  if (timer !== null) {
    window.clearTimeout(timer)
    timer = null
  }
}

/** daemon 原文（code · reason/message）——403 门禁原因和 503 未接线同理，不把 code 吞掉。 */
function errorReasonWithCode(error: AudioProfileErrorInfo): string {
  return formatDaemonErrorInfo({ code: error.code, message: error.reason ?? error.detail, details: null })
}

function errorText(): string {
  const error = audioProfileState.error
  if (error === null) return t('speakerTestUi.failed')
  // T479：409 可能是校准忙、流程锁等待失败等；保留本地化提示，同时附 daemon 原始 code+message。
  if (error.status === 409) return t('speakerTestUi.busy', { reason: errorReasonWithCode(error) })
  // 出声门禁由 daemon 执行（khaen-sound gate）；403 的 reason 原样显示，不改写
  if (error.status === 403 || error.code === 'sound_window_closed') {
    return t('speakerTestUi.gateDenied', { reason: errorReasonWithCode(error) })
  }
  if (error.status === 503 || error.code === 'not_wired') {
    return t('speakerTestUi.notWired', { reason: errorReasonWithCode(error) })
  }
  return t('speakerTestUi.failedReason', { reason: errorReasonWithCode(error) })
}

// T480：只有确认停止成功（含幂等「没有测试音在响」）才清本地 activeDac 与提示；
// 失败/未取到执行权时保留「停止」状态并显示 daemon 原文，用户可以立刻重试。
async function stop(): Promise<boolean> {
  clearTimer()
  const stopped = await stopSpeakerTest()
  if (stopped === null) {
    inline.value = errorText()
    return false
  }
  activeDac.value = null
  inline.value = null
  // T481/T484：只有因停止/卸载中止的依次测才唤醒；切换单音或单击停止一只时不能把旧循环放回来抢状态。
  if (cancelled) {
    const resumeSweep = sweepWaitResolve
    sweepWaitResolve = null
    resumeSweep?.()
  }
  return true
}

async function play(dac: number): Promise<boolean> {
  inline.value = null
  if (activeDac.value !== null) {
    const stopped = await stop()
    if (!stopped) return false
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

/** 点行：正在响的那只点「停止」是安全方向，不弹确认；其余一律先确认（会出声）。 */
function onRow(dac: number): void {
  if (busy.value) return
  if (activeDac.value === dac) {
    // T484：依次测进行中点当前正在响的那只「停止」= 停止整轮，不能只清 timer 让循环停摆或被放回。
    if (runningAll.value) void stopAll()
    else void stopRow()
    return
  }
  // T484：依次测进行中不能另起单只（会与当前循环/间隔 timer 抢 activeDac）；先停整轮。
  if (runningAll.value) return
  const role = testableRows.value.find((row) => row.dac === dac)?.role ?? t('speakerTestUi.unassigned')
  askConfirm(speakerTestConfirm(t, { role, ms: props.singleMs }), { kind: 'single', dac })
}

/** 停止这一只（安全方向，不需要确认）。 */
async function stopRow(): Promise<void> {
  busy.value = true
  try {
    await stop()
  } finally {
    busy.value = false
  }
}

/** 用户在确认框里点了确认之后，才真正开始播放这一只。 */
async function startSingle(dac: number): Promise<void> {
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

/** 「全部依次测」：正在跑时点击 = 停止（安全方向，不确认）；否则先确认会依次响几个通道。 */
function runAll(): void {
  if (runningAll.value) {
    void stopAll()
    return
  }
  const count = testableRows.value.length
  if (count === 0) return
  askConfirm(speakerSweepConfirm(t, { count, ms: props.sweepMs }), { kind: 'all' })
}

/** 停止「全部依次测」（安全方向，不需要确认）。 */
async function stopAll(): Promise<void> {
  cancelled = true
  const stopped = await stop()
  // 停止失败时保留「全部停止」可重试状态，不能把正在响的状态伪装成已停。
  if (stopped) runningAll.value = false
}

/** 用户在确认框里点了确认之后，才真正开始逐只播放；每只 1.2 s、间隔 0.4 s；随时可停。 */
async function startAll(): Promise<void> {
  cancelled = false
  runningAll.value = true
  for (const row of testableRows.value) {
    if (cancelled) break
    const ok = await play(row.dac)
    if (!ok) break
    await new Promise<void>((resolve) => {
      sweepWaitResolve = resolve
      timer = window.setTimeout(() => {
        timer = null
        sweepWaitResolve = null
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
  const resumeSweep = sweepWaitResolve
  sweepWaitResolve = null
  resumeSweep?.()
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

    <!-- 出声动作的二次确认（T378）：焦点默认在取消，回车不会直接开始播放。 -->
    <ConfirmDialog
      :open="confirmRequest !== null"
      :title="confirmRequest?.title ?? ''"
      :message="confirmRequest?.message ?? ''"
      :ok-label="confirmRequest?.ok ?? ''"
      :cancel-label="t('confirmGate.cancel')"
      :busy="confirmRunning"
      @confirm="approveConfirm"
      @cancel="cancelConfirm"
    />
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
