<div align="center">
  <img src="assets/icons/DualScreen.png" alt="PadDesk Logo" width="88" height="88" />
  <h1>PadDesk</h1>
  <p><strong>把你的平板变成 Windows 超低延迟、高刷清晰的第二块屏幕</strong></p>
  <p>
    <img src="https://img.shields.io/badge/Engine-Rust-0f766e?style=flat-square" alt="Rust Engine" />
    <img src="https://img.shields.io/badge/Host-Windows%2010%20%2F%2011-183c3d?style=flat-square" alt="Windows Host" />
    <img src="https://img.shields.io/badge/Client-Android%20ARM64-183c3d?style=flat-square" alt="Android Client" />
    <img src="https://img.shields.io/badge/Link-USB%20%26%20LAN-55efd0?style=flat-square&logoColor=062526" alt="USB and LAN" />
    <img src="https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-235653?style=flat-square" alt="Dual License" />
  </p>
  <p>
    <strong>简体中文</strong> · <a href="README.en.md">English</a>
  </p>
</div>

---

**PadDesk** 是一款面向日常办公、代码编写与多屏扩展场景的开源虚拟显示器软件。使用 **Rust** 重写底层采集、硬件编解码与低延迟传输引擎，支持通过 **USB 数据线直连** 或 **局域网（Wi-Fi）**，将 Android 平板扩展为 Windows 电脑的高分高刷副屏，兼具文字锐利度、跟手操控与低资源占用。

## 界面预览

### Windows 宿主端控制面板

无边框薄荷青控制台，统一管理在线设备、按设备保存画质预设、查看实时帧率与延迟，并支持一键打开 Windows 系统屏幕设置：

<p align="center">
  <img src="assets/screenshots/windows-host.png" alt="PadDesk Windows 宿主端控制面板" width="860" />
</p>

### Android 平板端主界面

极简待命页，自动上报屏幕原生分辨率、最高刷新率与硬件解码能力，支持局域网自动发现、USB 即插即连与二维码扫码报到：

<p align="center">
  <img src="assets/screenshots/android-client.png" alt="PadDesk Android 平板客户端主界面" width="860" />
</p>

---

## 核心体验

- **跟手顺滑，拒绝拖影与卡顿**
  视频画面与触控、鼠标、键盘、光标彻底分道传输，光标独立渲染，高刷平板可流畅跑至原生高刷新率。
- **高分清晰，专为办公文字打磨**
  完整释放平板高分辨率（如 16:10 的 `2880 × 1800`）与 HEVC / H.264 硬件编解码，代码、表格和文档边缘清晰锐利，不设人为局域网画质上限。
- **电脑端一站式掌控，会话中热切换**
  平板端打开待命即可，分辨率、刷新率、编码格式与码率全部在 Windows 端统一配置；修改参数后点击 **「应用新设置」** 即可无缝热生效，无需断开重连。
- **USB 直连 + Wi-Fi 无线双模**
  - **USB 模式**：插线即用，不依赖局域网质量，抗干扰且低延迟；
  - **局域网模式**：自动发现同网段设备，同时内置 **扫码报到** 与手动输入地址兜底，复杂路由器环境也能连上。
- **防遮挡串流操控体验**
  串流全屏时，工具栏收起为屏幕边缘的极窄薄荷青把手，3 秒无操作自动半透明隐身，可自由拖动并记住停靠位置；性能诊断 HUD 位于底部居中且支持完全触摸穿透。
- **免安装绿色轻巧，安全防丢窗口**
  Windows 端为绿色便携单文件，内置开源虚拟显示驱动一键静默安装；关闭窗口自动释放界面内存并驻留托盘，断开或退出时自动回收虚拟屏，窗口安全归位主屏。

---

## 同类软件对比

市面上已有不少成熟的副屏或串流工具，下表从日常办公副屏的使用视角做客观对比，帮助你判断 PadDesk 是否适合自己的场景：

