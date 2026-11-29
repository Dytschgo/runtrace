# M8 dashboard quality: one command for all four sub-measurements against an already-built release binary.
#   pwsh scripts/hcd/ui/run.ps1                    # measure and score
#   pwsh scripts/hcd/ui/run.ps1 -Only axe          # one part (lighthouse, axe, suite; comma-separated)
# Prerequisites (once per change): npm ci && npm run build in dashboard/, then cargo build --release --locked.
param(
  [string]$Task = 'hcd-ui',
  [string]$Exe = '',
  [int]$Runs = 3,
  [string]$Only = 'lighthouse,axe,suite',
  [int]$Port = 4440,
  [int]$SuitePort = 4441,
  [string]$ChromePorts = '4442-4449'
)
$ErrorActionPreference = 'Stop'
$repo = Resolve-Path (Join-Path $PSScriptRoot '..\..\..')
. (Join-Path $repo 'scripts\scratch-env.ps1') -Task $Task
if (-not $Exe) { $Exe = Join-Path $env:CARGO_TARGET_DIR 'release\runtrace.exe' }
$out = "D:\Scratch\Runtrace\$Task\runs"

Push-Location $PSScriptRoot
try {
  if (-not (Test-Path node_modules)) { npm ci --no-audit --no-fund; if ($LASTEXITCODE) { throw 'npm ci failed for the harness' } }
  # Playwright's Chromium serves both Lighthouse and axe; it lives under PLAYWRIGHT_BROWSERS_PATH on D:.
  npx playwright install chromium; if ($LASTEXITCODE) { throw 'playwright install chromium failed' }
  node run.mjs --exe $Exe --out $out --runs $Runs --only $Only --port $Port --suite-port $SuitePort --chrome-ports $ChromePorts
  if ($LASTEXITCODE) { throw "run.mjs exited $LASTEXITCODE" }
} finally {
  Pop-Location
}
