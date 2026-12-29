//! The API thread: the control socket and the clients connected to it.
//!
//! The thread owns the listening socket and every connection. It reads
//! what clients send, cuts it into lines, and hands each request to the
//! control thread: down a channel, together with where the answer goes
//! ([`Reply`]), and then a write to an eventfd that the control loop waits
//! on. When the answer comes back it writes it to the client that asked.
//!
//! So the control thread never touches a socket, and a client that is slow,
//! silent or gone cannot hold it up. The control thread handles one request
//! at a time, in the order they arrive.
//!
//! This thread does not wait for the control thread either. A client whose
//! request is with the control thread is left alone until the answer
//! comes, so that one client's requests are answered in the order it made
//! them, and the others are served meanwhile.
//!
//! One request does not go to the control thread: `info`. The thread
//! answers it from what the control thread last reported ([`Report`]), so
//! that a client can ask what a VM is doing while the control thread is
//! busy doing it: starting it, say.
//!
//! `watch` is the thread's own too. A connection that sends it is told
//! what `info` says, and from then on it is a watcher: every change the
//! control thread reports is written to it as one more line. The control
//! thread leaves its changes in the report, in order, and wakes this
//! thread, so that a watcher sees each of them and not only the last. A
//! watcher that does not read is dropped when its socket's buffer is full.
//! Nothing waits for it: not the VM, and not another watcher.
//!
//! Who may connect is who may open the socket's file, which is made with
//! mode `0600`.

use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;

use crate::protocol::{self, Info, Lines, Request, RequestLine, Response};

/// What the control thread last said about its VM. The control thread
/// writes it at every change, and the API thread reads it to answer `info`
/// and to tell the watchers.
#[derive(Debug, Clone)]
pub struct Report(Arc<Mutex<Reported>>);

#[derive(Debug)]
struct Reported {
    info: Info,
    /// How many times `info` has changed.
    changes: u64,
    /// The changes the API thread has not taken yet, each with its number.
    /// Kept only while there is an API thread to take them.
    untold: Vec<(u64, Info)>,
    /// Wakes the API thread, once there is one.
    changed: Option<EventFd>,
}

impl Report {
    /// A report that starts as `info`.
    pub fn new(info: Info) -> Self {
        Self(Arc::new(Mutex::new(Reported {
            info,
            changes: 0,
            untold: Vec::new(),
            changed: None,
        })))
    }

    // Nothing panics with the lock held, and what is in it is whole
    // either way.
    fn reported(&self) -> MutexGuard<'_, Reported> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replace what is reported. Reporting the same thing again is not a
    /// change.
    pub fn set(&self, info: Info) {
        let mut reported = self.reported();
        let reported = &mut *reported;
        if reported.info == info {
            return;
        }
        reported.changes += 1;
        if let Some(changed) = &reported.changed {
            // The write fails only when the counter is at its maximum,
            // and then the thread is being woken anyway.
            let _ = changed.write(1);
            let change = (reported.changes, info.clone());
            reported.untold.push(change);
        }
        reported.info = info;
    }

    /// What was last reported.
    pub fn get(&self) -> Info {
        self.reported().info.clone()
    }

    /// From now on keep every change for [`Report::take_changes`], and
    /// write to `changed` at each.
    fn tell(&self, changed: EventFd) {
        self.reported().changed = Some(changed);
    }

    /// What was last reported, and the number of the change that made it
    /// so: every change with a higher number comes after it.
    fn current(&self) -> (u64, Info) {
        let reported = self.reported();
        (reported.changes, reported.info.clone())
    }

    /// The changes since this was last called, in order.
    fn take_changes(&self) -> Vec<(u64, Info)> {
        std::mem::take(&mut self.reported().untold)
    }
}

/// The most clients served at once. One more is turned away.
const MAX_CLIENTS: usize = 32;

/// The longest path a Unix socket can have: `sun_path` holds 108 bytes, the
/// last of which ends the string.
const SOCKET_PATH_MAX: usize = 107;

/// How long to leave a connection that could not be accepted.
const ACCEPT_RETRY: Duration = Duration::from_millis(10);

/// What the thread's epoll set says woke it.
const LISTENER: u64 = 0;
const STOP: u64 = 1;
const ANSWER: u64 = 2;
const CHANGED: u64 = 3;
/// A connection's number is this or more.
const FIRST_CLIENT: u64 = 4;

/// A request on its way to the control thread, with where to send the
/// answer.
pub struct Call {
    /// What a client asked for.
    pub request: RequestLine,
    /// Where the answer goes.
    pub reply: Reply,
}

/// Where the answer to one request goes: back to the API thread, for the
/// client that asked.
pub struct Reply {
    client: u64,
    answers: Sender<(u64, Response)>,
    /// Wakes the API thread.
    answered: EventFd,
}

impl Reply {
    /// Give the answer. If the API thread has gone there is nobody to
    /// give it to, which changes nothing for whoever answers.
    pub fn send(self, response: Response) {
        if self.answers.send((self.client, response)).is_ok() {
            // The write fails only when the counter is at its maximum,
            // and then the thread is being woken anyway.
            let _ = self.answered.write(1);
        }
    }
}

/// The control socket, and the thread that serves it.
///
/// Dropping it stops the thread and removes the socket's file.
pub struct Api {
    thread: Option<JoinHandle<()>>,
    /// Ends the thread.
    stop: EventFd,
    /// Requests from the thread. `None` once this is being dropped.
    calls: Option<Receiver<Call>>,
    /// Written by the thread after each request it sends.
    pending: EventFd,
    /// Dropped last, so that the file is there for as long as anything
    /// listens.
    _file: SocketFile,
}

