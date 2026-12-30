//! What agentree remembers about the checkouts of a repository.
//!
//! Everything is in `<git directory>/agentree`: one file for each checkout, and locks. There is no
//! database, and no process that has to run. Whoever needs the state reads it.

use crate::compose;
use crate::db::{self, redis};
use crate::dotenv::Changes;
use crate::fsx;
use crate::git::{Head, git_dir, is_copy};
use crate::lock::Lock;
use crate::path::{canonical, normalize, same};
use crate::ports::{Registry, Sight};
use crate::procs::{self, Place, Process};
use crate::visitors::names;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A file in git's entry for a worktree. Without it, the entry belongs to another worktree than the one that we know:
/// somebody has deleted that one and made another one of the same name.
const MARK: &str = "known-to-agentree";

/// The problem of a checkout whose preparation goes on, or was interrupted.
pub const UNFINISHED: &str = "the preparation has not come to its end";

/// Marks git's entry for a worktree as one that we know.
pub fn mark(entry: &Path) -> Result<()> {
    let text = "agentree looks after this worktree and gives it packages, ports and databases. See: agentree ls\n";
    fs::write(entry.join(MARK), text).with_context(|| format!("cannot write to {}", entry.display()))
}

pub fn is_marked(entry: &Path) -> bool {
    fsx::exists(&entry.join(MARK))
}

/// Where a file of a worktree is until it is complete, see [`fsx::write_by_draft`]. `entry` is git's directory for it.
pub fn draft_in(entry: &Path) -> Result<PathBuf> {
    let dir = entry.join("agentree");
    fsx::ensure_dir(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    Ok(dir.join("draft"))
}

/// A checkout and everything that belongs to it.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Slot {
    /// Name of git's directory for the worktree, for example `shop-3`.
    pub id: String,
    pub path: PathBuf,
    /// A directory above it, and its number: see [`fsx::number`]. As long as it is there, a missing checkout was deleted.
    /// Otherwise the checkout may still exist where it cannot be seen from here.
    pub within: Option<(PathBuf, String)>,
    /// First of its ports. Zero if it has none yet.
    pub base_port: u16,
    /// What [`Store::key`] was where it was made. Only there may its databases and containers be deleted.
    pub key: String,
    /// Made by git or another tool. We prepare it but never move or delete it.
    pub adopted: bool,
    /// Whether git's hooks led to an adopted one before any command of ours had run there.
    pub own_hooks: Option<bool>,
    pub phase: Phase,
    pub lease: Option<Lease>,
    /// Commands that `agentree run` has started in it, and agents that have come while somebody else had it. Some may
    /// have ended.
    pub runs: Vec<Holder>,
    /// The lease that ended when it was given back.
    pub last: Option<Lease>,
    /// It still has the path at which a branch used it, and must be renamed before another one gets it.
    pub spent: bool,
    /// The id that it had, as long as it is being renamed.
    pub before: Option<String>,
    /// What was checked out when it was given up with work in it. Since then, git thinks of a commit only, so that the
    /// branch can be checked out elsewhere. See also [`Self::is_missed`].
    pub left: Option<Head>,
    /// What was checked out when it was given back. If it is something else now, somebody uses it.
    pub commit: Option<String>,
    /// Identifies the contents of git's index at that time.
    pub index: Option<String>,
    /// What is installed: a fingerprint for each lockfile. It is empty as long as the packages are not those that the branch
    /// wants.
    pub packages: BTreeMap<String, String>,
    /// When all files were there that we put into it, in nanoseconds since 1970 by its clock, see [`Slot::clock`]. What
    /// has come or changed later may be somebody's work.
    pub sealed: i64,
    /// When we began with that, also in a worktree that somebody else has made.
    pub begun: i64,
    /// When the commands of the project had ended as well: those that install packages and those of the configuration.
    /// Before that, nobody was told that it is ready.
    pub finished: i64,
    /// SQLite databases that could not be copied, for example because they were locked.
    pub missing: Vec<PathBuf>,
    /// What the configuration has told it to share with the main checkout, for the present branch or an earlier one.
    pub shared: BTreeSet<PathBuf>,
    /// The directory below [`Store::kept`] to which files are being moved that only this checkout has. Whoever has the
    /// checkout after an interruption needs them.
    pub aside: Option<String>,
    /// The databases that belong to it. Some may be yet to come: see [`Slot::copies`].
    pub databases: Vec<db::Copy>,
    /// The same for those that the configuration describes: the original and our copy.
    pub other_databases: Vec<(String, String)>,
    pub redis: Vec<redis::Share>,
    /// What [`db::Copy::writes`] was for each of its Postgres databases, by name, at the end of the preparation.
    pub writes: BTreeMap<String, String>,
    /// New port for each port of the main checkout.
    pub ports: BTreeMap<u16, u16>,
    /// What was replaced in its settings.
    pub changes: Changes,
    /// What earlier preparations have replaced there. A shell that has been open since then still leads to it.
    pub former: Changes,
    /// The checkout of the original, if this one was copied together with the repository and nobody has set it up since.
    /// Until then, its settings lead to ports and databases of that one.
    pub copied: Option<Box<Self>>,
    /// Steps that are not done again if the preparation is repeated.
    pub done: Vec<String>,
    /// The settings with which it was prepared, see [`crate::config::Config::fingerprint`].
    pub settings: u64,
    /// Variables for programs that run in the checkout.
    pub variables: BTreeMap<String, String>,
    /// More of them, by the file that leads to the main checkout and stays as it is, because git does not ignore it. See
    /// [`crate::inherit::variables_of`].
    pub tracked: BTreeMap<PathBuf, BTreeSet<String>>,
    /// Environment files of it and of the main checkout, relative to the top. A shell may have loaded one of them. For those
    /// that git does not ignore here, these are the variables that led to a server or a database when it was prepared, as
    /// they are written there. See [`crate::inherit::unplanned`].
    pub env_files: BTreeMap<PathBuf, BTreeMap<String, String>>,
    /// Where Cargo builds in it, relative to its top. Programs that inherit a variable for a place that all checkouts
    /// would use get this one instead.
    pub cargo: Option<PathBuf>,
    /// Commands that start the project's servers, with the directory of each.
    pub start: Vec<Start>,
    /// Random digits in the names of its databases and Docker Compose projects. They are new for each branch, and nobody
    /// else who uses the same servers has them. So whatever has such a name belongs to the checkout.
    pub tag: String,
    /// Names of its Docker Compose projects, also of those whose files are gone.
    pub compose: Vec<String>,
    /// Variables that lead Compose to the first of them, for shells that keep it from reading `.env`.
    pub compose_variables: BTreeMap<String, String>,
    /// The names of projects that its environment files had before.
    pub names_before: BTreeMap<PathBuf, Option<String>>,
    /// Compose projects of earlier branches that are still to be deleted.
    pub leftovers: Vec<String>,
    /// Its Compose files, as they were when its containers got names and ports.
    pub compose_files: compose::State,
    /// What is being copied from the main checkout into one that may hold somebody's files. If that is interrupted,
    /// nobody can tell which of the copies are complete.
    pub arriving: Vec<PathBuf>,
    /// What whoever works in the checkout should know.
    pub notes: Vec<String>,
    /// Those of the notes that stay when the preparation is repeated, because they are about what was copied.
    pub history: Vec<String>,
    /// Steps that failed: those of the preparation, for whoever works in the checkout, or else those of the cleaning.
    pub problems: Vec<String>,
    /// When we last found that its agent is gone or has stopped, but also a reason not to give it up. In seconds since
    /// 1970, as below.
    pub looked_at: u64,
    /// Seconds since 1970.
    pub used: u64,
}

