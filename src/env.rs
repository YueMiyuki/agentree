//! Works out how the environment of a checkout differs from that of the main checkout: which ports,
//! databases and variables it gets.

use crate::compose::{self, Model, Names, Project, Separation};
use crate::config::Config;
use crate::containers;
use crate::db::{self, redis};
use crate::dotenv::{self, Changes, Ports, Postgres, RedisDatabase, Variables};
use crate::frameworks;
use crate::fsx;
use crate::git::to_git;
use crate::index::Index;
use crate::par;
use crate::path::{canonical, file_name, from_git, normalize};
use crate::ports::BLOCK;
use crate::roles::{DATABASE, POSTGRES, SQLITE, Service, Services, Store, role_of, shared_stores};
use crate::shell;
use crate::start::{self, Development, Server};
use crate::state::Start;
use crate::ui::some_of;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Environment files are small. Anything larger is something else.
const LIMIT: u64 = 1 << 20;

/// The file from which direnv sets variables for everybody who enters the directory.
pub const DIRENV: &str = ".envrc";

/// Beginnings of the names of files that tell development servers where to forward requests, and browser tests which
/// pages to open.
const CONFIGURATIONS: [&str; 14] = [
    "astro.config.",
    "cypress.config.",
    "cypress.json",
    "next.config.",
    "nuxt.config.",
    "playwright.config.",
    "proxy.conf.",
    "rsbuild.config.",
    "setupProxy.",
    "svelte.config.",
    "vite.config.",
    "vue.config.",
    "wdio.conf.",
    "webpack.config.",
];

/// What the plan is made from.
pub struct Input<'a> {
    pub main: &'a Path,
    /// The new checkout. Its ignored files are copies of those in the main checkout.
    pub top: &'a Path,
    /// Tracked files of the new checkout.
    pub index: &'a Index,
    /// Files in the new checkout that git ignores.
    pub ignored: &'a [PathBuf],
    /// Files in the new checkout that git neither tracks nor ignores. Somebody else has made them.
    pub untracked: &'a [PathBuf],
    /// Files of that kind in the main checkout. They are not copied.
    pub left_behind: &'a [PathBuf],
    /// The environment files of the main checkout, as [`env_paths`] returns them.
    pub in_main: &'a [(PathBuf, bool)],
    pub config: &'a Config,
    /// See [`crate::state::Slot::adopted`].
    pub adopted: bool,
    /// Names that agentree has given to the Compose projects of all checkouts. Empty unless this one is `adopted`: only
    /// then its settings can be a copy of theirs.
    pub names_given: &'a BTreeSet<String>,
    pub base_port: u16,
    /// See [`crate::state::Slot::suffix`].
    pub suffix: &'a str,
    /// See [`crate::state::Slot::project_prefix`].
    pub prefix: &'a str,
    /// Ports that the checkout has got already.
    pub given: &'a BTreeMap<u16, u16>,
    /// Leads back from the settings that the checkout has now to those of the main checkout.
    pub undo: &'a Changes,
    /// Redis databases that the checkout has got in place of those of the main checkout.
    pub redis: &'a BTreeMap<RedisDatabase, u32>,
    /// Asks a server whether it is one of Postgres that has this database.
    pub has_database: &'a dyn Fn(&Postgres) -> bool,
    /// Finds out what the rules of the project say about files that we may add: whether git ignores them.
    pub rules: &'a dyn Fn(&[PathBuf]) -> BTreeMap<PathBuf, bool>,
    /// Finds out what Compose projects claim.
    pub compose: &'a dyn Fn(&mut [Project]),
    /// A directory for files that belong to the checkout but not to the project.
    pub private: &'a Path,
}

/// The environment of a checkout.
#[derive(Debug, Default)]
pub struct Plan {
    /// Originals to copy, with the name of the copy.
    pub databases: Vec<(Postgres, String)>,
    /// More logins for them. Not every role may copy a database.
    pub logins: Vec<Postgres>,
    /// The same for databases that the configuration describes, by position there.
    pub other_databases: Vec<(usize, String)>,
    /// Contents of the ignored environment files, and of Compose files that we add.
    pub files: BTreeMap<PathBuf, String>,
    /// What is replaced in them.
    pub changes: Changes,
    /// Environment files that we do not change although they have settings of the main checkout. See
    /// [`crate::state::Slot::tracked`].
    pub tracked: BTreeMap<PathBuf, BTreeSet<String>>,
    /// See [`crate::state::Slot::env_files`].
    pub env_files: BTreeMap<PathBuf, Variables>,
    /// New port for each port of the main checkout. Those of containers are not in `changes`.
    pub ports: BTreeMap<u16, u16>,
    /// Files outside of the checkout.
    pub private_files: BTreeMap<PathBuf, String>,
    /// Addresses of servers in environment files that were replaced, such as `localhost:3000`.
    pub replaced: BTreeSet<String>,
    /// For programs that run in the checkout.
    pub variables: BTreeMap<String, String>,
    pub start: Vec<Start>,
    /// Names of Docker Compose projects.
    pub compose: Vec<String>,
    /// See [`crate::state::Slot::compose_variables`].
    pub compose_variables: Variables,
    /// Settings that lead Compose to them if direnv makes variables of the settings in the main checkout.
    pub for_direnv: Vec<(&'static str, String)>,
    /// The Compose files of the project as they were before we asked Compose.
    pub compose_files: compose::State,
    /// Compose files that we have added before and that nobody needs any more.
    pub obsolete: Vec<PathBuf>,
    /// Files that we may add only after git was told to ignore them. If somebody committed one of them, other checkouts
    /// would work with the containers of this one.
    pub unruled: BTreeSet<PathBuf>,
    pub notes: Vec<String>,
}

impl Plan {
    /// Adds our settings for direnv to those of the project, if these are about Compose.
    pub fn lead_direnv(&self, text: &str) -> String {
        self.for_direnv.iter().fold(text.to_owned(), |text, (name, value)| dotenv::set_again(&text, name, value))
    }

    /// Sets variables for programs that run in the checkout. They take precedence over what files say.
    fn export(&mut self, settings: Vec<(&'static str, String)>) {
        self.variables.extend(settings.into_iter().map(|(name, value)| (name.to_owned(), value)));
    }

    /// The state of all Compose files after ours were written below `top`, and of the settings that lead to them. Without
    /// Docker, they are as good as changed as soon as it is there.
    pub fn state_of_compose_files(&self, top: &Path) -> compose::State {
        let mut state = self.compose_files.clone();
        let watched = compose::with_neighbours(top, state.keys());
        let ours = self.files.keys().map(|path| top.join(path));
        let ours = ours.filter(|file| watched.contains(file) || compose::is_compose_file(&file_name(file)));
        // One of these can lead to one of ours.
        let links = watched.iter().filter(|file| file.is_symlink()).cloned();
        state.extend(compose::state_of(ours.chain(links).chain(self.private_files.keys().cloned())));
        if containers::program().is_none() {
            state.values_mut().for_each(|state| *state = (0, 0));
        }
        state
    }
}

/// An environment file.
#[derive(Clone)]
struct EnvFile {
    path: PathBuf,
    /// As it is in the main checkout.
    text: String,
    /// What programs know already when they read it. See [`read_before`].
    before: Variables,
    /// See [`variables_of`].
    variables: Variables,
    /// What the variables should be in the new checkout.
    wanted: Variables,
    /// Whether git ignores it. All others are part of the project's history or will be, so they stay as they are.
    ignored: bool,
    /// Whether programs read it without `.env.local`. In tests some do and some do not, so there are two of such a file.
    is_alone: Option<bool>,
    /// Variables that lead to a server or a database, but not in the main checkout. Programs get none of them from us.
    refused: BTreeSet<String>,
    /// Variables that lead to a server or a database of the main checkout.
    of_main: BTreeSet<String>,
}

/// Reads a small text file.
pub fn read(path: &Path) -> Option<String> {
    let is_small_file = |meta: std::fs::Metadata| meta.is_file() && meta.len() <= LIMIT;
    std::fs::metadata(path).is_ok_and(is_small_file).then(|| std::fs::read_to_string(path).ok())?
}

/// The environment files among some paths.
fn env_files_among(paths: &[PathBuf]) -> impl Iterator<Item = &PathBuf> {
    paths.iter().filter(|path| dotenv::is_env_file(&file_name(path)))
}

/// The paths of all environment files of a checkout, each with whether git ignores it. The arguments are its files: those
/// that git tracks, if we know them, those that it ignores and all others.
pub fn env_paths(index: Option<&Index>, ignored: &[PathBuf], untracked: &[PathBuf]) -> Vec<(PathBuf, bool)> {
    let tracked = index.map(|index| named(index, dotenv::is_env_file)).unwrap_or_default();
    let others = tracked.into_iter().chain(env_files_among(untracked).cloned());
    let ignored = env_files_among(ignored).cloned();
    let mut all: Vec<_> = others.map(|path| (path, false)).chain(ignored.map(|path| (path, true))).collect();
    all.sort();
    all
}

/// The environment files of the checkout that is planned.
fn own_files(input: &Input) -> Vec<EnvFile> {
    env_files(input.top, input.undo, &env_paths(Some(input.index), input.ignored, input.untracked))
}

/// Reads the environment files at some paths below `top`. Those that are no text of moderate size are left out. `undo`
/// leads back to the settings of the main checkout.
fn env_files(top: &Path, undo: &Changes, paths: &[(PathBuf, bool)]) -> Vec<EnvFile> {
    let open = |(path, ignored): &(PathBuf, bool)| {
        let text = read(&top.join(path))?;
        let text = if *ignored { dotenv::rewrite(&text, undo) } else { text };
        let (path, ignored) = (path.clone(), *ignored);
        let (before, variables, wanted) = (Variables::new(), Variables::new(), Variables::new());
        let (refused, of_main) = (BTreeSet::new(), BTreeSet::new());
        Some(EnvFile { path, text, before, variables, wanted, ignored, is_alone: None, refused, of_main })
    };
    let mut files: Vec<EnvFile> = paths.iter().filter_map(open).collect();
    for at in 0..files.len() {
        let own = files[at].path.with_file_name(".env.local");
        if file_name(&files[at].path).starts_with(".env.test") && files.iter().any(|file| file.path == own) {
            files[at].is_alone = Some(false);
            files.push(EnvFile { is_alone: Some(true), ..files[at].clone() });
        }
    }
    let texts: Vec<String> = files.iter().map(|file| file.text.clone()).collect();
    for at in 0..files.len() {
        files[at].before = dotenv::variables_of_all(&read_before(at, &files, &texts));
        files[at].variables = variables_of(at, &files, &texts);
    }
    files
}

/// The texts of the files that programs read before the environment file at a position, if the files have these texts.
/// The usual order is `.env`, `.env.local`, `.env.staging`, `.env.staging.local`.
fn read_before<'a>(at: usize, files: &[EnvFile], texts: &'a [String]) -> Vec<&'a str> {
    let (path, name) = (&files[at].path, file_name(&files[at].path));
    let mut found = Vec::new();
    for (file, text) in files.iter().zip(texts).filter(|(file, _)| file.path.parent() == path.parent()) {
        let other = file_name(&file.path);
        let mode = other.strip_suffix(".local").unwrap_or(&other);
        let is_left_out = files[at].is_alone == Some(true) && other == ".env.local";
        if file.path != *path && !is_left_out && name.strip_prefix(mode).is_some_and(|rest| rest.starts_with('.')) {
            found.push((mode.len(), other.len(), text.as_str()));
        }
    }
    found.sort_unstable();
    found.into_iter().map(|(.., text)| text).collect()
}

/// What programs find that read the environment file at a position, and others before it, if the files have these texts.
/// The file can set only a part of an address, and then the rest of it counts as well, and so do other databases there.
fn variables_of(at: usize, files: &[EnvFile], texts: &[String]) -> Variables {
    let (own, mut all) = (dotenv::variables(&texts[at]), read_before(at, files, texts));
    let before = dotenv::variables_of_all(&all);
    all.push(&texts[at]);
    let all = dotenv::variables_of_all(&all);
    let service = |name: &String| role_of(name).map(|(service, _)| service);
    let set: BTreeSet<String> = own.keys().filter_map(service).collect();
    let is_set = |name: &String| own.contains_key(name) || service(name).is_some_and(|name| set.contains(&name));
    let (old, new) = (Services::of(&before), Services::of(&all));
    let is_new = |name: &String| before.get(name) != all.get(name) || old.with(name) != new.with(name);
    // `TEST_DB_NAME` can be on the server of `DB_HOST` in a file before this one.
    let is_guess = new.iter().any(|service| service.is_guess && set.contains(&service.name));
    let is_lent = |name: &String| is_guess && new.with(name).is_some_and(Service::has_address);
    let found = all.iter().filter(|(name, _)| is_set(name) || is_new(name) || is_lent(name));
    found.map(|(name, value)| (name.clone(), value.clone())).collect()
}

/// Whether a variable of an environment file is only a default: git tracks the file, and the one for this machine alone
/// sets the variable as well, or another part of the same address.
fn is_default(variable: &str, file: &EnvFile, files: &[EnvFile]) -> bool {
    let own = file.path.with_file_name(file_name(&file.path) + ".local");
    !file.ignored && files.iter().any(|other| other.path == own && other.variables.contains_key(variable))
}

/// The texts of the environment files with some changes.
fn rewritten(files: &[EnvFile], changes: &Changes) -> Vec<String> {
    files.iter().map(|file| dotenv::rewrite(&file.text, changes)).collect()
}

/// The variables of each file, and those from the configuration.
fn settings<'a>(input: &'a Input, files: &'a [EnvFile]) -> impl Iterator<Item = &'a Variables> {
    files.iter().map(|file| &file.variables).chain([&input.config.env])
}

/// The Postgres databases of a checkout, with what is needed to connect to them, and those that could be of Postgres.
pub fn databases(input: &Input) -> Vec<Postgres> {
    let files = own_files(input);
    let found = settings(input, &files).flat_map(|variables| dotenv::databases(variables).into_values());
    found.map(|(database, _)| database).collect::<BTreeSet<_>>().into_iter().collect()
}

/// The Redis databases of a checkout, with what is needed to connect to them.
pub fn redis_databases(input: &Input) -> Vec<(redis::Server, u32)> {
    let files = own_files(input);
    let mut found: Vec<_> = settings(input, &files).flat_map(dotenv::redis_databases).collect();
    // A server may be known by several names, and with and without a password.
    found.sort_by_key(|(server, number)| (server.port, *number, server.password.is_none()));
    found.dedup_by_key(|(server, number)| (server.port, *number));
    found
}

/// Whether the settings of a checkout can lead to another Redis database instead of this one. They cannot if its number
/// comes from a variable that may mean something else, or if others add a number to the address.
pub fn can_replace_redis(input: &Input, database: RedisDatabase) -> bool {
    let changes = Changes { redis: [(database, u32::MAX)].into(), ..Changes::default() };
    let files = own_files(input);
    files.iter().any(|file| dotenv::rewrite(&file.text, &changes) != file.text)
        || dotenv::rewritten(&input.config.env, &changes) != input.config.env
}

/// Words in the paths of files that hold settings.
const SETTINGS: [&str; 8] = ["application", "cache", "celery", "compose", "config", "env", "redis", "setting"];

/// Numbers of Redis databases that the project names in its tracked settings, whether or not an environment file does.
pub fn redis_numbers(top: &Path, index: &Index) -> BTreeSet<u32> {
    let is_about_settings = |path: &PathBuf| {
        let path = path.to_string_lossy().to_lowercase();
        SETTINGS.iter().any(|word| path.contains(word))
    };
    let paths = index.entries().iter().map(|entry| from_git(index.path(entry))).filter(is_about_settings);
    let found = Mutex::new(BTreeSet::new());
    par::run(par::io_threads(), paths.collect(), |path, _| {
        let numbers = read(&top.join(path)).map(|text| dotenv::redis_numbers(&text)).unwrap_or_default();
        par::lock(&found).extend(numbers);
    });
    found.into_inner().unwrap_or_default()
}

/// SQLite files outside of the checkout that variables lead to.
fn outside_files<'a>(input: &'a Input, files: &'a [EnvFile]) -> impl Iterator<Item = Store<'a>> {
    let is_outside = |value: &str, file: Option<&EnvFile>| {
        let value = value.split('?').next().unwrap_or_default();
        let path = value.find("../").or_else(|| value.find('/')).map_or("", |at| &value[at..]);
        if ![".db", ".sqlite", ".sqlite3"].iter().any(|end| path.ends_with(end)) {
            return false;
        }
        // In `sqlite:///C:/shop.db`, the path begins with the letter.
        let with_letter = path.trim_start_matches('/');
        let path = if Path::new(with_letter).is_absolute() { with_letter } else { path };
        // In files that git ignores, paths of the main checkout are replaced.
        let is_replaced = |path: &Path| file.is_some_and(|file| file.ignored) && path.starts_with(input.main);
        let is_own = |path: &Path| path.starts_with(input.top) || is_replaced(path);
        // The path can go through a link to the project, or lead to a link in it.
        let is_elsewhere = |path: PathBuf| path.is_file() && !is_own(&path);
        // Some programs resolve a path from the directory of the file, others from where people start them.
        let dirs = [Some(Path::new("")), file.and_then(|file| file.path.parent())];
        let mut paths = dirs.into_iter().flatten().map(|dir| normalize(&input.top.join(dir).join(path)));
        paths.any(|path| !is_own(&path) && canonical(&path).is_ok_and(is_elsewhere))
    };
    let all = files.iter().map(|file| (&file.variables, Some(file))).chain([(&input.config.env, None)]);
    let found =
        all.flat_map(move |(variables, file)| variables.iter().filter(move |(_, value)| is_outside(value, file)));
    found.map(|(variable, _)| Store { variable, kind: SQLITE, host: "localhost" })
}

/// Whether a line of a configuration counts. A comment does not, and in `process.env.API_URL || "http://localhost:4000"`
/// the address counts only if nobody sets the variable.
fn is_in_force(line: &str, files: &[EnvFile]) -> bool {
    !is_comment(line) && !words(line).any(|word| files.iter().any(|file| file.variables.contains_key(word)))
}

fn is_comment(line: &str) -> bool {
    line.trim_start().starts_with(['/', '*', '#'])
}

/// The parts of a line that can be names of variables.
fn words(line: &str) -> impl Iterator<Item = &str> {
    line.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
}

/// Settings of frameworks that lead to a database on this machine of which the checkout has no copy.
fn database_settings(input: &Input, files: &[EnvFile], changes: &Changes) -> Vec<String> {
    let is_settings = |path: &[u8]| std::str::from_utf8(path).is_ok_and(frameworks::is_settings);
    let tracked = input.index.entries().iter().map(|entry| input.index.path(entry));
    let tracked = tracked.filter(|path| is_settings(path)).map(from_git);
    let ignored = input.ignored.iter().filter(|path| is_settings(&to_git(path))).cloned();
    let services: Vec<Services> = files.iter().map(|file| Services::of(&file.variables)).collect();
    // The settings can take the host from a variable, and it can be that of a container.
    let is_elsewhere = |word: &str| {
        let mut found = services.iter().filter_map(|services| services.with(word));
        found.any(|service| service.is_database() && service.is_elsewhere)
    };
    // If a variable names the same database, that takes precedence and leads to the copy. With `:` or `@` beside it, a name is
    // that of a scheme or a user.
    let is_copied = |line: &str| {
        let mut parts = line.split(|c: char| !(c.is_alphanumeric() || "_-:@".contains(c)));
        parts.any(|part| {
            changes.databases.keys().any(|(_, name)| name == part) || changes.other_databases.contains_key(part)
        })
    };
    let with_url: Vec<&EnvFile> = files.iter().filter(|file| file.variables.contains_key("DATABASE_URL")).collect();
    // Rails prefers this variable to its settings, also in tests, and there the gem `dotenv` reads `.env` as well.
    let is_replaced = |path: &Path| {
        let Some(dir) = path.ancestors().nth(2).filter(|_| path.ends_with("config/database.yml")) else { return false };
        let has_gem = || read(&input.top.join(dir).join("Gemfile")).is_some_and(|gems| gems.contains("dotenv"));
        with_url.iter().any(|file| file.path == Path::new(DIRENV) || file.path == dir.join(".env") && has_gem())
    };
    let leads_there = |path: &PathBuf| {
        let text = read(&input.top.join(path)).unwrap_or_default();
        // In settings of Rails, this part comes last.
        let of_others = text.find("\nproduction:").unwrap_or(text.len());
        // In Django, this function only takes the address in `default` if the variable is not set.
        let has_default = !with_url.is_empty() && text.contains("dj_database_url.config(");
        let is_unused = |line: &str| is_comment(line) || has_default && line.contains("default=");
        let mut lines = text[..of_others].lines().filter(|line| !is_unused(line));
        frameworks::lead_to_database(lines.clone().filter(|line| is_in_force(line, files) && !is_copied(line)))
            && !lines.any(|line| words(line).any(is_elsewhere))
    };
    let found = tracked.chain(ignored).filter(|path| !is_replaced(path)).filter(leads_there);
    found.map(|path| path.display().to_string()).collect()
}

