//! Copies files from the main checkout and corrects those that depend on their place.

use super::outputs::{self, Judge};
use super::{Copied, Job, Model, Paths, Place, Report, Target, Times, is_tracked, make_parent, put_link};
use crate::db::sqlite;
use crate::fsx::{self, Kind, Replicate};
use crate::git::{self, run};
use crate::index::{self, Entry, Index};
use crate::listing::{self, Extras};
use crate::par;
use crate::path::{canonical, file_name, from_git};
use crate::policy::{self, Class, class_of};
use crate::relocate::{self, Findings, Needles};
use crate::state::Slot;
use crate::trace::step;
use crate::{cargo, deps, dotenv, procs, shell, submodules, work};
use anyhow::{Context as _, Result, anyhow};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The file by which a team lists ignored files that a new worktree may have.
const INCLUDE_LIST: &str = ".worktreeinclude";
/// Without block sharing, a cache larger than this is not worth the time and space of a copy.
const CACHE_LIMIT: u64 = 5 << 30;
/// If more files than this look changed, comparing their contents is better than writing them again.
const MANY: usize = 50;
/// A time before that of any source, the beginning of the year 2000. Programs that make archives refuse files from before
/// 1980.
const LONG_AGO: i128 = 946_684_800 * 1_000_000_000;
/// Why a build result does not fit the branch.
const OF_OTHERS: &str = "it was not built from this branch's files";

