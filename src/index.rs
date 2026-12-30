//! Reads git's index and rewrites the file information cached in it.
//!
//! git remembers each file's inode and times so that `git status` need not read contents. A cloned
//! checkout has new inodes and change times, so with a copied index git would hash every file again.
//! We rewrite the cached values instead, but only for files that git itself would call clean in the
//! checkout they were cloned from. Everything else is reset to "unknown", which makes git look.

use crate::git::to_git;
use crate::par;
use crate::path::from_git;
use anyhow::{Context, Result, bail, ensure};
use sha1::Digest;
use std::collections::{BTreeMap, HashSet};
use std::fs::Metadata;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const HEADER: usize = 12;
/// Tells git to believe that a file is unchanged without looking.
const ASSUME_UNCHANGED: u16 = 0x8000;
/// Length of the cached file information at the start of an entry.
const STAT: usize = 40;
const EXTENDED: u16 = 0x4000;
const SKIP_WORKTREE: u16 = 0x4000;
const INTENT_TO_ADD: u16 = 0x2000;
/// File timestamps advance in steps of up to one kernel tick.
pub const CLOCK_STEP_NS: i128 = 20_000_000;

const SECOND: i128 = 1_000_000_000;

/// An entry of the index.
#[derive(Debug, Clone)]
pub struct Entry {
    at: usize,
    path: Range<usize>,
    flags: u16,
    extended: u16,
}

/// The file information that git caches for one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stat {
    ctime: (u32, u32),
    mtime: (u32, u32),
    dev: u32,
    ino: u32,
    uid: u32,
    gid: u32,
    size: u32,
}

/// A parsed index file, or those of a repository and its submodules, see [`Index::with_submodules`].
pub struct Index {
    /// The file without its trailing checksum.
    bytes: Vec<u8>,
    paths: Vec<u8>,
    entries: Vec<Entry>,
    entries_end: usize,
    oid_len: usize,
    checksum_disabled: bool,
    /// The repository itself, and then submodules whose files are among the entries, each after the one that it is in.
    parts: Vec<Part>,
}

/// A repository whose files are among the entries of an index.
#[derive(Debug, Clone)]
struct Part {
    /// Relative to the top of the checkout. Empty for the repository itself.
    dir: PathBuf,
    /// Where the bytes of its own index begin.
    start: usize,
    /// When that was written, in nanoseconds since 1970.
    written: i128,
}

impl Stat {
    #[cfg(unix)]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "git stores the low 32 bits of every field"
    )]
    pub fn of(meta: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            ctime: (meta.ctime() as u32, meta.ctime_nsec() as u32),
            mtime: (meta.mtime() as u32, meta.mtime_nsec() as u32),
            dev: meta.dev() as u32,
            ino: meta.ino() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            size: git_size(meta.len()),
        }
    }

    /// Git for Windows stores the creation time as ctime and has no inode, device or owner.
    #[cfg(windows)]
    pub fn of(meta: &Metadata) -> Self {
        use std::os::windows::fs::MetadataExt;
        Self {
            ctime: unix_time(meta.creation_time()),
            mtime: unix_time(meta.last_write_time()),
            size: git_size(meta.len()),
            ..Self::default()
        }
    }

    /// Whether a file with this information is the one the entry describes, by git's own rules.
    fn matches(&self, now: &Self) -> bool {
        // A git built without sub-second support stores zero.
        let same = |a: (u32, u32), b: (u32, u32)| a.0 == b.0 && (a.1 == b.1 || a.1 == 0);
        same(self.mtime, now.mtime)
            && same(self.ctime, now.ctime)
            && self.ino == now.ino
            && self.uid == now.uid
            && self.gid == now.gid
            && self.size == now.size
    }
}

/// git keeps 32 bits of the size but must not store zero for a file that has contents.
#[expect(clippy::cast_possible_truncation, reason = "git stores the low 32 bits")]
fn git_size(len: u64) -> u32 {
    match len as u32 {
        0 if len > 0 => 0x8000_0000,
        size => size,
    }
}

#[cfg(windows)]
#[expect(clippy::cast_possible_truncation, reason = "git stores the low 32 bits")]
fn unix_time(filetime: u64) -> (u32, u32) {
    let ticks = filetime.saturating_sub(116_444_736_000_000_000);
    ((ticks / 10_000_000) as u32, (ticks % 10_000_000) as u32 * 100)
}

impl Index {
    /// Parses an index file. `oid_len` is 20 for SHA-1 repositories and 32 for SHA-256.
    pub fn parse(mut bytes: Vec<u8>, oid_len: usize) -> Result<Self> {
        ensure!(bytes.len() >= HEADER + oid_len && bytes.starts_with(b"DIRC"), "not a git index");
        let trailer = bytes.split_off(bytes.len() - oid_len);
        let version = be32(&bytes, 4)?;
        ensure!((2..=4).contains(&version), "unknown git index version {version}");
        let count = be32(&bytes, 8)? as usize;

        let mut entries = Vec::with_capacity(count.min(bytes.len() / STAT));
        let mut paths: Vec<u8> = Vec::new();
        let mut at = HEADER;
        let mut previous = 0..0;
        for _ in 0..count {
            let flags = be16(&bytes, at + STAT + oid_len)?;
            let mut name = at + STAT + oid_len + 2;
            let mut extended = 0;
            if flags & EXTENDED != 0 {
                extended = be16(&bytes, name)?;
                name += 2;
            }
            let start = paths.len();
            let next = if version == 4 {
                let (strip, suffix) = varint(&bytes, name)?;
                let keep = previous.len().checked_sub(strip).context("bad path in git index")?;
                paths.extend_from_within(previous.start..previous.start + keep);
                let end = suffix + nul(&bytes, suffix)?;
                paths.extend_from_slice(&bytes[suffix..end]);
                end + 1
            } else {
                let end = name + nul(&bytes, name)?;
                paths.extend_from_slice(&bytes[name..end]);
                // Entries are padded with one to eight NUL bytes.
                at + ((end - at + 8) & !7)
            };
            previous = start..paths.len();
            entries.push(Entry { at, path: previous.clone(), flags, extended });
            at = next;
        }
        ensure!(at <= bytes.len(), "truncated git index");
        let checksum_disabled = trailer.iter().all(|b| *b == 0);
        let parts = vec![Part { dir: PathBuf::new(), start: 0, written: i128::MAX }];
        Ok(Self { bytes, paths, entries, entries_end: at, oid_len, checksum_disabled, parts })
    }

