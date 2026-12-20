// mmio.rs
//
// The MMIO bus: which device owns which guest-physical address.
//
// A guest reaches a memory-mapped device by reading and writing addresses that
// no guest RAM backs. KVM cannot complete such an access itself, so it exits
// to the vCPU thread with the address and the bytes. The bus finds the device
// whose range holds the address and passes it the access, with the address
// turned into an offset from the start of that range.
//
// An access that no device owns reads as zeroes and ignores writes. A guest
// kernel probes addresses that have nothing behind them, and that must not
// stop the VM. It is the same rule as for unknown I/O ports in `vcpu.rs`.
//
// The bus is filled in while the VM is built and never changes afterwards. It
// then moves to the vCPU thread, the only thread that gets MMIO exits, so the
// bus itself needs no lock. Each device has its own lock, because the
// event-loop thread uses the devices too.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, ensure};

use crate::virtio::transport::MmioTransport;

/// A device on the bus. The virtio-mmio transport is the only kind there is.
pub type Device = Arc<Mutex<MmioTransport>>;

/// One device's address range: `len` bytes from the map's key.
struct Range {
    len: u64,
    device: Device,
}

/// Routes guest MMIO accesses to devices by address.
#[derive(Default)]
pub struct MmioBus {
    /// Ranges by base address. They never overlap.
    ranges: BTreeMap<u64, Range>,
}

impl MmioBus {
    /// Give `device` the `len` bytes of guest-physical addresses from `base`.
    ///
    /// Fails if the range is empty, runs past the end of the address space,
    /// or overlaps a range that is already taken.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no device is created until IMPL-0003 Phase 4")
    )]
    pub fn insert(&mut self, base: u64, len: u64, device: Device) -> Result<()> {
        ensure!(len > 0, "MMIO range at {base:#x} is empty");
        let end = base
            .checked_add(len)
            .with_context(|| format!("MMIO range at {base:#x} of {len:#x} bytes overflows"))?;
        // The only ranges that can overlap are the one starting last before
        // `end`, and anything starting inside the new range, which is the
        // same check: the nearest range below `end` must stop at or before
        // `base`.
        if let Some((other_base, other)) = self.ranges.range(..end).next_back() {
            ensure!(
                other_base + other.len <= base,
                "MMIO range {base:#x}..{end:#x} overlaps the one at {other_base:#x}"
            );
        }
        self.ranges.insert(base, Range { len, device });
        Ok(())
    }

    /// The device that owns all `len` bytes at `addr`, and the offset of
    /// `addr` in its range.
    fn find(&self, addr: u64, len: usize) -> Option<(&Device, u64)> {
        let (base, range) = self.ranges.range(..=addr).next_back()?;
        let offset = addr - base;
        // An access that starts inside a range and runs off its end belongs
        // to no device.
        let end = offset.checked_add(u64::try_from(len).ok()?)?;
        (end <= range.len).then_some((&range.device, offset))
    }

    /// Handle a guest read: fill `data` from the device at `addr`, or with
    /// zeroes if there is none.
    pub fn read(&self, addr: u64, data: &mut [u8]) {
        match self.find(addr, data.len()) {
            Some((device, offset)) => lock(device).read(offset, data),
            None => data.fill(0),
        }
    }

    /// Handle a guest write: pass `data` to the device at `addr`, if there is
    /// one.
    pub fn write(&self, addr: u64, data: &[u8]) {
        if let Some((device, offset)) = self.find(addr, data.len()) {
            lock(device).write(offset, data);
        }
    }
}

