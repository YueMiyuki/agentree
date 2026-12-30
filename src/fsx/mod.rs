//! File-system operations: clone, compare, scan and delete whole trees.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as os;
#[cfg(windows)]
use windows as os;

use crate::par;
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use os::{device, literal, make_dir_link, make_file_link, make_link, set_mtime, share, touch};

/// What a directory entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// A symbolic link or, on Windows, a junction.
    Link,
    /// A socket, pipe or device.
    Other,
}

/// Information about a file, link or directory; links are not followed.
#[derive(Debug, Clone, Copy)]
pub struct Meta {
    pub kind: Kind,
    pub size: u64,
    /// Modification time in nanoseconds since 1970.
    pub mtime: i128,
    /// Time of the last change to contents or attributes. Programs cannot set it. On Windows, where virus
    /// scanners move it, this is the time of the last change to the contents or of the creation of the file,
    /// whichever is later.
    pub ctime: i128,
    /// Time of the last change of any kind, such as another name. The same as `ctime`, except on Windows, where it
    /// includes what virus scanners do.
    pub latest: i128,
    pub mode: u32,
    /// Number of names of the file; 1 where it is not known.
    pub links: u64,
}

/// A directory entry.
#[derive(Debug, Clone)]
pub struct Item {
    pub name: OsString,
    pub meta: Meta,
}

/// Lists a directory with information about every entry.
pub fn list(dir: &Path) -> io::Result<Vec<Item>> {
    os::list(dir)
}

/// What is true now of something that [`list`] has found. On Windows, the times in the list can be behind.
pub fn current(path: &Path, listed: &Meta) -> Meta {
    os::current(path, listed)
}

/// The paths of the entries of a directory. None if it cannot be read.
pub fn children(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path()).collect()
}

/// Information about one path; links are not followed.
pub fn meta(path: &Path) -> io::Result<Meta> {
    os::meta(path)
}

/// The time `nanos` nanoseconds after 1970, or before it if negative.
fn system_time(nanos: i128) -> SystemTime {
    let part = Duration::from_nanos_u128(nanos.unsigned_abs());
    if nanos >= 0 { UNIX_EPOCH + part } else { UNIX_EPOCH - part }
}

pub fn exists(path: &Path) -> bool {
    fs::symlink_metadata(literal(path)).is_ok()
}

