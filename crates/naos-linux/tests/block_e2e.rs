//! End-to-end tests of the virtio disk: data through a real guest's block
//! layer and back to the image file on the host.
//!
//! Like `boot_e2e.rs`, these run the built binary and skip when `/dev/kvm`,
//! the test kernel, or a guest image is missing. Each test boots its own
//! copy of a disk image, so tests do not see each other's writes and the
//! images under `testdata/` stay as built.
//!
//! A guest runs a script with no typing: everything after `--` on the kernel
//! command line is handed to init, which here is the shell.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{
    GUEST_TIMEOUT_SECS, busybox_initramfs_path, kernel_path, kvm_accessible, rootfs_image_path,
};

/// A path for a test's own disk image.
fn scratch_image(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name)
}

/// Boot a guest that runs `script` as its init, wait for it to stop, and
/// return what it printed. `init` is the kernel parameter that names the
/// shell: `rdinit=/bin/sh` in an initramfs, `init=/bin/sh` on a disk.
///
/// Panics, showing the console, unless naos exits cleanly.
fn run_guest(flags: &[&str], init: &str, script: &str) -> String {
    let cmdline = format!("console=ttyS0 reboot=k panic=1 pci=off {init} -- -c \"{script}\"");
    let output = Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel_path().to_str().unwrap()])
        .args(flags)
        .args(["--cmdline", &cmdline])
        .output()
        .expect("failed to spawn naos-linux");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "expected a clean exit, got {:?}\n--- stdout ---\n{stdout}",
        output.status
    );
    for bad in ["I/O error", "EXT4-fs error", "Kernel panic"] {
        assert!(!stdout.contains(bad), "{bad:?} in:\n{stdout}");
    }
    stdout
}

/// Fail unless some line of `stdout` contains `expected`.
fn assert_printed(stdout: &str, expected: &str) {
    assert!(
        stdout.lines().any(|line| line.contains(expected)),
        "missing {expected:?} in guest output\n--- stdout ---\n{stdout}"
    );
}

