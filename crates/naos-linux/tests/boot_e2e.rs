//! End-to-end smoke test: boot the bundled test kernel and confirm naos-linux
//! reaches the documented success signal (the init panic) and exits cleanly.
//!
//! This exercises the parts no unit test can reach on its own — `Vm::new`, the
//! vCPU run loop, serial output, and the reset-driven clean exit — by running
//! the built binary against a real kernel.
//!
//! It requires two things that are not always present:
//!   * read/write access to `/dev/kvm` (root, or membership in the `kvm` group)
//!   * a built test kernel at `testdata/vmlinux` (run `just kernel-linux`)
//!
//! When either is missing the test skips, so `cargo test` stays green in
//! environments without KVM. To run it for real here:
//!     `sudo -E cargo test -p naos-linux --test boot_e2e -- --nocapture`

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

mod common;

use common::{
    GUEST_TIMEOUT_SECS, busybox_initramfs_path, kernel_path, kvm_accessible, rootfs_image_path,
};

#[test]
fn boots_to_init_panic_and_exits_zero() {
    let kernel = kernel_path();
    if !kvm_accessible() || !kernel.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access and a kernel at {}",
            kernel.display()
        );
        return;
    }

    // Wrap in `timeout` so a regression that hangs the guest fails the test
    // (exit 124) with the guest's output, instead of blocking the suite.
    let output = Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel.to_str().unwrap(), "--mem", "256"])
        .output()
        .expect("failed to spawn naos-linux");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "expected a clean exit, got {:?}\n--- stdout ---\n{stdout}",
        output.status
    );
    assert!(
        stdout.contains("Linux version"),
        "kernel banner missing from output"
    );
    // The kernel compares the APIC ID in CPUID with the one in the local APIC.
    // They differ if naos passes the host CPU's ID through to the guest.
    assert!(
        !stdout.contains("APIC ID mismatch"),
        "guest CPUID reports the wrong APIC ID\n--- stdout ---\n{stdout}"
    );
    // With nothing to boot into, the kernel gets as far as it can and
    // panics. A kernel with a block layer, like the test kernel, gives up
    // looking for a root disk. One without gives up looking for an init.
    let no_root = "Kernel panic - not syncing: VFS: Unable to mount root fs";
    let no_init = "Kernel panic - not syncing: No working init found";
    assert!(
        stdout.contains(no_root) || stdout.contains(no_init),
        "kernel did not reach the panic that ends a boot with no root\n--- stdout ---\n{stdout}"
    );
}

/// A static x86-64 ELF that prints `message`, waits for it to leave the
/// serial port, and then reboots.
///
/// No libc and no build tools: the program is 70 bytes of machine code, small
/// enough to write out here. The kernel starts init with `/dev/console` open
/// as stdout, so the message reaches the serial port.
fn tiny_init(message: &[u8]) -> Vec<u8> {
    const LOAD_ADDR: u64 = 0x40_0000;
    const HEADERS_LEN: u64 = 64 + 56; // ELF header + one program header

    #[rustfmt::skip]
    let mut code: Vec<u8> = vec![
        0xB8, 0x01, 0x00, 0x00, 0x00,             // mov eax, 1            ; write
        0xBF, 0x01, 0x00, 0x00, 0x00,             // mov edi, 1            ; stdout
        0x48, 0x8D, 0x35, 0x35, 0x00, 0x00, 0x00, // lea rsi, [rip + 53]   ; message
        0xBA, 0x00, 0x00, 0x00, 0x00,             // mov edx, <length>
        0x0F, 0x05,                               // syscall
        0xB8, 0x10, 0x00, 0x00, 0x00,             // mov eax, 16           ; ioctl
        0xBF, 0x01, 0x00, 0x00, 0x00,             // mov edi, 1            ; stdout
        0xBE, 0x09, 0x54, 0x00, 0x00,             // mov esi, 0x5409       ; TCSBRK
        0xBA, 0x01, 0x00, 0x00, 0x00,             // mov edx, 1            ; = tcdrain
        0x0F, 0x05,                               // syscall
        0xB8, 0xA9, 0x00, 0x00, 0x00,             // mov eax, 169          ; reboot
        0xBF, 0xAD, 0xDE, 0xE1, 0xFE,             // mov edi, 0xfee1dead   ; magic 1
        0xBE, 0x69, 0x19, 0x12, 0x28,             // mov esi, 0x28121969   ; magic 2
        0xBA, 0x67, 0x45, 0x23, 0x01,             // mov edx, 0x01234567   ; restart
        0x0F, 0x05,                               // syscall
        0xEB, 0xFE,                               // jmp $
    ];
    assert_eq!(code.len(), 70, "the lea above assumes the message is at 70");
    code[18..22].copy_from_slice(&u32::try_from(message.len()).unwrap().to_le_bytes());
    code.extend_from_slice(message);

    let file_len = HEADERS_LEN + code.len() as u64;
    let mut elf = Vec::new();
    elf.extend_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0]); // 64-bit, little-endian
    elf.extend_from_slice(&[0; 8]);
    elf.extend_from_slice(&2_u16.to_le_bytes()); // e_type = ET_EXEC
    elf.extend_from_slice(&62_u16.to_le_bytes()); // e_machine = EM_X86_64
    elf.extend_from_slice(&1_u32.to_le_bytes()); // e_version
    elf.extend_from_slice(&(LOAD_ADDR + HEADERS_LEN).to_le_bytes()); // e_entry
    elf.extend_from_slice(&64_u64.to_le_bytes()); // e_phoff
    elf.extend_from_slice(&0_u64.to_le_bytes()); // e_shoff
    elf.extend_from_slice(&0_u32.to_le_bytes()); // e_flags
    elf.extend_from_slice(&64_u16.to_le_bytes()); // e_ehsize
    elf.extend_from_slice(&56_u16.to_le_bytes()); // e_phentsize
    elf.extend_from_slice(&1_u16.to_le_bytes()); // e_phnum
    elf.extend_from_slice(&[0; 6]); // e_shentsize, e_shnum, e_shstrndx
    // One PT_LOAD segment mapping the whole file, readable and executable.
    elf.extend_from_slice(&1_u32.to_le_bytes()); // p_type = PT_LOAD
    elf.extend_from_slice(&5_u32.to_le_bytes()); // p_flags = R + X
    elf.extend_from_slice(&0_u64.to_le_bytes()); // p_offset
    elf.extend_from_slice(&LOAD_ADDR.to_le_bytes()); // p_vaddr
    elf.extend_from_slice(&LOAD_ADDR.to_le_bytes()); // p_paddr
    elf.extend_from_slice(&file_len.to_le_bytes()); // p_filesz
    elf.extend_from_slice(&file_len.to_le_bytes()); // p_memsz
    elf.extend_from_slice(&0x1000_u64.to_le_bytes()); // p_align
    assert_eq!(elf.len() as u64, HEADERS_LEN);
    elf.extend_from_slice(&code);
    elf
}

