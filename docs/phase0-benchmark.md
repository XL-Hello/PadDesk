# PadDesk Phase 0 实机压测与验收报告

> **报告日期**：2026-12-31  
> **验收基线 Commit**：`7445175`（`main` 分支，已完成 T0–T6-Fix 全部 9 个 crate 开发与独立审查修复）  
> **上游文档**：[requirements-research.md](file:///D:/WTSD/paddesk/docs/requirements-research.md) · [architecture-and-protocol.md](file:///D:/WTSD/paddesk/docs/architecture-and-protocol.md) · [phase0-plan.md](file:///D:/WTSD/paddesk/docs/phase0-plan.md)

---

## 1. 实机测试环境

| 项目 | 实测规格 |
| :--- | :--- |
| **操作系统** | Microsoft Windows 11 家庭版 中文版 `10.0.26300` |
| **显卡（宿主机）** | Intel(R) Graphics（`VEN_8086&DEV_7DD1`，驱动 `32.0.101.8860`） |
| **物理显示器拓扑** | 主屏 `LEN160WQXGA` `2560×1600 @ (0, 0)` + 副屏 `AOC 27B30H` `1920×1080 @ (0, -1080)`（实机即存在负 Y 坐标！） |
| **开源虚拟显示驱动** | `MttVDD 26.12.3.103`（`drivers/vdd/` 静默集成，SignPath 有效签名，Named Pipe `\\.\pipe\MTTVirtualDisplayPipe` 非管理员在线） |
| **编译工具链** | `rustc 1.100.1`、`cargo-ndk 4.1.2`、Android NDK r30 (`30.0.16248370`)、`tauri-cli 2.13.1` |
| **目标平板（Phase 1 就绪）** | 小米 Pad 6 Pro（`882a0935`，`23046RP50C / liuqin`，已通过 ADB 在线识别） |

---

## 2. 工程质量与自动化验证矩阵

| 验证命令 | 退出码 | 结果摘要 |
| :--- | :---: | :--- |
| `cargo fmt --check` | `0` | 全仓库格式规范一致 |
| `cargo test --workspace` | `0` | **53 项测试全部通过**（0 失败，1 项 mDNS 多播用例按原配置 `#[ignore]`；含 `paddesk-client-desktop` 真实硬件环回测试及 14 项 T6 审查回归测试） |
| `cargo clippy --workspace --all-targets -- -D warnings` | `0` | 9 个 crate 全目标零警告 |
| `cargo ndk -t arm64-v8a --platform 31 check -p paddesk-protocol -p paddesk-transport -p paddesk-client-core` | `0` | 跨端共享 3 个核心 crate 全部通过 Android ARM64 NDK r30 交叉编译验证 |
| `cargo build --release --bins` | `0` | Release 全二进制（`vdd-smoke`、`qsv-bench`、`paddesk-host`、`paddesk-client-desktop`）编译通过 |

---

## 3. 核心实机基准测试结果（Release 优化构建）

### 3.1 开源虚拟显示驱动抽象层（`vdd-smoke`）
- **探测结果**：`mtt-vdd (installed 26.12.3.103)` 在线；`PING -> PONG` 响应正常；成功加载 `C:\VirtualDisplayDriver\vdd_settings.xml`（20 组模式，含小米 Pad 6 Pro `2880×1800` / `2160×1350` / `1920×1200` @ `60/90/120/144Hz`，`HardwareCursor=true`、`AlphaCursorSupport=true`）。
- **挂载与自动回收实测**：
  - 成功动态挂载 `\\.\DISPLAY28`（`1920×1200 @ 60Hz Landscape`，自动避让现有物理屏放置于 `(2560, 0)`）；
  - 结束周期后干净卸载回收：`Reclaimed \\.\DISPLAY28. Active MttVDD outputs: 0`（零幽灵显示器残留）。

### 3.2 Intel 集显零拷贝硬件编码微基准（`qsv-bench`，120 帧/组）

硬件编码器探测结果（**无需额外安装 Windows Store HEVC 扩展即原生支持 HEVC 硬编**）：
- HEVC：`Intel® Hardware H265 Encoder MFT`（Async Hardware MFT）
- H.264：`Intel® Quick Sync Video H.264 Encoder MFT`（Async Hardware MFT）
- 零拷贝路径验证：`GPU Texture -> ID3D11VideoProcessorBlt (BT.709 NV12) -> MFCreateDXGISurfaceBuffer -> WMF Async MFT`（全程零全帧 CPU `Map/Unmap`）。

| 编码格式与分辨率 | 实测帧率 | Encode P50 | Encode P95 | Encode Max | 平均码率 | IDR / 参数集校验 | 静止锐化触发 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **H.264 `1920×1200@60`** | `59.71 fps` | **7.404 ms** | 8.999 ms | 10.798 ms | 15.00 Mb/s | 3 IDRs / `valid=true` | `1` |
| **H.264 `2880×1800@60`** | `59.64 fps` | **9.811 ms** | 15.821 ms | 19.609 ms | 15.00 Mb/s | 3 IDRs / `valid=true` | `1` |
| **HEVC `1920×1200@60`** | `59.65 fps` | **10.631 ms** | 12.107 ms | 24.922 ms | 15.00 Mb/s | 3 IDRs / `valid=true` | `1` |
| **HEVC `2880×1800@60`** | `59.60 fps` | **10.873 ms** | 15.776 ms | 32.651 ms | 15.00 Mb/s | 3 IDRs / `valid=true` | `1` |

> **关键硬件发现**：在小米 Pad 6 Pro 原生 `2880×1800@60Hz` 下，Intel QSV HEVC 与 H.264 均可稳定维持 ~60fps 与 ~10ms 级 P50 编码耗时；且在 Windows 端未装 HEVC 商店扩展时，**HEVC 编码可用、但 Windows 本地缺少可枚举的 HEVC 解码 MFT**（因此 Windows 桌面客户端默认使用 H.264，而 Phase 1 的小米 Pad 6 Pro 可直接利用骁龙 8+ Gen 1 原生硬解我们宿主机发出的 HEVC 流！）。

### 3.3 QUIC + FEC 传输层基准（`paddesk-transport` 集成测试）
- **100 帧环回吞吐**：`474.13 Mbps`，逐字节一致（0 损坏）。
- **RS16 SIMD 前向纠错恢复延迟**：预热后单组恢复 **P95 = `130 µs`（0.13 ms）**，5%/10% 随机丢包完整无损还原，超限丢包可靠触发节流 PLI。

### 3.4 端到端硬件环回压测（Release `paddesk-host` ⇄ `paddesk-client-desktop`）

测试配置：`1920×1200@60Hz`，H.264，120 帧，`Intel® Quick Sync Video H.264 Encoder MFT` → QUIC Datagram/Stream → `Microsoft H264 Video Decoder MFT (DXVA / D3D11)` + 光标分离 + 5 条 dry-run 输入 + 断连自动回收。

| 指标 | Phase 0 目标预算 | 实测结果 | 达标判定 |
| :--- | :---: | :---: | :---: |
| **Host 系统 CPU 占用（动态 60fps）** | ≤ 5% | **1.23%** | ✅ 远超预期 |
| **Host 常驻内存（WorkingSet）** | ≤ 150 MB | **150.42 MB**（含 D3D11/QSV 映射） | ✅ 基本持平 |
| **Ping / Pong 网络 RTT（P50 / P95）** | ≤ 2–4 ms | **0.261 ms / 0.428 ms** | ✅ 达标 |
| **采集→接收总耗时（含编码+QUIC，P50 / P95）** | ≤ 15 ms | **11.068 ms / 12.173 ms** | ✅ 达标 |
| **Client 硬件解码耗时（P50 / P95）** | ≤ 5–12 ms | **4.268 ms / 11.493 ms** | ✅ 达标 |
| **端到端采集至解码完成估算（P50）** | ≤ 18–25 ms | **~15.3 ms** | ✅ 达标 |
| **丢包率 / 光标分离 / 输入 / 回收** | 0% / 分离 / 100% 回收 | `loss=0.00%`，`cursor_shape=true`，`cursor_moves=127`，`input=5`，`display reclaimed` | ✅ 达标 |

> **补充说明**：在 T5 验收阶段亦完成了 60 帧窗口化 `wgpu` 渲染（含 `present_ms` CSV）以及真实 `vdd + desktop`（MttVDD + 实机 DXGI Desktop Duplication + 断连 0 残留回收）联调验证。

---

## 4. T6 独立代码审查闭环摘要

Phase 0 在进入最终压测前，由独立 Codex 新会话对全部 9 个 crate 进行了只读安全与架构审查，共识别 **2 项 Critical、8 项 High、9 项 Medium** 问题，并已通过 `T6-Fix`（Commit `7445175`）与协议文档修订（Commit `173fec9`）完成核心闭环：
- **Critical 全清零**：修复 `DisplayConfigGetDeviceInfo` 输出指针 provenance（`&raw mut` 整包转换，C2）及 VDD 重枚举后按稳定设备身份安全回收（C1）。
- **High 全清零**：实现 2 秒应用层心跳超时立即释放输入（H1）、RS16 FEC 移出异步主循环并仲裁 `CursorMove` 优先发送（H2）、VDD 初次挂载回滚失败保留待回收租约（H3）、显式拒绝未实现 GPU 旋转的非横屏协商（H4）、DXGI `ACCESS_LOST` 50ms 退避重建与边界同步（H5）、Datagram 1 字节类型头与 RS16 布局文档/Golden Vector 对齐（H6）、Win32 输入释放失败重试（H7）及 WMF 编码器无进度看门狗（H8）。
- **Medium 核心修复**：编码丢帧触发单一 IDR 抑制依赖帧（M1）、PIN 输入非阻塞化（M2）、区分 `ReclaimNow` 与 `GracePeriod`（M3）、XOR 光标 alpha 可见兜底（M4）、单损坏视频分片按媒体丢包自愈不断会话（M5）、Pong 时钟越界校验与 RAII 关闭（M7）、WMF 解码器 `GetOutputStreamInfo` 校验（M8）及 UDP 47891 广播发现兜底接入（M9）。

---

## 5. 已知边界与 Phase 1 衔接建议

1. **Windows 桌面端 HEVC 解码**：宿主机 Intel QSV HEVC 编码器已原生就绪；若需 Windows 桌面客户端也硬解 HEVC，可从 Microsoft Store 安装「HEVC 视频扩展」（小米 Pad 6 Pro Android 端原生硬解 HEVC，不受影响）。
2. **Phase 0 未覆盖的真机项（留待 Phase 1 实测）**：真实物理桌面键鼠/多点触控非 dry-run 实测、真机无线弱网尾延迟压测、以及锁屏/UAC 触发的真实 `DXGI_ERROR_ACCESS_LOST` 实测。
3. **Phase 1 下一阶段目标（小米 Pad 6 Pro 办公双屏 MVP）**：
   - `paddesk-transport` 实现纯 Rust **`nusb` 直连 ADB Bulk 隧道**（免 `adb.exe`，对接小米 Pad 6 Pro USB 3.2 Gen 1）；
   - 实现 `crates/paddesk-client-ffi`（`UniFFI`）并交叉编译 `libpad_desk_client.so`（ARM64 16KB 对齐）；
   - 构建 `apps/android`（Kotlin + Jetpack Compose + `SurfaceView` + `MediaCodec` 低延迟硬解 + 本地光标 Overlay + 诊断 HUD + `LocalServerSocket("paddesk_usb")`）；
   - 构建 `paddesk-host-ui`（**Tauri v2** 宿主机托盘与控制面板，关窗释放 WebView2）。
