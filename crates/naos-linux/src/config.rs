//! A VM's definition: everything that says what a VM is.
//!
//! The command line and a JSON file both produce a [`VmConfig`], and a VM
//! is built from nothing else. It is plain data: it can be read from a file
//! and written back.
//!
//! A file names its kernel and whatever else it wants to change. A field it
//! leaves out takes the default its flag has, and a field naos does not know is an error, so
//! that a misspelt name is not silently ignored.
//!
//! ```json
//! {
//!   "kernel": "testdata/vmlinux",
//!   "memory_mib": 256,
//!   "drive": { "path": "testdata/rootfs.ext4" },
//!   "net": { "tap": "naos-tap0", "address": "10.0.15.2/30", "gateway": "10.0.15.1" },
//!   "console": { "file": "/var/log/naos/web.log" }
//! }
//! ```

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::virtio::block::{Block, CacheMode, EngineKind};
use crate::virtio::device::VirtioDevice;
use crate::virtio::net::tap::Tap;
use crate::virtio::net::{Mac, Net};

/// Kernel command line when there is no initramfs. The kernel finds no init
/// and panics; `panic=1 reboot=k` turns that into a reset, which ends the VM.
const CMDLINE: &str = "console=ttyS0 reboot=k panic=1 pci=off";

/// Kernel command line with an initramfs. `rdinit=/init` names the program to
/// run from it. `panic=1 reboot=k` is here too: a guest that panics, because
/// its init failed for example, would otherwise spin forever with naos
/// waiting on it. The reset ends the VM, and the panic stays on the terminal.
const CMDLINE_WITH_INITRAMFS: &str = "console=ttyS0 reboot=k panic=1 pci=off rdinit=/init";

/// Kernel parameters that make the disk the root file system, writable.
/// The disk is always the first virtio-blk device, so it is `vda`.
const ROOT_ON_DISK: &str = "root=/dev/vda rw";

/// Guest RAM in MiB when nothing says otherwise.
const DEFAULT_MEMORY_MIB: u64 = 256;

/// The guest's address when nothing says otherwise: the one left on the
/// link that `just net-up` makes, whose other end, the host's, is the
/// gateway.
const DEFAULT_ADDRESS: Cidr = Cidr {
    address: Ipv4Addr::new(10, 0, 15, 2),
    prefix: 30,
};
const DEFAULT_GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 15, 1);

/// What a VM is: its kernel, its memory, its devices and its console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmConfig {
    /// Path to a vmlinux ELF file.
    pub kernel: PathBuf,
    /// Path to an initramfs: a cpio archive, optionally compressed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initramfs: Option<PathBuf>,
    /// The kernel command line, in place of the default for this kind of
    /// boot. See [`VmConfig::cmdline`] for what goes in front of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
    /// Guest RAM in MiB.
    #[serde(default = "default_memory_mib")]
    pub memory_mib: u64,
    /// The disk, which the guest sees as `/dev/vda`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<DriveConfig>,
    /// The network card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<NetConfig>,
    /// Where the serial console goes.
    #[serde(default)]
    pub console: ConsoleConfig,
}

/// A disk: a raw image, and how its requests are served.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriveConfig {
    /// Path to the raw disk image. The guest's writes go to it.
    pub path: PathBuf,
    /// How the disk's requests are served.
    #[serde(default)]
    pub engine: EngineKind,
    /// Whether the host caches the disk's data.
    #[serde(default)]
    pub cache: CacheMode,
}

/// A network card: the host tap its frames go to, and the guest's address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetConfig {
    /// The host tap device. It must exist and belong to the user.
    pub tap: String,
    /// The card's MAC address. Without one it is made from the tap's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<Mac>,
    /// The guest's address and the length of its network's prefix.
    #[serde(default = "default_address")]
    pub address: Cidr,
    /// The address the guest reaches everything else through.
    #[serde(default = "default_gateway")]
    pub gateway: Ipv4Addr,
}

/// Where the serial console goes.
///
/// In a file this is `"stdio"` or `{ "file": "<path>" }`. As a flag it is
/// `stdio` or `file:<path>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConsoleConfig {
    /// The terminal: output on stdout, input from stdin, and the terminal
    /// in raw mode for the length of the run.
    #[default]
    Stdio,
    /// A file that the guest's output is appended to. The guest gets no
    /// input, and the terminal is left alone.
    File(PathBuf),
}

