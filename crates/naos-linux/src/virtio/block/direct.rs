// direct.rs
//
// Direct I/O on the disk image: reads and writes that go to the storage
// under the file and not through the host's page cache.
//
// Buffered, the default, the host keeps a copy of the image's data in memory
// and the guest keeps its own, so everything is cached twice. Direct I/O
// (`O_DIRECT`) drops the host's copy. That suits an image on a block device
// or on network storage, where the host's cache only costs memory and hides
// how slow the storage is.
//
// The price is alignment. The kernel does direct I/O only on whole blocks of
// the storage: the file offset and the length must be multiples of its block
// size, and the memory must start at an address the storage's hardware can
// take. `statx` reports both numbers for a file, on Linux 6.1 and later and
// on file systems that implement it. Where it does not, `enable` assumes a
// page for the memory and tries a one-sector read.
//
// The offset and length are no trouble: a virtio disk works in 512-byte
// sectors, and `enable` refuses storage that needs bigger blocks. The memory
// is the guest's, at whatever address the guest chose. A request whose
// buffers are aligned goes to the kernel as it is. One whose buffers are not
// is copied through a buffer that is (`AlignedBuffer`).

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use super::engine::SECTOR_SIZE;
use crate::virtio::queue::Buffer;

/// What the storage under an image asks of direct I/O.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Alignment {
    /// A buffer's address must be a multiple of this.
    pub memory: usize,
    /// A buffer's length, and the file offset, must be multiples of this.
    pub length: usize,
}

impl Alignment {
    /// The strictest alignment `enable` accepts for memory: a page.
    pub const MAX_MEMORY: usize = 4096;

    /// Whether a buffer at `addr` of `len` bytes can be used as it is.
    pub fn fits(self, addr: usize, len: usize) -> bool {
        addr.is_multiple_of(self.memory) && len.is_multiple_of(self.length)
    }
}

/// Switch `image` to direct I/O, and return the alignment it then needs.
///
/// The switch applies to every handle on the same open file, clones
/// included.
///
/// # Errors
///
/// Fails, with the image left buffered, if the file system does not do
/// direct I/O, or if the storage needs more than this device can give:
/// blocks larger than a sector, or memory aligned to more than a page.
pub fn enable(image: &File) -> io::Result<Alignment> {
    let reported = query(image)?;
    let unsupported = |why: String| io::Error::new(io::ErrorKind::Unsupported, why);
    if let Some(alignment) = reported {
        if !SECTOR_SIZE.is_multiple_of(alignment.length as u64) {
            return Err(unsupported(format!(
                "the storage does direct I/O in blocks of {} bytes, and a virtio disk has \
                 sectors of {SECTOR_SIZE}",
                alignment.length
            )));
        }
        if alignment.memory > Alignment::MAX_MEMORY {
            return Err(unsupported(format!(
                "the storage wants memory aligned to {} bytes for direct I/O",
                alignment.memory
            )));
        }
    }

    let fd = image.as_raw_fd();
    // SAFETY: `fcntl` with F_GETFL takes no pointer, and `fd` is open: it
    // belongs to `image`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above. F_SETFL takes the new flags as an integer.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_DIRECT) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if let Some(alignment) = reported {
        return Ok(alignment);
    }

    // The kernel would not say (before Linux 6.1 none did, and some file
    // systems still do not). Assume the strictest memory alignment this
    // device handles, and find out whether a single sector can be read.
    let mut sector = AlignedBuffer::new(SECTOR_BYTES);
    let whole_sector = image.metadata()?.len() >= SECTOR_SIZE;
    if whole_sector && let Err(error) = image.read_exact_at(sector.bytes(), 0) {
        // SAFETY: as above.
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags) };
        return Err(unsupported(format!(
            "a direct read of one {SECTOR_SIZE}-byte sector failed: {error}"
        )));
    }
    Ok(Alignment {
        memory: Alignment::MAX_MEMORY,
        length: SECTOR_BYTES,
    })
}

