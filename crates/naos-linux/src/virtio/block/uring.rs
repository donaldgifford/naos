// uring.rs
//
// Doing block requests against the image file without waiting for them.
//
// The synchronous engine does one request at a time and the event loop waits
// for each. On a slow disk, a network one for example, that holds up the
// console and every other device. This engine hands requests to the kernel
// through io_uring and returns at once:
//
//   1. `read`, `write` and `flush` each queue one operation, and `submit`
//      passes the queued ones to the kernel in one system call.
//   2. The kernel does them in its own time, several at once, and signals
//      an eventfd for each one it finishes. The event loop watches it.
//   3. `completed` collects the finished ones.
//
// The kernel reads and writes guest memory directly, so the data is never
// copied through naos. That is also the delicate part: between steps 1 and 3
// the kernel holds pointers into guest memory. `Buffers` is what makes that
// sound, and `drain` is what makes it sound to stop.
//
// A request's data may be scattered over several guest buffers. One vectored
// operation (`readv`, `writev`) covers them all.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::sync::Arc;

use io_uring::{IoUring, opcode, squeue, types};
use vm_memory::{GuestMemory, GuestMemoryMmap};
use vmm_sys_util::eventfd::EventFd;

use super::direct::Alignment;
use super::engine::{SECTOR_SIZE, byte_offset};
use crate::virtio::queue::Buffer;

/// How many operations can be with the kernel at once. The disk has one
/// queue of this size, so the driver cannot have more requests waiting.
pub const MAX_IN_FLIGHT: usize = RING_ENTRIES as usize;
const RING_ENTRIES: u32 = 256;

/// Guest buffers, as host addresses the kernel can do I/O on.
///
/// Holding one keeps guest memory mapped, so the addresses stay valid for as
/// long as it exists.
pub struct Buffers {
    iovecs: Box<[libc::iovec]>,
    /// The total length in bytes.
    len: u64,
    /// Keeps the memory that `iovecs` points into mapped.
    _mem: Arc<GuestMemoryMmap>,
}

// SAFETY: the raw pointers are what keeps this from being `Send`
// automatically. They point into the guest memory mapping, which `_mem`
// keeps alive and which belongs to no thread. Nothing dereferences them in
// this process: they are only handed to the kernel.
unsafe impl Send for Buffers {}

impl Buffers {
    /// Find `buffers` in host memory. Returns `None` if one of them is not
    /// wholly inside one region of guest memory.
    pub fn new(mem: &Arc<GuestMemoryMmap>, buffers: &[Buffer]) -> Option<Self> {
        let mut iovecs = Vec::with_capacity(buffers.len());
        let mut len = 0_u64;
        for buffer in buffers.iter().filter(|buffer| buffer.len > 0) {
            // `get_slice` is the bounds check: it fails unless the whole
            // buffer is inside guest memory.
            let slice = mem.get_slice(buffer.addr, buffer.len as usize).ok()?;
            iovecs.push(libc::iovec {
                // The guard matters only for Xen mappings, which this
                // build of vm-memory does not have. For an ordinary mapping
                // the pointer is good for as long as the mapping is.
                iov_base: slice.ptr_guard_mut().as_ptr().cast(),
                iov_len: slice.len(),
            });
            len += u64::from(buffer.len);
        }
        Some(Self {
            iovecs: iovecs.into_boxed_slice(),
            len,
            _mem: Arc::clone(mem),
        })
    }
}

/// An operation the kernel has not finished, or not been seen to finish.
struct Operation<T> {
    tag: T,
    /// What the kernel reports on success: the bytes moved, or 0 for a
    /// flush.
    expected: u64,
    /// What the kernel is reading or writing. Kept until the operation is
    /// seen to finish, and never used again by this process.
    _buffers: Option<Buffers>,
}

/// Serves requests through `io_uring`. Each operation carries a `T` of the
/// caller's, which comes back when it finishes.
pub struct UringEngine<T> {
    ring: IoUring,
    image: File,
    /// The size of the disk in sectors.
    capacity: u64,
    /// The kernel signals this when an operation finishes.
    completions: EventFd,
    /// The operations in flight. An operation's index here travels with it
    /// through the kernel as its `user_data`.
    operations: Vec<Option<Operation<T>>>,
    /// The indexes of `operations` that are empty.
    free: Vec<usize>,
    /// The ring stopped answering, and operations were abandoned to it
    /// (see `abandon`). Nothing more is started.
    dead: bool,
}

