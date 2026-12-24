//! End-to-end tests of the virtio network card: frames between a real
//! guest's network stack and the host's, over a tap.
//!
//! Like the other end-to-end tests, these run the built binary and skip
//! when `/dev/kvm`, the test kernel or the guest image is missing. They
//! also skip without the tap `naos-tap0`, which `just net-up` makes.
//!
//! The SSH tests also need the key `just initramfs` leaves in `testdata/`
//! and an `ssh` client on the host.
//!
//! A tap carries one guest, so these tests take turns: see the `tap` test
//! group in `.config/nextest.toml`.

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::{
    GUEST_TIMEOUT_SECS, busybox_initramfs_path, kernel_path, kvm_accessible, rootfs_image_path,
};

/// The tap the network tests use: the one `just net-up` makes.
const TEST_TAP: &str = "naos-tap0";

/// The addresses `just net-up` gives the link: the host's end of the tap,
/// and the one left for the guest.
const HOST_ADDRESS: &str = "10.0.15.1";
const GUEST_ADDRESS: &str = "10.0.15.2";

/// A second tap, for a second guest: `just net-up naos-tap1 10.0.15.5/30`
/// makes it. The addresses are the host's end and the one left for the
/// guest.
const SECOND_TAP: &str = "naos-tap1";
const SECOND_HOST_ADDRESS: &str = "10.0.15.5";
const SECOND_GUEST_ADDRESS: &str = "10.0.15.6";

/// Whether the tap called `tap` exists.
fn tap_exists(tap: &str) -> bool {
    let name = std::ffi::CString::new(tap).expect("no zero byte in the name");
    // SAFETY: `name` is a valid C string, read during the call only.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    index != 0
}

/// Whether everything a network test needs is here. Says what is missing.
fn can_run() -> bool {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping net_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return false;
    }
    if !tap_exists(TEST_TAP) {
        eprintln!("skipping net_e2e: no tap called {TEST_TAP}; make one with `just net-up`");
        return false;
    }
    true
}

/// Boot a guest on the test tap that runs `script` as its init, wait for
/// it to stop, and return what it printed.
///
/// Panics, showing the console, unless naos exits cleanly.
fn run_guest(flags: &[&str], script: &str) -> String {
    let cmdline =
        format!("console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/sh -- -c \"{script}\"");
    let output = Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel_path().to_str().unwrap()])
        .args(["--initramfs", busybox_initramfs_path().to_str().unwrap()])
        .args(["--tap", TEST_TAP])
        .args(flags)
        .args(["--cmdline", &cmdline])
        .output()
        .expect("failed to spawn naos-linux");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "expected a clean exit, got {:?}\n--- stdout ---\n{stdout}\n--- stderr ---\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!stdout.contains("Kernel panic"), "{stdout}");
    stdout
}

/// Fail unless some line of `stdout` contains `expected`.
fn assert_printed(stdout: &str, expected: &str) {
    assert!(
        stdout.lines().any(|line| line.contains(expected)),
        "missing {expected:?} in guest output\n--- stdout ---\n{stdout}"
    );
}

// The guest's virtio-net driver completes the handshake with the network
// card, and the kernel has an `eth0` with the address naos gave it.
#[test]
fn a_guest_has_a_network_card_with_the_mac_naos_chose() {
    if !can_run() {
        return;
    }
    let script = "mount -t sysfs sysfs /sys && echo mac=$(cat /sys/class/net/eth0/address) \
                  && echo type=$(cat /sys/class/net/eth0/type); reboot -f";

    // The address made from the tap's name, pinned by a unit test of
    // `Mac::for_tap`.
    let stdout = run_guest(&[], script);
    assert_printed(&stdout, "mac=02:df:d4:ac:ae:26");
    // 1 is Ethernet (ARPHRD_ETHER).
    assert_printed(&stdout, "type=1");

    // An address that was given.
    let stdout = run_guest(&["--mac", "02:00:00:AB:cd:01"], script);
    assert_printed(&stdout, "mac=02:00:00:ab:cd:01");
}

