/** i18n 分片：routingMatrix（en-US）—— 与 zh-CN 键集完全对等。 */

const messages = {
  routingMatrix: {
    title: 'Routing matrix (content channels → DAC)',
    subtitle:
      'Source: GET /api/routing. cells are the only truth: no entry means no route, and an empty table means everything is silent (a legal state, not a failure). Gains are dB only; a disconnected channel keeps its last gain and is shown dimmed.',
    sourceServer: 'from the daemon',
    graphActive: 'graph and latency from the same snapshot',
    graphStale: 'graph is stale',
    graphUnknown: 'not reported by the backend',
    version: 'config version {version}',
    loading: 'Reading routing…',
    failed: 'Could not read routing: {reason}',
    emptyTitle: 'No routes yet',
    emptyHint: 'Every output is currently silent. Apply a preset as a starting point, or connect manually later.',
    presetLabel: 'Apply preset',
    preset: {
      center_downmix: 'Center into L/R (−3 dB)',
      lfe_assign: 'L/R into subwoofers',
      fanout: 'Fan-out (every input to all assigned outputs)',
    },
    presetApplied: 'Preset applied: {changed} cell(s) changed',
    presetConflict: 'Version conflict: this page is out of date, refresh and retry',
    presetBusy: 'Applying…',
    table: {
      input: 'Input',
      output: 'Output',
      none: '—',
      disconnected: 'not connected (last gain {gain} dB)',
      gain: '{gain} dB',
      disconnect: 'Disconnect (keep current gain)',
    },
    latency: {
      title: 'Latency',
      total: 'total {ms}',
      admission: 'admission budget {used} / {budget} samples',
      unknown: 'the backend did not report latency',
    },
    editNotWired: 'Per-cell gain editing is not wired yet',
    editHint: 'Click a cell to edit gain, × disconnects',
    cellSaved: 'Saved',
    refresh: 'Refresh',
  },
}

export default messages
