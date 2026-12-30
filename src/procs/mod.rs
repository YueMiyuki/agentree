//! Finds processes that use an environment.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(target_os = "macos")]
use macos as os;
#[cfg(windows)]
use windows as os;

pub use os::SECOND;
use serde::{Deserialize, Serialize};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// A running process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
    /// The number of the terminal that it belongs to: a shell, or a program that somebody has started there. Windows does
    /// not tell. There, any number means that the program that has started this one still runs.
    pub terminal: Option<u32>,
    /// When it started, in units that only this module understands. Tells apart processes that were
    /// given the same number one after the other.
    pub started: u64,
    /// It is only a copy of the program that has started it, while others have begun one of their own. Windows has no
    /// such copies.
    pub is_copy: bool,
}

/// Where the number of a process has a meaning: a machine or a container, from one start to the next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// Stays the same when the machine or the container is started again.
    machine: String,
    /// Is different after each start of the machine.
    boot: String,
    /// Is different in each container, because the numbers begin anew there.
    space: String,
}

/// The kernel of Linux calls the space by this name in which all processes are, also those in containers.
const OUTERMOST: &str = "pid:[4026531836]";

impl Place {
    pub fn here() -> &'static Self {
        static HERE: OnceLock<Place> = OnceLock::new();
        HERE.get_or_init(os::here)
    }

    /// Whether programs may run there that cannot be seen from here.
    pub fn is_hidden(&self) -> bool {
        self.is_hidden_from(Self::here(), &hostname(), os::is_in_sandbox)
    }

    /// Whether nothing runs there any more, because the machine or the container was started again.
    pub fn is_gone(&self) -> bool {
        self.is_gone_from(Self::here(), &hostname(), os::is_in_sandbox)
    }

    /// Whether it is another place with the same kernel: one of both is in a container on this machine. A process has
    /// another number there, but whoever holds a lock there is seen from here.
    pub fn shares_kernel(&self) -> bool {
        // Not every sandbox shows which start of the machine it is. And the space alone does not tell places apart: the
        // kernel gives the number of one that has ended to the next one.
        !self.boot.is_empty() && self.boot == Self::here().boot && self != Self::here()
    }

    fn is_hidden_from(&self, here: &Self, hostname: &str, is_in_sandbox: fn() -> bool) -> bool {
        let is_visible = self == here || self.boot == here.boot && here.space == OUTERMOST;
        !is_visible && !self.is_gone_from(here, hostname, is_in_sandbox)
    }

    fn is_gone_from(&self, here: &Self, hostname: &str, is_in_sandbox: fn() -> bool) -> bool {
        if self.boot != here.boot {
            // A container can have the number of the machine around it and still count starts of its own. A sandbox has the
            // name of the machine, too.
            let sandbox = format!("{} {hostname} ", here.machine);
            let is_around = here.space == OUTERMOST && !here.machine.is_empty();
            return self.machine == here.machine || is_around && self.machine.starts_with(&sandbox);
        }
        // A sandbox only looks like a container that was started again: it has the files and the name of what is around
        // it, where everything goes on.
        self.space != here.space && self.machine == here.machine && !is_in_sandbox()
    }
}

/// The name of this machine, or of the container that we are in. Empty if the system is not Linux.
fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim_end().to_owned()
}

/// Looks up a process.
pub fn find(pid: u32) -> Option<Process> {
    os::find(pid)
}

/// All processes that the system shows us, also those of other users.
pub fn all() -> Vec<Process> {
    os::all()
}

/// The file that a process runs.
pub fn program(pid: u32) -> Option<PathBuf> {
    os::program(pid)
}

/// The words with which a process was started, or what it has put in their place to describe itself.
pub fn arguments(pid: u32) -> Vec<String> {
    os::arguments(pid)
}

/// Whether a sandbox hides the programs outside of it. Then nobody can tell from here who works where.
pub fn is_blind() -> bool {
    os::is_blind()
}

/// The working directory of a process of this user.
pub fn directory(pid: u32) -> Option<PathBuf> {
    os::directory(pid)
}

/// Processes of this user whose working directory is `dir` or below it.
pub fn working_in(dir: &Path) -> Vec<Process> {
    os::working_in(dir)
}

/// Processes of this user that have a file open. Windows does not tell.
pub fn having_open(file: &Path) -> Vec<Process> {
    os::having_open(file)
}

/// Processes that listen on a TCP port in the range, with the port.
pub fn listening_on(ports: Range<u16>) -> Vec<(u16, Process)> {
    os::listening_on(ports)
}