/// A cpio archive in the "newc" format the kernel unpacks, holding one
/// executable file. See Documentation/driver-api/early-userspace/buffer-format.rst.
fn cpio_with_one_file(name: &str, contents: &[u8]) -> Vec<u8> {
    fn entry(archive: &mut Vec<u8>, name: &str, mode: u32, contents: &[u8]) {
        let fields = [
            0, // inode
            mode,
            0, // uid
            0, // gid
            1, // nlink
            0, // mtime
            u32::try_from(contents.len()).unwrap(),
            0,                                      // device major
            0,                                      // device minor
            0,                                      // rdev major
            0,                                      // rdev minor
            u32::try_from(name.len() + 1).unwrap(), // name size, with its NUL
            0,                                      // checksum, unused by "newc"
        ];
        archive.extend_from_slice(b"070701");
        for field in fields {
            archive.extend_from_slice(format!("{field:08X}").as_bytes());
        }
        archive.extend_from_slice(name.as_bytes());
        archive.push(0);
        // The header plus name, and then the data, are each padded to 4 bytes.
        archive.resize(archive.len().next_multiple_of(4), 0);
        archive.extend_from_slice(contents);
        archive.resize(archive.len().next_multiple_of(4), 0);
    }

    let mut archive = Vec::new();
    entry(&mut archive, name, 0o100_755, contents);
    entry(&mut archive, "TRAILER!!!", 0, &[]);
    archive
}

#[test]
fn boots_an_initramfs_and_runs_its_init() {
    const MARKER: &str = "naos-test-init: hello from the initramfs";

    let kernel = kernel_path();
    if !kvm_accessible() || !kernel.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access and a kernel at {}",
            kernel.display()
        );
        return;
    }

    let initramfs = std::env::temp_dir().join(format!("naos_e2e_{}.cpio", std::process::id()));
    let init = tiny_init(format!("{MARKER}\n").as_bytes());
    std::fs::write(&initramfs, cpio_with_one_file("init", &init)).unwrap();

    let output = Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel.to_str().unwrap()])
        .args(["--initramfs", initramfs.to_str().unwrap()])
        .output()
        .expect("failed to spawn naos-linux");
    let _ = std::fs::remove_file(&initramfs);

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(MARKER),
        "init did not run\n--- stdout ---\n{stdout}"
    );
    assert!(
        !stdout.contains("Kernel panic"),
        "the kernel did not find /init in the initramfs\n--- stdout ---\n{stdout}"
    );
    // init asked the kernel to reboot, which naos treats as a clean stop.
    assert!(
        output.status.success(),
        "expected a clean exit, got {:?}\n--- stdout ---\n{stdout}",
        output.status
    );
}

