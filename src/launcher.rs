use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};

use anyhow::{Context, Result, bail, ensure};
use same_file::is_same_file;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
};

use crate::agents::{self, CODEX_PATH, Pool};
use crate::daemon;
const REAL: &str = "PWSHD_REAL_PWSH";

pub fn start_server(real: &Path) -> io::Result<()> {
    let exe: Vec<_> = env::current_exe()?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let dir: Vec<_> = real
        .parent()
        .unwrap()
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let mut args: Vec<_> = "pwshd --pwshd-serve".encode_utf16().chain([0]).collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // Windows Command::spawn inherits unrelated inheritable handles even with
    // Stdio::null(). A retained write end prevents the first caller seeing EOF.
    // Disable handle inheritance while retaining the caller's token and job.
    unsafe {
        if CreateProcessW(
            exe.as_ptr(),
            args.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_NO_WINDOW,
            null(),
            dir.as_ptr(),
            &startup,
            &mut info,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        CloseHandle(info.hThread);
        CloseHandle(info.hProcess);
    }
    Ok(())
}

fn user_setting(key: &str, value: &str) -> Option<OsString> {
    let key: Vec<_> = key.encode_utf16().chain([0]).collect();
    let value: Vec<_> = value.encode_utf16().chain([0]).collect();
    let mut buffer = vec![0u16; 32768];
    let mut size = (buffer.len() * 2) as u32;
    let error = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if error != 0 || size < 2 {
        return None;
    }
    Some(OsString::from_wide(&buffer[..size as usize / 2 - 1]))
}

pub fn is_proxy(exe: &Path, path: &Path) -> io::Result<bool> {
    let marker = path.with_file_name(".pwshd-owner");
    Ok(is_same_file(exe, path)? || (marker.is_file() && is_same_file(path, marker)?))
}

// The launcher has already resolved the real executable before prepending
// the shims. AppContainer may only execute the shim and cannot inspect it.
// Forward once, without connecting to any pool or changing the caller's token.
pub fn forward_native(exe: &Path, args: &[OsString]) -> Result<i32> {
    let real = env::var_os(REAL)
        .map(PathBuf::from)
        .context("缺少原生 PowerShell 路径")?;
    ensure!(
        real.is_absolute() && real != exe,
        "无效的原生 PowerShell 路径"
    );
    let status = Command::new(real)
        .env_remove(agents::LAUNCHER)
        .args(args)
        .status()?;
    Ok(status.code().unwrap_or(1))
}

pub fn real_shell(exe: &Path) -> Result<PathBuf> {
    if let Some(path) = env::var_os(REAL) {
        let path = PathBuf::from(path);
        ensure!(
            path.is_absolute() && path.is_file(),
            "{REAL} 必须是有效的绝对路径"
        );
        ensure!(!is_proxy(exe, &path)?, "{REAL} 指向了代理本身");
        return Ok(path);
    }
    let backup = r"Software\pwshd\Codex";
    if let Some(shim) = user_setting(backup, "Shim")
        && is_same_file(exe, shim).unwrap_or(false)
        && let Some(path) = user_setting(backup, "PowerShell").map(PathBuf::from)
        && path.is_absolute()
        && path.is_file()
        && !is_proxy(exe, &path)?
    {
        return Ok(path);
    }
    let path = env::var_os("PATH").unwrap_or_default();
    let mut candidates: Vec<_> = env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("pwsh.exe"))
        .collect();
    if let Some(program_files) = env::var_os("ProgramFiles") {
        candidates.push(PathBuf::from(program_files).join(r"PowerShell\7\pwsh.exe"));
    }
    for path in candidates {
        if path.is_file() && !is_proxy(exe, &path)? {
            return Ok(path);
        }
    }
    bail!("找不到 PowerShell 7，请设置 {REAL} 指向真实的 pwsh.exe")
}

pub fn shims(exe: &Path) -> PathBuf {
    exe.parent().unwrap().join("shims")
}

pub fn owned_link(path: &Path) -> bool {
    let owner = path.with_file_name(".pwshd-owner");
    !owner.is_symlink() && !path.is_symlink() && is_same_file(owner, path).unwrap_or(false)
}

