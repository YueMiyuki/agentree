//! Gives a checkout its own submodules.
//!
//! A submodule's directory contains a file `.git` that names its git directory. In a copy of the main
//! checkout it still names the main checkout's, so that git commands in the copy would change the
//! original. Git's own way for a new worktree is to download every submodule again. We copy the git
//! directories instead, to the place where git expects them.

use crate::fsx::{self, Kind, Replicate};
use crate::git::{self, Head, Repo, git_dir, run};
use crate::index::{self, Index};
use crate::lock::Lock;
use crate::path::{canonical, file_name, from_git, way};
use crate::policy::is_draft;
use crate::shell::quoted;
use crate::visitors::has_git;
use crate::{par, work};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const SUBMODULE: u32 = 0o160_000;

/// Paths of the submodules that an index lists.
pub fn listed(index: &Index) -> Vec<PathBuf> {
    wanted(index).map(|(path, _)| path).collect()
}

/// The submodules that an index lists, and the commits that they are to be at.
fn wanted(index: &Index) -> impl Iterator<Item = (PathBuf, String)> {
    let entries = index.entries().iter().filter(|entry| index.mode(entry) == SUBMODULE);
    entries.map(|entry| {
        let commit = index.oid(entry).iter().map(|byte| format!("{byte:02x}")).collect();
        (from_git(index.path(entry)), commit)
    })
}

/// Whether a submodule has its files in the checkout `top` itself. Some people replace the directory by a link to a
/// clone of their own, in which we must not change anything.
pub fn is_in_place(top: &Path, submodule: &Path) -> bool {
    let link = submodule.join(".git");
    fsx::is_within(top, &link) && fsx::exists(&top.join(link))
}

/// Whether the repository of a submodule is not in the directory where git keeps those that it has brought to the checkout
/// `top`. Then somebody else has brought it, and may have written its settings as well. They name programs that git runs.
pub fn is_foreign(top: &Path, submodule: &Path) -> bool {
    let place = top.join(submodule);
    let is_from_git = || -> Result<bool> {
        let modules = git_dir(top)?.join("modules");
        Ok(git_dir(&place)?.ancestors().any(|dir| fsx::is_same(dir, &modules)))
    };
    fsx::exists(&place.join(".git")) && !is_from_git().unwrap_or(false)
}

/// Whether there are files in the place of a submodule that is not there, apart from those that are `ours`. Git says
/// nothing about them.
pub fn is_occupied(top: &Path, submodule: &Path, is_ours: impl Fn(&Path) -> bool + Sync) -> bool {
    let (own, is_occupied) = (submodule.join(".git"), AtomicBool::new(false));
    if fsx::is_within(top, &own) {
        fsx::walk(&top.join(submodule), |file, item| {
            let path = file.strip_prefix(top).unwrap_or(file);
            if item.meta.kind != Kind::Dir && path != own && !is_ours(path) {
                is_occupied.store(true, Ordering::Relaxed);
            }
            true
        });
    }
    is_occupied.into_inner()
}

/// The index of a checkout, with the files of submodules in the place of the submodules.
pub fn files_of(repo: &Repo, top: &Path) -> Result<Index> {
    Ok(with_files(repo, top, repo.index_of(top)?))
}

/// The index that a checkout would have if `commit` were checked out there, with the files of submodules as that wants them.
pub fn files_for(repo: &Repo, top: &Path, commit: &str) -> Result<Index> {
    let read = |submodule: &Path, commit: &str| repo.index_for(submodule, commit);
    Ok(fill(top, read(top, commit)?, (repo.runs_code)(top), &read))
}

/// Puts the files of submodules into the index of a checkout.
pub fn with_files(repo: &Repo, top: &Path, index: Index) -> Index {
    fill(top, index, (repo.runs_code)(top), &|submodule, _| repo.index_of(submodule))
}

/// Puts the files of submodules into an index. `read` returns the index of the submodule at a path, for a commit. We ask
/// git about everything that is in the result. So [foreign](is_foreign) submodules are left out, unless it is all right
/// that this [runs code](Repo::runs_code) of the project.
fn fill(top: &Path, index: Index, runs_code: bool, read: &dyn Fn(&Path, &str) -> Result<Index>) -> Index {
    let is_right = |path: &Path| is_in_place(top, path) && (runs_code || !is_foreign(top, path));
    let found = wanted(&index).filter(|(path, _)| is_right(path)).filter_map(|(path, commit)| {
        let place = top.join(&path);
        let index = read(&place, &commit).ok()?;
        Some((path, fill(&place, index, runs_code, read)))
    });
    let found = found.collect();
    index.with_submodules(found)
}

/// A checkout or submodule and its git directory. If a submodule is not there, these are the places where it would be.
struct Tree {
    top: PathBuf,
    git_dir: PathBuf,
}

impl Tree {
    fn of(top: &Path) -> Result<Self> {
        Ok(Self { top: top.to_path_buf(), git_dir: git_dir(top)? })
    }

    /// The submodule at `path`. Git keeps it under `name`, which is the path at which it was added.
    fn submodule(&self, path: &Path, name: &Path) -> Self {
        Self { top: self.top.join(path), git_dir: self.git_dir.join("modules").join(name) }
    }

    /// Like [`Self::submodule`], for the main checkout, whose index may have one at this `path` or not. Whoever has first
    /// made a repository there, and then a submodule from it, has the git directory in the submodule.
    fn original(&self, path: &Path, name: &Path, is_listed: bool) -> Self {
        let mut found = self.submodule(path, name);
        let own = found.top.join(".git");
        if !is_listed {
            // An earlier branch has left the files there, or they are something else. We look only at the repository.
            found.top.clone_from(&found.git_dir);
        } else if is_in_place(&self.top, path) && own.is_dir() {
            found.git_dir = own;
        }
        found
    }

    fn is_connected(&self) -> bool {
        git_dir(&self.top).is_ok_and(|dir| fsx::is_same(&dir, &self.git_dir))
    }

    /// Whether git has checked something out here. It writes the index when all files are there.
    fn has_files(&self) -> bool {
        self.is_connected() && fsx::exists(&self.git_dir.join("index"))
    }

