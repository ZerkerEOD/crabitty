# Sharing sessions between real accounts on a Windows CI runner: the job of
# the Windows workflow.
#
# The runner is the built-in Administrator, always elevated, so its own
# daemon is the administrator's and shares nothing. The accounts this
# script makes play the parts instead:
#   share-owner  owns the shared sessions (its daemon, its allow list);
#   share-guest  is on the owner's list (read-only, one session);
#   share-other  is on no list; it also plants a pipe of the shared pipe's
#                name before the owner shares anything.
# The runner plays the administrator (`ls --users`, `send --of`,
# `capture --of`).
#
# Each account gets one long-lived helper process (its agent), started
# once through CreateProcessWithLogonW (.NET's Process with a user name and
# password, the account's own profile and environment), never a scheduled
# task. Every command of that account then runs as a child of its agent,
# inside that one logon: the owner's daemon, started by one command, lives
# on in the logon its later commands use, and the logon, its loaded profile
# and its access to the desktop last until the end of the script, whatever
# the secondary logon service does when the process it started ends.
#
# It changes the machine it runs on (accounts, profiles, a folder on C:),
# so it refuses to run anywhere but on a GitHub Actions Windows runner.
# The passwords are random, made here and printed nowhere. `-Remove` takes
# away everything the run made and is meant for a workflow step that
# always runs.
#
#   scripts/windows/two-accounts.ps1 -Bin target\debug
#   scripts/windows/two-accounts.ps1 -Remove
#
# Every check prints what it saw on a line starting with OBSERVED; a step
# that cannot run prints SKIPPED with the reason and the script exits 0. A
# check that ran and did not see what the product says is listed at the
# end, and the script exits 1.
param(
    [string]$Bin = '',
    [switch]$Remove
)
$ErrorActionPreference = 'Continue'

if ($env:CI -ne 'true' -or $env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') {
    Write-Host 'two-accounts: refusing: this runs on a GitHub Actions Windows runner only'
    exit 2
}

# The product's names (crates/brand).
$DirName = 'crabitty'
$Session = "$DirName-session.exe"
$PaneHost = "$DirName-pane-host.exe"

$Names = @('share-owner', 'share-guest', 'share-other')
$Root = 'C:\two-accounts'
$BinDir = Join-Path $Root 'bin'
$WinPs = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'

function Get-Sid([string]$name) {
    try {
        $acct = New-Object System.Security.Principal.NTAccount("$env:COMPUTERNAME\$name")
        return $acct.Translate([System.Security.Principal.SecurityIdentifier]).Value
    } catch {
        return $null
    }
}

function Remove-Everything {
    $sids = @{}
    foreach ($n in $Names) { $sids[$n] = Get-Sid $n }
    # The agents end by themselves when told; whatever is left is ended.
    foreach ($n in $Names) {
        $d = Join-Path $Root $n
        if (Test-Path -LiteralPath $d) {
            Set-Content -LiteralPath (Join-Path $d 'agent.stop') -Value 'stop' -ErrorAction SilentlyContinue
        }
    }
    Start-Sleep -Seconds 1
    # Every process of the accounts (agents, daemons, panes, pane hosts).
    for ($i = 0; $i -lt 3; $i++) {
        Get-Process -IncludeUserName -ErrorAction SilentlyContinue |
            Where-Object { $_.UserName -and ($Names -contains ($_.UserName -split '\\')[-1]) } |
            ForEach-Object { Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue }
        Start-Sleep -Milliseconds 500
    }
    foreach ($n in $Names) {
        $sid = $sids[$n]
        if ($sid) {
            for ($i = 0; $i -lt 5; $i++) {
                $p = Get-CimInstance Win32_UserProfile -ErrorAction SilentlyContinue | Where-Object { $_.SID -eq $sid }
                if (-not $p) { break }
                try { $p | Remove-CimInstance -ErrorAction Stop; break } catch { Start-Sleep -Seconds 2 }
            }
        }
        $null = net user $n /delete 2>&1
        if ($LASTEXITCODE -eq 0) { Write-Host "two-accounts: account $n removed" }
        Get-ChildItem C:\Users -Directory -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -eq $n -or $_.Name -like "$n.*" } |
            ForEach-Object { Remove-Item -Recurse -Force $_.FullName -ErrorAction SilentlyContinue }
    }
    if (Test-Path $Root) { Remove-Item -Recurse -Force $Root -ErrorAction SilentlyContinue }
    Write-Host 'two-accounts: removed'
}

