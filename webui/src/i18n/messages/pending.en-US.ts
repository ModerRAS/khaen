/** i18n fragment: pending (en-US) — cross-page unapplied changes. */

const messages = {
  pending: {
    chip: 'Unapplied changes {count} (local draft)',
    open: 'Open unapplied changes ({count})',
    title: 'Unapplied changes',
    hint: 'Edits live only in a browser-local draft (restored after refresh); nothing reaches the device until "Apply (takes effect now)", which pushes page by page. khaen has no "saved but inactive" step.',
    apply: 'Apply (takes effect now)',
    applying: 'applying…',
    discard: 'Discard all',
    progress: 'applying {group} ({index}/{total})…',
    partial: 'applied {applied}/{total} groups; {group} failed: {reason}',
    done: 'applied {count} group(s)',
    forbiddenHint: 'session token rejected (missing CSRF header): refresh the page and sign in again',
    locked: 'Applying — hold edits; changing a layer midway desyncs it from the groups already applied.',
      livePaused: 'pending drafts: live numbers are paused so edits are not pushed back',
      liveOffline: 'live data disconnected (numbers stay at the last values; the browser reconnects automatically)',
    discarded: 'discarded all changes'
  }
}

export default messages
