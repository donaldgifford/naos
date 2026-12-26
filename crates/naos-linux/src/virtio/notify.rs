// notify.rs
//
// The two eventfds that connect a virtio device to KVM.
//
// Guest to device: the kick
// -------------------------
// A driver that has put requests on a queue writes the queue's index to the
// QueueNotify register. Handling that like any other register would stop the
// vCPU for as long as the device takes to serve the queue.
//
// Instead KVM is told about the register (an ioeventfd): when the guest
// writes queue index N to it, KVM signals eventfd N and the guest carries on
// at once. The event-loop thread sees the eventfd and serves the queue. There
// is one eventfd per queue, told apart by the value written (a "datamatch").
//
// Device to guest: the interrupt
// ------------------------------
// The device's `Interrupt` holds an eventfd too. Binding it to an interrupt
// line (an irqfd) makes KVM raise that interrupt in the guest whenever the
// device writes the eventfd, with no trip through the vCPU thread either.

use std::os::fd::RawFd;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use event_manager::{EventOps, EventSet, Events, MutEventSubscriber};
use kvm_ioctls::{IoEventAddress, VmFd};
use virtio_bindings::virtio_mmio::VIRTIO_MMIO_QUEUE_NOTIFY;
use vmm_sys_util::eventfd::EventFd;

use super::transport::{self, MmioTransport};

/// Serves a device's queues on the event-loop thread when the guest kicks
/// them.
pub struct QueueNotifier {
    transport: Arc<Mutex<MmioTransport>>,
    /// One eventfd per queue, in queue order.
    kicks: Vec<EventFd>,
    /// The device's own descriptor, if it has one. In the event loop it has
    /// the number after the last queue's. It stays open for as long as the
    /// device lives, which `transport` sees to.
    device_event: Option<RawFd>,
    /// Signalled by this notifier itself when the device asks for another
    /// call to `process_event`. It has the number after `device_event`'s.
    again: EventFd,
}

impl QueueNotifier {
    /// Connect the device behind `transport` to KVM.
    ///
    /// `base` is the guest address of the device's register block, and `gsi`
    /// the interrupt line it raises. The VM must already have its in-kernel
    /// interrupt controller.
    pub fn register(
        vm: &VmFd,
        transport: Arc<Mutex<MmioTransport>>,
        base: u64,
        gsi: u32,
    ) -> Result<Self> {
        let notify = IoEventAddress::Mmio(base + u64::from(VIRTIO_MMIO_QUEUE_NOTIFY));
        let (queue_count, device_event) = {
            let transport = transport::lock(&transport);
            vm.register_irqfd(transport.interrupt().irqfd(), gsi)
                .with_context(|| format!("Failed to bind a virtio device to interrupt {gsi}"))?;
            (transport.queue_count(), transport.device_event())
        };
        let mut notifier = Self {
            transport,
            kicks: Vec::new(),
            device_event,
            again: again()?,
        };
        for index in 0..queue_count {
            // Nonblocking, so that draining it can never stall the loop.
            let kick = EventFd::new(libc::EFD_NONBLOCK)
                .context("Failed to create a virtio queue eventfd")?;
            // A u32 datamatch also tells KVM the write is 4 bytes wide.
            let value = u32::try_from(index).context("A virtio device has too many queues")?;
            vm.register_ioevent(&kick, &notify, value)
                .with_context(|| format!("Failed to register the kick for virtio queue {index}"))?;
            notifier.kicks.push(kick);
        }
        Ok(notifier)
    }
}

/// The eventfd a notifier calls itself back with. Nonblocking, as the kicks
/// are.
fn again() -> Result<EventFd> {
    EventFd::new(libc::EFD_NONBLOCK).context("Failed to create a virtio device's eventfd")
}

impl QueueNotifier {
    /// The device's own descriptor is readable, or the device asked to be
    /// called again.
    fn process_device_event(&mut self) {
        let more = transport::lock(&self.transport).process_event();
        if more {
            // As for a queue with requests left: come back after the loop
            // has served whatever else is ready. The device's descriptor
            // cannot be used for this: it is not ours to write to.
            let _ = self.again.write(1);
        }
    }
}