/// Where a checkout is in its life.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// Picked for a branch, but not changed yet: it is still to be seen whether somebody has worked in it.
    Chosen,
    /// Being prepared, renamed or deleted. Nobody was told to use it, but somebody may have found it. So if that was
    /// interrupted, which means that nobody has its lock, nothing is deleted without a look at what is in it.
    #[default]
    Changing,
    /// Belongs to a branch.
    Ready,
    /// Given up together with work that is not in git, or not given back completely. Can be brought back for some time.
    Kept,
    /// Waits for the next branch.
    Free,
    /// Will be deleted by a background process.
    Trash,
}

/// Who uses a checkout, and for what.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    /// The name that was asked for, normally the branch.
    pub name: String,
    /// Seconds since 1970.
    pub since: u64,
    /// Commit at which agentree made the branch, if it did.
    #[serde(default)]
    pub made_at: Option<String>,
    /// The commit that was asked for, if it was not a branch.
    #[serde(default)]
    pub commit: Option<String>,
    /// The agent or command that uses the checkout. `None` for a person.
    #[serde(default)]
    pub holder: Option<Holder>,
    /// Which agent of the holder it was made for, if Claude Code has asked for it.
    #[serde(default)]
    pub agent: Option<Agent>,
    /// Where agentree was asked for the checkout.
    #[serde(default)]
    pub places: Vec<Place>,
}

/// A session or a subagent of Claude Code.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// `None` until it has started in the checkout.
    pub id: Option<String>,
    /// Somebody may go on with a session later, but not with a subagent once its session has ended.
    #[serde(default)]
    pub is_session: bool,
    #[serde(default)]
    pub stop: Option<Stop>,
}

/// How an agent has stopped. Another hook may send it back to work, and Claude Code does not tell us that, but then its
/// conversation goes on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stop {
    conversation: PathBuf,
    /// Of the file with the conversation, when it has stopped.
    size: u64,
}

/// A process that uses a checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub pid: u32,
    pub started: u64,
    pub name: String,
}

