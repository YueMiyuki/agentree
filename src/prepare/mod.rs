//! Fills a checkout: tracked files, everything that git ignores, packages, ports, databases.
//!
//! The main checkout is the model. What a new checkout needs is already there: installed packages, build
//! caches, local settings. We copy it, sharing blocks on disk where the file system can do that, and then
//! correct whatever depends on the path or on the branch.
//!
//! Two rules keep checkouts apart. No file is shared, not even by a hard link, because an edit in one checkout would
//! appear in all others. The only exception are files of packages that their package manager shares between all
//! projects of the machine. And nothing is ever written through a link, because it may lead into the main checkout.

mod files;
mod outputs;
mod packages;
mod services;
mod tools;

use crate::cargo;
use crate::config::Config;
use crate::fsx::{self, Replicate};
use crate::git::{self, Repo, run, run_bytes, split_paths, to_git};
use crate::index::{self, Entry, Index, Stat};
use crate::inherit;
use crate::listing::{self, Extras, Listing};
use crate::lock::Lock;
use crate::path::{from_git, normalize};
use crate::policy;
use crate::relocate::{self, Findings, Needles};
use crate::shell;
use crate::state::{self, Phase, Slot, Store, UNFINISHED, database_step};
use crate::submodules;
use crate::trace::step;
use crate::ui::some_of;
use crate::work::{self, Dirs};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// What git should check out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Branch(String),
    /// A new branch that follows a branch of a remote.
    Track {
        branch: String,
        remote: String,
    },
    /// A new branch at a commit.
    New {
        branch: String,
        base: String,
    },
    Detached(String),
}

impl Target {
    /// Makes the branch for a checkout if it is a new one, and writes that down. Fails if somebody else has made one of
    /// this name in the meantime. That one is not ours, so it must neither be used nor deleted.
    fn make_branch(&self, slot: &mut Slot, site: &Site) -> Result<()> {
        let main = &site.repo.main;
        let (branch, start) = match self {
            Self::New { branch, base } => (branch, base),
            Self::Track { branch, remote } => (branch, remote),
            Self::Branch(_) | Self::Detached(_) => return Ok(()),
        };
        run(main, &["branch", "--quiet", "--no-track", branch, start])?;
        let made_at = match self {
            Self::Track { .. } => git::commit_of(main, &format!("refs/heads/{branch}"))?,
            _ => start.clone(),
        };
        if let Some(lease) = &mut slot.lease {
            lease.made_at = Some(made_at);
        }
        // If we are interrupted, the branch goes together with the checkout.
        site.store.save(slot)?;
        if let Self::Track { .. } = self {
            // Not together with the branch: while somebody else writes to the settings, git makes one that follows nothing.
            // This way, it also accepts one that no remote is set up to fetch, as in a clone with a single branch.
            let args = ["-c", "branch.autoSetupMerge=true", "branch", "--quiet", "--force", branch, start];
            run(main, &args).or_else(|_| {
                std::thread::sleep(Duration::from_millis(20));
                run(main, &args)
            })?;
        }
        Ok(())
    }
}

/// What the user should know about a preparation.
#[derive(Debug, Default)]
pub struct Report {
    pub notes: Vec<String>,
    /// Steps that failed although the checkout can be used.
    pub problems: Vec<String>,
}

impl Report {
    fn problem(&mut self, what: &str, error: &anyhow::Error) {
        self.problems.push(format!("{what}: {error:#}"));
    }

    /// Says something about files, if there are any.
    fn note_files(&mut self, what: &str, paths: &[PathBuf]) {
        if !paths.is_empty() {
            let names: Vec<String> = paths.iter().map(|path| path.display().to_string()).collect();
            self.notes.push(format!("{what}: {}", some_of(&names)));
        }
    }
}

/// What a checkout has gone through before it is prepared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// We make it, and nobody has used it.
    New,
    /// Another branch has used it.
    Used,
    /// Git or another tool has made it, and somebody may have worked there.
    Foreign,
}

/// What has to happen to the times of tracked files, so that build tools draw the right conclusions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Times {
    /// Nothing depends on them.
    Right,
    /// Files that git has written must look newer than everything else.
    Postdate,
    /// They must fit what was built in the main checkout.
    Align,
}

/// The step that runs the project's own hook.
const HOOK: &str = "post-checkout hook";

/// The repository for which checkouts are prepared.
pub struct Site<'a> {
    pub repo: &'a Repo,
    pub config: &'a Config,
    /// What a checkout has is written down again and again, because we may be interrupted at any time.
    pub store: &'a Store,
}

