# PadDesk 详细系统架构与通信协议设计文档

> **文档版本**：v1.0  
> **创建日期**：2026-12-31  
> **上游基线**：[requirements-research.md](./requirements-research.md)（v1.1）  
> **目标仓库**：`PadDesk`  
> **硬件基线**：Intel CPU（含核显 iGPU）Windows 10/11 宿主机 + 小米 Pad 6 Pro（骁龙 8+ Gen 1 / 2880×1800 / USB 3.2 Gen 1） + Windows 桌面端  
> **文档用途**：定义 PadDesk 的系统分层架构、线程并发模型、零拷贝 GPU 流水线、开源虚拟屏抽象层、双端客户端架构及字节级二进制通信协议，直接指导 Phase 0 PoC 与 Phase 1 MVP 编码实现。

---

## 第一部分：详细系统架构设计

## 1. 架构设计原则

为在 **Intel 集显宿主机 + 小米 Pad 6 Pro** 上稳定达成 `USB ≤ 18–25ms`、`LAN ≤ 22–35ms`、动态 CPU ≤ 5%–8% 的目标，系统架构强制遵守以下 5 条硬性约束：

1. **全链路 GPU 零拷贝（Zero-Copy GPU Pipeline）**：视频帧自 DXGI 捕获至 WMF Intel QSV 编码输出压缩码流前，严禁调用 `Map/Unmap` 回拷至 CPU 系统内存；客户端同理，压缩码流经硬件解码后绑定 GPU 表面（Android `TextureView` 的 `Surface` / Windows `D3D11/wgpu`）上屏。
2. **数据面与控制面物理隔离**：视频大帧与触控/键鼠/光标控制事件永不共享队列与发送窗口；在 LAN 上通过 QUIC Datagram 与高优 Stream 分离，在 USB 上通过优先级抢占与发送水线隔离。
3. **实时线程与异步 I/O 解耦**：采集编码、输入注入均运行在独立高优先级 OS 线程，绝不混入 Tokio 通用异步工作线程池或 UI 事件循环，杜绝调度抖动。
4. **丢旧保新、零积压缓冲（Zero-Queue Policy）**：实时扩展屏的本质是“展示最新状态”，而非“完整播放历史录像”。传输发送侧、重组侧与解码侧队列深度严格限制在 `1–2` 帧，积压即丢旧保新。
5. **双抽象层解耦（Display & Transport Traits）**：通过 `VirtualDisplayBackend` 解耦开源 IddCx 虚拟屏驱动（可随时替换或扩展），通过 `Transport` 解耦 USB 与 LAN 介质，令 90% 以上的会话状态机、编码控制、协议解析与诊断逻辑跨介质/跨平台复用。

---

## 2. Crate 分层架构与依赖关系

整个 Cargo Workspace 坚持严格的单向无环依赖（DAG）：

```mermaid
flowchart TD
    PROTO["paddesk-protocol\n(纯 Rust / 零 OS 依赖\n协议帧头、消息定义、FEC 分片格式)"]

    TRANS["paddesk-transport\n(QUIC quinn / USB nusb+ADB / RNDIS\nmDNS 发现 / FEC / 优先级调度)"]

    DISP["paddesk-display\n(VirtualDisplayBackend Trait\n开源 VDD Pipe + SetDisplayConfig)"]
    CAP["paddesk-capture\n(DXGI Desktop Duplication\n脏矩形 + 光标形状/坐标)"]
    CODEC["paddesk-codec\n(D3D11 VideoProcessor 色转\nWMF Intel QSV 零拷贝编码 / ABR)"]
    INP["paddesk-input\n(InjectSyntheticPointerInput\n+ SendInput 坐标映射)"]

    HOST["paddesk-host\n(宿主机核心引擎 / 会话状态机\n8秒回收器 / 信任设备库)"]
    HOST_UI["paddesk-host-ui\n(系统托盘 + 极简控制面板)"]

    C_CORE["paddesk-client-core\n(发现 / 配对 / 解包重组 / FEC\n本地光标状态机 / HUD 统计)"]
    C_FFI["paddesk-client-ffi\n(UniFFI 导出 Kotlin 绑定)"]
    C_WIN["paddesk-client-desktop\n(Windows 原生客户端 + 基准压测工具)"]
    APP_AND["apps/android\n(Kotlin + TextureView + MediaCodec)"]

    TRANS --> PROTO
    DISP --> PROTO
    CAP --> PROTO
    CODEC --> PROTO
    INP --> PROTO

    HOST --> PROTO
    HOST --> TRANS
    HOST --> DISP
    HOST --> CAP
    HOST --> CODEC
    HOST --> INP
    HOST_UI --> HOST

    C_CORE --> PROTO
    C_CORE --> TRANS
    C_FFI --> C_CORE
    C_WIN --> C_CORE
    APP_AND --> C_FFI
```

> **选型说明（前端技术栈已锁定）**：
> - **Windows 宿主机控制台（`paddesk-host-ui`）**：采用 **Tauri v2**（Rust 后台常驻系统托盘，关闭主窗口时释放 WebView2 上下文以保持后台常驻内存 < 20 MB，打开窗口时提供现代桌面级设置、二维码配对与诊断界面）。
> - **Windows 客户端（`paddesk-client-desktop`）**：采用纯 Rust **`winit` + `wgpu`（/D3D11）+ `egui` 浮层**，确保硬解纹理零拷贝上屏与极限低延迟。
> - **Android 客户端（`apps/android`）**：采用 **Kotlin + Jetpack Compose（设置/发现/悬浮栏）+ 原生 `TextureView`（硬解输出及异步表面释放）**，经 `UniFFI` 调用 Rust 核心库。

---

## 3. 宿主机端核心架构（Windows + Intel iGPU）

### 3.1 线程与并发拓扑模型

宿主机进程划分为 4 类职责清晰的执行上下文，各线程间通过有界无锁通道（`crossbeam-channel` / `tokio::sync::mpsc`）通信：

| 执行上下文 | 线程类型与优先级 | 核心职责 | 阻塞/背压策略 |
| :--- | :--- | :--- | :--- |
| **1. Capture & Encode Thread** | 专用 OS 线程<br>`THREAD_PRIORITY_ABOVE_NORMAL`<br>COM `COINIT_MULTITHREADED` | 独占 `ID3D11Device` Immediate Context；循环执行 DXGI 抓屏、光标提取、D3D11 色转、WMF Intel QSV 编码、Annex-B NALU 切片与静止锐化触发 | 仅向传输层投递编码后 `EncodedFrame`（容量=2 的有界通道）；若通道满则直接丢弃最旧的非 IDR 帧，**永不阻塞采集循环** |
| **2. Input Injection Thread** | 专用 OS 线程<br>`THREAD_PRIORITY_HIGHEST` | 消费控制通道解析出的 `TouchFrame` / `MouseEvent` / `KeyEvent`，立即调用 Windows `InjectSyntheticPointerInput` / `SendInput` | 绝不等待视频锁或 UI 锁；保证输入注入耗时 < 0.3 ms |
| **3. Tokio I/O Runtime** | 多线程异步运行时（2–4 线程） | 承载 `quinn` QUIC 收发、FEC 编码与 Pacing、`nusb` 异步 USB Bulk 读写、mDNS 广播、会话握手、8 秒断连回收定时器与 ABR 码率控制 | 全异步非阻塞；高优控制/光标消息直接插队发送 |
| **4. Host UI / Tray Thread** | Windows 主消息循环线程 | 渲染托盘图标、连接状态与设置窗体，定期（500ms）拉取只读 `HostSnapshot` | 仅发控制指令给会话管理器，不参与任何音视频/输入热路径 |

