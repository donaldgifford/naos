//! The network a VM's card is on: its address, its MAC, and its tap.
//!
//! A host has one network, which the host makes and the manager is told
//! about: a bridge, the subnet behind it, and the bridge's address, which
//! is the guests' gateway. The manager touches none of that. What it does
//! for a VM that asks for a card:
//!
//! - gives it the lowest free address of the subnet, for the VM's life;
//! - makes a tap when the VM is started, attaches it to the bridge, and
//!   removes it when the VM has stopped.
//!
//! Making a tap and attaching it need `CAP_NET_ADMIN`, and nothing else in
//! the manager does. A VMM is started without it.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Context, Result, bail, ensure};
use naos_api::config::NetConfig;
use naos_api::{Cidr, Mac};
use serde::{Deserialize, Serialize};

use crate::config::NetworkConfig;

/// The device that hands out tap descriptors.
const TUN_DEVICE: &str = "/dev/net/tun";

/// `SIOCBRADDIF`, from `linux/sockios.h`: add an interface to a bridge.
const SIOCBRADDIF: libc::Ioctl = 0x89a2;

/// The number of `CAP_NET_ADMIN`, from `linux/capability.h`.
const CAP_NET_ADMIN: u32 = 12;

/// What every tap the manager makes is called, before its number.
const TAP_PREFIX: &str = "naos-";

/// What a VM with a card was given: `network` in its record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assigned {
    /// The tap its VMM attaches to, while it runs.
    pub tap: String,
    /// The guest's address, and the length of the network's prefix.
    pub address: Cidr,
    /// The card's MAC address.
    pub mac: Mac,
}

/// The host's network, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Network {
    bridge: String,
    subnet: Cidr,
    gateway: Ipv4Addr,
}

impl Network {
    /// The network that `config` describes.
    ///
    /// # Errors
    ///
    /// The gateway is not an address a machine on the subnet can have, or
    /// the bridge's name is not one an interface can have.
    pub fn new(config: &NetworkConfig) -> Result<Self> {
        let subnet = config.subnet.network();
        ensure!(
            subnet.contains(config.gateway) && subnet.is_usable(config.gateway),
            "the gateway {} is not an address on the subnet {subnet}",
            config.gateway
        );
        ensure!(
            is_interface_name(&config.bridge),
            "{:?} is not a name a bridge can have: 1 to 15 bytes, with no slash or space",
            config.bridge
        );
        Ok(Self {
            bridge: config.bridge.clone(),
            subnet,
            gateway: config.gateway,
        })
    }

    /// Check that the bridge is there, which is the host's to make.
    ///
    /// Only that an interface has the name. One that is no bridge is
    /// found when a tap is attached to it, and said then.
    ///
    /// # Errors
    ///
    /// There is no interface of the name.
    pub fn check_bridge(&self) -> Result<()> {
        let bridge = &self.bridge;
        ensure!(
            interface_exists(bridge),
            "there is no bridge called {bridge}: make it with `just net-bridge`"
        );
        Ok(())
    }

    /// The subnet VMs' addresses are from.
    #[must_use]
    pub const fn subnet(&self) -> Cidr {
        self.subnet
    }

    /// The card of a VM that was given `assigned`, as its VMM is told of
    /// it.
    ///
    /// # Errors
    ///
    /// The address is not one of this network's: the network was another
    /// when the VM was created.
    pub fn card(&self, assigned: &Assigned) -> Result<NetConfig> {
        let address = assigned.address;
        ensure!(
            address.prefix() == self.subnet.prefix()
                && self.subnet.contains(address.address())
                && self.subnet.is_usable(address.address())
                && address.address() != self.gateway,
            "the VM's address {address} is not one of the network {}, which has changed \
             since the VM was created",
            self.subnet
        );
        Ok(NetConfig {
            tap: assigned.tap.clone(),
            mac: Some(assigned.mac),
            address,
            gateway: self.gateway,
        })
    }

