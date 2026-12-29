//! CLI entry point for naos-linux.
//!
//! Turns the arguments into a VM's definition (see `config.rs`) and hands it
//! to the control thread (`control.rs`), which runs the VM. The definition
//! comes from flags, from a JSON file (`--config`), or from a file with flags
//! laid over it. The `ctl` subcommand is the client for a running naos's
//! control socket. Errors propagate via anyhow and are printed to stderr on
//! exit.

use std::net::Ipv4Addr;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

mod api;
mod boot;
mod config;
mod control;
mod event_loop;
mod kernel;
mod memory;
mod mmio;
mod serial;
mod signals;
mod stdin;
mod term;
mod vcpu;
mod virtio;
mod vm;

use config::{Cidr, ConsoleConfig, DriveConfig, NetConfig, VmConfig};
use naos_api::protocol::{self, Request, Rule};
use virtio::block::{CacheMode, EngineKind};
use virtio::net::Mac;

/// naos-linux: minimum viable KVM-based hypervisor.
///
/// Boots a vmlinux ELF kernel under KVM with its serial console on this
/// terminal: output goes to stdout, and what you type goes to the guest.
/// Press Ctrl-a x to stop the VM, and Ctrl-a Ctrl-a to send a Ctrl-a.
///
/// Without an initramfs the kernel panics when it cannot find an init
/// process, and naos exits 0.
///
/// The VM can also be defined in a JSON file, given with --config. A flag
/// then overrides what the file says.
// Every flag that defines a VM is optional, with its default in `config.rs`
// and not here, so that a flag that was not given can be told from one given
// its default: only the first leaves the file's value alone.
#[derive(Parser, Debug)]
#[command(
    name = "naos-linux",
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Answer requests on a Unix socket at PATH: see the ctl subcommand.
    /// The socket's file can be opened by you alone, and is removed when
    /// naos ends.
    #[arg(long, value_name = "PATH")]
    api_socket: Option<PathBuf>,

    /// Keep running when the guest stops. A guest that resets is booted
    /// again, one that halts leaves a stopped VM, and a VM can be deleted
    /// and another created: see the ctl subcommand. Without this naos runs
    /// one VM and ends when it does.
    #[arg(long, requires = "api_socket")]
    reusable: bool,

    /// A name for this naos, which "ctl info" repeats as "id" along with
    /// the process's pid. naos makes nothing of it: it is for whoever
    /// starts the process to tell that what answers on a socket is what
    /// they started.
    #[arg(long, value_name = "TEXT", value_parser = parse_id)]
    id: Option<String>,

    /// Read the VM's definition from a JSON file. Its fields are named in
    /// DEVELOPMENT.md. A field it leaves out takes the default of its flag.
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Path to a vmlinux ELF file. With neither this nor --config naos
    /// starts with no VM, and waits to be given one on --api-socket.
    #[arg(long)]
    kernel: Option<PathBuf>,

    /// Guest RAM in MiB [default: 256].
    #[arg(long)]
    mem: Option<u64>,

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
    /// time, and works on hosts that do not allow `io_uring` [default: uring].
    #[arg(long, value_enum, value_name = "ENGINE")]
    drive_engine: Option<EngineKind>,

    /// Whether the host caches the disk's data. "buffered" goes through the
    /// host's page cache. "direct" goes straight to the storage, which suits
    /// an image on a block device or on network storage [default: buffered].
    #[arg(long, value_enum, value_name = "MODE")]
    drive_cache: Option<CacheMode>,

    /// Give the guest a network card connected to the host tap device
    /// NAME. The tap must exist and belong to you: "just net-up" makes one
    /// called naos-tap0.
    #[arg(long, value_name = "NAME")]
    tap: Option<String>,

    /// The network card's MAC address, like 02:00:00:12:34:56. The default
    /// is made from the tap's name, so it is the same on every run. Needs a
    /// network card.
    #[arg(long, value_name = "ADDRESS")]
    mac: Option<Mac>,

    /// The guest's address and the length of its network's prefix. Needs a
    /// network card [default: 10.0.15.2/30].
    #[arg(long, value_name = "ADDRESS/PREFIX")]
    ip: Option<Cidr>,

    /// The address the guest reaches everything else through: the host's
    /// end of the tap. Needs a network card [default: 10.0.15.1].
    #[arg(long, value_name = "ADDRESS")]
    gateway: Option<Ipv4Addr>,

    /// Where the guest's serial console goes. "stdio" is this terminal.
    /// "file:" and a path appends the guest's output to that file, gives the guest no
    /// input and leaves the terminal alone, so that naos can run in the
    /// background [default: stdio].
    #[arg(long, value_name = "stdio|file:PATH")]
    console: Option<ConsoleConfig>,

    /// Give the guest the loopback virtio device that naos's own tests use.
    /// Hidden from --help: no guest has a driver for it.
    #[arg(long, hide = true)]
    virtio_test_device: bool,
}

