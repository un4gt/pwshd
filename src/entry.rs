//! Standalone launchers for clients whose binary path cannot include arguments.
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process;

use anyhow::{Context, Result, ensure};
use same_file::is_same_file;
use serde::{Deserialize, Serialize};

use crate::agents::{AGENTS, Agent};
use crate::launcher;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    pwshd_agent: String,
    program: PathBuf,
    powershell: PathBuf,
}

pub fn identify(exe: &Path) -> Option<&'static dyn Agent> {
    let name = exe.file_name()?;
    AGENTS.iter().copied().find(|agent| {
        agent
            .entry_name()
            .is_some_and(|entry| name.eq_ignore_ascii_case(entry))
    })
}

fn read(path: &Path) -> Result<Entry> {
    let config = path.with_extension("json");
    ensure!(
        !config.is_symlink(),
        "{} 是符号链接，已保留",
        config.display()
    );
    let data = fs::read(&config).with_context(|| format!("无法读取 {}", config.display()))?;
    let entry: Entry =
        serde_json::from_slice(&data).with_context(|| format!("无法识别 {}", config.display()))?;
    let agent = identify(path).context("未知代理入口")?;
    ensure!(entry.pwshd_agent == agent.command(), "代理配置不匹配");
    Ok(entry)
}

fn check_owner(path: &Path) -> Result<()> {
    ensure!(
        launcher::owned_link(path),
        "{} 不属于本安装，已保留",
        path.display()
    );
    Ok(())
}

impl Entry {
    fn validate(&self, exe: &Path) -> Result<()> {
        for path in [&self.program, &self.powershell] {
            ensure!(
                path.is_absolute() && path.is_file(),
                "请检查程序路径 {}",
                path.display()
            );
            ensure!(!launcher::is_proxy(exe, path)?, "程序路径指向了代理本身");
        }
        let expected = format!("{}.exe", self.pwshd_agent);
        ensure!(
            self.program
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case(&expected)),
            "请选择原版 {expected}"
        );
        Ok(())
    }

    fn write(&self, config: &Path) -> Result<()> {
        // A concurrent version probe must see either the old or the new config.
        let data = serde_json::to_vec_pretty(self)?;
        let temp = config.with_extension(format!("{}.tmp", process::id()));
        let mut file = fs::File::create_new(&temp)?;
        let write = file.write_all(&data);
        drop(file);
        if let Err(err) = write.and_then(|()| fs::rename(&temp, config)) {
            let _ = fs::remove_file(&temp);
            return Err(err.into());
        }
        Ok(())
    }
}

pub fn install(
    exe: &Path,
    agent: &dyn Agent,
    path: &Path,
    program: Option<&OsString>,
) -> Result<()> {
    let program = match program {
        Some(path) => PathBuf::from(path),
        None => which::which(format!("{}.exe", agent.command())).with_context(|| {
            format!("找不到 {}.exe，请在安装命令后指定完整路径", agent.command())
        })?,
    };
    let entry = Entry {
        pwshd_agent: agent.command().to_owned(),
        program: std::path::absolute(program)?,
        powershell: launcher::real_shell(exe)?,
    };
    entry.validate(exe)?;
    let config = path.with_extension("json");
    let installed = path.try_exists()?;
    if installed || path.is_symlink() {
        check_owner(path)?;
    }
    if config.try_exists()? || config.is_symlink() {
        ensure!(installed, "{} 已存在，未覆盖", config.display());
        read(path)?;
    }
    launcher::prepare_shims(exe)?;
    if installed {
        ensure!(is_same_file(exe, path)?, "代理更新失败");
    } else {
        fs::hard_link(exe, path)?;
    }
    if let Err(err) = entry.write(&config) {
        if !installed {
            let _ = fs::remove_file(path);
        }
        return Err(err).with_context(|| format!("无法保存 {}", config.display()));
    }
    println!("原版程序  {}", entry.program.display());
    println!("请将下列完整路径填入客户端的 Binary path，无需添加参数");
    println!("{}", path.display());
    Ok(())
}

pub fn uninstall(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        println!("未安装 {}", path.display());
        return Ok(());
    }
    check_owner(path)?;
    let config = path.with_extension("json");
    let configured = config.try_exists()? || config.is_symlink();
    if configured {
        read(path)?;
    }
    fs::remove_file(path).context("请先关闭使用此代理的客户端")?;
    if configured {
        fs::remove_file(config)?;
    }
    println!(
        "已移除 {}，请在客户端恢复原来的 Binary path",
        path.display()
    );
    Ok(())
}

fn load(exe: &Path) -> Result<Entry> {
    check_owner(exe)?;
    let entry = read(exe)?;
    entry.validate(exe)?;
    for name in ["pwsh.exe", "powershell.exe"] {
        ensure!(
            launcher::owned_link(&exe.with_file_name(name)),
            "{name} 代理已失效，请重新安装"
        );
    }
    Ok(entry)
}

pub fn run(exe: &Path, agent: &dyn Agent, args: &[OsString]) -> Result<i32> {
    let entry = load(exe)?;
    let shim = exe.with_file_name("pwsh.exe");
    launcher::launch_program(&entry.program, &entry.powershell, &shim, Some(agent), args)
}

pub fn doctor(exe: &Path, path: &Path) {
    if !path.exists() {
        return;
    }
    let check = load(path).and_then(|entry| {
        ensure!(is_same_file(exe, path)?, "入口仍指向旧版，请重新安装");
        Ok(entry)
    });
    match check {
        Ok(entry) => println!(
            "Binary path  {} → {}",
            path.display(),
            entry.program.display()
        ),
        Err(err) => println!("Binary path  {} ({err:#})", path.display()),
    }
}
