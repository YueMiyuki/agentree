//! Gives checkouts to branches and takes them back.
//!
//! A checkout that a branch no longer needs is not deleted: another branch gets it, with everything that
//! is installed and built in it. Five rules keep that from doing harm.
//!
//! - A path belongs to one branch for ever. Before another branch gets the directory, it is renamed. An
//!   agent session that comes back later finds nothing, instead of somebody else's work.
//! - What only the checkout has is never deleted at once. Uncommitted work stays where it is, commits
//!   without a branch get a name, and ignored files that somebody has made are moved aside.
//! - Nothing that we find is deleted without a look at what is in it, see [`Pool::discard`], not even what an
//!   interrupted preparation has left: somebody may have found that as well and begun to work there. Once all files are
//!   there, such a preparation is taken up again. A checkout that was not given back completely is one with work in it.
//! - Nothing is deleted without our mark in git's entry for it. Somebody may have put something else in its place.
//! - Whatever is slow and nobody waits for is left to a background process, which starts again where it
//!   was interrupted.

mod chores;
mod find;
mod release;

use crate::compose;
use crate::config::{self, Config};
use crate::fsx;
use crate::git::{self, Head, Repo, run};
use crate::inherit;
use crate::lock::Lock;
use crate::path::{canonical, file_name, normalize, same};
use crate::policy;
use crate::ports::{self, BLOCK, Registry, is_free};
use crate::prepare::{Report, Site, Target};
use crate::procs::Place;
use crate::shell::{self, quoted};
use crate::state::{self, Agent, Holder, Lease, Phase, Slot, Store, UNFINISHED, is_marked, mark, now};
use crate::trace::step;
use crate::visitors::{is_deserted, names};
use crate::work;
use anyhow::{Context, Result, bail, ensure};
use std::cmp::Reverse;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use std::{fs, io};

pub use chores::is_busy_elsewhere;
use chores::is_forgotten;
use find::{LEFT, copied, is_exactly, is_known};
pub use release::{Released, Request};
use release::{blind_spot, description_of};

const DAY: u64 = 24 * 60 * 60;
/// How long a checkout waits for another branch.
const FREE_DAYS: u64 = 14;
/// How long to wait for a checkout that is being prepared. Making a new one takes about as long, except in tests,
/// where many programs without optimization run at the same time.
const PATIENCE: Duration = Duration::from_secs(if cfg!(debug_assertions) { 10 } else { 1 });
/// How long work is kept after its checkout was given up.
pub const KEPT_DAYS: u64 = 30;

/// All checkouts of a repository.
pub struct Pool {
    pub repo: Repo,
    pub config: Config,
    pub store: Store,
    /// The directory in which new checkouts are made.
    pub root: PathBuf,
}

/// What somebody wants a checkout for.
#[derive(Debug, Clone, Default)]
pub struct Wish<'a> {
    /// The branch, or a name for a checkout without one. Who asks for the same name again gets the same
    /// checkout.
    pub name: &'a str,
    /// Exactly the checkout with this id, whatever is checked out in it now.
    pub slot: Option<&'a str>,
    /// Where a new branch starts. By default at the current commit of the checkout we were started in.
    pub from: Option<&'a str>,
    pub is_detached: bool,
    /// Do not take a checkout that another branch has used.
    pub is_fresh: bool,
    /// The agent that will use it. `None` for a person.
    pub holder: Option<Holder>,
    /// See [`Lease::agent`].
    pub agent: Option<Agent>,
    /// The command that will run in it.
    pub run: Option<Holder>,
    /// What to tell whoever gets the checkout.
    pub note: Option<String>,
}

/// How a branch came to its checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Copied from the main checkout.
    Grown,
    /// Taken over from another branch.
    Reused,
    /// The branch had it already.
    Known,
    /// The branch had given it up with work in it.
    Returned,
}

/// A checkout that is ready for use.
#[derive(Debug)]
pub struct Given {
    pub slot: Slot,
    pub source: Source,
    /// What was checked out, if that was not clear from the request.
    pub origin: Option<Target>,
    pub report: Report,
}

/// A checkout that was picked for a request.
enum Choice {
    /// The branch has this one already.
    Known(Slot),
    /// This one was made for the same name when that stood for another commit.
    Outdated(Slot),
    /// This one waits for a branch.
    Free(Slot, Lock, Target),
    /// This one was just given back, and has yet to be made ready for another branch.
    Spent(Slot),
    /// This one does not exist yet.
    New(Slot, Lock, Target),
}

impl Pool {
    /// Opens the repository that contains `start`.
    pub fn open(start: &Path) -> Result<Self> {
        // A submodule of the main checkout is a repository like any other, but one of a checkout only a part of that.
        let checkout = state::containing(start).map(|(_, slot)| slot.path);
        let repo = Repo::find(checkout.as_deref().unwrap_or(start))?;
        let config = Config::load(&repo.main)?;
        policy::add_caches(&config.files.cache);
        // Next to the main checkout, so that relative paths out of it lead to the same places. If that is a submodule, next
        // to the project around it, in which git would list a checkout as a new directory.
        let is_around = |dir: &&Path| git::git_dir(dir).is_ok_and(|own| repo.common.starts_with(own.join("modules")));
        let root = match &config.dir {
            Some(dir) => normalize(&repo.main.join(dir)),
            None => (repo.main.ancestors().filter(is_around).last().unwrap_or(&repo.main))
                .parent()
                .context("the main checkout is at the top of a volume; set dir in agentree.toml")?
                .into(),
        };
        let root = canonical(&root).unwrap_or(root);
        let pool = Self { store: Store::new(repo.state_dir()), root, repo, config };
        pool.ensure_readable()?;
        if let Some(home) = pool.store.outdated_home(&pool.repo.common)?
            && let Err(error) = pool.arrive()
            // Otherwise everything is as it was, even if nobody may write there.
            && (!same(&home.path, &pool.repo.common) || pool.store.original_of(&home)?.is_some())
        {
            return Err(error);
        }
        Ok(pool)
    }

