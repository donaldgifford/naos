// serial.rs
//
// 16550 UART emulation.
//
// The kernel writes characters to I/O port 0x3F8 (COM1 base). We intercept
// these writes via KVM vmexit and forward the bytes to the console's output:
// the host's stdout, or a file (see `ConsoleConfig`).
// The kernel also reads status registers (especially LSR at offset 5) to
// check if the transmit buffer is ready; vm-superio handles this state.
//
// The UART raises IRQ 4. The device signals an interrupt by writing its
// `EventFd`, and `register_irq` binds that eventfd to the guest's IRQ line
// with a KVM irqfd, so the write becomes a guest interrupt with no further
// work here. Output needs this as much as input does: the kernel's own
// messages are written by polling, but a guest program writing to the console
// goes through the tty layer, which sends one FIFO of bytes and then waits for
// the "transmitter empty" interrupt before sending more.
//
// Input goes the other way. `stdin.rs` reads the host's stdin on the event-loop
// thread and calls `enqueue`, which puts the bytes in the UART's receive FIFO
// and raises the same interrupt. The guest then reads them one at a time from
// the data register. Two threads use the device, so it sits behind a mutex:
// see `lock`.

use std::io::{self, Write};
use std::ops::Deref;
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};
use kvm_ioctls::VmFd;
use vm_superio::Trigger;
use vm_superio::serial::{Serial, SerialEvents};
use vmm_sys_util::eventfd::EventFd;

/// Adapts vmm-sys-util's `EventFd` to vm-superio's `Trigger` trait.
///
/// `vm-superio`'s `Serial` requires a `Trigger` it can pulse to raise an
/// interrupt. `EventFd` does not implement `Trigger` directly — both are
/// foreign types, so the orphan rule forbids a direct impl — so we wrap it.
/// This is the canonical rust-vmm pattern (Firecracker carries the same
/// wrapper).
pub struct EventFdTrigger(EventFd);

impl Trigger for EventFdTrigger {
    type E = io::Error;

    fn trigger(&self) -> io::Result<()> {
        self.0.write(1)
    }
}

