<#
.SYNOPSIS
    Fetches Microsoft's ConPTY binaries (conpty.dll and OpenConsole.exe) at a
    pinned version, verifies them, and copies them next to the executable.

.DESCRIPTION
    Renderer spec section 8.3 and ADR 0110: the Windows build may bundle the
    ConPTY of the NuGet package Microsoft.Windows.Console.ConPTY (MIT licence)
    and loads it by full path from the executable's directory, falling back
    to the inbox ConPTY. Bundling is NOT approved yet; this script exists so
    the owner can test the bundled path by hand (owner checklist W-7).

    It is never part of the build or of CI:
    - it refuses to run in CI or in a non-interactive session;
    - it shows the licence notice and asks for a typed confirmation;
    - it downloads one exact package version over HTTPS from nuget.org's
      package content endpoint (NuGet V3 "flat container") and stops unless
      the file's SHA-256 equals the pinned value below;
    - it checks that both binaries carry a valid Authenticode signature from
      Microsoft Corporation before copying them.

    The SHA-256 pin is empty until the owner approves bundling and records
    the hash of the reviewed package (cross-check the SHA-512 that nuget.org
    lists for the version against the one this script prints). With an empty
    pin the script stops after downloading and printing both hashes, and
    copies nothing.

.PARAMETER Destination
    The directory holding the built executable (for example
    target\release). The two files are copied there.

.PARAMETER Architecture
    x64 (default) or arm64.

.EXAMPLE
    pwsh -File scripts\fetch-conpty.ps1 -Destination target\release
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string] $Destination,

    [ValidateSet('x64', 'arm64')]
    [string] $Architecture = 'x64'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# The pin. Change all three together, after review.
$PackageId = 'Microsoft.Windows.Console.ConPTY'
$PackageVersion = '1.25.261109001'
$ExpectedSha256 = ''   # filled in by the owner when bundling is approved

$LicenceNotice = @"
$PackageId $PackageVersion is published by Microsoft Corporation under the
MIT licence (https://github.com/microsoft/terminal/blob/main/LICENSE).
Redistributing conpty.dll and OpenConsole.exe with a build requires shipping
that licence text with it. This project has not approved bundling these
binaries yet; use them for local testing only.
"@

function Stop-With([string] $Message) {
    Write-Error $Message -ErrorAction Continue
    exit 1
}

# 1. A person, not automation.
foreach ($var in 'CI', 'GITHUB_ACTIONS', 'TF_BUILD', 'BUILD_BUILDID', 'JENKINS_URL') {
    if (Test-Path "Env:$var") {
        Stop-With "Refusing to run under automation (environment variable $var is set)."
    }
}
if (-not [Environment]::UserInteractive) {
    Stop-With 'Refusing to run in a non-interactive session.'
}

Write-Host $LicenceNotice
$answer = Read-Host "Type 'yes' to download $PackageId $PackageVersion from nuget.org"
if ($answer -ne 'yes') {
    Stop-With 'Not confirmed; nothing downloaded.'
}

if (-not (Test-Path -LiteralPath $Destination -PathType Container)) {
    Stop-With "Destination '$Destination' is not a directory."
}

# 2. Download the exact version.
$id = $PackageId.ToLowerInvariant()
$ver = $PackageVersion.ToLowerInvariant()
$url = "https://api.nuget.org/v3-flatcontainer/$id/$ver/$id.$ver.nupkg"
$work = Join-Path ([IO.Path]::GetTempPath()) ("conpty-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
try {
    $nupkg = Join-Path $work "$id.$ver.nupkg"
    Write-Host "Downloading $url"
    Invoke-WebRequest -Uri $url -OutFile $nupkg -UseBasicParsing

    # 3. Verify the pin.
    $sha256 = (Get-FileHash -LiteralPath $nupkg -Algorithm SHA256).Hash.ToLowerInvariant()
    $sha512 = (Get-FileHash -LiteralPath $nupkg -Algorithm SHA512).Hash
    $bytes = New-Object byte[] ($sha512.Length / 2)
    for ($i = 0; $i -lt $bytes.Length; $i++) {
        $bytes[$i] = [Convert]::ToByte($sha512.Substring(2 * $i, 2), 16)
    }
    $sha512b64 = [Convert]::ToBase64String($bytes)
    Write-Host "SHA-256: $sha256"
    Write-Host "SHA-512 (base64, as nuget.org lists it): $sha512b64"
    if ([string]::IsNullOrEmpty($ExpectedSha256)) {
        Stop-With 'No SHA-256 is pinned yet. Review the package, record the SHA-256 above in this script, and run it again. Nothing was copied.'
    }
    if ($sha256 -ne $ExpectedSha256.ToLowerInvariant()) {
        Stop-With "SHA-256 mismatch: expected $ExpectedSha256, got $sha256. Nothing was copied."
    }

    # 4. Extract and find the two binaries for the architecture.
    $extract = Join-Path $work 'pkg'
    Expand-Archive -LiteralPath $nupkg -DestinationPath $extract
    $files = @{}
    foreach ($name in 'conpty.dll', 'OpenConsole.exe') {
        $found = @(Get-ChildItem -LiteralPath $extract -Recurse -File -Filter $name |
            Where-Object { $_.FullName -match "[\\/]$Architecture[\\/]" -or $_.FullName -match "win-$Architecture" })
        if ($found.Count -ne 1) {
            Stop-With "Expected exactly one $name for $Architecture in the package, found $($found.Count)."
        }
        $sig = Get-AuthenticodeSignature -LiteralPath $found[0].FullName
        if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Subject -notmatch 'O=Microsoft Corporation') {
            Stop-With "$name is not validly signed by Microsoft Corporation (status $($sig.Status))."
        }
        $files[$name] = $found[0].FullName
    }

    # 5. Copy, with the licence beside them.
    foreach ($name in $files.Keys) {
        Copy-Item -LiteralPath $files[$name] -Destination (Join-Path $Destination $name) -Force
        Write-Host "Copied $name"
    }
    $licence = @(Get-ChildItem -LiteralPath $extract -Recurse -File |
        Where-Object { $_.Name -match '^LICEN[CS]E(\.txt|\.md)?$' }) | Select-Object -First 1
    if ($licence) {
        Copy-Item -LiteralPath $licence.FullName -Destination (Join-Path $Destination 'ConPTY-LICENSE.txt') -Force
        Write-Host 'Copied the package licence as ConPTY-LICENSE.txt'
    } else {
        Set-Content -LiteralPath (Join-Path $Destination 'ConPTY-LICENSE.txt') -Value $LicenceNotice
        Write-Host 'The package has no licence file; wrote the notice as ConPTY-LICENSE.txt'
    }
    Write-Host $LicenceNotice
}
finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