/// How to start one of the project's servers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    /// Relative to the top of the checkout.
    pub dir: PathBuf,
    pub command: String,
    pub port: u16,
}

impl Slot {
    /// Reads the description of a checkout.
    pub fn read(file: &Path) -> Option<Self> {
        let record: Value = serde_json::from_slice(&fsx::read(file).ok()?).ok()?;
        // Every record has these. Without one of them, nobody knows what may be done with the checkout.
        if ["id", "path", "base_port", "phase"].iter().any(|name| record.get(name).is_none()) {
            return None;
        }
        let slot: Self = serde_json::from_value(record).ok()?;
        // The network drive may have got a letter since then.
        Some(Self { path: normalize(&slot.path), ..slot })
    }

    /// The name under which the checkout was given out. Somebody may have checked out another branch since.
    pub fn name(&self) -> &str {
        self.lease.as_ref().map_or(&self.id, |lease| &lease.name)
    }

    /// The name under which it was given out before it was given back.
    pub fn last_name(&self) -> Option<&str> {
        self.last.as_ref().map(|last| &*last.name)
    }

    /// See [`Lease::agent`].
    pub fn agent(&mut self) -> Option<&mut Agent> {
        self.lease.as_mut()?.agent.as_mut()
    }

    /// The programs that use the checkout at the moment, even if none of them stands in it, each with its process. The one
    /// that has it comes first.
    pub fn users(&self) -> impl Iterator<Item = (&Holder, Process)> {
        let lease = self.lease.as_ref();
        let known = lease.and_then(Lease::user).into_iter().chain(&self.runs);
        known.filter_map(move |user| Some((user, lease?.process_of(user)?)))
    }

    /// Whether the preparation goes on, or was interrupted, before all files are there.
    pub fn is_begun(&self) -> bool {
        self.phase == Phase::Chosen || self.is_partial()
    }

    /// Whether files of its branch may be missing in it.
    pub fn is_partial(&self) -> bool {
        // Whoever has worked in such a checkout keeps it as it is.
        let is_left = self.phase == Phase::Kept && !self.adopted && self.sealed == 0;
        is_left || self.phase == Phase::Changing
    }

    /// Whether the preparation goes on, or was interrupted, when all files are there.
    pub fn is_unfinished(&self) -> bool {
        self.problems.iter().any(|problem| problem == UNFINISHED)
    }

    /// Whether it waits for a branch, and nobody has deleted it by hand.
    pub fn is_unused(&self) -> bool {
        self.phase == Phase::Free && fsx::exists(&self.path)
    }

    /// Whether nobody has given it up, but its directory was not there when we looked. Until somebody else asks for its
    /// branch, it has that one.
    pub fn is_missed(&self) -> bool {
        self.phase == Phase::Kept && self.left.is_none()
    }

    fn ensure_tag(&mut self) {
        if self.tag.is_empty() {
            self.tag = format!("{:08x}", random() >> 32);
        }
    }

    /// The beginning of the names of its Docker Compose projects. It stays the same if somebody moves the checkout.
    pub fn project_prefix(&mut self) -> String {
        self.ensure_tag();
        format!("{}-{}", self.id, self.tag)
    }

    /// Text that is added to the names of its databases.
    pub fn suffix(&mut self) -> String {
        self.ensure_tag();
        format!("_{}", self.tag)
    }

    /// Writes down names of Compose projects. Those that are known stay, because their containers may still be there.
    pub fn add_projects(&mut self, names: &[String]) {
        let new: Vec<String> = names.iter().filter(|name| !self.compose.contains(name)).cloned().collect();
        self.compose.extend(new);
    }

    /// Whether a step need not be done again.
    pub fn has_done(&self, step: &str) -> bool {
        self.done.iter().any(|done| done == step)
    }

    /// The names of the databases that it has got, each with that of the original, unless the project has made it itself.
    pub fn copies(&self) -> BTreeMap<&str, Option<&str>> {
        let there = self.databases.iter().filter(|copy| copy.origin.is_some());
        let others = self.other_databases.iter().filter(|(_, name)| self.has_done(&database_step(name)));
        let others = others.map(|(source, name)| (&**name, Some(&**source)));
        there.map(|copy| (&*copy.name, copy.original())).chain(others).collect()
    }

    /// The time that a file gets which is made in the checkout now, in nanoseconds since 1970. Git's directory may be
    /// on another volume, with a clock that runs differently.
    pub fn clock(&self) -> Result<i64> {
        Ok(i64::try_from(fsx::now(self.path.parent().unwrap_or(&self.path))?)?)
    }

    /// Whether somebody may use it where we cannot see that, such as outside of the container that we are in.
    pub fn is_used_elsewhere(&self) -> bool {
        self.lease.iter().flat_map(|lease| &lease.places).any(Place::is_hidden)
    }
}

/// The step of a preparation in which a command of the configuration makes a database.
pub fn database_step(name: &str) -> String {
    format!("database {name}")
}

