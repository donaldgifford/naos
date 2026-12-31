//! What the manager's test files share: a stand-in for a VMM, and where
//! the real one and its guest images are.

#![allow(
    dead_code,
    reason = "each test file is a crate of its own and uses its own part"
)]

use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use naos_api::protocol::{self, Info, Request, Response, Rule, State, Status};

fn testdata(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata")
        .join(name)
}

/// `testdata/vmlinux`: the test kernel from `just kernel-linux`.
pub fn kernel_path() -> PathBuf {
    testdata("vmlinux")
}

/// `testdata/initramfs.cpio.gz`: the busybox image from `just initramfs`.
pub fn busybox_initramfs_path() -> PathBuf {
    testdata("initramfs.cpio.gz")
}

/// Whether this process can open `/dev/kvm`.
pub fn kvm_accessible() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

/// The VMM to run guests with: `$NAOS_VMM`, or the `naos-linux` that was
/// built beside this crate's own binaries.
///
/// A manager's test without a VMM cannot pass and must not be skipped, so
/// this fails when there is none: `just test` builds it first.
pub fn vmm_path() -> PathBuf {
    let vmm = std::env::var_os("NAOS_VMM").map_or_else(
        || {
            Path::new(env!("CARGO_BIN_EXE_naosd"))
                .parent()
                .expect("naosd is in a directory")
                .join("naos-linux")
        },
        PathBuf::from,
    );
    assert!(
        vmm.is_file(),
        "there is no VMM at {}: build naos-linux (`just build`), or set NAOS_VMM",
        vmm.display()
    );
    vmm
}

/// `naos`, the client: `$NAOS_CLI`, or the one that was built beside this
/// crate's own binaries. It is another crate's, and is built for that
/// crate's own test of it, so it is there whenever every crate is tested.
/// This fails when there is none.
pub fn naos_path() -> PathBuf {
    let naos = std::env::var_os("NAOS_CLI").map_or_else(
        || {
            Path::new(env!("CARGO_BIN_EXE_naosd"))
                .parent()
                .expect("naosd is in a directory")
                .join("naos")
        },
        PathBuf::from,
    );
    assert!(
        naos.is_file(),
        "there is no naos at {}: build it (`just build`), or set NAOS_CLI",
        naos.display()
    );
    naos
}

/// A directory for one test's files, empty. Short, and not under the
/// target directory: a socket's path can have 107 bytes.
pub fn scratch(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("naos-m-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// Whether there is a process with this pid that has not ended. One that
/// has ended and has not been waited for does not count.
pub fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| Some(stat.rsplit_once(") ")?.1.chars().next()? != 'Z'))
        .unwrap_or(false)
}

/// How a stand-in answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// As a VMM does.
    Answering,
    /// It takes connections and says nothing on them.
    Silent,
    /// It takes a request and does not answer it until it is told to
    /// answer in another way, and then answers it in that way.
    Held,
    /// It refuses every request that asks for something, with this.
    Refusing(String),
    /// It says yes to `shutdown`, and does not end.
    Deaf,
}

struct Inner {
    socket: PathBuf,
    info: Mutex<Info>,
    watchers: Mutex<Vec<UnixStream>>,
    requests: Mutex<Vec<Request>>,
    mode: Mutex<Mode>,
    /// Where the process that the manager started wrote its pid.
    pid_file: PathBuf,
    done: AtomicBool,
}

/// Something that answers on a VMM's socket as the test tells it to.
///
/// The manager starts a process, and a stand-in is not one: the process
/// is a script that writes its pid and sleeps, and this listens where the
/// manager expects that process to.
pub struct StandIn {
    inner: Arc<Inner>,
    thread: Option<thread::JoinHandle<()>>,
}

/// The script a manager is given as its VMM when a stand-in answers for
/// it. It leaves its arguments and its pid in its working directory,
/// which is the VM's.
pub const SLEEPING_VMM: &str =
    "#!/bin/sh\necho \"$@\" > vmm.args\necho $$ > standin.pid\nexec sleep 600\n";

