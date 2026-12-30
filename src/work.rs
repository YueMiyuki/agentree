//! Finds and keeps what somebody has made in a checkout and git does not have yet.
//!
//! Nothing here deletes or converts work. A checkout with uncommitted work stays, or is moved aside as a
//! whole; from other checkouts only the files that nobody could make again are moved aside.

use crate::db::sqlite::{database_of, files_of};
use crate::fsx::{self, Item, Kind, Meta, Replicate};
use crate::git::{self, Repo, run, run_bytes, to_git};
use crate::index::Index;
use crate::listing::{self, Extras, Listing};
use crate::path::from_git;
use crate::{compiled, par, policy, submodules};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// Files that git keeps while an operation with several steps is under way, and its name.
pub const UNFINISHED: [(&str, &str); 7] = [
    ("rebase-merge", "rebase"),
    ("rebase-apply", "rebase"),
    ("MERGE_HEAD", "merge"),
    ("CHERRY_PICK_HEAD", "cherry-pick"),
    ("REVERT_HEAD", "revert"),
    ("sequencer", "sequence of commits"),
    ("BISECT_LOG", "bisect"),
];

/// The operation with several steps that is under way.
fn unfinished(git_dir: &Path) -> Option<&'static str> {
    UNFINISHED.iter().find(|(file, _)| fsx::exists(&git_dir.join(file))).map(|(_, operation)| *operation)
}

pub fn is_unfinished(git_dir: &Path) -> bool {
    unfinished(git_dir).is_some()
}

/// What is in a checkout besides the commit it is at.
#[derive(Debug, Default)]
pub struct Found {
    /// What would be lost if the checkout were deleted, in words. Does not include ignored files.
    pub work: Vec<String>,
    /// Ignored files, also those in submodules.
    pub ignored: Vec<PathBuf>,
    /// New and edited files that nobody would miss: those that are new or edited in the main checkout as well, with the same
    /// contents, and those of the system. Some programs write files into every project they run in, such as notes for agents.
    pub copies: Vec<PathBuf>,
}

/// More files than this are not compared with the main checkout.
const MANY: usize = 100;

/// Looks for work that git does not have.
pub fn find(repo: &Repo, top: &Path) -> Result<Found> {
    find_among(repo, top, listing::extras, |_, _| false)
}

/// Like [`find`] in a checkout whose preparation was interrupted before all files were there. What that has left is no
/// work: copies from the main checkout, and files of the commit that git was to check out.
pub fn find_in_begun(repo: &Repo, top: &Path, commit: &str) -> Result<Found> {
    // This fails if the branch was not made yet.
    let wanted = submodules::files_for(repo, top, commit).ok();
    let is_from_git = |index: &Index, path: &Path| {
        // It makes several files at once and writes to them after that, so some may still be empty.
        let is_empty = || fsx::meta(&top.join(path)).is_ok_and(|meta| meta.kind == Kind::File && meta.size == 0);
        index.find(&to_git(path)).is_some_and(|entry| index.is_clean(entry, top) || is_empty())
    };
    find_among(repo, top, listing::extras, |index, path| {
        // Files in a submodule have paths of their own, and commits in it are kept in any case.
        index.repository_of(path) == path
            || wanted.as_ref().is_some_and(|index| is_from_git(index, path))
            || is_left_over(&top.join(path), &repo.main.join(path))
    })
}

/// Like [`find`], but faster and only for display: relies on what was written down about the checkout.
pub fn glance(repo: &Repo, top: &Path) -> Result<Found> {
    let list = |top: &Path, index: &Index| match Listing::recall(top, index) {
        Ok(listing) => listing::sort_out(top, index, &listing.paths),
        // An agent in a sandbox may not write to git's directory.
        Err(_) => listing::extras(top, index),
    };
    find_among(repo, top, list, |_, _| false)
}

fn find_among(
    repo: &Repo,
    top: &Path,
    list: impl Fn(&Path, &Index) -> Result<Extras> + Sync,
    is_ours: impl Fn(&Index, &Path) -> bool + Sync,
) -> Result<Found> {
    let git_dir = git::git_dir(top)?;
    let mut found = Found::default();
    if let Some(operation) = unfinished(&git_dir) {
        found.work.push(format!("an unfinished {operation}"));
    }
    let index = submodules::files_of(repo, top)?;
    // Looking for new files takes longest, and we need the ignored ones as well.
    let (changes, extras) = std::thread::scope(|scope| {
        let reading = scope.spawn(|| list(top, &index));
        (changes(&index, top), reading.join().map_err(|_| anyhow!("reading {} failed", top.display())))
    });
    let (mut changes, mut extras) = (changes?, extras??);
    changes.retain(|(_, path)| !is_ours(&index, path));
    extras.untracked.retain(|path| !is_ours(&index, path));
    let is_few = changes.len() + extras.untracked.len() <= MANY;
    // Files with staged changes have two versions, of which only one could be in the main checkout.
    let edited = changes.iter().filter(|(code, _)| *code == *b" M").map(|(_, path)| path);
    let of_main = OnceCell::new();
    let is_copy = |path: &&PathBuf| {
        is_few
            && !index.is_in_submodule(path)
            && is_same_file(&top.join(path), &repo.main.join(path))
            // What the main checkout has committed may be what somebody wants to bring to this branch.
            && of_main.get_or_init(|| repo.index_of(&repo.main).ok()).as_ref().is_some_and(|index| {
                let known = to_git(path);
                index.find(&known).map_or(!index.has(&known), |entry| !index.is_clean(entry, &repo.main))
            })
    };
    let of_system = extras.untracked.iter().filter(|path| is_of_system(path));
    found.copies = edited.chain(&extras.untracked).filter(is_copy).chain(of_system).cloned().collect();

    let others =
        changes.iter().map(|(_, path)| path).chain(&extras.untracked).filter(|path| !found.copies.contains(path));
    let mut names: Vec<String> = others.map(|path| path.display().to_string()).collect();
    names.extend(hidden_edits(&index, top));
    if !names.is_empty() {
        let shown = names.iter().take(3).map(String::as_str).collect::<Vec<_>>().join(", ");
        let more = if names.len() > 3 { ", …" } else { "" };
        let files = if names.len() == 1 { "file" } else { "files" };
        found.work.push(format!("{} uncommitted {files} ({shown}{more})", names.len()));
    }
    let inside = worktrees_inside(repo, top);
    found.work.extend(inside.iter().map(|other| format!("another worktree in {}", other.display())));
    found.work.extend(work_of_submodules(&index, top, |path| is_ours(&index, path))?);
    found.ignored = extras.ignored;
    Ok(found)
}

/// Whether the system writes such a file into every directory that somebody opens.
fn is_of_system(path: &Path) -> bool {
    path.ends_with(".DS_Store") || path.ends_with("Thumbs.db")
}

/// Other worktrees of the repository that are below a checkout.
pub fn worktrees_inside(repo: &Repo, top: &Path) -> Vec<PathBuf> {
    // Git remembers one for a while after somebody has deleted it.
    let is_inside = |other: &PathBuf| other != top && other.starts_with(top) && fsx::exists(&other.join(".git"));
    repo.checkouts().into_iter().filter(is_inside).collect()
}

