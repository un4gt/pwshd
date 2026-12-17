mod antigravity;
mod codex;

use std::env;
use std::ffi::{OsStr, OsString};
use std::hash::DefaultHasher;
use std::io;
use std::path::Path;
use std::process::Command;

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::HANDLE;

use crate::security;
pub use codex::CODEX_PATH;

pub const LAUNCHER: &str = "PWSHD_AGENT_LAUNCHER";
pub const AGENTS: &[&dyn Agent] = &[&codex::Codex, &antigravity::Antigravity];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pool {
    Daemon,
    Launcher,
}

pub trait Agent: Sync {
    fn command(&self) -> &'static str;
    fn context(&self) -> Context;
    fn conversation_var(&self) -> &'static str;

    // For clients that accept only an executable path and supply their own arguments.
    fn entry_name(&self) -> Option<&'static str> {
        None
    }

    fn restricted_context(&self) -> Context {
        Context::Restricted
    }

    fn configure(&self, cmd: &mut Command, shim: &Path) -> anyhow::Result<()> {
        prepend_shims(cmd, shim)
    }

    fn pool(&self) -> Pool {
        Pool::Daemon
    }

    fn hash_scope(&self, _hash: &mut DefaultHasher) {}

    // Opt in only for a recognized per-command job with equivalent permissions.
    fn job_session(&self, _established: bool) -> Option<OsString> {
        None
    }

    fn check_launcher_job(&self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "不支持启动器进程池",
        ))
    }
}

pub fn find(name: &OsStr) -> Option<&'static dyn Agent> {
    AGENTS
        .iter()
        .copied()
        .find(|agent| name.eq_ignore_ascii_case(agent.command()))
}

pub fn prepend_shims(cmd: &mut Command, shim: &Path) -> anyhow::Result<()> {
    let path = env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(shim.parent().unwrap().to_path_buf()).chain(env::split_paths(&path));
    cmd.env("PATH", env::join_paths(dirs)?);
    Ok(())
}

// This value only routes the request. Both pipe endpoints also verify the
// process relationship, file identity, logon session and token independently.
pub fn launcher_pid() -> anyhow::Result<Option<u32>> {
    let Some(value) = env::var_os(LAUNCHER) else {
        return Ok(None);
    };
    let (command, pid) = value
        .to_str()
        .and_then(|s| s.split_once(':'))
        .context("代理启动器参数无效")?;
    let agent = find(OsStr::new(command))
        .filter(|a| a.pool() == Pool::Launcher)
        .context("未知的代理启动器")?;
    agent.check_launcher_job()?;
    Ok(Some(pid.parse()?))
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Context {
    Terminal,
    Restricted,
    Codex,
    CodexSandbox,
    Antigravity,
}

impl Context {
    pub fn current() -> io::Result<Self> {
        let restricted = security::is_restricted()?;
        if let Some(agent) = AGENTS.iter().find(|agent| {
            agent.pool() == Pool::Daemon
                && env::var_os(agent.conversation_var()).is_some_and(|id| !id.is_empty())
        }) {
            return Ok(if restricted {
                agent.restricted_context()
            } else {
                agent.context()
            });
        }
        Ok(if restricted {
            Self::Restricted
        } else {
            Self::Terminal
        })
    }

    pub fn hosted(self) -> bool {
        AGENTS
            .iter()
            .any(|agent| agent.pool() == Pool::Launcher && agent.context() == self)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Terminal => "Terminal",
            Self::Restricted => "Restricted",
            Self::Codex => "Codex",
            Self::CodexSandbox => "Codex Sandbox",
            Self::Antigravity => "Antigravity",
        }
    }
}

pub fn hash_scope(hash: &mut DefaultHasher) {
    for agent in AGENTS {
        agent.hash_scope(hash);
    }
}

pub fn check_job(
    pid: u32,
    peer: HANDLE,
    server_parent: Option<&mut Option<usize>>,
) -> io::Result<()> {
    let established = server_parent
        .as_ref()
        .is_some_and(|parent| parent.is_some());
    let Some(agent) = AGENTS
        .iter()
        .find(|agent| agent.job_session(established).is_some())
    else {
        return security::check_job(pid).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("{err}, {}", job_info().unwrap_or_default()),
            )
        });
    };
    if let Some(launcher) = server_parent {
        let parent = security::parent_pid(peer)?;
        if let Some(expected) = *launcher {
            if parent != expected && security::check_job(pid).is_err() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{} 父进程不匹配 ({expected}, {parent})",
                        agent.context().label()
                    ),
                ));
            }
        } else {
            // Only the original job can establish the launcher's identity.
            security::check_job(pid)?;
            *launcher = Some(parent);
        }
    }
    Ok(())
}

pub fn job_info() -> io::Result<String> {
    if !security::in_job()? {
        return Ok("无".into());
    }
    let session = AGENTS
        .iter()
        .find(|agent| agent.job_session(false).is_some())
        .map_or("无", |agent| agent.context().label());
    Ok(format!(
        "LimitFlags={:#x}, 会话隔离={session}",
        security::job_flags()?
    ))
}