/// This process and all that led to it, nearest first.
pub fn ancestors() -> &'static [Process] {
    static ANCESTORS: OnceLock<Vec<Process>> = OnceLock::new();
    ANCESTORS.get_or_init(|| {
        let mut found = chain(std::process::id());
        // In a container, this can be an agent or a shell.
        if found.last().is_some_and(|last| last.parent == 1) {
            found.extend(find(1));
        }
        found
    })
}

/// A process and all that led to it, nearest first. The first process of the system is left out, because it has led to
/// everything.
pub fn chain(pid: u32) -> Vec<Process> {
    let mut found: Vec<Process> = Vec::new();
    let mut next = find(pid);
    while let Some(process) = next {
        if found.iter().any(|seen| seen.pid == process.pid) {
            break;
        }
        next = if process.parent > 1 { find(process.parent) } else { None };
        found.push(process);
    }
    found
}

/// A process with all that it has started, and what that has started. A program is missing if the one that has started it has
/// ended, as with servers that stay in the background.
pub fn family(pid: u32) -> Vec<Process> {
    let mut others = all();
    let mut found: Vec<Process> = others.extract_if(.., |process| process.pid == pid).collect();
    let mut next = 0;
    while let Some(parent) = found.get(next).map(|process| process.pid) {
        found.extend(others.extract_if(.., |process| process.parent == parent));
        next += 1;
    }
    found
}

/// Whether a program of another user is in the foreground of the terminal to which a process belongs, as with `sudo`.
/// The other functions do not know where such a program works.
pub fn is_behind_another_user(process: &Process) -> bool {
    os::is_behind_another_user(process.pid)
}

pub fn is_running(process: &Process) -> bool {
    find(process.pid).is_some_and(|now| now.started == process.started)
}

/// Asks processes to end. On Windows, that ends them at once.
pub fn ask_to_end(processes: &[Process]) {
    processes.iter().filter(|process| is_running(process)).for_each(|process| os::signal(process.pid, false));
}

