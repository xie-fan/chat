param(
  [string]$Streams = "server-ops,host-runtime,docs",
  [string]$Window = "24h"
)

$ErrorActionPreference = "Continue"
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$logDir = Join-Path $repoRoot ".stitch\logs"
New-Item -ItemType Directory -Force -Path $logDir | Out-Null
$logFile = Join-Path $logDir "scheduled.log"

$stamp = (Get-Date).ToString("yyyy-MM-ddTHH:mm:ssK")
$nodePath = (Get-Command node -ErrorAction SilentlyContinue).Source
if (-not $nodePath) {
  Add-Content -Path $logFile -Value "[$stamp] ERROR: node executable not found in PATH"
  exit 1
}

$cliPath = Join-Path $PSScriptRoot "cli.mjs"
$output = & $nodePath $cliPath sync "--streams=$Streams" "--window=$Window" --quiet 2>&1
$code = $LASTEXITCODE
$line = ($output | Out-String).Trim() -replace "\r?\n", " | "
Add-Content -Path $logFile -Value "[$stamp] exit=$code streams=$Streams $line"

# Keep scheduled.log bounded to last 300 lines
if (Test-Path $logFile) {
  $lines = Get-Content $logFile
  if ($lines.Count -gt 300) {
    $lines | Select-Object -Last 300 | Set-Content $logFile
  }
}

exit $code