impl<T> UringEngine<T> {
    /// An engine over `image`, which must be open for reading and writing.
    ///
    /// The disk is as large as the file, rounded down to a whole sector.
    ///
    /// # Errors
    ///
    /// Fails if the host does not allow `io_uring`: an old kernel, a
    /// container's system-call filter, or the `io_uring_disabled` sysctl.
    pub fn new(image: File) -> io::Result<Self> {
        let capacity = image.metadata()?.len() / SECTOR_SIZE;
        // The submission queue holds every operation that can be in flight,
        // and the completion queue is twice that size by default, so
        // neither can overflow.
        let ring = IoUring::new(RING_ENTRIES)?;
        // Nonblocking, so that draining it can never stall the event loop.
        let completions = EventFd::new(libc::EFD_NONBLOCK)?;
        ring.submitter().register_eventfd(completions.as_raw_fd())?;
        Ok(Self {
            ring,
            image,
            capacity,
            completions,
            operations: (0..MAX_IN_FLIGHT).map(|_| None).collect(),
            free: (0..MAX_IN_FLIGHT).rev().collect(),
            dead: false,
        })
    }

    /// The size of the disk in sectors.
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// The eventfd that becomes readable when an operation finishes. Read
    /// it, then call `completed`.
    pub fn event(&self) -> &EventFd {
        &self.completions
    }

    /// How many operations have been started and not yet come back from
    /// `completed` or `drain`.
    pub fn in_flight(&self) -> usize {
        MAX_IN_FLIGHT - self.free.len()
    }

    /// Start reading the disk from `sector` into `buffers`, filling them.
    ///
    /// # Errors
    ///
    /// Gives `tag` back, with nothing started, if the range is not on the
    /// disk, if `MAX_IN_FLIGHT` operations are in flight already, or if the
    /// ring has stopped answering.
    pub fn read(&mut self, tag: T, sector: u64, buffers: Buffers) -> Result<(), T> {
        let Ok(offset) = byte_offset(self.capacity, sector, buffers.len) else {
            return Err(tag);
        };
        let entry = opcode::Readv::new(self.fd(), buffers.iovecs.as_ptr(), buffers.count())
            .offset(offset)
            .build();
        self.start(tag, buffers.len, Some(buffers), entry)
    }

    /// Start writing all of `buffers` to the disk at `sector`.
    ///
    /// # Errors
    ///
    /// As for `read`.
    pub fn write(&mut self, tag: T, sector: u64, buffers: Buffers) -> Result<(), T> {
        let Ok(offset) = byte_offset(self.capacity, sector, buffers.len) else {
            return Err(tag);
        };
        let entry = opcode::Writev::new(self.fd(), buffers.iovecs.as_ptr(), buffers.count())
            .offset(offset)
            .build();
        self.start(tag, buffers.len, Some(buffers), entry)
    }

    /// Start making every finished write durable: on the disk under the
    /// image, not only in the host's page cache.
    ///
    /// # Errors
    ///
    /// Gives `tag` back if `MAX_IN_FLIGHT` operations are in flight already.
    pub fn flush(&mut self, tag: T) -> Result<(), T> {
        let entry = opcode::Fsync::new(self.fd()).build();
        self.start(tag, 0, None, entry)
    }

    fn fd(&self) -> types::Fd {
        types::Fd(self.image.as_raw_fd())
    }

