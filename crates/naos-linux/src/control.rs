//! The control thread: what the process does with its VM.
//!
//! `vm.rs` knows how to run a VM. This file decides what happens to it: it
//! holds the VM the process has, if it has one, waits, and acts on
//! whatever comes first.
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
//! What a guest's own ending leads to depends on the rule the process was
//! started with (`Rule`). One-shot, the default: the process ends with its
//! VM, whichever way the VM ended. Reusable (`--reusable`): a guest that
//! resets is booted again from its definition, one that halts leaves a
//! stopped VM, and the process goes on until it is told to end.
//!
//! What outlives a VM is owned here and not by the VM: the signal thread
//! and the control socket. The terminal's saved mode belongs to a running
//! VM whose console is the terminal, and is put back when that VM stops,
//! so that a VMM with no guest running leaves the terminal as it found it.

use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;

use crate::api::{Api, Call, Report};
use crate::config::{self, VmConfig};
use crate::protocol::{self, Info, Request, RequestLine, Response, Rule, State, Status};
use crate::signals;
use crate::term::RawTermGuard;
use crate::vcpu::Ended;
use crate::virtio::test_device::TestDevice;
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

/// What `run` is given besides a VM's definition.
#[derive(Debug)]
pub struct Options<'a> {
    /// Where to make the control socket, if there is to be one.
    pub api_socket: Option<&'a Path>,
    /// What the process does with the VMs it is given.
    pub rule: Rule,
    /// The name the process was given, which `info` repeats.
    pub id: Option<&'a str>,
    /// Give each VM the loopback device that tests use, after its
    /// definition's own devices. It is not part of a definition.
    pub test_device: bool,
}

/// Run the VM that `config` defines, or with none wait to be given one on
/// the control socket, until the process is to end.
///
/// Returns `Ok` when the process was asked to end, and when a one-shot
/// VMM's guest stopped. Returns the error if the VM it was started with
/// could not be made, or a VM failed.
pub fn run(config: Option<VmConfig>, options: &Options) -> Result<()> {
    // Before any thread exists, so that every thread blocks them.
    signals::block()?;
    let exit = EventFd::new(libc::EFD_NONBLOCK).context("Failed to create the exit eventfd")?;
    signals::spawn(
        exit.try_clone()
            .context("Failed to clone the exit eventfd")?,
    )?;

    let id = options.id.map(str::to_owned);
    let report = Report::new(Info {
        state: State::Empty,
        status: Status::None,
        error: None,
        rule: options.rule,
        config: None,
        id: id.clone(),
        pid: std::process::id(),
        protocol: protocol::VERSION,
    });
    // Before any VM: a socket that cannot be made should cost nothing.
    let api = options
        .api_socket
        .map(|path| Api::start(path, report.clone()))
        .transpose()?;

    let epoll = Epoll::new().context("Failed to create the control loop's epoll")?;
    watch(&epoll, &exit, Dispatch::Exit)?;
    // With no socket there is no such event, and naos is what it was before
    // it had one.
    if let Some(api) = &api {
        watch(&epoll, api.event(), Dispatch::Api)?;
    }

    let mut control = Control {
        epoll,
        exit,
        api,
        rule: options.rule,
        id,
        test_device: options.test_device,
        given: 0,
        slot: Slot::Empty,
        doing: None,
        error: None,
        report,
    };
    if let Some(config) = config {
        control.create(config)?;
        control.start()?;
    }
    control.wait()
}

/// Have the control loop woken when `eventfd` is written.
fn watch(epoll: &Epoll, eventfd: &EventFd, dispatch: Dispatch) -> Result<()> {
    let event = EpollEvent::new(EventSet::IN, dispatch.token());
    epoll
        .ctl(ControlOperation::Add, eventfd.as_raw_fd(), event)
        .with_context(|| format!("Failed to watch for {dispatch:?}"))
}

/// The VM a process has, if it has one.
enum Slot {
    /// None, and there has not been one.
    Empty,
    /// None: the last one was deleted.
    Deleted,
    /// A definition that has not been started.
    Created(VmConfig),
    /// A VM whose threads exist.
    Live(Box<Live>),
    /// A definition whose VM has ended.
    Stopped(VmConfig),
}

/// A VM whose threads exist, and what goes with it.
struct Live {
    config: VmConfig,
    /// Whether it is paused.
    paused: bool,
    // The order of these two matters: the VM's threads are joined, when it
    // drops, before the terminal is put back, so that nothing reads the
    // terminal or writes to it after that.
    vm: RunningVm,
    /// The terminal's mode from before this VM, if its console is the
    /// terminal.
    _raw_term: Option<RawTermGuard>,
}

/// Whether the process goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    Continue,
    End,
}

