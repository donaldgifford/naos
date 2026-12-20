// transport.rs
//
// The virtio-mmio transport: one device's register block.
//
// The guest's driver (`drivers/virtio/virtio_mmio.c` in Linux) brings a device
// up by reading and writing 32-bit registers at fixed offsets from the
// device's base address. This file is the other side of that conversation. It
// implements the modern layout, "version 2" (virtio 1.2 section 4.2.2), and
// not the legacy one.
//
// The registers handled so far:
//
//   0x000  MagicValue          R   "virt"
//   0x004  Version             R   2
//   0x008  DeviceID            R   the device type
//   0x00c  VendorID            R   "naos"
//   0x010  DeviceFeatures      R   32 bits of the offered features
//   0x014  DeviceFeaturesSel   W   which 32 bits: 0 is low, 1 is high
//   0x020  DriverFeatures      W   32 bits of the accepted features
//   0x024  DriverFeaturesSel   W   which 32 bits
//   0x030  QueueSel            W   which queue the queue registers mean
//   0x034  QueueNumMax         R   the largest size that queue may have
//   0x038  QueueNum            W   the size the driver chose
//   0x044  QueueReady          RW  1 once the driver has set the queue up
//   0x070  Status              RW  the status handshake
//   0x080  QueueDescLow/High   W   where the descriptor table is
//   0x090  QueueDriverLow/High W   where the available ring is
//   0x0a0  QueueDeviceLow/High W   where the used ring is
//
// The interrupt registers arrive with IMPL-0003 Phase 3. Until then they read
// as zero and ignore writes, like any register this file does not know.
//
// Queues
// ------
// A virtqueue is three structures that the driver allocates in guest memory:
// see `queue.rs`. The driver tells the device where they are through the queue
// registers, one queue at a time, after the features are settled and before
// DRIVER_OK. The transport records that in a `virtio_queue::Queue` per queue.
//
// The status handshake (virtio 1.2 sections 2.1 and 3.1.1)
// ---------------------------------------------------------
// The driver sets one bit at a time and never clears one, except by writing
// zero, which resets the device:
//
//   0                        reset
//   ACKNOWLEDGE              "I see a device"
//   + DRIVER                 "I know how to drive it"
//   (the driver reads the offered features and writes the ones it accepts)
//   + FEATURES_OK            "that is my final answer"
//   (the driver reads Status back: if FEATURES_OK is not there, the device
//    refused the features)
//   + DRIVER_OK              "go"
//
// Any other change is a driver bug. The device answers it by setting
// DEVICE_NEEDS_RESET, after which only a reset is accepted.

use anyhow::{Context, Result};
use virtio_bindings::virtio_config::VIRTIO_F_VERSION_1 as VERSION_1_BIT;
use virtio_bindings::virtio_mmio as reg;
use virtio_queue::{Queue, QueueT};

use super::device::VirtioDevice;

/// Status bits (virtio 1.2 section 2.1).
pub mod status {
    use virtio_bindings::virtio_config as bits;

    /// The guest has noticed the device.
    pub const ACKNOWLEDGE: u32 = bits::VIRTIO_CONFIG_S_ACKNOWLEDGE;
    /// The guest has a driver for the device.
    pub const DRIVER: u32 = bits::VIRTIO_CONFIG_S_DRIVER;
    /// The driver is set up and the device may run.
    pub const DRIVER_OK: u32 = bits::VIRTIO_CONFIG_S_DRIVER_OK;
    /// The driver has finished choosing features.
    pub const FEATURES_OK: u32 = bits::VIRTIO_CONFIG_S_FEATURES_OK;
    /// The device hit an error it cannot recover from without a reset.
    pub const DEVICE_NEEDS_RESET: u32 = bits::VIRTIO_CONFIG_S_NEEDS_RESET;
    /// The driver has given up on the device.
    pub const FAILED: u32 = bits::VIRTIO_CONFIG_S_FAILED;
}

/// The states the handshake passes through, as values of `Status`.
const ACKNOWLEDGED: u32 = status::ACKNOWLEDGE;
const HAS_DRIVER: u32 = ACKNOWLEDGED | status::DRIVER;
const FEATURES_CHOSEN: u32 = HAS_DRIVER | status::FEATURES_OK;
const RUNNING: u32 = FEATURES_CHOSEN | status::DRIVER_OK;

