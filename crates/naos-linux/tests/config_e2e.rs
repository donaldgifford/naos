//! End-to-end tests of a VM defined in a file: `--config`, alone and with
//! flags over it, and a console that goes to a file.
//!
//! Like the other end-to-end tests, these run the built binary and skip
//! when `/dev/kvm`, the test kernel or the guest image is missing.

mod common;

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use common::{GUEST_TIMEOUT_SECS, busybox_initramfs_path, kernel_path, kvm_accessible};

/// Whether everything these tests need is here. Says what is missing.
fn can_run() -> bool {
    let kernel = kernel_path();
    let initramfs = busybox_initramfs_path();
    if !kvm_accessible() || !kernel.exists() || !initramfs.exists() {
        eprintln!(
            "skipping config_e2e: needs /dev/kvm access, a kernel at {}, and an initramfs at {}",
            kernel.display(),
            initramfs.display()
        );
        return false;
    }
    true
}

/// A path under the test's temporary directory, with nothing at it.
fn scratch(name: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_file(&path);
    path
}

/// A command line that runs `script` as the guest's init.
fn cmdline(script: &str) -> String {
    format!("console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/sh -- -c \"{script}\"")
}

/// What the guest is asked to say about itself: a name, and how much
/// memory it has, which is the first line of `/proc/meminfo`. The image has
/// no `grep`.
fn report(name: &str) -> String {
    cmdline(&format!(
        "mount -t proc proc /proc; echo name={name}; read label kb unit < /proc/meminfo; \
         echo $label $kb; reboot -f"
    ))
}

