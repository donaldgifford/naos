// block.rs
//
// A virtio block device (virtio 1.2 section 5.2): a disk backed by a file on
// the host. The guest sees it as /dev/vda.
//
// The disk is an array of 512-byte sectors. The device tells the driver how
// many there are through its configuration space, and the driver then sends
// requests on one queue: read these sectors, write these sectors, flush.
//
// A request is laid out like this, and the device answers it by filling in
// the parts marked W:
//
//   header   16 bytes   R   what to do, and at which sector
//   data     n * 512    R for a write, W for a read
//   status   1 byte     W   0 = done, 1 = I/O error, 2 = not supported
//
// The status byte is always the last byte of the request, whatever came
// before it.
//
// There are two ways of serving requests, called engines:
//
//   block/uring.rs    The default. Requests are handed to the kernel
//                     through io_uring and answered when it finishes them,
//                     so a slow disk does not hold up the event loop.
//   block/engine.rs   One request at a time, each one waited for. Simple,
//                     and works where io_uring is not allowed.
//
// Either way a request that cannot be served is answered with an error
// status. Nothing a guest sends stops the VM.
//
//   block/request.rs  reading what a request asks for

pub mod direct;
pub mod engine;
pub mod request;
pub mod uring;

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;

use anyhow::{Context, Result};
use virtio_bindings::virtio_blk::VIRTIO_BLK_F_FLUSH;
use virtio_bindings::virtio_ids::VIRTIO_ID_BLOCK;
use virtio_queue::{Queue, Reader, Writer};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use self::direct::{Alignment, GuestBytes};
use self::engine::SyncEngine;
use self::request::{HEADER_LEN, Request};
use self::uring::{Buffers, MAX_IN_FLIGHT, UringEngine};
use super::device::{Interrupt, VirtioDevice};
use super::queue::{Buffer, Taken, return_request, serve_requests, take_requests};

/// The size of the device's queue. Linux sends one request per queue entry
/// at most, so this is also how many requests can be waiting at once.
const QUEUE_SIZE: u16 = 256;
// The asynchronous engine has a slot for each.
const _: () = assert!(QUEUE_SIZE as usize == MAX_IN_FLIGHT);

/// Status bytes: `VIRTIO_BLK_S_OK`, `VIRTIO_BLK_S_IOERR` and
/// `VIRTIO_BLK_S_UNSUPP`, which the bindings give as `u32`.
const STATUS_OK: u8 = 0;
const STATUS_IOERR: u8 = 1;
const STATUS_UNSUPP: u8 = 2;

/// What a running device holds, from `activate` to `reset`.
struct Running {
    mem: Arc<GuestMemoryMmap>,
    queue: Queue,
    interrupt: Interrupt,
}

/// How a disk serves its requests.
///
/// A definition file spells these as the flag does: `uring` and `sync`.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    /// Through `io_uring`, without waiting for each request.
    #[default]
    Uring,
    /// One request at a time, each one waited for.
    Sync,
}

/// Whether the host keeps its own copy of the image's data in memory.
///
/// A definition file spells these as the flag does: `buffered` and `direct`.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum CacheMode {
    /// It does: reads and writes go through the host's page cache.
    #[default]
    Buffered,
    /// It does not: they go straight to the storage (`O_DIRECT`).
    Direct,
}

enum Engine {
    Sync(SyncEngine),
    // Boxed: it is several times the size of the other one.
    Uring(Box<Async>),
}

/// The asynchronous engine, and what it needs for an image on direct I/O.
struct Async {
    uring: UringEngine<InFlight>,
    /// What direct I/O asks of a buffer, when the image is on it.
    direct: Option<Alignment>,
    /// Serves the requests whose buffers do not meet that, by copying
    /// through a buffer that does. It waits for each, which is the price of
    /// a guest that does not align its buffers; Linux aligns them.
    bounce: SyncEngine,
}

impl Async {
    /// Whether the kernel can do I/O on `buffers` as they are.
    fn takes(&self, buffers: &Buffers) -> bool {
        self.direct.is_none_or(|alignment| buffers.fit(alignment))
    }
}

/// What is remembered about a request while the kernel works on it.
#[derive(Debug, Clone, Copy)]
struct InFlight {
    /// The request's first descriptor, to return it with.
    head: u16,
    /// Where its status byte goes.
    status: GuestAddress,
    /// The size of its writable part, status byte included.
    room: usize,
}

/// A disk backed by a file.
pub struct Block {
    engine: Engine,
    running: Option<Running>,
}

impl Block {
    /// A disk over `image`, which must be open for reading and writing.
    ///
    /// The disk is as large as the file, rounded down to a whole sector.
    ///
    /// # Errors
    ///
    /// Fails if the file's size cannot be read, if `engine` is `Uring` and
    /// the host does not allow `io_uring`, or if `cache` is `Direct` and the
    /// image's storage cannot do direct I/O on 512-byte sectors.
    pub fn new(image: File, engine: EngineKind, cache: CacheMode) -> Result<Self> {
        let direct = match cache {
            CacheMode::Buffered => None,
            CacheMode::Direct => Some(direct::enable(&image).context(
                "Failed to switch the disk image to direct I/O. \
                 Pass --drive-cache buffered to do without it.",
            )?),
        };
        let sync =
            |image| SyncEngine::new(image).context("Failed to read the size of the disk image");
        let engine = match engine {
            EngineKind::Sync => Engine::Sync(sync(image)?),
            EngineKind::Uring => {
                // A second handle on the same open file, direct or not.
                let second = image
                    .try_clone()
                    .context("Failed to duplicate the disk image's file descriptor")?;
                Engine::Uring(Box::new(Async {
                    uring: UringEngine::new(image).context(
                        "Failed to set up io_uring for the disk. \
                         Pass --drive-engine sync to do without it.",
                    )?,
                    direct,
                    bounce: sync(second)?,
                }))
            }
        };
        Ok(Self {
            engine,
            running: None,
        })
    }

