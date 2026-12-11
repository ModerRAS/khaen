/**
 * 本地预览用的假数据（只服务 webui/scripts/preview-mock.mjs）。
 * 形状严格照 API-SPEC，数值是演示用，**不是真机数据**。
 */
const roles = [
  ['motu:0', 'L'], ['motu:1', 'R'], ['motu:2', 'C'], ['motu:3', 'LFE'],
  ['motu:4', 'SL'], ['motu:5', 'SR'], ['motu:20', 'SW-A'], ['motu:21', 'SW-B']
]

const outputs = []
for (let i = 0; i < 22; i += 1) outputs.push('motu:' + i)

/**
 * T318 稳定通道身份：input.id = `s:<stream_key>/<ch>`。
 * slot 只是运行时摆放位置（可以随后续流变宽/删除而移动），**不参与任何匹配**。
 */
const streamDefs = [
  { key: '239.69.67.1:5004', name: 'Zidoo', channels: 2, base: 0 },
  { key: '239.69.99.1:5099', name: 'NSP', channels: 6, base: 2 },
  { key: '239.69.16.1:5000', name: 'Player', channels: 2, base: 8 }
]

const idOf = (key, channel) => 's:' + key + '/' + String(channel)

const inputs = streamDefs.flatMap((stream) =>
  Array.from({ length: stream.channels }, (_, channel) => ({
    id: idOf(stream.key, channel),
    label: stream.name + ' ' + String(channel + 1),
    source: stream.key + ':' + String(channel),
    stream_key: stream.key,
    channel_in_stream: channel,
    slot: stream.base + channel
  }))
)

/**
 * 预览孤儿场景：NSP 从 8ch 变窄到 6ch 后，ch7（流内通道 6）上的接线被保留。
 * 它原来的 slot 8 现在被 Player 1 占用 —— 页面必须按 id 认人，不能按 slot 重接。
 */
const ORPHAN_ID = idOf('239.69.99.1:5099', 6)

const connected = [
  [idOf('239.69.67.1:5004', 0), 'motu:0'],
  [idOf('239.69.67.1:5004', 1), 'motu:1'],
  [idOf('239.69.99.1:5099', 0), 'motu:2'],
  [idOf('239.69.99.1:5099', 1), 'motu:3'],
  [idOf('239.69.99.1:5099', 2), 'motu:4'],
  [idOf('239.69.99.1:5099', 3), 'motu:5'],
  [idOf('239.69.67.1:5004', 0), 'motu:20'],
  [idOf('239.69.16.1:5000', 0), 'motu:21']
]

const cells = connected.map(([inChannel, outChannel], index) => ({
  in_channel: inChannel,
  out_channel: outChannel,
  gain_db: index === 2 ? -3 : 0,
  connected: true
}))

// 孤儿接线：输入已不存在，但接线保留（后端 T318 标 orphaned:true + slot:null）
cells.push({
  in_channel: ORPHAN_ID,
  out_channel: 'motu:21',
  gain_db: -6,
  connected: true,
  orphaned: true,
  slot: null
})

export const routing = {
  ok: true,
  schema: 'khaen-routing/v1',
  graph_id: 'graph-preview',
  graph_id_status: 'active',
  version: 7,
  config_version: 7,
  inputs,
  outputs,
  cells,
  latency: {
    total_samples: 511,
    total_ms: 10.6,
    admission_samples: 1022,
    budget_samples: 8192,
    parts: { crossover_samples: 511, matrix_samples: 0, protection_samples: 511 },
    delay_parts: { user_ms: 0, align_samples: 511, total_samples: 511 }
  },
  reasons: {}
}

export const channels = {
  ok: true,
  schema: 'khaen-channels/v1',
  admission: { accepted: true, rejections: [] },
  compile: { compiled: true, error_message: null },
  config_version: 7,
  calibrated_at: null,
  channels: outputs.map((id, index) => {
    const hit = roles.find(([sink]) => sink === id)
    return {
      id: 'ch-' + index,
      sink_id: id,
      index,
      role: hit ? hit[1] : null,
      name: hit ? hit[1] : '',
      attr: {
        delay_ms: 0,
        level_db: 0,
        hpf_hz: hit && hit[1] === 'LFE' ? 20 : null,
        hpf_type: hit && hit[1] === 'LFE' ? 'LR4' : null,
        lpf_hz: null,
        lpf_type: null,
        mode: 'iir',
        taps: null,
        polarity: 1,
        polarity_user: 1,
        polarity_crossover: 1,
        polarity_effective: 1,
        polarity_auto_inverted: false,
        latency_ms: 0,
        iir_coeffs_rev: 2,
        source: 'default'
      },
      attr_missing_reason: {}
    }
  }),
  output: { channels: 22, dac_map: Array.from({ length: 22 }, (_unused, index) => (index < 10 ? index : null)) },
  input: {
    channels: 10,
    map: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
    source: 'aes67',
    sdp_sha256: 'ab'.repeat(32)
  },
  device: {
    name: 'hw:CARD=UltraLite-mk5',
    state: 'running',
    probe: { available: true, sample_rate: 48000, channels: 22, reason: null }
  },
  format: {
    channels: 22,
    sample_rate: 48000,
    block_frames: 128,
    plan_rate: 48000,
    device: 'hw:CARD=UltraLite-mk5',
    source: 'rt-host'
  },
  runtime_mode: 'aes67'
}

