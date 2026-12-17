use std::env;
use std::ffi::OsString;
use std::io;
use std::mem::size_of_val;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{GENERIC_ALL, HANDLE};
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Threading::*;

// Compare user, groups, restricted SIDs and privileges in the kernel. A matching
// user name or logon ID alone would also match a less privileged caller.
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCompareTokens(first: HANDLE, second: HANDLE, equal: *mut u8) -> i32;
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "进程身份、权限或 Job 不匹配",
    )
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn token(process: HANDLE) -> io::Result<OwnedHandle> {
    let mut handle = null_mut();
    check(unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut handle) })?;
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

#[derive(Hash, PartialEq)]
pub struct Scope {
    logon: (i32, u32),
    session: u32,
    integrity: u32,
    in_job: bool,
}

fn process_scope(process: HANDLE, token: HANDLE) -> io::Result<Scope> {
    let mut stats = TOKEN_STATISTICS::default();
    let mut session = 0_u32;
    let mut container = 0_u32;
    // TOKEN_MANDATORY_LABEL followed by its variable-sized SID.
    let mut label = [0usize; 32];
    let mut size = 0;
    let mut in_job = 0;
    unsafe {
        check(GetTokenInformation(
            token,
            TokenStatistics,
            (&raw mut stats).cast(),
            size_of_val(&stats) as u32,
            &mut size,
        ))?;
        check(GetTokenInformation(
            token,
            TokenSessionId,
            (&raw mut session).cast(),
            4,
            &mut size,
        ))?;
        check(GetTokenInformation(
            token,
            TokenIsAppContainer,
            (&raw mut container).cast(),
            4,
            &mut size,
        ))?;
        if container != 0 {
            return Err(denied());
        }
        check(GetTokenInformation(
            token,
            TokenIntegrityLevel,
            label.as_mut_ptr().cast(),
            size_of_val(&label) as u32,
            &mut size,
        ))?;
        check(IsProcessInJob(process, null_mut(), &mut in_job))?;
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return Err(denied());
        }
        Ok(Scope {
            logon: (
                stats.AuthenticationId.HighPart,
                stats.AuthenticationId.LowPart,
            ),
            session,
            integrity: *GetSidSubAuthority(sid, u32::from(count - 1)),
            in_job: in_job != 0,
        })
    }
}

pub fn scope() -> io::Result<Scope> {
    let process = unsafe { GetCurrentProcess() };
    process_scope(process, token(process)?.as_raw_handle())
}

// Use the interactive logon SID rather than the default pipe DACL. Restricted
// processes can only open objects allowed by both of their SID lists.
pub fn pipe_acl() -> io::Result<[u32; 64]> {
    let token = token(unsafe { GetCurrentProcess() })?;
    let mut groups = [0usize; 64];
    let mut acl = [0u32; 64];
    let mut len = 0;
    unsafe {
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenLogonSid,
            groups.as_mut_ptr().cast(),
            size_of_val(&groups) as u32,
            &mut len,
        ))?;
        let group = &*groups.as_ptr().cast::<TOKEN_GROUPS>();
        if group.GroupCount != 1 {
            return Err(denied());
        }
        let ptr = acl.as_mut_ptr().cast();
        check(InitializeAcl(ptr, size_of_val(&acl) as u32, ACL_REVISION))?;
        check(AddAccessAllowedAce(
            ptr,
            ACL_REVISION,
            GENERIC_ALL,
            group.Groups[0].Sid,
        ))?;
    }
    Ok(acl)
}

fn check_job(pid: u32) -> io::Result<()> {
    let mut list = [0usize; 4096];
    check(unsafe {
        QueryInformationJobObject(
            null_mut(),
            JobObjectBasicProcessIdList,
            list.as_mut_ptr().cast(),
            size_of_val(&list) as u32,
            null_mut(),
        )
    })?;
    let header = unsafe { &*list.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
    let start = 8 / size_of::<usize>();
    let end = start + header.NumberOfProcessIdsInList as usize;
    if !list[start..end].contains(&(pid as usize)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "进程不在当前 Windows Job 中",
        ));
    }
    Ok(())
}

fn parent_pid(process: HANDLE) -> io::Result<usize> {
    // PROCESS_BASIC_INFORMATION ends with UniqueProcessId, InheritedFromUniqueProcessId.
    let mut info = [0usize; 6];
    let status = unsafe {
        NtQueryInformationProcess(
            process,
            ProcessBasicInformation,
            info.as_mut_ptr().cast(),
            size_of_val(&info) as u32,
            null_mut(),
        )
    };
    if status < 0 || info[5] == 0 {
        return Err(denied());
    }
    Ok(info[5])
}

