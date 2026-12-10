# Command marks for PowerShell on a Windows server reached over ssh.
#
# The terminal sends this text as the ssh command
# `powershell -NoLogo -NoExit -EncodedCommand <base64 of UTF-16LE>`
# (crates/core/src/remote_marks.rs): nothing is written on the server, and
# the base64 word means the same to cmd and to PowerShell as the server's
# default shell. It runs after the person's profiles and wraps the prompt
# function, adding the marks and the folder report and nothing else:
#
#   OSC 133 ; D ; status   command end (before the next prompt)
#   OSC 7 ; file://host/path   the working folder (FileSystem only)
#   OSC 133 ; A ... B      around the prompt text
#   OSC 133 ; C            command output start (PSConsoleHostReadLine,
#                          when PSReadLine is loaded)
#
# No variable of the terminal is read and none is set in the environment.
# Names are neutral. A line that starts with `#` (after blanks) and an
# empty line are removed before the text is sent.
if ($null -eq $global:__MarkUserPrompt) {
    $global:__MarkEsc = [string][char]27
    $global:__MarkBel = [string][char]7
    $global:__MarkLastHistory = -1

    $global:__MarkUserPrompt = $function:prompt
    if ($null -eq $global:__MarkUserPrompt) {
        $global:__MarkUserPrompt = { 'PS ' + $PWD.Path + '> ' }
    }

    function global:prompt {
        # Read the status first: anything run here changes it.
        $ok = $?
        $code = $global:LASTEXITCODE
        $e = $global:__MarkEsc
        $b = $global:__MarkBel
        $out = ''
        $last = Get-History -Count 1
        $id = 0
        if ($null -ne $last) { $id = $last.Id }
        if ($global:__MarkLastHistory -ge 0 -and $id -ne $global:__MarkLastHistory) {
            $status = 0
            if (-not $ok) {
                $status = 1
                if ($code -is [int] -and $code -ne 0) { $status = $code }
            }
            $out += $e + ']133;D;' + $status + $b
        }
        $global:__MarkLastHistory = $id
        if ($PWD.Provider.Name -eq 'FileSystem') {
            $path = $PWD.ProviderPath -replace '\\', '/'
            if (-not $path.StartsWith('/')) { $path = '/' + $path }
            $encoded = ($path -split '/' | ForEach-Object { [uri]::EscapeDataString($_) }) -join '/'
            $out += $e + ']7;file://' + [Environment]::MachineName + $encoded + $b
        }
        $text = & $global:__MarkUserPrompt
        $global:LASTEXITCODE = $code
        $out + $e + ']133;A' + $b + ($text -join '') + $e + ']133;B' + $b
    }

    $global:__MarkUserReadLine = $function:PSConsoleHostReadLine
    if ($null -ne $global:__MarkUserReadLine) {
        function global:PSConsoleHostReadLine {
            $line = & $global:__MarkUserReadLine
            [Console]::Write($global:__MarkEsc + ']133;C' + $global:__MarkBel)
            $line
        }
    }
}