    pub fn read(path: &Path, oid_len: usize) -> Result<Self> {
        let context = || format!("cannot read {}", path.display());
        // Before the contents, or changes made in between would count as known.
        let written = mtime_ns(&std::fs::metadata(path).with_context(context)?);
        let index = Self::parse(std::fs::read(path).with_context(context)?, oid_len);
        let parts = vec![Part { dir: PathBuf::new(), start: 0, written }];
        Ok(Self { parts, ..index.with_context(|| format!("in {}", path.display()))? })
    }

    /// Puts the files of submodules in the place of the entries that stand for them. Each submodule comes with its path
    /// and its own index.
    ///
    /// [`Self::to_bytes`] leaves them out again.
    pub fn with_submodules(mut self, submodules: Vec<(PathBuf, Self)>) -> Self {
        let submodules: Vec<_> = submodules.into_iter().filter(|(_, index)| !index.entries.is_empty()).collect();
        if submodules.is_empty() {
            return self;
        }
        let places: HashSet<Vec<u8>> = submodules.iter().map(|(dir, _)| to_git(dir)).collect();
        self.entries.retain(|entry| !places.contains(&self.paths[entry.path.clone()]));
        for (dir, index) in submodules {
            let (start, place) = (self.bytes.len(), to_git(&dir));
            for entry in &index.entries {
                let from = self.paths.len();
                self.paths.extend([&place[..], b"/", index.path(entry)].concat());
                self.entries.push(Entry { at: start + entry.at, path: from..self.paths.len(), ..*entry });
            }
            self.parts.extend(index.parts.iter().map(|part| Part {
                dir: dir.iter().chain(&part.dir).collect(),
                start: start + part.start,
                written: part.written,
            }));
            self.bytes.extend(index.bytes);
        }
        self.entries.sort_by(|a, b| self.paths[a.path.clone()].cmp(&self.paths[b.path.clone()]));
        self
    }

    /// The submodules whose files are among the entries.
    pub fn submodules(&self) -> impl Iterator<Item = &Path> {
        self.parts.iter().skip(1).map(|part| &*part.dir)
    }

    /// The repository that a path is in: the directory of a submodule, or an empty path for the checkout itself.
    pub fn repository_of(&self, path: &Path) -> &Path {
        self.parts.iter().map(|part| &*part.dir).rfind(|dir| path.starts_with(dir)).unwrap_or(Path::new(""))
    }

    pub fn is_in_submodule(&self, path: &Path) -> bool {
        self.repository_of(path) != Path::new("")
    }

    /// Divides paths among the repositories that they are in. For each of these, there is its directory, and the paths
    /// are relative to that.
    pub fn by_repository(&self, paths: &[PathBuf]) -> BTreeMap<&Path, Vec<PathBuf>> {
        let mut found: BTreeMap<&Path, Vec<PathBuf>> = BTreeMap::new();
        for path in paths {
            let dir = self.repository_of(path);
            // To strip nothing would still take the separator off that marks a directory.
            let inside = if dir == Path::new("") { path } else { path.strip_prefix(dir).unwrap_or(path) };
            found.entry(dir).or_default().push(inside.to_path_buf());
        }
        found
    }

    /// Optional parts at the end of the file: the name of each, and the part with its header.
    fn extensions(&self) -> Result<Vec<([u8; 4], &[u8])>> {
        let bytes = &self.bytes[..self.parts.get(1).map_or(self.bytes.len(), |submodule| submodule.start)];
        let mut found = Vec::new();
        let mut at = self.entries_end;
        while at < bytes.len() {
            let name = bytes.get(at..at + 4).and_then(|name| name.try_into().ok()).context("truncated git index")?;
            let end = at + 8 + be32(bytes, at + 4)? as usize;
            found.push((name, bytes.get(at..end).context("truncated git index")?));
            at = end;
        }
        Ok(found)
    }

    /// Whether every file has an entry here. Git can also keep most of them in a second file, or have one
    /// entry for a whole directory.
    pub fn is_complete(&self) -> bool {
        // Git writes such parts with lower-case names: whoever does not know them must not use the file.
        self.extensions().is_ok_and(|found| found.iter().all(|(name, _)| !name[0].is_ascii_lowercase()))
    }

