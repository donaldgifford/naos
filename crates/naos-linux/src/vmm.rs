// vmm.rs
//
// The Vmm struct: orchestrates initialization and owns all VMM resources.
//
// Initialization follows a strict order dictated by KVM's API constraints.
// Each step is annotated with why it happens where it does.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};
use kvm_ioctls::{Kvm, VcpuFd, VmFd};
use vm_memory::{Address, GuestMemoryMmap};

use crate::event_loop::ExitNotifier;
use crate::event_loop::Subscriber;
use crate::mmio::MmioBus;
use crate::serial::SerialDevice;
use crate::stdin::StdinSubscriber;
use crate::term::RawTermGuard;
use crate::virtio::device::VirtioDevice;
use crate::virtio::notify::QueueNotifier;
use crate::virtio::slot::{self, SLOT_SIZE, Slot};
use crate::virtio::transport::MmioTransport;
use crate::{boot, event_loop, kernel, memory, serial, vcpu};

/// Index of the first and only vCPU.
const VCPU_INDEX: u8 = 0;

/// The Vmm struct owns all resources for a single virtual machine.
///
/// Teardown order matters: the `VcpuFd` goes first, then the `VmFd`, then the
/// guest memory that KVM maps into the VM. Rust drops struct fields in
/// declaration order (first declared, first dropped), so they are declared in
/// that order. `run` moves the vCPU to its own thread and joins that thread
/// before the remaining fields drop, which keeps the same order.
pub struct Vmm {
    // The vCPU fd. Moves to the vCPU thread in `run`.
    vcpu: VcpuFd,

    // The serial device. The vCPU thread handles the guest's port accesses
    // and the event-loop thread adds input from stdin.
    serial: Arc<Mutex<SerialDevice>>,
    // Routes the guest's MMIO accesses to the virtio devices. Moves to the
    // vCPU thread.
    mmio_bus: MmioBus,
    // Serve the virtio devices' queues. Move to the event-loop thread.
    queue_notifiers: Vec<Subscriber>,

    // The VM fd. Must outlive the vCPU.
    _vm: VmFd,

    // Guest memory. Must outlive the VM fd (KVM references it). Shared with the
    // vCPU thread, and later with device backends.
    guest_mem: Arc<GuestMemoryMmap>,

    // The Kvm handle holds the /dev/kvm fd. Not used after init.
    _kvm: Kvm,
}