/// The work on one checkout.
struct Job<'a> {
    site: &'a Site<'a>,
    /// Top of the checkout.
    top: PathBuf,
    place: Place,
    /// When we started, by the clock of the file system.
    since: i128,
    how: Replicate,
    needles: Needles,
    /// Set as soon as the databases of the checkout are copied, or cannot be.
    has_databases: OnceLock<()>,
    /// Empty files that were copied, see [`Findings::marks`]. Relative to the top.
    marks: OnceLock<Vec<PathBuf>>,
}

/// The main checkout at the moment of copying.
struct Model {
    /// Also has the files of submodules. Missing if git uses a format that we do not read.
    index: Option<Index>,
    /// Missing in the same case.
    listing: Option<Listing>,
    ignored: Vec<PathBuf>,
    untracked: Vec<PathBuf>,
}

/// What was copied from the main checkout.
struct Copied {
    /// Relative to the top of the checkout.
    paths: Vec<PathBuf>,
    findings: Findings,
    times: Times,
    /// Files that are not the same in the main checkout. `None` if no file here has the time that it has there, so that Cargo
    /// cannot find out what it has to build again.
    differing: Option<Vec<PathBuf>>,
    /// See [`outputs::Judgement`].
    doubtful: Vec<PathBuf>,
    /// All that may be in the checkout besides tracked files. `None` if it has to be read to know that.
    besides: Option<BTreeSet<PathBuf>>,
}

/// Paths relative to the top of a checkout. A directory stands for everything in it.
#[derive(Default)]
struct Paths(HashSet<PathBuf>);

impl Paths {
    fn new<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Self {
        Self(paths.into_iter().cloned().collect())
    }

    fn has(&self, path: &Path) -> bool {
        path.ancestors().any(|dir| self.0.contains(dir))
    }
}

impl Model {
    /// `index` is that of the main checkout.
    fn read(repo: &Repo, index: Result<Index>) -> Result<Self> {
        let Ok(index) = index else {
            let ignored = ignored_by_git(&repo.main)?;
            return Ok(Self { index: None, listing: None, ignored, untracked: Vec::new() });
        };
        let index = submodules::with_files(repo, &repo.main, index);
        let listing = Listing::recall(&repo.main, &index)?;
        let Extras { ignored, untracked } = listing::sort_out(&repo.main, &index, &listing.paths)?;
        Ok(Self { index: Some(index), listing: Some(listing), ignored, untracked })
    }
}

/// Ignored paths as git itself lists them, for repositories whose index we cannot read.
fn ignored_by_git(top: &Path) -> Result<Vec<PathBuf>> {
    let args = ["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"];
    Ok(split_paths(&run_bytes(top, &args)?).collect())
}

impl<'a> Site<'a> {
    /// Prepares a program for work in a checkout, or in the main one if there is no `slot`. It finds the tools and settings
    /// that are there, and none of another checkout.
    fn adapt(&self, command: &mut Command, slot: Option<&Slot>) {
        inherit::adapt(command, self.repo, self.store, slot);
        command.env(shell::NESTED, "1");
    }

    /// Runs a command that makes the copy `name` of the database `source`, or deletes it. It works in the main checkout and with
    /// its settings, because the original is there: the Compose project of a checkout has no server. If there is a
    /// [record](Store::record), the copy is in it as soon as it is complete.
    pub fn run_for_database(&self, command: &str, source: &str, name: &str, record: Option<&Path>) -> Result<()> {
        let step = database_step(name);
        let record = record.map(|record| (&*step, record));
        shell::run_and_record(command, record, &self.repo.main, |command| {
            self.adapt(command, None);
            command.envs([("AGENTREE_DB_SOURCE", source), ("AGENTREE_DB", name)]);
        })
    }

