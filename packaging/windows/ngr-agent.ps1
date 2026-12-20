# The agent on Windows (design 6.2, 6.5, 6.7, 7.3; ADR-543, ADR-544, ADR-549, ADR-550, ADR-552, ADR-553).
# Installation, the exit statuses the recovery actions rest on, and the order of the steps:
# crates/agent/docs/ngr-agent.md ("Installation (Windows)").
#
#   ngr-agent.ps1 -Install -AgentBinary <ngr-agent.exe> -Workers <dir>
#                 -InstallationFile <agent.toml>
#   ngr-agent.ps1 -Register -ServerKey <hex> -CodeFile <file> [-Replace]
#   ngr-agent.ps1 -Uninstall [-Purge]
#
# -Install copies the binary, the worker builds (refusing, with nothing changed, unless -Workers
# holds both services for every ABI a Windows agent bundles) and the installation file, acts on
# the file's `mode` and `startup`, and creates the lock directory the file names in `lock_dir`: in
# device mode for the service's account, in user mode for every user, whose lock files the agents
# trust when the file lists their accounts in `lock_owners`. In device mode it creates the
# service (on demand start) and makes the service account's key with a one-shot `identity
# --service`, whose JSON line it prints: issue the registration code for its fingerprint.
# -Register registers with a one-shot `register --service`, prints its JSON line, then turns the
# recovery actions and the automatic start on and starts `connect`. In user mode there is no
# service: with `startup = "auto"` it writes the login entry, a `Run` value under HKLM that
# starts `connect --mode user` in each user's session, and each user registers from their own
# session; -Register is refused. -Uninstall refuses while an agent runs from the installed
# binary or a worker the service did not start runs from the installed workers, then removes the
# login entry, stops and deletes the service, waits for its workers to end, and deletes the
# binary and the worker builds; -Purge also deletes the installation file, the lock directory it names and
# the service account's state (its key, registration and log). Each user's own state stays.
# Runs in Windows PowerShell 5.1 and in PowerShell 7, elevated.

[CmdletBinding(DefaultParameterSetName = 'Install')]
param(
    [Parameter(ParameterSetName = 'Install', Mandatory = $true)] [switch] $Install,
    [Parameter(ParameterSetName = 'Install', Mandatory = $true)] [string] $AgentBinary,
    # The worker builds, as `<dir>\<ABI>\<service>.exe` (the layout of the agent's --workers).
    [Parameter(ParameterSetName = 'Install', Mandatory = $true)] [string] $Workers,
    [Parameter(ParameterSetName = 'Install', Mandatory = $true)] [string] $InstallationFile,
    # NAME=value lines for the service's environment. Only for testing a debug build, which
    # selects its key store by NGR_AGENT_KEY_STORE; a release agent needs none.
    [Parameter(ParameterSetName = 'Install')] [string[]] $ServiceEnvironment = @(),

    [Parameter(ParameterSetName = 'Register', Mandatory = $true)] [switch] $Register,
    [Parameter(ParameterSetName = 'Register', Mandatory = $true)] [string] $ServerKey,
    [Parameter(ParameterSetName = 'Register', Mandatory = $true)] [string] $CodeFile,
    [Parameter(ParameterSetName = 'Register')] [switch] $Replace,

    [Parameter(ParameterSetName = 'Uninstall', Mandatory = $true)] [switch] $Uninstall,
    [Parameter(ParameterSetName = 'Uninstall')] [switch] $Purge
)

Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'

# The service's name decides its virtual account, NT SERVICE\ngr-agent, and so the key (ADR-507).
$ServiceName = 'ngr-agent'
$Account = "NT SERVICE\$ServiceName"
$ProgramDir = Join-Path $env:ProgramFiles 'nekoguruma'
$Binary = Join-Path $ProgramDir 'ngr-agent.exe'
# The agent finds its worker builds in `workers\<ABI>` beside its binary. A Windows agent bundles
# both Windows ABIs' builds of both services (design 7.3, ADR-552).
$WorkersDir = Join-Path $ProgramDir 'workers'
$WorkerAbis = @('win-x64', 'win-x86')
$WorkerFiles = @('j2534-0404-service.exe', 'iso22900-service.exe')
# The agent reads its installation file here (vci_service_config::agent_installation_file()).
$DataDir = Join-Path $env:ProgramData 'nekoguruma'
$InstalledFile = Join-Path $DataDir 'agent.toml'
# Where a one-shot run writes its result and reads its code; made afresh for each run.
$RunDir = Join-Path $DataDir 'installer-run'
# The service account's state: its %LOCALAPPDATA%\nekoguruma (crates/agent/docs/ngr-agent.md).
$StateDir = Join-Path $env:SystemRoot "ServiceProfiles\$ServiceName\AppData\Local\nekoguruma"

$ConnectArguments = @('connect', '--mode', 'device', '--service')
# The user-mode agent, started at login by the login entry (ADR-549).
$UserConnectArguments = @('connect', '--mode', 'user')
$RunKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run'
$RunValueName = 'ngr-agent'
# Above the 120-second stop-pending hint the agent reports (agent::service::STOP_WAIT_HINT).
$PreshutdownTimeoutMs = 180000
# Restart 10 seconds after a non-crash failure, every time (the third action repeats), as the
# Linux unit's RestartSec=10; the agent reports only exit 3 as a failure.
$RestartDelayMs = 10000
$RecoveryResetSeconds = 86400
# How long -Uninstall waits for the stopped service's workers to end: above a worker's 3-second
# stop bound (design 7.4).
$WorkerExitSeconds = 10
# A one-shot run ends within its own bounds (the key store's lock wait, the registration's 30 s).
$OneShotWaitSeconds = 120