    /// Removes the marks by which git was told not to look at certain files. A change in such a file would
    /// stay invisible. Also removes the mark of files that somebody only intends to add. Returns whether there were
    /// any.
    ///
    /// `sparse` says that the marks come from a sparse checkout and that the files are not there at all.
    pub fn reveal(&mut self, sparse: bool) -> bool {
        let marks = if sparse { INTENT_TO_ADD } else { INTENT_TO_ADD | SKIP_WORKTREE };
        let mut changed = false;
        for entry in &mut self.entries {
            let at = entry.at + STAT + self.oid_len;
            if entry.flags & ASSUME_UNCHANGED != 0 {
                entry.flags &= !ASSUME_UNCHANGED;
                self.bytes[at..at + 2].copy_from_slice(&entry.flags.to_be_bytes());
                changed = true;
            }
            if entry.extended & marks != 0 {
                entry.extended &= !marks;
                self.bytes[at + 2..at + 4].copy_from_slice(&entry.extended.to_be_bytes());
                changed = true;
            }
        }
        changed
    }

    /// Whether a file has the mark of those that git leaves out of a sparse checkout.
    pub fn is_skipped(&self, entry: &Entry) -> bool {
        entry.extended & SKIP_WORKTREE != 0
    }

    pub fn has_skipped_files(&self) -> bool {
        self.entries.iter().any(|entry| self.is_skipped(entry))
    }

    /// Whether git was told not to look at this file.
    pub fn is_hidden(&self, entry: &Entry) -> bool {
        entry.flags & ASSUME_UNCHANGED != 0 || self.is_skipped(entry)
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Path of an entry, relative to the top of the checkout, with forward slashes.
    pub fn path(&self, entry: &Entry) -> &[u8] {
        &self.paths[entry.path.clone()]
    }

    /// Position of the first entry whose path is not less than `path`.
    fn position(&self, path: &[u8]) -> usize {
        self.entries.partition_point(|entry| self.path(entry) < path)
    }

    /// Finds a file by its path. Files with conflicts are not found.
    pub fn find(&self, path: &[u8]) -> Option<&Entry> {
        let entry = self.entries.get(self.position(path))?;
        (self.path(entry) == path && entry.flags & 0x3000 == 0).then_some(entry)
    }

    /// Whether git tracks a file, be it one with conflicts.
    pub fn has(&self, path: &[u8]) -> bool {
        self.entries.get(self.position(path)).is_some_and(|entry| self.path(entry) == path)
    }

    /// The directories that contain tracked files, relative to the top. The first one is the top itself.
    pub fn dirs(&self) -> Vec<PathBuf> {
        let mut dirs = vec![PathBuf::new()];
        let mut last: &[u8] = b"";
        for path in self.entries.iter().map(|entry| self.path(entry)) {
            for at in memchr::memchr_iter(b'/', path) {
                // Entries are in order, so all files below a directory follow each other.
                if !last.starts_with(&path[..=at]) {
                    dirs.push(from_git(&path[..at]));
                }
            }
            last = path;
        }
        dirs
    }

    /// Names of what git tracks in a directory: files, and directories with such files.
    pub fn names_in(&self, dir: &[u8]) -> Vec<&[u8]> {
        let prefix = if dir.is_empty() { Vec::new() } else { [dir, b"/"].concat() };
        let mut names = Vec::new();
        let mut at = self.position(&prefix);
        while let Some(rest) = self.entries.get(at).and_then(|entry| self.path(entry).strip_prefix(&prefix[..])) {
            let name = rest.split(|byte| *byte == b'/').next().unwrap_or(rest);
            names.push(name);
            // The character after the slash, so that this is the end of what is in the directory.
            at = if name == rest { at + 1 } else { self.position(&[&prefix, name, b"0"].concat()) };
        }
        names
    }

    /// Identifies the paths in the index, whatever the files contain.
    pub fn id_of_paths(&self) -> String {
        self.id(|_, _| {})
    }

    /// Identifies what the index says about all files.
    pub fn id_of_contents(&self) -> String {
        self.id(|hash, entry| {
            hash.update(self.mode(entry).to_be_bytes());
            hash.update((entry.flags & 0x3000).to_be_bytes());
            hash.update(self.oid(entry));
        })
    }

    fn id(&self, describe: impl Fn(&mut sha1::Sha1, &Entry)) -> String {
        let mut hash = sha1::Sha1::new();
        for entry in &self.entries {
            hash.update(self.path(entry));
            hash.update([0]);
            describe(&mut hash, entry);
        }
        hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Files below a directory. An empty name means the top of the checkout.
    pub fn below<'a>(&'a self, dir: &[u8]) -> impl Iterator<Item = &'a Entry> {
        let prefix = if dir.is_empty() { Vec::new() } else { [dir, b"/"].concat() };
        let start = self.position(&prefix);
        self.entries[start..].iter().take_while(move |entry| self.path(entry).starts_with(&prefix))
    }

    /// The files that tell git how to convert others, and the id of each one's contents. Submodules have their own.
    pub fn attributes(&self) -> Vec<(&[u8], &[u8])> {
        let is_one = |path: &[u8]| path == b".gitattributes" || path.ends_with(b"/.gitattributes");
        let is_own = |entry: &Entry| self.parts.get(1).is_none_or(|submodule| entry.at < submodule.start);
        let entries = self.entries.iter().filter(|entry| is_own(entry) && is_one(self.path(entry)));
        entries.map(|entry| (self.path(entry), self.oid(entry))).collect()
    }

    /// Whether the file in the checkout is what the index says.
    pub fn is_clean(&self, entry: &Entry, top: &Path) -> bool {
        self.time_if_clean(entry, top).is_some()
    }

    /// Modification time of the file in the checkout if it is what the index says.
    pub fn time_if_clean(&self, entry: &Entry, top: &Path) -> Option<i128> {
        self.compare(entry, top, false)
    }