/// What naos does other than run a VM.
#[derive(Subcommand, Debug)]
enum Command {
    /// Send one request to a running naos and print its answer.
    ///
    /// "info" prints the VM's state and definition, and "watch" prints
    /// them on one line now and again at every change, until it is
    /// interrupted or naos ends. "pause" stops the guest
    /// where it is and "resume" lets it go on. "stop" ends the VM, as
    /// pulling its plug would: it is not a request to the guest. "shutdown"
    /// ends naos.
    ///
    /// "create FILE" gives a naos that has no VM the definition in FILE,
    /// and "start" starts it. A naos started with --reusable also takes
    /// "reboot", which stops the guest and starts it again, and "delete",
    /// which forgets a VM that is stopped, or was never started, so that
    /// another can be created.
    Ctl {
        /// The socket that naos was started with.
        #[arg(long, value_name = "PATH")]
        api_socket: PathBuf,

        /// What to ask for.
        #[arg(value_enum)]
        request: Request,

        /// With create: the JSON file that holds the VM's definition. Its
        /// paths are read by naos, from the directory naos was started in.
        #[arg(value_name = "FILE")]
        definition: Option<PathBuf>,
    },
}

/// Take the name given with `--id`, if it is one.
fn parse_id(text: &str) -> Result<String, &'static str> {
    protocol::check_id(text).map(|()| text.to_owned())
}

impl Args {
    /// The VM's definition: the file's if there is one, with each flag that
    /// was given laid over it. `None` if no VM was given at all.
    fn config(&self) -> Result<Option<VmConfig>> {
        let file = self
            .config
            .as_deref()
            .map(VmConfig::from_file)
            .transpose()?;
        self.over(file)
    }

