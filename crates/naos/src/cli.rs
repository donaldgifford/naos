//! `naos`: the command-line client of `naosd`.
//!
//! Each command is one request to the manager's API. What comes back is
//! printed for a person to read, or with `--json` as the API gave it.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use hyper::Method;
use naos_api::DriveConfig;
use naos_api::manager::{CreateVm, Host, NetworkSpec, Vm, VmSpec};
use naos_api::protocol::Status;

use naos_api::states::{self, Action};

use crate::client::Client;

/// Manage this host's naos VMs.
///
/// Speaks to naosd, the manager, on its Unix socket. A VM is created from
/// a kernel and whatever else it is to have, and then started. A VM that
/// is stopped keeps its record until it is removed.
#[derive(Parser, Debug)]
#[command(name = "naos", version)]
#[expect(
    clippy::doc_markdown,
    reason = "these are the words of --help, where a backtick would be printed"
)]
struct Args {
    /// The socket of the naosd to speak to. The default is the one of a
    /// naosd of your own ($XDG_RUNTIME_DIR/naos/naosd.sock) if there is
    /// one, and otherwise the host's, /run/naos/naosd.sock.
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<PathBuf>,

    /// Print what the API answered, as JSON.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Record a new VM. It is created, and not started.
    Create {
        /// What the VM is called: lower-case letters, digits and hyphens.
        name: String,

        /// Path to a vmlinux ELF file. naosd reads it, as its own user.
        #[arg(long)]
        kernel: PathBuf,

        /// Path to an initramfs: a cpio archive, optionally compressed.
        #[arg(long)]
        initramfs: Option<PathBuf>,

        /// Kernel command line, in place of the default.
        #[arg(long)]
        cmdline: Option<String>,

        /// Guest RAM in MiB [default: 256].
        #[arg(long)]
        mem: Option<u64>,

        /// Path to a raw disk image, which the guest sees as /dev/vda.
        #[arg(long)]
        drive: Option<PathBuf>,

        /// Give the VM a network card. naosd chooses its address.
        #[arg(long)]
        net: bool,
    },
    /// Start a VM that is created or stopped, and wait until its guest is
    /// running.
    Start {
        /// The VM's name.
        name: String,
    },
    /// End a VM that is running or paused, as pulling its plug would.
    Stop {
        /// The VM's name.
        #[arg(required_unless_present = "all")]
        name: Option<String>,

        /// Stop every VM that is running or paused.
        #[arg(long, conflicts_with = "name")]
        all: bool,
    },
    /// Stop a VM's guest and start it again.
    Reboot {
        /// The VM's name.
        name: String,
    },
    /// Stop a running VM's guest where it is.
    Pause {
        /// The VM's name.
        name: String,
    },
    /// Let a paused VM's guest go on.
    Resume {
        /// The VM's name.
        name: String,
    },
    /// Forget a VM that is created or stopped. Its console and its record
    /// go with it. Its disk image does not.
    Rm {
        /// The VM's name.
        name: String,
    },
    /// Print what a VM's guest has printed on its console, in every run.
    Logs {
        /// The VM's name.
        name: String,

        /// Go on printing what the guest prints, until interrupted.
        #[arg(short, long)]
        follow: bool,
    },
    /// List every VM.
    Ls,
    /// Show one VM.
    Info {
        /// The VM's name.
        name: String,
    },
    /// Show this host.
    Host,
}

/// A path as the manager must be given it: absolute. A relative one is
/// relative to where this command was run, which the manager does not
/// know.
fn absolute(path: &Path) -> Result<PathBuf> {
    std::path::absolute(path)
        .with_context(|| format!("{} cannot be made an absolute path", path.display()))
}