impl Vmm {
    /// Create and fully initialize the VMM.
    ///
    /// `devices` are the guest's virtio devices. Each gets the next free slot
    /// (see `virtio/slot.rs`), and a kernel parameter that announces it is
    /// added in front of `cmdline`.
    ///
    /// After this returns, the vCPU is configured and ready to run.
    /// Call `self.run()` to start executing guest code.
    pub fn new(
        kernel_path: &Path,
        initramfs_path: Option<&Path>,
        mem_mib: u64,
        cmdline: &str,
        devices: Vec<Box<dyn VirtioDevice>>,
    ) -> Result<Self> {
        let mem_bytes = mem_mib * 1024 * 1024;
        // Checked first, so that too many devices fails before anything is
        // set up. With no devices this is `cmdline` unchanged.
        let cmdline = &slot::cmdline(devices.len(), cmdline)?;

        // --- Step 1: Open /dev/kvm ---
        // Kvm::new() opens /dev/kvm and checks the API version.
        // Fails if KVM is not available (module not loaded, no permissions,
        // not a Linux host, etc.)
        let kvm = Kvm::new().context("Failed to open /dev/kvm")?;

        // --- Step 2: Create the VM ---
        // Creates a VM fd. This is the container for everything else:
        // memory, vCPUs, IRQ chip, etc.
        let vm = kvm.create_vm().context("Failed to create VM")?;

        // --- Step 3: Set TSS address ---
        // Required on Intel (VT-x) before creating vCPUs. The Task State
        // Segment is a legacy x86 structure that KVM needs a guest physical
        // address for. 0xFFFB_D000 is a conventional address in the high
        // area that won't conflict with guest RAM (`memory::build` keeps RAM
        // below 0xd000_0000).
        // On AMD (SVM), this ioctl is a no-op but doesn't error.
        //
        // KVM API docs: KVM_SET_TSS_ADDR, section 4.4.
        vm.set_tss_address(0xFFFB_D000)
            .context("Failed to set TSS address")?;

        // --- Step 4: Create in-kernel IRQ chip ---
        // Sets up the emulated PIC (8259) and IOAPIC inside KVM. The serial
        // port and the virtio devices raise their interrupts through it.
        //
        // Must be done before creating vCPUs.
        vm.create_irq_chip()
            .context("Failed to create in-kernel IRQ chip")?;

        // --- Step 4b: Create the in-kernel PIT (8254 timer) ---
        // Early in boot the kernel calibrates its delay loop / TSC against the
        // 8254 PIT: it programs channel 2 (ports 0x43/0x42), opens the gate via
        // port 0x61, then polls the counter down to zero. Without a PIT those
        // port accesses exit to userspace and we have nothing to answer them
        // with — the counter never decrements, so the calibration loop spins
        // forever and boot never progresses past it. Like the IRQ chip, the PIT
        // lives entirely inside KVM (KVM_CREATE_PIT2): one ioctl, no userspace
        // device, and it transparently handles ports 0x40-0x43 and the 0x61
        // channel-2 gate so calibration completes.
        vm.create_pit2(kvm_bindings::kvm_pit_config::default())
            .context("Failed to create in-kernel PIT")?;

        // --- Step 5: Allocate and register guest memory ---
        let guest_mem = Arc::new(memory::build(mem_mib)?);
        memory::register(&vm, &guest_mem)?;

        // --- Step 6: Load the kernel ---
        // Copies ELF segments into guest memory and returns the entry point.
        let kernel = kernel::load(&guest_mem, kernel_path)?;

        // --- Step 6b: Load the initramfs, if there is one ---
        // Copied to the top of guest RAM, away from the kernel. The kernel
        // finds it through boot_params (step 7) and unpacks it as its first
        // root filesystem.
        let initramfs = initramfs_path
            .map(|path| kernel::load_initramfs(&guest_mem, path, kernel.end, mem_bytes))
            .transpose()?;

        // --- Step 7: Write boot parameters and command line ---
        boot::write_cmdline(&guest_mem, cmdline)?;
        boot::write_boot_params(&guest_mem, cmdline, mem_bytes, initramfs)?;

        // --- Step 8: Create the serial device ---
        let serial_dev = serial::create().context("Failed to create serial device")?;
        serial::register_irq(&vm, &serial_dev)?;

        // --- Step 8b: Create the virtio devices ---
        // After the IRQ chip, which their interrupts need, and after guest
        // memory, which they read requests from.
        let (mmio_bus, queue_notifiers) = attach_devices(&vm, &guest_mem, devices)?;

        // --- Step 9: Create and configure the vCPU ---
        // create_vcpu takes the vCPU index, which is also the APIC ID that KVM
        // gives the vCPU's local APIC.
        let vcpu = vm
            .create_vcpu(VCPU_INDEX.into())
            .context("Failed to create vCPU")?;

        // --- Step 9b: Seed the guest CPUID ---
        // KVM gives a freshly created vCPU an *empty* CPUID table. The kernel
        // reads CPUID during the very first instructions of boot — in
        // common_startup_64 it reads leaf 0x80000001 to decide which EFER bits
        // (NXE, etc.) to set, then issues `wrmsr` to EFER. With no CPUID, that
        // wrmsr writes a value KVM rejects with #GP, which (before the kernel's
        // real IDT exists) cascades into a triple fault — the guest halts via
        // KVM_EXIT_SHUTDOWN before printing a single byte. Copying the host's
        // KVM-supported CPUID into the vCPU is what every KVM VMM does here.
        // The APIC ID is the one field that must be the vCPU's own.
        boot::set_cpuid(&kvm, &vcpu, VCPU_INDEX.into())?;

        // Configure CPU registers: GDT, page tables, control registers,
        // segment registers, RIP, RSI, RFLAGS.
        boot::configure(&vcpu, &guest_mem, kernel.entry.raw_value())?;

        Ok(Self {
            vcpu,
            serial: Arc::new(Mutex::new(serial_dev)),
            mmio_bus,
            queue_notifiers,
            _vm: vm,
            guest_mem,
            _kvm: kvm,
        })
    }

