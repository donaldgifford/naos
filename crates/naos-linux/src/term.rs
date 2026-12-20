// term.rs
//
// Raw terminal mode for the host's stdin.
//
// A terminal normally hands a program whole lines, echoes what is typed, and
// turns Ctrl-C into a signal. A guest shell needs none of that: it wants each
// key as it is pressed, and does its own echo and line editing. Raw mode turns
// the host's handling off, so that keys reach the guest untouched. Ctrl-C then
// goes to the guest too, which is why naos has its own way out: Ctrl-a x, in
// `stdin.rs`.
//
// The terminal's settings belong to the terminal, not to this process, so they
// outlive it. `RawTermGuard` puts them back when it is dropped.

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::RawFd;

/// Puts a terminal into raw mode, and restores its settings when dropped.
///
/// Drop runs when the owner returns, returns an error, or unwinds from a
/// panic. It does not run when a signal kills the process: after `pkill`, the
/// terminal stays raw and needs `reset`.
pub struct RawTermGuard {
    /// The terminal and its original settings. `None` when the fd is not a
    /// terminal, and then the guard does nothing.
    saved: Option<(RawFd, libc::termios)>,
}

impl RawTermGuard {
    /// Switch `fd` to raw mode if it is a terminal.
    ///
    /// A pipe or a file has no terminal settings, so the guard is inert for
    /// one. That is what lets tests and scripts feed input through a pipe.
    pub fn new(fd: RawFd) -> io::Result<Self> {
        let Some(original) = termios(fd) else {
            return Ok(Self { saved: None });
        };
        let mut raw = original;
        // SAFETY: `raw` is a valid termios, and cfmakeraw only changes fields
        // of the struct it is given.
        unsafe { libc::cfmakeraw(&raw mut raw) };
        // SAFETY: `raw` is a valid termios that outlives the call. An fd that
        // is not open makes the call fail; it has no other effect.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw const raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            saved: Some((fd, original)),
        })
    }
}

impl Drop for RawTermGuard {
    fn drop(&mut self) {
        if let Some((fd, original)) = &self.saved {
            // Nothing useful can be done if this fails: the terminal is gone.
            // SAFETY: `original` is a valid termios, read from this same fd.
            let _ = unsafe { libc::tcsetattr(*fd, libc::TCSANOW, original) };
        }
    }
}

/// The terminal settings of `fd`, or `None` if it is not a terminal.
fn termios(fd: RawFd) -> Option<libc::termios> {
    let mut termios = MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr writes a whole termios through the pointer when it
    // returns 0, and fails with ENOTTY, writing nothing, when `fd` is not a
    // terminal.
    if unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: tcgetattr returned 0, so it initialized the struct.
    Some(unsafe { termios.assume_init() })
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::ptr;

    use super::{RawTermGuard, termios};

    /// The flags that make a terminal "cooked": line input, echo, signals.
    const COOKED: libc::tcflag_t = libc::ICANON | libc::ECHO | libc::ISIG;

    /// A new pseudo-terminal: (the controlling side, the terminal side).
    fn pty() -> (OwnedFd, OwnedFd) {
        let (mut controller, mut terminal) = (0, 0);
        // SAFETY: openpty writes one fd through each of the first two
        // pointers. The other three are optional and may be null.
        let rc = unsafe {
            libc::openpty(
                &raw mut controller,
                &raw mut terminal,
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
            )
        };
        assert_eq!(rc, 0, "openpty failed");
        // SAFETY: openpty succeeded, so both are open fds that nothing else
        // owns.
        unsafe {
            (
                OwnedFd::from_raw_fd(controller),
                OwnedFd::from_raw_fd(terminal),
            )
        }
    }

    /// Every field of a termios that `RawTermGuard` could change.
    fn fields(t: &libc::termios) -> impl PartialEq + std::fmt::Debug + use<> {
        (t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag, t.c_cc)
    }

    #[test]
    fn a_terminal_is_raw_while_the_guard_lives_and_restored_after() {
        let (_controller, terminal) = pty();
        let fd = terminal.as_raw_fd();
        let before = termios(fd).unwrap();
        // A new pty starts cooked, or this test would prove nothing.
        assert_eq!(before.c_lflag & COOKED, COOKED);

        let guard = RawTermGuard::new(fd).unwrap();
        let during = termios(fd).unwrap();
        assert_eq!(during.c_lflag & COOKED, 0);
        // Output processing is off too: the guest sends its own "\r\n".
        assert_eq!(during.c_oflag & libc::OPOST, 0);

        drop(guard);
        assert_eq!(fields(&termios(fd).unwrap()), fields(&before));
    }

    #[test]
    fn the_terminal_is_restored_when_the_owner_panics() {
        let (_controller, terminal) = pty();
        let fd = terminal.as_raw_fd();
        let before = termios(fd).unwrap();

        let panicked = std::thread::spawn(move || {
            let _guard = RawTermGuard::new(fd).unwrap();
            panic!("the VM went wrong");
        });
        assert!(panicked.join().is_err());
        assert_eq!(fields(&termios(fd).unwrap()), fields(&before));
    }

    #[test]
    fn the_guard_does_nothing_for_a_file_that_is_not_a_terminal() {
        let file = File::open("/dev/null").unwrap();
        assert!(termios(file.as_raw_fd()).is_none());
        let guard = RawTermGuard::new(file.as_raw_fd()).unwrap();
        assert!(guard.saved.is_none());
    }
}
