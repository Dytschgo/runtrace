<#
.SYNOPSIS
  Runs Runtrace's generated-input soak tests (importer, dashboard API, settings loader) in parallel, unattended.

.DESCRIPTION
  Builds crates/soak with the `soak` profile (optimized, with debug assertions and overflow checks), copies the
  binary aside, and supervises one `runtrace-soak run` process per component until -Hours have passed. Each input runs
  under catch_unwind with a per-input time limit and a process memory ceiling; a process that exits for a time limit
  (3), a memory ceiling (4) or any other reason is restarted, and its totals carry over through state.json.

  Writes, under -Out:
    <component>\state.json         running totals kept by the soak binary
    <component>\failures\<sig>\    up to 5 saved inputs per failure signature (at most 200 signatures)
    summary-<component>.json       hours, executions, rate, failures, saved inputs, longest failure-free stretch
    summary.json                   all components, refreshed every 5 minutes and at the end
    logs\                          one log per process lifetime, the newest 20 per component kept
    runner.log                     supervisor events (starts, exits, restarts)

  Only synthetic inputs are generated. Nothing here reads production data or talks to the installed service.

.EXAMPLE
  pwsh -File scripts/hcd/soak/run.ps1 -Hours 24
.EXAMPLE
  pwsh -File scripts/hcd/soak/run.ps1 -Hours 0.5 -Components config -Fresh
