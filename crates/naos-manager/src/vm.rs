//! One VM: the task that owns its record, its VMM's process, and the
//! connection on which that VMM tells of its changes.
//!
//! Everything asked of a VM is a message to its task, and the task does
//! one at a time, so that two clients cannot start the same VM twice. A
//! client that goes away in the middle changes nothing: the work is the
//! task's, and it finishes it.
//!
//! What the task knows of its VM it also publishes, so that a VM can be
//! listed while its task is busy starting it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use naos_api::config::NetConfig;
use naos_api::manager::{ApiError, ErrorCode, Vm};
use naos_api::protocol::{Info, Request, State, Status};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::adopt::{self, Found};
use crate::net::{self, Network};
use crate::states::{self, Action};
use crate::store::{Record, Store, timestamp};
use crate::vmm::{self, Launch, PidFile, Process, Watch};

/// How long the manager waits for a VMM. Nothing a VMM does, or fails to
/// do, holds a VM's task for longer than these.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// For a VMM to say that its guest is running.
    pub start: Duration,
    /// For a VMM to answer a request.
    pub answer: Duration,
    /// For a VMM to end after each way of asking it to: `shutdown` on its
    /// socket, a `SIGTERM`, a second `SIGTERM`, and a `SIGKILL`.
    pub stop: Duration,
    /// For a client that follows a console or the events to take what it
    /// is sent. One that does not is dropped.
    pub reader: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            start: Duration::from_secs(30),
            answer: vmm::ANSWER_LIMIT,
            stop: Duration::from_secs(10),
            reader: Duration::from_secs(30),
        }
    }
}

/// How long a VMM that is failing has to say why before it is ended.
const LAST_WORD: Duration = Duration::from_secs(2);

/// How long to leave a socket that is not there yet.
const CONNECT_RETRY: Duration = Duration::from_millis(10);

/// What every VM's task is given.
#[derive(Debug)]
pub struct Shared {
    /// The state directory.
    pub store: Arc<Store>,
    /// This host's name, which every VM says it is on.
    pub host: String,
    /// The VMM's binary.
    pub vmm: PathBuf,
    /// How long a VMM is waited for.
    pub limits: Limits,
    /// The network a VM's card is on, or why no VM can have a card.
    pub network: Result<Network, String>,
    /// Where each change of a VM's state or status is told, to whoever
    /// follows the events.
    pub events: broadcast::Sender<Vm>,
}

/// The answer to something asked of a VM.
pub type Answer = Result<Vm, ApiError>;

/// One thing asked of a VM, and where the answer goes.
#[derive(Debug)]
pub struct Call {
    /// What is asked.
    pub action: Action,
    /// Where the answer goes. Whoever asked may have gone, which changes
    /// nothing for the VM.
    pub reply: oneshot::Sender<Answer>,
}

/// A VMM that is running, as its task holds it.
#[derive(Debug)]
struct Running {
    process: Process,
    /// `None` when the connection was lost and could not be made again,
    /// or was never had. The process is still waited for.
    watch: Option<Watch>,
    /// The VMM speaks a protocol this manager does not know. It was found
    /// running, and can be stopped and nothing else.
    limited: bool,
}

/// What a VM whose VMM answers with another VM's id is told is wrong.
const NOT_ITS_VMM: &str = "what answers on the VM's socket is not this VM's VMM";

/// What a VMM did without being asked.
enum Event {
    /// Its process ended: how, if the manager started it. Of one that was
    /// found running it is only known that it has gone.
    Ended(Option<String>),
    /// It told of a change.
    Told(Box<Info>),
    /// Its connection closed or failed.
    Lost,
}

/// The task of one VM.
#[derive(Debug)]
pub struct Task {
    record: Record,
    shared: Arc<Shared>,
    published: watch::Sender<Vm>,
    running: Option<Running>,
}

fn failed(message: impl Into<String>) -> ApiError {
    ApiError {
        code: ErrorCode::Failed,
        message: message.into(),
    }
}

