<#
.SYNOPSIS
Runs a PowerShell script as a new ordinary account (not an administrator)
and removes the account afterwards. For CI runners only.

.DESCRIPTION
Makes a local account with a random password that is never printed (and
masked in the log), gives it change rights on -Share (which must hold the
script and every file the script needs), runs PowerShell 7 as that account
with its profile loaded, waits at most -Minutes, prints the script's log
(the script must write it to the file named by its -Log argument, which
this script adds) and exits with the script's exit code. The account, its
processes and its profile are removed whatever happens.

.EXAMPLE
scripts\windows\as-ordinary-account.ps1 -Share C:\pkgcheck -Script C:\pkgcheck\package-check.ps1 -Arguments '-Part', 'zip-cycle', '-Zip', 'C:\pkgcheck\crabitty.zip'
#>
param(
    [Parameter(Mandatory = $true)][string]$Share,
    [Parameter(Mandatory = $true)][string]$Script,
    [string[]]$Arguments = @(),
    [string]$Name = 'pkgguest',
    [int]$Minutes = 30
)
$ErrorActionPreference = 'Stop'
# A program's exit code is looked at where it matters; it never stops the
# script by itself (the clean-up at the end must always run to its end).
$PSNativeCommandUseErrorActionPreference = $false
Set-StrictMode -Version 3

$Share = (Resolve-Path -LiteralPath $Share).Path
$log = Join-Path $Share "$Name.log"
Remove-Item -LiteralPath $log -Force -ErrorAction SilentlyContinue

# 14 characters: `net user` asks a question for longer passwords.
$alphabet = [char[]]'ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789'
$bytes = New-Object byte[] 10
[Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
$password = 'Pk1!' + -join ($bytes | ForEach-Object { $alphabet[$_ % $alphabet.Length] })
Write-Host "::add-mask::$password"

$code = 1
try {
    $out = (net user $Name $password /add 2>&1 | Out-String).Trim()
    if ($LASTEXITCODE -ne 0) { throw "as-ordinary-account: net user failed ($LASTEXITCODE): $out" }
    $groups = (net user $Name 2>&1 | Select-String -Pattern 'Group Memberships' | ForEach-Object { $_.Line.Trim() }) -join ' '
    Write-Host "OBSERVED: account $Name made; $groups"
    icacls $Share /grant "${Name}:(OI)(CI)M" | Out-Null

    $secure = ConvertTo-SecureString $password -AsPlainText -Force
    $pwsh = (Get-Command pwsh -ErrorAction Stop).Source
    $all = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $Script) + $Arguments + @('-Log', $log)
    # Started with the account's own environment: the start information's
    # environment is never read here (reading it fills it with this
    # process's), so the system builds the one of the account's profile
    # (its USERPROFILE, APPDATA, LOCALAPPDATA, TEMP). Start-Process
    # -Credential hands the new process this process's environment
    # instead (two runs showed the script working in the runner's folders).
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $pwsh
    foreach ($a in $all) { $psi.ArgumentList.Add($a) }
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.UserName = $Name
    $psi.Domain = $env:COMPUTERNAME
    $psi.Password = $secure
    $psi.LoadUserProfile = $true
    $psi.WorkingDirectory = $Share
    $p = [System.Diagnostics.Process]::Start($psi)
    if ($p.WaitForExit($Minutes * 60 * 1000)) {
        $p.WaitForExit()
        $code = $p.ExitCode
        Write-Host "OBSERVED: the script as $Name ended with exit $code"
    } else {
        Write-Host "::error::the script as $Name did not end within $Minutes minutes"
        Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
    }
} catch {
    Write-Host "::error::running as an ordinary account failed: $($_.Exception.Message)"
} finally {
    if (Test-Path -LiteralPath $log) {
        Get-Content -LiteralPath $log | ForEach-Object { Write-Host "[$Name] $_" }
    } else {
        Write-Host "OBSERVED: the script as $Name wrote no log"
    }
    # Its processes (a daemon it started), the account and its profile.
    taskkill /F /T /FI "USERNAME eq $Name" 2>&1 | Out-Null
    Start-Sleep -Seconds 2
    net user $Name /delete 2>&1 | Out-Null
    Get-CimInstance Win32_UserProfile -ErrorAction SilentlyContinue |
        Where-Object { $_.LocalPath -and (Split-Path -Leaf $_.LocalPath) -like "$Name*" } |
        Remove-CimInstance -ErrorAction SilentlyContinue
}
exit $code
