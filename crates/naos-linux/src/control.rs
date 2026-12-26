//! The control thread: what the process does with its VM.
//!
//! `vm.rs` knows how to run a VM. This file decides what happens to it: it
//! starts the VM, waits, and acts on whatever comes first.
//!
//! The wait is one `epoll` set and a `match` on what woke it:
//!
//! - **Exit.** The process is to end: `SIGTERM` or `SIGINT` arrived, or the
//!   person at the terminal pressed Ctrl-a x.
//! - **Reset.** The guest asked to reboot.
//! - **Guest exit.** The guest is gone for another reason of its own: it
//!   halted for good, or one of its threads failed.
//! - **Api.** A request is waiting from the control socket (`api.rs`).
//!
//! naos is one-shot: it runs one VM, and ends when that VM does. So the
//! first three all end the process, and differ in what they report.
//!
//! What outlives the VM is owned here and not by the VM: the terminal's
//! saved mode and the control socket. Both are put back by leaving `run`,
//! which every way out does, a signal included.

use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;

use crate::api::{Api, Call};
use crate::config::VmConfig;
use crate::protocol::{self, Info, Request, Response, State};
use crate::signals;
use crate::term::RawTermGuard;
use crate::virtio::device::VirtioDevice;
use crate::vm::{RunningVm, Vm};

/// What woke the control loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dispatch {
    Exit,
    Reset,
    GuestExit,
    Api,
}

impl Dispatch {
    const ALL: [Self; 4] = [Self::Exit, Self::Reset, Self::GuestExit, Self::Api];

    /// The number epoll hands back for this event.
    fn token(self) -> u64 {
        self as u64
    }

    fn from_token(token: u64) -> Option<Self> {
        Self::ALL.into_iter().find(|event| event.token() == token)
    }
}

/// Run the VM that `config` defines until it ends or the process is asked
/// to, answering requests on `api_socket` if there is one.
///
/// `extra_devices` are devices that are not part of a definition, added
/// after the definition's own.
///
/// Returns `Ok` when the guest stopped, and when the process was asked to
/// end. Returns the error if the VM could not be made or failed.
pub fn run(
    config: &VmConfig,
    extra_devices: Vec<Box<dyn VirtioDevice>>,
    api_socket: Option<&Path>,
) -> Result<()> {
    // Before any thread exists, so that every thread blocks them.
    signals::block()?;
    let exit = EventFd::new(libc::EFD_NONBLOCK).context("Failed to create the exit eventfd")?;
    signals::spawn(
        exit.try_clone()
            .context("Failed to clone the exit eventfd")?,
    )?;

    // Before the VM: a socket that cannot be made should cost nothing.
    let api = api_socket.map(Api::start).transpose()?;

    let mut devices = config.devices()?;
    devices.extend(extra_devices);
    let vm = Vm::new(config, devices)?;

    // Raw mode before anything reads stdin, and restored when this function
    // returns, by which time the VM's threads have been joined: `running`
    // is declared after it, and so dropped before it.
    let _raw_term = if vm.console_is_stdio() {
        let guard = RawTermGuard::new(libc::STDIN_FILENO)
            .context("Failed to put the terminal into raw mode")?;
        Some(guard)
    } else {
        None
    };
    let running = vm.start(&exit)?;

    Control {
        epoll: watch(&exit, &running, api.as_ref())?,
        config,
        exit,
        api,
        state: State::Running,
        running: Some(running),
    }
    .wait()
}

/// Put everything the control loop waits for into one epoll set.
fn watch(exit: &EventFd, vm: &RunningVm, api: Option<&Api>) -> Result<Epoll> {
    let epoll = Epoll::new().context("Failed to create the control loop's epoll")?;
    let mut watched = vec![
        (exit, Dispatch::Exit),
        (vm.reset_event(), Dispatch::Reset),
        (vm.guest_exit_event(), Dispatch::GuestExit),
    ];
    // With no socket there is no such event, and naos is what it was before
    // it had one.
    if let Some(api) = api {
        watched.push((api.event(), Dispatch::Api));
    }
    for (eventfd, dispatch) in watched {
        let event = EpollEvent::new(EventSet::IN, dispatch.token());
        epoll
            .ctl(ControlOperation::Add, eventfd.as_raw_fd(), event)
            .with_context(|| format!("Failed to watch for {dispatch:?}"))?;
    }
    Ok(epoll)
}

/// The control loop's state.
struct Control<'a> {
    epoll: Epoll,
    config: &'a VmConfig,
    exit: EventFd,
    api: Option<Api>,
    state: State,
    /// The VM, until it has been stopped.
    running: Option<RunningVm>,
}

