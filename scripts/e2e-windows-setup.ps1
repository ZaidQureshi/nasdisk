<#
.SYNOPSIS
    nasdisk setup and remove end to end on Windows: a drive set up in one
    go, used, unmounted and mounted, removed, and set up again on the same
    volume, with `nasdisk ram-target` standing in for the NAS.

.DESCRIPTION
    The NAS is a RAM disk iSCSI target on the loopback address that needs
    CHAP, with a vendor of its own so that Windows takes it for a NAS disk
    and not for a nasdisk drive. The script checks what the nasdisk app
    relies on: nas-find sees the volume, setup refuses requests it should
    refuse without changing anything, undoes what it did when a step fails,
    makes a drive with an NTFS volume at the letter asked for, drives lists
    it, stop and service start unmount and mount it with its files kept,
    the account that set it up mounts and unmounts it without administrator
    rights (and allow-mount lets an account do that), remove writes
    everything back and deletes what setup made, and setup on the same
    volume again keeps its files. app-install puts nasdisk and the app in
    Program Files (over a nasdisk.exe that a drive runs) with a Start menu
    entry and an entry under Installed apps, and app-uninstall takes them
    away once no drives are left.

    Needs administrator rights and the Microsoft iSCSI Initiator. It changes
    the computer: it installs and removes the services nasdisk-e2e and
    nasdisk-e2e-again, installs and uninstalls nasdisk in Program
    Files\nasdisk (leaving a file there for Windows to delete when it
    restarts), and writes to ProgramData\nasdisk. For CI runners and test
    machines, not a PC in use.

.PARAMETER Exe
    nasdisk.exe to test.

.PARAMETER Out
    Folder for the logs and summary.md.
