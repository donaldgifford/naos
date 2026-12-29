//! `naos` as a process, with no manager to speak to.
//!
//! What it does with a manager is tested where there is one, in
//! `naos-manager`. Those tests run the binary that is built for this one.

use std::process::Command;

// A manager that is not there is said, with where it was looked for, and
// is a failure.
#[test]
fn naos_says_that_there_is_no_naosd() {
    let socket = std::env::temp_dir().join(format!("naos-cli-{}.sock", std::process::id()));
    let nobody = Command::new(env!("CARGO_BIN_EXE_naos"))
        .arg("--socket")
        .arg(&socket)
        .arg("ls")
        .output()
        .expect("naos runs");
    assert_eq!(nobody.status.code(), Some(1));
    assert_eq!(nobody.stdout, b"");
    let why = String::from_utf8_lossy(&nobody.stderr);
    assert!(
        why.starts_with(&format!(
            "Error: Failed to connect to naosd at {}",
            socket.display()
        )),
        "{why}"
    );
}
