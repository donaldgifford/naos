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
        let console = format!("file:{}", log.display());
        let (kernel, initramfs) = (kernel_path(), busybox_initramfs_path());
        let mut args = vec![
            "--kernel",
            kernel.to_str().unwrap(),
            "--initramfs",
            initramfs.to_str().unwrap(),
            "--mem",
            "128",
            "--cmdline",
            &cmdline,
            "--console",
            &console,
        ];
        args.extend_from_slice(flags);
        Self::launch(socket, log, &args)
    }

    /// Start naos with no VM: only a socket, and `flags`. A VM made later
    /// from `definition` prints to the log named for `name`.
    fn start_empty(name: &str, flags: &[&str]) -> Self {
        let log = scratch(&format!("control_e2e_{name}.log"));
        let mut naos = Self::launch(&socket_path(name), log, flags);
        while std::fs::symlink_metadata(&naos.socket).is_err() {
            if Instant::now() > naos.deadline || naos.child.try_wait().unwrap().is_some() {
                naos.fail("naos made no socket");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        naos
    }

    /// Start naos with a socket at `socket` and `args`, and nothing else.
    fn launch(socket: &Path, log: PathBuf, args: &[&str]) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_naos-linux"))
            .args(["--api-socket", socket.to_str().unwrap()])
            .args(args)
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

    /// Write a definition file for a guest that runs `script` with `mib`
    /// of memory and its console in this naos's log, and return its path.
    fn definition(&self, name: &str, script: &str, mib: u32) -> PathBuf {
        let definition = serde_json::json!({
            "kernel": kernel_path(),
            "initramfs": busybox_initramfs_path(),
            "cmdline": format!(
                "console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/sh -- -c \"{script}\""
            ),
            "memory_mib": mib,
            "console": { "file": self.log },
        });
        let file = scratch(&format!("control_e2e_{name}.json"));
        std::fs::write(&file, definition.to_string()).unwrap();
        file
    }

    /// The whole of what `info` reports.
    fn info(&mut self) -> serde_json::Value {
        serde_json::from_str(&self.ok("info")).unwrap()
    }

    /// Wait until `info` reports `state`.
    fn wait_for_state(&mut self, state: &str) {
        while self.state() != state {
            if Instant::now() > self.deadline {
                self.fail(&format!("the VM never became {state}"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Send `ctl create` with the definition in `file`.
    fn create(&self, file: &Path) -> Output {
        self.ctl_with(&["create", file.to_str().unwrap()])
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
        self.ctl_with(&[request])
    }

    /// Run `naos-linux ctl` with `words` after the socket.
    fn ctl_with(&self, words: &[&str]) -> Output {
        Command::new("timeout")
            .arg(GUEST_TIMEOUT_SECS)
            .arg(env!("CARGO_BIN_EXE_naos-linux"))
            .args(["ctl", "--api-socket", self.socket.to_str().unwrap()])
            .args(words)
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
    assert_eq!(info["rule"], "one-shot");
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
    let output = naos.ctl("restart");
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
///
/// A run in which no pause fell inside the write has shown nothing of
/// this, and is no failure of the VMM: a fast host can finish the write
/// before the first pause is asked for. Such a run is made again, a few
/// times. Everything else is checked in every run.
fn disk_writes_stop_at_a_pause_and_are_whole_after_resume(engine: &str, cache: &str) {
    if !can_run() {
        return;
    }
    let name = format!("write_{engine}_{cache}");
    for run in 1..=WRITE_RUNS {
        if a_write_is_paused_and_is_whole(&name, engine, cache) > 0 {
            return;
        }
        eprintln!("{name}: no pause fell inside the write, in run {run}");
    }
    panic!("{name}: no pause fell inside the write in {WRITE_RUNS} runs");
}

/// How many times the write test is run for a pause to fall inside the
/// write.
const WRITE_RUNS: usize = 5;

/// One run of the write test. It returns how many pauses fell inside the
/// write.
fn a_write_is_paused_and_is_whole(name: &str, engine: &str, cache: &str) -> usize {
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
    let mut naos = Naos::start(name, script, &flags);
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
    paused_mid_write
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

/// Wait until a pipe that naos writes the guest's output to, and nobody
/// reads, is full: the vCPU thread is then stuck writing to it.
///
/// The pipe holds some tens of kilobytes, the guest never stops printing,
/// and what is in the pipe stops growing only when there is no more room.
/// How long that takes depends on how fast the host is, so it is measured
/// and not guessed.
fn wait_until_full(pipe: &std::process::ChildStdout) {
    let pipe = std::os::fd::AsRawFd::as_raw_fd(pipe);
    let unread = || {
        let mut bytes: libc::c_int = 0;
        // SAFETY: FIONREAD writes one int through the pointer, which is
        // to a live int, and the descriptor is the child's open pipe.
        let rc = unsafe { libc::ioctl(pipe, libc::FIONREAD, &raw mut bytes) };
        assert_eq!(rc, 0);
        bytes
    };
    let full_by = Instant::now() + Duration::from_secs(GUEST_TIMEOUT_SECS.parse().unwrap());
    let mut last = (unread(), Instant::now());
    while last.0 < 4096 || last.1.elapsed() < Duration::from_millis(500) {
        assert!(Instant::now() < full_by, "the pipe never filled");
        std::thread::sleep(Duration::from_millis(20));
        let now = unread();
        if now != last.0 {
            last = (now, Instant::now());
        }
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
    wait_until_full(naos.stdout.as_ref().unwrap());

    signal(&naos, libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(500));
    let stuck = naos.try_wait().unwrap().is_none();
    // If the first had been enough, this test tested nothing.
    assert!(stuck, "naos ended at the first signal");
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

/// Why a one-shot VMM refuses the two requests that are a reusable one's.
const ONE_SHOT: &str = "Error: this is a one-shot VMM: start naos with --reusable for this";

/// A guest that says its name and how much memory it has, and then waits.
fn named(name: &str) -> String {
    format!(
        "mount -t proc proc /proc; read label kb unit < /proc/meminfo; echo $label $kb; \
         echo name={name}; read line"
    )
}

/// What a `ctl` that was refused said.
fn why(output: &Output) -> String {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

// A reusable VMM outlives its VMs. A guest that halts leaves a stopped VM
// and a living process, the stopped VM is deleted, and a second, different
// VM is created and booted in the same process.
#[test]
fn a_reusable_naos_keeps_a_halted_vm_and_then_runs_a_different_one() {
    if !can_run() {
        return;
    }
    let mut naos = Naos::start("halts", "echo first-up; poweroff -f", &["--reusable"]);
    naos.wait_for("first-up");
    naos.wait_for_state("stopped");

    // The process is there, with its socket and the VM's definition.
    assert!(naos.child.try_wait().unwrap().is_none());
    let info = naos.info();
    assert_eq!(info["rule"], "reusable");
    assert_eq!(info["config"]["memory_mib"], 128);
    // A stopped VM takes none of these.
    assert_eq!(naos.refused("stop"), "Error: the VM has stopped");
    assert_eq!(naos.refused("pause"), "Error: the VM has stopped");
    let again = "Error: the VM has stopped: delete it and create it again";
    assert_eq!(naos.refused("start"), again);
    assert_eq!(naos.refused("reboot"), again);
    let second = naos.definition("second", &named("second"), 96);
    assert_eq!(
        why(&naos.create(&second)),
        "Error: there is a stopped VM: delete it before creating another"
    );
    assert_eq!(naos.state(), "stopped");

    naos.ok("delete");
    let info = naos.info();
    assert_eq!(info["state"], "deleted");
    assert_eq!(info["status"], "none");
    assert_eq!(info["config"], serde_json::Value::Null);
    assert_eq!(naos.refused("delete"), "Error: there is no VM");
    assert_eq!(naos.refused("start"), "Error: there is no VM");

    // A different VM: less memory, another script.
    let created = naos.create(&second);
    assert!(created.status.success(), "{created:?}");
    let info = naos.info();
    assert_eq!(info["state"], "created");
    assert_eq!(info["config"]["memory_mib"], 96);
    assert_eq!(naos.lines_starting("name=second"), 0);
    assert_eq!(why(&naos.create(&second)), "Error: there is already a VM");
    assert_eq!(naos.refused("stop"), "Error: the VM has not been started");
    assert_eq!(naos.refused("reboot"), "Error: the VM has not been started");

    naos.ok("start");
    naos.wait_for("name=second");
    assert_eq!(naos.state(), "running");
    assert_eq!(naos.refused("start"), "Error: the VM is already running");
    assert_eq!(
        naos.refused("delete"),
        "Error: stop the VM before deleting it"
    );
    // It has the second definition's memory, less what the kernel keeps.
    let console = naos.console();
    let memory: u64 = console
        .lines()
        .rfind(|line| line.starts_with("MemTotal:"))
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap()
        .parse()
        .unwrap();
    assert!((70_000..98_304).contains(&memory), "{memory} kB");

    // `stop` ends the VM and not the process.
    naos.ok("stop");
    assert_eq!(naos.state(), "stopped");
    assert!(naos.child.try_wait().unwrap().is_none());
    naos.ok("shutdown");
    naos.ends_cleanly();
}

// `reboot` stops the guest and starts it again from its definition, in the
// same process, and the new guest finds what the old one wrote to the disk.
// It does so to a paused guest too.
#[test]
fn reboot_from_the_socket_starts_the_guest_again_with_its_disk() {
    if !can_run() {
        return;
    }
    let image = scratch("control_e2e_reboot.img");
    let mut bytes = vec![0_u8; 8 << 20];
    bytes[..2].copy_from_slice(b"x\n");
    std::fs::write(&image, bytes).unwrap();
    // The image has no arithmetic, so the count is a row of letters.
    let script = "mount -t devtmpfs dev /dev; read row < /dev/vda; echo found=$row; \
                  echo x$row | dd of=/dev/vda conv=fsync 2>/dev/null; echo ready; read line";
    let flags = ["--reusable", "--drive", image.to_str().unwrap()];
    let mut naos = Naos::start("reboot_request", script, &flags);

    for boot in 1..=4 {
        while naos.lines_starting("ready") < boot {
            if Instant::now() > naos.deadline {
                naos.fail(&format!("boot {boot} never came"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(naos.state(), "running");
        if boot % 2 == 0 {
            naos.ok("pause");
        }
        if boot < 4 {
            assert_eq!(naos.ok("reboot"), "");
        }
    }
    let console = naos.console();
    let found: Vec<&str> = console
        .lines()
        .filter(|line| line.starts_with("found="))
        .map(str::trim_end)
        .collect();
    assert_eq!(found, ["found=x", "found=xx", "found=xxx", "found=xxxx"]);
    // The same process throughout.
    assert!(naos.child.try_wait().unwrap().is_none());
    naos.ok("shutdown");
    naos.ends_cleanly();
    let _ = std::fs::remove_file(image);
}

// A naos started with no VM waits for one: `create` gives it a definition
// and `start` starts it.
#[test]
fn a_naos_started_empty_is_given_a_vm_with_create_and_start() {
    if !can_run() {
        return;
    }
    let mut naos = Naos::start_empty("empty", &["--reusable"]);
    let info = naos.info();
    assert_eq!(info["state"], "empty");
    assert_eq!(info["config"], serde_json::Value::Null);
    for request in ["start", "pause", "resume", "stop", "reboot", "delete"] {
        assert_eq!(naos.refused(request), "Error: there is no VM", "{request}");
    }

    // A definition that is not one is refused by `ctl`, against the file,
    // and nothing reaches naos.
    let bad = scratch("control_e2e_empty_bad.json");
    std::fs::write(&bad, r#"{"kernel": "/k", "cpus": 2}"#).unwrap();
    let said = why(&naos.create(&bad));
    assert!(said.contains("control_e2e_empty_bad.json"), "{said}");
    assert!(why(&naos.ctl_with(&["create"])).contains("create needs a definition file"));
    assert!(why(&naos.ctl_with(&["start", bad.to_str().unwrap()])).contains("only create"));
    assert_eq!(naos.state(), "empty");

    // A definition that reads as one and breaks one of a definition's
    // rules is refused by naos, which is where it is checked.
    let wrong = scratch("control_e2e_empty_wrong.json");
    let json = r#"{"kernel": "/k", "net": {"tap": "t", "address": "10.0.0.2/24",
        "gateway": "10.9.9.9"}}"#;
    std::fs::write(&wrong, json).unwrap();
    let said = why(&naos.create(&wrong));
    assert!(
        said.starts_with("Error: not a definition: net.gateway"),
        "{said}"
    );
    assert_eq!(naos.state(), "empty");

    // A kernel that is not there: the definition is taken, the start fails
    // and says why, and the VM stays created, with the reason in `info`.
    let missing = scratch("control_e2e_empty_missing.json");
    std::fs::write(&missing, r#"{"kernel": "/no/such/kernel"}"#).unwrap();
    assert!(naos.create(&missing).status.success());
    assert_eq!(naos.info()["status"], "none");
    let said = naos.refused("start");
    assert!(said.contains("/no/such/kernel"), "{said}");
    let info = naos.info();
    assert_eq!(info["state"], "created");
    assert_eq!(info["status"], "error");
    assert_eq!(format!("Error: {}", info["error"].as_str().unwrap()), said);
    assert_eq!(info["config"]["kernel"], "/no/such/kernel");

    // The way on is to delete it and create one that can be started, in
    // the same naos.
    naos.ok("delete");
    let info = naos.info();
    assert_eq!(info["state"], "deleted");
    assert_eq!(info["status"], "none");
    assert_eq!(info["error"], serde_json::Value::Null);
    let definition = naos.definition("empty", &named("from-create"), 96);
    assert!(naos.create(&definition).status.success());
    assert_eq!(naos.lines_starting("name="), 0);
    naos.ok("start");
    naos.wait_for("name=from-create");
    assert_eq!(naos.state(), "running");
    naos.ok("shutdown");
    naos.ends_cleanly();
}

// A one-shot VMM takes one VM in its life, whatever it is asked: a second
// `create`, `reboot` and `delete` are each refused, and the VM it has is
// not disturbed.
#[test]
fn a_one_shot_naos_takes_one_vm_and_no_more() {
    if !can_run() {
        return;
    }
    // Started empty, with no `--reusable`.
    let mut naos = Naos::start_empty("one_shot", &[]);
    let info = naos.info();
    assert_eq!(info["state"], "empty");
    assert_eq!(info["rule"], "one-shot");
    assert_eq!(naos.refused("reboot"), ONE_SHOT);
    assert_eq!(naos.refused("delete"), ONE_SHOT);

    let first = naos.definition("one_shot", TICKING, 96);
    let other = naos.definition("one_shot_other", &named("other"), 128);
    assert!(naos.create(&first).status.success());
    assert_eq!(why(&naos.create(&other)), "Error: there is already a VM");
    assert_eq!(naos.refused("reboot"), ONE_SHOT);
    // Not even of a VM that has not been started: with it gone, a one-shot
    // VMM could take no other.
    assert_eq!(naos.refused("delete"), ONE_SHOT);
    assert_eq!(naos.state(), "created");
    naos.ok("start");
    naos.wait_for("tick=");

    let before = naos.info();
    assert_eq!(why(&naos.create(&other)), "Error: there is already a VM");
    assert_eq!(naos.refused("reboot"), ONE_SHOT);
    assert_eq!(naos.refused("delete"), ONE_SHOT);
    assert_eq!(naos.refused("start"), "Error: the VM is already running");
    // Nothing changed: the same state and definition, and the same guest,
    // which is still printing.
    assert_eq!(naos.info(), before);
    assert_eq!(before["config"]["memory_mib"], 96);
    let ticks = naos.lines_starting("tick=");
    std::thread::sleep(Duration::from_millis(200));
    assert!(naos.lines_starting("tick=") > ticks);
    assert_eq!(naos.lines_starting("name=other"), 0);
    assert_eq!(naos.lines_starting("ticking"), 1);

    // Paused, the same.
    naos.ok("pause");
    assert_eq!(naos.refused("reboot"), ONE_SHOT);
    assert_eq!(naos.refused("delete"), ONE_SHOT);
    assert_eq!(naos.state(), "paused");

    // Its VM stopped, a one-shot VMM ends: there is no second VM to ask
    // for.
    naos.ok("stop");
    naos.ends_cleanly();
}

// Started empty and given a guest that resets, a one-shot VMM ends with
// that guest, as one started with a definition does.
#[test]
fn a_one_shot_naos_started_empty_ends_when_its_guest_resets() {
    if !can_run() {
        return;
    }
    let mut naos = Naos::start_empty("one_shot_reset", &[]);
    let definition = naos.definition("one_shot_reset", "echo up; reboot -f", 96);
    assert!(naos.create(&definition).status.success());
    naos.ok("start");
    naos.ends_cleanly();
    assert_eq!(naos.lines_starting("up"), 1);
}

// What naos is started with has to leave it something to do, and a flag
// that describes a VM has to have a VM to describe.
#[test]
fn starting_with_nothing_to_do_is_refused() {
    let naos = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_naos-linux"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let output = naos(&[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("Nothing to do: give a VM to run"), "{said}");

    let unused = socket_path("unused");
    let output = naos(&["--mem", "64", "--api-socket", unused.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("--mem describes a VM"), "{said}");
    assert!(!unused.exists());

    // A reusable VMM with no socket could never be told to end.
    let output = naos(&["--reusable", "--kernel", "/k"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
}

// A reusable naos ends on a signal whatever it holds: no VM, one that was
// never booted, a running one, a paused one, a stopped one. It ends in good
// order, with its socket removed.
#[test]
fn a_signal_ends_a_reusable_naos_whatever_it_holds() {
    if !can_run() {
        return;
    }
    for (holding, signal) in [
        ("empty", libc::SIGTERM),
        ("created", libc::SIGINT),
        ("running", libc::SIGTERM),
        ("paused", libc::SIGINT),
        ("stopped", libc::SIGTERM),
    ] {
        let name = format!("reusable_signal_{holding}");
        let mut naos = Naos::start_empty(&name, &["--reusable"]);
        if holding != "empty" {
            let definition = naos.definition(&name, TICKING, 96);
            assert!(naos.create(&definition).status.success());
        }
        if !matches!(holding, "empty" | "created") {
            naos.ok("start");
            naos.wait_for("tick=");
        }
        match holding {
            "paused" => drop(naos.ok("pause")),
            "stopped" => drop(naos.ok("stop")),
            _ => {}
        }
        assert_eq!(naos.state(), holding);
        naos.signal(signal);
        naos.ends_cleanly();
        assert!(!naos.socket.exists(), "{holding}");
    }

    // One-shot and empty, the same.
    let mut naos = Naos::start_empty("one_shot_signal_empty", &[]);
    naos.signal(libc::SIGTERM);
    naos.ends_cleanly();
    assert!(!naos.socket.exists());
}

// A `reboot` that stops the VM and then cannot boot it says that it did
// both, and leaves a stopped VM in a living process.
#[test]
fn a_reboot_that_cannot_boot_again_leaves_a_stopped_vm_and_says_so() {
    if !can_run() {
        return;
    }
    // The kernel is a copy, so that it can be taken away.
    let kernel = scratch("control_e2e_reboot_fails.vmlinux");
    std::fs::copy(kernel_path(), &kernel).unwrap();
    let mut naos = Naos::start_empty("reboot_fails", &["--reusable"]);
    let definition = serde_json::json!({
        "kernel": kernel,
        "initramfs": busybox_initramfs_path(),
        "cmdline": format!(
            "console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/sh -- -c \"{TICKING}\""
        ),
        "memory_mib": 96,
        "console": { "file": naos.log },
    });
    let file = scratch("control_e2e_reboot_fails.json");
    std::fs::write(&file, definition.to_string()).unwrap();
    assert!(naos.create(&file).status.success());
    naos.ok("start");
    naos.wait_for("tick=");

    std::fs::remove_file(&kernel).unwrap();
    let said = naos.refused("reboot");
    assert!(
        said.starts_with("Error: the VM was stopped and could not be started again: "),
        "{said}"
    );
    assert!(said.contains("control_e2e_reboot_fails.vmlinux"), "{said}");
    let info = naos.info();
    assert_eq!(info["state"], "stopped");
    assert_eq!(info["status"], "error");
    assert_eq!(format!("Error: {}", info["error"].as_str().unwrap()), said);
    assert!(naos.child.try_wait().unwrap().is_none());
    naos.ok("shutdown");
    naos.ends_cleanly();
}

// A guest that resets and cannot be started again, its kernel having gone,
// leaves a stopped VM in a living process, and `info` says why.
#[test]
fn a_guest_that_resets_and_cannot_start_again_is_stopped_with_an_error() {
    if !can_run() {
        return;
    }
    let kernel = scratch("control_e2e_reset_fails.vmlinux");
    std::fs::copy(kernel_path(), &kernel).unwrap();
    let mut naos = Naos::start_empty("reset_fails", &["--reusable"]);
    // The guest gives the test two seconds, and then resets.
    let definition = serde_json::json!({
        "kernel": kernel,
        "initramfs": busybox_initramfs_path(),
        "cmdline": "console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/sh -- -c \
                    \"echo up; read -t 2 line; echo down; reboot -f\"",
        "memory_mib": 96,
        "console": { "file": naos.log },
    });
    let file = scratch("control_e2e_reset_fails.json");
    std::fs::write(&file, definition.to_string()).unwrap();
    assert!(naos.create(&file).status.success());
    naos.ok("start");
    naos.wait_for("up");
    assert_eq!(naos.info()["status"], "none");
    let watcher = Watcher::attach(&naos.socket);
    watcher.sees(&["running"]);
    std::fs::remove_file(&kernel).unwrap();

    // A watcher is told once that the VM is stopped, and the reason comes
    // with it: there is no moment at which it looks like a guest that
    // halted with nothing wrong.
    watcher.sees(&["stopping", "starting"]);
    let (_, told) = watcher.next().unwrap();
    assert_eq!(told["state"], "stopped");
    assert_eq!(told["status"], "error");

    naos.wait_for_state("stopped");
    let info = naos.info();
    assert_eq!(info, told);
    assert_eq!(info["status"], "error");
    let error = info["error"].as_str().unwrap();
    assert!(
        error.starts_with("the guest reset and could not be started again: "),
        "{error}"
    );
    assert!(error.contains("control_e2e_reset_fails.vmlinux"), "{error}");
    assert_eq!(naos.lines_starting("up"), 1);
    assert!(naos.child.try_wait().unwrap().is_none());

    // Deleting it clears the error with it.
    naos.ok("delete");
    assert_eq!(naos.info()["status"], "none");
    naos.ok("shutdown");
    naos.ends_cleanly();
}

// While a VM's threads are being stopped, `info` says `stopping`. Here the
// stop is made to take as long as the test likes: the guest's output goes
// to a pipe that nobody reads, so the vCPU thread is stuck writing to it,
// and the control thread waits for the vCPU thread until the test reads.
#[test]
fn info_says_stopping_while_a_vm_is_being_stopped() {
    if !can_run() {
        return;
    }
    let socket = socket_path("stopping");
    let cmdline =
        format!("console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/sh -- -c \"{TICKING}\"");
    let mut naos = Command::new(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel_path().to_str().unwrap()])
        .args(["--initramfs", busybox_initramfs_path().to_str().unwrap()])
        .args(["--mem", "128", "--cmdline", &cmdline])
        .args(["--api-socket", socket.to_str().unwrap(), "--reusable"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn naos-linux");
    let ctl = |request: &str| {
        Command::new(env!("CARGO_BIN_EXE_naos-linux"))
            .args(["ctl", "--api-socket", socket.to_str().unwrap(), request])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let state = || {
        let output = ctl("info").wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        info["state"].as_str().unwrap().to_owned()
    };
    wait_until_full(naos.stdout.as_ref().unwrap());
    assert_eq!(state(), "running");

    // The stop cannot finish, and is not answered.
    let mut stop = ctl("stop");
    let deadline = Instant::now() + Duration::from_secs(10);
    while state() != "stopping" {
        assert!(Instant::now() < deadline, "never stopping: {}", state());
        std::thread::sleep(Duration::from_millis(5));
    }
    // It stays so, however often it is asked, and the request is still
    // waiting. Another request waits behind it.
    let mut pause = ctl("pause");
    std::thread::sleep(Duration::from_millis(300));
    for _ in 0..5 {
        assert_eq!(state(), "stopping");
    }
    assert!(stop.try_wait().unwrap().is_none());
    assert!(pause.try_wait().unwrap().is_none());

    // Reading the pipe lets the vCPU thread go, and the stop finish.
    let mut output = naos.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut sink = Vec::new();
        let _ = std::io::Read::read_to_end(&mut output, &mut sink);
    });
    assert!(stop.wait().unwrap().success());
    assert_eq!(state(), "stopped");
    // The request that waited is answered for the state it found.
    let pause = pause.wait_with_output().unwrap();
    assert_eq!(why(&pause), "Error: the VM has stopped");

    assert!(ctl("shutdown").wait().unwrap().success());
    assert!(naos.wait().unwrap().success());
    reader.join().unwrap();
    assert!(!socket.exists());
}

/// A guest that is up for `seconds` by its own clock and then halts. The
/// image has no `sleep`.
fn lives_for(seconds: u32) -> String {
    format!(
        "mount -t proc proc /proc; echo alive; \
         while read up idle < /proc/uptime && [ ${{up%.*}} -lt {seconds} ]; do :; done; \
         echo halting; poweroff -f"
    )
}

/// A connection that sent `watch`. A thread reads what it is told, so that
/// a test can wait for a line without waiting for ever.
struct Watcher {
    lines: std::sync::mpsc::Receiver<(Instant, serde_json::Value)>,
}

impl Watcher {
    fn attach(socket: &Path) -> Self {
        use std::io::{BufRead, Write};
        let mut stream = UnixStream::connect(socket).expect("failed to connect to the socket");
        stream.write_all(b"{\"request\": \"watch\"}\n").unwrap();
        let (sender, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stream).lines() {
                let Ok(line) = line else { return };
                let told: serde_json::Value = serde_json::from_str(&line).unwrap();
                if sender.send((Instant::now(), told["ok"].clone())).is_err() {
                    return;
                }
            }
        });
        Self { lines }
    }

    /// The next line, and when it came. `None` when the connection has
    /// been closed.
    fn next(&self) -> Option<(Instant, serde_json::Value)> {
        let wait = Duration::from_secs(GUEST_TIMEOUT_SECS.parse().unwrap());
        match self.lines.recv_timeout(wait) {
            Ok(line) => Some(line),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("the watcher was told nothing")
            }
        }
    }

    /// The next lines must report these states, in this order, with
    /// nothing between them. Returns when the last one came.
    fn sees(&self, states: &[&str]) -> Instant {
        let mut came = Instant::now();
        for state in states {
            let Some((when, told)) = self.next() else {
                panic!("the connection was closed before {state}");
            };
            assert_eq!(told["state"], *state, "of {states:?}: {told}");
            came = when;
        }
        came
    }
}

/// How long after a change a watcher may be told of it.
const TOLD_WITHIN: Duration = Duration::from_millis(100);

// A watcher attached before there is a VM is told of everything that
// happens to it: each state a request takes it through, and the guest
// halting by itself, in order, with none missed and none repeated. It is
// told within a tenth of a second of the request being answered.
#[test]
fn a_watcher_is_told_of_every_state_a_vm_goes_through() {
    if !can_run() {
        return;
    }
    let mut naos = Naos::start_empty("watched", &["--reusable", "--id", "web"]);
    let watcher = Watcher::attach(&naos.socket);
    let (_, first) = watcher.next().unwrap();
    assert_eq!(first, naos.info(), "the first line is what info says");
    assert_eq!(first["state"], "empty");

    let definition = naos.definition("watched", &lives_for(4), 128);
    assert!(naos.create(&definition).status.success());
    watcher.sees(&["creating", "created"]);

    naos.ok("start");
    let answered = Instant::now();
    assert!(watcher.sees(&["starting", "running"]) < answered + TOLD_WITHIN);
    naos.wait_for("alive");

    naos.ok("pause");
    let answered = Instant::now();
    assert!(watcher.sees(&["paused"]) < answered + TOLD_WITHIN);
    naos.ok("resume");
    let answered = Instant::now();
    assert!(watcher.sees(&["running"]) < answered + TOLD_WITHIN);

    // The guest halts, which nobody asked for. The VM's definition is
    // still in what the watcher is told.
    naos.wait_for("halting");
    let stopped = watcher.sees(&["stopping", "stopped"]);
    assert!(stopped < Instant::now() + TOLD_WITHIN);
    assert_eq!(naos.state(), "stopped");

    naos.ok("delete");
    let (_, told) = {
        watcher.sees(&["deleting"]);
        watcher.next().unwrap()
    };
    assert_eq!(told["state"], "deleted");
    assert_eq!(told["config"], serde_json::Value::Null);
    assert_eq!(told["id"], "web");

    // When naos ends the connection is closed, with nothing more said:
    // an empty naos has nothing to stop.
    naos.ok("shutdown");
    assert_eq!(watcher.next(), None);
    naos.ends_cleanly();
}

// A guest that lives for two seconds: `starting`, `running` and `stopped`
// are all seen by a watcher that was there before it started. This one is
// a one-shot naos, which ends with its guest, and the watcher is told that
// the VM has stopped before its connection is closed.
#[test]
fn a_watcher_sees_a_short_lived_guest_start_run_and_stop() {
    if !can_run() {
        return;
    }
    let mut naos = Naos::start_empty("short-lived", &[]);
    let watcher = Watcher::attach(&naos.socket);
    watcher.sees(&["empty"]);
    let definition = naos.definition("short-lived", &lives_for(2), 128);
    assert!(naos.create(&definition).status.success());
    naos.ok("start");
    watcher.sees(&[
        "creating", "created", "starting", "running", "stopping", "stopped",
    ]);
    assert_eq!(watcher.next(), None);
    naos.ends_cleanly();
    assert_eq!(naos.lines_starting("halting"), 1);
}

// Under `--reusable` a guest that resets is booted again, and a watcher
// sees it stop and start: the same VM, with no request made. It is never
// told that the VM is `stopped`, which is what a VM that has ended and
// will not go on by itself is.
#[test]
fn a_watcher_sees_a_guest_that_resets_stop_and_start() {
    if !can_run() {
        return;
    }
    let mut naos = Naos::start("watch-reset", "echo booted; reboot -f", &["--reusable"]);
    naos.wait_for("booted");
    let watcher = Watcher::attach(&naos.socket);
    // Whatever it is doing when the watcher comes, from the next time it
    // is running it goes round the same three states.
    while watcher.next().unwrap().1["state"] != "running" {}
    for _ in 0..2 {
        watcher.sees(&["stopping", "starting", "running"]);
    }
    assert!(naos.lines_starting("booted") >= 2);
    naos.ok("shutdown");
    naos.ends_cleanly();
}

// `ctl watch` prints what it is told, a line for each, and ends when naos
// does. A naos given `--id` says so, with its pid and its protocol.
#[test]
fn ctl_watch_prints_each_change_until_naos_ends() {
    use std::io::BufRead;
    if !can_run() {
        return;
    }
    let mut naos = Naos::start("ctl-watch", IDLE, &["--id", "web 1"]);
    naos.wait_for("idle");
    let info = naos.info();
    assert_eq!(info["id"], "web 1");
    assert_eq!(info["pid"], naos.child.id());
    assert_eq!(info["protocol"], 1);

    let mut watch = Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args([
            "ctl",
            "--api-socket",
            naos.socket.to_str().unwrap(),
            "watch",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn naos-linux ctl");
    let mut printed = std::io::BufReader::new(watch.stdout.take().unwrap()).lines();
    let mut line = || -> Option<serde_json::Value> {
        let line = printed.next()?.unwrap();
        Some(serde_json::from_str(&line).expect("a line is not one JSON object"))
    };
    // The first line is printed at once, before anything changes.
    assert_eq!(line().unwrap(), info);

    naos.ok("pause");
    assert_eq!(line().unwrap()["state"], "paused");
    naos.ok("resume");
    let told = line().unwrap();
    assert_eq!(told["state"], "running");
    assert_eq!(told["id"], "web 1");

    // A one-shot naos ends with its VM, and `ctl watch` with naos.
    naos.ok("stop");
    assert_eq!(line().unwrap()["state"], "stopping");
    assert_eq!(line().unwrap()["state"], "stopped");
    assert_eq!(line(), None);
    let watch = watch.wait_with_output().unwrap();
    assert!(watch.status.success(), "{watch:?}");
    naos.ends_cleanly();
}

// Without `--id` a naos has no name, and `info` does not mention one. A
// name that is not one line of text is refused before anything is started.
#[test]
fn a_naos_without_an_id_has_none_and_a_bad_id_is_refused() {
    if !can_run() {
        return;
    }
    let mut naos = Naos::start_empty("no-id", &[]);
    let info = naos.info();
    assert_eq!(info.get("id"), None);
    assert_eq!(info["pid"], naos.child.id());
    assert_eq!(info["protocol"], 1);
    naos.ok("shutdown");
    naos.ends_cleanly();

    for id in ["", "two\nlines"] {
        let socket = socket_path("bad-id");
        let output = Command::new(env!("CARGO_BIN_EXE_naos-linux"))
            .args(["--api-socket", socket.to_str().unwrap(), "--id", id])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{id:?}");
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains("an id cannot"), "{said}");
        assert!(!socket.exists());
    }
}
