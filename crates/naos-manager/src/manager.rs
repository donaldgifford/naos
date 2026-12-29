//! The manager: every VM on the host, by name.
//!
//! A VM is a task ([`crate::vm`]). This is the list of them, and what is
//! asked of the host as a whole. The list is behind a lock that is never
//! held while anything is waited for: what it holds for each VM is a way
//! to send to its task and the last thing the task published.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};
use naos_api::manager::{ApiError, CreateVm, ErrorCode, Host, Vm, check_name};
use naos_api::protocol::State;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::net::Network;
use crate::states::{self, Action};
use crate::store::{Record, Store, new_id};
use crate::vm::{Answer, Call, Limits, Shared, Task};

/// One VM in the list.
struct Entry {
    calls: mpsc::Sender<Call>,
    published: watch::Receiver<Vm>,
    task: JoinHandle<()>,
}

type Vms = Arc<Mutex<BTreeMap<String, Entry>>>;

/// The ends of a new task's two channels that the task does not keep.
type Ends = (
    mpsc::Sender<Call>,
    mpsc::Receiver<Call>,
    watch::Receiver<Vm>,
);

/// Every VM on the host.
pub struct Manager {
    shared: Arc<Shared>,
    host_id: String,
    vms: Vms,
    /// Whether the manager is ending, for whoever follows something.
    ending: watch::Sender<bool>,
}

/// How many changes wait for the slowest follower of the events. One
/// that is further behind than this has missed some, and is dropped.
const EVENTS_KEPT: usize = 256;

impl std::fmt::Debug for Manager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Manager")
            .field("shared", &self.shared)
            .field("host_id", &self.host_id)
            .finish_non_exhaustive()
    }
}

fn refusal(code: ErrorCode, message: impl Into<String>) -> ApiError {
    ApiError {
        code,
        message: message.into(),
    }
}

fn no_such_vm(name: &str) -> ApiError {
    refusal(ErrorCode::NotFound, format!("there is no VM called {name}"))
}

