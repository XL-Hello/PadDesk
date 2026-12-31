#Requires -Version 5.1
<#
.SYNOPSIS
    Silently installs and configures Virtual Display Driver (MttVDD x64) for PadDesk.
.DESCRIPTION
    1. Ensures Administrator privileges (auto-elevates via UAC unless -NoElevate is specified).
    2. Deploys PadDesk's vdd_settings.xml (with Xiaomi Pad 6 Pro 16:10 presets) to C:\VirtualDisplayDriver\.
    3. Idempotently creates the Root\MttVDD virtual display device via Windows SetupAPI if absent.
    4. Installs MttVDD.inf via newdev.dll (UpdateDriverForPlugAndPlayDevicesW) without external GUI tools.
    5. Verifies Named Pipe (\\.\pipe\MTTVirtualDisplayPipe) availability.
#>
[CmdletBinding()]
param(
    [switch]$Silent,
    [switch]$NoElevate,
    [switch]$ForceOverwriteConfig
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$InfPath = Join-Path $ScriptDir "MttVDD.inf"
$SrcXmlPath = Join-Path $ScriptDir "vdd_settings.xml"
$RuntimeDir = "C:\VirtualDisplayDriver"
$RuntimeXmlPath = Join-Path $RuntimeDir "vdd_settings.xml"
$HardwareId = "Root\MttVDD"
$PipeName = "MTTVirtualDisplayPipe"

function Write-Info([string]$msg) {
    if (-not $Silent) { Write-Host "[PadDesk VDD] $msg" -ForegroundColor Cyan }
}

function Test-IsAdmin {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

if (-not (Test-IsAdmin)) {
    if ($NoElevate) {
        throw "Administrator privileges are required to install Virtual Display Driver."
    }
    Write-Info "Requesting Administrator elevation via UAC..."
    $argList = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "`"$($MyInvocation.MyCommand.Path)`"")
    if ($Silent) { $argList += "-Silent" }
    if ($ForceOverwriteConfig) { $argList += "-ForceOverwriteConfig" }
    $proc = Start-Process -FilePath "powershell.exe" -ArgumentList $argList -Verb RunAs -Wait -PassThru
    exit $proc.ExitCode
}

if (-not (Test-Path $InfPath)) { throw "Missing INF file: $InfPath" }
if (-not (Test-Path $SrcXmlPath)) { throw "Missing config file: $SrcXmlPath" }

# 1. Deploy runtime XML configuration to C:\VirtualDisplayDriver\vdd_settings.xml
Write-Info "Deploying vdd_settings.xml to $RuntimeDir ..."
New-Item -ItemType Directory -Force -Path $RuntimeDir | Out-Null
if ((Test-Path $RuntimeXmlPath) -and (-not $ForceOverwriteConfig)) {
    $backupPath = "$RuntimeXmlPath.bak.$(Get-Date -Format 'yyyyMMddHHmmss')"
    Copy-Item -Path $RuntimeXmlPath -Destination $backupPath -Force
    Write-Info "Backed up existing config to $backupPath"
}
Copy-Item -Path $SrcXmlPath -Destination $RuntimeXmlPath -Force

# 2. Load native Win32 SetupAPI + newdev.dll installer helper
$csharp = @"
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class PadDeskVddInstaller
{
    private static readonly Guid GUID_DEVCLASS_DISPLAY = new Guid("4d36e968-e325-11ce-bfc1-08002be10318");
    private const uint DIGCF_PRESENT = 0x00000002;
    private const uint DIGCF_ALLCLASSES = 0x00000004;
    private const uint DICD_GENERATE_ID = 0x00000001;
    private const uint SPDRP_HARDWAREID = 0x00000001;
    private const uint DIF_REGISTERDEVICE = 0x00000019;
    private const uint INSTALLFLAG_FORCE = 0x00000001;
    private const uint INSTALLFLAG_NONINTERACTIVE = 0x00000004;

    [StructLayout(LayoutKind.Sequential)]
    private struct SP_DEVINFO_DATA
    {
        public uint cbSize;
        public Guid ClassGuid;
        public uint DevInst;
        public IntPtr Reserved;
    }

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern IntPtr SetupDiGetClassDevs(ref Guid ClassGuid, string Enumerator, IntPtr hwndParent, uint Flags);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiEnumDeviceInfo(IntPtr DeviceInfoSet, uint MemberIndex, ref SP_DEVINFO_DATA DeviceInfoData);

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool SetupDiGetDeviceRegistryProperty(
        IntPtr DeviceInfoSet, ref SP_DEVINFO_DATA DeviceInfoData, uint Property,
        out uint PropertyRegDataType, byte[] PropertyBuffer, uint PropertyBufferSize, out uint RequiredSize);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern IntPtr SetupDiCreateDeviceInfoList(ref Guid ClassGuid, IntPtr hwndParent);

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool SetupDiCreateDeviceInfo(
        IntPtr DeviceInfoSet, string DeviceName, ref Guid ClassGuid, string DeviceDescription,
        IntPtr hwndParent, uint CreationFlags, ref SP_DEVINFO_DATA DeviceInfoData);

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool SetupDiSetDeviceRegistryProperty(
        IntPtr DeviceInfoSet, ref SP_DEVINFO_DATA DeviceInfoData, uint Property,
        byte[] PropertyBuffer, uint PropertyBufferSize);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiCallClassInstaller(uint InstallFunction, IntPtr DeviceInfoSet, ref SP_DEVINFO_DATA DeviceInfoData);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiDestroyDeviceInfoList(IntPtr DeviceInfoSet);

    [DllImport("newdev.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool UpdateDriverForPlugAndPlayDevices(
        IntPtr hwndParent, string HardwareId, string FullInfPath, uint InstallFlags, out bool bRebootRequired);

    public static bool HasRootDevice(string targetHardwareId)
    {
        Guid classGuid = GUID_DEVCLASS_DISPLAY;
        IntPtr hDevInfo = SetupDiGetClassDevs(ref classGuid, "ROOT", IntPtr.Zero, DIGCF_ALLCLASSES);
        if (hDevInfo == new IntPtr(-1)) return false;

        try
        {
            uint index = 0;
            SP_DEVINFO_DATA devData = new SP_DEVINFO_DATA();
            devData.cbSize = (uint)Marshal.SizeOf(typeof(SP_DEVINFO_DATA));

            while (SetupDiEnumDeviceInfo(hDevInfo, index, ref devData))
            {
                index++;
                uint regType, reqSize;
                byte[] buf = new byte[1024];
                if (SetupDiGetDeviceRegistryProperty(hDevInfo, ref devData, SPDRP_HARDWAREID, out regType, buf, (uint)buf.Length, out reqSize))
                {
                    string multiSz = System.Text.Encoding.Unicode.GetString(buf, 0, (int)Math.Min(reqSize, (uint)buf.Length));
                    foreach (var id in multiSz.Split(new[] { '\0' }, StringSplitOptions.RemoveEmptyEntries))
                    {
                        if (string.Equals(id, targetHardwareId, StringComparison.OrdinalIgnoreCase))
                        {
                            return true;
                        }
                    }
                }
            }
            return false;
        }
        finally
        {
            SetupDiDestroyDeviceInfoList(hDevInfo);
        }
    }

    public static void CreateRootDeviceIfMissing(string hardwareId)
    {
        if (HasRootDevice(hardwareId)) return;

        Guid classGuid = GUID_DEVCLASS_DISPLAY;
        IntPtr hDevInfo = SetupDiCreateDeviceInfoList(ref classGuid, IntPtr.Zero);
        if (hDevInfo == new IntPtr(-1))
        {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "SetupDiCreateDeviceInfoList failed");
        }

        try
        {
            SP_DEVINFO_DATA devData = new SP_DEVINFO_DATA();
            devData.cbSize = (uint)Marshal.SizeOf(typeof(SP_DEVINFO_DATA));

            if (!SetupDiCreateDeviceInfo(hDevInfo, "MttVDD", ref classGuid, "Virtual Display Driver", IntPtr.Zero, DICD_GENERATE_ID, ref devData))
            {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "SetupDiCreateDeviceInfo failed");
            }

            // REG_MULTI_SZ requires double null termination
            byte[] hwIdBytes = System.Text.Encoding.Unicode.GetBytes(hardwareId + "\0\0");
            if (!SetupDiSetDeviceRegistryProperty(hDevInfo, ref devData, SPDRP_HARDWAREID, hwIdBytes, (uint)hwIdBytes.Length))
            {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "SetupDiSetDeviceRegistryProperty(SPDRP_HARDWAREID) failed");
            }

            if (!SetupDiCallClassInstaller(DIF_REGISTERDEVICE, hDevInfo, ref devData))
            {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "SetupDiCallClassInstaller(DIF_REGISTERDEVICE) failed");
            }
        }
        finally
        {
            SetupDiDestroyDeviceInfoList(hDevInfo);
        }
    }

    public static bool InstallInf(string hardwareId, string fullInfPath, bool nonInteractive)
    {
        uint flags = INSTALLFLAG_FORCE | (nonInteractive ? INSTALLFLAG_NONINTERACTIVE : 0u);
        bool rebootRequired;
        if (!UpdateDriverForPlugAndPlayDevices(IntPtr.Zero, hardwareId, fullInfPath, flags, out rebootRequired))
        {
            int err = Marshal.GetLastWin32Error();
            throw new Win32Exception(err, "UpdateDriverForPlugAndPlayDevices failed (Win32 error " + err + ")");
        }
        return rebootRequired;
    }
}
"@

if (-not ("PadDeskVddInstaller" -as [type])) {
    Add-Type -TypeDefinition $csharp -Language CSharp
}

# 3. Stage driver into Windows Driver Store first via pnputil
Write-Info "Staging MttVDD.inf into Windows Driver Store..."
$pnpOut = & pnputil.exe /add-driver "$InfPath" 2>&1
if ($LASTEXITCODE -ne 0 -and $LASTEXITCODE -ne 259) {
    Write-Warning ($pnpOut | Out-String)
}

# 4. Create Root\MttVDD device node (idempotent) and bind MttVDD.inf
$alreadyExists = [PadDeskVddInstaller]::HasRootDevice($HardwareId)
if ($alreadyExists) {
    Write-Info "Device node '$HardwareId' already exists; updating driver binding..."
} else {
    Write-Info "Creating root device node '$HardwareId'..."
    [PadDeskVddInstaller]::CreateRootDeviceIfMissing($HardwareId)
}

Write-Info "Installing driver from $InfPath ..."
$reboot = [PadDeskVddInstaller]::InstallInf($HardwareId, $InfPath, [bool]$Silent)
if ($reboot) {
    Write-Warning "Windows reported that a reboot may be required to complete driver activation."
}

# 5. Verify Named Pipe readiness (wait up to 5 seconds)
Write-Info "Verifying driver Named Pipe (\\.\pipe\$PipeName)..."
$pipeReady = $false
for ($i = 0; $i -lt 10; $i++) {
    try {
        $pipe = New-Object System.IO.Pipes.NamedPipeClientStream(".", $PipeName, [System.IO.Pipes.PipeDirection]::InOut)
        $pipe.Connect(500)
        $pipe.Dispose()
        $pipeReady = $true
        break
    } catch {
        Start-Sleep -Milliseconds 500
    }
}

if ($pipeReady) {
    Write-Info "SUCCESS: Virtual Display Driver is installed and Named Pipe is online!"
    exit 0
} else {
    Write-Warning "Driver installed, but Named Pipe \\.\pipe\$PipeName did not respond within 5s. Check Device Manager -> Display adapters -> Virtual Display Driver."
    exit 0
}
