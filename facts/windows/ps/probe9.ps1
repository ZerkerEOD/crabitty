# Probe 9: a `.com` and an `.exe` of the same name in one folder on PATH.
# Both are copies of the probe program, which under the name `probe` prints
# the file that ran, waits one second and exits with code 42.
$ErrorActionPreference = 'Continue'
function Fact($name, $value) { Write-Output "FACT ${name}: $value" }

$dir = Join-Path $env:RUNNER_TEMP 'probe9'
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item $env:FACTS_EXE (Join-Path $dir 'probe.exe')
Copy-Item $env:FACTS_EXE (Join-Path $dir 'probe.com')
$env:PATH = "$dir;$env:PATH"
Fact 'p9.pathext' $env:PATHEXT

$sw = [Diagnostics.Stopwatch]::StartNew()
$out = (cmd /d /c probe 2>&1 | Out-String).Trim()
Fact 'p9.cmd_c_probe' "$out; exit=$LASTEXITCODE; waited_ms=$($sw.ElapsedMilliseconds)"

$inner = '$sw = [Diagnostics.Stopwatch]::StartNew(); $o = probe; $c = $LASTEXITCODE; $src = (Get-Command probe -All | ForEach-Object { $_.Source }) -join '',''; "$o; exit=$c; waited_ms=$($sw.ElapsedMilliseconds); first=$((Get-Command probe).Source); all=$src"'
$encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($inner))
$out = (powershell.exe -NoProfile -EncodedCommand $encoded 2>&1 | Out-String).Trim()
Fact 'p9.windows_powershell' $out
$out = (pwsh -NoProfile -EncodedCommand $encoded 2>&1 | Out-String).Trim()
Fact 'p9.powershell7' $out
exit 0