/// The services with data that the checkout has in common with the main one. `in_settings` are files that lead to a
/// database.
fn shared_services<'a>(
    input: &'a Input,
    files: &'a [EnvFile],
    configured: &Variables,
    ports: &Ports,
    missing: &BTreeSet<Postgres>,
    in_settings: &'a [String],
) -> BTreeSet<Store<'a>> {
    let in_files = files.iter().flat_map(|file| {
        // What is not there is not shared either.
        let mut wanted = file.wanted.clone();
        let databases = dotenv::databases(&file.variables).into_iter();
        let nowhere = databases.filter(|(_, (database, _))| missing.contains(database));
        nowhere.for_each(|(name, _)| drop(wanted.remove(&name)));
        // A host that is only there for a new address does not lead anywhere by itself.
        let is_new = |name: &str, _: &str| file.variables.get(name) != wanted.get(name);
        let parts = dotenv::referred(&file.text, &file.variables, is_new);
        let is_part = move |name: &str| parts.contains(name) && !file.variables[name].contains("://");
        // Such a port is for Compose, and other settings say who uses the server.
        let services = Services::of(&file.variables);
        let is_published = move |name: &str| {
            let port = services.with(name).and_then(Service::lone_port);
            port.is_some_and(|port| !ports.published.contains_key(&port))
        };
        let own = dotenv::variables(&file.text);
        // The variable can be in a file to which this one adds something, and lead to something else there.
        let name = move |store: Store<'a>| match file.path.to_str().filter(|_| !own.contains_key(store.variable)) {
            Some(path) => Store { variable: path, ..store },
            None => store,
        };
        let found = shared_stores(&file.variables, &wanted).into_iter();
        // Programs do not get the new variables of a branch from us, and another note says so.
        let is_told = move |name: &str| is_part(name) || is_published(name) || file.refused.contains(name);
        found.filter(move |store| !is_told(store.variable)).map(name)
    });
    let in_variables = in_files.chain(shared_stores(&input.config.env, configured));
    let in_settings = in_settings.iter().map(|path| Store { variable: path, kind: DATABASE, host: "localhost" });
    in_variables.chain(outside_files(input, files)).chain(in_settings).collect()
}

/// Tells which services with data the checkout has in common with the main one.
fn note_shared_services(stores: &BTreeSet<Store>, plan: &mut Plan) {
    let mut found: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for Store { variable, kind, host } in stores {
        // This machine has several names.
        let host = if dotenv::is_local(host) { "" } else { host };
        found.entry((kind, host)).or_default().insert(variable);
    }
    for ((kind, host), names) in found {
        let place = if host.is_empty() { String::new() } else { format!(" on {host}") };
        let names = names.into_iter().collect::<Vec<_>>().join(", ");
        plan.notes.push(format!("all checkouts share the data in {kind}{place} ({names})"));
    }
}

/// Tells about a database whose name is set but not its server. Such variables are meant for a container, but programs on
/// this machine may take `localhost` for granted.
fn note_database_without_address(files: &[EnvFile], projects: &[Project], changes: &Changes, plan: &mut Plan) {
    // With programs of the project in containers, it is them who use the database.
    let is_within_reach = |project: &Project| {
        let publishes_it = |model: &Model| model.foreign_ports().any(|(.., inside)| inside == 5432);
        project.model().is_some_and(|model| model.is_foreign() && publishes_it(model))
    };
    let has_address = |file: &EnvFile| {
        let is_named = |service: &Service| service.has_address() && !service.database.is_empty();
        file.variables.values().any(|value| dotenv::is_postgres_url(value))
            || Services::of(&file.variables).iter().any(is_named)
    };
    if !projects.iter().filter(|project| project.is_usual).all(is_within_reach) {
        return;
    }
    let has_programs = !plan.databases.is_empty() || files.iter().any(has_address);
    let certain = |variables: &Variables| {
        let found = dotenv::databases(variables).into_values();
        found.filter_map(|(database, is_certain)| is_certain.then_some(database.database)).collect::<Vec<_>>()
    };
    let mut known: BTreeSet<String> = files.iter().flat_map(|file| certain(&file.variables)).collect();
    known.extend(changes.databases.keys().map(|(_, name)| name).chain(changes.other_databases.keys()).cloned());
    let is_name = |text: &str| {
        let is_other = text.contains(['.', '/', ':', '$']) || ["true", "false"].contains(&text);
        !(text.is_empty() || is_other || text.parse::<u32>().is_ok())
    };
    for file in files {
        // Programs that know the address of a database can look for another one there.
        let has_server = [&file.before, &file.variables].iter().any(|variables| !certain(variables).is_empty());
        if has_address(file) && !has_server {
            continue;
        }
        let is_postgres = |service: &Service| match service.store() {
            Some(kind) => kind == POSTGRES,
            None if has_server => service.is_database() || service.name == "TEST",
            // Without a user, a variable such as `USE_DB` can mean anything.
            None => !service.user.is_empty(),
        };
        for service in Services::of(&file.variables).iter().filter(|service| is_postgres(service)) {
            let is_without = !service.has_address() && !service.is_elsewhere && is_name(service.database);
            // If programs use another database, `POSTGRES_DB` is only for the image of the server.
            let is_for_image = has_programs && service.name == "POSTGRES";
            if is_without && !is_for_image && known.insert(service.database.to_owned()) {
                plan.notes.push(format!(
                    "{} does not say where the database {} is, so it was not copied: programs that look for it on \
                     localhost use the main checkout's; agentree copies it if {2}HOST and {2}PORT lead to a Postgres \
                     server",
                    file.path.display(),
                    service.database,
                    if service.name == "PG" { "PG".to_owned() } else { format!("{}_", service.name) },
                ));
            }
        }
    }
}

/// Tells how servers that we do not know get a port of their own, unless they find one in `PORT` or somebody has decided
/// about ports.
fn note_missing_port(input: &Input, files: &[EnvFile], development: &Development, plan: &mut Plan) {
    let with_port: Vec<&EnvFile> = files.iter().filter(|file| file.variables.contains_key("PORT")).collect();
    // About a tracked file with the variable, something else was said.
    let is_told = plan.variables.contains_key("PORT") || with_port.iter().any(|file| !file.ignored);
    let has_port = |dir: &PathBuf| with_port.iter().any(|file| file.path.parent() == Some(dir));
    let dirs: BTreeSet<&PathBuf> = development.unknown.iter().filter(|dir| !has_port(dir)).collect();
    if is_told || !input.config.ports.is_empty() || dirs.is_empty() {
        return;
    }
    let is_top = |dir: &Path| dir.as_os_str().is_empty();
    let names =
        dirs.into_iter().map(|dir| if is_top(dir) { "the top directory".into() } else { dir.to_string_lossy() });
    let has_turbo = !named(input.index, |name| matches!(name, "turbo.json" | "turbo.jsonc")).is_empty();
    let turbo = if has_turbo {
        "; Turborepo needs AGENTREE_PORT_WEB in globalPassThroughEnv of turbo.json as well"
    } else {
        ""
    };
    plan.notes.push(format!(
        "scripts in {} may start a server on the same port in all checkouts; to give each its own, add its port to {} \
         below [ports], such as web = 3000, and let the server listen on AGENTREE_PORT_WEB, or on 3000 where that is \
         not set{turbo}",
        names.collect::<Vec<_>>().join(", "),
        crate::config::FILE,
    ));
}

/// Tells which environment files have nothing to do with our plan, and why.
fn note_files_of_others(input: &Input, paths: &[(PathBuf, bool)], files: &[EnvFile], plan: &mut Plan) {
    let is_read = |path: &PathBuf| files.iter().any(|file| file.path == *path);
    let unreadable = paths.iter().map(|(path, _)| path);
    for path in unreadable.filter(|path| !is_read(path) && input.top.join(path).is_file()) {
        plan.notes.push(format!(
            "{} stays as it is, because it is not UTF-8 text or larger than {} MB: ports and databases in it are \
             those of the main checkout",
            path.display(),
            LIMIT >> 20
        ));
    }
    for path in env_files_among(input.left_behind).filter(|path| !fsx::exists(&input.top.join(path))) {
        plan.notes.push(format!(
            "{} was not copied, because git neither tracks nor ignores it; new checkouts get it once it is in .gitignore",
            path.display()
        ));
    }
}

/// Tells which environment files still have settings of the main checkout, and which programs do not mind.
fn note_unchanged_files(files: &[EnvFile], plan: &mut Plan) {
    // About those that we cannot read, or that are not here, something else was said already, and so it was about
    // variables that programs do not get.
    let is_new = |(path, names): &(&PathBuf, &BTreeSet<String>)| {
        files.iter().any(|file| file.path == **path) && (!names.is_empty() || *path == Path::new(DIRENV))
    };
    let new = plan.tracked.iter().filter(is_new).map(|(path, _)| path);
    let (direnv, others): (Vec<_>, Vec<_>) = new.partition(|path| *path == Path::new(DIRENV));
    if !others.is_empty() {
        let names: Vec<_> = others.iter().map(|path| path.to_string_lossy()).collect();
        plan.notes.push(format!(
            "git does not ignore {}, so it stays as it is and leads to the main checkout: agentree run and agentree \
             env give programs the ports and databases of this one, unless something loads the file again, as mise \
             does in a shell",
            names.join(", ")
        ));
    }
    if !direnv.is_empty() {
        plan.notes.push(format!(
            "git does not ignore {DIRENV}, so it stays as it is: if you allow it, direnv gives programs the ports, \
             databases or containers of the main checkout, and only agentree run gives them those of this one"
        ));
    }
}

/// Gives out the ports of a block.
struct Block<'a> {
    base: u16,
    /// What was given out when the checkout was prepared before. It gets the same again.
    given: &'a BTreeMap<u16, u16>,
    taken: BTreeSet<u16>,
    /// New port for each port of the main checkout.
    map: BTreeMap<u16, u16>,
}

impl<'a> Block<'a> {
    fn new(base: u16, given: &'a BTreeMap<u16, u16>) -> Self {
        Self { base, given, taken: given.values().copied().collect(), map: BTreeMap::new() }
    }

    fn next(&mut self) -> Option<u16> {
        (self.base..self.base + BLOCK).find(|port| self.taken.insert(*port))
    }

    fn replace(&mut self, old: u16) {
        if !self.map.contains_key(&old)
            && let Some(new) = self.given.get(&old).copied().or_else(|| self.next())
        {
            self.map.insert(old, new);
        }
    }
}

/// Leads back from the settings of the checkout. See [`Changes::undo_on_ports_in`].
fn undo_on_all_ports(input: &Input, paths: &[(PathBuf, bool)]) -> Changes {
    let mut undo = input.undo.clone();
    let texts = paths.iter().filter(|(_, ignored)| *ignored).filter_map(|(path, _)| read(&input.top.join(path)));
    texts.for_each(|text| undo.undo_on_ports_in(&text));
    undo
}

/// Plans the environment of a checkout. Reads files but changes nothing.
pub fn plan(input: &Input) -> Plan {
    let paths = env_paths(Some(input.index), input.ignored, input.untracked);
    let undo = undo_on_all_ports(input, &paths);
    let input = &Input { undo: &undo, ..*input };
    let mut files = env_files(input.top, input.undo, &paths);
    let development = start::development(input.index, input.top);
    let (projects, mut plan) = compose_projects(input, &files);
    note_files_of_others(input, &paths, &files, &mut plan);
    let known = input.in_main.iter().chain(&paths).map(|(path, _)| path);
    // JSON can only hold Unicode.
    let known = known.filter(|path| path.to_str().is_some());
    plan.env_files = known.map(|path| (path.clone(), Variables::new())).collect();

    let mut ports = Ports::default();
    settings(input, &files).for_each(|variables| ports.add(variables));
    let among_containers = servers_among_containers(&projects, &mut ports);
    // Other programs in containers and servers with data are there for all checkouts, unless the configuration says
    // otherwise.
    let foreign = projects.iter().filter_map(Project::model).flat_map(Model::foreign_ports);
    for port in foreign.map(|(_, port, _)| port).chain(ports.of_data.iter().copied()) {
        if let Some(name) = ports.own.remove(&port) {
            ports.mentioned.entry(port).or_insert(name);
        }
    }

    // The first port of the block belongs to the server that people most likely mean.
    let mut block = Block::new(input.base_port, input.given);
    let from_servers = development.servers.iter().map(|server| server_port(server, &files, &ports).0);
    let order = ports.main.iter().copied().chain(from_servers).chain(input.config.ports.values().copied());
    for port in order.chain(ports.own.keys().copied()).chain(among_containers.iter().copied()).collect::<Vec<_>>() {
        block.replace(port);
    }
    plan.start = start_commands(&development.servers, &files, &ports, &mut block);
    if let Some(port) = ports.own.keys().find(|port| !block.map.contains_key(port)) {
        plan.notes.push(format!("the project uses more than {BLOCK} ports; {port} and others are the same everywhere"));
    }
    // A container with a program of the project gets another port here, and so its address has to change.
    let usual = projects.iter().filter(|project| project.is_usual).filter_map(Project::model);
    usual.flat_map(Model::own_ports).for_each(|port| block.replace(port));
    let mapped: BTreeSet<u16> = block.map.keys().copied().collect();

    let own_name = |name: &String| (name.clone(), db::name_for(name, input.suffix));
    let mut changes = Changes {
        ports: block.map.clone(),
        redis: input.redis.clone(),
        servers: input.config.ports.values().copied().chain(among_containers).collect(),
        other_databases: input.config.database.iter().map(|database| own_name(&database.name)).collect(),
        ..Changes::default()
    };
    refuse_new_variables(input, &paths, &changes, &mut files);
    let missing = plan_databases(input, &files, &mut plan, &mut changes);
    let texts = rewritten(&files, &changes);
    for (at, text) in texts.iter().enumerate() {
        files[at].wanted = variables_of(at, &files, &texts);
        let file = &files[at];
        if file.ignored {
            plan.replaced.extend(dotenv::replaced_addresses(&file.variables, &file.wanted, &changes));
            plan.files.insert(file.path.clone(), text.clone());
        } else if let Some(known) = plan.env_files.get_mut(&file.path) {
            *known = dotenv::leading(&file.text, &changes);
        }
    }
    let configured = dotenv::rewritten(&input.config.env, &changes);
    let only_port = port_of_only_server(input, &development, &ports, &changes, &plan);
    plan_variables(input, &files, &texts, &configured, only_port, &changes, &mut plan);
    leave_out_unused_copies(&files, &texts, &mut changes, &mut plan);
    note_missing_port(input, &files, &development, &mut plan);
    let servers = plan.databases.iter().map(|(database, _)| database.port).collect();
    plan_containers(input, &projects, &servers, &mut block, &mut plan);
    rename_projects(input, &files, &projects, &mut plan);
    note_unchanged_files(&files, &mut plan);
    note_database_without_address(&files, &projects, &changes, &mut plan);
    note_addresses(input, &files, &development.proxies, &changes, &mut ports, &mut plan);
    plan_other_tools(input, &mut plan);
    let in_settings = database_settings(input, &files, &changes);
    let shared = shared_services(input, &files, &configured, &ports, &missing, &in_settings);
    note_shared_services(&shared, &mut plan);
    plan.changes = changes;
    plan.ports.clone_from(&block.map);
    // About services with data, everything has been said.
    let is_shared = |name: &str| shared.iter().any(|store| store.variable == name);
    ports.mentioned.retain(|port, name| !ports.of_data.contains(port) && !is_shared(name));
    let mut keys: BTreeSet<String> = input.config.ports.keys().cloned().collect();
    for (port, name) in ports.mentioned.iter().filter(|(port, _)| !mapped.contains(port)) {
        let key = if name.contains('.') { "server".to_owned() } else { name.to_ascii_lowercase() };
        let key = key.trim_end_matches("_url").trim_end_matches("_port");
        let key = if keys.insert(key.to_owned()) { key.to_owned() } else { format!("{key}_{port}") };
        plan.notes.push(format!(
            "{name} points to localhost:{port}, which all checkouts share; if it is a server of this \
             project, add to {} below [ports]: {key} = {port}",
            crate::config::FILE,
        ));
    }
    plan
}

/// The ports of this machine for servers in containers that only other containers use, because the settings know them by
/// the names of their services. Every checkout has these for itself. In `ports`, only those stay published of which
/// nobody knows who uses them.
fn servers_among_containers(projects: &[Project], ports: &mut Ports) -> BTreeSet<u16> {
    let mut found = BTreeSet::new();
    for (names, port, inside) in projects.iter().filter_map(Project::model).flat_map(Model::foreign_ports) {
        let is_here = ports.here.contains(&port);
        if !is_here && !names.iter().any(|name| ports.hosts.contains(*name)) {
            continue;
        }
        let variable = ports.published.remove(&port);
        if is_here {
            // Programs on this machine use the server of the main checkout.
            continue;
        }
        if port != inside {
            found.insert(port);
        } else if let Some(name) = variable {
            // Containers may need the variable for the port inside, so it stays.
            ports.mentioned.entry(port).or_insert(name);
            ports.of_data.remove(&port);
        }
    }
    found
}

/// Tracked files whose name passes a test.
pub fn named(index: &Index, test: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let paths = index.entries().iter().map(|entry| index.path(entry));
    let wanted = paths.filter(|path| {
        let name = path.rsplit(|b| *b == b'/').next().unwrap_or(path);
        std::str::from_utf8(name).is_ok_and(&test)
    });
    wanted.map(from_git).collect()
}

/// Plans once more what depends on Compose files, for a checkout that has everything else. `servers` are the ports of
/// the database servers on which it has copies.
pub fn plan_containers_again(input: &Input, servers: &BTreeSet<u16>) -> Plan {
    let files = own_files(input);
    let (projects, mut plan) = compose_projects(input, &files);
    let mut block = Block::new(input.base_port, input.given);
    plan_containers(input, &projects, servers, &mut block, &mut plan);
    rename_projects(input, &files, &projects, &mut plan);
    // [`plan`] changes the addresses of such servers in all files.
    let own = projects.iter().filter(|project| project.is_usual).filter_map(Project::model).flat_map(Model::own_ports);
    let is_new = |port: &u16| !input.undo.ports.values().any(|known| known == port);
    let ports = own.filter(is_new).filter_map(|port| Some((port, *block.map.get(&port)?))).collect();
    let changes = Changes { ports, ..Changes::default() };
    let is_behind = |file: &&EnvFile| file.ignored && dotenv::rewrite(&file.text, &changes) != file.text;
    let mut behind: Vec<String> = files.iter().filter(is_behind).map(|file| file.path.display().to_string()).collect();
    behind.sort_unstable();
    behind.dedup();
    if !behind.is_empty() {
        plan.notes.push(format!(
            "{}the address of a server of the main checkout that this one has in a container of its own is still in {}; \
             run: agentree adopt",
            compose::NOTE,
            some_of(&behind)
        ));
    }
    plan.ports = block.map;
    plan
}

/// The text that a file of the checkout is going to have. It can be a link to another one.
fn text_of(input: &Input, plan: &Plan, path: &Path) -> Option<String> {
    let file = input.top.join(path);
    let real = || Some(canonical(&file).ok()?.strip_prefix(canonical(input.top).ok()?).ok()?.to_path_buf());
    let new = plan.files.get(path).or_else(|| plan.files.get(&real()?));
    new.cloned().or_else(|| read(&file))
}

/// Whether somebody has given a project in his own worktree this name. All others are from the main checkout or from us.
fn is_of_somebody(input: &Input, projects: &[Project], name: &str) -> bool {
    let is_known = || input.names_given.contains(name) || projects.iter().any(|project| project.is_in_main(name));
    input.adopted && !name.is_empty() && !name.contains('$') && !is_known()
}

/// The Compose projects of the checkout, and a plan with what has to be known before: the state of the Compose files
/// before Compose has read them, and what git does with ours. There is a project for each directory with such files, and
/// one for each file that Compose reads only if somebody names it.
fn compose_projects<'a>(input: &Input<'a>, files: &[EnvFile]) -> (Vec<Project<'a>>, Plan) {
    let others = input.ignored.iter().chain(input.untracked);
    let others = others.filter(|path| compose::is_compose_file(&file_name(path)));
    let others = others.filter(|path| !compose::is_ours(&input.top.join(path))).cloned();
    let dir_of = |path: &Path| path.parent().unwrap_or(Path::new("")).to_path_buf();
    // It can lead to Compose files elsewhere, or be for those that people have to name.
    let leads = |variables: &Variables| {
        variables.get(compose::NAME).is_some_and(|name| !name.is_empty())
            || !compose::chosen_files(variables).is_empty()
    };
    let mut watched: Vec<PathBuf> =
        files.iter().filter(|file| leads(&file.variables)).map(|file| input.top.join(&file.path)).collect();
    let mut known: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for path in named(input.index, compose::is_compose_file).into_iter().chain(others) {
        let file = input.top.join(&path);
        if file.is_file() && compose::is_for_compose(&file) {
            known.entry(dir_of(&path)).or_default().push(file.clone());
        }
        watched.push(file);
    }
    // Compose reads the file of this name in the directory where it is started.
    let settings = files.iter().filter(|file| file_name(&file.path) == ".env");
    let mut settings: BTreeMap<PathBuf, Variables> =
        settings.map(|file| (dir_of(&file.path), file.variables.clone())).collect();
    // direnv makes variables of the settings here, which Compose prefers.
    if let Some(file) = files.iter().find(|file| file.path == Path::new(DIRENV)) {
        settings.entry(PathBuf::new()).or_default().extend(file.variables.clone());
    }
    for (dir, _) in settings.iter().filter(|(_, variables)| leads(variables)) {
        known.entry(dir.clone()).or_default();
    }
    let project = |(dir, files): (&PathBuf, &Vec<PathBuf>)| {
        let variables = settings.get(dir).cloned().unwrap_or_default();
        Project::new(input.top, input.main, input.prefix, dir.clone(), files, variables)
    };
    let mut projects: Vec<Project> = known.iter().map(project).collect();
    let is_read = |file: &&PathBuf| projects.iter().any(|project| project.reads(file));
    let others = projects.iter().zip(known.values()).flat_map(|(project, files)| {
        files.iter().filter(|file| !is_read(file)).map(|file| project.of_file(file)).collect::<Vec<_>>()
    });
    let others: Vec<Project> = others.collect();
    projects.extend(others);
    compose::name_all(&mut projects, input.prefix);
    // In his own worktree, somebody may have containers and data already.
    let name_here = |project: &Project| settings.get(&project.dir)?.get(compose::NAME);
    let is_left = |project: &Project| name_here(project).is_some_and(|name| is_of_somebody(input, &projects, name));
    let left: Vec<bool> = projects.iter().map(|project| project.is_usual && is_left(project)).collect();
    for (project, is_left) in projects.iter_mut().zip(left) {
        (project.is_left, project.is_usual) = (is_left, project.is_usual && !is_left);
    }

    let files = projects.iter().flat_map(Project::compose_files).chain(&watched);
    let compose_files = compose::state_of(compose::with_neighbours(input.top, files));
    let ours = projects.iter().flat_map(|project| project.place_beside().into_iter().chain([project.dir.join(".env")]));
    let is_new = |path: &PathBuf| !input.ignored.contains(path) && input.index.find(&to_git(path)).is_none();
    let mut unruled: BTreeSet<PathBuf> = ours.filter(is_new).collect();
    let rules = (input.rules)(&unruled.iter().cloned().collect::<Vec<_>>());
    unruled.retain(|path| !rules.contains_key(path));
    let names_files = projects.iter().any(|project| !project.is_usual);
    for project in &mut projects {
        project.exposed = rules.iter().filter(|(_, ignored)| !**ignored).map(|(path, _)| path.clone()).collect();
        // Our Compose file has the name of the project, too, but who names files goes past it. A rule for a new environment
        // file would hide one that the project gets later. And if there is a sample, people make theirs from it as long as
        // there is none.
        let settings = project.dir.join(".env");
        let is_needless = project.place_beside().is_some() && !project.has_fixed_name() && !names_files;
        if is_needless && unruled.contains(&settings) || project.is_usual && has_sample(&input.top.join(&project.dir)) {
            unruled.remove(&settings);
            project.exposed.push(settings);
        }
    }
    if !projects.is_empty() {
        (input.compose)(&mut projects);
    }
    (projects, Plan { compose_files, unruled, ..Plan::default() })
}

