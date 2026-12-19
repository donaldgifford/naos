//! End-to-end smoke test: boot the bundled test kernel and confirm naos-linux
//! reaches the documented success signal (the init panic) and exits cleanly.
//!
//! This exercises the parts no unit test can reach on its own — `Vmm::new`, the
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

use std::path::PathBuf;
use std::process::Command;

/// `testdata/vmlinux` at the repository root, relative to this crate.
fn kernel_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/vmlinux")
}

/// How long a guest may run. A boot takes two or three seconds. This must stay
/// below the limit in `.config/nextest.toml`: when nextest kills a test, the
/// guest's output is lost, and that output is what explains a hang.
const GUEST_TIMEOUT_SECS: &str = "30";

/// Whether this process can actually open `/dev/kvm`.
fn kvm_accessible() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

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
    assert!(
        stdout.contains("No working init found"),
        "kernel did not reach the init-panic success signal"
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
        !stdout.contains("No working init found"),
        "the kernel did not find /init in the initramfs"
    );
    // init asked the kernel to reboot, which naos treats as a clean stop.
    assert!(
        output.status.success(),
        "expected a clean exit, got {:?}\n--- stdout ---\n{stdout}",
        output.status
    );
}

/// `testdata/initramfs.cpio.gz`: the busybox image from `just initramfs`.
fn busybox_initramfs_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/initramfs.cpio.gz")
}

// The busybox image is meant for interactive use, and naos does not pass
// keyboard input to the guest yet. Everything after `--` on a kernel command
// line is handed to init as arguments, so this runs a shell script in the
// guest without typing anything.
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