---

### 3.2 虚拟显示抽象层设计（`paddesk-display`）

#### 核心 Trait 接口契约
```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayModeSpec {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,     // 60 / 90 / 120
    pub orientation: Orientation, // Landscape / Portrait / Flipped
    pub scale_percent: u32,  // 建议缩放：125 / 150 / 175 / 200
}

#[derive(Debug, Clone)]
pub struct VirtualDisplayHandle {
    pub backend_id: String,
    pub adapter_luid: (i32, u32),   // 用于 DXGI 精确绑定同一张 GPU
    pub target_id: u32,             // DisplayConfig Target ID
    pub gdi_device_name: String,    // 如 "\\\\.\\DISPLAY2"
    pub virtual_bounds: RectI32,    // 在 Windows 虚拟桌面中的绝对坐标（可能含负值！）
}

pub trait VirtualDisplayBackend: Send + Sync {
    /// 检测当前系统是否具备该驱动环境及版本信息
    fn probe(&self) -> Result<BackendProbeInfo, DisplayError>;

    /// 创建或启用虚拟屏并应用目标分辨率/刷新率与扩展位置
    fn attach_and_configure(
        &mut self,
        mode: &DisplayModeSpec,
        placement: RelativePlacement, // RightOfPrimary / LeftOfPrimary / Mirror
    ) -> Result<VirtualDisplayHandle, DisplayError>;

    /// 运行中热切换分辨率、刷新率或旋转方向
    fn reconfigure(
        &mut self,
        handle: &VirtualDisplayHandle,
        mode: &DisplayModeSpec,
    ) -> Result<VirtualDisplayHandle, DisplayError>;

    /// 安全禁用/卸载虚拟屏，触发 Windows 自动将副屏窗口移回主屏
    fn detach_and_reclaim(&mut self, handle: &VirtualDisplayHandle) -> Result<(), DisplayError>;

    /// 启动崩溃恢复：检查并清理上次异常退出遗留的虚拟屏
    fn cleanup_orphans(&mut self) -> Result<usize, DisplayError>;
}
```

#### 首期主力实现：`VddBackend`（对接开源 VirtualDisplayDriver 26.12.3 静默集成包）
本项目已在 `drivers/vdd/` 静默集成 MIT 开源的 **MttVDD x64 (`26.12.3.103`)**（仅 ~400 KB，SignPath Foundation 有效签名，无需开启 Windows TestSigning），通过原生 Win32 `SetupAPI` + `UpdateDriverForPlugAndPlayDevicesW` 实现零第三方 GUI 依赖的静默安装（`drivers/vdd/install-vdd.ps1` / `uninstall-vdd.ps1`，后续 Tauri NSIS/MSI 安装包可直接内置调用）。

1. **环境探测 (`probe`)**：
   - 检查 Named Pipe `\\.\pipe\MTTVirtualDisplayPipe`（权限 `D:(A;;GA;;;WD)`，**运行时普通非管理员进程即可直接读写**）是否可连接并响应 `PING`，以及配置文件 `C:\VirtualDisplayDriver\vdd_settings.xml`。
   - 预置 XML 已内置小米 Pad 6 Pro 16:10 模式表（`2880×1800`、`2160×1350`、`1920×1200` @ `60/90/120/144Hz`）与硬件光标分离标志（`HardwareCursor=true`、`AlphaCursorSupport=true`）；运行期亦支持通过管道命令 `GETSETTINGS` / `SETDISPLAYCOUNT <n>` / `SETGPU <name>` / `RELOAD_DRIVER` 动态控制。
2. **激活与拓扑编排 (`attach_and_configure`)**：
   - 通过 Named Pipe 通知驱动启用 1 块虚拟屏（若尚未启用），等待 Windows 发出 `WM_DISPLAYCHANGE` 或轮询 `QueryDisplayConfig(QDC_ALL_PATHS)` 直到目标虚拟显示器路径出现（超时 3 秒）。
   - 通过 Win32 **`SetDisplayConfig`**（`SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE`）完成三件事：
     - 将虚拟屏设为 **扩展模式**（相对于主屏的右/左/上/下，自动计算非重叠 `POINTL` 坐标）；
     - 精确下发目标宽、高、刷新率与旋转方向；
     - 回读生效后的 `DISPLAYCONFIG_SOURCE_MODE` 与 `adapter_luid`、`gdi_device_name`，返回 `VirtualDisplayHandle`。
3. **防窗口丢失与崩溃自愈 (`detach_and_reclaim` & `cleanup_orphans`)**：
   - 启用虚拟屏前在 `%LOCALAPPDATA%\PadDesk\active_session.lock` 写入当前 PID 与目标虚拟屏标识；
   - 正常断开或 8 秒宽限期超时后，先通过 `SetDisplayConfig` 禁用该显示路径（或经 Named Pipe 通知驱动 `DETACH` / `SETDISPLAYCOUNT 0`），确保 Windows 立刻把所有副屏窗口归位到主屏，再删除锁文件；
   - 若宿主机进程因崩溃/断电异常退出，下次启动检测到残留锁文件且对应 PID 已不存在时，自动执行 `cleanup_orphans()` 回收残留虚拟屏。

> **开发兜底后端 `PhysicalMirrorBackend`**：Phase 0 早期在未安装 VDD 的环境下，直接返回一个指定物理显示器的 `VirtualDisplayHandle`（`detach_and_reclaim` 为空操作），保障串流核心单元测试与性能基准可独立运行。

---

### 3.3 零拷贝采集与光标分离流水线（`paddesk-capture`）