/// Feature bit 32: the device follows virtio 1.0 or later. A version 2
/// transport requires the driver to accept it.
pub const VIRTIO_F_VERSION_1: u64 = 1 << VERSION_1_BIT;

/// `MagicValue`: the bytes "virt".
const MAGIC: u32 = u32::from_le_bytes(*b"virt");
/// `Version`: the modern register layout.
const VERSION: u32 = 2;
/// `VendorID`: the bytes "naos". Drivers do not act on it.
const VENDOR_ID: u32 = u32::from_le_bytes(*b"naos");

/// One virtio device's MMIO register block.
pub struct MmioTransport {
    device: Box<dyn VirtioDevice>,
    /// `DeviceFeaturesSel` and `DriverFeaturesSel`, as last written.
    device_features_sel: u32,
    driver_features_sel: u32,
    /// The features the driver has written so far.
    driver_features: u64,
    /// The `Status` register.
    status: u32,
    /// `QueueSel`, as last written.
    queue_sel: u32,
    /// The device's queues, in the order of `VirtioDevice::queue_max_sizes`.
    queues: Vec<Queue>,
}

impl MmioTransport {
    /// Put `device` behind a register block, in the reset state.
    ///
    /// Fails if the device asks for a queue size that is not a power of two.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no device is created until IMPL-0003 Phase 4")
    )]
    pub fn new(device: Box<dyn VirtioDevice>) -> Result<Self> {
        let queues = device
            .queue_max_sizes()
            .iter()
            .map(|&max_size| Queue::new(max_size))
            .collect::<Result<Vec<_>, _>>()
            .context("A virtio device asked for an invalid queue size")?;
        Ok(Self {
            device,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            status: 0,
            queue_sel: 0,
            queues,
        })
    }

    /// The queue that `QueueSel` names, if the device has one there.
    fn selected_queue(&self) -> Option<&Queue> {
        self.queues.get(usize::try_from(self.queue_sel).ok()?)
    }

    /// Change the selected queue's setup, if this is the time for it: after
    /// `FEATURES_OK` and before `DRIVER_OK`.
    fn configure_queue(&mut self, configure: impl FnOnce(&mut Queue)) {
        if self.status != FEATURES_CHOSEN {
            return;
        }
        let Ok(index) = usize::try_from(self.queue_sel) else {
            return;
        };
        if let Some(queue) = self.queues.get_mut(index) {
            configure(queue);
        }
    }

    /// Everything the device offers, including what the transport adds.
    fn offered_features(&self) -> u64 {
        self.device.device_features() | VIRTIO_F_VERSION_1
    }

    /// Handle a guest read of `data.len()` bytes at `offset` in the block.
    ///
    /// Registers are 32 bits wide and must be read whole (virtio 1.2 section
    /// 4.2.2.2). Any other access reads as zero.
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        let value = match u32::try_from(offset) {
            Ok(reg::VIRTIO_MMIO_MAGIC_VALUE) => MAGIC,
            Ok(reg::VIRTIO_MMIO_VERSION) => VERSION,
            Ok(reg::VIRTIO_MMIO_DEVICE_ID) => self.device.device_type(),
            Ok(reg::VIRTIO_MMIO_VENDOR_ID) => VENDOR_ID,
            Ok(reg::VIRTIO_MMIO_DEVICE_FEATURES) => {
                window(self.offered_features(), self.device_features_sel)
            }
            // A queue the device does not have reads as size zero, which is
            // how the driver learns how many queues there are.
            Ok(reg::VIRTIO_MMIO_QUEUE_NUM_MAX) => self
                .selected_queue()
                .map_or(0, |queue| queue.max_size().into()),
            Ok(reg::VIRTIO_MMIO_QUEUE_READY) => self
                .selected_queue()
                .map_or(0, |queue| queue.ready().into()),
            Ok(reg::VIRTIO_MMIO_STATUS) => self.status,
            _ => 0,
        };
        match <&mut [u8; 4]>::try_from(&mut *data) {
            Ok(register) => *register = value.to_le_bytes(),
            Err(_) => data.fill(0),
        }
    }

    /// Handle a guest write of `data` at `offset` in the block.
    ///
    /// A write that is not 32 bits wide, or to a register that is read-only or
    /// unknown, is ignored.
    pub fn write(&mut self, offset: u64, data: &[u8]) {
        let Ok(bytes) = <[u8; 4]>::try_from(data) else {
            return;
        };
        let value = u32::from_le_bytes(bytes);
        let Ok(offset) = u32::try_from(offset) else {
            return;
        };
        match offset {
            reg::VIRTIO_MMIO_DEVICE_FEATURES_SEL => self.device_features_sel = value,
            reg::VIRTIO_MMIO_DRIVER_FEATURES_SEL => self.driver_features_sel = value,
            reg::VIRTIO_MMIO_DRIVER_FEATURES => self.write_driver_features(value),
            reg::VIRTIO_MMIO_STATUS => self.write_status(value),
            reg::VIRTIO_MMIO_QUEUE_SEL => self.queue_sel = value,
            // A size that does not fit, is not a power of two, or is larger
            // than QueueNumMax leaves the size as it was.
            reg::VIRTIO_MMIO_QUEUE_NUM => {
                if let Ok(size) = u16::try_from(value) {
                    self.configure_queue(|queue| queue.set_size(size));
                }
            }
            reg::VIRTIO_MMIO_QUEUE_READY => {
                self.configure_queue(|queue| queue.set_ready(value == 1));
            }
            // Each address is 64 bits, written as two halves in either order.
            reg::VIRTIO_MMIO_QUEUE_DESC_LOW => {
                self.configure_queue(|queue| queue.set_desc_table_address(Some(value), None));
            }
            reg::VIRTIO_MMIO_QUEUE_DESC_HIGH => {
                self.configure_queue(|queue| queue.set_desc_table_address(None, Some(value)));
            }
            reg::VIRTIO_MMIO_QUEUE_AVAIL_LOW => {
                self.configure_queue(|queue| queue.set_avail_ring_address(Some(value), None));
            }
            reg::VIRTIO_MMIO_QUEUE_AVAIL_HIGH => {
                self.configure_queue(|queue| queue.set_avail_ring_address(None, Some(value)));
            }
            reg::VIRTIO_MMIO_QUEUE_USED_LOW => {
                self.configure_queue(|queue| queue.set_used_ring_address(Some(value), None));
            }
            reg::VIRTIO_MMIO_QUEUE_USED_HIGH => {
                self.configure_queue(|queue| queue.set_used_ring_address(None, Some(value)));
            }
            _ => {}
        }
    }

    /// The driver may write features only between `DRIVER` and `FEATURES_OK`.
    fn write_driver_features(&mut self, value: u32) {
        if self.status != HAS_DRIVER {
            return;
        }
        let shift = match self.driver_features_sel {
            0 => 0,
            1 => 32,
            _ => return,
        };
        self.driver_features &= !(u64::from(u32::MAX) << shift);
        self.driver_features |= u64::from(value) << shift;
    }

    fn write_status(&mut self, value: u32) {
        if value == 0 {
            self.reset();
            return;
        }
        if self.status & status::DEVICE_NEEDS_RESET != 0 {
            // Only a reset is accepted now.
            return;
        }
        if value & status::FAILED != 0 {
            // The driver gave up. It may say so at any point.
            self.status |= status::FAILED;
            return;
        }
        match (self.status, value) {
            // Linux reads the status and writes it back with one more bit, so
            // rewriting the current value is normal.
            (current, new) if current == new => {}
            (0, ACKNOWLEDGED) | (ACKNOWLEDGED, HAS_DRIVER) | (FEATURES_CHOSEN, RUNNING) => {
                self.status = value;
            }
            (HAS_DRIVER, FEATURES_CHOSEN) => {
                // The driver must accept VERSION_1 and nothing that was not
                // offered. If it did not, FEATURES_OK stays clear, and the
                // driver sees that when it reads Status back.
                let accepted = self.driver_features;
                if accepted & VIRTIO_F_VERSION_1 != 0 && accepted & !self.offered_features() == 0 {
                    self.device.ack_features(accepted);
                    self.status = value;
                }
            }
            _ => self.status |= status::DEVICE_NEEDS_RESET,
        }
    }

    /// Return to the state of a new transport.
    fn reset(&mut self) {
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.status = 0;
        self.queue_sel = 0;
        for queue in &mut self.queues {
            queue.reset();
        }
    }
}

