//! A VM that asks for a card gets one: `naosd` and `naos` with real
//! guests on a bridge.
//!
//! Making a bridge and a tap needs `CAP_NET_ADMIN`, which a test does not
//! have. So each of these tests runs itself again in a user namespace and
//! a network namespace of its own, where it has it, and where
//! `scripts/naos-net.sh bridge` has made the bridge. Nothing of the host's
//! network is touched and no `sudo` is needed, and two tests never see
//! each other's taps. Inside, `naosd` holds the capability as it does
//! under the systemd unit: as an ambient one, with a user that is not
//! root.
//!
//! They skip without `/dev/kvm`, the test kernel or the test initramfs,
//! and on a host that lets a user make no namespace. CI fails on the last.

mod common;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{Daemon, alive, guests_can_run};
use naos_manager::net;

/// Set in a test that is running in its namespace.
const INSIDE: &str = "NAOS_TEST_IN_NAMESPACE";

/// What makes the bridge.
const NET_SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/naos-net.sh");

/// The bridge the script makes with no arguments, as `naosd` is told of
/// it.
const CONFIG: &str = "[network]\n\
                      kind = \"bridge\"\n\
                      bridge = \"naos0\"\n\
                      subnet = \"10.0.16.0/24\"\n\
                      gateway = \"10.0.16.1\"\n";

/// `unshare`, as far as the namespaces: this user is itself in the new
/// user namespace, not root, and keeps there every capability, in the
/// ambient set too, so that what it runs has them.
fn unshare() -> Command {
    // SAFETY: these take nothing and cannot fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let mut command = Command::new("unshare");
    command
        .arg("--user")
        .arg(format!("--map-user={uid}"))
        .arg(format!("--map-group={gid}"))
        .args(["--keep-caps", "--net"]);
    command
}

/// Whether this is the test called `test` running in its namespace. If it
/// is not, the test is run there, and has passed when this returns.
fn in_a_namespace(test: &str) -> bool {
    if std::env::var_os(INSIDE).is_some() {
        return true;
    }
    let allowed = unshare()
        .args(["ip", "link", "add", "probe0", "type", "bridge"])
        .output();
    if !allowed.as_ref().is_ok_and(|probe| probe.status.success()) {
        // Without this the tests would skip in CI and still pass.
        assert!(
            std::env::var_os("CI").is_none(),
            "CI must run the network tests, and no namespace can be made: {allowed:?}"
        );
        eprintln!("skipping: this user can make no network namespace with a bridge in it");
        return false;
    }
    let status = unshare()
        .args([
            "sh",
            "-c",
            "ip link set lo up && \"$0\" bridge && exec \"$@\"",
        ])
        .arg(NET_SCRIPT)
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(INSIDE, "1")
        .stdin(Stdio::null())
        .status()
        .expect("unshare runs");
    assert!(status.success(), "{test} failed in its namespace: {status}");
    false
}

/// The same, for a test that boots guests.
fn in_a_namespace_with_guests(test: &str) -> bool {
    guests_can_run() && in_a_namespace(test)
}

/// Run `ip`, which must succeed, and return what it printed.
fn ip(args: &[&str]) -> String {
    let output = Command::new("ip").args(args).output().expect("ip runs");
    assert!(output.status.success(), "ip {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// The MAC of the bridge, which is the gateway's to a guest.
fn bridge_mac() -> String {
    let link = ip(&["-oneline", "link", "show", "dev", "naos0"]);
    let (_, mac) = link
        .split_once("link/ether ")
        .expect("the bridge has a MAC");
    mac.split_whitespace().next().unwrap().to_owned()
}

/// Every interface of this network namespace whose name is one the
/// manager gives a tap. Asked of `ip`, because `/sys` shows the
/// interfaces of the namespace it was mounted in.
fn taps() -> Vec<String> {
    let mut taps: Vec<String> = ip(&["-brief", "link", "show"])
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| name.starts_with("naos-"))
        .map(str::to_owned)
        .collect();
    taps.sort();
    taps
}

/// The interfaces attached to the bridge.
fn on_the_bridge() -> Vec<String> {
    let mut ports: Vec<String> = ip(&["-brief", "link", "show", "master", "naos0"])
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    ports.sort();
    ports
}

/// One capability set of a process, from its status.
fn capabilities(pid: u32, set: &str) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let held = status
        .lines()
        .find_map(|line| line.strip_prefix(set)?.strip_prefix(':'))
        .unwrap_or_else(|| panic!("no {set} in the status of {pid}"));
    u64::from_str_radix(held.trim(), 16).unwrap()
}

