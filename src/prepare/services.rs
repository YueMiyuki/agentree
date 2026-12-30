//! Gives a checkout its own settings, databases and hooks.

use super::{Job, Model, Paths, Place, Report, Site, make_parent, put_link};
use crate::compose;
use crate::db::{self, Origin, Outcome, Owner, redis};
use crate::dotenv::{self, Changes, Postgres, RedisDatabase};
use crate::env::{self, Plan};
use crate::fsx::{self, Kind};
use crate::git::{self, run};
use crate::index::Index;
use crate::listing::{self, Extras, Listing};
use crate::needles::Needles;
use crate::par;
use crate::path::file_name;
use crate::policy;
use crate::ports::Registry;
use crate::shell;
use crate::state::{Slot, database_step, draft_in};
use crate::submodules;
use crate::trace::step;
use anyhow::{Context as _, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

impl Site<'_> {
    /// Undoes our changes to the environment files of a worktree that stays although we no longer look after it. Its
    /// databases are deleted, and its ports go to others. Returns the paths of the files. Copies that are not complete go,
    /// too, if their name tells that.
    pub fn put_back_settings(&self, slot: &Slot) -> Result<Vec<PathBuf>> {
        let is_draft = |path: &&PathBuf| policy::is_draft(path) && fsx::is_within(&slot.path, path);
        slot.arriving.iter().filter(is_draft).try_for_each(|path| fsx::remove(&slot.path.join(path)))?;
        let mut ignored = listing::extras(&slot.path, &submodules::files_of(self.repo, &slot.path)?)?.ignored;
        ignored.retain(|path| dotenv::is_env_file(&file_name(path)) || compose::is_ours(&slot.path.join(path)));
        let draft = draft_in(&git::git_dir(&slot.path)?)?;
        let mut changed = Vec::new();
        for path in ignored {
            let file = slot.path.join(&path);
            let (Ok(meta), Some(text)) = (fsx::meta(&file), env::read(&file)) else { continue };
            // What lies behind a link belongs to somebody else.
            if meta.kind != Kind::File {
                continue;
            }
            if compose::is_ours(&file) {
                fsx::remove(&file)?;
                continue;
            }
            let before = settings_before(slot, &path, &text);
            if before.is_empty() && !text.is_empty() {
                fsx::remove(&file)?;
            } else if before != text {
                fsx::replace(&file, Some(&draft), before.as_bytes(), &meta)?;
            } else {
                continue;
            }
            changed.push(path);
        }
        Ok(changed)
    }

    /// Leads the links of a copied checkout that lead into the main checkout of the original to the same place in ours.
    /// Returns what to say about those for which there is nothing.
    pub fn lead_links_here(&self, slot: &Slot) -> Result<Option<String>> {
        let main = &self.repo.main;
        let original = slot.copied.as_ref().and_then(|original| original.variables.get(shell::MAIN));
        let Some(original) = original.filter(|original| Path::new(original) != main) else { return Ok(None) };
        let extras = listing::extras(&slot.path, &submodules::files_of(self.repo, &slot.path)?)?;
        // Git does not name what is in a directory that it ignores as a whole.
        let paths: BTreeSet<&PathBuf> = slot.shared.iter().chain(&extras.ignored).chain(&extras.untracked).collect();
        let mut left = Vec::new();
        for path in paths.into_iter().filter(|path| fsx::is_within(&slot.path, path)) {
            let link = slot.path.join(path);
            let target = fs::read_link(&link).unwrap_or_default();
            match target.strip_prefix(original).map(|inside| main.join(inside)) {
                Ok(ours) if fsx::exists(&ours) => put_link(&ours, &link)?,
                Ok(_) => left.push(path.to_string_lossy()),
                Err(_) => {}
            }
        }
        let (main, names) = (main.display(), left.join(", "));
        let why = format!("still linked to {original}, because {main} does not have it");
        Ok((!left.is_empty()).then(|| format!("{why}; if nobody should write there, delete the link: {names}")))
    }

    /// Whether a file of a checkout has the settings of the main checkout, and nobody but us has changed them.
    pub fn has_settings_of_main(&self, slot: &Slot, path: &Path) -> bool {
        let read = |top: &Path| env::read(&top.join(path));
        let is_same = |text: String| settings_before(slot, path, &text) == read(&self.repo.main).unwrap_or_default();
        dotenv::is_env_file(&file_name(path)) && read(&slot.path).is_some_and(is_same)
    }

    /// The databases that the settings of the main checkout name, with what is needed to connect to them. The arguments
    /// are its files: those that git tracks, those that it ignores and all others.
    pub fn databases_of_main(&self, index: &Index, ignored: &[PathBuf], untracked: &[PathBuf]) -> Originals {
        let input = env::Input {
            main: &self.repo.main,
            top: &self.repo.main,
            index,
            ignored,
            untracked,
            left_behind: &[],
            in_main: &[],
            config: self.config,
            adopted: false,
            names_given: &BTreeSet::new(),
            base_port: 0,
            suffix: "",
            prefix: "",
            given: &BTreeMap::new(),
            undo: &Changes::default(),
            redis: &BTreeMap::new(),
            has_database: &|_| false,
            rules: &|_| BTreeMap::new(),
            compose: &|_| {},
            private: &self.repo.main,
        };
        Originals { postgres: env::databases(&input), redis: env::redis_databases(&input) }
    }

    /// The same for callers that have not read the main checkout.
    pub fn known_databases(&self) -> Result<Originals> {
        let main = &self.repo.main;
        let index = submodules::files_of(self.repo, main)?;
        let Extras { ignored, untracked } = listing::sort_out(main, &index, &Listing::recall(main, &index)?.paths)?;
        Ok(self.databases_of_main(&index, &ignored, &untracked))
    }

    /// See [`Slot::writes`]. Fails if one of the servers does not answer.
    pub fn writes(&self, slot: &Slot) -> Result<BTreeMap<String, String>> {
        if slot.databases.is_empty() {
            return Ok(BTreeMap::new());
        }
        let known = self.known_databases()?.postgres;
        slot.databases.iter().map(|copy| Ok((copy.name.clone(), copy.writes(&known)?))).collect()
    }

    /// Gives the containers of a checkout names, ports and data once more, because somebody has changed Compose files or
    /// the settings that lead to them. Nothing else changes.
    pub fn renew_containers(&self, slot: &mut Slot) -> Result<Report> {
        let job = self.job(&slot.path, Place::Foreign)?;
        let index = submodules::files_of(self.repo, &slot.path)?;
        let servers = slot.databases.iter().map(|copy| copy.port).collect();
        let extras = listing::extras(&slot.path, &index)?;
        let plan =
            job.with_input(slot, &index, &extras, None, false, |_, input| env::plan_containers_again(&input, &servers));
        slot.ports.extend(&plan.ports);
        announce_projects(slot, &plan);
        self.store.save(slot)?;
        let mut report = Report::default();
        job.write_env_files(slot, &plan, &index, &Paths::default(), &mut report)?;
        job.allow_direnv(slot, &plan);
        slot.compose_files = plan.state_of_compose_files(&slot.path);
        let is_of_compose = |name: &str| [compose::NAME, compose::FILES, compose::SEPARATOR].contains(&name);
        slot.variables.retain(|name, _| !is_of_compose(name) || self.config.env.contains_key(name));
        slot.variables.extend(plan.variables);
        slot.compose_variables = plan.compose_variables;
        slot.notes.retain(|note| !note.starts_with(compose::NOTE));
        report.notes.extend(plan.notes);
        slot.notes.extend(report.notes.iter().cloned());
        Ok(report)
    }
}

