/** i18n fragment: volumeV2 (en-US). */

const messages = {
  volumeV2: {
    title: 'Volume & mute',
    sub: 'Answers only «how loud, and is it muted»',
    editable: 'Editable',
    levelTitle: 'Output level',
    levelSrc: 'Per-lane protection gain (surface=volume → prepare → commit)',
    levelDeviation: 'The control protocol has no master volume: this edits each lane protection gain, not the device master.',
    fullScale: 'Full scale (0.0 dB)',
    belowFull: '{db} dB below full scale',
    draftNone: 'Draft: none',
    draftValue: 'Draft: {db} dB (not applied)',
    prepare: 'Prepare',
    apply: 'Apply',
    drop: 'Discard',
    busy: 'Working…',
    deviceTitle: 'Device volume (MOTU)',
    muteTitle: 'Mute',
    muteSrc: '/api/mute, takes effect immediately',
    muted: 'Muted',
    unmuted: 'Not muted',
    muteAction: 'Mute',
    unmuteAction: 'Unmute',
    readback: 'Readback',
    readbackValue: 'muted={value}',
    unknown: 'unknown',
    lanes: '{count} lanes',
    handle: 'Drag the slider to set the level',
    prepareDone: 'Draft prepared',
    applyDone: 'Applied to the system',
    dropDone: 'Draft discarded',
    commitMissing: 'commit failed: the daemon returned no commit receipt.',
    applyFailed: 'apply failed: {reason}',
  }
}

export default messages
