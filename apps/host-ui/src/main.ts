import { invoke, isTauri } from "@tauri-apps/api/core";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { create as createQr } from "qrcode";
import "./style.css";

type Codec = "hevc" | "h264";
type Preset = { width: number; height: number; hz: number; targetBitrateKbps: number };
type CodecTier = "discrete_gpu" | "integrated_gpu" | "cpu_software";
type CodecPolicy = {
  acceleration_priority: "gpu_first" | "cpu_hardware_first" | "software_only";
  codec_preference: "auto_hevc_first" | "h264_first";
  auto_fallback: boolean;
};
type CodecCapabilities = {
  adapters: { name: string; tier: CodecTier; codecs: Codec[] }[];
  softwareCodecs: Codec[];
};
type OperationControl = HTMLButtonElement | HTMLSelectElement | HTMLInputElement;
type Transport = { backend: "vdd" | "mirror"; enableLan: boolean; enableUsb: boolean };
type Device = {
  deviceKey: string; name: string; link: string; address: string | null;
  maxWidth: number; maxHeight: number; maxRefreshHz: number; supportedCodecs: Codec[];
  trusted: boolean; connected: boolean; statusNote: string | null;
};
type Client = Pick<Preset, "width" | "height" | "hz"> & {
  codec: Codec; encoderTier: CodecTier | null; encoderTierLabel: string | null;
  encoderName: string | null; encoderAdapter: string | null; encoderRateControl: string | null;
  zeroCopy: boolean | null; fallbackNotes: string[];
  name: string; link: string; fps: number; txFps: number; rttMs: number;
  bitrateKbps: number; targetBitrateKbps: number; abrBitrateKbps: number; txBitrateKbps: number;
  encodeP50Ms: number; decodeAvgMs: number; lossPermille: number; queueDepth: number;
};
type Pairing = { id: string; name: string; pin: string; outbound: boolean };
type Vdd = {
  available: boolean; rebootPending: boolean;
  installedVersion: string | null; supportedVersion: string | null;
  pipeConnected: boolean | null; pipeStatus: string | null; pipeGuidance: string | null;
  resolutionCount: number | null; detail: string | null;
};
type InstallStatus = "ready" | "rebootRequired" | "pendingPipe" | "cancelled" | "failed" | "inProgress";
type InstallResult = { status: InstallStatus; detail: string | null };
type PackageExport = { path: string; warning: string | null };
type DisplayPlacement = "auto" | "right" | "left" | "above" | "below";
type Snapshot = {
  sequence: number; running: boolean; installing: boolean; exiting: boolean;
  hostId: string | null; hostName: string; localIpv4Addresses: string[]; listenPort: number | null;
  discoveredDevices: Device[]; availableEncoders: Codec[]; devicePresets: Record<string, Preset>;
  codecPolicy: CodecPolicy; codecCapabilities: CodecCapabilities;
  connectedClient: Client | null; pairingRequest: Pairing | null;
  trustedDevices: string[]; settings: Preset & Transport;
  fileLoggingEnabled: boolean; logFilePath: string | null; displayPlacement: DisplayPlacement;
  vdd: Vdd;
  vddInstallResult: InstallResult | null; error: string | null;
};

function el<T extends HTMLElement = HTMLElement>(id: string): T {
  const element = document.getElementById(id);
  if (!element) throw new Error(`Missing element: ${id}`);
  return element as T;
}

const toggle = el<HTMLButtonElement>("toggle");
const retry = el<HTMLButtonElement>("retry");
const approve = el<HTMLButtonElement>("approve");
const reject = el<HTMLButtonElement>("reject");
const install = el<HTMLButtonElement>("install");
const installInteractive = el<HTMLButtonElement>("install-interactive");
const repairDriver = el<HTMLButtonElement>("repair-driver");
const exportDriver = el<HTMLButtonElement>("export-driver");
const refreshDriver = el<HTMLButtonElement>("refresh-driver");
let installFocus: HTMLButtonElement | undefined;
const address = el<HTMLSelectElement>("address");
const copy = el<HTMLButtonElement>("copy");
const resolution = el<HTMLSelectElement>("resolution");
const hz = el<HTMLSelectElement>("hz");
const bitrate = el<HTMLSelectElement>("bitrate");
const apply = el<HTMLButtonElement>("apply");
const disconnect = el<HTMLButtonElement>("disconnect");
const reclaim = el<HTMLButtonElement>("reclaim");
const recover = el<HTMLButtonElement>("recover");
const openDisplaySettings = el<HTMLButtonElement>("open-display-settings");
const displayPlacement = el<HTMLSelectElement>("display-placement");
let placementQueue = Promise.resolve();
let placementRevision = 0;
let placementPending = false;
const backend = el<HTMLSelectElement>("backend");
const enableUsb = el<HTMLInputElement>("enable-usb");
const enableLan = el<HTMLInputElement>("enable-lan");
const enableFileLogging = el<HTMLInputElement>("enable-file-logging");
const deviceList = el<HTMLUListElement>("device-list");
const trustList = el<HTMLUListElement>("trust-list");
const trustDialog = el<HTMLDialogElement>("revoke-dialog");
const acceleration = el<HTMLSelectElement>("acceleration-priority");
const codecPreference = el<HTMLSelectElement>("codec-preference");
const autoFallback = el<HTMLInputElement>("auto-fallback");
const codecFields = [acceleration, codecPreference, autoFallback];
const presetFields = [resolution, hz, bitrate];
const transportFields = [backend, enableUsb, enableLan];
const storageKey = "paddesk-host-transport";
const bitrateOptions = [15_000, 30_000, 50_000, 80_000, 100_000, 120_000];
const maxTargetBitrateKbps = 2_863_311;
const standardResolutions = [[2160, 1350], [1920, 1200], [1920, 1080]];
const codecNames: Record<Codec, string> = { hevc: "HEVC", h264: "H.264" };