/// The same, and it does not end at a `SIGTERM`: only a kill ends it.
pub const STUBBORN_VMM: &str =
    "#!/bin/sh\necho \"$@\" > vmm.args\necho $$ > standin.pid\ntrap '' TERM\nexec sleep 600\n";

/// The same, and it ends at the second `SIGTERM` it is sent, as a
/// naos-linux that is stuck does. Each one it gets is a line in `signals`.
pub const SLOW_TO_END_VMM: &str = "#!/bin/sh\necho \"$@\" > vmm.args\necho $$ > standin.pid\n\
     trap 'echo term >> signals; if [ -n \"$once\" ]; then kill $child; exit 0; fi; once=1' TERM\n\
     sleep 600 &\nchild=$!\nwhile :; do wait $child; done\n";

impl StandIn {
    /// Answer on `socket`, as a VMM that was given `id` and whose process
    /// runs in `vm_dir`. It says the guest is running.
    ///
    /// The socket's directory need not be there yet. It is made by the
    /// manager for each start, and the stand-in binds in it each time.
    pub fn at(socket: &Path, id: &str, vm_dir: &Path) -> Self {
        let inner = Arc::new(Inner {
            socket: socket.to_owned(),
            info: Mutex::new(Info {
                state: State::Running,
                status: Status::None,
                error: None,
                rule: Rule::Reusable,
                config: None,
                id: Some(id.to_owned()),
                pid: 0,
                protocol: protocol::VERSION,
            }),
            watchers: Mutex::default(),
            requests: Mutex::default(),
            mode: Mutex::new(Mode::Answering),
            pid_file: vm_dir.join("standin.pid"),
            done: AtomicBool::new(false),
        });
        let serving = Arc::clone(&inner);
        let thread = thread::spawn(move || serving.listen());
        Self {
            inner,
            thread: Some(thread),
        }
    }

    /// Say from now on that it speaks this version of the protocol.
    pub fn speaks(&self, version: u32) {
        self.inner.info.lock().unwrap().protocol = version;
    }

    /// Change how it answers from now on.
    pub fn mode(&self, mode: Mode) {
        *self.inner.mode.lock().unwrap() = mode;
    }

    /// Say that the VM is now in `state`, with `error` if something is
    /// wrong, to everything that watches.
    pub fn tell(&self, state: State, error: Option<&str>) {
        self.inner.tell(state, error);
    }

    /// Close every connection that watches.
    pub fn drop_watchers(&self) {
        self.inner.drop_watchers();
    }

    /// Every request it was sent, in order.
    pub fn requests(&self) -> Vec<Request> {
        self.inner.requests.lock().unwrap().clone()
    }