/// The spec that the flags of `create` give.
fn spec(
    kernel: &Path,
    initramfs: Option<&Path>,
    cmdline: Option<String>,
    mem: Option<u64>,
    drive: Option<&Path>,
    net: bool,
) -> Result<VmSpec> {
    let mut spec = VmSpec::new(absolute(kernel)?);
    spec.initramfs = initramfs.map(absolute).transpose()?;
    spec.cmdline = cmdline;
    if let Some(mem) = mem {
        spec.memory_mib = mem;
    }
    spec.drive = drive.map(absolute).transpose()?.map(DriveConfig::new);
    spec.network = net.then(NetworkSpec::default);
    Ok(spec)
}

/// Every VM as a table, with a line of headings.
fn table(vms: &[Vm]) -> String {
    let rows: Vec<[String; 5]> = vms
        .iter()
        .map(|vm| {
            let status = match vm.status {
                Status::None => String::new(),
                Status::Error => format!("error: {}", vm.status_message),
            };
            [
                vm.name.clone(),
                states::name(vm.state).to_owned(),
                format!("{} MiB", vm.spec.memory_mib),
                // Without the prefix: what is typed after `ssh`.
                vm.address
                    .map(|address| address.address().to_string())
                    .unwrap_or_default(),
                status,
            ]
        })
        .collect();
    let headings = ["NAME", "STATE", "MEMORY", "ADDRESS", "STATUS"];
    let width = |column: usize| {
        rows.iter()
            .map(|row| row[column].chars().count())
            .chain([headings[column].len()])
            .max()
            .unwrap_or(0)
    };
    let widths = [width(0), width(1), width(2), width(3)];
    let line = |cells: [&str; 5]| {
        let text = format!(
            "{:<a$}  {:<b$}  {:<c$}  {:<d$}  {}",
            cells[0],
            cells[1],
            cells[2],
            cells[3],
            cells[4],
            a = widths[0],
            b = widths[1],
            c = widths[2],
            d = widths[3]
        );
        text.trim_end().to_owned()
    };
    let mut lines = vec![line(headings)];
    for row in &rows {
        lines.push(line([&row[0], &row[1], &row[2], &row[3], &row[4]]));
    }
    lines.join("\n")
}

/// One VM, a line for each thing known of it.
fn described(vm: &Vm) -> String {
    let mut lines = vec![
        format!("name:     {}", vm.name),
        format!("id:       {}", vm.id),
        format!("host:     {}", vm.host),
        format!("state:    {}", states::name(vm.state)),
    ];
    if vm.status == Status::Error {
        lines.push(format!("error:    {}", vm.status_message));
    }
    lines.push(format!("kernel:   {}", vm.spec.kernel.display()));
    if let Some(initramfs) = &vm.spec.initramfs {
        lines.push(format!("initramfs: {}", initramfs.display()));
    }
    if let Some(cmdline) = &vm.spec.cmdline {
        lines.push(format!("cmdline:  {cmdline}"));
    }
    lines.push(format!("memory:   {} MiB", vm.spec.memory_mib));
    if let Some(drive) = &vm.spec.drive {
        lines.push(format!("drive:    {}", drive.path.display()));
    }
    if let Some(address) = vm.address {
        lines.push(format!("address:  {address}"));
    }
    if let Some(mac) = vm.mac {
        lines.push(format!("mac:      {mac}"));
    }
    lines.push(format!("created:  {}", vm.created));
    lines.push(format!("changed:  {}", vm.state_changed));
    lines.join("\n")
}

fn described_host(host: &Host) -> String {
    [
        format!("name:     {}", host.name),
        format!("id:       {}", host.id),
        format!("version:  {}", host.version),
        format!("cpus:     {}", host.cpus),
        format!("memory:   {} MiB", host.memory_mib),
        format!("given:    {} MiB", host.memory_given_mib),
        format!("vms:      {}", host.vms),
    ]
    .join("\n")
}

fn print(text: &str) -> Result<()> {
    writeln!(std::io::stdout(), "{text}").context("Failed to print the answer")
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    print(&serde_json::to_string_pretty(value).context("Failed to print the answer")?)
}