let latest: Snapshot | undefined;
let selectedKey: string | undefined;
let pending: { button: OperationControl; label: string; deviceKey?: string } | undefined;
let listening = false;
let qrUri: string | null | undefined;
let deviceListKey = "";
let trustListKey = "";
let addressKey = "";
let revokeId: string | undefined;
const drafts = new Map<string, Preset>();
let storedTransport: Partial<Transport & Preset> = {};
const feedbackTimers = new Map<string, number>();

function setText(id: string, value: string | number) {
  const element = el(id);
  const text = String(value);
  if (element.textContent !== text) element.textContent = text;
}

function badge(id: string, text: string, state = "") {
  setText(id, text);
  el(id).className = state ? `badge ${state}` : "badge";
}

function feedback(id: string, message = "", error = false, temporary = false) {
  clearTimeout(feedbackTimers.get(id));
  feedbackTimers.delete(id);
  const element = el(id);
  element.hidden = !message;
  element.classList.toggle("error", error);
  element.classList.toggle("success", temporary && !error);
  setText(id, message);
  if (temporary) feedbackTimers.set(id, window.setTimeout(() => feedback(id), 4500));
}

function bindNavigation() {
  const navigation = document.querySelector<HTMLElement>(".navigation")!;
  const tabs = [...navigation.querySelectorAll<HTMLButtonElement>('[role="tab"]')];
  const narrow = window.matchMedia("(max-width: 799px)");
  const updateOrientation = () => navigation.setAttribute("aria-orientation", narrow.matches ? "horizontal" : "vertical");
  narrow.addEventListener("change", updateOrientation);
  updateOrientation();

  function activate(index: number) {
    tabs.forEach((tab, order) => {
      const active = order === index;
      tab.tabIndex = active ? 0 : -1;
      tab.setAttribute("aria-selected", String(active));
      el(tab.getAttribute("aria-controls")!).hidden = !active;
    });
  }

  tabs.forEach((tab, index) => {
    tab.addEventListener("click", () => activate(index));
    tab.addEventListener("keydown", (event) => {
      let next: number;
      switch (event.key) {
        case narrow.matches ? "ArrowLeft" : "ArrowUp":
          next = (index + tabs.length - 1) % tabs.length;
          break;
        case narrow.matches ? "ArrowRight" : "ArrowDown":
          next = (index + 1) % tabs.length;
          break;
        case "Home":
          next = 0;
          break;
        case "End":
          next = tabs.length - 1;
          break;
        default:
          return;
      }
      event.preventDefault();
      activate(next);
      tabs[next].focus();
    });
  });
}

function bindWindowControls() {
  if (!isTauri()) return;
  const panel = getCurrentWebviewWindow();
  const maximize = el<HTMLButtonElement>("window-maximize");
  const reportError = (error: unknown) => feedback("window-feedback", `! 窗口操作失败：${String(error)}`, true, true);
  let revision = 0;

  async function updateMaximizeButton() {
    const request = ++revision;
    const maximized = await panel.isMaximized();
    if (request !== revision) return;
    const label = maximized ? "还原" : "最大化";
    maximize.title = label;
    maximize.setAttribute("aria-label", label);
    el("maximize-icon").toggleAttribute("hidden", maximized);
    el("restore-icon").toggleAttribute("hidden", !maximized);
  }

  el<HTMLButtonElement>("window-minimize").onclick = () => void panel.minimize().catch(reportError);
  maximize.onclick = () => void panel.toggleMaximize().then(updateMaximizeButton).catch(reportError);
  el<HTMLButtonElement>("window-close").onclick = () => void panel.close().catch(reportError);
  window.addEventListener("resize", () => void updateMaximizeButton().catch(reportError));
  void updateMaximizeButton().catch(reportError);
}

function readTransport(): Transport {
  return {
    backend: backend.value === "mirror" ? "mirror" : "vdd",
    enableLan: enableLan.checked,
    enableUsb: enableUsb.checked,
  };
}

function fillTransport(transport: Partial<Transport>) {
  backend.value = transport.backend === "mirror" ? "mirror" : "vdd";
  enableLan.checked = transport.enableLan !== false;
  enableUsb.checked = transport.enableUsb !== false;
}

function resLabel(width: number, height: number) {
  return `${width} × ${height}`;
}

function capability(device: Device) {
  if (!device.maxWidth || !device.maxHeight || !device.maxRefreshHz) return "等待设备上报显示能力";
  const modes = `${resLabel(device.maxWidth, device.maxHeight)} · ${device.maxRefreshHz} Hz`;
  const codecs = device.supportedCodecs.map((value) => codecNames[value]).join(" / ");
  return codecs ? `${modes} · ${codecs}` : modes;
}

function selectedDevice(snapshot: Snapshot) {
  return snapshot.discoveredDevices.find((device) => device.deviceKey === selectedKey);
}

function hasCommonCodec(snapshot: Snapshot, device: Device) {
  return device.supportedCodecs.some((codec) => snapshot.availableEncoders.includes(codec));
}

