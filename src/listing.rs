//! Finds out what is in a checkout besides tracked files.
//!
//! macOS needs 0.2 s to read the 18,000 directories of a large repository, and four times as long while another
//! program does the same. Asking for the times of these directories takes 0.01 s. So what was found is written down,
//! and next time only directories that have changed since are read again.
//!
//! All file systems but FAT record when the entries of a directory change. Still, where a mistake would cost
//! somebody's work, nothing is taken from memory.

use crate::fsx::{self, Kind};
use crate::git::{self, git_dir, run_bytes, split_paths, to_git};
use crate::index::{CLOCK_STEP_NS, Index};
use crate::par;
use crate::path::from_git;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// Where a listing is kept, relative to the git directory of its checkout.
const FILE: &str = "agentree/listing.json";

/// Files in a checkout that git does not track, relative to its top. A directory that is ignored as a whole
/// is one entry, unless it is that of Pixi. Untracked are only those files that `git status` would show.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Extras {
    pub ignored: Vec<PathBuf>,
    pub untracked: Vec<PathBuf>,
}

/// The entries of a checkout that git does not track, whether it ignores them or not. A directory stands for all
/// that is in it, unless git tracks some of that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    /// Directories that have changed since then may have other entries now. In nanoseconds since 1970.
    since: i64,
    /// Identifies the paths that git tracked at that time.
    tracked: String,
    pub paths: BTreeSet<PathBuf>,
}

impl Listing {
    /// Lists a checkout with the help of what was written down about it.
    pub fn recall(top: &Path, index: &Index) -> Result<Self> {
        let dir = git_dir(top)?;
        let read = || walk(top, index, vec![PathBuf::new()], true);
        if fsx::device(&dir) != fsx::device(top) {
            // On a server, times come from another clock.
            return Ok(Self { since: i64::MIN, tracked: index.id_of_paths(), paths: read() });
        }
        let since = i64::try_from(fsx::now(&dir)? - CLOCK_STEP_NS)?;
        let tracked = index.id_of_paths();
        let old = Self::recorded(top);
        let changed = old.as_ref().filter(|old| old.tracked == tracked);
        let changed = changed.and_then(|old| changed_dirs(top, index, old.since.into()));
        let paths = match (old, changed) {
            (Some(old), Some(changed)) if changed.is_empty() => return Ok(old),
            (Some(old), Some(changed)) => read_again(&old.paths, top, index, changed),
            _ => read(),
        };
        let new = Self { since, tracked, paths };
        new.write_down(&dir.join(FILE));
        Ok(new)
    }

    /// What was written down about a checkout. It may have changed since, see [`Self::refresh`].
    pub fn recorded(top: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(git_dir(top).ok()?.join(FILE)).ok()?).ok()
    }

    /// The listing after whatever has happened in the checkout in the meantime.
    pub fn refresh(&self, top: &Path, index: &Index) -> BTreeSet<PathBuf> {
        match changed_dirs(top, index, self.since.into()) {
            Some(changed) => read_again(&self.paths, top, index, changed),
            None => walk(top, index, vec![PathBuf::new()], true),
        }
    }

    /// Writes down what is in a checkout, if that is known without looking.
    pub fn record(top: &Path, index: &Index, paths: BTreeSet<PathBuf>) -> Result<()> {
        let dir = git_dir(top)?;
        let since = i64::try_from(fsx::now(&dir)? - CLOCK_STEP_NS)?;
        Self { since, tracked: index.id_of_paths(), paths }.write_down(&dir.join(FILE));
        Ok(())
    }

    fn write_down(&self, file: &Path) {
        // Best effort: without it, everything is read again. A name that is not Unicode cannot be written.
        if let Ok(text) = serde_json::to_vec(self) {
            let _ = fsx::write_atomic(file, &text);
        }
    }
}

/// Lists a checkout in which only `dirs` have changed. `paths` are the entries that it had before.
fn read_again(paths: &BTreeSet<PathBuf>, top: &Path, index: &Index, dirs: Vec<PathBuf>) -> BTreeSet<PathBuf> {
    let changed: HashSet<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    // If the directory above has changed as well, somebody may have moved this one here. That leaves the times of the
    // directories in it as they are.
    let may_be_new = |dir: &Path| dir.parent().is_some_and(|above| changed.contains(above) && changed.contains(dir));
    let is_known = |path: &&PathBuf| {
        path.parent().is_none_or(|dir| !changed.contains(dir)) && !path.ancestors().skip(1).any(may_be_new)
    };
    let known = paths.iter().filter(is_known).cloned();
    let (new, same) = dirs.iter().cloned().partition(|dir| may_be_new(dir));
    known.chain(walk(top, index, same, false)).chain(walk(top, index, new, true)).collect()
}

