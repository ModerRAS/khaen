<script setup lang="ts">
/**
 * 统一二次确认框（T378）：出声 / 解除静音 / 引擎启停这类「一下就把设备动起来」的动作，
 * 必须先经过它（视图侧用 components/common/useConfirmGate.ts 的 ask/approve）。
 *
 * 为什么不用 ElMessageBox（路由预设 T367 用的那个）：
 * 1. Element Plus 的 MessageBox 默认 autofocus 落在**确认**按钮上（已核对 node_modules 源码：
 *    focusStartRef.value = confirmRef.value?.$el），回车就等于确认 —— 与本任务的硬性要求相反；
 * 2. 它的按钮不在本仓库的移动端 44px 触控层里（那层只覆盖 .app-main 与 .k-sheet），
 *    而本组件自带 scoped 样式，按钮无论挂到哪都保证 ≥44px；
 * 3. 「确认后进入忙碌态、不能被双击重复触发」需要自己维护 submitting / busy。
 *
 * 行为约定（对应 2026-12-14 巡检 F1/F2/F3 的修复判据）：
 * - 打开时焦点默认落在「取消」→ 立即回车 = 取消（安全方向）；
 * - 不把回车映射成确认（没有 @keydown.enter）；Esc 与点遮罩都等于取消；
 * - 确认按钮在 busy / submitting 时禁用，重复点击被忽略；
 * - 关闭后把焦点还给打开前的元素，键盘用户不会丢位置。
 */
import { computed, nextTick, ref, useId, watch } from 'vue'

const props = withDefaults(
  defineProps<{
    /** 是否显示（由视图的确认门 prompt 状态驱动）。 */
    open: boolean
    title: string
    message: string
    /** 确认按钮文字：写清动作（播放测试音 / 解除静音 / 启动引擎），不用笼统的「确定」。 */
    okLabel: string
    /** 取消按钮文字（调用方传 i18n，避免组件里硬编码中文）。 */
    cancelLabel?: string
    /** 已确认的动作正在执行：按钮进入忙碌态并拒绝重复触发。 */
    busy?: boolean
    /** 确认按钮用警示色（出声 / 断音频都属于这类）。 */
    danger?: boolean
  }>(),
  { cancelLabel: 'Cancel', busy: false, danger: true }
)

const emit = defineEmits<{ (event: 'confirm'): void; (event: 'cancel'): void }>()

// useId()（Vue 3.5）：同一页面里若出现第二个确认框，aria 的 id 也不会重复。
const instanceId = 'k-confirm-' + useId()
const titleId = instanceId + '-title'
const messageId = instanceId + '-message'

const cancelRef = ref<HTMLButtonElement | null>(null)
const submitting = ref(false)
let returnFocus: HTMLElement | null = null

/** busy（父组件的动作）与 submitting（本组件已点过确认）任一为真时按钮锁定。 */
const locked = computed(() => props.busy || submitting.value)

watch(
  () => props.open,
  async (open: boolean) => {
    if (open) {
      submitting.value = false
      returnFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null
      await nextTick()
      // 默认焦点在「取消」：此刻按回车只会取消，不会开始出声。
      cancelRef.value?.focus()
      return
    }
    submitting.value = false
    returnFocus?.focus()
    returnFocus = null
  }
)

function onCancel(): void {
  if (locked.value) return
  emit('cancel')
}

function onConfirm(): void {
  if (locked.value) return
  submitting.value = true
  emit('confirm')
}
</script>

<template>
  <Teleport to="body">
    <div v-if="open" class="k-confirm-mask" @click.self="onCancel">
      <div
        class="k-confirm"
        role="alertdialog"
        aria-modal="true"
        :aria-labelledby="titleId"
        :aria-describedby="messageId"
        @keydown.esc="onCancel"
      >
        <h3 :id="titleId" class="k-confirm__title">{{ title }}</h3>
        <p :id="messageId" class="k-confirm__message">{{ message }}</p>
        <div class="k-confirm__actions">
          <button
            ref="cancelRef"
            type="button"
            class="k-btn k-confirm__btn k-confirm__btn--cancel"
            :disabled="locked"
            @click="onCancel"
          >
            {{ cancelLabel }}
          </button>
          <button
            type="button"
            class="k-btn k-confirm__btn k-confirm__btn--ok"
            :class="danger ? 'danger' : 'primary'"
            :disabled="locked"
            :aria-busy="locked"
            @click="onConfirm"
          >
            {{ okLabel }}
          </button>
        </div>
      </div>
    </div>
  </Teleport>
</template>

<style scoped>
.k-confirm-mask {
  position: fixed;
  inset: 0;
  z-index: 3800;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 16px;
  background: rgba(6, 9, 12, 0.55);
}

.k-confirm {
  display: flex;
  flex-direction: column;
  gap: 10px;
  width: min(420px, 100%);
  padding: 18px;
  border: 1px solid var(--khaen-border-strong);
  border-radius: var(--khaen-radius-panel);
  background: var(--khaen-panel);
  box-shadow: 0 18px 48px rgba(0, 0, 0, 0.45);
}

.k-confirm__title {
  margin: 0;
  font-size: 16px;
  color: var(--khaen-text);
}

.k-confirm__message {
  margin: 0;
  font-size: 14px;
  line-height: 1.6;
  color: var(--khaen-text-secondary);
  overflow-wrap: anywhere;
}

.k-confirm__actions {
  display: flex;
  gap: 10px;
  justify-content: flex-end;
  margin-top: 6px;
}

/* 触控 ≥44px（tokens.css 的 --khaen-touch-min）：确认框在手机与桌面都是这两颗按钮，
 * 不依赖 v2.css 的移动端触控层（那层只覆盖 .app-main 与 .k-sheet）。 */
.k-confirm__btn {
  min-width: 96px;
  min-height: var(--khaen-touch-min);
}

.k-confirm__btn--ok {
  font-weight: 600;
}

@media (max-width: 767px) {
  .k-confirm-mask {
    align-items: flex-end;
    padding: 0;
  }

  .k-confirm {
    width: 100%;
    padding-bottom: calc(18px + env(safe-area-inset-bottom));
    border-radius: 16px 16px 0 0;
  }

  .k-confirm__actions {
    flex-direction: row;
  }

  .k-confirm__btn {
    flex: 1;
  }
}
</style>
