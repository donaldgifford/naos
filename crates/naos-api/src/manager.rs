//! What is said to the manager, `naosd`: the types of its HTTP API.
//!
//! A client describes a VM with a [`VmSpec`], which is a VM's definition
//! without what the manager chooses: no tap, no address and no console.
//! The manager answers with a [`Vm`], which is the spec, the state the VM
//! is in, and what the manager gave it. A request that is refused is
//! answered with an [`ApiError`].
//!
//! Nothing here does any I/O. [`VmSpec::definition`] is the whole of how a
//! spec becomes the [`VmConfig`] a VMM is started with.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{ConsoleConfig, DriveConfig, NetConfig, VmConfig};
use crate::mac::Mac;
use crate::protocol::{State, Status};

/// The longest name a VM can have.
pub const NAME_MAX: usize = 40;

/// Check a VM's name: lower-case letters, digits and hyphens, starting
/// with a letter or a digit, and [`NAME_MAX`] characters at most.
///
/// A name is a directory's name and a part of a URL, and this is what
/// keeps it from being anything else in either.
///
/// # Errors
///
/// The name breaks the rule. The error says which part of it.
pub fn check_name(name: &str) -> Result<(), &'static str> {
    let Some(first) = name.bytes().next() else {
        return Err("a name cannot be empty");
    };
    if name.len() > NAME_MAX {
        return Err("a name can have 40 characters at most");
    }
    let allowed = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    if !name.bytes().all(|byte| allowed(byte) || byte == b'-') {
        return Err("a name is made of lower-case letters, digits and hyphens");
    }
    if !allowed(first) {
        return Err("a name starts with a letter or a digit");
    }
    Ok(())
}

/// What a client says a VM is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct VmSpec {
    /// Path to a vmlinux ELF file, on the manager's host. It is the
    /// manager's user that reads it.
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    pub kernel: PathBuf,
    /// Path to an initramfs: a cpio archive, optionally compressed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub initramfs: Option<PathBuf>,
    /// The kernel command line, in place of the default for this kind of
    /// boot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
    /// Guest RAM in MiB.
    #[serde(default = "default_memory_mib")]
    pub memory_mib: u64,
    /// The disk, which the guest sees as `/dev/vda`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<DriveConfig>,
    /// A network card, if the VM is to have one: `{}` asks for a card and
    /// leaves everything about it to the manager.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkSpec>,
}

fn default_memory_mib() -> u64 {
    VmConfig::new(PathBuf::new()).memory_mib
}

/// What a client may say about a VM's network card. The tap and the
/// address are the manager's to choose.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct NetworkSpec {
    /// The card's MAC address. Without one the manager makes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, example = "02:00:00:12:34:56"))]
    pub mac: Option<Mac>,
}

impl VmSpec {
    /// A spec with a kernel and every default.
    #[must_use]
    pub fn new(kernel: PathBuf) -> Self {
        Self {
            kernel,
            initramfs: None,
            cmdline: None,
            memory_mib: default_memory_mib(),
            drive: None,
            network: None,
        }
    }

    /// Check the rules that a spec's types cannot express.
    ///
    /// Every path must be absolute: the manager's working directory is
    /// not the client's, so a relative path would name a different file
    /// from the one the client meant.
    ///
    /// # Errors
    ///
    /// A rule is broken. The error names the field.
    pub fn validate(&self) -> Result<(), String> {
        let absolute = |field: &str, path: &Path| {
            if path.is_absolute() {
                Ok(())
            } else {
                Err(format!(
                    "{field}: {} is not an absolute path",
                    path.display()
                ))
            }
        };
        absolute("kernel", &self.kernel)?;
        if let Some(initramfs) = &self.initramfs {
            absolute("initramfs", initramfs)?;
        }
        if let Some(drive) = &self.drive {
            absolute("drive.path", &drive.path)?;
        }
        if self.memory_mib == 0 {
            return Err("memory_mib: a VM needs some memory".to_owned());
        }
        Ok(())
    }

    /// The definition a VMM is started with for a VM of this spec.
    ///
    /// The spec gives the kernel, the initramfs, the command line, the
    /// memory and the disk, as they are. The manager gives the rest:
    /// `console` is the file the guest's output goes to, and `net` is the
    /// card it made for the VM, if the spec asked for one.
    #[must_use]
    pub fn definition(&self, console: PathBuf, net: Option<NetConfig>) -> VmConfig {
        VmConfig {
            kernel: self.kernel.clone(),
            initramfs: self.initramfs.clone(),
            cmdline: self.cmdline.clone(),
            memory_mib: self.memory_mib,
            drive: self.drive.clone(),
            net,
            console: ConsoleConfig::File(console),
        }
    }
}

