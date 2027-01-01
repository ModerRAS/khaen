/**
 * en-US —— 与 zh-CN 键集**完全对等**（类型 Messages 强制；scripts/i18n-check.mjs 复核）。
 * 英文通常比中文长：新增文案时注意窄屏（390px）不截断/不溢出（PLAN §11.6）。
 */
import type { Messages } from './zh-CN'

const messages: Messages = {
  speakerTestUi: {
    kind: 'tone',
    kindSine: 'sine 1 kHz',
    kindNoise: 'noise',
    cardTitle: 'Speaker test',
    cardHint: 'click once to play 1.5 s at -30 dBFS; only one speaker sounds at a time.',
    testAll: 'Test all in order',
    stopAll: 'Stop',
    play: 'Play',
    stop: 'Stop',
    unassigned: 'unassigned',
    busy: 'calibration or another flow is busy; try again later ({reason})',
    notWired: 'speaker test is not wired: {reason}',
    noReason: 'The background service gave no reason',
    capabilityUnknown: 'The capability snapshot has no speaker-test state: whether a tone can play is only known after one request, and a failure shows the raw backend message.',
    gateDenied: 'audible gate denied: {reason}',
    failed: 'test failed',
    failedReason: 'test failed: {reason}'
  },
  attrsPanel: {
    editable: 'editable',
    bannerTitle: 'Latest calibration',
    bannerValue: '{time} · version {version}',
    bannerUnknown: 'No calibration time reported',
    bannerNote: 'polarity/delay/level below come from the calibration; manual edits are marked and become the next starting point.',
    gotoCalibration: 'Go to calibration →',
    showUnassigned: 'Show unassigned channels',
    changes: '{count} changes',
    undo: 'Undo changes',
    apply: 'Apply',
    applying: 'applying {done}/{total}',
    applyBusy: 'engine busy (409): retry later; applied channels are not rolled back',
    applyBusyCode: '{busy}; the background service said: {reason}',
    applyRolledBack: '{failure}; rolled back the previous {rolled} change(s) in reverse order, nothing took effect.',
    applyRollbackFailed: '{failure}; rolling back the applied changes **failed** ({reason}): refresh and check these dirty channels by hand: {dirty}',
        attrsReadbackMismatch: 'Read-back differs: {dirty} (the write was accepted but reads back differently; the draft is kept so you can check and retry).',
applyFailedAt: 'applied {done}/{total}; item {next} failed: {reason}',
    forbiddenHint: 'Your session has expired: reload the page, sign in and try again',
    colDevice: 'device',
    colChannel: 'channel',
    colRole: 'role',
    colPolarity: 'polarity',
    colDelay: 'delay ms',
    colLevel: 'level dB',
    colHpf: 'HPF',
    colLpf: 'LPF',
    colSource: 'source',
    colTest: 'test',
    polarityTooltip: 'user {user} × crossover {crossover} → effective {effective}',
    latencyTooltip: 'engine latency {ms} ms',
    latencyPending: 'engine latency pending (sample rate unknown)',
    latencyNone: 'no fixed latency',
    unknown: 'unknown',
    unassigned: 'unassigned',
    partial: 'partial',
    coeffsStale: 'coeffs stale',
    coeffsStaleTitle: 'this channel uses older coefficients (rev {rev}, current {current})',
    loading: 'Reading channel info…',
    failed: 'cannot read channel attributes: {reason}',
    notWired: 'No channel list reported, so channel attributes are unavailable.',
    empty: 'no channels yet.',
    footDelay: 'delay follows the speed of sound: 1 ms ≈ 34.3 cm (343 m/s at 20 °C).',
    footFilters: 'HPF/LPF come from the bass allocation; read-only here.',
    draftInvalid: '{count} input(s) are not valid numbers: fix them before applying (the apply button is blocked, these values are not silently skipped).',
    draftInvalidCell: 'not a valid number: fix it before applying; an empty box undoes this field draft.',
    draftClearHint: "Emptying a box undoes that field's local change (the background service has no clear-to-unset call)."
  },
  app: {
    name: 'khaen',
    tagline: 'Real-time audio DSP engine console',
    version: 'Version {version}'
  },
  common: {
    dash: '—',
    notWired: 'Not wired',
    refresh: 'Refresh',
    cancel: 'Cancel',
    confirm: 'Confirm',
    close: 'Close',
    loading: 'Loading',
    unknown: 'Unknown',
    yes: 'Yes',
    no: 'No',
    none: 'None',
    retry: 'Retry',
    gapTask: '(not wired yet)'
  },
  nav: {
    overview: 'Overview',
    volume: 'Volume & mute',
    plan: 'Plan',
    devices: 'Devices & mapping',
    bass: 'Bass allocation',
    attrs: 'Channel attributes',
    mode: 'Operating mode',
    channels: 'Plan & channels',
    aes67: 'AES67 input',
    routing: 'Routing matrix',
    layout: 'Content layout',
    speakers: "Speaker layout",
    format: 'Audio format',
    calibration: 'Calibration',
    system: 'System',
    logs: 'Logs'
  },
  navGroup: {
    main: 'Main',
    system: 'System'
  },
  pages: {
    pendingDesc: 'Skeleton ready; waiting for backend endpoints. See FRONTEND-SPEC for data ownership.',
    pendingTruth: 'Not wired',
  },
  ui: {
    channelTable: {
      device: 'Device',
      channel: 'Channel',
      role: 'Role',
      polarityLabel: 'Polarity',
      delay: 'Delay',
      level: 'Level',
      hpf: 'HPF (high-pass)',
      lpf: 'LPF (low-pass)',
      source: 'Source',
      empty: 'No channel data',
      emptyHint: 'Confirm output devices on the Devices page first: the channel list comes from backend detection and nothing is filled in here.',
      polarity: { normal: 'Normal', inverted: 'Inverted' },
    },
    role: { unassigned: 'Unassigned' },
    crossover: {
      channel: 'Channel',
      hpf: 'High-pass (Hz)',
      hpfSlope: 'High-pass slope',
      lpf: 'Low-pass (Hz)',
      lpfSlope: 'Low-pass slope',
      source: 'Source',
      invalidRange: '{channel}: high-pass ({hpf} Hz) must stay below low-pass ({lpf} Hz)',
      empty: 'No crossover settings',
      emptyHint: 'Crossover follows what Bass allocation saved: set up bass routing there first, then fill in high/low-pass.',
      slope: { lr2: 'LR2', lr4: 'LR4', lr8: 'LR8', bw2: 'BW2', bw4: 'BW4', linear: 'Linear phase' },
    },
  },
  valueSource: {
    calibration: 'Calibration',
    manual: 'Manual',
    default: 'Default',
  },
  applyBar: {
    dirty: '{n} changes',
    undo: 'Undo',
    reset: 'Revert',
    waiting: 'Waiting for apply…',
    apply: 'Apply',
  },
  shell: {
    collapse: 'Collapse sidebar',
    expand: 'Expand sidebar',
    menu: 'Open navigation',
    hostLinkNotWired: 'Control link not wired',
    hostLinkConnected: 'Control link connected',
    hostLinkStale: 'Control link status is stale',
    footerWeb: 'web {version}',
    footerDaemon: 'service {version}',
    footerDaemonUnknown: 'service —',
    upgradeAvailable: 'A new version is available — click to refresh',
  },
  topbar: {
    runState: 'Run state',
    plan: 'Plan version',
    deviceRate: 'Device rate',
    changePassword: 'Change password',
    logout: 'Sign out',
    userMenu: 'User menu',
    themeToggle: 'Toggle dark / light',
    version: 'Version',
    versionHint: 'Release version (from the background service); no value is shown while it is unknown'
  },
  theme: {
    label: 'Theme',
    system: 'Follow system',
    dark: 'Dark',
    light: 'Light',
    toggleToDark: 'Switch to dark',
    toggleToLight: 'Switch to light'
  },
  locale: {
    label: 'Language',
    zhCN: '简体中文',
    enUS: 'English'
  },
  status: {
    running: 'Running',
    faulted: 'Faulted',
    muted: 'Muted',
    safe: 'Safe',
    unknown: 'Unknown'
  },
  truth: {
    actual: 'Measured',
    demo: 'Illustrative',
    notWired: 'Not wired',
    unreported: 'Not reported'
  },
  fault: {
    title: 'Runtime fault',
    desc: 'Runtime fault reported by the background service; it says so explicitly when nothing is latched.',
    wizardTitle: 'Runtime fault',
    wizardDesc:
      'The runtime fault this measurement runs under; fields come from the backend status, not from this job. Recoverable only names how it clears, not that it has cleared.',
    jobTitle: 'Fault reported by this job',
    jobDesc: "From this job's details; when the backend does not report it, the current runtime fault is shown.",
    none: 'No latched fault (the background service explicitly reports none).',
    unreportedReason: 'Fault not reported: {reason}',
    unreportedNoReason:
      'Fault not reported: the backend gave no fault details (older version or degraded read); that is not the same as no fault.',
    malformed: 'The fault field is malformed and cannot be parsed ({detail}); no conclusion is drawn about whether a fault occurred.',
    unknownValueHint: ' (value not defined by the backend; shown as-is)',
    recoverableNote: '"Recoverable" only names the recovery category; the fault is still latched - it is not written as "recovered".',
    field: {
      scope: 'Scope',
      recoverability: 'Recoverability',
      recoverable: 'Recoverable',
      action: 'Suggested action',
      bypass: 'Bypassable by calibration',
      block: 'First block',
      reason: 'Reason code',
      message: 'Backend message'
    },
    scope: {
      input: 'Input',
      output: 'Output',
      processor: 'Processor',
      device: 'Device',
      plan: 'Plan',
      config: 'Config'
    },
    recoverability: {
      automatic: 'Automatic',
      controlPlane: 'Needs a manual clear',
      restartRequired: 'Restart required',
      hardwareRequired: 'Hardware required'
    },
    recoverabilityHint: {
      automatic: 'Clears itself once audio recovers (for example input flows again and the underrun counter resets).',
      controlPlane: 'Needs a manual action to clear (for example retrying the device or reloading the plan).',
      restartRequired: 'Needs a configuration/plan change and a process restart.',
      hardwareRequired: 'Needs hardware or on-site manual handling (for example a missing device).'
    },
    action: {
      enterCalibrationOrResumeInput: 'Enter calibration or resume input',
      retryDevice: 'Retry device',
      reloadPlan: 'Reload plan',
      restartProcess: 'Restart process',
      manualOnly: 'Manual handling only'
    },
    recoverable: {
      yes: 'Recoverable (not yet recovered)',
      no: 'Not automatically recoverable'
    },
    bypass: {
      yes: 'Yes: calibration first pauses input and clears input-only latched faults',
      no: 'No: calibration will not bypass this fault (stays fail-closed)'
    }
  },
  login: {
    pageTitle: 'Sign in',
    title: {
      setup: 'Set the admin password',
      login: 'Sign in to khaen'
    },
    desc: {
      setup: 'First run: choose an admin password (at least {min} characters). The console opens right after it is saved.',
      login: 'Enter the admin password to open the console.'
    },
    field: {
      password: 'Password',
      confirm: 'Repeat password'
    },
    placeholder: {
      password: 'Enter password',
      confirm: 'Repeat password'
    },
    action: {
      submitSetup: 'Set password and continue',
      submitLogin: 'Sign in',
      retry: 'Retry'
    },
    state: {
      checking: 'Checking authentication status…',
      unavailable: 'Cannot reach the backend service'
    },
    validation: {
      required: 'Password is required',
      tooShort: 'Password must be at least {min} characters',
      mismatch: 'The two passwords do not match'
    },
    notice: {
      sessionExpired: 'Your session has expired. Please sign in again.',
      alreadyConfigured: 'The admin password is already set. Please sign in.',
      passwordChanged: 'Password changed. Every session has been invalidated; sign in again with the new password.'
    },
    footer: {
      version: 'Version {version}',
      build: 'Build {id}'
    }
  },
  error: {
    auth: {
      invalidCredentials: 'Wrong password. Try again.',
      invalidCurrentPassword: 'The current password is incorrect.',
      rateLimited: 'Too many attempts (max 5 per minute). Please wait and try again.',
      alreadyConfigured: 'The admin password is already set. Please sign in.',
      notConfigured: 'The daemon has no admin password yet. Refresh the page and retry.',
      csrfInvalid: 'Request verification failed. Refresh the page and retry.',
      validation: 'The submitted values are not valid.',
      unauthenticated: 'Sign in to continue.',
      sessionExpired: 'Your session has expired. Please sign in again.',
      network: 'Cannot reach the backend service (not running or network down). Check it and retry.',
      server: 'Server error. Please retry later.',
      unknown: 'Unexpected error. Please retry.'
    },
    status: {
      network: 'Cannot fetch the status: daemon unreachable (not running or network down). Check it and retry.',
      timeout: 'Fetching the status timed out. Please retry.',
      unauthorized: 'Your session has expired. Please sign in again.',
      server: 'The daemon returned a server error. Please retry later.',
      invalidResponse: 'The daemon returned an invalid status document (not khaen-status/v1); it was rejected instead of displayed.',
      unknown: 'Fetching the status failed. Please retry.'
    },
    calibration: {
      network: 'Cannot reach the backend service (not running or network down). Check it and retry.',
      timeout: 'The calibration request timed out. Please retry.',
      unauthorized: 'Your session has expired. Please sign in again.',
      notWired: 'The calibration backend is not wired yet: this action is unavailable (no fake data or fake success).',
      busy: 'Another calibration job is running. Wait for it to finish or cancel it first.',
      conflict: 'The current state does not allow this action (already applied/rolled back or prerequisites missing). Refresh and retry.',
      targetCurveInUse: 'This target curve is still referenced - another curve uses it as its base, or an older version points to it. Remove that reference or delete the older version first.',
      notFound: 'The target does not exist (job/upload/artifact may have been removed).',
      invalidRequest: 'The request parameters are invalid; check the form and retry.',
      uploadTooLarge: 'The uploaded file exceeds the size limit (64 MiB).',
      unsupportedFormat: 'Unsupported file format: calibration input requires 48 kHz / 16–24 bit / mono or stereo WAV.',
      server: 'The daemon returned a server error. Please retry later.',
      invalidResponse: 'The daemon returned an invalid calibration document; it was rejected instead of displayed.',
      unknown: 'The calibration action failed. Please retry.'
    },
    system: {
      network: 'Cannot load the system information: the daemon is unreachable (not running or network down). Check it and retry.',
      timeout: 'Loading the system information timed out. Please retry.',
      unauthorized: 'Your session has expired. Please sign in again.',
      invalidResponse: 'The daemon returned an invalid system document; it was rejected instead of displayed.',
      disabled: 'The backend does not allow this action (restart requires the daemon to run with KHAEN_ALLOW_RESTART=1).',
      unavailable: 'This capability is not wired on the backend (journalctl / systemctl unavailable or not implemented); no fake data is shown.',
      validation: 'The submitted values are not valid; check them and retry.',
      server: 'Server error. Please retry later.',
      unknown: 'The system action failed. Please retry.'
    },
    control: {
      network: 'Cannot reach the backend service (not running or network down). Check it and retry.',
      timeout: 'The control request timed out. Please retry.',
      unauthorized: 'Your session has expired. Please sign in again.',
      hostLinkUnavailable:
        'The daemon to rt-host control channel is unavailable (the control socket is unreachable): the write was not sent and the page will not show a fake success.',
      unsupported: 'The backend explicitly does not support this action (unsupported); it will not pretend to succeed.',
      notWired: 'The daemon does not have this capability yet (not_wired); no fake data is shown.',
      noBasePlan: 'There is no committed plan to patch volume gains (no_base_plan): apply a plan on the plan page first.',
      tokenInvalid: 'The engine_token is invalid or the draft was replaced (engine_token_invalid): prepare again.',
      admissionRejected: 'The plan patch was rejected by admission (admission_rejected): adjust the gains and retry.',
      noHistory: 'There is no committed history to roll back to (no_history).',
      notFound: 'The target resource was not found (the backend may not implement this endpoint yet).',
      invalidRequest: 'The request parameters are invalid (bad_request); check the input and retry.',
      conflict: 'The current state does not allow this action (conflict); refresh and retry.',
      server: 'The daemon returned a server error. Please retry later.',
      invalidResponse: 'The daemon returned an invalid control document; it was rejected instead of treated as success.',
      unknown: 'The control action failed. Please retry.'
    },
    channels: {
      shaMismatch: 'The client and server sha256 do not match: the operation was rejected (neither side is trusted).',
      shaUnavailable: 'This browser does not support WebCrypto SHA-256, so the upload cannot be verified (there is no "verify nothing" fallback).',
      planPathUnavailable:
        'The upload receipt has no plan_path (stored_path): the daemon did not report where the plan was stored, so POST /api/plan/inspect and /api/prepare cannot be called; the page does not guess a path or invent a preview/draft.',
    }
  },
  overview: {
    title: 'Overview',
    subtitle:
      'Run state, input/output counters, current plan and link status. Data comes from the backend aggregate, refreshed every 5 seconds and paused when hidden.',
    error: {
      title: 'Cannot load the run state'
    },
    band: {
      runState: 'Run state',
      lastError: 'Last error',
      hostLink: 'Control link',
      lastUpdate: 'Updated {time}',
      neverUpdated: 'Never refreshed',
      noError: 'None'
    },
    hostLink: {
      connected: 'Connected',
      stale: 'Stale',
      disconnected: 'Disconnected',
      disconnectedStale: 'Disconnected (stale)'
    },
    notice: {
      stale:
        'The control link is stale (connected={connected}, freshness={age}); the values shown are from the last successful fetch.',
      hostLinkNotWired:
        'Link unavailable: the backend reported no link info; changing settings needs it back.',
      hostLinkNotWiredReason: 'Control link unavailable: {reason}',
      refreshFailed: 'Refresh failed: {message} (last successful update {time}). The last successful values are still shown.'
    },
    uptime: {
      withDays: '{d}d {h}h {m}m {s}s',
      withoutDays: '{h}h {m}m {s}s'
    },
    calibration: {
      none: 'No records yet'
    },
    device: {
      present: 'Present',
      absent: 'Absent'
    },
    plan: {
      source: {
        upload: 'Upload',
        calibration: 'Calibration'
      }
    },
    copy: {
      action: 'Copy',
      copied: 'Copied',
      failed: 'Copy failed (the browser denied clipboard access)'
    },
    notWiredList: {
      title: 'Not available yet (reported by the backend)',
      desc: 'The capabilities below are reported as unavailable; this page never shows fake data.'
    },
    card: {
      runtime: {
        title: 'Run state',
        desc: 'Audio engine state and uptime',
        field: {
          state: 'State',
          muted: 'Muted',
          safe: 'Safe',
          blocks: 'Blocks processed',
          uptime: 'Uptime'
        }
      },
      input: {
        title: 'Input counters',
        desc: 'AES67 receiver counters and underruns',
        field: {
          packets: 'Packets',
          underruns: 'Underruns',
          underrunRate: 'Underrun rate',
          jitterFill: 'Jitter buffer fill',
          ssrc: 'SSRC',
          queueFullDrops: 'Queue-full drops',
          recvErrors: 'Receive errors'
        }
      },
      output: {
        title: 'Output counters',
        desc: 'ALSA playback counters and xruns',
        field: {
          blocks: 'Blocks played',
          xruns: 'xruns',
          errors: 'Output errors',
          bytes: 'Bytes written'
        }
      },
      plan: {
        title: 'Current plan',
        desc: 'Applied plan file and version',
        field: {
          graphId: 'Plan ID',
          sha256: 'Checksum',
          version: 'Version',
          latencySamples: 'Latency (samples)',
          appliedAt: 'Applied at',
          source: 'Source'
        }
      },
      format: {
        title: 'Format & device',
        desc: 'Plan rate, device readback and the actual output format',
        field: {
          planRate: 'Plan rate',
          deviceRate: 'Device rate',
          rateAsserted: 'Rate asserted',
          blockFrames: 'Block frames',
          channels: 'Channels',
          encoding: 'Encoding',
          deviceId: 'Device id',
          deviceState: 'Device state',
          deviceCard: 'ALSA card',
          rateReadback: 'Rate readback'
        }
      },
      aoip: {
        title: 'AES67',
        desc: 'AoIP receive parameters and channel map',
        field: {
          group: 'Multicast group',
          port: 'Port',
          pt: 'Payload type',
          channels: 'Received channels',
          map: 'Channel map'
        }
      },
      calibration: {
        title: 'Last calibration',
        desc: 'Most recent calibration job and verdict',
        field: {
          lastJob: 'Last job',
          verdict: 'Verdict',
          activeJob: 'Active job'
        },
        stub: 'This card only shows the last calibration job the backend reported; when it is unavailable you see the reason, never fake data.'
      },
      control: {
        title: 'Control link',
        desc: 'Link between the background service and the audio engine',
        field: {
          connected: 'Connected',
          statusAgeMs: 'Status age',
          since: 'Connected since',
          socket: 'Link path'
        },
        notWiredHint: 'Link unavailable: the backend reported no link info; changing settings needs it back.'
      }
    }
  },
  calibration: {
    review: {
      applyState: 'Apply state',
      appliedVersion: 'Applied version',
      before: 'Before (current running plan)',
      after: 'After (job artifact)',
      beforeHint: 'Pre-apply snapshot: rollback returns to this version.',
      snapshot: 'Pre-apply snapshot',
      version: 'Version',
      graphId: 'graph_id',
      sha256: 'sha256',
      apply: 'Apply calibration plan',
      rollback: 'Roll back to the pre-apply version',
      noJob: 'No job available to apply.',
      exportConfig: 'Export config JSON',
      applyReceipt: 'Latest apply receipt',
      rollbackReceipt: 'Latest rollback receipt',
      appliedAt: 'Applied at',
      restoredVersion: 'Restored version',
      ack: 'Ack kind',
      ackActual: 'actual (really applied)',
      ackSynthetic: 'synthetic (simulated commit)',
      confirmApply: {
        title: 'Apply the calibration plan?',
        message: 'The job artifact will be prepare → commit-ed to the running plan; a snapshot of the current version {version} is recorded and can be rolled back.',
        ok: 'Apply'
      },
      confirmRollback: {
        title: 'Roll back to the pre-apply version?',
        message: 'The running plan will be restored to version {version} (graph_id {graphId}).',
        ok: 'Roll back'
      },
      appliedToast: 'Calibration plan applied',
      rolledBackToast: 'Rolled back to the pre-apply version',
      blocked: {
        noJob: 'No job to apply: run a calibration in the wizard first — step 5 needs the job detail to know whether a plan artifact exists.',
        notSucceeded: 'The job has not succeeded (current status {status}): only a succeeded job has an applicable plan.',
        noPlan: 'The job has no {artifact} artifact: the compile stage produced no verifiable plan, so re-run the job and apply again.',
        alreadyApplied: 'This plan is already applied (apply_state=applied): use "Roll back" to switch versions instead of applying twice.'
      }
    },
    wizard: {
      pageTitle: 'Calibration wizard',
      subtitle:
        'Dirac-style 8-step calibration wizard. Every gate is decided by the daemon (/api/calibration/wizard/state); step 5 can start a real rt-host measurement (audible), and solve/compile run as later stages of that job (apply stays an explicit two-phase user action); missing capabilities (multi-point/ART, ...) are shown grey with NOT_AVAILABLE. No fake progress or results.',
      stepNav: 'Wizard steps',
      stepShort: 'Step {step}',
      stepOf: 'Step {current} / {total}',
      backToList: 'Back to calibration',
      previous: 'Previous',
      next: 'Next',
      nextSkip: 'Next (step not wired)',
      finish: 'Finish',
      cancelWizard: 'Cancel wizard',
      confirmCancel: {
        title: 'Leave the wizard?',
        message: 'Wizard settings, measurement uploads and finished steps stay on the backend; you can come back later.',
        ok: 'Leave wizard'
      },
      unavailable: {
        title: 'Calibration backend not wired',
      },
      error: {
        title: 'Cannot read the wizard state'
      },
      actionError: 'Action failed: {message}',
      toast: {
        saved: 'Calibration settings saved',
        uploaded: 'Upload complete',
        jobCreated: 'Analysis job created',
        measurementStarted: 'Real measurement job created',
        jobCancelled: 'Job cancelled'
      },
      device: {
        desc: 'Data comes from /api/status (device / format / control link); the gate is decided by the daemon.',
        device: 'Device',
        deviceState: 'Device state',
        deviceCard: 'ALSA card',
        deviceRate: 'Device rate',
        rateAsserted: 'Rate asserted',
        hostLink: 'Control link',
        hostLinkAge: 'Status age',
        runState: 'Run state',
        channels: 'Output channels',
        encoding: 'Encoding',
        noStatus: 'No /api/status data yet (backend not wired or request failed); no values are shown for this step.',
        statusError: 'Cannot fetch /api/status: {message}'
      },
      channels: {
        desc: 'Read-only format/channel facts from /api/status and /api/channels; missing values show the reason instead of fake data.',
        notAvailable: '/api/channels is unavailable: this step is read-only; use the Plan & channels page for the two-phase hot reconfiguration.',
        noMapping: 'No channel mapping is shown or invented: only the daemon-reported mapping is displayed, with a reason when unknown.',
        readOnly: 'This step is read-only and produces no configuration.',
        planRate: 'Plan rate',
        deviceRate: 'Device rate',
        channels: 'Output channels',
        encoding: 'Encoding',
        aes67Channels: 'AES67 receive channels',
        aes67Map: 'AES67 channel map',
        aes67Group: 'AES67 multicast group',
        aes67Port: 'AES67 port',
        task: 'Missing capability'
      },
      mic: {
        desc: 'Upload the microphone calibration file, choose orientation and target curve, set single-point parameters; the daemon decides the gate after saving.',
        file: 'Microphone calibration file',
        fileHint: 'UMIK-1 calibration txt (≤ 1 MiB); the SHA-256 is computed by the server.',
        fileSelect: 'Choose calibration file',
        fileTooLarge: 'Calibration file exceeds the 1 MiB limit',
        savedSha: 'Saved SHA-256',
        filename: 'File name',
        device: 'Microphone capture device',
        deviceHint: 'ALSA device name (for example hw:CARD=U18dB,DEV=0); the UI never fabricates enumeration.',
        serial: 'Microphone serial',
        serialHint: 'Must match the SERNO line at the top of the calibration file; prefilled after upload, still editable.',
        parsed: 'Server parse',
        parsedValue: 'SERNO {serno} · {points} points',
        rtHost: 'rt-host UMIK status',
        rtHostAvailable: 'rt-host declared and can use the UMIK (real measurement ready)',
        orientation: 'Microphone orientation',
        orientation0: '0° (pointing at the source)',
        orientation90: '90° (pointing at the ceiling)',
        targetMode: 'Target curve',
        targetFlat: 'flat (flat response)',
        targetTilt10: 'tilt10 (−10 dB at 20 kHz)',
        centers: 'Center frequencies (Hz, comma separated)',
        centersHint: '1/3-oct center frequencies, up to 64; default 25 Hz–20 kHz (30 values).',
        tolerance: 'Tolerance (dB)',
        minBands: 'Min bands',
        save: 'Save settings',
        saving: 'Saving…',
        savedAt: 'Saved ({time})',
        notSaved: 'Not saved yet',
        validation: {
          deviceRequired: 'Enter the microphone capture device (ALSA name)',
          serialRequired: 'Enter the microphone serial number',
          micRequired: 'Upload the microphone calibration file first',
          orientationRequired: 'Choose the microphone orientation',
          targetRequired: 'Choose the target curve',
          centersRange: 'Center frequencies must be numbers in 1–24000 Hz (comma/space separated)',
          centersTooMany: 'At most 64 center frequencies',
          toleranceRange: 'Tolerance must be between 0.1 and 24 dB',
          minBandsRange: 'Min bands must be an integer between 1 and 64'
        }
      },
      positions: {
        desc: 'khaen P1 supports a single position (listening seat) only; multi-point and ART are out of scope.',
        single: 'Single point (listening seat)',
        singleDesc: 'Fixed primary listening position; the only supported scheme in this version.',
        selected: 'Confirmed',
        notSelected: 'Not confirmed yet (save step 3 settings first)',
        multi: 'Multi-point',
        multiReason: 'khaen does not target multi-point: a multi-point backend is required.',
        art: 'ART (active room treatment)',
        artReason: 'ART needs multi-point measurements and support groups; khaen has no such backend.'
      },
      measure: {
        desc: 'Step 5 has two mutually exclusive paths: real rt-host measurement (primary, audible, requires an explicit audible authorization) and offline WAV upload (offline/CI).',
        baseline: 'baseline (before calibration)',
        applied: 'applied (after calibration)',
        hint: '48 kHz / 16–24 bit / mono or stereo; ≤ 64 MiB.',
        select: 'Choose WAV',
        format: 'Format',
        duration: 'Duration',
        formatValue: '{rate} / {bits} bit / {channels} ch',
        savedBaseline: 'Saved baseline',
        savedApplied: 'Saved applied',
        availability: {
          micProfile: 'MicProfile (saved in step 3)',
          profileValue: '{device} · SERNO {serial}',
          profileMissing: 'No MicProfile saved yet (the daemon rejects real measurement with 409 mic_profile_missing)',
          profileReason: 'Why the daemon has no profile',
          rtHost: 'rt-host UMIK status',
          available: 'rt-host available (real measurement ready)',
          unavailable: 'rt-host unavailable',
          notLoaded: 'rt-host status not fetched yet (press refresh to retry)',
          unavailableTitle: 'Real rt-host measurement unavailable',
          statusErrorTitle: 'Cannot fetch the rt-host status',
          refresh: 'Refresh status'
        },
        realtime: {
          title: 'Real rt-host measurement (single_point_rt_host)',
          desc: 'The rt-host plays a sweep on the real device and the UMIK captures it; progress and artifacts come from the real daemon job (no fake progress).',
          audibleHint: 'Audible: the audible authorization (P08) must be confirmed before starting.',
          audibleConfirmTitle: 'Start the real measurement?',
          audibleConfirmMessage: 'A real measurement makes the rt-host play an audible sweep through the device and captures it with the UMIK. Continue only inside the allowed sound window and after confirming the room is safe.',
          audibleConfirmOk: 'Confirm audible and start',
          start: 'Start real measurement',
          starting: 'Creating job…',
          creating: 'Create request sent; fetching the real job state…',
          advanced: 'Advanced settings (omitted by default; the rt-host configuration decides)',
          channels: 'Measurement channels (comma separated)',
          channelsPlaceholder: 'empty = rt-host KHAEN_CAL_CHANNELS',
          channelsHint: 'Non-empty, ≤22 entries, non-negative integers, no duplicates; empty lets the rt-host configuration decide.',
          channelsInvalid: 'Invalid measurement channels: non-empty, ≤22 entries, non-negative integers, no duplicates (or leave empty).',
          levelDbfs: 'Sweep level (dBFS)',
          levelHint: 'Empty = the rt-host level; an explicit value must be within -60 … -1 dBFS.',
          levelInvalid: 'Invalid sweep level: must be within -60 … -1 dBFS (or leave empty).',
          omittedHint: 'Empty fields are omitted so the rt-host configuration decides; the page never invents daemon defaults.',
          jobId: 'job id',
          kind: 'job kind',
          progress: 'Real progress',
          currentStep: 'Current step',
          engine: 'Engine',
          cancel: 'Cancel measurement',
          cancelConfirmTitle: 'Cancel the real measurement?',
          cancelConfirmMessage: 'This cancels the running measurement job {id}; the daemon stops cooperatively and calls cal_leave, finished steps are kept.',
          jobFailedTitle: 'Real measurement failed',
          jobCancelledTitle: 'Real measurement cancelled',
          jobCancelledDesc: 'The calibration mode was restored; you can start the measurement again.',
          succeededTitle: 'Real measurement finished',
          failedTitle: 'Real measurement request failed',
          errorCode: 'Stable error code',
          artifacts: 'Artifacts (downloadable)',
          noArtifacts: 'This job has no artifacts (failed/cancelled or the backend produced none).',
          download: 'Download',
          c3b2Note: 'The real measurement job now includes solve_g and compile: design/plan are marked PREDICTED_ONLY (not a measured PASS; no remeasure/holdout was run); applying requires an explicit two-phase prepare→commit and never happens automatically.',
          noPassNote: 'A null job verdict is truthful (quality.json records available:false with the reason), not a failure.',
          solveUnavailable:
            'The rt-host measurement job now runs validate → sweep_capture → quality_check → solve_g → compile → bundle; design/plan artifacts are marked PREDICTED_ONLY. analysis/design/apply gates follow the backend job/artifacts, and apply stays an explicit two-phase user action.'
        },
        offline: {
          title: 'Offline WAV (offline / CI closed loop)',
          badge: 'offline / CI',
          desc: 'This is the single_point_offline path: upload the baseline/applied WAVs and create an offline closed-loop job in step 6; it never drives the real rt-host measurement, and neither path replaces the other.'
        },
        errors: {
          micProfileMissing: 'Save the MicProfile in step 3 first (device / serial / calibration file).',
          busy: 'A calibration job is already running: wait for it to finish or cancel it.',
          notWired: 'The daemon explicitly reports the calibration backend as not wired: no fake progress or results.'
        },
        parseError: 'The file is not a usable WAV: {message}',
        formatError: 'Format does not meet the calibration requirements: {message}',
        pairError: 'The two recordings are structurally inconsistent: {message}',
        wavErrors: {
          file_too_large: 'File exceeds the 64 MiB limit',
          file_too_small: 'File is too small to be a valid WAV',
          not_riff: 'Not a RIFF container (missing RIFF header)',
          not_wave: 'Not WAVE format',
          missing_fmt: 'Missing fmt chunk',
          missing_data: 'Missing data chunk',
          unsupported_codec: 'Unsupported codec (PCM only)',
          bad_sample_rate: 'Sample rate must be 48 kHz',
          bad_bits: 'Bit depth must be 16 or 24 bit',
          bad_channels: 'Channel count must be 1 or 2',
          bad_block_align: 'blockAlign does not match channels/bit depth',
          bad_data_length: 'data chunk length is invalid or truncated',
          format_mismatch: 'The two recordings differ in sample rate/channels/bit depth',
          length_mismatch: 'The two recordings differ in length (within ±1 frame only)'
        }
      },
      analysis: {
        desc: 'Create a single-point offline job; progress and results come from the real daemon job state (no fake progress bars).',
        planSha: 'Current plan sha256 (from /api/status)',
        planMissing: 'No plan is applied (status.plan.sha256 is null)',
        uploadsMissing: 'Upload the baseline / applied WAVs in step 5 first',
        settingsMissing: 'Save the calibration settings in step 3 first',
        start: 'Start analysis',
        starting: 'Creating job…',
        retry: 'Retry with the same inputs',
        cancel: 'Cancel job',
        jobId: 'job id',
        noJob: 'No analysis job created yet.',
        failedTitle: 'Analysis failed',
        cancelledTitle: 'Analysis cancelled',
        cancelledDesc: 'You can retry or go back one step.',
        errorCode: 'Stable error code',
        cancelConfirm: {
          title: 'Cancel the analysis job?',
          message: 'This cancels the running job {id}; finished steps are kept.',
        }
      },
      design: {
        desc: 'Shows the produced plan summary, design residual (FULL / PARTIAL / NONE) and admission result.',
        noResult: 'The job has not succeeded yet, so there is no design artifact.',
        nextBlocked: 'No applicable artifact: the next step is blocked by the gate.'
      },
      review: {
        desc: 'Before applying, the before/after summary and snapshot are shown; apply and rollback both require confirmation and receipts come from the real daemon commit result.'
      }
    },
    pageTitle: 'Calibration',
    subtitle: 'Answers only «is the room calibrated»',
    subtitleHint:
      'Calibration jobs and the 8-step wizard. Data comes from the daemon calibration REST (/api/calibration/*); when the backend is not wired the feature is silently disabled instead of showing fake data.',
    verdict: {
      none: '—'
    },
    engine: {
      label: 'engine: {engine}',
      unreportedReason:
        'Engine source not reported: the daemon only backfills engine from measurement.json once the job reaches a successful terminal state, so it is null while running or after an early failure; this does not mean the calibration engine is not wired.'
    },
    jobStatus: {
      queued: 'Queued',
      running: 'Running',
      succeeded: 'Succeeded',
      failed: 'Failed',
      cancelled: 'Cancelled'
    },
    jobKind: {
      single_point_offline: 'Offline closed loop (single_point_offline)',
      single_point_rt_host: 'Real rt-host measurement (single_point_rt_host)'
    },
    jobStepStatus: {
      pending: 'Pending',
      running: 'Running',
      succeeded: 'Done',
      failed: 'Failed',
      cancelled: 'Cancelled',
      skipped: 'Skipped'
    },
    applyState: {
      not_applied: 'Not applied',
      applied: 'Applied',
      rolled_back: 'Rolled back'
    },
    list: {
      title: 'Calibration jobs',
      newWizard: 'New calibration wizard',
      engine: 'Engine authenticity',
      engineUnknown: 'not reported',
      summary: {
        lastJob: 'Latest job',
        wizard: 'Wizard state',
        uploads: 'Measurement uploads',
        none: 'No calibration job yet',
        backendNotWired: 'Calibration backend not wired',
        wizardStep: 'Current step {step} / 8',
        gatesPassed: 'Gates passed: {passed} / {total}',
        openWizard: 'Open wizard',
        baseline: 'baseline',
        applied: 'applied'
      },
      emptyTitle: 'No calibration job yet',
      emptyDesc: 'No calibration analysis has run yet. Start from the 8-step wizard (P1 supports offline WAV closed loop only).',
      emptyUnavailableTitle: 'Calibration backend not wired, no job data',
      table: {
        id: 'job id',
        kind: 'Kind',
        status: 'Status',
        verdict: 'Verdict',
        created: 'Created',
        duration: 'Duration',
        actions: 'Actions'
      },
      action: {
        detail: 'Details',
        cancel: 'Cancel'
      },
      cancelConfirm: {
        title: 'Cancel the calibration job?',
        message: 'This cancels the running job {id}; finished steps are kept and the analysis can be restarted.',
        ok: 'Cancel job',
        done: 'Job cancelled'
      },
      pageInfo: 'Page {page} / {pages} · {total} total',
      pager: {
        prev: 'Previous',
        next: 'Next'
      }
    },
    job: {
      pageTitle: 'Calibration job detail',
      back: 'Back to calibration',
      created: 'Created',
      started: 'Started',
      finished: 'Finished',
      duration: 'Duration',
      status: 'Status',
      engine: 'Engine',
      applyState: 'Apply state',
      steps: 'State timeline',
      artifacts: 'Artifacts',
      noArtifacts: 'This job has no artifacts (failed/cancelled or not produced yet).',
      inputs: 'Inputs',
      inputsPlanSha: 'plan sha256',
      inputsBaseline: 'baseline upload',
      inputsApplied: 'applied upload',
      inputsCenters: 'Center frequencies (Hz)',
      inputsTolerance: 'Tolerance (dB)',
      inputsMinBands: 'Min bands',
      error: 'Failure reason',
      resultTitle: 'Analysis result',
      applyTitle: 'Apply / rollback',
      loadError: 'Cannot load the job detail',
      notFound: 'Job not found or deleted; go back to the list and retry.'
    },
    step: {
      names: {
        device_check: 'Device check',
        layout_channels: 'Layout & channels',
        mic_settings: 'Microphone & settings',
        positions: 'Measurement positions',
        measurement: 'Measurement',
        analysis: 'Analysis',
        design: 'Design',
        review_apply: 'Review / apply / rollback'
      },
      jobNames: {
        compile: 'Compile plan',
        levels: 'Levels / prediction',
        closed_loop: 'Closed-loop analysis',
        validate: 'Preflight validation',
        sweep_capture: 'Sweep capture',
        quality_check: 'Quality check',
        solve_g: 'Solve design (PREDICTED_ONLY)',
        bundle: 'Bundle artifacts'
      }
    },
    gate: {
      title: 'Gate',
      passed: 'Gate passed',
      blocked: 'Gate not passed',
      not_available: 'Capability not available',
      missing: 'Gate data missing',
      lockedStep: 'Locked step',
      task: 'Follow-up task: {task}',
      canContinue: 'You can continue to the next step.',
      mustFix: 'Complete this step to continue; see the reason above.',
      canSkip: 'This capability is not wired: the step produces no data and can be skipped (grey step).',
      reason: 'Reason: {reason}',
      failClosed: 'The daemon did not report a gate for this step; treated as blocked (fail closed).'
    },
    result: {
      syntheticHint: 'This job engine is {engine}: the values below are marked as demo data, not khaen measurements.',
      jobVerdictMismatch: 'job summary verdict={job}, result.verdict={result} (result wins)',
      maxDelta: 'Max delta',
      comparedBands: 'Compared bands',
      missingBands: 'Missing bands',
      violations: 'Violations',
      bands: 'Band details',
      noBands: 'No band data',
      bandHz: 'Frequency (Hz)',
      predicted: 'Predicted (dB)',
      observed: 'Observed (dB)',
      delta: 'Delta (dB)',
      missing: 'Missing',
      empty: 'The job has no result yet (result: null).'
    },
    design: {
      title: 'Design summary',
      residual: 'Design residual',
      admission: 'Admission',
      admitted: 'Admission accepted',
      rejected: 'Admission rejected',
      planSha: 'Artifact plan sha256',
      graphId: 'Artifact graph_id'
    },
    upload: {
      replace: 'Choose another file',
      uploading: 'Uploading…',
      sha256: 'SHA-256',
      bytes: 'Bytes'
    }
  },
  system: {
    pageTitle: 'System',
    logsPageTitle: 'Logs',
    subtitle:
      'Versions and build, host, services, devices, link, logs, diagnostics and maintenance. Data comes from the backend; missing fields are shown as unavailable, never faked.',
    logsSubtitle:
      'The most recent logs of the background service (read-only). When logs are unavailable the page says so.',
    actions: {
      refresh: 'Refresh',
      downloadDiagnostics: 'Download diagnostics',
      downloading: 'Generating diagnostics…',
      openLogs: 'Open full logs',
      backToSystem: 'Back to system',
      retry: 'Retry'
    },
    notices: {
      refreshFailed: 'Refresh failed: {message} (the last successful values are still shown, updated {time})',
      lastUpdate: 'Updated {time}',
      neverUpdated: 'Never refreshed',
      degraded: 'The backend reported {count} fields as unavailable (null + reason): they are shown as "not wired", never faked.',
      partialUnavailable: '{count} capabilities are not wired (see the reasons on each field)'
    },
    error: {
      title: 'Cannot load the system information'
    },
    version: {
      title: 'Versions & build',
      desc: 'Separates the program version, the deployed release version and the build number; any mismatch is flagged at the top of the page.',
      consistent: 'Crate and release match',
      unknown: 'Version consistency cannot be determined (crate or release version missing)',
      mismatchBadge: 'Version mismatch',
      mismatchTitle: 'Version mismatch: crate {crate} ≠ release {release}',
      mismatchDesc:
        'The crate version is the Cargo version compiled into the binary; the release version is what was actually published and deployed. /healthz and the system info must report both honestly. Check that the release workflow injects KHAEN_BUILD_VERSION / KHAEN_BUILD_COMMIT.',
      localBuild: 'Local build (release version unknown)',
      field: {
        crateVersion: 'Crate version',
        releaseVersion: 'Release version',
        commit: 'Build',
        buildProfile: 'Build profile',
        rustc: 'rustc',
        target: 'Target',
        webuiBuild: 'Web UI build'
      }
    },
    host: {
      title: 'Host',
      desc: 'hostname / kernel / OS / uptime / bind address (read-only collection).',
      field: {
        hostname: 'Hostname',
        kernel: 'Kernel',
        os: 'Operating system',
        uptime: 'Uptime',
        bind: 'Bind address'
      }
    },
    services: {
      title: 'Services',
      desc: 'systemd service state (daemon / rt-host): active / enabled / PID; failed commands are shown as not wired.',
      daemon: 'daemon',
      rtHost: 'rt-host',
      field: {
        active: 'active',
        enabled: 'enabled',
        pid: 'PID'
      }
    },
    devices: {
      title: 'Devices',
      desc: 'Sound cards from /proc/asound; MOTU devices are flagged.',
      motu: 'MOTU',
      empty: 'The backend reported no sound cards (unreadable or not wired).',
      field: {
        cardId: 'Card id',
        driver: 'Driver',
        model: 'Model',
        channels: 'Channels',
        rates: 'Supported rates'
      },
      noRates: 'Not reported'
    },
    hostLink: {
      title: 'Control link',
      desc: 'Link between the background service and the audio engine (same source as the overview page).',
      field: {
        connected: 'Connected',
        statusAgeMs: 'Status freshness',
        since: 'Connected since',
        socket: 'Socket path'
      }
    },
    restart: {
      title: 'Maintenance: restart the audio engine',
      desc: 'Shown only when the backend service enables restarting (KHAEN_ALLOW_RESTART=1); the UI owns the typed second confirmation.',
      disabledTitle: 'Restart not allowed by the backend',
      disabledReason: 'Restart is off in this deployment: {reason}',
      button: 'Restart the audio engine',
      running: 'Requesting restart…',
      confirmTitle: 'Restart the audio engine?',
      confirmDesc:
        'The backend service will restart the realtime audio engine (systemctl restart). Playback is interrupted (about 1-3 seconds) and the status file / session are re-established. Type the confirmation word below to submit.',
      confirmWordLabel: 'Confirmation word',
      confirmWord: 'restart',
      confirmWordPlaceholder: 'Type "{word}" to confirm',
      confirm: 'Confirm restart',
      cancel: 'Cancel',
      confirmMismatch: 'The confirmation word is incorrect; nothing was submitted',
      success: 'Restart of the audio engine requested',
      lastRestartedAt: 'Last restart request',
      daemonTitle: 'Backend service self-restart',
      daemonReason: 'Backend service self-restart is not provided (the backend does not implement it and returns 501); use systemd/systemctl on the host instead.'
    },
    password: {
      title: 'Change password',
      desc: 'The current password is required. On success every session is invalidated and you must sign in with the new password.',
      field: {
        old: 'Current password',
        new: 'New password',
        confirm: 'Repeat new password'
      },
      submit: 'Change password',
      busy: 'Changing…',
      success: 'Password changed: your sign-in was refreshed, so signing in again keeps your work.',
      writeCheckOk: 'Saving works after the change (the backend correctly rejected the empty probe request).',
      writeCheckFailed: 'The password changed, but the write self-check still fails: {reason}. Refresh the page and sign in with the new password before retrying.',
      validation: {
        required: 'Enter the current password',
        tooShort: 'The new password must be at least {min} characters',
        mismatch: 'The two new passwords do not match'
      }
    },
    logs: {
      title: 'Logs',
      desc: 'journalctl -u <unit> -n <N> --no-pager (the last N lines, read-only; N is at most 500).',
      unit: 'Unit',
      lines: 'Lines',
      autoRefresh: 'Auto refresh',
      copy: 'Copy logs',
      copied: 'Logs copied',
      copyFailed: 'Copy failed (the browser did not allow clipboard access)',
      copyEmpty: 'There are no log lines to copy',
      empty: 'The logs are empty (the backend returned no lines).',
      unavailableTitle: 'Logs unavailable',
      unavailableReason: 'The background service cannot read the logs: {reason}',
      source: 'Source: {source}',
      requested: 'Requested {lines} lines',
      truncated: 'Truncated',
      lastUpdate: 'Updated {time}',
      loading: 'Reading logs…',
      errorTitle: 'Cannot load the logs'
    },
    diagnostics: {
      success: 'Diagnostics package downloaded: {filename}',
      failed: 'Diagnostics download failed',
      notWired: 'Diagnostics unavailable: {reason}'
    }
  },
  control: {
    error: {
      title: 'Action failed'
    },
    actions: {
      prepare: 'Prepare',
      commit: 'Submit and apply',
      committing: 'Committing…',
      abort: 'Discard draft',
      aborting: 'Discarding…',
      retry: 'Retry'
    },
    toast: {
      committed: 'Submitted and applied',
      aborted: 'Draft discarded'
    },
    surface: {
      volume: 'Volume (per-lane gains)',
      mode: 'Run mode',
      format: 'Audio format',
      plan: 'Plan',
      rollback: 'Rollback'
    },
    receipt: {
      title: 'Two-phase receipt',
      desc: 'Preparing only makes a draft, submitting applies it at a block boundary, discarding voids it. Receipts come from the backend, not from the page.',
      draftTitle: 'Draft (prepared)',
      empty: 'No draft has been prepared yet.',
      commitTitle: 'Commit receipt',
      commitEmpty: 'No commit receipt yet.',
      surface: 'Surface',
      engineToken: 'engine_token',
      plannedVersion: 'Planned version',
      changed: 'Changed',
      graphId: 'Plan ID',
      mode: 'Target mode',
      format: 'Target format',
      deviceRestart: 'Device restart required',
      rolledBackTo: 'Rollback target version',
      note: 'Backend note',
      version: 'Applied version',
      appliedBlock: 'Applied block',
      allAck: 'All acknowledged (all_ack)',
      graphDropped: 'Previous graph dropped',
      historyCleared: 'History cleared',
      at: 'Receipt time',
      commitHint: 'Submitting applies everything at the next block boundary; on failure the draft is kept so you can retry or discard it.'
    },
    format: {
      summary: '{rate} Hz / {block} frames / {channels} ch'
    },
    deviceRestart: {
      title: 'Restart the audio engine to make this effective on the real device',
      desc: 'The engine was rebuilt for the new format; a real device only changes its sample rate after its audio stream reopens (restart the audio engine). The page never treats engine switched as device applied.',
      goto: 'Restart the audio engine on the system page'
    },
    history: {
      title: 'Recent operations',
      empty: 'No operations recorded yet.',
      ok: 'OK',
      failed: 'Failed',
      action: {
        mute: 'Mute',
        prepare: 'Prepare',
        commit: 'Commit',
        abort: 'Discard',
        retry: 'Device retry'
      }
    }
  },
  volume: {
    pageTitle: 'Volume & mute',
    subtitle:
      'Mute (POST /api/mute, applied immediately and read back) and per-lane protection gains (POST /api/surface volume → POST /api/commit, two-phase). The control protocol has no master volume and no readback of current per-lane gains, so the page shows "Not wired" instead of inventing numbers.',
    actions: {
      refresh: 'Refresh'
    },
    error: {
      title: 'Cannot load the run state'
    },
    band: {
      mute: 'Mute',
      mutedOn: 'Muted',
      mutedOff: 'Not muted',
      runState: 'Run state',
      planVersion: 'Plan version',
      lastUpdate: 'Updated {time}',
      neverUpdated: 'Not refreshed yet'
    },
    notice: {
      safeReadOnly: 'Safe mode: volume/mode writes are disabled (the mute switch stays available as the recovery path).',
      safeReadOnlyReason:
        'Safe mode: volume/mode writes are disabled (the mute switch stays available as the recovery path). Reason: {reason}',
      faultedReadOnly: 'Faulted: volume/mode writes are disabled (the mute switch stays available as the recovery path).',
      faultedReadOnlyReason:
        'Faulted: volume/mode writes are disabled (the mute switch stays available as the recovery path). Reason: {reason}',
      stale: 'The control link status is stale: the page shows the last successful data.',
      refreshFailed: 'Refresh failed: {message} (last successful update {time}). The last successful data is still shown.',
      muteUnknown: 'Cannot read the current mute state (/api/status state.muted is null): no guessed value is shown.'
    },
    mute: {
      title: 'Mute',
      desc: 'POST /api/mute applies immediately (safety action); after success the page refreshes /api/status for readback instead of guessing locally.',
      on: 'Muted',
      off: 'Not muted',
      switch: 'Mute switch',
      field: {
        readback: 'Readback (/api/status state.muted)',
        runState: 'Run state',
        appliedBlock: 'Receipt applied block'
      },
      noReceipt: 'No mute receipt yet',
      successMuted: 'Muted (readback in /api/status)',
      successUnmuted: 'Unmuted (readback in /api/status)',
      recoveryNote:
        'Recovering from a latched device safety state means explicitly unmuting: that is why the mute switch stays available in safe/faulted states while other writes are disabled.'
    },
    master: {
      title: 'Master volume (NOT_AVAILABLE)',
      desc: 'The control protocol has no master volume op',
      reason:
        'The control plane has no master volume: /api/surface volume only accepts per-lane protection gains （lane, gain_db）; there is no single-master field, storage or readback. Pretending "write every lane" were a master would overwrite per-lane trims, so the page offers per-lane gain drafts instead.',
      field: {
        source: 'Data source',
        task: 'Task',
        readback: 'Current master volume readback'
      },
      sourceValue: 'daemon control plane (proxying rt-host)',
      taskValue: 'R',
      replacedBy: 'Alternative: use the per-lane gain editor on the right; the current gains cannot be read back (no read endpoint).'
    },
    gains: {
      title: 'Per-lane gain draft',
      desc: 'POST /api/surface （surface: "volume", data: gains_db） → POST /api/commit, two-phase. Current protection gains come from /api/status.readback (base_plan); the draft still starts from a neutral 0 dB and you select the lanes to submit.',
      readbackAvailable: 'Current per-lane protection gains: read from base_plan (source={source})',
      readbackMissing:
        'Current per-lane protection gains: not wired (the control protocol has no per-lane gain read op; no invented 0 dB)',
      current: 'Current value',
      noLanes: 'Cannot build per-lane sliders: /api/status did not report format.channels (reason: {reason}).',
      noLanesReasonUnknown: 'the daemon gave no reason',
      toolbar: {
        uniform: 'Uniform value',
        applyUniform: 'Apply to draft',
        includeAll: 'Select all',
        clear: 'Reset to 0 dB'
      },
      count: '{count} lanes (readback.protection.lanes when available, otherwise format.channels)',
      include: 'Include in this commit',
      lane: 'lane {lane} gain',
      patchSummary: '{count} lane gains will be submitted (unselected lanes keep their current values)',
      validation: {
        empty: 'Adjust and select at least one lane first',
        lane: 'Lane index is out of range or duplicated',
        gain: 'Gain must be a finite number between -150 and +50 dB'
      },
      lockedHint: 'Volume writes are disabled in safe/faulted states',
      emptyPatchHint: 'Move a slider or set a uniform value, then select the lanes to submit',
      draftReady: 'Draft prepared (planned version {version}): commit or discard it in the two-phase receipt below',
      prepared: 'Volume draft prepared'
    }
  },
  formatPage: {
    pageTitle: 'Audio format',
    subtitle: 'Answers only «are sample rate and block size right»',
    subtitleHint:
      'The current format is reported by the background service; change it by preparing a draft and hitting Apply. Applying rebuilds the engine and drops the running plan, and a real device only runs at the new rate after the audio engine restarts.',
    actions: {
      refresh: 'Refresh'
    },
    error: {
      title: 'Cannot load the run state'
    },
    band: {
      runState: 'Run state',
      deviceRate: 'Device rate',
      rateAsserted: 'Rate asserted',
      planVersion: 'Plan version',
      lastUpdate: 'Updated {time}',
      neverUpdated: 'Not refreshed yet'
    },
    notice: {
      safeReadOnly: 'Safe mode: format writes are disabled (no further configuration changes while safe).',
      safeReadOnlyReason: 'Safe mode: format writes are disabled. Reason: {reason}',
      faultedReadOnly: 'Faulted: format writes are disabled; recover the device first.',
      faultedReadOnlyReason: 'Faulted: format writes are disabled; recover the device first. Reason: {reason}',
      rateNotAsserted: 'The device rate is not asserted yet (rate_asserted=false): the device may not run at the plan rate.',
      rateMismatch: 'The plan rate and the device rate differ: the device is not running at the plan rate (read back after restarting the audio engine).',
      stale: 'The control link status is stale: the page shows the last successful data.',
      refreshFailed: 'Refresh failed: {message} (last successful update {time}). The last successful data is still shown.'
    },
    current: {
      titleV2: 'Current actual',
      asserted: 'asserted',
      notAsserted: 'not asserted',
      title: 'Current format',
      desc: 'Plan rate, device rate, block size and channel count are reported by the background service, as are the AES67 group, port, payload type and map. There is no source for the encoding.',
      sourceHint: 'Rate and block size come from the backend status; AES67 comes from the channel info (not the always-empty format field).',
      aes67Loading: 'Loading channel info; the AES67 value is not here yet.',
      encodingReason: 'No encoding reported (reserved field with no data source yet)',
      rateNotAsserted: 'The device rate is not asserted yet (rate_asserted=false)',
      retryReadback: 'Retry readback',
      retryOk: 'Asked the device supervisor to retry and read back',
      retryStillUnasserted: 'The device rate is still not asserted (rate_asserted remains false)',
      field: {
        planRate: 'Plan rate',
        deviceRate: 'Device rate',
        rateAsserted: 'Rate asserted',
        blockFrames: 'Block length',
        channels: 'Channels',
        encoding: 'Encoding',
        aes67Channels: 'AES67 input channels',
        aes67Map: 'AES67 channel map',
        aes67Group: 'AES67 multicast group',
        aes67Pt: 'Payload type',
        aes67Port: 'AES67 port'
      }
    },
    apply: {
      commitFailed: 'Submit failed: the background service returned no receipt; the page draft is kept.',
      applyAction: 'Apply (immediate)',
      prepareFailed: 'Prepare failed: the background service returned no draft.',
      applied: 'applied (took effect immediately)',
      applyFailed: 'apply failed: {reason}',
      readbackMismatch: 'Read-back differs: expected {rate} Hz / {block} frames, got {gotRate} Hz / {gotBlock} frames.',
      titleV2: 'Apply',
      src: 'only 48k / 96k and 64 / 128',
      editable: 'editable',
      prepareAction: 'Prepare format',
      revert: 'Revert to actual',
      twoPhaseNote: 'Apply takes effect in one tap (prepare then submit happen internally), so there is no separate prepare step.',
      title: 'Apply format',
      desc: 'Prepare then apply; whatever fields the backend returns are shown as-is.',
      field: {
        sampleRate: 'Sample rate',
        block: 'Block length',
        controlFormat: 'Receipt format'
      },
      frames: 'frames',
      note: 'Supported sample rates 48k/96k and block lengths 64/128 (backend capability sets); whether the device really supports them is validated by the backend, and a rejection is shown as a stable error code.',
      prepared: 'Format draft prepared',
      selectHint: 'Choose a sample rate or block length (at least one)',
      lockedHint: 'Writes are disabled in safe/faulted states',
      restartTitle: 'Restart the audio engine to make this effective on the real device',
      restartDesc:
        'The engine was rebuilt for the new format and the running plan was dropped; a real device only changes its rate after its audio stream reopens (restart the audio engine), and until then the receipt is not treated as device-effective.',
      noControlReceipt: 'No format change submitted yet'
    }
  },
  channels: {
    pageTitle: 'Plan & channels',
    actions: {
      refresh: 'Refresh'
    },
    updated: {
      last: 'Updated {time}',
      never: 'Not refreshed yet'
    },
    band: {
      runState: 'Run state',
      planVersion: 'Plan version',
      outputChannels: 'Output ch',
      inputChannels: 'Input ch'
    },
    notice: {
      refreshFailed: 'Refresh failed: {message} (the last successful channel data is shown)',
      statusRefreshFailed: '/api/status refresh failed: {message} (last successful update {time})',
      historyUnavailable: 'Plan history unavailable: {message}',
      inspectUnavailable: 'Plan preview (/api/plan/inspect) unavailable: only the upload summary is shown; sections/latency are not invented'
    },
    plan: {
      title: 'Current plan',
      desc: 'Plan metadata from /api/status plus the current version from /api/plan/history; missing fields show "not wired" plus the reason.',
      field: {
        graphId: 'graph_id',
        sha256: 'sha256',
        version: 'Version',
        latency: 'Latency (samples)',
        appliedAt: 'Applied at',
        source: 'Source'
      },
      noPlan: 'No plan has been applied yet',
      shaUnavailable: '/api/status has no sha256 (no data source)',
      prepared: 'Plan draft prepared',
      committed: 'Plan committed (receipt in the two-phase card below)'
    },
    output: {
      title: 'Output channels & MOTU physical mapping',
      desc: 'From /api/channels (actual rt-host configuration + the running plan routing section); only known positions are labelled L/R/SL/SR/TF/TFR/LFE, unknown positions show the output number.',
      field: {
        channels: 'Output channels',
        contentChannels: 'Input width (plan content)',
        dacMap: 'DAC map (0-based)',
        knownLabels: 'Known position labels'
      },
      table: {
        lane: 'lane',
        physical: 'MOTU output',
        label: 'Label'
      },
      unknownLabel: 'OUT {channel}',
      empty: 'The daemon reports no output channels/mapping (either /api/channels is not wired or the rt-host status is unavailable).',
      mappingUnknown:
        'The routing section of the running plan is unknown (mapping=null): the daemon cannot associate the applied plan routing, so the page draws no lane → DAC mapping and assumes no passthrough.'
    },
    input: {
      title: 'Input (AES67 / ALSA capture)',
      desc: 'From /api/channels.input: mode says whether the runtime input is AES67 receive or local ALSA capture; in AES67 mode sdp_sha256 identifies the input descriptor version, in capture mode the page shows captured blocks/frames/underruns/xruns.',
      field: {
        channels: 'Input channels',
        map: 'Channel map',
        source: 'Input source',
        sdpSha: 'SDP sha256',
        streams: 'AES67 streams',
        mode: 'Input mode',
        capture: 'ALSA capture',
        captureError: 'Capture last error'
      },
      mode: {
        aes67: 'AES67 receive',
        capture: 'ALSA capture (local PCM)'
      },
      captureValue: '{blocks} blocks / {frames} frames / {underruns} underruns / {xruns} xruns',
      source: {
        sdp: 'SDP descriptor (sdp)',
        settings: 'settings file',
        manual: 'Manual configuration (manual)'
      },
      streamsValue: '{count} stream(s)',
      streamLabel: 'AES67 stream {index}',
      streamSummary: '{group}:{port} · {channels}ch · {packets} packets / {underruns} underruns',
      streamSummaryNoStats: '{group}:{port} · {channels}ch · counters not reported'
    },
    inspect: {
      title: 'Plan preview (/api/plan/inspect)',
      unavailable: 'Plan preview unavailable: only the upload summary (sha/graph_id/segments/latency) is shown; sections are not invented.',
      accepted: 'Accepted',
      rejected: 'Rejected by admission',
      field: {
        sampleRate: 'Sample rate (Hz)',
        blockSize: 'Block size (frames)',
        inChannels: 'Input channels',
        lanes: 'Lanes',
        dacChannels: 'DAC channels',
        latency: 'Compiled latency (samples)',
        compiled: 'Graph compiled',
        admission: 'Admission'
      }
    },
    upload: {
      title: 'Plan upload (plan ABI v3)',
      desc: 'Raw plan bytes (≤ 4 MiB) → browser computes sha256 → the server validates and returns graph_id/section names/segment count/latency/stored_path → inspect → prepare → commit. Upload never applies anything automatically.',
      select: 'Choose plan file',
      noFile: 'No file selected yet',
      tooLarge: 'The file exceeds the upload limit {limit}',
      clientSha: 'Client sha256',
      upload: 'Upload & verify',
      uploaded: 'Plan uploaded and sha256 verified',
      prepare: 'Prepare to apply',
      ackTitle: 'Upload receipt (server)',
      versionUnavailable: 'The real daemon upload receipt has no target version (versions are produced by the commit receipt / history).',
      segmentsUnavailable: 'This backend reports only the segment count (a numeric segments field), not the section names: no fake section list is derived from the number.',
      field: {
        sha256: 'sha256 (server)',
        graphId: 'graph_id',
        version: 'Target version',
        segments: 'Sections',
        segmentCount: 'Segment count',
        latency: 'Latency (samples)'
      }
    },
    history: {
      title: 'History & rollback',
      desc: 'Applied versions from /api/plan/history; a rollback creates a new version (history is not rewritten) and must be committed to take effect.',
      current: 'current',
      rollback: 'Roll back to this version',
      empty: 'No applied version in history yet.',
      noSource: 'The history endpoint has no data source (the daemon reports neither the current nor the available versions): no history is invented.',
      rollbackNote: 'Rollback is a forward commit: history is kept, and it still needs a commit in the two-phase card to take effect.',
      rollbackPrepared: 'Prepared a rollback draft to v{version}: commit it to apply',
      table: {
        version: 'Version',
        graphId: 'graph_id',
        appliedAt: 'Applied at',
        source: 'Source',
        actions: 'Actions'
      },
      confirmRollback: {
        title: 'Roll back to an older version?',
        message: 'A draft rolling back to v{version} will be prepared (the version number increases, history is not rewritten); it still requires a commit to take effect.',
        ok: 'Prepare rollback'
      }
    },
    draft: {
      desc: 'prepare only creates a draft (engine_token/preview); commit applies it and abort discards it; receipts come from the daemon control plane.',
      empty: 'No plan draft: upload a plan and press "Prepare to apply", or roll back to an older version in history.',
      planHint: 'Uploaded-plan draft: committing changes graph_id / version.',
      rollbackHint: 'Rollback draft: from v{version} (the version number increases, history is not rewritten); commit it to apply.',
      confirmCommitTitle: 'Commit the plan?',
      confirmCommitMessage: 'The draft will be committed as v{version} (graph switched atomically at a block boundary; graph_id changes after apply).',
      confirmRollbackTitle: 'Commit the rollback?',
      confirmRollbackMessage: 'The rollback draft to v{version} will be committed (a new version is created, history is kept).'
    },
    label: {
      l: 'L',
      r: 'R',
      sl: 'SL',
      sr: 'SR',
      tf: 'TF',
      tfr: 'TFR',
      lfe: 'LFE'
    }
  },
  routing: {
    pageTitle: 'Routing matrix',
    lanes: {
      unknownLabel: 'OUT {channel}'
    },
    actions: {
      refresh: 'Refresh'
    },
    updated: {
      last: 'Last updated {time}',
      never: 'Not refreshed yet'
    },
    band: {
      hostLink: 'Control link',
      hostLinkOk: 'Connected',
      hostLinkStale: 'Status stale',
      hostLinkUnknown: 'Not wired',
      runState: 'Run state',
      planVersion: 'Plan version',
      matrixLanes: 'Matrix lanes',
      outputChannels: 'DAC outputs',
      routedLanes: 'Routed lanes'
    },
    notice: {
      statusRefreshFailed: '/api/status refresh failed: {message} (showing the last successful snapshot)',
      channelsRefreshFailed: '/api/channels refresh failed: {message} (showing the last successful snapshot)',
      historyUnavailable: 'Plan history is unavailable: {message} (current version / latency fallback missing)',
      hostLinkDown:
        'The control link is unavailable or stale: rt-host data-plane facts cannot be read back, so this page only shows the last successful snapshot; routing write access does not become available either.',
      noPlan: 'No applied plan has been read: there is no source of truth for the matrix/output routing (this page does not guess an identity mapping).'
    },
    statusUnavailable: '/api/status is not wired: the routing page cannot read input/format/control-link facts; check the session and the daemon.',
    chain: {
      title: 'Current routing chain (input → matrix → DAC output)',
      desc: 'Read-only: AES67 input (/api/status.format.aes67) → matrix lanes (format.channels) → DAC physical outputs (/api/channels.output + mapping). Fields without a data source show "not wired" plus the reason; no lane i → DAC i identity mapping is assumed.',
      input: {
        title: 'Input · AES67',
        channels: 'Receive channels',
        map: 'Channel map',
        source: 'Input source',
        sourceSdp: 'SDP descriptor (sdp)',
        sourceManual: 'Manual configuration (manual)'
      },
      matrix: {
        title: 'Matrix domain',
        lanes: 'Lanes',
        routedLanes: 'Routed lanes',
        routes: 'Routes'
      },
      output: {
        title: 'Output · DAC',
        channels: 'DAC channels',
        dacMap: 'DAC map (0-based)',
        knownLabels: 'Known physical positions',
        knownLabelsValue: '{count} known label positions'
      },
      note: 'The matrix lane count comes from the data-plane format (/api/status.format.channels); output channels / DAC map come from /api/channels (actual rt-host configuration + the running plan routing section). When both are missing this page does not draw an identity path.'
    },
    plan: {
      title: 'Plan routing section summary',
      desc: 'Composed from /api/status.plan and /api/plan/history; routing details come from /api/channels (mapping / dac_channels).',
      field: {
        version: 'Plan version',
        latency: 'Latency (samples)',
        segments: 'Segments',
        graphId: 'graph_id',
        appliedAt: 'Applied at',
        source: 'Plan source',
        historyCurrent: 'History current version'
      },
      versionReason: 'The running plan version is unreadable (neither /api/status nor /api/plan/history has a value)',
      latencyReason: 'The plan latency is unreadable (neither status nor history has a value)',
      historyReason: 'Plan history has not been read or is unavailable',
      segmentsReason:
        'No read-only endpoint reports the applied plan section list/count: the daemon reports segments/segment_count only in the POST /api/plan/upload ack; /api/status and /api/plan/history do not contain it. This page never passes the route count off as the segment count; the upload/view entry is on /channels.',
    },
    notWired: {
      title: 'Capabilities reported as not wired by the backend',
      desc: 'Verbatim entries from /api/channels.not_wired and /api/status.not_wired (capability gaps declared by the daemon itself).',
      empty: 'The backend reported no not-wired entries.',
      source: {
        channels: '/api/channels',
        status: '/api/status'
      }
    }
  },
  planPage: {
    subtitle: 'Read-only view of the current plan: layout, channel roles and channel names. Data comes from GET /api/status and GET /api/channels; this page has no write entry point.',
    actions: {
      refresh: 'Refresh'
    },
    updated: {
      last: 'Last updated {time}',
      never: 'Not refreshed yet'
    },
    notice: {
      statusUnavailable: '/api/status is unavailable: plan and layout facts cannot be read (no stale value is passed off as current).',
      channelsUnavailable: '/api/channels is unavailable: channel roles and the lane mapping cannot be read.',
      statusStale: '/api/status refresh failed: {message} (showing the last successful snapshot)',
      channelsStale: '/api/channels refresh failed: {message} (showing the last successful snapshot)'
    },
    reason: {
      notReported: 'The backend did not report this field (reasons gives no reason either)',
      noSource: 'This endpoint returned no data (not wired or unavailable)'
    },
    plan: {
      title: 'Plan',
      desc: 'Plan metadata from /api/status.plan; missing fields show "not reported" plus the backend reason, no invented values.',
      field: {
        version: 'Plan version',
        graphId: 'graph_id',
        sha256: 'sha256',
        latency: 'Latency (samples)',
        appliedAt: 'Applied at',
        source: 'Plan source',
        channelsVersion: 'Version reported by the channels endpoint',
        channelsGraphId: 'graph_id reported by the channels endpoint'
      }
    },
    layout: {
      title: 'Layout',
      desc: 'From /api/status.readback (read-only readback of the control-plane base_plan): content layout, crossover, matrix and DAC routing. A missing additive field is "not wired"; a null field is "not reported".',
      laneSuffix: 'lane',
      foldsValue: '{count} fold(s)',
      matrixValue: '{rows} × {cols}',
      field: {
        sampleRate: 'Sample rate',
        blockFrames: 'Block size',
        inChannels: 'Input channels',
        outLanes: 'Output lanes',
        folds: 'Folds',
        crossoverLanes: 'Crossover lanes',
        crossoverFilters: 'Crossover filters',
        matrix: 'Matrix (rows × cols)',
        dacChannels: 'DAC channels',
        routes: 'Routes',
        source: 'Readback source'
      },
      unavailableTitle: 'No layout readback',
      unavailableDesc: 'This daemon /api/status has no readback additive field (older version or degraded link): the page does not pass a default layout or a previous value off as the current one.',
      notAvailableReason: 'Layout readback is unavailable: {reason}'
    },
    channel: {
      title: 'Roles and channel names',
      desc: 'lane → DAC → role: lane/DAC come from /api/channels.mapping, roles from the §12.2 additive field speaker_roles (canonical code + speakerRole.* localized name). Read-only.',
      count: '{count} channel(s)',
      table: {
        lane: 'Lane',
        dac: 'DAC (0-based)',
        output: 'MOTU physical output',
        name: 'Channel name (role)',
        enabled: 'Enabled'
      },
      roleText: '{code} {name}',
      outputValue: '{label} · OUT {channel}',
      unknownOutput: 'OUT {channel}',
      roleUnreported: 'The backend did not report roles (/api/channels.speaker_roles is missing)',
      roleMissing: 'No role record for this DAC (speaker_roles does not include it)',
      mappingUnknown: 'The routing section of the current plan is unknown (mapping=null): no lane → DAC mapping is drawn and no pass-through is assumed.',
      dacMapFallback: 'mapping is not reported: lane → DAC comes from output.dac_map (the DAC-side view of the same routing), not a guessed pass-through.',
      empty: 'The current plan has no lane → DAC mapping entries.'
    },
    edit: {
      title: 'Edit entry point',
      desc: 'The write entry for layout, roles and channel names is not wired yet; this page stays read-only and renders no fake action.',
      action: 'Edit plan',
      pending: 'Not wired: plan editing (layout, roles, channel names) and version switching are not connected yet.'
    }
  },
  devicesPage: {
    v2: {
      editable: 'editable',
      input: {
        title: 'Input pools',
        candidates: 'join one or more capture devices (ALSA card / AES67 stream)',
        desc: 'a multi-channel card usually has a dozen inputs; every joined input appears in the content-channel mapping',
        colPool: 'input pool',
        colChannels: 'channels',
        colContent: 'content channel',
        colName: 'name',
        nameHint: 'The background service has no rename call yet',
        aes67: 'AES67 input streams · {count} ch',
        deviceUnknown: 'device not detected'
      },
      output: {
        title: 'Output devices to join',
        source: 'ALSA devices detected by the daemon',
        unknown: 'unknown device',
        channelsRate: '· {channels} ch · {rate}',
        joined: 'joined',
        moreNote: 'Only one output device is supported today; a second one needs device discovery on the backend first.',
        joinedCount: '{used} / {total} channels joined'
      },
      mapping: {
        title: 'Joined output pools',
        desc: 'Pick a layout preset to fill roles, then adjust row by row; changing roles needs a new apply',
        colPool: 'output pool',
        colChannel: 'channel (DAC)',
        colRole: 'role',
        colName: 'name',
        nameHint: 'role comes from the audio mapping',
        noProfile: 'The backend has not reported a channel layout yet: shown as unknown instead of a front-end default.',
      changeLabel: 'DAC {dac} · role',
      roleAria: 'role of DAC {dac}',
      readback: 'Backend: {role}',
        colTest: 'test',
        unassigned: 'unassigned'
      },
      preset: {
      readbackMismatch: 'Read-back differs: {count} output(s) did not take effect as written (accepted, but the read-back differs; the draft is kept so you can check and retry).',
label: 'layout preset',
        clear: 'Clear roles',
        changes: '{count} changes',
        apply: 'Apply and restart to take effect',
        discard: 'Discard',
        applied: 'applied ({count} changes)',
        prepareFailed: 'Prepare failed: the background service returned no draft',
        applyFailed: 'apply failed: the draft did not take effect',
        applyFailedDetail: 'apply failed: {reason}',
        readbackMissing: 'Read-back failed: the backend returned no usable configuration.',
        readbackFields: 'readback differs from expectation: {fields}',
        busy: 'Another write is in flight (store mutex); this apply was not sent.',
      },
      readback: {
        title: 'Readback source',
        fromSaved: 'The read-back comes from a saved configuration (stored by the backend; apply and read back match).',
        fromDerived: 'The read-back is derived from the channel model / first-run default: it is the backend fallback, not applied device state.',
        fromUnknown: 'The backend did not say where the read-back comes from.',
        reasonCount: '{count} reasons',
        reasonsEmpty: 'The background service gave no reasons.'
      },
      chain: {
        step: {
          prepare_profile: '(1) Save configuration draft',
          commit_profile: '(2) Write configuration',
          plan: '(3) generate plan',
          inspect: '(4) inspect plan',
          prepare_plan: '(5) Prepare plan',
          commit_plan: '(6) Plan takes effect'
        }
      },
      reconcile: {
        title: 'Read-back check',
        modelDrift: 'The backend reports that the saved configuration and the channel model diverge — {reason}',
        routingDacsDiffer: 'The routing table disagrees with the DACs enabled in the profile (profile: {profile} / connected in routing: {routing}; in profile but not routed: {missing}; routed but not enabled: {extra}). Applying a profile does not rewrite model.json; use the routing matrix to bring the table up to date.',
        routingEmpty: 'The routing table is empty (a valid state), so DAC coverage cannot be checked; that does not mean the write failed.',
        routingUnavailable: 'The routing info returned nothing comparable: only the configuration read-back was checked.',
        graphIdUnknown: 'The plan ID is missing on one side (no applied plan, or the backend does not report it): cannot confirm both sides describe the same plan.',
        profileUnavailable: 'The backend returned no configuration: this write could not be verified.'
      }
    },
    subtitle: 'Answers only «which devices exist and how many lanes each has»',
    subtitleHint: 'Read-only: channel count, format and sample rate for outputs (MOTU physical outputs) and inputs (AES67 receive), plus the channel-to-role mapping. All data comes from the background service.',
    actions: {
      refresh: 'Refresh'
    },
    updated: {
      last: 'Last updated {time}',
      never: 'Not refreshed yet'
    },
    notice: {
      statusUnavailable: 'Run state unreadable: format, sample rate and AES67 parameters cannot be shown.',
      motuUnavailable: 'Device info unreadable: detection and physical output channel count cannot be shown.',
      channelsUnavailable: 'Channel info unreadable: output/input channels and the role mapping cannot be shown.',
      statusStale: 'Refreshing the run state failed: {message} (showing the last successful snapshot)',
      motuStale: 'Refreshing device info failed: {message} (showing the last successful snapshot)',
      channelsStale: 'Refreshing channel info failed: {message} (showing the last successful snapshot)'
    },
    reason: {
      notReported: 'The backend did not report this field (reasons gives no reason either)',
      sourceUnavailable: 'This endpoint returned no data (not wired or unavailable)'
    },
    output: {
      title: 'Output sinks (MOTU physical outputs)',
      desc: 'Device data comes from the backend device reading (detection, physical output channels, device sample rate); audio data comes from the channel info (output channels, DAC map) and status (encoding, block size, sample rate).',
      field: {
        detected: 'Device detection',
        model: 'Device model',
        controlReachable: 'Control link reachable',
        physicalChannels: 'MOTU physical output channels',
        dataPlaneChannels: 'Audio output channels',
        fedDacs: 'DACs fed',
        deviceRate: 'Device sample rate',
        planRate: 'Plan sample rate',
        encoding: 'Encoding',
        blockFrames: 'Block size'
      },
      fedDacsValue: '{count}',
      detected: {
        yes: 'Detected',
        no: 'Not detected'
      },
      reachable: {
        yes: 'Reachable',
        no: 'Unreachable'
      }
    },
    input: {
      title: 'Input sinks (AES67 receive)',
      desc: 'Receive channels, channel map and input source come from the backend channel info; the multicast group, port and payload type come from the backend status, as does the run mode.',
      field: {
        source: 'Input source',
        channels: 'Receive channels',
        map: 'Channel map',
        sdpSha: 'Input descriptor checksum',
        group: 'Multicast group',
        port: 'Port',
        payloadType: 'Payload type (PT)',
        aes67Channels: 'AES67 channels',
        aes67Map: 'AES67 channel map',
        mode: 'Run mode'
      },
      source: {
        sdp: 'SDP descriptor (sdp)',
        manual: 'Manual configuration (manual)'
      }
    },
    mapping: {
      title: 'Channel → role mapping (read-only)',
      desc: 'Speaker roles (DAC to role) and the DAC map (which lane feeds each DAC) come from the background service. Roles show a canonical code plus the localized name; a DAC with no feeding lane is a valid state, not lane 0.',
      count: '{count} DAC(s)',
      openPlan: 'Open plan page',
      table: {
        dac: 'DAC (0-based)',
        output: 'MOTU physical output',
        role: 'Role',
        lane: 'Feeding lane',
        enabled: 'Enabled'
      },
      roleText: '{code} {name}',
      outputValue: '{label} · OUT {channel}',
      unknownOutput: 'OUT {channel}',
      roleUnreported: 'The backend did not report roles: the table shows none and invents none.',
      roleMissing: 'No role record for this DAC (speaker_roles does not include it)',
      laneNone: 'No lane feeding it',
      laneUnreported: 'The backend did not report the DAC map (dac_map is missing)',
      empty: 'The background service reported neither output channels nor roles (channel info not wired or unavailable).'
    }
  },
  unit: {
    db: 'dB',
    hz: 'Hz',
    khz: 'kHz',
    mhz: 'MHz',
    ms: 'ms',
    s: 's',
    percent: '%',
    blocks: 'blocks',
    packets: 'pkts',
    channels: 'ch',
    bytes: 'B',
    kib: 'KiB',
    mib: 'MiB',
    gib: 'GiB',
    tib: 'TiB',
    samples: 'samples'
  }
}

export default messages