impl Task {
    /// A task for the VM of `record`, which publishes to `published`.
    #[must_use]
    pub const fn new(record: Record, shared: Arc<Shared>, published: watch::Sender<Vm>) -> Self {
        Self {
            record,
            shared,
            published,
            running: None,
        }
    }

    /// Make a new VM's directory and its record: `creating`, and then
    /// `created`.
    ///
    /// # Errors
    ///
    /// The directory or the record cannot be written.
    pub async fn create(&mut self) -> Answer {
        let (store, record) = (Arc::clone(&self.shared.store), self.record.clone());
        tokio::task::spawn_blocking(move || store.create(&record))
            .await
            .map_err(|error| failed(error.to_string()))?
            .map_err(|error| failed(format!("{error:#}")))?;
        if let Err(error) = self.set(State::Created, Status::None, "").await {
            // Nothing of a VM that was not made is left: a record that
            // stayed would hold its name, and its address with no VM in
            // the list to say that it is taken.
            let (store, name) = (Arc::clone(&self.shared.store), self.record.name.clone());
            let _ = tokio::task::spawn_blocking(move || store.remove(&name)).await;
            return Err(failed(format!("{error:#}")));
        }
        Ok(self.vm())
    }

    /// Find the VMM of a VM whose record says it had one, which is what a
    /// manager that starts does with each: the last manager ended, and
    /// its VMMs did not.
    ///
    /// One that answers with the VM's id is adopted. One that answers
    /// with another id is left alone. One that is silent and running is
    /// kept to be signalled. One that is gone leaves a stopped VM.
    pub async fn take_up(&mut self) {
        let was = self.record.state;
        if !states::has_process(was) {
            // It has no VMM, and so nothing attached to its tap, if a tap
            // is somehow still there.
            self.note(self.remove_tap().await);
            return;
        }
        let name = self.record.name.clone();
        let paths = self.shared.store.paths();
        let (socket, pid_file) = (paths.vmm_socket(&name), paths.vmm_pid(&name));
        let limit = self.shared.limits.answer;
        let state = |paused: bool| {
            if paused {
                State::Paused
            } else {
                State::Running
            }
        };
        match adopt::find(&socket, &pid_file, &self.record.id, limit).await {
            Found::Adopted {
                process,
                watch,
                info,
            } => {
                let limited = !adopt::speaks_our_protocol(&info);
                self.running = Some(Running {
                    process,
                    watch,
                    limited,
                });
                if info.state == State::Stopped {
                    // The guest halted while no manager was there.
                    self.halted(&info).await;
                } else if limited {
                    let message = format!(
                        "the VMM speaks protocol {}, which this naosd does not: \
                         the VM can be stopped, and nothing else",
                        info.protocol
                    );
                    eprintln!("naosd: {name}: {message}");
                    self.record_noted(state(info.state == State::Paused), Status::Error, &message)
                        .await;
                } else {
                    self.record_noted(state(info.state == State::Paused), Status::None, "")
                        .await;
                }
            }
            Found::Another(id) => {
                let id = id.unwrap_or_else(|| "none".to_owned());
                eprintln!("naosd: {name}: left alone: {NOT_ITS_VMM}: it says the id {id}");
                self.record_noted(State::Stopped, Status::Error, NOT_ITS_VMM)
                    .await;
            }
            Found::Silent(process) => {
                let message = "the VMM is not answering";
                eprintln!(
                    "naosd: {name}: {message}: the process {} is running",
                    process.pid()
                );
                self.running = Some(Running {
                    process,
                    watch: None,
                    limited: false,
                });
                self.record_noted(state(was == State::Paused), Status::Error, message)
                    .await;
            }
            Found::Gone => {
                self.note(self.remove_run().await);
                if was == State::Stopping {
                    // It was being stopped, and is.
                    self.record_noted(State::Stopped, Status::None, "").await;
                } else {
                    let message = "the VMM was gone when naosd started";
                    self.record_noted(State::Stopped, Status::Error, message)
                        .await;
                }
            }
        }
    }

