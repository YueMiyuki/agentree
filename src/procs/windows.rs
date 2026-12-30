//! Process information on Windows.

use super::{Place, Process};
use std::ffi::OsString;
use std::ops::Range;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, FILETIME, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_BASIC_INFORMATION, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, PROCESS_VM_READ, QueryFullProcessImageNameW, TerminateProcess,
    WaitForSingleObject,
};

/// One second in the units of [`Process::started`].
pub const SECOND: u64 = 10_000_000;

/// Opens a process. The handle is closed when it is dropped.
fn open(pid: u32, access: u32) -> Option<OwnedHandle> {
    // SAFETY: plain system call; the result is checked before use.
    let handle = unsafe { OpenProcess(access, 0, pid) };
    // SAFETY: a handle that is not null is new and nothing else owns it.
    (!handle.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// Start time of a process that is still running.
fn started(pid: u32) -> Option<u64> {
    const STILL_RUNNING: u32 = 0x102;
    let handle = open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE)?;
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    // SAFETY: the handle is open and all pointers are valid for writing.
    let ok = unsafe { GetProcessTimes(handle.as_raw_handle(), created, exited, kernel, user) };
    // SAFETY: the handle is open; a timeout of zero makes this a question.
    let state = unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) };
    (ok != 0 && state == STILL_RUNNING)
        .then(|| u64::from(times[0].dwHighDateTime) << 32 | u64::from(times[0].dwLowDateTime))
}

/// All processes. Their start times are missing, because each of them needs a call of its own.
fn list() -> Vec<Process> {
    // SAFETY: plain system call; the result is checked before use.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw.is_null() || raw as isize == -1 {
        return Vec::new();
    }
    // SAFETY: the handle is new and nothing else owns it.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let size = u32::try_from(size_of::<PROCESSENTRY32W>()).unwrap_or(0);
    let mut entry = PROCESSENTRY32W { dwSize: size, ..Default::default() };
    let mut found = Vec::new();
    // SAFETY: the handle is open and `entry` states its size.
    let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &raw mut entry) };
    while more != 0 {
        let end = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
        found.push(Process {
            pid: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            name: String::from_utf16_lossy(&entry.szExeFile[..end]),
            terminal: None,
            started: 0,
            is_copy: false,
        });
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.as_raw_handle(), &raw mut entry) };
    }
    found
}

/// Adds what the list of all processes does not tell. `None` if the process has ended.
fn complete(process: Process) -> Option<Process> {
    let started = started(process.pid)?;
    // The number of a process can be given to a new one after the old one has ended.
    let has_parent = self::started(process.parent).is_some_and(|parent| parent <= started);
    let parent = if has_parent { process.parent } else { 0 };
    // Windows does not say which terminal a program belongs to. As long as the program that has started it is
    // there, somebody may still look at it.
    Some(Process { parent, terminal: has_parent.then_some(0), started, ..process })
}

pub fn all() -> Vec<Process> {
    list().into_iter().filter_map(complete).collect()
}

pub fn find(pid: u32) -> Option<Process> {
    list().into_iter().find(|process| process.pid == pid).and_then(complete)
}

pub fn program(pid: u32) -> Option<PathBuf> {
    let handle = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut buffer = vec![0_u16; 32_768];
    let mut length = u32::try_from(buffer.len()).ok()?;
    // SAFETY: the handle is open, and the buffer has the length that we pass.
    let ok = unsafe {
        QueryFullProcessImageNameW(handle.as_raw_handle(), PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &raw mut length)
    };
    (ok != 0).then(|| PathBuf::from(OsString::from_wide(&buffer[..length as usize])))
}

/// Reads from the memory of another process. `at` is an address there.
fn peek<T: Copy + Default>(process: &OwnedHandle, at: u64, count: usize) -> Option<Vec<T>> {
    let mut values = vec![T::default(); count];
    let (size, mut read) = (size_of::<T>() * count, 0);
    // SAFETY: the buffer has the size that we pass. A wrong address makes the call fail.
    let ok = unsafe {
        ReadProcessMemory(process.as_raw_handle(), at as *const _, values.as_mut_ptr().cast(), size, &raw mut read)
    };
    (ok != 0 && read == size).then_some(values)
}

/// One of the texts with which a process was started. There is no function for that, but every process keeps them in the
/// same place in its memory, where debuggers and the task manager's successors read them, too.
fn parameter(pid: u32, offset: u64) -> Option<OsString> {
    // Has not changed since the first 64-bit version of the system, like the offsets below.
    const PARAMETERS: u64 = 0x20;
    if cfg!(not(target_pointer_width = "64")) {
        return None;
    }
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ)?;
    let mut basic = PROCESS_BASIC_INFORMATION::default();
    let size = u32::try_from(size_of::<PROCESS_BASIC_INFORMATION>()).ok()?;
    // SAFETY: the handle is open, and `basic` has the size that we pass.
    let status = unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            ProcessBasicInformation,
            (&raw mut basic).cast(),
            size,
            std::ptr::null_mut(),
        )
    };
    if status != 0 || basic.PebBaseAddress.is_null() {
        return None;
    }
    let parameters = *peek::<u64>(&process, basic.PebBaseAddress as u64 + PARAMETERS, 1)?.first()?;
    // A length in bytes, the size of the buffer, and its address.
    let text = peek::<u64>(&process, parameters + offset, 2)?;
    let (length, address) = (*text.first()? as u16, *text.get(1)?);
    peek::<u16>(&process, address, usize::from(length) / 2).map(|text| OsString::from_wide(&text))
}

