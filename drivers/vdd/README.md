# PadDesk 开源虚拟显示驱动静默集成包（MttVDD x64）

本目录集成开源 MIT 协议的 [VirtualDrivers/Virtual-Display-Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver)（Driver-Only 极简版，无 106 MB 控制面板），供 PadDesk 宿主机静默安装与调用。

## 1. 驱动版本与签名校验
- **版本**：`26.12.3.103`（`2026-12-03`，x64 UMDF 2.25 / IddCx）
- **硬件 ID**：`Root\MttVDD`（Display Class `{4D36E968-E325-11CE-BFC1-08002BE10318}`）
- **数字签名**：`MttVDD.cat` 与 `MttVDD.dll` 均由 **SignPath Foundation (GlobalSign CA)** 有效签名（有效期至 `2027-09-08`），**Windows 10/11 无需开启 TestSigning 模式即可直接加载**。
- **重要约束**：切勿修改 `MttVDD.inf`、`MttVDD.dll`、`MttVDD.cat` 三文件，否则会破坏数字签名；所有分辨率/刷新率/光标定制均通过独立的 `vdd_settings.xml` 完成。

## 2. 已定制的 PadDesk 配置（`vdd_settings.xml`）
已在保留原始备份（`vdd_settings.original.xml`）的基础上，预置：
- **小米 Pad 6 Pro 16:10 黄金分辨率**：`2880×1800`、`2160×1350`、`1920×1200`（配合全局 `60 / 90 / 120 / 144 Hz`）
- **Windows 客户端 16:9 通用分辨率**：`1920×1080`、`2560×1440`
- **硬件光标分离支持**：`<HardwareCursor>true</HardwareCursor>`、`<AlphaCursorSupport>true</AlphaCursorSupport>`
- **D3D12 SwapChain 启用 & 日志关闭**：降低后台 IO 开销

## 3. 实测 Named Pipe 控制接口（从 `MttVDD.dll` 核实）
- **管道路径**：`\\.\pipe\MTTVirtualDisplayPipe`（权限 `D:(A;;GA;;;WD)`，安装后**普通非管理员权限进程即可直接通信**）
- **配置文件路径**：`C:\VirtualDisplayDriver\vdd_settings.xml`
- **支持的控制命令**：
  - `PING`（心跳检测）
  - `SETDISPLAYCOUNT <n>`（动态调整虚拟显示器数量，如 `0` / `1`）
  - `RELOAD_DRIVER`（重载配置）
  - `SETGPU <name>`（指定绑定 GPU）
  - `GETSETTINGS`（查询当前生效配置）

## 4. 一键静默安装与卸载

### 静默安装（自动弹出一次 UAC 提权）
```powershell
powershell -ExecutionPolicy Bypass -File D:\WTSD\paddesk\drivers\vdd\install-vdd.ps1
```
若已处于管理员终端（或由未来 Tauri/MSI 安装包以管理员权限静默调用）：
```powershell
powershell -ExecutionPolicy Bypass -File D:\WTSD\paddesk\drivers\vdd\install-vdd.ps1 -Silent -NoElevate
```

### 静默卸载（清理 `Root\MttVDD` 设备与驱动存储包）
```powershell
powershell -ExecutionPolicy Bypass -File D:\WTSD\paddesk\drivers\vdd\uninstall-vdd.ps1
```
如需连同 `C:\VirtualDisplayDriver\` 配置目录一并删除，追加 `-RemoveConfigDir`。
