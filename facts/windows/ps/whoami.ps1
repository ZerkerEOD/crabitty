# Probe 4: whose runner is it. The token facts come from the probe program;
# this adds UAC settings, the Windows build and the logon service.
$ErrorActionPreference = 'Continue'
function Fact($name, $value) { Write-Output "FACT ${name}: $value" }

& $env:FACTS_EXE whoami p4

$policy = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System' -ErrorAction SilentlyContinue
Fact 'p4.uac_enable_lua' $policy.EnableLUA
Fact 'p4.uac_consent_prompt_behavior_admin' $policy.ConsentPromptBehaviorAdmin
Fact 'p4.uac_filter_administrator_token' $policy.FilterAdministratorToken
$nt = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
Fact 'p4.windows' "$($nt.ProductName) $($nt.DisplayVersion) build $($nt.CurrentBuild).$($nt.UBR)"
Fact 'p4.account' "$env:USERDOMAIN\$env:USERNAME"
Fact 'p4.user_interactive' ([Environment]::UserInteractive)
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
Fact 'p4.in_administrator_role' $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
$seclogon = Get-Service seclogon -ErrorAction SilentlyContinue
Fact 'p4.secondary_logon_service' "$($seclogon.Status) $($seclogon.StartType)"
Fact 'p4.explorer_running' ([bool](Get-Process explorer -ErrorAction SilentlyContinue))
Fact 'p4.powershell7' $PSVersionTable.PSVersion
exit 0