// Everything after `--` on a kernel command line is handed to init as
// arguments, so this runs a shell script in the guest without typing anything.
#[test]
fn busybox_initramfs_runs_commands() {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return;
    }

    // /init would start an interactive shell, so run the same mounts here.
    let script = "mount -t proc proc /proc && mount -t sysfs sysfs /sys \
                  && mount -t devtmpfs devtmpfs /dev \
                  && echo kernel=$(uname -r) && cat /proc/cmdline \
                  && ls -d /sys/class /dev/ttyS0 /init && echo guest-ok; reboot -f";
    let cmdline = format!("console=ttyS0 reboot=k pci=off rdinit=/bin/sh -- -c \"{script}\"");

    let output = Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel.to_str().unwrap()])
        .args(["--initramfs", initramfs.to_str().unwrap()])
        .args(["--cmdline", &cmdline])
        .output()
        .expect("failed to spawn naos-linux");

    let stdout = String::from_utf8_lossy(&output.stdout);
    // The shell ran and every command before `echo guest-ok` succeeded: all
    // three filesystems mounted, and the paths that prove it exist.
    for expected in ["kernel=6.", "/sys/class", "/dev/ttyS0", "guest-ok"] {
        assert!(
            stdout.lines().any(|line| line.contains(expected)),
            "missing {expected:?} in guest output\n--- stdout ---\n{stdout}"
        );
    }
    // `reboot -f` is how a guest stops naos.
    assert!(
        output.status.success(),
        "expected a clean exit, got {:?}\n--- stdout ---\n{stdout}",
        output.status
    );
}

// The first Linux driver to run against the virtio-mmio transport. The
// kernel's virtio_blk has to complete the whole handshake: negotiate features,
// set up its queue, and reach DRIVER_OK. It then reads the disk's size from
// the device's configuration space, and reads sector 0 to look for a
// partition table. Requests are answered through the queue and an interrupt.
#[test]
fn a_guest_binds_the_virtio_disk_and_reads_its_size() {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return;
    }

    // 8 MiB and a bit: the partial sector at the end is not part of the disk.
    let image = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("binds-the-virtio-disk.img");
    let file = std::fs::File::create(&image).expect("failed to create the disk image");
    file.set_len(8 * 1024 * 1024 + 100).unwrap();
    drop(file);

    let script = "mount -t sysfs sysfs /sys && mount -t devtmpfs devtmpfs /dev \
                  && cd /sys/bus/virtio/devices/virtio0 \
                  && echo device=$(cat device) status=$(cat status) \
                  && echo sectors=$(cat /sys/block/vda/size) \
                  && ls /dev/vda && echo guest-ok; reboot -f";
    let cmdline = format!("console=ttyS0 reboot=k pci=off rdinit=/bin/sh -- -c \"{script}\"");

    let output = Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel.to_str().unwrap()])
        .args(["--initramfs", initramfs.to_str().unwrap()])
        .args(["--cmdline", &cmdline])
        .args(["--drive", image.to_str().unwrap()])
        .output()
        .expect("failed to spawn naos-linux");

    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in [
        // The driver's own report of the disk.
        "virtio_blk virtio0: [vda] 16384 512-byte logical blocks",
        // Device type 2, and a status of ACKNOWLEDGE | DRIVER | FEATURES_OK |
        // DRIVER_OK: the handshake finished.
        "device=0x0002 status=0x0000000f",
        "sectors=16384",
        "/dev/vda",
        "guest-ok",
    ] {
        assert!(
            stdout.lines().any(|line| line.contains(expected)),
            "missing {expected:?} in guest output\n--- stdout ---\n{stdout}"
        );
    }
    assert!(
        output.status.success(),
        "expected a clean exit, got {:?}\n--- stdout ---\n{stdout}",
        output.status
    );
}

// Data through the disk in both directions. The host puts a line of text at
// the start of the image and the guest reads it from /dev/vda. The guest then
// writes its own line, and the host finds it in the image file afterwards.
#[test]
fn a_guest_reads_and_writes_the_virtio_disk() {
    const IMAGE_LEN: usize = 8 * 1024 * 1024;

    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return;
    }

    let image = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("reads-and-writes-the-disk.img");
    let mut contents = vec![0_u8; IMAGE_LEN];
    contents[..10].copy_from_slice(b"from-host\n");
    // Something far from the start, which the guest must leave alone.
    contents[IMAGE_LEN - 512..].fill(0x5A);
    std::fs::write(&image, &contents).expect("failed to write the disk image");

    // `read` and `echo` are the shell's own, so this needs nothing from the
    // image but the shell. Closing the disk after the write makes the kernel
    // send what it has cached.
    let script = "mount -t devtmpfs devtmpfs /dev && read line < /dev/vda \
                  && echo got=$line && echo from-guest > /dev/vda && echo guest-ok; reboot -f";
    let cmdline = format!("console=ttyS0 reboot=k pci=off rdinit=/bin/sh -- -c \"{script}\"");

    let output = Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel.to_str().unwrap()])
        .args(["--initramfs", initramfs.to_str().unwrap()])
        .args(["--cmdline", &cmdline])
        .args(["--drive", image.to_str().unwrap()])
        .output()
        .expect("failed to spawn naos-linux");

    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in ["got=from-host", "guest-ok"] {
        assert!(
            stdout.lines().any(|line| line.contains(expected)),
            "missing {expected:?} in guest output\n--- stdout ---\n{stdout}"
        );
    }
    // The kernel reads sector 0 for a partition table before anything else.
    assert!(
        !stdout.contains("I/O error"),
        "the guest reported a disk error\n--- stdout ---\n{stdout}"
    );
    assert!(
        output.status.success(),
        "expected a clean exit, got {:?}\n--- stdout ---\n{stdout}",
        output.status
    );

    let after = std::fs::read(&image).expect("failed to read the disk image back");
    assert_eq!(after.len(), IMAGE_LEN, "the image changed size");
    assert_eq!(
        &after[..11],
        b"from-guest\n",
        "the guest's write is not in the image"
    );
    // The write was one line. Everything past the block the kernel wrote
    // back is as the host left it.
    assert_eq!(after[4096..], contents[4096..], "the guest wrote elsewhere");
}