function presetOptions(device: Device, snapshot: Snapshot) {
  // The engine accepts landscape, even-sized NV12 modes up to 3840 × 2160.
  const fits = (width: number, height: number) => width >= height && width >= 16 && height >= 16
    && width % 2 === 0 && height % 2 === 0
    && width <= Math.min(device.maxWidth, 3840) && height <= Math.min(device.maxHeight, 2160);
  const saved = Object.hasOwn(snapshot.devicePresets, device.deviceKey)
    ? snapshot.devicePresets[device.deviceKey] : undefined;
  const active = device.connected ? snapshot.connectedClient : null;
  const memory = { ...snapshot.settings };
  const validInt = (value: unknown, min: number, max: number, even = false): value is number =>
    typeof value === "number" && Number.isSafeInteger(value) && value >= min && value <= max
    && (!even || value % 2 === 0);
  if (validInt(storedTransport.width, 16, 3840, true)) memory.width = storedTransport.width;
  if (validInt(storedTransport.height, 16, 2160, true)) memory.height = storedTransport.height;
  if (validInt(storedTransport.hz, 1, 240)) memory.hz = storedTransport.hz;
  if (validInt(storedTransport.targetBitrateKbps, 1, maxTargetBitrateKbps)) {
    memory.targetBitrateKbps = storedTransport.targetBitrateKbps;
  }
  const base = saved ?? memory;
  const preferred = saved ?? active ?? base;
  const resolutions = new Map<string, string>();
  for (const [width, height] of [
    [device.maxWidth, device.maxHeight],
    ...standardResolutions,
    [preferred.width, preferred.height],
  ]) {
    if (fits(width, height)) resolutions.set(`${width}x${height}`, resLabel(width, height));
  }
  const maxHz = Math.min(device.maxRefreshHz, 240);
  const rates = [...new Set([60, 90, 120, 144, preferred.hz])]
    .filter((rate) => rate <= maxHz && rate > 0);
  if (!rates.length && maxHz > 0) rates.push(maxHz);
  rates.sort((a, b) => a - b);
  const bitrates = [...new Set([...bitrateOptions, base.targetBitrateKbps])].sort((a, b) => a - b);
  return { resolutions, rates, bitrates, base: { ...base, ...preferred } };
}

function presetFor(snapshot: Snapshot, device: Device, options = presetOptions(device, snapshot)): Preset | null {
  const { resolutions, rates, bitrates, base } = options;
  const dimensions = resolutions.keys().next().value;
  if (!dimensions || !rates.length || !bitrates.length) return null;
  const draft = drafts.get(device.deviceKey) ?? base;
  const value = `${draft.width}x${draft.height}`;
  const [width, height] = (resolutions.has(value) ? value : dimensions).split("x").map(Number);
  return {
    width, height,
    hz: rates.includes(draft.hz) ? draft.hz : rates[0],
    targetBitrateKbps: bitrates.includes(draft.targetBitrateKbps) ? draft.targetBitrateKbps : base.targetBitrateKbps,
  };
}

function readPreset(): Preset {
  const [width, height] = resolution.value.split("x").map(Number);
  return { width, height, hz: Number(hz.value), targetBitrateKbps: Number(bitrate.value) };
}

function optionsFor(select: HTMLSelectElement, entries: [string, string][], value: string) {
  const key = JSON.stringify(entries);
  if (select.dataset.options !== key) {
    select.replaceChildren(...entries.map(([option, label]) => new Option(label, option)));
    select.dataset.options = key;
  }
  if (select.value !== value) select.value = value;
}

function buttonState(button: HTMLButtonElement, label: string, disabled: boolean) {
  const working = pending?.button === button ? pending : undefined;
  const text = working?.label ?? label;
  if (button.textContent !== text) button.textContent = text;
  button.disabled = disabled || Boolean(working);
  if (working) button.setAttribute("aria-busy", "true");
  else button.removeAttribute("aria-busy");
}

function deviceRow(device: Device): HTMLLIElement {
  const row = document.createElement("li");
  const select = document.createElement("button");
  const headline = document.createElement("span");
  const name = document.createElement("span");
  const link = document.createElement("span");
  const status = document.createElement("span");
  const description = document.createElement("span");
  const action = document.createElement("button");
  row.className = "device-row";
  row.dataset.key = device.deviceKey;
  select.className = "device-select";
  headline.className = "device-topline";
  name.className = "device-name";
  name.textContent = device.name;
  link.className = "link-label";
  link.textContent = device.link;
  status.className = device.connected || device.trusted ? "badge success" : "badge";
  status.textContent = device.connected ? "✓ 已连接" : device.trusted ? "✓ 已信任" : "· 可配对";
  headline.append(name, link, status);
  description.className = "caption numeric";
  const ip = device.address?.match(/^([\d.]+)(?::\d+)?$/)?.[1];
  const note = device.statusNote === "unauthorized" ? "请在设备上授权 USB 调试"
    : device.statusNote === "Capabilities pending USB handshake" ? "请打开 PadDesk 客户端"
    : device.statusNote;
  description.textContent = [ip, capability(device), note].filter(Boolean).join(" · ");
  select.append(headline, description);
  select.onclick = () => selectDevice(device.deviceKey);
  action.className = "row-action";
  action.onclick = () => operateDevice(device.deviceKey, action, "device-feedback", false);
  row.append(select, action);
  return row;
}