    /// Run the VM until the guest halts or an error occurs.
    ///
    /// The guest runs on the vCPU thread. The event-loop thread forwards stdin
    /// to the guest's serial port, stops the VM on Ctrl-a x, and serves the
    /// virtio devices' queues. The calling
    /// thread supervises: it starts both, waits for both, and returns the
    /// guest's result. Takes `self` because the vCPU moves away for good: a VM
    /// runs once.
    pub fn run(self) -> Result<()> {
        let exit_evt = event_loop::exit_event()?;
        let notifier = ExitNotifier::new(
            exit_evt
                .try_clone()
                .context("Failed to clone the exit eventfd")?,
        );
        let stdin: Subscriber = Arc::new(Mutex::new(
            StdinSubscriber::new(
                libc::STDIN_FILENO,
                Arc::clone(&self.serial),
                exit_evt
                    .try_clone()
                    .context("Failed to clone the exit eventfd")?,
            )
            .context("Failed to set up serial input")?,
        ));

        let mut subscribers = self.queue_notifiers;
        subscribers.push(stdin);

        // Raw mode before anything reads stdin, and restored when this
        // function returns, by which time both threads have been joined.
        let _raw_term = RawTermGuard::new(libc::STDIN_FILENO)
            .context("Failed to put the terminal into raw mode")?;

        let event_loop = event_loop::spawn(
            exit_evt
                .try_clone()
                .context("Failed to clone the exit eventfd")?,
            subscribers,
        )?;

        // Nothing below may return before both threads are joined, or the VM
        // fd would drop while the vCPU is still running.
        let stop_flag = Arc::new(AtomicBool::new(false));
        let vcpu = vcpu::spawn(
            self.vcpu,
            self.serial,
            self.mmio_bus,
            Arc::clone(&self.guest_mem),
            notifier,
            Arc::clone(&stop_flag),
        );
        if vcpu.is_err() {
            // No vCPU thread exists to stop the event loop, so do it here.
            let _ = exit_evt.write(1);
        }

        supervise(event_loop, vcpu, &stop_flag)
    }
}

/// Give each device a slot and connect it to the VM.
///
/// Returns the bus that routes the guest's register accesses to the devices,
/// and one event-loop subscriber per device, which serves its queues. With no
/// devices both are empty, and nothing is asked of KVM.
///
/// The VM must already have its in-kernel interrupt controller.
fn attach_devices(
    vm: &VmFd,
    guest_mem: &Arc<GuestMemoryMmap>,
    devices: Vec<Box<dyn VirtioDevice>>,
) -> Result<(MmioBus, Vec<Subscriber>)> {
    let mut bus = MmioBus::default();
    let mut queue_notifiers: Vec<Subscriber> = Vec::with_capacity(devices.len());
    for (index, device) in devices.into_iter().enumerate() {
        let slot = Slot::new(index).context("Too many virtio devices")?;
        let transport = MmioTransport::new(device, Arc::clone(guest_mem))?;
        let transport = Arc::new(Mutex::new(transport));
        let notifier = QueueNotifier::register(vm, Arc::clone(&transport), slot.base, slot.gsi)
            .with_context(|| format!("Failed to connect virtio device {index} to KVM"))?;
        bus.insert(slot.base, SLOT_SIZE, transport)?;
        queue_notifiers.push(Arc::new(Mutex::new(notifier)));
    }
    Ok((bus, queue_notifiers))
}

/// Wait for both threads, making sure that neither outlives the other.
///
/// The event loop is joined first. It ends for one of two reasons:
///
/// - The vCPU thread ended, and its `ExitNotifier` wrote `exit_evt`. This is
///   the normal path: the guest halted, reset, or failed.
/// - The loop itself stopped, on an error or a panic, while the guest may
///   still be running.
///
/// Either way the vCPU is then told to stop. That does nothing in the first
/// case and interrupts the guest in the second. Only this function signals
/// the vCPU thread, and only before joining it: a thread's id is not valid
/// after the join.
pub fn supervise(
    event_loop: JoinHandle<Result<()>>,
    vcpu: Result<JoinHandle<Result<()>>>,
    stop_flag: &AtomicBool,
) -> Result<()> {
    let loop_result = join_thread(event_loop, "event-loop");
    let vcpu_result = vcpu.and_then(|handle| {
        vcpu::stop(&handle, stop_flag);
        join_thread(handle, "vCPU")
    });

    // The guest's result comes first: it is the one a user can act on.
    vcpu_result.and(loop_result)
}