```mermaid
flowchart TD
    START["AcquireNextFrame(timeout = 16ms)"] --> RES{返回状态}

    RES -->|DXGI_ERROR_ACCESS_LOST| REBUILD["释放并重建 IDXGIOutputDuplication\n触发新 IDR 关键帧"]
    RES -->|DXGI_ERROR_WAIT_TIMEOUT| IDLE["静止计时 += 16ms"]

    IDLE --> CHECK_SHARP{静止 >= 180ms\n且未发送过静止锐化帧?}
    CHECK_SHARP -->|是| SHARP["复用上一帧 GPU 纹理\n触发一次 Static Sharp Refresh (低QP)\n标记已锐化"]
    CHECK_SHARP -->|否| SLEEP["跳过编码 (零 CPU/零带宽待机)"]

    RES -->|S_OK| PTR{"LastMouseUpdateTime > 0 ?"}
    PTR -->|是| EXTRACT_PTR["提取 PointerPosition + PointerShape\n计算 Shape Hash (blake3/xxhash)\n经高优控制通道直发 Client"]
    PTR -->|否| FRAME_CHK
    EXTRACT_PTR --> FRAME_CHK{"AccumulatedFrames > 0 ?"}

    FRAME_CHK -->|否 (仅鼠标移动)| RELEASE_ONLY["ReleaseFrame()\n不触发视频编码!"]
    FRAME_CHK -->|是 (画面有更新)| COPY_GPU["获取 Dirty Rects\nGPU CopyResource -> Staging Slot\n重置静止计时器\n送入 ColorConvert + QSV 编码"]
    COPY_GPU --> RELEASE["ReleaseFrame()"]
```

**关键实现细节**：
- **隐藏视频流中的系统光标**：由于已采用客户端本地光标分离渲染，DXGI Desktop Duplication 本身在硬件光标启用时捕获的帧纹理**天然不包含鼠标光标**（光标在单独的 `PointerShapeBuffer` 中）；若个别软件光标已被 DWM 合成进桌面帧（`FrameInfo.PointerPosition.Visible == FALSE`），则通知客户端隐藏本地叠加光标，避免出现“双鼠标重影”。
- **光标形状增量缓存**：计算光标 RGBA 位图的 64-bit 哈希值，客户端按 `shape_id` 缓存最近 32 个光标样式（箭头、文本 I-Beam、手型、缩放双向箭头等）。常规移动仅发送 12 字节 `CursorMove`，完全不重传位图。

---

### 3.4 多平台编解码分层、零拷贝色转与自动降档（`paddesk-codec`）

#### 1. 硬件分层与多厂商全平台覆盖
通过 DXGI `DXGI_ADAPTER_DESC1` 与 `D3D11_FEATURE_DATA_ARCHITECTURE_INFO`（UMA 架构及独立显存判定），宿主机自动将本机编解码能力划分为三层，覆盖 Intel（QSV 核显 / Arc 独显）、AMD（APU 核显 / Radeon RX 独显）、NVIDIA（GeForce / RTX NVENC）及无硬编环境：

| 档位 (`CodecTier`) | 识别判定 | 典型硬件 | 热路径特性 |
| :--- | :--- | :--- | :--- |
| **`DiscreteGpu`（GPU 独显硬件）** | 非软件适配器且非 UMA（独立显存 > 512 MiB 或 NVIDIA 独显） | NVIDIA RTX/GTX、AMD RX、Intel Arc 独显 | 同卡零拷贝优先；跨卡时走隔离中转 |
| **`IntegratedGpu`（CPU 核显硬件）** | 非软件适配器且 UMA / 集成显卡 | Intel CPU QSV 核显、AMD CPU APU/VCN 核显 | 同卡零拷贝优先；低功耗不抢独显 |
| **`CpuSoftware`（CPU 软件兜底）** | Windows 原生软件 WMF MFT（`MFT_ENUM_FLAG_SYNCMFT`，零外部 GPL 依赖） | 任意 x64 CPU（Windows 10/11 必带微软 H.264 软编；装有系统扩展时兼顾 HEVC） | 显式隔离的 Staging NV12 读回管线，绝不污染硬件零拷贝热路径 |

#### 2. 全局编解码策略（`CodecPolicy`）与 1B 同卡零拷贝优先排序
编码选择由宿主机全局策略统一驱动，主页不再暴露单设备编码选择：
- **`acceleration_priority`（加速优先级）**：
  - `GpuFirst`（默认，GPU 独显优先）：同卡硬件零拷贝优先 → 其余硬件按 `DiscreteGpu → IntegratedGpu` → `CpuSoftware`；
  - `CpuHardwareFirst`（CPU 核显优先）：同卡硬件零拷贝优先 → 其余硬件按 `IntegratedGpu → DiscreteGpu` → `CpuSoftware`；
  - `SoftwareOnly`（仅 CPU 软件）：直接使用 `CpuSoftware`。
  - 注：在无采集适配器约束的场景（如 Windows 桌面客户端解码与合成源测试），直接按 `DiscreteGpu ↔ IntegratedGpu → CpuSoftware` 排序。
- **`codec_preference`（编码格式偏好）**：`AutoHevcFirst`（默认：优先 HEVC，自动降档 H.264）或 `H264First`（优先 H.264）。
- **`auto_fallback`（自动降档开关）**：默认开启；开启时沿候选链逐级初始化直至成功，关闭时仅尝试最高首选档位并明确报错。

#### 3. 零拷贝 GPU 数据流与隔离软件/跨卡回退
1. **显存色彩空间转换（BGRA → NV12）**：
   - 使用与 DXGI 捕获同一 `ID3D11Device` 创建的 `ID3D11VideoDevice` + `ID3D11VideoProcessor`。
   - 输入视图：`DXGI_FORMAT_B8G8R8A8_UNORM`（sRGB / Full Range `0–255`）。
   - 输出视图：`DXGI_FORMAT_NV12`（从 3 槽位显存纹理环形池分配），显式配置 `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` 为 **BT.709**（与 HEVC/H.264 VUI 参数严格一致，杜绝办公白底灰暗或色彩偏色）。
   - 相比 CPU 软件色转，GPU 显存内 `VideoProcessorBlt` 耗时仅约 **0.3–0.6 ms**。

2. **多厂商 WMF MFT 渐进式协商（Capability-Driven Progressive Negotiation）**：
   - **硬件路径**：通过 `MFCreateDXGIDeviceManager` + `ResetDevice(&d3d11_device, reset_token)` 绑定 D3D11 设备并发送 `MFT_MESSAGE_SET_D3D_MANAGER`；通过 `MFTEnum2` 按目标 `adapter_luid` 枚举对应硬件 MFT；使用 `MFCreateDXGISurfaceBuffer` 直接零拷贝提交 NV12 `ID3D11Texture2D`。
   - **跨卡硬件兜底（隔离路径）**：仅当同卡无可用硬编且目标编码器位于另一张硬件适配器时，将采集端 NV12 经隔离中转路径（Staging NV12 上传至目标编码 GPU 显存纹理）交给目标硬件 MFT，保持同卡零拷贝热路径零改动。
   - **CPU 软件兜底（隔离路径）**：仅在所有硬件候选不可用或用户选择 `SoftwareOnly` 时触发；使用 `D3D11_USAGE_STAGING` 双槽位读回 NV12 像素至系统内存 `IMFMediaBuffer` 交给微软原生软件 WMF MFT（`CMSH264EncoderMFT` 等），并在实时状态中显式标注已降档至 CPU 软件编码。
   - **渐进式 `ICodecAPI` 与媒体类型协商**：
     - 兼容 Intel QSV、NVIDIA NVENC、AMD AMF 在属性支持与调用顺序上的差异：按需在 `SetOutputType` 前/后设置 `ICodecAPI`；
     - 仅对明确表示属性或参数不受支持的 HRESULT（如 `E_INVALIDARG`、`E_NOTIMPL`、`MF_E_UNSUPPORTED_REPRESENTATION`、`MF_E_ATTRIBUTENOTFOUND`）降级为 `tuning_warnings`，设备移除等致命错误立即传播；
     - 码控按 `LowDelayVBR → CBR → 驱动默认` 依次尝试；媒体类型若遇 `MF_E_INVALIDMEDIATYPE` / `E_INVALIDARG`，按「完整 BT.709 + Profile → 省略 `CHROMA_SITING` → 省略 `MPEG2_PROFILE` → 基于 `GetOutputAvailableType` 模板」逐级放宽；
     - 任一候选初始化失败即无缝切入候选链下一项。

