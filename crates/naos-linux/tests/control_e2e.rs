//! End-to-end tests of the control socket: a running naos is asked for its
//! state, paused, resumed and stopped with `naos-linux ctl`, and ended with
//! signals.
//!
//! Like the other end-to-end tests, these run the built binary and skip
//! when `/dev/kvm`, the test kernel or the guest image is missing. The
//! guest's console is in a file, which the tests read while the guest runs.

mod common;

use std::os::unix::fs::{FileExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use common::{GUEST_TIMEOUT_SECS, busybox_initramfs_path, kernel_path, kvm_accessible};

/// Whether everything these tests need is here. Says what is missing.
fn can_run() -> bool {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping control_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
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

/// A path for a control socket, with nothing at it. Not under the target
/// directory, whose path may be longer than a socket's can be.
fn socket_path(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("naos-{}-{name}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

/// A guest that prints its uptime, in hundredths of a second, as fast as
/// its console takes it, for ever: hundreds of lines a second. The image
/// has no `sleep` to slow it with.
const TICKING: &str = "mount -t proc proc /proc; echo ticking; \
                       while true; do read up idle < /proc/uptime; echo tick=$up; done";

/// A guest that waits at its console, where nothing is ever typed.
const IDLE: &str = "echo idle; read line";

/// A running naos with a control socket and its console in a file.
struct Naos {
    child: Child,
    socket: PathBuf,
    log: PathBuf,
    deadline: Instant,
}

impl Naos {
    /// Start a guest that runs `script` as its init. `name` keeps this
    /// test's files apart from other tests'.
    fn start(name: &str, script: &str, flags: &[&str]) -> Self {
        Self::spawn(name, &socket_path(name), "", script, flags)
    }

    /// The same, with `params` added to the kernel's command line.
    fn start_with_params(name: &str, params: &str, script: &str, flags: &[&str]) -> Self {
        Self::spawn(name, &socket_path(name), params, script, flags)
    }

    /// The same, on a socket path that may have something at it.
    fn start_on(name: &str, socket: &Path, script: &str, flags: &[&str]) -> Self {
        Self::spawn(name, socket, "", script, flags)
    }

    fn spawn(name: &str, socket: &Path, params: &str, script: &str, flags: &[&str]) -> Self {
        let log = scratch(&format!("control_e2e_{name}.log"));
        let cmdline = format!(
            "console=ttyS0 reboot=k panic=1 pci=off {params} rdinit=/bin/sh -- -c \"{script}\""
        );
        let child = Command::new(env!("CARGO_BIN_EXE_naos-linux"))
            .args(["--kernel", kernel_path().to_str().unwrap()])
            .args(["--initramfs", busybox_initramfs_path().to_str().unwrap()])
            .args(["--mem", "128", "--cmdline", &cmdline])
            .args(["--console", &format!("file:{}", log.display())])
            .args(["--api-socket", socket.to_str().unwrap()])
            .args(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn naos-linux");
        Self {
            child,
            socket: socket.to_owned(),
            log,
            deadline: Instant::now() + Duration::from_secs(GUEST_TIMEOUT_SECS.parse().unwrap()),
        }
    }

    /// What the guest has printed so far.
    fn console(&self) -> String {
        String::from_utf8_lossy(&std::fs::read(&self.log).unwrap_or_default()).into_owned()
    }

    /// Stop naos and fail the test, showing the console.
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

    /// How many lines the guest has printed that start with `prefix`. The
    /// kernel prints its command line, which holds the guest's script, but
    /// never at the start of a line.
    fn lines_starting(&self, prefix: &str) -> usize {
        let console = self.console();
        console
            .lines()
            .filter(|line| line.starts_with(prefix))
            .count()
    }

    /// Wait until the guest has printed a line that starts with `expected`.
    fn wait_for(&mut self, expected: &str) {
        while self.lines_starting(expected) == 0 {
            if Instant::now() > self.deadline || self.child.try_wait().unwrap().is_some() {
                self.fail(&format!("the guest never printed {expected:?}"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Send one request with `naos-linux ctl`.
    fn ctl(&self, request: &str) -> Output {
        Command::new("timeout")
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
            .expect("failed to spawn naos-linux ctl")
    }

    /// Send a request that must be done.
    fn ok(&mut self, request: &str) -> String {
        let output = self.ctl(request);
        if !output.status.success() {
            let said = String::from_utf8_lossy(&output.stderr).into_owned();
            self.fail(&format!("{request} failed: {:?}: {said}", output.status));
        }
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Send a request that must be refused, and return why it was.
    fn refused(&mut self, request: &str) -> String {
        let output = self.ctl(request);
        if output.status.code() != Some(1) || !output.stdout.is_empty() {
            self.fail(&format!("{request} was not refused: {output:?}"));
        }
        String::from_utf8_lossy(&output.stderr).trim().to_owned()
    }

    /// The state that `info` reports.
    fn state(&mut self) -> String {
        let info: serde_json::Value = serde_json::from_str(&self.ok("info")).unwrap();
        info["state"].as_str().unwrap().to_owned()
    }

    /// Send naos a signal.
    fn signal(&self, signal: libc::c_int) {
        // SAFETY: kill takes no pointers. The child has not been waited
        // for, so its pid is still its own.
        let sent = unsafe { libc::kill(self.child.id().cast_signed(), signal) };
        assert_eq!(sent, 0);
    }

    /// Wait for naos to exit.
    fn wait(&mut self) -> ExitStatus {
        while Instant::now() < self.deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.fail("naos did not exit")
    }

    /// Wait for naos to exit, which it must do with status 0 and with its
    /// socket's file gone.
    fn ends_cleanly(&mut self) {
        let status = self.wait();
        if !status.success() {
            self.fail(&format!("expected a clean exit, got {status:?}"));
        }
        assert!(
            std::fs::symlink_metadata(&self.socket).is_err(),
            "the socket's file was left behind"
        );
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

/// The uptime on a `tick=` line, in hundredths of a second.
fn tick(line: &str) -> Option<u64> {
    let (seconds, hundredths) = line.strip_prefix("tick=")?.split_once('.')?;
    Some(seconds.parse::<u64>().ok()? * 100 + hundredths.trim().parse::<u64>().ok()?)
}

/// The uptime on the last complete `tick=` line of `console`.
fn last_tick(console: &str) -> u64 {
    let complete = &console[..=console.rfind('\n').unwrap()];
    complete.lines().rev().find_map(tick).expect("no tick")
}

// The whole of what the socket is for, in the order a person would try it.
#[test]
fn ctl_reports_pauses_resumes_and_stops_a_guest() {
    if !can_run() {
        return;
    }
    let mut naos = Naos::start("session", IDLE, &[]);
    naos.wait_for("idle");

    // The socket is its owner's alone.
    let socket = std::fs::symlink_metadata(&naos.socket).unwrap();
    assert!(socket.file_type().is_socket());
    assert_eq!(socket.permissions().mode() & 0o777, 0o600);

    let info: serde_json::Value = serde_json::from_str(&naos.ok("info")).unwrap();
    assert_eq!(info["state"], "running");
    assert_eq!(info["config"]["memory_mib"], 128);
    assert_eq!(info["config"]["kernel"], kernel_path().to_str().unwrap());
    assert_eq!(
        info["config"]["console"]["file"],
        naos.log.to_str().unwrap()
    );

    assert_eq!(naos.refused("resume"), "Error: the VM is not paused");
    assert_eq!(naos.ok("pause"), "");
    assert_eq!(naos.state(), "paused");
    assert_eq!(naos.refused("pause"), "Error: the VM is already paused");
    assert_eq!(naos.state(), "paused");
    assert_eq!(naos.ok("resume"), "");
    assert_eq!(naos.state(), "running");

    // What is not a request never leaves `ctl`.
    let output = naos.ctl("reboot");
    assert_eq!(output.status.code(), Some(2), "{output:?}");

    assert_eq!(naos.ok("stop"), "");
    naos.ends_cleanly();

    // With nothing listening, `ctl` says so and fails.
    let output = naos.ctl("info");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        said.contains("Failed to connect to the control socket"),
        "{said}"
    );
}

/// A paused guest prints nothing, for as long as it is paused, and its own
/// clock does not move meanwhile. Resumed, it goes on from where it was.
///
/// `clocksource` is the clock the guest's kernel is told to keep time by.
/// Each needs something different from naos to stand still.
fn a_paused_guest_prints_nothing_and_its_clock_stands_still(clocksource: &str) {
    if !can_run() {
        return;
    }
    let script = format!(
        "mount -t sysfs sys /sys; \
         read clock < /sys/devices/system/clocksource/clocksource0/current_clocksource; \
         echo clock=$clock; {TICKING}"
    );
    let params = format!("clocksource={clocksource}");
    let mut naos = Naos::start_with_params(&format!("ticks_{clocksource}"), &params, &script, &[]);
    naos.wait_for("tick=");
    // KVM's clock is there for every guest. The TSC is only taken where
    // the kernel trusts it, and a guest that falls back is still a test.
    if clocksource == "kvm-clock" && naos.lines_starting("clock=kvm-clock") != 1 {
        naos.fail("the guest is not using KVM's clock");
    }

    // The short one is there because KVM treats a counter set back by less
    // than a second differently from one set back by more.
    for pause in [Duration::from_millis(300), Duration::from_secs(3)] {
        naos.ok("pause");
        // `pause` has returned, so nothing more may come.
        let at_pause = naos.console();
        std::thread::sleep(pause);
        let after = naos.console();
        if after.len() != at_pause.len() {
            let more = after.len() - at_pause.len();
            naos.fail(&format!("the paused guest printed {more} more bytes"));
        }
        let before = last_tick(&at_pause);

        naos.ok("resume");
        // The third complete line that was not there before: the guest
        // may have read its clock for the next line before it was paused.
        let seen = at_pause.matches('\n').count();
        let next = loop {
            let console = naos.console();
            let complete = &console[..=console.rfind('\n').unwrap()];
            if let Some(next) = complete.lines().skip(seen).filter_map(tick).nth(2) {
                break next;
            }
            if Instant::now() > naos.deadline {
                naos.fail("the guest did not go on after resume");
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        // However long the pause was on the host's clock, on the guest's it
        // was the moment between a few lines.
        let moved = next.saturating_sub(before);
        if next < before || moved > 10 {
            naos.fail(&format!(
                "across a pause of {pause:?} the guest's clock went from {before} to {next} \
                 hundredths of a second"
            ));
        }
    }

    // It is still running at full speed: a second of host time is about a
    // second of the guest's.
    let start = last_tick(&naos.console());
    std::thread::sleep(Duration::from_secs(1));
    let ran = last_tick(&naos.console()) - start;
    if !(70..=150).contains(&ran) {
        naos.fail(&format!(
            "the guest's clock moved {ran} hundredths in one second"
        ));
    }

    naos.ok("stop");
    naos.ends_cleanly();
}

#[test]
fn a_paused_guest_on_the_tsc_prints_nothing_and_its_clock_stands_still() {
    a_paused_guest_prints_nothing_and_its_clock_stands_still("tsc");
}

#[test]
fn a_paused_guest_on_kvm_clock_prints_nothing_and_its_clock_stands_still() {
    a_paused_guest_prints_nothing_and_its_clock_stands_still("kvm-clock");
}

/// A disk image of `mib` MiB in which every byte is `0xAA`.
fn marked_image(name: &str, mib: usize) -> PathBuf {
    let path = scratch(name);
    std::fs::write(&path, vec![0xAA_u8; mib << 20]).unwrap();
    path
}

/// The size of the disk in the write test, and how much of it the guest
/// overwrites with zeros, from its start.
const DISK_MIB: usize = 72;
const WRITTEN_MIB: usize = 64;

/// A write that is under way when `pause` arrives is finished before
/// `pause` returns, nothing is written while the guest is paused, and the
/// rest is written after `resume`.
///
/// The guest has four writers going at once, each handing the device four
/// megabytes at a time, so that at any moment the device has a queue of
/// requests it has been given and not yet done.
fn disk_writes_stop_at_a_pause_and_are_whole_after_resume(engine: &str, cache: &str) {
    if !can_run() {
        return;
    }
    let name = format!("write_{engine}_{cache}");
    let image = marked_image(&format!("control_e2e_{name}.img"), DISK_MIB);
    // Direct, so that the guest's writes go to the device as they are
    // made. Each writer has its own sixteen megabytes.
    let script = "mount -t devtmpfs dev /dev; echo writing; \
                  for at in 0 4 8 12; do \
                  dd if=/dev/zero of=/dev/vda bs=4M count=4 seek=$at oflag=direct 2>/dev/null & \
                  done; wait; echo written; read line";
    let flags = [
        "--drive",
        image.to_str().unwrap(),
        "--drive-engine",
        engine,
        "--drive-cache",
        cache,
    ];
    let mut naos = Naos::start(&name, script, &flags);
    naos.wait_for("writing");

    // In blocks of 4 KiB, which is as small as the guest's writes get.
    let zeros = |bytes: &[u8]| bytes.chunks(4096).filter(|block| block[0] == 0).count() * 4096;
    let mut paused_mid_write = 0;
    while naos.lines_starting("written") == 0 {
        naos.ok("pause");
        // The host's file as it is now, and a moment later.
        let at_pause = std::fs::read(&image).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let later = std::fs::read(&image).unwrap();
        if later != at_pause {
            naos.fail(&format!(
                "{name}: the disk went from {} to {} bytes written while paused",
                zeros(&at_pause),
                zeros(&later)
            ));
        }
        if (1..WRITTEN_MIB << 20).contains(&zeros(&at_pause)) {
            paused_mid_write += 1;
        }
        naos.ok("resume");
        if Instant::now() > naos.deadline {
            naos.fail(&format!("{name}: the write never finished"));
        }
        // Let the guest get somewhere before the next one.
        std::thread::sleep(Duration::from_millis(5));
    }
    // Otherwise this test saw nothing.
    assert!(
        paused_mid_write > 0,
        "{name}: no pause fell inside the write"
    );

    // Everything the guest wrote, and nothing else.
    naos.ok("pause");
    let bytes = std::fs::read(&image).unwrap();
    let (written, rest) = bytes.split_at(WRITTEN_MIB << 20);
    assert!(
        written.iter().all(|byte| *byte == 0),
        "{name}: a write is missing"
    );
    assert!(
        rest.iter().all(|byte| *byte == 0xAA),
        "{name}: a write went astray"
    );
    naos.ok("stop");
    naos.ends_cleanly();
    let _ = std::fs::remove_file(&image);
}

#[test]
fn io_uring_writes_stop_at_a_pause_and_are_whole_after_resume() {
    disk_writes_stop_at_a_pause_and_are_whole_after_resume("uring", "buffered");
}

#[test]
fn direct_io_uring_writes_stop_at_a_pause_and_are_whole_after_resume() {
    disk_writes_stop_at_a_pause_and_are_whole_after_resume("uring", "direct");
}

#[test]
fn synchronous_writes_stop_at_a_pause_and_are_whole_after_resume() {
    disk_writes_stop_at_a_pause_and_are_whole_after_resume("sync", "buffered");
}

/// How many bytes of the image the guest has overwritten with zeros, from
/// its start. Everything after them must still be the marks.
fn zeroed_bytes(image: &Path) -> usize {
    let bytes = std::fs::read(image).unwrap();
    let zeros = bytes.iter().take_while(|byte| **byte == 0).count();
    assert!(
        bytes[zeros..].iter().all(|byte| *byte == 0xAA),
        "the image has something other than the guest's zeros and then the marks"
    );
    zeros
}

// After a pause the disk still does what the guest asks of it.
#[test]
fn the_disk_works_after_a_pause() {
    if !can_run() {
        return;
    }
    let image = marked_image("control_e2e_after.img", 8);
    // The guest writes the disk's first megabyte once, and then its second
    // over and over, saying so each time.
    let script = "mount -t devtmpfs dev /dev; \
                  dd if=/dev/zero of=/dev/vda bs=1M count=1 oflag=direct && echo first-done; \
                  mount -t proc proc /proc; \
                  while true; do read up idle < /proc/uptime; \
                  dd if=/dev/zero of=/dev/vda bs=1M count=1 seek=1 oflag=direct 2>/dev/null \
                  && echo wrote=$up; done";
    let mut naos = Naos::start("after", script, &["--drive", image.to_str().unwrap()]);
    naos.wait_for("first-done");
    naos.wait_for("wrote=");

    naos.ok("pause");
    std::thread::sleep(Duration::from_secs(1));
    // While it is paused, put the marks back over what the guest keeps
    // writing.
    let disk = std::fs::OpenOptions::new()
        .write(true)
        .open(&image)
        .unwrap();
    disk.write_all_at(&vec![0xAA_u8; 1 << 20], 1 << 20).unwrap();
    drop(disk);
    let lines_at_pause = naos.lines_starting("wrote=");
    naos.ok("resume");

    // The guest writes it again, several times over.
    let deadline = Instant::now() + Duration::from_secs(10);
    while naos.lines_starting("wrote=") < lines_at_pause + 3 {
        if Instant::now() > deadline {
            naos.fail("the disk did nothing after resume");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    naos.ok("pause");
    assert_eq!(zeroed_bytes(&image), 2 << 20);
    naos.ok("stop");
    naos.ends_cleanly();
    let _ = std::fs::remove_file(&image);
}

// The plug can be pulled on a paused guest, and on a running one, and
// `shutdown` ends naos from either state too.
#[test]
fn stop_and_shutdown_end_naos_whether_or_not_the_guest_is_paused() {
    if !can_run() {
        return;
    }
    for (name, pause, request) in [
        ("stop_running", false, "stop"),
        ("stop_paused", true, "stop"),
        ("shutdown_running", false, "shutdown"),
        ("shutdown_paused", true, "shutdown"),
    ] {
        let mut naos = Naos::start(name, TICKING, &[]);
        naos.wait_for("tick=");
        if pause {
            naos.ok("pause");
        }
        let asked = Instant::now();
        assert_eq!(naos.ok(request), "", "{name}");
        naos.ends_cleanly();
        // Not a request to the guest, which would never have answered.
        assert!(asked.elapsed() < Duration::from_secs(5), "{name}");
    }
}

// Two naos processes cannot share a socket, the one that was there first
// is not disturbed, and a socket left by a naos that was killed is taken
// over.
#[test]
fn a_socket_belongs_to_one_naos_at_a_time() {
    if !can_run() {
        return;
    }
    let mut first = Naos::start("first", IDLE, &[]);
    first.wait_for("idle");

    let mut second = Naos::start_on("second", &first.socket.clone(), IDLE, &[]);
    let status = second.wait();
    assert_eq!(status.code(), Some(1), "{status:?}");
    let mut said = String::new();
    std::io::Read::read_to_string(second.child.stderr.as_mut().unwrap(), &mut said).unwrap();
    assert!(said.contains("Something is already listening on"), "{said}");
    // It stopped before it had a guest.
    assert_eq!(second.console(), "");
    // Its `Drop` must not remove the first one's socket.
    second.socket = socket_path("second-none");
    drop(second);

    assert_eq!(first.state(), "running");

    // Killed where it stands, the first leaves its file.
    first.signal(libc::SIGKILL);
    first.wait();
    assert!(std::fs::symlink_metadata(&first.socket).is_ok());

    let mut third = Naos::start_on("third", &first.socket.clone(), IDLE, &[]);
    third.wait_for("idle");
    assert_eq!(third.state(), "running");
    third.ok("shutdown");
    third.ends_cleanly();
}

// A guest that stops by itself still ends naos when there is a socket, and
// a client that is connected and saying nothing does not hold that up.
#[test]
fn a_guest_that_reboots_ends_naos_and_removes_the_socket() {
    if !can_run() {
        return;
    }
    // The guest reboots by itself after printing a thousand lines, which
    // leaves time to connect.
    let script = "echo started; for a in 0 1 2 3 4 5 6 7 8 9; do for b in 0 1 2 3 4 5 6 7 8 9; \
                  do for c in 0 1 2 3 4 5 6 7 8 9; do echo line-$a$b$c; done; done; done; \
                  reboot -f";
    let mut naos = Naos::start("reboot", script, &[]);
    naos.wait_for("started");
    let silent = UnixStream::connect(&naos.socket).unwrap();
    let mut half = UnixStream::connect(&naos.socket).unwrap();
    std::io::Write::write_all(&mut half, b"{\"request\": ").unwrap();

    naos.ends_cleanly();
    assert_eq!(naos.lines_starting("line-999"), 1);
    drop((silent, half));
}

// `SIGTERM` is how a service manager stops a process, and `SIGINT` is
// Ctrl-C at a terminal that is not in raw mode, which is what a console in
// a file leaves it. Both end naos in good order, running or paused.
#[test]
fn sigterm_and_sigint_end_naos_in_good_order() {
    if !can_run() {
        return;
    }
    for (name, signal, pause) in [
        ("sigterm", libc::SIGTERM, false),
        ("sigint", libc::SIGINT, false),
        ("sigterm_paused", libc::SIGTERM, true),
    ] {
        let mut naos = Naos::start(name, TICKING, &[]);
        naos.wait_for("tick=");
        if pause {
            naos.ok("pause");
        }
        naos.signal(signal);
        naos.ends_cleanly();
    }
}

// The first signal asks. If naos cannot answer, the second kills it, so
// that a person or a service manager is never left with only `SIGKILL`.
// Here naos cannot answer because the guest's output goes to a pipe that
// nobody reads: the vCPU thread is stuck writing to it, and the control
// thread is waiting for the vCPU thread.
#[test]
fn a_second_signal_kills_a_naos_that_cannot_end_in_good_order() {
    if !can_run() {
        return;
    }
    let cmdline =
        format!("console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/sh -- -c \"{TICKING}\"");
    let mut naos = Command::new(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel_path().to_str().unwrap()])
        .args(["--initramfs", busybox_initramfs_path().to_str().unwrap()])
        .args(["--mem", "128", "--cmdline", &cmdline])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn naos-linux");
    let signal = |naos: &Child, signal| {
        // SAFETY: kill takes no pointers. The child has not been waited
        // for, so its pid is still its own.
        assert_eq!(unsafe { libc::kill(naos.id().cast_signed(), signal) }, 0);
    };
    // Long enough for the boot's output alone to fill the pipe.
    std::thread::sleep(Duration::from_secs(3));

    signal(&naos, libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(500));
    let stuck = naos.try_wait().unwrap().is_none();
    signal(&naos, libc::SIGTERM);
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = naos.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = naos.kill();
            let _ = naos.wait();
            panic!("two signals did not end naos");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // If the first had been enough, this test tested nothing.
    assert!(stuck, "naos ended at the first signal: {status:?}");
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(libc::SIGTERM),
        "{status:?}"
    );
}

// A signal that arrives while naos is still setting the guest up is not
// lost. The socket is made before the VM is, so its file says that naos
// has got as far as catching signals.
#[test]
fn a_signal_during_startup_ends_naos() {
    if !can_run() {
        return;
    }
    for _ in 0..10 {
        let mut naos = Naos::start("early", TICKING, &[]);
        while std::fs::symlink_metadata(&naos.socket).is_err() {
            assert!(Instant::now() < naos.deadline, "no socket");
            std::thread::yield_now();
        }
        naos.signal(libc::SIGTERM);
        naos.ends_cleanly();
    }
}