    /// The size of the disk in sectors.
    fn capacity(&self) -> u64 {
        match &self.engine {
            Engine::Sync(engine) => engine.capacity(),
            Engine::Uring(engine) => engine.uring.capacity(),
        }
    }
}

/// Do what one request asks, and return its status byte.
///
/// `input` is the request's readable part, from the header on. `data` is its
/// writable part without the status byte: `data_room` bytes.
fn serve(engine: &mut SyncEngine, input: &mut Reader, data: &mut Writer, data_room: usize) -> u8 {
    let mut header = [0_u8; HEADER_LEN];
    if input.read_exact(&mut header).is_err() {
        // A header cut short. There is no telling what was wanted.
        return STATUS_IOERR;
    }
    let done = match request::parse(header, input.available_bytes(), data_room) {
        Request::Unsupported => return STATUS_UNSUPP,
        Request::Read { sector, len } => engine.read(sector, len, data),
        Request::Write { sector, len } => engine.write(sector, len, input),
        Request::Flush => engine.flush(),
    };
    status_of(&done)
}

/// The status byte for a read, write or flush the host has tried.
fn status_of(done: &io::Result<()>) -> u8 {
    // An error is a range off the disk, or something the host could not
    // do. Either way the driver is told and the guest carries on.
    if done.is_ok() {
        STATUS_OK
    } else {
        STATUS_IOERR
    }
}

/// Serve the waiting requests one at a time, each one finished before the
/// next is looked at.
fn serve_pass(engine: &mut SyncEngine, running: &mut Running) -> Result<bool> {
    let served = serve_requests(&mut running.queue, &running.mem, |input, answer| {
        let room = answer.available_bytes();
        // The status goes in the last writable byte. Cut it off, so that
        // a read cannot run into it.
        let Some(data_room) = room.checked_sub(1) else {
            // No room for a status byte. There is nothing to say.
            return 0;
        };
        let Ok(mut status) = answer.split_at(data_room) else {
            return 0;
        };
        let outcome = serve(engine, input, answer, data_room);
        let _ = status.write_all(&[outcome]);
        // The whole room counts as written, as other device models
        // report it: the status byte sits at its end.
        room
    })?;
    if served.requests > 0 {
        running
            .interrupt
            .signal_used_buffer()
            .context("Failed to interrupt the guest")?;
    }
    Ok(served.more)
}

/// Take the status byte off the end of a request's writable buffers.
/// Returns the buffers that are left, for data, and where the byte is.
///
/// Returns `None` if there is no writable byte at all.
fn split_status(writable: &[Buffer]) -> Option<(Vec<Buffer>, GuestAddress)> {
    let last = writable.iter().rposition(|buffer| buffer.len > 0)?;
    let mut data = writable[..=last].to_vec();
    let end = &mut data[last];
    end.len -= 1;
    // In guest memory, so the address cannot overflow: the queue code
    // checked the whole buffer.
    let status = GuestAddress(end.addr.0 + u64::from(end.len));
    Some((data, status))
}

/// Read the header off the front of a request's readable buffers. Returns
/// it, and the buffers that are left: the data of a write.
///
/// Returns `None` if the header is cut short.
fn split_header(
    mem: &GuestMemoryMmap,
    readable: &[Buffer],
) -> Option<([u8; HEADER_LEN], Vec<Buffer>)> {
    let mut header = [0_u8; HEADER_LEN];
    let mut filled = 0;
    let mut payload = Vec::new();
    for buffer in readable {
        let take = (HEADER_LEN - filled).min(buffer.len as usize);
        mem.read_slice(&mut header[filled..filled + take], buffer.addr)
            .ok()?;
        filled += take;
        // `take` is at most 16, and at most the buffer's length.
        let taken = u32::try_from(take).ok()?;
        payload.push(Buffer {
            addr: GuestAddress(buffer.addr.0 + u64::from(taken)),
            len: buffer.len - taken,
        });
    }
    (filled == HEADER_LEN).then_some((header, payload))
}