const CAP_NET_ADMIN: u64 = 1 << 12;

/// Kill a process and wait until it is gone.
fn kill(pid: u32) {
    // SAFETY: kill takes no pointers. The pid is a process this test
    // started, through its naosd.
    unsafe { libc::kill(i32::try_from(pid).unwrap(), libc::SIGKILL) };
    let end = Instant::now() + Duration::from_secs(10);
    while alive(pid) {
        assert!(Instant::now() < end, "{pid} did not end when it was killed");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A guest that goes on until it has reached `address`, and then says so.
fn reach(address: &str, says: &str) -> String {
    format!("until ping -c 1 -W 1 {address} >/dev/null 2>&1; do :; done; echo {says}; ")
}

/// The address `naos info` gives for a VM.
fn address(daemon: &Daemon, name: &str) -> String {
    daemon.info(name)["address"].as_str().unwrap().to_owned()
}

/// A guest that says the address its card has, and waits.
const SAYS_ADDRESS: &str = "echo has $(ip -4 -o addr show dev eth0); read line";

// Two VMs that ask for a card and say nothing else of it: each has an
// address, and each guest reaches the other and the host. The host
// reaches each guest.
#[test]
fn two_vms_reach_each_other_and_the_host() {
    if !in_a_namespace_with_guests("two_vms_reach_each_other_and_the_host") {
        return;
    }
    let daemon = Daemon::start_with("reach", CONFIG);
    // The lowest free address is the first VM's, and the next the
    // second's: so each can be told of the other before it exists.
    for (name, peer) in [("a", "10.0.16.3"), ("b", "10.0.16.2")] {
        let script = reach("10.0.16.1", "reached-the-host")
            + &reach(peer, "reached-the-other")
            + "read line";
        daemon.create_with_card(name, &script);
    }
    assert_eq!(
        daemon.ok(&["ls"]),
        "NAME  STATE    MEMORY   ADDRESS    STATUS\n\
         a     created  128 MiB  10.0.16.2\n\
         b     created  128 MiB  10.0.16.3\n"
    );
    let a = daemon.info("a");
    assert_eq!(a["address"], "10.0.16.2/24");
    assert_eq!(
        a["mac"].as_str().unwrap(),
        net::mac_for(a["id"].as_str().unwrap()).to_string()
    );
    assert_ne!(a["mac"], daemon.info("b")["mac"]);
    let described = daemon.ok(&["info", "a"]);
    assert!(
        described.contains("\naddress:  10.0.16.2/24\nmac:      02:"),
        "{described}"
    );
    // A tap is made when the VM is started, and not before.
    assert_eq!(taps(), Vec::<String>::new());
    let gateway_mac = bridge_mac();

    assert_eq!(daemon.ok(&["start", "a"]), "a: running\n");
    assert_eq!(daemon.ok(&["start", "b"]), "b: running\n");
    assert_eq!(taps(), ["naos-2", "naos-3"]);
    assert_eq!(on_the_bridge(), ["naos-2", "naos-3"]);
    // The gateway is where it was: a bridge that was given no address
    // takes the lowest among its ports'.
    assert_eq!(bridge_mac(), gateway_mac);
    // A tap is its maker's, who is the only one that may attach to it
    // without a capability.
    for tap in ["naos-2", "naos-3"] {
        let details = ip(&["-details", "link", "show", "dev", tap]);
        assert!(details.contains("tun type tap"), "{details}");
        assert!(details.contains(" user "), "{tap} has no owner: {details}");
    }
    for name in ["a", "b"] {
        daemon.until_printed(name, "reached-the-host", 1);
        daemon.until_printed(name, "reached-the-other", 1);
    }
    for guest in ["10.0.16.2", "10.0.16.3"] {
        let ping = Command::new("ping")
            .args(["-c", "1", "-W", "5", guest])
            .output()
            .expect("ping runs");
        assert!(
            ping.status.success(),
            "the host did not reach {guest}: {ping:?}"
        );
    }
    assert_eq!(
        daemon.ok(&["ls"]),
        "NAME  STATE    MEMORY   ADDRESS    STATUS\n\
         a     running  128 MiB  10.0.16.2\n\
         b     running  128 MiB  10.0.16.3\n"
    );

    assert_eq!(daemon.ok(&["stop", "--all"]), "a: stopped\nb: stopped\n");
    assert_eq!(taps(), Vec::<String>::new());
    assert_eq!(bridge_mac(), gateway_mac);

    // A tap that was left, as one is whose removal failed, goes with its
    // VM at the latest: after that nothing would know whose it was.
    ip(&["tuntap", "add", "dev", "naos-2", "mode", "tap"]);
    assert_eq!(taps(), ["naos-2"]);
    assert_eq!(daemon.ok(&["rm", "a"]), "a: deleted\n");
    assert_eq!(taps(), Vec::<String>::new());
}

// The manager holds CAP_NET_ADMIN to make taps. A VMM makes none, and
// holds no capability at all: not in effect, not permitted, and none
// that a program it ran would be given.
#[test]
fn a_vmm_holds_none_of_the_managers_capabilities() {
    if !in_a_namespace_with_guests("a_vmm_holds_none_of_the_managers_capabilities") {
        return;
    }
    let daemon = Daemon::start_with("caps", CONFIG);
    daemon.create_with_card("web", &reach("10.0.16.1", "reached-the-host"));
    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    // Its card works without them.
    daemon.until_printed("web", "reached-the-host", 1);

    let naosd = daemon.child.as_ref().unwrap().id();
    assert_ne!(capabilities(naosd, "CapEff") & CAP_NET_ADMIN, 0);
    // What a child of naosd gets if nothing is done about it.
    assert_ne!(capabilities(naosd, "CapAmb") & CAP_NET_ADMIN, 0);

    let vmms = daemon.vmms();
    assert_eq!(vmms.len(), 1);
    // SAFETY: getuid takes nothing and cannot fail.
    let root = unsafe { libc::getuid() } == 0;
    for set in ["CapEff", "CapPrm", "CapInh", "CapAmb"] {
        let held = capabilities(vmms[0], set);
        // Root's program has what its bounding set allows, whatever it
        // inherits: this one is not in it. Anyone else's has nothing.
        let unwanted = if root { held & CAP_NET_ADMIN } else { held };
        assert_eq!(unwanted, 0, "{set} is {held:#x}");
    }
    // Nor can it get this one back.
    assert_eq!(capabilities(vmms[0], "CapBnd") & CAP_NET_ADMIN, 0);
    assert_eq!(daemon.ok(&["stop", "web"]), "web: stopped\n");
}

// An address is a VM's for its life: the same after a stop and a start,
// and after the manager has been started again. A deleted VM's is the
// next VM's.
#[test]
fn a_vm_keeps_its_address_and_a_deleted_vms_is_the_next_ones() {
    if !in_a_namespace_with_guests("a_vm_keeps_its_address_and_a_deleted_vms_is_the_next_ones") {
        return;
    }
    let mut daemon = Daemon::start_with("keeps", CONFIG);
    daemon.create_with_card("a", SAYS_ADDRESS);
    daemon.create_with_card("b", SAYS_ADDRESS);
    assert_eq!(
        (address(&daemon, "a"), address(&daemon, "b")),
        ("10.0.16.2/24".into(), "10.0.16.3/24".into())
    );

    // The guest has the address the manager says it has, each time.
    for times in 1..=2 {
        assert_eq!(daemon.ok(&["start", "a"]), "a: running\n");
        daemon.until_printed("a", "inet 10.0.16.2/24", times);
        assert_eq!(address(&daemon, "a"), "10.0.16.2/24");
        assert_eq!(daemon.ok(&["stop", "a"]), "a: stopped\n");
        assert_eq!(address(&daemon, "a"), "10.0.16.2/24");
    }
    let mac = daemon.info("a")["mac"].clone();

    // The manager ends and another starts: nothing has changed.
    daemon.end(libc::SIGTERM);
    daemon.up();
    assert_eq!(
        (address(&daemon, "a"), address(&daemon, "b")),
        ("10.0.16.2/24".into(), "10.0.16.3/24".into())
    );
    assert_eq!(daemon.info("a")["mac"], mac);
    // And it knows which are taken: the next is the lowest that is free.
    daemon.create_with_card("c", SAYS_ADDRESS);
    assert_eq!(address(&daemon, "c"), "10.0.16.4/24");

    // A deleted VM's address is given to the next, whose guest has it.
    assert_eq!(daemon.ok(&["rm", "a"]), "a: deleted\n");
    daemon.create_with_card("d", SAYS_ADDRESS);
    assert_eq!(address(&daemon, "d"), "10.0.16.2/24");
    assert_ne!(daemon.info("d")["mac"], mac);
    assert_eq!(daemon.ok(&["start", "d"]), "d: running\n");
    daemon.until_printed("d", "inet 10.0.16.2/24", 1);
    assert_eq!(taps(), ["naos-2"]);
    assert_eq!(daemon.ok(&["stop", "--all"]), "d: stopped\n");
    assert_eq!(taps(), Vec::<String>::new());
}

// A VM's tap is there while it has a VMM and at no other time, however
// the VM came to stop: it was asked to, its guest halted, its VMM was
// killed, or its VMM was killed while there was no manager.
#[test]
fn no_tap_is_left_however_a_vm_stops() {
    if !in_a_namespace_with_guests("no_tap_is_left_however_a_vm_stops") {
        return;
    }
    let none = Vec::<String>::new();
    let mut daemon = Daemon::start_with("no-tap-left", CONFIG);
    daemon.create_with_card("web", "echo guest-says-web; read line");
    assert_eq!(taps(), none);

    // Asked to stop.
    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    assert_eq!(taps(), ["naos-2"]);
    assert_eq!(daemon.ok(&["stop", "web"]), "web: stopped\n");
    assert_eq!(taps(), none);

    // Its guest halts.
    daemon.create_with_card("brief", "echo guest-says-bye; poweroff -f");
    // The guest may have halted before the start is answered.
    daemon.ok(&["start", "brief"]);
    daemon.until_state("brief", "stopped");
    assert_eq!(daemon.info("brief")["status"], "none");
    assert_eq!(taps(), none);

    // Its VMM is killed.
    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    assert_eq!(taps(), ["naos-2"]);
    kill(daemon.vmms()[0]);
    daemon.until_state("web", "stopped");
    assert_eq!(daemon.info("web")["status"], "error");
    assert_eq!(taps(), none);

    // The manager is killed, and the VM and its tap go on. The next
    // manager takes them up as they are.
    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    daemon.until_said("web", 1);
    daemon.end(libc::SIGKILL);
    assert_eq!(taps(), ["naos-2"]);
    daemon.up();
    assert_eq!(daemon.state_of("web"), "running");
    assert_eq!(taps(), ["naos-2"]);
    assert_eq!(on_the_bridge(), ["naos-2"]);

    // The manager is killed and then the VMM. The tap outlives them
    // both, and the next manager removes it.
    daemon.end(libc::SIGKILL);
    kill(daemon.vmms()[0]);
    assert_eq!(taps(), ["naos-2"]);
    daemon.up();
    assert_eq!(daemon.state_of("web"), "stopped");
    assert_eq!(taps(), none);

    // A tap of the VM's name that something left, on the bridge and all,
    // is not in the way of a start: no VMM of the VM is running, so it
    // is nobody's.
    let leave_one = || {
        ip(&["tuntap", "add", "dev", "naos-2", "mode", "tap"]);
        ip(&["link", "set", "dev", "naos-2", "master", "naos0"]);
    };
    leave_one();
    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    assert_eq!(taps(), ["naos-2"]);
    assert_eq!(daemon.ok(&["stop", "--all"]), "web: stopped\n");
    assert_eq!(taps(), none);

    // And a manager that starts removes one that a stopped VM has.
    daemon.end(libc::SIGTERM);
    leave_one();
    daemon.up();
    assert_eq!(daemon.state_of("web"), "stopped");
    assert_eq!(taps(), none);
}

/// What a `naosd` with this configuration says as it fails to start.
fn fails_to_start(name: &str, config: &str) -> String {
    let daemon = Daemon::with(name, config);
    let vmm = common::vmm_path();
    daemon.fails_to_start(&["--vmm", vmm.to_str().unwrap()])
}

// A manager that is told of a network it cannot use does not start: a
// bridge that is not there, or a gateway that is not on the subnet.
#[test]
fn a_network_that_cannot_be_used_stops_naosd() {
    if !in_a_namespace("a_network_that_cannot_be_used_stops_naosd") {
        return;
    }
    let said = fails_to_start("no-bridge", &CONFIG.replace("naos0", "nope0"));
    assert_eq!(
        said,
        "Error: [network] in the configuration\n\n\
         Caused by:\n    there is no bridge called nope0: make it with `just net-bridge`\n"
    );
    let said = fails_to_start("no-gateway", &CONFIG.replace("10.0.16.1", "10.0.17.1"));
    assert!(
        said.contains("the gateway 10.0.17.1 is not an address on the subnet 10.0.16.0/24"),
        "{said}"
    );
}

// A configuration with a key the manager does not know is an error that
// names the key and the file. Needs no namespace and no guest.
#[test]
fn a_configuration_with_an_unknown_key_stops_naosd() {
    let daemon = Daemon::with("unknown-key", "vmn = \"/usr/bin/naos-linux\"\n");
    let said = daemon.fails_to_start(&[]);
    assert!(said.contains("unknown field `vmn`"), "{said}");
    assert!(said.contains(daemon.config().to_str().unwrap()), "{said}");
    // A file that was named and is not there is one too.
    std::fs::remove_file(daemon.config()).unwrap();
    let said = daemon.fails_to_start(&[]);
    assert!(said.starts_with("Error: Failed to read "), "{said}");
}

// The configuration names the VMM, and the flag names another.
#[test]
fn the_vmm_is_the_flags_and_then_the_configurations() {
    let config = "vmm = \"/nowhere/naos-linux\"\n";
    // The harness gives the flag, and that is the one that is used.
    let daemon = Daemon::start_with("vmm-flag", config);
    assert_eq!(daemon.ok(&["ls"]), "NAME  STATE  MEMORY  ADDRESS  STATUS\n");
    drop(daemon);
    // Without the flag it is the configuration's, which is not there.
    let daemon = Daemon::with("vmm-file", config);
    assert_eq!(
        daemon.fails_to_start(&[]),
        "Error: the VMM /nowhere/naos-linux is not there\n"
    );
}

// With no network, a manager runs VMs that have no cards, and says why
// it will not make one that has.
#[test]
fn with_no_network_a_card_is_refused_with_the_reason() {
    let daemon = Daemon::start("no-network");
    assert_eq!(
        daemon.refused(&["create", "web", "--kernel", "/k", "--net"]),
        "Error: spec.network: this naosd has no network: there is no [network] in its \
         configuration\n"
    );
    assert_eq!(daemon.ok(&["ls"]), "NAME  STATE  MEMORY  ADDRESS  STATUS\n");
    assert_eq!(
        daemon.ok(&["create", "web", "--kernel", "/k"]),
        "web: created\n"
    );
}

// A manager that may make no tap starts all the same, says so, and
// refuses a VM that asks for a card. This test is such a manager's user:
// it runs outside any namespace, as tests do.
#[test]
fn without_cap_net_admin_naosd_starts_and_refuses_a_card() {
    if net::has_net_admin() {
        eprintln!("skipping: this test holds CAP_NET_ADMIN, and so would its naosd");
        return;
    }
    // The bridge is not looked for: it could not be used.
    let mut daemon = Daemon::start_with("no-cap", CONFIG);
    assert_eq!(
        daemon.refused(&["create", "web", "--kernel", "/k", "--net"]),
        "Error: spec.network: this naosd lacks CAP_NET_ADMIN, without which it can make no tap\n"
    );
    assert_eq!(
        daemon.ok(&["create", "web", "--kernel", "/k"]),
        "web: created\n"
    );
    let (code, log) = daemon.end(libc::SIGTERM);
    assert_eq!(code, Some(0));
    assert!(
        log.contains("naosd: no VM can have a network card: this naosd lacks CAP_NET_ADMIN"),
        "{log}"
    );
}
