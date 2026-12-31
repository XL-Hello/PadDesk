import { invoke, isTauri } from "@tauri-apps/api/core";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { create as createQr } from "qrcode";
import "./style.css";

type Codec = "hevc" | "h264";
type Preset = { width: number; height: number; hz: number; codec: Codec; targetBitrateKbps: number };
type Transport = { backend: "vdd" | "mirror"; enableLan: boolean; enableUsb: boolean };
type Device = {
  deviceKey: string; name: string; link: string; address: string | null;
  maxWidth: number; maxHeight: number; maxRefreshHz: number; supportedCodecs: Codec[];
  trusted: boolean; connected: boolean; statusNote: string | null;
};
type Client = Pick<Preset, "width" | "height" | "hz" | "codec"> & {
  name: string; link: string; fps: number; rttMs: number; bitrateKbps: number;
};
type Pairing = { id: string; name: string; pin: string; outbound: boolean };
type Vdd = {
  installedVersion: string | null; supportedVersion: string | null;
  pipeConnected: boolean | null; pipeStatus: string | null;
  resolutionCount: number | null; detail: string | null;
};
type Snapshot = {
  sequence: number; running: boolean; installing: boolean;
  hostId: string | null; hostName: string; localIpv4Addresses: string[]; listenPort: number | null;
  discoveredDevices: Device[]; availableEncoders: Codec[]; devicePresets: Record<string, Preset>;
  connectedClient: Client | null; pairingRequest: Pairing | null;
  trustedDevices: string[]; settings: Preset & Transport; vdd: Vdd; error: string | null;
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
const address = el<HTMLSelectElement>("address");
const copy = el<HTMLButtonElement>("copy");
const resolution = el<HTMLSelectElement>("resolution");
const hz = el<HTMLSelectElement>("hz");
const codec = el<HTMLSelectElement>("codec");
const bitrate = el<HTMLSelectElement>("bitrate");
const apply = el<HTMLButtonElement>("apply");
const disconnect = el<HTMLButtonElement>("disconnect");
const reclaim = el<HTMLButtonElement>("reclaim");
const recover = el<HTMLButtonElement>("recover");
const openDisplaySettings = el<HTMLButtonElement>("open-display-settings");
const backend = el<HTMLSelectElement>("backend");
const enableUsb = el<HTMLInputElement>("enable-usb");
const enableLan = el<HTMLInputElement>("enable-lan");
const deviceList = el<HTMLUListElement>("device-list");
const trustList = el<HTMLUListElement>("trust-list");
const trustDialog = el<HTMLDialogElement>("revoke-dialog");
const presetFields = [resolution, hz, codec, bitrate];
const transportFields = [backend, enableUsb, enableLan];
const storageKey = "paddesk-host-transport";
const bitrateOptions = [15_000, 30_000, 50_000, 80_000, 120_000];
const standardResolutions = [[2160, 1350], [1920, 1200], [1920, 1080]];
const codecNames: Record<Codec, string> = { hevc: "HEVC", h264: "H.264" };

let latest: Snapshot | undefined;
let selectedKey: string | undefined;
let pending: { button: HTMLButtonElement; label: string; deviceKey?: string } | undefined;
let listening = false;
let qrUri: string | null | undefined;
let deviceListKey = "";
let trustListKey = "";
let addressKey = "";
let revokeId: string | undefined;
const drafts = new Map<string, Preset>();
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

function presetOptions(device: Device, snapshot: Snapshot) {
  // The engine accepts landscape, even-sized NV12 modes up to 3840 × 2160.
  const fits = (width: number, height: number) => width >= height && width >= 16 && height >= 16
    && width % 2 === 0 && height % 2 === 0
    && width <= Math.min(device.maxWidth, 3840) && height <= Math.min(device.maxHeight, 2160);
  const saved = Object.hasOwn(snapshot.devicePresets, device.deviceKey)
    ? snapshot.devicePresets[device.deviceKey] : undefined;
  const active = device.connected ? snapshot.connectedClient : null;
  const base = saved ?? snapshot.settings;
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
  const codecs = device.supportedCodecs.filter((value) => snapshot.availableEncoders.includes(value));
  const bitrates = [...new Set([...bitrateOptions, base.targetBitrateKbps])].sort((a, b) => a - b);
  return { resolutions, rates, codecs, bitrates, base: { ...base, ...preferred } };
}

function presetFor(snapshot: Snapshot, device: Device, options = presetOptions(device, snapshot)): Preset | null {
  const { resolutions, rates, codecs, bitrates, base } = options;
  const dimensions = resolutions.keys().next().value;
  if (!dimensions || !rates.length || !codecs.length || !bitrates.length) return null;
  const draft = drafts.get(device.deviceKey) ?? base;
  const value = `${draft.width}x${draft.height}`;
  const [width, height] = (resolutions.has(value) ? value : dimensions).split("x").map(Number);
  return {
    width, height,
    hz: rates.includes(draft.hz) ? draft.hz : rates[0],
    codec: codecs.includes(draft.codec) ? draft.codec : codecs[0],
    targetBitrateKbps: bitrates.includes(draft.targetBitrateKbps) ? draft.targetBitrateKbps : base.targetBitrateKbps,
  };
}

function readPreset(): Preset {
  const [width, height] = resolution.value.split("x").map(Number);
  return { width, height, hz: Number(hz.value), codec: codec.value as Codec, targetBitrateKbps: Number(bitrate.value) };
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
      || (!device.connected && !presetFor(snapshot, device))));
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
    optionsFor(codec, options.codecs.map((value) => [value, codecNames[value]]), preset?.codec ?? "");
    optionsFor(bitrate, options.bitrates.map((value) => [String(value), `${value / 1000} Mbps`]), String(preset?.targetBitrateKbps ?? ""));
    for (const field of presetFields) field.disabled = Boolean(pending) || !preset;
    const hint = !device.maxWidth ? "请打开设备上的 PadDesk 并等待能力上报。"
      : !options.codecs.length ? "主机与设备没有共同可用的视频编码。"
      : !preset ? "设备的显示参数超出主机编码范围。"
      : drafts.has(device.deviceKey) ? "设置尚未应用。"
      : device.connected ? "应用设置会更新当前连接。" : "";
    setText("preset-hint", hint);
    el("preset-hint").hidden = !hint;
    buttonState(apply, device.connected ? "应用新设置"
      : snapshot.connectedClient ? "切换到此设备" : "连接设备",
    Boolean(pending || snapshot.pairingRequest) || !preset);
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
  setText("live-codec", client ? codecNames[client.codec] : "—");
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
  setText("vdd-version", vdd.installedVersion ?? "—");
  setText("vdd-pipe", vdd.pipeStatus ?? "—");
  setText("vdd-resolutions", vdd.resolutionCount ?? "—");
  const status = vdd.pipeConnected ? "✓ 已就绪"
    : vdd.installedVersion ? "! 管道未就绪" : vdd.supportedVersion ? "· 未安装" : "· 待检测";
  const state = vdd.pipeConnected ? "success" : vdd.installedVersion ? "warning" : "";
  badge("vdd-status", status, state);
  setText("summary-vdd", status);
  el("summary-vdd").className = state;
  setText("vdd-target", snapshot.running ? "停止服务后可安装"
    : vdd.supportedVersion ? `安装版本 ${vdd.supportedVersion} · 需 UAC` : "需通过 Windows UAC");
  el("vdd-detail").hidden = !vdd.detail;
  setText("vdd-detail", vdd.detail ?? "");
  buttonState(install, snapshot.installing ? "正在安装驱动…" : "静默安装驱动",
    Boolean(pending) || snapshot.running || snapshot.installing);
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
  for (const field of transportFields) field.disabled = Boolean(pending) || snapshot.running || snapshot.installing;
  setText("transport-hint", snapshot.running ? "停止服务后可修改连接方式和显示后端。" : "启动服务时使用以下设置。");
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