    /// Serve the VM until it is deleted, or until `calls` is closed, which
    /// is the manager ending. Its VMM is left as it is: a VM does not
    /// depend on the manager, and the next one finds it again.
    pub async fn run(mut self, mut calls: mpsc::Receiver<Call>) {
        loop {
            tokio::select! {
                call = calls.recv() => {
                    let Some(Call { action, reply }) = call else {
                        break;
                    };
                    let answer = self.act(action).await;
                    let deleted = self.record.state == State::Deleted;
                    // Whoever asked may have gone.
                    let _ = reply.send(answer);
                    if deleted {
                        return;
                    }
                }
                Some(event) = next_event(self.running.as_mut()) => self.on_event(event).await,
            }
        }
    }

    /// The VM as the API gives it.
    fn vm(&self) -> Vm {
        self.record.vm(&self.shared.host)
    }

    /// Say on the manager's own output that something went wrong which
    /// nobody is waiting to be told.
    fn note(&self, done: Result<()>) {
        if let Err(error) = done {
            eprintln!("naosd: {}: {error:#}", self.record.name);
        }
    }

    /// Record the VM's state and status, and then publish them. In that
    /// order: what is published has been written.
    async fn set(&mut self, state: State, status: Status, message: &str) -> Result<()> {
        if self.record.state != state {
            self.record.state_changed = timestamp(SystemTime::now());
        }
        self.record.state = state;
        self.record.status = status;
        message.clone_into(&mut self.record.status_message);
        let (store, record) = (Arc::clone(&self.shared.store), self.record.clone());
        let written = tokio::task::spawn_blocking(move || store.write_record(&record))
            .await
            .context("The write of a record was cut off")
            .and_then(|written| written);
        self.published.send_replace(self.vm());
        self.tell();
        written
    }

    /// Tell whoever follows the events what the VM now is. That nobody
    /// does is no failure.
    fn tell(&self) {
        let _ = self.shared.events.send(self.vm());
    }

    /// The same, for a change nobody is waiting to be told failed: a
    /// record that could not be written is said on the manager's own
    /// output, and the VM goes on.
    async fn record_noted(&mut self, state: State, status: Status, message: &str) {
        let written = self.set(state, status, message).await;
        self.note(written);
    }

    /// Do one thing that was asked, if the VM's state allows it.
    async fn act(&mut self, action: Action) -> Answer {
        action
            .check(self.record.state)
            .map_err(|message| ApiError {
                code: ErrorCode::WrongState,
                message,
            })?;
        let limited = self.running.as_ref().is_some_and(|running| running.limited);
        if limited && matches!(action, Action::Pause | Action::Resume | Action::Reboot) {
            return Err(ApiError {
                code: ErrorCode::WrongState,
                message: "the VM's VMM speaks a protocol this naosd does not, and can only be \
                          stopped"
                    .to_owned(),
            });
        }
        match action {
            Action::Start => self.start().await,
            Action::Stop => {
                self.stop().await;
                Ok(self.vm())
            }
            Action::Pause => self.pass_on(Request::Pause, State::Paused).await,
            Action::Resume => self.pass_on(Request::Resume, State::Running).await,
            Action::Reboot => self.pass_on(Request::Reboot, State::Running).await,
            Action::Delete => self.delete().await,
        }
    }

    /// Start a VMM for the VM. If that fails nothing of it is left, and
    /// the VM is what it was, with the reason.
    async fn start(&mut self) -> Answer {
        let before = self.record.state;
        // Before the step it names: a manager that dies in the middle
        // leaves a record that says a process may exist.
        self.set(State::Starting, Status::None, "")
            .await
            .map_err(|error| failed(format!("{error:#}")))?;
        match self.launch().await {
            Ok((running, told)) => {
                self.running = Some(running);
                self.record_noted(State::Running, Status::None, "").await;
                // A guest can have halted by the time the VMM is heard
                // from. It was started, and has stopped.
                if told.state == State::Stopped {
                    self.halted(&told).await;
                }
                Ok(self.vm())
            }
            Err(error) => {
                let message = format!("{error:#}");
                self.note(self.remove_run().await);
                self.record_noted(before, Status::Error, &message).await;
                Err(failed(message))
            }
        }
    }