    fn site(&self) -> Site<'_> {
        Site { repo: &self.repo, config: &self.config, store: &self.store }
    }

    /// Git's directory for a linked worktree.
    pub fn admin(&self, id: &str) -> PathBuf {
        self.repo.common.join("worktrees").join(id)
    }

    /// Gives a branch a checkout. If it has one already, it is the same one.
    pub fn acquire(&self, wish: &Wish) -> Result<Given> {
        let given = self.give(wish);
        // Even if there was nothing to prepare: whoever has prepared it may have been killed before this.
        self.tidy_later();
        given
    }

    fn give(&self, wish: &Wish) -> Result<Given> {
        self.sweep();
        let mut notes: Vec<String> = wish.note.iter().cloned().collect();
        let mut passed = Vec::new();
        loop {
            let given = match self.choose(wish, &passed, &mut notes)? {
                Choice::Known(slot) => self.enter(&slot, wish)?,
                Choice::Outdated(slot) => {
                    passed.push(slot.id.clone());
                    notes.extend(self.retire(&slot, wish.name));
                    None
                }
                Choice::Free(slot, lock, target) => {
                    passed.push(slot.id.clone());
                    self.reuse(slot, lock, target, &mut notes).unwrap_or_else(|error| {
                        // If that is because of the branch, all others would be spoilt, too, and a new one shows why.
                        let free = self.store.all().into_iter().filter(|slot| slot.phase == Phase::Free);
                        passed.extend(free.map(|slot| slot.id));
                        notes.push(format!("a used checkout could not be prepared, so this is a new one: {error:#}"));
                        None
                    })
                }
                Choice::Spent(slot) => {
                    self.renew_now(&slot.id)?;
                    // It may have kept its name, and then it is the one to take.
                    let is_ready = |slot: &Slot| slot.phase == Phase::Free && !slot.spent;
                    if !self.store.load(&slot.id).as_ref().is_some_and(is_ready) {
                        passed.push(slot.id);
                    }
                    None
                }
                Choice::New(slot, lock, target) => Some(self.grow(slot, lock, target)?),
            };
            if let Some(mut given) = given {
                if !notes.is_empty() {
                    self.add_notes(&mut given.slot, &notes)?;
                    for aside in self.asides() {
                        if aside.files.is_empty() && notes.contains(&aside.note()) {
                            let _ = fsx::remove(&description_of(&aside.dir));
                        }
                    }
                }
                given.report.notes.splice(0..0, notes);
                if matches!(given.source, Source::Grown | Source::Reused) {
                    // This is not for others who come here later: by then, somebody may have adopted it.
                    let orphans = self.orphans().into_iter().filter(|orphan| self.name_of(orphan) == wish.name);
                    given.report.notes.extend(orphans.map(|orphan| self.about_orphan(&orphan)));
                }
                return Ok(given);
            }
        }
    }

    /// Writes notes down for whoever works in a checkout later.
    fn add_notes(&self, slot: &mut Slot, notes: &[String]) -> Result<()> {
        let Some(_lock) = self.wait_for(&slot.id)? else {
            return Ok(());
        };
        if let Some(current) = self.store.load(&slot.id) {
            *slot = current;
        }
        slot.notes.splice(0..0, notes.iter().cloned());
        slot.history.splice(0..0, notes.iter().cloned());
        self.store.save(slot)
    }

    /// Whether something of this name can be checked out: a branch, or that of another repository. A branch does not count
    /// if it goes together with a checkout that was only begun.
    pub fn has_branch(&self, name: &str) -> bool {
        let main = &self.repo.main;
        let goes = |slot: &Slot| slot.is_begun() && self.spare_branch(slot).is_some_and(|(branch, _)| branch == name);
        let is_remote = || {
            let pattern = format!("refs/remotes/*/{name}");
            run(main, &["for-each-ref", "--count=1", &pattern]).is_ok_and(|found| !found.is_empty())
        };
        git::has_branch(main, name) && !self.store.all().iter().any(goes) || is_remote()
    }

    /// Whether a branch is checked out somewhere that is not a checkout of ours.
    pub fn is_elsewhere(&self, branch: &str) -> bool {
        self.find(branch).is_none() && self.ensure_not_checked_out(branch).is_err()
    }

    /// Picks a checkout and marks it, so that nobody else picks the same one.
    fn choose(&self, wish: &Wish, passed: &[String], notes: &mut Vec<String>) -> Result<Choice> {
        let _choosing = self.store.lock()?;
        let slots = self.slots();
        let mut note = |text: String| {
            if !notes.contains(&text) {
                notes.push(text);
            }
        };
        let called = self.called(&slots, wish.name);
        let is_no_branch = || called.is_empty() && !git::has_branch(&self.repo.main, wish.name);
        let is_meant = |slot: &&Slot| match wish.slot {
            Some(id) => slot.id == id,
            None => is_exactly(slot, wish.name) && is_no_branch(),
        };
        if let Some(slot) = slots.iter().filter(|slot| is_in_use(slot)).find(is_meant) {
            return Ok(Choice::Known(slot.clone()));
        }
        // A name such as `origin/main` stands for another commit from time to time.
        let wanted = if wish.is_detached { Some(self.commit_for(wish)?) } else { None };
        for slot in called {
            let asked = slot.lease.as_ref().and_then(|lease| lease.commit.as_ref());
            let is_right = match &wanted {
                Some(_) => asked == wanted.as_ref() && self.is_as_asked(&slot),
                None => self.is_for_name(&slot, wish.name),
            };
            if is_right && (slot.phase != Phase::Kept || self.can_return(&slot)) {
                return Ok(Choice::Known(slot));
            }
            let is_for_commit = slot.phase == Phase::Ready && wanted.is_some() && asked.is_some();
            let is_continued = is_for_commit && !self.is_as_asked(&slot);
            if is_for_commit && !is_continued && !passed.contains(&slot.id) {
                return Ok(Choice::Outdated(slot));
            }
            if slot.phase == Phase::Kept && !is_forgotten(&slot) || is_continued {
                note(self.about_work(&slot, wish.name));
            }
            // Git allows a branch in one checkout only. Whoever has the lock may just be getting this one back.
            if slot.phase == Phase::Kept
                && wanted.is_none()
                && self.branch_of(&slot).as_deref() == Some(wish.name)
                && let Some(_lock) = self.store.lock_slot_within(&slot.id, PATIENCE)?
                && self.store.load(&slot.id).as_ref() == Some(&slot)
            {
                self.keep(slot)?;
            }
        }
        // Others were left to whoever has gone on there after they were given back.
        for slot in slots.iter().filter(|slot| slot.phase == Phase::Kept) {
            let is_of_interest = |name: &&str| *name == wish.name || passed.contains(&slot.id);
            if let Some(name) = slot.last_name().filter(is_of_interest)
                && !is_forgotten(slot)
            {
                note(self.about_work(slot, name));
            }
        }
        for aside in self.asides().iter().filter(|aside| aside.name.as_deref() == Some(wish.name)) {
            note(aside.note());
        }
        self.about_unreadable().into_iter().for_each(&mut note);
        let target = match wanted {
            Some(commit) => Target::Detached(commit),
            None => self.target(wish, &mut note)?,
        };
        let commit = if let Target::Detached(commit) = &target { Some(commit.clone()) } else { None };
        let (holder, agent, places) = (wish.holder.clone(), wish.agent.clone(), vec![Place::here().clone()]);
        let lease = Lease { name: wish.name.to_owned(), since: now(), made_at: None, commit, holder, agent, places };
        let runs: Vec<Holder> = wish.run.iter().cloned().collect();

        let mut free: Vec<&Slot> = slots.iter().filter(|slot| slot.phase == Phase::Free).collect();
        // Others were made before somebody has chosen another directory for checkouts.
        let is_in_place = |slot: &Slot| slot.path.parent() == Some(&*self.root) && !self.is_hidden(slot);
        // If we were started in one, our own git commands begin there, so it must not be renamed.
        let is_other = |slot: &Slot| !passed.contains(&slot.id) && !same(&slot.path, &self.repo.here);
        free.retain(|slot| !wish.is_fresh && is_other(slot) && is_in_place(slot));
        free.sort_by_key(|slot| (slot.last_name() != Some(wish.name), Reverse(slot.used)));
        let (spent, free): (Vec<&Slot>, Vec<&Slot>) = free.into_iter().partition(|slot| slot.spent);
        for slot in free {
            // The background process has the lock for a moment longer than it needs to prepare a checkout, and what it has
            // done since we made the list does not matter.
            let is_still_free = |now: &Slot| now.phase == Phase::Free && !now.spent && now.path == slot.path;
            if let Some(lock) = self.store.lock_slot_within(&slot.id, PATIENCE)?
                && let Some(slot) = self.store.load(&slot.id).filter(is_still_free)
            {
                self.notes_about_files(&slot).into_iter().for_each(note);
                let slot = Slot { phase: Phase::Chosen, lease: Some(lease), runs, ..slot };
                self.store.save(&slot)?;
                return Ok(Choice::Free(slot, lock, target));
            }
        }
        if let Some(slot) = spent.first() {
            return Ok(Choice::Spent((*slot).clone()));
        }
        let mut others = slots.iter().filter(|slot| slot.path.parent() == Some(&*self.root)).peekable();
        if others.peek().is_some() && others.all(|slot| self.is_hidden(slot)) {
            let root = self.root.display();
            note(format!("the other checkouts in {root} cannot be seen from here; is its volume not mounted?"));
        }
        let (id, path) = self.next_place(notes)?;
        let lock = self.store.lock_slot(&id)?;
        let slot = Slot { lease: Some(lease), runs, ..blank(id, path.clone()) };
        let slot = self.register(slot).inspect_err(|_| drop(fs::remove_dir(&path)))?;
        Ok(Choice::New(slot, lock, target))
    }

    /// What to say to somebody about a checkout with work in it that was made for `name`, and that is not the one they get.
    fn about_work(&self, slot: &Slot, name: &str) -> String {
        let (place, id) = (slot.path.display(), quoted(&slot.id));
        let is_there = fsx::exists(&slot.path);
        if is_there && self.is_lost(slot) {
            format!("{place} is another checkout now, but work from an earlier one of {name} may still be there")
        } else if is_there && slot.is_partial() {
            format!(
                "the preparation of {name} was interrupted in {place}, and what is there stays because somebody may \
                 have worked in it; to delete it: agentree rm --purge {id}"
            )
        } else if is_there {
            format!("work from an earlier checkout of {name} is still in {place}; to go on there: agentree new {id}")
        } else if self.is_hidden(slot) {
            format!("work from an earlier checkout of {name} is in {place}, which cannot be seen from here")
        } else {
            format!("{place} is missing; if you have moved it, run there: agentree adopt")
        }
    }

    /// Saves a new checkout and gives it ports.
    fn register(&self, mut slot: Slot) -> Result<Slot> {
        if self.store.home()?.is_none() {
            self.store.move_in(&self.repo.common, None)?;
        }
        self.claim_ports(&mut slot).inspect_err(|_| drop(self.store.forget(&slot.id)))?;
        Ok(slot)
    }

    /// Gives a checkout ports that nobody else has, and saves it. From then on, a copied one has nothing of the original.
    fn claim_ports(&self, slot: &mut Slot) -> Result<()> {
        if slot.copied.is_some() {
            self.site().put_back_settings(slot)?;
        }
        // Ports belong to whoever has a file, so the file comes first.
        self.store.save(slot)?;
        let known: Vec<u16> = self.store.all().iter().map(|slot| slot.base_port).collect();
        slot.base_port = Registry::open()?.claim(&self.store.file(&slot.id), &known)?;
        if slot.key.is_empty() {
            slot.key = self.store.key()?;
        }
        slot.copied = None;
        self.store.save(slot)
    }

    /// Whether a checkout has ports, and nobody else has them. The registry may have got lost, or a container may have
    /// another one.
    fn has_ports(&self, slot: &Slot) -> bool {
        ports::are_ours(slot.base_port, &self.store.file(&slot.id))
    }

    /// A name and a path that no checkout has ever had. Makes the directory, so that nobody else takes it: other clones
    /// may keep their checkouts at the same place.
    fn next_place(&self, notes: &mut Vec<String>) -> Result<(String, PathBuf)> {
        // Git changes characters that are not allowed in the name of a branch.
        let is_plain = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.');
        let name: String = file_name(&self.repo.main).chars().map(|c| if is_plain(c) { c } else { '-' }).collect();
        let name = name.trim_matches(['.', '-']).replace("..", "-");
        let name = if name.is_empty() { "checkout" } else { &name };
        notes.extend(self.make_root()?);
        let shared = ports::last_number_at(&self.root.join(name));
        loop {
            let id = format!("{name}-{}", self.store.next_number(shared.as_deref())?);
            let path = self.root.join(&id);
            if fsx::exists(&self.admin(&id)) || fsx::exists(&self.store.file(&id)) {
                continue;
            }
            match fs::create_dir(&path) {
                Ok(()) => return Ok((id, path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(no_place(&path, &error)),
            }
        }
    }

    /// The commit that a request without a branch asks for.
    fn commit_for(&self, wish: &Wish) -> Result<String> {
        git::commit_of(&self.repo.here, wish.from.unwrap_or(wish.name))
    }

    /// Whether a checkout without a branch has the commit for which it was made, or will have it in a moment.
    fn is_as_asked(&self, slot: &Slot) -> bool {
        let asked = slot.lease.as_ref().and_then(|lease| lease.commit.clone());
        slot.is_begun() || asked.is_some() && self.head_of(slot) == asked.map(Head::Detached)
    }

    /// Gives a checkout back whose commit nobody wants any more. Returns what there is to say about that.
    fn retire(&self, slot: &Slot, name: &str) -> Option<String> {
        let has_work = work::find(&self.repo, &slot.path).is_ok_and(|found| !found.work.is_empty());
        let why = if has_work {
            "it has uncommitted work".to_owned()
        } else {
            // What is still as we have copied it is not worth a word.
            let databases = self.written_databases(slot);
            match self.release(&slot.id, Request::Unasked) {
                Ok(released) => {
                    let stopped = (!released.stopped.is_empty()).then(|| names(&released.stopped));
                    let ended: Vec<String> = stopped.into_iter().chain(released.data(&databases)).collect();
                    return (!ended.is_empty())
                        .then(|| format!("ended with the earlier checkout of {name}: {}", ended.join(", ")));
                }
                // Only the reason fits here, without the command that helps.
                Err(error) => error.to_string().lines().take(1).collect(),
            }
        };
        let place = slot.path.display();
        Some(format!("{name} stands for another commit now; the earlier checkout is still in {place}: {why}"))
    }

    /// Works out what to check out.
    fn target(&self, wish: &Wish, note: &mut impl FnMut(String)) -> Result<Target> {
        let (main, here, name) = (&self.repo.main, &self.repo.here, wish.name);
        ensure!(
            git::succeeds(main, &["check-ref-format", "--branch", name]),
            "{name:?} is not a valid name for a branch"
        );
        let known = self.references(name)?;
        if self.is_branch(name, &known)? {
            self.ensure_not_checked_out(name)?;
            if let Some(from) = wish.from {
                note(format!("{name} exists already, so it does not start from {from}"));
            }
            return Ok(Target::Branch(name.to_owned()));
        }
        let track = |remote: &str| Target::Track { branch: name.to_owned(), remote: remote.to_owned() };
        let of_others = known.iter().filter_map(|known| known.strip_prefix("refs/remotes/"));
        let of_others: Vec<&str> =
            of_others.filter(|other| other.split_once('/').is_some_and(|(_, branch)| branch == name)).collect();
        if wish.from.is_none() {
            match of_others[..] {
                [] => {}
                [remote] => return Ok(track(remote)),
                [first, ..] => {
                    let preferred = run(main, &["config", "--get", "checkout.defaultRemote"]).unwrap_or_default();
                    let preferred = format!("{preferred}/{name}");
                    ensure!(
                        of_others.contains(&&*preferred),
                        "several remotes have a branch {name}: {}\nChoose one: agentree new {} --from {first}",
                        of_others.join(", "),
                        quoted(name)
                    );
                    return Ok(track(&preferred));
                }
            }
            self.ensure_new(name, &known)?;
        }
        // As with git, a branch follows the one of the same name at which it starts.
        if let Some(from) = wish.from.filter(|from| of_others.contains(from)) {
            return Ok(track(from));
        }
        let base = git::commit_of(here, wish.from.unwrap_or("HEAD"))?;
        Ok(Target::New { branch: name.to_owned(), base })
    }

    /// All branches and tags that somebody can mean by a name, also those of other repositories, with or without the name of
    /// the repository. There can be more among them, such as names that differ only in upper and lower case.
    fn references(&self, name: &str) -> Result<Vec<String>> {
        let places = ["heads", "tags", "remotes", "remotes/*"].map(|place| format!("refs/{place}/{name}"));
        let args = ["for-each-ref", "--ignore-case", "--format=%(refname)"].into_iter();
        let args: Vec<&str> = args.chain(places.iter().map(String::as_str)).collect();
        Ok(run(&self.repo.main, &args)?.lines().map(str::to_owned).collect())
    }

    /// Whether there is a branch of this name. Fails if there is one whose name differs only in upper and lower case,
    /// where the file system takes both for the same. For `known` see [`Self::references`].
    fn is_branch(&self, name: &str, known: &[String]) -> Result<bool> {
        let branches: Vec<&str> = known.iter().filter_map(|known| known.strip_prefix("refs/heads/")).collect();
        if branches.contains(&name) {
            return Ok(true);
        }
        let similar = branches.into_iter().find(|branch| branch.to_lowercase() == name.to_lowercase());
        if let Some(similar) = similar {
            let is_same = run(&self.repo.main, &["config", "--type=bool", "--get", "core.ignorecase"])
                .is_ok_and(|is| is == "true");
            ensure!(!is_same, "there is a branch {similar} already, which is the same as {name} on this file system");
        }
        Ok(false)
    }

    /// Fails if a name for a new branch stands for something else already. Otherwise somebody who wants to test a branch
    /// of a colleague would test a new branch instead. For `known` see [`Self::references`].
    fn ensure_new(&self, name: &str, known: &[String]) -> Result<()> {
        let has = |place: &str| known.contains(&format!("{place}/{name}"));
        let word = quoted(name);
        if has("refs/remotes") {
            let branch = name.split_once('/').map_or(name, |(_, branch)| branch);
            bail!(
                "{name} is a branch of another repository.\n\
                 To work on it: agentree new {}\n\
                 To look at it as it is there: agentree new --detach {word}",
                quoted(branch)
            );
        }
        let is_hex = (7..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_hexdigit());
        let what = if has("refs/tags") {
            "tag"
        } else if is_hex && git::commit_of(&self.repo.main, name).is_ok() {
            "commit"
        } else {
            return Ok(());
        };
        bail!(
            "{name} is a {what}.\n\
             To check it out: agentree new --detach {word}\n\
             To start a branch there: agentree new <branch> --from {word}"
        )
    }

    /// Where a branch is checked out.
    fn checkouts_of(&self, branch: &str) -> impl Iterator<Item = PathBuf> {
        let wanted = Head::Branch(branch.to_owned());
        let has_it = move |dir: &Path| git::head(dir).is_ok_and(|head| head == wanted);
        // A checkout may belong to a copy of the repository by now.
        let is_ours = |dir: &Path| dir.ancestors().any(|dir| same(dir, &self.repo.common));
        let is_it = move |top: &PathBuf| git::git_dir(top).is_ok_and(|dir| has_it(&dir) && is_ours(&dir));
        self.repo.checkouts().into_iter().filter(is_it)
    }

    /// Git allows a branch in one checkout only. Explains what to do if it is somewhere else.
    fn ensure_not_checked_out(&self, branch: &str) -> Result<()> {
        let Some(top) = self.checkouts_of(branch).next() else {
            return Ok(());
        };
        let place = quoted(&top.to_string_lossy());
        let other = self.default_branch().filter(|other| other != branch);
        ensure!(
            top != self.repo.main,
            "{branch} is checked out in the main checkout.\n\
             To give it a checkout of its own, first switch the main one: git -C {place} switch {}\n\
             To start another branch there: agentree new {} --from {}",
            other.map_or_else(|| "--detach".into(), |other| quoted(&other)),
            quoted(&format!("{branch}-2")),
            quoted(branch)
        );
        bail!("{branch} is checked out in {}.\nTo prepare that checkout: agentree adopt {place}", top.display())
    }

    /// The branch that most others start from, as far as git knows it.
    pub fn default_branch(&self) -> Option<String> {
        let main = &self.repo.main;
        let remote = run(main, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]).ok();
        let remote = remote.and_then(|name| name.strip_prefix("origin/").map(str::to_owned));
        let usual = || ["main", "master", "trunk", "develop"].into_iter().find(|name| git::has_branch(main, name));
        remote.or_else(|| usual().map(str::to_owned))
    }

    /// Waits until nobody else changes a checkout. `None` if that would never come to an end, because whoever has started
    /// us may be the one who changes it: commands and hooks of the project can call us as well.
    fn wait_for(&self, id: &str) -> Result<Option<Lock>> {
        let is_nested = std::env::var_os(shell::NESTED).is_some();
        if is_nested && self.store.is_in_work(id) { Ok(None) } else { self.store.lock_slot(id).map(Some) }
    }

    /// Reads what is known about a checkout that we have locked. If it was only picked, whoever did that was interrupted
    /// before anything was changed, so it waits for a branch again.
    fn read_locked(&self, id: &str) -> Result<Option<Slot>> {
        let slot = self.store.load(id);
        if let Some(slot) = slot.as_ref().filter(|slot| slot.phase == Phase::Chosen && !is_busy_elsewhere(slot)) {
            self.put_back(slot)?;
            return Ok(self.store.load(id));
        }
        Ok(slot)
    }

    /// Goes back to a checkout that the branch has. `None` if it has disappeared in the meantime.
    fn enter(&self, slot: &Slot, wish: &Wish) -> Result<Option<Given>> {
        let given = |slot, source, report| Given { slot, source, origin: None, report };
        let Some(_lock) = self.wait_for(&slot.id)? else {
            return Ok(Some(given(slot.clone(), Source::Known, Report::default())));
        };
        let Some(mut slot) = self.read_locked(&slot.id)? else {
            return Ok(None);
        };
        if is_in_use(&slot) {
            self.ensure_visible(&slot)?;
        }
        if is_busy_elsewhere(&slot) {
            self.ensure_complete(&slot)?;
        }
        // Whoever asks for the branch can have it in another checkout.
        let is_meant = wish.slot.is_some() || is_exactly(&slot, wish.name);
        let mut source = Source::Known;
        let mut note = None;
        match slot.phase {
            Phase::Chosen | Phase::Free | Phase::Trash => return Ok(None),
            // Nobody holds the lock, so it was interrupted.
            Phase::Changing => return self.discard(slot).map(|()| None),
            Phase::Ready | Phase::Kept if !(self.is_connected(&slot) || self.reconnect(&slot)) => {
                self.ensure_lost(&slot)?;
                ensure!(
                    slot.phase == Phase::Ready,
                    "{} is missing. If you have moved it, run there: agentree adopt",
                    slot.path.display()
                );
                return self.miss(slot).map(|()| None);
            }
            Phase::Ready => {}
            Phase::Kept => {
                if is_meant {
                    self.ensure_complete(&slot)?;
                }
                note = self.attach(&mut slot)?;
                if note.is_some() && !is_meant {
                    return Ok(None);
                }
                source = Source::Returned;
            }
        }
        let left = self.bring_back(&mut slot);
        seat(&mut slot, wish.holder.clone());
        slot.runs.extend(wish.run.clone());
        let has_files = !(slot.adopted && slot.is_unfinished());
        let is_prepared = slot.problems.is_empty()
            && slot.settings == self.config.fingerprint()
            && self.has_ports(&slot)
            && inherit::unplanned(&self.repo, &slot).is_empty();
        let mut report = if !is_prepared {
            self.complete(&mut slot, has_files)?
        } else if compose::should_ask_again(&slot) {
            self.site().renew_containers(&mut slot)?
        } else {
            // Whoever comes back may not have heard of this, and it is about data that nobody can bring back.
            let is_wanted = |note: &&String| wish.run.is_none() && note.contains(compose::DANGER);
            Report { notes: slot.notes.iter().filter(is_wanted).cloned().collect(), ..Report::default() }
        };
        let made_at = slot.lease.as_ref().and_then(|lease| lease.made_at.clone());
        let starts_at = |from: &str| made_at.is_some() && made_at == git::commit_of(&self.repo.here, from).ok();
        let ignored = wish.from.filter(|from| !wish.is_detached && !starts_at(from));
        let about_start = ignored.map(|from| format!("{} exists already, so it does not start from {from}", wish.name));
        report.notes.extend(note.into_iter().chain(left).chain(about_start).chain(self.about_remote(&slot)));
        slot.phase = Phase::Ready;
        slot.last = None;
        slot.left = None;
        slot.used = now();
        self.store.save(&slot)?;
        Ok(Some(given(slot, source, report)))
    }

    /// What to say if another repository has more commits on a branch that agentree has made, and nobody has gone on with it
    /// here. Git may have fetched them only after that, and then somebody would test a new branch instead of that of a
    /// colleague.
    fn about_remote(&self, slot: &Slot) -> Option<String> {
        let (lease, branch) = (slot.lease.as_ref()?, self.branch_of(slot)?);
        let made_at = lease.made_at.as_ref()?;
        // Most of the time nobody has fetched such a branch, and then nobody has to wait for git.
        let common = |name: &str| self.repo.common.join(name);
        let remotes = fs::read_dir(common("refs/remotes")).into_iter().flatten().flatten();
        let is_loose = remotes.map(|remote| remote.path().join(&branch)).any(|file| fsx::exists(&file));
        let packed = fs::metadata(common("packed-refs")).and_then(|file| file.modified()).ok();
        let is_packed = packed.is_some_and(|time| time >= UNIX_EPOCH + Duration::from_secs(lease.since));
        if !is_loose && !is_packed && !fsx::exists(&common("reftable")) {
            return None;
        }
        let (own, others) = (format!("refs/heads/{branch}"), format!("refs/remotes/*/{branch}"));
        let args = ["for-each-ref", &format!("--no-merged={made_at}"), "--format=%(refname)", &own, &others];
        let ahead = run(&self.repo.main, &args).ok()?;
        // If somebody has committed something here, the own branch comes first.
        let remote = ahead.lines().next()?.strip_prefix("refs/remotes/")?;
        Some(format!(
            "{remote} has commits that are not in this checkout; to take them over, run there: git merge {}",
            quoted(remote)
        ))
    }

    /// Does what is still missing in a checkout. `has_files` tells whether its files are complete.
    fn complete(&self, slot: &mut Slot, has_files: bool) -> Result<Report> {
        let (site, mut report) = (self.site(), Report::default());
        let mut of_original: Vec<String> = slot.copied.as_deref().and_then(about_databases).into_iter().collect();
        let (had_ports, has_ports) = (slot.base_port != 0, self.has_ports(slot));
        let known: Vec<String> = slot.databases.iter().map(|copy| copy.name.clone()).collect();
        if !has_ports {
            of_original.extend(site.lead_links_here(slot)?);
            slot.problems = vec![UNFINISHED.to_owned()];
            slot.ports.clear();
            slot.history.extend(of_original.iter().cloned());
            self.claim_ports(slot)?;
        }
        if has_files && slot.arriving.is_empty() {
            site.retry(slot, &mut report)?;
        } else {
            if let Some(aside) = self.take_out_copies(slot)? {
                report.notes.push(format!(
                    "files were copied again after an interruption; those that were different are kept for {KEPT_DAYS} \
                     days in {}",
                    aside.dir.display()
                ));
            }
            report.notes.extend(of_original);
            site.adopt(slot, &mut report)?;
        }
        // What was only copied now is nobody's work yet.
        let writes = step("look at databases", || site.writes(slot)).unwrap_or_default().into_iter();
        slot.writes.extend(writes.filter(|(name, _)| !known.contains(name)));
        slot.problems.clone_from(&report.problems);
        slot.notes.clone_from(&report.notes);
        if had_ports && !has_ports {
            // Whoever comes later finds the new ones.
            let what = "another checkout has its ports now, so it has got new ones; start its servers again";
            report.notes.push(what.into());
        }
        Ok(report)
    }

    /// Makes the directory for new checkouts. If it is inside of the main checkout, git must not take them for new files
    /// there.
    fn make_root(&self) -> Result<Option<String>> {
        fs::create_dir_all(&self.root).map_err(|error| no_place(&self.root, &error))?;
        let main = &self.repo.main;
        let inside = self.root.strip_prefix(main).ok().filter(|dir| !dir.as_os_str().is_empty()).map(Path::to_path_buf);
        match inside {
            Some(dir) if git::ignored_among(main, std::slice::from_ref(&dir))?.is_empty() => {
                Ok(self.repo.exclude(&[dir]))
            }
            _ => Ok(None),
        }
    }

    /// Makes a new checkout.
    fn grow(&self, mut slot: Slot, lock: Lock, target: Target) -> Result<Given> {
        let mut report = Report::default();
        match self.site().grow(&mut slot, &target, &mut report) {
            Ok(()) => {}
            // All files are there, so somebody may have begun to work with them.
            Err(error) if slot.phase == Phase::Ready => report.problems.push(format!("{error:#}")),
            Err(error) => {
                // Nobody has got it yet, so all of it is from us. If this fails as well, the next command does it: the
                // reason for all of it is more important.
                let _ = self.throw_away(slot);
                return Err(error);
            }
        }
        self.hand_over(slot, lock, Source::Grown, target, report)
    }

    /// Prepares a checkout that another branch has used. `None` if that turns out to be impossible.
    fn reuse(&self, mut slot: Slot, lock: Lock, target: Target, notes: &mut Vec<String>) -> Result<Option<Given>> {
        // One that was copied together with its repository belongs to this one only after that.
        if !self.has_ports(&slot) {
            self.claim_ports(&mut slot)?;
        }
        if !self.is_vacant(&slot) {
            return self.put_back(&slot).map(|()| None);
        }
        if !(slot.base_port..slot.base_port + BLOCK).all(is_free) {
            // Whoever uses them does not stand here, so only the ports are lost.
            Registry::open()?.release(slot.base_port, &self.store.file(&slot.id))?;
            self.claim_ports(&mut slot)?;
        }
        self.remove_old_locks(&slot)?;
        let (before, unchanged) = (git::head(&self.admin(&slot.id))?, slot.clone());
        let begin = |slot: &mut Slot, ignored: &[PathBuf], report: &mut Report| {
            // If that was interrupted before, there are two places.
            let dir = slot.aside.take().map(|name| self.store.kept().join(name));
            let old = dir.and_then(|dir| self.asides().into_iter().find(|aside| aside.dir == dir));
            let new = match self.set_aside(slot, slot.last_name().map(str::to_owned), ignored) {
                Ok(aside) => aside,
                // For example because they belong to another user.
                Err(_) => return Ok(false),
            };
            report.notes.extend(old.into_iter().chain(new).map(|aside| aside.note()));
            slot.phase = Phase::Changing;
            slot.last = None;
            slot.commit = None;
            slot.index = None;
            self.store.save(slot).map(|()| true)
        };
        let mut report = Report::default();
        let reused = if has_moved_on(&slot, &before) {
            Ok(false)
        } else {
            self.site().reuse(&mut slot, &target, begin, &mut report)
        };
        match reused {
            Ok(true) => self.hand_over(slot, lock, Source::Reused, target, report).map(Some),
            // As in a new one, somebody may have begun to work there.
            Err(error) if slot.phase == Phase::Ready => {
                report.problems.push(format!("{error:#}"));
                self.hand_over(slot, lock, Source::Reused, target, report).map(Some)
            }
            Ok(false) => self.leave_to_user(slot).map(|()| None),
            Err(error) => {
                // Files may have been set aside before that.
                notes.append(&mut report.notes);
                if git::head(&self.admin(&slot.id)).is_ok_and(|head| head == before) {
                    self.forget_branch(&slot);
                    // Git refuses some branches before it changes anything. With others it stops half-way, or because of
                    // what somebody has written there in the meantime.
                    if work::find(&self.repo, &slot.path).is_ok_and(|found| found.work.is_empty()) {
                        self.put_back(&Slot { packages: slot.packages, ..unchanged })?;
                    } else {
                        self.discard(slot)?;
                    }
                } else {
                    self.throw_away(slot)?;
                }
                Err(error)
            }
        }
    }

    /// Makes a checkout available again that was picked but not changed.
    fn put_back(&self, slot: &Slot) -> Result<()> {
        self.store.save(&Slot { phase: Phase::Free, lease: None, runs: Vec::new(), ..slot.clone() })
    }

    /// Leaves a checkout to whoever has worked in it, although nobody had got it. That is not ours to judge, so it is
    /// treated like any other work.
    fn leave_to_user(&self, slot: Slot) -> Result<()> {
        let (name, sealed) = if slot.is_partial() {
            // This is how everybody sees that files may be missing.
            (slot.name(), 0)
        } else {
            // If it was picked for a branch, the work in it has nothing to do with that one.
            (&*slot.id, slot.sealed)
        };
        let name = self.branch_of(&slot).unwrap_or_else(|| name.to_owned());
        let (agent, places) = (None, Vec::new());
        let lease = Lease { name, since: now(), made_at: None, commit: None, holder: None, agent, places };
        let (lease, runs, left) = (Some(lease), Vec::new(), git::head(&self.admin(&slot.id)).ok());
        self.store.save(&Slot { phase: Phase::Kept, lease, runs, spent: false, left, sealed, used: now(), ..slot })
    }

    /// Whether nobody stands in a free checkout, and it is in order.
    fn is_vacant(&self, slot: &Slot) -> bool {
        self.ensure_made_here(&slot.key).is_ok()
            && (self.is_connected(slot) || self.reconnect(slot))
            && step("look for processes", || is_deserted(&slot.path))
    }

    fn hand_over(&self, mut slot: Slot, lock: Lock, source: Source, target: Target, report: Report) -> Result<Given> {
        slot.problems.clone_from(&report.problems);
        slot.notes.clone_from(&report.notes);
        slot.writes = step("look at databases", || self.site().writes(&slot)).unwrap_or_default();
        slot.finished = slot.clock()?;
        slot.phase = Phase::Ready;
        slot.used = now();
        self.store.save(&slot)?;
        drop(lock);
        if cfg!(target_os = "macos") {
            // The system examines every program before its first start. That need not wait until then.
            let _ = shell::in_background(&[OsStr::new("prescan"), slot.path.as_os_str()]);
        }
        // A script may write its first file at once, and that must not look like one of ours.
        fsx::wait_past(slot.finished.into(), slot.path.parent().unwrap_or(&self.root));
        Ok(Given { slot, source, origin: Some(target), report })
    }

    /// Fails if files are missing in a checkout, because its preparation goes on somewhere else or was interrupted.
    fn ensure_complete(&self, slot: &Slot) -> Result<()> {
        if !slot.is_begun() {
            return Ok(());
        }
        let word = self.word_for(slot);
        let state = if is_busy_elsewhere(slot) {
            "goes on in another container or on another machine, unless it was interrupted there"
        } else {
            "was interrupted"
        };
        let force = if blind_spot(slot).is_some() { "--force " } else { "" };
        bail!(
            "the preparation of {word} {state}\n\
             To delete it with everything that somebody may have put into {}: agentree rm --purge {force}{word}",
            slot.path.display()
        )
    }

    /// Prepares a worktree that git or another tool has made, or one of ours that somebody has gone back to after it was
    /// given up. It may hold work, so it is not ours to delete, not even if we are interrupted.
    pub fn adopt(&self, top: &Path, holder: Option<Holder>) -> Result<Given> {
        ensure!(top != self.repo.main, "this is the main checkout, which all others are copied from");
        let admin = git::git_dir(top)?;
        let id = file_name(&admin);
        let Some(_lock) = self.wait_for(&id)? else {
            let slot = self.store.load(&id).with_context(|| format!("somebody else prepares {}", top.display()))?;
            return Ok(Given { slot, source: Source::Known, origin: None, report: Report::default() });
        };
        // If we were interrupted before it got ports, nothing else has happened either.
        let known = self.read_locked(&id)?.filter(|slot| slot.base_port != 0 || slot.copied.is_some());
        let known = known.or_else(|| Some(copied(self.left_behind(&id)?, top.to_owned())));
        if let Some(slot) = known.as_ref().filter(|slot| !slot.adopted && is_known(slot, &admin)) {
            self.ensure_complete(slot)?;
        }
        let mut slot = match known {
            Some(slot) if is_marked(&admin) => slot,
            // Somebody has deleted that one and has made another one of the same name.
            Some(mut old) => {
                self.part_with_services(&mut old)?;
                Slot { adopted: true, base_port: old.base_port, key: old.key, ..blank(id.clone(), top.to_owned()) }
            }
            None => {
                let _choosing = self.store.lock()?;
                self.register(Slot { adopted: true, ..blank(id.clone(), top.to_owned()) })?
            }
        };
        // Git repairs only its own link, not those of submodules. If nobody has moved it, they are probably in order, and
        // nothing is wrong if we cannot write to them.
        let connected = self.connect(&id, top);
        if !same(&slot.path, top) {
            connected?;
            slot.path = top.to_owned();
        }
        let (mut source, mut notes) = (Source::Known, Vec::new());
        if slot.phase == Phase::Ready {
            seat(&mut slot, holder);
        } else {
            source = Source::Grown;
            if slot.phase == Phase::Kept {
                notes.extend(self.attach(&mut slot)?);
                source = Source::Returned;
            }
            if slot.phase == Phase::Free {
                notes = self.notes_about_files(&slot);
            }
            if matches!(slot.phase, Phase::Free | Phase::Trash) {
                // Whoever has given it back was told that they are deleted.
                self.part_with_services(&mut slot)?;
            }
            let made_at = self.return_branch(&mut slot);
            let agent = made_at.as_ref().map(|_| Agent::default());
            let name = match git::head(&admin)? {
                Head::Branch(branch) => branch,
                Head::Detached(_) if source == Source::Returned => slot.name().to_owned(),
                Head::Detached(_) => id,
            };
            let places = vec![Place::here().clone()];
            let commit = slot.lease.take().and_then(|lease| lease.commit);
            slot.lease = Some(Lease { name, since: now(), made_at, commit, holder, agent, places });
            slot.phase = Phase::Ready;
            slot.left = None;
            slot.spent = false;
            slot.problems = vec![UNFINISHED.to_owned()];
        }
        notes.extend(self.bring_back(&mut slot));
        self.store.save(&slot)?;
        mark(&admin)?;
        fsx::remove(&admin.join(LEFT))?;
        let has_files = source == Source::Known && !(slot.adopted && slot.is_unfinished());
        let mut report = self.complete(&mut slot, has_files)?;
        report.notes.extend(notes.into_iter().chain(self.about_remote(&slot)));
        slot.used = now();
        self.store.save(&slot)?;
        // Tools that make and delete worktrees themselves call nothing else.
        self.sweep();
        self.tidy_later();
        Ok(Given { slot, source, origin: None, report })
    }
}

