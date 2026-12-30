//! Unix implementation of the file-system primitives.

use super::{Item, Kind, Meta};
use std::ffi::CString;
use std::fs::{self, FileTimes, OpenOptions, Permissions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub use std::fs::rename;

/// Only on Windows, some names have a special meaning.
pub fn literal(path: &Path) -> &Path {
    path
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn describe(meta: &fs::Metadata) -> Meta {
    let kind = meta.file_type();
    let kind = if kind.is_dir() {
        Kind::Dir
    } else if kind.is_symlink() {
        Kind::Link
    } else if kind.is_file() {
        Kind::File
    } else {
        debug_assert!(kind.is_socket() || kind.is_fifo() || kind.is_block_device() || kind.is_char_device());
        Kind::Other
    };
    let nanos = |seconds: i64, rest: i64| i128::from(seconds) * 1_000_000_000 + i128::from(rest);
    let ctime = nanos(meta.ctime(), meta.ctime_nsec());
    Meta {
        kind,
        size: meta.len(),
        mtime: nanos(meta.mtime(), meta.mtime_nsec()),
        ctime,
        latest: ctime,
        mode: meta.mode() & 0o7777,
        links: meta.nlink(),
    }
}

pub fn list(dir: &Path) -> io::Result<Vec<Item>> {
    let mut items = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        match entry.metadata() {
            Ok(meta) => items.push(Item { name: entry.file_name(), meta: describe(&meta) }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(items)
}

pub fn meta(path: &Path) -> io::Result<Meta> {
    fs::symlink_metadata(path).map(|meta| describe(&meta))
}

pub fn device(path: &Path) -> u64 {
    fs::symlink_metadata(path).map_or(0, |meta| meta.dev())
}

/// Drives with letters exist only on Windows.
pub fn share(_letter: char) -> Option<String> {
    None
}

/// Tells apart all files and directories that exist at the same time.
pub fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path).ok().map(|meta| (meta.dev(), meta.ino()))
}

/// What is in the list of a directory is always true.
pub fn current(_path: &Path, listed: &Meta) -> Meta {
    *listed
}

/// How many names a file has.
pub fn names(_file: &Path, meta: &Meta) -> u64 {
    meta.links
}

/// The kernel runs clone calls one after the other, so threads only add overhead on macOS.
pub fn copy_threads() -> usize {
    if cfg!(target_os = "macos") { 1 } else { crate::par::io_threads() }
}

/// Clones a whole directory tree in one call. Leaves nothing behind when it fails.
#[cfg(target_os = "macos")]
pub fn clone_tree(from: &Path, to: &Path) -> bool {
    clone_path(from, to).is_ok()
}

#[cfg(not(target_os = "macos"))]
pub fn clone_tree(_from: &Path, _to: &Path) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn clone_path(from: &Path, to: &Path) -> io::Result<()> {
    const CLONE_NOFOLLOW: u32 = 1;
    const CLONE_NOOWNERCOPY: u32 = 2;
    let (from, to) = (c_path(from)?, c_path(to)?);
    // SAFETY: both arguments are NUL-terminated strings that live until the call returns.
    check(unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), CLONE_NOFOLLOW | CLONE_NOOWNERCOPY) })
}

#[cfg(target_os = "macos")]
pub fn can_clone(sample: &Path, probe: &Path) -> bool {
    clone_path(sample, probe).is_ok()
}

#[cfg(target_os = "macos")]
pub fn copy_file(from: &Path, to: &Path, meta: &Meta, clones: bool) -> io::Result<()> {
    if clones && clone_path(from, to).is_ok() {
        return Ok(());
    }
    copy_contents(from, to, meta, |_, _| false)
}

#[cfg(not(target_os = "macos"))]
fn share_blocks(from: &fs::File, to: &fs::File) -> bool {
    // SAFETY: FICLONE takes the descriptor of an open file; both files outlive the call.
    unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE as _, from.as_raw_fd()) == 0 }
}

#[cfg(not(target_os = "macos"))]
pub fn can_clone(sample: &Path, probe: &Path) -> bool {
    let (Ok(from), Ok(to)) = (fs::File::open(sample), fs::File::create(probe)) else {
        return false;
    };
    share_blocks(&from, &to)
}

