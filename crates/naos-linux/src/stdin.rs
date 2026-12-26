// stdin.rs
//
// Host stdin to the guest's serial port.
//
// `StdinSubscriber` runs on the event-loop thread. When stdin has bytes, it
// reads them, takes out the escape sequence, and hands the rest to the UART's
// receive FIFO, from where the guest reads them.
//
// The escape sequence is how a user leaves. The terminal is in raw mode (see
// `term.rs`), so Ctrl-C goes to the guest like any other key. Ctrl-a is the
// escape key, as in QEMU:
//
//   Ctrl-a x        stop the VM
//   Ctrl-a Ctrl-a   send one Ctrl-a to the guest
//   Ctrl-a <other>  send both keys to the guest
//
// The FIFO holds 64 bytes, and a paste is larger. Rather than drop input, the
// subscriber stops watching stdin while the FIFO is nearly full, and starts
// again when the guest has emptied it. The cost: if the guest never reads its
// input, stdin is never read again, and Ctrl-a x stops working once about 60
// keys have been typed at it.

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, Mutex};

use event_manager::{EventOps, EventSet, Events, MutEventSubscriber};
use vmm_sys_util::eventfd::EventFd;

use crate::serial::{self, SerialDevice};

/// The escape key: Ctrl-a.
const ESCAPE: u8 = 0x01;
/// The key that stops the VM after the escape key.
const QUIT: u8 = b'x';

/// Finds the escape sequence in the input.
#[derive(Default)]
struct Escape {
    /// The last byte seen was the escape key, and it has not been acted on.
    pending: bool,
}

impl Escape {
    /// Copy `input` to `out` without the escape sequences.
    ///
    /// Returns true if the user asked to quit. `out` grows by at most one
    /// byte more than `input` is long: the extra one is an escape key held
    /// back from an earlier call.
    fn filter(&mut self, input: &[u8], out: &mut Vec<u8>) -> bool {
        for &byte in input {
            if !self.pending {
                if byte == ESCAPE {
                    self.pending = true;
                } else {
                    out.push(byte);
                }
                continue;
            }
            self.pending = false;
            match byte {
                QUIT => return true,
                ESCAPE => out.push(ESCAPE),
                other => out.extend([ESCAPE, other]),
            }
        }
        false
    }
}

/// Whether the subscriber is reading its input.
#[derive(Debug, PartialEq)]
enum Input {
    /// Registered with epoll.
    Watching,
    /// Not registered, until the guest empties the receive FIFO.
    Paused,
    /// At end of file, or not something epoll can watch. Never read again.
    Closed,
}

/// Forwards bytes from a file descriptor to the guest's serial port.
pub struct StdinSubscriber {
    input: RawFd,
    state: Input,
    escape: Escape,
    serial: Arc<Mutex<SerialDevice>>,
    /// Written by the serial device when the guest empties the receive FIFO.
    rx_empty: EventFd,
    /// Written here to stop the VM.
    exit_evt: EventFd,
}

impl StdinSubscriber {
    /// Forward `input` to `serial`, and write `exit_evt` on Ctrl-a x.
    ///
    /// `input` is only borrowed: it must stay open for as long as the
    /// subscriber is in use, and is not closed by it. In naos it is stdin.
    pub fn new(
        input: RawFd,
        serial: Arc<Mutex<SerialDevice>>,
        exit_evt: EventFd,
    ) -> io::Result<Self> {
        let rx_empty = serial::rx_empty_event(&serial::lock(&serial))?;
        Ok(Self {
            input,
            state: Input::Closed,
            escape: Escape::default(),
            serial,
            rx_empty,
            exit_evt,
        })
    }

    /// Read what fits in the receive FIFO and give it to the guest.
    fn forward(&mut self, ops: &mut EventOps) {
        // One byte of room is kept back for the escape filter, which can
        // emit one byte more than it is given.
        let room = serial::rx_capacity(&serial::lock(&self.serial)).saturating_sub(1);
        if room == 0 {
            self.stop_watching(ops, Input::Paused);
            return;
        }

        // The lock is not held across the read. Only this thread adds input,
        // so the room cannot shrink in the meantime.
        let mut buf = [0_u8; 64];
        let read = match read_fd(self.input, &mut buf[..room.min(64)]) {
            // End of file: a closed pipe, or Ctrl-d on a cooked terminal.
            Ok(0) => {
                self.stop_watching(ops, Input::Closed);
                return;
            }
            Ok(read) => read,
            // A signal arrived first. epoll reports the fd again.
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return,
            Err(_) => {
                self.stop_watching(ops, Input::Closed);
                return;
            }
        };

        let mut bytes = Vec::with_capacity(read + 1);
        let quit = self.escape.filter(&buf[..read], &mut bytes);
        serial::enqueue(&mut serial::lock(&self.serial), &bytes);
        if quit {
            // The write fails only when the counter is at its maximum, and
            // then the eventfd is readable anyway.
            let _ = self.exit_evt.write(1);
        }
    }

