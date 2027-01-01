#Requires -Version 5.1
<#
.SYNOPSIS
    Installs and configures Virtual Display Driver (MttVDD x64) for PadDesk.
.DESCRIPTION
    1. Ensures Administrator privileges (auto-elevates via UAC unless -NoElevate is specified).
    2. Deploys PadDesk's vdd_settings.xml (with Xiaomi Pad 6 Pro 16:10 presets) to C:\VirtualDisplayDriver\.
    3. Idempotently creates the Root\MttVDD virtual display device via Windows SetupAPI if absent.
    4. Installs MttVDD.inf via newdev.dll (UpdateDriverForPlugAndPlayDevicesW) without external GUI tools.
    5. Verifies Named Pipe (\\.\pipe\MTTVirtualDisplayPipe) availability.
.PARAMETER Repair
    Migrates the runtime configuration and restarts existing MttVDD devices.
    Installs the driver if its root device does not exist.
#>
[CmdletBinding()]
param(
    [switch]$Silent,
    [switch]$NoElevate,
    [switch]$AllowInteractiveFallback,
    [switch]$ForceOverwriteConfig,
    [switch]$Repair
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$InfPath = Join-Path $ScriptDir "MttVDD.inf"
$SrcXmlPath = Join-Path $ScriptDir "vdd_settings.xml"
$RuntimeDir = "C:\VirtualDisplayDriver"
$HardwareId = "Root\MttVDD"
$PipeName = "MTTVirtualDisplayPipe"

function Write-Info([string]$msg) {
    if (-not $Silent) { Write-Host "[PadDesk VDD] $msg" -ForegroundColor Cyan }
}

function Test-IsAdmin {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Assert-DriverPackage([string]$Inf, [string]$Config) {
    if (-not (Test-Path -LiteralPath $Inf -PathType Leaf)) { throw "找不到驱动 INF 文件：$Inf" }
    if (-not (Test-Path -LiteralPath $Config -PathType Leaf)) { throw "找不到驱动配置文件：$Config" }
}

function Enter-InstallMutex([string]$Name, [System.Security.AccessControl.MutexSecurity]$Security) {
    $created = $false
    $mutex = New-Object System.Threading.Mutex($false, $Name, [ref]$created, $Security)
    try {
        $actual = $mutex.GetAccessControl()
        $sections = [System.Security.AccessControl.AccessControlSections]::Owner -bor [System.Security.AccessControl.AccessControlSections]::Access
        if ($actual.GetSecurityDescriptorSddlForm($sections) -ne $Security.GetSecurityDescriptorSddlForm($sections)) {
            throw "驱动安装锁的所有者或访问权限不安全。"
        }
        try {
            if (-not $mutex.WaitOne(0)) { throw "已有驱动安装正在进行，请待其结束后重试。" }
        } catch [System.Threading.AbandonedMutexException] {
            # The previous installer exited without releasing its lock. This thread now owns it.
        }
        return $mutex
    } catch {
        $mutex.Dispose()
        throw
    }
}

function Set-PendingDriverReboot {
    $machine = [Microsoft.Win32.RegistryKey]::OpenBaseKey(
        [Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64)
    try {
        $security = New-Object System.Security.AccessControl.RegistrySecurity
        $security.SetSecurityDescriptorSddlForm("O:BAD:P(A;;KA;;;SY)(A;;KA;;;BA)(A;;KR;;;BU)")
        # A volatile HKLM key survives panel restarts but is discarded on a full Windows reboot.
        $key = $machine.CreateSubKey("SOFTWARE\PadDesk.VddReboot",
            [Microsoft.Win32.RegistryKeyPermissionCheck]::ReadWriteSubTree,
            [Microsoft.Win32.RegistryOptions]::Volatile, $security)
        try { $key.SetValue("Pending", 1, [Microsoft.Win32.RegistryValueKind]::DWord) }
        finally { $key.Dispose() }
    } finally {
        $machine.Dispose()
    }
}

$ExitRebootRequired = 2
$ExitPendingPipe = 3
$ExitCancelled = 4
function Get-BindingFailure([int]$NativeErrorCode) {
    $ErrorAuthenticodeTrustNotEstablished = 0xE0000242
    $ErrorAuthenticodePublisherNotTrusted = 0xE0000243
    $HResultAuthenticodeTrustNotEstablished = 0x800F0242
    $HResultAuthenticodePublisherNotTrusted = 0x800F0243
    $ErrorSignatureOsAttributeMismatch = 0xE0000244
    $HResultSignatureOsAttributeMismatch = 0x800F0244
    $CertInvalidName = 0x800B0114
    $CertUntrustedRoot = 0x800B0109
    $ErrorCancelled = 1223
    $HResultCancelled = 0x800704C7
    $code = '0x{0:X8}' -f $NativeErrorCode
    if ($NativeErrorCode -in @($ErrorCancelled, $HResultCancelled)) {
        return @{ Kind = "Cancelled"; Detail = "用户已取消驱动安装（$code）。" }
    }
    if ($NativeErrorCode -in @($ErrorAuthenticodeTrustNotEstablished, $ErrorAuthenticodePublisherNotTrusted,
        $HResultAuthenticodeTrustNotEstablished, $HResultAuthenticodePublisherNotTrusted)) {
        return @{ Kind = "PublisherTrust"; Detail = "系统尚未信任 SignPath Foundation 发布者（$code）。" }
    }
    if ($NativeErrorCode -in @($ErrorSignatureOsAttributeMismatch, $HResultSignatureOsAttributeMismatch)) {
        return @{ Kind = "Failed"; Detail = "驱动签名的操作系统属性与当前 Windows 版本不匹配（$code）。" }
    }
    if ($NativeErrorCode -eq $CertInvalidName) {
        return @{ Kind = "Failed"; Detail = "驱动签名证书包含无效的名称（$code）。" }
    }
    if ($NativeErrorCode -eq $CertUntrustedRoot) {
        return @{ Kind = "Failed"; Detail = "驱动签名证书链的根证书不受 Windows 信任（$code）。" }
    }
    return @{ Kind = "Other"; Detail = $null }
}

if (-not (Test-IsAdmin)) {
    if ($NoElevate) {
        throw "Administrator privileges are required to install Virtual Display Driver."
    }
    Write-Info "Requesting Administrator elevation via UAC..."
    $argList = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "`"$($MyInvocation.MyCommand.Path)`"")
    if ($Silent) { $argList += "-Silent" }
    if ($AllowInteractiveFallback) { $argList += "-AllowInteractiveFallback" }
    if ($ForceOverwriteConfig) { $argList += "-ForceOverwriteConfig" }
    if ($Repair) { $argList += "-Repair" }
    $powershell = Join-Path ([Environment]::SystemDirectory) "WindowsPowerShell\v1.0\powershell.exe"
    try {
        $proc = Start-Process -FilePath $powershell -ArgumentList $argList -Verb RunAs -Wait -PassThru
    } catch {
        $cause = $_.Exception.GetBaseException()
        if ($cause -is [System.ComponentModel.Win32Exception] -and
            (Get-BindingFailure $cause.NativeErrorCode).Kind -eq "Cancelled") {
            Write-Output "用户已取消驱动安装的管理员授权。"
            exit $ExitCancelled
        }
        throw
    }
    exit $proc.ExitCode
}

Assert-DriverPackage $InfPath $SrcXmlPath

# 1. Load native Win32 SetupAPI + newdev.dll installer helper
$csharp = @"
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.IO.Pipes;
using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Principal;
using System.Text;
using System.Threading.Tasks;
using System.Xml;
using Microsoft.Win32.SafeHandles;

public static class PadDeskVddInstaller
{
    private static readonly Guid GUID_DEVCLASS_DISPLAY = new Guid("4d36e968-e325-11ce-bfc1-08002be10318");
    private const uint DIGCF_PRESENT = 0x00000002;
    private const uint DIGCF_ALLCLASSES = 0x00000004;
    private const uint DICD_GENERATE_ID = 0x00000001;
    private const uint SPDRP_HARDWAREID = 0x00000001;
    private const uint DIF_REGISTERDEVICE = 0x00000019;
    private const uint DIF_PROPERTYCHANGE = 0x00000012;
    private const uint DICS_PROPCHANGE = 0x00000003;
    private const uint DICS_FLAG_GLOBAL = 0x00000001;
    private const uint DI_NEED_RESTART_OR_REBOOT = 0x00000180;
    private const uint DN_NEED_RESTART = 0x00000100;
    private const uint CM_PROB_NEED_RESTART = 0x0000000E;
    private const uint INSTALLFLAG_FORCE = 0x00000001;
    private const uint INSTALLFLAG_NONINTERACTIVE = 0x00000004;
    private const uint READ_CONTROL_AND_ATTRIBUTES = 0x00020080;
    private const uint WRITE_OWNER_AND_DACL = 0x000C0000;
    private const uint GENERIC_READ = 0x80000000;
    private const uint FILE_SHARE_READ = 1;
    private const uint OPEN_EXISTING = 0x00000003;
    private const uint OPEN_PATH_WITHOUT_FOLLOWING_LINK = 0x02200000;
    private const int ERROR_FILE_NOT_FOUND = 2;
    private const int ERROR_INVALID_DATA = 13;
    private const int ERROR_INSUFFICIENT_BUFFER = 122;
    private const int ERROR_ALREADY_EXISTS = 183;
    private const int ERROR_NO_MORE_ITEMS = 259;
    private const int ERROR_SUCCESS_REBOOT_REQUIRED = 3010;
    private const uint SE_FILE_OBJECT = 1;
    private const uint OWNER_AND_DACL_SECURITY_INFORMATION = 0x00000005;
    private const uint PROTECTED_DACL_SECURITY_INFORMATION = 0x80000000;
    private const int FileAttributeTagInfo = 9;
    private const string RuntimeAcl = "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;BU)(A;;FRFX;;;AU)(A;;FRFX;;;LS)";

    [StructLayout(LayoutKind.Sequential)]
    private struct SP_DEVINFO_DATA
    {
        public uint cbSize;
        public Guid ClassGuid;
        public uint DevInst;
        public IntPtr Reserved;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct SP_PROPCHANGE_PARAMS
    {
        public uint HeaderSize, InstallFunction;
        public uint StateChange, Scope, HwProfile;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct SP_DEVINSTALL_PARAMS
    {
        public uint cbSize, Flags, FlagsEx;
        public IntPtr hwndParent, InstallMsgHandler, InstallMsgHandlerContext, FileQueue, ClassInstallReserved;
        public uint Reserved;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)]
        public string DriverPath;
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

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool SetupDiSetClassInstallParams(IntPtr set, ref SP_DEVINFO_DATA device,
        ref SP_PROPCHANGE_PARAMS parameters, uint size);

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool SetupDiGetDeviceInstallParams(IntPtr set, ref SP_DEVINFO_DATA device,
        ref SP_DEVINSTALL_PARAMS parameters);

    [DllImport("cfgmgr32.dll", ExactSpelling = true)]
    private static extern uint CM_Get_DevNode_Status(out uint status, out uint problem, uint devInst, uint flags);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiDestroyDeviceInfoList(IntPtr DeviceInfoSet);

    [DllImport("newdev.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool UpdateDriverForPlugAndPlayDevices(
        IntPtr hwndParent, string HardwareId, string FullInfPath, uint InstallFlags, out bool bRebootRequired);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern SafeFileHandle CreateFile(
        string path, uint desiredAccess, uint shareMode, IntPtr attributes,
        uint creationDisposition, uint flags, IntPtr template);

    [StructLayout(LayoutKind.Sequential)]
    private struct SECURITY_ATTRIBUTES
    {
        public uint Length;
        public IntPtr Descriptor;
        public int InheritHandle;
    }

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool CreateDirectory(string path, ref SECURITY_ATTRIBUTES attributes);

    [StructLayout(LayoutKind.Sequential)]
    private struct FILE_ATTRIBUTE_TAG_INFO
    {
        public FileAttributes Attributes;
        public uint ReparseTag;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetFileInformationByHandleEx(
        SafeFileHandle handle, int infoClass, out FILE_ATTRIBUTE_TAG_INFO info, uint size);

    [StructLayout(LayoutKind.Sequential)]
    private struct FILE_INFORMATION
    {
        public uint Attributes;
        public System.Runtime.InteropServices.ComTypes.FILETIME Creation, Access, Write;
        public uint Volume, SizeHigh, SizeLow, LinkCount, IndexHigh, IndexLow;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetFileInformationByHandle(SafeFileHandle handle, out FILE_INFORMATION info);

    [DllImport("advapi32.dll")]
    private static extern uint GetSecurityInfo(
        SafeFileHandle handle, uint objectType, uint securityInfo, IntPtr owner, IntPtr group,
        IntPtr dacl, IntPtr sacl, out IntPtr descriptor);

    [DllImport("advapi32.dll")]
    private static extern uint SetSecurityInfo(SafeFileHandle handle, uint objectType, uint securityInfo,
        byte[] owner, IntPtr group, byte[] dacl, IntPtr sacl);

    [DllImport("advapi32.dll")]
    private static extern int GetSecurityDescriptorLength(IntPtr descriptor);

    [DllImport("kernel32.dll")]
    private static extern IntPtr LocalFree(IntPtr handle);

    private static RawSecurityDescriptor ReadSecurity(SafeFileHandle handle)
    {
        IntPtr descriptor;
        uint error = GetSecurityInfo(handle, SE_FILE_OBJECT, OWNER_AND_DACL_SECURITY_INFORMATION,
            IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, out descriptor);
        if (error != 0) throw new Win32Exception((int)error);
        try
        {
            var bytes = new byte[GetSecurityDescriptorLength(descriptor)];
            Marshal.Copy(descriptor, bytes, 0, bytes.Length);
            return new RawSecurityDescriptor(bytes, 0);
        }
        finally
        {
            LocalFree(descriptor);
        }
    }

    private static bool HasAdministratorWriteAccessOnly(RawSecurityDescriptor descriptor)
    {
        var admins = new SecurityIdentifier(WellKnownSidType.BuiltinAdministratorsSid, null);
        var system = new SecurityIdentifier(WellKnownSidType.LocalSystemSid, null);
        if (descriptor.DiscretionaryAcl == null ||
            (descriptor.ControlFlags & ControlFlags.DiscretionaryAclProtected) == 0 ||
            (!admins.Equals(descriptor.Owner) && !system.Equals(descriptor.Owner)))
            return false;

        // File read/execute, GENERIC_READ and GENERIC_EXECUTE are safe for other principals.
        const int readMask = (int)(FileSystemRights.ReadAndExecute | FileSystemRights.Synchronize)
            | unchecked((int)0xA0000000);
        foreach (GenericAce ace in descriptor.DiscretionaryAcl)
        {
            var rule = ace as QualifiedAce;
            if (rule == null) return false;
            if (rule.AceQualifier == AceQualifier.AccessAllowed &&
                !admins.Equals(rule.SecurityIdentifier) && !system.Equals(rule.SecurityIdentifier) &&
                (rule.AccessMask & ~readMask) != 0)
                return false;
        }
        return true;
    }

    private static void ApplyRuntimeSecurity(SafeFileHandle handle, RawSecurityDescriptor descriptor)
    {
        var owner = new byte[descriptor.Owner.BinaryLength];
        descriptor.Owner.GetBinaryForm(owner, 0);
        var dacl = new byte[descriptor.DiscretionaryAcl.BinaryLength];
        descriptor.DiscretionaryAcl.GetBinaryForm(dacl, 0);
        uint error = SetSecurityInfo(handle, SE_FILE_OBJECT,
            OWNER_AND_DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            owner, IntPtr.Zero, dacl, IntPtr.Zero);
        if (error != 0) throw new Win32Exception((int)error, "无法收紧驱动运行配置的访问权限。");
    }

    private static void CreateConfigDirectory(string folder)
    {
        var folderSecurity = new DirectorySecurity();
        folderSecurity.SetSecurityDescriptorSddlForm(RuntimeAcl);
        var descriptor = GCHandle.Alloc(folderSecurity.GetSecurityDescriptorBinaryForm(), GCHandleType.Pinned);
        try
        {
            var attributes = new SECURITY_ATTRIBUTES();
            attributes.Length = (uint)Marshal.SizeOf(typeof(SECURITY_ATTRIBUTES));
            attributes.Descriptor = descriptor.AddrOfPinnedObject();
            if (!CreateDirectory(folder, ref attributes))
            {
                int error = Marshal.GetLastWin32Error();
                if (error != ERROR_ALREADY_EXISTS) throw new Win32Exception(error);
            }
        }
        finally
        {
            descriptor.Free();
        }
    }

    private static SafeFileHandle OpenWithoutFollowingLink(string path, bool readContents)
    {
        uint access = READ_CONTROL_AND_ATTRIBUTES | WRITE_OWNER_AND_DACL;
        if (readContents) access |= GENERIC_READ;
        return CreateFile(path, access, FILE_SHARE_READ,
            IntPtr.Zero, OPEN_EXISTING, OPEN_PATH_WITHOUT_FOLLOWING_LINK, IntPtr.Zero);
    }

    private static FileAttributes CheckAttributes(SafeFileHandle handle, string path)
    {
        FILE_ATTRIBUTE_TAG_INFO info;
        if (!GetFileInformationByHandleEx(handle, FileAttributeTagInfo, out info,
            (uint)Marshal.SizeOf(typeof(FILE_ATTRIBUTE_TAG_INFO))))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        if ((info.Attributes & FileAttributes.ReparsePoint) != 0)
            throw new IOException("驱动配置路径包含重解析点，已停止安装：" + path);
        return info.Attributes;
    }

    private static XmlDocument ReadConfig(Stream stream)
    {
        var settings = new XmlReaderSettings();
        settings.DtdProcessing = DtdProcessing.Prohibit;
        settings.XmlResolver = null;
        settings.MaxCharactersInDocument = 4 * 1024 * 1024;
        try
        {
            var document = new XmlDocument { PreserveWhitespace = true, XmlResolver = null };
            using (var reader = XmlReader.Create(stream, settings))
                document.Load(reader);
            return document;
        }
        catch (XmlException)
        {
            return null;
        }
    }

    private static bool DisableD3D12AndFp16(XmlDocument document)
    {
        bool changed = false;
        foreach (string name in new[] { "D3D12SwapChain", "fp16_surface_support" })
        {
            foreach (XmlElement flag in document.GetElementsByTagName(name))
            {
                if (!String.Equals(flag.InnerText.Trim(), "true", StringComparison.OrdinalIgnoreCase)) continue;
                flag.InnerText = "false";
                changed = true;
            }
        }
        return changed;
    }

    private static void WriteConfig(string path, Action<Stream> write)
    {
        var security = new FileSecurity();
        security.SetSecurityDescriptorSddlForm(RuntimeAcl);
        bool created = false;
        try
        {
            using (var output = new FileStream(path, FileMode.CreateNew, FileSystemRights.Write,
                FileShare.None, 4096, FileOptions.None, security))
            {
                created = true;
                write(output);
            }
        }
        catch
        {
            if (created) File.Delete(path);
            throw;
        }
    }

    private static SafeFileHandle OpenConfigFile(string path, bool readContents)
    {
        SafeFileHandle file = OpenWithoutFollowingLink(path, readContents);
        try
        {
            if (file.IsInvalid)
            {
                int error = Marshal.GetLastWin32Error();
                if (error != ERROR_FILE_NOT_FOUND) throw new Win32Exception(error, "无法打开驱动配置文件：" + path);
                return file;
            }
            if ((CheckAttributes(file, path) & FileAttributes.Directory) != 0)
                throw new IOException("驱动配置路径不是文件：" + path);
            FILE_INFORMATION info;
            if (!GetFileInformationByHandle(file, out info))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            if (info.LinkCount != 1)
                throw new IOException("驱动配置文件存在其他硬链接，已停止安装：" + path);
            return file;
        }
        catch
        {
            file.Dispose();
            throw;
        }
    }

    public sealed class ConfigDeployment
    {
        public readonly bool Changed;
        public readonly string Message;

        public ConfigDeployment(bool changed, string message)
        {
            Changed = changed;
            Message = message;
        }
    }

    public static ConfigDeployment DeployConfig(string folder, string source, bool overwrite)
    {
        CreateConfigDirectory(folder);
        string target = Path.Combine(folder, "vdd_settings.xml");
        string backup = target + ".bak-" + Guid.NewGuid().ToString("N");
        var restricted = new RawSecurityDescriptor(RuntimeAcl);
        // Pin the two checked paths and refuse existing writers while migrating the ACLs.
        using (SafeFileHandle handle = OpenWithoutFollowingLink(folder, false))
        {
            if (handle.IsInvalid)
                throw new Win32Exception(Marshal.GetLastWin32Error(), "无法打开驱动配置目录：" + folder);
            if ((CheckAttributes(handle, folder) & FileAttributes.Directory) == 0)
                throw new IOException("驱动配置目录不是文件夹：" + folder);
            bool safeFolder = HasAdministratorWriteAccessOnly(ReadSecurity(handle));

            bool exists;
            XmlDocument document = null;
            bool swapChainMigrated = false;
            bool aclTightened = !safeFolder;
            using (SafeFileHandle file = OpenConfigFile(target, true))
            {
                exists = !file.IsInvalid;
                if (!safeFolder) ApplyRuntimeSecurity(handle, restricted);
                CheckAttributes(handle, folder);
                if (exists)
                {
                    if (!HasAdministratorWriteAccessOnly(ReadSecurity(file)))
                    {
                        ApplyRuntimeSecurity(file, restricted);
                        aclTightened = true;
                    }
                    CheckAttributes(file, target);
                    using (var input = new FileStream(file, FileAccess.Read))
                    {
                        document = ReadConfig(input);
                        if (document != null && !overwrite)
                        {
                            swapChainMigrated = DisableD3D12AndFp16(document);
                            if (!swapChainMigrated)
                            {
                                input.Position = 0;
                                WriteConfig(backup, input.CopyTo);
                                return new ConfigDeployment(false, aclTightened
                                    ? "运行配置：已收紧运行目录和配置权限，已备份并保留现有 vdd_settings.xml 自定义配置。"
                                    : "运行配置：已备份并保留现有 vdd_settings.xml 自定义配置。");
                            }
                        }
                    }
                }
            }

            string scratch = Path.Combine(folder, "vdd_settings." + Guid.NewGuid().ToString("N") + ".tmp");
            if (swapChainMigrated)
            {
                backup = target + ".bak";
                // The directory is restricted now. Reject links at the fixed backup path before replacing it.
                using (SafeFileHandle file = OpenConfigFile(backup, false))
                {
                    if (!file.IsInvalid && !HasAdministratorWriteAccessOnly(ReadSecurity(file)))
                    {
                        ApplyRuntimeSecurity(file, restricted);
                        aclTightened = true;
                    }
                }
                WriteConfig(scratch, document.Save);
            }
            else
            {
                using (var input = File.OpenRead(source))
                    WriteConfig(scratch, input.CopyTo);
            }
            try
            {
                if (exists)
                {
                    try
                    {
                        File.Replace(scratch, target, backup);
                    }
                    catch (Exception replaceError)
                    {
                        // ReplaceFile can move the original to the backup before failing.
                        if (!File.Exists(target) && File.Exists(backup))
                        {
                            try { File.Move(backup, target); }
                            catch (Exception restoreError)
                            {
                                throw new AggregateException("无法替换或恢复运行配置。", replaceError, restoreError);
                            }
                        }
                        throw;
                    }
                }
                else File.Move(scratch, target);
            }
            finally
            {
                File.Delete(scratch);
            }
            string prefix = aclTightened ? "运行配置：已收紧运行目录和配置权限。" : "运行配置：";
            if (swapChainMigrated)
                return new ConfigDeployment(true, prefix + "已应用 D3D11 SwapChain 稳定性迁移，原配置已备份至 vdd_settings.xml.bak，自定义设置已保留。");
            if (!exists) return new ConfigDeployment(true, prefix + "已写入 PadDesk 默认配置。");
            return new ConfigDeployment(true, prefix + (document != null
                ? "已备份原配置并按要求写入默认配置。" : "原配置无法安全解析，已备份并写入默认配置。"));
        }
    }

    private static int PipeTimeLeft(Stopwatch clock, int timeout)
    {
        int remaining = timeout - (int)clock.ElapsedMilliseconds;
        if (remaining <= 0) throw new TimeoutException("等待驱动控制管道 PONG 超时。");
        return remaining;
    }

    public static bool PingPipe(string name, int timeout)
    {
        var clock = Stopwatch.StartNew();
        using (var pipe = new NamedPipeClientStream(".", name, PipeDirection.InOut,
            PipeOptions.Asynchronous, TokenImpersonationLevel.Anonymous))
        {
            pipe.Connect(PipeTimeLeft(clock, timeout));
            bool messageMode = pipe.TransmissionMode == PipeTransmissionMode.Message;
            if (messageMode) pipe.ReadMode = PipeTransmissionMode.Message;
            byte[] request = Encoding.Unicode.GetBytes("PING\0");
            if (!pipe.WriteAsync(request, 0, request.Length).Wait(PipeTimeLeft(clock, timeout)))
                return false;
            byte[] reply = new byte[64];
            int count = 0;
            while (count < reply.Length)
            {
                Task<int> read = pipe.ReadAsync(reply, count, reply.Length - count);
                if (!read.Wait(PipeTimeLeft(clock, timeout))) return false;
                int bytesRead = read.Result;
                if (bytesRead == 0) return false;
                count += bytesRead;
                if (messageMode && !pipe.IsMessageComplete) continue;
                if (count >= 4 && reply[1] != 0)
                    return String.Equals(Encoding.ASCII.GetString(reply, 0, count).TrimEnd('\0', '\r', '\n'),
                        "PONG", StringComparison.OrdinalIgnoreCase);
                if (count >= 8 && count % 2 == 0)
                    return String.Equals(Encoding.Unicode.GetString(reply, 0, count).TrimEnd('\0', '\r', '\n'),
                        "PONG", StringComparison.OrdinalIgnoreCase);
            }
        }
        return false;
    }

    private static bool VisitRootDevices(string hardwareId, uint flags, Func<IntPtr, SP_DEVINFO_DATA, bool> visit)
    {
        Guid classGuid = GUID_DEVCLASS_DISPLAY;
        IntPtr hDevInfo = SetupDiGetClassDevs(ref classGuid, "ROOT", IntPtr.Zero, DIGCF_ALLCLASSES | flags);
        if (hDevInfo == new IntPtr(-1))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "无法枚举 Windows 根设备。");

        try
        {
            uint index = 0;
            SP_DEVINFO_DATA devData = new SP_DEVINFO_DATA();
            devData.cbSize = (uint)Marshal.SizeOf(typeof(SP_DEVINFO_DATA));

            var buffer = new byte[1024];
            while (SetupDiEnumDeviceInfo(hDevInfo, index++, ref devData))
            {
                uint regType, reqSize;
                while (!SetupDiGetDeviceRegistryProperty(hDevInfo, ref devData, SPDRP_HARDWAREID,
                    out regType, buffer, (uint)buffer.Length, out reqSize))
                {
                    int error = Marshal.GetLastWin32Error();
                    if (error == ERROR_INVALID_DATA)
                    {
                        reqSize = 0;
                        break;
                    }
                    if (error != ERROR_INSUFFICIENT_BUFFER || reqSize <= buffer.Length)
                        throw new Win32Exception(error, "无法读取根设备的硬件 ID。");
                    buffer = new byte[reqSize];
                }
                string multiSz = Encoding.Unicode.GetString(buffer, 0, (int)reqSize);
                foreach (string id in multiSz.Split(new[] { '\0' }, StringSplitOptions.RemoveEmptyEntries))
                {
                    if (!String.Equals(id, hardwareId, StringComparison.OrdinalIgnoreCase)) continue;
                    if (visit(hDevInfo, devData)) return true;
                    break;
                }
            }
            int enumerationError = Marshal.GetLastWin32Error();
            if (enumerationError != ERROR_NO_MORE_ITEMS)
                throw new Win32Exception(enumerationError, "无法枚举 Windows 根设备。");
            return false;
        }
        finally
        {
            SetupDiDestroyDeviceInfoList(hDevInfo);
        }
    }

    public static bool HasRootDevice(string hardwareId)
    {
        return VisitRootDevices(hardwareId, 0, (set, device) => true);
    }

    public static bool HasPresentRootDevice(string hardwareId)
    {
        return VisitRootDevices(hardwareId, DIGCF_PRESENT, (set, device) => true);
    }

    public sealed class RestartResult
    {
        public bool RebootRequired;
        public string Failure;
    }

    public static RestartResult RestartRootDevices(string hardwareId)
    {
        var result = new RestartResult();
        var failures = new List<string>();
        int count = 0;
        VisitRootDevices(hardwareId, DIGCF_PRESENT, (set, device) =>
        {
            count++;
            try
            {
                result.RebootRequired |= RestartDevice(set, ref device);
            }
            catch (Win32Exception error)
            {
                failures.Add(String.Format("设备节点 {0}：{1}（0x{2:X8}）", device.DevInst, error.Message, error.NativeErrorCode));
            }
            return false;
        });
        if (count == 0) failures.Add("找不到当前存在的 MttVDD 设备节点。");
        if (failures.Count != 0) result.Failure = String.Join("；", failures);
        return result;
    }

    private static bool RestartDevice(IntPtr set, ref SP_DEVINFO_DATA device)
    {
        var change = new SP_PROPCHANGE_PARAMS
        {
            HeaderSize = 2 * sizeof(uint),
            InstallFunction = DIF_PROPERTYCHANGE,
            StateChange = DICS_PROPCHANGE,
            Scope = DICS_FLAG_GLOBAL
        };
        if (!SetupDiSetClassInstallParams(set, ref device, ref change, (uint)Marshal.SizeOf(typeof(SP_PROPCHANGE_PARAMS))))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "无法设置设备重启参数。");
        if (!SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set, ref device))
        {
            int error = Marshal.GetLastWin32Error();
            if (error == ERROR_SUCCESS_REBOOT_REQUIRED) return true;
            throw new Win32Exception(error, "Windows 无法重启设备。");
        }

        var parameters = new SP_DEVINSTALL_PARAMS { cbSize = (uint)Marshal.SizeOf(typeof(SP_DEVINSTALL_PARAMS)) };
        if (!SetupDiGetDeviceInstallParams(set, ref device, ref parameters))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "无法读取设备安装参数。");
        if ((parameters.Flags & DI_NEED_RESTART_OR_REBOOT) != 0) return true;
        uint status, problem;
        return CM_Get_DevNode_Status(out status, out problem, device.DevInst, 0) == 0
            && ((status & DN_NEED_RESTART) != 0 || problem == CM_PROB_NEED_RESTART);
    }

    public static void CreateRootDeviceIfNotPresent(string hardwareId)
    {
        if (HasPresentRootDevice(hardwareId)) return;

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
            string message = String.Format(
                "UpdateDriverForPlugAndPlayDevices failed (0x{0:X8}): {1}", err, new Win32Exception(err).Message);
            throw new Win32Exception(err, message);
        }
        return rebootRequired;
    }
}
"@

if (-not ("PadDeskVddInstaller" -as [type])) {
    Add-Type -TypeDefinition $csharp -Language CSharp -ReferencedAssemblies "System.dll", "System.Xml.dll"
}

function Install-DriverBinding([bool]$Present) {
    # Stage the signed package before creating or updating the device node.
    Write-Info "Staging MttVDD.inf into Windows Driver Store..."
    $pnpUtil = Join-Path ([Environment]::SystemDirectory) "pnputil.exe"
    if (-not (Test-Path -LiteralPath $pnpUtil -PathType Leaf)) {
        throw "找不到 Windows 驱动程序包工具：$pnpUtil"
    }
    & {
        # PowerShell 5.1 can surface redirected native stderr as ErrorRecords.
        $ErrorActionPreference = "Continue"
        $global:LASTEXITCODE = $null
        $pnpOut = & $pnpUtil /add-driver $InfPath 2>&1
        $pnpExitCode = $global:LASTEXITCODE
        if ($null -eq $pnpExitCode) {
            throw "无法运行 PnPUtil：$($pnpOut | Out-String)"
        }
        if ($pnpExitCode -ne 0 -and $pnpExitCode -ne 259) {
            Write-Warning "PnPUtil 暂存驱动包失败（退出代码 $pnpExitCode）：$($pnpOut | Out-String)"
        }
    }

    if ($Present) {
        Write-Info "Device node '$HardwareId' already exists; updating driver binding..."
    } else {
        Write-Info "Creating root device node '$HardwareId'..."
        [PadDeskVddInstaller]::CreateRootDeviceIfNotPresent($HardwareId)
    }

    Write-Info "Installing driver from $InfPath ..."
    $nonInteractive = [bool]$Silent
    while ($true) {
        try {
            return [PadDeskVddInstaller]::InstallInf($HardwareId, $InfPath, $nonInteractive)
        } catch {
            $cause = $_.Exception.GetBaseException()
            if ($cause -isnot [System.ComponentModel.Win32Exception]) { throw }
            $failure = Get-BindingFailure $cause.NativeErrorCode
            if ($failure.Kind -eq "Cancelled") {
                Write-Output $failure.Detail
                exit $ExitCancelled
            }
            if ($failure.Kind -eq "PublisherTrust") {
                if ($nonInteractive -and $AllowInteractiveFallback) {
                    Write-Warning "$($failure.Detail) 请在 Windows 安全提示中确认安装。"
                    $nonInteractive = $false
                    continue
                }
                throw "$($failure.Detail) 请核对 Windows 安全提示中的发布者。"
            }
            if ($failure.Kind -eq "Failed") { throw $failure.Detail }
            throw
        }
    }
}

function Get-PipeFailure {
    Write-Info "Verifying driver Named Pipe (\\.\pipe\$PipeName)..."
    try {
        if (-not [PadDeskVddInstaller]::PingPipe($PipeName, 5000)) {
            return "驱动控制管道没有返回有效的 PONG。"
        }
    } catch {
        return $_.Exception.GetBaseException().Message
    }
    return $null
}

$lockSecurity = New-Object System.Security.AccessControl.MutexSecurity
$lockSecurity.SetSecurityDescriptorSddlForm("O:BAD:P(A;;0x1F0001;;;SY)(A;;0x1F0001;;;BA)")
$installLock = Enter-InstallMutex "Global\PadDeskVddInstallLock" $lockSecurity
try {
    Write-Info "Deploying vdd_settings.xml to $RuntimeDir ..."
    $config = [PadDeskVddInstaller]::DeployConfig($RuntimeDir, $SrcXmlPath, [bool]$ForceOverwriteConfig)
    Write-Output $config.Message

    $alreadyExists = [PadDeskVddInstaller]::HasRootDevice($HardwareId)
    $present = $alreadyExists -and [PadDeskVddInstaller]::HasPresentRootDevice($HardwareId)
    $reboot = $false
    if (-not $Repair -or -not $present) {
        $reboot = Install-DriverBinding $present
    }

    $pipeFailure = $null
    $restartFailure = $null
    if (-not $reboot) {
        $restartNeeded = $present -and ($Repair -or $config.Changed)
        if (-not $restartNeeded) {
            $pipeFailure = Get-PipeFailure
            $restartNeeded = $present -and ($null -ne $pipeFailure)
        }
        if ($restartNeeded) {
            Write-Info "Restarting device nodes for '$HardwareId'..."
            try {
                $restart = [PadDeskVddInstaller]::RestartRootDevices($HardwareId)
                $reboot = $restart.RebootRequired
                $restartFailure = $restart.Failure
            } catch {
                $restartFailure = $_.Exception.GetBaseException().Message
            }
            if ($restartFailure) { Write-Output "设备重启失败：$restartFailure" }
            elseif (-not $reboot) { Write-Output "虚拟显示设备已重启。" }
            if (-not $reboot) { $pipeFailure = Get-PipeFailure }
        }
    }

    if ($reboot) {
        try { Set-PendingDriverReboot }
        catch { Write-Output "未能记录待重启标记：$($_.Exception.GetBaseException().Message)" }
        Write-Output "Windows 要求重启电脑以激活驱动。重启后请在 PadDesk 中点击「重新检测」。"
        exit $ExitRebootRequired
    }

    if ($null -eq $pipeFailure) {
        if ($restartFailure) {
            Write-Output "控制管道已返回 PONG，但设备重启未完成。请在设备管理器中检查 Virtual Display Driver。"
            exit $ExitPendingPipe
        }
        Write-Info "SUCCESS: Virtual Display Driver is installed and Named Pipe is online!"
        exit 0
    }
    Write-Output "驱动已安装，但 5 秒内未能确认 \\.\pipe\$PipeName 就绪。请在设备管理器 → 显示适配器中检查 Virtual Display Driver。详情：$pipeFailure"
    exit $ExitPendingPipe
} finally {
    try { $installLock.ReleaseMutex() }
    finally { $installLock.Dispose() }
}
