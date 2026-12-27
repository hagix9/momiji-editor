// SPDX-License-Identifier: Apache-2.0

//! The interfaces that are used: the physical IPv4 network with a private address. VPNs,
//! virtual interfaces and public addresses are not.

use std::net::{IpAddr, Ipv4Addr};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Network {
    pub name: String,
    pub address: Ipv4Addr,
    pub mask: Ipv4Addr,
}

impl Network {
    /// Whether `other` is in the same subnet.
    pub fn contains(&self, other: IpAddr) -> bool {
        let IpAddr::V4(other) = other else {
            return false;
        };
        let mask = u32::from(self.mask);
        mask != 0 && u32::from(other) & mask == u32::from(self.address) & mask
    }
}

/// macOS names its Ethernet and Wi-Fi interfaces `en0`, `en1`, …; tunnels are `utun…`, virtual
/// networks `bridge…`, `vmnet…`, AirDrop `awdl…`.
#[cfg(not(windows))]
fn physical(name: &str, _index: Option<u32>) -> bool {
    if cfg!(target_os = "macos") {
        name.strip_prefix("en")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    } else {
        ![
            "tun",
            "tap",
            "utun",
            "wg",
            "docker",
            "veth",
            "br",
            "virbr",
            "vEthernet",
        ]
        .iter()
        .any(|p| name.starts_with(p))
    }
}

/// Names say nothing on Windows (they are translated, and users change them), so the system is
/// asked what kind of adapter it is.
#[cfg(windows)]
fn physical(_name: &str, index: Option<u32>) -> bool {
    index.is_some_and(|index| adapter::physical(index, &adapter::all()))
}

#[cfg(windows)]
mod adapter {
    #![allow(unsafe_code)]

    use windows_sys::Win32::NetworkManagement::{
        IpHelper as ip,
        Ndis::{IfOperStatusUp, NET_IF_CONNECTION_DEDICATED, NdisPhysicalMediumBluetooth},
    };

    const ETHERNET: u32 = 6;
    const WIFI: u32 = 71;
    /// `MIB_IF_ROW2.InterfaceAndOperStatusFlags`: a driver for real hardware.
    const HARDWARE: u8 = 0x01;
    /// A layer another driver put over an adapter.
    const FILTER: u8 = 0x02;

    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct Adapter {
        pub index: u32,
        pub kind: u32,
        pub flags: u8,
        pub dedicated: bool,
        /// It calls itself Ethernet, too.
        pub bluetooth: bool,
        pub up: bool,
        /// Zero if there is none of the usual length.
        pub mac: [u8; 6],
    }

    impl Adapter {
        fn cable_or_wifi(&self) -> bool {
            matches!(self.kind, ETHERNET | WIFI)
                && self.flags & HARDWARE != 0
                && self.flags & FILTER == 0
                && self.dedicated
                && !self.bluetooth
        }
    }

    /// Ethernet or Wi-Fi hardware. A VPN, a virtual machine network, a tunnel, mobile data and
    /// Bluetooth are not.
    ///
    /// One virtual adapter counts: when Hyper-V shares the computer's own network card with its
    /// machines, the address moves to a virtual adapter that keeps the card's hardware address.
    /// It leads to the same cable. Networks that only virtual machines use have other ones.
    pub(super) fn physical(index: u32, all: &[Adapter]) -> bool {
        let Some(own) = all.iter().find(|a| a.index == index) else {
            return false;
        };
        own.cable_or_wifi()
            || own.kind == ETHERNET
                && own.flags & FILTER == 0
                && own.dedicated
                && own.mac != [0; 6]
                && all
                    .iter()
                    .any(|a| a.cable_or_wifi() && a.up && a.mac == own.mac)
    }

    /// Every adapter of the system; empty if it does not say.
    pub(super) fn all() -> Vec<Adapter> {
        let mut table = std::ptr::null_mut();
        // SAFETY: `table` is writable; the table is freed below.
        if unsafe { ip::GetIfTable2(&mut table) } != 0 || table.is_null() {
            return Vec::new();
        }
        // SAFETY: the call succeeded, so `NumEntries` rows follow; they are copied before the
        // table is freed.
        unsafe {
            let first = (&raw const (*table).Table).cast::<ip::MIB_IF_ROW2>();
            let rows = std::slice::from_raw_parts(first, (*table).NumEntries as usize);
            let all = rows.iter().map(|row| Adapter {
                index: row.InterfaceIndex,
                kind: row.Type,
                flags: row.InterfaceAndOperStatusFlags._bitfield,
                dedicated: row.ConnectionType == NET_IF_CONNECTION_DEDICATED,
                bluetooth: row.PhysicalMediumType == NdisPhysicalMediumBluetooth,
                up: row.OperStatus == IfOperStatusUp,
                mac: match row.PhysicalAddressLength {
                    6 => std::array::from_fn(|i| row.PhysicalAddress[i]),
                    _ => [0; 6],
                },
            });
            let all = all.collect();
            ip::FreeMibTable(table.cast());
            all
        }
    }
}

