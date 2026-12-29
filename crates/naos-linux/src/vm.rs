// vm.rs
//
// One virtual machine: `Vm` is a VM that has been set up and not started,
// and `RunningVm` is one whose threads are running.
//
// Initialization follows a strict order dictated by KVM's API constraints.
// Each step is annotated with why it happens where it does.
//
// A running VM is a vCPU thread and an event-loop thread. Whoever holds the
// `RunningVm` learns that the guest has stopped by itself from two eventfds
// (`reset_event` and `guest_exit_event`), can pause it and let it go on, and
// ends it with `join`. What the process does about any of that is not
// decided here: see `control.rs`.

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};
use kvm_bindings::kvm_clock_data;
use kvm_ioctls::{Kvm, VcpuFd, VmFd};
use vm_memory::{Address, GuestMemoryMmap};
use vmm_sys_util::eventfd::EventFd;

use crate::config::{self, VmConfig};
use crate::event_loop::{LoopControl, Subscriber};
use crate::mmio::MmioBus;
use crate::serial::SerialDevice;
use crate::stdin::StdinSubscriber;
use crate::vcpu::{EndEvents, Ended, Gate, VcpuThread};
use crate::virtio::device::VirtioDevice;
use crate::virtio::notify::QueueNotifier;
use crate::virtio::slot::{self, SLOT_SIZE, Slot};
use crate::virtio::transport::MmioTransport;
use crate::{boot, event_loop, kernel, memory, serial, vcpu};

/// Index of the first and only vCPU.
const VCPU_INDEX: u8 = 0;

/// A virtual machine that is set up and has not started: everything one
/// owns.
///
/// Teardown order matters: the `VcpuFd` goes first, then the `VmFd`, then the
/// guest memory that KVM maps into the VM. Rust drops struct fields in
/// declaration order (first declared, first dropped), so they are declared in
/// that order. `start` moves them to a `RunningVm`, which keeps the same
/// order.
pub struct Vm {
    // The vCPU fd. Moves to the vCPU thread in `start`.
    vcpu: VcpuFd,

    // The serial device. The vCPU thread handles the guest's port accesses
    // and the event-loop thread adds input from stdin.
    serial: Arc<Mutex<SerialDevice>>,
    // Whether the console is the terminal. If it is not, stdin is left
    // alone.
    console_is_stdio: bool,
    // Routes the guest's MMIO accesses to the virtio devices. Moves to the
    // vCPU thread.
    mmio_bus: MmioBus,
    // Serve the virtio devices' queues. Move to the event-loop thread.
    queue_notifiers: Vec<Subscriber>,
    // The devices, for a pause.
    transports: Vec<Arc<Mutex<MmioTransport>>>,

    // The VM fd. Must outlive the vCPU.
    fd: VmFd,

    // Guest memory. Must outlive the VM fd (KVM references it). Shared with the
    // vCPU thread, and later with device backends.
    guest_mem: Arc<GuestMemoryMmap>,

    // The Kvm handle holds the /dev/kvm fd. Not used after init.
    kvm: Kvm,
}