fn locked(vms: &Vms) -> MutexGuard<'_, BTreeMap<String, Entry>> {
    // Nothing panics with the lock held.
    vms.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Manager {
    /// Take up the VMs in `store`, and start a task for each. `vmm` is the
    /// binary a VM is run with, `host` this host's name, `limits` how
    /// long a VMM is waited for, and `network` what a VM's card is on, or
    /// why no VM can have a card.
    ///
    /// The addresses that are taken are the ones the records have: nothing
    /// else says which are free.
    ///
    /// A VM whose record says it had a process has its VMM looked for
    /// ([`crate::adopt`]): the last manager ended, and its VMMs did not.
    /// Every VM is settled before this returns, so that nothing is asked
    /// of a VM that is still being found. What could not be read is said
    /// on the manager's own output and left alone.
    ///
    /// # Errors
    ///
    /// The state directory cannot be read.
    pub async fn open(
        store: Store,
        vmm: PathBuf,
        host: String,
        limits: Limits,
        network: Result<Network, String>,
    ) -> Result<Self> {
        let host_id = store.host_id()?;
        let loaded = store.load()?;
        for problem in &loaded.problems {
            eprintln!("naosd: left alone: {problem}");
        }
        let manager = Self {
            shared: Arc::new(Shared {
                store: Arc::new(store),
                host,
                vmm,
                limits,
                network,
                events: broadcast::channel(EVENTS_KEPT).0,
            }),
            host_id,
            vms: Vms::default(),
            ending: watch::channel(false).0,
        };
        // Each VM is looked for by itself: one silent VMM does not keep
        // the others waiting behind it.
        let mut settling = JoinSet::new();
        for mut record in loaded.records {
            match record.state {
                // It was never told to anyone as made.
                State::Creating => {
                    record.state = State::Created;
                    manager.shared.store.write_record(&record)?;
                }
                // It was being forgotten, and now is.
                State::Deleting | State::Deleted | State::Empty => {
                    manager.shared.store.remove(&record.name)?;
                    continue;
                }
                _ => {}
            }
            let (mut task, ends) = manager.task(record);
            settling.spawn(async move {
                task.take_up().await;
                (task, ends)
            });
        }
        while let Some(settled) = settling.join_next().await {
            let (task, ends) = settled.context("Finding a VM's VMM was cut off")?;
            manager.insert(task, ends, None);
        }
        Ok(manager)
    }

    /// A task for `record`, and the two ends the list keeps.
    fn task(&self, record: Record) -> (Task, Ends) {
        // One call waits at a time for each client that asks, so the
        // channel needs no room: a full one is a client waiting its turn.
        let (calls, receiver) = mpsc::channel(1);
        let (sender, published) = watch::channel(record.vm(&self.shared.host));
        let task = Task::new(record, Arc::clone(&self.shared), sender);
        (task, (calls, receiver, published))
    }

    /// Put a VM in the list and start its task. With `created`, the task
    /// first makes the VM, and says there how that went. The task takes
    /// its own VM out of the list when it ends.
    ///
    /// The caller holds no lock, or passes the one it holds.
    fn insert(
        &self,
        mut task: Task,
        (calls, receiver, published): Ends,
        created: Option<(oneshot::Sender<Answer>, &mut BTreeMap<String, Entry>)>,
    ) {
        let name = published.borrow().name.clone();
        let vms = Arc::clone(&self.vms);
        let (reply, list) = match created {
            Some((reply, list)) => (Some(reply), Some(list)),
            None => (None, None),
        };
        let own = name.clone();
        let handle = tokio::spawn(async move {
            let made = match reply {
                Some(reply) => {
                    let answer = task.create().await;
                    let made = answer.is_ok();
                    let _ = reply.send(answer);
                    made
                }
                None => true,
            };
            if made {
                task.run(receiver).await;
            }
            locked(&vms).remove(&own);
        });
        let entry = Entry {
            calls,
            published,
            task: handle,
        };
        match list {
            Some(list) => list.insert(name, entry),
            None => locked(&self.vms).insert(name, entry),
        };
    }

    /// Record a new VM.
    ///
    /// # Errors
    ///
    /// The name or the spec is not valid, a VM has the name, or the VM's
    /// directory cannot be made.
    pub async fn create(&self, new: CreateVm) -> Answer {
        let CreateVm { name, spec } = new;
        check_name(&name).map_err(|why| refusal(ErrorCode::Invalid, format!("name: {why}")))?;
        spec.validate()
            .map_err(|why| refusal(ErrorCode::Invalid, format!("spec.{why}")))?;
        // A card is asked for of a manager that has a network to put it
        // on, and can make its tap.
        let network = match &spec.network {
            Some(asked) => {
                let network =
                    self.shared.network.as_ref().map_err(|why| {
                        refusal(ErrorCode::Invalid, format!("spec.network: {why}"))
                    })?;
                Some((network, asked.mac))
            }
            None => None,
        };
        let id = new_id().map_err(|error| refusal(ErrorCode::Failed, format!("{error:#}")))?;
        let (reply, answer) = oneshot::channel();
        {
            let mut vms = locked(&self.vms);
            let taken = || {
                refusal(
                    ErrorCode::NameTaken,
                    format!("there is already a VM called {name}"),
                )
            };
            if vms.contains_key(&name) {
                return Err(taken());
            }
            // A directory that was left alone at startup has the name too.
            if self.shared.store.paths().vm(&name).exists() {
                return Err(taken());
            }
            let mut record = Record::new(id, name.clone(), spec);
            if let Some((network, mac)) = network {
                // Under the lock, and from the list itself: every VM that
                // has an address is in it, and this one is before the
                // lock is let go. So no address is given twice.
                let used = vms
                    .values()
                    .map(|entry| entry.published.borrow())
                    .filter(|vm| listed(vm))
                    .filter_map(|vm| Some(vm.address?.address()))
                    .collect();
                let card = network.assign(&record.id, mac, &used).ok_or_else(|| {
                    refusal(
                        ErrorCode::Failed,
                        format!("no address is left on the network {}", network.subnet()),
                    )
                })?;
                record.network = Some(card);
            }
            let (task, parts) = self.task(record);
            self.insert(task, parts, Some((reply, &mut vms)));
        }
        answer
            .await
            .unwrap_or_else(|_| Err(refusal(ErrorCode::Failed, "the VM's task ended")))
    }

    /// Every VM, in the order of their names.
    #[must_use]
    pub fn list(&self) -> Vec<Vm> {
        locked(&self.vms)
            .values()
            .map(|entry| entry.published.borrow().clone())
            .filter(listed)
            .collect()
    }

    /// The VM called `name`.
    ///
    /// # Errors
    ///
    /// There is none.
    pub fn get(&self, name: &str) -> Answer {
        locked(&self.vms)
            .get(name)
            .map(|entry| entry.published.borrow().clone())
            .filter(listed)
            .ok_or_else(|| no_such_vm(name))
    }

    /// Ask something of the VM called `name`, and wait until it is done.
    ///
    /// # Errors
    ///
    /// There is no such VM, its state does not allow it, or it failed.
    pub async fn act(&self, name: &str, action: Action) -> Answer {
        let calls = locked(&self.vms)
            .get(name)
            .map(|entry| entry.calls.clone())
            .ok_or_else(|| no_such_vm(name))?;
        let (reply, answer) = oneshot::channel();
        // The task ends only when its VM has been deleted.
        calls
            .send(Call { action, reply })
            .await
            .map_err(|_| no_such_vm(name))?;
        answer.await.unwrap_or_else(|_| Err(no_such_vm(name)))
    }

    /// Each change of a VM's state or status from now on, as the VM then
    /// is. What happened before is not kept. A receiver that falls
    /// behind is told so, and has missed changes.
    #[must_use]
    pub fn events(&self) -> broadcast::Receiver<Vm> {
        self.shared.events.subscribe()
    }

    /// Where the console of the VM called `name` is written.
    #[must_use]
    pub fn console_path(&self, name: &str) -> PathBuf {
        self.shared.store.paths().console(name)
    }

    /// How long things are waited for.
    #[must_use]
    pub fn limits(&self) -> Limits {
        self.shared.limits
    }

    /// Whether the manager is ending: `true` once
    /// [`Manager::end_following`] was called.
    #[must_use]
    pub fn ending(&self) -> watch::Receiver<bool> {
        self.ending.subscribe()
    }

    /// Tell whoever follows a console or the events that it is over. A
    /// connection that follows never ends by itself, and a server that
    /// waits for its connections would wait for ever.
    pub fn end_following(&self) {
        self.ending.send_replace(true);
    }

    /// This host.
    #[must_use]
    pub fn host(&self) -> Host {
        let vms = self.list();
        let given = vms
            .iter()
            .filter(|vm| states::has_process(vm.state))
            .map(|vm| vm.spec.memory_mib)
            .sum();
        Host {
            id: self.host_id.clone(),
            name: self.shared.host.clone(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            memory_mib: host_memory_mib(),
            memory_given_mib: given,
            cpus: std::thread::available_parallelism()
                .ok()
                .and_then(|cpus| u32::try_from(cpus.get()).ok())
                .unwrap_or(1),
            vms: u32::try_from(vms.len()).unwrap_or(u32::MAX),
        }
    }

    /// End every VM's task and wait for each. A task that is ended
    /// finishes what it was in the middle of, and leaves its VMM running.
    pub async fn shutdown(&self) {
        let entries = std::mem::take(&mut *locked(&self.vms));
        let tasks: Vec<JoinHandle<()>> = entries
            .into_values()
            // Dropping the way to send is what ends a task.
            .map(|entry| entry.task)
            .collect();
        for task in tasks {
            let _ = task.await;
        }
    }
}

/// Whether a VM is one to show: a deleted one is not.
fn listed(vm: &Vm) -> bool {
    vm.state != State::Deleted
}

/// The host's memory, as the kernel gives it, or 0 if it does not say.
fn host_memory_mib() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| memory_total_mib(&text))
        .unwrap_or(0)
}

/// The `MemTotal` of `/proc/meminfo`, which is in kibibytes, in MiB.
fn memory_total_mib(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib / 1024)
}

/// This host's name, as the kernel has it.
#[must_use]
pub fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "localhost".to_owned())
}

#[cfg(test)]
mod tests {
    use super::{host_name, memory_total_mib};

    #[test]
    fn the_hosts_memory_is_read_from_the_kernel() {
        let meminfo = "MemTotal:       65737764 kB\nMemFree:         1234 kB\n";
        assert_eq!(memory_total_mib(meminfo), Some(64_197));
        assert_eq!(memory_total_mib("MemFree: 1 kB\n"), None);
        assert_eq!(memory_total_mib("MemTotal: lots\n"), None);
        assert!(super::host_memory_mib() > 0);
        assert_ne!(host_name(), "");
    }
}
