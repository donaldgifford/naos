//! The state directory, and the only code that writes it.
//!
//! Every write is a temporary file beside the target, `fsync`, `rename`,
//! `fsync` of the directory. So a file is whole or it is the one before:
//! a manager killed in the middle of a write leaves the old record and a
//! temporary file, and the next one removes the temporary file.
//!
//! A [`Store`] holds the lock that says a naosd is running here. There is
//! one for as long as the process lives, and a second naosd cannot have
//! another.

use crate::net::Assigned;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use naos_api::VmConfig;
use naos_api::manager::{Vm, VmSpec};
use naos_api::protocol::{State, Status};
use serde::{Deserialize, Serialize};

use crate::paths::Paths;

/// The version of a record that this manager writes, and the only one it
/// reads.
pub const VERSION: u32 = 1;

/// What goes after a file's name to make its temporary file's.
const TEMPORARY: &str = ".tmp";

/// What the manager knows of a VM, and intends for it: `vm.json`.
///
/// It is the truth about what was asked for and what was last seen. What
/// a VMM is doing now is asked of the VMM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// [`VERSION`].
    pub version: u32,
    /// Made when the VM was created, and given to each VMM started for
    /// it.
    pub id: String,
    /// The VM's name, which is also its directory's.
    pub name: String,
    /// What the client said the VM is.
    pub spec: VmSpec,
    /// What the VM is doing. Written before the step it names is taken.
    pub state: State,
    /// Whether the last thing asked of the VM failed.
    pub status: Status,
    /// Why, when it did.
    pub status_message: String,
    /// The card the VM was given when it was created, if it asked for
    /// one. It keeps it until it is deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<Assigned>,
    /// When the VM was created.
    pub created: String,
    /// When its state last changed.
    pub state_changed: String,
}

impl Record {
    /// A record for a new VM, which is being created.
    #[must_use]
    pub fn new(id: String, name: String, spec: VmSpec) -> Self {
        let now = timestamp(SystemTime::now());
        Self {
            version: VERSION,
            id,
            name,
            spec,
            state: State::Creating,
            status: Status::None,
            status_message: String::new(),
            network: None,
            created: now.clone(),
            state_changed: now,
        }
    }

    /// The VM as the API gives it, on the host called `host`.
    #[must_use]
    pub fn vm(&self, host: &str) -> Vm {
        Vm {
            id: self.id.clone(),
            name: self.name.clone(),
            host: host.to_owned(),
            spec: self.spec.clone(),
            state: self.state,
            status: self.status,
            status_message: self.status_message.clone(),
            address: self.network.as_ref().map(|card| card.address),
            mac: self.network.as_ref().map(|card| card.mac),
            created: self.created.clone(),
            state_changed: self.state_changed.clone(),
        }
    }
}

/// What was found in the state directory at startup.
#[derive(Debug, Default)]
pub struct Loaded {
    /// The records that could be read, in the order of their names.
    pub records: Vec<Record>,
    /// What could not be: each is a directory that was left as it is, and
    /// why.
    pub problems: Vec<String>,
}

/// The state directory, locked.
#[derive(Debug)]
pub struct Store {
    paths: Paths,
    /// Held, and never read. Dropping them lets another naosd in.
    _locks: [File; 2],
}