/// An IPv4 address with the length of its network's prefix, written
/// `10.0.15.2/30`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Cidr {
    address: Ipv4Addr,
    prefix: u8,
}

fn default_memory_mib() -> u64 {
    DEFAULT_MEMORY_MIB
}

fn default_address() -> Cidr {
    DEFAULT_ADDRESS
}

fn default_gateway() -> Ipv4Addr {
    DEFAULT_GATEWAY
}

impl VmConfig {
    /// The definition of a VM that boots `kernel`, with every default.
    pub fn new(kernel: PathBuf) -> Self {
        Self {
            kernel,
            initramfs: None,
            cmdline: None,
            memory_mib: DEFAULT_MEMORY_MIB,
            drive: None,
            net: None,
            console: ConsoleConfig::default(),
        }
    }

    /// Read a definition from the JSON file at `path`.
    ///
    /// The rules of [`VmConfig::validate`] are not checked here, because
    /// flags may yet change what the file said.
    pub fn from_file(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("Failed to read the VM definition {}", path.display()))?;
        Self::from_json(&text)
            .with_context(|| format!("Failed to read the VM definition {}", path.display()))
    }

    /// Read a definition from JSON text. The error names the line, and the
    /// field when one is unknown or missing.
    pub fn from_json(text: &str) -> Result<Self> {
        Ok(serde_json::from_str(text)?)
    }

    /// Check the rules that a definition's types cannot express. An error
    /// names the field it is about.
    pub fn validate(&self) -> Result<()> {
        if let Some(net) = &self.net {
            net.validate()?;
        }
        if let ConsoleConfig::File(path) = &self.console {
            ensure!(
                !path.as_os_str().is_empty(),
                "console.file: the path is empty"
            );
        }
        Ok(())
    }

    /// The command line to boot with: the definition's, or the default for
    /// this kind of boot.
    ///
    /// With a disk, the parameters that make it the root file system go in
    /// front, and with a network card the one that gives it its address. In
    /// front, because the kernel hands whatever follows a `--` to init, and
    /// because the last `root=` or `ip=` wins, so the user's does.
    pub fn cmdline(&self) -> String {
        let cmdline = match (&self.cmdline, &self.initramfs) {
            (Some(cmdline), _) => cmdline,
            (None, Some(_)) => CMDLINE_WITH_INITRAMFS,
            (None, None) => CMDLINE,
        };
        let mut parts = Vec::new();
        if self.drive.is_some() {
            parts.push(ROOT_ON_DISK.to_owned());
        }
        if let Some(net) = &self.net {
            parts.push(net.ip_parameter());
        }
        parts.push(cmdline.to_owned());
        parts.join(" ")
    }

    /// Open what the definition's devices need and make the devices.
    ///
    /// The disk goes first, so that it is always in the first device slot.
    pub fn devices(&self) -> Result<Vec<Box<dyn VirtioDevice>>> {
        let mut devices: Vec<Box<dyn VirtioDevice>> = Vec::new();
        if let Some(drive) = &self.drive {
            let image = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&drive.path)
                .with_context(|| {
                    format!("Failed to open the disk image {}", drive.path.display())
                })?;
            devices.push(Box::new(Block::new(image, drive.engine, drive.cache)?));
        }
        if let Some(net) = &self.net {
            let mac = net.mac.unwrap_or_else(|| Mac::for_tap(&net.tap));
            let backend = Tap::attach(&net.tap)?;
            devices.push(Box::new(Net::new(mac, Box::new(backend))));
        }
        Ok(devices)
    }
}

impl DriveConfig {
    /// A disk on the image at `path`, served in the default way.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            engine: EngineKind::default(),
            cache: CacheMode::default(),
        }
    }
}

impl NetConfig {
    /// A card on the tap called `tap`, with the default addresses.
    pub fn new(tap: String) -> Self {
        Self {
            tap,
            mac: None,
            address: DEFAULT_ADDRESS,
            gateway: DEFAULT_GATEWAY,
        }
    }