/// A process keeps the path that it was started with. That can lead through a link or a drive made with `subst`, or have
/// short names such as `PROGRA~1`.
pub fn directory(pid: u32) -> Option<PathBuf> {
    let path = crate::path::normalize(Path::new(&parameter(pid, 0x38)?));
    let resolved = is_near(&path).then(|| crate::path::canonical(&path).ok()).flatten();
    Some(resolved.unwrap_or(path))
}

/// Whether a path is on a drive of this computer. Another computer that does not answer would keep us waiting.
fn is_near(path: &Path) -> bool {
    const REMOTE: u32 = 4;
    let Some(Component::Prefix(prefix)) = path.components().next() else { return false };
    let Prefix::Disk(letter) = prefix.kind() else { return false };
    let top = [letter.into(), b':'.into(), b'\\'.into(), 0];
    // SAFETY: the name ends with a zero.
    unsafe { GetDriveTypeW(top.as_ptr()) != REMOTE }
}

/// Good enough to recognize a program. Every program divides its command line into words in its own way.
pub fn arguments(pid: u32) -> Vec<String> {
    let line = parameter(pid, 0x70).unwrap_or_default().to_string_lossy().into_owned();
    let mut words = Vec::new();
    for (number, part) in line.split('"').enumerate() {
        if number % 2 == 1 {
            words.push(part.to_owned());
        } else {
            words.extend(part.split_whitespace().map(str::to_owned));
        }
    }
    words
}

/// Containers are other systems here, and no two processes ever have the same number and the same start time.
pub fn here() -> Place {
    Place { machine: std::env::consts::OS.to_owned(), boot: String::new(), space: String::new() }
}

pub fn is_in_sandbox() -> bool {
    false
}

/// Sandboxes on Windows limit what a program may do, not which processes it sees.
pub fn is_blind() -> bool {
    false
}

pub fn working_in(dir: &Path) -> Vec<Process> {
    let is_same = |(a, b): (Component, Component)| a.as_os_str().eq_ignore_ascii_case(b.as_os_str());
    let is_inside = |path: &Path| {
        path.components().count() >= dir.components().count() && path.components().zip(dir.components()).all(is_same)
    };
    let is_here = |process: &Process| directory(process.pid).is_some_and(|path| is_inside(&path));
    list().into_iter().filter(is_here).filter_map(complete).collect()
}

pub fn is_behind_another_user(_pid: u32) -> bool {
    false
}

pub fn having_open(_file: &Path) -> Vec<Process> {
    Vec::new()
}

/// Reads the table of listening sockets of one address family as rows of type `R`.
fn listeners<R: Copy>(family: u16) -> Vec<R> {
    let mut size = 0;
    loop {
        // The table starts with a count and needs at most 8-byte alignment.
        let mut buffer = vec![0_u64; size as usize / 8 + 1];
        // SAFETY: the buffer has at least the size we pass.
        let result = unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr().cast(),
                &raw mut size,
                0,
                family.into(),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        match result {
            NO_ERROR => {
                let start = buffer.as_ptr().cast::<u8>();
                // SAFETY: the table has the number of rows that its first field gives, right after that field.
                return unsafe {
                    let count = start.cast::<u32>().read() as usize;
                    let rows = start.add(size_of::<u32>()).cast::<R>();
                    (0..count).map(|i| rows.add(i).read_unaligned()).collect()
                };
            }
            ERROR_INSUFFICIENT_BUFFER => {}
            _ => return Vec::new(),
        }
    }
}

pub fn listening_on(ports: Range<u16>) -> Vec<(u16, Process)> {
    // The port is in network byte order in the lower half of the field.
    let port = |field: u32| u16::from_be(field as u16);
    let v4 = listeners::<MIB_TCPROW_OWNER_PID>(AF_INET);
    let v6 = listeners::<MIB_TCP6ROW_OWNER_PID>(AF_INET6);
    let mut found: Vec<(u16, u32)> = v4.iter().map(|row| (port(row.dwLocalPort), row.dwOwningPid)).collect();
    found.extend(v6.iter().map(|row| (port(row.dwLocalPort), row.dwOwningPid)));
    found.retain(|(port, _)| ports.contains(port));
    found.sort_unstable();
    found.dedup();
    let unknown = |pid| Process { pid, parent: 0, name: "unknown".into(), terminal: None, started: 0, is_copy: false };
    found.into_iter().map(|(port, pid)| (port, find(pid).unwrap_or_else(|| unknown(pid)))).collect()
}

/// Windows has no polite way to end a program without a window, so `force` makes no difference.
pub fn signal(pid: u32, _force: bool) {
    if let Some(handle) = open(pid, PROCESS_TERMINATE) {
        // SAFETY: the handle is open with the right to terminate.
        unsafe { TerminateProcess(handle.as_raw_handle(), 1) };
    }
}