/// Directories with tracked files that may have other entries than at a time, given in nanoseconds since 1970. `None`
/// if some of them do not exist.
fn changed_dirs(top: &Path, index: &Index, since: i128) -> Option<Vec<PathBuf>> {
    let changed = Mutex::new(Vec::new());
    let is_complete = AtomicBool::new(true);
    par::run(par::io_threads(), index.dirs().chunks(256).collect(), |dirs, _| {
        for dir in dirs {
            match fsx::meta(&top.join(dir)) {
                Ok(meta) if meta.kind == Kind::Dir && meta.latest < since => {}
                Ok(meta) if meta.kind == Kind::Dir => par::lock(&changed).push(dir.clone()),
                _ => is_complete.store(false, Ordering::Relaxed),
            }
        }
    });
    is_complete.into_inner().then(|| changed.into_inner().unwrap_or_default())
}

/// Lists the untracked entries of a copy, but only in directories in which something has changed since copying has
/// begun, at `start`. The original may have had some of them for a moment only. `index` is that of the original.
pub fn copied_in_passing(original: &Path, copy: &Path, index: &Index, start: i128) -> BTreeSet<PathBuf> {
    match changed_dirs(original, index, start) {
        Some(dirs) => read_again(&BTreeSet::new(), copy, index, dirs),
        None => walk(copy, index, vec![PathBuf::new()], true),
    }
}

/// Lists what is in a checkout besides tracked files.
///
/// Much faster than `git status --ignored` in large checkouts because directories are read on several
/// threads and git is only asked about the few paths that are not in the index.
pub fn extras(top: &Path, index: &Index) -> Result<Extras> {
    sort_out(top, index, &walk(top, index, vec![PathBuf::new()], true))
}

/// Reads directories with tracked files, and also those in them if `deep`. Returns the entries that git does not
/// track.
fn walk(top: &Path, index: &Index, dirs: Vec<PathBuf>, deep: bool) -> BTreeSet<PathBuf> {
    let found = Mutex::new(BTreeSet::new());
    par::run(par::io_threads(), dirs, |dir, more| {
        let Ok(entries) = fs::read_dir(top.join(&dir)) else {
            return;
        };
        let mut unknown = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let path = dir.join(name);
            let known = to_git(&path);
            if index.has(&known) {
                continue;
            }
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if !is_dir || index.below(&known).next().is_none() {
                unknown.push(path);
            } else if deep {
                more.push(path);
            }
        }
        par::lock(&found).extend(unknown);
    });
    found.into_inner().unwrap_or_default()
}

/// Which of `paths` are in a checkout although git does not track them. The result is the same as if the checkout
/// had been read and had nothing else in it.
pub fn remaining(top: &Path, index: &Index, paths: &BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    for path in paths.iter().filter(|path| fsx::exists(&top.join(path))) {
        let mut place = PathBuf::new();
        let is_settled = path.components().any(|part| {
            place.push(part);
            let known = to_git(&place);
            let is_tracked = index.has(&known);
            let is_whole = !is_tracked && index.below(&known).next().is_none();
            if is_whole {
                found.insert(place.clone());
            }
            is_tracked || is_whole
        });
        if !is_settled {
            // A directory in which git tracks something now.
            found.extend(walk(top, index, vec![path.clone()], true));
        }
    }
    found
}

/// Entries that git does track, under a name that is written in another way: `readme.md` for `README.md`, or an accent
/// as a character of its own. Many volumes take both for the same.
pub fn tracked_otherwise(top: &Path, index: &Index, paths: &BTreeSet<PathBuf>) -> HashSet<PathBuf> {
    // Most paths have few neighbours in this list, and those come right after each other.
    let mut names: (Option<&Path>, Vec<&[u8]>) = (None, Vec::new());
    let mut found = HashSet::new();
    // All volumes of macOS ignore how accents are written, and most ignore the case.
    if cfg!(not(target_os = "macos")) && !ignores_case(top) {
        return found;
    }
    for path in paths {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { continue };
        if names.0 != Some(dir) {
            names = (Some(dir), index.names_in(&to_git(dir)));
        }
        let own = to_git(Path::new(name));
        let may_be_same = |other: &&&[u8]| own.eq_ignore_ascii_case(other) || !(own.is_ascii() || other.is_ascii());
        let is_same = |other: &[u8]| fsx::is_same(&top.join(path), &top.join(dir).join(from_git(other)));
        if names.1.iter().filter(may_be_same).any(|other| is_same(other)) {
            found.insert(path.clone());
        }
    }
    found
}