/// Whether there is nothing at a path. If we are not allowed to look, nobody knows.
pub fn is_gone(path: &Path) -> bool {
    fs::symlink_metadata(literal(path)).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// Whether there is anything but empty directories at a path. One that cannot be read may hold something.
pub fn has_files(path: &Path) -> bool {
    let has_inside = |items: fs::ReadDir| items.flatten().any(|item| has_files(&item.path()));
    match meta(path) {
        Ok(meta) if meta.kind == Kind::Dir => fs::read_dir(path).map_or(true, has_inside),
        found => found.is_ok(),
    }
}

/// Whether two paths lead to the same file or directory.
pub fn is_same(a: &Path, b: &Path) -> bool {
    os::identity(a).is_some_and(|a| os::identity(b) == Some(a))
}

/// The number of a file or directory on its volume. It stays the same as long as the file exists, also when the volume is
/// mounted again.
pub fn number(path: &Path) -> Option<String> {
    os::identity(path).map(|(_, number)| number.to_string())
}

/// Whether two paths are on the same volume. What does not exist counts as a part of the directory above it.
pub fn is_on_one_volume(a: &Path, b: &Path) -> bool {
    let volume = |path: &Path| path.ancestors().find_map(os::identity).map(|(volume, _)| volume);
    volume(a).is_some_and(|volume_of_a| volume(b) == Some(volume_of_a))
}

/// Whether nothing above `path`, which is relative to `top`, is a link or a file. What does not exist is no obstacle,
/// because it can be made.
///
/// Whatever is written or deleted behind a link belongs to somebody else.
pub fn is_within(top: &Path, path: &Path) -> bool {
    let is_dir = |dir: &Path| meta(dir).map_or(true, |meta| meta.kind == Kind::Dir);
    // Joined with an empty path, the top would end with a separator, and the system would follow a link.
    let mut above = path.ancestors().skip(1).filter(|dir| *dir != Path::new(""));
    is_dir(top) && above.all(|dir| is_dir(&top.join(dir)))
}

/// What to leave out and how to treat links when replicating a tree.
#[derive(Clone, Default)]
pub struct Replicate {
    /// Absolute source paths that must not appear in the copy.
    pub skip: BTreeSet<PathBuf>,
    /// Absolute links into the first path are made to point into the second.
    pub reroot: Option<(PathBuf, PathBuf)>,
    /// The volume can share blocks between files; see [`can_clone`].
    pub clones: bool,
    /// Files that have several names already get another one instead of being copied. Whoever changes such a file
    /// changes it everywhere.
    pub links: bool,
    /// Modification time of the copies. By default it is that of the originals.
    pub time: Option<i128>,
    /// What disappears while it is copied counts as missed, too. Git may have put it into another file.
    pub is_exact: bool,
    /// What could not be copied, and why. Several copies can share one list.
    pub missed: Arc<Mutex<BTreeMap<PathBuf, io::Error>>>,
}

impl Replicate {
    /// Whether a path, or a directory above it, must not appear in the copy.
    pub fn leaves_out(&self, path: &Path) -> bool {
        path.ancestors().any(|dir| self.skip.contains(dir))
    }

    fn skips(&self, path: &Path) -> bool {
        self.skip.contains(path)
    }

    fn skips_inside(&self, dir: &Path) -> bool {
        // What is in a directory comes right after it in the order of paths.
        let mut following = self.skip.range::<Path, _>((Bound::Excluded(dir), Bound::Unbounded));
        following.next().is_some_and(|skipped| skipped.starts_with(dir))
    }

    /// Where the copy of a link leads.
    fn target_of(&self, link: &Path) -> io::Result<PathBuf> {
        let target = fs::read_link(link)?;
        let inside = self.reroot.as_ref().and_then(|(old, new)| Some(new.join(target.strip_prefix(old).ok()?)));
        Ok(inside.unwrap_or(target))
    }

    /// Goes on without something that cannot be copied, because the rest is still useful. But if the disk is full, nothing
    /// else can be copied either.
    fn miss(&self, path: &Path, error: io::Error) -> Result<()> {
        if matches!(error.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded) {
            return Err(error).with_context(|| format!("cannot copy {}", path.display()));
        }
        // A program may have deleted a temporary file in the meantime.
        let is_gone = error.kind() == io::ErrorKind::NotFound && !exists(path);
        if self.is_exact || !is_gone {
            par::lock(&self.missed).insert(path.to_path_buf(), error);
        }
        Ok(())
    }

    /// Fails if something could not be copied.
    pub fn ensure_complete(&self) -> Result<()> {
        match par::lock(&self.missed).pop_first() {
            Some((path, error)) => Err(error).with_context(|| format!("cannot copy {}", path.display())),
            None => Ok(()),
        }
    }
}

/// Whether the system can clone a whole tree of directories in one call.
pub const CLONES_TREES: bool = cfg!(target_os = "macos");

/// Copies a file, link or directory tree to a path that does not exist yet.
///
/// Blocks are shared where the volume supports it. Files are not, unless `how` says so: an edit in one place would
/// show up in all others. Contents, permissions and modification times of files are the same as in the source; for
/// directories see [`copy_dir_times`]. What cannot be copied is left out, see [`Replicate::missed`].
pub fn replicate(from: &Path, to: &Path, how: &Replicate) -> Result<()> {
    let own = match meta(from) {
        Ok(own) => own,
        Err(error) => return how.miss(from, error),
    };
    if how.skips(from) {
        return Ok(());
    }
    if own.kind != Kind::Dir {
        return copy_leaf(from, to, &own, how);
    }
    let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let failed = AtomicBool::new(false);
    // Times and permissions of directories are set last: filling a directory changes its time, and a
    // read-only directory cannot be filled.
    let made: Mutex<Vec<(PathBuf, Meta)>> = Mutex::new(Vec::new());

    let copy_dir = |from: &Path, to: &Path, more: &mut Vec<(PathBuf, PathBuf)>| {
        // One call for a whole tree, where the system has one.
        if how.clones && how.time.is_none() && !how.skips_inside(from) && os::clone_tree(from, to) {
            return Ok(());
        }
        let begin = || {
            let found = (list(from)?, meta(from)?);
            fs::create_dir(literal(to)).map(|()| found)
        };
        let (items, own) = match begin() {
            Ok(found) => found,
            Err(error) => return how.miss(from, error),
        };
        for item in items {
            let (source, target) = (from.join(&item.name), to.join(&item.name));
            if how.skips(&source) {
                continue;
            }
            match item.meta.kind {
                Kind::Dir => more.push((source, target)),
                _ => copy_leaf(&source, &target, &item.meta, how)?,
            }
        }
        par::lock(&made).push((to.to_path_buf(), own));
        Ok(())
    };

    par::run(os::copy_threads(), vec![(from.to_path_buf(), to.to_path_buf())], |(from, to), more| {
        if !failed.load(Ordering::Relaxed)
            && let Err(error) = copy_dir(&from, &to, more)
        {
            failed.store(true, Ordering::Relaxed);
            par::lock(&failure).get_or_insert(error);
        }
    });
    for (dir, meta) in par::lock(&made).iter() {
        os::finish_dir(dir, meta).with_context(|| format!("cannot update {}", dir.display()))?;
    }
    par::lock(&failure).take().map_or(Ok(()), Err)
}

/// Gives directories in `to` the modification time they have in `from`.
///
/// Needed after [`replicate`] on macOS where something compares directory times: cloning a tree in one
/// call keeps the times of files but not of directories. It is not done for every directory because
/// that takes as long as the clone.
pub fn copy_dir_times(from: &Path, to: &Path, dirs: Vec<PathBuf>) {
    par::run(par::io_threads(), dirs, |dir, _| {
        if let Ok(own) = meta(&from.join(&dir)) {
            // Best effort: a wrong time costs a rebuild, not correctness.
            let _ = set_mtime(&to.join(&dir), own.mtime);
        }
    });
}

/// Copies anything that is not a directory.
fn copy_leaf(from: &Path, to: &Path, meta: &Meta, how: &Replicate) -> Result<()> {
    let copied = match meta.kind {
        Kind::Link => how.target_of(from).and_then(|target| os::make_link(&target, from, to)),
        // Can fail, because a file system limits the number of names.
        Kind::File if how.links && os::names(from, meta) > 1 && fs::hard_link(literal(from), literal(to)).is_ok() => {
            Ok(())
        }
        Kind::File => {
            os::copy_file(from, to, meta, how.clones).and_then(|()| how.time.map_or(Ok(()), |time| set_mtime(to, time)))
        }
        Kind::Dir | Kind::Other => Ok(()),
    };
    copied.or_else(|error| how.miss(from, error))
}

/// Makes `to` equal to `from`, without writing files that are already equal.
///
/// A file counts as equal if permissions, size and modification time agree, or permissions and contents. In the second
/// case it gets the time of the other one, unless copies get another time.
/// Paths for which `keep` returns true are not touched; it is given paths relative to `to`.
pub fn mirror(from: &Path, to: &Path, how: &Replicate, keep: &(dyn Fn(&Path) -> bool + Sync)) -> Result<()> {
    let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let sync_dir = |rel: PathBuf, more: &mut Vec<PathBuf>| {
        if let Err(error) = mirror_dir(from, to, &rel, how, keep, more) {
            par::lock(&failure).get_or_insert(error);
        }
    };
    match (meta(from), meta(to)) {
        (Ok(a), Ok(b)) if (a.kind, b.kind) == (Kind::Dir, Kind::Dir) => {
            par::run(par::io_threads(), vec![PathBuf::new()], sync_dir);
            par::lock(&failure).take().map_or(Ok(()), Err)
        }
        (Ok(a), Ok(b)) => renew(from, to, &a, &b, how),
        _ => {
            remove(to)?;
            replicate(from, to, how)
        }
    }
}

/// Replaces what is at `to` by a copy of `from`, unless both are equal and only the time has to be corrected.
fn renew(from: &Path, to: &Path, wanted: &Meta, present: &Meta, how: &Replicate) -> Result<()> {
    let is_dated = how.time.is_some() || wanted.kind != Kind::File || wanted.mtime == present.mtime;
    // By its other names, a file may belong to somebody else.
    let correct_time = || os::names(to, present) < 2 && set_mtime(to, wanted.mtime).is_ok();
    if is_equal(from, to, wanted, present, how) && (is_dated || correct_time()) {
        return Ok(());
    }
    remove(to)?;
    replicate(from, to, how)
}

fn mirror_dir(
    from: &Path,
    to: &Path,
    rel: &Path,
    how: &Replicate,
    keep: &(dyn Fn(&Path) -> bool + Sync),
    more: &mut Vec<PathBuf>,
) -> Result<()> {
    let (source, target) = (from.join(rel), to.join(rel));
    let mut wanted = list(&source).or_else(|error| how.miss(&source, error).map(|()| Vec::new()))?;
    let mut present = list(&target).with_context(|| format!("cannot read {}", target.display()))?;
    wanted.retain(|item| item.meta.kind != Kind::Other && !how.skips(&source.join(&item.name)));
    wanted.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    present.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    for old in &present {
        let known = wanted.binary_search_by(|item| item.name.cmp(&old.name)).is_ok();
        if !known && !keep(&rel.join(&old.name)) {
            remove(&target.join(&old.name))?;
        }
    }
    for item in wanted {
        let path = rel.join(&item.name);
        if keep(&path) {
            continue;
        }
        let (source, target) = (source.join(&item.name), target.join(&item.name));
        match present.binary_search_by(|old| old.name.cmp(&item.name)).map(|i| &present[i].meta) {
            Ok(old) if old.kind == Kind::Dir && item.meta.kind == Kind::Dir => more.push(path),
            Ok(old) => renew(&source, &target, &item.meta, old, how)?,
            Err(_) => replicate(&source, &target, how)?,
        }
    }
    Ok(())
}

/// Whether [`mirror`] would leave `to` as it is. Says nothing about what is in a directory.
pub fn is_equal(from: &Path, to: &Path, a: &Meta, b: &Meta, how: &Replicate) -> bool {
    /// Larger files are copied again, which takes less time than reading both.
    const READABLE: u64 = 1 << 20;
    match (a.kind, b.kind) {
        (Kind::File, Kind::File) => {
            let same_text = || a.size <= READABLE && matches!((fs::read(from), fs::read(to)), (Ok(a), Ok(b)) if a == b);
            a.size == b.size && a.mode == b.mode && (a.mtime == b.mtime || same_text())
        }
        (Kind::Link, Kind::Link) => matches!((how.target_of(from), fs::read_link(to)), (Ok(a), Ok(b)) if a == b),
        _ => false,
    }
}

/// Whether anything below `root` was changed after `since`.
///
/// `ignore` is given the name of each entry. With `names`, entries that were added or deleted count as
/// well, which shows in the time of their directory.
pub fn has_changed(root: &Path, since: i128, names: bool, ignore: &(dyn Fn(&OsStr) -> bool + Sync)) -> bool {
    let found = AtomicBool::new(false);
    par::run(par::io_threads(), vec![root.to_path_buf()], |dir, more| {
        if found.load(Ordering::Relaxed) {
            return;
        }
        for item in list(&dir).unwrap_or_default().into_iter().filter(|item| !ignore(&item.name)) {
            let (path, is_dir) = (dir.join(&item.name), item.meta.kind == Kind::Dir);
            let meta = if is_dir && names { os::current(&path, &item.meta) } else { item.meta };
            // A file that package managers share between projects counts as changed whenever it gets another name.
            let is_shared = !is_dir && meta.links > 1;
            let changed = if is_shared { meta.mtime } else { meta.ctime };
            if changed > since && (names || !is_dir) {
                found.store(true, Ordering::Relaxed);
                return;
            }
            if is_dir {
                more.push(path);
            }
        }
    });
    found.into_inner()
}

/// Calls `visit` for every entry below `root`, on several threads. Links are not followed, not even if `root` is one.
/// A directory is entered only if `visit` returns true for it.
pub fn walk(root: &Path, visit: impl Fn(&Path, &Item) -> bool + Sync) {
    if !meta(root).is_ok_and(|meta| meta.kind == Kind::Dir) {
        return;
    }
    par::run(par::io_threads(), vec![root.to_path_buf()], |dir, more| {
        let Ok(items) = list(&dir) else { return };
        for item in items {
            let path = dir.join(&item.name);
            if visit(&path, &item) && item.meta.kind == Kind::Dir {
                more.push(path);
            }
        }
    });
}

/// Deletes a file, link or tree. Links are removed, never followed. A missing path is not an error. If something cannot
/// be deleted, everything else in the tree is deleted nevertheless.
pub fn remove(path: &Path) -> Result<()> {
    // There is little left to do when it is tried again, because everything that can be deleted is gone.
    patiently(|| remove_now(path), |error| error.downcast_ref().is_some_and(os::is_busy))
}

fn remove_now(path: &Path) -> Result<()> {
    let context = || format!("cannot delete {}", path.display());
    let own = match meta(path) {
        Ok(own) => own,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(context),
    };
    if own.kind != Kind::Dir {
        return remove_leaf(path, own.kind).with_context(context);
    }
    let device = os::device(path);
    let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let dirs: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    par::run(par::io_threads(), vec![path.to_path_buf()], |dir, more| {
        let context = |p: &Path| format!("cannot delete {}", p.display());
        // If it cannot be examined, `list` finds out why.
        if os::device(&dir) != device && exists(&dir) {
            let error = anyhow::anyhow!("{} is on another volume; unmount it first", dir.display());
            // Counts more than other errors: with more rights, somebody could delete what is on that volume.
            *par::lock(&failure) = Some(error);
            return;
        }
        let items = match list(&dir).or_else(|_| {
            os::make_writable(&dir);
            list(&dir)
        }) {
            Ok(items) => items,
            Err(error) => {
                par::lock(&failure).get_or_insert(anyhow::Error::new(error).context(context(&dir)));
                return;
            }
        };
        for item in items {
            let child = dir.join(&item.name);
            if item.meta.kind == Kind::Dir {
                more.push(child);
                continue;
            }
            if let Err(error) = remove_leaf(&child, item.meta.kind)
                && error.kind() != io::ErrorKind::NotFound
            {
                par::lock(&failure).get_or_insert(anyhow::Error::new(error).context(context(&child)));
            }
        }
        // Parents come before their children, so the reverse order is safe for removal.
        par::lock(&dirs).push(dir);
    });
    let mut dirs = dirs.into_inner().unwrap_or_default();
    dirs.sort_unstable_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    for dir in dirs {
        let gone = fs::remove_dir(literal(&dir)).or_else(|_| {
            if let Some(parent) = dir.parent() {
                os::make_writable(parent);
            }
            fs::remove_dir(literal(&dir))
        });
        if let Err(error) = gone
            && error.kind() != io::ErrorKind::NotFound
        {
            let context = format!("cannot delete {}", dir.display());
            par::lock(&failure).get_or_insert(anyhow::Error::new(error).context(context));
        }
    }
    let failure = par::lock(&failure).take();
    failure.map_or(Ok(()), Err)
}

/// Deletes anything but a directory, even if it is protected or in a directory that may not be written to.
fn remove_leaf(path: &Path, kind: Kind) -> io::Result<()> {
    let remove_after = |obstacle: &Path| {
        os::make_writable(obstacle);
        os::remove_leaf(path, kind)
    };
    let gone = os::remove_leaf(path, kind).or_else(|_| remove_after(path.parent().unwrap_or(path)));
    // Not earlier, because this also changes the file under its other names.
    gone.or_else(|_| remove_after(path))
}

/// Creates a directory if it does not exist. The one above it must: if a repository was moved away while we work on
/// it, nothing may appear in its place.
pub fn ensure_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir(dir).or_else(|error| if error.kind() == io::ErrorKind::AlreadyExists { Ok(()) } else { Err(error) })
}

