//! Looks after checkouts that nobody uses at the moment: what was interrupted, moved, deleted by hand, given back or
//! forgotten.

use super::release::Aside;
use super::{DAY, FREE_DAYS, KEPT_DAYS, PATIENCE, Pool, Released, Request, is_in_use};
use crate::dotenv::Postgres;
use crate::fsx;
use crate::git;
use crate::listing::Listing;
use crate::path::file_name;
use crate::ports::Registry;
use crate::procs::{self, Place};
use crate::state::{Lease, Phase, Slot, draft_in, is_marked, now};
use crate::trace::step;
use crate::visitors::is_deserted;
use crate::work::{self, Dirs};
use crate::{config, containers, db, shell, submodules};
use anyhow::{Context, Result, ensure};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// For how many seconds a subagent that has stopped may be told to go on in its checkout.
const SECOND_THOUGHTS: u64 = 10 * 60;

impl Pool {
    /// Finds checkouts that were interrupted, moved or deleted by hand.
    pub(super) fn sweep(&self) {
        for slot in self.slots() {
            if self.is_hidden(&slot) {
                continue;
            }
            if slot.phase == Phase::Kept && !fsx::exists(&slot.path) {
                // Whoever has missed it may have been in a sandbox that protects git's hooks.
                let _ = self.site().repair_hooks(&slot.path, true);
            }
            let is_lost = self.is_lost(&slot);
            let is_due = match slot.phase {
                Phase::Chosen | Phase::Changing => !is_busy_elsewhere(&slot),
                Phase::Ready => is_lost,
                // Those that we miss already were deleted in some other way than with git.
                Phase::Kept => is_lost && (is_expired(&slot) || !slot.is_missed() && !is_marked(&self.admin(&slot.id))),
                // One with other files than the main checkout is of no use.
                Phase::Free => is_lost || self.is_special(&slot),
                Phase::Trash => false,
            };
            if !is_due {
                continue;
            }
            // Somebody who works on it has the lock.
            let Ok(Some(_lock)) = self.store.try_lock_slot(&slot.id) else {
                continue;
            };
            let is_same = self.store.load(&slot.id).is_some_and(|current| current == slot);
            if !is_same || !is_lost && !is_deserted(&slot.path) {
                continue;
            }
            // Tried again next time.
            let _ = match slot.phase {
                Phase::Chosen if !is_lost => self.put_back(&slot),
                Phase::Ready | Phase::Kept if !is_expired(&slot) => self.miss(slot),
                _ => self.discard(slot),
            };
        }
    }

    /// Starts a background process if there is something for it to do.
    pub(super) fn tidy_later(&self) {
        let slots = self.store.all();
        let has_chore = self.next_chore(&slots, &HashSet::new()).is_some() || !self.trash().is_empty();
        if has_chore || !self.abandoned(&slots).is_empty() || !self.left_by_agents(&slots).is_empty() {
            // It goes through all checkouts, and does not know the session.
            let mut tops = slots.iter().map(|slot| &*slot.path).chain([&*self.repo.main]);
            let flag = (!tops.all(self.repo.runs_code)).then_some(OsStr::new("--no-code"));
            let args: Vec<&OsStr> = [OsStr::new("tidy"), self.repo.main.as_os_str()].into_iter().chain(flag).collect();
            let _ = shell::in_background(&args);
        }
    }

    /// How many checkouts there are beyond the number that the configuration allows.
    fn excess(&self, slots: &[Slot]) -> usize {
        // Those whose directory is gone take no space, and somebody may bring them back.
        let count = slots.iter().filter(|slot| is_in_use(slot) && fsx::exists(&slot.path)).count();
        count.saturating_sub(self.config.slots)
    }