// The disk is the first device whatever else there is, which is what
// `root=/dev/vda` and the slot it is announced at rely on.
#[test]
fn a_disk_comes_before_the_network_card() {
    if !can_run() {
        return;
    }
    let image = rootfs_image_path();
    if !image.exists() {
        eprintln!("skipping net_e2e: no disk image at {}", image.display());
        return;
    }
    // Where each one's `device` link leads. The image has no `readlink`.
    let script = "mount -t sysfs sysfs /sys && echo disk=$(cd /sys/block/vda/device; pwd -P)= \
                  && echo card=$(cd /sys/class/net/eth0/device; pwd -P)=; reboot -f";
    let stdout = run_guest(&["--drive", image.to_str().unwrap()], script);
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with("disk=") && l.ends_with("/virtio0=")),
        "{stdout}"
    );
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with("card=") && l.ends_with("/virtio1=")),
        "{stdout}"
    );
}

// naos puts the guest's address on the kernel command line, so the guest is
// on the network with nothing set up inside it.
#[test]
fn a_guest_boots_with_its_address_and_its_route() {
    if !can_run() {
        return;
    }
    let stdout = run_guest(&[], "ip addr show eth0; ip route; reboot -f");
    assert_printed(&stdout, &format!("inet {GUEST_ADDRESS}/30"));
    assert_printed(&stdout, &format!("default via {HOST_ADDRESS} dev eth0"));
    // The flags, and not "state UP": the kernel works the state out a
    // moment after the link comes up, and may not have by now.
    assert_printed(&stdout, "UP,LOWER_UP");
}

// Frames in both directions through the real driver: each ping is a frame
// out of the guest and the reply a frame into it, after an ARP exchange
// that is the same again.
#[test]
fn a_guest_pings_the_host() {
    if !can_run() {
        return;
    }
    let script = format!("ping -c 3 -W 2 {HOST_ADDRESS}; echo ping-exit=$?; reboot -f");
    let stdout = run_guest(&[], &script);
    assert_printed(&stdout, "3 packets transmitted, 3 packets received");
    assert_printed(&stdout, "ping-exit=0");
}

// Frames of every size up to the largest the link carries, 1514 bytes: a
// ping of 1472 data bytes is 1500 with its headers, and 14 more with the
// Ethernet header.
#[test]
fn frames_of_every_size_cross_the_link() {
    if !can_run() {
        return;
    }
    let sizes = [0, 1, 17, 18, 19, 100, 1000, 1471, 1472];
    let list = sizes.map(|size| size.to_string()).join(" ");
    let script = format!(
        "for size in {list}; do \
         ping -c 1 -W 2 -s $size {HOST_ADDRESS} >/dev/null; echo size-$size=$?; done; reboot -f"
    );
    let stdout = run_guest(&[], &script);
    for size in sizes {
        assert_printed(&stdout, &format!("size-{size}=0"));
    }
}

// Enough traffic to go round both queues several times: 256 buffers each,
// and two frames per ping.
#[test]
fn a_thousand_pings_all_come_back() {
    if !can_run() {
        return;
    }
    // Ten pings at once, each sending its next as soon as the last is
    // answered (-A), a hundred times. A job in the background reads from
    // /dev/null, so there has to be one.
    let script = format!(
        "mount -t devtmpfs dev /dev && {{ for n in 0 1 2 3 4 5 6 7 8 9; do \
         ping -q -A -c 100 -W 2 {HOST_ADDRESS} >/run-$n 2>&1 & done; wait; \
         for n in 0 1 2 3 4 5 6 7 8 9; do echo run-$n: $(cat /run-$n); done; }}; reboot -f"
    );
    let stdout = run_guest(&[], &script);
    for n in 0..10 {
        let run = format!("run-{n}: ");
        let line = stdout.lines().find(|line| line.starts_with(&run));
        assert!(
            // With -A, ping may send one more as it finishes. All hundred
            // answers is what matters.
            line.is_some_and(|line| line.contains(", 100 packets received")),
            "run {n}: {line:?}\n--- stdout ---\n{stdout}"
        );
    }
}

// naos says what is wrong, and how to put it right, before the guest starts.
#[test]
fn a_tap_that_does_not_exist_stops_naos_before_it_boots() {
    if !kvm_accessible() || !kernel_path().exists() {
        eprintln!("skipping net_e2e: needs /dev/kvm access and a kernel");
        return;
    }
    let output = Command::new(env!("CARGO_BIN_EXE_naos-linux"))
        .args(["--kernel", kernel_path().to_str().unwrap()])
        .args(["--tap", "naos-no-tap"])
        .output()
        .expect("failed to spawn naos-linux");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "the guest started");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no tap called naos-no-tap"), "{stderr}");
    assert!(stderr.contains("just net-up"), "{stderr}");
}

