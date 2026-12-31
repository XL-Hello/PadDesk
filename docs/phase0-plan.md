# PadDesk Phase 0 开发任务编排计划（PoC 技术验证）

> **阶段目标**：在 **Intel 集显 Windows 宿主机** 上跑通 PadDesk 核心 Rust 串流引擎闭环（开源 VDD 虚拟屏 → DXGI 零拷贝抓屏 & 光标分离 → Intel QSV 零拷贝硬件编码 → QUIC Datagram + FEC 低延迟传输 → Windows 桌面端硬解渲染 + 本地光标叠加 + 原生输入回传），获取真实端到端延迟与 CPU/画质基线数据。  
> **上游文档**：[requirements-research.md](file:///D:/WTSD/paddesk/docs/requirements-research.md) · [architecture-and-protocol.md](file:///D:/WTSD/paddesk/docs/architecture-and-protocol.md)  
> **任务分级**：**L3（复杂 / 跨模块 / 含 COM·D3D11·并发·通信协议高风险域）**  
> **实机环境现状**：Intel(R) Graphics (`32.0.101.8860`)、MttVDD `26.12.3.103 (OK)`、Rust `1.100.1`、NDK r30 (`30.0.16248370`)、小米 Pad 6 Pro (`882a0935 / liuqin`) 已通过 ADB 识别在线。

---

## 1. 任务依赖 DAG

```mermaid
flowchart LR
    T0["T0: Git 初始化 + AGENTS.md\n(Antigravity)"]
    T1["T1: Workspace + paddesk-protocol\n(Codex)"]
    T2["T2: paddesk-display (VDD 抽象层)\n(Codex / new-child)"]
    T3["T3: capture + codec (DXGI + Intel QSV)\n(Codex / new-child)"]
    T4["T4: paddesk-transport (QUIC + FEC)\n(Codex / new-child)"]
    T5["T5: input + host + client-core + desktop Viewer\n(Codex / current)"]
    T6["T6: 独立 Code Review\n(Codex 新会话)"]
    T7["T7: 实机压测与 Phase 0 验收报告\n(Antigravity)"]

    T0 --> T1
    T1 --> T2
    T1 --> T3
    T1 --> T4
    T2 --> T5
    T3 --> T5
    T4 --> T5
    T5 --> T6
    T6 --> T7
```

---

## 2. 子任务编排明细表

| 批次 | 编号 | 任务内容与修改范围 | 目标 Agent | 模型 / 档位 | 工作区策略 | 验收标准（客观证据） |
| :--- | :---: | :--- | :---: | :---: | :---: | :--- |
| **Wave 0** | **T0** | 初始化 `D:\WTSD\paddesk` Git 仓库，创建 `.gitignore`、`LICENSE-MIT`、`LICENSE-APACHE` 与 `AGENTS.md`（约定编码规范、硬件基线与安全红线），提交基线 Commit。 | Antigravity | `gemini-4-neon` / `medium` | `current` | `git status` 干净，已有文档与 `drivers/vdd/` 已纳入首条 Commit。 |
| **Wave 0** | **T1** | 初始化 Cargo Workspace（`Cargo.toml`、`.cargo/config.toml` 含 ARM64 16KB 对齐配置），实现 `crates/paddesk-protocol`（8B 控制头、16B 视频分片头、10B USB 精简视频头、全部控制/光标/触控/键鼠消息与错误类型）。 | Codex | `gpt-6.2-sol` / `medium` | `current` | `cargo test -p paddesk-protocol` 全部通过（覆盖端序、边界截断、往返编解码与零拷贝分片解析）。 |
| **Wave 1（并行）** | **T2** | 实现 `crates/paddesk-display`：`VirtualDisplayBackend` Trait、`VddBackend`（对接 `\\.\pipe\MTTVirtualDisplayPipe`、`vdd_settings.xml`、Win32 `SetDisplayConfig` 设置 `1920×1200`/`2880×1800` 扩展屏、崩溃锁文件 `active_session.lock` 与自动回收）+ `PhysicalMirrorBackend` + 冒烟工具 `vdd-smoke`。 | Codex | `gpt-6.2-sol` / `high` | `new-child` (`vdd-display`) | 编译零 warning；单元测试通过；`vdd-smoke` 在本机实测可探测 VDD、切换 16:10 扩展屏并安全回收不留幽灵屏。 |
| **Wave 1（并行）** | **T3** | 实现 `crates/paddesk-capture`（DXGI Desktop Duplication 零拷贝 `ID3D11Texture2D`、Dirty Rects、光标形状哈希与坐标提取、`ACCESS_LOST` 自动重建、180ms 静止锐化触发）与 `crates/paddesk-codec`（`ID3D11VideoProcessor` BT.709 BGRA→NV12、WMF Intel QSV MFT `IMFDXGIDeviceManager` 零拷贝 HEVC/H.264 编码、Annex-B 参数集前置）+ 微基准工具 `qsv-bench`。 | Codex | `gpt-6.2-sol` / `high` | `new-child` (`capture-codec`) | `cargo test` 通过；`qsv-bench` 在本机 Intel 集显实测零拷贝抓屏+编码：`1920×1200@60` 与 `2880×1800@60` 单帧编码 P50 ≤ 5–6ms，CPU ≤ 5%–8%，输出可解码的裸码流校验通过。 |
| **Wave 1（并行）** | **T4** | 实现 `crates/paddesk-transport`：`Transport` Trait、QUIC `quinn`（Ed25519 自签证书 + TOFU 指纹校验、Control/Cursor/Input 多流 + ≤1200B Video Datagram）、`reed-solomon-simd` 动态 FEC 分组编解码、mDNS (`_paddesk._udp.local.`) 服务发现，并预留 `UsbTransport` Trait 接口。 | Codex | `gpt-6.2-sol` / `high` | `new-child` (`transport-quic`) | `cargo test -p paddesk-transport` 全部通过（含本地环回 QUIC 握手、模拟 5%/10% 丢包下 FEC 还原、超限触发 PLI 与 100Mbps+ 吞吐测试）。 |
| **Wave 2** | **T5** | 合并 Wave 1 成果后，实现：<br>1. `crates/paddesk-input`（多屏负坐标映射、`CreateSyntheticPointerDevice` + `InjectSyntheticPointerInput` 10 槽位触控状态机、`SendInput` 及断连释放防卡键）；<br>2. `crates/paddesk-host`（采集编码线程 + 高优输入线程 + Tokio 会话状态机 + 8 秒断连回收）；<br>3. `crates/paddesk-client-core`（重组/FEC/丢旧保新/光标缓存/HUD 统计）；<br>4. `crates/paddesk-client-desktop`（WMF 硬解 + `wgpu`/D3D11 NV12 着色器渲染 + 本地光标叠加 + `--benchmark` CSV 延迟输出）。 | Codex | `gpt-6.2-sol` / `high` | `current` | `cargo build --workspace` & `cargo test --workspace` 退出码为 0；本机启动 Host + Desktop Client 完成端到端环回串流、光标分离显示、输入注入与 8 秒断连自动回收验证。 |
| **Wave 3** | **T6** | 独立 Code Review（**强制新会话**）：重点审查 Win32 COM/`unsafe` 内存与句柄生命周期、D3D11 纹理释放防泄漏、多线程竞态与关停清理、负坐标/触控状态机边界及协议反序列化鲁棒性。 | Codex | `gpt-6.2-sol` / `high` | `current`（只读审查） | 输出分层 Review 报告；所有 High/Medium 缺陷修复并重跑测试通过。 |
| **Wave 3** | **T7** | 汇总 Git Diff、全量构建/测试退出码与本机 Intel 集显实测数据（延迟拆解、CPU、HEVC vs H.264、画质对比），产出 `docs/phase0-benchmark.md`。 | Antigravity | `gemini-4-neon` / `high` | `current` | `docs/phase0-benchmark.md` 落盘，所有 Phase 0 目标指标有客观命令与数据佐证。 |

---

## 3. 风险控管与前置确认

- **并行隔离**：Wave 1 三个子任务分别在不同 crate 目录开发，并通过 `--worktree new-child` 完全隔离，合并后再进入 Wave 2，杜绝同一工作区并发写冲突。
- **HEVC 实测探测**：T3 的 `qsv-bench` 将自动探测你本机 Intel 核显对 WMF HEVC 与 H.264 MFT 的实际支持情况，第一时间确认是否需要安装 Windows HEVC 视频扩展。
- **Phase 1 衔接**：你的小米 Pad 6 Pro（`882a0935 / liuqin`）已通过 ADB 识别在线；Phase 0 跑通 Windows 零拷贝引擎后，Phase 1 可无缝进入 `paddesk-transport`（`nusb` USB 直连）+ `paddesk-client-ffi`（UniFFI）+ `apps/android` 开发。
