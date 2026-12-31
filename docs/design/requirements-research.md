# PadDesk 软件需求调研文档

> **文档版本**：v1.1（需求范围与目标硬件基线已锁定，待审核）  
> **创建/更新日期**：2026-12-31  
> **目标仓库**：`PadDesk`  
> **项目性质**：个人自用 / 开源项目（推荐 `MIT OR Apache-2.0` 双协议）  
> **文档用途**：作为 PadDesk 项目的正式需求基线与技术可行性调研规格书；经审核通过后，将直接作为后续《系统架构与通信协议设计文档》及 Phase 0 PoC 开发的输入依据。

---

## 1. 项目背景、定位与已锁定范围

### 1.1 项目愿景
**PadDesk** 是一款面向桌面办公与副屏扩展场景的**超低延迟虚拟显示器与远程交互软件**，核心对标产品为 [spacedesk](https://www.spacedesk.net/)，并使用 **Rust** 重构核心引擎。

本项目不追求公网远控或跨网穿透，而是聚焦 **USB 直连** 与 **局域网（LAN / WLAN / 热点）** 两种本地高速连接方式，集中攻克三个核心体验指标：

1. **极高运行效率（Efficiency）**：基于 Rust 零成本抽象、无 GC 停顿与全链路 D3D11/DXGI 零拷贝硬编流水线，大幅降低 Intel 集显宿主机的 CPU、内存与功耗占用，静止办公画面近零资源消耗。
2. **办公文字极致清晰（Fidelity）**：针对 spacedesk 在代码、文档场景下常见的文字发虚、彩边与色块问题，采用 16:10 点对点分辨率适配、HEVC 高码率/10-bit 硬件编解码、脏矩形驱动与静止帧清晰化刷新（Static Frame Sharpening）。
3. **控制极致跟手（Responsiveness）**：通过视频/控制双通道分离、本地硬件光标独立渲染、客户端零缓冲硬解队列与 Windows 原生触控注入，将操控延迟压至接近物理副屏水准。

### 1.2 已锁定的范围决策（Baseline Decisions）

| 决策项 | 已确认基线 | 架构与开发影响 |
| :--- | :--- | :--- |
| **目标平台矩阵** | 宿主机：**Windows 10/11 (x64)**<br>客户端：**Android 平板** + **Windows 桌面端** | 首期彻底排除 iOS/iPadOS 与 Web 端，减少 Apple 生态签名、`usbmuxd` 与浏览器兼容性负担，集中打磨双端体验。 |
| **核心场景聚焦** | **办公双屏 + 键鼠 + 普通多点触控** | 优先打磨文字锐度、光标跟手、多指触控、窗口不丢失；手写笔压感/倾斜/防误触与音频转发归入 Phase 2，协议层仅预留扩展位。 |
| **虚拟显示驱动策略** | **通过抽象层兼容开源 IddCx 驱动** | 不在初期消耗大量时间折腾 WDK 驱动开发与商业 WHQL 签名；先通过 `VirtualDisplayBackend` Trait 对接开源 MIT 协议的 `VirtualDisplayDriver`（Named Pipe / XML）及 `SetDisplayConfig`，快速跑通 Rust 串流引擎。 |
| **发布与授权属性** | **个人自用 / 开源项目** | 坚持零闭源商业 SDK 依赖、代码可一键复现构建；推荐采用 Rust 社区标准的 `MIT OR Apache-2.0` 双协议。 |
| **主力验证硬件基线** | **Intel CPU（含核显 iGPU）Windows PC + 小米 Pad 6 Pro** | 编解码策略围绕 **Intel QSV（经 Windows Media Foundation D3D11 零拷贝）** 与 **骁龙 8+ Gen 1（HEVC/H.264 硬解、不支持 AV1 硬解、2880×1800 16:10、USB 3.2 Gen 1）** 精准调优。 |

### 1.3 明确非目标（Non-Goals）
- **不做公网转发 / NAT 穿透 / 云端账号体系**：所有发现、认证与数据流严格限定于 USB 与本地局域网。
- **不做首期 iOS / iPadOS / macOS / Web 支持**：仅在 Rust Core 分层上保持平台无关性，不投入任何非目标端适配代码。
- **不做首期重型数位屏绘图引擎**：暂不处理压感曲线、倾斜角校准与复杂画图软件兼容，待办公双屏与触控闭环后再迭代。

---

## 2. 目标硬件基线深度画像与针对性策略

针对已锁定的主力测试环境，提前明确硬件边界能避免大量“纸上谈兵”的无效设计：

### 2.1 宿主机基线：Intel CPU（带集成显卡 iGPU）Windows 电脑
- **图形与编码能力**：
  - 搭载 **Intel Quick Sync Video (QSV)** 硬件编码引擎，支持 **H.264 (AVC)** 与 **HEVC (H.265 8-bit/10-bit)** 硬件编码（较新世代核显如 11 代/12 代及以上亦支持 HEVC 4:4:4 编码）。
  - **关键工程洞察**：虽然 Intel 核显与 CPU 共享系统内存，但 GPU 侧纹理通常以硬件 Tiled 格式排布；若将 DXGI 采集帧 `Map/Unmap` 回 CPU 再送软编/硬编，仍会触发昂贵的内存解排与 GPU 管线同步停顿（Pipeline Stall）。因此**必须坚持全链路 D3D11 零拷贝**：`DXGI Desktop Duplication (ID3D11Texture2D)` → `D3D11 Video Processor (色彩转换/缩放)` → `Windows Media Foundation Hardware MFT (Intel QSV)`。
  - **通用性红利**：采用 Windows 原生 **Media Foundation + `IMFDXGIDeviceManager`** 作为默认硬件编码后端，既能零依赖直接调用 Intel QSV，又能天然兼容开源社区其他用户的 NVIDIA / AMD 显卡，避免捆绑体积庞大的第三方 C++ SDK。

### 2.2 客户端基线：小米 Pad 6 Pro
- **屏幕规格**：**11 英寸 IPS LCD，原生分辨率 `2880 × 1800`（16:10 比例，~309 PPI），支持 60 / 90 / 120 / 144 Hz**。
  - **分辨率适配策略**：16:10 极其适合作为编程与文档办公副屏！虚拟屏默认提供三档 16:10 黄金分辨率预设，确保**零黑边、整数/高清缩放**：
    - `2880 × 1800`（原生 2.8K 点对点，推荐 Windows 200% 或 175% 缩放，字迹最锐利）
    - `2160 × 1350`（平衡高分与带宽，推荐 Windows 150% 缩放）
    - `1920 × 1200`（极速低延迟/高刷 90–120Hz 办公档，推荐 Windows 125% 缩放）
- **SoC 与硬解边界**：**高通骁龙 8+ Gen 1（Adreno 730）**。
  - **硬解支持**：**H.264** 与 **HEVC (H.265 8-bit & 10-bit)** 满血硬件解码，支持 Android `MediaCodec` 低延迟模式（`KEY_LOW_LATENCY`）。
  - **硬解禁区（重要发现）**：骁龙 8+ Gen 1 **不支持 AV1 硬件解码**（高通从 8 Gen 2 起才引入 AV1 硬解），软解 AV1 会导致发热与高延迟，因此 **AV1 明确排除出当前范围**。
  - **色彩采样现实**：Android 移动端 MediaCodec 硬解主力格式为 **YUV 4:2:0（NV12 / P010）**，对 YUV 4:4:4 硬解支持极少。因此在小米 Pad 6 Pro 上实现“办公文字极致清晰”的正确技术路线是：**2880×1800 原生点对点分辨率 + HEVC 高码率（30–80 Mbps）/ 10-bit + 静止帧超低 QP 清晰刷新（或可选局域无损脏块补丁）**，而不是强行推送安卓无法硬解的 4:4:4 视频流（Windows 桌面客户端则可按硬件能力额外开放 4:4:4 选项）。
- **USB 接口能力**：**USB Type-C，支持 USB 3.2 Gen 1（理论 5 Gbps）**。
  - **带宽策略**：搭配 USB 3.x 数据线时带宽极其充裕，可轻松支撑 2.8K@60–120Hz 的极高码率（50–120 Mbps）与极低压缩延迟；若用户插上普通 USB 2.0 充电线（480 Mbps 理论 / ~250+ Mbps 实测），依然足以流畅运行 2.8K@60Hz，客户端诊断 HUD 应显示当前协商的 USB 速率（High-Speed vs SuperSpeed）以便排查线材瓶颈。
  - **系统适配注意**：小米 HyperOS / MIUI 存在后台杀进程、USB 调试安全权限（“USB 调试（安全设置）”）、以及刷新率按 App 锁定 60Hz 等特性，客户端需显式请求高刷新率（`Display.Mode` / `FrameRate` API）并做好连接保活（Foreground Service）。

---

## 3. 竞品调研与差距分析

| 维度 | spacedesk（主对标） | SuperDisplay（有线体验标杆） | Sunshine + Moonlight（画质/无线标杆） | **PadDesk（锁定范围目标）** |
| :--- | :--- | :--- | :--- | :--- |
| **宿主机 / 客户端** | Win / 全端 | Win / Android | 全端 / 全端 | **Windows (Intel iGPU 优先) / Android + Windows** |
| **接入方式** | LAN (TCP/IP)、USB (AOAP/Tethering) | USB、Wi-Fi | 仅网络（LAN/WAN） | **USB 直连（纯 Rust `nusb`）+ LAN（QUIC/UDP）** |
| **典型端到端延迟** | USB ~20–50ms；Wi-Fi 40–100ms+ | USB ~15–25ms | 5GHz LAN ~10–25ms | **USB ≤ 18–25ms；5GHz LAN ≤ 22–35ms** |
| **办公文字清晰度** | 压缩块明显，小字发虚/彩边 | 较好，可调项少 | 极佳（高码率 HEVC / 4:4:4） | **原生 16:10 点对点 + HEVC 高码率 + 静止帧锐化刷新** |
| **光标跟手度** | 光标随视频编码，易发粘拖影 | 跟手度高 | 鼠标跟手，触控配置繁琐 | **本地硬件光标分离渲染 + 独立高优控制通道** |
| **触控与手势** | 基础触控，高延迟下体验一般 | 极佳（含压感笔） | 非原生副屏触控 | **原生 Windows 多点触控（缩放/滚动/点击）** |
| **虚拟屏管理** | 闭源自有驱动，偶尔残留状态 | 闭源自有驱动 | 需手动折腾第三方虚拟屏 | **抽象层兼容开源 VDD，断连自动回收防窗口丢失** |
| **开源与技术栈** | 闭源商业授权 | 闭源付费 | 开源 C++（非原生副屏工具） | **开源 Rust 核心，零商业 SDK，易二次开发** |

### spacedesk 在办公双屏场景的 5 大核心痛点
1. **TCP 队头阻塞引发的无线抖动**：Wi-Fi 偶发丢包即卡顿、积压并拖累鼠标响应。
2. **过度压缩导致代码/文档发虚**：低码率 + 4:2:0 压缩使细小字体产生明显糊边与块效应。
3. **光标与视频流耦合**：即使网络仅 25–30ms 延迟，光标不分离仍会带来明显“拖拽粘滞感”。
4. **高分屏下 CPU/功耗偏高**：2.8K 等高分辨率若未走全链路零拷贝硬件编解码，轻薄本（Intel 集显）极易风扇狂转、掉帧。
5. **异常断连导致窗口“失踪”**：平板息屏、拔线或断网后虚拟屏仍挂在 Windows 中，主屏工作窗口留在看不见的扩展区里。

---

## 4. 功能需求规格（Functional Requirements）

> 优先级说明：**P0** = MVP 必选（聚焦办公双屏 + 普通触控 + 开源 VDD + Android/Windows 客户端）；**P1** = 办公体验进阶；**P2** = 后续演进（暂不阻塞首期）。

### 4.1 宿主机虚拟显示与开源驱动适配（Host Display）

| ID | 需求项 | 详细描述 | 优先级 |
| :--- | :--- | :--- | :---: |
| **FR-DISP-01** | 虚拟屏驱动抽象层（`VirtualDisplayBackend`） | 宿主机不硬编码绑定单一驱动，通过 Rust Trait 抽象“创建/启用/配置模式/禁用/销毁”生命周期。首期内置两个后端：<br>1. **`VddBackend`（主力）**：兼容开源 [VirtualDisplayDriver](https://github.com/VirtualDrivers/Virtual-Display-Driver)（MIT 协议），通过其 Named Pipe 与 `vdd_settings.xml` + Windows `SetDisplayConfig` / `ChangeDisplaySettingsEx` 实现自动化管理；<br>2. **`PhysicalMirrorBackend`（开发兜底）**：无虚拟屏驱动时可捕获指定物理屏用于联调与回归测试。 | P0 |
| **FR-DISP-02** | 自适应 16:10 分辨率与扩展排布 | 客户端连接时上报屏幕物理尺寸、分辨率、DPI 与当前方向（如小米 Pad 6 Pro 上报 `2880×1800`）；宿主机自动匹配或一键切换预设分辨率（`2880×1800` / `2160×1350` / `1920×1200` 等），支持扩展模式、镜像模式以及与主屏的相对位置（左/右/上/下）持久化记忆。 | P0 |
| **FR-DISP-03** | 断连自动回收防窗口丢失 | 监测到客户端断开（拔线/息屏/心跳超时）后进入可配置宽限期（默认 8 秒，支持快速重连无感恢复）；超时未恢复则自动禁用/断开虚拟屏，触发 Windows 自动将副屏窗口安全回迁至主屏；宿主机程序异常退出或重启时具备残留状态自检与恢复机制。 | P0 |
| **FR-DISP-04** | 横竖屏方向自动同步 | 平板旋转屏幕时，可选自动通知宿主机调用 Windows API 切换虚拟屏旋转角度（0°/90°/180°/270°），并无缝重建采集与编码会话。 | P1 |
| **FR-DISP-05** | 90Hz / 120Hz 高刷支持 | 在 60Hz 稳定基线之上，支持虚拟屏与采集/编码管线切换至 90Hz 或 120Hz（适配小米 Pad 6 Pro 高刷面板），并在客户端显式声明高帧率。 | P1 |
| **FR-DISP-06** | 虚拟屏环境一键检测与引导 | 启动时自动检测系统是否已安装兼容的开源 IddCx 虚拟显示驱动及其版本/Named Pipe 可用性；未安装时在 UI 给出清晰的开源驱动下载与一键检测指引。 | P0 |

### 4.2 视频采集、编码与办公画质增强（Capture & Codec）

| ID | 需求项 | 详细描述 | 优先级 |
| :--- | :--- | :--- | :---: |
| **FR-VID-01** | 全链路 D3D11 零拷贝采集与色转 | 基于 `windows-rs` 调用 **DXGI Desktop Duplication** 直接获取虚拟屏的 `ID3D11Texture2D`，使用 **D3D11 Video Processor** 在显存内完成 BGRA → NV12 / P010 转换与必要缩放，严禁整帧像素拷回 CPU 内存。 | P0 |
| **FR-VID-02** | 硬件编码后端抽象与 Intel QSV 优先调优 | 定义 `VideoEncoder` Trait，首期以 **Windows Media Foundation Hardware MFT（零拷贝 `IMFDXGIDeviceManager`）** 为主力后端，重点针对 **Intel 集显 QSV** 调优低延迟参数（关闭 B 帧、开启 LowLatency 模式、合理 GOP/IDR 策略、动态码率调整），并自动兼容 AMD/NVIDIA 显卡。 | P0 |
| **FR-VID-03** | HEVC 主力 + H.264 通用兜底 | 首期支持 **HEVC (H.265)**（高分办公画质效率最优，小米 Pad 6 Pro 与 Intel QSV 均原生硬编硬解）与 **H.264**（最广设备兜底）；连接握手阶段自动完成编解码能力协商。 | P0 |
| **FR-VID-04** | 办公场景画质模式预设 | 提供面向办公的清晰预设与高级微调：<br>1. **清晰办公（默认）**：原生或高分 16:10 + HEVC 高码率（USB 40–80 Mbps / LAN 20–50 Mbps）+ 静止帧清晰刷新；<br>2. **极速跟手**：低码率/中分优先保帧率与极限低延迟（适合 90/120Hz 或弱 Wi-Fi）；<br>3. **桌面 4:4:4 模式（Windows 客户端可选）**：当宿主机与 Windows 客户端均支持时可开启 4:4:4 编码。 | P0/P1 |
| **FR-VID-05** | 脏矩形驱动与静止画面清晰化/低功耗 | 利用 DXGI 帧更新通知与 Dirty Rects：<br>1. 桌面无变化时自动停止编码与推流（进入近零 CPU / 零带宽待机）；<br>2. 当画面从动态滚动变为静止（持续 150–250ms 无更新）时，自动补发 1 帧极低 QP 的高清刷新帧（Static Frame Sharpening），消除动态编码留下的文字微糊感。 | P1 |
| **FR-VID-06** | 本地硬件光标分离渲染 | 宿主机采集 DXGI 光标形状（单色/彩色/Alpha 位图与热点坐标，按内容哈希增量缓存）与高频位置坐标，经独立高优通道下发；Android 与 Windows 客户端在视频渲染层之上独立绘制光标，彻底消除光标发粘感。 | P0 |

### 4.3 USB 与局域网双模接入（Transport & Discovery）

| ID | 需求项 | 详细描述 | 优先级 |
| :--- | :--- | :--- | :---: |
| **FR-NET-01** | LAN 自动发现与安全配对 | 宿主机通过 **mDNS (`_paddesk._udp.local.`)** 与 UDP 局域网广播发布服务；Android / Windows 客户端自动发现同网段宿主机，支持一键点击、手动输入 IP 或扫描宿主机二维码连接。首次连接需宿主机弹窗确认或校验 6 位 PIN，确认后写入本地信任设备表，后续免确认直连。 | P0 |
| **FR-NET-02** | 无队头阻塞的 LAN 传输协议 | 抛弃单连接 TCP 传视频：基于 **QUIC (`quinn`)** 实现数据/控制分离——**Unreliable Datagrams**（+ 轻量 FEC 与快速关键帧恢复 PLI）传输视频分片，**Reliable Streams** 传输高优控制/输入/光标/信令，天然附带 TLS 1.3 加密；通过 `Transport` Trait 预留纯 UDP + FEC 替换能力。 | P0 |
| **FR-NET-03** | Android USB 直连（纯 Rust `nusb`） | **P0**：基于纯 Rust **`nusb`** 异步 USB 库直接实现精简 ADB USB Bulk 隧道协议（免用户手动配置或捆绑 `adb.exe`，开启平板 USB 调试插线即可自动发现并直连），同时自动识别 Android RNDIS USB 网络共享走高速局域网通道；<br>**P1**：增加 **AOAP（Android Open Accessory Protocol）** 原生 USB 模式，支持免开 USB 调试即插即用。 | P0/P1 |
| **FR-NET-04** | 双模优选与自动重连 | 已信任平板插上 USB 线时自动检测并提示（或自动）从 Wi-Fi 切换至 USB 高速链路；Wi-Fi 瞬断或 USB 轻触松动支持宽限期内自动重连并无缝请求 IDR 关键帧恢复画面。 | P1 |

### 4.4 键鼠与普通多点触控交互（Input & Control）

| ID | 需求项 | 详细描述 | 优先级 |
| :--- | :--- | :--- | :---: |
| **FR-INP-01** | 独立高优控制通道与零排队注入 | 所有输入事件采用紧凑定长二进制格式（`postcard` / 手写定长编解码），不与视频帧共享缓冲队列；宿主机使用独立高优先级线程接收并立即注入 Windows，严禁经过 UI 主线程排队。 | P0 |
| **FR-INP-02** | 原生 Windows 多点触控 | 将 Android 多指触摸事件映射并归一化至虚拟屏物理坐标系，调用 Windows **`InjectSyntheticPointerInput`（Touch）** 注入原生多点触控，天然支持点击、长按右键、双指缩放、双指平滑滚动、拖动窗口与系统触摸交互。 | P0 |
| **FR-INP-03** | 触控板模式与键鼠完整透传 | 客户端支持在“直接触屏模式”与“相对触控板模式（手势移动光标，方便精准点小按钮）”之间一键切换；支持外接实体键盘/蓝牙键鼠透传完整扫描码至宿主机，并提供移动端可收起的办公快捷悬浮栏（Esc / Ctrl / Alt / Win / 复制粘贴 / 软键盘呼出）。 | P0 |
| **FR-INP-04** | 双向文本剪贴板同步 | 宿主机与客户端文本剪贴板变更时自动同步（可开关），方便跨屏复制代码、链接与文本。 | P1 |
| **FR-INP-05** | 协议预留扩展（非首期实现） | 输入协议与消息枚举预留 `PenInput`（压感/倾斜/悬停）与 `AudioFrame`（Opus 音频）帧类型，确保 Phase 2 扩展无需破坏性重构协议。 | P2 |

### 4.5 双端客户端与宿主机控制台（Clients & UI）

| ID | 需求项 | 详细描述 | 优先级 |
| :--- | :--- | :--- | :---: |
| **FR-UI-01** | Windows 宿主机托盘与极简控制台 | 轻量常驻系统托盘，提供简洁控制台：虚拟屏驱动状态检测、当前连接客户端与接入介质（USB 速率 / LAN IP）、分辨率/刷新率/画质预设切换、信任设备管理、配对二维码、一键断开并回收虚拟屏。 | P0 |
| **FR-UI-02** | Windows 桌面客户端（基准测试 + 旧 PC 副屏） | 纯 Rust 实现（共享 `paddesk-client-core`），采用 D3D11 / Media Foundation 硬解 + `wgpu`/D3D11 渲染与本地光标叠加，支持全屏/无边框窗口化与完整键鼠透传；既是旧笔记本变副屏的实用客户端，也是 Phase 0–1 精准压测延迟与画质的黄金参照端。 | P0 |
| **FR-UI-03** | Android 平板客户端（小米 Pad 6 Pro 专项优化） | Rust 共享核心（经 `UniFFI` 编译为 `.so`）+ Kotlin 原生壳；采用 `SurfaceView` + `MediaCodec` 低延迟硬解（`KEY_LOW_LATENCY=1`、`KEY_PRIORITY=0`）、防息屏常亮、前台保活服务（对抗 MIUI/HyperOS 后台限制）、主动请求高刷显示模式、全屏沉浸隐藏导航栏/手势冲突处理。 | P0 |
| **FR-UI-04** | 实时性能诊断 HUD | Android 与 Windows 客户端均支持快捷键/三指轻点呼出半透明诊断浮层，实时展示：采集耗时、编码耗时、网络/USB RTT、解码耗时、渲染 FPS、实时码率、丢包/FEC 恢复数、编码格式、USB 协商速度（2.0/3.x）。 | P0 |
| **FR-UI-05** | Windows 系统服务化（UAC/锁屏兼容） | 将采集与输入代理升级为高权限 Windows Service + 桌面会话切换监听，解决管理员 UAC 弹窗或锁屏时画面冻结与无法点击问题。 | P1 |

---

## 5. 非功能需求与量化性能基线（NFR）

以下指标均以 **Intel 集显 Windows 宿主机 + 小米 Pad 6 Pro** 作为标准验收环境（基准场景：`1920×1200@60Hz` 与 `2880×1800@60Hz` 办公桌面滚动/输入/视频播放）：

### 5.1 端到端延迟预算拆解（Glass-to-Glass Latency）

| 流水线阶段 | USB 3.2 直连目标 | 5GHz / Wi-Fi 6 LAN 目标 | 核心保障措施 |
| :--- | :---: | :---: | :--- |
| 1. 虚拟屏帧捕获（Capture） | 1 – 2 ms | 1 – 2 ms | DXGI Desktop Duplication 零拷贝纹理直取 |
| 2. Intel QSV 硬件编码（Encode） | 2 – 5 ms | 2 – 5 ms | WMF QSV MFT + D3D11 零拷贝 + 0 B-Frames + LowLatency |
| 3. 传输耗时（Transport） | 1 – 2 ms | 2 – 6 ms | `nusb` 异步 USB Bulk 流水线；LAN QUIC Datagram + FEC |
| 4. 骁龙 8+ Gen 1 硬解（Decode） | 2 – 5 ms | 2 – 5 ms | Android MediaCodec `KEY_LOW_LATENCY` 零积压直出 Surface |
| 5. 渲染上屏（Present） | 4 – 8 ms | 4 – 8 ms | SurfaceView 直接合成，无多余帧排队，60Hz/120Hz 同步 |
| **视频端到端延迟（P50 / P95）** | **≤ 18 ms / ≤ 25 ms** | **≤ 22 ms / ≤ 35 ms** | **目标较 spacedesk 降低 40%–60% 延迟与抖动** |
| **触控/键鼠输入单程延迟** | **≤ 2 ms** | **≤ 4 ms** | 独立高优通道 + 宿主机独立注入线程 + 本地光标零等待 |

### 5.2 效率、画质与稳定性指标

| 维度 | 验收指标 | 量化目标（基于目标基线硬件） |
| :--- | :--- | :--- |
| **CPU 效率** | 宿主机动态办公场景 CPU 占用 | `1920×1200@60Hz` ≤ **5%**；`2880×1800@60Hz` ≤ **8%** |
| **待机效率** | 静态办公画面（静止 > 1s）开销 | 宿主机 CPU ≤ **1%**，推流带宽 ≤ **100 KB/s**，平板端解码器低功耗待机 |
| **内存与稳定性** | 宿主机常驻内存与连续运行 | 常驻内存 ≤ **150 MB**（不含显存）；连续 8 小时办公不断连、无内存泄漏 |
| **帧率抖动** | 滚动文档/网页流畅度 | 60Hz 模式下 P99 帧间隔抖动 ≤ **4 ms**，无周期性掉帧卡顿 |
| **文字清晰度** | IDE / 浏览器小字锐度 | 2880×1800（200% 缩放）下 10pt 中英文代码无块状涂抹、静止 0.3s 内呈现近本地屏锐度 |
| **故障自愈** | 拔线/断网虚拟屏回收 | 宽限期（默认 8s）内重连自动续传；超时 100% 自动关闭虚拟屏并归位窗口 |
| **开源工程质量** | 构建与复现性 | 纯 `cargo build` + 标准 Android Gradle 构建，零闭源私有依赖，提供完整架构与构建文档 |

---

## 6. 核心业务流程与关键状态机

### 6.1 连接建立、双模切换与断连回收状态机

```mermaid
stateDiagram-v2
    [*] --> Idle: Host 启动并检测开源 VDD 就绪
    Idle --> Discovering: 监听 USB 热插拔(nusb) + mDNS/LAN 端口
    Discovering --> Pairing: 收到未信任客户端连接请求
    Pairing --> Negotiating: 用户确认 / PIN 校验通过并写入信任列表
    Pairing --> Discovering: 拒绝或超时
    Discovering --> Negotiating: 收到已信任客户端 USB/LAN 请求

    Negotiating --> Streaming: 协商分辨率/编码(HEVC/H.264) -> 启用虚拟屏 -> 启动采集编码
    Streaming --> Streaming: 正常推流 + 独立控制通道 + 光标分离
    Streaming --> SwitchingLink: 检测到同一设备插入 USB 线（当前为 LAN）
    SwitchingLink --> Streaming: 无缝迁移至 USB 通道并请求 IDR 帧

    Streaming --> Reconnecting: 心跳超时 / USB 拔出 / Wi-Fi 断开
    Reconnecting --> Streaming: 宽限期内(默认8s)重连成功，保留虚拟屏与窗口
    Reconnecting --> ReclaimingDisplay: 宽限期超时未恢复
    ReclaimingDisplay --> Idle: 禁用虚拟屏 -> Windows 自动将窗口移回主屏
```

### 6.2 办公清晰度自适应编码流程（动态流畅 + 静止锐化）
1. **活跃态（窗口拖动 / 页面滚动 / 视频播放）**：DXGI 持续捕获新帧 → 以目标帧率（60/90/120Hz）与动态码率进行低延迟 HEVC/H.264 硬编推送 → 优先保障帧率与极低延迟。
2. **静止触发态（连续 150–250ms 无 Dirty Rect 更新）**：编码器触发一次 **Static Sharp Refresh**（单帧高码率/极低 QP 编码，清空压缩残留），保证刚停下来的代码与文档瞬间锐利。
3. **节能待机态（静止刷新完成且持续无更新）**：采集循环进入事件等待休眠，停止发送视频帧（仅维持极轻量的控制心跳与光标独立坐标更新），宿主机 CPU 与平板耗电降至最低。

---

## 7. Rust 架构草案与模块规划

### 7.1 系统架构总览

```mermaid
flowchart LR
    subgraph Host["Windows 宿主机 (Intel CPU + iGPU)"]
        VDD["开源 IddCx 虚拟屏\n(VirtualDisplayDriver\nNamed Pipe / XML)"]
        DISP["paddesk-display\n(VirtualDisplayBackend Trait\n+ SetDisplayConfig)"]
        CAP["paddesk-capture\n(DXGI Desktop Duplication\n零拷贝 ID3D11Texture2D)"]
        ENC["paddesk-codec\n(D3D11 Video Processor\n+ WMF Intel QSV MFT)"]
        CUR["光标独立采集\n(Shape Hash + 高频坐标)"]
        INP["paddesk-input\n(InjectSyntheticPointerInput\n+ SendInput)"]
        TR_H["paddesk-transport\n(QUIC Datagram/Stream\n+ nusb USB Bulk)"]

        DISP -->|启停/分辨率/回收| VDD
        VDD -->|DWM 渲染输出| CAP
        CAP -->|显存纹理零拷贝| ENC
        ENC -->|NALU 分片 + FEC| TR_H
        CUR -->|高优控制帧| TR_H
        TR_H -->|触控/键鼠事件| INP
    end

    subgraph Link["双模本地高速链路"]
        USB["USB 3.2 直连\n(P0: nusb+ADB / RNDIS\nP1: AOAP 免调试)"]
        LAN["局域网 LAN / Wi-Fi 6\n(QUIC TLS 1.3 + mDNS)"]
    end

    subgraph Client["客户端 (Android 小米 Pad 6 Pro / Windows 桌面端)"]
        CORE["paddesk-client-core\n(发现/配对/解包/FEC/诊断HUD)"]
        DEC["硬件低延迟解码\n(Android MediaCodec / Win D3D11)"]
        REN["渲染 + 本地光标叠加层\n(SurfaceView / wgpu)"]
        UI_INP["多点触控 / 触控板模式 / 键鼠采集"]

        CORE -->|零积压直出| DEC
        DEC --> REN
        CORE -->|光标纹理与坐标| REN
        UI_INP -->|独立高优通道| CORE
    end

    TR_H <==> USB
    TR_H <==> LAN
    USB <==> CORE
    LAN <==> CORE
```

### 7.2 Cargo Workspace 结构规划（`PadDesk`）

```text
PadDesk/
├── Cargo.toml                      # Rust Workspace 根配置
├── LICENSE-MIT / LICENSE-APACHE    # 双开源协议
├── docs/
│   ├── design/
│   │   ├── requirements-research.md        # 本文档：软件需求调研文档
│   │   ├── architecture-and-protocol.md    # 详细系统架构与通信协议设计
│   │   └── ui-guide.md                     # 跨端薄荷青 UI 设计规范
│   ├── plans/                              # 阶段任务编排计划
│   └── reports/                            # 压测与验收报告
├── crates/
│   ├── paddesk-protocol/           # 协议消息、能力协商、视频分片头、触控/键鼠/光标结构
│   ├── paddesk-transport/          # 统一 Transport Trait：QUIC (quinn)、USB (nusb)、mDNS、FEC
│   ├── paddesk-display/            # VirtualDisplayBackend Trait + 开源 VDD Named Pipe 适配 + 断连回收
│   ├── paddesk-capture/            # Windows DXGI 零拷贝抓屏 + 脏矩形 + 光标形状/位置捕获
│   ├── paddesk-codec/              # D3D11 色转 + WMF 硬件编码(Intel QSV 调优) + 自适应码率/静止锐化
│   ├── paddesk-input/              # Windows 原生多点触控(InjectSyntheticPointerInput) + SendInput
│   ├── paddesk-host/               # 宿主机核心引擎、状态机与守护服务
│   ├── paddesk-host-ui/            # 宿主机托盘与极简控制界面（egui / iced 或 Tauri，架构阶段定型）
│   ├── paddesk-client-core/        # 跨端共享客户端核心（网络/USB、重组/FEC、光标状态、输入编码、HUD 统计）
│   ├── paddesk-client-ffi/         # 基于 UniFFI 导出给 Android Kotlin 的安全 FFI 层
│   └── paddesk-client-desktop/     # Windows 桌面客户端（纯 Rust + 硬解渲染 + 延迟压测工具）
└── apps/
    └── android/                    # Android 客户端（Kotlin + SurfaceView + MediaCodec + UniFFI .so）
```

### 7.3 关键 Rust Crate 选型基线
- **Windows 系统与图形**：`windows`（微软官方 `windows-rs`，覆盖 DXGI / D3D11 / Media Foundation / `SetDisplayConfig` / `InjectSyntheticPointerInput`）
- **异步与网络**：`tokio`、`quinn`（QUIC Datagram + Stream + TLS 1.3）、`mdns-sd`、`reed-solomon-simd`（轻量前向纠错）
- **USB 通信**：`nusb`（纯 Rust 跨平台异步 USB，替代 C `libusb`，易于在 Windows 静态编译与部署）
- **序列化与零拷贝缓冲**：`bytes`、`postcard`（控制/握手消息紧凑编码）
- **跨端桥接与渲染**：`uniffi`（自动生成 Kotlin 绑定）、`wgpu`（Windows 客户端渲染与本地光标合成）
- **诊断与日志**：`tracing`、`tracing-subscriber`

---

## 8. 风险评估与缓解方案

| 风险等级 | 风险项 | 针对当前环境的具体影响 | 缓解策略 |
| :---: | :--- | :--- | :--- |
| **高** | **Intel QSV Media Foundation 低延迟参数与 2.8K 性能表现** | 不同世代 Intel 核显驱动对 `ICodecAPI` 低延迟属性、B 帧禁用、HEVC 10-bit 及 NV12 输入支持细节存在差异 | Phase 0 第一周优先在你的 Intel 集显机器上跑独立编码微基准（Micro-benchmark），实测 H.264/HEVC 编码耗时与质量，必要时补充 NV12 Compute Shader 色转或 oneVPL 可选后端。 |
| **高** | **开源 VirtualDisplayDriver 版本演进与 Named Pipe 协议变动** | 第三方开源驱动若升级改动管道命令或 XML 格式，可能影响自动启停与分辨率切换 | 在 `paddesk-display` 中做版本探测与严格 Trait 隔离；文档明确锁定推荐的 VDD 兼容版本，同时结合 Windows 标准 `SetDisplayConfig` API 完成模式切换与禁用，尽量减少对私有管道细节的耦合。 |
| **中** | **小米 Pad 6 Pro（HyperOS/MIUI）系统限制** | 锁屏/切后台杀进程、高刷默认回落 60Hz、USB 调试权限弹窗干扰体验 | 客户端使用 Foreground Service 保活、显式申请 `Surface.setFrameRate` 高刷模式、提供清晰的一步步 USB 首次授权引导与 RNDIS/LAN 自动兜底。 |
| **中** | **Windows UAC 管理员弹窗黑屏与无法触控** | 非系统服务权限进程在进入 Secure Desktop 时 DXGI 捕获失败且 `SendInput` 失效 | Phase 1 先在 UI 明确提示并保障切回桌面后秒级自动重建捕获器；Phase 2 引入 Windows Service 模式彻底解决。 |
| **中** | **USB 线材差异与 Wi-Fi 瞬时丢包** | 用户误用劣质 USB 2.0 线缆或处于拥挤 Wi-Fi 环境导致码率打满、画面花屏 | 客户端 HUD 直接显示协商链路类型与丢包率；传输层加入带宽估计与自适应码率降级（ABR）+ 丢包触发快速 IDR 恢复。 |

---

## 9. 分阶段研发路线图（收敛版）

### Phase 0：硬件基线与核心链路 PoC（2–3 周）
- **核心目标**：在 **Intel 集显 PC + Windows 本地/局域网环回** 上验证核心技术假设，拿到真实延迟与画质数据。
- **关键里程碑**：
  1. 跑通 `paddesk-display` 对接开源 VirtualDisplayDriver（动态启用 `1920×1200` / `2880×1800` 虚拟屏 + 断连自动关闭）。
  2. 跑通 `DXGI 零拷贝 -> D3D11 NV12 -> Intel QSV (WMF)` 硬件编码微基准，验证单帧编码耗时 ≤ 5ms。
  3. 跑通 `QUIC Datagram/Stream` 推流至 `paddesk-client-desktop` 并硬解渲染 + 本地光标分离。
  4. 输出 Phase 0 实测数据报告（CPU、延迟拆解、清晰度截屏对比 spacedesk）。

### Phase 1：MVP 可用版 — 办公双屏 + 普通触控闭环（4–6 周）
- **核心目标**：在 **Intel 集显 PC + 小米 Pad 6 Pro** 上实现每天可用于真实办公的稳定版本。
- **关键里程碑**：
  1. 完成 `paddesk-client-ffi`（UniFFI）与 Android 客户端（Kotlin + `SurfaceView` + `MediaCodec` 低延迟硬解 + 全屏沉浸 + 性能诊断 HUD）。
  2. 完成 **USB 直连（`nusb` 直连 ADB 隧道 + RNDIS 自动识别）** 与 **LAN 自动发现（mDNS + 信任设备配对）**。
  3. 完成 **Windows 原生多点触控**、触控板相对模式、外接键鼠透传与移动悬浮快捷栏。
  4. 完成宿主机极简托盘控制台与 **8 秒宽限期断连自动回收虚拟屏**。

### Phase 2：体验超越版 — 画质锐化、高刷与无缝体验（4–6 周）
- **关键里程碑**：
  1. 上线 **脏矩形静止待机 + 静止帧高质锐化刷新（Static Frame Sharpening）**，显著超越 spacedesk 文字锐度与待机功耗。
  2. 上线 **90/120Hz 高刷办公模式**（适配小米 Pad 6 Pro 高刷屏）与 **USB/LAN 无缝切网**。
  3. 上线 **Android AOAP 免 USB 调试即插即用**、横竖屏自动旋转、双向剪贴板同步与 **Windows Service（支持 UAC/锁屏）**。

### Phase 3：开源社区生态扩展（按需推进）
- 视个人与社区需求逐步扩展：手写笔压感/倾斜/防误触（适配小米灵感触控笔）、低延迟 Opus 音频转发、多副屏并发、以及可选的独立薄 IddCx 驱动。

---

## 10. 端到端验收测试方案（Verification Plan）

后续开发完成每个 Phase 时，按以下客观方法验收（不凭主观感觉）：

1. **端到端延迟测量**：在虚拟屏与物理主屏镜像模式下显示毫秒级高精度计时器，使用手机高速录像（240fps 慢动作）同时拍摄物理主屏与小米 Pad 6 Pro，统计 20 次采样帧差计算 P50 / P95 端到端延迟。
2. **输入跟手度验证**：在平板端快速拖动窗口与滚动长代码文件，分别开启/关闭“本地光标分离”，通过 HUD 记录输入 RTT 并主观复核是否存在光标粘滞与触控断触。
3. **文字清晰度对比**：在 `2880×1800`（200% 缩放）下打开 VS Code（10pt 字体）与高对比红蓝文字测试图，对比 PadDesk 与 spacedesk 的同场景实拍/截帧效果。
4. **效率与稳定性压测**：连续 2 小时办公混合负载（编辑代码、切换窗口、播放 1080p 视频、静止待机），记录宿主机进程 CPU、内存曲线及拔线/断网 10 次后的虚拟屏自动回收成功率（要求 100%）。

---

## 11. 文档审核检查点（Review Checklist）

请你重点审阅以下 6 项内容，确认无误或提出修改意见后，我们将进入《详细系统架构与通信协议设计》或直接启动 Phase 0 开发：

- [ ] **第 1–2 章**：范围锁定（仅 Android + Windows、办公双屏 + 普通触控、开源项目）与目标硬件基线（Intel 集显 + 小米 Pad 6 Pro）分析是否准确？
- [ ] **第 4 章**：P0 / P1 / P2 的功能划分是否符合你对第一版 MVP 的预期？有无需要提前或延后的功能？
- [ ] **第 4.3 / 7 章**：Android USB 首期采用“纯 Rust `nusb` 直连 ADB 隧道 + RNDIS，Phase 2 再做免调试 AOAP”的分期策略是否认可？
- [ ] **第 5 章**：端到端延迟（USB ≤ 18–25ms / LAN ≤ 22–35ms）与 CPU 占用目标（动态 ≤ 5%–8%、静止 ≤ 1%）是否符合你的验收预期？
- [ ] **第 7.2 章**：Cargo Workspace 目录划分与 Crate 选型（`windows-rs` + `quinn` + `nusb` + `uniffi` + `wgpu`）是否认可？
- [ ] **开源协议与 UI 框架偏好**：是否认可双协议 `MIT OR Apache-2.0`？宿主机控制台 UI 你更偏好纯 Rust（`egui` / `iced`）还是 Web 技术栈（`Tauri`）？
