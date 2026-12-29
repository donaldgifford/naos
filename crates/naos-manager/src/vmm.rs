//! One VMM, from the manager's side: starting its process, and speaking
//! to it on its control socket.
//!
//! The socket speaks the line protocol of [`naos_api::protocol`]. A
//! request is a connection of its own: one line each way, with a time
//! limit, so that a VMM that has stopped answering cannot hold the manager
//! up. A [`Watch`] is the one connection that is kept: the VMM writes a
//! line to it at every change of what its `info` says.

use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use naos_api::protocol::{self, Info, Lines, Request, RequestLine, Response};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, AsyncWriteExt, Interest};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

use crate::net;

/// How long a VMM has to answer a request. Every request but `stop` and
/// `reboot` is answered as soon as it is read.
pub const ANSWER_LIMIT: Duration = Duration::from_secs(10);

/// A VMM's process.
///
/// It is held by a pidfd, which is what the manager watches and signals:
/// a pid names whatever process has the number now, and a pidfd names
/// the one it was opened for, for as long as it is held.
///
/// A VMM that this manager started is also its child, so the manager has
/// its exit status. One that was found running is nobody's child here,
/// and of that one it is only known that it has gone.
#[derive(Debug)]
pub struct Process {
    pid: u32,
    pidfd: AsyncFd<OwnedFd>,
    child: Option<Child>,
}

/// A pidfd for the process `pid`.
fn open_pidfd(pid: u32) -> Result<AsyncFd<OwnedFd>> {
    let failed = || format!("Failed to open a pidfd for the process {pid}");
    let number = libc::pid_t::try_from(pid).with_context(failed)?;
    // SAFETY: pidfd_open takes a pid and flags, and no pointer.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, number, 0) };
    if fd == -1 {
        return Err(io::Error::last_os_error()).with_context(failed);
    }
    let fd = i32::try_from(fd).with_context(failed)?;
    // SAFETY: the call succeeded, so `fd` is a descriptor that is open
    // and that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // A pidfd is readable when its process has ended.
    //
    // SAFETY: an `OwnedFd` is one open descriptor for as long as it
    // lives, and always gives that one. The `AsyncFd` owns it from here,
    // so it is open until the `AsyncFd` is dropped.
    unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
        .map_err(io::Error::from)
        .with_context(failed)
}

/// When the process `pid` was started, in clock ticks since the host
/// booted, if there is such a process and it has not ended.
///
/// It is what tells a process from a later one that was given the same
/// number.
#[must_use]
pub fn start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat_start_time(&stat)
}

/// The start time in the text of a `/proc/<pid>/stat`.
///
/// The second field is the program's name in brackets, and a name can
/// hold spaces and brackets. So the fields are counted from after the
/// last `)`: the state is the first, and the start time the twentieth.
fn stat_start_time(stat: &str) -> Option<u64> {
    let mut fields = stat.rsplit_once(')')?.1.split_ascii_whitespace();
    // One that has ended and has not been waited for is not running.
    if fields.next()? == "Z" {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

/// What `vmm.pid` holds: which process a VM's VMM is.
///
/// It is for the VMM that does not answer on its socket: that one cannot
/// say its pid, and can still be reported and signalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PidFile {
    /// The process's id.
    pub pid: u32,
    /// When it was started, as [`start_time`] gives it.
    pub started: u64,
}

impl PidFile {
    /// What to write for the process `pid`, if it is running.
    #[must_use]
    pub fn of(pid: u32) -> Option<Self> {
        start_time(pid).map(|started| Self { pid, started })
    }

    /// Write it to `path`.
    ///
    /// # Errors
    ///
    /// The file cannot be written.
    pub fn write(self, path: &Path) -> Result<()> {
        std::fs::write(path, format!("{} {}\n", self.pid, self.started))
            .with_context(|| format!("Failed to write {}", path.display()))
    }

    /// Read the one at `path`, if there is one and it is whole.
    #[must_use]
    pub fn read(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        let (pid, started) = text.trim_end().split_once(' ')?;
        Some(Self {
            pid: pid.parse().ok()?,
            started: started.parse().ok()?,
        })
    }

    /// Whether the process it names is still running: there is one with
    /// the number, and it was started when this one was.
    #[must_use]
    pub fn alive(self) -> bool {
        start_time(self.pid) == Some(self.started)
    }
}

/// The running process that was started as the VMM of the VM `id` with
/// its socket at `socket`, if there is one.
///
/// This is for the VMM that has neither answered nor been written to a
/// pid file: a manager that was killed between starting one and writing
/// its pid leaves such a process, and it is found by what it was started
/// with.
#[must_use]
pub fn find_by_arguments(id: &str, socket: &Path) -> Option<PidFile> {
    let socket = socket.as_os_str().as_encoded_bytes();
    std::fs::read_dir("/proc")
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .find(|pid| {
            let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let arguments: Vec<&[u8]> = line.split(|byte| *byte == 0).collect();
            let follows = |flag: &str, value: &[u8]| {
                arguments
                    .windows(2)
                    .any(|pair| pair[0] == flag.as_bytes() && pair[1] == value)
            };
            follows("--id", id.as_bytes()) && follows("--api-socket", socket)
        })
        .and_then(PidFile::of)
}

/// What a VMM is started with.
#[derive(Debug, Clone, Copy)]
pub struct Launch<'a> {
    /// The VMM's binary.
    pub vmm: &'a Path,
    /// The VM's id, which the VMM repeats in `info`.
    pub id: &'a str,
    /// The file that holds the VM's definition.
    pub definition: &'a Path,
    /// Where the VMM makes its control socket.
    pub socket: &'a Path,
    /// The file its stdout and stderr are appended to.
    pub log: &'a Path,
    /// Its working directory.
    pub directory: &'a Path,
}