    /// Lay the flags that were given over `file`, the definition read from
    /// `--config`, and check the result.
    fn over(&self, file: Option<VmConfig>) -> Result<Option<VmConfig>> {
        let mut config = match (file, &self.kernel) {
            (Some(file), _) => file,
            (None, Some(kernel)) => VmConfig::new(kernel.clone()),
            // No VM. A flag that describes one is then a mistake, and not
            // something to drop without a word.
            (None, None) => {
                return match self.vm_flag() {
                    Some(flag) => {
                        anyhow::bail!("{flag} describes a VM: give --kernel or --config with it")
                    }
                    None => Ok(None),
                };
            }
        };

        if let Some(kernel) = &self.kernel {
            config.kernel.clone_from(kernel);
        }
        if let Some(mem) = self.mem {
            config.memory_mib = mem;
        }
        if self.initramfs.is_some() {
            config.initramfs.clone_from(&self.initramfs);
        }
        if self.cmdline.is_some() {
            config.cmdline.clone_from(&self.cmdline);
        }

        if let Some(path) = &self.drive {
            match &mut config.drive {
                Some(drive) => drive.path.clone_from(path),
                None => config.drive = Some(DriveConfig::new(path.clone())),
            }
        }
        // Without a disk these two say nothing, as they always have.
        if let Some(drive) = &mut config.drive {
            drive.engine = self.drive_engine.unwrap_or(drive.engine);
            drive.cache = self.drive_cache.unwrap_or(drive.cache);
        }

        if let Some(tap) = &self.tap {
            match &mut config.net {
                Some(net) => net.tap.clone_from(tap),
                None => config.net = Some(NetConfig::new(tap.clone())),
            }
        }
        let card_flags = [
            ("--mac", self.mac.is_some()),
            ("--ip", self.ip.is_some()),
            ("--gateway", self.gateway.is_some()),
        ];
        match &mut config.net {
            Some(net) => {
                net.mac = self.mac.or(net.mac);
                net.address = self.ip.unwrap_or(net.address);
                net.gateway = self.gateway.unwrap_or(net.gateway);
            }
            None => {
                if let Some((flag, _)) = card_flags.iter().find(|(_, given)| *given) {
                    anyhow::bail!(
                        "{flag} needs a network card: give --tap, or `net` in the definition file"
                    );
                }
            }
        }

        if let Some(console) = &self.console {
            config.console.clone_from(console);
        }

        config.validate()?;
        Ok(Some(config))
    }

    /// The first flag given that describes a VM, other than the two that
    /// can start a definition.
    fn vm_flag(&self) -> Option<&'static str> {
        [
            ("--mem", self.mem.is_some()),
            ("--initramfs", self.initramfs.is_some()),
            ("--cmdline", self.cmdline.is_some()),
            ("--drive", self.drive.is_some()),
            ("--drive-engine", self.drive_engine.is_some()),
            ("--drive-cache", self.drive_cache.is_some()),
            ("--tap", self.tap.is_some()),
            ("--mac", self.mac.is_some()),
            ("--ip", self.ip.is_some()),
            ("--gateway", self.gateway.is_some()),
            ("--console", self.console.is_some()),
        ]
        .into_iter()
        .find_map(|(flag, given)| given.then_some(flag))
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    if let Some(Command::Ctl {
        api_socket,
        request,
        definition,
    }) = &args.command
    {
        return control::ctl(api_socket, *request, definition.as_deref());
    }
    let config = args.config()?;
    if config.is_none() && args.api_socket.is_none() {
        anyhow::bail!(
            "Nothing to do: give a VM to run (--kernel or --config), or --api-socket to be \
             given one"
        );
    }
    let options = control::Options {
        api_socket: args.api_socket.as_deref(),
        rule: if args.reusable {
            Rule::Reusable
        } else {
            Rule::OneShot
        },
        id: args.id.as_deref(),
        test_device: args.virtio_test_device,
    };
    control::run(config, &options)
}

#[cfg(test)]
mod tests {
    use super::{Args, CacheMode, ConsoleConfig, EngineKind, VmConfig};
    use clap::Parser;
    use std::path::PathBuf;

    const BASE: [&str; 3] = ["naos-linux", "--kernel", "/k"];

    /// Parse `flags` after `--kernel /k`.
    fn parse(flags: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(BASE.into_iter().chain(flags.iter().copied()))
    }

    /// The definition that `flags` after `--kernel /k` give.
    fn config(flags: &[&str]) -> anyhow::Result<VmConfig> {
        Ok(parse(flags)?.over(None)?.expect("a kernel was given"))
    }

    /// The definition that `flags`, with no kernel among them unless they
    /// say so, give when laid over the file `json`.
    fn over(json: &str, flags: &[&str]) -> anyhow::Result<VmConfig> {
        let start = ["naos-linux", "--config", "unused"];
        let args = Args::try_parse_from(start.into_iter().chain(flags.iter().copied()))?;
        Ok(args
            .over(Some(VmConfig::from_json(json)?))?
            .expect("a file was given"))
    }

