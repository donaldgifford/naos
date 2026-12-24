//! CLI entry point for naos-linux.
//!
//! Parses the arguments (kernel, memory size, initramfs, command line, disk),
//! builds the VMM, and runs it. Errors propagate via anyhow and are
//! printed to stderr on exit.

use std::path::PathBuf;

use std::fs::OpenOptions;

use anyhow::{Context, Result};
use clap::Parser;

mod boot;
mod event_loop;
mod kernel;
mod memory;
mod mmio;
mod serial;
mod stdin;
mod term;
mod vcpu;
mod virtio;
mod vmm;

use virtio::block::{Block, CacheMode, EngineKind};
use virtio::device::VirtioDevice;
use virtio::net::tap::Tap;
use virtio::net::{Mac, Net};
use virtio::test_device::TestDevice;

/// Kernel command line when there is no initramfs. The kernel finds no init
/// and panics; `panic=1 reboot=k` turns that into a reset, which ends the VM.
const CMDLINE: &str = "console=ttyS0 reboot=k panic=1 pci=off";

/// Kernel command line with an initramfs. `rdinit=/init` names the program to
/// run from it. `panic=1 reboot=k` is here too: a guest that panics, because
/// its init failed for example, would otherwise spin forever with naos
/// waiting on it. The reset ends the VM, and the panic stays on the terminal.
const CMDLINE_WITH_INITRAMFS: &str = "console=ttyS0 reboot=k panic=1 pci=off rdinit=/init";

/// naos-linux: minimum viable KVM-based hypervisor.
///
/// Boots a vmlinux ELF kernel under KVM with its serial console on this
/// terminal: output goes to stdout, and what you type goes to the guest.
/// Press Ctrl-a x to stop the VM, and Ctrl-a Ctrl-a to send a Ctrl-a.
///
/// Without an initramfs the kernel panics when it cannot find an init
/// process, and naos exits 0.
#[derive(Parser, Debug)]
#[command(name = "naos-linux")]
struct Args {
    /// Path to a vmlinux ELF file.
    #[arg(long)]
    kernel: PathBuf,

    /// Guest RAM in MiB.
    #[arg(long, default_value_t = 256)]
    mem: u64,

    /// Path to an initramfs: a cpio archive, optionally compressed. The kernel
    /// unpacks it and runs /init from it.
    #[arg(long)]
    initramfs: Option<PathBuf>,

    /// Kernel command line. The default depends on --initramfs:
    /// "console=ttyS0 reboot=k panic=1 pci=off" without one, and
    /// "console=ttyS0 reboot=k panic=1 pci=off rdinit=/init" with one.
    #[arg(long)]
    cmdline: Option<String>,

    /// Path to a raw disk image. The guest sees it as /dev/vda, and its
    /// writes go to the file. The kernel is told to use it as its root file
    /// system ("root=/dev/vda rw"), which it does unless an initramfs or a
    /// later root= in --cmdline says otherwise.
    #[arg(long, visible_alias = "rootfs", value_name = "PATH")]
    drive: Option<PathBuf>,

    /// How the disk's requests are served. "uring" hands them to the kernel
    /// through `io_uring` and does not wait for each. "sync" does one at a
    /// time, and works on hosts that do not allow `io_uring`.
    #[arg(long, value_enum, default_value = "uring", value_name = "ENGINE")]
    drive_engine: EngineKind,

    /// Whether the host caches the disk's data. "buffered" goes through the
    /// host's page cache. "direct" goes straight to the storage, which suits
    /// an image on a block device or on network storage.
    #[arg(long, value_enum, default_value = "buffered", value_name = "MODE")]
    drive_cache: CacheMode,

    /// Give the guest a network card connected to the host tap device
    /// NAME. The tap must exist and belong to you: "just net-up" makes one
    /// called naos-tap0.
    #[arg(long, value_name = "NAME")]
    tap: Option<String>,

