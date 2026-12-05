<#
.SYNOPSIS
Signs the programs, libraries, scripts and installers in a folder, or says
plainly why nothing was signed.

.DESCRIPTION
Takes -Folder and gives the same folder back with every .exe, .com, .dll,
.ps1 and .msi in it signed (Microsoft's own conpty.dll and OpenConsole.exe
are never signed by us; they come signed). The way is picked from the
environment, in this order:

  SignPath  SIGNPATH_SIGNING is 'true'. SignPath signs through its GitHub
            action, which only a workflow step can call: the workflow sends
            the finished installer and zip in one signing request and
            SignPath signs the files inside them and the installer itself
            (packaging\windows\signpath-artifact-configuration.xml). This
            script then leaves the folder as it is and says so.
  certificate
            WINDOWS_SIGNING_PFX holds a code signing certificate with its
            private key (a .pfx file, base64) and
            WINDOWS_SIGNING_PFX_PASSWORD its password. The certificate is
            imported into the account's own store for the time of the
            signing, used by thumbprint (so the password never reaches a
            command line) and removed again. Every signature is
            timestamped (RFC 3161, SHA-256).
  none      Neither: prints "unsigned: no signing secret" and succeeds.

SIGNING_NOT_REQUESTED set to a sentence makes the way 'none' with that
sentence instead (the workflow signs only builds started by hand that ask
for it).

-Verify checks instead that every such file in the folder has a valid
signature, and fails if one has not. -Plan prints only the way.
Each line of the outcome is also appended to -Report.

.EXAMPLE
scripts\windows\sign.ps1 -Folder out\stage -Report out\signing.txt
#>
param(
    [Parameter(Mandatory = $true)][string]$Folder,
    [string]$Report = '',
    [switch]$Verify,
    [switch]$Plan
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

$ProductName = 'Crabitty'
$Patterns = @('*.exe', '*.com', '*.dll', '*.ps1', '*.msi')
# Signed by Microsoft; shipped as they are when bundling is approved.
$NotOurs = @('conpty.dll', 'OpenConsole.exe')
$Timestamps = @('http://timestamp.digicert.com', 'http://timestamp.sectigo.com')

function Write-Outcome([string]$line) {
    Write-Host $line
    if ($Report -ne '') { Add-Content -LiteralPath $Report -Value $line -Encoding UTF8 }
}

function Get-Way {
    if ($env:SIGNING_NOT_REQUESTED) { return 'none' }
    if ($env:SIGNPATH_SIGNING -eq 'true') { return 'signpath' }
    if ($env:WINDOWS_SIGNING_PFX -and $env:WINDOWS_SIGNING_PFX_PASSWORD) { return 'certificate' }
    return 'none'
}

function Get-Signable([string]$dir) {
    return @(Get-ChildItem -LiteralPath $dir -Recurse -File -Include $Patterns |
            Where-Object { $NotOurs -notcontains $_.Name } |
            Sort-Object FullName)
}

function Find-SignTool {
    $kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    if (Test-Path -LiteralPath $kits) {
        $arch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }
        $found = Get-ChildItem -LiteralPath $kits -Directory |
            Where-Object { $_.Name -match '^\d+\.\d+\.\d+\.\d+$' } |
            Sort-Object { [version]$_.Name } -Descending |
            ForEach-Object { Join-Path $_.FullName "$arch\signtool.exe" } |
            Where-Object { Test-Path -LiteralPath $_ } |
            Select-Object -First 1
        if ($found) { return $found }
    }
    $cmd = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    throw 'sign: signtool.exe was not found (Windows SDK)'
}

$Folder = (Resolve-Path $Folder).Path
$way = Get-Way
if ($Plan) {
    Write-Output $way
    return
}