/// Writes down who has come to a checkout. It stays with whoever has it: a person, or an agent that still works there.
/// Otherwise it would count as abandoned as soon as the visitor is gone.
pub fn seat(slot: &mut Slot, visitor: Option<Holder>) {
    let is_used_elsewhere = slot.is_used_elsewhere();
    let Some(lease) = &mut slot.lease else { return };
    let is_there = |user: &Holder| lease.process_of(user).is_some();
    slot.runs.retain(is_there);
    let is_working = lease.user().is_some_and(|user| is_used_elsewhere || is_there(user));
    if lease.holder.is_some() && !is_working {
        lease.holder = visitor;
        if let Some(agent) = &mut lease.agent {
            agent.stop = None;
        }
    } else if let Some(guest) = visitor
        && lease.holder.as_ref() != Some(&guest)
        && !slot.runs.contains(&guest)
    {
        slot.runs.push(guest);
    }
    // Each start of a container is another place, and so is each command in a sandbox.
    lease.places.retain(|place| !place.is_gone());
    if !lease.places.contains(Place::here()) {
        lease.places.push(Place::here().clone());
    }
}

/// Finds the checkout that contains `dir`, like [`state::containing`]. If somebody has moved or copied the repository,
/// what is known about it is put right first.
pub fn containing(dir: &Path) -> Result<Option<(Store, Slot)>> {
    let found = state::containing(dir);
    if let Some((store, _)) = &found
        && store.outdated_home(store.dir.parent().unwrap_or(&store.dir))?.is_some()
    {
        Pool::open(dir)?;
        return Ok(state::containing(dir));
    }
    Ok(found)
}