    /// Like [`Self::is_clean`], but a file that was only touched counts as changed: what was built from it may
    /// have been built while it was different.
    pub fn is_untouched(&self, entry: &Entry, top: &Path) -> bool {
        self.compare(entry, top, true).is_some()
    }

    fn compare(&self, entry: &Entry, top: &Path, with_time: bool) -> Option<i128> {
        let path = top.join(from_git(self.path(entry)));
        let meta = std::fs::symlink_metadata(&path).ok()?;
        let (known, now) = (self.stat(entry), Stat::of(&meta));
        let is_same = known.matches(&now);
        // Git sets the size to zero if it wants the contents to be compared.
        let may_be_same = is_same || (!with_time && (known.size == now.size || known.size == 0));
        let is_clean =
            (is_same && !self.is_racy(entry, &meta)) || (may_be_same && self.has_content(entry, &path, &meta));
        is_clean.then(|| mtime_ns(&meta))
    }

    /// When the index that has this entry was written, in nanoseconds since 1970.
    fn written(&self, entry: &Entry) -> i128 {
        self.parts.iter().rfind(|part| part.start <= entry.at).map_or(i128::MIN, |part| part.written)
    }

    /// Whether a file may have been edited without a visible trace, because that happened in the same
    /// instant in which the index was written.
    fn is_racy(&self, entry: &Entry, meta: &Metadata) -> bool {
        let (changed, written) = (mtime_ns(meta), self.written(entry));
        // Some file systems store only whole seconds.
        if written % SECOND == 0 { changed / SECOND >= written / SECOND } else { changed + CLOCK_STEP_NS >= written }
    }

    /// Whether a file has exactly the contents that the index says. Of the files that git converts, this is only found out
    /// about those that have other line ends.
    fn has_content(&self, entry: &Entry, path: &Path, meta: &Metadata) -> bool {
        let mode = self.mode(entry);
        let is_link = mode & 0o170_000 == 0o120_000;
        if is_link != meta.is_symlink() || (!is_link && !has_mode(meta, mode)) {
            return false;
        }
        let text = if is_link { std::fs::read_link(path).map(|target| to_git(&target)) } else { std::fs::read(path) };
        let Ok(text) = text else { return false };
        let is_known = |text: &[u8]| {
            let head = format!("blob {}\0", text.len());
            if self.oid_len == 32 {
                sha2::Sha256::new().chain_update(head).chain_update(text).finalize()[..] == *self.oid(entry)
            } else {
                sha1::Sha1::new().chain_update(head).chain_update(text).finalize()[..] == *self.oid(entry)
            }
        };
        // If git has seen a file of this size, which is more than the contents have, it converts line ends.
        let has_seen = || self.stat(entry).size == git_size(meta.len());
        is_known(&text) || (has_seen() && with_short_line_ends(&text).is_some_and(|text| is_known(&text)))
    }

    /// Whether all files in the checkout are what the index says, as far as sizes and times tell. If not,
    /// git may still come to the conclusion that nothing has changed.
    pub fn is_unchanged(&self, top: &Path) -> bool {
        let is_unchanged = AtomicBool::new(true);
        par::run(par::io_threads(), self.entries.chunks(512).collect(), |entries, _| {
            if is_unchanged.load(Ordering::Relaxed) && !entries.iter().all(|entry| self.is_clean(entry, top)) {
                is_unchanged.store(false, Ordering::Relaxed);
            }
        });
        is_unchanged.into_inner()
    }

    pub fn oid(&self, entry: &Entry) -> &[u8] {
        &self.bytes[entry.at + STAT..entry.at + STAT + self.oid_len]
    }

    pub fn mode(&self, entry: &Entry) -> u32 {
        be32(&self.bytes, entry.at + 24).unwrap_or(0)
    }

    pub fn stat(&self, entry: &Entry) -> Stat {
        let field = |i: usize| be32(&self.bytes, entry.at + i * 4).unwrap_or(0);
        Stat {
            ctime: (field(0), field(1)),
            mtime: (field(2), field(3)),
            dev: field(4),
            ino: field(5),
            uid: field(7),
            gid: field(8),
            size: field(9),
        }
    }

    /// Modification time of a file in nanoseconds since 1970, when git last looked at it.
    pub fn mtime(&self, entry: &Entry) -> i128 {
        let (seconds, nanos) = self.stat(entry).mtime;
        i128::from(seconds) * 1_000_000_000 + i128::from(nanos)
    }

    fn set_stat(&mut self, at: usize, stat: &Stat) {
        let fields = [
            (0, stat.ctime.0),
            (1, stat.ctime.1),
            (2, stat.mtime.0),
            (3, stat.mtime.1),
            (4, stat.dev),
            (5, stat.ino),
            (7, stat.uid),
            (8, stat.gid),
            (9, stat.size),
        ];
        for (i, value) in fields {
            self.bytes[at + i * 4..at + i * 4 + 4].copy_from_slice(&value.to_be_bytes());
        }
    }

    /// The same index as if it had been written together with another one.
    pub fn dated_like(self, other: &Self) -> Self {
        Self { parts: other.parts.clone(), ..self }
    }

    /// An independent copy.
    pub fn duplicate(&self) -> Self {
        Self {
            bytes: self.bytes.clone(),
            paths: self.paths.clone(),
            entries: self.entries.clone(),
            entries_end: self.entries_end,
            oid_len: self.oid_len,
            checksum_disabled: self.checksum_disabled,
            parts: self.parts.clone(),
        }
    }