/// Whether two paths are files with the same contents. A link is not the same as what it leads to.
fn is_same_file(a: &Path, b: &Path) -> bool {
    let (Ok(first), Ok(second)) = (fsx::meta(a), fsx::meta(b)) else {
        return false;
    };
    let is_program = |meta: &Meta| cfg!(unix) && meta.mode & 0o100 != 0;
    let is_alike = first.kind == second.kind && first.size == second.size && is_program(&first) == is_program(&second);
    match first.kind {
        Kind::File if is_alike => is_beginning(a, b),
        Kind::Link if is_alike => fs::read_link(a).ok().zip(fs::read_link(b).ok()).is_some_and(|(a, b)| a == b),
        _ => false,
    }
}

/// Whether a file was made by a compiler.
fn is_program(path: &Path) -> bool {
    // The formats differ in their first bytes.
    let mut start = [0; 18];
    let is_read = fs::File::open(path).and_then(|mut file| file.read_exact(&mut start));
    is_read.is_ok() && compiled::is_compiled(&start)
}

/// Whether a file has the same contents as the beginning of another one. Reads them in pieces, because they can be large.
fn is_beginning(part: &Path, whole: &Path) -> bool {
    let (Ok(mut part), Ok(mut whole)) = (fs::File::open(part), fs::File::open(whole)) else { return false };
    let [mut a, mut b] = [[0; 1 << 13]; 2];
    loop {
        match part.read(&mut a) {
            Ok(0) => return true,
            Ok(count) if whole.read_exact(&mut b[..count]).is_ok() && a[..count] == b[..count] => {}
            _ => return false,
        }
    }
}

/// Whether an interrupted preparation can have left a file or a directory with files like this: none, a copy of the original,
/// or its beginning.
pub fn is_left_over(file: &Path, original: &Path) -> bool {
    /// Systems write whole pages. So somebody has shortened a file that ends elsewhere.
    const PAGE: u64 = 4096;
    let Ok(meta) = fsx::meta(file) else { return true };
    let is_copy = |of_main: Meta| {
        let is_cut_off = meta.size < of_main.size && meta.size.is_multiple_of(PAGE);
        of_main.kind == Kind::File && (is_cut_off || meta.size == of_main.size) && is_beginning(file, original)
    };
    let is_inside = |item: &Item| is_left_over(&file.join(&item.name), &original.join(&item.name));
    match meta.kind {
        Kind::File => fsx::meta(original).is_ok_and(is_copy),
        Kind::Dir => fsx::list(file).is_ok_and(|items| items.iter().all(is_inside)),
        _ => is_same_file(file, original),
    }
}

/// Takes the changes back that nobody would miss, see [`Found::copies`].
pub fn drop_copies(repo: &Repo, top: &Path, copies: &[PathBuf]) -> Result<()> {
    let index = repo.index_of(top)?;
    let (tracked, new): (Vec<_>, Vec<_>) = copies.iter().partition(|path| index.find(&git::to_git(path)).is_some());
    new.iter().try_for_each(|path| fsx::remove(&top.join(path)))?;
    if tracked.is_empty() {
        return Ok(());
    }
    let args = ["checkout-index", "--force", "-u", "--"].map(OsStr::new);
    let paths = tracked.iter().map(|path| path.as_os_str());
    run(top, &args.into_iter().chain(paths).collect::<Vec<_>>()).map(drop)
}

/// Whether nobody has changed anything in a checkout that waits for a branch. `before` identifies the contents of the
/// index when nobody had.
pub fn is_untouched(top: &Path, index: &Index, extras: &Extras, before: Option<&str>) -> bool {
    let is_unchanged = || before == Some(&index.id_of_contents()) && index.is_unchanged(top);
    let is_clean =
        || changes(index, top).is_ok_and(|changes| changes.is_empty()) && hidden_edits(index, top).is_empty();
    extras.untracked.iter().all(|path| is_of_system(path))
        && (is_unchanged() || is_clean())
        && work_of_submodules(index, top, |_| false).is_ok_and(|work| work.is_empty())
}

/// What git finds changed in a checkout and its submodules, apart from new files: two letters that say how, and the path.
fn changes(index: &Index, top: &Path) -> Result<Vec<([u8; 2], PathBuf)>> {
    let args = ["status", "--porcelain", "-z", "--no-renames", "--untracked-files=no", "--ignore-submodules=dirty"];
    let mut found = Vec::new();
    // What git says about files in a submodule depends on many settings, so each one is asked for its own files.
    for dir in [Path::new("")].into_iter().chain(index.submodules()) {
        let listed = run_bytes(&top.join(dir), &args)?;
        let lines = listed.split(|b| *b == 0).filter_map(|line| Some((*line.first_chunk()?, line.get(3..)?)));
        found.extend(lines.map(|(code, path)| (code, dir.join(from_git(path)))));
    }
    Ok(found)
}

/// Edited files that git was told not to look at.
fn hidden_edits(index: &Index, top: &Path) -> Vec<String> {
    let hidden = index.entries().iter().filter(|entry| index.is_hidden(entry) && !index.is_clean(entry, top));
    let present = hidden.filter(|entry| fsx::exists(&top.join(from_git(index.path(entry)))));
    present.map(|entry| String::from_utf8_lossy(index.path(entry)).into_owned()).collect()
}

/// Work in submodules, or in their places, that git does not mention when it is asked for changes.
fn work_of_submodules(index: &Index, top: &Path, is_ours: impl Fn(&Path) -> bool + Sync) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for missing in submodules::listed(index).iter().filter(|path| submodules::is_occupied(top, path, &is_ours)) {
        found.push(format!("files in the place of the submodule {}", missing.display()));
    }
    for submodule in index.submodules() {
        let git_dir = git::git_dir(&top.join(submodule))?;
        if let Some(operation) = unfinished(&git_dir) {
            found.push(format!("an unfinished {operation} in {}", submodule.display()));
        }
        if submodules::has_stash(&git_dir) {
            found.push(format!("a stash in {}", submodule.display()));
        }
        if git::entries(&git_dir).filter_map(|entry| git::top_of(&entry)).any(|top| fsx::exists(&top)) {
            found.push(format!("a worktree of {}", submodule.display()));
        }
        if submodules::is_foreign(top, submodule) {
            found.push(format!("a repository in {}", submodule.display()));
        }
    }
    Ok(found)
}

/// The commits at which a branch has been, one in each line, as far as its log tells.
pub fn past_commits(repo: &Repo, branch: &str) -> Result<String> {
    let name = format!("refs/heads/{branch}");
    // Only git can read logs in the newer format of references.
    if fsx::exists(&repo.common.join("reftable")) {
        return run(&repo.main, &["reflog", "show", "--format=%H", &name, "--"]);
    }
    let log = fs::read(repo.common.join("logs").join(name)).unwrap_or_default();
    let log = String::from_utf8_lossy(&log);
    Ok(log.lines().filter_map(|line| line.split(' ').nth(1)).collect::<Vec<_>>().join("\n"))
}