    fn job(&'a self, top: &Path, place: Place) -> Result<Job<'a>> {
        let parent = top.parent().context("a checkout cannot be at the top of a volume")?;
        let mut job = Job {
            site: self,
            top: top.to_path_buf(),
            place,
            since: fsx::now(parent)?,
            how: Replicate::default(),
            needles: Needles::new(&self.repo.main, top),
            has_databases: OnceLock::new(),
            marks: OnceLock::new(),
        };
        job.how = Replicate { clones: fsx::can_clone(&self.repo.common.join("HEAD"), parent), ..job.replicate() };
        Ok(job)
    }

    /// Makes a checkout in an empty directory.
    pub fn grow(&self, slot: &mut Slot, target: &Target, report: &mut Report) -> Result<()> {
        let job = self.job(&slot.path, Place::New)?;
        let can_clone = fsx::CLONES_TREES && job.how.clones;
        let index = if can_clone { self.repo.index_of(&self.repo.main).ok() } else { None };
        let (model, copied) = if let Some(index) = index {
            job.clone_main(index, slot, target, report)?
        } else {
            // Copying tracked files would not be faster than letting git write them.
            let (mut model, ()) = job.with_model(|| step("check out", || job.add_worktree(slot, target, true)))?;
            job.bring_submodules(&mut model, false, report)?;
            let mut copied = job.copy_ignored(&mut model, &Extras::default(), |_| Ok(()), report)?;
            copied.besides = Some(copied.paths.iter().cloned().collect());
            (model, copied)
        };
        job.settle(slot, &model, model.index.as_ref(), copied, report)?;
        job.finish(slot, None, report)
    }

    /// Prepares a checkout that another branch has used before. Returns false and changes nothing if
    /// somebody has worked in it since. If not, `begin` gets the ignored files before anything is changed, and can say no
    /// as well.
    pub fn reuse(
        &self,
        slot: &mut Slot,
        target: &Target,
        begin: impl FnOnce(&mut Slot, &[PathBuf], &mut Report) -> Result<bool>,
        report: &mut Report,
    ) -> Result<bool> {
        let commit;
        let [flag, place] = match target {
            Target::Branch(branch) | Target::Track { branch, .. } | Target::New { branch, .. } => {
                ["--no-guess", branch]
            }
            Target::Detached(id) => {
                // Without the suffix, a branch whose name looks like the id of this commit would win.
                commit = format!("{id}^0");
                ["--detach", &commit]
            }
        };
        let job = self.job(&slot.path, Place::Used)?;
        let before = git::commit_of(&slot.path, "HEAD")?;
        let (mut model, old) = job.with_model(|| {
            let index = submodules::files_of(self.repo, &slot.path)?;
            let listing = step("look for changes", || Listing::recall(&slot.path, &index))?;
            let mut extras = listing::sort_out(&slot.path, &index, &listing.paths)?;
            if !step("compare files", || work::is_untouched(&slot.path, &index, &extras, slot.index.as_deref())) {
                return Ok(None);
            }
            if !begin(slot, &extras.ignored, report)? {
                return Ok(None);
            }
            // They are from the system, and git would not replace them.
            extras.untracked.iter().try_for_each(|path| fsx::remove(&slot.path.join(path)))?;
            job.drop_old_links(&index, slot, &mut extras.ignored)?;
            target.make_branch(slot, self)?;
            step("switch branch", || run(&slot.path, &["switch", "--quiet", "--overwrite-ignore", flag, place]))?;
            Ok(Some((index, listing.paths, extras.ignored)))
        })?;
        let Some((old_index, mut besides, mut ignored)) = old else {
            return Ok(false);
        };
        job.apply_attributes(&old_index)?;
        let index = job.bring_submodules(&mut model, false, report)?;
        // If git cannot replace a file, for example because it belongs to somebody else, it says so and goes on without it.
        let is_missed =
            |entry: &&Entry| entry.is_checked_out(index.mode(entry)) && index.stat(entry) == Stat::default();
        if let Some(entry) = index.entries().iter().find(is_missed) {
            bail!("git cannot write {}", from_git(index.path(entry)).display());
        }
        job.clear_submodules(&old_index, &index)?;
        job.forget_covered(&mut ignored);
        job.drop_leftovers(&index, &ignored)?;
        job.forget_deserted(&mut ignored, &slot.path, &old_index, &index)?;
        let differing = index::differences(&old_index, &index);
        for target in ignored.iter().map(|path| slot.path.join(path)).filter(|path| cargo::is_target(path)) {
            step("find outdated crates", || cargo::forget_outdated(&target, &slot.path, &differing))?;
        }
        job.drop_packages(slot, &index, &mut ignored)?;
        // Nobody has worked here, so there is nothing that git does not know.
        let extras = Extras { ignored, untracked: Vec::new() };
        let mut copied = job.copy_ignored(&mut model, &extras, |_| Ok(()), report)?;
        // Git may have failed to delete files that the branch does not have.
        besides.extend(differing.into_iter().chain(copied.paths.iter().cloned()));
        copied.besides = Some(besides);
        job.settle(slot, &model, Some(&old_index), copied, report)?;
        job.finish(slot, Some(before), report)?;
        Ok(true)
    }

    /// Finds what the next branch must not get from a used checkout, or not as it is. `dir` is the directory of its new
    /// path if it gets one. This changes nothing and takes much longer than what comes after it.
    pub fn examine(&self, top: &Path, dir: Option<&Path>) -> Result<Findings> {
        let ignored = listing::extras(top, &submodules::files_of(self.repo, top)?)?.ignored;
        let outputs: BTreeSet<PathBuf> = self.job(top, Place::Used)?.outputs(&ignored)?.into_iter().collect();
        // What has to be changed does not depend on the new name.
        let needles = dir.map(|dir| Needles::new(top, &dir.join("new")));
        let mut findings = step("find paths", || relocate::examine(top, needles.as_ref(), &ignored, &outputs));
        findings.remove.extend(outputs);
        Ok(findings)
    }

    /// Removes what must not get to the next branch, from a checkout that keeps its path.
    pub fn clean(&self, top: &Path, findings: &Findings) -> Result<()> {
        findings.remove.iter().try_for_each(|path| self.repo.throw_away(path))?;
        for target in &findings.cargo {
            cargo::links(target).iter().try_for_each(|link| fsx::remove(link))?;
            cargo::forget_secretive(target)?;
            cargo::programs(target).iter().try_for_each(|path| fsx::remove(path))?;
        }
        self.repair_hooks(top, false)
    }

    /// Renames a checkout by calling `rename` and repairs what depends on its path. Leaves nothing behind
    /// that must not get to the next branch.
    pub fn relocate(
        &self,
        from: &Path,
        to: &Path,
        findings: &Findings,
        rename: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let needles = Needles::new(from, to);
        self.repair_hooks(from, true)?;
        step("rename", rename)?;
        let job = self.job(to, Place::Used)?;
        let moved = |path: &PathBuf| path.strip_prefix(from).ok().map(|path| to.join(path));
        findings.remove.iter().filter_map(moved).try_for_each(|path| self.repo.throw_away(&path))?;
        step("rewrite paths", || relocate::apply(&needles, findings, to))?;
        for target in findings.cargo.iter().filter_map(moved) {
            step("repair cargo", || job.repair_cargo(&needles, &target, None, Some(&[])))?;
        }
        submodules::reconnect(self.repo, to)
    }

    /// Prepares a worktree that git or another tool has made. Files that are there already stay.
    pub fn adopt(&self, slot: &mut Slot, report: &mut Report) -> Result<()> {
        let job = self.job(&slot.path, Place::Foreign)?;
        let (mut model, extras) = job.with_model(|| {
            let index = submodules::files_of(self.repo, &slot.path)?;
            let mut extras = listing::extras(&slot.path, &index)?;
            job.drop_old_links(&index, slot, &mut extras.ignored)?;
            Ok(extras)
        })?;
        job.bring_submodules(&mut model, false, report)?;
        let copied = job.copy_ignored(&mut model, &extras, |paths| self.announce(slot, paths), report)?;
        job.settle(slot, &model, model.index.as_ref(), copied, report)?;
        job.finish(slot, None, report)
    }

    /// Writes down what is about to come into a checkout that may hold somebody's files. If we are interrupted, nobody could
    /// tell that from what was there before.
    fn announce(&self, slot: &mut Slot, paths: &[PathBuf]) -> Result<()> {
        slot.arriving = paths.to_vec();
        self.store.save(slot)
    }

    /// Does what was not done yet, because a step has failed or we were interrupted. What somebody may have changed in the
    /// meantime stays as it is.
    pub fn retry(&self, slot: &mut Slot, report: &mut Report) -> Result<()> {
        let job = self.job(&slot.path, Place::Foreign)?;
        let (mut model, missing) =
            job.with_model(|| Ok(submodules::listed(&submodules::files_of(self.repo, &slot.path)?)))?;
        self.announce(slot, &missing)?;
        let index = job.bring_submodules(&mut model, false, report)?;
        let extras = listing::extras(&slot.path, &index)?;
        report.notes.clone_from(&slot.history);
        // If a submodule has come only now, what git ignores in it has to come as well.
        let is_new = |path: &PathBuf| missing.iter().any(|dir| path.starts_with(dir));
        let (new, others): (Vec<PathBuf>, Vec<PathBuf>) =
            std::mem::take(&mut model.ignored).into_iter().partition(is_new);
        if new.is_empty() {
            model.ignored = others;
            job.copy_missing(slot, report);
            slot.history.clone_from(&report.notes);
            job.equip(slot, &model, &index, &extras, &Paths::default(), report)?;
        } else {
            model.ignored = new;
            let copied = job.copy_ignored(&mut model, &extras, |paths| self.announce(slot, paths), report)?;
            model.ignored.extend(others);
            job.settle(slot, &model, model.index.as_ref(), copied, report)?;
        }
        job.finish(slot, None, report)
    }
}

impl Job<'_> {
    fn repo(&self) -> &Repo {
        self.site.repo
    }