    #[test]
    fn drive_and_rootfs_are_the_same_optional_flag() {
        assert_eq!(config(&[]).unwrap().drive, None);
        for flag in ["--drive", "--rootfs"] {
            let drive = config(&[flag, "/d"]).unwrap().drive.unwrap();
            assert_eq!(drive.path, PathBuf::from("/d"), "{flag}");
        }
        // One disk: giving both is giving the flag twice.
        assert!(parse(&["--drive", "/a", "--rootfs", "/b"]).is_err());
    }

    #[test]
    fn the_test_device_is_off_unless_asked_for_and_hidden_from_help() {
        use clap::CommandFactory;

        assert!(!parse(&[]).unwrap().virtio_test_device);
        assert!(parse(&["--virtio-test-device"]).unwrap().virtio_test_device);

        let help = Args::command().render_long_help().to_string();
        assert!(help.contains("--initramfs"), "{help}");
        assert!(!help.contains("virtio"), "{help}");
        assert!(help.contains("--tap <NAME>"), "{help}");
        assert!(help.contains("--mac <ADDRESS>"), "{help}");
        assert!(help.contains("--ip <ADDRESS/PREFIX>"), "{help}");
        assert!(help.contains("--gateway <ADDRESS>"), "{help}");
        assert!(help.contains("--config <FILE>"), "{help}");
        assert!(help.contains("--console <stdio|file:PATH>"), "{help}");
        // The disk flag is shown, with its other name.
        assert!(help.contains("--drive <PATH>"), "{help}");
        assert!(help.contains("rootfs"), "{help}");
        // The defaults are still shown, though clap no longer holds them.
        for default in ["256", "uring", "buffered", "10.0.15.2/30", "stdio"] {
            assert!(help.contains(&format!("[default: {default}]")), "{help}");
        }
    }

    #[test]
    fn a_tap_adds_a_network_card_and_a_mac_needs_one() {
        assert_eq!(config(&[]).unwrap().net, None);

        let net = config(&["--tap", "t0"]).unwrap().net.unwrap();
        assert_eq!(net.tap, "t0");
        assert_eq!(net.mac, None);

        let with_mac = ["--tap", "t0", "--mac"];
        let flags = |mac| with_mac.into_iter().chain([mac]).collect::<Vec<_>>();
        let net = config(&flags("02:00:00:00:00:01")).unwrap().net.unwrap();
        assert_eq!(net.mac, Some("02:00:00:00:00:01".parse().unwrap()));
        // An address the card cannot have is refused when it is given.
        assert!(parse(&flags("01:00:00:00:00:01")).is_err());
        assert!(parse(&flags("nonsense")).is_err());

        // The name is needed, and a MAC is for a card.
        assert!(parse(&["--tap"]).is_err());
        let error = config(&["--mac", "02:00:00:00:00:01"]).unwrap_err();
        assert!(error.to_string().contains("--mac needs a network card"));
    }

    #[test]
    fn an_address_and_a_gateway_need_a_network_card() {
        for (flag, value) in [("--ip", "10.0.15.6/30"), ("--gateway", "10.0.15.1")] {
            let error = config(&[flag, value]).unwrap_err().to_string();
            assert!(
                error.contains(&format!("{flag} needs a network card")),
                "{error}"
            );
        }
        // A card in the file is a card.
        let file = r#"{"kernel": "/k", "net": {"tap": "t0"}}"#;
        let net = over(file, &["--ip", "10.0.15.6/30", "--gateway", "10.0.15.5"])
            .unwrap()
            .net
            .unwrap();
        assert_eq!(net.address.to_string(), "10.0.15.6/30");
        assert_eq!(net.gateway.to_string(), "10.0.15.5");

        // What cannot be an address is refused when it is given.
        for bad in ["10.0.15.6", "10.0.15.6/33", "10.0.15/30", "/30"] {
            assert!(parse(&["--tap", "t0", "--ip", bad]).is_err(), "{bad}");
        }
        assert!(parse(&["--tap", "t0", "--gateway", "10.0.15.1/30"]).is_err());
    }

