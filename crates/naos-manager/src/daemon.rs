//! `naosd`: the manager as a process.
//!
//! It takes the state directory, takes up the VMs recorded there, serves
//! the API on a Unix socket until it is told to end, and then goes. Its
//! VMMs stay.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};

use crate::api::{self, Peer};
use crate::config::{self, Config, NetworkConfig};
use crate::manager::{Manager, host_name};
use crate::net::{self, Network};
use crate::paths::Paths;
use crate::store::Store;
use crate::vm::Limits;

/// The name of the VMM's binary.
const VMM: &str = "naos-linux";

/// The manager of this host's naos VMs.
///
/// Keeps a record of each VM, runs a naos-linux process for each VM that
/// is started, and serves an HTTP API on a Unix socket, which the naos
/// command speaks to. SIGTERM and SIGINT end naosd and stop no VM: the next
/// naosd finds them again. To stop them, naos stop --all.
#[derive(Parser, Debug)]
#[command(name = "naosd", version)]
#[expect(
    clippy::doc_markdown,
    reason = "these are the words of --help, where a backtick would be printed"
)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Where the VMs' records, consoles and logs are kept. The default is
    /// what systemd made for the unit ($STATE_DIRECTORY), then for a
    /// logged-in user $XDG_STATE_HOME/naos, then /var/lib/naos.
    #[arg(long, value_name = "DIR")]
    state_dir: Option<PathBuf>,

    /// Where the sockets are made. It should be on a file system that a
    /// reboot empties. The default is what systemd made for the unit
    /// ($RUNTIME_DIRECTORY), then for a logged-in user
    /// $XDG_RUNTIME_DIR/naos, then /run/naos.
    #[arg(long, value_name = "DIR")]
    runtime_dir: Option<PathBuf>,

    /// The naos-linux binary to run VMs with. The default is $NAOS_VMM,
    /// then what the configuration says, then the naos-linux beside this
    /// naosd, then the one on the PATH.
    #[arg(long, value_name = "PATH")]
    vmm: Option<PathBuf>,

    /// The configuration, a TOML file: the VMM, and the network that VMs
    /// have their cards on. The default is /etc/naos/naosd.toml, and a
    /// host that has none runs VMs with no cards.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

/// What naosd does other than manage VMs.
#[derive(Subcommand, Debug)]
#[expect(
    clippy::doc_markdown,
    reason = "these are the words of --help, where a backtick would be printed"
)]
enum Command {
    /// Print the OpenAPI document of the API and exit.
    Openapi,
}

/// The VMM to use: the one given, or the first of the defaults there is.
fn find_vmm(given: Option<PathBuf>, configured: Option<PathBuf>) -> Result<PathBuf> {
    let named = given
        .or_else(|| {
            std::env::var_os("NAOS_VMM")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        })
        .or(configured);
    if let Some(vmm) = named {
        let vmm = std::path::absolute(&vmm)
            .with_context(|| format!("{} cannot be made an absolute path", vmm.display()))?;
        if !vmm.is_file() {
            bail!("the VMM {} is not there", vmm.display());
        }
        return Ok(vmm);
    }
    let beside = std::env::current_exe()
        .ok()
        .and_then(|own| Some(own.parent()?.join(VMM)))
        .filter(|vmm| vmm.is_file());
    // A bare name is looked for on the PATH when a VM is started.
    Ok(beside.unwrap_or_else(|| PathBuf::from(VMM)))
}

/// Run `naosd` with the process's arguments.
///
/// # Errors
///
/// The state cannot be taken, the socket cannot be made, or serving
/// failed.
pub fn main() -> Result<()> {
    let args = Args::parse();
    if matches!(args.command, Some(Command::Openapi)) {
        print!("{}", api::openapi()?);
        return Ok(());
    }
    let paths = Paths::find(args.state_dir, args.runtime_dir, |name| {
        std::env::var(name).ok()
    })?;
    let config = match &args.config {
        Some(named) => Config::read(named, true)?,
        None => Config::read(Path::new(config::DEFAULT_PATH), false)?,
    };
    let vmm = find_vmm(args.vmm, config.vmm)?;
    let network = network(config.network.as_ref())?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Failed to start the runtime")?
        .block_on(serve(paths, vmm, network))
}

