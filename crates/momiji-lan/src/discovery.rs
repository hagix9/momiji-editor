// SPDX-License-Identifier: Apache-2.0

//! Finding other editors with mDNS / DNS-SD. What is announced: the service type, a random ID,
//! a port and the IPv4 addresses. No user name, machine name or anything made from the code.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use mdns_sd::{IfKind, IfPredicate, ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::sync::mpsc;

use crate::limits::{MAX_MDNS_RECORDS, NETWORK_CHECK_EVERY, SEARCH_EVERY};
use crate::net::Network;
use crate::state::PeerId;

const SERVICE: &str = "_momiji-share._tcp.local.";
const VERSION: &str = "2";

#[derive(Clone)]
pub(crate) enum Discovery {
    Mdns,
    /// Tests: every share writes `<id> <address>` into this directory.
    #[cfg(any(test, feature = "test-support"))]
    Directory(std::path::PathBuf),
}

#[derive(Debug)]
pub(crate) enum Found {
    Here(PeerId, SocketAddr),
    Gone(PeerId),
    /// The discovery starts again and knows nobody.
    Restarted,
}

/// Announces this share and reports others until it is dropped, which withdraws the announcement.
pub(crate) async fn run(
    discovery: Discovery,
    me: PeerId,
    port: u16,
    networks: Vec<Network>,
    found: mpsc::Sender<Found>,
) -> Result<(), String> {
    match discovery {
        Discovery::Mdns => mdns(me, port, networks, found).await,
        #[cfg(any(test, feature = "test-support"))]
        Discovery::Directory(path) => directory(path, me, port, networks, found).await,
    }
}

struct Announced {
    daemon: ServiceDaemon,
    full_name: String,
}

impl Drop for Announced {
    fn drop(&mut self) {
        // The goodbye is sent by the daemon's own thread; the wait for it is short and bounded.
        if let Ok(done) = self.daemon.unregister(&self.full_name) {
            let _ = done.recv_timeout(Duration::from_millis(200));
        }
        if let Ok(done) = self.daemon.shutdown() {
            let _ = done.recv_timeout(Duration::from_millis(200));
        }
    }
}

async fn mdns(
    me: PeerId,
    port: u16,
    networks: Vec<Network>,
    found: mpsc::Sender<Found>,
) -> Result<(), String> {
    let text = |e: mdns_sd::Error| e.to_string();
    let daemon = ServiceDaemon::new().map_err(text)?;
    let hex = me.hex();
    let addresses: Vec<IpAddr> = networks.iter().map(|n| n.address.into()).collect();
    let info = ServiceInfo::new(
        SERVICE,
        &hex,
        &format!("{hex}.local."),
        &addresses[..],
        port,
        &[("v", VERSION)][..],
    )
    .map_err(text)?;
    let announced = Announced {
        full_name: info.get_fullname().to_owned(),
        daemon,
    };
    let daemon = &announced.daemon;
    let allowed = networks.clone();
    daemon.disable_interface(IfKind::All).map_err(text)?;
    daemon
        .enable_interface(IfKind::Predicate(IfPredicate::new(move |i| {
            allowed
                .iter()
                .any(|n| n.name == i.name && i.ip() == IpAddr::V4(n.address))
        })))
        .map_err(text)?;
    let mut events = daemon.browse(SERVICE).map_err(text)?;
    daemon.register(info).map_err(text)?;
    let mut check = tokio::time::interval(NETWORK_CHECK_EVERY);
    let mut search = tokio::time::interval(SEARCH_EVERY);
    // After a sleep of the machine: once, not once for every time that was missed.
    search.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    search.tick().await;
    loop {
        // What was already reported is read before a new search replaces the channel.
        let event = tokio::select! {
            biased;
            _ = check.tick() => {
                if records(daemon).await > MAX_MDNS_RECORDS {
                    break;
                }
                continue;
            }
            event = events.recv_async() => match event {
                Ok(event) => event,
                Err(_) => break,
            },
            _ = search.tick() => {
                // Who is known is reported again, which changes nothing.
                if let Ok(again) = daemon.browse(SERVICE) {
                    events = again;
                }
                continue;
            }
        };
        let report = match event {
            ServiceEvent::ServiceResolved(service) => {
                let Some(id) = instance(&service.fullname) else {
                    continue;
                };
                if service.txt_properties.get_property_val_str("v") != Some(VERSION) {
                    continue;
                }
                // Only an address in a network of ours is worth a connection.
                let Some(ip) = service
                    .addresses
                    .iter()
                    .map(|a| a.to_ip_addr())
                    .find(|ip| networks.iter().any(|n| n.contains(*ip)))
                else {
                    continue;
                };
                Found::Here(id, SocketAddr::new(ip, service.port))
            }
            ServiceEvent::ServiceRemoved(_, full_name) => match instance(&full_name) {
                Some(id) => Found::Gone(id),
                None => continue,
            },
            _ => continue,
        };
        if found.send(report).await.is_err() {
            break;
        }
    }
    Err("the discovery service ended".into())
}

/// How much the library remembers of what others on the network said.
async fn records(daemon: &ServiceDaemon) -> i64 {
    let Ok(answer) = daemon.get_metrics() else {
        return 0;
    };
    // A library that does not answer is started again too.
    let answer = tokio::time::timeout(NETWORK_CHECK_EVERY, answer.recv_async()).await;
    answer.map_or(i64::MAX, |metrics| {
        metrics
            .into_iter()
            .flatten()
            .filter(|(name, _)| name.starts_with("cached-") || *name == "timer")
            .map(|(_, count)| count)
            .sum()
    })
}

/// The library adds ` (2)` to a name that somebody else answers for.
fn instance(full_name: &str) -> Option<PeerId> {
    PeerId::from_hex(full_name.split(['.', ' ', '\\']).next()?)
}

#[cfg(any(test, feature = "test-support"))]
async fn directory(
    path: std::path::PathBuf,
    me: PeerId,
    port: u16,
    networks: Vec<Network>,
    found: mpsc::Sender<Found>,
) -> Result<(), String> {
    struct Entry(std::path::PathBuf);
    impl Drop for Entry {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let address = networks.first().ok_or("no network")?.address;
    let own = Entry(path.join(me.hex()));
    std::fs::write(&own.0, format!("{address}:{port}")).map_err(|e| e.to_string())?;
    let mut known = std::collections::HashSet::new();
    loop {
        let mut now = std::collections::HashSet::new();
        for entry in std::fs::read_dir(&path).into_iter().flatten().flatten() {
            let id = entry.file_name().to_str().and_then(PeerId::from_hex);
            let at = std::fs::read_to_string(entry.path())
                .ok()
                .and_then(|t| t.parse().ok());
            if let (Some(id), Some(at)) = (id, at) {
                now.insert(id);
                if known.insert(id) {
                    let _ = found.send(Found::Here(id, at)).await;
                }
            }
        }
        for gone in known.difference(&now).copied().collect::<Vec<_>>() {
            known.remove(&gone);
            let _ = found.send(Found::Gone(gone)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
