//! `naosd` and `naos` as processes, with real VMMs and real guests.
//!
//! The tests that boot a guest skip themselves without KVM or the guest
//! images, as the VMM's own do. None of them is skipped for want of a
//! VMM: without one they fail.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{busybox_initramfs_path, kernel_path, kvm_accessible, scratch, vmm_path};
use hyper::Method;
use naos_manager::client::Client;

/// A guest that says who it is and then waits for ever.
fn cmdline(says: &str) -> String {
    format!(
        "console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/sh -- -c \"echo guest-says-{says}; read line\""
    )
}

fn guests_can_run() -> bool {
    let able = kvm_accessible() && kernel_path().exists() && busybox_initramfs_path().exists();
    if !able {
        eprintln!("skipping: needs /dev/kvm, testdata/vmlinux and testdata/initramfs.cpio.gz");
    }
    able
}

/// A `naosd` on directories of its own. It is told to end, and waited
/// for, when the test is done with it.
struct Daemon {
    child: Option<Child>,
    base: PathBuf,
}

impl Daemon {
    fn start(name: &str) -> Self {
        let base = scratch(name);
        let mut daemon = Self { child: None, base };
        daemon.child = Some(daemon.spawn());
        let end = Instant::now() + Duration::from_secs(20);
        while !daemon.socket().exists() {
            assert!(Instant::now() < end, "naosd never made its socket");
            std::thread::sleep(Duration::from_millis(5));
        }
        daemon
    }

