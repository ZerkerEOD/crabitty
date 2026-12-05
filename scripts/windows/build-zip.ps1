<#
.SYNOPSIS
Builds the zip of the Windows package: the staged folder plus the per-user
install and uninstall scripts.

.DESCRIPTION
The zip is the way to install that never needs the Windows Installer
service: unzip, then run install.ps1. The folder is copied, the two scripts
from packaging\windows are added, scripts\windows\sign.ps1 signs what it
can (it skips cleanly without a signing secret, and skips programs that are
already signed with the same certificate), and the result is zipped with
one top folder named like the zip.

.EXAMPLE
scripts\windows\build-zip.ps1 -Stage out\stage -Out out\pkg\crabitty-0123456789ab-windows-x64.zip -Report out\signing.txt
#>
param(
    [Parameter(Mandatory = $true)][string]$Stage,
    [Parameter(Mandatory = $true)][string]$Out,
    [string]$Report = ''
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$Stage = (Resolve-Path $Stage).Path
$Out = [IO.Path]::GetFullPath($Out)
$name = [IO.Path]::GetFileNameWithoutExtension($Out)
$work = Join-Path (Split-Path -Parent $Out) 'zip-work'
$top = Join-Path $work $name
if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
New-Item -ItemType Directory -Force -Path $top | Out-Null

Copy-Item -Path (Join-Path $Stage '*') -Destination $top -Recurse
foreach ($script in @('install.ps1', 'uninstall.ps1')) {
    Copy-Item -LiteralPath (Join-Path $root "packaging\windows\$script") -Destination (Join-Path $top $script)
}

$signArgs = @{ Folder = $top }
if ($Report -ne '') { $signArgs.Report = $Report }
& (Join-Path $PSScriptRoot 'sign.ps1') @signArgs
if (-not $?) { throw 'build-zip: signing failed' }

if (Test-Path -LiteralPath $Out) { Remove-Item -LiteralPath $Out -Force }
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Out) | Out-Null
Add-Type -AssemblyName System.IO.Compression.FileSystem
[IO.Compression.ZipFile]::CreateFromDirectory($top, $Out, [IO.Compression.CompressionLevel]::Optimal, $true)
Write-Host "build-zip: wrote $Out ($((Get-Item -LiteralPath $Out).Length) bytes)"