    #[test]
    fn the_rules_hold_for_flags() {
        // The gateway is outside the guest's network.
        let error = config(&["--tap", "t0", "--ip", "192.168.7.2/24"]).unwrap_err();
        assert!(error.to_string().starts_with("net.gateway:"), "{error}");
        // The guest's address is the gateway's.
        let flags = ["--tap", "t0", "--ip", "10.0.15.1/30"];
        let error = config(&flags).unwrap_err();
        assert!(error.to_string().starts_with("net.gateway:"), "{error}");
    }

    #[test]
    fn defaults_apply_when_only_kernel_is_given() {
        let config = config(&[]).unwrap();
        assert_eq!(config, VmConfig::new(PathBuf::from("/k")));
        assert_eq!(config.kernel, PathBuf::from("/k"));
        assert_eq!(config.memory_mib, 256);
        assert_eq!(config.initramfs, None);
        assert_eq!(config.console, ConsoleConfig::Stdio);
        // Byte for byte what it was before --initramfs existed.
        assert_eq!(config.cmdline(), "console=ttyS0 reboot=k panic=1 pci=off");
    }

    #[test]
    fn an_initramfs_changes_the_default_cmdline() {
        let config = config(&["--initramfs", "/i"]).unwrap();
        assert_eq!(config.initramfs, Some(PathBuf::from("/i")));
        assert_eq!(
            config.cmdline(),
            "console=ttyS0 reboot=k panic=1 pci=off rdinit=/init"
        );
    }

    #[test]
    fn the_drive_engine_is_io_uring_unless_sync_is_asked_for() {
        let engine = |flags: &[&str]| config(flags).unwrap().drive.unwrap().engine;
        assert_eq!(engine(&["--drive", "/d"]), EngineKind::Uring);
        for (name, kind) in [("uring", EngineKind::Uring), ("sync", EngineKind::Sync)] {
            assert_eq!(engine(&["--drive", "/d", "--drive-engine", name]), kind);
        }
        assert!(parse(&["--drive-engine", "aio"]).is_err());
        // Without a disk it says nothing, and is not an error.
        assert_eq!(config(&["--drive-engine", "sync"]).unwrap().drive, None);
    }

    #[test]
    fn the_drive_cache_is_buffered_unless_direct_is_asked_for() {
        let cache = |flags: &[&str]| config(flags).unwrap().drive.unwrap().cache;
        assert_eq!(cache(&["--drive", "/d"]), CacheMode::Buffered);
        for (name, mode) in [
            ("buffered", CacheMode::Buffered),
            ("direct", CacheMode::Direct),
        ] {
            assert_eq!(cache(&["--drive", "/d", "--drive-cache", name]), mode);
        }
        assert!(parse(&["--drive-cache", "none"]).is_err());
        assert_eq!(config(&["--drive-cache", "direct"]).unwrap().drive, None);
    }

    #[test]
    fn a_drive_puts_the_root_parameters_in_front() {
        // With the default command line.
        assert_eq!(
            config(&["--drive", "/d"]).unwrap().cmdline(),
            "root=/dev/vda rw console=ttyS0 reboot=k panic=1 pci=off"
        );

        // In front of the user's text: before a `--`, and before a `root=`
        // of the user's own, which the kernel then prefers.
        let flags = ["--rootfs", "/d", "--cmdline", "root=/dev/vdb -- -c true"];
        assert_eq!(
            config(&flags).unwrap().cmdline(),
            "root=/dev/vda rw root=/dev/vdb -- -c true"
        );

        // With an initramfs too, whose default still names its own init.
        assert_eq!(
            config(&["--drive", "/d", "--initramfs", "/i"])
                .unwrap()
                .cmdline(),
            "root=/dev/vda rw console=ttyS0 reboot=k panic=1 pci=off rdinit=/init"
        );
    }