/// Databases that the main checkout uses.
pub struct Originals {
    pub postgres: Vec<Postgres>,
    pub redis: Vec<(redis::Server, u32)>,
}

/// Says who uses a database in Redis that the settings of the main checkout name.
fn by_main(number: u32) -> (u32, String) {
    (number, "the main checkout".to_owned())
}

/// Writes down the Compose projects of a checkout before its settings lead to them.
pub(super) fn announce_projects(slot: &mut Slot, plan: &Plan) {
    slot.add_projects(&plan.compose);
    // JSON can only hold Unicode.
    let is_wanted = |path: &&PathBuf| dotenv::is_env_file(&file_name(path)) && path.to_str().is_some();
    for path in plan.files.keys().filter(is_wanted) {
        let text = env::read(&slot.path.join(path)).unwrap_or_default();
        let name = dotenv::variables(&text).remove(compose::NAME);
        if !name.as_ref().is_some_and(|name| slot.compose.contains(name)) {
            slot.names_before.insert(path.clone(), name);
        }
    }
}

/// The text of an environment file without what we have changed in it.
fn settings_before(slot: &Slot, path: &Path, text: &str) -> String {
    let slot = slot.copied.as_deref().unwrap_or(slot);
    let mut undo = slot.changes.reversed();
    undo.undo_on_ports_in(text);
    let text = compose::without_ours(&dotenv::rewrite(text, &undo));
    let name = dotenv::variables(&text).remove(compose::NAME);
    // After a checkout was given back, only the tag tells that.
    let is_ours = |name: String| slot.compose.contains(&name) || !slot.tag.is_empty() && name.contains(&slot.tag);
    if !name.is_some_and(is_ours) {
        return text;
    }
    dotenv::reset(&text, compose::NAME, slot.names_before.get(path).and_then(Option::as_deref))
}