if ($Verify) {
    $files = Get-Signable $Folder
    $bad = @()
    foreach ($f in $files) {
        $sig = Get-AuthenticodeSignature -LiteralPath $f.FullName
        $signer = if ($sig.SignerCertificate) { $sig.SignerCertificate.Subject } else { 'no signature' }
        $stamped = [bool]$sig.TimeStamperCertificate
        Write-Outcome ("verify: {0}: {1}; signer {2}; timestamped {3}" -f $f.FullName.Substring($Folder.Length + 1), $sig.Status, $signer, $stamped)
        if ($sig.Status -ne 'Valid') { $bad += $f.Name }
    }
    if ($files.Count -eq 0) { throw "sign: nothing to verify in $Folder" }
    if ($bad.Count -gt 0) { throw ("sign: not validly signed: " + ($bad -join ', ')) }
    Write-Outcome "verify: $($files.Count) files validly signed"
    return
}

switch ($way) {
    'none' {
        if ($env:SIGNING_NOT_REQUESTED) {
            Write-Outcome "unsigned: $($env:SIGNING_NOT_REQUESTED)"
        } else {
            Write-Outcome 'unsigned: no signing secret'
        }
        return
    }
    'signpath' {
        Write-Outcome "signing: SignPath signs the files of $Folder inside the packages, after packaging"
        return
    }
}

# The certificate way.
$signtool = Find-SignTool
$pfx = Join-Path ([IO.Path]::GetTempPath()) ("sign-" + [Guid]::NewGuid().ToString('N') + '.pfx')
$cert = $null
try {
    [IO.File]::WriteAllBytes($pfx, [Convert]::FromBase64String($env:WINDOWS_SIGNING_PFX))
    $password = ConvertTo-SecureString -String $env:WINDOWS_SIGNING_PFX_PASSWORD -AsPlainText -Force
    $cert = Import-PfxCertificate -FilePath $pfx -CertStoreLocation 'Cert:\CurrentUser\My' -Password $password
    if ($cert -is [array]) { $cert = $cert | Where-Object { $_.HasPrivateKey } | Select-Object -First 1 }
    if (-not $cert -or -not $cert.HasPrivateKey) { throw 'sign: the certificate has no private key' }
    $thumb = $cert.Thumbprint
    Write-Outcome "signing: certificate $($cert.Subject), valid until $($cert.NotAfter.ToString('yyyy-MM-dd'))"

    $todo = @()
    foreach ($f in Get-Signable $Folder) {
        $sig = Get-AuthenticodeSignature -LiteralPath $f.FullName
        if ($sig.SignerCertificate -and $sig.SignerCertificate.Thumbprint -eq $thumb) {
            Write-Outcome "signing: $($f.Name) is already signed with this certificate"
            continue
        }
        $todo += $f.FullName
    }
    if ($todo.Count -eq 0) {
        Write-Outcome "signing: nothing left to sign in $Folder"
        return
    }
    $done = $false
    foreach ($ts in $Timestamps) {
        & $signtool sign /fd sha256 /sha1 $thumb /s My /tr $ts /td sha256 /d $ProductName $todo
        if ($LASTEXITCODE -eq 0) { $done = $true; break }
        Write-Outcome "signing: signtool failed with $LASTEXITCODE using the timestamp server $ts"
    }
    if (-not $done) { throw 'sign: signtool failed with every timestamp server' }
    foreach ($path in $todo) {
        $sig = Get-AuthenticodeSignature -LiteralPath $path
        if (-not $sig.SignerCertificate -or $sig.SignerCertificate.Thumbprint -ne $thumb) {
            throw "sign: $path did not get the signature"
        }
        # A certificate that Windows does not trust (a test certificate)
        # gives a signature whose status is not Valid; the status is told.
        Write-Outcome ("signing: {0}: {1}" -f $path.Substring($Folder.Length + 1), $sig.Status)
    }
    Write-Outcome "signing: $($todo.Count) files signed"
} finally {
    if ($cert) { Remove-Item -LiteralPath "Cert:\CurrentUser\My\$($cert.Thumbprint)" -DeleteKey -ErrorAction SilentlyContinue }
    if (Test-Path -LiteralPath $pfx) { Remove-Item -LiteralPath $pfx -Force }
}
