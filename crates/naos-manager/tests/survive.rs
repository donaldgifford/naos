//! A VM does not depend on the manager: `naosd` is killed, at any moment
//! and in any way, and what the next one finds is right.
//!
//! These run real guests, and skip themselves without KVM or the guest
//! images. Each kills and starts `naosd` many times over, because what
//! they test is a race that a single try can win by luck.

mod common;

use std::time::Duration;

use common::{Daemon, cmdline, guests_can_run};
use naos_api::protocol::{Request, State};
use naos_manager::vmm;

/// How many times each test kills `naosd`.
const KILLS: usize = 100;

/// The longest a guest that is running may go between two ticks, in
/// hundredths of a second. A guest prints hundreds a second. One that was
/// paused, or whose VMM was held up, would show a gap of the time it
/// lost, and this is far above what a busy host costs it.
const BEAT: u64 = 200;

/// Check that a guest ran the whole time: its clock never went back,
/// which a guest that was started again would show, and never jumped.
fn ran_throughout(ticks: &[u64]) {
    for pair in ticks.windows(2) {
        assert!(pair[1] >= pair[0], "the guest started over: {pair:?}");
        assert!(
            pair[1] - pair[0] <= BEAT,
            "the guest missed a beat: {pair:?}"
        );
    }
}

// The property the manager is built around. `naosd` is killed where it
// stands, a hundred times. The guest goes on counting while there is no
// manager at all, and each new `naosd` lists it as running, with the same
// process. At the end the VM is the last manager's to stop.
#[test]
fn a_guest_does_not_miss_a_beat_when_naosd_is_killed() {
    if !guests_can_run() {
        return;
    }
    let mut daemon = Daemon::start("kill");
    daemon.create_ticking("web");
    daemon.ok(&["start", "web"]);
    daemon.ticks_on("web", 10);
    let vmms = daemon.vmms();
    assert_eq!(vmms.len(), 1);

    for kill in 0..KILLS {
        let (code, _) = daemon.end(libc::SIGKILL);
        assert_eq!(code, None, "naosd was to die of the signal");
        // Nobody manages it, and it runs.
        daemon.ticks_on("web", 3);
        daemon.up();
        let vm = daemon.info("web");
        assert_eq!(
            (&vm["state"], &vm["status"]),
            (&"running".into(), &"none".into()),
            "after kill {kill}: {vm}"
        );
        assert_eq!(daemon.vmms(), vmms, "after kill {kill}");
    }
    ran_throughout(&daemon.ticks_on("web", 10));

    // It is managed as if nothing had happened.
    assert_eq!(daemon.ok(&["pause", "web"]), "web: paused\n");
    assert_eq!(daemon.ok(&["resume", "web"]), "web: running\n");
    assert_eq!(daemon.ok(&["stop", "web"]), "web: stopped\n");
    assert_eq!(daemon.vmms(), Vec::<u32>::new());
    assert_eq!(daemon.ok(&["rm", "web"]), "web: deleted\n");
}

// The same when `naosd` is told to end, and with two VMs, one of them
// paused: it ends in good order and stops neither.
#[test]
fn two_guests_go_on_when_naosd_is_told_to_end() {
    if !guests_can_run() {
        return;
    }
    let mut daemon = Daemon::start("term");
    daemon.create_ticking("one");
    daemon.create_ticking("two");
    daemon.ok(&["start", "one"]);
    daemon.ok(&["start", "two"]);
    daemon.ticks_on("one", 10);
    daemon.ticks_on("two", 10);
    daemon.ok(&["pause", "two"]);
    let vmms = daemon.vmms();
    assert_eq!(vmms.len(), 2);
    let paused_at = daemon.ticks("two").len();

    for kill in 0..KILLS {
        let signal = if kill % 2 == 0 {
            libc::SIGTERM
        } else {
            libc::SIGINT
        };
        let (code, log) = daemon.end(signal);
        assert_eq!(code, Some(0), "after kill {kill}: {log}");
        daemon.ticks_on("one", 3);
        daemon.up();
        assert_eq!(
            daemon.ok(&["ls"]),
            "NAME  STATE    MEMORY   ADDRESS  STATUS\none   running  128 MiB\ntwo   paused   128 MiB\n",
            "after kill {kill}"
        );
        assert_eq!(daemon.vmms(), vmms, "after kill {kill}");
    }
    ran_throughout(&daemon.ticks_on("one", 10));
    // The paused one stayed paused: at most the line it was printing.
    assert!(daemon.ticks("two").len() <= paused_at + 1);
    assert_eq!(daemon.ok(&["resume", "two"]), "two: running\n");
    daemon.ticks_on("two", 10);

    assert_eq!(
        daemon.ok(&["stop", "--all"]),
        "one: stopped\ntwo: stopped\n"
    );
    assert_eq!(daemon.vmms(), Vec::<u32>::new());
}