/// Print a VM's console as it comes, with nothing added to it. With
/// `follow` it ends when the manager stops sending: the VM was deleted,
/// or the manager ended.
async fn logs(client: &Client, name: &str, follow: bool) -> Result<()> {
    let path = format!("/v1/vms/{name}/console?follow={follow}");
    let mut console = client.follow(&path).await?;
    let mut out = std::io::stdout();
    while let Some(piece) = console.next().await? {
        // At once: what is followed is being watched.
        let written = out.write_all(&piece).and_then(|()| out.flush());
        match written {
            Ok(()) => {}
            // Whoever was reading has gone, which is how following ends.
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            Err(error) => return Err(error).context("Failed to print the console"),
        }
    }
    Ok(())
}

/// Ask for something that answers with a VM, and print it: as JSON, or as
/// its name and the state it is now in.
async fn vm(client: &Client, json: bool, method: Method, path: &str) -> Result<()> {
    let vm: Vm = client.call(method, path, None::<&()>).await?;
    if json {
        print_json(&vm)
    } else {
        print(&format!("{}: {}", vm.name, states::name(vm.state)))
    }
}

/// Stop every VM that has something to stop, one after another, and say
/// how each went. All of them are tried, and it is an error if any was
/// not stopped.
async fn stop_all(client: &Client, json: bool) -> Result<()> {
    let vms: Vec<Vm> = client.call(Method::GET, "/v1/vms", None::<&()>).await?;
    let (mut stopped, mut failed) = (Vec::new(), 0_usize);
    for vm in vms {
        if Action::Stop.check(vm.state).is_err() {
            continue;
        }
        let path = format!("/v1/vms/{}/stop", vm.name);
        match client.call::<Vm>(Method::POST, &path, None::<&()>).await {
            Ok(vm) if json => stopped.push(vm),
            Ok(vm) => print(&format!("{}: {}", vm.name, states::name(vm.state)))?,
            Err(error) => {
                failed += 1;
                eprintln!("{}: {error:#}", vm.name);
            }
        }
    }
    if json {
        print_json(&stopped)?;
    }
    if failed > 0 {
        bail!("{failed} of the VMs could not be stopped");
    }
    Ok(())
}

async fn run(args: Args) -> Result<()> {
    let socket = args
        .socket
        .unwrap_or_else(|| default_api_socket(|name| std::env::var(name).ok()));
    let client = Client::new(&socket);
    let json = args.json;
    let on = |name: &str, action: &str| format!("/v1/vms/{name}/{action}");
    match args.command {
        Command::Create {
            name,
            kernel,
            initramfs,
            cmdline,
            mem,
            drive,
            net,
        } => {
            let new = CreateVm {
                name,
                spec: spec(
                    &kernel,
                    initramfs.as_deref(),
                    cmdline,
                    mem,
                    drive.as_deref(),
                    net,
                )?,
            };
            let vm: Vm = client.call(Method::POST, "/v1/vms", Some(&new)).await?;
            if json {
                print_json(&vm)
            } else {
                print(&format!("{}: {}", vm.name, states::name(vm.state)))
            }
        }
        Command::Start { name } => vm(&client, json, Method::POST, &on(&name, "start")).await,
        Command::Stop {
            name: Some(name), ..
        } => vm(&client, json, Method::POST, &on(&name, "stop")).await,
        Command::Stop { name: None, .. } => stop_all(&client, json).await,
        Command::Reboot { name } => vm(&client, json, Method::POST, &on(&name, "reboot")).await,
        Command::Pause { name } => vm(&client, json, Method::POST, &on(&name, "pause")).await,
        Command::Resume { name } => vm(&client, json, Method::POST, &on(&name, "resume")).await,
        Command::Rm { name } => vm(&client, json, Method::DELETE, &format!("/v1/vms/{name}")).await,
        Command::Logs { name, follow } => logs(&client, &name, follow).await,
        Command::Ls => {
            let vms: Vec<Vm> = client.call(Method::GET, "/v1/vms", None::<&()>).await?;
            if json {
                print_json(&vms)
            } else {
                print(&table(&vms))
            }
        }
        Command::Info { name } => {
            let path = format!("/v1/vms/{name}");
            let vm: Vm = client.call(Method::GET, &path, None::<&()>).await?;
            if json {
                print_json(&vm)
            } else {
                print(&described(&vm))
            }
        }
        Command::Host => {
            let host: Host = client.call(Method::GET, "/v1/host", None::<&()>).await?;
            if json {
                print_json(&host)
            } else {
                print(&described_host(&host))
            }
        }
    }
}

