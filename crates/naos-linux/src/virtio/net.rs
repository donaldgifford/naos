// net.rs
//
// The virtio network card: the device behind the guest's `eth0`.
//
// The guest and the device trade Ethernet frames through two queues:
//
//   queue 0, receive    the driver posts empty buffers, and the device fills
//                       one with each frame that arrives for the guest
//   queue 1, transmit   the driver posts frames, and the device sends them
//
// Every frame in a queue has a 12-byte header in front of it
// (`virtio_net_hdr_v1`). It exists for offloads: a guest that leaves the
// checksum or the cutting into segments to the device says so there. This
// device offers none of them, so the header it writes is zero apart from
// the one field that must not be, and the header it reads is skipped.
//
// The only feature offered is `VIRTIO_NET_F_MAC`: the device has an address
// of its own, which the driver reads from the configuration space.
//
// Where frames go
// ---------------
// The device does not know. It hands outgoing frames to a `Backend` and
// asks it for incoming ones. The backend of a real guest is a host tap
// device (`net/tap.rs`); the tests have one they hold the other end of.
//
// What brings a frame in
// ----------------------
// Two things make the device look for incoming frames, and both run the
// same pass (`receive`):
//
//   - the backend's descriptor becomes readable: a frame arrived
//   - the driver kicks the receive queue: it posted buffers
//
// The pass delivers frames until the backend has no more, the driver has
// no buffer left, or it has done a queue's worth and asks to be called
// again.
//
// When the guest is slow
// ----------------------
// A frame can arrive when the driver has posted no buffer for it. The
// device then keeps that one frame, asks the backend for no more, and
// delivers it when the driver posts buffers and kicks the receive queue.
// Nothing is lost here; whatever is behind the backend does the queueing.
//
// The event loop hears of the descriptor once per arrival, not for as long
// as frames wait (see `VirtioDevice::event`). So a pass that stops early
// must be sure of being run again: by the kick when it stopped for want of
// a buffer, and by returning `true` when it stopped at its limit. A pass
// that stopped because the device is not running is picked up by the kick
// that follows the driver's first buffers.

use std::fmt;
use std::io::{self, Read};
use std::os::fd::RawFd;
use std::str::FromStr;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use virtio_bindings::virtio_net::VIRTIO_NET_F_MAC;
use virtio_queue::{Queue, QueueT};
use vm_memory::{Bytes, GuestMemoryMmap};

use super::device::{Interrupt, VirtioDevice};
use super::queue::{Buffer, serve_requests, take_requests};

pub mod tap;

/// The device type of a network card (virtio 1.2 section 5.1.1).
const DEVICE_TYPE: u32 = 1;

/// The size of each of the two queues.
const QUEUE_SIZE: u16 = 256;

/// The length of the header in front of every frame: `virtio_net_hdr_v1`.
const HEADER_LEN: usize = 12;

/// Where `num_buffers` sits in the header: how many buffers the frame was
/// spread over. A device that does not offer mergeable buffers must say 1.
const NUM_BUFFERS_OFFSET: usize = 10;

/// The longest frame the device carries. An Ethernet frame is 1514 bytes
/// at the usual MTU; this leaves room for any MTU a tap can be given.
const MAX_FRAME: usize = 65_535;

/// A network card's hardware address.
///
/// A definition file holds it as the text the flag takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Mac([u8; 6]);

impl Mac {
    /// The address for the card on the tap called `name`: the same one
    /// every time, so that a guest keeps its address from run to run.
    ///
    /// The first byte is 0x02, which marks an address somebody made up
    /// (locally administered) for one card (unicast). The rest is a hash
    /// of the name: FNV-1a, written out here because the standard
    /// library's hasher may give different values in its next release.
    pub fn for_tap(name: &str) -> Self {
        const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0000_0100_0000_01b3;

        let hash = name.bytes().fold(OFFSET_BASIS, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(PRIME)
        });
        let hash = hash.to_be_bytes();
        Self([0x02, hash[3], hash[4], hash[5], hash[6], hash[7]])
    }
}

impl FromStr for Mac {
    type Err = anyhow::Error;

    /// Six bytes in hexadecimal with colons between: `02:00:00:12:34:56`.
    fn from_str(text: &str) -> Result<Self> {
        let mut bytes = [0_u8; 6];
        let mut parts = text.split(':');
        for byte in &mut bytes {
            let part = parts.next().unwrap_or_default();
            // Checked here and not left to the conversion below, which
            // would take a sign for a digit.
            if part.len() != 2 || !part.bytes().all(|digit| digit.is_ascii_hexdigit()) {
                bail!("expected six two-digit hexadecimal bytes, like 02:00:00:12:34:56");
            }
            *byte = u8::from_str_radix(part, 16)
                .ok()
                .context("expected six two-digit hexadecimal bytes, like 02:00:00:12:34:56")?;
        }
        if parts.next().is_some() {
            bail!("expected six two-digit hexadecimal bytes, like 02:00:00:12:34:56");
        }
        // The lowest bit of the first byte marks a group address. A card
        // cannot have one as its own.
        if bytes[0] & 1 != 0 {
            bail!("this is a multicast address, which a network card cannot have");
        }
        // Linux will not bring up a card whose address is all zeros.
        if bytes == [0; 6] {
            bail!("the all-zero address is not one a network card can have");
        }
        Ok(Self(bytes))
    }
}

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes: Vec<_> = self.0.iter().map(|byte| format!("{byte:02x}")).collect();
        f.write_str(&bytes.join(":"))
    }
}