/// The 32 bits of `features` that a `*Sel` register value selects.
fn window(features: u64, sel: u32) -> u32 {
    let [low, high] = halves(features);
    match sel {
        0 => low,
        1 => high,
        _ => 0,
    }
}

/// Split 64 feature bits into the halves the registers carry: `[low, high]`.
fn halves(features: u64) -> [u32; 2] {
    let [b0, b1, b2, b3, b4, b5, b6, b7] = features.to_le_bytes();
    [
        u32::from_le_bytes([b0, b1, b2, b3]),
        u32::from_le_bytes([b4, b5, b6, b7]),
    ]
}

#[cfg(test)]
pub mod tests {
    use std::sync::{Arc, Mutex};

    use virtio_queue::QueueT;

    use super::{
        FEATURES_CHOSEN, MAGIC, MmioTransport, RUNNING, VENDOR_ID, VIRTIO_F_VERSION_1, halves,
        status,
    };
    use crate::virtio::device::VirtioDevice;

    /// Register offsets, under the names the specification gives them.
    mod reg {
        use virtio_bindings::virtio_mmio as raw;

        pub const MAGIC_VALUE: u64 = raw::VIRTIO_MMIO_MAGIC_VALUE as u64;
        pub const VERSION: u64 = raw::VIRTIO_MMIO_VERSION as u64;
        pub const DEVICE_ID: u64 = raw::VIRTIO_MMIO_DEVICE_ID as u64;
        pub const VENDOR_ID: u64 = raw::VIRTIO_MMIO_VENDOR_ID as u64;
        pub const DEVICE_FEATURES: u64 = raw::VIRTIO_MMIO_DEVICE_FEATURES as u64;
        pub const DEVICE_FEATURES_SEL: u64 = raw::VIRTIO_MMIO_DEVICE_FEATURES_SEL as u64;
        pub const DRIVER_FEATURES: u64 = raw::VIRTIO_MMIO_DRIVER_FEATURES as u64;
        pub const DRIVER_FEATURES_SEL: u64 = raw::VIRTIO_MMIO_DRIVER_FEATURES_SEL as u64;
        pub const QUEUE_SEL: u64 = raw::VIRTIO_MMIO_QUEUE_SEL as u64;
        pub const QUEUE_NUM_MAX: u64 = raw::VIRTIO_MMIO_QUEUE_NUM_MAX as u64;
        pub const QUEUE_NUM: u64 = raw::VIRTIO_MMIO_QUEUE_NUM as u64;
        pub const QUEUE_READY: u64 = raw::VIRTIO_MMIO_QUEUE_READY as u64;
        pub const STATUS: u64 = raw::VIRTIO_MMIO_STATUS as u64;
        pub const QUEUE_DESC_LOW: u64 = raw::VIRTIO_MMIO_QUEUE_DESC_LOW as u64;
        pub const QUEUE_DESC_HIGH: u64 = raw::VIRTIO_MMIO_QUEUE_DESC_HIGH as u64;
        pub const QUEUE_DRIVER_LOW: u64 = raw::VIRTIO_MMIO_QUEUE_AVAIL_LOW as u64;
        pub const QUEUE_DRIVER_HIGH: u64 = raw::VIRTIO_MMIO_QUEUE_AVAIL_HIGH as u64;
        pub const QUEUE_DEVICE_LOW: u64 = raw::VIRTIO_MMIO_QUEUE_USED_LOW as u64;
        pub const QUEUE_DEVICE_HIGH: u64 = raw::VIRTIO_MMIO_QUEUE_USED_HIGH as u64;
    }

