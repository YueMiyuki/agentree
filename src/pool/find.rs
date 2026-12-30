//! Finds checkouts: by the names that people use for them, and where they are if somebody has moved them.

use super::chores::is_busy_elsewhere;
use super::release::blind_spot;
use super::{DAY, KEPT_DAYS, Pool, blank, is_in_use};
use crate::fsx::{self, Kind};
use crate::git::{self, Head};
use crate::lock::Lock;
use crate::path::{along, canonical, file_name, normalize, same};
use crate::shell::{self, THEN, quoted};
use crate::state::{Lease, Phase, Slot, UNFINISHED, is_marked, mark, now};
use crate::visitors::has_git;
use crate::{submodules, work};
use anyhow::{Context as _, Result, bail, ensure};
use std::cell::OnceCell;
use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// A file in git's entry for a worktree that a copy of the repository has [left behind](Pool::left_behind).
pub(super) const LEFT: &str = "agentree/left.json";

impl Pool {
    /// The branch that is checked out in a checkout.
    pub fn branch_of(&self, slot: &Slot) -> Option<String> {
        match git::head(&self.admin(&slot.id)) {
            Ok(Head::Branch(branch)) => Some(branch),
            _ => None,
        }
    }

    /// What is checked out in a checkout. After it was given up, that is what was checked out before.
    pub fn head_of(&self, slot: &Slot) -> Option<Head> {
        match git::head(&self.admin(&slot.id)) {
            Ok(Head::Branch(branch)) => Some(Head::Branch(branch)),
            head => slot.left.clone().or(head.ok()),
        }
    }

    /// The name under which people know a checkout: its branch, or else what was asked for.
    pub fn name_of(&self, slot: &Slot) -> String {
        match self.head_of(slot) {
            Some(Head::Branch(branch)) => branch,
            _ => slot.name().to_owned(),
        }
    }

    /// How to write this checkout in a command, so that no other one is meant.
    pub fn word_for(&self, slot: &Slot) -> String {
        let name = self.name_of(slot);
        let is_clear = self.find(&name).is_some_and(|found| found.id == slot.id) && self.is_for_name(slot, &name);
        quoted(if is_clear { &name } else { &slot.id })
    }

    /// The checkout that somebody means by a branch, a name or a path.
    pub fn find(&self, name: &str) -> Option<Slot> {
        self.meant_by(name).into_iter().next()
    }

    /// All checkouts that somebody could mean by a branch, a name or a path, the most likely one first.
    pub fn meant_by(&self, name: &str) -> Vec<Slot> {
        let slots = self.slots();
        let mut found = self.called(&slots, name);
        let path = Path::new(name);
        // Any other word is a path only if it leads to the top of a checkout. If a branch `docs` has none, nobody means
        // the checkout that they are in, although there is a directory of that name.
        let is_path = path.is_absolute()
            || matches!(
                path.components().next(),
                Some(Component::CurDir | Component::ParentDir | Component::Prefix(_))
            );
        let place = place(path);
        let is_there = |slot: &&Slot| {
            place.as_ref().is_some_and(|place| *place == slot.path || is_path && place.starts_with(&slot.path))
        };
        let used: Vec<&Slot> = slots.iter().filter(|slot| is_in_use(slot)).collect();
        let by_id = used.iter().copied().find(|slot| slot.id == name);
        // A checkout may be inside of another one.
        let by_path = used.iter().copied().filter(is_there).max_by_key(|slot| slot.path.as_os_str().len());
        for slot in by_id.into_iter().chain(by_path) {
            if !found.iter().any(|known| known.id == slot.id) {
                found.push(slot.clone());
            }
        }
        found
    }

    /// The checkout that waits for a branch and that somebody means by its id or its path.
    pub fn unused(&self, word: &str) -> Option<Slot> {
        self.slots().into_iter().find(|slot| slot.is_unused() && is_exactly(slot, word))
    }

