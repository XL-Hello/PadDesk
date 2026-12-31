# PadDesk

**PadDesk** 是一款面向桌面办公双屏扩展与远程交互场景的低延迟虚拟显示器系统，采用 **Rust** 重构核心引擎，支持通过 **USB 直连** 与 **局域网（LAN）** 将 Android 平板或 Windows 桌面端扩展为 Windows 宿主机的高刷副屏。

## 核心特性

- **全链路 GPU 零拷贝视频管线**：Windows 宿主机采用 `DXGI Desktop Duplication` → `ID3D11VideoProcessor`（BGRA 转 NV12 BT.709）→ `WMF Hardware MFT`（Intel QSV 硬件 HEVC / H.264 编码），热路径全程驻留显存。
- **控制面与数据面严格隔离**：触控、键鼠、硬件光标形状与位置更新独立于视频通道发送，非 IDR 视频帧采用丢旧保新策略以降低交互延迟。
- **宿主机主导配置与会话内热切换**：由客户端上报硬件分辨率、刷新率与解码能力上限，宿主机端按设备自由配置并在串流中无缝热更新画质，支持首次配对授权与后续免确认自动连接。
- **USB 与局域网双模接入**：
  - **USB**：纯 Rust `nusb` Direct ADB Bulk 隧道（自动兼容本机 `127.0.0.1:5037` Smartsocket 回退）。
  - **LAN**：QUIC（`quinn`）多通道与 Datagram + Reed-Solomon（RS16）FEC 纠错 + mDNS / UDP 发现 + 离线二维码扫码报到兜底。
- **开源虚拟显示驱动抽象层**：通过 `VirtualDisplayBackend` 解耦开源 IddCx 虚拟显示驱动（内置 SignPath 有效签名的 `MttVDD 26.12.3.103` 静默集成包），断连或异常退出自动回收虚拟屏。
- **双端薄荷青统一界面**：Windows 宿主端基于 Tauri v2（无边框一体化标题栏、系统托盘常驻、按设备画质控制与实时串流 KPI）；Android 端基于 Kotlin + Jetpack Compose + `SurfaceView` + `MediaCodec` 硬解（贴边可拖动防遮挡把手与触摸穿透 HUD）。

## 目录结构

```text
PadDesk/
├── .cargo/                         # Cargo 交叉编译与 Android ARM64 16 KiB 页对齐配置
├── apps/                           # 终端图形应用
│   ├── android/                    # Android 平板客户端（Kotlin / Compose / MediaCodec）
│   └── host-ui/                    # Windows 宿主端控制面板（Tauri v2 / TypeScript）
├── assets/                         # 品牌与公共静态资源
│   └── icons/
│       └── DualScreen.ico          # 应用多尺寸图标源文件
├── crates/                         # Rust 核心引擎 Workspace
│   ├── paddesk-protocol/           # 小端序二进制通信协议（跨 Windows / Android）
│   ├── paddesk-display/            # 虚拟显示驱动抽象层（MttVDD / 主屏镜像）与拓扑控制
│   ├── paddesk-capture/            # DXGI 零拷贝抓屏与分离光标采集
│   ├── paddesk-codec/              # D3D11 色转与 WMF 硬件编码（Intel QSV 调优）
│   ├── paddesk-transport/          # QUIC 多通道、RS16 FEC、服务发现、Ed25519 TOFU 与 USB 隧道
│   ├── paddesk-input/              # Windows 多屏负坐标映射、原生多点触控与键鼠注入
│   ├── paddesk-host/               # 宿主机引擎、HostController 库接口与 CLI
│   ├── paddesk-client-core/        # 客户端会话状态机、帧重组、光标缓存与统计核心
│   ├── paddesk-client-ffi/         # UniFFI 原生导出层与 Kotlin 绑定
│   └── paddesk-client-desktop/     # Windows 桌面端纯 Rust 硬解客户端（PadDesk-Viewer）
├── docs/                           # 项目文档
│   ├── design/                     # 需求调研、系统架构与通信协议、薄荷青 UI 规范
│   ├── plans/                      # 阶段任务编排计划
│   └── reports/                    # 实机基准测试与验收报告
├── drivers/                        # 第三方虚拟显示驱动与静默安装脚本
│   └── vdd/                        # SignPath 签名 MttVDD 26.12.3.103（切勿修改签名文件）
├── AGENTS.md                       # 工程架构不变量与开发规范
├── Cargo.toml                      # Rust Workspace 根配置
├── LICENSE-APACHE                  # Apache-2.0 协议
└── LICENSE-MIT                     # MIT 协议
```

