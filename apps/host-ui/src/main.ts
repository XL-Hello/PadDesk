import { invoke } from "@tauri-apps/api/core";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { create as createQr } from "qrcode";
import "./style.css";

type Preset = { width: number; height: number; hz: number; codec: "hevc" | "h264" };
type Transport = { backend: "vdd" | "mirror"; enableLan: boolean; enableUsb: boolean };
type Settings = Preset & Transport;
type UsbDevice = { serial: string; model: string | null; speed: string; adbState: string | null };
type Pairing = { id: string; name: string; pin: string };
type Client = { name: string; link: string; preset: Preset; fps: number; rttMs: number; bitrateKbps: number };
type Vdd = {
  installedVersion: string | null;
  supportedVersion: string | null;
  pipeConnected: boolean | null;
  pipeStatus: string | null;
  resolutionCount: number | null;
  detail: string | null;
};
type Snapshot = {
  sequence: number;
  running: boolean;
  installing: boolean;
  hostId: string | null;
  hostName: string;
  addresses: string[];
  port: number | null;
  usbDevices: UsbDevice[];
  client: Client | null;
  pairing: Pairing | null;
  trustedDevices: string[];
  settings: Settings;
  vdd: Vdd;
  error: string | null;
};

function el<T extends HTMLElement = HTMLElement>(id: string): T {
  const element = document.getElementById(id);
  if (!element) throw new Error(`Missing element: ${id}`);
  return element as T;
}

const toggle = el<HTMLButtonElement>("toggle");
const approve = el<HTMLButtonElement>("approve");
const reject = el<HTMLButtonElement>("reject");
const disconnect = el<HTMLButtonElement>("disconnect");
const reclaim = el<HTMLButtonElement>("reclaim");
const install = el<HTMLButtonElement>("install");
const address = el<HTMLSelectElement>("address");
const resolution = el<HTMLSelectElement>("resolution");
const hz = el<HTMLSelectElement>("hz");
const codec = el<HTMLSelectElement>("codec");
const backend = el<HTMLSelectElement>("backend");
const enableUsb = el<HTMLInputElement>("enable-usb");
const enableLan = el<HTMLInputElement>("enable-lan");
const trustList = el<HTMLUListElement>("trust-list");
const usbList = el<HTMLUListElement>("usb-list");
const presetFields = [resolution, hz, codec];
const transportFields = [backend, enableUsb, enableLan];
const storageKey = "paddesk-host-transport";
const integer = new Intl.NumberFormat("zh-CN");

let latest: Snapshot | undefined;
let busy = false;
let actionNotice: { text: string; error: boolean } | undefined;
let addressesKey = "";
let qrKey: string | null | undefined;
let usbKey = "";
let trustKey = "";

