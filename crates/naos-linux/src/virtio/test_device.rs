// test_device.rs
//
// A loopback device: it answers every request with the request's own input.
//
// It exists to exercise everything a real device will rely on, from the
// guest's first register read to an interrupt for a finished request,
// without a disk or a network behind it. `--virtio-test-device` puts one in
// a VM.
//
// No guest has a driver for it. Linux finds it, reads its type, matches no
// driver, and leaves it alone, which is enough to test discovery. The data
// path is tested by code that plays the driver's part.
//
// The device has one queue, no features and no configuration. A request is
// some readable buffers followed by some writable ones. The device copies as
// much of the readable bytes as fits into the writable buffers.

use std::io;
use std::sync::Arc;

use anyhow::{Context, Result};
use virtio_queue::Queue;
use vm_memory::GuestMemoryMmap;

use super::device::{Interrupt, VirtioDevice};
use super::queue::serve_requests;

/// The loopback device's type. The virtio specification assigns device types
/// from 1 upward and is nowhere near this one, so no guest driver claims it.
pub const DEVICE_TYPE: u32 = 0xFFFF;

/// The size of the device's queue.
const QUEUE_SIZE: u16 = 64;

/// What a running device holds, from `activate` to `reset`.
struct Running {
    mem: Arc<GuestMemoryMmap>,
    queue: Queue,
    interrupt: Interrupt,
}

/// A virtio device that echoes each request back.
#[derive(Default)]
pub struct TestDevice {
    running: Option<Running>,
}

impl VirtioDevice for TestDevice {
    fn device_type(&self) -> u32 {
        DEVICE_TYPE
    }

    fn device_features(&self) -> u64 {
        0
    }