// The guest finds a virtio device through the `virtio_mmio.device=` parameter
// that naos adds to the command line, then reads the device's registers.
// Nothing in Linux drives the test device, so the kernel stops after
// acknowledging it. That is still every step of discovery: the parameter, the
// address, and register reads and writes through KVM to the transport.
#[test]
fn a_guest_finds_the_virtio_test_device() {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return;
    }

    // The guest's own view of the device, from sysfs.
    let script = "mount -t sysfs sysfs /sys && cd /sys/bus/virtio/devices/virtio0 \
                  && echo device=$(cat device) vendor=$(cat vendor) status=$(cat status) \
                  && echo guest-ok; reboot -f";
    let cmdline = format!("console=ttyS0 reboot=k pci=off rdinit=/bin/sh -- -c \"{script}\"");

    let output = Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel.to_str().unwrap()])
        .args(["--initramfs", initramfs.to_str().unwrap()])
        .args(["--cmdline", &cmdline])
        .arg("--virtio-test-device")
        .output()
        .expect("failed to spawn naos-linux");

    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in [
        // The kernel read the parameter: slot 0, interrupt 5.
        "virtio-mmio: Registering device virtio-mmio.0 at 0xd0000000-0xd0000fff, IRQ 5.",
        // The device's type, naos's vendor ID ("naos" as a little-endian
        // number), and a status of ACKNOWLEDGE: the kernel reset the device
        // and then wrote that it had seen it.
        "device=0xffff vendor=0x736f616e status=0x00000001",
        "guest-ok",
    ] {
        assert!(
            stdout.lines().any(|line| line.contains(expected)),
            "missing {expected:?} in guest output\n--- stdout ---\n{stdout}"
        );
    }
    // The script still ran, so the parameter did not end up after the `--`.
    assert!(
        output.status.success(),
        "expected a clean exit, got {:?}\n--- stdout ---\n{stdout}",
        output.status
    );
}

// Without the flag there is no device, and nothing about virtio on the
// command line the guest sees.
#[test]
fn a_guest_without_the_flag_has_no_virtio_device() {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return;
    }

    let script = "mount -t sysfs sysfs /sys && mount -t proc proc /proc \
                  && echo cmdline=$(cat /proc/cmdline) \
                  && echo devices=[$(ls /sys/bus/virtio/devices)] && echo guest-ok; reboot -f";
    let cmdline = format!("console=ttyS0 reboot=k pci=off rdinit=/bin/sh -- -c \"{script}\"");

    let output = Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel.to_str().unwrap()])
        .args(["--initramfs", initramfs.to_str().unwrap()])
        .args(["--cmdline", &cmdline])
        .output()
        .expect("failed to spawn naos-linux");

    let stdout = String::from_utf8_lossy(&output.stdout);
    // The bus exists, because the driver is built in, and it is empty. The
    // image's busybox has no `wc`, so the listing itself is the count.
    for expected in ["cmdline=console=ttyS0", "devices=[]", "guest-ok"] {
        assert!(
            stdout.lines().any(|line| line.contains(expected)),
            "missing {expected:?} in guest output\n--- stdout ---\n{stdout}"
        );
    }
    assert!(
        !stdout.contains("virtio-mmio: Registering"),
        "a device was announced\n--- stdout ---\n{stdout}"
    );
    assert!(output.status.success(), "{:?}", output.status);
}

/// A guest whose console is a pseudo-terminal, driven the way a person at a
/// keyboard would drive it.
struct Console {
    naos: Child,
    /// The controlling side of the pty: what is typed is written here.
    keyboard: File,
    /// The terminal side, which naos has as its stdin and stdout. Kept to
    /// read its settings.
    terminal: OwnedFd,
    /// Chunks of output, from a thread that reads the controlling side.
    output: Receiver<Vec<u8>>,
    /// Output received and not yet matched by `wait_for`.
    unread: Vec<u8>,
    /// Everything received, for failure messages.
    transcript: Vec<u8>,
    /// The terminal's settings before naos started.
    at_start: TerminalSettings,
    deadline: Instant,
}

/// The parts of a terminal's settings that raw mode changes.
type TerminalSettings = (
    libc::tcflag_t,
    libc::tcflag_t,
    libc::tcflag_t,
    libc::tcflag_t,
    [libc::cc_t; libc::NCCS],
);

fn terminal_settings(terminal: &OwnedFd) -> TerminalSettings {
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr writes a whole termios through the pointer when it
    // returns 0.
    let rc = unsafe { libc::tcgetattr(terminal.as_raw_fd(), termios.as_mut_ptr()) };
    assert_eq!(rc, 0, "tcgetattr failed");
    // SAFETY: tcgetattr returned 0, so it initialized the struct.
    let t = unsafe { termios.assume_init() };
    (t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag, t.c_cc)
}