    /// The network card's MAC address, like 02:00:00:12:34:56. The default
    /// is made from the tap's name, so it is the same on every run.
    #[arg(long, requires = "tap", value_name = "ADDRESS")]
    mac: Option<Mac>,

    /// Give the guest the loopback virtio device that naos's own tests use.
    /// Hidden from --help: no guest has a driver for it.
    #[arg(long, hide = true)]
    virtio_test_device: bool,
}

/// Kernel parameters that make the disk the root file system, writable.
/// The disk is always the first virtio-blk device, so it is `vda`.
const ROOT_ON_DISK: &str = "root=/dev/vda rw";

/// The kernel parameter that gives the network card its address, so that
/// the guest is on the network before its init runs. The fields are
/// `ip=<guest>:<server>:<gateway>:<netmask>:<hostname>:<device>:<autoconf>`:
/// the guest is 10.0.15.2 and reaches everything else through 10.0.15.1,
/// the host's end of the tap that `just net-up` makes. The two share a
/// network of four addresses (a /30), and `off` means the kernel asks
/// nobody for anything.
const IP_ON_TAP: &str = "ip=10.0.15.2::10.0.15.1:255.255.255.252::eth0:off";

impl Args {
    /// The command line to boot with: the user's, or the default for this
    /// kind of boot.
    ///
    /// With a disk, the parameters that make it the root file system go in
    /// front, and with a network card the one that gives it its address. In
    /// front, because the kernel hands whatever follows a `--` to init, and
    /// because the last `root=` or `ip=` wins, so the user's does.
    fn cmdline(&self) -> String {
        let cmdline = match (&self.cmdline, &self.initramfs) {
            (Some(cmdline), _) => cmdline,
            (None, Some(_)) => CMDLINE_WITH_INITRAMFS,
            (None, None) => CMDLINE,
        };
        let mut parts = Vec::new();
        if self.drive.is_some() {
            parts.push(ROOT_ON_DISK);
        }
        if self.tap.is_some() {
            parts.push(IP_ON_TAP);
        }
        parts.push(cmdline);
        parts.join(" ")
    }
}

fn main() -> Result<()> {
    let args = Args::parse();

    // The disk goes first, so that it is always in the first device slot.
    let mut devices: Vec<Box<dyn VirtioDevice>> = Vec::new();
    if let Some(path) = &args.drive {
        let image = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("Failed to open the disk image {}", path.display()))?;
        devices.push(Box::new(Block::new(
            image,
            args.drive_engine,
            args.drive_cache,
        )?));
    }
    if let Some(tap) = &args.tap {
        let mac = args.mac.unwrap_or_else(|| Mac::for_tap(tap));
        let backend = Tap::attach(tap)?;
        devices.push(Box::new(Net::new(mac, Box::new(backend))));
    }
    if args.virtio_test_device {
        devices.push(Box::new(TestDevice::default()));
    }

    let vmm = vmm::Vmm::new(
        &args.kernel,
        args.initramfs.as_deref(),
        args.mem,
        &args.cmdline(),
        devices,
    )?;

    vmm.run()
}

#[cfg(test)]
mod tests {
    use super::{Args, CacheMode, EngineKind};
    use clap::Parser;
    use std::path::PathBuf;

    #[test]
    fn drive_and_rootfs_are_the_same_optional_flag() {
        let args = Args::try_parse_from(["naos-linux", "--kernel", "/k"]).unwrap();
        assert_eq!(args.drive, None);
        for flag in ["--drive", "--rootfs"] {
            let args = Args::try_parse_from(["naos-linux", "--kernel", "/k", flag, "/d"]).unwrap();
            assert_eq!(args.drive, Some(PathBuf::from("/d")), "{flag}");
        }
        // One disk: giving both is giving the flag twice.
        let both = [
            "naos-linux",
            "--kernel",
            "/k",
            "--drive",
            "/a",
            "--rootfs",
            "/b",
        ];
        assert!(Args::try_parse_from(both).is_err());
    }

