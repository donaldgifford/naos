// vcpu.rs
//
// The vCPU run loop: the core of the VMM.
//
// `run` runs the vCPU in a loop, dispatching vmexits to the appropriate
// handler. It ends when the guest halts or when we encounter an unexpected
// exit reason, or when the host asks it to stop. `spawn` puts that loop on its
// own thread.
//
// KVM_RUN blocks, so the loop has a thread to itself. Serial output is still
// handled inline on that thread: it is a synchronous write to stdout. Anything
// that has to wait for host I/O belongs on the event-loop thread, and that
// includes serial input. The two threads share the serial device, so each
// guest access to a serial port takes its lock.
//
// Stopping a running vCPU from the host
// -------------------------------------
// The guest may sit inside KVM_RUN indefinitely, so the host needs a way to
// pull it out. `stop` does it in two steps, in this order:
//
//   1. Set the shared stop flag.
//   2. Send KICK_SIGNAL to the vCPU thread.
//
// The signal handler runs on the vCPU thread and sets `immediate_exit` in that
// vCPU's `kvm_run` page, which makes KVM_RUN return EINTR: at once if the
// guest is running, or on entry if the signal arrived first. The loop checks
// the stop flag before every KVM_RUN, so wherever the signal lands, the loop
// sees the flag before it can block again. One signal is always enough.
//
// The handler finds the page through a thread-local pointer, because no other
// thread can reach the `VcpuFd`. See DESIGN-0001 section 5.
//
// Noticing a guest that has halted for good
// -----------------------------------------
// A guest with no way to power off ends `poweroff` and `halt` the same way:
// it disables interrupts and executes HLT. Nothing can wake a CPU in that
// state, so the guest is done. But KVM handles HLT itself when the interrupt
// controller is in the kernel, as it is here, and KVM_RUN never returns to
// say so. naos would wait forever.
//
// So the vCPU thread kicks itself once a second with a timer (`HaltCheck`),
// using the same signal as `stop`. Each time KVM_RUN returns for a kick that
// was not a stop request, the loop asks KVM whether the vCPU is halted with
// interrupts off, and ends if it is. An idle guest is halted too, many times
// a second, but with interrupts on, waiting for the next one.
//
// What this does not catch is a guest that has panicked: Linux then spins
// with interrupts on, which looks like any busy guest. `panic=1` on the
// kernel command line turns a panic into a reset, which does end the VM.

use std::cell::Cell;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, bail, ensure};
use kvm_bindings::{KVM_MP_STATE_HALTED, kvm_run};
use kvm_ioctls::VcpuFd;
use libc::{c_int, c_void, siginfo_t};
use vm_memory::GuestMemoryMmap;
use vmm_sys_util::signal::{Killable, register_signal_handler};

use crate::event_loop::ExitNotifier;
use crate::mmio::MmioBus;
use crate::serial::{self, SerialDevice};

/// The signal that pulls a vCPU thread out of `KVM_RUN`.
const KICK_SIGNAL: c_int = libc::SIGUSR1;

thread_local! {
    /// This thread's `kvm_run` page while it runs a vCPU, null otherwise.
    ///
    /// Const-initialized and without a destructor, so reading it is a plain
    /// thread-local load. That is what makes it usable from a signal handler.
    static KVM_RUN: Cell<*mut kvm_run> = const { Cell::new(ptr::null_mut()) };
}

/// Handler for `KICK_SIGNAL`: make this thread's next `KVM_RUN` return.
///
/// Does nothing on a thread that is not running a vCPU.
extern "C" fn handle_kick(_num: c_int, _info: *mut siginfo_t, _unused: *mut c_void) {
    let run = KVM_RUN.get();
    if !run.is_null() {
        // SAFETY: A non-null pointer was stored by `KickTarget::register` on
        // this same thread and points into the `kvm_run` page of a `VcpuFd`
        // that is still alive: `KickTarget` resets the pointer to null before
        // that `VcpuFd` can drop. The write goes through a raw pointer to one
        // byte-sized field and creates no reference. KVM documents
        // `immediate_exit` as a field for signal handlers to set, and reads
        // it on every entry to `KVM_RUN`.
        unsafe { (&raw mut (*run).immediate_exit).write_volatile(1) };
    }
}

/// Marks the current thread as the one running `vcpu`, until dropped.
///
/// While this exists, `KICK_SIGNAL` delivered to this thread interrupts the
/// vCPU. It must be dropped before the `VcpuFd` is.
struct KickTarget;

impl KickTarget {
    fn register(vcpu: &mut VcpuFd) -> Self {
        KVM_RUN.set(ptr::from_mut(vcpu.get_kvm_run()));
        Self
    }
}