impl Lease {
    /// The program for which the checkout is there. `None` for a person, and for a subagent that has stopped, although the
    /// session to which it belongs goes on.
    pub fn user(&self) -> Option<&Holder> {
        self.holder.as_ref().filter(|_| self.stop().is_none())
    }

    /// How its agent has stopped, unless it goes on.
    pub fn stop(&self) -> Option<&Stop> {
        self.agent.as_ref()?.stop.as_ref().filter(|stop| stop.is_final().unwrap_or(false))
    }

    /// Finds the process of a user, if it is still there.
    pub fn process_of(&self, user: &Holder) -> Option<Process> {
        let is_it = |process: &Process| process.started == user.started;
        let has_another_number = || self.places.iter().any(Place::shares_kernel);
        let by_start = || procs::all().into_iter().find(is_it);
        procs::find(user.pid).filter(is_it).or_else(|| if has_another_number() { by_start() } else { None })
    }
}

impl Stop {
    /// `None` if there is no conversation, so that nobody can tell whether it goes on.
    pub fn new(conversation: &Path) -> Option<Self> {
        let size = fs::metadata(conversation).ok()?.len();
        Some(Self { conversation: conversation.to_owned(), size })
    }

    /// Whether nothing has followed in the conversation apart from what other hooks have printed.
    fn is_final(&self) -> Result<bool> {
        let mut file = File::open(&self.conversation)?;
        if file.metadata()?.len() < self.size {
            return Ok(false);
        }
        file.seek(SeekFrom::Start(self.size))?;
        for line in BufReader::new(file).lines() {
            let entry: Value = serde_json::from_str(&line?)?;
            let kind = entry["attachment"]["type"].as_str().unwrap_or_default();
            if !["hook_success", "hook_system_message", "hook_non_blocking_error"].contains(&kind) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Where git's directory of the repository was when we last looked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Home {
    pub path: PathBuf,
    /// Tells databases of this repository from those of others. Stays the same when the repository is moved.
    pub key: String,
    /// Where it was before. A checkout that was moved together with the repository still leads there.
    #[serde(default)]
    pub before: Vec<PathBuf>,
}

/// Seconds since 1970.
pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

/// A random number. The standard library has no other source of them.
pub fn random() -> u64 {
    std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), 0)
}