    /// Removes the files. Git wants an empty directory where a submodule is not there.
    fn clear(&self, repo: &Repo) -> Result<()> {
        if fsx::children(&self.top).is_empty() {
            return Ok(());
        }
        throw_away_whole(repo, &self.top)?;
        fsx::ensure_dir(&self.top).with_context(|| format!("cannot create {}", self.top.display()))
    }

    /// Removes everything, so that git begins again.
    fn forget(&self, repo: &Repo) -> Result<()> {
        self.clear(repo)?;
        throw_away_whole(repo, &self.git_dir)
    }
}

/// Like [`Repo::throw_away`], for a directory that must not be there in part: the rest would look like somebody's work.
/// Windows does not rename one in which any program has a file open, and what is open cannot be deleted either.
fn throw_away_whole(repo: &Repo, dir: &Path) -> Result<()> {
    match repo.put_into_trash(dir) {
        Err(_) if !fsx::exists(dir) => Ok(()),
        Err(error) if error.kind() == ErrorKind::CrossesDevices => fsx::remove(dir),
        moved => moved.with_context(|| format!("cannot delete {}", dir.display())),
    }
}

fn is_repository(git_dir: &Path) -> bool {
    ["HEAD", "objects"].iter().all(|name| fsx::exists(&git_dir.join(name)))
}

/// Repositories below `top` in which another one would be, as that of `libs/a` in that of `libs`. Git refuses to work with
/// it there.
fn around<'a>(git_dir: &'a Path, top: &'a Path) -> impl Iterator<Item = &'a Path> {
    git_dir.ancestors().skip(1).take_while(move |dir| *dir != top).filter(|dir| is_repository(dir))
}

/// The names of the submodules of a checkout by their paths.
fn names(top: &Path) -> HashMap<PathBuf, PathBuf> {
    let args = ["config", "--file", ".gitmodules", "-z", "--get-regexp", r"^submodule\..*\.path$"];
    let listed = git::run_bytes(top, &args).unwrap_or_default();
    let entries = listed.split(|b| *b == 0).filter_map(|entry| {
        let at = entry.iter().position(|b| *b == b'\n')?;
        let name = entry[..at].strip_prefix(b"submodule.")?.strip_suffix(b".path")?;
        Some((from_git(&entry[at + 1..]), from_git(name)))
    });
    // A branch must not lead us out of the directory in which names stand for repositories.
    let is_safe = |name: &Path| name.components().all(|part| matches!(part, Component::Normal(_)));
    entries.filter(|(_, name)| is_safe(name)).collect()
}

/// Gives a checkout the submodules of its branch, at the commits that the branch wants. What the main checkout has is
/// copied, except for what `how` leaves out. The rest is downloaded, and `notes` say why if that should not be necessary.
///
/// If the checkout is not `ours`, somebody may have worked in it, so submodules that are there already stay as they
/// are. One that is not complete gets what is missing, unless git may still be at work on it.
pub fn bring(repo: &Repo, top: &Path, how: &Replicate, ours: bool, notes: &mut Vec<String>) -> Result<()> {
    Supply { repo, top, how, ours, notes }.bring_all(&Tree::of(&repo.main)?, &Tree::of(top)?)
}

struct Supply<'a> {
    repo: &'a Repo,
    top: &'a Path,
    how: &'a Replicate,
    ours: bool,
    notes: &'a mut Vec<String>,
}