impl Console {
    /// Start naos with the busybox image on a new pseudo-terminal.
    /// Boot `kernel` on a new terminal. `flags` are the other arguments to
    /// naos: what to boot from.
    fn boot(kernel: &std::path::Path, flags: &[&str]) -> Self {
        let (mut controller, mut terminal) = (0, 0);
        // SAFETY: openpty writes one fd through each of the first two
        // pointers. The other three are optional and may be null.
        let rc = unsafe {
            libc::openpty(
                &raw mut controller,
                &raw mut terminal,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(rc, 0, "openpty failed");
        // SAFETY: openpty succeeded, so both are open fds that nothing else
        // owns.
        let (controller, terminal) = unsafe {
            (
                OwnedFd::from_raw_fd(controller),
                OwnedFd::from_raw_fd(terminal),
            )
        };

        let at_start = terminal_settings(&terminal);
        let stdio = || Stdio::from(terminal.try_clone().unwrap());
        let naos = Command::new(env!("CARGO_BIN_EXE_naos-linux"))
            .args(["--kernel", kernel.to_str().unwrap()])
            .args(flags)
            .stdin(stdio())
            .stdout(stdio())
            .stderr(stdio())
            .spawn()
            .expect("failed to spawn naos-linux");

        let mut screen = File::from(controller.try_clone().unwrap());
        let (sender, output) = mpsc::channel();
        thread::spawn(move || {
            let mut buf = [0_u8; 4096];
            // Ends when the test is over and the receiver is gone.
            while let Ok(read) = screen.read(&mut buf) {
                if read == 0 || sender.send(buf[..read].to_vec()).is_err() {
                    break;
                }
            }
        });

        Self {
            naos,
            keyboard: File::from(controller),
            terminal,
            output,
            unread: Vec::new(),
            transcript: Vec::new(),
            at_start,
            deadline: Instant::now() + Duration::from_secs(GUEST_TIMEOUT_SECS.parse().unwrap()),
        }
    }

    /// Stop naos and fail the test, showing what the console printed.
    fn fail(&mut self, why: &str) -> ! {
        let _ = self.naos.kill();
        let _ = self.naos.wait();
        panic!(
            "{why}\n--- console ---\n{}",
            String::from_utf8_lossy(&self.transcript)
        );
    }

    /// Wait until `expected` appears in the output after the last match.
    fn wait_for(&mut self, expected: &str) {
        loop {
            let found = self
                .unread
                .windows(expected.len())
                .position(|window| window == expected.as_bytes());
            if let Some(at) = found {
                self.unread.drain(..at + expected.len());
                return;
            }
            let left = self.deadline.saturating_duration_since(Instant::now());
            match self.output.recv_timeout(left) {
                Ok(chunk) => {
                    self.unread.extend(&chunk);
                    self.transcript.extend(&chunk);
                }
                Err(_) => self.fail(&format!("timed out waiting for {expected:?}")),
            }
        }
    }

    fn type_keys(&mut self, keys: &[u8]) {
        self.keyboard.write_all(keys).unwrap();
    }

    /// Wait for naos to exit.
    fn wait(&mut self) -> ExitStatus {
        while Instant::now() < self.deadline {
            if let Some(status) = self.naos.try_wait().unwrap() {
                return status;
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.fail("naos did not exit")
    }
}

// With the console in a file naos has nothing to do with the terminal it
// was started from: it does not change its settings, read its keys, or
// print the guest's output on it.
#[test]
fn a_console_in_a_file_leaves_the_terminal_and_its_keys_alone() {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return;
    }
    let log = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("boot_e2e_console.log");
    let _ = std::fs::remove_file(&log);
    let logged = || std::fs::read_to_string(&log).unwrap_or_default();

    // The guest waits two seconds for a line from its console, and says
    // what it got.
    let script = "echo guest-is-ready; read -t 2 line; echo input=[$line]; reboot -f";
    let cmdline =
        format!("console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/sh -- -c \"{script}\"");
    let mut console = Console::boot(
        &kernel,
        &[
            "--initramfs",
            initramfs.to_str().unwrap(),
            "--cmdline",
            &cmdline,
            "--console",
            &format!("file:{}", log.display()),
        ],
    );

    while !logged().contains("guest-is-ready\r\n") {
        if Instant::now() > console.deadline {
            console.fail(&format!(
                "the guest never got ready\n--- file ---\n{}",
                logged()
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
    // While the guest runs the terminal is as it was.
    assert_eq!(terminal_settings(&console.terminal), console.at_start);
    // With the terminal as the console this line would reach the guest.
    console.type_keys(b"marco\r");

    let status = console.wait();
    assert!(status.success(), "{status:?}\n--- file ---\n{}", logged());
    assert_eq!(terminal_settings(&console.terminal), console.at_start);

    // The whole boot is in the file, and the guest was typed nothing.
    let logged = logged();
    assert!(logged.contains("Linux version"), "{logged}");
    assert!(logged.contains("input=[]"), "{logged}");

    // The terminal shows the typed line, which the terminal itself echoes,
    // and nothing from the guest or from naos.
    while let Ok(chunk) = console.output.recv_timeout(Duration::from_millis(200)) {
        console.transcript.extend(&chunk);
    }
    let shown = String::from_utf8_lossy(&console.transcript);
    assert_eq!(shown.trim(), "marco", "{shown:?}");
    let _ = std::fs::remove_file(&log);
}

// A whole interactive session: type at the shell, interrupt a program with
// Ctrl-C, and leave with Ctrl-a x from a guest that is still running.
#[test]
fn a_terminal_session_types_commands_and_quits_with_ctrl_a_x() {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return;
    }

    let mut console = Console::boot(&kernel, &["--initramfs", initramfs.to_str().unwrap()]);
    let cooked = console.at_start;

    console.wait_for("built-in shell");
    console.wait_for("# ");
    // naos turned the host's line handling off: no echo, no signals.
    assert_ne!(terminal_settings(&console.terminal), cooked);

    // Enter is a carriage return on a raw terminal. The typed line is echoed
    // by the guest with the `$(...)` unexpanded, so only the command's own
    // output can match.
    console.type_keys(b"echo typed-$(uname -r)\r");
    console.wait_for("typed-6.");
    console.wait_for("# ");

    // Ctrl-C reaches the guest, where it interrupts `cat`. With the host's
    // handling on it would have gone to naos instead.
    // Wait for `cat` to be running before typing at it: the shell reads keys
    // in its own terminal mode, and would take the line for itself.
    console.type_keys(b"echo cat-$(uname -r); cat\r");
    console.wait_for("cat-6.");
    console.type_keys(b"marco\r");
    console.wait_for("marco\r\nmarco");
    console.type_keys(&[0x03]);
    console.wait_for("# ");

    // The guest is idle at its prompt, and would stay so. Ctrl-a x stops
    // naos all the same.
    assert!(console.naos.try_wait().unwrap().is_none());
    console.type_keys(&[0x01, b'x']);

    let status = console.wait();
    if !status.success() {
        console.fail(&format!("expected a clean exit, got {status:?}"));
    }
    assert_eq!(terminal_settings(&console.terminal), cooked);
}

// With a control socket, every way out of a terminal session still puts the
// terminal back and takes the socket's file away: Ctrl-a x, and the signals
// that would otherwise kill naos where it stands with the terminal raw.
#[test]
fn every_way_out_restores_the_terminal_and_removes_the_socket() {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return;
    }
    // Not under the target directory, whose path may be longer than a
    // socket's can be.
    let socket = std::env::temp_dir().join(format!("naos-{}-ways-out.sock", std::process::id()));

    for way_out in ["ctrl-a x", "SIGTERM", "SIGINT", "stop"] {
        let _ = std::fs::remove_file(&socket);
        let flags = [
            "--initramfs",
            initramfs.to_str().unwrap(),
            "--api-socket",
            socket.to_str().unwrap(),
        ];
        let mut console = Console::boot(&kernel, &flags);
        let cooked = console.at_start;
        console.wait_for("built-in shell");
        console.wait_for("# ");
        assert_ne!(terminal_settings(&console.terminal), cooked, "{way_out}");
        assert!(socket.exists(), "{way_out}");

        let signal = |signal| {
            // SAFETY: kill takes no pointers. The child has not been waited
            // for, so its pid is still its own.
            let sent = unsafe { libc::kill(console.naos.id().cast_signed(), signal) };
            assert_eq!(sent, 0);
        };
        match way_out {
            "ctrl-a x" => console.type_keys(&[0x01, b'x']),
            "SIGTERM" => signal(libc::SIGTERM),
            "SIGINT" => signal(libc::SIGINT),
            _ => {
                let ctl = Command::new(env!("CARGO_BIN_EXE_naos-linux"))
                    .args(["ctl", "--api-socket", socket.to_str().unwrap(), "stop"])
                    .stdin(Stdio::null())
                    .output()
                    .unwrap();
                assert!(ctl.status.success(), "{ctl:?}");
            }
        }

        let status = console.wait();
        if !status.success() {
            console.fail(&format!("{way_out}: expected a clean exit, got {status:?}"));
        }
        assert_eq!(terminal_settings(&console.terminal), cooked, "{way_out}");
        assert!(!socket.exists(), "{way_out}: the socket's file was left");
    }
}

// A paused guest's console waits with the rest of it. What is typed is not
// lost, and that includes Ctrl-a x: it does nothing until the guest is
// resumed, and then it ends naos.
#[test]
fn keys_typed_at_a_paused_guest_wait_for_resume() {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return;
    }
    let socket = std::env::temp_dir().join(format!("naos-{}-keys.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let flags = [
        "--initramfs",
        initramfs.to_str().unwrap(),
        "--api-socket",
        socket.to_str().unwrap(),
    ];
    let mut console = Console::boot(&kernel, &flags);
    console.wait_for("built-in shell");
    console.wait_for("# ");
    let ctl = |request: &str| {
        let ctl = Command::new(env!("CARGO_BIN_EXE_naos-linux"))
            .args(["ctl", "--api-socket", socket.to_str().unwrap(), request])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(ctl.status.success(), "{request}: {ctl:?}");
    };

    ctl("pause");
    console.type_keys(b"echo typed-$(uname -r)\r");
    console.type_keys(&[0x01, b'x']);
    thread::sleep(Duration::from_millis(500));
    assert!(
        console.naos.try_wait().unwrap().is_none(),
        "naos ended while paused"
    );

    ctl("resume");
    let status = console.wait();
    if !status.success() {
        console.fail(&format!("expected a clean exit, got {status:?}"));
    }
    assert!(!socket.exists());
}

// A reusable VMM on a terminal has the terminal in raw mode for as long as
// a guest runs and no longer: between two VMs, and at the end, the
// terminal is as naos found it.
#[test]
fn a_reusable_naos_leaves_the_terminal_as_it_found_it_between_vms() {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return;
    }
    let socket = std::env::temp_dir().join(format!("naos-{}-reusable.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let flags = [
        "--initramfs",
        initramfs.to_str().unwrap(),
        "--api-socket",
        socket.to_str().unwrap(),
        "--reusable",
    ];
    let mut console = Console::boot(&kernel, &flags);
    let cooked = console.at_start;
    let ctl = |words: &[&str]| {
        let ctl = Command::new(env!("CARGO_BIN_EXE_naos-linux"))
            .args(["ctl", "--api-socket", socket.to_str().unwrap()])
            .args(words)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(ctl.status.success(), "{words:?}: {ctl:?}");
        String::from_utf8_lossy(&ctl.stdout).into_owned()
    };
    let wait_for_state = |console: &mut Console, state: &str| {
        let wanted = format!("\"state\": \"{state}\"");
        while !ctl(&["info"]).contains(&wanted) {
            if Instant::now() > console.deadline {
                console.fail(&format!("the VM never became {state}"));
            }
            thread::sleep(Duration::from_millis(10));
        }
    };

    console.wait_for("built-in shell");
    console.wait_for("# ");
    assert_ne!(terminal_settings(&console.terminal), cooked);

    // The guest turns itself off. naos stays, and gives the terminal back.
    console.type_keys(b"poweroff -f\r");
    wait_for_state(&mut console, "stopped");
    assert!(console.naos.try_wait().unwrap().is_none());
    assert_eq!(terminal_settings(&console.terminal), cooked);

    // A second VM on the same terminal takes it again.
    let definition = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("reusable.json");
    let json = serde_json::json!({ "kernel": kernel, "initramfs": initramfs });
    std::fs::write(&definition, json.to_string()).unwrap();
    ctl(&["delete"]);
    assert_eq!(terminal_settings(&console.terminal), cooked);
    ctl(&["create", definition.to_str().unwrap()]);
    assert_eq!(terminal_settings(&console.terminal), cooked);
    ctl(&["start"]);
    console.wait_for("built-in shell");
    console.wait_for("# ");
    assert_ne!(terminal_settings(&console.terminal), cooked);
    console.type_keys(b"echo second-$(uname -r)\r");
    console.wait_for("second-6.");

    // Across a `reboot`, and across the guest's own reset, the terminal is
    // the guest's again once it is up, and each new guest can be typed at.
    ctl(&["reboot"]);
    console.wait_for("built-in shell");
    console.wait_for("# ");
    assert_ne!(terminal_settings(&console.terminal), cooked);
    console.type_keys(b"echo third-$(uname -r); reboot -f\r");
    console.wait_for("third-6.");
    console.wait_for("built-in shell");
    console.wait_for("# ");
    wait_for_state(&mut console, "running");
    assert_ne!(terminal_settings(&console.terminal), cooked);
    console.type_keys(b"echo fourth-$(uname -r)\r");
    console.wait_for("fourth-6.");

    // `stop` gives it back too, with naos still there.
    ctl(&["stop"]);
    assert_eq!(terminal_settings(&console.terminal), cooked);
    assert!(console.naos.try_wait().unwrap().is_none());

    // Ctrl-a x ends naos, as it always has, and not only the guest: it is
    // the way out for whoever is at the terminal.
    ctl(&["delete"]);
    ctl(&["create", definition.to_str().unwrap()]);
    ctl(&["start"]);
    console.wait_for("built-in shell");
    console.wait_for("# ");
    console.type_keys(&[0x01, b'x']);
    let status = console.wait();
    if !status.success() {
        console.fail(&format!("expected a clean exit, got {status:?}"));
    }
    assert_eq!(terminal_settings(&console.terminal), cooked);
    assert!(!socket.exists());
}

// Without `--tap` the guest has no network card at all.
#[test]
fn a_guest_without_a_tap_has_no_network_card() {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return;
    }

    let script = "mount -t sysfs sysfs /sys && test -e /sys/class/net/lo \
                  && { test -e /sys/class/net/eth0 && echo card=yes || echo card=no; }; reboot -f";
    let cmdline = format!("console=ttyS0 reboot=k pci=off rdinit=/bin/sh -- -c \"{script}\"");
    let output = Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel.to_str().unwrap()])
        .args(["--initramfs", initramfs.to_str().unwrap()])
        .args(["--cmdline", &cmdline])
        .output()
        .expect("failed to spawn naos-linux");

    let stdout = String::from_utf8_lossy(&output.stdout);
    // The kernel has networking, since it has a loopback interface, and
    // no card.
    assert!(stdout.contains("card=no\r\n"), "--- stdout ---\n{stdout}");
    assert!(output.status.success(), "--- stdout ---\n{stdout}");
}

// `halt` and `poweroff` end naos, though the guest has no way to power off:
// the kernel halts the CPU with interrupts off, and naos notices.
#[test]
fn a_guest_that_halts_or_powers_off_stops_naos() {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return;
    }

    for (command, message) in [
        ("halt -f", "reboot: System halted"),
        (
            "poweroff -f",
            "reboot: Power off not available: System halted instead",
        ),
    ] {
        // `reboot=k` is left out, so that a reset cannot be what ends this.
        let cmdline =
            format!("console=ttyS0 pci=off rdinit=/bin/sh -- -c \"echo before; {command}\"");
        let output = Command::new("timeout")
            .arg(GUEST_TIMEOUT_SECS)
            .arg(env!("CARGO_BIN_EXE_naos-linux"))
            .args(["--kernel", kernel.to_str().unwrap()])
            .args(["--initramfs", initramfs.to_str().unwrap()])
            .args(["--cmdline", &cmdline])
            .output()
            .expect("failed to spawn naos-linux");

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(message),
            "{command}: the guest did not halt\n--- stdout ---\n{stdout}"
        );
        assert!(
            !stdout.contains("machine restart"),
            "{command}: the guest reset instead\n--- stdout ---\n{stdout}"
        );
        assert!(
            output.status.success(),
            "{command}: expected a clean exit, got {:?}\n--- stdout ---\n{stdout}",
            output.status
        );
    }
}

