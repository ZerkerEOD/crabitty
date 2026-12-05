<#
.SYNOPSIS
Lays out one Windows build in the folder the installer and the zip are made
from.

.DESCRIPTION
Takes the release programs from -BinDir (target\release after the builds of
scripts\windows\build.ps1) and writes -Out:

    <Out>\crabitty.exe            the launcher (a window program)
    <Out>\crabitty.com            the console build of the launcher
    <Out>\crab.exe                the helper program
    <Out>\<build id>\crabitty-session.exe
    <Out>\<build id>\crabitty-pane-host.exe
    <Out>\<build id>\crabitty-plugin.exe
    <Out>\<build id>\plugins\<plugin id>\plugin.toml and its program or component
    <Out>\<build id>\licences\...

The launcher looks for its helpers in <its folder>\<its build id>\ and for
the bundled plugins in <its folder>\<its build id>\plugins, so -BuildId must
be the id the programs were built with (the variable CRABITTY_BUILD_ID of
the build). Each build has a folder of its own, which is why an update never
overwrites the files of a daemon that is still running.

A bundled plugin is staged as scripts/stage-bundled-plugins.sh does on
Linux, from the [entry] windows key of its plugin.toml (a program from
-BinDir) or from its committed component (.wasm).

.EXAMPLE
scripts\windows\stage.ps1 -BinDir target\release -BuildId 0123456789ab -Out out\stage
#>
param(
    [Parameter(Mandatory = $true)][string]$BinDir,
    [Parameter(Mandatory = $true)][string]$BuildId,
    [Parameter(Mandatory = $true)][string]$Out
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

# Names from the brand crate (crates/brand); a test of crates/winres keeps
# these lines in step with it.
$Binary = 'crabitty'
$ConsoleBinary = 'crabitty-console'
$HelperBinary = 'crab'
$SessionBinary = 'crabitty-session'
$PaneHostBinary = 'crabitty-pane-host'
$PluginToolBinary = 'crabitty-plugin'

$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$BinDir = (Resolve-Path $BinDir).Path

# The id names a folder: the characters a commit id, a "-dirty" mark or a
# distribution's own id use, nothing that could leave the folder.
if ($BuildId -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$') {
    throw "stage: the build id '$BuildId' is not a plain folder name"
}
if ($BuildId -eq 'unknown') {
    throw 'stage: the build id is unknown; build with CRABITTY_BUILD_ID set'
}
if ($BuildId.EndsWith('-dirty')) {
    Write-Warning "stage: the build id '$BuildId' says the source tree had changes"
}

function Copy-Program([string]$name, [string]$dest) {
    $src = Join-Path $BinDir "$name.exe"
    if (-not (Test-Path -LiteralPath $src -PathType Leaf)) {
        throw "stage: $src is missing; build the release programs first"
    }
    Copy-Item -LiteralPath $src -Destination $dest -Force
}

if (Test-Path -LiteralPath $Out) {
    Remove-Item -LiteralPath $Out -Recurse -Force
}
$top = (New-Item -ItemType Directory -Force -Path $Out).FullName
$build = (New-Item -ItemType Directory -Force -Path (Join-Path $top $BuildId)).FullName

Copy-Program $Binary (Join-Path $top "$Binary.exe")
# The console build is installed as <launcher>.com: a console finds a .com
# before an .exe of the same name.
Copy-Program $ConsoleBinary (Join-Path $top "$Binary.com")
Copy-Program $HelperBinary (Join-Path $top "$HelperBinary.exe")
foreach ($name in @($SessionBinary, $PaneHostBinary, $PluginToolBinary)) {
    Copy-Program $name (Join-Path $build "$name.exe")
}

# The first value of `key = "value"` in the text, or in the [entry] table
# when $inEntry is set: the same lines the Linux script's sed reads.
function Get-TomlValue([string[]]$lines, [string]$key, [bool]$inEntry) {
    $section = ''
    foreach ($line in $lines) {
        if ($line -match '^\[') {
            $section = $line.Trim()
            continue
        }
        if ($inEntry -and $section -ne '[entry]') { continue }
        if ($line -match ('^' + [regex]::Escape($key) + ' *= *"([^"]*)"')) {
            return $Matches[1]
        }
    }
    return ''
}

# A relative path of a manifest, kept inside the plugin's folder.
function Test-PlainRelative([string]$path) {
    if ($path -eq '' -or [IO.Path]::IsPathRooted($path)) { return $false }
    foreach ($part in ($path -split '[\\/]')) {
        if ($part -eq '' -or $part -eq '.' -or $part -eq '..') { return $false }
    }
    return $true
}

$plugins = Join-Path $build 'plugins'
New-Item -ItemType Directory -Force -Path $plugins | Out-Null
$manifests = @()
foreach ($dir in Get-ChildItem -LiteralPath (Join-Path $root 'plugins') -Directory) {
    foreach ($candidate in @((Join-Path $dir.FullName 'plugin.toml'), (Join-Path $dir.FullName 'pkg\plugin.toml'))) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) { $manifests += $candidate }
    }
}
if ($manifests.Count -eq 0) { throw 'stage: no bundled plugin found' }
foreach ($manifest in $manifests) {
    $lines = Get-Content -LiteralPath $manifest
    # The first `id =` of the file is the plugin's own (it comes before
    # every table).
    $id = Get-TomlValue $lines 'id' $false
    $entry = Get-TomlValue $lines 'windows' $true
    $component = Get-TomlValue $lines 'component' $true
    if ($id -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]*$') {
        throw "stage: ${manifest}: no plain plugin id"
    }
    $outDir = Join-Path $plugins $id
    if ($entry -eq '' -and $component -ne '') {
        if (-not (Test-PlainRelative $component)) { throw "stage: ${manifest}: component path '$component'" }
        $wasm = Join-Path (Split-Path -Parent $manifest) $component
        if (-not (Test-Path -LiteralPath $wasm -PathType Leaf)) {
            throw "stage: $wasm is missing: run that plugin's build.sh"
        }
        $target = Join-Path $outDir $component
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $target) | Out-Null
        Copy-Item -LiteralPath $manifest -Destination (Join-Path $outDir 'plugin.toml') -Force
        Copy-Item -LiteralPath $wasm -Destination $target -Force
        Write-Host "staged $id (component)"
        continue
    }
    if ($entry -eq '') { throw "stage: ${manifest}: no Windows entry" }
    if (-not (Test-PlainRelative $entry)) { throw "stage: ${manifest}: entry path '$entry'" }
    $exe = Join-Path $BinDir (Split-Path -Leaf $entry)
    if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
        throw "stage: $exe is missing: build the plugin programs first"
    }
    $target = Join-Path $outDir $entry
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $target) | Out-Null
    Copy-Item -LiteralPath $manifest -Destination (Join-Path $outDir 'plugin.toml') -Force
    Copy-Item -LiteralPath $exe -Destination $target -Force
    Write-Host "staged $id ($entry)"
}

$licences = Join-Path $build 'licences'
New-Item -ItemType Directory -Force -Path $licences | Out-Null
Copy-Item -LiteralPath (Join-Path $root 'LICENSE') -Destination (Join-Path $licences 'LICENSE.txt') -Force
$themes = Join-Path $root 'THIRD-PARTY-THEMES.md'
if (Test-Path -LiteralPath $themes) {
    Copy-Item -LiteralPath $themes -Destination (Join-Path $licences 'THIRD-PARTY-THEMES.md') -Force
}

Write-Host "staged build $BuildId in $top"
Get-ChildItem -LiteralPath $top -Recurse -File | ForEach-Object {
    Write-Host ('  {0,12:N0}  {1}' -f $_.Length, $_.FullName.Substring($top.Length + 1))
}
