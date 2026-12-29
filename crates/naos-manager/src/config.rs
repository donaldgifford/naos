//! The manager's own configuration: `naosd.toml`.
//!
//! Everything in it has a default but the network. With no network the
//! manager runs VMs that have no cards.
//!
//! ```toml
//! vmm = "/usr/bin/naos-linux"
//!
//! [network]
//! kind = "bridge"
//! bridge = "naos0"
//! subnet = "10.0.16.0/24"
//! gateway = "10.0.16.1"
//! ```

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use naos_api::Cidr;
use serde::Deserialize;

/// Where the configuration is read from when no other file is named.
pub const DEFAULT_PATH: &str = "/etc/naos/naosd.toml";

/// What `naosd.toml` says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The naos-linux binary to run VMs with.
    #[serde(default)]
    pub vmm: Option<PathBuf>,
    /// The network a VM's card is on, if VMs are to have cards.
    #[serde(default)]
    pub network: Option<NetworkConfig>,
}

/// The one network of a host: where a VM that asks for a card gets it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    /// What sort of network it is.
    pub kind: NetworkKind,
    /// The bridge that each VM's tap is attached to. The host makes it.
    pub bridge: String,
    /// The addresses VMs are given: a network and the length of its
    /// prefix.
    pub subnet: Cidr,
    /// The address on that network that guests reach everything else
    /// through, which is the bridge's own.
    pub gateway: Ipv4Addr,
}

/// The sorts of network there are. One, so far: it is written down so
/// that another can be added without changing what a file already says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkKind {
    /// A bridge on the host, with a tap for each VM.
    Bridge,
}

impl Config {
    /// Read the configuration from the text of a file.
    ///
    /// # Errors
    ///
    /// It is not TOML, a key is not one the manager knows, or a value is
    /// not what its key takes. The error says which, and where.
    pub fn parse(text: &str) -> Result<Self> {
        toml::from_str(text).map_err(|error| anyhow::anyhow!("{}", error.to_string().trim_end()))
    }

    /// Read the configuration at `path`.
    ///
    /// With `named`, the file was asked for and must be there. Without,
    /// it is the default one, and a host that has none has every default.
    ///
    /// # Errors
    ///
    /// The file cannot be read, or what [`Config::parse`] refuses. The
    /// error names the file.
    pub fn read(path: &Path, named: bool) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if !named && error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to read {}", path.display()));
            }
        };
        Self::parse(&text).with_context(|| format!("{} is not a configuration", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::path::PathBuf;

    use super::{Config, NetworkKind};

    const WHOLE: &str = r#"
        vmm = "/usr/bin/naos-linux"

        [network]
        kind = "bridge"
        bridge = "naos0"
        subnet = "10.0.16.0/24"
        gateway = "10.0.16.1"
    "#;

    #[test]
    fn a_file_says_the_vmm_and_the_network() {
        let config = Config::parse(WHOLE).unwrap();
        assert_eq!(config.vmm, Some(PathBuf::from("/usr/bin/naos-linux")));
        let network = config.network.unwrap();
        assert_eq!(network.kind, NetworkKind::Bridge);
        assert_eq!(network.bridge, "naos0");
        assert_eq!(network.subnet.to_string(), "10.0.16.0/24");
        assert_eq!(network.gateway, Ipv4Addr::new(10, 0, 16, 1));
        // Nothing in it is needed.
        assert_eq!(Config::parse("").unwrap(), Config::default());
        assert_eq!(Config::default().network, None);
    }

    fn why(text: &str) -> String {
        format!("{:#}", Config::parse(text).unwrap_err())
    }

    // The example that is shipped is one naosd reads.
    #[test]
    fn the_example_is_a_configuration() {
        let example = include_str!("../../../dist/naosd.toml");
        let config = Config::parse(example).unwrap();
        assert_eq!(config.vmm, Some(PathBuf::from("/usr/local/bin/naos-linux")));
        assert_eq!(config.network, Config::parse(WHOLE).unwrap().network);
        crate::net::Network::new(&config.network.unwrap()).unwrap();
    }

    #[test]
    fn an_unknown_key_is_an_error_that_names_it() {
        let said = why("vmn = \"/usr/bin/naos-linux\"\n");
        assert!(said.contains("unknown field `vmn`"), "{said}");
        assert!(said.contains("line 1"), "{said}");
        let said = why(&WHOLE.replace("gateway =", "gateways ="));
        assert!(said.contains("unknown field `gateways`"), "{said}");
        // A network has to say all of what it is.
        let said = why("[network]\nkind = \"bridge\"\nbridge = \"naos0\"\n");
        assert!(said.contains("missing field `subnet`"), "{said}");
        let said =
            why("[network]\nbridge = \"b\"\nsubnet = \"10.0.0.0/24\"\ngateway = \"10.0.0.1\"\n");
        assert!(said.contains("missing field `kind`"), "{said}");
    }

    #[test]
    fn a_value_that_is_not_what_its_key_takes_is_an_error() {
        let said = why(&WHOLE.replace("\"bridge\"", "\"vxlan\""));
        assert!(said.contains("unknown variant `vxlan`"), "{said}");
        let said = why(&WHOLE.replace("10.0.16.0/24", "10.0.16.0"));
        assert!(
            said.contains("expected an address and a prefix length"),
            "{said}"
        );
        let said = why(&WHOLE.replace("\"10.0.16.1\"", "\"the-gateway\""));
        assert!(said.contains("invalid IPv4 address"), "{said}");
        let said = why("vmm = 3\n");
        assert!(said.contains("invalid type"), "{said}");
        assert_ne!(why("vmm = "), "");
    }

    #[test]
    fn the_default_file_may_be_missing_and_a_named_one_may_not() {
        let missing = std::env::temp_dir().join(format!("naosd-none-{}.toml", std::process::id()));
        assert_eq!(Config::read(&missing, false).unwrap(), Config::default());
        let said = format!("{:#}", Config::read(&missing, true).unwrap_err());
        assert!(said.starts_with("Failed to read "), "{said}");

        std::fs::write(&missing, "vmn = 1\n").unwrap();
        for named in [false, true] {
            let said = format!("{:#}", Config::read(&missing, named).unwrap_err());
            assert!(said.contains("is not a configuration"), "{said}");
            assert!(said.contains(missing.to_str().unwrap()), "{said}");
            assert!(said.contains("unknown field `vmn`"), "{said}");
        }
        std::fs::write(&missing, WHOLE).unwrap();
        assert!(Config::read(&missing, false).unwrap().network.is_some());
        std::fs::remove_file(&missing).unwrap();
    }
}