    fn config(&self) -> &Config {
        self.site.config
    }

    fn main(&self) -> &Path {
        &self.site.repo.main
    }

    /// Whether `command` may run. If not, whoever uses the checkout is told to run it.
    fn may_run(&self, what: &str, dir: &Path, command: &str, report: &mut Report) -> bool {
        let may_run = (self.repo().runs_code)(&self.top);
        if !may_run {
            let line = shell::line_in(dir, command);
            report.problems.push(format!(
                "{what}, because agentree runs no code of the repository for an agent that may be in a sandbox. Run it \
                 yourself: {line}"
            ));
        }
        may_run
    }

    /// See [`Site::adapt`].
    fn adapt(&self, command: &mut Command, slot: &Slot) {
        self.site.adapt(command, Some(slot));
    }

    /// What must not be copied, and where links have to lead.
    fn replicate(&self) -> Replicate {
        let (main, files) = (self.main(), &self.config().files);
        let shared = files.share.iter().filter(|path| policy::can_be_shared(&main.join(path)));
        let mut skip: BTreeSet<PathBuf> = files.skip.iter().chain(shared).map(|path| main.join(path)).collect();
        // Checkouts inside the main one, such as those that agents make in .claude/worktrees. Git does not know this one
        // yet.
        let dir = self.config().dir.iter().map(|dir| normalize(&main.join(dir)));
        let inside = self.repo().checkouts().into_iter().chain(dir).chain([self.top.clone()]);
        skip.extend(inside.filter(|other| other != main && other.starts_with(main)));
        skip.insert(main.join(".git"));
        Replicate {
            skip,
            reroot: Some((main.to_path_buf(), self.top.clone())),
            clones: self.how.clones,
            missed: Arc::clone(&self.how.missed),
            ..Replicate::default()
        }
    }

