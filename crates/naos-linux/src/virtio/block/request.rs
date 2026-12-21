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

use virtio_bindings::virtio_blk::{VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT};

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

/// How long a request's header is.
pub const HEADER_LEN: usize = 16;

/// Work out what a request asks for. `payload` is the number of readable
/// bytes after the header, and `data_room` the number of writable bytes
/// before the status byte.
pub fn parse(header: [u8; HEADER_LEN], payload: usize, data_room: usize) -> Request {
    let [t0, t1, t2, t3, _, _, _, _, sector @ ..] = header;
    let sector = u64::from_le_bytes(sector);
    match u32::from_le_bytes([t0, t1, t2, t3]) {
        VIRTIO_BLK_T_IN => Request::Read {
            sector,
            len: data_room,
        },
        VIRTIO_BLK_T_OUT => Request::Write {
            sector,
            len: payload,
        },
        VIRTIO_BLK_T_FLUSH => Request::Flush,
        _ => Request::Unsupported,
    }
}