function renderDevices(snapshot: Snapshot) {
  const devices = snapshot.discoveredDevices;
  const key = JSON.stringify(devices);
  let restoreFocus: HTMLButtonElement | undefined;
  if (deviceListKey !== key) {
    const focused = document.activeElement;
    const row = focused?.closest<HTMLLIElement>(".device-row");
    const next = devices.findIndex((device) => device.deviceKey === row?.dataset.key);
    deviceList.replaceChildren(...devices.map(deviceRow));
    if (row && next !== -1) {
      restoreFocus = deviceList.children[next].querySelectorAll("button")[focused === row.lastElementChild ? 1 : 0];
    }
    deviceListKey = key;
  }
  setText("device-count", `${devices.length} 台`);
  setText("nav-device-count", devices.length);
  el("nav-device-count").setAttribute("aria-label", `在线设备 ${devices.length} 台`);
  el("device-empty").hidden = devices.length > 0;
  setText("device-empty", snapshot.running
    ? "打开平板上的 PadDesk 待机页，或通过 USB 连接并授权调试。"
    : "启动服务后可查找 USB 和 LAN 设备。");
  [...deviceList.children].forEach((row, index) => {
    const device = devices[index];
    const [select, action] = row.querySelectorAll("button");
    const selected = device.deviceKey === selectedKey;
    row.classList.toggle("selected", selected);
    select.setAttribute("aria-pressed", String(selected));
    const label = pending?.deviceKey === device.deviceKey && !pending.button.isConnected
      ? pending.label : device.connected ? "断开" : snapshot.connectedClient ? "切换" : "连接";
    action.setAttribute("aria-label", `${label} ${device.name}`);
    buttonState(action, label, Boolean(pending || snapshot.pairingRequest
      || (!device.connected && (!hasCommonCodec(snapshot, device) || !presetFor(snapshot, device)))));
  });
  restoreFocus?.focus({ preventScroll: true });
}

function renderDetail(snapshot: Snapshot) {
  const device = selectedDevice(snapshot);
  el("detail-device").hidden = !device;
  el("detail-empty").hidden = Boolean(device);
  if (device) {
    const options = presetOptions(device, snapshot);
    const preset = presetFor(snapshot, device, options);
    setText("selected-name", device.name);
    setText("selected-caps", device.maxWidth ? `上限：${capability(device)}` : capability(device));
    optionsFor(resolution, [...options.resolutions], preset ? `${preset.width}x${preset.height}` : "");
    optionsFor(hz, options.rates.map((rate) => [String(rate), `${rate} Hz`]), String(preset?.hz ?? ""));
    optionsFor(bitrate, options.bitrates.map((value) => [String(value), `${value / 1000} Mbps`]), String(preset?.targetBitrateKbps ?? ""));
    for (const field of presetFields) field.disabled = Boolean(pending) || !preset;
    const commonCodec = hasCommonCodec(snapshot, device);
    const hint = !device.maxWidth ? "请打开设备上的 PadDesk 并等待能力上报。"
      : !commonCodec ? "主机与设备没有共同可用的视频编码。请在「驱动与服务 → 编解码与硬件加速」开启自动降档或检查策略。"
      : !preset ? "设备的显示参数超出主机编码范围。"
      : drafts.has(device.deviceKey) ? "设置尚未应用。"
      : device.connected ? "应用设置会更新当前连接。" : "";
    setText("preset-hint", hint);
    el("preset-hint").hidden = !hint;
    buttonState(apply, device.connected ? "应用新设置"
      : snapshot.connectedClient ? "切换到此设备" : "连接设备",
    Boolean(pending || snapshot.pairingRequest) || !preset || !commonCodec);
    reclaim.hidden = !device.connected;
    reclaim.disabled = Boolean(pending);
  }

  const client = snapshot.connectedClient;
  el("session").hidden = !client;
  el("stream-empty").hidden = Boolean(client);
  const clientName = client ? `${client.name} · ${client.link}` : "";
  setText("client-name", clientName);
  el("client-name").title = clientName;
  setText("live-resolution", client ? resLabel(client.width, client.height) : "—");
  setText("live-hz", client ? `${client.hz} Hz` : "—");
  const liveCodecEl = el("live-codec");
  const liveEncoderDetailEl = el("live-encoder-detail");
  const liveStreamDiagEl = el("live-stream-diagnostics");
  const liveAbrEl = el("live-abr-bitrate");
  if (client) {
    const tierPart = client.encoderTierLabel ? ` · ${client.encoderTierLabel}` : "";
    const fallbackPart = client.fallbackNotes.length > 0 ? "（已降档）" : "";
    setText("live-codec", `${codecNames[client.codec]}${tierPart}${fallbackPart}`);
    const modeLabel = client.zeroCopy === true
      ? "零拷贝"
      : client.encoderTier === "cpu_software"
        ? (client.fallbackNotes.length > 0 ? "软件兜底" : "软件模式")
        : client.zeroCopy === false
          ? "跨卡中转"
          : "";
    const details = [
      client.encoderName,
      client.encoderAdapter,
      modeLabel,
      client.encoderRateControl,
      client.fallbackNotes.length > 0 ? `降档原因：${client.fallbackNotes.join("；")}` : "",
    ].filter(Boolean).join(" · ");
    liveCodecEl.title = details || codecNames[client.codec];
    liveEncoderDetailEl.hidden = !details;
    setText("live-encoder-detail", details);

    const usb2CapKbps = 100_000;
    const effectiveCap = client.link === "usb2"
      ? Math.min(client.targetBitrateKbps, usb2CapKbps)
      : client.targetBitrateKbps;
    const abrThrottled = client.abrBitrateKbps < effectiveCap;
    setText("live-tx-bitrate", `${(client.txBitrateKbps / 1000).toFixed(1)} Mbps`);
    setText(
      "live-abr-bitrate",
      `${(client.abrBitrateKbps / 1000).toFixed(1)} / ${(effectiveCap / 1000).toFixed(0)} Mbps`,
    );
    liveAbrEl.classList.toggle("warning", abrThrottled);
    setText("live-latency", `${client.encodeP50Ms.toFixed(1)} / ${client.decodeAvgMs.toFixed(1)} ms`);
    const diagParts = [
      `编码帧率 ${client.txFps.toFixed(1)} FPS`,
      `丢包 ${(client.lossPermille / 10).toFixed(1)}%`,
      `解码队列 ${client.queueDepth}`,
      abrThrottled ? "ABR 限速中" : "",
      client.link === "usb2" && client.targetBitrateKbps > usb2CapKbps
        ? "USB 2.0 上限 100 Mbps（换用 USB 3.0 线缆可解除）"
        : "",
    ].filter(Boolean);
    liveStreamDiagEl.hidden = false;
    setText("live-stream-diagnostics", diagParts.join(" · "));
  } else {
    setText("live-codec", "—");
    liveCodecEl.title = "";
    liveEncoderDetailEl.hidden = true;
    setText("live-encoder-detail", "");
    setText("live-tx-bitrate", "—");
    setText("live-abr-bitrate", "—");
    liveAbrEl.classList.remove("warning");
    setText("live-latency", "—");
    liveStreamDiagEl.hidden = true;
    setText("live-stream-diagnostics", "");
  }
  setText("live-fps", client ? `${client.fps.toFixed(1)} FPS` : "—");
  setText("live-rtt", client ? `${client.rttMs.toFixed(1)} ms` : "—");
  setText("live-bitrate", client ? `${(client.bitrateKbps / 1000).toFixed(1)} Mbps` : "—");
  disconnect.hidden = !client;
  recover.hidden = !snapshot.running || Boolean(device?.connected);
  disconnect.disabled = recover.disabled = Boolean(pending) || Boolean(snapshot.pairingRequest);
}