type Operation = {
  command: string;
  button: HTMLButtonElement;
  label: string;
  region: string;
  args?: Record<string, unknown>;
  success?: string;
  savedKey?: string;
};

async function refresh() {
  render(await invoke<Snapshot>("get_snapshot"));
  retry.hidden = true;
}

async function run({ command, button, label, region, args, success, savedKey }: Operation) {
  if (pending) return;
  feedback(region);
  pending = { button, label, deviceKey: savedKey };
  const hadFocus = document.activeElement === button;
  feedback("operation", label);
  if (latest) render(latest);
  try {
    await invoke(command, args);
    if (savedKey) drafts.delete(savedKey);
    if (success) feedback(region, `✓ ${success}`, false, true);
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
  if (!preset) return;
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
  field.onchange = () => localStorage.setItem(storageKey, JSON.stringify(readTransport()));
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
install.onclick = () => void run({ command: "install_vdd_driver", button: install, label: "正在安装驱动…",
  region: "vdd-feedback", success: "驱动安装已完成" });
openDisplaySettings.onclick = async () => {
  feedback("stream-feedback");
  try {
    await invoke("open_display_settings");
  } catch (error) {
    feedback("stream-feedback", `! ${String(error)}`, true);
  }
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
  if (saved) fillTransport(JSON.parse(saved) as Transport);
} catch {
  // Keep the HTML defaults if the stored transport settings are unavailable.
}
retry.onclick = () => void initialize();
bindNavigation();
bindWindowControls();
void initialize();
