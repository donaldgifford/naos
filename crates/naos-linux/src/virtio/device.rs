// device.rs
//
// The trait a virtio device implements, and how it interrupts the guest.
//
// The transport owns everything the virtio specification defines for all
// devices: the registers, the status handshake, feature negotiation. A device
// supplies only what is its own. It never sees a register offset, a status
// byte, or an interrupt number.
//
// A device's life, as the transport drives it:
//
//   1. The driver negotiates features: `device_features`, then `ack_features`.
//   2. The driver sets up the queues and says go: `activate`. From here on the
//      device owns its queues.
//   3. The driver puts requests on a queue and kicks it: `process_queue`, on
//      the event-loop thread. The device answers through the queue and calls
//      `Interrupt::signal_used_buffer`.
//   4. The driver resets the device: `reset`. Back to step 1.

use std::io;
use std::os::fd::RawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::Result;
use virtio_bindings::virtio_mmio::{VIRTIO_MMIO_INT_CONFIG, VIRTIO_MMIO_INT_VRING};
use virtio_queue::Queue;
use vm_memory::GuestMemoryMmap;
use vmm_sys_util::eventfd::EventFd;

/// A virtio device, as its transport sees it.
///
/// `Send`, because the transport is shared between the vCPU thread, which
/// handles the guest's register accesses, and the event-loop thread, which
/// serves the queues.
pub trait VirtioDevice: Send {
    /// The device type, for the `DeviceID` register (virtio 1.2 section 5):
    /// 1 is a network card, 2 is a block device.
    fn device_type(&self) -> u32;

    /// The feature bits this device offers. The transport adds
    /// `VIRTIO_F_VERSION_1` itself.
    fn device_features(&self) -> u64;

    /// The features the driver accepted: a subset of what was offered. Called
    /// once per negotiation, when the driver sets `FEATURES_OK`.
    fn ack_features(&mut self, features: u64);

    /// The largest size each of the device's queues may have. Its length is
    /// the number of queues. Each size must be a power of two, at most 32768.
    fn queue_max_sizes(&self) -> &[u16];

    /// Read from the device's own configuration space: a block device's
    /// capacity, a network card's MAC address. `offset` counts from the start
    /// of that space. Bytes the device does not have must be filled with zero.
    fn read_config(&self, offset: u64, data: &mut [u8]);

    /// Write to the device's configuration space. A device with nothing
    /// writable ignores this.
    fn write_config(&mut self, offset: u64, data: &[u8]);

    /// The driver has set the device up and it may run. Called once per
    /// handshake, when the driver sets `DRIVER_OK`.
    ///
    /// `queues` are in the order of `queue_max_sizes`, as the driver
    /// configured them. A queue the driver did not set up is not ready, and
    /// yields no requests.
    fn activate(&mut self, mem: Arc<GuestMemoryMmap>, queues: Vec<Queue>, interrupt: Interrupt);

    /// The driver has put requests on queue `index`. Called on the event-loop
    /// thread, and only between `activate` and `reset`.
    ///
    /// Returns `true` if requests may still be waiting, because the device
    /// stopped before the queue was empty. It is then called again, after the
    /// event loop has done its other work.
    ///
    /// # Errors
    ///
    /// An error means the device cannot go on, for example because a queue is
    /// unusable. The transport then tells the driver the device needs a reset.
    fn process_queue(&mut self, index: usize) -> Result<bool>;

    /// A file descriptor of the device's own that the event loop should
    /// watch, if it has one: news from somewhere other than the driver, such
    /// as the kernel finishing a request it was given, or a frame arriving
    /// from the network. It must stay open for as long as the device lives.
    ///
    /// The loop calls `process_event` when the descriptor becomes readable,
    /// and not again until something new arrives (it is watched
    /// edge-triggered). So `process_event` has to take everything there is,
    /// or return `true`, or know what else will bring it back.
    fn event(&self) -> Option<RawFd> {
        None
    }

    /// The descriptor from `event` became readable, or an earlier call
    /// returned `true`. Reading the descriptor is the device's job. Called
    /// on the event-loop thread, and only between `activate` and `reset`.
    ///
    /// Returns `true` to be called again after the event loop has done its
    /// other work, as `process_queue` does.
    ///
    /// # Errors
    ///
    /// As for `process_queue`.
    fn process_event(&mut self) -> Result<bool> {
        Ok(false)
    }