impl Api {
    /// Make the socket at `path` and start serving it. `info` is answered
    /// from `report`.
    pub fn start(path: &Path, report: Report) -> Result<Self> {
        let (listener, file) = bind(path)?;
        listener
            .set_nonblocking(true)
            .context("Failed to make the control socket nonblocking")?;
        let eventfd = || EventFd::new(libc::EFD_NONBLOCK).context("Failed to create an eventfd");
        let (stop, pending) = (eventfd()?, eventfd()?);
        let (sender, calls) = mpsc::channel();

        let server = Server::new(
            listener,
            stop.try_clone().context("Failed to clone an eventfd")?,
            sender,
            pending.try_clone().context("Failed to clone an eventfd")?,
            report,
        )?;
        let thread = thread::Builder::new()
            .name("api".to_owned())
            .spawn(move || server.run())
            .context("Failed to spawn the API thread")?;
        Ok(Self {
            thread: Some(thread),
            stop,
            calls: Some(calls),
            pending,
            _file: file,
        })
    }

    /// Becomes readable when a request is waiting.
    pub fn event(&self) -> &EventFd {
        &self.pending
    }

    /// The next request that is waiting, if there is one.
    pub fn next_call(&self) -> Option<Call> {
        self.calls.as_ref()?.try_recv().ok()
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        // The thread is waiting in epoll, which the eventfd ends, or for an
        // answer, which dropping the requests not yet answered ends.
        let _ = self.stop.write(1);
        self.calls = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The socket's file, removed when this is dropped.
struct SocketFile {
    path: PathBuf,
    /// Which file it is, so that a file somebody else has since put at the
    /// same path is left alone.
    device: u64,
    inode: u64,
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        let ours = fs::symlink_metadata(&self.path)
            .is_ok_and(|now| now.dev() == self.device && now.ino() == self.inode);
        if ours {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Make a listening socket at `path`.
///
/// Refuses if something is listening there already, and replaces a socket
/// that nothing is listening on, which a naos that was killed leaves
/// behind. Anything else at the path is left alone.
///
/// The socket is made in a directory of its own that nobody else can
/// enter, given its mode there, and then renamed to `path`, so that at no
/// moment can anyone but its owner connect to it.
fn bind(path: &Path) -> Result<(UnixListener, SocketFile)> {
    let shown = path.display();
    match fs::symlink_metadata(path) {
        Ok(found) if !found.file_type().is_socket() => {
            bail!("{shown} exists and is not a socket");
        }
        Ok(_) => match UnixStream::connect(path) {
            Ok(_) => bail!("Something is already listening on {shown}"),
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => {}
            Err(error) => {
                return Err(error).with_context(|| format!("{shown} exists and is not ours"));
            }
        },
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("Failed to look at {shown}")),
    }

    let mut name = path
        .file_name()
        .with_context(|| format!("{shown} is not the name of a file"))?
        .to_owned();
    name.push(format!(".{}", std::process::id()));
    let directory = path.with_file_name(name);
    let temporary = directory.join("s");
    // The kernel's limit, which the longer of the two names has to meet.
    // Said here because the error for it names neither the path nor the
    // limit.
    let spare =
        SOCKET_PATH_MAX.saturating_sub(temporary.as_os_str().len() - path.as_os_str().len());
    if path.as_os_str().len() > spare {
        bail!("{shown} is too long for a socket: its path can have {spare} bytes at most");
    }

    let failed = || format!("Failed to make the control socket {shown}");
    // A directory is made with its mode, where a socket is made with
    // whatever the umask leaves and is listening from that moment. Inside
    // this one nobody else can reach it.
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .with_context(failed)?;
    let placed = UnixListener::bind(&temporary).and_then(|listener| {
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        // Which file it is, asked before it has the name that somebody
        // else's socket may take a moment later.
        let made = fs::symlink_metadata(&temporary)?;
        fs::rename(&temporary, path)?;
        Ok((listener, made))
    });
    if placed.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    let _ = fs::remove_dir(&directory);
    let (listener, made) = placed.with_context(failed)?;
    Ok((
        listener,
        SocketFile {
            path: path.to_owned(),
            device: made.dev(),
            inode: made.ino(),
        },
    ))
}

/// One client.
struct Client {
    stream: UnixStream,
    lines: Lines,
    /// One of its requests is with the control thread. Nothing more is
    /// read from it until the answer comes.
    waiting: bool,
    /// It sent `watch`, and has been told of every change up to the one
    /// with this number. It is told of each later one, and may send
    /// nothing more.
    watching: Option<u64>,
}

/// Whether to go on serving a client, or the whole socket.
#[derive(PartialEq, Eq)]
enum Next {
    Continue,
    /// This client is done with.
    Close,
    /// The process is ending.
    Stop,
}

/// What the API thread runs.
struct Server {
    epoll: Epoll,
    listener: UnixListener,
    stop: EventFd,
    calls: Sender<Call>,
    pending: EventFd,
    /// Answers from the control thread, and what it writes after each.
    answers: Receiver<(u64, Response)>,
    answer_sender: Sender<(u64, Response)>,
    answered: EventFd,
    report: Report,
    /// Written by the control thread at each change it reports.
    changed: EventFd,
    clients: HashMap<u64, Client>,
    next_client: u64,
}

impl Server {
    fn new(
        listener: UnixListener,
        stop: EventFd,
        calls: Sender<Call>,
        pending: EventFd,
        report: Report,
    ) -> Result<Self> {
        let epoll = Epoll::new().context("Failed to create the API thread's epoll")?;
        let answered = EventFd::new(libc::EFD_NONBLOCK).context("Failed to create an eventfd")?;
        let changed = EventFd::new(libc::EFD_NONBLOCK).context("Failed to create an eventfd")?;
        report.tell(changed.try_clone().context("Failed to clone an eventfd")?);
        let (answer_sender, answers) = mpsc::channel();
        for (fd, token) in [
            (listener.as_raw_fd(), LISTENER),
            (stop.as_raw_fd(), STOP),
            (answered.as_raw_fd(), ANSWER),
            (changed.as_raw_fd(), CHANGED),
        ] {
            epoll
                .ctl(
                    ControlOperation::Add,
                    fd,
                    EpollEvent::new(EventSet::IN, token),
                )
                .context("Failed to watch the control socket")?;
        }
        Ok(Self {
            epoll,
            listener,
            stop,
            calls,
            pending,
            answers,
            answer_sender,
            answered,
            report,
            changed,
            clients: HashMap::new(),
            next_client: FIRST_CLIENT,
        })
    }

    /// Serve until told to stop, or until the control thread is gone.
    fn run(mut self) {
        let mut events = [EpollEvent::default(); 16];
        loop {
            let count = match self.epoll.wait(-1, &mut events) {
                Ok(count) => count,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                // Nothing can be served without it.
                Err(_) => return,
            };
            for event in &events[..count] {
                match event.data() {
                    STOP => {
                        let _ = self.stop.read();
                        // What the control thread reported last, before
                        // it ended this thread, is the end of the story a
                        // watcher is being told.
                        self.tell_watchers();
                        return;
                    }
                    LISTENER => self.accept(),
                    ANSWER => {
                        if self.deliver() == Next::Stop {
                            return;
                        }
                    }
                    CHANGED => self.tell_watchers(),
                    client => {
                        if self.serve(client) == Next::Stop {
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Take every connection that is waiting.
    fn accept(&mut self) {
        loop {
            let stream = match self.listener.accept() {
                Ok((stream, _)) => stream,
                // There are no more.
                Err(error) if error.kind() == ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                // Out of file descriptors, most likely. The connection is
                // still waiting and would wake this thread again at once,
                // so give whatever is short a moment to come back.
                Err(_) => {
                    thread::sleep(ACCEPT_RETRY);
                    return;
                }
            };
            if self.clients.len() >= MAX_CLIENTS || stream.set_nonblocking(true).is_err() {
                // Dropped, which closes it.
                continue;
            }
            let token = self.next_client;
            self.next_client += 1;
            let watch = EpollEvent::new(EventSet::IN, token);
            if self
                .epoll
                .ctl(ControlOperation::Add, stream.as_raw_fd(), watch)
                .is_ok()
            {
                let client = Client {
                    stream,
                    lines: Lines::default(),
                    waiting: false,
                    watching: None,
                };
                self.clients.insert(token, client);
            }
        }
    }

    /// Read what a client has sent and answer what can be answered.
    fn serve(&mut self, token: u64) -> Next {
        match self.clients.get(&token) {
            // Closed earlier in this batch of events.
            None => return Next::Continue,
            // Nothing is read from a client that is waiting, so this is
            // its connection ending. Its answer, when it comes, is dropped.
            Some(client) if client.waiting => {
                self.clients.remove(&token);
                return Next::Continue;
            }
            Some(_) => {}
        }
        let mut next = Next::Continue;
        let mut buffer = [0_u8; 4096];
        while next == Next::Continue {
            let Some(client) = self.clients.get_mut(&token) else {
                break;
            };
            if client.waiting {
                break;
            }
            match client.stream.read(&mut buffer) {
                // The client has gone. Half a line, if it left one, goes
                // with it.
                Ok(0) => next = Next::Close,
                Ok(read) => {
                    client.lines.push(&buffer[..read]);
                    next = self.answer_lines(token);
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => next = Next::Close,
            }
        }
        self.settle(token, next)
    }

    /// Write the control thread's answers to the clients that asked, and
    /// go on with what each of them sent after.
    fn deliver(&mut self) -> Next {
        let _ = self.answered.read();
        while let Ok((token, response)) = self.answers.try_recv() {
            let Some(client) = self.clients.get_mut(&token) else {
                // It left before its answer came.
                continue;
            };
            client.waiting = false;
            let next = if send(&mut client.stream, &response).is_err() {
                Next::Close
            } else {
                self.answer_lines(token)
            };
            if self.settle(token, next) == Next::Stop {
                return Next::Stop;
            }
        }
        Next::Continue
    }

    /// Write each change the control thread has reported to every watcher
    /// that has not been told of it. One that cannot be written to, which
    /// is one that has gone or is not reading, is dropped.
    fn tell_watchers(&mut self) {
        let _ = self.changed.read();
        for (number, info) in self.report.take_changes() {
            let line = protocol::line(&Response::Ok(Some(info)));
            self.clients.retain(|_, client| match client.watching {
                // Closing the stream takes it out of the epoll set.
                Some(told) if told < number => {
                    client.watching = Some(number);
                    client.stream.write_all(&line).is_ok()
                }
                _ => true,
            });
        }
    }

    /// After a client has been served: forget it if it is to be closed,
    /// and otherwise listen to it only if it is not waiting for an answer.
    fn settle(&mut self, token: u64, next: Next) -> Next {
        if next == Next::Close {
            // Closing the stream takes it out of the epoll set.
            self.clients.remove(&token);
            return Next::Continue;
        }
        if let Some(client) = self.clients.get(&token) {
            let listen = if client.waiting {
                EventSet::empty()
            } else {
                EventSet::IN
            };
            let watch = EpollEvent::new(listen, token);
            if self
                .epoll
                .ctl(ControlOperation::Modify, client.stream.as_raw_fd(), watch)
                .is_err()
            {
                self.clients.remove(&token);
            }
        }
        next
    }

    /// Answer every whole line a client has sent so far, up to the first
    /// that has to go to the control thread.
    fn answer_lines(&mut self, token: u64) -> Next {
        let Some(client) = self.clients.get_mut(&token) else {
            return Next::Continue;
        };
        loop {
            let response = match client.lines.next_line() {
                Ok(None) => return Next::Continue,
                Ok(Some(_)) if client.watching.is_some() => {
                    let why = "a connection that is watching takes no more requests";
                    let _ = send(&mut client.stream, &Response::Error(why.to_owned()));
                    return Next::Close;
                }
                Ok(Some(line)) => match protocol::parse(&line) {
                    // Answered here too, and the first of this
                    // connection's answers: the changes that follow the
                    // one it is told of now come as they are reported.
                    Ok(RequestLine {
                        request: Request::Watch,
                        ..
                    }) => {
                        let (told, info) = self.report.current();
                        client.watching = Some(told);
                        Response::Ok(Some(info))
                    }
                    // Answered here. The control thread has reported every
                    // change it made before it answered the request that
                    // asked for it, so this is never behind an answer
                    // already given.
                    Ok(RequestLine {
                        request: Request::Info,
                        ..
                    }) => Response::Ok(Some(self.report.get())),
                    Ok(request) => {
                        let Ok(answered) = self.answered.try_clone() else {
                            return Next::Close;
                        };
                        let reply = Reply {
                            client: token,
                            answers: self.answer_sender.clone(),
                            answered,
                        };
                        // The control thread has gone only when the
                        // process is ending.
                        if self.calls.send(Call { request, reply }).is_err() {
                            return Next::Stop;
                        }
                        // The write fails only when the counter is at its
                        // maximum, and then the control loop is being
                        // woken anyway.
                        let _ = self.pending.write(1);
                        client.waiting = true;
                        return Next::Continue;
                    }
                    Err(why) => Response::Error(why),
                },
                Err(protocol::TooLong) => {
                    let why = format!("a line is longer than {} bytes", protocol::MAX_LINE);
                    let _ = send(&mut client.stream, &Response::Error(why));
                    return Next::Close;
                }
            };
            if send(&mut client.stream, &response).is_err() {
                return Next::Close;
            }
        }
    }
}

/// Write one response. A client that is not reading its answers, so that
/// the socket's buffer is full, gets an error and is dropped: the thread
/// waits for nobody.
fn send(stream: &mut UnixStream, response: &Response) -> io::Result<()> {
    stream.write_all(&protocol::line(response))
}

#[cfg(test)]
mod tests {
    use super::{Info, Report};
    use crate::protocol::{Rule, State, Status};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{Api, MAX_CLIENTS, bind};
    use crate::protocol::{MAX_LINE, Request, Response};

    /// A path for a test's socket, with nothing at it.
    fn socket_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("naos-api-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    /// Stands in for the control thread: owns the socket, answers each
    /// request with an error that names it, and counts them.
    struct Answering {
        answered: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        /// Hands the socket back when told to stop.
        thread: thread::JoinHandle<Api>,
    }

    impl Answering {
        fn start(path: &std::path::Path) -> Self {
            let api = Api::start(path, report()).unwrap();
            let answered = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let thread = {
                let (answered, stop) = (Arc::clone(&answered), Arc::clone(&stop));
                thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        let _ = api.event().read();
                        while let Some(call) = api.next_call() {
                            answered.fetch_add(1, Ordering::SeqCst);
                            let answer = Response::Error(format!("{:?}", call.request.request));
                            call.reply.send(answer);
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                    api
                })
            };
            Self {
                answered,
                stop,
                thread,
            }
        }

        fn answered(&self) -> usize {
            self.answered.load(Ordering::SeqCst)
        }

        /// Stop answering and drop the socket, which must not take long.
        fn finish(self) {
            self.stop.store(true, Ordering::SeqCst);
            let api = self.thread.join().unwrap();
            let before = Instant::now();
            drop(api);
            assert!(before.elapsed() < Duration::from_secs(2), "the drop waited");
        }
    }

    /// A connected client that reads answers a line at a time.
    struct Client {
        stream: UnixStream,
        answers: BufReader<UnixStream>,
    }

    impl Client {
        fn connect(path: &std::path::Path) -> Self {
            let stream = UnixStream::connect(path).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let answers = BufReader::new(stream.try_clone().unwrap());
            Self { stream, answers }
        }

        fn send(&mut self, bytes: &[u8]) {
            self.stream.write_all(bytes).unwrap();
        }

        /// The next answer, or `None` if the connection was closed.
        fn answer(&mut self) -> Option<Response> {
            let mut line = String::new();
            let read = self.answers.read_line(&mut line).unwrap();
            (read > 0).then(|| serde_json::from_str(&line).unwrap())
        }

        fn ask(&mut self, request: &str) -> Response {
            self.send(format!("{{\"request\": \"{request}\"}}\n").as_bytes());
            self.answer().expect("the connection was closed")
        }
    }

    /// A report of no VM.
    fn report() -> Report {
        Report::new(Info {
            state: State::Empty,
            status: Status::None,
            error: None,
            rule: Rule::Reusable,
            config: None,
            id: None,
            pid: std::process::id(),
            protocol: 1,
        })
    }

    // `info` is the API thread's own to answer: it is answered while the
    // control thread is doing something else, here by a control thread
    // that never takes a request, and it says what was last reported.
    #[test]
    fn info_is_answered_without_the_control_thread() {
        let path = socket_path("info");
        let report = report();
        let api = Api::start(&path, report.clone()).unwrap();
        let mut client = Client::connect(&path);
        let Response::Ok(Some(info)) = client.ask("info") else {
            panic!("no info");
        };
        assert_eq!(info, report.get());
        assert_eq!(info.state, State::Empty);

        // A request that does go to the control thread, and that the
        // control thread is in the middle of: it has taken it and has not
        // answered. The same client asks for `info` after it.
        let mut busy = Client::connect(&path);
        busy.send(b"{\"request\": \"start\"}\n{\"request\": \"info\"}\n");
        let end = Instant::now() + Duration::from_secs(10);
        let call = loop {
            if let Some(call) = api.next_call() {
                break call;
            }
            assert!(Instant::now() < end, "the request never came");
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(call.request.request, Request::Start);
        report.set(Info {
            state: State::Starting,
            ..report.get()
        });

        // Another client is told what is going on, as often as it asks,
        // and a third that connects meanwhile is too.
        for _ in 0..3 {
            let Response::Ok(Some(info)) = client.ask("info") else {
                panic!("no info");
            };
            assert_eq!(info.state, State::Starting);
        }
        let Response::Ok(Some(info)) = Client::connect(&path).ask("info") else {
            panic!("no info");
        };
        assert_eq!(info.state, State::Starting);

        // The client whose request is under way gets its answers in the
        // order it asked: the `info` it sent second waits for the first,
        // and says what was so after it.
        report.set(Info {
            state: State::Running,
            ..report.get()
        });
        call.reply.send(Response::Ok(None));
        assert_eq!(busy.answer(), Some(Response::Ok(None)));
        let Some(Response::Ok(Some(info))) = busy.answer() else {
            panic!("no info");
        };
        assert_eq!(info.state, State::Running);

        // That was the only request the control thread was sent.
        assert!(api.next_call().is_none());
        drop(api);
        assert!(!path.exists());
    }

    // A client with a request under way that sends more, and then leaves,
    // costs nothing: what it sent is not read until its answer comes, and
    // its answer is dropped.
    #[test]
    fn a_client_waiting_for_an_answer_is_not_read_and_may_leave() {
        let path = socket_path("waiting");
        let api = Api::start(&path, report()).unwrap();
        let mut busy = Client::connect(&path);
        busy.send(b"{\"request\": \"pause\"}\n");
        let end = Instant::now() + Duration::from_secs(10);
        let call = loop {
            if let Some(call) = api.next_call() {
                break call;
            }
            assert!(Instant::now() < end, "the request never came");
            thread::sleep(Duration::from_millis(1));
        };
        // Three more while it waits: none reaches the control thread yet.
        busy.send(b"{\"request\": \"resume\"}\n{\"request\": \"stop\"}\n");
        thread::sleep(Duration::from_millis(50));
        assert!(api.next_call().is_none());

        // The first is answered, and the next goes on.
        call.reply.send(error("first"));
        assert_eq!(busy.answer(), Some(error("first")));
        let end = Instant::now() + Duration::from_secs(10);
        let call = loop {
            if let Some(call) = api.next_call() {
                break call;
            }
            assert!(Instant::now() < end, "the second request never came");
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(call.request.request, Request::Resume);

        // It leaves with that one unanswered. The answer goes nowhere, the
        // third request is never sent, and others are served as before.
        drop(busy);
        thread::sleep(Duration::from_millis(50));
        call.reply.send(error("second"));
        thread::sleep(Duration::from_millis(50));
        assert!(api.next_call().is_none());
        assert!(matches!(
            Client::connect(&path).ask("info"),
            Response::Ok(Some(_))
        ));
        drop(api);
        assert!(!path.exists());
    }

    fn error(text: &str) -> Response {
        Response::Error(text.to_owned())
    }

    #[test]
    fn the_socket_is_private_and_is_removed_at_the_end() {
        let path = socket_path("private");
        let (listener, file) = bind(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // Nothing was left beside it: the directory it was made in is gone.
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let beside: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|other| other.starts_with(&name))
            .collect();
        assert_eq!(beside, [name]);
        // It is the listening socket: a connection to it is accepted.
        let _client = UnixStream::connect(&path).unwrap();
        listener.accept().unwrap();

        drop(file);
        assert!(!path.exists());
    }

    #[test]
    fn a_socket_that_something_listens_on_is_refused_and_left_alone() {
        let path = socket_path("taken");
        let (first, _file) = bind(&path).unwrap();
        let error = bind(&path).err().unwrap().to_string();
        assert_eq!(
            error,
            format!("Something is already listening on {}", path.display())
        );
        // The first one is still the one listening there.
        let _client = UnixStream::connect(&path).unwrap();
        first.accept().unwrap();
    }

    #[test]
    fn a_socket_that_nothing_listens_on_is_replaced() {
        let path = socket_path("dead");
        // What a naos that was killed leaves: the file, and no listener.
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        assert!(UnixStream::connect(&path).is_err());

        let (listener, _file) = bind(&path).unwrap();
        let _client = UnixStream::connect(&path).unwrap();
        listener.accept().unwrap();
    }

    #[test]
    fn a_file_that_is_not_a_socket_is_refused_and_left_alone() {
        let path = socket_path("file");
        std::fs::write(&path, "mine").unwrap();
        let error = bind(&path).err().unwrap().to_string();
        assert_eq!(
            error,
            format!("{} exists and is not a socket", path.display())
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
        std::fs::remove_file(&path).unwrap();

        // Nor is a directory that is not there made.
        let nowhere = socket_path("no-such-directory").join("socket");
        assert!(bind(&nowhere).is_err());

        // A path the kernel would not take is refused in words.
        let long = socket_path(&"x".repeat(100));
        let error = bind(&long).err().unwrap().to_string();
        assert!(
            error.contains("is too long for a socket: its path can have"),
            "{error}"
        );
        assert!(!long.exists());
    }

    #[test]
    fn a_file_put_in_the_sockets_place_is_not_removed() {
        let path = socket_path("replaced");
        let (_listener, file) = bind(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "somebody else's").unwrap();
        drop(file);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "somebody else's");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn two_clients_at_once_each_get_their_own_answers() {
        let path = socket_path("two");
        let control = Answering::start(&path);
        let mut one = Client::connect(&path);
        let mut two = Client::connect(&path);
        for _ in 0..50 {
            // Both have asked before either reads.
            one.send(b"{\"request\": \"pause\"}\n");
            two.send(b"{\"request\": \"resume\"}\n");
            assert_eq!(two.answer(), Some(error("Resume")));
            assert_eq!(one.answer(), Some(error("Pause")));
        }
        assert_eq!(control.answered(), 100);
        control.finish();
        assert!(!path.exists());
    }

    #[test]
    fn requests_are_answered_in_order_however_they_arrive() {
        let path = socket_path("order");
        let control = Answering::start(&path);
        let mut client = Client::connect(&path);

        // Three in one write.
        client.send(
            b"{\"request\": \"resume\"}\n{\"request\": \"stop\"}\n{\"request\": \"shutdown\"}\n",
        );
        for expected in ["Resume", "Stop", "Shutdown"] {
            assert_eq!(client.answer(), Some(error(expected)));
        }
        // One in three writes.
        for part in [&b"{\"requ"[..], b"est\": \"pa", b"use\"}\n"] {
            client.send(part);
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(client.answer(), Some(error("Pause")));
        assert_eq!(control.answered(), 4);
        control.finish();
    }

    #[test]
    fn what_is_not_a_request_is_answered_and_the_connection_stays() {
        let path = socket_path("bad");
        let control = Answering::start(&path);
        let mut client = Client::connect(&path);
        client.send(b"hello\n");
        let Some(Response::Error(why)) = client.answer() else {
            panic!("no error");
        };
        assert!(why.starts_with("not a request: "), "{why}");
        // It never reached the control thread, and the next one does.
        assert_eq!(control.answered(), 0);
        assert_eq!(client.ask("resume"), error("Resume"));
        assert_eq!(control.answered(), 1);
        control.finish();
    }

    /// Everything the server sends until it closes the connection. Panics
    /// if it does not close it.
    fn until_closed(stream: &mut UnixStream) -> Vec<u8> {
        let mut all = Vec::new();
        match stream.read_to_end(&mut all) {
            Ok(_) => {}
            // Closed with something from this side still unread.
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            Err(error) => panic!("the connection was not closed: {error}"),
        }
        all
    }

    #[test]
    fn a_line_that_is_too_long_ends_the_connection() {
        let path = socket_path("long");
        let control = Answering::start(&path);
        let mut client = Client::connect(&path);
        // The server may close while this is still being written.
        let _ = client.stream.write_all(&vec![b'x'; MAX_LINE + 2]);
        let _ = client.stream.write_all(b"\n{\"request\": \"info\"}\n");
        // It says why, once, if it says anything, and closes.
        let said = until_closed(&mut client.stream);
        if !said.is_empty() {
            let why = format!("{{\"error\":\"a line is longer than {MAX_LINE} bytes\"}}\n");
            assert_eq!(String::from_utf8_lossy(&said), why);
        }
        // What followed the long line was not taken for a request, and
        // other clients are served.
        assert_eq!(Client::connect(&path).ask("resume"), error("Resume"));
        assert_eq!(control.answered(), 1);
        control.finish();
    }

    #[test]
    fn a_client_that_leaves_mid_request_is_forgotten() {
        let path = socket_path("left");
        let control = Answering::start(&path);
        let mut leaver = Client::connect(&path);
        leaver.send(b"{\"request\": \"sto");
        drop(leaver);
        // A client that asks and does not wait for the answer.
        let mut hasty = Client::connect(&path);
        hasty.send(b"{\"request\": \"pause\"}\n");
        drop(hasty);

        let mut client = Client::connect(&path);
        assert_eq!(client.ask("resume"), error("Resume"));
        // The half request was never one. The hasty one may have been
        // answered to nobody.
        assert!(
            (1..=2).contains(&control.answered()),
            "{}",
            control.answered()
        );
        control.finish();
    }

    #[test]
    fn clients_that_say_nothing_do_not_hold_anything_up() {
        let path = socket_path("silent");
        let control = Answering::start(&path);
        let _silent: Vec<UnixStream> = (0..4)
            .map(|_| UnixStream::connect(&path).unwrap())
            .collect();
        let mut half = Client::connect(&path);
        half.send(b"{\"request\": ");
        // Others are served meanwhile, and the socket closes promptly with
        // all of them still connected: `finish` checks how long that takes.
        assert_eq!(Client::connect(&path).ask("resume"), error("Resume"));
        control.finish();
        assert!(!path.exists());
        // They see the connection close.
        assert_eq!(half.answer(), None);
    }

    #[test]
    fn a_client_too_many_is_turned_away_and_room_comes_back() {
        let path = socket_path("many");
        let control = Answering::start(&path);
        let mut clients: Vec<Client> = (0..MAX_CLIENTS).map(|_| Client::connect(&path)).collect();
        for client in &mut clients {
            assert_eq!(client.ask("resume"), error("Resume"));
        }
        // One more connects, as the kernel accepts for the listener, and is
        // closed without an answer.
        let mut extra = Client::connect(&path);
        let _ = extra.stream.write_all(b"{\"request\": \"info\"}\n");
        assert_eq!(until_closed(&mut extra.stream), b"");

        clients.pop();
        // The server has to notice that one left.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut client = Client::connect(&path);
            let _ = client.stream.write_all(b"{\"request\": \"info\"}\n");
            let mut line = String::new();
            if matches!(client.answers.read_line(&mut line), Ok(read) if read > 0) {
                break;
            }
            assert!(Instant::now() < deadline, "no room came back");
            thread::sleep(Duration::from_millis(5));
        }
        control.finish();
    }

    // The control thread ends with a request it has taken and not answered,
    // and one it has not taken: both clients see the connection close, and
    // the drop does not wait for either.
    #[test]
    fn dropping_the_socket_with_requests_unanswered_closes_them() {
        let path = socket_path("unanswered");
        let api = Api::start(&path, report()).unwrap();
        let mut client = Client::connect(&path);
        client.send(b"{\"request\": \"pause\"}\n{\"request\": \"resume\"}\n");
        let deadline = Instant::now() + Duration::from_secs(5);
        let taken = loop {
            if let Some(call) = api.next_call() {
                break call;
            }
            assert!(Instant::now() < deadline, "no request arrived");
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(taken.request.request, Request::Pause);

        let dropper = thread::spawn(move || drop(api));
        thread::sleep(Duration::from_millis(50));
        drop(taken);
        dropper.join().unwrap();
        assert_eq!(client.answer(), None);
        assert!(!path.exists());
    }

    /// The state the next line to a watcher reports.
    fn told(client: &mut Client) -> State {
        match client.answer() {
            Some(Response::Ok(Some(info))) => info.state,
            other => panic!("not a change: {other:?}"),
        }
    }

    /// Report that the VM is in `state`.
    fn change(report: &Report, state: State) {
        report.set(Info {
            state,
            ..report.get()
        });
    }

    // A watcher is told what `info` says, and then every change, each one
    // and in order, however fast they come. Two watchers are both told,
    // and one that came later starts from what was so when it came.
    #[test]
    fn a_watcher_is_told_what_is_so_and_then_each_change_in_order() {
        let path = socket_path("watch");
        let report = report();
        let api = Api::start(&path, report.clone()).unwrap();

        let mut first = Client::connect(&path);
        assert_eq!(
            first.ask("watch"),
            Response::Ok(Some(report.get())),
            "the first line is what info says"
        );

        // Faster than the API thread can be woken for each: none is lost
        // and none is told twice.
        let states = [
            State::Creating,
            State::Created,
            State::Starting,
            State::Running,
        ];
        for state in states {
            change(&report, state);
            // Said again, which is not a change.
            change(&report, state);
        }
        for state in states {
            assert_eq!(told(&mut first), state);
        }

        // A second watcher starts from now: it is not told what the first
        // was told before it came.
        let mut second = Client::connect(&path);
        let Response::Ok(Some(info)) = second.ask("watch") else {
            panic!("no first line");
        };
        assert_eq!(info.state, State::Running);
        for state in [State::Paused, State::Running, State::Stopping] {
            change(&report, state);
        }
        for watcher in [&mut first, &mut second] {
            for state in [State::Paused, State::Running, State::Stopping] {
                assert_eq!(told(watcher), state);
            }
        }

        // A change of the status or of the error, with the state as it
        // was, is a change too.
        report.set(Info {
            status: Status::Error,
            error: Some("it broke".to_owned()),
            ..report.get()
        });
        for watcher in [&mut first, &mut second] {
            let Some(Response::Ok(Some(info))) = watcher.answer() else {
                panic!("not a change");
            };
            assert_eq!(info.state, State::Stopping);
            assert_eq!(info.status, Status::Error);
            assert_eq!(info.error.as_deref(), Some("it broke"));
        }

        // While they watch, `info` is answered as it always is, and the
        // watchers are told nothing for it. Nothing went to the control
        // thread.
        let mut asking = Client::connect(&path);
        let Response::Ok(Some(info)) = asking.ask("info") else {
            panic!("no info");
        };
        assert_eq!(info, report.get());
        change(&report, State::Stopped);
        assert_eq!(told(&mut first), State::Stopped);
        assert_eq!(told(&mut second), State::Stopped);
        assert!(api.next_call().is_none());

        // A watcher that leaves is forgotten, and the other is still told.
        drop(first);
        change(&report, State::Deleted);
        assert_eq!(told(&mut second), State::Deleted);

        // When naos ends, a watcher's connection is closed.
        drop(api);
        assert_eq!(second.answer(), None);
    }

    // A connection that is watching is for being told, and sends nothing
    // more. If it does, it is told why it is being closed.
    #[test]
    fn a_watcher_that_sends_anything_more_is_closed() {
        let path = socket_path("watch-more");
        let report = report();
        let api = Api::start(&path, report.clone()).unwrap();
        let refused =
            Response::Error("a connection that is watching takes no more requests".to_owned());

        for more in [
            &b"{\"request\": \"info\"}\n"[..],
            b"{\"request\": \"watch\"}\n",
            b"{\"request\": \"stop\"}\n",
            b"not a request\n",
            b"\n",
        ] {
            let mut watcher = Client::connect(&path);
            assert_eq!(watcher.ask("watch"), Response::Ok(Some(report.get())));
            watcher.send(more);
            assert_eq!(watcher.answer().as_ref(), Some(&refused));
            assert_eq!(watcher.answer(), None, "the connection is still open");
        }

        // The same when what follows came in the same write as `watch`.
        let mut watcher = Client::connect(&path);
        watcher.send(b"{\"request\": \"watch\"}\n{\"request\": \"info\"}\n");
        assert_eq!(watcher.answer(), Some(Response::Ok(Some(report.get()))));
        assert_eq!(watcher.answer(), Some(refused));
        assert_eq!(watcher.answer(), None);

        // Requests before `watch` on the same connection are answered as
        // usual, and `watch` takes no definition.
        let mut watcher = Client::connect(&path);
        assert_eq!(watcher.ask("info"), Response::Ok(Some(report.get())));
        watcher.send(b"{\"request\": \"watch\", \"config\": {\"kernel\": \"/k\"}}\n");
        assert_eq!(
            watcher.answer(),
            Some(Response::Error("only create takes a definition".to_owned()))
        );
        assert_eq!(watcher.ask("watch"), Response::Ok(Some(report.get())));

        // None of it reached the control thread, and the one watcher that
        // is left is told of a change.
        assert!(api.next_call().is_none());
        change(&report, State::Created);
        assert_eq!(told(&mut watcher), State::Created);
        drop(api);
    }

    // A watcher that does not read costs nobody anything. It is dropped
    // when what it has not read fills its socket's buffer, the changes go
    // on reaching a watcher that does read, in order and at once, and
    // requests go on being answered.
    #[test]
    fn a_watcher_that_does_not_read_is_dropped_and_holds_nobody_up() {
        let path = socket_path("watch-slow");
        let report = report();
        let answering = {
            // The control thread's part, for the request sent below.
            let api = Api::start(&path, report.clone()).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let thread = {
                let stop = Arc::clone(&stop);
                thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        while let Some(call) = api.next_call() {
                            call.reply.send(Response::Ok(None));
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                    api
                })
            };
            (stop, thread)
        };

        let mut slow = Client::connect(&path);
        assert_eq!(slow.ask("watch"), Response::Ok(Some(report.get())));
        let mut reading = Client::connect(&path);
        assert_eq!(reading.ask("watch"), Response::Ok(Some(report.get())));
        let mut asking = Client::connect(&path);

        // Each change is a long line, so that a few hundred are more than
        // any socket's buffer holds. The slow watcher reads none of them.
        let long = "x".repeat(32 * 1024);
        let rounds = 400;
        let before = Instant::now();
        let mut longest = Duration::ZERO;
        for round in 0..rounds {
            let sent = Instant::now();
            report.set(Info {
                status: Status::Error,
                error: Some(format!("{round} {long}")),
                ..report.get()
            });
            let Some(Response::Ok(Some(info))) = reading.answer() else {
                panic!("the reading watcher was not told of change {round}");
            };
            let error = info.error.unwrap();
            assert!(error.starts_with(&format!("{round} ")), "out of order");
            longest = longest.max(sent.elapsed());

            // A request to the control thread, and `info`, are answered
            // meanwhile.
            if round % 100 == 0 {
                assert_eq!(asking.ask("pause"), Response::Ok(None));
                assert!(matches!(asking.ask("info"), Response::Ok(Some(_))));
            }
        }
        // 13 MiB went to the reading watcher. Had anything waited for the
        // slow one, none of this would have finished.
        assert!(
            longest < Duration::from_secs(1),
            "a change took {longest:?} to reach the watcher that reads"
        );
        assert!(before.elapsed() < Duration::from_secs(20));

        // The slow watcher was dropped: what it reads now is what was
        // written before its buffer filled, which ends before the last
        // change, and then the end of the connection.
        let mut last = None;
        let mut lines = 0;
        loop {
            let mut line = String::new();
            match slow.answers.read_line(&mut line) {
                Ok(0) => break,
                // The line that did not fit is cut short.
                Ok(_) if !line.ends_with('\n') => break,
                Ok(_) => {
                    lines += 1;
                    last = Some(line);
                }
                Err(error) => panic!("the slow watcher's connection is still open: {error}"),
            }
        }
        assert!(lines > 0, "the slow watcher was told nothing");
        assert!(lines < rounds, "the slow watcher was told everything");
        let last: Response = serde_json::from_str(&last.unwrap()).unwrap();
        let Response::Ok(Some(info)) = last else {
            panic!("not a change");
        };
        let expected = format!("{} ", lines - 1);
        assert!(
            info.error.unwrap().starts_with(&expected),
            "a change was skipped"
        );

        // And the socket goes on as before.
        assert!(matches!(asking.ask("info"), Response::Ok(Some(_))));
        let (stop, thread) = answering;
        stop.store(true, Ordering::SeqCst);
        drop(thread.join().unwrap());
    }

    // Without a socket nobody takes the changes, so none is kept: naos
    // run with no socket uses no more memory the longer it runs.
    #[test]
    fn a_report_with_no_api_thread_keeps_no_changes() {
        let report = report();
        for state in [State::Created, State::Running, State::Stopped] {
            change(&report, state);
        }
        assert_eq!(report.get().state, State::Stopped);
        assert_eq!(report.current().0, 3);
        assert_eq!(report.take_changes().len(), 0);
    }
}
