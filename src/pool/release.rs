//! Takes checkouts back from their branches.

use super::chores::{is_forbidden, is_of_kind, kept_since};
use super::find::is_unfinished;
use super::{KEPT_DAYS, Pool, blank, has_moved_on, is_in_use};
use crate::fsx;
use crate::git::{self, Head};
use crate::path::{file_name, same};
use crate::policy::{Class, class_of};
use crate::prepare::is_tracked;
use crate::procs::{self, Process};
use crate::shell;
use crate::state::{Phase, Slot, is_marked, mark, now};
use crate::trace::step;
use crate::visitors::{Role, Visitors, is_deserted, names};
use crate::work::{self, Dirs};
use crate::{compose, containers, index, submodules};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// How a checkout is given back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Only if nobody works there and no server runs. The user has not asked for it, and might miss the server.
    Unasked,
    /// The same for an agent that does not need its worktree any more. Servers end if it has started all of them.
    Own,
    /// Only if nobody works there. Its servers end.
    Plain,
    /// In any case, and nothing ends. If something runs there, the checkout stays as it is, and only its branch becomes
    /// free.
    Forced,
}

/// What only one checkout had when it was given back.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Aside {
    /// What the checkout was called when somebody used it last, if that is known.
    pub name: Option<String>,
    /// Its preparation was interrupted, so it may be that nobody has got it and we have changed these files ourselves.
    #[serde(default)]
    pub is_partial: bool,
    /// Paths in the checkout of files that are kept.
    pub files: Vec<PathBuf>,
    /// Databases and volumes that were deleted, although somebody may have written there and nobody was asked. There are
    /// no files then, and it is enough to say this once.
    #[serde(default)]
    pub data: Vec<String>,
    /// The directory in which the files are now, with the same paths.
    #[serde(skip)]
    pub dir: PathBuf,
}

impl Aside {
    /// For whoever asks for the same name again, or gets the checkout next.
    pub fn note(&self) -> String {
        let name = self.name.as_ref().map(|name| format!(" of {name}")).unwrap_or_default();
        if !self.data.is_empty() {
            let (data, were) = (self.data.join(" and "), if self.data.len() == 1 { "was" } else { "were" });
            return format!("{data} of an earlier checkout{name}, in which somebody may have written, {were} deleted");
        }
        let origin = if self.is_partial { "interrupted preparation" } else { "earlier checkout" };
        format!("files from an {origin}{name} are kept for {KEPT_DAYS} days in {}", self.dir.display())
    }
}

/// The file with the description of what is kept in a directory.
pub(super) fn description_of(dir: &Path) -> PathBuf {
    dir.with_file_name(format!("{}.json", file_name(dir)))
}

/// What happened to a checkout that was given up.
#[derive(Debug)]
pub struct Released {
    /// The checkout as it was before.
    pub slot: Slot,
    pub name: String,
    /// The branch that was checked out, which need not be the one that the checkout was made for.
    pub branch: Option<String>,
    /// Its directory was not there any more.
    pub is_missing: bool,
    /// Work that git does not have. If there is any, the checkout stays as it is.
    pub work: Vec<String>,
    /// Programs that had to end.
    pub stopped: Vec<Process>,
    /// Who still uses the checkout, although it was deleted.
    pub left: Option<String>,
    pub aside: Option<Aside>,
    /// The branch was made for this checkout and nothing was committed to it, so it was deleted.
    pub is_branch_deleted: bool,
    /// Commits that have got a name in the main checkout, in words.
    pub commits: Vec<String>,
    /// Environment files of a worktree that stays. They lead to the ports and databases of the main checkout again.
    pub settings: Vec<PathBuf>,
    /// Names of the volumes of its Compose projects, which are deleted together with it.
    pub volumes: Vec<String>,
}

impl Released {
    /// What is lost together with the checkout, in words: its volumes, and those of its `databases` that count.
    pub(super) fn data(&self, databases: &[String]) -> Vec<String> {
        let databases = databases.iter().map(|name| format!("the database {name}"));
        databases.chain(self.volumes.iter().map(|name| format!("the volume {name}"))).collect()
    }
}

impl Pool {
    /// Takes a checkout back from its branch.
    pub fn release(&self, id: &str, request: Request) -> Result<Released> {
        let released = self.take_back(id, request)?;
        // Not earlier: the background process passes over checkouts that somebody has locked.
        self.tidy_later();
        Ok(released)
    }