    /// A device with a type, features and queues, that records what was
    /// accepted.
    pub struct MockDevice {
        pub device_type: u32,
        pub features: u64,
        pub queue_max_sizes: Vec<u16>,
        /// Every value passed to `ack_features`, in order.
        pub acked: Arc<Mutex<Vec<u64>>>,
    }

    impl MockDevice {
        pub fn new(device_type: u32, features: u64) -> Self {
            Self {
                device_type,
                features,
                queue_max_sizes: vec![256, 64],
                acked: Arc::default(),
            }
        }
    }

    impl VirtioDevice for MockDevice {
        fn device_type(&self) -> u32 {
            self.device_type
        }
        fn device_features(&self) -> u64 {
            self.features
        }
        fn ack_features(&mut self, features: u64) {
            self.acked.lock().unwrap().push(features);
        }
        fn queue_max_sizes(&self) -> &[u16] {
            &self.queue_max_sizes
        }
    }

    /// Two device-specific feature bits, one in each half of the 64.
    const LOW_FEATURE: u64 = 1 << 9;
    const HIGH_FEATURE: u64 = 1 << 40;

    /// A transport over a mock device, and that device's record of acks.
    fn transport(features: u64) -> (MmioTransport, Arc<Mutex<Vec<u64>>>) {
        let device = MockDevice::new(2, features);
        let acked = Arc::clone(&device.acked);
        (MmioTransport::new(Box::new(device)).unwrap(), acked)
    }