/// The state of all checkouts of a repository.
#[derive(Debug, Clone)]
pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn create(&self) -> Result<PathBuf> {
        let slots = self.dir.join("slots");
        let made =
            fsx::ensure_dir(&slots).or_else(|_| fsx::ensure_dir(&self.dir).and_then(|()| fsx::ensure_dir(&slots)));
        made.with_context(|| format!("cannot create {}", slots.display()))?;
        Ok(slots)
    }

    /// The file that holds the state of a checkout.
    pub fn file(&self, id: &str) -> PathBuf {
        self.dir.join("slots").join(format!("{id}.json"))
    }

    /// A file that is only there for its time, see [`Sight::changed`]. None that we use will do: macOS notes in a file
    /// which program has last opened it for writing, and that changes the time as well.
    fn identity(&self) -> PathBuf {
        self.dir.join("identity")
    }

    /// A list of [steps](Slot::done), one in each line. Commands add to it what they have completed, even if we were
    /// killed before that.
    pub fn record(&self, id: &str) -> PathBuf {
        self.dir.join("slots").join(format!("{id}.done"))
    }

    /// Held for a moment while checkouts are chosen or numbers are given out.
    pub fn lock(&self) -> Result<Lock> {
        self.create()?;
        Lock::take(&self.dir.join("lock"))
    }

    /// Held as long as somebody changes a checkout. Waits for others. Fails if what keeps the lock is not agentree, but a
    /// program that is left of an interrupted one: servers never end.
    pub fn lock_slot(&self, id: &str) -> Result<Lock> {
        let (mut has_told, mut seconds) = (false, 0);
        loop {
            if let Some(lock) = self.lock_slot_within(id, Duration::from_secs(1))? {
                return Ok(lock);
            }
            let left = self.left_behind(id);
            let name = self.load(id).map_or_else(|| id.to_owned(), |slot| slot.name().to_owned());
            if !has_told {
                let who = if left.is_empty() { "another agentree".to_owned() } else { names(&left) };
                eprintln!("waiting until {who} is done with the checkout of {name}");
                has_told = true;
            }
            // Agentree may have ended a moment ago, and what was interrupted together with it may need another one.
            seconds = if left.is_empty() { 0 } else { seconds + 1 };
            let numbers = left.iter().map(|process| format!(" {}", process.pid)).collect::<String>();
            ensure!(
                seconds < 5,
                "an agentree that was interrupted has left {} running, which keeps the checkout of {name} locked.\n\
                 If nobody needs that any more: kill{numbers}",
                names(&left)
            );
        }
    }

    /// Like [`Self::lock_slot`], but returns `None` instead of waiting.
    pub fn try_lock_slot(&self, id: &str) -> Result<Option<Lock>> {
        self.create()?;
        Ok(Lock::try_take(&self.lock_file(id))?.map(Lock::share_with_children))
    }

    fn lock_file(&self, id: &str) -> PathBuf {
        self.dir.join("slots").join(format!("{id}.lock"))
    }

    /// Programs that keep a checkout locked although the agentree that has started them is gone.
    fn left_behind(&self, id: &str) -> Vec<Process> {
        let found = procs::having_open(&self.lock_file(id));
        let own = procs::program(std::process::id());
        // Somebody may have given it another name, or replaced it by a new version since it was started.
        let is_agentree = |process: &Process| {
            process.name.starts_with("agentree") || own.is_some() && procs::program(process.pid) == own
        };
        if found.iter().any(is_agentree) { Vec::new() } else { found }
    }

    /// Like [`Self::lock_slot`], but returns `None` if others keep the lock for longer than `patience`.
    pub fn lock_slot_within(&self, id: &str, patience: Duration) -> Result<Option<Lock>> {
        let start = Instant::now();
        loop {
            match self.try_lock_slot(id)? {
                None if start.elapsed() < patience => std::thread::sleep(Duration::from_millis(5)),
                result => return Ok(result),
            }
        }
    }

    /// Whether another agentree changes a checkout at the moment.
    pub fn is_in_work(&self, id: &str) -> bool {
        matches!(self.try_lock_slot(id), Ok(None)) && self.left_behind(id).is_empty()
    }

    /// Held while somebody asks another repository for new commits. Others wait for the answer.
    pub fn lock_fetching(&self) -> Result<Lock> {
        self.create()?;
        Lock::take(&self.dir.join("fetching.lock"))
    }

    /// Held by the background process that deletes things. There is never more than one.
    pub fn try_lock_cleaning(&self) -> Result<Option<Lock>> {
        self.create()?;
        Lock::try_take(&self.dir.join("cleaning.lock"))
    }

    /// Changes what is known about a checkout, and returns that. `None` if somebody else is at work on it for a long time.
    pub fn change(&self, id: &str, change: impl FnOnce(&mut Slot)) -> Result<Option<Slot>> {
        let lock = self.lock_slot_within(id, Duration::from_secs(10))?;
        let Some(mut slot) = lock.as_ref().and_then(|_| self.load(id)) else { return Ok(None) };
        change(&mut slot);
        self.save(&slot).map(|()| Some(slot))
    }

    pub fn load(&self, id: &str) -> Option<Slot> {
        let mut slot = Slot::read(&self.file(id))?;
        let record = fs::read_to_string(self.record(id)).unwrap_or_default();
        let new: Vec<String> = record.lines().filter(|step| !slot.has_done(step)).map(str::to_owned).collect();
        slot.done.extend(new);
        Some(slot)
    }

    /// All checkouts, ordered by the number in their name.
    pub fn all(&self) -> Vec<Slot> {
        let entries = fs::read_dir(self.dir.join("slots")).into_iter().flatten().flatten();
        // Btrfs may leave out a file that somebody replaces at this moment, but not the lock that belongs to it.
        let id = |name: &str| Some(name.strip_suffix(".json").or_else(|| name.strip_suffix(".lock"))?.to_owned());
        let ids: BTreeSet<String> = entries.filter_map(|entry| id(entry.file_name().to_str()?)).collect();
        let mut slots: Vec<Slot> = ids.iter().filter_map(|id| self.load(id)).collect();
        slots.sort_by_key(|slot| (slot.id.len(), slot.id.clone()));
        slots
    }

    /// The files that describe checkouts, in no particular order.
    pub fn files(&self) -> impl Iterator<Item = PathBuf> {
        let entries = fs::read_dir(self.dir.join("slots")).into_iter().flatten().flatten().map(|entry| entry.path());
        entries.filter(|file| file.extension().is_some_and(|end| end == "json"))
    }

    /// Those of them that say nothing: after a power failure they can be empty.
    pub fn unreadable(&self) -> Vec<PathBuf> {
        // Others may be giving a checkout away at this moment.
        let mut found: Vec<PathBuf> =
            self.files().filter(|file| Slot::read(file).is_none() && fsx::exists(file)).collect();
        found.sort();
        found
    }

    pub fn save(&self, slot: &Slot) -> Result<()> {
        self.create()?;
        // If it is missing, there may be other directories above it now.
        let within = if fsx::exists(&slot.path) { self.within(&slot.path) } else { slot.within.clone() };
        let text = serde_json::to_vec_pretty(&Slot { within, ..slot.clone() })?;
        // Variables may contain a password.
        fsx::write_private(&self.file(&slot.id), &text)
    }

    /// See [`Slot::within`].
    fn within(&self, path: &Path) -> Option<(PathBuf, String)> {
        let is_on_volume = |dir: &&Path| fsx::is_on_one_volume(dir, path);
        // Whoever deletes a checkout may delete directories above it, too, but hardly one that the repository is in as well.
        let common = path.ancestors().find(|dir| self.dir.starts_with(dir)).filter(is_on_volume);
        // Another volume may not be mounted. The highest directory there tells that, except for the top of the volume, which
        // has the same number on many of them.
        let is_below_top = |dir: &&Path| dir.parent().as_ref().is_some_and(is_on_volume);
        let highest = || path.ancestors().skip(1).take_while(is_below_top).last();
        let dir = common.or_else(highest).or(path.parent())?;
        Some((dir.to_owned(), fsx::number(dir)?))
    }

    pub fn forget(&self, id: &str) -> Result<()> {
        fsx::remove(&self.file(id))?;
        fsx::remove(&self.record(id))?;
        fsx::remove(&self.lock_file(id))
    }

    /// The next number for a checkout. No number is given out twice, so that a path that was deleted never comes back
    /// with other contents. The caller must hold the lock. `shared` is a file with the last number that any clone has
    /// given out there, see [`crate::ports::last_number_at`].
    pub fn next_number(&self, shared: Option<&Path>) -> Result<u32> {
        let own = self.create()?.with_file_name("last-number");
        let last =
            |path: &Path| fs::read_to_string(path).ok().and_then(|text| text.trim().parse().ok()).unwrap_or(0u32);
        let next = last(&own).max(shared.map_or(0, last)) + 1;
        fsx::write_atomic(&own, format!("{next}\n").as_bytes())?;
        if let Some(shared) = shared {
            // In a sandbox, this can be forbidden.
            let _ = fsx::write_atomic(shared, format!("{next}\n").as_bytes());
        }
        Ok(next)
    }

    /// `None` if no checkout was made yet.
    pub fn home(&self) -> Result<Option<Home>> {
        let path = self.dir.join("home.json");
        let home = match fs::read(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => Err(error.into()),
            Ok(text) => serde_json::from_slice(&text).map_err(anyhow::Error::from),
        };
        home.map(Some).with_context(|| format!("cannot read {}", path.display()))
    }

    /// What was written down about a repository at `path`, if this system has not seen it like that.
    pub fn outdated_home(&self, path: &Path) -> Result<Option<Home>> {
        let Some(home) = self.home()? else { return Ok(None) };
        let now = self.sight(path)?;
        let is_known = |seen: Sight| seen.changed == now.changed && seen.number == now.number && same(&seen.path, path);
        // In a sandbox, it may be impossible to ask the registry.
        let is_right = same(&home.path, path)
            && Registry::open().map_or(true, |registry| registry.sight(&home.key).is_some_and(is_known));
        Ok((!is_right).then_some(home))
    }

    /// How the repository at `path` looks at the moment. The time is zero if there is no such file.
    fn sight(&self, path: &Path) -> Result<Sight> {
        let file = self.identity();
        let changed = match fsx::meta(&file) {
            Err(error) if error.kind() == ErrorKind::NotFound => 0,
            meta => i64::try_from(meta.with_context(|| format!("cannot examine {}", file.display()))?.latest)?,
        };
        Ok(Sight { path: path.to_owned(), changed, number: fsx::number(&file) })
    }

    /// Where this system has last seen the original, if this repository is a copy of the one that `home` describes, and not
    /// that one in another place. Somebody may have moved the original and put the copy there.
    pub fn original_of(&self, home: &Home) -> Result<Option<PathBuf>> {
        let seen = Registry::open()?.sight(&home.key);
        let place = seen.as_ref().map_or(&home.path, |sight| &sight.path);
        let there = Self::new(place.join("agentree"));
        let is_there = there.home().ok().flatten().is_some_and(|other| other.key == home.key);
        if is_there && (fsx::is_same(&there.dir, &self.dir) || self.is_visible_in(&there.dir)?) {
            // Other programs may change the time of the file, but then it keeps its number.
            let now = there.sight(place)?;
            let is_other = |seen: &Sight| seen.changed != now.changed && seen.number != now.number;
            return Ok(seen.as_ref().is_some_and(is_other).then(|| place.clone()));
        }
        let is_as_seen = |changed: i64| seen.as_ref().is_none_or(|sight| sight.changed == changed);
        // If both are as this system has seen the original, their volumes do not know the time. If only we are, there is a
        // copy in our old place. And if nothing is there, that proves nothing: its volume may not be mounted.
        let is_copy = !is_as_seen(self.sight(place)?.changed) || is_there && is_as_seen(there.sight(place)?.changed);
        Ok(is_copy.then(|| place.clone()))
    }

    /// Whether the directory `dir` is ours in another place: then a new file is in both. If a volume is mounted twice, the
    /// numbers of its files need not be the same.
    fn is_visible_in(&self, dir: &Path) -> Result<bool> {
        let name = format!("probe-{:016x}", random());
        let probe = self.dir.join(&name);
        fsx::write_atomic(&probe, b"")?;
        let is_there = fsx::exists(&dir.join(name));
        fsx::remove(&probe).map(|()| is_there)
    }

    /// Tells this repository on this system from all others. A copy of it may be on another system and use the same
    /// servers.
    pub fn key(&self) -> Result<String> {
        let home = self.home()?.context("nobody has made a checkout yet")?;
        Ok(home.key + &Registry::open()?.id()?)
    }

    /// Writes down where the repository is now. `earlier` is what we knew about that before; without it, the repository
    /// gets a new key. The caller must hold the lock.
    pub fn move_in(&self, path: &Path, earlier: Option<Home>) -> Result<()> {
        let (key, mut before) = earlier.map_or_else(
            || (format!("{:016x}", random()), Vec::new()),
            |mut home| {
                home.before.push(home.path);
                (home.key, home.before)
            },
        );
        if !fsx::exists(&self.identity()) {
            let text = "By the time of this file, agentree tells the repository from copies of it.\n";
            fsx::write_lasting(&self.identity(), text.as_bytes())?;
        }
        // It may go back and forth between two places, for example if a container sees it somewhere else.
        before.sort_unstable();
        before.dedup();
        before.retain(|known| known != path);
        let sight = self.sight(path)?;
        let home = Home { path: path.to_owned(), key, before };
        fsx::write_lasting(&self.dir.join("home.json"), &serde_json::to_vec_pretty(&home)?)?;
        // In a sandbox, this can be forbidden.
        let _ = Registry::open().and_then(|registry| registry.write_sight(&home.key, &sight));
        Ok(())
    }

    /// Where files go that only a checkout had when it was given up.
    pub fn kept(&self) -> PathBuf {
        self.dir.join("kept")
    }

    /// Where files go that nobody needs, but that we may not delete. Does not exist if there are none.
    pub fn undeletable(&self) -> PathBuf {
        self.dir.join("undeletable")
    }
}