impl Supply<'_> {
    fn bring_all(&mut self, main: &Tree, here: &Tree) -> Result<()> {
        let index = self.repo.index_of(&here.top)?;
        // What is behind a link belongs to somebody else.
        let is_within = |(path, _): &(PathBuf, String)| fsx::is_within(&here.top, &path.join(".git"));
        let submodules: Vec<_> = wanted(&index).filter(is_within).collect();
        if submodules.is_empty() {
            return Ok(());
        }
        let known = self.repo.index_of(&main.top).map(|index| listed(&index)).unwrap_or_default();
        let names = names(&here.top);
        let runs_code = (self.repo.runs_code)(self.top);
        let may_touch = |top: &Path, path: &Path| runs_code || !is_foreign(top, path);
        let mut outcome = Ok(());
        for (path, commit) in submodules {
            // If the checkout is ours, the right one replaces it.
            if !self.ours && !may_touch(&here.top, &path) {
                continue;
            }
            let (name, is_known) = (names.get(&path), known.contains(&path) && may_touch(&main.top, &path));
            let place = name.unwrap_or(&path);
            let (from, to) = (main.original(&path, place, is_known), here.submodule(&path, place));
            if self.ours && !to.has_files() {
                // Whatever is there was made for another branch, or still belongs to the main checkout.
                to.forget(self.repo)?;
                around(&to.git_dir, &here.git_dir).try_for_each(fsx::remove)?;
            }
            // Some submodules are of use to few people. Whoever has left one out does not want to download it now.
            let is_left_out = is_known && !fsx::exists(&from.top.join(".git"));
            // Git cannot tell where to download this one.
            let is_unknown = name.is_none() && !is_repository(&from.git_dir);
            if (is_left_out || is_unknown) && !is_in_place(&here.top, &path) {
                continue;
            }
            let brought = self.bring_one(&from, &to, &commit).and_then(|is_there| {
                if is_there {
                    return Ok(());
                }
                self.download(&here.top, &path).or_else(|error| {
                    // If nobody has pushed the commit, git has got everything but that.
                    if self.switch(&from, &to, &commit, self.ours)? { Ok(()) } else { Err(error) }
                })
            });
            if brought.is_err() && self.ours {
                // Files of another commit would look like a change.
                to.clear(self.repo)?;
            }
            // One that fails does not keep the others from coming.
            outcome = outcome.and(brought);
            if is_in_place(&here.top, &path) {
                outcome = outcome.and(Tree::of(&to.top).and_then(|to| self.bring_all(&from, &to)));
            }
        }
        outcome
    }

    /// Brings a submodule to a commit without a download. Returns false if that is not possible.
    fn bring_one(&mut self, from: &Tree, to: &Tree, commit: &str) -> Result<bool> {
        let files = fsx::children(&to.top);
        let has_link = fsx::exists(&to.top.join(".git"));
        // Git would overwrite what somebody has put there.
        ensure!(files.is_empty() || has_link, "there are files in the place of {}", to.top.display());
        let mut is_ours = self.ours;
        if files.is_empty() && fsx::children(&to.git_dir).is_empty() && is_repository(&from.git_dir) {
            match self.copy(from, to) {
                Ok(()) => is_ours = true,
                Err(error) => {
                    let path = from.top.strip_prefix(&self.repo.main).unwrap_or(&from.top);
                    self.notes.push(format!(
                        "cannot copy {}: {}; git downloads it",
                        path.display(),
                        error.root_cause()
                    ));
                    // In any other checkout, somebody may just have begun there.
                    if self.ours {
                        to.forget(self.repo)?;
                    }
                }
            }
        }
        if !is_ours && (has_link || fsx::exists(&to.git_dir)) {
            if git_dir(&to.top).is_ok_and(|dir| fsx::exists(&dir.join("index"))) {
                return Ok(true);
            }
            // Somebody may be downloading it. If that fails, git deletes everything that is there by then.
            ensure!(!has_git(self.top), "{} is not complete, and git may still be at work on it", to.top.display());
        }
        let is_there = self.switch(from, to, commit, is_ours)?;
        if !is_there && files.len() == 1 && to.is_connected() && !has_commit(&to.git_dir, "HEAD") {
            // A download was interrupted. Git goes on with it only if no link leads to the repository.
            fsx::remove(&to.top.join(".git"))?;
        }
        Ok(is_there)
    }

    /// Checks out a commit in a submodule that is there. Returns false if neither its repository nor that of another
    /// checkout has it. Unless the submodule `is_ours`, nothing that is there changes.
    fn switch(&self, from: &Tree, to: &Tree, commit: &str, is_ours: bool) -> Result<bool> {
        if !to.is_connected() {
            return Ok(false);
        }
        if is_ours {
            remove_locks(&to.git_dir);
        }
        if to.has_files() && matches!(git::head(&to.git_dir), Ok(Head::Detached(head)) if head == commit) {
            return Ok(true);
        }
        let gives = |dir: &PathBuf| {
            // That one may have only a part of the history.
            let bring = || fetch(dir, &to.git_dir, true, &["--update-shallow", commit]);
            has_commit(dir, commit) && share_lfs(dir, &to.git_dir).and_then(|()| bring()).is_ok()
        };
        if !has_commit(&to.git_dir, commit) && !self.repositories(from, to).iter().any(gives) {
            return Ok(false);
        }
        if is_ours {
            // Nobody needs what is there: it was made for another branch.
            run(&to.top, &["checkout", "--quiet", "--force", "--detach", commit])?;
        } else {
            // Git was interrupted while it wrote the files, and somebody may have worked with those that he has found.
            git::check_out_missing(&to.top, commit, work::is_left_over)?;
        }
        Ok(true)
    }

    /// The repositories of a submodule in the main checkout and in all others. One of them may have a commit that nobody
    /// has pushed yet.
    fn repositories(&self, from: &Tree, to: &Tree) -> Vec<PathBuf> {
        let worktrees = self.repo.common.join("worktrees");
        let own = to.git_dir.strip_prefix(&worktrees).unwrap_or(&to.git_dir);
        let place: PathBuf = own.components().skip(1).collect();
        let others = fsx::children(&worktrees).into_iter().map(|entry| entry.join(&place));
        [from.git_dir.clone()].into_iter().chain(others).collect()
    }

    /// Copies a submodule, without anything that is not committed.
    fn copy(&self, from: &Tree, to: &Tree) -> Result<()> {
        // In a checkout that is not ours, only the missing index tells later that we were interrupted. So git writes the
        // files.
        let index = self.repo.index_of(&from.top).ok().filter(|_| self.ours && from.has_files());
        // Git could not go on with it.
        ensure!(index.is_some() || has_commit(&from.git_dir, "HEAD"), "its download was interrupted");
        // Git does not make it outside of the part that is checked out.
        fs::create_dir_all(&to.top).with_context(|| format!("cannot create {}", to.top.display()))?;
        copy_git_dir(&from.git_dir, &to.git_dir, self.how.clones, None)?;
        let Some(mut index) = index else { return connect(&to.top, &to.git_dir) };
        let mut skip = self.how.skip.clone();
        skip.insert(from.top.join(".git"));
        skip.extend(listed(&index).iter().map(|path| from.top.join(path)));
        let (reroot, missed) = (self.how.reroot.clone(), Arc::clone(&self.how.missed));
        let how = Replicate { skip, reroot, missed, clones: self.how.clones, ..Replicate::default() };
        fsx::remove(&to.top)?;
        fsx::replicate(&from.top, &to.top, &how)?;
        index.reveal(false);
        index::describe_clone(&mut index, &from.top, &to.top);
        fsx::write_atomic(&to.git_dir.join("index"), &index.to_bytes()?)?;
        connect(&to.top, &to.git_dir)?;
        run(&to.top, &["reset", "--quiet", "--hard"])?;
        run(&to.top, &["clean", "--quiet", "-ffd"]).map(drop)
    }

    /// Lets git bring a submodule to the commit that the branch wants.
    fn download(&self, top: &Path, path: &Path) -> Result<()> {
        let submodule = |args: &[&str]| {
            let args = ["submodule", "--quiet"].iter().chain(args).chain(&["--"]).map(OsStr::new);
            run(top, &args.chain([path.as_os_str()]).collect::<Vec<_>>()).map(drop)
        };
        {
            // Git writes to the settings of the repository, and fails if somebody else does so at the same moment.
            let _turn = turn(self.repo)?;
            submodule(&["init"])?;
        }
        let mut args = vec!["update"];
        if self.ours {
            args.push("--force");
        }
        if is_in_place(top, path) {
            // The settings may say that git merges the commit into the one that is checked out.
            args.push("--checkout");
        }
        submodule(&args)
    }
}