    /// Does what takes long and nobody waits for. One thing that cannot be done keeps none of the others.
    pub fn tidy(&self) -> Result<()> {
        let mut tried: HashSet<(String, Phase)> = HashSet::new();
        let emptied = loop {
            let emptied = {
                let Some(_cleaning) = self.store.try_lock_cleaning()? else {
                    return Ok(());
                };
                if tried.is_empty() {
                    self.release_abandoned();
                }
                while let Some(slot) = self.next_chore(&self.store.all(), &tried) {
                    // Whoever keeps the lock for longer knows better what to do with it.
                    if let Some(_lock) = self.store.lock_slot_within(&slot.id, PATIENCE)? {
                        // On a full disk, not even the reason for a failure can be written down.
                        let _ = self.do_chore(&slot.id);
                    }
                    tried.insert((slot.id, slot.phase));
                }
                self.empty_trash()
            };
            // Others leave their work to us as long as we have the lock.
            let is_done = self.next_chore(&self.store.all(), &tried).is_none();
            if is_done && (emptied.is_err() || self.trash().is_empty()) {
                break emptied;
            }
        };
        if let Ok(time) = fsx::now(&self.root) {
            // Whoever still needs one has made it less than a minute ago.
            fsx::remove_probes(&self.root, time - 60 * 1_000_000_000);
        }
        self.delete_old_files().and(emptied)
    }

    /// The most useful thing to do: somebody may be waiting for a checkout, but nobody for a deletion.
    /// `tried` are checkouts that we have done already, each with the phase that it was in.
    fn next_chore(&self, slots: &[Slot], tried: &HashSet<(String, Phase)>) -> Option<Slot> {
        let is_done = |slot: &Slot| tried.contains(&(slot.id.clone(), slot.phase));
        let is_due = |slot: &&Slot| is_chore(slot) && !is_done(slot) && !self.is_hidden(slot);
        slots.iter().filter(is_due).min_by_key(|slot| slot.phase == Phase::Trash || is_expired(slot)).cloned()
    }

    fn do_chore(&self, id: &str) -> Result<()> {
        let Some(mut slot) = self.store.load(id).filter(is_chore) else {
            return Ok(());
        };
        // First, because containers may still write files. If that fails, Docker is not running, and neither are they.
        let removed = self.clear_out(&mut slot);
        let done = match slot.phase {
            Phase::Trash => self.delete(slot, removed),
            _ if is_expired(&slot) && !is_deserted(&slot.path) => Ok(()),
            // If that fails, it is tried again later. Nobody has to do anything about it.
            _ if is_expired(&slot) => self.discard(slot).or(Ok(())),
            // This puts what could not be removed into the trash.
            _ => self.renew(&slot),
        };
        match (done, self.store.load(id)) {
            // Tried again next time.
            (Err(error), Some(slot)) => self.store.save(&Slot { problems: vec![format!("{error:#}")], ..slot }),
            _ => Ok(()),
        }
    }

    /// Directories that were taken out of checkouts. Whole checkouts are deleted together with what belongs
    /// to them.
    fn trash(&self) -> Vec<PathBuf> {
        let items = fsx::list(&self.repo.trash()).unwrap_or_default().into_iter();
        let is_part = |name: &OsStr| !fsx::exists(&self.store.file(&name.to_string_lossy()));
        items.filter(|item| is_part(&item.name)).map(|item| self.repo.trash().join(item.name)).collect()
    }

    fn empty_trash(&self) -> Result<()> {
        self.trash().iter().map(|path| self.destroy(path)).fold(Ok(()), Result::and)
    }

    /// Deletes something that is ours. If there are files of other users in it, only these are left, in a place where
    /// `ls` finds them and nobody tries again.
    fn destroy(&self, path: &Path) -> Result<()> {
        let place = self.store.undeletable();
        let set_apart = || {
            let moved = fsx::ensure_dir(&place).and_then(|()| fsx::rename(path, &place.join(file_name(path))));
            // On another volume it stays where it is, and nobody should look for it here.
            moved.inspect_err(|_| drop(fs::remove_dir(&place)))
        };
        match fsx::remove(path) {
            Err(error) if is_forbidden(&error) && set_apart().is_ok() => Ok(()),
            result => result,
        }
    }