impl Job<'_> {
    /// Clones the whole main checkout, tracked files included, and lets git correct the differences. `old` is the index
    /// of the main checkout.
    ///
    /// Cloning a tree takes one system call, which is several times faster than writing its files.
    pub(super) fn clone_main(
        &self,
        old: Index,
        slot: &mut Slot,
        target: &Target,
        report: &mut Report,
    ) -> Result<(Model, Copied)> {
        step("add worktree", || self.add_worktree(slot, target, false))?;
        let (mut model, findings) = std::thread::scope(|scope| {
            let cloning = scope.spawn(|| step("clone files", || self.clone_entries(&submodules::listed(&old))));
            let index = Ok(old.duplicate());
            let read = step("read main checkout", || Model::read(self.repo(), index)).map(|model| {
                let findings = step("find paths", || relocate::scan(&self.needles, &model.ignored, &self.how.skip));
                (model, findings)
            });
            cloning.join().map_err(|_| anyhow!("copying failed"))??;
            read
        })?;
        let mut index = old.duplicate();
        index.reveal(self.repo().is_sparse(&old));
        let unsure = step("adapt index", || index::describe_clone(&mut index, self.main(), &self.top));
        fsx::write_atomic(&git::git_dir(&self.top)?.join("index"), &index.to_bytes()?)?;
        if unsure.len() > MANY {
            // Fails if there are differences, which is what the next step is for.
            let _ = step("compare files", || run(&self.top, &["update-index", "-q", "--refresh"]));
        }
        // Not later, because the branch may have files of the same names.
        let is_listed = |path: &Path| model.listing.as_ref().is_some_and(|listing| listing.paths.contains(path));
        self.remove_new(&model.untracked, is_listed, &old, &model.ignored)?;
        step("correct files", || run(&self.top, &["reset", "--quiet", "--hard"]))?;
        self.forget_covered(&mut model.ignored);
        self.apply_attributes(&old)?;
        let index = self.bring_submodules(&mut model, true, report)?;
        if !findings.cargo.is_empty() {
            // Those that change from here on get a new time.
            step("align directories", || self.align_dirs(&model, &index));
        }
        if let Some(before) = &model.index {
            self.forget_deserted(&mut model.ignored, self.main(), before, &index)?;
        }
        let judgement = step("judge build results", || {
            let has_cargo = !findings.cargo.is_empty();
            self.judge(&model, &index, None, has_cargo).decide()
        });
        let is_copied = |path: &&PathBuf| !self.how.leaves_out(&self.main().join(path));
        let paths: Vec<PathBuf> = model.ignored.iter().filter(is_copied).cloned().collect();
        let copied = Paths::new(&paths);
        self.make_room(&index, &findings, &copied)?;
        let _ = self.marks.set(outputs::relative(self.main(), &findings.marks));
        self.leave_out(&index, &judgement.unfit, &copied, OF_OTHERS, report)?;
        let besides = model.index.as_ref().zip(model.listing.as_ref()).map(|(old, listing)| {
            // Somebody may have changed something in the main checkout while it was copied.
            let mut besides = listing::copied_in_passing(self.main(), &self.top, old, self.since);
            besides.extend(listing.paths.iter().cloned().chain(index::differences(old, &index)));
            besides
        });
        let (differing, doubtful) = (Some(judgement.differing), judgement.doubtful);
        Ok((model, Copied { paths, findings, times: Times::Postdate, differing, doubtful, besides }))
    }

    /// `own` are files that git does not know in a checkout that somebody has made for himself.
    fn judge<'a>(
        &'a self,
        model: &'a Model,
        index: &'a Index,
        own: Option<&'a [PathBuf]>,
        has_cargo: bool,
    ) -> Judge<'a> {
        Judge { repo: self.repo(), model, top: &self.top, index, since: self.since, own, has_cargo }
    }

    /// Copies of `submodules` would still belong to the main checkout, so they are left out.
    fn clone_entries(&self, submodules: &[PathBuf]) -> Result<()> {
        let mut how = self.replicate();
        how.skip.extend(submodules.iter().map(|path| self.main().join(path)));
        for item in fsx::list(self.main())? {
            let from = self.main().join(&item.name);
            if item.meta.kind != Kind::Other && !how.skip.contains(&from) {
                fsx::replicate(&from, &self.top.join(&item.name), &how)?;
            }
        }
        Ok(())
    }

    /// Writes those files again for which the rules for line ends and other conversions have changed. Git applies
    /// new rules only to files that it writes.
    pub(super) fn apply_attributes(&self, before: &Index) -> Result<()> {
        let after = self.repo().index_of(&self.top)?;
        if before.attributes() == after.attributes() {
            return Ok(());
        }
        let files = after.entries().iter().filter(|entry| entry.is_checked_out(after.mode(entry)));
        let paths: Vec<&[u8]> = files.map(|entry| after.path(entry)).collect();
        let old = git::conversions(&self.top, before, &paths)?;
        let new = git::conversions(&self.top, &after, &paths)?;
        let [old, new] = [&old, &new].map(|text| text.split(|b| *b == 0).collect::<Vec<_>>());
        let changed = old.chunks(3).zip(new.chunks(3)).filter(|(old, new)| old != new);
        let changed: BTreeSet<PathBuf> = changed.map(|(old, _)| from_git(old[0])).collect();
        if changed.is_empty() {
            return Ok(());
        }
        // Git writes what is missing.
        changed.iter().try_for_each(|path| fsx::remove(&self.top.join(path)))?;
        step("convert files", || run(&self.top, &["reset", "--quiet", "--hard"])).map(drop)
    }

    /// Copies what the main checkout has besides tracked files. `present` are the files besides tracked ones that are in
    /// the checkout already. `begin` gets the paths of all that is copied before that happens.
    ///
    /// - Packages and caches that are there stay, because their tools can tell whether they are right.
    /// - Build results are replaced: nobody could tell for which branch they were made.
    /// - Settings and data follow the main checkout, unless somebody has made the checkout for himself.
    ///
    /// A checkout has one clock. A cache whose tool compares times is right only next to sources with the
    /// times that it knows, so it is never added to a checkout in which something was built already, or whose files are
    /// somebody's own. Of a build directory of Cargo, such a checkout gets what was made from files elsewhere.
    pub(super) fn copy_ignored(
        &self,
        model: &mut Model,
        present: &Extras,
        begin: impl FnOnce(&[PathBuf]) -> Result<()>,
        report: &mut Report,
    ) -> Result<Copied> {
        let index = submodules::files_of(self.repo(), &self.top)?;
        if let Some(before) = &model.index {
            self.forget_deserted(&mut model.ignored, self.main(), before, &index)?;
        }
        // Whether there is something that a tool will compare with the times of the sources, or a result.
        let was_built = present.ignored.iter().map(|path| self.top.join(path)).any(|place| {
            let is_result = match class_of(&place) {
                Class::Cache => policy::compares_times(&place),
                Class::Output => self.place == Place::Foreign,
                Class::Dependencies | Class::Settings => false,
            };
            is_result || !policy::records_inside(&place).is_empty()
        });
        let has_own_clock = was_built || self.place == Place::Foreign;

        // Others would not fit the packages that somebody has installed for himself.
        let own = if self.place == Place::Foreign { &present.ignored[..] } else { &[] };
        let own = policy::with_whole_packages(&self.top, own);
        // Its build directory can be anywhere.
        let has_cargo = !cargo::workspaces(&index, &[self.main()]).is_empty();
        let own_files = (self.place == Place::Foreign).then_some(present.untracked.as_slice());
        let judge = self.judge(model, &index, own_files, has_cargo);
        let judgement = step("judge build results", || judge.decide());
        let is_unfit = Paths::new(&judgement.unfit);
        let mut paths = Vec::new();
        for path in &model.ignored {
            let from = self.main().join(path);
            if self.how.leaves_out(&from) || self.is_taken(&index, path) || self.is_bound(path) {
                continue;
            }
            let packages = policy::packages_around(&from).and_then(|dir| dir.strip_prefix(self.main()).ok());
            let is_present = self.is_present(path) || packages.is_some_and(|dir| own.contains(dir));
            let is_wanted = match class_of(&from) {
                // Caches, or files that git tracks, may be all that is left in them.
                Class::Dependencies => !is_present || self.place == Place::Used && !present.ignored.contains(path),
                Class::Cache => {
                    let is_right = !has_own_clock || !policy::compares_times(&from) || cargo::is_target(&from);
                    !is_present && is_right && self.is_affordable(path, report)
                }
                Class::Output if is_unfit.has(path) => {
                    let caches = policy::caches_inside(&from).into_iter();
                    let caches = caches.filter(|cache| !policy::breaks_when_moved(cache, Kind::Dir));
                    let caches = caches.filter_map(|cache| cache.strip_prefix(self.main()).ok().map(Path::to_path_buf));
                    let is_missing = |inside: &PathBuf| self.is_within(inside) && !fsx::exists(&self.top.join(inside));
                    paths.extend(caches.filter(is_missing));
                    false
                }
                Class::Output => self.place != Place::Foreign || !(is_present || was_built),
                Class::Settings => !is_unfit.has(path) && (self.place == Place::Used || !is_present),
            };
            if is_wanted {
                paths.push(path.clone());
            }
        }

        // They stay where the directory around them is replaced.
        let caches: Vec<PathBuf> = paths.iter().flat_map(|path| policy::caches_inside(&self.top.join(path))).collect();
        let caches = Paths::new(&outputs::relative(&self.top, &caches));
        let mut findings = step("find paths", || relocate::scan(&self.needles, &paths, &self.how.skip));
        let databases = self.databases_in(&findings);
        let files: BTreeSet<PathBuf> = databases.iter().flat_map(|path| sqlite::files_of(path)).collect();
        paths.retain(|path| !files.contains(path) || databases.contains(path));
        findings.retain(&|path| path.strip_prefix(self.main()).is_ok_and(|path| !caches.has(path)));
        let copied = Paths::new(&paths);
        // Whoever opens a copy adds more files to it.
        let parts = |path: &PathBuf| sqlite::files_of(path).into_iter().chain([sqlite::draft_of(path)]);
        let of_copies = databases.iter().filter(|path| copied.has(path)).flat_map(parts);
        begin(&paths.iter().cloned().chain(of_copies).collect::<Vec<_>>())?;
        let targets = paths.iter().map(|path| self.main().join(path)).filter(|path| class_of(path) == Class::Cache);
        let mut how = self.replicate();
        how.skip.extend(targets.flat_map(|target| cargo::incremental(&target)));
        how.skip.extend(files.iter().map(|file| self.main().join(file)));
        // Next to something that was built here, what is new must look newer than that. What git has written will look newer
        // still: the main checkout may have sources that were generated from another version of it. In a worktree of somebody
        // else, git has written nothing, so what is new must look old instead. Before the first build, that does no harm.
        let time = if was_built { fsx::now(&self.top)? } else { LONG_AGO };
        let dated = Replicate { time: Some(time), ..how.clone() };
        let mut packages = how.clone();
        step("copy ignored files", || {
            paths.iter().try_for_each(|path| {
                let from = self.main().join(path);
                let how = match class_of(&from) {
                    Class::Settings if has_own_clock => &dated,
                    Class::Dependencies => {
                        packages.links = self.may_link(&from);
                        &packages
                    }
                    _ => &how,
                };
                // By now, somebody may have made something here himself.
                if how.leaves_out(&from) || (self.place == Place::Foreign && self.is_present(path)) {
                    return Ok(());
                }
                let keep = |rel: &Path| {
                    let inside = path.join(rel);
                    self.is_taken(&index, &inside) || caches.has(&inside) || self.is_own(&inside)
                };
                make_parent(&self.top.join(path))?;
                fsx::mirror(&from, &self.top.join(path), how, &keep)
            })
        })?;
        self.make_room(&index, &findings, &copied)?;
        let _ = self.marks.set(outputs::relative(self.main(), &findings.marks));
        self.leave_out(&index, &judgement.unfit, &copied, OF_OTHERS, report)?;

        let compares_times = |path: &PathBuf| {
            let from = self.main().join(path);
            match class_of(&from) {
                // Python compares times as well, but only asks whether they are the same.
                Class::Cache => {
                    policy::compares_times(&from) || (self.place == Place::New && path.ends_with("__pycache__"))
                }
                Class::Output => self.place != Place::Used,
                _ => false,
            }
        };
        let records: Vec<PathBuf> =
            paths.iter().flat_map(|path| policy::records_inside(&self.main().join(path))).collect();
        let built = outputs::relative(self.main(), findings.compiled.iter().chain(&findings.marks).chain(&records));
        if has_own_clock {
            // The sources here may be older than these files and still not be what they were made from.
            self.make_old(&index, &built);
        }
        let has_results = || !built.is_empty() || !findings.cargo.is_empty() || paths.iter().any(compares_times);
        let times = match self.place {
            _ if !has_own_clock && has_results() => Times::Align,
            Place::Used => Times::Postdate,
            Place::New | Place::Foreign => Times::Right,
        };
        let differing = (!has_own_clock).then_some(judgement.differing);
        Ok(Copied { paths, findings, times, differing, doubtful: judgement.doubtful, besides: None })
    }

    /// Removes what another branch has left behind among the `ignored` paths and nobody could tell from what belongs here:
    /// build results, caches in which this branch has files, and settings and data that the main checkout does not have or
    /// that are not to be copied.
    pub(super) fn drop_leftovers(&self, index: &Index, ignored: &[PathBuf]) -> Result<()> {
        outputs::among(&self.top, ignored).iter().try_for_each(|path| self.drop_untracked(index, path))?;
        let is_leftover = |path: &&PathBuf| {
            let original = self.main().join(path);
            match class_of(&self.top.join(path)) {
                Class::Settings => !fsx::exists(&original) || self.how.leaves_out(&original),
                // A rule for git in a cache would hide what somebody adds to the files of the branch.
                Class::Cache => is_tracked(index, path),
                _ => false,
            }
        };
        ignored.iter().filter(is_leftover).try_for_each(|path| self.drop_untracked(index, path))
    }

    /// Whether the checkout gets the same files for packages in the main checkout, as if they had been installed there. If
    /// blocks can be shared, copies cost no more.
    fn may_link(&self, installed: &Path) -> bool {
        !self.how.clones && policy::shares_files(installed)
    }

    /// Whether the checkout has something at this path.
    fn is_present(&self, path: &Path) -> bool {
        let place = self.top.join(path);
        match fsx::meta(&place) {
            // Only git has written something here.
            _ if self.place == Place::New => false,
            // Somebody has made the link for himself, unless it leads to what the checkout should not share.
            Ok(meta) if meta.kind == Kind::Link => self.place == Place::Foreign && !self.leads_to_main(&place),
            // A program has looked for its database, and may have made the directory for it as well.
            Ok(meta) if meta.kind == Kind::Dir && self.place == Place::Foreign => {
                fsx::list(&place).map_or(true, |items| items.iter().any(|item| self.is_present(&path.join(&item.name))))
            }
            _ if self.is_cut_off(path) => false,
            found => found.is_ok() && !(sqlite::is_vacant(&place) && sqlite::is_database(&self.main().join(path))),
        }
    }

    /// Whether an interrupted copy has left only the beginning of a file. An empty one may be somebody's own.
    fn is_cut_off(&self, path: &Path) -> bool {
        let (place, original) = (self.top.join(path), self.main().join(path));
        let size = |file| fsx::meta(file).ok().filter(|meta| meta.kind == Kind::File).map(|meta| meta.size);
        let is_shorter = |(part, whole)| 0 < part && part < whole;
        size(&place).zip(size(&original)).is_some_and(is_shorter) && work::is_left_over(&place, &original)
    }

    /// Whether something in a checkout that somebody has made for himself stays as it is.
    fn is_own(&self, path: &Path) -> bool {
        let is_there = self.place == Place::Foreign && fsx::exists(&self.top.join(path));
        is_there && (self.is_present(path) || !self.fills(path)) && !self.is_cut_off(path)
    }

    /// The databases of SQLite among the findings, relative to the top. All their files are left out when others are copied:
    /// each may be half of a transaction, and a log must never get to another database than its own.
    fn databases_in(&self, findings: &Findings) -> BTreeSet<PathBuf> {
        // Other files can have such names, too. But one that is empty or gone may still have a log.
        let is_one = |path: &&PathBuf| sqlite::is_database(path) || fsx::meta(path).map_or(true, |meta| meta.size == 0);
        // Nobody writes to those in the modules of Go, and there is no way to put something beside them.
        let is_fixed = |path: &Path| fs::metadata(path).is_ok_and(|meta| meta.permissions().readonly());
        let is_live = |path: &&PathBuf| is_one(path) && !(is_fixed(path) && path.parent().is_some_and(is_fixed));
        outputs::relative(self.main(), findings.databases.iter().filter(is_live)).into_iter().collect()
    }

    /// Puts an empty file in the place of each database that is to be copied, which are those among the `copied` paths. So
    /// everything that is decided about copied files is decided about databases, before [`Self::correct`] copies them.
    fn make_room(&self, index: &Index, findings: &Findings, copied: &Paths) -> Result<()> {
        for path in self.databases_in(findings).iter().filter(|path| self.is_within(path)) {
            let (from, place) = (self.main().join(path), self.top.join(path));
            let is_copied = copied.has(path) && !self.how.leaves_out(&from) && fsx::exists(&from);
            let is_free = self.place != Place::Foreign || !self.is_present(path);
            let is_wanted = is_copied && is_free && !is_tracked(index, path);
            let has_file = || fsx::meta(&place).is_ok_and(|meta| meta.kind == Kind::File);
            let must_go = match self.place {
                // The main checkout may have been cloned as a whole, with all logs.
                Place::New => true,
                Place::Used => is_wanted,
                // A program may have opened its empty file. Otherwise this is a link to the main checkout, or only a log.
                Place::Foreign => is_wanted && !has_file(),
            };
            if must_go {
                let files = sqlite::files_of(path).into_iter().filter(|file| !is_tracked(index, file));
                files.map(|file| self.top.join(file)).try_for_each(|file| fsx::remove(&file))?;
            }
            if is_wanted {
                make_parent(&place)?;
                match fs::File::create_new(fsx::literal(&place)) {
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                    made => drop(made.with_context(|| format!("cannot create {}", place.display()))?),
                }
            }
        }
        Ok(())
    }

    /// Whether something in the main checkout can only be used there.
    pub(super) fn is_bound(&self, path: &Path) -> bool {
        let place = self.main().join(path);
        fsx::meta(&place).is_ok_and(|meta| policy::breaks_when_moved(&place, meta.kind))
    }

    /// Whether a cache is worth copying. Says so if not.
    fn is_affordable(&self, path: &Path, report: &mut Report) -> bool {
        if self.how.clones || size_of_tree(&self.main().join(path), CACHE_LIMIT) < CACHE_LIMIT {
            return true;
        }
        let limit = CACHE_LIMIT >> 30;
        report.notes.push(format!("{} was not copied because it is larger than {limit} GB", path.display()));
        false
    }

    /// Whether the branch has files of its own where the main checkout has something that git does not track, so that
    /// this cannot be copied.
    fn is_taken(&self, index: &Index, path: &Path) -> bool {
        // Into a directory that both have, the rest can be copied. But in a worktree of somebody else, files may be
        // missing because he has deleted them.
        is_tracked(index, path) && (self.place == Place::Foreign || index.has(&git::to_git(path)) || !self.fills(path))
    }

    /// Whether the main checkout has a directory at a path, and what is in it can be copied.
    fn fills(&self, path: &Path) -> bool {
        let from = self.main().join(path);
        fsx::meta(&from).is_ok_and(|meta| meta.kind == Kind::Dir) && !self.how.leaves_out(&from)
    }

    /// Removes build results that the checkout must not have, and says `why`. `copied` is what has come from the main checkout.
    /// If somebody has made the checkout for himself, the rest is his own.
    pub(super) fn leave_out(
        &self,
        index: &Index,
        unfit: &[PathBuf],
        copied: &Paths,
        why: &str,
        report: &mut Report,
    ) -> Result<()> {
        for path in unfit.iter().filter(|path| self.place != Place::Foreign || copied.has(path)) {
            self.drop_untracked(index, path)?;
        }
        // Make would not build all this again if an empty file says that it is there. Such a file can also make a directory a
        // package of Python, so it has to stay.
        if unfit.iter().any(|path| !policy::is_report(path)) {
            self.make_old(index, self.marks.get().into_iter().flatten().filter(|path| copied.has(path)));
        }
        let is_missed = |path: &&PathBuf| {
            let is_minor = policy::is_build_record(path) || policy::is_report(path) || path.ends_with(".next");
            !is_minor && !self.how.leaves_out(&self.main().join(path)) && !fsx::exists(&self.top.join(path))
        };
        let missed: Vec<PathBuf> = unfit.iter().filter(is_missed).cloned().collect();
        report.note_files(&format!("not copied, because {why}"), &missed);
        Ok(())
    }

    /// Makes copied files look older than all that they can have been made from.
    fn make_old<'a>(&self, index: &Index, paths: impl IntoIterator<Item = &'a PathBuf>) {
        for path in paths.into_iter().filter(|path| self.is_within(path) && !is_tracked(index, path)) {
            // Best effort, as for all times.
            let _ = fsx::set_mtime(&self.top.join(path), LONG_AGO);
        }
    }

    /// Absolute paths of the build results among the ignored paths of the checkout, except for what
    /// [`Self::drop_output`] would leave.
    pub(super) fn outputs(&self, ignored: &[PathBuf]) -> Result<Vec<PathBuf>> {
        let outputs = outputs::among(&self.top, ignored);
        let parts = outputs.iter().map(|path| self.droppable(path, BTreeSet::new())).collect::<Result<Vec<_>>>()?;
        Ok(parts.concat())
    }

    /// Removes a build result, or something else that was copied, but not the caches in it. One behind a link is not ours.
    pub(super) fn drop_output(&self, path: &Path) -> Result<()> {
        self.drop_all_but(path, BTreeSet::new())
    }

    /// The same where the branch may have files that git tracks. These stay as well.
    pub(super) fn drop_untracked(&self, index: &Index, path: &Path) -> Result<()> {
        self.drop_all_but(path, self.tracked_at(index, path))
    }

    fn drop_all_but(&self, path: &Path, keep: BTreeSet<PathBuf>) -> Result<()> {
        self.droppable(path, keep)?.iter().try_for_each(|place| self.repo().throw_away(place))
    }

    /// What that removes, as absolute paths.
    fn droppable(&self, path: &Path, mut keep: BTreeSet<PathBuf>) -> Result<Vec<PathBuf>> {
        let place = self.top.join(path);
        if !self.is_within(path) {
            return Ok(Vec::new());
        }
        keep.extend(policy::caches_inside(&place));
        all_but(&place, &keep)
    }

    /// Absolute paths of what git tracks at a path, which is relative to the top, and below it.
    fn tracked_at(&self, index: &Index, path: &Path) -> BTreeSet<PathBuf> {
        let name = git::to_git(path);
        let below = index.below(&name).map(|entry| self.top.join(from_git(index.path(entry))));
        below.chain(index.has(&name).then(|| self.top.join(path))).collect()
    }

    /// Whether a link leads to files of the main checkout. This one may be a directory in it.
    fn leads_to_main(&self, link: &Path) -> bool {
        canonical(link).is_ok_and(|place| place.starts_with(self.main()) && !place.starts_with(&self.top))
    }

    /// Forgets those of the ignored paths in directories that the branch does not have which can be made again, and removes
    /// them from a checkout of ours. Cargo would look for a package in such a directory, and Python would import an empty
    /// one. `before` is git's index for the place `from` which the paths come, and `index` that of the checkout.
    pub(super) fn forget_deserted(
        &self,
        ignored: &mut Vec<PathBuf>,
        from: &Path,
        before: &Index,
        index: &Index,
    ) -> Result<()> {
        let deserted = deserted(before, index);
        let is_gone = |path: &PathBuf| {
            deserted.has(path)
                && (policy::can_be_made_again(&from.join(path), false) || outputs::source_of(before, path).is_some())
        };
        let (gone, others): (Vec<_>, Vec<_>) = std::mem::take(ignored).into_iter().partition(is_gone);
        *ignored = others;
        if self.place != Place::Foreign {
            gone.iter().map(|path| self.top.join(path)).try_for_each(|place| self.repo().throw_away(&place))?;
            // For git, a submodule whose files are not there is an empty directory.
            let dirs = deserted.0.iter().filter(|dir| !index.has(&git::to_git(dir)) && self.is_within(dir));
            dirs.for_each(|dir| remove_empty(&self.top.join(dir)));
        }
        Ok(())
    }

    /// Removes copies of worktrees that somebody has made inside the main checkout while it was copied. They would lead git
    /// to the originals.
    pub(super) fn drop_worktrees(&self, copied: &[PathBuf]) -> Result<()> {
        let copied = Paths::new(copied);
        // Everything in a new checkout is a copy, also what nobody has listed yet.
        let is_copy = |path: &&Path| self.is_within(path) && (self.place == Place::New || copied.has(path));
        let skip = self.replicate().skip;
        let paths = skip.difference(&self.how.skip).filter_map(|path| path.strip_prefix(self.main()).ok());
        paths.filter(is_copy).try_for_each(|path| self.repo().throw_away(&self.top.join(path)))
    }

    /// Removes files that git neither tracks nor ignores. If there is nothing else in a directory, and `may_go` allows it,
    /// the directory goes as a whole, which takes much less time.
    fn remove_new(
        &self,
        files: &[PathBuf],
        may_go: impl Fn(&Path) -> bool,
        index: &Index,
        ignored: &[PathBuf],
    ) -> Result<()> {
        let with_ignored: HashSet<&Path> = ignored.iter().flat_map(|path| path.ancestors()).collect();
        let is_whole = |dir: &&Path| may_go(dir) && !with_ignored.contains(dir) && !is_tracked(index, dir);
        let mut gone = HashSet::new();
        for file in files {
            let place = file.ancestors().find(is_whole).unwrap_or(file);
            if gone.insert(place) {
                self.repo().throw_away(&self.top.join(place))?;
            }
        }
        Ok(())
    }

    /// Deals with files that were `copied` and that git would show as new, because the branch does not ignore what the
    /// main checkout ignores. They may contain secrets, which `git add --all` would commit. So they are deleted,
    /// except for packages and settings, which the project needs. Git is told to ignore these, and if it does not do that,
    /// only packages stay.
    pub(super) fn hide_strays(
        &self,
        model: &Model,
        index: &Index,
        copied: &Paths,
        extras: &mut Extras,
        report: &mut Report,
    ) -> Result<()> {
        let ignored = Paths::new(&model.ignored);
        // Without an entry, the file belongs to a directory that this branch does not have.
        let entry = |path: &Path| path.ancestors().find(|dir| ignored.0.contains(*dir)).map(Path::to_path_buf);
        let is_package = |path: &PathBuf| class_of(&self.top.join(path)) == Class::Dependencies;
        let is_needed = |path: &PathBuf| is_package(path) || dotenv::is_env_file(&file_name(path));
        let is_copy = |path: &PathBuf| self.place != Place::Foreign || copied.has(path);
        let (new, others): (Vec<_>, Vec<_>) = std::mem::take(&mut extras.untracked).into_iter().partition(is_copy);
        extras.untracked = others;

        let mut places: Vec<PathBuf> = Vec::new();
        for path in &new {
            let is_done = places.last().is_some_and(|place| path.starts_with(place));
            let Some(top) = entry(path).filter(|top| !is_done && is_needed(top)) else {
                continue;
            };
            // The rule counts in all checkouts. It must not hide what somebody adds to a directory that the main checkout
            // does not ignore, or in which the branch has files.
            let may_hide = |dir: &&Path| dir.starts_with(&top) && !is_tracked(index, dir);
            places.extend(path.ancestors().take_while(may_hide).last().map(Path::to_path_buf));
        }
        // Nor what somebody adds where the branch of another checkout has files.
        let checkouts = if places.is_empty() { Vec::new() } else { self.repo().checkouts() };
        let indexes: Vec<Index> = checkouts.iter().filter_map(|top| self.repo().index_of(top).ok()).collect();
        let is_free = |place: &&PathBuf| indexes.iter().all(|index| index.below(&git::to_git(place)).next().is_none());
        // That is not always possible, and a branch can have rules that say the contrary.
        let _ = self.exclude(index, &places.iter().filter(is_free).cloned().collect::<Vec<_>>());
        let covered = listing::ignored_among(&self.top, index, &places)?;
        let (hidden, mut shown): (Vec<_>, Vec<_>) = places.into_iter().partition(|place| covered.contains(place));
        shown.retain(|place| entry(place).is_some_and(|top| is_package(&top)));
        let stays = Paths::new(hidden.iter().chain(&shown));
        let strays: Vec<PathBuf> = new.into_iter().filter(|path| !stays.has(path)).collect();

        let deleted: BTreeSet<PathBuf> = strays.iter().filter_map(|path| entry(path)).collect();
        if !deleted.is_empty() {
            let names: Vec<_> = deleted.iter().map(|path| path.to_string_lossy()).collect();
            report.notes.push(format!("not copied, because this branch does not ignore it: {}", names.join(", ")));
        }
        report.note_files("hidden from git by .git/info/exclude, because this branch does not ignore it", &hidden);
        report.note_files("git shows it as new, because this branch does not ignore it", &shown);
        extras.ignored.extend(hidden);
        self.remove_new(
            &strays,
            |path| copied.0.contains(path),
            index,
            &[&extras.ignored[..], &extras.untracked, &shown].concat(),
        )?;
        if strays.iter().any(|path| path.ends_with(".gitignore")) {
            // Git ignored some of the others only because of them.
            let others = std::mem::take(&mut extras.ignored).into_iter().collect();
            let mut found = listing::sort_out(&self.top, index, &others)?;
            self.hide_strays(model, index, copied, &mut found, report)?;
            extras.ignored = found.ignored;
            extras.untracked.extend(found.untracked);
        }
        extras.ignored.extend(shown);
        Ok(())
    }

    /// Keeps only those of the copied files that the team has listed, if there is such a list. Packages
    /// and caches are not affected, and neither are submodules, which such a list cannot name.
    pub(super) fn apply_include_list(&self, index: &Index, copied: &[PathBuf], arrived: &[PathBuf]) -> Result<()> {
        if !fsx::exists(&self.main().join(INCLUDE_LIST)) {
            return Ok(());
        }
        let is_plain = |path: &&PathBuf| {
            // Git names something in a directory only if there are files of the project as well.
            let mut above = path.ancestors().skip(1).filter(|dir| !dir.as_os_str().is_empty());
            !index.is_in_submodule(path)
                && class_of(&self.main().join(path)) == Class::Settings
                && !above.any(|dir| policy::is_of_tool(&self.main().join(dir)))
        };
        // Some of what was to be copied has not arrived.
        let plain = Paths::new(copied.iter().chain(arrived).filter(is_plain));
        if plain.0.is_empty() {
            return Ok(());
        }
        let options = ["--ignored", &format!("--exclude-from={INCLUDE_LIST}")];
        // Git gets a part of them at a time, and reads the directories of each part.
        let sorted: BTreeSet<PathBuf> = plain.0.iter().cloned().collect();
        let listed = listing::others_among(self.main(), &Vec::from_iter(sorted), &options)?;
        let is_wanted = |path: &PathBuf| !self.how.leaves_out(&self.main().join(path));
        let listed: BTreeSet<PathBuf> = listed.into_iter().filter(is_wanted).collect();
        // Nobody misses what is not in the list. What is in a directory that cannot be read, git does not know either.
        par::lock(&self.how.missed).retain(|path, _| {
            let is_dir = fsx::meta(path).is_ok_and(|meta| meta.kind == Kind::Dir);
            let is_unlisted = |path: &Path| plain.has(path) && !listed.contains(path);
            is_dir || !path.strip_prefix(self.main()).is_ok_and(is_unlisted)
        });
        for path in arrived.iter().filter(|path| plain.0.contains(*path) && !listed.contains(*path)) {
            // What is in a directory comes right after it in the order of paths.
            let inside = listed.range::<PathBuf, _>(path..).take_while(|file| file.starts_with(path));
            self.drop_all_but(path, inside.map(|file| self.top.join(file)).collect())?;
        }
        Ok(())
    }

    /// Whether something in the main checkout is neither a package, a cache or a build result nor in one. These belong to a
    /// tool that can make them again.
    fn is_of_user(&self, path: &Path) -> bool {
        let mut dirs = path.ancestors().filter(|dir| !dir.as_os_str().is_empty());
        dirs.all(|dir| class_of(&self.main().join(dir)) == Class::Settings)
    }

    /// Removes links that an earlier branch has left, so that nobody writes to what they lead to. If somebody has made the
    /// checkout for himself, only those go that stand for what is to be copied from the main checkout. `ignored` is what
    /// git ignores here.
    pub(super) fn drop_old_links(&self, index: &Index, slot: &Slot, ignored: &mut Vec<PathBuf>) -> Result<()> {
        let is_old = |path: &&PathBuf| {
            let original = self.main().join(path);
            // Whoever has made a link wants the files somewhere else. The next branch must not write there.
            let must_go = |target| self.place == Place::Used || target == original && !self.how.leaves_out(&original);
            fs::read_link(self.top.join(path)).is_ok_and(must_go) && self.is_within(path) && !is_tracked(index, path)
        };
        // Git does not name what is in a directory that it ignores as a whole.
        let old = Paths::new(slot.shared.iter().chain(&*ignored).filter(is_old));
        ignored.retain(|path| !old.0.contains(path));
        old.0.iter().try_for_each(|path| fsx::remove(&self.top.join(path)))
    }

    /// Links a directory or file to that of the main checkout, unless git would show the link as a change. Whoever
    /// commits such a link destroys what it leads to, as soon as the branch gets to the main checkout.
    pub(super) fn share(&self, path: &Path, report: &mut Report) -> Result<()> {
        let (original, link) = (self.main().join(path), self.top.join(path));
        if !(fsx::exists(&original) && self.is_within(path)) {
            return Ok(());
        }
        let mut note = |text: &str| report.notes.push(format!("{} {text}", path.display()));
        if !policy::can_be_shared(&original) {
            note("is not shared, because a package manager would change it for all checkouts at once");
            return Ok(());
        }
        // It may be in a submodule, which has an index and rules of its own.
        let top = link.ancestors().skip(1).find(|dir| fsx::exists(&dir.join(".git"))).unwrap_or(&self.top);
        let inside = link.strip_prefix(top).unwrap_or(path).to_path_buf();
        let index = self.repo().index_of(top)?;
        if inside.ancestors().skip(1).any(|dir| index.find(&git::to_git(dir)).is_some()) {
            note("was left out, because its submodule is not there");
            return Ok(());
        }
        if is_tracked(&index, &inside) {
            note("was left out, because git tracks files there; name what is in it under [files] share instead");
            return Ok(());
        }
        let found = fsx::meta(&link).ok().filter(|_| self.place == Place::Foreign);
        match &found {
            Some(found) if found.kind != Kind::Link => {
                note("is not shared with the main checkout, because there is one here already");
                return Ok(());
            }
            // Somebody has made the link for himself.
            Some(_) if !self.leads_to_main(&link) => return Ok(()),
            _ => {}
        }
        if top == self.top {
            // Not later, because we may be interrupted.
            self.repo().exclude_link(&inside);
        }
        if found.is_none() {
            put_link(&original, &link)?;
        }
        // On Windows, git sees a directory there, of which it may ignore everything but not the directory itself.
        let options = ["--exclude-standard", "--directory", "--no-empty-directory"];
        if !listing::others_among(top, std::slice::from_ref(&inside), &options)?.is_empty() {
            let rules = top.strip_prefix(&self.top).unwrap_or(top).join(".gitignore");
            let advice = format!(
                "add the line {} to {}",
                String::from_utf8_lossy(&git::exact_pattern(&inside)),
                rules.display()
            );
            if found.is_none() {
                fsx::remove(&link)?;
                note(&format!("was left out, because git would show the link as a new file; {advice}"));
            } else {
                note(&format!("is a link to the main checkout that git shows as a new file; {advice}"));
            }
        }
        Ok(())
    }

    /// Links again what is shared inside of paths that were removed.
    pub(super) fn share_again(&self, removed: &Paths, report: &mut Report) {
        let is_inside = |path: &&PathBuf| path.parent().is_some_and(|dir| removed.has(dir));
        for path in self.config().files.share.iter().filter(is_inside) {
            // Whatever there is to say about it was said before.
            self.share(path, &mut Report::default()).unwrap_or_else(|error| report.problem("shared files", &error));
        }
    }

    /// What is missing in the checkout because it could not be copied, and why. `wanted` is what it should have from the
    /// main checkout.
    pub(super) fn missed(&self, wanted: &Paths) -> BTreeMap<String, String> {
        let is_missing = |path: &Path| {
            let place = self.top.join(path);
            // An empty directory is left of one that could be read before.
            let has_none = !fsx::exists(&place) || fsx::list(&place).is_ok_and(|items| items.is_empty());
            // Without the directory above it, it was left out on purpose.
            has_none && place.parent().is_some_and(fsx::exists)
        };
        let missed = par::lock(&self.how.missed);
        let missed = missed.iter().filter_map(|(path, error)| Some((path.strip_prefix(self.main()).ok()?, error)));
        let missed = missed.filter(|(path, _)| wanted.has(path) && is_missing(path));
        missed.map(|(path, error)| (path.to_string_lossy().into_owned(), error.to_string())).collect()
    }

    /// Says what is [missing](Self::missed).
    pub(super) fn note_missed(&self, wanted: &Paths, report: &mut Report) {
        let (mut names, reasons): (Vec<String>, BTreeSet<String>) = self.missed(wanted).into_iter().unzip();
        let more = if names.len() > 3 { ", …" } else { "" };
        names.truncate(3);
        let note = format!(
            "cannot copy {}{more}: {}; what checkouts do not need can be named under [files] skip",
            names.join(", "),
            Vec::from_iter(reasons).join(", ")
        );
        if !names.is_empty() {
            report.notes.push(note);
        }
    }

    /// Says which of the copied links lead out of the checkout: what is there belongs to all checkouts. If something is
    /// built there, one would use what another has built, so the checkout does not get the link.
    /// `targets` are the build directories of Cargo in the main checkout.
    pub(super) fn check_links(&self, arrived: &[PathBuf], targets: &[PathBuf], report: &mut Report) -> Result<()> {
        let leads_out = |path: &&PathBuf| {
            let copy = self.top.join(path);
            fsx::meta(&copy).is_ok_and(|meta| meta.kind == Kind::Link)
                && canonical(&copy).is_ok_and(|place| !place.starts_with(&self.top))
        };
        // Settings are read and not written, and those in the list are shared on purpose.
        let is_expected =
            |path: &PathBuf| dotenv::is_env_file(&file_name(path)) || self.config().files.share.contains(path);
        let is_built = |path: &PathBuf| {
            let copy = self.top.join(path);
            class_of(&copy) == Class::Cache && policy::compares_times(&copy)
        };
        let shared = arrived.iter().filter(|path| !is_expected(path)).filter(leads_out).cloned();
        let (mut built, mut shared): (Vec<PathBuf>, Vec<PathBuf>) = shared.partition(is_built);
        // Somebody may have only a part of such a directory elsewhere, such as `target/debug` or `target/criterion`.
        let is_copy = |path: &&PathBuf| targets.contains(&self.main().join(path));
        for target in arrived.iter().filter(is_copy).filter(|path| cargo::is_target(&self.top.join(path))) {
            let links = outputs::relative(self.main(), &cargo::links(&self.main().join(target)));
            built.extend(links.into_iter().filter(|link| !is_expected(link)));
            let parts = fsx::list(&self.top.join(target)).unwrap_or_default().into_iter();
            let parts = parts.map(|part| target.join(part.name)).filter(|part| !is_expected(part));
            shared.extend(parts.filter(|part| leads_out(&part)));
        }
        built.iter().try_for_each(|path| self.repo().throw_away(&self.top.join(path)))?;
        report.note_files("not copied, because all checkouts would build into the directory behind this link", &built);
        if !shared.is_empty() {
            let names: Vec<_> = shared.iter().map(|path| path.to_string_lossy()).collect();
            report
                .notes
                .push(format!("shared with all checkouts, because it is a link that leads out: {}", names.join(", ")));
        }
        Ok(())
    }

    /// Repairs copied files that depend on their place. Only files in `arrived` are touched: what the main
    /// checkout ignores may be a tracked file here. For `differing` see [`Copied`].
    ///
    /// Returns databases that are missing now.
    pub(super) fn correct(
        &self,
        index: &Index,
        mut findings: Findings,
        arrived: &Paths,
        differing: Option<&[PathBuf]>,
        report: &mut Report,
    ) -> Result<Vec<PathBuf>> {
        let relative = |path: &Path| path.strip_prefix(self.main()).ok().map(Path::to_path_buf);
        // What is behind a link is not the copy but the original.
        let is_within = self.are_within();
        findings.retain(&|path| relative(path).is_some_and(|path| arrived.has(&path) && is_within(&path)));
        // The list of the team may have removed some.
        let is_there = |path: &PathBuf| fsx::exists(&self.top.join(path));
        let [others, programs, worktrees] = [&findings.remove, &findings.programs, &findings.worktrees]
            .map(|paths| paths.iter().filter_map(|path| relative(path)).filter(is_there).collect::<Vec<_>>());
        for path in others.iter().chain(&worktrees) {
            self.repo().throw_away(&self.top.join(path))?;
        }
        let why = "the path of the main checkout is compiled in; build it here";
        self.leave_out(index, &programs, arrived, why, report)?;
        report.note_files(
            "not copied, because it is a worktree of another repository; add one here if it is needed",
            &worktrees,
        );
        step("rewrite paths", || relocate::apply(&self.needles, &findings, &self.top))?;
        let databases: Vec<_> = findings.databases.iter().filter_map(|path| relative(path)).filter(is_there).collect();
        let missing = self.copy_sqlite(&databases, sqlite::PATIENCE, report);
        // An empty file would tell a script that the database is there.
        let mut empty = missing.iter().map(|path| self.top.join(path)).filter(|place| sqlite::is_vacant(place));
        empty.try_for_each(|place| fsx::remove(&place))?;
        let is_of_nx = |path: &PathBuf| path.parent().is_some_and(|dir| dir.ends_with(".nx/workspace-data"));
        let of_nx = databases.iter().filter(|path| is_of_nx(path) && !missing.contains(path));
        let of_nx: Vec<_> = of_nx.map(|path| self.top.join(path)).collect();
        if !of_nx.is_empty() && !procs::working_in(self.main()).is_empty() {
            step("nx", || self.forget_nx_tasks(&of_nx))?;
        }
        let targets = findings.cargo.iter().filter_map(|original| Some((original, self.top.join(relative(original)?))));
        for (original, target) in targets.filter(|(_, target)| cargo::is_target(target)) {
            step("repair cargo", || self.repair_cargo(&self.needles, &target, Some(original), differing))?;
        }
        Ok(missing)
    }

    /// Copies the databases that an earlier attempt could not copy.
    pub(super) fn copy_missing(&self, slot: &mut Slot, report: &mut Report) {
        slot.missing.retain(|path| self.is_within(path));
        // Whoever starts a program does not want to wait, and the next command tries again as well.
        let is_run = slot.runs.iter().any(|run| run.pid == std::process::id());
        let patience = if is_run { Duration::ZERO } else { sqlite::PATIENCE };
        slot.missing = self.copy_sqlite(&slot.missing, patience, report);
    }

    /// Copies SQLite databases that the checkout does not have. Returns those for which that is not possible now, for example
    /// because they are locked. `patience` is how long to wait for each of them.
    fn copy_sqlite(&self, paths: &[PathBuf], patience: Duration, report: &mut Report) -> Vec<PathBuf> {
        let (mut missing, mut leading_back) = (Vec::new(), Vec::new());
        for path in paths {
            let (original, copy) = (self.main().join(path), self.top.join(path));
            let copied = make_parent(&copy).and_then(|()| sqlite::copy(&original, &copy, self.how.clones, patience));
            if let Err(error) = copied {
                report.problem(&format!("{} was not copied", path.display()), &error);
                missing.push(path.clone());
            } else if self.is_of_user(path) && relocate::leads_back(&self.needles, &copy) {
                leading_back.push(path.clone());
            }
        }
        report.note_files(
            "copied with paths that lead to the main checkout, so programs may change files there; what checkouts do not \
             need can be named under [files] skip",
            &leading_back,
        );
        missing
    }

    /// Repairs a copied or moved build directory of Cargo.
    pub(super) fn repair_cargo(
        &self,
        needles: &Needles,
        target: &Path,
        original: Option<&Path>,
        differing: Option<&[PathBuf]>,
    ) -> Result<()> {
        cargo::links(target).iter().try_for_each(|link| fsx::remove(link))?;
        cargo::incremental(target).iter().try_for_each(|dir| self.repo().throw_away(dir))?;
        cargo::programs(target).iter().try_for_each(|path| fsx::remove(path))?;
        if differing.is_none() {
            cargo::forget_own(target, &self.top)?;
        }
        cargo::repair(needles, target, original, &self.top, differing.unwrap_or_default())
    }

    /// Nx records which tasks are running and waits for them, even if they run in another checkout.
    fn forget_nx_tasks(&self, databases: &[PathBuf]) -> Result<()> {
        const SCRIPT: &str = "const { DatabaseSync } = require('node:sqlite'); \
            for (const file of process.argv.slice(1)) new DatabaseSync(file).exec('DELETE FROM running_tasks')";
        let node = deps::find_program("node").map(std::process::Command::new);
        let done = node.is_some_and(|mut node| {
            node.args(["--no-warnings", "-e", SCRIPT]).args(databases).current_dir(&self.top).env(shell::NESTED, "1");
            node.output().is_ok_and(|output| output.status.success())
        });
        // Without the database Nx only forgets which results it has in its cache.
        if done { Ok(()) } else { databases.iter().try_for_each(|path| fsx::remove(path)) }
    }

    /// Gives files the times that build tools expect next to what they have built in the main checkout.
    ///
    /// Files that are the same get the same time, so that nothing is built again without need. All others
    /// must look newer than anything from there, or tools that compare times would take old results for
    /// up to date. For `before` see [`Self::time_of_new`].
    pub(super) fn align_times(&self, model: &Model, before: Option<&Index>) -> Result<()> {
        let now = fsx::now(&self.top)?;
        let index = submodules::files_of(self.repo(), &self.top)?;
        let changed = Mutex::new(HashMap::new());
        let there = model.index.as_ref();
        par::run(par::io_threads(), index.entries().chunks(512).collect(), |entries, _| {
            for entry in entries.iter().filter(|entry| entry.is_checked_out(index.mode(entry))) {
                let path = index.path(entry);
                let present = index.time_if_clean(entry, &self.top);
                let same = there.filter(|_| present.is_some()).and_then(|there| {
                    let other = there.find(path).filter(|other| there.oid(other) == index.oid(entry))?;
                    there.time_if_clean(other, self.main())
                });
                let time = same.unwrap_or_else(|| self.time_of_new(path, now, before));
                // Most files of a used checkout have been aligned before.
                let is_changed = present != Some(time) && fsx::set_mtime(&self.top.join(from_git(path)), time).is_ok();
                if is_changed && present.is_some() {
                    par::lock(&changed).insert(path, time);
                }
            }
        });
        self.align_dirs(model, &index);
        self.confirm(&index, &changed.into_inner().unwrap_or_default());
        Ok(())
    }

    /// Gives directories with the same files as in the main checkout the time that they have there. Cargo compares it.
    fn align_dirs(&self, model: &Model, index: &Index) {
        let Some(there) = &model.index else { return };
        // A build may depend on which files there are, tracked or not.
        let extended: HashSet<Vec<u8>> =
            model.untracked.iter().flat_map(|path| path.ancestors().skip(1)).map(git::to_git).collect();
        let (here, there) = (listings(index), listings(there));
        let is_same =
            |(dir, names): &(&&[u8], &BTreeSet<&[u8]>)| there.get(**dir) == Some(names) && !extended.contains(**dir);
        let same = here.iter().filter(is_same).map(|(dir, _)| from_git(dir));
        fsx::copy_dir_times(self.main(), &self.top, same.collect());
    }

    /// Gives the files that are new here the times of new versions. For `before` see [`Self::time_of_new`].
    pub(super) fn postdate(&self, before: Option<&Index>) -> Result<()> {
        let index = submodules::files_of(self.repo(), &self.top)?;
        // Git has just written them, or they are in a submodule that has come with the times of the main checkout.
        let is_new = |entry: &&Entry| {
            let is_other =
                |before: &Index| before.find(index.path(entry)).is_none_or(|last| before.oid(last) != index.oid(entry));
            index.mtime(entry) >= self.since || entry.is_checked_out(index.mode(entry)) && before.is_some_and(is_other)
        };
        let new: Vec<&[u8]> = index.entries().iter().filter(is_new).map(|entry| index.path(entry)).collect();
        if new.is_empty() {
            // To ask for the time would give the directory another one, which Cargo compares.
            return Ok(());
        }
        let now = fsx::now(&self.top)?;
        let changed: HashMap<&[u8], i128> =
            new.into_iter().map(|path| (path, self.time_of_new(path, now, before))).collect();
        par::run(par::io_threads(), changed.iter().collect(), |(path, time), _| {
            // Best effort: without it, only a build within the same second can go wrong.
            let _ = fsx::set_mtime(&self.top.join(from_git(path)), *time);
        });
        self.confirm(&index, &changed);
        Ok(())
    }

    /// Tells git that files have only got another time, which comes with the path of each. `index` says what is in them.
    fn confirm(&self, index: &Index, changed: &HashMap<&[u8], i128>) {
        let dirs: BTreeSet<&Path> = changed.keys().map(|path| index.repository_of(&from_git(path))).collect();
        for dir in dirs {
            let (top, above) = (self.top.join(dir), git::to_git(&dir.join("")));
            let known = |path: &[u8], oid: &[u8]| {
                let path = [&above[..], path].concat();
                let time = changed.get(&path[..])?;
                (index.oid(index.find(&path)?) == oid).then_some(*time)
            };
            // Best effort: without it, git reads all of these files again.
            let _ = self.repo().change_index(&top, |index| index::confirm(index, &top, known));
        }
    }

    /// The time for a file that is another version than the one in the index `before`.
    ///
    /// Most tools look for files that are newer than what they have built, and some compare only whole seconds. So a new
    /// version gets the start of the next second. But Python and Ruby on Rails only look whether size and second are the
    /// same as when they have compiled a file. An edit in the next second would escape them, so their files get the
    /// present time, unless the version before is of the same second. That can also be an edit in the main checkout that
    /// git does not know.
    fn time_of_new(&self, path: &[u8], now: i128, before: Option<&Index>) -> i128 {
        let must_differ = [&b".py"[..], b".pyi", b".rb"].iter().any(|end| path.ends_with(end));
        let time = if must_differ { now } else { fsx::second_after(now) };
        let edited = if must_differ { fsx::meta(&self.main().join(from_git(path))).ok() } else { None };
        let last = before.and_then(|index| Some(index.mtime(index.find(path)?)));
        let last = last.max(edited.map(|meta| meta.mtime));
        last.map_or(time, |last| time.max(fsx::second_after(last)))
    }
}