// `naosd` is killed in the middle of a start, a little later each time,
// from before the VMM exists to after its guest runs. Whatever the moment,
// the next `naosd` shows a VM that is running and has one process, or one
// that is not and has none: there is never a VMM that no record knows.
#[test]
fn a_start_that_naosd_is_killed_in_leaves_a_vm_or_nothing() {
    if !guests_can_run() {
        return;
    }
    let mut daemon = Daemon::start("midstart");
    daemon.create_with("web", &cmdline("web"));
    let (mut running, mut not) = (0, 0);
    for kill in 0..KILLS {
        let mut start = daemon.naos_spawn(&["start", "web"]);
        // From at once to a quarter of a second, which is longer than a
        // start takes.
        let wait = u64::try_from(kill).unwrap() * 250 / u64::try_from(KILLS).unwrap();
        std::thread::sleep(Duration::from_millis(wait));
        daemon.end(libc::SIGKILL);
        let _ = start.wait();

        daemon.up();
        let vm = daemon.info("web");
        let vmms = daemon.vmms();
        match vm["state"].as_str().unwrap() {
            "running" => {
                assert_eq!(vm["status"], "none", "after {wait} ms: {vm}");
                assert_eq!(vmms.len(), 1, "after {wait} ms: {vm}");
                running += 1;
                assert_eq!(daemon.ok(&["stop", "web"]), "web: stopped\n");
            }
            "created" | "stopped" => {
                assert_eq!(vmms, Vec::<u32>::new(), "after {wait} ms: {vm}");
                not += 1;
            }
            other => panic!("after {wait} ms the VM is {other}: {vm}"),
        }
        assert_eq!(daemon.vmms(), Vec::<u32>::new(), "after {wait} ms");
    }
    // Both ends of the race were tried.
    assert!(running > 0 && not > 0, "{running} running, {not} not");
    // And after all of it the VM is an ordinary one.
    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    assert_eq!(daemon.ok(&["stop", "web"]), "web: stopped\n");
    assert_eq!(daemon.ok(&["rm", "web"]), "web: deleted\n");
}

/// Kill a process where it stands.
fn kill(pid: u32) {
    // SAFETY: kill takes no pointers. The pid is of a VMM that this
    // test's manager started.
    unsafe { libc::kill(i32::try_from(pid).unwrap(), libc::SIGKILL) };
}

// A VMM that is killed behind the manager's back: the VM is `stopped`
// with status `error`, with nobody asking. A manager that started the VMM
// knows how it ended. One that found it running knows only that it has
// gone.
#[test]
fn a_vmm_that_is_killed_leaves_a_stopped_vm_with_an_error() {
    if !guests_can_run() {
        return;
    }
    let mut daemon = Daemon::start("vmmkill");
    daemon.create_ticking("web");
    daemon.ok(&["start", "web"]);
    kill(daemon.vmms()[0]);
    assert!(daemon.until_state("web", "stopped") < Duration::from_secs(1));
    let vm = daemon.info("web");
    assert_eq!(vm["status"], "error");
    assert_eq!(
        vm["status_message"],
        "the VMM ended by itself: signal: 9 (SIGKILL)"
    );

    // It starts again, and this time the manager is not the one that
    // started it.
    daemon.ok(&["start", "web"]);
    daemon.end(libc::SIGTERM);
    daemon.up();
    kill(daemon.vmms()[0]);
    assert!(daemon.until_state("web", "stopped") < Duration::from_secs(1));
    let vm = daemon.info("web");
    assert_eq!(
        (&vm["status"], &vm["status_message"]),
        (&"error".into(), &"the VMM is gone".into())
    );
    // Its runtime files are cleared, and it starts again.
    assert!(!daemon.runtime().join("vms").join("web").exists());
    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    assert_eq!(daemon.ok(&["stop", "web"]), "web: stopped\n");
}