    /// Write the definition, start the process, and wait for it to say
    /// that the guest is running. On an error the process has been ended.
    async fn launch(&self) -> Result<(Running, Info)> {
        let name = &self.record.name;
        let paths = self.shared.store.paths();
        let card = self.make_tap().await?;
        let definition = self.record.spec.definition(paths.console(name), card);
        let store = Arc::clone(&self.shared.store);
        let fresh = name.clone();
        tokio::task::spawn_blocking(move || {
            store.write_definition(&fresh, &definition)?;
            store.fresh_run(&fresh)
        })
        .await
        .context("Getting ready to start was cut off")??;

        let (log, socket) = (paths.vmm_log(name), paths.vmm_socket(name));
        // What the VMM prints from here on is this run's.
        let logged = std::fs::metadata(&log).map_or(0, |log| log.len());
        let mut process = Process::spawn(Launch {
            vmm: &self.shared.vmm,
            id: &self.record.id,
            definition: &paths.definition(name),
            socket: &socket,
            log: &log,
            directory: &paths.vm(name),
        })?;
        // At once, with nothing waited for in between: a manager that is
        // killed from here on leaves a VMM that the next one can find
        // even if it never answers.
        //
        // A VMM that has ended already has no start time to write. That
        // is no failure of this step: it is found below, where what the
        // VMM said as it went is the reason.
        if let Some(named) = PidFile::of(process.pid())
            && let Err(error) = named.write(&paths.vmm_pid(name))
        {
            process.kill().await;
            return Err(error);
        }
        // Only the waiting has a time limit. What follows it, ending a
        // process that did not answer, is always done.
        let heard = tokio::time::timeout(
            self.shared.limits.start,
            hear_running(&mut process, &socket, &self.record.id),
        )
        .await;
        let error = match heard {
            Ok(Ok((watch, told))) => {
                let running = Running {
                    process,
                    watch: Some(watch),
                    limited: false,
                };
                return Ok((running, told));
            }
            Ok(Err(error)) => {
                // A VMM that is failing closes its socket and then says
                // why. It is given a moment to finish saying it.
                let _ = tokio::time::timeout(LAST_WORD, process.wait()).await;
                error
            }
            Err(_) => anyhow::anyhow!(
                "the VMM did not say that the guest was running within {:?}",
                self.shared.limits.start
            ),
        };
        process.kill().await;
        // The VMM's own last word is the reason, when it has one.
        match last_word(&log, logged) {
            Some(said) => Err(error.context(said)),
            None => Err(error),
        }
    }

    /// End the VM's VMM, which was asked for.
    async fn stop(&mut self) {
        self.record_noted(State::Stopping, Status::None, "").await;
        self.end_process().await;
        self.record_noted(State::Stopped, Status::None, "").await;
    }

    /// End the VMM's process and clear what it left.
    ///
    /// It is asked in steps, each with a time limit, and each for the VMM
    /// that did not end at the one before: `shutdown` on its socket, which
    /// a VMM in good order obeys; `SIGTERM`, for one whose socket is
    /// silent; a second `SIGTERM`, which naos-linux takes as "die where
    /// you stand"; and `SIGKILL`, which is not an asking.
    async fn end_process(&mut self) {
        let Some(mut running) = self.running.take() else {
            return;
        };
        let socket = self.shared.store.paths().vmm_socket(&self.record.name);
        let limits = self.shared.limits;
        let asked = vmm::ask(&socket, Request::Shutdown, limits.answer).await;
        // A VMM that did not take the request is not waited for to obey
        // it. One that is already ending is not harmed by being told again.
        let mut ended = asked.is_ok()
            && tokio::time::timeout(limits.stop, running.process.wait())
                .await
                .is_ok();
        for signal in [libc::SIGTERM, libc::SIGTERM, libc::SIGKILL] {
            if ended {
                break;
            }
            running.process.signal(signal);
            ended = tokio::time::timeout(limits.stop, running.process.wait())
                .await
                .is_ok();
        }
        if !ended {
            eprintln!(
                "naosd: {}: the process {} did not end when it was killed",
                self.record.name,
                running.process.pid()
            );
        }
        self.note(self.remove_run().await);
    }

