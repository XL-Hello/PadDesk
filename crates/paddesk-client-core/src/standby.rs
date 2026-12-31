use std::{future::Future, net::Ipv4Addr, path::PathBuf, pin::Pin};

use paddesk_transport::discovery::{
    ClientAdvertisement, ClientBroadcastAdvertiser, ClientMdnsAdvertiser,
};

use super::*;

pub(crate) type Approval =
    Arc<dyn Fn(String, String) -> Pin<Box<dyn Future<Output = Result<bool>> + Send>> + Send + Sync>;

#[derive(Clone)]
pub struct ClientStandbyConfig {
    pub state_dir: PathBuf,
    pub device_name: String,
    pub platform: Platform,
    pub capabilities: ClientCapabilities,
    pub listen_port: u16,
}

pub struct ClientStandby {
    config: ClientStandbyConfig,
    identity: Arc<Identity>,
    transport: Arc<QuicTransport>,
}

impl ClientStandby {
    pub fn bind(config: ClientStandbyConfig) -> Result<Self> {
        let identity = load_identity(&config)?;
        Self::with_identity(config, identity)
    }

    fn with_identity(config: ClientStandbyConfig, identity: Arc<Identity>) -> Result<Self> {
        let trust = TrustStore::new(config.state_dir.join("trusted_devices.toml"));
        let transport = QuicTransport::listen_standby(
            (Ipv4Addr::UNSPECIFIED, config.listen_port).into(),
            identity.clone(),
            trust,
        )?;
        Ok(Self {
            config,
            identity,
            transport: Arc::new(transport),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.transport.local_addr()?)
    }

    pub async fn accept<F>(
        self,
        approval: impl Fn(String, String) -> F + Send + Sync + 'static,
    ) -> Result<Client>
    where
        F: Future<Output = Result<bool>> + Send + 'static,
    {
        self.accept_with(approval_adapter(approval)).await
    }

    async fn accept_with(self, approval: Approval) -> Result<Client> {
        let caps = &self.config.capabilities;
        let advert = ClientAdvertisement {
            id: self.identity.discovery_id(),
            name: self.config.device_name.clone(),
            port: self.local_addr()?.port(),
            max_width: caps.max_width,
            max_height: caps.max_height,
            max_refresh_hz: caps.max_refresh_hz,
            codecs: caps
                .supported_codecs
                .iter()
                .map(|codec| match codec {
                    CodecId::Hevc => "hevc".into(),
                    CodecId::H264 => "h264".into(),
                })
                .collect(),
        };
        let mdns = ClientMdnsAdvertiser::start(&advert);
        let broadcast = ClientBroadcastAdvertiser::bind(Ipv4Addr::UNSPECIFIED, &advert).await;
        if let (Err(mdns), Err(broadcast)) = (&mdns, &broadcast) {
            eprintln!("standby discovery unavailable: {mdns}; {broadcast}");
        }
        let announce = async {
            if let Ok(advertiser) = broadcast {
                if let Err(error) = advertiser.run().await {
                    eprintln!("standby broadcast: {error}");
                }
            }
            std::future::pending::<()>().await;
        };
        let negotiate = async {
            loop {
                let incoming = self.transport.incoming().await?;
                let session =
                    match time::timeout(QUIC_CONNECT_TIMEOUT, self.transport.accept_host(incoming))
                        .await
                    {
                        Ok(Ok(session)) => session,
                        Ok(Err(error)) => {
                            eprintln!("standby TLS handshake: {error}");
                            continue;
                        }
                        Err(_) => continue,
                    };
                match negotiate_client(
                    session.into(),
                    Some(self.transport.clone()),
                    &self.identity,
                    &self.config,
                    Some(approval.clone()),
                )
                .await
                {
                    Ok(client) => return Ok(client),
                    Err(error) => eprintln!("standby LAN negotiation: {error:#}"),
                }
            }
        };
        let result = tokio::select! {
            result = negotiate => result,
            _ = announce => unreachable!("advertising is scoped to standby"),
        };
        drop(mdns);
        result
    }
}

/// Accept either a LAN or a physical USB session, cancelling the other listener
/// once a session has successfully negotiated.
pub async fn start_standby<F>(
    config: ClientStandbyConfig,
    approval: impl Fn(String, String) -> F + Send + Sync + 'static,
) -> Result<Client>
where
    F: Future<Output = Result<bool>> + Send + 'static,
{
    let identity = load_identity(&config)?;
    let lan = ClientStandby::with_identity(config.clone(), identity.clone());
    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        let usb = paddesk_transport::usb_session::bind_usb_abstract("paddesk_usb");
        match (lan, usb) {
            (Ok(lan), Ok(usb)) => tokio::select! {
                result = lan.accept(approval) => result,
                result = accept_usb(usb, &identity, &config) => result,
            },
            (Ok(lan), Err(error)) => {
                eprintln!("standby USB unavailable: {error}");
                lan.accept(approval).await
            }
            (Err(error), Ok(usb)) => {
                eprintln!("standby LAN unavailable: {error:#}");
                accept_usb(usb, &identity, &config).await
            }
            (Err(lan), Err(usb)) => bail!("LAN standby: {lan:#}; USB standby: {usb}"),
        }
    }
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    lan?.accept(approval).await
}

fn load_identity(config: &ClientStandbyConfig) -> Result<Arc<Identity>> {
    config.capabilities.validate()?;
    ensure!(
        !config.device_name.trim().is_empty()
            && config.device_name.len() <= 128
            && !config.device_name.chars().any(char::is_control),
        "invalid standby device name"
    );
    std::fs::create_dir_all(&config.state_dir)?;
    Ok(Arc::new(Identity::load_or_create(
        config.state_dir.join("identity.toml"),
    )?))
}

#[cfg(any(target_os = "android", target_os = "linux"))]
async fn accept_usb(
    listener: tokio::net::UnixListener,
    identity: &Identity,
    config: &ClientStandbyConfig,
) -> Result<Client> {
    loop {
        let (stream, _) = listener.accept().await?;
        let session = PadDeskSession::Usb(UsbSession::new(stream, UsbRole::Client, LinkType::Usb2));
        match negotiate_client(session, None, identity, config, None).await {
            Ok(client) => return Ok(client),
            Err(error) => eprintln!("standby USB negotiation: {error:#}"),
        }
    }
}

fn approval_adapter<F>(approval: impl Fn(String, String) -> F + Send + Sync + 'static) -> Approval
where
    F: Future<Output = Result<bool>> + Send + 'static,
{
    Arc::new(move |name, code| Box::pin(approval(name, code)))
}

async fn negotiate_client(
    session: PadDeskSession,
    transport: Option<Arc<QuicTransport>>,
    identity: &Identity,
    config: &ClientStandbyConfig,
    approval: Option<Approval>,
) -> Result<Client> {
    time::timeout(
        NEGOTIATION_TIMEOUT,
        Client::start_session(
            session,
            transport,
            identity,
            ClientOffer {
                device_name: config.device_name.clone(),
                platform: config.platform,
                mode: None,
                capabilities: Some(config.capabilities.clone()),
                pin: None,
                auto: false,
                approval,
            },
            |_| async { bail!("standby does not request an incoming pairing PIN") },
            Instant::now(),
        ),
    )
    .await
    .context("standby negotiation timed out")?
}
