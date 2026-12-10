<script setup lang="ts">
/**
 * 触屏 bottom sheet（原型里桌面 hover 的等价物：点一下就出）。
 *
 * 之前路由页和通道属性页各写了一份 mask+底部卡，两份必然漂移；
 * 这里收成唯一实现：遮罩点击关闭、卡片内点击不冒泡、标题 + 关闭按钮固定，内容走 slot。
 */
withDefaults(
  defineProps<{
    title: string
    /** 关闭按钮的无障碍标签（各页语言不同，调用方传 t(...)）。 */
    closeLabel?: string
  }>(),
  { closeLabel: 'close' }
)

const emit = defineEmits<{ (event: 'close'): void }>()
</script>

<template>
  <!-- Teleport：祖先元素上的 transform/filter 会让 position:fixed 失效（被当成 inline 渲染，
       实测通道属性页里 sheet 会掉到表格末尾并被裁掉），挂到 body 才稳。 -->
  <Teleport to="body">
    <div class="k-sheet-mask" @click.self="emit('close')">
    <div class="k-sheet" role="dialog" aria-modal="true" @click.stop>
      <div class="k-sheet__head">
        <h3 class="k-sheet__title">{{ title }}</h3>
        <button type="button" class="k-sheet__close" :aria-label="closeLabel" @click="emit('close')">×</button>
      </div>
      <slot />
      <div v-if="$slots.actions" class="k-sheet__actions">
        <slot name="actions" />
      </div>
    </div>
    </div>
  </Teleport>
</template>