    /// The VM is being paused: finish whatever the device has under way
    /// that would write to the guest's memory or its queues later on, and
    /// start nothing new. Called with the vCPUs and the event loop already
    /// stopped, between `activate` and `reset`. May wait for the host.
    ///
    /// A device that does all its work inside `process_queue` and
    /// `process_event` has nothing under way between calls, which is the
    /// default.
    ///
    /// # Errors
    ///
    /// As for `process_queue`.
    fn quiesce(&mut self) -> Result<()> {
        Ok(())
    }

    /// The driver reset the device. Drop the queues and anything else that
    /// came from `activate` or `ack_features`.
    fn reset(&mut self);
}

/// How a device interrupts the guest.
///
/// A virtio-mmio device has one interrupt line and two reasons to raise it.
/// The driver's interrupt handler reads the `InterruptStatus` register to
/// learn which, and writes `InterruptACK` to clear them. This holds both
/// halves: the status bits, and the eventfd that KVM turns into the interrupt
/// (an irqfd, bound to the device's interrupt line in `notify.rs`).
///
/// The status is atomic and the handle is cheap to clone, so a device can
/// signal from any thread without the transport's lock.
#[derive(Clone)]
pub struct Interrupt {
    status: Arc<AtomicU32>,
    irqfd: Arc<EventFd>,
}

impl Interrupt {
    /// A new interrupt line with nothing pending.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            status: Arc::default(),
            // Nonblocking: KVM reads it, not naos, but a write must never
            // block the thread that signals.
            irqfd: Arc::new(EventFd::new(libc::EFD_NONBLOCK)?),
        })
    }

    /// The device has returned at least one request through a used ring.
    pub fn signal_used_buffer(&self) -> io::Result<()> {
        self.signal(VIRTIO_MMIO_INT_VRING)
    }

    /// The device's configuration or its status changed.
    pub fn signal_config_change(&self) -> io::Result<()> {
        self.signal(VIRTIO_MMIO_INT_CONFIG)
    }

    fn signal(&self, reason: u32) -> io::Result<()> {
        // The bit first: the guest's handler may run as soon as the eventfd
        // is written, and must find a reason.
        self.status.fetch_or(reason, Ordering::SeqCst);
        self.irqfd.write(1)
    }

    /// The `InterruptStatus` register: the reasons not yet acknowledged.
    pub fn status(&self) -> u32 {
        self.status.load(Ordering::SeqCst)
    }

    /// A write to `InterruptACK`: the driver has handled these reasons.
    pub fn acknowledge(&self, reasons: u32) {
        self.status.fetch_and(!reasons, Ordering::SeqCst);
    }

    /// Forget every pending reason, for a device reset.
    pub fn clear(&self) {
        self.status.store(0, Ordering::SeqCst);
    }

    /// The eventfd to bind to the device's interrupt line.
    pub fn irqfd(&self) -> &EventFd {
        &self.irqfd
    }
}

#[cfg(test)]
mod tests {
    use virtio_bindings::virtio_mmio::{VIRTIO_MMIO_INT_CONFIG, VIRTIO_MMIO_INT_VRING};

    use super::Interrupt;

    #[test]
    fn a_signal_sets_its_reason_and_writes_the_irqfd() {
        let interrupt = Interrupt::new().unwrap();
        assert_eq!(interrupt.status(), 0);
        // Nonblocking and never written: the read fails.
        assert!(interrupt.irqfd().read().is_err());

        interrupt.signal_used_buffer().unwrap();
        assert_eq!(interrupt.status(), VIRTIO_MMIO_INT_VRING);
        assert_eq!(interrupt.irqfd().read().unwrap(), 1);

        interrupt.signal_config_change().unwrap();
        assert_eq!(
            interrupt.status(),
            VIRTIO_MMIO_INT_VRING | VIRTIO_MMIO_INT_CONFIG
        );
        assert_eq!(interrupt.irqfd().read().unwrap(), 1);
    }

    #[test]
    fn acknowledging_clears_only_the_reasons_named() {
        let interrupt = Interrupt::new().unwrap();
        interrupt.signal_used_buffer().unwrap();
        interrupt.signal_config_change().unwrap();

        interrupt.acknowledge(VIRTIO_MMIO_INT_VRING);
        assert_eq!(interrupt.status(), VIRTIO_MMIO_INT_CONFIG);
        interrupt.clear();
        assert_eq!(interrupt.status(), 0);
    }

    #[test]
    fn a_clone_is_the_same_interrupt_line() {
        let interrupt = Interrupt::new().unwrap();
        let clone = interrupt.clone();
        clone.signal_used_buffer().unwrap();
        assert_eq!(interrupt.status(), VIRTIO_MMIO_INT_VRING);
        assert_eq!(interrupt.irqfd().read().unwrap(), 1);
    }
}
