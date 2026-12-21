/** i18n fragment: confirmGate (en-US) — second-confirmation texts for audible / unmute / engine control / retry readback (T378 / T402). */

const messages = {
  confirmGate: {
    cancel: 'Cancel',
    speakerTitle: 'Play a test tone?',
    speakerMessage: 'A {seconds} s test tone will play on {role}, and the room will hear it. Continue?',
    speakerOk: 'Play test tone',
    sweepTitle: 'Test every channel in turn?',
    sweepMessage: 'Test tones will play on {count} channels one after another ({seconds} s each, about 0.4 s apart), so the room stays audible for about {totalSeconds} s. Continue?',
    sweepOk: 'Start channel sweep',
    unmuteTitle: 'Unmute?',
    unmuteMessage: 'Unmuting brings the sound back immediately. Continue?',
    unmuteOk: 'Unmute',
    engineStartTitle: 'Start the audio engine?',
    engineStartMessage: 'Starting the audio engine interrupts the audio for a few seconds, then sound resumes. Continue?',
    engineStartOk: 'Start engine',
    engineStopTitle: 'Stop the audio engine?',
    engineStopMessage: 'Stopping the audio engine interrupts the audio for a few seconds; nothing is heard until it is started again. Continue?',
    engineStopOk: 'Stop engine',
    retryReadbackTitle: 'Ask the device supervisor to retry the readback now?',
    retryReadbackMessage: 'The device supervisor will immediately re-read the device rate/state; audio may be interrupted briefly. No configuration is changed. Continue?',
    retryReadbackOk: 'Retry readback',
    planRollbackTitle: 'Roll back to plan v{version}?',
    planRollbackMessage: 'The active plan will switch back to historical version v{version} (the daemon records a new rollback version; history is kept). The engine will reconfigure to the new plan and audio may be interrupted briefly. Continue?',
    planRollbackOk: 'Roll back plan'
  }
}

export default messages