    /// The ready checkout that was given out under a name, whatever is checked out there now.
    pub fn given_to(&self, name: &str) -> Option<Slot> {
        let is_it = |slot: &Slot| slot.phase == Phase::Ready && slot.name() == name && fsx::exists(&slot.path);
        self.slots().into_iter().rev().find(is_it)
    }

    /// The checkouts that go by a name, the most likely one first. The branch that is checked out counts more than the
    /// name under which a checkout was given out: whoever works there may have switched to another branch.
    pub(super) fn called(&self, slots: &[Slot], name: &str) -> Vec<Slot> {
        let known = OnceCell::new();
        let is_branch = || *known.get_or_init(|| git::has_branch(&self.repo.main, name));
        let rank = |slot: &Slot| {
            let head = self.head_of(slot);
            let is_on = head == Some(Head::Branch(name.to_owned()));
            // If it has gone on to another branch, the name belongs to the branch, unless that was only renamed.
            let is_named = || {
                slot.lease.as_ref().is_some_and(|lease| lease.name == name)
                    && (slot.is_begun() || !matches!(head, Some(Head::Branch(_))) || !is_branch())
            };
            if !is_in_use(slot) || !(is_on || is_named()) {
                None
            } else if slot.phase == Phase::Kept {
                Some(2)
            } else {
                Some(if is_on { 0 } else { 1 })
            }
        };
        // Of two that were used in the same second, the one with the higher number is newer.
        let mut found: Vec<(u8, &Slot)> = slots.iter().rev().filter_map(|slot| Some((rank(slot)?, slot))).collect();
        found.sort_by_key(|(rank, slot)| (*rank, Reverse(slot.used)));
        found.into_iter().map(|(_, slot)| slot.clone()).collect()
    }

    /// Whether a checkout that goes by a name is the one for whoever asks for that name. It may stand for a branch and
    /// for its commit, and nobody who wants the one can use the other.
    pub(super) fn is_for_name(&self, slot: &Slot, name: &str) -> bool {
        let is_for_commit = slot.lease.as_ref().is_some_and(|lease| lease.commit.is_some())
            && !matches!(self.head_of(slot), Some(Head::Branch(_)));
        !is_for_commit || !git::has_branch(&self.repo.main, name)
    }

    /// Finds its feet after somebody has moved or copied the repository, or if this system has not seen it here before.
    pub(super) fn arrive(&self) -> Result<()> {
        let _choosing = self.store.lock()?;
        let Some(home) = self.store.outdated_home(&self.repo.common)? else {
            return Ok(());
        };
        if let Some(original) = self.store.original_of(&home)? {
            self.part_from(&original)?;
            // Not earlier: if we are interrupted, the next command has to begin again.
            return self.store.move_in(&self.repo.common, None);
        }
        let main = self.repo.main.to_string_lossy();
        for slot in self.store.all() {
            if self.is_connected(&slot) {
                // Git may have repaired it before us, but then only its own link, not those of submodules.
                let _ = submodules::reconnect(&self.repo, &slot.path);
            }
            let mut slot = self.follow(&slot).unwrap_or(slot);
            // Others look into the registry to see which ports are in use.
            self.has_ports(&slot);
            if let Some(known) = slot.variables.get_mut(shell::MAIN).filter(|known| **known != main) {
                *known = main.clone().into_owned();
                self.store.save(&slot)?;
            }
        }
        // Not earlier: if we are interrupted, the next command has to begin again.
        self.store.move_in(&self.repo.common, Some(home))
    }