/// Finds the checkout that contains `dir` without running git. `dir` may also be in a submodule: git keeps the repository
/// of that with the checkout, and deletes both together.
pub fn containing(dir: &Path) -> Option<(Store, Slot)> {
    let dir = canonical(dir).ok()?;
    let tops = || dir.ancestors().filter(|dir| fsx::exists(&dir.join(".git")));
    let nearest = git_dir(tops().next()?).ok()?;
    let own = nearest.ancestors().find(|dir| is_marked(dir))?;
    let top = tops().find(|top| git_dir(top).is_ok_and(|dir| same(&dir, own)))?;
    let common = normalize(&own.join(fs::read_to_string(own.join("commondir")).ok()?.trim_end()));
    let store = Store::new(common.join("agentree"));
    // Somebody may have moved it, which is noticed only when agentree looks after it the next time.
    let slot = Slot { path: top.to_path_buf(), ..store.load(own.file_name()?.to_str()?)? };
    (!is_copy(top, own)).then_some((store, slot))
}

#[cfg(test)]
pub mod testing {
    use super::*;

    pub fn slot(id: &str) -> Slot {
        let path = PathBuf::from("/trees").join(id);
        Slot { id: id.to_owned(), path, base_port: 20_010, phase: Phase::Free, ..Slot::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::slot;
    use super::*;
    use serde_json::json;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("agentree"));
        (dir, store)
    }

