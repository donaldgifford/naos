//! What the end-to-end test files share: where the guest images are, and the
//! rules for running a guest.

#![allow(
    dead_code,
    reason = "each test file is a crate of its own and uses its own part"
)]

use std::path::PathBuf;

/// How long a guest may run. A boot takes two or three seconds. This must stay
/// below the limit in `.config/nextest.toml`: when nextest kills a test, the
/// guest's output is lost, and that output is what explains a hang.
pub const GUEST_TIMEOUT_SECS: &str = "30";

fn testdata(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata")
        .join(name)
}

/// `testdata/vmlinux`: the test kernel from `just kernel-linux`.
pub fn kernel_path() -> PathBuf {
    testdata("vmlinux")
}

/// `testdata/initramfs.cpio.gz`: the busybox image from `just initramfs`.
pub fn busybox_initramfs_path() -> PathBuf {
    testdata("initramfs.cpio.gz")
}

/// `testdata/rootfs.ext4`: the disk image `just rootfs` builds from the same
/// busybox tree.
pub fn rootfs_image_path() -> PathBuf {
    testdata("rootfs.ext4")
}

/// Whether this process can actually open `/dev/kvm`.
pub fn kvm_accessible() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}