    /// Record an operation and queue `entry` for the kernel.
    fn start(
        &mut self,
        tag: T,
        expected: u64,
        buffers: Option<Buffers>,
        entry: squeue::Entry,
    ) -> Result<(), T> {
        if self.dead {
            return Err(tag);
        }
        let Some(index) = self.free.pop() else {
            return Err(tag);
        };
        let entry = entry.user_data(index as u64);
        // SAFETY: the kernel will use what `entry` points to: the array of
        // iovecs and the guest memory behind them. Both belong to `buffers`,
        // which is stored in `operations` below before anything is
        // submitted and stays there until the kernel reports the operation
        // finished (`completed`). `drain` makes sure of that even when the
        // engine is dropped. Moving a `Buffers` does not move the array,
        // which is on the heap. The image file outlives the ring too: both
        // are fields of `self`.
        let mut pushed = unsafe { self.ring.submission().push(&entry) };
        if pushed.is_err() {
            // The queue is full of entries not yet passed on. Pass them on
            // and try once more.
            let _ = self.submit();
            // SAFETY: as above.
            pushed = unsafe { self.ring.submission().push(&entry) };
        }
        if pushed.is_err() {
            self.free.push(index);
            return Err(tag);
        }
        self.operations[index] = Some(Operation {
            tag,
            expected,
            _buffers: buffers,
        });
        Ok(())
    }