#>
param(
    [Parameter(Mandatory)] [string] $Exe,
    [Parameter(Mandatory)] [string] $Out
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 1

New-Item -ItemType Directory -Force -Path $Out | Out-Null
$Exe = (Resolve-Path $Exe).Path
$Summary = Join-Path $Out 'summary.md'
"## nasdisk setup and remove (Windows)`n`n| result | check | detail |`n|---|---|---|" | Set-Content $Summary
$script:Failed = 0
$script:Runs = 0

function Result([bool] $Ok, [string] $Check, [string] $Detail = '') {
    $r = if ($Ok) { 'PASS' } else { 'FAIL' }
    if (-not $Ok) { $script:Failed++ }
    $d = ($Detail -replace '\|', '/' -replace "`r?`n", ' ').Trim()
    if ($d.Length -gt 300) { $d = $d.Substring(0, 300) + '...' }
    "| $r | $Check | $d |" | Add-Content $Summary
    Write-Host "$r  $Check  $d"
}

# Runs nasdisk with a request on standard input; keeps its output in $Out.
function Invoke-Nasdisk([string] $Name, [string[]] $Arguments, [string] $InputText = '', [string] $Program = $Exe) {
    $psi = [System.Diagnostics.ProcessStartInfo]::new($Program)
    foreach ($a in $Arguments) { $psi.ArgumentList.Add($a) }
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $p = [System.Diagnostics.Process]::Start($psi)
    $stderr = $p.StandardError.ReadToEndAsync()
    if ($InputText) { $p.StandardInput.Write($InputText) }
    $p.StandardInput.Close()
    $stdout = $p.StandardOutput.ReadToEnd()
    $p.WaitForExit()
    $script:Runs++
    $r = [pscustomobject]@{ Code = $p.ExitCode; Out = $stdout; Err = $stderr.Result }
    $log = Join-Path $Out ('{0:d2}-{1}.txt' -f $script:Runs, $Name)
    "> nasdisk $($Arguments -join ' ') (exit $($r.Code))`n$($r.Out)`n--- stderr`n$($r.Err)" | Set-Content $log
    $r
}

# The line a run ended with: "done: ..." or "error: ...".
function Outcome($Run) {
    $m = [regex]::Matches($Run.Out, '(?m)^(done|error): .*$')
    if ($m.Count -gt 0) { $m[$m.Count - 1].Value.Trim() } else { "(no outcome; exit $($Run.Code)) $($Run.Err)".Trim() }
}

function Request([System.Collections.IDictionary] $Pairs) {
    (($Pairs.GetEnumerator() | ForEach-Object { "$($_.Key) = $($_.Value)" }) -join "`n") + "`nend`n"
}

function Wait-Until([scriptblock] $Test, [int] $Seconds) {
    $t = [Diagnostics.Stopwatch]::StartNew()
    while ($t.Elapsed.TotalSeconds -lt $Seconds) {
        if (& $Test) { return $true }
        Start-Sleep -Milliseconds 500
    }
    & $Test
}

function Get-Drives {
    ((Invoke-Nasdisk 'drives' @('drives', '--json')).Out | ConvertFrom-Json).drives
}

# Runs a program as this account without its administrator rights, as UAC's
# filtered token has it: the Administrators group for deny only, no
# privileges but bypass traverse checking, the account as the owner of what
# it makes, medium integrity. Standard input and output are files; the
# program gets no console.
Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class StandardUser {
    [StructLayout(LayoutKind.Sequential)]
    struct SidAndAttributes { public IntPtr Sid; public uint Attributes; }

    [StructLayout(LayoutKind.Sequential)]
    struct SecurityAttributes { public int nLength; public IntPtr lpSecurityDescriptor; public int bInheritHandle; }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct StartupInfo {
        public int cb; public string lpReserved; public string lpDesktop; public string lpTitle;
        public int dwX; public int dwY; public int dwXSize; public int dwYSize;
        public int dwXCountChars; public int dwYCountChars; public int dwFillAttribute; public int dwFlags;
        public short wShowWindow; public short cbReserved2; public IntPtr lpReserved2;
        public IntPtr hStdInput; public IntPtr hStdOutput; public IntPtr hStdError;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct ProcessInformation { public IntPtr hProcess; public IntPtr hThread; public int dwProcessId; public int dwThreadId; }

    [DllImport("kernel32.dll")] static extern IntPtr GetCurrentProcess();
    [DllImport("kernel32.dll", SetLastError = true)] static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr mem);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern IntPtr CreateFileW(string name,
        uint access, uint share, ref SecurityAttributes security, uint disposition, uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError = true)] static extern uint WaitForSingleObject(IntPtr h, uint ms);
    [DllImport("kernel32.dll", SetLastError = true)] static extern bool GetExitCodeProcess(IntPtr h, out uint code);
    [DllImport("kernel32.dll", SetLastError = true)] static extern bool TerminateProcess(IntPtr h, uint code);
    [DllImport("advapi32.dll", SetLastError = true)] static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool ConvertStringSidToSid(string sid, out IntPtr psid);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string sddl, uint revision, out IntPtr sd, IntPtr size);
    [DllImport("advapi32.dll", SetLastError = true)] static extern bool GetSecurityDescriptorDacl(IntPtr sd, out bool present,
        out IntPtr dacl, out bool defaulted);
    [DllImport("advapi32.dll")] static extern int GetLengthSid(IntPtr sid);
    [DllImport("advapi32.dll", SetLastError = true)] static extern bool CreateRestrictedToken(IntPtr existing, uint flags,
        uint disableCount, SidAndAttributes[] disable, uint deleteCount, IntPtr deletePrivileges, uint restrictCount,
        IntPtr restrict, out IntPtr newToken);
    [DllImport("advapi32.dll", SetLastError = true)] static extern bool SetTokenInformation(IntPtr token, int infoClass,
        ref SidAndAttributes info, int length);
    // For TOKEN_OWNER and TOKEN_DEFAULT_DACL: each holds one pointer.
    [DllImport("advapi32.dll", SetLastError = true, EntryPoint = "SetTokenInformation")] static extern bool SetTokenPointer(
        IntPtr token, int infoClass, ref IntPtr info, int length);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool CreateProcessAsUser(
        IntPtr token, string application, StringBuilder commandLine, IntPtr processAttributes, IntPtr threadAttributes,
        bool inherit, uint flags, IntPtr environment, string directory, ref StartupInfo startup, out ProcessInformation info);

    static IntPtr Sid(string text) {
        IntPtr sid;
        if (!ConvertStringSidToSid(text, out sid)) throw new Win32Exception();
        return sid;
    }

    // Runs `program` with `arguments` as the account `sid` (this process's
    // own account) without its administrator rights; returns its exit code.
    public static int Run(string sid, string program, string arguments, string inputPath, string outputPath, int timeoutMs) {
        IntPtr token, restricted, sd = IntPtr.Zero, input = new IntPtr(-1), output = new IntPtr(-1);
        IntPtr admins = Sid("S-1-5-32-544"), user = Sid(sid), medium = Sid("S-1-16-8192");
        // TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT
        if (!OpenProcessToken(GetCurrentProcess(), 0x1 | 0x2 | 0x8 | 0x80, out token)) throw new Win32Exception();
        var pi = new ProcessInformation();
        try {
            var disable = new[] { new SidAndAttributes { Sid = admins, Attributes = 0 } };
            // DISABLE_MAX_PRIVILEGE
            if (!CreateRestrictedToken(token, 0x1, 1, disable, 0, IntPtr.Zero, 0, IntPtr.Zero, out restricted)) throw new Win32Exception();
            try {
                // An administrator's token makes the Administrators group the
                // owner of what the program makes, and gives only that group
                // and SYSTEM access to it (the default DACL). With the group
                // for deny only, the program could not use its own process
                // (it fails to start, STATUS_DLL_INIT_FAILED). UAC's filtered
                // token gives both to the account: so does this one.
                if (!SetTokenPointer(restricted, 4, ref user, IntPtr.Size)) throw new Win32Exception();
                if (!ConvertStringSecurityDescriptorToSecurityDescriptorW("D:(A;;GA;;;" + sid + ")(A;;GA;;;SY)", 1, out sd, IntPtr.Zero))
                    throw new Win32Exception();
                bool present, defaulted;
                IntPtr dacl;
                if (!GetSecurityDescriptorDacl(sd, out present, out dacl, out defaulted)) throw new Win32Exception();
                if (!SetTokenPointer(restricted, 6, ref dacl, IntPtr.Size)) throw new Win32Exception();
                // TOKEN_MANDATORY_LABEL (a SID_AND_ATTRIBUTES) with SE_GROUP_INTEGRITY, for TokenIntegrityLevel.
                var label = new SidAndAttributes { Sid = medium, Attributes = 0x20 };
                if (!SetTokenInformation(restricted, 25, ref label, Marshal.SizeOf(label) + GetLengthSid(medium))) throw new Win32Exception();

                var inherit = new SecurityAttributes { nLength = Marshal.SizeOf(typeof(SecurityAttributes)), bInheritHandle = 1 };
                // GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING
                input = CreateFileW(inputPath, 0x80000000, 1, ref inherit, 3, 0, IntPtr.Zero);
                if (input == new IntPtr(-1)) throw new Win32Exception();
                // GENERIC_WRITE, FILE_SHARE_READ, CREATE_ALWAYS
                output = CreateFileW(outputPath, 0x40000000, 1, ref inherit, 2, 0, IntPtr.Zero);
                if (output == new IntPtr(-1)) throw new Win32Exception();
                var si = new StartupInfo();
                si.cb = Marshal.SizeOf(si);
                si.dwFlags = 0x100;  // STARTF_USESTDHANDLES
                si.hStdInput = input;
                si.hStdOutput = output;
                si.hStdError = output;
                // DETACHED_PROCESS: no console.
                if (!CreateProcessAsUser(restricted, program, new StringBuilder("\"" + program + "\" " + arguments), IntPtr.Zero,
                        IntPtr.Zero, true, 0x8, IntPtr.Zero, null, ref si, out pi)) throw new Win32Exception();
                if (WaitForSingleObject(pi.hProcess, (uint)timeoutMs) != 0) {
                    TerminateProcess(pi.hProcess, 1);
                    throw new TimeoutException(program + " " + arguments);
                }
                uint code;
                if (!GetExitCodeProcess(pi.hProcess, out code)) throw new Win32Exception();
                return (int)code;
            } finally {
                CloseHandle(restricted);
            }
        } finally {
            if (pi.hProcess != IntPtr.Zero) CloseHandle(pi.hProcess);
            if (pi.hThread != IntPtr.Zero) CloseHandle(pi.hThread);
            if (input != new IntPtr(-1)) CloseHandle(input);
            if (output != new IntPtr(-1)) CloseHandle(output);
            CloseHandle(token);
            if (sd != IntPtr.Zero) LocalFree(sd);
            LocalFree(admins);
            LocalFree(user);
            LocalFree(medium);
        }
    }
}
'@