/// Waits until no other checkout changes what all have in common: the settings of the repository, and the submodules of
/// the main checkout.
pub fn turn(repo: &Repo) -> Result<Lock> {
    Lock::take(&repo.state_dir().join("submodules.lock"))
}

fn has_commit(git_dir: &Path, commit: &str) -> bool {
    git::ask_at(git_dir, &["cat-file", "-e", &format!("{commit}^{{commit}}")], "").is_ok()
}

/// Fetches from the repository of the same submodule in another checkout. `wanted` can begin with more options for git. If
/// that one was cloned without all objects, git `may_download` those that are needed.
fn fetch(from: &Path, to: &Path, may_download: bool, wanted: &[&str]) -> Result<()> {
    let from = from.to_string_lossy();
    // Any commit can be asked for in version 2. Users may have forbidden files as the source of downloads.
    let settings = ["-c", "protocol.version=2", "-c", "protocol.file.allow=always"];
    // The settings of the other repository may name a directory that is not there.
    let program =
        format!("--upload-pack=GIT_WORK_TREE=. GIT_NO_LAZY_FETCH={} git-upload-pack", u8::from(!may_download));
    let options = ["fetch", "--quiet", "--no-tags", "--no-recurse-submodules", &program, &from];
    git::run_at(to, &[&settings[..], &options, wanted].concat()).map(drop)
}

/// Gives a repository the files of Git LFS that only another one has. They do not come with a commit that is fetched, and
/// their names are their contents.
fn share_lfs(from: &Path, to: &Path) -> Result<()> {
    let [from, to] = [from, to].map(|git_dir| git_dir.join("lfs/objects"));
    if !fsx::exists(&from) {
        return Ok(());
    }
    let how = Replicate { is_exact: true, ..Replicate::default() };
    link_files(&from, &to, &how)?;
    how.ensure_complete()
}

/// Copies the git directory of a submodule to a place where there is none, without its stash and without those of the
/// submodules in it. Fails if git would miss anything. If there are `settings` for the copy, it gets nothing else that is
/// not a part of the repository itself.
fn copy_git_dir(from: &Path, to: &Path, clones: bool, settings: Option<&str>) -> Result<()> {
    // Git must not find a part of it. If somebody makes a repository there in the meantime, that one stays.
    let draft = to.with_file_name(format!("{}{}", fsx::PART, file_name(to)));
    let copied = fill_draft(from, &draft, clones, settings);
    let context = || format!("cannot make {}", to.display());
    let copied = copied.and_then(|()| fsx::rename(&draft, to).with_context(context));
    copied.inspect_err(|_| drop(fsx::remove(&draft)))
}

fn fill_draft(from: &Path, to: &Path, clones: bool, settings: Option<&str>) -> Result<()> {
    // Objects never change, so where copying means writing all bytes again they get a second name.
    let objects: &[&str] = if clones { &[] } else { &["objects", "lfs/objects"] };
    // The logs lead to commits that somebody has given up there. See [`keep_commits`].
    let own = ["HEAD", "agentree", "index", "logs", "modules", "worktrees"];
    let unfinished = work::UNFINISHED.map(|(name, _)| name);
    let mut skip: BTreeSet<_> = own.iter().chain(&unfinished).chain(objects).map(|name| from.join(name)).collect();
    if settings.is_some() {
        let is_needed = |name: &OsStr| ["packed-refs", "refs", "reftable", "shallow"].iter().any(|part| name == *part);
        let others = fsx::list(from)?.into_iter().filter(|item| !is_needed(&item.name));
        skip.extend(others.map(|item| from.join(item.name)));
    }
    let how = Replicate { skip, clones, is_exact: true, ..Replicate::default() };
    fsx::remove(to)?;
    let parent = to.parent().unwrap_or(to);
    fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    fsx::replicate(from, to, &how)?;
    for name in objects.iter().filter(|name| fsx::exists(&from.join(name))) {
        link_files(&from.join(name), &to.join(name), &how)?;
    }
    // Git can do without hooks.
    par::lock(&how.missed).retain(|path, _| !path.starts_with(from.join("hooks")) && !is_lock(path));
    how.ensure_complete()?;
    remove_locks(to);
    match settings {
        Some(settings) => fsx::write_atomic(&to.join("config"), settings.as_bytes())?,
        None => set_worktree(to, None)?,
    }
    // Not earlier, because this makes it a repository.
    let head = fs::read(from.join("HEAD")).with_context(|| format!("cannot read {}", from.display()))?;
    fsx::write_atomic(&to.join("HEAD"), &head)?;
    git::run_at(to, &["update-ref", "-d", "refs/stash"]).map(drop)
}

/// The settings of a repository that git itself writes when it downloads a submodule, as the text of a file. All others
/// can name programs, which git would run for whoever uses a copy, and somebody may have written them in a sandbox.
fn plain_settings(git_dir: &Path) -> Result<String> {
    // Extensions say how to read the repository.
    let plain = concat!(
        r"^(extensions\..*|branch\..*\.(merge|remote)|remote\..*\.(fetch|partialclonefilter|promisor|url)|",
        r"core\.(bare|filemode|ignorecase|logallrefupdates|precomposeunicode|repositoryformatversion|symlinks))$"
    );
    let listed = git::ask_at(git_dir, &["config", "--file", "config", "-z", "--get-regexp", plain], "")?;
    let quoted = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    let line = |setting: &str| {
        let (key, value) = setting.split_once('\n')?;
        let (section, name) = key.rsplit_once('.')?;
        let section = match section.split_once('.') {
            Some((section, own)) => format!("{section} \"{}\"", quoted(own)),
            None => section.to_owned(),
        };
        Some(format!("[{section}]\n\t{name} = \"{}\"\n", quoted(value)))
    };
    Ok(listed.split('\0').filter_map(line).collect())
}

/// Whether a file in a git directory only keeps others from changing something. No reference can have such a name.
fn is_lock(path: &Path) -> bool {
    path.extension().is_some_and(|end| end == "lock")
}