impl Job<'_> {
    /// Works out the environment of a checkout. The only thing that this changes are the databases of Redis,
    /// because their numbers are part of the environment.
    pub(super) fn plan(
        &self,
        slot: &mut Slot,
        model: &Model,
        index: &Index,
        extras: &Extras,
        report: &mut Report,
    ) -> Plan {
        let is_again = self.place == Place::Foreign;
        let (plan, shares, failed) = self.with_input(slot, index, extras, Some(model), is_again, |slot, input| {
            let found = env::redis_databases(&input);
            let mut given: BTreeMap<RedisDatabase, u32> = BTreeMap::new();
            let (mut shares, mut failed) = (Vec::new(), Vec::new());
            for (server, source) in &found {
                let port = server.port;
                if self.config().ports.values().any(|own| *own == port)
                    || !env::can_replace_redis(&input, (port, *source))
                {
                    continue;
                }
                let of_main = found.iter().filter(|(other, _)| other.port == port).map(|(_, number)| *number);
                let taken = || self.redis_numbers_in_use(port, model).into_iter().chain(of_main.map(by_main)).collect();
                match step("choose a Redis database", || self.redis_share(slot, server, *source, taken)) {
                    Ok(share) => {
                        given.insert((port, *source), share.number);
                        shares.push(share);
                    }
                    Err(error) => failed.push((server.clone(), error)),
                }
            }
            (env::plan(&env::Input { redis: &given, ..input }), shares, failed)
        });
        for (server, error) in failed {
            let is_known = |text: &str| {
                dotenv::redis_databases(&dotenv::variables(text)).iter().any(|(known, _)| known.port == server.port)
            };
            let (address, advice) = (format!("{}:{}", server.host, server.port), self.advice(&plan, is_known));
            let problem = format!("no database of its own in Redis on {address}: {error:#}{advice}");
            // The main checkout may use several of them.
            if !report.problems.contains(&problem) {
                report.problems.push(problem);
            }
        }
        slot.redis = shares;
        plan
    }

    /// Says where the checkout has its own copy of the settings for a server, which `leads_there` finds by their text. A
    /// correction in the main checkout does not get there.
    fn advice(&self, plan: &Plan, leads_there: impl Fn(&str) -> bool) -> String {
        let is_it = |(path, text): &(&PathBuf, &String)| dotenv::is_env_file(&file_name(path)) && leads_there(text);
        let file = plan.files.iter().find(is_it).map(|(path, _)| self.top.join(path));
        let say =
            |file: PathBuf| format!("; if the settings for it are wrong, correct them in {} as well", file.display());
        file.map(say).unwrap_or_default()
    }

    /// Calls `work` with all that the plan of the checkout is made from. What depends on the main checkout is missing without
    /// a `model`. If `is_again`, somebody has dealt with what kept Compose from reading a project.
    fn with_input<T>(
        &self,
        slot: &mut Slot,
        index: &Index,
        extras: &Extras,
        model: Option<&Model>,
        is_again: bool,
        work: impl FnOnce(&Slot, env::Input) -> T,
    ) -> T {
        let (suffix, prefix) = (slot.suffix(), slot.project_prefix());
        let slot = &*slot;
        let undo = slot.changes.reversed();
        let cache = self.repo().state_dir().join("compose.json");
        // Git deletes and renames this directory together with the checkout.
        let private = git::git_dir(&self.top).unwrap_or_default().join("agentree");
        let rules = |paths: &[PathBuf]| {
            // Git refuses to say something about files behind a link.
            let paths: Vec<PathBuf> = paths.iter().filter(|path| self.is_within(path)).cloned().collect();
            let mut found = BTreeMap::new();
            for (dir, paths) in index.by_repository(&paths) {
                let rules = git::rules_for(&self.top.join(dir), &paths);
                let rules = rules.unwrap_or_else(|_| paths.into_iter().map(|path| (path, false)).collect());
                found.extend(rules.into_iter().map(|(path, is_ignored)| (dir.join(path), is_ignored)));
            }
            found
        };
        let in_main = |model: &Model| env::env_paths(model.index.as_ref(), &model.ignored, &model.untracked);
        let all = if slot.adopted { self.site.store.all() } else { Vec::new() };
        let input = env::Input {
            main: self.main(),
            top: &self.top,
            index,
            ignored: &extras.ignored,
            untracked: &extras.untracked,
            left_behind: model.map_or(&[], |model| &model.untracked),
            in_main: &model.map_or(Vec::new(), in_main),
            config: self.config(),
            adopted: slot.adopted,
            names_given: &all.into_iter().flat_map(|slot| slot.compose).collect(),
            base_port: slot.base_port,
            suffix: &suffix,
            prefix: &prefix,
            given: &slot.ports,
            undo: &undo,
            redis: &BTreeMap::new(),
            has_database: &|database| step("ask Postgres", || db::has_database(database)),
            rules: &rules,
            compose: &|projects| step("ask Compose", || compose::ask(projects, &undo, &cache, &private, is_again)),
            private: &private,
        };
        work(slot, input)
    }

    /// The database in Redis that a checkout has instead of number `source`: the one that it had before, or an empty one
    /// that is not among those in `taken`.
    fn redis_share(
        &self,
        slot: &Slot,
        server: &redis::Server,
        source: u32,
        taken: impl FnOnce() -> BTreeMap<u32, String>,
    ) -> Result<redis::Share> {
        let trusted_ports = &self.config().trusted_ports;
        let before = slot.redis.iter().find(|share| (share.port, share.source) == (server.port, source));
        // If the server does not answer, the checkout keeps it: otherwise it would get that of the main checkout.
        if let Some(share) = before.filter(|share| redis::confirm(server, share, trusted_ports).unwrap_or(true)) {
            return Ok(share.clone());
        }
        let (file, key) = (self.site.store.file(&slot.id), self.site.store.key()?);
        redis::claim(server, source, Owner { file: &file, tag: &slot.tag, key: &key, trusted_ports }, &taken())
    }

    /// Numbers of databases in Redis that somebody uses, although they may be empty at the moment, and who that is: another
    /// checkout on this machine or the main checkout.
    fn redis_numbers_in_use(&self, port: u16, model: &Model) -> BTreeMap<u32, String> {
        let mut users = BTreeMap::new();
        // Ours need not have ports: databases of a checkout may be waiting to be deleted.
        let others = Registry::open().map(|registry| registry.owners()).unwrap_or_default();
        for slot in others.iter().filter_map(|file| Slot::read(file)).chain(self.site.store.all()) {
            let shares = slot.redis.iter().filter(|share| share.port == port);
            users.extend(shares.map(|share| (share.number, slot.id.clone())));
        }
        if let Some(index) = &model.index {
            let of_main = self.site.databases_of_main(index, &model.ignored, &model.untracked).redis;
            let of_main = of_main.into_iter().filter(|(server, _)| server.port == port).map(|(_, number)| number);
            users.extend(of_main.chain(env::redis_numbers(self.main(), index)).map(by_main));
        }
        users
    }

    /// Writes environment files and Compose files. A file is replaced, never opened for writing: it may be a link to a
    /// file that the main checkout uses as well. What somebody has protected in his own worktree stays as it is, unless it
    /// has `arrived` from the main checkout.
    pub(super) fn write_env_files(
        &self,
        slot: &Slot,
        plan: &Plan,
        index: &Index,
        arrived: &Paths,
        report: &mut Report,
    ) -> Result<()> {
        for path in plan.obsolete.iter().filter(|path| self.is_within(path)) {
            fsx::remove(&self.top.join(path))?;
        }
        // Not later: until then, somebody could commit them.
        let mut new: Vec<PathBuf> = plan.files.keys().filter(|path| plan.unruled.contains(*path)).cloned().collect();
        new.retain(|path| self.is_within(path));
        let what = "for Compose, agentree has made files that .git/info/exclude now hides from git in all checkouts";
        match self.exclude(index, &new) {
            None => {
                // The list of a submodule only counts in this checkout.
                new.retain(|path| !index.is_in_submodule(path));
                report.note_files(what, &new);
            }
            failure => report.notes.extend(failure),
        }
        let draft = draft_in(&git::git_dir(&self.top)?)?;
        for (path, text) in plan.files.iter().filter(|(path, _)| self.is_within(path)) {
            let file = self.top.join(path);
            // For a link, this is the file that it leads to.
            let Ok(real) = fs::canonicalize(&file).and_then(|real| fsx::meta(&real)) else {
                make_parent(&file)?;
                fsx::write_by_draft(&file, &draft, text.as_bytes())?;
                continue;
            };
            let is_link = fsx::meta(&file).is_ok_and(|meta| meta.kind == Kind::Link);
            if !is_link && fs::read_to_string(&file).is_ok_and(|old| old == *text) {
                continue;
            }
            if !slot.adopted || arrived.has(path) {
                fsx::replace_copy(&file, Some(&draft), &real, &|new| new.write_all(text.as_bytes()))?;
            } else if let Err(error) = fsx::replace(&file, Some(&draft), text.as_bytes(), &real) {
                report.notes.push(format!(
                    "{} stays as it is, without the ports and databases of this checkout: {error:#}; once it can be \
                     changed, run there: agentree adopt",
                    path.display()
                ));
            }
        }
        for (path, text) in &plan.private_files {
            make_parent(path)?;
            fsx::write_atomic(path, text.as_bytes())?;
        }
        Ok(())
    }

    /// Writes down which databases a checkout is about to get, so that they are found if we are interrupted.
    pub(super) fn announce_databases(&self, slot: &mut Slot, plan: &Plan) {
        for (original, name) in &plan.databases {
            if !slot.databases.iter().any(|copy| copy.is_of(original, name)) {
                slot.databases.push(db::Copy::of(original, name));
            }
        }
        for (at, name) in &plan.other_databases {
            let pair = (self.config().database[*at].name.clone(), name.clone());
            if !slot.other_databases.contains(&pair) {
                slot.other_databases.push(pair);
            }
        }
    }

    /// Copies those databases of the main checkout that the checkout does not have yet. `slot` describes it as it was
    /// before they were `announced`. Returns these without those that could not be copied.
    pub(super) fn copy_databases(
        &self,
        slot: &Slot,
        announced: Vec<db::Copy>,
        plan: &Plan,
        report: &mut Report,
    ) -> Vec<db::Copy> {
        // Two ports can lead to the same server. Then the second one finds what was made for the first one.
        let mut by_name: BTreeMap<&str, Vec<&Postgres>> = BTreeMap::new();
        for (original, name) in &plan.databases {
            by_name.entry(name).or_default().push(original);
        }
        let results = Mutex::new(Vec::new());
        let file = self.site.store.file(&slot.id);
        let owner = Owner { file: &file, tag: &slot.tag, key: &slot.key, trusted_ports: &self.config().trusted_ports };
        par::run(4, by_name.into_iter().collect(), |(name, originals), _| {
            for original in originals {
                // What the role of the application may not do is often allowed to the one for migrations.
                let others = plan.logins.iter().filter(|login| login.is_same_database(original));
                let logins = std::iter::once(original).chain(others);
                let result = db::with_any(logins, |login| db::provide(login, name, owner));
                par::lock(&results).push((original, name, result));
            }
        });
        let mut databases = announced;
        for (original, name, result) in results.into_inner().unwrap_or_default() {
            let (source, is_it) = (&original.database, |copy: &db::Copy| copy.is_of(original, name));
            let before = slot.databases.iter().find(|copy| is_it(copy));
            if before.is_none() && matches!(result, Ok(Outcome::Kept)) {
                // The server has another address now, so there is nothing to delete at the old one.
                let is_planned = |copy: &db::Copy| plan.databases.iter().any(|(known, name)| copy.is_of(known, name));
                databases.retain(|copy| copy.name != *name || is_planned(copy));
            }
            let origin = match result {
                // We cannot see now whether it is still there, or the project has made it anew.
                Err(_) | Ok(Outcome::Own) if before.is_some_and(|copy| copy.origin.is_some()) => continue,
                Ok(Outcome::NoOriginal) => {
                    report.notes.push(format!("there is no database {source} to copy, so {name} is yet to be made"));
                    continue;
                }
                Err(error) => {
                    let advice = self.advice(plan, |text| text.contains(name));
                    report.problems.push(format!("no copy of the database {source}: {error:#}{advice}"));
                    // Something may be left of an earlier attempt that was interrupted.
                    if before.is_none() {
                        databases.retain(|copy| !is_it(copy));
                    }
                    continue;
                }
                Ok(Outcome::Own) => Origin::Made,
                Ok(Outcome::FromSnapshot { age }) if !age.is_zero() => {
                    report.notes.push(format!(
                        "{name} is a copy of {source} from {} ago, because that database is in use",
                        crate::ui::duration(age)
                    ));
                    Origin::Copied
                }
                Ok(_) => Origin::Copied,
            };
            databases.iter_mut().filter(|copy| is_it(copy)).for_each(|copy| copy.origin = Some(origin));
        }
        databases
    }

    /// Does the same for the databases of the configuration, with the commands that stand there. As soon as one is complete,
    /// it may hold somebody's work. So this is written down at once.
    pub(super) fn create_databases(
        &self,
        slot: &Slot,
        plan: &Plan,
        report: &mut Report,
    ) -> (Vec<String>, Vec<(String, String)>) {
        let (mut done, mut missing) = (Vec::new(), Vec::new());
        let record = self.site.store.record(&slot.id);
        for (at, name) in &plan.other_databases {
            let database = &self.config().database[*at];
            let (pair, step) = ((database.name.clone(), name.clone()), database_step(name));
            if slot.has_done(&step) {
                continue;
            }
            let is_begun = slot.other_databases.contains(&pair);
            let what = format!("the database {} was not copied", database.name);
            if !self.may_run(&what, Path::new(""), "agentree new <branch>, in a terminal", report) {
                missing.extend((!is_begun).then_some(pair));
                continue;
            }
            let drop = || self.site.run_for_database(&database.drop, &database.name, name, None);
            if is_begun {
                // Something may be left of an earlier attempt.
                let _ = drop();
            }
            match self.site.run_for_database(&database.create, &database.name, name, Some(&record)) {
                Ok(()) => done.push(step),
                Err(error) => {
                    missing.extend(drop().is_ok().then_some(pair));
                    report.problem(&format!("no copy of the database {}", database.name), &error);
                }
            }
        }
        (done, missing)
    }

    /// Runs the project's own commands. The first one that fails is also the first one to run next time. Returns whether
    /// there are some and all of them have succeeded.
    pub(super) fn set_up(&self, slot: &mut Slot, report: &mut Report) -> Result<bool> {
        let before = report.problems.len();
        let setup = &self.config().setup.0;
        for (at, command) in setup.iter().enumerate() {
            let step = format!("setup command {}: {command}", at + 1);
            // Its number does not count, because that changes when others are added before it. Somebody may have worked in a
            // database since it was filled.
            let known = slot.done.iter().filter_map(|step| step.strip_prefix("setup command ")?.split_once(": "));
            let earlier = setup[..at].iter().filter(|other| *other == command);
            if known.filter(|(_, other)| other == command).count() > earlier.count()
                || !self.may_run("a setup command of agentree.toml has not run", Path::new(""), command, report)
            {
                continue;
            }
            let run = || shell::run(command, &self.top, |program| self.adapt(program, slot));
            if let Err(error) = crate::trace::step(command, run) {
                report.problems.push(format!("{error:#}"));
                break;
            }
            slot.done.push(step);
            self.site.store.save(slot)?;
        }
        Ok(!setup.is_empty() && report.problems.len() == before)
    }
}