    /// The checkouts of subagents that have stopped and that nobody has told to go on.
    fn left_by_agents(&self, slots: &[Slot]) -> Vec<Slot> {
        // Not at once even if there are too many: another hook may be about to send the subagent back to work.
        let patience = if self.excess(slots) > 0 { SECOND_THOUGHTS / 10 } else { SECOND_THOUGHTS };
        let is_left = |slot: &&Slot| {
            slot.phase == Phase::Ready
                && is_worth_a_look(slot)
                && now().saturating_sub(slot.used) > patience
                && slot.lease.as_ref().and_then(Lease::stop).is_some()
                && slot.users().next().is_none()
        };
        slots.iter().filter(is_left).cloned().collect()
    }

    /// Whether nobody has done anything in a checkout since it was made for a branch.
    fn is_untouched(&self, slot: &Slot) -> Result<bool> {
        let made_at = slot.lease.as_ref().and_then(|lease| lease.made_at.clone());
        if self.branch_of(slot).as_deref() != Some(slot.name()) || git::commit_of(&slot.path, "HEAD").ok() != made_at {
            return Ok(false);
        }
        let found = work::find(&self.repo, &slot.path)?;
        // The report of an agent may be in a file that git ignores.
        Ok(found.work.is_empty() && !self.has_new_files(slot, &found.ignored))
    }

    /// Whether a checkout can go because there are too many. One whose session somebody may resume stays until there are more
    /// than twice as many as the configuration allows: without it, the session would go on in the main checkout.
    fn is_surplus(&self, slot: &Slot, excess: usize) -> bool {
        excess > self.config.slots || excess > 0 && !may_be_resumed(slot)
    }

    /// If there are more checkouts than the configuration allows, those whose agent is gone, in the order in which they go.
    fn abandoned(&self, slots: &[Slot]) -> Vec<Slot> {
        let excess = self.excess(slots);
        let is_it = |slot: &&Slot| self.is_surplus(slot, excess) && is_worth_a_look(slot) && is_abandoned(slot);
        let mut abandoned: Vec<Slot> = slots.iter().filter(is_it).cloned().collect();
        abandoned.sort_by_key(|slot| (may_be_resumed(slot), slot.used));
        abandoned
    }

    /// Gives up checkouts that nobody needs any more, unless somebody stands in them: those of subagents that have
    /// stopped without a result, and, if there are more than the configuration allows, those whose agent is gone and
    /// has left no uncommitted work.
    fn release_abandoned(&self) {
        for slot in self.left_by_agents(&self.store.all()) {
            self.release_if(slot, |slot| self.is_untouched(slot).unwrap_or(false));
        }
        for slot in self.abandoned(&self.store.all()) {
            let excess = self.excess(&self.store.all());
            if !self.is_surplus(&slot, excess) {
                return;
            }
            // Somebody may miss what an agent has written to its database. But every run of tests writes there, so this
            // must not keep any number of checkouts.
            let (are_too_many, written) = (excess > self.config.slots, self.written_databases(&slot));
            let released = self.release_if(slot, |slot| {
                let has_work = work::find(&self.repo, &slot.path).map_or(true, |found| !found.work.is_empty());
                !has_work && (are_too_many || written.is_empty())
            });
            let Some(released) = released.filter(|released| released.work.is_empty()) else { continue };
            let data = released.data(&written);
            if !data.is_empty() {
                // Whoever asks for the same name again is told.
                let (name, dir) = (Some(released.name), self.place_for_files(&released.slot.id));
                let _ = self.describe(&Aside { name, data, dir, ..Aside::default() });
            }
        }
    }

    /// Gives up a checkout if it is still a worktree of this repository, nobody stands in it and nobody needs what is
    /// there. Otherwise remembers that we have looked.
    fn release_if(&self, slot: Slot, is_useless: impl Fn(&Slot) -> bool) -> Option<Released> {
        let is_left = self.is_connected(&slot) && is_deserted(&slot.path) && is_useless(&slot);
        let released = is_left.then(|| self.release(&slot.id, Request::Unasked).ok()).flatten();
        if released.is_none()
            && let Ok(Some(_lock)) = self.store.try_lock_slot(&slot.id)
            && self.store.load(&slot.id).as_ref() == Some(&slot)
        {
            let _ = self.store.save(&Slot { looked_at: now(), ..slot });
        }
        released
    }