/// Lock a device. Like `serial::lock`, this tolerates a lock poisoned by a
/// panic on the other thread: a transport is register state, valid after any
/// single access.
fn lock(device: &Device) -> std::sync::MutexGuard<'_, MmioTransport> {
    device.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::{Device, MmioBus};
    use crate::virtio::transport::MmioTransport;
    use crate::virtio::transport::tests::MockDevice;

    /// The offsets of two registers, and a value to recognise a device by.
    const DEVICE_ID: u64 = 0x008;
    const STATUS: u64 = 0x070;
    const ACKNOWLEDGE: u32 = 1;

    /// A transport whose `DeviceID` register reads `device_type`.
    fn device(device_type: u32) -> Device {
        let device = Box::new(MockDevice::new(device_type, 0));
        Arc::new(Mutex::new(MmioTransport::new(device).unwrap()))
    }

    fn read(bus: &MmioBus, addr: u64) -> u32 {
        let mut data = [0xAA_u8; 4];
        bus.read(addr, &mut data);
        u32::from_le_bytes(data)
    }

    /// Two devices in adjacent ranges, the second starting where the first
    /// ends.
    fn two_devices() -> MmioBus {
        let mut bus = MmioBus::default();
        bus.insert(0x1000, 0x1000, device(11)).unwrap();
        bus.insert(0x2000, 0x1000, device(22)).unwrap();
        bus
    }

    #[test]
    fn an_access_goes_to_the_device_that_owns_the_address() {
        let bus = two_devices();
        assert_eq!(read(&bus, 0x1000 + DEVICE_ID), 11);
        assert_eq!(read(&bus, 0x2000 + DEVICE_ID), 22);
    }

    #[test]
    fn a_write_reaches_only_its_own_device() {
        let bus = two_devices();
        bus.write(0x2000 + STATUS, &ACKNOWLEDGE.to_le_bytes());
        assert_eq!(read(&bus, 0x2000 + STATUS), ACKNOWLEDGE);
        assert_eq!(read(&bus, 0x1000 + STATUS), 0);
    }

    #[test]
    fn the_first_and_last_bytes_of_a_range_belong_to_it() {
        let mut bus = MmioBus::default();
        bus.insert(0x1000, 0x1000, device(7)).unwrap();
        // Offset 0 is the magic value: nonzero, so the device answered.
        assert_ne!(read(&bus, 0x1000), 0);
        // The last four bytes are an unknown register, which reads as zero
        // whoever is asked, so check the routing itself.
        let (_, offset) = bus.find(0x1ffc, 4).unwrap();
        assert_eq!(offset, 0xffc);
    }

    #[test]
    fn an_access_outside_every_range_reads_zero_and_is_ignored_on_write() {
        let bus = two_devices();
        for addr in [0x0, 0xffc, 0x3000, u64::MAX - 3] {
            assert!(bus.find(addr, 4).is_none(), "{addr:#x}");
            assert_eq!(read(&bus, addr), 0, "{addr:#x}");
            bus.write(addr, &ACKNOWLEDGE.to_le_bytes());
        }
        // Neither device saw those writes.
        assert_eq!(read(&bus, 0x1000 + STATUS), 0);
        assert_eq!(read(&bus, 0x2000 + STATUS), 0);
    }

    #[test]
    fn an_access_that_runs_off_the_end_of_a_range_belongs_to_no_device() {
        let mut bus = MmioBus::default();
        bus.insert(0x1000, 0x1000, device(7)).unwrap();
        // Starts on the last byte of the range and is four bytes long.
        assert!(bus.find(0x1fff, 4).is_none());
        assert_eq!(read(&bus, 0x1fff), 0);
        // A read of the whole address space's last bytes must not overflow.
        assert!(bus.find(u64::MAX, 4).is_none());
    }

    #[test]
    fn an_empty_bus_ignores_everything() {
        let bus = MmioBus::default();
        assert_eq!(read(&bus, 0xd000_0000), 0);
        bus.write(0xd000_0000, &[1, 2, 3, 4]);
    }

    #[test]
    fn overlapping_ranges_are_rejected() {
        // Each case: a base and length that collide with 0x2000..0x3000.
        for (base, len) in [
            (0x2000, 0x1000), // the same range
            (0x1800, 0x1000), // overlaps the start
            (0x2800, 0x1000), // overlaps the end
            (0x2400, 0x100),  // inside
            (0x1000, 0x3000), // around
        ] {
            let mut bus = MmioBus::default();
            bus.insert(0x2000, 0x1000, device(1)).unwrap();
            let error = bus.insert(base, len, device(2)).unwrap_err();
            assert!(error.to_string().contains("overlaps"), "{base:#x}: {error}");
            // The first device is untouched.
            assert_eq!(read(&bus, 0x2000 + DEVICE_ID), 1);
        }
    }

    #[test]
    fn neighbours_on_both_sides_are_accepted() {
        let mut bus = MmioBus::default();
        bus.insert(0x2000, 0x1000, device(2)).unwrap();
        bus.insert(0x1000, 0x1000, device(1)).unwrap();
        bus.insert(0x3000, 0x1000, device(3)).unwrap();
        for (addr, id) in [(0x1000, 1), (0x2000, 2), (0x3000, 3)] {
            assert_eq!(read(&bus, addr + DEVICE_ID), id);
        }
    }

    #[test]
    fn empty_and_overflowing_ranges_are_rejected() {
        let mut bus = MmioBus::default();
        assert!(bus.insert(0x1000, 0, device(1)).is_err());
        assert!(bus.insert(u64::MAX, 2, device(1)).is_err());
    }
}
