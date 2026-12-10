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

const inputs = [
  { id: 'c0', label: 'L', source: '239.69.67.1:5004:0' },
  { id: 'c1', label: 'R', source: '239.69.67.1:5004:1' },
  { id: 'c2', label: 'ch0', source: '239.69.99.1:5099:0' },
  { id: 'c3', label: 'ch1', source: '239.69.99.1:5099:1' },
  { id: 'c4', label: 'ch2', source: '239.69.99.1:5099:2' },
  { id: 'c5', label: 'ch3', source: '239.69.99.1:5099:3' },
  { id: 'c6', label: 'ch4', source: '239.69.99.1:5099:4' },
  { id: 'c7', label: 'ch5', source: '239.69.99.1:5099:5' },
  { id: 'c8', label: 'ch6', source: '239.69.99.1:5099:6' },
  { id: 'c9', label: 'ch7', source: '239.69.99.1:5099:7' }
]

const connected = [
  ['c0', 'motu:0'], ['c1', 'motu:1'], ['c2', 'motu:2'], ['c3', 'motu:3'],
  ['c4', 'motu:4'], ['c5', 'motu:5'], ['c0', 'motu:20'], ['c1', 'motu:21']
]

const cells = connected.map(([inChannel, outChannel], index) => ({
  in_channel: inChannel,
  out_channel: outChannel,
  gain_db: index === 2 ? -3 : 0,
  connected: true
}))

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
  })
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
