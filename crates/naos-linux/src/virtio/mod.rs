// virtio/mod.rs
//
// The virtio device model: what every virtio device shares.
//
// A virtio device has two halves. The transport is how the guest finds the
// device and sets it up, and is the same for every device. The device proper
// is what it does: store blocks, carry packets. naos uses the MMIO transport
// (virtio 1.2 section 4.2), a small block of registers in guest-physical
// memory, because it needs no PCI bus.
//
//   transport.rs   the register block, as the guest's driver sees it
//   device.rs      the trait a device implements to sit behind a transport
//   queue.rs       taking requests off a virtqueue and handing them back
//   notify.rs      the eventfds that carry kicks and interrupts through KVM
//   slot.rs        where devices sit in the guest, and how it finds them
//   test_device.rs a loopback device, for testing all of the above
//   block.rs       a disk, backed by a file on the host

pub mod block;
pub mod device;
pub mod net;
pub mod notify;
pub mod queue;
pub mod slot;
pub mod test_device;
pub mod transport;
