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
    count: 'showing {count} / {total} lines',
    // T49: the AES67 page links here with ?q=khaen-aes67-adapt; minimal keyword filter.
    queryLabel: 'Keyword',
    queryPlaceholder: 'filter by keyword (e.g. khaen-aes67-adapt)',
    queryClear: 'clear',
    queryActive: 'filtered by "{q}"',
    refreshFailed: 'Refresh failed: {reason} (showing the last successful logs)'
  }
}

export default messages
