use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::time::Duration;

use mdns_sd::{IfKind, ResolvedService, ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;

use crate::identity::DiscoveryId;
use crate::quic::QuicAddress;

pub const SERVICE_TYPE: &str = "_paddesk._udp.local.";
pub const QUIC_PORT: u16 = 47890;
pub const BROADCAST_PORT: u16 = 47891;
pub const CLIENT_SERVICE_TYPE: &str = "_paddesk-client._udp.local.";
pub const CLIENT_QUIC_PORT: u16 = 47892;
pub const CLIENT_BROADCAST_PORT: u16 = 47893;
const CLIENT_BEACON_MAGIC: &[u8] = b"PadDeskClient\0";
pub const BEACON_INTERVAL: Duration = Duration::from_secs(2);
const BEACON_MAGIC: &[u8] = b"PadDesk\0";
const MAX_BEACON: usize = 512;

/// Lower ranks are preferred. `None` means the address is unusable for LAN discovery.
pub fn lan_address_rank(ip: IpAddr) -> Option<u8> {
    match ip {
        IpAddr::V4(ip) if ip.is_private() => Some(0),
        IpAddr::V4(ip)
            if !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_multicast()
                && !ip.is_broadcast()
                && ip.octets()[0] != 0
                && ip.octets()[0] < 240 =>
        {
            Some(1)
        }
        // Global unicast (2000::/3) and unique local (fc00::/7) only.
        IpAddr::V6(ip) if matches!(ip.octets()[0], 0x20..=0x3f | 0xfc..=0xfd) => Some(2),
        _ => None,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error(transparent)]
    Mdns(#[from] mdns_sd::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("invalid discovery advertisement")]
    InvalidAdvertisement,
    #[error("mDNS browser closed")]
    BrowserClosed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Advertisement {
    pub id: DiscoveryId,
    pub name: String,
    pub codecs: Vec<String>,
    pub port: u16,
}

impl Advertisement {
    pub fn new(id: DiscoveryId, name: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
            codecs: vec!["hevc".into(), "h264".into()],
            port: QUIC_PORT,
        }
    }

    fn validate(&self) -> Result<(), DiscoveryError> {
        if self.port == 0
            || self.name.trim().is_empty()
            || self.name.len() > 128
            || self.name.chars().any(char::is_control)
            || self.codecs.is_empty()
            || self.codecs.len() > 8
            || self.codecs.iter().any(|codec| {
                codec.is_empty()
                    || codec.len() > 16
                    || !codec
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
        {
            return Err(DiscoveryError::InvalidAdvertisement);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredHost {
    pub advertisement: Advertisement,
    pub addresses: Vec<SocketAddr>,
}

impl DiscoveredHost {
    fn from_lan_addresses(
        advertisement: Advertisement,
        addresses: impl IntoIterator<Item = SocketAddr>,
    ) -> Option<Self> {
        let mut ranked: Vec<_> = addresses
            .into_iter()
            .filter_map(|addr| Some((lan_address_rank(addr.ip())?, addr)))
            .collect();
        ranked.sort_unstable();
        ranked.dedup();
        (!ranked.is_empty()).then(|| Self {
            advertisement,
            addresses: ranked.into_iter().map(|(_, addr)| addr).collect(),
        })
    }

    pub fn quic_addresses(&self) -> impl Iterator<Item = QuicAddress> + '_ {
        self.addresses.iter().map(|addr| QuicAddress {
            addr: *addr,
            expected_id: Some(self.advertisement.id),
        })
    }
}

struct Daemon(ServiceDaemon);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

pub struct MdnsAdvertiser {
    daemon: Daemon,
    fullname: String,
}

impl MdnsAdvertiser {
    /// Register on the machine's available interfaces. Keep the returned
    /// advertiser alive while the QUIC listener is running.
    pub fn start(advertisement: &Advertisement) -> Result<Self, DiscoveryError> {
        advertisement.validate()?;
        let id = hex::encode(advertisement.id);
        let instance = format!("PadDesk-{id}");
        let properties = [
            ("v", "1".to_owned()),
            ("id", id.clone()),
            ("name", advertisement.name.clone()),
            ("codecs", advertisement.codecs.join(",")),
            ("port", advertisement.port.to_string()),
        ];
        Self::register(
            SERVICE_TYPE,
            advertisement.port,
            &id,
            &instance,
            &properties,
        )
    }

    fn register(
        service_type: &str,
        port: u16,
        id: &str,
        instance: &str,
        properties: &[(&str, String)],
    ) -> Result<Self, DiscoveryError> {
        let interface_ips: Vec<_> = if_addrs::get_if_addrs()?
            .into_iter()
            .map(|interface| interface.ip())
            .collect();
        let mut addresses: Vec<_> = interface_ips
            .iter()
            .copied()
            .filter(|ip| lan_address_rank(*ip).is_some())
            .collect();
        if service_type == CLIENT_SERVICE_TYPE || addresses.iter().any(IpAddr::is_ipv4) {
            addresses.retain(IpAddr::is_ipv4);
        }
        let mut service = ServiceInfo::new(
            service_type,
            instance,
            &format!("paddesk-{id}.local."),
            addresses.as_slice(),
            port,
            properties,
        )?;
        let fullname = service.get_fullname().to_owned();
        let daemon = Daemon(ServiceDaemon::new()?);
        if addresses.is_empty() {
            // Allow this registration to pick up an IPv4 interface that comes online later.
            // Suppress the existing unusable interfaces before enabling auto-registration.
            let mut excluded = vec![IfKind::IPv6, IfKind::LoopbackV4];
            excluded.extend(
                interface_ips
                    .into_iter()
                    .filter(IpAddr::is_ipv4)
                    .map(IfKind::Addr),
            );
            daemon.0.disable_interface(excluded)?;
            service = service.enable_addr_auto();
        }
        daemon.0.register(service)?;
        Ok(Self { daemon, fullname })
    }
}

impl Drop for MdnsAdvertiser {
    fn drop(&mut self) {
        let _ = self.daemon.0.unregister(&self.fullname);
    }
}

#[derive(Debug)]
pub enum MdnsEvent {
    Resolved {
        fullname: String,
        host: DiscoveredHost,
    },
    Removed {
        fullname: String,
    },
}

pub struct MdnsBrowser {
    _daemon: Daemon,
    events: mdns_sd::Receiver<ServiceEvent>,
}

impl MdnsBrowser {
    pub fn start() -> Result<Self, DiscoveryError> {
        Self::browse(SERVICE_TYPE)
    }

    fn browse(service_type: &str) -> Result<Self, DiscoveryError> {
        let daemon = Daemon(ServiceDaemon::new()?);
        let events = daemon.0.browse(service_type)?;
        Ok(Self {
            _daemon: daemon,
            events,
        })
    }

    pub async fn next(&self) -> Result<MdnsEvent, DiscoveryError> {
        loop {
            match self
                .events
                .recv_async()
                .await
                .map_err(|_| DiscoveryError::BrowserClosed)?
            {
                ServiceEvent::ServiceResolved(service) => {
                    if let Some(host) = resolve_service(&service) {
                        return Ok(MdnsEvent::Resolved {
                            fullname: service.get_fullname().into(),
                            host,
                        });
                    }
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    return Ok(MdnsEvent::Removed { fullname })
                }
                _ => {}
            }
        }
    }
}

fn resolve_service(service: &ResolvedService) -> Option<DiscoveredHost> {
    if service.get_property_val_str("v")? != "1" {
        return None;
    }
    let mut id = [0; 8];
    hex::decode_to_slice(service.get_property_val_str("id")?, &mut id).ok()?;
    let port = service.get_property_val_str("port")?.parse().ok()?;
    if port != service.get_port() {
        return None;
    }
    let advertisement = Advertisement {
        id,
        name: service.get_property_val_str("name")?.into(),
        codecs: service
            .get_property_val_str("codecs")?
            .split(',')
            .map(str::to_owned)
            .collect(),
        port,
    };
    advertisement.validate().ok()?;
    let addresses = service
        .get_addresses()
        .iter()
        .filter_map(|address| match address {
            ScopedIp::V4(ip) => Some(SocketAddr::V4(SocketAddrV4::new(*ip.addr(), port))),
            ScopedIp::V6(ip) => Some(SocketAddr::V6(SocketAddrV6::new(
                *ip.addr(),
                port,
                0,
                ip.scope_id().index,
            ))),
            _ => None,
        });
    DiscoveredHost::from_lan_addresses(advertisement, addresses)
}

#[derive(Serialize, Deserialize)]
struct Beacon {
    v: u16,
    id: String,
    name: String,
    codecs: Vec<String>,
    port: u16,
}

fn encode_beacon(ad: &Advertisement) -> Result<Vec<u8>, DiscoveryError> {
    ad.validate()?;
    let mut bytes = BEACON_MAGIC.to_vec();
    serde_json::to_writer(
        &mut bytes,
        &Beacon {
            v: 1,
            id: hex::encode(ad.id),
            name: ad.name.clone(),
            codecs: ad.codecs.clone(),
            port: ad.port,
        },
    )
    .map_err(|_| DiscoveryError::InvalidAdvertisement)?;
    if bytes.len() > MAX_BEACON {
        return Err(DiscoveryError::InvalidAdvertisement);
    }
    Ok(bytes)
}

fn decode_beacon(bytes: &[u8], source: SocketAddr, allow_loopback: bool) -> Option<DiscoveredHost> {
    if bytes.len() > MAX_BEACON {
        return None;
    }
    let beacon: Beacon = serde_json::from_slice(bytes.strip_prefix(BEACON_MAGIC)?).ok()?;
    if beacon.v != 1 || !source.is_ipv4() {
        return None;
    }
    let mut id = [0; 8];
    hex::decode_to_slice(beacon.id, &mut id).ok()?;
    let advertisement = Advertisement {
        id,
        name: beacon.name,
        codecs: beacon.codecs,
        port: beacon.port,
    };
    advertisement.validate().ok()?;
    let mut address = source;
    address.set_port(advertisement.port);
    if allow_loopback && address.ip().is_loopback() {
        return Some(DiscoveredHost {
            advertisement,
            addresses: vec![address],
        });
    }
    DiscoveredHost::from_lan_addresses(advertisement, [address])
}

pub struct BroadcastAdvertiser {
    socket: UdpSocket,
    beacon: Vec<u8>,
}

impl BroadcastAdvertiser {
    /// Use a specific local IPv4 address to select a network interface.
    pub async fn bind(
        local_ip: Ipv4Addr,
        advertisement: &Advertisement,
    ) -> Result<Self, DiscoveryError> {
        if !local_ip.is_unspecified()
            && !local_ip.is_loopback()
            && lan_address_rank(local_ip.into()).is_none()
        {
            return Err(DiscoveryError::InvalidAdvertisement);
        }
        Self::bind_bytes(local_ip, encode_beacon(advertisement)?).await
    }

    async fn bind_bytes(local_ip: Ipv4Addr, beacon: Vec<u8>) -> Result<Self, DiscoveryError> {
        let socket = UdpSocket::bind(SocketAddrV4::new(local_ip, 0)).await?;
        socket.set_broadcast(true)?;
        Ok(Self { socket, beacon })
    }

    /// Run alongside mDNS. Cancelling the future stops the periodic beacons.
    pub async fn run(&self) -> Result<(), DiscoveryError> {
        self.run_on(BROADCAST_PORT).await
    }

    async fn run_on(&self, port: u16) -> Result<(), DiscoveryError> {
        let mut timer = tokio::time::interval(BEACON_INTERVAL);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            self.send_to(SocketAddrV4::new(Ipv4Addr::BROADCAST, port))
                .await?;
        }
    }

    pub async fn send_to(&self, destination: SocketAddrV4) -> Result<(), DiscoveryError> {
        self.socket.send_to(&self.beacon, destination).await?;
        Ok(())
    }
}

pub struct BroadcastBrowser {
    socket: UdpSocket,
    allow_loopback: bool,
}

impl BroadcastBrowser {
    pub async fn start() -> Result<Self, DiscoveryError> {
        Self::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, BROADCAST_PORT)).await
    }

    pub async fn bind(addr: SocketAddrV4) -> Result<Self, DiscoveryError> {
        Ok(Self {
            socket: UdpSocket::bind(addr).await?,
            allow_loopback: addr.ip().is_loopback(),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    pub async fn next(&self) -> Result<DiscoveredHost, DiscoveryError> {
        let mut bytes = [0; MAX_BEACON + 1];
        loop {
            match self.socket.recv_from(&mut bytes).await {
                Ok((len, source)) => {
                    if let Some(host) = decode_beacon(&bytes[..len], source, self.allow_loopback) {
                        return Ok(host);
                    }
                }
                // Winsock reports WSAEMSGSIZE for an oversized UDP datagram.
                Err(error) if cfg!(windows) && error.raw_os_error() == Some(10040) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientAdvertisement {
    pub id: DiscoveryId,
    pub name: String,
    pub port: u16,
    pub max_width: u16,
    pub max_height: u16,
    pub max_refresh_hz: u16,
    pub codecs: Vec<String>,
}

impl ClientAdvertisement {
    fn validate(&self) -> Result<(), DiscoveryError> {
        Advertisement {
            id: self.id,
            name: self.name.clone(),
            port: self.port,
            codecs: self.codecs.clone(),
        }
        .validate()?;
        if self.max_width < 16 || self.max_height < 16 || self.max_refresh_hz == 0 {
            return Err(DiscoveryError::InvalidAdvertisement);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredClient {
    pub advertisement: ClientAdvertisement,
    pub addresses: Vec<SocketAddr>,
}

impl DiscoveredClient {
    pub fn new(
        advertisement: ClientAdvertisement,
        addresses: impl IntoIterator<Item = SocketAddr>,
    ) -> Option<Self> {
        advertisement.validate().ok()?;
        let mut ranked: Vec<_> = addresses
            .into_iter()
            .filter(|addr| addr.is_ipv4() && addr.port() == advertisement.port)
            .filter_map(|addr| Some((lan_address_rank(addr.ip())?, addr)))
            .collect();
        ranked.sort_unstable();
        ranked.dedup();
        (!ranked.is_empty()).then(|| Self {
            advertisement,
            addresses: ranked.into_iter().map(|(_, addr)| addr).collect(),
        })
    }
}

pub struct ClientMdnsAdvertiser {
    _advertiser: MdnsAdvertiser,
}

impl ClientMdnsAdvertiser {
    pub fn start(ad: &ClientAdvertisement) -> Result<Self, DiscoveryError> {
        ad.validate()?;
        let id = hex::encode(ad.id);
        let properties = [
            ("v", "1".into()),
            ("id", id.clone()),
            ("name", ad.name.clone()),
            ("codecs", ad.codecs.join(",")),
            ("port", ad.port.to_string()),
            ("max_width", ad.max_width.to_string()),
            ("max_height", ad.max_height.to_string()),
            ("max_refresh_hz", ad.max_refresh_hz.to_string()),
        ];
        Ok(Self {
            _advertiser: MdnsAdvertiser::register(
                CLIENT_SERVICE_TYPE,
                ad.port,
                &id,
                &format!("PadDesk-Client-{id}"),
                &properties,
            )?,
        })
    }
}

pub enum ClientMdnsEvent {
    Resolved {
        fullname: String,
        client: DiscoveredClient,
    },
    Removed {
        fullname: String,
    },
}

pub struct ClientMdnsBrowser(MdnsBrowser);

impl ClientMdnsBrowser {
    pub fn start() -> Result<Self, DiscoveryError> {
        Ok(Self(MdnsBrowser::browse(CLIENT_SERVICE_TYPE)?))
    }

    pub async fn next(&self) -> Result<ClientMdnsEvent, DiscoveryError> {
        loop {
            match self
                .0
                .events
                .recv_async()
                .await
                .map_err(|_| DiscoveryError::BrowserClosed)?
            {
                ServiceEvent::ServiceResolved(service) => {
                    if let Some(client) = resolve_client(&service) {
                        return Ok(ClientMdnsEvent::Resolved {
                            fullname: service.get_fullname().into(),
                            client,
                        });
                    }
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    return Ok(ClientMdnsEvent::Removed { fullname });
                }
                _ => {}
            }
        }
    }
}

fn resolve_client(service: &ResolvedService) -> Option<DiscoveredClient> {
    let host = resolve_service(service)?;
    let ad = host.advertisement;
    DiscoveredClient::new(
        ClientAdvertisement {
            id: ad.id,
            name: ad.name,
            port: ad.port,
            codecs: ad.codecs,
            max_width: service.get_property_val_str("max_width")?.parse().ok()?,
            max_height: service.get_property_val_str("max_height")?.parse().ok()?,
            max_refresh_hz: service
                .get_property_val_str("max_refresh_hz")?
                .parse()
                .ok()?,
        },
        host.addresses,
    )
}

#[derive(Serialize, Deserialize)]
struct ClientBeacon {
    #[serde(flatten)]
    device: Beacon,
    max_width: u16,
    max_height: u16,
    max_refresh_hz: u16,
}

pub struct ClientBroadcastAdvertiser(BroadcastAdvertiser);

impl ClientBroadcastAdvertiser {
    pub async fn bind(local: Ipv4Addr, ad: &ClientAdvertisement) -> Result<Self, DiscoveryError> {
        ad.validate()?;
        let mut bytes = CLIENT_BEACON_MAGIC.to_vec();
        serde_json::to_writer(
            &mut bytes,
            &ClientBeacon {
                device: Beacon {
                    v: 1,
                    id: hex::encode(ad.id),
                    name: ad.name.clone(),
                    codecs: ad.codecs.clone(),
                    port: ad.port,
                },
                max_width: ad.max_width,
                max_height: ad.max_height,
                max_refresh_hz: ad.max_refresh_hz,
            },
        )
        .map_err(|_| DiscoveryError::InvalidAdvertisement)?;
        if bytes.len() > MAX_BEACON {
            return Err(DiscoveryError::InvalidAdvertisement);
        }
        Ok(Self(BroadcastAdvertiser::bind_bytes(local, bytes).await?))
    }

    pub async fn run(&self) -> Result<(), DiscoveryError> {
        self.0.run_on(CLIENT_BROADCAST_PORT).await
    }
}

pub struct ClientBroadcastBrowser(BroadcastBrowser);

impl ClientBroadcastBrowser {
    pub async fn start() -> Result<Self, DiscoveryError> {
        Ok(Self(
            BroadcastBrowser::bind(SocketAddrV4::new(
                Ipv4Addr::UNSPECIFIED,
                CLIENT_BROADCAST_PORT,
            ))
            .await?,
        ))
    }

    pub async fn next(&self) -> Result<DiscoveredClient, DiscoveryError> {
        let mut bytes = [0; MAX_BEACON + 1];
        loop {
            match self.0.socket.recv_from(&mut bytes).await {
                Ok((len, source)) if len <= MAX_BEACON => {
                    if let Some(client) = decode_client_beacon(&bytes[..len], source) {
                        return Ok(client);
                    }
                }
                Ok(_) => {}
                Err(error) if cfg!(windows) && error.raw_os_error() == Some(10040) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn decode_client_beacon(bytes: &[u8], mut source: SocketAddr) -> Option<DiscoveredClient> {
    let beacon: ClientBeacon =
        serde_json::from_slice(bytes.strip_prefix(CLIENT_BEACON_MAGIC)?).ok()?;
    let info = beacon.device;
    if info.v != 1 {
        return None;
    }
    let mut id = [0; 8];
    hex::decode_to_slice(info.id, &mut id).ok()?;
    source.set_port(info.port);
    DiscoveredClient::new(
        ClientAdvertisement {
            id,
            name: info.name,
            port: info.port,
            codecs: info.codecs,
            max_width: beacon.max_width,
            max_height: beacon.max_height,
            max_refresh_hz: beacon.max_refresh_hz,
        },
        [source],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_advertisement_keeps_only_ipv4_and_ranks_private_addresses_first() {
        let advertisement = ClientAdvertisement {
            id: [3; 8],
            name: "Tablet".into(),
            port: CLIENT_QUIC_PORT,
            max_width: 2880,
            max_height: 1800,
            max_refresh_hz: 120,
            codecs: vec!["hevc".into(), "h264".into()],
        };
        let addresses = [
            "[fe80::1234%4]:47892",
            "[fd00::1]:47892",
            "8.8.8.8:47892",
            "192.168.1.10:47892",
            "192.168.1.10:47892",
            "192.168.1.10:47890",
            "169.254.1.10:47892",
        ];
        let found = DiscoveredClient::new(
            advertisement.clone(),
            addresses.map(|addr| addr.parse().unwrap()),
        )
        .unwrap();
        assert_eq!(found.advertisement, advertisement);
        assert_eq!(
            found.addresses,
            ["192.168.1.10:47892", "8.8.8.8:47892"].map(|addr| addr.parse().unwrap())
        );
    }

    #[test]
    fn lan_resolution_filters_unusable_addresses_and_prefers_private_ipv4() {
        let addresses = [
            "[fe80::bb6d:1%4]:47890",
            "[febf::1]:47890",
            "[ff02::1]:47890",
            "[::]:47890",
            "[::1]:47890",
            "[::ffff:169.254.3.4]:47890",
            "0.0.0.0:47890",
            "169.254.3.4:47890",
            "224.0.0.1:47890",
            "127.0.0.1:47890",
            "[fd00::1]:47890",
            "[2001:4860::1]:47890",
            "8.8.8.8:47890",
            "192.168.1.20:47890",
        ];
        let host = DiscoveredHost::from_lan_addresses(
            Advertisement::new([7; 8], "PadDesk"),
            addresses.map(|addr| addr.parse().unwrap()),
        )
        .unwrap();
        assert_eq!(
            host.addresses,
            [
                "192.168.1.20:47890",
                "8.8.8.8:47890",
                "[2001:4860::1]:47890",
                "[fd00::1]:47890"
            ]
            .map(|addr| addr.parse::<SocketAddr>().unwrap())
        );
        let first = host.quic_addresses().next().unwrap();
        assert_eq!(first.addr, "192.168.1.20:47890".parse().unwrap());
        assert_eq!(first.expected_id, Some([7; 8]));
        for ip in ["10.0.0.1", "172.16.0.1", "172.31.255.254"] {
            assert_eq!(lan_address_rank(ip.parse().unwrap()), Some(0));
        }
        assert_eq!(lan_address_rank("172.32.0.1".parse().unwrap()), Some(1));
    }
}