/// Ask the kernel what alignment direct I/O on `image` needs. `None` means
/// it did not say.
///
/// # Errors
///
/// Fails if the kernel says the file cannot do direct I/O at all.
fn query(image: &File) -> io::Result<Option<Alignment>> {
    // SAFETY: `statx` is plain data, for which all zeros is a valid value.
    let mut stat: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: the path is an empty, NUL-terminated string, which with
    // AT_EMPTY_PATH means "the file `fd` refers to". The kernel writes one
    // `statx` through the last pointer, which is a local of that type.
    let result = unsafe {
        libc::statx(
            image.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_DIOALIGN,
            &raw mut stat,
        )
    };
    // No `statx` at all, or no answer to this question: the kernel clears
    // the bit when it does not know.
    if result < 0 || stat.stx_mask & libc::STATX_DIOALIGN == 0 {
        return Ok(None);
    }
    // It knows, and zeros are how it says "not on this file".
    if stat.stx_dio_mem_align == 0 || stat.stx_dio_offset_align == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the file system does not do direct I/O on this file",
        ));
    }
    Ok(Some(Alignment {
        memory: stat.stx_dio_mem_align as usize,
        length: stat.stx_dio_offset_align as usize,
    }))
}

/// A sector's size as a length in memory.
const SECTOR_BYTES: usize = 512;
const _: () = assert!(SECTOR_BYTES as u64 == SECTOR_SIZE);

/// A buffer of bytes that starts at a page boundary, which is as strict as
/// `enable` lets the storage be.
pub struct AlignedBuffer {
    /// Longer than the buffer by one page, so that a page boundary is
    /// always inside it.
    storage: Box<[u8]>,
    /// Where in `storage` the buffer starts.
    start: usize,
    len: usize,
}

impl AlignedBuffer {
    /// A zeroed buffer of `len` bytes.
    pub fn new(len: usize) -> Self {
        let storage = vec![0_u8; len + Alignment::MAX_MEMORY].into_boxed_slice();
        // The allocation does not move, so neither does the boundary.
        let start = storage.as_ptr().align_offset(Alignment::MAX_MEMORY);
        // `align_offset` may decline, by its contract, though for bytes it
        // has no reason to. A buffer that is then not aligned still works
        // buffered, and fails direct I/O with an error, not silently.
        let start = if start > Alignment::MAX_MEMORY {
            0
        } else {
            start
        };
        Self {
            storage,
            start,
            len,
        }
    }

    /// The buffer.
    pub fn bytes(&mut self) -> &mut [u8] {
        &mut self.storage[self.start..self.start + self.len]
    }
}

/// A request's guest buffers as one stream of bytes, to copy through an
/// aligned buffer when they cannot be used for direct I/O themselves.
///
/// Reading takes bytes from the buffers in order, and writing fills them in
/// order. Either way the stream ends where the buffers do.
pub struct GuestBytes<'a> {
    mem: &'a GuestMemoryMmap,
    /// The buffers not yet used up.
    buffers: &'a [Buffer],
    /// How much of the first of them is used.
    used: u32,
}

impl<'a> GuestBytes<'a> {
    /// A stream over `buffers`, which must be inside `mem`.
    pub fn new(mem: &'a GuestMemoryMmap, buffers: &'a [Buffer]) -> Self {
        Self {
            mem,
            buffers,
            used: 0,
        }
    }

    /// Claim the next piece of guest memory, at most `want` bytes of it.
    /// `None` at the end.
    fn next_piece(&mut self, want: usize) -> Option<(GuestAddress, usize)> {
        loop {
            let (first, rest) = self.buffers.split_first()?;
            let left = first.len - self.used;
            if left == 0 {
                self.buffers = rest;
                self.used = 0;
                continue;
            }
            let take = left.min(u32::try_from(want).unwrap_or(u32::MAX));
            let addr = GuestAddress(first.addr.0 + u64::from(self.used));
            self.used += take;
            return Some((addr, take as usize));
        }
    }
}

impl Read for GuestBytes<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let Some((addr, len)) = self.next_piece(out.len()) else {
            return Ok(0);
        };
        self.mem
            .read_slice(&mut out[..len], addr)
            .map_err(io::Error::other)?;
        Ok(len)
    }
}