/// Wait for a thread and return its result.
///
/// A panic on that thread becomes an error here, so the caller can still clean
/// up and exit non-zero.
pub fn join_thread(handle: JoinHandle<Result<()>>, name: &str) -> Result<()> {
    handle.join().unwrap_or_else(|payload| {
        // `panic!` carries a &str or a String, depending on its arguments.
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("unknown panic");
        Err(anyhow!("{name} thread panicked: {message}"))
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use kvm_ioctls::{Kvm, VmFd};

    use super::{attach_devices, join_thread};
    use crate::virtio::device::VirtioDevice;
    use crate::virtio::notify::tests::pending_interrupts;
    use crate::virtio::slot::{self, Slot};
    use crate::virtio::transport::tests::{MockDevice, memory};
    use crate::virtio::transport::{self};

    /// A VM, with or without an interrupt controller. Returns `None`, so
    /// that the test can skip, when `/dev/kvm` is not accessible.
    fn vm(irq_chip: bool) -> Option<VmFd> {
        let Ok(kvm) = Kvm::new() else {
            eprintln!("skipping attach test: /dev/kvm not accessible");
            return None;
        };
        let vm = kvm.create_vm().unwrap();
        if irq_chip {
            vm.create_irq_chip().unwrap();
        }
        Some(vm)
    }

    fn mock(device_type: u32) -> Box<dyn VirtioDevice> {
        Box::new(MockDevice::new(device_type, 0))
    }

    #[test]
    fn no_devices_asks_nothing_of_kvm() {
        // No interrupt controller: binding an interrupt would fail.
        let Some(vm) = vm(false) else {
            return;
        };
        let (bus, queue_notifiers) = attach_devices(&vm, &memory(), Vec::new()).unwrap();
        assert!(bus.find(Slot::new(0).unwrap().base, 4).is_none());
        assert_eq!(queue_notifiers.len(), 0);
    }

    #[test]
    fn a_device_cannot_be_attached_without_an_interrupt_controller() {
        let Some(vm) = vm(false) else {
            return;
        };
        let Err(error) = attach_devices(&vm, &memory(), vec![mock(2)]) else {
            panic!("attaching a device succeeded");
        };
        assert!(
            format!("{error:#}").contains("virtio device 0"),
            "{error:#}"
        );
    }

    #[test]
    fn each_device_gets_the_slot_its_kernel_parameter_names() {
        let Some(vm) = vm(true) else {
            return;
        };
        let devices = vec![mock(2), mock(1)];
        let cmdline = slot::cmdline(devices.len(), "quiet").unwrap();
        let (bus, queue_notifiers) = attach_devices(&vm, &memory(), devices).unwrap();
        assert_eq!(queue_notifiers.len(), 2);

        for (index, device_type) in [(0, 2_u8), (1, 1)] {
            let slot = Slot::new(index).unwrap();
            // The address the kernel is told is where the device answers.
            let parameter = format!("virtio_mmio.device=0x1000@{:#x}:{}", slot.base, slot.gsi);
            assert!(cmdline.contains(&parameter), "{cmdline}");
            let mut device_id = [0xFF_u8; 4];
            bus.read(slot.base + 0x008, &mut device_id);
            assert_eq!(device_id, [device_type, 0, 0, 0]);

            // And the interrupt it is told is the one the device raises.
            let (transport, _) = bus.find(slot.base, 4).unwrap();
            let interrupt = transport::lock(transport).interrupt().clone();
            interrupt.signal_used_buffer().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while pending_interrupts(&vm) & (1 << slot.gsi) == 0 {
                assert!(
                    Instant::now() < deadline,
                    "interrupt {} not raised",
                    slot.gsi
                );
                thread::sleep(Duration::from_millis(1));
            }
        }
        // Nothing past the second slot.
        assert!(bus.find(Slot::new(2).unwrap().base, 4).is_none());
        // The transports are shared with the event loop's subscribers.
        let (transport, _) = bus.find(Slot::new(0).unwrap().base, 4).unwrap();
        assert_eq!(Arc::strong_count(transport), 2);
    }

    #[test]
    fn a_thread_panic_becomes_an_error() {
        for (handle, expected) in [
            (thread::spawn(|| panic!("plain")), "plain"),
            (thread::spawn(|| panic!("code {}", 7)), "code 7"),
        ] {
            let error = join_thread(handle, "vCPU").unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("vCPU thread panicked: {expected}")
            );
        }
    }

    #[test]
    fn a_thread_result_passes_through() {
        join_thread(thread::spawn(|| Ok(())), "vCPU").unwrap();
        let error = join_thread(thread::spawn(|| anyhow::bail!("boom")), "vCPU").unwrap_err();
        assert_eq!(error.to_string(), "boom");
    }
}
