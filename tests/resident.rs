#![cfg(windows)]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[test]
fn redirected_cold_start_and_worker_reuse() {
    // Give the test its own file identity and therefore its own pipe and pool.
    let exe =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("test-{}.exe", std::process::id()));
    fs::copy(env!("CARGO_BIN_EXE_pwshd"), &exe).unwrap();
    let invoke = |script: &str| -> Output {
        Command::new(&exe)
            .env_remove("PWSHD_SESSION")
            .env_remove("PWSHD_BYPASS")
            .env_remove("PWSHD_LEAK")
            .args(["-NoProfile", "-Command", script])
            .output()
            .unwrap()
    };

    // The daemon must not inherit the caller's stdout pipe and keep it open.
    let (send, receive) = mpsc::channel();
    let first = thread::scope(|scope| {
        scope.spawn(|| {
            let _ = send.send(invoke(
                "$global:sentinel = 42; $env:PWSHD_LEAK = 'bad'; $PID",
            ));
        });
        let result = receive.recv_timeout(Duration::from_secs(10));
        if result.is_err() {
            let _ = Command::new(&exe).arg("stop").output();
        }
        result.unwrap()
    });
    let second = invoke("if ($sentinel -or $env:PWSHD_LEAK -eq 'bad') { throw 'leak' }; $PID");
    let failure = invoke("throw 'worker error'");
    let syntax = invoke("'must not run'; $unfinished =");
    let exit = invoke("exit 42");
    let recovered = invoke("'recovered'");
    let stop = Command::new(&exe).arg("stop").output().unwrap();
    let _ = fs::remove_file(&exe);

    assert!(stop.status.success());
    assert!(first.status.success() && second.status.success());
    assert!(!first.stdout.is_empty());
    assert_eq!(first.stdout, second.stdout);
    assert_eq!(failure.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&failure.stderr).contains("worker error"));
    assert_eq!(syntax.status.code(), Some(1));
    assert!(syntax.stdout.is_empty());
    assert!(!syntax.stderr.is_empty());
    assert_eq!(exit.status.code(), Some(42));
    assert!(recovered.status.success());
    assert_eq!(
        String::from_utf8_lossy(&recovered.stdout).trim(),
        "recovered"
    );
}