/// Whether no branch or tag leads to one of the `commits`, one in each line, apart from the branch `except`.
pub fn is_unnamed(repo: &Repo, commits: &str, except: Option<&str>) -> bool {
    let except = except.map(|branch| format!("--exclude={branch}"));
    let names = ["--branches", "--tags", "--remotes", "--glob=refs/agentree/*"];
    let args: Vec<&str> =
        ["rev-list", "-1", "--stdin", "--not"].into_iter().chain(except.as_deref()).chain(names).collect();
    let ask = || git::ask_at(&repo.common, &args, commits);
    let mut found = ask();
    for _ in 0..3 {
        if found.is_err() {
            // Git fails if a branch is deleted while it looks at all of them.
            std::thread::sleep(Duration::from_millis(10));
            found = ask();
        }
    }
    // If there is no answer, it does no harm to be careful.
    !found.is_ok_and(|unnamed| unnamed.is_empty())
}

/// Gives a commit a name if no branch or tag leads to it, so that git keeps it.
pub fn name_commit(repo: &Repo, commit: &str) -> Result<Option<String>> {
    if !is_unnamed(repo, commit, None) {
        return Ok(None);
    }
    let name = format!("refs/agentree/commits/{commit}");
    run(&repo.main, &["update-ref", &name, commit])?;
    Ok(Some(name))
}

/// Whether anything has changed after `time`, in nanoseconds since 1970, in a checkout or in git's entry for it.
pub fn has_changed(top: &Path, time: i128) -> Result<bool> {
    let entry = git::git_dir(top)?;
    // Git writes all logs anew when it cleans up the repository.
    Ok(fsx::has_changed(top, time, true, &|_| false) || fsx::has_changed(&entry, time, true, &|name| name == "logs"))
}

/// Directories of a checkout with ignored files in them, by their paths, each with its [number](fsx::number).
///
/// Files keep their times when somebody moves their directory to a checkout. But that directory has another number than the
/// one that was in its place before.
#[derive(Default, Serialize, Deserialize)]
pub struct Dirs {
    numbers: BTreeMap<PathBuf, String>,
    /// Only on Windows.
    files: Option<Files>,
}

/// Which files were in these directories, as [numbers](Self::number).
///
/// On Windows, a file that somebody overwrites with a copy of another one gets the times of that one. So nothing shows when
/// this has happened, only that the file is not the one from before.
#[derive(Serialize, Deserialize)]
struct Files {
    /// When this was written down, in nanoseconds since 1970.
    time: i128,
    numbers: HashSet<u64>,
}

impl Files {
    fn number(path: &Path, meta: &Meta) -> u64 {
        let mut hasher = DefaultHasher::new();
        (path, meta.mtime, meta.size).hash(&mut hasher);
        hasher.finish()
    }

    /// Whether a file was replaced, although its times are from before.
    fn is_replaced(&self, path: &Path, meta: &Meta) -> bool {
        meta.kind == Kind::File && meta.latest <= self.time && !self.numbers.contains(&Self::number(path, meta))
    }
}

impl Dirs {
    /// Where this is kept in the git directory of a checkout. It can be large, and few commands need it. It does not go with
    /// the directory `agentree` when the checkout is given back, because it is needed until the next branch has that.
    const FILE: &str = "agentree-dirs.json";

    /// Finds the directories above some `ignored` paths, and those below them as far as [`own_files`] looks there.
    pub fn around<'a>(top: &Path, ignored: impl IntoIterator<Item = &'a PathBuf>) -> Self {
        let (found, files) = (Mutex::new(BTreeMap::new()), Mutex::new(HashSet::new()));
        let note = |path: &Path, meta: &Meta| {
            if cfg!(windows) && meta.kind == Kind::File {
                par::lock(&files).insert(Files::number(path, meta));
            }
        };
        let add = |dir: &Path| {
            // JSON has no other names. Without its number, a directory counts as one that somebody has moved.
            if let Some(number) = fsx::number(&top.join(dir)).filter(|_| dir.to_str().is_some()) {
                par::lock(&found).insert(dir.to_owned(), number);
            }
        };
        let ignored = policy::with_whole_packages(top, ignored);
        let paths: Vec<(PathBuf, bool)> = ignored.into_iter().map(|path| (path, false)).collect();
        let above: HashSet<&Path> = paths.iter().flat_map(|(path, _)| path.ancestors().skip(1)).collect();
        par::run(par::io_threads(), above.into_iter().collect(), |dir, _| add(dir));
        par::run(par::io_threads(), paths, |(path, is_inside), more| {
            let dir = top.join(&path);
            let look = |meta: Meta| {
                note(&path, &meta);
                meta.kind == Kind::Dir
            };
            let is_dir = is_inside || fsx::meta(&dir).is_ok_and(look);
            let is_searched = || policy::is_scratch(&dir) || !policy::can_be_made_again(&dir, is_inside);
            if is_dir && is_searched() && !fsx::exists(&dir.join(".git")) {
                add(&path);
                if cfg!(windows) {
                    // The list has the times and sizes as well.
                    for item in fsx::list(&dir).unwrap_or_default() {
                        let path = path.join(&item.name);
                        note(&path, &item.meta);
                        more.extend((item.meta.kind == Kind::Dir).then_some((path, true)));
                    }
                    return;
                }
                // There may be many files, and their times do not matter.
                let entries = fs::read_dir(fsx::literal(&dir)).into_iter().flatten().flatten();
                let dirs = entries.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()));
                more.extend(dirs.map(|entry| (path.join(entry.file_name()), true)));
            }
        });
        // Not in the checkout, whose own time would change.
        let time = if cfg!(windows) { top.parent().and_then(|dir| fsx::now(dir).ok()) } else { None };
        let files = time.map(|time| Files { time, numbers: files.into_inner().unwrap_or_default() });
        Self { numbers: found.into_inner().unwrap_or_default(), files }
    }

    /// Whether a directory is one of them.
    fn has(&self, top: &Path, path: &Path) -> bool {
        self.numbers.get(path).is_some_and(|number| fsx::number(&top.join(path)).as_ref() == Some(number))
    }

    /// Writes this down for the next [`own_files`] of a checkout.
    pub fn save(&self, top: &Path) -> Result<()> {
        fsx::write_atomic(&git::git_dir(top)?.join(Self::FILE), &serde_json::to_vec(self)?)
    }

    /// What was written down about a checkout. Without it, all changed directories count as moved.
    pub fn saved(top: &Path) -> Self {
        let read = || serde_json::from_slice(&fs::read(git::git_dir(top).ok()?.join(Self::FILE)).ok()?).ok();
        read().unwrap_or_default()
    }
}

/// Ignored files and directories that only this checkout has: those that somebody has made, changed or moved here after it was
/// `sealed`, in nanoseconds since 1970. What tools can make again is left out. `dirs` are those that were there at that time.
pub fn own_files(repo: &Repo, top: &Path, ignored: &[PathBuf], sealed: i128, dirs: Dirs) -> Vec<PathBuf> {
    let search = Search { dirs, ..Search::new(repo, top, sealed) };
    let (places, mut seeds) = (policy::with_whole_packages(top, ignored), Vec::new());
    // Git names the ignored files one by one if their directory has others as well.
    let mut moved: HashMap<&Path, bool> = HashMap::new();
    let mut is_moved = |dir| {
        let look = || fsx::meta(&top.join(dir)).is_ok_and(|meta| search.is_moved(dir, &meta));
        *moved.entry(dir).or_insert_with(look)
    };
    for path in &places {
        if let Ok(meta) = fsx::meta(&top.join(path)) {
            let is_scratch = path.ancestors().skip(1).any(|dir| policy::is_scratch(&top.join(dir)));
            let is_moved = path.ancestors().skip(1).any(&mut is_moved);
            search.look_at(path.clone(), &meta, Place { is_scratch, is_moved, ..Place::default() }, &mut seeds);
        }
    }
    search.finish(seeds, ignored)
}