/// Start one request on the asynchronous engine.
///
/// Returns `None` if the kernel now has it. Returns the number of bytes
/// written if it was answered here and now, which is every case but a read,
/// write or flush that could be started.
fn start(engine: &mut Async, mem: &Arc<GuestMemoryMmap>, request: &Taken) -> Option<usize> {
    let Some((data, status)) = split_status(&request.writable) else {
        // No room for a status byte. There is nothing to say.
        return Some(0);
    };
    let room = request.writable.iter().map(|b| b.len as usize).sum();
    let tag = InFlight {
        head: request.head,
        status,
        room,
    };
    // The whole room counts as written, as in the synchronous engine.
    let answer = |code: u8| {
        let _ = mem.write_obj(code, status);
        Some(room)
    };

    let Some((header, payload)) = split_header(mem, &request.readable) else {
        return answer(STATUS_IOERR);
    };
    let payload_len = payload.iter().map(|b| b.len as usize).sum();
    let started = match request::parse(header, payload_len, room - 1) {
        Request::Unsupported => return answer(STATUS_UNSUPP),
        Request::Read { sector, len } => match Buffers::new(mem, &data) {
            Some(buffers) if engine.takes(&buffers) => engine.uring.read(tag, sector, buffers),
            // Direct I/O, and buffers the kernel would refuse.
            Some(_) => {
                let mut out = GuestBytes::new(mem, &data);
                return answer(status_of(&engine.bounce.read(sector, len, &mut out)));
            }
            None => Err(tag),
        },
        Request::Write { sector, len } => match Buffers::new(mem, &payload) {
            Some(buffers) if engine.takes(&buffers) => engine.uring.write(tag, sector, buffers),
            Some(_) => {
                let mut input = GuestBytes::new(mem, &payload);
                return answer(status_of(&engine.bounce.write(sector, len, &mut input)));
            }
            None => Err(tag),
        },
        Request::Flush => engine.uring.flush(tag),
    };
    match started {
        Ok(()) => None,
        Err(_) => answer(STATUS_IOERR),
    }
}

/// Hand as many waiting requests to the kernel as it has room for.
fn start_pass(engine: &mut Async, running: &mut Running) -> Result<bool> {
    let room = MAX_IN_FLIGHT - engine.uring.in_flight();
    let mut answered = false;
    let mem = &running.mem;
    let taken = take_requests(&mut running.queue, mem, room, |request| {
        let now = start(engine, mem, &request);
        answered |= now.is_some();
        now
    });
    // Whatever was started goes to the kernel, even if the queue then
    // turned out to be unusable.
    engine
        .uring
        .submit()
        .context("Failed to submit disk requests to io_uring")?;
    let taken = taken?;
    if answered {
        running
            .interrupt
            .signal_used_buffer()
            .context("Failed to interrupt the guest")?;
    }
    // Stopped at the limit with room left: there may be more to take.
    // With no room left, the next completion comes back here.
    Ok(taken.more && engine.uring.in_flight() < MAX_IN_FLIGHT)
}

/// Return the requests the kernel has finished to the driver.
fn finish(running: &mut Running, done: &[(InFlight, bool)]) -> Result<()> {
    for (request, ok) in done {
        // A host error, or a short read or write. The driver is told and
        // the guest carries on.
        let code = if *ok { STATUS_OK } else { STATUS_IOERR };
        let _ = running.mem.write_obj(code, request.status);
        return_request(&mut running.queue, &running.mem, request.head, request.room)?;
    }
    if !done.is_empty() {
        running
            .interrupt
            .signal_used_buffer()
            .context("Failed to interrupt the guest")?;
    }
    Ok(())
}

impl VirtioDevice for Block {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_BLOCK
    }

    fn device_features(&self) -> u64 {
        // FLUSH: the driver may ask for written data to be made durable.
        // Without it the driver assumes every write already is.
        1 << VIRTIO_BLK_F_FLUSH
    }

    fn ack_features(&mut self, _features: u64) {}

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // `struct virtio_blk_config` starts with the capacity, 8 bytes,
        // little-endian. Every later field belongs to a feature this device
        // does not offer, and reads as zero.
        let capacity = self.capacity().to_le_bytes();
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = start
                .checked_add(index)
                .and_then(|index| capacity.get(index))
                .copied()
                .unwrap_or(0);
        }
    }

    // Nothing in the configuration space is writable.
    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    fn activate(&mut self, mem: Arc<GuestMemoryMmap>, queues: Vec<Queue>, interrupt: Interrupt) {
        // The transport passes one queue per entry of `queue_max_sizes`.
        self.running = queues.into_iter().next().map(|queue| Running {
            mem,
            queue,
            interrupt,
        });
    }

    fn process_queue(&mut self, _index: usize) -> Result<bool> {
        let Some(running) = &mut self.running else {
            return Ok(false);
        };
        match &mut self.engine {
            Engine::Sync(engine) => serve_pass(engine, running),
            Engine::Uring(engine) => start_pass(engine, running),
        }
    }

    fn event(&self) -> Option<RawFd> {
        match &self.engine {
            Engine::Sync(_) => None,
            Engine::Uring(engine) => Some(engine.uring.event().as_raw_fd()),
        }
    }

    // The kernel has finished some requests.
    fn process_event(&mut self) -> Result<bool> {
        let (Engine::Uring(engine), Some(running)) = (&mut self.engine, &mut self.running) else {
            return Ok(false);
        };
        // Before looking, not after: a completion that arrives while this
        // looks then signals again, and is not lost. It fails when nothing
        // was signalled, which is fine.
        let _ = engine.uring.event().read();
        finish(running, &engine.uring.completed())?;
        // There is room again for requests that had to wait.
        start_pass(engine, running)
    }

    // Requests the kernel has not finished would be written into the
    // guest's memory while it is paused. Wait for them, and answer them:
    // the driver finds the answers when the guest runs again.
    fn quiesce(&mut self) -> Result<()> {
        let (Engine::Uring(engine), Some(running)) = (&mut self.engine, &mut self.running) else {
            return Ok(());
        };
        finish(running, &engine.uring.drain())
    }

    fn reset(&mut self) {
        if let Engine::Uring(engine) = &mut self.engine {
            // The driver may reuse its buffers as soon as the reset is
            // over, so the kernel has to be done with them first. This
            // waits for the disk, on the vCPU thread: a reset is rare, and
            // there is no later moment at which it would be safe.
            // The results have nowhere to go: the queue is gone.
            engine.uring.drain();
        }
        self.running = None;
    }
}

