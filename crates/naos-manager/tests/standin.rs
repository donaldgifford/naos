//! The manager against a stand-in VMM: what it does when a VMM answers as
//! it should, and when it does not answer, answers as another VM's, dies,
//! or stops telling. None of this needs KVM.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Mode, SLEEPING_VMM, SLOW_TO_END_VMM, STUBBORN_VMM, StandIn, alive, scratch};
use naos_api::manager::{ApiError, CreateVm, ErrorCode, NetworkSpec, Vm, VmSpec};
use naos_api::protocol::{Request, State, Status};
use naos_manager::api::{self, Peer};
use naos_manager::client::{Client, Followed};
use naos_manager::config::{NetworkConfig, NetworkKind};
use naos_manager::manager::Manager;
use naos_manager::net::{self, Network};
use naos_manager::paths::Paths;
use naos_manager::states::Action;
use naos_manager::store::{Record, Store, new_id};
use naos_manager::vm::Limits;
use naos_manager::vmm::PidFile;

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
        reader: Duration::from_secs(10),
    }
}

impl Host {
    async fn new(name: &str, script: &str, limits: Limits) -> Self {
        let base = scratch(name);
        let vmm = base.join("vmm.sh");
        std::fs::write(&vmm, script).unwrap();
        std::fs::set_permissions(&vmm, std::fs::Permissions::from_mode(0o755)).unwrap();
        let paths = Paths {
            state: base.join("s"),
            runtime: base.join("r"),
        };
        let manager = Self::open(&paths, &vmm, limits).await;
        Self {
            manager,
            paths,
            vmm,
        }
    }

    async fn open(paths: &Paths, vmm: &std::path::Path, limits: Limits) -> Manager {
        let none = Err("this naosd has no network".to_owned());
        Self::open_on(paths, vmm, limits, none).await
    }

