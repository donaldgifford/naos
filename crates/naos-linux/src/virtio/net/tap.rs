// tap.rs
//
// The host end of the guest's network card: a tap device.
//
// A tap is a network interface with no hardware behind it. The host kernel
// treats it as an Ethernet card. Whatever the host sends out through it
// can be read, a frame at a time, from a file descriptor, and whatever is
// written to that descriptor arrives at the host as if the card had
// received it. naos holds the descriptor: a frame the guest transmits is
// written to it, and a frame read from it is one for the guest.
//
// naos attaches to a tap that already exists and never makes one. Making
// one, and giving it an address, needs a privilege (`CAP_NET_ADMIN`) that
// naos should not hold. `just net-up` does both, and makes the tap the
// property of the user who ran it, who can then attach with no privilege.

use anyhow::{Context, Result, bail, ensure};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use super::Backend;

/// The device that hands out tap descriptors.
const TUN_DEVICE: &str = "/dev/net/tun";

/// Whether this network namespace has an interface called `name`.
fn interface_exists(name: &str) -> bool {
    let Ok(name) = CString::new(name) else {
        return false;
    };
    // SAFETY: `name` is a valid C string, read during the call only.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    index != 0
}

/// A tap device, attached.
pub struct Tap {
    file: File,
}

impl Tap {
    /// Attach to the tap called `name`.
    ///
    /// # Errors
    ///
    /// Fails if there is no such tap, if this user may not use it, or if
    /// something else is attached to it already.
    pub fn attach(name: &str) -> Result<Self> {
        // The name goes into 16 bytes with a zero at the end. The kernel
        // allows no slash, space or zero byte in one.
        ensure!(
            !name.is_empty() && name.len() < libc::IFNAMSIZ && !name.contains(['/', '\0', ' ']),
            "{name:?} is not a name a tap can have: 1 to 15 bytes, with no slash or space"
        );
        // Asked of a tap that does not exist, the kernel would make one,
        // if it let us. Only attach.
        ensure!(
            interface_exists(name),
            "There is no tap called {name}. Make one with `just net-up`."
        );

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            // Reading must never stall the event loop, nor writing the
            // guest.
            .custom_flags(libc::O_NONBLOCK)
            .open(TUN_DEVICE)
            .with_context(|| format!("Failed to open {TUN_DEVICE}"))?;

        // SAFETY: `ifreq` is plain data, for which all zeros is a valid
        // value.
        let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
        for (to, from) in request.ifr_name.iter_mut().zip(name.bytes()) {
            // A byte reinterpreted as a C `char`, which is signed here.
            *to = from.cast_signed();
        }
        // A tap, not a tun: whole Ethernet frames. And no extra four bytes
        // of "packet information" in front of each.
        let flags = libc::IFF_TAP | libc::IFF_NO_PI;
        request.ifr_ifru.ifru_flags =
            i16::try_from(flags).context("The tap flags do not fit their field")?;

        // SAFETY: `file` is an open descriptor, and `request` is a valid
        // `ifreq` that the kernel reads and writes during the call only.
        let attached = unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF, &raw mut request) };
        if attached != 0 {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EPERM) => bail!(
                    "This user may not use the tap {name}. \
                     Make it for this user with `just net-up`."
                ),
                Some(libc::EBUSY) => bail!(
                    "The tap {name} is in use, perhaps by another naos. \
                     A tap carries one guest."
                ),
                Some(libc::EINVAL) => bail!("{name} is a network interface, but not a tap."),
                _ => {
                    return Err(error)
                        .with_context(|| format!("Failed to attach to the tap {name}"));
                }
            }
        }
        Ok(Self { file })
    }
}

