# Test cbr on a real Windows system. Works only in a temporary folder of its own.
#   powershell -ExecutionPolicy Bypass -File scripts\test-windows.ps1 target\release\cbr.exe [-Vss]
# -Vss also tests shadow copies and needs an administrator.
# -Sftp ssh://user@host:port -SftpKey FILE -SftpRoot DIR also tests an SFTP server.
param([Parameter(Mandatory)][string]$Cbr, [switch]$Vss, [string]$Sftp, [string]$SftpKey, [string]$SftpRoot)
$ErrorActionPreference = 'Stop'
$Cbr = (Resolve-Path $Cbr).ProviderPath
$T = Join-Path ([IO.Path]::GetTempPath()) "cbr-test-$PID"
$null = New-Item -ItemType Directory $T
$script:failed = 0
function Check($name, $ok, $detail = '') {
  if ($ok) { "ok      $name" } else { "FAILED  $name $detail"; $script:failed++ }
}
function Cbr { # native error output must not stop the script
  $ErrorActionPreference = 'Continue'
  $script:out = (& $Cbr -c "$T\cbr.toml" @args 2>&1 | Out-String); $script:code = $LASTEXITCODE
}
$env:CBR_STATE_DIR = "$T\state"
$src = "$T\Source files"
$null = New-Item -ItemType Directory $src, "$src\empty", "$src\skip"
$u = -join [char[]](0x00FC, 0x4E2D)  # non-ASCII, whatever the encoding of this file
[IO.File]::WriteAllText("$src\plain.txt", 'hello')
[IO.File]::WriteAllText("$src\$u.txt", 'unicode')
[IO.File]::WriteAllText("$src\hidden.txt", 'hidden')
[IO.File]::WriteAllText("$src\private.txt", 'private')
[IO.File]::WriteAllText("$src\skip\x.tmp", 'x')
$rnd = New-Object byte[] 5000000; (New-Object Random 1).NextBytes($rnd); [IO.File]::WriteAllBytes("$src\big.bin", $rnd)
$long = "\\?\$src\" + (('d' * 60 + '\') * 4) + ('d' * 60)
cmd /c "mkdir `"$long`"" ; [IO.File]::WriteAllText("$long\long.txt", 'long path')
(Get-Item "$src\hidden.txt").Attributes = 'Hidden, ReadOnly'
(Get-Item "$src\plain.txt").LastWriteTimeUtc = [datetime]'2020-02-03T04:05:06Z'
(Get-Item "$src\empty").LastWriteTimeUtc = [datetime]'2021-02-03T04:05:06Z'
icacls "$src\private.txt" /inheritance:r /grant:r "${env:USERNAME}:F" "*S-1-5-32-545:R" | Out-Null
cmd /c "mklink /J `"$src\junction`" `"$src\empty`"" | Out-Null
$acl = (Get-Acl "$src\private.txt").Sddl
@"
[general]
lock_wait_secs = 2
[repositories.slow]
backend = "fs"
options = { root = '$T\slow' }
upload_limit_kib = 200
[jobs.killed]
repository = "slow"
sources = ['$src\big.bin']
[repositories.r]
backend = "fs"
password = "test"
options = { root = '$T\repo' }
[jobs.files]
repository = "r"
sources = ['$src']
exclude = ["*.tmp"]
pre_command = 'echo "two words" & echo done> "$T\hook ran.txt"'
[jobs.slow]
repository = "r"
sources = ['$src\empty']
pre_command = 'ping -n 60 127.0.0.1 > nul'
hook_timeout_secs = 2
[jobs.dump]
repository = "r"
[[jobs.dump.databases]]
type = "command"
name = "list.txt"
command = 'dir /b "$src" | sort'
[jobs.vss]
repository = "r"
sources = ['$src\plain.txt', '$src\locked.txt']
vss = true
[web]
listen = "127.0.0.1:18499"
"@ | Set-Content -Encoding UTF8 "$T\cbr.toml"
# Windows PowerShell adds a byte order mark, as Notepad may do.
try {
  Cbr init -r r; Check 'init' ($code -eq 0) $out
  Cbr validate; Check 'validate' ($code -eq 0) $out
  Cbr run files; Check 'backup' ($code -eq 0) $out
  Check 'hook with quotes' (Test-Path "$T\hook ran.txt")
  Cbr run files; Check 'second backup reads nothing again' ($out -match '0 new chunks') $out

  Cbr restore -r r latest --job files -t "$T\out"; Check 'restore' ($code -eq 0) $out
  $base = "$T\out\" + ($src -replace ':', '')
  Check 'content' ((Get-FileHash "$base\big.bin").Hash -eq (Get-FileHash "$src\big.bin").Hash)
  Check 'unicode name' ([IO.File]::ReadAllText("$base\$u.txt") -eq 'unicode')
  Check 'long path' ([IO.File]::ReadAllText("\\?\$base\" + (('d' * 60 + '\') * 5) + 'long.txt') -eq 'long path')
  Check 'folder link' ((Get-Item "$base\junction").Attributes -match 'ReparsePoint' -and (Test-Path "$base\junction\"))
  Check 'excluded' (!(Test-Path "$base\skip\x.tmp"))
  Check 'times' ((Get-Item "$base\plain.txt").LastWriteTimeUtc -eq (Get-Item "$src\plain.txt").LastWriteTimeUtc -and
                 (Get-Item "$base\empty").LastWriteTimeUtc -eq (Get-Item "$src\empty").LastWriteTimeUtc)
  Check 'hidden and read-only' ((Get-Item -Force "$base\hidden.txt").Attributes -match 'Hidden' -and (Get-Item -Force "$base\hidden.txt").IsReadOnly)
  Check 'permissions' ((Get-Acl "$base\private.txt").Sddl -eq $acl) (Get-Acl "$base\private.txt").Sddl

  (Get-Item -Force "$src\hidden.txt").IsReadOnly = $false
  [IO.File]::Delete("$src\hidden.txt"); [IO.File]::WriteAllText("$src\hidden.txt", 'changed!!')
  (Get-Item "$src\hidden.txt").IsReadOnly = $true
  Cbr restore -r r latest --job files -t / -i '**/hidden.txt'
  Check 'restore to the original place, over a read-only file' ([IO.File]::ReadAllText("$src\hidden.txt") -eq 'hidden') $out

  Cbr run dump; Cbr cat -r r latest databases/command/list.txt --job dump
  Check 'command dump' ($out -match 'plain.txt') $out

  $sw = [Diagnostics.Stopwatch]::StartNew(); Cbr run slow
  Check 'hook timeout stops the whole command' ($code -eq 1 -and $sw.Elapsed.TotalSeconds -lt 20) $out

  $lock = [IO.File]::Open("$src\locked.txt", 'Create', 'ReadWrite', 'None')
  $lock.Write([Text.Encoding]::ASCII.GetBytes('in use'), 0, 6); $lock.Flush($true)
  Cbr run files; Check 'a file in use is reported' ($code -eq 3 -and $out -match 'locked.txt') $out
  Cbr run vss
  if ($Vss) {
    Check 'shadow copy backup' ($code -eq 0) $out
    Cbr restore -r r latest --job vss -t "$T\vss"
    Check 'file in use from the shadow copy' ([IO.File]::ReadAllText("$T\vss\" + ($src -replace ':', '') + '\locked.txt') -eq 'in use') $out
    Check 'shadow copy removed' (!(Get-CimInstance Win32_ShadowCopy | Where-Object InstallDate -gt (Get-Date).AddMinutes(-10)))
  } else {
    Check 'shadow copy without rights is explained' ($code -eq 1 -and $out -match 'administrator') $out
  }
  $lock.Close()


  $p = Start-Process $Cbr "-c `"$T\cbr.toml`" daemon" -PassThru -WindowStyle Hidden
  $web = $null
  foreach ($i in 1..50) { try { $web = Invoke-RestMethod http://127.0.0.1:18499/api/overview; break } catch { Start-Sleep -Milliseconds 200 } }
  Check 'daemon and dashboard' ($web.jobs.Count -eq 5)
  Stop-Process $p; $p.WaitForExit()
  # A backup that was killed must not block the repository.
  Cbr init -r slow --no-encryption
  $p = Start-Process $Cbr "-c `"$T\cbr.toml`" run killed" -PassThru -WindowStyle Hidden
  foreach ($i in 1..50) { if (Get-ChildItem "$T\slow\locks" -Recurse -File -ErrorAction SilentlyContinue) { break }; Start-Sleep -Milliseconds 200 }
  $locked = $i -lt 50; Cbr prune -r slow; $blocked = $code -ne 0
  Stop-Process $p; $p.WaitForExit()
  Cbr prune -r slow; Check 'lock of a killed backup is released' ($locked -and $blocked -and $code -eq 0) $out
  if ($Sftp) {
    Add-Content "$T\cbr.toml" @"

[repositories.sftp]
backend = "sftp"
password = "test"
options = { endpoint = "$Sftp", key = '$SftpKey', root = "$SftpRoot", known_hosts_strategy = "accept", ssh_args = "-F none -o UserKnownHostsFile=NUL" }
"@
    Cbr init -r sftp; Check 'SFTP: init' ($code -eq 0) $out
    Cbr backup -r sftp "$src\big.bin" "$src\$u.txt"; Check 'SFTP: backup' ($code -eq 0) $out
    Cbr check -r sftp --read-data; Check 'SFTP: check' ($code -eq 0) $out
    Cbr restore -r sftp latest -t "$T\sftp"
    Check 'SFTP: restore' ((Get-FileHash ("$T\sftp\" + ($src -replace ':', '') + '\big.bin')).Hash -eq (Get-FileHash "$src\big.bin").Hash) $out
    Cbr forget -r sftp --keep-daily 1 --prune; Check 'SFTP: forget and prune' ($code -eq 0) $out
    Check 'SFTP: no ssh process stays' (!(Get-CimInstance Win32_Process -Filter "Name='ssh.exe'" | Where-Object CommandLine -match 'UserKnownHostsFile=NUL'))
  }
  Cbr check -r r --read-data; Check 'repository check' ($code -eq 0) $out
  Cbr prune -r r; Check 'prune' ($code -eq 0) $out
} finally {
  if ($lock) { $lock.Close() }
  if ($p -and !$p.HasExited) { Stop-Process $p }
  cmd /c "rmdir /s /q `"\\?\$T`""
}
exit [int]($script:failed -gt 0)