    /// Serialises the index of the repository itself. Extensions that describe the old location are left out.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut out = self.bytes[..self.entries_end].to_vec();
        for (name, extension) in self.extensions()? {
            match &name {
                b"TREE" | b"REUC" => out.extend_from_slice(extension),
                _ if name[0].is_ascii_lowercase() => {
                    bail!("git index uses the extension {}", String::from_utf8_lossy(&name))
                }
                // Optional: caches of directories, file monitor state, offsets for threads.
                _ => {}
            }
        }
        let checksum: Vec<u8> = match (self.checksum_disabled, self.oid_len) {
            (true, n) => vec![0; n],
            (false, 32) => sha2::Sha256::digest(&out).to_vec(),
            (false, _) => sha1::Sha1::digest(&out).to_vec(),
        };
        out.extend_from_slice(&checksum);
        Ok(out)
    }
}

impl Entry {
    /// A normal file or link that is checked out: no conflict, not skipped, not merely announced.
    pub fn is_checked_out(&self, mode: u32) -> bool {
        self.flags & 0x3000 == 0
            && self.extended & (SKIP_WORKTREE | INTENT_TO_ADD) == 0
            && matches!(mode & 0o170_000, 0o100_000 | 0o120_000)
    }
}

/// Makes `index`, a copy of the index of `from`, describe the files cloned to `to`.
///
/// Returns the paths that could not be confirmed as clean.
pub fn describe_clone(index: &mut Index, from: &Path, to: &Path) -> Vec<PathBuf> {
    let threads = crate::par::io_threads();
    let shared = &*index;
    let chunk = shared.entries.len().div_ceil(threads).max(256);
    let results: Vec<Vec<Option<Stat>>> = std::thread::scope(|scope| {
        let handles: Vec<_> = shared
            .entries
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    part.iter()
                        .map(|entry| {
                            if !entry.is_checked_out(shared.mode(entry)) {
                                return None;
                            }
                            let path = from_git(shared.path(entry));
                            let copy = to.join(&path);
                            let old = std::fs::symlink_metadata(from.join(path)).ok()?;
                            let new = std::fs::symlink_metadata(&copy).ok()?;
                            let recorded = shared.stat(entry);
                            let is_copy = new.len() == old.len()
                                && mtime_ns(&new) == mtime_ns(&old)
                                && new.file_type() == old.file_type();
                            let is_known = is_copy && !shared.is_racy(entry, &old) && recorded.matches(&Stat::of(&old));
                            // Git would write the file again, and tools would take it for changed. It stores
                            // no size if it does not trust the time itself.
                            let may_be_same = recorded.size == 0 || recorded.size == git_size(new.len());
                            (is_known || (may_be_same && shared.has_content(entry, &copy, &new)))
                                .then(|| Stat::of(&new))
                        })
                        .collect()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });

    let mut unknown = Vec::new();
    let mut updates = Vec::with_capacity(index.entries.len());
    let stats = results.into_iter().flatten().chain(std::iter::repeat(None));
    for (entry, stat) in index.entries.iter().zip(stats) {
        if stat.is_none() && entry.is_checked_out(index.mode(entry)) {
            unknown.push(from_git(index.path(entry)));
        }
        updates.push((entry.at, stat.unwrap_or_default()));
    }
    for (at, stat) in updates {
        index.set_stat(at, &stat);
    }
    unknown
}

/// Records the current information of files that have only got another time. `known` tells this time for a path, if the id
/// is that of what is in the file. If somebody changes the file in the meantime, it has yet another time, and git must
/// notice that.
///
/// Git also looks into files that are as new as the index, since it compares only whole seconds. After this, the index is
/// newer. So those that have changed get the size zero, which makes git look into them. It does the same itself.
pub fn confirm(index: &mut Index, root: &Path, known: impl Fn(&[u8], &[u8]) -> Option<i128>) {
    let files = index.entries.iter().filter(|entry| entry.is_checked_out(index.mode(entry)));
    let updates = files.filter_map(|entry| {
        if let Some(time) = known(index.path(entry), index.oid(entry)) {
            let meta = std::fs::symlink_metadata(root.join(from_git(index.path(entry)))).ok()?;
            if mtime_ns(&meta) == time {
                return Some((entry.at, Stat::of(&meta)));
            }
        }
        let is_as_new = index.mtime(entry) / SECOND >= index.written(entry) / SECOND;
        (is_as_new && !index.is_clean(entry, root)).then(|| (entry.at, Stat { size: 0, ..index.stat(entry) }))
    });
    let updates: Vec<_> = updates.collect();
    for (at, stat) in updates {
        index.set_stat(at, &stat);
    }
}

#[cfg(unix)]
fn has_mode(meta: &Metadata, mode: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    (meta.mode() & 0o100 != 0) == (mode & 0o100 != 0)
}

/// Windows does not mark programs.
#[cfg(windows)]
fn has_mode(_: &Metadata, _: u32) -> bool {
    true
}