/// The control loop's state.
struct Control {
    epoll: Epoll,
    exit: EventFd,
    api: Option<Api>,
    rule: Rule,
    /// The name the process was given, if it was given one.
    id: Option<String>,
    test_device: bool,
    /// How many VMs this process has been given.
    given: u32,
    slot: Slot,
    /// What is being done to the VM, while it is being done: one of the
    /// states that are a request under way.
    doing: Option<State>,
    /// Why the last thing asked of the VM failed, if it did.
    error: Option<String>,
    /// Where `info` is answered from. Written at every change.
    report: Report,
}

impl Control {
    /// Wait, and act on what happens, until the process is to end.
    fn wait(mut self) -> Result<()> {
        // One event at a time. Acting on one can end a VM and start
        // another, and an event that was collected with it and belongs to
        // the VM that ended would then be taken for the new VM's. An event
        // that is still true is there at the next wait.
        let mut events = [EpollEvent::default(); 1];
        loop {
            let count = match self.epoll.wait(-1, &mut events) {
                Ok(count) => count,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("The control loop's epoll failed"),
            };
            for event in &events[..count] {
                let next = match Dispatch::from_token(event.data()) {
                    // Asked to end, by a signal or from the terminal: the
                    // VM is stopped, and that is not a failure.
                    Some(Dispatch::Exit) => {
                        let _ = self.exit.read();
                        self.stop_vm()?;
                        Next::End
                    }
                    Some(Dispatch::Reset | Dispatch::GuestExit) => self.guest_ended()?,
                    Some(Dispatch::Api) => self.answer_calls()?,
                    None => bail!("The control loop was woken by nothing it knows"),
                };
                if next == Next::End {
                    return Ok(());
                }
            }
        }
    }

    /// The state the VM is in, between one request and the next.
    fn state(&self) -> State {
        match &self.slot {
            Slot::Empty => State::Empty,
            Slot::Deleted => State::Deleted,
            Slot::Created(_) => State::Created,
            Slot::Live(live) if live.paused => State::Paused,
            Slot::Live(_) => State::Running,
            Slot::Stopped(_) => State::Stopped,
        }
    }

    /// What `info` says now.
    fn info(&self) -> Info {
        Info {
            state: self.doing.unwrap_or_else(|| self.state()),
            status: if self.error.is_some() {
                Status::Error
            } else {
                Status::None
            },
            error: self.error.clone(),
            rule: self.rule,
            config: self.config().cloned(),
            id: self.id.clone(),
            pid: std::process::id(),
            protocol: protocol::VERSION,
        }
    }

    /// Tell the API thread what `info` says now.
    fn publish(&self) {
        self.report.set(self.info());
    }

    /// Do `work`, with `info` saying `state` for as long as it takes.
    fn during<T>(&mut self, state: State, work: impl FnOnce(&mut Self) -> T) -> T {
        self.doing = Some(state);
        self.publish();
        let done = work(self);
        self.doing = None;
        self.publish();
        done
    }

    /// Give this process a VM. This is the only way one gets in, and so the
    /// only place that has to know the one-shot rule: whatever request or
    /// flag led here, a one-shot VMM takes one VM in its life.
    fn create(&mut self, config: VmConfig) -> Result<()> {
        if !matches!(self.slot, Slot::Empty | Slot::Deleted) {
            bail!("there is already a VM");
        }
        if self.rule == Rule::OneShot && self.given > 0 {
            bail!("this is a one-shot VMM, and it has had its VM");
        }
        self.during(State::Creating, |control| {
            control.given += 1;
            control.slot = Slot::Created(config);
        });
        Ok(())
    }

    /// Build the created VM and start its guest. If it cannot be built it
    /// stays created.
    fn start(&mut self) -> Result<()> {
        self.during(State::Starting, Self::build_and_start)
    }

    fn build_and_start(&mut self) -> Result<()> {
        let Slot::Created(config) = &self.slot else {
            bail!("there is no VM to start");
        };
        let mut devices = config::devices(config)?;
        if self.test_device {
            devices.push(Box::new(TestDevice::default()));
        }
        let vm = Vm::new(config, devices)?;
        // Raw mode before anything reads stdin, and for as long as this VM
        // runs.
        let raw_term = if config.console.is_stdio() {
            let guard = RawTermGuard::new(libc::STDIN_FILENO)
                .context("Failed to put the terminal into raw mode")?;
            Some(guard)
        } else {
            None
        };
        let vm = vm.start(&self.exit)?;
        watch(&self.epoll, vm.reset_event(), Dispatch::Reset)?;
        watch(&self.epoll, vm.guest_exit_event(), Dispatch::GuestExit)?;
        let config = config.clone();
        self.slot = Slot::Live(Box::new(Live {
            config,
            paused: false,
            vm,
            _raw_term: raw_term,
        }));
        Ok(())
    }

    /// Stop the VM if it is running or paused, wait for its threads, and
    /// say how the guest ended. The VM is then a stopped one, and
    /// everything it took has been given back.
    ///
    /// If one of its threads had failed, that is the error, and the VM is
    /// stopped all the same. What becomes of the error is the caller's to
    /// decide: it ends a one-shot VMM, and a reusable one keeps it for
    /// `info`.
    fn stop_vm(&mut self) -> Result<Ended> {
        let ended = self.join_vm();
        self.publish();
        ended
    }