    /// Examines the main checkout while `work` runs, after which the files of the branch are there.
    fn with_model<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<(Model, T)> {
        let (mut model, done) = std::thread::scope(|scope| {
            let read = || Model::read(self.repo(), self.repo().index_of(self.main()));
            let reading = scope.spawn(move || step("read main checkout", read));
            let done = work();
            let model = reading.join().map_err(|_| anyhow!("reading the main checkout failed"))?;
            let done = done?;
            Ok::<_, anyhow::Error>((model?, done))
        })?;
        self.forget_covered(&mut model.ignored);
        Ok((model, done))
    }

    /// Whether a path, relative to the top, is in the checkout itself. See [`fsx::is_within`].
    fn is_within(&self, path: &Path) -> bool {
        fsx::is_within(&self.top, path)
    }

    /// Answers this for many paths. The system is asked only once for everything in the same directory.
    fn are_within(&self) -> impl Fn(&Path) -> bool {
        let known: RefCell<HashMap<PathBuf, bool>> = RefCell::default();
        move |path| {
            let dir = path.parent().unwrap_or(Path::new("")).to_path_buf();
            *known.borrow_mut().entry(dir).or_insert_with(|| self.is_within(path))
        }
    }

    /// Forgets paths that cannot be in the checkout, because the branch has a link or a file where the main checkout has
    /// a directory.
    fn forget_covered(&self, paths: &mut Vec<PathBuf>) {
        let is_within = self.are_within();
        paths.retain(|path| is_within(path));
    }

    /// Brings the submodules of the branch, `with_ignored` files or without them. Returns the index of the checkout with
    /// the files in submodules.
    fn bring_submodules(&self, model: &mut Model, with_ignored: bool, report: &mut Report) -> Result<Index> {
        let index = self.repo().index_of(&self.top)?;
        if !submodules::listed(&index).is_empty() {
            let mut how = self.replicate();
            if !with_ignored {
                how.skip.extend(model.ignored.iter().map(|path| self.main().join(path)));
            }
            let is_ours = self.place != Place::Foreign;
            step("bring submodules", || submodules::bring(self.repo(), &self.top, &how, is_ours, &mut report.notes))
                .unwrap_or_else(|error| report.problem("submodules", &error));
        }
        let index = submodules::with_files(self.repo(), &self.top, index);
        self.forget_misplaced(model, &index);
        Ok(index)
    }

    /// Forgets ignored files of the main checkout that would be in another repository here, because only one of the two
    /// has a submodule in that place. Every repository has rules of its own.
    fn forget_misplaced(&self, model: &mut Model, index: &Index) {
        let missing = submodules::listed(index);
        let places: Vec<&Path> = index.submodules().chain(missing.iter().map(PathBuf::as_path)).collect();
        let mut left = std::mem::take(&mut model.ignored);
        while let Some(path) = left.pop() {
            let there = model.index.as_ref().map_or(Path::new(""), |there| there.repository_of(&path));
            if there != index.repository_of(&path) || missing.iter().any(|dir| path.starts_with(dir)) {
                continue;
            }
            if places.iter().any(|dir| dir.starts_with(&path)) {
                // The submodule is only a part of the directory. What is behind a link is not copied.
                let items = fsx::list(&self.main().join(&path)).unwrap_or_default();
                let inside = items.into_iter().map(|item| path.join(item.name));
                left.extend(inside.filter(|path| fsx::is_within(self.main(), path)));
            } else {
                model.ignored.push(path);
            }
        }
        model.ignored.sort_unstable();
    }

