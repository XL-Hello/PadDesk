#Requires -Version 5.1
<#
.SYNOPSIS
    Silently removes the Root\MttVDD virtual display device and uninstalls MttVDD driver package.
#>
[CmdletBinding()]
param(
    [switch]$Silent,
    [switch]$NoElevate,
    [switch]$RemoveConfigDir
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$HardwareId = "Root\MttVDD"
$RuntimeDir = "C:\VirtualDisplayDriver"

function Write-Info([string]$msg) {
    if (-not $Silent) { Write-Host "[PadDesk VDD] $msg" -ForegroundColor Yellow }
}

function Test-IsAdmin {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

if (-not (Test-IsAdmin)) {
    if ($NoElevate) {
        throw "Administrator privileges are required to uninstall Virtual Display Driver."
    }
    Write-Info "Requesting Administrator elevation via UAC..."
    $argList = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "`"$($MyInvocation.MyCommand.Path)`"")
    if ($Silent) { $argList += "-Silent" }
    if ($RemoveConfigDir) { $argList += "-RemoveConfigDir" }
    $proc = Start-Process -FilePath "powershell.exe" -ArgumentList $argList -Verb RunAs -Wait -PassThru
    exit $proc.ExitCode
}

$csharp = @"
using System;
using System.Runtime.InteropServices;

public static class PadDeskVddUninstaller
{
    private const uint DIGCF_ALLCLASSES = 0x00000004;
    private const uint SPDRP_HARDWAREID = 0x00000001;
    private const uint DIF_REMOVE = 0x00000005;

    [StructLayout(LayoutKind.Sequential)]
    private struct SP_DEVINFO_DATA
    {
        public uint cbSize;
        public Guid ClassGuid;
        public uint DevInst;
        public IntPtr Reserved;
    }

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern IntPtr SetupDiGetClassDevs(IntPtr ClassGuid, string Enumerator, IntPtr hwndParent, uint Flags);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiEnumDeviceInfo(IntPtr DeviceInfoSet, uint MemberIndex, ref SP_DEVINFO_DATA DeviceInfoData);

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool SetupDiGetDeviceRegistryProperty(
        IntPtr DeviceInfoSet, ref SP_DEVINFO_DATA DeviceInfoData, uint Property,
        out uint PropertyRegDataType, byte[] PropertyBuffer, uint PropertyBufferSize, out uint RequiredSize);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiCallClassInstaller(uint InstallFunction, IntPtr DeviceInfoSet, ref SP_DEVINFO_DATA DeviceInfoData);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiDestroyDeviceInfoList(IntPtr DeviceInfoSet);

    public static int RemoveRootDevices(string targetHardwareId)
    {
        int removed = 0;
        IntPtr hDevInfo = SetupDiGetClassDevs(IntPtr.Zero, "ROOT", IntPtr.Zero, DIGCF_ALLCLASSES);
        if (hDevInfo == new IntPtr(-1)) return 0;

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
                            if (SetupDiCallClassInstaller(DIF_REMOVE, hDevInfo, ref devData))
                            {
                                removed++;
                            }
                            break;
                        }
                    }
                }
            }
            return removed;
        }
        finally
        {
            SetupDiDestroyDeviceInfoList(hDevInfo);
        }
    }
}
"@

if (-not ("PadDeskVddUninstaller" -as [type])) {
    Add-Type -TypeDefinition $csharp -Language CSharp
}

Write-Info "Removing '$HardwareId' device nodes..."
$count = [PadDeskVddUninstaller]::RemoveRootDevices($HardwareId)
Write-Info "Removed $count virtual display device node(s)."

# Delete matching MttVDD OEM driver packages from Windows Driver Store
Write-Info "Cleaning MttVDD packages from Windows Driver Store..."
$enumOut = (& pnputil.exe /enum-drivers | Out-String)
$blocks = $enumOut -split "(\r?\n){2,}"
foreach ($b in $blocks) {
    if ($b -match "mttvdd\.inf" -and $b -match "(oem\d+\.inf)") {
        $oemInf = $Matches[1]
        Write-Info "Deleting driver package $oemInf ..."
        & pnputil.exe /delete-driver $oemInf /uninstall /force | Out-Null
    }
}

if ($RemoveConfigDir -and (Test-Path $RuntimeDir)) {
    Remove-Item -Path $RuntimeDir -Recurse -Force
    Write-Info "Removed $RuntimeDir"
}

Write-Info "Uninstall completed."