    /// The same, without yet reporting that the VM is stopped: `info`
    /// goes on saying `stopping`, and the caller reports what comes next.
    ///
    /// This is for a VM that is to be started again at once. To whoever
    /// watches, a VM that is reported `stopped` has ended and is waiting
    /// to be dealt with, and a VM that is being booted again is not that.
    fn join_vm(&mut self) -> Result<Ended> {
        let live = match std::mem::replace(&mut self.slot, Slot::Empty) {
            Slot::Live(live) => *live,
            other => {
                self.slot = other;
                return Ok(Ended::Stopped);
            }
        };
        let Live {
            config,
            vm,
            _raw_term: raw_term,
            ..
        } = live;
        // Closing the eventfds takes them out of the epoll set, and the
        // join closes them. Taking them out by hand first means that
        // nothing from this VM can wake the loop once it is gone.
        for eventfd in [vm.reset_event(), vm.guest_exit_event()] {
            let _ = self.epoll.ctl(
                ControlOperation::Delete,
                eventfd.as_raw_fd(),
                EpollEvent::default(),
            );
        }
        self.slot = Slot::Stopped(config);
        self.doing = Some(State::Stopping);
        self.publish();
        // The threads are joined, and then the terminal is put back.
        let ended = vm.join();
        drop(raw_term);
        self.doing = None;
        ended
    }

    /// The guest has stopped by itself, or one of the VM's threads has
    /// failed.
    fn guest_ended(&mut self) -> Result<Next> {
        if !matches!(self.slot, Slot::Live(_)) {
            // Not reached: a VM's two events leave the set when it is
            // stopped, and the loop takes one event at a time.
            bail!("A guest ended and there is no running VM");
        }
        // Joining says how the guest ended, and whether a thread failed. A
        // one-shot VMM ends with that error, as it ends with its VM. A
        // reusable one is left with a stopped VM, and `info` says why.
        let ended = match self.join_vm() {
            Ok(ended) => ended,
            Err(error) if self.rule == Rule::Reusable => {
                let error = error.context("the VM failed");
                eprintln!("naos: {error:#}");
                self.error = Some(format!("{error:#}"));
                self.publish();
                return Ok(Next::Continue);
            }
            Err(error) => {
                self.publish();
                return Err(error);
            }
        };
        match (self.rule, ended) {
            // One-shot: the process ends with its VM, whichever way the
            // VM ended.
            (Rule::OneShot, _) => {
                self.publish();
                Ok(Next::End)
            }
            (Rule::Reusable, Ended::Reset) => {
                // The guest asked for a reboot, and gets one: a new VM
                // from the same definition. If that cannot be built, the
                // VM stays stopped and the process goes on.
                if let Err(error) = self.start_again() {
                    let error = error.context("the guest reset and could not be started again");
                    eprintln!("naos: {error:#}");
                    self.error = Some(format!("{error:#}"));
                    self.publish();
                }
                Ok(Next::Continue)
            }
            (Rule::Reusable, Ended::Halted | Ended::Stopped) => {
                self.publish();
                Ok(Next::Continue)
            }
        }
    }

    /// Start the stopped VM again from its definition. This is the same VM
    /// to whoever gave it, so it is not counted as another.
    fn start_again(&mut self) -> Result<()> {
        let config = match std::mem::replace(&mut self.slot, Slot::Empty) {
            Slot::Stopped(config) => config,
            other => {
                self.slot = other;
                bail!("there is no stopped VM");
            }
        };
        self.slot = Slot::Created(config);
        self.doing = Some(State::Starting);
        self.publish();
        let started = self.build_and_start();
        self.doing = None;
        if started.is_ok() {
            self.error = None;
            self.publish();
        } else if let Slot::Created(config) = std::mem::replace(&mut self.slot, Slot::Empty) {
            // It was a stopped VM, and is one still. That it is stopped
            // is reported by the caller, with the reason, in one report:
            // a watcher is not told of a stopped VM with nothing wrong
            // and then of what was wrong.
            self.slot = Slot::Stopped(config);
        }
        started
    }

    /// Answer every request that is waiting.
    fn answer_calls(&mut self) -> Result<Next> {
        let Some(api) = &self.api else {
            return Ok(Next::Continue);
        };
        // Before taking the requests: one that arrives after this is read
        // writes again.
        let _ = api.event().read();
        while let Some(Call { request, reply }) = self.api.as_ref().and_then(Api::next_call) {
            let (response, next) = self.answer(request);
            // The client may have gone, which changes nothing here.
            reply.send(response);
            if next? == Next::End {
                return Ok(Next::End);
            }
        }
        Ok(Next::Continue)
    }