impl Vm {
    /// Create and fully initialize the VM.
    ///
    /// `config` is the VM's definition. `devices` are the guest's virtio
    /// devices, which the caller makes from the same definition (see
    /// `VmConfig::devices`). Each gets the next free slot (see
    /// `virtio/slot.rs`), and a kernel parameter that announces it is added
    /// in front of the definition's command line.
    ///
    /// After this returns, the vCPU is configured and ready to run.
    /// Call `self.start()` to start executing guest code.
    pub fn new(config: &VmConfig, devices: Vec<Box<dyn VirtioDevice>>) -> Result<Self> {
        let mem_mib = config.memory_mib;
        let mem_bytes = mem_mib * 1024 * 1024;
        // Checked first, so that too many devices fails before anything is
        // set up. With no devices this is the definition's command line
        // unchanged.
        let cmdline = &slot::cmdline(devices.len(), &config.cmdline())?;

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
        let kernel = kernel::load(&guest_mem, &config.kernel)?;

        // --- Step 6b: Load the initramfs, if there is one ---
        // Copied to the top of guest RAM, away from the kernel. The kernel
        // finds it through boot_params (step 7) and unpacks it as its first
        // root filesystem.
        let initramfs = config
            .initramfs
            .as_deref()
            .map(|path| kernel::load_initramfs(&guest_mem, path, kernel.end, mem_bytes))
            .transpose()?;

        // --- Step 7: Write boot parameters and command line ---
        boot::write_cmdline(&guest_mem, cmdline)?;
        boot::write_boot_params(&guest_mem, cmdline, mem_bytes, initramfs)?;

        // --- Step 8: Create the serial device ---
        let serial_dev = serial::create(config::open_console(&config.console)?)
            .context("Failed to create serial device")?;
        serial::register_irq(&vm, &serial_dev)?;

        // --- Step 8b: Create the virtio devices ---
        // After the IRQ chip, which their interrupts need, and after guest
        // memory, which they read requests from.
        let (mmio_bus, queue_notifiers, transports) = attach_devices(&vm, &guest_mem, devices)?;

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
            console_is_stdio: config.console.is_stdio(),
            mmio_bus,
            queue_notifiers,
            transports,
            fd: vm,
            guest_mem,
            kvm,
        })
    }

    /// Have KVM report the guest's breakpoints to naos, which does not
    /// handle them: a guest that executes `int3` then fails its vCPU
    /// thread. For tests of what a failed VM leads to.
    #[cfg(test)]
    pub(crate) fn fail_on_a_breakpoint(&self) {
        use kvm_bindings::{KVM_GUESTDBG_ENABLE, KVM_GUESTDBG_USE_SW_BP, kvm_guest_debug};
        self.vcpu
            .set_guest_debug(&kvm_guest_debug {
                control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_SW_BP,
                ..Default::default()
            })
            .expect("KVM refused guest debugging");
    }

    /// Start the guest.
    ///
    /// The guest runs on the vCPU thread. The event-loop thread serves the
    /// virtio devices' queues and, when the console is the terminal, forwards
    /// stdin to the guest's serial port. Ctrl-a x there writes `quit`: it is
    /// the person at the terminal asking to leave.
    ///
    /// Takes `self` because the vCPU moves away for good: a VM runs once.
    pub fn start(self, quit: &EventFd) -> Result<RunningVm> {
        let mut subscribers = self.queue_notifiers;
        // With the console in a file the guest gets no input.
        if self.console_is_stdio {
            let stdin: Subscriber = Arc::new(Mutex::new(
                StdinSubscriber::new(
                    libc::STDIN_FILENO,
                    Arc::clone(&self.serial),
                    quit.try_clone()
                        .context("Failed to clone the quit eventfd")?,
                )
                .context("Failed to set up serial input")?,
            ));
            subscribers.push(stdin);
        }

        let events = EndEvents::new()?;
        let stop_loop = event_loop::exit_event()?;
        let loop_control = LoopControl::new()?;
        let event_loop = event_loop::spawn(
            stop_loop
                .try_clone()
                .context("Failed to clone the event loop's stop eventfd")?,
            subscribers,
            Arc::clone(&loop_control),
            events
                .guest_exit
                .try_clone()
                .context("Failed to clone the guest-exit eventfd")?,
        )?;

        // From here on the threads are joined when this is dropped, on an
        // error below too: the VM fd must not drop while a vCPU runs.
        let mut running = RunningVm {
            vcpus: Vec::new(),
            gate: Arc::new(Gate::default()),
            event_loop: Some(event_loop),
            stop_loop,
            loop_control,
            transports: self.transports,
            saved_clock: None,
            events,
            vm: self.fd,
            _guest_mem: Arc::clone(&self.guest_mem),
            _kvm: self.kvm,
        };
        let vcpu = vcpu::spawn(
            self.vcpu,
            self.serial,
            self.mmio_bus,
            self.guest_mem,
            running.events.try_clone()?,
            Arc::clone(&running.gate),
        )?;
        running.vcpus.push(vcpu);
        Ok(running)
    }
}