export const limits = {
  ok: true,
  schema: 'khaen-limits/v1',
  model_schema: 'khaen-model/v1',
  max_plan_bytes: 4194304,
  max_coefficients: 1000000,
  max_matrix_cells: 65536,
  max_matrix_taps_per_cell: 4096,
  max_latency_samples: 8192,
  max_lanes: 32,
  max_input_channels: 256,
  max_dac_channels: 64,
  max_delay_ms: 50,
  min_level_db: -30,
  max_level_db: 10,
  min_cell_gain_db: -60,
  max_cell_gain_db: 0,
  crossover_modes: ['iir', 'fir'],
  crossover_types: ['LR2', 'LR4', 'LR6', 'LR8', 'BW1', 'BW2', 'BW3', 'BW4', 'BW5', 'BW6', 'BW7', 'BW8'],
  crossover_types_by_mode: {
    iir: ['LR2', 'LR4', 'BW2', 'BW4'],
    fir: ['LR2', 'LR4', 'LR6', 'LR8', 'BW1', 'BW2', 'BW3', 'BW4', 'BW5', 'BW6', 'BW7', 'BW8']
  },
  crossover_taps_min: 8,
  crossover_taps_max: 4096,
  crossover_taps_default: 1024,
  crossover_taps_options: [512, 1024, 2048, 4096],
  crossover_latency_ms: { '512': 5.3, '1024': 10.6, '2048': 21.3, '4096': 42.6 },
  block_frames: 128,
  sample_rate: 48000,
  reasons: {}
}

/**
 * 校准 job 列表 + 两个 job 详情（成功 / 失败）。
 *
 * 形状来自 docs/API.md §7 与 src/api/calibration.ts 的解析器：
 * - 列表是 summary（无 steps/artifacts）；详情才有 steps/artifacts/result/apply；
 * - rt-host 真实测量的 6 步用 RT_HOST_JOB_STEP_NAMES（离线 job 是 4 步）；
 * - 8 步是**向导**（/api/calibration/wizard/state），不是 job 的步数，两者不要混。
 */
const stepAt = (name, startSec, lenSec) => ({
  name,
  status: 'succeeded',
  started_at: new Date(Date.UTC(2026, 11, 10, 14, 2, startSec)).toISOString(),
  finished_at: new Date(Date.UTC(2026, 11, 10, 14, 2, startSec + lenSec)).toISOString(),
  sha256: null,
  detail: null
})

const ARTIFACTS = [
  {
    name: 'measurement-L.wav',
    sha256: '3f'.repeat(32),
    bytes: 2880544,
    content_type: 'audio/wav',
    downloadable: true
  },
  {
    name: 'measurement-R.wav',
    sha256: '7a'.repeat(32),
    bytes: 2880544,
    content_type: 'audio/wav',
    downloadable: true
  },
  {
    name: 'plan.json',
    sha256: 'c1'.repeat(32),
    bytes: 8123,
    content_type: 'application/json',
    downloadable: true
  },
  {
    name: 'report.md',
    sha256: 'e4'.repeat(32),
    bytes: 2140,
    content_type: 'text/markdown',
    downloadable: true
  }
]

const BANDS = [
  { hz: 63, predicted_db: -6.2, observed_db: -5.8, delta_db: 0.4, missing: false },
  { hz: 125, predicted_db: -3.1, observed_db: -3.4, delta_db: -0.3, missing: false },
  { hz: 250, predicted_db: -1.4, observed_db: -1.6, delta_db: -0.2, missing: false },
  { hz: 500, predicted_db: -0.6, observed_db: -0.5, delta_db: 0.1, missing: false },
  { hz: 1000, predicted_db: 0, observed_db: -0.2, delta_db: -0.2, missing: false },
  { hz: 2000, predicted_db: -0.4, observed_db: -0.9, delta_db: -0.5, missing: false },
  { hz: 4000, predicted_db: -1.2, observed_db: -1.9, delta_db: -0.7, missing: false },
  { hz: 8000, predicted_db: -2.8, observed_db: null, delta_db: null, missing: true }
]