impl Control<'_> {
    /// Wait, and act on what happens, until the process is to end.
    fn wait(mut self) -> Result<()> {
        let mut events = [EpollEvent::default(); Dispatch::ALL.len()];
        loop {
            let count = match self.epoll.wait(-1, &mut events) {
                Ok(count) => count,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("The control loop's epoll failed"),
            };
            for event in &events[..count] {
                match Dispatch::from_token(event.data()) {
                    // Asked to end, by a signal or from the terminal: the
                    // VM is stopped, and that is not a failure.
                    Some(Dispatch::Exit) => {
                        let _ = self.exit.read();
                        return self.stop_vm();
                    }
                    // The guest stopped by itself. One-shot: the process
                    // ends with it, whichever way it stopped. Joining says
                    // whether a thread failed.
                    Some(Dispatch::Reset | Dispatch::GuestExit) => return self.stop_vm(),
                    Some(Dispatch::Api) => {
                        if self.answer_calls()? {
                            return Ok(());
                        }
                    }
                    None => bail!("The control loop was woken by nothing it knows"),
                }
            }
        }
    }

    /// Stop the VM if it is still there, and wait for its threads.
    fn stop_vm(&mut self) -> Result<()> {
        self.state = State::Stopped;
        match self.running.take() {
            Some(running) => running.join().map(|_| ()),
            None => Ok(()),
        }
    }

    /// Answer every request that is waiting. Returns `true` when one of
    /// them ended the VM, and with it the process.
    fn answer_calls(&mut self) -> Result<bool> {
        let Some(api) = &self.api else {
            return Ok(false);
        };
        // Before taking the requests: one that arrives after this is read
        // writes again.
        let _ = api.event().read();
        while let Some(Call { request, reply }) = self.api.as_ref().and_then(Api::next_call) {
            let (response, result) = self.answer(request);
            // The client may have gone, which changes nothing here.
            let _ = reply.send(response);
            if let Some(result) = result {
                return result.map(|()| true);
            }
        }
        Ok(false)
    }

    /// Do what one request asks. Returns the answer and, if the request
    /// ended the VM, how that went: the process then ends too.
    fn answer(&mut self, request: Request) -> (Response, Option<Result<()>>) {
        let after = match self.state.after(request) {
            Ok(after) => after,
            Err(why) => return (Response::Error(why.to_owned()), None),
        };
        let done = match request {
            Request::Info => {
                let info = Info {
                    state: self.state,
                    config: self.config.clone(),
                };
                return (Response::Ok(Some(info)), None);
            }
            Request::Pause => self.vm().and_then(RunningVm::pause),
            Request::Resume => self.vm().and_then(RunningVm::resume),
            Request::Stop | Request::Shutdown => {
                // The answer says how it went, and then the process ends,
                // with an error if the VM had failed.
                return match self.stop_vm() {
                    Ok(()) => (Response::Ok(None), Some(Ok(()))),
                    Err(error) => (Response::Error(format!("{error:#}")), Some(Err(error))),
                };
            }
        };
        match done {
            Ok(()) => {
                self.state = after;
                (Response::Ok(None), None)
            }
            Err(error) => (Response::Error(format!("{error:#}")), None),
        }
    }

    /// The VM, for a request that needs one.
    fn vm(&mut self) -> Result<&mut RunningVm> {
        self.running.as_mut().context("the VM has stopped")
    }
}

/// How long `ctl` waits for an answer. A pause waits for the disk to finish
/// what it is doing, which is the slowest thing a request waits for.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// The client: send one request to the naos listening on `socket`, and
/// print the answer if it has one.
///
/// An error from naos, and a socket that cannot be reached, are errors
/// here too.
pub fn ctl(socket: &Path, request: Request) -> Result<()> {
    let shown = socket.display();
    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("Failed to connect to the control socket {shown}"))?;
    stream
        .set_read_timeout(Some(ANSWER_TIMEOUT))
        .context("Failed to set a timeout on the control socket")?;
    stream
        .write_all(&protocol::request_line(request))
        .with_context(|| format!("Failed to send the request to {shown}"))?;

    let mut answer = String::new();
    BufReader::new(stream)
        .read_line(&mut answer)
        .with_context(|| format!("No answer from {shown}"))?;
    if answer.is_empty() {
        bail!("{shown} closed the connection without an answer");
    }
    match serde_json::from_str(&answer).context("The answer is not one naos gives")? {
        Response::Ok(None) => Ok(()),
        Response::Ok(Some(info)) => {
            let text = serde_json::to_string_pretty(&info).context("Failed to print the answer")?;
            writeln!(io::stdout(), "{text}").context("Failed to print the answer")
        }
        Response::Error(why) => Err(anyhow!("{why}")),
    }
}
