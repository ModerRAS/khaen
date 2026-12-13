<script setup lang="ts">
/**
 * 手机（<768px）连接编辑器：**不用矩阵**。
 *
 * 为什么不用矩阵（用户 412x915 实测）：矩阵的行标题列吃掉约 60% 宽度，右边只露出一列输出，
 * 格子在屏幕外，只能在一条约 2cm 宽的缝里点 —— 等于无法编辑。手机改成
 * 「按输入 / 按输出」两种列表视图：每行一个输入（或输出），展开后是它的连接清单，
 * 每条连接可以点开改增益或断开；新增连接走底部「连接到输出…」选择器。
 *
 * 组件只负责渲染与交互（展开状态在本地），所有写入都交给父组件走草稿/提交语义：
 * - `add`  emit：父组件打开选择器（多选对端 → 逐条设增益）；
 * - `edit` emit：父组件打开该连接的编辑面板；
 * 本组件**不发任何写请求**，也不改矩阵数据。
 */
import { computed, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { gainText, type LinkView, type RowView } from './connectionRows.ts'

const props = defineProps<{
  rows: RowView[]
  mode: 'input' | 'output'
  readonly: boolean
}>()

const emit = defineEmits<{
  (event: 'update:mode', value: 'input' | 'output'): void
  (event: 'add', rowKey: string): void
  (event: 'edit', payload: { input: string; output: string }): void
}>()

const { t } = useI18n({ useScope: 'global' })

const openKeys = ref(new Set<string>())

function isOpen(key: string): boolean {
  return openKeys.value.has(key)
}

function toggle(key: string): void {
  const next = new Set(openKeys.value)
  if (next.has(key)) next.delete(key)
  else next.add(key)
  openKeys.value = next
}

function countText(row: RowView): string {
  return props.mode === 'input'
    ? t('routingV2.mobileConnectedCount', { count: row.connectedCount })
    : t('routingV2.mobileFeedsCount', { count: row.connectedCount })
}

const addLabel = computed(() => (props.mode === 'input' ? t('routingV2.mobileAddConnection') : t('routingV2.mobileAddSource')))

function linkGain(link: LinkView): string {
  return gainText(link.gainDb, link.connected)
}

function openEdit(row: RowView, link: LinkView): void {
  if (props.readonly) return
  emit('edit', props.mode === 'input'
    ? { input: row.key, output: link.peerId }
    : { input: link.peerId, output: row.key })
}
</script>

<template>
  <section class="rmob" data-testid="routing-mobile">
    <div class="rmob-seg" role="tablist">
      <button
        class="rmob-seg__btn"
        :class="{ on: mode === 'input' }"
        type="button"
        role="tab"
        data-seg="input"
        :aria-selected="mode === 'input'"
        @click="emit('update:mode', 'input')"
      >
        {{ t('routingV2.mobileViewByInput') }}
      </button>
      <button
        class="rmob-seg__btn"
        :class="{ on: mode === 'output' }"
        type="button"
        role="tab"
        data-seg="output"
        :aria-selected="mode === 'output'"
        @click="emit('update:mode', 'output')"
      >
        {{ t('routingV2.mobileViewByOutput') }}
      </button>
    </div>

    <p class="rmob-hint">{{ t('routingV2.mobileHint') }}</p>

    <ul class="rmob-list">
      <li
        v-for="row in rows"
        :key="row.key"
        class="rmob-row"
        :class="{ open: isOpen(row.key) }"
        :data-key="row.key"
      >
        <button
          class="rmob-head"
          type="button"
          :aria-expanded="isOpen(row.key)"
          @click="toggle(row.key)"
        >
          <span class="rmob-short">{{ row.short }}</span>
          <span class="rmob-sub" :title="row.title">{{ row.subtitle }}</span>
          <span class="rmob-count">{{ countText(row) }}</span>
          <span class="rmob-car" aria-hidden="true">▸</span>
        </button>

        <div v-if="isOpen(row.key)" class="rmob-body">
          <p v-if="row.links.length === 0" class="rmob-empty">{{ t('routingV2.mobileUnconnected') }}</p>
          <button
            v-for="link in row.links"
            :key="link.peerId"
            class="rmob-link"
            :class="{ off: !link.connected }"
            type="button"
            :title="link.peerTitle"
            :data-peer="link.peerId"
            @click="openEdit(row, link)"
          >
            <span class="rmob-dot" :class="link.connected ? 'on' : 'off'" aria-hidden="true" />
            <span class="rmob-peer">{{ link.peerShort }}</span>
            <span class="rmob-gain">{{ linkGain(link) }}</span>
            <span v-if="!link.connected" class="rmob-tag rmob-tag--off">{{ t('routingV2.mobilePendingDisconnect') }}</span>
            <span v-else-if="link.drafted" class="rmob-tag">{{ t('routingV2.mobileDraftTag') }}</span>
          </button>
          <button
            v-if="!readonly"
            class="rmob-add"
            type="button"
            data-testid="connect-add"
            @click="emit('add', row.key)"
          >
            + {{ addLabel }}
          </button>
        </div>
      </li>
    </ul>
  </section>
</template>

<style scoped>
.rmob {
  display: flex;
  flex-direction: column;
  gap: 10px;
  min-width: 0;
  max-width: 100%;
}

.rmob-seg {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 4px;
  padding: 4px;
  border-radius: 12px;
  border: 1px solid var(--khaen-border);
  background: var(--khaen-tile);
}

.rmob-seg__btn {
  /* 触控目标（2026-12-13 §5.2）：40 → 44，手机上是主视图切换，必须能稳稳点中。 */
  min-height: var(--khaen-touch-min);
  border: 0;
  border-radius: 9px;
  background: transparent;
  color: var(--khaen-text-secondary);
  font-size: 14px;
  font-weight: 500;
  cursor: pointer;
}

.rmob-seg__btn.on {
  background: var(--khaen-accent);
  color: #fff;
}

.rmob-hint {
  margin: 0;
  font-size: 12px;
  line-height: 1.5;
  color: var(--khaen-text-muted);
  overflow-wrap: anywhere;
}

.rmob-list {
  margin: 0;
  padding: 0;
  list-style: none;
  display: flex;
  flex-direction: column;
  gap: 6px;
  min-width: 0;
}

.rmob-row {
  border: 1px solid var(--khaen-border);
  border-radius: 12px;
  background: var(--khaen-panel);
  overflow: hidden;
  min-width: 0;
}

.rmob-head {
  width: 100%;
  min-height: 52px;
  padding: 8px 12px;
  display: flex;
  align-items: center;
  gap: 8px;
  border: 0;
  background: transparent;
  color: var(--khaen-text);
  text-align: left;
  cursor: pointer;
  min-width: 0;
}

.rmob-short {
  flex: none;
  font-family: var(--khaen-font-mono);
  font-size: 14px;
  font-weight: 600;
}

.rmob-sub {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 12px;
  color: var(--khaen-text-secondary);
}

.rmob-count {
  flex: none;
  font-size: 11px;
  color: var(--khaen-success);
  white-space: nowrap;
}

.rmob-car {
  flex: none;
  color: var(--khaen-text-muted);
  transition: transform 0.15s;
}

.rmob-row.open .rmob-car {
  transform: rotate(90deg);
}

.rmob-body {
  border-top: 1px solid var(--khaen-border);
  padding: 8px 10px 10px;
  display: flex;
  flex-direction: column;
  gap: 6px;
  min-width: 0;
}

.rmob-empty {
  margin: 0;
  font-size: 12px;
  color: var(--khaen-text-muted);
}

.rmob-link {
  width: 100%;
  min-height: 44px;
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 6px 10px;
  border: 1px solid var(--khaen-border);
  border-radius: 10px;
  background: var(--khaen-tile);
  color: var(--khaen-text);
  text-align: left;
  cursor: pointer;
  min-width: 0;
}

.rmob-link.off {
  opacity: 0.7;
}

.rmob-dot {
  flex: none;
  width: 10px;
  height: 10px;
  border-radius: 50%;
}

.rmob-dot.on {
  background: var(--khaen-success);
}

.rmob-dot.off {
  background: var(--khaen-text-muted);
}

.rmob-peer {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-family: var(--khaen-font-mono);
  font-size: 13px;
}

.rmob-gain {
  flex: none;
  font-family: var(--khaen-font-mono);
  font-size: 13px;
  color: var(--khaen-text-secondary);
}

.rmob-tag {
  flex: none;
  font-size: 10px;
  padding: 1px 5px;
  border-radius: 6px;
  background: var(--khaen-chip);
  color: var(--khaen-accent);
}

.rmob-tag--off {
  color: var(--khaen-warn-text);
  background: var(--khaen-warn-bg);
}

.rmob-add {
  min-height: 44px;
  border: 1px dashed var(--khaen-border-strong);
  border-radius: 10px;
  background: transparent;
  color: var(--khaen-accent);
  font-size: 13px;
  cursor: pointer;
}
</style>
