//! The definition types, copied from `crates/naos-linux` as they are on
//! `main`, serde attributes and all. Only the `ToSchema` derives are new.

use std::net::Ipv4Addr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

fn default_memory_mib() -> u64 {
    128
}
fn default_address() -> Cidr {
    Cidr { address: Ipv4Addr::new(10, 0, 15, 2), prefix: 30 }
}
fn default_gateway() -> Ipv4Addr {
    Ipv4Addr::new(10, 0, 15, 1)
}

/// What a VM is: its kernel, its memory, its devices and its console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VmConfig {
    /// Path to a vmlinux ELF file.
    #[schema(value_type = String)]
    pub kernel: PathBuf,
    /// Path to an initramfs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub initramfs: Option<PathBuf>,
    /// The kernel command line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
    /// Guest RAM in MiB.
    #[serde(default = "default_memory_mib")]
    pub memory_mib: u64,
    /// The disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<DriveConfig>,
    /// The network card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<NetConfig>,
    /// Where the serial console goes.
    #[serde(default)]
    pub console: ConsoleConfig,
}

/// A disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DriveConfig {
    /// Path to the raw disk image.
    #[schema(value_type = String)]
    pub path: PathBuf,
    /// How the disk's requests are served.
    #[serde(default)]
    pub engine: EngineKind,
    /// Whether the host caches the disk's data.
    #[serde(default)]
    pub cache: CacheMode,
}

/// A network card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NetConfig {
    /// The host tap device.
    pub tap: String,
    /// The card's MAC address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, example = "02:00:00:00:00:01")]
    pub mac: Option<Mac>,
    /// The guest's address and prefix length.
    #[serde(default = "default_address")]
    #[schema(value_type = String, example = "10.0.15.2/30")]
    pub address: Cidr,
    /// The gateway.
    #[serde(default = "default_gateway")]
    #[schema(value_type = String, format = "ipv4")]
    pub gateway: Ipv4Addr,
}

/// Where the serial console goes: `"stdio"` or `{ "file": "<path>" }`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ConsoleConfig {
    /// The terminal.
    #[default]
    Stdio,
    /// A file.
    #[schema(value_type = String)]
    File(PathBuf),
}

/// How a disk's requests are served.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    /// Through io_uring.
    #[default]
    Uring,
    /// One at a time.
    Sync,
}

/// Whether the host caches the image's data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum CacheMode {
    /// Through the page cache.
    #[default]
    Buffered,
    /// O_DIRECT.
    Direct,
}

/// An address and prefix length, as text: `10.0.15.2/30`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Cidr {
    address: Ipv4Addr,
    prefix: u8,
}
impl TryFrom<String> for Cidr {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        let (a, p) = s.split_once('/').ok_or("no /")?;
        Ok(Self { address: a.parse().map_err(|_| "bad address")?, prefix: p.parse().map_err(|_| "bad prefix")? })
    }
}
impl From<Cidr> for String {
    fn from(c: Cidr) -> Self {
        format!("{}/{}", c.address, c.prefix)
    }
}

/// A hardware address, as text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Mac([u8; 6]);
impl TryFrom<String> for Mac {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        let mut out = [0u8; 6];
        let mut n = 0;
        for part in s.split(':') {
            if n == 6 {
                return Err("too long".into());
            }
            out[n] = u8::from_str_radix(part, 16).map_err(|_| "bad byte")?;
            n += 1;
        }
        if n == 6 { Ok(Self(out)) } else { Err("too short".into()) }
    }
}
impl From<Mac> for String {
    fn from(m: Mac) -> Self {
        m.0.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
    }
}

/// A VM, as the manager's API would return it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Vm {
    /// Its name.
    pub name: String,
    /// What it is doing.
    pub state: String,
    /// Its definition.
    pub config: VmConfig,
}

/// Why a request was refused.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ApiError {
    /// A word a client can test.
    pub code: String,
    /// The reason.
    pub message: String,
}