    #[test]
    fn a_saved_slot_is_loaded_unchanged() {
        let (_dir, store) = store();
        let changes = Changes {
            redis: [((6379, 0), 1)].into(),
            ports: [(3000, 20_010)].into(),
            databases: [((5432, "shop".into()), "shop_1".into())].into(),
            ..Changes::default()
        };
        let slot = Slot { ports: changes.ports.clone(), changes, ..slot("shop-1") };
        store.save(&slot).unwrap();
        assert_eq!(store.load("shop-1"), Some(slot));
    }

    #[test]
    fn a_record_needs_only_what_every_checkout_has_but_all_of_that() {
        let (_dir, store) = store();
        let wanted = slot("shop-1");
        store.save(&wanted).unwrap();
        let known = [
            ("id", json!(wanted.id)),
            ("path", json!(wanted.path)),
            ("base_port", json!(wanted.base_port)),
            ("phase", json!(wanted.phase)),
        ];
        let write = |record: Value| fs::write(store.file("shop-1"), record.to_string()).unwrap();
        write(known.iter().cloned().collect());
        assert_eq!(store.load("shop-1"), Some(wanted));
        for (missing, _) in &known {
            write(known.iter().filter(|(name, _)| name != missing).cloned().collect());
            assert!(store.load("shop-1").is_none() && store.unreadable().len() == 1, "{missing}");
        }
    }

    #[test]
    fn a_step_that_was_completed_without_us_is_known() {
        let (_dir, store) = store();
        store.save(&Slot { done: vec!["one".into()], ..slot("shop-1") }).unwrap();
        fs::write(store.record("shop-1"), "one\ntwo\n").unwrap();
        assert_eq!(store.load("shop-1").unwrap().done, ["one", "two"]);
    }