impl TryFrom<String> for Mac {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        text.parse()
    }
}

impl From<Mac> for String {
    fn from(mac: Mac) -> Self {
        mac.to_string()
    }
}

/// Where the card's frames go to and come from.
///
/// `Send`, as the device is: see `VirtioDevice`.
pub trait Backend: Send {
    /// Send a frame the guest transmitted.
    ///
    /// # Errors
    ///
    /// The frame could not be sent. The device drops it, as a network may
    /// drop any frame, and carries on.
    fn send(&mut self, frame: &[u8]) -> io::Result<()>;

    /// Take the next frame for the guest, if one is waiting, and return its
    /// length. `frame` has room for the longest frame there is.
    ///
    /// # Errors
    ///
    /// The backend is broken. The device stops and asks the driver for a
    /// reset.
    fn receive(&mut self, frame: &mut [u8]) -> io::Result<Option<usize>>;

    /// A descriptor that becomes readable when a frame arrives, for the
    /// event loop to watch: see `VirtioDevice::event`.
    fn event(&self) -> Option<RawFd>;
}

/// What a running device holds, from `activate` to `reset`.
struct Running {
    mem: Arc<GuestMemoryMmap>,
    receive: Queue,
    transmit: Queue,
    interrupt: Interrupt,
}

/// A virtio network card.
pub struct Net {
    mac: Mac,
    backend: Box<dyn Backend>,
    running: Option<Running>,
    /// A header and, after it, room for one incoming frame. The header is
    /// written once and is the same for every frame.
    incoming: Box<[u8]>,
    /// The length of the frame waiting in `incoming` for the driver to
    /// post a buffer, if one is.
    held: Option<usize>,
    /// One outgoing request, header included, while it is being sent.
    outgoing: Vec<u8>,
}

impl Net {
    /// A card with the address `mac`, whose frames go through `backend`.
    pub fn new(mac: Mac, backend: Box<dyn Backend>) -> Self {
        let mut incoming = vec![0_u8; HEADER_LEN + MAX_FRAME].into_boxed_slice();
        incoming[NUM_BUFFERS_OFFSET..HEADER_LEN].copy_from_slice(&1_u16.to_le_bytes());
        Self {
            mac,
            backend,
            running: None,
            incoming,
            held: None,
            outgoing: Vec::new(),
        }
    }

    /// Deliver waiting frames to the guest: the one held back first, then
    /// whatever the backend has, until it has no more or the driver has no
    /// buffer left.
    ///
    /// Returns `true` if it stopped only because it had done a queue's
    /// worth, as `process_queue` does.
    fn receive(&mut self) -> Result<bool> {
        let Some(running) = &mut self.running else {
            return Ok(false);
        };
        let limit = usize::from(running.receive.size());
        let mut delivered = 0;
        let more = loop {
            if delivered == limit {
                break true;
            }
            let len = if let Some(len) = self.held.take() {
                len
            } else {
                let room = &mut self.incoming[HEADER_LEN..];
                match self.backend.receive(room) {
                    Ok(Some(len)) => len.min(MAX_FRAME),
                    Ok(None) => break false,
                    Err(e) => return Err(e).context("Failed to read a frame from the network"),
                }
            };
            let mem = &running.mem;
            let packet = &self.incoming[..HEADER_LEN + len];
            let taken = take_requests(&mut running.receive, mem, 1, |request| {
                Some(fill(mem, &request.writable, packet))
            })?;
            if taken.requests == 0 {
                // No buffer. Keep the frame until the driver posts one.
                self.held = Some(len);
                break false;
            }
            delivered += 1;
        };
        if delivered > 0 {
            running
                .interrupt
                .signal_used_buffer()
                .context("Failed to interrupt the guest")?;
        }
        Ok(more)
    }

    /// Send the frames the driver has put on the transmit queue.
    fn transmit(&mut self) -> Result<bool> {
        let Self {
            running: Some(running),
            backend,
            outgoing,
            ..
        } = self
        else {
            return Ok(false);
        };
        let served = serve_requests(&mut running.transmit, &running.mem, |input, _answer| {
            outgoing.clear();
            // One byte past the longest request there may be, so that a
            // longer one shows as such and is not sent cut short.
            let limit = (HEADER_LEN + MAX_FRAME + 1) as u64;
            let read = input.take(limit).read_to_end(outgoing);
            if read.is_ok() && (HEADER_LEN + 1..=HEADER_LEN + MAX_FRAME).contains(&outgoing.len()) {
                // A frame that cannot be sent is dropped: see `Backend`.
                let _ = backend.send(&outgoing[HEADER_LEN..]);
            }
            // Nothing is written back for a transmitted frame.
            0
        })?;
        if served.requests > 0 {
            running
                .interrupt
                .signal_used_buffer()
                .context("Failed to interrupt the guest")?;
        }
        Ok(served.more)
    }
}