    /// Makes this copy of a repository independent. Everything outside of it that it knows belongs to the original. Its
    /// checkouts are those that were copied together with it.
    fn part_from(&self, original: &Path) -> Result<()> {
        let (mut ours, mut others, mut lines) = (Vec::new(), Vec::new(), Vec::new());
        for slot in self.store.all() {
            let name = is_in_use(&slot).then(|| self.name_of(&slot));
            // Where the original knows a checkout, it is that of the original, unless we are in its place.
            let in_place = self.is_connected(&slot).then(|| slot.path.clone());
            let is_copied = |path: &PathBuf| !same(path, &slot.path) && self.is_at(&slot, path);
            let Some(path) = in_place.or_else(|| self.moved_along(&slot).into_iter().find(is_copied)) else {
                self.leave_behind(&slot)?;
                others.extend(name);
                continue;
            };
            // Nobody else has to wait until this one is in order.
            if let Err(error) = self.connect(&slot.id, &path) {
                lines.push(format!("{error:#}"));
            }
            // The new databases need all steps as well.
            fsx::remove(&self.store.record(&slot.id))?;
            self.store.save(&copied(slot, path))?;
            ours.extend(name);
        }
        fsx::remove(&self.repo.trash())?;
        for (branches, what) in [
            (ours, "have the settings of the original until you run agentree new for them"),
            (others, "were not copied"),
        ] {
            if !branches.is_empty() {
                lines.push(format!("the checkouts of these branches {what}: {}", branches.join(", ")));
            }
        }
        if !self.orphans().is_empty() {
            lines.push("if the original is gone, its checkouts can go on here; to see how: agentree ls".to_owned());
        }
        if !lines.is_empty() {
            let (place, lines) = (original.display(), lines.join("\n"));
            eprintln!("this repository is a copy; the original was last seen in {place}\n{lines}");
        }
        Ok(())
    }

    /// Forgets a checkout that only the original has. What git knows about it stays for some months: it may be the only
    /// place that leads to staged versions of files.
    fn leave_behind(&self, slot: &Slot) -> Result<()> {
        let admin = self.admin(&slot.id);
        if is_marked(&admin) {
            let description = admin.join(LEFT);
            // If we were interrupted, git does not know the branch any more.
            if is_in_use(slot) && !slot.is_begun() && !fsx::exists(&description) {
                let left = slot.left.clone().or(git::head(&admin).ok());
                let text = serde_json::to_vec_pretty(&Slot { phase: Phase::Kept, left, ..slot.clone() })?;
                fsx::write_private(&description, &text)?;
            }
            // If git fails, the entry is damaged, or was copied while somebody changed it. It keeps what there is.
            let _ = self.save_commits(slot);
            let _ = self.detach(slot);
            // Git counts the months from the last change of this file.
            let _ = fsx::touch(&admin.join("index"));
            // Git names this path when it does not give out the branch, because of a rebase for example.
            fsx::write_atomic(&admin.join("gitdir"), &git::link("", &admin.join("not copied/.git")))?;
        } else if is_unfinished(slot, &admin) {
            fsx::remove(&admin)?;
        }
        self.store.forget(&slot.id)
    }

    /// What was known about a checkout when this copy has left it to the original.
    pub(super) fn left_behind(&self, id: &str) -> Option<Slot> {
        Slot::read(&self.admin(id).join(LEFT))
    }

    /// Checkouts that were left to the original, if they lead nowhere, or here because we are in its place. If the
    /// original is gone, somebody may want to go on with them.
    pub fn orphans(&self) -> Vec<Slot> {
        let is_orphan = |slot: &Slot| {
            git::git_dir(&slot.path).is_ok_and(|entry| fsx::is_gone(&entry) || same(&entry, &self.admin(&slot.id)))
        };
        let entries = fsx::children(&self.repo.common.join("worktrees"));
        entries.iter().filter_map(|entry| self.left_behind(&file_name(entry))).filter(is_orphan).collect()
    }

    /// What to say about one of [these](Self::orphans).
    pub fn about_orphan(&self, slot: &Slot) -> String {
        let [main, path] = [&self.repo.main, &slot.path].map(|path| quoted(&path.to_string_lossy()));
        format!(
            "a checkout of {} in {} belongs to the repository from which this one was copied. If that is gone for good: \
             git -C {main} worktree repair {path}{THEN}agentree adopt {path}",
            self.name_of(slot),
            slot.path.display()
        )
    }

