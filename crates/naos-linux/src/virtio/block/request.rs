// request.rs
//
// Reading what a block request asks for.
//
// A request starts with a 16-byte header, little-endian:
//
//   bytes 0-3    type      0 = read, 1 = write, 4 = flush
//   bytes 4-7    reserved
//   bytes 8-15   sector    where on the disk, in 512-byte sectors
//
// How much to read or write is not in the header. It is the size of the
// buffers that follow: for a write, the readable bytes after the header; for
// a read, the writable bytes before the status byte.

use std::io::Read;

use virtio_bindings::virtio_blk::{VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT};
use virtio_queue::Reader;

/// What the driver asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Read `len` bytes of the disk, starting at `sector`, into the request.
    Read {
        /// The first sector to read.
        sector: u64,
        /// How many bytes to read.
        len: usize,
    },
    /// Write the `len` bytes that follow the header to the disk at `sector`.
    Write {
        /// The first sector to write.
        sector: u64,
        /// How many bytes to write.
        len: usize,
    },
    /// Make every write so far durable.
    Flush,
    /// A request type this device does not serve.
    Unsupported,
}

/// Read a request's header from `input`, leaving `input` at the data of a
/// write. `data_room` is the number of writable bytes before the status
/// byte.
///
/// Returns `None` if the header is cut short.
pub fn parse(input: &mut Reader, data_room: usize) -> Option<Request> {
    let mut header = [0_u8; 16];
    input.read_exact(&mut header).ok()?;
    let [t0, t1, t2, t3, _, _, _, _, sector @ ..] = header;
    let sector = u64::from_le_bytes(sector);
    Some(match u32::from_le_bytes([t0, t1, t2, t3]) {
        VIRTIO_BLK_T_IN => Request::Read {
            sector,
            len: data_room,
        },
        VIRTIO_BLK_T_OUT => Request::Write {
            sector,
            len: input.available_bytes(),
        },
        VIRTIO_BLK_T_FLUSH => Request::Flush,
        _ => Request::Unsupported,
    })
}