/// What naosd calls its API socket, in its runtime directory.
const SOCKET: &str = "naosd.sock";

/// The API socket a client uses when it is not told which: the one of a
/// naosd that this user runs, if there is a socket there, and the host's
/// otherwise.
#[must_use]
pub fn default_api_socket(env: impl Fn(&str) -> Option<String>) -> PathBuf {
    let own = env("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(|base| PathBuf::from(base).join("naos").join(SOCKET));
    match own {
        Some(own) if own.exists() => own,
        _ => Path::new("/run/naos").join(SOCKET),
    }
}

/// Run `naos` with the process's arguments.
///
/// # Errors
///
/// naosd cannot be reached, or it refused: the error is its reason.
pub fn main() -> Result<()> {
    let args = Args::parse();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start the runtime")?
        .block_on(run(args))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use clap::Parser;
    use naos_api::manager::{Vm, VmSpec};
    use naos_api::protocol::{State, Status};

    use super::{Args, Command, default_api_socket, described, spec, table};

    fn vm(name: &str, state: State, memory_mib: u64) -> Vm {
        let mut spec = VmSpec::new(PathBuf::from("/k"));
        spec.memory_mib = memory_mib;
        Vm {
            id: "0b9f6c1e".to_owned(),
            name: name.to_owned(),
            host: "node1".to_owned(),
            spec,
            state,
            status: Status::None,
            status_message: String::new(),
            address: None,
            mac: None,
            created: "2026-12-26T12:00:00Z".to_owned(),
            state_changed: "2026-12-26T12:00:02Z".to_owned(),
        }
    }

    #[test]
    fn a_list_is_a_table_as_wide_as_its_longest_name() {
        assert_eq!(table(&[]), "NAME  STATE  MEMORY  ADDRESS  STATUS");
        let mut broken = vm("a-much-longer-name", State::Created, 1024);
        broken.status = Status::Error;
        broken.status_message = "Failed to open kernel file /k".to_owned();
        let vms = [vm("web", State::Running, 256), broken];
        assert_eq!(
            table(&vms),
            "NAME                STATE    MEMORY    ADDRESS  STATUS\n\
             web                 running  256 MiB\n\
             a-much-longer-name  created  1024 MiB           error: Failed to open kernel file /k"
        );
        // A VM with a card has its address, without the prefix.
        let mut carded = vm("db", State::Running, 256);
        carded.address = Some("10.0.16.12/24".parse().unwrap());
        assert_eq!(
            table(&[carded.clone(), vm("web", State::Stopped, 256)]),
            "NAME  STATE    MEMORY   ADDRESS     STATUS\n\
             db    running  256 MiB  10.0.16.12\n\
             web   stopped  256 MiB"
        );
        carded.mac = Some("02:00:00:12:34:56".parse().unwrap());
        assert!(
            described(&carded)
                .contains("\naddress:  10.0.16.12/24\nmac:      02:00:00:12:34:56\ncreated:")
        );
    }

    #[test]
    fn a_vm_is_described_a_line_for_each_thing() {
        let mut web = vm("web", State::Stopped, 256);
        let text = described(&web);
        assert!(text.starts_with("name:     web\nid:       0b9f6c1e\nhost:     node1\n"));
        assert!(text.contains("\nstate:    stopped\nkernel:   /k\nmemory:   256 MiB\n"));
        assert!(!text.contains("error:") && !text.contains("drive:"));
        web.status = Status::Error;
        web.status_message = "it broke".to_owned();
        assert!(described(&web).contains("\nstate:    stopped\nerror:    it broke\n"));
    }

    #[test]
    fn create_takes_the_flags_of_the_vmm_and_makes_paths_absolute() {
        let args = Args::try_parse_from([
            "naos",
            "create",
            "web",
            "--kernel",
            "vmlinux",
            "--mem",
            "96",
            "--drive",
            "/d",
            "--net",
            "--cmdline",
            "quiet",
        ])
        .unwrap();
        let Command::Create {
            name,
            kernel,
            initramfs,
            cmdline,
            mem,
            drive,
            net,
        } = args.command
        else {
            panic!("not create");
        };
        assert_eq!(name, "web");
        let made = spec(
            &kernel,
            initramfs.as_deref(),
            cmdline,
            mem,
            drive.as_deref(),
            net,
        )
        .unwrap();
        assert!(made.kernel.is_absolute() && made.kernel.ends_with("vmlinux"));
        assert_eq!(
            made.kernel,
            std::env::current_dir().unwrap().join("vmlinux")
        );
        assert_eq!(made.memory_mib, 96);
        assert_eq!(made.drive.as_ref().unwrap().path, PathBuf::from("/d"));
        assert!(made.network.is_some());
        assert_eq!(made.cmdline.as_deref(), Some("quiet"));
        assert_eq!(made.validate(), Ok(()));

        // With nothing but a kernel it has the defaults, and no card.
        let bare = spec(Path::new("/k"), None, None, None, None, false).unwrap();
        assert_eq!(bare, VmSpec::new(PathBuf::from("/k")));
        // What the manager chooses is not a flag here.
        for flag in ["--tap", "--ip", "--gateway", "--console"] {
            let parsed =
                Args::try_parse_from(["naos", "create", "web", "--kernel", "/k", flag, "x"]);
            assert!(parsed.is_err(), "{flag}");
        }
    }

    #[test]
    fn the_socket_and_json_go_anywhere_on_the_line() {
        let args = Args::try_parse_from(["naos", "ls", "--json", "--socket", "/s"]).unwrap();
        assert!(args.json);
        assert_eq!(args.socket.unwrap().to_str(), Some("/s"));
        let args = Args::try_parse_from(["naos", "--socket", "/s", "rm", "web"]).unwrap();
        assert!(matches!(args.command, Command::Rm { name } if name == "web"));
        for command in ["start", "stop", "reboot", "pause", "resume", "rm", "info"] {
            assert!(
                Args::try_parse_from(["naos", command, "web"]).is_ok(),
                "{command}"
            );
            assert!(
                Args::try_parse_from(["naos", command]).is_err(),
                "{command}"
            );
        }
        assert!(Args::try_parse_from(["naos", "host"]).is_ok());
        // `stop` takes a name or `--all`, and not both.
        let all = Args::try_parse_from(["naos", "stop", "--all"]).unwrap();
        assert!(matches!(
            all.command,
            Command::Stop {
                name: None,
                all: true
            }
        ));
        assert!(Args::try_parse_from(["naos", "stop", "web", "--all"]).is_err());
        assert!(Args::try_parse_from(["naos", "start", "--all"]).is_err());
        assert!(Args::try_parse_from(["naos"]).is_err());
    }

    fn env<'a>(set: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            set.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn a_client_uses_its_own_naosd_if_there_is_one() {
        let host = PathBuf::from("/run/naos/naosd.sock");
        assert_eq!(default_api_socket(env(&[])), host);
        let base = std::env::temp_dir().join(format!("naos-paths-{}", std::process::id()));
        let session = base.to_str().unwrap();
        // A session with no naosd of its own.
        assert_eq!(
            default_api_socket(env(&[("XDG_RUNTIME_DIR", session)])),
            host
        );
        std::fs::create_dir_all(base.join("naos")).unwrap();
        std::fs::write(base.join("naos/naosd.sock"), "").unwrap();
        assert_eq!(
            default_api_socket(env(&[("XDG_RUNTIME_DIR", session)])),
            base.join("naos/naosd.sock")
        );
        std::fs::remove_dir_all(&base).unwrap();
    }
}
