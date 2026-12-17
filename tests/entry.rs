#![cfg(windows)]

use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use same_file::is_same_file;

#[test]
fn installed_entry_forwards_stdio_and_preserves_shared_shims() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("agent entry {}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let exe = dir.join("pwshd.exe");
    let program = dir.join("agy.exe");
    let shims = dir.join("shims");
    let entry = shims.join("pwshd-agy.exe");
    let config = entry.with_extension("json");
    fs::copy(env!("CARGO_BIN_EXE_pwshd"), &exe).unwrap();

    // Use a real stdin filter as a stand-in for an ACP server, without an
    // installed CLI, account or network. Only the installer knows its path.
    let system = PathBuf::from(env::var_os("SystemRoot").unwrap()).join("System32");
    fs::copy(system.join("findstr.exe"), &program).unwrap();
    let install = || {
        Command::new(&exe)
            .args(["install", "agy"])
            .arg(&program)
            .output()
            .unwrap()
    };
    let uninstall = || {
        Command::new(&exe)
            .args(["uninstall", "agy"])
            .output()
            .unwrap()
    };
    let first = install();
    assert!(first.status.success(), "{first:?}");
    assert!(
        String::from_utf8(first.stdout)
            .unwrap()
            .contains("pwshd-agy.exe")
    );
    assert!(config.is_file());

    // Cargo replaces the main executable on upgrade, leaving the old links.
    fs::remove_file(&exe).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_pwshd"), &exe).unwrap();
    assert!(install().status.success());
    assert!(is_same_file(&entry, &exe).unwrap());

    let expected = Command::new(&program).arg("--version").output().unwrap();
    let probe = Command::new(&entry).arg("--version").output().unwrap();
    assert_eq!(probe.status, expected.status);
    assert_eq!(probe.stdout, expected.stdout);
    assert_eq!(probe.stderr, expected.stderr);

    let mut child = Command::new(&entry)
        .env("PATH", &system)
        .arg("/C:two words")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let message = b"{\"message\":\"two words\"}\r\n";
    child.stdin.take().unwrap().write_all(message).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, message);

    assert!(uninstall().status.success());
    assert!(uninstall().status.success());
    assert!(!entry.exists() && !config.exists());
    for name in ["pwsh.exe", "powershell.exe", ".pwshd-owner"] {
        assert!(is_same_file(&exe, shims.join(name)).unwrap());
    }
    fs::write(&entry, "unrelated").unwrap();
    assert!(!install().status.success());
    assert!(!uninstall().status.success());
    assert_eq!(fs::read_to_string(entry).unwrap(), "unrelated");
    fs::remove_dir_all(dir).unwrap();
}