impl Deref for EventFdTrigger {
    type Target = EventFd;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl EventFdTrigger {
    /// Create an interrupt `EventFd` with the given `eventfd(2)` flags.
    pub fn new(flag: i32) -> io::Result<Self> {
        Ok(EventFdTrigger(EventFd::new(flag)?))
    }
}

/// The base I/O port for COM1. Ports 0x3F8 through 0x3FF are the eight
/// registers of the first serial port.
pub const COM1_PORT_BASE: u16 = 0x3F8;

/// The serial device: a 16550 that raises its interrupt through an eventfd,
/// reports an empty receive FIFO through another, and writes what the guest
/// prints to whatever it was made with.
///
/// The output is boxed and not a type parameter: which one it is comes from
/// the VM's definition, at run time.
pub type SerialDevice = Serial<EventFdTrigger, RxEmpty, Box<dyn Write + Send>>;

/// Tells the host when the guest has read everything in the receive FIFO.
///
/// `vm-superio` calls [`SerialEvents::in_buffer_empty`] at that moment, and
/// this writes an eventfd. The stdin reader stops reading while the FIFO is
/// full, and this is how it learns that there is room again.
pub struct RxEmpty(EventFd);

impl SerialEvents for RxEmpty {
    fn buffer_read(&self) {}
    fn out_byte(&self) {}
    fn tx_lost_byte(&self) {}
    fn in_buffer_empty(&self) {
        // The write fails only when the counter is at its maximum, and then
        // the eventfd is readable anyway.
        let _ = self.0.write(1);
    }
}

/// Number of I/O ports the 16550 uses (8 registers).
pub const COM1_PORT_COUNT: u16 = 8;

/// Check whether an I/O port is in the COM1 serial range.
pub fn is_serial_port(port: u16) -> bool {
    (COM1_PORT_BASE..COM1_PORT_BASE + COM1_PORT_COUNT).contains(&port)
}

/// The interrupt line COM1 uses on a PC. With the in-kernel IRQ chip, GSI 4
/// is IRQ 4 on the PIC and pin 4 on the IOAPIC.
pub const SERIAL_GSI: u32 = 4;

/// Deliver the serial device's interrupts to the guest on [`SERIAL_GSI`].
///
/// Needs the in-kernel IRQ chip, so call it after `VmFd::create_irq_chip`.
pub fn register_irq(vm: &VmFd, serial: &SerialDevice) -> Result<()> {
    vm.register_irqfd(serial.interrupt_evt(), SERIAL_GSI)
        .context("Failed to register the serial irqfd")
}

/// Create a new serial device that writes the guest's output to `out`.
///
/// The `EventFd` is the interrupt trigger: when the serial device wants to
/// raise an interrupt (for example "transmitter empty"), it writes to this
/// fd. [`register_irq`] turns that write into a guest interrupt.
pub fn create(out: Box<dyn Write + Send>) -> io::Result<SerialDevice> {
    // EFD_NONBLOCK: reads from the eventfd return immediately with EAGAIN
    // instead of blocking. KVM consumes it, not us, but nonblocking is safer.
    let interrupt_evt = EventFdTrigger::new(libc::EFD_NONBLOCK)?;
    let rx_empty = RxEmpty(EventFd::new(libc::EFD_NONBLOCK)?);
    Ok(Serial::with_events(interrupt_evt, rx_empty, out))
}

/// Lock the serial device.
///
/// The vCPU thread locks it for each guest access to a serial port, and the
/// event-loop thread locks it to add input. A panic on one of them while it
/// holds the lock does not stop the other: the device is plain register
/// state, valid after any single step, so a poisoned lock is still usable.
pub fn lock(serial: &Mutex<SerialDevice>) -> MutexGuard<'_, SerialDevice> {
    serial.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How many more bytes of input the receive FIFO can take.
pub fn rx_capacity(serial: &SerialDevice) -> usize {
    serial.fifo_capacity()
}

/// Give the guest input: append `bytes` to the receive FIFO.
///
/// Raises the serial interrupt if the guest has enabled the "received data"
/// interrupt. Returns how many bytes were taken. The rest do not fit and are
/// dropped, so check [`rx_capacity`] first. Nothing is taken while the guest
/// has the UART in loopback mode, which the kernel uses briefly to probe it.
pub fn enqueue(serial: &mut SerialDevice, bytes: &[u8]) -> usize {
    serial.enqueue_raw_bytes(bytes).unwrap_or(0)
}

/// A handle to the eventfd that is written whenever the guest has read the
/// last byte from the receive FIFO.
pub fn rx_empty_event(serial: &SerialDevice) -> io::Result<EventFd> {
    serial.events().0.try_clone()
}

/// Handle an I/O out (write) from the guest to a serial port.
///
/// Called from the vCPU run loop when the guest executes an `out`
/// instruction to a port in the COM1 range. The `data` slice contains
/// the byte(s) being written.
pub fn handle_write(serial: &mut SerialDevice, port: u16, data: &[u8]) {
    let offset = u8::try_from(port - COM1_PORT_BASE).expect("serial offset is within COM1 range");
    for &byte in data {
        // serial.write() handles the UART register logic: if offset is 0
        // (THR), it writes the byte to the output. If offset is
        // something else (IER, FCR, LCR, MCR), it updates internal state.
        let _ = serial.write(offset, byte);
    }
    // Flush the output so characters appear immediately rather than being
    // buffered. The kernel often writes one character at a time during
    // early boot, and buffering would make output appear in chunks.
    let _ = serial.writer_mut().flush();
}

/// Handle an I/O in (read) from the guest from a serial port.
///
/// Called from the vCPU run loop when the guest executes an `in`
/// instruction from a port in the COM1 range. We fill `data` with
/// the value the UART register should return.
pub fn handle_read(serial: &mut SerialDevice, port: u16, data: &mut [u8]) {
    let offset = u8::try_from(port - COM1_PORT_BASE).expect("serial offset is within COM1 range");
    for byte in data.iter_mut() {
        // serial.read() returns the current value of the addressed register.
        // Most importantly, LSR (offset 5) returns the line status with the
        // "transmitter empty" and "transmitter holding register empty" bits
        // set, telling the kernel it can send another byte immediately.
        *byte = serial.read(offset);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        COM1_PORT_BASE, COM1_PORT_COUNT, EventFdTrigger, create, enqueue, handle_read,
        handle_write, is_serial_port, register_irq, rx_capacity, rx_empty_event,
    };
    use vm_superio::Trigger;

    /// 16550 Line Status Register offset and its transmitter-ready bit.
    const LSR_OFFSET: u16 = 5;
    const LSR_THR_EMPTY: u8 = 1 << 5;
    /// Interrupt Enable Register offset and its "received data" bit.
    const IER_OFFSET: u16 = 1;
    const IER_RX_DATA: u8 = 1;
    /// The size of the receive FIFO in `vm-superio`.
    const FIFO_SIZE: usize = 64;

    /// Read one byte from the data register, as the guest's driver does.
    fn guest_reads_a_byte(serial: &mut super::SerialDevice) -> u8 {
        let mut data = [0_u8; 1];
        handle_read(serial, COM1_PORT_BASE, &mut data);
        data[0]
    }

    #[test]
    fn enqueued_bytes_are_read_by_the_guest_in_order() {
        let mut serial = create(Box::new(std::io::stdout())).unwrap();
        assert_eq!(enqueue(&mut serial, b"ls\n"), 3);
        assert_eq!(rx_capacity(&serial), FIFO_SIZE - 3);
        let read: Vec<u8> = (0..3).map(|_| guest_reads_a_byte(&mut serial)).collect();
        assert_eq!(read, b"ls\n");
        assert_eq!(rx_capacity(&serial), FIFO_SIZE);
    }

    #[test]
    fn input_raises_the_interrupt_only_when_the_guest_enabled_it() {
        let mut serial = create(Box::new(std::io::stdout())).unwrap();
        enqueue(&mut serial, b"a");
        // Nonblocking and never written: the read fails.
        assert!(serial.interrupt_evt().read().is_err());

        handle_write(&mut serial, COM1_PORT_BASE + IER_OFFSET, &[IER_RX_DATA]);
        enqueue(&mut serial, b"b");
        assert_eq!(serial.interrupt_evt().read().unwrap(), 1);
    }

    #[test]
    fn input_beyond_the_fifo_is_dropped() {
        let mut serial = create(Box::new(std::io::stdout())).unwrap();
        assert_eq!(enqueue(&mut serial, &[b'x'; FIFO_SIZE + 5]), FIFO_SIZE);
        assert_eq!(rx_capacity(&serial), 0);
        assert_eq!(enqueue(&mut serial, b"y"), 0);
    }

    #[test]
    fn reading_the_last_byte_signals_that_the_fifo_is_empty() {
        let mut serial = create(Box::new(std::io::stdout())).unwrap();
        let rx_empty = rx_empty_event(&serial).unwrap();
        enqueue(&mut serial, b"ab");
        guest_reads_a_byte(&mut serial);
        assert!(rx_empty.read().is_err());
        guest_reads_a_byte(&mut serial);
        assert_eq!(rx_empty.read().unwrap(), 1);
    }

    #[test]
    fn serial_range_boundaries() {
        assert!(!is_serial_port(COM1_PORT_BASE - 1));
        assert!(is_serial_port(COM1_PORT_BASE));
        assert!(is_serial_port(COM1_PORT_BASE + COM1_PORT_COUNT - 1));
        assert!(!is_serial_port(COM1_PORT_BASE + COM1_PORT_COUNT));
    }

    #[test]
    fn every_com1_register_is_in_range() {
        for offset in 0..COM1_PORT_COUNT {
            assert!(is_serial_port(COM1_PORT_BASE + offset));
        }
    }

    #[test]
    fn event_fd_trigger_can_be_created_and_pulsed() {
        let trigger = EventFdTrigger::new(libc::EFD_NONBLOCK).unwrap();
        trigger.trigger().unwrap();
    }

    #[test]
    fn event_fd_trigger_derefs_to_inner_event_fd() {
        let trigger = EventFdTrigger::new(libc::EFD_NONBLOCK).unwrap();
        // `try_clone` exists only on the inner EventFd, so calling it through
        // the wrapper goes via the Deref impl.
        trigger.try_clone().unwrap();
    }

    #[test]
    fn register_irq_binds_the_serial_interrupt() {
        let Ok(kvm) = kvm_ioctls::Kvm::new() else {
            eprintln!("skipping register_irq test: /dev/kvm not accessible");
            return;
        };
        let vm = kvm.create_vm().unwrap();
        let serial = create(Box::new(std::io::stdout())).unwrap();

        // An irqfd needs the in-kernel IRQ chip to deliver to.
        assert!(register_irq(&vm, &serial).is_err());
        vm.create_irq_chip().unwrap();
        register_irq(&vm, &serial).unwrap();
    }

    #[test]
    fn create_builds_a_serial_device() {
        create(Box::new(std::io::stdout())).unwrap();
    }

    #[test]
    fn lsr_reports_transmitter_ready() {
        let mut serial = create(Box::new(std::io::stdout())).unwrap();
        let mut data = [0_u8; 1];
        handle_read(&mut serial, COM1_PORT_BASE + LSR_OFFSET, &mut data);
        // Without the THR-empty bit the kernel would spin waiting to transmit.
        assert_ne!(data[0] & LSR_THR_EMPTY, 0);
    }

    #[test]
    fn writing_to_thr_does_not_panic() {
        // Offset 0 is the transmit holding register — the path the kernel uses
        // to print. The byte goes to the device's stdout sink; here we just
        // exercise the register/flush logic.
        let mut serial = create(Box::new(std::io::stdout())).unwrap();
        handle_write(&mut serial, COM1_PORT_BASE, b"X");
    }
}