    /// Start a `naosd` on this one's directories.
    fn spawn(&self) -> Child {
        Command::new(env!("CARGO_BIN_EXE_naosd"))
            .arg("--state-dir")
            .arg(self.state())
            .arg("--runtime-dir")
            .arg(self.runtime())
            .arg("--vmm")
            .arg(vmm_path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("naosd runs")
    }

    fn state(&self) -> PathBuf {
        self.base.join("s")
    }

    fn runtime(&self) -> PathBuf {
        self.base.join("r")
    }

    fn socket(&self) -> PathBuf {
        self.runtime().join("naosd.sock")
    }

    /// Run `naos` with `args` against this manager.
    fn naos(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_naos"))
            .arg("--socket")
            .arg(self.socket())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("naos runs")
    }

    /// Run `naos`, which must succeed, and return what it printed.
    fn ok(&self, args: &[&str]) -> String {
        let output = self.naos(args);
        assert!(
            output.status.success(),
            "naos {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// Run `naos`, which must fail, and return its reason.
    fn refused(&self, args: &[&str]) -> String {
        let output = self.naos(args);
        assert_eq!(output.status.code(), Some(1), "naos {args:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "", "naos {args:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    /// Create a VM whose guest says `name` and waits.
    fn create(&self, name: &str) {
        let (kernel, initramfs) = (kernel_path(), busybox_initramfs_path());
        let made = self.ok(&[
            "create",
            name,
            "--kernel",
            kernel.to_str().unwrap(),
            "--initramfs",
            initramfs.to_str().unwrap(),
            "--mem",
            "128",
            "--cmdline",
            &cmdline(name),
        ]);
        assert_eq!(made, format!("{name}: created\n"));
    }

    /// The state `naos info --json` gives for a VM.
    fn state_of(&self, name: &str) -> String {
        let vm: serde_json::Value =
            serde_json::from_str(&self.ok(&["info", name, "--json"])).unwrap();
        vm["state"].as_str().unwrap().to_owned()
    }

    /// How many times the guest of `name` has said who it is.
    fn said(&self, name: &str) -> usize {
        let console = self.state().join("vms").join(name).join("console.log");
        let text = std::fs::read(console).unwrap_or_default();
        String::from_utf8_lossy(&text)
            .lines()
            .filter(|line| line.trim() == format!("guest-says-{name}"))
            .count()
    }

    /// Wait until the guest of `name` has said who it is `times` times.
    fn until_said(&self, name: &str, times: usize) {
        let end = Instant::now() + Duration::from_secs(30);
        while self.said(name) < times {
            assert!(
                Instant::now() < end,
                "the guest of {name} said it {} times, not {times}",
                self.said(name)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The pids of the VMMs that were started from this manager's
    /// directories and have not ended.
    fn vmms(&self) -> Vec<u32> {
        let marker = self.state();
        let marker = marker.to_str().unwrap();
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| {
                let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let line = String::from_utf8_lossy(&line);
                line.contains("--reusable") && line.contains(marker) && common::alive(*pid)
            })
            .collect()
    }

    /// Tell `naosd` to end with `signal`, wait for it, and return what it
    /// logged.
    fn end(&mut self, signal: i32) -> (Option<i32>, String) {
        let child = self.child.take().expect("naosd is running");
        let pid = i32::try_from(child.id()).unwrap();
        // SAFETY: kill takes no pointers. The pid is a child of this
        // process that has not been waited for.
        unsafe { libc::kill(pid, signal) };
        let output = child.wait_with_output().unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    /// Every file under the manager's directories, as paths from them.
    fn files(&self) -> Vec<String> {
        fn walk(directory: &Path, base: &Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, base, found);
                }
                found.push(path.strip_prefix(base).unwrap().display().to_string());
            }
        }
        let mut found = Vec::new();
        walk(&self.base, &self.base, &mut found);
        found.sort();
        found
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.child.is_some() {
            self.end(libc::SIGTERM);
        }
        // Whatever a failed test left running.
        for pid in self.vmms() {
            // SAFETY: kill takes no pointers. The pid is of a VMM that
            // this test's manager started.
            unsafe { libc::kill(i32::try_from(pid).unwrap(), libc::SIGKILL) };
        }
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

// The whole life of a VM, through `naos`: created, started, listed as
// running with its guest's output in its console file, paused, resumed,
// rebooted, stopped, started again, stopped and removed. Nothing of it is
// left: no file and no process.
#[test]
fn a_vm_lives_its_whole_life_through_naos() {
    if !guests_can_run() {
        return;
    }
    let mut daemon = Daemon::start("life");
    let empty = daemon.files();
    assert_eq!(daemon.ok(&["ls"]), "NAME  STATE  MEMORY  STATUS\n");

    daemon.create("web");
    assert_eq!(
        daemon.ok(&["ls"]),
        "NAME  STATE    MEMORY   STATUS\nweb   created  128 MiB\n"
    );
    assert_eq!(daemon.vmms(), Vec::<u32>::new());

    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    assert_eq!(
        daemon.ok(&["ls"]),
        "NAME  STATE    MEMORY   STATUS\nweb   running  128 MiB\n"
    );
    daemon.until_said("web", 1);
    let vmms = daemon.vmms();
    assert_eq!(vmms.len(), 1);
    let host: serde_json::Value = serde_json::from_str(&daemon.ok(&["host", "--json"])).unwrap();
    assert_eq!(
        (&host["vms"], &host["memory_given_mib"]),
        (&1.into(), &128.into())
    );

    // What a running VM refuses.
    for refused in ["start", "resume", "rm"] {
        assert_eq!(
            daemon.refused(&[refused, "web"]),
            "Error: the VM is running\n",
            "{refused}"
        );
    }
    assert_eq!(daemon.ok(&["pause", "web"]), "web: paused\n");
    assert_eq!(daemon.state_of("web"), "paused");
    // And a paused one.
    for refused in ["start", "pause", "rm"] {
        assert_eq!(
            daemon.refused(&[refused, "web"]),
            "Error: the VM is paused\n",
            "{refused}"
        );
    }
    assert_eq!(daemon.ok(&["resume", "web"]), "web: running\n");
    // A reboot is the same VMM with a guest that boots again.
    assert_eq!(daemon.ok(&["reboot", "web"]), "web: running\n");
    daemon.until_said("web", 2);
    assert_eq!(daemon.vmms(), vmms);
    assert_eq!(daemon.state_of("web"), "running");

    assert_eq!(daemon.ok(&["stop", "web"]), "web: stopped\n");
    assert_eq!(daemon.vmms(), Vec::<u32>::new());
    assert_eq!(
        daemon.ok(&["ls"]),
        "NAME  STATE    MEMORY   STATUS\nweb   stopped  128 MiB\n"
    );
    for refused in ["stop", "reboot", "pause", "resume"] {
        assert_eq!(
            daemon.refused(&[refused, "web"]),
            "Error: the VM is stopped\n",
            "{refused}"
        );
    }
    // None of which did anything to it.
    assert_eq!(daemon.state_of("web"), "stopped");
    // A stopped VM keeps its console, and starts again with a new VMM.
    assert_eq!(daemon.said("web"), 2);
    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    daemon.until_said("web", 3);
    assert_ne!(daemon.vmms(), vmms);
    let info = daemon.ok(&["info", "web"]);
    assert!(info.starts_with("name:     web\n"), "{info}");
    assert!(
        info.contains("\nstate:    running\n") && !info.contains("error:"),
        "{info}"
    );

    assert_eq!(daemon.ok(&["stop", "web"]), "web: stopped\n");
    assert_eq!(daemon.ok(&["rm", "web"]), "web: deleted\n");
    assert_eq!(daemon.ok(&["ls"]), "NAME  STATE  MEMORY  STATUS\n");
    assert_eq!(daemon.vmms(), Vec::<u32>::new());
    assert_eq!(daemon.files(), empty);

    let (code, log) = daemon.end(libc::SIGTERM);
    assert_eq!(code, Some(0), "{log}");
    let uid = std::fs::metadata(daemon.state()).map(|m| std::os::unix::fs::MetadataExt::uid(&m));
    let uid = uid.unwrap();
    // Who asked for each change is in the log.
    for line in [
        format!("naosd: uid {uid}: create web: created"),
        format!("naosd: uid {uid}: start web: running"),
        format!("naosd: uid {uid}: rm web: deleted"),
    ] {
        let line = line.replace("rm web", "delete web");
        assert!(
            log.lines().any(|logged| logged == line),
            "no {line:?} in:\n{log}"
        );
    }
}

// Two VMs at once: each has its own VMM, console and state, and what is
// done to one is not done to the other. When the manager is told to end
// it stops them both, and the next manager finds them stopped.
#[test]
fn two_vms_run_at_once_and_ending_the_manager_stops_them() {
    if !guests_can_run() {
        return;
    }
    let mut daemon = Daemon::start("two");
    daemon.create("one");
    daemon.create("two");
    daemon.ok(&["start", "one"]);
    daemon.ok(&["start", "two"]);
    daemon.until_said("one", 1);
    daemon.until_said("two", 1);
    assert_eq!(daemon.vmms().len(), 2);
    assert_eq!((daemon.said("one"), daemon.said("two")), (1, 1));

    daemon.ok(&["pause", "one"]);
    assert_eq!(
        daemon.ok(&["ls"]),
        "NAME  STATE    MEMORY   STATUS\none   paused   128 MiB\ntwo   running  128 MiB\n"
    );
    daemon.ok(&["reboot", "two"]);
    daemon.until_said("two", 2);
    assert_eq!(
        (daemon.said("one"), daemon.state_of("one")),
        (1, "paused".to_owned())
    );
    daemon.ok(&["stop", "one"]);
    assert_eq!(daemon.vmms().len(), 1);
    assert_eq!(daemon.state_of("two"), "running");
    daemon.ok(&["start", "one"]);

    // SIGINT ends it as SIGTERM does.
    let (code, log) = daemon.end(libc::SIGINT);
    assert_eq!(code, Some(0), "{log}");
    assert_eq!(daemon.vmms(), Vec::<u32>::new());
    assert!(!daemon.socket().exists());

    daemon.child = Some(daemon.spawn());
    let end = Instant::now() + Duration::from_secs(20);
    while !daemon.socket().exists() {
        assert!(Instant::now() < end, "the next naosd never made its socket");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        daemon.ok(&["ls"]),
        "NAME  STATE    MEMORY   STATUS\none   stopped  128 MiB\ntwo   stopped  128 MiB\n"
    );
    // And they start again.
    daemon.ok(&["start", "two"]);
    daemon.until_said("two", 3);
}

// A VM that cannot start: the reason is the VMM's own, `naos` prints it
// and exits with 1, and the VM is as it was, with the reason on it.
#[test]
fn a_vm_that_cannot_start_says_why() {
    let daemon = Daemon::start("cannot");
    daemon.ok(&["create", "broken", "--kernel", "/nonexistent/vmlinux"]);
    let why = daemon.refused(&["start", "broken"]);
    assert!(
        why.starts_with("Error: Failed to open kernel file /nonexistent/vmlinux: No such file"),
        "{why}"
    );
    assert_eq!(daemon.vmms(), Vec::<u32>::new());
    let listed = daemon.ok(&["ls"]);
    assert!(
        listed.contains("broken  created  256 MiB  error: Failed to open kernel file"),
        "{listed}"
    );
    let info = daemon.ok(&["info", "broken"]);
    assert!(
        info.contains("\nstate:    created\nerror:    Failed to open kernel file"),
        "{info}"
    );
    // It is removed like any other.
    assert_eq!(daemon.ok(&["rm", "broken"]), "broken: deleted\n");
}

/// Send one request to a manager and return the status and the body of
/// its answer, which must be JSON.
async fn ask(
    client: &Client,
    method: Method,
    path: &str,
    body: Option<&str>,
) -> (u16, serde_json::Value) {
    let body = body.map(|body| body.as_bytes().to_vec());
    let (status, answer) = client.send(method, path, body).await.unwrap();
    let answer = serde_json::from_slice(&answer)
        .unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&answer)));
    (status, answer)
}

/// The body of a refusal.
fn refusal(code: &str, message: &str) -> serde_json::Value {
    serde_json::json!({ "code": code, "message": message })
}

const GOOD: &str = r#"{"name": "web", "spec": {"kernel": "/k"}}"#;

// What `POST /v1/vms` refuses, as the API gives it: the status, and a
// body with the code and the reason. A body that is not the type is a
// 400 like any other, and not the 422 the framework would give.
#[tokio::test]
async fn a_create_that_is_refused_has_its_status_and_body() {
    let daemon = Daemon::start("bodies");
    let client = &Client::new(&daemon.socket());
    let (status, vm) = ask(client, Method::POST, "/v1/vms", Some(GOOD)).await;
    assert_eq!(status, 201);
    assert_eq!(
        (&vm["name"], &vm["state"], &vm["status"]),
        (&"web".into(), &"created".into(), &"none".into())
    );
    assert_eq!(vm["spec"]["memory_mib"], 256);

    // 409: the name is taken.
    assert_eq!(
        ask(client, Method::POST, "/v1/vms", Some(GOOD)).await,
        (
            409,
            refusal("name_taken", "there is already a VM called web")
        )
    );
    // 400: what was sent is not a VM to make.
    for (body, message) in [
        (
            r#"{"name": "Web", "spec": {"kernel": "/k"}}"#,
            "name: a name is made of lower-case letters, digits and hyphens",
        ),
        (
            r#"{"name": "a", "spec": {"kernel": "k"}}"#,
            "spec.kernel: k is not an absolute path",
        ),
        (
            r#"{"name": "a", "spec": {"kernel": "/k", "memory_mib": 0}}"#,
            "spec.memory_mib: a VM needs some memory",
        ),
    ] {
        assert_eq!(
            ask(client, Method::POST, "/v1/vms", Some(body)).await,
            (400, refusal("invalid", message)),
            "{body}"
        );
    }
    // 400 and not 422: a body that is not the type, or not JSON.
    for body in [
        r#"{"name": "a""#,
        r#"{"name": "a"}"#,
        r#"{"name": "a", "spec": {"kernel": "/k", "vcpus": 2}}"#,
        r#"{"name": "a", "spec": {"kernel": "/k"}, "state": "running"}"#,
        "",
    ] {
        let (status, answer) = ask(client, Method::POST, "/v1/vms", Some(body)).await;
        assert_eq!(
            (status, &answer["code"]),
            (400, &"invalid".into()),
            "{body}: {answer}"
        );
        assert!(
            answer["message"]
                .as_str()
                .is_some_and(|why| !why.is_empty()),
            "{body}"
        );
    }
}

// Every other refusal that can be reached without a guest: no such VM,
// no such route, a state that does not allow it, and a start that fails.
#[tokio::test]
async fn every_refusal_has_its_status_and_body() {
    let daemon = Daemon::start("refusals");
    let client = &Client::new(&daemon.socket());
    assert_eq!(
        ask(client, Method::POST, "/v1/vms", Some(GOOD)).await.0,
        201
    );
    // 404: no such VM, whatever is asked of it.
    for (method, path) in [
        (Method::GET, "/v1/vms/none"),
        (Method::DELETE, "/v1/vms/none"),
        (Method::POST, "/v1/vms/none/start"),
        (Method::POST, "/v1/vms/none/stop"),
        (Method::POST, "/v1/vms/none/reboot"),
        (Method::POST, "/v1/vms/none/pause"),
        (Method::POST, "/v1/vms/none/resume"),
    ] {
        assert_eq!(
            ask(client, method.clone(), path, None).await,
            (404, refusal("not_found", "there is no VM called none")),
            "{method} {path}"
        );
    }
    // 404: no such route, and a method a route does not have.
    for (method, path) in [
        (Method::GET, "/"),
        (Method::GET, "/v2/vms"),
        (Method::GET, "/v1/vms/web/console"),
        (Method::POST, "/v1/vms/web/destroy"),
        (Method::PUT, "/v1/vms/web"),
        (Method::GET, "/v1/vms/web/start"),
        (Method::DELETE, "/v1/host"),
    ] {
        assert_eq!(
            ask(client, method.clone(), path, None).await,
            (404, refusal("not_found", "there is no such route")),
            "{method} {path}"
        );
    }
    // 409: the state does not allow it.
    for action in ["stop", "reboot", "pause", "resume"] {
        assert_eq!(
            ask(client, Method::POST, &format!("/v1/vms/web/{action}"), None).await,
            (409, refusal("wrong_state", "the VM is created")),
            "{action}"
        );
    }
    // 500: it was allowed and tried, and it failed.
    let (status, answer) = ask(client, Method::POST, "/v1/vms/web/start", None).await;
    assert_eq!(
        (status, &answer["code"]),
        (500, &"failed".into()),
        "{answer}"
    );
    assert!(
        answer["message"]
            .as_str()
            .unwrap()
            .starts_with("Failed to open kernel file /k"),
        "{answer}"
    );

    // What is not a refusal.
    let (status, vms) = ask(client, Method::GET, "/v1/vms", None).await;
    assert_eq!((status, vms.as_array().unwrap().len()), (200, 1));
    assert_eq!(vms[0]["status"], "error");
    let (status, host) = ask(client, Method::GET, "/v1/host", None).await;
    assert_eq!((status, &host["vms"]), (200, &1.into()));
    assert_eq!(host["version"], env!("CARGO_PKG_VERSION"));
    let (status, vm) = ask(client, Method::DELETE, "/v1/vms/web", None).await;
    assert_eq!((status, &vm["state"]), (200, &"deleted".into()));

    // And as `naos` gives a refusal: its reason, and 1.
    assert_eq!(
        daemon.refused(&["info", "web"]),
        "Error: there is no VM called web\n"
    );
    assert_eq!(
        daemon.refused(&["create", "Web", "--kernel", "/k"]),
        "Error: name: a name is made of lower-case letters, digits and hyphens\n"
    );
}

// The socket is for its owner and its group, a second naosd on the same
// state refuses and touches nothing, and a naos with no naosd says so.
#[test]
fn one_naosd_has_the_state_and_the_socket_is_for_its_group() {
    let daemon = Daemon::start("one");
    let mode = std::fs::metadata(daemon.socket())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o660);
    let mode = std::fs::metadata(daemon.state())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    daemon.ok(&["create", "web", "--kernel", "/k"]);

    // The same state directory, and a runtime directory of its own.
    let second = Command::new(env!("CARGO_BIN_EXE_naosd"))
        .arg("--state-dir")
        .arg(daemon.state())
        .arg("--runtime-dir")
        .arg(daemon.base.join("r2"))
        .arg("--vmm")
        .arg(vmm_path())
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(1));
    let why = String::from_utf8_lossy(&second.stderr);
    assert!(why.contains("another naosd is running on"), "{why}");
    assert!(!daemon.base.join("r2").join("naosd.sock").exists());
    // And the same runtime directory: the first one's socket is still its.
    let second = daemon.spawn().wait_with_output().unwrap();
    assert_eq!(second.status.code(), Some(1));
    assert!(daemon.socket().exists());
    assert!(daemon.ok(&["ls"]).contains("web   created"));

    let nobody = Command::new(env!("CARGO_BIN_EXE_naos"))
        .arg("--socket")
        .arg(daemon.base.join("nothing.sock"))
        .arg("ls")
        .output()
        .unwrap();
    assert_eq!(nobody.status.code(), Some(1));
    let why = String::from_utf8_lossy(&nobody.stderr);
    assert!(
        why.starts_with("Error: Failed to connect to naosd at "),
        "{why}"
    );

    // The document it prints is the one in the repository.
    let printed = Command::new(env!("CARGO_BIN_EXE_naosd"))
        .arg("openapi")
        .output()
        .unwrap();
    assert!(printed.status.success());
    let committed = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../openapi/naosd.json");
    assert_eq!(
        String::from_utf8(printed.stdout).unwrap(),
        std::fs::read_to_string(committed).unwrap()
    );
}
