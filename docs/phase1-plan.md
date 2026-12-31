# PadDesk Phase 1 开发任务编排计划（APK + Windows 免安装版交付）

> **阶段目标**：基于已验收的 Phase 0 Rust 核心引擎，完成 **Android 平板客户端 APK**（适配小米 Pad 6 Pro，支持 USB 3.2 直连与 LAN 自动发现）与 **Windows 免安装便携版 EXE**（含 **Tauri v2 图形化宿主机控制台** + **纯 Rust 桌面端 Viewer** + 内嵌开源 VDD 静默安装），最终打包输出可直接安装的 `APK` 与免安装绿色 `EXE` 压缩包/目录。  
> **任务分级**：**L3（跨模块 / 跨端 Android NDK + Kotlin + Tauri v2 + USB 底层协议）**  
> **交付目录**：`D:\WTSD\paddesk\dist\`
> - `dist\PadDesk-arm64-v8a.apk`（小米 Pad 6 Pro 等 ARM64 Android 平板直接安装）
> - `dist\PadDesk-Windows-x64-Portable\`（免安装绿色目录，含 `PadDesk-Host.exe`、`PadDesk-Viewer.exe`、`vdd\` 静默驱动包与说明）

---

## 1. 任务依赖 DAG

```mermaid
flowchart LR
    P1["P1: nusb 纯 Rust USB ADB 隧道 + Host/Client-Core 双模接入\n(Codex / current)"]
    P2["P2: paddesk-client-ffi (UniFFI ARM64 .so)\n(Codex / new-child)"]
    P3["P3: apps/host-ui (Tauri v2 宿主机免安装 EXE)\n(Codex / new-child)"]
    P4["P4: apps/android (Kotlin + Compose + SurfaceView + MediaCodec APK)\n(Codex / current)"]
    P5["P5: 独立 Code Review + 修复\n(Codex 新会话)"]
    P6["P6: 打包 dist/ 免安装版 + 小米 Pad 6 Pro 实机联调验收\n(Antigravity)"]

    P1 --> P2
    P1 --> P3
    P2 --> P4
    P3 --> P5
    P4 --> P5
    P5 --> P6