    fn take_back(&self, id: &str, request: Request) -> Result<Released> {
        let _lock = self.store.lock_slot(id)?;
        let mut slot =
            self.read_locked(id)?.filter(is_in_use).with_context(|| format!("{id} was given back already"))?;
        self.ensure_complete(&slot)?;
        let mut released = self.before_release(&slot);
        if !(self.is_connected(&slot) || self.reconnect(&slot)) {
            self.ensure_lost(&slot)?;
            if request != Request::Forced && slot.is_used_elsewhere() {
                bail!(
                    "{} is missing here, but it was used in another container or on another machine\n\
                     If it is gone for good: agentree rm --force {}",
                    slot.path.display(),
                    self.word_for(&slot)
                );
            }
            released.is_missing = true;
            released.commits = self.save_or_advise(&slot)?;
            self.discard(slot)?;
            return Ok(released);
        }
        // Nobody could go on undisturbed in an adopted one: its settings change, and its databases are deleted.
        let guests = if request == Request::Forced && !slot.adopted {
            guests_of(&slot)
        } else {
            let options = if slot.adopted { "--purge --force" } else { "--force" };
            released.stopped = self.vacate(&slot, request, options)?;
            Vec::new()
        };
        // If something is left there, whoever asks for the branch again is told.
        let _ = self.bring_back(&mut slot);
        if slot.adopted {
            released.settings = self.site().put_back_settings(&slot)?;
            self.throw_away(slot)?;
            return Ok(released);
        }

        let found = step("look for work", || work::find(&self.repo, &slot.path))?;
        released.work = [found.work, guests.clone()].concat();
        match self.save_commits(&slot) {
            Ok(commits) => released.commits = commits,
            Err(error) => released.work.push(format!("commits that only it has: {error:#}")),
        }
        if released.work.is_empty() {
            self.give_up(&mut slot)?;
            self.remove_old_locks(&slot)?;
            // Before the branch goes: if a file cannot be replaced, whoever goes on here still commits to it.
            work::drop_copies(&self.repo, &slot.path, &found.copies)?;
            // This fails if another program uses git here. Then the files must still be where somebody expects them.
            self.detach(&slot)?;
            match step("keep files", || self.set_aside(&mut slot, Some(released.name.clone()), &found.ignored)) {
                Ok(aside) => released.aside = aside,
                // For example because they belong to another user.
                Err(error) => {
                    // Whoever goes on there needs those that were moved and could not go back.
                    slot.aside = self.store.load(id).and_then(|slot| slot.aside);
                    released.work.push(format!("files that only it has: {error:#}"));
                }
            }
        }
        if !released.work.is_empty() {
            self.keep(slot.clone())?;
            if guests.is_empty() {
                self.halt(&slot);
            }
            return Ok(released);
        }

        self.leave_branch(&slot, &mut released)?;
        self.recycle(slot, &found.ignored)?;
        Ok(released)
    }

    /// Deletes a checkout with everything in it. If the request is forced, it does not matter who works there.
    pub fn purge(&self, id: &str, request: Request) -> Result<Released> {
        let lock = self.store.lock_slot(id)?;
        let mut slot =
            self.read_locked(id)?.filter(is_in_use).with_context(|| format!("{id} was given back already"))?;
        let mut released = self.before_release(&slot);
        if slot.phase == Phase::Chosen && request == Request::Forced {
            // Nothing was changed for whoever was about to get it on another system. If there is work in it, it is of
            // somebody else.
            self.put_back(&slot)?;
            return Ok(released);
        }
        released.is_missing = !fsx::exists(&slot.path);
        if !(slot.is_begun() || released.is_missing || self.is_connected(&slot) || self.reconnect(&slot)) {
            self.ensure_lost(&slot)?;
            released.is_missing = true;
        }
        if let Some(other) = work::worktrees_inside(&self.repo, &slot.path).first()
            && !(slot.adopted || released.is_missing)
        {
            let place = shell::quoted(&other.to_string_lossy());
            bail!(
                "{} has another worktree in it\n\
                 To keep it: git worktree move {place} <new path>\n\
                 To delete it: git worktree remove {place}",
                released.name
            );
        }
        if !slot.adopted {
            // Before anything ends, because it can be a reason to leave everything as it is.
            released.commits = match self.save_or_advise(&slot) {
                // Whoever wants to delete a checkout that was kept knows what only it has, unless nobody has given it up.
                Err(_) if request == Request::Forced || slot.phase == Phase::Kept && !slot.is_missed() => Vec::new(),
                saved => saved?,
            };
        }
        let is_deleted = released.is_missing && !self.is_hidden(&slot) && !slot.is_used_elsewhere();
        if !is_deleted {
            if request == Request::Forced {
                let (ended, left) = Visitors::of(&slot).end(&slot);
                (released.stopped, released.left) = (ended, left.in_words(|_| true));
            } else {
                released.stopped = self.vacate(&slot, request, "--purge --force")?;
            }
        }
        if slot.adopted && !released.is_missing {
            released.settings = self.site().put_back_settings(&slot)?;
        } else if !slot.adopted && is_marked(&self.admin(id)) {
            // On a full disk, neither we nor git can write that down. The branch does no harm.
            if slot.is_begun() || self.give_up(&mut slot).is_ok() {
                let _ = self.leave_branch(&slot, &mut released);
            }
        }
        self.throw_away(slot)?;
        drop(lock);
        self.tidy_later();
        Ok(released)
    }

    /// Deletes a checkout that waits for a branch, unless somebody may miss something that is there.
    pub fn delete_unused(&self, id: &str) -> Result<()> {
        let lock = self.store.lock_slot(id)?;
        let slot = self.store.load(id).filter(Slot::is_unused);
        let slot = slot.with_context(|| format!("{id} is not unused any more"))?;
        let guests = guests_of(&slot);
        ensure!(guests.is_empty(), "{id} stays, with {}", guests.join(", "));
        self.discard(slot)?;
        let is_kept = self.store.load(id).is_some_and(|slot| slot.phase != Phase::Trash);
        drop(lock);
        self.tidy_later();
        ensure!(!is_kept, "{id} stays, because what is in it may be somebody's work; to see it: agentree ls");
        Ok(())
    }

