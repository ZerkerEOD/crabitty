<#
.SYNOPSIS
Checks the Windows package on a real Windows: what it installs, updates
and removes, its version information and icon, and the signing step.

.DESCRIPTION
Run by .github/workflows/windows-package.yml, as the runner's account or,
through scripts\windows\as-ordinary-account.ps1, as an ordinary account.
Every check prints an OBSERVED line with what it saw; a failed check also
prints an ::error:: line, and the script exits 1 at the end if any failed.
Every program it starts is bounded in time; a hang is ended and reported.

Parts (-Part):
  msi-cycle       install -PreviousMsi for this account, check it, start a
                  session and the Repositories screen, install -Msi over them
                  (both must survive),
                  turn starting at login on, uninstall, check that the
                  files, the PATH entry and the start-at-login entry are gone
  zip-cycle       unzip -Zip, run its install.ps1 with Windows PowerShell,
                  check it, install the same build again over running programs
                  (they must go on, and the install must be whole), check that
                  an install that cannot be done changes nothing, run the
                  installed uninstall.ps1, check it is gone
  resources       version information, icon and manifest of every program
                  in -Folder
  throwaway-sign  scripts\windows\sign.ps1 on a copy of -Folder with a
                  certificate made for this run only
#>
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('msi-cycle', 'zip-cycle', 'resources', 'throwaway-sign')]
    [string]$Part,
    [string]$Msi = '',
    [string]$PreviousMsi = '',
    [string]$Zip = '',
    [string]$Folder = '',
    [string]$Log = ''
)
$ErrorActionPreference = 'Stop'
# A program's exit code is looked at where it matters; it never stops the
# script by itself (whatever this PowerShell's default for it is).
$PSNativeCommandUseErrorActionPreference = $false
Set-StrictMode -Version 3
if ($Log -ne '') { Start-Transcript -LiteralPath $Log -Force | Out-Null }

# Which account this is and where its folders are: started as another
# account, the script must find that account's own folders in its
# environment (the script that starts it sees to that).
$Me = [Security.Principal.WindowsIdentity]::GetCurrent().Name.Split([char]92)[-1]
Write-Host "OBSERVED: running as $Me; USERNAME $env:USERNAME, USERPROFILE $env:USERPROFILE, LOCALAPPDATA $env:LOCALAPPDATA, TEMP $env:TEMP"
if ($env:USERNAME -ne $Me) {
    Write-Host "::error::the environment is another account's ($env:USERNAME, not $Me): nothing below would test this account"
    exit 1
}
if ($Folder -ne '') { $Folder = (Resolve-Path -LiteralPath $Folder).Path }

# Names from the brand crate; a test of crates/winres keeps them in step.
$ProductName = 'Crabitty'
$AppId = 'io.zerkersec.Crabitty'
# The name of the start-at-login value: the application id and the daemon's
# name, as `sessiond --at-login on` writes it.
$RunName = "$AppId.sessiond"
$Binary = 'crabitty'
$HelperBinary = 'crab'
$SessionBinary = 'crabitty-session'
$PaneHostBinary = 'crabitty-pane-host'
$PluginToolBinary = 'crabitty-plugin'
$ShownVersion = '0.0.0'
# Every bundled plugin, by the id in its plugin.toml.
$BundledPlugins = @(
    'io.zerkersec.agents',
    'io.zerkersec.agents-ui',
    'io.zerkersec.audit-log',
    'io.zerkersec.layouts',
    'io.zerkersec.notify-channels',
    'io.zerkersec.repositories',
    'io.zerkersec.ssh-manager'
)
$ScreenProgram = 'plugins\io.zerkersec.repositories\bin\repositories.exe'

$Failures = New-Object System.Collections.Generic.List[string]
function Fail([string]$message) {
    Write-Host "::error::$message"
    $Failures.Add($message)
}
function Observe([string]$message) { Write-Host "OBSERVED: $message" }

