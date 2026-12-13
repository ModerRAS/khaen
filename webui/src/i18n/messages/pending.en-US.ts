/** i18n fragment: pending (en-US) — cross-page unapplied changes. */

const messages = {
  pending: {
    chip: 'Unapplied changes {count} (local draft)',
    chipApplied: '{count} applied',
    openApplied: 'View applied records ({count})',
    appliedTitle: 'Applied this session',
    appliedBadge: 'applied',
    open: 'Open unapplied changes ({count})',
    title: 'Unapplied changes',
    titleApplied: 'Change log',
    hint: 'Edits stay as local drafts first; Apply on the page and the panel in the corner submit the same thing. On success the entry moves to Applied with a timestamp — there is no half-saved state.',
    apply: 'Apply (takes effect now)',
    applying: 'applying…',
    discard: 'Discard all',
    progress: 'applying {group} ({index}/{total})…',
    partial: 'applied {applied}/{total} groups; {group} failed: {reason}',
    done: 'applied {count} group(s)',
    forbiddenHint: 'Your session has expired: reload the page, sign in and try again',
    locked: 'Applying — hold edits; changing a layer midway desyncs it from the groups already applied.',
      livePaused: 'pending drafts: live numbers are paused so edits are not pushed back',
      liveOffline: 'live data disconnected (numbers stay at the last values; the browser reconnects automatically)',
    discarded: 'discarded all changes'
  }
}

export default messages