    fn read(transport: &MmioTransport, offset: u64) -> u32 {
        let mut data = [0xAA_u8; 4];
        transport.read(offset, &mut data);
        u32::from_le_bytes(data)
    }

    fn write(transport: &mut MmioTransport, offset: u64, value: u32) {
        transport.write(offset, &value.to_le_bytes());
    }

    /// Write the driver's 64 feature bits through the two windows.
    fn write_features(transport: &mut MmioTransport, features: u64) {
        for (sel, half) in (0..).zip(halves(features)) {
            write(transport, reg::DRIVER_FEATURES_SEL, sel);
            write(transport, reg::DRIVER_FEATURES, half);
        }
    }

    /// Walk the handshake up to the point where features are written.
    fn acknowledge(transport: &mut MmioTransport) {
        write(transport, reg::STATUS, status::ACKNOWLEDGE);
        write(transport, reg::STATUS, status::ACKNOWLEDGE | status::DRIVER);
    }

    /// Walk the handshake to `FEATURES_OK`, where queues are set up.
    fn choose_features(transport: &mut MmioTransport) {
        acknowledge(transport);
        write_features(transport, VIRTIO_F_VERSION_1);
        write(transport, reg::STATUS, FEATURES_CHOSEN);
        assert_eq!(read(transport, reg::STATUS), FEATURES_CHOSEN);
    }

    #[test]
    fn identity_registers_read_back() {
        let (transport, _) = transport(0);
        assert_eq!(read(&transport, reg::MAGIC_VALUE), 0x7472_6976);
        assert_eq!(read(&transport, reg::MAGIC_VALUE), MAGIC);
        assert_eq!(read(&transport, reg::VERSION), 2);
        assert_eq!(read(&transport, reg::DEVICE_ID), 2);
        assert_eq!(read(&transport, reg::VENDOR_ID), VENDOR_ID);
    }

    #[test]
    fn identity_registers_ignore_writes() {
        let (mut transport, _) = transport(0);
        for offset in [
            reg::MAGIC_VALUE,
            reg::VERSION,
            reg::DEVICE_ID,
            reg::VENDOR_ID,
        ] {
            let before = read(&transport, offset);
            write(&mut transport, offset, 0xDEAD_BEEF);
            assert_eq!(read(&transport, offset), before);
        }
    }

    #[test]
    fn unknown_registers_read_zero_and_ignore_writes() {
        let (mut transport, _) = transport(0);
        write(&mut transport, 0x0f0, 7);
        assert_eq!(read(&transport, 0x0f0), 0);
        assert_eq!(read(&transport, reg::STATUS), 0);
    }

    #[test]
    fn an_access_that_is_not_32_bits_wide_does_nothing() {
        let (mut transport, _) = transport(0);
        for len in [1, 2, 8] {
            let mut data = vec![0xAA_u8; len];
            transport.read(reg::MAGIC_VALUE, &mut data);
            assert!(data.iter().all(|&byte| byte == 0), "{len}-byte read");

            transport.write(reg::STATUS, &vec![1_u8; len]);
            assert_eq!(read(&transport, reg::STATUS), 0, "{len}-byte write");
        }
    }

    #[test]
    fn device_features_are_read_through_two_windows() {
        let (mut transport, _) = transport(LOW_FEATURE | HIGH_FEATURE);
        // Sel starts at 0: the low half.
        assert_eq!(
            read(&transport, reg::DEVICE_FEATURES),
            halves(LOW_FEATURE)[0]
        );

        write(&mut transport, reg::DEVICE_FEATURES_SEL, 1);
        let high = u64::from(read(&transport, reg::DEVICE_FEATURES)) << 32;
        // The transport offers VERSION_1 on top of the device's own bits.
        assert_eq!(high, HIGH_FEATURE | VIRTIO_F_VERSION_1);

        write(&mut transport, reg::DEVICE_FEATURES_SEL, 2);
        assert_eq!(read(&transport, reg::DEVICE_FEATURES), 0);
    }