/// The network that VMs' cards are on, or why no VM can have one.
///
/// A manager with no network, or with no way to make a tap, still runs
/// VMs: the ones that have no cards.
///
/// # Errors
///
/// What the configuration says of the network cannot be, or its bridge
/// is not there. A manager that was told of a network and cannot use it
/// does not start.
fn network(config: Option<&NetworkConfig>) -> Result<Result<Network, String>> {
    let Some(config) = config else {
        return Ok(Err(
            "this naosd has no network: there is no [network] in its configuration".to_owned(),
        ));
    };
    let network = Network::new(config).context("[network] in the configuration")?;
    if !net::has_net_admin() {
        let why = "this naosd lacks CAP_NET_ADMIN, without which it can make no tap";
        eprintln!("naosd: no VM can have a network card: {why}");
        return Ok(Err(why.to_owned()));
    }
    network
        .check_bridge()
        .context("[network] in the configuration")?;
    Ok(Ok(network))
}

/// Serve the API for the VMs in `paths` until a signal says to end.
/// `network` is what a VM's card is on, or why no VM can have a card.
///
/// # Errors
///
/// Another naosd has the state, the state cannot be read, or the socket
/// cannot be made.
pub async fn serve(paths: Paths, vmm: PathBuf, network: Result<Network, String>) -> Result<()> {
    // Before anything else: a second naosd touches nothing.
    let store = Store::open(paths.clone())?;
    // Before the socket is there, so that no signal is missed after a
    // client can see it.
    let mut terminate = signal(SignalKind::terminate()).context("Failed to wait for SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("Failed to wait for SIGINT")?;

    let manager =
        Arc::new(Manager::open(store, vmm, host_name(), Limits::default(), network).await?);
    let socket = paths.api_socket();
    let listener = bind(&socket)?;
    eprintln!("naosd: serving {}", socket.display());

    let app = api::router(Arc::clone(&manager));
    let following = Arc::clone(&manager);
    let served = axum::serve(listener, app.into_make_service_with_connect_info::<Peer>())
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
            // The server waits for every connection to be done, and one
            // that follows a console is not done until it is told.
            following.end_following();
        })
        .await;
    // No client can ask for anything more. What was being done is
    // finished, and every VMM is left as it is.
    let _ = std::fs::remove_file(&socket);
    eprintln!("naosd: ending: its VMs go on");
    manager.shutdown().await;
    served.context("Serving the API failed")
}

/// Make the API's socket at `path`.
///
/// Whatever is at the path is a socket that a naosd which was killed left
/// behind: this one holds the lock, so no other is listening on it.
///
/// The socket is for its owner and its group. Who may use the manager is
/// who is in that group.
fn bind(path: &Path) -> Result<UnixListener> {
    let shown = path.display();
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("Failed to replace {shown}")),
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("Failed to make the socket {shown}"))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))
        .with_context(|| format!("Failed to set the mode of {shown}"))?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Args, Command};

    #[test]
    fn the_flags_parse() {
        let args = Args::try_parse_from(["naosd"]).unwrap();
        assert!(args.command.is_none() && args.state_dir.is_none() && args.vmm.is_none());
        let args = Args::try_parse_from([
            "naosd",
            "--state-dir",
            "/s",
            "--runtime-dir",
            "/r",
            "--vmm",
            "/v",
        ])
        .unwrap();
        assert_eq!(args.state_dir.unwrap().to_str(), Some("/s"));
        assert_eq!(args.runtime_dir.unwrap().to_str(), Some("/r"));
        assert_eq!(args.vmm.unwrap().to_str(), Some("/v"));
        let args = Args::try_parse_from(["naosd", "openapi"]).unwrap();
        assert!(matches!(args.command, Some(Command::Openapi)));
        assert!(Args::try_parse_from(["naosd", "--socket", "/s"]).is_err());
    }
}