// The host reboots: every process is gone and the runtime directory,
// which is on a file system a reboot empties, is empty. Every VM is
// `stopped`, and starts again.
#[test]
fn after_a_reboot_every_vm_is_stopped() {
    if !guests_can_run() {
        return;
    }
    let mut daemon = Daemon::start("reboot");
    daemon.create_ticking("one");
    daemon.create_ticking("two");
    daemon.ok(&["create", "never", "--kernel", "/k"]);
    daemon.ok(&["start", "one"]);
    daemon.ok(&["start", "two"]);
    daemon.ok(&["pause", "two"]);

    daemon.end(libc::SIGKILL);
    for vmm in daemon.vmms() {
        kill(vmm);
    }
    while !daemon.vmms().is_empty() {
        std::thread::sleep(Duration::from_millis(2));
    }
    std::fs::remove_dir_all(daemon.runtime()).unwrap();

    daemon.up();
    let gone = "error: the VMM was gone when naosd started";
    assert_eq!(
        daemon.ok(&["ls"]),
        format!(
            "NAME   STATE    MEMORY   ADDRESS  STATUS\n\
             never  created  256 MiB\n\
             one    stopped  128 MiB           {gone}\n\
             two    stopped  128 MiB           {gone}\n"
        )
    );
    assert_eq!(daemon.ok(&["start", "one"]), "one: running\n");
    assert_eq!(daemon.info("one")["status"], "none");
    daemon.ticks_on("one", 3);
    assert_eq!(daemon.ok(&["stop", "--all"]), "one: stopped\n");
}

/// Wait until the VMM of `web` says on its own socket that its VM has
/// stopped. Whether it did: not if it could no longer be asked, which is
/// what a manager that heard it first leaves.
fn vmm_says_stopped(daemon: &Daemon) -> bool {
    let socket = daemon.runtime().join("vms/web/vmm.sock");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let began = std::time::Instant::now();
    loop {
        let asked = vmm::ask(&socket, Request::Info, Duration::from_secs(5));
        let Ok(Some(info)) = runtime.block_on(asked) else {
            return false;
        };
        if info.state == State::Stopped {
            return true;
        }
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "the VMM says {info:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

// A guest that halts by itself is shown `stopped` within a second, with
// no request from anyone, and its process is gone. The same for one that
// halted while there was no manager.
#[test]
fn a_guest_that_halts_is_stopped_with_nobody_asking() {
    if !guests_can_run() {
        return;
    }
    let lives_for = |seconds: u32| {
        format!(
            "console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/sh -- -c \"mount -t proc proc /proc; \
             echo guest-says-web; \
             while read up idle < /proc/uptime && [ ${{up%.*}} -lt {seconds} ]; do :; done; \
             echo guest-says-bye; poweroff -f\""
        )
    };
    let said_bye = |daemon: &Daemon| {
        let console = daemon.state().join("vms/web/console.log");
        let text = std::fs::read(console).unwrap_or_default();
        String::from_utf8_lossy(&text).contains("guest-says-bye\r\n")
            || String::from_utf8_lossy(&text).contains("guest-says-bye\n")
    };
    let mut daemon = Daemon::start("halts");
    daemon.create_with("web", &lives_for(1));
    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    while !said_bye(&daemon) {
        assert_eq!(
            daemon.vmms().len(),
            1,
            "the VMM ended before its guest halted"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    // A guest takes its time to halt after it says it will. The second
    // is counted from when its VMM knows.
    vmm_says_stopped(&daemon);
    assert!(daemon.until_state("web", "stopped") < Duration::from_secs(1));
    let vm = daemon.info("web");
    assert_eq!(
        (&vm["status"], &vm["status_message"]),
        (&"none".into(), &"".into())
    );
    // The process is ended by the manager, and nothing of it is left.
    let began = std::time::Instant::now();
    while !daemon.vmms().is_empty() {
        assert!(
            began.elapsed() < Duration::from_secs(1),
            "the VMM is still there"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(!daemon.runtime().join("vms").join("web").exists());
    assert_eq!(daemon.ok(&["rm", "web"]), "web: deleted\n");

    // The guest halts while no manager is there. Its VMM waits, with a
    // stopped VM in it, and the next manager ends it.
    daemon.create_with("web", &lives_for(2));
    daemon.ok(&["start", "web"]);
    daemon.end(libc::SIGTERM);
    while !said_bye(&daemon) {
        std::thread::sleep(Duration::from_millis(2));
    }
    // Until the VMM itself says so, on its own socket.
    assert!(vmm_says_stopped(&daemon), "the VMM is gone");
    assert_eq!(daemon.vmms().len(), 1);
    daemon.up();
    let vm = daemon.info("web");
    assert_eq!(
        (&vm["state"], &vm["status"]),
        (&"stopped".into(), &"none".into())
    );
    assert_eq!(daemon.vmms(), Vec::<u32>::new());
}