/// The version of the capability system calls that has 64 bits of them,
/// in two parts: `_LINUX_CAPABILITY_VERSION_3`.
const CAPABILITY_VERSION: u32 = 0x2008_0522;

/// `struct __user_cap_header_struct`, from `linux/capability.h`.
#[repr(C)]
struct CapabilityHeader {
    version: u32,
    pid: libc::c_int,
}

/// `struct __user_cap_data_struct`: one half of a thread's capabilities.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapabilityData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// Take out of this thread what would give the program it runs next a
/// capability: the manager's are for making taps, and a VMM makes none.
///
/// A program is given capabilities by the ambient set and by the
/// inheritable set. The inheritable set is emptied, and the kernel then
/// empties the ambient set itself: a capability is ambient only while it
/// is inheritable. That is enough for a VMM that is not run by root.
///
/// One that is run by root has every capability its bounding set allows,
/// whatever it inherits, so `CAP_NET_ADMIN` is taken out of that set as
/// well. Taking it out needs `CAP_SETPCAP`. A manager that is not root
/// and lacks it loses nothing: its VMM is not root either. A manager that
/// is root and lacks it cannot keep the capability from its VMM, and
/// starts none. Root's VMM still holds every other capability root has:
/// the manager is not meant to be run as root.
///
/// Called between `fork` and `exec`: it makes system calls and nothing
/// else.
fn shed_capabilities() -> io::Result<()> {
    let capability = libc::c_ulong::from(net::CAP_NET_ADMIN);
    // SAFETY: this request of prctl takes numbers and no pointer, and
    // geteuid takes nothing.
    let (dropped, root) = unsafe {
        (
            libc::prctl(libc::PR_CAPBSET_DROP, capability, 0, 0, 0),
            libc::geteuid() == 0,
        )
    };
    if dropped == -1 && root {
        return Err(io::Error::last_os_error());
    }
    let mut header = CapabilityHeader {
        version: CAPABILITY_VERSION,
        pid: 0,
    };
    let mut data = [CapabilityData::default(); 2];
    // SAFETY: `header` and `data` are what version 3 of the call reads and
    // writes, a header and two halves, and both outlive the call.
    let got = unsafe { libc::syscall(libc::SYS_capget, &raw mut header, data.as_mut_ptr()) };
    if got == -1 {
        return Err(io::Error::last_os_error());
    }
    for half in &mut data {
        half.inheritable = 0;
    }
    // SAFETY: as above, and the kernel only reads them. Giving up
    // inheritable capabilities is always allowed.
    let set = unsafe { libc::syscall(libc::SYS_capset, &raw mut header, data.as_ptr()) };
    if set == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Process {
    /// Start a VMM.
    ///
    /// It is started with its definition and `--reusable`: it boots the
    /// guest at once, and boots it again if the guest resets, whether or
    /// not a manager is there. It is in a session of its own, with stdin
    /// from `/dev/null`, so that nothing sent to the manager's terminal or
    /// session reaches it. And it holds none of the manager's
    /// capabilities.
    ///
    /// # Errors
    ///
    /// The log cannot be opened or the binary cannot be run.
    pub fn spawn(launch: Launch<'_>) -> Result<Self> {
        let log = OpenOptions::new()
            .append(true)
            .create(true)
            .open(launch.log)
            .with_context(|| format!("Failed to open {}", launch.log.display()))?;
        let errors = log.try_clone().context("Failed to open the VMM's log")?;
        let mut command = Command::new(launch.vmm);
        command
            .arg("--reusable")
            .args(["--id", launch.id])
            .arg("--config")
            .arg(launch.definition)
            .arg("--api-socket")
            .arg(launch.socket)
            .current_dir(launch.directory)
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(errors)
            // A VMM outlives the handle the manager has on it.
            .kill_on_drop(false);
        // SAFETY: the closure runs in the child between fork and exec,
        // where only async-signal-safe functions may be called. `setsid`
        // is one, and `shed_capabilities` makes system calls and nothing
        // else. The closure takes no lock and allocates nothing.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                shed_capabilities()
            });
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("Failed to run the VMM {}", launch.vmm.display()))?;
        let opened = child
            .id()
            .context("The VMM ended as it was started")
            .and_then(|pid| Ok((pid, open_pidfd(pid)?)));
        match opened {
            Ok((pid, pidfd)) => Ok(Self {
                pid,
                pidfd,
                child: Some(child),
            }),
            Err(error) => {
                // It cannot be watched, so it is not left running.
                let _ = child.start_kill();
                Err(error)
            }
        }
    }

    /// Take hold of a VMM that is already running and is not this
    /// manager's child: the process `pid`, and with `started` only if it
    /// was started then.
    ///
    /// # Errors
    ///
    /// There is no such process.
    pub fn adopt(pid: u32, started: Option<u64>) -> Result<Self> {
        let pidfd = open_pidfd(pid)?;
        // Asked after the pidfd is held: from here on the number cannot
        // come to mean another process.
        let now = start_time(pid);
        if now.is_none() || started.is_some_and(|started| now != Some(started)) {
            bail!("The process {pid} is not the VMM that was started");
        }
        Ok(Self {
            pid,
            pidfd,
            child: None,
        })
    }

    /// The process's id.
    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    /// Wait for the process to end, and return how it ended if this
    /// manager started it. Of one that was adopted it is only known that
    /// it has gone.
    ///
    /// Waiting can be given up and taken up again without losing the end.
    ///
    /// # Errors
    ///
    /// The process cannot be waited for.
    pub async fn wait(&mut self) -> Result<Option<ExitStatus>> {
        // The guard is not kept: the descriptor stays readable for good.
        drop(
            self.pidfd
                .readable()
                .await
                .context("Failed to wait for the VMM")?,
        );
        match &mut self.child {
            Some(child) => child
                .wait()
                .await
                .map(Some)
                .context("Failed to wait for the VMM"),
            None => Ok(None),
        }
    }

    /// Send the process a signal. One that has already ended is not an
    /// error.
    pub fn signal(&self, signal: libc::c_int) {
        let no_info = std::ptr::null::<libc::siginfo_t>();
        // SAFETY: the descriptor is a pidfd that this holds open. A null
        // pointer for the signal's information is allowed, and means the
        // information `kill` would give.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd.as_raw_fd(),
                signal,
                no_info,
                0,
            );
        }
    }

    /// End the process where it stands, and wait for it, so that none is
    /// left behind.
    pub async fn kill(&mut self) {
        self.signal(libc::SIGKILL);
        let _ = self.wait().await;
    }
}