    /// Clear what a VMM that has ended left: its runtime directory, and
    /// the tap its card was on.
    async fn remove_run(&self) -> Result<()> {
        let (store, name) = (Arc::clone(&self.shared.store), self.record.name.clone());
        let removed = tokio::task::spawn_blocking(move || store.remove_run(&name))
            .await
            .context("Clearing up after a VMM was cut off")
            .and_then(|removed| removed);
        // Both, whatever became of the first.
        self.remove_tap().await.and(removed)
    }

    /// Make the tap of a VM that has a card, and give the card as the
    /// VMM is told of it. A tap of the name that was left is removed
    /// first: no VMM of this VM is running, so it is nobody's.
    async fn make_tap(&self) -> Result<Option<NetConfig>> {
        let Some(assigned) = &self.record.network else {
            return Ok(None);
        };
        let network = self
            .shared
            .network
            .as_ref()
            .map_err(|why| anyhow::anyhow!("the VM has a network card, and {why}"))?;
        let card = network.card(assigned)?;
        let (tap, bridge) = (card.tap.clone(), network.bridge().to_owned());
        tokio::task::spawn_blocking(move || {
            net::remove_tap(&tap)?;
            net::make_tap(&tap, &bridge)
        })
        .await
        .context("Making a tap was cut off")??;
        Ok(Some(card))
    }

    /// Remove the tap of a VM that has a card, if the tap is there.
    ///
    /// Not if the VM's address is no longer one of the network's: the
    /// network was changed, the VM cannot be started on it, and a tap of
    /// that name is by now another VM's.
    async fn remove_tap(&self) -> Result<()> {
        let Some(assigned) = &self.record.network else {
            return Ok(());
        };
        if let Ok(network) = &self.shared.network
            && network.card(assigned).is_err()
        {
            return Ok(());
        }
        let tap = assigned.tap.clone();
        tokio::task::spawn_blocking(move || net::remove_tap(&tap))
            .await
            .context("Removing a tap was cut off")?
    }

    /// Pass a request on to the VMM, and follow what it tells until it
    /// says the VM is in the state the request leads to.
    async fn pass_on(&mut self, request: Request, leads_to: State) -> Answer {
        let socket = self.shared.store.paths().vmm_socket(&self.record.name);
        let limit = self.shared.limits.answer;
        let asked = vmm::ask(&socket, request, limit).await;
        // Whatever the answer, the VMM has told of what it did, and that
        // is read before anything else it tells: the lines of a pause are
        // not left to be taken for news after a resume.
        let told = tokio::time::timeout(limit, self.follow(leads_to)).await;
        match (asked, told) {
            (Err(error), _) => Err(failed(format!("{error:#}"))),
            (Ok(_), Ok(true)) => Ok(self.vm()),
            (Ok(_), _) if self.record.state == State::Stopped => Err(failed(format!(
                "the VM stopped: {}",
                self.record.status_message
            ))),
            // The VMM did it and has not been heard to say so.
            (Ok(_), _) => {
                self.record_noted(leads_to, Status::None, "").await;
                Ok(self.vm())
            }
        }
    }

    /// Take what the VMM tells until it says the VM is in `state`. Whether
    /// it did: not if the VM stopped, or the VMM went away, first.
    async fn follow(&mut self, state: State) -> bool {
        loop {
            match next_event(self.running.as_mut()).await {
                Some(Event::Told(info)) => {
                    let told = info.state;
                    self.on_event(Event::Told(info)).await;
                    if told == state {
                        return true;
                    }
                    if self.running.is_none() {
                        return false;
                    }
                }
                Some(event) => {
                    self.on_event(event).await;
                    if self
                        .running
                        .as_ref()
                        .is_none_or(|running| running.watch.is_none())
                    {
                        return false;
                    }
                }
                None => return false,
            }
        }
    }