    /// Removes the files that git leaves behind of submodules that the branch does not have.
    fn clear_submodules(&self, before: &Index, index: &Index) -> Result<()> {
        let gone = before.submodules().filter(|dir| index.repository_of(dir) != *dir);
        let mut left = listing::remaining(&self.top, index, &gone.map(Path::to_path_buf).collect());
        // On many volumes, `Lib` can be what the branch calls `lib`. Then only a part of it goes.
        let shared: Vec<PathBuf> = listing::tracked_otherwise(&self.top, index, &left).into_iter().collect();
        left.retain(|path| !shared.contains(path));
        left.extend(listing::others_among(&self.top, &shared, &[])?);
        left.iter().try_for_each(|path| fsx::remove(&self.top.join(path)))
    }

    /// Removes what is in the place of files that a sparse checkout leaves out, as far as it is at or below `places`. It
    /// has come from the main checkout or from an earlier branch, and git would take it for an edit.
    fn clear_skipped(&self, index: &Index, places: &BTreeSet<PathBuf>) -> Result<()> {
        if !self.repo().is_sparse(index) {
            return Ok(());
        }
        let is_within = self.are_within();
        for place in places.iter().map(|path| to_git(path)) {
            let skipped = index.below(&place).chain(index.find(&place)).filter(|entry| index.is_skipped(entry));
            let paths = skipped.map(|entry| from_git(index.path(entry))).filter(|path| is_within(path));
            paths.map(|path| self.top.join(path)).try_for_each(|path| fsx::remove(&path))?;
        }
        Ok(())
    }

    /// Makes git work on the project in all directories of the branch. If one has taken the place of a submodule, here or
    /// in the main checkout, git may have left the file there that leads to the repository of the submodule.
    fn drop_links(&self, index: &Index) -> Result<()> {
        let has_submodules = |top: &Path| git::git_dir(top).is_ok_and(|dir| fsx::exists(&dir.join("modules")));
        if self.place == Place::Foreign || ![self.main(), &self.top].into_iter().any(has_submodules) {
            return Ok(());
        }
        let dirs = index.dirs().into_iter().filter(|dir| index.repository_of(dir) != dir);
        // If it is a directory, it is a repository that somebody has made.
        let is_link = |path: &PathBuf| self.top.join(path).is_file() && self.is_within(path);
        dirs.map(|dir| dir.join(".git")).filter(is_link).try_for_each(|path| fsx::remove(&self.top.join(path)))
    }

    /// Makes git ignore paths in the checkout. A submodule has a list of its own. Returns what the user should know if that
    /// is not possible.
    fn exclude(&self, index: &Index, paths: &[PathBuf]) -> Option<String> {
        let failures = index.by_repository(paths).into_iter().filter_map(|(dir, paths)| {
            if dir.as_os_str().is_empty() {
                return self.repo().exclude(&paths);
            }
            Repo::find(&self.top.join(dir)).map_or_else(|error| Some(format!("{error:#}")), |repo| repo.exclude(&paths))
        });
        failures.reduce(|all, next| all + "\n" + &next)
    }

    fn add_worktree(&self, slot: &mut Slot, target: &Target, with_files: bool) -> Result<()> {
        target.make_branch(slot, self.site)?;
        let path = self.top.as_os_str();
        // The lock tells an interrupted worktree from one that somebody has made in its place.
        let mut args = vec![OsStr::new("worktree"), OsStr::new("add"), OsStr::new("--quiet"), OsStr::new("--lock")];
        if !with_files {
            args.push(OsStr::new("--no-checkout"));
        }
        match target {
            Target::Branch(branch) | Target::Track { branch, .. } | Target::New { branch, .. } => {
                args.extend([path, OsStr::new(branch)]);
            }
            Target::Detached(commit) => args.extend([OsStr::new("--detach"), path, OsStr::new(commit)]),
        }
        // Git stops when it finds an entry that another git process is just writing. Ours take turns.
        let turn = Lock::take(&self.repo().state_dir().join("worktrees.lock"))?;
        run(self.main(), &args).or_else(|error| {
            std::thread::sleep(Duration::from_millis(20));
            run(self.main(), &args).map_err(|_| error)
        })?;
        drop(turn);
        let admin = git::git_dir(&self.top)?;
        state::mark(&admin)?;
        fs::remove_file(admin.join("locked")).with_context(|| format!("cannot unlock {}", admin.display()))?;
        ensure!(admin.ends_with(&slot.id), "git keeps the worktree under an unexpected name: {}", admin.display());
        Ok(())
    }