/// A virtual machine whose threads are running.
///
/// Dropping it stops the guest and joins the threads. `join` does the same
/// and says how the guest ended.
///
/// Either is the whole teardown: nothing a VM took outlives this. What the
/// threads own goes as they end (the vCPU descriptor, the halt-check timer,
/// the event loop's epoll descriptor, the eventfds registered with KVM),
/// and the devices, with the tap, the disk and its `io_uring`, go with the
/// last holder of their transport, which is the list here. A process can
/// then build another VM, and `tests/rebuild_e2e.rs` checks that twenty of
/// them leave it no bigger.
///
/// The fields drop in declaration order, after `Drop` has joined the
/// threads: the VM fd, then the guest's memory, then the KVM handle.
pub struct RunningVm {
    // One thread for each vCPU. There is one vCPU today. Everything below
    // that acts on vCPU threads acts on all of them, so that more of them
    // change this list and nothing else.
    vcpus: Vec<VcpuThread>,
    // Stops and pauses the vCPU threads.
    gate: Arc<Gate>,
    // The event-loop thread, which serves every device. `None` once joined.
    event_loop: Option<JoinHandle<Result<()>>>,
    // Ends the event loop.
    stop_loop: EventFd,
    // Pauses the event loop.
    loop_control: Arc<LoopControl>,
    // The devices, to have them finish their work for a pause.
    transports: Vec<Arc<Mutex<MmioTransport>>>,
    // The guest's clock as it was when the guest was paused, for as long
    // as it is paused.
    saved_clock: Option<kvm_clock_data>,
    // Written by the threads when the guest stops by itself.
    events: EndEvents,

    // The VM fd. Must outlive the vCPUs, which are joined before it drops.
    vm: VmFd,
    // Guest memory. Must outlive the VM fd (KVM references it).
    _guest_mem: Arc<GuestMemoryMmap>,
    // The Kvm handle holds the /dev/kvm fd.
    _kvm: Kvm,
}

impl RunningVm {
    /// Becomes readable when the guest has asked the platform to reset.
    pub fn reset_event(&self) -> &EventFd {
        &self.events.reset
    }

    /// Becomes readable when the guest is gone for any other reason that
    /// the host did not ask for: it halted for good, or a thread failed.
    /// `join` says which.
    pub fn guest_exit_event(&self) -> &EventFd {
        &self.events.guest_exit
    }

    /// Stop the guest where it is, and return when it has stopped: nothing
    /// runs guest code, nothing serves a device, and nothing is written to
    /// the guest's memory until `resume`.
    ///
    /// This function and `resume` are the only places that know the order,
    /// which is over kinds of thread and not over particular ones:
    ///
    /// 1. Every vCPU. Until they have all stopped the guest can still ask
    ///    its devices for things, and its clock is still being read.
    /// 2. The guest's clock, saved. From here on the guest must not see
    ///    time pass, so it is read as soon as nothing can read it.
    /// 3. Every device thread, and then every device: what the host was
    ///    still doing for the guest is finished, and nothing new is taken
    ///    up. A frame that arrives meanwhile waits in the tap.
    ///
    /// Fails, leaving the guest running, if the guest has stopped.
    pub fn pause(&mut self) -> Result<()> {
        if self.saved_clock.is_some() {
            return Ok(());
        }
        self.gate.pause(&self.vcpus)?;

        let mut clock = match self.vm.get_clock() {
            Ok(clock) => clock,
            Err(error) => {
                self.gate.resume();
                return Err(error).context("Failed to read the guest's clock");
            }
        };
        // Written back as it is: with a flag that says the host's time of
        // day goes with it, KVM would add the time the pause took.
        clock.flags = 0;
        self.saved_clock = Some(clock);

        self.loop_control.pause();
        for transport in &self.transports {
            crate::virtio::transport::lock(transport).quiesce();
        }
        Ok(())
    }

    /// Let a paused guest go on, in the reverse order: its clock is put
    /// back to where it stopped, then the devices are served again, then
    /// the vCPUs run. Does nothing to a guest that is not paused.
    pub fn resume(&mut self) -> Result<()> {
        let Some(clock) = self.saved_clock else {
            return Ok(());
        };
        self.vm
            .set_clock(&clock)
            .context("Failed to restore the guest's clock")?;
        self.saved_clock = None;
        self.loop_control.resume();
        self.gate.resume();
        Ok(())
    }

    /// Stop the guest, whatever it is doing and whether or not it is
    /// paused, wait for its threads, and say how it ended.
    pub fn join(mut self) -> Result<Ended> {
        self.stop_threads()
    }

    /// Stop and join every thread. Safe to call twice: the second call
    /// finds nothing to join.
    fn stop_threads(&mut self) -> Result<Ended> {
        // A paused event loop would not see that it is to stop.
        self.loop_control.resume();
        let vcpus = std::mem::take(&mut self.vcpus);
        match self.event_loop.take() {
            Some(event_loop) => supervise(vcpus, &self.gate, event_loop, &self.stop_loop),
            None => Ok(Ended::Stopped),
        }
    }
}