    /// The guest needs an address of its own that it can use, and a gateway
    /// it can reach without a route, which is one on its own network.
    fn validate(&self) -> Result<()> {
        let Self {
            address, gateway, ..
        } = self;
        ensure!(
            address.is_usable(address.address),
            "net.address: {address} is the first or the last address of its network, \
             which a guest cannot have"
        );
        ensure!(
            address.contains(*gateway),
            "net.gateway: {gateway} is not in the guest's network, {}",
            address.network()
        );
        ensure!(
            address.is_usable(*gateway),
            "net.gateway: {gateway} is the first or the last address of {}, \
             which a gateway cannot have",
            address.network()
        );
        ensure!(
            *gateway != address.address,
            "net.gateway: {gateway} is the guest's own address"
        );
        Ok(())
    }

    /// The kernel parameter that gives the card its address, so that the
    /// guest is on the network before its init runs. The fields are
    /// `ip=<guest>:<server>:<gateway>:<netmask>:<hostname>:<device>:<autoconf>`,
    /// and `off` means the kernel asks nobody for anything.
    fn ip_parameter(&self) -> String {
        format!(
            "ip={}::{}:{}::eth0:off",
            self.address.address,
            self.gateway,
            self.address.netmask()
        )
    }
}

impl ConsoleConfig {
    /// Whether the console is the terminal, which then also gives the guest
    /// its input.
    pub fn is_stdio(&self) -> bool {
        matches!(self, Self::Stdio)
    }

    /// Open the place the guest's output goes.
    ///
    /// A file is appended to, so that a second run does not wipe out the
    /// first one's log. A new file can be read by its owner only: a console
    /// shows whatever the guest prints.
    pub fn open(&self) -> Result<Box<dyn Write + Send>> {
        match self {
            Self::Stdio => Ok(Box::new(io::stdout())),
            Self::File(path) => {
                let file = OpenOptions::new()
                    .append(true)
                    .create(true)
                    .mode(0o600)
                    .open(path)
                    .with_context(|| {
                        format!("Failed to open the console file {}", path.display())
                    })?;
                Ok(Box::new(file))
            }
        }
    }
}

impl FromStr for ConsoleConfig {
    type Err = anyhow::Error;

    /// `stdio`, or `file:` and a path.
    fn from_str(text: &str) -> Result<Self> {
        match text.split_once(':') {
            None if text == "stdio" => Ok(Self::Stdio),
            Some(("file", path)) if !path.is_empty() => Ok(Self::File(PathBuf::from(path))),
            _ => bail!("expected stdio, or file: and a path, like file:/var/log/guest.log"),
        }
    }
}

impl Cidr {
    /// The prefix as a mask with that many leading one bits.
    fn mask(self) -> u32 {
        // 1 to 31, checked when the value is made, so the shift is in range.
        u32::MAX << (32 - u32::from(self.prefix))
    }

    /// The mask in the dotted form the kernel's `ip=` parameter takes.
    fn netmask(self) -> Ipv4Addr {
        Ipv4Addr::from(self.mask())
    }

    /// The network this address is in, with its first address.
    fn network(self) -> Self {
        Self {
            address: Ipv4Addr::from(u32::from(self.address) & self.mask()),
            prefix: self.prefix,
        }
    }

    /// Whether `other` is in this address's network.
    fn contains(self, other: Ipv4Addr) -> bool {
        u32::from(other) & self.mask() == u32::from(self.address) & self.mask()
    }

    /// Whether a machine on this network can have `other` as its address.
    ///
    /// The first address of a network names the network and the last one
    /// is for broadcasts. A network of two addresses (a /31) is the
    /// exception: it is a link between two machines, and both are usable.
    fn is_usable(self, other: Ipv4Addr) -> bool {
        let host = u32::from(other) & !self.mask();
        self.prefix == 31 || (host != 0 && host != !self.mask())
    }
}

impl FromStr for Cidr {
    type Err = anyhow::Error;