    /// Everything that happens once the files are there. `before` is git's index for what was there before: files of another
    /// branch, or those of the main checkout.
    fn settle(
        &self,
        slot: &mut Slot,
        model: &Model,
        before: Option<&Index>,
        copied: Copied,
        report: &mut Report,
    ) -> Result<()> {
        self.drop_worktrees(&copied.paths)?;
        let index = submodules::files_of(self.repo(), &self.top)?;
        self.drop_links(&index)?;
        if let Some(places) = &copied.besides {
            self.clear_skipped(&index, places)?;
        }
        let mut extras = step("list files", || self.list(&index, copied.besides))?;
        let copies = Paths::new(&copied.paths);
        self.hide_strays(model, &index, &copies, &mut extras, report)?;
        let arrived = arrived(&extras, &copied.paths);
        self.apply_include_list(&index, &copied.paths, &arrived)?;
        let (arrived_paths, targets) = (Paths::new(&arrived), copied.findings.cargo.clone());
        let is_here = |path: &&PathBuf| arrived_paths.has(path) && fsx::exists(&self.top.join(path));
        if outputs::relative(self.main(), &copied.findings.databases).iter().any(|path| is_here(&path)) {
            self.note_migrations(model, &index, report);
        }
        // If one is among the files that have just come, it is found there again.
        slot.missing.retain(|path| !copies.has(path));
        self.copy_missing(slot, report);
        let differing = copied.differing.as_deref();
        slot.missing.extend(self.correct(&index, copied.findings, &arrived_paths, differing, report)?);
        self.note_missed(&copies, report);
        slot.shared.extend(self.config().files.share.iter().cloned());
        // Not earlier, because the directory around it may have been removed.
        for path in &self.config().files.share {
            self.share(path, report)?;
        }
        self.check_links(&arrived, &targets, report)?;
        let doubtful: Vec<PathBuf> = copied.doubtful.iter().filter(is_here).cloned().collect();
        let doubt = "copied, but perhaps not built from this branch's files; if in doubt, build it again";
        report.note_files(doubt, &doubtful);
        match copied.times {
            Times::Right => {}
            Times::Postdate => step("postdate files", || self.postdate(before))?,
            Times::Align => step("align times", || self.align_times(model, before))?,
        }
        slot.history.clone_from(&report.notes);
        self.equip(slot, model, &index, &extras, &arrived_paths, report)
    }

    /// Lists what is in the checkout besides tracked files, which may only be among `besides`.
    fn list(&self, index: &Index, besides: Option<BTreeSet<PathBuf>>) -> Result<Extras> {
        let Some(besides) = besides else {
            return listing::extras(&self.top, index);
        };
        let paths = listing::remaining(&self.top, index, &besides);
        let extras = listing::sort_out(&self.top, index, &paths)?;
        if cfg!(target_os = "macos") {
            // The background process that examines programs starts from here.
            Listing::record(&self.top, index, paths)?;
        }
        Ok(extras)
    }

