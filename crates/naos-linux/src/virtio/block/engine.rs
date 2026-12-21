// engine.rs
//
// Doing a block request against the image file.
//
// This is the synchronous engine: each request is a positioned read or write
// on the file, done before the next request is looked at, on the event-loop
// thread. A slow disk therefore holds up the console for as long as one
// request takes. The asynchronous engine (IMPL-0004 Phase 3) is the answer
// to that; this one is the simple, obviously correct version it will be
// checked against.
//
// Data is copied through a fixed buffer, a chunk at a time, so a request's
// size never decides how much memory naos allocates. A guest chooses that
// size.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;

use super::direct::AlignedBuffer;

/// The size of a sector. Fixed by the virtio specification, whatever the
/// host file system's block size is.
pub const SECTOR_SIZE: u64 = 512;

/// How much data is copied at a time.
const CHUNK: usize = 64 * 1024;

/// Where on an image of `capacity` sectors the `len` bytes at `sector` are.
///
/// # Errors
///
/// Fails unless all of them are on the disk and `len` is a whole number of
/// sectors.
pub fn byte_offset(capacity: u64, sector: u64, len: u64) -> io::Result<u64> {
    let out_of_range = || io::Error::new(io::ErrorKind::InvalidInput, "outside the disk");
    if !len.is_multiple_of(SECTOR_SIZE) {
        return Err(out_of_range());
    }
    let end = sector
        .checked_add(len / SECTOR_SIZE)
        .ok_or_else(out_of_range)?;
    if end > capacity {
        return Err(out_of_range());
    }
    // No overflow: `sector` is at most the capacity, which came from a
    // length in bytes.
    Ok(sector * SECTOR_SIZE)
}

/// Serves requests with blocking reads and writes on the image.
pub struct SyncEngine {
    image: File,
    /// The size of the disk in sectors.
    capacity: u64,
    /// Aligned, so that it also serves an image switched to direct I/O.
    buffer: AlignedBuffer,
}

impl SyncEngine {
    /// An engine over `image`, which must be open for reading and writing.
    ///
    /// The disk is as large as the file, rounded down to a whole sector.
    pub fn new(image: File) -> io::Result<Self> {
        let capacity = image.metadata()?.len() / SECTOR_SIZE;
        Ok(Self {
            image,
            capacity,
            buffer: AlignedBuffer::new(CHUNK),
        })
    }

    /// The size of the disk in sectors.
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Copy `len` bytes of the disk, starting at `sector`, to `out`.
    ///
    /// # Errors
    ///
    /// Fails, having written nothing, if the range is not on the disk. Fails,
    /// possibly having written part, if the image cannot be read.
    pub fn read(&mut self, sector: u64, len: usize, out: &mut impl Write) -> io::Result<()> {
        let mut offset = byte_offset(self.capacity, sector, len as u64)?;
        let mut left = len;
        while left > 0 {
            let chunk = &mut self.buffer.bytes()[..left.min(CHUNK)];
            self.image.read_exact_at(chunk, offset)?;
            out.write_all(chunk)?;
            left -= chunk.len();
            offset += chunk.len() as u64;
        }
        Ok(())
    }

    /// Copy `len` bytes from `input` to the disk, starting at `sector`.
    ///
    /// # Errors
    ///
    /// Fails, having written nothing, if the range is not on the disk. Fails,
    /// possibly having written part, if the image cannot be written.
    pub fn write(&mut self, sector: u64, len: usize, input: &mut impl Read) -> io::Result<()> {
        let mut offset = byte_offset(self.capacity, sector, len as u64)?;
        let mut left = len;
        while left > 0 {
            let chunk = &mut self.buffer.bytes()[..left.min(CHUNK)];
            input.read_exact(chunk)?;
            self.image.write_all_at(chunk, offset)?;
            left -= chunk.len();
            offset += chunk.len() as u64;
        }
        Ok(())
    }