| 对比维度 | **PadDesk（本项目）** | **spacedesk** | **SuperDisplay** | **Sunshine + Moonlight** |
| --- | --- | --- | --- | --- |
| **定位** | 开源低延迟办公虚拟副屏 | 通用无线/有线多屏扩展 | Android 专业有线副屏/数位板 | 通用高性能远程桌面/游戏串流 |
| **开源与费用** | 完全开源免费（MIT / Apache-2.0） | 闭源，个人免费版存在限制与弹窗 | 闭源买断付费 | 开源免费 |
| **核心引擎** | Rust + DXGI/WMF 零拷贝硬编 | C++ 闭源驱动与引擎 | 闭源驱动与引擎 | C++ / 多后端硬编 |
| **连接方式** | USB 直连 + 局域网（含扫码兜底） | LAN / USB | 主打 USB（Wi-Fi 为辅） | 局域网 / 公网跨网 |
| **画质与参数自由度** | 宿主机按设备自由配分辨率/高刷/编码/码率，支持会话内热切换 | 参数较简化，精细码率与编码控制有限 | 分辨率/帧率可调，侧重笔绘流畅度 | 码率与编码可调极强，但偏单屏镜像 |
| **虚拟副屏一体化** | 内置开源 VDD 静默安装 + 断连自动回收虚拟屏 | 自带虚拟显示驱动，开箱即用 | 自带虚拟显示驱动，开箱即用 | 需自行配合第三方虚拟屏与切换脚本 |
| **平台覆盖** | Windows 宿主机 + Android / Windows 客户端 | 极广（iOS / Android / Windows / Web） | Windows 宿主机 + Android 客户端 | 极广（Win / macOS / Linux / iOS / Android） |
| **手写笔压感 / 音频** | 规划中（当前聚焦办公双屏、键鼠与多点触控） | 基础触控 / 支持音频 | **强项**：压感、倾斜与防误触非常成熟 | 强项：低延迟音频与游戏手柄 |

### 什么时候选 PadDesk，什么时候选其他工具？

- **更适合选择 PadDesk**：你是 **Windows + Android 平板** 用户，主打 **办公双屏 / 写代码 / 看文档**，希望完全开源免费、免安装、无局域网画质硬上限、电脑端统一控画质并随时热切换，且在意系统资源占用与防遮挡触控体验。
- **更适合选择其他工具**：
  - 需要 **iPad / iOS** 或浏览器作为副屏 → 优先考虑 **spacedesk**；
  - 重度依赖 **手写笔压感/倾斜绘画** → 现阶段优先考虑 **SuperDisplay**；
  - 需要 **公网异地串流或高帧率手柄游戏** → 优先考虑 **Sunshine + Moonlight**。

---

## 适用环境

| 端侧 | 系统与设备要求 | 说明 |
| --- | --- | --- |
| **Windows 宿主机** | Windows 10 / 11 (x64) | 推荐 Intel 核显或支持硬件视频编码的显卡；内置已签名开源虚拟屏驱动，无需开启系统测试模式 |
| **Android 客户端** | Android 12+ (ARM64) | 推荐平板横屏使用（实测机型：Xiaomi Pad 6 Pro，支持 `2880 × 1800 @ 144 Hz`、`HEVC / H.264`） |
| **连接方式** | USB 数据线 或 同一局域网 Wi-Fi | USB 模式需在平板开发者选项中开启「USB 调试」；无线模式推荐使用 5 GHz Wi-Fi |

---

## 三步快速上手

### 1. 安装虚拟显示驱动（仅首次）
1. 运行免安装版 `PadDesk-Host.exe`，切换到左侧 **「驱动与服务」** 页面。
2. 点击 **「静默安装驱动」** 并允许 Windows 管理员（UAC）授权，等待状态变为 **「✓ 已就绪」**。

### 2. 开启平板待命并建立连接
1. 在平板安装并打开 **PadDesk 副屏**，确认 **「副屏待命」** 开关处于开启状态。
2. 回到 Windows 端，点击右上角 **「启动服务」**：
   - **USB 连接**：用数据线将平板连接电脑，左侧 **「在线设备」** 会自动出现带 `USB` 标签的设备；
   - **局域网连接**：确保电脑与平板处于同一 Wi-Fi，左侧会自动出现带 `LAN` 标签的设备（如路由器屏蔽发现，可在电脑端 **「扫码与配对」** 展示二维码，用平板点击 **「扫码报到」**）。
