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
//!
//! That asks, and asking can go unanswered: the control thread may be
//! waiting for a vCPU thread that is itself stuck writing the guest's
//! output to a pipe nobody reads. So a second signal is not an asking. It
//! kills naos where it stands, as the first would have without any of this.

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
            let mut asked = false;
            loop {
                let mut signal = 0;
                // SAFETY: `set` is an initialized signal set and `signal`
                // is a local the call writes the signal's number to.
                let failed = unsafe { libc::sigwait(&raw const set, &raw mut signal) };
                if failed != 0 {
                    continue;
                }
                if asked {
                    die_of(signal);
                }
                asked = true;
                // The write fails only when the counter is at its
                // maximum, and then the exit is pending anyway.
                let _ = exit.write(1);
            }
        })
        .context("Failed to spawn the signal thread")?;
    Ok(())
}

/// End the process the way `signal` would have, had it not been blocked:
/// at once, with nothing put back, and with a status that says which signal
/// it was.
fn die_of(signal: libc::c_int) -> ! {
    let mut only = MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: `sigemptyset` initializes the set that `sigaddset` and
    // `pthread_sigmask` then read, and none of them keeps the pointer.
    // Nothing has changed the signal's action from the default, which is to
    // end the process, so raising it once this thread no longer blocks it
    // does not return.
    unsafe {
        libc::sigemptyset(only.as_mut_ptr());
        libc::sigaddset(only.as_mut_ptr(), signal);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, only.as_ptr(), std::ptr::null_mut());
        libc::raise(signal);
    }
    // Not reached, unless the signal's action was changed after all.
    std::process::abort()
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

            // One signal only: a second would end the test run, as it is
            // meant to end naos. That is tested with a real naos.
            let signals = signal_thread();
            // SAFETY: `tgkill` takes three numbers and no pointers.
            let sent =
                unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), signals, libc::SIGINT) };
            assert_eq!(sent, 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            while exit.read().is_err() {
                assert!(Instant::now() < deadline, "the signal was not seen");
                std::thread::sleep(Duration::from_millis(1));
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