    /// Make every write so far durable: on the disk under the image, not
    /// only in the host's page cache.
    pub fn flush(&mut self) -> io::Result<()> {
        self.image.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{Cursor, Seek, SeekFrom};
    use std::os::unix::fs::FileExt;

    use super::{CHUNK, SyncEngine};
    use crate::virtio::block::tests::image;

    /// An image of `sectors` sectors where every byte is its sector's number.
    fn numbered(sectors: u8) -> File {
        let file = image(u64::from(sectors) * 512);
        for sector in 0..sectors {
            file.write_all_at(&[sector; 512], u64::from(sector) * 512)
                .unwrap();
        }
        file
    }

    #[test]
    fn a_read_returns_the_sectors_asked_for() {
        let mut engine = SyncEngine::new(numbered(8)).unwrap();
        assert_eq!(engine.capacity(), 8);
        let mut out = Vec::new();
        engine.read(3, 1024, &mut out).unwrap();
        assert_eq!(out[..512], [3; 512]);
        assert_eq!(out[512..], [4; 512]);
    }

    #[test]
    fn a_write_lands_at_its_sector_and_nowhere_else() {
        let file = numbered(8);
        let check = file.try_clone().unwrap();
        let mut engine = SyncEngine::new(file).unwrap();
        engine
            .write(5, 512, &mut Cursor::new([0xAB_u8; 512]))
            .unwrap();

        let mut whole = [0_u8; 8 * 512];
        check.read_exact_at(&mut whole, 0).unwrap();
        for (sector, bytes) in whole.chunks(512).enumerate() {
            let expected = if sector == 5 {
                0xAB
            } else {
                u8::try_from(sector).unwrap()
            };
            assert_eq!(bytes, [expected; 512], "sector {sector}");
        }
    }

    #[test]
    fn data_larger_than_the_copy_buffer_goes_through_whole() {
        let len = 2 * CHUNK + 512;
        let pattern: Vec<u8> = (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect();
        let mut engine = SyncEngine::new(image(len as u64 + 512)).unwrap();
        engine.write(1, len, &mut Cursor::new(&pattern)).unwrap();
        let mut out = Vec::new();
        engine.read(1, len, &mut out).unwrap();
        assert_eq!(out, pattern);
    }

    #[test]
    fn the_last_sector_is_on_the_disk_and_the_one_after_is_not() {
        let mut engine = SyncEngine::new(numbered(8)).unwrap();
        let mut out = Vec::new();
        engine.read(7, 512, &mut out).unwrap();
        assert_eq!(out, [7; 512]);

        for (sector, len) in [(8, 512), (7, 1024), (0, 9 * 512), (u64::MAX, 512)] {
            let mut out = Vec::new();
            assert!(engine.read(sector, len, &mut out).is_err(), "{sector}");
            assert!(out.is_empty(), "{sector}: something was read");
            let mut data = Cursor::new(vec![0xAB_u8; len]);
            assert!(engine.write(sector, len, &mut data).is_err(), "{sector}");
            assert_eq!(data.position(), 0, "{sector}: something was taken");
        }
    }

    #[test]
    fn a_length_that_is_not_whole_sectors_is_refused() {
        let mut engine = SyncEngine::new(numbered(8)).unwrap();
        for len in [1, 511, 513] {
            assert!(engine.read(0, len, &mut Vec::new()).is_err(), "{len}");
            let mut data = Cursor::new(vec![0_u8; len]);
            assert!(engine.write(0, len, &mut data).is_err(), "{len}");
        }
        // Nothing at all is fine, and does nothing.
        engine.read(0, 0, &mut Vec::new()).unwrap();
        engine.read(8, 0, &mut Vec::new()).unwrap();
    }

    #[test]
    fn a_write_does_not_grow_the_image() {
        let mut file = image(4 * 512 + 100);
        let mut engine = SyncEngine::new(file.try_clone().unwrap()).unwrap();
        // The partial sector at the end is not part of the disk.
        assert_eq!(engine.capacity(), 4);
        assert!(engine.write(4, 512, &mut Cursor::new([0_u8; 512])).is_err());
        assert_eq!(file.seek(SeekFrom::End(0)).unwrap(), 4 * 512 + 100);
    }

    #[test]
    fn a_flush_succeeds() {
        // That the data reached the disk under the file cannot be seen from
        // here. The durability e2e test is what checks a flush end to end.
        let mut engine = SyncEngine::new(numbered(1)).unwrap();
        engine.flush().unwrap();
    }
}
