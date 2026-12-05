# Probes 5, 6, 7 and the second half of 10: a second, ordinary account.
# Its password is random and never printed; the account is removed by the
# workflow's last step whatever happens here.
$ErrorActionPreference = 'Continue'
function Fact($name, $value) { Write-Output "FACT ${name}: $value" }
function Show($path) {
    if (Test-Path $path) { Get-Content $path | ForEach-Object { Write-Output $_ } }
    else { Write-Output "NOTE no output file $path" }
}

$user = 'crabguest1'
$dir = 'C:\factsguest'
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item $env:FACTS_EXE "$dir\facts.exe"
$exe = "$dir\facts.exe"

# 14 characters: net user asks a question for longer passwords.
$alphabet = [char[]]'ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789'
$bytes = New-Object byte[] 10
[Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
$pw = 'Fa1!' + -join ($bytes | ForEach-Object { $alphabet[$_ % $alphabet.Length] })
$out = (net user $user $pw /add 2>&1 | Out-String).Trim()
Fact 'p5.account_created' "exit=$LASTEXITCODE ($out)"
icacls $dir /grant "${user}:(OI)(CI)M" | Out-Null
$env:FACTS_GUEST_PW = $pw
$env:FACTS_GUEST_DIR = $dir

# Probe 7 as the runner.
& $exe listpipes runner

# Probe 6: the runner serves a pipe the guest may open.
$pipe = 'facts-share-' + [guid]::NewGuid().ToString('N')
$serverOut = "$dir\server.txt"
$server = Start-Process -FilePath $exe -ArgumentList '--out', $serverOut, 'p6server', $user, $pipe, '240' -NoNewWindow -PassThru
Start-Sleep -Seconds 3

# Method 1: Start-Process -Credential.
try {
    $secure = ConvertTo-SecureString $pw -AsPlainText -Force
    $cred = New-Object System.Management.Automation.PSCredential("$env:COMPUTERNAME\$user", $secure)
    $p = Start-Process -FilePath $exe -ArgumentList '--out', "$dir\m1.txt", 'guestprobe', $pipe, '1' -Credential $cred -WorkingDirectory $dir -PassThru -ErrorAction Stop
    $done = $p.WaitForExit(60000)
    Fact 'p5.start_process_credential' "started; finished=$done; exit=$($p.ExitCode)"
} catch {
    Fact 'p5.start_process_credential' "no ($($_.Exception.Message))"
}
Show "$dir\m1.txt"
Start-Sleep -Seconds 2

# Method 2: CreateProcessWithLogonW from the probe program.
$r = (& $env:FACTS_EXE runas $user 60000 "`"$exe`" --out $dir\m2.txt guestprobe $pipe 2" | Out-String).Trim()
Fact 'p5.create_process_with_logon_w' $r
Show "$dir\m2.txt"
Start-Sleep -Seconds 2

# Method 3: a scheduled task that runs as the account.
try {
    $action = New-ScheduledTaskAction -Execute $exe -Argument "--out $dir\m3.txt guestprobe $pipe 3" -WorkingDirectory $dir
    Register-ScheduledTask -TaskName 'FactsGuest' -Action $action -User "$env:COMPUTERNAME\$user" -Password $pw -RunLevel Limited -Force -ErrorAction Stop | Out-Null
    Start-ScheduledTask -TaskName 'FactsGuest' -ErrorAction Stop
    $t0 = Get-Date
    # 0x00041303: the task has not run yet. Wait until it has run and is no
    # longer running, or 45 s.
    do {
        Start-Sleep -Seconds 1
        $state = (Get-ScheduledTask -TaskName 'FactsGuest').State
        $info = Get-ScheduledTaskInfo -TaskName 'FactsGuest'
    } while (($state -eq 'Running' -or $info.LastTaskResult -eq 0x41303) -and ((Get-Date) - $t0).TotalSeconds -lt 45)
    Fact 'p5.scheduled_task' ("registered and started; state=$state; last_result=0x{0:x8}" -f $info.LastTaskResult)
} catch {
    Fact 'p5.scheduled_task' "no ($($_.Exception.Message))"
}
Show "$dir\m3.txt"

Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
Show $serverOut

# Probe 10, second half: the per-user MSI installed by the ordinary account.
$msi = Join-Path $env:RUNNER_TEMP 'wix\probe.msi'
if (Test-Path $msi) {
    Copy-Item $msi "$dir\probe.msi"
    $r = (& $env:FACTS_EXE runas $user 180000 "msiexec.exe /i $dir\probe.msi /qn /l*v $dir\guest-install.log" | Out-String).Trim()
    $profileDir = Get-ChildItem C:\Users -Directory -ErrorAction SilentlyContinue | Where-Object { $_.Name -like "$user*" } | Select-Object -First 1
    $installed = $false
    if ($profileDir) { $installed = Test-Path (Join-Path $profileDir.FullName 'AppData\Local\FactsProbe\hello.txt') }
    Fact 'p10.msiexec_install_as_ordinary_account' "$r; file_installed=$installed"
    $r = (& $env:FACTS_EXE runas $user 180000 "msiexec.exe /x $dir\probe.msi /qn /l*v $dir\guest-remove.log" | Out-String).Trim()
    $gone = $true
    if ($profileDir) { $gone = -not (Test-Path (Join-Path $profileDir.FullName 'AppData\Local\FactsProbe\hello.txt')) }
    Fact 'p10.msiexec_remove_as_ordinary_account' "$r; file_gone=$gone"
    Select-String -Path "$dir\guest-install.log" -Pattern '(Product: .*|MainEngineThread is returning \d+|Property\(S\): (ALLUSERS|Privileged) .*)' -ErrorAction SilentlyContinue | Select-Object -First 6 | ForEach-Object { Write-Output "NOTE guest install log: $($_.Line.Trim())" }
} else {
    Fact 'p10.msiexec_install_as_ordinary_account' 'no answer (no MSI was built)'
}
$env:FACTS_GUEST_PW = ''
exit 0
