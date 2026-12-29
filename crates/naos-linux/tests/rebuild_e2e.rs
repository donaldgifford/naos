//! End-to-end tests that a VM gives back everything it took: one naos
//! process builds, runs and drops the same VM many times over, and is no
//! bigger at the end than after the first.
//!
//! `--reusable` is what makes one process run more than one VM: a guest
//! that resets is booted again, and so is one that is sent `reboot`. Like
//! the other end-to-end tests, these run the built binary and skip when
//! `/dev/kvm`, the test kernel or the guest image is missing. The ones with
//! a network card also skip without the test tap.

mod common;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{GUEST_TIMEOUT_SECS, busybox_initramfs_path, kernel_path, kvm_accessible};

/// The tap that `just net-up` makes.
const TEST_TAP: &str = "naos-tap0";

/// How many VMs a leak test runs before it measures the second time.
const BOOTS: usize = 20;

/// Whether everything these tests need is here. Says what is missing.
fn can_run(tap: bool) -> bool {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping rebuild_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return false;
    }
    let name = std::ffi::CString::new(TEST_TAP).expect("no zero byte in the name");
    // SAFETY: `name` is a valid C string, read during the call only.
    if tap && unsafe { libc::if_nametoindex(name.as_ptr()) } == 0 {
        eprintln!("skipping rebuild_e2e: no tap {TEST_TAP}; run `just net-up` to make it");
        return false;
    }
    true
}

/// A path under the test's temporary directory, with nothing at it.
fn scratch(name: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_file(&path);
    path
}

/// A reusable naos, which builds its VM again each time the guest resets,
/// with a control socket and its console in a file.
struct Naos {
    child: Child,
    socket: PathBuf,
    log: PathBuf,
    deadline: Instant,
}