3. 选中设备，在右侧 **「显示与画质」** 中选择期望的分辨率、刷新率、编码与码率，点击 **「连接设备」**。
4. 首次通过局域网连接时，核对 6 位配对码并在平板端点击确认；信任后下次连接将自动静默通过。

### 3. 调整副屏位置与缩放
连接成功后，点击 **「实时串流状态」** 面板底部的 **「打开屏幕设置」**，即可直接跳转 Windows「系统 → 屏幕」，自由拖拽调整副屏在主屏的左/右/上/下方位及缩放比例。

---

## 平板端常用手势与操作

| 操作 | 效果 |
| --- | --- |
| **轻点屏幕边缘薄荷青把手** | 展开/收起紧凑悬浮工具面板（返回主页保活、断开、触控板切换、HUD 开关与快捷键） |
| **按住边缘把手拖动** | 自由调整把手高度并自动吸附至左/右边缘，自动记住停靠位置 |
| **三指轻点屏幕** | 快速开启 / 关闭底部触摸穿透性能 HUD（FPS / 延迟 / 解码 / 码率 / 丢包） |
| **系统返回手势** | 面板展开时先收起面板；面板收起时返回主页并保持后台连接不断开 |
| **触控 / 触控板模式** | 默认手指直触操控；在悬浮面板可随时切换为相对移动触控板模式，配合 `Esc / Ctrl / Alt / Win / Tab` 快捷键 |

---

## 常见问题（FAQ）

<details>
<summary><strong>Q：局域网里电脑端没有自动搜到平板怎么办？</strong></summary>

部分企业网或路由器会开启 AP 隔离或拦截局域网广播。请在 Windows 端切换到 **「扫码与配对」**，选择当前局域网 IPv4 地址，然后用平板端点击 **「扫码报到」** 或手动输入 `IP:端口` 完成一次报到即可。

</details>

<details>
<summary><strong>Q：插了数据线，为什么电脑端显示 USB 2 而不是 USB 3？</strong></summary>

请检查：① 使用的线缆是否为支持数据传输的 USB 3.x 线（常见快充线仅含 USB 2.0 线芯）；② C-to-C 线可尝试翻转插头重新插拔；③ 确认平板通知栏中的 USB 用途未限制在低速模式。PadDesk 会如实显示操作系统实际协商出的 USB 链路速度。

</details>

<details>
<summary><strong>Q：断开连接或异常退出后，电脑上的窗口卡在副屏拖不回来怎么办？</strong></summary>

PadDesk 默认在断开宽限期结束后自动回收虚拟显示器，Windows 会将副屏上的窗口自动移回主屏；你也可以随时在 Windows 端点击 **「断开并回收」**，或右键系统托盘图标选择 **「断开并回收虚拟屏」** 立即恢复单屏。

</details>

<details>
<summary><strong>Q：为什么 Windows 宿主端关闭窗口后还在运行？</strong></summary>

为了在日常办公时保持极低资源占用，点击右上角关闭按钮会销毁前台界面窗口并最小化到系统托盘继续提供副屏服务。左键单击托盘图标可随时恢复控制面板；如需彻底退出，请右键托盘图标选择 **「退出 PadDesk」**。

</details>

---

## 开发与参与贡献

如果你希望从源码编译 PadDesk、查看 Rust 核心引擎与跨端架构，或参与代码贡献，请先阅读工程开发指南：

- 工程架构、目录结构、编译命令与 Git Commit 规范：[AGENTS.md](AGENTS.md)
- 设计文档与基准报告：[需求调研](docs/design/requirements-research.md) · [系统架构与协议](docs/design/architecture-and-protocol.md) · [薄荷青 UI 规范](docs/design/ui-guide.md) · [Phase 0 实测报告](docs/reports/phase0-benchmark.md)

---

## 开源协议与致谢

- 本项目基于 [MIT](LICENSE-MIT) 与 [Apache-2.0](LICENSE-APACHE) 双协议开源。
- 虚拟显示驱动集成自开源项目 [VirtualDrivers/Virtual-Display-Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver)（MIT License），完整的第三方开源许可与版权声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
