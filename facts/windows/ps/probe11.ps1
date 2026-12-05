# Probe 11: a value under the per-user Run key, and what (if anything) the
# StartupApproved key holds for it.
$ErrorActionPreference = 'Continue'
function Fact($name, $value) { Write-Output "FACT ${name}: $value" }

$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$approved = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run'
$name = 'FactsProbeRun'
if (-not (Test-Path $run)) { New-Item -Force $run | Out-Null }
Set-ItemProperty -Path $run -Name $name -Value '"C:\Windows\System32\cmd.exe" /d /c exit 0'
Fact 'p11.run_value_read_back' (Get-ItemProperty -Path $run -Name $name -ErrorAction SilentlyContinue).$name

function Approved {
    if (-not (Test-Path $approved)) { return 'key absent' }
    $v = (Get-ItemProperty -Path $approved -Name $name -ErrorAction SilentlyContinue).$name
    if ($null -eq $v) {
        $names = (Get-Item $approved).Property -join ','
        return "key present, no value for it (values: $names)"
    }
    return 'value ' + (($v | ForEach-Object { '{0:x2}' -f $_ }) -join '')
}
Fact 'p11.startup_approved_right_after' (Approved)
Start-Sleep -Seconds 5
Fact 'p11.startup_approved_5s_later' (Approved)

Remove-ItemProperty -Path $run -Name $name -ErrorAction SilentlyContinue
$left = (Get-ItemProperty -Path $run -Name $name -ErrorAction SilentlyContinue).$name
Fact 'p11.removed' ($null -eq $left)
Fact 'p11.startup_approved_after_removal' (Approved)
exit 0