function renderQr(uri: string | null) {
  if (qrUri === uri) return;
  qrUri = uri;
  const container = el("qr");
  container.classList.toggle("ready", Boolean(uri));
  if (!uri) {
    container.textContent = "暂无二维码";
    return;
  }
  const matrix = createQr(uri, { errorCorrectionLevel: "M" }).modules;
  const namespace = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(namespace, "svg");
  const path = document.createElementNS(namespace, "path");
  // Reserve the four-module quiet zone against the light background.
  svg.setAttribute("viewBox", `-4 -4 ${matrix.size + 8} ${matrix.size + 8}`);
  svg.setAttribute("shape-rendering", "crispEdges");
  svg.setAttribute("role", "img");
  svg.setAttribute("aria-label", "PadDesk 配对二维码");
  const modules: string[] = [];
  for (let y = 0; y < matrix.size; y++) {
    for (let x = 0; x < matrix.size; x++) {
      if (matrix.get(y, x)) modules.push(`M${x} ${y}h1v1h-1z`);
    }
  }
  path.setAttribute("d", modules.join(""));
  svg.append(path);
  container.replaceChildren(svg);
}

function renderLan(snapshot: Snapshot) {
  const online = snapshot.listenPort !== null;
  const addresses = online ? snapshot.localIpv4Addresses : [];
  const key = JSON.stringify([online, addresses]);
  if (key !== addressKey) {
    const preferred = address.value;
    address.replaceChildren(...addresses.map((ip) => new Option(ip, ip)));
    if (!addresses.length) address.add(new Option(online ? "暂无本机 IPv4" : "未监听", ""));
    if (addresses.includes(preferred)) address.value = preferred;
    addressKey = key;
  }
  address.disabled = !addresses.length;
  setText("port", snapshot.listenPort ?? "—");
  badge("lan-status", online ? "✓ 监听中" : "· 未监听", online ? "success" : "");
  setText("lan-hint", address.value ? "可扫码或在客户端手动输入 IPv4 和端口。"
    : online ? "请检查主机的局域网连接。" : "启用局域网并启动服务后可扫码。");
  renderQr(address.value && snapshot.hostId && snapshot.listenPort
    ? `paddesk://${address.value}:${snapshot.listenPort}?id=${snapshot.hostId}&name=${encodeURIComponent(snapshot.hostName)}`
    : null);
  copy.disabled = !qrUri;
}

function renderTrust(devices: string[]) {
  const key = JSON.stringify(devices);
  if (trustListKey !== key) {
    trustListKey = key;
    setText("trust-count", `${devices.length} 台`);
    el("trust-empty").hidden = devices.length !== 0;
    trustList.replaceChildren(...devices.map((id) => {
      const row = document.createElement("li");
      const identifier = document.createElement("code");
      const button = document.createElement("button");
      identifier.textContent = id.length > 24 ? `${id.slice(0, 12)}…${id.slice(-8)}` : id;
      identifier.title = id;
      button.textContent = "撤销信任";
      button.setAttribute("aria-label", `撤销设备 ${id} 的信任`);
      button.onclick = () => {
        revokeId = id;
        setText("revoke-id", id);
        trustDialog.showModal();
      };
      row.append(identifier, button);
      return row;
    }));
  }
  for (const button of trustList.querySelectorAll("button")) button.disabled = Boolean(pending);
}

