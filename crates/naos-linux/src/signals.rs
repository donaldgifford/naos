//! `SIGTERM` and `SIGINT` as a request to end in good order.
//!
//! A service manager stops a process with `SIGTERM`, and Ctrl-C in a
//! terminal that is not in raw mode sends `SIGINT`. Left alone, either
//! kills naos where it stands: the terminal stays raw and the control
//! socket's file stays behind.
//!
//! So both are blocked in every thread, and one thread does nothing but
//! wait for them. When one arrives it writes the control loop's exit
//! eventfd, and the control loop ends the process the way it does for any
//! other reason. Nothing runs in a signal handler.

use std::io;
use std::mem::MaybeUninit;
use std::thread;

use anyhow::{Context, Result, ensure};
use vmm_sys_util::eventfd::EventFd;

/// The signals that ask naos to end.
const SIGNALS: [libc::c_int; 2] = [libc::SIGTERM, libc::SIGINT];

/// The set of [`SIGNALS`].
fn signal_set() -> libc::sigset_t {
    let mut set = MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: `sigemptyset` initializes the whole set through the pointer,
    // and `sigaddset` then changes a set that is initialized. Neither keeps
    // the pointer. Both fail only for a signal number that does not exist.
    unsafe {
        libc::sigemptyset(set.as_mut_ptr());
        for signal in SIGNALS {
            libc::sigaddset(set.as_mut_ptr(), signal);
        }
        set.assume_init()
    }
}

/// Block the signals in the calling thread, and in every thread it starts
/// from now on. Call it before any other thread exists.
pub fn block() -> Result<()> {
    let set = signal_set();
    // SAFETY: `set` is an initialized signal set, read during the call
    // only, and a null pointer for the old mask is allowed.
    let failed =
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut()) };
    ensure!(
        failed == 0,
        "Failed to block signals: {}",
        io::Error::from_raw_os_error(failed)
    );
    Ok(())
}

/// Start the thread that waits for the signals, which [`block`] must have
/// blocked, and writes `exit` when one arrives.
///
/// The thread is never joined: it ends with the process.
pub fn spawn(exit: EventFd) -> Result<()> {
    thread::Builder::new()
        .name("signals".to_owned())
        .spawn(move || {
            let set = signal_set();
            loop {
                let mut signal = 0;
                // SAFETY: `set` is an initialized signal set and `signal`
                // is a local the call writes the signal's number to.
                let failed = unsafe { libc::sigwait(&raw const set, &raw mut signal) };
                if failed == 0 {
                    // The write fails only when the counter is at its
                    // maximum, and then the exit is pending anyway.
                    let _ = exit.write(1);
                }
            }
        })
        .context("Failed to spawn the signal thread")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use vmm_sys_util::eventfd::EventFd;

    use super::{block, spawn};

    // A signal the signal thread takes becomes a write to the eventfd, and
    // the process lives.
    //
    // The test harness has threads that were started before the signals
    // were blocked here, and a signal sent to the process would go to one
    // of them and kill the test run. So this sends the signal to the signal
    // thread itself. That a signal sent to the whole process ends naos is
    // tested with a real naos, in `tests/control_e2e.rs`.
    #[test]
    fn a_signal_becomes_a_write_to_the_exit_eventfd() {
        // On a thread of its own, so that the block does not outlive the
        // test in a thread the harness reuses.
        std::thread::spawn(|| {
            block().unwrap();
            let exit = EventFd::new(libc::EFD_NONBLOCK).unwrap();
            spawn(exit.try_clone().unwrap()).unwrap();
            assert!(exit.read().is_err());

            let signals = signal_thread();
            for signal in [libc::SIGTERM, libc::SIGINT] {
                // SAFETY: `tgkill` takes three numbers and no pointers.
                let sent =
                    unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), signals, signal) };
                assert_eq!(sent, 0);
                let deadline = Instant::now() + Duration::from_secs(5);
                while exit.read().is_err() {
                    assert!(Instant::now() < deadline, "signal {signal} was not seen");
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        })
        .join()
        .unwrap();
    }

    /// The id of this process's thread called `signals`.
    fn signal_thread() -> libc::pid_t {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            for task in std::fs::read_dir("/proc/self/task").unwrap() {
                let task = task.unwrap().path();
                let name = std::fs::read_to_string(task.join("comm")).unwrap_or_default();
                if name.trim() == "signals" {
                    return task.file_name().unwrap().to_str().unwrap().parse().unwrap();
                }
            }
            assert!(Instant::now() < deadline, "no signal thread");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
