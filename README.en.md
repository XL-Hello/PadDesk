<div align="center">
  <img src="assets/icons/DualScreen.png" alt="PadDesk Logo" width="88" height="88" />
  <h1>PadDesk</h1>
  <p><strong>Turn your tablet into an ultra-low-latency, high-refresh-rate second display for Windows</strong></p>
  <p>
    <img src="https://img.shields.io/badge/Engine-Rust-0f766e?style=flat-square" alt="Rust Engine" />
    <img src="https://img.shields.io/badge/Host-Windows%2010%20%2F%2011-183c3d?style=flat-square" alt="Windows Host" />
    <img src="https://img.shields.io/badge/Client-Android%20ARM64-183c3d?style=flat-square" alt="Android Client" />
    <img src="https://img.shields.io/badge/Link-USB%20%26%20LAN-55efd0?style=flat-square&logoColor=062526" alt="USB and LAN" />
    <img src="https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-235653?style=flat-square" alt="Dual License" />
  </p>
  <p>
    <a href="README.md">简体中文</a> · <strong>English</strong>
  </p>
</div>

---

**PadDesk** is an open-source virtual display and remote interaction app built for everyday productivity and dual-screen workflows. Powered by a **Rust** capture, hardware-encoding, and low-latency streaming engine, it extends your Windows desktop to an Android tablet over **USB** or **LAN (Wi-Fi)** with crisp office text, responsive touch/cursor control, and minimal system overhead.

## Screenshots

### Windows Host Dashboard

Frameless Mint Cyan control panel to manage online devices, configure per-device display presets, monitor live streaming telemetry, and jump straight into Windows Display Settings:

<p align="center">
  <img src="assets/screenshots/windows-host.png" alt="PadDesk Windows Host Dashboard" width="860" />
</p>

### Android Tablet Client

Clean standby home screen that reports native resolution, refresh-rate ceiling, and hardware decoder support automatically, with USB plug-and-play, LAN discovery, and offline QR code check-in:

<p align="center">
  <img src="assets/screenshots/android-client.png" alt="PadDesk Android Tablet Client" width="860" />
</p>

---

## Highlights

- **Ultra-Responsive Interaction**
  Video frames and touch, mouse, keyboard, and cursor updates travel on isolated lanes. Hardware cursors are rendered independently so scrolling, typing, and pointing feel close to a native monitor.
- **Sharp High-DPI Text for Productivity**
  Unlocks full native tablet resolutions (such as 16:10 `2880 × 1800`) and hardware HEVC / H.264 pipelines with no artificial LAN resolution or bitrate caps.
- **Host-Driven Control & Live Reconfiguration**
  Configure resolution, refresh rate, codec, and target bitrate centrally on Windows within each client's hardware limits. Apply new settings on the fly without dropping your active session.
- **Dual-Mode Connectivity (USB + LAN)**
  - **USB**: Direct wired link with stable bandwidth and zero Wi-Fi interference;
  - **LAN**: Automatic local discovery plus built-in **QR code check-in** and manual `IP:port` fallback when router broadcast is restricted.
- **Zero-Clutter Full-Screen Controls**
  On the tablet, stream controls collapse into a slim edge-docked handle that fades out after 3 seconds of idle time, drags freely along screen edges, and remembers its dock position. The bottom diagnostic HUD is fully touch-through.
- **Portable & Safe Display Lifecycle**
  Single portable Windows executable with bundled one-click signed virtual display driver installation. Closing the window unloads the UI to stay lightweight in the system tray, and disconnecting automatically reclaims the virtual display so Windows restores your open apps to the primary monitor.

---

## Comparison with Alternatives

Here is an objective overview comparing PadDesk with popular virtual display and streaming tools from an everyday productivity perspective:

| Dimension | **PadDesk (This Project)** | **spacedesk** | **SuperDisplay** | **Sunshine + Moonlight** |
| --- | --- | --- | --- | --- |
| **Primary Focus** | Open-source low-latency productivity second screen | General multi-platform virtual display | Android wired second screen & drawing tablet | High-performance remote desktop & game streaming |
| **License & Pricing** | Fully open-source & free (MIT / Apache-2.0) | Closed-source, freemium with licensing prompts | Closed-source, paid | Open-source & free |
| **Core Pipeline** | Rust + zero-copy DXGI / WMF hardware encoding | Closed-source C++ driver & engine | Closed-source driver & engine | C++ with multi-vendor hardware encoders |
| **Connectivity** | USB + LAN (with offline QR check-in fallback) | LAN / USB | USB-first (Wi-Fi secondary) | LAN & Internet / WAN |
| **Display & Quality Control** | Host-driven per-device resolution/Hz/codec/bitrate with live mid-session apply | Simplified presets, limited bitrate/codec tuning | Adjustable resolution/Hz, tuned for pen input | Rich bitrate/codec controls, primarily single-screen |
| **Virtual Display Lifecycle** | Bundled silent open-source VDD install + automatic display reclaim on disconnect | Built-in virtual display driver | Built-in virtual display driver | Requires separate virtual display & display-switch setup |
| **Platform Coverage** | Windows Host + Android / Windows clients | Very broad (iOS / Android / Windows / Web) | Windows Host + Android client | Very broad (Win / macOS / Linux / iOS / Android) |
| **Stylus Pressure / Audio** | Planned (currently focused on dual-screen productivity, mouse/keyboard & touch) | Basic touch / audio supported | **Standout**: mature pressure, tilt & palm rejection | **Standout**: low-latency audio & gamepad support |

### When to Choose PadDesk vs. Alternatives