/// Removes the locks of a git that was killed, or that works in the original of a copy.
fn remove_locks(git_dir: &Path) {
    fsx::walk(git_dir, |path, item| {
        if item.meta.kind == Kind::File && is_lock(path) {
            // If it stays, git says so.
            let _ = fsx::remove(path);
        }
        item.name != "objects"
    });
}

/// Gives the files of a directory a second name in another one, or copies them where that is not possible. What is there
/// already stays.
fn link_files(from: &Path, to: &Path, how: &Replicate) -> Result<()> {
    fs::create_dir_all(to).with_context(|| format!("cannot create {}", to.display()))?;
    for item in fsx::list(from).with_context(|| format!("cannot read {}", from.display()))? {
        let (source, target) = (from.join(&item.name), to.join(&item.name));
        match item.meta.kind {
            Kind::Dir => link_files(&source, &target, how)?,
            _ if fsx::exists(&target) => {}
            Kind::File if fs::hard_link(&source, &target).is_ok() => {}
            _ => fsx::replicate(&source, &target, how)?,
        }
    }
    Ok(())
}

/// Whether somebody has put changes away in a submodule. Unlike checkouts, every submodule has a stash of its own.
pub fn has_stash(git_dir: &Path) -> bool {
    git::run_at(git_dir, &["rev-parse", "--quiet", "--verify", "refs/stash"]).is_ok()
}

/// Makes a submodule and its git directory refer to each other, by relative paths as git does it.
fn connect(top: &Path, git_dir: &Path) -> Result<()> {
    set_worktree(git_dir, Some(&way(&canonical(git_dir)?, &canonical(top)?)))?;
    let own = fsx::meta(top).with_context(|| format!("cannot read {}", top.display()))?;
    git::lead(top, git_dir)?;
    // Best effort: if anything in it is newer than before, Cargo builds a library of another language again.
    let _ = [&top.join(".git"), top].map(|path| fsx::set_mtime(path, own.mtime));
    Ok(())
}

/// Tells a git directory where the files are. Not done by `git config`, which refuses to work as long as the old value
/// names a missing directory.
fn set_worktree(git_dir: &Path, top: Option<&Path>) -> Result<()> {
    // Where a submodule has settings for single worktrees, those in the second file count.
    for path in ["config", "config.worktree"].map(|name| git_dir.join(name)) {
        if fsx::exists(&path) {
            let old = fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
            fsx::write_atomic(&path, with_worktree(&old, top).as_bytes())?;
        }
    }
    Ok(())
}

/// The text of a configuration file with another value for `core.worktree`, or with none.
fn with_worktree(config: &str, top: Option<&Path>) -> String {
    let is_setting =
        |line: &&str| line.split_once('=').is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("worktree"));
    let mut lines: Vec<&str> = config.lines().filter(|line| !is_setting(line)).collect();
    // Otherwise, an empty section would stay there each time.
    lines.pop_if(|line| *line == "[core]");
    let mut out: String = lines.into_iter().flat_map(|line| [line, "\n"]).collect();
    if let Some(top) = top {
        let value = top.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
        out.push_str(&format!("[core]\n\tworktree = \"{value}\"\n"));
    }
    out
}

/// The submodules in whose git directories anything was changed after `time`, in nanoseconds since 1970. Branches,
/// settings and hooks that somebody has made there are not for the next branch, which gets a new copy. Neither are marks
/// that keep git from looking at files: it would not show what the branch changes in them.
pub fn changed(repo: &Repo, top: &Path, time: i128) -> Result<Vec<PathBuf>> {
    // What the settings in a submodule say does not count.
    let repo = &Repo { runs_code: |_| false, ..repo.clone() };
    let mut found = Vec::new();
    let is_ours = |path: &PathBuf| is_in_place(top, path) && !is_foreign(top, path);
    for path in listed(&repo.index_of(top)?).into_iter().filter(is_ours) {
        let submodule = Tree::of(&top.join(&path))?;
        // Without an index, git was interrupted there.
        let sees_all = files_of(repo, &submodule.top)
            .is_ok_and(|index| !index.entries().iter().any(|entry| index.is_hidden(entry)));
        // Git may write the index when somebody only asks it for changes.
        let has_changed = || fsx::has_changed(&submodule.git_dir, time, true, &|name| name == "index");
        if !sees_all || has_changed() {
            found.push(path);
        }
    }
    Ok(found)
}

/// Removes submodules from a checkout, so that git begins again.
pub fn forget(repo: &Repo, top: &Path, submodules: &[PathBuf]) -> Result<()> {
    submodules.iter().try_for_each(|path| Tree::of(&top.join(path))?.forget(repo))
}

/// Repairs the references between submodules and their git directories after a checkout was moved.
pub fn reconnect(repo: &Repo, top: &Path) -> Result<()> {
    let modules = git_dir(top)?.join("modules");
    let index = repo.index_of(top).ok().filter(|_| fsx::exists(&modules));
    for path in index.iter().flat_map(listed).filter(|path| is_in_place(top, path)) {
        let place = top.join(path);
        if let Some(git_dir) = git_dir(&place).ok().and_then(|old| find_again(&old, &modules)) {
            connect(&place, &git_dir)?;
            reconnect(repo, &place)?;
        }
    }
    Ok(())
}

/// Where a git directory is that was at `old` before `modules` was moved. Its name may consist of several directories.
fn find_again(old: &Path, modules: &Path) -> Option<PathBuf> {
    let mut parts = old.components();
    while let Some(part) = parts.next() {
        let place = modules.join(parts.as_path());
        if part.as_os_str() == "modules" && is_repository(&place) {
            return Some(place);
        }
    }
    None
}

/// Gives the main checkout what the submodules of a checkout have and its own do not. They are deleted together with the
/// checkout, although a branch may refer to a commit there. A submodule that the main checkout does not have gets there,
/// as if somebody had checked out the branch there. Then all commits to which nothing leads there get a name: what is
/// checked out, in a branch, in the stash or in a log, and tags with a text of their own that were made after `since`, in
/// nanoseconds since 1970.
///
/// Returns, in words, the commits that the main checkout did not have and origin does not seem to have either: they are
/// checked out, in a branch or in the stash, but neither in a branch of origin nor under a tag. Fails if the main checkout
/// does not have everything in the end that is in no branch of origin.
///
/// `own` is the git directory of the checkout.
pub fn keep_commits(repo: &Repo, own: &Path, since: i64) -> Result<Vec<String>> {
    keep_all(repo, own, &Tree::of(&repo.main)?, since)
}