#[cfg(not(target_os = "macos"))]
pub fn copy_file(from: &Path, to: &Path, meta: &Meta, clones: bool) -> io::Result<()> {
    copy_contents(from, to, meta, |a, b| clones && share_blocks(a, b))
}

fn copy_contents(from: &Path, to: &Path, meta: &Meta, share: impl Fn(&fs::File, &fs::File) -> bool) -> io::Result<()> {
    let source = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(from)?;
    let target = OpenOptions::new().write(true).create_new(true).mode(meta.mode & 0o777).open(to)?;
    if meta.size > 0 && !share(&source, &target) {
        // A part of a file would look like the whole.
        copy_data(&source, &target).inspect_err(|_| drop(fs::remove_file(to)))?;
    }
    // The umask may have removed bits.
    target.set_permissions(Permissions::from_mode(meta.mode & 0o777))?;
    let time = super::system_time(meta.mtime);
    target.set_times(FileTimes::new().set_modified(time).set_accessed(time))
}

/// Copies what is in a file, but not its holes, which can be larger than the disk.
fn copy_data(mut from: &fs::File, mut to: &fs::File) -> io::Result<()> {
    let meta = from.metadata()?;
    let (size, space) = (meta.len(), meta.blocks() * 512);
    if space >= size {
        return io::copy(&mut from, &mut to).map(drop);
    }
    let find = |what: libc::c_int, start: u64| {
        let start = libc::off_t::try_from(start).map_err(io::Error::other)?;
        // SAFETY: the call only moves the position in an open file.
        let found = unsafe { libc::lseek(from.as_raw_fd(), start, what) };
        u64::try_from(found).map_err(|_| io::Error::last_os_error())
    };
    let mut start = 0;
    while start < size {
        // Not every file system can tell.
        let end = find(libc::SEEK_HOLE, start).unwrap_or(size);
        from.seek(SeekFrom::Start(start))?;
        to.seek(SeekFrom::Start(start))?;
        io::copy(&mut from.take(end - start), &mut to)?;
        start = match find(libc::SEEK_DATA, end) {
            Err(error) if end < size && error.raw_os_error() != Some(libc::ENXIO) => return Err(error),
            next => next.unwrap_or(size),
        };
    }
    to.set_len(size)
}

/// Recreates the link `_like` with another target.
pub fn make_link(target: &Path, _like: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

pub fn make_dir_link(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

pub fn make_file_link(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, Permissions::from_mode(mode))
}

/// Gives a directory its final permissions and time.
pub fn finish_dir(dir: &Path, meta: &Meta) -> io::Result<()> {
    set_mtime(dir, meta.mtime)?;
    fs::set_permissions(dir, Permissions::from_mode(meta.mode))
}

fn set_time(path: &Path, modified: libc::timespec) -> io::Result<()> {
    let path = c_path(path)?;
    let times = [libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT }, modified];
    // SAFETY: `path` is NUL-terminated and `times` has the two elements that the call reads.
    check(unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) })
}

/// Sets the modification time to now.
pub fn touch(path: &Path) -> io::Result<()> {
    set_time(path, libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW })
}

/// Sets the modification time, in nanoseconds since 1970.
pub fn set_mtime(path: &Path, nanos: i128) -> io::Result<()> {
    let (seconds, rest) = (nanos.div_euclid(1_000_000_000), nanos.rem_euclid(1_000_000_000));
    let invalid = |_| io::Error::from(io::ErrorKind::InvalidInput);
    set_time(
        path,
        libc::timespec {
            tv_sec: libc::time_t::try_from(seconds).map_err(invalid)?,
            tv_nsec: libc::c_long::try_from(rest).map_err(invalid)?,
        },
    )
}

pub fn remove_leaf(path: &Path, _kind: Kind) -> io::Result<()> {
    fs::remove_file(path)
}

/// Best effort: makes it possible to delete the path or, for a directory, what is in it. The permissions of a file do
/// not matter for that, and they may be those of the same file under another name.
pub fn make_writable(path: &Path) {
    #[cfg(target_os = "macos")]
    if let Ok(path) = c_path(path) {
        // SAFETY: `path` is NUL-terminated. Clears flags such as "immutable".
        let _ = unsafe { libc::lchflags(path.as_ptr(), 0) };
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.is_dir()
    {
        let _ = fs::set_permissions(path, Permissions::from_mode(meta.mode() | 0o700));
    }
}

pub fn is_busy(_error: &io::Error) -> bool {
    false
}
