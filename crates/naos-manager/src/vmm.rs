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
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use naos_api::protocol::{self, Info, Lines, Request, RequestLine, Response};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

/// How long a VMM has to answer a request. Every request but `stop` and
/// `reboot` is answered as soon as it is read.
pub const ANSWER_LIMIT: Duration = Duration::from_secs(10);

/// A VMM's process.
///
/// It is the manager's child, so the manager has its exit status. Nothing
/// else in the manager names the type underneath: a VMM that was found
/// running, and is nobody's child, will be one of these too.
#[derive(Debug)]
pub struct Process {
    child: Child,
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

impl Process {
    /// Start a VMM.
    ///
    /// It is started with its definition and `--reusable`: it boots the
    /// guest at once, and boots it again if the guest resets, whether or
    /// not a manager is there. It is in a session of its own, with stdin
    /// from `/dev/null`, so that nothing sent to the manager's terminal or
    /// session reaches it.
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
        // is one, and the closure does nothing else: it takes no lock and
        // allocates nothing.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command
            .spawn()
            .with_context(|| format!("Failed to run the VMM {}", launch.vmm.display()))?;
        Ok(Self { child })
    }

    /// The process's id, until it has been waited for.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Wait for the process to end. Waiting can be given up and taken up
    /// again without losing the end.
    ///
    /// # Errors
    ///
    /// The process cannot be waited for.
    pub async fn wait(&mut self) -> Result<ExitStatus> {
        self.child
            .wait()
            .await
            .context("Failed to wait for the VMM")
    }

    /// End the process where it stands, and wait for it, so that none is
    /// left behind.
    pub async fn kill(&mut self) {
        // The error is that it has already ended.
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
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