    /// The bridge's name.
    #[must_use]
    pub fn bridge(&self) -> &str {
        &self.bridge
    }

    /// The address guests reach everything else through.
    #[must_use]
    pub const fn gateway(&self) -> Ipv4Addr {
        self.gateway
    }

    /// The lowest address of the subnet that a VM can have and none has:
    /// not the network's own, not the one for broadcasts, not the
    /// gateway's, and none of `used`. `None` when none is left.
    #[must_use]
    pub fn lowest_free(&self, used: &BTreeSet<Ipv4Addr>) -> Option<Cidr> {
        let first = u32::from(self.subnet.address());
        let size = 1_u64 << (32 - u32::from(self.subnet.prefix()));
        (0..size)
            .filter_map(|host| first.checked_add(u32::try_from(host).ok()?))
            .map(Ipv4Addr::from)
            .find(|address| {
                self.subnet.is_usable(*address)
                    && *address != self.gateway
                    && !used.contains(address)
            })
            .and_then(|address| Cidr::new(address, self.subnet.prefix()))
    }

    /// What a new VM with the id `id` is given: the lowest free address,
    /// a tap named after it, and the MAC that was asked for or one made
    /// from the id. `None` when no address is left.
    #[must_use]
    pub fn assign(
        &self,
        id: &str,
        mac: Option<Mac>,
        used: &BTreeSet<Ipv4Addr>,
    ) -> Option<Assigned> {
        let address = self.lowest_free(used)?;
        Some(Assigned {
            tap: self.tap_name(address.address()),
            address,
            mac: mac.unwrap_or_else(|| mac_for(id)),
        })
    }

    /// The name of the tap of the VM that has `address`: `naos-` and the
    /// address's number on the subnet.
    ///
    /// A VM's name will not do: an interface's name holds fifteen bytes.
    /// The number is one no other VM has, because the address is, and it
    /// is at most ten digits.
    fn tap_name(&self, address: Ipv4Addr) -> String {
        let number = u32::from(address) - u32::from(self.subnet.address());
        format!("{TAP_PREFIX}{number}")
    }
}

/// A MAC address for the card of the VM with the id `id`.
///
/// The first byte says it is one that was made up and not a
/// manufacturer's, and is no group's. The other five are from the id,
/// which is random, so two VMs on a network do not share one.
#[must_use]
pub fn mac_for(id: &str) -> Mac {
    let mut digits = id.bytes().filter_map(|byte| {
        char::from(byte)
            .to_digit(16)
            .and_then(|digit| u8::try_from(digit).ok())
    });
    let mut bytes = [0x02, 0, 0, 0, 0, 0];
    for byte in &mut bytes[1..] {
        let (high, low) = (digits.next().unwrap_or(0), digits.next().unwrap_or(0));
        *byte = (high << 4) | low;
    }
    Mac::from_bytes(bytes)
}

/// Whether this process holds `CAP_NET_ADMIN`, without which it can make
/// no tap.
#[must_use]
pub fn has_net_admin() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| effective_capabilities(&status))
        .is_some_and(|held| held & (1 << CAP_NET_ADMIN) != 0)
}

/// The capabilities in effect, from the text of a `/proc/<pid>/status`.
#[must_use]
pub fn effective_capabilities(status: &str) -> Option<u64> {
    let held = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))?;
    u64::from_str_radix(held.trim(), 16).ok()
}

/// Whether `name` is a name the kernel lets an interface have.
fn is_interface_name(name: &str) -> bool {
    !name.is_empty() && name.len() < libc::IFNAMSIZ && !name.contains(['/', '\0', ' '])
}

/// Whether this network namespace has an interface called `name`.
#[must_use]
pub fn interface_exists(name: &str) -> bool {
    let Ok(name) = CString::new(name) else {
        return false;
    };
    // SAFETY: `name` is a valid C string, read during the call only.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    index != 0
}