/// `testdata/ssh-test-key`: the key `just initramfs` makes, whose public
/// half the guest image lets in as root.
fn test_key() -> PathBuf {
    kernel_path().with_file_name("ssh-test-key")
}

/// Whether the SSH tests can run: all of `can_run`, the key, and a client.
fn can_run_ssh() -> bool {
    if !can_run() {
        return false;
    }
    if !test_key().exists() {
        eprintln!(
            "skipping net_e2e: no key at {}; `just initramfs` makes one",
            test_key().display()
        );
        return false;
    }
    if Command::new("ssh").arg("-V").output().is_err() {
        eprintln!("skipping net_e2e: no ssh client on this host");
        return false;
    }
    true
}

/// A guest left running, with its SSH server reachable from the host.
struct Guest {
    naos: Child,
    /// The guest's serial console: what is written here is typed there.
    keyboard: ChildStdin,
    /// Everything the guest printed, once it has stopped.
    console: Option<JoinHandle<Vec<u8>>>,
}

impl Guest {
    /// Boot the guest image on the test tap with the default command line,
    /// so that its own `/init` runs, and wait for its SSH server. `flags`
    /// say what to boot from.
    fn boot(flags: &[&str]) -> Self {
        let kernel = kernel_path();
        let mut args = vec!["--kernel", kernel.to_str().unwrap(), "--tap", TEST_TAP];
        args.extend_from_slice(flags);
        Self::start(&args, GUEST_ADDRESS)
    }