impl Drop for RunningVm {
    fn drop(&mut self) {
        // The VM fd must not close while a vCPU runs.
        let _ = self.stop_threads();
    }
}

/// What `attach_devices` makes: the bus, a subscriber for each device, and
/// the devices.
type Attached = (MmioBus, Vec<Subscriber>, Vec<Arc<Mutex<MmioTransport>>>);

/// Give each device a slot and connect it to the VM.
///
/// Returns the bus that routes the guest's register accesses to the devices,
/// one event-loop subscriber per device, which serves its queues, and the
/// devices themselves. With no devices all three are empty, and nothing is
/// asked of KVM.
///
/// The VM must already have its in-kernel interrupt controller.
fn attach_devices(
    vm: &VmFd,
    guest_mem: &Arc<GuestMemoryMmap>,
    devices: Vec<Box<dyn VirtioDevice>>,
) -> Result<Attached> {
    let mut bus = MmioBus::default();
    let mut queue_notifiers: Vec<Subscriber> = Vec::with_capacity(devices.len());
    let mut transports = Vec::with_capacity(devices.len());
    for (index, device) in devices.into_iter().enumerate() {
        let slot = Slot::new(index).context("Too many virtio devices")?;
        let transport = MmioTransport::new(device, Arc::clone(guest_mem))?;
        let transport = Arc::new(Mutex::new(transport));
        let notifier = QueueNotifier::register(vm, Arc::clone(&transport), slot.base, slot.gsi)
            .with_context(|| format!("Failed to connect virtio device {index} to KVM"))?;
        bus.insert(slot.base, SLOT_SIZE, Arc::clone(&transport))?;
        queue_notifiers.push(Arc::new(Mutex::new(notifier)));
        transports.push(transport);
    }
    Ok((bus, queue_notifiers, transports))
}

/// Stop and wait for every thread of a VM, and say how the guest ended.
///
/// The vCPUs first: once they are joined nothing runs guest code, and the
/// event loop, which serves what the guest asks for, can go. Each vCPU is
/// told to stop, which does nothing to one that has ended by itself and
/// interrupts one that is running or paused. Only this function signals a
/// vCPU thread to stop, and only before joining it: a thread's id is not
/// valid after the join.
///
/// The guest's result comes first: it is the one a user can act on. If a
/// vCPU says the host stopped it, that is the answer only when nothing else
/// went wrong.
pub fn supervise(
    vcpus: Vec<VcpuThread>,
    gate: &Gate,
    event_loop: JoinHandle<Result<()>>,
    stop_loop: &EventFd,
) -> Result<Ended> {
    let mut ended = Ok(Ended::Stopped);
    for handle in vcpus {
        vcpu::stop(&handle, gate);
        let result = join_thread(handle, "vCPU");
        // The first vCPU that did not simply stop when asked says how the
        // guest ended.
        if matches!(ended, Ok(Ended::Stopped)) {
            ended = result;
        }
    }
    // The write fails only if the counter is at its maximum, and then the
    // loop is being stopped anyway.
    let _ = stop_loop.write(1);
    let loop_result = join_thread(event_loop, "event-loop");
    ended.and_then(|ended| loop_result.map(|()| ended))
}