function renderDriver(snapshot: Snapshot) {
  const vdd = snapshot.vdd;
  const result = snapshot.vddInstallResult;
  const rebootPending = vdd.rebootPending || result?.status === "rebootRequired";
  const ready = vdd.available && !rebootPending;
  setText("vdd-version", vdd.installedVersion ?? "—");
  setText("vdd-pipe", vdd.pipeStatus ?? "—");
  setText("vdd-resolutions", vdd.resolutionCount ?? "—");
  const status = rebootPending ? "! 需重启生效"
    : ready ? "✓ 已就绪" : vdd.pipeConnected ? "! 配置异常"
    : vdd.pipeGuidance ? "! 管道未就绪" : vdd.supportedVersion ? "· 未安装" : "· 待检测";
  const state = ready ? "success" : rebootPending || vdd.pipeConnected || vdd.pipeGuidance ? "warning" : "";
  badge("vdd-status", status, state);
  setText("summary-vdd", status);
  el("summary-vdd").className = state;
  setText("vdd-target", snapshot.running ? "停止服务后可安装或修复"
    : vdd.supportedVersion ? `安装版本 ${vdd.supportedVersion} · 需 UAC` : "需通过 Windows UAC");
  el("vdd-detail").hidden = !vdd.detail;
  setText("vdd-detail", vdd.detail ?? "");
  el("vdd-repair-guidance").hidden = !vdd.pipeGuidance;
  setText("vdd-repair-guidance", vdd.pipeGuidance ?? "");
  const installDisabled = Boolean(pending) || snapshot.running || snapshot.installing;
  buttonState(install, "静默安装驱动", installDisabled);
  buttonState(installInteractive, "交互式安装", installDisabled);
  buttonState(repairDriver, "重启并修复驱动", installDisabled);
  buttonState(exportDriver, "导出驱动包", Boolean(pending));
  buttonState(refreshDriver, "重新检测", Boolean(pending) || snapshot.installing);
  const labels: Record<InstallStatus, string> = {
    ready: "✓ 驱动已就绪",
    rebootRequired: "驱动需要重启后激活",
    pendingPipe: vdd.pipeConnected && !vdd.available
      ? "驱动配置无法读取。请检查 vdd_settings.xml 后重新检测。"
      : "驱动操作尚未完成，请查看详情后重新检测。",
    cancelled: "驱动操作已取消",
    failed: "驱动操作失败",
    inProgress: "正在处理驱动…",
  };
  const message = result && (result.status !== "ready" || ready)
    ? (result.status === "inProgress" ? result.detail ?? labels.inProgress
      : [labels[result.status], result.detail].filter(Boolean).join("\n"))
    : snapshot.installing ? labels.inProgress : "";
  feedback("vdd-install-feedback", message, result?.status === "failed");
  if (installFocus && !snapshot.installing && !pending) {
    if (document.activeElement === document.body && !installFocus.disabled && !installFocus.closest("[hidden]")) {
      installFocus.focus({ preventScroll: true });
    }
    installFocus = undefined;
  }
}

function renderPairing(request: Pairing | null) {
  el("pairing").hidden = !request;
  el("nav-pairing-pending").hidden = !request;
  if (!request) return;
  el("pair-actions").hidden = request.outbound;
  setText("pair-message", request.outbound
    ? `请在 ${request.name} 上确认授权，核对码：`
    : `${request.name} 请求配对。请核对设备上显示的 6 位配对码。`);
  setText("pair-pin", request.pin);
  approve.disabled = reject.disabled = Boolean(pending);
}

function renderCodecSettings(snapshot: Snapshot) {
  if (!codecFields.some((field) => field === pending?.button)) {
    acceleration.value = snapshot.codecPolicy.acceleration_priority;
    codecPreference.value = snapshot.codecPolicy.codec_preference;
    autoFallback.checked = snapshot.codecPolicy.auto_fallback;
  }
  for (const field of codecFields) field.disabled = Boolean(pending) || snapshot.running || snapshot.installing;
  setText("codec-hint", snapshot.running ? "停止服务后可修改。" : "修改后自动保存。");

  const labels = (codecs: Codec[]) => codecs.map((codec) => codecNames[codec]).join(" / ");
  const { adapters, softwareCodecs } = snapshot.codecCapabilities;
  for (const [tier, target] of [["discrete_gpu", "discrete-gpu"], ["integrated_gpu", "integrated-gpu"]] as const) {
    const detected = adapters
      .filter((adapter) => adapter.tier === tier)
      .map(({ name, codecs }) => [name, labels(codecs) || "无可用编码"].join(" · "));
    setText(target, detected.join("\n") || "未检测到");
  }
  setText("cpu-software", softwareCodecs.length ? "Windows Media Foundation · " + labels(softwareCodecs) : "未检测到");
  setText("codec-preview", "当前策略可用编码：" + (labels(snapshot.availableEncoders) || "无"));
}

