//! A network card's hardware address.

use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// A network card's hardware address.
///
/// A definition file holds it as the text the flag takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Mac([u8; 6]);

impl Mac {
    /// The address made of these six bytes, as they are. Nothing is
    /// checked: reading one from text is what refuses an address a card
    /// cannot have.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 6]) -> Self {
        Self(bytes)
    }

    /// The six bytes, in the order they go on the wire.
    #[must_use]
    pub const fn bytes(self) -> [u8; 6] {
        self.0
    }

    /// The address for the card on the tap called `name`: the same one
    /// every time, so that a guest keeps its address from run to run.
    ///
    /// The first byte is 0x02, which marks an address somebody made up
    /// (locally administered) for one card (unicast). The rest is a hash
    /// of the name: FNV-1a, written out here because the standard
    /// library's hasher may give different values in its next release.
    #[must_use]
    pub fn for_tap(name: &str) -> Self {
        const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0000_0100_0000_01b3;

        let hash = name.bytes().fold(OFFSET_BASIS, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(PRIME)
        });
        let hash = hash.to_be_bytes();
        Self([0x02, hash[3], hash[4], hash[5], hash[6], hash[7]])
    }
}

impl FromStr for Mac {
    type Err = anyhow::Error;

    /// Six bytes in hexadecimal with colons between: `02:00:00:12:34:56`.
    fn from_str(text: &str) -> Result<Self> {
        let mut bytes = [0_u8; 6];
        let mut parts = text.split(':');
        for byte in &mut bytes {
            let part = parts.next().unwrap_or_default();
            // Checked here and not left to the conversion below, which
            // would take a sign for a digit.
            if part.len() != 2 || !part.bytes().all(|digit| digit.is_ascii_hexdigit()) {
                bail!("expected six two-digit hexadecimal bytes, like 02:00:00:12:34:56");
            }
            *byte = u8::from_str_radix(part, 16)
                .ok()
                .context("expected six two-digit hexadecimal bytes, like 02:00:00:12:34:56")?;
        }
        if parts.next().is_some() {
            bail!("expected six two-digit hexadecimal bytes, like 02:00:00:12:34:56");
        }
        // The lowest bit of the first byte marks a group address. A card
        // cannot have one as its own.
        if bytes[0] & 1 != 0 {
            bail!("this is a multicast address, which a network card cannot have");
        }
        // Linux will not bring up a card whose address is all zeros.
        if bytes == [0; 6] {
            bail!("the all-zero address is not one a network card can have");
        }
        Ok(Self(bytes))
    }
}

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes: Vec<_> = self.0.iter().map(|byte| format!("{byte:02x}")).collect();
        f.write_str(&bytes.join(":"))
    }
}

impl TryFrom<String> for Mac {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        text.parse()
    }
}

impl From<Mac> for String {
    fn from(mac: Mac) -> Self {
        mac.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::Mac;

    #[test]
    fn a_mac_parses_and_prints_the_same() {
        let mac: Mac = "02:00:5E:10:0a:ff".parse().unwrap();
        assert_eq!(mac, Mac([0x02, 0x00, 0x5E, 0x10, 0x0A, 0xFF]));
        assert_eq!(mac.to_string(), "02:00:5e:10:0a:ff");
    }

    #[test]
    fn a_malformed_mac_is_refused() {
        for text in [
            "",
            "02:00:00:00:00",
            "02:00:00:00:00:00:00",
            "02:00:00:00:00:0",
            "02:00:00:00:00:000",
            "02:00:00:00:00:zz",
            "02-00-00-00-00-00",
            "020000000000",
            "02:00:00:00:00:+1",
        ] {
            assert!(text.parse::<Mac>().is_err(), "{text:?}");
        }
    }

    #[test]
    fn an_all_zero_mac_is_refused() {
        assert!("00:00:00:00:00:00".parse::<Mac>().is_err());
        assert!("00:00:00:00:00:01".parse::<Mac>().is_ok());
    }

    #[test]
    fn a_multicast_mac_is_refused() {
        assert!("01:00:5e:00:00:01".parse::<Mac>().is_err());
        assert!("ff:ff:ff:ff:ff:ff".parse::<Mac>().is_err());
        // A real card's address, which is not locally administered, is fine.
        assert!("52:54:00:12:34:56".parse::<Mac>().is_ok());
    }

    #[test]
    fn the_mac_for_a_tap_is_stable_unicast_and_locally_administered() {
        // Pinned: a guest's address must not change with a new naos. The
        // boot test expects the same value for the same name.
        assert_eq!(Mac::for_tap("naos-tap0").to_string(), "02:df:d4:ac:ae:26");
        assert_eq!(Mac::for_tap("naos-tap0"), Mac::for_tap("naos-tap0"));
        assert_ne!(Mac::for_tap("naos-tap0"), Mac::for_tap("naos-tap1"));
        for name in [
            "",
            "a",
            "naos-tap0",
            "a-much-longer-name-than-a-tap-may-have",
        ] {
            let first = Mac::for_tap(name).0[0];
            assert_eq!(first & 0b11, 0b10, "{name:?}");
        }
    }
}
