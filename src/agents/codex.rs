use std::env;
use std::ffi::OsString;
use std::hash::{DefaultHasher, Hash};
use std::path::Path;
use std::process::Command;

use windows_sys::Win32::System::JobObjects::{
    JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

use super::{Agent, Context};
use crate::security;

pub const CODEX_PATH: &str = "CODEX_POWERSHELL_PATH";
pub struct Codex;

impl Agent for Codex {
    fn command(&self) -> &'static str {
        "codex"
    }

    fn context(&self) -> Context {
        Context::Codex
    }

    fn restricted_context(&self) -> Context {
        Context::CodexSandbox
    }

    fn conversation_var(&self) -> &'static str {
        "CODEX_THREAD_ID"
    }

    fn configure(&self, cmd: &mut Command, shim: &Path) -> anyhow::Result<()> {
        cmd.env(CODEX_PATH, shim);
        Ok(())
    }

    fn hash_scope(&self, hash: &mut DefaultHasher) {
        self.job_session(false).hash(hash);
        for key in ["CODEX_SANDBOX", "CODEX_SANDBOX_NETWORK_DISABLED"] {
            env::var_os(key).hash(hash);
        }
    }

    // Codex creates one lifetime job per exec_command. Only group these jobs
    // when both sides have the expected restrictions, after token verification.
    fn job_session(&self, established: bool) -> Option<OsString> {
        let id = env::var_os(self.conversation_var()).filter(|id| !id.is_empty())?;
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
}