- **Choose PadDesk** if you use **Windows + an Android tablet** for **coding, reading, and office dual-screen workflows**, and want a free, open-source, portable app with host-side quality control, live reconfiguration, no artificial LAN caps, and clutter-free full-screen touch controls.
- **Consider Alternatives** if you need:
  - **iPad / iOS** or browser-based displays → **spacedesk**;
  - **Pressure- and tilt-sensitive stylus drawing** today → **SuperDisplay**;
  - **Internet / WAN remote gaming with audio & gamepads** → **Sunshine + Moonlight**.

---

## System Requirements

| Component | Requirements | Notes |
| --- | --- | --- |
| **Windows Host** | Windows 10 / 11 (x64) | Intel iGPU or GPU with hardware video encoding recommended; includes signed open-source virtual display driver (no TestSigning required) |
| **Android Client** | Android 12+ (ARM64) | Landscape tablet recommended (tested on Xiaomi Pad 6 Pro at `2880 × 1800 @ 144 Hz`, `HEVC / H.264`) |
| **Connection** | USB cable or shared LAN / Wi-Fi | USB mode requires enabling "USB debugging" on Android; 5 GHz Wi-Fi recommended for wireless use |

---

## Quick Start in 3 Steps

### 1. Install the Virtual Display Driver (First Time Only)
1. Launch portable `PadDesk-Host.exe` and open the **Driver & Service** tab on the left sidebar.
2. Click **Silent Install Driver**, approve the Windows UAC prompt, and wait for the status badge to show **Ready**.

### 2. Enable Standby on Your Tablet & Connect
1. Install and open **PadDesk** on your Android tablet, and make sure **Standby** is turned on.
2. On Windows, click **Start Service** in the top title bar:
   - **Over USB**: Plug the tablet into your PC; it appears automatically under **Online Devices** with a `USB` badge.
   - **Over LAN**: Connect both devices to the same Wi-Fi network; it appears with a `LAN` badge. If your router blocks discovery, open **QR & Pairing** on Windows and scan the QR code from the tablet.
3. Select the device, pick your preferred resolution, refresh rate, codec, and bitrate under **Display & Quality**, and click **Connect**.
4. For the first LAN connection, verify the 6-digit pairing code and approve on the tablet. Subsequent connections reconnect silently.

### 3. Arrange Displays in Windows
Once connected, click **Open Display Settings** inside the **Live Stream Status** panel to jump directly to Windows *System → Display*, where you can drag the virtual screen to match your desk layout and adjust DPI scaling.

---

## Tablet Gestures & Controls

| Gesture / Control | Action |
| --- | --- |
| **Tap the edge-docked Mint handle** | Expand or collapse the compact toolbar (Return Home while keeping session alive, Disconnect, Touchpad mode, HUD toggle, and shortcuts) |
| **Drag the edge handle** | Reposition vertically and snap to the left or right screen edge (position is persisted) |
| **Three-finger tap** | Toggle the bottom touch-through performance HUD (FPS / RTT / Decode / Bitrate / Packet Loss) |
| **System Back gesture** | Dismisses the expanded toolbar first; returns to Home while keeping the stream connected when collapsed |
| **Direct Touch / Touchpad mode** | Direct multi-touch by default; switch to relative trackpad mode anytime alongside `Esc / Ctrl / Alt / Win / Tab` modifiers |

---

## FAQ

<details>
<summary><strong>Q: My tablet is not discovered automatically over Wi-Fi.</strong></summary>

Some routers or office networks block local multicast/broadcast traffic. Open **QR & Pairing** on Windows, select your active LAN IPv4 address, and scan the QR code (or enter `IP:port` manually) on the tablet to check in directly.

</details>

<details>
<summary><strong>Q: Why does PadDesk show USB 2 instead of USB 3 when using a USB-C cable?</strong></summary>

Check that your cable supports USB 3.x SuperSpeed data lines (many charging cables only carry USB 2.0 wires), try flipping a USB-C connector, and ensure the tablet's USB mode is not limited to low-speed charging. PadDesk reports the actual link speed negotiated by Windows.

</details>

<details>
<summary><strong>Q: Will my windows stay stranded on the virtual monitor after disconnecting?</strong></summary>

No. PadDesk automatically reclaims the virtual display after disconnecting so Windows moves open windows back to your primary screen. You can also click **Disconnect & Reclaim** or use the tray menu **Disconnect & Reclaim Virtual Display** at any time.

</details>

<details>
<summary><strong>Q: Why does PadDesk Host stay running after closing the window?</strong></summary>

Closing the main window unloads the WebView UI to save memory while keeping your display service active in the system tray. Left-click the tray icon to reopen the panel, or right-click and choose **Quit PadDesk** to stop everything cleanly.

</details>

---

## Development & Contributing

Looking to build from source, explore the Rust workspace architecture, or contribute? See the developer documentation:

- Engineering guidelines, workspace layout, build commands & Git commit conventions: [AGENTS.md](AGENTS.md)
- Design docs & benchmarks: [Requirements](docs/design/requirements-research.md) · [Architecture & Protocol](docs/design/architecture-and-protocol.md) · [UI Guide](docs/design/ui-guide.md) · [Phase 0 Benchmark](docs/reports/phase0-benchmark.md)

---

## License & Acknowledgments

- Dual-licensed under [MIT](LICENSE-MIT) and [Apache-2.0](LICENSE-APACHE).
- Virtual display support integrates the open-source [VirtualDrivers/Virtual-Display-Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) project (MIT License). See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for complete third-party license notices.
