<script setup lang="ts">
/**
 * 修改密码卡片（任务 T47）：旧 / 新 / 确认；成功后所有会话失效，父组件负责跳回登录页。
 *
 * 端点：POST /api/system/password {old,new}（登录 + CSRF，复用 auth password 语义）。
 * 错误：401 在改密语境下是「当前密码错误」，用 classifyAuthError(context='changePassword') 映射，
 * 不触发全局 401 跳转（端点用 auth:'probe'）。
 *
 * D-02（改完密码后所有写操作 403）：daemon 在响应体里回 {csrf, expires_in} 并把旧会话全部作废。
 * 卡片必须立刻把新 csrf 写回会话 store，然后用一次**无副作用**的写请求自检（POST /api/commit {},
 * daemon 的 CSRF 门在 handler 之前），确认后续写操作不再 403；失败时把 daemon 原始 code+message 显示出来。
 */
import { ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage } from 'element-plus'
import PanelCard from '@/components/PanelCard.vue'
import { MIN_PASSWORD_LENGTH } from '@/config'
import { classifyAuthError } from '@/api/errors'
import { formatDaemonErrorInfo } from '@/api/daemonError'
import { probeWriteSession, validatePasswordChange, type WriteSessionProbe } from '@/api/system'
import { systemApi } from '@/stores/system'
import { apiClient, applySessionToken, ensureSession } from '@/stores/session'

const emit = defineEmits<{ changed: [] }>()

const { t } = useI18n({ useScope: 'global' })

const oldPassword = ref('')
const newPassword = ref('')
const confirm = ref('')
const busy = ref(false)
const errorKey = ref<string | null>(null)
const errorDetail = ref('')
/** 改密后写通路自检通过（用户能看到「现在写操作可用」，不是只弹一句成功）。 */
const writeCheckOk = ref(false)

/** daemon 原始 code · message（自检失败时展示，不改写成「未知错误」）。 */
function describeProbe(probe: WriteSessionProbe): string {
  const code = probe.code ?? 'unknown'
  return probe.message === null ? code : code + ' · ' + probe.message
}

function reset(): void {
  oldPassword.value = ''
  newPassword.value = ''
  confirm.value = ''
  errorKey.value = null
  errorDetail.value = ''
}

async function submit(): Promise<void> {
  if (busy.value) {
    return
  }
  errorKey.value = null
  errorDetail.value = ''
  writeCheckOk.value = false
  const validation = validatePasswordChange(
    oldPassword.value,
    newPassword.value,
    confirm.value,
    MIN_PASSWORD_LENGTH
  )
  if (!validation.ok) {
    errorKey.value = validation.key
    return
  }
  busy.value = true
  try {
    const token = await systemApi.changePassword(oldPassword.value, newPassword.value)
    // daemon 已作废旧会话：立刻把响应里的新 csrf 写回会话（缺失则强制重取一次）。
    if (token.csrf !== null) {
      applySessionToken(token)
    } else {
      await ensureSession({ force: true })
    }
    // 自检：一次无副作用的写请求，确认当前 csrf 不再是旧的（否则 403 forbidden）。
    const probe = await probeWriteSession(apiClient)
    reset()
    if (!probe.ok) {
      errorKey.value = 'system.password.writeCheckFailed'
      errorDetail.value = describeProbe(probe)
      ElMessage.error(t('system.password.writeCheckFailed', { reason: describeProbe(probe) }))
      emit('changed')
      return
    }
    writeCheckOk.value = true
    ElMessage.success(t('system.password.success'))
    emit('changed')
  } catch (error) {
    const info = classifyAuthError(error, 'changePassword')
    errorKey.value = info.i18nKey
    // 保留后端原始稳定码 + message；没有 rawCode 的本地校验/网络错误只给 message。
    errorDetail.value = formatDaemonErrorInfo({ code: info.rawCode ?? null, message: info.detail ?? null, details: null })
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <div id="system-password" class="password-card">
    <PanelCard title-key="system.password.title" desc-key="system.password.desc" truth="actual">
      <el-form label-position="top" class="password-card__form" @submit.prevent="submit">
        <el-form-item :label="t('system.password.field.old')">
          <el-input
            v-model="oldPassword"
            type="password"
            show-password
            autocomplete="current-password"
            :disabled="busy"
            :aria-label="t('system.password.field.old')"
          />
        </el-form-item>
        <el-form-item :label="t('system.password.field.new')">
          <el-input
            v-model="newPassword"
            type="password"
            show-password
            autocomplete="new-password"
            :disabled="busy"
            :aria-label="t('system.password.field.new')"
          />
        </el-form-item>
        <el-form-item :label="t('system.password.field.confirm')">
          <el-input
            v-model="confirm"
            type="password"
            show-password
            autocomplete="new-password"
            :disabled="busy"
            :aria-label="t('system.password.field.confirm')"
          />
        </el-form-item>
        <p v-if="errorKey" class="password-card__error" role="alert" aria-live="assertive">
          {{ t(errorKey, { min: MIN_PASSWORD_LENGTH }) }}
        </p>
        <p v-if="errorDetail" class="aux-text password-card__detail">{{ errorDetail }}</p>
        <p v-if="writeCheckOk" class="password-card__ok" role="status" aria-live="polite">
          {{ t('system.password.writeCheckOk') }}
        </p>
        <div class="password-card__actions">
          <el-button
            type="primary"
            native-type="submit"
            :loading="busy"
            :disabled="busy"
            class="touch-target"
          >
            {{ busy ? t('system.password.busy') : t('system.password.submit') }}
          </el-button>
        </div>
      </el-form>
    </PanelCard>
  </div>
</template>

<style scoped>
.password-card {
  min-width: 0;
}

.password-card__form {
  max-width: 420px;
}

.password-card__form .el-form-item {
  margin-bottom: var(--khaen-space-3);
}

.password-card__error {
  color: var(--khaen-danger);
  font-size: var(--khaen-font-aux);
  overflow-wrap: anywhere;
}

.password-card__detail {
  margin-top: var(--khaen-space-1);
  overflow-wrap: anywhere;
}

.password-card__ok {
  margin-top: var(--khaen-space-1);
  color: var(--khaen-success);
  font-size: var(--khaen-font-aux);
  overflow-wrap: anywhere;
}

.password-card__actions {
  display: flex;
  justify-content: flex-start;
}
</style>