    /// An address, a slash and a prefix length: `10.0.15.2/30`.
    fn from_str(text: &str) -> Result<Self> {
        let (address, prefix) = text
            .split_once('/')
            .context("expected an address and a prefix length, like 10.0.15.2/30")?;
        let address = address
            .parse()
            .ok()
            .with_context(|| format!("{address:?} is not an IPv4 address, like 10.0.15.2"))?;
        // Checked here and not left to the conversion, which takes a sign.
        let digits = !prefix.is_empty() && prefix.bytes().all(|digit| digit.is_ascii_digit());
        let prefix = prefix
            .parse()
            .ok()
            .filter(|prefix| digits && (1..=31).contains(prefix))
            .with_context(|| format!("the prefix length {prefix:?} is not from 1 to 31"))?;
        Ok(Self { address, prefix })
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

impl TryFrom<String> for Cidr {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        text.parse()
    }
}

impl From<Cidr> for String {
    fn from(cidr: Cidr) -> Self {
        cidr.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use clap::ValueEnum;

    use super::{CacheMode, Cidr, ConsoleConfig, EngineKind, NetConfig, VmConfig};
    use crate::virtio::net::Mac;

    /// A path in the temporary directory that no other test or run uses.
    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("naos_config_{name}_{}", std::process::id()));
        let _ = fs::remove_file(&path);
        path
    }

    /// The error that reading `json` gives, as text.
    fn error(json: &str) -> String {
        format!("{:#}", VmConfig::from_json(json).unwrap_err())
    }

    /// The error that checking `json`'s rules gives, as text.
    fn broken_rule(json: &str) -> String {
        let config = VmConfig::from_json(json).unwrap();
        config.validate().unwrap_err().to_string()
    }