/// Send one request to the VMM on `socket` and return its answer.
///
/// # Errors
///
/// The socket cannot be reached, the VMM does not answer within `limit`,
/// or it refuses the request. A refusal's error is the VMM's reason.
pub async fn ask(socket: &Path, request: Request, limit: Duration) -> Result<Option<Info>> {
    let shown = socket.display();
    let asked = async {
        let mut stream = UnixStream::connect(socket)
            .await
            .with_context(|| format!("Failed to connect to the VMM at {shown}"))?;
        let line = protocol::request_line(&RequestLine {
            request,
            config: None,
        });
        stream
            .write_all(&line)
            .await
            .with_context(|| format!("Failed to send a request to the VMM at {shown}"))?;
        let answer = read_line(&mut stream, &mut Lines::default())
            .await?
            .with_context(|| format!("The VMM at {shown} closed the connection unanswered"))?;
        match answer {
            Response::Ok(info) => Ok(info),
            Response::Error(why) => Err(anyhow!(why)),
        }
    };
    match tokio::time::timeout(limit, asked).await {
        Ok(answer) => answer,
        Err(_) => bail!("The VMM at {shown} did not answer within {limit:?}"),
    }
}

/// The next line from a VMM, or `None` when it has closed the connection.
///
/// Giving this up part of the way loses nothing: what has been read is in
/// `lines`.
async fn read_line(stream: &mut UnixStream, lines: &mut Lines) -> Result<Option<Response>> {
    loop {
        match lines.next_line() {
            Ok(Some(line)) => {
                return serde_json::from_slice(&line)
                    .map(Some)
                    .context("The VMM sent a line that is not an answer");
            }
            Ok(None) => {}
            Err(protocol::TooLong) => bail!("The VMM sent a line that is too long"),
        }
        let mut buffer = [0_u8; 4096];
        let read = stream
            .read(&mut buffer)
            .await
            .context("Failed to read from the VMM")?;
        if read == 0 {
            return Ok(None);
        }
        lines.push(&buffer[..read]);
    }
}