    fn ack_features(&mut self, _features: u64) {}

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE]
    }

    fn read_config(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }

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
        let served = serve_requests(&mut running.queue, &running.mem, |input, answer| {
            // The copy ends with an error when the room runs out, having
            // written what fits. That is the answer the driver gets, so the
            // error is not one.
            let _ = io::copy(input, answer);
            answer.bytes_written()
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
    use std::sync::{Arc, Mutex};

    use virtio_bindings::virtio_mmio as reg;
    use virtio_queue::desc::RawDescriptor;
    use virtio_queue::desc::split::Descriptor;
    use virtio_queue::mock::MockSplitQueue;
    use vm_memory::{Address, Bytes, GuestAddress, GuestMemoryMmap};

    use super::{DEVICE_TYPE, QUEUE_SIZE, TestDevice};
    use crate::virtio::device::{Interrupt, VirtioDevice};
    use crate::virtio::transport::MmioTransport;

    /// Descriptor flags: another descriptor follows, and the device may
    /// write to this buffer.
    const NEXT: u16 = 1;
    const WRITE: u16 = 2;

    /// Where the tests keep the queue and the two buffers of a request. In
    /// the second megabyte, clear of everything `boot.rs` puts in a guest.
    const QUEUE_ADDR: u64 = 0x18_0000;
    pub const INPUT_ADDR: u64 = 0x19_0000;
    pub const ANSWER_ADDR: u64 = 0x19_1000;

    /// Do what a guest driver does to bring the device up, through `write`,
    /// which writes one register of the device. The device's queue is the
    /// one in `vq`.
    pub fn bring_up(mut write: impl FnMut(u32, u32), vq: &MockSplitQueue<'_, GuestMemoryMmap>) {
        // The halves of a guest address, low then high.
        let halves = |addr: GuestAddress| {
            let raw = addr.raw_value();
            let low = u32::try_from(raw & 0xFFFF_FFFF).unwrap();
            let high = u32::try_from(raw >> 32).unwrap();
            (low, high)
        };
        write(reg::VIRTIO_MMIO_STATUS, 0);
        write(reg::VIRTIO_MMIO_STATUS, 1); // ACKNOWLEDGE
        write(reg::VIRTIO_MMIO_STATUS, 3); // DRIVER
        write(reg::VIRTIO_MMIO_DRIVER_FEATURES_SEL, 1);
        write(reg::VIRTIO_MMIO_DRIVER_FEATURES, 1); // VERSION_1
        write(reg::VIRTIO_MMIO_STATUS, 11); // FEATURES_OK
        write(reg::VIRTIO_MMIO_QUEUE_SEL, 0);
        write(reg::VIRTIO_MMIO_QUEUE_NUM, QUEUE_SIZE.into());
        for (low, addr) in [
            (reg::VIRTIO_MMIO_QUEUE_DESC_LOW, vq.desc_table_addr()),
            (reg::VIRTIO_MMIO_QUEUE_AVAIL_LOW, vq.avail_addr()),
            (reg::VIRTIO_MMIO_QUEUE_USED_LOW, vq.used_addr()),
        ] {
            let (low_half, high_half) = halves(addr);
            write(low, low_half);
            write(low + 4, high_half);
        }
        write(reg::VIRTIO_MMIO_QUEUE_READY, 1);
        write(reg::VIRTIO_MMIO_STATUS, 15); // DRIVER_OK
    }

    /// Lay out the device's queue in guest memory, as a driver would.
    pub fn queue(mem: &GuestMemoryMmap) -> MockSplitQueue<'_, GuestMemoryMmap> {
        MockSplitQueue::create(mem, GuestAddress(QUEUE_ADDR), QUEUE_SIZE)
    }

    /// Put one request on the queue: `input` to read, and `room` bytes at
    /// `ANSWER_ADDR` for the answer.
    pub fn add_request(
        mem: &GuestMemoryMmap,
        vq: &MockSplitQueue<'_, GuestMemoryMmap>,
        input: &[u8],
        room: u32,
    ) {
        mem.write_slice(input, GuestAddress(INPUT_ADDR)).unwrap();
        let input_len = u32::try_from(input.len()).unwrap();
        vq.add_desc_chains(
            &[
                RawDescriptor::from(Descriptor::new(INPUT_ADDR, input_len, NEXT, 1)),
                RawDescriptor::from(Descriptor::new(ANSWER_ADDR, room, WRITE, 0)),
            ],
            0,
        )
        .unwrap();
    }

    /// What the device returned for the `index`th finished request:
    /// (the request's first descriptor, the bytes written).
    pub fn used(vq: &MockSplitQueue<'_, GuestMemoryMmap>, index: usize) -> (u32, u32) {
        let element = vq.used().ring().ref_at(index).unwrap().load();
        (element.id(), element.len())
    }

    pub fn used_count(vq: &MockSplitQueue<'_, GuestMemoryMmap>) -> u16 {
        u16::from_le(vq.used().idx().load())
    }

    fn memory() -> Arc<GuestMemoryMmap> {
        Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x20_0000)]).unwrap())
    }

    /// A loopback device behind a transport, brought up over `mem`.
    fn running(mem: &Arc<GuestMemoryMmap>) -> Mutex<MmioTransport> {
        let device = Box::new(TestDevice::default());
        let transport = Mutex::new(MmioTransport::new(device, Arc::clone(mem)).unwrap());
        bring_up(
            |offset, value| write(&transport, offset, value),
            &queue(mem),
        );
        assert_eq!(read(&transport, reg::VIRTIO_MMIO_STATUS), 15);
        transport
    }

    fn write(transport: &Mutex<MmioTransport>, offset: u32, value: u32) {
        let mut transport = transport.lock().unwrap();
        transport.write(offset.into(), &value.to_le_bytes());
    }

    fn read(transport: &Mutex<MmioTransport>, offset: u32) -> u32 {
        let mut bytes = [0xAA_u8; 4];
        transport.lock().unwrap().read(offset.into(), &mut bytes);
        u32::from_le_bytes(bytes)
    }

    fn answer(mem: &GuestMemoryMmap, len: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; len];
        mem.read_slice(&mut bytes, GuestAddress(ANSWER_ADDR))
            .unwrap();
        bytes
    }

    #[test]
    fn the_guest_sees_a_device_with_one_queue_and_no_config() {
        let mem = memory();
        let device = Box::new(TestDevice::default());
        let transport = Mutex::new(MmioTransport::new(device, mem).unwrap());
        assert_eq!(read(&transport, reg::VIRTIO_MMIO_DEVICE_ID), DEVICE_TYPE);
        assert_eq!(read(&transport, reg::VIRTIO_MMIO_QUEUE_NUM_MAX), 64);
        write(&transport, reg::VIRTIO_MMIO_QUEUE_SEL, 1);
        assert_eq!(read(&transport, reg::VIRTIO_MMIO_QUEUE_NUM_MAX), 0);
        // Only VERSION_1, which the transport adds.
        assert_eq!(read(&transport, reg::VIRTIO_MMIO_DEVICE_FEATURES), 0);
        write(&transport, reg::VIRTIO_MMIO_DEVICE_FEATURES_SEL, 1);
        assert_eq!(read(&transport, reg::VIRTIO_MMIO_DEVICE_FEATURES), 1);
        assert_eq!(read(&transport, reg::VIRTIO_MMIO_CONFIG), 0);
    }

    #[test]
    fn a_request_comes_back_with_its_own_input_and_an_interrupt() {
        let mem = memory();
        let transport = running(&mem);
        let vq = queue(&mem);
        add_request(&mem, &vq, b"hello", 8);
        mem.write_slice(&[0xEE; 8], GuestAddress(ANSWER_ADDR))
            .unwrap();

        // The kick, as the event loop delivers it.
        transport.lock().unwrap().process_queue(0);

        assert_eq!(used_count(&vq), 1);
        assert_eq!(used(&vq, 0), (0, 5));
        // Five bytes written, and the rest of the room left alone.
        assert_eq!(answer(&mem, 8), b"hello\xEE\xEE\xEE");
        assert_eq!(
            read(&transport, reg::VIRTIO_MMIO_INTERRUPT_STATUS),
            reg::VIRTIO_MMIO_INT_VRING
        );
        let transport = transport.lock().unwrap();
        assert_eq!(transport.interrupt().irqfd().read().unwrap(), 1);
    }

    #[test]
    fn an_answer_is_cut_to_the_room_the_driver_gave() {
        let mem = memory();
        let transport = running(&mem);
        let vq = queue(&mem);
        add_request(&mem, &vq, b"0123456789", 4);
        mem.write_slice(&[0xEE; 8], GuestAddress(ANSWER_ADDR))
            .unwrap();

        transport.lock().unwrap().process_queue(0);
        assert_eq!(used(&vq, 0), (0, 4));
        assert_eq!(answer(&mem, 8), b"0123\xEE\xEE\xEE\xEE");
    }

    #[test]
    fn a_kick_with_nothing_waiting_does_not_interrupt() {
        let mem = memory();
        let transport = running(&mem);
        let vq = queue(&mem);

        transport.lock().unwrap().process_queue(0);
        assert_eq!(used_count(&vq), 0);
        assert_eq!(read(&transport, reg::VIRTIO_MMIO_INTERRUPT_STATUS), 0);
        assert!(
            transport
                .lock()
                .unwrap()
                .interrupt()
                .irqfd()
                .read()
                .is_err()
        );
    }

    #[test]
    fn a_reset_device_serves_nothing_until_it_is_brought_up_again() {
        let mem = memory();
        let transport = running(&mem);
        let vq = queue(&mem);
        add_request(&mem, &vq, b"hello", 8);

        write(&transport, reg::VIRTIO_MMIO_STATUS, 0);
        transport.lock().unwrap().process_queue(0);
        assert_eq!(used_count(&vq), 0);

        // The same driver steps again. The request is still waiting.
        bring_up(|offset, value| write(&transport, offset, value), &vq);
        transport.lock().unwrap().process_queue(0);
        assert_eq!(used_count(&vq), 1);
        assert_eq!(used(&vq, 0), (0, 5));
    }

    #[test]
    fn a_queue_the_driver_broke_makes_the_device_need_a_reset() {
        let mem = memory();
        let transport = running(&mem);
        let vq = queue(&mem);
        add_request(&mem, &vq, b"hello", 8);
        // Claim more requests than the queue can hold.
        let index = vq.avail_addr().checked_add(2).unwrap();
        mem.write_obj((QUEUE_SIZE + 1).to_le(), index).unwrap();

        transport.lock().unwrap().process_queue(0);
        // DRIVER_OK and the rest, with DEVICE_NEEDS_RESET, and the driver is
        // told by a configuration-change interrupt.
        assert_eq!(read(&transport, reg::VIRTIO_MMIO_STATUS), 15 | 64);
        assert_eq!(
            read(&transport, reg::VIRTIO_MMIO_INTERRUPT_STATUS),
            reg::VIRTIO_MMIO_INT_CONFIG
        );
    }

    // The transport stops kicks from reaching a device that is not running,
    // so the device's own reset is tested without one.
    #[test]
    fn the_device_gives_up_its_queue_when_reset() {
        let mem = memory();
        let vq = queue(&mem);
        add_request(&mem, &vq, b"hello", 8);
        let interrupt = Interrupt::new().unwrap();
        let mut device = TestDevice::default();

        // Not yet activated: nothing to serve.
        device.process_queue(0).unwrap();
        assert_eq!(used_count(&vq), 0);

        let queues = vec![vq.create_queue().unwrap()];
        device.activate(Arc::clone(&mem), queues, interrupt.clone());
        device.reset();
        device.process_queue(0).unwrap();
        assert_eq!(used_count(&vq), 0);
        assert_eq!(interrupt.status(), 0);
        // The device let go of guest memory too.
        assert_eq!(Arc::strong_count(&mem), 1);
    }
}