/// Run naos with `args` and nothing else, with no terminal: its standard
/// input, output and error are all `/dev/null`, unless `stdout` is true.
fn naos(args: &[&str], stdout: bool) -> Output {
    Command::new("timeout")
        .arg(GUEST_TIMEOUT_SECS)
        .arg(env!("CARGO_BIN_EXE_naos-linux"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(if stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(if stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .output()
        .expect("failed to spawn naos-linux")
}

/// The guest's memory in kB, from the `MemTotal` line of `console`.
fn mem_total_kb(console: &str) -> u64 {
    let line = console
        .lines()
        .find(|line| line.starts_with("MemTotal:"))
        .unwrap_or_else(|| panic!("no MemTotal line\n--- console ---\n{console}"));
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// The lines of `console` that the guest's own script printed.
fn said(console: &str) -> Vec<&str> {
    console
        .lines()
        .filter(|line| line.starts_with("name=") || line.starts_with("MemTotal:"))
        .collect()
}

// The whole VM comes from the file: naos is given no other flag and no
// terminal, and the guest's console is in a file. The same VM from flags
// says the same.
#[test]
fn a_guest_boots_from_a_definition_file_alone_with_no_terminal() {
    if !can_run() {
        return;
    }
    let log = scratch("config_e2e_alone.log");
    let definition = serde_json::json!({
        "kernel": kernel_path(),
        "initramfs": busybox_initramfs_path(),
        "cmdline": report("from-a-file"),
        "memory_mib": 128,
        "console": { "file": log },
    });
    let file = scratch("config_e2e_alone.json");
    std::fs::write(&file, definition.to_string()).unwrap();

    let output = naos(&["--config", file.to_str().unwrap()], false);
    assert!(output.status.success(), "{:?}", output.status);
    let console = std::fs::read_to_string(&log).unwrap();
    assert!(console.contains("Linux version"), "{console}");
    assert!(said(&console).contains(&"name=from-a-file"), "{console}");
    // Half the default, less what the kernel keeps for itself.
    let memory = mem_total_kb(&console);
    assert!((100_000..131_072).contains(&memory), "{memory} kB");

    // The equal flags, with the console on stdout.
    let flags = [
        "--kernel",
        kernel_path().to_str().unwrap(),
        "--initramfs",
        busybox_initramfs_path().to_str().unwrap(),
        "--cmdline",
        &report("from-a-file"),
        "--mem",
        "128",
    ]
    .map(str::to_owned);
    let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
    let output = naos(&flags, true);
    assert!(output.status.success(), "{:?}", output.status);
    let from_flags = String::from_utf8_lossy(&output.stdout);
    assert_eq!(said(&from_flags), said(&console));

    // A second run adds to the file.
    let output = naos(&["--config", file.to_str().unwrap()], false);
    assert!(output.status.success(), "{:?}", output.status);
    let console = std::fs::read_to_string(&log).unwrap();
    let names = said(&console)
        .into_iter()
        .filter(|line| line.starts_with("name="));
    assert_eq!(names.count(), 2, "{console}");

    let _ = std::fs::remove_file(&log);
    let _ = std::fs::remove_file(&file);
}

// A flag changes the one thing it names and leaves the rest of the file
// as it is.
#[test]
fn a_flag_overrides_the_definition_file() {
    if !can_run() {
        return;
    }
    let log = scratch("config_e2e_override.log");
    let definition = serde_json::json!({
        "kernel": kernel_path(),
        "initramfs": busybox_initramfs_path(),
        "cmdline": report("from-a-file"),
        "memory_mib": 128,
        "console": { "file": log },
    });
    let file = scratch("config_e2e_override.json");
    std::fs::write(&file, definition.to_string()).unwrap();
    let config = ["--config", file.to_str().unwrap()];

    // The console: on stdout now, and the file is not made.
    let output = naos(&[config[0], config[1], "--console", "stdio"], true);
    assert!(output.status.success(), "{:?}", output.status);
    let console = String::from_utf8_lossy(&output.stdout);
    assert!(said(&console).contains(&"name=from-a-file"), "{console}");
    assert!((100_000..131_072).contains(&mem_total_kb(&console)));
    assert!(!log.exists());

    // The memory: more of it, and still the file's command line and console.
    let output = naos(&[config[0], config[1], "--mem", "256"], false);
    assert!(output.status.success(), "{:?}", output.status);
    let console = std::fs::read_to_string(&log).unwrap();
    assert!(said(&console).contains(&"name=from-a-file"), "{console}");
    assert!((200_000..262_144).contains(&mem_total_kb(&console)));
    std::fs::remove_file(&log).unwrap();

    // The command line: another name, and still the file's memory.
    let other = report("from-a-flag");
    let output = naos(&[config[0], config[1], "--cmdline", &other], false);
    assert!(output.status.success(), "{:?}", output.status);
    let console = std::fs::read_to_string(&log).unwrap();
    assert!(said(&console).contains(&"name=from-a-flag"), "{console}");
    assert!(!said(&console).contains(&"name=from-a-file"), "{console}");
    assert!((100_000..131_072).contains(&mem_total_kb(&console)));

    let _ = std::fs::remove_file(&log);
    let _ = std::fs::remove_file(&file);
}

// What is wrong with a definition is said before anything is booted, and
// naos exits with an error.
#[test]
fn a_bad_definition_stops_naos_before_it_boots() {
    let file = scratch("config_e2e_bad.json");
    let config = ["--config", file.to_str().unwrap()];
    let failure = |args: &[&str]| {
        let output = naos(args, true);
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "the guest started: {args:?}");
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    // No file.
    let stderr = failure(&config);
    assert!(stderr.contains(file.to_str().unwrap()), "{stderr}");

    // A field naos does not know, with where it is.
    std::fs::write(&file, "{\n  \"kernel\": \"/k\",\n  \"memory\": 64\n}").unwrap();
    let stderr = failure(&config);
    assert!(stderr.contains("unknown field `memory`"), "{stderr}");
    assert!(stderr.contains("line 3"), "{stderr}");

    // A rule broken by the file, and one broken by a flag over it.
    let net = r#"{"kernel": "/k", "net": {"tap": "t0", "address": "192.168.7.2/24"}}"#;
    std::fs::write(&file, net).unwrap();
    assert!(failure(&config).contains("net.gateway:"));
    std::fs::write(&file, r#"{"kernel": "/k"}"#).unwrap();
    let stderr = failure(&[config[0], config[1], "--gateway", "10.0.15.1"]);
    assert!(
        stderr.contains("--gateway needs a network card"),
        "{stderr}"
    );

    // Neither a kernel nor a file.
    let stderr = failure(&["--mem", "64"]);
    assert!(stderr.contains("--kernel"), "{stderr}");
    let _ = std::fs::remove_file(&file);
}