impl Store {
    /// Make the directories if they are not there, and take the lock.
    ///
    /// The lock is on a file in the runtime directory and on the state
    /// directory itself, so that two managers cannot share either one.
    ///
    /// # Errors
    ///
    /// A directory cannot be made, or another naosd holds the lock.
    pub fn open(paths: Paths) -> Result<Self> {
        // The state directory holds every VM's console, and the runtime
        // directory the sockets of their VMMs: both are the manager's own.
        // The runtime directory is entered by the API's group, for the
        // API's socket.
        for (path, mode) in [
            (paths.state.clone(), 0o700),
            (paths.vms(), 0o700),
            (paths.runtime.clone(), 0o750),
            (paths.runs(), 0o700),
        ] {
            DirBuilder::new()
                .recursive(true)
                .mode(mode)
                .create(&path)
                .with_context(|| format!("Failed to make the directory {}", path.display()))?;
        }
        let lock_file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(paths.lock())
            .with_context(|| format!("Failed to open {}", paths.lock().display()))?;
        let state = File::open(&paths.state)
            .with_context(|| format!("Failed to open {}", paths.state.display()))?;
        for (file, what) in [(&lock_file, &paths.runtime), (&state, &paths.state)] {
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    bail!("another naosd is running on {}", what.display());
                }
                Err(TryLockError::Error(error)) => {
                    return Err(error)
                        .with_context(|| format!("Failed to lock {}", what.display()));
                }
            }
        }
        Ok(Self {
            paths,
            _locks: [lock_file, state],
        })
    }

    /// Where everything is.
    #[must_use]
    pub const fn paths(&self) -> &Paths {
        &self.paths
    }

    /// This host's id: read from `host.json`, or made and written there
    /// the first time.
    ///
    /// # Errors
    ///
    /// The file is there and cannot be read, or cannot be written.
    pub fn host_id(&self) -> Result<String> {
        #[derive(Serialize, Deserialize)]
        struct HostFile {
            id: String,
        }
        let path = self.paths.host();
        match fs::read(&path) {
            Ok(bytes) => {
                let host: HostFile = serde_json::from_slice(&bytes)
                    .with_context(|| format!("{} is not a host's record", path.display()))?;
                Ok(host.id)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let host = HostFile { id: new_id()? };
                write(&path, &serde_json::to_vec_pretty(&host)?)?;
                Ok(host.id)
            }
            Err(error) => Err(error).with_context(|| format!("Failed to read {}", path.display())),
        }
    }

    /// Read every VM's record.
    ///
    /// A directory whose record is missing, does not parse, has a version
    /// this manager does not know, or is another VM's, is reported and
    /// left alone: it is somebody's data. A temporary file that a write
    /// left behind is removed.
    ///
    /// # Errors
    ///
    /// The directory of VMs cannot be read at all.
    pub fn load(&self) -> Result<Loaded> {
        let vms = self.paths.vms();
        let mut names = Vec::new();
        let entries =
            fs::read_dir(&vms).with_context(|| format!("Failed to read {}", vms.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| format!("Failed to read {}", vms.display()))?;
            names.push(entry.file_name());
        }
        names.sort();

        let mut loaded = Loaded::default();
        for name in names {
            let directory = vms.join(&name);
            let shown = directory.display();
            let Some(name) = name.to_str() else {
                loaded.problems.push(format!("{shown}: not a VM's name"));
                continue;
            };
            if !directory.is_dir() {
                loaded.problems.push(format!("{shown}: not a directory"));
                continue;
            }
            remove_temporary_files(&directory);
            match read_record(&self.paths.record(name), name) {
                Ok(record) => loaded.records.push(record),
                Err(error) => loaded.problems.push(format!("{shown}: {error:#}")),
            }
        }
        Ok(loaded)
    }

    /// Make a new VM's directory and write its record.
    ///
    /// # Errors
    ///
    /// There is a directory of that name already, or it cannot be
    /// written.
    pub fn create(&self, record: &Record) -> Result<()> {
        let directory = self.paths.vm(&record.name);
        DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .with_context(|| format!("Failed to make {}", directory.display()))?;
        let written = self.write_record(record);
        if written.is_err() {
            // The directory was made here, and holds no VM.
            let _ = std::fs::remove_dir_all(&directory);
        }
        written
    }

    /// Write a VM's record.
    ///
    /// # Errors
    ///
    /// It cannot be written. The record on disk is then the one before.
    pub fn write_record(&self, record: &Record) -> Result<()> {
        write(
            &self.paths.record(&record.name),
            &serde_json::to_vec_pretty(record)?,
        )
    }

    /// Write the definition a VM's VMM is about to be started with.
    ///
    /// # Errors
    ///
    /// It cannot be written.
    pub fn write_definition(&self, name: &str, definition: &VmConfig) -> Result<()> {
        write(
            &self.paths.definition(name),
            &serde_json::to_vec_pretty(definition)?,
        )
    }

    /// Make a VM's runtime directory, empty.
    ///
    /// # Errors
    ///
    /// It cannot be emptied or made.
    pub fn fresh_run(&self, name: &str) -> Result<()> {
        self.remove_run(name)?;
        let directory = self.paths.run(name);
        DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .with_context(|| format!("Failed to make {}", directory.display()))
    }

    /// Remove a VM's runtime directory, if it is there.
    ///
    /// # Errors
    ///
    /// It is there and cannot be removed.
    pub fn remove_run(&self, name: &str) -> Result<()> {
        remove_directory(&self.paths.run(name))
    }

    /// Forget a VM: remove its two directories.
    ///
    /// # Errors
    ///
    /// One is there and cannot be removed.
    pub fn remove(&self, name: &str) -> Result<()> {
        self.remove_run(name)?;
        remove_directory(&self.paths.vm(name))?;
        sync_directory(&self.paths.vms())
    }
}

