mod agents;
mod daemon;
mod entry;
mod ipc;
mod launcher;
mod registry;
mod report;
mod security;
mod worker;

use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::process::{self, Command};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, WAIT_FAILED, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, GetFileType};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

use ipc::{FallbackReason, Invocation, Request};

const HELP: &str = "\
pwshd - 常驻 PowerShell 7
  pwshd [-NoProfile] -Command <命令>
  pwshd run <程序> [参数...]
  pwshd run agy [参数...]    为 Antigravity CLI 启动独立的 Worker 池
  pwshd install codex | uninstall codex
  pwshd install agy [agy.exe 路径] | uninstall agy
  pwshd start | restart | stop [--all] | doctor
  pwshd status [--all | --current | --pid <PID>]
  pwshd stats  [--all | --current | --pid <PID>]";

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
    // ACP clients also probe --version and --help. Forward every argument
    // before interpreting any pwshd flags, and keep stdout for the agent.
    if let Some(agent) = entry::identify(&exe) {
        return entry::run(&exe, agent, &args);
    }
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
    if shim || action.starts_with('-') {
        if shim && env::var_os(agents::LAUNCHER).is_some() && security::in_app_container()? {
            return launcher::forward_native(&exe, &args);
        }
        let real = launcher::real_shell(&exe).context("定位真实 PowerShell 失败")?;
        return proxy(&real, &args, shim);
    }
    if matches!(action, "status" | "stats") {
        let pid = match &args[1..] {
            [] => None,
            [flag] if flag == "--all" => None,
            [flag] if flag == "--current" => return manage(&launcher::real_shell(&exe)?, action),
            [flag, value] if flag == "--pid" => {
                let pid = value
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                    .filter(|&n| n > 0)
                    .context("--pid 需要一个正整数")?;
                Some(pid)
            }
            _ => bail!("参数无效\n{HELP}"),
        };
        print!(
            "{}",
            report::render(&registry::discover(pid)?, action == "stats")
        );
        return Ok(0);
    }
    if action == "stop" && matches!(&args[1..], [flag] if flag == "--all") {
        return stop_all();
    }
    if matches!(action, "install" | "uninstall") {
        if args.len() == 2 && args[1] == "codex" {
            return launcher::configure_codex(&exe, action);
        }
        let agent = args
            .get(1)
            .and_then(|name| agents::find(name))
            .context(HELP)?;
        let name = agent.entry_name().context(HELP)?;
        let path = launcher::shims(&exe).join(name);
        match (action, &args[2..]) {
            ("install", [] | [_]) => entry::install(&exe, agent, &path, args.get(2))?,
            ("uninstall", []) => entry::uninstall(&path)?,
            _ => bail!("参数无效\n{HELP}"),
        }
        return Ok(0);
    }
    let real = launcher::real_shell(&exe)?;
    match action {
        "run" => launcher::launch(&exe, &real, &args[1..]),
        "doctor" if args.len() == 1 => {
            launcher::doctor(&exe, &real);
            let rows = registry::discover(None)?;
            let key = ipc::key(&real)?;
            if !rows.is_empty() && !rows.iter().any(|row| row.key == key) {
                println!("当前环境没有匹配的服务，以下实例位于其他环境。");
            }
            if rows.iter().all(|row| row.shim_calls == 0) {
                println!(
                    "可见实例中尚未记录代理执行。请在 Codex 或 Antigravity CLI 中串行运行两次 Get-Variable PID -ValueOnly。"
                );
            }
            print!("{}", report::render(&rows, true));
            Ok(0)
        }
        "start" | "stop" | "restart" if args.len() == 1 => manage(&real, action),
        _ => bail!("参数无效\n{HELP}"),
    }
}

fn invocation(args: &[OsString], shim: bool) -> Result<Invocation, FallbackReason> {
    use FallbackReason::*;
    if env::var_os("PWSHD_BYPASS").is_some() {
        return Err(Bypass);
    }
    let stdin = io::stdin();
    if unsafe { GetFileType(stdin.as_raw_handle()) } == FILE_TYPE_DISK
        || ipc::available(&stdin).is_ok_and(|bytes| bytes > 0)
    {
        return Err(Input);
    }
    let mut profile = env::var_os("PWSHD_NO_PROFILE").is_none();
    for (index, arg) in args.iter().enumerate() {
        match arg
            .to_str()
            .ok_or(Environment)?
            .to_ascii_lowercase()
            .as_str()
        {
            "-nologo" | "-noninteractive" | "-noni" => {}
            "-noprofile" | "-nop" => profile = false,
            "-command" | "-c" => {
                let command = args[index + 1..]
                    .join(std::ffi::OsStr::new(" "))
                    .into_string()
                    .map_err(|_| Environment)?;
                let lower = command.to_ascii_lowercase();
                if command.is_empty()
                    || command.trim() == "-"
                    || lower.contains("$input")
                    || lower.contains("read-host")
                    || lower.contains("::readline(")
                    || lower.contains("::in.")
                {
                    return Err(Input);
                }
                if lower.contains("start-process")
                    || lower.contains("start-job")
                    || lower.contains("start-threadjob")
                {
                    return Err(Background);
                }
                let environment = env::vars_os()
                    // .NET cannot set Windows drive directory entries such as =C:.
                    .filter(|(key, _)| !key.as_encoded_bytes().starts_with(b"="))
                    .map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
                    .collect::<Option<Vec<_>>>()
                    .ok_or(Environment)?;
                let cwd = env::current_dir()
                    .map_err(|_| Environment)?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| Environment)?;
                return Ok(Invocation {
                    shim,
                    command,
                    cwd,
                    environment,
                    profile,
                    session: env::var("PWSHD_SESSION").ok().filter(|s| !s.is_empty()),
                });
            }
            _ => return Err(Unsupported),
        }
    }
    Err(Unsupported)
}

