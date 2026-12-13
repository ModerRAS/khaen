/**
 * Test fixtures for the one-click update UI (T48). 测试专用；不参与 dist 打包。
 *
 * 这些夹具与 daemon 的 GET /api/update/status 形状逐字段一致（schema khaen-update/v1）；
 * 测试用它验「解析不丢字段 / 门禁只看真实证据 / 进度不造假」。
 */

const COMMIT = '0123456789abcdef0123456789abcdef01234567'
const SHA = 'a'.repeat(64)

export function buildUpdateJob(overrides = {}) {
  return {
    id: 'upd-1797130604-0',
    kind: 'update',
    step: 'downloading',
    step_label: 'downloading (1048576 of 4194304 bytes)',
    progress: 0.25,
    started_at: '2026-12-13T10:00:00Z',
    ended_at: null,
    from_version: '0.2.19',
    target_version: '0.3.0',
    error: null,
    rollback: null,
    handoff_at: null,
    log_path: '/var/lib/khaen/updates/upd-1797130604-0.install.log',
    archive_path: '/var/lib/khaen/updates/khaen-0.3.0-linux-x86_64.tar.gz',
    ...overrides
  }
}

export function buildUpdateStatus(overrides = {}) {
  return {
    ok: true,
    schema: 'khaen-update/v1',
    enabled: true,
    disabled_reason: null,
    current: {
      version: '0.2.19',
      commit: COMMIT,
      crate_version: '0.2.19',
      release_version: '0.2.19'
    },
    latest: {
      version: '0.3.0',
      notes: 'release notes',
      published_at: '2026-12-13T00:00:00Z',
      size: 4194304,
      sha256: SHA,
      asset_name: 'khaen-0.3.0-linux-x86_64.tar.gz',
      asset_url: 'https://example.test/khaen-0.3.0-linux-x86_64.tar.gz',
      sha256_url: 'https://example.test/khaen-0.3.0-linux-x86_64.tar.gz.sha256',
      source: 'https://api.github.com/repos/ModerRAS/khaen/releases',
      fetched_at: '2026-12-13T10:00:00Z'
    },
    update_available: true,
    checked_at: '2026-12-13T10:00:00Z',
    job: null,
    rollback: {
      available: true,
      version: '0.2.9',
      path: '/opt/khaen/releases/0.2.9',
      script: '/opt/khaen/current/deploy/rollback.sh',
      reason: null
    },
    capability: { available: true, reason: null },
    source: 'https://api.github.com/repos/ModerRAS/khaen/releases',
    deploy_root: '/opt/khaen',
    updates_dir: '/var/lib/khaen/updates',
    auto_rollback: true,
    install_timeout_ms: 180000,
    reasons: {},
    ...overrides
  }
}

/** 常见场景（每个调用都返回新对象，测试间互不影响）。 */
export function updateScenario(name) {
  switch (name) {
    case 'up-to-date':
      return buildUpdateStatus({ update_available: false, latest: { ...buildUpdateStatus().latest, version: '0.2.19' } })
    case 'downloading':
      return buildUpdateStatus({ job: buildUpdateJob() })
    case 'installing':
      return buildUpdateStatus({
        job: buildUpdateJob({
          step: 'installing',
          step_label: 'installing 0.3.0: deploy/install.sh is running; khaen-daemon will restart',
          progress: 0.9,
          handoff_at: '2026-12-13T10:00:10Z'
        })
      })
    case 'failed':
      return buildUpdateStatus({
        job: buildUpdateJob({
          step: 'failed',
          step_label: 'failed: sha256 mismatch for khaen-0.3.0-linux-x86_64.tar.gz',
          progress: 0.4,
          ended_at: '2026-12-13T10:00:20Z',
          error: {
            code: 'E_UPDATE_SHA_MISMATCH',
            message: 'sha256 mismatch for khaen-0.3.0-linux-x86_64.tar.gz: expected aaaa, got bbbb'
          }
        })
      })
    case 'succeeded':
      return buildUpdateStatus({
        job: buildUpdateJob({
          step: 'succeeded',
          step_label: 'update succeeded: the daemon is running 0.3.0',
          progress: 1,
          ended_at: '2026-12-13T10:01:00Z'
        })
      })
    case 'disabled':
      return buildUpdateStatus({
        enabled: false,
        disabled_reason: 'KHAEN_UPDATE=0: one-click update is explicitly disabled by configuration'
      })
    case 'unsupported':
      return buildUpdateStatus({
        capability: {
          available: false,
          reason: 'auto update runs deploy/install.sh under systemd-run on a Linux host; this build targets windows'
        }
      })
    case 'no-rollback':
      return buildUpdateStatus({
        rollback: {
          available: false,
          version: null,
          path: null,
          script: null,
          reason: 'no other release is installed under /opt/khaen/releases (current = 0.2.19)'
        }
      })
    case 'never-checked':
      return buildUpdateStatus({ latest: null, update_available: false, checked_at: null })
    default:
      return buildUpdateStatus()
  }
}