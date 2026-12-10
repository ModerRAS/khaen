<script setup lang="ts">
/**
 * 逐喇叭测试按钮（通道属性 / 设备与映射共用）。
 *
 * 契约（docs/API.md §12.2）：
 *   POST /api/speaker-test       { dac, ms, db, kind, audible: true, confirm: true }
 *   POST /api/speaker-test/stop  幂等停止
 *
 * 规则：
 * - 一下就是 2 s、−30 dBFS；发声期间按钮变「停止」，到点自恢复；
 * - 不做二次确认弹窗（confirm:true 已经在这次点击里表达）；
 * - 同一时刻只允许一个通道在测（共享 activeDac），点另一行先把前一个停掉；
 * - 409 busy → 行内「正在校准，稍后再试」；503 not_wired → 显示后端原因原文；不弹窗、不假成功。
 */
import { computed, onBeforeUnmount, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { audioProfileState, startSpeakerTest, stopSpeakerTest } from '@/stores/audioProfile'

const props = defineProps<{
  /** 该行通道的 DAC 序号。 */
  dac: number
}>()

const { t } = useI18n({ useScope: 'global' })

// 组件间共享的「正在响的那一路」——单例，保证全局只有一个在测。
const activeDac = ref<number | null>(null)
const busy = ref(false)
const inline = ref<string | null>(null)
let timer: number | null = null

const running = computed(() => activeDac.value === props.dac && props.dac >= 0)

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
  if (error.status === 503 || error.code === 'not_wired') {
    return t('speakerTestUi.notWired', { reason: error.detail ?? error.reason ?? error.code })
  }
  return t('speakerTestUi.failedReason', { reason: error.detail ?? error.code })
}

async function stop(): Promise<void> {
  clearTimer()
  await stopSpeakerTest()
  if (activeDac.value === props.dac) activeDac.value = null
}

async function onClick(): Promise<void> {
  inline.value = null
  if (busy.value) return
  if (running.value) {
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
    if (activeDac.value !== null) {
      await stopSpeakerTest()
      activeDac.value = null
    }
    const ack = await startSpeakerTest({
      dac: props.dac,
      ms: 2000,
      kind: 'noise',
      db: -30,
      audible: true,
      confirm: true
    })
    if (ack === null) {
      inline.value = errorText()
      return
    }
    activeDac.value = props.dac
    clearTimer()
    timer = window.setTimeout(() => {
      activeDac.value = null
      timer = null
    }, ack.ms)
  } finally {
    busy.value = false
  }
}

onBeforeUnmount(() => {
  clearTimer()
})
</script>

<template>
  <span class="test-cell">
    <button
      class="k-btn k-btn--sm"
      type="button"
      :disabled="busy || props.dac < 0"
      :title="t('speakerTestUi.hint')"
      @click="onClick"
    >
      {{ running ? t('speakerTestUi.stop') : t('speakerTestUi.test') }}
    </button>
    <span v-if="inline !== null" class="test-cell__msg">{{ inline }}</span>
  </span>
</template>

<style scoped>
.test-cell {
  display: inline-flex;
  align-items: center;
  gap: 8px;
}
.test-cell__msg {
  font-size: 11px;
  color: var(--khaen-warning);
  white-space: nowrap;
}
</style>