impl Site<'_> {
    /// Whether git's hooks or settings lead to a checkout.
    pub fn has_hooks_in(&self, top: &Path) -> bool {
        let needles = Needles::new(top, &self.repo.main);
        let files = fsx::children(&self.repo.common.join("hooks")).into_iter().chain([self.repo.common.join("config")]);
        files.map(fs::read).any(|text| text.is_ok_and(|text| needles.occur_in(&text)))
    }

    /// Makes git's hooks and settings lead to the main checkout instead of `top`. All checkouts share them, and tools
    /// such as pre-commit and nbstripout write the path of the checkout they run in. Unless `is_gone`, that is only done
    /// if the main checkout has the same program, because a hook without its tool makes every commit fail.
    pub fn repair_hooks(&self, top: &Path, is_gone: bool) -> Result<()> {
        let main = &self.repo.main;
        let needles = Needles::new(top, main);
        let is_there = |text: &str| {
            let words = text.split(|c: char| c.is_whitespace() || "'\"=".contains(c)).map(Path::new);
            let mut programs = words.filter(|word| word.starts_with(main)).peekable();
            programs.peek().is_some() && programs.all(Path::exists)
        };
        let redirect = |text: &str| needles.redirect(text).filter(|new| is_gone || is_there(new));
        let hooks = fs::read_dir(self.repo.common.join("hooks")).into_iter().flatten().flatten();
        for hook in hooks.map(|entry| entry.path()).filter(|path| path.extension().is_none_or(|e| e != "sample")) {
            if let (Ok(meta), Ok(text)) = (fsx::meta(&hook), fs::read_to_string(&hook))
                && meta.kind == Kind::File
                && let Some(text) = redirect(&text)
            {
                fsx::replace(&hook, None, text.as_bytes(), &meta)?;
            }
        }
        let config = self.repo.common.join("config");
        let text = fs::read(&config).with_context(|| format!("cannot read {}", config.display()))?;
        if !needles.occur_in(&text) {
            return Ok(());
        }
        for entry in run(main, &["config", "--local", "--null", "--list"])?.split('\0') {
            if let Some((name, old)) = entry.split_once('\n')
                && let Some(new) = redirect(old)
            {
                // Somebody else may be changing the file at this moment. The next command tries again.
                let _ = run(main, &["config", "--local", "--replace-all", "--fixed-value", name, &new, old]);
            }
        }
        Ok(())
    }
}