impl Drop for KickTarget {
    fn drop(&mut self) {
        KVM_RUN.set(ptr::null_mut());
    }
}

/// How often the vCPU thread checks whether the guest has halted for good:
/// the longest that naos outlives such a guest.
const HALT_CHECK_SECS: libc::time_t = 1;

/// `SIGEV_THREAD_ID` from `<signal.h>`: deliver a timer's signal to one
/// thread. The `libc` crate has it for some C libraries only. The value is
/// the kernel's, so it is the same for all of them.
const SIGEV_THREAD_ID: c_int = 4;

/// The interrupt-enable flag in RFLAGS.
const RFLAGS_IF: u64 = 1 << 9;

/// A timer that sends `KICK_SIGNAL` to the thread that created it, once
/// every `HALT_CHECK_SECS`, until dropped.
struct HaltCheck {
    timer: libc::timer_t,
}

impl HaltCheck {
    /// Start kicking the calling thread.
    fn start() -> Result<Self> {
        // SAFETY: `sigevent` is plain data, for which all zeros is a valid
        // value.
        let mut event: libc::sigevent = unsafe { std::mem::zeroed() };
        event.sigev_notify = SIGEV_THREAD_ID;
        event.sigev_signo = KICK_SIGNAL;
        // SAFETY: `gettid` takes no arguments and cannot fail.
        event.sigev_notify_thread_id = unsafe { libc::gettid() };

        let mut timer: libc::timer_t = ptr::null_mut();
        // SAFETY: both pointers are to locals of the types `timer_create`
        // reads and writes, and it keeps neither after it returns.
        let created =
            unsafe { libc::timer_create(libc::CLOCK_MONOTONIC, &raw mut event, &raw mut timer) };
        ensure!(
            created == 0,
            "Failed to create the halt-check timer: {}",
            std::io::Error::last_os_error()
        );
        // From here on, dropping this deletes the timer.
        let check = Self { timer };

        let period = libc::timespec {
            tv_sec: HALT_CHECK_SECS,
            tv_nsec: 0,
        };
        let schedule = libc::itimerspec {
            it_interval: period,
            it_value: period,
        };
        // SAFETY: `timer` came from `timer_create` above and has not been
        // deleted. The schedule is read during the call only, and a null
        // old-value pointer is allowed.
        let armed =
            unsafe { libc::timer_settime(check.timer, 0, &raw const schedule, ptr::null_mut()) };
        ensure!(
            armed == 0,
            "Failed to start the halt-check timer: {}",
            std::io::Error::last_os_error()
        );
        Ok(check)
    }
}

impl Drop for HaltCheck {
    fn drop(&mut self) {
        // SAFETY: `timer` came from `timer_create` and is deleted only
        // here, once. A signal it has already sent may still arrive, which
        // the handler ignores once the thread no longer runs a vCPU.
        unsafe { libc::timer_delete(self.timer) };
    }
}

/// Whether the guest has halted with interrupts disabled, which no
/// interrupt can end.
///
/// A non-maskable interrupt could, and nothing here ever sends one.
fn halted_for_good(vcpu: &VcpuFd) -> Result<bool> {
    let state = vcpu
        .get_mp_state()
        .context("Failed to read the vCPU's run state")?;
    if state.mp_state != KVM_MP_STATE_HALTED {
        return Ok(false);
    }
    let regs = vcpu
        .get_regs()
        .context("Failed to read the vCPU's registers")?;
    Ok(regs.rflags & RFLAGS_IF == 0)
}

/// Ask the vCPU thread to stop, whatever the guest is doing.
///
/// Safe to call more than once, and on a thread that has already ended. Must
/// not be called after the thread has been joined, which the borrow of
/// `handle` enforces.
pub fn stop(handle: &JoinHandle<Result<()>>, stop_flag: &AtomicBool) {
    // The flag first: the vCPU loop relies on seeing it once the signal has
    // interrupted it.
    stop_flag.store(true, Ordering::Release);
    // This fails only if the thread is already gone, which is the goal.
    let _ = handle.kill(KICK_SIGNAL);
}