    #[test]
    fn the_handshake_advances_one_step_at_a_time() {
        let (mut transport, acked) = transport(LOW_FEATURE | HIGH_FEATURE);
        assert_eq!(read(&transport, reg::STATUS), 0);

        write(&mut transport, reg::STATUS, status::ACKNOWLEDGE);
        assert_eq!(read(&transport, reg::STATUS), status::ACKNOWLEDGE);

        write(
            &mut transport,
            reg::STATUS,
            status::ACKNOWLEDGE | status::DRIVER,
        );
        assert_eq!(
            read(&transport, reg::STATUS),
            status::ACKNOWLEDGE | status::DRIVER
        );

        // The driver takes one of the two device features.
        write_features(&mut transport, HIGH_FEATURE | VIRTIO_F_VERSION_1);
        assert!(acked.lock().unwrap().is_empty());
        write(&mut transport, reg::STATUS, FEATURES_CHOSEN);
        assert_eq!(read(&transport, reg::STATUS), FEATURES_CHOSEN);
        assert_eq!(*acked.lock().unwrap(), [HIGH_FEATURE | VIRTIO_F_VERSION_1]);

        write(&mut transport, reg::STATUS, RUNNING);
        assert_eq!(read(&transport, reg::STATUS), RUNNING);
        // The device heard about the features once.
        assert_eq!(acked.lock().unwrap().len(), 1);
    }

    #[test]
    fn rewriting_the_current_status_changes_nothing() {
        let (mut transport, _) = transport(0);
        acknowledge(&mut transport);
        write(
            &mut transport,
            reg::STATUS,
            status::ACKNOWLEDGE | status::DRIVER,
        );
        assert_eq!(
            read(&transport, reg::STATUS),
            status::ACKNOWLEDGE | status::DRIVER
        );
    }

    #[test]
    fn skipping_a_step_needs_a_reset() {
        // Each pair: the steps taken, then a write that is not the next step.
        let cases: [(&[u32], u32); 5] = [
            (&[], status::DRIVER),
            (&[], status::ACKNOWLEDGE | status::DRIVER),
            (&[status::ACKNOWLEDGE], RUNNING),
            (
                &[status::ACKNOWLEDGE, status::ACKNOWLEDGE | status::DRIVER],
                RUNNING,
            ),
            // A bit may not be cleared.
            (
                &[status::ACKNOWLEDGE, status::ACKNOWLEDGE | status::DRIVER],
                status::ACKNOWLEDGE,
            ),
        ];
        for (steps, bad) in cases {
            let (mut transport, _) = transport(0);
            for &step in steps {
                write(&mut transport, reg::STATUS, step);
            }
            let before = read(&transport, reg::STATUS);
            write(&mut transport, reg::STATUS, bad);
            assert_eq!(
                read(&transport, reg::STATUS),
                before | status::DEVICE_NEEDS_RESET,
                "after {steps:?}, writing {bad}"
            );
        }
    }

    #[test]
    fn a_device_that_needs_a_reset_accepts_only_a_reset() {
        let (mut transport, _) = transport(0);
        write(&mut transport, reg::STATUS, status::DRIVER);
        assert_eq!(read(&transport, reg::STATUS), status::DEVICE_NEEDS_RESET);

        write(&mut transport, reg::STATUS, status::ACKNOWLEDGE);
        assert_eq!(read(&transport, reg::STATUS), status::DEVICE_NEEDS_RESET);

        write(&mut transport, reg::STATUS, 0);
        assert_eq!(read(&transport, reg::STATUS), 0);
        write(&mut transport, reg::STATUS, status::ACKNOWLEDGE);
        assert_eq!(read(&transport, reg::STATUS), status::ACKNOWLEDGE);
    }

    #[test]
    fn features_ok_is_refused_without_version_1() {
        let (mut transport, acked) = transport(LOW_FEATURE);
        acknowledge(&mut transport);
        write_features(&mut transport, LOW_FEATURE);
        write(&mut transport, reg::STATUS, FEATURES_CHOSEN);
        // FEATURES_OK is not set, which is how the driver learns of it.
        assert_eq!(
            read(&transport, reg::STATUS),
            status::ACKNOWLEDGE | status::DRIVER
        );
        assert!(acked.lock().unwrap().is_empty());
    }

