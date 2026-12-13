/**
 * i18n shard: uiLayout (en-US) — mobile group collapsing (task-30).
 *
 * Rules (enforced by scripts/i18n-check.mjs): only new keys live here, keys must stay in
 * lockstep with uiLayout.zh-CN.ts, and the top-level namespace uiLayout.* belongs to this shard.
 */
const messages = {
  uiLayout: {
    group: {
      toggleAria: '{title}: expand or collapse'
    },
    devices: {
      inputSummary: '{device} · {channels} inputs',
      outputSummary: '{channels} outputs · {rate}',
      mappingSummary: '{channels} channels · {mapped} mapped'
    },
    attrs: {
      tableTitle: 'Channel attributes',
      tableSummary: '{channels} channels · {assigned} assigned',
      speakerSummary: '{count} testable channels',
      notesTitle: 'Notes',
      notesSummary: 'How delay and filters are reported'
    }
  }
}

export default messages