    fn stop_watching(&mut self, ops: &mut EventOps, state: Input) {
        // If the removal fails, epoll keeps reporting the fd, and `process`
        // ignores it because of the state.
        let _ = ops.remove(Events::new(&self.input, EventSet::IN));
        self.state = state;
    }

    fn watch(&mut self, ops: &mut EventOps) {
        // epoll cannot watch a regular file or /dev/null, and refuses with
        // EPERM. Tests and scripts start naos with stdin set to one of those,
        // and the guest then simply gets no input.
        self.state = match ops.add(Events::new(&self.input, EventSet::IN)) {
            Ok(()) => Input::Watching,
            Err(_) => Input::Closed,
        };
    }
}

impl MutEventSubscriber for StdinSubscriber {
    fn process(&mut self, events: Events, ops: &mut EventOps) {
        if events.fd() == self.rx_empty.as_raw_fd() {
            // Drain the counter so the fd does not stay readable.
            let _ = self.rx_empty.read();
            if self.state == Input::Paused {
                self.watch(ops);
            }
        } else if self.state == Input::Watching {
            // Any event on the input is handled by reading it, including a
            // hang-up: the read then reports the end of file.
            self.forward(ops);
        }
    }

    fn init(&mut self, ops: &mut EventOps) {
        // `init` cannot return an error. Without this registration a pause
        // would never end, so there is nothing sensible to continue with.
        ops.add(Events::new(&self.rx_empty, EventSet::IN))
            .expect("failed to register the serial rx_empty eventfd with epoll");
        self.watch(ops);
    }
}