# Runs the installed nasdisk as this account without administrator rights,
# with a request on standard input; keeps its output in $Out.
function Invoke-AsStandardUser([string] $Name, [string[]] $Arguments, [string] $InputText = '') {
    $script:Runs++
    $base = Join-Path $StdDir ('{0:d2}-{1}' -f $script:Runs, $Name)
    Set-Content -Path "$base.in" -Value $InputText -NoNewline
    $installed = Join-Path $env:ProgramFiles 'nasdisk\nasdisk.exe'
    $code = [StandardUser]::Run($Sid, $installed, ($Arguments -join ' '), "$base.in", "$base.out", 300000)
    $text = [string](Get-Content "$base.out" -Raw -ErrorAction SilentlyContinue)
    "> nasdisk $($Arguments -join ' '), without administrator rights (exit $code)`n$text" |
        Set-Content (Join-Path $Out ('{0:d2}-{1}.txt' -f $script:Runs, $Name))
    [pscustomobject]@{ Code = $code; Out = $text; Err = '' }
}

# Runs nasdisk with --pipe, as the app does (without the prompt: this
# script has administrator rights already): the request goes in through a
# pipe this script makes, and everything nasdisk prints comes back through
# it.
function Invoke-Through-Pipe([string] $Name, [string[]] $Arguments, [string] $InputText) {
    $pipeName = 'nasdisk-' + [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(16)).ToLower()
    $server = [IO.Pipes.NamedPipeServerStream]::new($pipeName, [IO.Pipes.PipeDirection]::InOut, 1)
    try {
        $p = Start-Process -FilePath $Exe -ArgumentList ($Arguments + @('--pipe', $pipeName)) -PassThru -NoNewWindow
        $null = $p.Handle  # keeps the exit code readable once it has exited
        $connected = $server.WaitForConnectionAsync()
        if (-not $connected.Wait(30000)) { throw "nasdisk did not open the pipe" }
        $bytes = [Text.Encoding]::UTF8.GetBytes($InputText)
        $server.Write($bytes, 0, $bytes.Length)
        $server.Flush()
        $text = [IO.StreamReader]::new($server).ReadToEnd()
        $p.WaitForExit()
    } finally {
        $server.Dispose()
    }
    $script:Runs++
    "> nasdisk $($Arguments -join ' ') --pipe (exit $($p.ExitCode))`n$text" |
        Set-Content (Join-Path $Out ('{0:d2}-{1}.txt' -f $script:Runs, $Name))
    [pscustomobject]@{ Code = $p.ExitCode; Out = $text; Err = '' }
}

function Get-DrivesAsStandardUser([string] $Name) {
    $r = Invoke-AsStandardUser $Name @('drives', '--json')
    if ($r.Code -ne 0) { return $null }
    ($r.Out | ConvertFrom-Json).drives
}