/// What to say about the databases and containers of the checkout from which one was copied.
fn about_databases(original: &Slot) -> Option<String> {
    let databases = original.copies().into_keys();
    let names: Vec<&str> = databases.chain(original.compose.iter().map(String::as_str)).collect();
    (!names.is_empty()).then(|| {
        format!(
            "the repository was copied, so this checkout has new databases and containers; those from before are still \
             there: {}",
            names.join(", ")
        )
    })
}

/// Tells why there cannot be a checkout at a path, and which setting helps.
fn no_place(path: &Path, error: &io::Error) -> anyhow::Error {
    let text = format!("{error}\nTo have checkouts in another place, set dir in {}", config::FILE);
    // Its kind tells others whether a sandbox may be the reason.
    anyhow::Error::from(io::Error::new(error.kind(), text)).context(format!("cannot create {}", path.display()))
}

/// Whether a checkout belongs to a branch or will in a moment.
fn is_in_use(slot: &Slot) -> bool {
    matches!(slot.phase, Phase::Ready | Phase::Chosen | Phase::Changing | Phase::Kept) && slot.lease.is_some()
}

/// Whether somebody has checked out or committed something in a free checkout.
fn has_moved_on(slot: &Slot, head: &Head) -> bool {
    slot.commit.as_ref().is_some_and(|commit| *head != Head::Detached(commit.clone()))
}

fn blank(id: String, path: PathBuf) -> Slot {
    Slot { id, path, begun: now().cast_signed() * 1_000_000_000, used: now(), ..Slot::default() }
}