## 文档导航

- 需求调研基线：[docs/design/requirements-research.md](docs/design/requirements-research.md)
- 系统架构与通信协议：[docs/design/architecture-and-protocol.md](docs/design/architecture-and-protocol.md)
- 跨端 UI 设计规范：[docs/design/ui-guide.md](docs/design/ui-guide.md)
- Phase 0 / Phase 1 计划：[docs/plans/phase0-plan.md](docs/plans/phase0-plan.md) · [docs/plans/phase1-plan.md](docs/plans/phase1-plan.md)
- Phase 0 实机压测报告：[docs/reports/phase0-benchmark.md](docs/reports/phase0-benchmark.md)
- 虚拟显示驱动集成说明：[drivers/vdd/README.md](drivers/vdd/README.md)

## 快速构建

### 前置依赖
- **Windows 宿主端**：Rust 工具链（`x86_64-pc-windows-msvc`）、Node.js 22+、`tauri-cli` v2、Windows 10/11（建议 Intel 核显或支持 WMF 硬件编码的 GPU）。
- **Android 客户端**：`aarch64-linux-android` Rust target、`cargo-ndk`、JDK 21、Android SDK（API 36）与 Android NDK r30。

### 常用命令

```powershell
# 运行 Rust 工作区测试与静态检查
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# 构建 Windows 宿主端免安装 GUI（先编译前端，再构建 Tauri）
Set-Location apps/host-ui
npm ci
npm run build
Set-Location src-tauri
cargo tauri build --no-bundle

# 构建 Android ARM64 Release APK（含 16 KiB 页对齐与校验）
.\apps\android\build-apk.ps1
```

## Git Commit 规范

所有 Git Commit Message 必须使用中文，遵循 Conventional Commits 规范。

### 格式

```text
<type>(<scope>): <subject>

<body>

<footer>
```

### 编写要求

- type 使用小写英文，限定为 feat、fix、refactor、perf、style、docs、test、build、ci、chore、revert。
- scope 使用简短的中文模块名称，通用变更可以省略。
- subject 使用简体中文，以动词开头，例如新增、修复、移除、调整、拆分、统一、支持。
- 使用英文半角括号和冒号，冒号后保留一个空格。
- 标题尽量控制在 30 个汉字以内，末尾不加标点。
- 保留必要的英文技术术语、API 名称和专有名词。
- 禁止使用 Emoji。
- 禁止使用「本次提交」「进行了」「实现了」等冗余表达。
- 禁止使用「优化代码」「修复问题」「更新文件」等模糊描述。
- 根据实际 Git diff 编写提交信息，准确描述变更内容。
- 简单变更只写标题，复杂变更使用空行分隔正文。
- 正文使用无序列表，重点说明变更原因、关键改动及影响。
- 不添加未经验证的效果描述。
- 不主动添加 AI 署名、生成声明或 Co-Authored-By。
- 不相关的变更应拆分为独立提交。

### 示例

```text
feat(用户): 支持微信扫码登录
fix(订单): 修复取消订单后库存未恢复的问题
refactor(请求): 统一接口异常处理逻辑
perf(列表): 使用虚拟滚动减少渲染开销
chore: 清理未使用的依赖
```

## 开源协议

本项目采用 [MIT](LICENSE-MIT) 与 [Apache-2.0](LICENSE-APACHE) 双协议开源。`drivers/vdd/` 中集成的 `MttVDD` 虚拟显示驱动遵循其上游 MIT 协议，切勿修改其中的已签名驱动二进制文件。