/// Waits until processes have ended, but not longer than the limit. Returns those that are still there.
pub fn outlast(processes: &[Process], limit: Duration) -> Vec<Process> {
    let start = Instant::now();
    loop {
        let left: Vec<Process> = processes.iter().filter(|process| is_running(process)).cloned().collect();
        if left.is_empty() || start.elapsed() > limit {
            return left;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Asks processes to end, and ends those that have not done that within the limit. Returns those that are still there.
pub fn stop(processes: &[Process], limit: Duration) -> Vec<Process> {
    ask_to_end(processes);
    let left = outlast(processes, limit);
    left.iter().for_each(|process| os::signal(process.pid, true));
    outlast(&left, Duration::from_secs(2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::process::Stdio;

    fn place(machine: &str, boot: &str, space: &str) -> Place {
        Place { machine: machine.into(), boot: boot.into(), space: space.into() }
    }

    /// Whether programs at one place may be hidden from another one, on a machine with the name `laptop`.
    fn is_hidden(there: &Place, here: &Place, is_in_sandbox: fn() -> bool) -> bool {
        there.is_hidden_from(here, "laptop", is_in_sandbox)
    }

    #[test]
    fn programs_outside_of_a_container_are_hidden_but_not_those_inside() {
        let (outside, inside) = (place("laptop", "1", OUTERMOST), place("4d1c0a7e", "1", "pid:[7]"));
        assert!(is_hidden(&outside, &inside, || false));
        assert!(!is_hidden(&inside, &outside, || false));
        assert!(is_hidden(&inside, &place("macos", "", ""), || false));
    }

    #[test]
    fn programs_from_before_a_start_are_gone_and_not_hidden() {
        let container = place("4d1c0a7e", "1", "pid:[7]");
        assert!(!is_hidden(&container, &place("4d1c0a7e", "1", "pid:[8]"), || false));
        assert!(!is_hidden(&container, &place("4d1c0a7e", "2", "pid:[7]"), || false));
        assert!(!is_hidden(&place("0b5e", "1", OUTERMOST), &place("0b5e", "2", OUTERMOST), || false));
    }

    #[test]
    fn a_sandbox_ends_with_its_machine_but_a_container_may_go_on() {
        let machine = place("0b5e", "2", OUTERMOST);
        let inside = |machine, boot| place(machine, boot, "pid:[7]");
        assert!(!is_hidden(&inside("0b5e laptop 2", "1"), &machine, || false));
        // A container with a number of its own can be on another machine. One with that of this machine runs here.
        assert!(is_hidden(&inside("4d1c devbox 2", "1"), &machine, || false));
        assert!(is_hidden(&inside("0b5e devbox 2", "1"), &machine, || false));
        assert!(is_hidden(&machine, &inside("0b5e devbox 2", "1"), || false));
        // Not every system has a number.
        assert!(is_hidden(&inside(" laptop 2", "1"), &place("", "2", OUTERMOST), || false));
    }

    #[test]
    fn what_is_around_a_sandbox_goes_on() {
        let machine = place("0b5e", "2", OUTERMOST);
        assert!(is_hidden(&machine, &place("0b5e laptop 2", "2", "pid:[7]"), || true));
        // Some sandboxes do not even show which start it is.
        assert!(is_hidden(&machine, &place("0b5e  2", "", ""), || true));
    }

    #[test]
    fn programs_around_a_sandbox_are_hidden_although_it_looks_like_a_new_start() {
        let around = place("4d1c0a7e", "1", "pid:[7]");
        assert!(is_hidden(&around, &place("4d1c0a7e", "1", "pid:[8]"), || true));
    }

    #[test]
    fn find_knows_this_process() {
        assert_eq!(find(std::process::id()).unwrap().pid, std::process::id());
    }

    #[test]
    fn find_does_not_invent_processes() {
        assert_eq!(find(0x3fff_fff0), None);
    }

    #[test]
    fn arguments_begin_with_the_program() {
        let found = arguments(std::process::id());
        let expected: Vec<String> = std::env::args().collect();
        assert_eq!(found, expected);
    }

    #[test]
    fn listening_on_finds_this_process() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let found: Vec<_> = listening_on(port..port + 1).into_iter().map(|(_, process)| process.pid).collect();
        // A program that another test starts has everything open that we have, until it begins to run.
        assert!(found.contains(&std::process::id()), "{found:?}");
    }

    #[cfg(unix)]
    #[test]
    fn having_open_finds_this_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = crate::path::canonical(dir.path()).unwrap().join("a");
        let file = std::fs::File::create(&path).unwrap();
        let is_open = || having_open(&path).iter().any(|process| process.pid == std::process::id());
        assert!(is_open());
        drop(file);
        assert!(!is_open());
    }

    #[test]
    fn ancestors_starts_with_this_process() {
        assert!(ancestors().len() > 1);
        assert_eq!(ancestors()[0].pid, std::process::id());
    }

    /// The number of a process that has ended soon belongs to another one, which has nothing to do with it.
    #[cfg(windows)]
    #[test]
    fn a_program_whose_starter_has_ended_has_no_parent() {
        let dir = tempfile::tempdir().unwrap();
        let mut starter = std::process::Command::new("cmd");
        starter.args(["/c", "start", "/b", "ping", "-n", "60", "127.0.0.1"]).current_dir(dir.path());
        starter.stdout(Stdio::null()).status().unwrap();
        let found = working_in(&crate::path::canonical(dir.path()).unwrap());
        assert_eq!(stop(&found, Duration::from_secs(3)), []);
        assert_eq!(found.iter().map(|process| (process.parent, process.terminal)).collect::<Vec<_>>(), [(0, None)]);
    }

    #[test]
    fn working_in_finds_a_process_that_was_started_behind_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real"), dir.path().join("link"));
        std::fs::create_dir(&real).unwrap();
        crate::fsx::make_dir_link(&real, &link).unwrap();
        let words = if cfg!(windows) { ["ping", "-n", "60", "127.0.0.1"] } else { ["sh", "-c", "exec sleep $0", "60"] };
        let mut child = std::process::Command::new(words[0]);
        let mut child = child.args(&words[1..]).current_dir(&link).stdout(Stdio::null()).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let found = working_in(&crate::path::canonical(&real).unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(found.iter().map(|process| process.pid).collect::<Vec<_>>(), [child.id()]);
    }

    #[test]
    fn working_in_finds_a_process_by_its_directory_and_stop_ends_it() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("a").join("b");
        std::fs::create_dir_all(&inside).unwrap();
        let words = if cfg!(windows) { ["ping", "-n", "60", "127.0.0.1"] } else { ["sh", "-c", "exec sleep $0", "60"] };
        let mut child = std::process::Command::new(words[0]);
        let mut child = child.args(&words[1..]).current_dir(&inside).stdout(Stdio::null()).spawn().unwrap();
        // Until the child runs its own program, its directory is still ours.
        std::thread::sleep(Duration::from_millis(200));
        let found = working_in(&crate::path::canonical(dir.path()).unwrap());
        assert_eq!(found.iter().map(|process| process.pid).collect::<Vec<_>>(), [child.id()]);
        // A child that has ended stays visible until its parent has asked for the result.
        let waiter = std::thread::spawn(move || child.wait());
        assert_eq!(stop(&found, Duration::from_secs(3)), []);
        waiter.join().unwrap().unwrap();
    }
}