/// Copy `packet` into a request's writable buffers, and return how many
/// bytes that was: all of it, or nothing if it does not fit. A frame the
/// driver left no room for is dropped, as a card with a full buffer drops.
fn fill(mem: &GuestMemoryMmap, buffers: &[Buffer], packet: &[u8]) -> usize {
    let room: usize = buffers.iter().map(|buffer| buffer.len as usize).sum();
    if room < packet.len() {
        return 0;
    }
    let mut rest = packet;
    for buffer in buffers {
        let (now, later) = rest.split_at(rest.len().min(buffer.len as usize));
        // `take_requests` has checked that every buffer is guest memory.
        if mem.write_slice(now, buffer.addr).is_err() {
            return 0;
        }
        rest = later;
    }
    packet.len()
}

impl VirtioDevice for Net {
    fn device_type(&self) -> u32 {
        DEVICE_TYPE
    }

    fn device_features(&self) -> u64 {
        1 << VIRTIO_NET_F_MAC
    }

    // Nothing the device does depends on what the driver accepted.
    fn ack_features(&mut self, _features: u64) {}

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE, QUEUE_SIZE]
    }

    // The address, then nothing.
    fn read_config(&self, offset: u64, data: &mut [u8]) {
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = usize::try_from(offset)
                .ok()
                .and_then(|offset| offset.checked_add(index))
                .and_then(|at| self.mac.0.get(at))
                .copied()
                .unwrap_or(0);
        }
    }

    // The address is not the driver's to change: that would take
    // `VIRTIO_NET_F_CTRL_MAC_ADDR`, which is not offered.
    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    fn activate(&mut self, mem: Arc<GuestMemoryMmap>, queues: Vec<Queue>, interrupt: Interrupt) {
        // The transport passes one queue per entry of `queue_max_sizes`.
        let mut queues = queues.into_iter();
        if let (Some(receive), Some(transmit)) = (queues.next(), queues.next()) {
            self.running = Some(Running {
                mem,
                receive,
                transmit,
                interrupt,
            });
        }
    }

    fn process_queue(&mut self, index: usize) -> Result<bool> {
        match index {
            // The driver posted buffers: a frame may be waiting for one.
            0 => self.receive(),
            1 => self.transmit(),
            _ => Ok(false),
        }
    }

    fn event(&self) -> Option<RawFd> {
        self.backend.event()
    }

    // A frame arrived.
    fn process_event(&mut self) -> Result<bool> {
        self.receive()
    }

    fn reset(&mut self) {
        self.running = None;
        // A frame that arrived for a driver that has gone away.
        self.held = None;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;
    use std::os::fd::RawFd;
    use std::sync::{Arc, Mutex};

    use virtio_queue::desc::RawDescriptor;
    use virtio_queue::desc::split::Descriptor;
    use virtio_queue::mock::MockSplitQueue;
    use virtio_queue::{Queue, QueueT};
    use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

    use super::{Backend, HEADER_LEN, MAX_FRAME, Mac, Net, QUEUE_SIZE};
    use crate::virtio::device::{Interrupt, VirtioDevice};

    #[test]
    fn the_header_is_the_one_in_the_specification() {
        use virtio_bindings::virtio_net::virtio_net_hdr_v1;
        assert_eq!(HEADER_LEN, size_of::<virtio_net_hdr_v1>());
        assert_eq!(
            super::NUM_BUFFERS_OFFSET,
            std::mem::offset_of!(virtio_net_hdr_v1, num_buffers)
        );
    }

    #[test]
    fn a_mac_parses_and_prints_the_same() {
        let mac: Mac = "02:00:5E:10:0a:ff".parse().unwrap();
        assert_eq!(mac, Mac([0x02, 0x00, 0x5E, 0x10, 0x0A, 0xFF]));
        assert_eq!(mac.to_string(), "02:00:5e:10:0a:ff");
    }

    #[test]
    fn a_malformed_mac_is_refused() {
        for text in [
            "",
            "02:00:00:00:00",
            "02:00:00:00:00:00:00",
            "02:00:00:00:00:0",
            "02:00:00:00:00:000",
            "02:00:00:00:00:zz",
            "02-00-00-00-00-00",
            "020000000000",
            "02:00:00:00:00:+1",
        ] {
            assert!(text.parse::<Mac>().is_err(), "{text:?}");
        }
    }

    #[test]
    fn an_all_zero_mac_is_refused() {
        assert!("00:00:00:00:00:00".parse::<Mac>().is_err());
        assert!("00:00:00:00:00:01".parse::<Mac>().is_ok());
    }

    #[test]
    fn a_multicast_mac_is_refused() {
        assert!("01:00:5e:00:00:01".parse::<Mac>().is_err());
        assert!("ff:ff:ff:ff:ff:ff".parse::<Mac>().is_err());
        // A real card's address, which is not locally administered, is fine.
        assert!("52:54:00:12:34:56".parse::<Mac>().is_ok());
    }

    #[test]
    fn the_mac_for_a_tap_is_stable_unicast_and_locally_administered() {
        // Pinned: a guest's address must not change with a new naos. The
        // boot test expects the same value for the same name.
        assert_eq!(Mac::for_tap("naos-tap0").to_string(), "02:df:d4:ac:ae:26");
        assert_eq!(Mac::for_tap("naos-tap0"), Mac::for_tap("naos-tap0"));
        assert_ne!(Mac::for_tap("naos-tap0"), Mac::for_tap("naos-tap1"));
        for name in [
            "",
            "a",
            "naos-tap0",
            "a-much-longer-name-than-a-tap-may-have",
        ] {
            let first = Mac::for_tap(name).0[0];
            assert_eq!(first & 0b11, 0b10, "{name:?}");
        }
    }

    /// A backend the test holds the other end of.
    #[derive(Default)]
    struct Wire {
        /// Frames the guest sent.
        sent: Vec<Vec<u8>>,
        /// Frames on their way to the guest.
        arriving: VecDeque<Vec<u8>>,
        /// How many times the device asked for a frame.
        asked: usize,
        /// Whether sending fails.
        broken: bool,
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<Wire>>);

    impl Backend for Fake {
        fn send(&mut self, frame: &[u8]) -> io::Result<()> {
            let mut wire = self.0.lock().unwrap();
            if wire.broken {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            wire.sent.push(frame.to_vec());
            Ok(())
        }

        fn receive(&mut self, frame: &mut [u8]) -> io::Result<Option<usize>> {
            let mut wire = self.0.lock().unwrap();
            wire.asked += 1;
            assert_eq!(frame.len(), MAX_FRAME);
            Ok(wire.arriving.pop_front().map(|arrived| {
                frame[..arrived.len()].copy_from_slice(&arrived);
                arrived.len()
            }))
        }

        fn event(&self) -> Option<RawFd> {
            None
        }
    }

    const MAC: Mac = Mac([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);

    fn config(net: &Net, offset: u64, len: usize) -> Vec<u8> {
        let mut data = vec![0xAA; len];
        net.read_config(offset, &mut data);
        data
    }

    #[test]
    fn it_is_a_network_card_with_two_queues_that_offers_its_mac() {
        let net = Net::new(MAC, Box::new(Fake::default()));
        assert_eq!(net.device_type(), 1);
        assert_eq!(net.queue_max_sizes(), [QUEUE_SIZE, QUEUE_SIZE]);
        assert_eq!(net.device_features(), 1 << 5);
    }

    #[test]
    fn the_config_space_is_the_mac_and_then_zero() {
        let net = Net::new(MAC, Box::new(Fake::default()));
        assert_eq!(config(&net, 0, 6), MAC.0);
        // Read a byte at a time, as Linux does, and past the end.
        assert_eq!(config(&net, 5, 1), [0x55]);
        assert_eq!(config(&net, 4, 4), [0x44, 0x55, 0, 0]);
        assert_eq!(config(&net, 6, 8), [0; 8]);
        assert_eq!(config(&net, u64::MAX, 2), [0, 0]);
    }

    #[test]
    fn a_config_write_does_not_change_the_mac() {
        let mut net = Net::new(MAC, Box::new(Fake::default()));
        net.write_config(0, &[0xFF; 6]);
        assert_eq!(config(&net, 0, 6), MAC.0);
    }

    /// Descriptor flags: another descriptor follows, and the device may
    /// write to this buffer.
    const NEXT: u16 = 1;
    const WRITE: u16 = 2;

    /// Where the tests keep the two queues and the buffers.
    const RECEIVE_QUEUE: u64 = 0x1000;
    const TRANSMIT_QUEUE: u64 = 0x4000;
    /// The used rings, clear of the available rings: the mock puts them
    /// where a full available ring runs into them.
    const RECEIVE_USED: u64 = 0x8000;
    const TRANSMIT_USED: u64 = 0xA000;
    const BUFFERS: u64 = 0x1_0000;
    /// The room each receive buffer has, and how far apart they are.
    const BUFFER_LEN: u32 = 0x800;
    /// What a buffer holds before the device writes to it.
    const UNTOUCHED: u8 = 0xEE;

    fn memory() -> Arc<GuestMemoryMmap> {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x4_0000)]).unwrap();
        mem.write_slice(&vec![UNTOUCHED; 0x3_0000], GuestAddress(BUFFERS))
            .unwrap();
        Arc::new(mem)
    }

    /// A card on a fake wire, activated, with its two queues.
    struct Card<'a> {
        net: Net,
        wire: Arc<Mutex<Wire>>,
        interrupt: Interrupt,
        receive: MockSplitQueue<'a, GuestMemoryMmap>,
        transmit: MockSplitQueue<'a, GuestMemoryMmap>,
    }

    type Mock<'a> = MockSplitQueue<'a, GuestMemoryMmap>;

    /// The two queues as a driver lays them out, and as the device gets
    /// them. Both start empty, whatever was in the memory before.
    fn queues(mem: &GuestMemoryMmap) -> (Mock<'_>, Mock<'_>, Vec<Queue>) {
        let receive = MockSplitQueue::create(mem, GuestAddress(RECEIVE_QUEUE), 16);
        let transmit = MockSplitQueue::create(mem, GuestAddress(TRANSMIT_QUEUE), 16);
        let mut device_side = Vec::new();
        for (mock, used) in [(&receive, RECEIVE_USED), (&transmit, TRANSMIT_USED)] {
            mem.write_slice(&[0; 4], GuestAddress(used)).unwrap();
            let mut queue: Queue = mock.create_queue().unwrap();
            queue.set_used_ring_address(Some(u32::try_from(used).unwrap()), None);
            device_side.push(queue);
        }
        (receive, transmit, device_side)
    }

    fn card(mem: &Arc<GuestMemoryMmap>) -> Card<'_> {
        let fake = Fake::default();
        let wire = Arc::clone(&fake.0);
        let mut net = Net::new(MAC, Box::new(fake));
        let (receive, transmit, device_side) = queues(mem);
        let interrupt = Interrupt::new().unwrap();
        net.activate(Arc::clone(mem), device_side, interrupt.clone());
        Card {
            net,
            wire,
            interrupt,
            receive,
            transmit,
        }
    }

    /// The address of receive buffer `index`.
    fn buffer(index: u16) -> u64 {
        BUFFERS + u64::from(index) * u64::from(BUFFER_LEN)
    }

    /// Post `count` more receive buffers of `len` bytes, one descriptor
    /// each, as Linux does. `first` is the next unused descriptor.
    fn post_buffers(card: &Card<'_>, first: u16, count: u16, len: u32) {
        let buffers: Vec<_> = (first..first + count)
            .map(|index| RawDescriptor::from(Descriptor::new(buffer(index), len, WRITE, 0)))
            .collect();
        card.receive.add_desc_chains(&buffers, first).unwrap();
    }

    /// One request as descriptors: an address, a length, and whether the
    /// device may write there. Each chains to the next.
    fn chain(first: u16, parts: &[(u64, u32, bool)]) -> Vec<RawDescriptor> {
        let last = parts.len() - 1;
        parts
            .iter()
            .enumerate()
            .map(|(index, &(addr, len, writable))| {
                let mut flags = if writable { WRITE } else { 0 };
                if index < last {
                    flags |= NEXT;
                }
                let next = first + u16::try_from(index).unwrap() + 1;
                RawDescriptor::from(Descriptor::new(addr, len, flags, next))
            })
            .collect()
    }

    /// How many requests the device has returned through the used ring at
    /// `ring`. The ring is two 16-bit fields, flags and index, and then an
    /// entry of two 32-bit fields, id and length, per request.
    fn used(mem: &GuestMemoryMmap, ring: u64) -> u16 {
        u16::from_le(mem.read_obj(GuestAddress(ring + 2)).unwrap())
    }

    /// The length the device reported for the `index`th request it returned.
    fn used_len(mem: &GuestMemoryMmap, ring: u64, index: u16) -> u32 {
        let entry = ring + 4 + u64::from(index) * 8;
        u32::from_le(mem.read_obj(GuestAddress(entry + 4)).unwrap())
    }

    fn bytes(mem: &GuestMemoryMmap, addr: u64, len: usize) -> Vec<u8> {
        let mut data = vec![0_u8; len];
        mem.read_slice(&mut data, GuestAddress(addr)).unwrap();
        data
    }

    /// The header the device puts in front of a received frame.
    const HEADER: [u8; 12] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0];

    /// A frame of `len` bytes that can be told from any other.
    fn frame(len: usize, seed: u8) -> Vec<u8> {
        (0..=u8::MAX)
            .cycle()
            .map(|index| seed.wrapping_add(index))
            .take(len)
            .collect()
    }

    /// Put a transmit request in guest memory at `addr`: a header of
    /// nonzero bytes, which the device must skip, and then `frame`.
    fn outgoing(mem: &GuestMemoryMmap, addr: u64, frame: &[u8]) -> u32 {
        let mut request = vec![0x77_u8; HEADER_LEN];
        request.extend_from_slice(frame);
        mem.write_slice(&request, GuestAddress(addr)).unwrap();
        u32::try_from(request.len()).unwrap()
    }

    #[test]
    fn a_transmitted_frame_reaches_the_wire_without_its_header() {
        let mem = memory();
        let mut card = card(&mem);
        let sent = frame(60, 1);
        let len = outgoing(&mem, BUFFERS, &sent);
        card.transmit
            .add_desc_chains(&chain(0, &[(BUFFERS, len, false)]), 0)
            .unwrap();

        assert!(!card.net.process_queue(1).unwrap());

        assert_eq!(card.wire.lock().unwrap().sent, [sent]);
        assert_eq!(used(&mem, TRANSMIT_USED), 1);
        assert_eq!(used_len(&mem, TRANSMIT_USED, 0), 0);
        assert_eq!(card.interrupt.status(), 1);
    }

    #[test]
    fn a_frame_in_several_buffers_is_sent_as_one() {
        // Linux puts the header in one buffer and the frame in others when
        // it can.
        let mem = memory();
        let mut card = card(&mem);
        let sent = frame(1514, 3);
        outgoing(&mem, BUFFERS, &sent);
        let parts = [
            (BUFFERS, 12, false),
            (BUFFERS + 12, 1000, false),
            (BUFFERS + 1012, 514, false),
        ];
        card.transmit.add_desc_chains(&chain(0, &parts), 0).unwrap();

        card.net.process_queue(1).unwrap();

        assert_eq!(card.wire.lock().unwrap().sent, [sent]);
    }

    #[test]
    fn every_frame_waiting_is_sent_in_order_with_one_interrupt() {
        let mem = memory();
        let mut card = card(&mem);
        let frames = [frame(60, 1), frame(100, 2), frame(1514, 3)];
        for (index, sent) in (0_u16..).zip(&frames) {
            let len = outgoing(&mem, buffer(index), sent);
            card.transmit
                .add_desc_chains(&chain(index, &[(buffer(index), len, false)]), index)
                .unwrap();
        }

        card.net.process_queue(1).unwrap();

        assert_eq!(card.wire.lock().unwrap().sent, frames);
        assert_eq!(used(&mem, TRANSMIT_USED), 3);
        assert_eq!(card.interrupt.irqfd().read().unwrap(), 1);
    }

    #[test]
    fn a_request_with_no_frame_after_the_header_sends_nothing() {
        let mem = memory();
        for len in [0_u32, 1, 11, 12] {
            let mut card = card(&mem);
            outgoing(&mem, BUFFERS, &frame(60, 1));
            // A descriptor may not be empty, so no bytes is a writable one.
            let parts = if len == 0 {
                vec![(BUFFERS, 16, true)]
            } else {
                vec![(BUFFERS, len, false)]
            };
            card.transmit.add_desc_chains(&chain(0, &parts), 0).unwrap();

            card.net.process_queue(1).unwrap();

            assert!(card.wire.lock().unwrap().sent.is_empty(), "{len}");
            // The request still goes back to the driver.
            assert_eq!(used(&mem, TRANSMIT_USED), 1, "{len}");
        }
    }

    #[test]
    fn the_longest_frame_is_sent_and_a_longer_one_is_not() {
        let mem = memory();
        for (len, sent) in [(MAX_FRAME, 1), (MAX_FRAME + 1, 0)] {
            let mut card = card(&mem);
            outgoing(&mem, BUFFERS, &frame(len, 5));
            // Two descriptors, since one holds less than 64 KiB here.
            let total = u32::try_from(HEADER_LEN + len).unwrap();
            let parts = [
                (BUFFERS, 0x8000, false),
                (BUFFERS + 0x8000, total - 0x8000, false),
            ];
            card.transmit.add_desc_chains(&chain(0, &parts), 0).unwrap();

            card.net.process_queue(1).unwrap();

            let wire = card.wire.lock().unwrap();
            assert_eq!(wire.sent.len(), sent, "{len}");
            if let Some(first) = wire.sent.first() {
                assert_eq!(*first, frame(len, 5));
            }
            assert_eq!(used(&mem, TRANSMIT_USED), 1, "{len}");
        }
    }

    #[test]
    fn a_frame_the_wire_will_not_take_is_dropped_and_the_next_is_sent() {
        let mem = memory();
        let mut card = card(&mem);
        let len = outgoing(&mem, BUFFERS, &frame(60, 1));
        card.transmit
            .add_desc_chains(&chain(0, &[(BUFFERS, len, false)]), 0)
            .unwrap();
        card.wire.lock().unwrap().broken = true;
        // Not an error: the device carries on.
        card.net.process_queue(1).unwrap();
        assert_eq!(used(&mem, TRANSMIT_USED), 1);

        card.wire.lock().unwrap().broken = false;
        let second = frame(80, 9);
        let len = outgoing(&mem, buffer(1), &second);
        card.transmit
            .add_desc_chains(&chain(1, &[(buffer(1), len, false)]), 1)
            .unwrap();
        card.net.process_queue(1).unwrap();
        assert_eq!(card.wire.lock().unwrap().sent, [second]);
    }

    #[test]
    fn a_received_frame_arrives_behind_a_header() {
        let mem = memory();
        let mut card = card(&mem);
        post_buffers(&card, 0, 1, BUFFER_LEN);
        let arrived = frame(60, 7);
        card.wire
            .lock()
            .unwrap()
            .arriving
            .push_back(arrived.clone());

        assert!(!card.net.process_queue(0).unwrap());

        assert_eq!(used(&mem, RECEIVE_USED), 1);
        assert_eq!(used_len(&mem, RECEIVE_USED, 0), 72);
        assert_eq!(bytes(&mem, buffer(0), 12), HEADER);
        assert_eq!(bytes(&mem, buffer(0) + 12, 60), arrived);
        // Not a byte more.
        assert_eq!(bytes(&mem, buffer(0) + 72, 4), [UNTOUCHED; 4]);
        assert_eq!(card.interrupt.status(), 1);
    }

    #[test]
    fn a_frame_fills_a_buffer_made_of_several_parts() {
        let mem = memory();
        let mut card = card(&mem);
        let parts = [
            (buffer(0), 12, true),
            (buffer(1), 40, true),
            (buffer(2), 100, true),
        ];
        card.receive.add_desc_chains(&chain(0, &parts), 0).unwrap();
        let arrived = frame(100, 7);
        card.wire
            .lock()
            .unwrap()
            .arriving
            .push_back(arrived.clone());

        card.net.process_queue(0).unwrap();

        assert_eq!(used_len(&mem, RECEIVE_USED, 0), 112);
        assert_eq!(bytes(&mem, buffer(0), 12), HEADER);
        assert_eq!(bytes(&mem, buffer(1), 40), arrived[..40]);
        assert_eq!(bytes(&mem, buffer(2), 60), arrived[40..]);
        assert_eq!(bytes(&mem, buffer(2) + 60, 4), [UNTOUCHED; 4]);
    }

    #[test]
    fn a_frame_too_long_for_its_buffer_is_dropped_and_the_next_arrives() {
        let mem = memory();
        let mut card = card(&mem);
        // Room for the header and 88 bytes.
        post_buffers(&card, 0, 2, 100);
        let fits = frame(88, 2);
        {
            let mut wire = card.wire.lock().unwrap();
            wire.arriving.push_back(frame(89, 1));
            wire.arriving.push_back(fits.clone());
        }

        card.net.process_queue(0).unwrap();

        assert_eq!(used(&mem, RECEIVE_USED), 2);
        // The buffer goes back unused, with nothing written to it.
        assert_eq!(used_len(&mem, RECEIVE_USED, 0), 0);
        assert_eq!(bytes(&mem, buffer(0), 100), [UNTOUCHED; 100]);
        assert_eq!(used_len(&mem, RECEIVE_USED, 1), 100);
        assert_eq!(bytes(&mem, buffer(1) + 12, 88), fits);
    }

    #[test]
    fn nothing_arriving_uses_no_buffer_and_raises_no_interrupt() {
        let mem = memory();
        let mut card = card(&mem);
        post_buffers(&card, 0, 4, BUFFER_LEN);

        assert!(!card.net.process_queue(0).unwrap());

        assert_eq!(used(&mem, RECEIVE_USED), 0);
        assert_eq!(card.interrupt.status(), 0);
    }

    #[test]
    fn frames_with_no_buffer_wait_and_arrive_in_order_once_there_is_one() {
        let mem = memory();
        let mut card = card(&mem);
        let frames: Vec<_> = (0..5)
            .map(|seed| frame(60 + usize::from(seed), seed))
            .collect();
        card.wire.lock().unwrap().arriving.extend(frames.clone());

        // No buffer at all: one frame is taken off the wire and held, and
        // the rest are left where they are.
        assert!(!card.net.process_queue(0).unwrap());
        assert_eq!(card.wire.lock().unwrap().arriving.len(), 4);
        assert_eq!(card.interrupt.status(), 0);
        // Asking again takes no more.
        card.net.process_queue(0).unwrap();
        assert_eq!(card.wire.lock().unwrap().arriving.len(), 4);
        assert_eq!(card.wire.lock().unwrap().asked, 1);

        // Two buffers: the held frame and the next. The third is held.
        post_buffers(&card, 0, 2, BUFFER_LEN);
        card.net.process_queue(0).unwrap();
        assert_eq!(used(&mem, RECEIVE_USED), 2);
        assert_eq!(card.wire.lock().unwrap().arriving.len(), 2);

        // Room for all the rest.
        post_buffers(&card, 2, 8, BUFFER_LEN);
        card.net.process_queue(0).unwrap();
        assert_eq!(used(&mem, RECEIVE_USED), 5);
        for (index, arrived) in (0_u16..).zip(&frames) {
            assert_eq!(
                bytes(&mem, buffer(index) + 12, arrived.len()),
                *arrived,
                "frame {index}"
            );
        }
    }

    #[test]
    fn a_pass_delivers_a_queue_of_frames_and_asks_to_be_called_again() {
        let mem = memory();
        let mut card = card(&mem);
        // The queue holds 16.
        post_buffers(&card, 0, 16, BUFFER_LEN);
        let frames: Vec<_> = (0..20).map(|seed| frame(60, seed)).collect();
        card.wire.lock().unwrap().arriving.extend(frames);

        assert!(card.net.process_queue(0).unwrap());

        assert_eq!(used(&mem, RECEIVE_USED), 16);
        // It stopped at its limit, not for want of a buffer: it took no
        // seventeenth frame to find out there was none.
        assert_eq!(card.wire.lock().unwrap().arriving.len(), 4);
        assert_eq!(card.interrupt.irqfd().read().unwrap(), 1);
    }

    #[test]
    fn a_frame_arriving_is_delivered_without_a_kick() {
        let mem = memory();
        let mut card = card(&mem);
        post_buffers(&card, 0, 4, BUFFER_LEN);
        let arrived = frame(60, 7);
        card.wire
            .lock()
            .unwrap()
            .arriving
            .push_back(arrived.clone());

        // What the event loop calls when the backend's descriptor becomes
        // readable.
        assert!(!card.net.process_event().unwrap());

        assert_eq!(used(&mem, RECEIVE_USED), 1);
        assert_eq!(bytes(&mem, buffer(0) + 12, 60), arrived);
        assert_eq!(card.interrupt.status(), 1);
    }

    #[test]
    fn a_frame_arriving_before_the_driver_is_up_waits_for_it() {
        let mem = memory();
        let fake = Fake::default();
        let wire = Arc::clone(&fake.0);
        let mut net = Net::new(MAC, Box::new(fake));
        wire.lock().unwrap().arriving.push_back(frame(60, 7));

        // Not running: the frame stays where it is.
        assert!(!net.process_event().unwrap());
        assert_eq!(wire.lock().unwrap().asked, 0);

        // The driver comes up, posts buffers and kicks.
        let (receive, _transmit, device_side) = queues(&mem);
        net.activate(Arc::clone(&mem), device_side, Interrupt::new().unwrap());
        let buffers = [RawDescriptor::from(Descriptor::new(
            buffer(0),
            BUFFER_LEN,
            WRITE,
            0,
        ))];
        receive.add_desc_chains(&buffers, 0).unwrap();
        net.process_queue(0).unwrap();
        assert_eq!(used(&mem, RECEIVE_USED), 1);
    }

    #[test]
    fn the_backends_descriptor_is_the_devices() {
        struct WithEvent;
        impl Backend for WithEvent {
            fn send(&mut self, _frame: &[u8]) -> io::Result<()> {
                Ok(())
            }
            fn receive(&mut self, _frame: &mut [u8]) -> io::Result<Option<usize>> {
                Ok(None)
            }
            fn event(&self) -> Option<RawFd> {
                Some(42)
            }
        }
        assert_eq!(Net::new(MAC, Box::new(WithEvent)).event(), Some(42));
        assert_eq!(Net::new(MAC, Box::new(Fake::default())).event(), None);
    }

    // The whole of receive against a real tap, with a driver that is slow
    // to post buffers: more frames than the tap itself will queue.
    #[test]
    fn a_flood_on_a_real_tap_is_delivered_in_order_and_the_card_still_works_after() {
        use super::tap::tests::{HostSide, is_test_frame, test_frame, test_tap};

        let Some(tap) = test_tap() else {
            return;
        };
        let Some(host) = HostSide::open() else {
            return;
        };
        let mem = memory();
        let mut net = Net::new(MAC, Box::new(tap));
        let (receive, _transmit, device_side) = queues(&mem);
        net.activate(Arc::clone(&mem), device_side, Interrupt::new().unwrap());

        // The host sends 1500 frames while the driver has no buffer
        // posted. The tap queues what it can and the host drops the rest.
        let sent: u16 = 1500;
        for number in 0..sent {
            let mut frame = test_frame(64, 0);
            frame[14..16].copy_from_slice(&number.to_be_bytes());
            host.send(&frame);
        }
        // The event loop's call: one frame is taken and held.
        assert!(!net.process_event().unwrap());
        assert_eq!(used(&mem, RECEIVE_USED), 0);

        // The driver posts 8 buffers at a time and kicks, until nothing
        // more comes. Frames of the host's own may be among them.
        // The mock cannot go round the ring, so the ring is written by
        // hand: after two 16-bit fields, flags and index, one 16-bit
        // descriptor number per slot. The same 8 descriptors each time.
        for slot in 0..8 {
            let buffer = Descriptor::new(buffer(slot), BUFFER_LEN, WRITE, 0);
            receive
                .desc_table()
                .store(slot, RawDescriptor::from(buffer))
                .unwrap();
        }
        let ring = receive.avail_addr().0;
        let mut numbers = Vec::new();
        let mut posted: u16 = 0;
        loop {
            for slot in 0..8 {
                let at = ring + 4 + u64::from((posted + slot) % 16) * 2;
                mem.write_obj(slot.to_le(), GuestAddress(at)).unwrap();
            }
            let index = posted.wrapping_add(8);
            mem.write_obj(index.to_le(), GuestAddress(ring + 2))
                .unwrap();
            net.process_queue(0).unwrap();
            let delivered = used(&mem, RECEIVE_USED).wrapping_sub(posted);
            for slot in 0..delivered {
                let frame = bytes(&mem, buffer(slot) + 12, 64);
                if is_test_frame(&frame) {
                    numbers.push(u16::from_be_bytes([frame[14], frame[15]]));
                }
            }
            if delivered < 8 {
                break;
            }
            posted += 8;
        }

        // Everything the tap queued came through, in the order sent, and
        // the first frames were not among the dropped.
        assert!(numbers.len() >= 500, "only {} arrived", numbers.len());
        assert!(numbers.len() < usize::from(sent), "the tap dropped nothing");
        assert!(numbers.is_sorted(), "{numbers:?}");
        assert_eq!(numbers[..3], [0, 1, 2]);

        // The tap ran dry with buffers still posted. A frame that comes
        // now is news, and is delivered on the event loop's call.
        let before = used(&mem, RECEIVE_USED);
        let mut last = test_frame(64, 0);
        last[14..16].copy_from_slice(&0xFFFF_u16.to_be_bytes());
        host.send(&last);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while used(&mem, RECEIVE_USED) == before {
            assert!(std::time::Instant::now() < deadline, "the frame never came");
            net.process_event().unwrap();
        }
    }

    #[test]
    fn a_reset_forgets_the_frame_it_was_holding() {
        let mem = memory();
        let mut card = card(&mem);
        card.wire.lock().unwrap().arriving.push_back(frame(60, 1));
        card.net.process_queue(0).unwrap();
        assert!(card.wire.lock().unwrap().arriving.is_empty());

        card.net.reset();
        // Not running: a kick does nothing.
        assert!(!card.net.process_queue(0).unwrap());
        assert!(!card.net.process_queue(1).unwrap());

        // Brought up again, the old frame does not turn up.
        let (receive, _transmit, device_side) = queues(&mem);
        card.net
            .activate(Arc::clone(&mem), device_side, Interrupt::new().unwrap());
        let buffers = [RawDescriptor::from(Descriptor::new(
            buffer(0),
            BUFFER_LEN,
            WRITE,
            0,
        ))];
        receive.add_desc_chains(&buffers, 0).unwrap();
        card.net.process_queue(0).unwrap();
        assert_eq!(used(&mem, RECEIVE_USED), 0);
    }

    #[test]
    fn a_queue_the_device_does_not_have_is_ignored() {
        let mem = memory();
        let mut card = card(&mem);
        assert!(!card.net.process_queue(2).unwrap());
    }

    #[test]
    fn a_device_given_one_queue_does_not_run() {
        let mem = memory();
        let mut net = Net::new(MAC, Box::new(Fake::default()));
        let only = MockSplitQueue::create(&*mem, GuestAddress(RECEIVE_QUEUE), 16);
        net.activate(
            Arc::clone(&mem),
            vec![only.create_queue().unwrap()],
            Interrupt::new().unwrap(),
        );
        assert!(net.running.is_none());
    }
}
