/** i18n fragment: logsV2 (en-US) — the "logs" page from the final design. */

const messages = {
  logsV2: {
    title: 'Logs',
    sub: 'the diagnostics page: only answers "what happened"',
    readonly: 'read-only',
    cardTitle: 'System log',
    filterNote: 'the daemon returns raw journalctl lines without severity: warn / error filter by text keyword, not by log level.',
    filter: { all: 'all', warn: 'warn', error: 'error' },
    unit: 'Unit',
    autoRefresh: 'auto refresh',
    autoOn: 'auto refreshing (5s)',
    empty: 'no log lines (journalctl may need privileges, or the unit printed nothing)',
    unavailable: 'logs unavailable',
    count: 'showing {count} / {total} lines'
  }
}

export default messages