    /// Prepares a checkout that was just given back, unless somebody else is doing that. Then waits a little.
    pub(super) fn renew_now(&self, id: &str) -> Result<()> {
        let Some(_lock) = step("wait for a released checkout", || self.store.lock_slot_within(id, PATIENCE))? else {
            return Ok(());
        };
        // The background process deletes containers first.
        let is_ready = |slot: &Slot| slot.phase == Phase::Free && slot.spent && slot.leftovers.is_empty();
        match self.store.load(id).filter(is_ready) {
            // The background process tries again if it fails.
            Some(slot) => step("prepare a released checkout", || self.renew(&slot)).or(Ok(())),
            None => Ok(()),
        }
    }

    /// Prepares a free checkout for its next branch: removes what was built for the last one, and gives it a
    /// new path, because the old one belongs to the branch that has used it.
    fn renew(&self, old: &Slot) -> Result<()> {
        // Windows does not rename a directory in which any program stands. To try it takes more than a second.
        let is_held = cfg!(windows) && !self.config.reuse_paths && !procs::working_in(&old.path).is_empty();
        ensure!(!is_held, "a program is in {}", old.path.display());
        if !self.is_connected(old) && !self.reconnect(old) {
            return self.discard(old.clone());
        }
        let old = &mut old.clone();
        // Not after the look: this takes long, and what somebody writes in the meantime would be lost.
        let remains = self.site().examine(&old.path, (!self.config.reuse_paths).then_some(&self.root))?;
        // Whoever has used it may have gone on there. Later, nothing tells their files from those of the project.
        if !step("look for work", || self.clear(old))? {
            return Ok(());
        }
        // Not when it is given back: if that is interrupted, whoever gets it again needs them.
        self.part_with_services(old)?;
        // If new checkouts are made on another volume, this one never gets there either.
        let is_in_vain = |error: &_| is_forbidden(error) || is_of_kind(error, &[ErrorKind::CrossesDevices]);
        let fail = |error| if is_in_vain(&error) { self.discard(old.clone()) } else { Err(error) };
        let changed = match submodules::changed(&self.repo, &old.path, old.finished.max(old.sealed).into()) {
            Ok(changed) => changed,
            Err(error) => return fail(error),
        };
        if self.config.reuse_paths {
            let forgotten = submodules::forget(&self.repo, &old.path, &changed);
            return match forgotten.and_then(|()| self.site().clean(&old.path, &remains)) {
                Ok(()) => self.finish_renewal(Slot { spent: false, ..old.clone() }),
                Err(error) => fail(error),
            };
        }
        // Not later: where nobody can write down who has the ports, the checkout must stay as it is.
        let registry = Registry::open()?;
        if !registry.confirm(old.base_port, &self.store.file(&old.id))? {
            return self.discard(old.clone());
        }
        let (new, _new_lock) = {
            let _choosing = self.store.lock()?;
            // What there is to say about the place is said when somebody waits for a new checkout.
            let (id, path) = self.next_place(&mut Vec::new())?;
            let lock = self.store.lock_slot(&id)?;
            let before = Some(old.id.clone());
            let new = Slot { id, path, phase: Phase::Changing, spent: false, before, ..old.clone() };
            self.store.save(&new)?;
            (new, lock)
        };
        let moved = self.site().relocate(&old.path, &new.path, &remains, || self.rename(old, &new));
        // Not earlier: this takes long as well. Whoever writes to the old path gets an error from now on.
        let moved = moved.and_then(|()| submodules::forget(&self.repo, &new.path, &changed));
        if let Err(error) = moved.and_then(|()| registry.hand_over(old.base_port, &self.store.file(&new.id))) {
            if fsx::exists(&old.path) {
                let _ = fs::remove_dir(&new.path);
                self.store.forget(&new.id)?;
                return fail(error);
            }
            self.discard(new)?;
            return self.discard(old.clone());
        }
        self.finish_renewal(Slot { phase: Phase::Free, before: None, ..new })?;
        self.store.forget(&old.id)
    }