    /// Forget the VM: its directories are removed, and the task ends.
    async fn delete(&mut self) -> Answer {
        let before = (self.record.state, self.record.status);
        let message = self.record.status_message.clone();
        self.set(State::Deleting, before.1, &message)
            .await
            .map_err(|error| failed(format!("{error:#}")))?;
        // A tap whose removal failed when the VM stopped, or that was
        // left when something else answered on the VM's socket. After
        // this nothing would know that it was the VM's.
        self.note(self.remove_tap().await);
        let (store, name) = (Arc::clone(&self.shared.store), self.record.name.clone());
        let removed = tokio::task::spawn_blocking(move || store.remove(&name))
            .await
            .context("Removing the VM's directory was cut off")
            .and_then(|removed| removed);
        if let Err(error) = removed {
            let why = format!("{error:#}");
            self.record_noted(before.0, Status::Error, &why).await;
            return Err(failed(why));
        }
        // Not written: there is nowhere to write it.
        self.record.state = State::Deleted;
        self.record.status = Status::None;
        self.record.status_message.clear();
        self.published.send_replace(self.vm());
        self.tell();
        Ok(self.vm())
    }

    /// Take in something the VMM did by itself.
    async fn on_event(&mut self, event: Event) {
        match event {
            Event::Told(info) => match info.state {
                State::Running | State::Paused if self.record.state != info.state => {
                    self.record_noted(info.state, Status::None, "").await;
                }
                State::Stopped => self.halted(&info).await,
                // A guest that resets goes round `stopping` and `starting`
                // inside its VMM. To the manager it is running throughout.
                _ => {}
            },
            Event::Ended(how) => {
                self.running = None;
                self.note(self.remove_run().await);
                let message = how.map_or_else(
                    || "the VMM is gone".to_owned(),
                    |how| format!("the VMM ended by itself: {how}"),
                );
                self.record_noted(State::Stopped, Status::Error, &message)
                    .await;
            }
            Event::Lost => self.watch_again().await,
        }
    }

    /// The guest halted, or the VM failed: the VMM holds a stopped VM. Its
    /// status and reason are kept, and its process is ended.
    async fn halted(&mut self, told: &Info) {
        let message = told.error.clone().unwrap_or_default();
        self.record_noted(State::Stopping, told.status, &message)
            .await;
        self.end_process().await;
        self.record_noted(State::Stopped, told.status, &message)
            .await;
    }

    /// The connection on which the VMM tells was lost while its process
    /// lives. Connect again: the first line is the state as it now is, so
    /// nothing that happened in between is needed.
    async fn watch_again(&mut self) {
        let socket = self.shared.store.paths().vmm_socket(&self.record.name);
        let Some(running) = self.running.as_mut() else {
            return;
        };
        running.watch = None;
        for _ in 0..10 {
            if let Ok(watch) = Watch::open(&socket).await {
                running.watch = Some(watch);
                return;
            }
            tokio::time::sleep(CONNECT_RETRY).await;
        }
        eprintln!(
            "naosd: {}: the VMM no longer tells of its changes, and is still running",
            self.record.name
        );
    }
}

/// The next thing a running VMM does by itself. Never, if there is none.
async fn next_event(running: Option<&mut Running>) -> Option<Event> {
    let running = running?;
    let Some(watch) = running.watch.as_mut() else {
        return Some(Event::Ended(how_ended(running.process.wait().await)));
    };
    Some(tokio::select! {
        status = running.process.wait() => Event::Ended(how_ended(status)),
        told = watch.next() => match told {
            Ok(Some(info)) => Event::Told(Box::new(info)),
            Ok(None) | Err(_) => Event::Lost,
        },
    })
}

/// How a process ended, in words, if that is known: it is not for one
/// that this manager did not start.
fn how_ended(status: Result<Option<std::process::ExitStatus>>) -> Option<String> {
    match status {
        Ok(status) => status.map(|status| status.to_string()),
        Err(error) => Some(format!("{error:#}")),
    }
}

/// How a process that this manager started ended, in words.
fn ended(status: Result<Option<std::process::ExitStatus>>) -> String {
    how_ended(status).unwrap_or_else(|| "gone".to_owned())
}