    #[test]
    fn a_tap_puts_the_address_parameter_in_front() {
        // Byte for byte what it was when the address could not be chosen.
        let address = "ip=10.0.15.2::10.0.15.1:255.255.255.252::eth0:off";

        assert_eq!(
            config(&["--tap", "t0"]).unwrap().cmdline(),
            format!("{address} console=ttyS0 reboot=k panic=1 pci=off")
        );

        // After the disk's parameters, and still in front of the user's,
        // whose `--` must stay last.
        let more = ["--tap", "t0", "--drive", "/d", "--cmdline"];
        let flags: Vec<_> = more
            .into_iter()
            .chain(["quiet ip=off -- -c true"])
            .collect();
        assert_eq!(
            config(&flags).unwrap().cmdline(),
            format!("root=/dev/vda rw {address} quiet ip=off -- -c true")
        );

        // An address that was chosen.
        let flags = ["--tap", "t0", "--ip", "10.0.15.6/30", "--gateway"];
        let flags: Vec<_> = flags.into_iter().chain(["10.0.15.5"]).collect();
        assert!(
            config(&flags)
                .unwrap()
                .cmdline()
                .starts_with("ip=10.0.15.6::10.0.15.5:255.255.255.252::eth0:off ")
        );

        // No card, no address.
        assert!(!config(&[]).unwrap().cmdline().contains("ip="));
    }

    #[test]
    fn an_explicit_cmdline_wins_over_both_defaults() {
        for extra in [&[][..], &["--initramfs", "/i"][..]] {
            let mut flags = vec!["--cmdline", "quiet"];
            flags.extend_from_slice(extra);
            assert_eq!(config(&flags).unwrap().cmdline(), "quiet");
        }
    }

    #[test]
    fn explicit_flags_override_defaults() {
        let config = config(&["--mem", "512", "--cmdline", "quiet"]).unwrap();
        assert_eq!(config.memory_mib, 512);
        assert_eq!(config.cmdline(), "quiet");
    }

    #[test]
    fn with_neither_a_kernel_nor_a_file_there_is_no_vm() {
        let none = |flags: &[&str]| {
            let args =
                Args::try_parse_from(["naos-linux"].into_iter().chain(flags.iter().copied()));
            args.unwrap().over(None)
        };
        assert_eq!(none(&[]).unwrap(), None);
        assert_eq!(none(&["--api-socket", "/s"]).unwrap(), None);
        assert_eq!(none(&["--api-socket", "/s", "--reusable"]).unwrap(), None);
        assert_eq!(none(&["--virtio-test-device"]).unwrap(), None);

        // A flag that describes a VM is then a mistake, and is named.
        for flags in [
            &["--mem", "64"][..],
            &["--initramfs", "/i"],
            &["--cmdline", "quiet"],
            &["--drive", "/d"],
            &["--drive-engine", "sync"],
            &["--drive-cache", "direct"],
            &["--tap", "t"],
            &["--mac", "02:00:00:00:00:01"],
            &["--ip", "10.0.0.2/24"],
            &["--gateway", "10.0.0.1"],
            &["--console", "file:/c"],
        ] {
            let error = none(flags).unwrap_err().to_string();
            let expected = format!(
                "{} describes a VM: give --kernel or --config with it",
                flags[0]
            );
            assert_eq!(error, expected);
        }
        assert!(Args::try_parse_from(["naos-linux", "--config", "/c"]).is_ok());
    }

    #[test]
    fn reusable_needs_a_socket() {
        assert!(!parse(&[]).unwrap().reusable);
        assert!(parse(&["--reusable"]).is_err());
        let args = parse(&["--reusable", "--api-socket", "/s"]).unwrap();
        assert!(args.reusable);
        // With no VM too.
        assert!(Args::try_parse_from(["naos-linux", "--reusable"]).is_err());
    }

