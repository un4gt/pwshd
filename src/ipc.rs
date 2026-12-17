use std::env;
use std::fs::{File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;
use std::ptr::null_mut;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::{
    InitializeSecurityDescriptor, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
    SetSecurityDescriptorDacl,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
};
use windows_sys::Win32::System::Pipes::*;

use crate::security;

#[derive(Serialize, Deserialize)]
pub struct Invocation {
    pub command: String,
    pub cwd: String,
    pub environment: Vec<(String, String)>,
    pub profile: bool,
    pub session: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Execute(Invocation),
    Status,
    Stats,
    Stop,
    Fallback,
}

const MAX_REQUEST: usize = 4 * 1024 * 1024;

pub fn encode(request: &Request) -> Result<Vec<u8>> {
    let mut data = vec![0; 4];
    serde_json::to_writer(&mut data, request)?;
    let len = data.len() - 4;
    ensure!(len <= MAX_REQUEST, "请求超过 4 MiB");
    data[..4].copy_from_slice(&(len as u32).to_le_bytes());
    Ok(data)
}

pub fn receive(pipe: &mut File) -> Result<Request> {
    let mut header = [0; 4];
    pipe.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header) as usize;
    ensure!(len <= MAX_REQUEST, "请求超过 4 MiB");
    let mut data = vec![0; len];
    pipe.read_exact(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}

pub const STDOUT: u8 = 1;
pub const STDERR: u8 = 2;
const EXIT: u8 = 3;
const FALLBACK: u8 = 4;

// A data frame carries a byte count. A final frame carries the exit code instead.
pub fn output(pipe: &mut File, stream: u8, bytes: &[u8]) -> io::Result<()> {
    pipe.write_all(&[stream])?;
    pipe.write_all(&(bytes.len() as u32).to_le_bytes())?;
    pipe.write_all(bytes)
}

pub fn finish(pipe: &mut File, code: Option<i32>) -> io::Result<()> {
    let kind = if code.is_some() { EXIT } else { FALLBACK };
    let mut frame = [kind; 5];
    frame[1..].copy_from_slice(&code.unwrap_or_default().to_le_bytes());
    pipe.write_all(&frame)
}

pub fn exchange(mut pipe: File, request: &[u8]) -> Result<Option<i32>> {
    pipe.write_all(request)?;
    loop {
        let mut header = [0; 5];
        pipe.read_exact(&mut header)?;
        let value = i32::from_le_bytes(header[1..].try_into().unwrap());
        match header[0] {
            EXIT => return Ok(Some(value)),
            FALLBACK => return Ok(None),
            STDOUT | STDERR => {
                ensure!((0..=65536).contains(&value), "无效输出长度");
                let mut data = vec![0; value as usize];
                pipe.read_exact(&mut data)?;
                if header[0] == STDOUT {
                    let mut out = io::stdout().lock();
                    out.write_all(&data)?;
                    out.flush()?;
                } else {
                    io::stderr().write_all(&data)?;
                }
            }
            _ => anyhow::bail!("无效响应"),
        }
    }
}

pub fn name(real: &Path) -> Result<String> {
    let mut hash = DefaultHasher::new();
    same_file::Handle::from_path(env::current_exe()?)?.hash(&mut hash);
    real.hash(&mut hash);
    security::scope()?.hash(&mut hash);
    security::codex_thread(false).hash(&mut hash);
    for key in ["CODEX_SANDBOX", "CODEX_SANDBOX_NETWORK_DISABLED"] {
        env::var_os(key).hash(&mut hash);
    }
    Ok(format!(r"\\.\pipe\pwshd-v1-{:016x}", hash.finish()))
}

pub fn connect(name: &str) -> io::Result<File> {
    let mut pipe = OpenOptions::new()
        .read(true)
        .write(true)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(name)
        .map_err(|err| {
            if err.kind() == io::ErrorKind::PermissionDenied {
                io::Error::new(err.kind(), format!("打开命名管道失败: {err}"))
            } else {
                err
            }
        })?;
    let mut pid = 0;
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    security::verify_peer(pid, None)
        .map_err(|err| io::Error::new(err.kind(), format!("验证服务进程 {pid} 失败: {err}")))?;
    // No environment or command bytes are sent until both sides have agreed.
    let mut ready = [0];
    pipe.read_exact(&mut ready)?;
    if ready != [0] {
        let mut message = vec![0; usize::from(ready[0])];
        pipe.read_exact(&mut message)?;
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "服务拒绝了当前调用方: {}",
                String::from_utf8_lossy(&message)
            ),
        ));
    }
    Ok(pipe)
}

pub fn listen(name: &str, first: bool) -> io::Result<File> {
    let name: Vec<_> = name.encode_utf16().chain([0]).collect();
    let mut flags = PIPE_ACCESS_DUPLEX;
    if first {
        flags |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let mut acl = security::pipe_acl()?;
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: (&raw mut descriptor).cast(),
        bInheritHandle: 0,
    };
    let handle = unsafe {
        if InitializeSecurityDescriptor(attributes.lpSecurityDescriptor, 1) == 0
            || SetSecurityDescriptorDacl(
                attributes.lpSecurityDescriptor,
                1,
                acl.as_mut_ptr().cast(),
                0,
            ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        CreateNamedPipeW(
            name.as_ptr(),
            flags,
            PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            65536,
            65536,
            0,
            &attributes,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub fn accept(mut pipe: &File, launcher: &mut Option<usize>) -> io::Result<()> {
    let handle = pipe.as_raw_handle();
    if unsafe { ConnectNamedPipe(handle, null_mut()) } == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
            return Err(err);
        }
    }
    let mut pid = 0;
    if unsafe { GetNamedPipeClientProcessId(handle, &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = security::verify_peer(pid, Some(launcher));
    if let Err(err) = &result {
        let message = err.to_string();
        let len = message.len().min(255);
        pipe.write_all(&[len as u8])?;
        pipe.write_all(&message.as_bytes()[..len])?;
    } else {
        pipe.write_all(&[0])?;
    }
    result
}

pub fn available(pipe: &impl AsRawHandle) -> io::Result<usize> {
    let mut count = 0;
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut count,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(count as usize)
}