    /// Do what one request asks. Returns the answer, and whether the
    /// process goes on: an error there is a VM that had failed, which ends
    /// the process with that error.
    ///
    /// A request that is refused changes nothing. One that is tried and
    /// fails leaves its reason for `info` to give, until something asked
    /// of the VM succeeds.
    fn answer(&mut self, asked: RequestLine) -> (Response, Result<Next>) {
        let RequestLine { request, config } = asked;
        if let Err(why) = self.state().after(request, self.rule) {
            return (Response::Error(why.to_owned()), Ok(Next::Continue));
        }
        let (done, next) = match request {
            // The API thread answers these from the report. This is the
            // same answer.
            Request::Info | Request::Watch => {
                return (Response::Ok(Some(self.info())), Ok(Next::Continue));
            }
            Request::Pause => self.changed(|control| {
                let live = control.live()?;
                live.vm.pause()?;
                live.paused = true;
                Ok(())
            }),
            Request::Resume => self.changed(|control| {
                let live = control.live()?;
                live.vm.resume()?;
                live.paused = false;
                Ok(())
            }),
            Request::Create => self.changed(|control| {
                control.create(config.context("create needs the VM's definition")?)
            }),
            Request::Start => self.changed(Self::start),
            Request::Delete => self.changed(|control| {
                control.during(State::Deleting, |control| control.slot = Slot::Deleted);
                Ok(())
            }),
            Request::Reboot => match self.join_vm() {
                // Unlike the other requests, this one can fail half done.
                Ok(_) => self.changed(|control| {
                    control
                        .start_again()
                        .context("the VM was stopped and could not be started again")
                }),
                // A thread of the VM had failed. It is stopped, and is not
                // started again: whoever asked is told, and decides.
                Err(error) => self.changed(|_| {
                    Err(error.context("the VM had failed, and was not started again"))
                }),
            },
            Request::Stop | Request::Shutdown => {
                // Under the one-shot rule the process ends with its VM,
                // and `shutdown` ends it under either.
                let ends = request == Request::Shutdown || self.rule == Rule::OneShot;
                match self.stop_vm() {
                    Ok(_) if ends => (Ok(()), Next::End),
                    Ok(_) => (Ok(()), Next::Continue),
                    // A thread of the VM had failed. A process that is
                    // ending ends with that error.
                    Err(error) if ends => return (failed(&error), Err(error)),
                    // A reusable VMM has the stopped VM that was asked
                    // for, and `info` says what was wrong with it.
                    Err(error) => self.changed(|_| Err(error.context("the VM had failed"))),
                }
            }
        };
        match done {
            Ok(()) => (Response::Ok(None), Ok(next)),
            Err(error) => (failed(&error), Ok(next)),
        }
    }

    /// Do `work`, which a request asked for and the state allows, and keep
    /// for `info` whether it failed.
    fn changed(&mut self, work: impl FnOnce(&mut Self) -> Result<()>) -> (Result<()>, Next) {
        let done = work(self);
        self.error = done.as_ref().err().map(|error| format!("{error:#}"));
        self.publish();
        (done, Next::Continue)
    }

    /// The definition of the VM there is, if there is one.
    fn config(&self) -> Option<&VmConfig> {
        match &self.slot {
            Slot::Empty | Slot::Deleted => None,
            Slot::Created(config) | Slot::Stopped(config) => Some(config),
            Slot::Live(live) => Some(&live.config),
        }
    }

    /// The running or paused VM, for a request that needs one.
    fn live(&mut self) -> Result<&mut Live> {
        match &mut self.slot {
            Slot::Live(live) => Ok(live),
            _ => bail!("there is no running VM"),
        }
    }
}

/// An error as the answer to a client.
fn failed(error: &anyhow::Error) -> Response {
    Response::Error(format!("{error:#}"))
}