3. **低延迟 `ICodecAPI` 参数基线（按驱动支持逐项生效）**：

| ICodecAPI 属性 | 推荐值 | 工程目的 |
| :--- | :--- | :--- |
| `CODECAPI_AVEncCommonLowLatency` | `TRUE` | 开启低延迟管线，消除编码器内部多帧预读（Lookahead） |
| `CODECAPI_AVEncMPVDefaultBPictureCount` | `0` | 禁用 B 帧，保证 1 进 1 出，消除重排序延迟 |
| `CODECAPI_AVEncCommonRateControlMode` | `eAVEncCommonRateControlMode_LowDelayVBR`（依次回退 `CBR` / 默认） | 抑制关键帧码率尖峰，匹配实时传输带宽 |
| `CODECAPI_AVEncCommonMeanBitRate` | 动态受 ABR 控制（USB: 30–80 Mbps / LAN: 15–45 Mbps） | 兼顾 2.8K 锐度与实时流畅度 |
| `CODECAPI_AVEncCommonMaxBitRate` | `1.5 × MeanBitRate` | 防止复杂切屏画面瞬间爆带宽导致 LAN 丢包 |
| `CODECAPI_AVEncCommonQualityVsSpeed` | `30–50`（偏速度档） | 压低单帧编码耗时 |
| `CODECAPI_AVEncMPVGOPSize` | `300`（长 GOP，按需 PLI 触发 IDR） | 办公画面大部分静态，减少周期性大体积 I 帧抖动 |
| `CODECAPI_AVEncVideoForceKeyFrame` | 按需置 `1`（新连接 / 丢包 PLI / 切网） | 实现毫秒级花屏自愈 |

4. **办公静止帧清晰化（Static Sharp Refresh）**：
   - 当检测到画面静止 `180ms` 后，向编码器发送 1 帧复用纹理，并短时提升编码质量（调整 `MeanBitRate` 权重并标记 `FLAG_STATIC_SHARP`），随后恢复常规参数。
   - **Annex-B 参数集注入**：解析输出 NALU，缓存最新 `VPS/SPS/PPS`；每当输出 IDR 帧时若 MFT 未自带完整头，由 `paddesk-codec` 自动前置拼接，保证任意时刻客户端切入或恢复即可秒解。

---

### 3.5 原生多点触控与坐标映射（`paddesk-input`）

1. **多屏虚拟桌面坐标精确映射（避坑关键）**：
   - Windows 多显示器环境下，若虚拟屏位于主屏**左侧或上方**，其虚拟桌面坐标为**负数**。
   - 协议层统一使用无符号归一化坐标 `x_norm, y_norm ∈ [0, 65535]` 表示客户端屏幕相对位置。
   - 宿主机收到后，按当前 `VirtualDisplayHandle.virtual_bounds` 换算为精确物理像素坐标：
     ```text
     px = bounds.left + round(x_norm / 65535.0 * (bounds.width - 1))
     py = bounds.top  + round(y_norm / 65535.0 * (bounds.height - 1))
     ```
   - 若为鼠标绝对坐标注入（`SendInput` + `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`），再将 `(px, py)` 映射到整个系统虚拟桌面 `[SM_XVIRTUALSCREEN .. SM_XVIRTUALSCREEN + SM_CXVIRTUALSCREEN]` 的 `[0, 65535]` 空间。

2. **Windows 原生多点触控状态机**：
   - 初始化：`CreateSyntheticPointerDevice(PT_TOUCH, 10, POINTER_FEEDBACK_DEFAULT)`。
   - 维护 10 槽位活跃触点表 `active_contacts: [Option<ContactState>; 10]`：
     - Windows `InjectSyntheticPointerInput` 要求**每次调用都必须传入当前所有未抬起触点的数组**（遗漏任何一个仍按住的触点会导致系统将其强制判定为异常抬起）。
     - 收到客户端 `TouchFrame` 后更新对应 `pointer_id` 状态（`POINTER_FLAG_DOWN | INRANGE | INCONTACT`、`UPDATE | INRANGE | INCONTACT`、`UP`、`CANCELED`），打包全部活跃及本帧刚抬起触点一次性注入，随后从槽位表清理 `UP/CANCELED` 触点。
   - **断连安全兜底**：当传输层触发 `Reconnecting` 或 `Disconnected` 时，立即向系统补发所有残余活跃触点的 `CANCELED` 事件以及残留按键的 `KEYUP` 事件，彻底防止“幽灵长按/卡键”。

---

## 4. 双端客户端架构（Android 小米 Pad 6 Pro & Windows 桌面端）

### 4.1 跨端共享核心（`paddesk-client-core` & `paddesk-client-ffi`）

将所有复杂协议与实时逻辑下沉至 Rust，客户端平台层保持极薄：
- **Rust 负责**：mDNS 发现、TOFU 证书校验、QUIC / USB 通道管理、视频分片重组 + `reed-solomon-simd` FEC 恢复、丢旧保新队列、PLI 节流触发、本地光标形状缓存与位置解包、输入事件紧凑编码、Ping/Pong 与全链路延迟 HUD 聚合。
- **平台层（Kotlin / Windows Native）仅负责**：硬件解码器喂流与上屏渲染、本地光标 Overlay 绘制、触控/键鼠系统事件采集、系统权限与保活壳。

**UniFFI 高频视频零 GC 传递设计**：
- 为避免每秒 60–120 帧的视频字节流跨 JNI 频繁触发大量临时对象分配，采用 **`pull_next_video_frame` 轮询/唤醒模式**（或预分配 DirectByteBuffer 共享写回），视频解码线程在 Kotlin 侧阻塞等待 Rust 侧有完整帧就绪后，直接写入 `MediaCodec` 的 `ByteBuffer`，GC 压力近乎为零。

### 4.2 Android 客户端架构（小米 Pad 6 Pro 专项设计）