    fn before_release(&self, slot: &Slot) -> Released {
        let branch = match self.head_of(slot) {
            // Until something is committed, a branch exists only in the checkout.
            Some(Head::Branch(branch)) if git::has_branch(&self.repo.main, &branch) => Some(branch),
            _ => None,
        };
        Released {
            slot: slot.clone(),
            name: self.name_of(slot),
            branch,
            is_missing: false,
            work: Vec::new(),
            stopped: Vec::new(),
            left: None,
            aside: None,
            is_branch_deleted: false,
            commits: Vec::new(),
            settings: Vec::new(),
            volumes: step("ask Docker", || containers::volumes_of(&compose::projects_of(slot))),
        }
    }

    /// Ends what was only left running in a checkout, and returns that. Fails if somebody may still need what runs there.
    /// `options` are those of `agentree rm` with which that does not matter.
    fn vacate(&self, slot: &Slot, request: Request, options: &str) -> Result<Vec<Process>> {
        let name = self.name_of(slot);
        let is_command = !matches!(request, Request::Unasked | Request::Own);
        let refusal = |why: String| {
            let word = self.word_for(slot);
            // With this option alone, everything goes on, and the checkout stays as well.
            let way = if options == "--force" { "without ending anything" } else { "anyway" };
            if is_command {
                anyhow!("{why}\nTo give it back {way}: agentree rm {options} {word}")
            } else {
                anyhow!("{why}\nTo give it back: agentree rm {word}")
            }
        };
        let visitors = step("look for processes", || Visitors::of(slot));
        let is_asked = request == Request::Plain || request == Request::Own && visitors.has_only_own_servers();
        let is_ended = |role| match role {
            Role::User => false,
            // On Windows, nobody can ask it to save its data and to end.
            Role::Server => is_asked && cfg!(unix),
            Role::Watcher => is_asked,
            Role::Helper | Role::Companion | Role::Runner => request != Request::Forced,
        };
        if let Some(users) = visitors.in_words(|role| !is_ended(role)) {
            let advice = if is_command { "\nIf nobody needs that any more, end it and try again." } else { "" };
            return Err(refusal(format!("{name} is in use by {users}{advice}")));
        }
        if let Some(why) = blind_spot(slot) {
            return Err(refusal(format!("cannot see from here whether somebody works in {name}, because {why}")));
        }
        let (ended, left) = visitors.end(slot);
        let Some(users) = left.in_words(|_| true) else { return Ok(ended) };
        let mut why = format!("{name} is still in use by {users}");
        if !ended.is_empty() {
            why += &format!("\nended: {}", names(&ended));
        }
        Err(refusal(why))
    }

    /// Writes down that a checkout is given up, and what is checked out in it. This comes before anything in it
    /// changes: if we fail or are interrupted, whoever goes on there finds the branch again, and the work is kept.
    fn give_up(&self, slot: &mut Slot) -> Result<()> {
        let head = git::head(&self.admin(&slot.id))?;
        if slot.left.is_none() || matches!(head, Head::Branch(_)) {
            slot.left = Some(head);
        }
        slot.phase = Phase::Kept;
        slot.used = now();
        self.store.save(slot)
    }

    /// Keeps a checkout for some time, but without its branch, which others can have now.
    pub(super) fn keep(&self, mut slot: Slot) -> Result<()> {
        self.give_up(&mut slot)?;
        // Git needs the branch to finish what somebody has begun, such as a merge.
        if !work::is_unfinished(&self.admin(&slot.id)) {
            self.detach(&slot)?;
        }
        Ok(())
    }

    /// Remembers a checkout whose directory is gone, for as long as one that was given up. Somebody may have moved it
    /// to a place where we do not find it, and goes on there.
    pub(super) fn miss(&self, slot: Slot) -> Result<()> {
        // Git deletes its entry together with the directory. If the one with all our checkouts is missing as well, git may
        // only have cleaned up. Other tools have one for each worktree, and delete it, too.
        let is_above_there = || slot.adopted || slot.path.parent().is_some_and(fsx::exists);
        // Both fail if a hook of git leads there and a sandbox protects it. Then the next `sweep` leads it back.
        if !is_marked(&self.admin(&slot.id)) && is_above_there() && self.discard(slot.clone()).is_ok() {
            return Ok(());
        }
        let _ = self.site().repair_hooks(&slot.path, true);
        self.halt(&slot);
        self.store.save(&Slot { phase: Phase::Kept, left: None, used: now(), ..slot })
    }

    /// Stops the containers of a checkout in the background.
    fn halt(&self, slot: &Slot) {
        if !slot.compose.is_empty() && self.ensure_made_here(&slot.key).is_ok() {
            let projects = compose::projects_of(slot);
            let args = [OsStr::new("halt")].into_iter().chain(projects.iter().map(OsStr::new));
            let _ = shell::in_background(&args.collect::<Vec<_>>());
        }
    }