/// Bytes with no pattern a disk could reproduce by accident: every sector
/// differs from every other, and from zeros.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    (0..len)
        .map(|_| {
            // xorshift64
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

/// The first position of `needle` in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn skip(kernel: &Path, image: &Path) -> bool {
    if kvm_accessible() && kernel.exists() && image.exists() {
        return false;
    }
    eprintln!(
        "skipping block_e2e: needs /dev/kvm access, a kernel at {}, and a guest image at {}",
        kernel.display(),
        image.display()
    );
    true
}

// Data integrity, in both directions and with no file system in the way. The
// host fills the first half of a raw disk with noise. The guest copies that
// half onto the second half, block for block. On the host, the second half
// of the image file must then equal the first: every read gave the guest the
// right bytes, and every write put them at the right place.
#[test]
fn a_guest_copy_across_the_disk_arrives_intact() {
    copy_across_the_disk("uring", "buffered");
}

// The same through the synchronous engine.
#[test]
fn a_guest_copy_across_the_disk_arrives_intact_without_io_uring() {
    copy_across_the_disk("sync", "buffered");
}

// The same with the host's page cache out of the way, on each engine. These
// do not skip where the build directory's file system has no direct I/O:
// they fail, with naos's own message saying so.
#[test]
fn a_guest_copy_across_the_disk_arrives_intact_on_direct_io() {
    copy_across_the_disk("uring", "direct");
}

#[test]
fn a_guest_copy_across_the_disk_arrives_intact_on_direct_io_without_io_uring() {
    copy_across_the_disk("sync", "direct");
}

fn copy_across_the_disk(engine: &str, cache: &str) {
    const HALF: usize = 4 * 1024 * 1024;

    let initramfs = busybox_initramfs_path();
    if skip(&kernel_path(), &initramfs) {
        return;
    }

    let image = scratch_image(&format!("copy-across-the-disk-{engine}-{cache}.img"));
    let pattern = noise(HALF);
    let mut contents = pattern.clone();
    contents.resize(2 * HALF, 0);
    std::fs::write(&image, &contents).expect("failed to write the disk image");

    // conv=fsync: dd asks for the data to be on the disk before it exits,
    // which the kernel turns into a flush request.
    let script = "mount -t devtmpfs devtmpfs /dev \
                  && dd if=/dev/vda of=/dev/vda bs=1M count=4 seek=4 conv=fsync \
                  && echo copy-ok; reboot -f";
    let stdout = run_guest(
        &[
            "--initramfs",
            initramfs.to_str().unwrap(),
            "--drive",
            image.to_str().unwrap(),
            "--drive-engine",
            engine,
            "--drive-cache",
            cache,
        ],
        "rdinit=/bin/sh",
        script,
    );
    assert_printed(&stdout, "copy-ok");

    let after = std::fs::read(&image).expect("failed to read the disk image back");
    assert_eq!(after.len(), 2 * HALF, "the image changed size");
    // Compare by sector, so that a failure names where the damage is
    // instead of printing 4 MiB.
    for (half, name) in [(0, "source"), (1, "copy")] {
        let sectors = after[half * HALF..][..HALF].chunks(512);
        for (sector, (got, want)) in sectors.zip(pattern.chunks(512)).enumerate() {
            assert!(got == want, "sector {sector} of the {name} is wrong");
        }
    }
}

// Durability: a file the guest writes and syncs is on the host's image when
// the guest is gone, and a second boot from that image reads it.
#[test]
fn a_synced_file_survives_a_relaunch() {
    survives_a_relaunch("uring", "buffered");
}

// The same through the synchronous engine.
#[test]
fn a_synced_file_survives_a_relaunch_without_io_uring() {
    survives_a_relaunch("sync", "buffered");
}

// The same on direct I/O: a file system's worth of real requests, and a
// flush, which direct I/O still needs for the storage's own cache.
#[test]
fn a_synced_file_survives_a_relaunch_on_direct_io() {
    survives_a_relaunch("uring", "direct");
}

fn survives_a_relaunch(engine: &str, cache: &str) {
    // Nothing else in the image holds this text.
    const MARKER: &str = "naos-durable-b10c";

    let rootfs = rootfs_image_path();
    if skip(&kernel_path(), &rootfs) {
        return;
    }

    let image = scratch_image(&format!("survives-a-relaunch-{engine}-{cache}.ext4"));
    std::fs::copy(&rootfs, &image).expect("failed to copy the disk image");
    let before = std::fs::read(&image).unwrap();
    assert_eq!(find(&before, MARKER.as_bytes()), None);
    let flags = [
        "--drive",
        image.to_str().unwrap(),
        "--drive-engine",
        engine,
        "--drive-cache",
        cache,
    ];

    // The script may not hold a double quote: it sits inside a pair of them
    // on the kernel command line.
    let write = format!(
        "mount -t sysfs sysfs /sys; echo cache=$(cat /sys/block/vda/queue/write_cache); \
         echo {MARKER} > /root/persist && sync && echo write-ok; reboot -f"
    );
    let stdout = run_guest(&flags, "init=/bin/sh", &write);
    assert_printed(&stdout, "write-ok");
    // The driver took the FLUSH feature. Without it, it would treat the
    // disk as having no cache to flush, and `sync` would send no flush.
    assert_printed(&stdout, "cache=write back");

    // On the host, before any second boot: the bytes are in the image file.
    let after = std::fs::read(&image).unwrap();
    assert_eq!(after.len(), before.len(), "the image changed size");
    assert!(
        find(&after, format!("{MARKER}\n").as_bytes()).is_some(),
        "the guest's file is not in the image"
    );

    // And a guest booted from that image finds the file.
    let stdout = run_guest(
        &flags,
        "init=/bin/sh",
        "echo persist=$(cat /root/persist); reboot -f",
    );
    assert_printed(&stdout, &format!("persist={MARKER}"));
}