/// How long `ctl` waits for an answer. The slow requests are a pause, which
/// waits for the disk to finish what it is doing, and a boot, which reads
/// the kernel and the initramfs into the guest's memory.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// The client: send one request to the naos listening on `socket`, and
/// print the answer if it has one. `definition` is the file that holds the
/// VM's definition, which `create` needs and nothing else takes.
///
/// An error from naos, and a socket that cannot be reached, are errors
/// here too.
pub fn ctl(socket: &Path, request: Request, definition: Option<&Path>) -> Result<()> {
    let config = match (request, definition) {
        // naos checks the definition's own rules when it takes it.
        (Request::Create, Some(file)) => Some(VmConfig::from_file(file)?),
        (Request::Create, None) => bail!("create needs a definition file: ctl create <FILE>"),
        (_, Some(_)) => bail!("only create takes a definition file"),
        (_, None) => None,
    };
    let request = RequestLine { request, config };

    let shown = socket.display();
    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("Failed to connect to the control socket {shown}"))?;
    stream
        .set_read_timeout(Some(ANSWER_TIMEOUT))
        .context("Failed to set a timeout on the control socket")?;
    stream
        .write_all(&protocol::request_line(&request))
        .with_context(|| format!("Failed to send the request to {shown}"))?;

    let mut answers = BufReader::new(stream);
    let mut answer = String::new();
    answers
        .read_line(&mut answer)
        .with_context(|| format!("No answer from {shown}"))?;
    if answer.is_empty() {
        bail!("{shown} closed the connection without an answer");
    }
    let info = match serde_json::from_str(&answer).context("The answer is not one naos gives")? {
        Response::Ok(None) => return Ok(()),
        Response::Ok(Some(info)) => info,
        Response::Error(why) => return Err(anyhow!("{why}")),
    };
    if request.request != Request::Watch {
        let text = serde_json::to_string_pretty(&info).context("Failed to print the answer")?;
        return writeln!(io::stdout(), "{text}").context("Failed to print the answer");
    }

    // A watcher prints what it is told as it is told it, a line for each,
    // for as long as naos is there to tell it. There may be a long time
    // between two changes.
    answers
        .get_ref()
        .set_read_timeout(None)
        .context("Failed to set a timeout on the control socket")?;
    let mut info = info;
    loop {
        let text = serde_json::to_string(&info).context("Failed to print the answer")?;
        writeln!(io::stdout(), "{text}").context("Failed to print the answer")?;
        answer.clear();
        let read = answers
            .read_line(&mut answer)
            .with_context(|| format!("Failed to read from {shown}"))?;
        if read == 0 {
            // naos has ended, or has dropped a watcher that fell behind.
            return Ok(());
        }
        info = match serde_json::from_str(&answer).context("The answer is not one naos gives")? {
            Response::Ok(Some(info)) => info,
            Response::Ok(None) => bail!("{shown} sent a change that says nothing"),
            Response::Error(why) => return Err(anyhow!("{why}")),
        };
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{Control, Dispatch, Epoll, EventFd, Request, RequestLine, Response, Rule, Slot};
    use super::{Info, Next, Report, State, Status, VmConfig};

    // A stopped VM that cannot be booted again, after a guest's reset or
    // for `reboot`, is a stopped VM still, with its definition.
    #[test]
    fn a_vm_that_cannot_be_booted_again_stays_stopped() {
        let mut reusable = control(Rule::Reusable);
        reusable.slot = Slot::Stopped(definition("/nonexistent/naos/kernel"));
        assert!(reusable.start_again().is_err());
        assert_eq!(reusable.state(), State::Stopped);
        assert_eq!(
            reusable.config(),
            Some(&definition("/nonexistent/naos/kernel"))
        );
        // And with no stopped VM there is nothing to boot again.
        reusable.slot = Slot::Empty;
        assert!(reusable.start_again().is_err());
        assert_eq!(reusable.state(), State::Empty);
    }

    /// A control loop with no VM, no socket and no threads.
    fn control(rule: Rule) -> Control {
        Control {
            epoll: Epoll::new().unwrap(),
            exit: EventFd::new(libc::EFD_NONBLOCK).unwrap(),
            api: None,
            rule,
            id: None,
            test_device: false,
            given: 0,
            slot: Slot::Empty,
            doing: None,
            error: None,
            report: Report::new(Info {
                state: State::Empty,
                status: Status::None,
                error: None,
                rule,
                config: None,
                id: None,
                pid: std::process::id(),
                protocol: 1,
            }),
        }
    }

    fn definition(kernel: &str) -> VmConfig {
        VmConfig::new(PathBuf::from(kernel))
    }

    fn ask(control: &mut Control, request: Request) -> Result<Next, String> {
        let config = (request == Request::Create).then(|| definition("/asked"));
        match control.answer(RequestLine { request, config }) {
            (Response::Ok(_), next) => Ok(next.unwrap()),
            (Response::Error(why), _) => Err(why),
        }
    }

    #[test]
    fn every_event_has_its_own_token() {
        for event in Dispatch::ALL {
            assert_eq!(Dispatch::from_token(event.token()), Some(event));
        }
        assert_eq!(Dispatch::from_token(Dispatch::ALL.len() as u64), None);
    }

    // The one-shot rule is a count kept where VMs are created, and holds
    // whatever state the VMM is in: here the slot is emptied by hand, which
    // no request to a one-shot VMM can do.
    #[test]
    fn a_one_shot_vmm_is_given_one_vm_in_its_life() {
        let mut one_shot = control(Rule::OneShot);
        one_shot.create(definition("/first")).unwrap();
        assert_eq!(one_shot.state(), State::Created);
        let error = one_shot.create(definition("/second")).unwrap_err();
        assert_eq!(error.to_string(), "there is already a VM");

        one_shot.slot = Slot::Empty;
        let error = one_shot.create(definition("/second")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "this is a one-shot VMM, and it has had its VM"
        );
        assert_eq!(one_shot.state(), State::Empty);
        assert_eq!(
            ask(&mut one_shot, Request::Create).unwrap_err(),
            "this is a one-shot VMM, and it has had its VM"
        );
        assert_eq!(one_shot.state(), State::Empty);
    }

    #[test]
    fn a_reusable_vmm_is_given_one_vm_after_another() {
        let mut reusable = control(Rule::Reusable);
        for kernel in ["/first", "/second", "/third"] {
            reusable.create(definition(kernel)).unwrap();
            assert_eq!(reusable.config(), Some(&definition(kernel)));
            // One at a time, all the same.
            let error = reusable.create(definition("/other")).unwrap_err();
            assert_eq!(error.to_string(), "there is already a VM");
            assert_eq!(reusable.config(), Some(&definition(kernel)));
            // As if it had run and stopped.
            reusable.slot = Slot::Stopped(definition(kernel));
            assert_eq!(ask(&mut reusable, Request::Delete), Ok(Next::Continue));
            assert_eq!(reusable.state(), State::Deleted);
            assert_eq!(reusable.config(), None);
        }
    }

    // What a request does to the VMM is what the state table says it does,
    // for the requests that need no guest.
    #[test]
    fn requests_that_need_no_guest_do_what_the_table_says() {
        for rule in [Rule::OneShot, Rule::Reusable] {
            let mut control = control(rule);
            assert_eq!(
                ask(&mut control, Request::Start).unwrap_err(),
                "there is no VM"
            );
            assert_eq!(ask(&mut control, Request::Create), Ok(Next::Continue));
            assert_eq!(control.state(), State::Created);
            assert_eq!(control.config(), Some(&definition("/asked")));
            assert_eq!(
                ask(&mut control, Request::Create).unwrap_err(),
                "there is already a VM"
            );
            // A kernel that is not there: the start fails, says why, and
            // the VM is still a created one, with the reason kept.
            let why = ask(&mut control, Request::Start).unwrap_err();
            assert_eq!(control.state(), State::Created);
            let info = control.report.get();
            assert_eq!(info, control.info());
            assert_eq!((info.state, info.status), (State::Created, Status::Error));
            assert_eq!(info.error, Some(why));
            // A request that is refused leaves the reason where it is.
            assert!(ask(&mut control, Request::Pause).is_err());
            assert_eq!(control.report.get().status, Status::Error);
            // `stop` is refused, and so does not end a one-shot VMM.
            assert_eq!(
                ask(&mut control, Request::Stop).unwrap_err(),
                "the VM has not been started"
            );
            assert_eq!(ask(&mut control, Request::Shutdown), Ok(Next::End));
        }

        // A stopped VM: `stop` is refused under both rules, and only a
        // reusable VMM forgets it.
        let mut one_shot = control(Rule::OneShot);
        one_shot.slot = Slot::Stopped(definition("/k"));
        assert!(ask(&mut one_shot, Request::Delete).is_err());
        assert!(ask(&mut one_shot, Request::Reboot).is_err());
        assert_eq!(one_shot.state(), State::Stopped);
        let mut reusable = control(Rule::Reusable);
        reusable.slot = Slot::Stopped(definition("/k"));
        let again = "the VM has stopped: delete it and create it again";
        assert_eq!(ask(&mut reusable, Request::Reboot).unwrap_err(), again);
        assert_eq!(ask(&mut reusable, Request::Start).unwrap_err(), again);
        assert_eq!(reusable.state(), State::Stopped);
    }

    // What `info` is answered from follows every change, and a failure is
    // kept until something asked of the VM succeeds.
    #[test]
    fn the_report_follows_the_vm_and_keeps_the_last_failure() {
        let mut reusable = control(Rule::Reusable);
        let reported = |control: &Control| {
            let info = control.report.get();
            assert_eq!(info, control.info());
            (info.state, info.status)
        };
        assert_eq!(ask(&mut reusable, Request::Create), Ok(Next::Continue));
        assert_eq!(reported(&reusable), (State::Created, Status::None));
        assert_eq!(reusable.report.get().config, Some(definition("/asked")));

        assert!(ask(&mut reusable, Request::Start).is_err());
        assert_eq!(reported(&reusable), (State::Created, Status::Error));

        // A created VM that cannot be started can be deleted, and the
        // failure goes with it.
        assert_eq!(ask(&mut reusable, Request::Delete), Ok(Next::Continue));
        assert_eq!(reported(&reusable), (State::Deleted, Status::None));
        assert_eq!(reusable.report.get().error, None);
        assert_eq!(reusable.report.get().config, None);
        assert_eq!(
            ask(&mut reusable, Request::Delete).unwrap_err(),
            "there is no VM"
        );

        // And another created after it.
        assert_eq!(ask(&mut reusable, Request::Create), Ok(Next::Continue));
        assert_eq!(reported(&reusable), (State::Created, Status::None));

        // A stopped VM that cannot be started again says so.
        reusable.slot = Slot::Stopped(definition("/nonexistent/naos/kernel"));
        assert!(reusable.start_again().is_err());
        assert_eq!(reusable.state(), State::Stopped);
        // That it is stopped is its caller's to report, with the reason,
        // so that the two are one report.
        assert_eq!(reusable.report.get().state, State::Starting);
        reusable.error = Some("why".to_owned());
        reusable.publish();
        assert_eq!(reported(&reusable), (State::Stopped, Status::Error));
    }

    // While something is being done to the VM, `info` names it.
    #[test]
    fn info_names_what_is_being_done_while_it_is_done() {
        let mut control = control(Rule::Reusable);
        for doing in [
            State::Creating,
            State::Starting,
            State::Stopping,
            State::Deleting,
        ] {
            let seen = control.during(doing, |control| control.report.get().state);
            assert_eq!(seen, doing);
            assert_eq!(control.report.get().state, State::Empty);
        }
        // A start that fails was a start for as long as it took. The
        // report is read by another thread while the start is under way.
        control
            .create(definition("/nonexistent/naos/kernel"))
            .unwrap();
        let report = control.report.clone();
        let (seen, done) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
        let watcher = std::thread::spawn(move || {
            let mut states = vec![report.get().state];
            while done.1.try_recv().is_err() {
                let state = report.get().state;
                if states.last() != Some(&state) {
                    states.push(state);
                }
            }
            seen.0.send(states).unwrap();
        });
        // Long enough for the watcher to be watching.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let started = control.during(State::Starting, |control| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            control.build_and_start()
        });
        assert!(started.is_err());
        std::thread::sleep(std::time::Duration::from_millis(50));
        done.0.send(()).unwrap();
        watcher.join().unwrap();
        assert_eq!(
            seen.1.recv().unwrap(),
            [State::Created, State::Starting, State::Created]
        );
    }

    /// `jmp $`: a guest that runs for ever.
    const SPIN: [u8; 2] = [0xEB, 0xFE];
    /// `int3`: with `fail_on_a_breakpoint`, a guest whose vCPU thread
    /// fails as soon as it runs.
    const BREAKPOINT: [u8; 1] = [0xCC];

    /// Give `control` a running VM whose kernel is `code`, as `start` would,
    /// and with a vCPU that fails at a breakpoint. `None` without KVM.
    fn run(control: &mut Control, name: &str, code: &[u8]) -> Option<()> {
        if !std::path::Path::new("/dev/kvm").exists()
            || std::fs::File::options()
                .read(true)
                .write(true)
                .open("/dev/kvm")
                .is_err()
        {
            eprintln!("skipping: needs /dev/kvm");
            return None;
        }
        let scratch =
            std::env::temp_dir().join(format!("naos_control_{name}_{}", std::process::id()));
        let kernel = scratch.with_extension("elf");
        std::fs::write(
            &kernel,
            crate::kernel::tests::elf64_running(0x10_0000, code),
        )
        .unwrap();
        let mut config = definition(kernel.to_str().unwrap());
        config.memory_mib = 32;
        config.console = super::super::config::ConsoleConfig::File(scratch.with_extension("log"));

        let vm = super::Vm::new(&config, Vec::new()).unwrap();
        vm.fail_on_a_breakpoint();
        let vm = vm.start(&control.exit).unwrap();
        super::watch(&control.epoll, vm.reset_event(), Dispatch::Reset).unwrap();
        super::watch(&control.epoll, vm.guest_exit_event(), Dispatch::GuestExit).unwrap();
        control.given += 1;
        control.slot = Slot::Live(Box::new(super::Live {
            config,
            paused: false,
            vm,
            _raw_term: None,
        }));
        control.publish();
        let _ = std::fs::remove_file(kernel);
        Some(())
    }

    /// Wait for the control loop's next event, as `wait` does.
    fn next_event(control: &Control) -> Dispatch {
        let mut events = [super::EpollEvent::default(); 1];
        assert_eq!(
            control.epoll.wait(10_000, &mut events).unwrap(),
            1,
            "no event"
        );
        Dispatch::from_token(events[0].data()).unwrap()
    }

    // A VM whose thread fails does not take a reusable VMM with it: the VM
    // is a stopped one, `info` says what went wrong, and the VMM goes on
    // to its next VM.
    #[test]
    fn a_vm_that_fails_leaves_a_reusable_vmm_with_a_stopped_vm_and_the_reason() {
        let mut reusable = control(Rule::Reusable);
        if run(&mut reusable, "fails", &BREAKPOINT).is_none() {
            return;
        }
        assert_eq!(next_event(&reusable), Dispatch::GuestExit);
        assert_eq!(reusable.guest_ended().unwrap(), Next::Continue);

        let info = reusable.report.get();
        assert_eq!(info, reusable.info());
        assert_eq!((info.state, info.status), (State::Stopped, Status::Error));
        let why = info.error.unwrap();
        assert!(why.starts_with("the VM failed: "), "{why}");
        assert!(why.contains("Unexpected vCPU exit"), "{why}");
        assert!(info.config.is_some());

        // It is a stopped VM like any other, and the error goes with it.
        assert!(ask(&mut reusable, Request::Stop).is_err());
        assert_eq!(reusable.report.get().status, Status::Error);
        assert_eq!(ask(&mut reusable, Request::Delete), Ok(Next::Continue));
        let info = reusable.report.get();
        assert_eq!((info.state, info.status), (State::Deleted, Status::None));
        assert_eq!(ask(&mut reusable, Request::Create), Ok(Next::Continue));
    }

    // A one-shot VMM ends with its VM, and with the error if it failed.
    #[test]
    fn a_vm_that_fails_ends_a_one_shot_vmm_with_the_error() {
        let mut one_shot = control(Rule::OneShot);
        if run(&mut one_shot, "fails_one_shot", &BREAKPOINT).is_none() {
            return;
        }
        assert_eq!(next_event(&one_shot), Dispatch::GuestExit);
        let error = one_shot.guest_ended().unwrap_err();
        assert!(
            format!("{error:#}").contains("Unexpected vCPU exit"),
            "{error:#}"
        );
        assert_eq!(one_shot.state(), State::Stopped);

        // And when it is a request that finds the failure.
        let mut one_shot = control(Rule::OneShot);
        run(&mut one_shot, "fails_one_shot_stop", &BREAKPOINT).unwrap();
        assert_eq!(next_event(&one_shot), Dispatch::GuestExit);
        let asked = RequestLine {
            request: Request::Stop,
            config: None,
        };
        let (response, next) = one_shot.answer(asked);
        assert!(matches!(response, Response::Error(why) if why.contains("Unexpected vCPU exit")));
        assert!(next.is_err());
    }

    // A request can be what finds that a VM had failed. `stop` and `reboot`
    // leave a reusable VMM with the stopped VM and the reason, and
    // `shutdown`, which ends the process, ends it with the error.
    #[test]
    fn a_request_that_finds_a_failed_vm_says_so_and_a_reusable_vmm_goes_on() {
        for (request, said) in [
            (Request::Stop, "the VM had failed: "),
            (
                Request::Reboot,
                "the VM had failed, and was not started again: ",
            ),
        ] {
            let mut reusable = control(Rule::Reusable);
            if run(&mut reusable, &format!("found_{request:?}"), &BREAKPOINT).is_none() {
                return;
            }
            // The VM has failed, and the control loop has not acted on it.
            assert_eq!(next_event(&reusable), Dispatch::GuestExit);
            let why = ask(&mut reusable, request).unwrap_err();
            assert!(why.starts_with(said), "{why}");
            assert!(why.contains("Unexpected vCPU exit"), "{why}");
            let info = reusable.report.get();
            assert_eq!((info.state, info.status), (State::Stopped, Status::Error));
            assert_eq!(info.error, Some(why));
            // Nothing of the VM is left to wake the loop.
            let mut events = [super::EpollEvent::default(); 1];
            assert_eq!(reusable.epoll.wait(50, &mut events).unwrap(), 0);
        }

        let mut reusable = control(Rule::Reusable);
        run(&mut reusable, "found_shutdown", &BREAKPOINT).unwrap();
        assert_eq!(next_event(&reusable), Dispatch::GuestExit);
        let asked = RequestLine {
            request: Request::Shutdown,
            config: None,
        };
        let (response, next) = reusable.answer(asked);
        assert!(matches!(response, Response::Error(_)));
        assert!(next.is_err());
    }

    // The requests that need a guest, against one that runs for ever.
    #[test]
    fn a_running_vm_is_paused_resumed_and_stopped() {
        let mut reusable = control(Rule::Reusable);
        if run(&mut reusable, "runs", &SPIN).is_none() {
            return;
        }
        let state = |control: &Control| {
            let info = control.report.get();
            assert_eq!(info, control.info());
            assert_eq!(info.status, Status::None);
            info.state
        };
        assert_eq!(state(&reusable), State::Running);
        assert_eq!(ask(&mut reusable, Request::Pause), Ok(Next::Continue));
        assert_eq!(state(&reusable), State::Paused);
        assert_eq!(
            ask(&mut reusable, Request::Pause).unwrap_err(),
            "the VM is already paused"
        );
        assert_eq!(ask(&mut reusable, Request::Resume), Ok(Next::Continue));
        assert_eq!(state(&reusable), State::Running);
        assert_eq!(ask(&mut reusable, Request::Stop), Ok(Next::Continue));
        assert_eq!(state(&reusable), State::Stopped);

        // One-shot, `stop` ends the process.
        let mut one_shot = control(Rule::OneShot);
        run(&mut one_shot, "runs_one_shot", &SPIN).unwrap();
        assert_eq!(ask(&mut one_shot, Request::Pause), Ok(Next::Continue));
        assert_eq!(ask(&mut one_shot, Request::Stop), Ok(Next::End));
        assert_eq!(state(&one_shot), State::Stopped);
    }
}
