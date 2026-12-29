//! Building a VM from its definition.
//!
//! The definition itself, [`VmConfig`], is in `naos-api`, which the manager
//! shares: it is plain data. What is here is the part only a VMM does with
//! one, which is to open the things it names and make devices of them.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Context, Result};
pub use naos_api::config::{Cidr, ConsoleConfig, DriveConfig, NetConfig, VmConfig};

use crate::virtio::block::Block;
use crate::virtio::device::VirtioDevice;
use crate::virtio::net::tap::Tap;
use crate::virtio::net::{Mac, Net};

/// Open what the definition's devices need and make the devices.
///
/// The disk goes first, so that it is always in the first device slot.
pub fn devices(config: &VmConfig) -> Result<Vec<Box<dyn VirtioDevice>>> {
    let mut devices: Vec<Box<dyn VirtioDevice>> = Vec::new();
    if let Some(drive) = &config.drive {
        let image = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&drive.path)
            .with_context(|| format!("Failed to open the disk image {}", drive.path.display()))?;
        devices.push(Box::new(Block::new(image, drive.engine, drive.cache)?));
    }
    if let Some(net) = &config.net {
        let mac = net.mac.unwrap_or_else(|| Mac::for_tap(&net.tap));
        let backend = Tap::attach(&net.tap)?;
        devices.push(Box::new(Net::new(mac, Box::new(backend))));
    }
    Ok(devices)
}

/// Open the place the guest's output goes.
///
/// A file is appended to, so that a second run does not wipe out the
/// first one's log. A new file can be read by its owner only: a console
/// shows whatever the guest prints.
pub fn open_console(console: &ConsoleConfig) -> Result<Box<dyn Write + Send>> {
    match console {
        ConsoleConfig::Stdio => Ok(Box::new(io::stdout())),
        ConsoleConfig::File(path) => {
            let file = OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(path)
                .with_context(|| format!("Failed to open the console file {}", path.display()))?;
            Ok(Box::new(file))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use clap::ValueEnum;

    use super::{Cidr, ConsoleConfig, VmConfig, open_console};
    use crate::virtio::block::{CacheMode, EngineKind};
    use crate::virtio::net::Mac;

    /// A path in the temporary directory that no other test or run uses.
    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("naos_config_{name}_{}", std::process::id()));
        let _ = fs::remove_file(&path);
        path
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
    fn a_console_file_is_appended_to_and_private_when_new() {
        let path = scratch("console");
        let console = ConsoleConfig::File(path.clone());
        assert!(!console.is_stdio());
        assert!(ConsoleConfig::Stdio.is_stdio());

        open_console(&console)
            .unwrap()
            .write_all(b"first\n")
            .unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // A second run adds to the first one's log, and leaves the mode of
        // a file that was already there as its owner set it.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        open_console(&console)
            .unwrap()
            .write_all(b"second\n")
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first\nsecond\n");
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        fs::remove_file(&path).unwrap();

        // A file that cannot be made is an error that names it.
        let nowhere = ConsoleConfig::File(PathBuf::from("/nonexistent-dir/console.log"));
        let error = format!("{:#}", open_console(&nowhere).err().unwrap());
        assert!(error.contains("/nonexistent-dir/console.log"), "{error}");
    }

    #[test]
    fn devices_are_made_from_the_definition_disk_first() {
        // Nothing asked for, nothing made.
        let config = VmConfig::new(PathBuf::from("/k"));
        assert!(super::devices(&config).unwrap().is_empty());

        // A disk, from an image that is there.
        let image = scratch("image");
        fs::write(&image, vec![0_u8; 4096]).unwrap();
        let json = format!(
            r#"{{"kernel": "/k", "drive": {{"path": {:?}, "engine": "sync"}}}}"#,
            image.to_str().unwrap()
        );
        let devices = super::devices(&VmConfig::from_json(&json).unwrap()).unwrap();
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
            let devices = super::devices(&VmConfig::from_json(&json).unwrap()).unwrap();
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
        let error = super::devices(&VmConfig::from_json(json).unwrap())
            .err()
            .unwrap();
        assert!(
            format!("{error:#}").contains("/nonexistent.img"),
            "{error:#}"
        );

        // A tap that is not there is an error that names it.
        let json = r#"{"kernel": "/k", "net": {"tap": "naos-no-such-tap"}}"#;
        let error = super::devices(&VmConfig::from_json(json).unwrap())
            .err()
            .unwrap();
        assert!(
            format!("{error:#}").contains("naos-no-such-tap"),
            "{error:#}"
        );
    }
}