    #[test]
    fn slots_are_ordered_by_number() {
        let (_dir, store) = store();
        for id in ["shop-10", "shop-9"] {
            store.save(&slot(id)).unwrap();
        }
        let ids: Vec<_> = store.all().into_iter().map(|slot| slot.id).collect();
        assert_eq!(ids, ["shop-9", "shop-10"]);
    }

    #[test]
    fn a_damaged_file_does_not_hide_the_others() {
        let (_dir, store) = store();
        store.save(&slot("shop-1")).unwrap();
        fs::write(store.file("shop-2"), "{").unwrap();
        assert_eq!(store.all().len(), 1);
    }

    /// A link stands for a second mount of a network volume, where files have other numbers.
    #[cfg(unix)]
    #[test]
    fn a_directory_is_recognized_in_another_place() {
        let (dir, store) = store();
        store.create().unwrap();
        let [link, copy] = ["link", "copy"].map(|name| dir.path().join(name));
        std::os::unix::fs::symlink(&store.dir, &link).unwrap();
        fs::create_dir(&copy).unwrap();
        assert!(store.is_visible_in(&link).unwrap() && !store.is_visible_in(&copy).unwrap());
        assert!(fsx::list(&store.dir).unwrap().iter().all(|item| !item.name.to_string_lossy().contains("probe")));
    }

    #[test]
    fn a_checkout_that_is_being_saved_is_in_the_list() {
        let (_dir, store) = store();
        let _lock = store.lock_slot("shop-1").unwrap();
        store.save(&slot("shop-1")).unwrap();
        std::thread::scope(|scope| {
            let saver = scope.spawn(|| (0..500).for_each(|_| store.save(&slot("shop-1")).unwrap()));
            while !saver.is_finished() {
                assert_eq!(store.all().len(), 1);
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_in_a_container_is_found_although_it_has_another_number_there() {
        let this = procs::find(std::process::id()).unwrap();
        let user = Holder { pid: u32::MAX, started: this.started, name: this.name };
        let is_found = |part: &str| {
            let mut place = serde_json::json!(Place::here());
            place[part] = "another".into();
            let lease = serde_json::json!({ "name": "a", "since": 0, "places": [place] });
            serde_json::from_value::<Lease>(lease).unwrap().process_of(&user).is_some()
        };
        assert!(is_found("space"));
        // The space of a container can have the number of one that has ended.
        assert!(is_found("machine"));
        // After a new start of the machine, a program that has started at the same time is another one.
        assert!(!is_found("boot"));
    }

    #[cfg(unix)]
    #[test]
    fn what_a_checkout_shares_with_the_repository_tells_whether_it_was_deleted() {
        let (dir, store) = store();
        let within = |path: &Path| store.within(path).unwrap().0;
        assert_eq!(within(&dir.path().join("trees/deep/shop-1")), dir.path());
        assert_eq!(within(Path::new("/dev/null")), Path::new("/dev"));
        // Whoever has made it may also have made some of the directories above it.
        assert_eq!(within(Path::new("/dev/fd/worktrees/a/shop")), Path::new("/dev/fd"));
    }

    #[test]
    fn a_stop_counts_until_the_conversation_goes_on() {
        let (dir, _) = store();
        let path = dir.path().join("agent.jsonl");
        let is_final = |added: &str| {
            let before = "{\"type\": \"assistant\"}\n";
            fs::write(&path, before).unwrap();
            let stop = Stop::new(&path).unwrap();
            fs::write(&path, format!("{before}{added}")).unwrap();
            stop.is_final().unwrap_or(false)
        };
        let remark = |kind: &str| format!("{{\"type\": \"attachment\", \"attachment\": {{\"type\": \"{kind}\"}}}}\n");
        assert!(is_final("") && is_final(&[remark("hook_success"), remark("hook_system_message")].concat()));
        assert!(!is_final(&[remark("hook_success"), remark("hook_additional_context")].concat()));
        assert!(!is_final("{\"type\": \"user\"}\n") && !is_final("{\"type\": "));
        let stop = Stop::new(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(stop.is_final().is_err() && Stop::new(&path).is_none());
    }

    #[test]
    fn numbers_are_never_given_out_twice() {
        let (_dir, store) = store();
        let _lock = store.lock().unwrap();
        assert_eq!([store.next_number(None).unwrap(), store.next_number(None).unwrap()], [1, 2]);
    }

    #[test]
    fn a_locked_slot_cannot_be_locked_again() {
        let (_dir, store) = store();
        let held = store.lock_slot("shop-1").unwrap();
        assert!(store.try_lock_slot("shop-1").unwrap().is_none());
        drop(held);
        assert!(store.try_lock_slot("shop-1").unwrap().is_some());
    }
}
