//! Process information on macOS, through libproc.
//!
//! The kernel's table of sockets is no longer an option: since macOS 27 it shows most programs only
//! their own.

use super::{Place, Process};
use std::ffi::{CStr, OsStr};
use std::mem::MaybeUninit;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// One second in the units of [`Process::started`].
pub const SECOND: u64 = 1_000_000;

/// Positions in `struct socket_fdinfo` from <sys/proc_info.h>, the same on both architectures.
const SOCKET_INFO_SIZE: usize = 792;
const SOCKET_KIND: usize = 256;
const LOCAL_PORT: usize = 268;
const TCP_STATE: usize = 344;
const KIND_TCP: i32 = 2;
const STATE_LISTEN: i32 = 1;
const PROC_PIDFDSOCKETINFO: libc::c_int = 3;
const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
/// What to list, from <sys/proc_info.h>.
const ALL: u32 = 1;
const OF_USER: u32 = 4;
/// The process has no terminal.
const NO_DEVICE: u32 = u32::MAX;
/// Called `PROC_FLAG_EXEC` in <sys/proc_info.h>.
const HAS_CALLED_EXEC: u32 = 0x4000;

/// Asks for one of the fixed-size structures that describe a process.
fn info<T>(pid: libc::c_int, flavor: libc::c_int) -> Option<T> {
    let mut value = MaybeUninit::<T>::zeroed();
    let size = libc::c_int::try_from(size_of::<T>()).ok()?;
    // SAFETY: the buffer has the size we pass.
    let filled = unsafe { libc::proc_pidinfo(pid, flavor, 0, value.as_mut_ptr().cast(), size) };
    // SAFETY: the kernel has filled the whole structure, which consists of integers and arrays of them.
    (filled == size).then(|| unsafe { value.assume_init() })
}

/// Processes of a kind: all of them, or those of the user with the number `of`.
fn pids(kind: u32, of: u32) -> Vec<libc::c_int> {
    let count = |bytes: libc::c_int| usize::try_from(bytes).unwrap_or(0) / size_of::<libc::c_int>();
    // SAFETY: without a buffer the call returns the size it needs.
    let needed = unsafe { libc::proc_listpids(kind, of, std::ptr::null_mut(), 0) };
    // Some room for processes that start in between.
    let mut pids: Vec<libc::c_int> = vec![0; count(needed) + 64];
    let size = libc::c_int::try_from(size_of_val(pids.as_slice())).unwrap_or(0);
    // SAFETY: the buffer has the size we pass.
    let filled = unsafe { libc::proc_listpids(kind, of, pids.as_mut_ptr().cast(), size) };
    pids.truncate(count(filled));
    pids
}

fn all_pids() -> Vec<libc::c_int> {
    pids(ALL, 0)
}

pub fn all() -> Vec<Process> {
    all_pids().into_iter().filter_map(|pid| find(u32::try_from(pid).ok()?)).collect()
}

pub fn find(pid: u32) -> Option<Process> {
    let own: libc::proc_bsdinfo = info(libc::c_int::try_from(pid).ok()?, libc::PROC_PIDTBSDINFO)?;
    // A process that has ended but that its parent has not collected yet.
    if own.pbi_status == libc::SZOMB {
        return None;
    }
    // SAFETY: the kernel ends the name with a NUL byte within the array.
    let name = unsafe { CStr::from_ptr(own.pbi_name.as_ptr()) };
    // SAFETY: as above.
    let short = unsafe { CStr::from_ptr(own.pbi_comm.as_ptr()) };
    let name = if name.is_empty() { short } else { name };
    Some(Process {
        pid,
        parent: own.pbi_ppid,
        name: name.to_string_lossy().into_owned(),
        terminal: Some(own.e_tdev).filter(|device| *device != NO_DEVICE),
        started: own.pbi_start_tvsec * 1_000_000 + own.pbi_start_tvusec,
        is_copy: own.pbi_flags & HAS_CALLED_EXEC == 0,
    })
}

pub fn program(pid: u32) -> Option<PathBuf> {
    let mut path = [0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let (pid, size) = (libc::c_int::try_from(pid).ok()?, u32::try_from(path.len()).ok()?);
    // SAFETY: the buffer has the size we pass.
    let length = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), size) };
    let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
    Some(PathBuf::from(OsStr::from_bytes(path.get(..length)?)))
}

pub fn arguments(pid: u32) -> Vec<String> {
    /// The most that the system allows. With a smaller buffer, the call returns the end instead of the beginning.
    const LIMIT: usize = 1 << 20;
    let Ok(pid) = libc::c_int::try_from(pid) else {
        return Vec::new();
    };
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let (mut buffer, mut size) = (vec![0_u8; LIMIT], LIMIT);
    // SAFETY: `name` has three numbers, and the buffer has the size we pass.
    let result = unsafe {
        libc::sysctl(name.as_mut_ptr(), 3, buffer.as_mut_ptr().cast(), &raw mut size, std::ptr::null_mut(), 0)
    };
    if result != 0 {
        return Vec::new();
    }
    // The number of words, the path of the program, bytes of zero, and then the words.
    let Some((count, text)) = buffer.get(..size).and_then(|filled| filled.split_first_chunk::<4>()) else {
        return Vec::new();
    };
    let count = usize::try_from(i32::from_ne_bytes(*count)).unwrap_or(0);
    let text = text.iter().position(|b| *b == 0).map_or(&[][..], |end| &text[end..]);
    let text = text.iter().position(|b| *b != 0).map_or(&[][..], |start| &text[start..]);
    text.split(|b| *b == 0).take(count).map(|word| String::from_utf8_lossy(word).into_owned()).collect()
}