/// `read(2)` on a raw fd.
///
/// Not `std::io::stdin()`: that reads ahead into its own buffer, and bytes
/// sitting there are invisible to epoll.
fn read_fd(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `buf` is valid for writes of `buf.len()` bytes, and read writes
    // at most that many. An fd that is not open makes the call fail.
    let read = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    usize::try_from(read).map_err(|_| io::Error::last_os_error())
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{PipeReader, PipeWriter, Write};
    use std::os::fd::AsRawFd;
    use std::sync::{Arc, Mutex};

    use event_manager::{EventManager, SubscriberOps};
    use vmm_sys_util::eventfd::EventFd;

    use super::{ESCAPE, Escape, Input, StdinSubscriber};
    use crate::serial::{self, COM1_PORT_BASE, SerialDevice};

    /// Run `chunks` through one filter: (the bytes forwarded, whether it quit).
    fn filter(chunks: &[&[u8]]) -> (Vec<u8>, bool) {
        let mut escape = Escape::default();
        let mut out = Vec::new();
        let quit = chunks.iter().any(|chunk| escape.filter(chunk, &mut out));
        (out, quit)
    }

    #[test]
    fn plain_bytes_pass_through() {
        assert_eq!(filter(&[b"ls -l\n"]), (b"ls -l\n".to_vec(), false));
        // `x` alone is an ordinary key.
        assert_eq!(filter(&[b"x"]), (b"x".to_vec(), false));
    }

    #[test]
    fn escape_then_x_quits_and_forwards_neither() {
        assert_eq!(filter(&[&[b'a', ESCAPE, b'x']]), (b"a".to_vec(), true));
    }

    #[test]
    fn nothing_after_a_quit_is_forwarded() {
        assert_eq!(filter(&[&[ESCAPE, b'x', b'b']]), (Vec::new(), true));
    }

    #[test]
    fn escape_twice_forwards_one_escape() {
        assert_eq!(filter(&[&[ESCAPE, ESCAPE]]), (vec![ESCAPE], false));
        // The pair is used up: the `x` after it is an ordinary key.
        assert_eq!(
            filter(&[&[ESCAPE, ESCAPE, b'x']]),
            (vec![ESCAPE, b'x'], false)
        );
    }

    #[test]
    fn escape_then_another_key_forwards_both() {
        assert_eq!(filter(&[&[ESCAPE, b'k']]), (vec![ESCAPE, b'k'], false));
    }

    #[test]
    fn the_escape_key_is_remembered_between_reads() {
        // A person types the two keys apart, so they arrive in two reads.
        assert_eq!(filter(&[&[ESCAPE], b"x"]), (Vec::new(), true));
        assert_eq!(filter(&[&[ESCAPE], b"k"]), (vec![ESCAPE, b'k'], false));
    }

    /// A subscriber reading from a pipe, on an event manager of its own.
    struct Harness {
        manager: EventManager<Arc<Mutex<StdinSubscriber>>>,
        subscriber: Arc<Mutex<StdinSubscriber>>,
        serial: Arc<Mutex<SerialDevice>>,
        exit_evt: EventFd,
        /// The writing end. `None` once closed.
        keyboard: Option<PipeWriter>,
        /// Keeps the reading end open: the subscriber only borrows it.
        _input: PipeReader,
    }

    impl Harness {
        fn new() -> Self {
            let (input, keyboard) = std::io::pipe().unwrap();
            let serial = Arc::new(Mutex::new(
                serial::create(Box::new(std::io::stdout())).unwrap(),
            ));
            let exit_evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
            let subscriber = Arc::new(Mutex::new(
                StdinSubscriber::new(
                    input.as_raw_fd(),
                    Arc::clone(&serial),
                    exit_evt.try_clone().unwrap(),
                )
                .unwrap(),
            ));
            let mut manager = EventManager::new().unwrap();
            manager.add_subscriber(Arc::clone(&subscriber));
            Self {
                manager,
                subscriber,
                serial,
                exit_evt,
                keyboard: Some(keyboard),
                _input: input,
            }
        }

        fn type_keys(&mut self, keys: &[u8]) {
            self.keyboard.as_mut().unwrap().write_all(keys).unwrap();
        }

        /// Dispatch whatever is ready now, until nothing is.
        fn settle(&mut self) {
            while self.manager.run_with_timeout(0).unwrap() > 0 {}
        }

        fn state(&self) -> Input {
            let subscriber = self.subscriber.lock().unwrap();
            match subscriber.state {
                Input::Watching => Input::Watching,
                Input::Paused => Input::Paused,
                Input::Closed => Input::Closed,
            }
        }

        /// Everything the guest can read from the UART right now.
        fn guest_reads_all(&self) -> Vec<u8> {
            let mut serial = serial::lock(&self.serial);
            let waiting = 64 - serial::rx_capacity(&serial);
            (0..waiting)
                .map(|_| {
                    let mut data = [0_u8; 1];
                    serial::handle_read(&mut serial, COM1_PORT_BASE, &mut data);
                    data[0]
                })
                .collect()
        }
    }

    #[test]
    fn typed_keys_reach_the_guest() {
        let mut harness = Harness::new();
        harness.type_keys(b"uname\n");
        harness.settle();
        assert_eq!(harness.guest_reads_all(), b"uname\n");
        assert!(harness.exit_evt.read().is_err());
    }

    #[test]
    fn ctrl_a_x_writes_exit_evt() {
        let mut harness = Harness::new();
        harness.type_keys(&[b'q', ESCAPE]);
        harness.settle();
        assert!(harness.exit_evt.read().is_err());
        harness.type_keys(b"x");
        harness.settle();
        assert_eq!(harness.exit_evt.read().unwrap(), 1);
        assert_eq!(harness.guest_reads_all(), b"q");
    }

    #[test]
    fn a_paste_larger_than_the_fifo_arrives_whole_and_in_order() {
        let mut harness = Harness::new();
        let paste: Vec<u8> = (0..1000_u32).map(|i| b'a' + (i % 26) as u8).collect();
        harness.type_keys(&paste);

        harness.settle();
        // The FIFO is full, so the rest waits in the pipe.
        assert_eq!(harness.state(), Input::Paused);

        let mut received = Vec::new();
        while received.len() < paste.len() {
            let read = harness.guest_reads_all();
            assert!(!read.is_empty(), "stalled after {} bytes", received.len());
            received.extend(read);
            harness.settle();
        }
        assert_eq!(received, paste);
        assert_eq!(harness.state(), Input::Watching);
    }

    #[test]
    fn end_of_input_stops_the_reading_and_nothing_else() {
        let mut harness = Harness::new();
        harness.type_keys(b"bye");
        harness.keyboard = None;
        harness.settle();
        assert_eq!(harness.guest_reads_all(), b"bye");
        assert_eq!(harness.state(), Input::Closed);
        // The end of input is not a request to stop the VM.
        assert!(harness.exit_evt.read().is_err());
        // The guest emptying the FIFO does not start the reading again.
        harness.settle();
        assert_eq!(harness.state(), Input::Closed);
    }

    #[test]
    fn an_input_that_epoll_cannot_watch_is_ignored() {
        // What stdin is under `cargo nextest` and in most scripts.
        let null = File::open("/dev/null").unwrap();
        let serial = Arc::new(Mutex::new(
            serial::create(Box::new(std::io::stdout())).unwrap(),
        ));
        let exit_evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let subscriber = Arc::new(Mutex::new(
            StdinSubscriber::new(null.as_raw_fd(), serial, exit_evt).unwrap(),
        ));
        let mut manager: EventManager<Arc<Mutex<StdinSubscriber>>> = EventManager::new().unwrap();
        manager.add_subscriber(Arc::clone(&subscriber));
        assert_eq!(manager.run_with_timeout(0).unwrap(), 0);
        assert_eq!(subscriber.lock().unwrap().state, Input::Closed);
    }
}