pub fn prepare_shims(exe: &Path) -> Result<PathBuf> {
    let dir = shims(exe);
    fs::create_dir_all(&dir)?;
    // An extra hard link identifies the previous build even after Cargo has
    // replaced pwshd.exe. Never replace an unrelated program in this directory.
    let owner = dir.join(".pwshd-owner");
    ensure!(!owner.is_symlink(), ".pwshd-owner 是符号链接，未覆盖");
    let shells = ["pwsh.exe", "powershell.exe"];
    let installed: Vec<_> = agents::AGENTS
        .iter()
        .filter_map(|agent| agent.entry_name())
        .filter(|name| owned_link(&dir.join(name)))
        .collect();
    // Include installed entries so an interrupted update can resume even
    // after both PowerShell links have already moved to the new build.
    if owner.exists() {
        ensure!(
            is_same_file(&owner, exe)?
                || shells.iter().any(|name| owned_link(&dir.join(name)))
                || !installed.is_empty(),
            "代理目录中的 .pwshd-owner 无法识别，未覆盖"
        );
    }
    for name in shells.into_iter().chain(installed).chain([".pwshd-owner"]) {
        let path = dir.join(name);
        ensure!(!path.is_symlink(), "{} 是符号链接，未覆盖", path.display());
        if let Err(err) = fs::hard_link(exe, &path)
            && !is_same_file(exe, &path).unwrap_or(false)
        {
            if !owned_link(&path) {
                return Err(err)
                    .with_context(|| format!("无法创建硬链接，未覆盖 {}", path.display()));
            }
            let temp = dir.join(format!(".pwshd-{}.new", std::process::id()));
            fs::hard_link(exe, &temp)?;
            if let Err(err) = fs::rename(&temp, &path) {
                let _ = fs::remove_file(&temp);
                return Err(err).context("无法更新代理，请先停止旧版 pwshd");
            }
        }
    }
    Ok(dir.join("pwsh.exe"))
}

pub fn launch(exe: &Path, real: &Path, args: &[OsString]) -> Result<i32> {
    let program = args.first().context("用法: pwshd run <程序> [参数...]")?;
    let program = which::which(program).context("找不到目标程序")?;
    let shim = prepare_shims(exe)?;
    let agent = program.file_stem().and_then(agents::find);
    launch_program(&program, real, &shim, agent, &args[1..])
}

pub fn launch_program(
    program: &Path,
    real: &Path,
    shim: &Path,
    agent: Option<&dyn agents::Agent>,
    args: &[OsString],
) -> Result<i32> {
    let mut cmd = Command::new(program);
    cmd.args(args).env(REAL, real).env_remove(agents::LAUNCHER);
    if let Some(agent) = agent {
        agent.configure(&mut cmd, shim)?;
        if agent.pool() == Pool::Launcher {
            return daemon::run_hosted(cmd, real, agent);
        }
    } else {
        agents::prepend_shims(&mut cmd, shim)?;
    }
    Ok(cmd.status()?.code().unwrap_or(1))
}

pub fn configure_codex(exe: &Path, action: &str) -> Result<i32> {
    let real = real_shell(exe)?;
    let mut cmd = Command::new(&real);
    // Uninstall only restores the Codex registry values. Other agents may
    // still have active clients using the shared PowerShell links.
    if action == "install" {
        cmd.env("PWSHD_SHIM", prepare_shims(exe)?).env(REAL, real);
    }
    let status = cmd
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            include_str!("install.ps1"),
        ])
        .env("PWSHD_ACTION", action)
        .status()?;
    Ok(status.code().unwrap_or(1))
}

pub fn doctor(exe: &Path, real: &Path) {
    let shim = shims(exe).join("pwsh.exe");
    println!("PowerShell  {}", real.display());
    if let Ok(info) = agents::job_info() {
        println!("Windows Job {info}");
    }
    println!(
        "Shim        {}  (硬链接有效: {})",
        shim.display(),
        is_same_file(exe, &shim).unwrap_or(false)
    );
    for agent in agents::AGENTS {
        let program = which::which(agent.command())
            .map_or_else(|_| "未找到".to_owned(), |path| path.display().to_string());
        println!(
            "{:<13}{}  (pwshd run {})",
            agent.context().label(),
            program,
            agent.command()
        );
        if let Some(name) = agent.entry_name() {
            crate::entry::doctor(exe, &shims(exe).join(name));
        }
    }
    let current = env::var_os(CODEX_PATH).unwrap_or_default();
    let user = user_setting("Environment", CODEX_PATH).unwrap_or_default();
    println!("{CODEX_PATH} (当前进程)  {}", current.to_string_lossy());
    println!("{CODEX_PATH} (用户)  {}", user.to_string_lossy());
    if env::var_os("PWSHD_BYPASS").is_some() {
        println!("代理已被 PWSHD_BYPASS 禁用，请移除此变量后重试。");
    } else if is_same_file(&current, exe).unwrap_or(false) {
        println!("当前进程的 Codex 路径指向本安装。");
    } else if is_same_file(&user, exe).unwrap_or(false) {
        println!("用户级配置已生效，当前进程尚未使用，请重新打开终端。");
    } else {
        println!("当前终端的 Codex 未配置本安装的代理，可使用 pwshd run codex 临时接入。");
    }
}