// An initramfs whose init cannot run: the kernel panics. With the default
// command line that ends the VM, and does not leave naos waiting on a guest
// that will do nothing more.
#[test]
fn a_guest_that_panics_with_an_initramfs_stops_naos() {
    let kernel = kernel_path();
    if !kvm_accessible() || !kernel.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access and a kernel at {}",
            kernel.display()
        );
        return;
    }

    let initramfs =
        std::env::temp_dir().join(format!("naos_e2e_bad_init_{}.cpio", std::process::id()));
    std::fs::write(&initramfs, cpio_with_one_file("init", b"not a program\n")).unwrap();

    let output = Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel.to_str().unwrap()])
        .args(["--initramfs", initramfs.to_str().unwrap()])
        .output()
        .expect("failed to spawn naos-linux");
    let _ = std::fs::remove_file(&initramfs);

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Kernel panic"),
        "the guest did not panic\n--- stdout ---\n{stdout}"
    );
    assert!(
        output.status.success(),
        "expected naos to stop, got {:?}\n--- stdout ---\n{stdout}",
        output.status
    );
}

// The disk as the root file system, with no initramfs: the kernel mounts
// ext4 from /dev/vda and runs /sbin/init from it. What the guest writes is
// still there on the next boot.
#[test]
fn a_guest_boots_from_the_disk_and_keeps_what_it_writes() {
    let kernel = kernel_path();
    let rootfs = rootfs_image_path();
    if !kvm_accessible() || !kernel.exists() || !rootfs.exists() {
        eprintln!(
            "skipping boot_e2e: needs /dev/kvm access, a kernel at {}, and a disk image at {}",
            kernel.display(),
            rootfs.display()
        );
        return;
    }

    // Boot a copy: the guest writes to its disk.
    let image = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("boots-from-the-disk.ext4");
    std::fs::copy(&rootfs, &image).expect("failed to copy the disk image");
    let flags = ["--drive", image.to_str().unwrap()];

    let mut console = Console::boot(&kernel, &flags);
    console.wait_for("Mounted root (ext4 filesystem)");
    console.wait_for("Run /sbin/init as init process");
    console.wait_for("built-in shell");
    console.wait_for("# ");

    // The root is the disk, mounted writable. The typed line is echoed with
    // the `$(...)` unexpanded, so only the command's output can match.
    console.type_keys(b"echo mounts=$(cat /proc/mounts)\r");
    console.wait_for("mounts=/dev/root / ext4 rw");
    console.wait_for("# ");

    console.type_keys(b"echo kept-$(uname -r) > /root/note; sync; echo wrote-$(uname -r)\r");
    console.wait_for("wrote-6.");
    console.wait_for("# ");
    console.type_keys(b"reboot -f\r");
    let status = console.wait();
    if !status.success() {
        console.fail(&format!("expected a clean exit, got {status:?}"));
    }

    // A second boot from the same image finds the file, and a file system
    // that needed no repair.
    let mut console = Console::boot(&kernel, &flags);
    console.wait_for("built-in shell");
    console.wait_for("# ");
    console.type_keys(b"cat /root/note\r");
    console.wait_for("kept-6.");
    console.wait_for("# ");
    console.type_keys(b"reboot -f\r");
    let status = console.wait();
    if !status.success() {
        console.fail(&format!("expected a clean exit, got {status:?}"));
    }
    let transcript = String::from_utf8_lossy(&console.transcript);
    for bad in ["I/O error", "EXT4-fs error", "Kernel panic"] {
        assert!(!transcript.contains(bad), "{bad:?} in:\n{transcript}");
    }
}