    fn finish_renewal(&self, mut slot: Slot) -> Result<()> {
        let index = submodules::files_of(&self.repo, &slot.path)?;
        // So that the next user need not wait for it.
        let listing = Listing::recall(&slot.path, &index)?;
        slot.index = Some(index.id_of_contents());
        Dirs::around(&slot.path, &listing.paths).save(&slot.path)?;
        slot.sealed = slot.clock()?;
        // The previous branch has the tags from before.
        slot.begun = slot.sealed;
        self.store.save(&slot)
    }

    /// Deletes the containers of an earlier branch.
    fn clear_out(&self, slot: &mut Slot) -> Result<()> {
        if !slot.leftovers.is_empty() {
            let removed = self.ensure_made_here(&slot.key).and_then(|()| containers::remove(&slot.leftovers));
            removed.with_context(|| format!("cannot delete the containers of {}", slot.leftovers.join(", ")))?;
            slot.leftovers.clear();
        }
        self.store.save(slot)
    }

    /// Fails if a checkout with this [key](Slot::key) was made on another system, which may use the same servers. The
    /// repository there may be another copy of this one, and somebody may still work in the checkout.
    pub(super) fn ensure_made_here(&self, key: &str) -> Result<()> {
        ensure!(
            self.store.key()? == key,
            "its checkout was made on another system or with another AGENTREE_HOME, and agentree deletes it only there"
        );
        Ok(())
    }

    /// Renames a checkout together with git's directory for it.
    fn rename(&self, old: &Slot, new: &Slot) -> Result<()> {
        let context = || format!("cannot rename {} to {}", old.path.display(), new.path.display());
        let (from, to) = (self.admin(&old.id), self.admin(&new.id));
        if cfg!(windows) {
            // Other systems replace an empty directory.
            let _ = fs::remove_dir(&new.path);
        }
        fsx::rename(&old.path, &new.path).with_context(context)?;
        if let Err(error) = fsx::rename(&from, &to) {
            let _ = fsx::rename(&new.path, &old.path);
            return Err(error).with_context(context);
        }
        let link = new.path.join(".git");
        fsx::write_by_draft(&link, &draft_in(&to)?, &git::link("gitdir: ", &to))?;
        fsx::write_atomic(&to.join("gitdir"), &git::link("", &link))
    }

    /// Deletes a discarded checkout. `removed` tells whether its containers are gone.
    fn delete(&self, mut slot: Slot, removed: Result<()>) -> Result<()> {
        let cleared = removed.and(self.drop_databases(&mut slot)).and(self.store.save(&slot));
        let files = self.delete_files(&mut slot);
        // A server that is not running now may run later, but not if it was removed for good.
        if now().saturating_sub(slot.used) < FREE_DAYS * DAY {
            cleared?;
        }
        // Not earlier: its containers may still need the ports.
        Registry::open()?.release(slot.base_port, &self.store.file(&slot.id))?;
        files?;
        self.store.forget(&slot.id)
    }

    fn delete_files(&self, slot: &mut Slot) -> Result<()> {
        if slot.adopted {
            return Ok(());
        }
        let place = self.repo.trash().join(&slot.id);
        self.destroy(&place).and(self.destroy(&slot.path))?;
        if slot.path != place {
            // What appears there from now on belongs to somebody else. We may have to come back for the rest.
            slot.path = place;
            self.store.save(slot)?;
        }
        Ok(())
    }

    /// The Postgres databases of a checkout to which somebody may have written since it was prepared. Others do not count: in
    /// Redis, every program leaves something behind, and nobody knows how to ask those of the configuration.
    pub(super) fn written_databases(&self, slot: &Slot) -> Vec<String> {
        // Without an answer, nobody knows.
        let writes = self.site().writes(slot).unwrap_or_default();
        let is_as_before = |name: &String| writes.get(name).is_some_and(|now| slot.writes.get(name) == Some(now));
        slot.databases.iter().map(|copy| &copy.name).filter(|name| !is_as_before(name)).cloned().collect()
    }