/// The same for a checkout or a submodule, and for its counterpart in the main checkout.
fn keep_all(repo: &Repo, own: &Path, main: &Tree, since: i64) -> Result<Vec<String>> {
    let modules = own.join("modules");
    let keep = |name: &PathBuf| {
        let (from, to) = (modules.join(name), place_for(repo, main, name));
        let kept = keep_commits_of(&from, &to.git_dir, &main.git_dir, since);
        let inside = keep_all(repo, &from, &to, since);
        Ok([kept?, inside?].concat())
    };
    // One that fails does not keep us from the others: somebody may delete the checkout nevertheless.
    let kept: Vec<Result<_>> = repositories(&modules, Path::new("")).iter().map(keep).collect();
    Ok(kept.into_iter().collect::<Result<Vec<_>>>()?.concat())
}

/// The names of the repositories in a directory for submodules. A name may consist of several directories.
fn repositories(modules: &Path, above: &Path) -> Vec<PathBuf> {
    let items = fsx::list(&modules.join(above)).unwrap_or_default().into_iter();
    let dirs = items.filter(|item| item.meta.kind == Kind::Dir && !is_draft(item.name.as_ref()));
    let names = dirs.map(|item| above.join(item.name));
    names
        .flat_map(|name| if is_repository(&modules.join(&name)) { vec![name] } else { repositories(modules, &name) })
        .collect()
}

/// Where the main checkout, or a submodule in it, has the submodule that git keeps under `name`, or would have it.
fn place_for(repo: &Repo, main: &Tree, name: &Path) -> Tree {
    let place = main.submodule(name, name);
    if is_repository(&place.git_dir) {
        return place;
    }
    let names = names(&main.top);
    let listed = repo.index_of(&main.top).map(|index| listed(&index)).unwrap_or_default();
    let path = listed.iter().find(|path| names.get(*path).unwrap_or(path) == name);
    path.map_or(place, |path| main.original(path, name, true))
}

/// The same for a single submodule and the git directories of both. That of the main checkout belongs into `top`.
fn keep_commits_of(from: &Path, to: &Path, top: &Path, since: i64) -> Result<Vec<String>> {
    let walk = |names: &[&str], ids: &str, except: &[&str]| -> Result<Vec<String>> {
        let options = ["rev-list", "--children", "--ignore-missing", "--stdin"];
        let args = [&options, names, &["--not", "--remotes=origin"], except].concat();
        // One with children comes along with them.
        Ok(git::ask_at(from, &args, ids)?.lines().filter(|line| !line.contains(' ')).map(str::to_owned).collect())
    };
    // Whether names in the main checkout lead to all of them.
    let has_all = |ids: &[String]| {
        let args = ["rev-list", "-1", "--stdin", "--not", "--all"];
        let has = || git::ask_at(to, &args, &ids.join("\n")).is_ok_and(|unnamed| unnamed.is_empty());
        ids.is_empty() || is_repository(to) && has()
    };
    let head: Vec<String> = match git::head(from) {
        Ok(Head::Detached(commit)) => vec![commit],
        // There may be no commit yet.
        _ => git::ask_at(from, &["rev-parse", "--quiet", "--verify", "HEAD"], "").into_iter().collect(),
    };
    let names = ["--branches", "--glob=refs/stash*"];
    // Only git can read logs in the newer format of references.
    let logs: &[&str] = if fsx::exists(&from.join("reftable")) { &["--reflog"] } else { &[] };
    let all = [&names[..], &["--glob=refs/agentree/commits"], logs].concat();
    let mut needed = walk(&all, &(logged(from) + &head.concat()), &[])?;
    let tags = git::ask_at(from, &["for-each-ref", "--format=%(taggerdate:unix) %(objectname)", "refs/tags"], "")?;
    // Older ones have come with the repository, and those without a text have no time. Zero means that nobody knows when
    // the checkout was made.
    let is_new = |time: &str| since != 0 && time.parse().is_ok_and(|time: i64| time >= since / 1_000_000_000);
    let tags = tags.lines().filter_map(|line| line.split_once(' ').filter(|(time, _)| is_new(time)));
    needed.extend(tags.map(|(_, tag)| tag.to_owned()));

    let is_there = is_repository(to);
    if is_there {
        share_lfs(from, to)?;
    }
    // Origin may be a fork, so what is checked out is saved in any case.
    let wanted = [&needed[..], &head].concat();
    if has_all(&wanted) {
        // In most submodules nobody has committed anything.
        return Ok(Vec::new());
    }
    let told = walk(&names, &head.concat(), &["--tags"])?;
    let copied = if is_there { Ok(()) } else { copy_to_main(from, to, top) };
    let mut missing: Vec<String> = told.iter().chain(&wanted).cloned().collect::<BTreeSet<_>>().into_iter().collect();
    missing.retain(|id| !is_there && told.contains(id) || !has_all(slice::from_ref(id)));
    // Git leaves out what it could only bring if it cut off the history there as well.
    let options: &[&str] = if fsx::exists(&to.join("shallow")) { &["--update-shallow"] } else { &[] };
    // Nobody has to wait for files of a commit that origin has.
    let may_download = missing.iter().any(|id| needed.contains(id));
    let save = |ids: &[String]| {
        let ids: Vec<String> = ids.iter().map(|id| format!("{id}:refs/agentree/commits/{id}")).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        fetch(from, to, may_download, &[options, &ids].concat())
    };
    // Windows limits the length of a command.
    match copied.and_then(|()| missing.chunks(100).try_for_each(save)) {
        Err(_) if has_all(&needed) => return Ok(Vec::new()),
        saved => saved?,
    }
    let name = file_name(from);
    ensure!(
        has_all(&needed),
        "the history of the submodule {name} is cut off; to get the rest of it: git -C {} fetch --unshallow",
        quoted(&from.to_string_lossy())
    );
    let describe = |id| format!("a commit of the submodule {name}, as refs/agentree/commits/{id}");
    Ok(told.iter().filter(|id| missing.contains(id)).map(describe).collect())
}