/// Whether there is something in a directory from which people make an environment file.
fn has_sample(dir: &Path) -> bool {
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    files.into_iter().any(|file| dotenv::is_sample(&file.file_name().to_string_lossy()))
}

/// Gives the Compose projects of the checkout names, ports and data of their own. `servers` are the ports of the
/// database servers on which it has copies.
fn plan_containers(input: &Input, projects: &[Project], servers: &BTreeSet<u16>, block: &mut Block, plan: &mut Plan) {
    let usual: Vec<&Project> = projects.iter().filter(|project| project.is_usual).collect();
    let names: Names = usual.iter().flat_map(|project| project.names()).collect();
    let mut left_to_docker = BTreeSet::new();
    let mut separate = |project: &&Project| {
        let separation = project.model().map(|model| {
            model.separate(&project.name, &names, |port| {
                // Somebody may have edited our file, and then it counts as one of the project.
                if let Some((of_main, own)) = input.given.iter().find(|(_, own)| **own == port) {
                    block.map.insert(*of_main, *own);
                    return Some(port);
                }
                block.replace(port);
                let own = block.map.get(&port).copied();
                left_to_docker.extend(own.is_none().then_some(port));
                own
            })
        });
        separation.unwrap_or_default()
    };
    let separations: Vec<Separation> = usual.iter().map(&mut separate).collect();
    let own: Vec<Option<PathBuf>> = usual
        .iter()
        .zip(&separations)
        .map(|(project, separation)| {
            let own = plan_compose_file(input, project, separation, plan);
            lead_to_project(input, project, own.as_deref(), plan);
            own
        })
        .collect();
    // What variables say holds for all projects, as in the main checkout.
    if let ([project, ..], [own, ..]) = (&usual[..], &own[..])
        && !projects[0].is_left
    {
        lead_direnv_to_project(input, project, own.as_deref(), plan);
        let settings = project.settings(own.as_deref(), true).into_iter();
        plan.compose_variables = settings.map(|(name, value)| (name.to_owned(), value)).collect();
    }
    for name in usual.iter().map(|project| &project.name) {
        if !plan.compose.contains(name) {
            plan.compose.push(name.clone());
        }
    }
    lead_from_top(input, projects, plan);

    // It can be started in several directories.
    let is_only = usual.iter().map(|project| (&project.name, &project.files)).collect::<BTreeSet<_>>().len() == 1;
    let settings_in =
        |plan: &Plan, dir: &Path| dotenv::variables(&text_of(input, plan, &dir.join(".env")).unwrap_or_default());
    let (mut notes, mut told) = (Vec::new(), Vec::new());
    for ((project, mut separation), own) in usual.iter().zip(separations).zip(own) {
        let own = own.as_deref();
        let is_found = project.is_found(&separation, own.is_some(), &settings_in(plan, &project.dir));
        if !is_found && is_only {
            plan.export(project.settings(own, true));
        }
        let beside = settings_in(plan, &project.home());
        if let Some(note) = compose::about_start(project, &separation, own, is_found, &beside) {
            notes.push(note);
            told.push(*project);
        }
        notes.append(&mut separation.notes);
        // The copies of the databases are on the server that the main checkout uses.
        for (port, service) in servers.iter().filter_map(|port| Some((port, project.model()?.publisher(*port)?))) {
            notes.push(format!(
                "do not start {service} here, because the server of the main checkout has the copies; if containers need \
                 it, add to {} below [ports]: {service} = {port}, and each checkout has a server of its own, which is \
                 empty at first",
                crate::config::FILE
            ));
        }
    }
    notes.extend(compose::about_files(projects, &told, |project| settings_in(plan, &project.home())));
    if let Some(port) = left_to_docker.first() {
        notes.push(format!(
            "the project uses more than {BLOCK} ports; Docker chooses those for {port} and others, and docker compose ps \
             shows them"
        ));
    }
    let failed = usual.iter().filter_map(|project| Some((project, compose::failure(project.answer.as_ref()?)?)));
    let failed: Vec<_> = failed.collect();
    if let [(_, reason), ..] = failed[..] {
        let places: Vec<String> = failed.iter().map(|(project, _)| project.place()).collect();
        notes.push(format!(
            "docker compose --profile \"*\" config failed in {}, so containers there may have names, ports and volumes of \
             the main checkout; when it works, run: agentree adopt. The reason: {reason}",
            some_of(&places)
        ));
    }
    // Data is worth more than all else.
    notes.sort_by_key(|note| !note.contains(compose::DANGER));
    // The same files can belong to several projects.
    let mut known = BTreeSet::new();
    let new = notes.iter().filter(|note| known.insert(*note));
    plan.notes.extend(new.map(|note| format!("{}{note}", compose::NOTE)));
    let before = input.ignored.iter().chain(input.untracked).filter(|path| compose::is_ours(&input.top.join(path)));
    plan.obsolete = before.filter(|path| !plan.files.contains_key(*path)).cloned().collect();
}

/// Leads Compose to the only project from the top as well, unless there is one at the top that we have to leave alone.
/// `docker compose --env-file .env -f docker/compose.yaml` goes past our file and past the settings beside it.
fn lead_from_top(input: &Input, projects: &[Project], plan: &mut Plan) {
    let path = PathBuf::from(".env");
    if let [name] = &plan.compose[..]
        && !projects[0].dir.as_os_str().is_empty()
        && input.ignored.contains(&path)
    {
        let text = text_of(input, plan, &path).unwrap_or_default();
        plan.files.insert(path, dotenv::set(&text, compose::NAME, name));
    }
}

/// Gives the projects of the main checkout their new names in all other environment files that git ignores, too. People
/// name one of these with `--env-file`, and direnv reads some. Files for other machines keep the name of the project
/// there.
fn rename_projects(input: &Input, files: &[EnvFile], projects: &[Project], plan: &mut Plan) {
    let is_for_here = |file: &&EnvFile| file.ignored && !compose::is_for_elsewhere(&file_name(&file.path));
    for path in files.iter().filter(is_for_here).map(|file| &file.path) {
        let text = text_of(input, plan, path).unwrap_or_default();
        let name = dotenv::variables(&text).remove(compose::NAME).unwrap_or_default();
        let in_main = compose::name_set_in(&input.main.join(path));
        let is_own = in_main.as_ref() != Some(&name) && is_of_somebody(input, projects, &name);
        if name.is_empty() || is_own || plan.compose.contains(&name) {
            continue;
        }
        let is_in_main = |name: &String| projects.iter().any(|project| project.is_in_main(name));
        let Some(in_main) = in_main.or(Some(name).filter(is_in_main)) else { continue };
        let name = compose::new_name(projects, input.prefix, &in_main);
        let set = if file_name(path) == DIRENV { dotenv::set_again } else { dotenv::set };
        plan.files.insert(path.clone(), set(&text, compose::NAME, &name));
        if !plan.compose.contains(&name) {
            plan.compose.push(name);
        }
    }
}

/// Plans a Compose file for what the checkout has of its own. Returns its path, if there has to be one.
fn plan_compose_file(input: &Input, project: &Project, separation: &Separation, plan: &mut Plan) -> Option<PathBuf> {
    let beside = project.place_beside();
    let is_beside = beside.is_some();
    let path = beside.unwrap_or_else(|| input.private.join(project.private_name()));
    let own = input.top.join(&path);
    // Somebody may be editing the files of the project. Until Compose can read them, what we have made before is better
    // than nothing, unless an earlier branch has left it behind.
    let before = if project.model().is_none() { read(&own) } else { None };
    let before = before.filter(|text| text.contains(&project.name));
    // It can also be there only for the name of the project. With other options, Compose does not read `.env`.
    let is_for_name = is_beside && (project.has_fixed_name() || own_settings(input, project, plan).is_none());
    let is_needed = is_for_name || !separation.is_empty();
    let text = before.or_else(|| is_needed.then(|| project.file_for(separation)))?;
    let files = if is_beside { &mut plan.files } else { &mut plan.private_files };
    files.insert(path, text);
    Some(own)
}

/// The text of the environment file through which we can lead Compose to a project. `None` if it has to stay as it is, if
/// git would show it, or if only the main checkout has one: a program that misses its settings says so, but not if it
/// finds a file with ours alone.
fn own_settings(input: &Input, project: &Project, plan: &Plan) -> Option<String> {
    let path = project.dir.join(".env");
    if input.ignored.contains(&path) {
        return text_of(input, plan, &path);
    }
    let is_there = |top: &Path| fsx::exists(&top.join(&path));
    (!is_there(input.top) && !is_there(input.main) && !project.exposed.contains(&path)).then(String::new)
}

/// Leads Compose to the name of a project, and to our file `own`.
fn lead_to_project(input: &Input, project: &Project, own: Option<&Path>, plan: &mut Plan) {
    if let Some(text) = own_settings(input, project, plan) {
        let text = compose::without_ours(&text);
        let settings = project.settings(own, false);
        let text = settings.iter().fold(text, |text, (name, value)| dotenv::set(&text, name, value));
        plan.files.insert(project.dir.join(".env"), text);
    }
}

/// The same for the settings in `.envrc`. direnv makes variables of them, which Compose prefers to every file that it
/// reads.
fn lead_direnv_to_project(input: &Input, project: &Project, own: Option<&Path>, plan: &mut Plan) {
    let path = PathBuf::from(DIRENV);
    let text = text_of(input, plan, &path).unwrap_or_default();
    plan.for_direnv = project.settings(own, false);
    let ours = plan.lead_direnv(&text);
    if ours == text {
        return;
    }
    if input.ignored.contains(&path) {
        plan.files.insert(path, ours);
    } else {
        plan.export(project.settings(own, true));
        plan.tracked.entry(path).or_default();
    }
}

/// Tells which configurations lead to servers of the main checkout, and remembers those that lead to unknown ones.
/// `proxies` are addresses in packages.
fn note_addresses(
    input: &Input,
    files: &[EnvFile],
    proxies: &[(PathBuf, String)],
    changes: &Changes,
    ports: &mut Ports,
    plan: &mut Plan,
) {
    let ports_in = |text: &str| -> BTreeSet<u16> {
        text.lines().filter(|line| is_in_force(line, files)).flat_map(dotenv::web_ports).collect()
    };
    // There can be hundreds of them. They are listed in the order of the index.
    let configurations = named(input.index, |name| CONFIGURATIONS.iter().any(|known| name.starts_with(known)));
    let read_ones = Mutex::new(BTreeMap::new());
    par::run(par::io_threads(), configurations.iter().enumerate().collect(), |(at, path), _| {
        let ports = ports_in(&read(&input.top.join(path)).unwrap_or_default());
        par::lock(&read_ones).insert(at, (path, ports));
    });
    let read_ones = read_ones.into_inner().unwrap_or_default().into_values();
    let mut found: BTreeMap<u16, Vec<String>> = BTreeMap::new();
    for (path, ports) in read_ones.chain(proxies.iter().map(|(path, address)| (path, ports_in(address)))) {
        ports.into_iter().for_each(|port| found.entry(port).or_default().push(path.display().to_string()));
    }
    for (port, mut names) in found {
        if let Some(own) = changes.ports.get(&port) {
            plan.notes.push(format!(
                "localhost:{port} in {} is the main checkout's server; this checkout's is localhost:{own}",
                names.join(", ")
            ));
        } else {
            ports.mentioned.entry(port).or_insert(names.swap_remove(0));
        }
    }
}

/// Deals with tools that connect checkouts by something else than files.
fn plan_other_tools(input: &Input, plan: &mut Plan) {
    if input.index.find(b"supabase/config.toml").is_some() {
        plan.notes.push("supabase start, stop and db reset act on containers that all checkouts share".into());
    }
    // Workers find each other through one directory for each user, by a name that is the same everywhere.
    if !named(input.index, |name| matches!(name, "wrangler.toml" | "wrangler.json" | "wrangler.jsonc")).is_empty() {
        let registry = input.top.join(".wrangler").join("registry");
        plan.variables.insert("WRANGLER_REGISTRY_PATH".into(), registry.to_string_lossy().into_owned());
    }
}

/// The port that a server uses in the main checkout, and whether that is only a guess.
fn server_port(server: &Server, files: &[EnvFile], ports: &Ports) -> (u16, bool) {
    if server.is_variable_unsure && ports.here.contains(&server.port) {
        return (server.port, false);
    }
    let value = |variable: &str| {
        let is_for_server = |file: &&EnvFile| match file.path.parent() {
            // Further up it may be meant for another server.
            Some(dir) if variable == "PORT" => dir == server.dir,
            Some(dir) => server.dir.starts_with(dir),
            None => false,
        };
        // The nearest file counts most, and in a directory the one that is only for this machine.
        let order = |file: &EnvFile| {
            let name = file_name(&file.path);
            (Reverse(file.path.components().count()), !name.ends_with(".local"), name.len())
        };
        let port = |file: &EnvFile| Some((order(file), file.variables.get(variable)?.parse::<u16>().ok()?));
        files.iter().filter(is_for_server).filter_map(port).min().map(|(_, port)| port)
    };
    // A port for `apps/web` is often called `WEB_PORT`.
    let by_directory = format!("{}_PORT", file_name(&server.dir).to_ascii_uppercase().replace('-', "_"));
    let set = server.variable.as_deref().and_then(|variable| value(variable).or_else(|| value(&by_directory)));
    set.map_or((server.port, server.is_guess), |port| (port, false))
}

fn start_commands(servers: &[Server], files: &[EnvFile], ports: &Ports, block: &mut Block) -> Vec<Start> {
    let mut order: Vec<(usize, &Server)> = servers.iter().enumerate().collect();
    // Two servers may have the same port, and then one gets another. The addresses in the files are hardly those of
    // the one whose port we only guess.
    order.sort_by_key(|(_, server)| server_port(server, files, ports).1);
    let mut taken = BTreeSet::new();
    let mut commands = BTreeMap::new();
    for (at, server) in order {
        let usual = block.map.get(&server_port(server, files, ports).0).copied();
        let Some(port) = usual.filter(|port| taken.insert(*port)).or_else(|| block.next()) else {
            break;
        };
        commands.insert(at, Start { dir: server.dir.clone(), command: server.command(port), port });
    }
    commands.into_values().collect()
}

/// Finds the variables that a branch has added to files which git does not ignore. It can come from a stranger, and there
/// are variables that shells and git run. So programs only get those from us that lead to a server or a database in the
/// main checkout, too. That can be another one. `paths` are those of all environment files.
fn refuse_new_variables(input: &Input, paths: &[(PathBuf, bool)], changes: &Changes, files: &mut [EnvFile]) {
    let paths: BTreeSet<_> = paths.iter().chain(input.in_main).cloned().collect();
    let in_main = env_files(input.main, &Changes::default(), &paths.into_iter().collect::<Vec<_>>());
    // What the main checkout has, by its files and by the configuration. `changes` are also about what only the branch names.
    let ports = input.config.ports.values().map(|port| (*port, 0)).collect();
    let mut there = Changes { ports, redis: BTreeMap::new(), ..changes.clone() };
    let settings = in_main.iter().map(|file| &file.variables).chain([&input.config.env]);
    settings.for_each(|variables| there.add(Changes::of_all(variables)));
    let mut all = changes.clone();
    all.add(there.clone());
    files.iter().for_each(|file| all.add(Changes::of_all(&file.variables)));
    let leading = |file: &EnvFile| {
        let mut new = dotenv::rewritten(&file.variables, &all);
        new.retain(|name, value| file.variables[name] != *value);
        new.into_keys()
    };
    let known: BTreeSet<String> = in_main.iter().flat_map(leading).chain(input.config.env.keys().cloned()).collect();
    for file in files.iter_mut().filter(|file| !file.ignored) {
        let (text, variables) = (&file.text, dotenv::variables(&file.text));
        let names = |changes| dotenv::changed(text, &dotenv::rewrite(text, changes)).into_keys();
        // About `PORT`, we decide ourselves. What refers only to others that are not new leads where these lead.
        let new = names(&all).filter(|name| name != "PORT" && !known.contains(name)).collect();
        let of_main = names(&there).collect();
        [file.refused, file.of_main] = [new, of_main].map(|names| dotenv::with_dependents(text, &variables, names));
    }
}

/// Plans copies of databases. Returns those that nobody has made yet, although they may be there later.
fn plan_databases(input: &Input, files: &[EnvFile], plan: &mut Plan, changes: &mut Changes) -> BTreeSet<Postgres> {
    for (at, database) in input.config.database.iter().enumerate() {
        plan.other_databases.push((at, changes.other_databases[&database.name].clone()));
    }
    // The server may be down when a checkout is prepared once more.
    let is_known = |found: &Postgres| {
        input.undo.databases.iter().any(|((port, _), name)| (*port, name) == (found.port, &found.database))
    };
    let in_files = files.iter().flat_map(|file| {
        let (before, own) = (dotenv::databases(&file.before), dotenv::databases(&dotenv::variables(&file.text)));
        let is_for_all = !file_name(&file.path).ends_with(".local");
        // A default may lead nowhere, and so may a name in `.env.ci` for the server whose address is in `.env`, or the port
        // of one that runs only for tests.
        let is_optional = move |name: &String, found: &Postgres| {
            let is_another = before.get(name).is_some_and(|(known, _)| !known.is_same_database(found));
            let is_whole = own.get(name).is_some_and(|(known, _)| known == found);
            (is_for_all && is_another || file.is_alone.is_some()) && !is_whole || is_default(name, file, files)
        };
        let found = dotenv::databases(&file.variables).into_iter().filter(|(name, _)| !file.refused.contains(name));
        found.map(move |(name, (found, is_certain))| (is_certain, is_optional(&name, &found), found))
    });
    let configured = dotenv::databases(&input.config.env).into_values();
    let mut found: Vec<(bool, bool, Postgres)> =
        in_files.chain(configured.map(|(found, is_certain)| (is_certain, false, found))).collect();
    // About what is certain, nobody has to ask the server.
    found.sort_by_key(|(is_certain, is_optional, _)| !is_certain || *is_optional);
    let (mut seen, mut missing) = (BTreeSet::new(), BTreeSet::new());
    for (is_certain, is_optional, mut database) in found {
        // What the configuration describes is not ours to copy, and the main checkout may itself be set
        // up by us.
        // A server that every checkout has for itself needs no copies.
        if changes.other_databases.contains_key(&database.database) || changes.servers.contains(&database.port) {
            continue;
        }
        let is_copied = plan.databases.iter().any(|(known, _)| known.is_same_database(&database));
        let is_there = is_certain && !is_optional || is_copied || is_known(&database);
        if !seen.insert(database.clone()) {
            continue;
        }
        if !is_there && !(input.has_database)(&database) {
            missing.extend(is_certain.then_some(database));
            continue;
        }
        if let Some((known, _)) = plan.databases.iter_mut().find(|(known, _)| known.is_same_database(&database)) {
            // The first login should be one that is likely to work. One of the names is only known in containers.
            let rank = |login: &Postgres| (login.host == "host.docker.internal", login.password.is_none());
            if rank(&database) < rank(known) {
                std::mem::swap(known, &mut database);
            }
            plan.logins.push(database);
            continue;
        }
        let name = db::name_for(&database.database, input.suffix);
        changes.databases.insert((database.port, database.database.clone()), name.clone());
        plan.databases.push((database, name));
    }
    // A file can change the port of a server whose name of a database is in a file before it. That name has to follow.
    for file in files {
        let found = dotenv::databases(&file.variables);
        for (name, (before, _)) in dotenv::databases(&file.before) {
            let found = found.get(&name).filter(|(found, _)| found.database == before.database);
            let copy = found.and_then(|(found, _)| changes.databases.get(&(found.port, found.database.clone())));
            if let Some(copy) = copy.cloned() {
                changes.databases.entry((before.port, before.database)).or_insert(copy);
            }
        }
    }
    follow_settings(files, changes, &missing);
    let copy_of = |original: &Postgres| changes.databases.get(&(original.port, original.database.clone()));
    plan.logins.retain(|login| copy_of(login).is_some());
    plan.databases.retain_mut(|(original, name)| copy_of(original).map(|copy| name.clone_from(copy)).is_some());
    missing
}