    #[test]
    fn ctl_takes_a_request_and_for_create_a_file() {
        use super::{Command, Request};

        let ctl = |words: &[&str]| {
            let start = ["naos-linux", "ctl", "--api-socket", "/s"];
            Args::try_parse_from(start.into_iter().chain(words.iter().copied()))
                .map(|args| args.command)
        };
        let Some(Command::Ctl {
            request,
            definition,
            ..
        }) = ctl(&["create", "/vm.json"]).unwrap()
        else {
            panic!("not ctl");
        };
        assert_eq!(request, Request::Create);
        assert_eq!(definition, Some(PathBuf::from("/vm.json")));
        for word in [
            "info", "pause", "resume", "stop", "start", "reboot", "delete", "shutdown",
        ] {
            assert!(ctl(&[word]).is_ok(), "{word}");
        }
        assert!(ctl(&["restart"]).is_err());
        assert!(ctl(&[]).is_err());
        // The socket is not optional, and no VM flag goes with it.
        assert!(Args::try_parse_from(["naos-linux", "ctl", "info"]).is_err());
        assert!(ctl(&["info", "--mem", "64"]).is_err());
    }

    #[test]
    fn non_numeric_mem_is_rejected() {
        assert!(parse(&["--mem", "lots"]).is_err());
    }

    #[test]
    fn the_console_is_the_terminal_unless_a_file_is_named() {
        let console = |flags: &[&str]| config(flags).unwrap().console;
        assert_eq!(console(&[]), ConsoleConfig::Stdio);
        assert_eq!(console(&["--console", "stdio"]), ConsoleConfig::Stdio);
        assert_eq!(
            console(&["--console", "file:/var/log/g.log"]),
            ConsoleConfig::File(PathBuf::from("/var/log/g.log"))
        );
        // A path may have a colon in it.
        assert_eq!(
            console(&["--console", "file:a:b"]),
            ConsoleConfig::File(PathBuf::from("a:b"))
        );
        for bad in ["file:", "file", "tty", "stdio:", "/var/log/g.log", ""] {
            assert!(parse(&["--console", bad]).is_err(), "{bad:?}");
        }
    }

