//! `naosd` and `naos` as processes, with real VMMs and real guests.
//!
//! The tests that boot a guest skip themselves without KVM or the guest
//! images, as the VMM's own do. None of them is skipped for want of a
//! VMM: without one they fail.

mod common;

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Daemon, guests_can_run, vmm_path};
use hyper::Method;
use naos_manager::client::Client;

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
    assert_eq!(daemon.ok(&["ls"]), "NAME  STATE  MEMORY  ADDRESS  STATUS\n");

    daemon.create("web");
    assert_eq!(
        daemon.ok(&["ls"]),
        "NAME  STATE    MEMORY   ADDRESS  STATUS\nweb   created  128 MiB\n"
    );
    assert_eq!(daemon.vmms(), Vec::<u32>::new());

    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    assert_eq!(
        daemon.ok(&["ls"]),
        "NAME  STATE    MEMORY   ADDRESS  STATUS\nweb   running  128 MiB\n"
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
        "NAME  STATE    MEMORY   ADDRESS  STATUS\nweb   stopped  128 MiB\n"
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
    assert_eq!(daemon.ok(&["ls"]), "NAME  STATE  MEMORY  ADDRESS  STATUS\n");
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
// it leaves them running, the next manager finds them, and `stop --all`
// stops them.
#[test]
fn two_vms_run_at_once_and_outlive_the_manager() {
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
        "NAME  STATE    MEMORY   ADDRESS  STATUS\none   paused   128 MiB\ntwo   running  128 MiB\n"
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

    // SIGINT ends it as SIGTERM does, and neither stops a VM.
    let vmms = daemon.vmms();
    let (code, log) = daemon.end(libc::SIGINT);
    assert_eq!(code, Some(0), "{log}");
    assert_eq!(daemon.vmms(), vmms);
    assert!(!daemon.socket().exists());

    // The next one finds them as they are.
    daemon.up();
    assert_eq!(
        daemon.ok(&["ls"]),
        "NAME  STATE    MEMORY   ADDRESS  STATUS\none   running  128 MiB\ntwo   running  128 MiB\n"
    );
    assert_eq!(daemon.vmms(), vmms);
    daemon.ok(&["pause", "two"]);
    // Stopping them all is a thing to ask for.
    assert_eq!(
        daemon.ok(&["stop", "--all"]),
        "one: stopped\ntwo: stopped\n"
    );
    assert_eq!(daemon.vmms(), Vec::<u32>::new());
    // With nothing to stop it stops nothing, and that is not an error.
    assert_eq!(daemon.ok(&["stop", "--all"]), "");
    assert_eq!(daemon.ok(&["stop", "--all", "--json"]), "[]\n");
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
        listed.contains("broken  created  256 MiB           error: Failed to open kernel file"),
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
        (Method::POST, "/v1/vms/web/console"),
        (Method::POST, "/v1/events"),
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

/// What a `naos logs -f` has printed so far, read on a thread of its
/// own, and the process.
struct Following {
    child: std::process::Child,
    printed: Arc<Mutex<String>>,
}

impl Following {
    fn start(daemon: &Daemon, name: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_naos"))
            .arg("--socket")
            .arg(daemon.socket())
            .args(["logs", "-f", name])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("naos runs");
        let mut out = child.stdout.take().expect("its output is a pipe");
        let printed = Arc::new(Mutex::new(String::new()));
        let filled = Arc::clone(&printed);
        std::thread::spawn(move || {
            let mut piece = [0; 4096];
            while let Ok(read @ 1..) = out.read(&mut piece) {
                let text = String::from_utf8_lossy(&piece[..read]).into_owned();
                filled.lock().unwrap().push_str(&text);
            }
        });
        Self { child, printed }
    }

    /// How many times the guest has said who it is, as far as this has
    /// been sent.
    fn said(&self, name: &str) -> usize {
        let wanted = format!("guest-says-{name}");
        let printed = self.printed.lock().unwrap();
        printed.lines().filter(|line| line.trim() == wanted).count()
    }

    fn until_said(&self, name: &str, times: usize) {
        let end = Instant::now() + Duration::from_secs(30);
        while self.said(name) < times {
            assert!(
                Instant::now() < end,
                "the follower was sent {} of {times}: {:?}",
                self.said(name),
                self.printed.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

// `naos logs` prints what the guest has printed, and with `-f` goes on
// printing as the guest does: through a reboot, which is the same VMM,
// and through a stop and a start, which is another. It ends when the
// manager does.
#[test]
fn naos_logs_prints_a_console_and_follows_it() {
    if !guests_can_run() {
        return;
    }
    let mut daemon = Daemon::start("logs");
    daemon.create("web");
    // Nothing yet, and a follower that is there before the guest is.
    assert_eq!(daemon.ok(&["logs", "web"]), "");
    let mut following = Following::start(&daemon, "web");
    assert_eq!(
        daemon.refused(&["logs", "none"]),
        "Error: there is no VM called none\n"
    );

    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    following.until_said("web", 1);
    // The whole console is the file, as it is.
    daemon.until_said("web", 1);
    let whole = daemon.ok(&["logs", "web"]);
    assert!(whole.contains("Linux version"), "{whole}");
    assert!(daemon.console("web").starts_with(&whole));

    // A reboot is the same VMM, and the guest's second boot follows its
    // first.
    assert_eq!(daemon.ok(&["reboot", "web"]), "web: running\n");
    following.until_said("web", 2);
    // A stop and a start is another VMM, which goes on in the same file.
    assert_eq!(daemon.ok(&["stop", "web"]), "web: stopped\n");
    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    following.until_said("web", 3);
    let whole = daemon.ok(&["logs", "web"]);
    assert_eq!(whole.matches("Linux version").count(), 3, "{whole}");
    // What was followed is what the file holds, from its beginning.
    daemon.until_said("web", 3);
    let followed = following.printed.lock().unwrap().clone();
    assert!(daemon.console("web").starts_with(&followed));
    assert!(followed.starts_with(&whole[..whole.len().min(followed.len())]));

    // A manager that ends does not wait for a follower, and the follower
    // ends with it.
    let began = Instant::now();
    let (code, _) = daemon.end(libc::SIGTERM);
    assert_eq!(code, Some(0));
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    let ended = following.child.wait().unwrap();
    assert_eq!(ended.code(), Some(0));
    // The guest goes on, and the next manager's follower has all of it.
    daemon.up();
    assert_eq!(daemon.state_of("web"), "running");
    let again = Following::start(&daemon, "web");
    again.until_said("web", 3);
    assert_eq!(daemon.ok(&["stop", "--all"]), "web: stopped\n");
}

// A client of the events sees a VM that is started and stopped go
// through `starting`, `running`, `stopping` and `stopped`, in that
// order, as the VM does.
#[test]
fn the_events_of_a_start_and_a_stop_come_in_order() {
    if !guests_can_run() {
        return;
    }
    let daemon = Daemon::start("events");
    daemon.create("web");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = Client::new(&daemon.socket());
    let mut events = runtime.block_on(client.follow("/v1/events")).unwrap();

    assert_eq!(daemon.ok(&["start", "web"]), "web: running\n");
    // A reboot is no event: the VM is running before it and after.
    assert_eq!(daemon.ok(&["reboot", "web"]), "web: running\n");
    assert_eq!(daemon.ok(&["stop", "web"]), "web: stopped\n");

    let states = runtime.block_on(async {
        let mut text = String::new();
        loop {
            let states: Vec<String> = text
                .split("\n\n")
                .filter_map(|event| event.strip_prefix("event: vm\ndata: "))
                .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
                .map(|vm| {
                    assert_eq!(vm["name"], "web");
                    vm["state"].as_str().unwrap().to_owned()
                })
                .collect();
            if states.len() >= 4 {
                return states;
            }
            let piece = tokio::time::timeout(Duration::from_secs(30), events.next())
                .await
                .unwrap_or_else(|_| panic!("four events never came; these did: {states:?}"))
                .unwrap()
                .expect("the events ended");
            text.push_str(&String::from_utf8_lossy(&piece));
        }
    });
    assert_eq!(states, ["starting", "running", "stopping", "stopped"]);
}
