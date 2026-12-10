# @NAME@ shell integration for PowerShell 7 and Windows PowerShell 5.1
# (docs/specs/daily-driver.md section 7).
#
# Passed as the text of `-NoExit -Command`, which runs after the user's
# profiles. It is passed as text, not as a script file, so it runs under
# every execution policy (about_Execution_Policies: Restricted permits
# individual commands but no script files). It wraps the prompt function:
#
#   OSC 133 ; D ; status   command end (before the next prompt)
#   OSC 7 ; file://host/path   the working directory (FileSystem only)
#   OSC 133 ; A ... B      around the prompt text
#   OSC 133 ; C            command output start (PSConsoleHostReadLine,
#                          when PSReadLine is loaded)
#
# With the pane's secret (in @PREFIX@_JOBS_TOKEN, removed from the
# environment here so programs started later do not inherit it; the
# profiles have run already), every mark carries the option k=<secret>
# after its letter (after D's status), so the terminal tells this shell's
# marks from those of programs it runs. Programs that do not know the
# option ignore it.
#
# Nothing here evaluates data, writes files or uses the network. It uses
# no double quotes, so it survives Windows command-line quoting unchanged.
if ($null -eq $global:__@NAME@_UserPrompt) {
    $global:__@NAME@_Esc = [string][char]27
    $global:__@NAME@_Bel = [string][char]7
    $global:__@NAME@_LastHistory = -1
    $global:__@NAME@_Mk = ''
    $__@NAME@_secret = [Environment]::GetEnvironmentVariable('@PREFIX@_JOBS_TOKEN')
    if ($null -ne $__@NAME@_secret) {
        # Remove-Item, not [Environment]::SetEnvironmentVariable(name, $null):
        # PowerShell passes $null to a string parameter as an empty string,
        # and since .NET 9 (PowerShell 7.5) an empty string sets an empty
        # variable where it used to remove it: the name would stay in the
        # environment of every program started here.
        Remove-Item -LiteralPath 'Env:\@PREFIX@_JOBS_TOKEN' -ErrorAction SilentlyContinue
        if ($__@NAME@_secret -cmatch '^[0-9a-f]{32}$') {
            $global:__@NAME@_Mk = ';k=' + $__@NAME@_secret
        }
    }
    Remove-Variable -Name __@NAME@_secret

    $global:__@NAME@_UserPrompt = $function:prompt
    if ($null -eq $global:__@NAME@_UserPrompt) {
        $global:__@NAME@_UserPrompt = { 'PS ' + $PWD.Path + '> ' }
    }

    function global:prompt {
        # Read the status first: anything run here changes it.
        $ok = $?
        $code = $global:LASTEXITCODE
        $e = $global:__@NAME@_Esc
        $b = $global:__@NAME@_Bel
        $out = ''
        $last = Get-History -Count 1
        $id = 0
        if ($null -ne $last) { $id = $last.Id }
        if ($global:__@NAME@_LastHistory -ge 0 -and $id -ne $global:__@NAME@_LastHistory) {
            $status = 0
            if (-not $ok) {
                $status = 1
                if ($code -is [int] -and $code -ne 0) { $status = $code }
            }
            $out += $e + ']133;D;' + $status + $global:__@NAME@_Mk + $b
        }
        $global:__@NAME@_LastHistory = $id
        if ($PWD.Provider.Name -eq 'FileSystem') {
            $path = $PWD.ProviderPath -replace '\\', '/'
            if (-not $path.StartsWith('/')) { $path = '/' + $path }
            $encoded = ($path -split '/' | ForEach-Object { [uri]::EscapeDataString($_) }) -join '/'
            $out += $e + ']7;file://' + [Environment]::MachineName + $encoded + $b
        }
        $text = & $global:__@NAME@_UserPrompt
        $global:LASTEXITCODE = $code
        $mk = $global:__@NAME@_Mk
        $out + $e + ']133;A' + $mk + $b + ($text -join '') + $e + ']133;B' + $mk + $b
    }

    $global:__@NAME@_UserReadLine = $function:PSConsoleHostReadLine
    if ($null -ne $global:__@NAME@_UserReadLine) {
        function global:PSConsoleHostReadLine {
            $line = & $global:__@NAME@_UserReadLine
            [Console]::Write($global:__@NAME@_Esc + ']133;C' + $global:__@NAME@_Mk + $global:__@NAME@_Bel)
            $line
        }
    }
}
