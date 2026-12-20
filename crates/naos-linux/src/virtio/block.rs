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
// Requests are served one at a time against the image file, by the
// synchronous engine in `block/engine.rs`. A request that cannot be served
// is answered with an error status. Nothing a guest sends stops the VM.
//
//   block/request.rs   reading what a request asks for
//   block/engine.rs    doing it against the image file

pub mod engine;
pub mod request;

use std::fs::File;
use std::io::Write;
use std::sync::Arc;

use anyhow::{Context, Result};
use virtio_bindings::virtio_blk::VIRTIO_BLK_F_FLUSH;
use virtio_bindings::virtio_ids::VIRTIO_ID_BLOCK;
use virtio_queue::{Queue, Reader, Writer};
use vm_memory::GuestMemoryMmap;

use self::engine::SyncEngine;
use self::request::Request;
use super::device::{Interrupt, VirtioDevice};
use super::queue::serve_requests;

/// The size of the device's queue. Linux sends one request per queue entry
/// at most, so this is also how many requests can be waiting at once.
const QUEUE_SIZE: u16 = 256;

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

/// A disk backed by a file.
pub struct Block {
    engine: SyncEngine,
    running: Option<Running>,
}

impl Block {
    /// A disk over `image`, which must be open for reading and writing.
    ///
    /// The disk is as large as the file, rounded down to a whole sector.
    ///
    /// # Errors
    ///
    /// Fails if the file's size cannot be read.
    pub fn new(image: File) -> Result<Self> {
        let engine = SyncEngine::new(image).context("Failed to read the size of the disk image")?;
        Ok(Self {
            engine,
            running: None,
        })
    }
}

/// Do what one request asks, and return its status byte.
///
/// `input` is the request's readable part, from the header on. `data` is its
/// writable part without the status byte: `data_room` bytes.
fn serve(engine: &mut SyncEngine, input: &mut Reader, data: &mut Writer, data_room: usize) -> u8 {
    let done = match request::parse(input, data_room) {
        // A header cut short. There is no telling what was wanted.
        None => return STATUS_IOERR,
        Some(Request::Unsupported) => return STATUS_UNSUPP,
        Some(Request::Read { sector, len }) => engine.read(sector, len, data),
        Some(Request::Write { sector, len }) => engine.write(sector, len, input),
        Some(Request::Flush) => engine.flush(),
    };
    // Out of range, or the host could not do it. Either way the driver is
    // told and the guest carries on.
    if done.is_ok() {
        STATUS_OK
    } else {
        STATUS_IOERR
    }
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
        let capacity = self.engine.capacity().to_le_bytes();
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
        let Self { engine, running } = self;
        let Some(running) = running else {
            return Ok(false);
        };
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

    fn reset(&mut self) {
        self.running = None;
    }
}

#[cfg(test)]
pub mod tests {
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::FileExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use virtio_queue::desc::RawDescriptor;
    use virtio_queue::desc::split::Descriptor;
    use virtio_queue::mock::MockSplitQueue;
    use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