/// Containers are other systems here, and no two processes ever have the same number and the same start time.
pub fn here() -> Place {
    Place { machine: std::env::consts::OS.to_owned(), boot: String::new(), space: String::new() }
}

pub fn is_in_sandbox() -> bool {
    false
}

pub fn is_blind() -> bool {
    // SAFETY: a plain system call.
    let user = unsafe { libc::geteuid() };
    let own = pids(OF_USER, user);
    // A sandbox lists our processes, but tells nothing about them. A few may have ended since.
    let hidden = own.iter().filter(|pid| u32::try_from(**pid).ok().and_then(find).is_none()).count();
    hidden * 2 > own.len()
}

fn path_of(file: &libc::vnode_info_path) -> &Path {
    // SAFETY: the path is an array of bytes that ends with a NUL byte.
    let path = unsafe { CStr::from_ptr(file.vip_path.as_ptr().cast()) };
    Path::new(OsStr::from_bytes(path.to_bytes()))
}

pub fn directory(pid: u32) -> Option<PathBuf> {
    let paths: libc::proc_vnodepathinfo = info(libc::c_int::try_from(pid).ok()?, libc::PROC_PIDVNODEPATHINFO)?;
    Some(path_of(&paths.pvi_cdir).to_path_buf())
}

pub fn working_in(dir: &Path) -> Vec<Process> {
    let pids = all_pids().into_iter().filter_map(|pid| u32::try_from(pid).ok());
    pids.filter(|pid| directory(*pid).is_some_and(|path| path.starts_with(dir))).filter_map(find).collect()
}

pub fn is_behind_another_user(pid: u32) -> bool {
    let own = libc::c_int::try_from(pid).ok().and_then(|pid| info(pid, libc::PROC_PIDTBSDINFO));
    // The system tells us nothing about programs of others.
    own.is_some_and(|own: libc::proc_bsdinfo| find(own.e_tpgid).is_none())
}

pub fn having_open(file: &Path) -> Vec<Process> {
    let is_file = |fd: &libc::proc_fdinfo| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE.cast_unsigned();
    let has_it = |pid: &libc::c_int| {
        let mut files = descriptors(*pid).into_iter().filter(is_file);
        files.any(|fd| open_file(*pid, fd.proc_fd).is_some_and(|open| path_of(&open) == file))
    };
    all_pids().into_iter().filter(has_it).filter_map(|pid| find(u32::try_from(pid).ok()?)).collect()
}

/// The file behind a descriptor of a process.
fn open_file(pid: libc::c_int, fd: i32) -> Option<libc::vnode_info_path> {
    /// `struct vnode_fdinfowithpath` from <sys/proc_info.h>.
    #[repr(C)]
    struct OpenFile {
        _how: [u64; 3],
        file: libc::vnode_info_path,
    }
    let mut value = MaybeUninit::<OpenFile>::zeroed();
    let size = libc::c_int::try_from(size_of::<OpenFile>()).ok()?;
    // SAFETY: the buffer has the size we pass.
    let filled = unsafe { libc::proc_pidfdinfo(pid, fd, PROC_PIDFDVNODEPATHINFO, value.as_mut_ptr().cast(), size) };
    // SAFETY: the kernel has filled the whole structure, which consists of integers and arrays of them.
    (filled == size).then(|| unsafe { value.assume_init() }.file)
}

pub fn listening_on(ports: Range<u16>) -> Vec<(u16, Process)> {
    let mut found = Vec::new();
    for pid in all_pids() {
        for port in listening_ports(pid).into_iter().filter(|port| ports.contains(port)) {
            if let Some(process) = u32::try_from(pid).ok().and_then(find) {
                found.push((port, process));
            }
        }
    }
    found
}

/// The open files and sockets of a process of this user.
fn descriptors(pid: libc::c_int) -> Vec<libc::proc_fdinfo> {
    // SAFETY: without a buffer the call returns the size it needs.
    let size = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    let Ok(size @ 1..) = usize::try_from(size) else {
        return Vec::new();
    };
    let empty = libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 };
    let mut fds = vec![empty; size / size_of::<libc::proc_fdinfo>() + 16];
    let size = libc::c_int::try_from(size_of_val(fds.as_slice())).unwrap_or(0);
    // SAFETY: the buffer has the size we pass.
    let filled = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), size) };
    fds.truncate(usize::try_from(filled).unwrap_or(0) / size_of::<libc::proc_fdinfo>());
    fds
}

/// Ports on which a process of this user listens.
fn listening_ports(pid: libc::c_int) -> Vec<u16> {
    let mut ports: Vec<u16> = descriptors(pid)
        .iter()
        .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_SOCKET.cast_unsigned())
        .filter_map(|fd| {
            let mut data = [0_u8; SOCKET_INFO_SIZE];
            let size = libc::c_int::try_from(data.len()).ok()?;
            // SAFETY: the buffer has the size we pass, which is that of the structure.
            let filled =
                unsafe { libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDSOCKETINFO, data.as_mut_ptr().cast(), size) };
            let field = |at: usize| i32::from_ne_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
            let listens = filled == size && field(SOCKET_KIND) == KIND_TCP && field(TCP_STATE) == STATE_LISTEN;
            // The port is in network byte order in the lower half of the field.
            listens.then(|| u16::from_be(field(LOCAL_PORT) as u16))
        })
        .collect();
    // A server on IPv4 and IPv6 has two sockets.
    ports.sort_unstable();
    ports.dedup();
    ports
}

pub fn signal(pid: u32, force: bool) {
    if let Ok(pid @ 2..) = libc::pid_t::try_from(pid) {
        // SAFETY: plain system call. The number is above 1, so it means exactly one normal process.
        unsafe { libc::kill(pid, if force { libc::SIGKILL } else { libc::SIGTERM }) };
    }
}
