<#
Install cbr as a background task that starts with Windows. Run as administrator:

  powershell -ExecutionPolicy Bypass -File install-windows.ps1 -Cbr .\cbr.exe
  powershell -ExecutionPolicy Bypass -File install-windows.ps1 -Uninstall

With a name in CBR_NEW_ADMIN and a password in CBR_NEW_PASSWORD it also creates that sign-in.
The setup program uses this script too.

Program: %ProgramFiles%\cbr. Config, log and history: %ProgramData%\cbr, which only
administrators can open. Uninstalling keeps that folder and all backups.
#>
param([string]$Cbr = '.\cbr.exe', [switch]$Uninstall, [switch]$Stop)
$ErrorActionPreference = 'Stop'
$task = 'Cron Backup and Recovery'
$app = Join-Path $env:ProgramFiles 'cbr'
$data = Join-Path $env:ProgramData 'cbr'

$me = New-Object Security.Principal.WindowsPrincipal ([Security.Principal.WindowsIdentity]::GetCurrent())
if (!$me.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Run this script as administrator.' }

function Stop-Cbr {
  if (Get-ScheduledTask -TaskName $task -ErrorAction SilentlyContinue) { Stop-ScheduledTask -TaskName $task }
  # Stopping the task ends its shell only.
  Get-Process cbr -ErrorAction SilentlyContinue | Where-Object Path -eq "$app\cbr.exe" | Stop-Process -Force
}

if ($Stop) { Stop-Cbr; Start-Sleep -Seconds 1; return }

if ($Uninstall) {
  Stop-Cbr
  Unregister-ScheduledTask -TaskName $task -Confirm:$false -ErrorAction SilentlyContinue
  Start-Sleep -Seconds 1
  if (Test-Path "$app\cbr.exe") { Remove-Item "$app\cbr.exe" }
  "Removed. Your settings and history are still in $data"
  return
}

$Cbr = (Resolve-Path $Cbr).ProviderPath
Stop-Cbr
Start-Sleep -Seconds 1
$null = New-Item -ItemType Directory -Force $app, $data
if ($Cbr -ne "$app\cbr.exe") { Copy-Item $Cbr "$app\cbr.exe" -Force }
# Commands in the config run as SYSTEM: only administrators and SYSTEM may change it.
icacls $data /inheritance:r /grant:r '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' | Out-Null
if ($LASTEXITCODE) { throw "Cannot protect $data" }

if (!(Test-Path "$data\cbr.toml")) {
  $sample = @'
# See https://en.wikipedia.org/wiki/Cron for schedules. Use 'single quotes' for Windows paths.
[general]
state_dir = 'DATA\state'

[web]
listen = "127.0.0.1:8484"

# [repositories.backup]
# backend = "fs"
# password_file = 'DATA\password.txt'
# options = { root = 'E:\Backups' }

# [jobs.documents]
# repository = "backup"
# sources = ['C:\Users']
# exclude = ["**/AppData/Local/Temp/**"]
# vss = true                  # also back up files that are in use
# schedule = "0 12 * * *"
# catch_up = true             # run when the computer was off at noon
# retention = { keep_daily = 14, keep_weekly = 8, keep_monthly = 12 }
# prune = true
'@
  [IO.File]::WriteAllText("$data\cbr.toml", $sample.Replace('DATA', $data))
}

# An access token, and the right to change settings and restore in the dashboard.
$setup = @('-c', "$data\cbr.toml", 'setup')
if ($env:CBR_NEW_ADMIN) { $setup += '--admin', $env:CBR_NEW_ADMIN }
$ErrorActionPreference = 'Continue'
$said = & "$app\cbr.exe" @setup 2>&1 | Out-String
$ErrorActionPreference = 'Stop'
$env:CBR_NEW_PASSWORD = $null
if ($LASTEXITCODE) { Write-Warning "The dashboard is not set up: $said" }

$command = "/D /S /C `"`"$app\cbr.exe`" -c `"$data\cbr.toml`" daemon >> `"$data\cbr.log`" 2>&1`""
$action = New-ScheduledTaskAction -Execute "$env:SystemRoot\System32\cmd.exe" -Argument $command
$trigger = New-ScheduledTaskTrigger -AtStartup
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 100 `
  -RestartInterval (New-TimeSpan -Minutes 1) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
$user = New-ScheduledTaskPrincipal -UserId 'S-1-5-18' -LogonType ServiceAccount -RunLevel Highest
$null = Register-ScheduledTask -TaskName $task -Action $action -Trigger $trigger -Settings $settings -Principal $user -Force
Start-ScheduledTask -TaskName $task
"Installed and started. Settings: $data\cbr.toml    Log: $data\cbr.log"
if ($env:CBR_NEW_ADMIN) { "Sign in as $env:CBR_NEW_ADMIN at http://127.0.0.1:8484" }
else { "Create a sign-in: & '$app\cbr.exe' -c '$data\cbr.toml' user add NAME --role admin    Then open http://127.0.0.1:8484" }