    /// All checkouts. Those that somebody has moved are found again.
    pub fn slots(&self) -> Vec<Slot> {
        self.store.all().into_iter().map(|slot| self.follow(&slot).unwrap_or(slot)).collect()
    }

    /// Fails if somebody else has made checkouts here, for example root in a container. Only that user can read what is known
    /// about them, and to everybody else it would look as if there were none.
    pub(super) fn ensure_readable(&self) -> Result<()> {
        let is_denied =
            |file: &PathBuf| fs::File::open(file).is_err_and(|error| error.kind() == ErrorKind::PermissionDenied);
        // On Windows, that can also mean that somebody replaces the file at this moment.
        let denied: Vec<PathBuf> = self.store.files().filter(|file| cfg!(unix) && is_denied(file)).collect();
        let Some(first) = denied.first() else { return Ok(()) };
        let tops = denied.iter().map(|file| self.root.join(file.file_stem().unwrap_or_default()));
        // Git has made files for them in many places of its directory.
        let places = tops.chain([self.repo.common.clone()]).map(|place| quoted(&place.to_string_lossy()));
        bail!(
            "you may not read {}; perhaps another user has made this checkout, such as root in a container\n\
             To make everything yours: sudo chown -R \"$(id -u)\" {}",
            first.display(),
            places.collect::<Vec<_>>().join(" ")
        )
    }

    /// Tells about checkouts whose descriptions cannot be read. Nobody would look for work in them otherwise.
    pub fn about_unreadable(&self) -> Vec<String> {
        let about = |file: &PathBuf| {
            let place = self.root.join(file.file_stem().unwrap_or_default());
            match fs::read(file) {
                Err(error) => format!("cannot read {}: {error}", file.display()),
                Ok(_) => format!(
                    "{} is damaged, so agentree knows nothing about the checkout in {}; to go on with it: agentree adopt {}",
                    file.display(),
                    place.display(),
                    quoted(&place.to_string_lossy())
                ),
            }
        };
        self.store.unreadable().iter().map(about).collect()
    }

    /// Looks for a checkout that is not at its path, or was not when we last looked, and writes down where it is now.
    fn follow(&self, slot: &Slot) -> Option<Slot> {
        let is_there = self.is_ours(slot) && !slot.is_missed();
        if is_there || slot.phase == Phase::Trash {
            return None;
        }
        let path = if is_waiting(slot) { slot.path.clone() } else { self.find_moved(slot)? };
        if self.is_renamed(slot) {
            return None;
        }
        // Whoever has the lock knows better what happens to it.
        let _lock = self.store.try_lock_slot(&slot.id).ok()??;
        if self.store.load(&slot.id).as_ref() != Some(slot) {
            return None;
        }
        self.connect(&slot.id, &path).ok()?;
        // Nobody moves a free checkout alone that they do not need.
        let is_taken = slot.phase == Phase::Free && !same(&path, &slot.path) && !self.moved_along(slot).contains(&path);
        let phase = if slot.is_missed() { Phase::Ready } else { slot.phase };
        let moved = Slot { path, phase, ..slot.clone() };
        let saved = if is_taken {
            // That does not mean that there is work of its last branch in it.
            self.leave_to_user(Slot { last: None, ..moved })
        } else {
            self.store.save(&moved)
        };
        saved.ok()?;
        self.store.load(&slot.id)
    }

    /// Whether we were interrupted while we renamed a checkout. Then its files may have the new name already, and they
    /// need git's entry even if that still has the old one.
    pub(super) fn is_renamed(&self, slot: &Slot) -> bool {
        let is_next = |other: &Slot| other.phase == Phase::Changing && other.before.as_ref() == Some(&slot.id);
        self.store.all().iter().any(is_next)
    }

