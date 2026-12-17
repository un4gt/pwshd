use std::env;
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::JobObjects::{
    JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

use crate::security;

pub const CODEX_PATH: &str = "CODEX_POWERSHELL_PATH";

pub fn configure(cmd: &mut Command, shim: &Path) -> anyhow::Result<()> {
    let program = Path::new(cmd.get_program());
    if program
        .file_stem()
        .is_some_and(|name| name.eq_ignore_ascii_case("codex"))
    {
        cmd.env(CODEX_PATH, shim);
    } else {
        let path = env::var_os("PATH").unwrap_or_default();
        let dirs =
            std::iter::once(shim.parent().unwrap().to_path_buf()).chain(env::split_paths(&path));
        cmd.env("PATH", env::join_paths(dirs)?);
    }
    Ok(())
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug)]
pub enum Context {
    Terminal,
    Restricted,
    Codex,
    CodexSandbox,
}

impl Context {
    pub fn current() -> io::Result<Self> {
        let codex = env::var_os("CODEX_THREAD_ID").is_some_and(|id| !id.is_empty());
        Ok(match (codex, security::is_restricted()?) {
            (true, true) => Self::CodexSandbox,
            (true, false) => Self::Codex,
            (false, true) => Self::Restricted,
            (false, false) => Self::Terminal,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Terminal => "Terminal",
            Self::Restricted => "Restricted",
            Self::Codex => "Codex",
            Self::CodexSandbox => "Codex Sandbox",
        }
    }
}

pub fn hash_scope(hash: &mut impl Hasher) {
    codex_thread(false).hash(hash);
    for key in ["CODEX_SANDBOX", "CODEX_SANDBOX_NETWORK_DISABLED"] {
        env::var_os(key).hash(hash);
    }
}

// Codex creates one lifetime job per exec_command. Only group these jobs
// when both sides have the expected restrictions, after token verification.
fn codex_thread(established: bool) -> Option<OsString> {
    let id = env::var_os("CODEX_THREAD_ID").filter(|id| !id.is_empty())?;
    if !security::is_restricted().ok()? {
        return None;
    }
    // Codex clears KILL_ON_JOB_CLOSE after a successful command.
    let flags = security::job_flags().ok()?;
    if flags != (JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK)
        && !(established && flags == JOB_OBJECT_LIMIT_BREAKAWAY_OK)
    {
        return None;
    }
    if security::additional_job_limits().ok()? {
        return None;
    }
    Some(id)
}

pub fn check_job(
    pid: u32,
    peer: HANDLE,
    server_parent: Option<&mut Option<usize>>,
) -> io::Result<()> {
    let established = server_parent
        .as_ref()
        .is_some_and(|parent| parent.is_some());
    if codex_thread(established).is_none() {
        return security::check_job(pid).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("{err}, {}", job_info().unwrap_or_default()),
            )
        });
    }
    if let Some(launcher) = server_parent {
        let parent = security::parent_pid(peer)?;
        if let Some(expected) = *launcher {
            if parent != expected && security::check_job(pid).is_err() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("Codex 父进程不匹配 ({expected}, {parent})"),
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
    Ok(format!(
        "LimitFlags={:#x}, Codex 会话隔离={}",
        security::job_flags()?,
        codex_thread(false).is_some()
    ))
}
