/** i18n 分片：attrsPage（en-US）—— 与 zh-CN 键集完全对等。 */

const messages = {
  attrsPage: {
    subtitle: 'Answers only «what each channel is set to»',
    subtitleHint:
      'Shows the channel attributes computed by the background service; the page does not derive or fill in values. All three polarity columns are shown: yours, the crossover correction, and the effective result.',
    source: 'Source',
    version: 'config version {version}',
    calibratedAt: 'calibrated {time}',
    loading: 'Reading channel attributes…',
    failed: 'Could not read: {reason}',
    emptyTitle: 'No channels yet',
    emptyHint: 'Channels come from backend detection; confirm the output device on the Devices page first.',
    notWiredTitle: 'The backend did not report a channel list',
    notWiredHint: 'This backend version reports no channel list, so the page shows no invented rows.',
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
    coeffsStaleTitle: 'This channel keeps a design from coefficient revision {rev} (current is {current}). Its response differs from the current one; recomputing updates the saved design. Whether it is live depends on the config version and plan state, which are separate facts.',
    filterCell: '{type} {hz} Hz',
    missing: 'not reported',
    refresh: 'Refresh'
  }
}

export default messages