function render(snapshot: Snapshot) {
  if (latest && snapshot.sequence < latest.sequence) return;
  latest = snapshot;
  if (!selectedDevice(snapshot) && (!selectedKey || selectedKey !== pending?.deviceKey)) {
    selectedKey = (snapshot.discoveredDevices.find((device) => device.connected)
      ?? snapshot.discoveredDevices[0])?.deviceKey;
  }
  setText("host-name", snapshot.hostName);
  el("host-name").title = snapshot.hostName;
  const serviceStatus = snapshot.running ? "✓ 运行中" : "· 已停止";
  badge("service-status", serviceStatus, snapshot.running ? "success" : "");
  setText("summary-service", serviceStatus);
  el("summary-service").classList.toggle("success", snapshot.running);
  toggle.classList.toggle("primary", !snapshot.running);
  buttonState(toggle, snapshot.running ? "停止服务" : "启动服务", Boolean(pending) || snapshot.installing);
  feedback("host-notice", snapshot.error ? `! ${snapshot.error}` : "", true);
  if (snapshot.running) fillTransport(snapshot.settings);
  if (!placementPending) displayPlacement.value = snapshot.displayPlacement;
  displayPlacement.disabled = snapshot.installing || snapshot.exiting;
  el("display-placement-hint").hidden = backend.value !== "mirror";
  for (const field of transportFields) field.disabled = Boolean(pending) || snapshot.running || snapshot.installing;
  setText("transport-hint", snapshot.running ? "停止服务后可修改连接方式和显示后端。" : "启动服务时使用以下设置。");
  if (pending?.button !== enableFileLogging) {
    enableFileLogging.checked = snapshot.fileLoggingEnabled;
  }
  enableFileLogging.disabled = Boolean(pending);
  setText(
    "logging-hint",
    snapshot.fileLoggingEnabled && snapshot.logFilePath
      ? `正在记录日志至：${snapshot.logFilePath}`
      : snapshot.logFilePath
        ? `开启后将输出日志至同级目录：${snapshot.logFilePath}`
        : "开启后将在程序同级目录输出 paddesk-host.log，便于排查画质与连接问题。",
  );
  renderCodecSettings(snapshot);
  renderPairing(snapshot.pairingRequest);
  renderDevices(snapshot);
  renderDetail(snapshot);
  renderLan(snapshot);
  renderDriver(snapshot);
  renderTrust(snapshot.trustedDevices);
}

function selectDevice(key: string) {
  if (!latest || selectedKey === key) return;
  const previous = selectedDevice(latest);
  selectedKey = key;
  if (previous && drafts.has(previous.deviceKey)) {
    feedback("device-feedback", `· ${previous.name} 的修改尚未应用，切回该设备可继续编辑。`);
  }
  feedback("detail-feedback");
  render(latest);
}

type Operation<T> = {
  command: string;
  button: OperationControl;
  label: string;
  region: string;
  args?: Record<string, unknown>;
  success?: string | ((result: T) => string);
  savedKey?: string;
};

async function refresh() {
  render(await invoke<Snapshot>("get_snapshot"));
  retry.hidden = true;
}

async function run<T = void>({ command, button, label, region, args, success, savedKey }: Operation<T>) {
  if (pending) return;
  feedback(region);
  pending = { button, label, deviceKey: savedKey };
  const hadFocus = document.activeElement === button;
  feedback("operation", label);
  if (latest) render(latest);
  try {
    const result = await invoke<T>(command, args);
    if (savedKey) drafts.delete(savedKey);
    if (success) {
      const message = typeof success === "function" ? success(result) : success;
      feedback(region, "✓ " + message, false, typeof success === "string");
    }
  } catch (error) {
    feedback(region, `! ${String(error)}`, true);
  } finally {
    let refreshError: unknown;
    try {
      await refresh();
    } catch (error) {
      refreshError = error;
    }
    pending = undefined;
    feedback("operation");
    if (latest) render(latest);
    if (refreshError !== undefined) {
      retry.hidden = false;
      feedback("host-notice", `! 读取状态失败：${String(refreshError)}`, true);
    }
    if (hadFocus && document.activeElement === document.body && !button.disabled) {
      button.focus({ preventScroll: true });
    }
  }
}

function operateDevice(key: string, button: HTMLButtonElement, region: string, detail: boolean) {
  if (!latest || pending) return;
  const device = latest.discoveredDevices.find((entry) => entry.deviceKey === key);
  if (!device) return;
  selectDevice(key);
  if (device.connected && !detail) {
    void run({ command: "disconnect_client", button, label: "断开中…", region, args: { reclaimNow: false } });
    return;
  }
  const preset = presetFor(latest, device);
  if (!preset || !hasCommonCodec(latest, device)) return;
  void run(device.connected
    ? { command: "apply_live_settings", button, label: "应用中…", region, args: { preset },
        success: "新设置已应用", savedKey: key }
    : { command: "connect_device", button, label: latest.connectedClient ? "切换中…" : "连接中…", region,
        args: { deviceKey: key, preset }, success: "设备已连接", savedKey: key });
}