/// Paths of files that are not the same in two indexes. Files with conflicts never are.
pub fn differences(a: &Index, b: &Index) -> Vec<PathBuf> {
    let is_same = |one: &Entry, other: &Entry| {
        (one.flags | other.flags) & 0x3000 == 0 && (a.oid(one), a.mode(one)) == (b.oid(other), b.mode(other))
    };
    let mut found = Vec::new();
    let (mut left, mut right) = (a.entries.as_slice(), b.entries.as_slice());
    // Both are in the same order.
    loop {
        let (path, uses_left, uses_right) = match (left.first(), right.first()) {
            (Some(one), Some(other)) => match a.path(one).cmp(b.path(other)) {
                std::cmp::Ordering::Less => (a.path(one), 1, 0),
                std::cmp::Ordering::Greater => (b.path(other), 0, 1),
                std::cmp::Ordering::Equal if is_same(one, other) => (&b""[..], 1, 1),
                std::cmp::Ordering::Equal => (a.path(one), 1, 1),
            },
            (Some(one), None) => (a.path(one), 1, 0),
            (None, Some(other)) => (b.path(other), 0, 1),
            (None, None) => return found,
        };
        if !path.is_empty() {
            found.push(from_git(path));
        }
        (left, right) = (&left[uses_left..], &right[uses_right..]);
    }
}

/// Modification time in nanoseconds since 1970.
pub fn mtime_ns(meta: &Metadata) -> i128 {
    let Ok(time) = meta.modified() else {
        return i128::MAX / 2;
    };
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => i128::try_from(after.as_nanos()).unwrap_or(i128::MAX / 2),
        Err(before) => -i128::try_from(before.duration().as_nanos()).unwrap_or(0),
    }
}

fn be32(bytes: &[u8], at: usize) -> Result<u32> {
    let field = bytes.get(at..at + 4).context("truncated git index")?;
    Ok(u32::from_be_bytes([field[0], field[1], field[2], field[3]]))
}

fn be16(bytes: &[u8], at: usize) -> Result<u16> {
    let field = bytes.get(at..at + 2).context("truncated git index")?;
    Ok(u16::from_be_bytes([field[0], field[1]]))
}

/// A text with the line ends that git uses. `None` if it has them already.
fn with_short_line_ends(text: &[u8]) -> Option<Vec<u8>> {
    let (mut lines, mut start) = (Vec::new(), 0);
    for end in memchr::memmem::find_iter(text, b"\r\n") {
        lines.extend_from_slice(&text[start..end]);
        start = end + 1;
    }
    lines.extend_from_slice(&text[start..]);
    (start > 0).then_some(lines)
}

/// Distance from `at` to the next NUL byte.
fn nul(bytes: &[u8], at: usize) -> Result<usize> {
    bytes.get(at..).and_then(|rest| rest.iter().position(|b| *b == 0)).context("truncated git index")
}