/// A connection on which a VMM tells of every change.
#[derive(Debug)]
pub struct Watch {
    stream: UnixStream,
    lines: Lines,
}

impl Watch {
    /// Connect to the VMM on `socket` and ask to be told. The first thing
    /// [`Watch::next`] gives is what `info` says now.
    ///
    /// # Errors
    ///
    /// The socket cannot be reached.
    pub async fn open(socket: &Path) -> io::Result<Self> {
        let mut stream = UnixStream::connect(socket).await?;
        let line = protocol::request_line(&RequestLine {
            request: Request::Watch,
            config: None,
        });
        stream.write_all(&line).await?;
        Ok(Self {
            stream,
            lines: Lines::default(),
        })
    }

    /// The next thing the VMM says: what `info` says, at the first call
    /// and then after each change. `None` when the VMM has closed the
    /// connection.
    ///
    /// Giving this up and calling it again loses nothing.
    ///
    /// # Errors
    ///
    /// The connection failed, or what came is not what a VMM says.
    pub async fn next(&mut self) -> Result<Option<Info>> {
        match read_line(&mut self.stream, &mut self.lines).await? {
            None => Ok(None),
            Some(Response::Ok(Some(info))) => Ok(Some(info)),
            Some(Response::Ok(None)) => bail!("The VMM told of a change and did not say what"),
            Some(Response::Error(why)) => bail!("The VMM stopped telling: {why}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PidFile, find_by_arguments, start_time, stat_start_time};

    // The fields of a stat line are counted from after the last bracket,
    // because the program's name, which is in brackets, can hold spaces
    // and brackets of its own.
    #[test]
    fn the_start_time_is_counted_from_after_the_name() {
        let rest = "S 1 2 3 0 -1 4194560 100 0 0 0 5 6 0 0 20 0 1 0 8675309 1000 200";
        for name in [
            "naos-linux",
            "a b",
            "a) S 1 (b",
            ") 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 (",
        ] {
            let stat = format!("4242 ({name}) {rest}");
            assert_eq!(stat_start_time(&stat), Some(8_675_309), "{name}");
        }
        // One that has ended and has not been waited for is not running.
        let zombie = format!("4242 (naos-linux) {}", rest.replacen('S', "Z", 1));
        assert_eq!(stat_start_time(&zombie), None);
        // What is not a stat line has no start time.
        for not in ["", "4242 naos-linux S 1", "4242 (naos-linux) S 1 2"] {
            assert_eq!(stat_start_time(not), None, "{not:?}");
        }
    }

    #[test]
    fn a_pid_file_names_one_process_and_not_a_later_one() {
        let own = std::process::id();
        let named = PidFile::of(own).unwrap();
        assert_eq!((named.pid, Some(named.started)), (own, start_time(own)));
        assert!(named.alive());
        let later = PidFile {
            started: named.started + 1,
            ..named
        };
        assert!(!later.alive());

        let path = std::env::temp_dir().join(format!("naos-pid-{own}"));
        named.write(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{own} {}\n", named.started)
        );
        assert_eq!(PidFile::read(&path), Some(named));
        // One that is cut off, or is not one, is none.
        for not in ["", "4242", "4242 ", "x 1\n", "4242 1 2\n", "-1 5\n"] {
            std::fs::write(&path, not).unwrap();
            assert_eq!(PidFile::read(&path), None, "{not:?}");
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(PidFile::read(&path), None);
        // No process has the number 0 for anyone to ask about.
        assert_eq!(PidFile::of(0), None);
    }

    #[test]
    fn no_process_is_found_for_arguments_none_was_started_with() {
        let socket = std::path::Path::new("/nonexistent/vmm.sock");
        assert_eq!(find_by_arguments("no-such-id", socket), None);
    }
}