    /// The same, once there are `count` of them. For a request whose
    /// answer the manager does not wait for: it has been sent by the time
    /// the manager goes on, and is read here a moment after.
    pub fn requests_once(&self, count: usize) -> Vec<Request> {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let requests = self.requests();
            if requests.len() >= count || Instant::now() >= end {
                return requests;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Whether the VMM was asked to shut down, waited for a moment. A
    /// request is read here a moment after the manager sent it. It is
    /// not asked whether `shutdown` was the last: each connection is
    /// read by a thread of its own, so a `watch` that was sent first on
    /// another connection can be read after it.
    pub fn asked_to_shut_down(&self) -> bool {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if self.requests().contains(&Request::Shutdown) {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// The pid of the process the manager started, once it has written
    /// it.
    pub fn pid(&self) -> Option<u32> {
        // The process writes it as its first act, and the manager can
        // have had its answer from here before that.
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let pid = self.inner.pid();
            if pid.is_some() || Instant::now() >= end {
                return pid;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// End the process the manager started, as a crash would.
    pub fn kill_process(&self) {
        self.inner.kill_process();
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        self.inner.done.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.inner.kill_process();
    }
}

impl Inner {
    fn pid(&self) -> Option<u32> {
        std::fs::read_to_string(&self.pid_file)
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// What `info` says now. The pid is the process's that the manager
    /// started, as a VMM's is its own.
    fn info(&self) -> Info {
        let mut info = self.info.lock().unwrap().clone();
        info.pid = self.pid().unwrap_or(0);
        info
    }

    fn kill_process(&self) {
        let pid = self.pid().and_then(|pid| i32::try_from(pid).ok());
        if let Some(pid) = pid {
            // SAFETY: kill takes no pointers. The pid is the one the
            // script wrote for itself.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }

    /// Close every connection that watches. The thread that reads each
    /// holds it open too, so it is shut down and not only dropped.
    fn drop_watchers(&self) {
        for watcher in self.watchers.lock().unwrap().drain(..) {
            let _ = watcher.shutdown(std::net::Shutdown::Both);
        }
    }

    fn tell(&self, state: State, error: Option<&str>) {
        {
            let mut info = self.info.lock().unwrap();
            info.state = state;
            info.error = error.map(str::to_owned);
            info.status = if error.is_some() {
                Status::Error
            } else {
                Status::None
            };
        }
        let line = protocol::line(&Response::Ok(Some(self.info())));
        self.watchers
            .lock()
            .unwrap()
            .retain_mut(|watcher| watcher.write_all(&line).is_ok());
    }

    /// Take connections until told to stop, binding again for each
    /// process the manager starts.
    ///
    /// Not whenever the socket is missing: the manager removes the socket
    /// and then its directory when a VMM has ended, and a socket made
    /// between the two would keep the directory there. A VMM that has
    /// ended makes no socket. So it is made once, and after that only
    /// for a process that is running and has none yet.
    fn listen(self: Arc<Self>) {
        let mut listener: Option<UnixListener> = None;
        let directory = self.socket.parent().unwrap().to_owned();
        let (mut first, mut bound_for) = (true, None);
        while !self.done.load(Ordering::SeqCst) {
            let process = self.pid().filter(|pid| alive(*pid));
            let wanted = first || process.is_some_and(|pid| Some(pid) != bound_for);
            if wanted && !self.socket.exists() && directory.exists() {
                listener = UnixListener::bind(&self.socket).ok();
                if let Some(listener) = &listener {
                    listener.set_nonblocking(true).unwrap();
                    (first, bound_for) = (false, process);
                }
            }
            let accepted = listener.as_ref().map(UnixListener::accept);
            match accepted {
                Some(Ok((stream, _))) => {
                    stream.set_nonblocking(false).unwrap();
                    let serving = Arc::clone(&self);
                    thread::spawn(move || serving.serve(stream));
                }
                Some(Err(error)) if error.kind() != ErrorKind::WouldBlock => listener = None,
                _ => thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    /// Answer what one connection sends.
    fn serve(&self, stream: UnixStream) {
        let mut answers = stream.try_clone().unwrap();
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { return };
            let Ok(asked) = protocol::parse(line.as_bytes()) else {
                return;
            };
            self.requests.lock().unwrap().push(asked.request);
            let mode = loop {
                let mode = self.mode.lock().unwrap().clone();
                if mode != Mode::Held {
                    break mode;
                }
                if self.done.load(Ordering::SeqCst) {
                    return;
                }
                thread::sleep(Duration::from_millis(1));
            };
            let response = match (mode, asked.request) {
                (Mode::Silent | Mode::Held, _) => continue,
                (_, Request::Info) => Response::Ok(Some(self.info())),
                (_, Request::Watch) => {
                    // Under the lock, so that no change is told between
                    // the first line and being among the watchers.
                    let mut watchers = self.watchers.lock().unwrap();
                    let first = Response::Ok(Some(self.info()));
                    if answers.write_all(&protocol::line(&first)).is_ok() {
                        watchers.push(answers.try_clone().unwrap());
                    }
                    continue;
                }
                (Mode::Refusing(why), _) => Response::Error(why),
                (Mode::Deaf, Request::Shutdown) => Response::Ok(None),
                (Mode::Answering | Mode::Deaf, Request::Pause) => {
                    self.tell(State::Paused, None);
                    Response::Ok(None)
                }
                (Mode::Answering | Mode::Deaf, Request::Resume) => {
                    self.tell(State::Running, None);
                    Response::Ok(None)
                }
                (Mode::Answering | Mode::Deaf, Request::Reboot) => {
                    for state in [State::Stopping, State::Starting, State::Running] {
                        self.tell(state, None);
                    }
                    Response::Ok(None)
                }
                (Mode::Answering, Request::Shutdown) => {
                    let _ = answers.write_all(&protocol::line(&Response::Ok(None)));
                    self.drop_watchers();
                    self.kill_process();
                    return;
                }
                (Mode::Answering | Mode::Deaf, _) => {
                    Response::Error("the stand-in does not do that".to_owned())
                }
            };
            if answers.write_all(&protocol::line(&response)).is_err() {
                return;
            }
        }
    }
}

/// What every test guest is booted with.
const BOOT: &str = "console=ttyS0 reboot=k panic=1 pci=off";

/// A guest that prints its uptime, in hundredths of a second, as fast as
/// its console takes it, for ever. The image has no `sleep` to slow it
/// with. A guest that was stopped for a while, or started again, shows in
/// what it prints: the uptime jumps, or starts over.
const TICKING: &str = "mount -t proc proc /proc; \
                       while true; do read up idle < /proc/uptime; echo tick=$up; done";

/// A guest that says who it is and then waits for ever.
pub fn cmdline(says: &str) -> String {
    format!("{BOOT} rdinit=/bin/sh -- -c \"echo guest-says-{says}; read line\"")
}

pub fn guests_can_run() -> bool {
    let able = kvm_accessible() && kernel_path().exists() && busybox_initramfs_path().exists();
    if !able {
        eprintln!("skipping: needs /dev/kvm, testdata/vmlinux and testdata/initramfs.cpio.gz");
    }
    able
}

/// A `naosd` on directories of its own. It is told to end, and waited
/// for, when the test is done with it.
pub struct Daemon {
    pub child: Option<Child>,
    pub base: PathBuf,
}

impl Daemon {
    pub fn start(name: &str) -> Self {
        Self::start_with(name, "")
    }

    /// A `naosd` whose configuration, `naosd.toml`, is `config`.
    pub fn start_with(name: &str, config: &str) -> Self {
        let mut daemon = Self::with(name, config);
        daemon.up();
        daemon
    }

    /// The directories and the configuration of a `naosd`, and no
    /// `naosd` yet.
    pub fn with(name: &str, config: &str) -> Self {
        let base = scratch(name);
        let daemon = Self { child: None, base };
        std::fs::write(daemon.config(), config).unwrap();
        daemon
    }

    /// Its configuration. Always one of its own: never the host's.
    pub fn config(&self) -> PathBuf {
        self.base.join("naosd.toml")
    }

    /// Start a `naosd` on this one's directories, which has none, and
    /// wait until it serves.
    pub fn up(&mut self) {
        assert!(self.child.is_none(), "a naosd is running");
        // A killed one leaves its socket. The new one's is waited for.
        let _ = std::fs::remove_file(self.socket());
        self.child = Some(self.spawn());
        // Until it answers, and not until the file is there: a socket
        // is a file from when it is bound, and takes connections from
        // when it is listened on, which is a moment later.
        let end = Instant::now() + Duration::from_secs(30);
        while std::os::unix::net::UnixStream::connect(self.socket()).is_err() {
            assert!(Instant::now() < end, "naosd never served its socket");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Start a `naosd` on this one's directories.
    pub fn spawn(&self) -> Child {
        Command::new(env!("CARGO_BIN_EXE_naosd"))
            .arg("--state-dir")
            .arg(self.state())
            .arg("--runtime-dir")
            .arg(self.runtime())
            .arg("--vmm")
            .arg(vmm_path())
            .arg("--config")
            .arg(self.config())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("naosd runs")
    }

    /// Start a `naosd` that must fail to start, with `more` arguments in
    /// place of the VMM's, and return what it said. One that does start
    /// is killed, and is a failure.
    pub fn fails_to_start(&self, more: &[&str]) -> String {
        let mut child = Command::new(env!("CARGO_BIN_EXE_naosd"))
            .arg("--state-dir")
            .arg(self.state())
            .arg("--runtime-dir")
            .arg(self.runtime())
            .arg("--config")
            .arg(self.config())
            .args(more)
            .env_remove("NAOS_VMM")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("naosd runs");
        let end = Instant::now() + Duration::from_secs(20);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= end || self.socket().exists() {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("naosd started, and should have failed to");
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    pub fn state(&self) -> PathBuf {
        self.base.join("s")
    }

    pub fn runtime(&self) -> PathBuf {
        self.base.join("r")
    }

    pub fn socket(&self) -> PathBuf {
        self.runtime().join("naosd.sock")
    }

    /// Run `naos` with `args` against this manager.
    pub fn naos(&self, args: &[&str]) -> Output {
        Command::new(naos_path())
            .arg("--socket")
            .arg(self.socket())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("naos runs")
    }

    /// Start `naos` with `args` against this manager, and do not wait
    /// for it.
    pub fn naos_spawn(&self, args: &[&str]) -> Child {
        Command::new(naos_path())
            .arg("--socket")
            .arg(self.socket())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("naos runs")
    }

    /// What `naos info --json` gives for a VM.
    pub fn info(&self, name: &str) -> serde_json::Value {
        serde_json::from_str(&self.ok(&["info", name, "--json"])).unwrap()
    }

    /// Wait until the VM called `name` is in `state`, and return how long
    /// that took.
    pub fn until_state(&self, name: &str, state: &str) -> Duration {
        let began = Instant::now();
        loop {
            let now = self.state_of(name);
            if now == state {
                return began.elapsed();
            }
            assert!(
                began.elapsed() < Duration::from_secs(30),
                "{name} is {now}, and never {state}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Run `naos`, which must succeed, and return what it printed.
    pub fn ok(&self, args: &[&str]) -> String {
        let output = self.naos(args);
        assert!(
            output.status.success(),
            "naos {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// Run `naos`, which must fail, and return its reason.
    pub fn refused(&self, args: &[&str]) -> String {
        let output = self.naos(args);
        assert_eq!(output.status.code(), Some(1), "naos {args:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "", "naos {args:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    /// Create a VM whose guest says `name` and waits.
    pub fn create(&self, name: &str) {
        self.create_with(name, &cmdline(name));
    }

    /// Create a VM whose guest ticks.
    pub fn create_ticking(&self, name: &str) {
        self.create_with(name, &format!("{BOOT} rdinit=/bin/sh -- -c \"{TICKING}\""));
    }

    /// The uptimes the guest of `name` has printed, in hundredths of a
    /// second, in the order it printed them.
    pub fn ticks(&self, name: &str) -> Vec<u64> {
        let console = self.state().join("vms").join(name).join("console.log");
        let text = std::fs::read(console).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        // Only whole lines: the last may be one the guest is printing.
        let whole = text.rfind('\n').map_or("", |end| &text[..end]);
        whole
            .lines()
            .filter_map(|line| {
                line.trim()
                    .strip_prefix("tick=")?
                    .replace('.', "")
                    .parse()
                    .ok()
            })
            .collect()
    }

    /// Wait until the guest of `name` has ticked again, `more` times, and
    /// return every tick so far.
    pub fn ticks_on(&self, name: &str, more: usize) -> Vec<u64> {
        let had = self.ticks(name).len();
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let ticks = self.ticks(name);
            if ticks.len() >= had + more {
                return ticks;
            }
            assert!(
                Instant::now() < end,
                "the guest of {name} stopped ticking at {} ticks",
                ticks.len()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Create a VM whose guest is given this kernel command line.
    pub fn create_with(&self, name: &str, cmdline: &str) {
        self.create_as(name, cmdline, &[]);
    }

    /// Create a VM with a network card, whose guest runs `script` as its
    /// init.
    pub fn create_with_card(&self, name: &str, script: &str) {
        let cmdline = format!("{BOOT} rdinit=/bin/sh -- -c \"{script}\"");
        self.create_as(name, &cmdline, &["--net"]);
    }

    fn create_as(&self, name: &str, cmdline: &str, more: &[&str]) {
        let (kernel, initramfs) = (kernel_path(), busybox_initramfs_path());
        let mut args = vec![
            "create",
            name,
            "--kernel",
            kernel.to_str().unwrap(),
            "--initramfs",
            initramfs.to_str().unwrap(),
            "--mem",
            "128",
            "--cmdline",
            cmdline,
        ];
        args.extend(more);
        assert_eq!(self.ok(&args), format!("{name}: created\n"));
    }

    /// Everything the guest of `name` has printed.
    pub fn console(&self, name: &str) -> String {
        let console = self.state().join("vms").join(name).join("console.log");
        String::from_utf8_lossy(&std::fs::read(console).unwrap_or_default()).into_owned()
    }

    /// Wait until the guest of `name` has printed `text`, `times` times.
    pub fn until_printed(&self, name: &str, text: &str, times: usize) {
        let end = Instant::now() + Duration::from_secs(30);
        while self.console(name).matches(text).count() < times {
            assert!(
                Instant::now() < end,
                "the guest of {name} never printed {text:?} {times} times:\n{}",
                self.console(name)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The state `naos info --json` gives for a VM.
    pub fn state_of(&self, name: &str) -> String {
        let vm: serde_json::Value =
            serde_json::from_str(&self.ok(&["info", name, "--json"])).unwrap();
        vm["state"].as_str().unwrap().to_owned()
    }

    /// How many times the guest of `name` has said who it is.
    pub fn said(&self, name: &str) -> usize {
        let console = self.state().join("vms").join(name).join("console.log");
        let text = std::fs::read(console).unwrap_or_default();
        String::from_utf8_lossy(&text)
            .lines()
            .filter(|line| line.trim() == format!("guest-says-{name}"))
            .count()
    }

    /// Wait until the guest of `name` has said who it is `times` times.
    pub fn until_said(&self, name: &str, times: usize) {
        let end = Instant::now() + Duration::from_secs(30);
        while self.said(name) < times {
            assert!(
                Instant::now() < end,
                "the guest of {name} said it {} times, not {times}",
                self.said(name)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The pids of the VMMs that were started from this manager's
    /// directories and have not ended.
    pub fn vmms(&self) -> Vec<u32> {
        let marker = self.state();
        let marker = marker.to_str().unwrap();
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| {
                let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let line = String::from_utf8_lossy(&line);
                line.contains("--reusable") && line.contains(marker) && alive(*pid)
            })
            .collect()
    }

    /// Tell `naosd` to end with `signal`, wait for it, and return what it
    /// logged.
    pub fn end(&mut self, signal: i32) -> (Option<i32>, String) {
        let child = self.child.take().expect("naosd is running");
        let pid = i32::try_from(child.id()).unwrap();
        // SAFETY: kill takes no pointers. The pid is a child of this
        // process that has not been waited for.
        unsafe { libc::kill(pid, signal) };
        let output = child.wait_with_output().unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    /// Every file under the manager's directories, as paths from them.
    pub fn files(&self) -> Vec<String> {
        fn walk(directory: &Path, base: &Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, base, found);
                }
                found.push(path.strip_prefix(base).unwrap().display().to_string());
            }
        }
        let mut found = Vec::new();
        walk(&self.base, &self.base, &mut found);
        found.sort();
        found
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.child.is_some() {
            self.end(libc::SIGTERM);
        }
        // Whatever a failed test left running.
        for pid in self.vmms() {
            // SAFETY: kill takes no pointers. The pid is of a VMM that
            // this test's manager started.
            unsafe { libc::kill(i32::try_from(pid).unwrap(), libc::SIGKILL) };
        }
        let _ = std::fs::remove_dir_all(&self.base);
    }
}
