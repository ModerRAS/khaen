/** i18n fragment: bassPage (en-US) — key parity with zh-CN. */

const messages = {
  bassPage: {
    title: 'Bass assignment',
    sub: 'Answers «whose bass goes to which sub», plus crossover points and low-cut',
    editable: 'Editable',
    subtitle:
      'Bass assignment: channel-pair crossovers, role-level designs and sub relations. Data comes from /api/bass; when the sample rate is unknown every latency shows "pending" instead of assuming 48 kHz. This page is read-only for now.',
    version: 'config version {version}',
    sampleRate: 'sample rate {hz} Hz',
    sampleRateUnknown: 'sample rate not reported',
    sampleRateHint: 'The runtime sample rate is unknown, so crossover latency cannot be converted to milliseconds — shown as "pending" rather than assuming 48 kHz.',
    loading: 'Reading bass assignment…',
    failed: 'Could not read: {reason}',
    notWiredTitle: 'The backend did not report bass data',
    notWiredHint: 'This daemon version has no crossovers/relations arrays in /api/bass.',
    readOnly: 'Read-only: writing (changing crossover points, applying suggestions) is not wired yet',
    pairs: {
      title: 'Channel-pair crossovers',
      empty: 'No channel-pair crossover yet',
      emptyHint: 'Pairs are written by the bass assignment flow; until one exists this is empty.',
      low: 'Low channel',
      high: 'High channel',
      fc: 'Crossover',
      type: 'Type',
      mode: 'Mode',
      taps: 'taps',
      latency: 'Group delay',
      latencyHint: 'Takes the larger of the two channels attr.latency_ms (the backend already accounts for the real convolution length: 2×taps−1 when both filters are on). Unknown shows as pending — never derived from taps, which would halve it.',
      band: '{family}{order}'
    },
    roles: {
      title: 'Role-level designs',
      empty: 'No role-level design yet',
      role: 'Role',
      hpf: 'HPF',
      lpf: 'LPF',
      autoInvert: 'Auto-invert',
      source: 'Source',
      latency: 'Latency',
      latencyPending: 'pending (sample rate unknown)',
      latencyPendingHint: 'Pending is not zero: it means the backend could not produce a number (e.g. unknown sample rate), not that there is no latency.'
    },
    relations: {
      title: 'Sub relations',
      empty: 'No sub relation yet',
      emptyHint: 'A relation reads "L bass goes to SW-A"; an empty list is a legal state, not a failure.',
      from: 'From role',
      to: 'Sub',
      enabled: 'Enabled',
      disabled: 'kept but inactive',
      disabledHint: 'This relation still exists but does not take effect right now (same nature as connected:false in routing).',
    },
    suggestion: {
      title: 'Calibration suggestion',
      unavailable: 'Not implemented: the backend always returns null here and has no computation, so this page offers no entry point.'
    },
    write: {
    readbackMismatch: 'readback differs from expectation: {count} item(s) did not take effect as written (the daemon accepted it but the readback differs; the draft is kept so you can retry).',
      hint: 'Editable: sub-relation switches and role-level crossover points. Saving submits the whole table with a version lock; on 409 it re-reads and replays this change.',
      saved: 'Saved',
      conflict: 'Version conflict: the latest config was re-read, please try again',
      invalidNumber: 'Enter a non-negative number',
      hpfAboveLpf: 'The high-pass must stay below the low-pass'
    },
    mode: { iir: 'IIR', fir: 'FIR' },
    off: 'off',
    dash: '—'
  }
}

export default messages