/// Directories in which git tracks files `before`, but none `after` that.
fn deserted(before: &Index, after: &Index) -> Paths {
    // Some file systems do not distinguish between upper and lower case.
    let lower = |dir: &PathBuf| dir.to_string_lossy().to_lowercase();
    let there: HashSet<String> = after.dirs().iter().map(lower).collect();
    Paths(before.dirs().into_iter().filter(|dir| !there.contains(&lower(dir))).collect())
}

/// What is at `place` except for the paths in `keep` and what is in them. A directory without any of them stands for all
/// that is in it.
fn all_but(place: &Path, keep: &BTreeSet<PathBuf>) -> Result<Vec<PathBuf>> {
    if keep.contains(place) {
        return Ok(Vec::new());
    }
    // What is in a directory comes right after it in the order of paths.
    let mut following = keep.range::<Path, _>((Bound::Excluded(place), Bound::Unbounded));
    if !following.next().is_some_and(|kept| kept.starts_with(place)) {
        return Ok(vec![place.to_path_buf()]);
    }
    let items = fsx::list(place).with_context(|| format!("cannot read {}", place.display()))?;
    let parts = items.iter().map(|item| all_but(&place.join(&item.name), keep)).collect::<Result<Vec<_>>>()?;
    Ok(parts.concat())
}