/// Start the vCPU on its own thread.
///
/// The thread owns the `VcpuFd`, so the fd closes when the thread ends. It also
/// holds a reference to the guest memory, so the memory stays mapped for as
/// long as the guest can run. The caller must keep the `VmFd` alive until it
/// has joined the thread.
///
/// `exit` is dropped when the thread ends, which stops the event loop. Setting
/// `stop_flag` through [`stop`] ends the thread from the host side.
pub fn spawn(
    vcpu: VcpuFd,
    serial_dev: Arc<Mutex<SerialDevice>>,
    bus: MmioBus,
    guest_mem: Arc<GuestMemoryMmap>,
    exit: ExitNotifier,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<Result<()>>> {
    // Install the handler before the thread exists. `KICK_SIGNAL` would
    // otherwise keep its default action, which is to kill the process.
    // Installing it again for another vCPU is harmless.
    register_signal_handler(KICK_SIGNAL, handle_kick)
        .context("Failed to install the vCPU kick signal handler")?;

    thread::Builder::new()
        .name("vcpu0".to_owned())
        .spawn(move || {
            // Locals drop in reverse order: the kick target is cleared, the
            // vCPU closes, the memory reference is released, and then the
            // event loop is told. That holds on a panic too.
            let _exit = exit;
            let _guest_mem = guest_mem;
            let mut vcpu = vcpu;
            let _kick_target = KickTarget::register(&mut vcpu);
            // After the kick target, so that it is dropped before it: the
            // timer stops while its signal still means something.
            let _halt_check = HaltCheck::start()?;
            run(&mut vcpu, &serial_dev, &bus, &stop_flag)
        })
        .context("Failed to spawn the vCPU thread")
}

/// Run the vCPU until the guest resets or halts for good, the host asks it
/// to stop, or an unhandled exit occurs.
///
/// This function does not return until the VM is done. It returns `Ok(())`
/// when the guest halted or reset, and when `stop_flag` was set. On unexpected
/// exits, it returns an error describing the exit reason.
pub fn run(
    vcpu: &mut VcpuFd,
    serial_dev: &Mutex<SerialDevice>,
    bus: &MmioBus,
    stop_flag: &AtomicBool,
) -> Result<()> {
    // Check before every KVM_RUN, never after: see the header of this file.
    while !stop_flag.load(Ordering::Acquire) {
        // KVM_RUN: enter the guest. This blocks until a vmexit occurs.
        // The guest could run for microseconds or milliseconds depending
        // on what it's doing. During kernel boot, exits are frequent
        // because the kernel writes many characters to the serial port.
        let exit = match vcpu.run() {
            Ok(exit) => exit,
            // A signal interrupted KVM_RUN. The kick handler leaves
            // `immediate_exit` set, and KVM_RUN would keep returning at once
            // until it is cleared. Clear it and let the loop condition decide:
            // a kick sets the stop flag first, any other signal does not.
            Err(e) if e.errno() == libc::EINTR => {
                vcpu.set_kvm_immediate_exit(0);
                // This is also the moment to look at the guest: see "Noticing
                // a guest that has halted for good" in the header.
                if halted_for_good(vcpu)? {
                    break;
                }
                continue;
            }
            Err(e) => return Err(e).context("KVM_RUN failed"),
        };
        match exit {
            // --- I/O port exits ---
            // The guest executed `out <port>, <data>` (write to I/O port).
            kvm_ioctls::VcpuExit::IoOut(port, data) => {
                if serial::is_serial_port(port) {
                    serial::handle_write(&mut serial::lock(serial_dev), port, data);
                } else if is_reset_request(port, data) {
                    // The guest asked the platform to reset. After the panic,
                    // `reboot=k` pulses the 8042 keyboard-controller reset line
                    // (out 0xFE -> port 0x64); other configs poke the PCI reset
                    // register at 0xCF9. We have no platform to reboot, so a
                    // reset request is our cue to stop — the same clean exit as
                    // Hlt. Without this the kernel spins forever retrying the
                    // reset and naos never returns.
                    break;
                }
                // Any other port is silently ignored. A real VMM would log
                // these; for the MVP the kernel probes ports we don't emulate
                // (e.g. 0x80 POST codes, CMOS/RTC) and we must not crash on them.
            }

            // The guest executed `in <port>` (read from I/O port).
            kvm_ioctls::VcpuExit::IoIn(port, data) => {
                if serial::is_serial_port(port) {
                    serial::handle_read(&mut serial::lock(serial_dev), port, data);
                } else {
                    // Return 0xFF for unknown ports. This is conventional —
                    // on real hardware, reading a non-existent port returns
                    // all-ones. It tells the kernel "nothing here."
                    for byte in data.iter_mut() {
                        *byte = 0xFF;
                    }
                }
            }

            // --- Memory-mapped I/O exits ---
            // The guest touched an address that no RAM backs. The bus passes
            // the access to the device that owns the address, if any.
            kvm_ioctls::VcpuExit::MmioRead(addr, data) => bus.read(addr, data),
            kvm_ioctls::VcpuExit::MmioWrite(addr, data) => bus.write(addr, data),

            // --- Guest halted or shut down ---
            // Hlt: the guest executed HLT in a VM with no in-kernel interrupt
            // controller. A real guest has one, and KVM then handles HLT
            // itself: see `halted_for_good`. The tests' small guests do not.
            // Shutdown: a triple fault. Both are a clean exit for us.
            kvm_ioctls::VcpuExit::Hlt | kvm_ioctls::VcpuExit::Shutdown => {
                break;
            }

            // --- Everything else ---
            // Any vmexit we don't handle is a bug. Log the variant and
            // bail so we can diagnose what the guest was trying to do.
            exit => {
                bail!("Unexpected vCPU exit: {exit:?}");
            }
        }
    }

    Ok(())
}

/// The 8042 keyboard-controller command port. `reboot=k` resets the machine by
/// writing the "pulse reset line" command (0xFE) here.
const KBD_CMD_PORT: u16 = 0x64;
const KBD_RESET_CMD: u8 = 0xFE;

/// The PCI reset control register (a.k.a. "reset control register", `RST_CNT`).
/// Writing a value with the system-reset bit (bit 2) set requests a reset; the
/// full-reset bit (bit 3) selects cold vs warm. Used by `reboot=p`/`reboot=c`.
const PCI_RESET_PORT: u16 = 0x0CF9;
const PCI_RESET_BIT: u8 = 1 << 2;

/// Does this port write represent a platform reset request?
///
/// The MVP emulates no reboot-capable hardware, so we recognize the two reset
/// mechanisms a Linux guest reaches for and treat either as "the guest wants to
/// power-cycle" — which, with nothing to reset, means we stop the VM cleanly.
fn is_reset_request(port: u16, data: &[u8]) -> bool {
    match (port, data) {
        (KBD_CMD_PORT, [KBD_RESET_CMD, ..]) => true,
        (PCI_RESET_PORT, [value, ..]) => value & PCI_RESET_BIT != 0,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use anyhow::{Result, bail};
    use kvm_bindings::{KVM_GUESTDBG_ENABLE, KVM_GUESTDBG_USE_SW_BP, kvm_guest_debug};
    use kvm_ioctls::{VcpuFd, VmFd};
    use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
    use vmm_sys_util::signal::{Killable, register_signal_handler};

    use super::{
        HaltCheck, KBD_CMD_PORT, KBD_RESET_CMD, KICK_SIGNAL, KVM_RUN, KickTarget, PCI_RESET_BIT,
        PCI_RESET_PORT, handle_kick, is_reset_request, run, spawn, stop,
    };
    use crate::event_loop::{ExitNotifier, exit_event};
    use crate::mmio::MmioBus;
    use crate::vmm::{join_thread, supervise};

    /// The full-reset bit (cold vs warm) accompanies the system-reset bit on the
    /// PCI reset register; it must not, on its own, count as a reset request.
    const PCI_FULL_RESET_BIT: u8 = 1 << 3;

    #[test]
    fn kbd_reset_command_is_a_reset() {
        // `reboot=k`: pulse the CPU reset line via the 8042 command port.
        assert!(is_reset_request(KBD_CMD_PORT, &[KBD_RESET_CMD]));
    }

    #[test]
    fn other_kbd_commands_are_not_resets() {
        // 0xAD = "disable keyboard interface" — a normal 8042 command.
        assert!(!is_reset_request(KBD_CMD_PORT, &[0xAD]));
        assert!(!is_reset_request(KBD_CMD_PORT, &[0x00]));
    }

    #[test]
    fn pci_register_with_system_reset_bit_is_a_reset() {
        assert!(is_reset_request(PCI_RESET_PORT, &[PCI_RESET_BIT]));
        // Cold reset also sets the system-reset bit, so it counts too.
        assert!(is_reset_request(
            PCI_RESET_PORT,
            &[PCI_RESET_BIT | PCI_FULL_RESET_BIT]
        ));
    }

    #[test]
    fn pci_register_without_system_reset_bit_is_not_a_reset() {
        assert!(!is_reset_request(PCI_RESET_PORT, &[0x00]));
        // The full-reset bit alone (no system-reset bit) is not a reset.
        assert!(!is_reset_request(PCI_RESET_PORT, &[PCI_FULL_RESET_BIT]));
    }

    #[test]
    fn unrelated_ports_are_never_resets() {
        // Port 0x80 (POST codes) and the serial range carry the reset byte
        // value during boot but must not be treated as reset requests.
        assert!(!is_reset_request(0x0080, &[KBD_RESET_CMD]));
        for port in 0x03F8_u16..=0x03FF {
            assert!(!is_reset_request(port, &[KBD_RESET_CMD]));
        }
    }

    #[test]
    fn empty_write_is_not_a_reset() {
        assert!(!is_reset_request(KBD_CMD_PORT, &[]));
        assert!(!is_reset_request(PCI_RESET_PORT, &[]));
    }

    /// Build a VM whose guest starts at `code`. Returns `None`, so that the test
    /// can skip, when `/dev/kvm` is not accessible.
    fn guest(code: &[u8]) -> Option<(VmFd, Arc<GuestMemoryMmap>, VcpuFd)> {
        guest_in(code, false)
    }

    /// As `guest`, with the interrupt controller in the kernel if
    /// `irq_chip` is set, as a real guest has it. KVM then handles the
    /// guest's HLT itself.
    fn guest_in(code: &[u8], irq_chip: bool) -> Option<(VmFd, Arc<GuestMemoryMmap>, VcpuFd)> {
        let Ok(kvm) = kvm_ioctls::Kvm::new() else {
            eprintln!("skipping run test: /dev/kvm not accessible");
            return None;
        };
        let vm = kvm.create_vm().unwrap();
        vm.set_tss_address(0xFFFB_D000).unwrap();
        if irq_chip {
            // Before the vCPU, which gets its local APIC from it.
            vm.create_irq_chip().unwrap();
        }
        let mem = Arc::new(crate::memory::build(2).unwrap());
        crate::memory::register(&vm, &mem).unwrap();

        let entry = 0x10_0000;
        mem.write_slice(code, GuestAddress(entry)).unwrap();

        let vcpu = vm.create_vcpu(0).unwrap();
        crate::boot::set_cpuid(&kvm, &vcpu, 0).unwrap();
        crate::boot::configure(&vcpu, &mem, entry).unwrap();
        Some((vm, mem, vcpu))
    }

    /// With no in-kernel IRQ chip, the guest's HLT exits to userspace.
    const HLT: [u8; 1] = [0xF4];

    /// `int3`: a breakpoint.
    const BREAKPOINT: [u8; 1] = [0xCC];

    /// A guest that stops with an exit `run` does not handle.
    ///
    /// The host asks KVM to report the guest's breakpoints, and the guest
    /// executes one. That exits with `Debug` on Intel and on AMD.
    fn failing_guest() -> Option<(VmFd, Arc<GuestMemoryMmap>, VcpuFd)> {
        let (vm, mem, vcpu) = guest(&BREAKPOINT)?;
        vcpu.set_guest_debug(&kvm_guest_debug {
            control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_SW_BP,
            ..Default::default()
        })
        .unwrap();
        Some((vm, mem, vcpu))
    }

    /// `jmp $`: the guest spins forever without ever exiting to userspace.
    const SPIN: [u8; 2] = [0xEB, 0xFE];

    /// Long enough for the vCPU thread to be inside `KVM_RUN`.
    const SETTLE: Duration = Duration::from_millis(20);

    /// Start `code` on a vCPU thread. The `VmFd` must outlive the thread.
    fn start(code: &[u8], stop_flag: &Arc<AtomicBool>) -> Option<(VmFd, JoinHandle<Result<()>>)> {
        start_in(code, stop_flag, false)
    }

    fn start_in(
        code: &[u8],
        stop_flag: &Arc<AtomicBool>,
        irq_chip: bool,
    ) -> Option<(VmFd, JoinHandle<Result<()>>)> {
        let (vm, mem, vcpu) = guest_in(code, irq_chip)?;
        let serial = Arc::new(Mutex::new(
            crate::serial::create(Box::new(std::io::stdout())).unwrap(),
        ));
        let notifier = ExitNotifier::new(exit_event().unwrap());
        let handle = spawn(
            vcpu,
            serial,
            MmioBus::default(),
            mem,
            notifier,
            Arc::clone(stop_flag),
        )
        .unwrap();
        Some((vm, handle))
    }

    // What `halt` and `poweroff` come to in a guest that cannot power off.
    // The guest starts with interrupts off, so HLT alone is the dead halt,
    // and with an in-kernel interrupt controller KVM_RUN does not return
    // for it.
    #[test]
    fn a_guest_halted_with_interrupts_off_ends_the_vcpu_thread() {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let Some((_vm, handle)) = start_in(&HLT, &stop_flag, true) else {
            return;
        };
        // Nobody stops it. It is noticed at the next check.
        join_thread(handle, "vCPU").unwrap();
        assert!(!stop_flag.load(Ordering::Acquire));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    // An idle guest: halted too, but waiting for an interrupt. None ever
    // comes here, and it must be left alone all the same.
    #[test]
    fn a_guest_halted_with_interrupts_on_keeps_running() {
        // sti; hlt; jmp to the hlt
        const IDLE: [u8; 4] = [0xFB, 0xF4, 0xEB, 0xFD];

        let stop_flag = Arc::new(AtomicBool::new(false));
        let Some((_vm, handle)) = start_in(&IDLE, &stop_flag, true) else {
            return;
        };
        // Long enough for two checks.
        thread::sleep(Duration::from_millis(2500));
        assert!(!handle.is_finished(), "an idle guest was taken for dead");
        stop(&handle, &stop_flag);
        join_thread(handle, "vCPU").unwrap();
    }

    // Interrupts off is not enough by itself. A kernel runs that way for
    // stretches of ordinary work, and a check can land in one.
    #[test]
    fn a_busy_guest_with_interrupts_off_keeps_running() {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let Some((_vm, handle)) = start_in(&SPIN, &stop_flag, true) else {
            return;
        };
        // Long enough for two checks.
        thread::sleep(Duration::from_millis(2500));
        assert!(!handle.is_finished(), "a busy guest was taken for dead");
        stop(&handle, &stop_flag);
        join_thread(handle, "vCPU").unwrap();
    }

    #[test]
    fn the_halt_check_kicks_its_own_thread_until_dropped() {
        // On a thread of its own, where the signal is blocked so that it
        // can be waited for instead of handled.
        thread::spawn(|| {
            // SAFETY: a signal set is plain data that `sigemptyset` then
            // initializes. Each call reads or writes only the set it is
            // given, and a null old-mask pointer is allowed.
            let set = unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&raw mut set);
                libc::sigaddset(&raw mut set, KICK_SIGNAL);
                libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut());
                set
            };
            let kicked_within = |seconds: libc::time_t| {
                let timeout = libc::timespec {
                    tv_sec: seconds,
                    tv_nsec: 0,
                };
                // SAFETY: both pointers are to locals that outlive the
                // call, and a null info pointer is allowed.
                let signal = unsafe {
                    libc::sigtimedwait(&raw const set, std::ptr::null_mut(), &raw const timeout)
                };
                signal == KICK_SIGNAL
            };

            let check = HaltCheck::start().unwrap();
            assert!(kicked_within(3), "no kick arrived");
            assert!(kicked_within(3), "the timer fired only once");
            drop(check);
            // Deleted: no more arrive.
            assert!(!kicked_within(2), "a kick after the drop");
        })
        .join()
        .unwrap();
    }

    /// Deliver `KICK_SIGNAL` to the calling thread. The handler has run by the
    /// time this returns.
    fn kick_self() {
        register_signal_handler(KICK_SIGNAL, handle_kick).unwrap();
        // SAFETY: `pthread_self` is always a valid thread, and the handler for
        // this signal was installed on the line above.
        let ret = unsafe { libc::pthread_kill(libc::pthread_self(), KICK_SIGNAL) };
        assert_eq!(ret, 0);
    }

    #[test]
    fn run_returns_when_the_guest_halts() {
        let Some((_vm, _mem, mut vcpu)) = guest(&HLT) else {
            return;
        };
        let serial = Mutex::new(crate::serial::create(Box::new(std::io::stdout())).unwrap());
        run(
            &mut vcpu,
            &serial,
            &MmioBus::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
    }

    /// Guest RAM in these tests is 2 MiB, so this address is mapped by the
    /// page tables and backed by nothing: touching it is an MMIO exit.
    const MMIO_BASE: u64 = 0x20_0000;

    /// A guest that writes EAX to `write_addr`, reads EAX from `read_addr`,
    /// and halts.
    fn mmio_guest(write_addr: u64, read_addr: u64) -> Vec<u8> {
        let mut code = vec![0xA3]; // mov [moffs64], eax
        code.extend(write_addr.to_le_bytes());
        code.push(0xA1); // mov eax, [moffs64]
        code.extend(read_addr.to_le_bytes());
        code.push(0xF4); // hlt
        code
    }

    /// Run `code` with EAX set to `eax`, and return EAX when the guest halts.
    fn run_with_eax(code: &[u8], eax: u32, bus: &MmioBus) -> Option<u64> {
        let (_vm, _mem, mut vcpu) = guest(code)?;
        let mut regs = vcpu.get_regs().unwrap();
        regs.rax = eax.into();
        vcpu.set_regs(&regs).unwrap();
        let serial = Mutex::new(crate::serial::create(Box::new(std::io::stdout())).unwrap());
        run(&mut vcpu, &serial, bus, &AtomicBool::new(false)).unwrap();
        Some(vcpu.get_regs().unwrap().rax)
    }

    #[test]
    fn guest_mmio_reaches_the_device_on_the_bus() {
        use crate::virtio::transport::tests::{MockDevice, memory};
        use crate::virtio::transport::{MmioTransport, status};

        let device = Box::new(MockDevice::new(2, 0));
        let transport = Arc::new(Mutex::new(MmioTransport::new(device, memory()).unwrap()));
        let mut bus = MmioBus::default();
        bus.insert(MMIO_BASE, 0x1000, Arc::clone(&transport))
            .unwrap();

        // The guest writes ACKNOWLEDGE to Status (0x070) and reads MagicValue.
        let code = mmio_guest(MMIO_BASE + 0x070, MMIO_BASE);
        let Some(eax) = run_with_eax(&code, status::ACKNOWLEDGE, &bus) else {
            return;
        };
        assert_eq!(eax, u64::from(u32::from_le_bytes(*b"virt")));

        let mut data = [0_u8; 4];
        transport.lock().unwrap().read(0x070, &mut data);
        assert_eq!(u32::from_le_bytes(data), status::ACKNOWLEDGE);
    }

    #[test]
    fn guest_mmio_to_an_address_with_no_device_reads_zero_and_carries_on() {
        let code = mmio_guest(MMIO_BASE, MMIO_BASE);
        // The guest got as far as HLT, and its read replaced EAX with zero.
        let Some(eax) = run_with_eax(&code, 0xFFFF_FFFF, &MmioBus::default()) else {
            return;
        };
        assert_eq!(eax, 0);
    }

    #[test]
    fn run_errors_on_an_unhandled_exit() {
        let Some((_vm, _mem, mut vcpu)) = failing_guest() else {
            return;
        };
        let serial = Mutex::new(crate::serial::create(Box::new(std::io::stdout())).unwrap());
        assert!(
            run(
                &mut vcpu,
                &serial,
                &MmioBus::default(),
                &AtomicBool::new(false)
            )
            .is_err()
        );
    }

    #[test]
    fn run_does_not_enter_the_guest_when_already_stopped() {
        let Some((_vm, _mem, mut vcpu)) = guest(&SPIN) else {
            return;
        };
        let serial = Mutex::new(crate::serial::create(Box::new(std::io::stdout())).unwrap());
        run(
            &mut vcpu,
            &serial,
            &MmioBus::default(),
            &AtomicBool::new(true),
        )
        .unwrap();
    }

    #[test]
    fn vcpu_thread_joins_ok_when_the_guest_halts() {
        let Some((_vm, mem, vcpu)) = guest(&HLT) else {
            return;
        };
        let serial = Arc::new(Mutex::new(
            crate::serial::create(Box::new(std::io::stdout())).unwrap(),
        ));
        let exit_evt = exit_event().unwrap();
        let notifier = ExitNotifier::new(exit_evt.try_clone().unwrap());
        // Nonblocking: this read fails while nothing has been written.
        assert!(exit_evt.read().is_err());

        let stop_flag = Arc::new(AtomicBool::new(false));
        let handle = spawn(
            vcpu,
            serial,
            MmioBus::default(),
            Arc::clone(&mem),
            notifier,
            stop_flag,
        )
        .unwrap();
        join_thread(handle, "vCPU").unwrap();
        // The thread released its reference to guest memory when it ended,
        // and signalled the event loop.
        assert_eq!(Arc::strong_count(&mem), 1);
        assert_eq!(exit_evt.read().unwrap(), 1);
    }

    #[test]
    fn vcpu_thread_error_reaches_the_supervisor() {
        let Some((_vm, mem, vcpu)) = failing_guest() else {
            return;
        };
        let serial = Arc::new(Mutex::new(
            crate::serial::create(Box::new(std::io::stdout())).unwrap(),
        ));
        let exit_evt = exit_event().unwrap();
        let notifier = ExitNotifier::new(exit_evt.try_clone().unwrap());
        let stop_flag = Arc::new(AtomicBool::new(false));
        let handle = spawn(vcpu, serial, MmioBus::default(), mem, notifier, stop_flag).unwrap();
        let error = join_thread(handle, "vCPU").unwrap_err();
        assert!(error.to_string().contains("Unexpected vCPU exit"));
        assert_eq!(exit_evt.read().unwrap(), 1);
    }

    #[test]
    fn stop_ends_a_spinning_guest() {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let Some((_vm, handle)) = start(&SPIN, &stop_flag) else {
            return;
        };
        thread::sleep(SETTLE);
        assert!(!handle.is_finished());

        stop(&handle, &stop_flag);
        stop(&handle, &stop_flag); // A second request is harmless.
        join_thread(handle, "vCPU").unwrap();
    }

    #[test]
    fn stop_works_before_the_vcpu_thread_has_started_running() {
        // No sleep: the request races with thread start-up, and must win
        // whichever side gets there first.
        for _ in 0..50 {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let Some((_vm, handle)) = start(&SPIN, &stop_flag) else {
                return;
            };
            stop(&handle, &stop_flag);
            join_thread(handle, "vCPU").unwrap();
        }
    }

    #[test]
    fn stop_after_the_guest_has_halted_is_harmless() {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let Some((_vm, handle)) = start(&HLT, &stop_flag) else {
            return;
        };
        while !handle.is_finished() {
            thread::yield_now();
        }
        stop(&handle, &stop_flag);
        join_thread(handle, "vCPU").unwrap();
    }

    #[test]
    fn a_stray_signal_does_not_stop_the_guest_from_running() {
        // mov ecx, 0x4000_0000; dec ecx; jnz -4; hlt
        // About a billion iterations with no exit to userspace, then a halt.
        // The guest can only reach the halt if it keeps running after each
        // signal, so a loop that stays stuck on EINTR never finishes here.
        const COUNT_DOWN_THEN_HLT: [u8; 10] =
            [0xB9, 0x00, 0x00, 0x00, 0x40, 0xFF, 0xC9, 0x75, 0xFC, 0xF4];

        let stop_flag = Arc::new(AtomicBool::new(false));
        let Some((_vm, handle)) = start(&COUNT_DOWN_THEN_HLT, &stop_flag) else {
            return;
        };
        for _ in 0..5 {
            thread::sleep(SETTLE);
            handle.kill(KICK_SIGNAL).unwrap();
        }
        // No stop request: the guest ends by itself.
        join_thread(handle, "vCPU").unwrap();
        assert!(!stop_flag.load(Ordering::Acquire));
    }

    // The case a no-op handler gets wrong: the signal arrives after the loop
    // has checked the stop flag but before KVM_RUN starts. Driven on one thread
    // so the order is exact.
    #[test]
    fn a_kick_before_kvm_run_makes_it_return_at_once() {
        let Some((_vm, _mem, mut vcpu)) = guest(&SPIN) else {
            return;
        };
        let _kick_target = KickTarget::register(&mut vcpu);

        kick_self();
        assert_eq!(vcpu.get_kvm_run().immediate_exit, 1);
        // Without the flag this would enter the spinning guest and never return.
        assert_eq!(vcpu.run().unwrap_err().errno(), libc::EINTR);
    }

    #[test]
    fn run_recovers_from_an_interrupted_kvm_run() {
        let Some((_vm, _mem, mut vcpu)) = guest(&HLT) else {
            return;
        };
        let serial = Mutex::new(crate::serial::create(Box::new(std::io::stdout())).unwrap());
        let _kick_target = KickTarget::register(&mut vcpu);

        // The first KVM_RUN returns EINTR. With the stop flag clear, the loop
        // must clear `immediate_exit` and run the guest to its HLT.
        kick_self();
        run(
            &mut vcpu,
            &serial,
            &MmioBus::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(vcpu.get_kvm_run().immediate_exit, 0);
    }

    #[test]
    fn a_kick_on_a_thread_without_a_vcpu_does_nothing() {
        kick_self();
        assert!(KVM_RUN.get().is_null());
    }

    #[test]
    fn the_kick_target_is_cleared_when_dropped() {
        let Some((_vm, _mem, mut vcpu)) = guest(&HLT) else {
            return;
        };
        let kick_target = KickTarget::register(&mut vcpu);
        assert!(!KVM_RUN.get().is_null());
        drop(kick_target);
        assert!(KVM_RUN.get().is_null());
    }

    // The host-initiated path end to end: the event loop fails while the guest
    // is still running, and the supervisor must stop the guest to report it.
    #[test]
    fn supervisor_stops_the_guest_when_the_event_loop_fails() {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let Some((_vm, vcpu)) = start(&SPIN, &stop_flag) else {
            return;
        };
        let event_loop = thread::spawn(|| {
            thread::sleep(SETTLE);
            bail!("epoll broke")
        });

        let error = supervise(event_loop, Ok(vcpu), &stop_flag).unwrap_err();
        assert_eq!(error.to_string(), "epoll broke");
    }
}