    #[test]
    fn features_ok_is_refused_for_a_feature_that_was_not_offered() {
        let (mut transport, acked) = transport(LOW_FEATURE);
        acknowledge(&mut transport);
        write_features(&mut transport, HIGH_FEATURE | VIRTIO_F_VERSION_1);
        write(&mut transport, reg::STATUS, FEATURES_CHOSEN);
        assert_eq!(
            read(&transport, reg::STATUS),
            status::ACKNOWLEDGE | status::DRIVER
        );
        assert!(acked.lock().unwrap().is_empty());
    }

    #[test]
    fn features_can_be_written_only_between_driver_and_features_ok() {
        // Before DRIVER: ignored, so the later FEATURES_OK finds no VERSION_1.
        let (mut early, _) = transport(0);
        write_features(&mut early, VIRTIO_F_VERSION_1);
        acknowledge(&mut early);
        write(&mut early, reg::STATUS, FEATURES_CHOSEN);
        assert_eq!(
            read(&early, reg::STATUS),
            status::ACKNOWLEDGE | status::DRIVER
        );

        // After FEATURES_OK: ignored, so the accepted set does not change.
        let (mut late, acked) = transport(LOW_FEATURE);
        acknowledge(&mut late);
        write_features(&mut late, VIRTIO_F_VERSION_1);
        write(&mut late, reg::STATUS, FEATURES_CHOSEN);
        write_features(&mut late, LOW_FEATURE | VIRTIO_F_VERSION_1);
        write(&mut late, reg::STATUS, RUNNING);
        assert_eq!(*acked.lock().unwrap(), [VIRTIO_F_VERSION_1]);
    }

    #[test]
    fn a_feature_window_other_than_0_or_1_is_ignored() {
        let (mut transport, acked) = transport(0);
        acknowledge(&mut transport);
        write_features(&mut transport, VIRTIO_F_VERSION_1);
        write(&mut transport, reg::DRIVER_FEATURES_SEL, 2);
        write(&mut transport, reg::DRIVER_FEATURES, u32::MAX);
        write(&mut transport, reg::STATUS, FEATURES_CHOSEN);
        assert_eq!(*acked.lock().unwrap(), [VIRTIO_F_VERSION_1]);
    }

    #[test]
    fn the_driver_can_report_failure_at_any_point() {
        let (mut transport, _) = transport(0);
        acknowledge(&mut transport);
        let failed = status::ACKNOWLEDGE | status::DRIVER | status::FAILED;
        write(&mut transport, reg::STATUS, failed);
        assert_eq!(read(&transport, reg::STATUS), failed);
    }