/// The body of `POST /v1/vms`: a name for a new VM, and what it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CreateVm {
    /// What the VM is called: lower-case letters, digits and hyphens,
    /// forty characters at most. No other VM on the host has it, and it
    /// does not change.
    pub name: String,
    /// What the VM is.
    pub spec: VmSpec,
}

/// A VM, as the manager knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Vm {
    /// Made by the manager when the VM was created. It is shown, and
    /// nothing is asked for by it.
    pub id: String,
    /// What the VM is called, and what every request takes.
    pub name: String,
    /// The name of the host the VM is on.
    pub host: String,
    /// What the VM is.
    pub spec: VmSpec,
    /// What the VM is doing. A VM that is `created` or `stopped` has no
    /// process.
    pub state: State,
    /// Whether the last thing asked of the VM failed.
    pub status: Status,
    /// Why it failed, when it did, and nothing otherwise.
    pub status_message: String,
    /// The guest's address and the length of its network's prefix, if the
    /// VM has a network card.
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, example = "10.0.16.4/24"))]
    pub address: Option<crate::config::Cidr>,
    /// The card's MAC address, if the VM has a network card.
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, example = "02:00:00:12:34:56"))]
    pub mac: Option<Mac>,
    /// When the VM was created: UTC, as `2026-12-26T12:00:00Z`.
    pub created: String,
    /// When the VM's state last changed.
    pub state_changed: String,
}

/// The host a manager runs on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Host {
    /// Made once, when the manager first ran on this host.
    pub id: String,
    /// The host's name.
    pub name: String,
    /// The manager's version.
    pub version: String,
    /// The host's memory, in MiB.
    pub memory_mib: u64,
    /// The memory of every VM that has a process, in MiB. It may be more
    /// than the host has: nothing is refused for it.
    pub memory_given_mib: u64,
    /// How many CPUs the host has.
    pub cpus: u32,
    /// How many VMs there are, in any state.
    pub vms: u32,
}

/// Why a request was refused: the body of every answer that is not a
/// success.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ApiError {
    /// Which kind of refusal, for a program to test.
    pub code: ErrorCode,
    /// The reason, for a person to read.
    pub message: String,
}

/// The kinds of refusal. Each goes with one HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// `404`: there is no VM of that name, or no such route.
    NotFound,
    /// `409`: a VM already has the name.
    NameTaken,
    /// `409`: the VM's state does not allow the request.
    WrongState,
    /// `400`: the request's body is not one, or a spec breaks a rule.
    Invalid,
    /// `500`: the request was allowed, and doing it failed.
    Failed,
}