/// Removes files that the index has under another name of their directory. Where the case of letters does not matter,
/// `Docs/a.md` and `docs/b.md` are in one directory.
fn leave_out_tracked(index: &Index, paths: &mut Vec<PathBuf>) {
    let key = |path: &Path| to_git(path).to_ascii_lowercase();
    let mut unknown: HashSet<Vec<u8>> = paths.iter().map(|path| key(path)).collect();
    for entry in index.entries() {
        unknown.remove(&index.path(entry).to_ascii_lowercase());
    }
    paths.retain(|path| unknown.contains(&key(path)));
}

fn ignores_case(top: &Path) -> bool {
    fsx::exists(&top.join(".GIT"))
}

/// Whether some directory in a tree cannot be read.
fn has_secrets(root: &Path) -> bool {
    let found = AtomicBool::new(false);
    par::run(par::io_threads(), vec![root.to_path_buf()], |dir, more| match fsx::list(&dir) {
        Ok(items) => {
            let dirs = items.into_iter().filter(|item| item.meta.kind == Kind::Dir);
            more.extend(dirs.map(|item| dir.join(item.name)));
        }
        Err(_) => found.store(true, Ordering::Relaxed),
    });
    found.into_inner()
}

/// Asks git something about paths in a checkout. It answers for one repository only, and a submodule is another one.
fn ask<T: IntoIterator<Item = PathBuf>>(
    top: &Path,
    index: &Index,
    paths: &[PathBuf],
    question: impl Fn(&Path, &[PathBuf]) -> Result<T>,
) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for (dir, paths) in index.by_repository(paths) {
        found.extend(question(&top.join(dir), &paths)?.into_iter().map(|path| dir.join(path)));
    }
    Ok(found)
}

/// Which of `paths`, relative to `top`, git ignores in that checkout and its submodules.
pub fn ignored_among(top: &Path, index: &Index, paths: &[PathBuf]) -> Result<HashSet<PathBuf>> {
    Ok(ask(top, index, paths, git::ignored_among)?.into_iter().collect())
}

