<#
.SYNOPSIS
Installs Crabitty for your account from this folder, without the Windows
installer and without administrator rights.

.DESCRIPTION
Copies the programs in this folder to %LOCALAPPDATA%\Programs\Crabitty (or
-Destination), adds that folder to your account's PATH, and adds a Start
menu entry. Run it again from a newer folder to update: if the daemon is
running, it is moved to the new programs and its sessions keep running.
uninstall.ps1, copied beside the programs, removes everything this script
added and leaves your settings and data.

Run it from PowerShell in the unzipped folder:

    powershell -ExecutionPolicy Bypass -File .\install.ps1
#>
param(
    [string]$Destination = ''
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2

# Names of this package; a test of the source tree keeps them in step.
$ProductName = 'Crabitty'
$AppId = 'io.zerkersec.Crabitty'
$Binary = 'crabitty'
$SessionBinary = 'crabitty-session'
$Marker = 'installed-by-script.txt'

if ($Destination -eq '') {
    $Destination = Join-Path $env:LOCALAPPDATA "Programs\$ProductName"
}
$Destination = [IO.Path]::GetFullPath($Destination)
$source = $PSScriptRoot

# The folder of this build's helper programs: the one subfolder that holds
# the session program.
$builds = @(Get-ChildItem -LiteralPath $source -Directory | Where-Object {
        Test-Path -LiteralPath (Join-Path $_.FullName "$SessionBinary.exe")
    })
if ($builds.Count -ne 1 -or -not (Test-Path -LiteralPath (Join-Path $source "$Binary.exe"))) {
    throw "This folder is not an unzipped $ProductName package: run install.ps1 from the folder it came in."
}
$buildId = $builds[0].Name
if ($source.TrimEnd('\') -ieq $Destination.TrimEnd('\')) {
    throw "$ProductName is already installed here. To update, run install.ps1 from the newer unzipped folder."
}

# The Windows installer's copy leaves a registry key of its own: never mix
# the two ways in one folder.
if (Test-Path -LiteralPath "HKCU:\Software\$AppId\Installer") {
    throw "$ProductName is installed with the Windows installer. Remove it in Settings, Apps, first, or update it with the newer installer."
}

$updating = Test-Path -LiteralPath (Join-Path $Destination "$Binary.exe")
if ($updating -and -not (Test-Path -LiteralPath (Join-Path $Destination $Marker))) {
    throw "$Destination holds files this script did not put there; choose another folder with -Destination."
}
New-Item -ItemType Directory -Force -Path $Destination | Out-Null

# The top-level programs may be running (a window): Windows lets a running
# program be renamed, not overwritten, so the old one is moved aside and
# removed when it is no longer in use.
foreach ($f in Get-ChildItem -LiteralPath $source -File) {
    $target = Join-Path $Destination $f.Name
    if (Test-Path -LiteralPath $target) {
        try {
            Remove-Item -LiteralPath $target -Force
        } catch {
            $aside = "$target.old-$([Guid]::NewGuid().ToString('N').Substring(0, 8))"
            Rename-Item -LiteralPath $target -NewName (Split-Path -Leaf $aside)
        }
    }
    Copy-Item -LiteralPath $f.FullName -Destination $target
}
# This build's own folder is new; an older build's folder stays until its
# programs have stopped.
$buildTarget = Join-Path $Destination $buildId
if (Test-Path -LiteralPath $buildTarget) {
    Remove-Item -LiteralPath $buildTarget -Recurse -Force
}
Copy-Item -LiteralPath $builds[0].FullName -Destination $buildTarget -Recurse
Set-Content -LiteralPath (Join-Path $Destination $Marker) -Value "$ProductName build $buildId, installed by install.ps1" -Encoding UTF8

# PATH for this account only. The value is read and written unexpanded so
# that entries such as %USERPROFILE%\bin stay as they are.
$envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
try {
    $path = [string]$envKey.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    $entries = @($path -split ';' | Where-Object { $_ -ne '' })
    $present = $entries | Where-Object { $_.TrimEnd('\') -ieq $Destination.TrimEnd('\') }
    if (-not $present) {
        $entries += $Destination
        $envKey.SetValue('Path', ($entries -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
    }
} finally {
    $envKey.Close()
}
# Tell running programs (Explorer, new consoles) that the environment changed.
Add-Type -Namespace InstallScript -Name Native -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern IntPtr SendMessageTimeoutW(IntPtr hWnd, uint msg, UIntPtr wParam, string lParam, uint flags, uint timeout, out UIntPtr result);
'@
$ignored = [UIntPtr]::Zero
[void][InstallScript.Native]::SendMessageTimeoutW([IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, 'Environment', 0x0002, 5000, [ref]$ignored)

# The application id and the name notifications show as their source (the
# program registers the same itself).
$aumidKey = "HKCU:\Software\Classes\AppUserModelId\$AppId"
New-Item -Path $aumidKey -Force | Out-Null
New-ItemProperty -Path $aumidKey -Name 'DisplayName' -Value $ProductName -PropertyType String -Force | Out-Null

# The Start menu entry, with the application id the program's windows use,
# so that the taskbar groups them under the entry. Written through the
# shell's own interfaces; if that fails, an entry without the id is made.
$programs = [Environment]::GetFolderPath('Programs')
$link = Join-Path $programs "$ProductName.lnk"
$exe = Join-Path $Destination "$Binary.exe"
$withId = $false
try {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;
using System.Text;

namespace InstallScript {
    [ComImport, Guid("00021401-0000-0000-C000-000000000046")]
    class CShellLink { }

    [ComImport, InterfaceType(ComInterfaceType.InterfaceIsIUnknown), Guid("000214F9-0000-0000-C000-000000000046")]
    interface IShellLinkW {
        void GetPath([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder file, int cch, IntPtr findData, uint flags);
        void GetIDList(out IntPtr idl);
        void SetIDList(IntPtr idl);
        void GetDescription([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder name, int cch);
        void SetDescription([MarshalAs(UnmanagedType.LPWStr)] string name);
        void GetWorkingDirectory([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder dir, int cch);
        void SetWorkingDirectory([MarshalAs(UnmanagedType.LPWStr)] string dir);
        void GetArguments([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder args, int cch);
        void SetArguments([MarshalAs(UnmanagedType.LPWStr)] string args);
        void GetHotkey(out short hotkey);
        void SetHotkey(short hotkey);
        void GetShowCmd(out int showCmd);
        void SetShowCmd(int showCmd);
        void GetIconLocation([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder path, int cch, out int icon);
        void SetIconLocation([MarshalAs(UnmanagedType.LPWStr)] string path, int icon);
        void SetRelativePath([MarshalAs(UnmanagedType.LPWStr)] string path, uint reserved);
        void Resolve(IntPtr hwnd, uint flags);
        void SetPath([MarshalAs(UnmanagedType.LPWStr)] string file);
    }

    [StructLayout(LayoutKind.Sequential, Pack = 4)]
    struct PropertyKey {
        public Guid FormatId;
        public uint PropertyId;
    }

    // PROPVARIANT holding a VT_LPWSTR (31); 24 bytes on 64-bit Windows.
    [StructLayout(LayoutKind.Explicit, Size = 24)]
    struct PropVariant {
        [FieldOffset(0)] public ushort VarType;
        [FieldOffset(8)] public IntPtr Pointer;
    }

    [ComImport, InterfaceType(ComInterfaceType.InterfaceIsIUnknown), Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99")]
    interface IPropertyStore {
        void GetCount(out uint count);
        void GetAt(uint index, out PropertyKey key);
        void GetValue(ref PropertyKey key, out PropVariant value);
        void SetValue(ref PropertyKey key, ref PropVariant value);
        void Commit();
    }

    public static class Shortcut {
        public static void Create(string link, string target, string workingDir, string description, string appId) {
            var shellLink = (IShellLinkW)new CShellLink();
            shellLink.SetPath(target);
            shellLink.SetWorkingDirectory(workingDir);
            shellLink.SetDescription(description);
            var store = (IPropertyStore)shellLink;
            // PKEY_AppUserModel_ID
            var key = new PropertyKey { FormatId = new Guid("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3"), PropertyId = 5 };
            var value = new PropVariant { VarType = 31, Pointer = Marshal.StringToCoTaskMemUni(appId) };
            try {
                store.SetValue(ref key, ref value);
                store.Commit();
            } finally {
                Marshal.FreeCoTaskMem(value.Pointer);
            }
            ((IPersistFile)shellLink).Save(link, true);
        }
    }
}
'@
    [InstallScript.Shortcut]::Create($link, $exe, $Destination, "$ProductName terminal", $AppId)
    $withId = $true
} catch {
    Write-Warning "The Start menu entry is made without its application id: $($_.Exception.Message)"
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($link)
    $shortcut.TargetPath = $exe
    $shortcut.WorkingDirectory = $Destination
    $shortcut.Description = "$ProductName terminal"
    $shortcut.Save()
}

# After an update: move a running daemon to the new programs. When no
# daemon runs this fails, which is fine.
if ($updating) {
    $p = Start-Process -FilePath $exe -ArgumentList 'sessiond', '--upgrade' -WindowStyle Hidden -PassThru
    if (-not $p.WaitForExit(120000)) {
        Write-Warning 'Moving the running daemon to the new programs did not finish within two minutes.'
    }
    # Folders of older builds whose programs have stopped are removed; one
    # still in use is removed by a later update.
    foreach ($old in Get-ChildItem -LiteralPath $Destination -Directory) {
        if ($old.Name -eq $buildId) { continue }
        if (-not (Test-Path -LiteralPath (Join-Path $old.FullName "$SessionBinary.exe"))) { continue }
        Remove-Item -LiteralPath $old.FullName -Recurse -Force -ErrorAction SilentlyContinue
    }
    Get-ChildItem -LiteralPath $Destination -File -Filter '*.old-*' | Remove-Item -Force -ErrorAction SilentlyContinue
}

Write-Host "$ProductName (build $buildId) is installed in $Destination."
if (-not $withId) { Write-Host 'The Start menu entry was made without its application id; windows may show as a separate taskbar button.' }
Write-Host "Open a new console and type $Binary, or use the Start menu entry. To remove it, run uninstall.ps1 in that folder."