    /// Gives commits a name that would be lost together with a checkout. Returns them in words.
    pub(super) fn save_commits(&self, slot: &Slot) -> Result<Vec<String>> {
        let (admin, mut saved) = (self.admin(&slot.id), Vec::new());
        if !is_marked(&admin) {
            return Ok(saved);
        }
        let mut commits = self.left_commits(&admin);
        // The commit of one that waits for a branch was there before.
        if slot.phase != Phase::Free
            && let Head::Detached(commit) = git::head(&admin)?
        {
            commits.push(commit);
        }
        for commit in commits {
            if let Some(name) = work::name_commit(&self.repo, &commit)? {
                saved.push(format!("a commit without a branch, as {name}"));
            }
        }
        if fsx::exists(&admin.join("modules")) {
            let _turn = submodules::turn(&self.repo)?;
            saved.extend(submodules::keep_commits(&self.repo, &admin, slot.begun)?);
        }
        Ok(saved)
    }

    /// The same for somebody who wants to be rid of the checkout.
    fn save_or_advise(&self, slot: &Slot) -> Result<Vec<String>> {
        let word = self.word_for(slot);
        let advise = |error| anyhow!("{error:#}\nTo delete it anyway: agentree rm --purge --force {word}");
        self.save_commits(slot).map_err(advise)
    }

    /// Commits that somebody has made in a checkout and then left, by checking out something else or going back, if nothing
    /// but the log of the checkout may lead to them. That is no file if references have the format reftable.
    fn left_commits(&self, admin: &Path) -> Vec<String> {
        let log = fs::read(admin.join("logs/HEAD")).unwrap_or_default();
        let log = String::from_utf8_lossy(&log);
        let moves = |line: &&str| line.split(' ').next() != line.split(' ').nth(1);
        let lines: Vec<&str> = log.lines().filter(moves).collect();
        let leaves = |line: &str| line.contains("\tcheckout: ") || line.contains("\treset: ");
        let left = lines.windows(2).filter(|pair| !leaves(pair[0]) && leaves(pair[1]));
        let left: Vec<&str> = left.filter_map(|pair| pair[1].split(' ').next()).collect();
        if left.is_empty() || !work::is_unnamed(&self.repo, &left.join("\n"), None) {
            return Vec::new();
        }
        // The log of a branch stays together with the branch.
        let known = submodules::logged(&self.repo.common);
        left.into_iter().filter(|commit| !known.contains(commit)).map(str::to_owned).collect()
    }

    /// A directory for the files of a checkout. It may have had some before, if its path is used again.
    pub(super) fn place_for_files(&self, id: &str) -> PathBuf {
        let kept = self.store.kept();
        let mut place = kept.join(id);
        for number in 2.. {
            if !fsx::exists(&place) && !fsx::exists(&description_of(&place)) {
                break;
            }
            place = kept.join(format!("{id}-{number}"));
        }
        place
    }

    /// Files that only this checkout has.
    fn own_files(&self, slot: &Slot, ignored: &[PathBuf]) -> Vec<PathBuf> {
        let dirs = Dirs::saved(&slot.path);
        let mut found = work::own_files(&self.repo, &slot.path, ignored, slot.sealed.into(), dirs);
        found.retain(|path| !self.is_from_us(slot, path));
        found
    }

    /// Whether nobody but us has written a file that git ignores.
    fn is_from_us(&self, slot: &Slot, path: &Path) -> bool {
        // After a change of Compose files, we may have changed settings again.
        self.site().has_settings_of_main(slot, path)
            || slot.is_partial() && work::is_left_over(&slot.path.join(path), &self.repo.main.join(path))
    }

    /// Whether there are files among those that git ignores that somebody has made or changed since the checkout was
    /// given out.
    pub(super) fn has_new_files(&self, slot: &Slot, ignored: &[PathBuf]) -> bool {
        let sealed = slot.finished.max(slot.sealed);
        !self.own_files(&Slot { sealed, ..slot.clone() }, ignored).is_empty()
    }

    /// Moves files that only this checkout has to a place where they are kept for some time. `name` tells whose they are.
    pub(super) fn set_aside(
        &self,
        slot: &mut Slot,
        name: Option<String>,
        ignored: &[PathBuf],
    ) -> Result<Option<Aside>> {
        let files = self.own_files(slot, ignored);
        let is_installed = |dir: &Path| class_of(&slot.path.join(dir)) == Class::Dependencies;
        if files.iter().any(|path| path.ancestors().any(is_installed)) {
            // Those packages are not complete any more, so the next branch gets them once more.
            slot.packages.clear();
        }
        self.move_aside(slot, name, files)
    }

    fn move_aside(&self, slot: &Slot, name: Option<String>, mut files: Vec<PathBuf>) -> Result<Option<Aside>> {
        // What is in a directory goes with it.
        files.sort();
        files.dedup_by(|inside, outside| inside.starts_with(outside));
        if files.is_empty() {
            return Ok(None);
        }
        let dir = self.place_for_files(&slot.id);
        let aside = Aside { name, is_partial: slot.is_partial(), files, dir, ..Aside::default() };
        self.describe(&aside)?;
        self.store.save(&Slot { aside: Some(file_name(&aside.dir)), ..slot.clone() })?;
        let moved = work::move_aside(&slot.path, &aside.files, &aside.dir);
        moved.inspect_err(|_| {
            // Whatever could not go back is still there.
            if !fsx::exists(&aside.dir) {
                let _ = fsx::remove(&description_of(&aside.dir));
            }
        })?;
        Ok(Some(aside))
    }

