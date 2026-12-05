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
# `capture --of`). Each account's command runs through
# CreateProcessWithLogonW (.NET's Process with a user name and password,
# the account's own profile and environment), never a scheduled task.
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
    # Every process of the accounts (their daemons, panes, pane hosts).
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
New-Item -ItemType Directory -Force $BinDir | Out-Null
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
    $Acct[$n] = [pscustomobject]@{ Name = $n; Secure = $secure; Dir = $dir; Sid = (Get-Sid $n) }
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
        # The environment is left alone, so the account gets the one of
        # its own profile (its APPDATA, LOCALAPPDATA, TEMP).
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

# Runs `crabitty-session ctl args` as the account (or the runner), at most
# $seconds; the exit code and what it wrote. The code is -1000 when the
# command could not be started and -1001 when it was ended at $seconds (a
# crash also gives a negative code: never a refusal).
function Invoke-Ctl($account, [string[]]$arguments, [int]$seconds = 60) {
    $script:Seq++
    $folder = if ($account) { $account.Dir } else { $Root }
    $out = Join-Path $folder "out-$($script:Seq).txt"
    $who = if ($account) { $account.Name } else { 'runner' }
    try {
        $p = Start-As $account $Ses (@('ctl') + $arguments) $out
    } catch {
        $r = [pscustomobject]@{ Code = -1000; Out = $_.Exception.Message; Who = $who; Args = ($arguments -join ' ') }
        Write-Host "OBSERVED: $who could not run ctl $($r.Args): $(Short $r.Out)"
        return $r
    }
    [int]$code = 0
    if ($p.WaitForExit($seconds * 1000)) {
        $code = $p.ExitCode
    } else {
        $null = taskkill /T /F /PID $p.Id 2>&1
        $code = -1001
    }
    $text = if (Test-Path $out) { Get-Content -Raw $out -ErrorAction SilentlyContinue } else { '' }
    $r = [pscustomobject]@{ Code = $code; Out = "$text"; Who = $who; Args = ($arguments -join ' ') }
    Write-Host "OBSERVED: $who ran ctl $($r.Args): exit $($r.Code): $(Short $r.Out)"
    return $r
}

# ---------------------------------------------------------------- each account
foreach ($a in @($Owner, $Guest, $Other)) {
    $script:Seq++
    $out = Join-Path $a.Dir "whoami-$($script:Seq).txt"
    try {
        $p = Start-As $a (Join-Path $env:SystemRoot 'System32\whoami.exe') @('/groups', '/fo', 'csv', '/nh') $out
        $done = $p.WaitForExit(60000)
    } catch {
        Skip-All "a program cannot be started as $($a.Name): $($_.Exception.Message)"
    }
    $groups = if (Test-Path $out) { Get-Content -Raw $out } else { '' }
    if (-not $done -or -not $groups) { Skip-All "a program started as $($a.Name) did not answer" }
    $lvl = if ($groups -match 'Mandatory Label\\(\w+) Mandatory Level') { $Matches[1] } else { 'unknown' }
    $admin = $groups -match 'BUILTIN\\Administrators'
    Write-Host "OBSERVED: $($a.Name) runs at integrity $lvl, in Administrators $admin"
}

# ---------------------------------------------------------------- the planted pipe
# Before the owner shares anything, share-other serves a pipe of the
# shared pipe's name that admits everyone. The owner's daemon must refuse
# to share through it; a guest must refuse it on its owner before it
# writes a byte.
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
"@ | Set-Content -Path $plantScript -Encoding UTF8
$script:Seq++
$planted = $false
try {
    $null = Start-As $Other (Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe') `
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
Write-Host "OBSERVED: share-other serves \\.\pipe\$plantPipe`: $planted ($(Short $plantText))"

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
$r = Invoke-Ctl $Owner @('access', 'allow', $Guest.Name, '-t', 'shared', '--yes')
Check 'the owner lists share-guest' ($r.Code -eq 0) "exit $($r.Code)"
if ($planted) {
    $r = Invoke-Ctl $Owner @('access', 'ls')
    Check 'access ls says another program holds the shared pipe' ($r.Out -match 'another program already holds the pipe') (Short $r.Out)
    $before = (Get-Content -Raw $plantLog)
    $r = Invoke-Ctl $Guest @('ls', '--of', $Owner.Name, '--json')
    Check "share-guest's ls --of refuses the planted pipe" (Refused $r) "exit $($r.Code)"
    Start-Sleep -Seconds 2
    $after = (Get-Content -Raw $plantLog)
    $new = $after.Substring([Math]::Min($before.Length, $after.Length))
    $wrote = [regex]::Matches($new, 'connected bytes=(\d+)') | Where-Object { [int]$_.Groups[1].Value -gt 0 }
    Check 'share-guest wrote nothing to the planted pipe' (-not $wrote) "planted pipe saw: $(Short $new)"
    # The planted pipe goes; the owner shares again.
    Get-Process -IncludeUserName -ErrorAction SilentlyContinue |
        Where-Object { $_.UserName -and ($_.UserName -split '\\')[-1] -eq $Other.Name } |
        ForEach-Object { Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Seconds 1
    $null = Invoke-Ctl $Owner @('access', 'deny', $Guest.Name)
    $r = Invoke-Ctl $Owner @('access', 'allow', $Guest.Name, '-t', 'shared', '--yes')
    Check 'the owner lists share-guest again' ($r.Code -eq 0) "exit $($r.Code)"
} else {
    Write-Host 'SKIPPED: the planted pipe checks: share-other could not serve the pipe'
}
$r = Invoke-Ctl $Owner @('access', 'ls')
Check 'access ls says nothing holds the shared pipe now' ($r.Code -eq 0 -and $r.Out -notmatch 'another program|not working') (Short $r.Out)

# ---------------------------------------------------------------- the listed guest
$r = Invoke-Ctl $Guest @('ls', '--of', $Owner.Name, '--json')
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
$seen = $false
$deadline = (Get-Date).AddSeconds(20)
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
