//! What the manager's test files share: a stand-in for a VMM, and where
//! the real one and its guest images are.

#![allow(
    dead_code,
    reason = "each test file is a crate of its own and uses its own part"
)]

use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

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
    "#!/bin/sh\necho \"$@\" > vmm.args\necho $$ > vmm.pid\nexec sleep 600\n";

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
            pid_file: vm_dir.join("vmm.pid"),
            done: AtomicBool::new(false),
        });
        let serving = Arc::clone(&inner);
        let thread = thread::spawn(move || serving.listen());
        Self {
            inner,
            thread: Some(thread),
        }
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

    /// The pid of the process the manager started, once it has written
    /// it.
    pub fn pid(&self) -> Option<u32> {
        self.inner.pid()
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
        let info = {
            let mut info = self.info.lock().unwrap();
            info.state = state;
            info.error = error.map(str::to_owned);
            info.status = if error.is_some() {
                Status::Error
            } else {
                Status::None
            };
            info.clone()
        };
        let line = protocol::line(&Response::Ok(Some(info)));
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
                (_, Request::Info) => Response::Ok(Some(self.info.lock().unwrap().clone())),
                (_, Request::Watch) => {
                    // Under the lock, so that no change is told between
                    // the first line and being among the watchers.
                    let mut watchers = self.watchers.lock().unwrap();
                    let first = Response::Ok(Some(self.info.lock().unwrap().clone()));
                    if answers.write_all(&protocol::line(&first)).is_ok() {
                        watchers.push(answers.try_clone().unwrap());
                    }
                    continue;
                }
                (Mode::Refusing(why), _) => Response::Error(why),
                (Mode::Answering, Request::Pause) => {
                    self.tell(State::Paused, None);
                    Response::Ok(None)
                }
                (Mode::Answering, Request::Resume) => {
                    self.tell(State::Running, None);
                    Response::Ok(None)
                }
                (Mode::Answering, Request::Reboot) => {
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
                (Mode::Answering, _) => Response::Error("the stand-in does not do that".to_owned()),
            };
            if answers.write_all(&protocol::line(&response)).is_err() {
                return;
            }
        }
    }
}