    /// Writes down what an earlier checkout had, for whoever comes later.
    pub(super) fn describe(&self, aside: &Aside) -> Result<()> {
        let kept = self.store.kept();
        fsx::ensure_dir(&kept).with_context(|| format!("cannot create {}", kept.display()))?;
        fsx::write_private(&description_of(&aside.dir), &serde_json::to_vec_pretty(aside)?)
    }

    /// Brings files back if we were interrupted while we set them aside. Returns what the user should know.
    pub(super) fn bring_back(&self, slot: &mut Slot) -> Option<String> {
        let dir = self.store.kept().join(slot.aside.take()?);
        let done = if fsx::exists(&dir) { fsx::fill(&dir, &slot.path) } else { Ok(true) };
        if matches!(done, Ok(true)) {
            let _ = fsx::remove(&description_of(&dir));
            return None;
        }
        let reason = done.err().map(|error| format!(" ({error:#})")).unwrap_or_default();
        let place = dir.display();
        Some(format!(
            "agentree was interrupted while it moved files; some are kept for {KEPT_DAYS} days in {place}{reason}"
        ))
    }

    /// Takes out of a checkout what an interrupted preparation has copied there, so that it can be copied again. Files that
    /// are different from those of the main checkout may be somebody's work, so they are set aside.
    pub(super) fn take_out_copies(&self, slot: &Slot) -> Result<Option<Aside>> {
        if slot.arriving.is_empty() {
            return Ok(None);
        }
        let index = submodules::files_of(&self.repo, &slot.path)?;
        // Since then, somebody may have given a file to git, or put a link in the place of a directory.
        let is_copy = |path: &&PathBuf| !is_tracked(&index, path) && fsx::is_within(&slot.path, path);
        let copies: Vec<PathBuf> = slot.arriving.iter().filter(is_copy).cloned().collect();
        let mut changed = work::unlike_main(&self.repo, &slot.path, &copies);
        changed.retain(|path| !self.site().has_settings_of_main(slot, path));
        let aside = self.move_aside(slot, Some(self.name_of(slot)), changed)?;
        copies.iter().try_for_each(|path| fsx::remove(&slot.path.join(path)))?;
        Ok(aside)
    }

    /// Files that were set aside and are still there, and lost data that nobody was told about yet.
    pub fn asides(&self) -> Vec<Aside> {
        let kept = self.store.kept();
        let read = |item: fsx::Item| {
            let dir = kept.join(item.name.to_str()?.strip_suffix(".json")?);
            let aside: Aside = serde_json::from_slice(&fs::read(kept.join(&item.name)).ok()?).ok()?;
            let is_there = |file: &PathBuf| fsx::has_files(&dir.join(file));
            let is_news = !aside.data.is_empty() || aside.files.iter().any(is_there);
            is_news.then_some(Aside { dir, ..aside })
        };
        fsx::list(&kept).unwrap_or_default().into_iter().filter_map(read).collect()
    }

    /// What to say to whoever gets a free checkout about files that were set aside there, if nobody has fetched them.
    pub(super) fn notes_about_files(&self, slot: &Slot) -> Vec<String> {
        self.asides().iter().map(Aside::note).filter(|note| slot.notes.contains(note)).collect()
    }

    /// Takes the branch out of a checkout. Deletes the branch if it was made for the checkout and nothing
    /// was committed to it.
    fn leave_branch(&self, slot: &Slot, released: &mut Released) -> Result<()> {
        let head = self.head_of(slot);
        let (Some(Head::Branch(branch)), Some(commit)) = (head, self.detach(slot)?) else {
            return Ok(());
        };
        let lease = slot.lease.as_ref();
        if !lease.is_some_and(|lease| lease.name == branch && lease.made_at.as_ref() == Some(&commit)) {
            return Ok(());
        }
        if self.spare_branch(slot).is_some() {
            released.is_branch_deleted = git::delete_branch(&self.repo.main, &branch, &commit);
        } else {
            let place = shell::quoted(&branch);
            let what = "commits that only the branch or its log leads to; to see them";
            released.commits.push(format!("{what}: git reflog show {place}"));
        }
        Ok(())
    }