/// Makes sure that the settings of the checkout lead to the copies of databases, and otherwise to the same ones as before.
/// In `${DB_NAME}_test`, the new name follows from another one, so the copy gets that. A database has no copy if some
/// settings would not lead there.
fn follow_settings(files: &[EnvFile], changes: &mut Changes, missing: &BTreeSet<Postgres>) {
    let mut renamed = BTreeSet::new();
    while let Some((original, name)) = missed_copy(files, changes, missing) {
        match name.filter(|_| renamed.insert(original.clone())) {
            Some(name) => changes.databases.insert(original, name),
            None => changes.databases.remove(&original),
        };
    }
}

/// The port and the name of a database whose copy some of the new settings would miss, and the name to which they lead
/// instead. There is none if they still lead to the original, or have another login, or if the new name is also in the
/// address of a database without a copy.
fn missed_copy(
    files: &[EnvFile],
    changes: &Changes,
    missing: &BTreeSet<Postgres>,
) -> Option<((u16, String), Option<String>)> {
    let texts = rewritten(files, changes);
    let databases = |at: usize| {
        let after = dotenv::databases_anywhere(&variables_of(at, files, &texts));
        let before = dotenv::databases_anywhere(&files[at].variables).into_iter();
        // Whoever uses a file for another machine here learns from the server there that it has no such database.
        let is_for_here = !compose::is_for_elsewhere(&file_name(&files[at].path));
        let before = before.filter(move |(_, (old, _))| is_for_here || dotenv::is_local(&old.host));
        before.map(move |(name, (old, _))| (old, after.get(&name).cloned()))
    };
    let is_there = |(original, _): &(Postgres, _)| !missing.contains(original);
    (0..files.len()).flat_map(databases).filter(is_there).find_map(|(original, new)| {
        let key = (original.port, original.database.clone());
        let has_same_login = |new: &Postgres| *new == Postgres { database: new.database.clone(), ..original.clone() };
        let new = new.map(|(new, _)| new).filter(has_same_login);
        let name = new.map(|new| new.database).filter(|name| *name != original.database);
        let Some(copy) = changes.databases.get(&key).filter(|_| dotenv::is_local(&original.host)) else {
            let is_cause = |((_, old), new): &(&(u16, String), &String)| *old == key.1 && Some(*new) == name.as_ref();
            return changes.databases.iter().find(is_cause).map(|(cause, _)| (cause.clone(), None));
        };
        (name.as_ref() != Some(copy)).then_some((key, name))
    })
}

/// Leaves out the copies of databases to which nothing in the checkout leads, because their names are only in files that we
/// do not change. `texts` are the new ones of all files.
fn leave_out_unused_copies(files: &[EnvFile], texts: &[String], changes: &mut Changes, plan: &mut Plan) {
    let in_checkout = |(file, new): (&EnvFile, &String)| if file.ignored { new } else { &file.text }.clone();
    let texts: Vec<String> = files.iter().zip(texts).map(in_checkout).collect();
    let mut given = plan.variables.clone();
    for file in files {
        let names = plan.tracked.get(&file.path).into_iter().flatten();
        given.extend(names.filter_map(|name| Some((name.clone(), file.wanted.get(name)?.clone()))));
    }
    // Not every program is started with our variables.
    let found = (0..files.len()).map(|at| variables_of(at, files, &texts)).chain([Variables::new()]);
    let found = found.flat_map(|own| [own.clone(), own.into_iter().chain(given.clone()).collect()]);
    let databases = found.flat_map(|variables| dotenv::databases(&variables).into_values());
    let used: BTreeSet<String> = databases.map(|(database, _)| database.database).collect();
    changes.databases.retain(|_, name| used.contains(name));
    plan.databases.retain(|(_, name)| used.contains(name));
}

/// The port for the variable `PORT` if the project has one server. With one value for several, only the first would start.
fn port_of_only_server(
    input: &Input,
    development: &Development,
    ports: &Ports,
    changes: &Changes,
    plan: &Plan,
) -> Option<u16> {
    let known: BTreeSet<u16> = plan.start.iter().map(|start| start.port).collect();
    let in_files: BTreeSet<u16> = ports.main.iter().filter_map(|port| changes.ports.get(port)).copied().collect();
    // A port in a file may be that of a server that we do not know.
    let others = in_files.difference(&known).count().max(development.unknown.len());
    let only = known.first().or(in_files.first()).copied().unwrap_or(input.base_port);
    (known.len() + others <= 1).then_some(only)
}