/// Divides entries that the index does not name into ignored ones and others.
pub fn sort_out(top: &Path, index: &Index, paths: &BTreeSet<PathBuf>) -> Result<Extras> {
    let tracked = tracked_otherwise(top, index, paths);
    let candidates: Vec<PathBuf> = paths.iter().filter(|path| !tracked.contains(*path)).cloned().collect();
    let ignored = ignored_among(top, index, &candidates)?;
    let is_dir = |path: &Path| fsx::meta(&top.join(path)).is_ok_and(|meta| meta.kind == Kind::Dir);
    let is_link = |path: &Path| fsx::meta(&top.join(path)).is_ok_and(|meta| meta.kind == Kind::Link);
    let mut extras = Extras::default();
    let mut unclear: Vec<PathBuf> = tracked.into_iter().filter(|path| is_dir(path)).collect();
    let mut links: Vec<PathBuf> = Vec::new();
    for path in candidates {
        if cfg!(windows) && !ignored.contains(&path) && is_link(&path) {
            links.push(path);
        } else if ignored.contains(&path) {
            extras.ignored.push(path);
        } else if is_dir(&path) {
            unclear.push(path);
        } else {
            extras.untracked.push(path);
        }
    }
    if !unclear.is_empty() {
        // Git shows neither empty directories nor those that contain only ignored files.
        let others = |options: &[&str]| ask(top, index, &unclear, |top, dirs| others_among(top, dirs, options));
        extras.untracked.extend(others(&["--exclude-standard"])?);
        let is_silent = |dir: &Path| !extras.untracked.iter().any(|path| path.starts_with(dir));
        let ignored = others(&["--exclude-standard", "--ignored", "--directory"])?;
        // Many tools hide a directory by a rule inside of it. As a whole, it is what it would be with a rule of the project.
        let rules = ignored.iter().filter(|path| path.ends_with(".gitignore"));
        let hidden: HashSet<&Path> = rules.filter_map(|path| path.parent()).filter(|dir| is_silent(dir)).collect();
        let whole = |path: &PathBuf| path.ancestors().filter(|dir| hidden.contains(dir)).last().unwrap_or(path).into();
        // Git also names the directories above.
        let above: HashSet<&Path> = ignored.iter().flat_map(|path| path.ancestors().skip(1)).collect();
        let entries: BTreeSet<PathBuf> =
            ignored.iter().filter(|path| !above.contains(path.as_path())).map(whole).collect();
        extras.ignored.extend(entries);
        // Git says nothing about a directory that it cannot read, but there may be something in it.
        let closed = unclear.iter().filter(|dir| is_silent(dir) && has_secrets(&top.join(dir)));
        let closed: Vec<PathBuf> = closed.cloned().collect();
        extras.untracked.extend(closed);
        extras.untracked.sort_unstable();
    }
    if !links.is_empty() {
        // There, a link to a directory is a directory for git, and only a rule for all that is behind it covers the link.
        let options = ["--exclude-standard", "--directory", "--no-empty-directory"];
        let shown = ask(top, index, &links, |top, links| others_among(top, links, &options))?;
        let is_shown = |link: &PathBuf| shown.iter().any(|path| path.starts_with(link));
        let (untracked, ignored): (Vec<_>, Vec<_>) = links.into_iter().partition(is_shown);
        extras.untracked.extend(untracked);
        extras.ignored.extend(ignored);
        extras.untracked.sort_unstable();
    }
    if cfg!(windows) {
        stop_at_links(&mut extras, is_link);
    }
    // Pixi has its settings beside what it has installed, so each entry counts for itself.
    for dir in extras.ignored.extract_if(.., |path| path.ends_with(".pixi") && is_dir(path)).collect::<Vec<_>>() {
        let items = fsx::list(&top.join(&dir)).unwrap_or_default();
        extras.ignored.extend(items.into_iter().map(|item| dir.join(item.name)));
    }
    extras.ignored.sort_unstable();
    if !extras.untracked.is_empty() && ignores_case(top) {
        leave_out_tracked(index, &mut extras.untracked);
    }
    Ok(extras)
}

/// Names links instead of what git has found behind them: that belongs to somebody else.
fn stop_at_links(extras: &mut Extras, is_link: impl Fn(&Path) -> bool) {
    let mut known: HashMap<PathBuf, bool> = HashMap::new();
    let mut link_above = |path: &Path| {
        let above: Vec<&Path> = path.ancestors().skip(1).filter(|dir| *dir != Path::new("")).collect();
        let mut above = above.into_iter().rev();
        above.find(|dir| *known.entry(dir.to_path_buf()).or_insert_with(|| is_link(dir))).map(Path::to_path_buf)
    };
    for paths in [&mut extras.untracked, &mut extras.ignored] {
        for path in paths.iter_mut() {
            if let Some(link) = link_above(path) {
                *path = link;
            }
        }
        paths.sort_unstable();
        paths.dedup();
    }
    extras.ignored.retain(|path| extras.untracked.binary_search(path).is_err());
}

