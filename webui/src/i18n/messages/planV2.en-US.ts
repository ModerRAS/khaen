/** i18n fragment: planV2 (en-US). */

const messages = {
  planV2: {
    writable: 'writable: upload and rollback',
  downloadUnavailable: 'the daemon exposes no plan download endpoint (upload/history/inspect only)',
  uploadTooBig: 'file exceeds the 4 MiB limit; not uploaded',
  uploadBadMagic: 'not a khaen plan file (missing KHAENPLN header); not uploaded',
  uploadOk: 'uploaded and stored (sha256 {sha}…), not yet active',
  uploadFailed: 'upload failed: {reason}',
  rollbackHint: 'rollback creates a new version; history is kept',
  rollbackOk: 'rolled back: new version on top of v{version}; history kept',
  rollbackFailed: 'rollback failed: {reason}',
    tab: {
      plan: 'Plan',
      struct: 'Structure',
      attr: 'Attributes'
    },
    struct: {
      inputs: 'Input channels',
      outputs: 'Output channels',
      readonlyHint: 'read-only: edit on the AES67 input page',
      noStreams: 'no AES67 input stream',
      group: 'group',
      port: 'port',
      channels: 'channels',
      map: 'map start',
      name: 'name',
      summary: '{streams} streams · {channels} channels',
      editHint: 'Changing these needs a hot reconfig: edit on the AES67 input page (single editor).',
      usedHint: 'used {used} / {total}',
      unassigned: 'unassigned',
      outputEditHint: 'Assign DAC roles on the Devices & mapping page; changing roles also needs a hot reconfig.'
    },
    attr: {
    sharedHint: 'same component as the Channel attributes page',
      title: 'Channel attributes',
      readonlyHint: 'read-only: edit on the channel attributes page',
      unavailable: 'daemon did not report channels[]; attributes unavailable',
      label: 'label',
      polarity: 'polarity',
      delay: 'delay ms',
      level: 'level dB',
      unassigned: 'unassigned',
      editHint: 'Polarity and filters take effect at the block boundary (no hot reconfig): edit on the Channel attributes page.'
    },
    title: 'Plan',
    sub: 'Answers only «which processing plan is in use»',
    readonly: 'Read-only',
    current: 'Current plan',
    sourceTag: 'source {source}',
    graphId: 'graph_id',
    version: 'Version',
    latency: 'Latency samples',
    segments: 'Segments',
    noPlan: 'No plan is applied yet',
    download: 'Download plan',
    upload: 'Upload plan…',
    openHistory: 'Open history in a new tab',
    history: 'History & rollback',
    historyHint: 'A rollback creates a new version and never deletes history',
    colVersion: 'Version',
    colSource: 'Source',
    colTime: 'Time',
    colAction: 'Action',
    currentRow: 'current',
    rollback: 'Roll back',
    notAvailable: 'Not wired yet',
    unknown: 'unknown',
    refresh: 'Refresh',
    empty: 'No history versions'
  }
}

export default messages
