#![cfg(windows)]

use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct TestInstall {
    exe: PathBuf,
}

impl TestInstall {
    fn new() -> Self {
        // A separate file identity prevents stop --all from reaching other installations.
        let exe = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("instances-{}.exe", std::process::id()));
        fs::copy(env!("CARGO_BIN_EXE_pwshd"), &exe).unwrap();
        Self { exe }
    }

    fn command(&self, scope: &str) -> Command {
        let mut command = Command::new(&self.exe);
        command
            .env_remove("PWSHD_SESSION")
            .env_remove("PWSHD_BYPASS")
            .env_remove("CODEX_THREAD_ID")
            .env("CODEX_SANDBOX", scope);
        command
    }

    fn run(&self, scope: &str, args: &[&str]) -> String {
        let output = self.command(scope).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for TestInstall {
    fn drop(&mut self) {
        let _ = self.command("a").args(["stop", "--all"]).output();
        let _ = fs::remove_file(&self.exe);
    }
}

#[test]
fn visible_instances_keep_separate_stats_and_protect_active_commands() {
    let install = TestInstall::new();
    let script = ["-NoProfile", "-Command", "$PID"];
    let worker = install.run("a", &script);
    assert_eq!(worker, install.run("a", &script));
    assert_ne!(worker, install.run("b", &script));
    install.run("b", &["-Version"]);

    let current = install.run("a", &["stats", "--current"]);
    assert!(current.contains("Instances 1"));
    assert!(current.contains("Commands 2  Reuse 1 (50.0%)"));
    let pid = current
        .lines()
        .next()
        .unwrap()
        .strip_prefix("pwshd PID ")
        .unwrap();
    let filtered = install.run("b", &["stats", "--pid", pid]);
    assert!(filtered.contains("Commands 2  Reuse 1 (50.0%)"));
    assert!(filtered.contains("Fallback 0"));

    let all = install.run("a", &["stats"]);
    assert!(all.contains("Instances 2"));
    assert!(all.contains("Commands 3  Reuse 1 (33.3%)"));
    assert!(all.contains("Fallback 1"));
    assert!(all.contains("启动方式或参数不支持常驻执行"));
    assert!(
        install
            .run("b", &["status", "--all"])
            .contains("Workers 2/8")
    );

    let pipe = fs::read_dir(r"\\.\pipe\")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with("pwshd-metrics-") && name.ends_with(&format!("-{pid}"))
        })
        .unwrap();
    let write = fs::OpenOptions::new().write(true).open(pipe);
    assert_eq!(write.unwrap_err().kind(), io::ErrorKind::PermissionDenied);

    // Hold the busy worker until stop returns, independent of machine speed.
    let release = install.exe.with_extension("release");
    let mut active = install
        .command("a")
        .env("PWSHD_TEST_RELEASE", &release)
        .args([
            "-NoProfile",
            "-Command",
            r#"
            [Console]::WriteLine('ready')
            $watch = [Diagnostics.Stopwatch]::StartNew()
            while (![IO.File]::Exists($env:PWSHD_TEST_RELEASE)) {
                if ($watch.Elapsed.TotalSeconds -gt 10) { throw 'timeout' }
                Start-Sleep -Milliseconds 20
            }
        "#,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(active.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    let stopped = install
        .command("b")
        .args(["stop", "--all"])
        .output()
        .unwrap();
    fs::write(&release, []).unwrap();
    let status = active.wait().unwrap();
    fs::remove_file(release).unwrap();

    assert_eq!(stopped.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&stopped.stderr).contains("仍有命令在执行"));
    assert!(status.success());
    assert!(
        install
            .run("b", &["status"])
            .contains(&format!("pwshd PID {pid}"))
    );
    assert_eq!(worker, install.run("a", &script));
    install.run("a", &["stop", "--all"]);
    assert!(install.run("a", &["status"]).contains("未发现可见"));
    let missing = install
        .command("a")
        .args(["stats", "--pid", pid])
        .output()
        .unwrap();
    assert!(!missing.status.success());
}
