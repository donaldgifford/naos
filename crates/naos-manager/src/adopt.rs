//! Finding a VM's VMM again when the manager starts.
//!
//! A VMM does not depend on the manager: it goes on when the manager
//! ends, however the manager ends. So a manager that starts looks for
//! the VMM of every VM whose record says it had one, and this is the
//! looking. What is done with what is found is the VM's task's
//! ([`crate::vm`]).
//!
//! A VMM is known by the id it was started with, which it says in `info`.
//! Its socket is in a directory that only the manager's user can enter,
//! so what answers there with the VM's id is the VM's VMM. The pid file
//! is for the VMM that does not answer: it cannot say who it is, and can
//! still be reported and signalled.

use std::path::Path;
use std::time::{Duration, Instant};

use naos_api::protocol::{self, Info, Request};

use crate::vmm::{self, PidFile, Process, Watch};

/// How long to leave a socket that did not answer before asking again.
const RETRY: Duration = Duration::from_millis(10);

/// What was found of a VM's VMM.
#[derive(Debug)]
pub enum Found {
    /// It answers, and says the VM's id.
    Adopted {
        /// Its process.
        process: Process,
        /// The connection on which it tells of its changes. `None` if it
        /// speaks a protocol this manager does not know, or would not be
        /// watched.
        watch: Option<Watch>,
        /// What it says of itself.
        info: Box<Info>,
    },
    /// Something answers on the VM's socket, and says this other id, or
    /// none.
    Another(Option<String>),
    /// It does not answer, and its process is running.
    Silent(Process),
    /// There is none.
    Gone,
}

/// Whether a VMM that says `info` speaks the protocol this manager does.
#[must_use]
pub const fn speaks_our_protocol(info: &Info) -> bool {
    info.protocol == protocol::VERSION
}

/// Look for the VMM of the VM `id`, whose socket is `socket` and whose
/// pid file is `pid_file`.
///
/// A VMM whose process is running is given until `limit` to answer: one
/// that was started a moment before the last manager was killed has not
/// made its socket yet.
pub async fn find(socket: &Path, pid_file: &Path, id: &str, limit: Duration) -> Found {
    let deadline = Instant::now() + limit;
    loop {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(RETRY);
        if let Ok(Some(info)) = vmm::ask(socket, Request::Info, left).await {
            return answered(socket, id, info).await;
        }
        // Nothing answered. Is there a process that should have?
        let named = PidFile::read(pid_file)
            .filter(|named| named.alive())
            .or_else(|| vmm::find_by_arguments(id, socket));
        let Some(named) = named else {
            return Found::Gone;
        };
        if Instant::now() >= deadline {
            return Process::adopt(named.pid, Some(named.started))
                .map_or(Found::Gone, Found::Silent);
        }
        tokio::time::sleep(RETRY).await;
    }
}

/// What to make of a VMM that answered `info` on the socket of the VM
/// `id`.
async fn answered(socket: &Path, id: &str, info: Info) -> Found {
    if info.id.as_deref() != Some(id) {
        return Found::Another(info.id);
    }
    // It answered a moment ago, so the pid it says is its own.
    let Ok(process) = Process::adopt(info.pid, None) else {
        return Found::Gone;
    };
    let watch = if speaks_our_protocol(&info) {
        Watch::open(socket).await.ok()
    } else {
        None
    };
    Found::Adopted {
        process,
        watch,
        info: Box::new(info),
    }
}
