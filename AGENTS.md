# PadDesk Engineering Guidelines (`AGENTS.md`)

## 1. Project Overview & Source of Truth
- **PadDesk** is an ultra-low-latency Rust virtual display & remote interaction system targeting **Windows 10/11 (Intel iGPU priority) Host** + **Android (Xiaomi Pad 6 Pro) & Windows Desktop Clients** over **USB** and **LAN**.
- Authoritative design documents:
  - Requirements: `docs/design/requirements-research.md`
  - Architecture & Protocol: `docs/design/architecture-and-protocol.md`
  - UI Design Guide: `docs/design/ui-guide.md`
  - Phase 0 / Phase 1 Plans: `docs/plans/phase0-plan.md`, `docs/plans/phase1-plan.md`
  - Benchmark Report: `docs/reports/phase0-benchmark.md`
  - Vendored Open-Source VDD (`MttVDD 26.12.3.103`): `drivers/vdd/README.md`

## 2. Repository Layout

```text
PadDesk/
├── .cargo/                         # Cargo cross-compilation & Android ARM64 16 KiB page-alignment config
├── apps/                           # End-user applications
│   ├── android/                    # Android tablet client (Kotlin / Jetpack Compose / MediaCodec)
│   └── host-ui/                    # Windows Host control panel (Tauri v2 / TypeScript)
├── assets/                         # Brand icons & README screenshots
│   ├── icons/                      # DualScreen.ico / DualScreen.png
│   └── screenshots/                # Sanitized Windows & Android UI screenshots
├── crates/                         # Rust Workspace core engine
│   ├── paddesk-protocol/           # Little-Endian wire protocol (Windows + Android OS-independent)
│   ├── paddesk-display/            # VirtualDisplayBackend trait (MttVDD / Mirror) & CCD topology
│   ├── paddesk-capture/            # DXGI Desktop Duplication zero-copy capture & separated cursor
│   ├── paddesk-codec/              # D3D11 BT.709 NV12 conversion & WMF hardware encoder (Intel QSV)
│   ├── paddesk-transport/          # QUIC multi-stream/datagram, RS16 FEC, discovery, TOFU & USB ADB mux
│   ├── paddesk-input/              # Multi-monitor negative-bounds mapping, touch & keyboard/mouse injection
│   ├── paddesk-host/               # Host engine, HostController library API & CLI
│   ├── paddesk-client-core/        # Client state machine, reassembly, cursor cache & telemetry
│   ├── paddesk-client-ffi/         # UniFFI native bridge & generated Kotlin bindings
│   └── paddesk-client-desktop/     # Pure-Rust Windows desktop viewer (PadDesk-Viewer)
├── docs/                           # Engineering documentation
│   ├── design/                     # Requirements, architecture & protocol, UI guide
│   ├── plans/                      # Phase orchestration plans
│   └── reports/                    # Hardware benchmark & acceptance reports
├── drivers/                        # Third-party virtual display driver & scripts
│   └── vdd/                        # SignPath-signed MttVDD 26.12.3.103 (DO NOT modify signed binaries)
├── AGENTS.md                       # Engineering guidelines, build instructions & commit rules
├── Cargo.toml                      # Rust Workspace root manifest
├── LICENSE-APACHE                  # Apache-2.0 License
├── LICENSE-MIT                     # MIT License
├── README.md                       # User-facing README (Simplified Chinese)
└── README.en.md                    # User-facing README (English)
```

## 3. Hard Architectural Invariants (DO NOT VIOLATE)
1. **Zero-Copy GPU Video Pipeline**:
   - Capture (`DXGI Desktop Duplication`) → Color Conversion (`ID3D11VideoProcessor`, BGRA → NV12 BT.709) → Hardware Encoding (`WMF Hardware MFT` via `IMFDXGIDeviceManager`) MUST keep frame textures in GPU memory. Do NOT call CPU `Map/Unmap` on full-resolution video frames in the hot path.
2. **Strict Data vs. Control Plane Isolation**:
   - Input events (`TouchFrame`, `MouseEvent`, `KeyEvent`, `ForceIdrReq`) and `CursorMove` MUST never queue behind video frames.
   - Zero-queue / drop-oldest policy for non-IDR video frames (max queue depth 1–2 frames).
3. **Never Modify Signed Driver Binaries**:
   - `drivers/vdd/MttVDD.inf`, `MttVDD.dll`, `MttVDD.cat` are validly signed by SignPath Foundation. Never alter them.
4. **Coordinate & Multi-Monitor Safety**:
   - Virtual displays placed left/above the primary monitor have **negative virtual desktop coordinates**. Always map `[0, 65535]` normalized coordinates against the exact `VirtualDisplayHandle.virtual_bounds`, and release all active touch contacts (`CANCELED`) and keys (`KEYUP`) on disconnect.
5. **Display Cleanup Safety**:
   - Always persist a crash-recovery marker before enabling a virtual display and reclaim/disable the display cleanly after grace-period timeout so Windows moves windows back to the primary monitor.
6. **Wire Format Convention**:
   - All multi-byte binary headers in `paddesk-protocol` are **Little-Endian**.
   - Keep `paddesk-protocol` 100% OS-independent (must compile cleanly for both `x86_64-pc-windows-msvc` and `aarch64-linux-android`).

## 4. Coding, Build & Verification Standards
- Rust Edition 2021/2024 (workspace toolchain `rustc 1.100.1`), `cargo fmt`, zero compiler warnings on modified crates (`cargo clippy --workspace --all-targets -- -D warnings`).
- Every `unsafe` block (Win32 COM / DXGI / D3D11 / SetupAPI / Pointer Injection) MUST have a concise `// SAFETY:` comment explaining pointer validity, lifetime, and thread-safety invariants.
- All COM/Win32 resources must be properly released via RAII wrappers or `windows-rs` smart COM types; verify no handle/texture leaks in loops.
- Never silently downgrade tests or mock away failure conditions to pass CI.

### Build Prerequisites
- **Windows Host**: Rust (`x86_64-pc-windows-msvc`), Node.js 22+, `tauri-cli` v2, Windows 10/11 (Intel iGPU or WMF hardware encoder capable GPU).
- **Android Client**: Rust target `aarch64-linux-android`, `cargo-ndk`, JDK 21, Android SDK (API 36), Android NDK r30.

### Common Build & Test Commands
```powershell
# Rust workspace formatting, tests, and strict lint
cargo fmt --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# Build Windows portable Host GUI (build CLI first if needed to avoid NTFS case collision with PadDesk-Host.exe)
Set-Location apps/host-ui
npm ci
npm run build
Set-Location src-tauri
cargo tauri build --no-bundle

# Build Android ARM64 Release APK (with 16 KiB ELF/ZIP alignment & signature verification)
.\apps\android\build-apk.ps1
.\apps\android\gradlew.bat -p apps\android testReleaseUnitTest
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