pub fn verify_peer(pid: u32, server_parent: Option<&mut Option<usize>>) -> io::Result<()> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let peer = unsafe { OwnedHandle::from_raw_handle(handle) };
    let local_token = token(unsafe { GetCurrentProcess() })?;
    let peer_token = token(peer.as_raw_handle())?;
    let local = scope()?;
    let remote = process_scope(peer.as_raw_handle(), peer_token.as_raw_handle())?;
    let mut equal = 0;
    let status = unsafe {
        NtCompareTokens(
            local_token.as_raw_handle(),
            peer_token.as_raw_handle(),
            &mut equal,
        )
    };
    if local != remote {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "登录会话、完整性级别或 Job 状态不同",
        ));
    }
    if status < 0 || equal == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "访问令牌的用户、组、限制或权限不同",
        ));
    }
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    check(unsafe {
        QueryFullProcessImageNameW(peer.as_raw_handle(), 0, path.as_mut_ptr(), &mut len)
    })?;
    if !same_file::is_same_file(
        env::current_exe()?,
        OsString::from_wide(&path[..len as usize]),
    )? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "代理与服务不是同一可执行文件",
        ));
    }
    if local.in_job {
        let established = server_parent
            .as_ref()
            .is_some_and(|parent| parent.is_some());
        if codex_thread(established).is_none() {
            check_job(pid).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("{err}, {}", job_info().unwrap_or_default()),
                )
            })?;
        } else if let Some(launcher) = server_parent {
            // Only the original job may establish which parent launches the
            // proxies. Further calls must come directly from that same process.
            let parent = parent_pid(peer.as_raw_handle())?;
            if let Some(expected) = *launcher {
                if parent != expected && check_job(pid).is_err() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("Codex 父进程不匹配 ({expected}, {parent})"),
                    ));
                }
            } else {
                check_job(pid)?;
                *launcher = Some(parent);
            }
        }
    }
    Ok(())
}

// These fixed-size job information classes fill exactly the corresponding
// Win32 structure. All callers below use the current process's innermost job.
unsafe fn query_job<T: Default>(class: JOBOBJECTINFOCLASS) -> io::Result<T> {
    let mut info = T::default();
    check(unsafe {
        QueryInformationJobObject(
            null_mut(),
            class,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
            null_mut(),
        )
    })?;
    Ok(info)
}

// Codex on Windows creates a new lifetime job for every exec_command.
// Only group these jobs if the token is restricted and there are no other
// limits. Both ends compute the scope independently, before any command data.
pub fn codex_thread(established: bool) -> Option<OsString> {
    let id = env::var_os("CODEX_THREAD_ID").filter(|id| !id.is_empty())?;
    let current = token(unsafe { GetCurrentProcess() }).ok()?;
    if unsafe { IsTokenRestricted(current.as_raw_handle()) } == 0 {
        return None;
    }
    let limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
        unsafe { query_job(JobObjectExtendedLimitInformation).ok()? };
    // Codex clears KILL_ON_JOB_CLOSE after a successful command. Accept that
    // transition only on a server that authenticated its original caller.
    let flags = limits.BasicLimitInformation.LimitFlags;
    if flags != JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK
        && !(established && flags == JOB_OBJECT_LIMIT_BREAKAWAY_OK)
    {
        return None;
    }
    let ui: JOBOBJECT_BASIC_UI_RESTRICTIONS =
        unsafe { query_job(JobObjectBasicUIRestrictions).ok()? };
    let cpu: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION =
        unsafe { query_job(JobObjectCpuRateControlInformation).ok()? };
    let net: JOBOBJECT_NET_RATE_CONTROL_INFORMATION =
        unsafe { query_job(JobObjectNetRateControlInformation).ok()? };
    if ui.UIRestrictionsClass != 0 || cpu.ControlFlags != 0 || net.ControlFlags != 0 {
        return None;
    }
    Some(id)
}

pub fn job_info() -> io::Result<String> {
    if !scope()?.in_job {
        return Ok("无".into());
    }
    let limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
        unsafe { query_job(JobObjectExtendedLimitInformation)? };
    Ok(format!(
        "LimitFlags={:#x}, Codex 会话隔离={}",
        limits.BasicLimitInformation.LimitFlags,
        codex_thread(false).is_some()
    ))
}

pub fn worker_job(child: &std::process::Child) -> io::Result<OwnedHandle> {
    let job = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    check(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )
    })?;
    check(unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) })?;
    Ok(job)
}