$ProgramData = Join-Path $env:ProgramData 'nasdisk'
$Conf = Join-Path $ProgramData 'e2e.conf'
$NasPort = 3270
$NasTarget = 'iqn.2026-12.test.e2e:nas-volume'
$NasSerial = 'E2ENAS0001'
$NasUser = 'e2e-user'
$NasSecret = 'E2eNasSecret42'
$NasSecretFile = Join-Path $Out 'nas-secret.txt'
# Writing a size here makes the stand-in NAS's volume bigger, as making a
# zvol bigger on a NAS does.
$NasSizeFile = Join-Path $Out 'nas-size.txt'
$NasSecret | Set-Content -Path $NasSecretFile -NoNewline
$nas = $null
# This account, and the entry that lets it mount and unmount a drive in the
# service's permissions, as sc sdshow writes it: Windows writes some
# accounts by a short name, such as LA for the computer's own Administrator
# account (a CI runner's account is that one).
$Sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$shown = [Security.AccessControl.RawSecurityDescriptor]::new("D:(A;;GA;;;$Sid)").GetSddlForm('Access')
$Written = if ($shown -match '^D:\(A;;GA;;;([^)]+)\)$') { $Matches[1] } else { $Sid }
$MountAce = "(A;;CCLCSWRPLOCRRC;;;$Written)"
Write-Host "This account: $Sid, written as $Written"
$StdDir = Join-Path $Out 'standard-user'
New-Item -ItemType Directory -Force -Path $StdDir | Out-Null
$Installed = Join-Path $env:ProgramFiles 'nasdisk'
$Link = Join-Path ([Environment]::GetFolderPath('CommonPrograms')) 'nasdisk.lnk'
$UninstallKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\nasdisk'
# A download of another build: nasdisk.exe with a byte after its end, and a
# stand-in for the app.
$Download = Join-Path $Out 'download'
$NewExe = Join-Path $Download 'nasdisk.exe'

# The files of $Dir that Windows deletes when it restarts.
function Get-DeletedAtRestart([string] $Dir) {
    $pending = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager' -Name PendingFileRenameOperations -ErrorAction SilentlyContinue).PendingFileRenameOperations
    @(Get-ChildItem $Dir -Filter '*.old' -ErrorAction SilentlyContinue | Where-Object { $n = $_.Name; $pending | Where-Object { $_ -like "*\$n" } } | ForEach-Object Name)
}