$Work = Join-Path ([IO.Path]::GetTempPath()) ("pkgcheck-" + [Guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory -Force -Path $Work | Out-Null
$InstallDir = Join-Path $env:LOCALAPPDATA "Programs\$ProductName"
$RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$Shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) "$ProductName.lnk"
Observe "account $([Security.Principal.WindowsIdentity]::GetCurrent().Name), install folder $InstallDir"

# Runs a program with its output in files (a daemon it starts may keep the
# handles), at most $seconds.
function Invoke-Bounded([string]$file, [string[]]$arguments, [int]$seconds, [string]$name) {
    $out = Join-Path $Work "$name.out.txt"
    $err = Join-Path $Work "$name.err.txt"
    $p = Start-Process -FilePath $file -ArgumentList $arguments -PassThru -NoNewWindow `
        -RedirectStandardOutput $out -RedirectStandardError $err
    $null = $p.Handle
    $code = 'timeout'
    if ($p.WaitForExit($seconds * 1000)) {
        $p.WaitForExit()
        $code = $p.ExitCode
    } else {
        Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
    }
    $o = if (Test-Path -LiteralPath $out) { (Get-Content -Raw -LiteralPath $out) } else { '' }
    $e = if (Test-Path -LiteralPath $err) { (Get-Content -Raw -LiteralPath $err) } else { '' }
    if ($null -eq $o) { $o = '' }
    if ($null -eq $e) { $e = '' }
    return [pscustomobject]@{ Code = $code; Out = $o.Trim(); Err = $e.Trim() }
}

# Windows PowerShell running `file`, at most $seconds. It gets the module
# path of Windows PowerShell: the one in this process's environment is
# PowerShell 7's, whose own modules come first on it and do not load in
# Windows PowerShell, and a child started this way inherits it.
function Invoke-WindowsPowerShell([string]$file, [int]$seconds, [string]$name) {
    $shell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $saved = $env:PSModulePath
    $env:PSModulePath = [Environment]::GetEnvironmentVariable('PSModulePath', 'Machine')
    try {
        return Invoke-Bounded $shell @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $file) $seconds $name
    } finally {
        $env:PSModulePath = $saved
    }
}

function Invoke-Msiexec([string[]]$arguments, [string]$name) {
    $log = Join-Path $Work "$name.log"
    $r = Invoke-Bounded 'msiexec.exe' ($arguments + @('/qn', '/norestart', '/l*v', "`"$log`"")) 900 $name
    Observe "msiexec ${name}: exit $($r.Code)"
    if ($r.Code -ne 0 -and $r.Code -ne 3010) {
        if (Test-Path -LiteralPath $log) {
            # The lines around the first failing action, and the end of the log.
            Get-Content -LiteralPath $log | Select-String -Pattern 'Return value 3|Error \d{4}|1625|policy' |
                Select-Object -First 20 | ForEach-Object { Write-Host "msi log: $($_.Line)" }
            Get-Content -LiteralPath $log -Tail 15 | ForEach-Object { Write-Host "msi log: $_" }
        }
    } elseif ($r.Code -eq 3010) {
        Observe "msiexec $name asks for a restart (a file in use is replaced then)"
    }
    return $r.Code
}

function Get-UserPath {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment')
    try { return [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames) }
    finally { $key.Close() }
}
function Test-OnUserPath([string]$dir) {
    foreach ($e in ((Get-UserPath) -split ';')) {
        if ($e.TrimEnd('\') -ieq $dir.TrimEnd('\')) { return $true }
    }
    return $false
}
# PATH as a new console would see it.
function Update-ProcessPath {
    $env:Path = [Environment]::GetEnvironmentVariable('Path', 'User') + ';' + [Environment]::GetEnvironmentVariable('Path', 'Machine')
}

function Get-BuildFolders([string]$dir) {
    if (-not (Test-Path -LiteralPath $dir)) { return @() }
    return @(Get-ChildItem -LiteralPath $dir -Directory | Where-Object {
            Test-Path -LiteralPath (Join-Path $_.FullName "$SessionBinary.exe")
        } | ForEach-Object { $_.Name })
}

# What an install must have put in place; returns the build id found
# (other than $older, a build an update replaced whose folder may stay
# until the next restart).
function Test-Installed([string]$what, [string]$older = '') {
    foreach ($f in @("$Binary.exe", "$Binary.com", "$HelperBinary.exe")) {
        if (-not (Test-Path -LiteralPath (Join-Path $InstallDir $f))) { Fail "${what}: $f is missing" }
    }
    $builds = @(Get-BuildFolders $InstallDir)
    Observe "${what}: build folders $($builds -join ', ')"
    $id = ''
    if ($builds.Count -lt 1) {
        Fail "${what}: no build folder"
    } else {
        # Only the older build's folder: an update that brought none (the
        # caller says so); its folder is checked all the same.
        $newer = @($builds | Where-Object { $_ -ne $older })
        $id = if ($newer.Count -gt 0) { $newer[-1] } else { $builds[-1] }
        $build = Join-Path $InstallDir $id
        foreach ($f in @("$PaneHostBinary.exe", "$PluginToolBinary.exe")) {
            if (-not (Test-Path -LiteralPath (Join-Path $build $f))) { Fail "${what}: $id\$f is missing" }
        }
        $plugins = @(Get-ChildItem -LiteralPath (Join-Path $build 'plugins') -Directory -ErrorAction SilentlyContinue |
                Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'plugin.toml') })
        Observe "${what}: bundled plugins $(($plugins | ForEach-Object { $_.Name }) -join ', ')"
        $ids = @($plugins | ForEach-Object { $_.Name })
        foreach ($missing in @($BundledPlugins | Where-Object { $ids -notcontains $_ })) { Fail "${what}: the bundled plugin $missing is missing" }
        foreach ($extra in @($ids | Where-Object { $BundledPlugins -notcontains $_ })) { Fail "${what}: a bundled plugin nobody expects: $extra" }
        if (-not (Test-Path -LiteralPath (Join-Path $build $ScreenProgram))) { Fail "${what}: $id\$ScreenProgram is missing" }
    }
    if (Test-OnUserPath $InstallDir) { Observe "${what}: the install folder is on the account's PATH" }
    else { Fail "${what}: the install folder is not on the account's PATH" }
    if (Test-Path -LiteralPath $Shortcut) {
        $lnk = (New-Object -ComObject WScript.Shell).CreateShortcut($Shortcut)
        Observe "${what}: Start menu entry points to $($lnk.TargetPath)"
        if ($lnk.TargetPath -ine (Join-Path $InstallDir "$Binary.exe")) { Fail "${what}: the Start menu entry points elsewhere" }
    } else {
        Fail "${what}: no Start menu entry at $Shortcut"
    }
    Update-ProcessPath
    foreach ($pair in @(@($Binary, "$Binary.com"), @($HelperBinary, "$HelperBinary.exe"))) {
        $cmd = Get-Command $pair[0] -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        $found = if ($cmd) { $cmd.Source } else { 'nothing' }
        Observe "${what}: Get-Command $($pair[0]) finds $found"
        if (-not $cmd -or $cmd.Source -ine (Join-Path $InstallDir $pair[1])) { Fail "${what}: Get-Command $($pair[0]) does not find $($pair[1]) in the install folder" }
    }
    $aumid = Get-ItemProperty -LiteralPath "HKCU:\Software\Classes\AppUserModelId\$AppId" -Name DisplayName -ErrorAction SilentlyContinue
    if ($aumid) { Observe "${what}: application id registered as $($aumid.DisplayName)" } else { Fail "${what}: application id not registered" }
    return $id
}

# The files still listed under the install folder. A function's result is
# unrolled, so one that finds nothing gives nothing: callers wrap the call
# in @( ) to count it.
function Get-LeftFiles {
    if (-not (Test-Path -LiteralPath $InstallDir)) { return }
    Get-ChildItem -LiteralPath $InstallDir -Recurse -File -ErrorAction SilentlyContinue | ForEach-Object { $_.FullName }
}

function Test-Removed([string]$what, [string]$log = '') {
    # A file that was deleted while another program still had it open (a
    # scanner, or the system's own cache of a program that has just ended)
    # stays listed until that program lets go; a run on desktop Windows
    # showed the launcher still listed right after the uninstall. So what
    # is left is looked at for up to 30 seconds, and what the installer's
    # log says about it is printed. Whatever is still there then, a file or
    # the folder itself, is a failure.
    $left = @(Get-LeftFiles)
    if ($left.Count -gt 0) {
        Observe "${what}: still listed at once: $($left -join ', ')"
        if ($log -ne '' -and (Test-Path -LiteralPath $log)) {
            $names = @($left | ForEach-Object { [IO.Path]::GetFileName($_) } | Sort-Object -Unique)
            $lines = @(Get-Content -LiteralPath $log | Where-Object {
                    $line = $_
                    ($line -match 'in use|1903|reboot|Reboot|RestartManager') -or (@($names | Where-Object { $line -like "*$_*" }).Count -gt 0)
                } | Select-Object -First 30)
            foreach ($l in $lines) { Observe "${what}: log: $($l.Trim())" }
        }
        $t = [Diagnostics.Stopwatch]::StartNew()
        while ($left.Count -gt 0 -and $t.Elapsed.TotalSeconds -lt 30) {
            Start-Sleep -Milliseconds 500
            $left = @(Get-LeftFiles)
        }
        Observe "${what}: after $([int]$t.Elapsed.TotalMilliseconds) ms: $($left.Count) files listed"
    }
    if ($left.Count -gt 0) { Fail "${what}: files left: $($left -join ', ')" }
    elseif (Test-Path -LiteralPath $InstallDir) { Fail "${what}: the install folder is left (empty): $InstallDir" }
    else { Observe "${what}: the install folder is gone" }
    if (Test-OnUserPath $InstallDir) { Fail "${what}: the install folder is still on the account's PATH" }
    else { Observe "${what}: PATH entry gone" }
    if (Test-Path -LiteralPath $Shortcut) { Fail "${what}: the Start menu entry is still there" }
    $run = Get-ItemProperty -LiteralPath $RunKey -Name $RunName -ErrorAction SilentlyContinue
    if ($run) { Fail "${what}: the start-at-login entry is still there: $($run.$RunName)" }
    else { Observe "${what}: start-at-login entry gone" }
    # The removal stops the daemon with a request that is answered before
    # the daemon's process has ended: the daemon then ends its sessions and
    # waits for its connections' threads. A run showed the daemon still
    # listed right after the uninstall. So, as for the files, what still
    # runs is looked at for up to 30 seconds; a daemon that runs then was
    # not stopped, and that is a failure.
    $running = {
        @(Get-Process -Name $SessionBinary, $PaneHostBinary -ErrorAction SilentlyContinue | Where-Object {
                $_.Path -and $_.Path.StartsWith($InstallDir, [StringComparison]::OrdinalIgnoreCase)
            })
    }
    $left = @(& $running)
    if ($left.Count -gt 0) {
        Observe "${what}: still running at once: $(($left | ForEach-Object { "$($_.Name) $($_.Id)" }) -join ', ')"
        $t = [Diagnostics.Stopwatch]::StartNew()
        while ($left.Count -gt 0 -and $t.Elapsed.TotalSeconds -lt 30) {
            Start-Sleep -Milliseconds 250
            $left = @(& $running)
        }
        Observe "${what}: after $([int]$t.Elapsed.TotalMilliseconds) ms: $($left.Count) still running"
    }
    if ($left.Count -gt 0) { Fail "${what}: still running from the install folder: $(($left | ForEach-Object { "$($_.Name) $($_.Id)" }) -join ', ')" }
    else { Observe "${what}: nothing runs from the install folder" }
}

function Get-SessionPids([string]$console, [string]$name) {
    $r = Invoke-Bounded $console @('ls', '--json', '--panes') 30 'ls'
    if ($r.Code -ne 0 -or $r.Out -notmatch ('"name":"' + [regex]::Escape($name) + '"')) {
        return [pscustomobject]@{ Listed = $false; Pids = @(); Text = "exit $($r.Code): $($r.Out) $($r.Err)" }
    }
    $pids = @([regex]::Matches($r.Out, '"pid":(\d+)') | ForEach-Object { [int]$_.Groups[1].Value } | Sort-Object -Unique)
    return [pscustomobject]@{ Listed = $true; Pids = $pids; Text = $r.Out }
}

function Wait-Session([string]$console, [string]$name, [int]$seconds) {
    $deadline = (Get-Date).AddSeconds($seconds)
    do {
        $s = Get-SessionPids $console $name
        if ($s.Listed) { return $s }
        Start-Sleep -Milliseconds 500
    } while ((Get-Date) -lt $deadline)
    return $s
}

function Invoke-MsiCycle {
    if (-not (Test-Path -LiteralPath $Msi) -or -not (Test-Path -LiteralPath $PreviousMsi)) { Fail 'msi-cycle needs -Msi and -PreviousMsi'; return }
    if (Test-Path -LiteralPath (Join-Path $InstallDir "$Binary.exe")) { Fail "msi-cycle: $InstallDir is not empty before the install" }

    $code = Invoke-Msiexec @('/i', "`"$PreviousMsi`"") 'install-previous'
    if ($code -ne 0 -and $code -ne 3010) {
        Fail "the previous package did not install (exit $code)"
        if ($code -eq 1625) { Observe 'this account may not install packages on this system (policy, 1625)' }
        return
    }
    $previous = Test-Installed 'after the first install'
    $console = Join-Path $InstallDir "$Binary.com"

    # A session whose program keeps running.
    $session = 'pkgcheck'
    $r = Invoke-Bounded $console @('new', '-d', '-s', $session, '--', 'ping', '-t', '127.0.0.1') 60 'new'
    Observe "new -d: exit $($r.Code) $($r.Out) $($r.Err)"
    $before = Wait-Session $console $session 30
    Observe "session before the update: listed $($before.Listed), pane processes $($before.Pids -join ', ')"
    if (-not $before.Listed) { Fail "no session was listed before the update: $($before.Text)" }
    # The Repositories screen, open in a pane through the update: a running
    # program's file cannot be written over on Windows. The update puts the
    # new build in a folder of its own, so it must neither fail nor end the
    # screen, and the new build's program must be there afterwards.
    $screenPids = @()
    $oldScreen = Join-Path (Join-Path $InstallDir $previous) $ScreenProgram
    $screenSession = 'pkgscreen'
    if (Test-Path -LiteralPath $oldScreen) {
        $r = Invoke-Bounded $console @('new', '-d', '-s', $screenSession, '--', "`"$oldScreen`"", 'screen') 60 'new-screen'
        Observe "new -d with the Repositories screen: exit $($r.Code) $($r.Out) $($r.Err)"
        $deadline = (Get-Date).AddSeconds(30)
        do {
            Start-Sleep -Milliseconds 500
            $screenPids = @(Get-Process -Name 'repositories' -ErrorAction SilentlyContinue | Where-Object { $_.Path -ieq $oldScreen } | ForEach-Object { $_.Id } | Sort-Object)
        } while ($screenPids.Count -lt 2 -and (Get-Date) -lt $deadline)
        # Two processes: the screen and the one that guards its terminal.
        Observe "the Repositories screen before the update: processes $($screenPids -join ', ')"
        # The list to compare with now holds this pane too.
        $before = Wait-Session $console $screenSession 30
        Observe "both sessions before the update: listed $($before.Listed), pane processes $($before.Pids -join ', ')"
        if ($screenPids.Count -ne 2) { Fail "$($screenPids.Count) processes of the Repositories screen ran before the update, not two" }
    }
    # The daemon before the update, with a handle of each process kept: its
    # id then names no other process, and its end can be waited for.
    $oldDaemons = @(Get-Process -Name $SessionBinary -ErrorAction SilentlyContinue)
    foreach ($d in $oldDaemons) { $null = $d.Handle }
    $oldIds = @($oldDaemons | ForEach-Object { $_.Id })
    Observe "daemon before the update: $(($oldDaemons | ForEach-Object { "$($_.Id) $($_.Path)" }) -join '; ')"
    if ($before.Listed -and $oldDaemons.Count -ne 1) { Fail "$($oldDaemons.Count) daemons ran before the update, not one" }

    $code = Invoke-Msiexec @('/i', "`"$Msi`"") 'update'
    if ($code -ne 0 -and $code -ne 3010) { Fail "the update did not install (exit $code)"; return }
    $current = Test-Installed 'after the update' $previous
    if ($current -eq $previous) { Fail "the update did not bring a new build folder ($current)" }
    $folders = @(Get-BuildFolders $InstallDir)
    if ($folders -contains $previous) { Observe "the previous build folder $previous is still there (in use until the next restart)" }
    else { Observe "the previous build folder $previous is gone" }
    # What the installer did with its action that hands the daemon over
    # (its exit code is ignored by the package, so the log is where a
    # failure shows).
    $updateLog = Join-Path $Work 'update.log'
    $actionLines = @()
    if (Test-Path -LiteralPath $updateLog) {
        $actionLines = @(Get-Content -LiteralPath $updateLog | Select-String -SimpleMatch 'UpgradeDaemon' | ForEach-Object { $_.Line.Trim() })
    }
    foreach ($l in $actionLines) { Observe "update log: $l" }
    if ($before.Listed) {
        # The log names the action more than once: the removal of the
        # previous version inside the update skips it (its condition is
        # false there; a run showed that line beside the one that did the
        # action), and the new version's own sequence does it. What must
        # be there is the line that does it and its ending with value 1.
        if ($actionLines.Count -eq 0) { Fail 'the update log does not mention the action that hands the daemon over' }
        elseif (@($actionLines | Where-Object { $_ -like '*Doing action: UpgradeDaemon*' }).Count -eq 0) { Fail 'the update did not do the action that hands the daemon over' }
        elseif (@($actionLines | Where-Object { $_ -like '*Action ended*UpgradeDaemon. Return value 1.*' }).Count -eq 0) { Fail 'the action that hands the daemon over did not end with value 1' }
    }

    if ($before.Listed) {
        $after = Wait-Session $console $session 60
        Observe "session after the update: listed $($after.Listed), pane processes $($after.Pids -join ', ')"
        if (-not $after.Listed) { Fail "the session did not survive the update: $($after.Text)" }
        elseif (($after.Pids -join ',') -ne ($before.Pids -join ',')) { Fail 'the session survived with other pane processes than before' }
        # A kept session is also what a failed hand-over looks like (the
        # old daemon then goes on serving it): the old daemon must have
        # ended, and the one daemon left must be another process, started
        # from the new build folder.
        foreach ($old in $oldDaemons) {
            if ($old.WaitForExit(30000)) { Observe "the daemon of the previous build ($($old.Id)) has ended" }
            else { Fail "the daemon of the previous build ($($old.Id)) still runs: the update did not hand it over" }
        }
        $newBuild = (Join-Path $InstallDir $current) + '\'
        $daemons = @(Get-Process -Name $SessionBinary -ErrorAction SilentlyContinue)
        Observe "daemon after the update: $(($daemons | ForEach-Object { "$($_.Id) $($_.Path)" }) -join '; ')"
        if ($daemons.Count -ne 1) { Fail "$($daemons.Count) daemons run after the update, not one" }
        foreach ($d in $daemons) {
            if ($oldIds -contains $d.Id) { Fail "the daemon after the update is the process of before ($($d.Id))" }
            if (-not $d.Path -or -not $d.Path.StartsWith($newBuild, [StringComparison]::OrdinalIgnoreCase)) {
                Fail "daemon $($d.Id) does not run from the new build folder ${current}: $($d.Path)"
            } else {
                Observe "the session is served by daemon $($d.Id) of the new build $current"
            }
        }
    }

    if ($screenPids.Count -gt 0) {
        $now = @(Get-Process -Name 'repositories' -ErrorAction SilentlyContinue | Where-Object { $screenPids -contains $_.Id } | ForEach-Object { "$($_.Id) $($_.Path)" })
        Observe "the Repositories screen after the update: $($now -join '; ')"
        Observe "its old program is still listed: $(Test-Path -LiteralPath $oldScreen)"
        Observe "the old build's session program, with which that screen opens tabs, is still listed: $(Test-Path -LiteralPath (Join-Path (Join-Path $InstallDir $previous) "$SessionBinary.exe"))"
        if ($now.Count -ne $screenPids.Count) { Fail 'the update ended the Repositories screen' }
        $r = Invoke-Bounded $console @('capture', '-t', "=$screenSession") 30 'capture-screen'
        Observe "what it shows: exit $($r.Code) $($r.Out)"
        if ($r.Code -ne 0 -or $r.Out -notmatch 'repositories') { Fail 'the Repositories screen is not in its pane after the update' }
        # Leaving it ends its pane, and with it its session.
        $r = Invoke-Bounded $console @('kill', '-t', "=$screenSession", '-y') 30 'kill-screen'
        Observe "the screen's session ended: exit $($r.Code) $($r.Err)"
    }

    $r = Invoke-Bounded $console @('sessiond', '--at-login', 'on') 30 'at-login-on'
    Observe "sessiond --at-login on: exit $($r.Code) $($r.Out) $($r.Err)"
    $run = Get-ItemProperty -LiteralPath $RunKey -Name $RunName -ErrorAction SilentlyContinue
    if ($run) { Observe "start-at-login entry: $($run.$RunName)" } else { Fail 'sessiond --at-login on left no start-at-login entry' }

    $code = Invoke-Msiexec @('/x', "`"$Msi`"") 'uninstall'
    if ($code -ne 0 -and $code -ne 3010) { Fail "the uninstall failed (exit $code)" }
    Test-Removed 'after the uninstall' (Join-Path $Work 'uninstall.log')
    $aumid = Test-Path -LiteralPath "HKCU:\Software\Classes\AppUserModelId\$AppId"
    Observe "after the uninstall: application id key present $aumid"
}

# Every file of the package in $top must be installed as it is, and nothing
# half done may be left beside it.
function Test-Whole([string]$what, [string]$top) {
    $wrong = @()
    $count = 0
    foreach ($f in Get-ChildItem -LiteralPath $top -Recurse -File) {
        $count++
        $rel = $f.FullName.Substring($top.TrimEnd('\').Length + 1)
        $there = Join-Path $InstallDir $rel
        if (-not (Test-Path -LiteralPath $there)) { $wrong += "$rel is missing" }
        elseif ((Get-FileHash -LiteralPath $there).Hash -ne (Get-FileHash -LiteralPath $f.FullName).Hash) { $wrong += "$rel differs" }
    }
    $new = @(Get-ChildItem -LiteralPath $InstallDir -Recurse -File -Filter '*.new-*' | ForEach-Object { $_.Name })
    $aside = @(Get-ChildItem -LiteralPath $InstallDir -Recurse -File -Filter '*.old-*' | ForEach-Object { $_.Name })
    Observe "${what}: $count files of the package compared, $($wrong.Count) wrong; moved aside and in use: $($aside -join ', ')"
    if ($count -eq 0) { Fail "${what}: the package has no files" }
    if ($wrong.Count -gt 0) { Fail "${what}: $($wrong -join '; ')" }
    if ($new.Count -gt 0) { Fail "${what}: copies were left: $($new -join ', ')" }
}

# install.ps1 of $top once more, while programs of the installed build
# $build run: as it is, with changed files, and with a file it cannot
# replace.
function Test-InstallAgain([string]$top, [string]$build) {
    $console = Join-Path $InstallDir "$Binary.com"
    $screen = Join-Path (Join-Path $InstallDir $build) $ScreenProgram
    $r = Invoke-Bounded $console @('new', '-d', '-s', 'pkgping', '--', 'ping', '-t', '127.0.0.1') 60 'again-ping'
    Observe "new -d with ping: exit $($r.Code) $($r.Out) $($r.Err)"
    $r = Invoke-Bounded $console @('new', '-d', '-s', 'pkgscreen', '--', "`"$screen`"", 'screen') 60 'again-screen'
    Observe "new -d with the Repositories screen: exit $($r.Code) $($r.Out) $($r.Err)"
    $screens = {
        @(Get-Process -Name 'repositories' -ErrorAction SilentlyContinue | Where-Object { $_.Path -and $_.Path.StartsWith($InstallDir, [StringComparison]::OrdinalIgnoreCase) } | ForEach-Object { $_.Id } | Sort-Object)
    }
    $deadline = (Get-Date).AddSeconds(30)
    do {
        Start-Sleep -Milliseconds 500
        $screenPids = @(& $screens)
    } while ($screenPids.Count -lt 2 -and (Get-Date) -lt $deadline)
    $before = Wait-Session $console 'pkgscreen' 30
    Observe "before installing again: pane processes $($before.Pids -join ', '), the screen's $($screenPids -join ', ')"
    if ($screenPids.Count -ne 2) { Fail "$($screenPids.Count) processes of the Repositories screen ran, not two"; return }

    $goesOn = {
        param([string]$what)
        $after = Wait-Session $console 'pkgscreen' 60
        $now = @(& $screens)
        Observe "${what}: pane processes $($after.Pids -join ', '), the screen's $($now -join ', ')"
        if (($after.Pids -join ',') -ne ($before.Pids -join ',')) { Fail "${what}: other pane processes than before: $($after.Text)" }
        if (($now -join ',') -ne ($screenPids -join ',')) { Fail "${what}: the Repositories screen does not run as before" }
    }
    $install = {
        param([string]$name)
        $r = Invoke-WindowsPowerShell (Join-Path $top 'install.ps1') 300 $name
        Observe "${name}: exit $($r.Code) $($r.Out) $($r.Err)"
        $r
    }

    # The same package.
    $r = & $install 'install-again'
    if ($r.Code -ne 0) { Fail "installing the same build again failed (exit $($r.Code))" }
    Test-Whole 'after installing again' $top
    & $goesOn 'after installing again'

    # The same build with other contents, as a repair of damaged files is:
    # a running program, the launcher and a file nobody has open.
    foreach ($rel in @("$build\$ScreenProgram", "$Binary.exe", "$build\plugins\io.zerkersec.repositories\plugin.toml")) {
        $stream = [IO.File]::Open((Join-Path $top $rel), 'Append')
        try { $stream.WriteByte(10) } finally { $stream.Dispose() }
    }
    $r = & $install 'install-changed'
    if ($r.Code -ne 0) { Fail "installing changed files over running ones failed (exit $($r.Code))" }
    Test-Whole 'after installing changed files' $top
    & $goesOn 'after installing changed files'

    # A file that cannot be moved: nothing may change, and the reason is
    # told. The launcher's file comes before it and has to be put back.
    $held = Join-Path $InstallDir "$build\$PluginToolBinary.exe"
    $list = { @(Get-ChildItem -LiteralPath $InstallDir -Recurse -File | Sort-Object FullName | ForEach-Object { "$($_.FullName) $($_.Length) $($_.LastWriteTimeUtc.Ticks)" }) }
    foreach ($rel in @("$Binary.com", "$build\$PluginToolBinary.exe")) {
        $stream = [IO.File]::Open((Join-Path $top $rel), 'Append')
        try { $stream.WriteByte(10) } finally { $stream.Dispose() }
    }
    $was = & $list
    # Readable by others, but not to be renamed or deleted.
    $lock = [IO.File]::Open($held, 'Open', 'Read', 'Read')
    try { $r = & $install 'install-held' } finally { $lock.Dispose() }
    if ($r.Code -eq 0) { Fail 'an install that could not replace a file said it worked' }
    # (Without white space: an error's text is broken to the console's width.)
    if (("$($r.Out)$($r.Err)" -replace '\s', '') -notmatch [regex]::Escape("$PluginToolBinary.exe")) { Fail 'the failed install does not name the file in use' }
    $changed = @(Compare-Object @($was) @(& $list))
    foreach ($c in $changed) { Observe "after the failed install: $($c.SideIndicator) $($c.InputObject)" }
    if ($changed.Count -gt 0) { Fail 'a failed install changed the installed files' }
    & $goesOn 'after the failed install'

    # And once the file is free, the same command finishes the work.
    $r = & $install 'install-freed'
    if ($r.Code -ne 0) { Fail "installing after the file was free failed (exit $($r.Code))" }
    Test-Whole 'after the file was free' $top
    & $goesOn 'after the file was free'

    foreach ($name in @('pkgscreen', 'pkgping')) {
        $r = Invoke-Bounded $console @('kill', '-t', "=$name", '-y') 30 "kill-$name"
        Observe "kill ${name}: exit $($r.Code) $($r.Err)"
    }
    $deadline = (Get-Date).AddSeconds(30)
    while (@(& $screens).Count -gt 0 -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 250 }
}

function Invoke-ZipCycle {
    if (-not (Test-Path -LiteralPath $Zip)) { Fail 'zip-cycle needs -Zip'; return }
    if (Test-Path -LiteralPath (Join-Path $InstallDir "$Binary.exe")) { Fail "zip-cycle: $InstallDir is not empty before the install" }
    $unzipped = Join-Path $Work 'unzipped'
    Expand-Archive -LiteralPath $Zip -DestinationPath $unzipped
    $top = @(Get-ChildItem -LiteralPath $unzipped -Directory)
    if ($top.Count -ne 1) { Fail 'the zip does not hold one top folder'; return }
    $top = $top[0].FullName
    # Windows PowerShell, as a person without PowerShell 7 has it.
    $r = Invoke-WindowsPowerShell (Join-Path $top 'install.ps1') 300 'zip-install'
    Observe "install.ps1: exit $($r.Code)"
    $r.Out -split "`n" | ForEach-Object { Write-Host "install.ps1: $_" }
    if ($r.Err) { $r.Err -split "`n" | ForEach-Object { Write-Host "install.ps1 (error): $_" } }
    if ($r.Code -ne 0) { Fail "install.ps1 failed (exit $($r.Code))"; return }
    $build = Test-Installed 'after install.ps1'
    Test-InstallAgain $top $build

    $r = Invoke-WindowsPowerShell (Join-Path $InstallDir 'uninstall.ps1') 300 'zip-uninstall'
    Observe "uninstall.ps1: exit $($r.Code)"
    $r.Out -split "`n" | ForEach-Object { Write-Host "uninstall.ps1: $_" }
    if ($r.Err) { $r.Err -split "`n" | ForEach-Object { Write-Host "uninstall.ps1 (error): $_" } }
    if ($r.Code -ne 0) { Fail "uninstall.ps1 failed (exit $($r.Code))" }
    Test-Removed 'after uninstall.ps1'
    if (Test-Path -LiteralPath "HKCU:\Software\Classes\AppUserModelId\$AppId") { Fail 'uninstall.ps1 left the application id key' }
}

function Invoke-Resources {
    if (-not (Test-Path -LiteralPath $Folder)) { Fail 'resources needs -Folder'; return }
    Add-Type -Namespace PackageCheck -Name Res -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern IntPtr LoadLibraryExW(string file, IntPtr reserved, uint flags);
[DllImport("kernel32.dll", SetLastError = true)]
public static extern IntPtr FindResourceW(IntPtr module, IntPtr name, IntPtr type);
[DllImport("kernel32.dll", SetLastError = true)]
public static extern bool FreeLibrary(IntPtr module);
'@
    $programs = @(Get-ChildItem -LiteralPath $Folder -Recurse -File -Include '*.exe', '*.com')
    if ($programs.Count -eq 0) { Fail "no programs in $Folder"; return }
    foreach ($f in $programs) {
        $v = $f.VersionInfo
        $rel = $f.FullName.Substring($Folder.Length).TrimStart('\')
        Observe ("{0}: product '{1}' {2}, description '{3}', file name '{4}', company '{5}', comments '{6}'" -f $rel, $v.ProductName, $v.ProductVersion, $v.FileDescription, $v.OriginalFilename, $v.CompanyName, $v.Comments)
        if ($v.ProductName -ne $ProductName) { Fail "${rel}: product name '$($v.ProductName)'" }
        if ($v.ProductVersion -ne $ShownVersion) { Fail "${rel}: product version '$($v.ProductVersion)'" }
        if (-not $v.FileDescription) { Fail "${rel}: no description" }
        if ($v.OriginalFilename -ine $f.Name) { Fail "${rel}: carries the file name '$($v.OriginalFilename)'" }
        # LOAD_LIBRARY_AS_DATAFILE: read the resources without running anything.
        $h = [PackageCheck.Res]::LoadLibraryExW($f.FullName, [IntPtr]::Zero, 0x2)
        if ($h -eq [IntPtr]::Zero) { Fail "${rel}: could not be opened for its resources"; continue }
        try {
            $icon = [PackageCheck.Res]::FindResourceW($h, [IntPtr]1, [IntPtr]14) -ne [IntPtr]::Zero
            $manifest = [PackageCheck.Res]::FindResourceW($h, [IntPtr]1, [IntPtr]24) -ne [IntPtr]::Zero
        } finally {
            [void][PackageCheck.Res]::FreeLibrary($h)
        }
        Observe "${rel}: icon $icon, manifest $manifest"
        if (-not $icon) { Fail "${rel}: no icon" }
        if (-not $manifest) { Fail "${rel}: no manifest" }
    }
}

function Invoke-ThrowawaySign {
    if (-not (Test-Path -LiteralPath $Folder)) { Fail 'throwaway-sign needs -Folder'; return }
    $copy = Join-Path $Work 'to-sign'
    Copy-Item -LiteralPath $Folder -Destination $copy -Recurse
    $report = Join-Path $Work 'throwaway-signing.txt'
    $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=$ProductName throwaway test signing" `
        -CertStoreLocation 'Cert:\CurrentUser\My' -KeyExportPolicy Exportable -NotAfter (Get-Date).AddDays(1)
    $thumb = $cert.Thumbprint
    $bytes = New-Object byte[] 24
    [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    $plain = [Convert]::ToBase64String($bytes)
    Write-Host "::add-mask::$plain"
    $pfx = Join-Path $Work 'throwaway.pfx'
    try {
        Export-PfxCertificate -Cert "Cert:\CurrentUser\My\$thumb" -FilePath $pfx -Password (ConvertTo-SecureString $plain -AsPlainText -Force) | Out-Null
        # sign.ps1 imports it itself.
        Remove-Item -LiteralPath "Cert:\CurrentUser\My\$thumb" -DeleteKey
        $env:WINDOWS_SIGNING_PFX = [Convert]::ToBase64String([IO.File]::ReadAllBytes($pfx))
        $env:WINDOWS_SIGNING_PFX_PASSWORD = $plain
        $env:SIGNPATH_SIGNING = ''
        $env:SIGNING_NOT_REQUESTED = ''
        $sign = Join-Path $PSScriptRoot 'sign.ps1'
        $plan = & $sign -Folder $copy -Plan
        Observe "sign.ps1 way with a certificate in the environment: $plan"
        if ($plan -ne 'certificate') { Fail "sign.ps1 chose '$plan' with a certificate in the environment" }
        & $sign -Folder $copy -Report $report
        $files = @(Get-ChildItem -LiteralPath $copy -Recurse -File -Include '*.exe', '*.com', '*.dll', '*.ps1')
        foreach ($f in $files) {
            $sig = Get-AuthenticodeSignature -LiteralPath $f.FullName
            $by = if ($sig.SignerCertificate) { $sig.SignerCertificate.Thumbprint } else { 'nobody' }
            if ($by -ne $thumb) { Fail "$($f.Name) was not signed with the throwaway certificate" }
            Observe "$($f.Name): $($sig.Status), timestamped $([bool]$sig.TimeStamperCertificate)"
        }
        # A second run signs nothing again.
        & $sign -Folder $copy -Report $report
        Get-Content -LiteralPath $report | ForEach-Object { Write-Host "signing report: $_" }
        $none = @(Get-Content -LiteralPath $report | Where-Object { $_ -like 'signing: nothing left to sign*' })
        if ($none.Count -lt 1) { Fail 'a second signing run signed again' }
    } finally {
        foreach ($n in 'WINDOWS_SIGNING_PFX', 'WINDOWS_SIGNING_PFX_PASSWORD', 'SIGNPATH_SIGNING', 'SIGNING_NOT_REQUESTED') {
            Remove-Item "Env:$n" -ErrorAction SilentlyContinue
        }
        Remove-Item -LiteralPath "Cert:\CurrentUser\My\$thumb" -DeleteKey -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $pfx -Force -ErrorAction SilentlyContinue
    }
    # Without any secret the step says so and succeeds.
    $plan = & (Join-Path $PSScriptRoot 'sign.ps1') -Folder $copy -Plan
    Observe "sign.ps1 way without a secret: $plan"
    if ($plan -ne 'none') { Fail "sign.ps1 chose '$plan' without a secret" }
}

try {
    switch ($Part) {
        'msi-cycle' { Invoke-MsiCycle }
        'zip-cycle' { Invoke-ZipCycle }
        'resources' { Invoke-Resources }
        'throwaway-sign' { Invoke-ThrowawaySign }
    }
} catch {
    Fail "$Part stopped: $($_.Exception.Message) at $($_.InvocationInfo.PositionMessage)"
}
if ($Failures.Count -gt 0) {
    Write-Host "${Part}: $($Failures.Count) checks failed"
    if ($Log -ne '') { Stop-Transcript | Out-Null }
    exit 1
}
Write-Host "${Part}: every check passed"
if ($Log -ne '') { Stop-Transcript | Out-Null }
exit 0