/// For checks: the adapters that are up, by kind only, and whether they are used.
#[cfg(all(windows, any(test, feature = "test-support")))]
pub fn adapter_kinds() -> Vec<String> {
    let all = adapter::all();
    let up = all.iter().filter(|a| a.up);
    up.map(|a| {
        let (kind, flags, used) = (a.kind, a.flags, adapter::physical(a.index, &all));
        format!("kind={kind} flags={flags:#04x} used={used}")
    })
    .collect()
}

fn usable(name: &str, index: Option<u32>, address: Ipv4Addr, point_to_point: bool) -> bool {
    !point_to_point && (address.is_private() || address.is_link_local()) && physical(name, index)
}

/// The networks sharing may use now.
pub fn local_networks() -> Vec<Network> {
    let mut networks: Vec<Network> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| i.is_oper_up())
        .filter_map(|i| {
            let point_to_point = i.is_p2p();
            let if_addrs::IfAddr::V4(v4) = i.addr else {
                return None;
            };
            usable(&i.name, i.index, v4.ip, point_to_point).then_some(Network {
                name: i.name,
                address: v4.ip,
                mask: v4.netmask,
            })
        })
        .collect();
    networks.sort();
    networks.dedup();
    networks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn only_ethernet_and_wifi_hardware_is_used() {
        let card = |index, kind, flags| adapter::Adapter {
            index,
            kind,
            flags,
            dedicated: true,
            bluetooth: false,
            up: true,
            mac: [2, 0, 0, 0, 0, index as u8],
        };
        let is = |kind, flags| adapter::physical(1, &[card(1, kind, flags)]);
        // Hardware with a connector, as real cards report it.
        assert!(is(6, 0x05) && is(71, 0x05));
        // A Hyper-V switch or a TAP adapter says Ethernet, but no hardware; a filter layer.
        assert!(!is(6, 0x00) && !is(6, 0x04) && !is(6, 0x07));
        // WireGuard and the like, a tunnel, PPP, loopback, mobile data.
        for kind in [53, 131, 23, 24, 243, 244] {
            assert!(!is(kind, 0x05), "{kind}");
        }
        let mut shared = card(1, 6, 0x05);
        shared.dedicated = false;
        assert!(!adapter::physical(1, &[shared]));
        let mut phone = card(1, 6, 0x05);
        phone.bluetooth = true;
        assert!(!adapter::physical(1, &[phone]));
        // Hyper-V shares the card: its virtual adapter has the card's address. One for virtual
        // machines only, a card that is down, and an adapter without an address do not count.
        let mut switch = card(2, 6, 0x00);
        assert!(!adapter::physical(2, &[card(1, 6, 0x05), switch]));
        switch.mac = card(1, 6, 0).mac;
        assert!(adapter::physical(2, &[card(1, 6, 0x05), switch]));
        assert!(!adapter::physical(2, &[card(1, 6, 0x00), switch]));
        let mut down = card(1, 6, 0x05);
        down.up = false;
        assert!(!adapter::physical(2, &[down, switch]));
        let mut none = [card(1, 6, 0x05), switch];
        none.iter_mut().for_each(|a| a.mac = [0; 6]);
        assert!(!adapter::physical(2, &none));
        // A tunnel with a copied address is still a tunnel.
        switch.kind = 53;
        assert!(!adapter::physical(2, &[card(1, 6, 0x05), switch]));
        // What the system does not know is not used, whatever its name and address.
        let private = Ipv4Addr::new(10, 1, 2, 3);
        assert!(!usable("Ethernet", None, private, false));
        assert!(!usable("Ethernet", Some(u32::MAX), private, false));
        for network in local_networks() {
            assert!(network.contains(network.address.into()), "a real mask");
            assert!(u32::from(network.mask).count_ones() < 32);
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn only_the_physical_private_network_is_usable() {
        let private = Ipv4Addr::new(10, 1, 2, 3);
        assert!(usable("en0", None, private, false));
        assert!(usable("en0", None, Ipv4Addr::new(169, 254, 1, 1), false));
        assert!(!usable("en0", None, Ipv4Addr::new(203, 0, 113, 5), false));
        assert!(!usable("en0", None, Ipv4Addr::LOCALHOST, false));
        assert!(!usable("en0", None, private, true));
        if cfg!(target_os = "macos") {
            for name in ["utun3", "bridge100", "vmnet8", "awdl0", "llw0", "lo0", "en"] {
                assert!(!usable(name, None, private, false), "{name}");
            }
        }
    }

    #[test]
    fn other_subnets_are_outside() {
        let n = Network {
            name: "en0".into(),
            address: Ipv4Addr::new(10, 1, 2, 3),
            mask: Ipv4Addr::new(255, 255, 255, 0),
        };
        assert!(n.contains("10.1.2.200".parse().unwrap()));
        assert!(!n.contains("10.1.3.1".parse().unwrap()));
        assert!(!n.contains("203.0.113.5".parse().unwrap()));
        assert!(!n.contains("::1".parse().unwrap()));
        let open = Network {
            mask: Ipv4Addr::UNSPECIFIED,
            ..n
        };
        assert!(!open.contains("203.0.113.5".parse().unwrap()));
    }
}