impl Naos {
    /// Start a guest that runs `script` as its init. `rule` is `--reusable`
    /// or nothing.
    fn start(name: &str, script: &str, rule: &[&str], flags: &[&str]) -> Self {
        // Not under the target directory, whose path may be longer than a
        // socket's can be.
        let socket = std::env::temp_dir().join(format!("naos-{}-{name}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let log = scratch(&format!("rebuild_e2e_{name}.log"));
        let cmdline = format!(
            "console=ttyS0 reboot=k panic=1 pci=off quiet rdinit=/bin/sh -- -c \"{script}\""
        );
        let child = Command::new(env!("CARGO_BIN_EXE_naos-linux"))
            .args(["--kernel", kernel_path().to_str().unwrap()])
            .args(["--initramfs", busybox_initramfs_path().to_str().unwrap()])
            .args(["--mem", "128", "--cmdline", &cmdline])
            .args(["--console", &format!("file:{}", log.display())])
            .args(["--api-socket", socket.to_str().unwrap()])
            .args(rule)
            .args(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn naos-linux");
        Self {
            child,
            socket,
            log,
            deadline: Instant::now() + DEADLINE,
        }
    }

    /// What the guests have printed so far.
    fn console(&self) -> String {
        String::from_utf8_lossy(&std::fs::read(&self.log).unwrap_or_default()).into_owned()
    }

    /// The lines the guests have printed that start with `prefix`.
    fn lines_starting(&self, prefix: &str) -> Vec<String> {
        let console = self.console();
        // Only whole lines: the last one may be a line the guest is still
        // printing, and it is not yet what the guest said.
        let whole = console.rfind('\n').map_or("", |end| &console[..end]);
        let lines = whole.lines().filter(|line| line.starts_with(prefix));
        lines.map(|line| line.trim_end().to_owned()).collect()
    }

    /// Stop naos and fail the test, showing what it and the guests said.
    fn fail(&mut self, why: &str) -> ! {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut said = String::new();
        let _ = std::io::Read::read_to_string(self.child.stderr.as_mut().unwrap(), &mut said);
        panic!(
            "{why}\n--- naos said ---\n{said}\n--- console ---\n{}",
            self.console()
        );
    }

    /// Wait until `count` guests have printed a line starting with
    /// `prefix`.
    fn wait_for(&mut self, prefix: &str, count: usize) {
        while self.lines_starting(prefix).len() < count {
            if Instant::now() > self.deadline || self.child.try_wait().unwrap().is_some() {
                self.fail(&format!("fewer than {count} lines starting {prefix:?}"));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Send a request that must be done.
    fn ctl(&mut self, request: &str) {
        if let Err(said) = self.try_ctl(request) {
            self.fail(&format!("{request} failed: {said}"));
        }
    }

    /// Send a request, and return why it was not done if it was not.
    fn try_ctl(&mut self, request: &str) -> Result<(), String> {
        let output = Command::new("timeout")
            .arg(GUEST_TIMEOUT_SECS)
            .arg(env!("CARGO_BIN_EXE_naos-linux"))
            .args([
                "ctl",
                "--api-socket",
                self.socket.to_str().unwrap(),
                request,
            ])
            .stdin(Stdio::null())
            .output()
            .expect("failed to spawn naos-linux ctl");
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    }

    /// What the process holds, measured while its VM is paused.
    ///
    /// A pause is answered only by a VM that has been started, so whenever
    /// it arrives, between two VMs or early in a boot, the measurement is
    /// of a process with exactly one whole VM in it.
    fn holdings(&mut self) -> Holdings {
        // A guest that resets as soon as it is up can have done so just as
        // the pause reached it. That VM is about to be replaced: pause the
        // next one.
        while let Err(said) = self.try_ctl("pause") {
            if !said.contains("the guest has stopped") || Instant::now() > self.deadline {
                self.fail(&format!("pause failed: {said}"));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // The API thread closes its end of the connection that carried the
        // pause a moment after `ctl` has gone, so measure until two
        // measurements in a row agree.
        let mut holdings = Holdings::of(self.child.id());
        loop {
            std::thread::sleep(Duration::from_millis(20));
            let again = Holdings::of(self.child.id());
            if again == holdings {
                break;
            }
            if Instant::now() > self.deadline {
                self.fail("what the paused process holds keeps changing");
            }
            holdings = again;
        }
        self.ctl("resume");
        holdings
    }

    /// End naos, and wait for it to exit with status 0.
    fn shutdown(mut self) {
        self.ctl("shutdown");
        self.ends_cleanly();
    }

    /// Wait for naos to exit, which it must do with status 0.
    fn ends_cleanly(&mut self) {
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                if !status.success() {
                    self.fail(&format!("expected a clean exit, got {status:?}"));
                }
                return;
            }
            if Instant::now() > self.deadline {
                self.fail("naos did not exit");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Naos {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// What a process holds that a VM could leak.
#[derive(Debug, PartialEq, Eq)]
struct Holdings {
    /// What each open descriptor is, sorted. Not the numbers, which may
    /// differ, and not the inode in names like `socket:[1234]`, which does.
    descriptors: Vec<String>,
    /// The name of each thread, sorted, without the kernel's `io_uring`
    /// workers.
    threads: Vec<String>,
    /// The size of everything mapped, in pages.
    mapped_pages: u64,
}

impl Holdings {
    fn of(pid: u32) -> Self {
        let process = PathBuf::from(format!("/proc/{pid}"));
        let mut descriptors: Vec<String> = std::fs::read_dir(process.join("fd"))
            .unwrap()
            // One that has gone between the listing and the look is not
            // held.
            .filter_map(|entry| std::fs::read_link(entry.unwrap().path()).ok())
            .map(|target| {
                let target = target.to_string_lossy();
                // `pipe:[77]` and `socket:[78]` become `pipe:[]` and
                // `socket:[]`, and `anon_inode:[eventfd]` stays.
                target.replace(|c: char| c.is_ascii_digit(), "")
            })
            .collect();
        descriptors.sort();
        let mut threads: Vec<String> = std::fs::read_dir(process.join("task"))
            .unwrap()
            // A thread can end between the listing and the look: a kernel
            // worker does so by itself.
            .filter_map(|entry| std::fs::read_to_string(entry.unwrap().path().join("comm")).ok())
            .map(|name| name.trim().to_owned())
            // The kernel's own workers for an `io_uring`: it starts one
            // when a request would block, names it after the thread that
            // made the ring, and ends it when that thread ends or when it
            // has had nothing to do for a few seconds. How many there are
            // at one moment says nothing about what naos holds.
            .filter(|name| !name.starts_with("iou-"))
            .collect();
        threads.sort();
        let statm = std::fs::read_to_string(process.join("statm")).unwrap();
        let mapped_pages = statm.split(' ').next().unwrap().parse().unwrap();
        Self {
            descriptors,
            threads,
            mapped_pages,
        }
    }
}

/// How many VMs the disk tests below run one after the other.
const VMS: usize = 6;

/// How long one of these tests may take. Twenty boots are a few seconds
/// here, and half a minute under the coverage build with other tests
/// running beside it, which is where one of them ran out of time. The
/// limit in `.config/nextest.toml` for this file is above this one, so
/// that a test that is too slow fails with what the guests said.
const DEADLINE: Duration = Duration::from_secs(150);

/// The flag for the rule under which a guest that resets is booted again.
const REUSABLE: &[&str] = &["--reusable"];

/// A guest that reboots as soon as it is up.
const REBOOTING: &str = "echo booted; reboot -f";

/// Run the same VM over and over in one process, and check that the
/// process holds after `BOOTS` of them exactly what it held after two.
///
/// Two and not one: the second VM's threads are given stacks and the
/// allocator settles, once. From then on nothing may grow.
fn a_vm_gives_back_everything_it_took(name: &str, tap: bool, flags: &[&str]) {
    if !can_run(tap) {
        return;
    }
    let mut naos = Naos::start(name, REBOOTING, REUSABLE, flags);
    naos.wait_for("booted", 2);
    let early = naos.holdings();
    naos.wait_for("booted", BOOTS);
    let late = naos.holdings();
    if early != late {
        naos.fail(&format!(
            "{name}: the process grew.\nafter 2 VMs: {early:#?}\nafter {BOOTS}: {late:#?}"
        ));
    }
    // It is measuring a VM: there are vCPU and device threads to count.
    assert!(early.threads.len() >= 4, "{early:?}");
    assert!(early.mapped_pages > 128 * 256, "{early:?}");
    naos.shutdown();
}

// The same for a guest that is rebooted from outside, with `reboot`, and
// would otherwise have run for ever.
#[test]
fn a_vm_rebooted_from_the_socket_gives_back_everything_it_took() {
    if !can_run(false) {
        return;
    }
    let (image, flags) = disk("leak_reboot", "uring", "buffered");
    let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
    let mut naos = Naos::start("leak_reboot", "echo booted; read line", REUSABLE, &flags);
    let mut holdings = Vec::new();
    for boot in 1..=BOOTS {
        naos.wait_for("booted", boot);
        if boot == 2 || boot == BOOTS {
            holdings.push(naos.holdings());
        }
        // Every other one is rebooted while it is paused.
        if boot % 2 == 0 {
            naos.ctl("pause");
        }
        if boot < BOOTS {
            naos.ctl("reboot");
        }
    }
    if holdings[0] != holdings[1] {
        naos.fail(&format!(
            "the process grew.\nafter 2 VMs: {:#?}\nafter {BOOTS}: {:#?}",
            holdings[0], holdings[1]
        ));
    }
    naos.shutdown();
    let _ = std::fs::remove_file(image);
}

/// A disk image for a leak test, and the flags that attach it.
fn disk(name: &str, engine: &'static str, cache: &'static str) -> (PathBuf, [String; 6]) {
    let image = scratch(&format!("rebuild_e2e_{name}.img"));
    std::fs::write(&image, vec![0_u8; 8 << 20]).unwrap();
    let flags = [
        "--drive".to_owned(),
        image.to_str().unwrap().to_owned(),
        "--drive-engine".to_owned(),
        engine.to_owned(),
        "--drive-cache".to_owned(),
        cache.to_owned(),
    ];
    (image, flags)
}

fn a_vm_with_a_disk_gives_back_everything(engine: &'static str, cache: &'static str, tap: bool) {
    let name = format!("leak_{engine}_{cache}_{tap}");
    let (image, flags) = disk(&name, engine, cache);
    let mut flags: Vec<&str> = flags.iter().map(String::as_str).collect();
    if tap {
        flags.extend(["--tap", TEST_TAP]);
    }
    a_vm_gives_back_everything_it_took(&name, tap, &flags);
    let _ = std::fs::remove_file(image);
}

#[test]
fn a_vm_with_no_devices_gives_back_everything_it_took() {
    a_vm_gives_back_everything_it_took("leak_bare", false, &[]);
}

#[test]
fn a_vm_with_the_test_device_gives_back_everything_it_took() {
    a_vm_gives_back_everything_it_took("leak_test_device", false, &["--virtio-test-device"]);
}

#[test]
fn a_vm_with_an_io_uring_disk_gives_back_everything_it_took() {
    a_vm_with_a_disk_gives_back_everything("uring", "buffered", false);
}

#[test]
fn a_vm_with_a_direct_io_uring_disk_gives_back_everything_it_took() {
    a_vm_with_a_disk_gives_back_everything("uring", "direct", false);
}

#[test]
fn a_vm_with_a_synchronous_disk_gives_back_everything_it_took() {
    a_vm_with_a_disk_gives_back_everything("sync", "buffered", false);
}

#[test]
fn a_vm_with_a_direct_synchronous_disk_gives_back_everything_it_took() {
    a_vm_with_a_disk_gives_back_everything("sync", "direct", false);
}

#[test]
fn a_vm_with_a_network_card_gives_back_everything_it_took() {
    a_vm_gives_back_everything_it_took("leak_tap", true, &["--tap", TEST_TAP]);
}

#[test]
fn a_vm_with_a_network_card_and_an_io_uring_disk_gives_back_everything_it_took() {
    a_vm_with_a_disk_gives_back_everything("uring", "buffered", true);
}

#[test]
fn a_vm_with_a_network_card_and_a_direct_synchronous_disk_gives_back_everything_it_took() {
    a_vm_with_a_disk_gives_back_everything("sync", "direct", true);
}

// A VM that is built again is a working one: each guest finds on the disk
// what the guest before it wrote there, adds to it, and resets.
#[test]
fn each_rebuilt_vm_finds_what_the_last_one_wrote_to_the_disk() {
    if !can_run(false) {
        return;
    }
    for engine in ["uring", "sync"] {
        let name = format!("carry_{engine}");
        let (image, flags) = disk(&name, engine, "buffered");
        let mut bytes = vec![0_u8; 8 << 20];
        bytes[..2].copy_from_slice(b"x\n");
        std::fs::write(&image, bytes).unwrap();
        let flags: Vec<&str> = flags.iter().map(String::as_str).collect();

        // The image has no arithmetic, so the count is a row of letters.
        let script = "mount -t devtmpfs dev /dev; read row < /dev/vda; echo found=$row; \
                      echo x$row | dd of=/dev/vda conv=fsync 2>/dev/null; reboot -f";
        let mut naos = Naos::start(&name, script, REUSABLE, &flags);
        naos.wait_for("found=", VMS);
        let found = naos.lines_starting("found=");
        let expected: Vec<String> = (1..=VMS)
            .map(|n| format!("found={}", "x".repeat(n)))
            .collect();
        assert_eq!(found[..VMS], expected, "{engine}");
        naos.shutdown();
        let _ = std::fs::remove_file(image);
    }
}

// A guest that resets with writes still on their way to the disk: the VM
// is taken apart with requests in flight that no guest will ever collect,
// and that must not hold the teardown up.
#[test]
fn a_vm_is_taken_apart_with_disk_writes_in_flight() {
    if !can_run(false) {
        return;
    }
    for (engine, cache) in [
        ("uring", "buffered"),
        ("uring", "direct"),
        ("sync", "buffered"),
    ] {
        let name = format!("inflight_{engine}_{cache}");
        let (image, flags) = disk(&name, engine, cache);
        std::fs::write(&image, vec![0_u8; 72 << 20]).unwrap();
        let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
        // Four writers of sixteen megabytes each, and a reset a moment
        // after they start.
        let script = "mount -t devtmpfs dev /dev; \
                      for at in 0 4 8 12; do \
                      dd if=/dev/zero of=/dev/vda bs=4M count=4 seek=$at oflag=direct 2>/dev/null & \
                      done; echo writing; reboot -f";
        let mut naos = Naos::start(&name, script, REUSABLE, &flags);
        naos.wait_for("writing", VMS);
        naos.shutdown();
        let _ = std::fs::remove_file(image);
    }
}

// Without the flag nothing has changed: a reset ends naos.
#[test]
fn without_the_flag_a_reset_still_ends_naos() {
    if !can_run(false) {
        return;
    }
    let mut naos = Naos::start("once", REBOOTING, &[], &[]);
    naos.ends_cleanly();
    assert_eq!(naos.lines_starting("booted").len(), 1);
    assert!(!naos.socket.exists());
}

// `stop` is for good, whatever the guest was doing: a guest that resets
// over and over, stopped, is not booted again.
#[test]
fn a_stopped_vm_is_not_booted_again_by_a_reset_it_had_asked_for() {
    if !can_run(false) {
        return;
    }
    for round in 0..5 {
        let mut naos = Naos::start(&format!("stop_reset{round}"), REBOOTING, REUSABLE, &[]);
        naos.wait_for("booted", 2 + round);
        naos.ctl("stop");
        let boots = naos.lines_starting("booted").len();
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(naos.lines_starting("booted").len(), boots);
        // It is stopped, and takes neither of these.
        assert!(
            naos.try_ctl("stop")
                .unwrap_err()
                .contains("the VM has stopped")
        );
        assert!(
            naos.try_ctl("reboot")
                .unwrap_err()
                .contains("the VM has stopped")
        );
        naos.shutdown();
    }
}