    /// Brings settings, databases and packages in line with the branch. All of this can be repeated.
    fn equip(
        &self,
        slot: &mut Slot,
        model: &Model,
        index: &Index,
        extras: &Extras,
        arrived: &Paths,
        report: &mut Report,
    ) -> Result<()> {
        let main = self.main().to_path_buf();
        let advising = std::thread::spawn(move || git::advice(&main));
        let mut plan = self.plan(slot, model, index, extras, report);
        // Not later: whoever reads the files again must know what was replaced in them.
        slot.former.add(std::mem::replace(&mut slot.changes, plan.changes.clone()));
        slot.ports.clone_from(&plan.ports);
        services::announce_projects(slot, &plan);
        self.site.store.save(slot)?;
        self.write_env_files(slot, &plan, index, arrived, report)?;
        slot.compose_files = plan.state_of_compose_files(&self.top);
        step("forget addresses", || self.forget_addresses(index, extras, arrived, &mut plan, report))?;
        slot.cargo = step("separate cargo", || self.separate_cargo(index, extras, &mut plan))?;
        slot.variables.clone_from(&plan.variables);
        slot.tracked.clone_from(&plan.tracked);
        slot.env_files.clone_from(&plan.env_files);
        slot.compose_variables.clone_from(&plan.compose_variables);
        slot.start.clone_from(&plan.start);
        slot.settings = self.config().fingerprint();
        self.allow_direnv(slot, &plan);
        self.note_shared_code(index, report);
        report.notes.extend(plan.notes.iter().cloned());
        let unfit = step("compare packages", || self.judge_packages(slot, model, index, arrived, report))?;
        let before = slot.clone();
        self.announce_databases(slot, &plan);
        let announced = slot.databases.clone();

        // All files are there. What follows can take minutes, and somebody may begin to work in the meantime, or go on
        // without us if we are interrupted. So from here on, the checkout is not ours to delete, and what is new in it
        // may be somebody's work.
        if self.place != Place::Foreign {
            // Those that we have written ourselves were not there when the files were listed.
            let known = extras.ignored.iter().chain(plan.files.keys());
            step("note directories", || Dirs::around(&self.top, known).save(&self.top))?;
            slot.begun = i64::try_from(self.since)?;
            slot.sealed = slot.clock()?;
        }
        // Somebody may have worked here before. What they have installed is theirs, what our commands install is not. In a
        // worktree that somebody else has made, the first answer counts: later, nobody can tell these apart.
        let has_hooks = self.place == Place::Foreign && self.site.has_hooks_in(&self.top);
        let has_own_hooks = if slot.adopted { *slot.own_hooks.get_or_insert(has_hooks) } else { has_hooks };
        slot.phase = Phase::Ready;
        slot.problems = vec![UNFINISHED.to_owned()];
        slot.arriving.clear();
        self.site.store.save(slot)?;

        // Packages only have to wait for the databases if a package manager runs their scripts.
        let mut about_databases = Report::default();
        std::thread::scope(|scope| {
            let copy = || {
                let created = self.create_databases(&before, &plan, &mut about_databases);
                (created, self.copy_databases(&before, announced, &plan, &mut about_databases))
            };
            let copying = scope.spawn(|| {
                let copied = step("databases", copy);
                let _ = self.has_databases.set(());
                copied
            });
            self.install_packages(slot, model, index, unfit, report);
            let ((created, not_created), databases) =
                copying.join().map_err(|_| anyhow!("copying databases failed"))?;
            slot.other_databases.retain(|pair| !not_created.contains(pair));
            slot.done.extend(created);
            slot.databases = databases;
            Ok::<_, anyhow::Error>(())
        })?;
        report.notes.append(&mut about_databases.notes);
        report.problems.append(&mut about_databases.problems);
        if slot.copies().values().any(Option::is_some) {
            self.note_migrations(model, index, report);
        }
        report.notes.extend(advising.join().ok().flatten());
        if self.set_up(slot, report)? {
            // They have brought the databases up to date, as far as the project knows how to do that.
            for notes in [&mut report.notes, &mut slot.history] {
                notes.retain(|note| !note.starts_with(tools::LACKING));
            }
        }
        if has_own_hooks { Ok(()) } else { self.site.repair_hooks(&self.top, false) }
    }

    /// Tells the project that the checkout is ready, unless git has done that when it was made. `before` is the commit that
    /// was checked out there before.
    fn finish(&self, slot: &mut Slot, before: Option<String>, report: &mut Report) -> Result<()> {
        // A hook only does what the project's own commands could do as well.
        if slot.adopted || slot.has_done(HOOK) || !(self.repo().runs_code)(&self.top) {
            return Ok(());
        }
        let after = git::commit_of(&self.top, "HEAD")?;
        let before = before.unwrap_or_else(|| "0".repeat(after.len()));
        let adapt = |command: &mut Command| self.adapt(command, slot);
        match step(HOOK, || git::run_post_checkout(&self.top, &before, &after, adapt)) {
            Ok(()) => slot.done.push(HOOK.to_owned()),
            Err(error) => report.problems.push(format!("{error:#}")),
        }
        Ok(())
    }
}

/// Ignored files of a checkout that are among the copied ones. Both sides may list a directory where the
/// other one lists what is in it; the more precise side counts.
fn arrived(extras: &Extras, copied: &[PathBuf]) -> Vec<PathBuf> {
    let known = Paths::new(copied);
    let mut found = Vec::new();
    for path in &extras.ignored {
        if known.has(path) {
            found.push(path.clone());
        } else {
            found.extend(copied.iter().filter(|inside| inside.starts_with(path)).cloned());
        }
    }
    found
}

fn make_parent(path: &Path) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    fs::create_dir_all(fsx::literal(parent)).with_context(|| format!("cannot create {}", parent.display()))
}

/// Links to a file or directory, in the place of whatever is there.
fn put_link(original: &Path, link: &Path) -> Result<()> {
    fsx::remove(link)?;
    make_parent(link)?;
    // The original may itself be a link to a directory. Windows has another kind of links for files.
    let make = if original.is_dir() { fsx::make_dir_link } else { fsx::make_file_link };
    make(original, link).with_context(|| format!("cannot link {}", link.display()))
}

/// Whether an index has a file at a path, or files below it.
pub fn is_tracked(index: &Index, path: &Path) -> bool {
    let path = to_git(path);
    index.find(&path).is_some() || index.below(&path).next().is_some()
}
