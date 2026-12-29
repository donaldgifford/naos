//! The manager against a stand-in VMM: what it does when a VMM answers as
//! it should, and when it does not answer, answers as another VM's, dies,
//! or stops telling. None of this needs KVM.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::{Mode, SLEEPING_VMM, StandIn, alive, scratch};
use naos_api::manager::{ApiError, CreateVm, ErrorCode, Vm, VmSpec};
use naos_api::protocol::{Request, State, Status};
use naos_manager::manager::Manager;
use naos_manager::paths::Paths;
use naos_manager::states::Action;
use naos_manager::store::{Record, Store, new_id};
use naos_manager::vm::Limits;

/// A manager on directories of its own, whose VMM is a script.
struct Host {
    manager: Manager,
    paths: Paths,
    vmm: PathBuf,
}

/// Limits short enough to be met in a test, and long enough not to be
/// met by a machine that is busy.
fn short() -> Limits {
    Limits {
        start: Duration::from_secs(10),
        answer: Duration::from_secs(10),
        stop: Duration::from_secs(10),
    }
}

impl Host {
    fn new(name: &str, script: &str, limits: Limits) -> Self {
        let base = scratch(name);
        let vmm = base.join("vmm.sh");
        std::fs::write(&vmm, script).unwrap();
        std::fs::set_permissions(&vmm, std::fs::Permissions::from_mode(0o755)).unwrap();
        let paths = Paths {
            state: base.join("s"),
            runtime: base.join("r"),
        };
        let manager = Self::open(&paths, &vmm, limits);
        Self {
            manager,
            paths,
            vmm,
        }
    }

    fn open(paths: &Paths, vmm: &std::path::Path, limits: Limits) -> Manager {
        let store = Store::open(paths.clone()).unwrap();
        Manager::open(store, vmm.to_owned(), "testhost".to_owned(), limits).unwrap()
    }

    /// Create a VM with nothing but a kernel.
    async fn create(&self, name: &str) -> Vm {
        let new = CreateVm {
            name: name.to_owned(),
            spec: VmSpec::new(PathBuf::from("/k")),
        };
        self.manager.create(new).await.unwrap()
    }

    /// A stand-in for the VMM of `vm`.
    fn stand_in(&self, vm: &Vm) -> StandIn {
        StandIn::at(
            &self.paths.vmm_socket(&vm.name),
            &vm.id,
            &self.paths.vm(&vm.name),
        )
    }

