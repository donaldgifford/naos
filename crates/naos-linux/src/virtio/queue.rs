// queue.rs
//
// Taking requests off a virtqueue and handing them back.
//
// A split virtqueue (virtio 1.2 section 2.7) is how a driver passes buffers to
// a device. It is three structures in guest memory:
//
//   descriptor table   An array of (address, length, flags, next). Each entry
//                      describes one guest buffer. The NEXT flag chains
//                      entries into one request, and the WRITE flag marks a
//                      buffer the device may write to. The others it may
//                      only read.
//   available ring     Driver to device: the index of the first descriptor of
//                      each new request.
//   used ring          Device to driver: the same index for each finished
//                      request, with how many bytes the device wrote.
//
// A request therefore reads as "here is some input, and here is room for your
// answer": a block read is a header to read, then a data buffer and a status
// byte to write. The specification requires the readable buffers to come
// first.
//
// The rust-vmm `virtio-queue` crate does the ring arithmetic and checks every
// buffer against guest memory. This file adds the loop that every device
// needs around it, and refuses requests the crate lets through but the
// specification does not.

use anyhow::{Context, Result, ensure};
use virtio_queue::{DescriptorChain, Queue, QueueOwnedT, QueueT, Reader, Writer};
use vm_memory::GuestMemoryMmap;

/// What one call to `serve_requests` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Served {
    /// How many requests were returned to the driver.
    pub requests: usize,
    /// The call stopped at its limit, and requests may still be waiting.
    /// Call again, after letting the event loop do its other work.
    pub more: bool,
}

/// Serve the requests waiting on `queue`: at most as many as the queue has
/// entries, which is every request a driver can have waiting at one moment.
///
/// The limit is there for a driver that adds requests as fast as they are
/// served. Without it this call would never return, and it runs on the
/// event-loop thread, which also has the console to serve.
///
/// `serve` is called once per request with its input and its room for an
/// answer, and returns how many bytes of that room the driver should take as
/// written. Whatever it leaves unwritten stays as the driver left it. Each
/// request is then returned to the driver through the used ring, with that
/// length.
///
/// The length is the device's to say because a device does not always fill
/// the room from the front: a block device writes its status into the last
/// byte whether or not it wrote the data before it.
///
/// A malformed request is returned with a length of zero, without calling
/// `serve`. The guest caused it, so it is not an error here.
///
/// # Errors
///
/// Fails when the queue itself is unusable, which is always the driver's
/// doing:
///
/// - the available ring cannot be read, or claims more requests than the
///   queue can hold;
/// - a request starts at a descriptor outside the table, so that there is
///   nothing to return it by;
/// - the used ring cannot be written.
///
/// The requests served before the failure stay served.
pub fn serve_requests(
    queue: &mut Queue,
    mem: &GuestMemoryMmap,
    mut serve: impl FnMut(&mut Reader, &mut Writer) -> usize,
) -> Result<Served> {
    let limit = usize::from(queue.size());
    let mut requests = 0;
    while requests < limit {
        // `Queue::pop_descriptor_chain` would be shorter, but it turns a
        // broken available ring into "no requests", and the queue would then
        // stall without anyone being told.
        let next = queue
            .iter(mem)
            .context("The available ring is unusable")?
            .next();
        let Some(chain) = next else {
            break;
        };
        let head = chain.head_index();
        ensure!(
            head < queue.size(),
            "A request starts at descriptor {head}, outside the table"
        );
        let written = match split(mem, chain) {
            Ok((mut input, mut answer)) => serve(&mut input, &mut answer),
            Err(_) => 0,
        };
        // A chain is at most 2^32 - 1 bytes long, which the crate enforces
        // while walking it, so an honest device cannot fail this.
        let written = u32::try_from(written).context("A request's answer is over 4 GiB")?;
        queue
            .add_used(mem, head, written)
            .context("Failed to return a request through the used ring")?;
        requests += 1;
    }
    Ok(Served {
        requests,
        more: requests == limit,
    })
}

