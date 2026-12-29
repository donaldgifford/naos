//! Where the manager keeps things.
//!
//! Two directories. What must survive a reboot of the host is under the
//! state directory, and what must not is under the runtime directory,
//! which is on a file system that a reboot empties.
//!
//! ```text
//! <state>/
//!   host.json              this host's id, made once
//!   vms/
//!     web/
//!       vm.json            the record
//!       definition.json    the definition the VMM was last started with
//!       console.log        the guest's console, every run
//!       vmm.log            the VMM's own stdout and stderr
//! <runtime>/
//!   naosd.sock             the API
//!   naosd.lock             held by the one naosd that may run
//!   vms/
//!     web/
//!       vmm.sock           the VMM's control socket
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The two directories, and the name of everything in them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// What survives a reboot.
    pub state: PathBuf,
    /// What does not.
    pub runtime: PathBuf,
}

impl Paths {
    /// The directories to use: the ones given, and for one that is not
    /// given, the first of these that applies.
    ///
    /// - What systemd made for the unit: `$STATE_DIRECTORY` and
    ///   `$RUNTIME_DIRECTORY`.
    /// - For a user who is logged in, which is one with
    ///   `$XDG_RUNTIME_DIR`: `naos` under `$XDG_STATE_HOME`, or under
    ///   `~/.local/state`, and `naos` under `$XDG_RUNTIME_DIR`.
    /// - `/var/lib/naos` and `/run/naos`.
    ///
    /// `env` is how a variable is read, so that a test can say what is
    /// set.
    ///
    /// # Errors
    ///
    /// A directory that was found is not an absolute path.
    pub fn find(
        state: Option<PathBuf>,
        runtime: Option<PathBuf>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let set = |name: &str| {
            env(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let session = set("XDG_RUNTIME_DIR");
        let state = state
            .or_else(|| set("STATE_DIRECTORY"))
            .or_else(|| {
                session.as_ref()?;
                set("XDG_STATE_HOME")
                    .or_else(|| Some(set("HOME")?.join(".local/state")))
                    .map(|base| base.join("naos"))
            })
            .unwrap_or_else(|| PathBuf::from("/var/lib/naos"));
        let runtime = runtime
            .or_else(|| set("RUNTIME_DIRECTORY"))
            .or_else(|| session.map(|base| base.join("naos")))
            .unwrap_or_else(|| PathBuf::from("/run/naos"));
        let absolute = |path: PathBuf| {
            std::path::absolute(&path)
                .with_context(|| format!("{} cannot be made an absolute path", path.display()))
        };
        Ok(Self {
            state: absolute(state)?,
            runtime: absolute(runtime)?,
        })
    }

    /// The file that holds this host's id.
    #[must_use]
    pub fn host(&self) -> PathBuf {
        self.state.join("host.json")
    }

    /// The directory that holds a directory for each VM.
    #[must_use]
    pub fn vms(&self) -> PathBuf {
        self.state.join("vms")
    }

    /// A VM's directory.
    #[must_use]
    pub fn vm(&self, name: &str) -> PathBuf {
        self.vms().join(name)
    }

    /// A VM's record.
    #[must_use]
    pub fn record(&self, name: &str) -> PathBuf {
        self.vm(name).join("vm.json")
    }

    /// The definition a VM's VMM was last started with.
    #[must_use]
    pub fn definition(&self, name: &str) -> PathBuf {
        self.vm(name).join("definition.json")
    }

    /// The file a VM's console goes to.
    #[must_use]
    pub fn console(&self, name: &str) -> PathBuf {
        self.vm(name).join("console.log")
    }

    /// The file a VM's VMM prints to.
    #[must_use]
    pub fn vmm_log(&self, name: &str) -> PathBuf {
        self.vm(name).join("vmm.log")
    }

    /// The API's socket.
    #[must_use]
    pub fn api_socket(&self) -> PathBuf {
        api_socket_in(&self.runtime)
    }

    /// The file whose lock says that a naosd is running here.
    #[must_use]
    pub fn lock(&self) -> PathBuf {
        self.runtime.join("naosd.lock")
    }

    /// The directory that holds a runtime directory for each VM.
    #[must_use]
    pub fn runs(&self) -> PathBuf {
        self.runtime.join("vms")
    }

    /// A VM's runtime directory.
    #[must_use]
    pub fn run(&self, name: &str) -> PathBuf {
        self.runs().join(name)
    }

    /// The control socket of a VM's VMM.
    #[must_use]
    pub fn vmm_socket(&self, name: &str) -> PathBuf {
        self.run(name).join("vmm.sock")
    }

    /// The file that names the process of a VM's VMM.
    #[must_use]
    pub fn vmm_pid(&self, name: &str) -> PathBuf {
        self.run(name).join("vmm.pid")
    }
}

fn api_socket_in(runtime: &Path) -> PathBuf {
    runtime.join("naosd.sock")
}

/// The API socket a client uses when it is not told which: the one of a
/// naosd that this user runs, if there is a socket there, and the host's
/// otherwise.
#[must_use]
pub fn default_api_socket(env: impl Fn(&str) -> Option<String>) -> PathBuf {
    let own = env("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(|base| api_socket_in(&PathBuf::from(base).join("naos")));
    match own {
        Some(own) if own.exists() => own,
        _ => api_socket_in(Path::new("/run/naos")),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{Paths, default_api_socket};

    fn env<'a>(set: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            set.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    fn found(set: &[(&str, &str)]) -> (PathBuf, PathBuf) {
        let paths = Paths::find(None, None, env(set)).unwrap();
        (paths.state, paths.runtime)
    }

    #[test]
    fn the_directories_are_the_first_that_apply() {
        let system = (PathBuf::from("/var/lib/naos"), PathBuf::from("/run/naos"));
        assert_eq!(found(&[]), system);
        // A home directory alone is not a session.
        assert_eq!(found(&[("HOME", "/home/u")]), system);
        assert_eq!(found(&[("XDG_RUNTIME_DIR", "")]), system);

        assert_eq!(
            found(&[("XDG_RUNTIME_DIR", "/run/user/7"), ("HOME", "/home/u")]),
            (
                PathBuf::from("/home/u/.local/state/naos"),
                PathBuf::from("/run/user/7/naos")
            )
        );
        assert_eq!(
            found(&[
                ("XDG_RUNTIME_DIR", "/run/user/7"),
                ("XDG_STATE_HOME", "/s"),
                ("HOME", "/home/u")
            ]),
            (PathBuf::from("/s/naos"), PathBuf::from("/run/user/7/naos"))
        );
        // What systemd made comes before a session's.
        assert_eq!(
            found(&[
                ("STATE_DIRECTORY", "/var/lib/n"),
                ("RUNTIME_DIRECTORY", "/run/n"),
                ("XDG_RUNTIME_DIR", "/run/user/7"),
                ("HOME", "/home/u")
            ]),
            (PathBuf::from("/var/lib/n"), PathBuf::from("/run/n"))
        );
        // And what was given comes before everything, each by itself.
        let given = Paths::find(
            Some(PathBuf::from("/given")),
            None,
            env(&[
                ("STATE_DIRECTORY", "/var/lib/n"),
                ("RUNTIME_DIRECTORY", "/run/n"),
            ]),
        )
        .unwrap();
        assert_eq!(given.state, PathBuf::from("/given"));
        assert_eq!(given.runtime, PathBuf::from("/run/n"));

        // A relative directory is made absolute once, here: a VMM is
        // started in another directory.
        let relative = Paths::find(Some("s".into()), Some("r".into()), env(&[])).unwrap();
        assert!(relative.state.is_absolute() && relative.state.ends_with("s"));
        assert!(relative.runtime.is_absolute() && relative.runtime.ends_with("r"));
    }

    #[test]
    fn everything_has_its_place() {
        let paths = Paths {
            state: PathBuf::from("/s"),
            runtime: PathBuf::from("/r"),
        };
        assert_eq!(paths.host(), PathBuf::from("/s/host.json"));
        assert_eq!(paths.record("web"), PathBuf::from("/s/vms/web/vm.json"));
        assert_eq!(
            paths.definition("web"),
            PathBuf::from("/s/vms/web/definition.json")
        );
        assert_eq!(
            paths.console("web"),
            PathBuf::from("/s/vms/web/console.log")
        );
        assert_eq!(paths.vmm_log("web"), PathBuf::from("/s/vms/web/vmm.log"));
        assert_eq!(paths.api_socket(), PathBuf::from("/r/naosd.sock"));
        assert_eq!(paths.lock(), PathBuf::from("/r/naosd.lock"));
        assert_eq!(
            paths.vmm_socket("web"),
            PathBuf::from("/r/vms/web/vmm.sock")
        );
        assert_eq!(paths.vmm_pid("web"), PathBuf::from("/r/vms/web/vmm.pid"));
    }

    #[test]
    fn a_client_uses_its_own_naosd_if_there_is_one() {
        let host = PathBuf::from("/run/naos/naosd.sock");
        assert_eq!(default_api_socket(env(&[])), host);
        let base = std::env::temp_dir().join(format!("naos-paths-{}", std::process::id()));
        let session = base.to_str().unwrap();
        // A session with no naosd of its own.
        assert_eq!(
            default_api_socket(env(&[("XDG_RUNTIME_DIR", session)])),
            host
        );
        std::fs::create_dir_all(base.join("naos")).unwrap();
        std::fs::write(base.join("naos/naosd.sock"), "").unwrap();
        assert_eq!(
            default_api_socket(env(&[("XDG_RUNTIME_DIR", session)])),
            base.join("naos/naosd.sock")
        );
        std::fs::remove_dir_all(&base).unwrap();
    }
}