for (const field of presetFields) {
  field.onchange = () => {
    if (!latest || !selectedKey) return;
    drafts.set(selectedKey, readPreset());
    feedback("detail-feedback");
    renderDetail(latest);
  };
}
for (const field of transportFields) {
  field.onchange = () => {
    el("display-placement-hint").hidden = backend.value !== "mirror";
    storedTransport = { ...storedTransport, ...readTransport() };
    try {
      localStorage.setItem(storageKey, JSON.stringify(storedTransport));
    } catch {
      // Keep the current settings available for this panel session.
    }
  };
}
enableFileLogging.onchange = () => {
  const enabled = enableFileLogging.checked;
  void run<string | null>({
    command: "set_file_logging",
    button: enableFileLogging,
    label: enabled ? "正在开启日志记录…" : "正在关闭日志记录…",
    region: "logging-feedback",
    args: { enabled },
    success: (path) => enabled
      ? `已开启日志记录：${path ?? "paddesk-host.log"}`
      : "已关闭日志记录",
  });
};
for (const field of codecFields) {
  field.onchange = () => {
    const policy: CodecPolicy = {
      acceleration_priority: acceleration.value as CodecPolicy["acceleration_priority"],
      codec_preference: codecPreference.value as CodecPolicy["codec_preference"],
      auto_fallback: autoFallback.checked,
    };
    void run({ command: "save_codec_policy", button: field, label: "保存编解码策略中…",
      region: "codec-feedback", args: { policy }, success: "编解码策略已保存" });
  };
}
toggle.onclick = () => {
  if (latest?.running) {
    void run({ command: "stop_service", button: toggle, label: "停止服务中…", region: "service-feedback" });
  } else {
    void run({ command: "start_service", button: toggle, label: "启动服务中…", region: "service-feedback",
      args: { config: readTransport() } });
  }
};
apply.onclick = () => { if (selectedKey) operateDevice(selectedKey, apply, "detail-feedback", true); };
address.onchange = () => { if (latest) renderLan(latest); };
copy.onclick = async () => {
  if (!qrUri) return;
  try {
    await navigator.clipboard.writeText(qrUri);
    feedback("lan-feedback", "✓ 已复制配对链接", false, true);
  } catch (error) {
    feedback("lan-feedback", `! 复制失败：${String(error)}。可使用上方地址和端口手动报到。`, true);
  }
};
disconnect.onclick = () => void run({ command: "disconnect_client", button: disconnect, label: "断开中…",
  region: "detail-feedback", args: { reclaimNow: false } });
for (const button of [reclaim, recover]) {
  button.onclick = () => void run({ command: "disconnect_client", button, label: "回收中…",
    region: "detail-feedback", args: { reclaimNow: true }, success: "虚拟屏已回收" });
}
for (const button of [install, installInteractive]) {
  button.onclick = () => {
    installFocus = document.activeElement === button ? button : undefined;
    void run({ command: "install_vdd_driver", button, label: "正在启动驱动安装…",
      region: "vdd-feedback", args: { interactive: button === installInteractive } });
  };
}
repairDriver.onclick = () => {
  installFocus = document.activeElement === repairDriver ? repairDriver : undefined;
  void run({ command: "repair_vdd_driver", button: repairDriver, label: "正在启动驱动修复…",
    region: "vdd-feedback" });
};
exportDriver.onclick = () => void run<PackageExport>({ command: "export_vdd_package", button: exportDriver,
  label: "正在导出驱动包…", region: "vdd-feedback",
  success: ({ path, warning }) => ["驱动包已导出至", path, warning].filter(Boolean).join("\n") });
refreshDriver.onclick = () => void run({ command: "refresh_vdd_diagnostics", button: refreshDriver,
  label: "正在检测驱动…", region: "vdd-feedback", success: "驱动状态已刷新" });
openDisplaySettings.onclick = async () => {
  feedback("stream-feedback");
  try {
    await invoke("open_display_settings");
  } catch (error) {
    feedback("stream-feedback", `! ${String(error)}`, true);
  }
};

displayPlacement.onchange = () => {
  const placement = displayPlacement.value as DisplayPlacement;
  const revision = ++placementRevision;
  placementPending = true;
  feedback("stream-feedback", "正在保存副屏位置…");
  placementQueue = placementQueue.then(async () => {
    try {
      await invoke("set_display_placement", { placement });
      if (revision === placementRevision) {
        feedback("stream-feedback", "✓ 副屏位置已保存", false, true);
      }
    } catch (error) {
      if (revision === placementRevision) {
        feedback("stream-feedback", `! ${String(error)}`, true);
      }
    } finally {
      if (revision === placementRevision) {
        placementPending = false;
        await refresh().catch(() => { if (latest) render(latest); });
      }
    }
  });
};

async function pairingDecision(accept: boolean) {
  const request = latest?.pairingRequest;
  if (!request || request.outbound) return;
  await run({ command: "approve_pairing", button: accept ? approve : reject,
    label: accept ? "允许配对中…" : "拒绝配对中…", region: "pair-feedback",
    args: { requestId: request.id, accept } });
}

approve.onclick = () => void pairingDecision(true);
reject.onclick = () => void pairingDecision(false);

trustDialog.onclose = () => {
  if (trustDialog.returnValue !== "revoke" || !revokeId) return;
  const button = el<HTMLButtonElement>("confirm-revoke");
  void run({ command: "revoke_trusted", button, label: "撤销中…", region: "trust-feedback",
    args: { deviceIdHex: revokeId }, success: "设备信任已撤销" });
};
trustDialog.oncancel = () => { trustDialog.returnValue = ""; };

async function initialize() {
  retry.hidden = true;
  try {
    if (!listening) {
      await getCurrentWebviewWindow().listen<Snapshot>("host-snapshot", ({ payload }) => render(payload));
      listening = true;
    }
    await refresh();
  } catch (error) {
    if (!latest) badge("service-status", "! 状态不可用", "error");
    feedback("host-notice", `! 无法读取宿主机状态：${String(error)}`, true);
    retry.hidden = false;
  }
}

try {
  const saved = localStorage.getItem(storageKey);
  if (saved) {
    const decoded: unknown = JSON.parse(saved);
    if (decoded && typeof decoded === "object" && !Array.isArray(decoded)) {
      storedTransport = decoded;
      fillTransport(storedTransport);
    }
  }
} catch {
  // Keep the HTML defaults if the stored transport settings are unavailable.
}
retry.onclick = () => void initialize();
bindNavigation();
bindWindowControls();
void initialize();