```mermaid
flowchart LR
    subgraph RustCore["Rust Native (.so via UniFFI)"]
        USB_IO["LocalServerSocket\n(localabstract:paddesk_usb)"]
        LAN_IO["QUIC Client (quinn)"]
        REASM["帧重组 + FEC 恢复\n(最大深度 2 帧, 丢旧保新)"]
        CUR_ST["光标状态机 + 诊断 HUD"]
        INP_TX["高优输入发送器"]
    end

    subgraph KotlinShell["Android Kotlin 薄壳 (小米 Pad 6 Pro)"]
        MC["MediaCodec 异步硬解\n(video/hevc | video/avc\nKEY_LOW_LATENCY=1)"]
        SV["TextureView\n(GPU Composition\nSurface.setFrameRate 60/120)"]
        CUR_OV["本地光标 Overlay Layer\n(硬件位图平移, 零帧等待)"]
        TOUCH_IN["MotionEvent 采集\n(多点触控 / 触控板模式 / 悬浮工具栏)"]
        FG["ForegroundService 保活\n(对抗 HyperOS 后台限制)"]
    end

    USB_IO --> REASM
    LAN_IO --> REASM
    REASM -->|完整 Annex-B Access Unit| MC
    MC -->|Zero-Copy Surface Output| SV
    CUR_ST --> CUR_OV
    TOUCH_IN --> INP_TX
    INP_TX --> USB_IO
    INP_TX --> LAN_IO
```

**小米 Pad 6 Pro（骁龙 8+ Gen 1 + HyperOS）关键调优项**：
1. **`MediaCodec` 极速低延迟配置**：
   - `format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)`（Android 11+ 标准低延迟标志）
   - `format.setInteger(MediaFormat.KEY_PRIORITY, 0)`（最高实时调度优先级）
   - `format.setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE)`（禁止解码器降频省电）
   - **高通平台扩展项（安全可选设置）**：`vendor.qti-ext-dec-low-latency.enable = 1`（在骁龙 8+ Gen 1 上可进一步压低解码管线缓冲深度）。
2. **强制高刷与防手势误触**：
   - 通过 `Surface.setFrameRate(targetFps, FRAME_RATE_COMPATIBILITY_FIXED_SOURCE)` 主动告知 HyperOS SurfaceFlinger 保持 60/90/120Hz，避免系统省电策略锁帧。
   - 使用 `WindowInsetsControllerCompat` 开启全屏沉浸模式，边缘返回手势采用“二次滑动”或自定义安全边距，避免拖动 Windows 侧边窗口时误触发安卓返回键。
3. **USB 接入零配置实现**：
   - Android App 启动后自动在后台打开 Unix 抽象域套接字 `LocalServerSocket("paddesk_usb")`；宿主机一旦通过 `nusb` 检测到 USB 设备接入，直接走内置精简 ADB 协议发起 `OPEN("localabstract:paddesk_usb")` 即可建立点对点双向高速隧道，**平板端无需额外配置 IP 或端口**。

### 4.3 Windows 桌面客户端架构（`paddesk-client-desktop`）
- 共享 `paddesk-client-core`，采用与宿主机一致的三层自动降档解码策略（支持 CLI 配置加速优先级，默认 `GPU 独显硬解 → CPU 核显硬解 → CPU 软件解码`）：
  - **硬件路径**：优先 **Windows Media Foundation Hardware/DXVA Decoder MFT（D3D11 零拷贝输出 NV12）**，直接交由原生 D3D11 SwapChain 着色器完成 `NV12 → RGB (BT.709)` 渲染与本地光标叠加；
  - **CPU 软件兜底路径**：当所有硬件解码器均不可用或初始化失败时，自动降级至 Windows 原生软件 WMF 解码器（系统内存 NV12 帧上传至渲染端 D3D11 NV12 纹理上屏），保证无硬解机器亦可正常观看。
- 内置 `--benchmark` 压测模式：可输出 CSV 帧级延迟日志（`frame_id, capture_ts, recv_ts, decode_ms, present_ms, bytes`），用于客观对比延迟分布。

---

## 第二部分：详细通信协议规范（PadDesk Protocol v1）

## 5. 双模传输层架构、宿主机主导连接与通道映射

### 5.1 宿主机主导模型（Single Source of Truth）
为消除“双端各配一套画质导致协商互拒”的体验问题，PadDesk 确立**宿主机主导、客户端上报硬件能力上限**的控制模型（同时向后兼容 `PadDesk-Viewer.exe` 命令行直连压测）：

1. **客户端能力宣告与被动待命（Android 副屏模式）**：
   - 平板打开 App 即进入「副屏待命」：同时监听 USB 抽象套接字 `localabstract:paddesk_usb` 与局域网 QUIC 端口（默认 UDP `47892`），并通过 **mDNS (`_paddesk-client._udp.local.`)** 与 **UDP 广播（`47893`）** 对外宣告：`device_id`、`device_name`、可达局域网 IPv4、监听端口，以及本机真实硬件上限（`max_w`、`max_h`、`max_hz`、MediaCodec 硬解支持的 `codecs`）。
   - **首次授权、后续免打扰**：当一台未授权的宿主机经 LAN 主动连向平板时，平板弹出一次性确认窗（显示宿主机名与 6 位核对码）；用户点击「允许并信任」后持久化宿主机指纹，后续连接零弹窗秒进。USB 物理直连默认可信。
   - **隔离网段扫码兜底**：宿主机同步保留 `_paddesk._udp.local.`（`47890` / 广播 `47891`）与二维码 `paddesk://<ipv4>:47890?id=<host_id>&name=<name>`；平板扫码或手输 IP 主动向宿主机报到并上报硬件能力后，画质参数与下发权仍归宿主机。
2. **宿主机统一控制画质与无硬上限原则**：
   - 用户在宿主机选中目标设备后，界面按 **`客户端硬件上限 ∩ 宿主机硬件编码能力`** 动态呈现可选分辨率、刷新率、编码格式与目标码率，**不对局域网设置人为硬上限**（将流畅与画质的权衡完全交给用户）。
   - **在线热应用新设置（Live Reconfigure）**：投屏过程中用户在宿主机点击「应用新设置」时，宿主机在同一连接上重新配置虚拟屏与零拷贝编码器，向客户端推送新的 `DisplayConfigAck` 并发送 IDR 关键帧；客户端据此动态重置硬件解码器与 `Surface.setFrameRate`，实现不断连无缝切换。
3. **安全认证（TOFU + Ed25519 自签 TLS 1.3）**：
   - 宿主机与客户端首次启动各生成持久化 Ed25519 密钥对与自签证书，校验对端证书 SHA-256 指纹并持久化信任表（`trusted_devices.toml` / 客户端信任库）。

### 5.2 LAN 通道复用模型（QUIC `quinn`）