/// Writes a file so that readers see either the old or the new contents.
pub fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    write_new(path, None, false, &|file| file.write_all(contents))
}

/// Like [`write_atomic`], for a file that is written once and that nothing works without. After a power failure, others may
/// be there without their contents.
pub fn write_lasting(path: &Path, contents: &[u8]) -> Result<()> {
    write_new(path, None, false, &|file| file.write_all(contents).and_then(|()| file.sync_all()))
}

/// Like [`write_atomic`], for a file in a checkout. As long as it is not complete, it is at the path `draft`: git shows
/// every file that it does not know, and somebody could commit it.
pub fn write_by_draft(path: &Path, draft: &Path, contents: &[u8]) -> Result<()> {
    write_new(path, Some(draft), false, &|file| file.write_all(contents))
}

/// Like [`write_atomic`], for a file that only its owner may read. Windows protects files in the profile
/// of a user by itself.
pub fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    write_new(path, None, true, &|file| file.write_all(contents))
}

fn write_new(
    path: &Path,
    draft: Option<&Path>,
    private: bool,
    write: &dyn Fn(&mut fs::File) -> io::Result<()>,
) -> Result<()> {
    let context = || format!("cannot write {}", path.display());
    let dir = path.parent().context("path has no parent")?;
    ensure_dir(dir).with_context(context)?;
    let beside = || dir.join(format!(".{}.{}.tmp", crate::path::file_name(path), std::process::id()));
    let temporary = draft.map_or_else(beside, Path::to_path_buf);
    let mut options = fs::File::options();
    // Never opens what is there already: it may be a link, or a file that others can read.
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, if private { 0o600 } else { 0o666 });
    #[cfg(windows)]
    let _ = private;
    let file = options.open(&temporary).or_else(|error| {
        // Left behind by a process of the same number that was interrupted.
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
        fs::remove_file(&temporary)?;
        options.open(&temporary)
    });
    let written = file.and_then(|mut file| write(&mut file));
    let result = written.and_then(|()| rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
        if draft.is_some() {
            // For example because the checkout is on another volume than the repository.
            return write_new(path, None, private, write);
        }
    }
    result.with_context(context)
}