/// Files and directories at certain `paths` that the main checkout does not have like that, no matter when they were made.
/// What tools can make again is left out.
pub fn unlike_main(repo: &Repo, top: &Path, paths: &[PathBuf]) -> Vec<PathBuf> {
    // All files count as changed after this time, so their contents are compared.
    let search = Search::new(repo, top, i128::MIN);
    let mut dirs = Vec::new();
    for path in paths.iter().filter(|path| fsx::is_within(top, path)) {
        if let Ok(meta) = fsx::meta(&top.join(path)) {
            let place = Place { is_inside: true, is_moved: true, ..Place::default() };
            search.look_at(path.clone(), &meta, place, &mut dirs);
        }
    }
    search.finish(dirs, paths)
}

/// Where something that git ignores is found.
#[derive(Clone, Copy, Default)]
struct Place {
    /// Git has named a directory above it, but not the file.
    is_inside: bool,
    /// Programs keep files that nobody would miss in a directory above it.
    is_scratch: bool,
    /// It is among installed packages, where only the clones of repositories can be somebody's work.
    is_package: bool,
    /// Somebody has moved a directory above it here. The times of what is in it do not show that.
    is_moved: bool,
}

/// A search for files that only one checkout has.
struct Search<'a> {
    repo: &'a Repo,
    top: &'a Path,
    sealed: i128,
    dirs: Dirs,
    /// How files were copied from the main checkout.
    how: Replicate,
    found: Mutex<BTreeSet<PathBuf>>,
}

impl<'a> Search<'a> {
    fn new(repo: &'a Repo, top: &'a Path, sealed: i128) -> Self {
        let how = Replicate { reroot: Some((repo.main.clone(), top.to_owned())), ..Replicate::default() };
        let (dirs, found) = (Dirs::default(), Mutex::default());
        Self { repo, top, sealed, dirs, how, found }
    }

    /// Searches directories with everything in them, and returns what was found, also before. All of that is in `paths`.
    fn finish(self, dirs: Vec<(PathBuf, Place)>, paths: &[PathBuf]) -> Vec<PathBuf> {
        par::run(par::io_threads(), dirs, |(dir, place), more| match fsx::list(&self.top.join(&dir)) {
            Ok(items) => items.iter().for_each(|item| {
                let path = dir.join(&item.name);
                let meta = fsx::current(&self.top.join(&path), &item.meta);
                self.look_at(path, &meta, place, more);
            }),
            // It may hold anything.
            Err(_) => self.add(dir),
        });
        let mut found = self.found.into_inner().unwrap_or_default();
        let paths: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
        let is_among = |path: &PathBuf| path.ancestors().any(|above| paths.contains(above));
        // There may be a submodule among packages. Git says itself what is new in that.
        found.retain(is_among);
        // If one of them is a part of a database, it is of no use without the others.
        let files: Vec<PathBuf> = found.iter().flat_map(|path| files_of(&database_of(path))).filter(is_among).collect();
        found.extend(files.into_iter().filter(|path| fsx::exists(&self.top.join(path))));
        found.into_iter().collect()
    }

    fn add(&self, path: PathBuf) {
        par::lock(&self.found).insert(path);
    }

    fn is_late(&self, meta: &Meta) -> bool {
        meta.latest > self.sealed
    }

    /// Whether somebody has made something here since then, or has changed it or moved it here. A directory counts as changed
    /// only if it is another one now: its time also moves with every new entry.
    fn is_moved(&self, path: &Path, meta: &Meta) -> bool {
        let is_replaced = || self.dirs.files.as_ref().is_some_and(|files| files.is_replaced(path, meta));
        match meta.kind {
            Kind::Dir => self.is_late(meta) && !self.dirs.has(self.top, path),
            _ => self.is_late(meta) || is_replaced(),
        }
    }

    /// Whether the main checkout has everything that is in a directory, apart from what is left out.
    fn is_copied(&self, dir: &Path) -> bool {
        let place = Place { is_inside: true, is_moved: true, ..Place::default() };
        // Nothing is later than this, so everything is compared, but contents only if the times differ.
        let search = Search::new(self.repo, self.top, i128::MAX);
        search.finish(vec![(dir.to_owned(), place)], &[dir.to_owned()]).is_empty()
    }

    /// Looks at a file, or at a directory without what is in it. If that has to be read, it is added to `more`.
    fn look_at(&self, path: PathBuf, meta: &Meta, place: Place, more: &mut Vec<(PathBuf, Place)>) {
        let (file, original) = (self.top.join(&path), self.repo.main.join(&path));
        let of_main = || fsx::meta(&original).ok();
        let is_new_dir = || meta.kind == Kind::Dir && of_main().is_none_or(|main| main.kind != Kind::Dir);
        let is_replaceable = || match place.is_scratch {
            true => policy::is_temporary(&file),
            // The name of a new directory does not prove that a program has written what is in it.
            false => policy::can_be_made_again(&file, place.is_inside || is_new_dir()),
        };
        let is_moved = place.is_moved || self.is_moved(&path, meta);
        let inside = Place { is_inside: true, is_moved, ..place };
        match meta.kind {
            // Of the clone of another repository, a part is of no use.
            Kind::Dir if fsx::exists(&file.join(".git")) => {
                // If everything counts as changed, only a comparison tells.
                let has_changed = || self.sealed > i128::MIN && fsx::has_changed(&file, self.sealed, true, &|_| false);
                let is_own = has_changed() || is_moved && !self.is_copied(&path);
                // A package manager may have made it. What git cannot read, or must not, may be anything.
                let has_work = || !(self.repo.runs_code)(self.top) || has_own_work(&file).unwrap_or(true);
                if is_own && (!place.is_package || has_work()) {
                    self.add(path);
                }
            }
            _ if place.is_package => {}
            Kind::Other => {}
            Kind::File | Kind::Link => {
                let is_shared = || fs::read_link(&file).is_ok_and(|target| target == original);
                let is_equal = |main: Meta| match meta.kind {
                    // Whoever changes a file can give it any time, so only its contents tell. On Windows, a file can also be
                    // replaced by a copy, which has the times of its original.
                    Kind::File if self.is_late(meta) => main.mode == meta.mode && is_same_file(&file, &original),
                    _ => fsx::is_equal(&original, &file, &main, meta, &self.how),
                };
                let is_copy = || of_main().is_some_and(is_equal) || is_shared();
                // The same build makes it again. Elsewhere, only the main checkout shows that something is built there.
                let is_built =
                    || meta.kind == Kind::File && is_program(&file) && (place.is_scratch || is_program(&original));
                if is_moved && !is_copy() && !is_replaceable() && !is_built() {
                    self.add(path);
                }
            }
            Kind::Dir if policy::is_scratch(&file) => more.push((path, Place { is_scratch: true, ..inside })),
            Kind::Dir if is_replaceable() => {
                let places = policy::places_of_clones(&file).into_iter();
                let inside = Place { is_package: true, ..inside };
                more.extend(places.filter_map(|dir| Some((dir.strip_prefix(self.top).ok()?.to_owned(), inside))));
            }
            Kind::Dir if is_moved && is_new_dir() => self.add(path),
            Kind::Dir => more.push((path, inside)),
        }
    }
}