impl ErrorCode {
    /// The HTTP status that goes with this kind of refusal.
    #[must_use]
    pub const fn status(self) -> u16 {
        match self {
            Self::NotFound => 404,
            Self::NameTaken | Self::WrongState => 409,
            Self::Invalid => 400,
            Self::Failed => 500,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{ApiError, CreateVm, ErrorCode, NAME_MAX, NetworkSpec, VmSpec, check_name};
    use crate::config::{ConsoleConfig, DriveConfig, NetConfig, VmConfig};

    #[test]
    fn a_name_is_lower_case_letters_digits_and_hyphens() {
        for name in ["a", "web", "web-1", "0", "9-lives", "a--b", "a-"] {
            assert_eq!(check_name(name), Ok(()), "{name:?}");
        }
        assert_eq!(check_name(&"a".repeat(NAME_MAX)), Ok(()));
        assert!(check_name(&"a".repeat(NAME_MAX + 1)).is_err());
        assert_eq!(check_name(""), Err("a name cannot be empty"));
        for name in [
            "Web", "web_1", "web.1", "a b", "a/b", "..", ".", "a\n", "é", "web\0",
        ] {
            assert_eq!(
                check_name(name),
                Err("a name is made of lower-case letters, digits and hyphens"),
                "{name:?}"
            );
        }
        for name in ["-", "-a", "--help"] {
            assert_eq!(
                check_name(name),
                Err("a name starts with a letter or a digit"),
                "{name:?}"
            );
        }
    }

    // A spec that names only a kernel has the definition's defaults, and
    // what it does not know is an error and not ignored.
    #[test]
    fn a_spec_reads_as_a_definition_does() {
        let spec: VmSpec = serde_json::from_str(r#"{"kernel": "/k"}"#).unwrap();
        assert_eq!(spec, VmSpec::new(PathBuf::from("/k")));
        assert_eq!(
            spec.memory_mib,
            VmConfig::new(PathBuf::from("/k")).memory_mib
        );
        assert_eq!(
            serde_json::to_string(&spec).unwrap(),
            r#"{"kernel":"/k","memory_mib":256}"#
        );

        let spec: VmSpec = serde_json::from_str(
            r#"{"kernel": "/k", "drive": {"path": "/d", "cache": "direct"}, "network": {}}"#,
        )
        .unwrap();
        assert_eq!(spec.network, Some(NetworkSpec::default()));
        assert_eq!(spec.drive.as_ref().unwrap().path, PathBuf::from("/d"));

        // What the manager chooses is not a client's to say.
        for json in [
            r#"{"kernel": "/k", "console": "stdio"}"#,
            r#"{"kernel": "/k", "net": {"tap": "t0"}}"#,
            r#"{"kernel": "/k", "network": {"tap": "t0"}}"#,
            r#"{"kernel": "/k", "network": {"address": "10.0.0.2/24"}}"#,
            r#"{"kernel": "/k", "mem": 64}"#,
            "{}",
        ] {
            assert!(serde_json::from_str::<VmSpec>(json).is_err(), "{json}");
        }
        let create = r#"{"name": "web", "spec": {"kernel": "/k"}, "start": true}"#;
        assert!(serde_json::from_str::<CreateVm>(create).is_err());
    }

    #[test]
    fn a_spec_names_its_files_by_absolute_paths() {
        let mut spec = VmSpec::new(PathBuf::from("/k"));
        assert_eq!(spec.validate(), Ok(()));
        spec.initramfs = Some(PathBuf::from("/i"));
        spec.drive = Some(DriveConfig::new(PathBuf::from("/d")));
        assert_eq!(spec.validate(), Ok(()));

        let broken = |change: fn(&mut VmSpec)| {
            let mut spec = spec.clone();
            change(&mut spec);
            spec.validate().unwrap_err()
        };
        let said = broken(|spec| spec.kernel = PathBuf::from("vmlinux"));
        assert_eq!(said, "kernel: vmlinux is not an absolute path");
        let said = broken(|spec| spec.kernel = PathBuf::new());
        assert!(said.starts_with("kernel:"), "{said}");
        let said = broken(|spec| spec.initramfs = Some(PathBuf::from("./i")));
        assert!(said.starts_with("initramfs:"), "{said}");
        let said = broken(|spec| spec.drive = Some(DriveConfig::new(PathBuf::from("d.img"))));
        assert!(said.starts_with("drive.path:"), "{said}");
        let said = broken(|spec| spec.memory_mib = 0);
        assert!(said.starts_with("memory_mib:"), "{said}");
    }

    // The mapping: what the spec says goes through as it is, and the
    // console and the card are what the manager gives.
    #[test]
    fn a_definition_is_the_spec_and_what_the_manager_chose() {
        let spec: VmSpec = serde_json::from_str(
            r#"{"kernel": "/k", "initramfs": "/i", "cmdline": "quiet", "memory_mib": 96,
                "drive": {"path": "/d", "engine": "sync", "cache": "direct"}}"#,
        )
        .unwrap();
        let definition = spec.definition(PathBuf::from("/state/web/console.log"), None);
        let expected: VmConfig = serde_json::from_str(
            r#"{"kernel": "/k", "initramfs": "/i", "cmdline": "quiet", "memory_mib": 96,
                "drive": {"path": "/d", "engine": "sync", "cache": "direct"},
                "console": {"file": "/state/web/console.log"}}"#,
        )
        .unwrap();
        assert_eq!(definition, expected);
        definition.validate().unwrap();

        // A spec with nothing but a kernel gives a definition with nothing
        // but a kernel, and a console that is never the terminal.
        let bare = VmSpec::new(PathBuf::from("/k")).definition(PathBuf::from("/c"), None);
        assert_eq!(
            bare,
            VmConfig {
                console: ConsoleConfig::File(PathBuf::from("/c")),
                ..VmConfig::new(PathBuf::from("/k"))
            }
        );

        // The card is the one the manager made.
        let net = NetConfig::new("naos-3".to_owned());
        let with_card = spec.definition(PathBuf::from("/c"), Some(net.clone()));
        assert_eq!(with_card.net, Some(net));
    }

    #[test]
    fn an_error_has_a_code_a_program_can_test() {
        let error = ApiError {
            code: ErrorCode::WrongState,
            message: "the VM is running".to_owned(),
        };
        assert_eq!(
            serde_json::to_string(&error).unwrap(),
            r#"{"code":"wrong_state","message":"the VM is running"}"#
        );
        for (code, name, status) in [
            (ErrorCode::NotFound, "not_found", 404),
            (ErrorCode::NameTaken, "name_taken", 409),
            (ErrorCode::WrongState, "wrong_state", 409),
            (ErrorCode::Invalid, "invalid", 400),
            (ErrorCode::Failed, "failed", 500),
        ] {
            assert_eq!(serde_json::to_string(&code).unwrap(), format!("{name:?}"));
            assert_eq!(code.status(), status);
        }
    }
}