fn remove_directory(directory: &Path) -> Result<()> {
    match fs::remove_dir_all(directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("Failed to remove {}", directory.display()))
        }
    }
}

/// Read the record at `path`, which is to be the VM called `name`'s.
fn read_record(path: &Path, name: &str) -> Result<Record> {
    #[derive(Deserialize)]
    struct Versioned {
        version: u32,
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => bail!("it has no vm.json"),
        Err(error) => return Err(error).context("vm.json cannot be read"),
    };
    // The version first, by itself: a record of a version this manager
    // does not know may not read as one of its own at all.
    let Versioned { version } =
        serde_json::from_slice(&bytes).context("vm.json is not a record")?;
    if version != VERSION {
        bail!("vm.json has version {version}, and this naosd reads version {VERSION}");
    }
    let record: Record = serde_json::from_slice(&bytes).context("vm.json is not a record")?;
    if record.name != name {
        bail!("vm.json is the record of a VM called {:?}", record.name);
    }
    Ok(record)
}

/// Remove what a write that did not finish left in `directory`.
fn remove_temporary_files(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.as_encoded_bytes().ends_with(TEMPORARY.as_bytes()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Write `bytes` to `path`, so that the file is whole or is what it was.
fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    write_in_steps(path, bytes, || Ok(()))
}

/// The same, with `before_rename` run when the temporary file is whole
/// and has not yet taken the target's name. A test fails there, to leave
/// what a manager killed at that moment would leave.
fn write_in_steps(
    path: &Path,
    bytes: &[u8],
    before_rename: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let shown = path.display();
    let directory = path
        .parent()
        .with_context(|| format!("{shown} is in no directory"))?;
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(TEMPORARY);
    let failed = || format!("Failed to write {shown}");

    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)
        .with_context(failed)?;
    file.write_all(bytes).with_context(failed)?;
    // The bytes are on the disk before the name says they are.
    file.sync_all().with_context(failed)?;
    drop(file);
    before_rename()?;
    fs::rename(&temporary, path).with_context(failed)?;
    // And the name is on the disk before anyone is told it is written.
    sync_directory(directory)
}

fn sync_directory(directory: &Path) -> Result<()> {
    File::open(directory)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("Failed to sync {}", directory.display()))
}

/// A new id: 122 random bits from the kernel, written as a UUID.
///
/// # Errors
///
/// The kernel's source of random bytes cannot be read.
pub fn new_id() -> Result<String> {
    let mut bytes = [0_u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .context("Failed to read /dev/urandom")?;
    // What marks a UUID as a random one: version 4, variant 1.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: Vec<String> = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        hex[..4].concat(),
        hex[4..6].concat(),
        hex[6..8].concat(),
        hex[8..10].concat(),
        hex[10..].concat()
    ))
}