/// Deletes a directory, unless there is anything but directories in it. Never enters a link.
fn remove_empty(dir: &Path) {
    if fsx::meta(dir).is_ok_and(|meta| meta.kind == Kind::Dir) {
        fsx::list(dir).unwrap_or_default().iter().for_each(|item| remove_empty(&dir.join(&item.name)));
        let _ = fs::remove_dir(fsx::literal(dir));
    }
}

/// Bytes in a tree, counted until `limit` is reached.
fn size_of_tree(path: &Path, limit: u64) -> u64 {
    let total = AtomicU64::new(0);
    fsx::walk(path, |_, item| total.fetch_add(item.meta.size, Ordering::Relaxed) < limit);
    total.into_inner()
}

/// For each directory with tracked files, the names in it. Paths are in git's notation.
fn listings(index: &Index) -> HashMap<&[u8], BTreeSet<&[u8]>> {
    let mut found: HashMap<&[u8], BTreeSet<&[u8]>> = HashMap::new();
    for entry in index.entries() {
        let mut rest = index.path(entry);
        loop {
            let at = rest.iter().rposition(|b| *b == b'/');
            let (dir, name) = at.map_or((&rest[..0], rest), |at| (&rest[..at], &rest[at + 1..]));
            // Directories above are known if this one is.
            let is_known = !found.entry(dir).or_default().insert(name);
            if dir.is_empty() || is_known {
                break;
            }
            rest = dir;
        }
    }
    found
}