#>
param(
  [Parameter(Mandatory = $true)][double]$Hours,
  [string[]]$Components = @('importer', 'api', 'config'),
  [string]$Task = 'hcd-proptest2',
  [string]$Out = '',
  [int]$TimeoutSeconds = 10,
  [int]$MemoryMb = 2048,
  # Archive the previous campaign's totals and failures and start counting from zero.
  [switch]$Fresh,
  # Use an existing binary instead of building one.
  [string]$Binary = '',
  [int]$MinFreeGb = 10
)
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path
. (Join-Path $repo 'scripts\scratch-env.ps1') -Task $Task
if (-not $Out) { $Out = "D:\Scratch\Runtrace\$Task\soak" }
New-Item -ItemType Directory -Force -Path $Out, (Join-Path $Out 'logs'), (Join-Path $Out 'bin') | Out-Null
$runnerLog = Join-Path $Out 'runner.log'
function Write-RunnerLog([string]$message) {
  $line = "[{0}] {1}" -f (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ'), $message
  Add-Content -Path $runnerLog -Value $line
  Write-Host $line
}
# Keep the runner log itself bounded.
if ((Test-Path $runnerLog) -and (Get-Item $runnerLog).Length -gt 5MB) {
  Move-Item -Force $runnerLog "$runnerLog.1"
}

$lock = Join-Path $Out 'runner.lock'
if (Test-Path $lock) {
  $other = Get-Content $lock -ErrorAction SilentlyContinue
  if ($other -and (Get-Process -Id ([int]$other) -ErrorAction SilentlyContinue)) {
    throw "Another soak runner (PID $other) is using $Out"
  }
}
Set-Content -Path $lock -Value $PID

try {
  if ($Fresh) {
    $stamp = (Get-Date).ToUniversalTime().ToString('yyyyMMdd-HHmmss')
    $archive = Join-Path $Out "previous\$stamp"
    foreach ($c in $Components) {
      $dir = Join-Path $Out $c
      if (Test-Path $dir) {
        New-Item -ItemType Directory -Force -Path $archive | Out-Null
        Remove-Item -Recurse -Force -ErrorAction SilentlyContinue (Join-Path $dir 'work')
        Move-Item $dir (Join-Path $archive $c)
      }
      $s = Join-Path $Out "summary-$c.json"
      if (Test-Path $s) { New-Item -ItemType Directory -Force -Path $archive | Out-Null; Move-Item $s (Join-Path $archive "summary-$c.json") }
    }
    if (Test-Path (Join-Path $Out 'crashes.json')) { New-Item -ItemType Directory -Force -Path $archive | Out-Null; Move-Item (Join-Path $Out 'crashes.json') (Join-Path $archive 'crashes.json') }
    Write-RunnerLog "Fresh campaign; previous totals archived under $archive"
  }

  if (-not $Binary) {
    if (-not $env:CARGO_BUILD_JOBS) { $env:CARGO_BUILD_JOBS = '4' }
    Write-RunnerLog "Building runtrace-soak (profile soak, $env:CARGO_BUILD_JOBS jobs)"
    Push-Location $repo
    try {
      cargo build -p runtrace-soak --profile soak 2>&1 | Out-File -Encoding utf8 (Join-Path $Out 'logs\build.log')
      if ($LASTEXITCODE -ne 0) { throw "Build failed; see $(Join-Path $Out 'logs\build.log')" }
    } finally { Pop-Location }
    $exe = if ($IsLinux -or $IsMacOS) { 'runtrace-soak' } else { 'runtrace-soak.exe' }
    $Binary = Join-Path $env:CARGO_TARGET_DIR "soak\$exe"
  }
  # Run a copy, so a rebuild during a long run neither fails on a locked file nor swaps code under a running soak.
  $runBinary = Join-Path $Out ('bin\' + (Split-Path $Binary -Leaf))
  Copy-Item -Force $Binary $runBinary
  $commit = (git -C $repo rev-parse HEAD 2>$null)
  $dirty = [bool](git -C $repo status --porcelain 2>$null)
  Write-RunnerLog "Soak start: $Hours h, components $($Components -join ','), commit $commit$(if ($dirty) { ' (uncommitted changes)' })"

  foreach ($c in $Components) {
    # The API's synthetic store takes minutes to write on a busy machine; it is built once, before the clock starts.
    Write-RunnerLog "Preparing $c"
    & $runBinary prepare --component $c --out $Out 2>&1 | Out-File -Encoding utf8 -Append (Join-Path $Out 'logs\prepare.log')
    if ($LASTEXITCODE -ne 0) { throw "Preparing $c failed; see $(Join-Path $Out 'logs\prepare.log')" }
  }
  $started = Get-Date
  $deadline = $started.AddHours($Hours)
  $crashFile = Join-Path $Out 'crashes.json'
  $crashes = @()
  if (Test-Path $crashFile) { $crashes = @(Get-Content $crashFile -Raw | ConvertFrom-Json) }
  $procs = @{}
  $restarts = @{}
  $recentStarts = @{}
  foreach ($c in $Components) { $restarts[$c] = 0; $recentStarts[$c] = @() }

  function Read-State([string]$component) {
    $path = Join-Path $Out "$component\state.json"
    if (Test-Path $path) {
      try { return Get-Content $path -Raw | ConvertFrom-Json } catch { return $null }
    }
    return $null
  }

  function Start-Component([string]$component) {
    $remaining = ($deadline - (Get-Date)).TotalSeconds
    if ($remaining -lt 5) { return $null }
    $stamp = (Get-Date).ToUniversalTime().ToString('yyyyMMdd-HHmmss')
    $log = Join-Path $Out "logs\$component-$stamp.log"
    $soakArgs = @('run', '--component', $component, '--out', $Out, '--seconds', [string][math]::Floor($remaining),
      '--timeout-seconds', [string]$TimeoutSeconds, '--memory-mb', [string]$MemoryMb)
    $p = Start-Process -FilePath $runBinary -ArgumentList $soakArgs -NoNewWindow -PassThru `
      -RedirectStandardError $log -RedirectStandardOutput "$log.out"
    # Holding the handle keeps the exit code readable after the process ends.
    $null = $p.Handle
    # Keep the newest 20 logs of this component.
    Get-ChildItem (Join-Path $Out 'logs') -Filter "$component-*.log*" | Sort-Object LastWriteTime -Descending |
      Select-Object -Skip 40 | Remove-Item -Force -ErrorAction SilentlyContinue
    Write-RunnerLog "Started $component (PID $($p.Id), $([math]::Floor($remaining)) s left)"
    return $p
  }

  function Write-Summaries([bool]$final) {
    $all = @()
    foreach ($c in $Components) {
      $s = Read-State $c
      if (-not $s) {
        # Not started its loop yet (the API builds its synthetic store first): listed with nothing counted.
        $s = [pscustomobject]@{ slow_under_load_total = 0; slow_under_load = $null; run_seconds = 0; executions = 0; accepted = 0; rejected = 0; executions_by_mode = $null; seconds_by_mode = $null; failures_total = 0; failures = $null; longest_clean_seconds = 0; clean_seconds = 0; last_failure_at = $null; sessions = 0; peak_memory_mb = 0; started_at = $null }
      }
      $componentCrashes = @($crashes | Where-Object { $_.component -eq $c })
      $failures = @()
      if ($s.failures) {
        foreach ($p in $s.failures.PSObject.Properties) {
          $failures += [ordered]@{ key = $p.Name; kind = $p.Value.kind; count = $p.Value.count; first_at = $p.Value.first_at; last_at = $p.Value.last_at; fixed = [bool]$p.Value.fixed; saved_inputs = $p.Value.saved_inputs }
        }
      }
      $open = @($failures | Where-Object { -not $_.fixed }).Count + $componentCrashes.Count
      $componentHours = [double]$s.run_seconds / 3600
      $summary = [ordered]@{
        component                  = $c
        commit                     = $commit
        uncommitted_changes        = $dirty
        hours                      = [math]::Round($componentHours, 4)
        wall_hours_this_run        = [math]::Round(((Get-Date) - $started).TotalHours, 4)
        executions                 = [int64]$s.executions
        executions_per_second      = if ($s.run_seconds -gt 0) { [math]::Round([double]$s.executions / [double]$s.run_seconds, 2) } else { 0 }
        accepted                   = [int64]$s.accepted
        rejected                   = [int64]$s.rejected
        executions_by_mode         = $s.executions_by_mode
        seconds_by_mode            = $s.seconds_by_mode
        failures                   = [int64]$s.failures_total + $componentCrashes.Count
        distinct_failure_signatures = $failures.Count + $componentCrashes.Count
        open_failures              = $open
        failure_list               = $failures
        crashes                    = $componentCrashes
        slow_under_load            = [int64]$s.slow_under_load_total
        slow_under_load_list       = $s.slow_under_load
        longest_failure_free_hours = [math]::Round([double]$s.longest_clean_seconds / 3600, 4)
        current_failure_free_hours = [math]::Round([double]$s.clean_seconds / 3600, 4)
        last_failure_at            = $s.last_failure_at
        process_starts             = [int64]$s.sessions
        restarts_this_run          = $restarts[$c]
        peak_memory_mb             = [int64]$s.peak_memory_mb
        per_input_timeout_seconds  = $TimeoutSeconds
        memory_ceiling_mb          = $MemoryMb
        campaign_started_at        = $s.started_at
        updated_at                 = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
        finished                   = $final
      }
      $summary | ConvertTo-Json -Depth 8 | Set-Content -Encoding utf8 (Join-Path $Out "summary-$c.json")
      $all += $summary
    }
    $overall = [ordered]@{
      hours_requested = $Hours
      started_at      = $started.ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
      updated_at      = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
      finished        = $final
      components      = $all
      min_component_hours = if ($all.Count) { ($all | ForEach-Object { [double]$_.hours } | Measure-Object -Minimum).Minimum } else { 0 }
      total_failures  = if ($all.Count) { ($all | ForEach-Object { [int64]$_.failures } | Measure-Object -Sum).Sum } else { 0 }
      total_slow_under_load = if ($all.Count) { ($all | ForEach-Object { [int64]$_.slow_under_load } | Measure-Object -Sum).Sum } else { 0 }
    }
    $overall | ConvertTo-Json -Depth 9 | Set-Content -Encoding utf8 (Join-Path $Out 'summary.json')
  }

  foreach ($c in $Components) {
    $procs[$c] = Start-Component $c
    $recentStarts[$c] += Get-Date
  }
  $lastSummary = Get-Date
  $stopReason = 'deadline'
  while ((Get-Date) -lt $deadline) {
    Start-Sleep -Seconds 5
    $freeGb = (Get-PSDrive ((Split-Path -Qualifier $Out).TrimEnd(':'))).Free / 1GB
    if ($freeGb -lt $MinFreeGb) {
      $stopReason = "free space on the output drive fell to $([math]::Round($freeGb,1)) GB"
      Write-RunnerLog "Stopping early: $stopReason"
      break
    }
    foreach ($c in $Components) {
      $p = $procs[$c]
      if ($null -eq $p -or -not $p.HasExited) { continue }
      $code = $p.ExitCode
      $state = Read-State $c
      if ($code -eq 0) {
        Write-RunnerLog "$c finished its time (exit 0)"
        $procs[$c] = $null
        continue
      }
      $reason = switch ($code) { 3 { 'per-input time limit' } 4 { 'memory ceiling' } 5 { 'could not build its synthetic store' } default { 'abnormal exit' } }
      Write-RunnerLog "$c exited with code $code ($reason)"
      if ($code -ne 3 -and $code -ne 4) {
        # The soak records time-limit and memory exits itself. Anything else (a stack overflow, an abort) could not
        # be caught in-process, so it is recorded here with what is needed to regenerate the input.
        $crash = [ordered]@{ component = $c; exit_code = $code; exit_code_hex = ('0x{0:X8}' -f $code); at = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ'); session_seed = $state.session_seed; last_persisted_index = $state.last_persisted_index; executions_at_exit = $state.executions; reproduce = "runtrace-soak reproduce --component $c --out <dir> --seed $($state.session_seed) --start $($state.last_persisted_index) --count 5000" }
        $crashes += [pscustomobject]$crash
        ConvertTo-Json -InputObject @($crashes) -Depth 5 | Set-Content -Encoding utf8 $crashFile
      }
      if ($code -eq 3) {
        # A time-limit exit is checked before it counts: the input runs again alone, three times, under the same limit.
        # A hang does it again (a failure); an input slowed by a busy machine finishes (kept as slow_under_load).
        & $runBinary confirm --component $c --out $Out --timeout-seconds $TimeoutSeconds 2>&1 |
          Out-File -Encoding utf8 -Append (Join-Path $Out 'logs\confirm.log')
        if ($LASTEXITCODE -eq 0) {
          Write-RunnerLog "$c timed-out input finished in time 3 of 3 runs alone: slow under load, not counted as a failure"
        } else {
          Write-RunnerLog "$c timed-out input ran past the limit again alone (exit $LASTEXITCODE): counted as a failure"
        }
      }
      $restarts[$c] += 1
      $recentStarts[$c] = @($recentStarts[$c] | Where-Object { $_ -gt (Get-Date).AddMinutes(-10) })
      if ($recentStarts[$c].Count -ge 30) {
        Write-RunnerLog "$c restarted 30 times in 10 minutes; waiting 60 s before the next start"
        Start-Sleep -Seconds 60
      }
      $procs[$c] = Start-Component $c
      $recentStarts[$c] += Get-Date
    }
    if (@($procs.Values | Where-Object { $null -ne $_ }).Count -eq 0) { break }
    if (((Get-Date) - $lastSummary).TotalMinutes -ge 5) {
      Write-Summaries $false
      $lastSummary = Get-Date
    }
  }
  # Each soak process ends itself at the deadline; give them a moment, then stop any that remain.
  $grace = (Get-Date).AddSeconds(60)
  while ((Get-Date) -lt $grace -and @($procs.Values | Where-Object { $null -ne $_ -and -not $_.HasExited }).Count -gt 0) {
    Start-Sleep -Seconds 2
  }
  Write-Summaries $true
  Write-RunnerLog "Soak finished ($stopReason)"
}
finally {
  foreach ($p in $procs.Values) {
    if ($null -ne $p -and -not $p.HasExited) {
      Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
    }
  }
  Remove-Item -Force -ErrorAction SilentlyContinue $lock
}