impl MutEventSubscriber for QueueNotifier {
    fn process(&mut self, events: Events, _ops: &mut EventOps) {
        let Ok(index) = usize::try_from(events.data()) else {
            return;
        };
        if index == self.kicks.len() {
            self.process_device_event();
            return;
        }
        if index == self.kicks.len() + 1 {
            let _ = self.again.read();
            self.process_device_event();
            return;
        }
        let Some(kick) = self.kicks.get(index) else {
            return;
        };
        // Drain the counter so the fd does not stay readable. Several kicks
        // may have merged into one, which is fine: the device serves every
        // request that is waiting.
        let _ = kick.read();
        let more = transport::lock(&self.transport).process_queue(index);
        if more {
            // The device stopped with requests still waiting. Kick the queue
            // ourselves, so that the loop comes back to it after serving
            // whatever else is ready.
            let _ = kick.write(1);
        }
    }

    fn init(&mut self, ops: &mut EventOps) {
        if let Some(event) = &self.device_event {
            let data = u32::try_from(self.kicks.len()).expect("a queue count fits in a u32");
            // Edge-triggered: the loop hears of it once each time something
            // arrives, and not for as long as something is waiting. A
            // network card that cannot take a frame yet leaves it waiting,
            // and must not be woken for it over and over.
            let events = EventSet::IN | EventSet::EDGE_TRIGGERED;
            // As for the kicks below: without it the device would never
            // finish a request.
            ops.add(Events::with_data(event, data, events))
                .expect("failed to register a virtio device's descriptor with epoll");
            ops.add(Events::with_data(&self.again, data + 1, EventSet::IN))
                .expect("failed to register a virtio device's eventfd with epoll");
        }
        for (index, kick) in self.kicks.iter().enumerate() {
            // `register` already checked that the index fits.
            let data = u32::try_from(index).expect("a queue index fits in a u32");
            // `init` cannot return an error. Without this registration the
            // device would never answer, so there is nothing sensible to
            // continue with.
            ops.add(Events::with_data(kick, data, EventSet::IN))
                .expect("failed to register a virtio queue eventfd with epoll");
        }
    }
}