impl Backend for Tap {
    // One write is one frame. A tap that will not take it now (`EAGAIN`),
    // or whose interface is down (`EIO`), has dropped it: the caller
    // treats every error so.
    fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        self.file.write(frame).map(drop)
    }

    // One read is one frame, or `EAGAIN` when none is waiting.
    fn receive(&mut self, frame: &mut [u8]) -> io::Result<Option<usize>> {
        loop {
            match self.file.read(frame) {
                Ok(len) => return Ok(Some(len)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                // A signal got in the way; nothing was read.
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn event(&self) -> Option<RawFd> {
        Some(self.file.as_raw_fd())
    }
}

#[cfg(test)]
pub mod tests {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::time::{Duration, Instant};

    use super::{Tap, interface_exists};
    use crate::virtio::net::Backend;

    /// The tap the tests use: the one `just net-up` makes.
    pub const TEST_TAP: &str = "naos-tap0";

    /// An Ethernet type set aside for experiments (IEEE 802 "local
    /// experimental 1"). The host sends frames of its own through any
    /// interface that is up; the tests tell theirs apart by this.
    const TEST_ETHERTYPE: [u8; 2] = [0x88, 0xB5];

    /// The test tap, attached, or `None` so that the test can skip: there
    /// is no such tap, or it is not ours to use.
    pub fn test_tap() -> Option<Tap> {
        if !interface_exists(TEST_TAP) {
            eprintln!("skipping: no tap called {TEST_TAP}; make one with `just net-up`");
            return None;
        }
        match Tap::attach(TEST_TAP) {
            Ok(tap) => Some(tap),
            Err(e) => {
                eprintln!("skipping: {e:#}");
                None
            }
        }
    }

    /// The host's side of the tap as a raw socket: what is sent on it
    /// comes out of the tap's descriptor, and the other way round. `None`
    /// without the privilege to open one (`CAP_NET_RAW`).
    pub struct HostSide {
        socket: OwnedFd,
    }

    impl HostSide {
        pub fn open() -> Option<Self> {
            let name = std::ffi::CString::new(TEST_TAP).unwrap();
            // SAFETY: `name` is a valid C string.
            let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
            assert_ne!(index, 0, "{}", io::Error::last_os_error());
            // The protocol in network byte order: every frame.
            let protocol = u16::try_from(libc::ETH_P_ALL).unwrap().to_be();
            // SAFETY: plain arguments, and the result is checked.
            let socket = unsafe {
                libc::socket(
                    libc::AF_PACKET,
                    libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                    i32::from(protocol),
                )
            };
            if socket < 0 {
                eprintln!("skipping: no raw socket: {}", io::Error::last_os_error());
                return None;
            }
            // SAFETY: `socket` was just returned open, and nothing else
            // owns it.
            let socket = unsafe { OwnedFd::from_raw_fd(socket) };

            // SAFETY: `sockaddr_ll` is plain data; zero is a valid value.
            let mut address: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
            address.sll_family = u16::try_from(libc::AF_PACKET).unwrap();
            address.sll_protocol = protocol;
            address.sll_ifindex = i32::try_from(index).unwrap();
            // SAFETY: `address` is a valid `sockaddr_ll` of the size given.
            let bound = unsafe {
                libc::bind(
                    socket.as_raw_fd(),
                    (&raw const address).cast(),
                    u32::try_from(size_of::<libc::sockaddr_ll>()).unwrap(),
                )
            };
            assert_eq!(bound, 0, "{}", io::Error::last_os_error());
            Some(Self { socket })
        }

        pub fn send(&self, frame: &[u8]) {
            // SAFETY: the pointer and length are those of `frame`.
            let sent = unsafe {
                libc::send(
                    self.socket.as_raw_fd(),
                    frame.as_ptr().cast(),
                    frame.len(),
                    0,
                )
            };
            assert_eq!(
                usize::try_from(sent).ok(),
                Some(frame.len()),
                "{}; is the tap up?",
                io::Error::last_os_error()
            );
        }

        /// The next test frame to come out of the host's side, waiting up
        /// to five seconds for it.
        pub fn receive(&self) -> Option<Vec<u8>> {
            wait_for(|| {
                let mut frame = vec![0_u8; 65_536];
                // SAFETY: the pointer and length are those of `frame`.
                let len = unsafe {
                    libc::recv(
                        self.socket.as_raw_fd(),
                        frame.as_mut_ptr().cast(),
                        frame.len(),
                        0,
                    )
                };
                let len = usize::try_from(len).ok()?;
                frame.truncate(len);
                Some(frame)
            })
        }
    }

    /// Call `next` until it gives a test frame, for up to five seconds.
    pub fn wait_for(mut next: impl FnMut() -> Option<Vec<u8>>) -> Option<Vec<u8>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match next() {
                Some(frame) if is_test_frame(&frame) => return Some(frame),
                // Somebody else's frame: look again at once.
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        None
    }

    pub fn is_test_frame(frame: &[u8]) -> bool {
        frame.get(12..14) == Some(&TEST_ETHERTYPE)
    }

    /// A broadcast frame of the test type, `len` bytes long, that can be
    /// told from another by `seed`.
    pub fn test_frame(len: usize, seed: u8) -> Vec<u8> {
        let mut frame = vec![0xFF; 6]; // to everyone
        frame.extend([0x02, 0, 0, 0, 0, seed]); // from a made-up card
        frame.extend(TEST_ETHERTYPE);
        frame.extend(
            (0..=u8::MAX)
                .cycle()
                .map(|n| n.wrapping_add(seed))
                .take(len - 14),
        );
        frame
    }

    #[test]
    fn a_name_no_tap_can_have_is_refused() {
        for name in ["", "sixteen-bytes-xx", "a/b", "../../etc", "a\0b", "a b"] {
            let error = Tap::attach(name).err().expect(name).to_string();
            assert!(error.contains("not a name a tap can have"), "{error}");
        }
    }

    #[test]
    fn a_tap_that_does_not_exist_is_an_error_that_says_how_to_make_one() {
        let error = Tap::attach("naos-no-tap").err().unwrap().to_string();
        assert!(error.contains("no tap called naos-no-tap"), "{error}");
        assert!(error.contains("just net-up"), "{error}");
        // And it was not made by asking.
        assert!(!interface_exists("naos-no-tap"));
    }

    #[test]
    fn an_interface_that_is_not_a_tap_is_refused() {
        // Every host has a loopback interface.
        let error = Tap::attach("lo").err().unwrap().to_string();
        assert!(
            error.contains("not a tap") || error.contains("may not use"),
            "{error}"
        );
    }

    #[test]
    fn a_tap_carries_one_guest() {
        let Some(_first) = test_tap() else {
            return;
        };
        let error = Tap::attach(TEST_TAP).err().unwrap().to_string();
        assert!(error.contains("in use"), "{error}");
    }

    #[test]
    fn an_idle_tap_has_no_frame_and_does_not_block() {
        let Some(mut tap) = test_tap() else {
            return;
        };
        let mut frame = vec![0_u8; 65_535];
        // The host may send frames of its own. Read past them: the tap
        // runs dry, and says so instead of waiting.
        let started = Instant::now();
        while tap.receive(&mut frame).unwrap().is_some() {
            assert!(started.elapsed() < Duration::from_secs(5));
        }
    }

    #[test]
    fn frames_cross_the_tap_in_both_directions() {
        let Some(mut tap) = test_tap() else {
            return;
        };
        let Some(host) = HostSide::open() else {
            return;
        };

        // Host to guest: sent out through the interface, read from the tap.
        let sent = test_frame(60, 1);
        host.send(&sent);
        let mut buffer = vec![0_u8; 65_535];
        let arrived = wait_for(|| {
            let len = tap.receive(&mut buffer).unwrap()?;
            Some(buffer[..len].to_vec())
        });
        assert_eq!(arrived, Some(sent));

        // Guest to host: written to the tap, received by the interface.
        // The longest frame at the usual MTU.
        let sent = test_frame(1514, 2);
        tap.send(&sent).unwrap();
        assert_eq!(host.receive(), Some(sent));
    }
}
