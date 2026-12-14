# local-daemon-e2e.ps1 - run the daemon offline E2E on this Windows box
#   (fake measurement backend, no N150, no audible sound)
#
# Usage:
#   powershell -File tools/dev/local-daemon-e2e.ps1
#   powershell -File tools/dev/local-daemon-e2e.ps1 -Port 18081 -Keep
#
# What it does:
#   1) start a throwaway khaen-daemon with KHAEN_BIND=127.0.0.1:<port>, KHAEN_STATE_DIR=<temp>,
#      KHAEN_CAL_MEASURE_TOOL=fake, KHAEN_CAL_MEASURE_RT_HOST_UNIT=off;
#   2) POST /api/auth/setup (dev password), then /api/auth/login to get the csrf token;
#   3) POST a closed-loop measure job (target_spl_db=80, channels [0,1]) and wait for it;
#   4) assert level-search.json converged=true and the two channels end at different levels
#      (the fake backend has a per-channel offset by design);
#   5) stop the daemon and clean up (-Keep keeps the state dir).
#
# Exit codes: 0 = all passed; 1 = assertion failed; 2 = startup/environment failure.
#
# NOTE: keep this file ASCII-only. Windows PowerShell 5.1 reads a .ps1 without a BOM as ANSI,
#       so non-ASCII comments can silently swallow the following line and break parsing.
param(
  [int]$Port = 18080,
  [string]$StateDir = "",
  [string]$Password = "dev-only-password-123",
  [switch]$Keep
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$daemon = Join-Path $root "target\debug\khaen-daemon.exe"
if (-not (Test-Path $daemon)) { Write-Host "ERROR: run cargo build -p khaen-daemon first (missing $daemon)"; exit 2 }
if ([string]::IsNullOrWhiteSpace($StateDir)) {
  $StateDir = Join-Path ([System.IO.Path]::GetTempPath()) ("khaen-e2e-" + [System.Guid]::NewGuid().ToString("N").Substring(0,8))
}
New-Item -ItemType Directory -Force -Path $StateDir | Out-Null
$log = Join-Path $StateDir "daemon.log"
$base = "http://127.0.0.1:$Port"
# The user environment carries both HTTPS_PROXY and https_proxy; Start-Process copies the
# environment and throws on the case-insensitive key collision, so drop the lowercase copies.
foreach ($n in @("no_proxy", "https_proxy", "http_proxy", "all_proxy")) {
  Remove-Item ("Env:" + $n) -ErrorAction SilentlyContinue
}
$env:KHAEN_STATE_DIR = $StateDir
$env:KHAEN_BIND = "127.0.0.1:$Port"
$env:KHAEN_CAL_MEASURE_TOOL = "fake"
$env:KHAEN_CAL_MEASURE_RT_HOST_UNIT = "off"
$proc = $null
function Wait-Health([int]$Seconds = 30) {
  for ($i = 0; $i -lt $Seconds; $i++) {
    $h = & curl.exe -s -m 2 "$base/healthz" 2>$null
    if ($h -match '"ok":true') { return $true }
    Start-Sleep -Seconds 1
  }
  return $false
}
try {
  $proc = Start-Process -FilePath $daemon -PassThru -RedirectStandardOutput $log -RedirectStandardError (Join-Path $StateDir "daemon.err") -NoNewWindow
  Write-Host ("daemon pid=" + $proc.Id + " state=" + $StateDir)
  if (-not (Wait-Health)) { Write-Host "FAIL: daemon did not come up (see $log)"; exit 2 }
  $cookie = Join-Path $StateDir "cookies.txt"
  # Bodies go through files: Windows PowerShell strips the double quotes of an inline -d argument,
  # which turns valid JSON into {"password":...} without quotes and the daemon answers invalid_json.
  $setupReq = Join-Path $StateDir "setup-req.json"
  $loginReq = Join-Path $StateDir "login-req.json"
  $jobReq = Join-Path $StateDir "job-req.json"
  $setupObj = @{ password = $Password; confirm = $Password } | ConvertTo-Json -Compress
  [System.IO.File]::WriteAllText($setupReq, $setupObj)
  $setup = & curl.exe -s -o (Join-Path $StateDir "setup.json") -w "%{http_code}" -c $cookie -X POST "$base/api/auth/setup" -H "Content-Type: application/json" --data-binary "@$setupReq"
  if ($setup -ne "201" -and $setup -ne "409") { Write-Host "FAIL: auth/setup returned $setup"; exit 2 }
  $loginObj = @{ password = $Password } | ConvertTo-Json -Compress
  [System.IO.File]::WriteAllText($loginReq, $loginObj)
  $loginJson = & curl.exe -s -c $cookie -X POST "$base/api/auth/login" -H "Content-Type: application/json" --data-binary "@$loginReq"
  $csrf = ($loginJson | ConvertFrom-Json).csrf
  if (-not $csrf) { Write-Host "FAIL: login failed ($loginJson)"; exit 2 }
  $proj = "local-e2e-" + (Get-Date -Format "HHmmss")
  $jobObj = @{ kind = "single_point_measure"; inputs = @{ audible = $true; project = $proj; channels = @(0, 1); target_spl_db = 80.0 } } | ConvertTo-Json -Compress -Depth 5
  [System.IO.File]::WriteAllText($jobReq, $jobObj)
  $jobJson = & curl.exe -s -b $cookie -H "X-KHAEN-CSRF: $csrf" -H "Content-Type: application/json" -X POST "$base/api/calibration/jobs" --data-binary "@$jobReq"
  $jid = ($jobJson | ConvertFrom-Json).job_id
  if (-not $jid) { Write-Host "FAIL: could not create the job ($jobJson)"; exit 1 }
  Write-Host "job=$jid project=$proj"
  $status = ""
  for ($i = 0; $i -lt 60; $i++) {
    Start-Sleep -Milliseconds 500
    $j = (& curl.exe -s -b $cookie -H "X-KHAEN-CSRF: $csrf" "$base/api/calibration/jobs/$jid") | ConvertFrom-Json
    $status = $j.job.status
    if ($status -in @("succeeded", "failed", "cancelled")) { break }
  }
  Write-Host "job status=$status step=$($j.job.step)"
  if ($status -ne "succeeded") { Write-Host ("FAIL: status " + $status + " error " + ($j.job.error | ConvertTo-Json -Compress)); exit 1 }
  $lsPath = Join-Path $StateDir ("calibration\jobs\" + $jid + "\level-search.json")
  if (-not (Test-Path $lsPath)) { Write-Host "FAIL: missing $lsPath"; exit 1 }
  $ls = Get-Content $lsPath -Raw | ConvertFrom-Json
  $levels = @($ls.final_levels | ForEach-Object { [double]$_.level_dbfs })
  Write-Host ("level_search converged=" + $ls.converged + " rounds=" + @($ls.rounds).Count + " final=" + ($levels -join ", "))
  if (-not $ls.converged) { Write-Host "FAIL: level search did not converge"; exit 1 }
  if ($levels.Count -lt 2) { Write-Host "FAIL: final_levels has fewer than 2 entries"; exit 1 }
  if ([math]::Abs($levels[0] - $levels[1]) -lt 0.1) { Write-Host "FAIL: both channels ended at the same level (the fake backend should differ by 1.5 dB)"; exit 1 }
  Write-Host "PASS: local daemon + fake backend closed-loop convergence OK"
  exit 0
}
finally {
  if ($proc -and -not $proc.HasExited) { try { Stop-Process -Id $proc.Id -Force } catch {}; Start-Sleep -Milliseconds 700 }
  if (-not $Keep) { Remove-Item -Recurse -Force $StateDir -ErrorAction SilentlyContinue }
  else { Write-Host "kept state dir: $StateDir" }
}