    /// A manager whose VMs have their cards on `network`.
    async fn open_on(
        paths: &Paths,
        vmm: &std::path::Path,
        limits: Limits,
        network: Result<Network, String>,
    ) -> Manager {
        let store = Store::open(paths.clone()).unwrap();
        Manager::open(
            store,
            vmm.to_owned(),
            "testhost".to_owned(),
            limits,
            network,
        )
        .await
        .unwrap()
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
    let host = Host::new("life", SLEEPING_VMM, short()).await;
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
    // Which process it is, is written where the next manager looks.
    assert_eq!(PidFile::read(&host.paths.vmm_pid("web")), PidFile::of(pid));
    assert!(PidFile::of(pid).is_some());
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
    let host = Host::new("halts", SLEEPING_VMM, short()).await;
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
    let host = Host::new("fails", SLEEPING_VMM, limits).await;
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
    let pid: u32 = std::fs::read_to_string(host.paths.vm("web").join("standin.pid"))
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
    let host = Host::new("dies", script, short()).await;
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
    let host = Host::new("killed", SLEEPING_VMM, short()).await;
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
    let host = Host::new("lost", SLEEPING_VMM, short()).await;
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
    let host = Host::new("quiet", SLEEPING_VMM, limits).await;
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
    let host = Host::new("turns", SLEEPING_VMM, short()).await;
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

// What a manager finds when it starts, when no VMM is left: a VM whose
// record says it had a process is stopped, with the reason; one caught in the middle of being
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

    let manager = Host::open(&paths, std::path::Path::new("/nonexistent"), short()).await;
    let found: Vec<(String, State, Status, String)> = manager
        .list()
        .into_iter()
        .map(|vm| (vm.name, vm.state, vm.status, vm.status_message))
        .collect();
    let was = |name: &str| {
        (
            name.to_owned(),
            State::Stopped,
            Status::Error,
            "the VMM was gone when naosd started".to_owned(),
        )
    };
    let fine = |name: &str, state| (name.to_owned(), state, Status::None, String::new());
    assert_eq!(
        found,
        [
            fine("made", State::Created),
            fine("making", State::Created),
            was("paused"),
            was("running"),
            was("starting"),
            fine("stopped", State::Stopped),
            // It was being stopped, and is.
            fine("stopping", State::Stopped),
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
// VMs it has: nothing. Each VMM goes on, and the next manager finds it.
#[tokio::test(flavor = "multi_thread")]
async fn create_checks_what_it_is_given_and_ending_stops_no_vmm() {
    let host = Host::new("ending", SLEEPING_VMM, short()).await;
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

    // A manager that ends stops no VMM, and asks nothing of one.
    host.manager.shutdown().await;
    assert!(alive(pid_a) && alive(pid_b));
    assert_eq!(vmm_a.requests(), [Request::Watch]);
    for name in ["a", "b"] {
        let record = std::fs::read_to_string(host.paths.record(name)).unwrap();
        assert!(record.contains(r#""state": "running""#), "{record}");
    }
    // The next manager finds both, running, and they are its to stop.
    let paths = host.paths.clone();
    let vmm = host.vmm.clone();
    drop(host);
    let next = Host::open(&paths, &vmm, short()).await;
    let found: Vec<(State, Status)> = next.list().iter().map(|vm| (vm.state, vm.status)).collect();
    assert_eq!(found, [(State::Running, Status::None); 2]);
    // Its answer to the last is not waited for.
    assert_eq!(
        vmm_a.requests_once(3),
        [Request::Watch, Request::Info, Request::Watch]
    );
    let stopped = next.act("a", Action::Stop).await.unwrap();
    assert_eq!(
        (stopped.state, stopped.status),
        (State::Stopped, Status::None)
    );
    assert!(!alive(pid_a) && alive(pid_b));
    next.shutdown().await;
    drop((vmm_a, vmm_b));
    std::fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
}

/// Limits short enough that a test can wait out a rung of the ladder.
fn quick() -> Limits {
    Limits {
        start: Duration::from_secs(10),
        answer: Duration::from_millis(300),
        stop: Duration::from_millis(300),
        reader: Duration::from_secs(10),
    }
}

// The stop ladder. A VMM is asked to end in four ways, each for the one
// that did not end at the way before, and a VMM that obeys none of the
// first three is gone all the same when the stop returns.
#[tokio::test(flavor = "multi_thread")]
async fn a_vmm_is_ended_by_the_first_way_of_asking_that_it_obeys() {
    // `shutdown` on the socket is the first, and the stand-in obeys it in
    // the other tests. Here it says yes and does nothing, and its process
    // takes the first SIGTERM and goes on: the second SIGTERM ends it,
    // after it was given its time twice.
    let host = Host::new("rung3", SLOW_TO_END_VMM, quick()).await;
    let vm = host.create("web").await;
    let vmm = host.stand_in(&vm);
    host.manager.act("web", Action::Start).await.unwrap();
    let signals = host.paths.vm("web").join("signals");
    let pid = vmm.pid().unwrap();
    vmm.mode(Mode::Deaf);
    let began = Instant::now();
    let stopped = host.manager.act("web", Action::Stop).await.unwrap();
    assert_eq!(
        (stopped.state, stopped.status),
        (State::Stopped, Status::None)
    );
    assert!(!alive(pid));
    assert_eq!(vmm.requests().last(), Some(&Request::Shutdown));
    // It ends at the second SIGTERM it is sent, and was sent no third.
    assert_eq!(std::fs::read_to_string(&signals).unwrap(), "term\nterm\n");
    // It was waited for after `shutdown` and after the first SIGTERM.
    assert!(
        began.elapsed() >= Duration::from_millis(600),
        "{:?}",
        began.elapsed()
    );
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    assert!(!host.paths.run("web").exists());
    drop(vmm);
    host.end().await;

    // A VMM whose socket is silent, and that ends at the first SIGTERM:
    // it is not waited for to obey a request it did not take.
    // A rung's time is long here, so that a machine that is busy does
    // not look like a manager that waited.
    let patient = Limits {
        stop: Duration::from_secs(5),
        ..quick()
    };
    let host = Host::new("rung2", SLEEPING_VMM, patient).await;
    let vm = host.create("web").await;
    let vmm = host.stand_in(&vm);
    host.manager.act("web", Action::Start).await.unwrap();
    let pid = vmm.pid().unwrap();
    vmm.mode(Mode::Silent);
    let began = Instant::now();
    host.manager.act("web", Action::Stop).await.unwrap();
    assert!(!alive(pid));
    // The time for an answer, and no rung's time after it.
    assert!(
        began.elapsed() < Duration::from_secs(4),
        "{:?}",
        began.elapsed()
    );
    drop(vmm);
    host.end().await;

    // A VMM that obeys nothing: only the kill ends it.
    let host = Host::new("rung4", STUBBORN_VMM, quick()).await;
    let vm = host.create("web").await;
    let vmm = host.stand_in(&vm);
    host.manager.act("web", Action::Start).await.unwrap();
    let pid = vmm.pid().unwrap();
    vmm.mode(Mode::Silent);
    let began = Instant::now();
    let stopped = host.manager.act("web", Action::Stop).await.unwrap();
    assert_eq!(
        (stopped.state, stopped.status),
        (State::Stopped, Status::None)
    );
    assert!(!alive(pid));
    // The answer's time, and the time of each of the two SIGTERMs.
    assert!(
        began.elapsed() >= Duration::from_millis(900),
        "{:?}",
        began.elapsed()
    );
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    // A VM that took a kill to stop starts again like any other.
    vmm.mode(Mode::Answering);
    let again = host.manager.act("web", Action::Start).await.unwrap();
    assert_eq!(again.state, State::Running);
    drop(vmm);
    host.end().await;
}

// A manager finds the VMMs the last one left. One that answers with the
// VM's id is adopted, in the state it says, and is managed as before. Of
// its process the manager then knows only whether it is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_vmm_that_answers_with_the_vms_id_is_adopted() {
    let host = Host::new("adopt", SLEEPING_VMM, short()).await;
    let vm = host.create("web").await;
    let vmm = host.stand_in(&vm);
    host.manager.act("web", Action::Start).await.unwrap();
    host.manager.act("web", Action::Pause).await.unwrap();
    let pid = vmm.pid().unwrap();
    // One manager has the state at a time: the first ends, and is gone.
    let Host {
        manager,
        paths,
        vmm: script,
    } = host;
    manager.shutdown().await;
    drop(manager);
    assert!(alive(pid));

    let next = Host::open(&paths, &script, short()).await;
    let found = next.get("web").unwrap();
    assert_eq!((found.state, found.status), (State::Paused, Status::None));
    assert_eq!(found.id, vm.id);
    // Its answer to the second is not waited for.
    assert_eq!(
        vmm.requests_once(4)[2..],
        [Request::Info, Request::Watch],
        "it is asked who it is, and then to tell"
    );
    // It is managed as before, and is told of what the VMM does.
    let resumed = next.act("web", Action::Resume).await.unwrap();
    assert_eq!(resumed.state, State::Running);
    vmm.tell(State::Paused, None);
    let end = Instant::now() + Duration::from_secs(20);
    while next.get("web").unwrap().state != State::Paused {
        assert!(Instant::now() < end, "the adopted VMM is not heard");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // A process that is not the manager's child ends: it is gone, and
    // how is not known.
    vmm.kill_process();
    while next.get("web").unwrap().state != State::Stopped {
        assert!(Instant::now() < end, "the adopted VMM's end is not seen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let gone = next.get("web").unwrap();
    assert_eq!(
        (gone.status, gone.status_message.as_str()),
        (Status::Error, "the VMM is gone")
    );
    assert!(!paths.run("web").exists());

    // A VMM whose guest halted while no manager was there: its VM is
    // stopped, with what the VMM says was wrong, and the VMM is ended.
    vmm.tell(State::Running, None);
    next.act("web", Action::Start).await.unwrap();
    let pid = vmm.pid().unwrap();
    next.shutdown().await;
    drop(next);
    vmm.tell(State::Stopped, Some("the VM failed: a vCPU thread ended"));
    let last = Host::open(&paths, &script, short()).await;
    let halted = last.get("web").unwrap();
    assert_eq!(
        (halted.state, halted.status),
        (State::Stopped, Status::Error)
    );
    assert_eq!(halted.status_message, "the VM failed: a vCPU thread ended");
    assert_eq!(vmm.requests().last(), Some(&Request::Shutdown));
    assert!(!alive(pid));
    last.shutdown().await;
    drop(vmm);
    std::fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
}

/// A state and a runtime directory in which one VM, `web`, is recorded as
/// `state`, as a manager that was killed leaves them.
fn left_behind(name: &str, state: State) -> (Paths, Record) {
    let base = scratch(name);
    let paths = Paths {
        state: base.join("s"),
        runtime: base.join("r"),
    };
    let store = Store::open(paths.clone()).unwrap();
    let spec = VmSpec::new(PathBuf::from("/k"));
    let mut record = Record::new(new_id().unwrap(), "web".to_owned(), spec);
    record.state = state;
    store.create(&record).unwrap();
    store.fresh_run("web").unwrap();
    (paths, record)
}

// What answers on a VM's socket with another id is not that VM's VMM. It
// is left alone: nothing is asked of it but who it is, and nothing of it
// is removed.
#[tokio::test(flavor = "multi_thread")]
async fn a_vmm_that_answers_with_another_id_is_left_alone() {
    let (paths, _) = left_behind("another", State::Running);
    let socket = paths.vmm_socket("web");
    let other = StandIn::at(&socket, "another-vms-id", &paths.vm("web"));
    let end = Instant::now() + Duration::from_secs(20);
    while !socket.exists() {
        assert!(Instant::now() < end, "the stand-in never listened");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    let manager = Host::open(&paths, std::path::Path::new("/nonexistent"), short()).await;
    let vm = manager.get("web").unwrap();
    assert_eq!((vm.state, vm.status), (State::Stopped, Status::Error));
    assert_eq!(
        vm.status_message,
        "what answers on the VM's socket is not this VM's VMM"
    );
    assert_eq!(other.requests(), [Request::Info]);
    assert!(socket.exists());
    manager.shutdown().await;
    drop(other);
    std::fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
}

/// A process that sleeps, started as a VMM is, with the arguments of the
/// VMM of the VM `id`. It is not a VMM: it makes no socket.
fn sleeper(paths: &Paths, id: &str) -> std::process::Child {
    let script = paths.state.parent().unwrap().join("sleeper.sh");
    // Not `exec`: the arguments are how it is found.
    std::fs::write(&script, "#!/bin/sh\nwhile :; do sleep 1; done\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::process::Command::new(&script)
        .args(["--reusable", "--id", id, "--config", "definition.json"])
        .arg("--api-socket")
        .arg(paths.vmm_socket("web"))
        // What it starts outlives it by a moment, and holds none of the
        // test's own output.
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

// A VMM that does not answer, and whose process is running: it is
// reported, the VM is as its record says, and a stop still ends it. The
// process is found by its pid file, and without one by what it was
// started with.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_vmm_is_reported_and_can_still_be_stopped() {
    for (name, pid_file, was) in [
        ("silent", true, State::Paused),
        ("unwritten", false, State::Starting),
    ] {
        let (paths, record) = left_behind(name, was);
        let mut process = sleeper(&paths, &record.id);
        if pid_file {
            let named = PidFile::of(process.id()).unwrap();
            named.write(&paths.vmm_pid("web")).unwrap();
            assert_eq!(PidFile::read(&paths.vmm_pid("web")), Some(named));
        }

        let began = Instant::now();
        let manager = Host::open(&paths, std::path::Path::new("/nonexistent"), quick()).await;
        // It was given its time to answer.
        assert!(began.elapsed() >= Duration::from_millis(300), "{name}");
        let vm = manager.get("web").unwrap();
        let state = if was == State::Paused {
            State::Paused
        } else {
            State::Running
        };
        assert_eq!((vm.state, vm.status), (state, Status::Error), "{name}");
        assert_eq!(vm.status_message, "the VMM is not answering", "{name}");
        assert!(alive(process.id()), "{name}");

        // Nothing can be asked of it.
        let (code, _) = refused(manager.act("web", Action::Reboot).await);
        assert_eq!(code, ErrorCode::Failed, "{name}");
        // But it can be stopped: there is no socket to ask on, so it is
        // signalled.
        let stopped = manager.act("web", Action::Stop).await.unwrap();
        assert_eq!(
            (stopped.state, stopped.status),
            (State::Stopped, Status::None)
        );
        let ended = process.wait().unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&ended),
            Some(libc::SIGTERM),
            "{name}"
        );
        assert!(!paths.run("web").exists(), "{name}");
        manager.shutdown().await;
        std::fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
    }
}

// A pid file is believed only if the process it names was started when
// it says. A number that now belongs to another process is not the VMM.
#[tokio::test(flavor = "multi_thread")]
async fn a_pid_that_is_now_another_process_is_not_the_vmm() {
    let (paths, _) = left_behind("reused", State::Running);
    // This process, as if it had been started at another time.
    let mut named = PidFile::of(std::process::id()).unwrap();
    assert!(named.alive());
    named.started += 1;
    assert!(!named.alive());
    named.write(&paths.vmm_pid("web")).unwrap();

    let began = Instant::now();
    let manager = Host::open(&paths, std::path::Path::new("/nonexistent"), quick()).await;
    // Nothing was waited for: there is no process to wait for.
    assert!(began.elapsed() < Duration::from_millis(250));
    let vm = manager.get("web").unwrap();
    assert_eq!((vm.state, vm.status), (State::Stopped, Status::Error));
    assert_eq!(vm.status_message, "the VMM was gone when naosd started");
    assert!(!paths.run("web").exists());
    manager.shutdown().await;
    std::fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
}

// A VMM that speaks a protocol this manager does not know is adopted, so
// that its VM is shown and can be stopped, and is asked for nothing else:
// not to tell of its changes, and not to pause, resume or reboot.
#[tokio::test(flavor = "multi_thread")]
async fn a_vmm_of_another_protocol_is_adopted_only_to_be_stopped() {
    let host = Host::new("protocol", SLEEPING_VMM, short()).await;
    let vm = host.create("web").await;
    let vmm = host.stand_in(&vm);
    host.manager.act("web", Action::Start).await.unwrap();
    let pid = vmm.pid().unwrap();
    let Host {
        manager,
        paths,
        vmm: script,
    } = host;
    manager.shutdown().await;
    drop(manager);
    vmm.speaks(naos_api::protocol::VERSION + 1);

    let next = Host::open(&paths, &script, short()).await;
    let found = next.get("web").unwrap();
    assert_eq!((found.state, found.status), (State::Running, Status::Error));
    assert_eq!(
        found.status_message,
        format!(
            "the VMM speaks protocol {}, which this naosd does not: \
             the VM can be stopped, and nothing else",
            naos_api::protocol::VERSION + 1
        )
    );
    assert_eq!(vmm.requests(), [Request::Watch, Request::Info]);
    for action in [Action::Pause, Action::Reboot] {
        let (code, why) = refused(next.act("web", action).await);
        assert_eq!(code, ErrorCode::WrongState);
        assert_eq!(
            why,
            "the VM's VMM speaks a protocol this naosd does not, and can only be stopped"
        );
    }
    assert_eq!(vmm.requests(), [Request::Watch, Request::Info]);
    let stopped = next.act("web", Action::Stop).await.unwrap();
    assert_eq!(
        (stopped.state, stopped.status),
        (State::Stopped, Status::None)
    );
    assert!(!alive(pid));
    next.shutdown().await;
    drop(vmm);
    std::fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
}

/// The network of the bridge `naos-none0`, which no host has.
fn network(subnet: &str, gateway: &str) -> Network {
    let network = Network::new(&NetworkConfig {
        kind: NetworkKind::Bridge,
        bridge: "naos-none0".to_owned(),
        subnet: subnet.parse().unwrap(),
        gateway: gateway.parse().unwrap(),
    });
    network.unwrap()
}

fn with_card(mac: Option<&str>) -> VmSpec {
    let mut spec = VmSpec::new(PathBuf::from("/k"));
    spec.network = Some(NetworkSpec {
        mac: mac.map(|mac| mac.parse().unwrap()),
    });
    spec
}

fn address(vm: &Vm) -> String {
    vm.address.expect("the VM has an address").to_string()
}

// An address is the lowest that is free, is given to one VM, and is the
// VM's until it is deleted. Then it is the next VM's. What is free is
// what no record has, so the next manager gives the same answers.
#[tokio::test]
async fn an_address_is_a_vms_from_create_to_rm() {
    let Host {
        manager,
        paths,
        vmm,
    } = Host::new("addresses", SLEEPING_VMM, short()).await;
    drop(manager);
    // Six addresses a machine can have, and one is the gateway's.
    let small = || Ok(network("10.0.16.0/29", "10.0.16.1"));
    let manager = Host::open_on(&paths, &vmm, short(), small()).await;
    let create = |name: &str, spec: VmSpec| {
        manager.create(CreateVm {
            name: name.to_owned(),
            spec,
        })
    };

    // Five at once: each has one, and no two the same.
    let made = tokio::join!(
        create("a", with_card(None)),
        create("b", with_card(None)),
        create("c", with_card(None)),
        create("d", with_card(None)),
        create("e", with_card(None)),
    );
    let made = [made.0, made.1, made.2, made.3, made.4].map(Result::unwrap);
    let mut given: Vec<String> = made.iter().map(address).collect();
    given.sort();
    assert_eq!(
        given,
        [2, 3, 4, 5, 6].map(|host| format!("10.0.16.{host}/29"))
    );
    for vm in &made {
        // The MAC is made from the id, and the record has all of it.
        assert_eq!(vm.mac, Some(net::mac_for(&vm.id)));
        let record: Record =
            serde_json::from_slice(&std::fs::read(paths.record(&vm.name)).unwrap()).unwrap();
        let card = record.network.expect("the record has the card");
        assert_eq!((Some(card.address), Some(card.mac)), (vm.address, vm.mac));
        let host = card.address.address().octets()[3];
        assert_eq!(card.tap, format!("naos-{host}"));
        assert_eq!(manager.get(&vm.name).unwrap(), *vm);
    }

    // None is left, and a VM that was refused one is not made.
    assert_eq!(
        refused(create("f", with_card(None)).await),
        (
            ErrorCode::Failed,
            "no address is left on the network 10.0.16.0/29".to_owned()
        )
    );
    assert_eq!(manager.list().len(), 5);
    assert!(!paths.vm("f").exists());
    // A VM with no card needs none.
    let plain = create("plain", VmSpec::new(PathBuf::from("/k")))
        .await
        .unwrap();
    assert_eq!((plain.address, plain.mac), (None, None));

    // One is given back, and is the one given next, with the MAC that
    // was asked for.
    let back = made
        .iter()
        .find(|vm| address(vm) == "10.0.16.4/29")
        .unwrap();
    manager.act(&back.name, Action::Delete).await.unwrap();
    let next = create("next", with_card(Some("02:00:00:12:34:56")))
        .await
        .unwrap();
    assert_eq!(address(&next), "10.0.16.4/29");
    assert_eq!(next.mac.unwrap().to_string(), "02:00:00:12:34:56");

    // The next manager has what the records have, and gives what they
    // leave free.
    let before = manager.list();
    let lowest = before
        .iter()
        .find(|vm| vm.address.is_some_and(|a| a.to_string() == "10.0.16.2/29"))
        .unwrap()
        .name
        .clone();
    manager.shutdown().await;
    drop(manager);
    let manager = Host::open_on(&paths, &vmm, short(), small()).await;
    assert_eq!(manager.list(), before);
    manager.act(&lowest, Action::Delete).await.unwrap();
    let again = manager
        .create(CreateVm {
            name: "again".to_owned(),
            spec: with_card(None),
        })
        .await
        .unwrap();
    assert_eq!(address(&again), "10.0.16.2/29");
    let full = manager
        .create(CreateVm {
            name: "full".to_owned(),
            spec: with_card(None),
        })
        .await;
    assert_eq!(refused(full).0, ErrorCode::Failed);

    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(paths.state.parent().unwrap());
}

// A start that cannot make the VM's tap fails with the reason, and leaves
// no VMM, no tap, and the VM as it was. Here the tap cannot be made
// because the bridge is not there, or because the test may not make one.
#[tokio::test]
async fn a_start_that_cannot_make_the_tap_fails_and_leaves_nothing() {
    let Host {
        manager,
        paths,
        vmm,
    } = Host::new("no-tap", SLEEPING_VMM, short()).await;
    drop(manager);
    let wide = || Ok(network("10.0.16.0/24", "10.0.16.1"));
    let manager = Host::open_on(&paths, &vmm, short(), wide()).await;
    let web = manager
        .create(CreateVm {
            name: "web".to_owned(),
            spec: with_card(None),
        })
        .await
        .unwrap();
    assert_eq!(address(&web), "10.0.16.2/24");

    let (code, why) = refused(manager.act("web", Action::Start).await);
    assert_eq!(code, ErrorCode::Failed);
    assert!(why.starts_with("Failed to make the tap naos-2: "), "{why}");
    let after = manager.get("web").unwrap();
    assert_eq!((after.state, after.status), (State::Created, Status::Error));
    assert_eq!(after.status_message, why);
    assert!(!paths.run("web").exists());
    assert!(!paths.vm("web").join("vmm.args").exists());
    assert!(!net::interface_exists("naos-2"));
    manager.shutdown().await;
    drop(manager);

    // A manager with no network has nowhere to put the card.
    let manager = Host::open(&paths, &vmm, short()).await;
    let (_, why) = refused(manager.act("web", Action::Start).await);
    assert_eq!(
        why,
        "the VM has a network card, and this naosd has no network"
    );
    manager.shutdown().await;
    drop(manager);

    // And one whose network is another does not give the VM an address
    // that is not on it.
    let other = Ok(network("10.0.17.0/24", "10.0.17.1"));
    let manager = Host::open_on(&paths, &vmm, short(), other).await;
    let (_, why) = refused(manager.act("web", Action::Start).await);
    assert_eq!(
        why,
        "the VM's address 10.0.16.2/24 is not one of the network 10.0.17.0/24, which has \
         changed since the VM was created"
    );
    assert_eq!(address(&manager.get("web").unwrap()), "10.0.16.2/24");
    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(paths.state.parent().unwrap());
}

/// The API of a manager, served on a socket of its own, and a client of
/// it. The serving ends with the test's runtime.
fn served(paths: &Paths, manager: Manager) -> (Arc<Manager>, Client) {
    let manager = Arc::new(manager);
    let socket = paths.state.parent().unwrap().join("api.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let app = api::router(Arc::clone(&manager));
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<Peer>())
            .await
            .unwrap();
    });
    (manager, Client::new(&socket))
}

/// Read what is followed until it holds `wanted`, and return all of it.
async fn until_sent(followed: &mut Followed, mut had: String, wanted: &str) -> String {
    while !had.contains(wanted) {
        let piece = tokio::time::timeout(Duration::from_secs(10), followed.next())
            .await
            .unwrap_or_else(|_| panic!("{wanted:?} was never sent; this was: {had:?}"))
            .unwrap()
            .unwrap_or_else(|| panic!("it ended before {wanted:?}; this was: {had:?}"));
        had.push_str(&String::from_utf8_lossy(&piece));
    }
    had
}

/// Read what is followed to its end, and return how much there was.
async fn to_the_end(followed: &mut Followed) -> usize {
    let mut length = 0;
    loop {
        let piece = tokio::time::timeout(Duration::from_secs(10), followed.next())
            .await
            .expect("it did not end")
            .unwrap();
        match piece {
            Some(piece) => length += piece.len(),
            None => return length,
        }
    }
}

fn append(path: &std::path::Path, text: &str) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

/// How many files this process has open on `path`.
fn open_on(path: &std::path::Path) -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| target == path)
        .count()
}

/// The whole of an answer that ends.
async fn whole(client: &Client, path: &str) -> String {
    let (status, body) = client.send(hyper::Method::GET, path, None).await.unwrap();
    assert_eq!(status, 200, "{path}");
    String::from_utf8(body).unwrap()
}

// A console is the file a guest's output goes to. It is read whole, and
// followed: what is added is sent as it is added, to a follower that was
// there before the file was, until the follower goes or the VM is
// deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_console_is_read_whole_and_followed() {
    let Host {
        manager,
        paths,
        vmm: _,
    } = Host::new("console", SLEEPING_VMM, short()).await;
    let (manager, client) = served(&paths, manager);
    let spec = || VmSpec::new(PathBuf::from("/k"));
    for name in ["web", "late"] {
        let new = CreateVm {
            name: name.to_owned(),
            spec: spec(),
        };
        manager.create(new).await.unwrap();
    }
    let console = paths.console("web");

    // A VM that was never started has printed nothing.
    assert_eq!(whole(&client, "/v1/vms/web/console").await, "");
    append(&console, "one\n");
    assert_eq!(whole(&client, "/v1/vms/web/console").await, "one\n");
    assert_eq!(
        whole(&client, "/v1/vms/web/console?follow=false").await,
        "one\n"
    );
    // What is not a VM, and what is not a query.
    let (status, body) = client
        .send(hyper::Method::GET, "/v1/vms/none/console", None)
        .await
        .unwrap();
    let refused: ApiError = serde_json::from_slice(&body).unwrap();
    assert_eq!((status, refused.code), (404, ErrorCode::NotFound));
    let why = client
        .follow("/v1/vms/web/console?follow=yes")
        .await
        .unwrap_err();
    assert_eq!(
        why.to_string(),
        "the query \"follow=yes\" is not follow=true or follow=false"
    );

    // Followed: what is there, and then what is added.
    let mut followed = client
        .follow("/v1/vms/web/console?follow=true")
        .await
        .unwrap();
    let had = until_sent(&mut followed, String::new(), "one\n").await;
    assert_eq!(had, "one\n");
    append(&console, "two\n");
    let had = until_sent(&mut followed, had, "two\n").await;
    append(&console, "three\n");
    assert_eq!(
        until_sent(&mut followed, had, "three\n").await,
        "one\ntwo\nthree\n"
    );
    // What ends meanwhile is not the follower's end.
    assert_eq!(
        whole(&client, "/v1/vms/web/console").await,
        "one\ntwo\nthree\n"
    );

    // A follower that was there before the console was.
    let mut early = client
        .follow("/v1/vms/late/console?follow=true")
        .await
        .unwrap();
    let nothing = tokio::time::timeout(Duration::from_millis(200), early.next()).await;
    assert!(nothing.is_err(), "{nothing:?}");
    append(&paths.console("late"), "first\n");
    assert_eq!(
        until_sent(&mut early, String::new(), "first\n").await,
        "first\n"
    );

    // A follower that goes away is no longer fed: the manager closes the
    // file it was reading.
    assert_eq!(open_on(&console), 1);
    drop(followed);
    let end = Instant::now() + Duration::from_secs(10);
    while open_on(&console) > 0 {
        assert!(Instant::now() < end, "a follower that left is still fed");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // A VM that is deleted has printed its last.
    manager.act("late", Action::Delete).await.unwrap();
    assert_eq!(to_the_end(&mut early).await, 0);

    // And a manager that ends says so to whoever follows.
    let mut last = client
        .follow("/v1/vms/web/console?follow=true")
        .await
        .unwrap();
    until_sent(&mut last, String::new(), "three\n").await;
    manager.end_following();
    assert_eq!(to_the_end(&mut last).await, 0);
    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(paths.state.parent().unwrap());
}

/// The events in `text`, each as the name, the state and the status of
/// the VM it tells of, and what follows the last whole one.
fn events_in(text: &str) -> (Vec<(String, State, Status)>, &str) {
    let mut events = Vec::new();
    let mut rest = text;
    while let Some((event, after)) = rest.split_once("\n\n") {
        let data = event
            .strip_prefix("event: vm\ndata: ")
            .unwrap_or_else(|| panic!("not an event: {event:?}"));
        let vm: Vm = serde_json::from_str(data).unwrap();
        events.push((vm.name, vm.state, vm.status));
        rest = after;
    }
    (events, rest)
}

/// Read events until there are `count`.
async fn next_events(followed: &mut Followed, count: usize) -> Vec<(String, State, Status)> {
    let mut text = String::new();
    loop {
        let (events, _) = events_in(&text);
        if events.len() >= count {
            return events;
        }
        let piece = tokio::time::timeout(Duration::from_secs(10), followed.next())
            .await
            .unwrap_or_else(|_| panic!("{count} events never came; these did: {events:?}"))
            .unwrap()
            .expect("the events ended");
        text.push_str(&String::from_utf8_lossy(&piece));
    }
}

// Every change of a VM's state or status is an event, in the order the
// changes were made, whichever VM they are of. A client is told of
// nothing that happened before it connected.
#[tokio::test(flavor = "multi_thread")]
async fn events_come_in_order_for_two_vms_and_with_no_history() {
    let host = Host::new("events", SLEEPING_VMM, short()).await;
    // Before anyone listens.
    let a = host.create("a").await;
    let vmm_a = host.stand_in(&a);
    let Host {
        manager,
        paths,
        vmm: _,
    } = host;
    let (manager, client) = served(&paths, manager);
    let mut events = client.follow("/v1/events").await.unwrap();

    manager.act("a", Action::Start).await.unwrap();
    let new = CreateVm {
        name: "b".to_owned(),
        spec: VmSpec::new(PathBuf::from("/k")),
    };
    let b = manager.create(new).await.unwrap();
    let vmm_b = StandIn::at(&paths.vmm_socket("b"), &b.id, &paths.vm("b"));
    manager.act("b", Action::Start).await.unwrap();
    manager.act("a", Action::Pause).await.unwrap();
    manager.act("b", Action::Stop).await.unwrap();
    manager.act("a", Action::Resume).await.unwrap();
    manager.act("b", Action::Delete).await.unwrap();
    // What a VMM does by itself is a change too.
    vmm_a.tell(State::Paused, None);

    let none = Status::None;
    let of = |name: &str, state: State, status: Status| (name.to_owned(), state, status);
    assert_eq!(
        next_events(&mut events, 12).await,
        [
            of("a", State::Starting, none),
            of("a", State::Running, none),
            of("b", State::Created, none),
            of("b", State::Starting, none),
            of("b", State::Running, none),
            of("a", State::Paused, none),
            of("b", State::Stopping, none),
            of("b", State::Stopped, none),
            of("a", State::Running, none),
            of("b", State::Deleting, none),
            of("b", State::Deleted, none),
            of("a", State::Paused, none),
        ]
    );
    // And so is its end. Not before the manager has heard the last: a
    // VMM that ends at once after it speaks may be found ended first.
    vmm_a.kill_process();
    assert_eq!(
        next_events(&mut events, 1).await,
        [of("a", State::Stopped, Status::Error)]
    );

    // A second client hears what happens from now on, and the first
    // hears it too.
    let mut second = client.follow("/v1/events").await.unwrap();
    manager.act("a", Action::Delete).await.unwrap();
    let last = [
        of("a", State::Deleting, Status::Error),
        of("a", State::Deleted, none),
    ];
    assert_eq!(next_events(&mut second, 2).await, last);
    assert_eq!(next_events(&mut events, 2).await, last);

    manager.end_following();
    assert_eq!(to_the_end(&mut events).await, 0);
    drop((vmm_a, vmm_b));
    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(paths.state.parent().unwrap());
}

// A client that follows and does not read is dropped: it is sent no
// more, and its connection is ended. One that reads beside it misses
// nothing, and nothing the manager does waits for either.
#[tokio::test(flavor = "multi_thread")]
async fn a_follower_that_does_not_read_is_dropped() {
    let limits = Limits {
        reader: Duration::from_millis(300),
        ..short()
    };
    let host = Host::new("slow", SLEEPING_VMM, limits).await;
    // A VM that is long to tell of, so that a few events are more than a
    // connection holds for a client that takes none.
    let mut spec = VmSpec::new(PathBuf::from("/k"));
    spec.cmdline = Some("x".repeat(64 * 1024));
    let new = CreateVm {
        name: "web".to_owned(),
        spec,
    };
    let web = host.manager.create(new).await.unwrap();
    let vmm = host.stand_in(&web);
    host.manager.act("web", Action::Start).await.unwrap();
    let Host {
        manager,
        paths,
        vmm: _,
    } = host;
    let (manager, client) = served(&paths, manager);

    // The console first: more of it than a connection holds.
    let console = paths.console("web");
    let line = "a line of a console that is long enough to be worth sending\n";
    let much = line.repeat(8 * 1024 * 1024 / line.len());
    append(&console, &much);
    let mut idle = client
        .follow("/v1/vms/web/console?follow=true")
        .await
        .unwrap();
    let mut reading = client
        .follow("/v1/vms/web/console?follow=true")
        .await
        .unwrap();
    // One reads all of it. The other reads nothing for longer than it
    // is waited for.
    let mut had = 0;
    while had < much.len() {
        had += reading.next().await.unwrap().expect("it ended").len();
    }
    assert_eq!(had, much.len());
    tokio::time::sleep(Duration::from_millis(900)).await;
    // What it is sent ends, short of what there was, and the file it was
    // fed from is closed. The one that read goes on being fed.
    let got = to_the_end(&mut idle).await;
    assert!(
        got < much.len(),
        "all {got} bytes were sent to a client that read none"
    );
    append(&console, "more\n");
    until_sent(&mut reading, String::new(), "more\n").await;
    assert_eq!(open_on(&console), 1);

    // The events: a client that takes none, and one that takes all.
    let mut idle = client.follow("/v1/events").await.unwrap();
    let mut reading = client.follow("/v1/events").await.unwrap();
    let changes = 60;
    let read = tokio::spawn(async move { next_events(&mut reading, changes).await.len() });
    let began = Instant::now();
    for _ in 0..changes / 2 {
        manager.act("web", Action::Pause).await.unwrap();
        manager.act("web", Action::Resume).await.unwrap();
    }
    // Nothing waited for the one that does not read.
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(read.await.unwrap(), changes);
    tokio::time::sleep(Duration::from_millis(900)).await;
    let mut text = String::new();
    while let Some(piece) = tokio::time::timeout(Duration::from_secs(10), idle.next())
        .await
        .expect("a client that read nothing was never dropped")
        .unwrap()
    {
        text.push_str(&String::from_utf8_lossy(&piece));
    }
    let (sent, _) = events_in(&text);
    assert!(sent.len() < changes, "all {} events were sent", sent.len());

    drop(vmm);
    manager.end_following();
    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(paths.state.parent().unwrap());
}