    /// Where a checkout is now that somebody has moved, perhaps together with the main checkout.
    fn find_moved(&self, slot: &Slot) -> Option<PathBuf> {
        let admin = self.admin(&slot.id);
        if !is_known(slot, &admin) {
            return None;
        }
        // This is where `git worktree move` writes it down.
        let noted = git::top_of(&admin);
        let near: BTreeSet<&Path> =
            [slot.path.parent(), Some(&*self.root), self.repo.main.parent()].into_iter().flatten().collect();
        let beside = near.into_iter().flat_map(|dir| {
            let items = fsx::list(dir).unwrap_or_default().into_iter();
            items.filter(|item| item.meta.kind == Kind::Dir).map(|item| dir.join(item.name))
        });
        self.moved_along(slot).into_iter().chain(noted).chain(beside).find(|dir| self.is_at(slot, dir))
    }

    /// Where git's directory of the repository was, as far as we know.
    fn homes(&self) -> Vec<PathBuf> {
        let home = self.store.home().ok().flatten();
        home.into_iter().flat_map(|home| home.before.into_iter().chain([home.path])).collect()
    }

    /// Where a checkout is if somebody has moved it together with the repository.
    fn moved_along(&self, slot: &Slot) -> Vec<PathBuf> {
        self.homes().iter().map(|home| along(&slot.path, home, &self.repo.common)).collect()
    }

    /// Whether `top` is a certain checkout of ours: it leads to git's entry for that, or to where that was before
    /// somebody has moved the repository. Another repository may be there now that has a checkout with the same id.
    fn is_at(&self, slot: &Slot, top: &Path) -> bool {
        let admin = self.admin(&slot.id);
        let was_there =
            |entry: &Path| self.homes().iter().any(|home| same(entry, &home.join("worktrees").join(&slot.id)));
        let is_of_other = |entry: &Path| git::top_of(entry).is_some_and(|other| same(&other, top));
        is_known(slot, &admin)
            && git::git_dir(top).is_ok_and(|entry| same(&entry, &admin) || was_there(&entry) && !is_of_other(&entry))
    }

    /// Whether a checkout that was given up can simply go on: its files are complete, and its branch is still where it
    /// was.
    pub(super) fn can_return(&self, slot: &Slot) -> bool {
        if slot.is_partial() || !(self.is_connected(slot) || self.reconnect(slot)) {
            return false;
        }
        let admin = self.admin(&slot.id);
        match (git::head(&admin), &slot.left) {
            (Ok(Head::Detached(commit)), Some(Head::Branch(branch))) if was_detached(&admin) => {
                let tip = git::commit_of(&self.repo.main, &format!("refs/heads/{branch}"));
                // It is here if somebody else gets the checkout back at this moment.
                let is_free = || self.checkouts_of(branch).all(|top| same(&top, &slot.path));
                tip.is_ok_and(|tip| tip == commit) && is_free()
            }
            (head, _) => head.is_ok(),
        }
    }

    /// Removes the locks of a git that was killed in a checkout. No other git could work there as long as they exist.
    pub(super) fn remove_old_locks(&self, slot: &Slot) -> Result<()> {
        // The last one belongs to the newer format of references.
        let names = ["HEAD.lock", "index.lock", "reftable/tables.list.lock"];
        let locks = names.map(|name| self.admin(&slot.id).join(name));
        let times = || locks.each_ref().map(|lock| fsx::meta(lock).ok().map(|meta| meta.ctime));
        let before = times();
        if before.iter().any(Option::is_some) {
            // Git needs them for a moment only, unless it waits for a hook or for the message of a commit.
            std::thread::sleep(Duration::from_millis(500));
            // Nobody has got a checkout that was not completed, so only whoever prepares it uses git there.
            let is_elsewhere = if slot.is_begun() { is_busy_elsewhere(slot) } else { slot.is_used_elsewhere() };
            if times() == before && !has_git(&slot.path) && !is_elsewhere {
                locks.iter().try_for_each(|lock| fsx::remove(lock))?;
            }
        }
        Ok(())
    }