/// Gives the main checkout a submodule that it does not have. Its place is somewhere in `top`.
fn copy_to_main(from: &Path, to: &Path, top: &Path) -> Result<()> {
    let is_free = is_repository(top) && around(to, top).next().is_none() && fsx::children(to).is_empty();
    ensure!(is_free, "git could not use a repository in {}", to.display());
    copy_git_dir(from, to, false, Some(&plain_settings(from)?))
}

/// The commits that the logs of a repository name, one in each line. Those of branches of other repositories only tell
/// what somebody has downloaded.
pub fn logged(git_dir: &Path) -> String {
    let (logs, found) = (git_dir.join("logs"), Mutex::new(String::new()));
    let is_id = |word: &&str| word.len() >= 40 && word.bytes().all(|byte| byte.is_ascii_hexdigit());
    fsx::walk(&logs, |path, item| {
        if item.meta.kind == Kind::File {
            let log = fs::read(path).unwrap_or_default();
            let log = String::from_utf8_lossy(&log);
            let ids = log.lines().flat_map(|line| line.split(' ').take(2)).filter(is_id);
            par::lock(&found).extend(ids.flat_map(|id| [id, "\n"]));
        }
        path != logs.join("refs/remotes")
    });
    found.into_inner().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::{commit, repo, write};

    /// A repository with a submodule in `libs/x`, and a linked worktree whose files were copied. Both are in a directory
    /// called `objects`, like the one of git whose files get a second name instead of being copied.
    fn copied() -> (tempfile::TempDir, Repo, PathBuf) {
        let library = repo(&[("code", "1")]);
        let dir = tempfile::tempdir().unwrap();
        let (main, slot) = (dir.path().join("objects/main"), dir.path().join("objects/slot"));
        std::fs::create_dir_all(&main).unwrap();
        run(&main, &["init", "-q", "-b", "main"]).unwrap();
        let add = ["-c", "protocol.file.allow=always", "submodule", "--quiet", "add"].map(OsStr::new);
        let args = [&add[..], &[library.path().as_os_str(), OsStr::new("libs/x")]].concat();
        run(&main, &args).unwrap();
        commit(&main, "first");
        let add = ["worktree", "add", "-q", "--detach"].map(OsStr::new);
        run(&main, &[&add[..], &[slot.as_os_str()]].concat()).unwrap();
        let found = Repo::find(&main).unwrap();
        std::fs::create_dir(found.state_dir()).unwrap();
        bring(&found, &slot, &Replicate::default(), true, &mut Vec::new()).unwrap();
        (dir, found, slot)
    }

    /// What is left of it would look like somebody's work.
    #[cfg(unix)]
    #[test]
    fn a_submodule_that_cannot_be_moved_away_stays_complete() {
        let (_dir, repo, slot) = copied();
        let set_mode = |mode| {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            std::fs::set_permissions(slot.join("libs"), mode).unwrap();
        };
        set_mode(0o555);
        let forgotten = forget(&repo, &slot, &["libs/x".into()]);
        set_mode(0o755);
        assert_eq!((forgotten.is_err(), run(&slot, &["status", "--porcelain"]).unwrap()), (true, String::new()));
    }

    #[test]
    fn with_worktree_replaces_the_old_value() {
        // The last line ends like the header of a section, but is none.
        let config = "[core]\n\tbare = false\n\tworktree = ../../x\n[remote \"origin\"]\n\turl = [core]\n";
        let expected =
            "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = [core]\n[core]\n\tworktree = \"C:\\\\x\"\n";
        for config in [config, expected] {
            assert_eq!(with_worktree(config, Some(Path::new(r"C:\x"))), expected);
        }
    }

    #[test]
    fn a_commit_in_a_copied_submodule_leaves_the_original_alone() {
        let (_dir, repo, slot) = copied();
        let state = |top: &Path| {
            [["rev-parse", "HEAD"], ["log", "--walk-reflogs"]].map(|args| run(&top.join("libs/x"), &args).unwrap())
        };
        let before = state(&repo.main);
        write(&slot, &[("libs/x/code", "2")]);
        commit(&slot.join("libs/x"), "second");
        assert_eq!(state(&repo.main), before);
        assert_ne!(state(&slot)[0], before[0]);
    }

    #[test]
    fn a_commit_in_a_copied_submodule_can_be_kept() {
        let (_dir, repo, slot) = copied();
        write(&slot, &[("libs/x/code", "2")]);
        commit(&slot.join("libs/x"), "second");
        let made = run(&slot.join("libs/x"), &["rev-parse", "HEAD"]).unwrap();
        keep_commits(&repo, &git_dir(&slot).unwrap(), 0).unwrap();
        assert_eq!(git::commit_of(&repo.main.join("libs/x"), &made).unwrap(), made);
    }

    /// It has the branches of the main checkout, and somebody may have stopped us just before it got its name.
    #[test]
    fn an_unfinished_copy_of_a_repository_has_no_commits_to_keep() {
        let (_dir, repo, slot) = copied();
        write(&slot.join("libs/x"), &[("new", "")]);
        commit(&slot.join("libs/x"), "new");
        let copy = Tree::of(&slot.join("libs/x")).unwrap();
        fsx::rename(&copy.git_dir, &copy.git_dir.with_file_name(".agentree-part-x")).unwrap();
        assert_eq!(keep_commits(&repo, &git_dir(&slot).unwrap(), 0).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_tag_is_kept_only_if_we_know_that_it_is_new() {
        let (_dir, repo, slot) = copied();
        let user = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        run(&slot.join("libs/x"), &[&user[..], &["tag", "-a", "-m", "what is new", "v1"]].concat()).unwrap();
        let kept = [0, 1].map(|since| {
            keep_commits(&repo, &git_dir(&slot).unwrap(), since).unwrap();
            run(&repo.main.join("libs/x"), &["for-each-ref", "--format=%(contents)", "refs/agentree"]).unwrap()
        });
        assert_eq!(kept, ["", "what is new"]);
    }

    #[test]
    fn a_copied_submodule_is_clean_without_a_download() {
        let (_dir, repo, slot) = copied();
        // The address of the submodule is a local path, which git refuses to download from by default.
        bring(&repo, &slot, &Replicate::default(), true, &mut Vec::new()).unwrap();
        assert_eq!(run(&slot, &["status", "--porcelain"]).unwrap(), "");
    }

    #[test]
    fn a_submodule_in_the_worktree_of_somebody_else_is_copied_again_after_an_interruption() {
        let (_dir, repo, slot) = copied();
        let copy = Tree::of(&slot.join("libs/x")).unwrap();
        copy.clear(&repo).unwrap();
        let draft = copy.git_dir.with_file_name(".agentree-part-x");
        fsx::rename(&copy.git_dir, &draft).unwrap();
        fsx::remove(&draft.join("HEAD")).unwrap();
        bring(&repo, &slot, &Replicate::default(), false, &mut Vec::new()).unwrap();
        assert_eq!(run(&slot, &["status", "--porcelain"]).unwrap(), "");
        assert!(!draft.exists());
    }

    #[test]
    fn a_copy_does_not_take_the_place_of_a_repository_that_somebody_makes_in_the_meantime() {
        let (_dir, repo, slot) = copied();
        let [from, to] = [&repo.main, &slot].map(|top| Tree::of(&top.join("libs/x")).unwrap());
        write(&to.git_dir, &[("own", "")]);
        let supply =
            Supply { repo: &repo, top: &slot, how: &Replicate::default(), ours: false, notes: &mut Vec::new() };
        assert!(supply.copy(&from, &to).is_err());
        assert!(to.git_dir.join("own").exists());
        assert_eq!(fsx::children(to.git_dir.parent().unwrap()), [to.git_dir]);
    }

    /// Git refuses to download from a local path by default, so the main checkout has to help.
    #[test]
    fn a_download_that_was_interrupted_goes_on_in_the_same_repository() {
        let (_dir, repo, slot) = copied();
        let lib = Tree::of(&slot.join("libs/x")).unwrap();
        fsx::remove(&lib.top.join("code")).unwrap();
        ["index", "objects", "packed-refs", "refs"]
            .iter()
            .for_each(|name| fsx::remove(&lib.git_dir.join(name)).unwrap());
        std::fs::create_dir(lib.git_dir.join("refs")).unwrap();
        write(&lib.git_dir, &[("HEAD", "ref: refs/heads/main\n"), ("objects/own", "")]);
        bring(&repo, &slot, &Replicate::default(), false, &mut Vec::new()).unwrap();
        assert_eq!(run(&slot, &["status", "--porcelain"]).unwrap(), "");
        assert!(lib.git_dir.join("objects/own").exists());
    }

    #[test]
    fn a_commit_in_a_submodule_stays_checked_out_when_a_preparation_is_repeated() {
        let (_dir, repo, slot) = copied();
        write(&slot, &[("libs/x/code", "2")]);
        commit(&slot.join("libs/x"), "second");
        bring(&repo, &slot, &Replicate::default(), false, &mut Vec::new()).unwrap();
        assert_eq!(std::fs::read_to_string(slot.join("libs/x/code")).unwrap(), "2");
    }

    #[test]
    fn a_submodule_that_the_main_checkout_leaves_out_is_not_downloaded() {
        let (_dir, repo, slot) = copied();
        for top in [&repo.main, &slot] {
            fsx::remove(&top.join("libs/x")).unwrap();
            std::fs::create_dir(top.join("libs/x")).unwrap();
        }
        // This would fail, see above.
        fsx::remove(&git_dir(&slot).unwrap().join("modules")).unwrap();
        bring(&repo, &slot, &Replicate::default(), true, &mut Vec::new()).unwrap();
        assert!(fsx::list(&slot.join("libs/x")).unwrap().is_empty());
    }

    #[test]
    fn uncommitted_work_in_a_submodule_is_not_copied() {
        let library = repo(&[("code", "1")]);
        let dir = tempfile::tempdir().unwrap();
        let (main, slot) = (dir.path().join("main"), dir.path().join("slot"));
        std::fs::create_dir(&main).unwrap();
        run(&main, &["init", "-q", "-b", "main"]).unwrap();
        let add = ["-c", "protocol.file.allow=always", "submodule", "--quiet", "add"].map(OsStr::new);
        run(&main, &[&add[..], &[library.path().as_os_str(), OsStr::new("lib")]].concat()).unwrap();
        commit(&main, "first");
        write(&main, &[("lib/code", "edited"), ("lib/notes", "private")]);
        let add = ["worktree", "add", "-q", "--detach"].map(OsStr::new);
        run(&main, &[&add[..], &[slot.as_os_str()]].concat()).unwrap();
        let found = Repo::find(&main).unwrap();
        bring(&found, &slot, &Replicate::default(), true, &mut Vec::new()).unwrap();
        assert_eq!(std::fs::read_to_string(slot.join("lib/code")).unwrap(), "1");
        assert!(!slot.join("lib/notes").exists());
        assert_eq!(std::fs::read_to_string(main.join("lib/code")).unwrap(), "edited");
    }

    #[test]
    fn reconnect_repairs_a_moved_checkout() {
        let (dir, repo, slot) = copied();
        let moved = dir.path().join("moved");
        let args = ["worktree", "list", "--porcelain"];
        run(&repo.main, &args).unwrap();
        std::fs::rename(&slot, &moved).unwrap();
        run(&repo.main, &["worktree", "repair", &moved.to_string_lossy()]).unwrap();
        reconnect(&repo, &moved).unwrap();
        assert_eq!(run(&moved, &["status", "--porcelain"]).unwrap(), "");
        let top = run(&moved.join("libs/x"), &["rev-parse", "--show-toplevel"]).unwrap();
        assert_eq!(
            crate::path::canonical(Path::new(&top)).unwrap(),
            crate::path::canonical(&moved.join("libs/x")).unwrap()
        );
    }
}