    /// Start naos with `args` and nothing else, and wait for the SSH
    /// server of the guest they define, which is at `address`.
    fn start(args: &[&str], address: &str) -> Self {
        let mut naos = Command::new("timeout")
            // Below nextest's limit, so that a guest that hangs is stopped
            // here and its console is seen.
            .arg(GUEST_TIMEOUT_SECS)
            .arg(env!("CARGO_BIN_EXE_naos-linux"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("failed to spawn naos-linux");
        let keyboard = naos.stdin.take().unwrap();
        let mut stdout = naos.stdout.take().unwrap();
        // Read as it comes, so that the guest never waits on a full pipe.
        let console = std::thread::spawn(move || {
            let mut all = Vec::new();
            let _ = stdout.read_to_end(&mut all);
            all
        });
        let mut guest = Self {
            naos,
            keyboard,
            console: Some(console),
        };

        let address: SocketAddr = format!("{address}:22").parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err() {
            if Instant::now() > deadline || guest.naos.try_wait().unwrap().is_some() {
                // What the server said when it started.
                let _ = guest.keyboard.write_all(b"\ncat /var/log/dropbear.log\n");
                std::thread::sleep(Duration::from_secs(1));
                let console = guest.stop();
                panic!("no SSH server at {address}\n--- console ---\n{console}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        guest
    }
}

/// Run `command` in the guest on the test tap over SSH, with `input` as its
/// standard input.
fn ssh(command: &str, input: &[u8]) -> Output {
    ssh_to(GUEST_ADDRESS, command, input)
}

/// Run `command` over SSH in the guest at `address`, with `input` as its
/// standard input.
fn ssh_to(address: &str, command: &str, input: &[u8]) -> Output {
    {
        let mut ssh = Command::new("ssh")
            // Nothing from the user's own configuration or known hosts:
            // the guest makes a new host key at every boot.
            .args(["-F", "/dev/null"])
            .args(["-o", "StrictHostKeyChecking=no"])
            .args(["-o", "UserKnownHostsFile=/dev/null"])
            .args(["-o", "BatchMode=yes"])
            .args(["-o", "ConnectTimeout=10"])
            // Give up on a connection that has gone quiet, and do not wait
            // for TCP to.
            .args(["-o", "ServerAliveInterval=5"])
            .args(["-o", "ServerAliveCountMax=2"])
            .args(["-o", "LogLevel=ERROR"])
            .arg("-i")
            .arg(test_key())
            .arg(format!("root@{address}"))
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn ssh");
        let mut stdin = ssh.stdin.take().unwrap();
        let input = input.to_vec();
        // Written from a thread: the command may answer before it has read
        // everything, and neither side must wait on a full pipe.
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
        let output = ssh.wait_with_output().expect("failed to wait for ssh");
        writer.join().unwrap();
        output
    }
}

impl Guest {
    /// Stop the guest from its console and return what it printed.
    ///
    /// Panics unless naos exits cleanly.
    fn stop(mut self) -> String {
        let _ = self.keyboard.write_all(b"\nreboot -f\n");
        let status = self.naos.wait().expect("failed to wait for naos-linux");
        let console =
            String::from_utf8_lossy(&self.console.take().unwrap().join().unwrap()).into_owned();
        assert!(
            status.success(),
            "expected a clean exit, got {status:?}\n--- console ---\n{console}"
        );
        console
    }
}

// A test that fails part-way must not leave its guest holding the tap, or
// every test after it fails too.
impl Drop for Guest {
    fn drop(&mut self) {
        if matches!(self.naos.try_wait(), Ok(None)) {
            // `timeout` passes SIGTERM on to naos; it cannot pass SIGKILL.
            // SAFETY: kill takes no pointers. The child has not been waited
            // for, so its pid is still its own.
            unsafe { libc::kill(self.naos.id().cast_signed(), libc::SIGTERM) };
            let _ = self.naos.wait();
        }
    }
}

/// Bytes with no pattern in them, for a copy that a mistake would show in.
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

/// What `ssh` printed, for a failure message.
fn describe(output: &Output) -> String {
    format!(
        "{:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The milestone, against a guest booted with `flags`: log in from the
/// host, run commands, and move data both ways.
fn ssh_into_a_guest(flags: &[&str]) {
    let guest = Guest::boot(flags);

    // A command runs in the guest, and its output comes back.
    let output = ssh("uname -sr && cat /proc/cmdline", b"");
    assert!(output.status.success(), "{}", describe(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("Linux "), "{}", describe(&output));
    assert!(
        stdout.contains("virtio_mmio.device="),
        "{}",
        describe(&output)
    );

    // So does its exit status.
    let output = ssh("exit 7", b"");
    assert_eq!(output.status.code(), Some(7), "{}", describe(&output));

    // Four megabytes into the guest, and back out again: some thousands of
    // frames each way, with TCP noticing any that went missing or changed.
    let sent = noise(4 * 1024 * 1024);
    let output = ssh("cat > /copy && echo stored", &sent);
    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(output.stdout, b"stored\n", "{}", describe(&output));
    let output = ssh("cat /copy", b"");
    assert!(output.status.success(), "{:?}", output.status);
    assert_eq!(output.stdout.len(), sent.len());
    assert!(output.stdout == sent, "the copy came back changed");

    let console = guest.stop();
    assert!(!console.contains("Kernel panic"), "{console}");
}

// A paused guest answers nobody, and what was sent to it meanwhile is not
// lost with the card: after `resume` the same guest answers again and
// carries data both ways.
#[test]
fn a_paused_guest_is_silent_and_its_card_works_after_resume() {
    if !can_run_ssh() {
        return;
    }
    // Not under the target directory, whose path may be longer than a
    // socket's can be.
    let socket = std::env::temp_dir().join(format!("naos-{}-net-pause.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let initramfs = busybox_initramfs_path();
    let guest = Guest::boot(&[
        "--initramfs",
        initramfs.to_str().unwrap(),
        "--api-socket",
        socket.to_str().unwrap(),
    ]);
    let ctl = |request: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_naos-linux"))
            .args(["ctl", "--api-socket", socket.to_str().unwrap(), request])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{request}: {}", describe(&output));
    };
    let address: SocketAddr = format!("{GUEST_ADDRESS}:22").parse().unwrap();
    let answers = || TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok();

    let sent = noise(1024 * 1024);
    for round in 0..3 {
        assert!(answers(), "round {round}: the guest does not answer");
        ctl("pause");
        // Each of these is frames that wait in the tap.
        for _ in 0..3 {
            assert!(!answers(), "round {round}: the paused guest answered");
        }
        ctl("resume");

        let output = ssh("cat > /copy && echo stored", &sent);
        assert!(
            output.status.success(),
            "round {round}: {}",
            describe(&output)
        );
        let output = ssh("cat /copy", b"");
        assert!(output.status.success(), "{:?}", output.status);
        assert!(
            output.stdout == sent,
            "round {round}: the copy came back changed"
        );
    }

    let console = guest.stop();
    assert!(!console.contains("Kernel panic"), "{console}");
    assert!(!socket.exists());
}

#[test]
fn ssh_into_a_guest_booted_from_the_initramfs() {
    if !can_run_ssh() {
        return;
    }
    ssh_into_a_guest(&["--initramfs", busybox_initramfs_path().to_str().unwrap()]);
}

// From a disk the image's files belong to whoever built it, which the SSH
// server would refuse for root's key file if `/init` did not put it right.
#[test]
fn ssh_into_a_guest_booted_from_a_disk() {
    if !can_run_ssh() {
        return;
    }
    let image = rootfs_image_path();
    if !image.exists() {
        eprintln!("skipping net_e2e: no disk image at {}", image.display());
        return;
    }
    // A copy: the guest writes to its disk.
    let copy = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("net_e2e_ssh_disk.ext4");
    std::fs::copy(&image, &copy).unwrap();
    ssh_into_a_guest(&["--drive", copy.to_str().unwrap()]);
    let _ = std::fs::remove_file(&copy);
}

// Two guests at once, each on a tap and a network of its own: the second
// guest's address is not the default, and comes from a definition file.
// Each answers at its own address while the other runs, and goes on
// answering when the other has stopped.
#[test]
fn two_guests_on_two_taps_each_answer_ssh_while_the_other_runs() {
    if !can_run_ssh() {
        return;
    }
    if !tap_exists(SECOND_TAP) {
        eprintln!(
            "skipping net_e2e: no tap called {SECOND_TAP}; \
             make one with `just net-up {SECOND_TAP} {SECOND_HOST_ADDRESS}/30`"
        );
        return;
    }
    let initramfs = busybox_initramfs_path();
    let definition = serde_json::json!({
        "kernel": kernel_path(),
        "initramfs": initramfs,
        "net": {
            "tap": SECOND_TAP,
            "address": format!("{SECOND_GUEST_ADDRESS}/30"),
            "gateway": SECOND_HOST_ADDRESS,
        },
    });
    let file = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("net_e2e_second_guest.json");
    std::fs::write(&file, definition.to_string()).unwrap();

    let first = Guest::boot(&["--initramfs", initramfs.to_str().unwrap()]);
    let second = Guest::start(&["--config", file.to_str().unwrap()], SECOND_GUEST_ADDRESS);

    // Each guest has the address it was reached at and the gateway of its
    // own link, and keeps what was written to it and not to the other.
    let links = [
        (GUEST_ADDRESS, HOST_ADDRESS, "first"),
        (SECOND_GUEST_ADDRESS, SECOND_HOST_ADDRESS, "second"),
    ];
    for (guest, host, name) in links {
        let command = format!("ip -4 -o addr show eth0; ip route; echo {name} > /who");
        let output = ssh_to(guest, &command, b"");
        assert!(output.status.success(), "{name}: {}", describe(&output));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(&format!("inet {guest}/30")), "{stdout}");
        assert!(
            stdout.contains(&format!("default via {host} dev eth0")),
            "{stdout}"
        );
    }
    for (guest, _, name) in links {
        let output = ssh_to(guest, "cat /who", b"");
        assert!(output.status.success(), "{name}: {}", describe(&output));
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), name);
    }

    // Data through both at once.
    let sent = noise(1024 * 1024);
    std::thread::scope(|scope| {
        for (guest, _, name) in links {
            let sent = &sent;
            scope.spawn(move || {
                let output = ssh_to(guest, "cat", sent);
                assert!(output.status.success(), "{name}: {:?}", output.status);
                assert!(output.stdout == *sent, "{name}: the copy came back changed");
            });
        }
    });

    // One stops, and the other is still there.
    let console = first.stop();
    assert!(!console.contains("Kernel panic"), "{console}");
    let output = ssh_to(SECOND_GUEST_ADDRESS, "cat /who", b"");
    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(output.stdout, b"second\n", "{}", describe(&output));
    let console = second.stop();
    assert!(!console.contains("Kernel panic"), "{console}");
    let _ = std::fs::remove_file(&file);
}
