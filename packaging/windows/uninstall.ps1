<#
.SYNOPSIS
Removes Crabitty installed by install.ps1 from your account.

.DESCRIPTION
Turns starting at login off, stops the daemon (which ends its sessions),
removes the programs, the PATH entry, the Start menu entry and the
application id that install.ps1 added. Your settings and data are left in
place. A file still in use is reported; run the script again after
closing the program that uses it.

    powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\Crabitty\uninstall.ps1"
#>
param(
    [string]$Destination = ''
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2

# Names of this package; a test of the source tree keeps them in step.
$ProductName = 'Crabitty'
$AppId = 'io.zerkersec.Crabitty'
$Binary = 'crabitty'
$Marker = 'installed-by-script.txt'

if ($Destination -eq '') {
    $Destination = Join-Path $env:LOCALAPPDATA "Programs\$ProductName"
}
$Destination = [IO.Path]::GetFullPath($Destination)
if (-not (Test-Path -LiteralPath (Join-Path $Destination $Marker))) {
    if (Test-Path -LiteralPath "HKCU:\Software\$AppId\Installer") {
        throw "$ProductName was installed with the Windows installer: remove it in Settings, Apps."
    }
    throw "$Destination does not hold a copy installed by install.ps1; nothing was removed."
}
# Nothing below may run inside the folder that is removed.
Set-Location -LiteralPath $env:TEMP

$exe = Join-Path $Destination "$Binary.exe"
function Invoke-Quietly([string[]]$arguments) {
    if (-not (Test-Path -LiteralPath $exe)) { return }
    $p = Start-Process -FilePath $exe -ArgumentList $arguments -WindowStyle Hidden -PassThru
    if (-not $p.WaitForExit(60000)) {
        Write-Warning "'$Binary $($arguments -join ' ')' did not finish within a minute."
    }
}
Invoke-Quietly @('sessiond', '--at-login', 'off')
Invoke-Quietly @('sessiond', '--stop', '-y')
# The start-at-login entry by name, in case the command above could not run.
Remove-ItemProperty -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -Name "$AppId.sessiond" -ErrorAction SilentlyContinue
Remove-ItemProperty -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run' -Name "$AppId.sessiond" -ErrorAction SilentlyContinue

$envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
try {
    $path = [string]$envKey.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    $entries = @($path -split ';' | Where-Object { $_ -ne '' })
    $kept = @($entries | Where-Object { $_.TrimEnd('\') -ine $Destination.TrimEnd('\') })
    if ($kept.Count -ne $entries.Count) {
        $envKey.SetValue('Path', ($kept -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
    }
} finally {
    $envKey.Close()
}
Add-Type -Namespace UninstallScript -Name Native -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern IntPtr SendMessageTimeoutW(IntPtr hWnd, uint msg, UIntPtr wParam, string lParam, uint flags, uint timeout, out UIntPtr result);
'@
$ignored = [UIntPtr]::Zero
[void][UninstallScript.Native]::SendMessageTimeoutW([IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, 'Environment', 0x0002, 5000, [ref]$ignored)

$link = Join-Path ([Environment]::GetFolderPath('Programs')) "$ProductName.lnk"
Remove-Item -LiteralPath $link -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath "HKCU:\Software\Classes\AppUserModelId\$AppId" -Recurse -Force -ErrorAction SilentlyContinue

# The marker goes last, so that a second run can finish what a file in use
# stopped.
Get-ChildItem -LiteralPath $Destination | Where-Object { $_.Name -ne $Marker } |
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
$left = @(Get-ChildItem -LiteralPath $Destination -Recurse -File | Where-Object { $_.Name -ne $Marker } | ForEach-Object { $_.FullName })
if ($left.Count -gt 0) {
    Write-Warning ("Some files are still in use and were left: " + ($left -join ', ') + '. Close the programs that use them and run this script again.')
    exit 1
}
Remove-Item -LiteralPath $Destination -Recurse -Force
Write-Host "$ProductName is removed. Your settings and data are left in place."