/// Check one request and split it into its input and its room for an answer.
///
/// Fails for a chain that:
///
/// - has no descriptors, because the first one is outside the table;
/// - has a readable buffer after a writable one;
/// - stops at a descriptor that says another follows, which is what a loop or
///   an index outside the table looks like once the crate has cut it short;
/// - has a buffer outside guest memory.
///
/// The guest can rewrite its descriptors after this check, so the order of
/// readable and writable buffers is a courtesy to the device, not a promise.
/// What does hold is that the `Reader` only ever covers buffers marked
/// readable and the `Writer` buffers marked writable, each checked against
/// guest memory when it is built.
fn split<'a>(
    mem: &'a GuestMemoryMmap,
    chain: DescriptorChain<&'a GuestMemoryMmap>,
) -> Result<(Reader<'a>, Writer<'a>)> {
    let mut descriptors = 0_u32;
    let mut writable_seen = false;
    let mut cut_short = false;
    for descriptor in chain.clone() {
        ensure!(
            !writable_seen || descriptor.is_write_only(),
            "A readable buffer follows a writable one"
        );
        writable_seen = descriptor.is_write_only();
        cut_short = descriptor.has_next();
        descriptors += 1;
    }
    ensure!(descriptors > 0, "The chain has no descriptors");
    ensure!(!cut_short, "The chain does not end");

    let input = chain
        .clone()
        .reader(mem)
        .context("A readable buffer is outside guest memory")?;
    let answer = chain
        .writer(mem)
        .context("A writable buffer is outside guest memory")?;
    Ok((input, answer))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use virtio_queue::desc::RawDescriptor;
    use virtio_queue::desc::split::Descriptor;
    use virtio_queue::mock::MockSplitQueue;
    use virtio_queue::{Queue, QueueT};
    use vm_memory::{Address, Bytes, GuestAddress, GuestMemoryMmap};

    use super::{Served, serve_requests};

    /// Guest memory in these tests: 1 MiB from address 0. The queue's own
    /// structures sit at the start, and buffers from `BUFFERS` up.
    const MEM_SIZE: u32 = 0x10_0000;
    const BUFFERS: u64 = 0x1_0000;
    const QUEUE_SIZE: u16 = 16;

    /// Descriptor flags (virtio 1.2 section 2.7.5): another descriptor
    /// follows, and the device may write to this buffer.
    const NEXT: u16 = 1;
    const WRITE: u16 = 2;

    fn memory() -> GuestMemoryMmap {
        GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEM_SIZE as usize)]).unwrap()
    }

    /// One descriptor: a buffer, its flags, and the index of the next one.
    fn descriptor(addr: u64, len: u32, flags: u16, next: u16) -> RawDescriptor {
        RawDescriptor::from(Descriptor::new(addr, len, flags, next))
    }

    /// What the device returned for the `index`th finished request:
    /// (the request's first descriptor, the bytes written).
    fn used(vq: &MockSplitQueue<GuestMemoryMmap>, index: usize) -> (u32, u32) {
        let element = vq.used().ring().ref_at(index).unwrap().load();
        (element.id(), element.len())
    }

    fn used_count(vq: &MockSplitQueue<GuestMemoryMmap>) -> u16 {
        u16::from_le(vq.used().idx().load())
    }

    /// Serve the queue with a device that records each request's input and
    /// answers every request with `answer`.
    fn serve(queue: &mut Queue, mem: &GuestMemoryMmap, answer: &[u8]) -> (usize, Vec<Vec<u8>>) {
        let mut inputs = Vec::new();
        let served = serve_requests(queue, mem, |input, room| {
            let mut bytes = Vec::new();
            input.read_to_end(&mut bytes).unwrap();
            inputs.push(bytes);
            // A short write is fine: the room may be smaller than the answer.
            let _ = room.write(answer).unwrap();
            room.bytes_written()
        })
        .unwrap();
        (served.requests, inputs)
    }

    #[test]
    fn a_request_is_read_answered_and_returned() {
        let mem = memory();
        let vq = MockSplitQueue::new(&mem, QUEUE_SIZE);
        mem.write_slice(b"ping", GuestAddress(BUFFERS)).unwrap();
        mem.write_slice(b"!?", GuestAddress(BUFFERS + 0x100))
            .unwrap();
        // Two readable buffers, then two writable ones of 8 bytes each.
        vq.add_desc_chains(
            &[
                descriptor(BUFFERS, 4, NEXT, 1),
                descriptor(BUFFERS + 0x100, 2, NEXT, 2),
                descriptor(BUFFERS + 0x200, 8, NEXT | WRITE, 3),
                descriptor(BUFFERS + 0x300, 8, WRITE, 0),
            ],
            0,
        )
        .unwrap();
        let mut queue: Queue = vq.create_queue().unwrap();

        let (served, inputs) = serve(&mut queue, &mem, b"0123456789");
        assert_eq!(served, 1);
        // The readable buffers arrive joined, in chain order.
        assert_eq!(inputs, [b"ping!?".to_vec()]);

        // The answer fills the first writable buffer and runs into the second.
        let mut first = [0_u8; 8];
        let mut second = [0_u8; 2];
        mem.read_slice(&mut first, GuestAddress(BUFFERS + 0x200))
            .unwrap();
        mem.read_slice(&mut second, GuestAddress(BUFFERS + 0x300))
            .unwrap();
        assert_eq!((&first, &second), (b"01234567", b"89"));

        // Returned by its first descriptor, with the bytes written.
        assert_eq!(used_count(&vq), 1);
        assert_eq!(used(&vq, 0), (0, 10));
    }

    #[test]
    fn the_readable_buffers_are_never_written() {
        let mem = memory();
        let vq = MockSplitQueue::new(&mem, QUEUE_SIZE);
        mem.write_slice(b"keep", GuestAddress(BUFFERS)).unwrap();
        // A request with input and no room for an answer.
        vq.add_desc_chains(&[descriptor(BUFFERS, 4, 0, 0)], 0)
            .unwrap();
        let mut queue: Queue = vq.create_queue().unwrap();

        let (served, _) = serve(&mut queue, &mem, b"lost");
        assert_eq!(served, 1);
        let mut buffer = [0_u8; 4];
        mem.read_slice(&mut buffer, GuestAddress(BUFFERS)).unwrap();
        assert_eq!(&buffer, b"keep");
        assert_eq!(used(&vq, 0), (0, 0));
    }

    #[test]
    fn requests_are_served_in_the_order_they_were_made() {
        let mem = memory();
        let vq = MockSplitQueue::new(&mem, QUEUE_SIZE);
        mem.write_slice(b"one", GuestAddress(BUFFERS)).unwrap();
        mem.write_slice(b"two", GuestAddress(BUFFERS + 0x100))
            .unwrap();
        // Two requests, each one readable and one writable buffer.
        vq.add_desc_chains(
            &[
                descriptor(BUFFERS, 3, NEXT, 1),
                descriptor(BUFFERS + 0x200, 1, WRITE, 0),
                descriptor(BUFFERS + 0x100, 3, NEXT, 3),
                descriptor(BUFFERS + 0x300, 1, WRITE, 0),
            ],
            0,
        )
        .unwrap();
        let mut queue: Queue = vq.create_queue().unwrap();

        let (served, inputs) = serve(&mut queue, &mem, b"x");
        assert_eq!(served, 2);
        assert_eq!(inputs, [b"one".to_vec(), b"two".to_vec()]);
        assert_eq!(used_count(&vq), 2);
        assert_eq!(used(&vq, 0), (0, 1));
        assert_eq!(used(&vq, 1), (2, 1));

        // Nothing is served twice.
        let (served, inputs) = serve(&mut queue, &mem, b"x");
        assert_eq!((served, inputs.len()), (0, 0));
        assert_eq!(used_count(&vq), 2);
    }

    #[test]
    fn an_empty_queue_serves_nothing() {
        let mem = memory();
        let vq = MockSplitQueue::new(&mem, QUEUE_SIZE);
        let mut queue: Queue = vq.create_queue().unwrap();
        let (served, inputs) = serve(&mut queue, &mem, b"x");
        assert_eq!((served, inputs.len()), (0, 0));
        assert_eq!(used_count(&vq), 0);
    }

    #[test]
    fn a_malformed_request_is_returned_unserved() {
        let outside = u64::from(MEM_SIZE);
        let cases: [(&str, Vec<RawDescriptor>); 5] = [
            (
                "a readable buffer after a writable one",
                vec![
                    descriptor(BUFFERS, 4, NEXT | WRITE, 1),
                    descriptor(BUFFERS + 0x100, 4, 0, 0),
                ],
            ),
            (
                "a next index outside the table",
                vec![descriptor(BUFFERS, 4, NEXT, QUEUE_SIZE)],
            ),
            (
                "a chain that loops",
                vec![
                    descriptor(BUFFERS, 4, NEXT, 1),
                    descriptor(BUFFERS + 0x100, 4, NEXT, 0),
                ],
            ),
            (
                "a readable buffer outside guest memory",
                vec![descriptor(outside, 4, 0, 0)],
            ),
            (
                "a writable buffer that runs off the end of guest memory",
                vec![descriptor(outside - 2, 4, WRITE, 0)],
            ),
        ];
        for (what, descriptors) in cases {
            let mem = memory();
            let vq = MockSplitQueue::new(&mem, QUEUE_SIZE);
            vq.add_desc_chains(&descriptors, 0).unwrap();
            let mut queue: Queue = vq.create_queue().unwrap();

            let (served, inputs) = serve(&mut queue, &mem, b"x");
            assert_eq!(served, 1, "{what}");
            assert!(inputs.is_empty(), "{what}: the device saw the request");
            assert_eq!(used_count(&vq), 1, "{what}");
            assert_eq!(used(&vq, 0), (0, 0), "{what}");
        }
    }

    #[test]
    fn a_good_request_after_a_malformed_one_is_still_served() {
        let mem = memory();
        let vq = MockSplitQueue::new(&mem, QUEUE_SIZE);
        mem.write_slice(b"good", GuestAddress(BUFFERS)).unwrap();
        vq.add_desc_chains(
            &[
                // Outside guest memory.
                descriptor(MEM_SIZE.into(), 4, 0, 0),
                descriptor(BUFFERS, 4, 0, 0),
            ],
            0,
        )
        .unwrap();
        let mut queue: Queue = vq.create_queue().unwrap();

        let (served, inputs) = serve(&mut queue, &mem, b"x");
        assert_eq!(served, 2);
        assert_eq!(inputs, [b"good".to_vec()]);
        assert_eq!(used(&vq, 0), (0, 0));
        assert_eq!(used(&vq, 1), (1, 0));
    }

    #[test]
    fn a_used_ring_outside_guest_memory_is_an_error() {
        let mem = memory();
        let vq = MockSplitQueue::new(&mem, QUEUE_SIZE);
        vq.add_desc_chains(&[descriptor(BUFFERS, 4, 0, 0)], 0)
            .unwrap();
        let mut queue: Queue = vq.create_queue().unwrap();
        queue.set_used_ring_address(Some(MEM_SIZE), None);

        let error = serve_requests(&mut queue, &mem, |_, _| 0).unwrap_err();
        assert!(error.to_string().contains("used ring"), "{error}");
    }

    /// A queue with one good request waiting.
    fn one_request(mem: &GuestMemoryMmap) -> (MockSplitQueue<'_, GuestMemoryMmap>, Queue) {
        let vq = MockSplitQueue::new(mem, QUEUE_SIZE);
        vq.add_desc_chains(&[descriptor(BUFFERS, 4, 0, 0)], 0)
            .unwrap();
        let queue = vq.create_queue().unwrap();
        (vq, queue)
    }

    #[test]
    fn a_request_that_starts_outside_the_table_is_an_error() {
        let mem = memory();
        let (vq, mut queue) = one_request(&mem);
        // Point the available ring's first entry past the last descriptor.
        // The ring is two 16-bit fields, then the entries.
        let first_entry = vq.avail_addr().checked_add(4).unwrap();
        mem.write_obj(QUEUE_SIZE.to_le(), first_entry).unwrap();

        let error = serve_requests(&mut queue, &mem, |_, _| panic!("served")).unwrap_err();
        assert!(error.to_string().contains("outside the table"), "{error}");
        assert_eq!(used_count(&vq), 0);
    }

    #[test]
    fn an_available_ring_that_claims_too_many_requests_is_an_error() {
        let mem = memory();
        let (vq, mut queue) = one_request(&mem);
        // The ring's index says how many requests were ever made. It cannot
        // be more than a whole queue ahead of what was served.
        let index = vq.avail_addr().checked_add(2).unwrap();
        mem.write_obj((QUEUE_SIZE + 1).to_le(), index).unwrap();

        let error = serve_requests(&mut queue, &mem, |_, _| panic!("served")).unwrap_err();
        assert!(error.to_string().contains("available ring"), "{error}");
    }

    #[test]
    fn an_available_ring_outside_guest_memory_is_an_error() {
        let mem = memory();
        let (_vq, mut queue) = one_request(&mem);
        queue.set_avail_ring_address(Some(MEM_SIZE), None);

        let error = serve_requests(&mut queue, &mem, |_, _| panic!("served")).unwrap_err();
        assert!(error.to_string().contains("available ring"), "{error}");
    }

    #[test]
    fn one_call_serves_at_most_a_queue_full_of_requests() {
        let mem = memory();
        let vq = MockSplitQueue::new(&mem, QUEUE_SIZE);
        let request: Vec<RawDescriptor> = (0..QUEUE_SIZE)
            .map(|_| descriptor(BUFFERS, 4, 0, 0))
            .collect();
        // A full queue.
        vq.add_desc_chains(&request, 0).unwrap();
        let mut queue: Queue = vq.create_queue().unwrap();
        // The mock puts the used ring too close behind the available ring
        // for a queue this full: its entries would overwrite the last
        // available ones. Move it clear.
        queue.set_used_ring_address(Some(0x8000), None);

        // A driver that refills the queue while it is being served: every
        // time a request is served, it makes the first one available again.
        let avail_index = vq.avail_addr().checked_add(2).unwrap();
        let mut made = QUEUE_SIZE;
        let served = serve_requests(&mut queue, &mem, |_, _| {
            made = made.wrapping_add(1);
            mem.write_obj(made.to_le(), avail_index).unwrap();
            0
        })
        .unwrap();
        assert_eq!(
            served,
            Served {
                requests: QUEUE_SIZE.into(),
                more: true
            }
        );

        // The next call picks up where this one stopped.
        let served = serve_requests(&mut queue, &mem, |_, _| 0).unwrap();
        assert_eq!(served.requests, usize::from(QUEUE_SIZE));
    }

    #[test]
    fn a_call_that_empties_the_queue_says_so() {
        let mem = memory();
        let (_vq, mut queue) = one_request(&mem);
        let served = serve_requests(&mut queue, &mem, |_, _| 0).unwrap();
        assert_eq!(
            served,
            Served {
                requests: 1,
                more: false
            }
        );
    }
}