/// A request about the interface called `name`, with nothing else in it.
fn request_for(name: &str) -> Result<libc::ifreq> {
    ensure!(
        is_interface_name(name),
        "{name:?} is not a name an interface can have"
    );
    // SAFETY: `ifreq` is plain data, for which all zeros is a valid value.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in request.ifr_name.iter_mut().zip(name.bytes()) {
        // A byte reinterpreted as a C `char`, which is signed here.
        *to = from.cast_signed();
    }
    Ok(request)
}

/// Attach to the tap called `name`, making it if there is none.
fn open_tap(name: &str) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(TUN_DEVICE)
        .with_context(|| format!("Failed to open {TUN_DEVICE}"))?;
    let mut request = request_for(name)?;
    // A tap, not a tun: whole Ethernet frames. And no extra four bytes of
    // "packet information" in front of each.
    let flags = libc::IFF_TAP | libc::IFF_NO_PI;
    request.ifr_ifru.ifru_flags =
        i16::try_from(flags).context("The tap flags do not fit their field")?;
    // SAFETY: `file` is an open descriptor, and `request` is a valid
    // `ifreq` that the kernel reads and writes during the call only.
    let attached = unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF, &raw mut request) };
    if attached != 0 {
        return Err(io::Error::last_os_error()).context("TUNSETIFF");
    }
    Ok(file)
}

/// One ioctl on a tap's descriptor that takes a number.
fn tap_ioctl(tap: &File, request: libc::Ioctl, value: libc::c_ulong, what: &str) -> Result<()> {
    // SAFETY: `tap` is an open descriptor, and these requests take their
    // argument by value: nothing is read or written through a pointer.
    let done = unsafe { libc::ioctl(tap.as_raw_fd(), request, value) };
    if done != 0 {
        return Err(io::Error::last_os_error()).context(what.to_owned());
    }
    Ok(())
}

/// One ioctl on a socket that reads and writes an `ifreq`.
fn interface_ioctl(
    socket: &OwnedFd,
    request: libc::Ioctl,
    argument: &mut libc::ifreq,
    what: &str,
) -> Result<()> {
    // SAFETY: `socket` is an open descriptor, and `argument` is a valid
    // `ifreq` that the kernel reads and writes during the call only.
    let done = unsafe { libc::ioctl(socket.as_raw_fd(), request, std::ptr::from_mut(argument)) };
    if done != 0 {
        return Err(io::Error::last_os_error()).context(what.to_owned());
    }
    Ok(())
}

/// Make the tap called `name`, for this process's user, attach it to the
/// bridge called `bridge`, and bring it up.
///
/// The tap is persistent: it is there after this returns with nothing
/// attached to it, for a VMM to attach to. If any step fails the tap is
/// taken away again.
///
/// # Errors
///
/// This process lacks `CAP_NET_ADMIN`, the tap is in use, or there is no
/// such bridge.
pub fn make_tap(name: &str, bridge: &str) -> Result<()> {
    let made = (|| {
        let tap = open_tap(name)?;
        // SAFETY: getuid takes nothing and cannot fail.
        let owner = libc::c_ulong::from(unsafe { libc::getuid() });
        // Its owner may attach to it with no privilege, which is how a
        // VMM does.
        tap_ioctl(&tap, libc::TUNSETOWNER, owner, "TUNSETOWNER")?;
        tap_ioctl(&tap, libc::TUNSETPERSIST, 1, "TUNSETPERSIST")?;

        // The rest is asked of the interface by name, on any socket.
        // SAFETY: socket takes no pointers.
        let socket =
            unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if socket == -1 {
            return Err(io::Error::last_os_error()).context("socket");
        }
        // SAFETY: the call succeeded, so `socket` is a descriptor that is
        // open and that nothing else owns.
        let socket = unsafe { OwnedFd::from_raw_fd(socket) };

        let mut index = request_for(name)?;
        interface_ioctl(&socket, libc::SIOCGIFINDEX, &mut index, "SIOCGIFINDEX")?;
        let mut add = request_for(bridge)?;
        // SAFETY: SIOCGIFINDEX succeeded, so the kernel wrote the index,
        // which is the member of the union that it reads here.
        add.ifr_ifru.ifru_ifindex = unsafe { index.ifr_ifru.ifru_ifindex };
        interface_ioctl(&socket, SIOCBRADDIF, &mut add, "SIOCBRADDIF")
            .with_context(|| format!("Failed to attach it to the bridge {bridge}"))?;

        let mut flags = request_for(name)?;
        interface_ioctl(&socket, libc::SIOCGIFFLAGS, &mut flags, "SIOCGIFFLAGS")?;
        // SAFETY: SIOCGIFFLAGS succeeded, so the kernel wrote the flags,
        // which is the member of the union that is read and written here.
        unsafe {
            flags.ifr_ifru.ifru_flags |=
                i16::try_from(libc::IFF_UP).context("IFF_UP does not fit its field")?;
        }
        interface_ioctl(&socket, libc::SIOCSIFFLAGS, &mut flags, "SIOCSIFFLAGS")
    })();
    if made.is_err() {
        // Whatever of it was made.
        let _ = remove_tap(name);
    }
    made.with_context(|| format!("Failed to make the tap {name}"))
}

