mod daemon;
mod ipc;
mod launcher;
mod security;
mod worker;

use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Write};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::{self, Command};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, GetFileType};

use ipc::{Invocation, Request};

const HELP: &str = "\
pwshd - 常驻 PowerShell 7
  pwshd [-NoProfile] -Command <命令>
  pwshd run <程序> [参数...]
  pwshd install codex | uninstall codex
  pwshd start | stop | restart | status | stats | doctor";

fn main() {
    let code = run().unwrap_or_else(|err| {
        eprintln!("pwshd: {err:#}");
        1
    });
    process::exit(code);
}

fn run() -> Result<i32> {
    let exe = env::current_exe()?;
    let args: Vec<_> = env::args_os().skip(1).collect();
    let action = args.first().and_then(|s| s.to_str()).unwrap_or("");
    if action == "--pwshd-serve" && args.len() == 1 {
        daemon::serve(launcher::real_shell(&exe)?)?;
        return Ok(0);
    }
    let name = exe
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .to_ascii_lowercase();
    let shim = matches!(name.as_str(), "pwsh" | "powershell");
    if !shim && (args.is_empty() || matches!(action, "--help" | "-h")) {
        println!("{HELP}");
        return Ok(0);
    }
    if !shim && matches!(action, "-V" | "--version") {
        println!("pwshd {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    let real = launcher::real_shell(&exe)?;
    if shim || action.starts_with('-') {
        return proxy(&real, &args);
    }
    match action {
        "run" => launcher::launch(&exe, &real, &args[1..]),
        "install" | "uninstall" if args.len() == 2 && args[1] == "codex" => {
            launcher::configure(&exe, &real, action)
        }
        "doctor" if args.len() == 1 => {
            launcher::doctor(&exe, &real);
            manage(&real, "status")
        }
        "start" | "stop" | "restart" | "status" | "stats" if args.len() == 1 => {
            manage(&real, action)
        }
        _ => bail!("参数无效\n{HELP}"),
    }
}

fn invocation(args: &[OsString]) -> Option<Invocation> {
    let stdin = io::stdin();
    if env::var_os("PWSHD_BYPASS").is_some()
        || unsafe { GetFileType(stdin.as_raw_handle()) } == FILE_TYPE_DISK
        || ipc::available(&stdin).is_ok_and(|bytes| bytes > 0)
    {
        return None;
    }
    let mut profile = env::var_os("PWSHD_NO_PROFILE").is_none();
    for (index, arg) in args.iter().enumerate() {
        match arg.to_str()?.to_ascii_lowercase().as_str() {
            "-nologo" | "-noninteractive" | "-noni" => {}
            "-noprofile" | "-nop" => profile = false,
            "-command" | "-c" => {
                let command = args[index + 1..]
                    .join(std::ffi::OsStr::new(" "))
                    .into_string()
                    .ok()?;
                let lower = command.to_ascii_lowercase();
                if command.is_empty()
                    || command.trim() == "-"
                    || lower.contains("$input")
                    || lower.contains("read-host")
                    || lower.contains("start-process")
                    || lower.contains("start-job")
                    || lower.contains("start-threadjob")
                    || lower.contains("::readline(")
                    || lower.contains("::in.")
                {
                    return None;
                }
                let environment = env::vars_os()
                    // Windows includes hidden entries such as =C: that .NET
                    // omits from GetEnvironmentVariables and rejects on write.
                    .filter(|(key, _)| !key.as_encoded_bytes().starts_with(b"="))
                    .map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
                    .collect::<Option<Vec<_>>>()?;
                return Some(Invocation {
                    command,
                    cwd: env::current_dir()
                        .ok()?
                        .into_os_string()
                        .into_string()
                        .ok()?,
                    environment,
                    profile,
                    session: env::var("PWSHD_SESSION").ok().filter(|s| !s.is_empty()),
                });
            }
            _ => return None,
        }
    }
    None
}

fn proxy(real: &Path, args: &[OsString]) -> Result<i32> {
    let request = invocation(args);
    let session = request.as_ref().is_some_and(|call| call.session.is_some());
    if let Some(call) = request {
        let prepare = || -> Result<_> {
            let data = ipc::encode(&Request::Execute(call))?;
            let pipe = open(&ipc::name(real)?, Some(real))?;
            Ok((pipe, data))
        };
        match prepare() {
            Ok((pipe, data)) => {
                if let Some(code) =
                    ipc::exchange(pipe, &data).context("与服务失去连接，未重试命令")?
                {
                    return Ok(code);
                }
            }
            Err(err) if session => return Err(err),
            Err(err) if env::var_os("PWSHD_DEBUG").is_some() => {
                eprintln!("pwshd: 已回退到原生 PowerShell，{err:#}");
                if let Ok(info) = security::job_info() {
                    eprintln!("pwshd: Job {info}");
                }
            }
            Err(_) => {}
        }
    } else if let Ok(name) = ipc::name(real)
        && let Ok(pipe) = ipc::connect(&name)
    {
        let _ = ipc::exchange(pipe, &ipc::encode(&Request::Fallback)?);
    }
    let status = Command::new(real).args(args).status()?;
    Ok(status.code().unwrap_or(1))
}

fn open(name: &str, start: Option<&Path>) -> Result<File> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut launched = false;
    loop {
        match ipc::connect(name) {
            Ok(pipe) => return Ok(pipe),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if !launched {
                    let Some(real) = start else {
                        return Err(err.into());
                    };
                    launcher::start_server(real)?;
                    launched = true;
                }
            }
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {}
            Err(err) => return Err(err.into()),
        }
        ensure!(Instant::now() < deadline, "等待 pwshd 管道超时");
        thread::sleep(Duration::from_millis(5));
    }
}

fn manage(real: &Path, action: &str) -> Result<i32> {
    if action == "restart" && manage(real, "stop")? != 0 {
        return Ok(1);
    }
    let name = ipc::name(real)?;
    let start = matches!(action, "start" | "restart");
    let pipe = match open(&name, start.then_some(real)) {
        Ok(pipe) => pipe,
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            println!("pwshd 未运行");
            return Ok(0);
        }
        Err(err) => return Err(err),
    };
    let request = match action {
        "stop" => Request::Stop,
        "stats" => Request::Stats,
        _ => Request::Status,
    };
    io::stdout().flush()?;
    let code = ipc::exchange(pipe, &ipc::encode(&request)?)?.unwrap_or(1);
    if action == "stop" && code == 0 {
        let deadline = Instant::now() + Duration::from_secs(5);
        while ipc::connect(&name).is_ok() {
            ensure!(Instant::now() < deadline, "等待服务停止超时");
            thread::sleep(Duration::from_millis(25));
        }
        println!("pwshd 已停止");
    }
    Ok(code)
}
