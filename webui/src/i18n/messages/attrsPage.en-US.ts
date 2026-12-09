/** i18n 分片：attrsPage（en-US）—— 与 zh-CN 键集完全对等。 */

const messages = {
  attrsPage: {
    subtitle:
      'Echoes the channel attributes computed by the daemon; the UI derives nothing and fills nothing. All three polarity columns are shown: user, crossover compensation and effective. When LR2 auto-inversion stacks with a manual inversion the result is in phase, and showing only the result would make users think their inversion did not apply.',
    source: 'Source',
    version: 'config version {version}',
    calibratedAt: 'calibrated {time}',
    loading: 'Reading channel attributes…',
    failed: 'Could not read: {reason}',
    emptyTitle: 'No channels yet',
    emptyHint: 'Channels are discovered by the daemon; confirm the output device under Devices & mapping first.',
    notWiredTitle: 'The backend did not report a channel list',
    notWiredHint: 'This daemon version has no channels array in /api/channels, so the page shows no rows rather than inventing them.',
    reasonTitle: 'This channel has no attributes',
    table: {
      channel: 'Channel',
      polarityUser: 'User polarity',
      polarityCrossover: 'Crossover comp.',
      polarityEffective: 'Effective',
      delay: 'Delay ms',
      level: 'Level dB',
      hpf: 'HPF',
      lpf: 'LPF',
      latency: 'Internal latency',
      source: 'Source'
    },
    polarity: { normal: 'In phase', inverted: 'Inverted' },
    noFixedLatency: 'no fixed latency',
    latencyZero: '{value} ms · no fixed latency',
    autoInverted: 'auto-inverted by crossover',
    latencyPending: 'pending (sample rate unknown)',
    partial: 'Some fields not reported',
    rawPolarity: 'Raw hot-parameter polarity: {value}',
    coeffsStale: 'Coefficients updated — recalculate',
    coeffsStaleTitle: 'This channel keeps a design saved with IIR coefficients rev {rev} (current rev {current}). Its response differs from the new version; recalculating updates the saved design only. Whether it is live depends on the config version and graph_id_status — two independent facts.',
    filterCell: '{type} {hz} Hz',
    missing: 'not reported',
    refresh: 'Refresh'
  }
}

export default messages
