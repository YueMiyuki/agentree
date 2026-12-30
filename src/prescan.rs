//! Lets macOS examine programs before somebody waits for them.
//!
//! The system checks every program and library when it is used for the first time, which takes up to half
//! a second for a large one and five seconds for a Python environment with many. A copy counts as new.
//! Mapping a file for execution causes the same check, and its result is remembered.
//!
//! The service of macOS that does this can crash if the file is deleted in the meantime. So only installed packages are
//! examined: the first build replaces the programs that came with a build directory.

use crate::fsx::{self, Kind};
use crate::git::Repo;
use crate::listing::Listing;
use crate::par;
use crate::policy::{Class, class_of};
use crate::state::{self, Phase};
use crate::submodules;
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// More threads than this gain nothing and would slow down whoever has started to work.
const THREADS: usize = 4;

/// Examines the programs in the packages of a checkout, as long as somebody has it. Writes nothing there, because others
/// may delete it at any time.
pub fn run(top: &Path) -> Result<()> {
    #[cfg(unix)]
    limit_time();
    let (store, slot) = state::containing(top).context("this is not a checkout of agentree")?;
    // An agent may be at work there already.
    let repo = Repo { runs_code: |_| false, ..Repo::find(top)? };
    let index = submodules::files_of(&repo, top)?;
    let listed = Listing::recorded(top).context("nobody has listed what is in it")?.refresh(top, &index);
    let is_in_use = || store.load(&slot.id).is_some_and(|now| now.phase == Phase::Ready && now.sealed == slot.sealed);
    // Taken from the end, so the largest come first.
    par::run(THREADS, installed_programs(top, &listed), |(_, path), _| {
        if is_in_use() {
            map(&path);
        }
    });
    Ok(())
}

/// The programs and libraries in those of the `listed` directories that hold packages, from the smallest to the largest.
fn installed_programs(top: &Path, listed: &BTreeSet<PathBuf>) -> Vec<(u64, PathBuf)> {
    let found: Mutex<Vec<(u64, PathBuf)>> = Mutex::new(Vec::new());
    for path in listed.iter().map(|path| top.join(path)).filter(|path| class_of(path) == Class::Dependencies) {
        fsx::walk(&path, |file, item| {
            if item.meta.kind == Kind::File && is_program(file, item.meta.mode) {
                par::lock(&found).push((item.meta.size, file.to_path_buf()));
            }
            true
        });
    }
    let mut found = found.into_inner().unwrap_or_default();
    found.sort_unstable();
    found
}

/// Makes the system end this process after a while. If a program is deleted while macOS examines it, there may never be
/// an answer.
#[cfg(unix)]
fn limit_time() {
    // The tests, which use a debug build, cannot wait for two minutes.
    const SECONDS: u32 = if cfg!(debug_assertions) { 1 } else { 120 };
    // SAFETY: both calls only set what happens to this process, and nothing else in it uses this signal.
    unsafe {
        libc::signal(libc::SIGALRM, libc::SIG_DFL);
        libc::alarm(SECONDS);
    }
}

/// Whether the system would check the file before it is used.
fn is_program(path: &Path, mode: u32) -> bool {
    let is_library = path.extension().is_some_and(|e| e == "node" || e == "dylib" || e == "so");
    let is_script_place = path.parent().is_some_and(|dir| dir.ends_with(".bin") || dir.ends_with("bin"));
    if mode & 0o111 == 0 && !is_library {
        return false;
    }
    let mut start = [0; 4];
    if File::open(path).and_then(|mut file| file.read_exact(&mut start)).is_err() {
        return false;
    }
    let is_native = matches!(u32::from_le_bytes(start), 0xfeed_facf | 0xfeed_face | 0xbeba_feca | 0xbfba_feca);
    is_native || (is_script_place && start.starts_with(b"#!"))
}

#[cfg(unix)]
fn map(path: &Path) {
    use std::os::fd::AsRawFd;
    let Ok(file) = File::open(path) else { return };
    let Some(size) = file.metadata().ok().and_then(|meta| usize::try_from(meta.len()).ok()) else {
        return;
    };
    let access = libc::PROT_READ | libc::PROT_EXEC;
    // SAFETY: a private mapping of an open file at an address that the system chooses.
    let place = unsafe { libc::mmap(std::ptr::null_mut(), size, access, libc::MAP_PRIVATE, file.as_raw_fd(), 0) };
    // Files without a signature that the system accepts are refused, but the check has taken place.
    if place != libc::MAP_FAILED {
        // SAFETY: the mapping was just made with this size, and nothing refers to it.
        unsafe { libc::munmap(place, size) };
    }
}

#[cfg(windows)]
fn map(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_programs_leaves_out_what_a_build_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let listed: BTreeSet<PathBuf> = ["dist", "node_modules", "target"].map(PathBuf::from).into();
        for path in &listed {
            std::fs::create_dir(dir.path().join(path)).unwrap();
            for name in ["addon.node", "addon.txt"] {
                std::fs::write(dir.path().join(path).join(name), 0xfeed_facf_u32.to_le_bytes()).unwrap();
            }
        }
        let expected = dir.path().join("node_modules").join("addon.node");
        assert_eq!(installed_programs(dir.path(), &listed), [(4, expected)]);
    }
}