    #[test]
    fn the_test_device_is_off_unless_asked_for_and_hidden_from_help() {
        use clap::CommandFactory;

        let args = Args::try_parse_from(["naos-linux", "--kernel", "/k"]).unwrap();
        assert!(!args.virtio_test_device);
        let args =
            Args::try_parse_from(["naos-linux", "--kernel", "/k", "--virtio-test-device"]).unwrap();
        assert!(args.virtio_test_device);

        let help = Args::command().render_long_help().to_string();
        assert!(help.contains("--initramfs"), "{help}");
        assert!(!help.contains("virtio"), "{help}");
        assert!(help.contains("--tap <NAME>"), "{help}");
        assert!(help.contains("--mac <ADDRESS>"), "{help}");
        // The disk flag is shown, with its other name.
        assert!(help.contains("--drive <PATH>"), "{help}");
        assert!(help.contains("rootfs"), "{help}");
    }

    #[test]
    fn a_tap_adds_a_network_card_and_a_mac_needs_one() {
        let args = Args::try_parse_from(["naos-linux", "--kernel", "/k"]).unwrap();
        assert_eq!((args.tap, args.mac), (None, None));

        let args = Args::try_parse_from(["naos-linux", "--kernel", "/k", "--tap", "t0"]).unwrap();
        assert_eq!(args.tap.as_deref(), Some("t0"));
        assert_eq!(args.mac, None);

        let with_mac = ["naos-linux", "--kernel", "/k", "--tap", "t0", "--mac"];
        let args = Args::try_parse_from(with_mac.into_iter().chain(["02:00:00:00:00:01"])).unwrap();
        assert_eq!(args.mac, Some("02:00:00:00:00:01".parse().unwrap()));
        // An address the card cannot have is refused when it is given.
        assert!(Args::try_parse_from(with_mac.into_iter().chain(["01:00:00:00:00:01"])).is_err());
        assert!(Args::try_parse_from(with_mac.into_iter().chain(["nonsense"])).is_err());

        // The name is needed, and a MAC is for a card.
        assert!(Args::try_parse_from(["naos-linux", "--kernel", "/k", "--tap"]).is_err());
        let alone = ["naos-linux", "--kernel", "/k", "--mac", "02:00:00:00:00:01"];
        assert!(Args::try_parse_from(alone).is_err());
    }

    #[test]
    fn defaults_apply_when_only_kernel_is_given() {
        let args = Args::try_parse_from(["naos-linux", "--kernel", "/k"]).unwrap();
        assert_eq!(args.kernel, PathBuf::from("/k"));
        assert_eq!(args.mem, 256);
        assert_eq!(args.initramfs, None);
        // Byte for byte what it was before --initramfs existed.
        assert_eq!(args.cmdline(), "console=ttyS0 reboot=k panic=1 pci=off");
    }

    #[test]
    fn an_initramfs_changes_the_default_cmdline() {
        let args =
            Args::try_parse_from(["naos-linux", "--kernel", "/k", "--initramfs", "/i"]).unwrap();
        assert_eq!(args.initramfs, Some(PathBuf::from("/i")));
        assert_eq!(
            args.cmdline(),
            "console=ttyS0 reboot=k panic=1 pci=off rdinit=/init"
        );
    }

    #[test]
    fn the_drive_engine_is_io_uring_unless_sync_is_asked_for() {
        let args = Args::try_parse_from(["naos-linux", "--kernel", "/k"]).unwrap();
        assert_eq!(args.drive_engine, EngineKind::Uring);
        for (name, kind) in [("uring", EngineKind::Uring), ("sync", EngineKind::Sync)] {
            let args =
                Args::try_parse_from(["naos-linux", "--kernel", "/k", "--drive-engine", name])
                    .unwrap();
            assert_eq!(args.drive_engine, kind);
        }
        assert!(
            Args::try_parse_from(["naos-linux", "--kernel", "/k", "--drive-engine", "aio"])
                .is_err()
        );
    }