    /// Wait until the VM called `name` is as `wanted` says.
    async fn until(&self, name: &str, wanted: impl Fn(&Vm) -> bool) -> Vm {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let vm = self.manager.get(name).unwrap();
            if wanted(&vm) {
                return vm;
            }
            assert!(Instant::now() < end, "never: the VM is {vm:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn end(self) {
        self.manager.shutdown().await;
        let _ = std::fs::remove_dir_all(self.paths.state.parent().unwrap());
    }
}

fn refused(answer: Result<Vm, ApiError>) -> (ErrorCode, String) {
    let error = answer.expect_err("it was not refused");
    (error.code, error.message)
}

/// Wait until `pid` is no longer a running process.
async fn gone(pid: u32) {
    let end = Instant::now() + Duration::from_secs(20);
    while alive(pid) {
        assert!(Instant::now() < end, "the process {pid} is still there");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// A start: the definition is written, the VMM is started with it and the
// VM's id, and the VM is running when the VMM says so. What is asked of a
// running VM is passed on, and the VM is what the VMM then says it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_is_started_asked_things_and_stopped() {
    let host = Host::new("life", SLEEPING_VMM, short());
    let vm = host.create("web").await;
    assert_eq!((vm.state, vm.status), (State::Created, Status::None));
    assert_eq!(vm.host, "testhost");
    let vmm = host.stand_in(&vm);

    let started = host.manager.act("web", Action::Start).await.unwrap();
    assert_eq!(started.state, State::Running);
    assert_eq!(host.manager.get("web").unwrap(), started);
    assert_eq!(host.manager.host().memory_given_mib, 256);

    // How the VMM was started.
    let directory = host.paths.vm("web");
    let args = std::fs::read_to_string(directory.join("vmm.args")).unwrap();
    assert_eq!(
        args.trim(),
        format!(
            "--reusable --id {} --config {} --api-socket {}",
            vm.id,
            host.paths.definition("web").display(),
            host.paths.vmm_socket("web").display()
        )
    );
    let definition = std::fs::read_to_string(host.paths.definition("web")).unwrap();
    let definition: serde_json::Value = serde_json::from_str(&definition).unwrap();
    assert_eq!(definition["kernel"], "/k");
    assert_eq!(
        definition["console"]["file"],
        host.paths.console("web").to_str().unwrap()
    );
    assert_eq!(definition.get("net"), None);
    // It is in a session of its own, and not the manager's.
    let pid = vmm.pid().unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let session: u32 = stat
        .rsplit_once(") ")
        .unwrap()
        .1
        .split(' ')
        .nth(3)
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(session, pid, "the VMM is not the leader of a session");
    // The record on disk says what the API says.
    let record = std::fs::read_to_string(host.paths.record("web")).unwrap();
    assert!(record.contains(r#""state": "running""#), "{record}");

    for (action, state) in [
        (Action::Pause, State::Paused),
        (Action::Resume, State::Running),
        (Action::Reboot, State::Running),
        (Action::Pause, State::Paused),
        (Action::Reboot, State::Running),
    ] {
        let vm = host.manager.act("web", action).await.unwrap();
        assert_eq!(vm.state, state, "{action:?}");
        assert_eq!(host.manager.get("web").unwrap().state, state, "{action:?}");
    }
    // What the state does not allow is refused, and the VMM is not asked.
    assert_eq!(
        refused(host.manager.act("web", Action::Resume).await),
        (ErrorCode::WrongState, "the VM is running".to_owned())
    );
    assert_eq!(
        vmm.requests(),
        [
            Request::Watch,
            Request::Pause,
            Request::Resume,
            Request::Reboot,
            Request::Pause,
            Request::Reboot
        ]
    );

    let stopped = host.manager.act("web", Action::Stop).await.unwrap();
    assert_eq!(
        (stopped.state, stopped.status),
        (State::Stopped, Status::None)
    );
    assert_eq!(vmm.requests().last(), Some(&Request::Shutdown));
    assert!(!alive(pid));
    assert!(!host.paths.run("web").exists());
    assert_eq!(host.manager.host().memory_given_mib, 0);

    // A stopped VM is started again: a new process, the same id.
    let again = host.manager.act("web", Action::Start).await.unwrap();
    assert_eq!(again.state, State::Running);
    assert_eq!(again.id, vm.id);
    assert_ne!(vmm.pid().unwrap(), pid);
    host.manager.act("web", Action::Stop).await.unwrap();

    let deleted = host.manager.act("web", Action::Delete).await.unwrap();
    assert_eq!(deleted.state, State::Deleted);
    assert!(!directory.exists());
    assert_eq!(refused(host.manager.get("web")).0, ErrorCode::NotFound);
    assert_eq!(host.manager.list(), []);
    drop(vmm);
    host.end().await;
}

// The guest halts, or the VM fails: the VMM says `stopped`, and the
// manager ends its process and keeps what it said was wrong.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_stops_by_itself_is_stopped_and_its_vmm_ended() {
    let host = Host::new("halts", SLEEPING_VMM, short());
    let vm = host.create("web").await;
    let vmm = host.stand_in(&vm);
    host.manager.act("web", Action::Start).await.unwrap();
    let pid = vmm.pid().unwrap();

    // A guest that resets goes round inside its VMM, and to the manager
    // it is running throughout.
    for state in [State::Stopping, State::Starting, State::Running] {
        vmm.tell(state, None);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(host.manager.get("web").unwrap().state, State::Running);
    assert!(alive(pid));

    vmm.tell(State::Stopped, None);
    let vm = host.until("web", |vm| vm.state == State::Stopped).await;
    assert_eq!((vm.status, vm.status_message.as_str()), (Status::None, ""));
    assert_eq!(vmm.requests().last(), Some(&Request::Shutdown));
    gone(pid).await;
    assert!(!host.paths.run("web").exists());

    // And one that failed: the reason is the VMM's. The stand-in is told
    // that it is a new VMM, whose guest runs.
    vmm.tell(State::Running, None);
    host.manager.act("web", Action::Start).await.unwrap();
    let pid = vmm.pid().unwrap();
    vmm.tell(State::Stopped, Some("the VM failed: a vCPU thread ended"));
    let vm = host.until("web", |vm| vm.state == State::Stopped).await;
    assert_eq!(vm.status, Status::Error);
    assert_eq!(vm.status_message, "the VM failed: a vCPU thread ended");
    gone(pid).await;
    // The error stays until something asked of the VM succeeds.
    vmm.tell(State::Running, None);
    let vm = host.manager.act("web", Action::Start).await.unwrap();
    assert_eq!((vm.state, vm.status), (State::Running, Status::None));
    drop(vmm);
    host.end().await;
}

// A start that fails leaves no process, and the VM as it was, with the
// reason: a VMM that never answers, one that answers as another VM's, and
// one that ends at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_fails_leaves_no_process_and_says_why() {
    let limits = Limits {
        start: Duration::from_millis(400),
        ..short()
    };
    let host = Host::new("fails", SLEEPING_VMM, limits);
    let vm = host.create("web").await;

    // Never answers.
    let vmm = host.stand_in(&vm);
    vmm.mode(Mode::Silent);
    let before = Instant::now();
    let (code, why) = refused(host.manager.act("web", Action::Start).await);
    assert!(
        before.elapsed() < Duration::from_secs(5),
        "the start waited"
    );
    assert_eq!(code, ErrorCode::Failed);
    assert_eq!(
        why,
        "the VMM did not say that the guest was running within 400ms"
    );
    let vm = host.manager.get("web").unwrap();
    assert_eq!((vm.state, vm.status), (State::Created, Status::Error));
    assert_eq!(vm.status_message, why);
    assert!(!alive(vmm.pid().unwrap()));
    assert!(!host.paths.run("web").exists());
    drop(vmm);

    // Nothing listens at all.
    let (_, why) = refused(host.manager.act("web", Action::Start).await);
    assert_eq!(
        why,
        "the VMM did not say that the guest was running within 400ms"
    );
    let pid: u32 = std::fs::read_to_string(host.paths.vm("web").join("vmm.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!alive(pid));

    // Answers, and is not this VM's VMM.
    let other = StandIn::at(
        &host.paths.vmm_socket("web"),
        "another-id",
        &host.paths.vm("web"),
    );
    let (code, why) = refused(host.manager.act("web", Action::Start).await);
    assert_eq!(code, ErrorCode::Failed);
    assert_eq!(why, "what answers on the VM's socket is not this VM's VMM");
    assert!(!alive(other.pid().unwrap()));
    assert_eq!(host.manager.get("web").unwrap().state, State::Created);
    drop(other);

    // Says the VM stopped with an error before it ever ran.
    let failing = host.stand_in(&vm);
    failing.tell(State::Stopped, Some("Failed to open kernel file /k"));
    let (_, why) = refused(host.manager.act("web", Action::Start).await);
    assert_eq!(why, "Failed to open kernel file /k");
    assert!(!alive(failing.pid().unwrap()));
    drop(failing);

    // A VM that was stopped is stopped still, and not `created`.
    let vmm = host.stand_in(&vm);
    host.manager.act("web", Action::Start).await.unwrap();
    host.manager.act("web", Action::Stop).await.unwrap();
    vmm.mode(Mode::Silent);
    refused(host.manager.act("web", Action::Start).await);
    let vm = host.manager.get("web").unwrap();
    assert_eq!((vm.state, vm.status), (State::Stopped, Status::Error));
    // It can still be deleted.
    host.manager.act("web", Action::Delete).await.unwrap();
    drop(vmm);
    host.end().await;
}

// A VMM that ends at once: the start fails at once, without waiting out
// its time limit, and the reason is what the VMM said as it went.
#[tokio::test(flavor = "multi_thread")]
async fn a_vmm_that_ends_at_once_fails_the_start_with_its_last_word() {
    let script = "#!/bin/sh\necho 'naos: starting' >&2\n\
                  printf 'Error: Failed to open /dev/kvm\\n\\nCaused by:\\n    Permission denied (os error 13)\\n' >&2\n\
                  exit 1\n";
    let host = Host::new("dies", script, short());
    host.create("web").await;
    let before = Instant::now();
    let (code, why) = refused(host.manager.act("web", Action::Start).await);
    assert!(
        before.elapsed() < Duration::from_secs(5),
        "the start waited"
    );
    assert_eq!(code, ErrorCode::Failed);
    assert_eq!(
        why,
        "Failed to open /dev/kvm: Permission denied (os error 13): \
         the VMM ended before it answered: exit status: 1"
    );
    // The same again: an older run's last word is not this run's.
    let (_, again) = refused(host.manager.act("web", Action::Start).await);
    assert_eq!(again, why);

    // A VMM that cannot be run at all.
    std::fs::remove_file(&host.vmm).unwrap();
    let (_, why) = refused(host.manager.act("web", Action::Start).await);
    assert!(why.starts_with("Failed to run the VMM "), "{why}");
    assert_eq!(host.manager.get("web").unwrap().state, State::Created);
    host.end().await;
}

// A VMM that dies behind the manager's back: the VM is stopped, with
// status error, and what the process left is cleared.
#[tokio::test(flavor = "multi_thread")]
async fn a_vmm_that_dies_leaves_a_stopped_vm_with_an_error() {
    let host = Host::new("killed", SLEEPING_VMM, short());
    let vm = host.create("web").await;
    let vmm = host.stand_in(&vm);
    host.manager.act("web", Action::Start).await.unwrap();
    host.manager.act("web", Action::Pause).await.unwrap();

    vmm.kill_process();
    let vm = host.until("web", |vm| vm.state == State::Stopped).await;
    assert_eq!(vm.status, Status::Error);
    assert_eq!(
        vm.status_message,
        "the VMM ended by itself: signal: 9 (SIGKILL)"
    );
    assert!(!host.paths.run("web").exists());
    // It is an ordinary stopped VM: it starts again.
    let vm = host.manager.act("web", Action::Start).await.unwrap();
    assert_eq!((vm.state, vm.status), (State::Running, Status::None));
    drop(vmm);
    host.end().await;
}

// The connection on which the VMM tells is lost while the process lives.
// The manager connects again, and what it is told first is how things now
// are, so that nothing that happened meanwhile is needed.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_connection_is_made_again() {
    let host = Host::new("lost", SLEEPING_VMM, short());
    let vm = host.create("web").await;
    let vmm = host.stand_in(&vm);
    host.manager.act("web", Action::Start).await.unwrap();
    assert_eq!(vmm.requests(), [Request::Watch]);

    // The guest is paused by something else while nobody is told.
    vmm.drop_watchers();
    vmm.tell(State::Paused, None);
    let vm = host.until("web", |vm| vm.state == State::Paused).await;
    assert_eq!(vm.status, Status::None);
    assert_eq!(vmm.requests(), [Request::Watch, Request::Watch]);
    // And from then on it is told as before.
    vmm.tell(State::Running, None);
    host.until("web", |vm| vm.state == State::Running).await;
    assert!(alive(vmm.pid().unwrap()));
    drop(vmm);
    host.end().await;
}

// A VMM that refuses, and one that stops answering: the request fails
// with the reason, within its time limit, and the VM can still be stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_vmm_that_refuses_or_goes_quiet_does_not_hold_the_manager() {
    let limits = Limits {
        answer: Duration::from_millis(300),
        stop: Duration::from_millis(300),
        ..short()
    };
    let host = Host::new("quiet", SLEEPING_VMM, limits);
    let vm = host.create("web").await;
    let vmm = host.stand_in(&vm);
    host.manager.act("web", Action::Start).await.unwrap();

    vmm.mode(Mode::Refusing("the guest will not have it".to_owned()));
    let (code, why) = refused(host.manager.act("web", Action::Pause).await);
    assert_eq!(code, ErrorCode::Failed);
    assert_eq!(why, "the guest will not have it");
    assert_eq!(host.manager.get("web").unwrap().state, State::Running);

    vmm.mode(Mode::Silent);
    let before = Instant::now();
    let (code, why) = refused(host.manager.act("web", Action::Pause).await);
    assert_eq!(code, ErrorCode::Failed);
    assert!(why.ends_with("did not answer within 300ms"), "{why}");
    assert!(
        before.elapsed() < Duration::from_secs(5),
        "the request waited"
    );
    assert_eq!(host.manager.get("web").unwrap().state, State::Running);

    // A stop is not refused for it. `shutdown` goes unanswered, the
    // process does not end, and it is killed.
    let pid = vmm.pid().unwrap();
    let before = Instant::now();
    let vm = host.manager.act("web", Action::Stop).await.unwrap();
    assert_eq!((vm.state, vm.status), (State::Stopped, Status::None));
    assert!(before.elapsed() < Duration::from_secs(5), "the stop waited");
    assert!(!alive(pid));
    drop(vmm);
    host.end().await;
}

// Two clients ask for the same thing at once, and one client goes away in
// the middle. A VM is started once, and a start is finished whoever is
// still waiting for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_does_one_thing_at_a_time_and_finishes_it() {
    let host = Host::new("turns", SLEEPING_VMM, short());
    let vm = host.create("web").await;
    let vmm = host.stand_in(&vm);

    let (one, two) = tokio::join!(
        host.manager.act("web", Action::Start),
        host.manager.act("web", Action::Start)
    );
    let (started, turned_away) = match (one, two) {
        (Ok(vm), Err(error)) | (Err(error), Ok(vm)) => (vm, error),
        both => panic!("one was to start it and one to be refused: {both:?}"),
    };
    assert_eq!(started.state, State::Running);
    assert_eq!(turned_away.code, ErrorCode::WrongState);
    assert_eq!(turned_away.message, "the VM is running");
    assert_eq!(vmm.requests(), [Request::Watch]);
    host.manager.act("web", Action::Stop).await.unwrap();

    // The client gives up before the start is done. It is done all the
    // same, and nothing is left half made.
    let gave_up = tokio::time::timeout(
        Duration::from_micros(1),
        host.manager.act("web", Action::Start),
    )
    .await;
    assert!(
        gave_up.is_err(),
        "the start was done before the client left"
    );
    host.until("web", |vm| vm.state == State::Running).await;
    assert!(alive(vmm.pid().unwrap()));
    // While a start is under way the VM is listed as `starting`. Here it
    // is caught with a VMM that holds its answer until it has been seen.
    host.manager.act("web", Action::Stop).await.unwrap();
    vmm.mode(Mode::Held);
    let start = host.manager.act("web", Action::Start);
    let seen = async {
        host.until("web", |vm| vm.state == State::Starting).await;
        assert_eq!(host.manager.list()[0].state, State::Starting);
        assert_eq!(host.manager.host().memory_given_mib, 256);
        vmm.mode(Mode::Answering);
    };
    let (started, ()) = tokio::join!(start, seen);
    // Once the stand-in answers, the start is done.
    assert_eq!(started.unwrap().state, State::Running);
    drop(vmm);
    host.end().await;
}

// What a manager finds when it starts: a VM whose record says it had a
// process is stopped, with the reason; one caught in the middle of being
// made is made; one caught in the middle of being forgotten is forgotten.
#[tokio::test(flavor = "multi_thread")]
async fn a_manager_takes_up_what_the_last_one_left() {
    let base = scratch("left");
    let paths = Paths {
        state: base.join("s"),
        runtime: base.join("r"),
    };
    let store = Store::open(paths.clone()).unwrap();
    let host_id = store.host_id().unwrap();
    for (name, state) in [
        ("made", State::Created),
        ("making", State::Creating),
        ("starting", State::Starting),
        ("running", State::Running),
        ("paused", State::Paused),
        ("stopping", State::Stopping),
        ("stopped", State::Stopped),
        ("going", State::Deleting),
    ] {
        let spec = VmSpec::new(PathBuf::from("/k"));
        let mut record = Record::new(new_id().unwrap(), name.to_owned(), spec);
        record.state = state;
        store.create(&record).unwrap();
        store.fresh_run(name).unwrap();
    }
    std::fs::create_dir(paths.vms().join("not-a-vm")).unwrap();
    drop(store);

    let manager = Host::open(&paths, std::path::Path::new("/nonexistent"), short());
    let found: Vec<(String, State, Status, String)> = manager
        .list()
        .into_iter()
        .map(|vm| (vm.name, vm.state, vm.status, vm.status_message))
        .collect();
    let was = |name: &str, state: &str| {
        (
            name.to_owned(),
            State::Stopped,
            Status::Error,
            format!("naosd ended while the VM was {state}"),
        )
    };
    let fine = |name: &str, state| (name.to_owned(), state, Status::None, String::new());
    assert_eq!(
        found,
        [
            fine("made", State::Created),
            fine("making", State::Created),
            was("paused", "paused"),
            was("running", "running"),
            was("starting", "starting"),
            fine("stopped", State::Stopped),
            was("stopping", "stopping"),
        ]
    );
    let host = manager.host();
    assert_eq!((host.id, host.vms, host.memory_given_mib), (host_id, 7, 0));
    assert_eq!(host.name, "testhost");
    // What it settled is written, and the runtime files of a VM that has
    // no process are gone.
    let record = std::fs::read_to_string(paths.record("running")).unwrap();
    assert!(record.contains(r#""state": "stopped""#), "{record}");
    assert!(!paths.run("running").exists());
    assert!(!paths.vm("going").exists());
    // What is not a VM is left alone, and its name is not free.
    assert!(paths.vms().join("not-a-vm").is_dir());
    let new = |name: &str| CreateVm {
        name: name.to_owned(),
        spec: VmSpec::new(PathBuf::from("/k")),
    };
    assert_eq!(
        refused(manager.create(new("not-a-vm")).await),
        (
            ErrorCode::NameTaken,
            "there is already a VM called not-a-vm".to_owned()
        )
    );
    assert_eq!(
        refused(manager.create(new("made")).await).0,
        ErrorCode::NameTaken
    );
    // A name that was freed can be taken.
    assert_eq!(
        manager.create(new("going")).await.unwrap().state,
        State::Created
    );
    manager.shutdown().await;
    std::fs::remove_dir_all(&base).unwrap();
}

// What `create` refuses, and what a manager that is ending does with the
// VMs it has: each VMM is stopped, and its VM is recorded as stopped.
#[tokio::test(flavor = "multi_thread")]
async fn create_checks_what_it_is_given_and_ending_stops_every_vmm() {
    let host = Host::new("ending", SLEEPING_VMM, short());
    let create = |name: &str, spec: VmSpec| {
        host.manager.create(CreateVm {
            name: name.to_owned(),
            spec,
        })
    };
    let good = || VmSpec::new(PathBuf::from("/k"));
    for (name, why) in [
        ("", "name: a name cannot be empty"),
        (
            "Web",
            "name: a name is made of lower-case letters, digits and hyphens",
        ),
        (
            "../x",
            "name: a name is made of lower-case letters, digits and hyphens",
        ),
        ("-x", "name: a name starts with a letter or a digit"),
    ] {
        assert_eq!(
            refused(create(name, good()).await),
            (ErrorCode::Invalid, why.to_owned()),
            "{name:?}"
        );
    }
    let relative = VmSpec::new(PathBuf::from("vmlinux"));
    assert_eq!(
        refused(create("a", relative).await),
        (
            ErrorCode::Invalid,
            "spec.kernel: vmlinux is not an absolute path".to_owned()
        )
    );
    let mut with_card = good();
    with_card.network = Some(naos_api::manager::NetworkSpec::default());
    let (code, why) = refused(create("a", with_card).await);
    assert_eq!(code, ErrorCode::Invalid);
    assert!(why.starts_with("spec.network:"), "{why}");
    assert_eq!(host.manager.list(), []);
    assert!(
        std::fs::read_dir(host.paths.vms())
            .unwrap()
            .next()
            .is_none()
    );

    let a = create("a", good()).await.unwrap();
    let b = create("b", good()).await.unwrap();
    assert_ne!(a.id, b.id);
    assert_eq!(refused(create("a", good()).await).0, ErrorCode::NameTaken);
    let names: Vec<String> = host.manager.list().into_iter().map(|vm| vm.name).collect();
    assert_eq!(names, ["a", "b"]);
    for action in [Action::Stop, Action::Pause, Action::Resume, Action::Reboot] {
        assert_eq!(
            refused(host.manager.act("a", action).await),
            (ErrorCode::WrongState, "the VM is created".to_owned())
        );
    }
    assert_eq!(
        refused(host.manager.act("c", Action::Start).await),
        (ErrorCode::NotFound, "there is no VM called c".to_owned())
    );

    let (vmm_a, vmm_b) = (host.stand_in(&a), host.stand_in(&b));
    host.manager.act("a", Action::Start).await.unwrap();
    host.manager.act("b", Action::Start).await.unwrap();
    assert_eq!(host.manager.host().memory_given_mib, 512);
    assert_eq!(
        refused(host.manager.act("a", Action::Delete).await),
        (ErrorCode::WrongState, "the VM is running".to_owned())
    );
    let (pid_a, pid_b) = (vmm_a.pid().unwrap(), vmm_b.pid().unwrap());

    host.manager.shutdown().await;
    assert!(!alive(pid_a) && !alive(pid_b));
    assert_eq!(vmm_a.requests().last(), Some(&Request::Shutdown));
    for name in ["a", "b"] {
        let record = std::fs::read_to_string(host.paths.record(name)).unwrap();
        assert!(record.contains(r#""state": "stopped""#), "{record}");
        assert!(record.contains(r#""status": "none""#), "{record}");
    }
    // The next manager finds two stopped VMs, with nothing wrong.
    let paths = host.paths.clone();
    let vmm = host.vmm.clone();
    drop(host);
    let next = Host::open(&paths, &vmm, short());
    let found: Vec<(State, Status)> = next.list().iter().map(|vm| (vm.state, vm.status)).collect();
    assert_eq!(found, [(State::Stopped, Status::None); 2]);
    next.shutdown().await;
    drop((vmm_a, vmm_b));
    std::fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
}