if ($Remove) {
    Remove-Everything
    exit 0
}
if (-not $Bin) {
    Write-Host 'two-accounts: usage: two-accounts.ps1 -Bin TARGET-FOLDER | -Remove'
    exit 2
}

$Failed = New-Object System.Collections.Generic.List[string]
function Check([string]$what, [bool]$ok, [string]$saw) {
    $word = if ($ok) { 'as expected' } else { 'NOT as expected' }
    Write-Host "OBSERVED: $what`: $word ($saw)"
    if (-not $ok) { $Failed.Add($what) }
}
# A refusal: the command ended by itself with an exit code above 0.
function Refused($r) { return ([int]$r.Code -gt 0) }
function Skip-All([string]$why) {
    Write-Host "SKIPPED: two accounts: $why"
    exit 0
}
function Short([string]$text) {
    $t = ($text -replace '\s+', ' ').Trim()
    if ($t.Length -gt 1500) { $t = $t.Substring(0, 1500) + '...' }
    return $t
}

# ---------------------------------------------------------------- the runner
$who = (whoami /groups /fo csv /nh 2>&1 | Out-String)
$level = if ($who -match 'Mandatory Label\\(\w+) Mandatory Level') { $Matches[1] } else { 'unknown' }
$lua = (Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System' -ErrorAction SilentlyContinue).EnableLUA
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
Write-Host "OBSERVED: runner $env:USERDOMAIN\$env:USERNAME, integrity $level, Administrators enabled $($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)), EnableLUA $lua"
$nt = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
Write-Host "OBSERVED: $($nt.ProductName) build $($nt.CurrentBuild).$($nt.UBR)"
$seclogon = Get-Service seclogon -ErrorAction SilentlyContinue
Write-Host "OBSERVED: secondary logon service $($seclogon.Status) $($seclogon.StartType)"

# ---------------------------------------------------------------- the programs
foreach ($f in @($Session, $PaneHost)) {
    if (-not (Test-Path (Join-Path $Bin $f))) { Skip-All "$f is not built in $Bin; the build step failed" }
}
# Outside the runner's own folders, with read and run for Users given
# here (not left to what C:\ passes on), so that the accounts may run them.
New-Item -ItemType Directory -Force $BinDir | Out-Null
$null = icacls $BinDir /grant '*S-1-5-32-545:(OI)(CI)RX' 2>&1
foreach ($f in @($Session, $PaneHost)) { Copy-Item (Join-Path $Bin $f) $BinDir -Force }
$Ses = Join-Path $BinDir $Session

# ---------------------------------------------------------------- the accounts
# 14 characters: net user asks a question for longer passwords. Upper,
# lower, digit and sign, for the password rules of Windows Server.
$alphabet = [char[]]'ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789'
$rng = [Security.Cryptography.RandomNumberGenerator]::Create()
$Acct = @{}
foreach ($n in $Names) {
    if (Get-Sid $n) { Skip-All "an account $n exists already on this runner" }
    $bytes = New-Object byte[] 10
    $rng.GetBytes($bytes)
    $pw = 'Sh4!' + -join ($bytes | ForEach-Object { $alphabet[$_ % $alphabet.Length] })
    $out = (net user $n $pw /add 2>&1 | Out-String)
    if ($LASTEXITCODE -ne 0) { Skip-All "the account $n could not be made (net user exit ${LASTEXITCODE}: $(Short $out))" }
    $secure = ConvertTo-SecureString $pw -AsPlainText -Force
    $pw = $null
    $dir = Join-Path $Root $n
    New-Item -ItemType Directory -Force $dir | Out-Null
    # The account's own folder: the account, the administrators, SYSTEM.
    $null = icacls $dir /inheritance:r /grant:r "${n}:(OI)(CI)M" '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' 2>&1
    $Acct[$n] = [pscustomobject]@{ Name = $n; Secure = $secure; Dir = $dir; Sid = (Get-Sid $n); Agent = $null }
    Write-Host "OBSERVED: account $n made, SID $($Acct[$n].Sid)"
}
$Owner = $Acct['share-owner']
$Guest = $Acct['share-guest']
$Other = $Acct['share-other']

$script:Seq = 0
function Format-Arg([string]$a) {
    if ($a -eq '' -or $a -match '[\s"]') { return '"' + ($a -replace '"', '\"') + '"' }
    return $a
}

# Starts `program args` as the account (or as the runner when $null),
# through cmd.exe so that standard output and error go to a file (a
# daemon the command starts may keep them open; a file never blocks).
# CreateProcessWithLogonW takes at most 1024 characters of command line.
function Start-As($account, [string]$program, [string[]]$arguments, [string]$out) {
    $line = (@((Format-Arg $program)) + @($arguments | ForEach-Object { Format-Arg $_ })) -join ' '
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = Join-Path $env:SystemRoot 'System32\cmd.exe'
    $psi.Arguments = "/d /s /c `"$line > `"$out`" 2>&1`""
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    if ($account) {
        # The environment is left alone (never read here: reading it fills
        # it with this process's), so the account gets the one of its own
        # profile (its APPDATA, LOCALAPPDATA, TEMP).
        $psi.UserName = $account.Name
        $psi.Domain = $env:COMPUTERNAME
        $psi.Password = $account.Secure
        $psi.LoadUserProfile = $true
        $psi.WorkingDirectory = $account.Dir
    } else {
        $psi.WorkingDirectory = $Root
    }
    return [System.Diagnostics.Process]::Start($psi)
}

# The agent: Windows PowerShell as the account, in the account's folder.
# Each request is one command line for cmd.exe in req-NNNN.txt (its
# output already sent to a file); the agent writes the process id of the
# cmd.exe it starts to req-NNNN.pid and, when that ends, its exit code to
# req-NNNN.done (written under another name first and then renamed, so
# that a file of that name is always complete).
$AgentText = @'
param([string]$Dir)
$ErrorActionPreference = 'Continue'
$cmd = Join-Path $env:SystemRoot 'System32\cmd.exe'
$until = (Get-Date).AddMinutes(45)
$taken = @{}
[System.IO.File]::WriteAllText((Join-Path $Dir 'agent.ready'), [string]$PID)
while ((Get-Date) -lt $until) {
    if (Test-Path -LiteralPath (Join-Path $Dir 'agent.stop')) { break }
    $req = Get-ChildItem -LiteralPath $Dir -Filter 'req-*.txt' -File -ErrorAction SilentlyContinue |
        Where-Object { -not $taken.ContainsKey($_.Name) } | Sort-Object Name | Select-Object -First 1
    if (-not $req) { Start-Sleep -Milliseconds 100; continue }
    $taken[$req.Name] = $true
    $base = Join-Path $Dir $req.BaseName
    $code = -1000
    try {
        $line = [System.IO.File]::ReadAllText($req.FullName).Trim()
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = $cmd
        $psi.Arguments = '/d /s /c "' + $line + '"'
        $psi.UseShellExecute = $false
        $psi.CreateNoWindow = $true
        $psi.WorkingDirectory = $Dir
        $p = [System.Diagnostics.Process]::Start($psi)
        [System.IO.File]::WriteAllText($base + '.pid', [string]$p.Id)
        $p.WaitForExit()
        $code = $p.ExitCode
    } catch {
        [System.IO.File]::WriteAllText($base + '.err', [string]$_.Exception.Message)
    }
    [System.IO.File]::WriteAllText($base + '.part', [string]$code)
    Move-Item -LiteralPath ($base + '.part') -Destination ($base + '.done') -Force
}
'@

# One request to the account's agent: `line`, a command line for cmd.exe
# with its output already sent to a file, at most $seconds. The exit code;
# -1000 when it could not be started, -1001 when it was ended at $seconds.
function Invoke-Line($account, [string]$line, [int]$seconds) {
    $script:Seq++
    $base = Join-Path $account.Dir ('req-{0:D4}' -f $script:Seq)
    [System.IO.File]::WriteAllText($base + '.new', $line)
    Move-Item -LiteralPath ($base + '.new') -Destination ($base + '.txt')
    $deadline = (Get-Date).AddSeconds($seconds)
    while (-not (Test-Path -LiteralPath ($base + '.done'))) {
        if ($account.Agent.HasExited) {
            Write-Host "OBSERVED: the agent of $($account.Name) has ended"
            return -1000
        }
        if ((Get-Date) -ge $deadline) {
            if (Test-Path -LiteralPath ($base + '.pid')) {
                $id = ([System.IO.File]::ReadAllText($base + '.pid')).Trim()
                $null = taskkill /T /F /PID $id 2>&1
            }
            # The agent notes the end before it takes the next request.
            $until = (Get-Date).AddSeconds(15)
            while (-not (Test-Path -LiteralPath ($base + '.done')) -and (Get-Date) -lt $until) {
                Start-Sleep -Milliseconds 100
            }
            return -1001
        }
        Start-Sleep -Milliseconds 100
    }
    if (Test-Path -LiteralPath ($base + '.err')) {
        Write-Host "OBSERVED: the agent of $($account.Name) could not start a command: $([System.IO.File]::ReadAllText($base + '.err'))"
    }
    $n = 0
    if ([int]::TryParse(([System.IO.File]::ReadAllText($base + '.done')).Trim(), [ref]$n)) { return $n }
    return -1000
}

# Runs `crabitty-session ctl args` as the account (through its agent) or
# as the runner ($null), at most $seconds; the exit code and what it wrote.
# The code is -1000 when the command could not be started and -1001 when
# it was ended at $seconds (a crash also gives a negative code: never a
# refusal).
function Invoke-Ctl($account, [string[]]$arguments, [int]$seconds = 60) {
    $script:Seq++
    $folder = if ($account) { $account.Dir } else { $Root }
    $out = Join-Path $folder "out-$($script:Seq).txt"
    $who = if ($account) { $account.Name } else { 'runner' }
    [int]$code = 0
    if ($account) {
        $line = (@((Format-Arg $Ses), 'ctl') + @($arguments | ForEach-Object { Format-Arg $_ })) -join ' '
        $code = Invoke-Line $account "$line > `"$out`" 2>&1" $seconds
    } else {
        try {
            $p = Start-As $null $Ses (@('ctl') + $arguments) $out
        } catch {
            $r = [pscustomobject]@{ Code = -1000; Out = $_.Exception.Message; Who = $who; Args = ($arguments -join ' ') }
            Write-Host "OBSERVED: $who could not run ctl $($r.Args): $(Short $r.Out)"
            return $r
        }
        if ($p.WaitForExit($seconds * 1000)) {
            $code = $p.ExitCode
        } else {
            $null = taskkill /T /F /PID $p.Id 2>&1
            $code = -1001
        }
    }
    $text = if (Test-Path -LiteralPath $out) { Get-Content -Raw -LiteralPath $out -ErrorAction SilentlyContinue } else { '' }
    $r = [pscustomobject]@{ Code = $code; Out = "$text"; Who = $who; Args = ($arguments -join ' ') }
    Write-Host "OBSERVED: $who ran ctl $($r.Args): exit $($r.Code): $(Short $r.Out)"
    return $r
}

# Invoke-Ctl again, a second apart, until `done` holds for its result or
# $seconds have passed; the last result. For a state the daemon reaches
# after a change of its configuration, which it reads on its own.
function Invoke-CtlUntil($account, [string[]]$arguments, [scriptblock]$done, [int]$seconds = 30) {
    $deadline = (Get-Date).AddSeconds($seconds)
    while ($true) {
        $r = Invoke-Ctl $account $arguments
        if ((& $done $r) -or (Get-Date) -ge $deadline) { return $r }
        Start-Sleep -Seconds 1
    }
}

# ---------------------------------------------------------------- each account
foreach ($a in @($Owner, $Guest, $Other)) {
    $agentScript = Join-Path $a.Dir 'agent.ps1'
    Set-Content -LiteralPath $agentScript -Value $AgentText -Encoding ascii
    $ready = Join-Path $a.Dir 'agent.ready'
    $agentOut = Join-Path $a.Dir 'agent-out.txt'
    try {
        $a.Agent = Start-As $a $WinPs @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', $agentScript, '-Dir', $a.Dir) $agentOut
    } catch {
        Skip-All "a program cannot be started as $($a.Name): $($_.Exception.Message)"
    }
    $deadline = (Get-Date).AddSeconds(120)
    while (-not (Test-Path -LiteralPath $ready) -and -not $a.Agent.HasExited -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 250
    }
    if (-not (Test-Path -LiteralPath $ready)) {
        $said = if (Test-Path -LiteralPath $agentOut) { Get-Content -Raw -LiteralPath $agentOut } else { '' }
        Skip-All "a program started as $($a.Name) did not answer ($(Short "$said"))"
    }
    $out = Join-Path $a.Dir 'whoami.txt'
    $code = Invoke-Line $a ((Format-Arg (Join-Path $env:SystemRoot 'System32\whoami.exe')) + " /groups /fo csv /nh > `"$out`" 2>&1") 60
    $groups = if (Test-Path -LiteralPath $out) { Get-Content -Raw -LiteralPath $out } else { '' }
    if ($code -ne 0 -or -not $groups) { Skip-All "a command run through the agent of $($a.Name) did not answer (exit $code)" }
    $lvl = if ($groups -match 'Mandatory Label\\(\w+) Mandatory Level') { $Matches[1] } else { 'unknown' }
    $admin = $groups -match 'BUILTIN\\Administrators'
    Write-Host "OBSERVED: $($a.Name) runs at integrity $lvl, in Administrators $admin"
}

# ---------------------------------------------------------------- the planted pipe
# Before the owner shares anything, share-other serves a pipe of the
# shared pipe's name that admits everyone. The owner's daemon must refuse
# to share through it; a guest must refuse it on its owner before it
# writes a byte. It runs in a logon of its own (not through the agent,
# which takes one request at a time), so that it can be ended alone.
$plantPipe = "$DirName-share-$($Owner.Sid)"
$plantLog = Join-Path $Other.Dir 'plant.log'
$plantScript = Join-Path $Other.Dir 'plant.ps1'
@"
`$ErrorActionPreference = 'Stop'
try {
    `$sec = New-Object System.IO.Pipes.PipeSecurity
    `$world = New-Object System.Security.Principal.SecurityIdentifier([System.Security.Principal.WellKnownSidType]::WorldSid, `$null)
    `$rights = [System.IO.Pipes.PipeAccessRights]'ReadWrite, Synchronize'
    `$sec.AddAccessRule((New-Object System.IO.Pipes.PipeAccessRule(`$world, `$rights, 'Allow')))
    `$me = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
    `$sec.AddAccessRule((New-Object System.IO.Pipes.PipeAccessRule(`$me, [System.IO.Pipes.PipeAccessRights]::FullControl, 'Allow')))
    `$s = New-Object System.IO.Pipes.NamedPipeServerStream('$plantPipe', [System.IO.Pipes.PipeDirection]::InOut, 1, [System.IO.Pipes.PipeTransmissionMode]::Byte, [System.IO.Pipes.PipeOptions]::None, 4096, 4096, `$sec)
    Add-Content '$plantLog' 'serving'
    `$until = (Get-Date).AddSeconds(900)
    while ((Get-Date) -lt `$until) {
        `$s.WaitForConnection()
        `$n = 0
        try { while (`$s.ReadByte() -ge 0) { `$n++ } } catch {}
        Add-Content '$plantLog' "connected bytes=`$n"
        try { `$s.Disconnect() } catch {}
    }
} catch {
    Add-Content '$plantLog' "failed: `$(`$_.Exception.Message)"
}
"@ | Set-Content -Path $plantScript -Encoding ascii
$script:Seq++
$planted = $false
$plantProc = $null
try {
    $plantProc = Start-As $Other $WinPs `
        @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', $plantScript) `
        (Join-Path $Other.Dir "plant-out-$($script:Seq).txt")
    $deadline = (Get-Date).AddSeconds(60)
    while ((Get-Date) -lt $deadline) {
        $log = if (Test-Path $plantLog) { Get-Content -Raw $plantLog } else { '' }
        if ($log -match 'serving') { $planted = $true; break }
        if ($log -match 'failed') { break }
        Start-Sleep -Milliseconds 250
    }
} catch {
    Write-Host "OBSERVED: the planted pipe could not be started: $($_.Exception.Message)"
}
$plantText = if (Test-Path $plantLog) { Get-Content -Raw $plantLog } else { '' }
Write-Host "OBSERVED: share-other serves \\.\pipe\$plantPipe`: $planted ($(Short "$plantText"))"

# ---------------------------------------------------------------- the owner
$r = Invoke-Ctl $Owner @('sessiond', '--start') 90
Check 'the owner starts its daemon' ($r.Code -eq 0) "exit $($r.Code)"
if ($r.Code -ne 0) {
    Write-Host 'SKIPPED: every later step: the owner has no daemon'
    if ($Failed.Count -gt 0) { exit 1 }
    exit 0
}
foreach ($s in @('shared', 'mine')) {
    $r = Invoke-Ctl $Owner @('new', '-d', '-s', $s)
    Check "the owner makes the session $s" ($r.Code -eq 0) "exit $($r.Code)"
}
# A group's security identifier has the form of a person's (S-1-5-21-...):
# the machine's own group None (RID 513) is one. The system says it is a
# group, so the list refuses it and nothing is written. Broken, the entry
# is saved and the group's members are let through the pipe's access list.
$machine = $Owner.Sid.Substring(0, $Owner.Sid.LastIndexOf('-'))
$group = "$machine-513"
$groupName = $null
try {
    $groupName = (New-Object System.Security.Principal.SecurityIdentifier($group)).Translate([System.Security.Principal.NTAccount]).Value
} catch {
    $groupName = $null
}
if ($groupName) {
    $r = Invoke-Ctl $Owner @('access', 'allow', $group)
    Check "access allow refuses the group $groupName by its security identifier" ($r.Code -eq 1 -and $r.Out -match "not one person's account") "exit $($r.Code): $(Short $r.Out)"
    $r = Invoke-Ctl $Owner @('access', 'ls')
    Check 'the refused group is not on the list' ($r.Code -eq 0 -and -not $r.Out.Contains($group)) (Short $r.Out)
} else {
    Write-Host "SKIPPED: the group check: $group is not known on this runner"
}
$r = Invoke-Ctl $Owner @('access', 'allow', $Guest.Name, '-t', 'shared', '--yes')
Check 'the owner lists share-guest' ($r.Code -eq 0) "exit $($r.Code)"
if ($planted) {
    $r = Invoke-CtlUntil $Owner @('access', 'ls') { param($x) $x.Out -match 'another program already holds the pipe' } 20
    Check 'access ls says another program holds the shared pipe' ($r.Out -match 'another program already holds the pipe') (Short $r.Out)
    $before = "$(Get-Content -Raw $plantLog)"
    $r = Invoke-Ctl $Guest @('ls', '--of', $Owner.Name, '--json')
    Check "share-guest's ls --of refuses the planted pipe" (Refused $r) "exit $($r.Code)"
    Start-Sleep -Seconds 2
    $after = "$(Get-Content -Raw $plantLog)"
    $new = $after.Substring([Math]::Min($before.Length, $after.Length))
    $wrote = [regex]::Matches($new, 'connected bytes=(\d+)') | Where-Object { [int]$_.Groups[1].Value -gt 0 }
    Check 'share-guest wrote nothing to the planted pipe' (-not $wrote) "planted pipe saw: $(Short $new)"
    # The planted pipe goes (its process tree alone: share-other's agent
    # stays for its own step); the owner shares again.
    if ($plantProc) { $null = taskkill /T /F /PID $plantProc.Id 2>&1 }
    Start-Sleep -Seconds 1
    $null = Invoke-Ctl $Owner @('access', 'deny', $Guest.Name)
    $r = Invoke-Ctl $Owner @('access', 'allow', $Guest.Name, '-t', 'shared', '--yes')
    Check 'the owner lists share-guest again' ($r.Code -eq 0) "exit $($r.Code)"
} else {
    Write-Host 'SKIPPED: the planted pipe checks: share-other could not serve the pipe'
    if ($plantProc) { $null = taskkill /T /F /PID $plantProc.Id 2>&1 }
}
# The daemon tries the pipe again on its own every few seconds.
$r = Invoke-CtlUntil $Owner @('access', 'ls') { param($x) $x.Code -eq 0 -and $x.Out -match 'Shared pipe: listening' } 30
Check 'access ls says the shared pipe listens and nothing else holds it' ($r.Code -eq 0 -and $r.Out -match 'Shared pipe: listening' -and $r.Out -notmatch 'another program|not working') (Short $r.Out)

# ---------------------------------------------------------------- the listed guest
$r = Invoke-CtlUntil $Guest @('ls', '--of', $Owner.Name, '--json') { param($x) $x.Code -eq 0 } 30
Check "share-guest's ls --of lists the shared session and not the other" ($r.Code -eq 0 -and $r.Out -match '"shared"' -and $r.Out -notmatch '"mine"') "exit $($r.Code)"
$r = Invoke-Ctl $Guest @('capture', '--of', $Owner.Name, '-t', 'shared')
Check "share-guest's capture --of reads the shared session" ($r.Code -eq 0) "exit $($r.Code)"
$r = Invoke-Ctl $Guest @('capture', '--of', $Owner.Name, '-t', 'mine')
Check "share-guest's capture --of of a session outside its list is refused" (Refused $r) "exit $($r.Code)"
$r = Invoke-Ctl $Guest @('send', '--of', $Owner.Name, '-t', 'shared', '--', 'x')
Check "share-guest's send --of is refused (read-only)" (Refused $r) "exit $($r.Code)"
# Without a console attach has nothing to show; what it says is printed.
$null = Invoke-Ctl $Guest @('attach', '--of', $Owner.Name, '-t', 'shared') 20

# ---------------------------------------------------------------- the account on no list
$r = Invoke-Ctl $Other @('ls', '--of', $Owner.Name, '--json')
Check "share-other's ls --of is refused" (Refused $r) "exit $($r.Code)"

# ---------------------------------------------------------------- the administrator
$r = Invoke-Ctl $null @('ls', '--users', '--json')
$want = '"uid":null,"sid":"' + $Owner.Sid + '","state":"answered"'
Check "the administrator's ls --users lists share-owner's daemon by its SID" ($r.Code -eq 0 -and $r.Out.Contains($want) -and $r.Out -match '"shared"') "exit $($r.Code)"
$r = Invoke-Ctl $null @('send', '--of', $Owner.Name, '-t', 'shared', '--enter', '--', 'echo two-accounts-from-admin')
Check "the administrator's send --of types into share-owner's session" ($r.Code -eq 0) "exit $($r.Code)"
# The session's shell may still be starting (the account's first PowerShell):
# typed keys wait in its input until it reads them.
$seen = $false
$deadline = (Get-Date).AddSeconds(60)
while ((Get-Date) -lt $deadline) {
    $r = Invoke-Ctl $null @('capture', '--of', $Owner.Name, '-t', 'shared')
    if ($r.Code -eq 0 -and $r.Out -match 'two-accounts-from-admin') { $seen = $true; break }
    Start-Sleep -Seconds 1
}
Check "the administrator's capture --of shows what it typed" $seen "exit $($r.Code)"

# ---------------------------------------------------------------- the end
$r = Invoke-Ctl $Owner @('kill-server', '-y')
Check 'the owner stops its daemon' ($r.Code -eq 0) "exit $($r.Code)"

if ($Failed.Count -gt 0) {
    $Failed | ForEach-Object { Write-Host "::error::two accounts: $_" }
    exit 1
}
Write-Host 'two-accounts: every check as expected'
exit 0
