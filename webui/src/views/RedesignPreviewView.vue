<script setup lang="ts">
/**
 * 改版预览页（/redesign）—— 纯静态，不依赖任何后端端点。
 *
 * 用途：在真实应用里先看到新设计语言（3 级字号 / 4 语义色 / 每页 4 段结构），
 * 供确认后再逐页替换 OverviewView、VolumeView 等（届时再接 /api/status、/api/mute、/api/meta）。
 */
import { ref } from 'vue'

const muted = ref(true)
const db = ref(-12)
const detailsOpen = ref(false)
const counts = ref({ interruptions: 0, drops: 0, protective: 0 })
</script>

<template>
  <div class="ds-page">
    <header class="ds-head">
      <h1>总览</h1>
      <p class="ds-sub">改版预览 · 这一页只演示设计语言，数据为示意</p>
      <span class="ds-pill ds-ok"><i />48 kHz · 已锁定</span>
    </header>

    <section class="ds-grid ds-c3">
      <div class="ds-card ds-span2">
        <div class="ds-between">
          <h2>现在一切正常</h2>
          <span class="ds-badge ds-ok">运行中</span>
        </div>
        <p class="ds-hint">输入、时钟、输出都在轨道上，不需要你做任何事。</p>
        <div class="ds-bar"><i style="width: 62%" /></div>
        <ul class="ds-dots">
          <li><i class="ds-ok" />输入流 · Zidoo bridge（2 声道）</li>
          <li><i class="ds-ok" />抖动缓冲 5.3 ms · 稳定</li>
          <li><i class="ds-warn" />时钟偏差 −149 ppm · 自动补偿中</li>
        </ul>
      </div>
      <div class="ds-card">
        <h2>最近一分钟</h2>
        <p class="ds-hint">三项都是 0 才算真的稳</p>
        <p class="ds-kpi">{{ counts.interruptions }}<small>次中断</small></p>
        <p class="ds-kpi">{{ counts.drops }}<small>次丢包</small></p>
        <p class="ds-kpi">{{ counts.protective }}<small>次保护性静音</small></p>
      </div>
    </section>

    <section class="ds-card">
      <h2>现在要做的事</h2>
      <p class="ds-hint">没有异常时这里只保留常用入口</p>
      <div class="ds-actions">
        <button class="ds-btn" type="button" @click="muted = !muted">
          {{ muted ? '解除静音' : '立即静音' }}
        </button>
        <button class="ds-btn" type="button" @click="db = 0">恢复 0 dB</button>
        <button class="ds-btn ds-ghost" type="button" @click="detailsOpen = !detailsOpen">技术详情</button>
      </div>
      <p class="ds-hint">当前：{{ muted ? '静音' : '输出 ' + db + ' dB' }}</p>
    </section>

    <section v-if="detailsOpen" class="ds-card ds-details">
      <h2>技术详情</h2>
      <p class="ds-mono">state=muted · program_mute=true · safe=true</p>
      <p class="ds-mono">jitter_fill=256 · ratio_ppm=−149 · reanchors=0</p>
      <p class="ds-mono">rt-host 0.1.87 · daemon 0.1.87 · 375.0 块/s</p>
    </section>
  </div>
</template>

<style scoped>
.ds-page { display: grid; gap: 20px; color: #e8eef6; }
.ds-head { display: flex; align-items: center; gap: 16px; flex-wrap: wrap; }
.ds-head h1 { font-size: 28px; margin: 0; }
.ds-sub { font-size: 13px; color: #8fa3b8; margin: 0; }
.ds-pill { margin-left: auto; display: inline-flex; align-items: center; gap: 8px; padding: 8px 16px; border-radius: 999px; font-size: 13px; border: 1px solid #2f7d4f; background: #12351f; color: #9be7b4; }
.ds-pill i { width: 8px; height: 8px; border-radius: 50%; background: currentColor; }
.ds-grid { display: grid; gap: 20px; }
.ds-c3 { grid-template-columns: repeat(3, minmax(0, 1fr)); }
.ds-span2 { grid-column: span 2; }
.ds-card { background: #161c23; border: 1px solid #232c36; border-radius: 18px; padding: 22px 24px; }
.ds-card h2 { font-size: 16px; margin: 0 0 4px; }
.ds-hint { font-size: 13px; color: #7d8fa3; margin: 0; }
.ds-between { display: flex; align-items: center; justify-content: space-between; }
.ds-badge { font-size: 13px; padding: 4px 10px; border-radius: 999px; background: #12351f; border: 1px solid #2f7d4f; color: #9be7b4; }
.ds-bar { height: 14px; border-radius: 999px; background: #1f2933; overflow: hidden; margin: 18px 0 14px; }
.ds-bar i { display: block; height: 100%; border-radius: 999px; background: #4ade80; }
.ds-dots { list-style: none; padding: 0; margin: 0; display: grid; gap: 8px; font-size: 13px; color: #8fa3b8; }
.ds-dots li { display: flex; align-items: center; gap: 10px; }
.ds-dots i { width: 8px; height: 8px; border-radius: 50%; }
.ds-dots i.ds-ok { background: #4ade80; }
.ds-dots i.ds-warn { background: #fbbf24; }
.ds-kpi { font-size: 40px; font-weight: 700; line-height: 1.1; margin: 10px 0 0; }
.ds-kpi small { font-size: 13px; font-weight: 400; color: #8fa3b8; margin-left: 6px; }
.ds-actions { display: flex; gap: 12px; flex-wrap: wrap; margin: 16px 0 10px; }
.ds-btn { padding: 12px 20px; border-radius: 14px; background: #1d2833; border: 1px solid #2c3a48; color: #e8eef6; font-size: 16px; cursor: pointer; }
.ds-btn:hover { background: #243040; }
.ds-ghost { background: transparent; }
.ds-details .ds-mono { font-family: Consolas, monospace; font-size: 13px; color: #9fb3c8; margin: 6px 0 0; }
</style>