function setText(id: string, value: string | number) {
  const element = el(id);
  const text = String(value);
  if (element.textContent !== text) element.textContent = text;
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

function readPreset(): Preset {
  const [width, height] = resolution.value.split("x").map(Number);
  return { width, height, hz: Number(hz.value), codec: codec.value === "hevc" ? "hevc" : "h264" };
}

function renderStatus() {
  const notice = el("status-message");
  const message = actionNotice?.text ?? latest?.error;
  notice.hidden = !message;
  notice.classList.toggle("error", actionNotice?.error ?? Boolean(latest?.error));
  setText("status-message", message ?? "");
}

function renderButtons() {
  const running = latest?.running ?? false;
  const installing = latest?.installing ?? false;
  toggle.disabled = busy || installing || !latest;
  install.disabled = busy || running || installing || !latest;
  approve.disabled = reject.disabled = busy || !latest?.pairing;
  disconnect.disabled = busy || !latest?.client;
  reclaim.disabled = busy || !running;
  for (const field of presetFields) field.disabled = busy || installing || !latest;
  for (const field of transportFields) field.disabled = busy || running || installing || !latest;
  for (const button of trustList.querySelectorAll("button")) button.disabled = busy;
}

function renderQr(uri: string | null) {
  if (qrKey === uri) return;
  qrKey = uri;
  const container = el("qr");
  container.classList.toggle("ready", Boolean(uri));
  if (!uri) {
    container.textContent = "等待连接";
    return;
  }
  const matrix = createQr(uri, { errorCorrectionLevel: "M" }).modules;
  const namespace = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(namespace, "svg");
  const path = document.createElementNS(namespace, "path");
  // Four light modules on all sides are the QR quiet zone.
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
  path.setAttribute("fill", "#101619");
  svg.append(path);
  container.replaceChildren(svg);
}

function renderLan(snapshot: Snapshot) {
  const listening = snapshot.port !== null;
  const addresses = listening ? snapshot.addresses : [];
  const key = JSON.stringify([listening, addresses]);
  if (addressesKey !== key) {
    const preferred = address.value;
    address.replaceChildren(...addresses.map((ip) => new Option(ip, ip)));
    if (addresses.length === 0) address.add(new Option(listening ? "暂无局域网 IPv4" : "未监听", ""));
    if (addresses.includes(preferred)) address.value = preferred;
    addressesKey = key;
  }
  address.disabled = !addresses.length;
  setText("host-name", snapshot.hostName);
  setText("port", snapshot.port ?? 47890);
  setText("lan-status", listening ? "监听中" : "未监听");
  el("lan-status").classList.toggle("live", listening);
  setText("lan-hint", !listening
    ? "启用局域网并启动服务后可进行配对。"
    : address.value ? "客户端可扫码，或手动输入以上地址与端口。" : "请检查本机的局域网连接。");
  renderQr(address.value && snapshot.hostId && snapshot.port
    ? `paddesk://${address.value}:${snapshot.port}?id=${snapshot.hostId}&name=${encodeURIComponent(snapshot.hostName)}`
    : null);
}

function renderUsb(snapshot: Snapshot) {
  const key = JSON.stringify(snapshot.usbDevices);
  if (usbKey !== key) {
    usbList.replaceChildren(...snapshot.usbDevices.map((device) => {
      const item = document.createElement("li");
      const info = document.createElement("div");
      const model = document.createElement("strong");
      const serial = document.createElement("p");
      const speed = document.createElement("span");
      model.textContent = device.model ?? "Android 设备";
      serial.className = "subtle mono";
      serial.textContent = device.serial || "序列号不可用";
      if (device.adbState === "unauthorized") serial.append(" · 待 USB 调试授权");
      speed.className = "tag";
      speed.textContent = device.speed;
      info.append(model, serial);
      item.append(info, speed);
      return item;
    }));
    usbKey = key;
  }
  setText("usb-count", `${snapshot.usbDevices.length} 台`);
  usbList.hidden = snapshot.usbDevices.length === 0;
  el("usb-empty").hidden = !usbList.hidden;
  setText("usb-empty", !snapshot.running ? "启动服务后检测 USB Android 设备。"
    : snapshot.settings.enableUsb ? "暂无设备。连接数据线并开启 USB 调试。" : "USB 直连已关闭。");
}

function renderTrust(devices: string[]) {
  const key = JSON.stringify(devices);
  if (trustKey === key) return;
  trustKey = key;
  setText("trust-count", `${devices.length} 台`);
  trustList.hidden = devices.length === 0;
  el("trust-empty").hidden = !trustList.hidden;
  trustList.replaceChildren(...devices.map((id) => {
    const item = document.createElement("li");
    const identifier = document.createElement("div");
    const button = document.createElement("button");
    identifier.className = "mono";
    identifier.textContent = id;
    button.type = "button";
    button.textContent = "撤销信任";
    button.setAttribute("aria-label", `撤销设备 ${id} 的信任`);
    button.onclick = () => void run("revoke_trusted", { deviceIdHex: id });
    item.append(identifier, button);
    return item;
  }));
}

function renderClient(client: Client | null) {
  el("client-summary").hidden = !client;
  const format = client?.preset;
  setText("client-name", client?.name || "PadDesk Client");
  setText("client-preset", format
    ? `${format.width}×${format.height} · ${format.hz} Hz · ${format.codec.toUpperCase()}` : "");
  setText("client-link", client?.link ?? "未连接");
  el("client-link").classList.toggle("live", Boolean(client));
  setText("fps", client ? client.fps.toFixed(1) : "—");
  setText("rtt", client ? client.rttMs.toFixed(1) : "—");
  setText("bitrate", client ? integer.format(client.bitrateKbps) : "—");
}

function renderVdd(snapshot: Snapshot) {
  const { vdd } = snapshot;
  setText("vdd-version", vdd.installedVersion ?? "—");
  setText("vdd-pipe", vdd.pipeConnected === true ? "已连通"
    : vdd.pipeConnected === false ? "未连通" : "—");
  el("vdd-pipe").title = vdd.pipeStatus ?? "";
  setText("vdd-resolutions", vdd.resolutionCount ?? "—");
  setText("vdd-target", snapshot.running ? "停止服务后可安装"
    : vdd.supportedVersion ? `安装版本 ${vdd.supportedVersion} · 需 UAC` : "需通过 Windows UAC");
  const detail = vdd.detail;
  setText("vdd-detail", detail ?? "");
  el("vdd-detail").hidden = !detail;
  install.textContent = snapshot.installing ? "正在安装驱动…" : "一键静默安装驱动";
}

function render(snapshot: Snapshot) {
  if (latest && snapshot.sequence < latest.sequence) return;
  latest = snapshot;
  setText("service-status", snapshot.running ? "服务运行中" : "服务已停止");
  el("service-state").classList.toggle("live", snapshot.running);
  toggle.textContent = snapshot.running ? "停止服务" : "启动服务";
  toggle.classList.toggle("primary", !snapshot.running);
  el("pairing").hidden = !snapshot.pairing;
  setText("pair-name", snapshot.pairing?.name ?? "");
  setText("pair-pin", snapshot.pairing?.pin ?? "");
  renderLan(snapshot);
  renderUsb(snapshot);
  renderTrust(snapshot.trustedDevices);
  renderClient(snapshot.client);
  renderVdd(snapshot);
  if (snapshot.running) fillTransport(snapshot.settings);
  if (!busy) fillPreset(snapshot.settings);
  setText("settings-hint", snapshot.running
    ? "画质在下次连接时生效。调整显示后端或链路前，请停止服务。"
    : "画质预设在下次连接协商时生效。");
  renderStatus();
  renderButtons();
}

function fillPreset(preset: Preset) {
  resolution.value = `${preset.width}x${preset.height}`;
  hz.value = String(preset.hz);
  codec.value = preset.codec;
}

async function run(command: string, args?: Record<string, unknown>, success?: string) {
  if (busy) return;
  busy = true;
  actionNotice = undefined;
  renderStatus();
  renderButtons();
  try {
    await invoke(command, args);
    if (success) actionNotice = { text: success, error: false };
  } catch (error) {
    actionNotice = { text: String(error), error: true };
  } finally {
    try {
      render(await invoke<Snapshot>("get_snapshot"));
    } catch (error) {
      actionNotice ??= { text: `读取状态失败：${String(error)}`, error: true };
    }
    busy = false;
    if (latest) fillPreset(latest.settings);
    renderStatus();
    renderButtons();
  }
}

for (const field of presetFields) {
  field.onchange = () => void run("update_preset", readPreset());
}
for (const field of transportFields) {
  field.onchange = () => localStorage.setItem(storageKey, JSON.stringify(readTransport()));
}
toggle.onclick = () => {
  if (latest?.running) void run("stop_service");
  else void run("start_service", { config: { ...readTransport(), ...readPreset() } });
};
address.onchange = () => { if (latest) renderLan(latest); };
disconnect.onclick = () => void run("disconnect_client", { reclaimNow: false });
reclaim.onclick = () => void run("disconnect_client", { reclaimNow: true });
install.onclick = () => void run("install_vdd_driver", undefined, "驱动安装已完成");

function pairingDecision(accept: boolean) {
  const requestId = latest?.pairing?.id;
  if (requestId) void run("approve_pairing", { requestId, accept });
}
approve.onclick = () => pairingDecision(true);
reject.onclick = () => pairingDecision(false);

async function initialize() {
  try {
    const saved = localStorage.getItem(storageKey);
    if (saved) fillTransport(JSON.parse(saved) as Transport);
  } catch {
    // Use the HTML defaults when no valid stored transport preferences exist.
  }
  try {
    await getCurrentWebviewWindow().listen<Snapshot>("host-snapshot", ({ payload }) => render(payload));
    render(await invoke<Snapshot>("get_snapshot"));
  } catch (error) {
    actionNotice = { text: `无法读取宿主机状态：${String(error)}`, error: true };
    setText("service-status", "状态不可用");
    renderStatus();
  }
}

void initialize();
