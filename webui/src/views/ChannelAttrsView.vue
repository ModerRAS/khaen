<script setup lang="ts">
/**
 * 通道属性页（/attrs）——只做页头，正文是共享的 ChannelAttrsEditor。
 * 与「方案 › 通道属性 tab」是同一个组件，不是第二份编辑器。
 */
import { useI18n } from 'vue-i18n'
import ChannelAttrsEditor from '@/components/channelAttrs/ChannelAttrsEditor.vue'

const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <div class="attrs-page">
    <header class="k-pagehead">
      <h1>{{ t('nav.attrs') }}</h1>
      <div class="sub">{{ t('attrsPage.subtitle') }}</div>
      <span class="k-spacer" />
      <span class="k-own">{{ t('attrsPanel.editable') }}</span>
    </header>
    <ChannelAttrsEditor :collapsible="true" />
  </div>
</template>

<style scoped>
.attrs-page {
  display: flex;
  flex-direction: column;
  gap: 16px;
}
</style>