try {
    & $Exe --version
    Write-Host (Get-CimInstance Win32_OperatingSystem).Caption

    # Where the cache goes: the suitable local disk with the most room.
    $disks = ((Invoke-Nasdisk 'local-disks' @('local-disks', '--json')).Out | ConvertFrom-Json).disks
    $disks | Format-Table root, file_system, free_bytes, bus, kind, model, unsuitable -AutoSize | Out-String | Write-Host
    $cacheDisk = $disks | Where-Object { -not $_.unsuitable -and $_.free_bytes -gt 8GB } |
        Sort-Object free_bytes -Descending | Select-Object -First 1
    Result ([bool]$cacheDisk) 'local-disks lists a disk for the cache' $(if ($cacheDisk) { "$($cacheDisk.root) ($($cacheDisk.kind))" } else { 'none suitable' })
    if (-not $cacheDisk) { throw 'no local disk can hold the cache' }

    # Two free drive letters.
    $used = (Get-PSDrive -PSProvider FileSystem).Name
    $letters = [char[]]([int][char]'N'..[int][char]'Y') | Where-Object { $used -notcontains [string]$_ } | Select-Object -First 2
    $L1 = "$($letters[0]):"
    $L2 = "$($letters[1]):"

    # The NAS.
    $nas = Start-Process -FilePath $Exe -PassThru -NoNewWindow `
        -RedirectStandardOutput (Join-Path $Out 'ram-target.out') -RedirectStandardError (Join-Path $Out 'ram-target.log') `
        -ArgumentList @('ram-target', '--listen', "127.0.0.1:$NasPort", '--size', '6G', '--max-size', '10G',
            '--resize-file', "`"$NasSizeFile`"", '--block-size', '4096',
            '--vendor', 'TESTNAS', '--serial', $NasSerial, '--iqn', $NasTarget,
            '--chap-user', $NasUser, '--chap-secret-file', "`"$NasSecretFile`"")
    $up = Wait-Until { (Get-Content (Join-Path $Out 'ram-target.log') -Raw -ErrorAction SilentlyContinue) -match 'serving a' } 15
    Result $up 'the stand-in NAS serves'
    if (-not $up) { throw 'ram-target did not start' }

    # nas-find, as the app runs it (no administrator rights needed).
    $r = Invoke-Nasdisk 'nas-find' @('nas-find', '--portal', "127.0.0.1:$NasPort", '--chap-user', $NasUser, '--json') "$NasSecret`n"
    $vol = if ($r.Code -eq 0) { ($r.Out | ConvertFrom-Json).volumes | Where-Object { $_.target -eq $NasTarget } } else { $null }
    Result ($vol -and $vol.serial -eq $NasSerial -and $vol.contents.kind -eq 'blank') 'nas-find shows the blank volume' $(if ($vol) { "$($vol.serial) $($vol.contents.kind) $($vol.size_bytes)" } else { "$($r.Out) $($r.Err)" })

    $req = [ordered]@{
        name            = 'e2e'
        nas_portal      = "127.0.0.1:$NasPort"
        nas_target      = $NasTarget
        nas_serial      = $NasSerial
        nas_chap_user   = $NasUser
        nas_chap_secret = $NasSecret
        cache_dir       = $cacheDisk.root
        cache_size      = '2G'
        log_size        = '256M'
        format          = 'yes'
        mount_at        = $L1
        label           = 'E2E Drive'
    }
    function With([hashtable] $Changes) {
        $c = [ordered]@{}
        foreach ($k in $req.Keys) { $c[$k] = $req[$k] }
        foreach ($k in $Changes.Keys) { if ($null -eq $Changes[$k]) { $c.Remove($k) } else { $c[$k] = $Changes[$k] } }
        $c
    }

    # A settings folder that is there already, holding the status file of a
    # drive that an older nasdisk serves: it gets the folder's permissions,
    # which let everyone read it. Setting up another drive must keep it so.
    $older = Join-Path $ProgramData 'e2e-older.status'
    $olderFolder = -not (Test-Path $ProgramData)
    if ($olderFolder) {
        New-Item -ItemType Directory -Path $ProgramData -Force | Out-Null
        'state = serving' | Set-Content -Path $older
    }

    # A step that fails is undone: a wrong CHAP secret fails at the login.
    $r = Invoke-Nasdisk 'setup-wrong-secret' @('setup') (Request (With @{ nas_chap_secret = 'WrongSecret123' }))
    $left = @($Conf, (Join-Path $ProgramData 'e2e-nas-chap.txt')) | Where-Object { Test-Path $_ }
    $session = Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $NasTarget }
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'log in' -and -not $left -and -not $session) 'a setup that fails is undone' "$(Outcome $r); left: $($left -join ', ')"

    # Refused before anything changes.
    $r = Invoke-Nasdisk 'setup-bad-name' @('setup') (Request (With @{ name = 'my drive' }))
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'drive name') 'a bad name is refused' (Outcome $r)
    $r = Invoke-Nasdisk 'setup-blank-no-format' @('setup') (Request (With @{ format = 'no' }))
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'needs format = yes' -and -not (Test-Path $Conf)) 'a blank volume needs format = yes' (Outcome $r)

    # The drive.
    $t = [Diagnostics.Stopwatch]::StartNew()
    $r = Invoke-Nasdisk 'setup' @('setup') (Request $req)
    Result ($r.Code -eq 0 -and (Outcome $r) -match '^done: ') 'setup makes a new drive' ("{0} ({1:n0} s)" -f (Outcome $r), $t.Elapsed.TotalSeconds)
    $steps = [regex]::Matches($r.Out, '(?m)^step: (.*)$') | ForEach-Object { $_.Groups[1].Value.Trim() }
    Write-Host ("steps: " + ($steps -join ' / '))
    $v = Get-Volume -DriveLetter $L1[0] -ErrorAction SilentlyContinue
    Result ($v -and $v.FileSystem -eq 'NTFS' -and $v.FileSystemLabel -eq 'E2E Drive' -and $v.AllocationUnitSize -eq 16384) "an NTFS volume is at $L1" $(if ($v) { "$($v.FileSystem) '$($v.FileSystemLabel)' $($v.AllocationUnitSize) $($v.Size)" } else { 'no volume' })
    $d = Get-Drives | Where-Object { $_.name -eq 'e2e' }
    $at = if ($d) { @($d.volumes | ForEach-Object { $_.at }) -join ', ' } else { '' }
    Result ($d -and $d.service_state -eq 'running' -and $d.start_at_boot -eq $true -and $at -match "^$L1") 'drives lists it, running, mounted at startup' "$($d.service_state) at_boot=$($d.start_at_boot) at=$at"
    Result ((Get-Service MSiSCSI).StartType -eq 'Automatic') 'the iSCSI Initiator service starts at boot' (Get-Service MSiSCSI).StartType
    $acl = (Get-Acl (Join-Path $ProgramData 'e2e-nas-chap.txt')).Access | ForEach-Object { $_.IdentityReference.Value }
    Result (-not ($acl -match 'Users|Everyone|Authenticated')) 'the NAS secret file is for administrators only' ($acl -join ', ')
    if ($olderFolder) {
        $acl = (Get-Acl $older).Access | ForEach-Object { "$($_.IdentityReference.Value):$($_.FileSystemRights)" }
        Result ([bool]($acl -match '^BUILTIN\\Users:.*Read')) "an older drive's status file stays readable for everyone" ($acl -join ', ')
    } else {
        Write-Host "skipped: $ProgramData was there before this test, so the older-drive check does not apply"
    }

    # Files on it survive an unmount and a mount (what the app's buttons do).
    $data = [byte[]]::new(48MB)
    [System.Random]::new(7).NextBytes($data)
    $file = "$L1\e2e.bin"
    [IO.File]::WriteAllBytes($file, $data)
    $hash = (Get-FileHash $file).Hash
    $r = Invoke-Nasdisk 'stop' @('stop', '-c', $Conf)
    Result ($r.Code -eq 0 -and -not (Test-Path "$L1\")) 'stop unmounts it' "exit $($r.Code)"
    $r = Invoke-Nasdisk 'start' @('service', 'start', '-c', $Conf)
    $back = Wait-Until { Test-Path $file } 60
    Result ($r.Code -eq 0 -and $back -and (Get-FileHash $file).Hash -eq $hash) 'service start mounts it again, with the file' "exit $($r.Code)"

    # The account that set it up mounts and unmounts it without
    # administrator rights, as the app does.
    $sd = (& sc.exe sdshow nasdisk-e2e) -join ''
    Result ($sd.Contains($MountAce) -and $steps -contains 'Letting this account mount and unmount the drive') 'setup lets its account start and stop the service' $sd
    $d = Get-DrivesAsStandardUser 'drives-standard' | Where-Object { $_.name -eq 'e2e' }
    Result ($d -and $d.mount_without_admin -eq $true -and $d.settings) 'without administrator rights, drives reads its settings and says it mounts without them' "$(if ($d) { "mount_without_admin=$($d.mount_without_admin) settings=$([bool]$d.settings)" } else { 'not listed' })"
    $r = Invoke-AsStandardUser 'unmount-standard' @('unmount') "name = e2e`nend`n"
    Result ($r.Code -eq 0 -and (Outcome $r) -match '^done: ' -and -not (Test-Path "$L1\")) 'without administrator rights, unmount unmounts it' (Outcome $r)
    $r = Invoke-AsStandardUser 'mount-standard' @('mount') "name = e2e`nend`n"
    $back = Wait-Until { Test-Path $file } 60
    Result ($r.Code -eq 0 -and (Outcome $r) -match '^done: ' -and $back -and (Get-FileHash $file).Hash -eq $hash) 'without administrator rights, mount mounts it, with the file' (Outcome $r)

    # Without that permission (a drive set up by hand), mounting needs
    # administrator rights, and allow-mount gives the account it.
    $plain = ($sd.Replace($MountAce, '')) -replace 'S:.*$', ''
    & sc.exe sdset nasdisk-e2e $plain | Out-Null
    $d = Get-DrivesAsStandardUser 'drives-standard-denied' | Where-Object { $_.name -eq 'e2e' }
    Result ($d -and $d.mount_without_admin -eq $false) 'without the permission, drives says mounting needs administrator rights' "$(if ($d) { "mount_without_admin=$($d.mount_without_admin)" } else { 'not listed' })"
    $r = Invoke-Nasdisk 'unmount-admin' @('unmount') "name = e2e`nend`n"
    $r = Invoke-AsStandardUser 'mount-standard-denied' @('mount') "name = e2e`nend`n"
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'denied' -and -not (Test-Path "$L1\")) 'without the permission, mount is refused' (Outcome $r)
    # Through a pipe, as the app asks: the account is the one that runs the
    # pipe's other end.
    $r = Invoke-Through-Pipe 'allow-mount' @('allow-mount') "name = e2e`nend`n"
    $sd = (& sc.exe sdshow nasdisk-e2e) -join ''
    Result ($r.Code -eq 0 -and (Outcome $r) -match '^done: ' -and $sd.Contains($MountAce) -and $r.Out -notmatch 'Cannot (open|tell)') 'allow-mount, through a pipe, gives the account the permission' (Outcome $r)
    $r = Invoke-AsStandardUser 'mount-standard-allowed' @('mount') "name = e2e`nend`n"
    $back = Wait-Until { Test-Path $file } 60
    Result ($r.Code -eq 0 -and $back -and (Get-FileHash $file).Hash -eq $hash) 'then mount works without administrator rights' (Outcome $r)

    # A new cache of another size. Everything is written back first, so it
    # is refused while a program has a file open on the drive, and then
    # nothing changes.
    function Get-Setting([string] $Key) {
        ((Get-Content $Conf | Where-Object { $_ -like "$Key = *" } | Select-Object -First 1) -replace "^$Key = ", '').Trim()
    }
    $oldCache = Get-Setting 'cache_path'
    $oldSize = (Get-Item $oldCache).Length
    $oldSetting = Get-Setting 'cache_size'
    $open = [IO.File]::Open($file, 'Open', 'Read', 'ReadWrite')
    try {
        $r = Invoke-Nasdisk 'resize-cache-busy' @('resize-cache') "name = e2e`ncache_size = 3G`nlog_size = 512M`nend`n"
    } finally {
        $open.Dispose()
    }
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'refused' -and (Test-Path $file) -and (Get-Item $oldCache).Length -eq $oldSize -and (Get-Setting 'cache_size') -eq $oldSetting) 'resize-cache is refused while a file on the drive is open' (Outcome $r)
    $r = Invoke-Nasdisk 'resize-cache' @('resize-cache') "name = e2e`ncache_size = 3G`nlog_size = 512M`nend`n"
    $back = Wait-Until { Test-Path $file } 60
    Result ($r.Code -eq 0 -and (Outcome $r) -match '^done: ' -and $back -and (Get-FileHash $file).Hash -eq $hash -and (Get-Item $oldCache).Length -eq 3GB -and (Get-Setting 'log_size') -eq [string]512MB) 'resize-cache makes a 3G cache with a 512M write log and mounts the drive again, with the file' (Outcome $r)
    # On another disk, where the runner has one with room.
    $other = $disks | Where-Object { -not $_.unsuitable -and $_.free_bytes -gt 6GB -and $_.root -ne $cacheDisk.root } | Select-Object -First 1
    if ($other) {
        $r = Invoke-Nasdisk 'resize-cache-move' @('resize-cache') "name = e2e`ncache_size = 2G`ncache_dir = $($other.root)`nend`n"
        $newCache = Get-Setting 'cache_path'
        $back = Wait-Until { Test-Path $file } 60
        Result ($r.Code -eq 0 -and $newCache.StartsWith($other.root.TrimEnd('\')) -and (Test-Path $newCache) -and -not (Test-Path $oldCache) -and $back -and (Get-FileHash $file).Hash -eq $hash -and (Get-Setting 'log_size') -eq [string]512MB) 'resize-cache moves the cache to another disk' "$(Outcome $r) ($newCache)"
    } else {
        Write-Host 'No second disk with room: moving the cache is not tried.'
    }

    # Grow: once the volume is bigger on the NAS, the drive and its file
    # system fill it, and what it holds stays.
    $r = Invoke-Nasdisk 'grow-no-bigger' @('grow') "name = e2e`nend`n"
    $back = Wait-Until { Test-Path $file } 60
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'bigger on the NAS first' -and $back) 'grow says the volume is no bigger yet, and the drive comes back' (Outcome $r)
    $before = (Get-Volume -DriveLetter $L1[0]).Size
    '8G' | Set-Content -Path $NasSizeFile -NoNewline
    Start-Sleep -Seconds 2
    $r = Invoke-Nasdisk 'grow' @('grow') "name = e2e`nend`n"
    $back = Wait-Until { Test-Path $file } 60
    $after = (Get-Volume -DriveLetter $L1[0]).Size
    Result ($r.Code -eq 0 -and (Outcome $r) -match '^done: ' -and $back -and (Get-FileHash $file).Hash -eq $hash -and $after -gt $before + 1.5GB) 'grow makes the drive and its file system fill the bigger volume, with the file' "$(Outcome $r) (file system $before to $after bytes)"

    # Install, as the app's Install does it: the drive's service runs the
    # nasdisk.exe in Program Files, so the new one takes its place and the
    # old one moves aside until Windows restarts.
    New-Item -ItemType Directory -Force -Path $Download | Out-Null
    [IO.File]::WriteAllBytes($NewExe, [IO.File]::ReadAllBytes($Exe) + [byte[]](0))
    Copy-Item $Exe (Join-Path $Download 'nasdisk-app.exe')
    $r = Invoke-Nasdisk 'app-install' @('app-install') -Program $NewExe
    $ok = $r.Code -eq 0 -and (Outcome $r) -match '^done: nasdisk \S+ is installed' -and
        (Get-FileHash (Join-Path $Installed 'nasdisk.exe')).Hash -eq (Get-FileHash $NewExe).Hash -and
        (Test-Path (Join-Path $Installed 'nasdisk-app.exe'))
    Result $ok 'app-install puts nasdisk and the app in Program Files, over the nasdisk.exe a drive runs' (Outcome $r)
    $later = @(Get-DeletedAtRestart $Installed)
    Result ($later.Count -eq 1 -and $later[0] -like 'nasdisk.exe.*.old') 'the nasdisk.exe in use moved aside, for Windows to delete when it restarts' ($later -join ', ')
    $target = if (Test-Path $Link) { (New-Object -ComObject WScript.Shell).CreateShortcut($Link).TargetPath } else { '(no entry)' }
    Result ($target -eq (Join-Path $Installed 'nasdisk-app.exe')) 'the Start menu entry opens the installed app' $target
    $entry = Get-ItemProperty $UninstallKey -ErrorAction SilentlyContinue
    $ok = $entry -and $entry.DisplayName -eq 'nasdisk' -and $entry.DisplayVersion -match '^\d+\.\d+\.\d+' -and
        $entry.UninstallString -eq "`"$(Join-Path $Installed 'nasdisk-app.exe')`" --uninstall"
    Result $ok 'Installed apps lists nasdisk, and its Uninstall opens the app' $(if ($entry) { "$($entry.DisplayName) $($entry.DisplayVersion): $($entry.UninstallString)" })
    $svc = Get-Service 'nasdisk-e2e'
    Result ($svc.Status -eq 'Running' -and (Get-FileHash $file).Hash -eq $hash) 'the drive keeps running the old nasdisk.exe, with the file' "$($svc.Status)"
    $r = Invoke-Nasdisk 'app-uninstall-drives-left' @('app-uninstall')
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'remove the drives first: e2e' -and (Test-Path $Link)) 'app-uninstall is refused while a drive is left' (Outcome $r)

    # Refused while the drive exists, and nothing changes.
    $r = Invoke-Nasdisk 'setup-same-name' @('setup') (Request $req)
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'already') 'a second drive of the same name is refused' (Outcome $r)
    $r = Invoke-Nasdisk 'setup-same-volume' @('setup') (Request (With @{ name = 'e2e-other'; mount_at = $L2 }))
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'uses this volume' -and -not (Test-Path (Join-Path $ProgramData 'e2e-other.conf'))) 'a second drive on the same volume is refused' (Outcome $r)
    $r = Invoke-Nasdisk 'setup-letter-in-use' @('setup') (Request (With @{ name = 'e2e-other'; nas_serial = 'NOSUCHDISK'; mount_at = $L1 }))
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'in use') 'a letter in use is refused' (Outcome $r)

    # Remove: everything is written back, and what setup made is gone.
    $cachePath = ((Get-Content $Conf | Where-Object { $_ -like 'cache_path = *' } | Select-Object -First 1) -replace '^cache_path = ', '').Trim()
    Copy-Item (Join-Path $ProgramData 'e2e.log') $Out -ErrorAction SilentlyContinue
    $r = Invoke-Nasdisk 'remove' @('remove') "name = e2e`nend`n"
    Result ($r.Code -eq 0 -and (Outcome $r) -match '^done: ') 'remove takes the drive away' (Outcome $r)
    $svc = Get-Service 'nasdisk-e2e' -ErrorAction SilentlyContinue
    $left = @($Conf, $cachePath, (Join-Path $ProgramData 'e2e-chap.txt'), (Join-Path $ProgramData 'e2e-nas-chap.txt'), (Join-Path $ProgramData 'e2e.status')) | Where-Object { Test-Path $_ }
    Result (-not $svc -and -not $left -and -not (Test-Path "$L1\")) 'its service, cache, settings and letter are gone' "left: $($left -join ', ')"
    $session = Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $NasTarget }
    Result (-not $session) 'it is logged out of the NAS' ''
    $r = Invoke-Nasdisk 'remove-again' @('remove') "name = e2e`nend`n"
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'no drive called') 'removing it twice is refused' (Outcome $r)

    # The same volume again, kept as it is: the file is still there.
    $r = Invoke-Nasdisk 'nas-find-again' @('nas-find', '--portal', "127.0.0.1:$NasPort", '--chap-user', $NasUser, '--json') "$NasSecret`n"
    $vol = if ($r.Code -eq 0) { ($r.Out | ConvertFrom-Json).volumes | Where-Object { $_.target -eq $NasTarget } } else { $null }
    Result ($vol -and $vol.contents.kind -eq 'nasdisk' -and -not $vol.contents.dirty) 'nas-find shows a clean nasdisk volume' $(if ($vol) { $vol.contents | ConvertTo-Json -Compress } else { $r.Err })
    $again = With @{ name = 'e2e-again'; format = 'no'; mount_at = $L2; log_size = $null; label = $null; at_startup = 'no' }
    $r = Invoke-Nasdisk 'setup-again' @('setup') (Request $again)
    Result ($r.Code -eq 0 -and (Outcome $r) -match '^done: ') 'setup on the same volume keeps it' (Outcome $r)
    $file2 = "$L2\e2e.bin"
    $found = Wait-Until { Test-Path $file2 } 30
    Result ($found -and (Get-FileHash $file2).Hash -eq $hash) "the file is there at $L2" ''
    $d = Get-Drives | Where-Object { $_.name -eq 'e2e-again' }
    Result ($d -and $d.start_at_boot -eq $false) 'at_startup = no: it mounts only when asked' "at_boot=$(if ($d) { $d.start_at_boot })"
    Copy-Item (Join-Path $ProgramData 'e2e-again.log') $Out -ErrorAction SilentlyContinue
    $r = Invoke-Nasdisk 'remove-keep-cache' @('remove') "name = e2e-again`ndelete_cache = no`nend`n"
    $cache2 = Join-Path $(if ($cacheDisk.root.TrimEnd('\') -eq $env:SystemDrive) { $ProgramData } else { Join-Path $cacheDisk.root 'nasdisk' }) 'e2e-again-cache.bin'
    Result ($r.Code -eq 0 -and (Test-Path $cache2) -and -not (Test-Path (Join-Path $ProgramData 'e2e-again.conf'))) 'delete_cache = no keeps the cache' (Outcome $r)
    Remove-Item $cache2 -ErrorAction SilentlyContinue

    # Uninstall, once no drives are left: run from the download, nothing
    # runs the files in Program Files.
    $r = Invoke-Nasdisk 'app-uninstall' @('app-uninstall') -Program $NewExe
    $left = @(Get-ChildItem $Installed -ErrorAction SilentlyContinue | Where-Object { $_.Name -notlike '*.old' } | ForEach-Object Name)
    $ok = $r.Code -eq 0 -and (Outcome $r) -match '^done: nasdisk is uninstalled' -and -not (Test-Path $Link) -and
        -not (Test-Path $UninstallKey) -and $left.Count -eq 0
    Result $ok 'app-uninstall takes nasdisk, the app and their entries away' "$(Outcome $r); left: $($left -join ', ')"
    # As Installed apps does it: the installed nasdisk runs the uninstall,
    # so its own file moves aside until Windows restarts.
    $r = Invoke-Nasdisk 'app-install-again' @('app-install') -Program $NewExe
    Result ($r.Code -eq 0) 'app-install again' (Outcome $r)
    $r = Invoke-Nasdisk 'app-uninstall-installed' @('app-uninstall') -Program (Join-Path $Installed 'nasdisk.exe')
    $names = @(Get-ChildItem $Installed -ErrorAction SilentlyContinue | ForEach-Object Name)
    $later = @(Get-DeletedAtRestart $Installed)
    $ok = $r.Code -eq 0 -and (Outcome $r) -match 'deletes its last files when it restarts' -and
        $names -notcontains 'nasdisk.exe' -and $names -notcontains 'nasdisk-app.exe' -and $later.Count -ge 1
    Result $ok 'run from Program Files, app-uninstall moves its own file aside until Windows restarts' "$(Outcome $r); left: $($names -join ', ')"
} catch {
    Result $false 'the script ran to the end' "$($_.Exception.Message) at line $($_.InvocationInfo.ScriptLineNumber)"
} finally {
    foreach ($n in 'e2e', 'e2e-again', 'e2e-other') {
        if (Get-Service "nasdisk-$n" -ErrorAction SilentlyContinue) {
            Write-Host "cleaning up nasdisk-$n"
            $c = Join-Path $ProgramData "$n.conf"
            & $Exe stop -c $c 2>&1 | Write-Host
            & $Exe service uninstall -c $c 2>&1 | Write-Host
        }
    }
    Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $NasTarget } |
        ForEach-Object { Disconnect-IscsiTarget -SessionIdentifier $_.SessionIdentifier -Confirm:$false -ErrorAction SilentlyContinue }
    if ($nas) { Stop-Process -Id $nas.Id -Force -ErrorAction SilentlyContinue }
    if (Test-Path $UninstallKey) { & $Exe app-uninstall 2>&1 | Write-Host }
    Remove-Item (Join-Path $ProgramData 'e2e-older.status') -ErrorAction SilentlyContinue
    Copy-Item (Join-Path $ProgramData '*.log') $Out -ErrorAction SilentlyContinue
}

"`n$script:Failed failed." | Add-Content $Summary
if ($script:Failed -gt 0) { exit 1 }