```

---

## 2. 子任务编排明细表

| 批次 | 编号 | 任务范围与核心产出 | 目标 Agent | 模型 / 档位 | 工作区策略 | 验收标准（客观证据） |
| :--- | :---: | :--- | :---: | :---: | :---: | :--- |
| **Wave 1** | **P1** | 在 `paddesk-transport` 实现纯 Rust **`nusb` ADB Bulk 隧道**（免外部 `adb.exe`，自动发现小米 Pad 6 Pro `0xFF/0x42/0x01` 接口、`CNXN`→`OPEN("localabstract:paddesk_usb")`→`WRTE` 异步多路复用 + `UsbMuxHeader` 优先级调度）并接入 `paddesk-host` 与 `paddesk-client-core`（支持 USB 与 LAN 双模接入；Android 侧支持监听 `localabstract:paddesk_usb`）。 | Codex | `gpt-6.2-sol` / `high` | `current` | `cargo test --workspace` & `clippy -D warnings` 全通过；`cargo ndk -t arm64-v8a check` 通过；`nusb` 枚举可识别已连接的 `882a0935` 小米 Pad 6 Pro。 |
| **Wave 2<br>（并行）** | **P2** | 新增 `crates/paddesk-client-ffi`（基于 `UniFFI`）：封装 `paddesk-client-core` 为安全 Kotlin API（LAN 发现、USB `LocalServerSocket` 隧道桥接、配对 PIN、拉取完整 Annex-B 帧、光标形状/位置事件、多点触控/键鼠发送、HUD 诊断统计、优雅断连），用 `cargo-ndk` 编译生成 **16KB 页对齐**的 `libpad_desk_client.so`（`arm64-v8a`）与 Kotlin 绑定。 | Codex | `gpt-6.2-sol` / `high` | `new-child` (`client-ffi`) | `cargo ndk -t arm64-v8a --platform 31 build --release -p paddesk-client-ffi` 退出码 0；`llvm-objdump -p` 校验 ELF `LOAD` 对齐 `2**14`（16KB）；生成完整 Kotlin 绑定代码。 |
| **Wave 2<br>（并行）** | **P3** | 新增 `apps/host-ui`（**Tauri v2** + 轻量前端 + 系统托盘）：集成 `paddesk-host` 引擎、托盘常驻（关窗销毁 WebView2 保持低内存）、图形化状态仪表盘（VDD 状态与一键检测、USB/LAN 客户端连接状态、本机 IP 与配对 PIN/二维码、分辨率 `2880×1800`/`2160×1350`/`1920×1200` 与 60/90/120Hz 预设、编码器/画质开关、一键断开回收虚拟屏），支持直接构建绿色免安装单 EXE（`tauri build --no-bundle` 或便携产物）。 | Codex | `gpt-6.2-sol` / `high` | `new-child` (`host-ui-tauri`) | 前端构建与 `cargo build --release` 退出码 0；生成可独立运行的 `PadDesk-Host.exe` 免安装版；验证托盘启动、配对状态 API 与关闭回收流程无报错。 |
| **Wave 3** | **P4** | 合并 P2/P3 后，构建 `apps/android`（Kotlin + Jetpack Compose + `SurfaceView` + Gradle Wrapper + 国内镜像回退配置）：<br>1. 接入 `libpad_desk_client.so` 与 UniFFI Kotlin 绑定；<br>2. `MediaCodec` 异步低延迟硬解（HEVC 主力 / H.264 兜底、`KEY_LOW_LATENCY=1`、`KEY_PRIORITY=0`、高通低延迟扩展）零拷贝直出 `SurfaceView`，显式申请 `Surface.setFrameRate` 解锁高刷；<br>3. 本地光标 Overlay 独立绘制 + 原生多点触控 & 触控板相对模式切换 + 悬浮办公快捷键栏（Esc/Ctrl/Alt/Win/软键盘）+ 三指呼出诊断 HUD；<br>4. 内置 `LocalServerSocket("paddesk_usb")` USB 零配置接入 + LAN mDNS/UDP 自动发现与扫码/IP 连接 + `ForegroundService` 保活（适配小米 HyperOS）；<br>5. 编译输出可安装 APK（`assembleRelease` / 调试签名版，免手工签名即可直接安装测试）。 | Codex | `gpt-6.2-sol` / `high` | `current` | `./gradlew assembleRelease`（或可安装签名 APK 任务）退出码 0；产出的 APK 内包含 `lib/arm64-v8a/libpad_desk_client.so` 且通过 16KB 页对齐与 `adb install` 真机安装验证。 |
| **Wave 4** | **P5** | 独立 Code Review（强制新会话）：重点审查 `nusb` USB 异步协议与缓冲区边界、UniFFI 内存生命周期与线程安全、Android `MediaCodec` 异常自愈与 `SurfaceView` 生命周期、Tauri v2 托盘与引擎关停释放；修复所有 Critical/High 问题。 | Codex | `gpt-6.2-sol` / `high` | `current`（只读审查 + 针对性修复） | Review 报告落盘，High/Critical 清零，全量构建与测试退出码 0。 |
| **Wave 4** | **P6** | 打包免安装产物至 `D:\WTSD\paddesk\dist\`：<br>1. `dist\PadDesk-arm64-v8a.apk`（同步 `adb install -r` 部署至已连接的小米 Pad 6 Pro 并验证启动与 USB 端口监听）；<br>2. `dist\PadDesk-Windows-x64-Portable\` + `PadDesk-Windows-x64-Portable.zip`（含免安装 `PadDesk-Host.exe`、`PadDesk-Viewer.exe`、`drivers\vdd\` 及 `README.txt`）；<br>校验全部产物 SHA-256 与运行冒烟并交付用户。 | Antigravity | `gemini-4-neon` / `high` | `current` | `dist\` 产物齐全、可独立运行、小米 Pad 6 Pro 安装启动成功并给出完整使用指引。 |