#[cfg(test)]
pub mod tests {
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use virtio_queue::desc::RawDescriptor;
    use virtio_queue::desc::split::Descriptor;
    use virtio_queue::mock::MockSplitQueue;
    use virtio_queue::{Queue, QueueT};
    use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

    use super::direct::tests::direct_image;
    use super::uring::tests::wait_for;
    use super::{Block, CacheMode, EngineKind, uring};
    use crate::virtio::device::{Interrupt, VirtioDevice};

    /// A file of `len` bytes that goes away when it is closed.
    pub fn image(len: u64) -> File {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "naos-block-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        // Unlinked now, deleted when the last handle closes.
        std::fs::remove_file(&path).unwrap();
        file.set_len(len).unwrap();
        file
    }

    fn config(block: &Block, offset: u64, len: usize) -> Vec<u8> {
        let mut data = vec![0xAA; len];
        block.read_config(offset, &mut data);
        data
    }

    #[test]
    fn the_status_bytes_match_the_specification() {
        use virtio_bindings::virtio_blk as spec;
        assert_eq!(u32::from(super::STATUS_OK), spec::VIRTIO_BLK_S_OK);
        assert_eq!(u32::from(super::STATUS_IOERR), spec::VIRTIO_BLK_S_IOERR);
        assert_eq!(u32::from(super::STATUS_UNSUPP), spec::VIRTIO_BLK_S_UNSUPP);
        assert_eq!(
            (READ, WRITE_REQUEST, FLUSH),
            (
                spec::VIRTIO_BLK_T_IN,
                spec::VIRTIO_BLK_T_OUT,
                spec::VIRTIO_BLK_T_FLUSH
            )
        );
        assert_eq!(GET_ID, spec::VIRTIO_BLK_T_GET_ID);
    }

    #[test]
    fn it_is_a_block_device_with_one_queue_that_offers_flush() {
        let block = Block::new(image(4096), EngineKind::Sync, CacheMode::Buffered).unwrap();
        assert_eq!(block.device_type(), 2);
        assert_eq!(block.queue_max_sizes(), [256]);
        assert_eq!(block.device_features(), 1 << 9);
    }

    #[test]
    fn the_capacity_is_the_file_size_in_sectors() {
        let block = Block::new(
            image(8 * 1024 * 1024),
            EngineKind::Sync,
            CacheMode::Buffered,
        )
        .unwrap();
        assert_eq!(config(&block, 0, 8), 16384_u64.to_le_bytes());
        // The driver may read it in two halves, or a byte at a time.
        assert_eq!(config(&block, 0, 4), 16384_u32.to_le_bytes());
        assert_eq!(config(&block, 4, 4), [0; 4]);
        assert_eq!(config(&block, 1, 1), [0x40]);
    }

    #[test]
    fn a_partial_last_sector_is_not_part_of_the_disk() {
        for (len, sectors) in [(0, 0_u64), (511, 0), (512, 1), (1023, 1), (1024, 2)] {
            let block = Block::new(image(len), EngineKind::Sync, CacheMode::Buffered).unwrap();
            assert_eq!(config(&block, 0, 8), sectors.to_le_bytes(), "{len}");
        }
    }

