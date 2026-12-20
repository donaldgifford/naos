// device.rs
//
// The trait a virtio device implements.
//
// The transport owns everything the virtio specification defines for all
// devices: the registers, the status handshake, feature negotiation. A device
// supplies only what is its own. It never sees a register offset.

/// A virtio device, as its transport sees it.
///
/// `Send`, because the transport is shared between the vCPU thread, which
/// handles the guest's register accesses, and the event-loop thread.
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
}