    /// Deletes the databases of a checkout. Those that are still there afterwards stay in its lists.
    fn drop_databases(&self, slot: &mut Slot) -> Result<()> {
        if slot.databases.is_empty() && slot.other_databases.is_empty() && slot.redis.is_empty() {
            return Ok(());
        }
        let (file, key) = (self.store.file(&slot.id), slot.key.clone());
        let owner = db::Owner { file: &file, tag: &slot.tag, key: &key, trusted_ports: &self.config.trusted_ports };
        let known = self.site().known_databases()?;

        let mut failures = Vec::new();
        let mut is_left = |name: &str, delete: &dyn Fn() -> Result<()>| {
            let result = self.ensure_made_here(&key).and_then(|()| delete());
            let failure = result.as_ref().err().map(|error| format!("cannot delete the database {name}: {error:#}"));
            failures.extend(failure.map(|text| text.trim_end().to_owned()));
            result.is_err()
        };
        slot.other_databases.retain(|(source, name)| is_left(name, &|| self.drop_other_database(source, name)));
        slot.redis.retain(|share| {
            let unknown =
                db::redis::Server { host: share.host.clone(), port: share.port, user: String::new(), password: None };
            let server = known.redis.iter().map(|(server, _)| server).find(|server| server.port == share.port);
            let release = || db::redis::release(server.unwrap_or(&unknown), share, owner.trusted_ports);
            is_left(&format!("{} in Redis on {}:{}", share.number, share.host, share.port), &release)
        });
        let recorded: HashSet<(u16, String)> =
            slot.databases.iter().map(|copy| (copy.port, copy.name.clone())).collect();
        slot.databases.retain(|copy| {
            let logins = copy.logins(&known.postgres);
            let discard = |login: &Postgres| db::discard(login, &copy.name, copy.original(), owner);
            // The settings may lead to another port of the same server by now. What another server has does not count.
            let has_moved = |login: &&Postgres| {
                !recorded.contains(&(login.port, copy.name.clone()))
                    && db::has_database(&Postgres { database: copy.name.clone(), ..(*login).clone() })
            };
            let elsewhere = || db::with_any(known.postgres.iter().filter(has_moved), discard);
            is_left(&copy.name, &|| db::with_any(&logins, discard).or_else(|error| elsewhere().map_err(|_| error)))
        });
        ensure!(failures.is_empty(), failures.join("\n"));
        Ok(())
    }

    /// Deletes a database with the command from the configuration.
    fn drop_other_database(&self, source: &str, name: &str) -> Result<()> {
        ensure!((self.repo.runs_code)(&self.repo.main), "commands of agentree.toml cannot run now");
        let database = self.config.database.iter().find(|known| known.name == source);
        let database = database.with_context(|| format!("{} has no command for that", config::FILE))?;
        self.site().run_for_database(&database.drop, source, name, None)
    }

    /// Deletes files that were set aside a long time ago.
    fn delete_old_files(&self) -> Result<()> {
        let kept = self.store.kept();
        let delete = |name: &String| {
            self.destroy(&kept.join(name)).and_then(|()| self.destroy(&kept.join(format!("{name}.json"))))
        };
        forgotten(&kept, kept_since()).iter().map(delete).fold(Ok(()), Result::and)
    }
}

/// What nobody has touched in the directory `kept` since `limit`, in nanoseconds since 1970.
fn forgotten(kept: &Path, limit: i128) -> Vec<String> {
    let is_forgotten = |item: &fsx::Item| {
        // A description goes together with the files that it is about.
        let name = file_name(Path::new(&item.name));
        let is_needed = name.strip_suffix(".json").is_some_and(|name| fsx::exists(&kept.join(name)));
        let has_changed = || fsx::has_changed(&kept.join(&item.name), limit, true, &|_| false);
        !is_needed && item.meta.ctime < limit && !has_changed()
    };
    let items = fsx::list(kept).unwrap_or_default();
    items.iter().filter(|item| is_forgotten(item)).map(|item| file_name(Path::new(&item.name))).collect()
}

