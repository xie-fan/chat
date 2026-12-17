param(
  [ValidateSet("status", "install", "uninstall", "run-now")]
  [string]$Action = "status",
  [string]$TaskName = "ChatStitchLoopSync",
  [int]$IntervalMinutes = 60,
  [string]$Streams = "server-ops,host-runtime,docs",
  [string]$Window = "24h"
)

$ErrorActionPreference = "Stop"
$runnerScript = (Resolve-Path (Join-Path $PSScriptRoot "run-scheduled.ps1")).Path
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path

function Show-TaskStatus {
  $task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
  if (-not $task) {
    Write-Output ([pscustomobject]@{
      installed = $false
      taskName  = $TaskName
    } | ConvertTo-Json -Depth 4)
    return
  }
  $info = Get-ScheduledTaskInfo -TaskName $TaskName
  Write-Output ([pscustomobject]@{
    installed      = $true
    taskName       = $task.TaskName
    state          = $task.State.ToString()
    lastRunTime    = $info.LastRunTime
    lastTaskResult = $info.LastTaskResult
    nextRunTime    = $info.NextRunTime
    arguments      = $task.Actions[0].Arguments
  } | ConvertTo-Json -Depth 4)
}

switch ($Action) {
  "status" {
    Show-TaskStatus
  }
  "install" {
    if ($IntervalMinutes -lt 5) {
      throw "IntervalMinutes must be >= 5"
    }
    $pwshBin = (Get-Command powershell.exe -ErrorAction SilentlyContinue).Source
    if (-not $pwshBin) {
      $pwshBin = (Get-Command pwsh.exe).Source
    }

    $argLine = "-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File `"$runnerScript`" -Streams `"$Streams`" -Window `"$Window`""
    $taskAction = New-ScheduledTaskAction -Execute $pwshBin -Argument $argLine -WorkingDirectory $repoRoot

    # Repeat indefinitely starting after one interval (avoids redundant immediate sync right after manual setup)
    $startAt = (Get-Date).AddMinutes($IntervalMinutes)
    $trigger = New-ScheduledTaskTrigger -Once -At $startAt `
      -RepetitionInterval (New-TimeSpan -Minutes $IntervalMinutes) `
      -RepetitionDuration (New-TimeSpan -Days 3650)

    $settings = New-ScheduledTaskSettingsSet `
      -AllowStartIfOnBatteries `
      -DontStopIfGoingOnBatteries `
      -StartWhenAvailable `
      -ExecutionTimeLimit (New-TimeSpan -Minutes 10) `
      -MultipleInstances IgnoreNew

    $principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Limited

    Register-ScheduledTask `
      -TaskName $TaskName `
      -Description "Periodic sanitized telemetry and doc sync from xie-fan/chat to Stitch Loop" `
      -Action $taskAction `
      -Trigger $trigger `
      -Settings $settings `
      -Principal $principal `
      -Force | Out-Null

    Show-TaskStatus
  }
  "uninstall" {
    $existing = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    if ($existing) {
      Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
      Write-Output "Uninstalled scheduled task: $TaskName"
    } else {
      Write-Output "Scheduled task not found: $TaskName"
    }
  }
  "run-now" {
    Start-ScheduledTask -TaskName $TaskName
    Start-Sleep -Seconds 2
    Show-TaskStatus
  }
}