    /// A definition with a network card that has `fields`.
    fn with_net(fields: &str) -> String {
        format!(r#"{{"kernel": "/k", "net": {{"tap": "t0", {fields}}}}}"#)
    }

    #[test]
    fn a_file_with_only_a_kernel_has_every_default() {
        let config = VmConfig::from_json(r#"{"kernel": "/k"}"#).unwrap();
        assert_eq!(config, VmConfig::new(PathBuf::from("/k")));
        config.validate().unwrap();

        // A disk and a card with only what they must have.
        let json = r#"{"kernel": "/k", "drive": {"path": "/d"}, "net": {"tap": "t0"}}"#;
        let config = VmConfig::from_json(json).unwrap();
        config.validate().unwrap();
        let (drive, net) = (config.drive.unwrap(), config.net.unwrap());
        assert_eq!(drive.engine, EngineKind::Uring);
        assert_eq!(drive.cache, CacheMode::Buffered);
        assert_eq!(net, NetConfig::new("t0".to_owned()));
        assert_eq!(net.mac, None);
        assert_eq!(net.address.to_string(), "10.0.15.2/30");
        assert_eq!(net.gateway.to_string(), "10.0.15.1");
    }

    #[test]
    fn a_definition_survives_being_written_and_read_back() {
        let json = r#"{
            "kernel": "/k", "initramfs": "/i", "cmdline": "quiet", "memory_mib": 512,
            "drive": {"path": "/d", "engine": "sync", "cache": "direct"},
            "net": {"tap": "t0", "mac": "02:00:00:00:00:01",
                    "address": "192.168.7.2/24", "gateway": "192.168.7.1"},
            "console": {"file": "/c"}
        }"#;
        for json in [
            json,
            r#"{"kernel": "/k"}"#,
            r#"{"kernel": "/k", "console": "stdio"}"#,
        ] {
            let config = VmConfig::from_json(json).unwrap();
            let written = serde_json::to_string(&config).unwrap();
            assert_eq!(VmConfig::from_json(&written).unwrap(), config, "{written}");
        }
        // What was not said is not written.
        let written = serde_json::to_string(&VmConfig::new(PathBuf::from("/k"))).unwrap();
        assert_eq!(
            written,
            r#"{"kernel":"/k","memory_mib":256,"console":"stdio"}"#
        );
    }

    #[test]
    fn the_file_spells_values_as_the_flags_do() {
        for engine in EngineKind::value_variants() {
            let flag = engine.to_possible_value().unwrap();
            let json = serde_json::to_string(engine).unwrap();
            assert_eq!(json, format!("{:?}", flag.get_name()));
            assert_eq!(serde_json::from_str::<EngineKind>(&json).unwrap(), *engine);
        }
        for cache in CacheMode::value_variants() {
            let flag = cache.to_possible_value().unwrap();
            let json = serde_json::to_string(cache).unwrap();
            assert_eq!(json, format!("{:?}", flag.get_name()));
            assert_eq!(serde_json::from_str::<CacheMode>(&json).unwrap(), *cache);
        }

        let mac: Mac = "02:00:00:AB:cd:01".parse().unwrap();
        let json = serde_json::to_string(&mac).unwrap();
        assert_eq!(json, r#""02:00:00:ab:cd:01""#);
        assert_eq!(serde_json::from_str::<Mac>(&json).unwrap(), mac);

        let address: Cidr = "192.168.7.2/24".parse().unwrap();
        let json = serde_json::to_string(&address).unwrap();
        assert_eq!(json, r#""192.168.7.2/24""#);
        assert_eq!(serde_json::from_str::<Cidr>(&json).unwrap(), address);
    }

    #[test]
    fn an_unknown_field_is_an_error_that_names_it() {
        for (json, field) in [
            (r#"{"kernel": "/k", "kernal": "/x"}"#, "kernal"),
            (r#"{"kernel": "/k", "mem": 64}"#, "mem"),
            (
                r#"{"kernel": "/k", "drive": {"path": "/d", "engin": "sync"}}"#,
                "engin",
            ),
            (
                r#"{"kernel": "/k", "net": {"tap": "t0", "ip": "10.0.0.2/8"}}"#,
                "ip",
            ),
            (r#"{"kernel": "/k", "console": {"pipe": "/c"}}"#, "pipe"),
            (r#"{"kernel": "/k", "console": "tty"}"#, "tty"),
        ] {
            let error = error(json);
            assert!(error.contains(&format!("`{field}`")), "{error}");
            assert!(error.contains("line 1"), "{error}");
        }
    }

    #[test]
    fn a_missing_field_is_an_error_that_names_it() {
        for (json, field) in [
            ("{}", "kernel"),
            (r#"{"kernel": "/k", "drive": {}}"#, "path"),
            (
                r#"{"kernel": "/k", "net": {"mac": "02:00:00:00:00:01"}}"#,
                "tap",
            ),
            (
                r#"{"kernel": "/k", "net": {"address": "10.0.0.2/8"}}"#,
                "tap",
            ),
            (r#"{"kernel": "/k", "net": {"gateway": "10.0.0.1"}}"#, "tap"),
        ] {
            let error = error(json);
            assert!(
                error.contains(&format!("missing field `{field}`")),
                "{error}"
            );
        }
    }

    #[test]
    fn a_bad_value_is_an_error_that_names_the_line() {
        for (value, says) in [
            (r#""memory_mib": "lots""#, "invalid type"),
            (r#""memory_mib": -1"#, "invalid value"),
            (
                r#""drive": {"path": "/d", "engine": "aio"}"#,
                "unknown variant `aio`",
            ),
            (
                r#""drive": {"path": "/d", "cache": "none"}"#,
                "unknown variant `none`",
            ),
            (
                r#""net": {"tap": "t0", "mac": "01:00:00:00:00:01"}"#,
                "multicast",
            ),
            (r#""net": {"tap": "t0", "mac": "nonsense"}"#, "hexadecimal"),
            (
                r#""net": {"tap": "t0", "address": "10.0.15.2"}"#,
                "prefix length",
            ),
            (
                r#""net": {"tap": "t0", "address": "10.0.15.2/33"}"#,
                "from 1 to 31",
            ),
            (r#""net": {"tap": "t0", "gateway": "10.0.15"}"#, "IP"),
            (r#""console": {"file": 7}"#, "invalid type"),
        ] {
            let error = error(&format!("{{\n\"kernel\": \"/k\",\n{value}\n}}"));
            assert!(error.contains(says), "{value}: {error}");
            assert!(error.contains("line 3"), "{value}: {error}");
        }
        // Text that is not JSON at all.
        assert!(error("{\n\"kernel\": \"/k\",\n").contains("line 3"));
        assert!(error("kernel = /k").contains("line 1"));
        assert!(error("").contains("EOF"));
    }

    #[test]
    fn reading_a_file_names_the_file_in_its_errors() {
        let path = scratch("read");
        let missing = VmConfig::from_file(&path).unwrap_err();
        assert!(format!("{missing:#}").contains(path.to_str().unwrap()));

        fs::write(&path, "{\n\"kernel\": \"/k\",\n\"mem\": 1\n}").unwrap();
        let bad = format!("{:#}", VmConfig::from_file(&path).unwrap_err());
        assert!(bad.contains(path.to_str().unwrap()), "{bad}");
        assert!(bad.contains("`mem`") && bad.contains("line 3"), "{bad}");

        fs::write(&path, r#"{"kernel": "/k", "memory_mib": 64}"#).unwrap();
        assert_eq!(VmConfig::from_file(&path).unwrap().memory_mib, 64);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn an_address_is_read_and_written_with_its_prefix() {
        for text in [
            "10.0.15.2/30",
            "192.168.7.2/24",
            "10.1.2.3/8",
            "1.2.3.4/1",
            "10.0.0.1/31",
        ] {
            assert_eq!(text.parse::<Cidr>().unwrap().to_string(), text);
        }
        for bad in [
            "10.0.15.2",
            "10.0.15.2/",
            "10.0.15.2/0",
            "10.0.15.2/32",
            "10.0.15.2/+30",
            "10.0.15.2/3 0",
            "10.0.15.2/30/1",
            "10.0.15/30",
            "10.0.15.256/30",
            "/30",
            "",
            "::1/64",
        ] {
            assert!(bad.parse::<Cidr>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_address_parameter_has_the_netmask_of_the_prefix() {
        for (address, gateway, parameter) in [
            (
                "10.2.3.4/8",
                "10.0.0.1",
                "ip=10.2.3.4::10.0.0.1:255.0.0.0::eth0:off",
            ),
            (
                "192.168.7.2/24",
                "192.168.7.1",
                "ip=192.168.7.2::192.168.7.1:255.255.255.0::eth0:off",
            ),
            (
                "10.0.15.2/30",
                "10.0.15.1",
                "ip=10.0.15.2::10.0.15.1:255.255.255.252::eth0:off",
            ),
            (
                "10.0.15.6/30",
                "10.0.15.5",
                "ip=10.0.15.6::10.0.15.5:255.255.255.252::eth0:off",
            ),
            (
                "10.0.15.9/31",
                "10.0.15.8",
                "ip=10.0.15.9::10.0.15.8:255.255.255.254::eth0:off",
            ),
            (
                "172.16.5.5/12",
                "172.31.255.254",
                "ip=172.16.5.5::172.31.255.254:255.240.0.0::eth0:off",
            ),
        ] {
            let json = with_net(&format!(
                r#""address": "{address}", "gateway": "{gateway}""#
            ));
            let config = VmConfig::from_json(&json).unwrap();
            config.validate().unwrap();
            assert_eq!(config.net.unwrap().ip_parameter(), parameter);
        }
    }

    #[test]
    fn the_guest_needs_an_address_it_can_use() {
        // The network's own address, and its broadcast address.
        for address in [
            "10.0.15.0/30",
            "10.0.15.3/30",
            "192.168.7.0/24",
            "192.168.7.255/24",
        ] {
            let json = with_net(&format!(
                r#""address": "{address}", "gateway": "10.0.15.1""#
            ));
            let error = broken_rule(&json);
            assert!(error.starts_with("net.address:"), "{address}: {error}");
        }
    }

    #[test]
    fn the_gateway_must_be_another_machine_on_the_guests_network() {
        for (address, gateway, says) in [
            // Outside the network: the default gateway, and a near miss.
            (
                "192.168.7.2/24",
                "10.0.15.1",
                "not in the guest's network, 192.168.7.0/24",
            ),
            (
                "10.0.15.6/30",
                "10.0.15.1",
                "not in the guest's network, 10.0.15.4/30",
            ),
            (
                "10.0.15.2/30",
                "10.0.15.5",
                "not in the guest's network, 10.0.15.0/30",
            ),
            // The guest itself.
            ("10.0.15.2/30", "10.0.15.2", "the guest's own address"),
            ("10.0.15.9/31", "10.0.15.9", "the guest's own address"),
            // The network's own address, and its broadcast address.
            ("10.0.15.2/30", "10.0.15.0", "the first or the last"),
            ("10.0.15.2/30", "10.0.15.3", "the first or the last"),
        ] {
            let json = with_net(&format!(
                r#""address": "{address}", "gateway": "{gateway}""#
            ));
            let error = broken_rule(&json);
            assert!(
                error.starts_with("net.gateway:"),
                "{address} {gateway}: {error}"
            );
            assert!(error.contains(says), "{address} {gateway}: {error}");
        }
        // A link of two addresses has no first and last to keep free.
        let json = with_net(r#""address": "10.0.15.9/31", "gateway": "10.0.15.8""#);
        VmConfig::from_json(&json).unwrap().validate().unwrap();
        let json = with_net(r#""address": "10.0.15.8/31", "gateway": "10.0.15.9""#);
        VmConfig::from_json(&json).unwrap().validate().unwrap();
    }

    #[test]
    fn a_console_file_needs_a_path() {
        let error = broken_rule(r#"{"kernel": "/k", "console": {"file": ""}}"#);
        assert!(error.starts_with("console.file:"), "{error}");
    }

    #[test]
    fn a_console_file_is_appended_to_and_private_when_new() {
        let path = scratch("console");
        let console = ConsoleConfig::File(path.clone());
        assert!(!console.is_stdio());
        assert!(ConsoleConfig::Stdio.is_stdio());

        console.open().unwrap().write_all(b"first\n").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // A second run adds to the first one's log, and leaves the mode of
        // a file that was already there as its owner set it.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        console.open().unwrap().write_all(b"second\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first\nsecond\n");
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        fs::remove_file(&path).unwrap();

        // A file that cannot be made is an error that names it.
        let nowhere = ConsoleConfig::File(PathBuf::from("/nonexistent-dir/console.log"));
        let error = format!("{:#}", nowhere.open().err().unwrap());
        assert!(error.contains("/nonexistent-dir/console.log"), "{error}");
    }

    #[test]
    fn devices_are_made_from_the_definition_disk_first() {
        // Nothing asked for, nothing made.
        let config = VmConfig::new(PathBuf::from("/k"));
        assert!(config.devices().unwrap().is_empty());

        // A disk, from an image that is there.
        let image = scratch("image");
        fs::write(&image, vec![0_u8; 4096]).unwrap();
        let json = format!(
            r#"{{"kernel": "/k", "drive": {{"path": {:?}, "engine": "sync"}}}}"#,
            image.to_str().unwrap()
        );
        let devices = VmConfig::from_json(&json).unwrap().devices().unwrap();
        assert_eq!(devices.len(), 1);
        // 2 is a block device (VIRTIO_ID_BLOCK).
        assert_eq!(devices[0].device_type(), 2);
        drop(devices);

        // The disk is served the way the definition says. Only the
        // `io_uring` engine has an event of its own for the event loop, and
        // only direct I/O opens the image with `O_DIRECT`.
        fs::write(&image, vec![0_u8; 4096]).unwrap();
        let open_flags = || {
            fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|fd| fs::read_link(fd).is_ok_and(|target| target == image))
                .map(|fd| {
                    let name = fd.file_name().unwrap().to_str().unwrap();
                    let info = fs::read_to_string(format!("/proc/self/fdinfo/{name}")).unwrap();
                    let flags = info.lines().find_map(|line| line.strip_prefix("flags:"));
                    i32::from_str_radix(flags.unwrap().trim(), 8).unwrap()
                })
                .collect::<Vec<_>>()
        };
        for (engine, cache) in [
            ("sync", "buffered"),
            ("uring", "buffered"),
            ("sync", "direct"),
            ("uring", "direct"),
        ] {
            let json = format!(
                r#"{{"kernel": "/k", "drive": {{"path": {:?}, "engine": "{engine}", "cache": "{cache}"}}}}"#,
                image.to_str().unwrap()
            );
            let devices = VmConfig::from_json(&json).unwrap().devices().unwrap();
            assert_eq!(devices[0].event().is_some(), engine == "uring", "{engine}");
            let flags = open_flags();
            assert!(!flags.is_empty(), "the image is not open");
            for flags in flags {
                assert_eq!(flags & libc::O_DIRECT != 0, cache == "direct", "{cache}");
            }
        }
        fs::remove_file(&image).unwrap();

        // An image that is not there is an error that names it, and it is
        // met before the tap is, since the disk goes first.
        let json = r#"{"kernel": "/k", "drive": {"path": "/nonexistent.img"},
                       "net": {"tap": "naos-no-such-tap"}}"#;
        let error = VmConfig::from_json(json).unwrap().devices().err().unwrap();
        assert!(
            format!("{error:#}").contains("/nonexistent.img"),
            "{error:#}"
        );

        // A tap that is not there is an error that names it.
        let json = r#"{"kernel": "/k", "net": {"tap": "naos-no-such-tap"}}"#;
        let error = VmConfig::from_json(json).unwrap().devices().err().unwrap();
        assert!(
            format!("{error:#}").contains("naos-no-such-tap"),
            "{error:#}"
        );
    }
}