/// Replaces a file that may not be written to, keeping its permissions. Nobody can read the new one in the meantime.
/// `draft` is needed for one in a checkout, see [`write_by_draft`].
pub fn replace(path: &Path, draft: Option<&Path>, contents: &[u8], own: &Meta) -> Result<()> {
    write_new(path, draft, true, &|file| file.write_all(contents))?;
    os::set_mode(path, own.mode).with_context(|| format!("cannot update {}", path.display()))
}

/// The same for a file in a checkout, which `write` fills. It is a copy, and what protects the original protects the
/// copy as well: its directory, or a flag that somebody has set.
pub fn replace_copy(
    path: &Path,
    draft: Option<&Path>,
    own: &Meta,
    write: &dyn Fn(&mut fs::File) -> io::Result<()>,
) -> Result<()> {
    write_new(path, draft, true, write).or_else(|error| {
        // Another name of the same file may be the original.
        ensure!(own.links < 2, error);
        path.ancestors().take(2).for_each(os::make_writable);
        write_new(path, draft, true, write)
    })?;
    os::set_mode(path, own.mode).with_context(|| format!("cannot update {}", path.display()))
}

pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    patiently(|| os::rename(from, to), os::is_busy)
}

/// Opens a file, also if somebody deletes the one that was there. Until that is done, Windows denies access to it.
pub fn open(path: &Path, options: &fs::OpenOptions) -> io::Result<fs::File> {
    patiently(|| options.open(path), os::is_busy)
}

/// Reads a file, also if somebody replaces it. Until that is done, Windows denies access to it.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    patiently(|| fs::read(path), os::is_busy)
}

/// Tries again for a moment while another program has a file open, such as a virus scanner (Windows only).
fn patiently<T, E>(attempt: impl Fn() -> Result<T, E>, is_busy: impl Fn(&E) -> bool) -> Result<T, E> {
    let mut wait = Duration::from_millis(5);
    loop {
        match attempt() {
            Err(error) if is_busy(&error) && wait.as_millis() < 700 => {
                std::thread::sleep(wait);
                wait *= 2;
            }
            result => return result,
        }
    }
}

/// The beginning of the names of copies that are not finished yet.
pub const PART: &str = ".agentree-part-";

/// Moves a file or tree, if need be out of a directory that may not be written to or into one. To another volume it is
/// copied, and the original stays.
pub fn transfer(from: &Path, to: &Path) -> Result<()> {
    let context = || format!("cannot move {} to {}", from.display(), to.display());
    let moved = match rename(from, to) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            let [above, goal] = [from, to].map(|path| path.parent().unwrap_or(path));
            // The entry for the directory above is a part of a directory, so that one must be writable as well.
            let before = [above, goal, from].map(|path| meta(path).ok());
            [above, goal, from].iter().for_each(|path| os::make_writable(path));
            let moved = rename(from, to);
            for (path, own) in [above, goal, if moved.is_ok() { to } else { from }].iter().zip(before) {
                if let Some(own) = own.filter(|own| own.kind == Kind::Dir) {
                    let _ = os::set_mode(path, own.mode);
                }
            }
            moved
        }
        moved => moved,
    };
    match moved {
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            let how = Replicate::default();
            // If we are interrupted, nobody must take a part of it for the whole.
            let part = to.with_file_name(format!("{PART}{}", std::process::id()));
            let copied = replicate(from, &part, &how).and_then(|()| how.ensure_complete());
            let copied = copied.and_then(|()| rename(&part, to).map_err(Into::into));
            copied.inspect_err(|_| drop(remove(&part))).with_context(context)
        }
        moved => moved.with_context(context),
    }
}

/// Moves a file, or everything in a directory, back to `to`. What is there already stays, and so does the other version of
/// it in `from`. Returns whether nothing is left in `from`.
pub fn fill(from: &Path, to: &Path) -> Result<bool> {
    if !exists(to) {
        transfer(from, to)?;
    }
    let (Ok(a), Ok(b)) = (meta(from), meta(to)) else {
        return Ok(!exists(from));
    };
    let mut is_done = true;
    if (a.kind, b.kind) == (Kind::Dir, Kind::Dir) {
        for dir in [from, to] {
            let is_part = |item: &Item| item.name.to_string_lossy().starts_with(PART);
            let parts = list(dir)?.into_iter().filter(is_part);
            parts.map(|item| dir.join(item.name)).try_for_each(|part| remove(&part))?;
        }
        for item in list(from)? {
            is_done &= fill(&from.join(&item.name), &to.join(&item.name))?;
        }
    } else {
        is_done = is_equal(from, to, &a, &b, &Replicate::default());
    }
    if is_done {
        remove(from)?;
    }
    Ok(is_done)
}

/// The beginning of the names of what only exists until we have tried something with it.
const PROBE: &str = ".agentree-probe-";

/// The current time by the clock of the file system that holds `dir`.
pub fn now(dir: &Path) -> Result<i128> {
    let probe = dir.join(format!("{PROBE}clock-{}", std::process::id()));
    // A process of the same number may have been interrupted here.
    let _ = fs::remove_dir(&probe);
    // At the top of the system drive, Windows lets users make directories but no files.
    fs::create_dir(&probe).with_context(|| format!("cannot write to {}", dir.display()))?;
    let time = meta(&probe).map(|m| m.ctime);
    let _ = fs::remove_dir(&probe);
    Ok(time?)
}

/// Waits until files that are made in the file system that holds `dir` get a later time than `time`. Some systems count in
/// whole seconds, FAT in steps of two, and most Linux kernels in steps of a few milliseconds.
pub fn wait_past(time: i128, dir: &Path) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(2100) && now(dir).is_ok_and(|now| now <= time) {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The start of the second after a time.
///
/// Some tools compare only whole seconds. For them a file with the current time is not newer than what was
/// built from its predecessor a moment ago.
pub fn second_after(time: i128) -> i128 {
    const SECOND: i128 = 1_000_000_000;
    (time.div_euclid(SECOND) + 1) * SECOND
}

/// Whether files made in `dir` can share blocks with `sample`, an existing file. Tries it.
pub fn can_clone(sample: &Path, dir: &Path) -> bool {
    let probe = dir.join(format!("{PROBE}{}", std::process::id()));
    let works = os::can_clone(sample, &probe);
    let _ = fs::remove_file(&probe);
    works
}

/// Deletes what [`now`] and [`can_clone`] have left in `dir` before `limit` because they were interrupted.
pub fn remove_probes(dir: &Path, limit: i128) {
    let is_left = |item: &Item| item.name.to_string_lossy().starts_with(PROBE) && item.meta.ctime < limit;
    for Item { name, meta } in list(dir).unwrap_or_default().into_iter().filter(is_left) {
        let path = dir.join(name);
        // Our directories are empty, so one with something in it stays.
        let _ = if meta.kind == Kind::Dir { fs::remove_dir(path) } else { fs::remove_file(path) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::write;

    const LONG_AGO: i128 = 1_600_000_000_123_456_700;

    fn no_keep(_: &Path) -> bool {
        false
    }

    fn missed(how: &Replicate) -> Vec<PathBuf> {
        par::lock(&how.missed).keys().cloned().collect()
    }

    /// Keeps others from reading a file for as long as the result exists.
    fn lock_out(file: &Path) -> fs::File {
        let mut options = fs::File::options();
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
        let opened = options.read(true).open(file).unwrap();
        #[cfg(unix)]
        opened.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        opened
    }

    /// As that of a database which a container has made for another user.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_read_counts_as_one_with_files() {
        let dir = tempfile::tempdir().unwrap();
        let closed = dir.path().join("data/closed");
        fs::create_dir_all(&closed).unwrap();
        let set_mode = |mode| fs::set_permissions(&closed, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        set_mode(0o000);
        let is_root = fs::read_dir(&closed).is_ok();
        let found = has_files(dir.path());
        set_mode(0o700);
        assert!(found || is_root);
    }

    /// Runs a test body with and without block sharing where the system has it.
    fn both_ways(test: impl Fn(Replicate)) {
        test(Replicate::default());
        test(Replicate { clones: cfg!(target_os = "macos"), ..Default::default() });
    }

    #[test]
    fn replicate_copies_contents() {
        both_ways(|how| {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), &[("from/a/b.txt", "text"), ("from/empty", "")]);
            replicate(&dir.path().join("from"), &dir.path().join("to"), &how).unwrap();
            assert_eq!(fs::read_to_string(dir.path().join("to/a/b.txt")).unwrap(), "text");
        });
    }

    #[cfg(unix)]
    #[test]
    fn replicate_leaves_holes_in_files() {
        use std::os::unix::fs::{FileExt, MetadataExt};
        both_ways(|how| {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("from"), dir.path().join("to"));
            let file = fs::File::create(&from).unwrap();
            for place in [1 << 24, 3 << 24] {
                file.write_all_at(b"data", place).unwrap();
            }
            file.set_len(4 << 24).unwrap();
            // Before it is on disk, macOS may clone something else, and count other blocks.
            file.sync_all().unwrap();
            replicate(&from, &to, &how).unwrap();
            assert!(fs::read(&from).unwrap() == fs::read(&to).unwrap(), "the contents differ");
            let blocks = [&from, &to].map(|path| fs::metadata(path).unwrap().blocks());
            assert!(blocks[1] <= 2 * blocks[0], "the copy needs {} blocks instead of {}", blocks[1], blocks[0]);
        });
    }

    #[test]
    fn replicate_and_copy_dir_times_keep_modification_times() {
        both_ways(|how| {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), &[("from/a/b.txt", "text")]);
            for path in ["from/a/b.txt", "from/a", "from"] {
                set_mtime(&dir.path().join(path), LONG_AGO).unwrap();
            }
            let (from, to) = (dir.path().join("from"), dir.path().join("to"));
            replicate(&from, &to, &how).unwrap();
            copy_dir_times(&from, &to, vec![PathBuf::new(), PathBuf::from("a")]);
            let times = ["to", "to/a", "to/a/b.txt"].map(|path| meta(&dir.path().join(path)).unwrap().mtime);
            assert_eq!(times, [LONG_AGO; 3]);
        });
    }

    #[test]
    fn replicate_leaves_out_skipped_paths() {
        both_ways(|mut how| {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), &[("from/a/secret", ""), ("from/a/open", "")]);
            how.skip = [dir.path().join("from/a/secret")].into();
            replicate(&dir.path().join("from"), &dir.path().join("to"), &how).unwrap();
            assert_eq!(list(&dir.path().join("to/a")).unwrap().len(), 1);
        });
    }

    #[test]
    fn replicate_skips_an_unreadable_file_and_reports_it() {
        both_ways(|how| {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), &[("from/a", "1"), ("from/locked", "2")]);
            let _locked = lock_out(&dir.path().join("from/locked"));
            replicate(&dir.path().join("from"), &dir.path().join("to"), &how).unwrap();
            assert_eq!(missed(&how), [dir.path().join("from/locked")]);
            assert_eq!(fs::read_to_string(dir.path().join("to/a")).unwrap(), "1");
        });
    }

    #[test]
    fn replicate_reports_a_file_that_has_disappeared_only_if_the_copy_has_to_be_exact() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("journal", "")]);
        let (from, to) = (dir.path().join("journal"), dir.path().join("to"));
        let listed = meta(&from).unwrap();
        fs::remove_file(&from).unwrap();
        for (is_exact, expected) in [(false, vec![]), (true, vec![from.clone()])] {
            let how = Replicate { is_exact, ..Replicate::default() };
            copy_leaf(&from, &to, &listed, &how).unwrap();
            replicate(&from, &to, &how).unwrap();
            assert_eq!((missed(&how), exists(&to)), (expected, false));
        }
    }

    #[cfg(unix)]
    #[test]
    fn replicate_points_absolute_links_to_the_copy() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("from/a", "1")]);
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::os::unix::fs::symlink(from.join("a"), from.join("link")).unwrap();
        let how = Replicate { reroot: Some((from.clone(), to.clone())), ..Default::default() };
        replicate(&from, &to, &how).unwrap();
        assert_eq!(fs::read_link(to.join("link")).unwrap(), to.join("a"));
        let [original, copy] = [&from, &to].map(|top| top.join("link"));
        let metas = [&original, &copy].map(|link| meta(link).unwrap());
        assert!(is_equal(&original, &copy, &metas[0], &metas[1], &how));
        assert!(!is_equal(&original, &copy, &metas[0], &metas[1], &Replicate::default()));
    }

    #[cfg(unix)]
    #[test]
    fn replicate_copies_read_only_directories() {
        use std::os::unix::fs::PermissionsExt;
        both_ways(|how| {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), &[("from/ro/a", "1")]);
            fs::set_permissions(dir.path().join("from/ro"), fs::Permissions::from_mode(0o555)).unwrap();
            replicate(&dir.path().join("from"), &dir.path().join("to"), &how).unwrap();
            assert_eq!(meta(&dir.path().join("to/ro")).unwrap().mode, 0o555);
            remove(&dir.path().join("from")).unwrap();
            remove(&dir.path().join("to")).unwrap();
        });
    }

    #[test]
    fn mirror_makes_the_target_equal() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("from/same", "1"), ("from/new/x", "2"), ("from/changed", "3")]);
        replicate(&dir.path().join("from"), &dir.path().join("to"), &Replicate::default()).unwrap();
        fs::remove_dir_all(dir.path().join("to/new")).unwrap();
        write(dir.path(), &[("to/changed", "4"), ("to/extra/y", "5")]);
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        mirror(&from, &to, &Replicate::default(), &no_keep).unwrap();
        let mut names: Vec<_> = list(&to).unwrap().into_iter().map(|item| item.name).collect();
        names.sort();
        assert_eq!(names, ["changed", "new", "same"]);
        assert_eq!(fs::read_to_string(to.join("changed")).unwrap(), "3");
    }

    #[test]
    fn mirror_gives_replaced_files_the_time_that_it_is_told() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("from/new", "1"), ("from/changed", "22"), ("to/changed", "3")]);
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        let time = second_after(now(dir.path()).unwrap());
        mirror(&from, &to, &Replicate { time: Some(time), ..Replicate::default() }, &no_keep).unwrap();
        for name in ["new", "changed"] {
            assert_eq!(meta(&to.join(name)).unwrap().mtime, time, "{name}");
        }
    }

    #[test]
    fn mirror_corrects_the_time_of_a_file_with_the_same_contents_unless_replaced_files_get_a_new_one() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("from/a", "1"), ("to/a", "1")]);
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        let time = second_after(now(dir.path()).unwrap());
        set_mtime(&to.join("a"), time).unwrap();
        mirror(&from, &to, &Replicate { time: Some(time + 1), ..Replicate::default() }, &no_keep).unwrap();
        assert_eq!(meta(&to.join("a")).unwrap().mtime, time);
        mirror(&from, &to, &Replicate::default(), &no_keep).unwrap();
        assert_eq!(meta(&to.join("a")).unwrap().mtime, meta(&from.join("a")).unwrap().mtime);
    }

    #[test]
    fn mirror_does_not_change_the_time_of_a_file_that_has_another_name() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("from", "1"), ("theirs", "1")]);
        let [from, theirs, to] = ["from", "theirs", "to"].map(|name| dir.path().join(name));
        let time = second_after(now(dir.path()).unwrap());
        set_mtime(&theirs, time).unwrap();
        fs::hard_link(&theirs, &to).unwrap();
        mirror(&from, &to, &Replicate::default(), &no_keep).unwrap();
        assert_eq!([&theirs, &to].map(|path| meta(path).unwrap().mtime), [time, meta(&from).unwrap().mtime]);
    }

    #[test]
    fn mirror_does_not_rewrite_equal_files() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("from/a", "1")]);
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        replicate(&from, &to, &Replicate::default()).unwrap();
        let before = meta(&to.join("a")).unwrap().ctime;
        std::thread::sleep(Duration::from_millis(30));
        mirror(&from, &to, &Replicate::default(), &no_keep).unwrap();
        assert_eq!(meta(&to.join("a")).unwrap().ctime, before);
    }

    #[test]
    fn mirror_keeps_what_it_is_told_to_keep() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("from/a", "1"), ("to/cache/x", "2"), ("to/old", "3")]);
        let keep = |path: &Path| path == Path::new("cache");
        mirror(&dir.path().join("from"), &dir.path().join("to"), &Replicate::default(), &keep).unwrap();
        assert!(exists(&dir.path().join("to/cache/x")));
        assert!(!exists(&dir.path().join("to/old")));
    }

    /// Whether a change to a tree of two files is noticed.
    fn notices(names: bool, change: impl Fn(&Path)) -> bool {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("t/a/one", "1"), ("t/a/two", "2")]);
        let sealed = now(dir.path()).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        change(&dir.path().join("t"));
        has_changed(&dir.path().join("t"), sealed, names, &|name| name == "ignored")
    }

    /// Copies a file with two names and one with a single name, and returns how many names the copies have.
    fn names_of_copies(links: bool) -> [u64; 2] {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        fs::create_dir(&from).unwrap();
        fs::write(from.join("shared"), "x").unwrap();
        fs::write(from.join("own"), "x").unwrap();
        fs::hard_link(from.join("shared"), dir.path().join("store")).unwrap();
        replicate(&from, &to, &Replicate { links, ..Replicate::default() }).unwrap();
        ["shared", "own"].map(|name| meta(&to.join(name)).unwrap().links)
    }

    #[test]
    fn replicate_shares_only_files_that_are_shared_already() {
        assert_eq!(names_of_copies(true), [3, 1]);
    }

    #[test]
    fn replicate_shares_no_files_unless_told_to() {
        assert_eq!(names_of_copies(false), [1, 1]);
    }

    #[cfg(unix)]
    #[test]
    fn transfer_moves_a_directory_out_of_one_that_is_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("from/data/a", "1")]);
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        for path in [from.join("data"), from.clone()] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
        }
        transfer(&from.join("data"), &to).unwrap();
        let modes = [&from, &to].map(|path| meta(path).unwrap().mode);
        assert_eq!((modes, exists(&to.join("a")), exists(&from.join("data"))), ([0o555; 2], true, false));
        remove(&from).unwrap();
        remove(&to).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn transfer_moves_a_file_into_a_directory_that_is_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("a", "1"), ("to/b", "2")]);
        let to = dir.path().join("to");
        fs::set_permissions(&to, fs::Permissions::from_mode(0o555)).unwrap();
        transfer(&dir.path().join("a"), &to.join("a")).unwrap();
        assert_eq!((meta(&to).unwrap().mode, exists(&to.join("a"))), (0o555, true));
        remove(&to).unwrap();
    }

    #[test]
    fn fill_brings_back_what_is_missing_and_replaces_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (kept, top) = (dir.path().join("kept"), dir.path().join("top"));
        write(&kept, &[("data/a", "1"), ("data/b", "old"), ("data/c/d", "2"), (".agentree-part-1", "ha")]);
        write(&top, &[("data/b", "newer"), ("data/.agentree-part-2", "ha")]);
        assert!(!fill(&kept, &top).unwrap());
        let texts = ["data/a", "data/b", "data/c/d"].map(|path| fs::read_to_string(top.join(path)).unwrap());
        assert_eq!(texts, ["1", "newer", "2"]);
        assert_eq!(
            [&kept, &kept.join("data"), &top, &top.join("data")].map(|dir| list(dir).unwrap().len()),
            [1, 1, 1, 3]
        );
        write(&top, &[("data/b", "old")]);
        assert!(fill(&kept, &top).unwrap() && !exists(&kept));
    }

    #[test]
    fn has_changed_ignores_another_name_of_a_shared_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("t")).unwrap();
        fs::write(dir.path().join("t/file"), "x").unwrap();
        fs::hard_link(dir.path().join("t/file"), dir.path().join("store")).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let since = now(dir.path()).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::hard_link(dir.path().join("store"), dir.path().join("another")).unwrap();
        assert!(!has_changed(&dir.path().join("t"), since, true, &|_| false));
    }

    #[test]
    fn has_changed_is_false_for_an_unchanged_tree() {
        assert!(!notices(true, |_| {}));
    }

    #[cfg(unix)]
    #[test]
    fn has_changed_notices_an_edit_with_a_forged_time() {
        assert!(notices(false, |tree| {
            write(tree, &[("a/one", "X")]);
            set_mtime(&tree.join("a/one"), LONG_AGO).unwrap();
        }));
    }

    #[test]
    fn has_changed_notices_a_deleted_file() {
        assert!(notices(true, |tree| fs::remove_file(tree.join("a/one")).unwrap()));
    }

    #[test]
    fn has_changed_does_not_look_at_ignored_names() {
        assert!(!notices(false, |tree| write(tree, &[("ignored/x", "1")])));
    }

    #[test]
    fn a_path_is_within_a_directory_only_if_no_link_and_no_file_is_above_it() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("top/a/b", ""), ("top/file", ""), ("outside/x", "")]);
        let top = dir.path().join("top");
        make_dir_link(&dir.path().join("outside"), &top.join("link")).unwrap();
        make_dir_link(&top, &dir.path().join("alias")).unwrap();
        assert_eq!(["", "a/b", "new/x", "link"].map(|path| is_within(&top, Path::new(path))), [true; 4]);
        assert_eq!(["link/x", "link/new", "file/x"].map(|path| is_within(&top, Path::new(path))), [false; 3]);
        assert!(!is_within(&dir.path().join("alias"), Path::new("a")));
    }

    #[test]
    fn walk_does_not_follow_links() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("outside/x", ""), ("tree/a/b", "")]);
        let (tree, link) = (dir.path().join("tree"), dir.path().join("tree/link"));
        make_dir_link(&dir.path().join("outside"), &link).unwrap();
        let seen = |root: &Path| {
            let seen = Mutex::new(Vec::new());
            walk(root, |path, _| {
                par::lock(&seen).push(path.to_path_buf());
                true
            });
            let mut seen = seen.into_inner().unwrap();
            seen.sort();
            seen
        };
        assert_eq!(seen(&tree), [tree.join("a"), tree.join("a/b"), link.clone()]);
        assert_eq!(seen(&link), Vec::<PathBuf>::new());
    }

    #[cfg(windows)]
    #[test]
    fn remove_waits_for_a_program_that_has_a_file_open() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("file"), "").unwrap();
        let mut alone = fs::File::options();
        std::os::windows::fs::OpenOptionsExt::share_mode(alone.read(true), 0);
        let open = alone.open(tree.join("file")).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                drop(open);
            });
            remove(&tree).unwrap();
        });
        assert!(!exists(&tree));
    }

    #[test]
    fn remove_does_not_follow_links() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("outside/a", "1"), ("tree/b", "2")]);
        make_dir_link(&dir.path().join("outside"), &dir.path().join("tree/link")).unwrap();
        remove(&dir.path().join("tree")).unwrap();
        assert!(!exists(&dir.path().join("tree")));
        assert!(exists(&dir.path().join("outside/a")));
    }

    #[cfg(unix)]
    #[test]
    fn remove_does_not_change_the_permissions_of_a_file_with_another_name() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("tree/a/file", "")]);
        fs::hard_link(dir.path().join("tree/a/file"), dir.path().join("store")).unwrap();
        for (path, mode) in [("store", 0o444), ("tree/a", 0o555)] {
            fs::set_permissions(dir.path().join(path), fs::Permissions::from_mode(mode)).unwrap();
        }
        remove(&dir.path().join("tree")).unwrap();
        assert_eq!(meta(&dir.path().join("store")).unwrap().mode, 0o444);
    }

    #[cfg(unix)]
    #[test]
    fn remove_says_why_a_directory_cannot_be_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let (short, long) = (dir.path().join("a"), dir.path().join("a".repeat(200)));
        let mut deepest = short.clone();
        while fs::create_dir_all(&deepest).is_ok() {
            deepest.push("b".repeat(100));
        }
        // Under the longer name, the path of the last directory is longer than the system allows.
        fs::rename(&short, &long).unwrap();
        let error = format!("{:#}", remove(&long).unwrap_err());
        assert!(error.contains("name too long"), "{error}");
        fs::rename(&long, &short).unwrap();
    }

    #[test]
    fn what_is_made_after_waiting_looks_newer() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..10 {
            let time = now(dir.path()).unwrap();
            wait_past(time, dir.path());
            assert!(now(dir.path()).unwrap() > time);
        }
    }

    #[test]
    fn what_was_only_made_to_try_something_is_deleted_when_it_is_old() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[(".agentree-probe-1", ""), (".agentree-probe-2/idea.txt", ""), ("shop/a", "")]);
        fs::create_dir(dir.path().join(".agentree-probe-3")).unwrap();
        let left_after = |limit| {
            remove_probes(dir.path(), limit);
            let mut names: Vec<OsString> = list(dir.path()).unwrap().into_iter().map(|item| item.name).collect();
            names.sort();
            names
        };
        assert_eq!(left_after(LONG_AGO).len(), 4);
        assert_eq!(left_after(i128::MAX), [".agentree-probe-2", "shop"]);
    }

    #[test]
    fn a_path_that_the_system_has_resolved_is_understood() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "text").unwrap();
        let resolved = fs::canonicalize(dir.path()).unwrap();
        assert_eq!(list(&resolved).unwrap().len(), 1);
        replicate(&resolved.join("a"), &resolved.join("b"), &Replicate::default()).unwrap();
        rename(&resolved.join("b"), &resolved.join("c")).unwrap();
        remove(&resolved.join("a")).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("c")).unwrap(), "text");
        assert!(!exists(&dir.path().join("a")));
    }

    #[cfg(windows)]
    #[test]
    fn a_file_with_the_name_of_a_device_is_a_file_like_any_other() {
        let dir = tempfile::tempdir().unwrap();
        let [from, to, file] = ["from", "to", "to/../file"].map(|name| dir.path().join(name));
        fs::create_dir(&from).unwrap();
        fs::write(format!(r"\\?\{}\nul", from.display()), "text").unwrap();
        replicate(&from, &to, &Replicate::default()).unwrap();
        rename(&to.join("nul"), &file).unwrap();
        assert_eq!(fs::read_to_string(file).unwrap(), "text");
        remove(&from).unwrap();
        assert_eq!(list(dir.path()).unwrap().len(), 2);
    }

    #[test]
    fn write_atomic_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        write_atomic(&dir.path().join("x/y"), b"1").unwrap();
        write_atomic(&dir.path().join("x/y"), b"2").unwrap();
        assert_eq!(fs::read(dir.path().join("x/y")).unwrap(), b"2");
    }

    #[cfg(unix)]
    #[test]
    fn replace_keeps_the_permissions_of_a_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o440, 0o755] {
            let file = dir.path().join(mode.to_string());
            fs::write(&file, "1").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
            replace(&file, None, b"2", &meta(&file).unwrap()).unwrap();
            assert_eq!((fs::read(&file).unwrap(), meta(&file).unwrap().mode), (b"2".to_vec(), mode));
        }
    }
}
