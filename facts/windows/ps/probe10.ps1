# Probe 10: WiX 5 as a .NET tool, a per-user MSI with one file, and
# msiexec installing and removing it without a prompt.
$ErrorActionPreference = 'Continue'
function Fact($name, $value) { Write-Output "FACT ${name}: $value" }

$sw = [Diagnostics.Stopwatch]::StartNew()
$log = (dotnet tool install --global wix --version '5.*' 2>&1 | Out-String).Trim()
$code = $LASTEXITCODE
Write-Output $log
Fact 'p10.install_wix_5_star' "exit=$code; ms=$($sw.ElapsedMilliseconds)"
if ($code -ne 0) {
    $sw.Restart()
    $log = (dotnet tool install --global wix --version 5.0.2 2>&1 | Out-String).Trim()
    $code = $LASTEXITCODE
    Write-Output $log
    Fact 'p10.install_wix_5_0_2' "exit=$code; ms=$($sw.ElapsedMilliseconds)"
}
$env:PATH = "$env:USERPROFILE\.dotnet\tools;$env:PATH"
Fact 'p10.wix_version' ((wix --version 2>&1 | Out-String).Trim())

$dir = Join-Path $env:RUNNER_TEMP 'wix'
New-Item -ItemType Directory -Force $dir | Out-Null
Set-Content -Path (Join-Path $dir 'hello.txt') -Value 'hello'
$wxs = @'
<Wix xmlns="http://wixtoolset.org/schemas/v4/wxs">
  <Package Name="FactsProbe" Manufacturer="FactsProbe" Version="0.0.1" UpgradeCode="6b0e3e52-7a51-4c0c-9f0b-1e6c7d2a9f10" Scope="perUser">
    <MediaTemplate EmbedCab="yes" />
    <StandardDirectory Id="LocalAppDataFolder">
      <Directory Id="INSTALLFOLDER" Name="FactsProbe">
        <Component Id="Hello" Guid="3f0c8a5e-2b1d-4e7a-9c64-5d2e8f1a7b93">
          <File Id="HelloTxt" Source="hello.txt" KeyPath="no" />
          <RegistryValue Root="HKCU" Key="Software\FactsProbe" Name="installed" Type="integer" Value="1" KeyPath="yes" />
          <RemoveFolder Id="RemoveInstallFolder" On="uninstall" />
        </Component>
      </Directory>
    </StandardDirectory>
  </Package>
</Wix>
'@
Set-Content -Path (Join-Path $dir 'product.wxs') -Value $wxs
Push-Location $dir
$sw.Restart()
$out = (wix build product.wxs -o probe.msi 2>&1 | Out-String).Trim()
$code = $LASTEXITCODE
Pop-Location
Write-Output $out
$msi = Join-Path $dir 'probe.msi'
Fact 'p10.build_per_user_msi' "exit=$code; ms=$($sw.ElapsedMilliseconds); msi=$(Test-Path $msi)"
if (-not (Test-Path $msi)) { exit 0 }

$target = Join-Path $env:LOCALAPPDATA 'FactsProbe\hello.txt'
$p = Start-Process msiexec.exe -ArgumentList "/i `"$msi`" /qn /l*v `"$dir\install.log`"" -Wait -PassThru
Fact 'p10.msiexec_install_as_runner' "exit=$($p.ExitCode); file_installed=$(Test-Path $target)"
Select-String -Path "$dir\install.log" -Pattern 'Property\(S\): (ALLUSERS|MSIINSTALLPERUSER|Privileged|AdminUser) ' -ErrorAction SilentlyContinue | Select-Object -First 6 | ForEach-Object { Write-Output "NOTE install log: $($_.Line.Trim())" }
$p = Start-Process msiexec.exe -ArgumentList "/x `"$msi`" /qn /l*v `"$dir\remove.log`"" -Wait -PassThru
Fact 'p10.msiexec_remove_as_runner' "exit=$($p.ExitCode); file_gone=$(-not (Test-Path $target))"
exit 0
