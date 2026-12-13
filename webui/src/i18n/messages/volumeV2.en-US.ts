/** i18n fragment: volumeV2 (en-US) — D-030 software master volume page + T44 mute restore status. */

const messages = {
  volumeV2: {
    title: 'Volume',
    subtitle: 'Software master volume, 0 dB maximum (attenuation only)',
    cardTitle: 'Output volume',
    handle: 'Drag the slider to set the output volume',
    scaleMin: '−60 dB (silent)',
    scaleMax: '0 dB (full)',
    unreadable: 'unavailable',
    silent: 'silent',
    unavailableReason: 'cannot read the current volume: {reason}',
    reasonMissing: 'the backend service reported no reason',
    pending: 'Pending: {db}',
    apply: 'Apply',
    applied: 'Applied',
    failed: 'Failed: {reason}',
    muteTitle: 'Mute',
    muted: 'Muted',
    unmuted: 'Not muted',
    muteUnknown: 'Mute state unavailable',
    muteHint: 'Turn the switch on to mute the output (the saved volume value is kept)',
    unmuteHint: 'Turn the switch off to restore output at the saved volume',
    muteApplied: 'Mute state updated',
    restore: {
      title: 'Mute restore status',
      line: 'Mute restore: {state}',
      hint: 'After a rt-host or daemon restart the daemon restores the mute switch you last set. Data comes from /api/status; fields the daemon does not report are shown as not reported.',
      state: {
        restored: 'Restored',
        pending: 'In progress',
        blocked: 'Blocked',
        failed: 'Failed ({count} attempts)',
        failedUnknown: 'Failed (attempts not reported)',
        disabled: 'Disabled',
        unknown: 'Undefined value (shown as-is): {state}',
      },
      mismatch: 'Desired mute differs from the current state: desired {desired}, current {actual}; restore state: {state}',
      reason: 'Reason: {reason}',
      restoredAt: 'Last restore: {time}',
      lastAttemptAt: 'Last attempt: {time}',
      nextAttemptAt: 'Next attempt: {time}',
      disabledHint: 'Automatic restore is disabled (the daemon started with KHAEN_MUTE_RESTORE=0): the mute switch is not restored after a restart and has to be toggled manually.',
      daemonDetail: 'backend service note: {detail}',
      loadFailed: 'Cannot read the mute restore state: {reason}',
    },
  }
}

export default messages
