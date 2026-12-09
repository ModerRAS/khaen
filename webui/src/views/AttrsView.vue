<script setup lang="ts">
/**
 * 通道属性页（P1 骨架）——页面已接入路由与侧栏，数据待后端接口就位。
 * 数据归属与联动见 HANDOFF/20261201-khaen-webui-redesign/FRONTEND-SPEC.md。
 */
import { useI18n } from 'vue-i18n'
import PageHeader from '@/components/PageHeader.vue'
import PanelCard from '@/components/PanelCard.vue'

const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <div class="page">
    <PageHeader title-key="nav.attrs" subtitle-key="pages.pendingDesc" />
    <PanelCard :title-key="'nav.attrs'" truth="notWired" :desc-key="'pages.pendingDesc'">
      <p class="pending">{{ t('pages.pendingDesc') }}</p>
    </PanelCard>
  </div>
</template>

<style scoped>
.pending {
  margin: 0;
  color: var(--khaen-text-muted, #8a96a3);
  font-size: 13px;
  line-height: 1.7;
}
</style>