/// Wait for the VMM that was just started to make its socket and say that
/// the guest is running, or has already stopped.
///
/// What answers must be this VM's VMM: it says the VM's id.
async fn hear_running(
    process: &mut Process,
    socket: &std::path::Path,
    id: &str,
) -> Result<(Watch, Info)> {
    let mut watch = loop {
        tokio::select! {
            status = process.wait() => bail!("the VMM ended before it answered: {}", ended(status)),
            opened = Watch::open(socket) => match opened {
                Ok(watch) => break watch,
                // Not there yet.
                Err(_) => tokio::time::sleep(CONNECT_RETRY).await,
            },
        }
    };
    loop {
        let told = tokio::select! {
            status = process.wait() => bail!("the VMM ended before the guest ran: {}", ended(status)),
            told = watch.next() => told?,
        };
        let Some(info) = told else {
            bail!("the VMM closed its socket before the guest ran");
        };
        if info.id.as_deref() != Some(id) {
            bail!(NOT_ITS_VMM);
        }
        match info.state {
            State::Stopped if info.status == Status::Error => {
                bail!("{}", info.error.unwrap_or_default());
            }
            // A guest can have halted by now, with nothing wrong.
            State::Running | State::Paused | State::Stopped => return Ok((watch, info)),
            _ => {}
        }
    }
}

/// The error a VMM ended with, if it printed one to `log` after the first
/// `from` bytes: its last `Error:`, with what caused it, on one line.
fn last_word(log: &std::path::Path, from: u64) -> Option<String> {
    let bytes = std::fs::read(log).ok()?;
    let from = usize::try_from(from).ok()?;
    let text = String::from_utf8_lossy(bytes.get(from..)?).into_owned();
    let lines: Vec<&str> = text.lines().collect();
    let at = lines.iter().rposition(|line| line.starts_with("Error: "))?;
    let mut said = vec![lines[at].strip_prefix("Error: ")?.trim()];
    // Below it, each cause on a line of its own, indented, and numbered
    // when there are several.
    for cause in lines[at + 1..].iter().filter(|line| line.starts_with(' ')) {
        let cause = cause.trim();
        let numbered = cause
            .split_once(": ")
            .filter(|(number, _)| number.parse::<u32>().is_ok());
        said.push(numbered.map_or(cause, |(_, cause)| cause));
    }
    said.retain(|part| !part.is_empty());
    (!said.is_empty()).then(|| said.join(": "))
}

#[cfg(test)]
mod tests {
    use super::last_word;

    #[test]
    fn the_reason_is_the_error_this_run_ended_with() {
        let log = std::env::temp_dir().join(format!("naos-vm-log-{}", std::process::id()));
        std::fs::write(&log, "Error: an older run's\n").unwrap();
        let from = std::fs::metadata(&log).unwrap().len();
        assert_eq!(last_word(&log, from), None);
        assert_eq!(last_word(&log, 0).as_deref(), Some("an older run's"));

        let append = |more: &str| {
            let mut text = std::fs::read_to_string(&log).unwrap();
            text.push_str(more);
            std::fs::write(&log, text).unwrap();
        };
        // An error with what caused it, as the VMM prints one.
        append(
            "naos: something\nError: Failed to open kernel file /k\n\nCaused by:\n    \
             No such file or directory (os error 2)\n",
        );
        assert_eq!(
            last_word(&log, from).as_deref(),
            Some("Failed to open kernel file /k: No such file or directory (os error 2)")
        );
        // The last error is the one, and several causes are numbered.
        append("Error: the VM failed\n\nCaused by:\n    0: first\n    1: second: detail\n");
        assert_eq!(
            last_word(&log, from).as_deref(),
            Some("the VM failed: first: second: detail")
        );
        // What is not an error is not a reason, and neither is one that
        // was cut off before it said anything.
        std::fs::write(&log, "naos: the guest halted\nError: ").unwrap();
        assert_eq!(last_word(&log, 0), None);
        // A log that got shorter, or is gone, has nothing to say.
        assert_eq!(last_word(&log, 10_000), None);
        std::fs::remove_file(&log).unwrap();
        assert_eq!(last_word(&log, 0), None);
    }
}