/// What nobody has touched since then is not kept any longer. In nanoseconds since 1970.
pub(super) fn kept_since() -> i128 {
    i128::from(now().saturating_sub(KEPT_DAYS * DAY)) * 1_000_000_000
}

pub(super) fn is_of_kind(error: &anyhow::Error, kinds: &[ErrorKind]) -> bool {
    error.chain().filter_map(|cause| cause.downcast_ref::<io::Error>()).any(|error| kinds.contains(&error.kind()))
}

/// Whether we may not change files and never will, because they belong to another user: containers make such files.
/// Windows says the same as long as a program has a file open, and outside of a sandbox more may be allowed.
pub(super) fn is_forbidden(error: &anyhow::Error) -> bool {
    cfg!(unix) && is_of_kind(error, &[ErrorKind::PermissionDenied]) && !procs::is_blind()
}

/// Whether somebody may still be preparing a checkout. A container on a Mac has a kernel of its own, and nobody outside
/// can see that somebody has a lock there. Containers on the same machine see the locks of each other.
pub fn is_busy_elsewhere(slot: &Slot) -> bool {
    let is_out_of_sight = |place: &Place| place.is_hidden() && !place.shares_kernel();
    let is_busy = |lease: &Lease| now().saturating_sub(lease.since) < DAY && lease.places.iter().any(is_out_of_sight);
    slot.lease.as_ref().is_some_and(is_busy)
}

/// Whether the agent that has used a checkout is gone, and nobody else uses it.
fn is_abandoned(slot: &Slot) -> bool {
    let is_gone = |lease: &Lease| lease.holder.as_ref().is_some_and(|holder| lease.process_of(holder).is_none());
    let is_left = slot.lease.as_ref().is_some_and(is_gone) && slot.users().next().is_none();
    slot.phase == Phase::Ready && !slot.adopted && !slot.is_used_elsewhere() && is_left
}

/// Whether a checkout is that of a session with which somebody may go on.
fn may_be_resumed(slot: &Slot) -> bool {
    let agent = slot.lease.as_ref().and_then(|lease| lease.agent.as_ref());
    agent.is_some_and(|agent| agent.is_session) && now().saturating_sub(slot.used) < FREE_DAYS * DAY
}

/// Whether we have not looked at a checkout for a while. It takes long to look for work in a large project, so the longer
/// nobody has used it, the longer we wait.
fn is_worth_a_look(slot: &Slot) -> bool {
    let pause = slot.looked_at.saturating_sub(slot.used).clamp(10 * 60, DAY);
    now().saturating_sub(slot.looked_at) > pause
}

/// Whether a checkout has waited long enough for its next branch, or for whoever has left work in it.
fn is_expired(slot: &Slot) -> bool {
    let days = match slot.phase {
        Phase::Free => FREE_DAYS,
        Phase::Kept => KEPT_DAYS,
        _ => return false,
    };
    now().saturating_sub(slot.used) > days * DAY
}

/// Whether the background process is about to delete a checkout with work in it, because nobody has touched that for as long
/// as it is kept.
pub(super) fn is_forgotten(slot: &Slot) -> bool {
    is_expired(slot) && work::has_changed(&slot.path, kept_since()).is_ok_and(|has_changed| !has_changed)
}

/// Whether the background process has something to do for a checkout.
fn is_chore(slot: &Slot) -> bool {
    slot.phase == Phase::Trash || (slot.phase == Phase::Free && slot.spent) || is_expired(slot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::write;
    use std::time::Duration;

    #[test]
    fn files_that_were_set_aside_are_forgotten_only_if_nobody_goes_on_with_them_there() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[("old/web/a", ""), ("old.json", ""), ("new/web/a", ""), ("new.json", ""), ("lone.json", "")],
        );
        // Times move in steps.
        std::thread::sleep(Duration::from_millis(30));
        let limit = fsx::now(dir.path()).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        write(dir.path(), &[("new/web/a", "an idea")]);
        let mut found = forgotten(dir.path(), limit);
        found.sort();
        assert_eq!(found, ["lone.json", "old"]);
    }
}