#[cfg(test)]
pub mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use kvm_bindings::{KVM_IRQCHIP_PIC_MASTER, kvm_irqchip};
    use kvm_ioctls::{Kvm, VcpuFd, VmFd};
    use virtio_bindings::virtio_mmio as reg;
    use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
    use vmm_sys_util::eventfd::EventFd;

    use super::QueueNotifier;
    use crate::event_loop::{self, Subscriber, exit_event};
    use crate::mmio::MmioBus;
    use crate::virtio::transport::tests::{Log, MockDevice, memory};
    use crate::virtio::transport::{self, MmioTransport};

    /// Where the test device's registers sit: just past the guest's 2 MiB.
    const BASE: u64 = 0x20_0000;
    const GSI: u32 = 5;

    /// A running device: a mock behind a transport, walked to `DRIVER_OK`.
    fn running_device() -> (Arc<Mutex<MmioTransport>>, Arc<Mutex<Log>>) {
        running(MockDevice::new(2, 0))
    }

    fn running(device: MockDevice) -> (Arc<Mutex<MmioTransport>>, Arc<Mutex<Log>>) {
        let log = Arc::clone(&device.log);
        let mut transport = MmioTransport::new(Box::new(device), memory()).unwrap();
        // ACKNOWLEDGE, DRIVER, accept VERSION_1 (bit 0 of the high word),
        // FEATURES_OK, DRIVER_OK.
        let status = u64::from(reg::VIRTIO_MMIO_STATUS);
        let write = |transport: &mut MmioTransport, offset: u64, value: u32| {
            transport.write(offset, &value.to_le_bytes());
        };
        write(&mut transport, status, 1);
        write(&mut transport, status, 3);
        write(
            &mut transport,
            reg::VIRTIO_MMIO_DRIVER_FEATURES_SEL.into(),
            1,
        );
        write(&mut transport, reg::VIRTIO_MMIO_DRIVER_FEATURES.into(), 1);
        write(&mut transport, status, 11);
        write(&mut transport, status, 15);
        assert_eq!(log.lock().unwrap().activations.len(), 1);
        (Arc::new(Mutex::new(transport)), log)
    }

    /// Wait for the event-loop thread to have served `expected`.
    fn wait_for_processed(log: &Mutex<Log>, expected: &[usize]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while log.lock().unwrap().processed != expected {
            assert!(
                Instant::now() < deadline,
                "the device served {:?}, not {expected:?}",
                log.lock().unwrap().processed
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Run `notifier` on an event loop for the length of `body`.
    fn with_event_loop(notifier: QueueNotifier, body: impl FnOnce()) {
        let exit_evt = exit_event().unwrap();
        let subscriber: Subscriber = Arc::new(Mutex::new(notifier));
        let event_loop =
            event_loop::spawn(exit_evt.try_clone().unwrap(), vec![subscriber]).unwrap();
        body();
        exit_evt.write(1).unwrap();
        event_loop.join().unwrap().unwrap();
    }

    #[test]
    fn a_kick_makes_the_event_loop_serve_that_queue() {
        let (transport, log) = running_device();
        let kicks = vec![
            EventFd::new(libc::EFD_NONBLOCK).unwrap(),
            EventFd::new(libc::EFD_NONBLOCK).unwrap(),
        ];
        let handles: Vec<EventFd> = kicks.iter().map(|k| k.try_clone().unwrap()).collect();
        let notifier = QueueNotifier {
            transport,
            kicks,
            device_event: None,
            again: super::again().unwrap(),
        };

        with_event_loop(notifier, || {
            handles[1].write(1).unwrap();
            wait_for_processed(&log, &[1]);
            handles[0].write(1).unwrap();
            wait_for_processed(&log, &[1, 0]);
            handles[0].write(1).unwrap();
            wait_for_processed(&log, &[1, 0, 0]);
        });
        // The loop has stopped, so nothing more can arrive. Each eventfd was
        // drained when it fired: one kick was one call, with none left over.
        assert_eq!(log.lock().unwrap().processed, [1, 0, 0]);
        for kick in &handles {
            assert!(kick.read().is_err());
        }
    }

    #[test]
    fn a_device_with_requests_left_is_called_again_without_a_new_kick() {
        let mut device = MockDevice::new(2, 0);
        device.more = 2;
        let (transport, log) = running(device);
        let kicks = vec![EventFd::new(libc::EFD_NONBLOCK).unwrap()];
        let handle = kicks[0].try_clone().unwrap();
        let notifier = QueueNotifier {
            transport,
            kicks,
            device_event: None,
            again: super::again().unwrap(),
        };

        with_event_loop(notifier, || {
            // One kick: the device says "more" twice, then that it is done.
            handle.write(1).unwrap();
            wait_for_processed(&log, &[0, 0, 0]);
        });
        assert_eq!(log.lock().unwrap().processed, [0, 0, 0]);
        assert!(handle.read().is_err());
    }

    #[test]
    fn a_devices_own_eventfd_reaches_the_device() {
        let event = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let handle = event.try_clone().unwrap();
        let mut device = MockDevice::new(2, 0);
        device.event = Some(event);
        // Asks to be called again once, as a device with work left does.
        device.more_events = 1;
        let (transport, log) = running(device);
        let device_event = transport::lock(&transport).device_event();
        assert!(device_event.is_some());
        let notifier = QueueNotifier {
            transport,
            kicks: vec![EventFd::new(libc::EFD_NONBLOCK).unwrap()],
            device_event,
            again: super::again().unwrap(),
        };

        let events = |log: &Mutex<Log>| log.lock().unwrap().events;
        with_event_loop(notifier, || {
            handle.write(1).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while events(&log) < 2 {
                assert!(Instant::now() < deadline, "the device was not called");
                thread::sleep(Duration::from_millis(1));
            }
        });
        // One signal: one call, and the one more that the device asked for.
        assert_eq!(events(&log), 2);
        assert!(handle.read().is_err());
        // It did not pass for a kick.
        assert_eq!(log.lock().unwrap().processed, [] as [usize; 0]);
    }

    // A network card with a frame it has no buffer for leaves its
    // descriptor readable, perhaps for a long time. The loop must not call
    // it again and again meanwhile.
    #[test]
    fn a_device_that_leaves_its_descriptor_readable_is_not_called_in_a_loop() {
        let event = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let handle = event.try_clone().unwrap();
        let mut device = MockDevice::new(2, 0);
        device.event = Some(event);
        device.leave_event = true;
        let (transport, log) = running(device);
        let device_event = transport::lock(&transport).device_event();
        let notifier = QueueNotifier {
            transport,
            kicks: vec![EventFd::new(libc::EFD_NONBLOCK).unwrap()],
            device_event,
            again: super::again().unwrap(),
        };

        let events = |log: &Mutex<Log>| log.lock().unwrap().events;
        with_event_loop(notifier, || {
            handle.write(1).unwrap();
            thread::sleep(Duration::from_millis(100));
            // Once for the news, and not again though it is still there.
            assert_eq!(events(&log), 1);
            // More news is heard.
            handle.write(1).unwrap();
            thread::sleep(Duration::from_millis(100));
            assert_eq!(events(&log), 2);
        });
        assert!(handle.read().is_ok(), "the notifier read the descriptor");
    }

    // The descriptor is watched edge-triggered, so news that comes while
    // the device is not running is heard once and never again. News that
    // comes later must still get through.
    #[test]
    fn news_that_came_before_the_device_ran_does_not_hide_later_news() {
        let event = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        let handle = event.try_clone().unwrap();
        let mut device = MockDevice::new(2, 0);
        device.event = Some(event);
        let log = Arc::clone(&device.log);
        let transport = MmioTransport::new(Box::new(device), memory()).unwrap();
        let transport = Arc::new(Mutex::new(transport));
        let device_event = transport::lock(&transport).device_event();
        let notifier = QueueNotifier {
            transport: Arc::clone(&transport),
            kicks: vec![EventFd::new(libc::EFD_NONBLOCK).unwrap()],
            device_event,
            again: super::again().unwrap(),
        };

        let events = |log: &Mutex<Log>| log.lock().unwrap().events;
        with_event_loop(notifier, || {
            // Not running: the loop hears of it, and the device does not.
            handle.write(1).unwrap();
            thread::sleep(Duration::from_millis(50));
            assert_eq!(events(&log), 0);

            // The driver brings the device up. Nobody has read the
            // descriptor, which is still readable.
            let status = u64::from(reg::VIRTIO_MMIO_STATUS);
            for (offset, value) in [
                (status, 1_u32),
                (status, 3),
                (reg::VIRTIO_MMIO_DRIVER_FEATURES_SEL.into(), 1),
                (reg::VIRTIO_MMIO_DRIVER_FEATURES.into(), 1),
                (status, 11),
                (status, 15),
            ] {
                transport::lock(&transport).write(offset, &value.to_le_bytes());
            }
            thread::sleep(Duration::from_millis(50));
            assert_eq!(events(&log), 0);

            handle.write(1).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while events(&log) < 1 {
                assert!(Instant::now() < deadline, "the device was not called");
                thread::sleep(Duration::from_millis(1));
            }
        });
    }

    /// A VM with an interrupt controller, whose guest starts at `code`.
    /// Returns `None`, so that the test can skip, when `/dev/kvm` is not
    /// accessible.
    fn guest(code: &[u8]) -> Option<(VmFd, GuestMemoryMmap, VcpuFd)> {
        let Ok(kvm) = Kvm::new() else {
            eprintln!("skipping notify test: /dev/kvm not accessible");
            return None;
        };
        let vm = kvm.create_vm().unwrap();
        vm.set_tss_address(0xFFFB_D000).unwrap();
        vm.create_irq_chip().unwrap();
        let mem = crate::memory::build(2).unwrap();
        crate::memory::register(&vm, &mem).unwrap();

        let entry = 0x10_0000;
        mem.write_slice(code, GuestAddress(entry)).unwrap();
        let vcpu = vm.create_vcpu(0).unwrap();
        crate::boot::set_cpuid(&kvm, &vcpu, 0).unwrap();
        crate::boot::configure(&vcpu, &mem, entry).unwrap();
        // The caller must keep `mem`: dropping it unmaps the guest's memory.
        Some((vm, mem, vcpu))
    }

    /// Guest code that writes each of `values` to `QueueNotify`, then asks
    /// for a reset through the keyboard controller, which ends the run. A
    /// HLT would not: with an in-kernel interrupt controller it never
    /// leaves KVM.
    fn kicking_guest(values: &[u32]) -> Vec<u8> {
        let notify = BASE + u64::from(reg::VIRTIO_MMIO_QUEUE_NOTIFY);
        let mut code = Vec::new();
        for value in values {
            code.push(0xB8); // mov eax, imm32
            code.extend(value.to_le_bytes());
            code.push(0xA3); // mov [moffs64], eax
            code.extend(notify.to_le_bytes());
        }
        code.extend([0xB0, 0xFE]); // mov al, 0xFE
        code.extend([0xE6, 0x64]); // out 0x64, al
        code
    }

    #[test]
    fn a_guest_write_to_queue_notify_reaches_the_device() {
        // Queue 7 does not exist. KVM has no eventfd for it, so the write
        // comes out to the bus, where the transport ignores it.
        let Some((vm, _mem, mut vcpu)) = guest(&kicking_guest(&[1, 7, 0])) else {
            return;
        };
        let (transport, log) = running_device();
        let mut bus = MmioBus::default();
        bus.insert(BASE, 0x1000, Arc::clone(&transport)).unwrap();
        let notifier = QueueNotifier::register(&vm, transport, BASE, GSI).unwrap();

        with_event_loop(notifier, || {
            let serial = Mutex::new(crate::serial::create(Box::new(std::io::stdout())).unwrap());
            crate::vcpu::run(&mut vcpu, &serial, &bus, &AtomicBool::new(false)).unwrap();
            // The two kicks are separate eventfds, so their order on the
            // event loop is not fixed.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let mut processed = log.lock().unwrap().processed.clone();
                processed.sort_unstable();
                if processed == [0, 1] {
                    break;
                }
                assert!(Instant::now() < deadline, "the device served {processed:?}");
                thread::sleep(Duration::from_millis(1));
            }
        });
        assert_eq!(log.lock().unwrap().processed.len(), 2);
    }

    /// The interrupt lines the guest's first interrupt controller has seen
    /// raised and has not yet delivered, one bit per line.
    pub fn pending_interrupts(vm: &VmFd) -> u8 {
        let mut chip = kvm_irqchip {
            chip_id: KVM_IRQCHIP_PIC_MASTER,
            ..Default::default()
        };
        vm.get_irqchip(&mut chip).unwrap();
        // SAFETY: KVM filled in the union's `pic` member, because that is the
        // chip the call asked for.
        unsafe { chip.chip.pic.irr }
    }

    #[test]
    fn the_devices_interrupt_raises_its_line_in_the_guest() {
        let Some((vm, _mem, _vcpu)) = guest(&kicking_guest(&[])) else {
            return;
        };
        let (transport, log) = running_device();
        let _notifier = QueueNotifier::register(&vm, Arc::clone(&transport), BASE, GSI).unwrap();
        assert_eq!(pending_interrupts(&vm), 0);

        // What a device does after returning a request.
        let interrupt = log.lock().unwrap().interrupt.clone().unwrap();
        interrupt.signal_used_buffer().unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while pending_interrupts(&vm) != 1 << GSI {
            assert!(
                Instant::now() < deadline,
                "pending: {:#b}",
                pending_interrupts(&vm)
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            transport::lock(&transport).interrupt().status(),
            reg::VIRTIO_MMIO_INT_VRING
        );
    }
}
