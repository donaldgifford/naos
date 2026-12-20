// slot.rs
//
// Where virtio devices sit in the guest, and how the guest finds them.
//
// A PC finds its devices by asking: it walks the PCI bus, or reads tables the
// firmware left behind. A naos guest has no PCI bus and no firmware, so each
// device gets a fixed place, a "slot", and the kernel is told about it on its
// command line:
//
//   virtio_mmio.device=<size>@<address>:<interrupt>
//
// Linux's virtio-mmio driver reads the registers at that address, and from
// there on the device describes itself.
//
//   slot   registers                   interrupt
//   0      0xd000_0000 - 0xd000_0fff   5
//   1      0xd000_1000 - 0xd000_1fff   6
//   2      0xd000_2000 - 0xd000_2fff   7
//
// Why only three
// --------------
// Interrupt lines are what runs out. KVM gives the guest an IOAPIC with 24
// lines, but a kernel learns about an IOAPIC from an MP table or from ACPI,
// and naos writes neither. Linux therefore falls back to the two 8259 PICs
// (`/proc/interrupts` in a guest shows "XT-PIC"), which have 16 lines, most
// of them spoken for since the IBM PC: 0 is the timer, 2 joins the two PICs,
// 3 and 4 are the serial ports. Lines 5, 6 and 7 are the ones on the first
// PIC that nothing in a naos guest uses. More devices than that need an MP
// table first.

use anyhow::{Result, ensure};

use crate::memory::MMIO_WINDOW_BASE;

/// The size of one device's register block. The registers and a device's
/// configuration space fit in far less; a page is what the kernel maps.
pub const SLOT_SIZE: u64 = 0x1000;

/// How many virtio devices a VM can have.
pub const SLOT_COUNT: usize = 3;

/// The interrupt line of slot 0. Each later slot takes the next one.
const FIRST_GSI: u32 = 5;

/// A device's place in the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    /// The guest address of the device's register block.
    pub base: u64,
    /// The interrupt line the device raises.
    pub gsi: u32,
}

impl Slot {
    /// The slot of the `index`th device, or `None` past the last slot.
    pub fn new(index: usize) -> Option<Self> {
        if index >= SLOT_COUNT {
            return None;
        }
        let offset = u64::try_from(index).ok()?;
        Some(Self {
            base: MMIO_WINDOW_BASE + offset * SLOT_SIZE,
            gsi: FIRST_GSI + u32::try_from(index).ok()?,
        })
    }

    /// The kernel parameter that announces a device in this slot, in the form
    /// `drivers/virtio/virtio_mmio.c` parses.
    fn kernel_parameter(self) -> String {
        format!(
            "virtio_mmio.device={SLOT_SIZE:#x}@{:#x}:{}",
            self.base, self.gsi
        )
    }
}

/// The kernel command line for a VM with `device_count` virtio devices.
///
/// One parameter per device, followed by `cmdline` exactly as given. With no
/// devices this is `cmdline` itself.
///
/// The parameters go first, not last, because a command line may end with
/// `-- <arguments for init>`: the kernel stops reading its own parameters at
/// the `--`, and would hand anything after it to init.
///
/// # Errors
///
/// Fails if there are more devices than slots.
pub fn cmdline(device_count: usize, cmdline: &str) -> Result<String> {
    ensure!(
        device_count <= SLOT_COUNT,
        "A VM can have at most {SLOT_COUNT} virtio devices, not {device_count}"
    );
    let mut parts: Vec<String> = (0..device_count)
        .filter_map(Slot::new)
        .map(Slot::kernel_parameter)
        .collect();
    parts.push(cmdline.to_owned());
    Ok(parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::{SLOT_COUNT, Slot, cmdline};

    #[test]
    fn slots_are_a_page_apart_with_consecutive_interrupts() {
        assert_eq!(
            Slot::new(0),
            Some(Slot {
                base: 0xd000_0000,
                gsi: 5
            })
        );
        assert_eq!(
            Slot::new(1),
            Some(Slot {
                base: 0xd000_1000,
                gsi: 6
            })
        );
        assert_eq!(
            Slot::new(2),
            Some(Slot {
                base: 0xd000_2000,
                gsi: 7
            })
        );
    }

    #[test]
    fn there_is_no_slot_past_the_last() {
        assert_eq!(Slot::new(SLOT_COUNT), None);
        assert_eq!(Slot::new(usize::MAX), None);
    }

    #[test]
    fn every_interrupt_is_one_the_guest_can_use() {
        // The guest runs on the 8259 PICs. Lines 0 to 4 have fixed uses, and
        // the first PIC ends at line 7.
        for index in 0..SLOT_COUNT {
            let gsi = Slot::new(index).unwrap().gsi;
            assert!((5..=7).contains(&gsi), "slot {index} has interrupt {gsi}");
            assert_ne!(gsi, crate::serial::SERIAL_GSI);
        }
    }

    #[test]
    fn the_kernel_parameter_is_in_the_form_linux_parses() {
        assert_eq!(
            Slot::new(0).unwrap().kernel_parameter(),
            "virtio_mmio.device=0x1000@0xd0000000:5"
        );
        assert_eq!(
            Slot::new(2).unwrap().kernel_parameter(),
            "virtio_mmio.device=0x1000@0xd0002000:7"
        );
    }

    #[test]
    fn no_devices_leaves_the_command_line_as_it_was() {
        let given = "console=ttyS0 reboot=k panic=1 pci=off";
        assert_eq!(cmdline(0, given).unwrap(), given);
        assert_eq!(cmdline(0, "").unwrap(), "");
    }

    #[test]
    fn device_parameters_are_added_and_the_rest_is_kept() {
        assert_eq!(
            cmdline(2, "console=ttyS0 quiet").unwrap(),
            "virtio_mmio.device=0x1000@0xd0000000:5 \
             virtio_mmio.device=0x1000@0xd0001000:6 console=ttyS0 quiet"
        );
    }

    #[test]
    fn device_parameters_come_before_the_arguments_for_init() {
        let line = cmdline(1, "rdinit=/bin/sh -- -c \"echo hi\"").unwrap();
        let (kernel, init) = line.split_once(" -- ").unwrap();
        assert!(kernel.contains("virtio_mmio.device="), "{line}");
        assert_eq!(init, "-c \"echo hi\"");
    }

    #[test]
    fn more_devices_than_slots_is_an_error() {
        assert!(cmdline(SLOT_COUNT, "x").is_ok());
        let error = cmdline(SLOT_COUNT + 1, "x").unwrap_err();
        assert!(error.to_string().contains("at most 3"), "{error}");
        assert!(cmdline(usize::MAX, "x").is_err());
    }
}
