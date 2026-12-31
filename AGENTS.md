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

## 2. Hard Architectural Invariants (DO NOT VIOLATE)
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

## 3. Coding & Verification Standards
- Rust Edition 2021/2024 (workspace toolchain `rustc 1.100.1`), `cargo fmt`, zero compiler warnings on modified crates (`cargo clippy` clean where practical).
- Every `unsafe` block (Win32 COM / DXGI / D3D11 / SetupAPI / Pointer Injection) MUST have a concise `// SAFETY:` comment explaining pointer validity, lifetime, and thread-safety invariants.
- All COM/Win32 resources must be properly released via RAII wrappers or `windows-rs` smart COM types; verify no handle/texture leaks in loops.
- Never silently downgrade tests or mock away failure conditions to pass CI.
