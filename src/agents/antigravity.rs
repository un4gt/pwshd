use std::{env, io};

use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

use super::{Agent, Context, Pool};
use crate::security;

pub struct Antigravity;

impl Agent for Antigravity {
    fn command(&self) -> &'static str {
        "agy"
    }

    fn entry_name(&self) -> Option<&'static str> {
        Some("pwshd-agy.exe")
    }

    fn context(&self) -> Context {
        Context::Antigravity
    }

    fn conversation_var(&self) -> &'static str {
        "ANTIGRAVITY_CONVERSATION_ID"
    }

    fn pool(&self) -> Pool {
        Pool::Launcher
    }

    // Each command has its own lifetime job. Sandbox (AppContainer) support
    // is intentionally deferred. security::in_job rejects AppContainers.
    fn check_launcher_job(&self) -> io::Result<()> {
        if env::var("ANTIGRAVITY_AGENT").as_deref() != Ok("1")
            || env::var_os(self.conversation_var()).is_none_or(|id| id.is_empty())
            || !security::in_job()?
            || security::is_restricted()?
            || security::job_flags()? != JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            || security::additional_job_limits()?
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Antigravity 代理环境或 Windows Job 不匹配",
            ));
        }
        Ok(())
    }
}
