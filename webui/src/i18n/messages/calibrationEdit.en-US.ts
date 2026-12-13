/**
 * i18n shard: calibrationEdit (en-US) — parallel-development shard.
 *
 * Rules (enforced by scripts/i18n-check.mjs):
 * - only keys new to this area; never redefine keys already in src/i18n/en-US.ts;
 * - zh-CN / en-US shards must have identical key sets (committed together);
 * - this area owns the top-level namespace calibrationEdit.*.
 */

const messages = {
  calibrationEdit: {
    list: {
      notAvailableTitle: 'Calibration backend not available (NOT_AVAILABLE)',
      notAvailableReason: 'The background service reports this is unavailable: {reason}',
      notAvailableNoReason: 'No reason was given: no fake job and no invented progress is shown.',
      engineUnknown: 'not reported',
      engineUnknownReason: 'The background service did not say which engine ran: this is not marked as measured.',
      reasonLabel: 'Reason'
    },
    staged: {
      title: 'Draft waiting to take effect',
      desc: 'Preparing only creates a draft and nothing changes yet: submit it to apply, or discard it.',
      prepareAction: 'Prepare (creates a draft)',
      prepareHint: 'Only a draft is created; decide to submit or discard once you see the receipt.',
      draftOnly: 'draft, not applied',
      token: 'engine_token',
      planSha: 'artifact plan sha256',
      previousVersion: 'version before apply',
      targetVersion: 'rollback target version',
      commit: 'Submit and apply',
      committing: 'Committing…',
      abort: 'Discard draft (abort)',
      aborting: 'Discarding…',
      commitDone: 'Two-phase commit applied (server receipt is authoritative).',
      abortDone: 'Draft discarded; running state unchanged.',
      pendingTitle: 'Uncommitted two-phase draft',
      pendingDesc: 'This draft can be used once; the running plan stays unchanged until it is submitted or discarded.',
      noPending: 'No draft waiting: tap Prepare first.',
      notAppliedHint: 'This is a draft: it has not taken effect and is never shown as applied or rolled back.',
      tokenMissingJob: 'The receipt carries no job id, so it cannot be submitted or discarded per job (retry or prepare again).'
    },
    wizardApply: {
      jobTitle: 'Wizard apply receipt',
      jobDesc: 'The server returned a job id and location (a draft or a created job); whether it took effect is decided by the job details and the apply receipt.',
      jobId: 'job id',
      location: 'location'
    },
    receipt: {
      applied: 'Apply receipt (applied)',
      rolledBack: 'Rollback receipt (rolled back)',
      prepared: 'Draft receipt (not applied)',
      aborted: 'Abort receipt (draft discarded)',
      appliedVersion: 'applied version',
      previousVersion: 'previous version',
      restoredVersion: 'restored version',
      graphId: 'graph_id',
      sha256: 'sha256',
      snapshot: 'snapshot before apply',
      ack: 'receipt type',
      ackActual: 'actual (really applied)',
      ackSynthetic: 'synthetic (simulated commit)',
      appliedAt: 'applied at',
      rolledBackAt: 'rolled back at',
      jobId: 'job id',
      planSha: 'artifact plan sha256',
      targetVersion: 'rollback target version',
      control: 'Apply receipt',
      abortedDesc: 'Running state unchanged (server receipt is authoritative).',
      prepareDesc: 'Draft only; running state unchanged.'
    },
    artifact: {
      download: 'Download (authenticated)',
      downloading: 'Downloading…',
      failed: 'Artifact download failed',
      done: 'Artifact downloaded: {filename}',
      filenameFallback: 'Server sent no Content-Disposition filename; using the artifact name: {name}',
      shaHeader: 'artifact sha256 reported by the daemon (not recomputed locally)'
    },
    rollback: {
      blockedNotApplied: 'Not applied yet: rolling back can only undo an applied plan (apply_state must be "applied"); this button is not "discard draft".'
    },
    readback: {
      failed: 'The receipt took effect but the job state could not be read ({code}): this panel may lag, so reload and check before acting.'
    },
    error: {
      noPendingDraft: 'No draft to submit locally, so nothing was sent.'
    }
  }
}

export default messages
