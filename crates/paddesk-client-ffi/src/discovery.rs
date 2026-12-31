use std::{collections::HashSet, time::Duration};

use paddesk_transport::{
    discovery::{BroadcastBrowser, DiscoveredHost, MdnsBrowser, MdnsEvent},
    identity::DiscoveryId,
};
use tokio::time;

use crate::{FfiDiscoveredHost, FfiError};

pub(crate) async fn discover_hosts(timeout: Duration) -> Result<Vec<FfiDiscoveredHost>, FfiError> {
    let deadline = time::sleep(timeout);
    tokio::pin!(deadline);
    let (mdns, broadcast) = (MdnsBrowser::start(), BroadcastBrowser::start().await);
    if let (Err(mdns), Err(broadcast)) = (&mdns, &broadcast) {
        return Err(FfiError::operation(format_args!(
            "mDNS discovery failed: {mdns}; broadcast discovery failed: {broadcast}"
        )));
    }
    let (mut mdns, mut broadcast) = (mdns.ok(), broadcast.ok());
    let mut seen = HashSet::new();
    let mut hosts = Vec::new();
    loop {
        let event = tokio::select! {
            biased;
            _ = &mut deadline => break,
            result = async { mdns.as_ref().unwrap().next().await }, if mdns.is_some() => {
                match result {
                    Ok(MdnsEvent::Resolved { host, .. }) => Ok(host),
                    Ok(MdnsEvent::Removed { .. }) => continue,
                    Err(error) => {
                        mdns = None;
                        Err(error)
                    }
                }
            }
            result = async { broadcast.as_ref().unwrap().next().await }, if broadcast.is_some() => {
                if result.is_err() {
                    broadcast = None;
                }
                result
            }
        };
        match event {
            Ok(host) => {
                if let Some(host) = format_host(host, &mut seen) {
                    hosts.push(host);
                }
            }
            Err(error) if mdns.is_none() && broadcast.is_none() => {
                return if hosts.is_empty() {
                    Err(FfiError::operation(format_args!(
                        "discovery stopped: {error}"
                    )))
                } else {
                    Ok(hosts)
                };
            }
            Err(_) => {}
        }
    }
    Ok(hosts)
}

fn format_host(host: DiscoveredHost, seen: &mut HashSet<DiscoveryId>) -> Option<FfiDiscoveredHost> {
    let addr = host
        .addresses
        .iter()
        .find(|addr| addr.is_ipv4())
        .or_else(|| host.addresses.first())?;
    let ad = host.advertisement;
    seen.insert(ad.id).then(|| FfiDiscoveredHost {
        host_id_hex: hex::encode(ad.id),
        host_name: ad.name,
        address: addr.to_string(),
        codecs: ad.codecs,
    })
}