impl Write for GuestBytes<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let Some((addr, len)) = self.next_piece(data.len()) else {
            return Ok(0);
        };
        self.mem
            .write_slice(&data[..len], addr)
            .map_err(io::Error::other)?;
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub mod tests {
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;

    use std::io::{Read, Write};

    use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

    use super::{AlignedBuffer, Alignment, GuestBytes, enable};
    use crate::virtio::block::tests::image;
    use crate::virtio::queue::Buffer;

    /// An image of `len` bytes switched to direct I/O, or `None`, with a
    /// note, where the test directory's file system cannot do it.
    pub fn direct_image(len: u64) -> Option<(File, Alignment)> {
        let file = image(len);
        match enable(&file) {
            Ok(alignment) => Some((file, alignment)),
            Err(error) => {
                eprintln!("skipping: no direct I/O on the test directory: {error}");
                None
            }
        }
    }

    #[test]
    fn an_aligned_buffer_starts_on_a_page_boundary() {
        for len in [1, 512, 4096, 64 * 1024] {
            let mut buffer = AlignedBuffer::new(len);
            let bytes = buffer.bytes();
            assert_eq!(bytes.len(), len);
            assert_eq!(bytes.as_ptr() as usize % 4096, 0);
            assert!(bytes.iter().all(|&byte| byte == 0));
        }
    }

    #[test]
    fn alignment_is_judged_on_the_address_and_the_length() {
        let alignment = Alignment {
            memory: 512,
            length: 512,
        };
        assert!(alignment.fits(0x1000, 512));
        assert!(alignment.fits(0x1200, 4096));
        assert!(alignment.fits(0x1000, 0));
        assert!(!alignment.fits(0x1001, 512));
        assert!(!alignment.fits(0x1000, 100));
        // Any address will do for storage that asks for none.
        let loose = Alignment {
            memory: 1,
            length: 512,
        };
        assert!(loose.fits(0x1001, 512));
    }

    #[test]
    fn enabling_switches_the_file_to_direct_io() {
        let Some((file, alignment)) = direct_image(8 * 512) else {
            return;
        };
        // SAFETY: F_GETFL takes no pointer, and the fd is open.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(flags & libc::O_DIRECT, 0);
        assert!(alignment.memory.is_power_of_two() && alignment.memory <= 4096);
        assert!(512_usize.is_multiple_of(alignment.length));

        // The kernel means it. Through an aligned buffer a sector goes in
        // and comes back.
        let mut buffer = AlignedBuffer::new(512);
        buffer.bytes().fill(0xAB);
        file.write_all_at(buffer.bytes(), 512).unwrap();
        buffer.bytes().fill(0);
        file.read_exact_at(buffer.bytes(), 512).unwrap();
        assert_eq!(buffer.bytes(), [0xAB; 512]);
        // A clone of the handle is direct too: the flag belongs to the
        // open file, not to the descriptor.
        let clone = file.try_clone().unwrap();
        // SAFETY: as above.
        let flags = unsafe { libc::fcntl(clone.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(flags & libc::O_DIRECT, 0);
    }

    #[test]
    fn guest_bytes_read_and_fill_the_buffers_in_order() {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x4000)]).unwrap();
        let buffers = [
            Buffer {
                addr: GuestAddress(0x1000),
                len: 3,
            },
            Buffer {
                addr: GuestAddress(0x2000),
                len: 0,
            },
            Buffer {
                addr: GuestAddress(0x3000),
                len: 5,
            },
        ];

        let mut stream = GuestBytes::new(&mem, &buffers);
        stream.write_all(b"abcdefgh").unwrap();
        // Full: one more byte has nowhere to go.
        assert!(stream.write_all(b"i").is_err());
        let mut first = [0_u8; 4];
        mem.read_slice(&mut first, GuestAddress(0x1000)).unwrap();
        assert_eq!(&first, b"abc\0");
        let mut second = [0_u8; 6];
        mem.read_slice(&mut second, GuestAddress(0x3000)).unwrap();
        assert_eq!(&second, b"defgh\0");

        let mut stream = GuestBytes::new(&mem, &buffers);
        let mut some = [0_u8; 4];
        stream.read_exact(&mut some).unwrap();
        assert_eq!(&some, b"abcd");
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"efgh");
    }
}
