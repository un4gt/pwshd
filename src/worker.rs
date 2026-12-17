use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::ptr::null_mut;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, GetCurrentProcess};

use crate::ipc::{self, Invocation};
use crate::security;

pub struct Worker {
    _job: OwnedHandle,
    child: Child,
    requests: PipeWriter,
    completions: PipeReader,
}

fn duplicate(child: &Child, pipe: &impl AsRawHandle) -> io::Result<usize> {
    let mut handle = null_mut();
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            pipe.as_raw_handle(),
            child.as_raw_handle(),
            &mut handle,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // The handle belongs to the worker process, which closes it on exit.
    Ok(handle as usize)
}

impl Worker {
    pub fn spawn(real: &Path) -> Result<Self> {
        let (input, requests) = io::pipe()?;
        let (completions, output) = io::pipe()?;
        let mut child = Command::new(real)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                include_str!("worker.ps1"),
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let job = security::worker_job(&child).inspect_err(|_| {
            let _ = child.kill();
        })?;
        // Only the bootstrap uses stdin. User code and native programs see EOF.
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "{}", duplicate(&child, &input)?)?;
        writeln!(stdin, "{}", duplicate(&child, &output)?)?;
        Ok(Self {
            _job: job,
            child,
            requests,
            completions,
        })
    }

    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn execute(&mut self, request: &Invocation, client: &mut File) -> Result<i32> {
        let mut json = serde_json::to_vec(request)?;
        json.push(b'\n');
        self.requests
            .write_all(&json)
            .context("Worker 未能接收请求")?;
        loop {
            ipc::available(client).context("客户端已断开")?;
            let exited = self.child.try_wait()?;
            let completed = ipc::available(&self.completions).unwrap_or_default() > 0;
            let out = pump(self.child.stdout.as_mut().unwrap(), client, ipc::STDOUT)?;
            let err = pump(self.child.stderr.as_mut().unwrap(), client, ipc::STDERR)?;
            if out || err {
                continue;
            }
            // The worker flushes both streams before writing the completion byte.
            if completed {
                let mut code = [0];
                self.completions.read_exact(&mut code)?;
                return Ok(i32::from(code[0]));
            }
            if let Some(status) = exited {
                // Explicit "exit N" is handled by the real console host.
                return Ok(status.code().unwrap_or(1));
            }
            thread::sleep(Duration::from_millis(2));
        }
    }
}

fn pump(stream: &mut (impl AsRawHandle + Read), client: &mut File, kind: u8) -> io::Result<bool> {
    let count = match ipc::available(stream) {
        Ok(n) => n,
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(err) => return Err(err),
    };
    if count == 0 {
        return Ok(false);
    }
    let mut buffer = [0; 16384];
    let limit = count.min(buffer.len());
    let read = stream.read(&mut buffer[..limit])?;
    ipc::output(client, kind, &buffer[..read])?;
    Ok(read > 0)
}
