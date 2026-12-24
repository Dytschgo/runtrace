# Connects this Windows computer to a Runtrace hub, or updates its agent. `runtrace device add <name>` on the hub prints
# the whole command, with the code:
#   & ([scriptblock]::Create((irm https://github.com/Dytschgo/runtrace/releases/latest/download/install-agent.ps1))) <code>
# Without a code it updates an agent that is already connected. Nothing needs administrator rights.
param([string]$Code)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$asset = 'runtrace-agent-x86_64-pc-windows-msvc.exe'
# RUNTRACE_RELEASE_BASE exists for testing and nightly builds.
$base = if ($env:RUNTRACE_RELEASE_BASE) { $env:RUNTRACE_RELEASE_BASE } else { 'https://github.com/Dytschgo/runtrace/releases/latest/download' }
$tmp = Join-Path ([System.IO.Path]::GetTempPath()) "runtrace-agent-$([guid]::NewGuid())"
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
try {
  Write-Output 'Downloading the Runtrace agent...'
  Invoke-WebRequest "$base/$asset" -OutFile "$tmp\$asset" -UseBasicParsing
  Invoke-WebRequest "$base/SHA256SUMS" -OutFile "$tmp\SHA256SUMS" -UseBasicParsing
  $want = (Get-Content "$tmp\SHA256SUMS" | Where-Object { $_ -match "\s\*?$([regex]::Escape($asset))$" } | Select-Object -First 1) -split '\s+' | Select-Object -First 1
  $got = (Get-FileHash "$tmp\$asset" -Algorithm SHA256).Hash
  if (-not $want -or $got -ne $want.ToUpper()) { throw 'The download does not match its published checksum. Nothing was installed.' }
  $arguments = @('connect') + @($Code | Where-Object { $_ })
  # The agent has no console window of its own, so its output is piped, which also waits for it.
  & "$tmp\$asset" @arguments 2>&1 | ForEach-Object { "$_" }
  if ($LASTEXITCODE -ne 0) { throw 'The agent was not connected. The reason is above.' }
} finally { Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue }
