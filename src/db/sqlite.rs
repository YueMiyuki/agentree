//! Copies SQLite databases that another program may be writing to.
//!
//! We take the same locks as SQLite itself, for the few milliseconds that the copy takes, so that no
//! transaction is half done in it. See "File Locking And Concurrency" and "WAL-mode File Format" in
//! the SQLite documentation.

use crate::fsx::{self, Kind, Replicate, replicate};
use anyhow::{Context, Result};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// Bytes of the `-shm` file that writers and checkpoints lock.
const WAL_WRITERS: Range<u64> = 120..122;
/// Bytes of the database that readers lock; a writer needs all of them to change the file.
const PENDING: Range<u64> = 0x4000_0000..0x4000_0001;
const READERS: Range<u64> = 0x4000_0002..0x4000_0200;
/// How long it is worth waiting for a lock. Most transactions take a few milliseconds.
pub const PATIENCE: Duration = Duration::from_secs(5);
/// What SQLite adds to the name of a database for the files beside it: its log, its journal, and an index into the log.
/// None of them says to which database it belongs. Beside another one, SQLite would write its contents into that.
const BESIDE: [&str; 3] = ["-wal", "-journal", "-shm"];

/// Whether a file name is one that SQLite databases usually have.
pub fn has_usual_name(name: &OsStr) -> bool {
    let extension = Path::new(name).extension().and_then(OsStr::to_str).unwrap_or_default();
    ["db", "db3", "sqlite", "sqlite3", "s3db"].iter().any(|known| extension.eq_ignore_ascii_case(known))
}

/// The two bytes that tell how the database is written, if this is a database.
fn write_version(path: &Path) -> Option<u8> {
    let mut head = [0; 20];
    File::open(path).ok()?.read_exact(&mut head).ok()?;
    head.starts_with(MAGIC).then_some(head[19])
}

pub fn is_database(path: &Path) -> bool {
    write_version(path).is_some()
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    PathBuf::from(name)
}

/// The names of all files that make up a database, beginning with its own. Without its log, it lacks the last changes.
pub fn files_of(database: &Path) -> Vec<PathBuf> {
    std::iter::once("").chain(BESIDE).map(|suffix| beside(database, suffix)).collect()
}

/// The database to which a file belongs, judged by its name: the one beside it if it is named like a log, or else itself.
pub fn database_of(path: &Path) -> PathBuf {
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let base = BESIDE.iter().find_map(|suffix| name.strip_suffix(suffix)).filter(|base| !base.is_empty());
    base.map_or_else(|| path.to_path_buf(), |base| path.with_file_name(base))
}

/// The directory in which a copy is until it is complete.
pub fn draft_of(database: &Path) -> PathBuf {
    let name = database.file_name().unwrap_or_default();
    database.with_file_name(format!("{}{}", fsx::PART, name.to_string_lossy()))
}

/// Whether nobody has made a database here. Programs make an empty file when they look for one, and a log or a journal
/// beside it when they begin to fill it.
pub fn is_vacant(path: &Path) -> bool {
    let is_empty = |meta: fsx::Meta| meta.kind == Kind::File && meta.size == 0;
    let is_being_filled = || ["-wal", "-journal"].iter().any(|suffix| fsx::exists(&beside(path, suffix)));
    fsx::meta(path).map_or(true, |meta| is_empty(meta) && !is_being_filled())
}

/// Makes a consistent copy of the database `from`, which may be a link to it. If there is a database at `to`, or if somebody
/// makes one before the copy is complete, that one stays. Returns whether there is a copy, which is not the case either if
/// `from` is not a SQLite database.
///
/// `clones` tells whether the volume can share blocks, and `patience` how long to wait for the locks.
pub fn copy(from: &Path, to: &Path, clones: bool, patience: Duration) -> Result<bool> {
    // If we are interrupted, nobody must take a part of it for the whole. The next attempt begins with deleting it.
    let dir = draft_of(to);
    fsx::remove(&dir)?;
    let Some(version) = write_version(from).filter(|_| is_vacant(to)) else {
        return Ok(false);
    };
    let make = || {
        fs::create_dir(fsx::literal(&dir)).with_context(|| format!("cannot create {}", dir.display()))?;
        // Git must not take it for something new either.
        fs::write(fsx::literal(&dir.join(".gitignore")), "*\n")?;
        let draft = dir.join(to.file_name().unwrap_or_default());
        copy_files(from, version, &draft, clones, patience)?;
        give_name(&draft, to)
    };
    let copied = make();
    fsx::remove(&dir)?;
    copied
}

/// Gives a complete copy the name of the database. Returns false if there is another one by now.
fn give_name(draft: &Path, to: &Path) -> Result<bool> {
    if !is_vacant(to) {
        return Ok(false);
    }
    remove(to)?;
    // The database comes last. SQLite deletes a log or a journal that it finds without one.
    for suffix in ["-wal", "-journal"] {
        let part = beside(draft, suffix);
        if fsx::exists(&part) {
            fsx::rename(&part, &beside(to, suffix))?;
        }
    }
    match std::fs::hard_link(draft, to) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(false),
        // Not every file system lets a file have two names. There, somebody has a moment to be faster than we are.
        Err(_) => fsx::rename(draft, to)?,
        Ok(()) => {}
    }
    Ok(true)
}

/// Copies the files of a database while nobody can change them.
fn copy_files(from: &Path, version: u8, to: &Path, clones: bool, patience: Duration) -> Result<()> {
    // SQLite keeps its other files where the database really is.
    let from = &std::fs::canonicalize(from).with_context(|| format!("cannot read {}", from.display()))?;
    let shared_memory = beside(from, "-shm");
    // A browser gives the databases of a profile other names, and keeps all of them locked as long as it runs. Copies that
    // may be damaged are better than none there, and than to wait for each of them.
    let is_needed = to.file_name().is_some_and(has_usual_name);
    let patience = if is_needed { patience } else { patience.min(Duration::from_millis(20)) };
    let is_logged = version == 2 && fsx::exists(&shared_memory);
    // The locks last as long as this file is open.
    let file = File::options().read(true).write(is_logged).open(if is_logged { &shared_memory } else { from })?;
    let locked = if is_logged {
        os::lock(&file, WAL_WRITERS, true, patience)
    } else {
        os::lock(&file, PENDING, false, patience)
            .and_then(|()| os::lock(&file, READERS, false, patience))
            .and_then(|()| os::unlock(&file, PENDING))
    };
    if is_needed {
        locked.with_context(|| format!("{} is locked", from.display()))?;
    }
    let how = Replicate { clones, ..Replicate::default() };
    // The database comes last, because the lock may end with that, see `os`. The shared memory is an index into the log
    // that SQLite builds when it opens the copy.
    for suffix in ["-wal", "-journal", ""] {
        let part = beside(from, suffix);
        if fsx::meta(&part).is_ok_and(|meta| meta.kind == Kind::File) {
            replicate(&part, &beside(to, suffix), &how)?;
        }
    }
    how.ensure_complete()
}

/// Deletes a database with all that belongs to it.
fn remove(path: &Path) -> Result<()> {
    files_of(path).iter().try_for_each(|file| fsx::remove(file))
}

/// Repeats an attempt to lock until it works or our patience ends.
fn keep_trying(patience: Duration, mut attempt: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    let start = Instant::now();
    loop {
        match attempt() {
            Err(_) if start.elapsed() < patience => std::thread::sleep(Duration::from_millis(2)),
            result => return result,
        }
    }
}

#[cfg(unix)]
mod os {
    use std::fs::File;
    use std::io;
    use std::ops::Range;
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    fn set(file: &File, range: Range<u64>, kind: libc::c_int) -> io::Result<()> {
        let invalid = |_| io::Error::from(io::ErrorKind::InvalidInput);
        // SAFETY: all-zero bytes are a valid flock structure.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = kind as _;
        lock.l_whence = libc::SEEK_SET as _;
        lock.l_start = i64::try_from(range.start).map_err(invalid)? as _;
        lock.l_len = i64::try_from(range.end - range.start).map_err(invalid)? as _;
        let attempt = |command| {
            // SAFETY: the descriptor is open and `lock` lives until the call returns.
            let result = unsafe { libc::fcntl(file.as_raw_fd(), command, &raw const lock) };
            if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        };
        // SQLite's own kind of lock ends as soon as this process closes the file anywhere, and every copy does that. This
        // kind belongs to the open file. Both respect each other.
        match attempt(libc::F_OFD_SETLK) {
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => attempt(libc::F_SETLK),
            result => result,
        }
    }

    pub fn lock(file: &File, range: Range<u64>, exclusive: bool, patience: Duration) -> io::Result<()> {
        let kind = if exclusive { libc::F_WRLCK } else { libc::F_RDLCK };
        super::keep_trying(patience, || set(file, range.clone(), kind as _))
    }

    pub fn unlock(file: &File, range: Range<u64>) -> io::Result<()> {
        set(file, range, libc::F_UNLCK as _)
    }
}

#[cfg(windows)]
mod os {
    use std::fs::File;
    use std::io;
    use std::ops::Range;
    use std::os::windows::io::AsRawHandle;
    use std::time::Duration;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
    };
    use windows_sys::Win32::System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0};

    fn at(range: &Range<u64>) -> (OVERLAPPED, u32, u32) {
        let length = range.end - range.start;
        let place = OVERLAPPED_0_0 { Offset: range.start as u32, OffsetHigh: (range.start >> 32) as u32 };
        let overlapped = OVERLAPPED { Anonymous: OVERLAPPED_0 { Anonymous: place }, ..Default::default() };
        (overlapped, length as u32, (length >> 32) as u32)
    }

    pub fn lock(file: &File, range: Range<u64>, exclusive: bool, patience: Duration) -> io::Result<()> {
        let flags = LOCKFILE_FAIL_IMMEDIATELY | if exclusive { LOCKFILE_EXCLUSIVE_LOCK } else { 0 };
        super::keep_trying(patience, || {
            let (mut place, low, high) = at(&range);
            // SAFETY: the handle is open for synchronous use and `place` lives until the call returns.
            let ok = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, low, high, &raw mut place) };
            if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        })
    }

    pub fn unlock(file: &File, range: Range<u64>) -> io::Result<()> {
        let (mut place, low, high) = at(&range);
        // SAFETY: as in `lock`.
        let ok = unsafe { UnlockFileEx(file.as_raw_handle(), 0, low, high, &raw mut place) };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// Runs statements with the `sqlite3` program. Returns `None` where it is not installed. Nobody would notice that where
    /// tests run by themselves, so it is an error there.
    fn sqlite(database: &Path, sql: &str) -> Option<String> {
        let output = Command::new("sqlite3").arg(database).arg(sql).stdin(Stdio::null()).output();
        assert!(output.is_ok() || cfg!(windows) || std::env::var_os("CI").is_none(), "sqlite3 is not installed");
        let output = output.ok()?;
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    #[test]
    fn copy_ignores_files_that_are_not_databases() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("a.db");
        std::fs::write(&from, "not a database").unwrap();
        assert!(!copy(&from, &dir.path().join("b.db"), false, PATIENCE).unwrap());
    }

    #[test]
    fn copy_reproduces_a_database() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a.db"), dir.path().join("b.db"));
        if sqlite(&from, "CREATE TABLE t(n); INSERT INTO t VALUES (1), (2);").is_none() {
            return;
        }
        assert!(copy(&from, &to, false, PATIENCE).unwrap());
        assert_eq!(sqlite(&to, "SELECT count(*) FROM t;").unwrap(), "2");
    }

    #[test]
    fn a_copy_has_its_name_only_when_it_is_complete() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a.db"), dir.path().join("b.db"));
        let database = [&MAGIC[..], &vec![1; 32 << 20]].concat();
        std::fs::write(&from, &database).unwrap();
        // What an attempt has left that was interrupted.
        std::fs::write(dir.path().join(".agentree-part-b.db"), "SQLite").unwrap();
        let mut seen = std::collections::BTreeSet::new();
        std::thread::scope(|scope| {
            let copying = scope.spawn(|| copy(&from, &to, false, PATIENCE).unwrap());
            while !copying.is_finished() {
                // Git shows files, unless a rule beside them hides them.
                let files = fsx::list(dir.path()).unwrap().into_iter().filter(|item| item.meta.kind == Kind::File);
                seen.extend(files.map(|item| (item.name, item.meta.size)));
            }
            assert!(copying.join().unwrap());
        });
        let left = (OsString::from(".agentree-part-b.db"), 6);
        seen.retain(|file| *file != left);
        assert!(seen.iter().all(|(_, size)| *size == database.len() as u64), "{seen:?}");
        assert!(std::fs::read(&to).unwrap() == database, "the contents differ");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_database_that_somebody_is_filling_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a.db"), dir.path().join("b.db"));
        std::fs::write(&from, [&MAGIC[..], &[1; 100]].concat()).unwrap();
        std::fs::write(&to, "").unwrap();
        std::fs::write(beside(&to, "-journal"), "").unwrap();
        assert!(!copy(&from, &to, false, PATIENCE).unwrap());
        std::fs::remove_file(beside(&to, "-journal")).unwrap();
        assert!(copy(&from, &to, false, PATIENCE).unwrap());
    }

    #[test]
    fn a_lock_stays_when_the_file_is_opened_and_closed_elsewhere_in_this_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db");
        std::fs::write(&path, "").unwrap();
        let open = || File::options().read(true).write(true).open(&path).unwrap();
        let (ours, theirs) = (open(), open());
        os::lock(&ours, READERS, false, Duration::ZERO).unwrap();
        drop(open());
        assert!(os::lock(&theirs, READERS, true, Duration::ZERO).is_err());
        drop(ours);
        os::lock(&theirs, READERS, true, PATIENCE).unwrap();
    }

    /// Every transaction moves an amount from one account to another. A copy that catches half a
    /// transaction has another total.
    #[test]
    fn copies_of_a_database_being_written_are_consistent() {
        for mode in ["wal", "delete"] {
            let dir = tempfile::tempdir().unwrap();
            let from = dir.path().join("a.db");
            let schema = format!(
                "PRAGMA journal_mode={mode}; CREATE TABLE a(id INTEGER PRIMARY KEY, n, pad); \
                 WITH RECURSIVE i(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM i WHERE x < 400) \
                 INSERT INTO a SELECT x, 100, hex(randomblob(400)) FROM i;"
            );
            if sqlite(&from, &schema).is_none() {
                return;
            }
            let step = "BEGIN IMMEDIATE; UPDATE a SET n = n - 1 WHERE id % 2 = 0; UPDATE a SET n = n + 1 WHERE id % 2 = 1; COMMIT;\n";
            let mut writer = Command::new("sqlite3")
                // Without waiting for the disk, transactions are short.
                .args(["-cmd", ".timeout 5000", "-cmd", "PRAGMA synchronous = OFF"])
                .arg(&from)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let mut input = writer.stdin.take().unwrap();
            let feeder = std::thread::spawn(move || {
                use std::io::Write;
                let feed = |_: &u32| {
                    // Somebody who never rests would keep the lock from everybody else.
                    std::thread::sleep(Duration::from_millis(1));
                    input.write_all(step.as_bytes()).is_ok()
                };
                // Bounded: the writer must end even if the test fails.
                (0..3000).take_while(feed).count()
            });
            for i in 0..15 {
                let to = dir.path().join(format!("copy{i}.db"));
                // On a busy machine, the writer can lose the processor while it has the lock.
                assert!(copy(&from, &to, false, 12 * PATIENCE).unwrap());
                let checked = sqlite(&to, "PRAGMA integrity_check; SELECT sum(n) FROM a;").unwrap();
                assert_eq!(checked, "ok\n40000", "journal mode {mode}, copy {i}");
            }
            let _ = writer.kill();
            let _ = writer.wait();
            let _ = feeder.join();
        }
    }
}