/// Plans what programs find in their variables. `texts` are the new ones of the files, and `only_port` is that of the only
/// server.
fn plan_variables(
    input: &Input,
    files: &[EnvFile],
    texts: &[String],
    configured: &Variables,
    only_port: Option<u16>,
    changes: &Changes,
    plan: &mut Plan,
) {
    // We never edit tracked files. A variable of the process takes precedence over every file, so it can
    // replace a value in a tracked file, but only if no other file has another value for it.
    let mut values: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut add = |(name, value): (String, String)| {
        values.entry(name).or_default().insert(value);
    };
    let mut unchanged: BTreeMap<String, Vec<&PathBuf>> = BTreeMap::new();
    for (file, text) in files.iter().zip(texts) {
        file.wanted.clone().into_iter().for_each(&mut add);
        let mut alone = dotenv::variables(text);
        // Programs resolve references by themselves, and find there what we set.
        let changed = dotenv::changed(&file.text, text).into_keys().chain(file.refused.iter().cloned());
        for name in changed.filter(|_| !file.ignored) {
            alone.remove_entry(&name).into_iter().for_each(&mut add);
            unchanged.entry(name).or_default().push(&file.path);
        }
    }
    plan.variables.extend(configured.iter().map(|(name, value)| (name.clone(), value.clone())));
    plan.variables.extend(only_port.map(|port| ("PORT".to_owned(), port.to_string())));
    let mut obstacles = BTreeMap::new();
    for (name, paths) in &unchanged {
        let obstacle = if paths.iter().any(|path| path.to_str().is_none()) {
            // JSON can only hold Unicode, so we would not find the file again.
            Some("its path is not Unicode")
        } else if plan.variables.contains_key(name) {
            // Programs get that one.
            None
        } else if files.iter().any(|file| file.refused.contains(name)) {
            Some(
                "agentree takes a variable from a branch only if the main checkout has it for a server or a database on \
                 this machine, too",
            )
        } else if values[name].iter().any(|value| dotenv::is_incomplete(value)) {
            // Programs do not resolve references in variables that they inherit.
            Some("the values refer to variables that are not set there")
        } else if values[name].len() > 1 {
            Some("other files have other values")
        } else if name == "PORT" {
            Some("all servers of the project would get it")
        } else {
            None
        };
        for path in paths.iter().filter(|path| path.to_str().is_some()) {
            let names = plan.tracked.entry(path.to_path_buf()).or_default();
            names.extend(obstacle.is_none().then(|| name.clone()));
        }
        let Some(obstacle) = obstacle else { continue };
        let is_of_main = files.iter().any(|file| file.of_main.contains(name));
        let (names, places): &mut (Vec<&str>, BTreeSet<String>) = obstacles.entry((is_of_main, obstacle)).or_default();
        names.push(name);
        places.extend(paths.iter().map(|path| path.display().to_string()));
    }
    for ((is_of_main, obstacle), (names, places)) in obstacles {
        let (names, places) = (names.join(", "), places.into_iter().collect::<Vec<_>>().join(", "));
        let what = if is_of_main {
            format!("programs that read {places} use the port or the database of the main checkout ({names})")
        } else {
            format!("all checkouts of this branch have the same {names}")
        };
        let advice = format!("; to change that, set them in [env] of {}", crate::config::FILE);
        let advice = if names == "PORT" { "" } else { &advice };
        plan.notes.push(format!("{what}: git does not ignore {places}, and {obstacle}{advice}"));
    }
    for (name, port) in &input.config.ports {
        let name = name.to_ascii_uppercase().replace('-', "_");
        if let Some(port) = changes.ports.get(port) {
            plan.variables.insert(format!("AGENTREE_PORT_{name}"), port.to_string());
        }
    }
    plan.variables.insert("AGENTREE_PORT".into(), input.base_port.to_string());
    plan.variables.insert("AGENTREE_SUFFIX".into(), input.suffix.to_owned());
    plan.variables.insert(shell::MAIN.into(), input.main.to_string_lossy().into_owned());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::Model;
    use crate::git::Repo;
    use crate::git::testing::{repo, write};

    /// Plans for a repository with the given tracked and ignored files.
    fn plan_for(tracked: &[(&str, &str)], ignored: &[(&str, &str)], config: &Config) -> Plan {
        plan_after(&Plan::default(), tracked, ignored, config)
    }

    /// Plans once more for a checkout that was prepared like `before`.
    fn plan_after(before: &Plan, tracked: &[(&str, &str)], ignored: &[(&str, &str)], config: &Config) -> Plan {
        plan_with(&|_| Some(usual_answer()), before, tracked, ignored, config)
    }

    /// Plans with a server that has some databases.
    fn plan_on(has_database: &dyn Fn(&Postgres) -> bool, tracked: &[(&str, &str)], ignored: &[(&str, &str)]) -> Plan {
        plan_all(tracked, &|_| None, has_database, &Plan::default(), tracked, ignored, &Config::default())
    }

    /// Plans for a branch whose tracked files are not those of the main checkout.
    fn plan_for_branch(in_main: &[(&str, &str)], tracked: &[(&str, &str)]) -> Plan {
        plan_all(in_main, &|_| None, &|_| false, &Plan::default(), tracked, &[], &Config::default())
    }

    /// Plans for a repository with the given tracked files. `answer` is that of Compose, if there is one.
    fn plan_for_compose(answer: Option<compose::Answer>, tracked: &[(&str, &str)]) -> Plan {
        plan_with(&|_| answer.clone(), &Plan::default(), tracked, &[], &Config::default())
    }

    /// Plans with an answer of Compose for each project, whatever the files say.
    fn plan_with(
        answer: &dyn Fn(&Project) -> Option<compose::Answer>,
        before: &Plan,
        tracked: &[(&str, &str)],
        ignored: &[(&str, &str)],
        config: &Config,
    ) -> Plan {
        plan_all(tracked, answer, &|_| false, before, tracked, ignored, config)
    }

    fn plan_all(
        in_main: &[(&str, &str)],
        answer: &dyn Fn(&Project) -> Option<compose::Answer>,
        has_database: &dyn Fn(&Postgres) -> bool,
        before: &Plan,
        tracked: &[(&str, &str)],
        ignored: &[(&str, &str)],
        config: &Config,
    ) -> Plan {
        let (main, dir) = (repo(in_main), repo(tracked));
        write(main.path(), ignored);
        write(dir.path(), ignored);
        let index = |dir: &Path| Repo::find(dir).unwrap().index_of(dir).unwrap();
        let (index, in_main) = (index(dir.path()), env_paths(Some(&index(main.path())), &[], &[]));
        let ignored: Vec<PathBuf> = ignored.iter().map(|(path, _)| PathBuf::from(path)).collect();
        let input = Input {
            main: main.path(),
            top: dir.path(),
            index: &index,
            ignored: &ignored,
            untracked: &[],
            left_behind: &[],
            in_main: &in_main,
            config,
            adopted: false,
            names_given: &BTreeSet::new(),
            base_port: 20_010,
            suffix: "_20010",
            prefix: "shop-1-1f3a",
            given: &before.ports,
            undo: &before.changes.reversed(),
            redis: &BTreeMap::new(),
            has_database,
            rules: &|_| BTreeMap::new(),
            compose: &|projects| {
                let asked = projects.iter_mut().filter(|project| !project.files.is_empty());
                asked.for_each(|project| project.answer = answer(project));
            },
            private: Path::new("/private"),
        };
        let mut redis: BTreeMap<_, _> =
            redis_databases(&input).iter().map(|(server, number)| ((server.port, *number), number + 3)).collect();
        redis.retain(|database, _| can_replace_redis(&input, *database));
        let mut plan = plan(&Input { redis: &redis, ..input });
        // Windows has another separator in paths.
        plan.notes.iter_mut().for_each(|note| *note = note.replace('\\', "/"));
        plan
    }

    /// The usual answer.
    const COMPOSE: &str = r#"{"services": {
        "db": {"image": "postgres", "ports": [{"target": 5432, "published": "5432"}]},
        "web": {"image": "nginx", "ports": [{"target": 80, "published": "3000"}]}},
        "networks": {"inner": {"name": "fixed"}}}"#;

    fn usual_answer() -> compose::Answer {
        Ok(serde_json::from_str(COMPOSE).unwrap())
    }

    fn text<'a>(plan: &'a Plan, path: &str) -> &'a str {
        &plan.files[Path::new(path)]
    }

    #[test]
    fn an_ignored_file_gets_the_new_port_and_database() {
        let env = "PORT=3000\nDATABASE_URL=postgres://localhost/shop\n";
        let plan = plan_for(&[("a", "")], &[(".env", env)], &Config::default());
        assert_eq!(text(&plan, ".env"), "PORT=20010\nDATABASE_URL=postgres://localhost/shop_20010\n");
    }

    #[test]
    fn a_url_of_a_server_from_a_script_follows_its_port() {
        let package = r#"{"scripts": {"dev": "next dev -p 3005"}}"#;
        let plan =
            plan_for(&[("package.json", package)], &[(".env", "APP_URL=http://localhost:3005\n")], &Config::default());
        assert_eq!(text(&plan, ".env"), "APP_URL=http://localhost:20010\n");
    }

    const NEXT: &str = r#"{"scripts": {"dev": "next dev"}}"#;
    const NEST: &str = r#"{"scripts": {"dev": "nest start --watch"}}"#;

    #[test]
    fn a_server_is_started_on_the_port_that_its_variable_gets() {
        let next = ("package.json", r#"{"scripts": {"dev": "next dev -p $WEB_PORT"}}"#);
        let vite = ("package.json", r#"{"scripts": {"dev": "vite"}}"#);
        let config =
            ("vite.config.ts", "export default { server: { port: Number(loadEnv(mode, '.', '').VITE_PORT) } }");
        let cases: [(&[(&str, &str)], &str); 3] =
            [(&[("bin/rails", "")], "PORT"), (&[vite, config], "VITE_PORT"), (&[next], "WEB_PORT")];
        for (tracked, variable) in cases {
            let env = format!("{variable}=4000\nURL=http://localhost:4000\n");
            let plan = plan_for(tracked, &[(".env", &env)], &Config::default());
            let port = plan.start[0].port;
            assert_eq!(text(&plan, ".env"), format!("{variable}={port}\nURL=http://localhost:{port}\n"));
        }
    }

    #[test]
    fn next_takes_the_port_in_the_file_unless_an_address_has_its_usual_one() {
        let start = |env: &str| {
            let plan = plan_for(&[("package.json", NEXT)], &[(".env", env)], &Config::default());
            (text(&plan, ".env").to_owned(), plan.start[0].port, plan.variables.get("PORT").cloned())
        };
        let same = "PORT=20010\nURL=http://localhost:20010\n".to_owned();
        assert_eq!(start("PORT=3005\nURL=http://localhost:3005\n"), (same, 20_010, Some("20010".into())));
        // The other port is that of another server.
        let other = "PORT=20010\nURL=http://localhost:20011\n".to_owned();
        assert_eq!(start("PORT=3005\nURL=http://localhost:3000\n"), (other, 20_011, None));
    }

    #[test]
    fn nuxt_reads_its_port_from_the_file() {
        let nuxt = ("package.json", r#"{"scripts": {"dev": "nuxt dev"}}"#);
        let plan = plan_for(&[nuxt], &[(".env", "PORT=3005\nURL=http://localhost:3000\n")], &Config::default());
        assert!(text(&plan, ".env").starts_with(&format!("PORT={}\n", plan.start[0].port)), "{:?}", plan.start);
    }

    #[test]
    fn a_port_in_a_script_counts_more_than_the_variable() {
        for program in ["next", "nuxt"] {
            let package = format!(r#"{{"scripts": {{"dev": "{program} dev --port 3005"}}}}"#);
            let plan = plan_for(&[("package.json", &package)], &[(".env", "PORT=4000\n")], &Config::default());
            assert_ne!(text(&plan, ".env"), format!("PORT={}\n", plan.start[0].port), "{program}");
        }
    }

    #[test]
    fn servers_find_their_ports_by_the_names_of_their_directories() {
        let tracked = [("apps/api/package.json", NEST), ("apps/web/package.json", NEXT)];
        for web in ["3000", "3005"] {
            let env = format!("WEB_PORT={web}\nAPI_PORT=4000\n");
            let plan = plan_for(&tracked, &[(".env", &env)], &Config::default());
            let ports: Vec<u16> = plan.start.iter().map(|start| start.port).collect();
            assert_eq!(text(&plan, ".env"), format!("WEB_PORT={}\nAPI_PORT={}\n", ports[1], ports[0]));
        }
    }

    #[test]
    fn a_server_whose_port_is_a_guess_does_not_take_that_of_another() {
        let tracked = [("apps/api/package.json", NEST), ("apps/web/package.json", NEXT)];
        let plan = plan_for(&tracked, &[(".env", "WEB_URL=http://localhost:3000\n")], &Config::default());
        assert_eq!(text(&plan, ".env"), format!("WEB_URL=http://localhost:{}\n", plan.start[1].port));
        assert_ne!(plan.start[0].port, plan.start[1].port);
    }

    #[test]
    fn a_file_for_this_machine_alone_decides_about_a_port() {
        let next = [("package.json", r#"{"scripts": {"dev": "next dev -p $WEB_PORT"}}"#)];
        let ignored =
            [(".env", "WEB_PORT=4000\n"), (".env.local", "WEB_PORT=5000\n"), (".env.test", "WEB_PORT=6000\n")];
        let plan = plan_for(&next, &ignored, &Config::default());
        assert_eq!(text(&plan, ".env.local"), format!("WEB_PORT={}\n", plan.start[0].port));
    }

    #[test]
    fn programs_get_a_variable_for_their_port_only_if_there_is_one_server() {
        let has_port = |tracked: &[(&str, &str)], ignored: &[(&str, &str)]| {
            plan_for(tracked, ignored, &Config::default()).variables.contains_key("PORT")
        };
        let (api, web) = (("apps/api/package.json", NEST), ("apps/web/package.json", NEXT));
        let env = ("apps/api/.env", "PORT=4000\n");
        assert_eq!([has_port(&[web], &[]), has_port(&[api], &[env])], [true; 2]);
        assert_eq!([has_port(&[web, api], &[]), has_port(&[web], &[env])], [false; 2]);
        // Nobody knows the port of this one, but it would take the same as the other.
        let unknown = ("apps/api/package.json", r#"{"scripts": {"dev": "node --watch ."}}"#);
        assert_eq!(
            [has_port(&[web, unknown], &[]), has_port(&[unknown], &[]), has_port(&[unknown], &[env])],
            [false, true, true]
        );
        // At the top, it is hardly for the one that has a directory of its own.
        assert_eq!(
            [has_port(&[web], &[(".env", "PORT=4000\n")]), has_port(&[web], &[(".env", "PORT=3000\n")])],
            [false, true]
        );
        let plan = plan_for(&[web, env], &[], &Config::default());
        assert!(!plan.variables.contains_key("PORT") && plan.tracked.values().all(BTreeSet::is_empty), "{plan:?}");
        assert!(plan.notes[0].ends_with("and all servers of the project would get it"), "{:?}", plan.notes);
        assert_eq!(plan.notes.len(), 1, "{:?}", plan.notes);
    }

    #[test]
    fn servers_whose_port_nobody_knows_are_reported_only_if_nobody_has_decided_about_that() {
        let notes = |tracked: &[(&str, &str)], config: &Config| plan_for(tracked, &[], config).notes;
        let worker = ("apps/worker/package.json", r#"{"scripts": {"dev": "tsx watch ."}}"#);
        let several = [("apps/web/package.json", NEXT), worker];
        let [note] = &notes(&several, &Config::default())[..] else { panic!() };
        assert!(
            note.starts_with("scripts in apps/worker may start") && note.ends_with("where that is not set"),
            "{note}"
        );
        let alone = [("package.json", r#"{"scripts": {"dev": "concurrently 'next dev' 'node api.js'"}}"#)];
        assert!(notes(&alone, &Config::default())[0].starts_with("scripts in the top directory may start"));
        // Turborepo hides variables from the programs that it runs.
        let in_turbo = [several[0], several[1], ("turbo.json", "{}")];
        assert!(notes(&in_turbo, &Config::default())[0].ends_with("in globalPassThroughEnv of turbo.json as well"));
        // Each server has a line of its own that starts it on another port.
        let known = [several[0], ("apps/docs/package.json", NEXT)];
        assert_eq!(notes(&known, &Config::default()), [""; 0]);
        let with_port = plan_for(&several, &[("apps/worker/.env", "PORT=4000\n")], &Config::default());
        assert_eq!(with_port.notes, [""; 0]);
        // Whoever has decided about the ports knows it.
        let ports = Config { ports: [("web".to_owned(), 3000)].into(), ..Config::default() };
        let port = Config { env: [("PORT".to_owned(), "3000".to_owned())].into(), ..Config::default() };
        for config in [ports, port] {
            assert_eq!(notes(&several, &config), [""; 0]);
        }
    }

    #[test]
    fn a_url_of_an_unknown_server_stays_and_is_reported() {
        let plan = plan_for(&[("a", "")], &[(".env", "API_URL=http://localhost:8000\n")], &Config::default());
        assert_eq!(text(&plan, ".env"), "API_URL=http://localhost:8000\n");
        assert!(plan.notes[0].contains("below [ports]: api = 8000"), "{:?}", plan.notes);
    }

    #[test]
    fn a_value_in_a_tracked_file_is_replaced_by_a_variable() {
        let plan = plan_for(&[(".env", "API_PORT=4000\nTITLE=shop\n")], &[], &Config::default());
        assert_eq!(plan.tracked, [(".env".into(), ["API_PORT".into()].into())].into());
    }

    #[test]
    fn a_variable_that_the_main_checkout_has_in_another_file_is_no_new_one() {
        let env = "API_PORT=4000\n";
        let plan = plan_for_branch(&[("api/.env", env)], &[("apps/api/.env", env), (".env.test", env)]);
        let names: BTreeSet<String> = ["API_PORT".into()].into();
        assert_eq!(plan.tracked, [".env.test", "apps/api/.env"].map(|path| (path.into(), names.clone())).into());
        let known: Variables = [("API_PORT".into(), "4000".into())].into();
        let expected = [(".env.test", known.clone()), ("api/.env", Variables::new()), ("apps/api/.env", known)];
        assert_eq!(plan.env_files, expected.map(|(path, known)| (path.into(), known)).into());
    }

    #[test]
    fn a_branch_brings_no_variables_and_no_databases_of_its_own() {
        let old = "DB_URL=postgres://localhost/shop\n";
        let new = "SEARCH_URL=postgres://localhost/search\nWEB_PORT=3000\nLOG_LEVEL=info\n";
        let plan = plan_for_branch(&[(".env", old)], &[(".env", &format!("{old}{new}"))]);
        assert_eq!(plan.tracked, [(".env".into(), ["DB_URL".into()].into())].into());
        assert_eq!(plan.databases.iter().map(|(from, _)| &*from.database).collect::<Vec<_>>(), ["shop"]);
        // The other one says that the file stays as it is.
        let [note, _] = &plan.notes[..] else { panic!("{:?}", plan.notes) };
        assert!(
            note.contains("the same SEARCH_URL, WEB_PORT: ") && note.contains("only if the main checkout has"),
            "{note}"
        );
    }

    #[test]
    fn a_new_name_for_what_the_main_checkout_has_leads_there_and_is_reported() {
        let old = "API_PORT=4000\nDB_URL=postgres://localhost/shop\nDOCS_URL=https://docs.example.net\n";
        // One of them leads to another machine there.
        let own = "SERVER_PORT=4000\nMAIN_URL=postgres://localhost/shop\nDOCS_URL=http://localhost:4000/docs\n";
        let plan = plan_for_branch(&[(".env", old)], &[(".env", own)]);
        let [note] = &plan.notes[..] else { panic!("{:?}", plan.notes) };
        assert!(note.contains("of the main checkout (DOCS_URL, MAIN_URL, SERVER_PORT): "), "{note}");
        // What the configuration sets is known.
        let env = [("SERVER_PORT".to_owned(), "4000".to_owned())].into();
        let config = Config { env, ..Config::default() };
        let plan = plan_all(&[(".env", old)], &|_| None, &|_| false, &Plan::default(), &[(".env", own)], &[], &config);
        assert_eq!(plan.variables["SERVER_PORT"], "20010");
        assert!(plan.notes[0].contains("of the main checkout (DOCS_URL, MAIN_URL): "), "{:?}", plan.notes);
    }

    #[test]
    fn a_new_variable_of_a_branch_may_refer_to_those_that_the_main_checkout_has() {
        let old = "DB_TYPE=pg\nDB_HOST=localhost\nDB_NAME=shop\n";
        let plan = |new: &str| plan_for_branch(&[(".env", old)], &[(".env", &format!("{old}{new}"))]);
        let composed = plan("DB_URL=postgres://localhost/${DB_NAME}\n");
        assert_eq!(composed.tracked, [(".env".into(), ["DB_NAME".into()].into())].into());
        assert_eq!((copied(&composed), composed.notes.len()), (vec!["shop"], 1), "{:?}", composed.notes);
        // A new one stays new behind such a reference.
        let hidden = plan("NAME=search\nBASE=postgres://localhost/${NAME}\nSEARCH_URL=${BASE}\n");
        assert_eq!(copied(&hidden), ["shop"]);
        assert!(hidden.notes[0].contains("the same BASE, SEARCH_URL: "), "{:?}", hidden.notes);
    }

    #[test]
    fn a_variable_does_not_hide_different_values_in_other_files() {
        let tracked =
            [(".env", "DB_URL=postgres://localhost/dev\n"), (".env.test", "DB_URL=postgres://localhost/test\n")];
        let plan = plan_for(&tracked, &[], &Config::default());
        // Whoever loads them has to know that they lead to the main checkout.
        assert_eq!(plan.tracked, [".env", ".env.test"].map(|path| (path.into(), BTreeSet::new())).into());
        let [note] = &plan.notes[..] else { panic!("{:?}", plan.notes) };
        let expected =
            "programs that read .env, .env.test use the port or the database of the main checkout (DB_URL): ";
        assert!(note.starts_with(expected) && note.ends_with(", set them in [env] of agentree.toml"), "{note}");
    }

    #[test]
    fn the_configuration_can_set_a_variable_that_files_set_differently() {
        let tracked =
            [(".env", "API_URL=http://localhost:3000/a\n"), (".env.test", "API_URL=http://localhost:3000/b\n")];
        let env = [("API_URL".to_owned(), "http://localhost:3000/c".to_owned())].into();
        let config = Config { env, ports: [("api".to_owned(), 3000)].into(), ..Config::default() };
        let plan = plan_for(&tracked, &[], &config);
        assert_eq!(plan.variables["API_URL"], "http://localhost:20010/c");
        assert!(plan.notes[0].starts_with("git does not ignore .env, .env.test"), "{:?}", plan.notes);
    }

    #[test]
    fn a_variable_does_not_refer_to_others_that_are_unknown() {
        let env = "PASSWORD=pw\nPORT=3000\nA=postgres://me:${PASSWORD}@localhost/dev\nB=http://localhost:3000/${V}\n";
        let plan = plan_for(&[(".env", env)], &[], &Config::default());
        assert_eq!(plan.tracked[Path::new(".env")], ["A", "PORT"].map(String::from).into());
        assert!(plan.notes[0].contains("of the main checkout (B): "), "{:?}", plan.notes);
    }

    #[test]
    fn two_servers_with_the_same_default_port_get_different_ports() {
        let next = r#"{"scripts": {"dev": "next dev"}}"#;
        let plan = plan_for(&[("apps/a/package.json", next), ("apps/b/package.json", next)], &[], &Config::default());
        assert_eq!(plan.start.iter().map(|start| start.port).collect::<Vec<_>>(), [20_010, 20_011]);
    }

    #[test]
    fn different_port_variables_are_not_exported() {
        let files = [("web/.env", "PORT=3000\n"), ("api/.env", "PORT=4000\n")];
        let plan = plan_for(&[("a", "")], &files, &Config::default());
        assert_eq!((text(&plan, "web/.env"), text(&plan, "api/.env")), ("PORT=20010\n", "PORT=20011\n"));
        assert!(!plan.variables.contains_key("PORT"));
    }

    #[test]
    fn a_compose_project_gets_a_name_of_its_own() {
        let compose = ("compose.yaml", "name: shop\nservices:\n");
        let plan = plan_for(&[compose], &[(".env", "A=1\n")], &Config::default());
        let env = dotenv::variables(text(&plan, ".env"));
        assert_eq!((&*env["A"], &*env["COMPOSE_PROJECT_NAME"]), ("1", "shop-1-1f3a"));
        assert_eq!(plan.compose, [env["COMPOSE_PROJECT_NAME"].clone()]);
    }

    #[test]
    fn a_directory_with_compose_files_gets_an_environment_file_beside_them() {
        // Nobody can start the second project without naming one of its files, and Compose reads `.env` there as well.
        let files = [("infra/compose.yaml", ""), ("dev/compose.a.yaml", ""), ("dev/compose.b.yaml", "")];
        // These are for other programs.
        let others = [
            (".github/workflows/docker-compose.yml", "name: Images\njobs:\n  build:\n"),
            ("config/detekt/detekt-compose.yml", "TwitterCompose:\n  Modifier:\n"),
            ("tasks/compose.yml", "- name: Start\n  services: up\n"),
        ];
        let plan = plan_for(&[files, others].concat(), &[], &Config::default());
        assert_eq!(text(&plan, "infra/.env"), "COMPOSE_PROJECT_NAME=shop-1-1f3a-infra\n");
        assert_eq!(text(&plan, "dev/.env"), "COMPOSE_PROJECT_NAME=shop-1-1f3a-dev\n");
        assert_eq!(plan.compose, ["shop-1-1f3a-dev", "shop-1-1f3a-infra"]);
        assert!(plan.private_files.is_empty(), "{plan:?}");
    }

    #[test]
    fn a_project_with_a_name_in_its_file_keeps_ours_whatever_options_people_use() {
        let answer = || Some(Ok(Model::default()));
        let files = [("compose.yaml", "name: shop\nservices:\n"), ("infra/compose.yaml", "")];
        let plan = plan_for_compose(answer(), &files);
        for (path, name) in
            [("compose.override.yml", "shop-1-1f3a"), ("infra/compose.override.yml", "shop-1-1f3a-infra")]
        {
            assert!(text(&plan, path).contains(&format!("\"name\": \"{name}\"")), "{}", text(&plan, path));
        }
        // Here the directory gives another name to each checkout.
        let answer = |_: &Project| Some(Ok(Model::default()));
        let files = [("compose.yaml", "")];
        let plan = plan_with(&answer, &Plan::default(), &files, &[(".env", "")], &Config::default());
        assert!(plan.files.keys().eq([Path::new(".env")]), "{:?}", plan.files);
    }

    #[test]
    fn a_new_environment_file_names_a_project_only_if_our_compose_file_is_not_enough() {
        let has_env = |tracked: &[(&str, &str)]| {
            let plan = plan_for_compose(Some(usual_answer()), tracked);
            assert!(plan.files[Path::new("compose.override.yml")].contains("shop-1-1f3a"));
            plan.files.contains_key(Path::new(".env"))
        };
        assert!(!has_env(&[("compose.yaml", "")]));
        // Whoever names this file would mean the project of the main checkout.
        let named = ("compose.yaml", "name: shop\nservices:\n");
        assert!(has_env(&[named]));
        assert!(has_env(&[("compose.yaml", ""), ("compose.dev.yaml", "")]));
        // With one from us, a script would not copy this one any more.
        assert!(!has_env(&[named, (".env.example", "A=1\n")]));
    }

    #[test]
    fn a_compose_project_gets_ports_and_names_of_its_own() {
        let files = [("compose.yaml", ""), ("package.json", r#"{"scripts": {"dev": "next dev"}}"#)];
        let plan = plan_for(&files, &[], &Config::default());
        let own = text(&plan, "compose.override.yml");
        // The web server has the same port, whether it runs in a container or not.
        for part in ["\"20011:5432/tcp\"", "\"20010:80/tcp\"", "\"name\": \"shop-1-1f3a_inner\""] {
            assert!(own.contains(part), "{part} is missing in {own}");
        }
        // Compose finds the file by itself, and programs may have to do with other projects as well.
        assert!(plan.notes.is_empty() && !plan.variables.keys().any(|name| name.starts_with("COMPOSE")), "{plan:?}");
    }

    #[test]
    fn a_project_with_an_override_file_of_its_own_is_led_to_ours_by_its_environment_file() {
        let files = [("compose.yaml", ""), ("compose.override.yaml", "")];
        let plan = plan_for_compose(with_volume(), &files);
        let (own, _) = plan.private_files.first_key_value().unwrap();
        let files = dotenv::variables(text(&plan, ".env")).remove(compose::FILES).unwrap();
        assert!(files.starts_with("compose.yaml") && files.ends_with(own.to_str().unwrap()), "{files}");
        // A variable would also lead there from the directories of other projects.
        assert!(!plan.variables.keys().any(|name| name.starts_with("COMPOSE")), "{:?}", plan.variables);
        // It is all that is left for a shell that keeps Compose from reading the file, wherever it is.
        let (name, files) = (&plan.compose_variables[compose::NAME], &plan.compose_variables[compose::FILES]);
        let first = std::env::split_paths(files).next().unwrap();
        assert!(first.is_absolute() && first.ends_with("compose.yaml"), "{files}");
        assert!(name == "shop-1-1f3a" && files.ends_with(own.to_str().unwrap()), "{name} {files}");
        let [note] = &plan.notes[..] else { panic!("{:?}", plan.notes) };
        assert!(note.starts_with(&format!("{WITHOUT_OPTIONS}docker compose down -v deletes the main ")), "{note}");
    }

    /// The answer of Compose about a volume with a fixed name.
    fn with_volume() -> Option<compose::Answer> {
        Some(Ok(serde_json::from_str(r#"{"volumes": {"data": {"name": "shop-data"}}}"#).unwrap()))
    }

    const WITHOUT_OPTIONS: &str = "Compose: without -f, docker compose in the top directory uses this checkout's own \
                                   volumes and ports; with -f or elsewhere, ";

    #[test]
    fn whoever_could_delete_a_volume_of_the_main_checkout_learns_how_every_checkout_gets_its_own() {
        let notes = |files: &[(&str, &str)]| plan_for_compose(with_volume(), files).notes;
        let volumes = "volumes:\n  data:\n    name: shop-data\n";
        let named = format!("name: shop\n{volumes}");
        let danger = " down -v deletes the main checkout's data in the volume shop-data as soon as the containers there \
                      are gone; with name: ${COMPOSE_PROJECT_NAME}-data in ";
        let own = ", every checkout has a volume of its own";
        // The name of the main project does not lead to that of its volume.
        let copy = "; that gives the main checkout a new volume, too, so its data has to be copied first";
        let warning = format!("Compose: docker compose -f compose.yaml{danger}that file{own}");
        assert_eq!(notes(&[("compose.yaml", &named)]), [&*warning]);
        assert_eq!(notes(&[("compose.yaml", volumes)]), [format!("{warning}{copy}")]);
        // People do not name the file with the volume.
        let included = [("compose.yaml", "name: shop\ninclude: [db/data.yaml]\n"), ("db/data.yaml", volumes)];
        assert_eq!(notes(&included), [warning.replace("that file", "db/data.yaml")]);
        // Here, they have to name a file in the main checkout, but not in this one.
        let alone = notes(&[("docker-compose.dev.yml", volumes)]);
        assert_eq!(alone, [format!("{WITHOUT_OPTIONS}docker compose{danger}docker-compose.dev.yml{own}{copy}")]);
        // Its own name leads to that of its volume, not the name of the one beside it.
        let files = [("compose.yaml", "name: all\nservices:\n"), ("compose.dev.yaml", &*named)];
        let answer = |project: &Project| {
            if project.is_usual { Some(Ok(Model::default())) } else { with_volume() }
        };
        let separate = "; without --project-name shop-1-1f3a-shop, it is one project with compose.yaml here, but not in \
                        the main checkout";
        assert_eq!(
            plan_with(&answer, &Plan::default(), &files, &[], &Config::default()).notes,
            [warning.replace("compose.yaml", "compose.dev.yaml") + separate]
        );
    }

    #[test]
    fn no_command_means_a_project_of_the_main_checkout_without_a_word() {
        let notes = |files: &[(&str, &str)]| plan_for_compose(Some(Ok(Model::default())), files).notes;
        // Here, our name can only be in our file, or nowhere.
        let env = ("dev/.env", "A=1\n");
        let danger = "down -v deletes the main checkout's data";
        assert_eq!(
            notes(&[("dev/compose.yaml", ""), env]),
            [format!(
                "Compose: docker compose -f dev/compose.yaml {danger} unless you add --project-name shop-1-1f3a-dev; \
                 without -f, docker compose in dev uses this checkout's own volumes and ports"
            )]
        );
        let files = ["dev/compose.a.yaml", "dev/compose.b.yaml", "dev/compose.c.yaml"].map(|path| (path, ""));
        assert_eq!(
            notes(&[&files[..], &[env]].concat()),
            [format!(
                "Compose: docker compose -f dev/compose.a.yaml and 2 more {danger} unless you add --project-name \
                 shop-1-1f3a-dev"
            )]
        );
        // Here, it can only be among the settings.
        let named = [("compose.yaml", "name: shop\nservices:\n"), ("compose.override.yaml", "")];
        assert_eq!(
            notes(&named),
            [format!(
                "Compose: with --env-file or COMPOSE_ENV_FILES, docker compose {danger} unless you add --project-name \
                 shop-1-1f3a"
            )]
        );
        // One note says that together with what there is to say about our file.
        let both = plan_for_compose(with_volume(), &named).notes;
        let end = format!("COMPOSE_ENV_FILES, docker compose {danger} unless you add --project-name shop-1-1f3a");
        assert!(both.len() == 1 && both[0].starts_with(WITHOUT_OPTIONS) && both[0].ends_with(&end), "{both:?}");
        // Everybody finds these, and the directory gives another name to each checkout.
        assert_eq!(notes(&[("dev/compose.yaml", ""), named[0]]), [""; 0]);
        assert_eq!(notes(&[("compose.yaml", ""), named[1]]), [""; 0]);
    }

    #[test]
    fn nobody_has_to_read_two_notes_about_the_files_of_one_project() {
        let volumes = "volumes:\n  data:\n    name: shop-data\n";
        let empty = || Some(Ok(Model::default()));
        let env = ("dev/.env", "A=1\n");
        let notes = plan_for_compose(empty(), &[("dev/compose.yaml", ""), ("dev/compose.test.yaml", ""), env]).notes;
        let [note] = &notes[..] else { panic!("{notes:?}") };
        assert!(
            note.starts_with("Compose: docker compose -f dev/compose.yaml and dev/compose.test.yaml down "),
            "{note}"
        );
        let files = [("compose.yaml", volumes), ("compose.test.yaml", volumes)];
        let notes = plan_for_compose(with_volume(), &files).notes;
        let [note] = &notes[..] else { panic!("{notes:?}") };
        assert!(
            note.contains(" -f compose.yaml and compose.test.yaml ") && note.contains(" in these files, "),
            "{note}"
        );
        // What the project needs is not where Compose looks for it, and to name another file is no better.
        let container = r#"{"services": {"db": {"container_name": "db"}}}"#;
        let answer = |project: &Project| {
            if project.is_usual { with_volume() } else { Some(Ok(serde_json::from_str(container).unwrap())) }
        };
        let files = [("compose.yaml", volumes), ("compose.override.yaml", ""), ("compose.test.yaml", "")];
        for env in [&[][..], &[(".env.example", "")]] {
            let files = [&files[..], env].concat();
            let notes = plan_with(&answer, &Plan::default(), &files, &[], &Config::default()).notes;
            assert!(notes.len() == 1 && notes[0].contains("docker compose down -v deletes"), "{notes:?}");
        }
    }

    #[test]
    fn whoever_reads_only_one_note_learns_how_data_can_be_lost() {
        let container = r#"{"services": {"db": {"container_name": "db"}}}"#;
        let answer = |project: &Project| {
            let has_data = project.word_for(&project.files[0]) == "compose.test.yaml";
            if has_data { with_volume() } else { Some(Ok(serde_json::from_str(container).unwrap())) }
        };
        let files = [("compose.yaml", ""), ("compose.dev.yaml", ""), ("compose.test.yaml", "")];
        let notes = plan_with(&answer, &Plan::default(), &files, &[], &Config::default()).notes;
        assert!(notes.len() == 2 && notes[0].contains(" -f compose.test.yaml down -v deletes "), "{notes:?}");
    }

    #[test]
    fn projects_that_are_separate_in_the_main_checkout_do_not_become_one_without_a_word() {
        let notes = |files: &[(&str, &str)]| plan_for_compose(Some(Ok(Model::default())), files).notes;
        let test = ("compose.test.yaml", "name: shop-test\nservices:\n");
        let expected = "Compose: docker compose -f compose.test.yaml is one project with compose.yaml here, but not in the \
                        main checkout; add --project-name shop-1-1f3a-shop-test";
        assert_eq!(notes(&[("compose.yaml", ""), test]), [expected]);
        assert_eq!(notes(&[("compose.yaml", ""), ("compose.dev.yaml", "")]), [""; 0]);
        // The settings are for the first one.
        assert_eq!(notes(&[("compose.a.yaml", ""), test]), [expected.replace("compose.yaml", "compose.a.yaml")]);
        assert_eq!(notes(&[test]).len(), 1);
    }

    #[test]
    fn a_name_of_the_main_checkout_is_nowhere_in_the_settings_of_another() {
        let settings = [
            (".env", "COMPOSE_PROJECT_NAME=shop\n"),
            (".env.docker", "COMPOSE_PROJECT_NAME=shop\nA=1\n"),
            (".env.test", "COMPOSE_PROJECT_NAME=shop-test\n"),
            ("tools/.envrc", "export COMPOSE_PROJECT_NAME=$(id)\n"),
            // Whoever deploys the project means the one on the server.
            (".env.production", "COMPOSE_PROJECT_NAME=shop\n"),
        ];
        // No file has a name by which we know that it is for Compose.
        let plan = plan_for(&[("local.yml", "")], &settings, &Config::default());
        let own = "COMPOSE_PROJECT_NAME=shop-1-1f3a";
        assert_eq!(text(&plan, ".env"), format!("{own}\n"));
        assert_eq!(text(&plan, ".env.docker"), format!("{own}\nA=1\n"));
        assert_eq!(text(&plan, ".env.test"), format!("{own}-shop-test\n"));
        assert_eq!(text(&plan, "tools/.envrc"), format!("{}export {own}-id\n", settings[3].1));
        assert_eq!(text(&plan, ".env.production"), settings[4].1);
        assert_eq!(plan.compose, ["shop-1-1f3a", "shop-1-1f3a-shop-test", "shop-1-1f3a-id"]);
    }

    #[test]
    fn the_only_project_is_found_with_the_settings_at_the_top_as_well() {
        let top = |files: &[(&str, &str)]| {
            let plan = plan_for(files, &[(".env", "A=1\n")], &Config::default());
            dotenv::variables(text(&plan, ".env")).remove(compose::NAME)
        };
        assert_eq!(top(&[("docker/compose.yaml", "")]).as_deref(), Some("shop-1-1f3a-docker"));
        // There, they can be for each of these.
        assert_eq!(top(&[("docker/compose.yaml", ""), ("infra/compose.yaml", "")]), None);
    }

    #[test]
    fn a_project_with_only_one_file_is_separate_if_nobody_names_it() {
        let plan = plan_for(&[("docker-compose.dev.yml", "")], &[], &Config::default());
        let env = dotenv::variables(text(&plan, ".env"));
        let (own, _) = plan.private_files.first_key_value().unwrap();
        let first = if cfg!(windows) { "docker-compose.dev.yml;" } else { "docker-compose.dev.yml:" };
        let files = &env[compose::FILES];
        assert!(files.starts_with(first) && files.ends_with(own.to_str().unwrap()), "{files}");
        let ports = "its ports and container names are those of the main checkout";
        assert_eq!((&*env[compose::NAME], plan.notes), ("shop-1-1f3a", vec![format!("{WITHOUT_OPTIONS}{ports}")]));
    }

    #[test]
    fn files_that_somebody_has_to_name_are_reported_together_if_they_lead_to_the_main_checkout() {
        let files = [
            ("compose.yaml", "include: [compose.db.yaml]"),
            ("compose.db.yaml", ""),
            ("compose.dev.yaml", ""),
            ("compose.free.yaml", ""),
            ("compose.prod.yaml", ""),
            ("compose.unknown.yaml", ""),
        ];
        let answer = |project: &Project| {
            let name = file_name(&project.files[0]);
            assert!(
                ["compose.yaml", "compose.dev.yaml", "compose.free.yaml", "compose.unknown.yaml"].contains(&&*name)
            );
            let container = r#"{"services": {"mail": {"container_name": "mail"}}}"#;
            Some(match &*name {
                "compose.dev.yaml" => Ok(serde_json::from_str(container).unwrap()),
                "compose.unknown.yaml" => Err("x".into()),
                _ => Ok(Model::default()),
            })
        };
        let plan = plan_with(&answer, &Plan::default(), &files, &[], &Config::default());
        assert_eq!(
            plan.notes,
            [
                "Compose: docker compose -f compose.dev.yaml and compose.unknown.yaml can mean ports, names or data of the \
              main checkout"
            ]
        );
        assert!(plan.files.keys().eq([Path::new(".env")]) && plan.private_files.is_empty(), "{plan:?}");
    }

    #[test]
    fn ports_of_images_stay_but_those_of_programs_that_the_project_builds_do_not() {
        let env = "AUTH_PORT=8080\nAUTH_URL=http://localhost:8080\nAPI_PORT=4000\nWEB_URL=http://localhost:3000\n\
                   TOOLS_URL=http://localhost:9000\nELASTICSEARCH_URL=http://localhost:9200\n";
        let service = |rest: &str, port: u16| {
            let ports = format!(r#""ports": [{{"target": {port}, "published": "{port}"}}]"#);
            format!(r#"{{"services": {{"a": {{{rest}, {ports}}}}}}}"#)
        };
        let answer = |project: &Project| {
            Some(Ok(serde_json::from_str(&match &*file_name(&project.files[0]) {
                "compose.yaml" => service(r#""is_own": true"#, 3000),
                // The same program as in the other file, but as an image.
                "compose.ci.yaml" => service(r#""image": "shop""#, 3000),
                // Whoever names this file gets the port that is written there.
                "compose.tools.yaml" => service(r#""is_own": true"#, 9000),
                // It is built, too, but every checkout uses the server of the main one.
                "search.compose.yaml" => service(r#""is_own": true"#, 9200),
                _ => service(r#""image": "keycloak""#, 8080),
            })
            .unwrap()))
        };
        let others = ["compose.ci.yaml", "compose.dev.yaml", "compose.tools.yaml", "search/search.compose.yaml"];
        let files: Vec<_> = others.into_iter().chain(["compose.yaml"]).map(|path| (path, "")).collect();
        let plan = plan_with(&answer, &Plan::default(), &files, &[(".env", env)], &Config::default());
        let expected = env.replace("4000", "20010").replace("3000", "20011");
        assert!(text(&plan, ".env").starts_with(&expected), "{}", text(&plan, ".env"));
    }

    #[test]
    fn projects_of_one_repository_still_share_what_they_share_in_the_main_checkout() {
        let answer = |project: &Project| {
            let networks = match &*project.word_for(&project.files[0]) {
                "compose.yaml" => {
                    r#"{"db": {"name": "infra_default", "external": true}, "proxy": {"name": "proxy", "external": true}}"#
                }
                // Whoever names this file gets the network that is written there.
                "compose.proxy.yaml" => r#"{"proxy": {"name": "proxy"}}"#,
                _ => r#"{"default": {"name": "agentree-project_default"}}"#,
            };
            Some(Ok(serde_json::from_str(&format!(r#"{{"networks": {networks}}}"#)).unwrap()))
        };
        let files = [("compose.yaml", ""), ("compose.proxy.yaml", ""), ("infra/compose.yaml", "")];
        let plan = plan_with(&answer, &Plan::default(), &files, &[], &Config::default());
        let own = text(&plan, "compose.override.yml");
        assert!(own.contains("\"name\": \"shop-1-1f3a-infra_default\"") && !own.contains("proxy"), "{own}");
    }

    #[test]
    fn whoever_publishes_too_many_ports_learns_that_docker_chooses_some() {
        let ports: Vec<_> = (3001..=3012).map(|port| format!(r#"{{"target": 1, "published": "{port}"}}"#)).collect();
        let answer = format!(r#"{{"services": {{"web": {{"is_own": true, "ports": [{}]}}}}}}"#, ports.join(", "));
        let answer = |_: &Project| Some(Ok(serde_json::from_str(&answer).unwrap()));
        let settings = [(".env", "API_PORT=4000\n")];
        let plan = plan_with(&answer, &Plan::default(), &[("compose.yaml", "")], &settings, &Config::default());
        // Nobody else can choose a port for a server outside of a container.
        assert!(text(&plan, ".env").starts_with("API_PORT=20010\n"), "{}", text(&plan, ".env"));
        assert_eq!(
            plan.notes,
            [
                "Compose: the project uses more than 10 ports; Docker chooses those for 3010 and others, and docker compose \
              ps shows them"
            ]
        );
    }

    #[test]
    fn whoever_has_to_name_a_file_in_the_main_checkout_learns_that_ours_is_found_only_without_it() {
        let answer = r#"{"services": {"db": {"ports": [{"target": 1, "published": "1"}]}}}"#;
        let notes = |files: &[_]| plan_for_compose(Some(Ok(serde_json::from_str(answer).unwrap())), files).notes;
        assert_eq!(notes(&[("docker-compose.dev.yml", "")]).len(), 1);
        // Here, nobody names files, and the message about a port that is taken says enough.
        assert_eq!(notes(&[("compose.yaml", ""), ("compose.override.yaml", "")]), [""; 0]);
    }

    #[test]
    fn files_that_the_project_has_chosen_stay_as_it_names_them() {
        let env = "COMPOSE_PATH_SEPARATOR=;\nCOMPOSE_FILE=infra/a.yaml;infra/b.yaml\n";
        let plan = plan_for(&[("infra/a.yaml", ""), ("infra/b.yaml", "")], &[(".env", env)], &Config::default());
        let files = &dotenv::variables(text(&plan, ".env"))[compose::FILES];
        assert!(files.starts_with("infra/a.yaml;infra/b.yaml;") && files.ends_with("agentree-compose.yaml"), "{files}");
        // In other directories, Compose finds nothing, as in the main checkout.
        assert!(plan.compose[0] == "shop-1-1f3a-infra" && plan.notes.is_empty(), "{plan:?}");
        // It does not read the second file.
        let tracked = [("infra/a.yaml", ""), ("infra/b.yaml", ""), (".env", env)];
        let plan = plan_for(&tracked, &[(".env.local", env)], &Config::default());
        assert!(plan.variables[compose::FILES].ends_with("agentree-compose.yaml"), "{plan:?}");
    }

    #[test]
    fn files_that_the_project_has_chosen_for_direnv_are_known_and_get_ours_beside_them() {
        let settings = "export COMPOSE_FILE=infra/a.yaml\n";
        let ours = plan_for(&[("infra/a.yaml", "")], &[(".envrc", settings)], &Config::default());
        let files = |path| dotenv::variables(text(&ours, path))[compose::FILES].clone();
        assert!(files(".envrc").starts_with("infra/a.yaml") && files(".envrc").ends_with("agentree-compose.yaml"));
        assert!(text(&ours, ".envrc").starts_with(settings) && files(".env") == files(".envrc"), "{:?}", ours.files);
        let tracked = plan_for(&[("infra/a.yaml", ""), (".envrc", settings)], &[], &Config::default());
        assert!(tracked.tracked.contains_key(Path::new(DIRENV)), "{:?}", tracked.notes);
        assert!(tracked.variables[compose::FILES].ends_with("agentree-compose.yaml"), "{:?}", tracked.variables);
    }

    #[test]
    fn projects_that_compose_cannot_read_are_reported_together() {
        let files = [("a/compose.yaml", ""), ("b/compose.yaml", ""), ("c/compose.yaml", "")];
        let plan = plan_for_compose(Some(Err("yaml: line 1: did not find expected key".into())), &files);
        let [note] = &plan.notes[..] else { panic!("{:?}", plan.notes) };
        assert!(
            note.starts_with("Compose: docker compose --profile \"*\" config failed in a and 2 more, so"),
            "{note}"
        );
        assert!(note.ends_with("The reason: yaml: line 1: did not find expected key"), "{note}");
    }

    #[test]
    fn a_database_server_in_a_container_is_not_needed_twice() {
        let env = "DATABASE_URL=postgres://localhost/shop\n";
        let plan = plan_for(&[("compose.yaml", "")], &[(".env", env)], &Config::default());
        let note = plan.notes.iter().find(|note| note.starts_with("Compose: do not start db here")).unwrap();
        // Containers of the checkout can need it nevertheless.
        assert!(note.contains("below [ports]: db = 5432"), "{note}");
        assert!(text(&plan, ".env").starts_with("DATABASE_URL=postgres://localhost/shop_20010\n"));
    }

    #[test]
    fn a_port_of_a_program_of_others_stays_unless_it_is_configured() {
        let env = "WEB_PORT=3000\nWEB_URL=http://localhost:3000\n";
        let changed = |config: &Config| {
            let plan = plan_for(&[("compose.yaml", "")], &[(".env", env)], config);
            !text(&plan, ".env").starts_with(env)
        };
        let configured = Config { ports: BTreeMap::from([("web".to_owned(), 3000)]), ..Config::default() };
        assert_eq!([changed(&Config::default()), changed(&configured)], [false, true]);
        let plan = plan_beside("web", (8089, 80), "WEB_PORT=8089\n");
        assert!(
            plan.notes[0].starts_with("WEB_PORT points to localhost:8089, which all checkouts"),
            "{:?}",
            plan.notes
        );
        // This name is not for a program of others.
        let plan = plan_beside("web", (8089, 80), "PORT=8089\n");
        assert!(text(&plan, ".env").starts_with("PORT=20010\n") && plan.notes.is_empty(), "{:?}", plan.notes);
    }

    /// Plans for a project with one server from an image that publishes a port.
    fn plan_beside(service: &str, ports: (u16, u16), env: &str) -> Plan {
        let ports = format!(r#"[{{"target": {}, "published": "{}"}}]"#, ports.1, ports.0);
        let server = format!(r#"{{"image": "a", "container_name": "shop-{service}", "ports": {ports}}}"#);
        let answer: Model = serde_json::from_str(&format!(r#"{{"services": {{"{service}": {server}}}}}"#)).unwrap();
        let ignored = [(".env", env)];
        plan_with(
            &|_| Some(Ok(answer.clone())),
            &Plan::default(),
            &[("compose.yaml", "")],
            &ignored,
            &Config::default(),
        )
    }

    #[test]
    fn a_server_that_containers_use_by_its_name_belongs_to_the_checkout() {
        let login = "POSTGRES_USER=me\nPOSTGRES_PASSWORD=pw\nPOSTGRES_DB=shop\n";
        let among_containers = "DATABASE_URL=postgres://me:pw@db:5432/shop\n";
        let sail = "DB_CONNECTION=mysql\nDB_HOST=mysql\nDB_PORT=3306\nDB_DATABASE=shop\n";
        for (service, inside, env) in [
            ("db", 5432, format!("{login}POSTGRES_PORT=33412\n{among_containers}")),
            ("db", 5432, format!("DB_PORT=33412\n{}", among_containers.replace("@db", "@shop-db"))),
            ("mysql", 3306, format!("{sail}FORWARD_DB_PORT=33412\n")),
        ] {
            let plan = plan_beside(service, (33412, inside), &env);
            assert!(text(&plan, ".env").starts_with(&env.replace("33412", "20010")), "{}", text(&plan, ".env"));
            assert_eq!((plan.databases.len(), plan.notes.len()), (0, 0), "{:?}", plan.notes);
            assert!(text(&plan, "compose.override.yml").contains(&format!("\"20010:{inside}/tcp\"")));
        }
        // This number can also be the one in the container.
        let env = format!("{login}POSTGRES_PORT=5432\n{among_containers}");
        let plan = plan_beside("db", (5432, 5432), &env);
        assert!(text(&plan, ".env").starts_with(&env) && plan.databases.is_empty(), "{}", text(&plan, ".env"));
        let [note] = &plan.notes[..] else { panic!("{:?}", plan.notes) };
        assert!(note.starts_with("POSTGRES_PORT points to localhost:5432") && note.ends_with(": postgres = 5432"));
        let plan = plan_beside("mysql", (3306, 3306), &format!("{sail}FORWARD_DB_PORT=3306\n"));
        let [note] = &plan.notes[..] else { panic!("{:?}", plan.notes) };
        assert!(note.starts_with("FORWARD_DB_PORT points to localhost:3306"), "{note}");
        // Beside the name of the container, it certainly is.
        let plan = plan_beside("mysql", (3306, 3306), sail);
        assert!(text(&plan, ".env").starts_with(sail) && plan.notes.is_empty(), "{:?}", plan.notes);
        // Programs on this machine use the server of the main checkout.
        let url = "URL=postgres://me:pw@localhost:33412/shop\n";
        for env in [format!("{login}POSTGRES_PORT=33412\n{among_containers}{url}"), format!("DB_PORT=33412\n{url}")] {
            let plan = plan_beside("db", (33412, 5432), &env);
            assert!(copied(&plan) == ["shop"] && text(&plan, ".env").contains("_PORT=33412\n"));
            let [note] = &plan.notes[..] else { panic!("{:?}", plan.notes) };
            assert!(note.starts_with("Compose: do not start db here"), "{note}");
        }
        // Without that, nobody knows who uses it.
        let plan = plan_beside("db", (33412, 5432), "DB_PORT=33412\n");
        assert_eq!(plan.notes, ["all checkouts share the data in a database (DB_PORT)"]);
    }

    #[test]
    fn a_port_that_may_be_our_own_follows_the_others_or_is_reported() {
        let env = "API_PORT=4000\nADMIN_HOST=localhost\nADMIN_PORT=4000\nADMIN_USER=me\nADMIN_PASSWORD=pw\n";
        let plan = plan_for(&[("a", "")], &[(".env", env)], &Config::default());
        assert_eq!((text(&plan, ".env"), plan.notes.len()), (&*env.replace("4000", "20010"), 0));
        let alone = env.replacen("API_PORT=4000\n", "", 1);
        let plan = plan_for(&[("a", "")], &[(".env", &alone)], &Config::default());
        assert_eq!(text(&plan, ".env"), alone);
        assert!(plan.notes.len() == 1 && plan.notes[0].starts_with("ADMIN_PORT points to localhost:4000, which"));
        assert!(plan.notes[0].ends_with("below [ports]: admin = 4000"), "{:?}", plan.notes);
    }

    #[test]
    fn a_port_in_the_address_of_a_database_is_not_our_own() {
        for address in [
            "DATABASE_URL=postgres://me@localhost:6432/shop",
            "DATABASE_URL=postgres://me@localhost:$POOL_PORT/shop",
            "DB_TYPE=pg\nDB_PORT=$POOL_PORT\nDB_NAME=shop",
        ] {
            let env = format!("POOL_PORT=6432\nWEB_PORT=3000\n{address}\n");
            let plan = plan_for(&[("a", "")], &[(".env", &env)], &Config::default());
            assert_eq!(text(&plan, ".env"), env.replace("3000", "20010").replace("shop", "shop_20010"));
        }
    }

    #[test]
    fn a_database_without_an_address_is_not_copied_but_reported() {
        let notes = |env: &str| plan_for(&[("compose.yaml", "")], &[(".env", env)], &Config::default()).notes;
        let note = &notes("POSTGRES_USER=me\nPOSTGRES_DB=shop\n")[0];
        assert!(note.starts_with(".env does not say where the database shop is"), "{note}");
        assert!(note.ends_with("if POSTGRES_HOST and POSTGRES_PORT lead to a Postgres server"), "{note}");
        assert!(notes("PGDATABASE=shop\n")[0].contains("PGHOST and PGPORT"));
        assert!(notes("DB_USER=me\nDB_NAME=shop\n")[0].contains("DB_HOST and DB_PORT"));
        let in_the_cloud = "SNOWFLAKE_ACCOUNT=ab1-c2\nSNOWFLAKE_USER=me\nSNOWFLAKE_DATABASE=shop\n";
        for other in ["USE_DB=true\n", "CACHE_DB=1\n", "DB_NAME=shop.db\n", "MYSQL_DATABASE=shop\n", in_the_cloud] {
            assert_eq!(notes(other), [""; 0], "{other}");
        }
        for with_address in ["DATABASE_URL=postgres://db/shop\n", "DB_TYPE=pg\nDB_HOST=db\nDB_NAME=shop\n"] {
            assert_eq!(notes(&format!("POSTGRES_DB=shop\n{with_address}")), [""; 0]);
        }
        // Programs that know the address of one can look for another one there.
        let url = "DATABASE_URL=postgres://localhost/shop\n";
        for name in ["TEST_DB_NAME", "DATABASE_NAME_TEST", "TEST_PORT=3001\nTEST_DB"] {
            let other = format!("{name}=shop_test\n");
            for files in [vec![(".env", format!("{url}{other}"))], vec![(".env", url.into()), (".env.test", other)]] {
                let files: Vec<_> = files.iter().map(|(path, text)| (*path, text.as_str())).collect();
                let plan = plan_for(&[("a", "")], &files, &Config::default());
                let [note] = &plan.notes[..] else { panic!("{:?}", plan.notes) };
                assert!(note.contains(" does not say where the database shop_test is"), "{note}");
            }
        }
        for other in ["DB_NAME=shop\n", "DB_NAME=shop.db\n", "TEST_DB=true\n", "TEST_DB=1\n", "USE_DB=yes\n"] {
            let plan = plan_for(&[("a", "")], &[(".env", &format!("{url}{other}"))], &Config::default());
            assert_eq!(plan.notes, [""; 0], "{other}");
        }
        // The address of one program says nothing about another one, but the image of a server needs none.
        for (env, is_reported) in
            [("DB_USER=me\nDB_NAME=api\n", true), ("POSTGRES_USER=me\nPOSTGRES_DB=postgres\n", false)]
        {
            let files = [(".env", "DATABASE_URL=postgres://localhost/shop\n"), ("api/.env", env)];
            let plan = plan_for(&[("a", "")], &files, &Config::default());
            let is_there =
                plan.notes.iter().any(|note| note.starts_with("api/.env does not say where the database api is"));
            assert_eq!((is_there, plan.notes.len()), (is_reported, usize::from(is_reported)), "{:?}", plan.notes);
        }
    }

    #[test]
    fn a_database_that_only_containers_can_reach_is_not_reported() {
        let server = r#""db": {"image": "a", "ports": [{"target": 5432, "published": "5432"}]}"#;
        let web = r#""web": {"is_own": true}"#;
        for (services, is_reported) in [(server, true), (&*format!("{server}, {web}"), false), (r#""db": {}"#, false)] {
            // That another file has the programs of the project as well does not mean that people name it.
            let answer = |project: &Project| {
                let services = if project.is_usual { services } else { web };
                Some(Ok(serde_json::from_str(&format!(r#"{{"services": {{{services}}}}}"#)).unwrap()))
            };
            let (files, env) =
                ([("compose.yaml", ""), ("compose.all.yaml", "")], [(".env", "POSTGRES_USER=me\nPOSTGRES_DB=shop\n")]);
            let plan = plan_with(&answer, &Plan::default(), &files, &env, &Config::default());
            assert_eq!(!plan.notes.is_empty(), is_reported, "{services}: {:?}", plan.notes);
        }
    }

    #[test]
    fn a_configured_port_makes_a_service_part_of_the_checkout() {
        let mut config = Config::default();
        config.ports.insert("db".into(), 5432);
        // Beside the name of a container, it is the port there.
        let env = "DATABASE_URL=postgres://localhost:5432/shop\nDB_PORT=5432\n";
        let inside = "API_DB_HOST=db\nAPI_DB_PORT=5432\n";
        let plan = plan_for(&[("compose.yaml", "")], &[(".env", &format!("{env}{inside}"))], &config);
        assert!(text(&plan, ".env").starts_with(&format!("{}{inside}", env.replace("5432", "20010"))));
        assert!(plan.databases.is_empty() && text(&plan, "compose.override.yml").contains("20010:5432"));
    }

    #[test]
    fn a_port_of_the_checkout_itself_stays() {
        let publishes = |port: &str| {
            let ports = format!(r#"[{{"target": 5432, "published": "{port}"}}]"#);
            serde_json::from_str::<Model>(&format!(r#"{{"services": {{"db": {{"ports": {ports}}}}}}}"#)).unwrap()
        };
        let ours = |before: &Plan, port: &str| {
            let files = [("compose.yaml", ""), ("compose.override.yaml", "")];
            plan_with(&|_| Some(Ok(publishes(port))), before, &files, &[], &Config::default())
        };
        let first = ours(&Plan::default(), "5432");
        // Somebody has made a file of the project from ours.
        let second = ours(&first, "20010");
        assert_eq!((&second.ports, &second.private_files), (&first.ports, &first.private_files));
        assert!(first.private_files.values().any(|text| text.contains("\"20010:5432/tcp\"")));
    }

    #[test]
    fn a_tracked_environment_file_with_other_values_is_reported_once() {
        let env = "PORT=3000\nDATABASE_URL=postgres://localhost/shop\n";
        let plan = plan_for(&[(".env", env), (".env.test", "PORT=3000\n")], &[], &Config::default());
        assert!(plan.tracked.keys().eq([".env", ".env.test"].map(Path::new)), "{:?}", plan.tracked);
        assert!(
            plan.notes.len() == 1 && plan.notes[0].starts_with("git does not ignore .env, .env.test, so it stays"),
            "{:?}",
            plan.notes
        );
    }

    #[test]
    fn a_tracked_environment_file_without_values_of_the_main_checkout_is_not_mentioned() {
        let refers = (".env.development", "API_URL=http://localhost:${API_PORT}/v1\n");
        for (tracked, ignored) in [((".env", "TITLE=shop\n"), vec![]), (refers, vec![(".env", "API_PORT=4000\n")])] {
            let plan = plan_for(&[tracked], &ignored, &Config::default());
            assert_eq!((plan.tracked.len(), plan.notes.len()), (0, 0), "{:?}", plan.notes);
        }
    }

    #[test]
    fn the_name_of_a_compose_project_is_also_replaced_for_direnv() {
        let (compose, name) = (("compose.yaml", ""), "export COMPOSE_PROJECT_NAME=\"$(basename \"$PWD\")\"\n");
        let after = "export DB=$COMPOSE_PROJECT_NAME-db-1\n";
        // In the main checkout, direnv gives the same name to this one.
        let another = ("examples/compose.yaml", "");
        let ours = plan_for(&[compose, another], &[(".envrc", &format!("{name}{after}"))], &Config::default());
        let own = format!("{name}export COMPOSE_PROJECT_NAME={}\n{after}", ours.compose[0]);
        assert_eq!(text(&ours, ".envrc"), own);
        let again = plan_after(&ours, &[compose, another], &[(".envrc", &own)], &Config::default());
        assert_eq!(text(&again, ".envrc"), own);
        let tracked = plan_for(&[compose, another, (".envrc", name)], &[], &Config::default());
        assert!(tracked.tracked.contains_key(Path::new(DIRENV)), "{:?}", tracked.notes);
        assert_eq!(tracked.variables["COMPOSE_PROJECT_NAME"], tracked.compose[0]);
    }

    #[test]
    fn a_tracked_environment_file_is_not_changed_for_compose() {
        let tracked = [("compose.yaml", ""), (".env", "A=1\n")];
        let plan = plan_for_compose(Some(Ok(Model::default())), &tracked);
        // Our file has the name of the project.
        let own = text(&plan, "compose.override.yml");
        assert!(plan.files.len() == 1 && own.contains("shop-1-1f3a"), "{:?}", plan.files);
        assert!(!plan.variables.contains_key(compose::NAME) && plan.notes.is_empty(), "{plan:?}");
    }

    #[test]
    fn a_tracked_name_of_the_project_is_reported_with_the_command_that_is_right() {
        let tracked = [("compose.yaml", ""), (".env", "COMPOSE_PROJECT_NAME=shop\n")];
        let plan = plan_for(&tracked, &[], &Config::default());
        let start = "Compose: in the top directory, docker compose down -v deletes the main checkout's data; .env does not \
                     lead to what this checkout has of its own; use instead: docker compose --project-name shop-1-1f3a -f ";
        assert!(plan.notes[0].starts_with(start), "{:?}", plan.notes);
        assert_eq!(plan.notes[0].matches(" -f ").count(), 2, "{:?}", plan.notes);
        // Programs that we start need no options.
        assert_eq!(plan.variables[compose::NAME], "shop-1-1f3a");
        // The name of the directory is another one in each checkout, so there is no danger for data.
        let unnamed = [tracked[0], ("compose.override.yaml", ""), (".env", "A=1\n")];
        let notes = plan_for(&unnamed, &[], &Config::default()).notes;
        assert!(notes[0].starts_with("Compose: .env does not lead to"), "{notes:?}");
        // Without Compose, nobody needs the command.
        assert_eq!(plan_for_compose(None, &tracked).notes, [""; 0]);
    }

    /// The notes about a project with a server on port 3000 and one configuration.
    fn notes_on(path: &str, text: &str, env: &str) -> Vec<String> {
        let tracked = [("web/package.json", NEXT), (path, text)];
        plan_for(&tracked, &[("api/.env", env)], &Config::default()).notes
    }

    #[test]
    fn a_project_whose_name_nobody_can_change_is_reported_although_nothing_else_is_the_same() {
        let files = [("infra/compose.yaml", ""), ("infra/compose.override.yaml", ""), ("infra/.env", "A=1\n")];
        let plan = plan_for_compose(Some(Ok(Model::default())), &files);
        let start =
            "Compose: in infra, docker compose down -v deletes the main checkout's data; infra/.env does not lead to";
        assert!(plan.notes[0].starts_with(start), "{:?}", plan.notes);
    }

    #[test]
    fn a_configuration_that_leads_to_the_main_checkouts_server_is_reported() {
        let proxy = "server: { proxy: { '/api': 'http://localhost:4000' } }";
        for (path, text) in [
            ("web/vite.config.ts", proxy),
            ("e2e/playwright.config.ts", "use: { baseURL: 'http://localhost:4000' }"),
            ("client/package.json", "{\n  \"proxy\": \"http://localhost:4000\"\n}"),
        ] {
            let expected =
                format!("localhost:4000 in {path} is the main checkout's server; this checkout's is localhost:20011");
            assert_eq!(notes_on(path, text, "API_PORT=4000\n"), [expected]);
        }
    }

    #[test]
    fn all_configurations_with_an_address_are_named_in_their_order() {
        let (text, package) = ("proxy: 'http://localhost:4000'", "{\"proxy\": \"http://localhost:4000\"}");
        let proxies = ["web/vite.config.ts", "a/vite.config.ts", "a-b/vite.config.ts"].map(|path| (path, text));
        let tracked = [&proxies[..], &[("a/package.json", package), ("web/package.json", NEXT)]].concat();
        let notes = plan_for(&tracked, &[("api/.env", "API_PORT=4000\n")], &Config::default()).notes;
        let expected = "localhost:4000 in a-b/vite.config.ts, a/vite.config.ts, web/vite.config.ts, a/package.json is";
        assert!(notes.len() == 1 && notes[0].starts_with(expected), "{notes:?}");
    }

    #[test]
    fn an_address_that_does_not_count_is_not_reported() {
        for text in [
            "target: process.env.API_URL || 'http://localhost:4000'",
            "  // The API is at http://localhost:4000",
            "db: 'postgres://localhost:5432/shop'",
        ] {
            let notes = notes_on("web/vite.config.ts", text, "API_PORT=4000\nAPI_URL=http://localhost:4000\n");
            assert_eq!(notes, [""; 0], "{text}");
        }
        let script = "{\n  \"scripts\": { \"open\": \"open http://localhost:4000\" }\n}";
        assert_eq!(notes_on("client/package.json", script, "API_PORT=4000\n"), [""; 0]);
    }

    #[test]
    fn a_configuration_with_the_address_of_an_unknown_server_is_reported() {
        let test = "use: { baseURL: 'http://localhost:3988' }";
        let notes = notes_on("playwright.config.ts", test, "");
        assert!(notes[0].starts_with("playwright.config.ts points to localhost:3988, which all"), "{notes:?}");
        assert!(notes[0].ends_with("below [ports]: server = 3988"), "{notes:?}");
        let once = notes_on("playwright.config.ts", test, "API_URL=http://localhost:3988\n");
        assert!(once.len() == 1 && once[0].starts_with("API_URL points to"), "{once:?}");
    }

    #[test]
    fn every_unknown_server_gets_a_key_of_its_own() {
        let files = [("a/.env", "URL=http://localhost:4000\n"), ("b/.env", "URL=http://localhost:5000\n")];
        let config = ("playwright.config.ts", "use: ['http://localhost:6000', 'http://localhost:7000']");
        let notes = plan_for(&[config], &files, &Config::default()).notes;
        let keys: Vec<&str> =
            notes.iter().filter_map(|note| note.split_once("below [ports]: ")).map(|(_, key)| key).collect();
        assert_eq!(keys, ["url = 4000", "url_5000 = 5000", "server = 6000", "server_7000 = 7000"]);
    }

    #[test]
    fn a_database_in_the_settings_of_a_framework_is_reported_unless_a_variable_names_it() {
        let settings = [("config/database.yml", "development:\n  adapter: postgresql\n  database: shop\n")];
        let notes = |env: &str| plan_for(&settings, &[(".env", env)], &Config::default()).notes;
        assert_eq!(notes(""), ["all checkouts share the data in a database (config/database.yml)"]);
        assert_eq!(notes("DATABASE_URL=postgres://localhost/shop\n"), [""; 0]);
        let production = "development:\n  host: db\nproduction:\n  url: postgres://localhost/shop\n";
        assert_eq!(plan_for(&[("config/database.yml", production)], &[], &Config::default()).notes, [""; 0]);
        // The server can also have a variable.
        let settings = "  host: <%= ENV.fetch(\"DATABASE_HOST\") { \"localhost\" } %>\n  database: shop\n";
        for (host, is_reported) in [("db", false), ("db.example.net", false), ("localhost", true)] {
            let env = format!("DATABASE_HOST={host}\nDATABASE_USER=me\n");
            let plan = plan_for(&[("config/database.yml", settings)], &[(".env", &env)], &Config::default());
            assert_eq!(plan.notes.concat().contains("config/database.yml"), is_reported, "{:?}", plan.notes);
        }
    }

    #[test]
    fn settings_of_frameworks_are_found_whether_git_ignores_them_or_not() {
        let paths = [
            "api/appsettings.Development.json",
            "config/database.yml",
            "config/dev.exs",
            "mise.local.toml",
            "shop/settings/local.py",
            "src/main/resources/application-dev.yml",
        ];
        for path in paths {
            let file = [(path, "x = \"postgres://localhost/shop\"\n")];
            let expected = format!("all checkouts share the data in a database ({path})");
            assert_eq!(plan_for(&file, &[], &Config::default()).notes.concat(), expected);
            assert_eq!(plan_for(&[("a", "")], &file, &Config::default()).notes.concat(), expected);
        }
    }

    #[test]
    fn a_default_in_the_settings_of_a_framework_counts_only_without_its_variable() {
        let settings = [("shop/settings.py", "    'NAME': os.environ.get('DB_NAME', 'shop'),\n")];
        let notes = |env: &str| plan_for(&settings, &[(".env", env)], &Config::default()).notes;
        assert_eq!(notes(""), ["all checkouts share the data in a database (shop/settings.py)"]);
        assert_eq!(notes("DB_NAME=other\n"), [""; 0]);
        let text = "dj_database_url.config(\n    default='postgres://localhost/shop',\n    conn_max_age=600)\n";
        let notes = |env: &str| plan_for(&[("shop/settings.py", text)], &[(".env", env)], &Config::default()).notes;
        assert_eq!(notes(""), ["all checkouts share the data in a database (shop/settings.py)"]);
        assert_eq!(notes("DATABASE_URL=postgres://localhost/other\n"), [""; 0]);
    }

    #[test]
    fn a_database_in_the_settings_of_a_framework_is_reported_although_another_one_is_copied() {
        for (name, env, is_reported) in [
            ("shop", "REPORTS_URL=postgres://localhost/reports\n", true),
            ("shop_test", "DATABASE_URL=postgres://localhost/shop\n", true),
            ("shop-dev", "DATABASE_URL=postgres://localhost/shop-dev\n", false),
        ] {
            let settings = format!("        'NAME': '{name}',\n");
            let plan = plan_for(&[("shop/settings.py", &settings)], &[(".env", env)], &Config::default());
            assert_eq!((plan.databases.len(), plan.notes.len()), (1, usize::from(is_reported)), "{:?}", plan.notes);
        }
        // The name of a copied database can also be that of a scheme or a user.
        let settings = [("config/dev.exs", "  url: \"postgres://postgres:pw@localhost/shop\"\n")];
        let env = [(".env", "DATABASE_URL=postgres://localhost/postgres\n")];
        let expected = ["all checkouts share the data in a database (config/dev.exs)"];
        assert_eq!(plan_for(&settings, &env, &Config::default()).notes, expected);
    }

    #[test]
    fn a_variable_that_rails_prefers_to_its_settings_in_tests_as_well_replaces_them() {
        let settings = "development:\n  database: shop_dev\ntest:\n  database: shop_test\n";
        let is_reported = |gem: &str, env: &str| {
            let tracked = [("api/Gemfile", gem), ("api/config/database.yml", settings)];
            let env = [(env, "DATABASE_URL=postgres://localhost/shop\n")];
            plan_for(&tracked, &env, &Config::default()).notes.concat().contains("(api/config/database.yml)")
        };
        assert!(!is_reported("gem \"dotenv-rails\"\n", "api/.env"));
        // Tests do not read these.
        assert!(is_reported("gem \"dotenv-rails\"\n", "api/.env.development"));
        assert!(is_reported("gem \"dotenv-rails\"\n", "api/.env.local"));
        assert!(is_reported("gem \"rails\"\n", "api/.env"));
        // With direnv, all programs get the variable.
        assert!(!is_reported("gem \"rails\"\n", ".envrc"));
    }

    #[test]
    fn a_service_with_data_is_mentioned_once() {
        let env = "DB_TYPE=pg\nDB_HOST=localhost:5499\nDB_NAME=shop\nREDIS_ADDR=localhost:6399\n";
        let plan = plan_for(&[("a", "")], &[(".env", env), (".env.test", "TITLE=shop\n")], &Config::default());
        assert_eq!(
            (plan.databases.len(), plan.notes),
            (1, vec!["all checkouts share the data in Redis (REDIS_ADDR)".into()])
        );
        let env =
            "A_URL=postgres://me@db.example.net/a\nB_URL=postgres://db.example.net/b\nC_URL=redis://c.example.net\n";
        assert_eq!(
            plan_for(&[("a", "")], &[(".env", env)], &Config::default()).notes,
            [
                "all checkouts share the data in Postgres on db.example.net (A_URL, B_URL)",
                "all checkouts share the data in Redis on c.example.net (C_URL)"
            ]
        );
    }

    #[test]
    fn a_redis_database_is_our_own_only_if_its_number_can_be_replaced() {
        for (env, new, shared) in [
            ("R=redis://localhost\nQUEUE=${R}/1\n", "R=redis://localhost\nQUEUE=${R}/4\n", "R"),
            ("N=1\nR=redis://localhost/$N\n", "N=1\nR=redis://localhost/$N\n", "R"),
            ("N=4\nR=redis://localhost/${N}\n", "N=4\nR=redis://localhost/${N}\n", "R"),
        ] {
            let plan = plan_for(&[("a", "")], &[(".env", env)], &Config::default());
            assert_eq!((text(&plan, ".env"), plan.changes.redis.is_empty()), (new, env == new));
            assert_eq!(plan.notes, [format!("all checkouts share the data in Redis ({shared})")]);
        }
    }

    #[test]
    fn the_host_of_a_service_with_data_is_shared_unless_it_is_only_a_part_of_a_new_address() {
        let notes = |env: &str| plan_for(&[("a", "")], &[(".env", env)], &Config::default()).notes;
        let apart = notes("REDIS_HOST=localhost\nREDIS_URL=redis://localhost\n");
        assert_eq!(apart, ["all checkouts share the data in Redis (REDIS_HOST)"]);
        assert_eq!(notes("REDIS_HOST=localhost:6390\nREDIS_URL=redis://$REDIS_HOST\n"), [""; 0]);
        assert_eq!(notes("DB_HOST=localhost\nDATABASE_URL=postgres://me@$DB_HOST/shop\n"), [""; 0]);
    }

    #[test]
    fn a_file_with_data_is_shared_only_outside_of_the_checkout() {
        let outside = tempfile::NamedTempFile::with_suffix(".db").unwrap();
        let shared = |value: &str| {
            let env = format!("DATABASE_URL={value}\n");
            !plan_for(&[("a", "")], &[(".env", &env)], &Config::default()).notes.is_empty()
        };
        let outside = outside.path().to_str().unwrap();
        assert!(shared(&format!("sqlite:///{outside}?mode=ro")));
        assert_eq!(["sqlite:///./shop.db", "file:../shop.db", "/src/shop/shop.db"].map(shared), [false; 3]);
        // This one is beside the checkout.
        let name = file_name(Path::new(outside));
        assert!(shared(&format!("sqlite:///../{name}")));
        let env = format!("DATABASE_URL=file:../../{name}\n");
        let plan = plan_for(&[("a", "")], &[("api/.env", &env)], &Config::default());
        assert!(plan.notes[0].contains("SQLite (DATABASE_URL)"), "{:?}", plan.notes);
    }

    #[test]
    fn a_database_with_several_addresses_is_copied_once() {
        let hosts = ["host.docker.internal", "me@localhost", "me:pw@127.0.0.1", "me:pw@localhost"];
        let texts = hosts.map(|host| format!("DATABASE_URL=postgres://{host}/shop\n"));
        let files = [".env", "a/.env", "b/.env", "c/.env"].into_iter().zip(texts.iter().map(String::as_str));
        let plan = plan_for(&[("a.txt", "")], &files.collect::<Vec<_>>(), &Config::default());
        let [(original, _)] = &plan.databases[..] else { panic!("{:?}", plan.databases) };
        assert_eq!((&*original.host, original.password.as_deref()), ("127.0.0.1", Some("pw")));
        // Without the server, only the address says that it is one of Postgres.
        let env = "A_DB_HOST=localhost\nA_DB_NAME=shop\nB_URL=postgres://localhost/shop\n";
        assert_eq!(copied(&plan_for(&[("a.txt", "")], &[(".env", env)], &Config::default())), ["shop"]);
    }

    #[test]
    fn a_copy_has_the_name_that_variables_make_from_others() {
        let env = "PROJECT=shop\nDB=postgres://localhost/${PROJECT}_dev\nTEST=${DB}_test\nTOO=postgres://localhost/shop_dev_test\n";
        let plan = plan_for(&[("a", "")], &[(".env", env)], &Config::default());
        let copies: Vec<_> = plan.databases.iter().map(|(source, name)| (&*source.database, &**name)).collect();
        assert_eq!(copies, [("shop_dev", "shop_dev_20010"), ("shop_dev_test", "shop_dev_20010_test")]);
        let new = text(&plan, ".env");
        assert_eq!(new, env.replace("_dev\n", "_dev_20010\n").replace("_dev_test", "_dev_20010_test"));
        let again = plan_after(&plan, &[("a", "")], &[(".env", new)], &Config::default());
        assert_eq!((&again.databases, text(&again, ".env")), (&plan.databases, new));
    }

    #[test]
    fn a_copy_has_the_name_that_a_variable_of_its_own_makes_from_another() {
        let env = "DB_TYPE=pg\nDB_HOST=localhost\nDB_NAME=shop\n\
                   TEST_DB_TYPE=pg\nTEST_DB_HOST=localhost\nTEST_DB_NAME=${DB_NAME}_test\n";
        let plan = plan_for(&[("a", "")], &[(".env", env)], &Config::default());
        let copies: Vec<_> = plan.databases.iter().map(|(source, name)| (&*source.database, &**name)).collect();
        assert_eq!(copies, [("shop", "shop_20010"), ("shop_test", "shop_20010_test")]);
        assert_eq!(text(&plan, ".env"), env.replace("=shop\n", "=shop_20010\n"));
    }

    #[test]
    fn the_name_of_a_copy_leaves_room_for_what_settings_add_to_it() {
        let name = "x".repeat(57);
        let env = format!("DB_TYPE=pg\nDB_HOST=localhost\nDB_NAME={name}\nTEST_DB_NAME=${{DB_NAME}}_test\n");
        let plan = plan_on(&|_| true, &[("a", "")], &[(".env", &env)]);
        // Postgres would cut off the rest, and then both could be the same database.
        assert!(plan.databases.len() == 2 && plan.databases.iter().all(|(_, copy)| copy.len() <= 63), "{plan:?}");
    }

    /// The names of the databases that are copied, in order.
    fn copied(plan: &Plan) -> Vec<&str> {
        let mut names: Vec<_> = plan.databases.iter().map(|(original, _)| &*original.database).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn a_file_can_name_another_database_on_the_server_of_the_one_that_it_adds_to() {
        let env = "DB_TYPE=pg\nDB_HOST=localhost\nDB_NAME=shop\nURL=postgres://me@localhost/${DB_NAME}\n";
        for (name, expected) in [(".env.local", "DB_NAME=mine_20010\n"), (".env.test", "DB_NAME=mine_20010\n")] {
            let files = [(".env", env), (name, "DB_NAME=mine\n"), ("api/.env.local", "DB_NAME=other\n")];
            let has_database = |found: &Postgres| found.database == "mine";
            let plan = plan_on(&has_database, &[("a", "")], &files);
            assert_eq!((copied(&plan), text(&plan, name)), (vec!["mine", "shop"], expected));
            assert_eq!(text(&plan, "api/.env.local"), "DB_NAME=other\n");
        }
        // The address can also be in a file for this machine alone, and the name in one for tests or for development.
        for name in [".env.test", ".env.test.local", ".env.development.local"] {
            let files = [(".env.local", env), (name, "DB_NAME=mine\n")];
            assert_eq!(copied(&plan_on(&|_| true, &[("a", "")], &files)), ["mine", "shop"], "{name}");
        }
        let url = [(".env", "DB_NAME=shop\nURL=postgres://localhost/${DB_NAME}\n"), (".env.local", "DB_NAME=mine\n")];
        assert_eq!(copied(&plan_on(&|_| true, &[("a", "")], &url)), ["mine", "shop"]);
        // There is no such database.
        let files = [(".env", env), (".env.test", "DB_NAME=mine\n")];
        let plan = plan_for(&[("a", "")], &files, &Config::default());
        assert_eq!((copied(&plan), text(&plan, ".env.test")), (vec!["shop"], "DB_NAME=mine\n"));
        assert_eq!(plan.notes, [""; 0]);
        // Tests may make it, and must not find the copy of another one in its place.
        for (tracked, ignored) in [(&files[..], &[][..]), (&files[..1], &files[1..])] {
            let plan = plan_for(tracked, ignored, &Config::default());
            assert!(plan.tracked.values().all(BTreeSet::is_empty), "{:?}", plan.tracked);
            let [note] = &plan.notes[..] else { panic!("{:?}", plan.notes) };
            assert!(note.contains("of the main checkout (DB_NAME): "), "{note}");
        }
    }

    #[test]
    fn a_file_for_tests_counts_with_and_without_the_one_for_this_machine() {
        let env = "DB_TYPE=pg\nDB_HOST=localhost\nDB_PORT=5432\nDB_NAME=shop\n";
        let plan = |own, test, has_database: &dyn Fn(&Postgres) -> bool| {
            plan_on(has_database, &[("a", "")], &[(".env", env), (".env.local", own), (".env.test", test)])
        };
        for port in [5432, 5433] {
            let has_database = |found: &Postgres| found.port == port;
            let plan = plan("DB_PORT=5433\n", "DB_NAME=mine\n", &has_database);
            assert_eq!(text(&plan, ".env.test"), "DB_NAME=mine_20010\n");
            assert!(plan.databases.iter().all(|(original, _)| original.database != "mine" || has_database(original)));
            assert_eq!(plan.notes, [""; 0]);
        }
        // If the server does not answer, that is reported later.
        let whole = plan("A=b\n", "DB_URL=postgres://localhost:5434/mine\n", &|_| false);
        assert_eq!(copied(&whole), ["mine", "shop"]);
        // A new name would lead nowhere on the other machine.
        let away = plan("DB_HOST=db.example.net\n", "DB_NAME=mine\n", &|_| true);
        assert_eq!((copied(&away), text(&away, ".env.test")), (vec![], "DB_NAME=mine\n"));
        assert!(
            away.notes.concat().contains("all checkouts share the data in Postgres (.env.test"),
            "{:?}",
            away.notes
        );
    }

    #[test]
    fn a_server_that_runs_only_for_tests_need_not_answer() {
        let env = "DB_TYPE=pg\nDB_HOST=localhost\nDB_PORT=5432\nDB_NAME=shop\n";
        let test = (".env.test", "DB_PORT=5433\n");
        for (tracked, ignored) in [(test, vec![(".env", env)]), (("a", ""), vec![(".env", env), test])] {
            let ports = |has_database: &dyn Fn(&Postgres) -> bool| {
                let plan = plan_on(has_database, &[tracked], &ignored);
                plan.databases.iter().map(|(original, _)| original.port).collect::<Vec<_>>()
            };
            assert_eq!(ports(&|_| false), [5432]);
            assert_eq!(ports(&|_| true), [5432, 5433]);
        }
    }

    #[test]
    fn the_address_of_another_machine_in_a_file_for_that_does_not_prevent_a_copy() {
        let env = "DB_TYPE=pg\nDB_HOST=localhost\nDB_USER=me\nDB_NAME=shop\nURL=postgres://me@localhost/${DB_NAME}\n";
        for there in ["DB_HOST=db.example.net\n", "DB_HOST=${PROD_HOST}\nDB_USER=app\nDB_PASSWORD=pw\n"] {
            let plan = plan_for(&[(".env.production", there)], &[(".env", env)], &Config::default());
            assert_eq!((copied(&plan), plan.notes.len()), (vec!["shop"], 0), "{:?}", plan.notes);
        }
        // On this machine, it needs a copy as well, which has the name that follows from the other one.
        let here = [(".env", env), (".env.production", "URL=postgres://localhost/${DB_NAME}_prod\n")];
        let plan = plan_on(&|_| true, &[("a", "")], &here);
        assert!(plan.databases.iter().any(|(_, copy)| copy == "shop_20010_prod"), "{:?}", plan.databases);
    }

    #[test]
    fn a_password_can_be_in_a_file_for_this_machine_alone() {
        let env = "DB_TYPE=pg\nDB_HOST=localhost\nDB_USER=me\nDB_NAME=shop\n";
        for (tracked, ignored) in [(("a", ""), (".env", env)), ((".env", env), ("a", ""))] {
            let plan = plan_for(&[tracked], &[ignored, (".env.local", "DB_PASSWORD=pw\n")], &Config::default());
            let [(original, _)] = &plan.databases[..] else { panic!("{:?}", plan.databases) };
            assert_eq!((original.password.as_deref(), plan.logins.len()), (Some("pw"), 1));
        }
    }

    #[test]
    fn a_name_without_an_address_belongs_to_the_server_that_a_similar_name_has() {
        for name in ["TEST_DB_NAME", "DB_NAME_TEST", "DB_TEST_NAME", "TEST_DB"] {
            let cache = "CACHE_REDIS_HOST=localhost\n";
            let env = format!("{cache}DB_TYPE=pg\nDB_HOST=localhost\nDB_NAME=shop\n{name}=shop_test\n");
            let plan = plan_on(&|_| true, &[("a", "")], &[(".env", &env)]);
            assert_eq!(copied(&plan), ["shop", "shop_test"], "{name}");
            assert_eq!(text(&plan, ".env"), env.replace("=shop\n", "=shop_20010\n").replace("_test", "_test_20010"));
            let plan = plan_for(&[("a", "")], &[(".env", &env)], &Config::default());
            assert_eq!(plan.notes[0], format!("all checkouts share the data in Postgres ({name})"));
        }
        let env = "DB_TYPE=pg\nDB_HOST=localhost\nDB_USER=me\nDB_NAME=shop\nTEST_DB_USER=you\nTEST_DB_NAME=shop_test\n";
        let plan = plan_on(&|found| found.user == "you", &[("a", "")], &[(".env", env)]);
        assert_eq!(copied(&plan), ["shop", "shop_test"]);
        // The name can also be in a file of its own.
        let (env, own) = ("DB_TYPE=pg\nDB_HOST=localhost\nDB_NAME=shop\n", (".env.test", "TEST_DB_NAME=shop_test\n"));
        let plan = plan_on(&|_| true, &[("a", "")], &[(".env", env), own]);
        assert_eq!((copied(&plan), plan.notes.len()), (vec!["shop", "shop_test"], 0), "{:?}", plan.notes);
        // On another machine, a new name would lead nowhere.
        let (away, here) = (env.replace("localhost", "db.example.net"), "URL=postgres://localhost/shop_test\n");
        let plan = plan_on(&|_| true, &[("a", "")], &[(".env", &away), own, ("api/.env", here)]);
        assert_eq!(text(&plan, own.0), own.1);
    }

    #[test]
    fn a_value_in_a_tracked_file_counts_although_a_file_for_this_machine_repeats_it() {
        let env = "PORT=3000\nDATABASE_URL=postgres://localhost/shop\n";
        let plan = plan_for(&[(".env", env)], &[(".env.local", env)], &Config::default());
        assert_eq!(plan.tracked, [(".env".into(), ["DATABASE_URL", "PORT"].map(String::from).into())].into());
        let [note] = &plan.notes[..] else { panic!("{:?}", plan.notes) };
        assert!(note.starts_with("git does not ignore .env, so it stays as it is"), "{note}");
    }

    #[test]
    fn a_database_in_a_tracked_file_need_not_exist_if_a_file_for_this_machine_names_another() {
        let (usual, own) = (
            (".env", "DB_URL=postgres://app@localhost/app\n"),
            (".env.local", "DB_URL=postgres://me@localhost/shop\n"),
        );
        let plan = plan_on(&|_| false, &[usual], &[own]);
        assert_eq!((copied(&plan), plan.notes.len()), (vec!["shop"], 0), "{:?}", plan.notes);
        let plan = plan_on(&|_| true, &[usual], &[own]);
        assert_eq!(copied(&plan), ["shop"]);
        assert!(plan.notes.concat().contains("of the main checkout (DB_URL): "), "{:?}", plan.notes);
        // What git ignores is for this machine as well, and not every program reads both.
        assert_eq!(copied(&plan_on(&|_| false, &[("a", "")], &[usual, own])), ["app", "shop"]);
    }

    #[test]
    fn a_database_is_copied_only_if_something_in_the_checkout_names_the_copy() {
        let [env, test] = ["shop", "shop_test"].map(|name| format!("DATABASE_URL=postgres://localhost/{name}\n"));
        let (env, test, own) = ((".env", &*env), (".env.test", &*test), (".env.test.local", &*test));
        for (tracked, ignored, copies, unchanged) in [
            (&[("a", "")][..], &[env, test][..], &["shop", "shop_test"][..], None),
            (&[env], &[test], &["shop_test"], Some(".env")),
            (&[test], &[env], &["shop"], Some(".env.test")),
            (&[test], &[env, own], &["shop", "shop_test"], Some(".env.test")),
            (&[env, test], &[own], &["shop_test"], Some(".env, .env.test")),
            (&[env, test], &[], &[], Some(".env, .env.test")),
        ] {
            // It makes no difference whether there is an original.
            for is_there in [false, true] {
                let plan = plan_on(&|_| is_there, tracked, ignored);
                assert_eq!((copied(&plan), plan.changes.databases.len()), (copies.to_vec(), copies.len()));
                assert_eq!(plan.notes.len(), usize::from(unchanged.is_some()), "{:?}", plan.notes);
                let use_of = |files| format!("programs that read {files} use the port or the database of the main");
                assert!(unchanged.is_none_or(|files| plan.notes[0].starts_with(&use_of(files))), "{:?}", plan.notes);
            }
        }
    }

    #[test]
    fn a_copy_that_a_file_names_is_made_although_the_configuration_names_another_database() {
        let env = [("DATABASE_URL".to_owned(), "postgres://localhost/other".to_owned())].into();
        let config = Config { env, ..Config::default() };
        let plan = |ignored: &[(&str, &str)]| plan_for(&[("a", "")], ignored, &config);
        assert_eq!(copied(&plan(&[])), ["other"]);
        assert_eq!(copied(&plan(&[(".env", "DATABASE_URL=postgres://localhost/shop\n")])), ["other", "shop"]);
    }

    #[test]
    fn a_file_for_this_machine_can_replace_a_part_of_an_address() {
        let env =
            "DB_TYPE=pg\nDB_HOST=localhost\nDB_PORT=5432\nDB_NAME=shop\nURL=postgres://localhost:$DB_PORT/${DB_NAME}\n";
        for own in ["DB_PORT=5433\n", "DB_HOST=127.0.0.1\nDB_PORT=5433\nDB_USER=me\nDB_PASSWORD=pw\n"] {
            let plan = plan_for(&[(".env", env)], &[(".env.local", own)], &Config::default());
            assert!(plan.databases.iter().all(|(original, _)| original.port == 5433), "{:?}", plan.databases);
            assert_eq!((copied(&plan), text(&plan, ".env.local")), (vec!["shop"], own));
            assert_eq!(plan.tracked, [(".env".into(), ["DB_NAME".into()].into())].into(), "{:?}", plan.notes);
        }
        let env = env.split("URL").next().unwrap();
        let away = plan_for(&[(".env", env)], &[(".env.local", "DB_HOST=db.example.net\n")], &Config::default());
        assert_eq!(away.notes, ["all checkouts share the data in Postgres on db.example.net (DB_HOST)"]);
        // The address is also that of a database whose variables name none.
        let env = format!("{env}TEST_DB_NAME=shop_test\n");
        let plan = |own| plan_on(&|_| true, &[("a", "")], &[(".env", &env), (".env.local", own)]);
        let originals: Vec<_> = plan("DB_PORT=5433\n").databases.into_iter().map(|(original, _)| original).collect();
        assert!(originals.iter().any(|found| (found.port, &*found.database) == (5433, "shop_test")), "{originals:?}");
        assert_eq!(text(&plan("DB_HOST=db.example.net\n"), ".env"), env);
    }

    #[test]
    fn the_name_of_a_database_on_another_machine_stays_although_there_is_one_of_the_same_name_here() {
        let there = "DB_TYPE=pg\nDB_HOST=db.example.net\n";
        for (env, own) in [(there, "DB_NAME=shop\n"), ("DB_TYPE=pg\nDB_HOST=localhost\nDB_NAME=shop\n", there)] {
            let here = ("api/.env", "DATABASE_URL=postgres://localhost/shop\n");
            let plan = plan_on(&|_| true, &[("a", "")], &[(".env", env), (".env.local", own), here]);
            assert_eq!([text(&plan, ".env"), text(&plan, ".env.local")], [env, own]);
            assert_eq!(copied(&plan), [""; 0]);
            assert!(plan.notes[0].starts_with("all checkouts share the data in Postgres ("), "{:?}", plan.notes);
        }
    }

    #[test]
    fn what_is_wrong_in_one_file_does_not_hide_what_another_one_says() {
        let own = "\u{feff}DATABASE_URL=\"postgres://localhost/shop\"\n";
        for env in ["TITLE=shop\n", "GREETING=\"Hello\n"] {
            let plan = plan_for(&[("a", "")], &[(".env", env), (".env.local", own)], &Config::default());
            assert_eq!(text(&plan, ".env.local"), own.replace("shop", "shop_20010"), "{env}");
        }
    }

    #[test]
    fn a_value_that_only_refers_to_a_new_one_is_not_set_for_programs() {
        let env = "DB_PASSWORD=\nDB_NAME=shop\nDB_URL=postgres://me:${DB_PASSWORD}@localhost/${DB_NAME}\n";
        let plan = |own| plan_on(&|_| true, &[(".env", env)], &[(".env.local", own)]);
        assert_eq!(plan("DB_PASSWORD=pw\n").tracked, [(".env".into(), ["DB_NAME".into()].into())].into());
        // One of the files has another name for programs, so they get none.
        let other = plan("DB_NAME=mine\n");
        assert_eq!(other.tracked, [(".env".into(), BTreeSet::new())].into());
        assert!(other.notes[0].contains("of the main checkout (DB_NAME): "), "{:?}", other.notes);
    }

    #[test]
    fn a_database_is_shared_if_the_settings_would_not_lead_to_its_copy() {
        for (env, shared) in [
            ("APP=shop\nDATABASE_URL=postgres://localhost/$APP\n", "DATABASE_URL"),
            (
                "APP=shop\nDATABASE_URL=postgres://localhost/$APP\nDIRECT_URL=postgres://me@localhost/shop\n",
                "DATABASE_URL, DIRECT_URL",
            ),
            ("DB_NAME=shop\nDATABASE_URL=postgres://${DB_NAME}:pw@localhost/${DB_NAME}\n", "DATABASE_URL"),
            ("DB_TYPE=pg\nDB_HOST=localhost\nDB_NAME=shop\nDB_USER=${DB_NAME}\n", "DB_HOST"),
        ] {
            let plan = plan_for(&[("a", "")], &[(".env", env)], &Config::default());
            assert_eq!((text(&plan, ".env"), plan.databases.len(), plan.logins.len()), (env, 0, 0));
            assert_eq!(plan.notes, [format!("all checkouts share the data in Postgres ({shared})")]);
        }
    }

    #[test]
    fn databases_from_the_configuration_are_renamed() {
        let mut config = Config::default();
        let (create, drop) = (String::new(), String::new());
        config.database.push(crate::config::Database { name: "shop".into(), create, drop });
        let plan = plan_for(&[("a", "")], &[(".env", "MONGO_URL=mongodb://localhost:27017/shop?x=1\n")], &config);
        assert_eq!(text(&plan, ".env"), "MONGO_URL=mongodb://localhost:27017/shop_20010?x=1\n");
        let plan = plan_for(&[("a", "")], &[(".env", "DB_USER=me\nDB_NAME=shop\n")], &config);
        assert_eq!((text(&plan, ".env"), plan.notes.concat()), ("DB_USER=me\nDB_NAME=shop_20010\n", String::new()));
    }

    #[test]
    fn configured_ports_have_variables_of_their_own() {
        let mut config = Config::default();
        config.ports.insert("api".into(), 8000);
        let plan = plan_for(&[("a", "")], &[(".env", "API_URL=http://localhost:8000\n")], &config);
        assert_eq!(
            (text(&plan, ".env"), &*plan.variables["AGENTREE_PORT_API"]),
            ("API_URL=http://localhost:20010\n", "20010")
        );
    }

    /// Settings of a project with several servers, a database and containers.
    const SETTINGS: &str = "PORT=3000\nAPI_PORT=3001\nAPI_URL=http://localhost:3001/v1\n\
                            DATABASE_URL=postgres://localhost:5432/shop\nNAME=x\n";

    /// What the checkout has in its settings after `plan`.
    fn settings(plan: &Plan) -> Vec<(&str, &str)> {
        plan.files.iter().map(|(path, text)| (path.to_str().unwrap(), text.as_str())).collect()
    }

    #[test]
    fn planning_again_changes_nothing() {
        let (tracked, config) = ([("compose.yaml", "services: {}\n")], Config::default());
        let first = plan_for(&tracked, &[(".env", SETTINGS)], &config);
        let second = plan_after(&first, &tracked, &settings(&first), &config);
        assert_eq!((&second.files, &second.ports, &second.databases), (&first.files, &first.ports, &first.databases));
        assert_eq!((&second.start, &second.changes, &second.compose), (&first.start, &first.changes, &first.compose));
    }

    #[test]
    fn a_database_that_was_copied_before_is_known_without_its_server() {
        let env = "DB_HOST=localhost\nDB_PORT=5433\nDB_NAME=shop\n";
        let database = ((5433, "shop".to_owned()), "shop_20010".to_owned());
        let changes = Changes { databases: [database].into(), ..Changes::default() };
        let (before, copied) = (Plan { changes, ..Plan::default() }, env.replace("shop", "shop_20010"));
        let again = plan_after(&before, &[("a", "")], &[(".env", &copied)], &Config::default());
        assert_eq!((again.databases.len(), text(&again, ".env")), (1, copied.as_str()));
        let changes =
            Changes { databases: [((5432, "shop".to_owned()), "shop_20010".to_owned())].into(), ..Changes::default() };
        let again = plan_after(
            &Plan { changes, ..Plan::default() },
            &[("a", "")],
            &[(".env", "PGDATABASE=shop_20010\n")],
            &Config::default(),
        );
        assert_eq!((again.databases.len(), again.notes), (1, vec![]));
        // Without an earlier copy, nobody knows what kind of database it is.
        let first = plan_for(&[("a", "")], &[(".env", env)], &Config::default());
        assert_eq!((first.databases.len(), text(&first, ".env")), (0, env));
        assert_eq!(first.notes, ["all checkouts share the data in a database (DB_HOST)"]);
    }

    #[test]
    fn a_copy_is_known_although_somebody_has_corrected_the_port_of_its_server() {
        for env in ["URL=postgres://localhost:5433/shop\n", "DB_HOST=localhost\nDB_PORT=5433\nDB_NAME=shop\n"] {
            let first = plan_on(&|_| true, &[("a", "")], &[(".env", env)]);
            let corrected = text(&first, ".env").replace("5433", "5434");
            let again = plan_after(&first, &[("a", "")], &[(".env", &corrected)], &Config::default());
            let [(original, copy)] = &again.databases[..] else { panic!("{:?}", again.databases) };
            assert_eq!((original.port, &*original.database, &**copy), (5434, "shop", "shop_20010"));
            assert_eq!(text(&again, ".env"), corrected);
        }
    }

    #[test]
    fn a_database_that_a_server_gives_to_everybody_is_shared() {
        // As `prisma dev` prints it.
        let env = "DATABASE_URL=\"postgres://postgres:postgres@localhost:51214/template1?sslmode=disable\"\n";
        let plan = plan_on(&|_| true, &[("a", "")], &[(".env", env)]);
        assert_eq!((plan.databases.len(), text(&plan, ".env")), (0, env));
        assert_eq!(plan.notes, ["all checkouts share the data in Postgres (DATABASE_URL)"]);
    }

    #[test]
    fn planning_again_keeps_what_somebody_has_added() {
        let first = plan_for(&[("a.txt", "")], &[(".env", SETTINGS)], &Config::default());
        let edited = format!("{}FEATURE=1\nOTHER_PORT=4000\n", text(&first, ".env"));
        let second = plan_after(&first, &[("a.txt", "")], &[(".env", &edited)], &Config::default());
        assert_eq!(text(&second, ".env"), edited.replace("4000", "20012"));
    }

    #[test]
    fn a_port_that_is_configured_later_does_not_move_the_others() {
        let first = plan_for(&[("a.txt", "")], &[(".env", SETTINGS)], &Config::default());
        let config = Config { ports: BTreeMap::from([("docs".to_owned(), 2999)]), ..Config::default() };
        let second = plan_after(&first, &[("a.txt", "")], &settings(&first), &config);
        assert_eq!(second.ports, BTreeMap::from([(2999, 20_012), (3000, 20_010), (3001, 20_011)]));
    }
}