    /// The branch that was made for a checkout, and the commit at which that was. `None` if the branch is of use without
    /// the checkout: it or its log may be all that leads to a commit.
    pub(super) fn spare_branch<'a>(&self, slot: &'a Slot) -> Option<(&'a str, &'a str)> {
        let lease = slot.lease.as_ref()?;
        let commit = lease.made_at.as_deref()?;
        let commits = format!("{commit}\n{}", work::past_commits(&self.repo, &lease.name).ok()?);
        (!work::is_unnamed(&self.repo, &commits, Some(&lease.name))).then_some((&lease.name, commit))
    }

    /// Deletes the branch that was made for a checkout, if nobody has committed anything to it.
    pub(super) fn forget_branch(&self, slot: &Slot) -> bool {
        self.spare_branch(slot).is_some_and(|(name, commit)| git::delete_branch(&self.repo.main, name, commit))
    }

    /// Whether a checkout leaves out other files than the main checkout, or has settings of its own.
    pub(super) fn is_special(&self, slot: &Slot) -> bool {
        let of_main = git::git_dir(&self.repo.main).unwrap_or_default();
        let differs = |name| fs::read(self.admin(&slot.id).join(name)).ok() != fs::read(of_main.join(name)).ok();
        ["info/sparse-checkout", "config.worktree"].into_iter().any(differs)
    }

    /// Checks out the branch again in a checkout that an agent has given back and that nobody else has got since. Returns
    /// the commit at which we have made it, or `None` if it is not there.
    pub(super) fn return_branch(&self, slot: &mut Slot) -> Option<String> {
        let last = slot.last.take().filter(|last| slot.phase == Phase::Free && last.agent.is_some())?;
        let Head::Detached(commit) = git::head(&self.admin(&slot.id)).ok()? else { return None };
        // It was deleted if nothing was committed to it. Otherwise this fails.
        let is_new = git::succeeds(&self.repo.main, &["branch", "--quiet", "--no-track", &last.name, &commit]);
        slot.left = Some(Head::Branch(last.name));
        let is_back = self.can_return(slot) && self.attach(slot).is_ok();
        if is_new { Some(commit) } else { last.made_at }.filter(|_| is_back)
    }

    /// Makes a clean checkout available to the next branch.
    fn recycle(&self, mut slot: Slot, ignored: &[PathBuf]) -> Result<()> {
        let admin = self.admin(&slot.id);
        let commit = match git::head(&admin)? {
            Head::Detached(commit) if !self.is_special(&slot) => commit,
            // The branch had no commits yet, so git could not switch from it to another one.
            _ => return self.discard(Slot { phase: Phase::Free, ..slot }),
        };
        let mut index = self.repo.index_of(&slot.path)?;
        if index.reveal(self.repo.is_sparse(&index)) {
            fsx::write_atomic(&admin.join("index"), &index.to_bytes()?)?;
        }
        let index = submodules::with_files(&self.repo, &slot.path, index);
        // Would tell the next user where the previous one has been.
        for name in ["logs/HEAD", "ORIG_HEAD", "FETCH_HEAD", "MERGE_MSG", "COMMIT_EDITMSG", "agentree"] {
            fsx::remove(&admin.join(name))?;
        }
        self.site().forget_edited_packages(&mut slot, &index, ignored);
        slot.last = slot.lease.take();
        for list in [&mut slot.problems, &mut slot.notes, &mut slot.history] {
            list.clear();
        }
        slot.runs.clear();
        slot.ports.clear();
        slot.leftovers.extend(compose::projects_of(&slot));
        slot.compose.clear();
        slot.arriving.clear();
        slot.missing.clear();
        slot.left = None;
        slot.commit = Some(commit);
        slot.index = Some(index.id_of_contents());
        slot.spent = true;
        slot.phase = Phase::Free;
        slot.used = now();
        self.store.save(&slot)
    }

    /// Puts the databases and containers of a checkout into the trash, as if they were a checkout of their own. So another
    /// branch can have this one before they are deleted, and it does not matter how often we are interrupted. The checkout
    /// begins anew: its next databases and containers have other names, all steps are done again, and whatever it gets is
    /// made on this system.
    pub(super) fn part_with_services(&self, slot: &mut Slot) -> Result<()> {
        let id = slot.id.clone() + &slot.suffix();
        let tag = std::mem::take(&mut slot.tag);
        let key = std::mem::replace(&mut slot.key, self.store.key()?);
        slot.leftovers.append(&mut slot.compose);
        // Whoever comes to the same directory can have a project with this name, too.
        slot.leftovers.retain(|name| *name != compose::usual_name(&slot.path));
        let done = std::mem::take(&mut slot.done);
        slot.writes.clear();
        let has_no_databases = slot.databases.is_empty() && slot.other_databases.is_empty() && slot.redis.is_empty();
        if has_no_databases && slot.leftovers.is_empty() {
            return Ok(());
        }
        let path = self.repo.trash().join(&id);
        self.store.save(&Slot {
            phase: Phase::Trash,
            key,
            tag,
            done,
            databases: std::mem::take(&mut slot.databases),
            other_databases: std::mem::take(&mut slot.other_databases),
            redis: std::mem::take(&mut slot.redis),
            leftovers: std::mem::take(&mut slot.leftovers),
            ..blank(id, path)
        })?;
        self.store.save(slot)?;
        fsx::remove(&self.store.record(&slot.id))
    }

    /// Deletes a checkout, unless there may be something in it that somebody needs. Then it stays, and that is written
    /// down. Every other way to delete one is for people who ask for exactly that, or for what we have just made
    /// ourselves.
    pub(super) fn discard(&self, mut slot: Slot) -> Result<()> {
        if self.is_renamed(&slot) {
            // Not before the one with the new name.
            return Ok(());
        }
        // If nothing has to be repaired, nothing changes: that would count as a sign that somebody needs the checkout.
        let is_there =
            fsx::exists(&slot.path) && (self.is_connected(&slot) || self.reconnect(&slot) || self.is_ours(&slot));
        let leave = |slot: &Slot| self.leave_to_user(slot.clone()).map(|()| false);
        let is_useless = match slot.phase {
            // Somebody has committed or staged something there, so they may have moved it.
            Phase::Free if !is_there && self.has_work_in_git(&slot) => leave(&slot)?,
            Phase::Kept => self.has_expired(&slot, is_there, kept_since())?,
            _ if !is_there => true,
            // Its files stay where they are.
            _ if slot.adopted => true,
            Phase::Free => self.clear(&mut slot)?,
            // What git cannot read may be anything.
            _ => self.clear(&mut slot).or_else(|_| leave(&slot))?,
        };
        if !is_useless {
            return Ok(());
        }
        if !slot.adopted {
            self.save_commits(&slot)?;
        }
        self.throw_away(slot)
    }

    /// Whether git knows of work in a free checkout: something else is checked out there than when it was given back, or
    /// something is staged.
    fn has_work_in_git(&self, slot: &Slot) -> bool {
        let admin = self.admin(&slot.id);
        let succeeds = |args: &[&str]| git::run_at(&admin, args).is_ok();
        // After a crash, there may be no commit any more.
        let has_commit = || succeeds(&["rev-parse", "--quiet", "--verify", "HEAD^{commit}"]);
        let has_new_head = || git::head(&admin).is_ok_and(|head| has_moved_on(slot, &head));
        // If git cannot tell, it counts as work.
        let is_staged = || !succeeds(&["diff-index", "--quiet", "--cached", "HEAD"]);
        is_marked(&admin) && has_commit() && (has_new_head() || is_staged())
    }

    /// Whether nobody has touched work any more `since` a time, in nanoseconds since 1970, and it can go without a loss of
    /// commits or of another worktree. Otherwise it is kept for as long again.
    fn has_expired(&self, slot: &Slot, is_there: bool, since: i128) -> Result<bool> {
        let has_worktree = || !work::worktrees_inside(&self.repo, &slot.path).is_empty();
        let is_used = is_there && (work::has_changed(&slot.path, since)? || has_worktree());
        let is_needed = is_used || self.save_commits(slot).is_err();
        if is_needed {
            self.store.save(&Slot { used: now(), ..slot.clone() })?;
        }
        Ok(!is_needed)
    }

    /// Moves files to safety that somebody has put into a checkout that belongs to nobody: it waits for a branch, or it
    /// was not completed. If there is other work in it, it is theirs from now on, and the result is false.
    pub(super) fn clear(&self, slot: &mut Slot) -> Result<bool> {
        let leave = |slot: &Slot| self.leave_to_user(slot.clone()).map(|()| false);
        let found = if slot.is_partial() {
            // Whoever has started us there wants to go on there, and so do our own git commands.
            let is_here = same(&slot.path, &self.repo.here);
            if !is_here && fsx::list(&slot.path)?.iter().all(|item| item.name == ".git") {
                return Ok(true);
            }
            self.complete_entry(slot)?;
            if is_here || !is_deserted(&slot.path) {
                return leave(slot);
            }
            let known = slot.lease.as_ref().and_then(|lease| lease.commit.clone().or_else(|| lease.made_at.clone()));
            // Without the prefix, a tag of the same name would win.
            let commit = known.unwrap_or_else(|| format!("refs/heads/{}", slot.name()));
            work::find_in_begun(&self.repo, &slot.path, &commit)?
        } else {
            work::find(&self.repo, &slot.path)?
        };
        let head = git::head(&self.admin(&slot.id))?;
        if !found.work.is_empty() || has_moved_on(slot, &head) || self.save_commits(slot).is_err() {
            return leave(slot);
        }
        let name = slot.lease.as_ref().map(|lease| &*lease.name).or(slot.last_name()).map(str::to_owned);
        match self.set_aside(slot, name, &found.ignored) {
            Ok(None) => Ok(true),
            Ok(Some(aside)) => {
                // For whoever gets it next, which may take several attempts.
                slot.notes.push(aside.note());
                self.store.save(slot).map(|()| true)
            }
            // Files of another user. To try it again later would be in vain.
            Err(error) if is_forbidden(&error) => leave(slot),
            Err(error) => Err(error),
        }
    }

    /// Makes git's entry for a checkout like any other, so that we can look at the files, if we were interrupted while
    /// we renamed both, or while git made them for us.
    fn complete_entry(&self, slot: &Slot) -> Result<()> {
        let admin = self.admin(&slot.id);
        if let Some(before) = &slot.before {
            // This fails if it was the last thing that we have done.
            let _ = fsx::rename(&self.admin(before), &admin);
            ensure!(is_marked(&admin), "git has no entry for {}", slot.path.display());
            self.connect(&slot.id, &slot.path)?;
        }
        if is_unfinished(slot, &admin) {
            mark(&admin)?;
            fsx::remove(&admin.join("locked"))?;
        }
        self.remove_old_locks(slot)?;
        let file = admin.join("index");
        if !fsx::exists(&file) {
            // Git need not read those files that are copies.
            let mut index = self.repo.index_of(&self.repo.main)?;
            index.reveal(self.repo.is_sparse(&index));
            index::describe_clone(&mut index, &self.repo.main, &slot.path);
            fsx::write_atomic(&file, &index.to_bytes()?)?;
            git::run_at(&admin, &["read-tree", "-i", "-m", "HEAD"])?;
        }
        Ok(())
    }

    /// Gives up a checkout with everything in it. A background process does the slow part.
    pub(super) fn throw_away(&self, slot: Slot) -> Result<()> {
        let leftovers = [&compose::projects_of(&slot)[..], &slot.leftovers[..]].concat();
        let (compose, problems) = (Vec::new(), Vec::new());
        let mut discarded = Slot { phase: Phase::Changing, used: now(), compose, leftovers, problems, ..slot.clone() };
        let is_full = match self.store.save(&discarded) {
            Err(error) if is_of_kind(&error, &[ErrorKind::StorageFull, ErrorKind::QuotaExceeded]) => true,
            saved => saved.map(|()| false)?,
        };
        discarded.path = self.hide(&slot)?;
        if slot.is_begun() {
            // Nobody has got it yet, so the branch that was made for it is not needed either.
            self.forget_branch(&slot);
        }
        if is_full && !slot.adopted {
            // Nothing can be written down before there is room again.
            fsx::remove(&discarded.path)?;
        }
        // Not earlier: nobody looks after discarded checkouts before the next one is made, and that would fail as
        // long as git thinks that the branch is checked out here.
        discarded.phase = Phase::Trash;
        self.store.save(&discarded)
    }

    /// Takes a discarded checkout out of sight. Returns where its files are now. What is not ours stays.
    fn hide(&self, slot: &Slot) -> Result<PathBuf> {
        if slot.adopted {
            return Ok(slot.path.clone());
        }
        self.site().repair_hooks(&slot.path, true)?;
        let trash = self.repo.trash();
        // On a full disk, even that may fail.
        let _ = fsx::ensure_dir(&trash);
        let mut files = trash.join(&slot.id);
        // On another volume this fails, and the directory is deleted where it is.
        if fsx::exists(&slot.path) && self.is_ours(slot) && fsx::rename(&slot.path, &files).is_err() {
            files.clone_from(&slot.path);
        }
        if slot.phase == Phase::Changing {
            // We make the directory before git begins. If there is something in it, this does nothing.
            let _ = fs::remove_dir(&slot.path);
        }
        let admin = self.admin(&slot.id);
        let is_finished = is_marked(&admin);
        if !is_finished && !is_unfinished(slot, &admin) {
            return Ok(files);
        }
        // Somebody may have moved the checkout with `git worktree move`. Git itself would not delete an entry that
        // it has not finished.
        let has_moved = |top: PathBuf| {
            !same(&top, &slot.path) && (fsx::exists(&top.join(".git")) || fsx::exists(&admin.join("locked")))
        };
        let is_moved = is_finished && git::top_of(&admin).is_some_and(has_moved);
        // In one step, because git stops when it finds half an entry.
        if !is_moved && fsx::rename(&admin, &trash.join(format!("{}.git", slot.id))).is_err() {
            fsx::remove(&admin)?;
        }
        Ok(files)
    }
}

