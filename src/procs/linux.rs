//! Process information on Linux, from /proc.

use super::{OUTERMOST, Place, Process};
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::ops::Range;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// One second in the units of [`Process::started`].
pub const SECOND: u64 = 100;

fn all_pids() -> impl Iterator<Item = u32> {
    fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|entry| entry.file_name().to_str()?.parse().ok())
}

pub fn all() -> Vec<Process> {
    all_pids().filter_map(find).collect()
}

pub fn find(pid: u32) -> Option<Process> {
    /// Called `PF_FORKNOEXEC` in the kernel.
    const HAS_NOT_CALLED_EXEC: u32 = 0x40;
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name is in parentheses and may contain anything, even parentheses.
    let (before, after) = stat.rsplit_once(") ")?;
    let fields: Vec<&str> = after.split(' ').collect();
    // The first of its threads may end before the others, which still have files open.
    if matches!(fields.first(), Some(&"Z" | &"X")) && matches!(fields.get(17), Some(&"0" | &"1")) {
        return None;
    }
    let name = before.split_once('(')?.1;
    Some(Process {
        pid,
        parent: fields.get(1)?.parse().ok()?,
        // Node 24 gives its first thread this name, and thereby the whole program.
        name: if name == "MainThread" { "node" } else { name }.to_owned(),
        terminal: fields.get(4)?.parse().ok().map(i32::cast_unsigned).filter(|device| *device != 0),
        started: fields.get(19)?.parse().ok()?,
        is_copy: fields.get(6)?.parse::<u32>().ok()? & HAS_NOT_CALLED_EXEC != 0,
    })
}

pub fn program(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe")).ok()
}

pub fn arguments(pid: u32) -> Vec<String> {
    let text = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let text = text.strip_suffix(b"\0").unwrap_or(&text);
    text.split(|b| *b == 0).map(|word| String::from_utf8_lossy(word).into_owned()).collect()
}

pub fn here() -> Place {
    let text = |path: &str| fs::read_to_string(path).unwrap_or_default().trim_end().to_owned();
    let space = fs::read_link("/proc/self/ns/pid").unwrap_or_default().to_string_lossy().into_owned();
    let mut machine = text("/etc/machine-id");
    if space != OUTERMOST {
        // Containers may have the same number, and even the same name, but not the same root directory.
        let root = fs::metadata("/").map_or(0, |meta| meta.ino());
        machine = format!("{machine} {} {root}", super::hostname());
    }
    Place { machine, boot: text("/proc/sys/kernel/random/boot_id"), space }
}

/// Whether we are in a space of our own, but have been started from outside. A container begins a session of its own.
pub fn is_in_sandbox() -> bool {
    // SAFETY: a plain system call. It says zero if the session has begun where we cannot see it.
    unsafe { libc::getsid(0) == 0 }
}

/// In a sandbox, some ancestor of ours is outside of it. Either the numbers of processes begin anew with the program
/// that has made the sandbox, or the ancestor is listed, but the kernel does not tell where it is.
pub fn is_blind() -> bool {
    // SAFETY: a plain system call.
    let user = unsafe { libc::geteuid() };
    let is_hidden = |process: &Process| {
        let dir = PathBuf::from(format!("/proc/{}", process.pid));
        // Programs that guard secrets belong to root here. Those are hidden from everybody, and so are those that may
        // do more than we, such as the one that has started all others on a desktop.
        fs::metadata(&dir).is_ok_and(|meta| meta.uid() == user)
            && fs::read_link(dir.join("cwd")).is_err_and(|error| error.kind() == ErrorKind::PermissionDenied)
            && capabilities(process.pid) & !capabilities(std::process::id()) == 0
    };
    fs::read_to_string("/proc/1/comm").is_ok_and(|name| name.trim() == "bwrap")
        || super::ancestors().iter().any(is_hidden)
        // Without this directory, nobody can be seen at all.
        || fs::symlink_metadata("/proc/self").is_err()
}

/// What a process may do beyond the rights of its user, one bit for each kind of thing.
fn capabilities(pid: u32) -> u64 {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let permitted = status.lines().find_map(|line| line.strip_prefix("CapPrm:"));
    permitted.and_then(|bits| u64::from_str_radix(bits.trim(), 16).ok()).unwrap_or(0)
}

pub fn directory(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

pub fn working_in(dir: &Path) -> Vec<Process> {
    all_pids().filter(|pid| directory(*pid).is_some_and(|path| path.starts_with(dir))).filter_map(find).collect()
}

pub fn is_behind_another_user(pid: u32) -> bool {
    let owner = |pid: &str| Some(fs::metadata(format!("/proc/{pid}")).ok()?.uid());
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let in_front = stat.rsplit_once(") ").and_then(|(_, fields)| fields.split(' ').nth(5));
    in_front.and_then(owner).is_some_and(|user| Some(user) != owner("self"))
}

pub fn having_open(file: &Path) -> Vec<Process> {
    let has_it = |pid: &u32| {
        let files = fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten();
        files.filter_map(|open| fs::read_link(open.path()).ok()).any(|open| open == file)
    };
    all_pids().filter(has_it).filter_map(find).collect()
}

pub fn listening_on(ports: Range<u16>) -> Vec<(u16, Process)> {
    let mut sockets = HashMap::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        for line in fs::read_to_string(table).unwrap_or_default().lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [_, local, _, "0A", _, _, _, _, _, inode, ..] = fields.as_slice() else {
                continue;
            };
            let port = local.rsplit_once(':').and_then(|(_, port)| u16::from_str_radix(port, 16).ok());
            if let Some(port) = port.filter(|port| ports.contains(port)) {
                sockets.insert(PathBuf::from(format!("socket:[{inode}]")), port);
            }
        }
    }
    let mut found = Vec::new();
    if sockets.is_empty() {
        return found;
    }
    for pid in all_pids() {
        for fd in fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten() {
            let port = fs::read_link(fd.path()).ok().and_then(|target| sockets.get(&target).copied());
            if let (Some(port), Some(process)) = (port, find(pid))
                && !found.contains(&(port, process.clone()))
            {
                found.push((port, process));
            }
        }
    }
    found
}

pub fn signal(pid: u32, force: bool) {
    if let Ok(pid @ 2..) = libc::pid_t::try_from(pid) {
        // SAFETY: plain system call. The number is above 1, so it means exactly one normal process.
        unsafe { libc::kill(pid, if force { libc::SIGKILL } else { libc::SIGTERM }) };
    }
}
