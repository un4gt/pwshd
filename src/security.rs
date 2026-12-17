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

fn app_container(token: HANDLE) -> io::Result<bool> {
    let mut container = 0_u32;
    let mut size = 0;
    check(unsafe {
        GetTokenInformation(
            token,
            TokenIsAppContainer,
            (&raw mut container).cast(),
            4,
            &mut size,
        )
    })?;
    Ok(container != 0)
}

pub fn in_app_container() -> io::Result<bool> {
    app_container(token(unsafe { GetCurrentProcess() })?.as_raw_handle())
}

fn process_scope(process: HANDLE, token: HANDLE) -> io::Result<Scope> {
    let mut stats = TOKEN_STATISTICS::default();
    let mut session = 0_u32;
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
        if app_container(token)? {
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

pub(crate) fn check_job(pid: u32) -> io::Result<()> {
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

pub(crate) fn parent_pid(process: HANDLE) -> io::Result<usize> {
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

fn open_process(pid: u32) -> io::Result<OwnedHandle> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub fn grandparent_pid() -> io::Result<usize> {
    let pid = parent_pid(unsafe { GetCurrentProcess() })?;
    let parent = open_process(pid as u32)?;
    parent_pid(parent.as_raw_handle())
}

fn open_peer(pid: u32) -> io::Result<OwnedHandle> {
    let peer = open_process(pid)?;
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
    Ok(peer)
}

// Metrics can be read across jobs in this logon session. This check alone
// is never sufficient to open the command channel, including for Stop.
pub fn verify_publisher(pid: u32) -> io::Result<()> {
    let peer = open_peer(pid)?;
    let remote = process_scope(
        peer.as_raw_handle(),
        token(peer.as_raw_handle())?.as_raw_handle(),
    )?;
    let local = scope()?;
    if (local.logon, local.session) != (remote.logon, remote.session) {
        return Err(denied());
    }
    Ok(())
}

pub enum Peer<'a> {
    Server,
    Client(&'a mut Option<usize>),
    Launcher(u32),
    HostedShim { agent_pid: u32 },
}

pub fn verify_peer(pid: u32, role: Peer<'_>) -> io::Result<()> {
    let peer = open_peer(pid)?;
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
    if local.logon != remote.logon
        || local.session != remote.session
        || local.integrity != remote.integrity
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "登录会话或完整性级别不同",
        ));
    }
    if status < 0 || equal == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "访问令牌的用户、组、限制或权限不同",
        ));
    }
    // The launcher owns the CLI child handle for the whole session. Only its
    // direct proxies can use this channel, never a sibling process or a worker.
    let server_parent = match role {
        Peer::HostedShim { agent_pid } => {
            if !remote.in_job
                || is_restricted()?
                || parent_pid(peer.as_raw_handle())? != agent_pid as usize
            {
                return Err(denied());
            }
            if local.in_job {
                check_job(pid)?;
            }
            return Ok(());
        }
        Peer::Launcher(expected) => {
            if pid != expected || grandparent_pid()? != pid as usize {
                return Err(denied());
            }
            return Ok(());
        }
        Peer::Server => None,
        Peer::Client(parent) => Some(parent),
    };
    if local.in_job != remote.in_job {
        return Err(denied());
    }
    if local.in_job {
        crate::agents::check_job(pid, peer.as_raw_handle(), server_parent)?;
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

pub fn is_restricted() -> io::Result<bool> {
    let current = token(unsafe { GetCurrentProcess() })?;
    Ok(unsafe { IsTokenRestricted(current.as_raw_handle()) } != 0)
}

pub fn job_flags() -> io::Result<u32> {
    let limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
        unsafe { query_job(JobObjectExtendedLimitInformation)? };
    Ok(limits.BasicLimitInformation.LimitFlags)
}

pub fn additional_job_limits() -> io::Result<bool> {
    let ui: JOBOBJECT_BASIC_UI_RESTRICTIONS = unsafe { query_job(JobObjectBasicUIRestrictions)? };
    let cpu: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION =
        unsafe { query_job(JobObjectCpuRateControlInformation)? };
    let net: JOBOBJECT_NET_RATE_CONTROL_INFORMATION =
        unsafe { query_job(JobObjectNetRateControlInformation)? };
    Ok(ui.UIRestrictionsClass != 0 || cpu.ControlFlags != 0 || net.ControlFlags != 0)
}

pub fn in_job() -> io::Result<bool> {
    Ok(scope()?.in_job)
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