    /// A definition file that sets every field to something that is not
    /// its default, and the flags that say the same.
    const FULL_FILE: &str = r#"{
        "kernel": "/k",
        "initramfs": "/i",
        "cmdline": "quiet",
        "memory_mib": 512,
        "drive": { "path": "/d", "engine": "sync", "cache": "direct" },
        "net": {
            "tap": "t0",
            "mac": "02:00:00:00:00:01",
            "address": "192.168.7.2/24",
            "gateway": "192.168.7.1"
        },
        "console": { "file": "/c" }
    }"#;
    const FULL_FLAGS: [&str; 22] = [
        "--initramfs",
        "/i",
        "--cmdline",
        "quiet",
        "--mem",
        "512",
        "--drive",
        "/d",
        "--drive-engine",
        "sync",
        "--drive-cache",
        "direct",
        "--tap",
        "t0",
        "--mac",
        "02:00:00:00:00:01",
        "--ip",
        "192.168.7.2/24",
        "--gateway",
        "192.168.7.1",
        "--console",
        "file:/c",
    ];

    #[test]
    fn flags_and_a_file_that_say_the_same_give_the_same_definition() {
        let from_flags = config(&FULL_FLAGS).unwrap();
        let from_file = over(FULL_FILE, &[]).unwrap();
        assert_eq!(from_flags, from_file);
        // And it is not the default in any field, so every field was read.
        let default = VmConfig::new(PathBuf::from("/k"));
        assert_ne!(from_file.initramfs, default.initramfs);
        assert_ne!(from_file.cmdline, default.cmdline);
        assert_ne!(from_file.memory_mib, default.memory_mib);
        assert_ne!(from_file.console, default.console);
        let (drive, net) = (from_file.drive.unwrap(), from_file.net.unwrap());
        assert_eq!(drive.engine, EngineKind::Sync);
        assert_eq!(drive.cache, CacheMode::Direct);
        assert_eq!(net.address.to_string(), "192.168.7.2/24");
        assert!(net.mac.is_some());

        // The smallest file and the smallest flags, too.
        assert_eq!(
            over(r#"{"kernel": "/k"}"#, &[]).unwrap(),
            config(&[]).unwrap()
        );
    }

    #[test]
    fn each_flag_overrides_the_file_and_nothing_else() {
        let file = over(FULL_FILE, &[]).unwrap();
        // Each flag with a second value for it. Laid over the file, it must
        // give what the flags alone give with that one value changed.
        let seconds = [
            ("--initramfs", "/i2"),
            ("--cmdline", "loud"),
            ("--mem", "64"),
            ("--drive", "/d2"),
            ("--drive-engine", "uring"),
            ("--drive-cache", "buffered"),
            ("--tap", "t1"),
            ("--mac", "02:00:00:00:00:02"),
            ("--ip", "192.168.7.3/24"),
            ("--gateway", "192.168.7.254"),
            ("--console", "stdio"),
        ];
        assert_eq!(seconds.len() * 2, FULL_FLAGS.len(), "a flag is missing");
        for (flag, second) in seconds {
            let mut flags = FULL_FLAGS;
            let at = flags.iter().position(|text| *text == flag).unwrap();
            flags[at + 1] = second;
            let expected = config(&flags).unwrap();
            assert_ne!(expected, file, "{flag} changes nothing");
            assert_eq!(
                over(FULL_FILE, &[flag, second]).unwrap(),
                expected,
                "{flag}"
            );
        }

        let mut expected = file.clone();
        expected.kernel = PathBuf::from("/k2");
        assert_eq!(over(FULL_FILE, &["--kernel", "/k2"]).unwrap(), expected);
    }

    #[test]
    fn a_flag_adds_to_a_file_what_the_file_does_not_have() {
        let config = over(r#"{"kernel": "/k"}"#, &["--drive", "/d", "--tap", "t0"]).unwrap();
        assert_eq!(
            config,
            super::tests::config(&["--drive", "/d", "--tap", "t0"]).unwrap()
        );
    }

    #[test]
    fn the_rules_hold_for_a_file_with_flags_over_it() {
        // The file is fine, and the flag makes it wrong.
        let error = over(FULL_FILE, &["--gateway", "10.0.15.1"]).unwrap_err();
        assert!(error.to_string().starts_with("net.gateway:"), "{error}");
        // The file is wrong, and the flag makes it fine.
        let file = r#"{"kernel": "/k", "net": {"tap": "t0", "address": "192.168.7.2/24"}}"#;
        assert!(over(file, &[]).is_err());
        assert!(over(file, &["--gateway", "192.168.7.1"]).is_ok());
    }

    // `--id` is any text on one line. It says nothing about a VM, so it
    // can be given to a naos that has none.
    #[test]
    fn an_id_is_some_text_on_one_line() {
        assert_eq!(parse(&[]).unwrap().id, None);
        for id in ["web", "web-1.prod", "with space", "0"] {
            assert_eq!(parse(&["--id", id]).unwrap().id.as_deref(), Some(id));
        }
        for id in ["", "a\nb", "tab\there", "esc\u{1b}"] {
            let error = parse(&["--id", id]).unwrap_err().to_string();
            assert!(error.contains("an id cannot"), "{id:?}: {error}");
        }
        let empty = Args::try_parse_from(["naos-linux", "--api-socket", "/s", "--id", "web"]);
        let empty = empty.unwrap();
        assert_eq!(empty.id.as_deref(), Some("web"));
        assert_eq!(empty.over(None).unwrap(), None);
    }
}