export const calibrationJobs = {
  ok: true,
  schema: 'khaen-calibration-jobs/v1',
  available: true,
  total: 2,
  limit: 20,
  offset: 0,
  engine: 'real_audio',
  active_job_id: null,
  jobs: [
    {
      id: 'cal-2026-12-10-a1',
      kind: 'calibration',
      status: 'succeeded',
      verdict: 'PASS',
      created_at: '2026-12-10T14:02:00Z',
      started_at: '2026-12-10T14:02:05Z',
      finished_at: '2026-12-10T14:09:30Z',
      duration_ms: 445000,
      progress: 1,
      error: null,
      reason: null
    },
    {
      id: 'cal-2026-12-09-b7',
      kind: 'calibration',
      status: 'failed',
      verdict: null,
      created_at: '2026-12-09T20:14:00Z',
      started_at: '2026-12-09T20:14:04Z',
      finished_at: '2026-12-09T20:15:10Z',
      duration_ms: 66000,
      progress: 0.35,
      error: { code: 'measurement_incomplete', message: 'capture ended early' },
      reason: null
    }
  ],
  reasons: {}
}

export const calibrationJobDetails = {
  'cal-2026-12-10-a1': {
    ok: true,
    schema: 'khaen-calibration-job/v1',
    reasons: {},
    job: {
      ...calibrationJobs.jobs[0],
      engine: 'real_audio',
      step: null,
      apply_state: 'applied',
      applied_version: 7,
      steps: [
        stepAt('validate', 5, 4),
        stepAt('sweep_capture', 9, 212),
        stepAt('quality_check', 221, 6),
        stepAt('solve_g', 227, 121),
        stepAt('compile', 348, 12),
        stepAt('bundle', 360, 5)
      ],
      artifacts: ARTIFACTS,
      inputs: {
        plan_sha: 'c1'.repeat(32),
        baseline_upload_id: 'up-2026-12-10-0901',
        applied_upload_id: 'up-2026-12-10-1400',
        centers_hz: [63, 125, 250, 500, 1000, 2000, 4000, 8000],
        tolerance_db: 3,
        min_bands: 6
      },
      inputs_rt_host: { audible: true, channels: [0, 1], level_dbfs: -18 },
      result: {
        verdict: 'PASS',
        max_delta_db: 0.7,
        compared_bands: 7,
        missing_bands: 1,
        violations: [],
        bands: BANDS,
        design: { residual: 'FULL', admission: { accepted: true, code: null, reason: null } },
        plan: { sha256: 'c1'.repeat(32), graph_id: 'graph-preview' },
        measured: {
          baseline_upload_id: 'up-2026-12-10-0901',
          applied_upload_id: 'up-2026-12-10-1400',
          sample_rate_hz: 48000,
          source: 'rt-host capture'
        },
        simulated: null
      },
      apply: {
        state: 'applied',
        applied_version: 7,
        previous_version: 6,
        applied_at: '2026-12-10T14:10:02Z',
        plan_sha256: 'c1'.repeat(32)
      },
      fault: null
    }
  },
  'cal-2026-12-09-b7': {
    ok: true,
    schema: 'khaen-calibration-job/v1',
    reasons: {},
    job: {
      ...calibrationJobs.jobs[1],
      engine: 'real_audio',
      step: 'sweep_capture',
      apply_state: 'not_applied',
      applied_version: null,
      steps: [
        stepAt('validate', 4, 3),
        {
          name: 'sweep_capture',
          status: 'failed',
          started_at: '2026-12-09T20:14:08Z',
          finished_at: '2026-12-09T20:15:10Z',
          sha256: null,
          detail: 'capture ended early: 2 of 8 bands'
        },
        { name: 'quality_check', status: 'skipped', started_at: null, finished_at: null, sha256: null, detail: null },
        { name: 'solve_g', status: 'skipped', started_at: null, finished_at: null, sha256: null, detail: null },
        { name: 'compile', status: 'skipped', started_at: null, finished_at: null, sha256: null, detail: null },
        { name: 'bundle', status: 'skipped', started_at: null, finished_at: null, sha256: null, detail: null }
      ],
      artifacts: [ARTIFACTS[0]],
      inputs: null,
      inputs_rt_host: { audible: true, channels: [0, 1], level_dbfs: -18 },
      result: null,
      apply: null,
      fault: null
    }
  }
}