/// git's variable-length number: big-endian, seven bits per byte, each continuation adds one.
fn varint(bytes: &[u8], mut at: usize) -> Result<(usize, usize)> {
    let mut byte = *bytes.get(at).context("truncated git index")?;
    let mut value = usize::from(byte & 127);
    at += 1;
    while byte & 128 != 0 {
        byte = *bytes.get(at).context("truncated git index")?;
        value = value.checked_add(1).and_then(|v| v.checked_mul(128)).context("bad number in git index")?;
        value += usize::from(byte & 127);
        at += 1;
    }
    Ok((value, at))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsx::{self, Replicate, replicate};
    use crate::git::testing::{commit, repo, write};
    use crate::git::{Repo, git_dir, run, run_bytes};
    use std::ffi::OsStr;
    use std::fs;

    /// Clones the files of a repository into a new worktree and gives it a rewritten index.
    fn cloned_worktree(top: &Path) -> (tempfile::TempDir, PathBuf, Vec<PathBuf>) {
        let other = tempfile::tempdir().unwrap();
        let to = other.path().join("clone");
        let args = ["worktree", "add", "-q", "--no-checkout", "--detach"].map(OsStr::new);
        run(top, &[args.as_slice(), &[to.as_os_str()]].concat()).unwrap();
        let how =
            Replicate { skip: [top.join(".git")].into(), clones: cfg!(target_os = "macos"), ..Default::default() };
        for item in crate::fsx::list(top).unwrap() {
            replicate(&top.join(&item.name), &to.join(&item.name), &how).unwrap();
        }
        let source = git_dir(top).unwrap().join("index");
        let mut index = Index::read(&source, Repo::find(top).unwrap().oid_len()).unwrap();
        let unknown = describe_clone(&mut index, top, &to);
        fs::write(git_dir(&to).unwrap().join("index"), index.to_bytes().unwrap()).unwrap();
        (other, to, unknown)
    }

    /// Lets enough time pass that no file is as new as the index, then has git write the index.
    fn settle(top: &Path) {
        std::thread::sleep(std::time::Duration::from_millis(1100));
        run(top, &["update-index", "--force-write-index"]).unwrap();
    }

    /// Files whose cached information does not match, without git looking at any contents.
    fn mismatches(top: &Path) -> String {
        run(top, &["diff-files", "--name-only"]).unwrap()
    }

    #[test]
    fn to_bytes_reproduces_every_index_version() {
        let dir = repo(&[("a/one.txt", "1"), ("a/two.txt", "2"), ("b.txt", "3")]);
        write(dir.path(), &[("new.txt", "4")]);
        run(dir.path(), &["add", "--intent-to-add", "new.txt"]).unwrap();
        for version in ["2", "4"] {
            run(dir.path(), &["update-index", "--index-version", version, "--force-write-index"]).unwrap();
            let bytes = fs::read(dir.path().join(".git/index")).unwrap();
            assert_eq!(Index::parse(bytes.clone(), 20).unwrap().to_bytes().unwrap(), bytes, "version {version}");
        }
    }

    #[test]
    fn to_bytes_leaves_out_the_files_of_submodules() {
        let dir = repo(&[("a", "1"), ("b/c", "2")]);
        let bytes = fs::read(dir.path().join(".git/index")).unwrap();
        let [index, submodule] = [(); 2].map(|()| Index::parse(bytes.clone(), 20).unwrap());
        assert_eq!(index.with_submodules(vec![("lib".into(), submodule)]).to_bytes().unwrap(), bytes);
    }

    #[test]
    fn confirm_hides_no_change() {
        let dir = repo(&[("a", "1"), ("b", "1"), ("c", "2")]);
        let (top, time) = (dir.path(), 1_000_000_000_000_000_000);
        ["a", "b", "c"].iter().for_each(|name| fsx::set_mtime(&top.join(name), time).unwrap());
        write(top, &[("b", "2")]);
        let one = run(top, &["rev-parse", "HEAD:a"]).unwrap();
        let known = |_: &[u8], oid: &[u8]| (oid[0] == u8::from_str_radix(&one[..2], 16).unwrap()).then_some(time);
        Repo::find(top).unwrap().change_index(top, |index| confirm(index, top, known)).unwrap();
        assert_eq!(run(top, &["diff-files", "--name-only"]).unwrap(), "b\nc");
    }

    /// Git compares whole seconds. It looks into files that are as new as the index, but after that it would not any more.
    #[test]
    fn confirm_hides_no_edit_from_the_second_in_which_git_wrote_the_index() {
        let dir = repo(&[("a", "1"), ("b", "1")]);
        let (top, time) = (dir.path(), 1_000_000_000_000_000_000);
        run(top, &["config", "core.trustctime", "false"]).unwrap();
        let date = |name: &str, time| fsx::set_mtime(&top.join(name), time).unwrap();
        ["a", "b"].iter().for_each(|name| date(name, time));
        run(top, &["update-index", "--refresh"]).unwrap();
        write(top, &[("a", "2")]);
        date("a", time + 1);
        date(".git/index", time + 2);
        Repo::find(top).unwrap().change_index(top, |index| confirm(index, top, |_, _| None)).unwrap();
        assert_eq!(run(top, &["diff-files", "--name-only"]).unwrap(), "a");
    }

    #[test]
    fn dirs_lists_every_directory_once() {
        let dir = repo(&[("a/b/c", ""), ("a/b-c/d", ""), ("a/d", ""), ("ab/c", ""), ("e", "")]);
        let index = Repo::find(dir.path()).unwrap().index_of(dir.path()).unwrap();
        let mut dirs = index.dirs();
        dirs.sort();
        assert_eq!(dirs, ["", "a", "a/b", "a/b-c", "ab"].map(|path| from_git(path.as_bytes())));
    }

    #[test]
    fn names_in_lists_files_and_directories_once() {
        let dir = repo(&[("a/b/c", ""), ("a/b/d", ""), ("a/b-c/d", ""), ("a/d", ""), ("ab/c", ""), ("e", "")]);
        let index = Repo::find(dir.path()).unwrap().index_of(dir.path()).unwrap();
        let names =
            |of: &[u8]| index.names_in(of).into_iter().map(String::from_utf8_lossy).collect::<Vec<_>>().join(" ");
        assert_eq!([names(b""), names(b"a"), names(b"a/b"), names(b"x")], ["a ab e", "b-c b d", "c d", ""]);
    }

    #[test]
    fn id_of_contents_changes_with_a_staged_edit() {
        let dir = repo(&[("a", "1")]);
        let id = || {
            let index = Repo::find(dir.path()).unwrap().index_of(dir.path()).unwrap();
            (index.id_of_paths(), index.id_of_contents())
        };
        let before = id();
        write(dir.path(), &[("a", "2")]);
        run(dir.path(), &["add", "a"]).unwrap();
        assert!(id().0 == before.0 && id().1 != before.1);
    }

    #[test]
    fn describe_clone_lets_git_trust_every_clean_file() {
        let dir = repo(&[("a/one.txt", "1"), ("b.txt", "2"), ("c d.txt", "3")]);
        settle(dir.path());
        let (_keep, to, _) = cloned_worktree(dir.path());
        assert_eq!(mismatches(&to), "");
    }

    #[test]
    fn describe_clone_works_with_sha256() {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), &["init", "-q", "--object-format=sha256"]).unwrap();
        write(dir.path(), &[("a.txt", "1"), ("b/c.txt", "2")]);
        commit(dir.path(), "first");
        settle(dir.path());
        let (_keep, to, _) = cloned_worktree(dir.path());
        assert_eq!(mismatches(&to), "");
    }

    #[test]
    fn describe_clone_recognizes_files_written_together_with_the_index() {
        let dir = repo(&[("a", "1"), ("b", "2")]);
        let index = dir.path().join(".git/index");
        let time = crate::fsx::meta(&index).unwrap().mtime;
        crate::fsx::set_mtime(&dir.path().join("a"), time).unwrap();
        run(dir.path(), &["update-index", "--refresh"]).unwrap();
        crate::fsx::set_mtime(&index, time).unwrap();
        assert!(cloned_worktree(dir.path()).2.is_empty());
    }

    #[test]
    fn describe_clone_finds_an_edit_made_together_with_the_index() {
        let dir = repo(&[("a", "1")]);
        let (index, file) = (dir.path().join(".git/index"), dir.path().join("a"));
        fs::write(&file, "2").unwrap();
        // As if git had looked at the file just before the edit.
        let meta = fs::symlink_metadata(&file).unwrap();
        let mut old = Index::read(&index, 20).unwrap();
        old.set_stat(old.entries[0].at, &Stat::of(&meta));
        fs::write(&index, old.to_bytes().unwrap()).unwrap();
        crate::fsx::set_mtime(&index, mtime_ns(&meta)).unwrap();
        assert_eq!(cloned_worktree(dir.path()).2, [Path::new("a")]);
    }

    #[test]
    fn describe_clone_does_not_hide_an_edit() {
        let dir = repo(&[("a.txt", "one"), ("b.txt", "two")]);
        settle(dir.path());
        write(dir.path(), &[("a.txt", "ONE")]);
        let (_keep, to, unknown) = cloned_worktree(dir.path());
        assert_eq!(unknown, [PathBuf::from("a.txt")]);
        assert_eq!(run(&to, &["status", "--porcelain"]).unwrap(), " M a.txt");
    }

    #[test]
    fn describe_clone_keeps_deleted_files_deleted() {
        let dir = repo(&[("a.txt", "one"), ("b.txt", "two")]);
        settle(dir.path());
        fs::remove_file(dir.path().join("a.txt")).unwrap();
        let (_keep, to, _) = cloned_worktree(dir.path());
        assert_eq!(run(&to, &["status", "--porcelain"]).unwrap(), " D a.txt");
    }

    #[test]
    fn reset_restores_everything_that_differs() {
        let dir = repo(&[("a.txt", "one"), ("b.txt", "two"), ("c.txt", "three")]);
        settle(dir.path());
        write(dir.path(), &[("a.txt", "ONE")]);
        fs::remove_file(dir.path().join("c.txt")).unwrap();
        let (_keep, to, _) = cloned_worktree(dir.path());
        run(&to, &["reset", "-q", "--hard"]).unwrap();
        assert_eq!(run(&to, &["status", "--porcelain"]).unwrap(), "");
        assert_eq!(fs::read_to_string(to.join("a.txt")).unwrap(), "one");
    }

    #[test]
    fn git_completes_a_split_index() {
        let dir = repo(&[("a.txt", "one"), ("b.txt", "two")]);
        run(dir.path(), &["update-index", "--split-index"]).unwrap();
        write(dir.path(), &[("c.txt", "three")]);
        run(dir.path(), &["add", "c.txt"]).unwrap();
        assert!(!Index::read(&dir.path().join(".git/index"), 20).unwrap().is_complete());
        let index = Repo::find(dir.path()).unwrap().index_of(dir.path()).unwrap();
        let paths: Vec<&[u8]> = index.entries().iter().map(|entry| index.path(entry)).collect();
        assert_eq!(paths, [b"a.txt", b"b.txt", b"c.txt"]);
    }

    #[test]
    fn git_completes_a_sparse_index() {
        let dir = repo(&[("a/x", "1"), ("b/y", "2"), ("b/z", "3")]);
        run(dir.path(), &["-c", "index.sparse=true", "sparse-checkout", "set", "--cone", "--sparse-index", "a"])
            .unwrap();
        assert!(!Index::read(&dir.path().join(".git/index"), 20).unwrap().is_complete());
        let index = Repo::find(dir.path()).unwrap().index_of(dir.path()).unwrap();
        assert_eq!(index.entries().len(), 3);
    }

    #[test]
    fn a_file_that_is_left_out_stays_so_when_git_completes_the_index() {
        let dir = repo(&[("a/x", "1"), ("b/y", "2")]);
        run(dir.path(), &["sparse-checkout", "set", "--cone", "a"]).unwrap();
        run(dir.path(), &["update-index", "--split-index"]).unwrap();
        write(dir.path(), &[("b/y", "something else")]);
        assert!(Repo::find(dir.path()).unwrap().index_of(dir.path()).unwrap().has_skipped_files());
    }

    /// Hides an edit in the only file by telling git not to look at it. Returns what a clone has in the end.
    fn after_hidden_edit(mark: &str) -> (String, String) {
        let dir = repo(&[("a.txt", "one")]);
        settle(dir.path());
        run(dir.path(), &["update-index", mark, "a.txt"]).unwrap();
        write(dir.path(), &[("a.txt", "private")]);
        let mut index = Index::read(&dir.path().join(".git/index"), 20).unwrap();
        assert!(index.reveal(false));
        fs::write(dir.path().join(".git/index"), index.to_bytes().unwrap()).unwrap();
        let (_keep, to, _) = cloned_worktree(dir.path());
        run(&to, &["reset", "-q", "--hard"]).unwrap();
        (fs::read_to_string(to.join("a.txt")).unwrap(), run(&to, &["ls-files", "-v"]).unwrap())
    }

    #[test]
    fn reveal_uncovers_an_edit_in_a_file_assumed_unchanged() {
        assert_eq!(after_hidden_edit("--assume-unchanged"), ("one".into(), "H a.txt".into()));
    }

    #[test]
    fn reveal_uncovers_an_edit_in_a_skipped_file() {
        assert_eq!(after_hidden_edit("--skip-worktree"), ("one".into(), "H a.txt".into()));
    }

    #[test]
    fn oid_is_the_one_git_reports() {
        let dir = repo(&[("a.txt", "one")]);
        let index = Repo::find(dir.path()).unwrap().index_of(dir.path()).unwrap();
        let hex: String = index.oid(&index.entries()[0]).iter().map(|b| format!("{b:02x}")).collect();
        let listed = run_bytes(dir.path(), &["rev-parse", ":a.txt"]).unwrap();
        assert_eq!(hex.as_bytes(), listed.trim_ascii_end());
    }
}