    #[test]
    fn the_drive_cache_is_buffered_unless_direct_is_asked_for() {
        let args = Args::try_parse_from(["naos-linux", "--kernel", "/k"]).unwrap();
        assert_eq!(args.drive_cache, CacheMode::Buffered);
        for (name, mode) in [
            ("buffered", CacheMode::Buffered),
            ("direct", CacheMode::Direct),
        ] {
            let args =
                Args::try_parse_from(["naos-linux", "--kernel", "/k", "--drive-cache", name])
                    .unwrap();
            assert_eq!(args.drive_cache, mode);
        }
        assert!(
            Args::try_parse_from(["naos-linux", "--kernel", "/k", "--drive-cache", "none"])
                .is_err()
        );
    }

    #[test]
    fn a_drive_puts_the_root_parameters_in_front() {
        // With the default command line.
        let args = Args::try_parse_from(["naos-linux", "--kernel", "/k", "--drive", "/d"]).unwrap();
        assert_eq!(
            args.cmdline(),
            "root=/dev/vda rw console=ttyS0 reboot=k panic=1 pci=off"
        );

        // In front of the user's text: before a `--`, and before a `root=`
        // of the user's own, which the kernel then prefers.
        let args = Args::try_parse_from([
            "naos-linux",
            "--kernel",
            "/k",
            "--rootfs",
            "/d",
            "--cmdline",
            "root=/dev/vdb -- -c true",
        ])
        .unwrap();
        assert_eq!(args.cmdline(), "root=/dev/vda rw root=/dev/vdb -- -c true");

        // With an initramfs too, whose default still names its own init.
        let args = Args::try_parse_from([
            "naos-linux",
            "--kernel",
            "/k",
            "--drive",
            "/d",
            "--initramfs",
            "/i",
        ])
        .unwrap();
        assert_eq!(
            args.cmdline(),
            "root=/dev/vda rw console=ttyS0 reboot=k panic=1 pci=off rdinit=/init"
        );
    }

    #[test]
    fn a_tap_puts_the_address_parameter_in_front() {
        let address = "ip=10.0.15.2::10.0.15.1:255.255.255.252::eth0:off";
        let base = ["naos-linux", "--kernel", "/k", "--tap", "t0"];

        let args = Args::try_parse_from(base).unwrap();
        assert_eq!(
            args.cmdline(),
            format!("{address} console=ttyS0 reboot=k panic=1 pci=off")
        );

        // After the disk's parameters, and still in front of the user's,
        // whose `--` must stay last.
        let more = ["--drive", "/d", "--cmdline", "quiet ip=off -- -c true"];
        let args = Args::try_parse_from(base.into_iter().chain(more)).unwrap();
        assert_eq!(
            args.cmdline(),
            format!("root=/dev/vda rw {address} quiet ip=off -- -c true")
        );

        // No card, no address.
        let args = Args::try_parse_from(["naos-linux", "--kernel", "/k"]).unwrap();
        assert!(!args.cmdline().contains("ip="));
    }

    #[test]
    fn an_explicit_cmdline_wins_over_both_defaults() {
        for extra in [&[][..], &["--initramfs", "/i"][..]] {
            let mut argv = vec!["naos-linux", "--kernel", "/k", "--cmdline", "quiet"];
            argv.extend_from_slice(extra);
            assert_eq!(Args::try_parse_from(argv).unwrap().cmdline(), "quiet");
        }
    }

    #[test]
    fn explicit_flags_override_defaults() {
        let args = Args::try_parse_from([
            "naos-linux",
            "--kernel",
            "/k",
            "--mem",
            "512",
            "--cmdline",
            "quiet",
        ])
        .unwrap();
        assert_eq!(args.mem, 512);
        assert_eq!(args.cmdline(), "quiet");
    }

    #[test]
    fn kernel_argument_is_required() {
        assert!(Args::try_parse_from(["naos-linux"]).is_err());
    }

    #[test]
    fn non_numeric_mem_is_rejected() {
        assert!(Args::try_parse_from(["naos-linux", "--kernel", "/k", "--mem", "lots"]).is_err());
    }
}