    #[test]
    fn the_rest_of_the_config_space_reads_as_zero() {
        // A size with every byte of the capacity set, to tell it from zero.
        let block = Block::new(image(0x0101 * 512), EngineKind::Sync, CacheMode::Buffered).unwrap();
        assert_eq!(config(&block, 8, 52), [0; 52]);
        // A read that starts in the capacity and runs past it.
        assert_eq!(config(&block, 6, 4), [0, 0, 0, 0]);
        assert_eq!(config(&block, 0, 10), [1, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(config(&block, u64::MAX, 2), [0, 0]);
    }

    #[test]
    fn a_config_write_changes_nothing() {
        let mut block = Block::new(image(4096), EngineKind::Sync, CacheMode::Buffered).unwrap();
        block.write_config(0, &[0xFF; 8]);
        assert_eq!(config(&block, 0, 8), 8_u64.to_le_bytes());
    }

    /// Descriptor flags: another descriptor follows, and the device may
    /// write to this buffer.
    const NEXT: u16 = 1;
    const WRITE: u16 = 2;

    /// Where the tests put a request's parts in guest memory.
    const HEADER: u64 = 0x4000;
    const DATA: u64 = 0x5000;
    const STATUS: u64 = 0x9000;
    /// What the room for an answer holds before the device writes to it.
    const UNTOUCHED: u8 = 0xEE;

    fn memory() -> Arc<GuestMemoryMmap> {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1_0000)]).unwrap();
        mem.write_slice(&vec![UNTOUCHED; 0x4001], GuestAddress(DATA))
            .unwrap();
        Arc::new(mem)
    }

    /// Write a request header at `HEADER`.
    fn header(mem: &GuestMemoryMmap, request_type: u32, sector: u64) {
        let mut bytes = [0_u8; 16];
        bytes[..4].copy_from_slice(&request_type.to_le_bytes());
        bytes[8..].copy_from_slice(&sector.to_le_bytes());
        mem.write_slice(&bytes, GuestAddress(HEADER)).unwrap();
    }

    /// One request, as descriptors: a buffer and whether it is writable.
    /// Each chains to the next.
    fn chain(parts: &[(u64, u32, bool)]) -> Vec<RawDescriptor> {
        let last = parts.len() - 1;
        parts
            .iter()
            .enumerate()
            .map(|(index, &(addr, len, writable))| {
                let mut flags = if writable { WRITE } else { 0 };
                if index < last {
                    flags |= NEXT;
                }
                let next = u16::try_from(index + 1).unwrap();
                RawDescriptor::from(Descriptor::new(addr, len, flags, next))
            })
            .collect()
    }

    /// Serve one request on a fresh queue, and return what the device
    /// reported as written.
    fn serve_one(block: &mut Block, mem: &Arc<GuestMemoryMmap>, parts: &[(u64, u32, bool)]) -> u32 {
        let vq = MockSplitQueue::new(&**mem, 16);
        vq.add_desc_chains(&chain(parts), 0).unwrap();
        let interrupt = Interrupt::new().unwrap();
        block.activate(
            Arc::clone(mem),
            vec![vq.create_queue().unwrap()],
            interrupt.clone(),
        );
        assert!(!block.process_queue(0).unwrap());
        // A request the kernel was given comes back through the device's
        // eventfd, as it would on the event loop.
        if let Some(event) = block.event() {
            while u16::from_le(vq.used().idx().load()) == 0 {
                wait_for(event);
                assert!(!block.process_event().unwrap());
            }
        }
        block.reset();

        assert_eq!(u16::from_le(vq.used().idx().load()), 1);
        assert_eq!(interrupt.status(), 1);
        let element = vq.used().ring().ref_at(0).unwrap().load();
        assert_eq!(element.id(), 0);
        element.len()
    }

    fn byte(mem: &GuestMemoryMmap, addr: u64) -> u8 {
        mem.read_obj(GuestAddress(addr)).unwrap()
    }

    fn bytes(mem: &GuestMemoryMmap, addr: u64, len: usize) -> Vec<u8> {
        let mut data = vec![0_u8; len];
        mem.read_slice(&mut data, GuestAddress(addr)).unwrap();
        data
    }

    /// A disk for each engine and cache mode this host can run, so that
    /// every test of a request holds for all of them.
    fn disks(sectors: u8) -> Vec<(Block, File)> {
        let mut kinds = vec![EngineKind::Sync];
        if uring::tests::available() {
            kinds.push(EngineKind::Uring);
        }
        let mut caches = vec![CacheMode::Buffered];
        if direct_image(512).is_some() {
            caches.push(CacheMode::Direct);
        }
        let mut disks = Vec::new();
        for &kind in &kinds {
            for &cache in &caches {
                disks.push(numbered(sectors, kind, cache));
            }
        }
        disks
    }

    /// An image of `sectors` sectors where every byte is its sector's
    /// number, and a second handle to look at it with.
    fn numbered(sectors: u8, kind: EngineKind, cache: CacheMode) -> (Block, File) {
        let file = image(u64::from(sectors) * 512);
        for sector in 0..sectors {
            file.write_all_at(&[sector; 512], u64::from(sector) * 512)
                .unwrap();
        }
        // Opened afresh, not cloned: a clone would turn direct with the
        // disk's handle, and the tests read through it with any buffer.
        let check = File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        (Block::new(file, kind, cache).unwrap(), check)
    }

    const READ: u32 = 0;
    const WRITE_REQUEST: u32 = 1;
    const FLUSH: u32 = 4;
    const GET_ID: u32 = 8;

    #[test]
    fn a_read_fills_the_room_with_the_sectors_asked_for() {
        for (mut block, _) in disks(8) {
            let mem = memory();
            header(&mem, READ, 2);
            let written = serve_one(
                &mut block,
                &mem,
                &[(HEADER, 16, false), (DATA, 1024, true), (STATUS, 1, true)],
            );
            assert_eq!(written, 1025);
            assert_eq!(bytes(&mem, DATA, 512), [2; 512]);
            assert_eq!(bytes(&mem, DATA + 512, 512), [3; 512]);
            assert_eq!(byte(&mem, DATA + 1024), UNTOUCHED);
            assert_eq!(byte(&mem, STATUS), 0);
        }
    }

    #[test]
    fn a_read_may_be_scattered_and_share_a_buffer_with_the_status() {
        for (mut block, _) in disks(8) {
            let mem = memory();
            header(&mem, READ, 6);
            // Two sectors over three buffers, the last of which also holds the
            // status byte. The header is in two pieces too.
            let written = serve_one(
                &mut block,
                &mem,
                &[
                    (HEADER, 4, false),
                    (HEADER + 4, 12, false),
                    (DATA, 100, true),
                    (DATA + 0x1000, 412, true),
                    (DATA + 0x2000, 513, true),
                ],
            );
            assert_eq!(written, 1025);
            assert_eq!(bytes(&mem, DATA, 100), [6; 100]);
            assert_eq!(bytes(&mem, DATA + 0x1000, 412), [6; 412]);
            assert_eq!(bytes(&mem, DATA + 0x2000, 512), [7; 512]);
            assert_eq!(byte(&mem, DATA + 0x2000 + 512), 0);
        }
    }

    #[test]
    fn a_write_lands_on_the_image_at_its_sector() {
        for (mut block, check) in disks(8) {
            let mem = memory();
            header(&mem, WRITE_REQUEST, 5);
            mem.write_slice(&[0xAB; 1024], GuestAddress(DATA)).unwrap();
            let written = serve_one(
                &mut block,
                &mem,
                &[(HEADER, 16, false), (DATA, 1024, false), (STATUS, 1, true)],
            );
            // Only the status byte is the device's to write.
            assert_eq!(written, 1);
            assert_eq!(byte(&mem, STATUS), 0);

            let mut whole = [0_u8; 8 * 512];
            check.read_exact_at(&mut whole, 0).unwrap();
            for (sector, data) in whole.chunks(512).enumerate() {
                let expected = if sector == 5 || sector == 6 {
                    0xAB
                } else {
                    u8::try_from(sector).unwrap()
                };
                assert_eq!(data, [expected; 512], "sector {sector}");
            }
        }
    }

    #[test]
    fn a_flush_is_answered_with_ok() {
        for (mut block, _) in disks(8) {
            let mem = memory();
            header(&mem, FLUSH, 0);
            let written = serve_one(&mut block, &mem, &[(HEADER, 16, false), (STATUS, 1, true)]);
            assert_eq!(written, 1);
            assert_eq!(byte(&mem, STATUS), 0);
        }
    }

    #[test]
    fn a_request_type_the_device_does_not_serve_is_unsupported() {
        for (mut block, _) in disks(8) {
            let mem = memory();
            for request_type in [GET_ID, 2, 11, u32::MAX] {
                header(&mem, request_type, 0);
                serve_one(
                    &mut block,
                    &mem,
                    &[(HEADER, 16, false), (DATA, 512, true), (STATUS, 1, true)],
                );
                assert_eq!(byte(&mem, STATUS), 2, "type {request_type}");
                assert_eq!(bytes(&mem, DATA, 512), [UNTOUCHED; 512]);
            }
        }
    }

    #[test]
    fn a_request_outside_the_disk_is_an_io_error_and_changes_nothing() {
        for (mut block, check) in disks(8) {
            let mem = memory();
            let image_before = {
                let mut whole = [0_u8; 8 * 512];
                check.read_exact_at(&mut whole, 0).unwrap();
                whole
            };
            // Past the end, straddling the end, and a sector number that would
            // overflow as a byte offset.
            for sector in [8, 7, u64::MAX, u64::MAX / 512 + 1] {
                header(&mem, READ, sector);
                serve_one(
                    &mut block,
                    &mem,
                    &[(HEADER, 16, false), (DATA, 1024, true), (STATUS, 1, true)],
                );
                assert_eq!(byte(&mem, STATUS), 1, "read at {sector}");
                assert_eq!(bytes(&mem, DATA, 1024), [UNTOUCHED; 1024]);

                header(&mem, WRITE_REQUEST, sector);
                serve_one(
                    &mut block,
                    &mem,
                    &[(HEADER, 16, false), (DATA, 1024, false), (STATUS, 1, true)],
                );
                assert_eq!(byte(&mem, STATUS), 1, "write at {sector}");
            }
            let mut image_after = [0_u8; 8 * 512];
            check.read_exact_at(&mut image_after, 0).unwrap();
            assert_eq!(image_before, image_after);
            assert_eq!(check.metadata().unwrap().len(), 8 * 512);
        }
    }

    #[test]
    fn data_that_is_not_whole_sectors_is_an_io_error() {
        for (mut block, _) in disks(8) {
            let mem = memory();
            header(&mem, READ, 0);
            serve_one(
                &mut block,
                &mem,
                &[(HEADER, 16, false), (DATA, 500, true), (STATUS, 1, true)],
            );
            assert_eq!(byte(&mem, STATUS), 1);
        }
    }

    #[test]
    fn a_header_cut_short_is_an_io_error() {
        for (mut block, _) in disks(8) {
            let mem = memory();
            header(&mem, READ, 0);
            let written = serve_one(
                &mut block,
                &mem,
                &[(HEADER, 15, false), (DATA, 512, true), (STATUS, 1, true)],
            );
            assert_eq!(written, 513);
            assert_eq!(byte(&mem, STATUS), 1);
            assert_eq!(bytes(&mem, DATA, 512), [UNTOUCHED; 512]);
        }
    }

    #[test]
    fn a_request_with_no_room_for_a_status_is_returned_empty() {
        for (mut block, check) in disks(8) {
            let mem = memory();
            header(&mem, WRITE_REQUEST, 0);
            let written = serve_one(&mut block, &mem, &[(HEADER, 16, false), (DATA, 512, false)]);
            assert_eq!(written, 0);
            // And the write was not done: the driver could not have been told.
            let mut first = [0xFF_u8; 512];
            check.read_exact_at(&mut first, 0).unwrap();
            assert_eq!(first, [0; 512]);
        }
    }

    #[test]
    fn nothing_is_served_before_activation_or_after_a_reset() {
        for (mut block, _) in disks(8) {
            let mem = memory();
            assert!(!block.process_queue(0).unwrap());
            header(&mem, FLUSH, 0);
            serve_one(&mut block, &mem, &[(HEADER, 16, false), (STATUS, 1, true)]);
            // `serve_one` resets the device, which lets go of guest memory.
            assert_eq!(Arc::strong_count(&mem), 1);
            assert!(!block.process_queue(0).unwrap());
        }
    }

    /// A running disk on the asynchronous engine, with `requests` read
    /// requests of one sector each waiting on its queue. Request `n` reads
    /// sector `n % 8` into the 512 bytes at `DATA + n * 0x1000`, which is a
    /// page boundary, with its status byte right after.
    fn uring_disk_with_reads(
        mem: &Arc<GuestMemoryMmap>,
        requests: u16,
        cache: CacheMode,
    ) -> (Block, MockSplitQueue<'_, GuestMemoryMmap>, Interrupt) {
        let (mut block, _) = numbered(8, EngineKind::Uring, cache);
        let vq = MockSplitQueue::create(&**mem, GuestAddress(0x20_0000), 256);
        for n in 0..requests {
            let header = 0x10_0000 + u64::from(n) * 16;
            let mut bytes = [0_u8; 16];
            bytes[8..].copy_from_slice(&u64::from(n % 8).to_le_bytes());
            mem.write_slice(&bytes, GuestAddress(header)).unwrap();
            let data = DATA + u64::from(n) * 0x1000;
            let descriptors = [
                RawDescriptor::from(Descriptor::new(header, 16, NEXT, n * 2 + 1)),
                RawDescriptor::from(Descriptor::new(data, 513, WRITE, 0)),
            ];
            vq.add_desc_chains(&descriptors, n * 2).unwrap();
        }
        let interrupt = Interrupt::new().unwrap();
        let mut queue: Queue = vq.create_queue().unwrap();
        // Clear of the available ring, which the mock puts too close.
        queue.set_used_ring_address(Some(0x30_0000), None);
        block.activate(Arc::clone(mem), vec![queue], interrupt.clone());
        (block, vq, interrupt)
    }

    fn big_memory() -> Arc<GuestMemoryMmap> {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x40_0000)]).unwrap();
        // Where the requests' answers go.
        mem.write_slice(&vec![UNTOUCHED; 0x7_0000], GuestAddress(DATA))
            .unwrap();
        Arc::new(mem)
    }

    /// How many requests the device has returned, read from the used ring
    /// at `0x30_0000`.
    fn returned(mem: &GuestMemoryMmap) -> u16 {
        u16::from_le(mem.read_obj(GuestAddress(0x30_0002)).unwrap())
    }

    #[test]
    fn requests_given_to_the_kernel_come_back_through_the_event() {
        if !uring::tests::available() {
            return;
        }
        let mem = big_memory();
        let (mut block, _vq, interrupt) = uring_disk_with_reads(&mem, 100, CacheMode::Buffered);
        let event = block.event().unwrap();

        assert!(!block.process_queue(0).unwrap());
        while returned(&mem) < 100 {
            wait_for(event);
            assert!(!block.process_event().unwrap());
        }
        assert_eq!(interrupt.status(), 1);
        for n in 0..100_u64 {
            let data = DATA + n * 0x1000;
            let sector = u8::try_from(n % 8).unwrap();
            assert_eq!(bytes(&mem, data, 512), [sector; 512], "request {n}");
            assert_eq!(byte(&mem, data + 512), 0, "status of request {n}");
        }
        // Each was returned once, with its whole room as the length. The
        // kernel may finish them in any order.
        let mut heads: Vec<u32> = (0..100_u64)
            .map(|n| {
                let entry = GuestAddress(0x30_0004 + n * 8);
                let (head, len): (u32, u32) = (
                    mem.read_obj(entry).unwrap(),
                    mem.read_obj(GuestAddress(entry.0 + 4)).unwrap(),
                );
                assert_eq!(u32::from_le(len), 513);
                u32::from_le(head)
            })
            .collect();
        heads.sort_unstable();
        let expected: Vec<u32> = (0..100).map(|n| n * 2).collect();
        assert_eq!(heads, expected);
    }

    #[test]
    fn a_reset_waits_for_the_kernel_and_returns_nothing() {
        if !uring::tests::available() {
            return;
        }
        let mem = big_memory();
        let (mut block, _vq, interrupt) = uring_disk_with_reads(&mem, 50, CacheMode::Buffered);
        assert!(!block.process_queue(0).unwrap());
        block.reset();

        // Nothing still holds guest memory: the kernel is done with it.
        assert_eq!(Arc::strong_count(&mem), 1);
        // The driver asked for a reset, not for answers. What the kernel
        // had not been seen to finish was dropped.
        let returned = returned(&mem);
        assert!(returned <= 50);
        assert_eq!(interrupt.status(), u32::from(returned > 0));
        assert!(!block.process_event().unwrap());
        assert_eq!(self::returned(&mem), returned);
    }

    #[test]
    fn requests_beyond_what_the_engine_holds_wait_for_room() {
        if !uring::tests::available() {
            return;
        }
        let mem = big_memory();
        let (mut block, vq, _interrupt) = uring_disk_with_reads(&mem, 1, CacheMode::Buffered);
        let event = block.event().unwrap();
        // Not what a driver may do: the same request made available again
        // and again while it is still being worked on. Every slot of the
        // available ring names it.
        let ring = vq.avail_addr().0 + 4;
        for slot in 0..256_u64 {
            mem.write_obj(0_u16, GuestAddress(ring + slot * 2)).unwrap();
        }
        let offer = |total: u16| {
            mem.write_obj(total.to_le(), GuestAddress(vq.avail_addr().0 + 2))
                .unwrap();
        };

        // A queue's worth fills the engine. Nothing has been collected
        // from the kernel yet, so nothing has been returned.
        offer(256);
        assert!(!block.process_queue(0).unwrap());
        assert_eq!(returned(&mem), 0);
        // A second queue's worth has to wait: the engine has no room, and
        // the kick neither takes any of it nor asks to be called again.
        offer(512);
        assert!(!block.process_queue(0).unwrap());
        assert_eq!(returned(&mem), 0);

        // Completions make room, and the rest is taken from there with no
        // further kick.
        // A device that asks to be called again is, without waiting for
        // news, as the event loop would.
        let mut again = false;
        while returned(&mem) < 512 {
            if !again {
                wait_for(event);
            }
            again = block.process_event().unwrap();
        }
        assert_eq!(bytes(&mem, DATA, 512), [0; 512]);
        assert_eq!(byte(&mem, DATA + 512), 0);
        block.reset();
        assert_eq!(Arc::strong_count(&mem), 1);
    }

    #[test]
    fn on_direct_io_aligned_requests_go_to_the_kernel_as_they_are() {
        if !uring::tests::available() || direct_image(512).is_none() {
            return;
        }
        let mem = big_memory();
        // Each request's data is one sector at a page boundary.
        let (mut block, _vq, _interrupt) = uring_disk_with_reads(&mem, 20, CacheMode::Direct);
        let event = block.event().unwrap();

        assert!(!block.process_queue(0).unwrap());
        // None was answered on the spot: all twenty are with the kernel.
        assert_eq!(returned(&mem), 0);
        while returned(&mem) < 20 {
            wait_for(event);
            assert!(!block.process_event().unwrap());
        }
        for n in 0..20_u64 {
            let data = DATA + n * 0x1000;
            let sector = u8::try_from(n % 8).unwrap();
            assert_eq!(bytes(&mem, data, 512), [sector; 512], "request {n}");
            assert_eq!(byte(&mem, data + 512), 0, "status of request {n}");
        }
    }

    #[test]
    fn on_direct_io_a_request_with_unaligned_buffers_is_copied_and_answered_at_once() {
        if !uring::tests::available() || direct_image(512).is_none() {
            return;
        }
        let (mut block, check) = numbered(8, EngineKind::Uring, CacheMode::Direct);
        let mem = memory();
        let vq = MockSplitQueue::new(&*mem, 16);
        // A write of sector 2 from two buffers of 100 and 412 bytes, then a
        // read of it back into buffers of 412 and 100. No storage does
        // direct I/O on 100 bytes.
        header(&mem, WRITE_REQUEST, 2);
        mem.write_slice(&[0xAB; 100], GuestAddress(DATA)).unwrap();
        mem.write_slice(&[0xCD; 412], GuestAddress(DATA + 0x1000))
            .unwrap();
        let mut read_header = [0_u8; 16];
        read_header[8] = 2;
        mem.write_slice(&read_header, GuestAddress(HEADER + 0x100))
            .unwrap();
        let mut descriptors = chain(&[
            (HEADER, 16, false),
            (DATA, 100, false),
            (DATA + 0x1000, 412, false),
            (STATUS, 1, true),
        ]);
        descriptors.extend([
            RawDescriptor::from(Descriptor::new(HEADER + 0x100, 16, NEXT, 5)),
            RawDescriptor::from(Descriptor::new(DATA + 0x2000, 412, NEXT | WRITE, 6)),
            RawDescriptor::from(Descriptor::new(DATA + 0x3000, 100, NEXT | WRITE, 7)),
            RawDescriptor::from(Descriptor::new(STATUS + 1, 1, WRITE, 0)),
        ]);
        vq.add_desc_chains(&descriptors, 0).unwrap();
        let interrupt = Interrupt::new().unwrap();
        block.activate(
            Arc::clone(&mem),
            vec![vq.create_queue().unwrap()],
            interrupt.clone(),
        );

        assert!(!block.process_queue(0).unwrap());
        // Both are back already, with no completion to wait for.
        assert_eq!(u16::from_le(vq.used().idx().load()), 2);
        assert_eq!(interrupt.status(), 1);
        assert_eq!((byte(&mem, STATUS), byte(&mem, STATUS + 1)), (0, 0));

        let mut sector = [0_u8; 512];
        check.read_exact_at(&mut sector, 2 * 512).unwrap();
        assert_eq!(sector[..100], [0xAB; 100]);
        assert_eq!(sector[100..], [0xCD; 412]);
        assert_eq!(bytes(&mem, DATA + 0x2000, 412)[..100], [0xAB; 100]);
        assert_eq!(bytes(&mem, DATA + 0x2000, 412)[100..], [0xCD; 312]);
        assert_eq!(bytes(&mem, DATA + 0x3000, 100), [0xCD; 100]);
        assert_eq!(byte(&mem, DATA + 0x3000 + 100), UNTOUCHED);
    }
}