/// What `git ls-files --others` lists among `paths` and in those of them that are directories.
pub fn others_among(top: &Path, paths: &[PathBuf], options: &[&str]) -> Result<Vec<PathBuf>> {
    let lists = Mutex::new(Vec::new());
    // The length of a command line is limited.
    par::run(par::io_threads(), paths.chunks(100).collect(), |paths, _| {
        let args = [&["ls-files", "--others", "-z"], options, &["--"]].concat();
        let paths = paths.iter().map(|path| path.as_os_str());
        let args: Vec<&OsStr> = args.into_iter().map(OsStr::new).chain(paths).collect();
        let list = run_bytes(top, &args);
        par::lock(&lists).push(list);
    });
    let mut found = Vec::new();
    for list in lists.into_inner().unwrap_or_default() {
        found.extend(split_paths(&list?));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::{commit, repo, write};
    use crate::git::{Repo, run};
    use crate::path::from_git;
    use std::time::Duration;

    fn paths<T: FromIterator<PathBuf>>(list: &[&str]) -> T {
        list.iter().map(|path| from_git(path.as_bytes())).collect()
    }

    /// The repository in a directory, with the index as it is now.
    fn open(dir: &tempfile::TempDir) -> (PathBuf, Index) {
        let repo = Repo::find(dir.path()).unwrap();
        let index = repo.index_of(&repo.main).unwrap();
        (repo.main, index)
    }

    /// Waits until directories count as older than anything that is read from now on.
    fn wait() {
        std::thread::sleep(Duration::from_millis(50));
    }

    #[test]
    fn extras_does_not_take_a_directory_with_only_ignored_files_for_untracked() {
        let dir = repo(&[(".gitignore", "*.local.json\n"), ("a.txt", "x")]);
        write(dir.path(), &[(".claude/settings.local.json", ""), ("app/[id]/x.local.json", "")]);
        fs::create_dir(dir.path().join("empty")).unwrap();
        let (top, index) = open(&dir);
        let ignored = paths(&[".claude/settings.local.json", "app/[id]/x.local.json"]);
        assert_eq!(extras(&top, &index).unwrap(), Extras { ignored, untracked: Vec::new() });
    }

    /// Many tools write a rule for git into the directory that they make.
    #[test]
    fn extras_takes_a_directory_that_hides_itself_for_one_entry() {
        let dir = repo(&[("a.txt", "x")]);
        write(dir.path(), &[("b/target/.gitignore", "*\n"), ("b/target/debug/app", ""), ("b/target/tag", "")]);
        write(dir.path(), &[("c/.gitignore", "*\n!notes.md\n"), ("c/a.log", ""), ("c/notes.md", "")]);
        let (top, index) = open(&dir);
        let expected =
            Extras { ignored: paths(&["b/target", "c/.gitignore", "c/a.log"]), untracked: paths(&["c/notes.md"]) };
        assert_eq!(extras(&top, &index).unwrap(), expected);
    }

    /// On Windows, git looks behind such a link.
    #[test]
    fn extras_names_a_link_to_a_directory_but_nothing_behind_it() {
        let (dir, outside) = (repo(&[(".gitignore", "models/*\n"), ("src/a.txt", "x")]), tempfile::tempdir().unwrap());
        // This is how a link that agentree has made is hidden.
        write(dir.path(), &[(".git/info/exclude", "/models\n!/models/\n*.bin\n")]);
        write(outside.path(), &[("a", ""), ("b.bin", "")]);
        for link in ["models", "other", "src/in"] {
            fsx::make_dir_link(outside.path(), &dir.path().join(link)).unwrap();
        }
        let (top, index) = open(&dir);
        let expected = Extras { ignored: paths(&["models"]), untracked: paths(&["other", "src/in"]) };
        assert_eq!(extras(&top, &index).unwrap(), expected);
    }

    #[test]
    fn extras_names_what_is_in_the_directory_of_pixi() {
        let dir = repo(&[(".gitignore", ".pixi\n"), ("a.txt", "x")]);
        write(dir.path(), &[(".pixi/envs/default/a", ""), (".pixi/config.toml", ""), ("b/.pixi/config.toml", "")]);
        let (top, index) = open(&dir);
        let ignored = paths(&[".pixi/config.toml", ".pixi/envs", "b/.pixi/config.toml"]);
        assert_eq!(extras(&top, &index).unwrap(), Extras { ignored, untracked: Vec::new() });
    }

    #[test]
    fn extras_divides_ignored_and_untracked_paths() {
        let dir = repo(&[(".gitignore", "node_modules\n*.log\n.env\n"), ("src/a.txt", "x")]);
        write(
            dir.path(),
            &[
                ("node_modules/x/index.js", ""),
                ("src/debug.log", ""),
                (".env", ""),
                ("notes.md", ""),
                ("scratch/keep.txt", ""),
                ("scratch/out.log", ""),
            ],
        );
        let (top, index) = open(&dir);
        let expected = Extras {
            ignored: paths(&[".env", "node_modules", "scratch/out.log", "src/debug.log"]),
            untracked: paths(&["notes.md", "scratch/keep.txt"]),
        };
        assert_eq!(extras(&top, &index).unwrap(), expected);
    }

    /// Tracks `tracked`, gives the first part of its path another name, and looks for what git does not know. Only
    /// where that is the same file under both names.
    fn extras_after_renaming(tracked: &str, from: &str, to: &str) -> Option<Extras> {
        let dir = repo(&[(".gitignore", "*.log\n"), (tracked, "")]);
        fs::rename(dir.path().join(from), dir.path().join(to)).unwrap();
        let (top, index) = open(&dir);
        write(&top, &[(&tracked.replace(from, to).replace(".txt", ".log"), "")]);
        fsx::exists(&top.join(from)).then(|| extras(&top, &index).unwrap())
    }

    #[test]
    fn extras_knows_a_file_whose_name_is_written_differently() {
        for (tracked, other) in [("Read.txt", "READ.txt"), ("\u{e9}.txt", "e\u{301}.txt")] {
            if let Some(extras) = extras_after_renaming(tracked, tracked, other) {
                let ignored = paths(&[&other.replace(".txt", ".log")]);
                assert_eq!(extras, Extras { ignored, untracked: Vec::new() }, "{tracked}");
            }
        }
    }

    #[test]
    fn extras_knows_a_directory_whose_name_is_written_differently() {
        if let Some(extras) = extras_after_renaming("Docs/a.txt", "Docs", "docs") {
            assert_eq!(extras, Extras { ignored: paths(&["docs/a.log"]), untracked: Vec::new() });
        }
    }

    #[test]
    fn extras_knows_a_directory_whose_name_is_written_in_two_ways() {
        let dir = repo(&[("Docs/a.txt", ""), ("Docs/b.txt", ""), ("Docs/deep/c.txt", "")]);
        let oid = run(dir.path(), &["rev-parse", "HEAD:Docs/b.txt"]).unwrap();
        for path in ["b.txt", "deep/c.txt"] {
            run(dir.path(), &["rm", "-q", "--cached", &format!("Docs/{path}")]).unwrap();
            run(dir.path(), &["update-index", "--add", "--cacheinfo", &format!("100644,{oid},docs/{path}")]).unwrap();
        }
        write(dir.path(), &[("Docs/new.txt", "")]);
        let (top, index) = open(&dir);
        if ignores_case(&top) {
            assert_eq!(extras(&top, &index).unwrap().untracked, paths::<Vec<_>>(&["Docs/new.txt"]));
        }
    }

    #[cfg(unix)]
    #[test]
    fn extras_takes_a_directory_that_cannot_be_read_for_untracked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = repo(&[("a.txt", "")]);
        write(dir.path(), &[("closed/a.txt", "")]);
        let (top, index) = open(&dir);
        let set_mode = |mode| fs::set_permissions(top.join("closed"), fs::Permissions::from_mode(mode)).unwrap();
        set_mode(0o000);
        let found = extras(&top, &index).unwrap().untracked;
        set_mode(0o755);
        assert_eq!(found, paths::<Vec<_>>(&["closed"]));
    }

    #[test]
    fn recall_reads_only_directories_that_have_changed() {
        let dir = repo(&[("a/x", ""), ("b/x", "")]);
        let (top, index) = open(&dir);
        wait();
        Listing::record(&top, &index, paths(&["a/invented", "b/invented"])).unwrap();
        wait();
        write(&top, &[("a/new", "")]);
        assert_eq!(Listing::recall(&top, &index).unwrap().paths, paths(&["a/new", "b/invented"]));
    }

    #[test]
    fn recall_finds_new_files_in_a_directory_that_was_moved_here() {
        let dir = repo(&[("a/b/x", ""), ("c/x", "")]);
        let (top, index) = open(&dir);
        write(&top, &[("moved/b/x", ""), ("moved/b/new", ""), ("a/b/old", "")]);
        wait();
        assert_eq!(Listing::recall(&top, &index).unwrap().paths, paths(&["a/b/old", "moved"]));
        wait();
        fs::remove_dir_all(top.join("a")).unwrap();
        fs::rename(top.join("moved"), top.join("a")).unwrap();
        assert_eq!(Listing::recall(&top, &index).unwrap().paths, paths(&["a/b/new"]));
    }

    #[test]
    fn recall_reads_everything_if_other_files_are_tracked() {
        let dir = repo(&[("a/x", ""), ("a/y", "")]);
        let (top, index) = open(&dir);
        wait();
        assert_eq!(Listing::recall(&top, &index).unwrap().paths, paths(&[]));
        run(&top, &["rm", "-q", "--cached", "a/y"]).unwrap();
        let (_, index) = open(&dir);
        assert_eq!(Listing::recall(&top, &index).unwrap().paths, paths(&["a/y"]));
    }

    /// Does to a checkout what people do, and compares what is remembered with what is there.
    #[test]
    fn recall_finds_the_same_as_reading_everything() {
        let dir = repo(&[("top", ""), ("a/x", ""), ("a/b/x", ""), ("a/b/c/x", ""), ("d/x", ""), ("e.d/f/x", "")]);
        let (top, index) = open(&dir);
        let places = ["", "a", "a/b", "a/b/c", "d", "e.d", "e.d/f", "new", "a/new"];
        let elsewhere = tempfile::tempdir().unwrap();
        // Numbers that look random and are the same every time.
        let mut state = 1_u32;
        let mut next = |limit: usize| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as usize % limit
        };
        for step in 0..300 {
            let (place, name) = (top.join(places[next(places.len())]), format!("n{}", next(4)));
            match next(6) {
                0 | 1 => write(&place, &[(&name, "")]),
                2 => write(&place, &[(&format!("{name}.d/file"), "")]),
                3 => fsx::remove(&place.join([name, "x".into()][next(2)].as_str())).unwrap(),
                4 if place != top => fsx::remove(&place).unwrap(),
                5 if place != top => {
                    let away = elsewhere.path().join(place.file_name().unwrap());
                    if away.exists() {
                        fsx::remove(&place).unwrap();
                        fs::create_dir_all(place.parent().unwrap()).unwrap();
                        fs::rename(&away, &place).unwrap();
                    } else if fs::rename(&place, &away).is_ok() {
                        let inside = ["b", "b/c", "c", "f"].map(|dir| away.join(dir));
                        inside.iter().filter(|dir| dir.is_dir()).for_each(|dir| write(dir, &[(&name, "")]));
                    }
                }
                _ => {}
            }
            let expected = walk(&top, &index, vec![PathBuf::new()], true);
            assert_eq!(Listing::recall(&top, &index).unwrap().paths, expected, "after step {step}");
        }
    }

    #[test]
    fn copied_in_passing_finds_what_the_original_had_while_it_was_copied() {
        let (dir, copy) = (repo(&[("a/x", ""), ("b/c/x", ""), ("d/x", "")]), tempfile::tempdir().unwrap());
        let (top, index) = open(&dir);
        write(&top, &[("d/known", "")]);
        wait();
        let start = fsx::now(&top.join(".git")).unwrap();
        write(&top, &[("a/passing", ""), ("b/passing/y", "")]);
        for name in ["a", "b", "d"] {
            fsx::replicate(&top.join(name), &copy.path().join(name), &fsx::Replicate::default()).unwrap();
        }
        ["a/passing", "b/passing"].iter().for_each(|path| fsx::remove(&top.join(path)).unwrap());
        assert_eq!(copied_in_passing(&top, copy.path(), &index, start), paths(&["a/passing", "b/passing"]));
        // The original has another branch by then.
        fsx::remove(&top.join("a")).unwrap();
        let everything = paths(&["a/passing", "b/passing", "d/known"]);
        assert_eq!(copied_in_passing(&top, copy.path(), &index, start), everything);
    }

    #[test]
    fn remaining_finds_the_same_as_reading_everything_after_a_switch() {
        let dir = repo(&[("a/x", ""), ("b/c/x", ""), ("d", "")]);
        let (top, before) = open(&dir);
        run(&top, &["switch", "-q", "-c", "other"]).unwrap();
        run(&top, &["rm", "-q", "-r", "b", "d"]).unwrap();
        write(&top, &[("cache/tracked", ""), ("d/x", ""), ("new/x", "")]);
        commit(&top, "other files");
        run(&top, &["switch", "-q", "main"]).unwrap();
        write(&top, &[("a/one", ""), ("b/c/two", ""), ("b/three/x", ""), ("cache/four", ""), ("gone", "")]);
        let known = walk(&top, &before, vec![PathBuf::new()], true);
        fs::remove_file(top.join("gone")).unwrap();
        run(&top, &["switch", "-q", "other"]).unwrap();
        let (_, after) = open(&dir);
        let expected = walk(&top, &after, vec![PathBuf::new()], true);
        assert_eq!(expected, paths(&["a/one", "b", "cache/four"]));
        assert_eq!(remaining(&top, &after, &known), expected);
    }
}