    use super::Block;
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
        let block = Block::new(image(4096)).unwrap();
        assert_eq!(block.device_type(), 2);
        assert_eq!(block.queue_max_sizes(), [256]);
        assert_eq!(block.device_features(), 1 << 9);
    }

    #[test]
    fn the_capacity_is_the_file_size_in_sectors() {
        let block = Block::new(image(8 * 1024 * 1024)).unwrap();
        assert_eq!(config(&block, 0, 8), 16384_u64.to_le_bytes());
        // The driver may read it in two halves, or a byte at a time.
        assert_eq!(config(&block, 0, 4), 16384_u32.to_le_bytes());
        assert_eq!(config(&block, 4, 4), [0; 4]);
        assert_eq!(config(&block, 1, 1), [0x40]);
    }

    #[test]
    fn a_partial_last_sector_is_not_part_of_the_disk() {
        for (len, sectors) in [(0, 0_u64), (511, 0), (512, 1), (1023, 1), (1024, 2)] {
            let block = Block::new(image(len)).unwrap();
            assert_eq!(config(&block, 0, 8), sectors.to_le_bytes(), "{len}");
        }
    }

    #[test]
    fn the_rest_of_the_config_space_reads_as_zero() {
        // A size with every byte of the capacity set, to tell it from zero.
        let block = Block::new(image(0x0101 * 512)).unwrap();
        assert_eq!(config(&block, 8, 52), [0; 52]);
        // A read that starts in the capacity and runs past it.
        assert_eq!(config(&block, 6, 4), [0, 0, 0, 0]);
        assert_eq!(config(&block, 0, 10), [1, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(config(&block, u64::MAX, 2), [0, 0]);
    }

    #[test]
    fn a_config_write_changes_nothing() {
        let mut block = Block::new(image(4096)).unwrap();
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

    /// An image of `sectors` sectors where every byte is its sector's
    /// number, and a second handle to look at it with.
    fn numbered(sectors: u8) -> (Block, File) {
        let file = image(u64::from(sectors) * 512);
        for sector in 0..sectors {
            file.write_all_at(&[sector; 512], u64::from(sector) * 512)
                .unwrap();
        }
        let check = file.try_clone().unwrap();
        (Block::new(file).unwrap(), check)
    }

    const READ: u32 = 0;
    const WRITE_REQUEST: u32 = 1;
    const FLUSH: u32 = 4;
    const GET_ID: u32 = 8;

    #[test]
    fn a_read_fills_the_room_with_the_sectors_asked_for() {
        let (mut block, _) = numbered(8);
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

    #[test]
    fn a_read_may_be_scattered_and_share_a_buffer_with_the_status() {
        let (mut block, _) = numbered(8);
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

    #[test]
    fn a_write_lands_on_the_image_at_its_sector() {
        let (mut block, check) = numbered(8);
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

    #[test]
    fn a_flush_is_answered_with_ok() {
        let (mut block, _) = numbered(8);
        let mem = memory();
        header(&mem, FLUSH, 0);
        let written = serve_one(&mut block, &mem, &[(HEADER, 16, false), (STATUS, 1, true)]);
        assert_eq!(written, 1);
        assert_eq!(byte(&mem, STATUS), 0);
    }

    #[test]
    fn a_request_type_the_device_does_not_serve_is_unsupported() {
        let (mut block, _) = numbered(8);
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

    #[test]
    fn a_request_outside_the_disk_is_an_io_error_and_changes_nothing() {
        let (mut block, check) = numbered(8);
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

    #[test]
    fn data_that_is_not_whole_sectors_is_an_io_error() {
        let (mut block, _) = numbered(8);
        let mem = memory();
        header(&mem, READ, 0);
        serve_one(
            &mut block,
            &mem,
            &[(HEADER, 16, false), (DATA, 500, true), (STATUS, 1, true)],
        );
        assert_eq!(byte(&mem, STATUS), 1);
    }

    #[test]
    fn a_header_cut_short_is_an_io_error() {
        let (mut block, _) = numbered(8);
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

    #[test]
    fn a_request_with_no_room_for_a_status_is_returned_empty() {
        let (mut block, check) = numbered(8);
        let mem = memory();
        header(&mem, WRITE_REQUEST, 0);
        let written = serve_one(&mut block, &mem, &[(HEADER, 16, false), (DATA, 512, false)]);
        assert_eq!(written, 0);
        // And the write was not done: the driver could not have been told.
        let mut first = [0xFF_u8; 512];
        check.read_exact_at(&mut first, 0).unwrap();
        assert_eq!(first, [0; 512]);
    }

    #[test]
    fn nothing_is_served_before_activation_or_after_a_reset() {
        let (mut block, _) = numbered(8);
        let mem = memory();
        assert!(!block.process_queue(0).unwrap());
        header(&mem, FLUSH, 0);
        serve_one(&mut block, &mem, &[(HEADER, 16, false), (STATUS, 1, true)]);
        // `serve_one` resets the device, which lets go of guest memory.
        assert_eq!(Arc::strong_count(&mem), 1);
        assert!(!block.process_queue(0).unwrap());
    }
}