    /// Checks out the branch of a checkout again that was given up, without touching files. If that is not possible,
    /// returns what there is to say.
    pub(super) fn attach(&self, slot: &mut Slot) -> Result<Option<String>> {
        self.remove_old_locks(slot)?;
        if !self.can_return(slot) {
            let branch = self.name_of(slot);
            // Who asks for the branch from now on does not mean this one.
            slot.lease = slot.lease.take().map(|lease| Lease { name: slot.id.clone(), ..lease });
            return Ok(Some(format!(
                "{branch} has gone on somewhere else, so no branch is checked out here; to start one: \
                 git switch -c <name>"
            )));
        }
        let admin = self.admin(&slot.id);
        if let (Head::Detached(_), Some(Head::Branch(branch))) = (git::head(&admin)?, &slot.left)
            && was_detached(&admin)
        {
            git::run_at(&admin, &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")])?;
        }
        Ok(None)
    }

    /// Makes git forget which branch is checked out. The files stay as they are. Returns the commit, unless the branch
    /// has none yet.
    pub(super) fn detach(&self, slot: &Slot) -> Result<Option<String>> {
        self.remove_old_locks(slot)?;
        let admin = self.admin(&slot.id);
        let commit = git::run_at(&admin, &["rev-parse", "--quiet", "--verify", "HEAD^{commit}"]).ok();
        if let (Some(commit), Head::Branch(_)) = (&commit, git::head(&admin)?) {
            git::run_at(&admin, &["update-ref", "--no-deref", "HEAD", commit])?;
        }
        Ok(commit)
    }

    /// Whether the directory and git's entry for it refer to each other, and are those that we have made. If not, git
    /// commands in the directory might change something else.
    pub fn is_connected(&self, slot: &Slot) -> bool {
        let admin = self.admin(&slot.id);
        is_marked(&admin)
            && git::git_dir(&slot.path).is_ok_and(|dir| same(&dir, &admin))
            && git::top_of(&admin).is_some_and(|top| same(&top, &slot.path))
    }

    /// Whether what is at the path of a checkout is the worktree that we know, even if we were interrupted.
    pub(super) fn is_ours(&self, slot: &Slot) -> bool {
        let Ok(entry) = git::git_dir(&slot.path) else {
            // Git makes the directory first.
            return is_unfinished(slot, &self.admin(&slot.id));
        };
        let id = file_name(&entry);
        // The entry goes last when we rename or delete a checkout.
        same(&entry, &self.admin(&id))
            && (id == slot.id || slot.before == Some(id))
            && (!fsx::exists(&entry) || is_known(slot, &entry))
    }

    /// Whether a checkout may exist although it cannot be seen from here: its volume is not mounted, or we are in a
    /// container that has only some of the directories. If git has forgotten it as well, that counts only for as long as
    /// somebody may want to go on there.
    pub fn is_hidden(&self, slot: &Slot) -> bool {
        let Err(error) = fs::symlink_metadata(&slot.path) else {
            return false;
        };
        let is_deleted = || {
            slot.within.as_ref().is_some_and(|(dir, number)| {
                // Below the directory, something else may be mounted in the place of the checkout.
                fsx::number(dir).as_ref() == Some(number) && fsx::is_on_one_volume(dir, &slot.path)
            })
        };
        let admin = self.admin(&slot.id);
        // This is how somebody tells git that a worktree is not always there. While git makes one for us, the lock is ours.
        let is_locked = || fsx::exists(&admin.join("locked")) && !is_unfinished(slot, &admin);
        // The directory above it may be another one because somebody has copied the project to another disk.
        let is_unused = || slot.phase == Phase::Free || now().saturating_sub(slot.used) > KEPT_DAYS * DAY;
        let is_forgotten = || !is_known(slot, &admin) && is_unused();
        slot.phase != Phase::Trash
            && (error.kind() != ErrorKind::NotFound || is_locked() || !is_deleted() && !is_forgotten())
    }

    /// Whether a checkout is no longer at its path: somebody has deleted or moved it, or there is something else now.
    pub fn is_lost(&self, slot: &Slot) -> bool {
        if !fsx::exists(&slot.path) {
            return !self.is_hidden(slot);
        }
        let is_there = git::git_dir(&slot.path).is_ok_and(|entry| fsx::exists(&entry));
        is_there && !self.is_ours(slot) && !self.is_cut_off(slot)
    }

    /// Fails if a checkout may exist although it cannot be seen from here.
    pub(super) fn ensure_visible(&self, slot: &Slot) -> Result<()> {
        if !self.is_hidden(slot) {
            return Ok(());
        }
        let force = if blind_spot(slot).is_some() { "--force " } else { "" };
        bail!(
            "{} cannot be seen from here. Is its volume not mounted, or is this a container?\n\
             If it is gone for good: agentree rm --purge {force}{}",
            slot.path.display(),
            quoted(&slot.id)
        );
    }

    /// Fails if a checkout that cannot be used is not simply gone.
    pub(super) fn ensure_lost(&self, slot: &Slot) -> Result<()> {
        self.ensure_visible(slot)?;
        if self.is_cut_off(slot) {
            // The callers have tried this in vain. The error says why.
            self.connect(&slot.id, &slot.path)?;
        }
        if self.is_forgotten(slot) {
            let context = || format!("git has forgotten {}, and it cannot be connected again", slot.path.display());
            self.restore(slot).with_context(context)?;
        }
        ensure!(
            self.is_lost(slot),
            "{} no longer belongs to this repository. Move it away, then try again",
            slot.path.display()
        );
        Ok(())
    }

    /// Whether a checkout is ours, but it and the repository do not refer to each other any more, because somebody has moved
    /// or copied one of them.
    fn is_cut_off(&self, slot: &Slot) -> bool {
        let admin = self.admin(&slot.id);
        // If it leads to something else, the checkout may belong to another clone now, or somebody else was faster.
        let leads_nowhere = || git::git_dir(&slot.path).is_ok_and(|entry| fsx::is_gone(&entry));
        let is_ours = self.is_at(slot, &slot.path) || is_known(slot, &admin) && leads_nowhere();
        is_ours && !git::is_copy(&slot.path, &admin) || is_waiting(slot)
    }

    /// Repairs these references.
    pub(super) fn reconnect(&self, slot: &Slot) -> bool {
        (self.is_cut_off(slot) || self.is_forgotten(slot) && self.restore(slot).is_ok())
            && self.connect(&slot.id, &slot.path).is_ok()
            && self.is_connected(slot)
    }

    /// Whether git has deleted its entry for a checkout that is there. It does that with the entries of all directories that
    /// it does not find if somebody asks for it, for example in a container that has only the repository.
    fn is_forgotten(&self, slot: &Slot) -> bool {
        slot.phase != Phase::Changing && self.is_ours(slot) && fsx::is_gone(&self.admin(&slot.id))
    }

    /// Makes such an entry again. What was staged is lost.
    fn restore(&self, slot: &Slot) -> Result<()> {
        let _turn = Lock::take(&self.repo.state_dir().join("worktrees.lock"))?;
        // The entry gets its name when it is complete.
        let draft = self.repo.state_dir().join("entry");
        fsx::remove(&draft)?;
        // Whoever has just picked it for a branch has changed nothing yet.
        let lease = slot.lease.as_ref().filter(|_| slot.phase != Phase::Chosen);
        let commit = lease.map_or(&slot.commit, |lease| &lease.commit);
        let (how, start) = match slot.left.clone().or(commit.clone().map(Head::Detached)) {
            Some(Head::Detached(commit)) => ("--detach", commit),
            // The branch may have gone on since the checkout was given up.
            Some(Head::Branch(name)) => ("--detach", format!("refs/heads/{name}@{{{}}}", slot.used)),
            None => self.ensure_not_checked_out(slot.name()).map(|()| ("--force", slot.name().to_owned()))?,
        };
        let args = ["worktree", "add", "--quiet", "--force", "--no-checkout", how].map(OsStr::new);
        git::run(&self.repo.main, &[&args[..], &[draft.as_os_str(), OsStr::new(&start)]].concat())?;
        let entry = git::git_dir(&draft)?;
        git::run_at(&entry, &["read-tree", "HEAD"])?;
        mark(&entry)?;
        fsx::rename(&entry, &self.admin(&slot.id))?;
        fsx::remove(&draft)?;
        eprintln!("git had forgotten the checkout in {}; it is connected again", slot.path.display());
        Ok(())
    }

    /// Makes a checkout and git's entry for it refer to each other, wherever they are now. Git could do that as well,
    /// but from a copy of the repository it would also change the checkouts of the original.
    pub(super) fn connect(&self, id: &str, top: &Path) -> Result<()> {
        let admin = self.admin(id);
        // One that leads there already may be relative on purpose.
        if !git::top_of(&admin).is_some_and(|known| same(&known, top)) {
            fsx::write_atomic(&admin.join("gitdir"), &git::link("", &top.join(".git")))?;
        }
        if !git::git_dir(top).is_ok_and(|entry| same(&entry, &admin)) {
            git::lead(top, &admin)?;
        }
        submodules::reconnect(&self.repo, top)
    }
}

/// What is known about the checkout at `path`, which was copied from the one `known` to the original. Its files stay as
/// they are, but nothing outside of it belongs to it yet.
pub(super) fn copied(known: Slot, path: PathBuf) -> Slot {
    let is_prepared = matches!(known.phase, Phase::Ready | Phase::Kept);
    let original = known.copied.clone().unwrap_or_else(|| Box::new(known.clone()));
    Slot {
        adopted: known.adopted,
        phase: known.phase,
        // Whoever works in the original does not work here.
        lease: known.lease.map(|lease| Lease { holder: None, agent: None, places: Vec::new(), ..lease }),
        last: known.last,
        spent: known.spent,
        left: known.left,
        commit: known.commit,
        index: known.index,
        packages: known.packages,
        sealed: known.sealed,
        begun: known.begun,
        finished: known.finished,
        missing: known.missing,
        shared: known.shared,
        aside: known.aside,
        copied: Some(original),
        arriving: known.arriving,
        history: known.history,
        problems: if is_prepared { vec![UNFINISHED.to_owned()] } else { Vec::new() },
        used: known.used,
        ..blank(known.id, path)
    }
}

/// Whether a word means this checkout whatever is checked out there: it is its id, or a path that leads to its top.
pub(super) fn is_exactly(slot: &Slot, word: &str) -> bool {
    slot.id == word || place(Path::new(word)).is_some_and(|place| place == slot.path)
}

/// The place that a path leads to, even if there is nothing.
fn place(path: &Path) -> Option<PathBuf> {
    let path = std::path::absolute(path).ok()?;
    let in_parent = || Some(canonical(path.parent()?).ok()?.join(path.file_name()?));
    canonical(&path).ok().or_else(in_parent).or_else(|| Some(normalize(&path)))
}

/// Whether a copied checkout still leads to the original, because it was not possible to write to it.
fn is_waiting(slot: &Slot) -> bool {
    let is_left = |entry: PathBuf| file_name(&entry) == slot.id && git::is_copy(&slot.path, &entry);
    slot.copied.is_some() && git::git_dir(&slot.path).is_ok_and(is_left)
}

/// Whether it was us who have taken the branch out of a worktree that has none. Git does that as well, for a rebase.
fn was_detached(admin: &Path) -> bool {
    !work::is_unfinished(admin) || fsx::exists(&admin.join(LEFT))
}

/// Whether git's entry for a worktree is still the one that we know.
pub(super) fn is_known(slot: &Slot, entry: &Path) -> bool {
    is_marked(entry) || is_unfinished(slot, entry)
}

/// Whether we were interrupted while git made a worktree for us. Until it has our mark, it is locked.
pub(super) fn is_unfinished(slot: &Slot, entry: &Path) -> bool {
    let is_locked =
        || fs::read_to_string(entry.join("locked")).is_ok_and(|text| text.trim_end() == "added with --lock");
    slot.phase == Phase::Changing && is_locked()
}