    #[test]
    fn writing_zero_resets_everything() {
        let (mut transport, acked) = transport(LOW_FEATURE);
        acknowledge(&mut transport);
        write_features(&mut transport, LOW_FEATURE | VIRTIO_F_VERSION_1);
        write(&mut transport, reg::STATUS, FEATURES_CHOSEN);
        write(&mut transport, reg::STATUS, RUNNING);
        write(&mut transport, reg::DEVICE_FEATURES_SEL, 1);

        write(&mut transport, reg::STATUS, 0);
        assert_eq!(read(&transport, reg::STATUS), 0);
        // The selector is back at the low half.
        assert_eq!(
            read(&transport, reg::DEVICE_FEATURES),
            halves(LOW_FEATURE)[0]
        );

        // The features written before the reset are forgotten: a second
        // handshake that writes none is refused.
        acknowledge(&mut transport);
        write(&mut transport, reg::STATUS, FEATURES_CHOSEN);
        assert_eq!(
            read(&transport, reg::STATUS),
            status::ACKNOWLEDGE | status::DRIVER
        );
        assert_eq!(acked.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_device_with_an_invalid_queue_size_is_refused() {
        for bad in [0, 3, 100] {
            let mut device = MockDevice::new(2, 0);
            device.queue_max_sizes = vec![256, bad];
            assert!(MmioTransport::new(Box::new(device)).is_err(), "{bad}");
        }
    }

    #[test]
    fn queue_num_max_reports_each_queue_and_zero_past_the_last() {
        let (mut transport, _) = transport(0);
        // QueueSel starts at 0, and can be read at any point in the handshake.
        assert_eq!(read(&transport, reg::QUEUE_NUM_MAX), 256);
        write(&mut transport, reg::QUEUE_SEL, 1);
        assert_eq!(read(&transport, reg::QUEUE_NUM_MAX), 64);
        for missing in [2, u32::MAX] {
            write(&mut transport, reg::QUEUE_SEL, missing);
            assert_eq!(read(&transport, reg::QUEUE_NUM_MAX), 0);
            assert_eq!(read(&transport, reg::QUEUE_READY), 0);
        }
    }

    #[test]
    fn the_driver_sets_up_the_selected_queue() {
        let (mut transport, _) = transport(0);
        choose_features(&mut transport);

        write(&mut transport, reg::QUEUE_SEL, 1);
        write(&mut transport, reg::QUEUE_NUM, 32);
        // The high half first, to show the order does not matter.
        write(&mut transport, reg::QUEUE_DESC_HIGH, 0x1);
        write(&mut transport, reg::QUEUE_DESC_LOW, 0x2000_0000);
        write(&mut transport, reg::QUEUE_DRIVER_LOW, 0x3000_0000);
        write(&mut transport, reg::QUEUE_DRIVER_HIGH, 0x4);
        write(&mut transport, reg::QUEUE_DEVICE_LOW, 0x5000_0000);
        write(&mut transport, reg::QUEUE_DEVICE_HIGH, 0x6);
        assert_eq!(read(&transport, reg::QUEUE_READY), 0);
        write(&mut transport, reg::QUEUE_READY, 1);
        assert_eq!(read(&transport, reg::QUEUE_READY), 1);

        let queue = &transport.queues[1];
        assert_eq!(queue.size(), 32);
        assert_eq!(queue.desc_table(), 0x1_2000_0000);
        assert_eq!(queue.avail_ring(), 0x4_3000_0000);
        assert_eq!(queue.used_ring(), 0x6_5000_0000);
        assert!(queue.ready());

        // The other queue was not touched.
        assert!(!transport.queues[0].ready());
        assert_eq!(transport.queues[0].size(), 256);
    }

    #[test]
    fn an_invalid_queue_size_is_ignored() {
        let (mut transport, _) = transport(0);
        choose_features(&mut transport);
        write(&mut transport, reg::QUEUE_NUM, 32);
        // Not a power of two, larger than QueueNumMax, larger than 16 bits.
        for bad in [0, 33, 512, 0x1_0020] {
            write(&mut transport, reg::QUEUE_NUM, bad);
            assert_eq!(transport.queues[0].size(), 32, "{bad}");
        }
    }

    #[test]
    fn queues_can_be_set_up_only_between_features_ok_and_driver_ok() {
        fn try_setup(transport: &mut MmioTransport) {
            write(transport, reg::QUEUE_NUM, 32);
            write(transport, reg::QUEUE_DESC_LOW, 0x1000);
            write(transport, reg::QUEUE_READY, 1);
        }
        fn untouched(transport: &MmioTransport) -> bool {
            let queue = &transport.queues[0];
            queue.size() == 256 && queue.desc_table() != 0x1000 && !queue.ready()
        }

        // Before FEATURES_OK.
        let (mut early, _) = transport(0);
        try_setup(&mut early);
        acknowledge(&mut early);
        try_setup(&mut early);
        assert!(untouched(&early));

        // After DRIVER_OK.
        let (mut late, _) = transport(0);
        choose_features(&mut late);
        write(&mut late, reg::STATUS, RUNNING);
        try_setup(&mut late);
        assert!(untouched(&late));
    }

    #[test]
    fn a_reset_returns_the_queues_to_their_defaults() {
        let (mut transport, _) = transport(0);
        choose_features(&mut transport);
        write(&mut transport, reg::QUEUE_SEL, 1);
        write(&mut transport, reg::QUEUE_NUM, 32);
        write(&mut transport, reg::QUEUE_DESC_LOW, 0x1000);
        write(&mut transport, reg::QUEUE_READY, 1);

        write(&mut transport, reg::STATUS, 0);
        // QueueSel is back at 0, and queue 1 is as new.
        assert_eq!(read(&transport, reg::QUEUE_NUM_MAX), 256);
        let queue = &transport.queues[1];
        assert_eq!(queue.size(), 64);
        assert_ne!(queue.desc_table(), 0x1000);
        assert!(!queue.ready());
    }
}