fn proxy(real: &Path, args: &[OsString], shim: bool) -> Result<i32> {
    let connect = |start: bool| -> Result<File> {
        if shim && let Some(pid) = agents::launcher_pid()? {
            return open(&ipc::name(ipc::launcher_key(pid)?), Target::Launcher(pid));
        }
        let name = ipc::name(ipc::key(real)?);
        if start {
            open(&name, Target::Start(real))
        } else {
            Ok(ipc::connect(&name, None)?)
        }
    };
    let fallback = match invocation(args, shim) {
        Ok(call) => {
            let session = call.session.is_some();
            let prepare = || -> Result<_> {
                let data = ipc::encode(&Request::Execute(call))?;
                let pipe = connect(true)?;
                Ok((pipe, data))
            };
            match prepare() {
                Ok((pipe, data)) => {
                    if let Some(code) =
                        ipc::exchange(pipe, &data).context("与服务失去连接，未重试命令")?
                    {
                        return Ok(code);
                    }
                    FallbackReason::QueueFull.label().to_owned()
                }
                Err(err) if session => return Err(err),
                Err(err) => format!("准备请求或连接服务失败: {err:#}"),
            }
        }
        Err(reason) => {
            if let Ok(pipe) = connect(false) {
                let _ = ipc::exchange(pipe, &ipc::encode(&Request::Fallback(reason))?);
            }
            reason.label().to_owned()
        }
    };
    if env::var_os("PWSHD_DEBUG").is_some() {
        eprintln!("pwshd: 已回退到原生 PowerShell，{fallback}");
    }
    let status = Command::new(real)
        .args(args)
        .status()
        .context("启动原生 PowerShell 失败")?;
    Ok(status.code().unwrap_or(1))
}

enum Target<'a> {
    Existing,
    Start(&'a Path),
    Launcher(u32),
}

fn open(name: &str, target: Target<'_>) -> Result<File> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut launched = false;
    let launcher_pid = match target {
        Target::Launcher(pid) => Some(pid),
        _ => None,
    };
    loop {
        match ipc::connect(name, launcher_pid) {
            Ok(pipe) => return Ok(pipe),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if !launched {
                    let Target::Start(real) = target else {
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
    let name = ipc::name(ipc::key(real)?);
    let target = if matches!(action, "start" | "restart") {
        Target::Start(real)
    } else {
        Target::Existing
    };
    let pipe = match open(&name, target) {
        Ok(pipe) => pipe,
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            println!("当前环境的 pwshd 未运行。使用 pwshd status 查看其他可见实例。");
            return Ok(0);
        }
        Err(err) => return Err(err),
    };
    if action == "stop" {
        let code = stop_server(pipe, None)?;
        if code == 0 {
            println!("pwshd 已停止");
        }
        return Ok(code);
    }
    let request = match action {
        "start" | "restart" => Request::Start,
        "stats" => Request::Stats,
        _ => Request::Status,
    };
    Ok(ipc::exchange(pipe, &ipc::encode(&request)?)?.unwrap_or(1))
}

fn stop_all() -> Result<i32> {
    let rows = registry::discover(None)?;
    if rows.is_empty() {
        println!("未发现可见的 pwshd 实例。");
        return Ok(0);
    }
    let mut failures = 0;
    for row in rows {
        if row.context.hosted() {
            eprintln!(
                "PID {} 随 {} CLI 退出，已保留",
                row.pid,
                row.context.label()
            );
            failures += 1;
            continue;
        }
        // Discovery grants no control rights. Authenticate each connection.
        let result = open(&ipc::name(row.key), Target::Existing)
            .and_then(|pipe| stop_server(pipe, Some(row.pid)));
        match result {
            Ok(0) => println!("PID {} 已停止", row.pid),
            Ok(_) => {
                eprintln!("PID {} 拒绝停止", row.pid);
                failures += 1;
            }
            Err(err) => {
                eprintln!("PID {} 未停止: {err:#}", row.pid);
                failures += 1;
            }
        }
    }
    Ok(i32::from(failures > 0))
}

fn stop_server(pipe: File, expected_pid: Option<u32>) -> Result<i32> {
    let pid = ipc::server_pid(&pipe)?;
    if let Some(expected) = expected_pid {
        ensure!(pid == expected, "实例已更换");
    }
    // Wait on this process, even if a replacement takes over the pipe name.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error()).context("无法等待服务退出");
    }
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    let code = ipc::exchange(pipe, &ipc::encode(&Request::Stop)?)?.unwrap_or(1);
    if code == 0 {
        match unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) } {
            WAIT_OBJECT_0 => {}
            WAIT_FAILED => return Err(io::Error::last_os_error().into()),
            _ => bail!("等待服务停止超时"),
        }
    }
    Ok(code)
}