    /// Pass every operation started since the last call to the kernel.
    ///
    /// # Errors
    ///
    /// Fails if the kernel refuses the system call. The operations stay
    /// queued, and `drain` will try again.
    pub fn submit(&mut self) -> io::Result<()> {
        loop {
            match self.ring.submit() {
                Ok(_) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Collect the operations that have finished: each one's tag, and
    /// whether it did all that was asked.
    pub fn completed(&mut self) -> Vec<(T, bool)> {
        let mut done = Vec::new();
        for entry in self.ring.completion() {
            let operation = usize::try_from(entry.user_data())
                .ok()
                .and_then(|index| Some((index, self.operations.get_mut(index)?.take()?)));
            let Some((index, operation)) = operation else {
                continue;
            };
            self.free.push(index);
            // A negative result is an error number. A short read or write
            // is treated as a failure too: the range was checked against
            // the image's size, so on a regular file it means the file
            // changed under us.
            let ok = u64::try_from(entry.result()).is_ok_and(|moved| moved == operation.expected);
            done.push((operation.tag, ok));
        }
        done
    }

    /// Wait until the kernel has finished every operation in flight, and
    /// collect them.
    ///
    /// After this the kernel holds no pointer into guest memory.
    pub fn drain(&mut self) -> Vec<(T, bool)> {
        let mut done = self.completed();
        while self.in_flight() > 0 {
            match self.ring.submit_and_wait(1) {
                Ok(_) => done.extend(self.completed()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => self.abandon(),
            }
        }
        done
    }

    /// Give up on the operations in flight: the ring no longer says when
    /// the kernel is done with them.
    ///
    /// Their buffers are leaked, because memory that is never freed cannot
    /// be written to after it is freed. And the engine starts nothing from
    /// here on: the kernel may yet report one of these as finished, and a
    /// new operation in the same slot would be taken for it.
    fn abandon(&mut self) {
        self.dead = true;
        for (index, slot) in self.operations.iter_mut().enumerate() {
            if let Some(operation) = slot.take() {
                std::mem::forget(operation);
                self.free.push(index);
            }
        }
    }
}

impl<T> Drop for UringEngine<T> {
    fn drop(&mut self) {
        // The fields are about to go, and with them the buffers the kernel
        // may still be using.
        self.drain();
    }
}

impl Buffers {
    /// Whether every piece can be used for direct I/O as it is.
    pub fn fit(&self, alignment: Alignment) -> bool {
        self.iovecs
            .iter()
            .all(|piece| alignment.fits(piece.iov_base as usize, piece.iov_len))
    }

    /// How many separate pieces of memory there are.
    fn count(&self) -> u32 {
        // A request has at most as many buffers as its queue has entries,
        // which is far below this.
        u32::try_from(self.iovecs.len()).unwrap_or(u32::MAX)
    }
}

#[cfg(test)]
pub mod tests {
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    use std::sync::Arc;

    use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
    use vmm_sys_util::eventfd::EventFd;

    use super::{Buffers, MAX_IN_FLIGHT, UringEngine};
    use crate::virtio::block::tests::image;
    use crate::virtio::queue::Buffer;

    /// Whether this host allows `io_uring`. Tests of the engine skip
    /// themselves where it does not, as the KVM tests do without KVM.
    pub fn available() -> bool {
        let available = io_uring::IoUring::new(2).is_ok();
        if !available {
            eprintln!("skipping: this host does not allow io_uring");
        }
        available
    }

    /// Wait up to five seconds for `event` to become readable.
    pub fn wait_for(event: &EventFd) {
        let mut poll = libc::pollfd {
            fd: event.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll` reads and writes the one pollfd it is given a
        // pointer to, which is a local that outlives the call.
        let ready = unsafe { libc::poll(&raw mut poll, 1, 5000) };
        assert_eq!(ready, 1, "no completion arrived");
    }

    const MEM_SIZE: usize = 0x40_0000;

    fn memory() -> Arc<GuestMemoryMmap> {
        Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEM_SIZE)]).unwrap())
    }

    fn buffers(mem: &Arc<GuestMemoryMmap>, parts: &[(u64, u32)]) -> Buffers {
        let parts: Vec<Buffer> = parts
            .iter()
            .map(|&(addr, len)| Buffer {
                addr: GuestAddress(addr),
                len,
            })
            .collect();
        Buffers::new(mem, &parts).unwrap()
    }

    fn bytes(mem: &GuestMemoryMmap, addr: u64, len: usize) -> Vec<u8> {
        let mut data = vec![0_u8; len];
        mem.read_slice(&mut data, GuestAddress(addr)).unwrap();
        data
    }

    /// An image of `sectors` sectors where every byte is its sector's
    /// number, and a second handle to look at it with.
    fn numbered(sectors: u8) -> (UringEngine<u32>, File) {
        let file = image(u64::from(sectors) * 512);
        for sector in 0..sectors {
            file.write_all_at(&[sector; 512], u64::from(sector) * 512)
                .unwrap();
        }
        let check = file.try_clone().unwrap();
        (UringEngine::new(file).unwrap(), check)
    }

    /// Submit what was started and wait for all of it.
    fn finish(engine: &mut UringEngine<u32>) -> Vec<(u32, bool)> {
        engine.submit().unwrap();
        let mut done = engine.drain();
        done.sort_unstable();
        done
    }

    #[test]
    fn a_read_fills_scattered_buffers_with_the_sectors_asked_for() {
        if !available() {
            return;
        }
        let (mut engine, _) = numbered(8);
        assert_eq!(engine.capacity(), 8);
        let mem = memory();
        mem.write_slice(&[0xEE; 0x3000], GuestAddress(0x1000))
            .unwrap();
        let room = buffers(&mem, &[(0x1000, 100), (0x2000, 0), (0x3000, 924)]);
        assert!(engine.read(7, 3, room).is_ok());
        assert_eq!(engine.in_flight(), 1);
        assert_eq!(finish(&mut engine), [(7, true)]);
        assert_eq!(engine.in_flight(), 0);

        assert_eq!(bytes(&mem, 0x1000, 100), [3; 100]);
        assert_eq!(bytes(&mem, 0x1000 + 100, 4), [0xEE; 4]);
        assert_eq!(bytes(&mem, 0x3000, 412), [3; 412]);
        assert_eq!(bytes(&mem, 0x3000 + 412, 512), [4; 512]);
        assert_eq!(bytes(&mem, 0x3000 + 924, 4), [0xEE; 4]);
    }

    #[test]
    fn a_write_lands_at_its_sector_and_nowhere_else() {
        if !available() {
            return;
        }
        let (mut engine, check) = numbered(8);
        let mem = memory();
        mem.write_slice(&[0xAB; 512], GuestAddress(0x1000)).unwrap();
        mem.write_slice(&[0xCD; 512], GuestAddress(0x5000)).unwrap();
        let data = buffers(&mem, &[(0x1000, 512), (0x5000, 512)]);
        assert!(engine.write(1, 5, data).is_ok());
        assert_eq!(finish(&mut engine), [(1, true)]);

        let mut whole = [0_u8; 8 * 512];
        check.read_exact_at(&mut whole, 0).unwrap();
        for (sector, data) in whole.chunks(512).enumerate() {
            let expected = match sector {
                5 => 0xAB,
                6 => 0xCD,
                other => u8::try_from(other).unwrap(),
            };
            assert_eq!(data, [expected; 512], "sector {sector}");
        }
    }

    #[test]
    fn the_last_sector_is_on_the_disk_and_the_one_after_is_not() {
        if !available() {
            return;
        }
        let (mut engine, check) = numbered(8);
        let mem = memory();
        assert!(engine.read(0, 7, buffers(&mem, &[(0x1000, 512)])).is_ok());
        assert_eq!(finish(&mut engine), [(0, true)]);
        assert_eq!(bytes(&mem, 0x1000, 512), [7; 512]);

        mem.write_slice(&[0xEE; 0x2000], GuestAddress(0x1000))
            .unwrap();
        for (sector, len) in [(8, 512), (7, 1024), (0, 9 * 512), (u64::MAX, 512)] {
            // The tag comes back: nothing was started.
            let refused = engine.read(1, sector, buffers(&mem, &[(0x1000, len)]));
            assert_eq!(refused, Err(1), "read at {sector}");
            let refused = engine.write(2, sector, buffers(&mem, &[(0x1000, len)]));
            assert_eq!(refused, Err(2), "write at {sector}");
        }
        assert_eq!(engine.in_flight(), 0);
        assert_eq!(finish(&mut engine), []);
        assert_eq!(bytes(&mem, 0x1000, 0x2000), [0xEE; 0x2000]);
        let mut whole = [0_u8; 8 * 512];
        check.read_exact_at(&mut whole, 0).unwrap();
        for (sector, data) in whole.chunks(512).enumerate() {
            assert_eq!(data, [u8::try_from(sector).unwrap(); 512]);
        }
        assert_eq!(check.metadata().unwrap().len(), 8 * 512);
    }

    #[test]
    fn a_length_that_is_not_whole_sectors_is_refused() {
        if !available() {
            return;
        }
        let (mut engine, _) = numbered(8);
        let mem = memory();
        for len in [1, 511, 513] {
            let refused = engine.read(1, 0, buffers(&mem, &[(0x1000, len)]));
            assert_eq!(refused, Err(1), "{len}");
            let refused = engine.write(2, 0, buffers(&mem, &[(0x1000, len)]));
            assert_eq!(refused, Err(2), "{len}");
        }
        // Nothing at all is fine, and does nothing.
        assert!(engine.read(3, 8, buffers(&mem, &[])).is_ok());
        assert_eq!(finish(&mut engine), [(3, true)]);
    }

    #[test]
    fn a_flush_finishes_with_success() {
        if !available() {
            return;
        }
        let (mut engine, _) = numbered(1);
        assert!(engine.flush(9).is_ok());
        assert_eq!(finish(&mut engine), [(9, true)]);
    }

    #[test]
    fn an_operation_the_kernel_cannot_do_finishes_as_a_failure() {
        if !available() {
            return;
        }
        // The image, opened again for reading only: a write is refused by
        // the kernel, not by the range check.
        let file = image(8 * 512);
        let read_only = File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        let mut engine: UringEngine<u32> = UringEngine::new(read_only).unwrap();
        let mem = memory();
        assert!(engine.write(1, 0, buffers(&mem, &[(0x1000, 512)])).is_ok());
        assert_eq!(finish(&mut engine), [(1, false)]);
    }

    #[test]
    fn a_read_that_comes_back_short_finishes_as_a_failure() {
        if !available() {
            return;
        }
        let (mut engine, check) = numbered(8);
        let mem = memory();
        mem.write_slice(&[0xEE; 1024], GuestAddress(0x1000))
            .unwrap();
        // The file shrinks behind the engine's back, to five and a half
        // sectors. A read of sectors 4 and 5 then gets 768 bytes of 1024.
        check.set_len(5 * 512 + 256).unwrap();
        assert!(engine.read(1, 4, buffers(&mem, &[(0x1000, 1024)])).is_ok());
        // One wholly inside what is left still works.
        assert!(engine.read(2, 3, buffers(&mem, &[(0x2000, 512)])).is_ok());
        assert_eq!(finish(&mut engine), [(1, false), (2, true)]);
        assert_eq!(bytes(&mem, 0x2000, 512), [3; 512]);
    }

    #[test]
    fn an_engine_that_abandoned_operations_starts_no_more() {
        if !available() {
            return;
        }
        let (mut engine, _) = numbered(8);
        let mem = memory();
        assert!(engine.read(1, 0, buffers(&mem, &[(0x1000, 512)])).is_ok());
        engine.submit().unwrap();
        // What `drain` does when the ring stops answering.
        engine.abandon();
        assert_eq!(engine.in_flight(), 0);
        // The buffers were leaked, not freed: guest memory stays mapped.
        assert_eq!(Arc::strong_count(&mem), 2);

        assert_eq!(engine.read(2, 0, buffers(&mem, &[(0x2000, 512)])), Err(2));
        assert_eq!(engine.flush(3), Err(3));
        // The abandoned read may still be reported. It belongs to nobody.
        assert_eq!(finish(&mut engine), []);
    }

    #[test]
    fn a_buffer_outside_guest_memory_is_not_found() {
        let mem = memory();
        let outside = Buffer {
            addr: GuestAddress(MEM_SIZE as u64 - 4),
            len: 8,
        };
        assert!(Buffers::new(&mem, &[outside]).is_none());
    }

    #[test]
    fn the_eventfd_announces_a_finished_operation() {
        if !available() {
            return;
        }
        let (mut engine, _) = numbered(8);
        let mem = memory();
        assert!(engine.event().read().is_err());

        assert!(engine.read(4, 2, buffers(&mem, &[(0x1000, 512)])).is_ok());
        // Started, but not passed to the kernel: nothing happens yet.
        assert_eq!(engine.completed(), []);
        engine.submit().unwrap();

        wait_for(engine.event());
        engine.event().read().unwrap();
        assert_eq!(engine.completed(), [(4, true)]);
        assert_eq!(bytes(&mem, 0x1000, 512), [2; 512]);
    }

    #[test]
    fn many_operations_are_in_flight_at_once_and_no_more_than_the_limit() {
        if !available() {
            return;
        }
        let (mut engine, check) = numbered(8);
        let mem = memory();
        // Every slot: half of them writes of a sector's worth of its own
        // tag, the rest reads into separate buffers.
        for tag in 0..MAX_IN_FLIGHT {
            let addr = 0x1_0000 + tag as u64 * 512;
            let tag = u32::try_from(tag).unwrap();
            let started = if tag < 8 {
                mem.write_slice(
                    &[0xF0 | u8::try_from(tag).unwrap(); 512],
                    GuestAddress(addr),
                )
                .unwrap();
                engine.write(tag, u64::from(tag), buffers(&mem, &[(addr, 512)]))
            } else {
                engine.read(tag, 0, buffers(&mem, &[(addr, 512)]))
            };
            assert!(started.is_ok(), "{tag}");
        }
        assert_eq!(engine.in_flight(), MAX_IN_FLIGHT);
        // One more than fits.
        assert_eq!(engine.flush(999), Err(999));

        let done = finish(&mut engine);
        let expected: Vec<(u32, bool)> = (0..MAX_IN_FLIGHT)
            .map(|tag| (u32::try_from(tag).unwrap(), true))
            .collect();
        assert_eq!(done, expected);

        let mut whole = [0_u8; 8 * 512];
        check.read_exact_at(&mut whole, 0).unwrap();
        for (sector, data) in whole.chunks(512).enumerate() {
            assert_eq!(data, [0xF0 | u8::try_from(sector).unwrap(); 512]);
        }
        // The slots are free again.
        assert!(engine.flush(1000).is_ok());
        assert_eq!(finish(&mut engine), [(1000, true)]);
    }

    #[test]
    fn dropping_the_engine_waits_for_what_is_in_flight() {
        if !available() {
            return;
        }
        let (mut engine, check) = numbered(8);
        let mem = memory();
        mem.write_slice(&[0xAB; 512], GuestAddress(0x1000)).unwrap();
        assert!(engine.write(1, 0, buffers(&mem, &[(0x1000, 512)])).is_ok());
        // Not even submitted. Dropping must still see it through, and the
        // engine holds what keeps guest memory mapped until then.
        let mapped = Arc::downgrade(&mem);
        drop(mem);
        assert!(mapped.upgrade().is_some());
        drop(engine);
        assert!(mapped.upgrade().is_none());

        let mut first = [0_u8; 512];
        check.read_exact_at(&mut first, 0).unwrap();
        assert_eq!(first, [0xAB; 512]);
    }
}
