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
    // Routes the guest's MMIO accesses to devices. Empty until a virtio
    // device exists. Moves to the vCPU thread.
    mmio_bus: MmioBus,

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
    /// After this returns, the vCPU is configured and ready to run.
    /// Call `self.run()` to start executing guest code.
    pub fn new(
        kernel_path: &Path,
        initramfs_path: Option<&Path>,
        mem_mib: u64,
        cmdline: &str,
    ) -> Result<Self> {
        let mem_bytes = mem_mib * 1024 * 1024;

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
        // area that won't conflict with guest RAM (our RAM ends at 256 MiB).
        // On AMD (SVM), this ioctl is a no-op but doesn't error.
        //
        // KVM API docs: KVM_SET_TSS_ADDR, section 4.4.
        vm.set_tss_address(0xFFFB_D000)
            .context("Failed to set TSS address")?;

        // --- Step 4: Create in-kernel IRQ chip ---
        // Sets up the emulated PIC (8259) and IOAPIC inside KVM.
        // Not strictly needed for the MVP (no devices raise interrupts),
        // but creating it now costs nothing and some kernel configurations
        // probe for it during early boot.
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
            mmio_bus: MmioBus::default(),
            _vm: vm,
            guest_mem,
            _kvm: kvm,
        })
    }

    /// Run the VM until the guest halts or an error occurs.
    ///
    /// The guest runs on the vCPU thread. The event-loop thread forwards stdin
    /// to the guest's serial port, and stops the VM on Ctrl-a x. The calling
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

        // Raw mode before anything reads stdin, and restored when this
        // function returns, by which time both threads have been joined.
        let _raw_term = RawTermGuard::new(libc::STDIN_FILENO)
            .context("Failed to put the terminal into raw mode")?;

        let event_loop = event_loop::spawn(
            exit_evt
                .try_clone()
                .context("Failed to clone the exit eventfd")?,
            vec![stdin],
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
    use std::thread;

    use super::join_thread;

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
