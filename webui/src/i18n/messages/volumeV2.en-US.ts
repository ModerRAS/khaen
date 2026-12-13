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
      hint: 'After the audio engine or background service restarts, your last mute state comes back; fields that could not be read show as not reported.',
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
      disabledHint: 'Auto restore is off in this deployment: mute state is not restored after a restart, so toggle it yourself.',
      daemonDetail: 'backend service note: {detail}',
      loadFailed: 'Cannot read the mute restore state: {reason}',
    },
  }
}

export default messages