| QUIC 通道 | 方向 | 可靠性 | 承载内容 | 调度策略 |
| :--- | :--- | :--- | :--- | :--- |
| **Control Stream (Bi-di #0)** | 双向 | 可靠有序 | 握手、配对、显示配置、Ping/Pong、Telemetry、剪贴板(P1) | 常规可靠 |
| **Cursor Stream (Uni #1)** | Host → Client | 可靠有序 | `CursorShapeUpdate`（增量位图） | 高优先级 |
| **Input Stream (Uni #2)** | Client → Host | 可靠有序 | `TouchFrame`、`MouseEvent`、`KeyEvent`、`ForceIdrReq (PLI)` | **最高优先级**（立即 Flush） |
| **Datagram Channel** | Host → Client | **不可靠无序** | 视频分片 + FEC 校验片；高频 `CursorMove`（可携带最新光标坐标防阻塞） | 严禁重传阻塞；MTU 负载上限 `1200 Bytes` |

> **关键设计**：将高频 `CursorMove` 通过 **Datagram（不可靠但零等待，含单调 `seq` 丢弃乱序旧包）** 下发，并将 `CursorShapeUpdate` 走可靠 Stream，可在 Wi-Fi 偶发丢包时依然保持鼠标光标丝滑不卡顿！

### 5.3 USB 通道复用模型（纯 Rust `nusb` 直连 ADB Bulk 隧道）

USB 3.2 Gen 1 / USB 2.0 Bulk 管道本身具备硬件级 CRC 校验与底层自动重传（无应用层丢包），因此 **USB 通道禁用 FEC 与多余重加密**，以换取极限带宽与最低 CPU 消耗：

1. **物理连接建立（纯 Rust `nusb`，免外部 `adb.exe`）**：
   - `paddesk-transport` 使用 `nusb::list_devices()` 监听 USB 热插拔，筛选满足 Android ADB 接口特征（`class = 0xFF, subclass = 0x42, protocol = 0x01`）的设备（如小米 Pad 6 Pro）。
   - 直接打开 Bulk IN / Bulk OUT 端点，执行精简 ADB 24 字节头握手：
     - Host → Device: `CNXN` (`version=0x01000000`, `maxdata=262144` / 1MB, `"host::features=stat_v2"`)
     - Device → Host: `CNXN`（首次需在平板上点击“允许 USB 调试”，勾选“一律允许”后后续零弹窗）
     - Host → Device: `OPEN(local_id=1, "localabstract:paddesk_usb\0")`
     - Device → Host: `OKAY(remote_id, local_id=1)` → 隧道建立成功，之后所有字节流通过 `WRTE` / `OKAY` 异步流水线传输。
2. **USB 应用层优先级帧复用（Mux Framing）**：
   - 在单条 USB 隧道上采用极简 **8 字节复用帧头**（Little-Endian）：
     ```text
     +------------+------------+------------+------------------------+
     | magic (2B) | chan  (1B) | flags (1B) | payload_len (u32, 4B)  |
     +------------+------------+------------+------------------------+
     | 0x50 0x44  | 0..3       | bit flags  | 后续负载长度            |
     +------------+------------+------------+------------------------+
     ```
     - `chan = 0`: Control、`chan = 1`: Cursor（最高优）、`chan = 2`: Input（最高优）、`chan = 3`: Video（完整 Annex-B 帧，无需拆分成 1200B 小包，大幅降低 USB 中断与系统调用次数！）。
   - **防 USB 堵塞水线**：宿主机 USB 发送调度器采用**严格优先级轮询**：每次写完一个 USB 包前优先检查 `Cursor` 与 `Control` 队列；若待发 `Video` 队列已有新帧进入且前一个非 IDR 帧尚未发出，直接丢弃旧视频帧，保证 USB 线上永远只传最新画面。

---

## 6. 应用层二进制线协议定义（Wire Format）

所有多字节整数统一采用 **小端序（Little-Endian）**，字符串统一 **UTF-8**。

### 6.1 控制面通用帧头（Control / Cursor / Input）

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|  msg_type(u8) |   flags(u8)   |         reserved(u16)         |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                       payload_len (u32)                       |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                  payload (0 .. payload_len B)                 |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

### 6.2 消息类型与数据结构清单

| MsgType | 名称 | 通道 | 序列化方式 | 核心字段定义 |
| :---: | :--- | :--- | :--- | :--- |
| `0x01` | `ClientHello` | Control | `postcard` | `proto_ver: u16`, `device_id: [u8; 16]`, `device_name: String`, `platform: Platform (Android/Windows)`, `screen_w: u16`, `screen_h: u16`, `max_refresh_hz: u16`, `dpi: u16`, `decoders: Vec<CodecCap>` (`HEVC_8BIT`, `HEVC_10BIT`, `H264`), `link_hint: LinkType (Usb3/Usb2/Lan)` |
| `0x02` | `ServerHello` | Control | `postcard` | `proto_ver: u16`, `host_id: [u8; 16]`, `host_name: String`, `auth_state: AuthState (Trusted / PairRequired)`, `encoders: Vec<CodecCap>`, `vdd_available: bool` |
| `0x03` | `PairChallenge` | Control | `postcard` | `nonce: [u8; 16]`, `method: PinCode / HostApprove` |
| `0x04` | `PairConfirm` | Control | `postcard` | `accepted: bool`, `pin_hmac: [u8; 32]` |
| `0x10` | `DisplayConfigReq` | Control | `postcard` | `width: u16`, `height: u16`, `refresh_hz: u16`, `orientation: u8`, `codec: CodecId`, `quality_preset: QualityPreset (SharpOffice / UltraLowLatency / Balanced)`, `target_bitrate_kbps: u32` |
| `0x11` | `DisplayConfigAck` | Control | `postcard` | `ok: bool`, `applied_w: u16`, `applied_h: u16`, `applied_hz: u16`, `applied_codec: CodecId`, `color_range: ColorRange (Full/Limited)`, `error_msg: Option<String>` |
| `0x12` | `ForceIdrReq (PLI)` | Input | 定长 4B | `last_good_frame_id: u32`（客户端因丢包/重置请求宿主机立即下发关键帧） |
| `0x13` | `SessionControl` | Control | `postcard` | `action: Pause / Resume / Disconnect(ReclaimNow | GracePeriod) / SwitchToUsb` |
| `0x20` | `Ping` | Control | 定长 12B | `seq: u32`, `client_tx_us: u64` |
| `0x21` | `Pong` | Control | 定长 28B | `seq: u32`, `client_tx_us: u64`, `host_rx_us: u64`, `host_tx_us: u64` |
| `0x22` | `TelemetryReport` | Control | 定长 28B | 每 200ms 上报：`rx_fps_x10: u16`, `loss_permille: u16`, `fec_recovered: u16`, `decode_avg_us: u32`, `render_avg_us: u32`, `jitter_us: u32`, `rtt_us: u32`, `queue_depth: u8`, `flags: u8`, `rx_kbps: u32` |
| `0x30` | `CursorShapeUpdate` | Cursor | 手写二进制 | `shape_id: u64`, `width: u16`, `height: u16`, `hotspot_x: u16`, `hotspot_y: u16`, `pixel_fmt: u8 (RGBA32_LZ4)`, `data_len: u32`, `pixel_bytes` |
| `0x31` | `CursorMove` | Datagram / Cursor | **定长 12B** | `seq: u16`, `shape_id_low32: u32`, `x_norm: u16`, `y_norm: u16`, `visible: u8`, `flags: u8` |
| `0x40` | `TouchFrame` | Input | **紧凑定长** | `seq: u16`, `client_ts_us: u32`, `count: u8`, `reserved: u8`, 紧跟 `count × 10B` 触点数组：`[pointer_id: u8, action: u8, x_norm: u16, y_norm: u16, contact_w: u16, contact_h: u16]` |
| `0x41` | `MouseEvent` | Input | **定长 16B** | `seq: u16`, `mode: u8 (Abs/Rel)`, `buttons: u8`, `x: i16`, `y: i16`, `wheel_v: i16`, `wheel_h: i16`, `client_ts_us: u32` |
| `0x42` | `KeyEvent` | Input | **定长 8B** | `seq: u16`, `scancode: u16` (AT Set 1), `flags: u8` (Bit0: Down, Bit1: Extended), `reserved: u8`, `modifiers: u16` |
| `0x43` | `PenEvent` *(预留)* | Input | 定长 24B | Phase 2 预留：压感、倾斜 X/Y、悬停、侧键 |
| `0x50` | `ClipboardSync` *(P1)* | Control | `postcard` | `seq: u32`, `mime: TextUtf8`, `content: String` |

### 6.3 视频数据面与光标 Datagram 协议（LAN QUIC Datagram Wire Format）

单个 QUIC Datagram 严格控制在 `≤ 1200 Bytes`（避开局域网路径 MTU 分片）。为在同一 QUIC Datagram 通道上零歧义区分视频分片与高频光标坐标，**字节 0 固定为 1 字节 Datagram 类型标识（Discriminator Tag）**：

- **`0x01`（VideoShard）**：`[tag=0x01 (1B)] + [VideoShardHeader (16B)] + [shard_payload (偶数长度, ≤ 1182B)]`（总长 ≤ 1199B ≤ 1200B）
- **`0x02`（CursorMove）**：`[tag=0x02 (1B)] + [CursorMove (12B)]`（固定总长 13B）

**VideoShardHeader（偏移 1..17，固定 16 字节，Little-Endian）**：

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                        frame_id (u32)                         |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                      capture_ts_us (u32)                      |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|  vflags (u8)  | fec_group(u8) | data_cnt (u8) | parity_cnt(u8)|
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|        shard_idx (u16)        |       payload_len (u16)       |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|      shard_payload (even length, <= 1182 Bytes)               |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

- **`vflags` 位定义**：
  - `Bit 0 (0x01)`：`IS_KEYFRAME`（IDR 关键帧，前置含 VPS/SPS/PPS）
  - `Bit 1 (0x02)`：`IS_STATIC_SHARP`（办公静止锐化刷新帧）
  - `Bit 2 (0x04)`：`CODEC_HEVC`（`1` = HEVC/H.265，`0` = H.264）
  - `Bit 3 (0x08)`：`IS_FEC_PARITY`（`1` = Reed-Solomon 校验分片，`0` = 数据分片）
  - `Bit 4 (0x10)`：`END_OF_FRAME`（本帧最后一个 FEC 分组）
- **FEC 分组、偶数字节分片与重组规则（RS16）**：
  - 因 `reed-solomon-simd` RS16 要求同组所有分片具有相同的**偶数字节长度**（`shard_len` 为偶数且 `≤ 1182`），每组（最多 `data_cnt ≤ 32` 数据片，单帧最多 256 组）受 RS 保护的数据布局为：`[group_annex_b_len (u32 LE, 4B)] + [group_annex_b_bytes] + [0x00 补齐至 data_cnt * shard_len]`。
  - 发送端按每组动态附加 `parity_cnt` 个 RS 校验片（无丢包时 `parity_cnt = 0` 或 `1`；丢包率 1%–5% 时动态升至 `10%–20%`）。
  - 客户端每个 `fec_group` 收齐任意 `data_cnt` 个分片后立即还原完整分组，校验 `group_annex_b_len ≤ data_cnt * shard_len - 4` 后按精确长度截断尾部补齐字节（接收端忽略截断区填充字节值）；整帧所有分组 `0..=last_group` 就绪立即交付硬解；若某非关键帧丢失无法恢复，客户端置 `awaiting_idr = true` 并立刻发 `ForceIdrReq (PLI)`（100ms 内去重防风暴），丢弃后续依赖帧直至收到新 IDR，彻底杜绝长时间绿色花屏。
  - 单个损坏或格式异常的不可靠媒体 Datagram 仅丢弃该分组/帧并计数（触发节流 PLI 自愈），**绝不中断整个 QUIC 会话或输入/控制通道**。

USB 视频走可靠 Bulk 隧道。每片携带 `chan = 3`、10 字节视频头和最多 16 KiB 的 Annex-B 数据。视频头为 `frame_id(4B) + capture_ts_us(4B) + vflags(1B) + reserved(1B)`。Mux flags 的 `0x01` 表示还有后续分片，`0x02` 表示本片继续前面的分片，两位均为零时表示单片帧。客户端按序重组，单帧 Annex-B 数据上限为 16 MiB 减去视频头长度。

USB 两端在各自 Hello 的控制消息头中置 `0x80` 来声明分片信用支持。客户端收到并处理一片后，回发一个空的 Control mux 帧，其 mux flags 为 `0x80`。宿主机在确认前只允许一片视频在途，期间继续发送实时和控制消息。每次提交下一片前重新检查这些队列。5 秒内未收到确认时关闭 USB 会话。需要更新旧版 USB 客户端才能连接新版宿主机。

---

## 7. 核心端到端交互时序

### 7.1 连接建立、开源虚拟屏启用与首帧推送

```mermaid
sequenceDiagram
    participant C as Client (小米 Pad 6 Pro)
    participant H as Host (paddesk-host)
    participant VDD as 开源 VDD + SetDisplayConfig
    participant PIPE as DXGI + Intel QSV

    C->>H: mDNS 发现 / USB nusb OPEN("localabstract:paddesk_usb")
    C->>H: ClientHello (2880x1800, 144Hz, HEVC/H264, USB3)
    H-->>C: ServerHello (Trusted, QSV HEVC/H264, VDD Ready)
    C->>H: DisplayConfigReq (2880x1800@60Hz, HEVC, SharpOffice)
    H->>VDD: attach_and_configure (Pipe + SetDisplayConfig)
    VDD-->>H: VirtualDisplayHandle (LUID, \\.\DISPLAY2, bounds)
    H->>PIPE: 初始化 DXGI Duplication + D3D11 NV12 + QSV MFT
    H-->>C: DisplayConfigAck (ok=true, 2880x1800@60Hz, HEVC, BT.709)
    PIPE->>H: 首帧 IDR (含 VPS/SPS/PPS)
    H->>C: Video Frame #1 (IDR) + CursorShape + CursorMove
    C->>C: 提交 CSD，MediaCodec 硬解到 TextureView 并叠加本地光标
```

### 7.2 实时跟手交互、丢包自愈与 8 秒断连回收

```mermaid
sequenceDiagram
    participant C as Client (小米 Pad 6 Pro)
    participant H as Host (paddesk-host)
    participant INP as Input Thread
    participant VDD as paddesk-display

    Note over C,H: 高优独立控制与光标分离
    C->>H: [Input Stream] TouchFrame (双指滚动)
    H->>INP: 零排队投递 -> InjectSyntheticPointerInput
    H->>C: [Datagram] CursorMove (12B 零等待更新本地光标)
    H->>C: [Datagram] Video Frame #42 (分片 + FEC)

    Note over C,H: 无线偶发丢包超 FEC 上限
    C->>H: [Input Stream] ForceIdrReq (PLI, last_good=41)
    H->>H: ICodecAPI::ForceKeyFrame = 1
    H->>C: [Datagram] Video Frame #44 (IDR 秒级恢复清晰)

    Note over C,H: 平板拔线 / 断网异常断开
    C--xH: 连接中断 / 心跳超时 (2s)
    H->>INP: 立即释放所有活跃触点 (CANCELED) & 按键 (KEYUP)
    H->>H: 进入 Reconnecting 宽限期 (8s 倒计时, 暂停编码)
    alt 8秒内重连成功
        C->>H: 快速重连 + 请求 IDR
        H->>C: 无缝续传 (窗口不挪动)
    else 超过 8 秒未恢复
        H->>VDD: detach_and_reclaim() 禁用虚拟屏
        VDD-->>H: Windows 自动将副屏窗口安全回迁主屏
    end
```

---

## 8. 自适应码率（ABR）与全链路延迟诊断模型

### 8.1 轻量级办公 ABR 控制律
宿主机依据客户端每 `200 ms` 上报的 `TelemetryReport` 动态调整 `CODECAPI_AVEncCommonMeanBitRate` 与 `parity_cnt`：

| 链路状态判定 | 触发条件 | 宿主机动态动作 |
| :--- | :--- | :--- |
| **拥塞 / 严重丢包** | `loss_permille > 20`（>2%）或 `rtt_us` 连续上升 > 15ms 或 `queue_depth >= 2` | **乘性降速**：码率立即 × 0.70（下限 6 Mbps），LAN FEC 提至 `15%–20%`，优先保证触控与帧率不卡顿 |
| **轻度抖动** | `0 < loss_permille <= 20` 或 `fec_recovered > 0` | 保持当前码率不变，微调 LAN FEC 至 `5%–10%` |
| **充裕平稳** | 连续 5 个周期（1s）零丢包且 `decode_avg_us < 8ms` | **加性爬升**：码率每次 +10%（上限：USB `80 Mbps` / LAN `45 Mbps`），FEC 降至最低 `0–5%` |

### 8.2 全链路微秒级埋点（支撑实时 HUD）
通过定期 `Ping/Pong` 估算双端时钟偏移（`clock_offset`）与网络半程 `RTT/2`，在每帧上记录 6 个时间戳，客户端 HUD 实时拆解并展示：
- **Host Capture + Encode**：宿主机通过 `Telemetry` 或帧附带微秒耗时下发（目标 ≤ 6ms）
- **Link Transit (USB/LAN)**：`RTT / 2`（目标 USB ≤ 2ms / LAN ≤ 5ms）
- **Client Reassembly + Decode**：`t4(MediaCodec Output) - t3(First Shard Recv)`（目标 ≤ 5ms）
- **Present Wait**：`t5(VSync Swap) - t4`（目标 ≤ 8ms）

---

## 9. 异常与故障恢复矩阵

| 异常场景 | 捕获信号 | 恢复动作 |
| :--- | :--- | :--- |
| **DXGI 采集失效**（切分辨率 / 锁屏 / 拔插物理屏） | `DXGI_ERROR_ACCESS_LOST` | 销毁当前 `IDXGIOutputDuplication`，退避 50ms 重建；若因分辨率变更则同步下发新 `DisplayConfigAck` 并发送 IDR |
| **Intel QSV HEVC MFT 初始化失败**（老旧集显或驱动缺 HEVC 扩展） | `MFTEnumEx` 为空或 `SetOutputType` 报错 | 自动无缝降级至 **Intel QSV H.264 Hardware MFT**，并在 UI/日志明确告知用户安装 Microsoft Store HEVC 视频扩展或更新核显驱动 |
| **开源 VDD 管道断开或未安装** | `\\.\pipe\MTTVirtualDisplayPipe` 连接失败 | 降级提供“镜像主屏”模式供测试，并在宿主机 UI 顶部展示一键检查与开源 VDD 安装指南 |
| **LAN 连接状态下突然插入 USB 线** | `nusb` 热插拔事件匹配到当前已连 `device_id` | 后台静默建好 USB 隧道 → 发送 `SwitchToUsb` 原子切换 Transport → 请求 1 帧 IDR → 关闭旧 QUIC 连接（画面几乎无黑屏无缝切线） |
| **Android MediaCodec 解码器异常** | `MediaCodec.CodecException` | 捕获后立即 `reset()` 重建解码器并向宿主机发送 `ForceIdrReq (PLI)`，1 秒内自动恢复画面 |

---

## 10. Phase 0 PoC 编码启动清单（下一步直接可执行）

经你审核本设计文档无异议后，**Phase 0（2–3 周技术验证）** 将按以下顺序落地代码骨架并跑出实测数据：

1. **Workspace 脚手架初始化**：创建 PadDesk Cargo Workspace 与 `paddesk-protocol`、`paddesk-display`、`paddesk-capture`、`paddesk-codec`、`paddesk-transport`、`paddesk-client-core`、`paddesk-client-desktop` 基础结构。
2. **微基准 1（采集 + Intel QSV 零拷贝编码验证）**：在你的 Intel 集显 PC 上运行本地基准工具，验证 `DXGI → D3D11 NV12 → WMF Intel QSV (HEVC/H.264)` 零拷贝闭环，实测 `1920×1200@60` 与 `2880×1800@60` 编码耗时与 CPU 占用。
3. **微基准 2（开源 VDD 抽象层闭环）**：跑通 `VddBackend` 启用虚拟屏、`SetDisplayConfig` 设 `2880×1800` / `1920×1200` 扩展屏、以及断连/崩溃后自动回收窗口。
4. **端到端环回推流 PoC（Host ⇄ Windows Desktop Client）**：通过 `quinn` QUIC Datagram + 光标分离 + 原生多点触控/键鼠注入跑通完整串流闭环，输出 Phase 0 延迟与画质对比报告。

> 宿主机 UI 采用 **Tauri v2**，Windows 客户端采用 **Rust `winit` + `wgpu` + `egui` 浮层**，Android 客户端采用 **Kotlin + Jetpack Compose + `TextureView`**。
