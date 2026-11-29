# Starts an install folder made by scripts/install.ps1 (bin, config, data, logs side by side).
# `runtrace start` brings the database up to date first, so a slow one-time update never races the readiness wait.
$ErrorActionPreference = 'Stop'
$root = [System.IO.Path]::GetFullPath($PSScriptRoot)
$program = "$root\bin\runtrace.exe"
$previous = "$root\bin\runtrace.previous.exe"
if ((Test-Path -LiteralPath "$root\bin\runtrace.update.json") -and (Test-Path -LiteralPath $previous)) {
  $program = $previous
}
& $program start --config "$root\config\default.toml" @args
exit $LASTEXITCODE
