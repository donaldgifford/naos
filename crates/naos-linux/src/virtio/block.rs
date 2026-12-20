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
// What works so far (IMPL-0004 Phase 1): the guest finds the disk and learns
// its size. Every request is answered with an I/O error.

use std::fs::File;
use std::io::Write;
use std::sync::Arc;

use anyhow::{Context, Result};
use virtio_bindings::virtio_blk::VIRTIO_BLK_F_FLUSH;
use virtio_bindings::virtio_ids::VIRTIO_ID_BLOCK;
use virtio_queue::Queue;
use vm_memory::GuestMemoryMmap;

use super::device::{Interrupt, VirtioDevice};
use super::queue::serve_requests;

/// The size of a sector. Fixed by the specification, whatever the host file
/// system's block size is.
const SECTOR_SIZE: u64 = 512;

/// The size of the device's queue. Linux sends one request per queue entry
/// at most, so this is also how many requests can be waiting at once.
const QUEUE_SIZE: u16 = 256;

/// What a running device holds, from `activate` to `reset`.
struct Running {
    mem: Arc<GuestMemoryMmap>,
    queue: Queue,
    interrupt: Interrupt,
}

/// A disk backed by a file.
pub struct Block {
    /// The image. Not read yet: requests are served from IMPL-0004 Phase 2.
    _image: File,
    /// The size of the disk, in sectors.
    capacity: u64,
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
        let len = image
            .metadata()
            .context("Failed to read the size of the disk image")?
            .len();
        Ok(Self {
            _image: image,
            capacity: len / SECTOR_SIZE,
            running: None,
        })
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
        let capacity = self.capacity.to_le_bytes();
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

    fn process_queue(&mut self, _index: usize) -> Result<()> {
        let Some(running) = &mut self.running else {
            return Ok(());
        };
        let served = serve_requests(&mut running.queue, &running.mem, |_input, answer| {
            // Every request must come back, even one this device cannot
            // serve: the driver reads the partition table while it sets the
            // disk up, and waits for the answer.
            let room = answer.available_bytes();
            let Some(data_len) = room.checked_sub(1) else {
                // No room for a status byte. There is nothing to say.
                return 0;
            };
            // The status goes in the last byte. `split_at` cannot fail for
            // an offset inside the room, and the write then has its byte.
            if let Ok(mut status) = answer.split_at(data_len) {
                let _ = status.write_all(&[STATUS_IOERR]);
            }
            // The whole room counts as written, as other device models
            // report it: the status byte sits at its end.
            room
        })?;
        if served > 0 {
            running
                .interrupt
                .signal_used_buffer()
                .context("Failed to interrupt the guest")?;
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.running = None;
    }
}

/// The status byte for a request that failed: `VIRTIO_BLK_S_IOERR`, which
/// the bindings give as a `u32`.
const STATUS_IOERR: u8 = 1;

#[cfg(test)]
pub mod tests {
    use std::fs::{File, OpenOptions};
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
    fn the_status_byte_matches_the_specification() {
        use virtio_bindings::virtio_blk::VIRTIO_BLK_S_IOERR;
        assert_eq!(u32::from(super::STATUS_IOERR), VIRTIO_BLK_S_IOERR);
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

    #[test]
    fn every_request_comes_back_with_an_io_error() {
        let mem = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1_0000)]).unwrap());
        let vq = MockSplitQueue::new(&*mem, 16);
        // A read of one sector: header, 512 bytes of room, status byte.
        // Then a flush: header and status byte only.
        mem.write_slice(&[0xEE; 513], GuestAddress(0x5000)).unwrap();
        mem.write_slice(&[0xEE; 1], GuestAddress(0x6000)).unwrap();
        vq.add_desc_chains(
            &[
                RawDescriptor::from(Descriptor::new(0x4000, 16, NEXT, 1)),
                RawDescriptor::from(Descriptor::new(0x5000, 512, NEXT | WRITE, 2)),
                RawDescriptor::from(Descriptor::new(0x5200, 1, WRITE, 0)),
                RawDescriptor::from(Descriptor::new(0x4000, 16, NEXT, 4)),
                RawDescriptor::from(Descriptor::new(0x6000, 1, WRITE, 0)),
            ],
            0,
        )
        .unwrap();
        let interrupt = Interrupt::new().unwrap();
        let mut block = Block::new(image(4096)).unwrap();

        // Not running yet: nothing is served.
        block.process_queue(0).unwrap();
        assert_eq!(u16::from_le(vq.used().idx().load()), 0);

        block.activate(
            Arc::clone(&mem),
            vec![vq.create_queue().unwrap()],
            interrupt.clone(),
        );
        block.process_queue(0).unwrap();

        assert_eq!(u16::from_le(vq.used().idx().load()), 2);
        let used = |index| {
            let element = vq.used().ring().ref_at(index).unwrap().load();
            (element.id(), element.len())
        };
        assert_eq!(used(0), (0, 513));
        assert_eq!(used(1), (3, 1));
        // Status 1 in the last byte of each, and the data room untouched.
        let mut read = [0_u8; 513];
        mem.read_slice(&mut read, GuestAddress(0x5000)).unwrap();
        assert_eq!(read[..512], [0xEE; 512]);
        assert_eq!(read[512], 1);
        let flush: u8 = mem.read_obj(GuestAddress(0x6000)).unwrap();
        assert_eq!(flush, 1);
        assert_eq!(interrupt.status(), 1);

        // After a reset the device has let go of the queue and the memory.
        block.reset();
        block.process_queue(0).unwrap();
        assert_eq!(Arc::strong_count(&mem), 1);
    }
}
