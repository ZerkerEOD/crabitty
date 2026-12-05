<#
.SYNOPSIS
Builds the release programs of the Windows package with the given build id.

.DESCRIPTION
Each package is built by a cargo command of its own, so that its features
do not unify with another's: the plugin compiler of the plugin tool never
reaches the launcher, and the session executable keeps its own graph. The
build id (CRABITTY_BUILD_ID) is what --version prints and what names the
folder of helper programs; scripts\windows\stage.ps1 must be given the
same id.

.EXAMPLE
scripts\windows\build.ps1 -BuildId 0123456789ab
#>
param(
    [Parameter(Mandatory = $true)][string]$BuildId
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

if ($BuildId -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$') {
    throw "build: the build id '$BuildId' is not a plain folder name"
}
$packages = @(
    'crabitty',
    'crabitty-session',
    'crabitty-plugin-tool',
    'crabitty-pane-host',
    'crabitty-plugin-agents',
    'crabitty-plugin-audit-log',
    'crabitty-plugin-notify-email',
    'crabitty-plugin-ssh-manager'
)
$env:CRABITTY_BUILD_ID = $BuildId
try {
    foreach ($p in $packages) {
        Write-Host "build: $p ($BuildId)"
        cargo build --release --locked --bins -p $p
        if ($LASTEXITCODE -ne 0) { throw "build: cargo build -p $p failed ($LASTEXITCODE)" }
    }
} finally {
    Remove-Item Env:CRABITTY_BUILD_ID -ErrorAction SilentlyContinue
}