/// A time as the API and the records give it: UTC to the second, as
/// `2026-12-26T12:00:00Z`.
#[must_use]
pub fn timestamp(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Days since 1970 to a date, after Howard Hinnant's `civil_from_days`.
    // A year here starts in March, so that a leap day is its last day.
    let days = days + 719_468;
    let (era, day_of_era) = (days / 146_097, days % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::{Duration, UNIX_EPOCH};

    use anyhow::bail;
    use naos_api::manager::VmSpec;
    use naos_api::protocol::{State, Status};

    use super::{Record, Store, VERSION, new_id, timestamp, write, write_in_steps};
    use crate::paths::Paths;

    /// Two empty directories that no other test uses.
    fn paths(name: &str) -> Paths {
        let base = std::env::temp_dir().join(format!("naos-store-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        Paths {
            state: base.join("state"),
            runtime: base.join("run"),
        }
    }

    fn record(name: &str) -> Record {
        let spec = VmSpec::new(PathBuf::from("/k"));
        Record::new(new_id().unwrap(), name.to_owned(), spec)
    }

    fn mode(path: &std::path::Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_record_is_written_and_read_back() {
        let paths = paths("round");
        let store = Store::open(paths.clone()).unwrap();
        assert_eq!(mode(&paths.state), 0o700);
        assert_eq!(mode(&paths.runtime), 0o750);
        assert_eq!(store.load().unwrap().records.len(), 0);

        let mut web = record("web");
        store.create(&web).unwrap();
        store.create(&record("db")).unwrap();
        assert_eq!(mode(&paths.vm("web")), 0o700);
        assert_eq!(mode(&paths.record("web")), 0o600);
        // A name is taken once.
        assert!(store.create(&record("web")).is_err());

        web.state = State::Stopped;
        web.status = Status::Error;
        web.status_message = "it broke".to_owned();
        store.write_record(&web).unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded.problems, Vec::<String>::new());
        let names: Vec<&str> = loaded.records.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["db", "web"]);
        assert_eq!(loaded.records[1], web);

        // What a record is on disk.
        let text = fs::read_to_string(paths.record("web")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["version"], VERSION);
        assert_eq!(json["state"], "stopped");
        assert_eq!(json["status"], "error");
        assert_eq!(json["status_message"], "it broke");
        assert_eq!(json["spec"]["kernel"], "/k");
        assert_eq!(json["id"], web.id.as_str());

        // Forgetting a VM takes both of its directories.
        store.fresh_run("web").unwrap();
        fs::write(paths.vmm_socket("web"), "").unwrap();
        store.fresh_run("web").unwrap();
        assert!(!paths.vmm_socket("web").exists());
        store.remove("web").unwrap();
        assert!(!paths.vm("web").exists() && !paths.run("web").exists());
        store.remove("web").unwrap();
        assert_eq!(store.load().unwrap().records.len(), 1);
        fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
    }

    // A write that is cut short at any step leaves the record that was
    // there, whole. Here it is cut at the last moment that matters: the
    // new file is complete, and does not yet have the name.
    #[test]
    fn a_write_is_whole_or_absent() {
        let paths = paths("whole");
        let store = Store::open(paths.clone()).unwrap();
        let old = record("web");
        store.create(&old).unwrap();

        let mut new = old.clone();
        new.state = State::Running;
        let bytes = serde_json::to_vec_pretty(&new).unwrap();
        let path = paths.record("web");
        let cut = write_in_steps(&path, &bytes, || bail!("killed here"));
        assert_eq!(cut.unwrap_err().to_string(), "killed here");
        // The temporary file is there, whole, and is not the record.
        let temporary = paths.vm("web").join("vm.json.tmp");
        assert_eq!(fs::read(&temporary).unwrap(), bytes);
        // The next manager reads the old record and clears up.
        let loaded = store.load().unwrap();
        assert_eq!(loaded.records, std::slice::from_ref(&old));
        assert_eq!(loaded.problems, Vec::<String>::new());
        assert!(!temporary.exists());

        // A temporary file that was itself cut short is no more trouble.
        fs::write(&temporary, &bytes[..bytes.len() / 2]).unwrap();
        assert_eq!(store.load().unwrap().records, [old]);
        assert!(!temporary.exists());

        // And a write that is not cut replaces the record, leaving no
        // temporary file.
        write(&path, &bytes).unwrap();
        assert_eq!(store.load().unwrap().records, [new]);
        assert!(!temporary.exists());
        fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
    }

    // While a record is being rewritten over and over, whoever reads it
    // reads one of the versions, whole: never half of one, and never
    // nothing.
    #[test]
    fn a_reader_never_sees_half_a_record() {
        let paths = paths("reader");
        let store = Store::open(paths.clone()).unwrap();
        let mut one = record("web");
        one.status_message = "x".repeat(64 * 1024);
        let mut two = one.clone();
        two.status_message = "y".repeat(8);
        store.create(&one).unwrap();

        let path = paths.record("web");
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut reads = 0_u32;
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    let bytes = fs::read(&path).expect("the record was absent");
                    let read: Record = serde_json::from_slice(&bytes).expect("half a record");
                    assert!(read == one || read == two);
                    reads += 1;
                }
                reads
            });
            for round in 0..200 {
                let next = if round % 2 == 0 { &two } else { &one };
                store.write_record(next).unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(reader.join().unwrap() > 0);
        });
        fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
    }

    #[test]
    fn what_cannot_be_read_is_reported_and_left_alone() {
        let paths = paths("problems");
        let store = Store::open(paths.clone()).unwrap();
        store.create(&record("good")).unwrap();

        let vms = paths.vms();
        fs::create_dir(vms.join("empty")).unwrap();
        fs::create_dir(vms.join("garbage")).unwrap();
        fs::write(vms.join("garbage/vm.json"), "{ not json").unwrap();
        fs::create_dir(vms.join("newer")).unwrap();
        let mut newer = serde_json::to_value(record("newer")).unwrap();
        newer["version"] = 2.into();
        newer["something_new"] = true.into();
        fs::write(vms.join("newer/vm.json"), newer.to_string()).unwrap();
        fs::create_dir(vms.join("moved")).unwrap();
        let other = serde_json::to_vec(&record("other")).unwrap();
        fs::write(vms.join("moved/vm.json"), other).unwrap();
        fs::create_dir(vms.join("unversioned")).unwrap();
        fs::write(
            vms.join("unversioned/vm.json"),
            r#"{"name": "unversioned"}"#,
        )
        .unwrap();
        fs::write(vms.join("a-file"), "").unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded.records.len(), 1);
        assert_eq!(loaded.records[0].name, "good");
        let problems = loaded.problems.join("\n");
        for (name, why) in [
            ("a-file", "not a directory"),
            ("empty", "it has no vm.json"),
            ("garbage", "vm.json is not a record"),
            ("moved", "vm.json is the record of a VM called \"other\""),
            (
                "newer",
                "vm.json has version 2, and this naosd reads version 1",
            ),
            ("unversioned", "vm.json is not a record"),
        ] {
            let line = format!("{}: {why}", vms.join(name).display());
            assert!(problems.contains(&line), "{line}\nnot in\n{problems}");
        }
        assert_eq!(loaded.problems.len(), 6);
        // Each is still there, as it was.
        assert!(vms.join("empty").is_dir());
        assert_eq!(
            fs::read_to_string(vms.join("garbage/vm.json")).unwrap(),
            "{ not json"
        );
        assert!(vms.join("newer/vm.json").exists() && vms.join("a-file").exists());
        fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
    }

    #[test]
    fn one_naosd_has_the_state_at_a_time() {
        let paths = paths("lock");
        let store = Store::open(paths.clone()).unwrap();
        let second = Store::open(paths.clone()).unwrap_err().to_string();
        assert!(
            second.starts_with("another naosd is running on "),
            "{second}"
        );
        // The same state with another runtime directory, and the other
        // way round: each is refused for the one that is shared.
        let other = super::Paths {
            state: paths.state.clone(),
            runtime: paths.runtime.with_file_name("run2"),
        };
        let shared_state = Store::open(other).unwrap_err().to_string();
        assert!(
            shared_state.contains(paths.state.to_str().unwrap()),
            "{shared_state}"
        );
        let other = super::Paths {
            state: paths.state.with_file_name("state2"),
            runtime: paths.runtime.clone(),
        };
        let shared_runtime = Store::open(other).unwrap_err().to_string();
        assert!(
            shared_runtime.contains(paths.runtime.to_str().unwrap()),
            "{shared_runtime}"
        );

        // When the first is gone the next one gets it, with what the
        // first left.
        store.create(&record("web")).unwrap();
        drop(store);
        let store = Store::open(paths.clone()).unwrap();
        assert_eq!(store.load().unwrap().records.len(), 1);
        fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_host_has_one_id_made_once() {
        let paths = paths("host");
        let store = Store::open(paths.clone()).unwrap();
        let id = store.host_id().unwrap();
        assert_eq!(store.host_id().unwrap(), id);
        drop(store);
        assert_eq!(Store::open(paths.clone()).unwrap().host_id().unwrap(), id);
        let text = fs::read_to_string(paths.host()).unwrap();
        assert!(text.contains(&id), "{text}");
        fs::write(paths.host(), "nonsense").unwrap();
        assert!(Store::open(paths.clone()).unwrap().host_id().is_err());
        fs::remove_dir_all(paths.state.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_id_is_a_random_uuid() {
        let id = new_id().unwrap();
        let parts: Vec<&str> = id.split('-').collect();
        let lengths: Vec<usize> = parts.iter().map(|part| part.len()).collect();
        assert_eq!(lengths, [8, 4, 4, 4, 12], "{id}");
        assert!(
            id.bytes()
                .all(|byte| byte == b'-' || byte.is_ascii_hexdigit())
        );
        assert!(parts[2].starts_with('4'), "{id}");
        assert!(
            matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'),
            "{id}"
        );
        assert_ne!(new_id().unwrap(), id);
    }

    #[test]
    fn a_time_is_written_in_utc_to_the_second() {
        let at = |seconds: u64| timestamp(UNIX_EPOCH + Duration::from_secs(seconds));
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(86_399), "1970-01-01T23:59:59Z");
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(at(951_868_800), "2000-03-01T00:00:00Z");
        assert_eq!(at(1_798_286_400), "2026-12-26T12:00:00Z");
        assert_eq!(at(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(at(4_102_444_800), "2100-01-01T00:00:00Z");
        assert_eq!(at(4_107_542_400), "2100-03-01T00:00:00Z");
        // Before 1970 is not a time a VM was made at.
        assert_eq!(timestamp(UNIX_EPOCH - Duration::from_secs(1)), at(0));
    }
}