/// Whether the clone of a repository has changes or commits that it did not get from one of its remotes.
fn has_own_work(clone: &Path) -> Result<bool> {
    let status = run_bytes(clone, &["status", "--porcelain", "-z", "--no-renames", "--untracked-files=normal"])?;
    // Installers write next to the sources.
    let is_made = |line: &[u8]| {
        let new = line.strip_prefix(b"?? ").map(|path| clone.join(from_git(path)));
        new.is_some_and(|path| policy::can_be_made_again(&path, true))
    };
    // Some package managers fetch a single commit, for which there is no remote branch.
    let own =
        ["rev-list", "-1", "--ignore-missing", "--exclude=refs/tags/*", "--all", "--not", "--remotes", "FETCH_HEAD"];
    let has_changes = status.split(|b| *b == 0).any(|line| !line.is_empty() && !is_made(line));
    Ok(has_changes || !run(clone, &own)?.is_empty())
}

/// Moves files and directories of a checkout to the directory `to`, all of them or none. If that is interrupted,
/// [`fsx::fill`] brings them back.
pub fn move_aside(top: &Path, paths: &[PathBuf], to: &Path) -> Result<()> {
    // It may be that nobody can write next to the checkout. That only matters for copies.
    let begun = fsx::now(top.parent().unwrap_or(top));
    let moved = paths.iter().try_for_each(|path| {
        let target = to.join(path);
        fs::create_dir_all(fsx::literal(target.parent().unwrap_or(to)))
            .with_context(|| format!("cannot make {}", to.display()))?;
        fsx::transfer(&top.join(path), &target)
    });
    // To another volume they were only copied, and that can take minutes. Until all copies are there, nothing is missing.
    let moved = moved.and_then(|()| {
        let copied: Vec<PathBuf> = paths.iter().map(|path| top.join(path)).filter(|place| fsx::exists(place)).collect();
        if copied.is_empty() {
            return Ok(());
        }
        let begun = begun?;
        let is_late = |place: &&PathBuf| {
            fsx::meta(place).is_ok_and(|meta| meta.ctime > begun) || fsx::has_changed(place, begun, true, &|_| false)
        };
        // Not one by one: if a file has two names, deleting one of them counts as a change of the other.
        if let Some(place) = copied.iter().find(is_late) {
            bail!("somebody has just changed {}", place.display());
        }
        copied.iter().try_for_each(|place| fsx::remove(place))
    });
    moved.map_err(|error| match fsx::fill(to, top) {
        Ok(true) => error,
        _ => error.context(format!("some of its files are in {}", to.display())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::{commit, repo, write};

    fn found(top: &Path) -> Vec<String> {
        let top = crate::path::canonical(top).unwrap();
        // The main checkout has all of its own files, so it has to be another one.
        let other = repo(&[("a.txt", "one")]);
        let common = git::git_dir(&top).unwrap();
        let main = other.path().into();
        find(&Repo { main, common, here: top.clone(), runs_code: |_| true }, &top).unwrap().work
    }

    #[test]
    fn a_clean_checkout_has_no_work() {
        let dir = repo(&[(".gitignore", "*.log\n"), ("a.txt", "one")]);
        write(dir.path(), &[("logs/debug.log", "")]);
        assert_eq!(found(dir.path()), [""; 0]);
    }

    #[test]
    fn changed_and_new_files_are_work() {
        let dir = repo(&[("a.txt", "one"), ("b.txt", "two")]);
        write(dir.path(), &[("a.txt", "ONE"), ("new/file", "")]);
        let new = Path::new("new").join("file");
        assert_eq!(found(dir.path()), [format!("2 uncommitted files (a.txt, {})", new.display())]);
    }

    #[test]
    fn what_the_system_leaves_in_every_directory_is_no_work() {
        let dir = repo(&[("a.txt", "one")]);
        write(dir.path(), &[(".DS_Store", ""), ("new/Thumbs.db", "")]);
        assert_eq!(found(dir.path()), [""; 0]);
        write(dir.path(), &[("new/file", "")]);
        assert_eq!(found(dir.path()), [format!("1 uncommitted file ({})", Path::new("new").join("file").display())]);
    }

    #[test]
    fn an_edit_hidden_from_git_is_work() {
        let dir = repo(&[("a.txt", "one")]);
        run(dir.path(), &["update-index", "--assume-unchanged", "a.txt"]).unwrap();
        assert_eq!(found(dir.path()), [""; 0]);
        write(dir.path(), &[("a.txt", "changed")]);
        assert_eq!(found(dir.path()), ["1 uncommitted file (a.txt)"]);
    }

    #[test]
    fn an_unfinished_merge_is_work() {
        let dir = repo(&[("a.txt", "one")]);
        std::fs::write(dir.path().join(".git/MERGE_HEAD"), git::commit_of(dir.path(), "HEAD").unwrap()).unwrap();
        assert_eq!(found(dir.path()), ["an unfinished merge"]);
    }

    #[test]
    fn an_edit_that_the_main_checkout_has_committed_is_work() {
        let main = repo(&[("a.txt", "two"), ("notes.md", "one")]);
        let other = tempfile::tempdir().unwrap();
        let place = other.path().join("slot");
        run(main.path(), &["worktree", "add", "-q", place.to_str().unwrap(), "-b", "x"]).unwrap();
        write(&place, &[("a.txt", "one")]);
        commit(&place, "older");
        write(&place, &[("a.txt", "two"), ("notes.md", "two")]);
        write(main.path(), &[("notes.md", "two")]);
        let found = find(&Repo::find(main.path()).unwrap(), &crate::path::canonical(&place).unwrap()).unwrap();
        assert_eq!((found.work.join(""), found.copies), ("1 uncommitted file (a.txt)".into(), vec!["notes.md".into()]));
    }

    #[test]
    fn what_an_interrupted_copy_has_left_is_no_work() {
        let (main, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let whole = "0123456789abcdef".repeat(1000);
        let edited = whole.replacen('0', "O", 1);
        let of_other = [
            ("same", &*whole),
            ("begun", &whole[..8192]),
            ("empty", ""),
            ("shortened", &whole[..8000]),
            ("edited", &edited),
            ("edited-and-begun", &edited[..8192]),
        ];
        write(main.path(), &of_other.map(|(name, _)| (name, &*whole)));
        write(other.path(), &of_other);
        write(other.path(), &[("new", "")]);
        let is_work = |name: &&str| !is_left_over(&other.path().join(name), &main.path().join(name));
        let names = of_other.iter().map(|(name, _)| *name).chain(["new", "missing"]);
        assert_eq!(names.filter(is_work).collect::<Vec<_>>(), ["shortened", "edited", "edited-and-begun", "new"]);
    }

    #[test]
    fn a_worktree_inside_is_work_until_somebody_deletes_it() {
        let dir = repo(&[(".gitignore", ".trees\n")]);
        run(dir.path(), &["worktree", "add", "-q", ".trees/x"]).unwrap();
        assert!(found(dir.path())[0].starts_with("another worktree in"));
        fs::remove_dir_all(dir.path().join(".trees")).unwrap();
        assert_eq!(found(dir.path()), [""; 0]);
    }

    #[test]
    fn only_a_commit_without_a_name_gets_one() {
        let dir = repo(&[("a.txt", "one")]);
        let repo = Repo::find(dir.path()).unwrap();
        let name = || name_commit(&repo, &git::commit_of(dir.path(), "HEAD").unwrap()).unwrap();
        assert_eq!(name(), None);
        run(dir.path(), &["checkout", "-q", "--detach"]).unwrap();
        write(dir.path(), &[("a.txt", "two")]);
        commit(dir.path(), "second");
        assert!(name().is_some());
        assert_eq!(name(), None);
    }

    #[test]
    fn everything_that_somebody_does_is_a_change_but_not_that_git_cleans_up() {
        let main = repo(&[(".gitignore", "*.local\n"), ("a.txt", "one")]);
        let other = tempfile::tempdir().unwrap();
        let place = other.path().join("slot");
        run(main.path(), &["worktree", "add", "-q", place.to_str().unwrap(), "-b", "x"]).unwrap();
        let entry = git::git_dir(&place).unwrap();
        let is_change = |act: &dyn Fn()| {
            std::thread::sleep(Duration::from_millis(30));
            let before = fsx::now(&entry).unwrap();
            std::thread::sleep(Duration::from_millis(30));
            act();
            has_changed(&place, before).unwrap()
        };
        assert!(!is_change(&|| drop(run(main.path(), &["gc", "--quiet"]).unwrap())));
        assert!(is_change(&|| write(&place, &[("notes.local", "")])));
        // A commit in a submodule.
        assert!(is_change(&|| write(&entry, &[("modules/lib/HEAD", "")])));
    }

    /// Makes the files `before` in the main checkout, copies them, and lets `work` happen in the copy. Returns the own
    /// files of the copy, with forward slashes. All names in `ignored` are ignored. Files in `elsewhere` are only in the copy,
    /// and older than the others.
    fn own_after(ignored: &[&str], before: &[(&str, &str)], work: impl FnOnce(&Path)) -> Vec<String> {
        let main = repo(&[(".gitignore", &ignored.join("\n"))]);
        let slot = tempfile::tempdir().unwrap();
        // Times move in steps.
        let wait = || std::thread::sleep(Duration::from_millis(30));
        let (others, copied): (Vec<_>, Vec<_>) = before.iter().partition(|(path, _)| path.starts_with("elsewhere"));
        write(slot.path(), &others);
        wait();
        [main.path(), slot.path()].iter().for_each(|top| write(top, &copied));
        write(slot.path(), &[(".git", "")]);
        let ignored: Vec<PathBuf> = ignored.iter().map(PathBuf::from).collect();
        let dirs = Dirs::around(slot.path(), &ignored);
        wait();
        // Not in the copy, whose own time would change.
        let sealed = fsx::now(main.path()).unwrap();
        wait();
        work(slot.path());
        let own = own_files(&Repo::find(main.path()).unwrap(), slot.path(), &ignored, sealed, dirs);
        own.iter().map(|path| String::from_utf8(to_git(path)).unwrap()).collect()
    }

    #[test]
    fn own_files_are_new_and_changed_ones_but_not_what_can_be_made_again() {
        let ignored = ["same.local", "changed.local", "data", "notes.local", "dist", "node_modules", "dev.log"];
        let before = [("same.local", "1"), ("changed.local", "1"), ("data/a", "1"), ("data/b", "1"), ("go.mod", "")];
        let own = own_after(&ignored, &before, |top| {
            write(top, &[("changed.local", "2"), ("data/b", "2"), ("data/run.log", ""), ("notes.local", "")]);
            write(top, &[("dist/x", ""), ("node_modules/x", ""), ("dev.log", "")]);
        });
        assert_eq!(own, ["changed.local", "data/b", "data/run.log", "notes.local"]);
    }

    #[test]
    fn a_file_that_was_written_again_is_no_own_file_if_the_main_checkout_has_the_same() {
        let own = own_after(&["same.local"], &[("same.local", "1")], |top| write(top, &[("same.local", "1")]));
        assert_eq!(own, [""; 0]);
    }

    /// `chown -R` in a container touches all files, for example. A file can also get back the time that it had.
    #[test]
    fn of_large_files_that_somebody_has_touched_only_edited_ones_are_own_files() {
        let large = "0123456789abcdef".repeat(1 << 17);
        let edited = format!("{}F", &large[..large.len() - 1]);
        let own = own_after(&["data"], &[("data/edited", &large), ("data/touched", &large)], |top| {
            for (path, contents) in [("data/edited", &edited), ("data/touched", &large)] {
                let time = fsx::meta(&top.join(path)).unwrap().mtime;
                write(top, &[(path, contents)]);
                fsx::set_mtime(&top.join(path), time).unwrap();
            }
        });
        assert_eq!(own, ["data/edited"]);
    }

    #[test]
    fn a_directory_that_only_the_checkout_has_is_one_of_its_own_files() {
        let own = own_after(&["data"], &[("data/a", "")], |top| {
            // Files keep their times when their directory is moved.
            write(top, &[("elsewhere/deep/x", "")]);
            fs::rename(top.join("elsewhere"), top.join("data/moved")).unwrap();
        });
        assert_eq!(own, ["data/moved"]);
    }

    /// It is a copy for an earlier branch, and the main checkout may have changed since then.
    #[test]
    fn a_file_from_before_is_not_an_own_file_only_because_there_are_new_ones_around_it() {
        let named = ["elsewhere/in/old", "elsewhere/in/new", "elsewhere/new"];
        for ignored in [&named[..], &["elsewhere/in", "elsewhere/new"], &["elsewhere"]] {
            let own = own_after(ignored, &[("elsewhere/in/old", "")], |top| {
                write(top, &[("elsewhere/in/new", ""), ("elsewhere/new", ""), ("b.txt", "")]);
            });
            assert_eq!(own, ["elsewhere/in/new", "elsewhere/new"], "{ignored:?}");
        }
    }

    #[test]
    fn what_is_in_the_place_of_a_copy_is_compared_with_the_original() {
        let copies = [("data/in/same", "1"), ("data/in/edited", "1"), ("data/file", ""), ("data/one", "1")];
        let others = [("elsewhere/same", "1"), ("elsewhere/edited", "2"), ("elsewhere/new", "")];
        let more = [("elsewhere-2/x", ""), ("elsewhere-3", "2")];
        let own = own_after(&["data"], &[&copies[..], &others, &more].concat(), |top| {
            fs::rename(top.join("data/in"), top.join("replaced")).unwrap();
            fs::remove_file(top.join("data/file")).unwrap();
            for (from, to) in [("elsewhere", "in"), ("elsewhere-2", "file"), ("elsewhere-3", "one")] {
                fs::rename(top.join(from), top.join("data").join(to)).unwrap();
            }
        });
        assert_eq!(own, ["data/file", "data/in/edited", "data/in/new", "data/one"]);
    }

    #[test]
    fn files_written_during_the_preparation_and_moved_here_later_are_own_files() {
        let own = own_after(&["data"], &[("data/in/a", ""), ("other/b", ""), ("other-2", "")], |top| {
            fs::rename(top.join("data/in"), top.join("replaced")).unwrap();
            fs::rename(top.join("other"), top.join("data/in")).unwrap();
            fs::rename(top.join("other-2"), top.join("data/c")).unwrap();
        });
        assert_eq!(own, ["data/c", "data/in/b"]);
    }

    #[test]
    fn a_file_whose_contents_were_replaced_by_a_copy_is_an_own_file() {
        let own = own_after(&["data"], &[("data/a", "1"), ("elsewhere", "2")], |top| {
            fs::copy(top.join("elsewhere"), top.join("data/a")).unwrap();
        });
        assert_eq!(own, ["data/a"]);
    }

    #[test]
    fn moved_files_are_own_files_even_if_git_names_each_of_them() {
        let own = own_after(&["raw/a", "raw/b"], &[("raw/a", "1"), ("elsewhere/a", "2"), ("elsewhere/b", "")], |top| {
            fs::rename(top.join("raw"), top.join("replaced")).unwrap();
            fs::rename(top.join("elsewhere"), top.join("raw")).unwrap();
        });
        assert_eq!(own, ["raw/a", "raw/b"]);
    }

    #[test]
    fn common_names_mean_build_results_only_where_things_are_built() {
        let before = [("data/web/package.json", "{}"), ("storage/public/a", ""), ("data/web/dist/a", "")];
        let own = own_after(&["storage", "data", "out"], &before, |top| {
            write(top, &[("storage/public/a", "2"), ("data/web/dist/a", "2"), ("out/a", "")]);
        });
        assert_eq!(own, ["out", "storage/public/a"]);
    }

    #[test]
    fn a_directory_that_is_named_like_generated_code_is_an_own_file_unless_the_main_checkout_has_it() {
        let own = own_after(&["src/gen", "web/gen"], &[("src/gen/a.ts", "")], |top| {
            write(top, &[("src/gen/b.ts", ""), ("web/gen/a.ts", "")]);
        });
        assert_eq!(own, ["web/gen"]);
    }

    #[test]
    fn changes_on_the_shelf_of_an_editor_are_own_files_but_not_its_settings() {
        for before in [&[][..], &[(".idea/workspace.xml", "1")]] {
            let own = own_after(&[".idea"], before, |top| {
                write(top, &[(".idea/shelf/Changes/shelved.patch", ""), (".idea/workspace.xml", "2")]);
            });
            assert_eq!(own, [".idea/shelf"], "with {before:?} in the main checkout");
        }
    }

    #[test]
    fn notes_among_temporary_files_are_own_files() {
        // Git names them one by one if it has a file there itself, as in new projects of Rails.
        let named = ["tmp/cache", "tmp/pids", "tmp/a.lock", "tmp/plan.md", "logs/dev.log", "logs/run"];
        for ignored in [&["tmp", "logs"][..], &named] {
            let own = own_after(ignored, &[("tmp/cache/x", ""), ("tmp/pids/x", ""), ("tmp/a.lock", "")], |top| {
                write(top, &[("tmp/cache/y", ""), ("tmp/pids/x", "2"), ("tmp/a.lock", "2"), ("logs/dev.log", "")]);
                write(top, &[("tmp/plan.md", ""), ("logs/run/result.json", "")]);
            });
            assert_eq!(own, ["logs/run", "tmp/plan.md"], "{ignored:?}");
        }
        let own = own_after(&["tmp"], &[("elsewhere/plan.md", ""), ("elsewhere/a.lock", "")], |top| {
            fs::rename(top.join("elsewhere"), top.join("tmp")).unwrap();
        });
        assert_eq!(own, ["tmp/plan.md"]);
    }

    #[test]
    fn a_program_is_no_own_file_in_a_place_where_one_is_built() {
        let program = |version: &str| format!("\x7fELF{version}{}", "\0".repeat(20));
        let (old, new) = (program("1"), program("2"));
        let before = [("bin/shop", &*old), ("bin/deploy", "#!/bin/sh"), ("bin/notes", &*old), ("tmp/a", "")];
        let own = own_after(&["bin", "tmp"], &before, |top| {
            write(top, &[("bin/shop", &*new), ("bin/deploy", &*new), ("bin/notes", "NOTES"), ("bin/other", &*new)]);
            write(top, &[("tmp/main", &*new)]);
        });
        assert_eq!(own, ["bin/deploy", "bin/notes", "bin/other"]);
    }

    #[test]
    fn a_database_is_kept_together_with_its_log() {
        let own = own_after(&["dev.db", "dev.db-wal", "other.db"], &[("dev.db", ""), ("other.db", "")], |top| {
            write(top, &[("dev.db-wal", "")]);
        });
        assert_eq!(own, ["dev.db", "dev.db-wal"]);
        // Git has the database itself.
        let own = own_after(&["dev.db-wal"], &[("dev.db", "")], |top| write(top, &[("dev.db-wal", "")]));
        assert_eq!(own, ["dev.db-wal"]);
    }

    #[test]
    fn a_clone_of_another_repository_is_kept_as_a_whole() {
        let clones = ["libs/x", "libs/y", "libs/in/same", "libs/in/z", "elsewhere/same"];
        let before = clones.map(|dir| [format!("{dir}/.git/HEAD"), format!("{dir}/a")]);
        let mut before: Vec<(&str, &str)> = before.iter().flatten().map(|path| (path.as_str(), "")).collect();
        before.extend([("elsewhere/z/.git/HEAD", ""), ("elsewhere/z/a", "2")]);
        let own = own_after(&["libs"], &before, |top| {
            write(top, &[("libs/x/dist/a", "")]);
            fs::rename(top.join("libs/in"), top.join("replaced")).unwrap();
            fs::rename(top.join("elsewhere"), top.join("libs/in")).unwrap();
        });
        assert_eq!(own, ["libs/in/z", "libs/x"]);
    }

    #[test]
    fn a_clone_among_packages_is_an_own_file_only_with_changes_or_commits_that_no_remote_has() {
        let origin = repo(&[("a.txt", "one")]);
        let commit_there = git::commit_of(origin.path(), "HEAD").unwrap();
        // Some projects have releases that are on no branch.
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let release = [&identity[..], &["commit-tree", "-m", "release", "HEAD^{tree}"]].concat();
        run(origin.path(), &["tag", "v1", run(origin.path(), &release).unwrap().trim()]).unwrap();
        let manifests = [("mix.exs", ""), ("composer.json", ""), (".venv/pyvenv.cfg", ""), ("vendor/autoload.php", "")];
        let clones =
            ["deps/damaged/.git/HEAD", "vendor/a/damaged/.git/HEAD", "elsewhere/.git/HEAD"].map(|path| (path, ""));
        let before = [&manifests[..], &clones].concat();
        let work = |top: &Path| {
            let clone = |place: &str| {
                let place = top.join(place);
                run(origin.path(), &["clone", "-q", ".", &place.to_string_lossy()]).unwrap();
                place
            };
            // Git cannot say anything about these.
            write(top, &[("deps/damaged/a.txt", "")]);
            fs::rename(top.join("elsewhere"), top.join("vendor/a/moved")).unwrap();
            clone("deps/clean");
            write(&clone("deps/edited"), &[("a.txt", "two")]);
            write(&clone("vendor/a/new"), &[("price_gen.php", "")]);
            write(
                &clone("vendor/a/used"),
                &[("used.egg-info/PKG-INFO", ""), ("__pycache__/a.pyc", ""), (".fetch", "")],
            );
            let committed = clone(".venv/src/committed");
            write(&committed, &[("a.txt", "two")]);
            commit(&committed, "an idea");
            let stashed = clone(".venv/src/stashed");
            write(&stashed, &[("a.txt", "two")]);
            run(&stashed, &[&identity[..], &["stash", "-q"]].concat()).unwrap();
            // Mix brings only the commit that it needs, and no branch.
            let single = top.join("deps/single");
            fs::create_dir_all(&single).unwrap();
            run(&single, &["init", "-q"]).unwrap();
            run(&single, &["fetch", "-q", &origin.path().to_string_lossy(), &commit_there]).unwrap();
            run(&single, &["checkout", "-q", &commit_there]).unwrap();
        };
        let alone =
            ["deps/clean", "deps/damaged", "deps/edited", "deps/single", "vendor/a", "vendor/autoload.php", ".venv"];
        let of_python = [".venv/src/committed", ".venv/src/stashed"];
        let expected = [&of_python[..], &["deps/damaged", "deps/edited", "vendor/a/moved", "vendor/a/new"]].concat();
        for ignored in [&["deps", "vendor", ".venv"][..], &alone] {
            assert_eq!(own_after(ignored, &before, work), expected, "{ignored:?}");
        }
    }

    /// Git also says what is new in it.
    #[test]
    fn a_submodule_among_packages_is_not_an_own_file() {
        let before = [("mix.exs", ""), ("deps/a/mix.exs", "")];
        let own = own_after(&["deps/a"], &before, |top| {
            let submodule = top.join("deps/b");
            fs::create_dir_all(&submodule).unwrap();
            run(&submodule, &["init", "-q"]).unwrap();
            write(&submodule, &[("a.txt", "")]);
        });
        assert_eq!(own, [""; 0]);
    }

    /// What a checkout has at the paths `named` and the main checkout does not, with forward slashes. `work` gets the tops
    /// of both.
    fn unlike(named: &[&str], work: impl FnOnce(&Path, &Path)) -> Vec<String> {
        let (main, slot) = (repo(&[("a.txt", "")]), tempfile::tempdir().unwrap());
        let (main, top) = (Repo::find(main.path()).unwrap(), slot.path());
        work(&main.main, top);
        let named: Vec<PathBuf> = named.iter().map(PathBuf::from).collect();
        let found = unlike_main(&main, top, &named);
        found.iter().map(|path| String::from_utf8(to_git(path)).unwrap()).collect()
    }

    #[test]
    fn whoever_changes_a_file_can_give_it_the_time_of_the_original() {
        let found = unlike(&["same", "key"], |main, top| {
            write(main, &[("same", "one"), ("key", "one")]);
            write(top, &[("same", "one"), ("key", "two")]);
            [main, top].iter().for_each(|dir| fsx::set_mtime(&dir.join("key"), 1_000_000_000).unwrap());
        });
        assert_eq!(found, ["key"]);
    }

    #[test]
    fn what_tools_can_make_again_is_not_somebodys_work() {
        let found = unlike(&[".idea", "node_modules", "a.pyc"], |_, top| {
            write(top, &[(".idea/shelf/a.patch", ""), (".idea/a.xml", ""), ("node_modules/a/a.js", ""), ("a.pyc", "")]);
        });
        assert_eq!(found, [".idea/shelf"]);
    }

    #[test]
    fn a_link_to_the_original_is_a_copy() {
        let found = unlike(&["data"], |main, top| {
            write(main, &[("data/models/base", "")]);
            write(top, &[("data/own", "")]);
            fsx::make_dir_link(&main.join("data/models"), &top.join("data/models")).unwrap();
        });
        assert_eq!(found, ["data/own"]);
    }

    #[test]
    fn what_is_behind_a_link_belongs_to_somebody_else() {
        let found = unlike(&["data/x"], |main, top| {
            write(main, &[("elsewhere/x", "")]);
            fsx::make_dir_link(&main.join("elsewhere"), &top.join("data")).unwrap();
        });
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_clone_with_other_packages_is_a_copy() {
        let found = unlike(&["libs"], |main, top| {
            let clones = [("libs/x/.git/HEAD", ""), ("libs/x/node_modules/a", ""), ("libs/y/.git/HEAD", "")];
            [main, top].iter().for_each(|top| write(top, &clones));
            write(top, &[("libs/x/node_modules/a", "patched"), ("libs/y/.git/own", "")]);
        });
        assert_eq!(found, ["libs/y"]);
    }

    #[test]
    fn move_aside_moves_everything_or_nothing() {
        let (slot, kept) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        write(slot.path(), &[("a/b", ""), ("c", "")]);
        let moved = |paths: &[&str]| {
            let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
            let result = move_aside(slot.path(), &paths, &kept.path().join("x"));
            (result.is_ok(), fsx::exists(&kept.path().join("x")), fsx::exists(&slot.path().join("a/b")))
        };
        assert_eq!(moved(&["a/b", "missing", "c"]), (false, false, true));
        assert_eq!(moved(&["a/b", "c"]), (true, true, false));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn move_aside_does_the_same_on_another_volume() {
        use std::os::unix::fs::PermissionsExt;
        let (slot, kept) = (tempfile::tempdir().unwrap(), tempfile::tempdir_in("/dev/shm").unwrap());
        assert_ne!(fsx::device(slot.path()), fsx::device(kept.path()), "this test needs two volumes");
        let set_mode = |path: &str, mode| {
            fs::set_permissions(slot.path().join(path), fs::Permissions::from_mode(mode)).unwrap();
        };
        write(slot.path(), &[("data/a/b", "1"), ("read-only/c", "2"), ("closed", "3")]);
        fs::hard_link(slot.path().join("closed"), slot.path().join("second-name")).unwrap();
        set_mode("read-only", 0o555);
        set_mode("closed", 0o000);
        let (paths, to) = (["data", "read-only/c", "closed", "second-name"].map(PathBuf::from), kept.path().join("x"));
        let are_there = |top: &Path| paths.iter().filter(|path| fsx::exists(&top.join(path))).count();
        assert!(move_aside(slot.path(), &paths, &to).is_err());
        assert_eq!((are_there(slot.path()), fsx::exists(&to)), (4, false));
        set_mode("closed", 0o600);
        move_aside(slot.path(), &paths, &to).unwrap();
        assert_eq!((are_there(slot.path()), are_there(&to), fsx::list(&to).unwrap().len()), (0, 4, 4));
        assert_eq!(fs::read_to_string(to.join("data/a/b")).unwrap(), "1");
    }
}