$System = '*S-1-5-18'
$Administrators = '*S-1-5-32-544'
$Users = '*S-1-5-32-545'
# The names of the lock files the job guards make (agent::guards): an existing lock directory may
# hold nothing else.
$LockFileName = '^(vci-[0-9a-f]+|vehicle-[0-9a-f]{3}|reprogramming)\.lock$'
# Rights that let the holder change or replace an object: DELETE, WRITE_DAC, WRITE_OWNER,
# MAXIMUM_ALLOWED, GENERIC_ALL and GENERIC_WRITE; on a directory also deleting what is in it, on a
# file also writing its data, attributes or extended attributes.
$ChangeRights = 0x10000 -bor 0x40000 -bor 0x80000 -bor 0x2000000 -bor 0x10000000 -bor 0x40000000
$DirectoryChangeRights = $ChangeRights -bor 0x40
$FileChangeRights = $ChangeRights -bor 0x2 -bor 0x4 -bor 0x10 -bor 0x100

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class NgrServiceManager {
    const uint SC_MANAGER_ALL_ACCESS = 0xF003F;
    const uint SERVICE_ALL_ACCESS = 0xF01FF;
    const uint SERVICE_WIN32_OWN_PROCESS = 0x10;
    const uint SERVICE_AUTO_START = 2;
    const uint SERVICE_DEMAND_START = 3;
    const uint SERVICE_ERROR_NORMAL = 1;
    const uint SERVICE_NO_CHANGE = 0xFFFFFFFF;
    const uint SERVICE_CONFIG_FAILURE_ACTIONS = 2;
    const uint SERVICE_CONFIG_FAILURE_ACTIONS_FLAG = 4;
    const uint SERVICE_CONFIG_PRESHUTDOWN_INFO = 7;
    const uint SERVICE_CONTROL_STOP = 1;
    const int ERROR_SERVICE_SPECIFIC_ERROR = 1066;

    [StructLayout(LayoutKind.Sequential)]
    public struct SERVICE_STATUS {
        public uint ServiceType, CurrentState, ControlsAccepted, Win32ExitCode,
            ServiceSpecificExitCode, CheckPoint, WaitHint;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct SC_ACTION { public uint Type; public uint Delay; }
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct SERVICE_FAILURE_ACTIONS {
        public uint ResetPeriod; public string RebootMsg; public string Command;
        public uint Actions; public IntPtr ActionArray;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct SERVICE_FAILURE_ACTIONS_FLAG { public int FailureActionsOnNonCrashFailures; }
    [StructLayout(LayoutKind.Sequential)]
    struct SERVICE_PRESHUTDOWN_INFO { public uint PreshutdownTimeout; }

    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr OpenSCManagerW(string machine, string database, uint access);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateServiceW(IntPtr manager, string name, string display, uint access,
        uint type, uint start, uint error, string path, string group, IntPtr tag,
        string dependencies, string account, string password);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr OpenServiceW(IntPtr manager, string name, uint access);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool ChangeServiceConfigW(IntPtr service, uint type, uint start, uint error,
        string path, string group, IntPtr tag, string dependencies, string account,
        string password, string display);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool ChangeServiceConfig2W(IntPtr service, uint level, IntPtr info);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool StartServiceW(IntPtr service, uint count, IntPtr args);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool ControlService(IntPtr service, uint control, out SERVICE_STATUS status);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool QueryServiceStatus(IntPtr service, out SERVICE_STATUS status);
    [StructLayout(LayoutKind.Sequential)]
    struct SERVICE_STATUS_PROCESS {
        public uint ServiceType, CurrentState, ControlsAccepted, Win32ExitCode,
            ServiceSpecificExitCode, CheckPoint, WaitHint, ProcessId, ServiceFlags;
    }
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool QueryServiceStatusEx(IntPtr service, int level,
        out SERVICE_STATUS_PROCESS status, int size, out int needed);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool DeleteService(IntPtr service);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool CloseServiceHandle(IntPtr handle);

    static Exception Fail(string what) {
        return new Win32Exception(Marshal.GetLastWin32Error(), what);
    }
    static IntPtr Manager() {
        IntPtr manager = OpenSCManagerW(null, null, SC_MANAGER_ALL_ACCESS);
        if (manager == IntPtr.Zero) throw Fail("open the service control manager");
        return manager;
    }
    static IntPtr Open(string name) {
        IntPtr manager = Manager();
        try {
            IntPtr service = OpenServiceW(manager, name, SERVICE_ALL_ACCESS);
            if (service == IntPtr.Zero) throw Fail("open the service " + name);
            return service;
        } finally { CloseServiceHandle(manager); }
    }
    static void Config2(IntPtr service, uint level, object info, string what) {
        IntPtr buffer = Marshal.AllocHGlobal(Marshal.SizeOf(info));
        try {
            Marshal.StructureToPtr(info, buffer, false);
            if (!ChangeServiceConfig2W(service, level, buffer)) throw Fail(what);
        } finally { Marshal.FreeHGlobal(buffer); }
    }

    public static bool Exists(string name) {
        IntPtr manager = Manager();
        try {
            IntPtr service = OpenServiceW(manager, name, 0x0004);
            if (service == IntPtr.Zero) {
                if (Marshal.GetLastWin32Error() == 1060) return false; // ERROR_SERVICE_DOES_NOT_EXIST
                throw Fail("open the service " + name);
            }
            CloseServiceHandle(service);
            return true;
        } finally { CloseServiceHandle(manager); }
    }

    // Created to start on demand: it starts automatically only once it is registered
    // (SetAutoStart), so a one-shot command line left by an interrupted run never runs at boot.
    public static void Create(string name, string display, string path, string account,
            uint preshutdownMs) {
        IntPtr manager = Manager();
        try {
            IntPtr service = CreateServiceW(manager, name, display, SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS, SERVICE_DEMAND_START, SERVICE_ERROR_NORMAL, path,
                null, IntPtr.Zero, null, account, null);
            if (service == IntPtr.Zero) throw Fail("create the service " + name);
            try {
                SERVICE_PRESHUTDOWN_INFO info = new SERVICE_PRESHUTDOWN_INFO();
                info.PreshutdownTimeout = preshutdownMs;
                Config2(service, SERVICE_CONFIG_PRESHUTDOWN_INFO, info,
                    "set the pre-shutdown timeout");
            } finally { CloseServiceHandle(service); }
        } finally { CloseServiceHandle(manager); }
    }

    public static void SetCommandLine(string name, string path) {
        IntPtr service = Open(name);
        try {
            if (!ChangeServiceConfigW(service, SERVICE_NO_CHANGE, SERVICE_NO_CHANGE,
                    SERVICE_NO_CHANGE, path, null, IntPtr.Zero, null, null, null, null))
                throw Fail("change the command line of " + name);
        } finally { CloseServiceHandle(service); }
    }

    public static void SetAutoStart(string name, bool auto) {
        IntPtr service = Open(name);
        try {
            if (!ChangeServiceConfigW(service, SERVICE_NO_CHANGE,
                    auto ? SERVICE_AUTO_START : SERVICE_DEMAND_START, SERVICE_NO_CHANGE, null,
                    null, IntPtr.Zero, null, null, null, null))
                throw Fail("change the start type of " + name);
        } finally { CloseServiceHandle(service); }
    }

    // The process of the service, 0 when none runs.
    public static uint ProcessId(string name) {
        IntPtr service = Open(name);
        try {
            SERVICE_STATUS_PROCESS status;
            int needed;
            if (!QueryServiceStatusEx(service, 0, out status,
                    Marshal.SizeOf(typeof(SERVICE_STATUS_PROCESS)), out needed))
                throw Fail("query the process of " + name);
            return status.ProcessId;
        } finally { CloseServiceHandle(service); }
    }

    // On: restart after delayMs on every failure, counting from resetSeconds, also after a
    // non-crash failure (a service-specific exit code). Off: no action, and no flag.
    public static void SetRecovery(string name, bool on, uint delayMs, uint resetSeconds) {
        IntPtr service = Open(name);
        int size = Marshal.SizeOf(typeof(SC_ACTION));
        IntPtr actions = Marshal.AllocHGlobal(size * 3);
        try {
            for (int i = 0; i < 3; i++) {
                SC_ACTION action = new SC_ACTION();
                action.Type = 1; // SC_ACTION_RESTART
                action.Delay = delayMs;
                Marshal.StructureToPtr(action, new IntPtr(actions.ToInt64() + i * size), false);
            }
            // With no actions and a non-null array the reset period and the actions are deleted.
            SERVICE_FAILURE_ACTIONS failure = new SERVICE_FAILURE_ACTIONS();
            failure.ResetPeriod = on ? resetSeconds : 0;
            failure.Actions = on ? 3u : 0u;
            failure.ActionArray = actions;
            Config2(service, SERVICE_CONFIG_FAILURE_ACTIONS, failure, "set the recovery actions");
            SERVICE_FAILURE_ACTIONS_FLAG flag = new SERVICE_FAILURE_ACTIONS_FLAG();
            flag.FailureActionsOnNonCrashFailures = on ? 1 : 0;
            Config2(service, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, flag,
                "set the non-crash failure flag");
        } finally {
            Marshal.FreeHGlobal(actions);
            CloseServiceHandle(service);
        }
    }

    public static void Start(string name) {
        IntPtr service = Open(name);
        try {
            if (!StartServiceW(service, 0, IntPtr.Zero)) throw Fail("start the service " + name);
        } finally { CloseServiceHandle(service); }
    }

    public static SERVICE_STATUS Status(string name) {
        IntPtr service = Open(name);
        try {
            SERVICE_STATUS status;
            if (!QueryServiceStatus(service, out status)) throw Fail("query the service " + name);
            return status;
        } finally { CloseServiceHandle(service); }
    }

    // Asks a running service to stop; a service already stopped is left as it is, and one that
    // accepts no stop now (starting, stopping, or a one-shot run) is left as it is: the caller
    // asks again while it waits (Wait-Stopped -Stop).
    public static void Stop(string name) {
        IntPtr service = Open(name);
        try {
            SERVICE_STATUS status;
            if (!QueryServiceStatus(service, out status)) throw Fail("query the service " + name);
            if (status.CurrentState == 1) return; // SERVICE_STOPPED
            if (!ControlService(service, SERVICE_CONTROL_STOP, out status)) {
                int error = Marshal.GetLastWin32Error();
                // ERROR_SERVICE_NOT_ACTIVE, ERROR_SERVICE_CANNOT_ACCEPT_CTRL
                if (error != 1062 && error != 1061)
                    throw new Win32Exception(error, "stop the service " + name);
            }
        } finally { CloseServiceHandle(service); }
    }

    public static void Delete(string name) {
        IntPtr service = Open(name);
        try {
            if (!DeleteService(service)) throw Fail("delete the service " + name);
        } finally { CloseServiceHandle(service); }
    }

    // The exit status of a stopped service: its service-specific code, else its Win32 code.
    public static int ExitStatus(SERVICE_STATUS status) {
        if (status.Win32ExitCode == ERROR_SERVICE_SPECIFIC_ERROR)
            return (int)status.ServiceSpecificExitCode;
        return (int)status.Win32ExitCode;
    }
}
'@

function Assert-Elevated {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'ngr-agent.ps1 must run elevated (as an administrator)'
    }
    # A 32-bit PowerShell on 64-bit Windows sees %ProgramFiles% as Program Files (x86).
    if ([Environment]::Is64BitOperatingSystem -and -not [Environment]::Is64BitProcess) {
        throw 'ngr-agent.ps1 must run in a 64-bit PowerShell'
    }
}

function Invoke-Icacls([string[]] $Arguments) {
    $output = & icacls.exe @Arguments 2>&1
    if ($LASTEXITCODE -ne 0) { throw "icacls $($Arguments -join ' ') failed: $output" }
}

function Test-ReparsePoint([string] $Path) {
    $item = Get-Item -LiteralPath $Path -Force
    return [bool]($item.Attributes -band [IO.FileAttributes]::ReparsePoint)
}

# Removes a directory tree without following a link in it (.NET's recursive delete removes a
# junction or a symbolic link itself, not what it points to; Remove-Item in Windows PowerShell 5.1
# follows a junction), retrying while a file in it is still in use.
function Remove-Tree([string] $Path) {
    $deadline = (Get-Date).AddSeconds(30)
    while (Test-Path -LiteralPath $Path) {
        try {
            [IO.Directory]::Delete($Path, -not (Test-ReparsePoint $Path))
            return
        } catch {
            if ((Get-Date) -gt $deadline) { throw "$Path cannot be removed: $_" }
            Start-Sleep -Milliseconds 500
        }
    }
}

# A directory only SYSTEM and the administrators can change, owned by the administrators, with
# no inherited entries; everyone else may read it. An existing directory keeps nothing of its
# earlier ACL (a regular user may have created it first) and may not be a link.
function New-SystemDirectory([string] $Path) {
    if (Test-Path -LiteralPath $Path) {
        if (Test-ReparsePoint $Path) { throw "$Path is a link; remove it first" }
        Invoke-Icacls @($Path, '/reset', '/T', '/C', '/Q')
    } else {
        New-Item -ItemType Directory -Path $Path | Out-Null
    }
    Invoke-Icacls @($Path, '/inheritance:r', '/grant:r', "${System}:(OI)(CI)F",
        "${Administrators}:(OI)(CI)F", "${Users}:(OI)(CI)RX")
    Invoke-Icacls @($Path, '/setowner', $Administrators, '/T', '/C', '/Q')
}

# The text after `=` of a top-level key of the installation file, trimmed, or $null when the
# file does not set it. PowerShell has no TOML reader, so this finds the key only on a line of
# its own at the top level of the file, and the agent reads the file again with its own parser. A
# multi-line string (the distribution root's PEM) is skipped, so no line inside it is taken for
# the key (ADR-547).
function Get-TomlValue([string] $Path, [string] $Key) {
    $found = $null
    $open = $null
    $name = [regex]::Escape($Key)
    foreach ($line in [IO.File]::ReadAllLines($Path)) {
        if ($open) {
            if ($line.Contains($open)) { $open = $null }
            continue
        }
        # A table ends the top level; the agent refuses every table.
        if ($line -match '^\s*\[') { break }
        # A quoted key with an escape may spell any key, so the installer cannot tell which.
        if ($line -match '^\s*"(?:[^"\\]|\\.)*\\') {
            throw "the installer reads no quoted key with an escape: $($line.Trim())"
        }
        if ($line -match "^\s*($name|`"$name`"|'$name')\s*=\s*(.*?)\s*$") {
            if ($null -ne $found) { throw "the installation file names $Key twice" }
            $found = $Matches[2]
            continue
        }
        # A key whose value opens a multi-line string that the line does not close.
        if ($line -match '^\s*[^#\s][^=]*=\s*("""|'''''')(.*)$' -and
            -not $Matches[2].Contains($Matches[1])) {
            $open = $Matches[1]
        }
    }
    return $found
}

# A literal string ('...') or a basic string ("...") whose only escapes are \\ and \", in a
# one-line value: its text and the rest of the value after it, or $null when $Value does not
# start with one.
function Split-TomlString([string] $Value) {
    $pattern = "^(?:'([^']*)'|`"((?:[^`"\\]|\\[\\`"])*)`")\s*(.*)$"
    if ($Value -notmatch $pattern) { return $null }
    # A group that took no part in the match is not in $Matches.
    $text = if ($Matches.ContainsKey(1)) {
        $Matches[1]
    } else {
        $Matches[2] -replace '\\([\\"])', '$1'
    }
    return @{ Text = $text; Rest = $Matches[3] }
}

# A top-level string key of the installation file, or $null when the file does not set it: a
# one-line literal string, or a one-line basic string whose only escapes are \\ and \". Any
# other form of the key is refused rather than guessed at.
function Get-TomlString([string] $Path, [string] $Key) {
    $value = Get-TomlValue $Path $Key
    if ($null -eq $value) { return $null }
    $string = Split-TomlString $value
    if ($null -eq $string -or $string.Rest -notmatch '^(#.*)?$') {
        throw ("the installer reads $Key only as a one-line string whose only " +
            "escapes are \\ and \`"; write it as $Key = '...'")
    }
    return $string.Text
}

# A top-level array of strings of the installation file, or $null when the file does not set it:
# a one-line array (`[...]`) of the strings Get-TomlString reads, separated by commas, with an
# optional comma after the last one. Any other form of the key is refused.
function Get-TomlStringArray([string] $Path, [string] $Key) {
    $value = Get-TomlValue $Path $Key
    if ($null -eq $value) { return $null }
    $refused = ("the installer reads $Key only as a one-line array of one-line strings whose " +
        "only escapes are \\ and \`"; write it as $Key = ['...', '...']")
    if (-not $value.StartsWith('[')) { throw $refused }
    $rest = $value.Substring(1).TrimStart()
    $items = @()
    while ($true) {
        if ($rest.StartsWith(']')) { break }
        $string = Split-TomlString $rest
        if ($null -eq $string) { throw $refused }
        $items += $string.Text
        $rest = $string.Rest
        if ($rest.StartsWith(',')) {
            $rest = $rest.Substring(1).TrimStart()
        } elseif (-not $rest.StartsWith(']')) {
            throw $refused
        }
    }
    if ($rest.Substring(1).Trim() -notmatch '^(#.*)?$') { throw $refused }
    return ,$items
}

# The installation file's `lock_owners` (design 8.8, ADR-540): the SIDs, in the form Windows
# prints them, of the accounts besides the system's and the agent's own whose lock files the
# agents trust; empty when the file lists none. A value the agent would refuse is refused: S-1-,
# then up to 16 decimal parts below 2^32 without leading zeros. The prefix may be lower case, as
# for the agent; the installer compares owners in upper case.
function Get-LockOwners([string] $Path) {
    $found = Get-TomlStringArray $Path 'lock_owners'
    if ($null -eq $found) { return ,@() }
    $owners = @()
    foreach ($item in $found) {
        $parts = @(if ($item -cmatch '^[Ss]-1-') {
            $item.Substring(4).Split('-')
        })
        $valid = $parts.Count -ge 1 -and $parts.Count -le 16
        foreach ($part in $parts) {
            $number = [uint32]0
            if ($part -cnotmatch '^(0|[1-9][0-9]*)$' -or
                -not [uint32]::TryParse($part, [ref]$number)) {
                $valid = $false
            }
        }
        if (-not $valid) {
            throw ("lock_owners must list SIDs (S-1-...) in the form Windows prints them: " +
                "$item is not one")
        }
        $owners += 'S-1-' + ($parts -join '-')
    }
    return ,$owners
}

# The owners, besides SYSTEM and the administrators, of the lock files the agents of an
# installation in $Mode trust (ADR-540): the file's `lock_owners`, and in device mode the
# service's account.
function Get-LockFileOwners([string] $Path, [string] $Mode) {
    $owners = Get-LockOwners $Path
    if ($Mode -ceq 'device') { $owners += Get-ServiceSid }
    return ,$owners
}

# The installation file's `lock_dir` (design 8.8, ADR-532), or $null when it names none.
function Get-LockDir([string] $Path) {
    $found = Get-TomlString $Path 'lock_dir'
    if ($null -eq $found) { return $null }
    # The agent takes any absolute path with no `..`; the installer also wants a local drive, on
    # which it can set the ACL the job guards rest on.
    if ($found -notmatch '^[A-Za-z]:[\\/]' -or ($found -split '[\\/]') -contains '..') {
        throw 'lock_dir must be a path on a local drive (C:\...) with no .. component'
    }
    return [IO.Path]::GetFullPath($found)
}

# The installation file's `mode` and `startup` (design 6.2, 6.5), with `startup`'s default for
# the mode; refused as the agent refuses them.
function Get-Installation([string] $Path) {
    $mode = Get-TomlString $Path 'mode'
    if ($mode -cne 'device' -and $mode -cne 'user') {
        throw 'the installation file''s mode must be "device" or "user"'
    }
    $startup = Get-TomlString $Path 'startup'
    if ($null -eq $startup) {
        $startup = if ($mode -ceq 'device') { 'auto' } else { 'explicit' }
    } elseif ($startup -cne 'auto' -and $startup -cne 'explicit') {
        throw 'the installation file''s startup must be "auto" or "explicit"'
    }
    if ($mode -ceq 'device' -and $startup -ceq 'explicit') {
        throw 'startup = "explicit" is refused with mode = "device": a device starts on its own'
    }
    return @{ Mode = $mode; Startup = $startup }
}

# Whether the login entry of the user-mode agent exists.
function Test-RunValue {
    $key = Get-Item -LiteralPath $RunKey -ErrorAction SilentlyContinue
    return $null -ne $key -and $null -ne $key.GetValue($RunValueName)
}

# The installation file's mode, or $null when no file is installed.
function Get-InstalledMode {
    if (-not (Test-Path -LiteralPath $InstalledFile)) { return $null }
    return (Get-Installation $InstalledFile).Mode
}

# The service's virtual account's SID, NT SERVICE\<name>: S-1-5-80 followed by the SHA-1 of the
# upper-case service name in UTF-16LE, read as five little-endian 32-bit numbers. It is computed
# rather than looked up, so it is known before the service exists.
function Get-ServiceSid {
    $sha1 = [Security.Cryptography.SHA1]::Create()
    try {
        $digest = $sha1.ComputeHash([Text.Encoding]::Unicode.GetBytes($ServiceName.ToUpperInvariant()))
    } finally {
        $sha1.Dispose()
    }
    $parts = 0..4 | ForEach-Object { [BitConverter]::ToUInt32($digest, $_ * 4) }
    return 'S-1-5-80-' + ($parts -join '-')
}

function Get-OwnerSid([string] $Path) {
    $acl = Get-Acl -LiteralPath $Path
    return $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
}

# The first allow entry of $Path's DACL that gives an account other than SYSTEM, the
# Administrators group or OWNER RIGHTS (which only limits the owner) any of $Mask's rights on
# $Path itself, as text, or $null. A handle opened under such an entry keeps its access after the
# ACL is replaced, so the installer refuses the object rather than take it over (ADR-547). A
# missing DACL counts as such an entry.
function Find-UnsafeAce([string] $Path, [long] $Mask) {
    $acl = Get-Acl -LiteralPath $Path
    if ($acl.Sddl -match 'D:NO_ACCESS_CONTROL') { return 'no DACL' }
    $trusted = @('S-1-5-18', 'S-1-5-32-544', 'S-1-3-4')
    foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
        if ($rule.AccessControlType -ne 'Allow') { continue }
        if ($rule.PropagationFlags -band [Security.AccessControl.PropagationFlags]::InheritOnly) {
            continue
        }
        $sid = $rule.IdentityReference.Value
        if ($trusted -contains $sid) { continue }
        if (([long][int]$rule.FileSystemRights) -band $Mask) {
            return "$sid has $($rule.FileSystemRights)"
        }
    }
    return $null
}

# True when $Path is $Other or lies below it, compared as Windows compares paths.
function Test-Within([string] $Path, [string] $Other) {
    $a = $Path.TrimEnd('\') + '\'
    $b = $Other.TrimEnd('\') + '\'
    return $a.StartsWith($b, [StringComparison]::OrdinalIgnoreCase)
}

# Checks the lock directory before the installer changes anything, and again once its ACL is
# set (ADR-547). The path may not be, contain or lie below the directories the installer makes
# for other files (the program directory, the run directory, the service account's state); the
# installation file's directory may contain it. A missing path needs an existing directory above
# it. An existing one must be a directory, not a link, owned by SYSTEM or the Administrators
# group, and may hold nothing but lock files (`vci-*.lock`, `vehicle-*.lock`,
# `reprogramming.lock`) as regular files owned by SYSTEM, the Administrators group or an
# account in $Owners (the accounts the agents trust besides the system's: the service's account
# and the file's `lock_owners`; ADR-540, ADR-550); neither the directory nor a file in it may
# give another account a right to change or replace it (Find-UnsafeAce). So a directory or file a
# regular user made or could change, which that user could still change through a handle opened
# before, and a mistyped path whose ACL must not be replaced, are refused. Returns whether the
# directory exists.
function Assert-LockDir([string] $Path, [string[]] $Owners) {
    foreach ($own in @($ProgramDir, $RunDir, $StateDir)) {
        if ((Test-Within $Path $own) -or (Test-Within $own $Path)) {
            throw "lock_dir $Path overlaps $own, which the installer makes for other files"
        }
    }
    if (Test-Within $DataDir $Path) {
        throw "lock_dir $Path contains $DataDir, which holds the installation file"
    }
    $system = @('S-1-5-18', 'S-1-5-32-544')
    if (-not (Test-Path -LiteralPath $Path)) {
        $parent = Split-Path -Parent $Path
        while ($parent -and -not (Test-Path -LiteralPath $parent)) {
            $parent = Split-Path -Parent $parent
        }
        if (-not $parent) { throw "lock_dir $Path is on a drive that does not exist" }
        if (-not (Get-Item -LiteralPath $parent -Force).PSIsContainer) {
            throw "lock_dir $Path lies below $parent, which is not a directory"
        }
        return $false
    }
    if (-not (Get-Item -LiteralPath $Path -Force).PSIsContainer) {
        throw "lock_dir $Path exists and is not a directory"
    }
    if (Test-ReparsePoint $Path) { throw "lock_dir $Path is a link; remove it first" }
    if ($system -notcontains (Get-OwnerSid $Path)) {
        throw "lock_dir $Path is not owned by SYSTEM or the administrators; remove it first"
    }
    $unsafe = Find-UnsafeAce $Path $DirectoryChangeRights
    if ($unsafe) { throw "lock_dir $Path can be changed by a regular user ($unsafe); remove it first" }
    $owners = $system + @($Owners)
    foreach ($entry in Get-ChildItem -LiteralPath $Path -Force) {
        if ($entry.PSIsContainer -or
            ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            $entry.Name -cnotmatch $LockFileName) {
            throw ("lock_dir $Path holds $($entry.Name), which is not a lock file; name an " +
                'empty or a new directory')
        }
        if ($owners -notcontains (Get-OwnerSid $entry.FullName)) {
            throw ("lock_dir $Path holds $($entry.Name), which an account the agent does not " +
                'trust owns; list the account in lock_owners or remove the file')
        }
        $unsafe = Find-UnsafeAce $entry.FullName $FileChangeRights
        if ($unsafe) {
            throw "lock_dir $Path holds $($entry.Name), which a regular user can change ($unsafe)"
        }
    }
    return $true
}

# The lock directory (design 8.8; ADR-535, ADR-540, ADR-547, ADR-550), once Assert-LockDir has
# passed it: owned by the administrators, changeable by SYSTEM and the administrators only, with
# nothing inherited. $Grantee (the service's account in device mode, the Users group in user
# mode) may list it, add files to it and read the files in it; it cannot delete or replace
# another's file, nor add a subdirectory. The OWNER RIGHTS entry for the files does not stop a
# file's owner from changing the file's ACL and deleting it, as the Linux sticky bit lets the
# owner (ADR-550). A file an account adds is its own, which the job guards
# trust for the agent's own account and the accounts in $Owners. Each missing directory above it
# is made as New-SystemDirectory makes one; an existing one is left as it is, and the agent
# refuses the lock directory when a regular user can change one above it. A directory that was
# missing is created here and must still be missing, so nothing made in its place since the
# check is taken over; an existing one is checked again once its new ACL is set, and the lock
# files in it then take the new ACL. icacls acts on a link itself (/L), never on its target.
function New-LockDirectory([string] $Path, [bool] $Existed, [string] $Grantee,
        [string[]] $Owners) {
    if (-not $Existed) {
        $missing = @()
        $parent = Split-Path -Parent $Path
        while ($parent -and -not (Test-Path -LiteralPath $parent)) {
            $missing = @($parent) + $missing
            $parent = Split-Path -Parent $parent
        }
        foreach ($dir in $missing) { New-SystemDirectory $dir }
        # Fails if the path exists by now.
        [void](New-Item -ItemType Directory -Path $Path)
    }
    Invoke-Icacls @($Path, '/reset', '/L', '/C', '/Q')
    # RD list, WD add a file, RA and REA read attributes, X traverse, RC read the ACL, S wait on it.
    Invoke-Icacls @($Path, '/inheritance:r', '/grant:r', "${System}:(OI)(CI)F",
        "${Administrators}:(OI)(CI)F", "${Grantee}:(RD,WD,RA,REA,X,RC,S)", '/L')
    # The files in it: read only, for the grantee and for whoever owns one.
    Invoke-Icacls @($Path, '/grant', "${Grantee}:(OI)(IO)R", '*S-1-3-4:(OI)(IO)R', '/L')
    Invoke-Icacls @($Path, '/setowner', $Administrators, '/L', '/C', '/Q')
    # Anything added before the entries above took the Users group's inherited rights away.
    [void](Assert-LockDir $Path $Owners)
    foreach ($entry in Get-ChildItem -LiteralPath $Path -Force) {
        Invoke-Icacls @($entry.FullName, '/reset', '/L', '/C', '/Q')
    }
}

# Quotes one argument for the command line the service manager passes to the agent.
function ConvertTo-Argument([string] $Value) {
    if ($Value -match '[\s"]') { return '"' + ($Value -replace '"', '\"') + '"' }
    return $Value
}

function Get-CommandLine([string[]] $Arguments) {
    $parts = @('"' + $Binary + '"') + ($Arguments | ForEach-Object { ConvertTo-Argument $_ })
    return $parts -join ' '
}

# Waits until the service is stopped and its process has ended, so its files can be removed.
# With -Stop it asks for the stop whenever the service runs and accepts one, so a service that was
# still starting is asked again once it runs; a service that is stopping, or a one-shot run that
# accepts no stop, is only waited for.
function Wait-Stopped([int] $Seconds, [switch] $Stop) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ($true) {
        $status = [NgrServiceManager]::Status($ServiceName)
        if ($status.CurrentState -eq 1) { break }
        # SERVICE_RUNNING, SERVICE_ACCEPT_STOP
        if ($Stop -and $status.CurrentState -eq 4 -and ($status.ControlsAccepted -band 1)) {
            [NgrServiceManager]::Stop($ServiceName)
        }
        if ((Get-Date) -gt $deadline) { throw "the service $ServiceName did not stop" }
        Start-Sleep -Milliseconds 200
    }
    $process = [NgrServiceManager]::ProcessId($ServiceName)
    if ($process -ne 0) {
        Wait-Process -Id $process -Timeout $Seconds -ErrorAction SilentlyContinue
    }
    return $status
}

# Runs the service once with $Arguments in place of `connect`, restores `connect` and gives the
# result file's line. A non-zero exit status is an error. A run that ends with 0 and leaves no
# file (a `register` stored but unable to write it) gives an empty line and a warning. The
# caller has the recovery actions off and the service on demand start.
function Invoke-OneShot([string] $Name, [string[]] $Arguments, [string] $OutputFile) {
    try {
        [NgrServiceManager]::SetCommandLine($ServiceName, (Get-CommandLine $Arguments))
        [NgrServiceManager]::Start($ServiceName)
        $status = Wait-Stopped $OneShotWaitSeconds
    } finally {
        [NgrServiceManager]::SetCommandLine($ServiceName, (Get-CommandLine $ConnectArguments))
    }
    $exit = [NgrServiceManager]::ExitStatus($status)
    if ($exit -ne 0) {
        throw "ngr-agent $Name ended with exit status $exit; see the Application event log " +
            "(source $ServiceName) and the agent's log under $StateDir\logs"
    }
    if (-not (Test-Path -LiteralPath $OutputFile)) {
        Write-Warning ("ngr-agent $Name succeeded but wrote no result; see the agent's log " +
            "under $StateDir\logs")
        return ''
    }
    return (Get-Content -LiteralPath $OutputFile -Raw).Trim()
}

# A fresh directory the service account can write its result in and read its code from.
function New-RunDirectory {
    Remove-Tree $RunDir
    New-Item -ItemType Directory -Path $RunDir | Out-Null
    Invoke-Icacls @($RunDir, '/inheritance:r', '/grant:r', "${System}:(OI)(CI)F",
        "${Administrators}:(OI)(CI)F", "${Account}:(OI)(CI)M")
}

# The directory -Workers names, resolved, once it holds every bundled ABI's build of both
# services as regular files. Checked before anything is installed, so a refusal changes nothing.
function Get-WorkerSource([string] $Dir) {
    if (-not (Test-Path -LiteralPath $Dir -PathType Container)) {
        throw "-Workers $Dir is not a directory"
    }
    $root = (Resolve-Path -LiteralPath $Dir).Path
    $missing = @()
    foreach ($abi in $WorkerAbis) {
        foreach ($file in $WorkerFiles) {
            $path = Join-Path (Join-Path $root $abi) $file
            if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { $missing += "$abi\$file" }
        }
    }
    if ($missing.Count -gt 0) {
        throw ("-Workers $root lacks $($missing -join ', '); a Windows agent bundles the " +
            "$($WorkerAbis -join ' and ') builds of both services")
    }
    return $root
}

# Copies a file without its attributes: a copy from read-only media would stay read-only, and
# -Uninstall could then not delete it.
function Copy-PlainFile([string] $From, [string] $To) {
    Copy-Item -LiteralPath $From -Destination $To -Force
    (Get-Item -LiteralPath $To).Attributes = 'Normal'
}

# Copies the binary, the worker builds and the installation file to the places the agent uses,
# all changeable only by SYSTEM and the administrators: the workers' directories inherit the
# program directory's ACL.
function Copy-Installation([string] $Source, [string] $WorkerSource, [string] $Toml) {
    New-SystemDirectory $ProgramDir
    Copy-PlainFile $Source $Binary
    foreach ($abi in $WorkerAbis) {
        $target = Join-Path $WorkersDir $abi
        New-Item -ItemType Directory -Path $target -Force | Out-Null
        foreach ($file in $WorkerFiles) {
            Copy-PlainFile (Join-Path (Join-Path $WorkerSource $abi) $file) (Join-Path $target $file)
        }
    }
    New-SystemDirectory $DataDir
    Copy-PlainFile $Toml $InstalledFile
    Invoke-Icacls @($InstalledFile, '/reset')
    Invoke-Icacls @($InstalledFile, '/setowner', $Administrators)
}

function Install-Agent {
    # One device, one mode: either installation is uninstalled before the other is installed.
    if ([NgrServiceManager]::Exists($ServiceName)) {
        throw "the service $ServiceName exists; uninstall it first"
    }
    if (Test-RunValue) {
        throw "the user-mode login entry ($RunKey\$RunValueName) exists; uninstall it first"
    }
    # A user-mode installation with startup = "explicit" leaves only the binary and the file.
    if (Test-Path -LiteralPath $Binary) {
        throw "the agent is installed at $Binary; uninstall it first"
    }
    $source = (Resolve-Path -LiteralPath $AgentBinary).Path
    $workerSource = Get-WorkerSource $Workers
    $toml = (Resolve-Path -LiteralPath $InstallationFile).Path
    $installation = Get-Installation $toml
    if ($installation.Mode -ceq 'user') {
        Install-UserAgent $source $workerSource $toml $installation.Startup
        return
    }
    $lockDir = Get-LockDir $toml
    $owners = Get-LockFileOwners $toml 'device'
    if ($lockDir) { $lockDirExisted = Assert-LockDir $lockDir $owners }
    Copy-Installation $source $workerSource $toml

    [NgrServiceManager]::Create($ServiceName, 'Nekoguruma agent (device mode)',
        (Get-CommandLine $ConnectArguments), $Account, $PreshutdownTimeoutMs)
    if ($ServiceEnvironment.Count -gt 0) {
        $key = "HKLM:\SYSTEM\CurrentControlSet\Services\$ServiceName"
        New-ItemProperty -Path $key -Name 'Environment' -PropertyType MultiString `
            -Value $ServiceEnvironment -Force | Out-Null
    }
    # The service's account resolves only once the service exists.
    if ($lockDir) { New-LockDirectory $lockDir $lockDirExisted $Account $owners }

    New-RunDirectory
    try {
        $output = Join-Path $RunDir 'identity.json'
        $line = Invoke-OneShot 'identity' `
            @('identity', '--mode', 'device', '--service', '--output', $output) $output
    } finally {
        Remove-Tree $RunDir
    }
    Write-Output $line
}

# User mode: no service and no key of the installer's. With `startup = "auto"` the login entry
# starts `connect --mode user` in each user's session, with its console window, the user's sign
# of the running agent and its stop (ADR-549); with `explicit` the user starts the agent.
function Install-UserAgent([string] $Source, [string] $WorkerSource, [string] $Toml,
        [string] $Startup) {
    if ($ServiceEnvironment.Count -gt 0) {
        throw '-ServiceEnvironment is for the device-mode service; a user-mode installation has none'
    }
    # The users' agents share the lock directory: every user may add a lock file, and an agent
    # trusts another user's only when lock_owners lists that user (ADR-550).
    $lockDir = Get-LockDir $Toml
    $owners = Get-LockFileOwners $Toml 'user'
    # The Users group needs no service, so the directory is made, and checked again, before
    # anything is installed.
    if ($lockDir) {
        $lockDirExisted = Assert-LockDir $lockDir $owners
        New-LockDirectory $lockDir $lockDirExisted $Users $owners
    }
    Copy-Installation $Source $WorkerSource $Toml
    # Copy-Installation resets everything under the data directory to that directory's ACL, so
    # a lock directory in it gets its own again.
    if ($lockDir -and (Test-Within $lockDir $DataDir)) {
        New-LockDirectory $lockDir $true $Users $owners
    }
    if ($Startup -ceq 'auto') {
        if (-not (Test-Path -LiteralPath $RunKey)) { New-Item -Path $RunKey -Force | Out-Null }
        New-ItemProperty -Path $RunKey -Name $RunValueName -PropertyType String `
            -Value (Get-CommandLine $UserConnectArguments) -Force | Out-Null
    }
    Write-Host ('Installed for user mode. Each user registers once from their own session: ' +
        "`"$Binary`" register --mode user --server-key <hex> --code-file <file>")
}

function Register-Agent {
    if ((Get-InstalledMode) -ceq 'user') {
        throw ('a user-mode installation has no service to register: each user registers from ' +
            "their own session with `"$Binary`" register --mode user")
    }
    if (-not [NgrServiceManager]::Exists($ServiceName)) {
        throw "the service $ServiceName does not exist; install it first"
    }
    # Everything the run needs is checked before the service is touched.
    if ($ServerKey -notmatch '^[0-9a-fA-F]{64}$') {
        throw '-ServerKey must be the 64 hexadecimal digits the server prints'
    }
    $source = (Resolve-Path -LiteralPath $CodeFile).Path
    if (-not $Replace -and ([NgrServiceManager]::Status($ServiceName)).CurrentState -ne 1) {
        throw "the service $ServiceName is running, so the agent is registered; use -Replace"
    }
    # Until the run succeeds the service starts only on demand and is not restarted: a reboot
    # or a restart must not run the one-shot command again, nor run `connect` while the
    # registration changes.
    [NgrServiceManager]::SetRecovery($ServiceName, $false, 0, 0)
    [NgrServiceManager]::SetAutoStart($ServiceName, $false)
    if ($Replace) {
        Wait-Stopped ($OneShotWaitSeconds + 60) -Stop | Out-Null
    }
    New-RunDirectory
    try {
        $code = Join-Path $RunDir 'code.txt'
        Copy-Item -LiteralPath $source -Destination $code
        $output = Join-Path $RunDir 'register.json'
        $arguments = @('register', '--mode', 'device', '--server-key', $ServerKey,
            '--code-file', $code, '--service', '--output', $output)
        if ($Replace) { $arguments += '--replace' }
        $line = Invoke-OneShot 'register' $arguments $output
    } finally {
        Remove-Tree $RunDir
    }
    Write-Output $line
    [NgrServiceManager]::SetRecovery($ServiceName, $true, $RestartDelayMs, $RecoveryResetSeconds)
    [NgrServiceManager]::SetAutoStart($ServiceName, $true)
    [NgrServiceManager]::Start($ServiceName)
}

# The service's process ID, or 0 when the service does not exist or does not run.
function Get-ServiceProcessId {
    if ([NgrServiceManager]::Exists($ServiceName)) {
        return [NgrServiceManager]::ProcessId($ServiceName)
    }
    return 0
}

# The agents that run from the installed binary, other than the service's own process: the
# user-mode agents in the users' sessions.
function Get-RunningAgents {
    $service = Get-ServiceProcessId
    # A process whose path cannot be read (another account's, when the query lacks the right to
    # open it) counts as running from the binary, so that its binary is not removed under it.
    return @(Get-CimInstance Win32_Process -Filter "Name = 'ngr-agent.exe'" |
        Where-Object {
            $_.ProcessId -ne $service -and
            ($null -eq $_.ExecutablePath -or $_.ExecutablePath -eq $Binary)
        })
}

# The processes that run a worker build from the installation, other than the workers the
# service's process (-Service, 0 for none) started: a user's agent's workers, and a worker that
# outlived its agent, as one stuck in a vendor library does (ADR-553). A running worker keeps its
# file, so the installation cannot be removed under it. A worker's path that cannot be read
# counts as the installation's, as an agent's does. A worker counts as the service's only when
# its parent is the service's process and it started after that process did, so a worker left by
# an earlier process whose ID the service's now reuses still counts.
function Get-RunningWorkers([int] $Service) {
    $serviceStart = $null
    if ($Service -ne 0) {
        $process = Get-CimInstance Win32_Process -Filter "ProcessId = $Service"
        if ($null -ne $process) { $serviceStart = $process.CreationDate }
    }
    $filter = ($WorkerFiles | ForEach-Object { "Name = '$_'" }) -join ' OR '
    $prefix = $WorkersDir + '\'
    return @(Get-CimInstance Win32_Process -Filter $filter |
        Where-Object {
            $theServices = $null -ne $serviceStart -and $_.ParentProcessId -eq $Service -and
                $_.CreationDate -ge $serviceStart
            (-not $theServices) -and
            ($null -eq $_.ExecutablePath -or
                $_.ExecutablePath.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase))
        })
}

function Format-Processes([object[]] $Processes) {
    return ($Processes | ForEach-Object {
        $where = if ($null -eq $_.ExecutablePath) { ', path unreadable' } else { '' }
        "process $($_.ProcessId) in session $($_.SessionId)$where"
    }) -join ', '
}

function Uninstall-Agent {
    # A user's agent keeps its binary in use; its user stops it by closing its window. A worker
    # that runs from the installation keeps its file in use too. Nothing is removed while one runs.
    $running = @(Get-RunningAgents)
    if ($running.Count -gt 0) {
        throw ("ngr-agent runs from $Binary ($(Format-Processes $running)); stop it, then " +
            'uninstall again')
    }
    $workers = @(Get-RunningWorkers (Get-ServiceProcessId))
    if ($workers.Count -gt 0) {
        throw ("a worker runs from $WorkersDir ($(Format-Processes $workers)); end it, then " +
            'uninstall again')
    }
    # The login entry goes first, so that no login starts the agent while it is removed.
    if (Test-RunValue) {
        Remove-ItemProperty -LiteralPath $RunKey -Name $RunValueName
    }
    if ([NgrServiceManager]::Exists($ServiceName)) {
        [NgrServiceManager]::SetRecovery($ServiceName, $false, 0, 0)
        Wait-Stopped ($OneShotWaitSeconds + 60) -Stop | Out-Null
        [NgrServiceManager]::Delete($ServiceName)
    }
    # The service's workers end with it, each within its own stop bound (design 7.4); one that
    # has not ended by then keeps its file, and the installation stays for a later -Uninstall.
    $deadline = (Get-Date).AddSeconds($WorkerExitSeconds)
    while ($true) {
        $workers = @(Get-RunningWorkers 0)
        if ($workers.Count -eq 0) { break }
        if ((Get-Date) -ge $deadline) {
            throw ("a worker still runs from $WorkersDir after the service stopped " +
                "($(Format-Processes $workers)); the service and the login entry are removed and " +
                'every file stays: end the worker, then run -Uninstall again (with -Purge if it ' +
                'was given)')
        }
        Start-Sleep -Milliseconds 500
    }
    # The agent finds its workers in a `workers` directory beside it, which goes with it.
    Remove-Tree $ProgramDir
    Remove-Tree $RunDir
    if ($Purge) {
        if (Test-Path -LiteralPath $InstalledFile) {
            # The lock directory goes while it holds lock files only; the directories above it,
            # which other files may share, stay. When the file's lock_dir, or what tells whose
            # lock files it may hold, cannot be read, the file stays too, so that the directory is
            # not lost.
            $keep = $false
            $lockDir = $null
            $owners = $null
            try {
                $lockDir = Get-LockDir $InstalledFile
                if ($lockDir) {
                    $mode = (Get-Installation $InstalledFile).Mode
                    $owners = Get-LockFileOwners $InstalledFile $mode
                }
            } catch {
                Write-Warning ("$InstalledFile stays, since its lock_dir, mode or lock_owners " +
                    "cannot be read: $_")
                $keep = $true
                $lockDir = $null
            }
            if ($lockDir -and (Test-Path -LiteralPath $lockDir)) {
                try {
                    [void](Assert-LockDir $lockDir $owners)
                    Remove-Tree $lockDir
                } catch {
                    Write-Warning "the lock directory $lockDir stays: $_"
                }
            }
            if (-not $keep) { Remove-Item -LiteralPath $InstalledFile -Force }
        }
        Remove-Tree $StateDir
        # The worker's config.toml may share the directory; it stays then.
        if ((Test-Path -LiteralPath $DataDir) -and
            -not (Get-ChildItem -LiteralPath $DataDir -Force)) {
            Remove-Item -LiteralPath $DataDir -Force
        }
    }
}

Assert-Elevated
switch ($PSCmdlet.ParameterSetName) {
    'Install' { Install-Agent }
    'Register' { Register-Agent }
    'Uninstall' { Uninstall-Agent }
}
