/** i18n fragment: volumeV2 (en-US) — D-030 software master volume page. */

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
    reasonMissing: 'the daemon reported no reason',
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
  }
}

export default messages