/** i18n fragment: overviewV2 (en-US). */

const messages = {
  overviewV2: {
    title: 'Overview',
    sub: 'Answers only «is it healthy, is there anything to do»',
    readonly: 'Read-only',
    tileRun: 'Run',
    tileMuted: 'Mute',
    tileClock: 'Clock',
    tileFault: 'Fault',
    srcRun: 'Source: backend run state',
    srcMuted: 'Source: backend mute state',
    srcClock: 'Source: backend clock info',
    srcFault: 'Source: backend last error',
    srcInput: 'Source: backend input stats',
    srcOutput: 'Source: backend output stats',
    inputTitle: 'Input',
    outputTitle: 'Output',
    packets: 'Packets',
    underruns: 'Underruns',
    jitter: 'Jitter buffer',
    blocks: 'Blocks',
    xruns: 'xruns',
    outErrors: 'Write errors',
    todoTitle: 'Anything to do',
    todoNone: 'Nothing pending',
    todoHint: 'Empty while healthy; only a fault, a failed calibration or a missing device adds an actionable line here.',
    todoFault: 'Fault to handle: {reason}',
    todoMuted: 'Currently muted',
    actions: 'Handle it',
    refresh: 'Refresh',
    loading: 'Reading status…',
    failed: 'Could not read: {reason}',
    unknown: 'unknown',
    muted: 'Muted',
    unmuted: 'Not muted',
    clockOk: '{rate} asserted',
    asserted: 'asserted',
    notAsserted: 'not asserted',
    clockUnasserted: '{rate} not asserted',
    noFault: 'None',
    frames: '{count} frames'
  }
}

export default messages
