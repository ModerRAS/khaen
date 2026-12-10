/** i18n fragment: calibV2 (en-US) — 5-step calibration wizard from the final design. */

const messages = {
  calibV2: {
    title: 'Calibration',
    sub: 'Measure the real room once, then decide how it should sound',
    running: 'running',
    idle: 'idle',
    unknown: 'unknown',
    unreported: 'not reported',
    step: { type: 'type', audible: 'audible', params: 'stages', run: 'run', result: 'result' },
    next: 'Next',
    back: 'Back',
    cancel: 'Cancel',
    needAudible: 'Tick "I confirm it is safe to make sound" first — a real measurement is audible and the daemon refuses silent requests',
    badChannels: 'channels must be integers 0–21 separated by commas',
    badLevel: 'level must be between -60 and -1 dBFS',
    startFailed: 'could not start: {reason}',
    started: 'measurement started (job {id})',
    cancelled: 'cancelled',
    cancelFailed: 'cancel failed: {reason}',
    muted: 'muted (software)',
    notMuted: 'not muted',
    s1: {
      title: 'Step 1 · Choose the type',
      hint: 'only one active job at a time; a conflict returns 409 with the existing job',
      targetNote: 'The target curve is not chosen here: measure first, then draw what you want to hear in step 5.'
    },
    kindFull: 'full',
    kindRetest: 'retest',
    kindEmperor: 'emperor multi-stage',
    retestWhy: 'the daemon only has single_point_offline / single_point_rt_host job kinds; there is no retest',
    emperorWhy: 'emperor multi-stage is not implemented in the daemon (no job kind, no stage table)',
    label: 'Label',
    labelPlaceholder: 'e.g. living room, night (note only, not uploaded)',
    s2: {
      title: 'Step 2 · Authorise audible sweeps',
      hint: 'real_audio=true · backend=alsa · each sweep ≤ 10 s, silence in between',
      muteNow: 'Muted now',
      after: 'Afterwards',
      jobs: 'Existing jobs',
      confirm: 'I confirm it is safe to make sound now (audible_sweep_authorized)',
      restore: 'restore mute (unchanged)',
      busy: 'a job is already running ({id}): the daemon answers 409; wait or cancel it first.'
    },
    s3: {
      title: 'Step 3 · Stages and parameters',
      hint: 'rt-host single-point measurement: validate → sweep_capture → quality_check → solve_g → compile → bundle',
      stages: 'Will run',
      estimate: 'Estimate',
      channels: 'Channels (optional, 0–21, comma separated)',
      level: 'Sweep level dBFS (optional)',
      levelAuto: 'empty = decided by rt-host',
      start: 'Start calibration'
    },
    starting: 'starting…',
    s4: {
      loadingDetail: 'loading job detail ({id})…',
      title: 'Step 4 · Running',
      hint: 'steps map the daemon stages honestly; no skipping straight to success',
      noJob: 'no job yet: start from step 3',
      singlePoint: 'the daemon rt-host job is a single-point measurement: there is no API to add / re-measure / delete points, so no fake point list here.',
      toResult: 'Done, see result'
    },
    s5: {
      title: 'Step 5 · Result',
      hint: 'the verdict comes from the real computation; FAIL is not hidden',
      restart: 'Start over'
    },
    jobId: 'Job',
    jobKind: 'Kind',
    colEngine: 'Engine',
    colStatus: 'Status',
    colId: 'Job',
    colCreated: 'Created',
    history: 'Past jobs ({count})',
    historyEmpty: 'no jobs yet'
  }
}

export default messages
