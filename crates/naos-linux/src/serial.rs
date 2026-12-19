// serial.rs
//
// 16550 UART emulation, wired to stdout.
//
// The kernel writes characters to I/O port 0x3F8 (COM1 base). We intercept
// these writes via KVM vmexit and forward the bytes to the host's stdout.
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
// Serial input (host stdin → guest) is not wired yet: IMPL-0002 Phase 2.

use std::io::{self, Stdout, Write};
use std::ops::Deref;

use anyhow::{Context, Result};
use kvm_ioctls::VmFd;
use vm_superio::Trigger;
use vm_superio::serial::{NoEvents, Serial};
use vmm_sys_util::eventfd::EventFd;

/// Adapts vmm-sys-util's `EventFd` to vm-superio's `Trigger` trait.
///
/// `vm-superio`'s `Serial` requires a `Trigger` it can pulse to raise an
/// interrupt. `EventFd` does not implement `Trigger` directly — both are
/// foreign types, so the orphan rule forbids a direct impl — so we wrap it.
/// This is the canonical rust-vmm pattern (Firecracker carries the same
/// wrapper). For the MVP we never actually pull the trigger, because we
/// don't deliver serial interrupts to the guest; the wrapper exists only to
/// satisfy the type bound.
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
pub fn register_irq(vm: &VmFd, serial: &Serial<EventFdTrigger, NoEvents, Stdout>) -> Result<()> {
    vm.register_irqfd(serial.interrupt_evt(), SERIAL_GSI)
        .context("Failed to register the serial irqfd")
}

/// Create a new serial device with stdout as the output sink.
///
/// The `EventFd` is the interrupt trigger: when the serial device wants to
/// raise an interrupt (for example "transmitter empty"), it writes to this
/// fd. [`register_irq`] turns that write into a guest interrupt.
pub fn create() -> io::Result<Serial<EventFdTrigger, NoEvents, Stdout>> {
    // EFD_NONBLOCK: reads from the eventfd return immediately with EAGAIN
    // instead of blocking. KVM consumes it, not us, but nonblocking is safer.
    let interrupt_evt = EventFdTrigger::new(libc::EFD_NONBLOCK)?;

    // Serial::new wires the trigger to a NoEvents (no-op) event handler and
    // our stdout sink. The NoEvents type parameter is inferred from this call.
    Ok(Serial::new(interrupt_evt, io::stdout()))
}

/// Handle an I/O out (write) from the guest to a serial port.
///
/// Called from the vCPU run loop when the guest executes an `out`
/// instruction to a port in the COM1 range. The `data` slice contains
/// the byte(s) being written.
pub fn handle_write(serial: &mut Serial<EventFdTrigger, NoEvents, Stdout>, port: u16, data: &[u8]) {
    let offset = u8::try_from(port - COM1_PORT_BASE).expect("serial offset is within COM1 range");
    for &byte in data {
        // serial.write() handles the UART register logic: if offset is 0
        // (THR), it writes the byte to our stdout sink. If offset is
        // something else (IER, FCR, LCR, MCR), it updates internal state.
        let _ = serial.write(offset, byte);
    }
    // Flush stdout so characters appear immediately rather than being
    // buffered. The kernel often writes one character at a time during
    // early boot, and buffering would make output appear in chunks.
    let _ = io::stdout().flush();
}

/// Handle an I/O in (read) from the guest from a serial port.
///
/// Called from the vCPU run loop when the guest executes an `in`
/// instruction from a port in the COM1 range. We fill `data` with
/// the value the UART register should return.
pub fn handle_read(
    serial: &mut Serial<EventFdTrigger, NoEvents, Stdout>,
    port: u16,
    data: &mut [u8],
) {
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
        COM1_PORT_BASE, COM1_PORT_COUNT, EventFdTrigger, create, handle_read, handle_write,
        is_serial_port, register_irq,
    };
    use vm_superio::Trigger;

    /// 16550 Line Status Register offset and its transmitter-ready bit.
    const LSR_OFFSET: u16 = 5;
    const LSR_THR_EMPTY: u8 = 1 << 5;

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
        let serial = create().unwrap();

        // An irqfd needs the in-kernel IRQ chip to deliver to.
        assert!(register_irq(&vm, &serial).is_err());
        vm.create_irq_chip().unwrap();
        register_irq(&vm, &serial).unwrap();
    }

    #[test]
    fn create_builds_a_serial_device() {
        create().unwrap();
    }

    #[test]
    fn lsr_reports_transmitter_ready() {
        let mut serial = create().unwrap();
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
        let mut serial = create().unwrap();
        handle_write(&mut serial, COM1_PORT_BASE, b"X");
    }
}
