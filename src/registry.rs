//! A daemon owns one outbound-only pipe for its lifetime. Directory enumeration
//! discovers live instances without a writable registry or a broker process.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

use crate::agents::Context;
use crate::ipc::{self, FallbackReason};
use crate::security;

#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    pub pid: u32,
    pub key: u64,
    pub context: Context,
    pub workers: usize,
    pub active: usize,
    pub waiting: usize,
    pub sessions: usize,
    pub idle_secs: u64,
    pub memory_bytes: Option<u64>,
    pub commands: u64,
    pub shim_calls: u64,
    pub reuse: u64,
    pub starts: u64,
    pub elapsed: Duration,
    pub fallbacks: BTreeMap<FallbackReason, u64>,
}

pub fn working_set(pid: u32) -> Option<u64> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe { K32GetProcessMemoryInfo(process.as_raw_handle(), &mut counters, size) };
    (ok != 0).then_some(counters.WorkingSetSize as u64)
}

fn prefix() -> Result<String> {
    Ok(format!("pwshd-metrics-v2-{:016x}-", ipc::installation()?))
}

pub fn publish(snapshot: impl Fn() -> Snapshot + Send + 'static) -> Result<()> {
    let name = format!(r"\\.\pipe\{}{}", prefix()?, process::id());
    let mut listener = ipc::listen_metrics(&name, true)?;
    thread::Builder::new()
        .name("metrics".into())
        .spawn(move || {
            loop {
                let connected = ipc::wait_for_client(&listener);
                // Keep the name reserved while the previous client receives its reply.
                let Ok(next) = ipc::listen_metrics(&name, false) else {
                    break;
                };
                let mut client = std::mem::replace(&mut listener, next);
                if connected.is_ok()
                    && let Ok(data) = serde_json::to_vec(&snapshot())
                {
                    // A single small write. The pipe accepts no requests from readers.
                    let _ = client.write_all(&data);
                }
            }
        })?;
    Ok(())
}

fn read_snapshot(prefix: &str, pid: u32) -> Result<Snapshot> {
    let name = format!(r"\\.\pipe\{prefix}{pid}");
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut pipe = loop {
        match OpenOptions::new()
            .read(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&name)
        {
            Ok(pipe) => break pipe,
            Err(err)
                if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => return Err(err.into()),
        }
    };
    ensure!(ipc::server_pid(&pipe)? == pid, "统计管道的进程不匹配");
    security::verify_publisher(pid)?;
    let data = read_message(&mut pipe, deadline)?;
    let snapshot: Snapshot = serde_json::from_slice(&data)?;
    ensure!(snapshot.pid == pid, "统计信息的进程不匹配");
    Ok(snapshot)
}

fn read_message(pipe: &mut File, deadline: Instant) -> Result<Vec<u8>> {
    loop {
        let size = ipc::available(pipe)?;
        if size > 0 {
            ensure!(size <= 8192, "统计数据过大");
            let mut data = vec![0; size];
            pipe.read_exact(&mut data)?;
            return Ok(data);
        }
        ensure!(Instant::now() < deadline, "读取统计超时");
        thread::sleep(Duration::from_millis(2));
    }
}

pub fn discover(pid: Option<u32>) -> Result<Vec<Snapshot>> {
    let prefix = prefix()?;
    if let Some(pid) = pid {
        return Ok(vec![read_snapshot(&prefix, pid).with_context(|| {
            format!("无法读取实例 {pid}，请确认该实例正在运行且可见")
        })?]);
    }
    let mut pids = BTreeSet::new();
    for entry in fs::read_dir(r"\\.\pipe\").context("无法枚举本机命名管道")? {
        let name = entry?.file_name();
        if let Some(pid) = name
            .to_string_lossy()
            .strip_prefix(&prefix)
            .and_then(|suffix| suffix.parse::<u32>().ok())
        {
            pids.insert(pid);
        }
    }
    let mut snapshots = Vec::new();
    for pid in pids {
        match read_snapshot(&prefix, pid) {
            Ok(snapshot) => snapshots.push(snapshot),
            Err(err)
                if err.downcast_ref::<io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::PermissionDenied
                            | io::ErrorKind::BrokenPipe
                    )
                }) =>
            {
                continue;
            }
            Err(err) => eprintln!("pwshd: 读取实例 {pid} 的统计失败: {err:#}"),
        }
    }
    Ok(snapshots)
}
