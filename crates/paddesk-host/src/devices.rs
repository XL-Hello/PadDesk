use std::{
    collections::{BTreeMap, HashMap},
    io::Write,
    net::SocketAddr,
    path::Path,
    time::Duration,
};

use anyhow::{bail, Context, Result};
use paddesk_client_core::ClientCapabilities;
use paddesk_transport::{
    discovery::{
        ClientBroadcastBrowser, ClientMdnsBrowser, ClientMdnsEvent, DiscoveredClient,
        BEACON_INTERVAL,
    },
    identity::{discovery_id, DiscoveryId},
};
use tokio::time::{self, Instant};

use super::*;

#[derive(Clone)]
pub(crate) enum Target {
    Lan(DiscoveryId, Vec<SocketAddr>),
    Usb(UsbAndroidDevice),
}

impl Target {
    pub(crate) fn key(&self) -> String {
        match self {
            Self::Lan(id, _) => hex::encode(id),
            Self::Usb(device) => device.serial.clone(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Catalog {
    usb: Vec<UsbAndroidDevice>,
    usb_hello: HashMap<String, (String, ClientCapabilities, bool)>,
    lan: BTreeMap<DiscoveryId, DiscoveredClient>,
}

impl Catalog {
    #[cfg(test)]
    pub(crate) fn register_test_client(&mut self, client: DiscoveredClient) {
        self.lan.insert(client.advertisement.id, client);
    }

    pub(crate) fn target(&self, key: &str) -> Result<Target> {
        let lan = self.lan.iter().find(|(id, _)| hex::encode(id) == key);
        let usb = self.usb.iter().find(|device| device.serial == key);
        match (lan, usb) {
            (Some(_), Some(_)) => bail!("ambiguous device key {key}"),
            (Some((id, client)), None) => Ok(Target::Lan(*id, client.addresses.clone())),
            (None, Some(device)) => Ok(Target::Usb(device.clone())),
            (None, None) => bail!("device {key} is no longer online"),
        }
    }

    pub(crate) fn set_usb(&mut self, devices: Vec<UsbAndroidDevice>) {
        self.usb_hello
            .retain(|key, _| devices.iter().any(|device| device.serial == *key));
        self.usb = devices;
    }

    pub(crate) fn record_usb(
        &mut self,
        serial: String,
        name: String,
        caps: ClientCapabilities,
        standby: bool,
    ) {
        self.usb_hello.insert(serial, (name, caps, standby));
    }

    pub(crate) fn is_usb_standby(&self, serial: &str) -> bool {
        self.usb_hello
            .get(serial)
            .is_some_and(|(_, _, standby)| *standby)
    }

    pub(crate) fn publish(&self, state: &Shared) {
        let lan = self.lan.values().map(|found| {
            let ad = &found.advertisement;
            DiscoveredDevice {
                device_id: hex::encode(ad.id),
                device_name: ad.name.clone(),
                address: found.addresses.first().map(ToString::to_string),
                link: LinkType::Lan,
                max_width: ad.max_width,
                max_height: ad.max_height,
                max_refresh_hz: ad.max_refresh_hz,
                supported_codecs: ad
                    .codecs
                    .iter()
                    .filter_map(|codec| match codec.as_str() {
                        "hevc" => Some(CodecId::Hevc),
                        "h264" => Some(CodecId::H264),
                        _ => None,
                    })
                    .collect(),
                trusted: false,
                connected: false,
                discovered: true,
                status_note: None,
            }
        });
        let usb = self
            .usb
            .iter()
            .filter(|device| !device.serial.is_empty())
            .map(|device| {
                let hello = self.usb_hello.get(&device.serial);
                let caps = hello.map(|(_, caps, _)| caps);
                DiscoveredDevice {
                    device_id: device.serial.clone(),
                    device_name: hello
                        .map(|(name, _, _)| name.clone())
                        .or_else(|| device.product.clone())
                        .unwrap_or_else(|| device.serial.clone()),
                    address: None,
                    link: device.speed.link_type(),
                    max_width: caps.map_or(0, |caps| caps.max_width),
                    max_height: caps.map_or(0, |caps| caps.max_height),
                    max_refresh_hz: caps.map_or(0, |caps| caps.max_refresh_hz),
                    supported_codecs: caps
                        .map_or_else(Vec::new, |caps| caps.supported_codecs.clone()),
                    trusted: true,
                    connected: false,
                    discovered: true,
                    status_note: device
                        .adb_state
                        .as_deref()
                        .filter(|state| *state != "device")
                        .map(str::to_owned)
                        .or_else(|| {
                            hello
                                .is_none()
                                .then(|| "Capabilities pending USB handshake".into())
                        }),
                }
            });
        let devices: Vec<_> = usb.chain(lan).collect();
        state.snapshot.send_if_modified(|snapshot| {
            let old = std::mem::replace(&mut snapshot.discovered_devices, devices);
            let usb_changed = snapshot.usb_devices != self.usb;
            if usb_changed {
                snapshot.usb_devices.clone_from(&self.usb);
            }
            snapshot.refresh_device_status();
            usb_changed || old != snapshot.discovered_devices
        });
    }
}

impl HostSnapshot {
    pub(crate) fn refresh_device_status(&mut self) {
        // Standby advertising ends when the tablet starts streaming.
        self.discovered_devices.retain(|device| device.discovered);
        if let Some(client) = self
            .connected_client
            .as_ref()
            .filter(|client| client.link == LinkType::Lan)
        {
            let id = hex::encode(discovery_id(client.device_id));
            if !self
                .discovered_devices
                .iter()
                .any(|device| device.link == LinkType::Lan && device.device_id == id)
            {
                self.discovered_devices.push(DiscoveredDevice {
                    device_id: id,
                    device_name: client.device_name.clone(),
                    link: LinkType::Lan,
                    address: client.address.clone(),
                    max_width: client.capabilities.max_width,
                    max_height: client.capabilities.max_height,
                    max_refresh_hz: client.capabilities.max_refresh_hz,
                    supported_codecs: client.capabilities.supported_codecs.clone(),
                    trusted: false,
                    connected: true,
                    status_note: None,
                    discovered: false,
                });
            }
        }
        for device in &mut self.discovered_devices {
            if device.link == LinkType::Lan {
                device.trusted = self
                    .trusted_devices
                    .iter()
                    .any(|id| hex::encode(discovery_id(*id)) == device.device_id);
            }
            device.connected = self.connected_client.as_ref().is_some_and(|client| {
                if device.link == LinkType::Lan {
                    client.link == LinkType::Lan
                        && hex::encode(discovery_id(client.device_id)) == device.device_id
                } else {
                    client.usb_serial.as_deref() == Some(device.device_id.as_str())
                }
            });
        }
    }
}

pub(crate) async fn discover_lan(state: &Shared) {
    let mut mdns = ClientMdnsBrowser::start()
        .inspect_err(|error| eprintln!("client mDNS: {error}"))
        .ok();
    let mut udp = ClientBroadcastBrowser::start()
        .await
        .inspect_err(|error| eprintln!("client discovery UDP: {error}"))
        .ok();
    let mut records = BTreeMap::<String, DiscoveredClient>::new();
    let mut beacons = HashMap::<(DiscoveryId, SocketAddr), (DiscoveredClient, Instant)>::new();
    let mut tick = time::interval(BEACON_INTERVAL);
    loop {
        tokio::select! {
            event = async { mdns.as_ref().unwrap().next().await }, if mdns.is_some() => match event {
                Ok(ClientMdnsEvent::Resolved { fullname, client }) => { records.insert(fullname, client); }
                Ok(ClientMdnsEvent::Removed { fullname }) => { records.remove(&fullname); }
                Err(error) => {
                    eprintln!("client mDNS stopped: {error}");
                    mdns = None;
                    records.clear();
                }
            },
            event = async { udp.as_ref().unwrap().next().await }, if udp.is_some() => match event {
                Ok(client) => {
                    let key = (client.advertisement.id, client.addresses[0]);
                    beacons.insert(key, (client, Instant::now()));
                }
                Err(error) => {
                    eprintln!("client broadcast browser stopped: {error}");
                    udp = None;
                }
            },
            _ = tick.tick() => {
                beacons.retain(|_, (_, seen)| seen.elapsed() < Duration::from_secs(7));
            }
        }
        let mut merged = BTreeMap::<DiscoveryId, DiscoveredClient>::new();
        for client in records
            .values()
            .chain(beacons.values().map(|(client, _)| client))
        {
            let entry = merged
                .entry(client.advertisement.id)
                .or_insert_with(|| client.clone());
            // Discovery frames are unauthenticated hints. Never splice ports
            // from one advertisement into another during a listener restart.
            if let Some(combined) = DiscoveredClient::new(
                entry.advertisement.clone(),
                entry.addresses.iter().chain(&client.addresses).copied(),
            ) {
                *entry = combined;
            }
        }
        let mut catalog = state.devices.lock().unwrap();
        if catalog.lan != merged {
            catalog.lan = merged;
            catalog.publish(state);
        }
    }
}

pub(crate) fn load_presets(path: &Path) -> Result<BTreeMap<String, DisplayPreset>> {
    match std::fs::read_to_string(path) {
        Ok(data) => toml::from_str(&data).with_context(|| format!("read {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

impl Shared {
    pub(crate) fn save_preset(&self, key: String, preset: DisplayPreset) -> Result<()> {
        let mut result = Ok(());
        self.snapshot.send_if_modified(|snapshot| {
            if snapshot.device_presets.get(&key) == Some(&preset) {
                return false;
            }
            let mut presets = snapshot.device_presets.clone();
            presets.insert(key, preset);
            result = (|| {
                let content = toml::to_string(&presets)?;
                let dir = self
                    .preset_path
                    .parent()
                    .context("device presets directory")?;
                let mut file = tempfile::NamedTempFile::new_in(dir)?;
                file.write_all(content.as_bytes())?;
                file.as_file().sync_all()?;
                file.persist(&self.preset_path)?;
                snapshot.device_presets = presets;
                Ok(())
            })();
            result.is_ok()
        });
        result
    }
}