/// Why nobody can tell from here whether somebody works in a checkout. `None` if that can be told.
pub(super) fn blind_spot(slot: &Slot) -> Option<&'static str> {
    if procs::is_blind() {
        return Some("this is a sandbox");
    }
    slot.is_used_elsewhere().then_some("it was used in another container or on another machine")
}

/// Who is in a checkout or may be there, in words.
fn guests_of(slot: &Slot) -> Vec<String> {
    let guests = step("look for processes", || Visitors::of(slot)).in_words(|_| true);
    let hidden = blind_spot(slot).map(|_| "programs that cannot be seen from here".to_owned());
    guests.map(|guests| format!("{guests} in it")).into_iter().chain(hidden).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::git::testing::repo;
    use crate::git::{Repo, run};
    use crate::path::canonical;
    use crate::state::{Store, testing};

    fn pool(main: &Path) -> Pool {
        let repo = Repo::find(main).unwrap();
        fs::create_dir(repo.state_dir()).unwrap();
        let (store, root) = (Store::new(repo.state_dir()), repo.main.clone());
        Pool { repo, config: Config::default(), store, root }
    }

    #[test]
    fn work_does_not_expire_as_long_as_another_worktree_is_inside() {
        let dir = repo(&[("a.txt", "")]);
        let pool = pool(dir.path());
        for place in ["trees/x", "trees/x/inner"] {
            run(&pool.repo.main, &["worktree", "add", "-q", place]).unwrap();
        }
        let path = canonical(&pool.repo.main.join("trees/x")).unwrap();
        let slot = Slot { path, phase: Phase::Kept, ..testing::slot("x") };
        // Nothing has changed since then.
        let has_expired = || pool.has_expired(&slot, true, i128::MAX).unwrap();
        assert!(!has_expired());
        fs::remove_dir_all(slot.path.join("inner")).unwrap();
        assert!(has_expired());
    }

    /// There can be another checkout at the same path before that.
    #[test]
    fn nothing_replaces_what_nobody_was_told_yet() {
        let dir = repo(&[("a.txt", "")]);
        let pool = pool(dir.path());
        for name in ["one", "two"] {
            let (data, dir) = (vec![name.to_owned()], pool.place_for_files("x"));
            pool.describe(&Aside { data, dir, ..Aside::default() }).unwrap();
        }
        assert_eq!(pool.asides().len(), 2);
    }
}