/// Wait for a thread and return its result.
///
/// A panic on that thread becomes an error here, so the caller can still clean
/// up and exit non-zero.
pub fn join_thread<T>(handle: JoinHandle<Result<T>>, name: &str) -> Result<T> {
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
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use kvm_bindings::kvm_dtable;
    use kvm_ioctls::{Kvm, VmFd};
    use virtio_bindings::virtio_mmio as reg;
    use vm_memory::{Bytes, GuestAddress};

    use super::{attach_devices, join_thread};
    use crate::event_loop::{self, exit_event};
    use crate::vcpu::{EndEvents, Gate};
    use crate::virtio::device::VirtioDevice;
    use crate::virtio::notify::tests::pending_interrupts;
    use crate::virtio::slot::{self, Slot};
    use crate::virtio::test_device::TestDevice;
    use crate::virtio::test_device::tests::{ANSWER_ADDR, add_request, bring_up, queue, used};
    use crate::virtio::transport::tests::{MockDevice, memory};
    use crate::virtio::transport::{self};
    use crate::{boot, memory as guest_memory, vcpu};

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
        let (bus, queue_notifiers, transports) =
            attach_devices(&vm, &memory(), Vec::new()).unwrap();
        assert!(transports.is_empty());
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
        let (bus, queue_notifiers, transports) = attach_devices(&vm, &memory(), devices).unwrap();
        assert_eq!(transports.len(), queue_notifiers.len());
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
        // Each transport is shared by the bus, the event loop's subscriber,
        // and the list a pause goes through.
        let (transport, _) = bus.find(Slot::new(0).unwrap().base, 4).unwrap();
        assert_eq!(Arc::strong_count(transport), 3);
    }

    #[test]
    fn a_thread_panic_becomes_an_error() {
        for (handle, expected) in [
            (thread::spawn(|| panic!("plain")), "plain"),
            (thread::spawn(|| panic!("code {}", 7)), "code 7"),
        ] {
            let error = join_thread::<()>(handle, "vCPU").unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("vCPU thread panicked: {expected}")
            );
        }
    }

    #[test]
    fn a_thread_result_passes_through() {
        join_thread(thread::spawn(|| Ok(())), "vCPU").unwrap();
        let error = join_thread::<()>(thread::spawn(|| anyhow::bail!("boom")), "vCPU").unwrap_err();
        assert_eq!(error.to_string(), "boom");
    }

    /// Where the interrupt test's guest keeps its things, all in its 2 MiB
    /// of RAM and clear of what `boot.rs` writes below 1 MiB.
    const CODE_ADDR: u64 = 0x10_0000;
    const IDT_ADDR: u64 = 0x1A_0000;
    const MARKER_ADDR: u64 = 0x1B_0000;
    const STACK_TOP: u64 = 0x1F_0000;
    /// A free page for one more page table.
    const EXTRA_PD_ADDR: u64 = 0x6000;
    /// The guest programs its interrupt controller to deliver line N as
    /// vector 0x20 + N, as every PC operating system does.
    const VECTOR_BASE: u8 = 0x20;

    /// A guest that plays the last part of a driver: it kicks queue 0 of the
    /// device at `base`, waits, and when the interrupt arrives stores the
    /// device's `InterruptStatus` at `MARKER_ADDR` and resets, which ends the
    /// run. Returns the code and the offset of the interrupt handler in it.
    ///
    /// Without the interrupt the guest waits forever: nothing else leads to
    /// the handler.
    fn kick_and_wait_guest(base: u64) -> (Vec<u8>, u64) {
        let notify = base + u64::from(reg::VIRTIO_MMIO_QUEUE_NOTIFY);
        let interrupt_status = base + u64::from(reg::VIRTIO_MMIO_INTERRUPT_STATUS);
        let mut code = Vec::new();
        // Program the first 8259: (port, value) pairs, each written with
        // `mov al, value; out port, al`.
        for (port, value) in [
            (0x20, 0x11),        // start initialising
            (0x21, VECTOR_BASE), // line N is vector VECTOR_BASE + N
            (0x21, 0x04),        // the second 8259 hangs off line 2
            (0x21, 0x01),        // 8086 mode
            (0x21, 0x00),        // no line masked
        ] {
            code.extend([0xB0, value, 0xE6, port]);
        }
        code.extend([0xB8, 0, 0, 0, 0]); // mov eax, 0: queue 0
        code.push(0xA3); // mov [notify], eax
        code.extend(notify.to_le_bytes());
        code.push(0xFB); // sti
        code.extend([0xF4, 0xEB, 0xFD]); // hlt, and back to it if woken

        let handler = u64::try_from(code.len()).unwrap();
        code.push(0xA1); // mov eax, [interrupt_status]
        code.extend(interrupt_status.to_le_bytes());
        code.push(0xA3); // mov [marker], eax
        code.extend(MARKER_ADDR.to_le_bytes());
        code.extend([0xB0, 0xFE, 0xE6, 0x64]); // keyboard-controller reset
        code.push(0xF4); // hlt
        (code, handler)
    }

    // The whole path with a guest on the other end: the guest's write to
    // QueueNotify, KVM's eventfd, the event loop, the device serving the
    // queue, the device's eventfd, KVM's interrupt controller, and the
    // guest's interrupt handler. The host sets the device up and queues the
    // request, which are plain register and memory writes covered elsewhere.
    #[test]
    fn a_guest_kick_is_served_and_the_interrupt_reaches_the_guest() {
        let Ok(kvm) = Kvm::new() else {
            eprintln!("skipping interrupt test: /dev/kvm not accessible");
            return;
        };
        let vm = kvm.create_vm().unwrap();
        vm.set_tss_address(0xFFFB_D000).unwrap();
        vm.create_irq_chip().unwrap();
        let mem = Arc::new(guest_memory::build(2).unwrap());
        guest_memory::register(&vm, &mem).unwrap();

        let device: Box<dyn VirtioDevice> = Box::new(TestDevice::default());
        let (bus, queue_notifiers, _transports) = attach_devices(&vm, &mem, vec![device]).unwrap();
        let slot = Slot::new(0).unwrap();

        // The driver's part, done from the host: bring the device up and
        // put one request on its queue.
        let vq = queue(&mem);
        bring_up(
            |offset, value| bus.write(slot.base + u64::from(offset), &value.to_le_bytes()),
            &vq,
        );
        add_request(&mem, &vq, b"ping", 16);

        let (code, handler) = kick_and_wait_guest(slot.base);
        mem.write_slice(&code, GuestAddress(CODE_ADDR)).unwrap();
        let vcpu = vm.create_vcpu(0).unwrap();
        boot::set_cpuid(&kvm, &vcpu, 0).unwrap();
        boot::configure(&vcpu, &mem, CODE_ADDR).unwrap();

        // `boot::configure` maps the first GiB. Map the 2 MiB that hold the
        // device's registers too: entry 3 of the PDPT covers 3 to 4 GiB.
        let pdpt_entry = GuestAddress(0x2000 + 3 * 8);
        mem.write_obj(EXTRA_PD_ADDR | 0x3, pdpt_entry).unwrap();
        let pd_index = (slot.base - 0xC000_0000) / 0x20_0000;
        let pd_entry = GuestAddress(EXTRA_PD_ADDR + pd_index * 8);
        let two_mib_page = slot.base & !0x1F_FFFF;
        mem.write_obj(two_mib_page | 0x83, pd_entry).unwrap();

        // An interrupt table with one entry, for the device's line: a 64-bit
        // interrupt gate (type 0x8E) into the code segment (selector 8).
        let vector = u64::from(VECTOR_BASE) + u64::from(slot.gsi);
        let target = CODE_ADDR + handler;
        let gate_low = (target & 0xFFFF) | (0x08 << 16) | (0x8E << 40) | ((target >> 16) << 48);
        let gate = IDT_ADDR + vector * 16;
        mem.write_obj(gate_low, GuestAddress(gate)).unwrap();
        mem.write_obj(target >> 32, GuestAddress(gate + 8)).unwrap();
        let mut sregs = vcpu.get_sregs().unwrap();
        sregs.idt = kvm_dtable {
            base: IDT_ADDR,
            limit: u16::try_from((vector + 1) * 16 - 1).unwrap(),
            padding: [0; 3],
        };
        vcpu.set_sregs(&sregs).unwrap();
        // The CPU pushes the interrupted state onto the stack.
        let mut regs = vcpu.get_regs().unwrap();
        regs.rsp = STACK_TOP;
        vcpu.set_regs(&regs).unwrap();

        // Run it the way `Vm::start` does, without the terminal.
        let exit_evt = exit_event().unwrap();
        let event_loop =
            event_loop::spawn_alone(exit_evt.try_clone().unwrap(), queue_notifiers).unwrap();
        let gate = Arc::new(Gate::default());
        let serial = Arc::new(Mutex::new(
            crate::serial::create(Box::new(std::io::stdout())).unwrap(),
        ));
        let guest = vcpu::spawn(
            vcpu,
            serial,
            bus,
            Arc::clone(&mem),
            EndEvents::new().unwrap(),
            Arc::clone(&gate),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !guest.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        let timed_out = !guest.is_finished();
        vcpu::stop(&guest, &gate);
        let guest_result = join_thread(guest, "vCPU");
        exit_evt.write(1).unwrap();
        join_thread(event_loop, "event-loop").unwrap();
        assert!(!timed_out, "the guest never took the interrupt");
        guest_result.unwrap();

        // The handler ran, and read "a request was returned" from the device.
        let marker: u32 = mem.read_obj(GuestAddress(MARKER_ADDR)).unwrap();
        assert_eq!(marker, reg::VIRTIO_MMIO_INT_VRING);
        // And the request was: four bytes, the input.
        assert_eq!(used(&vq, 0), (0, 4));
        let mut answer = [0_u8; 4];
        mem.read_slice(&mut answer, GuestAddress(ANSWER_ADDR))
            .unwrap();
        assert_eq!(&answer, b"ping");
    }
}
