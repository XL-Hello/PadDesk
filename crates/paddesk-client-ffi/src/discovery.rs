use std::{collections::HashMap, time::Duration};

use paddesk_transport::{
    discovery::{lan_address_rank, BroadcastBrowser, DiscoveredHost, MdnsBrowser, MdnsEvent},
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
    let mut hosts = HashMap::new();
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
                merge_host(&mut hosts, host);
            }
            Err(error) if mdns.is_none() && broadcast.is_none() => {
                if hosts.is_empty() {
                    return Err(FfiError::operation(format_args!(
                        "discovery stopped: {error}"
                    )));
                }
                break;
            }
            Err(_) => {}
        }
    }
    let mut hosts: Vec<_> = hosts.into_values().map(|(_, host)| host).collect();
    hosts.sort_unstable_by(|a, b| a.host_id_hex.cmp(&b.host_id_hex));
    Ok(hosts)
}

fn merge_host(hosts: &mut HashMap<DiscoveryId, (u8, FfiDiscoveredHost)>, host: DiscoveredHost) {
    let Some((rank, addr)) = host
        .addresses
        .into_iter()
        .filter_map(|addr| Some((lan_address_rank(addr.ip())?, addr)))
        .min()
    else {
        return;
    };
    let ad = host.advertisement;
    if hosts
        .get(&ad.id)
        .is_none_or(|(best_rank, _)| rank < *best_rank)
    {
        hosts.insert(
            ad.id,
            (
                rank,
                FfiDiscoveredHost {
                    host_id_hex: hex::encode(ad.id),
                    host_name: ad.name,
                    address: addr.to_string(),
                    codecs: ad.codecs,
                },
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paddesk_transport::discovery::Advertisement;

    const ID: DiscoveryId = [7; 8];

    fn host(address: &str) -> DiscoveredHost {
        DiscoveredHost {
            advertisement: Advertisement::new(ID, "PadDesk"),
            addresses: vec![address.parse().unwrap()],
        }
    }

    #[test]
    fn link_local_does_not_hide_subsequent_ipv4() {
        let mut hosts = HashMap::new();
        merge_host(&mut hosts, host("[fe80::bb6d:1%4]:47890"));
        assert!(hosts.is_empty());
        merge_host(&mut hosts, host("192.168.1.20:47890"));
        assert_eq!(hosts[&ID].1.address, "192.168.1.20:47890");
    }

    #[test]
    fn private_ipv4_upgrades_lower_rank_candidates_for_the_same_host() {
        let mut hosts = HashMap::new();
        merge_host(&mut hosts, host("[fd00::1]:47890"));
        assert_eq!(hosts[&ID].1.address, "[fd00::1]:47890");
        merge_host(&mut hosts, host("8.8.8.8:47890"));
        assert_eq!(hosts[&ID].1.address, "8.8.8.8:47890");
        merge_host(&mut hosts, host("192.168.1.20:47890"));
        merge_host(&mut hosts, host("[fd00::2]:47890"));
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[&ID].1.address, "192.168.1.20:47890");
    }
}