/// Remove the tap called `name`, if there is one. Nothing may be attached
/// to it: its VMM has ended.
///
/// # Errors
///
/// Something is attached to it, or it is not this user's.
pub fn remove_tap(name: &str) -> Result<()> {
    // Asked of a tap that does not exist, the kernel would make one.
    if !interface_exists(name) {
        return Ok(());
    }
    let removed = (|| {
        let tap = open_tap(name)?;
        // No longer persistent: it goes when this descriptor is closed.
        tap_ioctl(&tap, libc::TUNSETPERSIST, 0, "TUNSETPERSIST")
    })();
    removed.with_context(|| format!("Failed to remove the tap {name}"))?;
    if interface_exists(name) {
        bail!("The tap {name} is still there after it was removed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::net::Ipv4Addr;

    use naos_api::Mac;

    use super::{Network, effective_capabilities, mac_for};
    use crate::config::{NetworkConfig, NetworkKind};

    fn network(subnet: &str, gateway: &str) -> anyhow::Result<Network> {
        Network::new(&NetworkConfig {
            kind: NetworkKind::Bridge,
            bridge: "naos0".to_owned(),
            subnet: subnet.parse().unwrap(),
            gateway: gateway.parse().unwrap(),
        })
    }

    fn used(addresses: &[&str]) -> BTreeSet<Ipv4Addr> {
        addresses
            .iter()
            .map(|address| address.parse().unwrap())
            .collect()
    }

    fn free(network: &Network, taken: &[&str]) -> Option<String> {
        network
            .lowest_free(&used(taken))
            .map(|address| address.to_string())
    }

    #[test]
    fn the_lowest_free_address_is_given() {
        let network = network("10.0.16.0/24", "10.0.16.1").unwrap();
        // Not the network's own address, and not the gateway's.
        assert_eq!(free(&network, &[]).as_deref(), Some("10.0.16.2/24"));
        assert_eq!(
            free(&network, &["10.0.16.2"]).as_deref(),
            Some("10.0.16.3/24")
        );
        // The lowest, and not the one after the highest in use: an
        // address that was given back is given again.
        let taken = ["10.0.16.2", "10.0.16.3", "10.0.16.5"];
        assert_eq!(free(&network, &taken).as_deref(), Some("10.0.16.4/24"));
        // An address of another network that a record still has is in
        // nobody's way.
        assert_eq!(
            free(&network, &["192.168.1.2"]).as_deref(),
            Some("10.0.16.2/24")
        );
        // A gateway that is not the first address is skipped where it is.
        let network = super::tests::network("10.0.16.0/24", "10.0.16.3").unwrap();
        assert_eq!(free(&network, &[]).as_deref(), Some("10.0.16.1/24"));
        assert_eq!(
            free(&network, &["10.0.16.1", "10.0.16.2"]).as_deref(),
            Some("10.0.16.4/24")
        );
        // The subnet may be written as any address in it.
        let network = super::tests::network("10.0.16.77/24", "10.0.16.1").unwrap();
        assert_eq!(free(&network, &[]).as_deref(), Some("10.0.16.2/24"));
    }

    // Giving out every address of a subnet, one at a time as a manager
    // does, gives each once, never the network's, the broadcast's or the
    // gateway's, and then refuses.
    #[test]
    fn every_address_is_given_once_and_then_none_is_left() {
        let network = network("10.0.16.0/28", "10.0.16.1").unwrap();
        let mut given = BTreeSet::new();
        while let Some(address) = network.lowest_free(&given) {
            assert!(given.insert(address.address()), "{address} was given twice");
            assert_eq!(address.prefix(), 28);
        }
        // Sixteen addresses, less the network's, the broadcast's and the
        // gateway's.
        let expected: BTreeSet<Ipv4Addr> = (2..=14)
            .map(|host| Ipv4Addr::new(10, 0, 16, host))
            .collect();
        assert_eq!(given, expected);
        assert_eq!(network.lowest_free(&given), None);
        // One is given back, and is the one given next.
        given.remove(&Ipv4Addr::new(10, 0, 16, 9));
        assert_eq!(free(&network, &[]).as_deref(), Some("10.0.16.2/28"));
        let next = network.lowest_free(&given).unwrap();
        assert_eq!(next.to_string(), "10.0.16.9/28");
    }

    // What a manager finds when it starts is the records, and the next
    // address follows from them alone: nothing else is kept.
    #[test]
    fn what_is_free_follows_from_what_the_records_have() {
        let network = network("10.0.16.0/24", "10.0.16.1").unwrap();
        let records = ["10.0.16.4", "10.0.16.2"];
        let before = network.lowest_free(&used(&records));
        let after_a_restart = network.lowest_free(&used(&records));
        assert_eq!(before, after_a_restart);
        assert_eq!(before.unwrap().to_string(), "10.0.16.3/24");
    }

    #[test]
    fn a_subnet_with_no_room_gives_nothing() {
        // Two addresses that are both usable, and one is the gateway's.
        let link = network("10.0.16.0/31", "10.0.16.0").unwrap();
        assert_eq!(free(&link, &[]).as_deref(), Some("10.0.16.1/31"));
        assert_eq!(free(&link, &["10.0.16.1"]), None);
        // Four addresses: the network's, the gateway's, one for a VM, and
        // the broadcast's.
        let small = network("10.0.16.0/30", "10.0.16.1").unwrap();
        assert_eq!(free(&small, &[]).as_deref(), Some("10.0.16.2/30"));
        assert_eq!(free(&small, &["10.0.16.2"]), None);
        // The highest subnet there is does not run past the last address.
        let top = network("255.255.255.252/30", "255.255.255.253").unwrap();
        assert_eq!(free(&top, &[]).as_deref(), Some("255.255.255.254/30"));
        assert_eq!(free(&top, &["255.255.255.254"]), None);
    }

    #[test]
    fn a_gateway_must_be_an_address_on_the_subnet() {
        for (subnet, gateway) in [
            ("10.0.16.0/24", "10.0.17.1"),
            // The network's own address, and the one for broadcasts.
            ("10.0.16.0/24", "10.0.16.0"),
            ("10.0.16.0/24", "10.0.16.255"),
        ] {
            let said = format!("{:#}", network(subnet, gateway).unwrap_err());
            assert_eq!(
                said,
                format!("the gateway {gateway} is not an address on the subnet {subnet}")
            );
        }
        let long = Network::new(&NetworkConfig {
            kind: NetworkKind::Bridge,
            bridge: "a-name-of-sixteen".to_owned(),
            subnet: "10.0.16.0/24".parse().unwrap(),
            gateway: "10.0.16.1".parse().unwrap(),
        });
        assert!(format!("{:#}", long.unwrap_err()).contains("is not a name a bridge can have"));
    }

    #[test]
    fn a_vm_is_given_an_address_a_tap_named_after_it_and_a_mac() {
        let network = network("10.0.16.0/24", "10.0.16.1").unwrap();
        let id = "0b9f6c1e-5d1c-4c5e-9d57-2f1f0a6f3c11";
        let first = network.assign(id, None, &used(&[])).unwrap();
        assert_eq!(first.address.to_string(), "10.0.16.2/24");
        assert_eq!(first.tap, "naos-2");
        assert_eq!(first.mac.to_string(), "02:0b:9f:6c:1e:5d");
        assert_eq!(first.mac, mac_for(id));
        // The MAC that was asked for is the one it has.
        let asked: Mac = "02:00:00:12:34:56".parse().unwrap();
        let second = network
            .assign(id, Some(asked), &used(&["10.0.16.2"]))
            .unwrap();
        assert_eq!((second.tap.as_str(), second.mac), ("naos-3", asked));
        // The longest name a tap can get fits an interface's.
        let wide = super::tests::network("0.0.0.0/1", "0.0.0.1").unwrap();
        assert!(wide.tap_name(Ipv4Addr::new(127, 255, 255, 254)).len() < libc::IFNAMSIZ);
        // And none is given when no address is left.
        let small = super::tests::network("10.0.16.0/30", "10.0.16.1").unwrap();
        assert_eq!(small.assign(id, None, &used(&["10.0.16.2"])), None);
    }

    #[test]
    fn a_vmm_is_told_of_the_card_with_the_networks_gateway() {
        let network = network("10.0.16.0/24", "10.0.16.1").unwrap();
        let assigned = network.assign("0b9f6c1e", None, &used(&[])).unwrap();
        let card = network.card(&assigned).unwrap();
        assert_eq!(card.tap, "naos-2");
        assert_eq!(card.mac, Some(assigned.mac));
        assert_eq!(card.address.to_string(), "10.0.16.2/24");
        assert_eq!(card.gateway, Ipv4Addr::new(10, 0, 16, 1));

        // A network that has changed since: another subnet, another
        // prefix, or a gateway that is now where the VM was.
        for (subnet, gateway) in [
            ("10.0.17.0/24", "10.0.17.1"),
            ("10.0.16.0/25", "10.0.16.1"),
            ("10.0.16.0/24", "10.0.16.2"),
        ] {
            let changed = super::tests::network(subnet, gateway).unwrap();
            let said = format!("{:#}", changed.card(&assigned).unwrap_err());
            assert!(
                said.starts_with("the VM's address 10.0.16.2/24 is not one of the network"),
                "{said}"
            );
        }
    }

    #[test]
    fn a_made_mac_is_one_machines_own_and_differs_between_vms() {
        let one = mac_for("0b9f6c1e-5d1c-4c5e-9d57-2f1f0a6f3c11");
        let two = mac_for("7a3e1f00-5d1c-4c5e-9d57-2f1f0a6f3c11");
        assert_ne!(one, two);
        for mac in [one, two, mac_for(""), mac_for("not hex at all")] {
            // Made up, and one machine's: not a group's.
            assert_eq!(mac.bytes()[0], 0x02, "{mac}");
        }
        assert_eq!(mac_for("").to_string(), "02:00:00:00:00:00");
    }

    #[test]
    fn the_capabilities_in_effect_are_read_from_a_status() {
        let status = "Name:\tnaosd\nCapPrm:\t0000000000001000\nCapEff:\t0000000000001000\n";
        assert_eq!(effective_capabilities(status), Some(1 << 12));
        assert_eq!(
            effective_capabilities("CapEff:\t0000000000000000\n"),
            Some(0)
        );
        assert_eq!(effective_capabilities("Name:\tnaosd\n"), None);
    }
}
