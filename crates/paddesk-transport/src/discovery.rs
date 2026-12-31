use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::time::Duration;

use mdns_sd::{ResolvedService, ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;

use crate::identity::DiscoveryId;
use crate::quic::QuicAddress;

pub const SERVICE_TYPE: &str = "_paddesk._udp.local.";
pub const QUIC_PORT: u16 = 47890;
pub const BROADCAST_PORT: u16 = 47891;
pub const BEACON_INTERVAL: Duration = Duration::from_secs(2);
const BEACON_MAGIC: &[u8] = b"PadDesk\0";
const MAX_BEACON: usize = 512;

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
        let service = ServiceInfo::new(
            SERVICE_TYPE,
            &instance,
            &format!("paddesk-{id}.local."),
            "",
            advertisement.port,
            &properties[..],
        )?
        .enable_addr_auto();
        let fullname = service.get_fullname().to_owned();
        let daemon = Daemon(ServiceDaemon::new()?);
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
        let daemon = Daemon(ServiceDaemon::new()?);
        let events = daemon.0.browse(SERVICE_TYPE)?;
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
    let addresses: Vec<_> = service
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
        })
        .collect();
    (!addresses.is_empty()).then_some(DiscoveredHost {
        advertisement,
        addresses,
    })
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

fn decode_beacon(bytes: &[u8], source: SocketAddr) -> Option<DiscoveredHost> {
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
    Some(DiscoveredHost {
        advertisement,
        addresses: vec![address],
    })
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
        let beacon = encode_beacon(advertisement)?;
        let socket = UdpSocket::bind(SocketAddrV4::new(local_ip, 0)).await?;
        socket.set_broadcast(true)?;
        Ok(Self { socket, beacon })
    }

    /// Run alongside mDNS. Cancelling the future stops the periodic beacons.
    pub async fn run(&self) -> Result<(), DiscoveryError> {
        let mut timer = tokio::time::interval(BEACON_INTERVAL);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            self.send_to(SocketAddrV4::new(Ipv4Addr::BROADCAST, BROADCAST_PORT))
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
}

impl BroadcastBrowser {
    pub async fn start() -> Result<Self, DiscoveryError> {
        Self::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, BROADCAST_PORT)).await
    }

    pub async fn bind(addr: SocketAddrV4) -> Result<Self, DiscoveryError> {
        Ok(Self {
            socket: UdpSocket::bind(addr).await?,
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
                    if let Some(host) = decode_beacon(&bytes[..len], source) {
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
